use std::io::{self, IsTerminal};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use compio::io::{AsyncRead, AsyncWrite, util::Splittable};
use compio::time::timeout;
use corvid_protocol::wire::Envelope;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::{
    COMMAND_TIMEOUT, CompioFrameReader, CompioFrameWriter, Frame, FrameError, FrameRole,
    PROTOCOL_MAJOR, PROTOCOL_MINOR, ProtocolFault,
};

use super::{SocketRole, compio_connection::open};

pub async fn compio_relay(runtime: &Path) -> Result<()> {
    Box::pin(relay(
        runtime,
        SocketRole::Control,
        FrameRole::StructuredOnly,
    ))
    .await
}

pub async fn compio_relay_tui(runtime: &Path) -> Result<()> {
    Box::pin(relay(runtime, SocketRole::Client, FrameRole::TuiOutput)).await
}

async fn relay(runtime: &Path, socket: SocketRole, output: FrameRole) -> Result<()> {
    ensure!(
        !io::stdin().is_terminal() && !io::stdout().is_terminal(),
        "a stdio relay requires a connection without a TTY"
    );
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let stdout = compio::fs::stdout();
    #[cfg(windows)]
    let stdout = WindowsStdout(compio::fs::stdout());

    let mut outgoing = CompioFrameWriter::start(stdout, output)
        .await
        .context("writing relay stdout preamble")?;
    let mut incoming = timeout(
        COMMAND_TIMEOUT,
        CompioFrameReader::start(compio::fs::stdin(), FrameRole::StructuredOnly),
    )
    .await
    .context("relay preamble timed out")??;

    let stream = match open(runtime, socket).await {
        Ok(stream) => stream,
        Err(error) => {
            let mut fault =
                ProtocolFault::new("DaemonUnavailable", "start the daemon before connecting");
            fault.retryable = true;
            bootstrap_fault(&mut incoming, &mut outgoing, fault).await?;
            return Err(error);
        }
    };
    let (read, write) = Splittable::split(stream);
    let mut to_daemon = CompioFrameWriter::start(write, FrameRole::StructuredOnly).await?;
    let mut from_daemon =
        match timeout(COMMAND_TIMEOUT, CompioFrameReader::start(read, output)).await? {
            Ok(reader) => reader,
            Err(FrameError::ProtocolMismatch) => {
                let fault = ProtocolFault::unsupported_framing();
                bootstrap_fault(&mut incoming, &mut outgoing, fault.clone()).await?;
                return Err(fault.into());
            }
            Err(error) => return Err(error.into()),
        };

    let upload = forward(&mut incoming, &mut to_daemon, EofAction::CloseDaemon);
    let download = forward(&mut from_daemon, &mut outgoing, EofAction::FlushStdout);
    let mut upload = std::pin::pin!(upload);
    let mut download = std::pin::pin!(download);
    corvid_async::select! {
        result = &mut download => result,
        result = &mut upload => {
            result?;
            timeout(COMMAND_TIMEOUT, &mut download).await.context("relay drain timed out")?
        }
    }
}

#[derive(Clone, Copy)]
enum EofAction {
    CloseDaemon,
    FlushStdout,
}

