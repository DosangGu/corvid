use std::collections::BTreeSet;

use crate::manifest::{
    CommandContribution, PluginContributions, PluginEntrypoint, PluginKind, PluginManifest,
    PluginScope, PluginTrust, SCHEMA_VERSION, SandboxConfig, SettingsContribution,
    ToolbarContribution,
};
use crate::permissions::PluginPermission;

pub const AGENT_DECK_PLUGIN_ID: &str = "corvid.agent-deck";
pub const AGENT_DECK_TOOLBAR_ITEM_ID: &str = "agents-button";
pub const AGENT_DECK_OPEN_ACTION: &str = "open_surface";

pub const AI_AGENTS_PLUGIN_ID: &str = "corvid.ai-agents";
pub const AI_AGENTS_LAUNCH_ACTION: &str = "launch_agent";
pub const AI_AGENTS_SERVICE_ID: &str = "ai.agents.v1";
pub const AI_SESSIONS_SERVICE_ID: &str = "ai.sessions.v1";

pub fn builtin_agent_deck_manifest() -> PluginManifest {
    PluginManifest {
        schema_version: SCHEMA_VERSION,
        id: AGENT_DECK_PLUGIN_ID.into(),
        name: "Agent Deck".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        publisher: "corvid".into(),
        trust: PluginTrust::Bundled,
        kind: vec![PluginKind::UiSurface],
        scope: BTreeSet::from([PluginScope::Local]),
        min_corvid_version: "0.15.0".into(),
        entrypoint: PluginEntrypoint {
            unix: Some("corvid-agent-deck".into()),
            windows: Some("corvid-agent-deck.exe".into()),
            macos_app: Some("Corvid Agent Deck.app".into()),
            args: Vec::new(),
        },
        sandbox: SandboxConfig::default(),
        permissions: BTreeSet::from([
            PluginPermission::ServiceConsume,
            PluginPermission::ActionFocus,
            PluginPermission::ActionAckAttention,
            PluginPermission::UiToolbar,
            PluginPermission::UiSettings,
            PluginPermission::UiCommands,
            PluginPermission::UiSurface,
        ]),
        provides: BTreeSet::new(),
        requires: BTreeSet::from([AI_AGENTS_SERVICE_ID.into()]),
        contributions: PluginContributions {
            toolbar: vec![ToolbarContribution {
                id: AGENT_DECK_TOOLBAR_ITEM_ID.into(),
                default_label: "Agents".into(),
                position: "right".into(),
                action: AGENT_DECK_OPEN_ACTION.into(),
            }],
            settings: Some(SettingsContribution {
                category: "Agents".into(),
                description: "View agent activity and input requests in a separate window. Select an agent to return to its terminal.".into(),
                open_label: Some("Open Agents".into()),
                open_action: AGENT_DECK_OPEN_ACTION.into(),
            }),
            commands: vec![CommandContribution {
                id: "open-agents".into(),
                title: "Agents".into(),
                action: Some(AGENT_DECK_OPEN_ACTION.into()),
                leader_key: None,
            }],
        },
    }
}

pub fn builtin_ai_agents_manifest() -> PluginManifest {
    PluginManifest {
        schema_version: SCHEMA_VERSION,
        id: AI_AGENTS_PLUGIN_ID.into(),
        name: "AI Agents".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        publisher: "corvid".into(),
        trust: PluginTrust::Bundled,
        kind: vec![PluginKind::BackgroundService],
        scope: BTreeSet::from([PluginScope::Local, PluginScope::Remote]),
        min_corvid_version: "0.15.0".into(),
        entrypoint: PluginEntrypoint {
            unix: Some("corvid-ai-agents".into()),
            windows: Some("corvid-ai-agents.exe".into()),
            macos_app: None,
            args: Vec::new(),
        },
        sandbox: SandboxConfig::default(),
        permissions: BTreeSet::from([
            PluginPermission::ReadHosts,
            PluginPermission::ReadTerminals,
            PluginPermission::ReadUserVars,
            PluginPermission::ReadAgents,
            PluginPermission::ReadAttention,
            PluginPermission::StoragePrivate,
            PluginPermission::ServiceProvide,
            PluginPermission::ActionLaunchPane,
            PluginPermission::ActionRestoreSession,
            PluginPermission::UiCommands,
        ]),
        provides: BTreeSet::from([AI_AGENTS_SERVICE_ID.into(), AI_SESSIONS_SERVICE_ID.into()]),
        requires: BTreeSet::new(),
        contributions: PluginContributions {
            toolbar: Vec::new(),
            settings: None,
            commands: vec![CommandContribution {
                id: "launch-agent".into(),
                title: "Launch agent".into(),
                action: Some(AI_AGENTS_LAUNCH_ACTION.into()),
                leader_key: Some("a".into()),
            }],
        },
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn bundled_agent_deck_plugin_json_matches_builtin_manifest() {
        let manifest_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/agent-deck/plugin.json");
        let loaded = PluginManifest::load_from_file(&manifest_path, PluginTrust::Bundled)
            .expect("plugins/agent-deck/plugin.json should load cleanly");
        assert_eq!(loaded, builtin_agent_deck_manifest());
    }

    #[test]
    fn bundled_ai_agents_plugin_json_matches_builtin_manifest() {
        let manifest_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins/ai-agents/plugin.json");
        let loaded = PluginManifest::load_from_file(&manifest_path, PluginTrust::Bundled)
            .expect("plugins/ai-agents/plugin.json should load cleanly");
        assert_eq!(loaded, builtin_ai_agents_manifest());
    }

    #[cfg(feature = "plugin-runtime")]
    #[test]
    fn builtin_agent_deck_requires_ai_agents_in_startup_order() {
        use crate::discovery::DiscoveredPlugin;
        use crate::host::ExtensionRegistry;
        use std::path::PathBuf;

        let registry = ExtensionRegistry::from_discovered(vec![
            DiscoveredPlugin {
                manifest: builtin_agent_deck_manifest(),
                root_dir: PathBuf::new(),
                executable: None,
            },
            DiscoveredPlugin {
                manifest: builtin_ai_agents_manifest(),
                root_dir: PathBuf::new(),
                executable: None,
            },
        ]);
        let plan = registry.startup_order_for_scope(Some(PluginScope::Local));
        assert!(plan.blocked.is_empty());
        assert_eq!(
            plan.ordered_plugin_ids,
            vec![
                AI_AGENTS_PLUGIN_ID.to_owned(),
                AGENT_DECK_PLUGIN_ID.to_owned()
            ]
        );
    }
}
