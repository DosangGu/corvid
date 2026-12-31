use std::time::Duration;

use crate::runtime::executor::Instant;
use crate::runtime::executor::time::{sleep_until, timeout};
use crate::runtime::identity::Identity;
use crate::runtime::platform::{FrameReader, FrameWriter, ReadHalf, Stream, WriteHalf};
use crate::server::incoming::Incoming;
use crate::sync::metadata::{MetadataView, Recovery, SaveState};
use crate::sync::snapshot::{self, LiveWatch};
use crate::workspaces::Workspaces;
use anyhow::{Context, Result};
use corvid_protocol::snapshot::{SNAPSHOT_CAPABILITY, WATCH_CAPABILITY};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    ConnectionStatus, Envelope, HostInfo, LayoutRecovery, PersistenceState, Pong, TabInfo,
    WorkspaceInfo, WorkspaceList,
};
use corvid_protocol::{
    CAPABILITY_QUERY, COLD_SNAPSHOT_CAPABILITY, COMMAND_TIMEOUT, CONTROL_PLUGIN_PANES_CAPABILITY,
    FrameRole, MAX_REMOTE_SERVICE_SUBSCRIPTIONS, MIN_COMPATIBLE_CLIENT_VERSION,
    PLUGIN_RESUME_CAPABILITY, PROTOCOL_MAJOR, PROTOCOL_MINOR, PeerRole, ProtocolFault,
    REMOTE_SERVICE_BUS_CAPABILITY, REMOTE_SERVICE_EVENTS_CAPABILITY, Session,
    WORKSPACE_MEDIATION_CAPABILITY, accept_hello_with_compatibility,
};

const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const CAPABILITIES: &[&str] = &[
    "host.v1",
    CAPABILITY_QUERY,
    "ping.v1",
    "connection_status.v1",
    "list.v1",
    "list_clients.v1",
    SNAPSHOT_CAPABILITY,
    WATCH_CAPABILITY,
    COLD_SNAPSHOT_CAPABILITY,
    corvid_protocol::PROGRAM_RESUME_CAPABILITY,
    WORKSPACE_MEDIATION_CAPABILITY,
    REMOTE_SERVICE_BUS_CAPABILITY,
    REMOTE_SERVICE_EVENTS_CAPABILITY,
    CONTROL_PLUGIN_PANES_CAPABILITY,
    PLUGIN_RESUME_CAPABILITY,
];

#[derive(Clone, Copy)]
struct ControlNegotiated {
    mediation: bool,
    remote_service_bus: bool,
    remote_service_events: bool,
    control_plugin_panes: bool,
    plugin_resume: bool,
}

pub(crate) async fn serve(
    stream: Stream,
    identity: &Identity,
    metadata: &MetadataView,
    workspaces: &Workspaces,
) -> Result<()> {
    let Some((session, reader, writer, negotiated)) = timeout(
        COMMAND_TIMEOUT,
        handshake_control(stream, identity, CAPABILITIES),
    )
    .await??
    else {
        return Ok(());
    };

    Control {
        session,
        writer,
        metadata,
        workspaces,
        negotiated,
    }
    .run(reader)
    .await
}

struct Control<'a> {
    session: Session,
    writer: FrameWriter<WriteHalf>,
    metadata: &'a MetadataView,
    workspaces: &'a Workspaces,
    negotiated: ControlNegotiated,
}

