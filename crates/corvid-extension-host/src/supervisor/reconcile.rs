use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::PluginSupervisor;
use super::fingerprint::{StoreFingerprint, store_fingerprint};
use crate::host::ExtensionRegistry;
use crate::manifest::PluginScope;
use crate::server::ExtensionServerHandle;

pub const DEFAULT_RECONCILE_INTERVAL: Duration = Duration::from_secs(2);
pub const DEFAULT_GRACEFUL_STOP_TIMEOUT: Duration = Duration::from_millis(200);
const RESTART_ONLY_SAFETY_INTERVAL: Duration = Duration::from_secs(30);
#[cfg(any(target_os = "linux", target_os = "macos"))]
const FS_EVENT_DEBOUNCE: Duration = Duration::from_millis(100);

#[cfg(any(target_os = "linux", target_os = "macos"))]
enum WatchWake {
    Stop,
    FsChange,
    ChildExit,
    ServerEvent,
    Timer,
}

enum RestartWake {
    Stop,
    ServerEvent,
    Timer,
}

async fn wait_optional(delay: Option<Duration>) {
    match delay {
        Some(delay) if delay.is_zero() => {}
        Some(delay) => corvid_async::time::sleep(delay).await,
        None => std::future::pending::<()>().await,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn wait_fs_change(watcher: Option<&mut super::fs_watch::StoreWatcher>) -> bool {
    match watcher {
        Some(watcher) => watcher.wait_change().await.is_ok(),
        None => std::future::pending::<bool>().await,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn wait_sigchld(enabled: bool) -> bool {
    if !enabled {
        return std::future::pending::<bool>().await;
    }
    compio::signal::unix::signal(nix::libc::SIGCHLD)
        .await
        .is_ok()
}

fn supervisor_schedule(supervisor: &Mutex<PluginSupervisor>) -> (bool, Option<Instant>) {
    let guard = supervisor.lock().expect("plugin supervisor lock");
    (guard.has_children(), guard.next_retry_deadline())
}

#[expect(clippy::too_many_arguments)]
async fn reconcile_watch_store_once(
    last_fingerprint: &mut Option<StoreFingerprint>,
    bundled_dirs: &[PathBuf],
    user_dirs: &[PathBuf],
    state_dir: Option<&Path>,
    scope: PluginScope,
    current_exe: Option<&Path>,
    on_registry_change: Option<&RegistryChangeHook>,
    supervisor: &Arc<Mutex<PluginSupervisor>>,
    handle: &ExtensionServerHandle,
    ext_runtime_dir: &Path,
    grace: Duration,
    runner: BlockingRunner,
) {
    let b = bundled_dirs.to_vec();
    let u = user_dirs.to_vec();
    let s = state_dir.map(Path::to_path_buf);
    let Some(fp) = runner
        .run(move || store_fingerprint(&b, &u, s.as_deref()))
        .await
    else {
        return;
    };
    if last_fingerprint.as_ref() != Some(&fp) {
        *last_fingerprint = Some(fp);
        let b = bundled_dirs.to_vec();
        let u = user_dirs.to_vec();
        let s = state_dir.map(Path::to_path_buf);
        let exe = current_exe.map(Path::to_path_buf);
        let Some(next_registry) = runner
            .run(move || {
                if let Some(exe) = exe.as_deref() {
                    ExtensionRegistry::discover_for_scope(Some(exe), scope)
                } else {
                    ExtensionRegistry::discover_in_dirs_for_scope(&b, &u, s.as_deref(), scope)
                }
            })
            .await
        else {
            return;
        };
        if let Some(cb) = on_registry_change {
            cb(&next_registry);
        }
        let rec_sup = Arc::clone(supervisor);
        let rec_handle = handle.clone();
        let rec_ext = ext_runtime_dir.to_path_buf();
        if let Some(errors) = runner
            .run(move || {
                reconcile_registry_update(&rec_handle, &rec_sup, next_registry, &rec_ext, grace)
            })
            .await
        {
            for (plugin_id, error) in errors {
                eprintln!("corvidd: could not reconcile plugin '{plugin_id}': {error:#}");
            }
        }
    } else {
        restart_background_services(supervisor, handle, ext_runtime_dir, runner, "corvidd").await;
    }
}

async fn restart_background_services(
    supervisor: &Arc<Mutex<PluginSupervisor>>,
    handle: &ExtensionServerHandle,
    ext_runtime_dir: &Path,
    runner: BlockingRunner,
    prefix: &str,
) {
    let sp_sup = Arc::clone(supervisor);
    let sp_reg = handle.registry_clone();
    let sp_ext = ext_runtime_dir.to_path_buf();
    if let Some(errors) = runner
        .run(move || {
            sp_sup
                .lock()
                .expect("plugin supervisor lock")
                .spawn_background_services(&sp_reg, &sp_ext)
        })
        .await
    {
        for (plugin_id, error) in errors {
            eprintln!("{prefix}: could not restart plugin '{plugin_id}': {error:#}");
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockingRunner {
    Compio,
    Inline,
}

impl BlockingRunner {
    async fn run<T: Send + 'static>(&self, work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        match self {
            Self::Compio => corvid_async::task::spawn_blocking(work).await.ok(),
            Self::Inline => Some(work()),
        }
    }
}

pub type RegistryChangeHook = Arc<dyn Fn(&ExtensionRegistry) + Send + Sync>;

pub enum ReconcileMode {
    WatchStore {
        bundled_dirs: Vec<PathBuf>,
        user_dirs: Vec<PathBuf>,
        state_dir: Option<PathBuf>,
        scope: PluginScope,
        current_exe: Option<PathBuf>,
        on_registry_change: Option<RegistryChangeHook>,
        initial_fingerprint: Option<StoreFingerprint>,
    },
    RestartOnly,
}

pub fn retire_and_shutdown(
    handle: &ExtensionServerHandle,
    supervisor: &Mutex<PluginSupervisor>,
    grace: Duration,
) {
    let notified = handle.retire_all();
    let effective_grace = if notified.is_empty() {
        Duration::ZERO
    } else {
        grace
    };
    supervisor
        .lock()
        .expect("plugin supervisor lock")
        .shutdown_all_graceful(effective_grace);
}

pub fn reconcile_registry_update(
    handle: &ExtensionServerHandle,
    supervisor: &Mutex<PluginSupervisor>,
    next_registry: ExtensionRegistry,
    ext_runtime_dir: &Path,
    grace: Duration,
) -> Vec<(String, anyhow::Error)> {
    let changed_ids = supervisor
        .lock()
        .expect("plugin supervisor lock")
        .changed_or_disabled_ids(&next_registry);
    let mut grace_ids = handle.replace_registry(next_registry.clone());
    for id in changed_ids {
        if !grace_ids.contains(&id) && handle.is_connected(&id) {
            let _ = handle.retire_plugin(&id);
            grace_ids.insert(id);
        }
    }
    supervisor
        .lock()
        .expect("plugin supervisor lock")
        .reconcile_with_grace(&next_registry, ext_runtime_dir, &grace_ids, grace)
}

#[expect(clippy::too_many_arguments)]
/// Runs the `compio`-based plugin store reconcile loop with native Unix filesystem
/// watching (`inotify`/`kqueue`) and `SIGCHLD` wakeups when available.
///
/// The returned future is not `Send` on Unix because it owns a `compio` `PollFd`.
/// Use [`run_reconcile_loop`] when spawning onto a `Send` executor such as GPUI.
pub async fn run_watch_reconcile_loop(
    stop_rx: async_channel::Receiver<()>,
    supervisor: Arc<Mutex<PluginSupervisor>>,
    handle: ExtensionServerHandle,
    ext_runtime_dir: PathBuf,
    interval: Duration,
    grace: Duration,
    mode: ReconcileMode,
    runner: BlockingRunner,
) {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if runner == BlockingRunner::Compio
        && let ReconcileMode::WatchStore {
            bundled_dirs,
            user_dirs,
            state_dir,
            scope,
            current_exe,
            on_registry_change,
            initial_fingerprint,
        } = mode
    {
        let mut last_fingerprint = if let Some(fp) = initial_fingerprint {
            Some(fp)
        } else {
            let b = bundled_dirs.clone();
            let u = user_dirs.clone();
            let s = state_dir.clone();
            runner
                .run(move || store_fingerprint(&b, &u, s.as_deref()))
                .await
        };
        let mut server_events = handle.subscribe_events();
        let mut watcher =
            super::fs_watch::StoreWatcher::new(&bundled_dirs, &user_dirs, state_dir.as_deref())
                .ok();
        let mut sigchld_failed = false;
        let mut sigchld = std::pin::pin!(wait_sigchld(false));
        let mut sigchld_armed = false;
        loop {
            let (has_children, next_retry) = supervisor_schedule(&supervisor);
            let watch_children = has_children && !sigchld_failed;
            if watch_children && !sigchld_armed {
                sigchld.set(wait_sigchld(true));
                sigchld_armed = true;
            } else if !watch_children && sigchld_armed {
                sigchld.set(wait_sigchld(false));
                sigchld_armed = false;
            }
            let delay = if watcher.is_none() {
                let retry_delay = next_retry.map(|d| d.saturating_duration_since(Instant::now()));
                Some(retry_delay.map_or(interval, |d| d.min(interval)))
            } else {
                next_retry.map(|d| d.saturating_duration_since(Instant::now()))
            };
            let wake = {
                let stop = stop_rx.recv();
                let fs_change = wait_fs_change(watcher.as_mut());
                let server_change = server_events.changed();
                let timer = wait_optional(delay);
                corvid_async::select! {
                    _ = stop => WatchWake::Stop,
                    ok = fs_change => {
                        if !ok {
                            watcher = None;
                            continue;
                        }
                        WatchWake::FsChange
                    }
                    ok = &mut sigchld, if watch_children => {
                        sigchld_armed = false;
                        if ok {
                            WatchWake::ChildExit
                        } else {
                            sigchld_failed = true;
                            continue;
                        }
                    }
                    changed = server_change => {
                        if changed.is_err() {
                            WatchWake::Stop
                        } else {
                            WatchWake::ServerEvent
                        }
                    }
                    _ = timer => WatchWake::Timer,
                }
            };
            match wake {
                WatchWake::Stop => break,
                WatchWake::FsChange => {
                    let stop = stop_rx.recv();
                    let debounce = corvid_async::time::sleep(FS_EVENT_DEBOUNCE);
                    let stopped = corvid_async::select! {
                        _ = stop => true,
                        _ = debounce => false,
                    };
                    if stopped {
                        break;
                    }
                    if let Some(watcher) = watcher.as_mut() {
                        watcher.sync_targets(&bundled_dirs, &user_dirs, state_dir.as_deref());
                    }
                    reconcile_watch_store_once(
                        &mut last_fingerprint,
                        &bundled_dirs,
                        &user_dirs,
                        state_dir.as_deref(),
                        scope,
                        current_exe.as_deref(),
                        on_registry_change.as_ref(),
                        &supervisor,
                        &handle,
                        &ext_runtime_dir,
                        grace,
                        runner,
                    )
                    .await;
                }
                WatchWake::ChildExit | WatchWake::ServerEvent => {
                    restart_background_services(
                        &supervisor,
                        &handle,
                        &ext_runtime_dir,
                        runner,
                        "corvidd",
                    )
                    .await;
                }
                WatchWake::Timer => {
                    if watcher.is_none() {
                        reconcile_watch_store_once(
                            &mut last_fingerprint,
                            &bundled_dirs,
                            &user_dirs,
                            state_dir.as_deref(),
                            scope,
                            current_exe.as_deref(),
                            on_registry_change.as_ref(),
                            &supervisor,
                            &handle,
                            &ext_runtime_dir,
                            grace,
                            runner,
                        )
                        .await;
                    } else {
                        restart_background_services(
                            &supervisor,
                            &handle,
                            &ext_runtime_dir,
                            runner,
                            "corvidd",
                        )
                        .await;
                    }
                }
            }
        }
        return;
    }

    run_reconcile_loop(
        stop_rx,
        supervisor,
        handle,
        ext_runtime_dir,
        interval,
        grace,
        mode,
        runner,
    )
    .await;
}

#[expect(clippy::too_many_arguments)]
pub async fn run_reconcile_loop(
    stop_rx: async_channel::Receiver<()>,
    supervisor: Arc<Mutex<PluginSupervisor>>,
    handle: ExtensionServerHandle,
    ext_runtime_dir: PathBuf,
    interval: Duration,
    grace: Duration,
    mode: ReconcileMode,
    runner: BlockingRunner,
) {
    let mut last_fingerprint = match &mode {
        ReconcileMode::WatchStore {
            bundled_dirs,
            user_dirs,
            state_dir,
            initial_fingerprint,
            ..
        } => {
            if let Some(fp) = initial_fingerprint.clone() {
                Some(fp)
            } else {
                let b = bundled_dirs.clone();
                let u = user_dirs.clone();
                let s = state_dir.clone();
                runner
                    .run(move || store_fingerprint(&b, &u, s.as_deref()))
                    .await
            }
        }
        ReconcileMode::RestartOnly => None,
    };

    let mut server_events = handle.subscribe_events();
    match &mode {
        ReconcileMode::WatchStore {
            bundled_dirs,
            user_dirs,
            state_dir,
            scope,
            current_exe,
            on_registry_change,
            ..
        } => loop {
            let stop = stop_rx.recv();
            let sleep = corvid_async::time::sleep(interval);
            corvid_async::select! {
                _ = stop => break,
                _ = sleep => {}
            }
            reconcile_watch_store_once(
                &mut last_fingerprint,
                bundled_dirs,
                user_dirs,
                state_dir.as_deref(),
                *scope,
                current_exe.as_deref(),
                on_registry_change.as_ref(),
                &supervisor,
                &handle,
                &ext_runtime_dir,
                grace,
                runner,
            )
            .await;
        },
        ReconcileMode::RestartOnly => loop {
            let (has_children, next_retry) = supervisor_schedule(&supervisor);
            let delay = if let Some(retry_at) = next_retry {
                Some(retry_at.saturating_duration_since(Instant::now()))
            } else if has_children {
                Some(RESTART_ONLY_SAFETY_INTERVAL)
            } else {
                None
            };
            let wake = {
                let stop = stop_rx.recv();
                let server_change = server_events.changed();
                let timer = wait_optional(delay);
                corvid_async::select! {
                    _ = stop => RestartWake::Stop,
                    changed = server_change => {
                        if changed.is_err() {
                            RestartWake::Stop
                        } else {
                            RestartWake::ServerEvent
                        }
                    }
                    _ = timer => RestartWake::Timer,
                }
            };
            match wake {
                RestartWake::Stop => break,
                RestartWake::ServerEvent | RestartWake::Timer => {
                    restart_background_services(
                        &supervisor,
                        &handle,
                        &ext_runtime_dir,
                        runner,
                        "Could not restart background plugin",
                    )
                    .await;
                }
            }
        },
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use uuid::Uuid;

    use super::*;
    use crate::server::ExtensionServer;

    #[test]
    fn reconcile_loop_detects_manifest_change_and_restarts_crashed_plugin_without_polling() {
        let runtime = compio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let root = tempfile::tempdir_in(std::env::home_dir().unwrap()).unwrap();
            let plugins_dir = root.path().join("plugins");
            let state_dir = root.path().join("state");
            let ext_dir = root.path().join("ext");
            let storage_dir = root.path().join("storage");
            std::fs::create_dir_all(&plugins_dir).unwrap();
            std::fs::create_dir_all(&state_dir).unwrap();

            let initial = ExtensionRegistry::discover_in_dirs_for_scope(
                &[],
                std::slice::from_ref(&plugins_dir),
                Some(&state_dir),
                PluginScope::Remote,
            );
            let (_server, handle, _events) = ExtensionServer::new_with_storage_dir(
                &ext_dir,
                &storage_dir,
                initial,
                Uuid::new_v4(),
                Uuid::new_v4(),
            )
            .unwrap();
            let supervisor = Arc::new(Mutex::new(
                PluginSupervisor::with_scope(PluginScope::Remote)
                    .with_crash_backoff(Duration::from_millis(80)),
            ));
            let (stop_tx, stop_rx) = async_channel::bounded(1);
            let (seen_tx, seen_rx) = async_channel::bounded(4);
            let hook: RegistryChangeHook = Arc::new(move |registry| {
                let _ = seen_tx.try_send(registry.plugins().len());
            });

            let task = compio::runtime::spawn(run_watch_reconcile_loop(
                stop_rx,
                Arc::clone(&supervisor),
                handle,
                ext_dir.clone(),
                Duration::from_secs(60),
                Duration::from_millis(50),
                ReconcileMode::WatchStore {
                    bundled_dirs: Vec::new(),
                    user_dirs: vec![plugins_dir.clone()],
                    state_dir: Some(state_dir),
                    scope: PluginScope::Remote,
                    current_exe: None,
                    on_registry_change: Some(hook),
                    initial_fingerprint: None,
                },
                BlockingRunner::Compio,
            ));

            // Let the spawned reconcile loop initialize its StoreWatcher before mutating disk.
            corvid_async::time::sleep(Duration::from_millis(50)).await;

            // Write a plugin whose script fails immediately; reconcile must discover it quickly
            // despite interval = 60s, and restart it promptly via SIGCHLD + backoff deadline.
            let pdir = plugins_dir.join("crash-once");
            let marker = root
                .path()
                .join("plugin-data")
                .join("corvid.event-reconcile")
                .join("starts.log");
            let bin = pdir.join("run.sh");
            std::fs::create_dir_all(&pdir).unwrap();
            std::fs::write(
                &bin,
                "#!/bin/sh\necho x >> \"$CORVID_PLUGIN_DATA_DIR/starts.log\"\nexit 1\n",
            )
            .unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::write(
                pdir.join("plugin.json"),
                r#"{"schema_version":1,"id":"corvid.event-reconcile","name":"Event","version":"0.1.0","publisher":"corvid","trust":"user","kind":["background-service"],"min_corvid_version":"0.14.0","permissions":[],"entrypoint":{"unix":"run.sh"}}"#,
            )
            .unwrap();

            let count = compio::time::timeout(Duration::from_secs(3), seen_rx.recv())
                .await
                .expect("manifest change not detected via fs watcher")
                .unwrap();
            assert_eq!(count, 1);

            let deadline = Instant::now() + Duration::from_secs(3);
            let mut starts = 0usize;
            while Instant::now() < deadline {
                if let Ok(text) = std::fs::read_to_string(&marker) {
                    starts = text.lines().count();
                    if starts >= 2 {
                        break;
                    }
                }
                corvid_async::time::sleep(Duration::from_millis(25)).await;
            }
            assert!(
                starts >= 2,
                "expected event-driven restart after crash; starts={starts}"
            );

            let _ = stop_tx.try_send(());
            let _ = compio::time::timeout(Duration::from_secs(2), task).await;
            supervisor
                .lock()
                .unwrap()
                .shutdown_all_graceful(Duration::from_millis(50));
        });
    }
}
