use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use compio::io::util::Splittable;
use compio::runtime::spawn;
use compio::time::timeout;
use corvid_hub::{
    HubActionHandler, HubHandle, MAX_HUB_EVENTS_PER_BATCH, SubscriberEvent, wire as hub_wire,
};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    AgentRestoreMode, HubActionResult, HubAgentList, HubAttentionList, HubEventBatch, HubHostList,
    HubTopic, InvokePluginAction, OpenPluginSurface, PluginRegistered, PluginStorageResult, Pong,
    RetirePlugin, ScmPrQueryRequest, ScmPrQueryResponse, ServiceCallRequest, ServiceEventBatch,
    ServiceEventItem, ServiceProviderChanged, ServiceRegistered, ServiceResponse,
    WorkspaceGitQueryRequest, WorkspaceGitQueryResponse, WorkspaceListDirRequest,
    WorkspaceListDirResponse, WorkspaceReadFileRequest, WorkspaceReadFileResponse,
};
use corvid_protocol::{
    COMMAND_TIMEOUT, CompioFrameReader, CompioFrameWriter, DESKTOP_FOCUS_TARGET_CAPABILITY,
    EXTENSION_HOST_CAPABILITY, EXTENSION_SERVICE_BUS_CAPABILITY, FrameRole, HUB_ACTIONS_CAPABILITY,
    HUB_EVENTS_CAPABILITY, MAX_SERVICE_PAYLOAD_BYTES, MAX_SERVICE_TOPICS_PER_SUB,
    MAX_SERVICES_PER_PLUGIN, PeerRole, ProtocolFault, Session, accept_hello, valid_plugin_launcher,
    valid_service_id, valid_service_method, valid_service_topic, valid_toolbar_item,
};
use uuid::Uuid;

use crate::host::{ExtensionRegistry, ToolbarItemState};
use crate::http_proxy::execute_http_proxy;
use crate::permissions::PluginPermission;
use crate::storage::PluginStorageStore;

const MAX_PEERS: usize = 32;
const OUTBOUND_QUEUE_LIMIT: usize = 32;
const EVENT_QUEUE_LIMIT: usize = 128;
const MAX_PENDING_ACTIONS_PER_PLUGIN: usize = 8;
const MAX_PENDING_SERVICE_CALLS_PER_PEER: usize = 16;
const MAX_SUBSCRIBERS_PER_SERVICE: usize = 32;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub type ExtensionServerStream = compio::net::UnixStream;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub type ExtensionClientStream = compio::net::UnixStream;

#[cfg(windows)]
pub type ExtensionServerStream = compio::runtime::fd::AsyncFd<std::os::windows::io::OwnedHandle>;
#[cfg(windows)]
pub type ExtensionClientStream = compio::fs::named_pipe::NamedPipeClient;

#[cfg(any(target_os = "linux", target_os = "macos"))]
struct ExtensionRuntime(corvid_protocol::unix::RuntimeDir);

#[cfg(windows)]
struct ExtensionRuntime(corvid_protocol::windows::StateDirectory);

impl ExtensionRuntime {
    fn create_all(path: &Path) -> Result<Self> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            Ok(Self(corvid_protocol::unix::RuntimeDir::create_all(path)?))
        }
        #[cfg(windows)]
        {
            Ok(Self(corvid_protocol::windows::StateDirectory::create_all(
                path,
            )?))
        }
    }
}

