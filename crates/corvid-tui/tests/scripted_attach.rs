#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::io::ErrorKind;
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::Path;
#[cfg(unix)]
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
#[cfg(unix)]
use async_process::{Child, Command};
#[cfg(unix)]
use compio::io::util::Splittable;
use compio::io::{AsyncRead, AsyncWrite};
use corvid_async::time::{sleep, timeout};
#[cfg(unix)]
use corvid_protocol::TUI_PALETTE_V2_CAPABILITY;
#[cfg(unix)]
use corvid_protocol::unix::{RuntimeDir, SocketRole};
#[cfg(windows)]
use corvid_protocol::windows::{DaemonPipe, StateDirectory};
#[cfg(unix)]
use corvid_protocol::wire::TuiActionKind;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{Attached, ClipboardWrite, RenderHeader, RouteToken, TerminalExited};
use corvid_protocol::{
    CLIPBOARD_WRITE_CAPABILITY, COMMAND_HISTORY_CAPABILITY, CompioFrameReader, CompioFrameWriter,
    FrameRole, PeerRole, RenderFrame, accept_hello,
};
#[cfg(unix)]
use nix::fcntl::{FcntlArg, FdFlag, OFlag, fcntl};
#[cfg(unix)]
use nix::pty::{Winsize, openpty};
use uuid::Uuid;

#[cfg(windows)]
const WAIT: Duration = Duration::from_secs(30);
#[cfg(not(windows))]
const WAIT: Duration = Duration::from_secs(10);

const OUTPUT: &[u8] = b"scripted terminal output";
const OSC52: &[u8] = b"\x1b]52;c;aGVsbG8K7ZWc6riA\x1b\\";
#[cfg(windows)]
const OSC52_BEL: &[u8] = b"\x1b]52;c;aGVsbG8K7ZWc6riA\x07";
const STALE_OSC52: &[u8] = b"\x1b]52;c;c3RhbGU=\x1b\\";
#[cfg(windows)]
const STALE_OSC52_BEL: &[u8] = b"\x1b]52;c;c3RhbGU=\x07";
const AFTER_CLIPBOARD: &[u8] = b"after clipboard";

#[compio::test]
async fn tui_renders_and_routes_input_through_a_scripted_daemon() -> Result<()> {
    scripted_attach(false, false).await
}

#[compio::test]
async fn tui_relays_clipboard_writes_by_default_for_the_active_route() -> Result<()> {
    scripted_attach(true, false).await
}

#[compio::test]
async fn tui_relays_user_initiated_command_copy_when_osc52_disabled() -> Result<()> {
    scripted_attach(false, true).await
}

#[cfg(unix)]
#[compio::test]
async fn tui_negotiates_kitty_disambiguate_and_sends_toggle_palette_action() -> Result<()> {
    scripted_palette_attach(true).await
}

#[cfg(unix)]
#[compio::test]
async fn tui_falls_back_to_leader_palette_shortcut_without_palette_v2() -> Result<()> {
    scripted_palette_attach(false).await
}

