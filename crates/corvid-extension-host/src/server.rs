use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use compio::io::util::Splittable;
use compio::runtime::spawn;
use compio::time::timeout;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    InvokePluginAction, OpenPluginSurface, PluginRegistered, Pong, RetirePlugin,
};
use corvid_protocol::{
    COMMAND_TIMEOUT, CompioFrameReader, CompioFrameWriter, DESKTOP_FOCUS_TARGET_CAPABILITY,
    EXTENSION_HOST_CAPABILITY, FrameRole, PeerRole, ProtocolFault, Session, accept_hello,
    valid_toolbar_item,
};
use uuid::Uuid;

use crate::host::{ExtensionRegistry, ToolbarItemState};
use crate::permissions::PluginPermission;

const MAX_PEERS: usize = 32;
const OUTBOUND_QUEUE_LIMIT: usize = 32;
const EVENT_QUEUE_LIMIT: usize = 128;
const MAX_PENDING_ACTIONS_PER_PLUGIN: usize = 8;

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
}

struct PeerEntry {
    generation: Uuid,
    tx: async_channel::Sender<OutboundCommand>,
}

struct ServerInner {
    registry: ExtensionRegistry,
    peers: HashMap<String, PeerEntry>,
    pending_actions: HashMap<String, Vec<String>>,
    events_tx: async_channel::Sender<ExtensionHostEvent>,
}

#[derive(Clone)]
pub struct ExtensionServerHandle {
    inner: Arc<Mutex<ServerInner>>,
}

impl ExtensionServerHandle {
    pub fn with_registry<R>(&self, f: impl FnOnce(&mut ExtensionRegistry) -> R) -> R {
        let mut inner = self.inner.lock().unwrap();
        f(&mut inner.registry)
    }

    pub fn registry_clone(&self) -> ExtensionRegistry {
        self.inner.lock().unwrap().registry.clone()
    }

    pub fn replace_registry(&self, mut registry: ExtensionRegistry) {
        let retire_txs: Vec<async_channel::Sender<OutboundCommand>> = {
            let mut inner = self.inner.lock().unwrap();
            let retired_ids: HashSet<String> = inner
                .peers
                .keys()
                .filter(|plugin_id| {
                    if !registry.is_enabled(plugin_id) {
                        return true;
                    }
                    let old_perms = inner
                        .registry
                        .plugins()
                        .iter()
                        .find(|p| p.manifest.id == **plugin_id)
                        .map(|p| &p.manifest.permissions);
                    let new_perms = registry
                        .plugins()
                        .iter()
                        .find(|p| p.manifest.id == **plugin_id)
                        .map(|p| &p.manifest.permissions);
                    old_perms != new_perms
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
            retired_ids
                .into_iter()
                .filter_map(|id| inner.peers.remove(&id))
                .map(|peer| peer.tx)
                .collect()
        };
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
        let peers: Vec<(String, async_channel::Sender<OutboundCommand>)> = {
            let mut inner = self.inner.lock().unwrap();
            inner
                .peers
                .drain()
                .map(|(id, peer)| (id, peer.tx))
                .collect()
        };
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
        let runtime = ExtensionRuntime::create_all(runtime_dir)?;
        let (events_tx, events_rx) = async_channel::bounded(EVENT_QUEUE_LIMIT);
        let handle = ExtensionServerHandle {
            inner: Arc::new(Mutex::new(ServerInner {
                registry,
                peers: HashMap::new(),
                pending_actions: HashMap::new(),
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
                break;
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
    let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly).await?;
    let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly).await?;

    let hello = timeout(COMMAND_TIMEOUT, reader.next_envelope())
        .await
        .context("Extension Hello timed out")??
        .context("missing Extension Hello")?;
    let (session, reply) = match accept_hello(
        &hello,
        PeerRole::Extension,
        host_id,
        epoch,
        &[EXTENSION_HOST_CAPABILITY, DESKTOP_FOCUS_TARGET_CAPABILITY],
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

    let plugin_id = reg.plugin_id.clone();
    let generation = Uuid::new_v4();
    let (cmd_tx, cmd_rx) = async_channel::bounded(OUTBOUND_QUEUE_LIMIT);
    enum RegistrationDecision {
        Accepted {
            granted: Vec<PluginPermission>,
            pending_actions: Vec<String>,
        },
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
                let granted: Vec<PluginPermission> = if reg.requested_permissions.is_empty() {
                    manifest_perms.iter().copied().collect()
                } else {
                    manifest_perms
                        .iter()
                        .copied()
                        .filter(|perm| reg.requested_permissions.iter().any(|r| r == perm.as_str()))
                        .collect()
                };
                inner.peers.insert(
                    plugin_id.clone(),
                    PeerEntry {
                        generation,
                        tx: cmd_tx.clone(),
                    },
                );
                let pending_actions = inner.pending_actions.remove(&plugin_id).unwrap_or_default();
                let _ = inner
                    .events_tx
                    .try_send(ExtensionHostEvent::PluginConnected {
                        plugin_id: plugin_id.clone(),
                        granted_permissions: granted.clone(),
                    });
                RegistrationDecision::Accepted {
                    granted,
                    pending_actions,
                }
            }
        }
    };
    let (granted, pending_actions) = match decision {
        RegistrationDecision::Accepted {
            granted,
            pending_actions,
        } => (granted, pending_actions),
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
    let reader_task = spawn(async move {
        while let Ok(Some(env)) = reader.next_envelope().await {
            if in_tx.send(Some(env)).await.is_err() {
                return;
            }
        }
        let _ = in_tx.send(None).await;
    });

    let mut next_server_req: u64 = 1;
    let mut server_closed = false;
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
                let request_id = envelope.request_id.clone();
                let body = match session.validate_request(&envelope) {
                    Ok(body) => body,
                    Err(fault) => {
                        send_reply(&session, &mut writer, request_id, Body::Error(fault.into_wire())).await?;
                        continue;
                    }
                };
                let reply_body = handle_rpc(&handle, &plugin_id, &granted_set, body.clone());
                send_reply(&session, &mut writer, request_id, reply_body).await?;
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
                            server_closed = true;
                            break;
                        }
                        continue;
                    }
                };
                send_reply(&session, &mut writer, Some(req_id), body).await?;
            }
        }
    }
    drop(writer);
    drop(in_rx);
    if !server_closed {
        let _ = reader_task.await;
    }

    let mut inner = handle.inner.lock().unwrap();
    if inner
        .peers
        .get(&plugin_id)
        .is_some_and(|peer| peer.generation == generation)
    {
        inner.peers.remove(&plugin_id);
        let _ = inner
            .events_tx
            .try_send(ExtensionHostEvent::PluginDisconnected { plugin_id });
    }
    Ok(())
}

