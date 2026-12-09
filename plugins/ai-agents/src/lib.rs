pub mod providers;

use std::path::PathBuf;

use anyhow::Result;
use corvid_core::agent::ProviderId;
use corvid_plugin_sdk::{
    HostClient, HostEvent, HostEventReceiver, LauncherPresentation, PluginPermission,
};
use serde::Deserialize;

use crate::providers::ProviderCatalog;

#[derive(Deserialize)]
struct ResolveResumeSpecRequest {
    provider_id: String,
    session_id: String,
}

pub const AI_AGENTS_SERVICE_ID: &str = "ai.agents.v1";
pub const AI_SESSIONS_SERVICE_ID: &str = "ai.sessions.v1";
pub const LAUNCH_AGENT_ACTION: &str = "launch_agent";

pub const REQUIRED_PERMISSIONS: &[PluginPermission] = &[
    PluginPermission::ReadHosts,
    PluginPermission::ReadAgents,
    PluginPermission::ReadAttention,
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
    client.register_services(&[AI_AGENTS_SERVICE_ID, AI_SESSIONS_SERVICE_ID])?;

    let load_catalog = || match &providers_dir {
        Some(dir) => ProviderCatalog::load_from_dir(dir),
        None => ProviderCatalog::load_default(),
    };

    while let Some(event) = events.next() {
        match event {
            HostEvent::ActionInvoked { action_id } => {
                if action_id == LAUNCH_AGENT_ACTION {
                    let catalog = load_catalog();
                    client.present_launcher(LauncherPresentation {
                        title: "Launch agent".to_owned(),
                        subtitle: None,
                        leader_key: Some("a".to_owned()),
                        items: catalog.launcher_items(),
                    })?;
                }
            }
            HostEvent::ServiceCall(call) => {
                if call.service_id == AI_AGENTS_SERVICE_ID {
                    let catalog = load_catalog();
                    match call.method.as_str() {
                        "list_providers" => {
                            let bytes = serde_json::to_vec(catalog.all())?;
                            client.respond_service_call(&call.call_id, &bytes)?;
                        }
                        "list_launchable_providers" => {
                            let bytes = serde_json::to_vec(&catalog.launchable())?;
                            client.respond_service_call(&call.call_id, &bytes)?;
                        }
                        other => {
                            client.respond_service_error(
                                &call.call_id,
                                "MethodNotFound",
                                &format!("unknown method '{other}' on {AI_AGENTS_SERVICE_ID}"),
                            )?;
                        }
                    }
                } else if call.service_id == AI_SESSIONS_SERVICE_ID {
                    let catalog = load_catalog();
                    match call.method.as_str() {
                        "list_resumable_providers" => {
                            let bytes = serde_json::to_vec(&catalog.resumable())?;
                            client.respond_service_call(&call.call_id, &bytes)?;
                        }
                        "resolve_resume_spec" => {
                            match serde_json::from_slice::<ResolveResumeSpecRequest>(
                                &call.payload_json,
                            ) {
                                Ok(req) => match ProviderId::parse(&req.provider_id) {
                                    Some(provider_id) => {
                                        match catalog
                                            .resolve_resume_spec(&provider_id, &req.session_id)
                                        {
                                            Ok(spec) => {
                                                let bytes = serde_json::to_vec(&spec)?;
                                                client
                                                    .respond_service_call(&call.call_id, &bytes)?;
                                            }
                                            Err((code, msg)) => {
                                                client.respond_service_error(
                                                    &call.call_id,
                                                    code,
                                                    &msg,
                                                )?;
                                            }
                                        }
                                    }
                                    None => {
                                        client.respond_service_error(
                                            &call.call_id,
                                            "InvalidArgument",
                                            "invalid provider_id",
                                        )?;
                                    }
                                },
                                Err(err) => {
                                    client.respond_service_error(
                                        &call.call_id,
                                        "InvalidArgument",
                                        &format!("invalid request payload: {err}"),
                                    )?;
                                }
                            }
                        }
                        other => {
                            client.respond_service_error(
                                &call.call_id,
                                "MethodNotFound",
                                &format!("unknown method '{other}' on {AI_SESSIONS_SERVICE_ID}"),
                            )?;
                        }
                    }
                } else {
                    client.respond_service_error(
                        &call.call_id,
                        "MethodNotFound",
                        &format!("unknown service '{}'", call.service_id),
                    )?;
                }
            }
            HostEvent::Retire { .. } => break,
            HostEvent::OpenSurface { .. }
            | HostEvent::ServiceEvent(_)
            | HostEvent::ServiceProviderChanged { .. } => {}
        }
    }

    Ok(())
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

        handle.retire_plugin("corvid.ai-agents", None).unwrap();
        plugin_thread.join().unwrap();
        drop(consumer);
        drop(stop_tx);
        server_thread.join().unwrap().unwrap();
    }
}
