use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use corvid_extension_host::{
    ExtensionHostEvent, ExtensionRegistry, ExtensionServer, discover_in_dirs,
};
use corvid_hub::{
    HostConnectionState, HostSnapshot, HubActionHandler, HubServer, HubTerminalKey,
    HubTerminalRecord, HubTerminalTarget,
};
use corvid_plugin_sdk::{
    FocusTarget, HostClient, HostConnection, HostEvent, HubClient, HubEvent, HubTopic,
    PluginNotification, PluginNotificationAction, PluginPermission, SdkError, TerminalTarget,
};
use corvid_protocol::wire::ProgramResumeInfo;
use uuid::Uuid;

#[derive(Default)]
struct RecordingActions {
    focused: Mutex<Vec<HubTerminalTarget>>,
}

impl HubActionHandler for RecordingActions {
    fn focus_terminal(
        &self,
        target: HubTerminalTarget,
    ) -> std::result::Result<(), (String, String)> {
        self.focused.lock().unwrap().push(target);
        Ok(())
    }
}

fn sample_terminal(host_id: Uuid, epoch: Uuid, term_id: Uuid) -> HubTerminalRecord {
    HubTerminalRecord {
        key: HubTerminalKey {
            host_id,
            epoch,
            pane_id: Uuid::new_v4(),
        },
        terminal_id: Some(term_id),
        workspace_id: Uuid::new_v4(),
        tab_id: Uuid::new_v4(),
        workspace_label: None,
        pane_title: Some("Saved Claude".into()),
        is_live: false,
        program_status: None,
        program_resume: Some(ProgramResumeInfo {
            program: "claude".into(),
            cwd: Some("/work/repo".into()),
            reported_unix_secs: 1_700_000_000,
            arg_count: 2,
            osc_7577: true,
            source_plugin_id: None,
        }),
        reported_directory: None,
        execution_context: None,
        user_vars: Vec::new(),
        program_status_observed_unix_ms: Some(1000),
        last_input_unix_ms: None,
        last_notification: None,
        process: None,
    }
}

#[test]
fn hub_client_supports_sync_and_async_queries_concurrently_with_subscription() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("hub-run");

    let actions = Arc::new(RecordingActions::default());
    let (server, handle) = HubServer::new(
        &runtime,
        Uuid::new_v4(),
        Uuid::new_v4(),
        Arc::clone(&actions) as _,
    )
    .unwrap();
    let (stop_tx, stop_rx) = async_channel::bounded(1);
    let (ready_tx, ready_rx) = async_channel::bounded(1);
    let server_thread = std::thread::spawn(move || {
        compio::runtime::Runtime::new()
            .unwrap()
            .block_on(server.run(stop_rx, Some(ready_tx)))
    });
    ready_rx.recv_blocking().unwrap();

    let host_id = Uuid::new_v4();
    let epoch = Uuid::new_v4();
    let term_id = Uuid::new_v4();
    let term_record = sample_terminal(host_id, epoch, term_id);
    let term_pane = term_record.key.pane_id;
    handle.upsert_host_snapshot(
        host_id,
        "devbox".into(),
        HostSnapshot {
            epoch,
            sequence: 1,
            terminals: BTreeMap::from([(term_record.key, term_record)]),
        },
    );

    let client = HubClient::connect(&runtime, "sdk-test").unwrap();
    client.ping().unwrap();

    // Subscribe while continuing to issue RPCs on the same HubClient!
    let mut sub = client
        .subscribe(&[HubTopic::Hosts, HubTopic::Terminals], true)
        .unwrap();
    assert_eq!(sub.initial_events().len(), 2);
    assert!(matches!(
        &sub.initial_events()[0],
        HubEvent::HostStateChanged(h) if h.connection == HostConnection::Ready
    ));
    for ev in &sub.initial_events()[1..] {
        let json = serde_json::to_string(ev).unwrap();
        let round_tripped: HubEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(&round_tripped, ev);
    }

    // Sync queries & safe actions while subscribed.
    let hosts = client.list_hosts().unwrap();
    assert_eq!(hosts.len(), 1);

    let terminals = client.list_terminals(Some(host_id)).unwrap();
    assert_eq!(terminals.len(), 1);
    assert_eq!(terminals[0].key.pane_id, term_pane);
    assert_eq!(terminals[0].terminal_id, Some(term_id));
    assert!(!terminals[0].is_live);
    assert_eq!(terminals[0].program_status_observed_unix_ms, Some(1000));
    assert_eq!(
        terminals[0].program_resume.as_ref().unwrap().program,
        "claude"
    );

    client
        .focus_terminal(TerminalTarget {
            host_id,
            epoch,
            terminal_id: term_id,
        })
        .unwrap();
    assert_eq!(actions.focused.lock().unwrap().len(), 1);

    // Runtime-agnostic async methods via compio::runtime::Runtime (same would work on tokio/smol/gpui).
    let host_b = Uuid::new_v4();
    handle.set_host_connection(host_b, "remote".into(), HostConnectionState::Connecting);
    compio::runtime::Runtime::new().unwrap().block_on(async {
        let batch = sub.next_batch_async().await.unwrap().unwrap();
        assert!(matches!(
            &batch[0],
            HubEvent::HostStateChanged(h) if h.host_id == host_b && h.connection == HostConnection::Connecting
        ));
        let all_hosts = client.list_hosts_async().await.unwrap();
        assert_eq!(all_hosts.len(), 2);
        client.ping_async().await.unwrap();
    });

    drop(stop_tx);
    server_thread.join().unwrap().unwrap();
}

