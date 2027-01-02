use std::path::Path;
use std::time::Duration;

use corvid_extension_host::{ExtensionRegistry, ExtensionServer, discover_in_dirs};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    Envelope, PluginStorageGet, PluginStorageSet, ReadPluginConfigDirRequest,
};
use corvid_protocol::{PROTOCOL_MAJOR, PROTOCOL_MINOR};
use corvid_wasm_abi::AbiStatus;
use corvid_wasm_host::{WasmHostEvent, WasmHostRuntime, WasmInstanceLimits, WasmLoadSpec};
use prost::Message as _;
use uuid::Uuid;

struct ServerGuard {
    stop_tx: Option<async_channel::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        self.stop_tx.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn start_extension_server(
    ext_dir: &Path,
    plugins_dir: &Path,
) -> (corvid_extension_host::ExtensionServerHandle, ServerGuard) {
    let registry =
        ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir.to_path_buf()]));
    let (server, handle, _events) =
        ExtensionServer::new(ext_dir, registry, Uuid::new_v4(), Uuid::new_v4()).unwrap();
    let (stop_tx, stop_rx) = async_channel::bounded::<()>(1);
    let (ready_tx, ready_rx) = async_channel::bounded::<()>(1);
    let thread = std::thread::spawn(move || {
        let _ = compio::runtime::Runtime::new()
            .unwrap()
            .block_on(server.run(stop_rx, Some(ready_tx)));
    });
    ready_rx.recv_blocking().unwrap();
    (
        handle,
        ServerGuard {
            stop_tx: Some(stop_tx),
            thread: Some(thread),
        },
    )
}

fn write_manifest(plugins_dir: &Path, folder: &str, json: &str) {
    let dir = plugins_dir.join(folder);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("plugin.json"), json).unwrap();
    std::fs::write(dir.join("mod.wasm"), b"\0asm\x01\0\0\0").unwrap();
}

/// Minimal WAT plugin that does nothing on init/event.
const NOOP_WAT: &str = r#"
(module
  (memory (export "memory") 1)
  (global $bump (mut i32) (i32.const 1024))
  (func (export "corvid_alloc") (param $len i32) (result i32)
    (local $ptr i32)
    (local.set $ptr (global.get $bump))
    (global.set $bump (i32.add (local.get $ptr) (local.get $len)))
    (local.get $ptr)
  )
  (func (export "corvid_dealloc") (param i32 i32))
  (func (export "corvid_init") (param i32 i32) (result i32) (i32.const 0))
  (func (export "corvid_on_event") (param i32 i32) (result i32) (i32.const 0))
)
"#;

/// WAT plugin that tries to grow memory past `StoreLimits` when an action event arrives.
const OOM_ON_EVENT_WAT: &str = r#"
(module
  (memory (export "memory") 1)
  (global $bump (mut i32) (i32.const 1024))
  (func (export "corvid_alloc") (param $len i32) (result i32)
    (local $ptr i32)
    (local.set $ptr (global.get $bump))
    (global.set $bump (i32.add (local.get $ptr) (local.get $len)))
    (local.get $ptr)
  )
  (func (export "corvid_dealloc") (param i32 i32))
  (func (export "corvid_init") (param i32 i32) (result i32) (i32.const 0))
  (func (export "corvid_on_event") (param i32 i32) (result i32)
    (if (i32.eq (memory.grow (i32.const 8)) (i32.const -1))
      (then (unreachable))
    )
    (i32.const 0)
  )
)
"#;

/// WAT plugin that spins forever inside `corvid_on_event` to trigger fuel exhaustion.
const INFINITE_LOOP_WAT: &str = r#"
(module
  (memory (export "memory") 1)
  (global $bump (mut i32) (i32.const 1024))
  (func (export "corvid_alloc") (param $len i32) (result i32)
    (local $ptr i32)
    (local.set $ptr (global.get $bump))
    (global.set $bump (i32.add (local.get $ptr) (local.get $len)))
    (local.get $ptr)
  )
  (func (export "corvid_dealloc") (param i32 i32))
  (func (export "corvid_init") (param i32 i32) (result i32) (i32.const 0))
  (func (export "corvid_on_event") (param i32 i32) (result i32)
    (loop $spin
      (br $spin)
    )
    (i32.const 0)
  )
)
"#;

