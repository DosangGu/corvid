use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use corvid_sandbox::{SandboxProfile, SandboxStatus, SandboxedChild, spawn_sandboxed};

use crate::discovery::DiscoveredPlugin;
use crate::host::ExtensionRegistry;
use crate::manifest::{
    PluginKind, PluginRuntime, PluginScope, SandboxProfile as ManifestSandboxProfile,
};
use crate::server::ExtensionServerHandle;

pub mod fingerprint;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod fs_watch;
pub mod policy;
pub mod reconcile;
mod wasm_worker;

pub use fingerprint::{
    ExecutableFingerprint, FINGERPRINT_HASH_LIMIT_BYTES, PluginFingerprint, StoreFingerprint,
    executable_fingerprint, store_fingerprint,
};
pub use policy::{
    ENV_EXTENSION_RUNTIME_DIR, ENV_PLUGIN_AUTH_TOKEN, ENV_PLUGIN_DATA_DIR, ENV_PLUGIN_ID,
    ENV_PLUGIN_VERSION,
};
pub use reconcile::{
    BlockingRunner, DEFAULT_GRACEFUL_STOP_TIMEOUT, DEFAULT_RECONCILE_INTERVAL, ReconcileMode,
    reconcile_registry_update, retire_and_shutdown, run_reconcile_loop, run_watch_reconcile_loop,
};

use policy::{SpawnedMeta, build_sandbox_policy, effective_dependency_plan};

