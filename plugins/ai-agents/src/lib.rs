pub mod intelligence;
pub mod projection;
pub mod providers;
pub mod resume_tracker;
pub mod sessions;

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use corvid_plugin_sdk::{
    FocusTarget, HostClient, HostEvent, HostEventReceiver, HubTopic, PaneLaunchRequest,
    PaneLaunchTarget, PluginNotification, PluginNotificationAction, PluginPermission, ServiceCall,
};
use serde::{Deserialize, Serialize};

use crate::intelligence::{
    AcknowledgeAttentionRequest, AgentStateEngine, ClaimNotificationsRequest,
    ClaimNotificationsResponse, PendingNotification, PinAgentRequest, ResolveProviderRequest,
    ScoreRunsRequest, ScoreRunsResponse, TOPIC_AGENTS_UPDATED, now_unix_ms,
    resolve_provider_metadata, score_run_priority,
};
use crate::providers::ProviderCatalog;
pub use crate::providers::ProviderId;

#[derive(Deserialize)]
struct ResolveResumeSpecRequest {
    provider_id: String,
    session_id: String,
}

#[derive(Deserialize)]
struct ResolveGuidedLaunchSpecRequest {
    provider_id: String,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    mcp_config_path: Option<String>,
}

#[derive(Default, Deserialize)]
struct ListSavedSessionsRequest {
    #[serde(default)]
    host_id: Option<uuid::Uuid>,
}

#[derive(Deserialize)]
struct PaneTargetRequest {
    host_id: uuid::Uuid,
    pane_id: uuid::Uuid,
}

pub const AI_AGENTS_PLUGIN_ID: &str = "corvid.ai-agents";
pub const AI_AGENTS_SERVICE_ID: &str = "ai.agents.v1";
pub const AI_SESSIONS_SERVICE_ID: &str = "ai.sessions.v1";

pub const REQUIRED_PERMISSIONS: &[PluginPermission] = &[
    PluginPermission::ReadHosts,
    PluginPermission::ReadTerminals,
    PluginPermission::ReadUserVars,
    PluginPermission::ReadTerminalProcess,
    PluginPermission::StoragePrivate,
    PluginPermission::ServiceProvide,
    PluginPermission::ActionLaunchPane,
    PluginPermission::ActionRegisterResume,
    PluginPermission::UiCommands,
    PluginPermission::UiNotifications,
];

const NOTIFICATION_BURST_LIMIT: usize = 3;