async fn forward(
    reader: &mut CompioFrameReader<impl AsyncRead>,
    writer: &mut CompioFrameWriter<impl AsyncWrite>,
    eof: EofAction,
) -> Result<()> {
    while let Some(frame) = reader.next_frame().await? {
        let write_result = timeout(COMMAND_TIMEOUT, async {
            match frame {
                Frame::Structured(payload) => writer.opaque_envelope(payload).await,
                Frame::Render(render) => writer.render(render).await,
            }
        })
        .await?;
        match write_result {
            Ok(()) => {}
            Err(FrameError::Io(ref error))
                if matches!(eof, EofAction::CloseDaemon) && is_peer_closed(error) =>
            {
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        }
    }
    match eof {
        EofAction::FlushStdout => writer.shutdown().await?,
        EofAction::CloseDaemon => {
            #[cfg(windows)]
            let result = writer.end_of_stream().await;
            #[cfg(not(windows))]
            let result = writer.shutdown().await;
            match result {
                Ok(()) => {}
                Err(FrameError::Io(ref error)) if is_peer_closed(error) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(())
}

fn is_peer_closed(error: &io::Error) -> bool {
    #[cfg(windows)]
    {
        if error.kind() == io::ErrorKind::WriteZero {
            return true;
        }
        if error.raw_os_error().is_some_and(|code| {
            matches!(
                code as u32,
                windows_sys::Win32::Foundation::ERROR_BROKEN_PIPE
                    | windows_sys::Win32::Foundation::ERROR_NO_DATA
                    | windows_sys::Win32::Foundation::ERROR_PIPE_NOT_CONNECTED
            )
        }) {
            return true;
        }
    }
    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe | io::ErrorKind::NotConnected
    )
}

async fn bootstrap_fault(
    incoming: &mut CompioFrameReader<impl AsyncRead>,
    outgoing: &mut CompioFrameWriter<impl AsyncWrite>,
    fault: ProtocolFault,
) -> Result<()> {
    timeout(COMMAND_TIMEOUT, async {
        let request = incoming
            .next_envelope()
            .await?
            .context("missing relay Hello")?;
        outgoing.envelope(&bootstrap_reply(request, fault)?).await?;
        Ok(())
    })
    .await?
}

// Compio uses Rust's buffered stdout when an inherited handle cannot be attached
// to IOCP. Its Stdout::flush does not flush that buffer.
#[cfg(windows)]
struct WindowsStdout(compio::fs::Stdout);

#[cfg(windows)]
impl AsyncWrite for WindowsStdout {
    async fn write<B: compio::buf::IoBuf>(&mut self, bytes: B) -> compio::BufResult<usize, B> {
        self.0.write(bytes).await
    }

    async fn flush(&mut self) -> io::Result<()> {
        use std::io::Write;

        compio::runtime::spawn_blocking(|| io::stdout().flush())
            .await
            .map_err(|error| io::Error::other(error.to_string()))?
    }

    async fn shutdown(&mut self) -> io::Result<()> {
        self.flush().await
    }
}

fn bootstrap_reply(request: Envelope, fault: ProtocolFault) -> Result<Envelope> {
    ensure!(
        matches!(request.body, Some(Body::Hello(_))),
        "expected relay Hello"
    );
    Ok(Envelope {
        protocol_major: PROTOCOL_MAJOR,
        protocol_minor: PROTOCOL_MINOR,
        request_id: request
            .request_id
            .filter(|id| id.len() <= 256 && !id.chars().any(char::is_control)),
        body: Some(Body::Error(fault.into_wire())),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use compio::BufResult;
    use compio::buf::IoBuf;

    use super::*;

    struct FailAfterPreamble {
        preamble_sent: bool,
        kind: Option<io::ErrorKind>,
    }

    impl AsyncWrite for FailAfterPreamble {
        async fn write<B: IoBuf>(&mut self, buf: B) -> BufResult<usize, B> {
            if !self.preamble_sent {
                self.preamble_sent = true;
                return BufResult(Ok(buf.buf_len()), buf);
            }
            match self.kind {
                Some(kind) => BufResult(Err(io::Error::from(kind)), buf),
                None => BufResult(Ok(0), buf),
            }
        }

        async fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }

        async fn shutdown(&mut self) -> io::Result<()> {
            if cfg!(windows) {
                Ok(())
            } else if let Some(kind) = self.kind {
                Err(io::Error::from(kind))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn classifies_peer_closed_errors() {
        assert!(is_peer_closed(&io::Error::from(io::ErrorKind::BrokenPipe)));
        assert!(is_peer_closed(&io::Error::from(
            io::ErrorKind::NotConnected
        )));
        assert!(!is_peer_closed(&io::Error::from(
            io::ErrorKind::PermissionDenied
        )));
        #[cfg(windows)]
        {
            assert!(is_peer_closed(&io::Error::from(io::ErrorKind::WriteZero)));
            for code in [
                windows_sys::Win32::Foundation::ERROR_BROKEN_PIPE,
                windows_sys::Win32::Foundation::ERROR_NO_DATA,
                windows_sys::Win32::Foundation::ERROR_PIPE_NOT_CONNECTED,
            ] {
                assert!(is_peer_closed(&io::Error::from_raw_os_error(code as i32)));
            }
        }
    }

    #[compio::test]
    async fn forward_upload_drains_cleanly_on_peer_close_during_frame_and_eof() {
        let mut encoded = Vec::new();
        let mut seed_writer = CompioFrameWriter::start(&mut encoded, FrameRole::StructuredOnly)
            .await
            .unwrap();
        seed_writer
            .opaque_envelope(b"hello".to_vec())
            .await
            .unwrap();

        #[cfg(windows)]
        let kinds = [Some(io::ErrorKind::BrokenPipe), None];
        #[cfg(not(windows))]
        let kinds = [Some(io::ErrorKind::BrokenPipe)];
        for kind in kinds {
            let mut reader =
                CompioFrameReader::start(encoded.as_slice(), FrameRole::StructuredOnly)
                    .await
                    .unwrap();
            let mut writer = CompioFrameWriter::start(
                FailAfterPreamble {
                    preamble_sent: false,
                    kind,
                },
                FrameRole::StructuredOnly,
            )
            .await
            .unwrap();
            forward(&mut reader, &mut writer, EofAction::CloseDaemon)
                .await
                .expect("upload peer close should return Ok so download can drain");
        }

        // EOF-only closure after preamble (no queued upload frames).
        let mut empty_reader = CompioFrameReader::start(
            corvid_protocol::FRAME_PREAMBLE.as_slice(),
            FrameRole::StructuredOnly,
        )
        .await
        .unwrap();
        let mut eof_writer = CompioFrameWriter::start(
            FailAfterPreamble {
                preamble_sent: false,
                #[cfg(windows)]
                kind: None,
                #[cfg(not(windows))]
                kind: Some(io::ErrorKind::BrokenPipe),
            },
            FrameRole::StructuredOnly,
        )
        .await
        .unwrap();
        forward(&mut empty_reader, &mut eof_writer, EofAction::CloseDaemon)
            .await
            .expect("upload EOF peer close should return Ok");
    }

    #[compio::test]
    async fn forward_download_propagates_peer_close_error() {
        let mut encoded = Vec::new();
        let mut seed_writer = CompioFrameWriter::start(&mut encoded, FrameRole::StructuredOnly)
            .await
            .unwrap();
        seed_writer
            .opaque_envelope(b"reply".to_vec())
            .await
            .unwrap();

        let mut reader = CompioFrameReader::start(encoded.as_slice(), FrameRole::StructuredOnly)
            .await
            .unwrap();
        let mut writer = CompioFrameWriter::start(
            FailAfterPreamble {
                preamble_sent: false,
                kind: Some(io::ErrorKind::BrokenPipe),
            },
            FrameRole::StructuredOnly,
        )
        .await
        .unwrap();
        let err = forward(&mut reader, &mut writer, EofAction::FlushStdout)
            .await
            .expect_err("download write failure must propagate");
        assert!(
            err.downcast_ref::<FrameError>().is_some_and(|frame_err| {
                matches!(frame_err, FrameError::Io(io_err) if io_err.kind() == io::ErrorKind::BrokenPipe)
            }),
            "unexpected error: {err:#}"
        );
    }
}