fn make_envelope(body: Body) -> Vec<u8> {
    Envelope {
        protocol_major: PROTOCOL_MAJOR,
        protocol_minor: PROTOCOL_MINOR,
        request_id: None,
        host_id: None,
        server_epoch: None,
        subscription_id: None,
        sequence: None,
        body: Some(body),
    }
    .encode_to_vec()
}

fn data_escape(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 3);
    for &b in bytes {
        out.push('\\');
        out.push_str(&format!("{b:02x}"));
    }
    out
}

#[test]
fn oom_trap_isolates_failing_instance_from_healthy_sibling() {
    let dir = tempfile::tempdir().unwrap();
    let ext_dir = dir.path().join("ext");
    let plugins_dir = dir.path().join("plugins");

    write_manifest(
        &plugins_dir,
        "oom",
        r#"{
            "schema_version": 1,
            "id": "corvid.oom",
            "name": "OOM",
            "version": "0.1.0",
            "publisher": "corvid",
            "kind": ["background-service"],
            "runtime": "wasm",
            "min_corvid_version": "0.26.0",
            "entrypoint": { "wasm": "mod.wasm" }
        }"#,
    );
    write_manifest(
        &plugins_dir,
        "healthy",
        r#"{
            "schema_version": 1,
            "id": "corvid.healthy",
            "name": "Healthy",
            "version": "0.1.0",
            "publisher": "corvid",
            "kind": ["background-service"],
            "runtime": "wasm",
            "min_corvid_version": "0.26.0",
            "entrypoint": { "wasm": "mod.wasm" }
        }"#,
    );

    let (handle, _server) = start_extension_server(&ext_dir, &plugins_dir);
    let mut runtime = WasmHostRuntime::new(ext_dir).unwrap();
    let limits = WasmInstanceLimits {
        max_memory_bytes: 256 * 1024,
        ..Default::default()
    };

    let oom_bytes = OOM_ON_EVENT_WAT.as_bytes().to_vec();
    let healthy_bytes = NOOP_WAT.as_bytes().to_vec();
    runtime
        .load_plugin(WasmLoadSpec {
            plugin_id: "corvid.oom".into(),
            plugin_version: "0.1.0".into(),
            auth_token: Some(handle.issue_plugin_token("corvid.oom")),
            requested_permissions: Vec::new(),
            wasm_bytes: oom_bytes,
            limits,
        })
        .unwrap();
    runtime
        .load_plugin(WasmLoadSpec {
            plugin_id: "corvid.healthy".into(),
            plugin_version: "0.1.0".into(),
            auth_token: Some(handle.issue_plugin_token("corvid.healthy")),
            requested_permissions: Vec::new(),
            wasm_bytes: healthy_bytes,
            limits,
        })
        .unwrap();

    assert!(handle.is_connected("corvid.oom"));
    assert!(handle.is_connected("corvid.healthy"));

    // Trigger OOM trap in corvid.oom only.
    assert!(
        handle
            .invoke_or_queue_action("corvid.oom", "boom".into())
            .unwrap()
    );
    let exited = runtime
        .events()
        .recv_blocking()
        .expect("expected PluginExited");
    match exited {
        WasmHostEvent::PluginExited {
            plugin_id, clean, ..
        } => {
            assert_eq!(plugin_id, "corvid.oom");
            assert!(!clean);
        }
        other => panic!("unexpected event: {other:?}"),
    }

    // Healthy sibling stays connected and responsive.
    assert!(handle.is_connected("corvid.healthy"));
    assert!(
        handle
            .invoke_or_queue_action("corvid.healthy", "ping".into())
            .unwrap()
    );
    std::thread::sleep(Duration::from_millis(100));
    assert!(runtime.events().try_recv().is_err());

    runtime.shutdown_all();
}

