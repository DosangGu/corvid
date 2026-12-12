use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use corvid_extension_host::{
    BlockingRunner, DEFAULT_GRACEFUL_STOP_TIMEOUT, DEFAULT_RECONCILE_INTERVAL, ExtensionHostEvent,
    ExtensionHostMediator, ExtensionRegistry, ExtensionServer, PluginPermission, PluginScope,
    PluginSupervisor, ReconcileMode, default_plugin_dirs, primary_user_plugins_dir,
    retire_and_shutdown, run_reconcile_loop, store_fingerprint,
};
use corvid_hub::{HubHandle, HubServer, UnavailableActions, extract_host_snapshot_from_entities};
use corvid_protocol::wire::{
    ScmPrQueryRequest, ScmPrQueryResponse, WorkspaceGitQueryRequest, WorkspaceGitQueryResponse,
    WorkspaceListDirRequest, WorkspaceListDirResponse, WorkspaceReadFileRequest,
    WorkspaceReadFileResponse,
};
use corvid_protocol::{COMMAND_TIMEOUT, ProtocolFault};
use uuid::Uuid;

use crate::runtime::identity::Identity;
use crate::sync::metadata::MetadataView;
use crate::workspaces::Workspaces;

pub(crate) struct DaemonPlugins {
    stop_tx: async_channel::Sender<()>,
    hub_stop: async_channel::Sender<()>,
    ext_stop: async_channel::Sender<()>,
    tasks: Vec<compio::runtime::JoinHandle<()>>,
}

impl DaemonPlugins {
    pub(crate) async fn start(
        runtime_path: &Path,
        state_path: &Path,
        identity: &Identity,
        metadata: MetadataView,
        workspaces: Arc<Workspaces>,
    ) -> Option<Self> {
        let current_exe = std::env::current_exe().ok();
        let (bundled_dirs, user_dirs) = default_plugin_dirs(current_exe.as_deref());
        let user_dir = primary_user_plugins_dir().ok();
        match Self::start_with_dirs_and_exe(
            runtime_path,
            state_path,
            identity,
            metadata,
            workspaces,
            bundled_dirs,
            user_dirs,
            user_dir,
            DEFAULT_RECONCILE_INTERVAL,
            current_exe,
        )
        .await
        {
            Ok(plugins) => Some(plugins),
            Err(error) => {
                eprintln!("corvidd: remote plugin runtime unavailable: {error:#}");
                None
            }
        }
    }

    #[cfg(all(test, unix))]
    #[expect(clippy::too_many_arguments)]
    pub(crate) async fn start_with_dirs(
        runtime_path: &Path,
        state_path: &Path,
        identity: &Identity,
        metadata: MetadataView,
        workspaces: Arc<Workspaces>,
        bundled_dirs: Vec<PathBuf>,
        user_dirs: Vec<PathBuf>,
        user_dir: Option<PathBuf>,
        reconcile_interval: Duration,
    ) -> Result<Self> {
        Self::start_with_dirs_and_exe(
            runtime_path,
            state_path,
            identity,
            metadata,
            workspaces,
            bundled_dirs,
            user_dirs,
            user_dir,
            reconcile_interval,
            None,
        )
        .await
    }

