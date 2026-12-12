use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use corvid_sandbox::{SandboxFallback, SandboxPolicy, SandboxProfile};

use super::CrashState;
use super::MAX_CONSECUTIVE_CRASHES;
use super::fingerprint::{ExecutableFingerprint, executable_fingerprint};
use crate::discovery::DiscoveredPlugin;
use crate::host::ExtensionRegistry;
use crate::installer::MAX_PLUGIN_ARCHIVE_BYTES;
use crate::manifest::{
    PluginScope, PluginTrust, SandboxConfig, SandboxProfile as ManifestSandboxProfile,
};
use crate::permissions::PluginPermission;

pub use crate::env::{
    ENV_EXTENSION_RUNTIME_DIR, ENV_HUB_RUNTIME_DIR, ENV_PLUGIN_AUTH_TOKEN, ENV_PLUGIN_DATA_DIR,
    ENV_PLUGIN_ID, ENV_PLUGIN_VERSION,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SpawnedMeta {
    pub(super) version: String,
    pub(super) executable: PathBuf,
    pub(super) args: Vec<String>,
    pub(super) permissions: BTreeSet<PluginPermission>,
    pub(super) provides: BTreeSet<String>,
    pub(super) requires: BTreeSet<String>,
    pub(super) sandbox: SandboxConfig,
    pub(super) effective_profile: ManifestSandboxProfile,
    pub(super) fingerprint: Option<ExecutableFingerprint>,
}

impl SpawnedMeta {
    pub(super) fn capture(plugin: &DiscoveredPlugin, executable: &Path) -> Self {
        Self {
            version: plugin.manifest.version.clone(),
            executable: executable.to_path_buf(),
            args: plugin.manifest.entrypoint.args.clone(),
            permissions: plugin.manifest.permissions.clone(),
            provides: plugin.manifest.provides.clone(),
            requires: plugin.manifest.requires.clone(),
            sandbox: plugin.manifest.sandbox.clone(),
            effective_profile: plugin.manifest.effective_sandbox_profile(),
            fingerprint: executable_fingerprint(executable, MAX_PLUGIN_ARCHIVE_BYTES as u64),
        }
    }
}

pub(super) fn build_sandbox_policy(
    plugin: &DiscoveredPlugin,
    executable: &Path,
    profile: SandboxProfile,
    extension_runtime_dir: &Path,
    plugin_data_dir: PathBuf,
    env: Vec<(String, String)>,
) -> SandboxPolicy {
    let extra_rw_dirs = Vec::new();
    let mut extra_ro_dirs = if plugin.manifest.id == crate::AI_AGENTS_PLUGIN_ID {
        ai_agents_extra_ro_dirs()
    } else {
        Vec::new()
    };
    if let Some(app_bundle) = macos_app_bundle_dir(executable)
        && !extra_ro_dirs.contains(&app_bundle)
    {
        extra_ro_dirs.push(app_bundle);
    }

    let fallback = match plugin.manifest.trust {
        PluginTrust::Bundled => SandboxFallback::EnforceOrDegrade,
        PluginTrust::User => SandboxFallback::FailClosed,
    };
    let install_dir = if !plugin.root_dir.as_os_str().is_empty() {
        plugin.root_dir.clone()
    } else {
        executable
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf()
    };
    SandboxPolicy {
        plugin_id: plugin.manifest.id.clone(),
        profile,
        fallback,
        executable_path: executable.to_path_buf(),
        args: plugin.manifest.entrypoint.args.clone(),
        current_dir: (!plugin.root_dir.as_os_str().is_empty()).then(|| plugin.root_dir.clone()),
        install_dir,
        runtime_dir: extension_runtime_dir.to_path_buf(),
        plugin_data_dir,
        extra_ro_dirs,
        extra_rw_dirs,
        env,
    }
}

pub(super) fn effective_dependency_plan(
    scope_filter: Option<PluginScope>,
    crash_states: &HashMap<String, CrashState>,
    registry: &ExtensionRegistry,
) -> (Vec<String>, HashMap<String, String>) {
    let plan = registry.startup_order_for_scope(scope_filter);
    let mut blocked_map: HashMap<String, String> = plan.blocked.into_iter().collect();
    let mut ordered = plan.ordered_plugin_ids;

    let mut healthy_providers: HashMap<String, String> = HashMap::new();
    for id in &ordered {
        if crash_states
            .get(id)
            .is_some_and(|s| s.consecutive_crashes >= MAX_CONSECUTIVE_CRASHES)
        {
            continue;
        }
        if let Some(plugin) = registry.plugins().iter().find(|p| p.manifest.id == *id)
            && plugin
                .manifest
                .permissions
                .contains(&PluginPermission::ServiceProvide)
        {
            for svc in &plugin.manifest.provides {
                healthy_providers
                    .entry(svc.clone())
                    .or_insert_with(|| id.clone());
            }
        }
    }

    let mut newly_blocked_ids = HashSet::new();
    let mut filtered_ordered = Vec::with_capacity(ordered.len());
    for id in ordered.drain(..) {
        if let Some(plugin) = registry.plugins().iter().find(|p| p.manifest.id == id) {
            let paused_dep = plugin.manifest.requires.iter().find_map(|req| {
                if healthy_providers.contains_key(req) {
                    None
                } else {
                    Some(req.clone())
                }
            });
            if let Some(missing_svc) = paused_dep {
                for svc in &plugin.manifest.provides {
                    if healthy_providers.get(svc) == Some(&id) {
                        healthy_providers.remove(svc);
                    }
                }
                blocked_map.insert(
                    id.clone(),
                    format!("required provider for '{missing_svc}' is paused after crashes"),
                );
                newly_blocked_ids.insert(id);
                continue;
            }
        }
        filtered_ordered.push(id);
    }
    let _ = newly_blocked_ids;
    (filtered_ordered, blocked_map)
}

fn ai_agents_extra_ro_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    #[cfg(windows)]
    if let Some(appdata) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
        let candidate = PathBuf::from(appdata).join("corvid").join("providers");
        if candidate.exists() {
            dirs.push(candidate);
        }
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        let candidate = PathBuf::from(xdg).join("corvid").join("providers");
        if candidate.exists() && !dirs.contains(&candidate) {
            dirs.push(candidate);
        }
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        let candidate = PathBuf::from(home)
            .join(".config")
            .join("corvid")
            .join("providers");
        if candidate.exists() && !dirs.contains(&candidate) {
            dirs.push(candidate);
        }
    }
    dirs
}

fn macos_app_bundle_dir(executable: &Path) -> Option<PathBuf> {
    let macos_dir = executable.parent()?;
    if macos_dir.file_name() != Some(std::ffi::OsStr::new("MacOS")) {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name() != Some(std::ffi::OsStr::new("Contents")) {
        return None;
    }
    let app_dir = contents_dir.parent()?;
    (app_dir.extension() == Some(std::ffi::OsStr::new("app"))).then(|| app_dir.to_path_buf())
}
