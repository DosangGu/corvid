//! Isolated per-plugin `wasmi::Store` instance runner.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use corvid_wasm_abi::control::{WasmHostEvent, WasmInstanceLimits};
use corvid_wasm_abi::{
    ABI_VERSION, AbiLogLevel, AbiStatus, EXPORT_ALLOC, EXPORT_DEALLOC, EXPORT_INIT,
    EXPORT_ON_EVENT, HOST_MODULE, IMPORT_EMIT, IMPORT_LOG, IMPORT_NOW_MILLIS, IMPORT_RPC_CALL,
    IMPORT_SET_TIMER, MAX_ABI_MESSAGE_BYTES, MAX_LOG_BYTES, MAX_TIMER_DELAY_MS, WasmGuestEvent,
    WasmPluginInit,
};
use wasmi::{Caller, Engine, Linker, Memory, Module, Store, StoreLimits, StoreLimitsBuilder};

use crate::bridge::ExtensionBridge;

/// Parameters for loading and starting a single WASM plugin instance.
#[derive(Clone, Debug)]
pub struct WasmLoadSpec {
    pub plugin_id: String,
    pub plugin_version: String,
    pub auth_token: Option<String>,
    pub requested_permissions: Vec<String>,
    pub wasm_bytes: Vec<u8>,
    pub limits: WasmInstanceLimits,
}

