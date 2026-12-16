use std::collections::BTreeMap;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use corvid_ai_agents::intelligence::{
    AgentSnapshot, ResolvedPaneResume, ResumableSessionEntry, TOPIC_AGENTS_UPDATED,
};
use corvid_ai_agents::sessions::SavedSessionRecord;
use corvid_ai_agents::{AI_AGENTS_SERVICE_ID, AI_SESSIONS_SERVICE_ID};
use corvid_extension_host::{
    ExtensionHostEvent, ExtensionRegistry, ExtensionServer, PluginPermission, PluginScope,
    PluginSupervisor,
};
use corvid_hub::{
    HostSnapshot, HubAttentionKey, HubAttentionRecord, HubServer, HubTerminalKey,
    HubTerminalRecord, ProgramResumeInfo, UnavailableActions,
};
use corvid_plugin_sdk::{HostClient, HostEvent};
use corvid_protocol::wire::{ProgramPhase, ProgramStatus, ReportedDirectory, UserVar};
use uuid::Uuid;

#[test]
fn packaged_ai_agents_binary_serves_launcher_and_deck_cards_from_clean_install() {
    let dir = tempfile::tempdir().unwrap();
    let install_dir = dir.path().join("install");
    let plugins_dir = install_dir.join("plugins");
    let user_plugins_dir = dir.path().join("user-plugins");
    let ai_agents_dir = plugins_dir.join("ai-agents");
    let agent_deck_dir = plugins_dir.join("agent-deck");
    let sessions_consumer_dir = user_plugins_dir.join("sessions-consumer");
    let hub_dir = dir.path().join("hub");
    let ext_dir = dir.path().join("ext");

    std::fs::create_dir_all(&ai_agents_dir).unwrap();
    std::fs::create_dir_all(&agent_deck_dir).unwrap();
    std::fs::create_dir_all(&sessions_consumer_dir).unwrap();

    // Stage a clean packaged layout outside target/ with only the installed files.
    let bin_name = if cfg!(windows) {
        "corvid-ai-agents.exe"
    } else {
        "corvid-ai-agents"
    };
    let installed_bin = ai_agents_dir.join(bin_name);
    std::fs::copy(env!("CARGO_BIN_EXE_corvid-ai-agents"), &installed_bin).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&installed_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    std::fs::write(
        ai_agents_dir.join("plugin.json"),
        include_str!("../plugin.json"),
    )
    .unwrap();
    std::fs::write(
        agent_deck_dir.join("plugin.json"),
        include_str!("../../agent-deck/plugin.json"),
    )
    .unwrap();
    std::fs::write(
        sessions_consumer_dir.join("plugin.json"),
        r#"{
            "schema_version": 1,
            "id": "community.sessions-consumer",
            "name": "Sessions Consumer",
            "version": "0.1.0",
            "publisher": "community",
            "trust": "user",
            "kind": ["ui-surface"],
            "scope": ["local"],
            "min_corvid_version": "0.15.0",
            "entrypoint": { "unix": "sessions-consumer" },
            "requires": ["ai.sessions.v1"],
            "permissions": ["service.consume", "ui.surface"]
        }"#,
    )
    .unwrap();

    let registry = ExtensionRegistry::discover_in_dirs_for_scope(
        &[plugins_dir],
        &[user_plugins_dir],
        None,
        PluginScope::Local,
    );
    let ai_plugin = registry
        .plugins()
        .iter()
        .find(|p| p.manifest.id == "corvid.ai-agents")
        .expect("corvid.ai-agents should be discovered from packaged plugins dir");
    assert_eq!(
        ai_plugin.executable.as_deref(),
        Some(installed_bin.as_path())
    );
    let plan = registry.startup_order_for_scope(Some(PluginScope::Local));
    assert!(plan.blocked.is_empty());
    assert_eq!(
        plan.ordered_plugin_ids[..2],
        [
            "corvid.ai-agents".to_owned(),
            "corvid.agent-deck".to_owned()
        ]
    );

    // Start HubServer with an initial live agent + attention item.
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

    let host_a = Uuid::new_v4();
    let epoch_a = Uuid::new_v4();
    let term_a = Uuid::new_v4();
    let pane_a = Uuid::new_v4();
    let term_a_key = HubTerminalKey {
        host_id: host_a,
        epoch: epoch_a,
        pane_id: pane_a,
    };
    let empty_ws = Uuid::new_v4();
    let empty_tab = Uuid::new_v4();
    let empty_pane = Uuid::new_v4();
    let empty_term_key = HubTerminalKey {
        host_id: host_a,
        epoch: epoch_a,
        pane_id: empty_pane,
    };
    hub_handle.upsert_host_snapshot(
        host_a,
        "local".to_owned(),
        HostSnapshot {
            epoch: epoch_a,
            sequence: 1,
            attention: BTreeMap::from([(
                HubAttentionKey {
                    host_id: host_a,
                    epoch: epoch_a,
                    terminal_id: term_a,
                    attention_id: "att-1".to_owned(),
                },
                HubAttentionRecord {
                    key: HubAttentionKey {
                        host_id: host_a,
                        epoch: epoch_a,
                        terminal_id: term_a,
                        attention_id: "att-1".to_owned(),
                    },
                    reason: 1,
                    created_unix_ms: 1_000_000,
                    app_id: Some("claude".to_owned()),
                    session_title: Some("Claude Code".to_owned()),
                    acknowledged: false,
                },
            )]),
            terminals: BTreeMap::from([
                (
                    term_a_key,
                    HubTerminalRecord {
                        key: term_a_key,
                        terminal_id: Some(term_a),
                        workspace_id: Uuid::new_v4(),
                        tab_id: Uuid::new_v4(),
                        pane_title: Some("Claude Code".to_owned()),
                        is_live: true,
                        program_status: Some(ProgramStatus {
                            phase: ProgramPhase::Blocked as i32,
                            app: "claude".into(),
                            osc_7501: true,
                            ..Default::default()
                        }),
                        program_resume: None,
                        reported_directory: None,
                        execution_context: None,
                        user_vars: Vec::new(),
                        program_observed_unix_ms: Some(1_000_000),
                        response_observed_unix_ms: None,
                        response_pending: false,
                    },
                ),
                (
                    empty_term_key,
                    HubTerminalRecord {
                        key: empty_term_key,
                        terminal_id: None,
                        workspace_id: empty_ws,
                        tab_id: empty_tab,
                        pane_title: Some("Rebooted Claude".to_owned()),
                        is_live: false,
                        program_status: None,
                        program_resume: Some(ProgramResumeInfo {
                            program: "claude".to_owned(),
                            cwd: Some("/work/repo".to_owned()),
                            reported_unix_secs: 1_700_000_000,
                            arg_count: 2,
                            osc_7577: true,
                        }),
                        reported_directory: None,
                        execution_context: None,
                        user_vars: Vec::new(),
                        program_observed_unix_ms: None,
                        response_observed_unix_ms: None,
                        response_pending: false,
                    },
                ),
            ]),
        },
    );

    // Start ExtensionServer and spawn the packaged corvid-ai-agents binary via PluginSupervisor.
    let (ext_server, ext_handle, ext_events) =
        ExtensionServer::new(&ext_dir, registry.clone(), Uuid::new_v4(), Uuid::new_v4()).unwrap();
    ext_handle.set_hub(hub_handle.clone(), Arc::new(UnavailableActions));
    let (ext_stop_tx, ext_stop_rx) = async_channel::bounded(1);
    let (ext_ready_tx, ext_ready_rx) = async_channel::bounded(1);
    let ext_thread = std::thread::spawn(move || {
        compio::runtime::Runtime::new()
            .unwrap()
            .block_on(ext_server.run(ext_stop_rx, Some(ext_ready_tx)))
    });
    ext_ready_rx.recv_blocking().unwrap();

    let mut supervisor = PluginSupervisor::with_scope(PluginScope::Local);
    supervisor.set_extension_handle(ext_handle.clone());
    let spawn_errors = supervisor.spawn_background_services(&registry, &ext_dir);
    assert!(
        spawn_errors.is_empty(),
        "unexpected spawn errors: {spawn_errors:?}"
    );

    // 1. Wait for packaged worker to connect and verify service registration.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for corvid.ai-agents to connect"
        );
        if let Ok(ExtensionHostEvent::PluginConnected { ref plugin_id, .. }) =
            ext_events.recv_blocking()
            && plugin_id == "corvid.ai-agents"
        {
            break;
        }
    }

    let (consumer, cons_events) = HostClient::connect(
        &ext_dir,
        "corvid.agent-deck",
        env!("CARGO_PKG_VERSION"),
        &[PluginPermission::ServiceConsume],
    )
    .unwrap();
    consumer
        .subscribe_service(AI_AGENTS_SERVICE_ID, &[TOPIC_AGENTS_UPDATED])
        .unwrap();

    // Poll briefly until RegisterService completes on the newly spawned child process.
    let initial_snapshot: AgentSnapshot = loop {
        match consumer.call_service_json(AI_AGENTS_SERVICE_ID, "get_snapshot", &()) {
            Ok(snap) => break snap,
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(25)),
            Err(err) => panic!("ai.agents.v1 get_snapshot failed: {err:#}"),
        }
    };
    assert_eq!(initial_snapshot.agents.len(), 1);
    assert_eq!(initial_snapshot.agents[0].provider_id, "claude");
    assert_eq!(initial_snapshot.agents[0].unseen_attention, 1);

    let (sessions_consumer, _sessions_events) = HostClient::connect(
        &ext_dir,
        "community.sessions-consumer",
        "0.1.0",
        &[PluginPermission::ServiceConsume],
    )
    .unwrap();
    let resumable_sessions: Vec<ResumableSessionEntry> = sessions_consumer
        .call_service_json(AI_SESSIONS_SERVICE_ID, "list_resumable_sessions", &())
        .unwrap();
    assert_eq!(resumable_sessions.len(), 1);
    assert_eq!(resumable_sessions[0].pane_id, empty_pane);
    assert!(!resumable_sessions[0].is_live);
    assert!(resumable_sessions[0].terminal_id.is_none());
    assert_eq!(resumable_sessions[0].resume.program, "claude");
    assert!(resumable_sessions[0].resume.osc_7577);
    drop(sessions_consumer);

    // 2. Verify dynamic per-agent launch commands are registered and launch directly.
    loop {
        if ext_handle
            .command_entries()
            .iter()
            .any(|cmd| cmd.plugin_id == "corvid.ai-agents")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for dynamic ai-agents commands"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let cmds = ext_handle.command_entries();
    let ids: Vec<&str> = cmds
        .iter()
        .filter(|cmd| cmd.plugin_id == "corvid.ai-agents")
        .map(|cmd| cmd.command_id.as_str())
        .collect();
    assert_eq!(
        ids,
        vec!["launch-claude", "launch-codex", "launch-antigravity"]
    );

    for (action_id, expected_label, expected_argv) in [
        ("launch-claude", "Claude Code", vec!["claude".to_owned()]),
        ("launch-codex", "Codex", vec!["codex".to_owned()]),
        ("launch-antigravity", "Antigravity", vec!["agy".to_owned()]),
    ] {
        ext_handle
            .invoke_or_queue_action("corvid.ai-agents", action_id.into())
            .unwrap();
        let launch = loop {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for PaneLaunchRequested"
            );
            if let Ok(corvid_extension_host::ExtensionHostEvent::PaneLaunchRequested(launch)) =
                ext_events.recv_blocking()
            {
                break launch;
            }
        };
        assert_eq!(launch.label, expected_label);
        assert_eq!(launch.argv, expected_argv);
        assert_eq!(
            launch.target,
            corvid_extension_host::PluginLaunchTarget::NewTab
        );
    }

    // 3. Verify live Hub update streams a Deck card snapshot over agents.updated.
    let host_b = Uuid::new_v4();
    let epoch_b = Uuid::new_v4();
    let term_b = Uuid::new_v4();
    let term_b_key = HubTerminalKey {
        host_id: host_b,
        epoch: epoch_b,
        pane_id: Uuid::new_v4(),
    };
    hub_handle.upsert_host_snapshot(
        host_b,
        "remote".to_owned(),
        HostSnapshot {
            epoch: epoch_b,
            sequence: 1,
            attention: BTreeMap::new(),
            terminals: BTreeMap::from([(
                term_b_key,
                HubTerminalRecord {
                    key: term_b_key,
                    terminal_id: Some(term_b),
                    workspace_id: Uuid::new_v4(),
                    tab_id: Uuid::new_v4(),
                    pane_title: Some("Codex".to_owned()),
                    is_live: true,
                    program_status: Some(ProgramStatus {
                        phase: ProgramPhase::Working as i32,
                        app: "codex".into(),
                        osc_7501: true,
                        ..Default::default()
                    }),
                    program_resume: None,
                    reported_directory: None,
                    execution_context: None,
                    user_vars: Vec::new(),
                    program_observed_unix_ms: Some(1_000_100),
                    response_observed_unix_ms: None,
                    response_pending: false,
                },
            )]),
        },
    );

    let updated_snapshot: AgentSnapshot = loop {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for live agents.updated event"
        );
        if let Some(HostEvent::ServiceEvent(ev)) = cons_events.next()
            && ev.service_id == AI_AGENTS_SERVICE_ID
            && ev.topic == TOPIC_AGENTS_UPDATED
        {
            let snap: AgentSnapshot = serde_json::from_slice(&ev.payload_json).unwrap();
            if snap.agents.len() == 2 {
                break snap;
            }
        }
    };
    assert_eq!(updated_snapshot.hosts.len(), 2);

    // Clean shutdown.
    let _ = hub_handle;
    let _ = ext_handle.retire_plugin("corvid.ai-agents");
    supervisor.stop_plugin_graceful("corvid.ai-agents", std::time::Duration::from_millis(200));
    drop(supervisor);
    drop(consumer);
    drop(ext_stop_tx);
    ext_thread.join().unwrap().unwrap();
    drop(hub_stop_tx);
    hub_thread.join().unwrap().unwrap();
}

