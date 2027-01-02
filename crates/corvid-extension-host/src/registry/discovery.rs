use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::manifest::{MAX_PLUGINS, PluginEntrypoint, PluginManifest, PluginRuntime, PluginTrust};

pub const ENV_PLUGINS_DIR: &str = "CORVID_PLUGINS_DIR";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredPlugin {
    pub manifest: PluginManifest,
    pub root_dir: PathBuf,
    pub executable: Option<PathBuf>,
    pub wasm_module: Option<PathBuf>,
}

impl DiscoveredPlugin {
    /// Returns whether this plugin has a runnable native executable or WASM module.
    pub fn has_runnable_entrypoint(&self) -> bool {
        self.executable.is_some() || self.wasm_module.is_some()
    }

    /// Returns the path of the runnable artifact (native binary or `.wasm` module).
    pub fn artifact_path(&self) -> Option<&Path> {
        self.executable.as_deref().or(self.wasm_module.as_deref())
    }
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
        let mut push_unique = |candidate: PathBuf| {
            if !bundled.contains(&candidate) {
                bundled.push(candidate);
            }
        };
        push_unique(exe_dir.join("plugins"));
        if let Some(contents) = exe_dir.parent() {
            push_unique(contents.join("Resources").join("plugins"));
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
        .filter(|path| {
            std::fs::symlink_metadata(path)
                .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_dir())
        })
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
        let (executable, wasm_module) = match manifest.runtime {
            PluginRuntime::Native => (resolve_entrypoint(&plugin_dir, &manifest.entrypoint), None),
            PluginRuntime::Wasm => (
                None,
                resolve_wasm_entrypoint(&plugin_dir, &manifest.entrypoint),
            ),
        };
        out.push(DiscoveredPlugin {
            manifest,
            root_dir: plugin_dir,
            executable,
            wasm_module,
        });
    }
}

fn is_confined_file(root_dir: &Path, candidate: &Path) -> bool {
    let Ok(canonical_root) = std::fs::canonicalize(root_dir) else {
        return false;
    };
    let Ok(canonical_candidate) = std::fs::canonicalize(candidate) else {
        return false;
    };
    canonical_candidate.starts_with(&canonical_root) && canonical_candidate.is_file()
}

fn is_confined_dir(root_dir: &Path, candidate: &Path) -> bool {
    let Ok(canonical_root) = std::fs::canonicalize(root_dir) else {
        return false;
    };
    let Ok(canonical_candidate) = std::fs::canonicalize(candidate) else {
        return false;
    };
    canonical_candidate.starts_with(&canonical_root) && canonical_candidate.is_dir()
}

pub fn resolve_wasm_entrypoint(root_dir: &Path, entrypoint: &PluginEntrypoint) -> Option<PathBuf> {
    let rel = entrypoint.wasm.as_deref()?;
    if !crate::manifest::valid_relative_subpath(rel) || !rel.ends_with(".wasm") {
        return None;
    }
    let candidate = root_dir.join(rel);
    is_confined_file(root_dir, &candidate).then_some(candidate)
}

pub fn resolve_entrypoint(root_dir: &Path, entrypoint: &PluginEntrypoint) -> Option<PathBuf> {
    if cfg!(windows) {
        let rel = entrypoint.windows.as_deref()?;
        if !crate::manifest::valid_relative_subpath(rel) {
            return None;
        }
        let candidate = root_dir.join(rel);
        return is_confined_file(root_dir, &candidate).then_some(candidate);
    }
    if cfg!(target_os = "macos") {
        if let Some(macos_app) = entrypoint.macos_app.as_deref()
            && crate::manifest::valid_relative_subpath(macos_app)
            && let Some(resolved) =
                resolve_macos_app_executable(root_dir, macos_app, entrypoint.unix.as_deref())
        {
            return Some(resolved);
        }
        let rel = entrypoint.unix.as_deref()?;
        if !crate::manifest::valid_relative_subpath(rel) {
            return None;
        }
        let candidate = root_dir.join(rel);
        return is_confined_file(root_dir, &candidate).then_some(candidate);
    }
    let rel = entrypoint.unix.as_deref()?;
    if !crate::manifest::valid_relative_subpath(rel) {
        return None;
    }
    let candidate = root_dir.join(rel);
    is_confined_file(root_dir, &candidate).then_some(candidate)
}

