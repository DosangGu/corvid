use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::manifest::{MAX_PLUGINS, PluginEntrypoint, PluginManifest, PluginTrust};

pub const ENV_PLUGINS_DIR: &str = "CORVID_PLUGINS_DIR";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredPlugin {
    pub manifest: PluginManifest,
    pub root_dir: PathBuf,
    pub executable: Option<PathBuf>,
}

pub fn primary_user_plugins_dir() -> Result<PathBuf> {
    if let Some(override_dir) = std::env::var_os(ENV_PLUGINS_DIR).filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(override_dir));
    }
    #[cfg(windows)]
    {
        let appdata = std::env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .context("APPDATA is not set")?;
        Ok(PathBuf::from(appdata).join("corvid").join("plugins"))
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            return Ok(PathBuf::from(xdg).join("corvid").join("plugins"));
        }
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .context("HOME is not set")?;
        Ok(PathBuf::from(home)
            .join(".config")
            .join("corvid")
            .join("plugins"))
    }
}

pub fn default_plugin_dirs(current_exe: Option<&Path>) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut bundled = Vec::new();
    if let Some(exe_dir) = current_exe.and_then(Path::parent) {
        bundled.push(exe_dir.join("plugins"));
        if let Some(contents) = exe_dir.parent() {
            bundled.push(contents.join("Resources").join("plugins"));
        }
    }

    let mut user = Vec::new();
    if let Ok(primary) = primary_user_plugins_dir() {
        user.push(primary);
    }

    (bundled, user)
}

pub fn discover_in_dirs(bundled_dirs: &[PathBuf], user_dirs: &[PathBuf]) -> Vec<DiscoveredPlugin> {
    let mut seen_ids = BTreeSet::new();
    let mut discovered = Vec::new();

    for dir in bundled_dirs {
        scan_root(dir, PluginTrust::Bundled, &mut seen_ids, &mut discovered);
    }
    for dir in user_dirs {
        scan_root(dir, PluginTrust::User, &mut seen_ids, &mut discovered);
    }

    discovered
}

fn scan_root(
    root: &Path,
    trust: PluginTrust,
    seen_ids: &mut BTreeSet<String>,
    out: &mut Vec<DiscoveredPlugin>,
) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut subdirs: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    subdirs.sort();

    for plugin_dir in subdirs {
        if out.len() >= MAX_PLUGINS {
            break;
        }
        let manifest_path = plugin_dir.join("plugin.json");
        let Ok(manifest) = PluginManifest::load_from_file(&manifest_path, trust) else {
            continue;
        };
        if !seen_ids.insert(manifest.id.clone()) {
            continue;
        }
        let executable = resolve_executable(&plugin_dir, &manifest.entrypoint);
        out.push(DiscoveredPlugin {
            manifest,
            root_dir: plugin_dir,
            executable,
        });
    }
}

fn resolve_executable(root_dir: &Path, entrypoint: &PluginEntrypoint) -> Option<PathBuf> {
    let relative = if cfg!(windows) {
        entrypoint.windows.as_deref()
    } else if cfg!(target_os = "macos") {
        entrypoint
            .macos_app
            .as_deref()
            .or(entrypoint.unix.as_deref())
    } else {
        entrypoint.unix.as_deref()
    }?;
    let candidate = root_dir.join(relative);
    candidate.is_file().then_some(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::tests::sample_agent_deck_json;

    #[test]
    fn bundled_plugins_cannot_be_shadowed_by_user_plugins() {
        let bundled_root = tempfile::tempdir().unwrap();
        let user_root = tempfile::tempdir().unwrap();

        let bundled_plugin = bundled_root.path().join("agent-deck");
        std::fs::create_dir_all(&bundled_plugin).unwrap();
        std::fs::write(bundled_plugin.join("plugin.json"), sample_agent_deck_json()).unwrap();

        let user_shadow = user_root.path().join("agent-deck");
        std::fs::create_dir_all(&user_shadow).unwrap();
        std::fs::write(
            user_shadow.join("plugin.json"),
            sample_agent_deck_json().replace(r#""name": "Agent Deck""#, r#""name": "Shadow""#),
        )
        .unwrap();

        let user_extra = user_root.path().join("extra");
        std::fs::create_dir_all(&user_extra).unwrap();
        std::fs::write(
            user_extra.join("plugin.json"),
            sample_agent_deck_json()
                .replace("corvid.agent-deck", "community.extra")
                .replace(r#""name": "Agent Deck""#, r#""name": "Extra Plugin""#),
        )
        .unwrap();

        let found = discover_in_dirs(
            &[bundled_root.path().to_path_buf()],
            &[user_root.path().to_path_buf()],
        );
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].manifest.id, "corvid.agent-deck");
        assert_eq!(found[0].manifest.name, "Agent Deck");
        assert_eq!(found[0].manifest.trust, PluginTrust::Bundled);
        assert_eq!(found[1].manifest.id, "community.extra");
        assert_eq!(found[1].manifest.trust, PluginTrust::User);
    }
}