pub(crate) struct RunningInstance {
    unload_tx: async_channel::Sender<()>,
    unload_requested: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl RunningInstance {
    pub(crate) fn request_unload(&self) {
        self.unload_requested.store(true, Ordering::Release);
        let _ = self.unload_tx.try_send(());
    }

    pub(crate) fn join(&mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct GuestState {
    plugin_id: String,
    limits: StoreLimits,
    bridge: ExtensionBridge,
    memory: Option<Memory>,
    timers: BTreeMap<u64, Instant>,
    max_pending_timers: usize,
    pending_rpc_reply: Option<(Vec<u8>, Vec<u8>)>,
}

pub(crate) fn spawn_instance(
    engine: Arc<Engine>,
    extension_runtime_dir: PathBuf,
    spec: WasmLoadSpec,
    event_tx: async_channel::Sender<WasmHostEvent>,
) -> Result<RunningInstance> {
    let (unload_tx, unload_rx) = async_channel::bounded::<()>(1);
    let unload_requested = Arc::new(AtomicBool::new(false));
    let unload_for_thread = Arc::clone(&unload_requested);
    let (ready_tx, ready_rx) = async_channel::bounded::<Result<()>>(1);
    let thread_name = format!("corvid-wasm-{}", spec.plugin_id);
    let safe_name: String = thread_name.chars().take(31).collect();

    let thread = std::thread::Builder::new()
        .name(safe_name)
        .spawn(move || {
            let plugin_id = spec.plugin_id.clone();
            match run_instance(engine, extension_runtime_dir, spec, unload_rx, &ready_tx) {
                Ok(clean) => {
                    if !unload_for_thread.load(Ordering::Acquire) {
                        let _ = event_tx.try_send(WasmHostEvent::PluginExited {
                            plugin_id,
                            reason: if clean {
                                "retired cleanly".into()
                            } else {
                                "stopped".into()
                            },
                            clean,
                        });
                    }
                }
                Err(err) => {
                    let msg = format!("{err:#}");
                    let _ = ready_tx.try_send(Err(anyhow!("{msg}")));
                    if !unload_for_thread.load(Ordering::Acquire) {
                        let _ = event_tx.try_send(WasmHostEvent::PluginExited {
                            plugin_id,
                            reason: msg,
                            clean: false,
                        });
                    }
                }
            }
        })
        .context("spawning WASM plugin instance thread")?;

    ready_rx
        .recv_blocking()
        .context("WASM instance thread exited before initialization finished")??;

    Ok(RunningInstance {
        unload_tx,
        unload_requested,
        thread: Some(thread),
    })
}

fn run_instance(
    engine: Arc<Engine>,
    extension_runtime_dir: PathBuf,
    spec: WasmLoadSpec,
    unload_rx: async_channel::Receiver<()>,
    ready_tx: &async_channel::Sender<Result<()>>,
) -> Result<bool> {
    let module = Module::new(&engine, &spec.wasm_bytes)
        .with_context(|| format!("compiling WASM module for '{}'", spec.plugin_id))?;

    let bridge = ExtensionBridge::connect(
        &extension_runtime_dir,
        &spec.plugin_id,
        &spec.plugin_version,
        spec.requested_permissions,
        spec.auth_token,
    )
    .with_context(|| {
        format!(
            "connecting WASM plugin '{}' to ExtensionServer",
            spec.plugin_id
        )
    })?;
    let granted_permissions = bridge.granted_permissions.clone();

    let store_limits = StoreLimitsBuilder::new()
        .memory_size(spec.limits.max_memory_bytes)
        .table_elements(spec.limits.max_table_elements)
        .instances(1)
        .memories(1)
        .tables(1)
        .build();

    let mut store = Store::new(
        &engine,
        GuestState {
            plugin_id: spec.plugin_id.clone(),
            limits: store_limits,
            bridge,
            memory: None,
            timers: BTreeMap::new(),
            max_pending_timers: spec.limits.max_pending_timers,
            pending_rpc_reply: None,
        },
    );
    store.limiter(|state| &mut state.limits);

    let mut linker = Linker::new(&engine);
    define_host_imports(&mut linker)?;

    store
        .set_fuel(spec.limits.fuel_per_call)
        .context("setting initial instantiation fuel")?;
    let instance = linker
        .instantiate_and_start(&mut store, &module)
        .with_context(|| format!("instantiating WASM plugin '{}'", spec.plugin_id))?;

    let memory = instance
        .get_memory(&store, "memory")
        .context("WASM plugin missing exported 'memory'")?;
    store.data_mut().memory = Some(memory);

    let alloc = instance
        .get_typed_func::<u32, u32>(&store, EXPORT_ALLOC)
        .with_context(|| format!("WASM plugin missing export '{EXPORT_ALLOC}'"))?;
    let dealloc = instance
        .get_typed_func::<(u32, u32), ()>(&store, EXPORT_DEALLOC)
        .with_context(|| format!("WASM plugin missing export '{EXPORT_DEALLOC}'"))?;
    let init_fn = instance
        .get_typed_func::<(u32, u32), i32>(&store, EXPORT_INIT)
        .with_context(|| format!("WASM plugin missing export '{EXPORT_INIT}'"))?;
    let on_event_fn = instance
        .get_typed_func::<(u32, u32), i32>(&store, EXPORT_ON_EVENT)
        .with_context(|| format!("WASM plugin missing export '{EXPORT_ON_EVENT}'"))?;

    let init_payload = WasmPluginInit {
        abi_version: ABI_VERSION,
        plugin_id: spec.plugin_id.clone(),
        plugin_version: spec.plugin_version,
        granted_permissions,
    }
    .encode_json()
    .context("encoding WasmPluginInit")?;

    let init_status = call_guest_bytes(
        &mut store,
        &memory,
        &alloc,
        &dealloc,
        &init_fn,
        &init_payload,
        spec.limits.fuel_per_call,
    )
    .with_context(|| format!("calling {EXPORT_INIT} for '{}'", spec.plugin_id))?;
    if !AbiStatus::from_code(init_status).is_ok() {
        anyhow::bail!(
            "{EXPORT_INIT} returned non-zero status {} ({:?})",
            init_status,
            AbiStatus::from_code(init_status)
        );
    }

    let _ = ready_tx.send_blocking(Ok(()));

    let events_rx = store.data().bridge.events_rx().clone();
    let clean_exit;

    loop {
        if unload_rx.try_recv().is_ok() {
            let _ = dispatch_event(
                &mut store,
                &memory,
                &alloc,
                &dealloc,
                &on_event_fn,
                &WasmGuestEvent::Shutdown,
                spec.limits.fuel_per_call,
            );
            clean_exit = true;
            break;
        }

        // Fire all due timers before blocking for the next event.
        let now = Instant::now();
        let due: Vec<u64> = store
            .data()
            .timers
            .iter()
            .filter(|&(_, &deadline)| deadline <= now)
            .map(|(&id, _)| id)
            .collect();
        if !due.is_empty() {
            for timer_id in due {
                store.data_mut().timers.remove(&timer_id);
                let status = dispatch_event(
                    &mut store,
                    &memory,
                    &alloc,
                    &dealloc,
                    &on_event_fn,
                    &WasmGuestEvent::TimerFired { timer_id },
                    spec.limits.fuel_per_call,
                )?;
                if !AbiStatus::from_code(status).is_ok() {
                    anyhow::bail!(
                        "timer handler returned status {} ({:?})",
                        status,
                        AbiStatus::from_code(status)
                    );
                }
            }
            continue;
        }

        // Non-blocking drain of already queued events.
        match events_rx.try_recv() {
            Ok(ev) => {
                let is_shutdown = matches!(ev, WasmGuestEvent::Shutdown);
                let status = dispatch_event(
                    &mut store,
                    &memory,
                    &alloc,
                    &dealloc,
                    &on_event_fn,
                    &ev,
                    spec.limits.fuel_per_call,
                )?;
                if is_shutdown {
                    clean_exit = AbiStatus::from_code(status).is_ok();
                    break;
                }
                if !AbiStatus::from_code(status).is_ok() {
                    anyhow::bail!(
                        "{EXPORT_ON_EVENT} returned status {} ({:?})",
                        status,
                        AbiStatus::from_code(status)
                    );
                }
                continue;
            }
            Err(async_channel::TryRecvError::Closed) => {
                clean_exit = true;
                break;
            }
            Err(async_channel::TryRecvError::Empty) => {}
        }

        let next_timer = store.data().timers.values().copied().min();
        let wait_result = wait_next_wakeup(&events_rx, &unload_rx, next_timer);
        match wait_result {
            Wakeup::Event(ev) => {
                let is_shutdown = matches!(ev, WasmGuestEvent::Shutdown);
                let status = dispatch_event(
                    &mut store,
                    &memory,
                    &alloc,
                    &dealloc,
                    &on_event_fn,
                    &ev,
                    spec.limits.fuel_per_call,
                )?;
                if is_shutdown {
                    clean_exit = AbiStatus::from_code(status).is_ok();
                    break;
                }
                if !AbiStatus::from_code(status).is_ok() {
                    anyhow::bail!(
                        "{EXPORT_ON_EVENT} returned status {} ({:?})",
                        status,
                        AbiStatus::from_code(status)
                    );
                }
            }
            Wakeup::Unload => {
                let _ = dispatch_event(
                    &mut store,
                    &memory,
                    &alloc,
                    &dealloc,
                    &on_event_fn,
                    &WasmGuestEvent::Shutdown,
                    spec.limits.fuel_per_call,
                );
                clean_exit = true;
                break;
            }
            Wakeup::TimerDue => {}
            Wakeup::Closed => {
                clean_exit = true;
                break;
            }
        }
    }

    Ok(clean_exit)
}

enum Wakeup {
    Event(WasmGuestEvent),
    Unload,
    TimerDue,
    Closed,
}

fn wait_next_wakeup(
    events_rx: &async_channel::Receiver<WasmGuestEvent>,
    unload_rx: &async_channel::Receiver<()>,
    next_timer: Option<Instant>,
) -> Wakeup {
    let poll_slice = Duration::from_millis(25);
    loop {
        if unload_rx.try_recv().is_ok() {
            return Wakeup::Unload;
        }
        match events_rx.try_recv() {
            Ok(ev) => return Wakeup::Event(ev),
            Err(async_channel::TryRecvError::Closed) => return Wakeup::Closed,
            Err(async_channel::TryRecvError::Empty) => {}
        }
        if let Some(deadline) = next_timer {
            let now = Instant::now();
            if now >= deadline {
                return Wakeup::TimerDue;
            }
            let remaining = deadline.saturating_duration_since(now).min(poll_slice);
            std::thread::sleep(remaining);
        } else {
            std::thread::sleep(poll_slice);
        }
    }
}

fn define_host_imports(linker: &mut Linker<GuestState>) -> Result<()> {
    linker.func_wrap(
        HOST_MODULE,
        IMPORT_RPC_CALL,
        |mut caller: Caller<'_, GuestState>,
         req_ptr: u32,
         req_len: u32,
         resp_ptr: u32,
         resp_cap: u32,
         out_len_ptr: u32|
         -> i32 {
            let Some(memory) = caller.data().memory else {
                return AbiStatus::Internal.as_code();
            };
            let Some(req_bytes) = read_guest_bytes(&caller, &memory, req_ptr, req_len) else {
                return AbiStatus::InvalidArgument.as_code();
            };
            if req_bytes.len() > MAX_ABI_MESSAGE_BYTES {
                return AbiStatus::PayloadTooLarge.as_code();
            }

            // Serve cached reply on resize retry so side-effectful RPCs run once.
            let cached = caller
                .data_mut()
                .pending_rpc_reply
                .take()
                .filter(|(cached_req, _)| cached_req == &req_bytes)
                .map(|(_, reply)| reply);

            let reply = match cached {
                Some(reply) => reply,
                None => match caller.data().bridge.rpc_call(&req_bytes) {
                    Ok(reply) => reply,
                    Err(status) => return status.as_code(),
                },
            };

            if reply.len() > MAX_ABI_MESSAGE_BYTES {
                return AbiStatus::PayloadTooLarge.as_code();
            }
            let Ok(reply_len) = u32::try_from(reply.len()) else {
                return AbiStatus::PayloadTooLarge.as_code();
            };
            if !write_guest_u32(&mut caller, &memory, out_len_ptr, reply_len) {
                return AbiStatus::InvalidArgument.as_code();
            }
            if reply.len() > resp_cap as usize {
                caller.data_mut().pending_rpc_reply = Some((req_bytes, reply));
                return AbiStatus::BufferTooSmall.as_code();
            }
            if !write_guest_bytes(&mut caller, &memory, resp_ptr, &reply) {
                return AbiStatus::InvalidArgument.as_code();
            }
            AbiStatus::Ok.as_code()
        },
    )?;

    linker.func_wrap(
        HOST_MODULE,
        IMPORT_EMIT,
        |caller: Caller<'_, GuestState>, msg_ptr: u32, msg_len: u32| -> i32 {
            let Some(memory) = caller.data().memory else {
                return AbiStatus::Internal.as_code();
            };
            let Some(msg_bytes) = read_guest_bytes(&caller, &memory, msg_ptr, msg_len) else {
                return AbiStatus::InvalidArgument.as_code();
            };
            if msg_bytes.len() > MAX_ABI_MESSAGE_BYTES {
                return AbiStatus::PayloadTooLarge.as_code();
            }
            match caller.data().bridge.emit(&msg_bytes) {
                Ok(()) => AbiStatus::Ok.as_code(),
                Err(status) => status.as_code(),
            }
        },
    )?;

    linker.func_wrap(
        HOST_MODULE,
        IMPORT_SET_TIMER,
        |mut caller: Caller<'_, GuestState>, timer_id: u64, delay_ms: u32| -> i32 {
            if delay_ms > MAX_TIMER_DELAY_MS {
                return AbiStatus::InvalidArgument.as_code();
            }
            let state = caller.data_mut();
            if !state.timers.contains_key(&timer_id)
                && state.timers.len() >= state.max_pending_timers
            {
                return AbiStatus::InvalidArgument.as_code();
            }
            let deadline = Instant::now() + Duration::from_millis(u64::from(delay_ms));
            state.timers.insert(timer_id, deadline);
            AbiStatus::Ok.as_code()
        },
    )?;

    linker.func_wrap(
        HOST_MODULE,
        IMPORT_NOW_MILLIS,
        |_caller: Caller<'_, GuestState>| -> i64 {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .and_then(|d| i64::try_from(d.as_millis()).ok())
                .unwrap_or(0)
        },
    )?;