pub async fn connect_extension(runtime_dir: &Path) -> Result<ExtensionClientStream> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        corvid_protocol::unix::RuntimeDir::open(runtime_dir)?
            .connect_compio(corvid_protocol::unix::SocketRole::Extension)
            .await
    }
    #[cfg(windows)]
    {
        corvid_protocol::windows::DaemonPipe::Extension
            .connect_compio(runtime_dir)
            .await
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginLauncherItemState {
    pub id: String,
    pub label: String,
    pub detail: Option<String>,
    pub provider_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginLauncherState {
    pub plugin_id: String,
    pub title: String,
    pub subtitle: Option<String>,
    pub leader_key: Option<String>,
    pub items: Vec<PluginLauncherItemState>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionRestoreRequest {
    pub plugin_id: String,
    pub workspace_id: String,
    pub pane_id: Option<String>,
    pub mode: i32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExtensionHostEvent {
    PluginConnected {
        plugin_id: String,
        granted_permissions: Vec<PluginPermission>,
    },
    PluginDisconnected {
        plugin_id: String,
    },
    ToolbarUpserted(ToolbarItemState),
    ToolbarRemoved {
        plugin_id: String,
        item_id: String,
    },
    FocusRequested {
        plugin_id: String,
        host_id: Uuid,
        remote_epoch: Uuid,
        agent_run_id: Option<Uuid>,
        pane_id: Option<Uuid>,
    },
    LauncherPresented(PluginLauncherState),
    SessionRestoreRequested(SessionRestoreRequest),
}

enum OutboundCommand {
    InvokeAction {
        action_id: String,
    },
    OpenSurface {
        host_id: Option<String>,
        controller_id: Option<String>,
        register_desktop: bool,
    },
    Retire {
        controller_id: Option<String>,
        close_session: bool,
    },
    ServiceCall(ServiceCallRequest),
    ServiceEvents(ServiceEventBatch),
    HubEvents(HubEventBatch),
    ServiceProviderChanged(ServiceProviderChanged),
}

struct ReplyCommand {
    request_id: Option<String>,
    body: Box<Body>,
}

type OutboundPair = (async_channel::Sender<OutboundCommand>, OutboundCommand);
type ReplyPair = (async_channel::Sender<ReplyCommand>, ReplyCommand);

struct PeerEntry {
    generation: Uuid,
    tx: async_channel::Sender<OutboundCommand>,
    reply_tx: async_channel::Sender<ReplyCommand>,
}

struct ServiceSubscription {
    plugin_id: String,
    generation: Uuid,
    topics: BTreeSet<String>,
}

struct PendingServiceCall {
    caller_plugin_id: String,
    caller_generation: Uuid,
    caller_request_id: Option<String>,
    provider_plugin_id: String,
    provider_generation: Uuid,
}

pub trait ExtensionHostMediator: Send + Sync {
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
    fn scm_pr_query(&self, req: ScmPrQueryRequest) -> Result<ScmPrQueryResponse, ProtocolFault>;
}

pub struct UnavailableMediator;

impl ExtensionHostMediator for UnavailableMediator {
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

    fn scm_pr_query(&self, _req: ScmPrQueryRequest) -> Result<ScmPrQueryResponse, ProtocolFault> {
        Err(ProtocolFault::new(
            "UnsupportedCapability",
            "workspace mediation is unavailable on this host",
        ))
    }
}

struct ServerInner {
    registry: ExtensionRegistry,
    storage: Arc<PluginStorageStore>,
    mediator: Arc<dyn ExtensionHostMediator>,
    hub: Option<(HubHandle, Arc<dyn HubActionHandler>)>,
    plugin_tokens: HashMap<String, String>,
    require_auth_token: bool,
    inflight_bg_rpcs: Arc<AtomicUsize>,
    peers: HashMap<String, PeerEntry>,
    pending_actions: HashMap<String, Vec<String>>,
    service_providers: HashMap<String, (String, Uuid)>,
    service_subscriptions: HashMap<String, Vec<ServiceSubscription>>,
    pending_service_calls: HashMap<String, PendingServiceCall>,
    service_event_seq: u64,
    events_tx: async_channel::Sender<ExtensionHostEvent>,
}

#[derive(Clone)]
pub struct ExtensionServerHandle {
    inner: Arc<Mutex<ServerInner>>,
}

impl ExtensionServerHandle {
    pub fn set_mediator(&self, mediator: Arc<dyn ExtensionHostMediator>) {
        self.inner.lock().unwrap().mediator = mediator;
    }

    pub fn set_hub(&self, handle: HubHandle, actions: Arc<dyn HubActionHandler>) {
        self.inner.lock().unwrap().hub = Some((handle, actions));
    }

    pub fn set_require_auth_token(&self, required: bool) {
        self.inner.lock().unwrap().require_auth_token = required;
    }

    pub fn issue_plugin_token(&self, plugin_id: &str) -> String {
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        self.inner
            .lock()
            .unwrap()
            .plugin_tokens
            .insert(plugin_id.to_owned(), token.clone());
        token
    }

    pub fn get_or_issue_plugin_token(&self, plugin_id: &str) -> String {
        let mut inner = self.inner.lock().unwrap();
        if let Some(existing) = inner.plugin_tokens.get(plugin_id) {
            return existing.clone();
        }
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        inner
            .plugin_tokens
            .insert(plugin_id.to_owned(), token.clone());
        token
    }

    pub fn revoke_plugin_token(&self, plugin_id: &str) {
        self.inner.lock().unwrap().plugin_tokens.remove(plugin_id);
    }

    pub fn with_registry<R>(&self, f: impl FnOnce(&mut ExtensionRegistry) -> R) -> R {
        let mut inner = self.inner.lock().unwrap();
        f(&mut inner.registry)
    }

    pub fn registry_clone(&self) -> ExtensionRegistry {
        self.inner.lock().unwrap().registry.clone()
    }

    pub fn replace_registry(&self, mut registry: ExtensionRegistry) {
        let (retire_txs, service_outbound, service_replies): (
            Vec<async_channel::Sender<OutboundCommand>>,
            Vec<OutboundPair>,
            Vec<ReplyPair>,
        ) = {
            let mut inner = self.inner.lock().unwrap();
            let retired_ids: HashSet<String> = inner
                .peers
                .keys()
                .filter(|plugin_id| {
                    if !registry.is_enabled(plugin_id) {
                        return true;
                    }
                    let old_manifest = inner
                        .registry
                        .plugins()
                        .iter()
                        .find(|p| p.manifest.id == **plugin_id)
                        .map(|p| &p.manifest);
                    let new_manifest = registry
                        .plugins()
                        .iter()
                        .find(|p| p.manifest.id == **plugin_id)
                        .map(|p| &p.manifest);
                    match (old_manifest, new_manifest) {
                        (Some(old_m), Some(new_m)) => {
                            old_m.permissions != new_m.permissions
                                || old_m.provides != new_m.provides
                                || old_m.requires != new_m.requires
                                || old_m.sandbox != new_m.sandbox
                                || old_m.effective_sandbox_profile()
                                    != new_m.effective_sandbox_profile()
                        }
                        _ => true,
                    }
                })
                .cloned()
                .collect();
            let connected: HashSet<String> = inner
                .peers
                .iter()
                .filter(|(id, peer)| !peer.tx.is_closed() && !retired_ids.contains(*id))
                .map(|(id, _)| id.clone())
                .collect();
            registry.preserve_live_toolbar_items_from(&inner.registry, &connected);
            inner
                .pending_actions
                .retain(|plugin_id, _| registry.is_enabled(plugin_id));
            inner.registry = registry;
            let mut retire_txs = Vec::new();
            let mut outbound = Vec::new();
            let mut replies = Vec::new();
            for id in retired_ids {
                if let Some(peer) = inner.peers.remove(&id) {
                    let (out, reps) = cleanup_peer_services(&mut inner, &id, peer.generation);
                    outbound.extend(out);
                    replies.extend(reps);
                    retire_txs.push(peer.tx);
                }
            }
            (retire_txs, outbound, replies)
        };
        for (tx, cmd) in service_outbound {
            let _ = tx.try_send(cmd);
        }
        for (tx, rep) in service_replies {
            let _ = tx.try_send(rep);
        }
        for tx in retire_txs {
            let _ = tx.try_send(OutboundCommand::Retire {
                controller_id: None,
                close_session: true,
            });
        }
    }

    pub fn invoke_or_queue_action(&self, plugin_id: &str, action_id: String) -> Result<bool> {
        let tx = {
            let mut inner = self.inner.lock().unwrap();
            anyhow::ensure!(
                inner.registry.is_enabled(plugin_id),
                "plugin '{plugin_id}' is not enabled"
            );
            if let Some(peer) = inner
                .peers
                .get(plugin_id)
                .filter(|peer| !peer.tx.is_closed())
            {
                Some(peer.tx.clone())
            } else {
                let queue = inner
                    .pending_actions
                    .entry(plugin_id.to_owned())
                    .or_default();
                if queue.len() >= MAX_PENDING_ACTIONS_PER_PLUGIN {
                    queue.remove(0);
                }
                queue.push(action_id);
                return Ok(false);
            }
        };
        if let Some(tx) = tx {
            tx.try_send(OutboundCommand::InvokeAction { action_id })
                .map_err(|_| {
                    anyhow::anyhow!("plugin '{plugin_id}' command queue is full or closed")
                })?;
        }
        Ok(true)
    }

    pub fn registry_snapshot(&self) -> Vec<ToolbarItemState> {
        self.inner.lock().unwrap().registry.toolbar_items().to_vec()
    }

    pub fn is_connected(&self, plugin_id: &str) -> bool {
        let inner = self.inner.lock().unwrap();
        inner
            .peers
            .get(plugin_id)
            .is_some_and(|peer| !peer.tx.is_closed())
    }

    pub fn invoke_action(&self, plugin_id: &str, action_id: String) -> Result<()> {
        self.send_to(plugin_id, OutboundCommand::InvokeAction { action_id })
    }

    pub fn open_surface(
        &self,
        plugin_id: &str,
        host_id: Option<String>,
        controller_id: Option<String>,
        register_desktop: bool,
    ) -> Result<()> {
        self.send_to(
            plugin_id,
            OutboundCommand::OpenSurface {
                host_id,
                controller_id,
                register_desktop,
            },
        )
    }

    pub fn retire_plugin(&self, plugin_id: &str, controller_id: Option<String>) -> Result<()> {
        self.send_to(
            plugin_id,
            OutboundCommand::Retire {
                controller_id,
                close_session: false,
            },
        )
    }

    pub fn retire_all(&self) -> HashSet<String> {
        type PeerSenderList = Vec<(String, async_channel::Sender<OutboundCommand>)>;
        let (peers, service_outbound, service_replies): (
            PeerSenderList,
            Vec<OutboundPair>,
            Vec<ReplyPair>,
        ) = {
            let mut inner = self.inner.lock().unwrap();
            let drained: Vec<(String, PeerEntry)> = inner.peers.drain().collect();
            let mut outbound = Vec::new();
            let mut replies = Vec::new();
            let mut peers = Vec::with_capacity(drained.len());
            for (id, peer) in drained {
                let (out, reps) = cleanup_peer_services(&mut inner, &id, peer.generation);
                outbound.extend(out);
                replies.extend(reps);
                peers.push((id, peer.tx));
            }
            (peers, outbound, replies)
        };
        for (tx, cmd) in service_outbound {
            let _ = tx.try_send(cmd);
        }
        for (tx, rep) in service_replies {
            let _ = tx.try_send(rep);
        }
        let mut notified = HashSet::new();
        for (id, tx) in peers {
            if tx
                .try_send(OutboundCommand::Retire {
                    controller_id: None,
                    close_session: true,
                })
                .is_ok()
            {
                notified.insert(id);
            }
        }
        notified
    }

    fn complete_service_call(
        &self,
        provider_plugin_id: &str,
        provider_generation: Uuid,
        mut resp: ServiceResponse,
    ) {
        if resp.payload_json.len() > MAX_SERVICE_PAYLOAD_BYTES {
            resp.ok = false;
            resp.payload_json.clear();
            resp.error_code = Some("InvalidArgument".to_owned());
            resp.error_message = Some(format!(
                "service response payload exceeds {MAX_SERVICE_PAYLOAD_BYTES} bytes"
            ));
        }
        let outbound = {
            let mut inner = self.inner.lock().unwrap();
            let Some(existing) = inner.pending_service_calls.get(&resp.call_id) else {
                return;
            };
            if existing.provider_plugin_id != provider_plugin_id
                || existing.provider_generation != provider_generation
            {
                return;
            }
            let call = inner
                .pending_service_calls
                .remove(&resp.call_id)
                .expect("checked above");
            inner
                .peers
                .get(&call.caller_plugin_id)
                .filter(|peer| {
                    peer.generation == call.caller_generation && !peer.reply_tx.is_closed()
                })
                .map(|peer| {
                    (
                        peer.reply_tx.clone(),
                        ReplyCommand {
                            request_id: call.caller_request_id,
                            body: Box::new(Body::ServiceResponse(resp)),
                        },
                    )
                })
        };
        if let Some((tx, cmd)) = outbound {
            let _ = tx.try_send(cmd);
        }
    }

    fn expire_service_call(&self, call_id: &str) {
        let outbound = {
            let mut inner = self.inner.lock().unwrap();
            let Some(call) = inner.pending_service_calls.remove(call_id) else {
                return;
            };
            inner
                .peers
                .get(&call.caller_plugin_id)
                .filter(|peer| {
                    peer.generation == call.caller_generation && !peer.reply_tx.is_closed()
                })
                .map(|peer| {
                    (
                        peer.reply_tx.clone(),
                        ReplyCommand {
                            request_id: call.caller_request_id,
                            body: Box::new(Body::Error(
                                ProtocolFault::new("Timeout", "service call timed out").into_wire(),
                            )),
                        },
                    )
                })
        };
        if let Some((tx, cmd)) = outbound {
            let _ = tx.try_send(cmd);
        }
    }

    fn send_to(&self, plugin_id: &str, cmd: OutboundCommand) -> Result<()> {
        let tx = {
            let inner = self.inner.lock().unwrap();
            inner
                .peers
                .get(plugin_id)
                .map(|peer| peer.tx.clone())
                .with_context(|| format!("plugin '{plugin_id}' is not connected"))?
        };
        tx.try_send(cmd)
            .map_err(|_| anyhow::anyhow!("plugin '{plugin_id}' command queue is full or closed"))
    }
}

pub struct ExtensionServer {
    runtime: ExtensionRuntime,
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
        let runtime = ExtensionRuntime::create_all(runtime_dir)?;
        let storage = Arc::new(
            PluginStorageStore::new(storage_dir.to_path_buf())
                .map_err(|fault| anyhow::anyhow!("{}", fault.message))?,
        );
        let (events_tx, events_rx) = async_channel::bounded(EVENT_QUEUE_LIMIT);
        let handle = ExtensionServerHandle {
            inner: Arc::new(Mutex::new(ServerInner {
                registry,
                storage,
                mediator: Arc::new(UnavailableMediator),
                hub: None,
                plugin_tokens: HashMap::new(),
                require_auth_token: true,
                inflight_bg_rpcs: Arc::new(AtomicUsize::new(0)),
                peers: HashMap::new(),
                pending_actions: HashMap::new(),
                service_providers: HashMap::new(),
                service_subscriptions: HashMap::new(),
                pending_service_calls: HashMap::new(),
                service_event_seq: 0,
                events_tx,
            })),
        };
        let server = Self {
            runtime,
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
        let active_peers = Arc::new(AtomicUsize::new(0));
        let handle = self.handle;
        let host_id = self.host_id.to_string();
        let epoch = self.epoch.to_string();
        accept_loop(&self.runtime, stop, ready, |stream| {
            if active_peers.load(Ordering::Relaxed) >= MAX_PEERS {
                return;
            }
            let peers = Arc::clone(&active_peers);
            peers.fetch_add(1, Ordering::Relaxed);
            let handle = handle.clone();
            let host_id = host_id.clone();
            let epoch = epoch.clone();
            spawn(async move {
                let _ = serve_peer(stream, &host_id, &epoch, handle).await;
                peers.fetch_sub(1, Ordering::Relaxed);
            })
            .detach();
        })
        .await
    }
}

async fn accept_loop(
    runtime: &ExtensionRuntime,
    stop: async_channel::Receiver<()>,
    ready: Option<async_channel::Sender<()>>,
    mut on_accept: impl FnMut(ExtensionServerStream),
) -> Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let instance = runtime.0.lock_instance()?;
        let listener = instance
            .bind_compio(corvid_protocol::unix::SocketRole::Extension)
            .await?;
        if let Some(tx) = ready {
            let _ = tx.try_send(());
        }
        loop {
            let stream = corvid_async::select! {
                _ = stop.recv() => break,
                accepted = listener.accept() => accepted?,
            };
            let Some(stream) = stream else {
                continue;
            };
            on_accept(stream);
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        let _instance = runtime.0.lock_instance()?;
        let mut listener =
            corvid_protocol::windows::DaemonPipe::Extension.bind_compio(&runtime.0)?;
        if let Some(tx) = ready {
            let _ = tx.try_send(());
        }
        loop {
            let stream = corvid_async::select! {
                _ = stop.recv() => break,
                accepted = listener.accept() => accepted?,
            };
            on_accept(stream);
        }
        Ok(())
    }
}

async fn serve_peer(
    stream: ExtensionServerStream,
    host_id: &str,
    epoch: &str,
    handle: ExtensionServerHandle,
) -> Result<()> {
    let (read, write) = stream.split();
    let mut writer = timeout(
        COMMAND_TIMEOUT,
        CompioFrameWriter::start(write, FrameRole::StructuredOnly),
    )
    .await
    .context("Extension writer preamble timed out")??;
    let mut reader = timeout(
        COMMAND_TIMEOUT,
        CompioFrameReader::start(read, FrameRole::StructuredOnly),
    )
    .await
    .context("Extension reader preamble timed out")??;

    let hello = timeout(COMMAND_TIMEOUT, reader.next_envelope())
        .await
        .context("Extension Hello timed out")??
        .context("missing Extension Hello")?;
    let (session, reply) = match accept_hello(
        &hello,
        PeerRole::Extension,
        host_id,
        epoch,
        &[
            EXTENSION_HOST_CAPABILITY,
            EXTENSION_SERVICE_BUS_CAPABILITY,
            DESKTOP_FOCUS_TARGET_CAPABILITY,
            HUB_EVENTS_CAPABILITY,
            HUB_ACTIONS_CAPABILITY,
        ],
    ) {
        Ok(accepted) => accepted,
        Err(fault) => {
            let err_env = corvid_protocol::wire::Envelope {
                protocol_major: corvid_protocol::PROTOCOL_MAJOR,
                protocol_minor: corvid_protocol::PROTOCOL_MINOR,
                request_id: hello.request_id,
                body: Some(Body::Error(fault.into_wire())),
                ..Default::default()
            };
            let _ = writer.envelope(&err_env).await;
            return Ok(());
        }
    };
    writer.envelope(&reply).await?;

    // First message must be RegisterPlugin.
    let reg_req = timeout(COMMAND_TIMEOUT, reader.next_envelope())
        .await
        .context("RegisterPlugin timed out")??
        .context("missing RegisterPlugin")?;
    let reg_req_id = reg_req.request_id.clone();
    let reg = match session.validate_request(&reg_req) {
        Ok(Body::RegisterPlugin(reg)) => reg,
        Ok(_) => {
            let fault = ProtocolFault::new("InvalidArgument", "first RPC must be RegisterPlugin");
            send_reply(
                &session,
                &mut writer,
                reg_req_id,
                Body::Error(fault.into_wire()),
            )
            .await?;
            return Ok(());
        }
        Err(fault) => {
            send_reply(
                &session,
                &mut writer,
                reg_req_id,
                Body::Error(fault.into_wire()),
            )
            .await?;
            return Ok(());
        }
    };

    fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
        if a.len() != b.len() {
            return false;
        }
        let mut diff = 0u8;
        for (&x, &y) in a.iter().zip(b.iter()) {
            diff |= x ^ y;
        }
        diff == 0
    }

    let plugin_id = reg.plugin_id.clone();
    let generation = Uuid::new_v4();
    let (cmd_tx, cmd_rx) = async_channel::bounded(OUTBOUND_QUEUE_LIMIT);
    let (reply_tx, reply_rx) = async_channel::unbounded::<ReplyCommand>();
    enum RegistrationDecision {
        Accepted {
            granted: Vec<PluginPermission>,
            pending_actions: Vec<String>,
            cleanup_outbound: Vec<OutboundPair>,
            cleanup_replies: Vec<ReplyPair>,
            replaced_peer_tx: Option<async_channel::Sender<OutboundCommand>>,
        },
        Unauthorized,
        Disabled,
        Unknown,
    }
    let decision = {
        let mut inner = handle.inner.lock().unwrap();
        let manifest_perms = inner
            .registry
            .plugins()
            .iter()
            .find(|p| p.manifest.id == plugin_id)
            .map(|p| p.manifest.permissions.clone());
        match manifest_perms {
            None => RegistrationDecision::Unknown,
            Some(_) if !inner.registry.is_enabled(&plugin_id) => RegistrationDecision::Disabled,
            Some(manifest_perms) => {
                let expected_token = inner.plugin_tokens.get(&plugin_id).map(String::as_bytes);
                let token_ok = match (inner.require_auth_token, expected_token) {
                    (_, Some(expected)) => reg
                        .auth_token
                        .as_deref()
                        .is_some_and(|provided| constant_time_eq(provided.as_bytes(), expected)),
                    (true, None) => false,
                    (false, None) => true,
                };
                if !token_ok {
                    RegistrationDecision::Unauthorized
                } else {
                    let granted: Vec<PluginPermission> = if reg.requested_permissions.is_empty() {
                        manifest_perms.iter().copied().collect()
                    } else {
                        manifest_perms
                            .iter()
                            .copied()
                            .filter(|perm| {
                                reg.requested_permissions.iter().any(|r| r == perm.as_str())
                            })
                            .collect()
                    };
                    let old_peer = inner.peers.insert(
                        plugin_id.clone(),
                        PeerEntry {
                            generation,
                            tx: cmd_tx.clone(),
                            reply_tx: reply_tx.clone(),
                        },
                    );
                    let (cleanup_outbound, cleanup_replies, replaced_peer_tx) =
                        if let Some(old) = old_peer {
                            let (out, reps) =
                                cleanup_peer_services(&mut inner, &plugin_id, old.generation);
                            (out, reps, Some(old.tx))
                        } else {
                            (Vec::new(), Vec::new(), None)
                        };
                    let pending_actions =
                        inner.pending_actions.remove(&plugin_id).unwrap_or_default();
                    let _ = inner
                        .events_tx
                        .try_send(ExtensionHostEvent::PluginConnected {
                            plugin_id: plugin_id.clone(),
                            granted_permissions: granted.clone(),
                        });
                    RegistrationDecision::Accepted {
                        granted,
                        pending_actions,
                        cleanup_outbound,
                        cleanup_replies,
                        replaced_peer_tx,
                    }
                }
            }
        }
    };
    let (granted, pending_actions, cleanup_outbound, cleanup_replies, replaced_peer_tx) =
        match decision {
            RegistrationDecision::Accepted {
                granted,
                pending_actions,
                cleanup_outbound,
                cleanup_replies,
                replaced_peer_tx,
            } => (
                granted,
                pending_actions,
                cleanup_outbound,
                cleanup_replies,
                replaced_peer_tx,
            ),
            RegistrationDecision::Unauthorized => {
                let fault = ProtocolFault::new(
                    "Unauthorized",
                    "invalid or missing plugin authentication token",
                );
                send_reply(
                    &session,
                    &mut writer,
                    reg_req_id,
                    Body::Error(fault.into_wire()),
                )
                .await?;
                return Ok(());
            }
            RegistrationDecision::Disabled => {
                let fault = ProtocolFault::new(
                    "PluginDisabled",
                    &format!("plugin '{plugin_id}' is disabled"),
                );
                send_reply(
                    &session,
                    &mut writer,
                    reg_req_id,
                    Body::Error(fault.into_wire()),
                )
                .await?;
                return Ok(());
            }
            RegistrationDecision::Unknown => {
                let fault =
                    ProtocolFault::new("UnknownPlugin", &format!("unknown plugin '{plugin_id}'"));
                send_reply(
                    &session,
                    &mut writer,
                    reg_req_id,
                    Body::Error(fault.into_wire()),
                )
                .await?;
                return Ok(());
            }
        };
    let granted_set: BTreeSet<PluginPermission> = granted.iter().copied().collect();

    for (tx, cmd) in cleanup_outbound {
        let _ = tx.try_send(cmd);
    }
    for (tx, rep) in cleanup_replies {
        let _ = tx.try_send(rep);
    }
    if let Some(old_tx) = replaced_peer_tx {
        let _ = old_tx.try_send(OutboundCommand::Retire {
            controller_id: None,
            close_session: true,
        });
    }

    send_reply(
        &session,
        &mut writer,
        reg_req_id,
        Body::PluginRegistered(PluginRegistered {
            plugin_id: plugin_id.clone(),
            granted_permissions: granted.iter().map(|p| p.as_str().to_owned()).collect(),
        }),
    )
    .await?;

    for action_id in pending_actions {
        let _ = cmd_tx.try_send(OutboundCommand::InvokeAction { action_id });
    }

    let (in_tx, in_rx) = async_channel::bounded::<Option<corvid_protocol::wire::Envelope>>(8);
    let reader_task = corvid_async::task::spawn(async move {
        while let Ok(Some(env)) = reader.next_envelope().await {
            if in_tx.send(Some(env)).await.is_err() {
                return;
            }
        }
        let _ = in_tx.send(None).await;
    });

    let mut hub_sub: Option<(
        HubHandle,
        Arc<std::sync::atomic::AtomicU64>,
        corvid_async::task::JoinHandle<()>,
    )> = None;
    let mut next_server_req: u64 = 1;
    loop {
        corvid_async::select! {
            incoming = in_rx.recv() => {
                let Ok(Some(envelope)) = incoming else {
                    break;
                };
                if matches!(
                    envelope.body,
                    Some(Body::PluginSurfaceOpened(_) | Body::PluginRetired(_))
                ) {
                    session.validate_scope(&envelope)?;
                    continue;
                }
                if matches!(envelope.body, Some(Body::ServiceResponse(_))) {
                    session.validate_scope(&envelope)?;
                    if let Some(Body::ServiceResponse(resp)) = envelope.body {
                        handle.complete_service_call(&plugin_id, generation, resp);
                    }
                    continue;
                }
                let request_id = envelope.request_id.clone();
                let body = match session.validate_request(&envelope) {
                    Ok(body) => body,
                    Err(fault) => {
                        send_reply(&session, &mut writer, request_id, Body::Error(fault.into_wire())).await?;
                        continue;
                    }
                };
                if let Some(reply_body) = handle_rpc(
                    &handle,
                    &cmd_tx,
                    &reply_tx,
                    &mut hub_sub,
                    &plugin_id,
                    generation,
                    &granted_set,
                    request_id.clone(),
                    body.clone(),
                )
                .await
                {
                    send_reply(&session, &mut writer, request_id, reply_body).await?;
                }
            }
            reply = reply_rx.recv() => {
                let Ok(ReplyCommand { request_id, body }) = reply else {
                    break;
                };
                send_reply(&session, &mut writer, request_id, *body).await?;
            }
            outbound = cmd_rx.recv() => {
                let Ok(cmd) = outbound else {
                    break;
                };
                let req_id = format!("ext-host-{next_server_req}");
                next_server_req += 1;
                let body = match cmd {
                    OutboundCommand::InvokeAction { action_id } => {
                        Body::InvokePluginAction(InvokePluginAction {
                            plugin_id: plugin_id.clone(),
                            action_id,
                        })
                    }
                    OutboundCommand::OpenSurface {
                        host_id,
                        controller_id,
                        register_desktop,
                    } => Body::OpenPluginSurface(OpenPluginSurface {
                        plugin_id: plugin_id.clone(),
                        host_id,
                        controller_id,
                        register_desktop,
                    }),
                    OutboundCommand::Retire {
                        controller_id,
                        close_session,
                    } => {
                        let body = Body::RetirePlugin(RetirePlugin {
                            plugin_id: plugin_id.clone(),
                            controller_id,
                        });
                        send_reply(&session, &mut writer, Some(req_id), body).await?;
                        if close_session {
                            break;
                        }
                        continue;
                    }
                    OutboundCommand::ServiceCall(req) => Body::ServiceCallRequest(req),
                    OutboundCommand::ServiceEvents(batch) => Body::ServiceEventBatch(batch),
                    OutboundCommand::HubEvents(batch) => Body::HubEventBatch(batch),
                    OutboundCommand::ServiceProviderChanged(changed) => {
                        Body::ServiceProviderChanged(changed)
                    }
                };
                send_reply(&session, &mut writer, Some(req_id), body).await?;
            }
        }
    }
    if let Some((hub, sub_id, task)) = hub_sub.take() {
        hub.unsubscribe(sub_id.load(std::sync::atomic::Ordering::Acquire));
        task.abort();
        let _ = task.await;
    }
    drop(in_rx);
    reader_task.abort();
    let _ = reader_task.await;
    drop(writer);

    let (disconnect_outbound, disconnect_replies) = {
        let mut inner = handle.inner.lock().unwrap();
        if inner
            .peers
            .get(&plugin_id)
            .is_some_and(|peer| peer.generation == generation)
        {
            inner.peers.remove(&plugin_id);
            let (outbound, replies) = cleanup_peer_services(&mut inner, &plugin_id, generation);
            let _ = inner
                .events_tx
                .try_send(ExtensionHostEvent::PluginDisconnected { plugin_id });
            (outbound, replies)
        } else {
            (Vec::new(), Vec::new())
        }
    };
    for (tx, cmd) in disconnect_outbound {
        let _ = tx.try_send(cmd);
    }
    for (tx, rep) in disconnect_replies {
        let _ = tx.try_send(rep);
    }
    Ok(())
}

fn cleanup_peer_services(
    inner: &mut ServerInner,
    plugin_id: &str,
    generation: Uuid,
) -> (Vec<OutboundPair>, Vec<ReplyPair>) {
    let mut outbound = Vec::new();
    let mut replies = Vec::new();
    let owned_services: Vec<String> = inner
        .service_providers
        .iter()
        .filter(|(_, (owner_id, owner_gen))| owner_id == plugin_id && *owner_gen == generation)
        .map(|(svc, _)| svc.clone())
        .collect();
    for svc in owned_services {
        inner.service_providers.remove(&svc);
        if let Some(subs) = inner.service_subscriptions.get(&svc) {
            for sub in subs {
                if sub.plugin_id == plugin_id && sub.generation == generation {
                    continue;
                }
                if let Some(peer) = inner.peers.get(&sub.plugin_id)
                    && peer.generation == sub.generation
                    && !peer.tx.is_closed()
                {
                    outbound.push((
                        peer.tx.clone(),
                        OutboundCommand::ServiceProviderChanged(ServiceProviderChanged {
                            service_id: svc.clone(),
                            available: false,
                            provider_plugin_id: None,
                        }),
                    ));
                }
            }
        }
    }

    let failed_call_ids: Vec<String> = inner
        .pending_service_calls
        .iter()
        .filter(|(_, call)| {
            call.provider_plugin_id == plugin_id && call.provider_generation == generation
        })
        .map(|(call_id, _)| call_id.clone())
        .collect();
    for call_id in failed_call_ids {
        if let Some(call) = inner.pending_service_calls.remove(&call_id)
            && let Some(peer) = inner.peers.get(&call.caller_plugin_id)
            && peer.generation == call.caller_generation
            && !peer.reply_tx.is_closed()
        {
            replies.push((
                peer.reply_tx.clone(),
                ReplyCommand {
                    request_id: call.caller_request_id,
                    body: Box::new(Body::Error(
                        ProtocolFault::new("ServiceUnavailable", "service provider disconnected")
                            .into_wire(),
                    )),
                },
            ));
        }
    }

    inner.pending_service_calls.retain(|_, call| {
        !(call.caller_plugin_id == plugin_id && call.caller_generation == generation)
    });

    for subs in inner.service_subscriptions.values_mut() {
        subs.retain(|sub| !(sub.plugin_id == plugin_id && sub.generation == generation));
    }
    inner
        .service_subscriptions
        .retain(|_, subs| !subs.is_empty());

    (outbound, replies)
}

#[expect(clippy::too_many_arguments)]
async fn handle_rpc(
    handle: &ExtensionServerHandle,
    cmd_tx: &async_channel::Sender<OutboundCommand>,
    reply_tx: &async_channel::Sender<ReplyCommand>,
    hub_sub: &mut Option<(
        HubHandle,
        Arc<std::sync::atomic::AtomicU64>,
        corvid_async::task::JoinHandle<()>,
    )>,
    plugin_id: &str,
    generation: Uuid,
    granted: &BTreeSet<PluginPermission>,
    request_id: Option<String>,
    body: Body,
) -> Option<Body> {
    match body {
        Body::Ping(_) => Some(Body::Pong(Pong {})),
        Body::UpsertToolbarItem(item) => {
            if !granted.contains(&PluginPermission::UiToolbar) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted ui.toolbar permission",
                    )
                    .into_wire(),
                ));
            }
            if item.plugin_id != plugin_id || !valid_toolbar_item(&item) {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "invalid toolbar item or plugin_id")
                        .into_wire(),
                ));
            }
            let state = ToolbarItemState {
                plugin_id: item.plugin_id,
                item_id: item.item_id,
                label: item.label,
                badge_count: item.badge_count,
                highlighted: item.highlighted,
                action_id: item.action_id,
            };
            let mut inner = handle.inner.lock().unwrap();
            match inner.registry.upsert_toolbar_item(state.clone()) {
                Ok(()) => {
                    let _ = inner
                        .events_tx
                        .try_send(ExtensionHostEvent::ToolbarUpserted(state));
                    Some(Body::Pong(Pong {}))
                }
                Err(err) => Some(Body::Error(
                    ProtocolFault::new("PermissionDenied", &err.to_string()).into_wire(),
                )),
            }
        }
        Body::RemoveToolbarItem(rem) => {
            if !granted.contains(&PluginPermission::UiToolbar) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted ui.toolbar permission",
                    )
                    .into_wire(),
                ));
            }
            if rem.plugin_id != plugin_id {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "plugin_id mismatch").into_wire(),
                ));
            }
            let mut inner = handle.inner.lock().unwrap();
            match inner
                .registry
                .remove_toolbar_item(&rem.plugin_id, &rem.item_id)
            {
                Ok(removed) => {
                    if removed {
                        let _ = inner
                            .events_tx
                            .try_send(ExtensionHostEvent::ToolbarRemoved {
                                plugin_id: rem.plugin_id,
                                item_id: rem.item_id,
                            });
                    }
                    Some(Body::Pong(Pong {}))
                }
                Err(err) => Some(Body::Error(
                    ProtocolFault::new("PermissionDenied", &err.to_string()).into_wire(),
                )),
            }
        }
        Body::FocusDesktopTarget(focus) => {
            if !granted.contains(&PluginPermission::ActionFocus) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted action.focus permission",
                    )
                    .into_wire(),
                ));
            }
            let Ok(host_id) = Uuid::parse_str(&focus.host_id) else {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "invalid host_id").into_wire(),
                ));
            };
            let Ok(remote_epoch) = Uuid::parse_str(&focus.remote_epoch) else {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "invalid remote_epoch").into_wire(),
                ));
            };
            let agent_run_id = match focus.agent_run_id.as_deref() {
                Some(raw) => match Uuid::parse_str(raw) {
                    Ok(id) => Some(id),
                    Err(_) => {
                        return Some(Body::Error(
                            ProtocolFault::new("InvalidArgument", "invalid agent_run_id")
                                .into_wire(),
                        ));
                    }
                },
                None => None,
            };
            let pane_id = match focus.pane_id.as_deref() {
                Some(raw) => match Uuid::parse_str(raw) {
                    Ok(id) => Some(id),
                    Err(_) => {
                        return Some(Body::Error(
                            ProtocolFault::new("InvalidArgument", "invalid pane_id").into_wire(),
                        ));
                    }
                },
                None => None,
            };
            let inner = handle.inner.lock().unwrap();
            if let Err(err) = inner.registry.authorize_focus(plugin_id) {
                return Some(Body::Error(
                    ProtocolFault::new("PermissionDenied", &err.to_string()).into_wire(),
                ));
            }
            let _ = inner
                .events_tx
                .try_send(ExtensionHostEvent::FocusRequested {
                    plugin_id: plugin_id.to_owned(),
                    host_id,
                    remote_epoch,
                    agent_run_id,
                    pane_id,
                });
            Some(Body::Pong(Pong {}))
        }
        Body::PluginStorageGet(req) => {
            if !granted.contains(&PluginPermission::StoragePrivate) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted storage.private permission",
                    )
                    .into_wire(),
                ));
            }
            if req.plugin_id != plugin_id {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "plugin_id mismatch").into_wire(),
                ));
            }
            let storage = {
                let inner = handle.inner.lock().unwrap();
                if !inner
                    .registry
                    .has_permission(plugin_id, PluginPermission::StoragePrivate)
                {
                    return Some(Body::Error(
                        ProtocolFault::new(
                            "PermissionDenied",
                            "plugin lacks storage.private permission",
                        )
                        .into_wire(),
                    ));
                }
                Arc::clone(&inner.storage)
            };
            match storage.get(plugin_id, &req.key) {
                Ok(value) => Some(Body::PluginStorageResult(PluginStorageResult {
                    found: value.is_some(),
                    value,
                })),
                Err(fault) => Some(Body::Error(fault.into_wire())),
            }
        }
        Body::PluginStorageSet(req) => {
            if !granted.contains(&PluginPermission::StoragePrivate) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted storage.private permission",
                    )
                    .into_wire(),
                ));
            }
            if req.plugin_id != plugin_id {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "plugin_id mismatch").into_wire(),
                ));
            }
            let storage = {
                let inner = handle.inner.lock().unwrap();
                if !inner
                    .registry
                    .has_permission(plugin_id, PluginPermission::StoragePrivate)
                {
                    return Some(Body::Error(
                        ProtocolFault::new(
                            "PermissionDenied",
                            "plugin lacks storage.private permission",
                        )
                        .into_wire(),
                    ));
                }
                Arc::clone(&inner.storage)
            };
            match storage.set(plugin_id, &req.key, &req.value) {
                Ok(()) => Some(Body::PluginStorageResult(PluginStorageResult {
                    found: true,
                    value: None,
                })),
                Err(fault) => Some(Body::Error(fault.into_wire())),
            }
        }
        Body::PluginStorageDelete(req) => {
            if !granted.contains(&PluginPermission::StoragePrivate) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted storage.private permission",
                    )
                    .into_wire(),
                ));
            }
            if req.plugin_id != plugin_id {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "plugin_id mismatch").into_wire(),
                ));
            }
            let storage = {
                let inner = handle.inner.lock().unwrap();
                if !inner
                    .registry
                    .has_permission(plugin_id, PluginPermission::StoragePrivate)
                {
                    return Some(Body::Error(
                        ProtocolFault::new(
                            "PermissionDenied",
                            "plugin lacks storage.private permission",
                        )
                        .into_wire(),
                    ));
                }
                Arc::clone(&inner.storage)
            };
            match storage.delete(plugin_id, &req.key) {
                Ok(found) => Some(Body::PluginStorageResult(PluginStorageResult {
                    found,
                    value: None,
                })),
                Err(fault) => Some(Body::Error(fault.into_wire())),
            }
        }
        Body::PluginHttpRequest(req) => {
            if !granted.contains(&PluginPermission::NetHttp) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted net.http permission",
                    )
                    .into_wire(),
                ));
            }
            if req.plugin_id != plugin_id {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "plugin_id mismatch").into_wire(),
                ));
            }
            let allowed_domains = {
                let inner = handle.inner.lock().unwrap();
                if !inner
                    .registry
                    .has_permission(plugin_id, PluginPermission::NetHttp)
                {
                    return Some(Body::Error(
                        ProtocolFault::new("PermissionDenied", "plugin lacks net.http permission")
                            .into_wire(),
                    ));
                }
                inner
                    .registry
                    .plugins()
                    .iter()
                    .find(|p| p.manifest.id == plugin_id)
                    .map(|p| p.manifest.sandbox.allow_http_domains.clone())
                    .unwrap_or_default()
            };
            spawn_async_rpc(
                handle,
                reply_tx,
                request_id,
                "corvid-http-proxy",
                move || execute_http_proxy(&req, &allowed_domains).map(Body::PluginHttpResponse),
            )
        }
        Body::WorkspaceReadFileRequest(req) => {
            let Some(mediator) = authorize_mediator(
                handle,
                plugin_id,
                granted,
                PluginPermission::ReadWorkspaceFiles,
                "read.workspace_files",
            ) else {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "plugin lacks read.workspace_files permission",
                    )
                    .into_wire(),
                ));
            };
            spawn_async_rpc(
                handle,
                reply_tx,
                request_id,
                "corvid-workspace-mediator",
                move || {
                    mediator
                        .workspace_read_file(req)
                        .map(Body::WorkspaceReadFileResponse)
                },
            )
        }
        Body::WorkspaceListDirRequest(req) => {
            let Some(mediator) = authorize_mediator(
                handle,
                plugin_id,
                granted,
                PluginPermission::ReadWorkspaceFiles,
                "read.workspace_files",
            ) else {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "plugin lacks read.workspace_files permission",
                    )
                    .into_wire(),
                ));
            };
            spawn_async_rpc(
                handle,
                reply_tx,
                request_id,
                "corvid-workspace-mediator",
                move || {
                    mediator
                        .workspace_list_dir(req)
                        .map(Body::WorkspaceListDirResponse)
                },
            )
        }
        Body::WorkspaceGitQueryRequest(req) => {
            let Some(mediator) = authorize_mediator(
                handle,
                plugin_id,
                granted,
                PluginPermission::ReadWorkspaceGit,
                "read.workspace_git",
            ) else {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "plugin lacks read.workspace_git permission",
                    )
                    .into_wire(),
                ));
            };
            spawn_async_rpc(
                handle,
                reply_tx,
                request_id,
                "corvid-workspace-mediator",
                move || {
                    mediator
                        .workspace_git_query(req)
                        .map(Body::WorkspaceGitQueryResponse)
                },
            )
        }
        Body::ScmPrQueryRequest(req) => {
            let is_write = req.op == "review_comment";
            if is_write && !req.confirmed {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "scm.pr write operation requires explicit confirmation",
                    )
                    .into_wire(),
                ));
            }
            let (perm, perm_name) = if is_write {
                (PluginPermission::ScmPrWrite, "scm.pr.write")
            } else {
                (PluginPermission::ScmPrRead, "scm.pr.read")
            };
            let Some(mediator) = authorize_mediator(handle, plugin_id, granted, perm, perm_name)
            else {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        &format!("plugin lacks {perm_name} permission"),
                    )
                    .into_wire(),
                ));
            };
            spawn_async_rpc(
                handle,
                reply_tx,
                request_id,
                "corvid-workspace-mediator",
                move || mediator.scm_pr_query(req).map(Body::ScmPrQueryResponse),
            )
        }
        Body::RegisterService(reg) => {
            if !granted.contains(&PluginPermission::ServiceProvide) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted service.provide permission",
                    )
                    .into_wire(),
                ));
            }
            if reg.plugin_id != plugin_id
                || reg.service_ids.is_empty()
                || reg.service_ids.len() > MAX_SERVICES_PER_PLUGIN
            {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "invalid service registration")
                        .into_wire(),
                ));
            }
            let mut unique_services = BTreeSet::new();
            for svc in &reg.service_ids {
                if !valid_service_id(svc) || !unique_services.insert(svc.clone()) {
                    return Some(Body::Error(
                        ProtocolFault::new(
                            "InvalidArgument",
                            &format!("invalid or duplicate service_id '{svc}'"),
                        )
                        .into_wire(),
                    ));
                }
            }
            let (registered, outbound): (
                Vec<String>,
                Vec<(async_channel::Sender<OutboundCommand>, OutboundCommand)>,
            ) = {
                let mut inner = handle.inner.lock().unwrap();
                for svc in &unique_services {
                    if !inner.registry.can_provide_service(plugin_id, svc) {
                        return Some(Body::Error(
                            ProtocolFault::new(
                                "PermissionDenied",
                                &format!(
                                    "plugin '{plugin_id}' is not authorized to provide '{svc}'"
                                ),
                            )
                            .into_wire(),
                        ));
                    }
                    if let Some((owner_id, owner_gen)) = inner.service_providers.get(svc)
                        && (*owner_id != plugin_id || *owner_gen != generation)
                        && inner
                            .peers
                            .get(owner_id)
                            .is_some_and(|p| p.generation == *owner_gen && !p.tx.is_closed())
                    {
                        return Some(Body::Error(
                            ProtocolFault::new(
                                "ServiceConflict",
                                &format!("service '{svc}' is already provided by '{owner_id}'"),
                            )
                            .into_wire(),
                        ));
                    }
                }
                let mut registered = Vec::with_capacity(unique_services.len());
                let mut outbound = Vec::new();
                for svc in unique_services {
                    inner
                        .service_providers
                        .insert(svc.clone(), (plugin_id.to_owned(), generation));
                    registered.push(svc.clone());
                    if let Some(subs) = inner.service_subscriptions.get(&svc) {
                        for sub in subs {
                            if sub.plugin_id == plugin_id && sub.generation == generation {
                                continue;
                            }
                            if let Some(peer) = inner.peers.get(&sub.plugin_id)
                                && peer.generation == sub.generation
                                && !peer.tx.is_closed()
                            {
                                outbound.push((
                                    peer.tx.clone(),
                                    OutboundCommand::ServiceProviderChanged(
                                        ServiceProviderChanged {
                                            service_id: svc.clone(),
                                            available: true,
                                            provider_plugin_id: Some(plugin_id.to_owned()),
                                        },
                                    ),
                                ));
                            }
                        }
                    }
                }
                (registered, outbound)
            };
            for (tx, cmd) in outbound {
                let _ = tx.try_send(cmd);
            }
            Some(Body::ServiceRegistered(ServiceRegistered {
                plugin_id: plugin_id.to_owned(),
                registered_service_ids: registered,
            }))
        }
        Body::CallService(call) => {
            if !granted.contains(&PluginPermission::ServiceConsume) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted service.consume permission",
                    )
                    .into_wire(),
                ));
            }
            if !valid_service_id(&call.service_id)
                || !valid_service_method(&call.method)
                || call.payload_json.len() > MAX_SERVICE_PAYLOAD_BYTES
            {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "invalid service call arguments")
                        .into_wire(),
                ));
            }
            let call_id = Uuid::new_v4().to_string();
            let (provider_tx, req) = {
                let mut inner = handle.inner.lock().unwrap();
                if !inner
                    .registry
                    .can_consume_service(plugin_id, &call.service_id)
                {
                    return Some(Body::Error(
                        ProtocolFault::new(
                            "PermissionDenied",
                            &format!(
                                "plugin '{plugin_id}' is not authorized to consume '{}'",
                                call.service_id
                            ),
                        )
                        .into_wire(),
                    ));
                }
                let in_flight = inner
                    .pending_service_calls
                    .values()
                    .filter(|c| {
                        c.caller_plugin_id == plugin_id && c.caller_generation == generation
                    })
                    .count();
                if in_flight >= MAX_PENDING_SERVICE_CALLS_PER_PEER {
                    return Some(Body::Error(
                        ProtocolFault::new(
                            "ResourceExhausted",
                            "too many concurrent service calls in flight",
                        )
                        .into_wire(),
                    ));
                }
                let Some((provider_id, provider_gen)) =
                    inner.service_providers.get(&call.service_id).cloned()
                else {
                    return Some(Body::Error(
                        ProtocolFault::new(
                            "ServiceUnavailable",
                            &format!("service '{}' has no active provider", call.service_id),
                        )
                        .into_wire(),
                    ));
                };
                let Some(provider_tx) = inner
                    .peers
                    .get(&provider_id)
                    .filter(|p| p.generation == provider_gen && !p.tx.is_closed())
                    .map(|p| p.tx.clone())
                else {
                    return Some(Body::Error(
                        ProtocolFault::new(
                            "ServiceUnavailable",
                            &format!("provider for '{}' is not connected", call.service_id),
                        )
                        .into_wire(),
                    ));
                };
                inner.pending_service_calls.insert(
                    call_id.clone(),
                    PendingServiceCall {
                        caller_plugin_id: plugin_id.to_owned(),
                        caller_generation: generation,
                        caller_request_id: request_id,
                        provider_plugin_id: provider_id,
                        provider_generation: provider_gen,
                    },
                );
                let req = ServiceCallRequest {
                    call_id: call_id.clone(),
                    caller_plugin_id: plugin_id.to_owned(),
                    service_id: call.service_id,
                    method: call.method,
                    payload_json: call.payload_json,
                };
                (provider_tx, req)
            };
            if provider_tx
                .try_send(OutboundCommand::ServiceCall(req))
                .is_err()
            {
                let mut inner = handle.inner.lock().unwrap();
                inner.pending_service_calls.remove(&call_id);
                return Some(Body::Error(
                    ProtocolFault::new(
                        "ResourceExhausted",
                        "service provider outbound queue is full",
                    )
                    .into_wire(),
                ));
            }
            let timeout_handle = handle.clone();
            spawn(async move {
                compio::time::sleep(COMMAND_TIMEOUT).await;
                timeout_handle.expire_service_call(&call_id);
            })
            .detach();
            None
        }
        Body::SubscribeService(sub) => {
            if !granted.contains(&PluginPermission::ServiceConsume) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted service.consume permission",
                    )
                    .into_wire(),
                ));
            }
            if !valid_service_id(&sub.service_id)
                || sub.topics.len() > MAX_SERVICE_TOPICS_PER_SUB
                || sub.topics.iter().any(|t| !valid_service_topic(t))
            {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "invalid service subscription")
                        .into_wire(),
                ));
            }
            let outbound = {
                let mut inner = handle.inner.lock().unwrap();
                if !inner
                    .registry
                    .can_consume_service(plugin_id, &sub.service_id)
                {
                    return Some(Body::Error(
                        ProtocolFault::new(
                            "PermissionDenied",
                            &format!(
                                "plugin '{plugin_id}' is not authorized to subscribe to '{}'",
                                sub.service_id
                            ),
                        )
                        .into_wire(),
                    ));
                }
                let topics: BTreeSet<String> = sub.topics.into_iter().collect();
                let active_provider =
                    inner
                        .service_providers
                        .get(&sub.service_id)
                        .and_then(|(prov_id, prov_gen)| {
                            inner
                                .peers
                                .get(prov_id)
                                .filter(|p| p.generation == *prov_gen && !p.tx.is_closed())
                                .map(|_| prov_id.clone())
                        });
                let subs = inner
                    .service_subscriptions
                    .entry(sub.service_id.clone())
                    .or_default();
                if let Some(existing) = subs
                    .iter_mut()
                    .find(|s| s.plugin_id == plugin_id && s.generation == generation)
                {
                    existing.topics = topics;
                } else {
                    if subs.len() >= MAX_SUBSCRIBERS_PER_SERVICE {
                        return Some(Body::Error(
                            ProtocolFault::new(
                                "ResourceExhausted",
                                "service subscriber limit reached",
                            )
                            .into_wire(),
                        ));
                    }
                    subs.push(ServiceSubscription {
                        plugin_id: plugin_id.to_owned(),
                        generation,
                        topics,
                    });
                }
                active_provider.and_then(|prov_id| {
                    inner
                        .peers
                        .get(plugin_id)
                        .filter(|p| p.generation == generation && !p.tx.is_closed())
                        .map(|peer| {
                            (
                                peer.tx.clone(),
                                OutboundCommand::ServiceProviderChanged(ServiceProviderChanged {
                                    service_id: sub.service_id,
                                    available: true,
                                    provider_plugin_id: Some(prov_id),
                                }),
                            )
                        })
                })
            };
            if let Some((tx, cmd)) = outbound {
                let _ = tx.try_send(cmd);
            }
            Some(Body::Pong(Pong {}))
        }
        Body::PublishServiceEvent(ev) => {
            if !granted.contains(&PluginPermission::ServiceProvide) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted service.provide permission",
                    )
                    .into_wire(),
                ));
            }
            if !valid_service_id(&ev.service_id)
                || !valid_service_topic(&ev.topic)
                || ev.payload_json.len() > MAX_SERVICE_PAYLOAD_BYTES
            {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "invalid service event payload")
                        .into_wire(),
                ));
            }
            let (batch, targets): (
                ServiceEventBatch,
                Vec<async_channel::Sender<OutboundCommand>>,
            ) = {
                let mut inner = handle.inner.lock().unwrap();
                let is_owner = inner.service_providers.get(&ev.service_id).is_some_and(
                    |(owner_id, owner_gen)| owner_id == plugin_id && *owner_gen == generation,
                );
                if !is_owner {
                    return Some(Body::Error(
                        ProtocolFault::new(
                            "PermissionDenied",
                            &format!(
                                "plugin '{plugin_id}' is not the registered provider for '{}'",
                                ev.service_id
                            ),
                        )
                        .into_wire(),
                    ));
                }
                inner.service_event_seq = inner.service_event_seq.saturating_add(1);
                let seq = inner.service_event_seq;
                let batch = ServiceEventBatch {
                    events: vec![ServiceEventItem {
                        service_id: ev.service_id.clone(),
                        topic: ev.topic.clone(),
                        payload_json: ev.payload_json,
                        sequence: seq,
                    }],
                };
                let targets = inner
                    .service_subscriptions
                    .get(&ev.service_id)
                    .map(|subs| {
                        subs.iter()
                            .filter(|s| s.topics.is_empty() || s.topics.contains(&ev.topic))
                            .filter_map(|s| {
                                inner
                                    .peers
                                    .get(&s.plugin_id)
                                    .filter(|p| p.generation == s.generation && !p.tx.is_closed())
                                    .map(|p| p.tx.clone())
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                (batch, targets)
            };
            for tx in targets {
                let _ = tx.try_send(OutboundCommand::ServiceEvents(batch.clone()));
            }
            Some(Body::Pong(Pong {}))
        }
        Body::PresentPluginLauncher(launcher) => {
            if !granted.contains(&PluginPermission::ActionLaunchPane) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted action.launch_pane permission",
                    )
                    .into_wire(),
                ));
            }
            if launcher.plugin_id != plugin_id || !valid_plugin_launcher(&launcher) {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "invalid plugin launcher payload")
                        .into_wire(),
                ));
            }
            let inner = handle.inner.lock().unwrap();
            if !inner
                .registry
                .has_permission(plugin_id, PluginPermission::ActionLaunchPane)
            {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "plugin lacks action.launch_pane permission",
                    )
                    .into_wire(),
                ));
            }
            let state = PluginLauncherState {
                plugin_id: launcher.plugin_id,
                title: launcher.title,
                subtitle: launcher.subtitle,
                leader_key: launcher.leader_key,
                items: launcher
                    .items
                    .into_iter()
                    .map(|item| PluginLauncherItemState {
                        id: item.id,
                        label: item.label,
                        detail: item.detail,
                        provider_id: item.provider_id,
                    })
                    .collect(),
            };
            let _ = inner
                .events_tx
                .try_send(ExtensionHostEvent::LauncherPresented(state));
            Some(Body::Pong(Pong {}))
        }
        Body::RequestSessionRestore(req) => {
            if !granted.contains(&PluginPermission::ActionRestoreSession) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted action.restore_session permission",
                    )
                    .into_wire(),
                ));
            }
            let valid_mode = matches!(
                AgentRestoreMode::try_from(req.mode),
                Ok(AgentRestoreMode::Inspect | AgentRestoreMode::Resume | AgentRestoreMode::Retry)
            );
            let valid_ids = Uuid::parse_str(&req.workspace_id).is_ok()
                && req
                    .pane_id
                    .as_deref()
                    .is_none_or(|pane| Uuid::parse_str(pane).is_ok());
            if req.plugin_id != plugin_id || !valid_mode || !valid_ids {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "invalid session restore request")
                        .into_wire(),
                ));
            }
            let inner = handle.inner.lock().unwrap();
            if !inner
                .registry
                .has_permission(plugin_id, PluginPermission::ActionRestoreSession)
            {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "plugin lacks action.restore_session permission",
                    )
                    .into_wire(),
                ));
            }
            let _ = inner
                .events_tx
                .try_send(ExtensionHostEvent::SessionRestoreRequested(
                    SessionRestoreRequest {
                        plugin_id: req.plugin_id,
                        workspace_id: req.workspace_id,
                        pane_id: req.pane_id,
                        mode: req.mode,
                    },
                ));
            Some(Body::Pong(Pong {}))
        }
        Body::ListHubHosts(_) => {
            let Some((hub, _)) =
                authorize_hub(handle, plugin_id, granted, PluginPermission::ReadHosts)
            else {
                return Some(Body::Error(
                    ProtocolFault::new("PermissionDenied", "plugin lacks read.hosts permission")
                        .into_wire(),
                ));
            };
            let hosts = hub.hosts().iter().map(hub_wire::host_to_wire).collect();
            Some(Body::HubHostList(HubHostList { hosts }))
        }
        Body::ListHubAgents(query) => {
            let Some((hub, _)) =
                authorize_hub(handle, plugin_id, granted, PluginPermission::ReadAgents)
            else {
                return Some(Body::Error(
                    ProtocolFault::new("PermissionDenied", "plugin lacks read.agents permission")
                        .into_wire(),
                ));
            };
            let filter = match query.host_id.as_deref() {
                Some(raw) => match Uuid::parse_str(raw) {
                    Ok(id) => Some(id),
                    Err(_) => {
                        return Some(Body::Error(
                            ProtocolFault::new("InvalidArgument", "invalid host_id").into_wire(),
                        ));
                    }
                },
                None => None,
            };
            let mut agents: Vec<_> = hub
                .agents(filter)
                .iter()
                .map(hub_wire::agent_to_wire)
                .collect();
            agents.truncate(1024);
            Some(Body::HubAgentList(HubAgentList { agents }))
        }
        Body::ListHubAttention(query) => {
            let Some((hub, _)) =
                authorize_hub(handle, plugin_id, granted, PluginPermission::ReadAttention)
            else {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "plugin lacks read.attention permission",
                    )
                    .into_wire(),
                ));
            };
            let filter = match query.host_id.as_deref() {
                Some(raw) => match Uuid::parse_str(raw) {
                    Ok(id) => Some(id),
                    Err(_) => {
                        return Some(Body::Error(
                            ProtocolFault::new("InvalidArgument", "invalid host_id").into_wire(),
                        ));
                    }
                },
                None => None,
            };
            let mut attention: Vec<_> = hub
                .attention(filter)
                .iter()
                .map(hub_wire::attention_to_wire)
                .collect();
            attention.truncate(1024);
            Some(Body::HubAttentionList(HubAttentionList { attention }))
        }
        Body::HubFocusAgent(req) => {
            let Some((_, actions)) =
                authorize_hub(handle, plugin_id, granted, PluginPermission::ActionFocus)
            else {
                return Some(Body::Error(
                    ProtocolFault::new("PermissionDenied", "plugin lacks action.focus permission")
                        .into_wire(),
                ));
            };
            let result = match req
                .key
                .as_ref()
                .and_then(|k| hub_wire::agent_key_from_wire(k).ok())
            {
                Some(key) => match actions.focus_agent(key) {
                    Ok(()) => HubActionResult {
                        ok: true,
                        error_code: None,
                        error_message: None,
                    },
                    Err((code, msg)) => HubActionResult {
                        ok: false,
                        error_code: Some(code),
                        error_message: Some(msg),
                    },
                },
                None => HubActionResult {
                    ok: false,
                    error_code: Some("InvalidArgument".to_owned()),
                    error_message: Some("invalid HubAgentKey".to_owned()),
                },
            };
            Some(Body::HubActionResult(result))
        }
        Body::HubAcknowledgeAttention(req) => {
            let Some((_, actions)) = authorize_hub(
                handle,
                plugin_id,
                granted,
                PluginPermission::ActionAckAttention,
            ) else {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "plugin lacks action.ack_attention permission",
                    )
                    .into_wire(),
                ));
            };
            let result = match req
                .key
                .as_ref()
                .and_then(|k| hub_wire::attention_key_from_wire(k).ok())
            {
                Some(key) => match actions.acknowledge_attention(key) {
                    Ok(()) => HubActionResult {
                        ok: true,
                        error_code: None,
                        error_message: None,
                    },
                    Err((code, msg)) => HubActionResult {
                        ok: false,
                        error_code: Some(code),
                        error_message: Some(msg),
                    },
                },
                None => HubActionResult {
                    ok: false,
                    error_code: Some("InvalidArgument".to_owned()),
                    error_message: Some("invalid HubAttentionKey".to_owned()),
                },
            };
            Some(Body::HubActionResult(result))
        }
        Body::SubscribeHubEvents(sub) => {
            let hub = {
                let inner = handle.inner.lock().unwrap();
                inner.hub.as_ref().map(|(h, _)| h.clone())
            };
            let Some(hub) = hub else {
                return Some(Body::Error(
                    ProtocolFault::new("UnsupportedCapability", "hub is unavailable on this host")
                        .into_wire(),
                ));
            };
            let requested_topics: Vec<i32> = if sub.topics.is_empty() {
                let mut allowed = Vec::new();
                if has_hub_perm(handle, plugin_id, granted, PluginPermission::ReadHosts) {
                    allowed.push(HubTopic::Hosts as i32);
                }
                if has_hub_perm(handle, plugin_id, granted, PluginPermission::ReadAgents) {
                    allowed.push(HubTopic::Agents as i32);
                }
                if has_hub_perm(handle, plugin_id, granted, PluginPermission::ReadAttention) {
                    allowed.push(HubTopic::Attention as i32);
                }
                if allowed.is_empty() {
                    return Some(Body::Error(
                        ProtocolFault::new(
                            "PermissionDenied",
                            "plugin lacks read.hosts, read.agents, or read.attention permission",
                        )
                        .into_wire(),
                    ));
                }
                allowed
            } else {
                for &topic in &sub.topics {
                    let required = match HubTopic::try_from(topic) {
                        Ok(HubTopic::Hosts) => PluginPermission::ReadHosts,
                        Ok(HubTopic::Agents) => PluginPermission::ReadAgents,
                        Ok(HubTopic::Attention) => PluginPermission::ReadAttention,
                        _ => {
                            return Some(Body::Error(
                                ProtocolFault::new("InvalidArgument", "invalid HubTopic")
                                    .into_wire(),
                            ));
                        }
                    };
                    if !has_hub_perm(handle, plugin_id, granted, required) {
                        return Some(Body::Error(
                            ProtocolFault::new(
                                "PermissionDenied",
                                &format!("plugin lacks {} permission", required.as_str()),
                            )
                            .into_wire(),
                        ));
                    }
                }
                sub.topics
            };

            if let Some((old_hub, old_id, old_task)) = hub_sub.take() {
                old_hub.unsubscribe(old_id.load(std::sync::atomic::Ordering::Acquire));
                old_task.abort();
            }

            let (sub_id, mut rx, initial) = hub.subscribe(&requested_topics, sub.replay_initial);
            let sub_id_cell = Arc::new(std::sync::atomic::AtomicU64::new(sub_id));
            let mut initial_iter = initial.chunks(MAX_HUB_EVENTS_PER_BATCH);
            let first_chunk = initial_iter
                .next()
                .map(|c| c.iter().map(hub_wire::event_to_wire).collect())
                .unwrap_or_default();
            for chunk in initial_iter {
                let wire_batch = HubEventBatch {
                    events: chunk.iter().map(hub_wire::event_to_wire).collect(),
                };
                let _ = cmd_tx.try_send(OutboundCommand::HubEvents(wire_batch));
            }
            let forward_tx = cmd_tx.clone();
            let forward_hub = hub.clone();
            let forward_topics = requested_topics.clone();
            let forward_sub_id = Arc::clone(&sub_id_cell);
            let forward_task = corvid_async::task::spawn(async move {
                while let Ok(ev) = rx.recv().await {
                    match ev {
                        SubscriberEvent::Batch(batch) => {
                            let wire_batch = HubEventBatch {
                                events: batch.iter().map(hub_wire::event_to_wire).collect(),
                            };
                            if forward_tx
                                .send(OutboundCommand::HubEvents(wire_batch))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        SubscriberEvent::Overflowed => {
                            let old_id = forward_sub_id.load(std::sync::atomic::Ordering::Acquire);
                            forward_hub.unsubscribe(old_id);
                            let (new_id, new_rx, resync_initial) =
                                forward_hub.subscribe(&forward_topics, true);
                            forward_sub_id.store(new_id, std::sync::atomic::Ordering::Release);
                            rx = new_rx;
                            for chunk in resync_initial.chunks(MAX_HUB_EVENTS_PER_BATCH) {
                                let wire_batch = HubEventBatch {
                                    events: chunk.iter().map(hub_wire::event_to_wire).collect(),
                                };
                                if forward_tx
                                    .send(OutboundCommand::HubEvents(wire_batch))
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                        }
                    }
                }
            });
            *hub_sub = Some((hub, sub_id_cell, forward_task));
            Some(Body::HubEventBatch(HubEventBatch {
                events: first_chunk,
            }))
        }
        _ => Some(Body::Error(
            ProtocolFault::new("UnsupportedCapability", "unsupported ExtensionHost RPC")
                .into_wire(),
        )),
    }
}

