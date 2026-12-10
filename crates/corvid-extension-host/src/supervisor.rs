use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use corvid_sandbox::{
    SandboxFallback, SandboxPolicy, SandboxProfile, SandboxStatus, SandboxedChild, spawn_sandboxed,
};
use sha2::{Digest, Sha256};

use crate::discovery::DiscoveredPlugin;
use crate::host::ExtensionRegistry;
use crate::installer::MAX_PLUGIN_ARCHIVE_BYTES;
use crate::manifest::{
    PluginKind, PluginScope, PluginTrust, SandboxConfig, SandboxProfile as ManifestSandboxProfile,
};
use crate::permissions::PluginPermission;
use crate::server::ExtensionServerHandle;

pub const ENV_PLUGIN_ID: &str = "CORVID_PLUGIN_ID";
pub const ENV_PLUGIN_VERSION: &str = "CORVID_PLUGIN_VERSION";
pub const ENV_EXTENSION_RUNTIME_DIR: &str = "CORVID_EXTENSION_RUNTIME_DIR";
pub const ENV_HUB_RUNTIME_DIR: &str = "CORVID_HUB_RUNTIME_DIR";
pub const ENV_PLUGIN_DATA_DIR: &str = "CORVID_PLUGIN_DATA_DIR";
pub const ENV_PLUGIN_AUTH_TOKEN: &str = "CORVID_PLUGIN_AUTH_TOKEN";

const MAX_CONSECUTIVE_CRASHES: u32 = 5;
const INITIAL_CRASH_BACKOFF: Duration = Duration::from_secs(1);
const MAX_CRASH_BACKOFF: Duration = Duration::from_secs(16);
const GRACE_POLL_INTERVAL: Duration = Duration::from_millis(20);
const HEALTHY_UPTIME_RESET: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutableFingerprint {
    len: u64,
    mtime_nanos: Option<u128>,
    #[cfg(unix)]
    ctime_secs: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
    #[cfg(unix)]
    inode: u64,
    sha256: Option<[u8; 32]>,
}

pub fn executable_fingerprint(path: &Path, max_hash_bytes: u64) -> Option<ExecutableFingerprint> {
    let meta = std::fs::metadata(path).ok()?;
    let len = meta.len();
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos());
    #[cfg(unix)]
    let (ctime_secs, ctime_nsec, inode) = {
        use std::os::unix::fs::MetadataExt;
        (meta.ctime(), meta.ctime_nsec(), meta.ino())
    };
    let sha256 = if meta.is_file() && len <= max_hash_bytes {
        hash_file_sha256(path).ok()
    } else {
        None
    };
    Some(ExecutableFingerprint {
        len,
        mtime_nanos,
        #[cfg(unix)]
        ctime_secs,
        #[cfg(unix)]
        ctime_nsec,
        #[cfg(unix)]
        inode,
        sha256,
    })
}

fn hash_file_sha256(path: &Path) -> std::io::Result<[u8; 32]> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 16384];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hasher.finalize().into())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SpawnedMeta {
    version: String,
    executable: PathBuf,
    args: Vec<String>,
    permissions: BTreeSet<PluginPermission>,
    provides: BTreeSet<String>,
    requires: BTreeSet<String>,
    sandbox: SandboxConfig,
    effective_profile: ManifestSandboxProfile,
    fingerprint: Option<ExecutableFingerprint>,
}

