use std::collections::BTreeSet;

use crate::manifest::{
    CommandContribution, PluginContributions, PluginEntrypoint, PluginKind, PluginManifest,
    PluginScope, PluginTrust, SCHEMA_VERSION, SettingsContribution, ToolbarContribution,
};
use crate::permissions::PluginPermission;

pub const AGENT_DECK_PLUGIN_ID: &str = "corvid.agent-deck";
pub const AGENT_DECK_TOOLBAR_ITEM_ID: &str = "agents-button";
pub const AGENT_DECK_OPEN_ACTION: &str = "open_surface";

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
        min_corvid_version: "0.13.0".into(),
        entrypoint: PluginEntrypoint {
            unix: Some("corvid-agent-deck".into()),
            windows: Some("corvid-agent-deck.exe".into()),
            macos_app: Some("Corvid Agent Deck.app".into()),
            args: Vec::new(),
        },
        permissions: BTreeSet::from([
            PluginPermission::ReadHosts,
            PluginPermission::ReadAgents,
            PluginPermission::ReadAttention,
            PluginPermission::ActionFocus,
            PluginPermission::ActionAckAttention,
            PluginPermission::UiToolbar,
            PluginPermission::UiSettings,
            PluginPermission::UiCommands,
            PluginPermission::UiSurface,
        ]),
        provides: BTreeSet::new(),
        requires: BTreeSet::new(),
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
}
