use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use corvid_extension_host::{
    ExtensionRegistry, ExtensionServer, PluginSupervisor, discover_in_dirs,
};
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
) -> (
    corvid_extension_host::ExtensionServerHandle,
    ExtensionRegistry,
    ServerGuard,
) {
    let registry =
        ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir.to_path_buf()]));
    let (server, handle, _events) =
        ExtensionServer::new(ext_dir, registry.clone(), Uuid::new_v4(), Uuid::new_v4()).unwrap();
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
        registry,
        ServerGuard {
            stop_tx: Some(stop_tx),
            thread: Some(thread),
        },
    )
}

fn push_uleb(out: &mut Vec<u8>, mut val: usize) {
    loop {
        let mut byte = (val & 0x7f) as u8;
        val >>= 7;
        if val != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if val == 0 {
            break;
        }
    }
}

fn push_section(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
    out.push(id);
    push_uleb(out, payload.len());
    out.extend_from_slice(payload);
}

fn push_name(out: &mut Vec<u8>, name: &str) {
    push_uleb(out, name.len());
    out.extend_from_slice(name.as_bytes());
}

/// Builds a minimal valid binary WebAssembly v1 module exporting `memory` and
/// the four Corvid guest ABI functions, tagged with a custom section payload.
fn build_noop_wasm(tag: &[u8]) -> Vec<u8> {
    let mut module = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];

    // Type section:
    // 0: (i32) -> (i32)          [corvid_alloc]
    // 1: (i32, i32) -> ()        [corvid_dealloc]
    // 2: (i32, i32) -> (i32)     [corvid_init, corvid_on_event]
    let types = [
        3, // 3 types
        0x60, 1, 0x7f, 1, 0x7f, // type 0
        0x60, 2, 0x7f, 0x7f, 0, // type 1
        0x60, 2, 0x7f, 0x7f, 1, 0x7f, // type 2
    ];
    push_section(&mut module, 1, &types);

    // Function section: 4 functions with type indices [0, 1, 2, 2].
    push_section(&mut module, 3, &[4, 0, 1, 2, 2]);

    // Memory section: 1 memory, min=1 page (64 KiB).
    push_section(&mut module, 5, &[1, 0x00, 1]);

    // Export section: memory + 4 guest ABI functions.
    let mut exports = vec![5];
    push_name(&mut exports, "memory");
    exports.extend_from_slice(&[0x02, 0]);
    push_name(&mut exports, "corvid_alloc");
    exports.extend_from_slice(&[0x00, 0]);
    push_name(&mut exports, "corvid_dealloc");
    exports.extend_from_slice(&[0x00, 1]);
    push_name(&mut exports, "corvid_init");
    exports.extend_from_slice(&[0x00, 2]);
    push_name(&mut exports, "corvid_on_event");
    exports.extend_from_slice(&[0x00, 3]);
    push_section(&mut module, 7, &exports);

    // Code section:
    // func 0 (alloc): return 1024
    // func 1 (dealloc): noop
    // func 2 (init): return 0
    // func 3 (on_event): return 0
    let code = [
        4, // 4 bodies
        5, 0, 0x41, 0x80, 0x08, 0x0b, // i32.const 1024; end
        2, 0, 0x0b, // end
        4, 0, 0x41, 0x00, 0x0b, // i32.const 0; end
        4, 0, 0x41, 0x00, 0x0b, // i32.const 0; end
    ];
    push_section(&mut module, 10, &code);

    // Custom section ("tag") so in-place updates change the file hash.
    let mut custom = Vec::new();
    push_name(&mut custom, "tag");
    custom.extend_from_slice(tag);
    push_section(&mut module, 0, &custom);

    module
}

