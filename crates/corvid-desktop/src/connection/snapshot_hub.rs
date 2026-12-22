use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;
use std::time::Duration;

use anyhow::Result;
use corvid_async::time::Instant;
use corvid_async::{oneshot, watch};
use corvid_client::{ControlEndpoint, SshRetry};
use corvid_protocol::ProtocolFault;
use uuid::Uuid;

use crate::connection::inventory_runtime::{self, sleep, sleep_until, timeout_at};
use crate::terminal::session::Inventory;

const RETRY_MIN: Duration = Duration::from_millis(100);
const RETRY_MAX: Duration = Duration::from_secs(3);
const LOCAL_OFFLINE_GRACE: Duration = Duration::from_secs(2);
const WSL_OFFLINE_RETRY: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum EndpointKey {
    Local(PathBuf),
    Ssh(String),
    Wsl(String),
}

impl From<&ControlEndpoint> for EndpointKey {
    fn from(endpoint: &ControlEndpoint) -> Self {
        match endpoint {
            ControlEndpoint::Local(path) => Self::Local(path.clone()),
            ControlEndpoint::Ssh(alias) => Self::Ssh(alias.as_str().to_owned()),
            ControlEndpoint::Wsl(distribution) => Self::Wsl(distribution.as_str().to_owned()),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum WatchStatus {
    #[default]
    Connecting,
    Ready,
    Offline,
    Incompatible,
}

#[derive(Clone, Default)]
pub(crate) struct SnapshotUpdate {
    pub(crate) epoch: Option<String>,
    pub(crate) inventory: Option<Arc<Inventory>>,
    pub(crate) status: WatchStatus,
    pub(crate) manual_reconnect_required: bool,
}

type RegistryKey = (EndpointKey, String);
type Registry = Mutex<HashMap<RegistryKey, Weak<SharedWatch>>>;

fn registry() -> &'static Registry {
    static HUB: OnceLock<Registry> = OnceLock::new();
    HUB.get_or_init(|| Mutex::new(HashMap::new()))
}

struct SharedWatch {
    key: RegistryKey,
    updates: watch::Sender<SnapshotUpdate>,
    reconnect: watch::Sender<()>,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for SharedWatch {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if let Ok(mut guard) = registry().lock()
            && guard
                .get(&self.key)
                .is_some_and(|weak| weak.strong_count() == 0)
        {
            guard.remove(&self.key);
        }
    }
}

pub(crate) struct Subscription {
    shared: Arc<SharedWatch>,
    updates: watch::Receiver<SnapshotUpdate>,
}

impl Subscription {
    pub(crate) fn receiver(&self) -> watch::Receiver<SnapshotUpdate> {
        self.updates.clone()
    }

    pub(crate) fn reconnect(&self) {
        let _ = self.shared.reconnect.send(());
    }

    #[cfg(test)]
    pub(crate) fn same_stream(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }
}

/// Subscribe to a shared snapshot watch stream for `(endpoint, host)`.
pub(crate) fn subscribe(endpoint: ControlEndpoint, host: String) -> Result<Subscription> {
    subscribe_with(
        endpoint,
        host,
        |endpoint, host, publish, receive_reconnect| {
            let (stop, stopped) = oneshot::channel();
            let thread =
                inventory_runtime::start("corvid-desktop-snapshot-hub", move || async move {
                    corvid_async::select! {
                        _ = stopped => {}
                        _ = monitor(endpoint, host, publish, receive_reconnect) => {}
                    }
                })?;
            Ok((Some(stop), Some(thread)))
        },
    )
}

fn subscribe_with<F>(
    endpoint: ControlEndpoint,
    host: String,
    spawn_worker: F,
) -> Result<Subscription>
where
    F: FnOnce(
        ControlEndpoint,
        String,
        watch::Sender<SnapshotUpdate>,
        watch::Receiver<()>,
    ) -> Result<(Option<oneshot::Sender<()>>, Option<thread::JoinHandle<()>>)>,
{
    let key = (EndpointKey::from(&endpoint), host.clone());
    let mut guard = registry()
        .lock()
        .map_err(|_| anyhow::anyhow!("snapshot hub registry poisoned"))?;
    if let Some(existing) = guard.get(&key).and_then(Weak::upgrade) {
        let updates = existing.updates.subscribe();
        if existing.updates.borrow().manual_reconnect_required {
            let _ = existing.reconnect.send(());
        }
        return Ok(Subscription {
            shared: existing,
            updates,
        });
    }

    let (updates, receive_updates) = watch::channel(SnapshotUpdate::default());
    let (reconnect, receive_reconnect) = watch::channel(());
    let (stop, thread) = spawn_worker(endpoint, host, updates.clone(), receive_reconnect)?;
    let shared = Arc::new(SharedWatch {
        key: key.clone(),
        updates,
        reconnect,
        stop,
        thread,
    });
    guard.insert(key, Arc::downgrade(&shared));
    Ok(Subscription {
        shared,
        updates: receive_updates,
    })
}

async fn monitor(
    endpoint: ControlEndpoint,
    host: String,
    updates: watch::Sender<SnapshotUpdate>,
    manual: watch::Receiver<()>,
) {
    monitor_with_grace(endpoint, host, updates, manual, LOCAL_OFFLINE_GRACE).await;
}

async fn monitor_with_grace(
    endpoint: ControlEndpoint,
    host: String,
    updates: watch::Sender<SnapshotUpdate>,
    mut manual: watch::Receiver<()>,
    local_offline_grace: Duration,
) {
    let controller = Uuid::new_v4().to_string();
    let ssh = matches!(endpoint, ControlEndpoint::Ssh(_));
    let wsl = matches!(endpoint, ControlEndpoint::Wsl(_));
    let mut ssh_retry = ssh.then(SshRetry::default);
    let mut retry = RETRY_MIN;
    let mut last_failure = None;
    let mut disconnected_since: Option<Instant> = None;
    loop {
        let started = Instant::now();
        let error = synchronize(
            &endpoint,
            &controller,
            &host,
            &updates,
            &mut ssh_retry,
            &mut disconnected_since,
        )
        .await
        .expect_err("a workspace watch ends only on failure");

        let fault_code = error
            .downcast_ref::<ProtocolFault>()
            .map(|fault| fault.code.as_str());
        // Diagnostics contain only a category, never remote error text or titles.
        let reason = match fault_code {
            Some("ResyncRequired") => "resynchronization required",
            Some("HostMismatch" | "EpochMismatch") => "daemon identity changed",
            Some("IncompatibleVersion" | "UnsupportedVersion") => "daemon protocol incompatible",
            Some("LimitExceeded") => "subscription limit reached",
            _ => "connection or protocol failure",
        };
        if last_failure != Some(reason) {
            eprintln!("corvid: workspace synchronization interrupted: {reason}");
            last_failure = Some(reason);
        }

        if matches!(
            fault_code,
            Some("IncompatibleVersion" | "UnsupportedVersion")
        ) {
            manual.borrow_and_update();
            updates.send_replace(SnapshotUpdate {
                epoch: None,
                inventory: None,
                status: WatchStatus::Incompatible,
                manual_reconnect_required: true,
            });
            if manual.changed().await.is_err() {
                return;
            }
            updates.send_replace(SnapshotUpdate {
                epoch: None,
                inventory: None,
                status: WatchStatus::Connecting,
                manual_reconnect_required: false,
            });
            disconnected_since = None;
            if ssh {
                ssh_retry = Some(SshRetry::default());
            }
            retry = RETRY_MIN;
            continue;
        }

        if fault_code == Some("HostMismatch") {
            manual.borrow_and_update();
            updates.send_replace(SnapshotUpdate {
                epoch: None,
                inventory: None,
                status: WatchStatus::Offline,
                manual_reconnect_required: true,
            });
            if manual.changed().await.is_err() {
                return;
            }
            updates.send_replace(SnapshotUpdate {
                epoch: None,
                inventory: None,
                status: WatchStatus::Connecting,
                manual_reconnect_required: false,
            });
            disconnected_since = None;
            if ssh {
                ssh_retry = Some(SshRetry::default());
            }
            retry = RETRY_MIN;
            continue;
        }

        if ssh {
            updates.send_replace(SnapshotUpdate {
                epoch: None,
                inventory: None,
                status: WatchStatus::Connecting,
                manual_reconnect_required: false,
            });
            let retry_state = ssh_retry.get_or_insert_with(SshRetry::default);
            if let Some(next) = retry_state.next_attempt(&error) {
                sleep_until(next).await;
                if Instant::now() < retry_state.deadline() {
                    continue;
                }
            }
            manual.borrow_and_update();
            updates.send_replace(SnapshotUpdate {
                epoch: None,
                inventory: None,
                status: WatchStatus::Offline,
                manual_reconnect_required: true,
            });
            if manual.changed().await.is_err() {
                return;
            }
            updates.send_replace(SnapshotUpdate {
                epoch: None,
                inventory: None,
                status: WatchStatus::Connecting,
                manual_reconnect_required: false,
            });
            ssh_retry = Some(SshRetry::default());
            continue;
        }

        let since = *disconnected_since.get_or_insert_with(Instant::now);
        let offline_reached = since.elapsed() >= local_offline_grace;
        updates.send_replace(SnapshotUpdate {
            epoch: None,
            inventory: None,
            status: if offline_reached {
                WatchStatus::Offline
            } else {
                WatchStatus::Connecting
            },
            manual_reconnect_required: false,
        });
        if started.elapsed() >= RETRY_MAX {
            retry = RETRY_MIN;
        }
        let max_backoff = if wsl && offline_reached {
            WSL_OFFLINE_RETRY
        } else {
            RETRY_MAX
        };
        let delay = retry.min(max_backoff);
        manual.borrow_and_update();
        corvid_async::select! {
            changed = manual.changed() => {
                if changed.is_err() {
                    return;
                }
                retry = RETRY_MIN;
                disconnected_since = None;
                updates.send_replace(SnapshotUpdate {
                    epoch: None,
                    inventory: None,
                    status: WatchStatus::Connecting,
                    manual_reconnect_required: false,
                });
            }
            () = sleep(delay) => {
                retry = (retry * 2).min(max_backoff);
            }
        }
    }
}

async fn synchronize(
    endpoint: &ControlEndpoint,
    controller: &str,
    host: &str,
    updates: &watch::Sender<SnapshotUpdate>,
    retry: &mut Option<SshRetry>,
    disconnected_since: &mut Option<Instant>,
) -> Result<()> {
    let connection = endpoint.watch(controller, host, || {});
    let mut watch = match retry {
        Some(retry) => timeout_at(retry.deadline(), connection).await??,
        None => connection.await?,
    };
    *retry = None;
    *disconnected_since = None;
    let epoch = watch.state().session().server_epoch.clone();
    loop {
        updates.send_replace(SnapshotUpdate {
            epoch: Some(epoch.clone()),
            inventory: Some(Arc::new(Inventory::read(watch.state()))),
            status: WatchStatus::Ready,
            manual_reconnect_required: false,
        });
        watch.next_change().await?;
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use corvid_async::{oneshot, watch};
    use corvid_client::ControlEndpoint;

    use super::{SnapshotUpdate, WatchStatus, monitor_with_grace, subscribe, subscribe_with};

    #[test]
    fn shares_one_watch_per_endpoint_and_host_until_dropped() {
        let endpoint = ControlEndpoint::Local(PathBuf::from("/tmp/corvid-hub-test-missing"));
        let host = "hub-test-host".to_owned();
        let first = subscribe_with(endpoint.clone(), host.clone(), |_, _, _, _| {
            Ok((None, None))
        })
        .unwrap();
        let second = subscribe(endpoint.clone(), host.clone()).unwrap();
        assert!(first.same_stream(&second));

        let other = subscribe_with(endpoint.clone(), "other-host".to_owned(), |_, _, _, _| {
            Ok((None, None))
        })
        .unwrap();
        assert!(!first.same_stream(&other));

        drop(first);
        drop(second);

        let third = subscribe_with(endpoint, host, |_, _, _, _| Ok((None, None))).unwrap();
        assert!(!other.same_stream(&third));
    }

    #[compio::test]
    async fn local_watch_transitions_to_offline_after_grace_and_wakes_on_reconnect() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = ControlEndpoint::Local(dir.path().join("missing-runtime"));
        let (updates, mut rx) = watch::channel(SnapshotUpdate::default());
        let (reconnect_tx, reconnect_rx) = watch::channel(());
        let (stop_tx, stop_rx) = oneshot::channel();
        let worker = corvid_async::task::spawn(async move {
            corvid_async::select! {
                _ = stop_rx => {}
                _ = monitor_with_grace(
                    endpoint,
                    "missing-host".to_owned(),
                    updates,
                    reconnect_rx,
                    Duration::from_millis(50),
                ) => {}
            }
        });

        let mut saw_offline = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            let current = rx.borrow().clone();
            if current.status == WatchStatus::Offline {
                assert!(!current.manual_reconnect_required);
                saw_offline = true;
                break;
            }
            if corvid_async::time::timeout(Duration::from_millis(200), rx.changed())
                .await
                .is_err()
            {
                continue;
            }
        }
        assert!(saw_offline, "expected local watch to enter Offline status");

        let _ = reconnect_tx.send(());
        let mut saw_connecting = false;
        let wake_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < wake_deadline {
            let current = rx.borrow().clone();
            if current.status == WatchStatus::Connecting {
                saw_connecting = true;
                break;
            }
            if corvid_async::time::timeout(Duration::from_millis(200), rx.changed())
                .await
                .is_err()
            {
                break;
            }
        }
        assert!(
            saw_connecting,
            "expected manual reconnect to wake back to Connecting"
        );

        let _ = stop_tx.send(());
        let _ = worker.await;
    }

    #[compio::test]
    async fn subscribe_wakes_existing_stream_parked_for_manual_reconnect() {
        let endpoint = ControlEndpoint::Local(PathBuf::from("/tmp/corvid-hub-test-parked"));
        let host = "parked-host".to_owned();
        let first = subscribe_with(endpoint.clone(), host.clone(), |_, _, _, _| {
            Ok((None, None))
        })
        .unwrap();
        let mut reconnect_rx = first.shared.reconnect.subscribe();
        reconnect_rx.borrow_and_update();

        let idle_reuse = subscribe(endpoint.clone(), host.clone()).unwrap();
        assert!(first.same_stream(&idle_reuse));
        assert!(!reconnect_rx.has_changed().unwrap());

        first.shared.updates.send_replace(SnapshotUpdate {
            epoch: None,
            inventory: None,
            status: WatchStatus::Offline,
            manual_reconnect_required: true,
        });

        let second = subscribe(endpoint, host).unwrap();
        assert!(first.same_stream(&second));
        assert!(
            corvid_async::time::timeout(Duration::from_millis(500), reconnect_rx.changed())
                .await
                .is_ok(),
            "subscribing to a parked stream should trigger reconnect"
        );
    }
}