async fn send_reply<W: compio::io::AsyncWrite>(
    session: &Session,
    writer: &mut CompioFrameWriter<W>,
    request_id: Option<String>,
    body: Body,
) -> Result<()> {
    let envelope = session.envelope(request_id, body);
    timeout(COMMAND_TIMEOUT, writer.envelope(&envelope))
        .await
        .context("ExtensionHost reply timed out")??;
    Ok(())
}

fn authorize_mediator(
    handle: &ExtensionServerHandle,
    plugin_id: &str,
    granted: &BTreeSet<PluginPermission>,
    permission: PluginPermission,
    _perm_name: &str,
) -> Option<Arc<dyn ExtensionHostMediator>> {
    if !granted.contains(&permission) {
        return None;
    }
    let inner = handle.inner.lock().unwrap();
    if !inner.registry.has_permission(plugin_id, permission) {
        return None;
    }
    Some(Arc::clone(&inner.mediator))
}

fn has_hub_perm(
    handle: &ExtensionServerHandle,
    plugin_id: &str,
    granted: &BTreeSet<PluginPermission>,
    permission: PluginPermission,
) -> bool {
    if !granted.contains(&permission) {
        return false;
    }
    handle
        .inner
        .lock()
        .unwrap()
        .registry
        .has_permission(plugin_id, permission)
}

