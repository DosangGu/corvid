//! ExtensionHost IPC server (`extension.sock`) mediating plugin permissions,
//! Hub proxies, private storage, notifications, and offscreen `ui.pane` RPCs.
//!
//! Security invariants enforced on every peer:
//! - Checks manifest permissions and per-plugin `PluginGrantScope`
//!   (`allowed_hosts` / `allowed_workspaces`).
//! - Strips `user_vars` unless the plugin holds `read.user_vars`, and strips
//!   `process` unless it holds `read.terminal_process`, on both query replies
//!   and replay/live `TerminalUpserted` event batches.
//! - Rate-limits notifications (10 per 10 s) and namespaces IDs as
//!   `plugin:<plugin_id>:<id>` in Desktop.
//! - Never exposes `OSC7577_TOKEN`, raw `OSC 7577` `argv`, or direct daemon sockets.

pub mod http_proxy;
pub mod storage;

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use anyhow::Result;
use compio::runtime::CancelToken;
#[cfg(windows)]
use compio::runtime::FutureExt as _;
use corvid_hub::{HubActionHandler, HubHandle};
use corvid_protocol::ProtocolFault;
use corvid_protocol::local::{
    LocalClientStream, LocalListener, LocalRole, LocalServerStream, connect_runtime,
    ensure_runtime_dir,
};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    AttachPluginPane, ConfigurePaneSurface, DetachPluginPane, HubEventBatch, OpenPluginPane,
    PaneFrameAck, PaneHostRequest, PaneInputEvent, PluginPaneOpened, PresentPaneFrame,
    ServiceCallRequest, ServiceEventBatch, ServiceProviderChanged, ServiceResponse,
    WorkspaceGitQueryRequest, WorkspaceGitQueryResponse, WorkspaceListDirRequest,
    WorkspaceListDirResponse, WorkspaceReadFileRequest, WorkspaceReadFileResponse,
};
use uuid::Uuid;

use crate::host::{CommandEntryState, ExtensionRegistry};
use crate::permissions::PluginPermission;
use crate::server::storage::PluginStorageStore;

const MAX_PEERS: usize = 32;
pub(super) const OUTBOUND_QUEUE_LIMIT: usize = 32;
pub(super) const EVENT_QUEUE_LIMIT: usize = 128;
pub(super) const MAX_PENDING_ACTIONS_PER_PLUGIN: usize = 8;
pub(super) const MAX_PENDING_SERVICE_CALLS_PER_PEER: usize = 16;
pub(super) const MAX_SUBSCRIBERS_PER_SERVICE: usize = 32;

pub type ExtensionServerStream = LocalServerStream;
pub type ExtensionClientStream = LocalClientStream;

/// Connects a local plugin peer to the ExtensionHost socket under `runtime_dir`.
pub async fn connect_extension(runtime_dir: &Path) -> Result<ExtensionClientStream> {
    connect_runtime(runtime_dir, LocalRole::Extension).await
}

/// Requested tab or split placement when launching a validated command pane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PluginLaunchTarget {
    #[default]
    NewTab,
    SplitHorizontal,
    SplitVertical,
    SplitHorizontalBefore,
    SplitVerticalBefore,
}

