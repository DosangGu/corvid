#![cfg(feature = "plugin-runtime")]

use std::sync::Arc;

use compio::io::util::Splittable;
use compio::runtime::spawn;
use corvid_extension_host::discovery::discover_in_dirs;
use corvid_extension_host::host::ExtensionRegistry;
use corvid_extension_host::server::{
    ExtensionHostEvent, ExtensionHostMediator, ExtensionServer, connect_extension,
};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    FocusDesktopTarget, InvokePluginAction, RegisterPlugin, ServiceResponse, SessionRestoreMode,
    WorkspaceGitQueryRequest, WorkspaceGitQueryResponse, WorkspaceListDirRequest,
    WorkspaceListDirResponse, WorkspaceReadFileRequest, WorkspaceReadFileResponse,
};
use corvid_protocol::{
    CompioFrameReader, CompioFrameWriter, DESKTOP_FOCUS_TARGET_CAPABILITY,
    EXTENSION_HOST_CAPABILITY, EXTENSION_SERVICE_BUS_CAPABILITY, FrameRole, PeerRole,
    ProtocolFault, check_hello_result, hello,
};
use uuid::Uuid;

fn sample_agent_deck_json() -> &'static str {
    r#"{
        "schema_version": 1,
        "id": "corvid.agent-deck",
        "name": "Agent Deck",
        "version": "0.13.3",
        "publisher": "corvid",
        "trust": "bundled",
        "kind": ["ui-surface", "background-service"],
        "min_corvid_version": "0.13.0",
        "entrypoint": {
            "unix": "corvid-agent-deck",
            "windows": "corvid-agent-deck.exe",
            "macos_app": "Corvid Agent Deck.app/Contents/MacOS/corvid-agent-deck",
            "args": ["--plugin-host"]
        },
        "permissions": [
            "read.hosts",
            "read.terminals",
            "action.focus",
            "ui.settings",
            "ui.commands",
            "ui.surface"
        ],
        "contributions": {
            "settings": {
                "category": "Agents",
                "description": "Manage the floating Agent Deck window.",
                "open_action": "open_surface"
            },
            "commands": [
                { "id": "open-deck", "title": "Open Agent Deck", "action": "open_surface" }
            ]
        },
        "sandbox": { "profile": "strict" }
    }"#
}