impl SpawnedMeta {
    fn capture(plugin: &DiscoveredPlugin, executable: &Path) -> Self {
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

struct CrashState {
    consecutive_crashes: u32,
    next_retry_at: Instant,
    paused_reported: bool,
}

#[derive(Default)]
pub struct PluginSupervisor {
    children: HashMap<String, SandboxedChild>,
    sandbox_statuses: HashMap<String, SandboxStatus>,
    crash_states: HashMap<String, CrashState>,
    spawned_at: HashMap<String, Instant>,
    spawned_meta: HashMap<String, SpawnedMeta>,
    dependency_blocked_reported: HashMap<String, String>,
    extension_handle: Option<ExtensionServerHandle>,
    scope_filter: Option<PluginScope>,
    backoff_base: Option<Duration>,
    #[cfg(all(test, unix))]
    spawn_history: Vec<String>,
}

impl PluginSupervisor {
    pub fn with_scope(scope: PluginScope) -> Self {
        let mut supervisor = Self::default();
        supervisor.scope_filter = Some(scope);
        supervisor
    }

    pub fn set_extension_handle(&mut self, handle: ExtensionServerHandle) {
        self.extension_handle = Some(handle);
    }

    #[cfg(all(test, unix))]
    fn set_backoff_for_tests(&mut self, base: Duration) {
        self.backoff_base = Some(base);
    }

    fn backoff_for(&self, consecutive_crashes: u32) -> Duration {
        let base = self.backoff_base.unwrap_or(INITIAL_CRASH_BACKOFF);
        let shift = consecutive_crashes.saturating_sub(1).min(4);
        base.saturating_mul(1u32 << shift).min(MAX_CRASH_BACKOFF)
    }

    fn record_child_exit(&mut self, plugin_id: &str, status: std::process::ExitStatus) {
        let uptime = self
            .spawned_at
            .remove(plugin_id)
            .map(|started| started.elapsed());
        if !status.success() {
            let prior = if uptime.is_some_and(|d| d >= HEALTHY_UPTIME_RESET) {
                0
            } else {
                self.crash_states
                    .get(plugin_id)
                    .map_or(0, |s| s.consecutive_crashes)
            };
            let next_count = prior.saturating_add(1);
            let delay = self.backoff_for(next_count);
            self.crash_states.insert(
                plugin_id.to_owned(),
                CrashState {
                    consecutive_crashes: next_count,
                    next_retry_at: Instant::now() + delay,
                    paused_reported: false,
                },
            );
        } else {
            self.crash_states.remove(plugin_id);
        }
    }

    pub fn reap_exited(&mut self) {
        let keys: Vec<String> = self.children.keys().cloned().collect();
        for plugin_id in keys {
            let Some(child) = self.children.get_mut(&plugin_id) else {
                continue;
            };
            match child.try_wait() {
                Ok(None) => {}
                Ok(Some(status)) => {
                    self.children.remove(&plugin_id);
                    self.sandbox_statuses.remove(&plugin_id);
                    self.record_child_exit(&plugin_id, status);
                }
                Err(_) => {
                    self.children.remove(&plugin_id);
                    self.sandbox_statuses.remove(&plugin_id);
                    self.spawned_at.remove(&plugin_id);
                }
            }
        }
    }

    pub fn spawn_plugin(
        &mut self,
        plugin: &DiscoveredPlugin,
        extension_runtime_dir: &Path,
        hub_runtime_dir: Option<&Path>,
    ) -> Result<()> {
        let plugin_id = &plugin.manifest.id;
        if let Some(child) = self.children.get_mut(plugin_id) {
            match child.try_wait() {
                Ok(None) => return Ok(()),
                Ok(Some(status)) => {
                    self.children.remove(plugin_id);
                    self.sandbox_statuses.remove(plugin_id);
                    self.record_child_exit(plugin_id, status);
                }
                Err(err) => {
                    self.children.remove(plugin_id);
                    self.sandbox_statuses.remove(plugin_id);
                    self.spawned_at.remove(plugin_id);
                    return Err(err).context("checking plugin process state");
                }
            }
        }

        if let Some(state) = self.crash_states.get_mut(plugin_id) {
            if state.consecutive_crashes >= MAX_CONSECUTIVE_CRASHES {
                if !state.paused_reported {
                    state.paused_reported = true;
                    bail!(
                        "plugin '{plugin_id}' exceeded {MAX_CONSECUTIVE_CRASHES} consecutive crashes and is paused"
                    );
                }
                return Ok(());
            }
            if Instant::now() < state.next_retry_at {
                return Ok(());
            }
        }

        let executable = plugin
            .executable
            .as_ref()
            .with_context(|| format!("plugin '{plugin_id}' has no executable entrypoint"))?;

        let _ = hub_runtime_dir;
        let profile = match plugin.manifest.effective_sandbox_profile() {
            ManifestSandboxProfile::Strict => SandboxProfile::Strict,
            ManifestSandboxProfile::UiSurface => SandboxProfile::UiSurface,
        };
        if self.scope_filter == Some(PluginScope::Remote)
            && plugin.manifest.trust == PluginTrust::User
            && profile == SandboxProfile::UiSurface
        {
            bail!(
                "refusing to spawn untrusted ui-surface plugin '{plugin_id}' in remote daemon scope"
            );
        }

        // Isolate per-plugin writable data as a sibling of `extension_runtime_dir`
        // so shared socket directories never expose sibling plugins' private data.
        let plugin_data_root = extension_runtime_dir
            .parent()
            .unwrap_or(extension_runtime_dir)
            .join("plugin-data");
        let plugin_data_dir = plugin_data_root.join(&plugin.manifest.id);
        std::fs::create_dir_all(&plugin_data_dir).with_context(|| {
            format!(
                "creating plugin data directory '{}'",
                plugin_data_dir.display()
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                std::fs::set_permissions(&plugin_data_root, std::fs::Permissions::from_mode(0o700));
            let _ =
                std::fs::set_permissions(&plugin_data_dir, std::fs::Permissions::from_mode(0o700));
        }

        let mut env = vec![
            (ENV_PLUGIN_ID.to_owned(), plugin.manifest.id.clone()),
            (
                ENV_PLUGIN_VERSION.to_owned(),
                plugin.manifest.version.clone(),
            ),
            (
                ENV_EXTENSION_RUNTIME_DIR.to_owned(),
                extension_runtime_dir.to_string_lossy().into_owned(),
            ),
            (
                ENV_PLUGIN_DATA_DIR.to_owned(),
                plugin_data_dir.to_string_lossy().into_owned(),
            ),
        ];
        if let Some(ref handle) = self.extension_handle {
            let token = handle.issue_plugin_token(&plugin.manifest.id);
            env.push((ENV_PLUGIN_AUTH_TOKEN.to_owned(), token));
        }
        let extra_rw_dirs = Vec::new();
        let extra_ro_dirs = if plugin.manifest.id == crate::AI_AGENTS_PLUGIN_ID {
            ai_agents_extra_ro_dirs()
        } else {
            Vec::new()
        };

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
        let policy = SandboxPolicy {
            plugin_id: plugin.manifest.id.clone(),
            profile,
            fallback,
            executable_path: executable.clone(),
            args: plugin.manifest.entrypoint.args.clone(),
            current_dir: (!plugin.root_dir.as_os_str().is_empty()).then(|| plugin.root_dir.clone()),
            install_dir,
            runtime_dir: extension_runtime_dir.to_path_buf(),
            plugin_data_dir,
            extra_ro_dirs,
            extra_rw_dirs,
            env,
        };

        let meta = SpawnedMeta::capture(plugin, executable);
        let child =
            spawn_sandboxed(&policy).with_context(|| format!("spawning plugin '{plugin_id}'"))?;
        self.sandbox_statuses
            .insert(plugin_id.clone(), child.status().clone());
        self.children.insert(plugin_id.clone(), child);
        self.spawned_at.insert(plugin_id.clone(), Instant::now());
        self.spawned_meta.insert(plugin_id.clone(), meta);
        #[cfg(all(test, unix))]
        self.spawn_history.push(plugin_id.clone());
        Ok(())
    }

    fn effective_dependency_plan(
        &self,
        registry: &ExtensionRegistry,
    ) -> (Vec<String>, HashMap<String, String>) {
        let plan = registry.startup_order_for_scope(self.scope_filter);
        let mut blocked_map: HashMap<String, String> = plan.blocked.into_iter().collect();
        let mut ordered = plan.ordered_plugin_ids;

        let mut healthy_providers: HashMap<String, String> = HashMap::new();
        for id in &ordered {
            if self
                .crash_states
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

        // Propagate crash-paused providers in topological order.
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

    pub fn spawn_background_services(
        &mut self,
        registry: &ExtensionRegistry,
        extension_runtime_dir: &Path,
        hub_runtime_dir: Option<&Path>,
    ) -> Vec<(String, anyhow::Error)> {
        self.reap_exited();
        let mut errors = Vec::new();
        let (ordered_ids, blocked_map) = self.effective_dependency_plan(registry);

        self.dependency_blocked_reported
            .retain(|id, reason| blocked_map.get(id) == Some(reason));

        for (id, reason) in &blocked_map {
            let Some(plugin) = registry.plugins().iter().find(|p| p.manifest.id == *id) else {
                continue;
            };
            if plugin.executable.is_some()
                && plugin
                    .manifest
                    .kind
                    .contains(&PluginKind::BackgroundService)
                && self.dependency_blocked_reported.get(id) != Some(reason)
            {
                self.dependency_blocked_reported
                    .insert(id.clone(), reason.clone());
                errors.push((id.clone(), anyhow::anyhow!("{reason}")));
            }
        }

        for id in ordered_ids {
            let Some(plugin) = registry.plugins().iter().find(|p| p.manifest.id == id) else {
                continue;
            };
            if plugin.executable.is_some()
                && plugin
                    .manifest
                    .kind
                    .contains(&PluginKind::BackgroundService)
                && let Err(err) = self.spawn_plugin(plugin, extension_runtime_dir, hub_runtime_dir)
            {
                errors.push((plugin.manifest.id.clone(), err));
            }
        }
        errors
    }

    pub fn stop_plugin(&mut self, plugin_id: &str) {
        self.stop_plugin_graceful(plugin_id, Duration::ZERO);
    }

    pub fn stop_plugin_graceful(&mut self, plugin_id: &str, grace: Duration) {
        if let Some(mut child) = self.children.remove(plugin_id) {
            terminate_children(vec![&mut child], grace);
        }
        if let Some(ref handle) = self.extension_handle {
            handle.revoke_plugin_token(plugin_id);
        }
        self.sandbox_statuses.remove(plugin_id);
        self.crash_states.remove(plugin_id);
        self.spawned_at.remove(plugin_id);
        self.spawned_meta.remove(plugin_id);
    }

    pub fn changed_or_disabled_ids(&self, registry: &ExtensionRegistry) -> Vec<String> {
        let (_, blocked_map) = self.effective_dependency_plan(registry);
        let candidate_ids: BTreeSet<String> = self
            .children
            .keys()
            .chain(self.spawned_meta.keys())
            .chain(self.crash_states.keys())
            .cloned()
            .collect();
        candidate_ids
            .into_iter()
            .filter(|id| {
                if !registry.is_enabled(id) || blocked_map.contains_key(id) {
                    return true;
                }
                let Some(plugin) = registry.plugins().iter().find(|p| p.manifest.id == *id) else {
                    return true;
                };
                if !self
                    .scope_filter
                    .is_none_or(|scope| plugin.manifest.supports_scope(scope))
                {
                    return true;
                }
                let Some(exec) = plugin.executable.as_ref() else {
                    return true;
                };
                let current = SpawnedMeta::capture(plugin, exec);
                self.spawned_meta
                    .get(id)
                    .is_some_and(|spawned| spawned != &current)
            })
            .collect()
    }

    pub fn reconcile(
        &mut self,
        registry: &ExtensionRegistry,
        extension_runtime_dir: &Path,
        hub_runtime_dir: Option<&Path>,
    ) -> Vec<(String, anyhow::Error)> {
        self.reconcile_with_grace(
            registry,
            extension_runtime_dir,
            hub_runtime_dir,
            &HashSet::new(),
            Duration::ZERO,
        )
    }

    pub fn reconcile_with_grace(
        &mut self,
        registry: &ExtensionRegistry,
        extension_runtime_dir: &Path,
        hub_runtime_dir: Option<&Path>,
        grace_ids: &HashSet<String>,
        grace: Duration,
    ) -> Vec<(String, anyhow::Error)> {
        let to_stop = self.changed_or_disabled_ids(registry);
        for id in to_stop {
            let item_grace = if grace_ids.contains(&id) {
                grace
            } else {
                Duration::ZERO
            };
            self.stop_plugin_graceful(&id, item_grace);
        }
        self.spawn_background_services(registry, extension_runtime_dir, hub_runtime_dir)
    }

    pub fn sandbox_statuses(&self) -> HashMap<String, SandboxStatus> {
        self.sandbox_statuses.clone()
    }

    pub fn sandbox_status(&self, plugin_id: &str) -> Option<&SandboxStatus> {
        self.sandbox_statuses.get(plugin_id)
    }

    pub fn is_running(&mut self, plugin_id: &str) -> bool {
        let Some(child) = self.children.get_mut(plugin_id) else {
            return false;
        };
        match child.try_wait() {
            Ok(None) => true,
            Ok(Some(status)) => {
                self.children.remove(plugin_id);
                self.sandbox_statuses.remove(plugin_id);
                self.record_child_exit(plugin_id, status);
                false
            }
            Err(_) => {
                self.children.remove(plugin_id);
                self.sandbox_statuses.remove(plugin_id);
                self.spawned_at.remove(plugin_id);
                false
            }
        }
    }

    pub fn shutdown_all(&mut self) {
        self.shutdown_all_graceful(Duration::ZERO);
    }

    pub fn shutdown_all_graceful(&mut self, grace: Duration) {
        let mut children: Vec<SandboxedChild> = self
            .children
            .drain()
            .map(|(id, child)| {
                if let Some(ref handle) = self.extension_handle {
                    handle.revoke_plugin_token(&id);
                }
                child
            })
            .collect();
        self.sandbox_statuses.clear();
        self.spawned_meta.clear();
        self.crash_states.clear();
        let refs: Vec<&mut SandboxedChild> = children.iter_mut().collect();
        terminate_children(refs, grace);
    }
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

fn terminate_children(mut children: Vec<&mut SandboxedChild>, grace: Duration) {
    if children.is_empty() {
        return;
    }
    if !grace.is_zero() {
        let deadline = Instant::now() + grace;
        loop {
            children.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
            if children.is_empty() || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(GRACE_POLL_INTERVAL);
        }
    }
    for child in children {
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl Drop for PluginSupervisor {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::discovery::discover_in_dirs;

    #[test]
    fn spawns_plugin_with_env_vars_and_shuts_down() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let plugin_dir = dir.path().join("plugins").join("dummy");
        std::fs::create_dir_all(&plugin_dir).unwrap();

        let marker = dir
            .path()
            .join("plugin-data")
            .join("community.dummy")
            .join("env.txt");
        let script = plugin_dir.join("run.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '%s|%s|%s|%s\\n' \"$CORVID_PLUGIN_ID\" \"$CORVID_PLUGIN_VERSION\" \"$CORVID_EXTENSION_RUNTIME_DIR\" \"$CORVID_HUB_RUNTIME_DIR\" > \"$CORVID_PLUGIN_DATA_DIR/env.txt\"\nsleep 30\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();

        std::fs::write(
            plugin_dir.join("plugin.json"),
            r#"{
                "schema_version": 1,
                "id": "community.dummy",
                "name": "Dummy",
                "version": "0.2.0",
                "publisher": "community",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.13.0",
                "entrypoint": { "unix": "run.sh" },
                "permissions": ["read.agents"]
            }"#,
        )
        .unwrap();

        let registry = ExtensionRegistry::from_discovered(discover_in_dirs(
            &[],
            &[dir.path().join("plugins")],
        ));
        let ext_dir = dir.path().join("ext");
        let hub_dir = dir.path().join("hub");
        let mut supervisor = PluginSupervisor::default();
        let errs = supervisor.spawn_background_services(&registry, &ext_dir, Some(&hub_dir));
        assert!(errs.is_empty());
        assert!(supervisor.is_running("community.dummy"));

        for _ in 0..40 {
            if marker.is_file() && std::fs::metadata(&marker).unwrap().len() > 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let recorded = std::fs::read_to_string(&marker).unwrap();
        assert_eq!(
            recorded.trim(),
            format!("community.dummy|0.2.0|{}|", ext_dir.display())
        );

        supervisor.shutdown_all();
        assert!(!supervisor.is_running("community.dummy"));
    }

    #[test]
    fn reconcile_restarts_running_plugin_when_version_changes() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let plugin_dir = dir.path().join("plugins").join("dummy");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        let marker = dir
            .path()
            .join("plugin-data")
            .join("community.dummy")
            .join("ver.txt");
        let script = plugin_dir.join("run.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$CORVID_PLUGIN_VERSION\" > \"{}\"\nsleep 30\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();

        let manifest_v1 = r#"{
            "schema_version": 1,
            "id": "community.dummy",
            "name": "Dummy",
            "version": "0.1.0",
            "publisher": "community",
            "trust": "user",
            "kind": ["background-service"],
            "min_corvid_version": "0.14.0",
            "entrypoint": { "unix": "run.sh" },
            "permissions": ["read.agents"]
        }"#;
        std::fs::write(plugin_dir.join("plugin.json"), manifest_v1).unwrap();

        let reg_v1 = ExtensionRegistry::from_discovered(discover_in_dirs(
            &[],
            &[dir.path().join("plugins")],
        ));
        let mut supervisor = PluginSupervisor::default();
        assert!(
            supervisor
                .reconcile(&reg_v1, &dir.path().join("ext"), None)
                .is_empty()
        );
        assert!(supervisor.is_running("community.dummy"));

        // Upgrade version on disk and reconcile.
        std::fs::write(
            plugin_dir.join("plugin.json"),
            manifest_v1.replace("0.1.0", "0.2.0"),
        )
        .unwrap();
        let reg_v2 = ExtensionRegistry::from_discovered(discover_in_dirs(
            &[],
            &[dir.path().join("plugins")],
        ));
        assert!(
            supervisor
                .reconcile(&reg_v2, &dir.path().join("ext"), None)
                .is_empty()
        );
        for _ in 0..40 {
            if std::fs::read_to_string(&marker).is_ok_and(|s| s.trim() == "0.2.0") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), "0.2.0");
        supervisor.shutdown_all();
    }

    #[test]
    fn with_scope_spawns_matching_scope_and_ignores_other_scope() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let make_plugin = |folder: &str, id: &str, scope_json: &str| -> PathBuf {
            let pdir = dir.path().join("plugins").join(folder);
            std::fs::create_dir_all(&pdir).unwrap();
            let marker = dir
                .path()
                .join("plugin-data")
                .join(id)
                .join(format!("{folder}.ran.txt"));
            let script = pdir.join("run.sh");
            std::fs::write(
                &script,
                format!("#!/bin/sh\necho ok > \"{}\"\nsleep 30\n", marker.display()),
            )
            .unwrap();
            let mut perms = std::fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script, perms).unwrap();
            std::fs::write(
                pdir.join("plugin.json"),
                format!(
                    r#"{{
                        "schema_version": 1,
                        "id": "{id}",
                        "name": "{id}",
                        "version": "0.1.0",
                        "publisher": "community",
                        "trust": "user",
                        "kind": ["background-service"],
                        "scope": {scope_json},
                        "min_corvid_version": "0.14.0",
                        "entrypoint": {{ "unix": "run.sh" }},
                        "permissions": ["read.agents"]
                    }}"#
                ),
            )
            .unwrap();
            marker
        };

        let remote_marker = make_plugin("remote-svc", "community.remote", r#"["remote"]"#);
        let local_marker = make_plugin("local-svc", "community.local", r#"["local"]"#);

        let reg = ExtensionRegistry::from_discovered(discover_in_dirs(
            &[],
            &[dir.path().join("plugins")],
        ));
        let mut supervisor = PluginSupervisor::with_scope(PluginScope::Remote);
        assert!(
            supervisor
                .spawn_background_services(&reg, &dir.path().join("ext"), None)
                .is_empty()
        );
        assert!(supervisor.is_running("community.remote"));
        assert!(!supervisor.is_running("community.local"));
        for _ in 0..40 {
            if remote_marker.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(remote_marker.exists());
        assert!(!local_marker.exists());
        supervisor.shutdown_all();
    }

    #[test]
    fn reconcile_restarts_running_plugin_when_binary_changes_in_place() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let plugin_dir = dir.path().join("plugins").join("dummy");
        std::fs::create_dir_all(&plugin_dir).unwrap();

        let marker = dir
            .path()
            .join("plugin-data")
            .join("community.dummy")
            .join("marker.txt");
        let script = plugin_dir.join("run.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s|build-1\\n' \"$$\" > \"{}\"\nsleep 30\n",
                marker.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        std::fs::write(
            plugin_dir.join("plugin.json"),
            r#"{
                "schema_version": 1,
                "id": "community.dummy",
                "name": "Dummy",
                "version": "0.1.0",
                "publisher": "community",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.14.0",
                "entrypoint": { "unix": "run.sh" },
                "permissions": ["read.agents"]
            }"#,
        )
        .unwrap();

        let reg_v1 = ExtensionRegistry::from_discovered(discover_in_dirs(
            &[],
            &[dir.path().join("plugins")],
        ));
        let mut supervisor = PluginSupervisor::default();
        assert!(
            supervisor
                .reconcile(&reg_v1, &dir.path().join("ext"), None)
                .is_empty()
        );

        let mut first_pid = None;
        for _ in 0..40 {
            if let Ok(content) = std::fs::read_to_string(&marker)
                && let Some((pid_str, tag)) = content.trim().split_once('|')
                && tag == "build-1"
            {
                first_pid = pid_str.parse::<u32>().ok();
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let first_pid = first_pid.expect("initial build should write marker");

        // Replace the entrypoint in-place at the exact same path and manifest version.
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s|build-2\\n' \"$$\" > \"{}\"\nsleep 30\n",
                marker.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        let reg_v2 = ExtensionRegistry::from_discovered(discover_in_dirs(
            &[],
            &[dir.path().join("plugins")],
        ));
        assert!(
            supervisor
                .reconcile(&reg_v2, &dir.path().join("ext"), None)
                .is_empty()
        );

        let mut second_pid = None;
        for _ in 0..40 {
            if let Ok(content) = std::fs::read_to_string(&marker)
                && let Some((pid_str, tag)) = content.trim().split_once('|')
                && tag == "build-2"
            {
                second_pid = pid_str.parse::<u32>().ok();
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let second_pid = second_pid.expect("reconcile should restart with new build");
        assert_ne!(second_pid, first_pid);
        supervisor.shutdown_all();
    }

    #[test]
    fn reconcile_resets_paused_crash_state_when_binary_changes() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let plugin_dir = dir.path().join("plugins").join("crashy");
        std::fs::create_dir_all(&plugin_dir).unwrap();

        let marker = dir
            .path()
            .join("plugin-data")
            .join("community.crashy")
            .join("marker.txt");
        let script = plugin_dir.join("run.sh");
        std::fs::write(&script, "#!/bin/sh\nexit 1\n").unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        std::fs::write(
            plugin_dir.join("plugin.json"),
            r#"{
                "schema_version": 1,
                "id": "community.crashy",
                "name": "Crashy",
                "version": "0.1.0",
                "publisher": "community",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.14.0",
                "entrypoint": { "unix": "run.sh" },
                "permissions": ["read.agents"]
            }"#,
        )
        .unwrap();

        let reg = ExtensionRegistry::from_discovered(discover_in_dirs(
            &[],
            &[dir.path().join("plugins")],
        ));
        let mut supervisor = PluginSupervisor::default();
        supervisor.set_backoff_for_tests(Duration::ZERO);

        let mut paused_errors = 0;
        for _ in 0..12 {
            let errs = supervisor.spawn_background_services(&reg, &dir.path().join("ext"), None);
            paused_errors += errs.len();
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            paused_errors, 1,
            "paused plugin should report its pause error once instead of spamming"
        );
        assert!(
            supervisor
                .spawn_background_services(&reg, &dir.path().join("ext"), None)
                .is_empty()
        );

        // Replace the crashing script with a healthy one at the same path/version.
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho healthy > \"{}\"\nsleep 30\n",
                marker.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        let reg_fixed = ExtensionRegistry::from_discovered(discover_in_dirs(
            &[],
            &[dir.path().join("plugins")],
        ));
        assert!(
            supervisor
                .reconcile(&reg_fixed, &dir.path().join("ext"), None)
                .is_empty()
        );
        assert!(supervisor.is_running("community.crashy"));
        for _ in 0..40 {
            if marker.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), "healthy");
        supervisor.shutdown_all();
    }

    #[test]
    fn reconcile_restarts_running_plugin_when_permissions_change() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let plugin_dir = dir.path().join("plugins").join("perms");
        std::fs::create_dir_all(&plugin_dir).unwrap();

        let marker = dir
            .path()
            .join("plugin-data")
            .join("community.perms")
            .join("pid.txt");
        let script = plugin_dir.join("run.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"$$\" > \"{}\"\nsleep 30\n",
                marker.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        let manifest_with_perms = |perms_json: &str| {
            format!(
                r#"{{
                    "schema_version": 1,
                    "id": "community.perms",
                    "name": "Perms",
                    "version": "0.1.0",
                    "publisher": "community",
                    "trust": "user",
                    "kind": ["background-service"],
                    "min_corvid_version": "0.14.0",
                    "entrypoint": {{ "unix": "run.sh" }},
                    "permissions": {perms_json}
                }}"#
            )
        };
        std::fs::write(
            plugin_dir.join("plugin.json"),
            manifest_with_perms(r#"["read.hosts", "read.agents"]"#),
        )
        .unwrap();

        let reg_1 = ExtensionRegistry::from_discovered(discover_in_dirs(
            &[],
            &[dir.path().join("plugins")],
        ));
        let mut supervisor = PluginSupervisor::default();
        assert!(
            supervisor
                .reconcile(&reg_1, &dir.path().join("ext"), None)
                .is_empty()
        );

        let mut first_pid = None;
        for _ in 0..40 {
            if let Ok(pid) = std::fs::read_to_string(&marker)
                .unwrap_or_default()
                .trim()
                .parse::<u32>()
            {
                first_pid = Some(pid);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let first_pid = first_pid.expect("initial plugin should write pid");

        let _ = std::fs::remove_file(&marker);
        std::fs::write(
            plugin_dir.join("plugin.json"),
            manifest_with_perms(r#"["read.hosts"]"#),
        )
        .unwrap();
        let reg_2 = ExtensionRegistry::from_discovered(discover_in_dirs(
            &[],
            &[dir.path().join("plugins")],
        ));
        assert!(
            supervisor
                .reconcile(&reg_2, &dir.path().join("ext"), None)
                .is_empty()
        );

        let mut second_pid = None;
        for _ in 0..40 {
            if let Ok(pid) = std::fs::read_to_string(&marker)
                .unwrap_or_default()
                .trim()
                .parse::<u32>()
            {
                second_pid = Some(pid);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let second_pid = second_pid.expect("reconcile should restart after permission change");
        assert_ne!(second_pid, first_pid);
        supervisor.shutdown_all();
    }

    #[test]
    fn supervisor_orders_providers_before_consumers_and_stops_blocked_dependents() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let plugins_dir = dir.path().join("plugins");
        let order_log = dir.path().join("plugin-data");

        let make_plugin = |folder: &str, id: &str, extra_json: &str| {
            let pdir = plugins_dir.join(folder);
            std::fs::create_dir_all(&pdir).unwrap();
            let script = pdir.join("run.sh");
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\necho \"{id}\" > \"{}/{id}/started.txt\"\nsleep 30\n",
                    order_log.display()
                ),
            )
            .unwrap();
            let mut perms = std::fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script, perms).unwrap();
            std::fs::write(
                pdir.join("plugin.json"),
                format!(
                    r#"{{
                        "schema_version": 1,
                        "id": "{id}",
                        "name": "{id}",
                        "version": "0.1.0",
                        "publisher": "corvid",
                        "trust": "user",
                        "kind": ["background-service"],
                        "min_corvid_version": "0.15.0",
                        "entrypoint": {{ "unix": "run.sh" }},
                        {extra_json}
                    }}"#
                ),
            )
            .unwrap();
        };

        // Alphabetically "a-consumer" comes first, but "z-provider" must be spawned first.
        make_plugin(
            "a-consumer",
            "corvid.a-consumer",
            r#""requires": ["ai.agents.v1"], "permissions": ["service.consume"]"#,
        );
        make_plugin(
            "z-provider",
            "corvid.z-provider",
            r#""provides": ["ai.agents.v1"], "permissions": ["service.provide"]"#,
        );

        let reg_both = ExtensionRegistry::from_discovered(discover_in_dirs(
            &[],
            std::slice::from_ref(&plugins_dir),
        ));
        let mut supervisor = PluginSupervisor::default();
        let errs = supervisor.reconcile(&reg_both, &dir.path().join("ext"), None);
        assert!(errs.is_empty());
        assert!(supervisor.is_running("corvid.z-provider"));
        assert!(supervisor.is_running("corvid.a-consumer"));
        assert_eq!(
            supervisor.spawn_history,
            vec![
                "corvid.z-provider".to_owned(),
                "corvid.a-consumer".to_owned()
            ]
        );

        let provider_started = order_log.join("corvid.z-provider").join("started.txt");
        let consumer_started = order_log.join("corvid.a-consumer").join("started.txt");
        for _ in 0..40 {
            if provider_started.exists() && consumer_started.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(
            std::fs::read_to_string(&provider_started).unwrap().trim(),
            "corvid.z-provider"
        );
        assert_eq!(
            std::fs::read_to_string(&consumer_started).unwrap().trim(),
            "corvid.a-consumer"
        );

        // Disable provider -> consumer is stopped and blocked once without spamming on repeat reconcile.
        let reg_disabled = ExtensionRegistry::from_discovered_with_disabled(
            discover_in_dirs(&[], std::slice::from_ref(&plugins_dir)),
            BTreeSet::from(["corvid.z-provider".to_owned()]),
        );
        let errs_once = supervisor.reconcile(&reg_disabled, &dir.path().join("ext"), None);
        assert_eq!(errs_once.len(), 1);
        assert_eq!(errs_once[0].0, "corvid.a-consumer");
        assert!(!supervisor.is_running("corvid.z-provider"));
        assert!(!supervisor.is_running("corvid.a-consumer"));

        let errs_repeat = supervisor.reconcile(&reg_disabled, &dir.path().join("ext"), None);
        assert!(errs_repeat.is_empty());

        // Re-enable provider -> both start again.
        let errs_re_enabled = supervisor.reconcile(&reg_both, &dir.path().join("ext"), None);
        assert!(errs_re_enabled.is_empty());
        assert!(supervisor.is_running("corvid.z-provider"));
        assert!(supervisor.is_running("corvid.a-consumer"));
        supervisor.shutdown_all();
    }

    #[cfg(unix)]
    #[test]
    fn detects_sandbox_config_changes_and_resets_crash_count_after_healthy_uptime() {
        let mut supervisor = PluginSupervisor::default();
        supervisor.crash_states.insert(
            "corvid.uptime".into(),
            CrashState {
                consecutive_crashes: 4,
                next_retry_at: Instant::now(),
                paused_reported: false,
            },
        );
        supervisor.spawned_at.insert(
            "corvid.uptime".into(),
            Instant::now() - HEALTHY_UPTIME_RESET - Duration::from_secs(1),
        );
        let status = std::process::Command::new("sh")
            .args(["-c", "exit 1"])
            .status()
            .unwrap();
        supervisor.record_child_exit("corvid.uptime", status);
        assert_eq!(
            supervisor.crash_states["corvid.uptime"].consecutive_crashes,
            1
        );

        let dir = tempfile::tempdir().unwrap();
        let plugins_dir = dir.path().join("plugins");
        let pdir = plugins_dir.join("corvid.sandbox-change");
        std::fs::create_dir_all(&pdir).unwrap();
        let bin = pdir.join("run.sh");
        std::fs::write(&bin, "#!/bin/sh\nsleep 5\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(
            pdir.join("plugin.json"),
            r#"{"schema_version":1,"id":"corvid.sandbox-change","name":"Sandbox","version":"0.1.0","publisher":"corvid","trust":"user","kind":["ui-surface","background-service"],"min_corvid_version":"0.14.0","permissions":["ui.surface"],"entrypoint":{"unix":"run.sh"}}"#,
        )
        .unwrap();
        let reg1 = ExtensionRegistry::from_discovered(discover_in_dirs(
            &[],
            std::slice::from_ref(&plugins_dir),
        ));
        assert_eq!(reg1.plugins().len(), 1);
        let plugin = reg1.plugins()[0].clone();
        supervisor.spawned_meta.insert(
            "corvid.sandbox-change".into(),
            SpawnedMeta::capture(&plugin, &bin),
        );
        std::fs::write(
            pdir.join("plugin.json"),
            r#"{"schema_version":1,"id":"corvid.sandbox-change","name":"Sandbox","version":"0.1.0","publisher":"corvid","trust":"user","kind":["ui-surface","background-service"],"min_corvid_version":"0.14.0","permissions":["ui.surface"],"sandbox":{"profile":"strict"},"entrypoint":{"unix":"run.sh"}}"#,
        )
        .unwrap();
        let reg2 = ExtensionRegistry::from_discovered(discover_in_dirs(
            &[],
            std::slice::from_ref(&plugins_dir),
        ));
        assert_eq!(reg2.plugins().len(), 1);
        assert!(
            supervisor
                .changed_or_disabled_ids(&reg2)
                .contains(&"corvid.sandbox-change".to_owned())
        );

        std::fs::write(
            pdir.join("plugin.json"),
            r#"{"schema_version":1,"id":"corvid.sandbox-change","name":"Sandbox","version":"0.1.0","publisher":"corvid","trust":"user","kind":["background-service"],"min_corvid_version":"0.14.0","permissions":["net.http"],"sandbox":{"allow_http_domains":["a.example.com"]},"entrypoint":{"unix":"run.sh"}}"#,
        )
        .unwrap();
        let reg_net1 = ExtensionRegistry::from_discovered(discover_in_dirs(
            &[],
            std::slice::from_ref(&plugins_dir),
        ));
        assert_eq!(reg_net1.plugins().len(), 1);
        supervisor.spawned_meta.insert(
            "corvid.sandbox-change".into(),
            SpawnedMeta::capture(&reg_net1.plugins()[0], &bin),
        );
        std::fs::write(
            pdir.join("plugin.json"),
            r#"{"schema_version":1,"id":"corvid.sandbox-change","name":"Sandbox","version":"0.1.0","publisher":"corvid","trust":"user","kind":["background-service"],"min_corvid_version":"0.14.0","permissions":["net.http"],"sandbox":{"allow_http_domains":["b.example.com"]},"entrypoint":{"unix":"run.sh"}}"#,
        )
        .unwrap();
        let reg_net2 = ExtensionRegistry::from_discovered(discover_in_dirs(
            &[],
            std::slice::from_ref(&plugins_dir),
        ));
        assert_eq!(reg_net2.plugins().len(), 1);
        assert!(
            supervisor
                .changed_or_disabled_ids(&reg_net2)
                .contains(&"corvid.sandbox-change".to_owned())
        );
    }
}