#[test]
fn infinite_loop_traps_on_fuel_exhaustion() {
    let dir = tempfile::tempdir().unwrap();
    let ext_dir = dir.path().join("ext");
    let plugins_dir = dir.path().join("plugins");

    write_manifest(
        &plugins_dir,
        "spin",
        r#"{
            "schema_version": 1,
            "id": "corvid.spin",
            "name": "Spin",
            "version": "0.1.0",
            "publisher": "corvid",
            "kind": ["background-service"],
            "runtime": "wasm",
            "min_corvid_version": "0.26.0",
            "entrypoint": { "wasm": "mod.wasm" }
        }"#,
    );

    let (handle, _server) = start_extension_server(&ext_dir, &plugins_dir);
    let mut runtime = WasmHostRuntime::new(ext_dir).unwrap();
    let spin_bytes = INFINITE_LOOP_WAT.as_bytes().to_vec();
    runtime
        .load_plugin(WasmLoadSpec {
            plugin_id: "corvid.spin".into(),
            plugin_version: "0.1.0".into(),
            auth_token: Some(handle.issue_plugin_token("corvid.spin")),
            requested_permissions: Vec::new(),
            wasm_bytes: spin_bytes,
            limits: WasmInstanceLimits {
                fuel_per_call: 20_000,
                ..Default::default()
            },
        })
        .unwrap();

    assert!(
        handle
            .invoke_or_queue_action("corvid.spin", "loop".into())
            .unwrap()
    );
    let ev = runtime.events().recv_blocking().unwrap();
    match ev {
        WasmHostEvent::PluginExited {
            plugin_id,
            reason,
            clean,
        } => {
            assert_eq!(plugin_id, "corvid.spin");
            assert!(!clean);
            assert!(
                reason.to_ascii_lowercase().contains("fuel")
                    || reason.to_ascii_lowercase().contains("trapped"),
                "unexpected exit reason: {reason}"
            );
        }
        other => panic!("unexpected event: {other:?}"),
    }
    runtime.shutdown_all();
}

