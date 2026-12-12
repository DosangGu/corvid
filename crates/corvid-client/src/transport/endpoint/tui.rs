#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::path::Path;

use anyhow::{Context as _, Result, bail, ensure};
use corvid_protocol::wire::Envelope;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::{COMMAND_TIMEOUT, Frame, FrameError, PeerRole, Session, decode_envelope};
use uuid::Uuid;

use super::wire::Wire;
use crate::transport::time::timeout;

pub(crate) struct TuiConnection {
    wire: Wire,
}

impl TuiConnection {
    pub(crate) fn from_wire(wire: Wire) -> Self {
        Self { wire }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) async fn connect_local(path: &Path, capabilities: Vec<String>) -> Result<Self> {
        let wire = super::local_wire(path, PeerRole::Tui, capabilities, None).await?;
        Ok(Self::from_wire(wire))
    }

    pub(crate) fn session(&self) -> &Session {
        &self.wire.session
    }

    pub(crate) async fn next_frame(&mut self) -> Result<Option<Frame>, FrameError> {
        self.wire.reader.next_frame().await
    }

    pub(crate) async fn send_request(&mut self, body: Body) -> Result<String, FrameError> {
        let id = Uuid::new_v4().to_string();
        let message = self.wire.session.envelope(Some(id.clone()), body);
        self.wire.writer.envelope(&message).await?;
        Ok(id)
    }

    pub(crate) fn decode_scoped(&self, payload: &[u8]) -> Result<Envelope> {
        let envelope = decode_envelope(payload)?;
        self.wire.session.validate_scope(&envelope)?;
        Ok(envelope)
    }

    pub(crate) async fn exchange(&mut self, body: Body) -> Result<Envelope> {
        let id = timeout(COMMAND_TIMEOUT, self.send_request(body)).await??;
        let frame = timeout(COMMAND_TIMEOUT, self.next_frame())
            .await?
            .map_err(anyhow::Error::from)?
            .context("daemon closed during request")?;
        let Frame::Structured(payload) = frame else {
            bail!("unexpected terminal frame during request");
        };
        let reply = self.decode_scoped(&payload)?;
        ensure!(
            reply.request_id.as_deref() == Some(&id),
            "response ID mismatch"
        );
        Ok(reply)
    }

    #[cfg(test)]
    pub(crate) async fn from_compio<R, W>(
        connection: crate::transport::compio_connection::Connection<R, W>,
    ) -> Self
    where
        R: compio::io::AsyncRead + 'static,
        W: compio::io::AsyncWrite + 'static,
    {
        let (tx, rx) = corvid_async::oneshot::channel();
        compio::runtime::spawn(super::native::serve_connected(Ok(connection), tx)).detach();
        let wire_tuple = rx
            .await
            .expect("serve_connected task dropped")
            .expect("Ok(connection) succeeds");
        Self::from_wire(Wire::from_native(wire_tuple))
    }

    #[cfg(all(test, windows))]
    pub(crate) fn has_queued_frame(&self) -> bool {
        !self.wire.reader.is_empty()
    }
}