    linker.func_wrap(
        HOST_MODULE,
        IMPORT_LOG,
        |caller: Caller<'_, GuestState>, level: u32, msg_ptr: u32, msg_len: u32| {
            let Some(memory) = caller.data().memory else {
                return;
            };
            let clamped = (msg_len as usize).min(MAX_LOG_BYTES) as u32;
            let Some(bytes) = read_guest_bytes(&caller, &memory, msg_ptr, clamped) else {
                return;
            };
            let raw = String::from_utf8_lossy(&bytes);
            let sanitized: String = raw
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            let lvl = AbiLogLevel::from_code(level).unwrap_or(AbiLogLevel::Info);
            eprintln!("[wasm:{}] [{lvl:?}] {sanitized}", caller.data().plugin_id);
        },
    )?;

    Ok(())
}

fn read_guest_bytes(
    caller: &Caller<'_, GuestState>,
    memory: &Memory,
    ptr: u32,
    len: u32,
) -> Option<Vec<u8>> {
    let start = ptr as usize;
    let end = start.checked_add(len as usize)?;
    let data = memory.data(caller);
    Some(data.get(start..end)?.to_vec())
}

fn write_guest_bytes(
    caller: &mut Caller<'_, GuestState>,
    memory: &Memory,
    ptr: u32,
    bytes: &[u8],
) -> bool {
    let start = ptr as usize;
    let Some(end) = start.checked_add(bytes.len()) else {
        return false;
    };
    let data = memory.data_mut(caller);
    let Some(dest) = data.get_mut(start..end) else {
        return false;
    };
    dest.copy_from_slice(bytes);
    true
}

