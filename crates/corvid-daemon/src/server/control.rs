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
    CAPABILITY_QUERY, COLD_SNAPSHOT_CAPABILITY, COMMAND_TIMEOUT, FrameRole,
    MAX_REMOTE_SERVICE_SUBSCRIPTIONS, MIN_COMPATIBLE_CLIENT_VERSION, PROTOCOL_MAJOR,
    PROTOCOL_MINOR, PeerRole, ProtocolFault, REMOTE_SERVICE_BUS_CAPABILITY,
    REMOTE_SERVICE_EVENTS_CAPABILITY, Session, WORKSPACE_MEDIATION_CAPABILITY,
    accept_hello_with_compatibility,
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
];

#[derive(Clone, Copy)]
struct ControlNegotiated {
    mediation: bool,
    remote_service_bus: bool,
    remote_service_events: bool,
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
    }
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
}