#[test]
fn end_to_end_extension_server_storage_config_and_timer() {
    struct EnvRestore {
        key: &'static str,
        prev: Option<std::ffi::OsString>,
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            match &self.prev {
                // SAFETY: restores the saved env var before the test returns.
                Some(v) => unsafe { std::env::set_var(self.key, v) },
                // SAFETY: clears env var that was unset before the test.
                None => unsafe { std::env::remove_var(self.key) },
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let ext_dir = dir.path().join("ext");
    let plugins_dir = dir.path().join("plugins");
    let cfg_root = dir.path().join("cfg");
    let sub = cfg_root.join("corvid").join("wasm-rt-cfg");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("provider.json"), b"{\"id\":\"claude\"}").unwrap();

    #[cfg(windows)]
    let env_key = "APPDATA";
    #[cfg(not(windows))]
    let env_key = "XDG_CONFIG_HOME";
    let _env_guard = EnvRestore {
        key: env_key,
        prev: std::env::var_os(env_key),
    };
    // SAFETY: isolated test binary; no other test in this file reads env_key.
    unsafe { std::env::set_var(env_key, &cfg_root) };

    write_manifest(
        &plugins_dir,
        "rpc",
        r#"{
            "schema_version": 1,
            "id": "corvid.rpc",
            "name": "RPC Test",
            "version": "0.1.0",
            "publisher": "corvid",
            "kind": ["background-service"],
            "runtime": "wasm",
            "min_corvid_version": "0.26.0",
            "entrypoint": { "wasm": "mod.wasm" },
            "sandbox": { "read_config_subdirs": ["wasm-rt-cfg"] },
            "permissions": ["storage.private"]
        }"#,
    );

    let set_req = make_envelope(Body::PluginStorageSet(PluginStorageSet {
        plugin_id: "corvid.rpc".into(),
        key: "greeting".into(),
        value: b"hello-wasm".to_vec(),
    }));
    let get_req = make_envelope(Body::PluginStorageGet(PluginStorageGet {
        plugin_id: "corvid.rpc".into(),
        key: "greeting".into(),
    }));
    let cfg_req = make_envelope(Body::ReadPluginConfigDirRequest(
        ReadPluginConfigDirRequest {
            plugin_id: "corvid.rpc".into(),
            subdir: "wasm-rt-cfg".into(),
        },
    ));

    // Layout inside linear memory:
    // 0: set_req
    // 256: get_req
    // 512: cfg_req
    // 1024: out_len (u32)
    // 1040: resp buffer
    // 4096: bump allocator start
    let wat = format!(
        r#"
(module
  (import "corvid_host" "rpc_call" (func $rpc_call (param i32 i32 i32 i32 i32) (result i32)))
  (import "corvid_host" "set_timer" (func $set_timer (param i64 i32) (result i32)))
  (import "corvid_host" "now_millis" (func $now_millis (result i64)))
  (memory (export "memory") 1)
  (data (i32.const 0) "{set_data}")
  (data (i32.const 256) "{get_data}")
  (data (i32.const 512) "{cfg_data}")
  (global $bump (mut i32) (i32.const 4096))
  (global $timer_ok (mut i32) (i32.const 0))
  (func (export "corvid_alloc") (param $len i32) (result i32)
    (local $ptr i32)
    (local.set $ptr (global.get $bump))
    (global.set $bump (i32.add (local.get $ptr) (local.get $len)))
    (local.get $ptr)
  )
  (func (export "corvid_dealloc") (param i32 i32))
  (func (export "corvid_init") (param i32 i32) (result i32)
    (local $st i32)
    ;; Ensure wall clock is non-zero.
    (if (i64.le_s (call $now_millis) (i64.const 0))
      (then (return (i32.const -7)))
    )
    ;; StorageSet via rpc_call.
    (local.set $st (call $rpc_call (i32.const 0) (i32.const {set_len}) (i32.const 1040) (i32.const 1024) (i32.const 1024)))
    (if (i32.ne (local.get $st) (i32.const 0))
      (then (return (local.get $st)))
    )
    ;; StorageGet with intentionally tiny resp_cap=1 to verify BufferTooSmall cache retry.
    (local.set $st (call $rpc_call (i32.const 256) (i32.const {get_len}) (i32.const 1040) (i32.const 1) (i32.const 1024)))
    (if (i32.ne (local.get $st) (i32.const {buf_too_small}))
      (then (return (i32.const -7)))
    )
    ;; Verify the decoded PluginStorageGet response actually contains "hello-wasm".
    (local.set $st (call $rpc_call (i32.const 256) (i32.const {get_len}) (i32.const 1040) (i32.load (i32.const 1024)) (i32.const 1024)))
    (if (i32.ne (local.get $st) (i32.const 0))
      (then (return (local.get $st)))
    )
    (if (i32.lt_u (i32.load (i32.const 1024)) (i32.const 10))
      (then (return (i32.const -7)))
    )
    ;; ReadPluginConfigDirRequest.
    (local.set $st (call $rpc_call (i32.const 512) (i32.const {cfg_len}) (i32.const 1040) (i32.const 2048) (i32.const 1024)))
    (if (i32.ne (local.get $st) (i32.const 0))
      (then (return (local.get $st)))
    )
    ;; Schedule timer id=99 after 20ms.
    (call $set_timer (i64.const 99) (i32.const 20))
  )
  (func (export "corvid_on_event") (param $ptr i32) (param $len i32) (result i32)
    ;; Tag 2 == TimerFired; mark seen.
    (if (i32.eq (i32.load8_u (local.get $ptr)) (i32.const 2))
      (then (global.set $timer_ok (i32.const 1)))
    )
    ;; Tag 3 == Shutdown; fail if timer never fired before retire.
    (if (i32.eq (i32.load8_u (local.get $ptr)) (i32.const 3))
      (then
        (if (i32.ne (global.get $timer_ok) (i32.const 1))
          (then (return (i32.const -7)))
        )
      )
    )
    (i32.const 0)
  )
)
"#,
        set_data = data_escape(&set_req),
        set_len = set_req.len(),
        get_data = data_escape(&get_req),
        get_len = get_req.len(),
        cfg_data = data_escape(&cfg_req),
        cfg_len = cfg_req.len(),
        buf_too_small = AbiStatus::BufferTooSmall.as_code(),
    );

    let (handle, _server) = start_extension_server(&ext_dir, &plugins_dir);
    let mut runtime = WasmHostRuntime::new(ext_dir).unwrap();
    let wasm_bytes = wat.into_bytes();
    runtime
        .load_plugin(WasmLoadSpec {
            plugin_id: "corvid.rpc".into(),
            plugin_version: "0.1.0".into(),
            auth_token: Some(handle.issue_plugin_token("corvid.rpc")),
            requested_permissions: vec!["storage.private".into()],
            wasm_bytes,
            limits: WasmInstanceLimits::default(),
        })
        .unwrap();

    // Give timer_id=99 time to fire before sending RetirePlugin.
    std::thread::sleep(Duration::from_millis(120));
    handle.retire_plugin("corvid.rpc").unwrap();

    let exited = runtime.events().recv_blocking().unwrap();
    match exited {
        WasmHostEvent::PluginExited {
            plugin_id,
            reason,
            clean,
        } => {
            assert_eq!(plugin_id, "corvid.rpc");
            assert!(
                clean,
                "expected clean exit after timer fired, got: {reason}"
            );
        }
        other => panic!("unexpected event: {other:?}"),
    }

    runtime.shutdown_all();
}