    #[expect(clippy::too_many_arguments)]
    async fn start_with_dirs_and_exe(
        runtime_path: &Path,
        state_path: &Path,
        identity: &Identity,
        metadata: MetadataView,
        workspaces: Arc<Workspaces>,
        bundled_dirs: Vec<PathBuf>,
        user_dirs: Vec<PathBuf>,
        user_dir: Option<PathBuf>,
        reconcile_interval: Duration,
        seed_builtin_exe: Option<PathBuf>,
    ) -> Result<Self> {
        let host_id = Uuid::parse_str(&identity.host_id).context("parsing daemon host_id")?;
        let epoch = Uuid::parse_str(&identity.epoch).context("parsing daemon epoch")?;

        let hub_runtime_dir = runtime_path.join("hub");
        let ext_runtime_dir = runtime_path.join("ext");

        let current_registry = if let Some(exe) = seed_builtin_exe.as_deref() {
            ExtensionRegistry::discover_for_scope(Some(exe), PluginScope::Remote)
        } else {
            ExtensionRegistry::discover_in_dirs_for_scope(
                &bundled_dirs,
                &user_dirs,
                user_dir.as_deref(),
                PluginScope::Remote,
            )
        };
        workspaces.set_agent_launcher_enabled(has_agent_launcher(&current_registry));

        let (hub_server, hub_handle) = HubServer::new(
            &hub_runtime_dir,
            host_id,
            epoch,
            Arc::new(UnavailableActions),
        )?;
        let storage_dir = state_path.join("plugin-storage");
        let (ext_server, ext_handle, ext_events) = ExtensionServer::new_with_storage_dir(
            &ext_runtime_dir,
            &storage_dir,
            current_registry.clone(),
            host_id,
            epoch,
        )?;
        ext_handle.set_mediator(Arc::new(DaemonMediator { metadata }));
        ext_handle.set_hub(hub_handle.clone(), Arc::new(UnavailableActions));

        let (hub_stop, hub_stop_rx) = async_channel::bounded(1);
        let (hub_ready_tx, hub_ready_rx) = async_channel::bounded(1);
        let hub_task = compio::runtime::spawn(async move {
            if let Err(error) = hub_server.run(hub_stop_rx, Some(hub_ready_tx)).await {
                eprintln!("corvidd: Hub server stopped: {error:#}");
            }
        });

        let (ext_stop, ext_stop_rx) = async_channel::bounded(1);
        let (ext_ready_tx, ext_ready_rx) = async_channel::bounded(1);
        let ext_task = compio::runtime::spawn(async move {
            if let Err(error) = ext_server.run(ext_stop_rx, Some(ext_ready_tx)).await {
                eprintln!("corvidd: Extension server stopped: {error:#}");
            }
        });

        let ready_result = crate::runtime::executor::time::timeout(COMMAND_TIMEOUT, async {
            hub_ready_rx
                .recv()
                .await
                .context("waiting for daemon Hub server readiness")?;
            ext_ready_rx
                .recv()
                .await
                .context("waiting for daemon Extension server readiness")?;
            Ok::<_, anyhow::Error>(())
        })
        .await;
        if let Err(error) = ready_result
            .map_err(anyhow::Error::from)
            .and_then(|res| res)
        {
            hub_stop.close();
            ext_stop.close();
            let _ = crate::runtime::executor::time::timeout(COMMAND_TIMEOUT, hub_task).await;
            let _ = crate::runtime::executor::time::timeout(COMMAND_TIMEOUT, ext_task).await;
            return Err(error);
        }

        let mut sequence_rx = workspaces.subscribe_sequence().await;
        publish_snapshot(&workspaces, &hub_handle, host_id, epoch).await;

        let (stop_tx, stop_rx) = async_channel::bounded(1);
        let ext_handle_sup = ext_handle.clone();
        let runtime_task = compio::runtime::spawn(async move {
            let mut sup = PluginSupervisor::with_scope(PluginScope::Remote);
            sup.set_extension_handle(ext_handle_sup);
            let supervisor = Arc::new(Mutex::new(sup));

            let init_supervisor = Arc::clone(&supervisor);
            let init_registry = current_registry;
            let init_ext_dir = ext_runtime_dir.clone();
            let init_bundled = bundled_dirs.clone();
            let init_user = user_dirs.clone();
            let init_state = user_dir.clone();
            let (init_errors, initial_fp) = crate::runtime::executor::blocking(move || {
                let errors = init_supervisor
                    .lock()
                    .unwrap()
                    .spawn_background_services(&init_registry, &init_ext_dir);
                let fp = store_fingerprint(&init_bundled, &init_user, init_state.as_deref());
                (errors, Some(fp))
            })
            .await
            .unwrap_or_else(|error| {
                eprintln!("corvidd: failed initial remote plugin scan: {error:#}");
                (Vec::new(), None)
            });
            for (plugin_id, error) in init_errors {
                eprintln!("corvidd: could not start remote plugin '{plugin_id}': {error:#}");
            }

            let (reconcile_stop_tx, reconcile_stop_rx) = async_channel::bounded::<()>(1);
            let workspaces_cb = Arc::clone(&workspaces);
            let reconcile_task = compio::runtime::spawn(run_reconcile_loop(
                reconcile_stop_rx,
                Arc::clone(&supervisor),
                ext_handle.clone(),
                ext_runtime_dir,
                reconcile_interval,
                DEFAULT_GRACEFUL_STOP_TIMEOUT,
                ReconcileMode::WatchStore {
                    bundled_dirs,
                    user_dirs,
                    state_dir: user_dir,
                    scope: PluginScope::Remote,
                    builtin_exe: seed_builtin_exe,
                    on_registry_change: Some(Arc::new(move |next_registry| {
                        workspaces_cb.set_agent_launcher_enabled(has_agent_launcher(next_registry));
                    })),
                    initial_fingerprint: initial_fp,
                },
                BlockingRunner::Compio,
            ));

            loop {
                corvid_async::select! {
                    _ = stop_rx.recv() => break,
                    changed = sequence_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        publish_snapshot(&workspaces, &hub_handle, host_id, epoch).await;
                    }
                    event = ext_events.recv() => {
                        match event {
                            Ok(ExtensionHostEvent::SessionRestoreRequested(req)) => {
                                let request_id = format!("plugin-restore-{}", Uuid::new_v4());
                                let restore = corvid_protocol::wire::RestoreWorkspace {
                                    workspace_id: req.workspace_id,
                                    pane_id: req.pane_id,
                                    mode: req.mode,
                                };
                                if let Err(error) = workspaces.restore_workspace(&restore, &request_id).await {
                                    eprintln!("corvidd: plugin '{}' session restore failed: {error:?}", req.plugin_id);
                                }
                            }
                            Ok(_) => {}
                            Err(_) => break,
                        }
                    }
                }
            }
            drop(reconcile_stop_tx);
            let _ = reconcile_task.await;
            let _ = crate::runtime::executor::blocking(move || {
                retire_and_shutdown(&ext_handle, &supervisor, DEFAULT_GRACEFUL_STOP_TIMEOUT);
            })
            .await;
        });