const MAX_CONSECUTIVE_CRASHES: u32 = 5;
const INITIAL_CRASH_BACKOFF: Duration = Duration::from_secs(1);
const MAX_CRASH_BACKOFF: Duration = Duration::from_secs(16);
const GRACE_POLL_INTERVAL: Duration = Duration::from_millis(20);
const HEALTHY_UPTIME_RESET: Duration = Duration::from_secs(60);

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
    wasm_worker: Option<wasm_worker::WasmWorkerHandle>,
    wasm_plugins: HashSet<String>,
    wasm_host_binary: Option<PathBuf>,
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

    pub fn has_children(&self) -> bool {
        !self.children.is_empty() || !self.wasm_plugins.is_empty()
    }

    pub fn with_wasm_host_binary(mut self, path: PathBuf) -> Self {
        self.wasm_host_binary = Some(path);
        self
    }

    pub fn wasm_worker_pid(&self) -> Option<u32> {
        self.wasm_worker
            .as_ref()
            .map(wasm_worker::WasmWorkerHandle::worker_pid)
    }

    pub fn next_retry_deadline(&self) -> Option<Instant> {
        self.crash_states
            .values()
            .filter(|state| state.consecutive_crashes < MAX_CONSECUTIVE_CRASHES)
            .map(|state| state.next_retry_at)
            .min()
    }

    pub fn with_crash_backoff(mut self, base: Duration) -> Self {
        self.backoff_base = Some(base);
        self
    }

    fn backoff_for(&self, consecutive_crashes: u32) -> Duration {
        let base = self.backoff_base.unwrap_or(INITIAL_CRASH_BACKOFF);
        let shift = consecutive_crashes.saturating_sub(1).min(4);
        base.saturating_mul(1u32 << shift).min(MAX_CRASH_BACKOFF)
    }

    fn record_child_exit(&mut self, plugin_id: &str, status: std::process::ExitStatus) {
        self.record_exit_success(plugin_id, status.success());
    }

    fn record_exit_success(&mut self, plugin_id: &str, success: bool) {
        let uptime = self
            .spawned_at
            .remove(plugin_id)
            .map(|started| started.elapsed());
        if !success {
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

        let mut worker_dead = false;
        let exited = if let Some(worker) = self.wasm_worker.as_mut() {
            let items = worker.drain_exited();
            worker_dead = worker.is_dead();
            items
        } else {
            Vec::new()
        };
        for (plugin_id, _reason, clean) in exited {
            if self.wasm_plugins.remove(&plugin_id) {
                self.record_exit_success(&plugin_id, clean);
            }
        }
        if worker_dead {
            self.wasm_worker = None;
            let orphaned: Vec<String> = self.wasm_plugins.drain().collect();
            for plugin_id in orphaned {
                self.record_exit_success(&plugin_id, false);
            }
        }
        if self.wasm_plugins.is_empty()
            && let Some(worker) = self.wasm_worker.take()
        {
            worker.shutdown(Duration::ZERO);
        }
    }

    fn spawn_wasm_plugin(
        &mut self,
        plugin: &DiscoveredPlugin,
        extension_runtime_dir: &Path,
    ) -> Result<()> {
        let plugin_id = &plugin.manifest.id;
        if self.wasm_plugins.contains(plugin_id) {
            return Ok(());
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
        let wasm_path = plugin
            .wasm_module
            .as_ref()
            .with_context(|| format!("WASM plugin '{plugin_id}' has no .wasm module"))?;

        if self.wasm_worker.is_none() {
            let binary = wasm_worker::discover_wasm_host_binary(self.wasm_host_binary.as_deref())
                .context("corvid-wasm-host binary not found")?;
            let worker = wasm_worker::WasmWorkerHandle::start(&binary, extension_runtime_dir)?;
            self.wasm_worker = Some(worker);
        }
        let auth_token = self
            .extension_handle
            .as_ref()
            .map(|handle| handle.issue_plugin_token(plugin_id));
        let requested_permissions: Vec<String> = plugin
            .manifest
            .permissions
            .iter()
            .map(|p| p.as_str().to_owned())
            .collect();

        let worker = self.wasm_worker.as_mut().expect("wasm_worker initialized");
        let load_res = worker.load_plugin(
            plugin_id,
            &plugin.manifest.version,
            auth_token,
            requested_permissions,
            wasm_path,
        );
        if let Err(err) = load_res {
            if self.wasm_plugins.is_empty()
                && let Some(worker) = self.wasm_worker.take()
            {
                worker.shutdown(Duration::ZERO);
            }
            return Err(err);
        }
        self.wasm_plugins.insert(plugin_id.clone());
        self.spawned_at.insert(plugin_id.clone(), Instant::now());
        self.spawned_meta
            .insert(plugin_id.clone(), SpawnedMeta::capture(plugin, wasm_path));
        Ok(())
    }

    pub fn spawn_plugin(
        &mut self,
        plugin: &DiscoveredPlugin,
        extension_runtime_dir: &Path,
    ) -> Result<()> {
        if plugin.manifest.runtime == PluginRuntime::Wasm {
            return self.spawn_wasm_plugin(plugin, extension_runtime_dir);
        }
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

        let profile = match plugin.manifest.effective_sandbox_profile() {
            ManifestSandboxProfile::Strict => SandboxProfile::Strict,
            ManifestSandboxProfile::OffscreenPane => SandboxProfile::OffscreenPane,
            ManifestSandboxProfile::UiSurface => SandboxProfile::UiSurface,
        };
        if self.scope_filter == Some(PluginScope::Remote)
            && matches!(
                profile,
                SandboxProfile::UiSurface | SandboxProfile::OffscreenPane
            )
        {
            bail!("refusing to spawn UI/pane plugin '{plugin_id}' in remote daemon scope");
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
        let policy = build_sandbox_policy(
            plugin,
            executable,
            profile,
            extension_runtime_dir,
            plugin_data_dir,
            env,
        );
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
        effective_dependency_plan(self.scope_filter, &self.crash_states, registry)
    }

    pub fn spawn_background_services(
        &mut self,
        registry: &ExtensionRegistry,
        extension_runtime_dir: &Path,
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
            if plugin.has_runnable_entrypoint()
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
            if plugin.has_runnable_entrypoint()
                && plugin
                    .manifest
                    .kind
                    .contains(&PluginKind::BackgroundService)
                && let Err(err) = self.spawn_plugin(plugin, extension_runtime_dir)
            {
                errors.push((plugin.manifest.id.clone(), err));
            }
        }
        errors
    }

    pub fn ensure_pane_plugin_running(
        &mut self,
        registry: &ExtensionRegistry,
        plugin_id: &str,
        extension_runtime_dir: &Path,
    ) -> Result<()> {
        self.reap_exited();
        if !registry.is_enabled(plugin_id) {
            bail!("plugin '{plugin_id}' is disabled");
        }
        let plugin = registry
            .plugins()
            .iter()
            .find(|p| p.manifest.id == plugin_id)
            .with_context(|| format!("unknown plugin '{plugin_id}'"))?;
        if !self
            .scope_filter
            .is_none_or(|scope| plugin.manifest.supports_scope(scope))
        {
            bail!("plugin '{plugin_id}' does not support this host scope");
        }
        if !plugin.manifest.kind.contains(&PluginKind::Pane) {
            bail!("plugin '{plugin_id}' does not declare kind 'pane'");
        }
        let (_, blocked_map) = self.effective_dependency_plan(registry);
        if let Some(reason) = blocked_map.get(plugin_id) {
            bail!("plugin '{plugin_id}' is blocked: {reason}");
        }
        self.spawn_plugin(plugin, extension_runtime_dir)
    }

    pub fn stop_plugin_graceful(&mut self, plugin_id: &str, grace: Duration) {
        if let Some(mut child) = self.children.remove(plugin_id) {
            terminate_children(vec![&mut child], grace);
        }
        if self.wasm_plugins.remove(plugin_id) {
            if let Some(ref worker) = self.wasm_worker {
                worker.unload_plugin(plugin_id);
            }
            if self.wasm_plugins.is_empty()
                && let Some(worker) = self.wasm_worker.take()
            {
                worker.shutdown(grace);
            }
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
            .chain(self.wasm_plugins.iter())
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
                let Some(artifact) = plugin.artifact_path() else {
                    return true;
                };
                let current = SpawnedMeta::capture(plugin, artifact);
                self.spawned_meta
                    .get(id)
                    .is_some_and(|spawned| spawned != &current)
            })
            .collect()
    }

    pub fn reconcile_with_grace(
        &mut self,
        registry: &ExtensionRegistry,
        extension_runtime_dir: &Path,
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
        self.spawn_background_services(registry, extension_runtime_dir)
    }

    pub fn sandbox_statuses(&self) -> HashMap<String, SandboxStatus> {
        self.sandbox_statuses.clone()
    }

    pub fn is_running(&mut self, plugin_id: &str) -> bool {
        if self.wasm_plugins.contains(plugin_id) {
            self.reap_exited();
            return self.wasm_plugins.contains(plugin_id);
        }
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
        let wasm_ids: Vec<String> = self.wasm_plugins.drain().collect();
        for id in wasm_ids {
            if let Some(ref handle) = self.extension_handle {
                handle.revoke_plugin_token(&id);
            }
        }
        if let Some(worker) = self.wasm_worker.take() {
            worker.shutdown(grace);
        }
        self.sandbox_statuses.clear();
        self.spawned_meta.clear();
        self.crash_states.clear();
        let refs: Vec<&mut SandboxedChild> = children.iter_mut().collect();
        terminate_children(refs, grace);
    }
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

    #[cfg(unix)]
    #[test]
    fn spawn_history_records_dependency_order() {
        let dir = tempfile::tempdir().unwrap();
        let plugins_dir = dir.path().join("plugins");
        let make_plugin = |folder: &str, id: &str, extra_json: &str| {
            let pdir = plugins_dir.join(folder);
            std::fs::create_dir_all(&pdir).unwrap();
            let bin = pdir.join("run.sh");
            std::fs::write(&bin, "#!/bin/sh\nsleep 5\n").unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::write(
                pdir.join("plugin.json"),
                format!(
                    r#"{{"schema_version":1,"id":"{id}","name":"{id}","version":"0.1.0","publisher":"corvid","trust":"user","kind":["background-service"],"min_corvid_version":"0.14.0","entrypoint":{{"unix":"run.sh"}},{extra_json}}}"#
                ),
            )
            .unwrap();
        };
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
        let reg = ExtensionRegistry::from_discovered(discover_in_dirs(
            &[],
            std::slice::from_ref(&plugins_dir),
        ));
        let mut supervisor = PluginSupervisor::default();
        let errs = supervisor.reconcile_with_grace(
            &reg,
            &dir.path().join("ext"),
            &HashSet::new(),
            Duration::ZERO,
        );
        assert!(
            errs.is_empty(),
            "unexpected reconcile errors: {:?}",
            errs.iter()
                .map(|(id, err)| format!("{id}: {err:#}"))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            supervisor.spawn_history,
            vec![
                "corvid.z-provider".to_owned(),
                "corvid.a-consumer".to_owned()
            ]
        );
        supervisor.shutdown_all();
    }
}