#[test]
fn host_client_enforces_permissions_and_handles_bidirectional_events() {
    let dir = tempfile::tempdir().unwrap();
    let plugins_dir = dir.path().join("plugins");
    let full_dir = plugins_dir.join("full");
    let min_dir = plugins_dir.join("minimal");
    std::fs::create_dir_all(&full_dir).unwrap();
    std::fs::create_dir_all(&min_dir).unwrap();

    std::fs::write(
        full_dir.join("plugin.json"),
        r#"{
            "schema_version": 1,
            "id": "community.full",
            "name": "Full",
            "version": "0.1.0",
            "publisher": "community",
            "trust": "user",
            "kind": ["ui-surface"],
            "min_corvid_version": "0.13.0",
            "entrypoint": { "unix": "full-bin" },
            "permissions": ["read.terminals", "action.focus", "ui.surface"]
        }"#,
    )
    .unwrap();
    std::fs::write(
        min_dir.join("plugin.json"),
        r#"{
            "schema_version": 1,
            "id": "community.minimal",
            "name": "Minimal",
            "version": "0.1.0",
            "publisher": "community",
            "trust": "user",
            "kind": ["background-service"],
            "min_corvid_version": "0.13.0",
            "entrypoint": { "unix": "min-bin" },
            "permissions": ["read.hosts"]
        }"#,
    )
    .unwrap();

    let runtime = dir.path().join("ext-run");

    let registry = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
    let host_id = Uuid::new_v4();
    let epoch = Uuid::new_v4();
    let (server, handle, server_events) =
        ExtensionServer::new(&runtime, registry, host_id, epoch).unwrap();
    let (stop_tx, stop_rx) = async_channel::bounded(1);
    let (ready_tx, ready_rx) = async_channel::bounded(1);
    let server_thread = std::thread::spawn(move || {
        compio::runtime::Runtime::new()
            .unwrap()
            .block_on(server.run(stop_rx, Some(ready_tx)))
    });
    ready_rx.recv_blocking().unwrap();

    // Minimal plugin lacks action.focus.
    let (min_client, _min_events) = HostClient::connect(
        &runtime,
        "community.minimal",
        "0.1.0",
        &[PluginPermission::ReadHosts, PluginPermission::ActionFocus],
    )
    .unwrap();
    assert_eq!(
        min_client.granted_permissions(),
        &[PluginPermission::ReadHosts]
    );
    assert!(matches!(
        min_client.focus_target(FocusTarget {
            host_id,
            remote_epoch: epoch,
            terminal_id: Some(Uuid::new_v4()),
            pane_id: None,
        }),
        Err(SdkError::PermissionDenied(_))
    ));
    drop(min_client);

    // Full plugin succeeds sync + async and receives ActionInvoked & Retire.
    let (full_client, full_events) = HostClient::connect(
        &runtime,
        "community.full",
        "0.1.0",
        &[PluginPermission::ActionFocus, PluginPermission::UiSurface],
    )
    .unwrap();
    assert_eq!(full_client.granted_permissions().len(), 2);

    let term_id = Uuid::new_v4();
    compio::runtime::Runtime::new().unwrap().block_on(async {
        full_client
            .focus_target_async(FocusTarget {
                host_id,
                remote_epoch: epoch,
                terminal_id: Some(term_id),
                pane_id: None,
            })
            .await
            .unwrap();
    });

    handle
        .invoke_or_queue_action("community.full", "open_prs".into())
        .unwrap();
    assert_eq!(
        full_events.next(),
        Some(HostEvent::ActionInvoked {
            action_id: "open_prs".into(),
        })
    );

    // Drain server events to verify FocusRequested was observed.
    let mut saw_focus = false;
    while let Ok(ev) = server_events.try_recv() {
        if matches!(
            ev,
            ExtensionHostEvent::FocusRequested {
                terminal_id: Some(id),
                ..
            } if id == term_id
        ) {
            saw_focus = true;
        }
    }
    assert!(saw_focus);

    handle.retire_plugin("community.full").unwrap();
    assert_eq!(full_events.next(), Some(HostEvent::Retire));

    drop(stop_tx);
    server_thread.join().unwrap().unwrap();
}

