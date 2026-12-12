pub mod intelligence;
pub mod providers;
pub mod sessions;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use corvid_core::agent::ProviderId;
use corvid_plugin_sdk::{
    HostClient, HostEvent, HostEventReceiver, HubClient, HubTopic, LauncherPresentation,
    PluginPermission, RestoreSessionMode, RestoreSessionRequest, ServiceCall,
};
use serde::{Deserialize, Serialize};

use crate::intelligence::{
    AgentStateEngine, ClaimNotificationsRequest, ClaimNotificationsResponse, PinAgentRequest,
    ResolveProviderRequest, ScoreRunsRequest, ScoreRunsResponse, TOPIC_AGENTS_UPDATED, now_unix_ms,
    resolve_provider_metadata, score_run_priority,
};
use crate::providers::ProviderCatalog;

#[derive(Deserialize)]
struct ResolveResumeSpecRequest {
    provider_id: String,
    session_id: String,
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

#[derive(Deserialize)]
struct RestoreSessionRpcRequest {
    workspace_id: String,
    #[serde(default)]
    pane_id: Option<String>,
    #[serde(default)]
    mode: Option<RestoreSessionMode>,
}

pub const AI_AGENTS_PLUGIN_ID: &str = "corvid.ai-agents";
pub const AI_AGENTS_SERVICE_ID: &str = "ai.agents.v1";
pub const AI_SESSIONS_SERVICE_ID: &str = "ai.sessions.v1";
pub const LAUNCH_AGENT_ACTION: &str = "launch_agent";

pub const REQUIRED_PERMISSIONS: &[PluginPermission] = &[
    PluginPermission::ReadHosts,
    PluginPermission::ReadAgents,
    PluginPermission::ReadAttention,
    PluginPermission::ReadTerminals,
    PluginPermission::ReadUserVars,
    PluginPermission::StoragePrivate,
    PluginPermission::ServiceProvide,
    PluginPermission::ActionLaunchPane,
    PluginPermission::ActionRestoreSession,
    PluginPermission::UiCommands,
];

pub fn run_with_client(
    client: HostClient,
    events: HostEventReceiver,
    providers_dir: Option<PathBuf>,
) -> Result<()> {
    run_with_client_and_hub(client, events, providers_dir, None)
}

pub fn run_with_client_and_hub(
    client: HostClient,
    events: HostEventReceiver,
    providers_dir: Option<PathBuf>,
    hub_runtime_dir: Option<PathBuf>,
) -> Result<()> {
    let engine = Arc::new(Mutex::new(AgentStateEngine::default()));
    match client.storage_get(sessions::SAVED_SESSIONS_STORAGE_KEY) {
        Ok(Some(bytes)) => {
            let mut guard = engine.lock().expect("agent state engine lock");
            guard.load_saved_sessions(&bytes);
        }
        Ok(None) => {}
        Err(err) => {
            eprintln!("corvid-ai-agents: failed to load persisted saved sessions: {err}");
        }
    }
    let stop = Arc::new(AtomicBool::new(false));
    let mut _hub_thread = None;

    if let Some(hub_dir) = hub_runtime_dir {
        let mut initial_sub = HubClient::connect(&hub_dir, "corvid.ai-agents")
            .and_then(|hub| {
                hub.subscribe(
                    &[
                        HubTopic::Hosts,
                        HubTopic::Agents,
                        HubTopic::Attention,
                        HubTopic::Terminals,
                    ],
                    true,
                )
            })
            .ok();
        if let Some(sub) = initial_sub.as_ref() {
            let catalog = load_catalog(providers_dir.as_deref());
            let dirty = {
                let mut guard = engine.lock().expect("agent state engine lock");
                guard.apply_hub_events_with_catalog(
                    sub.initial_events(),
                    &catalog,
                    now_unix_ms() / 1000,
                );
                guard.take_saved_sessions_if_dirty()
            };
            persist_saved_sessions_if_dirty(&client, dirty);
        }
        client.register_services(&[AI_AGENTS_SERVICE_ID, AI_SESSIONS_SERVICE_ID])?;
        let engine_bg = Arc::clone(&engine);
        let client_bg = client.clone();
        let providers_bg = providers_dir.clone();
        let stop_bg = Arc::clone(&stop);
        _hub_thread = Some(
            std::thread::Builder::new()
                .name("corvid-ai-agents-hub".into())
                .spawn(move || {
                    let mut backoff = Duration::from_millis(250);
                    'reconnect: while !stop_bg.load(Ordering::Acquire) {
                        let sub_result = if let Some(sub) = initial_sub.take() {
                            Ok((sub, false))
                        } else {
                            HubClient::connect(&hub_dir, "corvid.ai-agents").and_then(|hub| {
                                hub.subscribe(
                                    &[
                                        HubTopic::Hosts,
                                        HubTopic::Agents,
                                        HubTopic::Attention,
                                        HubTopic::Terminals,
                                    ],
                                    true,
                                )
                                .map(|sub| (sub, true))
                            })
                        };
                        if let Ok((mut sub, reconnected)) = sub_result {
                            backoff = Duration::from_millis(250);
                            if reconnected {
                                let (initial_snapshot, dirty) = {
                                    let catalog = load_catalog(providers_bg.as_deref());
                                    let mut guard =
                                        engine_bg.lock().expect("agent state engine lock");
                                    guard.reset();
                                    guard.apply_hub_events_with_catalog(
                                        sub.initial_events(),
                                        &catalog,
                                        now_unix_ms() / 1000,
                                    );
                                    let dirty = guard.take_saved_sessions_if_dirty();
                                    (guard.snapshot(&catalog, now_unix_ms()), dirty)
                                };
                                persist_saved_sessions_if_dirty(&client_bg, dirty);
                                match client_bg.publish_service_event_json(
                                    AI_AGENTS_SERVICE_ID,
                                    TOPIC_AGENTS_UPDATED,
                                    &initial_snapshot,
                                ) {
                                    Ok(()) => {}
                                    Err(
                                        corvid_plugin_sdk::SdkError::Closed
                                        | corvid_plugin_sdk::SdkError::Connection(_),
                                    ) => {
                                        break 'reconnect;
                                    }
                                    Err(err) => {
                                        eprintln!(
                                            "corvid-ai-agents: transient error publishing initial snapshot: {err}"
                                        );
                                    }
                                }
                            }
                            while !stop_bg.load(Ordering::Acquire) {
                                let Ok(Some(batch)) = sub.next_batch() else {
                                    break;
                                };
                                if stop_bg.load(Ordering::Acquire) {
                                    break 'reconnect;
                                }
                                let (snapshot, dirty) = {
                                    let catalog = load_catalog(providers_bg.as_deref());
                                    let mut guard =
                                        engine_bg.lock().expect("agent state engine lock");
                                    let changed = guard.apply_hub_events_with_catalog(
                                        &batch,
                                        &catalog,
                                        now_unix_ms() / 1000,
                                    );
                                    let dirty = guard.take_saved_sessions_if_dirty();
                                    let snapshot =
                                        changed.then(|| guard.snapshot(&catalog, now_unix_ms()));
                                    (snapshot, dirty)
                                };
                                persist_saved_sessions_if_dirty(&client_bg, dirty);
                                if let Some(snapshot) = snapshot {
                                    match client_bg.publish_service_event_json(
                                        AI_AGENTS_SERVICE_ID,
                                        TOPIC_AGENTS_UPDATED,
                                        &snapshot,
                                    ) {
                                        Ok(()) => {}
                                        Err(
                                            corvid_plugin_sdk::SdkError::Closed
                                            | corvid_plugin_sdk::SdkError::Connection(_),
                                        ) => {
                                            break 'reconnect;
                                        }
                                        Err(err) => {
                                            eprintln!(
                                                "corvid-ai-agents: transient error publishing snapshot: {err}"
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        let mut slept = Duration::ZERO;
                        while slept < backoff && !stop_bg.load(Ordering::Acquire) {
                            let step = Duration::from_millis(100).min(backoff - slept);
                            std::thread::sleep(step);
                            slept += step;
                        }
                        backoff = (backoff * 2).min(Duration::from_secs(10));
                    }
                })?,
        );
    } else {
        client.register_services(&[AI_AGENTS_SERVICE_ID, AI_SESSIONS_SERVICE_ID])?;
        let mut initial = None;
        for attempt in 0..3 {
            match client.subscribe_hub_events(
                &[
                    HubTopic::Hosts,
                    HubTopic::Agents,
                    HubTopic::Attention,
                    HubTopic::Terminals,
                ],
                true,
            ) {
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
            let dirty = {
                let mut guard = engine.lock().expect("agent state engine lock");
                guard.apply_hub_events_with_catalog(&initial, &catalog, now_unix_ms() / 1000);
                guard.take_saved_sessions_if_dirty()
            };
            persist_saved_sessions_if_dirty(&client, dirty);
        }
    }

    while let Some(event) = events.next() {
        match event {
            HostEvent::ActionInvoked { action_id } => {
                if action_id == LAUNCH_AGENT_ACTION {
                    let catalog = load_catalog(providers_dir.as_deref());
                    client.present_launcher(LauncherPresentation {
                        title: "Launch agent".to_owned(),
                        subtitle: None,
                        leader_key: Some("a".to_owned()),
                        items: catalog.launcher_items(),
                    })?;
                }
            }
            HostEvent::ServiceCall(call) => {
                let catalog = load_catalog(providers_dir.as_deref());
                handle_service_call(&client, &engine, &catalog, &call)?;
            }
            HostEvent::HubEvents(batch) => {
                let (snapshot, dirty) = {
                    let catalog = load_catalog(providers_dir.as_deref());
                    let mut guard = engine.lock().expect("agent state engine lock");
                    let changed =
                        guard.apply_hub_events_with_catalog(&batch, &catalog, now_unix_ms() / 1000);
                    let dirty = guard.take_saved_sessions_if_dirty();
                    let snapshot = changed.then(|| guard.snapshot(&catalog, now_unix_ms()));
                    (snapshot, dirty)
                };
                persist_saved_sessions_if_dirty(&client, dirty);
                if let Some(snapshot) = snapshot {
                    let _ = client.publish_service_event_json(
                        AI_AGENTS_SERVICE_ID,
                        TOPIC_AGENTS_UPDATED,
                        &snapshot,
                    );
                }
            }
            HostEvent::Retire { .. } => break,
            HostEvent::OpenSurface { .. }
            | HostEvent::ServiceEvent(_)
            | HostEvent::ServiceProviderChanged { .. } => {}
        }
    }

    stop.store(true, Ordering::Release);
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
    engine: &Arc<Mutex<AgentStateEngine>>,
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
                        &resolve_provider_metadata(
                            catalog,
                            req.provider_id.as_deref(),
                            req.wire_provider,
                        ),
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
                let snap = engine
                    .lock()
                    .expect("agent state engine lock")
                    .snapshot(catalog, now_unix_ms());
                respond_json(client, &call.call_id, &snap)
            }
            "pin_agent" | "unpin_agent" => {
                let pinning = call.method == "pin_agent";
                match serde_json::from_slice::<PinAgentRequest>(&call.payload_json) {
                    Ok(req) => {
                        let (changed, snapshot) = {
                            let mut guard = engine.lock().expect("agent state engine lock");
                            let changed = if pinning {
                                guard.pin(req.key)
                            } else {
                                guard.unpin(req.key)
                            };
                            let snapshot = changed.then(|| guard.snapshot(catalog, now_unix_ms()));
                            (changed, snapshot)
                        };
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
                        let claimed = engine
                            .lock()
                            .expect("agent state engine lock")
                            .claim_notifications(req.keys);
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
                let sessions = engine
                    .lock()
                    .expect("agent state engine lock")
                    .resumable_sessions(catalog);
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
                let sessions = engine
                    .lock()
                    .expect("agent state engine lock")
                    .saved_sessions(host_id);
                respond_json(client, &call.call_id, &sessions)
            }
            "resolve_pane_resume" => {
                match serde_json::from_slice::<PaneTargetRequest>(&call.payload_json) {
                    Ok(req) => {
                        let resolved = engine
                            .lock()
                            .expect("agent state engine lock")
                            .resolve_pane_resume(req.host_id, req.pane_id, catalog);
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
                        let (removed, dirty) = {
                            let mut guard = engine.lock().expect("agent state engine lock");
                            let removed = guard.forget_saved_session(req.host_id, req.pane_id);
                            let dirty = guard.take_saved_sessions_if_dirty();
                            (removed, dirty)
                        };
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
            "restore_session" => {
                if call.caller_plugin_id != AI_AGENTS_PLUGIN_ID {
                    client.respond_service_error(
                        &call.call_id,
                        "PermissionDenied",
                        "restore_session cannot be delegated over service bus; callers must request action.restore_session directly",
                    )?;
                    return Ok(());
                }
                match serde_json::from_slice::<RestoreSessionRpcRequest>(&call.payload_json) {
                    Ok(req) => {
                        let sdk_req = RestoreSessionRequest {
                            workspace_id: req.workspace_id,
                            pane_id: req.pane_id,
                            mode: req.mode.unwrap_or(RestoreSessionMode::Resume),
                        };
                        match client.request_session_restore(sdk_req) {
                            Ok(()) => respond_json(
                                client,
                                &call.call_id,
                                &serde_json::json!({ "ok": true }),
                            ),
                            Err(err) => {
                                client.respond_service_error(
                                    &call.call_id,
                                    "RestoreFailed",
                                    &err.to_string(),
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
        ExtensionHostEvent, ExtensionRegistry, ExtensionServer, discover_in_dirs,
    };
    use uuid::Uuid;

    #[test]
    fn ai_agents_presents_launcher_with_custom_provider_and_serves_catalog_rpc() {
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

        // Wait until PluginConnected is observed.
        loop {
            if matches!(
                server_events.recv_blocking().unwrap(),
                ExtensionHostEvent::PluginConnected { ref plugin_id, .. } if plugin_id == "corvid.ai-agents"
            ) {
                break;
            }
        }

        // Trigger launch_agent action and verify LauncherPresented contains builtin + custom provider.
        handle
            .invoke_action("corvid.ai-agents", LAUNCH_AGENT_ACTION.into())
            .unwrap();
        let launcher = loop {
            if let ExtensionHostEvent::LauncherPresented(launcher) =
                server_events.recv_blocking().unwrap()
            {
                break launcher;
            }
        };
        assert_eq!(launcher.title, "Launch agent");
        assert_eq!(launcher.leader_key.as_deref(), Some("a"));
        let ids: Vec<&str> = launcher
            .items
            .iter()
            .map(|item| item.provider_id.as_str())
            .collect();
        assert_eq!(ids, vec!["claude", "codex", "antigravity", "aider"]);
        let argvs: Vec<&[String]> = launcher
            .items
            .iter()
            .map(|item| item.argv.as_slice())
            .collect();
        assert_eq!(
            argvs,
            vec![
                ["claude".to_owned()].as_slice(),
                ["codex".to_owned()].as_slice(),
                ["agy".to_owned()].as_slice(),
                ["aider".to_owned()].as_slice(),
            ]
        );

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
        assert_eq!(resumable_ids, vec!["claude", "codex", "aider"]);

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

        assert!(
            consumer
                .call_service_json::<_, crate::providers::ResolvedResumeSpec>(
                    AI_SESSIONS_SERVICE_ID,
                    "resolve_resume_spec",
                    &serde_json::json!({ "provider_id": "antigravity", "session_id": "agy_1" }),
                )
                .is_err()
        );
        assert!(
            consumer
                .call_service_json::<_, crate::providers::ResolvedResumeSpec>(
                    AI_SESSIONS_SERVICE_ID,
                    "resolve_resume_spec",
                    &serde_json::json!({ "provider_id": "claude", "session_id": "-bad" }),
                )
                .is_err()
        );

        let restore_ws = uuid::Uuid::new_v4().to_string();
        let restore_err = consumer
            .call_service_json::<serde_json::Value, serde_json::Value>(
                AI_SESSIONS_SERVICE_ID,
                "restore_session",
                &serde_json::json!({ "workspace_id": restore_ws }),
            )
            .unwrap_err();
        assert!(matches!(
            restore_err,
            corvid_plugin_sdk::SdkError::Protocol { ref code, .. } if code == "PermissionDenied"
        ));

        handle.retire_plugin("corvid.ai-agents", None).unwrap();
        plugin_thread.join().unwrap();
        drop(consumer);
        drop(stop_tx);
        server_thread.join().unwrap().unwrap();
    }
}