        Ok(Self {
            stop_tx,
            hub_stop,
            ext_stop,
            tasks: vec![runtime_task, hub_task, ext_task],
        })
    }

    pub(crate) async fn shutdown(self) {
        self.stop_tx.close();
        self.hub_stop.close();
        self.ext_stop.close();
        for task in self.tasks {
            let _ = crate::runtime::executor::time::timeout(COMMAND_TIMEOUT, task).await;
        }
    }
}

async fn publish_snapshot(
    workspaces: &Workspaces,
    hub_handle: &HubHandle,
    host_id: Uuid,
    epoch: Uuid,
) {
    let Ok(capture) = workspaces.snapshot(false).await else {
        return;
    };
    let Ok(snapshot) = extract_host_snapshot_from_entities(
        host_id,
        epoch,
        capture.sequence,
        capture.entities.iter().map(|entity| entity.as_ref()),
    ) else {
        return;
    };
    hub_handle.upsert_host_snapshot(host_id, host_label(), snapshot);
}

fn host_label() -> String {
    #[cfg(windows)]
    let key = "COMPUTERNAME";
    #[cfg(not(windows))]
    let key = "HOSTNAME";

    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "local".to_owned())
}

struct DaemonMediator {
    metadata: MetadataView,
}

impl ExtensionHostMediator for DaemonMediator {
    fn workspace_read_file(
        &self,
        req: WorkspaceReadFileRequest,
    ) -> Result<WorkspaceReadFileResponse, ProtocolFault> {
        let root =
            crate::workspaces::io::resolve_workspace_root(&self.metadata, &req.workspace_id)?;
        crate::workspaces::io::read_workspace_file(&root, &req)
    }

    fn workspace_list_dir(
        &self,
        req: WorkspaceListDirRequest,
    ) -> Result<WorkspaceListDirResponse, ProtocolFault> {
        let root =
            crate::workspaces::io::resolve_workspace_root(&self.metadata, &req.workspace_id)?;
        crate::workspaces::io::list_workspace_dir(&root, &req)
    }

    fn workspace_git_query(
        &self,
        req: WorkspaceGitQueryRequest,
    ) -> Result<WorkspaceGitQueryResponse, ProtocolFault> {
        let root =
            crate::workspaces::io::resolve_workspace_root(&self.metadata, &req.workspace_id)?;
        crate::workspaces::io::query_workspace_git(&root, &req)
    }

    fn scm_pr_query(&self, req: ScmPrQueryRequest) -> Result<ScmPrQueryResponse, ProtocolFault> {
        let root =
            crate::workspaces::io::resolve_workspace_root(&self.metadata, &req.workspace_id)?;
        crate::workspaces::scm_pr::query_scm_pr(&root, &req)
    }
}

