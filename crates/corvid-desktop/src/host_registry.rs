use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use corvid_async::{oneshot, watch};
use corvid_client::ControlEndpoint;
use corvid_hub::{HostConnectionState, HubHandle};
use corvid_protocol::wire::layout_node_state::Body as Node;
use corvid_protocol::wire::{ViewSelection, WorkspaceState};
use gpui::{App, WindowId};
use uuid::Uuid;

use crate::connection::snapshot_hub::{self, EndpointKey, SnapshotUpdate, WatchStatus};
use crate::terminal::session::{Destination, Inventory};
use crate::windows::DesktopWindows;

pub(crate) const MAX_TRACKED_HOSTS: usize = 16;

#[derive(Default)]
struct HostRouterState {
    host_endpoints: HashMap<Uuid, ControlEndpoint>,
    workspace_endpoints: HashMap<Uuid, (Uuid, ControlEndpoint)>,
}

/// Thread-safe endpoint router shared by Hub actions, ExtensionHost mediation,
/// and Desktop focus routing across all connected daemon hosts.
#[derive(Clone, Default)]
pub(crate) struct HostRouter {
    inner: Arc<Mutex<HostRouterState>>,
}

impl HostRouter {
    pub(crate) fn upsert_host_endpoint(&self, host_id: Uuid, endpoint: ControlEndpoint) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .host_endpoints
            .insert(host_id, endpoint);
    }

    pub(crate) fn replace_host_workspaces(
        &self,
        host_id: Uuid,
        endpoint: &ControlEndpoint,
        workspaces: &[WorkspaceState],
    ) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .workspace_endpoints
            .retain(|_, (owner_host, _)| *owner_host != host_id);
        for workspace in workspaces {
            if let Ok(workspace_id) = Uuid::parse_str(&workspace.workspace_id) {
                guard
                    .workspace_endpoints
                    .insert(workspace_id, (host_id, endpoint.clone()));
            }
        }
    }

    pub(crate) fn remove_host(&self, host_id: Uuid) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.host_endpoints.remove(&host_id);
        guard
            .workspace_endpoints
            .retain(|_, (owner_host, _)| *owner_host != host_id);
    }

    pub(crate) fn contains_host(&self, host_id: Uuid) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .host_endpoints
            .contains_key(&host_id)
    }

    pub(crate) fn endpoint_for_host(&self, host_id: Uuid) -> Option<ControlEndpoint> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .host_endpoints
            .get(&host_id)
            .cloned()
    }

    pub(crate) fn host_for_workspace(&self, workspace_id: Uuid) -> Option<Uuid> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .workspace_endpoints
            .get(&workspace_id)
            .map(|(owner_host, _)| *owner_host)
    }

    pub(crate) fn endpoint_for_workspace(
        &self,
        workspace_id: Uuid,
    ) -> Option<(Uuid, ControlEndpoint)> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .workspace_endpoints
            .get(&workspace_id)
            .cloned()
    }

    pub(crate) fn endpoint_for_workspace_with_host(
        &self,
        workspace_id: Uuid,
        expected_host_id: Option<Uuid>,
    ) -> Result<ControlEndpoint, corvid_protocol::ProtocolFault> {
        let (owner_host, endpoint) =
            self.endpoint_for_workspace(workspace_id).ok_or_else(|| {
                corvid_protocol::ProtocolFault::new("NotFound", "workspace host is not connected")
            })?;
        if let Some(expected) = expected_host_id
            && owner_host != expected
        {
            return Err(corvid_protocol::ProtocolFault::new(
                "HostMismatch",
                &format!(
                    "workspace '{workspace_id}' belongs to host '{owner_host}', not '{expected}'"
                ),
            ));
        }
        Ok(endpoint)
    }
}

#[derive(Clone)]
pub(crate) struct TrackedHostSummary {
    pub(crate) host_id: String,
    pub(crate) endpoint: ControlEndpoint,
    pub(crate) inventory: Option<Arc<Inventory>>,
    pub(crate) live: bool,
    #[allow(dead_code)]
    pub(crate) status: WatchStatus,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum WatchCommand {
    Start {
        destination: Destination,
        host_id: Uuid,
        endpoint: ControlEndpoint,
    },
    Stop {
        destination: Destination,
        host_id: Uuid,
    },
    Reconnect {
        destination: Destination,
        host_id: Uuid,
    },
}

#[derive(Clone)]
pub(crate) struct AttentionObservation {
    pub(crate) host_id: Uuid,
    pub(crate) epoch: Uuid,
    pub(crate) label: String,
    pub(crate) inventory: Arc<Inventory>,
}

#[derive(Default)]
pub(crate) struct RegistryEffects {
    pub(crate) watch_commands: Vec<WatchCommand>,
    pub(crate) attention: Option<AttentionObservation>,
    pub(crate) ui_changed: bool,
}

struct TrackedHostRecord {
    destination: Destination,
    host_id: Uuid,
    label: String,
    endpoint: ControlEndpoint,
    epoch: Option<Uuid>,
    inventory: Option<Arc<Inventory>>,
    status: WatchStatus,
    manual_reconnect_required: bool,
    last_active_at: Instant,
}

impl TrackedHostRecord {
    fn summary(&self) -> TrackedHostSummary {
        TrackedHostSummary {
            host_id: self.host_id.to_string(),
            endpoint: self.endpoint.clone(),
            inventory: self.inventory.clone(),
            live: self.status == WatchStatus::Ready,
            status: self.status,
        }
    }
}

/// Deterministic, GPUI-independent state machine for app-wide multi-host tracking.
pub(crate) struct HostRegistryCore<W: Copy + Eq + Hash> {
    hosts: HashMap<Destination, TrackedHostRecord>,
    host_id_index: HashMap<Uuid, Destination>,
    active_window_hosts: HashMap<W, Uuid>,
    router: HostRouter,
}

impl<W: Copy + Eq + Hash> HostRegistryCore<W> {
    pub(crate) fn new(router: HostRouter) -> Self {
        Self {
            hosts: HashMap::new(),
            host_id_index: HashMap::new(),
            active_window_hosts: HashMap::new(),
            router,
        }
    }

    pub(crate) fn tracked_host(&self, destination: &Destination) -> Option<TrackedHostSummary> {
        if destination.is_direct() {
            return None;
        }
        let canonical = destination.with_daemon_mode(true);
        self.hosts.get(&canonical).map(TrackedHostRecord::summary)
    }

    pub(crate) fn tracked_destinations(&self) -> Vec<Destination> {
        self.hosts.keys().cloned().collect()
    }