pub fn run_with_client(
    client: HostClient,
    events: HostEventReceiver,
    providers_dir: Option<PathBuf>,
) -> Result<()> {
    let mut engine = AgentStateEngine::default();
    let mut resume_tracker = resume_tracker::PaneResumeTracker::default();
    let can_register_resume = client
        .granted_permissions()
        .contains(&PluginPermission::ActionRegisterResume);
    match client.storage_get(sessions::SAVED_SESSIONS_STORAGE_KEY) {
        Ok(Some(bytes)) => {
            engine.load_saved_sessions(&bytes);
        }
        Ok(None) => {}
        Err(err) => {
            eprintln!("corvid-ai-agents: failed to load persisted saved sessions: {err}");
        }
    }

    client.register_services(&[AI_AGENTS_SERVICE_ID, AI_SESSIONS_SERVICE_ID])?;
    let startup_catalog = load_catalog(providers_dir.as_deref());
    client.register_commands(&startup_catalog.launch_commands())?;
    let mut initial = None;
    for attempt in 0..3 {
        match client.subscribe_hub_events(&[HubTopic::Hosts, HubTopic::Terminals], true) {
            Ok(events) => {
                initial = Some(events);
                break;
            }
            Err(_) if attempt < 2 => {
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(_) => break,
        }
    }
    if let Some(initial) = initial {
        let catalog = load_catalog(providers_dir.as_deref());
        engine.apply_hub_events_with_catalog(&initial, &catalog, now_unix_ms());
        engine.clear_pending_notifications();
        let dirty = engine.take_saved_sessions_if_dirty();
        persist_saved_sessions_if_dirty(&client, dirty);
        if can_register_resume {
            sync_pane_resumes(&client, &mut resume_tracker, &initial, &engine, &catalog);
        }
    }

    while let Some(event) = events.next() {
        match event {
            HostEvent::ActionInvoked { action_id } => {
                if let Some(raw_id) = action_id.strip_prefix(providers::LAUNCH_COMMAND_PREFIX)
                    && let Some(provider_id) = ProviderId::parse(raw_id)
                {
                    let catalog = load_catalog(providers_dir.as_deref());
                    if let Some(spec) = catalog.resolve_launch_spec(&provider_id) {
                        client.launch_pane(PaneLaunchRequest {
                            label: spec.display_name,
                            argv: spec.argv,
                            target: PaneLaunchTarget::NewTab,
                            host_id: None,
                            workspace_id: None,
                        })?;
                    }
                }
            }
            HostEvent::ServiceCall(call) => {
                let catalog = load_catalog(providers_dir.as_deref());
                handle_service_call(&client, &mut engine, &catalog, &call)?;
            }
            HostEvent::HubEvents(batch) => {
                let catalog = load_catalog(providers_dir.as_deref());
                let now = now_unix_ms();
                let changed = engine.apply_hub_events_with_catalog(&batch, &catalog, now);
                let (notifications, dismissals) = engine.take_notification_deltas(&catalog);
                let dirty = engine.take_saved_sessions_if_dirty();
                let snapshot = changed.then(|| engine.snapshot(&catalog, now));
                persist_saved_sessions_if_dirty(&client, dirty);
                if can_register_resume {
                    sync_pane_resumes(&client, &mut resume_tracker, &batch, &engine, &catalog);
                }
                dispatch_notifications(&client, notifications, dismissals);
                if let Some(snapshot) = snapshot {
                    let _ = client.publish_service_event_json(
                        AI_AGENTS_SERVICE_ID,
                        TOPIC_AGENTS_UPDATED,
                        &snapshot,
                    );
                }
            }
            HostEvent::Retire => break,
            HostEvent::ServiceEvent(_)
            | HostEvent::ServiceProviderChanged { .. }
            | HostEvent::Pane(_) => {}
        }
    }

    Ok(())
}

fn persist_saved_sessions_if_dirty(client: &HostClient, dirty: Option<Vec<u8>>) {
    let Some(bytes) = dirty else {
        return;
    };
    if let Err(err) = client.storage_set(sessions::SAVED_SESSIONS_STORAGE_KEY, &bytes) {
        eprintln!("corvid-ai-agents: failed to persist saved sessions: {err}");
    }
}

fn sync_pane_resumes(
    client: &HostClient,
    tracker: &mut resume_tracker::PaneResumeTracker,
    events: &[corvid_plugin_sdk::HubEvent],
    engine: &AgentStateEngine,
    catalog: &ProviderCatalog,
) {
    for action in tracker.plan_updates(events, engine, catalog) {
        let result = match &action {
            resume_tracker::PaneResumeAction::Register(req) => {
                client.register_pane_resume(req.clone())
            }
            resume_tracker::PaneResumeAction::Clear(req) => client.clear_pane_resume(req.clone()),
        };
        match result {
            Ok(()) => tracker.commit_action(&action),
            Err(err) => {
                let target_gone = matches!(&action, resume_tracker::PaneResumeAction::Clear(_))
                    && err.to_string().contains("TargetGone");
                if target_gone {
                    tracker.commit_action(&action);
                } else {
                    eprintln!("corvid-ai-agents: failed to sync pane resume: {err}");
                }
            }
        }
    }
}

fn dispatch_notifications(
    client: &HostClient,
    notifications: Vec<PendingNotification>,
    dismissals: Vec<String>,
) {
    for id in dismissals {
        let _ = client.dismiss_notification(&id);
    }
    if notifications.is_empty() {
        return;
    }
    if notifications.len() > NOTIFICATION_BURST_LIMIT {
        let count = notifications.len();
        let _ = client.notify(PluginNotification {
            id: Some(format!("summary-{}", uuid::Uuid::new_v4().simple())),
            title: format!("{count} new agent notifications"),
            body: "Open Corvid to review pending agent activity.".to_owned(),
            sound: true,
            action: None,
        });
        return;
    }
    for notif in notifications {
        let _ = client.notify(PluginNotification {
            id: Some(notif.id),
            title: notif.title,
            body: notif.body,
            sound: true,
            action: Some(PluginNotificationAction::FocusTerminal(FocusTarget {
                host_id: notif.host_id,
                remote_epoch: notif.epoch,
                terminal_id: Some(notif.terminal_id),
                pane_id: Some(notif.pane_id),
            })),
        });
    }
}

fn load_catalog(providers_dir: Option<&Path>) -> ProviderCatalog {
    match providers_dir {
        Some(dir) => ProviderCatalog::load_from_dir(dir),
        None => ProviderCatalog::load_default(),
    }
}

fn respond_json<T: Serialize + ?Sized>(
    client: &HostClient,
    call_id: &str,
    value: &T,
) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    client.respond_service_call(call_id, &bytes)?;
    Ok(())
}

