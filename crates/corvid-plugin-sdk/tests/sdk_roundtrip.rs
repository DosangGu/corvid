use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use corvid_extension_host::{
    ExtensionHostEvent, ExtensionRegistry, ExtensionServer, discover_in_dirs,
};
use corvid_hub::{
    HostConnectionState, HostSnapshot, HubActionHandler, HubAttentionKey, HubAttentionRecord,
    HubServer, HubTerminalKey, HubTerminalRecord, HubTerminalTarget,
};
use corvid_plugin_sdk::{
    AttentionKey, AttentionReason, FocusTarget, HostClient, HostConnection, HostEvent, HubClient,
    HubEvent, HubTopic, PluginNotification, PluginNotificationAction, PluginPermission, SdkError,
    TerminalTarget,
};
use corvid_protocol::wire::ProgramResumeInfo;
use uuid::Uuid;

#[derive(Default)]
struct RecordingActions {
    focused: Mutex<Vec<HubTerminalTarget>>,
    acked: Mutex<Vec<HubAttentionKey>>,
}

impl HubActionHandler for RecordingActions {
    fn focus_terminal(
        &self,
        target: HubTerminalTarget,
    ) -> std::result::Result<(), (String, String)> {
        self.focused.lock().unwrap().push(target);
        Ok(())
    }

    fn acknowledge_attention(
        &self,
        key: HubAttentionKey,
    ) -> std::result::Result<(), (String, String)> {
        self.acked.lock().unwrap().push(key);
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
        pane_title: Some("Saved Claude".into()),
        is_live: false,
        program_status: None,
        program_resume: Some(ProgramResumeInfo {
            program: "claude".into(),
            cwd: Some("/work/repo".into()),
            reported_unix_secs: 1_700_000_000,
            arg_count: 2,
            osc_7577: true,
        }),
        reported_directory: None,
        execution_context: None,
        user_vars: Vec::new(),
        program_observed_unix_ms: Some(1000),
        response_observed_unix_ms: None,
        response_pending: false,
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
    let att_key = HubAttentionKey {
        host_id,
        epoch,
        terminal_id: term_id,
        attention_id: "att-1".into(),
    };
    let att = HubAttentionRecord {
        key: att_key.clone(),
        reason: 1,
        created_unix_ms: 2000,
        app_id: Some("aider".into()),
        session_title: Some("Aider".into()),
        acknowledged: false,
    };
    let term_record = sample_terminal(host_id, epoch, term_id);
    let term_pane = term_record.key.pane_id;
    handle.upsert_host_snapshot(
        host_id,
        "devbox".into(),
        HostSnapshot {
            epoch,
            sequence: 1,
            attention: BTreeMap::from([(att.key.clone(), att)]),
            terminals: BTreeMap::from([(term_record.key, term_record)]),
        },
    );

    let client = HubClient::connect(&runtime, "sdk-test").unwrap();
    client.ping().unwrap();

    // Subscribe while continuing to issue RPCs on the same HubClient!
    let mut sub = client
        .subscribe(
            &[HubTopic::Hosts, HubTopic::Attention, HubTopic::Terminals],
            true,
        )
        .unwrap();
    assert_eq!(sub.initial_events().len(), 3);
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
    assert_eq!(terminals[0].program_observed_unix_ms, Some(1000));
    assert_eq!(
        terminals[0].program_resume.as_ref().unwrap().program,
        "claude"
    );

    let attention = client.list_attention(None).unwrap();
    assert_eq!(attention.len(), 1);
    assert_eq!(attention[0].reason, AttentionReason::Input);
    assert_eq!(attention[0].app_id.as_deref(), Some("aider"));

    client
        .focus_terminal(TerminalTarget {
            host_id,
            epoch,
            terminal_id: term_id,
        })
        .unwrap();
    client
        .acknowledge_attention(AttentionKey {
            host_id,
            epoch,
            terminal_id: term_id,
            attention_id: "att-1".into(),
        })
        .unwrap();
    assert_eq!(actions.focused.lock().unwrap().len(), 1);
    assert_eq!(actions.acked.lock().unwrap().len(), 1);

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
            attention: BTreeMap::new(),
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
        ScmPrQueryRequest as WireScmPrQueryRequest, ScmPrQueryResponse, ServiceResponse,
        WorkspaceGitQueryRequest as WireWorkspaceGitQueryRequest, WorkspaceGitQueryResponse,
        WorkspaceListDirRequest as WireWorkspaceListDirRequest, WorkspaceListDirResponse,
        WorkspaceReadFileRequest as WireWorkspaceReadFileRequest, WorkspaceReadFileResponse,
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

        fn scm_pr_query(
            &self,
            req: WireScmPrQueryRequest,
        ) -> Result<ScmPrQueryResponse, ProtocolFault> {
            Ok(ScmPrQueryResponse {
                stdout: req.host_id.unwrap_or_default().into_bytes(),
                stderr: Vec::new(),
                exit_code: 0,
                truncated: false,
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
                "read.workspace_git",
                "scm.pr.read"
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
            PluginPermission::ScmPrRead,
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