async fn scripted_attach(allow_clipboard: bool, user_initiated_copy: bool) -> Result<()> {
    #[cfg(unix)]
    let fixture = {
        let home = std::env::home_dir().context("fixture needs a private home directory")?;
        tempfile::tempdir_in(home)?
    };
    #[cfg(windows)]
    let fixture = tempfile::tempdir()?;

    let runtime_path = fixture.path().join("runtime");
    #[cfg(unix)]
    let runtime = RuntimeDir::create_all(&runtime_path)?;
    #[cfg(unix)]
    let _instance = runtime.lock_instance()?;
    #[cfg(unix)]
    let listener = _instance.bind(SocketRole::Client).await?;
    #[cfg(windows)]
    let (mut listener, _control_task, _instance) = {
        use corvid_protocol::wire::Pong;

        let runtime = StateDirectory::create_all(&runtime_path)?;
        let instance = runtime.lock_instance()?;
        let listener = DaemonPipe::Client.bind_compio(&runtime)?;
        let mut control_listener = DaemonPipe::Control.bind_compio(&runtime)?;
        let control_task = compio::runtime::spawn(async move {
            while let Ok(stream) = control_listener.accept().await {
                let Ok(mut writer) =
                    CompioFrameWriter::start(&stream, FrameRole::StructuredOnly).await
                else {
                    continue;
                };
                let Ok(mut reader) =
                    CompioFrameReader::start(&stream, FrameRole::StructuredOnly).await
                else {
                    continue;
                };
                let Ok(Some(hello)) = reader.next_envelope().await else {
                    continue;
                };
                let Ok((session, reply)) = accept_hello(
                    &hello,
                    PeerRole::Control,
                    &Uuid::new_v4().to_string(),
                    &Uuid::new_v4().to_string(),
                    &["ping.v1"],
                ) else {
                    continue;
                };
                if writer.envelope(&reply).await.is_err() {
                    continue;
                }
                while let Ok(Some(req)) = reader.next_envelope().await {
                    if let Ok(Body::Ping(_)) = session.validate_request(&req) {
                        let _ = writer
                            .envelope(&session.envelope(req.request_id, Body::Pong(Pong {})))
                            .await;
                    }
                }
            }
        });
        (listener, control_task, instance)
    };

    let (mut child, mut terminal) = spawn_tui(
        &runtime_path,
        &fixture.path().join("views"),
        allow_clipboard,
    )?;

    timeout(WAIT, async {
        #[cfg(unix)]
        {
            let stream = listener.accept().await?.context("rejected TUI peer")?;
            let (read, write) = stream.split();
            serve(
                read,
                write,
                &mut terminal,
                allow_clipboard,
                user_initiated_copy,
            )
            .await?;
            let status = child.status().await?;
            ensure!(status.code() == Some(7), "unexpected TUI status: {status}");
        }
        #[cfg(windows)]
        {
            let stream = listener.accept().await?;
            serve(
                &stream,
                &stream,
                &mut terminal,
                allow_clipboard,
                user_initiated_copy,
            )
            .await?;
            let status = child.wait()?;
            ensure!(status.exit_code() == 7, "unexpected TUI status: {status}");
        }
        Ok(())
    })
    .await
    .context("waiting for scripted TUI attachment")?
}

#[cfg(unix)]
struct TtyHandle(File);

#[cfg(unix)]
impl TtyHandle {
    fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        self.0.write_all(bytes)?;
        Ok(())
    }

    async fn output_until(&mut self, expected: &[u8]) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let mut buffer = [0; 1024];
        while bytes.len() < 4096 {
            match self.0.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    bytes.extend_from_slice(&buffer[..count]);
                    if bytes.windows(expected.len()).any(|w| w == expected) {
                        return Ok(bytes);
                    }
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    sleep(Duration::from_millis(10)).await;
                }
                Err(error) => return Err(error).context("reading TUI output"),
            }
        }
        bail!(
            "scripted output was missing from the TTY: {:?}",
            String::from_utf8_lossy(&bytes)
        );
    }
}

#[cfg(windows)]
struct TtyHandle {
    input: std::sync::Arc<std::sync::Mutex<Box<dyn Write + Send>>>,
    _master: Box<dyn portable_pty::MasterPty + Send>,
    raw_output: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
}

#[cfg(windows)]
#[derive(Default)]
struct ConsoleReplies {
    bytes: Vec<u8>,
}

#[cfg(windows)]
impl vt100::Callbacks for ConsoleReplies {
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        first: Option<u8>,
        second: Option<u8>,
        params: &[&[u16]],
        action: char,
    ) {
        if first.is_some() || second.is_some() {
            return;
        }
        match (action, params) {
            ('c', &[] | &[&[0]]) => {
                self.bytes.extend_from_slice(b"\x1b[?61;4c");
            }
            ('n', &[&[6]]) => {
                let (row, col) = screen.cursor_position();
                let (_, cols) = screen.size();
                let reply = format!("\x1b[{};{}R", row + 1, (col + 1).min(cols.get()));
                self.bytes.extend_from_slice(reply.as_bytes());
            }
            _ => {}
        }
    }
}