impl Control<'_> {
    async fn run(mut self, mut reader: FrameReader<ReadHalf>) -> Result<()> {
        while let Some(request) = timeout(IDLE_TIMEOUT, reader.next_envelope()).await?? {
            let watch = match self.session.validate_request(&request) {
                Ok(Body::GetSnapshot(_)) => false,
                Ok(Body::SnapshotWatch(_)) => true,
                Ok(Body::SubscribeRemoteService(sub)) => {
                    let sub = sub.clone();
                    if !self.negotiated.remote_service_events {
                        self.reply(
                            request.request_id,
                            Body::Error(
                                ProtocolFault::new(
                                    "UnsupportedCapability",
                                    "remote service events were not negotiated",
                                )
                                .into_wire(),
                            ),
                        )
                        .await?;
                        continue;
                    }
                    if let Err(fault) =
                        validate_optional_host_id(sub.host_id.as_deref(), &self.session.host_id)
                    {
                        self.reply(request.request_id, Body::Error(fault.into_wire()))
                            .await?;
                        continue;
                    }
                    match self
                        .workspaces
                        .plugins()
                        .subscribe_service_stream(&sub.service_id, sub.topics)
                    {
                        Ok(rx) => {
                            self.reply(request.request_id, Body::Pong(Pong {})).await?;
                            return self.stream_service_events(reader, sub.service_id, rx).await;
                        }
                        Err(fault) => {
                            self.reply(request.request_id, Body::Error(fault.into_wire()))
                                .await?;
                            continue;
                        }
                    }
                }
                _ => {
                    self.respond(request).await?;
                    continue;
                }
            };
            match self.workspaces.snapshot(watch).await {
                Ok(capture) => {
                    let live = snapshot::transfer(
                        capture,
                        request.request_id,
                        &self.session,
                        &mut self.writer,
                        self.workspaces,
                    )
                    .await?;
                    if let Some(live) = live {
                        return self.watch(reader, live).await;
                    }
                }
                Err(fault) => {
                    self.reply(request.request_id, Body::Error(fault.into_wire()))
                        .await?
                }
            }
        }
        Ok(())
    }

    async fn respond(&mut self, request: Envelope) -> Result<bool> {
        let validated = self.session.validate_request(&request);
        let valid = validated.is_ok();
        let body = match validated {
            Ok(Body::Ping(_)) => Body::Pong(Pong {}),
            Ok(Body::GetHost(_)) => Body::HostInfo(HostInfo {
                host_id: self.session.host_id.clone(),
                server_epoch: self.session.server_epoch.clone(),
            }),
            Ok(Body::GetCapabilities(_)) => Body::Capabilities(self.session.description()),
            Ok(Body::GetConnectionStatus(_)) => {
                Body::ConnectionStatus(status(self.metadata, self.workspaces).await)
            }
            Ok(Body::ListWorkspaces(_)) => Body::WorkspaceList(inventory(self.metadata)),
            Ok(Body::ListClients(_)) => Body::ClientList(self.workspaces.clients().await),
            Ok(Body::GetSnapshotPolicy(_)) => match self.workspaces.get_snapshot_policy().await {
                Ok(state) => Body::SnapshotPolicyState(state),
                Err(fault) => Body::Error(fault.into_wire()),
            },
            Ok(Body::SetSnapshotPolicy(req)) => match &req.policy {
                Some(policy) => match self.workspaces.set_snapshot_policy(*policy).await {
                    Ok(state) => Body::SnapshotPolicyState(state),
                    Err(fault) => Body::Error(fault.into_wire()),
                },
                None => Body::Error(
                    ProtocolFault::new("InvalidMessage", "missing snapshot policy configuration")
                        .into_wire(),
                ),
            },
            Ok(Body::ClearSnapshots(req)) => {
                match req
                    .pane_id
                    .as_deref()
                    .map(uuid::Uuid::parse_str)
                    .transpose()
                {
                    Ok(pane_id) => match self.workspaces.clear_snapshots(pane_id).await {
                        Ok(cleared) => Body::SnapshotsCleared(cleared),
                        Err(fault) => Body::Error(fault.into_wire()),
                    },
                    Err(_) => Body::Error(
                        ProtocolFault::new("InvalidMessage", "invalid pane_id").into_wire(),
                    ),
                }
            }
            Ok(Body::WorkspaceReadFileRequest(req)) => {
                if !self.negotiated.mediation {
                    Body::Error(
                        ProtocolFault::new(
                            "UnsupportedCapability",
                            "workspace mediation was not negotiated",
                        )
                        .into_wire(),
                    )
                } else if let Err(fault) =
                    validate_optional_host_id(req.host_id.as_deref(), &self.session.host_id)
                {
                    Body::Error(fault.into_wire())
                } else {
                    let req = req.clone();
                    let metadata = self.metadata.clone();
                    run_blocking_mediation(move || {
                        let (raw_root, canonical_root) =
                            crate::workspaces::io::resolve_workspace_roots(
                                &metadata,
                                &req.workspace_id,
                            )?;
                        crate::workspaces::io::read_workspace_file_in_roots(
                            &raw_root,
                            &canonical_root,
                            &req,
                        )
                        .map(Body::WorkspaceReadFileResponse)
                    })
                    .await
                }
            }
            Ok(Body::WorkspaceListDirRequest(req)) => {
                if !self.negotiated.mediation {
                    Body::Error(
                        ProtocolFault::new(
                            "UnsupportedCapability",
                            "workspace mediation was not negotiated",
                        )
                        .into_wire(),
                    )
                } else if let Err(fault) =
                    validate_optional_host_id(req.host_id.as_deref(), &self.session.host_id)
                {
                    Body::Error(fault.into_wire())
                } else {
                    let req = req.clone();
                    let metadata = self.metadata.clone();
                    run_blocking_mediation(move || {
                        let root = crate::workspaces::io::resolve_workspace_root(
                            &metadata,
                            &req.workspace_id,
                        )?;
                        crate::workspaces::io::list_workspace_dir(&root, &req)
                            .map(Body::WorkspaceListDirResponse)
                    })
                    .await
                }
            }
            Ok(Body::WorkspaceGitQueryRequest(req)) => {
                if !self.negotiated.mediation {
                    Body::Error(
                        ProtocolFault::new(
                            "UnsupportedCapability",
                            "workspace mediation was not negotiated",
                        )
                        .into_wire(),
                    )
                } else if let Err(fault) =
                    validate_optional_host_id(req.host_id.as_deref(), &self.session.host_id)
                {
                    Body::Error(fault.into_wire())
                } else {
                    let req = req.clone();
                    let metadata = self.metadata.clone();
                    run_blocking_mediation(move || {
                        let root = crate::workspaces::io::resolve_workspace_root(
                            &metadata,
                            &req.workspace_id,
                        )?;
                        crate::workspaces::io::query_workspace_git(&root, &req)
                            .map(Body::WorkspaceGitQueryResponse)
                    })
                    .await
                }
            }
            Ok(Body::WorkspaceScmQueryRequest(req)) => {
                if !self.negotiated.mediation {
                    Body::Error(
                        ProtocolFault::new(
                            "UnsupportedCapability",
                            "workspace mediation was not negotiated",
                        )
                        .into_wire(),
                    )
                } else if let Err(fault) =
                    validate_optional_host_id(req.host_id.as_deref(), &self.session.host_id)
                {
                    Body::Error(fault.into_wire())
                } else {
                    let req = req.clone();
                    let metadata = self.metadata.clone();
                    run_blocking_mediation(move || {
                        let root = crate::workspaces::io::resolve_workspace_root(
                            &metadata,
                            &req.workspace_id,
                        )?;
                        crate::workspaces::io::query_workspace_scm(&root, &req)
                            .map(Body::WorkspaceScmQueryResponse)
                    })
                    .await
                }
            }
            Ok(Body::CallService(call)) => {
                if !self.negotiated.remote_service_bus {
                    Body::Error(
                        ProtocolFault::new(
                            "UnsupportedCapability",
                            "remote service bus was not negotiated",
                        )
                        .into_wire(),
                    )
                } else if let Err(fault) =
                    validate_optional_host_id(call.host_id.as_deref(), &self.session.host_id)
                {
                    Body::Error(fault.into_wire())
                } else if call.service_id == "corvid.mcp.v1" {
                    match handle_builtin_mcp_service(
                        self.metadata,
                        self.workspaces,
                        "",
                        &call.method,
                        &call.payload_json,
                    )
                    .await
                    {
                        Ok(resp) => Body::ServiceResponse(resp),
                        Err(fault) => Body::Error(fault.into_wire()),
                    }
                } else {
                    let caller = self
                        .session
                        .controller_id
                        .as_deref()
                        .unwrap_or("corvid.remote");
                    match self
                        .workspaces
                        .plugins()
                        .call_service(
                            caller,
                            &call.service_id,
                            &call.method,
                            call.payload_json.clone(),
                        )
                        .await
                    {
                        Ok(resp) => Body::ServiceResponse(resp),
                        Err(fault) => Body::Error(fault.into_wire()),
                    }
                }
            }
            Ok(Body::ControlOpenPluginPane(req)) => {
                if !self.negotiated.control_plugin_panes {
                    Body::Error(
                        ProtocolFault::new(
                            "UnsupportedCapability",
                            "daemon-authoritative plugin panes were not negotiated",
                        )
                        .into_wire(),
                    )
                } else if let Err(fault) =
                    validate_optional_host_id(req.host_id.as_deref(), &self.session.host_id)
                {
                    Body::Error(fault.into_wire())
                } else {
                    match parse_control_open_plugin_pane(req) {
                        Ok(spec) => match self.workspaces.open_plugin_pane(spec).await {
                            Ok(loc) => {
                                Body::PluginPaneOpened(corvid_protocol::wire::PluginPaneOpened {
                                    pane_id: loc.pane.to_string(),
                                    tab_id: loc.tab.to_string(),
                                    workspace_id: loc.workspace.to_string(),
                                    host_id: self.session.host_id.clone(),
                                })
                            }
                            Err(fault) => Body::Error(fault.into_wire()),
                        },
                        Err(fault) => Body::Error(fault.into_wire()),
                    }
                }
            }
            Ok(Body::ControlRegisterPaneResume(req)) => {
                if !self.negotiated.plugin_resume {
                    Body::Error(
                        ProtocolFault::new(
                            "UnsupportedCapability",
                            "plugin pane resume was not negotiated",
                        )
                        .into_wire(),
                    )
                } else {
                    match parse_control_register_pane_resume(req, &self.session.server_epoch) {
                        Ok(spec) => match self.workspaces.register_plugin_resume(spec).await {
                            Ok(()) => Body::Pong(Pong {}),
                            Err(fault) => Body::Error(fault.into_wire()),
                        },
                        Err(fault) => Body::Error(fault.into_wire()),
                    }
                }
            }
            Ok(Body::ControlClearPaneResume(req)) => {
                if !self.negotiated.plugin_resume {
                    Body::Error(
                        ProtocolFault::new(
                            "UnsupportedCapability",
                            "plugin pane resume was not negotiated",
                        )
                        .into_wire(),
                    )
                } else {
                    match parse_control_clear_pane_resume(req, &self.session.server_epoch) {
                        Ok(spec) => match self.workspaces.clear_plugin_resume(spec).await {
                            Ok(()) => Body::Pong(Pong {}),
                            Err(fault) => Body::Error(fault.into_wire()),
                        },
                        Err(fault) => Body::Error(fault.into_wire()),
                    }
                }
            }
            Ok(Body::UnsubscribeRemoteService(_)) => {
                if !self.negotiated.remote_service_events {
                    Body::Error(
                        ProtocolFault::new(
                            "UnsupportedCapability",
                            "remote service events were not negotiated",
                        )
                        .into_wire(),
                    )
                } else {
                    Body::Pong(Pong {})
                }
            }
            Ok(_) => Body::Error(
                ProtocolFault::new("UnsupportedCapability", "unavailable control method")
                    .into_wire(),
            ),
            Err(error) => Body::Error(error.into_wire()),
        };
        self.reply(request.request_id, body).await?;
        Ok(valid)
    }

    async fn reply(&mut self, request_id: Option<String>, body: Body) -> Result<()> {
        let reply = self.session.envelope(request_id, body);
        timeout(COMMAND_TIMEOUT, self.writer.envelope(&reply)).await??;
        Ok(())
    }

    async fn watch(mut self, reader: FrameReader<ReadHalf>, mut live: LiveWatch) -> Result<()> {
        let mut incoming = Incoming::start(reader);
        let mut idle = Instant::now() + IDLE_TIMEOUT;
        loop {
            corvid_async::select! {
                _ = sleep_until(idle) => return Ok(()),
                request = incoming.requests.recv() => {
                    let Some(request) = request else { return Ok(()) };
                    if self.respond(request?).await? {
                        idle = Instant::now() + IDLE_TIMEOUT;
                    }
                }
                delta = live.watch.next() => {
                    let result = match delta {
                        Ok(delta) => snapshot::send_delta(
                            &self.session, &mut self.writer, &live.watch, &mut live.sequence, &delta,
                        ).await,
                        Err(fault) => Err(fault.into()),
                    };
                    if let Err(error) = result {
                        if let Some(fault) = error.downcast_ref::<ProtocolFault>() {
                            let frame = snapshot::event(
                                &self.session, &live.watch.id, None, Body::Error(fault.clone().into_wire()),
                            );
                            drop(live);
                            timeout(COMMAND_TIMEOUT, self.writer.envelope(&frame)).await??;
                        }
                        return Err(error);
                    }
                }
            }
        }
    }

    async fn stream_service_events(
        mut self,
        reader: FrameReader<ReadHalf>,
        initial_service_id: String,
        initial_rx: corvid_extension_host::ServiceEventReceiver,
    ) -> Result<()> {
        use std::collections::HashMap;

        let (event_tx, event_rx) =
            async_channel::bounded::<corvid_extension_host::ServiceStreamItem>(128);
        let spawn_forwarder = |rx: corvid_extension_host::ServiceEventReceiver| {
            let (stop_tx, stop_rx) = async_channel::bounded::<()>(1);
            let tx = event_tx.clone();
            compio::runtime::spawn(async move {
                loop {
                    corvid_async::select! {
                        _ = stop_rx.recv() => break,
                        item = rx.recv() => {
                            let Some(item) = item else { break };
                            if tx.send(item).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                drop(rx);
            })
            .detach();
            stop_tx
        };

        let mut subs: HashMap<String, async_channel::Sender<()>> = HashMap::new();
        subs.insert(initial_service_id, spawn_forwarder(initial_rx));

        let mut incoming = Incoming::start(reader);
        let mut idle = Instant::now() + IDLE_TIMEOUT;
        let host_id = self.session.host_id.clone();

        loop {
            corvid_async::select! {
                _ = sleep_until(idle) => return Ok(()),
                request = incoming.requests.recv() => {
                    let Some(request) = request else { return Ok(()) };
                    let request = request?;
                    idle = Instant::now() + IDLE_TIMEOUT;
                    let request_id = request.request_id.clone();
                    match self.session.validate_request(&request) {
                        Ok(Body::Ping(_)) => {
                            self.reply(request_id, Body::Pong(Pong {})).await?;
                        }
                        Ok(Body::SubscribeRemoteService(sub)) => {
                            if let Err(fault) = validate_optional_host_id(
                                sub.host_id.as_deref(),
                                &self.session.host_id,
                            ) {
                                self.reply(request_id, Body::Error(fault.into_wire())).await?;
                                continue;
                            }
                            if !subs.contains_key(&sub.service_id)
                                && subs.len() >= MAX_REMOTE_SERVICE_SUBSCRIPTIONS
                            {
                                let fault = ProtocolFault::new(
                                    "ResourceExhausted",
                                    "too many remote service subscriptions on one stream",
                                );
                                self.reply(request_id, Body::Error(fault.into_wire())).await?;
                                continue;
                            }
                            match self
                                .workspaces
                                .plugins()
                                .subscribe_service_stream(&sub.service_id, sub.topics.clone())
                            {
                                Ok(rx) => {
                                    subs.insert(sub.service_id.clone(), spawn_forwarder(rx));
                                    self.reply(request_id, Body::Pong(Pong {})).await?;
                                }
                                Err(fault) => {
                                    self.reply(request_id, Body::Error(fault.into_wire())).await?;
                                }
                            }
                        }
                        Ok(Body::UnsubscribeRemoteService(unsub)) => {
                            if let Err(fault) = validate_optional_host_id(
                                unsub.host_id.as_deref(),
                                &self.session.host_id,
                            ) {
                                self.reply(request_id, Body::Error(fault.into_wire())).await?;
                                continue;
                            }
                            subs.remove(&unsub.service_id);
                            self.reply(request_id, Body::Pong(Pong {})).await?;
                        }
                        Ok(_) => {
                            let fault = ProtocolFault::new(
                                "UnsupportedCapability",
                                "request is unavailable while streaming service events",
                            );
                            self.reply(request_id, Body::Error(fault.into_wire())).await?;
                        }
                        Err(fault) => {
                            self.reply(request_id, Body::Error(fault.into_wire())).await?;
                        }
                    }
                }
                item = event_rx.recv() => {
                    let Ok(item) = item else { return Ok(()) };
                    idle = Instant::now() + IDLE_TIMEOUT;
                    let body = match item {
                        corvid_extension_host::ServiceStreamItem::Events(mut batch) => {
                            for ev in &mut batch.events {
                                ev.host_id = Some(host_id.clone());
                            }
                            Body::ServiceEventBatch(batch)
                        }
                        corvid_extension_host::ServiceStreamItem::ProviderChanged(mut changed) => {
                            changed.host_id = Some(host_id.clone());
                            Body::ServiceProviderChanged(changed)
                        }
                    };
                    let envelope = self.session.envelope(None, body);
                    timeout(COMMAND_TIMEOUT, self.writer.envelope(&envelope)).await??;
                }
            }
        }
    }
}

async fn status(metadata: &MetadataView, workspaces: &Workspaces) -> ConnectionStatus {
    let persistence = match metadata.save_state() {
        SaveState::Saved => PersistenceState::Saved,
        SaveState::Pending => PersistenceState::Pending,
        SaveState::Failed => PersistenceState::Failed,
    };
    let recovery = match metadata.recovery {
        Recovery::Normal => LayoutRecovery::Normal,
        Recovery::Backup => LayoutRecovery::Backup,
        Recovery::Fresh => LayoutRecovery::Fresh,
    };
    let terminal_live = workspaces.runtime_status().await;
    ConnectionStatus {
        terminal_live,
        persistence: persistence as i32,
        layout_recovery: recovery as i32,
    }
}

fn inventory(metadata: &MetadataView) -> WorkspaceList {
    let layout = metadata.display_layout();
    let workspaces = layout
        .workspaces
        .iter()
        .map(|workspace| WorkspaceInfo {
            workspace_id: workspace.id.to_string(),
            label: workspace.label.clone(),
            tabs: workspace
                .tabs
                .iter()
                .map(|tab| {
                    let mut pane_ids = Vec::new();
                    tab.root.pane_ids(&mut pane_ids);
                    TabInfo {
                        tab_id: tab.id.to_string(),
                        label: tab.label.clone(),
                        pane_ids,
                    }
                })
                .collect(),
        })
        .collect();
    WorkspaceList { workspaces }
}

fn mediation_pool() -> &'static (async_channel::Sender<()>, async_channel::Receiver<()>) {
    static POOL: std::sync::OnceLock<(async_channel::Sender<()>, async_channel::Receiver<()>)> =
        std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let (tx, rx) = async_channel::bounded(4);
        for _ in 0..4 {
            let _ = tx.try_send(());
        }
        (tx, rx)
    })
}

