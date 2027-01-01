use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use corvid_ai_agents::{REQUIRED_PERMISSIONS, run_with_client};
use corvid_extension_host::{
    ExtensionHostMediator, ExtensionRegistry, ExtensionServer, PluginScope,
};
use corvid_hub::{HostSnapshot, HubServer, HubTerminalKey, HubTerminalRecord, UnavailableActions};
use corvid_plugin_sdk::HostClient;
use corvid_protocol::ProtocolFault;
use corvid_protocol::wire::{
    ClearPaneResume, ProgramPhase, ProgramStatus, RegisterPaneResume, TerminalProcessInfo,
    WorkspaceGitQueryRequest, WorkspaceGitQueryResponse, WorkspaceListDirRequest,
    WorkspaceListDirResponse, WorkspaceReadFileRequest, WorkspaceReadFileResponse,
};
use uuid::Uuid;

#[derive(Default)]
struct RecordingMediator {
    registered: Mutex<Vec<(String, RegisterPaneResume)>>,
    cleared: Mutex<Vec<(String, ClearPaneResume)>>,
}

impl ExtensionHostMediator for RecordingMediator {
    fn register_pane_resume(
        &self,
        plugin_id: &str,
        req: RegisterPaneResume,
    ) -> Result<(), ProtocolFault> {
        self.registered
            .lock()
            .unwrap()
            .push((plugin_id.to_owned(), req));
        Ok(())
    }

    fn clear_pane_resume(
        &self,
        plugin_id: &str,
        req: ClearPaneResume,
    ) -> Result<(), ProtocolFault> {
        self.cleared
            .lock()
            .unwrap()
            .push((plugin_id.to_owned(), req));
        Ok(())
    }

    fn workspace_read_file(
        &self,
        _req: WorkspaceReadFileRequest,
    ) -> Result<WorkspaceReadFileResponse, ProtocolFault> {
        unreachable!()
    }

    fn workspace_list_dir(
        &self,
        _req: WorkspaceListDirRequest,
    ) -> Result<WorkspaceListDirResponse, ProtocolFault> {
        unreachable!()
    }

    fn workspace_git_query(
        &self,
        _req: WorkspaceGitQueryRequest,
    ) -> Result<WorkspaceGitQueryResponse, ProtocolFault> {
        unreachable!()
    }
}

