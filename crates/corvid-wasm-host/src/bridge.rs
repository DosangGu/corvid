//! Per-plugin `ExtensionServer` connection bridge for `corvid-wasm-host`.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use compio::io::util::Splittable;
use compio::time::timeout;
use corvid_protocol::local::{LocalRole, connect_runtime};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{Envelope, PluginRetired, RegisterPlugin};
use corvid_protocol::{
    COMMAND_TIMEOUT, CompioFrameReader, CompioFrameWriter, DESKTOP_FOCUS_TARGET_CAPABILITY,
    EXTENSION_CONFIG_READ_CAPABILITY, EXTENSION_DECLARATIVE_UI_CAPABILITY,
    EXTENSION_HOST_CAPABILITY, EXTENSION_PLUGIN_PANES_CAPABILITY, EXTENSION_SERVICE_BUS_CAPABILITY,
    FrameRole, PeerRole, ProtocolFault, check_hello_result, hello,
};
use corvid_wasm_abi::{AbiStatus, WasmGuestEvent};
use prost::Message as _;

const BRIDGE_RPC_TIMEOUT: Duration = Duration::from_secs(20);
const EVENT_FLUSH_TIMEOUT: Duration = Duration::from_millis(250);

type ReplyTx = async_channel::Sender<Result<Vec<u8>, AbiStatus>>;

enum Outbound {
    Rpc { envelope: Envelope, reply: ReplyTx },
    OneWay { envelope: Envelope },
    Close,
}

/// Handle used by a single plugin's `wasmi` worker thread to invoke RPCs and
/// receive server-pushed events from `ExtensionServer`.
pub(crate) struct ExtensionBridge {
    pub(crate) granted_permissions: Vec<String>,
    cmd_tx: async_channel::Sender<Outbound>,
    events_rx: async_channel::Receiver<WasmGuestEvent>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl ExtensionBridge {
    pub(crate) fn connect(
        extension_runtime_dir: &Path,
        plugin_id: &str,
        plugin_version: &str,
        requested_permissions: Vec<String>,
        auth_token: Option<String>,
    ) -> Result<Self> {
        let runtime_dir = extension_runtime_dir.to_path_buf();
        let plugin_id_owned = plugin_id.to_owned();
        let plugin_version_owned = plugin_version.to_owned();

        let (cmd_tx, cmd_rx) = async_channel::bounded::<Outbound>(32);
        let (stage_tx, stage_rx) = async_channel::bounded::<WasmGuestEvent>(256);
        let (events_tx, events_rx) = async_channel::bounded::<WasmGuestEvent>(64);
        let (ready_tx, ready_rx) = async_channel::bounded::<Result<Vec<String>>>(1);

        let worker = corvid_async::task::worker("corvid-wasm-ext-bridge", move |runtime| {
            runtime.block_on(async move {
                let stage_rx_for_fwd = stage_rx.clone();
                let mut forward_task = corvid_async::task::spawn(async move {
                    while let Ok(ev) = stage_rx_for_fwd.recv().await {
                        if events_tx.send(ev).await.is_err() {
                            break;
                        }
                    }
                });
                if let Err(err) = run_bridge_session(
                    &runtime_dir,
                    &plugin_id_owned,
                    &plugin_version_owned,
                    requested_permissions,
                    auth_token,
                    cmd_rx,
                    stage_tx.clone(),
                    stage_rx,
                    &ready_tx,
                )
                .await
                {
                    let _ = ready_tx.try_send(Err(err));
                }
                drop(stage_tx);
                if timeout(EVENT_FLUSH_TIMEOUT, &mut forward_task)
                    .await
                    .is_err()
                {
                    forward_task.abort();
                    let _ = forward_task.await;
                }
            });
        })
        .context("spawning WASM extension bridge thread")?;

        let granted_permissions = ready_rx
            .recv_blocking()
            .context("WASM extension bridge closed before registering")??;

        Ok(Self {
            granted_permissions,
            cmd_tx,
            events_rx,
            worker: Some(worker),
        })
    }

    pub(crate) fn rpc_call(&self, request_envelope: &[u8]) -> Result<Vec<u8>, AbiStatus> {
        let envelope =
            Envelope::decode(request_envelope).map_err(|_| AbiStatus::InvalidArgument)?;
        let (reply_tx, reply_rx) = async_channel::bounded(1);
        self.cmd_tx
            .send_blocking(Outbound::Rpc {
                envelope,
                reply: reply_tx,
            })
            .map_err(|_| AbiStatus::Closed)?;
        reply_rx.recv_blocking().map_err(|_| AbiStatus::Closed)?
    }

    pub(crate) fn emit(&self, raw_envelope: &[u8]) -> Result<(), AbiStatus> {
        let envelope = Envelope::decode(raw_envelope).map_err(|_| AbiStatus::InvalidArgument)?;
        self.cmd_tx
            .send_blocking(Outbound::OneWay { envelope })
            .map_err(|_| AbiStatus::Closed)
    }

    pub(crate) fn events_rx(&self) -> &async_channel::Receiver<WasmGuestEvent> {
        &self.events_rx
    }
}

impl Drop for ExtensionBridge {
    fn drop(&mut self) {
        let _ = self.cmd_tx.try_send(Outbound::Close);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[expect(clippy::too_many_arguments)]
async fn run_bridge_session(
    runtime_dir: &Path,
    plugin_id: &str,
    plugin_version: &str,
    requested_permissions: Vec<String>,
    auth_token: Option<String>,
    cmd_rx: async_channel::Receiver<Outbound>,
    event_tx: async_channel::Sender<WasmGuestEvent>,
    event_rx: async_channel::Receiver<WasmGuestEvent>,
    ready_tx: &async_channel::Sender<Result<Vec<String>>>,
) -> Result<()> {
    let stream = connect_runtime(runtime_dir, LocalRole::Extension)
        .await
        .context("connecting to ExtensionServer")?;
    let (read, write) = stream.split();
    let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly).await?;
    let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly).await?;

