use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

use crate::discovery::DiscoveredPlugin;
use crate::host::ExtensionRegistry;
use crate::installer::MAX_PLUGIN_ARCHIVE_BYTES;
use crate::manifest::{PluginKind, PluginScope};

pub const ENV_PLUGIN_ID: &str = "CORVID_PLUGIN_ID";
pub const ENV_PLUGIN_VERSION: &str = "CORVID_PLUGIN_VERSION";
pub const ENV_EXTENSION_RUNTIME_DIR: &str = "CORVID_EXTENSION_RUNTIME_DIR";
pub const ENV_HUB_RUNTIME_DIR: &str = "CORVID_HUB_RUNTIME_DIR";

const MAX_CONSECUTIVE_CRASHES: u32 = 5;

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
    fingerprint: Option<ExecutableFingerprint>,
}

impl SpawnedMeta {
    fn capture(plugin: &DiscoveredPlugin, executable: &Path) -> Self {
        Self {
            version: plugin.manifest.version.clone(),
            executable: executable.to_path_buf(),
            args: plugin.manifest.entrypoint.args.clone(),
            fingerprint: executable_fingerprint(executable, MAX_PLUGIN_ARCHIVE_BYTES as u64),
        }
    }
}

#[derive(Default)]
pub struct PluginSupervisor {
    children: HashMap<String, Child>,
    crash_counts: HashMap<String, u32>,
    spawned_meta: HashMap<String, SpawnedMeta>,
    scope_filter: Option<PluginScope>,
}

impl PluginSupervisor {
    pub fn with_scope(scope: PluginScope) -> Self {
        let mut supervisor = Self::default();
        supervisor.scope_filter = Some(scope);
        supervisor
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
                    if !status.success() {
                        let count = self.crash_counts.entry(plugin_id.clone()).or_insert(0);
                        *count = count.saturating_add(1);
                    } else {
                        self.crash_counts.remove(plugin_id);
                    }
                }
                Err(err) => {
                    self.children.remove(plugin_id);
                    return Err(err).context("checking plugin process state");
                }
            }
        }

        if self.crash_counts.get(plugin_id).copied().unwrap_or(0) >= MAX_CONSECUTIVE_CRASHES {
            bail!(
                "plugin '{plugin_id}' exceeded {MAX_CONSECUTIVE_CRASHES} consecutive crashes and is paused"
            );
        }

        let executable = plugin
            .executable
            .as_ref()
            .with_context(|| format!("plugin '{plugin_id}' has no executable entrypoint"))?;

        let mut command = Command::new(executable);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        if !plugin.root_dir.as_os_str().is_empty() {
            command.current_dir(&plugin.root_dir);
        }
        command
            .args(&plugin.manifest.entrypoint.args)
            .env(ENV_PLUGIN_ID, &plugin.manifest.id)
            .env(ENV_PLUGIN_VERSION, &plugin.manifest.version)
            .env(ENV_EXTENSION_RUNTIME_DIR, extension_runtime_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        if let Some(hub_dir) = hub_runtime_dir {
            command.env(ENV_HUB_RUNTIME_DIR, hub_dir);
        }

        let meta = SpawnedMeta::capture(plugin, executable);
        let child = command
            .spawn()
            .with_context(|| format!("spawning plugin '{plugin_id}'"))?;
        self.children.insert(plugin_id.clone(), child);
        self.spawned_meta.insert(plugin_id.clone(), meta);
        Ok(())
    }

    pub fn spawn_background_services(
        &mut self,
        registry: &ExtensionRegistry,
        extension_runtime_dir: &Path,
        hub_runtime_dir: Option<&Path>,
    ) -> Vec<(String, anyhow::Error)> {
        let mut errors = Vec::new();
        for plugin in registry.plugins() {
            if registry.is_enabled(&plugin.manifest.id)
                && self
                    .scope_filter
                    .is_none_or(|scope| plugin.manifest.supports_scope(scope))
                && plugin.executable.is_some()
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
        if let Some(mut child) = self.children.remove(plugin_id) {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.crash_counts.remove(plugin_id);
        self.spawned_meta.remove(plugin_id);
    }

    pub fn reconcile(
        &mut self,
        registry: &ExtensionRegistry,
        extension_runtime_dir: &Path,
        hub_runtime_dir: Option<&Path>,
    ) -> Vec<(String, anyhow::Error)> {
        let to_stop: Vec<String> = self
            .children
            .keys()
            .filter(|id| {
                if !registry.is_enabled(id) {
                    return true;
                }
                let Some(plugin) = registry.plugins().iter().find(|p| p.manifest.id == **id) else {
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
                    .get(*id)
                    .is_some_and(|spawned| spawned != &current)
            })
            .cloned()
            .collect();
        for id in to_stop {
            self.stop_plugin(&id);
        }
        self.spawn_background_services(registry, extension_runtime_dir, hub_runtime_dir)
    }

    pub fn is_running(&mut self, plugin_id: &str) -> bool {
        let Some(child) = self.children.get_mut(plugin_id) else {
            return false;
        };
        match child.try_wait() {
            Ok(None) => true,
            _ => {
                self.children.remove(plugin_id);
                self.spawned_meta.remove(plugin_id);
                false
            }
        }
    }

    pub fn shutdown_all(&mut self) {
        for (_, mut child) in self.children.drain() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.spawned_meta.clear();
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

        let marker = plugin_dir.join("env.txt");
        let script = plugin_dir.join("run.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s|%s|%s|%s\\n' \"$CORVID_PLUGIN_ID\" \"$CORVID_PLUGIN_VERSION\" \"$CORVID_EXTENSION_RUNTIME_DIR\" \"$CORVID_HUB_RUNTIME_DIR\" > \"{}\"\nsleep 30\n",
                marker.display()
            ),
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
            format!(
                "community.dummy|0.2.0|{}|{}",
                ext_dir.display(),
                hub_dir.display()
            )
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
        let marker = plugin_dir.join("ver.txt");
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
            let marker = pdir.join("ran.txt");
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

        let marker = plugin_dir.join("marker.txt");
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
}