struct MediationPermit(&'static async_channel::Sender<()>);

impl Drop for MediationPermit {
    fn drop(&mut self) {
        let _ = self.0.try_send(());
    }
}

async fn run_blocking_mediation(
    op: impl FnOnce() -> Result<Body, ProtocolFault> + Send + 'static,
) -> Body {
    let (tx_pool, rx_pool) = mediation_pool();
    let Ok(Ok(())) = timeout(COMMAND_TIMEOUT, rx_pool.recv()).await else {
        return Body::Error(
            ProtocolFault::new("ResourceExhausted", "workspace mediation is busy").into_wire(),
        );
    };
    let permit = MediationPermit(tx_pool);

    let (tx, rx) = async_channel::bounded(1);
    if std::thread::Builder::new()
        .name("corvid-workspace-io".into())
        .spawn(move || {
            let _permit = permit;
            let _ = tx.try_send(op());
        })
        .is_err()
    {
        return Body::Error(
            ProtocolFault::new("Internal", "failed to spawn workspace mediation worker")
                .into_wire(),
        );
    }
    match rx.recv().await {
        Ok(Ok(body)) => body,
        Ok(Err(fault)) => Body::Error(fault.into_wire()),
        Err(_) => Body::Error(
            ProtocolFault::new("Internal", "workspace mediation worker stopped").into_wire(),
        ),
    }
}

type Connection = (Session, FrameReader<ReadHalf>, FrameWriter<WriteHalf>);

pub(crate) async fn handshake(
    stream: Stream,
    identity: &Identity,
    role: PeerRole,
    capabilities: &[&str],
) -> Result<Option<Connection>> {
    Ok(handshake_inner(stream, identity, role, capabilities)
        .await?
        .map(|(session, reader, writer, _)| (session, reader, writer)))
}

async fn handshake_control(
    stream: Stream,
    identity: &Identity,
    capabilities: &[&str],
) -> Result<
    Option<(
        Session,
        FrameReader<ReadHalf>,
        FrameWriter<WriteHalf>,
        ControlNegotiated,
    )>,
> {
    handshake_inner(stream, identity, PeerRole::Control, capabilities).await
}

async fn handshake_inner(
    stream: Stream,
    identity: &Identity,
    role: PeerRole,
    capabilities: &[&str],
) -> Result<
    Option<(
        Session,
        FrameReader<ReadHalf>,
        FrameWriter<WriteHalf>,
        ControlNegotiated,
    )>,
> {
    let (read, write) = crate::runtime::platform::split(stream);
    let (input, output) = match role {
        PeerRole::Control | PeerRole::Upgrade | PeerRole::Hub | PeerRole::Extension => {
            (FrameRole::StructuredOnly, FrameRole::StructuredOnly)
        }
        PeerRole::Tui => (FrameRole::StructuredOnly, FrameRole::TuiOutput),
    };
    let mut writer = FrameWriter::start(write, output).await?;
    let mut reader = FrameReader::start(read, input).await?;
    let request = reader
        .next_envelope()
        .await?
        .context("missing control Hello")?;
    let negotiated = negotiated_capabilities(&request);
    match accept_hello_with_compatibility(
        &request,
        role,
        &identity.host_id,
        &identity.epoch,
        capabilities,
        Some(env!("CARGO_PKG_VERSION")),
        Some(MIN_COMPATIBLE_CLIENT_VERSION),
    ) {
        Ok((session, reply)) => {
            writer.envelope(&reply).await?;
            Ok(Some((session, reader, writer, negotiated)))
        }
        Err(error) => {
            writer
                .envelope(&bootstrap_error(request.request_id, error))
                .await?;
            Ok(None)
        }
    }
}

fn requests_capability(request: &Envelope, cap: &str) -> bool {
    matches!(
        &request.body,
        Some(Body::Hello(hello))
            if hello
                .required_capabilities
                .iter()
                .any(|item| item == cap)
    )
}

fn negotiated_capabilities(request: &Envelope) -> ControlNegotiated {
    ControlNegotiated {
        mediation: requests_capability(request, WORKSPACE_MEDIATION_CAPABILITY),
        remote_service_bus: requests_capability(request, REMOTE_SERVICE_BUS_CAPABILITY),
        remote_service_events: requests_capability(request, REMOTE_SERVICE_EVENTS_CAPABILITY),
        control_plugin_panes: requests_capability(request, CONTROL_PLUGIN_PANES_CAPABILITY),
        plugin_resume: requests_capability(request, PLUGIN_RESUME_CAPABILITY),
    }
}

fn parse_control_register_pane_resume(
    req: &corvid_protocol::wire::ControlRegisterPaneResume,
    daemon_epoch: &str,
) -> std::result::Result<crate::workspaces::RegisterPluginResumeSpec, ProtocolFault> {
    let epoch = uuid::Uuid::parse_str(&req.epoch)
        .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid epoch"))?;
    let expected_epoch = uuid::Uuid::parse_str(daemon_epoch)
        .map_err(|_| ProtocolFault::new("Internal", "invalid daemon epoch"))?;
    if epoch != expected_epoch {
        return Err(ProtocolFault::new(
            "EpochMismatch",
            "server epoch does not match live daemon",
        ));
    }
    let pane_id = uuid::Uuid::parse_str(&req.pane_id)
        .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid pane_id"))?;
    Ok(crate::workspaces::RegisterPluginResumeSpec {
        plugin_id: req.plugin_id.clone(),
        pane_id,
        argv: req.argv.clone(),
        cwd: req.cwd.clone(),
        cwd_required: req.cwd_required,
        owner_pid: req.owner_pid,
    })
}

fn parse_control_clear_pane_resume(
    req: &corvid_protocol::wire::ControlClearPaneResume,
    daemon_epoch: &str,
) -> std::result::Result<crate::workspaces::ClearPluginResumeSpec, ProtocolFault> {
    let epoch = uuid::Uuid::parse_str(&req.epoch)
        .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid epoch"))?;
    let expected_epoch = uuid::Uuid::parse_str(daemon_epoch)
        .map_err(|_| ProtocolFault::new("Internal", "invalid daemon epoch"))?;
    if epoch != expected_epoch {
        return Err(ProtocolFault::new(
            "EpochMismatch",
            "server epoch does not match live daemon",
        ));
    }
    let pane_id = uuid::Uuid::parse_str(&req.pane_id)
        .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid pane_id"))?;
    Ok(crate::workspaces::ClearPluginResumeSpec {
        plugin_id: req.plugin_id.clone(),
        pane_id,
    })
}

fn parse_control_open_plugin_pane(
    req: &corvid_protocol::wire::ControlOpenPluginPane,
) -> std::result::Result<crate::workspaces::OpenPluginPaneSpec, ProtocolFault> {
    let workspace_id = uuid::Uuid::parse_str(&req.workspace_id)
        .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid workspace_id"))?;
    let source_pane_id = req
        .source_pane_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(uuid::Uuid::parse_str)
        .transpose()
        .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid source_pane_id"))?;
    let target = corvid_protocol::wire::PaneOpenTarget::try_from(req.target)
        .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid target"))?;
    let split_axis = if req.split_axis == corvid_protocol::wire::SplitAxis::Vertical as i32 {
        corvid_core::layout::Axis::Vertical
    } else {
        corvid_core::layout::Axis::Horizontal
    };
    Ok(crate::workspaces::OpenPluginPaneSpec {
        plugin_id: req.plugin_id.clone(),
        view_kind: req.view_kind.clone(),
        title: req.title.clone(),
        state_json: req.state_json.clone(),
        workspace_id,
        source_pane_id,
        target,
        split_axis,
    })
}

fn validate_optional_host_id(raw: Option<&str>, daemon_host_id: &str) -> Result<(), ProtocolFault> {
    let Some(raw) = raw else {
        return Ok(());
    };
    let requested = uuid::Uuid::parse_str(raw)
        .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid host_id"))?;
    let expected = uuid::Uuid::parse_str(daemon_host_id)
        .map_err(|_| ProtocolFault::new("Internal", "invalid daemon host_id"))?;
    if requested != expected {
        return Err(ProtocolFault::new(
            "HostMismatch",
            &format!("target host '{requested}' does not match daemon host '{expected}'"),
        ));
    }
    Ok(())
}

fn bootstrap_error(request_id: Option<String>, error: ProtocolFault) -> Envelope {
    Envelope {
        protocol_major: PROTOCOL_MAJOR,
        protocol_minor: PROTOCOL_MINOR,
        request_id: request_id.filter(|id| id.len() <= 256 && !id.chars().any(char::is_control)),
        body: Some(Body::Error(error.into_wire())),
        ..Default::default()
    }
}

fn normalize_agent_family(raw: &str) -> Option<&'static str> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower == "agy" || lower.starts_with("antigravity") {
        Some("agy")
    } else if lower == "claude" || lower.starts_with("claude-") {
        Some("claude")
    } else if lower == "codex" || lower.starts_with("codex-") {
        Some("codex")
    } else {
        None
    }
}