/// Persisted binding state passed when opening or restoring an offscreen plugin pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginPaneLaunchState {
    pub plugin_id: String,
    pub label: String,
    pub argv: Vec<String>,
    pub target: PluginLaunchTarget,
    pub host_id: Option<String>,
    pub workspace_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionRestoreRequest {
    pub plugin_id: String,
    pub workspace_id: String,
    pub pane_id: Option<String>,
    pub mode: i32,
    pub host_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginNotificationFocus {
    pub host_id: Uuid,
    pub remote_epoch: Uuid,
    pub terminal_id: Option<Uuid>,
    pub pane_id: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginNotificationRequest {
    pub plugin_id: String,
    pub notification_id: Option<String>,
    pub title: String,
    pub body: String,
    pub sound: bool,
    pub focus_target: Option<PluginNotificationFocus>,
    pub action_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginNotificationDismissRequest {
    pub plugin_id: String,
    pub notification_id: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ExtensionHostEvent {
    PluginConnected {
        plugin_id: String,
        granted_permissions: Vec<PluginPermission>,
    },
    PluginDisconnected {
        plugin_id: String,
    },
    FocusRequested {
        plugin_id: String,
        host_id: Uuid,
        remote_epoch: Uuid,
        terminal_id: Option<Uuid>,
        pane_id: Option<Uuid>,
        peer_pid: Option<u32>,
    },
    CommandsUpdated {
        plugin_id: String,
    },
    PaneLaunchRequested(PluginPaneLaunchState),
    SessionRestoreRequested(SessionRestoreRequest),
    NotificationRequested(PluginNotificationRequest),
    NotificationDismissRequested(PluginNotificationDismissRequest),
    PaneSurfaceAttached {
        plugin_id: String,
        instance_id: Uuid,
        generation: u64,
    },
    PaneFramePresented {
        plugin_id: String,
        frame: PresentPaneFrame,
    },
    PaneHostActionRequested {
        plugin_id: String,
        request: PaneHostRequest,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum ServiceStreamItem {
    Events(ServiceEventBatch),
    ProviderChanged(ServiceProviderChanged),
}

pub struct ServiceEventReceiver {
    service_id: String,
    id: u64,
    rx: async_channel::Receiver<ServiceStreamItem>,
    cmd_tx: async_channel::Sender<actor::ActorOp>,
}

impl ServiceEventReceiver {
    pub async fn recv(&self) -> Option<ServiceStreamItem> {
        self.rx.recv().await.ok()
    }
}

impl Drop for ServiceEventReceiver {
    fn drop(&mut self) {
        let service_id = std::mem::take(&mut self.service_id);
        let id = self.id;
        let _ = self.cmd_tx.try_send(Box::new(move |inner| {
            if let Some(subs) = inner.external_service_subs.get_mut(&service_id) {
                subs.retain(|sub| sub.id != id);
                if subs.is_empty() {
                    inner.external_service_subs.remove(&service_id);
                }
            }
        }));
    }
}

pub(super) struct ExternalServiceSubscription {
    pub(super) id: u64,
    pub(super) topics: BTreeSet<String>,
    pub(super) tx: async_channel::Sender<ServiceStreamItem>,
}

pub(super) enum OutboundCommand {
    InvokeAction { action_id: String },
    ServiceCall(ServiceCallRequest),
    ServiceEvents(ServiceEventBatch),
    HubEvents(HubEventBatch),
    ServiceProviderChanged(ServiceProviderChanged),
    AttachPluginPane(AttachPluginPane),
    DetachPluginPane(DetachPluginPane),
    ConfigurePaneSurface(ConfigurePaneSurface),
    PaneFrameAck(PaneFrameAck),
    PaneInputEvent(PaneInputEvent),
}

pub(super) struct ReplyCommand {
    pub(super) request_id: Option<String>,
    pub(super) body: Box<Body>,
}

pub(super) type OutboundPair = (async_channel::Sender<OutboundCommand>, OutboundCommand);
pub(super) type ReplyPair = (async_channel::Sender<ReplyCommand>, ReplyCommand);

pub(super) struct PeerEntry {
    generation: Uuid,
    pub(super) tx: async_channel::Sender<OutboundCommand>,
    retire_tx: async_channel::Sender<bool>,
    pub(super) reply_tx: async_channel::Sender<ReplyCommand>,
}

impl PeerEntry {
    pub(super) fn generation(&self) -> Uuid {
        self.generation
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountedPaneState {
    pub plugin_id: String,
    pub peer_generation: Uuid,
    pub surface_generation: u64,
    pub width_px: u32,
    pub height_px: u32,
    pub in_flight_frame: Option<u64>,
}

pub(super) struct ServiceSubscription {
    pub(super) plugin_id: String,
    pub(super) generation: Uuid,
    pub(super) topics: BTreeSet<String>,
}

pub(super) enum ServiceCallOrigin {
    Plugin {
        caller_plugin_id: String,
        caller_generation: Uuid,
        caller_request_id: Option<String>,
    },
    Host {
        reply_tx: async_channel::Sender<std::result::Result<ServiceResponse, ProtocolFault>>,
    },
}

pub(super) struct PendingServiceCall {
    pub(super) origin: ServiceCallOrigin,
    provider_plugin_id: String,
    provider_generation: Uuid,
}

pub trait ExtensionHostMediator: Send + Sync {
    fn workspace_host(&self, _workspace_id: &str) -> Option<Uuid> {
        None
    }

    fn call_remote_service(
        &self,
        _caller_plugin_id: &str,
        _host_id: Uuid,
        _service_id: &str,
        _method: &str,
        _payload_json: Vec<u8>,
    ) -> std::result::Result<ServiceResponse, ProtocolFault> {
        Err(ProtocolFault::new(
            "UnsupportedCapability",
            "remote service bus is unavailable on this host",
        ))
    }

    fn subscribe_remote_service(
        &self,
        _caller_plugin_id: &str,
        _host_id: Uuid,
        _service_id: &str,
        _topics: Vec<String>,
    ) -> std::result::Result<(), ProtocolFault> {
        Err(ProtocolFault::new(
            "UnsupportedCapability",
            "remote service event streaming is unavailable on this host",
        ))
    }

    fn unsubscribe_remote_service(
        &self,
        _caller_plugin_id: &str,
        _host_id: Uuid,
        _service_id: &str,
    ) -> std::result::Result<(), ProtocolFault> {
        Err(ProtocolFault::new(
            "UnsupportedCapability",
            "remote service event streaming is unavailable on this host",
        ))
    }

    fn open_plugin_pane(
        &self,
        _plugin_id: &str,
        _req: OpenPluginPane,
    ) -> Result<PluginPaneOpened, ProtocolFault> {
        Err(ProtocolFault::new(
            "UnsupportedCapability",
            "opening plugin panes is unavailable on this host",
        ))
    }

    fn register_pane_resume(
        &self,
        _plugin_id: &str,
        _req: corvid_protocol::wire::RegisterPaneResume,
    ) -> Result<(), ProtocolFault> {
        Err(ProtocolFault::new(
            "UnsupportedCapability",
            "plugin pane resume registration is unavailable on this host",
        ))
    }

    fn clear_pane_resume(
        &self,
        _plugin_id: &str,
        _req: corvid_protocol::wire::ClearPaneResume,
    ) -> Result<(), ProtocolFault> {
        Err(ProtocolFault::new(
            "UnsupportedCapability",
            "plugin pane resume clearing is unavailable on this host",
        ))
    }

    fn workspace_read_file(
        &self,
        req: WorkspaceReadFileRequest,
    ) -> Result<WorkspaceReadFileResponse, ProtocolFault>;
    fn workspace_list_dir(
        &self,
        req: WorkspaceListDirRequest,
    ) -> Result<WorkspaceListDirResponse, ProtocolFault>;
    fn workspace_git_query(
        &self,
        req: WorkspaceGitQueryRequest,
    ) -> Result<WorkspaceGitQueryResponse, ProtocolFault>;
    fn workspace_scm_query(
        &self,
        _req: corvid_protocol::wire::WorkspaceScmQueryRequest,
    ) -> Result<corvid_protocol::wire::WorkspaceScmQueryResponse, ProtocolFault> {
        Err(ProtocolFault::new(
            "UnsupportedCapability",
            "workspace SCM mediation is unavailable on this host",
        ))
    }
}

pub struct UnavailableMediator;

impl ExtensionHostMediator for UnavailableMediator {
    fn open_plugin_pane(
        &self,
        _plugin_id: &str,
        _req: OpenPluginPane,
    ) -> Result<PluginPaneOpened, ProtocolFault> {
        Err(ProtocolFault::new(
            "UnsupportedCapability",
            "opening plugin panes is unavailable on this host",
        ))
    }

    fn register_pane_resume(
        &self,
        _plugin_id: &str,
        _req: corvid_protocol::wire::RegisterPaneResume,
    ) -> Result<(), ProtocolFault> {
        Err(ProtocolFault::new(
            "UnsupportedCapability",
            "plugin pane resume registration is unavailable on this host",
        ))
    }

    fn clear_pane_resume(
        &self,
        _plugin_id: &str,
        _req: corvid_protocol::wire::ClearPaneResume,
    ) -> Result<(), ProtocolFault> {
        Err(ProtocolFault::new(
            "UnsupportedCapability",
            "plugin pane resume clearing is unavailable on this host",
        ))
    }

    fn workspace_read_file(
        &self,
        _req: WorkspaceReadFileRequest,
    ) -> Result<WorkspaceReadFileResponse, ProtocolFault> {
        Err(ProtocolFault::new(
            "UnsupportedCapability",
            "workspace mediation is unavailable on this host",
        ))
    }

    fn workspace_list_dir(
        &self,
        _req: WorkspaceListDirRequest,
    ) -> Result<WorkspaceListDirResponse, ProtocolFault> {
        Err(ProtocolFault::new(
            "UnsupportedCapability",
            "workspace mediation is unavailable on this host",
        ))
    }

    fn workspace_git_query(
        &self,
        _req: WorkspaceGitQueryRequest,
    ) -> Result<WorkspaceGitQueryResponse, ProtocolFault> {
        Err(ProtocolFault::new(
            "UnsupportedCapability",
            "workspace mediation is unavailable on this host",
        ))
    }
}

pub(super) struct ServerInner {
    pub(super) host_id: Uuid,
    pub(super) registry: ExtensionRegistry,
    pub(super) mediator: Arc<dyn ExtensionHostMediator>,
    pub(super) hub: Option<(HubHandle, Arc<dyn HubActionHandler>)>,
    pub(super) plugin_tokens: HashMap<String, String>,
    pub(super) require_auth_token: bool,
    pub(super) inflight_bg_rpcs_global: usize,
    pub(super) inflight_bg_rpcs_by_plugin: HashMap<String, usize>,
    pub(super) peers: HashMap<String, PeerEntry>,
    pub(super) dynamic_commands: HashMap<String, (Uuid, Vec<CommandEntryState>)>,
    pub(super) mounted_panes: HashMap<Uuid, MountedPaneState>,
    pub(super) pending_actions: HashMap<String, Vec<String>>,
    pub(super) notification_rates: HashMap<String, VecDeque<Instant>>,
    pub(super) service_providers: HashMap<String, (String, Uuid)>,
    pub(super) service_subscriptions: HashMap<String, Vec<ServiceSubscription>>,
    pub(super) remote_service_subscriptions: HashMap<(Uuid, String), Vec<ServiceSubscription>>,
    pub(super) external_service_subs: HashMap<String, Vec<ExternalServiceSubscription>>,
    pub(super) next_external_sub_id: u64,
    pub(super) pending_service_calls: HashMap<String, PendingServiceCall>,
    pub(super) service_event_seq: u64,
    events_version: corvid_async::watch::Sender<u64>,
    events_tx: async_channel::Sender<ExtensionHostEvent>,
}

impl ServerInner {
    pub(super) fn bump_events(&self) {
        self.events_version
            .send_modify(|version| *version = version.wrapping_add(1));
    }
}

#[derive(Clone)]
pub struct ExtensionServerHandle {
    pub(super) storage: Arc<PluginStorageStore>,
    events_version: corvid_async::watch::Sender<u64>,
    pub(super) cmd_tx: async_channel::Sender<actor::ActorOp>,
}

impl ExtensionServerHandle {
    pub fn subscribe_events(&self) -> corvid_async::watch::Receiver<u64> {
        self.events_version.subscribe()
    }
}

mod actor;
mod peer;
mod rpc;
mod service_bus;

use peer::serve_peer;

pub struct ExtensionServer {
    runtime_dir: PathBuf,
    host_id: Uuid,
    epoch: Uuid,
    handle: ExtensionServerHandle,
}

impl ExtensionServer {
    pub fn new(
        runtime_dir: &Path,
        registry: ExtensionRegistry,
        host_id: Uuid,
        epoch: Uuid,
    ) -> Result<(
        Self,
        ExtensionServerHandle,
        async_channel::Receiver<ExtensionHostEvent>,
    )> {
        let storage_dir = runtime_dir
            .parent()
            .map(|parent| {
                let prefix = runtime_dir
                    .file_name()
                    .and_then(|name| name.to_str())
                    .filter(|name| !name.is_empty())
                    .unwrap_or("ext");
                parent.join(format!("{prefix}-plugin-storage"))
            })
            .unwrap_or_else(|| runtime_dir.join("plugin-storage"));
        let (server, handle, events) =
            Self::new_with_storage_dir(runtime_dir, &storage_dir, registry, host_id, epoch)?;
        handle.set_require_auth_token(false);
        Ok((server, handle, events))
    }

    pub fn new_with_storage_dir(
        runtime_dir: &Path,
        storage_dir: &Path,
        registry: ExtensionRegistry,
        host_id: Uuid,
        epoch: Uuid,
    ) -> Result<(
        Self,
        ExtensionServerHandle,
        async_channel::Receiver<ExtensionHostEvent>,
    )> {
        ensure_runtime_dir(runtime_dir)?;
        let storage = Arc::new(
            PluginStorageStore::new(storage_dir.to_path_buf())
                .map_err(|fault| anyhow::anyhow!("{}", fault.message))?,
        );
        let (events_tx, events_rx) = async_channel::bounded(EVENT_QUEUE_LIMIT);
        let (events_version, _) = corvid_async::watch::channel(0u64);
        let cmd_tx = actor::spawn_server_actor(ServerInner {
            host_id,
            registry,
            mediator: Arc::new(UnavailableMediator),
            hub: None,
            plugin_tokens: HashMap::new(),
            require_auth_token: true,
            inflight_bg_rpcs_global: 0,
            inflight_bg_rpcs_by_plugin: HashMap::new(),
            peers: HashMap::new(),
            dynamic_commands: HashMap::new(),
            mounted_panes: HashMap::new(),
            pending_actions: HashMap::new(),
            notification_rates: HashMap::new(),
            service_providers: HashMap::new(),
            service_subscriptions: HashMap::new(),
            remote_service_subscriptions: HashMap::new(),
            external_service_subs: HashMap::new(),
            next_external_sub_id: 1,
            pending_service_calls: HashMap::new(),
            service_event_seq: 0,
            events_version: events_version.clone(),
            events_tx,
        });
        let handle = ExtensionServerHandle {
            storage,
            events_version,
            cmd_tx,
        };
        let server = Self {
            runtime_dir: runtime_dir.to_path_buf(),
            host_id,
            epoch,
            handle: handle.clone(),
        };
        Ok((server, handle, events_rx))
    }

    pub async fn run(
        self,
        stop: async_channel::Receiver<()>,
        ready: Option<async_channel::Sender<()>>,
    ) -> Result<()> {
        if !matches!(stop.try_recv(), Err(async_channel::TryRecvError::Empty)) {
            return Ok(());
        }
        let listener = corvid_async::select! {
            _ = stop.recv() => return Ok(()),
            bound = LocalListener::bind_runtime(&self.runtime_dir, LocalRole::Extension) => bound?,
        };
        let cancel = CancelToken::new();
        let stop_cancel = cancel.clone();
        let stop_watcher = corvid_async::task::spawn(async move {
            let _ = stop.recv().await;
            stop_cancel.cancel();
        });
        if let Some(tx) = ready {
            let _ = tx.try_send(());
        }

        let active_peers = Arc::new(AtomicUsize::new(0));
        let handle = self.handle;
        let host_id = self.host_id.to_string();
        let epoch = self.epoch.to_string();
        let mut peer_tasks: Vec<corvid_async::task::JoinHandle<()>> = Vec::new();
        let accept_result = accept_loop(&listener, &cancel, |stream| {
            if active_peers.load(Ordering::Relaxed) >= MAX_PEERS {
                return;
            }
            peer_tasks.retain(|task| !task.is_finished());
            let peers = Arc::clone(&active_peers);
            peers.fetch_add(1, Ordering::Relaxed);
            let handle = handle.clone();
            let host_id = host_id.clone();
            let epoch = epoch.clone();
            let peer_cancel = cancel.clone();
            peer_tasks.push(corvid_async::task::spawn(async move {
                let fut = serve_peer(stream, &host_id, &epoch, handle, peer_cancel.clone());
                #[cfg(windows)]
                let fut = fut.with_cancel(peer_cancel);
                let _ = fut.await;
                peers.fetch_sub(1, Ordering::Relaxed);
            }));
        })
        .await;

        cancel.cancel();
        stop_watcher.abort();
        let _ = stop_watcher.await;
        let _ = compio::time::timeout(std::time::Duration::from_secs(1), async {
            for task in &mut peer_tasks {
                let _ = task.await;
            }
        })
        .await;
        for task in peer_tasks {
            if !task.is_finished() {
                task.abort();
            }
        }
        accept_result
    }
}

async fn accept_loop(
    listener: &LocalListener,
    cancel: &CancelToken,
    mut on_accept: impl FnMut(ExtensionServerStream),
) -> Result<()> {
    #[cfg(windows)]
    {
        loop {
            if cancel.is_cancelled() {
                return Ok(());
            }
            let mut accept = std::pin::pin!(listener.accept().with_cancel(cancel.clone()));
            corvid_async::select! {
                _ = cancel.clone().wait() => {
                    let _ = compio::time::timeout(
                        std::time::Duration::from_millis(500),
                        &mut accept,
                    )
                    .await;
                    return Ok(());
                }
                accepted = &mut accept => match accepted {
                    Ok(stream) => on_accept(stream),
                    Err(_) if cancel.is_cancelled() => return Ok(()),
                    Err(error) => return Err(error),
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        loop {
            if cancel.is_cancelled() {
                return Ok(());
            }
            let stream = corvid_async::select! {
                _ = cancel.clone().wait() => return Ok(()),
                accepted = listener.accept() => accepted?,
            };
            on_accept(stream);
        }
    }
}