fn handle_service_call(
    client: &HostClient,
    engine: &mut AgentStateEngine,
    catalog: &ProviderCatalog,
    call: &ServiceCall,
) -> Result<()> {
    if call.service_id == AI_AGENTS_SERVICE_ID {
        match call.method.as_str() {
            "list_providers" => respond_json(client, &call.call_id, catalog.all()),
            "list_launchable_providers" => {
                respond_json(client, &call.call_id, &catalog.launchable())
            }
            "resolve_provider" => {
                match serde_json::from_slice::<ResolveProviderRequest>(&call.payload_json) {
                    Ok(req) => respond_json(
                        client,
                        &call.call_id,
                        &resolve_provider_metadata(catalog, req.provider_id.as_deref()),
                    ),
                    Err(err) => {
                        client.respond_service_error(
                            &call.call_id,
                            "InvalidArgument",
                            &format!("invalid request payload: {err}"),
                        )?;
                        Ok(())
                    }
                }
            }
            "get_snapshot" => {
                let snap = engine.snapshot(catalog, now_unix_ms());
                respond_json(client, &call.call_id, &snap)
            }
            "pin_agent" | "unpin_agent" => {
                let pinning = call.method == "pin_agent";
                match serde_json::from_slice::<PinAgentRequest>(&call.payload_json) {
                    Ok(req) => {
                        let changed = if pinning {
                            engine.pin(req.key)
                        } else {
                            engine.unpin(req.key)
                        };
                        let snapshot = changed.then(|| engine.snapshot(catalog, now_unix_ms()));
                        if let Some(snapshot) = snapshot {
                            let _ = client.publish_service_event_json(
                                AI_AGENTS_SERVICE_ID,
                                TOPIC_AGENTS_UPDATED,
                                &snapshot,
                            );
                        }
                        respond_json(
                            client,
                            &call.call_id,
                            &serde_json::json!({ "changed": changed }),
                        )
                    }
                    Err(err) => {
                        client.respond_service_error(
                            &call.call_id,
                            "InvalidArgument",
                            &format!("invalid request payload: {err}"),
                        )?;
                        Ok(())
                    }
                }
            }
            "acknowledge_attention" => {
                match serde_json::from_slice::<AcknowledgeAttentionRequest>(&call.payload_json) {
                    Ok(req) => {
                        let changed = engine.acknowledge_attention(&req.key);
                        let snapshot = changed.then(|| engine.snapshot(catalog, now_unix_ms()));
                        if changed {
                            let _ = client.dismiss_notification(&req.key.attention_id);
                        }
                        if let Some(snapshot) = snapshot {
                            let _ = client.publish_service_event_json(
                                AI_AGENTS_SERVICE_ID,
                                TOPIC_AGENTS_UPDATED,
                                &snapshot,
                            );
                        }
                        respond_json(
                            client,
                            &call.call_id,
                            &serde_json::json!({ "changed": changed }),
                        )
                    }
                    Err(err) => {
                        client.respond_service_error(
                            &call.call_id,
                            "InvalidArgument",
                            &format!("invalid request payload: {err}"),
                        )?;
                        Ok(())
                    }
                }
            }
            "claim_notifications" => {
                match serde_json::from_slice::<ClaimNotificationsRequest>(&call.payload_json) {
                    Ok(req) => {
                        let claimed = engine.claim_notifications(req.keys);
                        respond_json(
                            client,
                            &call.call_id,
                            &ClaimNotificationsResponse { claimed },
                        )
                    }
                    Err(err) => {
                        client.respond_service_error(
                            &call.call_id,
                            "InvalidArgument",
                            &format!("invalid request payload: {err}"),
                        )?;
                        Ok(())
                    }
                }
            }
            "score_runs" => match serde_json::from_slice::<ScoreRunsRequest>(&call.payload_json) {
                Ok(req) => {
                    let now = req.now_unix_ms.unwrap_or_else(now_unix_ms);
                    let scores = req
                        .runs
                        .iter()
                        .map(|run| score_run_priority(run, now))
                        .collect();
                    respond_json(client, &call.call_id, &ScoreRunsResponse { scores })
                }
                Err(err) => {
                    client.respond_service_error(
                        &call.call_id,
                        "InvalidArgument",
                        &format!("invalid request payload: {err}"),
                    )?;
                    Ok(())
                }
            },
            "resolve_guided_launch_spec" => {
                match serde_json::from_slice::<ResolveGuidedLaunchSpecRequest>(&call.payload_json) {
                    Ok(req) => {
                        let valid_prompt = req.prompt.as_deref().is_none_or(|p| {
                            p.len() <= 8 * 1024
                                && !p
                                    .chars()
                                    .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\t'))
                        });
                        let valid_mcp = req.mcp_config_path.as_deref().is_none_or(|p| {
                            !p.is_empty() && p.len() <= 512 && !p.chars().any(char::is_control)
                        });
                        if !valid_prompt || !valid_mcp {
                            client.respond_service_error(
                                &call.call_id,
                                "InvalidArgument",
                                "invalid guided launch prompt or mcp_config_path",
                            )?;
                            return Ok(());
                        }
                        let Some(provider_id) = ProviderId::parse(&req.provider_id) else {
                            client.respond_service_error(
                                &call.call_id,
                                "InvalidArgument",
                                "invalid provider_id",
                            )?;
                            return Ok(());
                        };
                        match catalog.resolve_guided_launch_spec(
                            &provider_id,
                            req.prompt.as_deref(),
                            req.mcp_config_path.as_deref(),
                        ) {
                            Some(spec) => respond_json(client, &call.call_id, &spec),
                            None => {
                                client.respond_service_error(
                                    &call.call_id,
                                    "NotFound",
                                    "launchable provider not found",
                                )?;
                                Ok(())
                            }
                        }
                    }
                    Err(err) => {
                        client.respond_service_error(
                            &call.call_id,
                            "InvalidArgument",
                            &format!("invalid request payload: {err}"),
                        )?;
                        Ok(())
                    }
                }
            }
            other => {
                client.respond_service_error(
                    &call.call_id,
                    "MethodNotFound",
                    &format!("unknown method '{other}' on {AI_AGENTS_SERVICE_ID}"),
                )?;
                Ok(())
            }
        }
    } else if call.service_id == AI_SESSIONS_SERVICE_ID {
        match call.method.as_str() {
            "list_resumable_providers" => respond_json(client, &call.call_id, &catalog.resumable()),
            "list_resumable_sessions" => {
                let sessions = engine.resumable_sessions(catalog);
                respond_json(client, &call.call_id, &sessions)
            }
            "list_saved_sessions" => {
                let host_id = if call.payload_json.is_empty() {
                    None
                } else {
                    match serde_json::from_slice::<Option<ListSavedSessionsRequest>>(
                        &call.payload_json,
                    ) {
                        Ok(req) => req.and_then(|r| r.host_id),
                        Err(err) => {
                            client.respond_service_error(
                                &call.call_id,
                                "InvalidArgument",
                                &format!("invalid request payload: {err}"),
                            )?;
                            return Ok(());
                        }
                    }
                };
                let sessions = engine.saved_sessions(host_id);
                respond_json(client, &call.call_id, &sessions)
            }
            "resolve_pane_resume" => {
                match serde_json::from_slice::<PaneTargetRequest>(&call.payload_json) {
                    Ok(req) => {
                        let resolved =
                            engine.resolve_pane_resume(req.host_id, req.pane_id, catalog);
                        match resolved {
                            Ok(spec) => respond_json(client, &call.call_id, &spec),
                            Err((code, msg)) => {
                                client.respond_service_error(&call.call_id, code, &msg)?;
                                Ok(())
                            }
                        }
                    }
                    Err(err) => {
                        client.respond_service_error(
                            &call.call_id,
                            "InvalidArgument",
                            &format!("invalid request payload: {err}"),
                        )?;
                        Ok(())
                    }
                }
            }
            "forget_saved_session" => {
                match serde_json::from_slice::<PaneTargetRequest>(&call.payload_json) {
                    Ok(req) => {
                        let removed = engine.forget_saved_session(req.host_id, req.pane_id);
                        let dirty = engine.take_saved_sessions_if_dirty();
                        persist_saved_sessions_if_dirty(client, dirty);
                        respond_json(
                            client,
                            &call.call_id,
                            &serde_json::json!({ "removed": removed }),
                        )
                    }
                    Err(err) => {
                        client.respond_service_error(
                            &call.call_id,
                            "InvalidArgument",
                            &format!("invalid request payload: {err}"),
                        )?;
                        Ok(())
                    }
                }
            }
            "resolve_resume_spec" => {
                match serde_json::from_slice::<ResolveResumeSpecRequest>(&call.payload_json) {
                    Ok(req) => match ProviderId::parse(&req.provider_id) {
                        Some(provider_id) => {
                            match catalog.resolve_resume_spec(&provider_id, &req.session_id) {
                                Ok(spec) => respond_json(client, &call.call_id, &spec),
                                Err((code, msg)) => {
                                    client.respond_service_error(&call.call_id, code, &msg)?;
                                    Ok(())
                                }
                            }
                        }
                        None => {
                            client.respond_service_error(
                                &call.call_id,
                                "InvalidArgument",
                                "invalid provider_id",
                            )?;
                            Ok(())
                        }
                    },
                    Err(err) => {
                        client.respond_service_error(
                            &call.call_id,
                            "InvalidArgument",
                            &format!("invalid request payload: {err}"),
                        )?;
                        Ok(())
                    }
                }
            }
            other => {
                client.respond_service_error(
                    &call.call_id,
                    "MethodNotFound",
                    &format!("unknown method '{other}' on {AI_SESSIONS_SERVICE_ID}"),
                )?;
                Ok(())
            }
        }
    } else {
        client.respond_service_error(
            &call.call_id,
            "MethodNotFound",
            &format!("unknown service '{}'", call.service_id),
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_extension_host::{
        ExtensionHostEvent, ExtensionRegistry, ExtensionServer, PluginLaunchTarget,
        discover_in_dirs,
    };
    use uuid::Uuid;

    #[test]
    fn ai_agents_registers_per_agent_commands_launches_directly_and_serves_catalog_rpc() {
        let dir = tempfile::tempdir().unwrap();
        let plugins_dir = dir.path().join("plugins");
        let pdir = plugins_dir.join("ai-agents");
        let cdir = plugins_dir.join("consumer");
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::create_dir_all(&cdir).unwrap();
        std::fs::write(pdir.join("plugin.json"), include_str!("../plugin.json")).unwrap();
        std::fs::write(
            cdir.join("plugin.json"),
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
                "requires": ["ai.agents.v1", "ai.sessions.v1"],
                "permissions": ["service.consume"]
            }"#,
        )
        .unwrap();

        let providers_dir = dir.path().join("providers");
        std::fs::create_dir_all(&providers_dir).unwrap();
        std::fs::write(
            providers_dir.join("aider.json"),
            r#"{
                "id": "aider",
                "display_name": "Aider",
                "osc_app_names": ["aider"],
                "command_names": ["aider"],
                "launchable": true,
                "resume_args": ["--restore", "{session_id}"]
            }"#,
        )
        .unwrap();

        let ext_dir = dir.path().join("ext");
        let registry = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
        let (server, handle, server_events) =
            ExtensionServer::new(&ext_dir, registry, Uuid::new_v4(), Uuid::new_v4()).unwrap();
        let (stop_tx, stop_rx) = async_channel::bounded(1);
        let (ready_tx, ready_rx) = async_channel::bounded(1);
        let server_thread = std::thread::spawn(move || {
            compio::runtime::Runtime::new()
                .unwrap()
                .block_on(server.run(stop_rx, Some(ready_tx)))
        });
        ready_rx.recv_blocking().unwrap();

        let (client, events) = HostClient::connect(
            &ext_dir,
            "corvid.ai-agents",
            env!("CARGO_PKG_VERSION"),
            REQUIRED_PERMISSIONS,
        )
        .unwrap();
        let providers_dir_clone = providers_dir.clone();
        let plugin_thread = std::thread::spawn(move || {
            run_with_client(client, events, Some(providers_dir_clone)).unwrap();
        });

        // Wait until PluginConnected and dynamic CommandsUpdated are observed.
        let mut connected = false;
        let mut commands_updated = false;
        while !(connected && commands_updated) {
            match server_events.recv_blocking().unwrap() {
                ExtensionHostEvent::PluginConnected { ref plugin_id, .. }
                    if plugin_id == "corvid.ai-agents" =>
                {
                    connected = true;
                }
                ExtensionHostEvent::CommandsUpdated { ref plugin_id }
                    if plugin_id == "corvid.ai-agents" =>
                {
                    commands_updated = true;
                }
                _ => {}
            }
        }

        let cmds = handle.command_entries();
        let cmd_ids: Vec<&str> = cmds.iter().map(|c| c.command_id.as_str()).collect();
        assert_eq!(
            cmd_ids,
            vec![
                "launch-claude",
                "launch-codex",
                "launch-antigravity",
                "launch-aider"
            ]
        );
        let titles: Vec<&str> = cmds.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "Launch Claude Code",
                "Launch Codex",
                "Launch Antigravity",
                "Launch Aider"
            ]
        );

        // Trigger launch-claude, launch-antigravity, and launch-aider and verify PaneLaunchRequested.
        for (action_id, expected_label, expected_argv) in [
            ("launch-claude", "Claude Code", vec!["claude".to_owned()]),
            ("launch-codex", "Codex", vec!["codex".to_owned()]),
            ("launch-antigravity", "Antigravity", vec!["agy".to_owned()]),
            ("launch-aider", "Aider", vec!["aider".to_owned()]),
        ] {
            handle
                .invoke_or_queue_action("corvid.ai-agents", action_id.into())
                .unwrap();
            let launch = loop {
                if let ExtensionHostEvent::PaneLaunchRequested(launch) =
                    server_events.recv_blocking().unwrap()
                {
                    break launch;
                }
            };
            assert_eq!(launch.plugin_id, "corvid.ai-agents");
            assert_eq!(launch.label, expected_label);
            assert_eq!(launch.argv, expected_argv);
            assert_eq!(launch.target, PluginLaunchTarget::NewTab);
        }

        // Consumer calls list_launchable_providers over Service Bus.
        let (consumer, _cons_events) = HostClient::connect(
            &ext_dir,
            "corvid.consumer",
            "0.1.0",
            &[PluginPermission::ServiceConsume],
        )
        .unwrap();
        let list: Vec<crate::providers::ProviderCatalogEntry> = consumer
            .call_service_json(AI_AGENTS_SERVICE_ID, "list_launchable_providers", &())
            .unwrap();
        assert_eq!(list.len(), 4);
        assert_eq!(list[3].id.as_str(), "aider");

        let resumable: Vec<crate::providers::ProviderCatalogEntry> = consumer
            .call_service_json(AI_SESSIONS_SERVICE_ID, "list_resumable_providers", &())
            .unwrap();
        let resumable_ids: Vec<&str> = resumable.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(
            resumable_ids,
            vec!["claude", "codex", "antigravity", "aider"]
        );

        let spec: crate::providers::ResolvedResumeSpec = consumer
            .call_service_json(
                AI_SESSIONS_SERVICE_ID,
                "resolve_resume_spec",
                &serde_json::json!({ "provider_id": "claude", "session_id": "ses_123" }),
            )
            .unwrap();
        assert_eq!(spec.program, "claude");
        assert_eq!(spec.argv, vec!["--resume", "ses_123"]);

        let custom_spec: crate::providers::ResolvedResumeSpec = consumer
            .call_service_json(
                AI_SESSIONS_SERVICE_ID,
                "resolve_resume_spec",
                &serde_json::json!({ "provider_id": "aider", "session_id": "ses_aider" }),
            )
            .unwrap();
        assert_eq!(custom_spec.program, "aider");
        assert_eq!(custom_spec.argv, vec!["--restore", "ses_aider"]);

        let agy_spec: crate::providers::ResolvedResumeSpec = consumer
            .call_service_json(
                AI_SESSIONS_SERVICE_ID,
                "resolve_resume_spec",
                &serde_json::json!({ "provider_id": "antigravity", "session_id": "agy_1" }),
            )
            .unwrap();
        assert_eq!(agy_spec.program, "agy");
        assert_eq!(agy_spec.argv, vec!["--resume", "agy_1"]);
        assert!(
            consumer
                .call_service_json::<_, crate::providers::ResolvedResumeSpec>(
                    AI_SESSIONS_SERVICE_ID,
                    "resolve_resume_spec",
                    &serde_json::json!({ "provider_id": "claude", "session_id": "-bad" }),
                )
                .is_err()
        );

        handle.retire_plugin("corvid.ai-agents").unwrap();
        plugin_thread.join().unwrap();
        drop(consumer);
        drop(stop_tx);
        server_thread.join().unwrap().unwrap();
    }
}