fn write_wasm_plugin(plugins_dir: &Path, folder: &str, id: &str, wasm_bytes: &[u8]) {
    let dir = plugins_dir.join(folder);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("mod.wasm"), wasm_bytes).unwrap();
    std::fs::write(
        dir.join("plugin.json"),
        format!(
            r#"{{
                "schema_version": 1,
                "id": "{id}",
                "name": "{id}",
                "version": "0.1.0",
                "publisher": "corvid",
                "kind": ["background-service"],
                "runtime": "wasm",
                "min_corvid_version": "0.26.0",
                "entrypoint": {{ "wasm": "mod.wasm" }}
            }}"#
        ),
    )
    .unwrap();
}

#[test]
fn supervisor_shares_single_wasm_worker_reloads_modified_module_and_stops_when_idle() {
    let dir = tempfile::tempdir().unwrap();
    let ext_dir = dir.path().join("ext");
    let plugins_dir = dir.path().join("plugins");

    write_wasm_plugin(
        &plugins_dir,
        "alpha",
        "corvid.alpha",
        &build_noop_wasm(b"v1"),
    );
    write_wasm_plugin(&plugins_dir, "beta", "corvid.beta", &build_noop_wasm(b"v1"));

    let (handle, registry, _server) = start_extension_server(&ext_dir, &plugins_dir);
    let worker_bin = PathBuf::from(env!("CARGO_BIN_EXE_corvid-wasm-host"));
    let mut supervisor = PluginSupervisor::default().with_wasm_host_binary(worker_bin);
    supervisor.set_extension_handle(handle.clone());

    assert_eq!(supervisor.wasm_worker_pid(), None);
    let errs = supervisor.spawn_background_services(&registry, &ext_dir);
    assert!(
        errs.is_empty(),
        "unexpected spawn errors: {:?}",
        errs.iter()
            .map(|(id, e)| format!("{id}: {e:#}"))
            .collect::<Vec<_>>()
    );

    // Both WASM plugins share ONE single worker process.
    let worker_pid = supervisor
        .wasm_worker_pid()
        .expect("wasm worker should be running");
    assert!(supervisor.is_running("corvid.alpha"));
    assert!(supervisor.is_running("corvid.beta"));
    assert!(handle.is_connected("corvid.alpha"));
    assert!(handle.is_connected("corvid.beta"));

    // Modify alpha.wasm bytes in place and reconcile: alpha reloads while beta stays in the same worker.
    let alpha_wasm = plugins_dir.join("alpha").join("mod.wasm");
    std::fs::write(&alpha_wasm, build_noop_wasm(b"v2-updated")).unwrap();
    let updated_registry = ExtensionRegistry::from_discovered(discover_in_dirs(
        &[],
        std::slice::from_ref(&plugins_dir),
    ));
    let changed = supervisor.changed_or_disabled_ids(&updated_registry);
    assert_eq!(changed, vec!["corvid.alpha".to_owned()]);

    let reconcile_errs = supervisor.reconcile_with_grace(
        &updated_registry,
        &ext_dir,
        &HashSet::new(),
        Duration::from_millis(500),
    );
    assert!(
        reconcile_errs.is_empty(),
        "unexpected reconcile errors: {:?}",
        reconcile_errs
            .iter()
            .map(|(id, e)| format!("{id}: {e:#}"))
            .collect::<Vec<_>>()
    );
    assert_eq!(supervisor.wasm_worker_pid(), Some(worker_pid));
    assert!(supervisor.is_running("corvid.alpha"));
    assert!(supervisor.is_running("corvid.beta"));

    // Wait briefly for alpha's reloaded bridge to register.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !handle.is_connected("corvid.alpha") && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(handle.is_connected("corvid.alpha"));
    assert!(handle.is_connected("corvid.beta"));

    // Stop alpha: worker remains alive for beta.
    supervisor.stop_plugin_graceful("corvid.alpha", Duration::from_millis(200));
    assert_eq!(supervisor.wasm_worker_pid(), Some(worker_pid));
    assert!(supervisor.is_running("corvid.beta"));

    // Stop beta: idle worker shuts down automatically.
    supervisor.stop_plugin_graceful("corvid.beta", Duration::from_millis(200));
    assert_eq!(supervisor.wasm_worker_pid(), None);
    assert!(!supervisor.has_children());
}
