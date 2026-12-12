use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use corvid_async::mpsc;
use corvid_client::ControlEndpoint;
use uuid::Uuid;

pub use crate::builtin::{
    AGENT_DECK_OPEN_ACTION, AGENT_DECK_PLUGIN_ID, AGENT_DECK_TOOLBAR_ITEM_ID,
    builtin_agent_deck_manifest,
};

pub type FocusRequest = corvid_presentation::desktop_focus::FocusRequest;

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

    pub fn with_extension_runtime_dir(mut self, dir: PathBuf) -> Self {
        self.0.extension_runtime_dir = Some(dir);
        self
    }

    pub fn with_extension_auth_token(mut self, token: String) -> Self {
        self.0.extension_auth_token = Some(token);
        self
    }

    pub fn extension_runtime_dir(&self) -> Option<&Path> {
        self.0.extension_runtime_dir.as_deref()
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
