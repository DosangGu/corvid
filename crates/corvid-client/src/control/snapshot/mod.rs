use std::collections::BTreeSet;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use compio::runtime::JoinHandle;
use corvid_async::{mpsc, watch};
use corvid_protocol::snapshot::{
    SNAPSHOT_CAPABILITY, SnapshotAssembler, SynchronizedSnapshot, WATCH_CAPABILITY,
};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{Envelope, GetSnapshot, Ping, SnapshotWatch as WatchRequest};
use corvid_protocol::{
    COMMAND_TIMEOUT, CompatibilityStatus, MIN_COMPATIBLE_DAEMON_VERSION, ProtocolFault,
    evaluate_compatibility,
};
use uuid::Uuid;

use crate::transport::endpoint::wire::Wire;
use crate::transport::endpoint::{ControlConnection, ControlEndpoint};
use crate::transport::time::timeout;

use compio::time::{sleep_until, timeout as watch_timeout};
use std::time::Instant;

#[cfg(test)]
mod tests;

const SETUP_TIMEOUT: Duration = Duration::from_secs(30);
const PING_INTERVAL: Duration = Duration::from_secs(10);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const CACHE_QUEUE: usize = 16;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub async fn snapshot(runtime: &Path) -> Result<SynchronizedSnapshot> {
    let endpoint = ControlEndpoint::Local(runtime.to_owned());
    let (_, snapshot) = connect(&endpoint, false, None, None, || {}).await?;
    Ok(snapshot)
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub async fn watch_snapshot(runtime: &Path) -> Result<SnapshotWatch> {
    watch(
        &ControlEndpoint::Local(runtime.to_owned()),
        None,
        None,
        || {},
    )
    .await
}

impl ControlEndpoint {
    /// Read the current layout, negotiating the host identity on first contact.
    pub async fn current_snapshot(
        &self,
        expected_host: Option<&str>,
    ) -> Result<SynchronizedSnapshot> {
        let (_, state) = Box::pin(connect(self, false, None, expected_host, || {})).await?;
        Ok(state)
    }

    pub async fn view_snapshot(&self, host: &str, epoch: &str) -> Result<SynchronizedSnapshot> {
        let state = self.current_snapshot(Some(host)).await?;
        ensure!(
            state.session().server_epoch == epoch,
            ProtocolFault::new("EpochMismatch", "daemon restarted while restoring the view")
        );
        Ok(state)
    }

    pub async fn watch(
        &self,
        controller: &str,
        expected_host: &str,
        syncing: impl FnOnce(),
    ) -> Result<SnapshotWatch> {
        watch(self, Some(controller), Some(expected_host), syncing).await
    }
}

async fn watch(
    endpoint: &ControlEndpoint,
    controller: Option<&str>,
    expected_host: Option<&str>,
    syncing: impl FnOnce(),
) -> Result<SnapshotWatch> {
    let (connection, cache) =
        Box::pin(connect(endpoint, true, controller, expected_host, syncing)).await?;
    let subscription = cache
        .subscription_id()
        .context("watch subscription missing")?
        .to_owned();
    let (sender, incoming) = mpsc::channel(CACHE_QUEUE);
    let (failed, failure) = watch::channel(None);
    let pump = move || async move {
        // Capture the entire connection so its SSH/WSL relay lives with the pump.
        let mut connection = connection;
        // Keep the queue open until the pump publishes its terminal fault.
        let error = pump(&mut connection.wire, &subscription, &sender).await;
        let fault = error
            .err()
            .map(|error| {
                error
                    .downcast::<ProtocolFault>()
                    .unwrap_or_else(|_| offline())
            })
            .unwrap_or_else(offline);
        failed.send_replace(Some(fault));
    };
    let task = crate::transport::endpoint::native::spawn_watch(pump).await?;
    Ok(SnapshotWatch {
        cache,
        incoming,
        failure,
        task: Some(task),
    })
}

pub struct SnapshotWatch {
    cache: SynchronizedSnapshot,
    incoming: mpsc::Receiver<Envelope>,
    failure: watch::Receiver<Option<ProtocolFault>>,
    task: Option<JoinHandle<()>>,
}

impl SnapshotWatch {
    pub fn state(&self) -> &SynchronizedSnapshot {
        &self.cache
    }

    pub fn is_ready(&self) -> bool {
        self.cache.is_valid()
            && self.failure.borrow().is_none()
            && self.task.as_ref().is_some_and(|task| !task.is_finished())
    }

    /// Wait for the next committed change. Cancellation leaves the frame reader intact.
    pub async fn next_change(&mut self) -> Result<()> {
        loop {
            if let Some(failure) = self.failure.borrow().clone() {
                return Err(failure.into());
            }
            if !self.cache.is_valid() {
                return Err(resync().into());
            }
            let frame = corvid_async::select! {
                biased;
                _ = self.failure.changed() => None,
                frame = self.incoming.recv() => frame,
            };
            let Some(frame) = frame else {
                let fault = self.failure.borrow().clone().unwrap_or_else(offline);
                self.stop();
                return Err(fault.into());
            };
            match self.cache.apply(frame) {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(fault) => {
                    self.stop();
                    return Err(fault.into());
                }
            }
        }
    }
}

impl SnapshotWatch {
    fn stop(&mut self) {
        drop(self.task.take());
    }
}

impl Drop for SnapshotWatch {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn connect(
    endpoint: &ControlEndpoint,
    watch: bool,
    controller: Option<&str>,
    expected_host: Option<&str>,
    syncing: impl FnOnce(),
) -> Result<(ControlConnection, SynchronizedSnapshot)> {
    let capability = if watch {
        WATCH_CAPABILITY
    } else {
        SNAPSHOT_CAPABILITY
    };
    let mut connection = endpoint
        .connect(capability, controller.map(str::to_owned))
        .await?;
    if expected_host.is_some_and(|expected| expected != connection.wire.session.host_id) {
        return Err(ProtocolFault::new("HostMismatch", "daemon host has changed").into());
    }
    check_daemon_compatibility(&connection.wire.session)?;
    syncing();
    let cache = timeout(SETUP_TIMEOUT, receive_initial(&mut connection, watch))
        .await
        .context("snapshot setup timed out")??;
    Ok((connection, cache))
}

fn check_daemon_compatibility(session: &corvid_protocol::Session) -> Result<()> {
    if session.daemon_version.is_none() {
        return Ok(());
    }
    match evaluate_compatibility(
        env!("CARGO_PKG_VERSION"),
        MIN_COMPATIBLE_DAEMON_VERSION,
        session,
    ) {
        CompatibilityStatus::CompatibleCurrent
        | CompatibilityStatus::CompatibleUpgradeAvailable { .. } => Ok(()),
        CompatibilityStatus::IncompatibleDaemonTooOld {
            running_version,
            min_compatible_version,
        } => {
            let running = running_version.as_deref().unwrap_or("unknown");
            Err(ProtocolFault::new(
                "IncompatibleVersion",
                &format!(
                    "remote Corvid daemon ({running}) is below the minimum compatible version ({min_compatible_version})"
                ),
            )
            .into())
        }
        CompatibilityStatus::IncompatibleClientTooOld {
            daemon_version,
            min_compatible_version,
            ..
        } => Err(ProtocolFault::client_upgrade_required(
            daemon_version.as_deref(),
            &min_compatible_version,
        )
        .into()),
    }
}

async fn receive_initial(
    connection: &mut ControlConnection,
    watch: bool,
) -> Result<SynchronizedSnapshot> {
    let connection = &mut connection.wire;
    let request_id = Uuid::new_v4().to_string();
    let mut assembler =
        SnapshotAssembler::new(connection.session.clone(), request_id.clone(), watch);
    let body = if watch {
        Body::SnapshotWatch(WatchRequest {})
    } else {
        Body::GetSnapshot(GetSnapshot {})
    };
    let request = connection.session.envelope(Some(request_id), body);
    timeout(COMMAND_TIMEOUT, connection.writer.envelope(&request)).await??;
    loop {
        let frame = connection
            .reader
            .next_envelope()
            .await?
            .ok_or_else(offline)?;
        if let Some(cache) = assembler.push(frame)? {
            return Ok(cache);
        }
    }
}

async fn pump(
    connection: &mut Wire,
    subscription: &str,
    sender: &mpsc::Sender<Envelope>,
) -> Result<()> {
    let now = Instant::now();
    let mut heartbeat = Heartbeat {
        pending: BTreeSet::new(),
        next_ping: now + PING_INTERVAL,
        idle: now + IDLE_TIMEOUT,
    };
    loop {
        let frame = heartbeat.read(connection).await?;
        connection.session.validate_scope(&frame)?;
        if let Some(Body::Error(fault)) = &frame.body {
            ensure!(
                frame.subscription_id.as_deref() == Some(subscription)
                    && frame.request_id.is_none(),
                "unexpected watch error scope"
            );
            return Err(ProtocolFault::from_wire(fault).into());
        }
        if matches!(frame.body, Some(Body::Pong(_))) {
            ensure!(
                frame.sequence.is_none()
                    && frame.subscription_id.is_none()
                    && frame
                        .request_id
                        .as_ref()
                        .is_some_and(|id| heartbeat.pending.remove(id)),
                "unexpected watch heartbeat response"
            );
        } else {
            // A network burst or a briefly busy consumer must not tear down the
            // subscription. Keep the queue bounded and let the transport apply
            // backpressure; a persistently stalled consumer still has to resync.
            watch_timeout(COMMAND_TIMEOUT, sender.send(frame))
                .await
                .map_err(|_| resync())?
                .map_err(|_| offline())?;
        }
        heartbeat.idle = Instant::now() + IDLE_TIMEOUT;
    }
}

struct Heartbeat {
    pending: BTreeSet<String>,
    next_ping: Instant,
    idle: Instant,
}

impl Heartbeat {
    async fn read(&mut self, connection: &mut Wire) -> Result<Envelope> {
        let pending_read = connection.reader.next_envelope();
        corvid_async::pin!(pending_read);
        loop {
            corvid_async::select! {
                _ = sleep_until(self.idle) => return Err(offline().into()),
                frame = &mut pending_read => return frame?.ok_or_else(|| offline().into()),
                _ = sleep_until(self.next_ping) => {
                    if self.pending.len() == 3 {
                        return Err(offline().into());
                    }
                    let id = Uuid::new_v4().to_string();
                    let request = connection.session.envelope(Some(id.clone()), Body::Ping(Ping {}));
                    watch_timeout(COMMAND_TIMEOUT, connection.writer.envelope(&request)).await??;
                    self.pending.insert(id);
                    self.next_ping = Instant::now() + PING_INTERVAL;
                }
            }
        }
    }
}

fn offline() -> ProtocolFault {
    let mut fault = ProtocolFault::new("Offline", "snapshot watch disconnected");
    fault.retryable = true;
    fault
}

fn resync() -> ProtocolFault {
    let mut fault =
        ProtocolFault::new("ResyncRequired", "snapshot watch needs a new full snapshot");
    fault.retryable = true;
    fault
}