#[test]
fn sdk_service_bus_roundtrip_handles_calls_events_and_provider_lifecycle() {
    let dir = tempfile::tempdir().unwrap();
    let plugins_dir = dir.path().join("plugins");

    let write_manifest = |folder: &str, json: &str| {
        let p = plugins_dir.join(folder);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("plugin.json"), json).unwrap();
    };
    write_manifest(
        "ai-agents",
        r#"{
            "schema_version": 1,
            "id": "corvid.ai-agents",
            "name": "AI Agents",
            "version": "0.1.0",
            "publisher": "corvid",
            "trust": "user",
            "kind": ["background-service"],
            "min_corvid_version": "0.15.0",
            "entrypoint": { "unix": "bin" },
            "provides": ["ai.agents.v1"],
            "permissions": ["service.provide"]
        }"#,
    );
    write_manifest(
        "agent-deck",
        r#"{
            "schema_version": 1,
            "id": "corvid.agent-deck",
            "name": "Agent Deck",
            "version": "0.1.0",
            "publisher": "corvid",
            "trust": "user",
            "kind": ["background-service"],
            "min_corvid_version": "0.15.0",
            "entrypoint": { "unix": "bin" },
            "requires": ["ai.agents.v1"],
            "permissions": ["service.consume"]
        }"#,
    );

    let ext_dir = dir.path().join("ext");
    let registry = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
    let (ext_server, _handle, _events) =
        ExtensionServer::new(&ext_dir, registry, Uuid::new_v4(), Uuid::new_v4()).unwrap();
    let (stop_tx, stop_rx) = async_channel::bounded(1);
    let (ready_tx, ready_rx) = async_channel::bounded(1);
    let server_thread = std::thread::spawn(move || {
        compio::runtime::Runtime::new()
            .unwrap()
            .block_on(ext_server.run(stop_rx, Some(ready_tx)))
    });
    ready_rx.recv_blocking().unwrap();

    let (provider, prov_events) = corvid_plugin_sdk::HostClient::connect(
        &ext_dir,
        "corvid.ai-agents",
        "0.1.0",
        &[PluginPermission::ServiceProvide],
    )
    .unwrap();
    assert!(provider.supports_service_bus());
    assert_eq!(
        provider.register_services(&["ai.agents.v1"]).unwrap(),
        vec!["ai.agents.v1".to_owned()]
    );

    let (consumer, cons_events) = corvid_plugin_sdk::HostClient::connect(
        &ext_dir,
        "corvid.agent-deck",
        "0.1.0",
        &[PluginPermission::ServiceConsume],
    )
    .unwrap();
    assert!(consumer.supports_service_bus());
    consumer
        .subscribe_service("ai.agents.v1", &["agents.updated"])
        .unwrap();
    assert_eq!(
        cons_events.next(),
        Some(HostEvent::ServiceProviderChanged {
            service_id: "ai.agents.v1".into(),
            available: true,
            provider_plugin_id: Some("corvid.ai-agents".into()),
            host_id: None,
        })
    );

    let call_thread = std::thread::spawn(move || {
        let req = serde_json::json!({ "include_custom": true });
        let res: serde_json::Value = consumer
            .call_service_json("ai.agents.v1", "list_providers", &req)
            .unwrap();
        assert_eq!(res["providers"], serde_json::json!(["claude", "codex"]));
        consumer
    });

    match prov_events.next() {
        Some(HostEvent::ServiceCall(call)) => {
            assert_eq!(call.caller_plugin_id, "corvid.agent-deck");
            assert_eq!(call.service_id, "ai.agents.v1");
            assert_eq!(call.method, "list_providers");
            provider
                .respond_service_call(&call.call_id, br#"{"providers":["claude","codex"]}"#)
                .unwrap();
        }
        other => panic!("expected ServiceCall, got {other:?}"),
    }

    let consumer = call_thread.join().unwrap();

    provider
        .publish_service_event_json(
            "ai.agents.v1",
            "agents.updated",
            &serde_json::json!({ "active": 2 }),
        )
        .unwrap();
    match cons_events.next() {
        Some(HostEvent::ServiceEvent(ev)) => {
            assert_eq!(ev.service_id, "ai.agents.v1");
            assert_eq!(ev.topic, "agents.updated");
            assert_eq!(ev.payload_json, br#"{"active":2}"#);
        }
        other => panic!("expected ServiceEvent, got {other:?}"),
    }

    drop(provider);
    drop(prov_events);
    assert_eq!(
        cons_events.next(),
        Some(HostEvent::ServiceProviderChanged {
            service_id: "ai.agents.v1".into(),
            available: false,
            provider_plugin_id: None,
            host_id: None,
        })
    );

    drop(consumer);
    drop(cons_events);
    drop(stop_tx);
    server_thread.join().unwrap().unwrap();
}

#[test]
fn host_client_proxies_hub_queries_and_rpc_completes_while_events_backlog() {
    let dir = tempfile::tempdir().unwrap();
    let ext_dir = dir.path().join("ext");
    let hub_dir = dir.path().join("hub");
    let plugins_dir = dir.path().join("plugins");
    let p_dir = plugins_dir.join("hub-consumer");
    std::fs::create_dir_all(&p_dir).unwrap();
    std::fs::write(
        p_dir.join("plugin.json"),
        r#"{
            "schema_version": 1,
            "id": "community.hub-consumer",
            "name": "Hub Consumer",
            "version": "0.1.0",
            "publisher": "community",
            "trust": "user",
            "kind": ["background-service"],
            "min_corvid_version": "0.13.0",
            "entrypoint": { "unix": "hub-consumer" },
            "permissions": ["read.hosts", "read.terminals"]
        }"#,
    )
    .unwrap();

    let actions = Arc::new(RecordingActions::default());
    let hub_id = Uuid::new_v4();
    let hub_epoch = Uuid::new_v4();
    let (hub_server, hub_handle) =
        HubServer::new(&hub_dir, hub_id, hub_epoch, Arc::clone(&actions) as _).unwrap();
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
    let term_id = Uuid::new_v4();
    let term = sample_terminal(host_id, epoch, term_id);
    hub_handle.upsert_host_snapshot(
        host_id,
        "proxied-box".into(),
        HostSnapshot {
            epoch,
            sequence: 1,
            terminals: BTreeMap::from([(term.key, term)]),
        },
    );

    let registry = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
    let (ext_server, ext_handle, _ext_events) =
        ExtensionServer::new(&ext_dir, registry, hub_id, hub_epoch).unwrap();
    ext_handle.set_hub(hub_handle.clone(), Arc::clone(&actions) as _);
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
        "community.hub-consumer",
        "0.1.0",
        &[PluginPermission::ReadHosts, PluginPermission::ReadTerminals],
    )
    .unwrap();

    let hosts = client.list_hosts().unwrap();
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0].label, "proxied-box");
    let terminals = client.list_terminals(Some(host_id)).unwrap();
    assert_eq!(terminals.len(), 1);

    let initial = client
        .subscribe_hub_events(&[HubTopic::Hosts, HubTopic::Terminals], true)
        .unwrap();
    assert_eq!(initial.len(), 2);

    // Flood >64 unread push events without draining `events`, then verify sync RPC still completes.
    for i in 0..80 {
        let _ = ext_handle.invoke_or_queue_action("community.hub-consumer", format!("act-{i}"));
    }
    let hosts_after = client.list_hosts().unwrap();
    assert_eq!(hosts_after.len(), 1);

    // Live Hub event arrives via HostEvent::HubEvents.
    let host_b = Uuid::new_v4();
    hub_handle.set_host_connection(host_b, "second".into(), HostConnectionState::Ready);
    let mut saw_hub_batch = false;
    for _ in 0..100 {
        match events.next() {
            Some(HostEvent::HubEvents(batch))
                if batch.iter().any(
                    |ev| matches!(ev, HubEvent::HostStateChanged(h) if h.host_id == host_b),
                ) =>
            {
                saw_hub_batch = true;
                break;
            }
            Some(_) => continue,
            None => break,
        }
    }
    assert!(saw_hub_batch, "expected HostEvent::HubEvents for host_b");

    drop(client);
    drop(events);
    drop(ext_stop_tx);
    drop(hub_stop_tx);
    ext_thread.join().unwrap().unwrap();
    hub_thread.join().unwrap().unwrap();
}