fn authorize_hub(
    handle: &ExtensionServerHandle,
    plugin_id: &str,
    granted: &BTreeSet<PluginPermission>,
    permission: PluginPermission,
) -> Option<(HubHandle, Arc<dyn HubActionHandler>)> {
    if !granted.contains(&permission) {
        return None;
    }
    let inner = handle.inner.lock().unwrap();
    if !inner.registry.has_permission(plugin_id, permission) {
        return None;
    }
    inner.hub.as_ref().map(|(h, a)| (h.clone(), Arc::clone(a)))
}

const MAX_INFLIGHT_BACKGROUND_RPCS: usize = 16;

struct InflightGuard(Arc<AtomicUsize>);

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn spawn_async_rpc(
    handle: &ExtensionServerHandle,
    reply_tx: &async_channel::Sender<ReplyCommand>,
    request_id: Option<String>,
    thread_name: &str,
    op: impl FnOnce() -> Result<Body, ProtocolFault> + Send + 'static,
) -> Option<Body> {
    let counter = Arc::clone(&handle.inner.lock().unwrap().inflight_bg_rpcs);
    if counter
        .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            (n < MAX_INFLIGHT_BACKGROUND_RPCS).then_some(n + 1)
        })
        .is_err()
    {
        return Some(Body::Error(
            ProtocolFault::new(
                "ResourceExhausted",
                "too many concurrent background plugin RPCs",
            )
            .into_wire(),
        ));
    }
    let guard = InflightGuard(counter);
    let tx = reply_tx.clone();
    if std::thread::Builder::new()
        .name(thread_name.to_owned())
        .spawn(move || {
            let _guard = guard;
            let reply_body = match op() {
                Ok(body) => body,
                Err(fault) => Body::Error(fault.into_wire()),
            };
            let _ = tx.try_send(ReplyCommand {
                request_id,
                body: Box::new(reply_body),
            });
        })
        .is_err()
    {
        return Some(Body::Error(
            ProtocolFault::new("Internal", "failed to spawn background RPC worker").into_wire(),
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::discover_in_dirs;
    use crate::manifest::tests::sample_agent_deck_json;
    use corvid_protocol::wire::{
        FocusDesktopTarget, RegisterPlugin, RemoveToolbarItem, UpsertToolbarItem,
    };
    use corvid_protocol::{check_hello_result, hello};

    #[compio::test]
    async fn extension_server_grants_permissions_updates_toolbar_and_dispatches_actions() {
        let dir = tempfile::tempdir().unwrap();
        let plugin_dir = dir.path().join("plugins").join("agent-deck");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(plugin_dir.join("plugin.json"), sample_agent_deck_json()).unwrap();

        let runtime = dir.path().join("ext-run");

        let registry = ExtensionRegistry::from_discovered(discover_in_dirs(
            &[dir.path().join("plugins")],
            &[],
        ));
        let host_id = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let (server, handle, events) =
            ExtensionServer::new(&runtime, registry, host_id, epoch).unwrap();
        let (stop_tx, stop_rx) = async_channel::bounded(1);
        let (ready_tx, ready_rx) = async_channel::bounded(1);
        let task = spawn(async move { server.run(stop_rx, Some(ready_tx)).await });
        ready_rx.recv().await.unwrap();

        let stream = connect_extension(&runtime).await.unwrap();
        let (read, write) = stream.split();
        let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
            .await
            .unwrap();
        let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
            .await
            .unwrap();

        let greeting = hello(
            "ext-hello".into(),
            Some("corvid.agent-deck".into()),
            vec![
                EXTENSION_HOST_CAPABILITY.into(),
                DESKTOP_FOCUS_TARGET_CAPABILITY.into(),
            ],
        );
        writer.envelope(&greeting).await.unwrap();
        let reply = reader.next_envelope().await.unwrap().unwrap();
        let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();

        // Register requesting ui.toolbar + action.focus + forbidden pty.write (should be filtered out).
        let req = session.envelope(
            Some("reg-1".into()),
            Body::RegisterPlugin(RegisterPlugin {
                plugin_id: "corvid.agent-deck".into(),
                plugin_version: "0.14.0".into(),
                requested_permissions: vec![
                    "ui.toolbar".into(),
                    "action.focus".into(),
                    "pty.write".into(),
                ],
                auth_token: None,
            }),
        );
        writer.envelope(&req).await.unwrap();
        let reg_reply = reader.next_envelope().await.unwrap().unwrap();
        assert_eq!(reg_reply.request_id.as_deref(), Some("reg-1"));
        match reg_reply.body {
            Some(Body::PluginRegistered(reg)) => {
                assert_eq!(reg.plugin_id, "corvid.agent-deck");
                assert!(reg.granted_permissions.contains(&"ui.toolbar".to_owned()));
                assert!(reg.granted_permissions.contains(&"action.focus".to_owned()));
                assert!(!reg.granted_permissions.contains(&"pty.write".to_owned()));
            }
            other => panic!("unexpected RegisterPlugin reply: {other:?}"),
        }
        assert!(matches!(
            events.recv().await.unwrap(),
            ExtensionHostEvent::PluginConnected { .. }
        ));
        assert!(handle.is_connected("corvid.agent-deck"));

        // Upsert toolbar item.
        writer
            .envelope(&session.envelope(
                Some("tb-1".into()),
                Body::UpsertToolbarItem(UpsertToolbarItem {
                    plugin_id: "corvid.agent-deck".into(),
                    item_id: "agents-button".into(),
                    label: "Agents · 4 need input".into(),
                    badge_count: 4,
                    highlighted: true,
                    action_id: "open_surface".into(),
                }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            reader.next_envelope().await.unwrap().unwrap().body,
            Some(Body::Pong(_))
        ));
        assert!(matches!(
            events.recv().await.unwrap(),
            ExtensionHostEvent::ToolbarUpserted(item) if item.badge_count == 4
        ));

        // Focus target.
        let run_id = Uuid::new_v4();
        writer
            .envelope(&session.envelope(
                Some("focus-1".into()),
                Body::FocusDesktopTarget(FocusDesktopTarget {
                    host_id: host_id.to_string(),
                    remote_epoch: epoch.to_string(),
                    agent_run_id: Some(run_id.to_string()),
                    pane_id: None,
                }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            reader.next_envelope().await.unwrap().unwrap().body,
            Some(Body::Pong(_))
        ));
        assert!(matches!(
            events.recv().await.unwrap(),
            ExtensionHostEvent::FocusRequested { agent_run_id: Some(id), .. } if id == run_id
        ));

        // Server -> plugin InvokePluginAction.
        handle
            .invoke_action("corvid.agent-deck", "open_surface".into())
            .unwrap();
        let pushed = reader.next_envelope().await.unwrap().unwrap();
        assert!(matches!(
            pushed.body,
            Some(Body::InvokePluginAction(InvokePluginAction { action_id, .. })) if action_id == "open_surface"
        ));

        // Remove toolbar item.
        writer
            .envelope(&session.envelope(
                Some("tb-2".into()),
                Body::RemoveToolbarItem(RemoveToolbarItem {
                    plugin_id: "corvid.agent-deck".into(),
                    item_id: "agents-button".into(),
                }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            reader.next_envelope().await.unwrap().unwrap().body,
            Some(Body::Pong(_))
        ));
        assert!(matches!(
            events.recv().await.unwrap(),
            ExtensionHostEvent::ToolbarRemoved { .. }
        ));

        drop(writer);
        drop(reader);
        assert!(matches!(
            events.recv().await.unwrap(),
            ExtensionHostEvent::PluginDisconnected { .. }
        ));
        drop(stop_tx);
        task.await.unwrap().unwrap();
    }

    #[compio::test]
    async fn rejects_disabled_plugin_delivers_queued_actions_and_enforces_session_grants() {
        let dir = tempfile::tempdir().unwrap();
        let plugin_dir = dir.path().join("plugins").join("agent-deck");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(plugin_dir.join("plugin.json"), sample_agent_deck_json()).unwrap();
        let runtime = dir.path().join("ext-run");

        let plugins = discover_in_dirs(&[dir.path().join("plugins")], &[]);
        let registry = ExtensionRegistry::from_discovered(plugins.clone());
        let host_id = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let (server, handle, _events) =
            ExtensionServer::new(&runtime, registry, host_id, epoch).unwrap();
        let (stop_tx, stop_rx) = async_channel::bounded(1);
        let (ready_tx, ready_rx) = async_channel::bounded(1);
        let task = spawn(async move { server.run(stop_rx, Some(ready_tx)).await });
        ready_rx.recv().await.unwrap();

        // Queue an action before the plugin connects.
        assert!(
            !handle
                .invoke_or_queue_action("corvid.agent-deck", "open_surface".into())
                .unwrap()
        );

        // Connect requesting ONLY action.focus (omitting ui.toolbar).
        let stream = connect_extension(&runtime).await.unwrap();
        let (read, write) = stream.split();
        let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
            .await
            .unwrap();
        let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
            .await
            .unwrap();
        let greeting = hello(
            "ext-hello".into(),
            Some("corvid.agent-deck".into()),
            vec![EXTENSION_HOST_CAPABILITY.into()],
        );
        writer.envelope(&greeting).await.unwrap();
        let reply = reader.next_envelope().await.unwrap().unwrap();
        let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();

        writer
            .envelope(&session.envelope(
                Some("reg-1".into()),
                Body::RegisterPlugin(RegisterPlugin {
                    plugin_id: "corvid.agent-deck".into(),
                    plugin_version: "0.14.0".into(),
                    requested_permissions: vec!["action.focus".into()],
                    auth_token: None,
                }),
            ))
            .await
            .unwrap();
        let reg_reply = reader.next_envelope().await.unwrap().unwrap();
        assert!(matches!(reg_reply.body, Some(Body::PluginRegistered(_))));

        // Queued action should be pushed immediately after RegisterPlugin.
        let pushed = reader.next_envelope().await.unwrap().unwrap();
        assert!(matches!(
            pushed.body,
            Some(Body::InvokePluginAction(InvokePluginAction { action_id, .. })) if action_id == "open_surface"
        ));

        // UpsertToolbarItem must fail because ui.toolbar was not granted in this session.
        writer
            .envelope(&session.envelope(
                Some("tb-denied".into()),
                Body::UpsertToolbarItem(UpsertToolbarItem {
                    plugin_id: "corvid.agent-deck".into(),
                    item_id: "agents-button".into(),
                    label: "Agents".into(),
                    badge_count: 0,
                    highlighted: false,
                    action_id: "open_surface".into(),
                }),
            ))
            .await
            .unwrap();
        let denied = reader.next_envelope().await.unwrap().unwrap();
        assert!(matches!(denied.body, Some(Body::Error(_))));

        drop(writer);
        drop(reader);
        drop(stop_tx);
        task.await.unwrap().unwrap();
    }

    #[compio::test]
    async fn replace_registry_retires_and_closes_peer_when_permissions_change() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("ext");
        let plugins_dir = dir.path().join("plugins");
        let pdir = plugins_dir.join("perm-plugin");
        std::fs::create_dir_all(&pdir).unwrap();
        let write_manifest = |perms: &str| {
            std::fs::write(
                pdir.join("plugin.json"),
                format!(
                    r#"{{
                        "schema_version": 1,
                        "id": "community.perm-plugin",
                        "name": "Perm Plugin",
                        "version": "0.1.0",
                        "publisher": "community",
                        "trust": "user",
                        "kind": ["background-service"],
                        "min_corvid_version": "0.14.0",
                        "entrypoint": {{ "unix": "bin" }},
                        "permissions": {perms}
                    }}"#
                ),
            )
            .unwrap();
        };
        write_manifest(r#"["read.hosts", "read.agents"]"#);

        let reg_1 = ExtensionRegistry::from_discovered(crate::discovery::discover_in_dirs(
            &[],
            std::slice::from_ref(&plugins_dir),
        ));
        let (server, handle, _events) =
            ExtensionServer::new(&runtime, reg_1, Uuid::new_v4(), Uuid::new_v4()).unwrap();
        let (stop_tx, stop_rx) = async_channel::bounded(1);
        let (ready_tx, ready_rx) = async_channel::bounded(1);
        let task = spawn(async move { server.run(stop_rx, Some(ready_tx)).await });
        ready_rx.recv().await.unwrap();

        let stream = connect_extension(&runtime).await.unwrap();
        let (read, write) = stream.split();
        let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
            .await
            .unwrap();
        let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
            .await
            .unwrap();
        let greeting = hello(
            "ext-hello".into(),
            Some("community.perm-plugin".into()),
            vec![EXTENSION_HOST_CAPABILITY.into()],
        );
        writer.envelope(&greeting).await.unwrap();
        let reply = reader.next_envelope().await.unwrap().unwrap();
        let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();

        writer
            .envelope(&session.envelope(
                Some("reg-1".into()),
                Body::RegisterPlugin(RegisterPlugin {
                    plugin_id: "community.perm-plugin".into(),
                    plugin_version: "0.1.0".into(),
                    requested_permissions: vec![],
                    auth_token: None,
                }),
            ))
            .await
            .unwrap();
        let reg_reply = reader.next_envelope().await.unwrap().unwrap();
        assert!(matches!(reg_reply.body, Some(Body::PluginRegistered(_))));
        assert!(handle.is_connected("community.perm-plugin"));

        write_manifest(r#"["read.hosts"]"#);
        let reg_2 = ExtensionRegistry::from_discovered(crate::discovery::discover_in_dirs(
            &[],
            &[plugins_dir],
        ));
        handle.replace_registry(reg_2);

        let retired = reader.next_envelope().await.unwrap().unwrap();
        assert!(matches!(retired.body, Some(Body::RetirePlugin(_))));
        assert!(
            reader.next_envelope().await.unwrap().is_none(),
            "session should close after RetirePlugin on permission change"
        );
        assert!(!handle.is_connected("community.perm-plugin"));

        drop(writer);
        drop(reader);
        drop(stop_tx);
        task.await.unwrap().unwrap();
    }

    #[compio::test]
    async fn service_bus_routes_calls_events_permissions_and_hot_reload_notifications() {
        use corvid_protocol::wire::{
            CallService, PublishServiceEvent, RegisterService, SubscribeService,
        };

        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("ext");
        let plugins_dir = dir.path().join("plugins");

        let write_manifest = |folder: &str, json: &str| {
            let p = plugins_dir.join(folder);
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(p.join("plugin.json"), json).unwrap();
        };
        write_manifest(
            "ai-agents",
            r#"{
                "schema_version": 1,
                "id": "corvid.ai-agents",
                "name": "AI Agents",
                "version": "0.1.0",
                "publisher": "corvid",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.15.0",
                "entrypoint": { "unix": "bin" },
                "provides": ["ai.agents.v1"],
                "permissions": ["service.provide"]
            }"#,
        );
        write_manifest(
            "consumer",
            r#"{
                "schema_version": 1,
                "id": "corvid.consumer",
                "name": "Consumer",
                "version": "0.1.0",
                "publisher": "corvid",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.15.0",
                "entrypoint": { "unix": "bin" },
                "requires": ["ai.agents.v1"],
                "permissions": ["service.consume"]
            }"#,
        );

        let reg = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
        let (server, _handle, _events) =
            ExtensionServer::new(&runtime, reg, Uuid::new_v4(), Uuid::new_v4()).unwrap();
        let (stop_tx, stop_rx) = async_channel::bounded(1);
        let (ready_tx, ready_rx) = async_channel::bounded(1);
        let task = spawn(async move { server.run(stop_rx, Some(ready_tx)).await });
        ready_rx.recv().await.unwrap();

        let connect_plugin = |plugin_id: &str| {
            let runtime = runtime.clone();
            let plugin_id = plugin_id.to_owned();
            async move {
                let stream = connect_extension(&runtime).await.unwrap();
                let (read, write) = stream.split();
                let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
                    .await
                    .unwrap();
                let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
                    .await
                    .unwrap();
                let greeting = hello(
                    format!("hello-{plugin_id}"),
                    Some(plugin_id.clone()),
                    vec![
                        EXTENSION_HOST_CAPABILITY.into(),
                        EXTENSION_SERVICE_BUS_CAPABILITY.into(),
                    ],
                );
                writer.envelope(&greeting).await.unwrap();
                let reply = reader.next_envelope().await.unwrap().unwrap();
                let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();
                writer
                    .envelope(&session.envelope(
                        Some("reg-1".into()),
                        Body::RegisterPlugin(RegisterPlugin {
                            plugin_id: plugin_id.clone(),
                            plugin_version: "0.1.0".into(),
                            requested_permissions: vec![],
                            auth_token: None,
                        }),
                    ))
                    .await
                    .unwrap();
                let reg_reply = reader.next_envelope().await.unwrap().unwrap();
                assert!(matches!(reg_reply.body, Some(Body::PluginRegistered(_))));
                (session, writer, reader)
            }
        };

        // 1. Consumer connects and subscribes before provider registers.
        let (cons_session, mut cons_w, mut cons_r) = connect_plugin("corvid.consumer").await;
        cons_w
            .envelope(&cons_session.envelope(
                Some("sub-1".into()),
                Body::SubscribeService(SubscribeService {
                    service_id: "ai.agents.v1".into(),
                    topics: vec!["agents.updated".into()],
                }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            cons_r.next_envelope().await.unwrap().unwrap().body,
            Some(Body::Pong(_))
        ));

        // 2. Provider connects and registers "ai.agents.v1".
        let (prov_session, mut prov_w, mut prov_r) = connect_plugin("corvid.ai-agents").await;
        prov_w
            .envelope(&prov_session.envelope(
                Some("svc-reg-1".into()),
                Body::RegisterService(RegisterService {
                    plugin_id: "corvid.ai-agents".into(),
                    service_ids: vec!["ai.agents.v1".into()],
                }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            prov_r.next_envelope().await.unwrap().unwrap().body,
            Some(Body::ServiceRegistered(r)) if r.registered_service_ids == vec!["ai.agents.v1"]
        ));

        // Consumer receives ServiceProviderChanged { available: true }.
        assert!(matches!(
            cons_r.next_envelope().await.unwrap().unwrap().body,
            Some(Body::ServiceProviderChanged(c))
                if c.service_id == "ai.agents.v1"
                    && c.available
                    && c.provider_plugin_id.as_deref() == Some("corvid.ai-agents")
        ));

        // Unlisted service registration must be rejected.
        prov_w
            .envelope(&prov_session.envelope(
                Some("svc-reg-bad".into()),
                Body::RegisterService(RegisterService {
                    plugin_id: "corvid.ai-agents".into(),
                    service_ids: vec!["not.declared.v1".into()],
                }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            prov_r.next_envelope().await.unwrap().unwrap().body,
            Some(Body::Error(_))
        ));

        // 3. Consumer calls service -> Provider receives ServiceCallRequest and replies.
        cons_w
            .envelope(&cons_session.envelope(
                Some("call-1".into()),
                Body::CallService(CallService {
                    service_id: "ai.agents.v1".into(),
                    method: "list_providers".into(),
                    payload_json: br#"{"include_custom":true}"#.to_vec(),
                }),
            ))
            .await
            .unwrap();

        let call_req = match prov_r.next_envelope().await.unwrap().unwrap().body {
            Some(Body::ServiceCallRequest(req)) => req,
            other => panic!("expected ServiceCallRequest, got {other:?}"),
        };
        assert_eq!(call_req.caller_plugin_id, "corvid.consumer");
        assert_eq!(call_req.method, "list_providers");

        // Spoofed ServiceResponse from consumer must be ignored; real provider response succeeds.
        cons_w
            .envelope(&cons_session.envelope(
                None,
                Body::ServiceResponse(ServiceResponse {
                    call_id: call_req.call_id.clone(),
                    ok: true,
                    payload_json: b"spoofed".to_vec(),
                    error_code: None,
                    error_message: None,
                }),
            ))
            .await
            .unwrap();
        prov_w
            .envelope(&prov_session.envelope(
                None,
                Body::ServiceResponse(ServiceResponse {
                    call_id: call_req.call_id.clone(),
                    ok: true,
                    payload_json: br#"{"providers":["claude"]}"#.to_vec(),
                    error_code: None,
                    error_message: None,
                }),
            ))
            .await
            .unwrap();

        let call_reply = cons_r.next_envelope().await.unwrap().unwrap();
        assert_eq!(call_reply.request_id.as_deref(), Some("call-1"));
        assert!(matches!(
            call_reply.body,
            Some(Body::ServiceResponse(r))
                if r.ok && r.payload_json == br#"{"providers":["claude"]}"#
        ));

        // 4. Publish events: matching topic delivered, non-matching topic filtered out.
        prov_w
            .envelope(&prov_session.envelope(
                Some("pub-ignored".into()),
                Body::PublishServiceEvent(PublishServiceEvent {
                    service_id: "ai.agents.v1".into(),
                    topic: "other.topic".into(),
                    payload_json: b"{}".to_vec(),
                }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            prov_r.next_envelope().await.unwrap().unwrap().body,
            Some(Body::Pong(_))
        ));
        prov_w
            .envelope(&prov_session.envelope(
                Some("pub-ok".into()),
                Body::PublishServiceEvent(PublishServiceEvent {
                    service_id: "ai.agents.v1".into(),
                    topic: "agents.updated".into(),
                    payload_json: br#"{"count":3}"#.to_vec(),
                }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            prov_r.next_envelope().await.unwrap().unwrap().body,
            Some(Body::Pong(_))
        ));
        let batch = cons_r.next_envelope().await.unwrap().unwrap();
        assert!(matches!(
            batch.body,
            Some(Body::ServiceEventBatch(b))
                if b.events.len() == 1
                    && b.events[0].topic == "agents.updated"
                    && b.events[0].payload_json == br#"{"count":3}"#
        ));

        // 5. Hot-reload resilience: provider disconnects -> consumer gets available: false.
        drop(prov_w);
        drop(prov_r);
        assert!(matches!(
            cons_r.next_envelope().await.unwrap().unwrap().body,
            Some(Body::ServiceProviderChanged(c))
                if c.service_id == "ai.agents.v1" && !c.available && c.provider_plugin_id.is_none()
        ));

        // Provider reconnects & re-registers -> consumer gets available: true without reconnecting.
        let (prov_session2, mut prov_w2, mut prov_r2) = connect_plugin("corvid.ai-agents").await;
        prov_w2
            .envelope(&prov_session2.envelope(
                Some("svc-reg-2".into()),
                Body::RegisterService(RegisterService {
                    plugin_id: "corvid.ai-agents".into(),
                    service_ids: vec!["ai.agents.v1".into()],
                }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            prov_r2.next_envelope().await.unwrap().unwrap().body,
            Some(Body::ServiceRegistered(_))
        ));
        assert!(matches!(
            cons_r.next_envelope().await.unwrap().unwrap().body,
            Some(Body::ServiceProviderChanged(c))
                if c.service_id == "ai.agents.v1" && c.available
        ));

        drop(cons_w);
        drop(cons_r);
        drop(prov_w2);
        drop(prov_r2);
        drop(stop_tx);
        task.await.unwrap().unwrap();
    }

    #[compio::test]
    async fn present_plugin_launcher_enforces_permission_and_validates_items() {
        use corvid_protocol::wire::{PluginLauncherItem, PresentPluginLauncher};

        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("ext");
        let plugins_dir = dir.path().join("plugins");
        let pdir = plugins_dir.join("launcher");
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(
            pdir.join("plugin.json"),
            r#"{
                "schema_version": 1,
                "id": "corvid.ai-agents",
                "name": "AI Agents",
                "version": "0.1.0",
                "publisher": "corvid",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.15.0",
                "entrypoint": { "unix": "bin" },
                "permissions": ["action.launch_pane"]
            }"#,
        )
        .unwrap();

        let reg = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
        let (server, _handle, events) =
            ExtensionServer::new(&runtime, reg, Uuid::new_v4(), Uuid::new_v4()).unwrap();
        let (stop_tx, stop_rx) = async_channel::bounded(1);
        let (ready_tx, ready_rx) = async_channel::bounded(1);
        let task = spawn(async move { server.run(stop_rx, Some(ready_tx)).await });
        ready_rx.recv().await.unwrap();

        let stream = connect_extension(&runtime).await.unwrap();
        let (read, write) = stream.split();
        let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
            .await
            .unwrap();
        let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
            .await
            .unwrap();
        let greeting = hello(
            "hello-launcher".into(),
            Some("corvid.ai-agents".into()),
            vec![EXTENSION_HOST_CAPABILITY.into()],
        );
        writer.envelope(&greeting).await.unwrap();
        let reply = reader.next_envelope().await.unwrap().unwrap();
        let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();
        writer
            .envelope(&session.envelope(
                Some("reg-1".into()),
                Body::RegisterPlugin(RegisterPlugin {
                    plugin_id: "corvid.ai-agents".into(),
                    plugin_version: "0.1.0".into(),
                    requested_permissions: vec!["action.launch_pane".into()],
                    auth_token: None,
                }),
            ))
            .await
            .unwrap();
        let _ = reader.next_envelope().await.unwrap().unwrap();
        let _ = events.recv().await.unwrap();

        writer
            .envelope(&session.envelope(
                Some("launch-1".into()),
                Body::PresentPluginLauncher(PresentPluginLauncher {
                    plugin_id: "corvid.ai-agents".into(),
                    title: "Launch agent".into(),
                    subtitle: None,
                    leader_key: Some("a".into()),
                    items: vec![PluginLauncherItem {
                        id: "claude".into(),
                        label: "Claude Code".into(),
                        detail: Some("claude".into()),
                        provider_id: "claude".into(),
                    }],
                }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            reader.next_envelope().await.unwrap().unwrap().body,
            Some(Body::Pong(_))
        ));
        assert!(matches!(
            events.recv().await.unwrap(),
            ExtensionHostEvent::LauncherPresented(l) if l.items.len() == 1 && l.items[0].provider_id == "claude"
        ));

        // Invalid provider_id must be rejected.
        writer
            .envelope(&session.envelope(
                Some("launch-bad".into()),
                Body::PresentPluginLauncher(PresentPluginLauncher {
                    plugin_id: "corvid.ai-agents".into(),
                    title: "Launch agent".into(),
                    subtitle: None,
                    leader_key: Some("a".into()),
                    items: vec![PluginLauncherItem {
                        id: "bad".into(),
                        label: "Bad".into(),
                        detail: None,
                        provider_id: "Bad/Id".into(),
                    }],
                }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            reader.next_envelope().await.unwrap().unwrap().body,
            Some(Body::Error(_))
        ));

        // RequestSessionRestore without action.restore_session must be rejected with PermissionDenied.
        use corvid_protocol::wire::RequestSessionRestore;
        let ws_id = Uuid::new_v4().to_string();
        writer
            .envelope(&session.envelope(
                Some("restore-denied".into()),
                Body::RequestSessionRestore(RequestSessionRestore {
                    plugin_id: "corvid.ai-agents".into(),
                    workspace_id: ws_id.clone(),
                    pane_id: None,
                    mode: AgentRestoreMode::Resume as i32,
                }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            reader.next_envelope().await.unwrap().unwrap().body,
            Some(Body::Error(_))
        ));

        drop(writer);
        drop(reader);
        drop(stop_tx);
        task.await.unwrap().unwrap();
    }

    #[compio::test]
    async fn request_session_restore_enforces_permission_and_validates_args() {
        use corvid_protocol::wire::RequestSessionRestore;

        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("ext");
        let plugins_dir = dir.path().join("plugins");
        let pdir = plugins_dir.join("restorer");
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(
            pdir.join("plugin.json"),
            r#"{
                "schema_version": 1,
                "id": "corvid.ai-agents",
                "name": "AI Agents",
                "version": "0.1.0",
                "publisher": "corvid",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.15.0",
                "entrypoint": { "unix": "bin" },
                "permissions": ["action.restore_session"]
            }"#,
        )
        .unwrap();

        let reg = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
        let (server, _handle, events) =
            ExtensionServer::new(&runtime, reg, Uuid::new_v4(), Uuid::new_v4()).unwrap();
        let (stop_tx, stop_rx) = async_channel::bounded(1);
        let (ready_tx, ready_rx) = async_channel::bounded(1);
        let task = spawn(async move { server.run(stop_rx, Some(ready_tx)).await });
        ready_rx.recv().await.unwrap();

        let stream = connect_extension(&runtime).await.unwrap();
        let (read, write) = stream.split();
        let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
            .await
            .unwrap();
        let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
            .await
            .unwrap();
        let greeting = hello(
            "hello-restore".into(),
            Some("corvid.ai-agents".into()),
            vec![EXTENSION_HOST_CAPABILITY.into()],
        );
        writer.envelope(&greeting).await.unwrap();
        let reply = reader.next_envelope().await.unwrap().unwrap();
        let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();
        writer
            .envelope(&session.envelope(
                Some("reg-1".into()),
                Body::RegisterPlugin(RegisterPlugin {
                    plugin_id: "corvid.ai-agents".into(),
                    plugin_version: "0.1.0".into(),
                    requested_permissions: vec!["action.restore_session".into()],
                    auth_token: None,
                }),
            ))
            .await
            .unwrap();
        let _ = reader.next_envelope().await.unwrap().unwrap();
        let _ = events.recv().await.unwrap();

        let ws_id = Uuid::new_v4().to_string();
        writer
            .envelope(&session.envelope(
                Some("restore-ok".into()),
                Body::RequestSessionRestore(RequestSessionRestore {
                    plugin_id: "corvid.ai-agents".into(),
                    workspace_id: ws_id.clone(),
                    pane_id: None,
                    mode: AgentRestoreMode::Resume as i32,
                }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            reader.next_envelope().await.unwrap().unwrap().body,
            Some(Body::Pong(_))
        ));
        assert!(matches!(
            events.recv().await.unwrap(),
            ExtensionHostEvent::SessionRestoreRequested(req)
                if req.workspace_id == ws_id && req.mode == AgentRestoreMode::Resume as i32
        ));

        writer
            .envelope(&session.envelope(
                Some("restore-bad-ws".into()),
                Body::RequestSessionRestore(RequestSessionRestore {
                    plugin_id: "corvid.ai-agents".into(),
                    workspace_id: "not-a-uuid".into(),
                    pane_id: None,
                    mode: AgentRestoreMode::Resume as i32,
                }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            reader.next_envelope().await.unwrap().unwrap().body,
            Some(Body::Error(_))
        ));

        drop(writer);
        drop(reader);
        drop(stop_tx);
        task.await.unwrap().unwrap();
    }

    #[compio::test]
    async fn storage_and_http_enforce_permissions_and_isolation() {
        use corvid_protocol::wire::{
            PluginHttpRequest, PluginStorageDelete, PluginStorageGet, PluginStorageSet,
        };
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let runtime = dir.path().join("runtime");
        let plugins_dir = dir.path().join("plugins");
        let storage_dir = dir.path().join("storage");
        std::fs::create_dir_all(&runtime).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::fs::create_dir_all(&plugins_dir).unwrap();

        let p1_dir = plugins_dir.join("corvid.storage-a");
        std::fs::create_dir_all(&p1_dir).unwrap();
        std::fs::write(
            p1_dir.join("plugin.json"),
            r#"{
                "schema_version": 1,
                "id": "corvid.storage-a",
                "name": "Storage A",
                "version": "0.1.0",
                "publisher": "corvid",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.15.0",
                "entrypoint": { "unix": "storage-a" },
                "permissions": ["storage.private", "net.http"],
                "sandbox": { "allow_http_domains": ["api.github.com"] }
            }"#,
        )
        .unwrap();

        let p2_dir = plugins_dir.join("corvid.storage-b");
        std::fs::create_dir_all(&p2_dir).unwrap();
        std::fs::write(
            p2_dir.join("plugin.json"),
            r#"{
                "schema_version": 1,
                "id": "corvid.storage-b",
                "name": "Storage B",
                "version": "0.1.0",
                "publisher": "corvid",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.15.0",
                "entrypoint": { "unix": "storage-b" },
                "permissions": []
            }"#,
        )
        .unwrap();

        let reg = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
        let (server, handle, _events) = ExtensionServer::new_with_storage_dir(
            &runtime,
            &storage_dir,
            reg,
            Uuid::new_v4(),
            Uuid::new_v4(),
        )
        .unwrap();
        let token_a = handle.issue_plugin_token("corvid.storage-a");
        let token_b = handle.issue_plugin_token("corvid.storage-b");
        let (stop_tx, stop_rx) = async_channel::bounded(1);
        let (ready_tx, ready_rx) = async_channel::bounded(1);
        let task = spawn(async move { server.run(stop_rx, Some(ready_tx)).await });
        ready_rx.recv().await.unwrap();

        let connect_and_register = |plugin_id: &str, perms: Vec<String>, token: String| {
            let runtime = runtime.clone();
            let plugin_id = plugin_id.to_owned();
            async move {
                let stream = connect_extension(&runtime).await.unwrap();
                let (read, write) = stream.split();
                let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
                    .await
                    .unwrap();
                let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
                    .await
                    .unwrap();
                let greeting = hello(
                    format!("hello-{plugin_id}"),
                    Some(plugin_id.clone()),
                    vec![EXTENSION_HOST_CAPABILITY.into()],
                );
                writer.envelope(&greeting).await.unwrap();
                let reply = reader.next_envelope().await.unwrap().unwrap();
                let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();
                writer
                    .envelope(&session.envelope(
                        Some("reg".into()),
                        Body::RegisterPlugin(RegisterPlugin {
                            plugin_id,
                            plugin_version: "0.1.0".into(),
                            requested_permissions: perms,
                            auth_token: Some(token),
                        }),
                    ))
                    .await
                    .unwrap();
                let _ = reader.next_envelope().await.unwrap().unwrap();
                (session, writer, reader)
            }
        };

        let (s1, mut w1, mut r1) = connect_and_register(
            "corvid.storage-a",
            vec!["storage.private".into(), "net.http".into()],
            token_a,
        )
        .await;
        let (s2, mut w2, mut r2) = connect_and_register("corvid.storage-b", vec![], token_b).await;

        // Set + get + delete round-trip for plugin A.
        w1.envelope(&s1.envelope(
            Some("set-1".into()),
            Body::PluginStorageSet(PluginStorageSet {
                plugin_id: "corvid.storage-a".into(),
                key: "token".into(),
                value: b"secret-val".to_vec(),
            }),
        ))
        .await
        .unwrap();
        assert!(matches!(
            r1.next_envelope().await.unwrap().unwrap().body,
            Some(Body::PluginStorageResult(r)) if r.found
        ));

        w1.envelope(&s1.envelope(
            Some("get-1".into()),
            Body::PluginStorageGet(PluginStorageGet {
                plugin_id: "corvid.storage-a".into(),
                key: "token".into(),
            }),
        ))
        .await
        .unwrap();
        assert!(matches!(
            r1.next_envelope().await.unwrap().unwrap().body,
            Some(Body::PluginStorageResult(r))
                if r.found && r.value.as_deref() == Some(b"secret-val".as_slice())
        ));

        // Disallowed domain rejected for plugin A.
        w1.envelope(&s1.envelope(
            Some("http-bad".into()),
            Body::PluginHttpRequest(PluginHttpRequest {
                plugin_id: "corvid.storage-a".into(),
                method: "GET".into(),
                url: "https://evil.example.com/data".into(),
                headers: Vec::new(),
                body: Vec::new(),
                timeout_ms: None,
            }),
        ))
        .await
        .unwrap();
        assert!(matches!(
            r1.next_envelope().await.unwrap().unwrap().body,
            Some(Body::Error(_))
        ));

        // Plugin B without storage.private or net.http is denied.
        w2.envelope(&s2.envelope(
            Some("get-denied".into()),
            Body::PluginStorageGet(PluginStorageGet {
                plugin_id: "corvid.storage-b".into(),
                key: "token".into(),
            }),
        ))
        .await
        .unwrap();
        assert!(matches!(
            r2.next_envelope().await.unwrap().unwrap().body,
            Some(Body::Error(_))
        ));

        w2.envelope(&s2.envelope(
            Some("http-denied".into()),
            Body::PluginHttpRequest(PluginHttpRequest {
                plugin_id: "corvid.storage-b".into(),
                method: "GET".into(),
                url: "https://api.github.com/zen".into(),
                headers: Vec::new(),
                body: Vec::new(),
                timeout_ms: None,
            }),
        ))
        .await
        .unwrap();
        assert!(matches!(
            r2.next_envelope().await.unwrap().unwrap().body,
            Some(Body::Error(_))
        ));

        // Delete round-trip for plugin A.
        w1.envelope(&s1.envelope(
            Some("del-1".into()),
            Body::PluginStorageDelete(PluginStorageDelete {
                plugin_id: "corvid.storage-a".into(),
                key: "token".into(),
            }),
        ))
        .await
        .unwrap();
        assert!(matches!(
            r1.next_envelope().await.unwrap().unwrap().body,
            Some(Body::PluginStorageResult(r)) if r.found
        ));

        drop((w1, r1, w2, r2));
        drop(stop_tx);
        task.await.unwrap().unwrap();
    }

    #[compio::test]
    async fn workspace_and_scm_mediation_enforces_permissions_and_roundtrips() {
        use corvid_protocol::wire::WorkspaceDirEntry;
        use tempfile::tempdir;

        struct MockMediator;
        impl ExtensionHostMediator for MockMediator {
            fn workspace_read_file(
                &self,
                req: WorkspaceReadFileRequest,
            ) -> Result<WorkspaceReadFileResponse, ProtocolFault> {
                Ok(WorkspaceReadFileResponse {
                    content: req.relative_path.into_bytes(),
                    truncated: false,
                    total_bytes: 7,
                    is_binary: false,
                })
            }

            fn workspace_list_dir(
                &self,
                _req: WorkspaceListDirRequest,
            ) -> Result<WorkspaceListDirResponse, ProtocolFault> {
                Ok(WorkspaceListDirResponse {
                    entries: vec![WorkspaceDirEntry {
                        name: "Cargo.toml".into(),
                        is_dir: false,
                        size_bytes: 120,
                    }],
                    truncated: false,
                })
            }

            fn workspace_git_query(
                &self,
                req: WorkspaceGitQueryRequest,
            ) -> Result<WorkspaceGitQueryResponse, ProtocolFault> {
                Ok(WorkspaceGitQueryResponse {
                    stdout: req.op.into_bytes(),
                    truncated: false,
                    exit_code: 0,
                })
            }

            fn scm_pr_query(
                &self,
                req: ScmPrQueryRequest,
            ) -> Result<ScmPrQueryResponse, ProtocolFault> {
                Ok(ScmPrQueryResponse {
                    stdout: req.op.into_bytes(),
                    stderr: Vec::new(),
                    exit_code: 0,
                    truncated: false,
                })
            }
        }

        let dir = tempdir().unwrap();
        let runtime = dir.path().join("runtime");
        let plugins_dir = dir.path().join("plugins");
        let storage_dir = dir.path().join("storage");
        std::fs::create_dir_all(&runtime).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        std::fs::create_dir_all(&plugins_dir).unwrap();

        let p1_dir = plugins_dir.join("corvid.reviewer");
        std::fs::create_dir_all(&p1_dir).unwrap();
        std::fs::write(
            p1_dir.join("plugin.json"),
            r#"{
                "schema_version": 1,
                "id": "corvid.reviewer",
                "name": "Reviewer",
                "version": "0.1.0",
                "publisher": "corvid",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.15.0",
                "entrypoint": { "unix": "reviewer" },
                "permissions": ["read.workspace_files", "read.workspace_git", "scm.pr.read"]
            }"#,
        )
        .unwrap();

        let reg = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
        let (server, handle, _events) = ExtensionServer::new_with_storage_dir(
            &runtime,
            &storage_dir,
            reg,
            Uuid::new_v4(),
            Uuid::new_v4(),
        )
        .unwrap();
        handle.set_mediator(Arc::new(MockMediator));
        let token_rev = handle.issue_plugin_token("corvid.reviewer");
        let (stop_tx, stop_rx) = async_channel::bounded(1);
        let (ready_tx, ready_rx) = async_channel::bounded(1);
        let task = spawn(async move { server.run(stop_rx, Some(ready_tx)).await });
        ready_rx.recv().await.unwrap();

        let stream = connect_extension(&runtime).await.unwrap();
        let (read, write) = stream.split();
        let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
            .await
            .unwrap();
        let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
            .await
            .unwrap();
        let greeting = hello(
            "hello-rev".into(),
            Some("corvid.reviewer".into()),
            vec![EXTENSION_HOST_CAPABILITY.into()],
        );
        writer.envelope(&greeting).await.unwrap();
        let reply = reader.next_envelope().await.unwrap().unwrap();
        let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();
        writer
            .envelope(&session.envelope(
                Some("reg".into()),
                Body::RegisterPlugin(RegisterPlugin {
                    plugin_id: "corvid.reviewer".into(),
                    plugin_version: "0.1.0".into(),
                    requested_permissions: vec![
                        "read.workspace_files".into(),
                        "read.workspace_git".into(),
                        "scm.pr.read".into(),
                    ],
                    auth_token: Some(token_rev),
                }),
            ))
            .await
            .unwrap();
        let _ = reader.next_envelope().await.unwrap().unwrap();

        // Allowed workspace file read round-trip.
        writer
            .envelope(&session.envelope(
                Some("rf-1".into()),
                Body::WorkspaceReadFileRequest(WorkspaceReadFileRequest {
                    workspace_id: Uuid::new_v4().to_string(),
                    relative_path: "src/lib.rs".into(),
                    max_bytes: None,
                    offset: None,
                }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            reader.next_envelope().await.unwrap().unwrap().body,
            Some(Body::WorkspaceReadFileResponse(r)) if r.content == b"src/lib.rs"
        ));

        // Allowed workspace dir listing round-trip.
        writer
            .envelope(&session.envelope(
                Some("ld-1".into()),
                Body::WorkspaceListDirRequest(WorkspaceListDirRequest {
                    workspace_id: Uuid::new_v4().to_string(),
                    relative_path: String::new(),
                }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            reader.next_envelope().await.unwrap().unwrap().body,
            Some(Body::WorkspaceListDirResponse(r)) if r.entries.len() == 1
        ));

        // Allowed git query round-trip.
        writer
            .envelope(&session.envelope(
                Some("git-1".into()),
                Body::WorkspaceGitQueryRequest(WorkspaceGitQueryRequest {
                    workspace_id: Uuid::new_v4().to_string(),
                    op: "status".into(),
                    args: Vec::new(),
                    max_bytes: None,
                }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            reader.next_envelope().await.unwrap().unwrap().body,
            Some(Body::WorkspaceGitQueryResponse(r)) if r.stdout == b"status"
        ));

        // Allowed scm.pr.read round-trip.
        writer
            .envelope(&session.envelope(
                Some("pr-1".into()),
                Body::ScmPrQueryRequest(ScmPrQueryRequest {
                    workspace_id: Uuid::new_v4().to_string(),
                    op: "list".into(),
                    pr_number: None,
                    args: Vec::new(),
                    body_text: None,
                    confirmed: false,
                }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            reader.next_envelope().await.unwrap().unwrap().body,
            Some(Body::ScmPrQueryResponse(r)) if r.stdout == b"list"
        ));

        // Denied scm.pr.write without permission or confirmation.
        writer
            .envelope(&session.envelope(
                Some("pr-write-denied".into()),
                Body::ScmPrQueryRequest(ScmPrQueryRequest {
                    workspace_id: Uuid::new_v4().to_string(),
                    op: "review_comment".into(),
                    pr_number: Some(12),
                    args: Vec::new(),
                    body_text: Some("hi".into()),
                    confirmed: true,
                }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            reader.next_envelope().await.unwrap().unwrap().body,
            Some(Body::Error(_))
        ));

        drop((writer, reader));
        drop(stop_tx);
        task.await.unwrap().unwrap();
    }

    #[compio::test]
    async fn token_auth_rejects_spoofed_or_missing_token_without_evicting_active_peer() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("runtime");
        let plugins_dir = dir.path().join("plugins");
        let storage_dir = dir.path().join("storage");
        std::fs::create_dir_all(&runtime).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let p_dir = plugins_dir.join("corvid.target");
        std::fs::create_dir_all(&p_dir).unwrap();
        std::fs::write(
            p_dir.join("plugin.json"),
            r#"{
                "schema_version": 1,
                "id": "corvid.target",
                "name": "Target",
                "version": "0.1.0",
                "publisher": "corvid",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.15.0",
                "entrypoint": { "unix": "target" },
                "permissions": ["read.hosts"]
            }"#,
        )
        .unwrap();

        let reg = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
        let (server, handle, _events) = ExtensionServer::new_with_storage_dir(
            &runtime,
            &storage_dir,
            reg,
            Uuid::new_v4(),
            Uuid::new_v4(),
        )
        .unwrap();
        let valid_token = handle.issue_plugin_token("corvid.target");
        let (stop_tx, stop_rx) = async_channel::bounded(1);
        let (ready_tx, ready_rx) = async_channel::bounded(1);
        let task = spawn(async move { server.run(stop_rx, Some(ready_tx)).await });
        ready_rx.recv().await.unwrap();

        let register = |token: Option<String>| {
            let runtime = runtime.clone();
            async move {
                let stream = connect_extension(&runtime).await.unwrap();
                let (read, write) = stream.split();
                let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
                    .await
                    .unwrap();
                let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
                    .await
                    .unwrap();
                let greeting = hello(
                    "hello".into(),
                    Some("corvid.target".into()),
                    vec![EXTENSION_HOST_CAPABILITY.into()],
                );
                writer.envelope(&greeting).await.unwrap();
                let reply = reader.next_envelope().await.unwrap().unwrap();
                let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();
                writer
                    .envelope(&session.envelope(
                        Some("reg".into()),
                        Body::RegisterPlugin(RegisterPlugin {
                            plugin_id: "corvid.target".into(),
                            plugin_version: "0.1.0".into(),
                            requested_permissions: vec!["read.hosts".into()],
                            auth_token: token,
                        }),
                    ))
                    .await
                    .unwrap();
                let resp = reader.next_envelope().await.unwrap().unwrap();
                (session, writer, reader, resp)
            }
        };

        let (s_legit, mut w_legit, mut r_legit, reg_ok) = register(Some(valid_token)).await;
        assert!(matches!(reg_ok.body, Some(Body::PluginRegistered(_))));

        // Spoofed/missing token must be rejected with Unauthorized and leave active peer untouched.
        for bad in [None, Some("wrong-token".into())] {
            let (_s_bad, _w_bad, _r_bad, resp) = register(bad).await;
            assert!(
                matches!(resp.body, Some(Body::Error(ref e)) if e.code == "Unauthorized"),
                "expected Unauthorized, got {:?}",
                resp.body
            );
        }

        w_legit
            .envelope(&s_legit.envelope(
                Some("ping".into()),
                Body::Ping(corvid_protocol::wire::Ping {}),
            ))
            .await
            .unwrap();
        assert!(matches!(
            r_legit.next_envelope().await.unwrap().unwrap().body,
            Some(Body::Pong(_))
        ));

        drop((w_legit, r_legit));
        drop(stop_tx);
        task.await.unwrap().unwrap();
    }

    #[compio::test]
    async fn extension_server_proxies_hub_queries_with_manifest_permissions() {
        use corvid_protocol::wire::{ListHubAgents, ListHubHosts};

        #[derive(Default)]
        struct NoopActions;
        impl corvid_hub::HubActionHandler for NoopActions {
            fn focus_agent(
                &self,
                _key: corvid_hub::HubAgentKey,
            ) -> std::result::Result<(), (String, String)> {
                Ok(())
            }
            fn acknowledge_attention(
                &self,
                _key: corvid_hub::HubAttentionKey,
            ) -> std::result::Result<(), (String, String)> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let hub_dir = dir.path().join("hub");
        let ext_dir = dir.path().join("ext");
        let plugins_dir = dir.path().join("plugins");
        let p_dir = plugins_dir.join("corvid.hosts-only");
        std::fs::create_dir_all(&p_dir).unwrap();
        std::fs::write(
            p_dir.join("plugin.json"),
            r#"{
                "schema_version": 1,
                "id": "corvid.hosts-only",
                "name": "Hosts Only",
                "version": "0.1.0",
                "publisher": "corvid",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.15.0",
                "entrypoint": { "unix": "hosts-only" },
                "permissions": ["read.hosts"]
            }"#,
        )
        .unwrap();

        let actions = Arc::new(NoopActions);
        let (hub_server, hub_handle) =
            corvid_hub::HubServer::new(&hub_dir, Uuid::new_v4(), Uuid::new_v4(), actions.clone())
                .unwrap();
        let (hub_stop_tx, hub_stop_rx) = async_channel::bounded(1);
        let (hub_ready_tx, hub_ready_rx) = async_channel::bounded(1);
        let hub_task = spawn(async move { hub_server.run(hub_stop_rx, Some(hub_ready_tx)).await });
        hub_ready_rx.recv().await.unwrap();

        let host_id = Uuid::new_v4();
        hub_handle.set_host_connection(
            host_id,
            "local".into(),
            corvid_hub::HostConnectionState::Ready,
        );

        let reg = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
        let (ext_server, ext_handle, _events) =
            ExtensionServer::new(&ext_dir, reg, Uuid::new_v4(), Uuid::new_v4()).unwrap();
        ext_handle.set_hub(hub_handle, actions);
        let (ext_stop_tx, ext_stop_rx) = async_channel::bounded(1);
        let (ext_ready_tx, ext_ready_rx) = async_channel::bounded(1);
        let ext_task = spawn(async move { ext_server.run(ext_stop_rx, Some(ext_ready_tx)).await });
        ext_ready_rx.recv().await.unwrap();

        let stream = connect_extension(&ext_dir).await.unwrap();
        let (read, write) = stream.split();
        let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
            .await
            .unwrap();
        let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
            .await
            .unwrap();
        let greeting = hello(
            "hello".into(),
            Some("corvid.hosts-only".into()),
            vec![EXTENSION_HOST_CAPABILITY.into()],
        );
        writer.envelope(&greeting).await.unwrap();
        let reply = reader.next_envelope().await.unwrap().unwrap();
        let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();
        writer
            .envelope(&session.envelope(
                Some("reg".into()),
                Body::RegisterPlugin(RegisterPlugin {
                    plugin_id: "corvid.hosts-only".into(),
                    plugin_version: "0.1.0".into(),
                    requested_permissions: vec!["read.hosts".into()],
                    auth_token: None,
                }),
            ))
            .await
            .unwrap();
        let _ = reader.next_envelope().await.unwrap().unwrap();

        // read.hosts allowed.
        writer
            .envelope(&session.envelope(Some("hosts".into()), Body::ListHubHosts(ListHubHosts {})))
            .await
            .unwrap();
        assert!(matches!(
            reader.next_envelope().await.unwrap().unwrap().body,
            Some(Body::HubHostList(r)) if r.hosts.len() == 1
        ));

        // read.agents denied.
        writer
            .envelope(&session.envelope(
                Some("agents".into()),
                Body::ListHubAgents(ListHubAgents { host_id: None }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            reader.next_envelope().await.unwrap().unwrap().body,
            Some(Body::Error(e)) if e.code == "PermissionDenied"
        ));

        drop((writer, reader));
        drop(ext_stop_tx);
        drop(hub_stop_tx);
        ext_task.await.unwrap().unwrap();
        hub_task.await.unwrap().unwrap();
    }
}