    let greeting = hello(
        "wasm-ext-hello".into(),
        Some(plugin_id.to_owned()),
        vec![
            EXTENSION_HOST_CAPABILITY.into(),
            EXTENSION_SERVICE_BUS_CAPABILITY.into(),
            EXTENSION_PLUGIN_PANES_CAPABILITY.into(),
            EXTENSION_DECLARATIVE_UI_CAPABILITY.into(),
            EXTENSION_CONFIG_READ_CAPABILITY.into(),
            DESKTOP_FOCUS_TARGET_CAPABILITY.into(),
        ],
    );
    timeout(COMMAND_TIMEOUT, writer.envelope(&greeting))
        .await
        .context("ExtensionServer hello timed out")??;
    let hello_env = timeout(COMMAND_TIMEOUT, reader.next_envelope())
        .await
        .context("ExtensionServer hello reply timed out")??
        .context("missing hello reply")?;
    let session = check_hello_result(&greeting, &hello_env, PeerRole::Extension)?;

    let reg = session.envelope(
        Some("wasm-reg-1".into()),
        Body::RegisterPlugin(RegisterPlugin {
            plugin_id: plugin_id.to_owned(),
            plugin_version: plugin_version.to_owned(),
            requested_permissions,
            auth_token,
        }),
    );
    timeout(COMMAND_TIMEOUT, writer.envelope(&reg))
        .await
        .context("RegisterPlugin timed out")??;
    let reg_reply = timeout(COMMAND_TIMEOUT, reader.next_envelope())
        .await
        .context("RegisterPlugin reply timed out")??
        .context("missing RegisterPlugin reply")?;
    session.validate_scope(&reg_reply)?;
    let granted = match reg_reply.body {
        Some(Body::PluginRegistered(r)) => r.granted_permissions,
        Some(Body::Error(err)) => return Err(ProtocolFault::from_wire(&err).into()),
        other => anyhow::bail!("unexpected RegisterPlugin reply: {other:?}"),
    };
    let _ = ready_tx.send(Ok(granted)).await;

    let (in_tx, in_rx) = async_channel::bounded::<Option<Envelope>>(16);
    let reader_task = corvid_async::task::spawn(async move {
        while let Ok(Some(env)) = reader.next_envelope().await {
            if in_tx.send(Some(env)).await.is_err() {
                return;
            }
        }
        let _ = in_tx.send(None).await;
    });