#[test]
fn sdk_notifications_roundtrip_enforces_permissions_and_delivers_events() {
    let dir = tempfile::tempdir().unwrap();
    let plugins_dir = dir.path().join("plugins");

    let write_manifest = |folder: &str, json: &str| {
        let p = plugins_dir.join(folder);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("plugin.json"), json).unwrap();
    };
    write_manifest(
        "plain",
        r#"{
            "schema_version": 1,
            "id": "community.plain",
            "name": "Plain",
            "version": "0.1.0",
            "publisher": "community",
            "trust": "user",
            "kind": ["background-service"],
            "scope": ["local"],
            "min_corvid_version": "0.14.0",
            "entrypoint": { "unix": "plain" },
            "permissions": ["read.hosts"]
        }"#,
    );
    write_manifest(
        "notifier",
        r#"{
            "schema_version": 1,
            "id": "community.notifier",
            "name": "Notifier",
            "version": "0.1.0",
            "publisher": "community",
            "trust": "user",
            "kind": ["background-service"],
            "scope": ["local"],
            "min_corvid_version": "0.14.0",
            "entrypoint": { "unix": "notifier" },
            "permissions": ["ui.notifications", "action.focus"]
        }"#,
    );

    let registry = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
    let runtime = dir.path().join("ext");
    let host_id = Uuid::new_v4();
    let epoch = Uuid::new_v4();
    let (server, _handle, server_events) =
        ExtensionServer::new(&runtime, registry, host_id, epoch).unwrap();
    let (stop_tx, stop_rx) = async_channel::bounded(1);
    let (ready_tx, ready_rx) = async_channel::bounded(1);
    let server_thread = std::thread::spawn(move || {
        compio::runtime::Runtime::new()
            .unwrap()
            .block_on(server.run(stop_rx, Some(ready_tx)))
    });
    ready_rx.recv_blocking().unwrap();

    let (plain, _) = HostClient::connect(
        &runtime,
        "community.plain",
        "0.1.0",
        &[PluginPermission::ReadHosts],
    )
    .unwrap();
    assert!(matches!(
        plain.notify(PluginNotification {
            id: Some("n1".into()),
            title: "Denied".into(),
            body: "No perm".into(),
            sound: false,
            action: None,
        }),
        Err(SdkError::PermissionDenied(_))
    ));
    drop(plain);

    let (notifier, _) = HostClient::connect(
        &runtime,
        "community.notifier",
        "0.1.0",
        &[
            PluginPermission::UiNotifications,
            PluginPermission::ActionFocus,
        ],
    )
    .unwrap();
    let term_id = Uuid::new_v4();
    notifier
        .notify(PluginNotification {
            id: Some("job-1".into()),
            title: "Build passed".into(),
            body: "Tests green".into(),
            sound: true,
            action: Some(PluginNotificationAction::FocusTerminal(FocusTarget {
                host_id,
                remote_epoch: epoch,
                terminal_id: Some(term_id),
                pane_id: None,
            })),
        })
        .unwrap();
    notifier.dismiss_notification("job-1").unwrap();

    let mut saw_notify = false;
    let mut saw_dismiss = false;
    while let Ok(ev) = server_events.try_recv() {
        match ev {
            ExtensionHostEvent::NotificationRequested(req)
                if req.plugin_id == "community.notifier"
                    && req.notification_id.as_deref() == Some("job-1")
                    && req.focus_target.as_ref().and_then(|f| f.terminal_id) == Some(term_id) =>
            {
                saw_notify = true;
            }
            ExtensionHostEvent::NotificationDismissRequested(req)
                if req.plugin_id == "community.notifier" && req.notification_id == "job-1" =>
            {
                saw_dismiss = true;
            }
            _ => {}
        }
    }
    assert!(saw_notify);
    assert!(saw_dismiss);

    drop(notifier);
    drop(stop_tx);
    server_thread.join().unwrap().unwrap();
}

