use std::path::Path;

use anyhow::{Context, Result, bail};
use compio::io::{AsyncRead, AsyncWrite, util::Splittable};
use compio::time::timeout;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use corvid_protocol::local::connect_presentation;
use corvid_protocol::local::{LocalClientStream, connect_runtime};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{GetHost, HostInfo, Ping};
use corvid_protocol::{
    COMMAND_TIMEOUT, CompioFrameReader, CompioFrameWriter, FrameError, PeerRole, ProtocolFault,
    Session, check_hello_result, hello,
};
use uuid::Uuid;

use crate::connection::SocketRole;
use crate::control::check_reply;

pub(crate) type LocalStream = LocalClientStream;

pub(crate) type LocalConnection = Connection<LocalStream, LocalStream>;

pub(crate) struct Connection<R, W> {
    pub(crate) reader: CompioFrameReader<R>,
    pub(crate) writer: CompioFrameWriter<W>,
    pub(crate) session: Session,
}

pub(crate) async fn open(runtime: &Path, role: SocketRole) -> Result<LocalStream> {
    let local_role = match role {
        SocketRole::Client => corvid_protocol::local::LocalRole::Client,
        SocketRole::Control => corvid_protocol::local::LocalRole::Control,
        SocketRole::Collector => corvid_protocol::local::LocalRole::Collector,
        SocketRole::Upgrade => corvid_protocol::local::LocalRole::Upgrade,
        SocketRole::TerminalHost => corvid_protocol::local::LocalRole::TerminalHost,
        SocketRole::Hub => corvid_protocol::local::LocalRole::Hub,
        SocketRole::Extension => corvid_protocol::local::LocalRole::Extension,
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        SocketRole::Presentation => return connect_presentation(runtime, "").await,
    };
    connect_runtime(runtime, local_role).await
}

impl LocalConnection {
    pub(crate) async fn establish(
        stream: LocalStream,
        peer: PeerRole,
        capabilities: Vec<String>,
        controller: Option<String>,
    ) -> Result<Self> {
        let (read, write) = stream.split();
        Self::negotiate(read, write, peer, capabilities, controller).await
    }
}

impl<R: AsyncRead, W: AsyncWrite> Connection<R, W> {
    pub(crate) async fn negotiate(
        read: R,
        write: W,
        peer: PeerRole,
        capabilities: Vec<String>,
        controller: Option<String>,
    ) -> Result<Self> {
        let (input, output) = corvid_protocol::local::client_frame_roles(peer);
        let mut writer = CompioFrameWriter::start(write, output).await?;
        let mut reader = match CompioFrameReader::start(read, input).await {
            Ok(reader) => reader,
            Err(FrameError::ProtocolMismatch) => {
                return Err(ProtocolFault::unsupported_framing().into());
            }
            Err(error) => return Err(error.into()),
        };
        let greeting = hello(Uuid::new_v4().to_string(), controller, capabilities);
        writer.envelope(&greeting).await?;
        let reply = reader
            .next_envelope()
            .await?
            .context("daemon closed during Hello")?;
        let session = check_hello_result(&greeting, &reply, peer)?;
        Ok(Self {
            reader,
            writer,
            session,
        })
    }
}

/// Probe a running Corvid daemon. Run this future on a Compio runtime.
pub async fn compio_ping(path: &Path) -> Result<()> {
    match control(path, "ping.v1", Body::Ping(Ping {})).await? {
        Body::Pong(_) => Ok(()),
        _ => bail!("unexpected response to Ping"),
    }
}

/// Query a running Corvid daemon's host identity on a Compio runtime.
pub async fn compio_host(path: &Path) -> Result<HostInfo> {
    match control(path, "host.v1", Body::GetHost(GetHost {})).await? {
        Body::HostInfo(host) => Ok(host),
        _ => bail!("unexpected response to GetHost"),
    }
}

async fn control(path: &Path, capability: &str, body: Body) -> Result<Body> {
    let stream = open(path, SocketRole::Control).await?;
    let mut connection = timeout(
        COMMAND_TIMEOUT,
        LocalConnection::establish(
            stream,
            PeerRole::Control,
            vec![capability.to_owned()],
            Some(Uuid::new_v4().to_string()),
        ),
    )
    .await
    .context("daemon handshake timed out")??;
    timeout(COMMAND_TIMEOUT, async {
        let session = &connection.session;
        let request = session.envelope(Some(Uuid::new_v4().to_string()), body);
        connection.writer.envelope(&request).await?;
        let reply = connection
            .reader
            .next_envelope()
            .await?
            .context("daemon closed during command")?;
        check_reply(session, &request, reply)
    })
    .await
    .context("control command timed out")?
}