fn is_known_agent_name(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "agy" | "antigravity" | "claude" | "claude-code" | "codex"
    )
}

fn pane_agent_family(
    display: &crate::sync::metadata::DisplayLayout,
    pane_id: uuid::Uuid,
) -> Option<&'static str> {
    if let Some(status) = display.program_statuses.get(&pane_id)
        && let Some(family) = normalize_agent_family(&status.app)
    {
        return Some(family);
    }
    display
        .program_resumes
        .get(&pane_id)
        .and_then(|resume| normalize_agent_family(&resume.program))
}

fn is_live_agent_pane(display: &crate::sync::metadata::DisplayLayout, pane_id: uuid::Uuid) -> bool {
    if display.exit_statuses.contains_key(&pane_id) {
        return false;
    }
    if let Some(status) = display.program_statuses.get(&pane_id)
        && is_known_agent_name(&status.app)
    {
        return true;
    }
    display
        .program_resumes
        .get(&pane_id)
        .is_some_and(|resume| is_known_agent_name(&resume.program))
}

fn is_generic_ancestor_dir(path: &std::path::Path, home: Option<&std::path::Path>) -> bool {
    path.parent().is_none() || home.is_some_and(|h| path == h)
}

fn score_directory_match(
    query: &std::path::Path,
    candidate_dir: &std::path::Path,
    home: Option<&std::path::Path>,
) -> Option<usize> {
    if is_generic_ancestor_dir(query, home) {
        return None;
    }
    if query.starts_with(candidate_dir) {
        return Some(candidate_dir.as_os_str().len() + 10_000);
    }
    if candidate_dir.starts_with(query) {
        return Some(query.as_os_str().len());
    }
    None
}

