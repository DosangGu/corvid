use std::path::{Path, PathBuf};

use anyhow::Result;
use corvid_core::navigation::{record_recent_command, sanitize_recent_commands};
#[cfg(unix)]
use corvid_protocol::unix::RuntimeDir as Directory;
#[cfg(windows)]
use corvid_protocol::windows::StateDirectory as Directory;
use gpui::Global;
use serde::{Deserialize, Serialize};

const FILE: &str = "command_history.json";
const MAX_BYTES: u64 = 16 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct StoredCommandHistory {
    recent: Vec<String>,
}

/// Persisted MRU command-palette history shared across Desktop windows.
pub struct CommandHistory {
    path: PathBuf,
    recent: Vec<String>,
}

impl Global for CommandHistory {}

impl CommandHistory {
    pub fn load(state: &Path) -> Self {
        let path = state.join("desktop-preferences");
        let recent = Self::read(&path).unwrap_or_else(|error| {
            eprintln!("Could not read Desktop command history: {error:#}");
            Vec::new()
        });
        Self {
            path,
            recent: sanitize_recent_commands(recent),
        }
    }

    fn read(path: &Path) -> Result<Vec<String>> {
        if path.try_exists()?
            && let Some(bytes) = Directory::open(path)?.read_private_file(FILE, MAX_BYTES)?
        {
            let stored: StoredCommandHistory = serde_json::from_slice(&bytes)?;
            return Ok(stored.recent);
        }
        Ok(Vec::new())
    }

    pub fn recent(&self) -> &[String] {
        &self.recent
    }

    pub fn record(&mut self, id: &str) {
        if record_recent_command(&mut self.recent, id)
            && let Err(error) = self.save()
        {
            eprintln!("Could not save Desktop command history: {error:#}");
        }
    }

    fn save(&self) -> Result<()> {
        let directory = Directory::create_all(&self.path)?;
        let stored = StoredCommandHistory {
            recent: self.recent.clone(),
        };
        directory.replace_private_file(FILE, &serde_json::to_vec(&stored)?)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_core::navigation::MAX_RECENT_COMMANDS;

    fn private_tempdir() -> Result<tempfile::TempDir> {
        let base = std::fs::canonicalize(std::env::temp_dir())?;
        Ok(tempfile::tempdir_in(base)?)
    }

    #[test]
    fn persists_deduplicates_and_caps_recent_commands() -> Result<()> {
        let state = private_tempdir()?;
        let mut history = CommandHistory::load(state.path());
        assert!(history.recent().is_empty());

        history.record("core:settings");
        history.record("plugin:corvid.agent-deck:open_surface");
        history.record("core:settings");
        assert_eq!(
            history.recent(),
            &[
                "core:settings".to_owned(),
                "plugin:corvid.agent-deck:open_surface".to_owned()
            ]
        );

        let reopened = CommandHistory::load(state.path());
        assert_eq!(reopened.recent(), history.recent());

        let mut capped = reopened;
        for i in 0..(MAX_RECENT_COMMANDS + 10) {
            capped.record(&format!("core:cmd-{i}"));
        }
        let reloaded = CommandHistory::load(state.path());
        assert_eq!(reloaded.recent().len(), MAX_RECENT_COMMANDS);
        assert_eq!(
            reloaded.recent()[0],
            format!("core:cmd-{}", MAX_RECENT_COMMANDS + 9)
        );
        Ok(())
    }

    #[test]
    fn falls_back_to_empty_when_file_is_corrupt() -> Result<()> {
        let state = private_tempdir()?;
        let dir = state.path().join("desktop-preferences");
        let _ = Directory::create_all(&dir)?;
        std::fs::write(dir.join(FILE), b"{not valid json")?;

        let history = CommandHistory::load(state.path());
        assert!(history.recent().is_empty());
        Ok(())
    }
}