#[compio::test]
async fn extension_server_grants_permissions_and_dispatches_actions() {
    let dir = tempfile::tempdir().unwrap();
    let plugin_dir = dir.path().join("plugins").join("agent-deck");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(plugin_dir.join("plugin.json"), sample_agent_deck_json()).unwrap();

    let runtime = dir.path().join("ext-run");

    let registry =
        ExtensionRegistry::from_discovered(discover_in_dirs(&[dir.path().join("plugins")], &[]));
    let host_id = Uuid::new_v4();
    let epoch = Uuid::new_v4();
    let (server, handle, events) =
        ExtensionServer::new(&runtime, registry, host_id, epoch).unwrap();
    let (stop_tx, stop_rx) = async_channel::bounded(1);
    let (ready_tx, ready_rx) = async_channel::bounded(1);
    let task = spawn(async move { server.run(stop_rx, Some(ready_tx)).await });
    ready_rx.recv().await.unwrap();

    let stream = connect_extension(&runtime).await.unwrap();
    let (read, write) = stream.split();
    let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
        .await
        .unwrap();
    let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
        .await
        .unwrap();

    let greeting = hello(
        "ext-hello".into(),
        Some("corvid.agent-deck".into()),
        vec![
            EXTENSION_HOST_CAPABILITY.into(),
            DESKTOP_FOCUS_TARGET_CAPABILITY.into(),
        ],
    );
    writer.envelope(&greeting).await.unwrap();
    let reply = reader.next_envelope().await.unwrap().unwrap();
    let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();

    // Register requesting ui.commands + action.focus + forbidden pty.write (should be filtered out).
    let req = session.envelope(
        Some("reg-1".into()),
        Body::RegisterPlugin(RegisterPlugin {
            plugin_id: "corvid.agent-deck".into(),
            plugin_version: "0.14.0".into(),
            requested_permissions: vec![
                "ui.commands".into(),
                "action.focus".into(),
                "pty.write".into(),
            ],
            auth_token: None,
        }),
    );
    writer.envelope(&req).await.unwrap();
    let reg_reply = reader.next_envelope().await.unwrap().unwrap();
    assert_eq!(reg_reply.request_id.as_deref(), Some("reg-1"));
    match reg_reply.body {
        Some(Body::PluginRegistered(reg)) => {
            assert_eq!(reg.plugin_id, "corvid.agent-deck");
            assert!(reg.granted_permissions.contains(&"ui.commands".to_owned()));
            assert!(reg.granted_permissions.contains(&"action.focus".to_owned()));
            assert!(!reg.granted_permissions.contains(&"pty.write".to_owned()));
        }
        other => panic!("unexpected RegisterPlugin reply: {other:?}"),
    }
    assert!(matches!(
        events.recv().await.unwrap(),
        ExtensionHostEvent::PluginConnected { .. }
    ));
    assert!(handle.is_connected("corvid.agent-deck"));

    // Focus target.
    let term_id = Uuid::new_v4();
    writer
        .envelope(&session.envelope(
            Some("focus-1".into()),
            Body::FocusDesktopTarget(FocusDesktopTarget {
                host_id: host_id.to_string(),
                remote_epoch: epoch.to_string(),
                terminal_id: Some(term_id.to_string()),
                pane_id: None,
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        reader.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Pong(_))
    ));
    assert!(matches!(
        events.recv().await.unwrap(),
        ExtensionHostEvent::FocusRequested { terminal_id: Some(id), .. } if id == term_id
    ));

    // Server -> plugin InvokePluginAction.
    handle
        .invoke_or_queue_action("corvid.agent-deck", "open_surface".into())
        .unwrap();
    let pushed = reader.next_envelope().await.unwrap().unwrap();
    assert!(matches!(
        pushed.body,
        Some(Body::InvokePluginAction(InvokePluginAction { action_id, .. })) if action_id == "open_surface"
    ));

    drop(writer);
    drop(reader);
    assert!(matches!(
        events.recv().await.unwrap(),
        ExtensionHostEvent::PluginDisconnected { .. }
    ));
    drop(stop_tx);
    task.await.unwrap().unwrap();
}

#[compio::test]
async fn rejects_disabled_plugin_delivers_queued_actions_and_enforces_session_grants() {
    let dir = tempfile::tempdir().unwrap();
    let plugin_dir = dir.path().join("plugins").join("agent-deck");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(plugin_dir.join("plugin.json"), sample_agent_deck_json()).unwrap();
    let runtime = dir.path().join("ext-run");

    let plugins = discover_in_dirs(&[dir.path().join("plugins")], &[]);
    let registry = ExtensionRegistry::from_discovered(plugins.clone());
    let host_id = Uuid::new_v4();
    let epoch = Uuid::new_v4();
    let (server, handle, _events) =
        ExtensionServer::new(&runtime, registry, host_id, epoch).unwrap();
    let (stop_tx, stop_rx) = async_channel::bounded(1);
    let (ready_tx, ready_rx) = async_channel::bounded(1);
    let task = spawn(async move { server.run(stop_rx, Some(ready_tx)).await });
    ready_rx.recv().await.unwrap();

    // Queue an action before the plugin connects.
    assert!(
        !handle
            .invoke_or_queue_action("corvid.agent-deck", "open_surface".into())
            .unwrap()
    );

    // Connect requesting ONLY ui.commands (omitting action.focus).
    let stream = connect_extension(&runtime).await.unwrap();
    let (read, write) = stream.split();
    let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
        .await
        .unwrap();
    let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
        .await
        .unwrap();
    let greeting = hello(
        "ext-hello".into(),
        Some("corvid.agent-deck".into()),
        vec![EXTENSION_HOST_CAPABILITY.into()],
    );
    writer.envelope(&greeting).await.unwrap();
    let reply = reader.next_envelope().await.unwrap().unwrap();
    let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();

    writer
        .envelope(&session.envelope(
            Some("reg-1".into()),
            Body::RegisterPlugin(RegisterPlugin {
                plugin_id: "corvid.agent-deck".into(),
                plugin_version: "0.14.0".into(),
                requested_permissions: vec!["ui.commands".into()],
                auth_token: None,
            }),
        ))
        .await
        .unwrap();
    let reg_reply = reader.next_envelope().await.unwrap().unwrap();
    assert!(matches!(reg_reply.body, Some(Body::PluginRegistered(_))));

    // Queued action should be pushed immediately after RegisterPlugin.
    let pushed = reader.next_envelope().await.unwrap().unwrap();
    assert!(matches!(
        pushed.body,
        Some(Body::InvokePluginAction(InvokePluginAction { action_id, .. })) if action_id == "open_surface"
    ));

    // FocusDesktopTarget must fail because action.focus was not granted in this session.
    writer
        .envelope(&session.envelope(
            Some("focus-denied".into()),
            Body::FocusDesktopTarget(FocusDesktopTarget {
                host_id: host_id.to_string(),
                remote_epoch: epoch.to_string(),
                terminal_id: Some(Uuid::new_v4().to_string()),
                pane_id: None,
            }),
        ))
        .await
        .unwrap();
    let denied = reader.next_envelope().await.unwrap().unwrap();
    assert!(matches!(denied.body, Some(Body::Error(_))));

    drop(writer);
    drop(reader);
    drop(stop_tx);
    task.await.unwrap().unwrap();
}

#[compio::test]
async fn replace_registry_retires_and_closes_peer_when_permissions_change() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("ext");
    let plugins_dir = dir.path().join("plugins");
    let pdir = plugins_dir.join("perm-plugin");
    std::fs::create_dir_all(&pdir).unwrap();
    let write_manifest = |perms: &str| {
        std::fs::write(
            pdir.join("plugin.json"),
            format!(
                r#"{{
                    "schema_version": 1,
                    "id": "community.perm-plugin",
                    "name": "Perm Plugin",
                    "version": "0.1.0",
                    "publisher": "community",
                    "trust": "user",
                    "kind": ["background-service"],
                    "min_corvid_version": "0.14.0",
                    "entrypoint": {{ "unix": "bin" }},
                    "permissions": {perms}
                }}"#
            ),
        )
        .unwrap();
    };
    write_manifest(r#"["read.hosts", "read.terminals"]"#);

    let reg_1 = ExtensionRegistry::from_discovered(discover_in_dirs(
        &[],
        std::slice::from_ref(&plugins_dir),
    ));
    let (server, handle, _events) =
        ExtensionServer::new(&runtime, reg_1, Uuid::new_v4(), Uuid::new_v4()).unwrap();
    let (stop_tx, stop_rx) = async_channel::bounded(1);
    let (ready_tx, ready_rx) = async_channel::bounded(1);
    let task = spawn(async move { server.run(stop_rx, Some(ready_tx)).await });
    ready_rx.recv().await.unwrap();

    let stream = connect_extension(&runtime).await.unwrap();
    let (read, write) = stream.split();
    let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
        .await
        .unwrap();
    let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
        .await
        .unwrap();
    let greeting = hello(
        "ext-hello".into(),
        Some("community.perm-plugin".into()),
        vec![EXTENSION_HOST_CAPABILITY.into()],
    );
    writer.envelope(&greeting).await.unwrap();
    let reply = reader.next_envelope().await.unwrap().unwrap();
    let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();

    writer
        .envelope(&session.envelope(
            Some("reg-1".into()),
            Body::RegisterPlugin(RegisterPlugin {
                plugin_id: "community.perm-plugin".into(),
                plugin_version: "0.1.0".into(),
                requested_permissions: vec![],
                auth_token: None,
            }),
        ))
        .await
        .unwrap();
    let reg_reply = reader.next_envelope().await.unwrap().unwrap();
    assert!(matches!(reg_reply.body, Some(Body::PluginRegistered(_))));
    assert!(handle.is_connected("community.perm-plugin"));

    write_manifest(r#"["read.hosts"]"#);
    let reg_2 = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
    handle.replace_registry(reg_2);

    let retired = reader.next_envelope().await.unwrap().unwrap();
    assert!(matches!(retired.body, Some(Body::RetirePlugin(_))));
    assert!(
        reader.next_envelope().await.unwrap().is_none(),
        "session should close after RetirePlugin on permission change"
    );
    assert!(!handle.is_connected("community.perm-plugin"));

    drop(writer);
    drop(reader);
    drop(stop_tx);
    task.await.unwrap().unwrap();
}

#[compio::test]
async fn service_bus_routes_calls_events_permissions_and_hot_reload_notifications() {
    use corvid_protocol::wire::{
        CallService, PublishServiceEvent, RegisterService, SubscribeService,
    };

    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("ext");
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
        "consumer",
        r#"{
            "schema_version": 1,
            "id": "corvid.consumer",
            "name": "Consumer",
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

    let reg = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
    let (server, _handle, _events) =
        ExtensionServer::new(&runtime, reg, Uuid::new_v4(), Uuid::new_v4()).unwrap();
    let (stop_tx, stop_rx) = async_channel::bounded(1);
    let (ready_tx, ready_rx) = async_channel::bounded(1);
    let task = spawn(async move { server.run(stop_rx, Some(ready_tx)).await });
    ready_rx.recv().await.unwrap();

    let connect_plugin = |plugin_id: &str| {
        let runtime = runtime.clone();
        let plugin_id = plugin_id.to_owned();
        async move {
            let stream = connect_extension(&runtime).await.unwrap();
            let (read, write) = stream.split();
            let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
                .await
                .unwrap();
            let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
                .await
                .unwrap();
            let greeting = hello(
                format!("hello-{plugin_id}"),
                Some(plugin_id.clone()),
                vec![
                    EXTENSION_HOST_CAPABILITY.into(),
                    EXTENSION_SERVICE_BUS_CAPABILITY.into(),
                ],
            );
            writer.envelope(&greeting).await.unwrap();
            let reply = reader.next_envelope().await.unwrap().unwrap();
            let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();
            writer
                .envelope(&session.envelope(
                    Some("reg-1".into()),
                    Body::RegisterPlugin(RegisterPlugin {
                        plugin_id: plugin_id.clone(),
                        plugin_version: "0.1.0".into(),
                        requested_permissions: vec![],
                        auth_token: None,
                    }),
                ))
                .await
                .unwrap();
            let reg_reply = reader.next_envelope().await.unwrap().unwrap();
            assert!(matches!(reg_reply.body, Some(Body::PluginRegistered(_))));
            (session, writer, reader)
        }
    };

    // 1. Consumer connects and subscribes before provider registers.
    let (cons_session, mut cons_w, mut cons_r) = connect_plugin("corvid.consumer").await;
    cons_w
        .envelope(&cons_session.envelope(
            Some("sub-1".into()),
            Body::SubscribeService(SubscribeService {
                service_id: "ai.agents.v1".into(),
                topics: vec!["agents.updated".into()],
                host_id: None,
                unsubscribe: false,
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        cons_r.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Pong(_))
    ));

    // 2. Provider connects and registers "ai.agents.v1".
    let (prov_session, mut prov_w, mut prov_r) = connect_plugin("corvid.ai-agents").await;
    prov_w
        .envelope(&prov_session.envelope(
            Some("svc-reg-1".into()),
            Body::RegisterService(RegisterService {
                plugin_id: "corvid.ai-agents".into(),
                service_ids: vec!["ai.agents.v1".into()],
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        prov_r.next_envelope().await.unwrap().unwrap().body,
        Some(Body::ServiceRegistered(r)) if r.registered_service_ids == vec!["ai.agents.v1"]
    ));

    // Consumer receives ServiceProviderChanged { available: true }.
    assert!(matches!(
        cons_r.next_envelope().await.unwrap().unwrap().body,
        Some(Body::ServiceProviderChanged(c))
            if c.service_id == "ai.agents.v1"
                && c.available
                && c.provider_plugin_id.as_deref() == Some("corvid.ai-agents")
    ));

    // Unlisted service registration must be rejected.
    prov_w
        .envelope(&prov_session.envelope(
            Some("svc-reg-bad".into()),
            Body::RegisterService(RegisterService {
                plugin_id: "corvid.ai-agents".into(),
                service_ids: vec!["not.declared.v1".into()],
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        prov_r.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Error(_))
    ));

    // 3. Consumer calls service -> Provider receives ServiceCallRequest and replies.
    cons_w
        .envelope(&cons_session.envelope(
            Some("call-1".into()),
            Body::CallService(CallService {
                service_id: "ai.agents.v1".into(),
                method: "list_providers".into(),
                payload_json: br#"{"include_custom":true}"#.to_vec(),
                host_id: None,
            }),
        ))
        .await
        .unwrap();

    let call_req = match prov_r.next_envelope().await.unwrap().unwrap().body {
        Some(Body::ServiceCallRequest(req)) => req,
        other => panic!("expected ServiceCallRequest, got {other:?}"),
    };
    assert_eq!(call_req.caller_plugin_id, "corvid.consumer");
    assert_eq!(call_req.method, "list_providers");

    // Spoofed ServiceResponse from consumer must be ignored; real provider response succeeds.
    cons_w
        .envelope(&cons_session.envelope(
            None,
            Body::ServiceResponse(ServiceResponse {
                call_id: call_req.call_id.clone(),
                ok: true,
                payload_json: b"spoofed".to_vec(),
                error_code: None,
                error_message: None,
            }),
        ))
        .await
        .unwrap();
    prov_w
        .envelope(&prov_session.envelope(
            None,
            Body::ServiceResponse(ServiceResponse {
                call_id: call_req.call_id.clone(),
                ok: true,
                payload_json: br#"{"providers":["claude"]}"#.to_vec(),
                error_code: None,
                error_message: None,
            }),
        ))
        .await
        .unwrap();

    let call_reply = cons_r.next_envelope().await.unwrap().unwrap();
    assert_eq!(call_reply.request_id.as_deref(), Some("call-1"));
    assert!(matches!(
        call_reply.body,
        Some(Body::ServiceResponse(r))
            if r.ok && r.payload_json == br#"{"providers":["claude"]}"#
    ));

    // 4. Publish events: matching topic delivered, non-matching topic filtered out.
    prov_w
        .envelope(&prov_session.envelope(
            Some("pub-ignored".into()),
            Body::PublishServiceEvent(PublishServiceEvent {
                service_id: "ai.agents.v1".into(),
                topic: "other.topic".into(),
                payload_json: b"{}".to_vec(),
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        prov_r.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Pong(_))
    ));
    prov_w
        .envelope(&prov_session.envelope(
            Some("pub-ok".into()),
            Body::PublishServiceEvent(PublishServiceEvent {
                service_id: "ai.agents.v1".into(),
                topic: "agents.updated".into(),
                payload_json: br#"{"count":3}"#.to_vec(),
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        prov_r.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Pong(_))
    ));
    let batch = cons_r.next_envelope().await.unwrap().unwrap();
    assert!(matches!(
        batch.body,
        Some(Body::ServiceEventBatch(b))
            if b.events.len() == 1
                && b.events[0].topic == "agents.updated"
                && b.events[0].payload_json == br#"{"count":3}"#
    ));

    // 5. Hot-reload resilience: provider disconnects -> consumer gets available: false.
    drop(prov_w);
    drop(prov_r);
    assert!(matches!(
        cons_r.next_envelope().await.unwrap().unwrap().body,
        Some(Body::ServiceProviderChanged(c))
            if c.service_id == "ai.agents.v1" && !c.available && c.provider_plugin_id.is_none()
    ));

    // Provider reconnects & re-registers -> consumer gets available: true without reconnecting.
    let (prov_session2, mut prov_w2, mut prov_r2) = connect_plugin("corvid.ai-agents").await;
    prov_w2
        .envelope(&prov_session2.envelope(
            Some("svc-reg-2".into()),
            Body::RegisterService(RegisterService {
                plugin_id: "corvid.ai-agents".into(),
                service_ids: vec!["ai.agents.v1".into()],
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        prov_r2.next_envelope().await.unwrap().unwrap().body,
        Some(Body::ServiceRegistered(_))
    ));
    assert!(matches!(
        cons_r.next_envelope().await.unwrap().unwrap().body,
        Some(Body::ServiceProviderChanged(c))
            if c.service_id == "ai.agents.v1" && c.available
    ));

    drop(cons_w);
    drop(cons_r);
    drop(prov_w2);
    drop(prov_r2);
    drop(stop_tx);
    task.await.unwrap().unwrap();
}

#[compio::test]
async fn register_commands_and_launch_plugin_pane_enforce_permissions_and_lifecycle() {
    use corvid_extension_host::PluginLaunchTarget;
    use corvid_protocol::wire::{
        LaunchPluginPane, PluginCommandContribution, PluginLaunchTarget as WireLaunchTarget,
        RegisterPluginCommands,
    };

    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("ext");
    let plugins_dir = dir.path().join("plugins");
    let pdir = plugins_dir.join("launcher");
    std::fs::create_dir_all(&pdir).unwrap();
    std::fs::write(
        pdir.join("plugin.json"),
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
            "permissions": ["action.launch_pane", "ui.commands"]
        }"#,
    )
    .unwrap();

    let reg = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
    let (server, handle, events) =
        ExtensionServer::new(&runtime, reg, Uuid::new_v4(), Uuid::new_v4()).unwrap();
    let (stop_tx, stop_rx) = async_channel::bounded(1);
    let (ready_tx, ready_rx) = async_channel::bounded(1);
    let task = spawn(async move { server.run(stop_rx, Some(ready_tx)).await });
    ready_rx.recv().await.unwrap();

    let stream = connect_extension(&runtime).await.unwrap();
    let (read, write) = stream.split();
    let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
        .await
        .unwrap();
    let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
        .await
        .unwrap();
    let greeting = hello(
        "hello-launcher".into(),
        Some("corvid.ai-agents".into()),
        vec![EXTENSION_HOST_CAPABILITY.into()],
    );
    writer.envelope(&greeting).await.unwrap();
    let reply = reader.next_envelope().await.unwrap().unwrap();
    let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();
    writer
        .envelope(&session.envelope(
            Some("reg-1".into()),
            Body::RegisterPlugin(RegisterPlugin {
                plugin_id: "corvid.ai-agents".into(),
                plugin_version: "0.1.0".into(),
                requested_permissions: vec!["action.launch_pane".into(), "ui.commands".into()],
                auth_token: None,
            }),
        ))
        .await
        .unwrap();
    let _ = reader.next_envelope().await.unwrap().unwrap();
    let _ = events.recv().await.unwrap();

    writer
        .envelope(&session.envelope(
            Some("cmds-1".into()),
            Body::RegisterPluginCommands(RegisterPluginCommands {
                plugin_id: "corvid.ai-agents".into(),
                commands: vec![PluginCommandContribution {
                    id: "launch-claude".into(),
                    title: "Launch Claude Code".into(),
                    action_id: None,
                }],
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        reader.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Pong(_))
    ));
    assert!(matches!(
        events.recv().await.unwrap(),
        ExtensionHostEvent::CommandsUpdated { ref plugin_id } if plugin_id == "corvid.ai-agents"
    ));
    let registered_cmds = handle.command_entries();
    assert_eq!(registered_cmds.len(), 1);
    assert_eq!(registered_cmds[0].command_id, "launch-claude");
    assert_eq!(registered_cmds[0].title, "Launch Claude Code");
    assert_eq!(registered_cmds[0].action_id, "launch-claude");

    writer
        .envelope(&session.envelope(
            Some("launch-1".into()),
            Body::LaunchPluginPane(LaunchPluginPane {
                plugin_id: "corvid.ai-agents".into(),
                label: "Claude Code".into(),
                argv: vec!["claude".into()],
                target: WireLaunchTarget::NewTab as i32,
                host_id: None,
                workspace_id: None,
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        reader.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Pong(_))
    ));
    assert!(matches!(
        events.recv().await.unwrap(),
        ExtensionHostEvent::PaneLaunchRequested(req)
            if req.plugin_id == "corvid.ai-agents"
                && req.label == "Claude Code"
                && req.argv == vec!["claude".to_owned()]
                && req.target == PluginLaunchTarget::NewTab
    ));

    // Shell wrapper argv must be rejected with InvalidArgument.
    writer
        .envelope(&session.envelope(
            Some("launch-shell-bad".into()),
            Body::LaunchPluginPane(LaunchPluginPane {
                plugin_id: "corvid.ai-agents".into(),
                label: "Shell".into(),
                argv: vec!["bash".into(), "-c".into(), "id".into()],
                target: WireLaunchTarget::NewTab as i32,
                host_id: None,
                workspace_id: None,
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        reader.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Error(_))
    ));

    // Empty argv must be rejected.
    writer
        .envelope(&session.envelope(
            Some("launch-bad".into()),
            Body::LaunchPluginPane(LaunchPluginPane {
                plugin_id: "corvid.ai-agents".into(),
                label: "Bad".into(),
                argv: Vec::new(),
                target: WireLaunchTarget::NewTab as i32,
                host_id: None,
                workspace_id: None,
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        reader.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Error(_))
    ));

    // RequestSessionRestore without action.restore_session must be rejected with PermissionDenied.
    use corvid_protocol::wire::RequestSessionRestore;
    let ws_id = Uuid::new_v4().to_string();
    writer
        .envelope(&session.envelope(
            Some("restore-denied".into()),
            Body::RequestSessionRestore(RequestSessionRestore {
                plugin_id: "corvid.ai-agents".into(),
                workspace_id: ws_id.clone(),
                pane_id: None,
                mode: SessionRestoreMode::Resume as i32,
                host_id: None,
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        reader.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Error(_))
    ));

    drop(writer);
    drop(reader);
    // Disconnecting cleans up dynamic commands and emits CommandsUpdated.
    let mut saw_cleared = false;
    for _ in 0..4 {
        match events.recv().await {
            Ok(ExtensionHostEvent::CommandsUpdated { plugin_id })
                if plugin_id == "corvid.ai-agents" =>
            {
                saw_cleared = true;
                break;
            }
            Ok(_) => continue,
            Err(_) => break,
        }
    }
    assert!(saw_cleared);
    assert!(handle.command_entries().is_empty());

    drop(stop_tx);
    task.await.unwrap().unwrap();
}

#[compio::test]
async fn request_session_restore_enforces_permission_and_validates_args() {
    use corvid_protocol::wire::RequestSessionRestore;

    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("ext");
    let plugins_dir = dir.path().join("plugins");
    let pdir = plugins_dir.join("restorer");
    std::fs::create_dir_all(&pdir).unwrap();
    std::fs::write(
        pdir.join("plugin.json"),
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
            "permissions": ["action.restore_session"]
        }"#,
    )
    .unwrap();

    let reg = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
    let (server, _handle, events) =
        ExtensionServer::new(&runtime, reg, Uuid::new_v4(), Uuid::new_v4()).unwrap();
    let (stop_tx, stop_rx) = async_channel::bounded(1);
    let (ready_tx, ready_rx) = async_channel::bounded(1);
    let task = spawn(async move { server.run(stop_rx, Some(ready_tx)).await });
    ready_rx.recv().await.unwrap();

    let stream = connect_extension(&runtime).await.unwrap();
    let (read, write) = stream.split();
    let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
        .await
        .unwrap();
    let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
        .await
        .unwrap();
    let greeting = hello(
        "hello-restore".into(),
        Some("corvid.ai-agents".into()),
        vec![EXTENSION_HOST_CAPABILITY.into()],
    );
    writer.envelope(&greeting).await.unwrap();
    let reply = reader.next_envelope().await.unwrap().unwrap();
    let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();
    writer
        .envelope(&session.envelope(
            Some("reg-1".into()),
            Body::RegisterPlugin(RegisterPlugin {
                plugin_id: "corvid.ai-agents".into(),
                plugin_version: "0.1.0".into(),
                requested_permissions: vec!["action.restore_session".into()],
                auth_token: None,
            }),
        ))
        .await
        .unwrap();
    let _ = reader.next_envelope().await.unwrap().unwrap();
    let _ = events.recv().await.unwrap();

    let ws_id = Uuid::new_v4().to_string();
    writer
        .envelope(&session.envelope(
            Some("restore-ok".into()),
            Body::RequestSessionRestore(RequestSessionRestore {
                plugin_id: "corvid.ai-agents".into(),
                workspace_id: ws_id.clone(),
                pane_id: None,
                mode: SessionRestoreMode::Resume as i32,
                host_id: None,
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        reader.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Pong(_))
    ));
    assert!(matches!(
        events.recv().await.unwrap(),
        ExtensionHostEvent::SessionRestoreRequested(req)
            if req.workspace_id == ws_id && req.mode == SessionRestoreMode::Resume as i32
    ));

    writer
        .envelope(&session.envelope(
            Some("restore-bad-ws".into()),
            Body::RequestSessionRestore(RequestSessionRestore {
                plugin_id: "corvid.ai-agents".into(),
                workspace_id: "not-a-uuid".into(),
                pane_id: None,
                mode: SessionRestoreMode::Resume as i32,
                host_id: None,
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        reader.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Error(_))
    ));

    drop(writer);
    drop(reader);
    drop(stop_tx);
    task.await.unwrap().unwrap();
}

#[compio::test]
async fn storage_and_http_enforce_permissions_and_isolation() {
    use corvid_protocol::wire::{
        PluginHttpRequest, PluginStorageDelete, PluginStorageGet, PluginStorageSet,
    };
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let runtime = dir.path().join("runtime");
    let plugins_dir = dir.path().join("plugins");
    let storage_dir = dir.path().join("storage");
    std::fs::create_dir_all(&plugins_dir).unwrap();

    let p1_dir = plugins_dir.join("corvid.storage-a");
    std::fs::create_dir_all(&p1_dir).unwrap();
    std::fs::write(
        p1_dir.join("plugin.json"),
        r#"{
            "schema_version": 1,
            "id": "corvid.storage-a",
            "name": "Storage A",
            "version": "0.1.0",
            "publisher": "corvid",
            "trust": "user",
            "kind": ["background-service"],
            "min_corvid_version": "0.15.0",
            "entrypoint": { "unix": "storage-a" },
            "permissions": ["storage.private", "net.http"],
            "sandbox": { "allow_http_domains": ["api.github.com"] }
        }"#,
    )
    .unwrap();

    let p2_dir = plugins_dir.join("corvid.storage-b");
    std::fs::create_dir_all(&p2_dir).unwrap();
    std::fs::write(
        p2_dir.join("plugin.json"),
        r#"{
            "schema_version": 1,
            "id": "corvid.storage-b",
            "name": "Storage B",
            "version": "0.1.0",
            "publisher": "corvid",
            "trust": "user",
            "kind": ["background-service"],
            "min_corvid_version": "0.15.0",
            "entrypoint": { "unix": "storage-b" },
            "permissions": []
        }"#,
    )
    .unwrap();

    let reg = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
    let (server, handle, _events) = ExtensionServer::new_with_storage_dir(
        &runtime,
        &storage_dir,
        reg,
        Uuid::new_v4(),
        Uuid::new_v4(),
    )
    .unwrap();
    let token_a = handle.issue_plugin_token("corvid.storage-a");
    let token_b = handle.issue_plugin_token("corvid.storage-b");
    let (stop_tx, stop_rx) = async_channel::bounded(1);
    let (ready_tx, ready_rx) = async_channel::bounded(1);
    let task = spawn(async move { server.run(stop_rx, Some(ready_tx)).await });
    ready_rx.recv().await.unwrap();

    let connect_and_register = |plugin_id: &str, perms: Vec<String>, token: String| {
        let runtime = runtime.clone();
        let plugin_id = plugin_id.to_owned();
        async move {
            let stream = connect_extension(&runtime).await.unwrap();
            let (read, write) = stream.split();
            let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
                .await
                .unwrap();
            let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
                .await
                .unwrap();
            let greeting = hello(
                format!("hello-{plugin_id}"),
                Some(plugin_id.clone()),
                vec![EXTENSION_HOST_CAPABILITY.into()],
            );
            writer.envelope(&greeting).await.unwrap();
            let reply = reader.next_envelope().await.unwrap().unwrap();
            let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();
            writer
                .envelope(&session.envelope(
                    Some("reg".into()),
                    Body::RegisterPlugin(RegisterPlugin {
                        plugin_id,
                        plugin_version: "0.1.0".into(),
                        requested_permissions: perms,
                        auth_token: Some(token),
                    }),
                ))
                .await
                .unwrap();
            let _ = reader.next_envelope().await.unwrap().unwrap();
            (session, writer, reader)
        }
    };

    let (s1, mut w1, mut r1) = connect_and_register(
        "corvid.storage-a",
        vec!["storage.private".into(), "net.http".into()],
        token_a,
    )
    .await;
    let (s2, mut w2, mut r2) = connect_and_register("corvid.storage-b", vec![], token_b).await;

    // Set + get + delete round-trip for plugin A.
    w1.envelope(&s1.envelope(
        Some("set-1".into()),
        Body::PluginStorageSet(PluginStorageSet {
            plugin_id: "corvid.storage-a".into(),
            key: "token".into(),
            value: b"secret-val".to_vec(),
        }),
    ))
    .await
    .unwrap();
    assert!(matches!(
        r1.next_envelope().await.unwrap().unwrap().body,
        Some(Body::PluginStorageResult(r)) if r.found
    ));

    w1.envelope(&s1.envelope(
        Some("get-1".into()),
        Body::PluginStorageGet(PluginStorageGet {
            plugin_id: "corvid.storage-a".into(),
            key: "token".into(),
        }),
    ))
    .await
    .unwrap();
    assert!(matches!(
        r1.next_envelope().await.unwrap().unwrap().body,
        Some(Body::PluginStorageResult(r))
            if r.found && r.value.as_deref() == Some(b"secret-val".as_slice())
    ));

    // Disallowed domain rejected for plugin A.
    w1.envelope(&s1.envelope(
        Some("http-bad".into()),
        Body::PluginHttpRequest(PluginHttpRequest {
            plugin_id: "corvid.storage-a".into(),
            method: "GET".into(),
            url: "https://evil.example.com/data".into(),
            headers: Vec::new(),
            body: Vec::new(),
            timeout_ms: None,
        }),
    ))
    .await
    .unwrap();
    assert!(matches!(
        r1.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Error(_))
    ));

    // Plugin B without storage.private or net.http is denied.
    w2.envelope(&s2.envelope(
        Some("get-denied".into()),
        Body::PluginStorageGet(PluginStorageGet {
            plugin_id: "corvid.storage-b".into(),
            key: "token".into(),
        }),
    ))
    .await
    .unwrap();
    assert!(matches!(
        r2.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Error(_))
    ));

    w2.envelope(&s2.envelope(
        Some("http-denied".into()),
        Body::PluginHttpRequest(PluginHttpRequest {
            plugin_id: "corvid.storage-b".into(),
            method: "GET".into(),
            url: "https://api.github.com/zen".into(),
            headers: Vec::new(),
            body: Vec::new(),
            timeout_ms: None,
        }),
    ))
    .await
    .unwrap();
    assert!(matches!(
        r2.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Error(_))
    ));

    // Delete round-trip for plugin A.
    w1.envelope(&s1.envelope(
        Some("del-1".into()),
        Body::PluginStorageDelete(PluginStorageDelete {
            plugin_id: "corvid.storage-a".into(),
            key: "token".into(),
        }),
    ))
    .await
    .unwrap();
    assert!(matches!(
        r1.next_envelope().await.unwrap().unwrap().body,
        Some(Body::PluginStorageResult(r)) if r.found
    ));

    drop((w1, r1, w2, r2));
    drop(stop_tx);
    task.await.unwrap().unwrap();
}

#[compio::test]
async fn workspace_and_scm_mediation_enforces_permissions_and_roundtrips() {
    use corvid_protocol::wire::WorkspaceDirEntry;
    use tempfile::tempdir;

    struct MockMediator;
    impl ExtensionHostMediator for MockMediator {
        fn workspace_read_file(
            &self,
            req: WorkspaceReadFileRequest,
        ) -> Result<WorkspaceReadFileResponse, ProtocolFault> {
            Ok(WorkspaceReadFileResponse {
                content: req.relative_path.into_bytes(),
                truncated: false,
                total_bytes: 7,
                is_binary: false,
            })
        }

        fn workspace_list_dir(
            &self,
            _req: WorkspaceListDirRequest,
        ) -> Result<WorkspaceListDirResponse, ProtocolFault> {
            Ok(WorkspaceListDirResponse {
                entries: vec![WorkspaceDirEntry {
                    name: "Cargo.toml".into(),
                    is_dir: false,
                    size_bytes: 120,
                }],
                truncated: false,
            })
        }

        fn workspace_git_query(
            &self,
            req: WorkspaceGitQueryRequest,
        ) -> Result<WorkspaceGitQueryResponse, ProtocolFault> {
            Ok(WorkspaceGitQueryResponse {
                stdout: req.op.into_bytes(),
                truncated: false,
                exit_code: 0,
            })
        }
    }

    let dir = tempdir().unwrap();
    let runtime = dir.path().join("runtime");
    let plugins_dir = dir.path().join("plugins");
    let storage_dir = dir.path().join("storage");
    std::fs::create_dir_all(&plugins_dir).unwrap();

    let p1_dir = plugins_dir.join("corvid.reviewer");
    std::fs::create_dir_all(&p1_dir).unwrap();
    std::fs::write(
        p1_dir.join("plugin.json"),
        r#"{
            "schema_version": 1,
            "id": "corvid.reviewer",
            "name": "Reviewer",
            "version": "0.1.0",
            "publisher": "corvid",
            "trust": "user",
            "kind": ["background-service"],
            "min_corvid_version": "0.15.0",
            "entrypoint": { "unix": "reviewer" },
            "permissions": ["read.workspace_files", "read.workspace_git"]
        }"#,
    )
    .unwrap();

    let reg = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
    let (server, handle, _events) = ExtensionServer::new_with_storage_dir(
        &runtime,
        &storage_dir,
        reg,
        Uuid::new_v4(),
        Uuid::new_v4(),
    )
    .unwrap();
    handle.set_mediator(Arc::new(MockMediator));
    let token_rev = handle.issue_plugin_token("corvid.reviewer");
    let (stop_tx, stop_rx) = async_channel::bounded(1);
    let (ready_tx, ready_rx) = async_channel::bounded(1);
    let task = spawn(async move { server.run(stop_rx, Some(ready_tx)).await });
    ready_rx.recv().await.unwrap();

    let stream = connect_extension(&runtime).await.unwrap();
    let (read, write) = stream.split();
    let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
        .await
        .unwrap();
    let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
        .await
        .unwrap();
    let greeting = hello(
        "hello-rev".into(),
        Some("corvid.reviewer".into()),
        vec![EXTENSION_HOST_CAPABILITY.into()],
    );
    writer.envelope(&greeting).await.unwrap();
    let reply = reader.next_envelope().await.unwrap().unwrap();
    let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();
    writer
        .envelope(&session.envelope(
            Some("reg".into()),
            Body::RegisterPlugin(RegisterPlugin {
                plugin_id: "corvid.reviewer".into(),
                plugin_version: "0.1.0".into(),
                requested_permissions: vec![
                    "read.workspace_files".into(),
                    "read.workspace_git".into(),
                ],
                auth_token: Some(token_rev),
            }),
        ))
        .await
        .unwrap();
    let _ = reader.next_envelope().await.unwrap().unwrap();

    // Allowed workspace file read round-trip.
    writer
        .envelope(&session.envelope(
            Some("rf-1".into()),
            Body::WorkspaceReadFileRequest(WorkspaceReadFileRequest {
                workspace_id: Uuid::new_v4().to_string(),
                relative_path: "src/lib.rs".into(),
                max_bytes: None,
                offset: None,
                host_id: None,
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        reader.next_envelope().await.unwrap().unwrap().body,
        Some(Body::WorkspaceReadFileResponse(r)) if r.content == b"src/lib.rs"
    ));

    // Allowed workspace dir listing round-trip.
    writer
        .envelope(&session.envelope(
            Some("ld-1".into()),
            Body::WorkspaceListDirRequest(WorkspaceListDirRequest {
                workspace_id: Uuid::new_v4().to_string(),
                relative_path: String::new(),
                host_id: None,
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        reader.next_envelope().await.unwrap().unwrap().body,
        Some(Body::WorkspaceListDirResponse(r)) if r.entries.len() == 1
    ));

    // Allowed git query round-trip.
    writer
        .envelope(&session.envelope(
            Some("git-1".into()),
            Body::WorkspaceGitQueryRequest(WorkspaceGitQueryRequest {
                workspace_id: Uuid::new_v4().to_string(),
                op: "status".into(),
                args: Vec::new(),
                max_bytes: None,
                host_id: None,
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        reader.next_envelope().await.unwrap().unwrap().body,
        Some(Body::WorkspaceGitQueryResponse(r)) if r.stdout == b"status"
    ));

    drop((writer, reader));
    drop(stop_tx);
    task.await.unwrap().unwrap();
}

#[compio::test]
async fn token_auth_rejects_spoofed_or_missing_token_without_evicting_active_peer() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("runtime");
    let plugins_dir = dir.path().join("plugins");
    let storage_dir = dir.path().join("storage");
    let p_dir = plugins_dir.join("corvid.target");
    std::fs::create_dir_all(&p_dir).unwrap();
    std::fs::write(
        p_dir.join("plugin.json"),
        r#"{
            "schema_version": 1,
            "id": "corvid.target",
            "name": "Target",
            "version": "0.1.0",
            "publisher": "corvid",
            "trust": "user",
            "kind": ["background-service"],
            "min_corvid_version": "0.15.0",
            "entrypoint": { "unix": "target" },
            "permissions": ["read.hosts"]
        }"#,
    )
    .unwrap();

    let reg = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
    let (server, handle, _events) = ExtensionServer::new_with_storage_dir(
        &runtime,
        &storage_dir,
        reg,
        Uuid::new_v4(),
        Uuid::new_v4(),
    )
    .unwrap();
    let valid_token = handle.issue_plugin_token("corvid.target");
    let (stop_tx, stop_rx) = async_channel::bounded(1);
    let (ready_tx, ready_rx) = async_channel::bounded(1);
    let task = spawn(async move { server.run(stop_rx, Some(ready_tx)).await });
    ready_rx.recv().await.unwrap();

    let register = |token: Option<String>| {
        let runtime = runtime.clone();
        async move {
            let stream = connect_extension(&runtime).await.unwrap();
            let (read, write) = stream.split();
            let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
                .await
                .unwrap();
            let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
                .await
                .unwrap();
            let greeting = hello(
                "hello".into(),
                Some("corvid.target".into()),
                vec![EXTENSION_HOST_CAPABILITY.into()],
            );
            writer.envelope(&greeting).await.unwrap();
            let reply = reader.next_envelope().await.unwrap().unwrap();
            let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();
            writer
                .envelope(&session.envelope(
                    Some("reg".into()),
                    Body::RegisterPlugin(RegisterPlugin {
                        plugin_id: "corvid.target".into(),
                        plugin_version: "0.1.0".into(),
                        requested_permissions: vec!["read.hosts".into()],
                        auth_token: token,
                    }),
                ))
                .await
                .unwrap();
            let resp = reader.next_envelope().await.unwrap().unwrap();
            (session, writer, reader, resp)
        }
    };

    let (s_legit, mut w_legit, mut r_legit, reg_ok) = register(Some(valid_token)).await;
    assert!(matches!(reg_ok.body, Some(Body::PluginRegistered(_))));

    // Spoofed/missing token must be rejected with Unauthorized and leave active peer untouched.
    for bad in [None, Some("wrong-token".into())] {
        let (_s_bad, _w_bad, _r_bad, resp) = register(bad).await;
        assert!(
            matches!(resp.body, Some(Body::Error(ref e)) if e.code == "Unauthorized"),
            "expected Unauthorized, got {:?}",
            resp.body
        );
    }

    w_legit
        .envelope(&s_legit.envelope(
            Some("ping".into()),
            Body::Ping(corvid_protocol::wire::Ping {}),
        ))
        .await
        .unwrap();
    assert!(matches!(
        r_legit.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Pong(_))
    ));

    drop((w_legit, r_legit));
    drop(stop_tx);
    task.await.unwrap().unwrap();
}

#[compio::test]
async fn extension_server_proxies_hub_queries_with_manifest_permissions() {
    use corvid_protocol::wire::{ListHubHosts, ListHubTerminals};

    #[derive(Default)]
    struct NoopActions;
    impl corvid_hub::HubActionHandler for NoopActions {
        fn focus_terminal(
            &self,
            _target: corvid_hub::HubTerminalTarget,
        ) -> std::result::Result<(), (String, String)> {
            Ok(())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let hub_dir = dir.path().join("hub");
    let ext_dir = dir.path().join("ext");
    let plugins_dir = dir.path().join("plugins");
    let p_dir = plugins_dir.join("corvid.hosts-only");
    std::fs::create_dir_all(&p_dir).unwrap();
    std::fs::write(
        p_dir.join("plugin.json"),
        r#"{
            "schema_version": 1,
            "id": "corvid.hosts-only",
            "name": "Hosts Only",
            "version": "0.1.0",
            "publisher": "corvid",
            "trust": "user",
            "kind": ["background-service"],
            "min_corvid_version": "0.15.0",
            "entrypoint": { "unix": "hosts-only" },
            "permissions": ["read.hosts"]
        }"#,
    )
    .unwrap();

    let actions = Arc::new(NoopActions);
    let (hub_server, hub_handle) =
        corvid_hub::HubServer::new(&hub_dir, Uuid::new_v4(), Uuid::new_v4(), actions.clone())
            .unwrap();
    let (hub_stop_tx, hub_stop_rx) = async_channel::bounded(1);
    let (hub_ready_tx, hub_ready_rx) = async_channel::bounded(1);
    let hub_task = spawn(async move { hub_server.run(hub_stop_rx, Some(hub_ready_tx)).await });
    hub_ready_rx.recv().await.unwrap();

    let host_id = Uuid::new_v4();
    hub_handle.set_host_connection(
        host_id,
        "local".into(),
        corvid_hub::HostConnectionState::Ready,
    );

    let reg = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
    let (ext_server, ext_handle, _events) =
        ExtensionServer::new(&ext_dir, reg, Uuid::new_v4(), Uuid::new_v4()).unwrap();
    ext_handle.set_hub(hub_handle, actions);
    let (ext_stop_tx, ext_stop_rx) = async_channel::bounded(1);
    let (ext_ready_tx, ext_ready_rx) = async_channel::bounded(1);
    let ext_task = spawn(async move { ext_server.run(ext_stop_rx, Some(ext_ready_tx)).await });
    ext_ready_rx.recv().await.unwrap();

    let stream = connect_extension(&ext_dir).await.unwrap();
    let (read, write) = stream.split();
    let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
        .await
        .unwrap();
    let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
        .await
        .unwrap();
    let greeting = hello(
        "hello".into(),
        Some("corvid.hosts-only".into()),
        vec![EXTENSION_HOST_CAPABILITY.into()],
    );
    writer.envelope(&greeting).await.unwrap();
    let reply = reader.next_envelope().await.unwrap().unwrap();
    let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();
    writer
        .envelope(&session.envelope(
            Some("reg".into()),
            Body::RegisterPlugin(RegisterPlugin {
                plugin_id: "corvid.hosts-only".into(),
                plugin_version: "0.1.0".into(),
                requested_permissions: vec!["read.hosts".into()],
                auth_token: None,
            }),
        ))
        .await
        .unwrap();
    let _ = reader.next_envelope().await.unwrap().unwrap();

    // read.hosts allowed.
    writer
        .envelope(&session.envelope(Some("hosts".into()), Body::ListHubHosts(ListHubHosts {})))
        .await
        .unwrap();
    assert!(matches!(
        reader.next_envelope().await.unwrap().unwrap().body,
        Some(Body::HubHostList(r)) if r.hosts.len() == 1
    ));

    // read.terminals denied.
    writer
        .envelope(&session.envelope(
            Some("terminals".into()),
            Body::ListHubTerminals(ListHubTerminals { host_id: None }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        reader.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Error(e)) if e.code == "PermissionDenied"
    ));

    drop((writer, reader));
    drop(ext_stop_tx);
    drop(hub_stop_tx);
    ext_task.await.unwrap().unwrap();
    hub_task.await.unwrap().unwrap();
}

#[compio::test]
async fn extension_server_enforces_read_terminals_and_redacts_user_vars_without_permission() {
    use std::collections::BTreeMap;

    use corvid_hub::{HostSnapshot, HubTerminalKey, HubTerminalRecord};
    use corvid_protocol::wire::{
        HubTopic, ListHubTerminals, ProgramResumeInfo, SubscribeHubEvents, UserVar,
    };

    #[derive(Default)]
    struct NoopActions;
    impl corvid_hub::HubActionHandler for NoopActions {
        fn focus_terminal(
            &self,
            _target: corvid_hub::HubTerminalTarget,
        ) -> std::result::Result<(), (String, String)> {
            Ok(())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let hub_dir = dir.path().join("hub");
    let ext_dir = dir.path().join("ext");
    let plugins_dir = dir.path().join("plugins");
    for (id, perms) in [
        ("corvid.no-terms", r#"["read.hosts"]"#),
        ("corvid.terms-only", r#"["read.terminals"]"#),
        (
            "corvid.terms-and-vars",
            r#"["read.terminals", "read.user_vars"]"#,
        ),
    ] {
        let p_dir = plugins_dir.join(id);
        std::fs::create_dir_all(&p_dir).unwrap();
        std::fs::write(
            p_dir.join("plugin.json"),
            format!(
                r#"{{
                    "schema_version": 1,
                    "id": "{id}",
                    "name": "{id}",
                    "version": "0.1.0",
                    "publisher": "corvid",
                    "trust": "user",
                    "kind": ["background-service"],
                    "min_corvid_version": "0.15.0",
                    "entrypoint": {{ "unix": "bin" }},
                    "permissions": {perms}
                }}"#
            ),
        )
        .unwrap();
    }

    let actions = Arc::new(NoopActions);
    let (hub_server, hub_handle) =
        corvid_hub::HubServer::new(&hub_dir, Uuid::new_v4(), Uuid::new_v4(), actions.clone())
            .unwrap();
    let (hub_stop_tx, hub_stop_rx) = async_channel::bounded(1);
    let (hub_ready_tx, hub_ready_rx) = async_channel::bounded(1);
    let hub_task = spawn(async move { hub_server.run(hub_stop_rx, Some(hub_ready_tx)).await });
    hub_ready_rx.recv().await.unwrap();

    let host_id = Uuid::new_v4();
    let epoch = Uuid::new_v4();
    let pane_id = Uuid::new_v4();
    let term_key = HubTerminalKey {
        host_id,
        epoch,
        pane_id,
    };
    hub_handle.upsert_host_snapshot(
        host_id,
        "local".into(),
        HostSnapshot {
            epoch,
            sequence: 1,
            terminals: BTreeMap::from([(
                term_key,
                HubTerminalRecord {
                    key: term_key,
                    terminal_id: Some(Uuid::new_v4()),
                    workspace_id: Uuid::new_v4(),
                    tab_id: Uuid::new_v4(),
                    workspace_label: None,
                    pane_title: Some("Claude".into()),
                    is_live: true,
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
                    user_vars: vec![UserVar {
                        key: "corvid_session_id".into(),
                        value: "secret-sess".into(),
                    }],
                    program_status_observed_unix_ms: None,
                    last_input_unix_ms: None,
                    last_notification: None,
                    process: None,
                },
            )]),
        },
    );

    let reg = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
    let (ext_server, ext_handle, _events) =
        ExtensionServer::new(&ext_dir, reg, Uuid::new_v4(), Uuid::new_v4()).unwrap();
    ext_handle.set_hub(hub_handle, actions);
    let (ext_stop_tx, ext_stop_rx) = async_channel::bounded(1);
    let (ext_ready_tx, ext_ready_rx) = async_channel::bounded(1);
    let ext_task = spawn(async move { ext_server.run(ext_stop_rx, Some(ext_ready_tx)).await });
    ext_ready_rx.recv().await.unwrap();

    let connect_and_register = |plugin_id: &'static str, perms: Vec<&'static str>| {
        let ext_dir = ext_dir.clone();
        async move {
            let stream = connect_extension(&ext_dir).await.unwrap();
            let (read, write) = stream.split();
            let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
                .await
                .unwrap();
            let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
                .await
                .unwrap();
            let greeting = hello(
                "hello".into(),
                Some(plugin_id.into()),
                vec![EXTENSION_HOST_CAPABILITY.into()],
            );
            writer.envelope(&greeting).await.unwrap();
            let reply = reader.next_envelope().await.unwrap().unwrap();
            let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();
            writer
                .envelope(&session.envelope(
                    Some("reg".into()),
                    Body::RegisterPlugin(RegisterPlugin {
                        plugin_id: plugin_id.into(),
                        plugin_version: "0.1.0".into(),
                        requested_permissions: perms.into_iter().map(str::to_owned).collect(),
                        auth_token: None,
                    }),
                ))
                .await
                .unwrap();
            let reg_reply = reader.next_envelope().await.unwrap().unwrap();
            assert!(matches!(reg_reply.body, Some(Body::PluginRegistered(_))));
            (session, writer, reader)
        }
    };

    // 1. Plugin without read.terminals is rejected.
    let (s_no, mut w_no, mut r_no) =
        connect_and_register("corvid.no-terms", vec!["read.hosts"]).await;
    w_no.envelope(&s_no.envelope(
        Some("list".into()),
        Body::ListHubTerminals(ListHubTerminals { host_id: None }),
    ))
    .await
    .unwrap();
    assert!(matches!(
        r_no.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Error(e)) if e.code == "PermissionDenied"
    ));

    // 2. Plugin with read.terminals ONLY sees program_resume but has user_vars redacted on both list & subscribe.
    let (s_ro, mut w_ro, mut r_ro) =
        connect_and_register("corvid.terms-only", vec!["read.terminals"]).await;
    w_ro.envelope(&s_ro.envelope(
        Some("list".into()),
        Body::ListHubTerminals(ListHubTerminals { host_id: None }),
    ))
    .await
    .unwrap();
    match r_ro.next_envelope().await.unwrap().unwrap().body {
        Some(Body::HubTerminalList(list)) => {
            assert_eq!(list.terminals.len(), 1);
            assert_eq!(
                list.terminals[0].program_resume.as_ref().unwrap().program,
                "claude"
            );
            assert!(list.terminals[0].user_vars.is_empty());
        }
        other => panic!("unexpected list reply: {other:?}"),
    }
    w_ro.envelope(&s_ro.envelope(
        Some("sub".into()),
        Body::SubscribeHubEvents(SubscribeHubEvents {
            topics: vec![HubTopic::Terminals as i32],
            replay_initial: true,
        }),
    ))
    .await
    .unwrap();
    match r_ro.next_envelope().await.unwrap().unwrap().body {
        Some(Body::HubEventBatch(batch)) => {
            assert_eq!(batch.events.len(), 1);
            match &batch.events[0].event {
                Some(corvid_protocol::wire::hub_event_item::Event::TerminalUpserted(t)) => {
                    assert!(t.user_vars.is_empty());
                }
                other => panic!("unexpected replay event: {other:?}"),
            }
        }
        other => panic!("unexpected subscribe reply: {other:?}"),
    }

    // 3. Plugin with read.terminals + read.user_vars sees user_vars intact.
    let (s_full, mut w_full, mut r_full) = connect_and_register(
        "corvid.terms-and-vars",
        vec!["read.terminals", "read.user_vars"],
    )
    .await;
    w_full
        .envelope(&s_full.envelope(
            Some("list".into()),
            Body::ListHubTerminals(ListHubTerminals { host_id: None }),
        ))
        .await
        .unwrap();
    match r_full.next_envelope().await.unwrap().unwrap().body {
        Some(Body::HubTerminalList(list)) => {
            assert_eq!(list.terminals.len(), 1);
            assert_eq!(list.terminals[0].user_vars.len(), 1);
            assert_eq!(list.terminals[0].user_vars[0].key, "corvid_session_id");
        }
        other => panic!("unexpected full list reply: {other:?}"),
    }

    drop((w_no, r_no, w_ro, r_ro, w_full, r_full));
    drop(ext_stop_tx);
    drop(hub_stop_tx);
    ext_task.await.unwrap().unwrap();
    hub_task.await.unwrap().unwrap();
}

#[compio::test]
async fn read_terminal_process_and_action_register_resume_enforce_permissions() {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use corvid_hub::{HostSnapshot, HubActionHandler, HubTerminalKey, HubTerminalRecord};
    use corvid_protocol::wire::{
        ClearPaneResume, ListHubTerminals, RegisterPaneResume, TerminalProcessInfo,
    };

    struct NoopActions;
    impl HubActionHandler for NoopActions {
        fn focus_terminal(
            &self,
            _target: corvid_hub::HubTerminalTarget,
        ) -> std::result::Result<(), (String, String)> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct ResumeMediator {
        registered: Mutex<Vec<RegisterPaneResume>>,
        cleared: Mutex<Vec<ClearPaneResume>>,
    }

    impl ExtensionHostMediator for ResumeMediator {
        fn register_pane_resume(
            &self,
            _caller_plugin_id: &str,
            req: RegisterPaneResume,
        ) -> Result<(), ProtocolFault> {
            self.registered.lock().unwrap().push(req);
            Ok(())
        }

        fn clear_pane_resume(
            &self,
            _caller_plugin_id: &str,
            req: ClearPaneResume,
        ) -> Result<(), ProtocolFault> {
            self.cleared.lock().unwrap().push(req);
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
    let hub_dir = dir.path().join("hub");
    let plugins_dir = dir.path().join("plugins");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::create_dir_all(&hub_dir).unwrap();
    std::fs::create_dir_all(&plugins_dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&ext_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&hub_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    for (id, perms) in [
        ("corvid.no-proc", r#"["read.terminals"]"#),
        (
            "corvid.with-proc",
            r#"["read.terminals", "read.terminal_process", "action.register_resume"]"#,
        ),
    ] {
        let pdir = plugins_dir.join(id);
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(
            pdir.join("plugin.json"),
            format!(
                r#"{{
                    "schema_version": 1,
                    "id": "{id}",
                    "name": "{id}",
                    "version": "0.1.0",
                    "publisher": "corvid",
                    "kind": ["background-service"],
                    "min_corvid_version": "0.15.0",
                    "entrypoint": {{ "unix": "{id}" }},
                    "permissions": {perms}
                }}"#
            ),
        )
        .unwrap();
    }

    let actions = Arc::new(NoopActions);
    let (hub_server, hub_handle) =
        corvid_hub::HubServer::new(&hub_dir, Uuid::new_v4(), Uuid::new_v4(), actions.clone())
            .unwrap();
    let (hub_stop_tx, hub_stop_rx) = async_channel::bounded(1);
    let (hub_ready_tx, hub_ready_rx) = async_channel::bounded(1);
    let hub_task = spawn(async move { hub_server.run(hub_stop_rx, Some(hub_ready_tx)).await });
    hub_ready_rx.recv().await.unwrap();

    let host_id = Uuid::new_v4();
    let epoch = Uuid::new_v4();
    let pane_id = Uuid::new_v4();
    let key = HubTerminalKey {
        host_id,
        epoch,
        pane_id,
    };
    hub_handle.upsert_host_snapshot(
        host_id,
        "local".into(),
        HostSnapshot {
            epoch,
            sequence: 1,
            terminals: BTreeMap::from([(
                key,
                HubTerminalRecord {
                    key,
                    terminal_id: Some(Uuid::new_v4()),
                    workspace_id: Uuid::new_v4(),
                    tab_id: Uuid::new_v4(),
                    workspace_label: None,
                    pane_title: None,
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
                        pid: 9876,
                        executable: "claude".into(),
                        argv: vec!["claude".into()],
                        cwd: Some("/work".into()),
                    }),
                },
            )]),
        },
    );

    let reg = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
    let mediator = Arc::new(ResumeMediator::default());
    let (ext_server, ext_handle, _events) =
        ExtensionServer::new(&ext_dir, reg, Uuid::new_v4(), Uuid::new_v4()).unwrap();
    ext_handle.set_hub(hub_handle, actions);
    ext_handle.set_mediator(Arc::clone(&mediator) as _);
    let (ext_stop_tx, ext_stop_rx) = async_channel::bounded(1);
    let (ext_ready_tx, ext_ready_rx) = async_channel::bounded(1);
    let ext_task = spawn(async move { ext_server.run(ext_stop_rx, Some(ext_ready_tx)).await });
    ext_ready_rx.recv().await.unwrap();

    let connect = |plugin_id: &'static str, perms: Vec<&'static str>| {
        let ext_dir = ext_dir.clone();
        async move {
            let stream = connect_extension(&ext_dir).await.unwrap();
            let (read, write) = stream.split();
            let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
                .await
                .unwrap();
            let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
                .await
                .unwrap();
            let greeting = hello(
                "hello".into(),
                Some(plugin_id.into()),
                vec![EXTENSION_HOST_CAPABILITY.into()],
            );
            writer.envelope(&greeting).await.unwrap();
            let reply = reader.next_envelope().await.unwrap().unwrap();
            let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();
            writer
                .envelope(&session.envelope(
                    Some("reg".into()),
                    Body::RegisterPlugin(RegisterPlugin {
                        plugin_id: plugin_id.into(),
                        plugin_version: "0.1.0".into(),
                        requested_permissions: perms.into_iter().map(str::to_owned).collect(),
                        auth_token: None,
                    }),
                ))
                .await
                .unwrap();
            let reg_reply = reader.next_envelope().await.unwrap().unwrap();
            assert!(matches!(reg_reply.body, Some(Body::PluginRegistered(_))));
            (session, writer, reader)
        }
    };

    // 1. Without read.terminal_process, process is stripped and RegisterPaneResume is denied.
    let (s_no, mut w_no, mut r_no) = connect("corvid.no-proc", vec!["read.terminals"]).await;
    w_no.envelope(&s_no.envelope(
        Some("list".into()),
        Body::ListHubTerminals(ListHubTerminals { host_id: None }),
    ))
    .await
    .unwrap();
    match r_no.next_envelope().await.unwrap().unwrap().body {
        Some(Body::HubTerminalList(list)) => {
            assert_eq!(list.terminals.len(), 1);
            assert!(list.terminals[0].process.is_none());
        }
        other => panic!("unexpected list reply: {other:?}"),
    }
    w_no.envelope(&s_no.envelope(
        Some("reg-resume".into()),
        Body::RegisterPaneResume(RegisterPaneResume {
            plugin_id: "corvid.no-proc".into(),
            host_id: Some(host_id.to_string()),
            epoch: epoch.to_string(),
            pane_id: pane_id.to_string(),
            argv: vec!["claude".into()],
            cwd: None,
            cwd_required: false,
            owner_pid: None,
        }),
    ))
    .await
    .unwrap();
    match r_no.next_envelope().await.unwrap().unwrap().body {
        Some(Body::Error(err)) => assert_eq!(err.code, "PermissionDenied"),
        other => panic!("expected PermissionDenied, got {other:?}"),
    }

    // 2. With read.terminal_process + action.register_resume, both succeed.
    let (s_ok, mut w_ok, mut r_ok) = connect(
        "corvid.with-proc",
        vec![
            "read.terminals",
            "read.terminal_process",
            "action.register_resume",
        ],
    )
    .await;
    w_ok.envelope(&s_ok.envelope(
        Some("list".into()),
        Body::ListHubTerminals(ListHubTerminals { host_id: None }),
    ))
    .await
    .unwrap();
    match r_ok.next_envelope().await.unwrap().unwrap().body {
        Some(Body::HubTerminalList(list)) => {
            assert_eq!(list.terminals.len(), 1);
            assert_eq!(
                list.terminals[0].process.as_ref().map(|p| p.pid),
                Some(9876)
            );
        }
        other => panic!("unexpected list reply: {other:?}"),
    }
    w_ok.envelope(&s_ok.envelope(
        Some("reg-resume".into()),
        Body::RegisterPaneResume(RegisterPaneResume {
            plugin_id: "corvid.with-proc".into(),
            host_id: Some(host_id.to_string()),
            epoch: epoch.to_string(),
            pane_id: pane_id.to_string(),
            argv: vec!["claude".into(), "--resume".into(), "ses_1".into()],
            cwd: Some("/work".into()),
            cwd_required: true,
            owner_pid: Some(9876),
        }),
    ))
    .await
    .unwrap();
    assert!(matches!(
        r_ok.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Pong(_))
    ));
    assert_eq!(mediator.registered.lock().unwrap().len(), 1);

    w_ok.envelope(&s_ok.envelope(
        Some("clr-resume".into()),
        Body::ClearPaneResume(ClearPaneResume {
            plugin_id: "corvid.with-proc".into(),
            host_id: Some(host_id.to_string()),
            epoch: epoch.to_string(),
            pane_id: pane_id.to_string(),
        }),
    ))
    .await
    .unwrap();
    assert!(matches!(
        r_ok.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Pong(_))
    ));
    assert_eq!(mediator.cleared.lock().unwrap().len(), 1);

    drop((w_no, r_no, w_ok, r_ok));
    drop(ext_stop_tx);
    drop(hub_stop_tx);
    ext_task.await.unwrap().unwrap();
    hub_task.await.unwrap().unwrap();
}

#[compio::test]
async fn plugin_notifications_enforce_permissions_validation_and_rate_limits() {
    use corvid_protocol::wire::{
        DismissPluginNotification, FocusDesktopTarget, SendPluginNotification,
    };

    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("runtime");
    let plugins_dir = dir.path().join("plugins");
    std::fs::create_dir_all(&plugins_dir).unwrap();

    let p_no = plugins_dir.join("community.no-notify");
    std::fs::create_dir_all(&p_no).unwrap();
    std::fs::write(
        p_no.join("plugin.json"),
        r#"{
            "schema_version": 1,
            "id": "community.no-notify",
            "name": "NoNotify",
            "version": "0.1.0",
            "publisher": "community",
            "trust": "user",
            "kind": ["background-service"],
            "scope": ["local"],
            "min_corvid_version": "0.14.0",
            "entrypoint": { "unix": "no-notify" },
            "permissions": ["read.hosts"]
        }"#,
    )
    .unwrap();

    let p_notify = plugins_dir.join("community.notifier");
    std::fs::create_dir_all(&p_notify).unwrap();
    std::fs::write(
        p_notify.join("plugin.json"),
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
            "permissions": ["ui.notifications"]
        }"#,
    )
    .unwrap();

    let p_focus = plugins_dir.join("community.focus-notifier");
    std::fs::create_dir_all(&p_focus).unwrap();
    std::fs::write(
        p_focus.join("plugin.json"),
        r#"{
            "schema_version": 1,
            "id": "community.focus-notifier",
            "name": "FocusNotifier",
            "version": "0.1.0",
            "publisher": "community",
            "trust": "user",
            "kind": ["background-service"],
            "scope": ["local"],
            "min_corvid_version": "0.14.0",
            "entrypoint": { "unix": "focus-notifier" },
            "permissions": ["ui.notifications", "action.focus"]
        }"#,
    )
    .unwrap();

    let registry = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
    let host_id = Uuid::new_v4();
    let epoch = Uuid::new_v4();
    let (server, _handle, events) =
        ExtensionServer::new(&runtime, registry, host_id, epoch).unwrap();
    let (stop_tx, stop_rx) = async_channel::bounded(1);
    let (ready_tx, ready_rx) = async_channel::bounded(1);
    let task = spawn(server.run(stop_rx, Some(ready_tx)));
    ready_rx.recv().await.unwrap();

    let register = |plugin_id: String, perms: Vec<String>| {
        let runtime = runtime.clone();
        async move {
            let stream = connect_extension(&runtime).await.unwrap();
            let (read, write) = stream.split();
            let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
                .await
                .unwrap();
            let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
                .await
                .unwrap();
            let greeting = hello(
                format!("hello-{plugin_id}"),
                Some(plugin_id.clone()),
                vec![
                    EXTENSION_HOST_CAPABILITY.into(),
                    DESKTOP_FOCUS_TARGET_CAPABILITY.into(),
                ],
            );
            writer.envelope(&greeting).await.unwrap();
            let reply = reader.next_envelope().await.unwrap().unwrap();
            let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();
            writer
                .envelope(&session.envelope(
                    Some("reg".into()),
                    Body::RegisterPlugin(RegisterPlugin {
                        plugin_id,
                        plugin_version: "0.1.0".into(),
                        requested_permissions: perms,
                        auth_token: None,
                    }),
                ))
                .await
                .unwrap();
            let _ = reader.next_envelope().await.unwrap().unwrap();
            (session, reader, writer)
        }
    };

    // 1. Missing ui.notifications -> PermissionDenied.
    let (s_no, mut r_no, mut w_no) =
        register("community.no-notify".into(), vec!["read.hosts".into()]).await;
    let _ = events.recv().await.unwrap();
    w_no.envelope(&s_no.envelope(
        Some("n1".into()),
        Body::SendPluginNotification(SendPluginNotification {
            plugin_id: "community.no-notify".into(),
            notification_id: None,
            title: "Hello".into(),
            body: "World".into(),
            sound: false,
            focus_target: None,
            action_id: None,
        }),
    ))
    .await
    .unwrap();
    assert!(matches!(
        r_no.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Error(e)) if e.code == "PermissionDenied"
    ));

    // 2. ui.notifications without action.focus rejects focus_target, conflicting action, and enforces rate limit.
    let (s_n, mut r_n, mut w_n) =
        register("community.notifier".into(), vec!["ui.notifications".into()]).await;
    let _ = events.recv().await.unwrap();
    w_n.envelope(&s_n.envelope(
        Some("n-focus-denied".into()),
        Body::SendPluginNotification(SendPluginNotification {
            plugin_id: "community.notifier".into(),
            notification_id: Some("id-1".into()),
            title: "Build".into(),
            body: "Done".into(),
            sound: false,
            focus_target: Some(FocusDesktopTarget {
                host_id: host_id.to_string(),
                remote_epoch: epoch.to_string(),
                terminal_id: Some(Uuid::new_v4().to_string()),
                pane_id: None,
            }),
            action_id: None,
        }),
    ))
    .await
    .unwrap();
    assert!(matches!(
        r_n.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Error(e)) if e.code == "PermissionDenied"
    ));

    // Both focus_target and action_id -> InvalidArgument.
    w_n.envelope(&s_n.envelope(
        Some("n-conflict".into()),
        Body::SendPluginNotification(SendPluginNotification {
            plugin_id: "community.notifier".into(),
            notification_id: Some("id-1".into()),
            title: "Build".into(),
            body: "Done".into(),
            sound: false,
            focus_target: Some(FocusDesktopTarget {
                host_id: host_id.to_string(),
                remote_epoch: epoch.to_string(),
                terminal_id: Some(Uuid::new_v4().to_string()),
                pane_id: None,
            }),
            action_id: Some("open".into()),
        }),
    ))
    .await
    .unwrap();
    assert!(matches!(
        r_n.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Error(e)) if e.code == "InvalidArgument"
    ));

    // Send 10 notifications (succeed), then 11th -> RateLimited.
    for i in 0..10 {
        w_n.envelope(&s_n.envelope(
            Some(format!("ok-{i}")),
            Body::SendPluginNotification(SendPluginNotification {
                plugin_id: "community.notifier".into(),
                notification_id: Some(format!("id-{i}")),
                title: "Build".into(),
                body: format!("Job {i}"),
                sound: false,
                focus_target: None,
                action_id: Some("open".into()),
            }),
        ))
        .await
        .unwrap();
        assert!(matches!(
            r_n.next_envelope().await.unwrap().unwrap().body,
            Some(Body::Pong(_))
        ));
        assert!(matches!(
            events.recv().await.unwrap(),
            ExtensionHostEvent::NotificationRequested(req)
                if req.plugin_id == "community.notifier"
                    && req.notification_id.as_deref() == Some(format!("id-{i}").as_str())
                    && req.action_id.as_deref() == Some("open")
        ));
    }
    w_n.envelope(&s_n.envelope(
        Some("rate-limit".into()),
        Body::SendPluginNotification(SendPluginNotification {
            plugin_id: "community.notifier".into(),
            notification_id: None,
            title: "Too fast".into(),
            body: "Rate limited".into(),
            sound: false,
            focus_target: None,
            action_id: None,
        }),
    ))
    .await
    .unwrap();
    assert!(matches!(
        r_n.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Error(e)) if e.code == "RateLimited"
    ));

    // Dismiss emits NotificationDismissRequested.
    w_n.envelope(&s_n.envelope(
        Some("dismiss-ok".into()),
        Body::DismissPluginNotification(DismissPluginNotification {
            plugin_id: "community.notifier".into(),
            notification_id: "id-0".into(),
        }),
    ))
    .await
    .unwrap();
    assert!(matches!(
        r_n.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Pong(_))
    ));
    assert!(matches!(
        events.recv().await.unwrap(),
        ExtensionHostEvent::NotificationDismissRequested(req)
            if req.plugin_id == "community.notifier" && req.notification_id == "id-0"
    ));

    // 3. Plugin with both ui.notifications and action.focus can attach FocusDesktopTarget.
    let (s_f, mut r_f, mut w_f) = register(
        "community.focus-notifier".into(),
        vec!["ui.notifications".into(), "action.focus".into()],
    )
    .await;
    let _ = events.recv().await.unwrap();
    let term_id = Uuid::new_v4();
    w_f.envelope(&s_f.envelope(
        Some("n-focus-ok".into()),
        Body::SendPluginNotification(SendPluginNotification {
            plugin_id: "community.focus-notifier".into(),
            notification_id: None,
            title: "Ready".into(),
            body: "Click to jump".into(),
            sound: true,
            focus_target: Some(FocusDesktopTarget {
                host_id: host_id.to_string(),
                remote_epoch: epoch.to_string(),
                terminal_id: Some(term_id.to_string()),
                pane_id: None,
            }),
            action_id: None,
        }),
    ))
    .await
    .unwrap();
    assert!(matches!(
        r_f.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Pong(_))
    ));
    assert!(matches!(
        events.recv().await.unwrap(),
        ExtensionHostEvent::NotificationRequested(req)
            if req.plugin_id == "community.focus-notifier"
                && req.sound
                && req.focus_target.as_ref().and_then(|f| f.terminal_id) == Some(term_id)
    ));

    drop((w_no, r_no, w_n, r_n, w_f, r_f));
    drop(stop_tx);
    task.await.unwrap().unwrap();
}

#[compio::test]
async fn rebinds_extension_server_immediately_after_stop_in_same_process() {
    let dir = tempfile::tempdir().unwrap();
    let plugin_dir = dir.path().join("plugins").join("agent-deck");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(plugin_dir.join("plugin.json"), sample_agent_deck_json()).unwrap();

    let runtime = dir.path().join("ext-run");
    let registry =
        ExtensionRegistry::from_discovered(discover_in_dirs(&[dir.path().join("plugins")], &[]));

    let (stop1_tx, stop1_rx) = async_channel::bounded(1);
    let (ready1_tx, ready1_rx) = async_channel::bounded(1);
    let rt1 = runtime.clone();
    let reg1 = registry.clone();
    let worker1 = std::thread::spawn(move || {
        let (server, _handle, _events) =
            ExtensionServer::new(&rt1, reg1, Uuid::new_v4(), Uuid::new_v4()).unwrap();
        compio::runtime::Runtime::new()
            .unwrap()
            .block_on(server.run(stop1_rx, Some(ready1_tx)))
            .unwrap();
    });
    ready1_rx.recv().await.unwrap();
    drop(stop1_tx);
    worker1.join().unwrap();

    let (stop2_tx, stop2_rx) = async_channel::bounded(1);
    let (ready2_tx, ready2_rx) = async_channel::bounded(1);
    let rt2 = runtime.clone();
    let worker2 = std::thread::spawn(move || {
        let (server, _handle, _events) =
            ExtensionServer::new(&rt2, registry, Uuid::new_v4(), Uuid::new_v4()).unwrap();
        compio::runtime::Runtime::new()
            .unwrap()
            .block_on(server.run(stop2_rx, Some(ready2_tx)))
            .unwrap();
    });
    ready2_rx.recv().await.unwrap();

    let stream = connect_extension(&runtime).await.unwrap();
    let (read, write) = stream.split();
    let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
        .await
        .unwrap();
    let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
        .await
        .unwrap();
    let greeting = hello(
        "rebind-hello".into(),
        Some("corvid.agent-deck".into()),
        vec![EXTENSION_HOST_CAPABILITY.into()],
    );
    writer.envelope(&greeting).await.unwrap();
    let reply = reader.next_envelope().await.unwrap().unwrap();
    check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();

    drop((reader, writer));
    drop(stop2_tx);
    worker2.join().unwrap();
}

#[compio::test]
async fn stops_extension_server_cleanly_with_connected_plugin() {
    let dir = tempfile::tempdir().unwrap();
    let plugin_dir = dir.path().join("plugins").join("agent-deck");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    std::fs::write(plugin_dir.join("plugin.json"), sample_agent_deck_json()).unwrap();

    let runtime = dir.path().join("ext-run");
    let registry =
        ExtensionRegistry::from_discovered(discover_in_dirs(&[dir.path().join("plugins")], &[]));

    let (stop_tx, stop_rx) = async_channel::bounded(1);
    let (ready_tx, ready_rx) = async_channel::bounded(1);
    let (done_tx, done_rx) = async_channel::bounded(1);
    let rt = runtime.clone();
    let worker = std::thread::spawn(move || {
        let (server, _handle, _events) =
            ExtensionServer::new(&rt, registry, Uuid::new_v4(), Uuid::new_v4()).unwrap();
        let res = compio::runtime::Runtime::new()
            .unwrap()
            .block_on(server.run(stop_rx, Some(ready_tx)));
        let _ = done_tx.try_send(res);
    });
    ready_rx.recv().await.unwrap();

    let stream = connect_extension(&runtime).await.unwrap();
    let (read, write) = stream.split();
    let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
        .await
        .unwrap();
    let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
        .await
        .unwrap();
    let greeting = hello(
        "active-hello".into(),
        Some("corvid.agent-deck".into()),
        vec![EXTENSION_HOST_CAPABILITY.into()],
    );
    writer.envelope(&greeting).await.unwrap();
    let reply = reader.next_envelope().await.unwrap().unwrap();
    let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();
    writer
        .envelope(&session.envelope(
            Some("reg".into()),
            Body::RegisterPlugin(RegisterPlugin {
                plugin_id: "corvid.agent-deck".into(),
                plugin_version: "0.20.0".into(),
                requested_permissions: vec!["ui.commands".into()],
                auth_token: None,
            }),
        ))
        .await
        .unwrap();
    let reg_reply = reader.next_envelope().await.unwrap().unwrap();
    assert!(matches!(reg_reply.body, Some(Body::PluginRegistered(_))));

    drop(stop_tx);
    let result = compio::time::timeout(std::time::Duration::from_secs(1), done_rx.recv())
        .await
        .expect("Extension server should exit promptly despite connected plugin")
        .unwrap();
    result.unwrap();
    worker.join().unwrap();
}

#[compio::test]
async fn grant_scope_enforces_host_and_workspace_limits_and_retires_on_change() {
    use std::collections::BTreeMap;

    use corvid_hub::{HostSnapshot, HubTerminalKey, HubTerminalRecord};
    use corvid_protocol::wire::{
        CallService, HubFocusTerminal, HubTopic, LaunchPluginPane, ListHubHosts, ListHubTerminals,
        PluginLaunchTarget as WireLaunchTarget, RequestSessionRestore, SubscribeHubEvents,
    };

    #[derive(Default)]
    struct NoopActions;
    impl corvid_hub::HubActionHandler for NoopActions {
        fn focus_terminal(
            &self,
            _target: corvid_hub::HubTerminalTarget,
        ) -> std::result::Result<(), (String, String)> {
            Ok(())
        }
    }

    struct ScopedMediator {
        host_a: Uuid,
        host_b: Uuid,
        ws_a: Uuid,
        ws_b: Uuid,
    }
    impl ExtensionHostMediator for ScopedMediator {
        fn workspace_host(&self, workspace_id: &str) -> Option<Uuid> {
            match Uuid::parse_str(workspace_id).ok() {
                Some(id) if id == self.ws_a => Some(self.host_a),
                Some(id) if id == self.ws_b => Some(self.host_b),
                _ => None,
            }
        }

        fn call_remote_service(
            &self,
            _caller_plugin_id: &str,
            host_id: Uuid,
            service_id: &str,
            method: &str,
            _payload_json: Vec<u8>,
        ) -> std::result::Result<ServiceResponse, ProtocolFault> {
            Ok(ServiceResponse {
                call_id: "remote-1".into(),
                ok: true,
                payload_json: format!("{host_id}:{service_id}:{method}").into_bytes(),
                error_code: None,
                error_message: None,
            })
        }

        fn workspace_read_file(
            &self,
            req: WorkspaceReadFileRequest,
        ) -> std::result::Result<WorkspaceReadFileResponse, ProtocolFault> {
            Ok(WorkspaceReadFileResponse {
                content: req.workspace_id.into_bytes(),
                truncated: false,
                total_bytes: 36,
                is_binary: false,
            })
        }

        fn workspace_list_dir(
            &self,
            _req: WorkspaceListDirRequest,
        ) -> std::result::Result<WorkspaceListDirResponse, ProtocolFault> {
            Ok(WorkspaceListDirResponse {
                entries: Vec::new(),
                truncated: false,
            })
        }

        fn workspace_git_query(
            &self,
            _req: WorkspaceGitQueryRequest,
        ) -> std::result::Result<WorkspaceGitQueryResponse, ProtocolFault> {
            Ok(WorkspaceGitQueryResponse {
                stdout: b"ok".to_vec(),
                truncated: false,
                exit_code: 0,
            })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let hub_dir = dir.path().join("hub");
    let ext_dir = dir.path().join("ext");
    let plugins_dir = dir.path().join("plugins");
    let p_dir = plugins_dir.join("scoped");
    std::fs::create_dir_all(&p_dir).unwrap();
    std::fs::write(
        p_dir.join("plugin.json"),
        r#"{
            "schema_version": 1,
            "id": "community.scoped",
            "name": "Scoped Plugin",
            "version": "0.1.0",
            "publisher": "community",
            "trust": "user",
            "kind": ["background-service"],
            "min_corvid_version": "0.15.0",
            "entrypoint": { "unix": "scoped" },
            "requires": ["remote.helper.v1"],
            "permissions": [
                "read.hosts",
                "read.terminals",
                "action.focus",
                "action.launch_pane",
                "action.restore_session",
                "read.workspace_files",
                "service.consume"
            ]
        }"#,
    )
    .unwrap();

    let host_a = Uuid::new_v4();
    let host_b = Uuid::new_v4();
    let local_host = Uuid::new_v4();
    let ws_a = Uuid::new_v4();
    let ws_b = Uuid::new_v4();

    let actions = Arc::new(NoopActions);
    let (hub_server, hub_handle) =
        corvid_hub::HubServer::new(&hub_dir, local_host, Uuid::new_v4(), actions.clone()).unwrap();
    let (hub_stop_tx, hub_stop_rx) = async_channel::bounded(1);
    let (hub_ready_tx, hub_ready_rx) = async_channel::bounded(1);
    let hub_task = spawn(async move { hub_server.run(hub_stop_rx, Some(hub_ready_tx)).await });
    hub_ready_rx.recv().await.unwrap();

    let epoch_a = Uuid::new_v4();
    let epoch_b = Uuid::new_v4();
    let term_a = Uuid::new_v4();
    let term_b = Uuid::new_v4();
    let make_snapshot = |host: Uuid, epoch: Uuid, term: Uuid| {
        let term_key = HubTerminalKey {
            host_id: host,
            epoch,
            pane_id: Uuid::new_v4(),
        };
        HostSnapshot {
            epoch,
            sequence: 1,
            terminals: BTreeMap::from([(
                term_key,
                HubTerminalRecord {
                    key: term_key,
                    workspace_id: Uuid::new_v4(),
                    tab_id: Uuid::new_v4(),
                    terminal_id: Some(term),
                    workspace_label: None,
                    pane_title: None,
                    is_live: true,
                    program_status: None,
                    program_resume: None,
                    reported_directory: None,
                    execution_context: None,
                    user_vars: Vec::new(),
                    program_status_observed_unix_ms: None,
                    last_input_unix_ms: None,
                    last_notification: None,
                    process: None,
                },
            )]),
        }
    };
    hub_handle.upsert_host_snapshot(
        host_a,
        "alpha".into(),
        make_snapshot(host_a, epoch_a, term_a),
    );
    hub_handle.upsert_host_snapshot(
        host_b,
        "beta".into(),
        make_snapshot(host_b, epoch_b, term_b),
    );

    let mut reg = ExtensionRegistry::from_discovered(discover_in_dirs(
        &[],
        std::slice::from_ref(&plugins_dir),
    ));
    let mut scope = corvid_extension_host::PluginGrantScope::default();
    scope.allowed_hosts.insert(host_a.to_string());
    scope.allowed_workspaces.insert(ws_a.to_string());
    reg.set_grant_scope("community.scoped", scope);

    let (ext_server, ext_handle, ext_events) =
        ExtensionServer::new(&ext_dir, reg.clone(), local_host, Uuid::new_v4()).unwrap();
    ext_handle.set_hub(hub_handle.clone(), actions);
    ext_handle.set_mediator(Arc::new(ScopedMediator {
        host_a,
        host_b,
        ws_a,
        ws_b,
    }));
    let (ext_stop_tx, ext_stop_rx) = async_channel::bounded(1);
    let (ext_ready_tx, ext_ready_rx) = async_channel::bounded(1);
    let ext_task = spawn(async move { ext_server.run(ext_stop_rx, Some(ext_ready_tx)).await });
    ext_ready_rx.recv().await.unwrap();

    let stream = connect_extension(&ext_dir).await.unwrap();
    let (read, write) = stream.split();
    let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
        .await
        .unwrap();
    let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
        .await
        .unwrap();
    let greeting = hello(
        "hello-scoped".into(),
        Some("community.scoped".into()),
        vec![
            EXTENSION_HOST_CAPABILITY.into(),
            EXTENSION_SERVICE_BUS_CAPABILITY.into(),
        ],
    );
    writer.envelope(&greeting).await.unwrap();
    let reply = reader.next_envelope().await.unwrap().unwrap();
    let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();
    writer
        .envelope(&session.envelope(
            Some("reg".into()),
            Body::RegisterPlugin(RegisterPlugin {
                plugin_id: "community.scoped".into(),
                plugin_version: "0.1.0".into(),
                requested_permissions: vec![
                    "read.hosts".into(),
                    "read.terminals".into(),
                    "action.focus".into(),
                    "action.launch_pane".into(),
                    "action.restore_session".into(),
                    "read.workspace_files".into(),
                    "service.consume".into(),
                ],
                auth_token: None,
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        reader.next_envelope().await.unwrap().unwrap().body,
        Some(Body::PluginRegistered(_))
    ));
    let _ = ext_events.recv().await.unwrap();

    // Hub queries filter to host_a and reject explicit host_b queries.
    writer
        .envelope(&session.envelope(Some("hosts".into()), Body::ListHubHosts(ListHubHosts {})))
        .await
        .unwrap();
    match reader.next_envelope().await.unwrap().unwrap().body {
        Some(Body::HubHostList(list)) => {
            assert_eq!(list.hosts.len(), 1);
            assert_eq!(list.hosts[0].host_id, host_a.to_string());
        }
        other => panic!("expected HubHostList, got {other:?}"),
    }

    writer
        .envelope(&session.envelope(
            Some("terms-all".into()),
            Body::ListHubTerminals(ListHubTerminals { host_id: None }),
        ))
        .await
        .unwrap();
    match reader.next_envelope().await.unwrap().unwrap().body {
        Some(Body::HubTerminalList(list)) => {
            assert_eq!(list.terminals.len(), 1);
            assert_eq!(
                list.terminals[0].key.as_ref().unwrap().host_id,
                host_a.to_string()
            );
        }
        other => panic!("expected HubTerminalList, got {other:?}"),
    }

    writer
        .envelope(&session.envelope(
            Some("terms-denied".into()),
            Body::ListHubTerminals(ListHubTerminals {
                host_id: Some(host_b.to_string()),
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        reader.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Error(e)) if e.code == "PermissionDenied"
    ));

    // Hub actions & FocusDesktopTarget reject host_b and allow host_a.
    writer
        .envelope(&session.envelope(
            Some("hub-focus-denied".into()),
            Body::HubFocusTerminal(HubFocusTerminal {
                host_id: host_b.to_string(),
                epoch: epoch_b.to_string(),
                terminal_id: term_b.to_string(),
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        reader.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Error(e)) if e.code == "PermissionDenied"
    ));

    writer
        .envelope(&session.envelope(
            Some("focus-b".into()),
            Body::FocusDesktopTarget(FocusDesktopTarget {
                host_id: host_b.to_string(),
                remote_epoch: epoch_b.to_string(),
                terminal_id: Some(term_b.to_string()),
                pane_id: None,
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        reader.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Error(e)) if e.code == "PermissionDenied"
    ));

    writer
        .envelope(&session.envelope(
            Some("focus-a".into()),
            Body::FocusDesktopTarget(FocusDesktopTarget {
                host_id: host_a.to_string(),
                remote_epoch: epoch_a.to_string(),
                terminal_id: Some(term_a.to_string()),
                pane_id: None,
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        reader.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Pong(_))
    ));
    assert!(matches!(
        ext_events.recv().await.unwrap(),
        ExtensionHostEvent::FocusRequested { host_id, .. } if host_id == host_a
    ));

    // SubscribeHubEvents redacts host_b from initial replay.
    writer
        .envelope(&session.envelope(
            Some("sub-hub".into()),
            Body::SubscribeHubEvents(SubscribeHubEvents {
                topics: vec![HubTopic::Hosts as i32],
                replay_initial: true,
            }),
        ))
        .await
        .unwrap();
    match reader.next_envelope().await.unwrap().unwrap().body {
        Some(Body::HubEventBatch(batch)) => {
            assert_eq!(batch.events.len(), 1);
        }
        other => panic!("expected HubEventBatch, got {other:?}"),
    }

    // LaunchPluginPane enforces workspace_id, grant, and host consistency.
    writer
        .envelope(&session.envelope(
            Some("launch-no-ws".into()),
            Body::LaunchPluginPane(LaunchPluginPane {
                plugin_id: "community.scoped".into(),
                label: "Claude".into(),
                argv: vec!["claude".into()],
                target: WireLaunchTarget::NewTab as i32,
                host_id: Some(host_a.to_string()),
                workspace_id: None,
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        reader.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Error(e)) if e.code == "PermissionDenied"
    ));

    writer
        .envelope(&session.envelope(
            Some("launch-mismatch".into()),
            Body::LaunchPluginPane(LaunchPluginPane {
                plugin_id: "community.scoped".into(),
                label: "Claude".into(),
                argv: vec!["claude".into()],
                target: WireLaunchTarget::NewTab as i32,
                host_id: Some(host_b.to_string()),
                workspace_id: Some(ws_a.to_string()),
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        reader.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Error(e)) if e.code == "HostMismatch"
    ));

    writer
        .envelope(&session.envelope(
            Some("launch-ok".into()),
            Body::LaunchPluginPane(LaunchPluginPane {
                plugin_id: "community.scoped".into(),
                label: "Claude".into(),
                argv: vec!["claude".into()],
                target: WireLaunchTarget::NewTab as i32,
                host_id: None,
                workspace_id: Some(ws_a.to_string()),
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        reader.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Pong(_))
    ));
    assert!(matches!(
        ext_events.recv().await.unwrap(),
        ExtensionHostEvent::PaneLaunchRequested(state)
            if state.host_id.as_deref() == Some(&host_a.to_string())
                && state.workspace_id.as_deref() == Some(&ws_a.to_string())
    ));

    // RequestSessionRestore & WorkspaceReadFile enforce workspace/host grants and mismatch.
    writer
        .envelope(&session.envelope(
            Some("restore-denied".into()),
            Body::RequestSessionRestore(RequestSessionRestore {
                plugin_id: "community.scoped".into(),
                workspace_id: ws_b.to_string(),
                pane_id: None,
                mode: SessionRestoreMode::Resume as i32,
                host_id: None,
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        reader.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Error(e)) if e.code == "PermissionDenied"
    ));

    writer
        .envelope(&session.envelope(
            Some("ws-mismatch".into()),
            Body::WorkspaceReadFileRequest(WorkspaceReadFileRequest {
                workspace_id: ws_a.to_string(),
                relative_path: "README.md".into(),
                max_bytes: None,
                offset: None,
                host_id: Some(host_b.to_string()),
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        reader.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Error(e)) if e.code == "HostMismatch"
    ));

    writer
        .envelope(&session.envelope(
            Some("ws-ok".into()),
            Body::WorkspaceReadFileRequest(WorkspaceReadFileRequest {
                workspace_id: ws_a.to_string(),
                relative_path: "README.md".into(),
                max_bytes: None,
                offset: None,
                host_id: Some(host_a.to_string()),
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        reader.next_envelope().await.unwrap().unwrap().body,
        Some(Body::WorkspaceReadFileResponse(_))
    ));

    // Remote CallService rejects disallowed host_b and forwards allowed host_a.
    writer
        .envelope(&session.envelope(
            Some("svc-denied".into()),
            Body::CallService(CallService {
                service_id: "remote.helper.v1".into(),
                method: "ping".into(),
                payload_json: b"{}".to_vec(),
                host_id: Some(host_b.to_string()),
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        reader.next_envelope().await.unwrap().unwrap().body,
        Some(Body::Error(e)) if e.code == "PermissionDenied"
    ));

    writer
        .envelope(&session.envelope(
            Some("svc-ok".into()),
            Body::CallService(CallService {
                service_id: "remote.helper.v1".into(),
                method: "ping".into(),
                payload_json: b"{}".to_vec(),
                host_id: Some(host_a.to_string()),
            }),
        ))
        .await
        .unwrap();
    match reader.next_envelope().await.unwrap().unwrap().body {
        Some(Body::ServiceResponse(resp)) => {
            assert!(resp.ok);
            assert_eq!(
                String::from_utf8_lossy(&resp.payload_json),
                format!("{host_a}:remote.helper.v1:ping")
            );
        }
        other => panic!("expected ServiceResponse, got {other:?}"),
    }

    // Changing PluginGrantScope in replace_registry retires the connected peer.
    let mut updated_reg = reg;
    updated_reg.set_grant_scope(
        "community.scoped",
        corvid_extension_host::PluginGrantScope::default(),
    );
    let retired = ext_handle.replace_registry(updated_reg);
    assert!(retired.contains("community.scoped"));

    drop((writer, reader));
    drop(ext_stop_tx);
    drop(hub_stop_tx);
    ext_task.await.unwrap().unwrap();
    hub_task.await.unwrap().unwrap();
}

#[compio::test]
async fn host_service_call_and_remote_forwarding_roundtrip() {
    use corvid_protocol::wire::RegisterService;

    let dir = tempfile::tempdir().unwrap();
    let ext_dir = dir.path().join("ext");
    let plugins_dir = dir.path().join("plugins");
    let p_dir = plugins_dir.join("provider");
    std::fs::create_dir_all(&p_dir).unwrap();
    std::fs::write(
        p_dir.join("plugin.json"),
        r#"{
            "schema_version": 1,
            "id": "corvid.provider",
            "name": "Provider",
            "version": "0.1.0",
            "publisher": "corvid",
            "trust": "bundled",
            "kind": ["background-service"],
            "min_corvid_version": "0.15.0",
            "entrypoint": { "unix": "provider" },
            "provides": ["corvid.hostbus.v1"],
            "permissions": ["service.provide"]
        }"#,
    )
    .unwrap();

    let registry = ExtensionRegistry::from_discovered(discover_in_dirs(&[plugins_dir], &[]));
    let (ext_server, ext_handle, _events) =
        ExtensionServer::new(&ext_dir, registry, Uuid::new_v4(), Uuid::new_v4()).unwrap();
    let (stop_tx, stop_rx) = async_channel::bounded(1);
    let (ready_tx, ready_rx) = async_channel::bounded(1);
    let ext_task = spawn(async move { ext_server.run(stop_rx, Some(ready_tx)).await });
    ready_rx.recv().await.unwrap();

    let stream = connect_extension(&ext_dir).await.unwrap();
    let (read, write) = stream.split();
    let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
        .await
        .unwrap();
    let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
        .await
        .unwrap();
    let greeting = hello(
        "hello-prov".into(),
        Some("corvid.provider".into()),
        vec![
            EXTENSION_HOST_CAPABILITY.into(),
            EXTENSION_SERVICE_BUS_CAPABILITY.into(),
        ],
    );
    writer.envelope(&greeting).await.unwrap();
    let reply = reader.next_envelope().await.unwrap().unwrap();
    let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();
    writer
        .envelope(&session.envelope(
            Some("reg".into()),
            Body::RegisterPlugin(RegisterPlugin {
                plugin_id: "corvid.provider".into(),
                plugin_version: "0.1.0".into(),
                requested_permissions: vec!["service.provide".into()],
                auth_token: None,
            }),
        ))
        .await
        .unwrap();
    let _ = reader.next_envelope().await.unwrap().unwrap();

    writer
        .envelope(&session.envelope(
            Some("reg-svc".into()),
            Body::RegisterService(RegisterService {
                plugin_id: "corvid.provider".into(),
                service_ids: vec!["corvid.hostbus.v1".into()],
            }),
        ))
        .await
        .unwrap();
    assert!(matches!(
        reader.next_envelope().await.unwrap().unwrap().body,
        Some(Body::ServiceRegistered(_))
    ));

    let provider_task = spawn(async move {
        let env = reader.next_envelope().await.unwrap().unwrap();
        let req = match env.body {
            Some(Body::ServiceCallRequest(req)) => req,
            other => panic!("expected ServiceCallRequest, got {other:?}"),
        };
        assert_eq!(req.caller_plugin_id, "corvid.desktop");
        assert_eq!(req.service_id, "corvid.hostbus.v1");
        assert_eq!(req.method, "echo");
        writer
            .envelope(&session.envelope(
                None,
                Body::ServiceResponse(ServiceResponse {
                    call_id: req.call_id,
                    ok: true,
                    payload_json: b"\"pong\"".to_vec(),
                    error_code: None,
                    error_message: None,
                }),
            ))
            .await
            .unwrap();
    });

    let resp = ext_handle
        .call_service_from_host(
            "corvid.desktop",
            "corvid.hostbus.v1",
            "echo",
            b"{}".to_vec(),
        )
        .await
        .unwrap();
    assert!(resp.ok);
    assert_eq!(resp.payload_json, b"\"pong\"");

    provider_task.await.unwrap();
    drop(stop_tx);
    ext_task.await.unwrap().unwrap();
}