    let mut pending: HashMap<String, (Instant, ReplyTx)> = HashMap::new();
    let mut next_req: u64 = 1;

    loop {
        let now = Instant::now();
        let expired: Vec<String> = pending
            .iter()
            .filter(|(_, (deadline, _))| now >= *deadline)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            if let Some((_, reply)) = pending.remove(&id) {
                let _ = reply.try_send(Err(AbiStatus::Timeout));
            }
        }
        let next_deadline = pending.values().map(|(d, _)| *d).min();
        let sleep = async {
            if let Some(deadline) = next_deadline {
                corvid_async::time::sleep_until(deadline).await;
            } else {
                std::future::pending::<()>().await;
            }
        };

        corvid_async::select! {
            _ = sleep => {}
            incoming = in_rx.recv() => {
                let Ok(Some(env)) = incoming else {
                    break;
                };
                if session.validate_scope(&env).is_err() {
                    break;
                }
                if let Some(req_id) = env.request_id.as_deref()
                    && let Some((_, reply_tx)) = pending.remove(req_id)
                {
                    let _ = reply_tx.try_send(Ok(env.encode_to_vec()));
                    continue;
                }
                if matches!(env.body, Some(Body::RetirePlugin(_))) {
                    let ack = session.envelope(
                        env.request_id.clone(),
                        Body::PluginRetired(PluginRetired {}),
                    );
                    let _ = writer.envelope(&ack).await;
                    stage_event(&event_tx, &event_rx, WasmGuestEvent::Shutdown);
                    break;
                }
                stage_event(
                    &event_tx,
                    &event_rx,
                    WasmGuestEvent::Envelope(env.encode_to_vec()),
                );
            }
            outbound = cmd_rx.recv() => {
                let Ok(cmd) = outbound else {
                    break;
                };
                match cmd {
                    Outbound::Close => break,
                    Outbound::OneWay { mut envelope } => {
                        envelope.protocol_major = corvid_protocol::PROTOCOL_MAJOR;
                        envelope.protocol_minor = corvid_protocol::PROTOCOL_MINOR;
                        envelope.request_id = None;
                        envelope.host_id = Some(session.host_id.clone());
                        envelope.server_epoch = Some(session.server_epoch.clone());
                        if writer.envelope(&envelope).await.is_err() {
                            break;
                        }
                    }
                    Outbound::Rpc { mut envelope, reply } => {
                        let req_id = format!("wasm-rpc-{next_req}");
                        next_req += 1;
                        envelope.protocol_major = corvid_protocol::PROTOCOL_MAJOR;
                        envelope.protocol_minor = corvid_protocol::PROTOCOL_MINOR;
                        envelope.request_id = Some(req_id.clone());
                        envelope.host_id = Some(session.host_id.clone());
                        envelope.server_epoch = Some(session.server_epoch.clone());
                        pending.insert(req_id.clone(), (Instant::now() + BRIDGE_RPC_TIMEOUT, reply));
                        if writer.envelope(&envelope).await.is_err() {
                            if let Some((_, reply)) = pending.remove(&req_id) {
                                let _ = reply.try_send(Err(AbiStatus::Closed));
                            }
                            break;
                        }
                    }
                }
            }
        }
    }

    for (_, (_, reply)) in pending.drain() {
        let _ = reply.try_send(Err(AbiStatus::Closed));
    }
    drop(in_rx);
    reader_task.abort();
    let _ = reader_task.await;
    #[cfg(windows)]
    {
        let _ = timeout(COMMAND_TIMEOUT, writer.into_inner().close()).await;
    }
    #[cfg(not(windows))]
    {
        drop(writer);
    }
    Ok(())
}

fn stage_event(
    tx: &async_channel::Sender<WasmGuestEvent>,
    rx: &async_channel::Receiver<WasmGuestEvent>,
    event: WasmGuestEvent,
) {
    if let Err(async_channel::TrySendError::Full(ev)) = tx.try_send(event)
        && matches!(ev, WasmGuestEvent::Shutdown)
    {
        let _ = rx.try_recv();
        let _ = tx.try_send(ev);
    }
}
