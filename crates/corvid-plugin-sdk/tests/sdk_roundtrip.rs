use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use corvid_extension_host::{
    ExtensionHostEvent, ExtensionRegistry, ExtensionServer, discover_in_dirs,
};
use corvid_hub::{
    HostConnectionState, HostSnapshot, HubActionHandler, HubAgentKey, HubAgentRecord,
    HubAttentionKey, HubAttentionRecord, HubServer,
};
use corvid_plugin_sdk::{
    AgentBadge, AgentKey, AttentionKey, AttentionReason, FocusTarget, HostClient, HostConnection,
    HostEvent, HubClient, HubEvent, HubTopic, PluginPermission, SdkError, ToolbarItem,
};
use uuid::Uuid;

#[derive(Default)]
struct RecordingActions {
    focused: Mutex<Vec<HubAgentKey>>,
    acked: Mutex<Vec<HubAttentionKey>>,
}

impl HubActionHandler for RecordingActions {
    fn focus_agent(&self, key: HubAgentKey) -> std::result::Result<(), (String, String)> {
        self.focused.lock().unwrap().push(key);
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

fn sample_agent(host_id: Uuid, epoch: Uuid, run_id: Uuid) -> HubAgentRecord {
    HubAgentRecord {
        key: HubAgentKey {
            host_id,
            epoch,
            agent_run_id: run_id,
        },
        terminal_id: Uuid::new_v4(),
        workspace_id: Uuid::new_v4(),
        tab_id: Uuid::new_v4(),
        pane_id: Uuid::new_v4(),
        provider: 4,
        provider_id: Some("aider".to_owned()),
        badge: 3, // NEEDS_INPUT
        pending_requests: 1,
        unverified_requests: 0,
        terminal_available: true,
        session_title: Some("Aider".to_owned()),
        program_status: None,
        last_observed_unix_ms: Some(1000),
        response_observed_unix_ms: None,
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
    let run_id = Uuid::new_v4();
    let agent = sample_agent(host_id, epoch, run_id);
    let att_key = HubAttentionKey {
        host_id,
        epoch,
        agent_run_id: run_id,
        attention_id: "att-1".into(),
    };
    let att = HubAttentionRecord {
        key: att_key.clone(),
        reason: 1,
        created_unix_ms: 2000,
        provider: 4,
        provider_id: Some("aider".into()),
        session_title: Some("Aider".into()),
        acknowledged: false,
    };
    handle.upsert_host_snapshot(
        host_id,
        "devbox".into(),
        HostSnapshot {
            epoch,
            sequence: 1,
            agents: BTreeMap::from([(agent.key, agent)]),
            attention: BTreeMap::from([(att.key.clone(), att)]),
        },
    );

    let client = HubClient::connect(&runtime, "sdk-test").unwrap();
    client.ping().unwrap();

    // Subscribe while continuing to issue RPCs on the same HubClient!
    let mut sub = client
        .subscribe(
            &[HubTopic::Hosts, HubTopic::Agents, HubTopic::Attention],
            true,
        )
        .unwrap();
    assert_eq!(sub.initial_events().len(), 3);
    assert!(matches!(
        &sub.initial_events()[0],
        HubEvent::HostStateChanged(h) if h.connection == HostConnection::Ready
    ));
    let json = serde_json::to_string(&sub.initial_events()[1]).unwrap();
    let round_tripped: HubEvent = serde_json::from_str(&json).unwrap();
    assert_eq!(round_tripped, sub.initial_events()[1]);

    // Sync queries & safe actions while subscribed.
    let hosts = client.list_hosts().unwrap();
    assert_eq!(hosts.len(), 1);
    let agents = client.list_agents(Some(host_id)).unwrap();
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].provider_id, "aider");
    assert_eq!(agents[0].badge, AgentBadge::NeedsInput);

    let attention = client.list_attention(None).unwrap();
    assert_eq!(attention.len(), 1);
    assert_eq!(attention[0].reason, AttentionReason::Input);

    client
        .focus_agent(AgentKey {
            host_id,
            epoch,
            agent_run_id: run_id,
        })
        .unwrap();
    client
        .acknowledge_attention(AttentionKey {
            host_id,
            epoch,
            agent_run_id: run_id,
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
            "permissions": ["read.agents", "action.focus", "ui.toolbar", "ui.surface"]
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

    // Minimal plugin lacks ui.toolbar & action.focus.
    let (min_client, _min_events) = HostClient::connect(
        &runtime,
        "community.minimal",
        "0.1.0",
        &[PluginPermission::ReadHosts, PluginPermission::UiToolbar],
    )
    .unwrap();
    assert_eq!(
        min_client.granted_permissions(),
        &[PluginPermission::ReadHosts]
    );
    assert!(matches!(
        min_client.upsert_toolbar_item(ToolbarItem {
            item_id: "btn".into(),
            label: "Nope".into(),
            badge_count: 0,
            highlighted: false,
            action_id: "act".into(),
        }),
        Err(SdkError::PermissionDenied(_))
    ));
    drop(min_client);

    // Full plugin succeeds sync + async and receives ActionInvoked & Retire.
    let (full_client, full_events) = HostClient::connect(
        &runtime,
        "community.full",
        "0.1.0",
        &[
            PluginPermission::UiToolbar,
            PluginPermission::ActionFocus,
            PluginPermission::UiSurface,
        ],
    )
    .unwrap();
    assert_eq!(full_client.granted_permissions().len(), 3);

    full_client
        .upsert_toolbar_item(ToolbarItem {
            item_id: "badge".into(),
            label: "PRs · 2".into(),
            badge_count: 2,
            highlighted: true,
            action_id: "open_prs".into(),
        })
        .unwrap();

    let run_id = Uuid::new_v4();
    compio::runtime::Runtime::new().unwrap().block_on(async {
        full_client
            .focus_target_async(FocusTarget {
                host_id,
                remote_epoch: epoch,
                agent_run_id: Some(run_id),
                pane_id: None,
            })
            .await
            .unwrap();
    });

    handle
        .invoke_action("community.full", "open_prs".into())
        .unwrap();
    assert_eq!(
        full_events.next(),
        Some(HostEvent::ActionInvoked {
            action_id: "open_prs".into(),
        })
    );

    full_client.remove_toolbar_item("badge").unwrap();

    // Drain server events to verify Upsert, FocusRequested, Remove were all observed.
    let mut saw_upsert = false;
    let mut saw_focus = false;
    let mut saw_remove = false;
    while let Ok(ev) = server_events.try_recv() {
        match ev {
            ExtensionHostEvent::ToolbarUpserted(item) if item.badge_count == 2 => saw_upsert = true,
            ExtensionHostEvent::FocusRequested {
                agent_run_id: Some(id),
                ..
            } if id == run_id => saw_focus = true,
            ExtensionHostEvent::ToolbarRemoved { item_id, .. } if item_id == "badge" => {
                saw_remove = true
            }
            _ => {}
        }
    }
    assert!(saw_upsert && saw_focus && saw_remove);

    handle.retire_plugin("community.full", None).unwrap();
    assert_eq!(
        full_events.next(),
        Some(HostEvent::Retire {
            controller_id: None
        })
    );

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