fn write_guest_u32(
    caller: &mut Caller<'_, GuestState>,
    memory: &Memory,
    ptr: u32,
    value: u32,
) -> bool {
    write_guest_bytes(caller, memory, ptr, &value.to_le_bytes())
}

fn dispatch_event(
    store: &mut Store<GuestState>,
    memory: &Memory,
    alloc: &wasmi::TypedFunc<u32, u32>,
    dealloc: &wasmi::TypedFunc<(u32, u32), ()>,
    on_event_fn: &wasmi::TypedFunc<(u32, u32), i32>,
    event: &WasmGuestEvent,
    fuel_per_call: u64,
) -> Result<i32> {
    let encoded = event.encode().context("encoding WasmGuestEvent")?;
    call_guest_bytes(
        store,
        memory,
        alloc,
        dealloc,
        on_event_fn,
        &encoded,
        fuel_per_call,
    )
}

fn call_guest_bytes(
    store: &mut Store<GuestState>,
    memory: &Memory,
    alloc: &wasmi::TypedFunc<u32, u32>,
    dealloc: &wasmi::TypedFunc<(u32, u32), ()>,
    func: &wasmi::TypedFunc<(u32, u32), i32>,
    payload: &[u8],
    fuel_per_call: u64,
) -> Result<i32> {
    store
        .set_fuel(fuel_per_call)
        .context("refilling guest fuel")?;
    let len = u32::try_from(payload.len()).context("guest payload exceeds u32")?;
    let ptr = if len == 0 {
        0
    } else {
        let ptr = alloc
            .call(&mut *store, len)
            .context("calling guest corvid_alloc")?;
        if ptr == 0 {
            anyhow::bail!("guest corvid_alloc returned null");
        }
        let start = ptr as usize;
        let end = start
            .checked_add(payload.len())
            .context("guest buffer range overflow")?;
        let data = memory.data_mut(&mut *store);
        let dest = data
            .get_mut(start..end)
            .context("guest corvid_alloc returned out-of-bounds buffer")?;
        dest.copy_from_slice(payload);
        ptr
    };

    let result = func.call(&mut *store, (ptr, len));
    if len > 0 && ptr != 0 {
        // Best-effort cleanup; ignore trap if guest already trapped inside `func`.
        let _ = store.set_fuel(fuel_per_call.min(100_000));
        let _ = dealloc.call(&mut *store, (ptr, len));
    }
    result.context("guest invocation trapped")
}
