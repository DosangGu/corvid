use std::time::Duration;

use crate::runtime::executor::Instant;
use crate::runtime::executor::time::{sleep_until, timeout};
use crate::runtime::identity::Identity;
use crate::runtime::platform::{FrameReader, FrameWriter, ReadHalf, Stream, WriteHalf};
use crate::server::incoming::Incoming;
use crate::sync::metadata::{MetadataView, Recovery, SaveState};
use crate::sync::snapshot::{self, LiveWatch};
use crate::workspaces::{ControllerCommand, Workspaces};
use anyhow::{Context, Result};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use corvid_protocol::controller::ACK_CAPABILITY;
use corvid_protocol::snapshot::{SNAPSHOT_CAPABILITY, WATCH_CAPABILITY};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    ConnectionStatus, Envelope, HostInfo, LayoutRecovery, PersistenceState, Pong, TabInfo,
    WorkspaceInfo, WorkspaceList,
};
use corvid_protocol::{
    CAPABILITY_QUERY, COMMAND_TIMEOUT, FrameRole, MIN_COMPATIBLE_CLIENT_VERSION, PROTOCOL_MAJOR,
    PROTOCOL_MINOR, PeerRole, ProtocolFault, REMOTE_SERVICE_BUS_CAPABILITY, Session,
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
    corvid_protocol::PROGRAM_RESUME_CAPABILITY,
    WORKSPACE_MEDIATION_CAPABILITY,
    REMOTE_SERVICE_BUS_CAPABILITY,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    ACK_CAPABILITY,
];

#[derive(Clone, Copy)]
struct ControlNegotiated {
    mediation: bool,
    remote_service_bus: bool,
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
            Ok(body @ Body::AcknowledgeAttention(_)) => {
                match self.controller(&request, body).await {
                    Ok(body) => body,
                    Err(fault) => Body::Error(fault.into_wire()),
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
                        let root = crate::workspaces::io::resolve_workspace_root(
                            &metadata,
                            &req.workspace_id,
                        )?;
                        crate::workspaces::io::read_workspace_file(&root, &req)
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
            Ok(Body::ScmPrQueryRequest(req)) => {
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
                        crate::workspaces::scm_pr::query_scm_pr(&root, &req)
                            .map(Body::ScmPrQueryResponse)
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

    async fn controller(&self, request: &Envelope, body: &Body) -> Result<Body, ProtocolFault> {
        let command = ControllerCommand::parse(&self.session, body)?;
        let controller = self
            .session
            .controller_id
            .as_deref()
            .expect("control handshake has controller");
        let id = request
            .request_id
            .as_deref()
            .expect("validated request has ID");
        self.workspaces
            .controller_command(controller, id, command)
            .await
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

        let with_cap = hello(
            "h2".into(),
            None,
            vec![
                "snapshot.v1".into(),
                WORKSPACE_MEDIATION_CAPABILITY.into(),
                REMOTE_SERVICE_BUS_CAPABILITY.into(),
            ],
        );
        assert!(negotiated_capabilities(&with_cap).mediation);
        assert!(negotiated_capabilities(&with_cap).remote_service_bus);
    }
}
