use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use corvid_async::mpsc;
use corvid_client::ControlEndpoint;
use uuid::Uuid;

use crate::manifest::{
    CommandContribution, PluginContributions, PluginEntrypoint, PluginKind, PluginManifest,
    PluginScope, PluginTrust, SCHEMA_VERSION, SettingsContribution, ToolbarContribution,
};
use crate::permissions::PluginPermission;

pub const AGENT_DECK_PLUGIN_ID: &str = "corvid.agent-deck";
pub const AGENT_DECK_TOOLBAR_ITEM_ID: &str = "agents-button";
pub const AGENT_DECK_OPEN_ACTION: &str = "open_surface";

pub type FocusRequest = corvid_presentation::desktop_focus::FocusRequest;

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
            }],
        },
    }
}

#[derive(Clone)]
pub struct ExtensionHostSettings(corvid_agent_deck::desktop::Settings);

impl ExtensionHostSettings {
    pub fn new(state: PathBuf) -> Self {
        Self(corvid_agent_deck::desktop::Settings::from(state))
    }

    #[cfg(windows)]
    pub fn with_pipe_instance(mut self, pipe_instance: String) -> Self {
        self.0.pipe_instance = pipe_instance;
        self
    }

    #[cfg(windows)]
    pub fn pipe_instance(&self) -> &str {
        &self.0.pipe_instance
    }

    pub fn state_dir(&self) -> &Path {
        &self.0.state
    }

    pub fn refresh_in_background(&self) -> Result<()> {
        self.0.refresh_in_background()
    }

    pub fn scope(
        &self,
        endpoint: &ControlEndpoint,
        host: Uuid,
    ) -> Result<corvid_companion::monitor::Scope> {
        self.0.scope(endpoint, host)
    }
}

impl From<PathBuf> for ExtensionHostSettings {
    fn from(state: PathBuf) -> Self {
        Self::new(state)
    }
}

#[derive(Default)]
pub struct PluginSurfaceJob {
    agent_deck: corvid_agent_deck::desktop::Job,
}

impl PluginSurfaceJob {
    pub fn open_or_show(
        &mut self,
        plugin_id: &str,
        settings: ExtensionHostSettings,
        endpoint: ControlEndpoint,
        host: String,
        focus: mpsc::Sender<FocusRequest>,
    ) -> Result<()> {
        if plugin_id != AGENT_DECK_PLUGIN_ID {
            bail!("plugin surface '{plugin_id}' is not supported yet");
        }
        if self.agent_deck.tasks.is_empty() {
            self.agent_deck.spawn(settings.0, endpoint, host, focus);
        } else {
            self.agent_deck.show();
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.agent_deck.tasks.is_empty()
    }

    pub async fn join_next(&mut self) -> Option<Result<()>> {
        match self.agent_deck.tasks.join_next().await {
            Some(Ok(result)) => Some(result),
            Some(Err(_)) => Some(Err(anyhow::anyhow!("Plugin surface stopped unexpectedly."))),
            None => None,
        }
    }

    pub async fn close(&mut self) {
        self.agent_deck.close().await;
    }
}

#[cfg(test)]
mod tests {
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
