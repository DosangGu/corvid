use std::collections::BTreeMap;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use corvid_ai_agents::intelligence::{AgentSnapshot, ResumableSessionEntry, TOPIC_AGENTS_UPDATED};
use corvid_ai_agents::{AI_AGENTS_SERVICE_ID, AI_SESSIONS_SERVICE_ID, LAUNCH_AGENT_ACTION};
use corvid_extension_host::{
    ExtensionHostEvent, ExtensionRegistry, ExtensionServer, PluginPermission, PluginScope,
    PluginSupervisor,
};
use corvid_hub::{
    HostSnapshot, HubAgentKey, HubAgentRecord, HubAttentionKey, HubAttentionRecord, HubServer,
    HubTerminalKey, HubTerminalRecord, ProgramResumeInfo, UnavailableActions,
};
use corvid_plugin_sdk::{HostClient, HostEvent};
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
    let run_a = Uuid::new_v4();
    let key_a = HubAgentKey {
        host_id: host_a,
        epoch: epoch_a,
        agent_run_id: run_a,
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
            agents: BTreeMap::from([(
                key_a,
                HubAgentRecord {
                    key: key_a,
                    terminal_id: Uuid::new_v4(),
                    workspace_id: Uuid::new_v4(),
                    tab_id: Uuid::new_v4(),
                    pane_id: Uuid::new_v4(),
                    provider: 1,
                    provider_id: Some("claude".to_owned()),
                    badge: 3,
                    pending_requests: 1,
                    unverified_requests: 0,
                    terminal_available: true,
                    session_title: Some("Claude Code".to_owned()),
                    program_status: None,
                    program_resume: None,
                    last_observed_unix_ms: Some(1_000_000),
                    response_observed_unix_ms: None,
                },
            )]),
            attention: BTreeMap::from([(
                HubAttentionKey {
                    host_id: host_a,
                    epoch: epoch_a,
                    agent_run_id: run_a,
                    attention_id: "att-1".to_owned(),
                },
                HubAttentionRecord {
                    key: HubAttentionKey {
                        host_id: host_a,
                        epoch: epoch_a,
                        agent_run_id: run_a,
                        attention_id: "att-1".to_owned(),
                    },
                    reason: 1,
                    created_unix_ms: 1_000_000,
                    provider: 1,
                    provider_id: Some("claude".to_owned()),
                    session_title: Some("Claude Code".to_owned()),
                    acknowledged: false,
                },
            )]),
            terminals: BTreeMap::from([(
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
                        provider_id: Some("claude".to_owned()),
                        arg_count: 2,
                        osc_7577: true,
                    }),
                    reported_directory: None,
                    execution_context: None,
                    user_vars: Vec::new(),
                },
            )]),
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

    // 2. Verify Ctrl+] a (launch_agent) emits LauncherPresented with builtin providers.
    ext_handle
        .invoke_action("corvid.ai-agents", LAUNCH_AGENT_ACTION.into())
        .unwrap();
    let launcher = loop {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for LauncherPresented"
        );
        if let Ok(ExtensionHostEvent::LauncherPresented(launcher)) = ext_events.recv_blocking() {
            break launcher;
        }
    };
    assert_eq!(launcher.leader_key.as_deref(), Some("a"));
    let ids: Vec<&str> = launcher
        .items
        .iter()
        .map(|item| item.provider_id.as_str())
        .collect();
    assert_eq!(ids, vec!["claude", "codex", "antigravity"]);

    // 3. Verify live Hub update streams a Deck card snapshot over agents.updated.
    let host_b = Uuid::new_v4();
    let epoch_b = Uuid::new_v4();
    let run_b = Uuid::new_v4();
    let key_b = HubAgentKey {
        host_id: host_b,
        epoch: epoch_b,
        agent_run_id: run_b,
    };
    hub_handle.upsert_host_snapshot(
        host_b,
        "remote".to_owned(),
        HostSnapshot {
            epoch: epoch_b,
            sequence: 1,
            agents: BTreeMap::from([(
                key_b,
                HubAgentRecord {
                    key: key_b,
                    terminal_id: Uuid::new_v4(),
                    workspace_id: Uuid::new_v4(),
                    tab_id: Uuid::new_v4(),
                    pane_id: Uuid::new_v4(),
                    provider: 2,
                    provider_id: Some("codex".to_owned()),
                    badge: 4,
                    pending_requests: 0,
                    unverified_requests: 0,
                    terminal_available: true,
                    session_title: Some("Codex".to_owned()),
                    program_status: None,
                    program_resume: None,
                    last_observed_unix_ms: Some(1_000_100),
                    response_observed_unix_ms: None,
                },
            )]),
            attention: BTreeMap::new(),
            terminals: BTreeMap::new(),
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
    let _ = ext_handle.retire_plugin("corvid.ai-agents", None);
    supervisor.stop_plugin("corvid.ai-agents");
    drop(supervisor);
    drop(consumer);
    drop(ext_stop_tx);
    ext_thread.join().unwrap().unwrap();
    drop(hub_stop_tx);
    hub_thread.join().unwrap().unwrap();
}