#[test]
fn ai_agents_registers_and_clears_pane_resume_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let plugins_dir = dir.path().join("plugins");
    let ai_agents_dir = plugins_dir.join("ai-agents");
    let hub_dir = dir.path().join("hub");
    let ext_dir = dir.path().join("ext");

    std::fs::create_dir_all(&ai_agents_dir).unwrap();
    std::fs::write(
        ai_agents_dir.join("plugin.json"),
        include_str!("../plugin.json"),
    )
    .unwrap();

    let registry = ExtensionRegistry::discover_in_dirs_for_scope(
        &[plugins_dir],
        &[],
        None,
        PluginScope::Local,
    );

    let (hub_server, hub_handle) = HubServer::new(
        &hub_dir,
        Uuid::new_v4(),
        Uuid::new_v4(),
        Arc::new(UnavailableActions),
    )
    .unwrap();
    let (hub_stop_tx, hub_stop_rx) = async_channel::bounded(1);
    let (hub_ready_tx, hub_ready_rx) = async_channel::bounded(1);
    let hub_thread = std::thread::spawn(move || {
        compio::runtime::Runtime::new()
            .unwrap()
            .block_on(hub_server.run(hub_stop_rx, Some(hub_ready_tx)))
    });
    hub_ready_rx.recv_blocking().unwrap();

    let host_id = Uuid::new_v4();
    let epoch = Uuid::new_v4();
    let pane_id = Uuid::new_v4();
    let term_id = Uuid::new_v4();
    let key = HubTerminalKey {
        host_id,
        epoch,
        pane_id,
    };

    hub_handle.upsert_host_snapshot(
        host_id,
        "local".to_owned(),
        HostSnapshot {
            epoch,
            sequence: 1,
            terminals: BTreeMap::from([(
                key,
                HubTerminalRecord {
                    key,
                    terminal_id: Some(term_id),
                    workspace_id: Uuid::new_v4(),
                    tab_id: Uuid::new_v4(),
                    workspace_label: None,
                    pane_title: Some("Antigravity".to_owned()),
                    is_live: true,
                    program_status: Some(ProgramStatus {
                        phase: ProgramPhase::Working as i32,
                        app: "agy".to_owned(),
                        osc_7501: true,
                        ..Default::default()
                    }),
                    program_resume: None,
                    reported_directory: None,
                    execution_context: None,
                    user_vars: Vec::new(),
                    program_status_observed_unix_ms: Some(1_000_000),
                    last_input_unix_ms: None,
                    last_notification: None,
                    process: Some(TerminalProcessInfo {
                        pid: 4321,
                        executable: "agy".to_owned(),
                        argv: vec![
                            "agy".to_owned(),
                            "--resume".to_owned(),
                            "conv_e2e_1".to_owned(),
                        ],
                        cwd: Some(if cfg!(windows) {
                            r"C:\work\repo".to_owned()
                        } else {
                            "/work/repo".to_owned()
                        }),
                    }),
                },
            )]),
        },
    );

    let mediator = Arc::new(RecordingMediator::default());
    let (ext_server, ext_handle, _ext_events) =
        ExtensionServer::new(&ext_dir, registry, Uuid::new_v4(), Uuid::new_v4()).unwrap();
    ext_handle.set_hub(hub_handle.clone(), Arc::new(UnavailableActions));
    ext_handle.set_mediator(Arc::clone(&mediator) as _);

    let (ext_stop_tx, ext_stop_rx) = async_channel::bounded(1);
    let (ext_ready_tx, ext_ready_rx) = async_channel::bounded(1);
    let ext_thread = std::thread::spawn(move || {
        compio::runtime::Runtime::new()
            .unwrap()
            .block_on(ext_server.run(ext_stop_rx, Some(ext_ready_tx)))
    });
    ext_ready_rx.recv_blocking().unwrap();

    let (client, events) = HostClient::connect(
        &ext_dir,
        "corvid.ai-agents",
        env!("CARGO_PKG_VERSION"),
        REQUIRED_PERMISSIONS,
    )
    .unwrap();
    let plugin_thread = std::thread::spawn(move || run_with_client(client, events, None));

    // Wait for RegisterPaneResume to arrive at mediator.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if !mediator.registered.lock().unwrap().is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for RegisterPaneResume RPC"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    {
        let regs = mediator.registered.lock().unwrap();
        assert_eq!(regs.len(), 1);
        assert_eq!(regs[0].0, "corvid.ai-agents");
        assert_eq!(regs[0].1.argv, vec!["agy", "--resume", "conv_e2e_1"]);
        assert_eq!(regs[0].1.pane_id, pane_id.to_string());
        assert_eq!(regs[0].1.owner_pid, Some(4321));
    }

    // Transition pane back to shell without program_status -> ClearPaneResume.
    hub_handle.upsert_host_snapshot(
        host_id,
        "local".to_owned(),
        HostSnapshot {
            epoch,
            sequence: 2,
            terminals: BTreeMap::from([(
                key,
                HubTerminalRecord {
                    key,
                    terminal_id: Some(term_id),
                    workspace_id: Uuid::new_v4(),
                    tab_id: Uuid::new_v4(),
                    workspace_label: None,
                    pane_title: Some("zsh".to_owned()),
                    is_live: true,
                    program_status: None,
                    program_resume: None,
                    reported_directory: None,
                    execution_context: None,
                    user_vars: Vec::new(),
                    program_status_observed_unix_ms: None,
                    last_input_unix_ms: None,
                    last_notification: None,
                    process: Some(TerminalProcessInfo {
                        pid: 1000,
                        executable: "zsh".to_owned(),
                        argv: vec!["-zsh".to_owned()],
                        cwd: Some(if cfg!(windows) {
                            r"C:\work\repo".to_owned()
                        } else {
                            "/work/repo".to_owned()
                        }),
                    }),
                },
            )]),
        },
    );

    let clear_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if !mediator.cleared.lock().unwrap().is_empty() {
            break;
        }
        assert!(
            Instant::now() < clear_deadline,
            "timed out waiting for ClearPaneResume RPC"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    {
        let clears = mediator.cleared.lock().unwrap();
        assert_eq!(clears.len(), 1);
        assert_eq!(clears[0].0, "corvid.ai-agents");
        assert_eq!(clears[0].1.pane_id, pane_id.to_string());
    }

    let _ = ext_stop_tx.send_blocking(());
    let _ = hub_stop_tx.send_blocking(());
    let _ = plugin_thread.join().unwrap();
    let _ = ext_thread.join().unwrap();
    let _ = hub_thread.join().unwrap();
}