    pub(crate) fn is_tracked(&self, destination: &Destination) -> bool {
        !destination.is_direct() && self.hosts.contains_key(&destination.with_daemon_mode(true))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_active_host(
        &mut self,
        window: W,
        destination: Destination,
        host_id: Uuid,
        epoch: Uuid,
        endpoint: ControlEndpoint,
        inventory: Arc<Inventory>,
        now: Instant,
        hub: Option<&HubHandle>,
    ) -> RegistryEffects {
        let mut effects = RegistryEffects::default();
        if destination.is_direct() {
            self.active_window_hosts.remove(&window);
            return effects;
        }
        let canonical = destination.with_daemon_mode(true);
        self.active_window_hosts.insert(window, host_id);
        self.ensure_host_slot(
            &canonical,
            host_id,
            endpoint.clone(),
            WatchStatus::Ready,
            now,
            hub,
            &mut effects,
        );

        let record = self
            .hosts
            .get_mut(&canonical)
            .expect("tracked host slot must exist after ensure_host_slot");
        let prev_epoch = record.epoch;
        let prev_status = record.status;
        let inventory_changed = record
            .inventory
            .as_ref()
            .is_none_or(|cached| !Arc::ptr_eq(cached, &inventory));

        if record.manual_reconnect_required {
            effects.watch_commands.push(WatchCommand::Reconnect {
                destination: canonical.clone(),
                host_id,
            });
        }
        record.last_active_at = now;
        record.status = WatchStatus::Ready;
        record.manual_reconnect_required = false;
        record.epoch = Some(epoch);
        record.endpoint = endpoint.clone();

        if inventory_changed
            || prev_epoch != Some(epoch)
            || prev_status != WatchStatus::Ready
            || !self.router.contains_host(host_id)
        {
            record.inventory = Some(Arc::clone(&inventory));
            self.router.upsert_host_endpoint(host_id, endpoint.clone());
            self.router
                .replace_host_workspaces(host_id, &endpoint, &inventory.workspaces);
            if let (Some(hub), Some(snapshot)) = (hub, inventory.hub_snapshot.clone()) {
                hub.upsert_host_snapshot(host_id, record.label.clone(), snapshot);
            }
            if inventory_changed || prev_epoch != Some(epoch) {
                effects.attention = Some(AttentionObservation {
                    host_id,
                    epoch,
                    label: record.label.clone(),
                    inventory,
                });
                effects.ui_changed = true;
            }
        }
        effects
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn register_discovered_host(
        &mut self,
        destination: Destination,
        host_id: Uuid,
        epoch: Option<Uuid>,
        endpoint: ControlEndpoint,
        inventory: Option<Arc<Inventory>>,
        now: Instant,
        hub: Option<&HubHandle>,
    ) -> RegistryEffects {
        let mut effects = RegistryEffects::default();
        if destination.is_direct() {
            return effects;
        }
        let canonical = destination.with_daemon_mode(true);
        let initial_status = if inventory.is_some() {
            WatchStatus::Ready
        } else {
            WatchStatus::Connecting
        };
        self.ensure_host_slot(
            &canonical,
            host_id,
            endpoint.clone(),
            initial_status,
            now,
            hub,
            &mut effects,
        );

        let record = self
            .hosts
            .get_mut(&canonical)
            .expect("tracked host slot must exist after ensure_host_slot");
        record.endpoint = endpoint.clone();
        self.router.upsert_host_endpoint(host_id, endpoint.clone());

        if let Some(inventory) = inventory {
            let inventory_changed = record
                .inventory
                .as_ref()
                .is_none_or(|cached| !Arc::ptr_eq(cached, &inventory));
            let epoch_changed = epoch.is_some() && record.epoch != epoch;
            let status_changed = record.status != WatchStatus::Ready;
            record.status = WatchStatus::Ready;
            record.manual_reconnect_required = false;
            if let Some(epoch) = epoch {
                record.epoch = Some(epoch);
            }
            if inventory_changed || epoch_changed || status_changed {
                record.inventory = Some(Arc::clone(&inventory));
                self.router
                    .replace_host_workspaces(host_id, &endpoint, &inventory.workspaces);
                if let (Some(hub), Some(snapshot)) = (hub, inventory.hub_snapshot.clone()) {
                    hub.upsert_host_snapshot(host_id, record.label.clone(), snapshot);
                }
                if let Some(epoch) = record.epoch {
                    effects.attention = Some(AttentionObservation {
                        host_id,
                        epoch,
                        label: record.label.clone(),
                        inventory,
                    });
                }
                effects.ui_changed = true;
            }
        } else if record.inventory.is_none() {
            if let Some(hub) = hub {
                hub.set_host_connection(
                    host_id,
                    record.label.clone(),
                    to_hub_connection(record.status),
                );
            }
            effects.ui_changed = true;
        }
        effects
    }

    pub(crate) fn apply_watch_update(
        &mut self,
        destination: &Destination,
        host_id: Uuid,
        update: SnapshotUpdate,
        hub: Option<&HubHandle>,
    ) -> RegistryEffects {
        let mut effects = RegistryEffects::default();
        let canonical = destination.with_daemon_mode(true);
        let Some(record) = self.hosts.get_mut(&canonical) else {
            return effects;
        };
        if record.host_id != host_id {
            return effects;
        }

        match update.status {
            WatchStatus::Ready => {
                let parsed_epoch = update
                    .epoch
                    .as_deref()
                    .and_then(|raw| Uuid::parse_str(raw).ok());
                let (Some(epoch), Some(inventory)) = (parsed_epoch, update.inventory) else {
                    return effects;
                };
                let inventory_changed = record
                    .inventory
                    .as_ref()
                    .is_none_or(|cached| !Arc::ptr_eq(cached, &inventory));
                let epoch_changed = record.epoch != Some(epoch);
                let status_changed = record.status != WatchStatus::Ready;
                record.epoch = Some(epoch);
                record.status = WatchStatus::Ready;
                record.manual_reconnect_required = false;
                if inventory_changed || epoch_changed || status_changed {
                    record.inventory = Some(Arc::clone(&inventory));
                    self.router
                        .upsert_host_endpoint(host_id, record.endpoint.clone());
                    self.router.replace_host_workspaces(
                        host_id,
                        &record.endpoint,
                        &inventory.workspaces,
                    );
                    if let (Some(hub), Some(snapshot)) = (hub, inventory.hub_snapshot.clone()) {
                        hub.upsert_host_snapshot(host_id, record.label.clone(), snapshot);
                    }
                    if inventory_changed || epoch_changed {
                        effects.attention = Some(AttentionObservation {
                            host_id,
                            epoch,
                            label: record.label.clone(),
                            inventory,
                        });
                    }
                    effects.ui_changed = true;
                }
            }
            status @ (WatchStatus::Connecting
            | WatchStatus::Offline
            | WatchStatus::Incompatible) => {
                let changed = record.status != status
                    || record.manual_reconnect_required != update.manual_reconnect_required;
                record.status = status;
                record.manual_reconnect_required = update.manual_reconnect_required;
                if changed {
                    self.router
                        .upsert_host_endpoint(host_id, record.endpoint.clone());
                    if let Some(hub) = hub {
                        hub.set_host_connection(
                            host_id,
                            record.label.clone(),
                            to_hub_connection(status),
                        );
                    }
                    effects.ui_changed = true;
                }
            }
        }
        effects
    }

    pub(crate) fn clear_window_active_host(&mut self, window: W) {
        self.active_window_hosts.remove(&window);
    }

    pub(crate) fn reconnect_host(&self, destination: &Destination) -> Option<WatchCommand> {
        if destination.is_direct() {
            return None;
        }
        let canonical = destination.with_daemon_mode(true);
        self.hosts
            .get(&canonical)
            .map(|record| WatchCommand::Reconnect {
                destination: canonical,
                host_id: record.host_id,
            })
    }

    pub(crate) fn hydrate_hub(&self, hub: &HubHandle) {
        for record in self.hosts.values() {
            self.router
                .upsert_host_endpoint(record.host_id, record.endpoint.clone());
            if let Some(inventory) = &record.inventory {
                self.router.replace_host_workspaces(
                    record.host_id,
                    &record.endpoint,
                    &inventory.workspaces,
                );
                if let Some(snapshot) = inventory.hub_snapshot.clone() {
                    hub.upsert_host_snapshot(record.host_id, record.label.clone(), snapshot);
                    if record.status != WatchStatus::Ready {
                        hub.set_host_connection(
                            record.host_id,
                            record.label.clone(),
                            to_hub_connection(record.status),
                        );
                    }
                    continue;
                }
            }
            hub.set_host_connection(
                record.host_id,
                record.label.clone(),
                to_hub_connection(record.status),
            );
        }
    }

    pub(crate) fn find_workspace_target(
        &self,
        workspace_id: &str,
        pane_id: Option<&str>,
        expected_host_id: Option<Uuid>,
    ) -> Option<(Destination, String, ViewSelection)> {
        self.hosts.values().find_map(|record| {
            if expected_host_id.is_some_and(|expected| record.host_id != expected) {
                return None;
            }
            let inventory = record.inventory.as_ref()?;
            let view = resolve_workspace_selection(inventory, workspace_id, pane_id)?;
            Some((record.destination.clone(), record.host_id.to_string(), view))
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn ensure_host_slot(
        &mut self,
        canonical: &Destination,
        host_id: Uuid,
        endpoint: ControlEndpoint,
        initial_status: WatchStatus,
        now: Instant,
        hub: Option<&HubHandle>,
        effects: &mut RegistryEffects,
    ) {
        if let Some(existing_dest) = self.host_id_index.get(&host_id).cloned()
            && &existing_dest != canonical
        {
            self.remove_destination(&existing_dest, hub, effects);
        }

        if let Some(existing) = self.hosts.get_mut(canonical) {
            if existing.host_id != host_id {
                let removed_dest = canonical.clone();
                self.remove_destination(&removed_dest, hub, effects);
            } else {
                if EndpointKey::from(&existing.endpoint) != EndpointKey::from(&endpoint) {
                    effects.watch_commands.push(WatchCommand::Stop {
                        destination: canonical.clone(),
                        host_id,
                    });
                    existing.endpoint = endpoint.clone();
                    effects.watch_commands.push(WatchCommand::Start {
                        destination: canonical.clone(),
                        host_id,
                        endpoint,
                    });
                }
                return;
            }
        }

        self.evict_if_needed(hub, effects);
        let label = canonical.label().to_owned();
        self.host_id_index.insert(host_id, canonical.clone());
        self.hosts.insert(
            canonical.clone(),
            TrackedHostRecord {
                destination: canonical.clone(),
                host_id,
                label,
                endpoint: endpoint.clone(),
                epoch: None,
                inventory: None,
                status: initial_status,
                manual_reconnect_required: false,
                last_active_at: now,
            },
        );
        effects.watch_commands.push(WatchCommand::Start {
            destination: canonical.clone(),
            host_id,
            endpoint,
        });
    }

    fn remove_destination(
        &mut self,
        destination: &Destination,
        hub: Option<&HubHandle>,
        effects: &mut RegistryEffects,
    ) {
        if let Some(removed) = self.hosts.remove(destination) {
            self.host_id_index.remove(&removed.host_id);
            self.router.remove_host(removed.host_id);
            if let Some(hub) = hub {
                hub.remove_host(removed.host_id);
            }
            effects.watch_commands.push(WatchCommand::Stop {
                destination: removed.destination,
                host_id: removed.host_id,
            });
            effects.ui_changed = true;
        }
    }

    fn evict_if_needed(&mut self, hub: Option<&HubHandle>, effects: &mut RegistryEffects) {
        while self.hosts.len() >= MAX_TRACKED_HOSTS {
            let protected: HashSet<Uuid> = self.active_window_hosts.values().copied().collect();
            let victim = self
                .hosts
                .values()
                .filter(|record| !protected.contains(&record.host_id))
                .min_by_key(|record| {
                    let offline_priority = u8::from(record.status != WatchStatus::Offline);
                    (offline_priority, record.last_active_at)
                })
                .map(|record| record.destination.clone());
            let Some(victim) = victim else {
                break;
            };
            self.remove_destination(&victim, hub, effects);
        }
    }
}

struct WatcherHandle {
    reconnect: async_channel::Sender<()>,
    stop: Option<oneshot::Sender<()>>,
    done: watch::Receiver<()>,
}

impl WatcherHandle {
    fn abort(&mut self) -> watch::Receiver<()> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        self.done.clone()
    }
}

/// App-level coordinator managing shared `snapshot_hub` subscriptions on background threads
/// and routing updates into `HostRegistryCore`, `HubHandle`, `NotificationService`, and UI views.
pub(crate) struct DesktopHostRegistry {
    core: HostRegistryCore<WindowId>,
    watchers: HashMap<(Destination, Uuid), WatcherHandle>,
    event_tx: async_channel::Sender<(Destination, Uuid, SnapshotUpdate)>,
    event_rx: Option<async_channel::Receiver<(Destination, Uuid, SnapshotUpdate)>>,
    pub(crate) local_probe_started: bool,
}

impl DesktopHostRegistry {
    pub(crate) fn new(router: HostRouter) -> Self {
        let (event_tx, event_rx) = async_channel::unbounded();
        Self {
            core: HostRegistryCore::new(router),
            watchers: HashMap::new(),
            event_tx,
            event_rx: Some(event_rx),
            local_probe_started: false,
        }
    }

    pub(crate) fn core(&self) -> &HostRegistryCore<WindowId> {
        &self.core
    }

    pub(crate) fn core_mut(&mut self) -> &mut HostRegistryCore<WindowId> {
        &mut self.core
    }

    pub(crate) fn ensure_event_loop(&mut self, windows: &DesktopWindows, cx: &mut App) {
        let Some(event_rx) = self.event_rx.take() else {
            return;
        };
        let windows = windows.clone();
        cx.spawn(async move |cx| {
            while let Ok((destination, host_id, update)) = event_rx.recv().await {
                cx.update(|cx| {
                    windows.handle_host_watch_update(destination, host_id, update, cx);
                });
            }
        })
        .detach();
    }

    pub(crate) fn apply_watch_commands(&mut self, commands: Vec<WatchCommand>, cx: &App) {
        for command in commands {
            match command {
                WatchCommand::Start {
                    destination,
                    host_id,
                    endpoint,
                } => {
                    let key = (destination.clone(), host_id);
                    if let Some(mut previous) = self.watchers.remove(&key) {
                        let _ = previous.abort();
                    }
                    let (stop_tx, stop_rx) = oneshot::channel();
                    let (reconnect_tx, reconnect_rx) = async_channel::bounded::<()>(1);
                    let (done_tx, done_rx) = watch::channel(());
                    let event_tx = self.event_tx.clone();
                    let bg = cx.background_executor().clone();
                    bg.spawn(async move {
                        run_host_watcher(
                            destination,
                            host_id,
                            endpoint,
                            event_tx,
                            reconnect_rx,
                            stop_rx,
                        )
                        .await;
                        let _ = done_tx.send(());
                    })
                    .detach();
                    self.watchers.insert(
                        key,
                        WatcherHandle {
                            reconnect: reconnect_tx,
                            stop: Some(stop_tx),
                            done: done_rx,
                        },
                    );
                }
                WatchCommand::Stop {
                    destination,
                    host_id,
                } => {
                    if let Some(mut handle) = self.watchers.remove(&(destination, host_id)) {
                        let _ = handle.abort();
                    }
                }
                WatchCommand::Reconnect {
                    destination,
                    host_id,
                } => {
                    if let Some(handle) = self.watchers.get(&(destination, host_id)) {
                        let _ = handle.reconnect.try_send(());
                    }
                }
            }
        }
    }

    pub(crate) fn take_shutdown_watchers(&mut self) -> Vec<watch::Receiver<()>> {
        self.watchers
            .drain()
            .map(|(_, mut handle)| handle.abort())
            .collect()
    }
}

async fn run_host_watcher(
    destination: Destination,
    host_id: Uuid,
    endpoint: ControlEndpoint,
    event_tx: async_channel::Sender<(Destination, Uuid, SnapshotUpdate)>,
    reconnect_rx: async_channel::Receiver<()>,
    mut stop_rx: oneshot::Receiver<()>,
) {
    let Ok(subscription) = snapshot_hub::subscribe(endpoint, host_id.to_string()) else {
        return;
    };
    let mut updates = subscription.receiver();
    let initial = updates.borrow_and_update().clone();
    if (initial.status != WatchStatus::Connecting || initial.inventory.is_some())
        && event_tx
            .send((destination.clone(), host_id, initial))
            .await
            .is_err()
    {
        return;
    }

    loop {
        corvid_async::select! {
            _ = &mut stop_rx => break,
            recv = reconnect_rx.recv() => {
                if recv.is_err() {
                    break;
                }
                subscription.reconnect();
            }
            changed = updates.changed() => {
                if changed.is_err() {
                    break;
                }
                let next = updates.borrow_and_update().clone();
                if event_tx.send((destination.clone(), host_id, next)).await.is_err() {
                    break;
                }
            }
        }
    }
    drop(subscription);
}

fn to_hub_connection(status: WatchStatus) -> HostConnectionState {
    match status {
        WatchStatus::Connecting => HostConnectionState::Connecting,
        WatchStatus::Ready => HostConnectionState::Ready,
        WatchStatus::Offline => HostConnectionState::Offline,
        WatchStatus::Incompatible => HostConnectionState::Incompatible,
    }
}

pub(crate) fn resolve_workspace_selection(
    inventory: &Inventory,
    workspace_id: &str,
    pane_id: Option<&str>,
) -> Option<ViewSelection> {
    inventory
        .terminals
        .iter()
        .find_map(|terminal| {
            terminal.location.as_ref().filter(|loc| {
                loc.workspace_id == workspace_id && pane_id.is_none_or(|p| loc.pane_id == p)
            })
        })
        .cloned()
        .or_else(|| {
            inventory
                .workspaces
                .iter()
                .filter(|ws| ws.workspace_id == workspace_id)
                .find_map(|ws| {
                    ws.tabs.iter().find_map(|tab| {
                        tab.nodes.iter().find_map(|node| {
                            let Some(Node::PaneId(ref id)) = node.body else {
                                return None;
                            };
                            pane_id.is_none_or(|p| p == id).then(|| ViewSelection {
                                workspace_id: ws.workspace_id.clone(),
                                tab_id: tab.tab_id.clone(),
                                pane_id: id.clone(),
                            })
                        })
                    })
                })
        })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::thread;
    use std::time::Duration;

    use anyhow::Result;
    use corvid_client::SshAlias;
    use corvid_hub::{HostSnapshot, HubTerminalKey, HubTerminalRecord};
    use corvid_protocol::wire::{
        AttentionReason, AttentionState, LayoutNodeState, ProgramPhase, ProgramStatus,
        ProgramWaitKind, TabState, TerminalState,
    };

    use super::*;

    fn make_inventory_with_attention(
        host_id: Uuid,
        epoch: Uuid,
        ws_id: Uuid,
        tab_id: Uuid,
        pane_id: Uuid,
        terminal_id: Uuid,
        attention: Vec<AttentionState>,
    ) -> Arc<Inventory> {
        let mut terminals = BTreeMap::new();
        terminals.insert(
            HubTerminalKey {
                host_id,
                epoch,
                pane_id,
            },
            HubTerminalRecord {
                key: HubTerminalKey {
                    host_id,
                    epoch,
                    pane_id,
                },
                workspace_id: ws_id,
                tab_id,
                terminal_id: Some(terminal_id),
                pane_title: Some("Agent".into()),
                is_live: true,
                program_status: Some(ProgramStatus {
                    phase: ProgramPhase::Blocked as i32,
                    wait_kind: ProgramWaitKind::Permission as i32,
                    app: "claude".into(),
                    message: "Approve tool call".into(),
                    osc_7501: true,
                    ..Default::default()
                }),
                program_resume: None,
                reported_directory: None,
                execution_context: None,
                user_vars: Vec::new(),
                program_observed_unix_ms: Some(1_000),
                response_observed_unix_ms: None,
                response_pending: false,
            },
        );
        Arc::new(Inventory {
            workspaces: vec![WorkspaceState {
                workspace_id: ws_id.to_string(),
                label: "Work".into(),
                tabs: vec![TabState {
                    tab_id: tab_id.to_string(),
                    label: "Main".into(),
                    manual_name: None,
                    nodes: vec![LayoutNodeState {
                        title: "Agent".into(),
                        resume_info: None,
                        saved_snapshot_unix_secs: None,
                        body: Some(Node::PaneId(pane_id.to_string())),
                    }],
                }],
            }],
            terminals: vec![TerminalState {
                terminal_id: terminal_id.to_string(),
                location: Some(ViewSelection {
                    workspace_id: ws_id.to_string(),
                    tab_id: tab_id.to_string(),
                    pane_id: pane_id.to_string(),
                }),
                program_status: Some(ProgramStatus {
                    phase: ProgramPhase::Blocked as i32,
                    wait_kind: ProgramWaitKind::Permission as i32,
                    app: "Claude Code".into(),
                    message: "Approve tool call".into(),
                    osc_7501: true,
                    ..Default::default()
                }),
                ..Default::default()
            }],
            clients: Vec::new(),
            attention,
            hub_snapshot: Some(HostSnapshot {
                epoch,
                sequence: 1,
                attention: BTreeMap::new(),
                terminals,
            }),
        })
    }

    fn simple_inventory(host_id: Uuid, epoch: Uuid) -> (Uuid, Uuid, Uuid, Uuid, Arc<Inventory>) {
        let ws_id = Uuid::new_v4();
        let tab_id = Uuid::new_v4();
        let pane_id = Uuid::new_v4();
        let terminal_id = Uuid::new_v4();
        let inv = make_inventory_with_attention(
            host_id,
            epoch,
            ws_id,
            tab_id,
            pane_id,
            terminal_id,
            Vec::new(),
        );
        (ws_id, tab_id, pane_id, terminal_id, inv)
    }

    #[test]
    fn publishes_multiple_hosts_and_preserves_background_host_on_window_switch() {
        let router = HostRouter::default();
        let mut core = HostRegistryCore::<u64>::new(router.clone());
        let hub = HubHandle::new();

        let host_a = Uuid::new_v4();
        let epoch_a = Uuid::new_v4();
        let endpoint_a = ControlEndpoint::Local(PathBuf::from("/tmp/corvid-test-a"));
        let (ws_a, _, _, term_a, inv_a) = simple_inventory(host_a, epoch_a);

        let host_b = Uuid::new_v4();
        let epoch_b = Uuid::new_v4();
        let ssh_alias = SshAlias::new("build".into()).unwrap();
        let endpoint_b = ControlEndpoint::Ssh(ssh_alias.clone());
        let (ws_b, _, _, term_b, inv_b) = simple_inventory(host_b, epoch_b);

        let now = Instant::now();
        core.record_active_host(
            1,
            Destination::Local,
            host_a,
            epoch_a,
            endpoint_a.clone(),
            inv_a,
            now,
            Some(&hub),
        );
        core.record_active_host(
            1,
            Destination::Ssh(ssh_alias),
            host_b,
            epoch_b,
            endpoint_b.clone(),
            inv_b,
            now + Duration::from_secs(1),
            Some(&hub),
        );
        // Entering Direct mode or closing the window must not prune host_a or host_b.
        core.record_active_host(
            1,
            Destination::DirectLocal,
            host_a,
            epoch_a,
            endpoint_a,
            Arc::new(Inventory::default()),
            now + Duration::from_secs(2),
            Some(&hub),
        );
        core.clear_window_active_host(1);

        let hosts = hub.hosts();
        assert_eq!(hosts.len(), 2);
        assert!(
            hosts
                .iter()
                .all(|h| h.connection == HostConnectionState::Ready)
        );
        let terminal_ids: HashSet<Uuid> = hub
            .terminals(None)
            .into_iter()
            .filter_map(|t| t.terminal_id)
            .collect();
        assert!(terminal_ids.contains(&term_a));
        assert!(terminal_ids.contains(&term_b));
        assert!(router.endpoint_for_host(host_a).is_some());
        assert!(router.endpoint_for_host(host_b).is_some());
        assert_eq!(
            router.endpoint_for_workspace(ws_a).map(|(h, _)| h),
            Some(host_a)
        );
        assert_eq!(
            router.endpoint_for_workspace(ws_b).map(|(h, _)| h),
            Some(host_b)
        );
    }

    #[test]
    fn transitions_background_host_offline_and_recovers_with_new_epoch() {
        let router = HostRouter::default();
        let mut core = HostRegistryCore::<u64>::new(router.clone());
        let hub = HubHandle::new();

        let ssh_alias = SshAlias::new("gpu".into()).unwrap();
        let dest = Destination::Ssh(ssh_alias.clone());
        let endpoint = ControlEndpoint::Ssh(ssh_alias);
        let host_id = Uuid::new_v4();
        let epoch_1 = Uuid::new_v4();
        let (_, _, _, _, inv_1) = simple_inventory(host_id, epoch_1);

        core.register_discovered_host(
            dest.clone(),
            host_id,
            Some(epoch_1),
            endpoint,
            Some(inv_1),
            Instant::now(),
            Some(&hub),
        );
        core.apply_watch_update(
            &dest,
            host_id,
            SnapshotUpdate {
                epoch: None,
                inventory: None,
                status: WatchStatus::Offline,
                manual_reconnect_required: true,
            },
            Some(&hub),
        );

        let offline_host = hub
            .hosts()
            .into_iter()
            .find(|h| h.host_id == host_id)
            .unwrap();
        assert_eq!(offline_host.connection, HostConnectionState::Offline);
        assert!(
            router.endpoint_for_host(host_id).is_some(),
            "offline background host endpoint must remain available for focus/reconnect"
        );

        let epoch_2 = Uuid::new_v4();
        let (ws_2, _, _, _, inv_2) = simple_inventory(host_id, epoch_2);
        let effects = core.apply_watch_update(
            &dest,
            host_id,
            SnapshotUpdate {
                epoch: Some(epoch_2.to_string()),
                inventory: Some(inv_2),
                status: WatchStatus::Ready,
                manual_reconnect_required: false,
            },
            Some(&hub),
        );
        assert!(effects.attention.is_some());
        let ready_host = hub
            .hosts()
            .into_iter()
            .find(|h| h.host_id == host_id)
            .unwrap();
        assert_eq!(ready_host.connection, HostConnectionState::Ready);
        assert_eq!(ready_host.epoch, Some(epoch_2));
        assert_eq!(
            router.endpoint_for_workspace(ws_2).map(|(h, _)| h),
            Some(host_id)
        );
    }

    #[test]
    fn evicts_offline_and_oldest_background_host_while_protecting_active_window() {
        let router = HostRouter::default();
        let mut core = HostRegistryCore::<u64>::new(router.clone());
        let hub = HubHandle::new();
        let base = Instant::now();

        let mut ids = Vec::new();
        for i in 0..MAX_TRACKED_HOSTS {
            let host_id = Uuid::new_v4();
            let epoch = Uuid::new_v4();
            let alias = SshAlias::new(format!("host-{i}")).unwrap();
            let dest = Destination::Ssh(alias.clone());
            let endpoint = ControlEndpoint::Ssh(alias);
            let (_, _, _, _, inv) = simple_inventory(host_id, epoch);
            let when = base + Duration::from_secs(i as u64);
            if i == 0 {
                core.record_active_host(
                    1,
                    dest.clone(),
                    host_id,
                    epoch,
                    endpoint,
                    inv,
                    when,
                    Some(&hub),
                );
            } else {
                core.register_discovered_host(
                    dest.clone(),
                    host_id,
                    Some(epoch),
                    endpoint,
                    Some(inv),
                    when,
                    Some(&hub),
                );
            }
            ids.push((dest, host_id));
        }

        // Mark host 5 offline even though it is newer than host 1.
        core.apply_watch_update(
            &ids[5].0,
            ids[5].1,
            SnapshotUpdate {
                epoch: None,
                inventory: None,
                status: WatchStatus::Offline,
                manual_reconnect_required: false,
            },
            Some(&hub),
        );

        let extra_id = Uuid::new_v4();
        let extra_epoch = Uuid::new_v4();
        let extra_alias = SshAlias::new("host-extra-1".into()).unwrap();
        let (_, _, _, _, extra_inv) = simple_inventory(extra_id, extra_epoch);
        let effects = core.register_discovered_host(
            Destination::Ssh(extra_alias.clone()),
            extra_id,
            Some(extra_epoch),
            ControlEndpoint::Ssh(extra_alias),
            Some(extra_inv),
            base + Duration::from_secs(100),
            Some(&hub),
        );
        assert!(effects.watch_commands.contains(&WatchCommand::Stop {
            destination: ids[5].0.clone(),
            host_id: ids[5].1,
        }));
        assert!(!router.contains_host(ids[5].1));
        assert!(router.contains_host(ids[0].1));

        // Next addition should evict host 1 (oldest non-active host), never host 0.
        let extra2_id = Uuid::new_v4();
        let extra2_epoch = Uuid::new_v4();
        let extra2_alias = SshAlias::new("host-extra-2".into()).unwrap();
        let (_, _, _, _, extra2_inv) = simple_inventory(extra2_id, extra2_epoch);
        let effects2 = core.register_discovered_host(
            Destination::Ssh(extra2_alias.clone()),
            extra2_id,
            Some(extra2_epoch),
            ControlEndpoint::Ssh(extra2_alias),
            Some(extra2_inv),
            base + Duration::from_secs(101),
            Some(&hub),
        );
        assert!(effects2.watch_commands.contains(&WatchCommand::Stop {
            destination: ids[1].0.clone(),
            host_id: ids[1].1,
        }));
        assert!(!router.contains_host(ids[1].1));
        assert!(router.contains_host(ids[0].1));
    }

    #[test]
    fn hydrates_hub_from_hosts_tracked_before_plugin_services_start() {
        let router = HostRouter::default();
        let mut core = HostRegistryCore::<u64>::new(router);
        let host_a = Uuid::new_v4();
        let epoch_a = Uuid::new_v4();
        let (_, _, _, _, inv_a) = simple_inventory(host_a, epoch_a);
        let host_b = Uuid::new_v4();
        let epoch_b = Uuid::new_v4();
        let (_, _, _, _, inv_b) = simple_inventory(host_b, epoch_b);
        let alias = SshAlias::new("worker".into()).unwrap();

        core.record_active_host(
            1,
            Destination::Local,
            host_a,
            epoch_a,
            ControlEndpoint::Local(PathBuf::from("/tmp/corvid-a")),
            inv_a,
            Instant::now(),
            None,
        );
        core.register_discovered_host(
            Destination::Ssh(alias.clone()),
            host_b,
            Some(epoch_b),
            ControlEndpoint::Ssh(alias.clone()),
            Some(inv_b),
            Instant::now(),
            None,
        );
        core.apply_watch_update(
            &Destination::Ssh(alias),
            host_b,
            SnapshotUpdate {
                epoch: None,
                inventory: None,
                status: WatchStatus::Offline,
                manual_reconnect_required: true,
            },
            None,
        );

        let hub = HubHandle::new();
        core.hydrate_hub(&hub);
        let hosts = hub.hosts();
        assert_eq!(hosts.len(), 2);
        assert_eq!(
            hosts
                .iter()
                .find(|h| h.host_id == host_a)
                .unwrap()
                .connection,
            HostConnectionState::Ready
        );
        assert_eq!(
            hosts
                .iter()
                .find(|h| h.host_id == host_b)
                .unwrap()
                .connection,
            HostConnectionState::Offline
        );
        assert_eq!(hub.terminals(None).len(), 2);
    }

    #[test]
    fn replaces_host_id_when_same_destination_reinstalls_daemon() {
        let router = HostRouter::default();
        let mut core = HostRegistryCore::<u64>::new(router.clone());
        let hub = HubHandle::new();

        let old_id = Uuid::new_v4();
        let old_epoch = Uuid::new_v4();
        let (_, _, _, _, old_inv) = simple_inventory(old_id, old_epoch);
        let endpoint = ControlEndpoint::Local(PathBuf::from("/tmp/corvid-reinstall"));
        core.record_active_host(
            1,
            Destination::Local,
            old_id,
            old_epoch,
            endpoint.clone(),
            old_inv,
            Instant::now(),
            Some(&hub),
        );

        let new_id = Uuid::new_v4();
        let new_epoch = Uuid::new_v4();
        let (_, _, _, _, new_inv) = simple_inventory(new_id, new_epoch);
        let effects = core.record_active_host(
            1,
            Destination::Local,
            new_id,
            new_epoch,
            endpoint,
            new_inv,
            Instant::now(),
            Some(&hub),
        );

        assert!(effects.watch_commands.contains(&WatchCommand::Stop {
            destination: Destination::Local,
            host_id: old_id,
        }));
        assert!(!router.contains_host(old_id));
        assert!(router.contains_host(new_id));
        assert_eq!(hub.hosts().len(), 1);
        assert_eq!(hub.hosts()[0].host_id, new_id);
    }

    #[test]
    fn emits_attention_for_background_hosts_and_suppresses_only_active_terminal() {
        let (mut service, sent) = crate::platform::notifications::test_service();
        let router = HostRouter::default();
        let mut core = HostRegistryCore::<u64>::new(router);
        let hub = HubHandle::new();

        let host_a = Uuid::new_v4();
        let epoch_a = Uuid::new_v4();
        let (ws_a, tab_a, pane_a, term_a, inv_a0) = simple_inventory(host_a, epoch_a);

        let host_b = Uuid::new_v4();
        let epoch_b = Uuid::new_v4();
        let (ws_b, tab_b, pane_b, term_b, inv_b0) = simple_inventory(host_b, epoch_b);
        let alias_b = SshAlias::new("remote-a".into()).unwrap();

        let active_terminal = Some((host_a, epoch_a, term_a));
        let now_ms = 1_700_000_000_000_u64;
        let now_inst = Instant::now();

        let eff_a0 = core.record_active_host(
            1,
            Destination::Local,
            host_a,
            epoch_a,
            ControlEndpoint::Local(PathBuf::from("/tmp/local")),
            inv_a0,
            now_inst,
            Some(&hub),
        );
        if let Some(obs) = eff_a0.attention {
            service.observe_inventory(
                obs.host_id,
                obs.epoch,
                &obs.label,
                &obs.inventory,
                active_terminal,
                now_ms,
                now_inst,
            );
        }

        let eff_b0 = core.register_discovered_host(
            Destination::Ssh(alias_b.clone()),
            host_b,
            Some(epoch_b),
            ControlEndpoint::Ssh(alias_b.clone()),
            Some(inv_b0),
            now_inst,
            Some(&hub),
        );
        if let Some(obs) = eff_b0.attention {
            service.observe_inventory(
                obs.host_id,
                obs.epoch,
                &obs.label,
                &obs.inventory,
                active_terminal,
                now_ms,
                now_inst,
            );
        }
        assert!(sent.lock().unwrap().is_empty());

        // Background host gets a new attention item while Window 1 stays on host_a/term_a.
        let inv_b1 = make_inventory_with_attention(
            host_b,
            epoch_b,
            ws_b,
            tab_b,
            pane_b,
            term_b,
            vec![AttentionState {
                terminal_id: term_b.to_string(),
                attention_id: Uuid::new_v4().to_string(),
                reason: AttentionReason::Input as i32,
                created_unix_ms: now_ms,
                acknowledged_unix_ms: None,
            }],
        );
        let eff_b1 = core.apply_watch_update(
            &Destination::Ssh(alias_b),
            host_b,
            SnapshotUpdate {
                epoch: Some(epoch_b.to_string()),
                inventory: Some(inv_b1),
                status: WatchStatus::Ready,
                manual_reconnect_required: false,
            },
            Some(&hub),
        );
        let obs_b1 = eff_b1
            .attention
            .expect("background update must emit attention");
        service.observe_inventory(
            obs_b1.host_id,
            obs_b1.epoch,
            &obs_b1.label,
            &obs_b1.inventory,
            active_terminal,
            now_ms,
            now_inst,
        );
        assert_eq!(sent.lock().unwrap().len(), 1);

        // Active focused terminal on host_a is still suppressed.
        let inv_a1 = make_inventory_with_attention(
            host_a,
            epoch_a,
            ws_a,
            tab_a,
            pane_a,
            term_a,
            vec![AttentionState {
                terminal_id: term_a.to_string(),
                attention_id: Uuid::new_v4().to_string(),
                reason: AttentionReason::Input as i32,
                created_unix_ms: now_ms,
                acknowledged_unix_ms: None,
            }],
        );
        let eff_a1 = core.record_active_host(
            1,
            Destination::Local,
            host_a,
            epoch_a,
            ControlEndpoint::Local(PathBuf::from("/tmp/local")),
            inv_a1,
            now_inst,
            Some(&hub),
        );
        let obs_a1 = eff_a1.attention.expect("active update must emit attention");
        service.observe_inventory(
            obs_a1.host_id,
            obs_a1.epoch,
            &obs_a1.label,
            &obs_a1.inventory,
            active_terminal,
            now_ms,
            now_inst,
        );
        assert_eq!(sent.lock().unwrap().len(), 1);
    }

    #[test]
    fn resolves_background_workspace_for_session_restore() {
        let router = HostRouter::default();
        let mut core = HostRegistryCore::<u64>::new(router.clone());
        let other_host = Uuid::new_v4();
        let host_b = Uuid::new_v4();
        let epoch_b = Uuid::new_v4();
        let (ws_b, tab_b, pane_b, _, inv_b) = simple_inventory(host_b, epoch_b);
        let alias = SshAlias::new("bg-restore".into()).unwrap();

        core.register_discovered_host(
            Destination::Ssh(alias.clone()),
            host_b,
            Some(epoch_b),
            ControlEndpoint::Ssh(alias.clone()),
            Some(inv_b),
            Instant::now(),
            None,
        );

        let found = core
            .find_workspace_target(&ws_b.to_string(), Some(&pane_b.to_string()), None)
            .expect("background workspace should resolve");
        assert!(
            core.find_workspace_target(
                &ws_b.to_string(),
                Some(&pane_b.to_string()),
                Some(other_host)
            )
            .is_none(),
            "mismatched expected_host_id must not match another host's workspace"
        );
        let found_matching = core
            .find_workspace_target(&ws_b.to_string(), Some(&pane_b.to_string()), Some(host_b))
            .expect("matching expected_host_id should resolve");
        assert_eq!(found_matching, found);
        assert_eq!(router.host_for_workspace(ws_b), Some(host_b));
        assert!(
            router
                .endpoint_for_workspace_with_host(ws_b, Some(host_b))
                .is_ok()
        );
        let mismatch = router
            .endpoint_for_workspace_with_host(ws_b, Some(other_host))
            .expect_err("wrong host_id must return HostMismatch");
        assert_eq!(mismatch.code, "HostMismatch");
        assert_eq!(found.0, Destination::Ssh(alias));
        assert_eq!(found.1, host_b.to_string());
        assert_eq!(
            found.2,
            ViewSelection {
                workspace_id: ws_b.to_string(),
                tab_id: tab_b.to_string(),
                pane_id: pane_b.to_string(),
            }
        );
    }

    fn safe_test_tempdir() -> Result<tempfile::TempDir> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            for var in ["TMPDIR", "XDG_RUNTIME_DIR"] {
                if let Some(candidate) = std::env::var_os(var)
                    && let Ok(meta) = std::fs::metadata(&candidate)
                    && meta.is_dir()
                    && (meta.permissions().mode() & 0o022) == 0
                {
                    return Ok(tempfile::tempdir_in(candidate)?);
                }
            }
        }
        Ok(tempfile::tempdir()?)
    }

    struct FixtureDaemon {
        stop: Option<oneshot::Sender<()>>,
        thread: Option<thread::JoinHandle<Result<()>>>,
        _dir: tempfile::TempDir,
    }

    impl FixtureDaemon {
        async fn start() -> Result<(Self, ControlEndpoint)> {
            let dir = safe_test_tempdir()?;
            let runtime = dir.path().join("runtime");
            let state = dir.path().join("state");
            let endpoint = ControlEndpoint::Local(runtime.clone());
            let (stop, stopped) = oneshot::channel();
            let daemon_runtime = runtime.clone();
            let thread = thread::spawn(move || {
                compio::runtime::Runtime::new()?.block_on(async {
                    let shutdown = async {
                        let _ = stopped.await;
                    };
                    #[cfg(windows)]
                    {
                        corvid_daemon::run(&daemon_runtime, &state, shutdown).await
                    }
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    {
                        corvid_daemon::run(&daemon_runtime, &state, false, shutdown).await
                    }
                })
            });
            let daemon = Self {
                stop: Some(stop),
                thread: Some(thread),
                _dir: dir,
            };
            corvid_async::time::timeout(Duration::from_secs(10), async {
                while corvid_client::ping(&runtime).await.is_err() {
                    corvid_async::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await?;
            Ok((daemon, endpoint))
        }

        fn shutdown(&mut self) {
            if let Some(stop) = self.stop.take() {
                let _ = stop.send(());
            }
            if let Some(thread) = self.thread.take() {
                thread.join().unwrap().unwrap();
            }
        }
    }

    impl Drop for FixtureDaemon {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    #[compio::test]
    async fn multi_daemon_integration_syncs_two_live_daemons_and_tracks_shutdown_offline()
    -> Result<()> {
        let (mut d1, ep1) = FixtureDaemon::start().await?;
        let (_d2, ep2) = FixtureDaemon::start().await?;

        let snap1 = ep1.current_snapshot(None).await?;
        let snap2 = ep2.current_snapshot(None).await?;
        let host1 = Uuid::parse_str(&snap1.session().host_id)?;
        let host2 = Uuid::parse_str(&snap2.session().host_id)?;
        let epoch1 = Uuid::parse_str(&snap1.session().server_epoch)?;
        let epoch2 = Uuid::parse_str(&snap2.session().server_epoch)?;
        let inv1 = Arc::new(Inventory::read(&snap1));
        let inv2 = Arc::new(Inventory::read(&snap2));

        let router = HostRouter::default();
        let mut core = HostRegistryCore::<u64>::new(router.clone());
        let hub = HubHandle::new();

        let dest1 = Destination::Local;
        let dest2 = Destination::Ssh(SshAlias::new("daemon-two".into())?);
        core.record_active_host(
            1,
            dest1.clone(),
            host1,
            epoch1,
            ep1.clone(),
            Arc::clone(&inv1),
            Instant::now(),
            Some(&hub),
        );
        core.register_discovered_host(
            dest2.clone(),
            host2,
            Some(epoch2),
            ep2.clone(),
            Some(Arc::clone(&inv2)),
            Instant::now(),
            Some(&hub),
        );

        let sub1 = snapshot_hub::subscribe(ep1.clone(), host1.to_string())?;
        let sub2 = snapshot_hub::subscribe(ep2.clone(), host2.to_string())?;
        let mut rx1 = sub1.receiver();
        let mut rx2 = sub2.receiver();

        let ready_deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < ready_deadline {
            let u1 = rx1.borrow_and_update().clone();
            if u1.status == WatchStatus::Ready {
                core.apply_watch_update(&dest1, host1, u1, Some(&hub));
            }
            let u2 = rx2.borrow_and_update().clone();
            if u2.status == WatchStatus::Ready {
                core.apply_watch_update(&dest2, host2, u2, Some(&hub));
            }
            if hub.hosts().len() == 2
                && hub
                    .hosts()
                    .iter()
                    .all(|h| h.connection == HostConnectionState::Ready)
            {
                break;
            }
            corvid_async::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(hub.hosts().len(), 2);
        assert!(router.endpoint_for_host(host1).is_some());
        assert!(router.endpoint_for_host(host2).is_some());

        let ws1 = Uuid::parse_str(&inv1.workspaces[0].workspace_id)?;
        let ws2 = Uuid::parse_str(&inv2.workspaces[0].workspace_id)?;
        assert_eq!(router.host_for_workspace(ws1), Some(host1));
        assert_eq!(router.host_for_workspace(ws2), Some(host2));
        assert!(
            router
                .endpoint_for_workspace_with_host(ws1, Some(host1))
                .is_ok()
        );
        assert_eq!(
            router
                .endpoint_for_workspace_with_host(ws1, Some(host2))
                .unwrap_err()
                .code,
            "HostMismatch"
        );

        let d2_endpoint = router.endpoint_for_host(host2).unwrap();
        let remote_svc_err = d2_endpoint
            .call_remote_service(
                Some("corvid.desktop"),
                Some(host1),
                "community.demo.v1",
                "ping",
                b"{}".to_vec(),
            )
            .await
            .unwrap_err();
        let fault = remote_svc_err
            .downcast_ref::<corvid_protocol::ProtocolFault>()
            .expect("expected ProtocolFault from daemon");
        assert_eq!(fault.code, "HostMismatch");

        let unavail_err = d2_endpoint
            .call_remote_service(
                Some("corvid.desktop"),
                Some(host2),
                "community.demo.v1",
                "ping",
                b"{}".to_vec(),
            )
            .await
            .unwrap_err();
        let fault = unavail_err
            .downcast_ref::<corvid_protocol::ProtocolFault>()
            .expect("expected ProtocolFault from daemon");
        assert_eq!(fault.code, "ServiceUnavailable");

        // Shut down daemon 1 and ensure Hub transitions host1 -> Offline while keeping host2 Ready.
        d1.shutdown();
        let offline_deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut saw_offline = false;
        let mut last_status = WatchStatus::Connecting;
        while std::time::Instant::now() < offline_deadline {
            let u1 = rx1.borrow_and_update().clone();
            last_status = u1.status;
            core.apply_watch_update(&dest1, host1, u1, Some(&hub));
            if hub
                .hosts()
                .iter()
                .any(|h| h.host_id == host1 && h.connection == HostConnectionState::Offline)
            {
                saw_offline = true;
                break;
            }
            let _ = corvid_async::time::timeout(Duration::from_millis(200), rx1.changed()).await;
        }
        assert!(
            saw_offline,
            "expected stopped daemon 1 to transition to Offline (last status: {last_status:?})"
        );
        assert_eq!(
            hub.hosts()
                .iter()
                .find(|h| h.host_id == host2)
                .map(|h| h.connection),
            Some(HostConnectionState::Ready)
        );
        assert!(
            router.endpoint_for_host(host1).is_some(),
            "offline host endpoint must remain indexed for focus/reconnect"
        );
        drop(rx1);
        drop(rx2);
        drop(sub1);
        drop(sub2);
        Ok(())
    }
}