fn handle_rpc(
    handle: &ExtensionServerHandle,
    plugin_id: &str,
    granted: &BTreeSet<PluginPermission>,
    body: Body,
) -> Body {
    match body {
        Body::Ping(_) => Body::Pong(Pong {}),
        Body::UpsertToolbarItem(item) => {
            if !granted.contains(&PluginPermission::UiToolbar) {
                return Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted ui.toolbar permission",
                    )
                    .into_wire(),
                );
            }
            if item.plugin_id != plugin_id || !valid_toolbar_item(&item) {
                return Body::Error(
                    ProtocolFault::new("InvalidArgument", "invalid toolbar item or plugin_id")
                        .into_wire(),
                );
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
                    Body::Pong(Pong {})
                }
                Err(err) => Body::Error(
                    ProtocolFault::new("PermissionDenied", &err.to_string()).into_wire(),
                ),
            }
        }
        Body::RemoveToolbarItem(rem) => {
            if !granted.contains(&PluginPermission::UiToolbar) {
                return Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted ui.toolbar permission",
                    )
                    .into_wire(),
                );
            }
            if rem.plugin_id != plugin_id {
                return Body::Error(
                    ProtocolFault::new("InvalidArgument", "plugin_id mismatch").into_wire(),
                );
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
                    Body::Pong(Pong {})
                }
                Err(err) => Body::Error(
                    ProtocolFault::new("PermissionDenied", &err.to_string()).into_wire(),
                ),
            }
        }
        Body::FocusDesktopTarget(focus) => {
            if !granted.contains(&PluginPermission::ActionFocus) {
                return Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted action.focus permission",
                    )
                    .into_wire(),
                );
            }
            let Ok(host_id) = Uuid::parse_str(&focus.host_id) else {
                return Body::Error(
                    ProtocolFault::new("InvalidArgument", "invalid host_id").into_wire(),
                );
            };
            let Ok(remote_epoch) = Uuid::parse_str(&focus.remote_epoch) else {
                return Body::Error(
                    ProtocolFault::new("InvalidArgument", "invalid remote_epoch").into_wire(),
                );
            };
            let agent_run_id = match focus.agent_run_id.as_deref() {
                Some(raw) => match Uuid::parse_str(raw) {
                    Ok(id) => Some(id),
                    Err(_) => {
                        return Body::Error(
                            ProtocolFault::new("InvalidArgument", "invalid agent_run_id")
                                .into_wire(),
                        );
                    }
                },
                None => None,
            };
            let pane_id = match focus.pane_id.as_deref() {
                Some(raw) => match Uuid::parse_str(raw) {
                    Ok(id) => Some(id),
                    Err(_) => {
                        return Body::Error(
                            ProtocolFault::new("InvalidArgument", "invalid pane_id").into_wire(),
                        );
                    }
                },
                None => None,
            };
            let inner = handle.inner.lock().unwrap();
            if let Err(err) = inner.registry.authorize_focus(plugin_id) {
                return Body::Error(
                    ProtocolFault::new("PermissionDenied", &err.to_string()).into_wire(),
                );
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
            Body::Pong(Pong {})
        }
        _ => Body::Error(
            ProtocolFault::new("UnsupportedCapability", "unsupported ExtensionHost RPC")
                .into_wire(),
        ),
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
}