pub(crate) fn resolve_macos_app_executable(
    root_dir: &Path,
    macos_app: &str,
    unix_fallback: Option<&str>,
) -> Option<PathBuf> {
    if !crate::manifest::valid_relative_subpath(macos_app) {
        return None;
    }
    let candidate = root_dir.join(macos_app);
    if is_confined_file(root_dir, &candidate) {
        return Some(candidate);
    }
    if !is_confined_dir(root_dir, &candidate) {
        return None;
    }
    let macos_dir = candidate.join("Contents").join("MacOS");
    if !is_confined_dir(root_dir, &macos_dir) {
        return None;
    }
    if let Some(name) = unix_fallback
        .filter(|raw| crate::manifest::valid_relative_subpath(raw))
        .and_then(|raw| Path::new(raw).file_name())
    {
        let preferred = macos_dir.join(name);
        if is_confined_file(root_dir, &preferred) {
            return Some(preferred);
        }
    }
    let mut files = std::fs::read_dir(&macos_dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| is_confined_file(root_dir, path));
    let first = files.next()?;
    if files.next().is_none() {
        return Some(first);
    }
    None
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

    #[test]
    fn resolves_macos_app_bundle_directory_executables() {
        let root = tempfile::tempdir().unwrap();
        let macos_dir = root
            .path()
            .join("Corvid Agent Deck.app")
            .join("Contents")
            .join("MacOS");
        std::fs::create_dir_all(&macos_dir).unwrap();
        let binary = macos_dir.join("corvid-agent-deck");
        std::fs::write(&binary, b"bin").unwrap();

        assert_eq!(
            resolve_macos_app_executable(
                root.path(),
                "Corvid Agent Deck.app",
                Some("corvid-agent-deck"),
            ),
            Some(binary.clone())
        );
        assert_eq!(
            resolve_macos_app_executable(root.path(), "Corvid Agent Deck.app", None),
            Some(binary)
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_entrypoint_rejects_traversal_and_escaping_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("outside-bin");
        std::fs::write(&target, b"secret").unwrap();
        std::os::unix::fs::symlink(&target, root.path().join("escaped-bin")).unwrap();

        let escaped = PluginEntrypoint {
            unix: Some("escaped-bin".into()),
            windows: Some("escaped-bin".into()),
            macos_app: None,
            wasm: None,
            args: Vec::new(),
        };
        assert_eq!(resolve_entrypoint(root.path(), &escaped), None);

        let traversal = PluginEntrypoint {
            unix: Some("../outside-bin".into()),
            windows: Some("../outside-bin".into()),
            macos_app: None,
            wasm: None,
            args: Vec::new(),
        };
        assert_eq!(resolve_entrypoint(root.path(), &traversal), None);

        let absolute = PluginEntrypoint {
            unix: Some(target.to_string_lossy().into_owned()),
            windows: Some(target.to_string_lossy().into_owned()),
            macos_app: None,
            wasm: None,
            args: Vec::new(),
        };
        assert_eq!(resolve_entrypoint(root.path(), &absolute), None);
    }

    #[test]
    fn resolve_wasm_entrypoint_validates_extension_and_confinement() {
        let root = tempfile::tempdir().unwrap();
        let module = root.path().join("plugin.wasm");
        std::fs::write(&module, b"\0asm\x01\0\0\0").unwrap();

        let valid = PluginEntrypoint {
            wasm: Some("plugin.wasm".into()),
            ..Default::default()
        };
        assert_eq!(resolve_wasm_entrypoint(root.path(), &valid), Some(module));

        let bad_ext = PluginEntrypoint {
            wasm: Some("plugin.exe".into()),
            ..Default::default()
        };
        assert_eq!(resolve_wasm_entrypoint(root.path(), &bad_ext), None);

        let traversal = PluginEntrypoint {
            wasm: Some("../plugin.wasm".into()),
            ..Default::default()
        };
        assert_eq!(resolve_wasm_entrypoint(root.path(), &traversal), None);

        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            let target = outside.path().join("outside.wasm");
            std::fs::write(&target, b"\0asm\x01\0\0\0").unwrap();
            std::os::unix::fs::symlink(&target, root.path().join("escaped.wasm")).unwrap();
            let escaped = PluginEntrypoint {
                wasm: Some("escaped.wasm".into()),
                ..Default::default()
            };
            assert_eq!(resolve_wasm_entrypoint(root.path(), &escaped), None);
        }
    }

    #[test]
    fn default_plugin_dirs_excludes_cargo_workspace_plugins_dir() {
        let root = tempfile::tempdir().unwrap();
        let pkg_exe = root.path().join("bin/corvid");
        let (bundled, _) = default_plugin_dirs(Some(&pkg_exe));
        assert!(bundled.contains(&root.path().join("bin/plugins")));
        assert!(bundled.contains(&root.path().join("Resources/plugins")));

        let repo = root.path().join("repo");
        let dev_deps = repo.join("target/debug/deps");
        std::fs::create_dir_all(&dev_deps).unwrap();
        std::fs::write(repo.join("Cargo.toml"), "[workspace]\n").unwrap();
        std::fs::create_dir_all(repo.join("plugins")).unwrap();

        let test_exe = dev_deps.join("corvid_test-123");
        let (dev_bundled, _) = default_plugin_dirs(Some(&test_exe));
        assert!(!dev_bundled.contains(&repo.join("plugins")));
    }
}