#[test]
fn packaged_ai_agents_persists_saved_sessions_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let plugins_dir = dir.path().join("plugins");
    let user_plugins_dir = dir.path().join("user-plugins");
    let ai_agents_dir = plugins_dir.join("ai-agents");
    let sessions_consumer_dir = user_plugins_dir.join("sessions-consumer");
    let hub_dir = dir.path().join("hub");
    let ext_dir = dir.path().join("ext");
    let storage_dir = dir.path().join("storage");

    std::fs::create_dir_all(&ai_agents_dir).unwrap();
    std::fs::create_dir_all(&sessions_consumer_dir).unwrap();
    let bin_name = if cfg!(windows) {
        "corvid-ai-agents.exe"
    } else {
        "corvid-ai-agents"
    };
    let installed_bin = ai_agents_dir.join(bin_name);
    std::fs::copy(env!("CARGO_BIN_EXE_corvid-ai-agents"), &installed_bin).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&installed_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        ai_agents_dir.join("plugin.json"),
        include_str!("../plugin.json"),
    )
    .unwrap();
    std::fs::write(
        sessions_consumer_dir.join("plugin.json"),
        r#"{
            "schema_version": 1,
            "id": "community.sessions-consumer",
            "name": "Sessions Consumer",
            "version": "0.1.0",
            "publisher": "community",
            "trust": "user",
            "kind": ["ui-surface"],
            "scope": ["local"],
            "min_corvid_version": "0.15.0",
            "entrypoint": { "unix": "sessions-consumer" },
            "requires": ["ai.sessions.v1"],
            "permissions": ["service.consume", "ui.surface"]
        }"#,
    )
    .unwrap();

    let registry = ExtensionRegistry::discover_in_dirs_for_scope(
        &[plugins_dir],
        &[user_plugins_dir],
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
    let epoch_1 = Uuid::new_v4();
    let ws = Uuid::new_v4();
    let tab = Uuid::new_v4();
    let pane_7501 = Uuid::new_v4();
    let pane_user_var = Uuid::new_v4();

    hub_handle.upsert_host_snapshot(
        host_id,
        "local".to_owned(),
        HostSnapshot {
            epoch: epoch_1,
            sequence: 1,
            attention: BTreeMap::new(),
            terminals: BTreeMap::from([
                (
                    HubTerminalKey {
                        host_id,
                        epoch: epoch_1,
                        pane_id: pane_7501,
                    },
                    HubTerminalRecord {
                        key: HubTerminalKey {
                            host_id,
                            epoch: epoch_1,
                            pane_id: pane_7501,
                        },
                        terminal_id: Some(Uuid::new_v4()),
                        workspace_id: ws,
                        tab_id: tab,
                        pane_title: Some("Claude OSC 7501".into()),
                        is_live: true,
                        program_status: Some(ProgramStatus {
                            phase: ProgramPhase::Working as i32,
                            app: "claude".into(),
                            osc_7501: true,
                            session_id: Some("ses_e2e_7501".into()),
                            ..Default::default()
                        }),
                        program_resume: None,
                        reported_directory: Some(ReportedDirectory {
                            host: None,
                            path: "/work/e2e-claude".into(),
                        }),
                        execution_context: None,
                        user_vars: Vec::new(),
                        program_observed_unix_ms: None,
                        response_observed_unix_ms: None,
                        response_pending: false,
                    },
                ),
                (
                    HubTerminalKey {
                        host_id,
                        epoch: epoch_1,
                        pane_id: pane_user_var,
                    },
                    HubTerminalRecord {
                        key: HubTerminalKey {
                            host_id,
                            epoch: epoch_1,
                            pane_id: pane_user_var,
                        },
                        terminal_id: Some(Uuid::new_v4()),
                        workspace_id: ws,
                        tab_id: tab,
                        pane_title: Some("Codex UserVar".into()),
                        is_live: true,
                        program_status: None,
                        program_resume: None,
                        reported_directory: Some(ReportedDirectory {
                            host: None,
                            path: "/work/e2e-codex".into(),
                        }),
                        execution_context: None,
                        user_vars: vec![
                            UserVar {
                                key: "corvid_provider_id".into(),
                                value: "codex".into(),
                            },
                            UserVar {
                                key: "corvid_session_id".into(),
                                value: "ses_e2e_codex".into(),
                            },
                        ],
                        program_observed_unix_ms: None,
                        response_observed_unix_ms: None,
                        response_pending: false,
                    },
                ),
            ]),
        },
    );

    // Boot 1: ExtensionServer with private storage directory; verify SavedSession capture & RPCs.
    {
        let (ext_server, ext_handle, ext_events) = ExtensionServer::new_with_storage_dir(
            &ext_dir,
            &storage_dir,
            registry.clone(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        )
        .unwrap();
        ext_handle.set_hub(hub_handle.clone(), Arc::new(UnavailableActions));
        let (ext_stop_tx, ext_stop_rx) = async_channel::bounded(1);
        let (ext_ready_tx, ext_ready_rx) = async_channel::bounded(1);
        let ext_thread = std::thread::spawn(move || {
            compio::runtime::Runtime::new()
                .unwrap()
                .block_on(ext_server.run(ext_stop_rx, Some(ext_ready_tx)))
        });
        ext_ready_rx.recv_blocking().unwrap();

        let mut supervisor = PluginSupervisor::with_scope(PluginScope::Local);
        supervisor.set_extension_handle(ext_handle.clone());
        assert!(
            supervisor
                .spawn_background_services(&registry, &ext_dir)
                .is_empty()
        );

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(Instant::now() < deadline);
            if let Ok(ExtensionHostEvent::PluginConnected { ref plugin_id, .. }) =
                ext_events.recv_blocking()
                && plugin_id == "corvid.ai-agents"
            {
                break;
            }
        }

        ext_handle.set_require_auth_token(false);
        let (consumer, _events) = HostClient::connect(
            &ext_dir,
            "community.sessions-consumer",
            "0.1.0",
            &[PluginPermission::ServiceConsume],
        )
        .unwrap();
        let saved: Vec<SavedSessionRecord> = loop {
            match consumer.call_service_json::<_, Vec<SavedSessionRecord>>(
                AI_SESSIONS_SERVICE_ID,
                "list_saved_sessions",
                &serde_json::json!({ "host_id": host_id }),
            ) {
                Ok(list) if list.len() == 2 => break list,
                _ if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(25)),
                Err(err) => panic!("list_saved_sessions failed: {err:#}"),
                Ok(list) => panic!("expected 2 saved sessions, got {list:?}"),
            }
        };
        assert!(
            saved
                .iter()
                .any(|s| s.pane_id == pane_7501 && s.session_id == "ses_e2e_7501")
        );
        assert!(
            saved
                .iter()
                .any(|s| s.pane_id == pane_user_var && s.session_id == "ses_e2e_codex")
        );

        let _ = ext_handle.retire_plugin("corvid.ai-agents");
        supervisor.stop_plugin_graceful("corvid.ai-agents", std::time::Duration::from_millis(200));
        drop(supervisor);
        drop(consumer);
        drop(ext_stop_tx);
        ext_thread.join().unwrap().unwrap();
    }

    // Simulate daemon restart: new epoch with empty terminals in Hub.
    let epoch_2 = Uuid::new_v4();
    hub_handle.upsert_host_snapshot(
        host_id,
        "local".to_owned(),
        HostSnapshot {
            epoch: epoch_2,
            sequence: 2,
            attention: BTreeMap::new(),
            terminals: BTreeMap::new(),
        },
    );

    // Boot 2: fresh ExtensionServer + corvid-ai-agents reading the same storage_dir.
    {
        let ext_dir_2 = dir.path().join("ext-2");
        let (ext_server, ext_handle, ext_events) = ExtensionServer::new_with_storage_dir(
            &ext_dir_2,
            &storage_dir,
            registry.clone(),
            Uuid::new_v4(),
            Uuid::new_v4(),
        )
        .unwrap();
        ext_handle.set_hub(hub_handle.clone(), Arc::new(UnavailableActions));
        let (ext_stop_tx, ext_stop_rx) = async_channel::bounded(1);
        let (ext_ready_tx, ext_ready_rx) = async_channel::bounded(1);
        let ext_thread = std::thread::spawn(move || {
            compio::runtime::Runtime::new()
                .unwrap()
                .block_on(ext_server.run(ext_stop_rx, Some(ext_ready_tx)))
        });
        ext_ready_rx.recv_blocking().unwrap();

        let mut supervisor = PluginSupervisor::with_scope(PluginScope::Local);
        supervisor.set_extension_handle(ext_handle.clone());
        assert!(
            supervisor
                .spawn_background_services(&registry, &ext_dir_2)
                .is_empty()
        );

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            assert!(Instant::now() < deadline);
            if let Ok(ExtensionHostEvent::PluginConnected { ref plugin_id, .. }) =
                ext_events.recv_blocking()
                && plugin_id == "corvid.ai-agents"
            {
                break;
            }
        }

        ext_handle.set_require_auth_token(false);
        let (consumer, _events) = HostClient::connect(
            &ext_dir_2,
            "community.sessions-consumer",
            "0.1.0",
            &[PluginPermission::ServiceConsume],
        )
        .unwrap();
        let sessions: Vec<ResumableSessionEntry> = loop {
            match consumer.call_service_json(AI_SESSIONS_SERVICE_ID, "list_resumable_sessions", &())
            {
                Ok(list) => break list,
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(25))
                }
                Err(err) => panic!("list_resumable_sessions failed after restart: {err:#}"),
            }
        };
        assert_eq!(sessions.len(), 2);
        let claude_entry = sessions.iter().find(|s| s.pane_id == pane_7501).unwrap();
        assert!(!claude_entry.is_live);
        assert!(claude_entry.terminal_id.is_none());
        assert!(!claude_entry.resume.osc_7577);
        assert_eq!(claude_entry.session_id.as_deref(), Some("ses_e2e_7501"));
        assert_eq!(claude_entry.resume.cwd.as_deref(), Some("/work/e2e-claude"));

        let resolved: ResolvedPaneResume = consumer
            .call_service_json(
                AI_SESSIONS_SERVICE_ID,
                "resolve_pane_resume",
                &serde_json::json!({ "host_id": host_id, "pane_id": pane_7501 }),
            )
            .unwrap();
        match resolved {
            ResolvedPaneResume::SavedSession { cwd, spec, .. } => {
                assert_eq!(cwd.as_deref(), Some("/work/e2e-claude"));
                assert_eq!(spec.program, "claude");
                assert_eq!(spec.argv, vec!["--resume", "ses_e2e_7501"]);
            }
            other => panic!("expected SavedSession resolution, got {other:?}"),
        }

        let forget_res: serde_json::Value = consumer
            .call_service_json(
                AI_SESSIONS_SERVICE_ID,
                "forget_saved_session",
                &serde_json::json!({ "host_id": host_id, "pane_id": pane_7501 }),
            )
            .unwrap();
        assert_eq!(forget_res["removed"], true);
        let remaining: Vec<SavedSessionRecord> = consumer
            .call_service_json(AI_SESSIONS_SERVICE_ID, "list_saved_sessions", &())
            .unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].pane_id, pane_user_var);

        let _ = ext_handle.retire_plugin("corvid.ai-agents");
        supervisor.stop_plugin_graceful("corvid.ai-agents", std::time::Duration::from_millis(200));
        drop(supervisor);
        drop(consumer);
        drop(ext_stop_tx);
        ext_thread.join().unwrap().unwrap();
    }

    let _ = hub_handle;
    drop(hub_stop_tx);
    hub_thread.join().unwrap().unwrap();
}
