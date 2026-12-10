use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::PluginSupervisor;
use super::fingerprint::{StoreFingerprint, store_fingerprint};
use crate::host::ExtensionRegistry;
use crate::manifest::PluginScope;
use crate::server::ExtensionServerHandle;

pub const DEFAULT_RECONCILE_INTERVAL: Duration = Duration::from_secs(2);
pub const DEFAULT_GRACEFUL_STOP_TIMEOUT: Duration = Duration::from_millis(200);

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
        builtin_exe: Option<PathBuf>,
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
    hub_runtime_dir: Option<&Path>,
    grace: Duration,
) -> Vec<(String, anyhow::Error)> {
    let changed_ids = supervisor
        .lock()
        .expect("plugin supervisor lock")
        .changed_or_disabled_ids(&next_registry);
    handle.replace_registry(next_registry.clone());
    let mut grace_ids = HashSet::new();
    for id in changed_ids {
        if handle.is_connected(&id) {
            let _ = handle.retire_plugin(&id, None);
            grace_ids.insert(id);
        }
    }
    supervisor
        .lock()
        .expect("plugin supervisor lock")
        .reconcile_with_grace(
            &next_registry,
            ext_runtime_dir,
            hub_runtime_dir,
            &grace_ids,
            grace,
        )
}

#[expect(clippy::too_many_arguments)]
pub async fn run_reconcile_loop(
    stop_rx: async_channel::Receiver<()>,
    supervisor: Arc<Mutex<PluginSupervisor>>,
    handle: ExtensionServerHandle,
    ext_runtime_dir: PathBuf,
    hub_runtime_dir: Option<PathBuf>,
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

    loop {
        let stop = stop_rx.recv();
        let sleep = corvid_async::time::sleep(interval);
        corvid_async::select! {
            _ = stop => break,
            _ = sleep => {}
        }

        match &mode {
            ReconcileMode::WatchStore {
                bundled_dirs,
                user_dirs,
                state_dir,
                scope,
                builtin_exe,
                on_registry_change,
                ..
            } => {
                let b = bundled_dirs.clone();
                let u = user_dirs.clone();
                let s = state_dir.clone();
                let Some(fp) = runner
                    .run(move || store_fingerprint(&b, &u, s.as_deref()))
                    .await
                else {
                    continue;
                };
                if last_fingerprint.as_ref() != Some(&fp) {
                    last_fingerprint = Some(fp);
                    let b = bundled_dirs.clone();
                    let u = user_dirs.clone();
                    let s = state_dir.clone();
                    let scope = *scope;
                    let exe = builtin_exe.clone();
                    let Some(next_registry) = runner
                        .run(move || {
                            if let Some(exe) = exe.as_deref() {
                                ExtensionRegistry::discover_for_scope(Some(exe), scope)
                            } else {
                                ExtensionRegistry::discover_in_dirs_for_scope(
                                    &b,
                                    &u,
                                    s.as_deref(),
                                    scope,
                                )
                            }
                        })
                        .await
                    else {
                        continue;
                    };
                    if let Some(cb) = on_registry_change {
                        cb(&next_registry);
                    }
                    let rec_sup = Arc::clone(&supervisor);
                    let rec_handle = handle.clone();
                    let rec_ext = ext_runtime_dir.clone();
                    let rec_hub = hub_runtime_dir.clone();
                    if let Some(errors) = runner
                        .run(move || {
                            reconcile_registry_update(
                                &rec_handle,
                                &rec_sup,
                                next_registry,
                                &rec_ext,
                                rec_hub.as_deref(),
                                grace,
                            )
                        })
                        .await
                    {
                        for (plugin_id, error) in errors {
                            eprintln!(
                                "corvidd: could not reconcile plugin '{plugin_id}': {error:#}"
                            );
                        }
                    }
                } else {
                    let sp_sup = Arc::clone(&supervisor);
                    let sp_reg = handle.registry_clone();
                    let sp_ext = ext_runtime_dir.clone();
                    let sp_hub = hub_runtime_dir.clone();
                    if let Some(errors) = runner
                        .run(move || {
                            sp_sup
                                .lock()
                                .expect("plugin supervisor lock")
                                .spawn_background_services(&sp_reg, &sp_ext, sp_hub.as_deref())
                        })
                        .await
                    {
                        for (plugin_id, error) in errors {
                            eprintln!("corvidd: could not restart plugin '{plugin_id}': {error:#}");
                        }
                    }
                }
            }
            ReconcileMode::RestartOnly => {
                let sp_sup = Arc::clone(&supervisor);
                let sp_reg = handle.registry_clone();
                let sp_ext = ext_runtime_dir.clone();
                let sp_hub = hub_runtime_dir.clone();
                if let Some(errors) = runner
                    .run(move || {
                        sp_sup
                            .lock()
                            .expect("plugin supervisor lock")
                            .spawn_background_services(&sp_reg, &sp_ext, sp_hub.as_deref())
                    })
                    .await
                {
                    for (plugin_id, error) in errors {
                        eprintln!("Could not restart background plugin '{plugin_id}': {error:#}");
                    }
                }
            }
        }
    }
}