#[cfg(windows)]
impl TtyHandle {
    fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        let mut input = self.input.lock().unwrap();
        input.write_all(bytes)?;
        input.flush()?;
        Ok(())
    }

    async fn output_until(&mut self, expected: &[u8]) -> Result<Vec<u8>> {
        let deadline = std::time::Instant::now() + WAIT;
        while std::time::Instant::now() < deadline {
            {
                let raw = self.raw_output.lock().unwrap();
                if raw.windows(expected.len()).any(|w| w == expected) {
                    return Ok(raw.clone());
                }
            }
            sleep(Duration::from_millis(10)).await;
        }
        let raw = self.raw_output.lock().unwrap();
        bail!(
            "scripted output was missing from the TTY: {:?}",
            String::from_utf8_lossy(&raw)
        );
    }
}

#[cfg(unix)]
fn spawn_tui(runtime: &Path, views: &Path, allow_clipboard: bool) -> Result<(Child, TtyHandle)> {
    spawn_tui_with_args(runtime, views, allow_clipboard, &[])
}

#[cfg(unix)]
fn spawn_tui_with_args(
    runtime: &Path,
    views: &Path,
    allow_clipboard: bool,
    extra_args: &[&str],
) -> Result<(Child, TtyHandle)> {
    let size = Winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let pty = openpty(&size, None).context("opening scripted TUI PTY")?;
    fcntl(&pty.master, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    fcntl(&pty.slave, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    let flags = OFlag::from_bits_retain(fcntl(&pty.master, FcntlArg::F_GETFL)?);
    fcntl(&pty.master, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;

    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_corvid"));
    command
        .arg("--runtime-dir")
        .arg(runtime)
        .arg("attach")
        .args(extra_args)
        .env("CORVID_VIEW_STATE_DIR", views);
    if allow_clipboard {
        command.env_remove("CORVID_ALLOW_CLIPBOARD_WRITE");
    } else {
        command.env("CORVID_ALLOW_CLIPBOARD_WRITE", "0");
    }
    // Detach from the test runner's controlling terminal. The child uses the
    // PTY through stdio. Only call async-signal-safe operations after fork.
    unsafe {
        command.pre_exec(|| {
            if nix::libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = Command::from(command)
        .stdin(Stdio::from(pty.slave.try_clone()?))
        .stdout(Stdio::from(pty.slave.try_clone()?))
        .stderr(Stdio::from(pty.slave))
        .kill_on_drop(true)
        .spawn()
        .context("starting scripted TUI")?;
    Ok((child, TtyHandle(File::from(pty.master))))
}

#[cfg(windows)]
fn spawn_tui(
    runtime: &Path,
    views: &Path,
    allow_clipboard: bool,
) -> Result<(Box<dyn portable_pty::Child + Send + Sync>, TtyHandle)> {
    use std::num::NonZeroU16;
    use std::sync::{Arc, Mutex};

    use portable_pty::{CommandBuilder, PtySize, native_pty_system};

    let pair = native_pty_system().openpty(PtySize {
        rows: 24,
        cols: 80,
        pixel_width: 0,
        pixel_height: 0,
    })?;
    let mut reader = pair.master.try_clone_reader()?;
    let input = Arc::new(Mutex::new(pair.master.take_writer()?));
    let raw_output = Arc::new(Mutex::new(Vec::new()));
    let input_for_reader = Arc::clone(&input);
    let raw_for_reader = Arc::clone(&raw_output);
    std::thread::spawn(move || {
        let mut screen = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(24).unwrap(),
            NonZeroU16::new(80).unwrap(),
            0,
            ConsoleReplies::default(),
        );
        let mut buf = [0u8; 4096];
        while let Ok(count @ 1..) = reader.read(&mut buf) {
            raw_for_reader
                .lock()
                .unwrap()
                .extend_from_slice(&buf[..count]);
            screen.process(&buf[..count]);
            let replies = std::mem::take(&mut screen.callbacks_mut().bytes);
            if !replies.is_empty() {
                let mut writer = input_for_reader.lock().unwrap();
                let _ = writer.write_all(&replies);
                let _ = writer.flush();
            }
        }
    });

    let local_app_data = views.parent().unwrap_or(views).join("localappdata");
    let _ = std::fs::create_dir_all(&local_app_data);
    let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_corvid"));
    command.arg("--runtime-dir");
    command.arg(runtime);
    command.arg("attach");
    command.env("LOCALAPPDATA", &local_app_data);
    command.env("CORVID_VIEW_STATE_DIR", views);
    if allow_clipboard {
        command.env_remove("CORVID_ALLOW_CLIPBOARD_WRITE");
    } else {
        command.env("CORVID_ALLOW_CLIPBOARD_WRITE", "0");
    }
    let child = pair
        .slave
        .spawn_command(command)
        .context("starting scripted TUI")?;
    Ok((
        child,
        TtyHandle {
            input,
            _master: pair.master,
            raw_output,
        },
    ))
}

async fn serve(
    read: impl AsyncRead,
    write: impl AsyncWrite,
    terminal: &mut TtyHandle,
    allow_clipboard: bool,
    user_initiated_copy: bool,
) -> Result<()> {
    let mut writer = CompioFrameWriter::start(write, FrameRole::TuiOutput).await?;
    let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly).await?;
    let hello = reader.next_envelope().await?.context("missing Hello")?;
    let (session, hello_reply) = accept_hello(
        &hello,
        PeerRole::Tui,
        &Uuid::new_v4().to_string(),
        &Uuid::new_v4().to_string(),
        &[
            "attach.v1",
            "render.v1",
            "paste.v1",
            CLIPBOARD_WRITE_CAPABILITY,
            COMMAND_HISTORY_CAPABILITY,
        ],
    )?;
    writer.envelope(&hello_reply).await?;

    let request = reader.next_envelope().await?.context("missing Attach")?;
    let Body::Attach(attach) = session.validate_request(&request)? else {
        bail!("TUI did not send Attach");
    };
    ensure!(
        attach.launch.is_none(),
        "TUI unexpectedly requested a shell"
    );
    ensure!(
        allow_clipboard
            == attach
                .terminal_capabilities
                .iter()
                .any(|cap| cap == CLIPBOARD_WRITE_CAPABILITY),
        "clipboard capability does not match the clipboard setting"
    );
    let route = RouteToken {
        client_id: Uuid::new_v4().to_string(),
        connection_generation: 1,
        view_revision: 1,
        terminal_id: Uuid::new_v4().to_string(),
        writer_lease_generation: 1,
    };
    let attached = Attached {
        client_id: route.client_id.clone(),
        connection_generation: route.connection_generation,
        route_token: Some(route.clone()),
        ..Default::default()
    };
    writer
        .envelope(&session.envelope(request.request_id, Body::Attached(attached)))
        .await?;
    writer
        .render(RenderFrame {
            header: RenderHeader {
                host_id: session.host_id.clone(),
                server_epoch: session.server_epoch.clone(),
                client_id: route.client_id.clone(),
                view_revision: route.view_revision,
                render_generation: 1,
                frame_id: 1,
                ansi_bytes: OUTPUT.len() as u32,
                ..Default::default()
            },
            ansi: OUTPUT.to_vec(),
        })
        .await?;

    let ack = reader
        .next_envelope()
        .await?
        .context("missing FrameApplied")?;
    ensure!(matches!(
        session.validate_request(&ack)?,
        Body::FrameApplied(applied) if applied.frame_id == 1 && applied.render_generation == 1
    ));
    terminal.output_until(OUTPUT).await?;
    terminal.write_all(b"x").context("writing TUI input")?;
    let request = reader.next_envelope().await?.context("missing input")?;
    ensure!(matches!(
        session.validate_request(&request)?,
        Body::InputChunk(chunk)
            if chunk.data == b"x" && chunk.route_token.as_ref() == Some(&route)
    ));

    let stale = RouteToken {
        view_revision: 0,
        ..route.clone()
    };
    for (route, text, user_initiated) in [
        (stale, "stale", user_initiated_copy),
        (route.clone(), "hello\n한글", user_initiated_copy),
    ] {
        writer
            .envelope(&session.envelope(
                None,
                Body::ClipboardWrite(ClipboardWrite {
                    route_token: Some(route),
                    text: text.into(),
                    user_initiated,
                }),
            ))
            .await?;
    }
    writer
        .render(RenderFrame {
            header: RenderHeader {
                host_id: session.host_id.clone(),
                server_epoch: session.server_epoch.clone(),
                client_id: route.client_id.clone(),
                view_revision: route.view_revision,
                render_generation: 1,
                frame_id: 2,
                base_frame_id: Some(1),
                ansi_bytes: AFTER_CLIPBOARD.len() as u32,
                ..Default::default()
            },
            ansi: AFTER_CLIPBOARD.to_vec(),
        })
        .await?;
    let output = terminal.output_until(AFTER_CLIPBOARD).await?;
    #[cfg(not(windows))]
    {
        ensure!(
            !output
                .windows(STALE_OSC52.len())
                .any(|bytes| bytes == STALE_OSC52)
        );
        ensure!(
            output.windows(OSC52.len()).any(|bytes| bytes == OSC52)
                == (allow_clipboard || user_initiated_copy)
        );
    }
    #[cfg(windows)]
    {
        ensure!(
            !output.windows(STALE_OSC52.len()).any(|b| b == STALE_OSC52)
                && !output
                    .windows(STALE_OSC52_BEL.len())
                    .any(|b| b == STALE_OSC52_BEL)
        );
        let saw_osc52 = output.windows(OSC52.len()).any(|b| b == OSC52)
            || output.windows(OSC52_BEL.len()).any(|b| b == OSC52_BEL);
        ensure!(saw_osc52 == (allow_clipboard || user_initiated_copy));
    }

    writer
        .envelope(&session.envelope(
            None,
            Body::TerminalExited(TerminalExited {
                terminal_id: route.terminal_id,
                exit_code: 7,
                signal: None,
            }),
        ))
        .await?;
    Ok(())
}

#[cfg(unix)]
async fn scripted_palette_attach(palette_v2: bool) -> Result<()> {
    let home = std::env::home_dir().context("fixture needs a private home directory")?;
    let fixture = tempfile::tempdir_in(home)?;
    let runtime_path = fixture.path().join("runtime");
    let runtime = RuntimeDir::create_all(&runtime_path)?;
    let _instance = runtime.lock_instance()?;
    let listener = _instance.bind(SocketRole::Client).await?;

    let (mut child, mut terminal) = spawn_tui_with_args(
        &runtime_path,
        &fixture.path().join("views"),
        false,
        &["--keyboard-protocol", "kitty"],
    )?;

    timeout(WAIT, async {
        let stream = listener.accept().await?.context("rejected TUI peer")?;
        let (read, write) = stream.split();
        serve_palette(read, write, &mut terminal, palette_v2).await?;
        let status = child.status().await?;
        ensure!(status.code() == Some(7), "unexpected TUI status: {status}");
        Ok(())
    })
    .await
    .context("waiting for scripted palette TUI attachment")?
}

#[cfg(unix)]
async fn serve_palette(
    read: impl AsyncRead,
    write: impl AsyncWrite,
    terminal: &mut TtyHandle,
    palette_v2: bool,
) -> Result<()> {
    let mut writer = CompioFrameWriter::start(write, FrameRole::TuiOutput).await?;
    let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly).await?;
    let hello = reader.next_envelope().await?.context("missing Hello")?;
    let mut capabilities = vec![
        "attach.v1",
        "render.v1",
        "paste.v1",
        CLIPBOARD_WRITE_CAPABILITY,
        COMMAND_HISTORY_CAPABILITY,
    ];
    if palette_v2 {
        capabilities.push(TUI_PALETTE_V2_CAPABILITY);
    }
    let (session, hello_reply) = accept_hello(
        &hello,
        PeerRole::Tui,
        &Uuid::new_v4().to_string(),
        &Uuid::new_v4().to_string(),
        &capabilities,
    )?;
    writer.envelope(&hello_reply).await?;

    let request = reader.next_envelope().await?.context("missing Attach")?;
    let Body::Attach(attach) = session.validate_request(&request)? else {
        bail!("TUI did not send Attach");
    };
    ensure!(
        attach.palette_shortcut_hint.as_deref() == Some("Ctrl+Shift+P"),
        "unexpected palette_shortcut_hint: {:?}",
        attach.palette_shortcut_hint
    );
    let route = RouteToken {
        client_id: Uuid::new_v4().to_string(),
        connection_generation: 1,
        view_revision: 1,
        terminal_id: Uuid::new_v4().to_string(),
        writer_lease_generation: 1,
    };
    let attached = Attached {
        client_id: route.client_id.clone(),
        connection_generation: route.connection_generation,
        route_token: Some(route.clone()),
        ..Default::default()
    };
    writer
        .envelope(&session.envelope(request.request_id, Body::Attached(attached)))
        .await?;
    writer
        .render(RenderFrame {
            header: RenderHeader {
                host_id: session.host_id.clone(),
                server_epoch: session.server_epoch.clone(),
                client_id: route.client_id.clone(),
                view_revision: route.view_revision,
                render_generation: 1,
                frame_id: 1,
                ansi_bytes: OUTPUT.len() as u32,
                ..Default::default()
            },
            ansi: OUTPUT.to_vec(),
        })
        .await?;

    let ack = reader
        .next_envelope()
        .await?
        .context("missing FrameApplied")?;
    ensure!(matches!(
        session.validate_request(&ack)?,
        Body::FrameApplied(applied) if applied.frame_id == 1 && applied.render_generation == 1
    ));
    let output = terminal.output_until(OUTPUT).await?;
    ensure!(
        output
            .windows(b"\x1b[=1;1u".len())
            .any(|w| w == b"\x1b[=1;1u"),
        "missing Kitty keyboard disambiguate sequence in TTY output: {:?}",
        String::from_utf8_lossy(&output)
    );

    terminal
        .write_all(b"\x1b[112;6u")
        .context("writing CSI-u Ctrl+Shift+P")?;
    if palette_v2 {
        let request = reader.next_envelope().await?.context("missing TuiAction")?;
        ensure!(matches!(
            session.validate_request(&request)?,
            Body::TuiAction(action)
                if action.route_token.as_ref() == Some(&route)
                    && action.kind == TuiActionKind::ToggleCommandPalette as i32
        ));
    } else {
        let first = reader
            .next_envelope()
            .await?
            .context("missing fallback leader chunk")?;
        ensure!(matches!(
            session.validate_request(&first)?,
            Body::InputChunk(chunk)
                if chunk.data == [corvid_core::KEY_LEADER]
                    && chunk.route_token.as_ref() == Some(&route)
        ));
        let second = reader
            .next_envelope()
            .await?
            .context("missing fallback question-mark chunk")?;
        ensure!(matches!(
            session.validate_request(&second)?,
            Body::InputChunk(chunk)
                if chunk.data == b"?" && chunk.route_token.as_ref() == Some(&route)
        ));
    }

    writer
        .envelope(&session.envelope(
            None,
            Body::TerminalExited(TerminalExited {
                terminal_id: route.terminal_id,
                exit_code: 7,
                signal: None,
            }),
        ))
        .await?;
    Ok(())
}