fn has_agent_launcher(registry: &ExtensionRegistry) -> bool {
    registry.leader_commands().iter().any(|cmd| {
        cmd.leader_key.as_deref() == Some("a")
            && registry.has_permission(&cmd.plugin_id, PluginPermission::ActionLaunchPane)
    })
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use corvid_async::mpsc;
    use corvid_protocol::unix::RuntimeDir;

    use super::*;
    use crate::sync::metadata;
    use corvid_extension_host::PluginStoreState;

    #[compio::test]
    async fn daemon_plugins_runs_remote_only_publishes_hub_and_reconciles() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let runtime_path = dir.path().join("runtime");
        let state_path = dir.path().join("state");
        let plugins_dir = dir.path().join("plugins");
        std::fs::create_dir_all(&runtime_path)?;
        std::fs::create_dir_all(&plugins_dir)?;

        let remote_marker = runtime_path
            .join("plugin-data")
            .join("community.remote-worker")
            .join("remote-marker.txt");
        let local_marker = runtime_path
            .join("plugin-data")
            .join("community.local-only")
            .join("local-marker.txt");

        let write_plugin = |folder: &str,
                            id: &str,
                            scope_json: &str,
                            marker_name: &str|
         -> Result<()> {
            let pdir = plugins_dir.join(folder);
            std::fs::create_dir_all(&pdir)?;
            let script = pdir.join("run.sh");
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\nprintf '%s|%s|%s\\n' \"$$\" \"$CORVID_EXTENSION_RUNTIME_DIR\" \"$CORVID_HUB_RUNTIME_DIR\" > \"$CORVID_PLUGIN_DATA_DIR/{marker_name}\"\nsleep 30\n",
                ),
            )?;
            let mut perms = std::fs::metadata(&script)?.permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script, perms)?;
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
                        "permissions": ["read.hosts", "read.agents"]
                    }}"#
                ),
            )?;
            Ok(())
        };

        write_plugin(
            "remote-worker",
            "community.remote-worker",
            r#"["remote"]"#,
            "remote-marker.txt",
        )?;
        write_plugin(
            "local-only",
            "community.local-only",
            r#"["local"]"#,
            "local-marker.txt",
        )?;

        let state = RuntimeDir::create_all(&state_path)?;
        let identity = Identity::load(&state)?;
        let lock = state.lock_storage()?;
        let (metadata, updates, saver) = metadata::start(state, lock)?;
        let workspaces = Arc::new(Workspaces::new(updates));

        let plugins = DaemonPlugins::start_with_dirs(
            &runtime_path,
            &state_path,
            &identity,
            metadata,
            Arc::clone(&workspaces),
            Vec::new(),
            vec![plugins_dir.clone()],
            Some(plugins_dir.clone()),
            Duration::from_millis(80),
        )
        .await?;

        let mut initial_pid = None;
        for _ in 0..50 {
            if let Ok(content) = std::fs::read_to_string(&remote_marker)
                && let Some((pid_str, rest)) = content.trim().split_once('|')
                && let Ok(pid) = pid_str.parse::<i32>()
            {
                assert_eq!(rest, format!("{}|", runtime_path.join("ext").display()));
                initial_pid = Some(pid);
                break;
            }
            crate::runtime::executor::time::sleep(Duration::from_millis(25)).await;
        }
        let first_pid = initial_pid.expect("remote plugin should spawn");
        assert!(!local_marker.exists(), "local-only plugin must not spawn");

        let mut hub_client =
            corvid_hub::HubClient::connect(&runtime_path.join("hub"), "daemon-test").await?;
        let hosts = hub_client.list_hosts().await?;
        assert_eq!(hosts.len(), 1);
        assert_eq!(hosts[0].host_id.to_string(), identity.host_id);
        drop(hub_client);

        let mut store_state = PluginStoreState::load(&plugins_dir)?;
        store_state.set_enabled("community.remote-worker", false);
        store_state.save(&plugins_dir)?;

        let mut stopped = false;
        for _ in 0..40 {
            let alive = unsafe { nix::libc::kill(first_pid, 0) } == 0;
            if !alive {
                stopped = true;
                break;
            }
            crate::runtime::executor::time::sleep(Duration::from_millis(40)).await;
        }
        assert!(stopped, "disabled remote plugin should be stopped");

        let _ = std::fs::remove_file(&remote_marker);
        store_state.set_enabled("community.remote-worker", true);
        store_state.save(&plugins_dir)?;

        let mut second_pid = None;
        for _ in 0..40 {
            if let Ok(content) = std::fs::read_to_string(&remote_marker)
                && let Some((pid_str, _)) = content.trim().split_once('|')
                && let Ok(pid) = pid_str.parse::<i32>()
            {
                second_pid = Some(pid);
                break;
            }
            crate::runtime::executor::time::sleep(Duration::from_millis(40)).await;
        }
        let restarted_pid = second_pid.expect("re-enabled remote plugin should spawn");
        assert_ne!(restarted_pid, first_pid);

        plugins.shutdown().await;
        let alive_after_shutdown = unsafe { nix::libc::kill(restarted_pid, 0) } == 0;
        assert!(
            !alive_after_shutdown,
            "shutdown should stop running remote plugin"
        );

        let _ = mpsc::channel::<()>(1);
        workspaces.shutdown().await?;
        drop(workspaces);
        let _ = saver.finish().await;
        Ok(())
    }

    #[compio::test]
    async fn daemon_plugins_restarts_worker_when_binary_replaced_in_place() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let runtime_path = dir.path().join("runtime");
        let state_path = dir.path().join("state");
        let plugins_dir = dir.path().join("plugins");
        let plugin_dir = plugins_dir.join("remote-worker");
        std::fs::create_dir_all(&runtime_path)?;
        std::fs::create_dir_all(&plugin_dir)?;

        let marker = runtime_path
            .join("plugin-data")
            .join("community.remote-worker")
            .join("build-marker.txt");
        let script = plugin_dir.join("run.sh");
        let write_script = |build_tag: &str| -> Result<()> {
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\nprintf '%s|%s\\n' \"$$\" \"{build_tag}\" > \"{}\"\nsleep 30\n",
                    marker.display()
                ),
            )?;
            let mut perms = std::fs::metadata(&script)?.permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script, perms)?;
            Ok(())
        };

        write_script("build-1")?;
        std::fs::write(
            plugin_dir.join("plugin.json"),
            r#"{
                "schema_version": 1,
                "id": "community.remote-worker",
                "name": "Remote Worker",
                "version": "0.1.0",
                "publisher": "community",
                "trust": "user",
                "kind": ["background-service"],
                "scope": ["remote"],
                "min_corvid_version": "0.14.0",
                "entrypoint": { "unix": "run.sh" },
                "permissions": ["read.agents"]
            }"#,
        )?;

        let state = RuntimeDir::create_all(&state_path)?;
        let identity = Identity::load(&state)?;
        let lock = state.lock_storage()?;
        let (metadata, updates, saver) = metadata::start(state, lock)?;
        let workspaces = Arc::new(Workspaces::new(updates));

        let plugins = DaemonPlugins::start_with_dirs(
            &runtime_path,
            &state_path,
            &identity,
            metadata,
            Arc::clone(&workspaces),
            Vec::new(),
            vec![plugins_dir.clone()],
            Some(plugins_dir.clone()),
            Duration::from_millis(80),
        )
        .await?;

        let mut first_pid = None;
        for _ in 0..50 {
            if let Ok(content) = std::fs::read_to_string(&marker)
                && let Some((pid_str, tag)) = content.trim().split_once('|')
                && tag == "build-1"
                && let Ok(pid) = pid_str.parse::<i32>()
            {
                first_pid = Some(pid);
                break;
            }
            crate::runtime::executor::time::sleep(Duration::from_millis(25)).await;
        }
        let first_pid = first_pid.expect("initial build-1 worker should spawn");

        // Replace binary in-place at the same path and manifest version without restarting corvidd.
        write_script("build-2")?;

        let mut second_pid = None;
        for _ in 0..60 {
            if let Ok(content) = std::fs::read_to_string(&marker)
                && let Some((pid_str, tag)) = content.trim().split_once('|')
                && tag == "build-2"
                && let Ok(pid) = pid_str.parse::<i32>()
            {
                second_pid = Some(pid);
                break;
            }
            crate::runtime::executor::time::sleep(Duration::from_millis(30)).await;
        }
        let second_pid = second_pid.expect("reconcile loop should restart worker with build-2");
        assert_ne!(second_pid, first_pid);
        assert_ne!(
            unsafe { nix::libc::kill(first_pid, 0) },
            0,
            "previous build-1 worker should have been stopped"
        );

        plugins.shutdown().await;
        assert_ne!(
            unsafe { nix::libc::kill(second_pid, 0) },
            0,
            "shutdown should stop build-2 worker"
        );

        workspaces.shutdown().await?;
        drop(workspaces);
        let _ = saver.finish().await;
        Ok(())
    }
}
