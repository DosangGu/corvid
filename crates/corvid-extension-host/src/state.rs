use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

pub const STATE_SCHEMA_VERSION: u32 = 1;
const STATE_FILE_NAME: &str = "state.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginStoreState {
    pub schema_version: u32,
    #[serde(default)]
    pub disabled: BTreeSet<String>,
}

impl Default for PluginStoreState {
    fn default() -> Self {
        Self {
            schema_version: STATE_SCHEMA_VERSION,
            disabled: BTreeSet::new(),
        }
    }
}

impl PluginStoreState {
    pub fn state_path(user_plugins_dir: &Path) -> PathBuf {
        user_plugins_dir.join(STATE_FILE_NAME)
    }

    pub fn load(user_plugins_dir: &Path) -> Result<Self> {
        let path = Self::state_path(user_plugins_dir);
        if !path.try_exists()? {
            return Ok(Self::default());
        }
        let bytes = fs::read(&path)
            .with_context(|| format!("failed to read plugin state {}", path.display()))?;
        let state: Self = serde_json::from_slice(&bytes)
            .with_context(|| format!("invalid plugin state JSON in {}", path.display()))?;
        ensure!(
            state.schema_version == STATE_SCHEMA_VERSION,
            "unsupported plugin state schema_version {}",
            state.schema_version
        );
        Ok(state)
    }

    pub fn save(&self, user_plugins_dir: &Path) -> Result<()> {
        fs::create_dir_all(user_plugins_dir).with_context(|| {
            format!(
                "failed to create plugins directory {}",
                user_plugins_dir.display()
            )
        })?;
        let path = Self::state_path(user_plugins_dir);
        let bytes = serde_json::to_vec_pretty(self)?;
        let mut temp = NamedTempFile::new_in(user_plugins_dir)?;
        use std::io::Write;
        temp.write_all(&bytes)?;
        temp.flush()?;
        temp.persist(&path)
            .map_err(|err| err.error)
            .with_context(|| format!("failed to persist plugin state {}", path.display()))?;
        Ok(())
    }

    pub fn is_enabled(&self, plugin_id: &str) -> bool {
        !self.disabled.contains(plugin_id)
    }

    pub fn set_enabled(&mut self, plugin_id: &str, enabled: bool) -> bool {
        if enabled {
            self.disabled.remove(plugin_id)
        } else {
            self.disabled.insert(plugin_id.to_owned())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_state_defaults_to_enabled_and_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = PluginStoreState::load(dir.path()).unwrap();
        assert!(state.is_enabled("community.example"));

        assert!(state.set_enabled("community.example", false));
        assert!(!state.is_enabled("community.example"));
        state.save(dir.path()).unwrap();

        let reloaded = PluginStoreState::load(dir.path()).unwrap();
        assert!(!reloaded.is_enabled("community.example"));

        let mut updated = reloaded;
        assert!(updated.set_enabled("community.example", true));
        updated.save(dir.path()).unwrap();
        let final_state = PluginStoreState::load(dir.path()).unwrap();
        assert!(final_state.is_enabled("community.example"));
    }
}