#[test]
fn sdk_host_targeted_calls_forward_host_and_workspace_ids() {
    use corvid_extension_host::server::ExtensionHostMediator;
    use corvid_plugin_sdk::{
        PaneLaunchRequest, PaneLaunchTarget, RestoreSessionMode, RestoreSessionRequest,
    };
    use corvid_protocol::ProtocolFault;
    use corvid_protocol::wire::{
        ServiceResponse, WorkspaceGitQueryRequest as WireWorkspaceGitQueryRequest,
        WorkspaceGitQueryResponse, WorkspaceListDirRequest as WireWorkspaceListDirRequest,
        WorkspaceListDirResponse, WorkspaceReadFileRequest as WireWorkspaceReadFileRequest,
        WorkspaceReadFileResponse,
    };

    struct RemoteHostMediator {
        remote_host: Uuid,
        remote_ws: Uuid,
    }
    impl ExtensionHostMediator for RemoteHostMediator {
        fn workspace_host(&self, workspace_id: &str) -> Option<Uuid> {
            (Uuid::parse_str(workspace_id).ok() == Some(self.remote_ws)).then_some(self.remote_host)
        }

        fn call_remote_service(
            &self,
            caller_plugin_id: &str,
            host_id: Uuid,
            service_id: &str,
            method: &str,
            payload_json: Vec<u8>,
        ) -> Result<ServiceResponse, ProtocolFault> {
            let reply = serde_json::json!({
                "caller": caller_plugin_id,
                "host_id": host_id.to_string(),
                "service_id": service_id,
                "method": method,
                "bytes": payload_json.len(),
            });
            Ok(ServiceResponse {
                call_id: "sdk-remote".into(),
                ok: true,
                payload_json: serde_json::to_vec(&reply).unwrap(),
                error_code: None,
                error_message: None,
            })
        }

        fn workspace_read_file(
            &self,
            req: WireWorkspaceReadFileRequest,
        ) -> Result<WorkspaceReadFileResponse, ProtocolFault> {
            Ok(WorkspaceReadFileResponse {
                content: req.host_id.unwrap_or_default().into_bytes(),
                truncated: false,
                total_bytes: 0,
                is_binary: false,
            })
        }

        fn workspace_list_dir(
            &self,
            req: WireWorkspaceListDirRequest,
        ) -> Result<WorkspaceListDirResponse, ProtocolFault> {
            Ok(WorkspaceListDirResponse {
                entries: vec![corvid_protocol::wire::WorkspaceDirEntry {
                    name: req.host_id.unwrap_or_default(),
                    is_dir: false,
                    size_bytes: 1,
                }],
                truncated: false,
            })
        }

        fn workspace_git_query(
            &self,
            req: WireWorkspaceGitQueryRequest,
        ) -> Result<WorkspaceGitQueryResponse, ProtocolFault> {
            Ok(WorkspaceGitQueryResponse {
                stdout: req.host_id.unwrap_or_default().into_bytes(),
                truncated: false,
                exit_code: 0,
            })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let plugins_dir = dir.path().join("plugins");
    let p_dir = plugins_dir.join("targeted");
    std::fs::create_dir_all(&p_dir).unwrap();
    std::fs::write(
        p_dir.join("plugin.json"),
        r#"{
            "schema_version": 1,
            "id": "community.targeted",
            "name": "Targeted",
            "version": "0.1.0",
            "publisher": "community",
            "trust": "user",
            "kind": ["background-service"],
            "scope": ["local"],
            "min_corvid_version": "0.15.0",
            "entrypoint": { "unix": "targeted" },
            "requires": ["corvid.remote.v1"],
            "permissions": [
                "service.consume",
                "action.launch_pane",
                "action.restore_session",
                "read.workspace_files",
                "read.workspace_git"
            ]
        }"#,
    )
    .unwrap();

    let local_host = Uuid::new_v4();
    let remote_host = Uuid::new_v4();
    let remote_ws = Uuid::new_v4();
    let registry = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
    let runtime = dir.path().join("ext");
    let (server, handle, server_events) =
        ExtensionServer::new(&runtime, registry, local_host, Uuid::new_v4()).unwrap();
    handle.set_mediator(Arc::new(RemoteHostMediator {
        remote_host,
        remote_ws,
    }));
    let (stop_tx, stop_rx) = async_channel::bounded(1);
    let (ready_tx, ready_rx) = async_channel::bounded(1);
    let server_thread = std::thread::spawn(move || {
        compio::runtime::Runtime::new()
            .unwrap()
            .block_on(server.run(stop_rx, Some(ready_tx)))
    });
    ready_rx.recv_blocking().unwrap();

    let (client, _) = HostClient::connect(
        &runtime,
        "community.targeted",
        "0.1.0",
        &[
            PluginPermission::ServiceConsume,
            PluginPermission::ActionLaunchPane,
            PluginPermission::ActionRestoreSession,
            PluginPermission::ReadWorkspaceFiles,
            PluginPermission::ReadWorkspaceGit,
        ],
    )
    .unwrap();

    let listed = client
        .workspace_list_dir_on_host(remote_host, remote_ws, "")
        .unwrap();
    assert_eq!(listed.entries[0].name, remote_host.to_string());

    let svc_res: serde_json::Value = client
        .call_service_json_on_host(
            remote_host,
            "corvid.remote.v1",
            "status",
            &serde_json::json!({"ok": true}),
        )
        .unwrap();
    assert_eq!(svc_res["host_id"], remote_host.to_string());
    assert_eq!(svc_res["caller"], "community.targeted");

    client
        .launch_pane(PaneLaunchRequest {
            label: "Claude".into(),
            argv: vec!["claude".into()],
            target: PaneLaunchTarget::NewTab,
            host_id: Some(remote_host),
            workspace_id: Some(remote_ws),
        })
        .unwrap();
    client
        .request_session_restore(RestoreSessionRequest {
            workspace_id: remote_ws.to_string(),
            pane_id: None,
            mode: RestoreSessionMode::Resume,
            host_id: Some(remote_host),
        })
        .unwrap();

    let mut saw_launch = false;
    let mut saw_restore = false;
    while let Ok(ev) = server_events.try_recv() {
        match ev {
            ExtensionHostEvent::PaneLaunchRequested(req)
                if req.host_id.as_deref() == Some(&remote_host.to_string())
                    && req.workspace_id.as_deref() == Some(&remote_ws.to_string()) =>
            {
                saw_launch = true;
            }
            ExtensionHostEvent::SessionRestoreRequested(req)
                if req.host_id.as_deref() == Some(&remote_host.to_string())
                    && req.workspace_id == remote_ws.to_string() =>
            {
                saw_restore = true;
            }
            _ => {}
        }
    }
    assert!(saw_launch);
    assert!(saw_restore);

    drop(client);
    drop(stop_tx);
    server_thread.join().unwrap().unwrap();
}

#[test]
fn sdk_remote_service_event_streaming_grant_scoping_and_disconnect_cleanup() {
    use std::sync::{Arc, Mutex};

    use corvid_extension_host::{ExtensionHostMediator, PluginGrantScope, PluginManifest};
    use corvid_protocol::ProtocolFault;
    use corvid_protocol::wire::{
        ServiceEventBatch, ServiceEventItem, ServiceProviderChanged,
        WorkspaceGitQueryRequest as WireWorkspaceGitQueryRequest, WorkspaceGitQueryResponse,
        WorkspaceListDirRequest as WireWorkspaceListDirRequest, WorkspaceListDirResponse,
        WorkspaceReadFileRequest as WireWorkspaceReadFileRequest, WorkspaceReadFileResponse,
    };

    #[derive(Default)]
    struct RecordedOps {
        subscribed: Vec<(Uuid, String, Vec<String>)>,
        unsubscribed: Vec<(Uuid, String)>,
    }

    struct StreamMediator {
        ops: Arc<Mutex<RecordedOps>>,
    }
    impl ExtensionHostMediator for StreamMediator {
        fn subscribe_remote_service(
            &self,
            _caller_plugin_id: &str,
            host_id: Uuid,
            service_id: &str,
            topics: Vec<String>,
        ) -> Result<(), ProtocolFault> {
            self.ops
                .lock()
                .unwrap()
                .subscribed
                .push((host_id, service_id.to_owned(), topics));
            Ok(())
        }

        fn unsubscribe_remote_service(
            &self,
            _caller_plugin_id: &str,
            host_id: Uuid,
            service_id: &str,
        ) -> Result<(), ProtocolFault> {
            self.ops
                .lock()
                .unwrap()
                .unsubscribed
                .push((host_id, service_id.to_owned()));
            Ok(())
        }

        fn workspace_read_file(
            &self,
            _req: WireWorkspaceReadFileRequest,
        ) -> Result<WorkspaceReadFileResponse, ProtocolFault> {
            Err(ProtocolFault::new("UnsupportedCapability", "unused"))
        }
        fn workspace_list_dir(
            &self,
            _req: WireWorkspaceListDirRequest,
        ) -> Result<WorkspaceListDirResponse, ProtocolFault> {
            Err(ProtocolFault::new("UnsupportedCapability", "unused"))
        }
        fn workspace_git_query(
            &self,
            _req: WireWorkspaceGitQueryRequest,
        ) -> Result<WorkspaceGitQueryResponse, ProtocolFault> {
            Err(ProtocolFault::new("UnsupportedCapability", "unused"))
        }
    }

    let allowed_host = Uuid::new_v4();
    let denied_host = Uuid::new_v4();
    let dir = tempfile::tempdir().unwrap();
    let plugins_dir = dir.path().join("plugins");
    let p_dir = plugins_dir.join("viewer");
    std::fs::create_dir_all(&p_dir).unwrap();
    let manifest: PluginManifest = serde_json::from_value(serde_json::json!({
        "schema_version": 1,
        "id": "community.viewer",
        "name": "Viewer",
        "version": "0.1.0",
        "publisher": "community",
        "trust": "user",
        "kind": ["background-service"],
        "scope": ["local"],
        "min_corvid_version": "0.15.0",
        "entrypoint": { "unix": "run.sh" },
        "permissions": ["service.consume"],
        "requires": ["remote.status.v1"]
    }))
    .unwrap();
    std::fs::write(
        p_dir.join("plugin.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    let mut store_state = corvid_extension_host::PluginStoreState::default();
    store_state.grants.insert(
        "community.viewer".to_owned(),
        PluginGrantScope {
            allowed_hosts: std::collections::BTreeSet::from([allowed_host.to_string()]),
            allowed_workspaces: std::collections::BTreeSet::new(),
        },
    );
    let registry = ExtensionRegistry::from_discovered_with_state(
        discover_in_dirs(&[], &[plugins_dir]),
        store_state,
    );

    let ext_dir = dir.path().join("ext");
    let (server, handle, _events) =
        ExtensionServer::new(&ext_dir, registry, Uuid::new_v4(), Uuid::new_v4()).unwrap();
    let ops = Arc::new(Mutex::new(RecordedOps::default()));
    handle.set_mediator(Arc::new(StreamMediator {
        ops: Arc::clone(&ops),
    }));
    let (stop_tx, stop_rx) = async_channel::bounded::<()>(1);
    let (ready_tx, ready_rx) = async_channel::bounded::<()>(1);
    let server_thread = std::thread::spawn(move || {
        compio::runtime::Runtime::new()
            .unwrap()
            .block_on(server.run(stop_rx, Some(ready_tx)))
    });
    ready_rx.recv_blocking().unwrap();

    let (client, events) = HostClient::connect(
        &ext_dir,
        "community.viewer",
        "0.1.0",
        &[PluginPermission::ServiceConsume],
    )
    .unwrap();

    // Unauthorized host is denied by PluginGrantScope.
    let err = client
        .subscribe_service_on_host(denied_host, "remote.status.v1", &["changed"])
        .unwrap_err();
    assert!(
        matches!(err, SdkError::Protocol { ref code, .. } if code == "PermissionDenied")
            || err.to_string().contains("permission denied"),
        "expected PermissionDenied, got {err}"
    );

    // Authorized remote subscription invokes mediator.
    client
        .subscribe_service_on_host(allowed_host, "remote.status.v1", &["changed"])
        .unwrap();
    assert_eq!(
        ops.lock().unwrap().subscribed,
        vec![(
            allowed_host,
            "remote.status.v1".to_owned(),
            vec!["changed".to_owned()]
        )]
    );

    // Delivered events and offline/online notifications carry remote host_id.
    handle.deliver_remote_service_events(
        allowed_host,
        ServiceEventBatch {
            events: vec![ServiceEventItem {
                service_id: "remote.status.v1".into(),
                topic: "changed".into(),
                payload_json: br#"{"state":"ok"}"#.to_vec(),
                sequence: 7,
                host_id: None,
            }],
        },
    );
    match events.next() {
        Some(HostEvent::ServiceEvent(ev)) => {
            assert_eq!(ev.host_id, Some(allowed_host));
            assert_eq!(ev.service_id, "remote.status.v1");
            assert_eq!(ev.topic, "changed");
            assert_eq!(ev.sequence, 7);
            assert_eq!(ev.payload_json, br#"{"state":"ok"}"#);
        }
        other => panic!("expected remote ServiceEvent, got {other:?}"),
    }

    handle.deliver_remote_service_provider_changed(
        allowed_host,
        ServiceProviderChanged {
            service_id: "remote.status.v1".into(),
            available: false,
            provider_plugin_id: None,
            host_id: None,
        },
    );
    assert_eq!(
        events.next(),
        Some(HostEvent::ServiceProviderChanged {
            service_id: "remote.status.v1".into(),
            available: false,
            provider_plugin_id: None,
            host_id: Some(allowed_host),
        })
    );

    handle.deliver_remote_service_provider_changed(
        allowed_host,
        ServiceProviderChanged {
            service_id: "remote.status.v1".into(),
            available: true,
            provider_plugin_id: Some("corvid.remote".into()),
            host_id: None,
        },
    );
    assert_eq!(
        events.next(),
        Some(HostEvent::ServiceProviderChanged {
            service_id: "remote.status.v1".into(),
            available: true,
            provider_plugin_id: Some("corvid.remote".into()),
            host_id: Some(allowed_host),
        })
    );

    // Explicit unsubscribe invokes mediator.
    client
        .unsubscribe_service_on_host(allowed_host, "remote.status.v1")
        .unwrap();
    assert_eq!(
        ops.lock().unwrap().unsubscribed,
        vec![(allowed_host, "remote.status.v1".to_owned())]
    );

    // Re-subscribe and drop client; disconnect cleanup must unsubscribe.
    client
        .subscribe_service_on_host(allowed_host, "remote.status.v1", &["changed"])
        .unwrap();
    drop(client);
    drop(events);
    let mut cleaned_up = false;
    for _ in 0..50 {
        if ops.lock().unwrap().unsubscribed.len() == 2 {
            cleaned_up = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert!(
        cleaned_up,
        "disconnect cleanup must unsubscribe remote service"
    );

    drop(stop_tx);
    server_thread.join().unwrap().unwrap();
}

#[test]
fn host_client_roundtrips_register_and_clear_pane_resume_and_terminal_process() {
    use std::sync::Mutex;

    use corvid_extension_host::ExtensionHostMediator;
    use corvid_protocol::ProtocolFault;
    use corvid_protocol::wire::{
        ClearPaneResume, RegisterPaneResume, WorkspaceGitQueryRequest, WorkspaceGitQueryResponse,
        WorkspaceListDirRequest, WorkspaceListDirResponse, WorkspaceReadFileRequest,
        WorkspaceReadFileResponse,
    };

    #[derive(Default)]
    struct ResumeMediator {
        registered: Mutex<Vec<(String, RegisterPaneResume)>>,
        cleared: Mutex<Vec<(String, ClearPaneResume)>>,
    }

    impl ExtensionHostMediator for ResumeMediator {
        fn register_pane_resume(
            &self,
            caller_plugin_id: &str,
            req: RegisterPaneResume,
        ) -> Result<(), ProtocolFault> {
            self.registered
                .lock()
                .unwrap()
                .push((caller_plugin_id.to_owned(), req));
            Ok(())
        }

        fn clear_pane_resume(
            &self,
            caller_plugin_id: &str,
            req: ClearPaneResume,
        ) -> Result<(), ProtocolFault> {
            self.cleared
                .lock()
                .unwrap()
                .push((caller_plugin_id.to_owned(), req));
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

    let dir = tempfile::tempdir().unwrap();
    let ext_dir = dir.path().join("ext");
    let plugins_dir = dir.path().join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();

    let plugin_dir = plugins_dir.join("resume-sdk-test");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(
        plugin_dir.join("plugin.json"),
        r#"{
            "schema_version": 1,
            "id": "corvid.resume-sdk-test",
            "name": "Resume SDK Test",
            "version": "0.1.0",
            "publisher": "corvid",
            "kind": ["background-service"],
            "min_corvid_version": "0.15.0",
            "entrypoint": { "unix": "resume-sdk-test" },
            "permissions": ["read.terminals", "read.terminal_process", "action.register_resume"]
        }"#,
    )
    .unwrap();

    let registry = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
    let mediator = Arc::new(ResumeMediator::default());
    let (ext_server, ext_handle, _events) =
        ExtensionServer::new(&ext_dir, registry, Uuid::new_v4(), Uuid::new_v4()).unwrap();
    ext_handle.set_mediator(Arc::clone(&mediator) as _);

    let (stop_tx, stop_rx) = async_channel::bounded::<()>(1);
    let (ready_tx, ready_rx) = async_channel::bounded::<()>(1);
    let server_thread = std::thread::spawn(move || {
        let rt = compio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            let _ = ext_server.run(stop_rx, Some(ready_tx)).await;
        });
    });
    ready_rx.recv_blocking().unwrap();

    let perms = &[
        PluginPermission::ReadTerminals,
        PluginPermission::ReadTerminalProcess,
        PluginPermission::ActionRegisterResume,
    ];
    let (client, _events) =
        HostClient::connect(&ext_dir, "corvid.resume-sdk-test", "0.1.0", perms).unwrap();

    let host_id = Uuid::new_v4();
    let epoch = Uuid::new_v4();
    let pane_id = Uuid::new_v4();

    client
        .register_pane_resume(corvid_plugin_sdk::RegisterPaneResumeRequest {
            host_id: Some(host_id),
            epoch,
            pane_id,
            argv: vec!["claude".into(), "--resume".into(), "ses_sdk".into()],
            cwd: Some("/work".into()),
            cwd_required: true,
            owner_pid: Some(4242),
        })
        .unwrap();

    let registered = mediator.registered.lock().unwrap();
    assert_eq!(registered.len(), 1);
    assert_eq!(registered[0].0, "corvid.resume-sdk-test");
    assert_eq!(registered[0].1.argv, vec!["claude", "--resume", "ses_sdk"]);
    assert_eq!(registered[0].1.owner_pid, Some(4242));
    drop(registered);

    client
        .clear_pane_resume(corvid_plugin_sdk::ClearPaneResumeRequest {
            host_id: Some(host_id),
            epoch,
            pane_id,
        })
        .unwrap();

    let cleared = mediator.cleared.lock().unwrap();
    assert_eq!(cleared.len(), 1);
    assert_eq!(cleared[0].1.pane_id, pane_id.to_string());

    drop(client);
    drop(stop_tx);
    let _ = server_thread.join();
}

#[test]
fn hub_client_calls_and_subscribes_to_extension_service_via_bridge() {
    use corvid_extension_host::ServiceStreamItem;
    use corvid_hub::{
        HubServiceBridge, HubServiceEvent as WireHubServiceEvent, HubServiceFuture,
        HubServiceRecvFuture, HubServiceStream,
    };

    struct TestExtStream(corvid_extension_host::ServiceEventReceiver);

    impl HubServiceStream for TestExtStream {
        fn recv(&mut self) -> HubServiceRecvFuture<'_> {
            Box::pin(async move {
                match self.0.recv().await? {
                    ServiceStreamItem::Events(batch) => Some(WireHubServiceEvent::Events(batch)),
                    ServiceStreamItem::ProviderChanged(changed) => {
                        Some(WireHubServiceEvent::ProviderChanged(changed))
                    }
                }
            })
        }
    }

    struct TestBridge(corvid_extension_host::ExtensionServerHandle);

    impl HubServiceBridge for TestBridge {
        fn call_service(
            &self,
            service_id: &str,
            method: &str,
            payload_json: Vec<u8>,
        ) -> HubServiceFuture {
            let handle = self.0.clone();
            let service_id = service_id.to_owned();
            let method = method.to_owned();
            Box::pin(async move {
                if service_id != "ai.agents.v1" || method != "echo" {
                    return Err(corvid_protocol::ProtocolFault::new(
                        "PermissionDenied",
                        "denied by test bridge",
                    ));
                }
                handle
                    .call_service_from_host(
                        "corvid.hub-external",
                        &service_id,
                        &method,
                        payload_json,
                    )
                    .await
            })
        }

        fn subscribe_service(
            &self,
            service_id: &str,
            topics: Vec<String>,
        ) -> Result<Box<dyn HubServiceStream>, corvid_protocol::ProtocolFault> {
            let rx = self.0.subscribe_service_stream(service_id, topics)?;
            Ok(Box::new(TestExtStream(rx)))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let hub_dir = dir.path().join("hub");
    let ext_dir = dir.path().join("ext");
    let plugins_dir = dir.path().join("plugins");
    std::fs::create_dir_all(plugins_dir.join("provider")).unwrap();
    std::fs::write(
        plugins_dir.join("provider/plugin.json"),
        r#"{
            "schema_version": 1,
            "id": "corvid.provider",
            "name": "Provider",
            "version": "0.1.0",
            "publisher": "corvid",
            "kind": ["background-service"],
            "min_corvid_version": "0.15.0",
            "entrypoint": { "unix": "bin" },
            "provides": ["ai.agents.v1"],
            "permissions": ["service.provide"]
        }"#,
    )
    .unwrap();

    let registry = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
    let (ext_server, ext_handle, _ext_events) =
        ExtensionServer::new(&ext_dir, registry, Uuid::new_v4(), Uuid::new_v4()).unwrap();
    let (ext_stop_tx, ext_stop_rx) = async_channel::bounded::<()>(1);
    let (ext_ready_tx, ext_ready_rx) = async_channel::bounded::<()>(1);
    let ext_thread = std::thread::spawn(move || {
        compio::runtime::Runtime::new()
            .unwrap()
            .block_on(ext_server.run(ext_stop_rx, Some(ext_ready_tx)))
    });
    ext_ready_rx.recv_blocking().unwrap();

    let (hub_server, hub_handle) = HubServer::new(
        &hub_dir,
        Uuid::new_v4(),
        Uuid::new_v4(),
        Arc::new(corvid_hub::UnavailableActions),
    )
    .unwrap();
    hub_handle.set_service_bridge(Arc::new(TestBridge(ext_handle.clone())));
    let (hub_stop_tx, hub_stop_rx) = async_channel::bounded::<()>(1);
    let (hub_ready_tx, hub_ready_rx) = async_channel::bounded::<()>(1);
    let hub_thread = std::thread::spawn(move || {
        compio::runtime::Runtime::new()
            .unwrap()
            .block_on(hub_server.run(hub_stop_rx, Some(hub_ready_tx)))
    });
    hub_ready_rx.recv_blocking().unwrap();

    let (provider, provider_events) = HostClient::connect(
        &ext_dir,
        "corvid.provider",
        "0.1.0",
        &[PluginPermission::ServiceProvide],
    )
    .unwrap();
    provider.register_services(&["ai.agents.v1"]).unwrap();

    let provider_handle = provider.clone();
    let provider_thread = std::thread::spawn(move || {
        while let Some(ev) = provider_events.next() {
            match ev {
                HostEvent::ServiceCall(call) => {
                    let _ = provider_handle.respond_service_call(&call.call_id, &call.payload_json);
                }
                HostEvent::Retire => break,
                _ => {}
            }
        }
    });

    let hub_client = corvid_plugin_sdk::HubClient::connect(&hub_dir, "stream-deck-test").unwrap();
    let mut sub = hub_client
        .subscribe_service("ai.agents.v1", &["agents.updated"])
        .unwrap();
    assert!(matches!(
        sub.next_event().unwrap(),
        Some(corvid_plugin_sdk::HubServiceEvent::ProviderChanged {
            ref service_id,
            available: true,
            ..
        }) if service_id == "ai.agents.v1"
    ));

    let resp: serde_json::Value = hub_client
        .call_service_json(
            "ai.agents.v1",
            "echo",
            &serde_json::json!({ "hello": "streamdeck" }),
        )
        .unwrap();
    assert_eq!(resp, serde_json::json!({ "hello": "streamdeck" }));

    let err = hub_client
        .call_service_json::<_, serde_json::Value>(
            "ai.agents.v1",
            "forbidden",
            &serde_json::json!({}),
        )
        .unwrap_err();
    assert!(matches!(err, SdkError::PermissionDenied(_)));

    provider
        .publish_service_event_json(
            "ai.agents.v1",
            "agents.updated",
            &serde_json::json!({ "count": 3 }),
        )
        .unwrap();
    match sub.next_event().unwrap() {
        Some(corvid_plugin_sdk::HubServiceEvent::Events(events)) => {
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].topic, "agents.updated");
            let val: serde_json::Value = serde_json::from_slice(&events[0].payload_json).unwrap();
            assert_eq!(val["count"], 3);
        }
        other => panic!("expected Events, got {other:?}"),
    }

    drop(sub);
    drop(hub_client);
    let _ = ext_handle.retire_plugin("corvid.provider");
    drop(provider);
    let _ = provider_thread.join();
    drop(hub_stop_tx);
    let _ = hub_thread.join();
    drop(ext_stop_tx);
    let _ = ext_thread.join();
}

#[test]
fn read_plugin_config_dir_enforces_manifest_subdirs_and_reads_files() {
    struct EnvRestore {
        key: &'static str,
        prev: Option<std::ffi::OsString>,
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            match &self.prev {
                // SAFETY: test restores the saved process env variable before returning.
                Some(val) => unsafe { std::env::set_var(self.key, val) },
                // SAFETY: test clears the env variable that was unset before the test.
                None => unsafe { std::env::remove_var(self.key) },
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let ext_dir = dir.path().join("ext");
    let plugins_dir = dir.path().join("plugins");
    let cfg_root = dir.path().join("cfg");
    let subdir_path = cfg_root.join("corvid").join("wasm-cfg-test");
    std::fs::create_dir_all(plugins_dir.join("reader")).unwrap();
    std::fs::create_dir_all(&subdir_path).unwrap();
    std::fs::write(subdir_path.join("b.json"), b"{\"b\":2}").unwrap();
    std::fs::write(subdir_path.join("a.json"), b"{\"a\":1}").unwrap();

    #[cfg(windows)]
    let env_key = "APPDATA";
    #[cfg(not(windows))]
    let env_key = "XDG_CONFIG_HOME";
    let _restore = EnvRestore {
        key: env_key,
        prev: std::env::var_os(env_key),
    };
    // SAFETY: no other test in this integration test binary reads this env var.
    unsafe { std::env::set_var(env_key, &cfg_root) };

    std::fs::write(
        plugins_dir.join("reader/plugin.json"),
        r#"{
            "schema_version": 1,
            "id": "corvid.config-reader",
            "name": "Config Reader",
            "version": "0.1.0",
            "publisher": "corvid",
            "kind": ["background-service"],
            "min_corvid_version": "0.26.0",
            "entrypoint": { "unix": "bin" },
            "sandbox": { "read_config_subdirs": ["wasm-cfg-test"] },
            "permissions": []
        }"#,
    )
    .unwrap();

    let registry = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
    let (ext_server, _ext_handle, _ext_events) =
        ExtensionServer::new(&ext_dir, registry, Uuid::new_v4(), Uuid::new_v4()).unwrap();
    let (ext_stop_tx, ext_stop_rx) = async_channel::bounded::<()>(1);
    let (ext_ready_tx, ext_ready_rx) = async_channel::bounded::<()>(1);
    let ext_thread = std::thread::spawn(move || {
        compio::runtime::Runtime::new()
            .unwrap()
            .block_on(ext_server.run(ext_stop_rx, Some(ext_ready_tx)))
    });
    ext_ready_rx.recv_blocking().unwrap();

    let (client, _events) =
        HostClient::connect(&ext_dir, "corvid.config-reader", "0.1.0", &[]).unwrap();

    let files = client.read_plugin_config_dir("wasm-cfg-test").unwrap();
    let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, vec!["a.json", "b.json"]);
    assert_eq!(files[0].content, br#"{"a":1}"#);
    assert_eq!(files[1].content, br#"{"b":2}"#);

    assert!(matches!(
        client.read_plugin_config_dir("other-dir"),
        Err(SdkError::PermissionDenied(_))
    ));
    for invalid in ["../etc", "plugins", "UPPER"] {
        assert!(
            matches!(
                client.read_plugin_config_dir(invalid),
                Err(SdkError::InvalidArgument(_))
            ),
            "expected InvalidArgument for '{invalid}'"
        );
    }

    drop(client);
    drop(ext_stop_tx);
    let _ = ext_thread.join();
}