fn is_safe_relative_path(raw: &str) -> bool {
    let path = std::path::Path::new(raw);
    !raw.is_empty()
        && !path.is_absolute()
        && path.components().all(|c| {
            matches!(
                c,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        })
}

#[derive(Clone)]
struct McpAgentCandidate {
    workspace_id: uuid::Uuid,
    pane_id: uuid::Uuid,
    pane_dir: Option<String>,
    ws_dir: Option<String>,
    agent_family: Option<&'static str>,
    is_working: bool,
}

fn narrow_by_directories(
    candidates: &[McpAgentCandidate],
    queries: &[&str],
    home: Option<&std::path::Path>,
) -> Option<Vec<McpAgentCandidate>> {
    let mut best_score = 0_usize;
    let mut matched: Vec<McpAgentCandidate> = Vec::new();
    for query_str in queries {
        let trimmed = query_str.trim();
        if trimmed.is_empty() {
            continue;
        }
        let query_path = std::path::Path::new(trimmed);
        for candidate in candidates {
            let candidate_best = [candidate.pane_dir.as_deref(), candidate.ws_dir.as_deref()]
                .into_iter()
                .flatten()
                .filter_map(|dir| {
                    score_directory_match(query_path, std::path::Path::new(dir), home)
                })
                .max();
            if let Some(score) = candidate_best {
                if score > best_score {
                    best_score = score;
                    matched.clear();
                    matched.push(candidate.clone());
                } else if score == best_score
                    && !matched.iter().any(|item| item.pane_id == candidate.pane_id)
                {
                    matched.push(candidate.clone());
                }
            }
        }
    }
    (!matched.is_empty()).then_some(matched)
}

async fn handle_builtin_mcp_service(
    metadata: &MetadataView,
    workspaces: &Workspaces,
    call_id: &str,
    method: &str,
    payload_json: &[u8],
) -> std::result::Result<corvid_protocol::wire::ServiceResponse, ProtocolFault> {
    match method {
        "list_providers" => {
            let providers = workspaces.plugins().mcp_providers();
            let bytes = serde_json::to_vec(&serde_json::json!({ "providers": providers }))
                .map_err(|e| ProtocolFault::new("Internal", &e.to_string()))?;
            Ok(corvid_protocol::wire::ServiceResponse {
                call_id: call_id.to_owned(),
                ok: true,
                payload_json: bytes,
                error_code: None,
                error_message: None,
            })
        }
        "resolve_active_agent" => {
            let display = metadata.display();
            let focus_hints = workspaces.active_mcp_focus_hints().await;
            resolve_active_agent_from_display(&display, &focus_hints, call_id, payload_json)
        }
        other => Err(ProtocolFault::new(
            "MethodNotFound",
            &format!("unknown method '{other}' on corvid.mcp.v1"),
        )),
    }
}

fn resolve_active_agent_from_display(
    display: &crate::sync::metadata::DisplayLayout,
    focus_hints: &crate::workspaces::McpFocusHints,
    call_id: &str,
    payload_json: &[u8],
) -> std::result::Result<corvid_protocol::wire::ServiceResponse, ProtocolFault> {
    #[derive(serde::Deserialize, Default)]
    struct ResolveReq {
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        roots: Vec<String>,
        #[serde(default)]
        client_name: Option<String>,
        #[serde(default)]
        relative_path_hint: Option<String>,
    }
    let req: ResolveReq = if payload_json.is_empty() {
        ResolveReq::default()
    } else {
        serde_json::from_slice(payload_json)
            .map_err(|e| ProtocolFault::new("InvalidArgument", &e.to_string()))?
    };

    let mut candidates: Vec<McpAgentCandidate> = Vec::new();
    for ws in &display.layout.workspaces {
        let ws_dir = ws
            .directory
            .as_deref()
            .and_then(|raw| std::str::from_utf8(raw).ok())
            .map(str::to_owned);
        for tab in &ws.tabs {
            for loc in display.layout.panes(ws.id, tab.id) {
                let pane_id = loc.pane;
                if is_live_agent_pane(display, pane_id) {
                    let pane_dir = display
                        .reported_directories
                        .get(&pane_id)
                        .map(|d| d.path.clone());
                    let agent_family = pane_agent_family(display, pane_id);
                    let is_working = display.program_statuses.get(&pane_id).is_some_and(|s| {
                        s.phase == corvid_protocol::wire::ProgramPhase::Working as i32
                    });
                    candidates.push(McpAgentCandidate {
                        workspace_id: ws.id,
                        pane_id,
                        pane_dir,
                        ws_dir: ws_dir.clone(),
                        agent_family,
                        is_working,
                    });
                }
            }
        }
    }

    let live_agent_count = candidates.len();
    let home = std::env::home_dir();

    if candidates.len() > 1
        && let Some(family) = req.client_name.as_deref().and_then(normalize_agent_family)
    {
        let matching: Vec<_> = candidates
            .iter()
            .filter(|c| c.agent_family == Some(family))
            .cloned()
            .collect();
        if !matching.is_empty() {
            candidates = matching;
        }
    }

    if candidates.len() > 1 {
        let root_refs: Vec<&str> = req.roots.iter().map(String::as_str).collect();
        if let Some(matched) = narrow_by_directories(&candidates, &root_refs, home.as_deref()) {
            candidates = matched;
        } else if let Some(cwd_str) = req.cwd.as_deref()
            && let Some(matched) = narrow_by_directories(&candidates, &[cwd_str], home.as_deref())
        {
            candidates = matched;
        }
    }

    if candidates.len() > 1
        && let Some(hint) = req
            .relative_path_hint
            .as_deref()
            .map(str::trim)
            .filter(|h| is_safe_relative_path(h))
    {
        let matching: Vec<_> = candidates
            .iter()
            .filter(|c| {
                [c.ws_dir.as_deref(), c.pane_dir.as_deref()]
                    .into_iter()
                    .flatten()
                    .any(|base| std::path::Path::new(base).join(hint).exists())
            })
            .cloned()
            .collect();
        if !matching.is_empty() {
            candidates = matching;
        }
    }

    if candidates.len() > 1 && !focus_hints.focused_locations.is_empty() {
        let pane_focused: Vec<_> = candidates
            .iter()
            .filter(|c| {
                focus_hints
                    .focused_locations
                    .contains(&(c.workspace_id, c.pane_id))
            })
            .cloned()
            .collect();
        if !pane_focused.is_empty() {
            candidates = pane_focused;
        } else {
            let ws_focused: Vec<_> = candidates
                .iter()
                .filter(|c| {
                    focus_hints
                        .focused_locations
                        .iter()
                        .any(|(ws, _)| *ws == c.workspace_id)
                })
                .cloned()
                .collect();
            if !ws_focused.is_empty() {
                candidates = ws_focused;
            }
        }
    }

    if candidates.len() > 1 {
        let working: Vec<_> = candidates
            .iter()
            .filter(|c| c.is_working)
            .cloned()
            .collect();
        if !working.is_empty() {
            candidates = working;
        }
    }

    if candidates.len() > 1 {
        let max_input = candidates
            .iter()
            .filter_map(|c| focus_hints.last_input_unix_ms.get(&c.pane_id).copied())
            .max();
        if let Some(max_ts) = max_input {
            let recent: Vec<_> = candidates
                .iter()
                .filter(|c| focus_hints.last_input_unix_ms.get(&c.pane_id) == Some(&max_ts))
                .cloned()
                .collect();
            if !recent.is_empty() {
                candidates = recent;
            }
        }
    }

    let (workspace_id, pane_id) = if candidates.len() == 1 {
        (
            Some(candidates[0].workspace_id),
            Some(candidates[0].pane_id),
        )
    } else {
        (None, None)
    };
    let bytes = serde_json::to_vec(&serde_json::json!({
        "workspace_id": workspace_id,
        "pane_id": pane_id,
        "live_agent_count": live_agent_count,
    }))
    .map_err(|e| ProtocolFault::new("Internal", &e.to_string()))?;
    Ok(corvid_protocol::wire::ServiceResponse {
        call_id: call_id.to_owned(),
        ok: true,
        payload_json: bytes,
        error_code: None,
        error_message: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_protocol::hello;

    #[test]
    fn mediation_capability_requires_explicit_hello_negotiation() {
        let without_cap = hello("h1".into(), None, vec!["snapshot.v1".into()]);
        assert!(!negotiated_capabilities(&without_cap).mediation);
        assert!(!negotiated_capabilities(&without_cap).remote_service_bus);
        assert!(!negotiated_capabilities(&without_cap).remote_service_events);

        let with_cap = hello(
            "h2".into(),
            None,
            vec![
                "snapshot.v1".into(),
                WORKSPACE_MEDIATION_CAPABILITY.into(),
                REMOTE_SERVICE_BUS_CAPABILITY.into(),
                REMOTE_SERVICE_EVENTS_CAPABILITY.into(),
            ],
        );
        assert!(negotiated_capabilities(&with_cap).mediation);
        assert!(negotiated_capabilities(&with_cap).remote_service_bus);
        assert!(negotiated_capabilities(&with_cap).remote_service_events);
    }

    #[cfg(unix)]
    #[compio::test]
    async fn cold_snapshot_control_rpcs_get_set_and_clear() {
        use corvid_protocol::wire::SnapshotPolicyConfig;
        use std::sync::Arc;

        assert!(CAPABILITIES.contains(&COLD_SNAPSHOT_CAPABILITY));

        let root = tempfile::tempdir_in(std::env::home_dir().unwrap()).unwrap();
        let runtime_dir = root.path().join("runtime");
        let state_dir = root.path().join("state");
        let state = corvid_protocol::unix::RuntimeDir::create_all(&state_dir).unwrap();
        let identity = Identity::load(&state).unwrap();
        let lock = state.lock_storage().unwrap();
        let (view, metadata, store_task) = crate::sync::metadata::start(state, lock).unwrap();
        let manager = Arc::new(
            crate::sync::cold_snapshots::ColdSnapshotManager::load(
                &state_dir,
                identity.host_id.clone(),
                crate::ColdSnapshotBootOverride::Inherit,
            )
            .unwrap(),
        );
        let workspaces = Arc::new(Workspaces::new_with_cold_snapshots(
            metadata,
            Some(Arc::clone(&manager)),
        ));

        let (ready_tx, ready_rx) = corvid_async::oneshot::channel::<()>();
        let (stop_tx, stop_rx) = async_channel::bounded::<()>(1);
        let ctl_runtime = runtime_dir.clone();
        let ctl_host_id = identity.host_id;
        let ctl_epoch = identity.epoch;
        let view_clone = view.clone();
        let ws_clone = Arc::clone(&workspaces);
        let server = compio::runtime::spawn(async move {
            let runtime_sock_dir = corvid_protocol::unix::RuntimeDir::create(&ctl_runtime).unwrap();
            let instance = runtime_sock_dir.lock_instance().unwrap();
            let listener = crate::runtime::platform::bind(
                &instance,
                corvid_protocol::unix::SocketRole::Control,
            )
            .await
            .unwrap();
            let _ = ready_tx.send(());
            loop {
                let accept = std::pin::pin!(listener.accept());
                let stop = std::pin::pin!(stop_rx.recv());
                match corvid_async::select! {
                    res = accept => res,
                    _ = stop => break,
                } {
                    Ok(Some(stream)) => {
                        let id = Identity {
                            host_id: ctl_host_id.clone(),
                            epoch: ctl_epoch.clone(),
                        };
                        let view = view_clone.clone();
                        let ws = Arc::clone(&ws_clone);
                        compio::runtime::spawn(async move {
                            let _ = serve(stream, &id, &view, &ws).await;
                        })
                        .detach();
                    }
                    Ok(None) | Err(_) => break,
                }
            }
        });
        ready_rx.await.unwrap();

        let endpoint = corvid_client::ControlEndpoint::Local(runtime_dir);
        let initial = endpoint.snapshot_policy().await.unwrap();
        assert!(!initial.policy.as_ref().unwrap().enabled);
        assert_eq!(initial.stored_panes, 0);

        let updated = endpoint
            .set_snapshot_policy(SnapshotPolicyConfig {
                enabled: true,
                include_kitty_images: false,
                ttl_hours: 48,
                max_total_bytes: 8 * 1024 * 1024,
                checkpoint_interval_secs: 30,
            })
            .await
            .unwrap();
        assert!(updated.policy.as_ref().unwrap().enabled);
        assert_eq!(updated.policy.as_ref().unwrap().ttl_hours, 48);

        let cleared = endpoint.clear_snapshots(None).await.unwrap();
        assert_eq!(cleared.removed_count, 0);

        let _ = stop_tx.send(()).await;
        let _ = server.await;
        workspaces.shutdown().await.unwrap();
        drop(workspaces);
        drop(view);
        let _ = store_task.finish().await;
    }

    #[cfg(unix)]
    #[compio::test]
    async fn control_sock_streams_remote_service_events_and_honors_unsubscribe() {
        use std::sync::Arc;

        use corvid_client::RemoteServiceStreamEvent;
        use corvid_extension_host::{
            ExtensionRegistry, ExtensionServer, PluginKind, PluginManifest, PluginPermission,
            PluginScope, PluginTrust,
        };
        use corvid_protocol::wire::{PublishServiceEvent, RegisterService};
        use uuid::Uuid;

        assert!(CAPABILITIES.contains(&REMOTE_SERVICE_EVENTS_CAPABILITY));

        let root = tempfile::tempdir_in(std::env::home_dir().unwrap()).unwrap();
        let runtime_dir = root.path().join("runtime");
        let state_dir = root.path().join("state");
        let ext_dir = root.path().join("ext");
        let state = corvid_protocol::unix::RuntimeDir::create_all(&state_dir).unwrap();
        let identity = Identity::load(&state).unwrap();
        let host_uuid = Uuid::parse_str(&identity.host_id).unwrap();
        let epoch_uuid = Uuid::parse_str(&identity.epoch).unwrap();
        let lock = state.lock_storage().unwrap();
        let (view, metadata, store_task) = crate::sync::metadata::start(state, lock).unwrap();
        let workspaces = Arc::new(Workspaces::new(metadata));

        let manifest: PluginManifest = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "id": "corvid.remote-pub",
            "name": "Remote Pub",
            "version": "0.1.0",
            "publisher": "corvid",
            "trust": "bundled",
            "kind": ["background-service"],
            "scope": ["remote"],
            "min_corvid_version": "0.14.0",
            "entrypoint": { "unix": "run.sh" },
            "permissions": ["service.provide"],
            "provides": ["remote.events.v1"]
        }))
        .unwrap();
        assert_eq!(manifest.trust, PluginTrust::Bundled);
        assert_eq!(manifest.kind, vec![PluginKind::BackgroundService]);
        assert!(manifest.scope.contains(&PluginScope::Remote));
        let plugins_dir = root.path().join("plugins");
        let p_dir = plugins_dir.join("remote-pub");
        std::fs::create_dir_all(&p_dir).unwrap();
        std::fs::write(
            p_dir.join("plugin.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let registry = ExtensionRegistry::from_discovered(corvid_extension_host::discover_in_dirs(
            &[plugins_dir],
            &[],
        ));

        let (ext_server, ext_handle, _ext_events) =
            ExtensionServer::new(&ext_dir, registry, host_uuid, epoch_uuid).unwrap();
        let (ext_stop_tx, ext_stop_rx) = async_channel::bounded::<()>(1);
        let (ext_ready_tx, ext_ready_rx) = async_channel::bounded::<()>(1);
        let ext_task = compio::runtime::spawn(async move {
            let _ = ext_server.run(ext_stop_rx, Some(ext_ready_tx)).await;
        });
        ext_ready_rx.recv().await.unwrap();
        workspaces.plugins().attach_ext_for_test(ext_handle);

        let (ready_tx, ready_rx) = corvid_async::oneshot::channel::<()>();
        let (stop_tx, stop_rx) = async_channel::bounded::<()>(1);
        let ctl_runtime = runtime_dir.clone();
        let ctl_host_id = identity.host_id.clone();
        let ctl_epoch = identity.epoch.clone();
        let view_clone = view.clone();
        let ws_clone = Arc::clone(&workspaces);
        let server = compio::runtime::spawn(async move {
            let runtime_sock_dir = corvid_protocol::unix::RuntimeDir::create(&ctl_runtime).unwrap();
            let instance = runtime_sock_dir.lock_instance().unwrap();
            let listener = crate::runtime::platform::bind(
                &instance,
                corvid_protocol::unix::SocketRole::Control,
            )
            .await
            .unwrap();
            let _ = ready_tx.send(());
            loop {
                let accept = std::pin::pin!(listener.accept());
                let stop = std::pin::pin!(stop_rx.recv());
                match corvid_async::select! {
                    res = accept => res,
                    _ = stop => break,
                } {
                    Ok(Some(stream)) => {
                        let id = Identity {
                            host_id: ctl_host_id.clone(),
                            epoch: ctl_epoch.clone(),
                        };
                        let view = view_clone.clone();
                        let ws = Arc::clone(&ws_clone);
                        compio::runtime::spawn(async move {
                            let _ = serve(stream, &id, &view, &ws).await;
                        })
                        .detach();
                    }
                    Ok(None) | Err(_) => break,
                }
            }
        });
        ready_rx.await.unwrap();

        // Reject SubscribeRemoteService when capability was not negotiated.
        {
            let stream = corvid_protocol::unix::RuntimeDir::open(&runtime_dir)
                .unwrap()
                .connect(corvid_protocol::unix::SocketRole::Control)
                .await
                .unwrap();
            let (r, w) = crate::runtime::platform::split(stream);
            let mut reader = FrameReader::start(r, FrameRole::StructuredOnly)
                .await
                .unwrap();
            let mut writer = FrameWriter::start(w, FrameRole::StructuredOnly)
                .await
                .unwrap();
            let req = hello(
                "h-no-cap".into(),
                Some("ctrl".into()),
                vec!["ping.v1".into()],
            );
            writer.envelope(&req).await.unwrap();
            let reply = reader.next_envelope().await.unwrap().unwrap();
            let session =
                corvid_protocol::check_hello_result(&req, &reply, PeerRole::Control).unwrap();
            let env = session.envelope(
                Some("sub-no-cap".into()),
                Body::SubscribeRemoteService(corvid_protocol::wire::SubscribeRemoteService {
                    service_id: "remote.events.v1".into(),
                    topics: vec!["updated".into()],
                    host_id: None,
                }),
            );
            writer.envelope(&env).await.unwrap();
            let resp = reader.next_envelope().await.unwrap().unwrap();
            assert!(matches!(
                resp.body,
                Some(Body::Error(err)) if err.code == "UnsupportedCapability"
            ));
        }

        // Connect provider plugin to daemon ExtensionServer and register service.
        let prov_stream = corvid_extension_host::connect_extension(&ext_dir)
            .await
            .unwrap();
        let (pr, pw) = compio::io::split(prov_stream);
        let mut prov_r = corvid_protocol::CompioFrameReader::start(pr, FrameRole::StructuredOnly)
            .await
            .unwrap();
        let mut prov_w = corvid_protocol::CompioFrameWriter::start(pw, FrameRole::StructuredOnly)
            .await
            .unwrap();
        let p_hello = hello("p-h".into(), Some("corvid.remote-pub".into()), vec![]);
        prov_w.envelope(&p_hello).await.unwrap();
        let p_res = prov_r.next_envelope().await.unwrap().unwrap();
        let p_sess =
            corvid_protocol::check_hello_result(&p_hello, &p_res, PeerRole::Extension).unwrap();
        prov_w
            .envelope(&p_sess.envelope(
                Some("p-reg".into()),
                Body::RegisterPlugin(corvid_protocol::wire::RegisterPlugin {
                    plugin_id: "corvid.remote-pub".into(),
                    plugin_version: "0.1.0".into(),
                    requested_permissions: vec![PluginPermission::ServiceProvide.as_str().into()],
                    auth_token: None,
                }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            prov_r.next_envelope().await.unwrap().unwrap().body,
            Some(Body::PluginRegistered(_))
        ));
        prov_w
            .envelope(&p_sess.envelope(
                Some("p-svc".into()),
                Body::RegisterService(RegisterService {
                    plugin_id: "corvid.remote-pub".into(),
                    service_ids: vec!["remote.events.v1".into()],
                }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            prov_r.next_envelope().await.unwrap().unwrap().body,
            Some(Body::ServiceRegistered(_))
        ));

        let endpoint = corvid_client::ControlEndpoint::Local(runtime_dir);
        let mut stream = endpoint
            .subscribe_remote_service_stream(
                Some("corvid.desktop"),
                Some(host_uuid),
                "remote.events.v1",
                &["updated".to_owned()],
            )
            .await
            .unwrap();

        match timeout(COMMAND_TIMEOUT, stream.next_event())
            .await
            .unwrap()
            .unwrap()
        {
            Some(RemoteServiceStreamEvent::ProviderChanged(changed)) => {
                assert_eq!(changed.service_id, "remote.events.v1");
                assert!(changed.available);
                assert_eq!(
                    changed.provider_plugin_id.as_deref(),
                    Some("corvid.remote-pub")
                );
                assert_eq!(changed.host_id.as_deref(), Some(identity.host_id.as_str()));
            }
            other => panic!("expected initial ProviderChanged, got {other:?}"),
        }

        // Publish an event matching the subscribed topic and verify host_id stamping.
        prov_w
            .envelope(&p_sess.envelope(
                Some("p-ev1".into()),
                Body::PublishServiceEvent(PublishServiceEvent {
                    service_id: "remote.events.v1".into(),
                    topic: "updated".into(),
                    payload_json: br#"{"n":1}"#.to_vec(),
                }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            prov_r.next_envelope().await.unwrap().unwrap().body,
            Some(Body::Pong(_))
        ));

        match timeout(COMMAND_TIMEOUT, stream.next_event())
            .await
            .unwrap()
            .unwrap()
        {
            Some(RemoteServiceStreamEvent::Events(batch)) => {
                assert_eq!(batch.events.len(), 1);
                let ev = &batch.events[0];
                assert_eq!(ev.service_id, "remote.events.v1");
                assert_eq!(ev.topic, "updated");
                assert_eq!(ev.payload_json, br#"{"n":1}"#);
                assert_eq!(ev.host_id.as_deref(), Some(identity.host_id.as_str()));
            }
            other => panic!("expected ServiceEventBatch, got {other:?}"),
        }

        // Unsubscribe and confirm no further events arrive.
        stream
            .unsubscribe(Some(host_uuid), "remote.events.v1")
            .await
            .unwrap();
        prov_w
            .envelope(&p_sess.envelope(
                Some("p-ev2".into()),
                Body::PublishServiceEvent(PublishServiceEvent {
                    service_id: "remote.events.v1".into(),
                    topic: "updated".into(),
                    payload_json: br#"{"n":2}"#.to_vec(),
                }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            prov_r.next_envelope().await.unwrap().unwrap().body,
            Some(Body::Pong(_))
        ));
        assert!(
            timeout(Duration::from_millis(120), stream.next_event())
                .await
                .is_err(),
            "unsubscribed stream must not deliver subsequent events"
        );

        drop(stream);
        drop(prov_w);
        drop(prov_r);
        let _ = stop_tx.send(()).await;
        let _ = server.await;
        let _ = ext_stop_tx.send(()).await;
        let _ = ext_task.await;
        workspaces.shutdown().await.unwrap();
        drop(workspaces);
        drop(view);
        let _ = store_task.finish().await;
    }

    #[test]
    fn builtin_mcp_resolve_active_agent_filters_and_disambiguates_by_cwd() {
        use corvid_core::layout::{Layout, Node, PaneContent, Tab, Workspace};
        use corvid_protocol::wire::{ProgramStatus, ReportedDirectory};

        let ws1 = uuid::Uuid::new_v4();
        let pane_shell = uuid::Uuid::new_v4();
        let pane_agy_1 = uuid::Uuid::new_v4();
        let ws2 = uuid::Uuid::new_v4();
        let pane_agy_2 = uuid::Uuid::new_v4();

        let layout = Layout {
            workspaces: vec![
                Workspace {
                    id: ws1,
                    label: "One".into(),
                    directory: Some(b"/work/repo-a".to_vec()),
                    tabs: vec![Tab {
                        id: uuid::Uuid::new_v4(),
                        label: "t1".into(),
                        manual_name: None,
                        auto_name: None,
                        auto_name_owner: None,
                        root: Node::Split {
                            axis: corvid_core::layout::Axis::Horizontal,
                            children: vec![
                                Node::Pane {
                                    id: pane_shell,
                                    last_cwd: None,
                                    content: PaneContent::Terminal,
                                },
                                Node::Pane {
                                    id: pane_agy_1,
                                    last_cwd: None,
                                    content: PaneContent::Terminal,
                                },
                            ],
                        },
                    }],
                },
                Workspace {
                    id: ws2,
                    label: "Two".into(),
                    directory: Some(b"/work/repo-b".to_vec()),
                    tabs: vec![Tab {
                        id: uuid::Uuid::new_v4(),
                        label: "t2".into(),
                        manual_name: None,
                        auto_name: None,
                        auto_name_owner: None,
                        root: Node::Pane {
                            id: pane_agy_2,
                            last_cwd: None,
                            content: PaneContent::Terminal,
                        },
                    }],
                },
            ],
        };

        let updates = crate::sync::metadata::MetadataUpdates::in_memory(layout);
        updates.publish_program_status(
            pane_shell,
            Some(ProgramStatus {
                phase: 2,
                wait_kind: 0,
                progress: None,
                app: "zsh".into(),
                title: String::new(),
                message: String::new(),
                osc_7501: false,
                session_id: None,
            }),
        );
        updates.publish_program_status(
            pane_agy_1,
            Some(ProgramStatus {
                phase: 2,
                wait_kind: 0,
                progress: None,
                app: "agy".into(),
                title: String::new(),
                message: String::new(),
                osc_7501: true,
                session_id: None,
            }),
        );
        updates.publish_reported_directory(
            pane_agy_1,
            Some(ReportedDirectory {
                host: None,
                path: "/work/repo-a/crates".into(),
            }),
        );

        let hints = crate::workspaces::McpFocusHints::default();

        // Single live agent pane matches even without cwd.
        let resp = resolve_active_agent_from_display(&updates.display(), &hints, "c1", b"{}")
            .expect("resolve_active_agent succeeds");
        let parsed: serde_json::Value = serde_json::from_slice(&resp.payload_json).unwrap();
        assert_eq!(parsed["workspace_id"], ws1.to_string());
        assert_eq!(parsed["pane_id"], pane_agy_1.to_string());
        assert_eq!(parsed["live_agent_count"], 1);

        // Second live agent pane makes no-cwd ambiguous -> null.
        updates.publish_program_status(
            pane_agy_2,
            Some(ProgramStatus {
                phase: 2,
                wait_kind: 0,
                progress: None,
                app: "claude".into(),
                title: String::new(),
                message: String::new(),
                osc_7501: true,
                session_id: None,
            }),
        );
        let ambig = resolve_active_agent_from_display(&updates.display(), &hints, "c2", b"{}")
            .expect("ambiguous query succeeds");
        let ambig_val: serde_json::Value = serde_json::from_slice(&ambig.payload_json).unwrap();
        assert!(ambig_val["workspace_id"].is_null());
        assert_eq!(ambig_val["live_agent_count"], 2);

        // Generic ancestor directories ($HOME or /) do not disambiguate.
        if let Some(home) = std::env::home_dir() {
            let home_req = serde_json::json!({ "cwd": home.to_string_lossy() });
            let home_resp = resolve_active_agent_from_display(
                &updates.display(),
                &hints,
                "c2b",
                home_req.to_string().as_bytes(),
            )
            .expect("home cwd query succeeds");
            let home_val: serde_json::Value =
                serde_json::from_slice(&home_resp.payload_json).unwrap();
            assert!(home_val["workspace_id"].is_null());
        }

        // Passing cwd disambiguates cleanly to repo-b.
        let by_cwd = resolve_active_agent_from_display(
            &updates.display(),
            &hints,
            "c3",
            br#"{"cwd":"/work/repo-b/src"}"#,
        )
        .expect("cwd query succeeds");
        let cwd_val: serde_json::Value = serde_json::from_slice(&by_cwd.payload_json).unwrap();
        assert_eq!(cwd_val["workspace_id"], ws2.to_string());
        assert_eq!(cwd_val["pane_id"], pane_agy_2.to_string());

        // client_name narrows agy vs claude even when cwd is absent.
        let by_client = resolve_active_agent_from_display(
            &updates.display(),
            &hints,
            "c4",
            br#"{"client_name":"antigravity"}"#,
        )
        .expect("client_name query succeeds");
        let client_val: serde_json::Value =
            serde_json::from_slice(&by_client.payload_json).unwrap();
        assert_eq!(client_val["workspace_id"], ws1.to_string());
        assert_eq!(client_val["pane_id"], pane_agy_1.to_string());

        // roots takes precedence over stale cwd.
        let by_roots = resolve_active_agent_from_display(
            &updates.display(),
            &hints,
            "c5",
            br#"{"cwd":"/work/repo-a","roots":["/work/repo-b/crates"]}"#,
        )
        .expect("roots query succeeds");
        let roots_val: serde_json::Value = serde_json::from_slice(&by_roots.payload_json).unwrap();
        assert_eq!(roots_val["workspace_id"], ws2.to_string());
        assert_eq!(roots_val["pane_id"], pane_agy_2.to_string());
    }

    #[test]
    fn builtin_mcp_resolve_active_agent_uses_focus_working_input_and_file_hints() {
        use corvid_core::layout::{Layout, Node, PaneContent, Tab, Workspace};
        use corvid_protocol::wire::ProgramStatus;

        let tmp1 = tempfile::tempdir().unwrap();
        let tmp2 = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp2.path().join("src")).unwrap();
        std::fs::write(tmp2.path().join("src/only_in_two.rs"), "fn main() {}\n").unwrap();

        let ws1 = uuid::Uuid::new_v4();
        let pane1 = uuid::Uuid::new_v4();
        let ws2 = uuid::Uuid::new_v4();
        let pane2 = uuid::Uuid::new_v4();

        let layout = Layout {
            workspaces: vec![
                Workspace {
                    id: ws1,
                    label: "One".into(),
                    directory: Some(tmp1.path().to_string_lossy().as_bytes().to_vec()),
                    tabs: vec![Tab {
                        id: uuid::Uuid::new_v4(),
                        label: "t1".into(),
                        manual_name: None,
                        auto_name: None,
                        auto_name_owner: None,
                        root: Node::Pane {
                            id: pane1,
                            last_cwd: None,
                            content: PaneContent::Terminal,
                        },
                    }],
                },
                Workspace {
                    id: ws2,
                    label: "Two".into(),
                    directory: Some(tmp2.path().to_string_lossy().as_bytes().to_vec()),
                    tabs: vec![Tab {
                        id: uuid::Uuid::new_v4(),
                        label: "t2".into(),
                        manual_name: None,
                        auto_name: None,
                        auto_name_owner: None,
                        root: Node::Pane {
                            id: pane2,
                            last_cwd: None,
                            content: PaneContent::Terminal,
                        },
                    }],
                },
            ],
        };

        let updates = crate::sync::metadata::MetadataUpdates::in_memory(layout);
        for pane in [pane1, pane2] {
            updates.publish_program_status(
                pane,
                Some(ProgramStatus {
                    phase: corvid_protocol::wire::ProgramPhase::Idle as i32,
                    wait_kind: 0,
                    progress: None,
                    app: "agy".into(),
                    title: String::new(),
                    message: String::new(),
                    osc_7501: true,
                    session_id: None,
                }),
            );
        }

        // relative_path_hint narrows to ws2; traversal attempt is ignored.
        let hint_resp = resolve_active_agent_from_display(
            &updates.display(),
            &crate::workspaces::McpFocusHints::default(),
            "f1",
            br#"{"relative_path_hint":"src/only_in_two.rs"}"#,
        )
        .unwrap();
        let hint_val: serde_json::Value = serde_json::from_slice(&hint_resp.payload_json).unwrap();
        assert_eq!(hint_val["workspace_id"], ws2.to_string());

        let bad_hint = resolve_active_agent_from_display(
            &updates.display(),
            &crate::workspaces::McpFocusHints::default(),
            "f2",
            br#"{"relative_path_hint":"../etc/passwd"}"#,
        )
        .unwrap();
        let bad_val: serde_json::Value = serde_json::from_slice(&bad_hint.payload_json).unwrap();
        assert!(bad_val["workspace_id"].is_null());

        // Focused client location narrows to ws1/pane1.
        let focused_hints = crate::workspaces::McpFocusHints {
            focused_locations: vec![(ws1, pane1)],
            last_input_unix_ms: std::collections::HashMap::new(),
        };
        let focused_resp =
            resolve_active_agent_from_display(&updates.display(), &focused_hints, "f3", b"{}")
                .unwrap();
        let focused_val: serde_json::Value =
            serde_json::from_slice(&focused_resp.payload_json).unwrap();
        assert_eq!(focused_val["workspace_id"], ws1.to_string());
        assert_eq!(focused_val["pane_id"], pane1.to_string());

        // ProgramPhase::Working narrows when focus hints are empty.
        updates.publish_program_status(
            pane2,
            Some(ProgramStatus {
                phase: corvid_protocol::wire::ProgramPhase::Working as i32,
                wait_kind: 0,
                progress: None,
                app: "agy".into(),
                title: String::new(),
                message: String::new(),
                osc_7501: true,
                session_id: None,
            }),
        );
        let working_resp = resolve_active_agent_from_display(
            &updates.display(),
            &crate::workspaces::McpFocusHints::default(),
            "f4",
            b"{}",
        )
        .unwrap();
        let working_val: serde_json::Value =
            serde_json::from_slice(&working_resp.payload_json).unwrap();
        assert_eq!(working_val["workspace_id"], ws2.to_string());
    }

    #[cfg(unix)]
    #[compio::test]
    async fn control_open_plugin_pane_opens_and_reuses_pane_via_control_endpoint() {
        use corvid_protocol::wire::{ControlOpenPluginPane, PaneOpenTarget, SplitAxis};
        use std::sync::Arc;

        assert!(CAPABILITIES.contains(&CONTROL_PLUGIN_PANES_CAPABILITY));

        let root = tempfile::tempdir_in(std::env::home_dir().unwrap()).unwrap();
        let runtime_dir = root.path().join("runtime");
        let state_dir = root.path().join("state");
        let state = corvid_protocol::unix::RuntimeDir::create_all(&state_dir).unwrap();
        let identity = Identity::load(&state).unwrap();
        let lock = state.lock_storage().unwrap();
        let (view, metadata, store_task) = crate::sync::metadata::start(state, lock).unwrap();
        let primary = metadata.layout().primary().unwrap();
        let workspaces = Arc::new(Workspaces::new(metadata.clone()));

        let (ready_tx, ready_rx) = corvid_async::oneshot::channel::<()>();
        let (stop_tx, stop_rx) = async_channel::bounded::<()>(1);
        let ctl_runtime = runtime_dir.clone();
        let ctl_host_id = identity.host_id.clone();
        let ctl_epoch = identity.epoch.clone();
        let view_clone = view.clone();
        let ws_clone = Arc::clone(&workspaces);
        let server = compio::runtime::spawn(async move {
            let runtime_sock_dir = corvid_protocol::unix::RuntimeDir::create(&ctl_runtime).unwrap();
            let instance = runtime_sock_dir.lock_instance().unwrap();
            let listener = crate::runtime::platform::bind(
                &instance,
                corvid_protocol::unix::SocketRole::Control,
            )
            .await
            .unwrap();
            let _ = ready_tx.send(());
            loop {
                let accept = std::pin::pin!(listener.accept());
                let stop = std::pin::pin!(stop_rx.recv());
                match corvid_async::select! {
                    res = accept => res,
                    _ = stop => break,
                } {
                    Ok(Some(stream)) => {
                        let id = Identity {
                            host_id: ctl_host_id.clone(),
                            epoch: ctl_epoch.clone(),
                        };
                        let view = view_clone.clone();
                        let ws = Arc::clone(&ws_clone);
                        compio::runtime::spawn(async move {
                            let _ = serve(stream, &id, &view, &ws).await;
                        })
                        .detach();
                    }
                    Ok(None) | Err(_) => break,
                }
            }
        });

        ready_rx.await.unwrap();
        let endpoint = corvid_client::ControlEndpoint::Local(runtime_dir);
        let opened = endpoint
            .open_plugin_pane(ControlOpenPluginPane {
                plugin_id: "corvid.code-reader".to_owned(),
                view_kind: "code_reader".to_owned(),
                title: Some("Code Reader".to_owned()),
                state_json: Some(r#"{"view":"code"}"#.to_owned()),
                target: PaneOpenTarget::ReuseOrSplit as i32,
                host_id: Some(identity.host_id.clone()),
                workspace_id: primary.workspace.to_string(),
                source_pane_id: Some(primary.pane.to_string()),
                split_axis: SplitAxis::Horizontal as i32,
            })
            .await
            .expect("ControlOpenPluginPane succeeds");

        assert_eq!(opened.host_id, identity.host_id);
        assert_eq!(opened.workspace_id, primary.workspace.to_string());
        assert_eq!(opened.tab_id, primary.tab.to_string());

        let loc = corvid_core::layout::Location {
            workspace: uuid::Uuid::parse_str(&opened.workspace_id).unwrap(),
            tab: uuid::Uuid::parse_str(&opened.tab_id).unwrap(),
            pane: uuid::Uuid::parse_str(&opened.pane_id).unwrap(),
        };
        assert!(metadata.layout().is_plugin_pane(loc));

        let _ = stop_tx.send(()).await;
        let _ = server.await;
        workspaces.shutdown().await.unwrap();
        drop(workspaces);
        drop(view);
        drop(metadata);
        let _ = store_task.finish().await;
    }

    #[cfg(unix)]
    #[compio::test]
    async fn control_register_and_clear_pane_resume_roundtrip() {
        use corvid_protocol::wire::{ControlClearPaneResume, ControlRegisterPaneResume};
        use std::sync::Arc;

        assert!(CAPABILITIES.contains(&PLUGIN_RESUME_CAPABILITY));

        let root = tempfile::tempdir_in(std::env::home_dir().unwrap()).unwrap();
        let runtime_dir = root.path().join("runtime");
        let state_dir = root.path().join("state");
        let state = corvid_protocol::unix::RuntimeDir::create_all(&state_dir).unwrap();
        let identity = Identity::load(&state).unwrap();
        let lock = state.lock_storage().unwrap();
        let (view, metadata, store_task) = crate::sync::metadata::start(state, lock).unwrap();
        let primary = metadata.layout().primary().unwrap();
        let workspaces = Arc::new(Workspaces::new(metadata.clone()));
        let term_id = uuid::Uuid::new_v4();
        workspaces
            .transaction(move |registry, _| {
                registry.insert_test_terminal(term_id, primary);
            })
            .await;

        let (ready_tx, ready_rx) = corvid_async::oneshot::channel::<()>();
        let (stop_tx, stop_rx) = async_channel::bounded::<()>(1);
        let ctl_runtime = runtime_dir.clone();
        let ctl_host_id = identity.host_id.clone();
        let ctl_epoch = identity.epoch.clone();
        let view_clone = view.clone();
        let ws_clone = Arc::clone(&workspaces);
        let server = compio::runtime::spawn(async move {
            let runtime_sock_dir = corvid_protocol::unix::RuntimeDir::create(&ctl_runtime).unwrap();
            let instance = runtime_sock_dir.lock_instance().unwrap();
            let listener = crate::runtime::platform::bind(
                &instance,
                corvid_protocol::unix::SocketRole::Control,
            )
            .await
            .unwrap();
            let _ = ready_tx.send(());
            loop {
                let accept = std::pin::pin!(listener.accept());
                let stop = std::pin::pin!(stop_rx.recv());
                match corvid_async::select! {
                    res = accept => res,
                    _ = stop => break,
                } {
                    Ok(Some(stream)) => {
                        let id = Identity {
                            host_id: ctl_host_id.clone(),
                            epoch: ctl_epoch.clone(),
                        };
                        let view = view_clone.clone();
                        let ws = Arc::clone(&ws_clone);
                        compio::runtime::spawn(async move {
                            let _ = serve(stream, &id, &view, &ws).await;
                        })
                        .detach();
                    }
                    Ok(None) | Err(_) => break,
                }
            }
        });

        ready_rx.await.unwrap();
        let endpoint = corvid_client::ControlEndpoint::Local(runtime_dir);
        endpoint
            .register_pane_resume(ControlRegisterPaneResume {
                plugin_id: "corvid.ai-agents".to_owned(),
                epoch: identity.epoch.clone(),
                pane_id: primary.pane.to_string(),
                argv: vec![
                    "claude".to_owned(),
                    "--resume".to_owned(),
                    "ses_1".to_owned(),
                ],
                cwd: Some(if cfg!(windows) { r"C:\tmp" } else { "/tmp" }.to_owned()),
                cwd_required: true,
                owner_pid: None,
            })
            .await
            .expect("ControlRegisterPaneResume succeeds");
        let summary = metadata.effective_resume_summary(primary.pane).unwrap();
        assert_eq!(summary.program, "claude");
        assert!(!summary.osc_7577);
        assert_eq!(
            summary.source_plugin_id.as_deref(),
            Some("corvid.ai-agents")
        );

        // Epoch mismatch is rejected.
        let err = endpoint
            .register_pane_resume(ControlRegisterPaneResume {
                plugin_id: "corvid.ai-agents".to_owned(),
                epoch: uuid::Uuid::new_v4().to_string(),
                pane_id: primary.pane.to_string(),
                argv: vec!["claude".to_owned()],
                cwd: None,
                cwd_required: false,
                owner_pid: None,
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("EpochMismatch") || err.to_string().contains("epoch"));

        endpoint
            .clear_pane_resume(ControlClearPaneResume {
                plugin_id: "corvid.ai-agents".to_owned(),
                epoch: identity.epoch.clone(),
                pane_id: primary.pane.to_string(),
            })
            .await
            .expect("ControlClearPaneResume succeeds");
        assert!(metadata.effective_resume_summary(primary.pane).is_none());

        let _ = stop_tx.send(()).await;
        let _ = server.await;
        workspaces.shutdown().await.unwrap();
        drop(workspaces);
        drop(view);
        drop(metadata);
        let _ = store_task.finish().await;
    }
}
