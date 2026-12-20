mod common;

#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::io::ErrorKind;
use std::io::{Read, Write};
use std::num::NonZeroU16;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::Path;
#[cfg(unix)]
use std::process::Stdio;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
#[cfg(unix)]
use async_process::{Child, Command};
use corvid_async::time::{sleep, timeout};
use corvid_protocol::history::{
    command_output, jumpable_commands, last_command_output, validate_history,
};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    Attach, AttachRole, Detach, FrameApplied, LaunchCommand, ReadTerminalHistory, ResizeViewport,
    Viewport,
};
use corvid_protocol::{
    COMMAND_HISTORY_CAPABILITY, CompioFrameReader, Frame, FrameRole, PeerRole,
    TERMINAL_HISTORY_CAPABILITY, check_hello_result, decode_envelope, hello,
};
#[cfg(unix)]
use nix::fcntl::{FcntlArg, FdFlag, OFlag, fcntl};
#[cfg(unix)]
use nix::pty::{Winsize, openpty};

use common::{WAIT, command, daemon, spawn_relay, temp_fixture_dir};

#[compio::test]
async fn live_pty_tracks_osc_133_commands_across_reflow_reattach_and_tui_copy() -> Result<()> {
    let temporary = temp_fixture_dir()?;
    let runtime = temporary.path().join("runtime");
    let state = temporary.path().join("state");
    let _daemon = daemon(&runtime, &state).await;

    timeout(WAIT, async {
        // 1. Launch a PTY emitting two OSC 133/633 commands and verify ReadTerminalHistory.
        let mut relay_cmd = command(&runtime);
        relay_cmd.arg("terminal-relay");
        let (mut relay, mut writer, mut reader) =
            spawn_relay(relay_cmd, FrameRole::StructuredOnly, FrameRole::TuiOutput).await?;
        let greeting = hello(
            "history-probe".into(),
            None,
            vec![
                "attach.v1".into(),
                "render.v1".into(),
                TERMINAL_HISTORY_CAPABILITY.into(),
                COMMAND_HISTORY_CAPABILITY.into(),
            ],
        );
        writer.envelope(&greeting).await?;
        let hello_reply = reader.next_envelope().await?.context("missing HelloResult")?;
        let session = check_hello_result(&greeting, &hello_reply, PeerRole::Tui)?;

        #[cfg(not(windows))]
        let launch_argv = {
            let script = concat!(
                "printf '\\033]133;A\\007$ echo wrap\\033]133;C\\007\\nabcdefghijkl\\n\\033]133;D;0\\007'; ",
                "printf '\\033]633;A\\007$ printf lines\\033]633;C\\007\\nline1\\nline2\\n\\033]633;D;0\\007'; ",
                "printf '\\033]133;A\\007$ READY\\n'; ",
                "sleep 15"
            );
            vec![
                b"/bin/sh".to_vec(),
                b"-c".to_vec(),
                script.as_bytes().to_vec(),
            ]
        };
        #[cfg(windows)]
        let launch_argv = {
            let ps_script = concat!(
                "Add-Type -Name K -Namespace W -MemberDefinition '[DllImport(\"kernel32.dll\")]public static extern IntPtr GetStdHandle(int h);[DllImport(\"kernel32.dll\")]public static extern bool SetConsoleMode(IntPtr h,int m);'; ",
                "[void][W.K]::SetConsoleMode([W.K]::GetStdHandle(-11),0x0007); ",
                "$e=[char]27; $b=[char]7; ",
                "[Console]::Write($e+']133;A'+$b+'$ wrap'+$e+']133;C'+$b+\"`r`nabcdefghijkl`r`n\"+$e+']133;D;0'+$b); ",
                "[Console]::Write($e+']633;A'+$b+'$ lines'+$e+']633;C'+$b+\"`r`nline1`r`nline2`r`n\"+$e+']633;D;0'+$b); ",
                "[Console]::Write($e+']133;A'+$b+'$ '+('REA'+'DY')+\"`r`n\"); ",
                "Start-Sleep -Seconds 45"
            );
            vec![
                b"powershell.exe".to_vec(),
                b"-NoLogo".to_vec(),
                b"-NoProfile".to_vec(),
                b"-Command".to_vec(),
                ps_script.as_bytes().to_vec(),
            ]
        };

        writer
            .envelope(&session.envelope(
                Some("attach".into()),
                Body::Attach(Attach {
                    viewport: Some(Viewport {
                        rows: 12,
                        cols: 10,
                        cell_width_px: None,
                        cell_height_px: None,
                    }),
                    terminal_capabilities: vec![
                        "legacy_vt.v1".into(),
                        COMMAND_HISTORY_CAPABILITY.into(),
                    ],
                    requested_role: AttachRole::Writer as i32,
                    launch: Some(LaunchCommand {
                        argv: launch_argv,
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
            ))
            .await?;

        let mut route = loop {
            match reader.next_frame().await?.context("relay closed")? {
                Frame::Structured(payload) => {
                    let envelope = decode_envelope(&payload)?;
                    session.validate_scope(&envelope)?;
                    if let Some(Body::Attached(attached)) = envelope.body {
                        break attached.route_token;
                    }
                }
                Frame::Render(_) => {}
            }
        }
        .context("missing route token")?;

        // Wait until READY has been rendered into the terminal screen.
        let mut rendered = Vec::new();
        loop {
            let Some(frame) = reader.next_frame().await? else {
                bail!(
                    "relay closed before READY; rendered={:?}",
                    String::from_utf8_lossy(&rendered)
                );
            };
            match frame {
                Frame::Render(render) => {
                    rendered.extend_from_slice(&render.ansi);
                    writer
                        .envelope(&session.envelope(
                            Some(format!("applied-{}", render.header.frame_id)),
                            Body::FrameApplied(FrameApplied {
                                render_generation: render.header.render_generation,
                                frame_id: render.header.frame_id,
                            }),
                        ))
                        .await?;
                    if rendered.windows(5).any(|w| w == b"READY") {
                        break;
                    }
                }
                Frame::Structured(payload) => {
                    let envelope = decode_envelope(&payload)?;
                    match envelope.body {
                        Some(Body::ViewChanged(view)) => {
                            route.view_revision = view.view_revision;
                        }
                        Some(Body::Error(error)) => {
                            bail!("relay error before READY: {} {}", error.code, error.message);
                        }
                        _ => {}
                    }
                }
            }
        }

        // ReadTerminalHistory before resize.
        writer
            .envelope(&session.envelope(
                Some("h1".into()),
                Body::ReadTerminalHistory(ReadTerminalHistory {
                    expected_view_revision: Some(route.view_revision),
                    shell_only: false,
                }),
            ))
            .await?;
        let h1 = next_history(&session, &mut reader, "h1").await?;
        validate_history(&h1).map_err(anyhow::Error::msg)?;
        let jumpable = jumpable_commands(&h1);
        ensure!(
            jumpable.len() == 2,
            "expected 2 commands, got {:?}",
            h1.commands
        );
        ensure!(command_output(&h1, jumpable[0]).unwrap().text == "abcdefghijkl");
        ensure!(last_command_output(&h1).unwrap().text == "line1\nline2");

        // Resize wider and verify reflow preserves wrapped command output.
        writer
            .envelope(&session.envelope(
                Some("resize".into()),
                Body::ResizeViewport(ResizeViewport {
                    client_id: route.client_id.clone(),
                    connection_generation: route.connection_generation,
                    viewport: Some(Viewport {
                        rows: 12,
                        cols: 40,
                        cell_width_px: None,
                        cell_height_px: None,
                    }),
                }),
            ))
            .await?;
        let resized_revision = loop {
            match reader.next_frame().await?.context("relay closed during resize")? {
                Frame::Render(render) => {
                    writer
                        .envelope(&session.envelope(
                            Some(format!("applied-resize-{}", render.header.frame_id)),
                            Body::FrameApplied(FrameApplied {
                                render_generation: render.header.render_generation,
                                frame_id: render.header.frame_id,
                            }),
                        ))
                        .await?;
                }
                Frame::Structured(payload) => {
                    let envelope = decode_envelope(&payload)?;
                    session.validate_scope(&envelope)?;
                    match envelope.body {
                        Some(Body::ViewChanged(view))
                            if view.view_revision > route.view_revision =>
                        {
                            break view.view_revision;
                        }
                        Some(Body::Error(error)) => {
                            bail!(
                                "relay error during resize: {} {}",
                                error.code,
                                error.message
                            );
                        }
                        _ => {}
                    }
                }
            }
        };
        route.view_revision = resized_revision;
        sleep(Duration::from_millis(220)).await;
        writer
            .envelope(&session.envelope(
                Some("h2".into()),
                Body::ReadTerminalHistory(ReadTerminalHistory {
                    expected_view_revision: Some(route.view_revision),
                    shell_only: false,
                }),
            ))
            .await?;
        let h2 = next_history(&session, &mut reader, "h2").await?;
        validate_history(&h2).map_err(anyhow::Error::msg)?;
        let jumpable2 = jumpable_commands(&h2);
        ensure!(command_output(&h2, jumpable2[0]).unwrap().text == "abcdefghijkl");
        ensure!(last_command_output(&h2).unwrap().text == "line1\nline2");

        // Detach relay before attaching TUI.
        writer
            .envelope(&session.envelope(Some("detach".into()), Body::Detach(Detach {})))
            .await?;
        let _ = relay.status().await;

        // 2. Attach real TUI with CORVID_ALLOW_CLIPBOARD_WRITE=0 and exercise Ctrl+] ? palette actions.
        let (mut tui, mut pty) = spawn_tui(&runtime, &temporary.path().join("views"))?;
        pty.wait_for_screen("READY", "waiting for READY on TUI PTY")
            .await?;

        pty.write_all(b"\x1d?")?;
        pty.wait_for_screen("Command Palette", "waiting for command palette on TUI PTY")
            .await?;
        pty.write_all(b"Previous command\r")?;
        pty.wait_for_screen("Command 2/2", "waiting for Command 2/2 on TUI PTY")
            .await?;

        pty.write_all(b"[")?;
        pty.wait_for_screen("Command 1/2", "waiting for Command 1/2 on TUI PTY")
            .await?;

        pty.write_all(b"\x1b")?;
        pty.wait_without_screen(
            "Command 1/2",
            "waiting for history overlay to close",
        )
        .await?;
        pty.wait_for_screen(
            "READY",
            "waiting for live terminal restore after closing history",
        )
        .await?;

        pty.write_all(b"\x1d?")?;
        pty.wait_for_screen(
            "Command Palette",
            "waiting for command palette for copy on TUI PTY",
        )
        .await?;
        pty.write_all(b"Copy last command output\r")?;
        // Base64 of "line1\nline2" is "bGluZTEKbGluZTI=".
        pty.wait_for_osc52(b"bGluZTEKbGluZTI=", "waiting for OSC 52 on TUI PTY")
            .await?;

        #[cfg(unix)]
        {
            let _ = tui.kill();
            let _ = tui.status().await;
        }
        #[cfg(windows)]
        {
            let _ = tui.kill();
            let _ = tui.wait();
        }
        Ok(())
    })
    .await?
}

async fn next_history(
    session: &corvid_protocol::Session,
    reader: &mut CompioFrameReader<impl compio::io::AsyncRead>,
    request_id: &str,
) -> Result<corvid_protocol::wire::TerminalHistory> {
    loop {
        if let Frame::Structured(payload) = reader.next_frame().await?.context("relay closed")? {
            let envelope = decode_envelope(&payload)?;
            session.validate_scope(&envelope)?;
            if envelope.request_id.as_deref() == Some(request_id) {
                match envelope.body {
                    Some(Body::TerminalHistory(history)) => return Ok(history),
                    other => bail!("unexpected history reply: {other:?}"),
                }
            }
        }
    }
}

#[cfg(unix)]
const BEGIN_SYNC: &[u8] = b"\x1b[?2026h";
#[cfg(unix)]
const END_SYNC: &[u8] = b"\x1b[?2026l";

#[cfg(unix)]
fn trailing_prefix_len(buf: &[u8], needle: &[u8]) -> usize {
    let max = buf.len().min(needle.len().saturating_sub(1));
    for len in (1..=max).rev() {
        if buf.ends_with(&needle[..len]) {
            return len;
        }
    }
    0
}

#[cfg(unix)]
struct PtyHandle {
    master: File,
    screen: vt100::Parser,
    raw_output: Vec<u8>,
    pending: Vec<u8>,
    in_sync: bool,
}

#[cfg(unix)]
impl PtyHandle {
    fn new(master: File) -> Self {
        Self {
            master,
            screen: vt100::Parser::new(
                NonZeroU16::new(24).unwrap(),
                NonZeroU16::new(80).unwrap(),
                0,
            ),
            raw_output: Vec::new(),
            pending: Vec::new(),
            in_sync: false,
        }
    }

    fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        self.master.write_all(bytes)?;
        Ok(())
    }

    fn process_pending(&mut self) {
        loop {
            if self.in_sync {
                if let Some(end) = self
                    .pending
                    .windows(END_SYNC.len())
                    .position(|w| w == END_SYNC)
                {
                    self.screen.process(&self.pending[..end]);
                    self.pending.drain(..end + END_SYNC.len());
                    self.in_sync = false;
                } else {
                    break;
                }
            } else if let Some(start) = self
                .pending
                .windows(BEGIN_SYNC.len())
                .position(|w| w == BEGIN_SYNC)
            {
                if start > 0 {
                    self.screen.process(&self.pending[..start]);
                }
                self.pending.drain(..start + BEGIN_SYNC.len());
                self.in_sync = true;
            } else {
                let keep = trailing_prefix_len(&self.pending, BEGIN_SYNC);
                let flush = self.pending.len() - keep;
                if flush > 0 {
                    self.screen.process(&self.pending[..flush]);
                    self.pending.drain(..flush);
                }
                break;
            }
        }
    }

    fn poll_once(&mut self) -> Result<()> {
        let mut buffer = [0; 4096];
        loop {
            match self.master.read(&mut buffer) {
                Ok(0) => bail!("TUI PTY closed unexpectedly"),
                Ok(count) => {
                    self.raw_output.extend_from_slice(&buffer[..count]);
                    self.pending.extend_from_slice(&buffer[..count]);
                    self.process_pending();
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(()),
                Err(error) => return Err(error).context("reading TUI PTY"),
            }
        }
    }

    async fn wait_for_screen(&mut self, expected: &str, label: &str) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            self.poll_once()?;
            if self.screen.screen().contents().contains(expected) {
                return Ok(());
            }
            sleep(Duration::from_millis(10)).await;
        }
        let contents = self.screen.screen().contents();
        let tail_start = self.raw_output.len().saturating_sub(1024);
        let tail = String::from_utf8_lossy(&self.raw_output[tail_start..]);
        bail!("{label}: timed out; screen={contents:?}; tail={tail:?}");
    }

    async fn wait_without_screen(&mut self, retired: &str, label: &str) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            self.poll_once()?;
            if !self.screen.screen().contents().contains(retired) {
                return Ok(());
            }
            sleep(Duration::from_millis(10)).await;
        }
        let contents = self.screen.screen().contents();
        bail!("{label}: timed out waiting for {retired:?} to clear; screen={contents:?}");
    }

    async fn wait_for_osc52(&mut self, b64: &[u8], label: &str) -> Result<()> {
        let mut needle = Vec::from(&b"\x1b]52;c;"[..]);
        needle.extend_from_slice(b64);
        needle.extend_from_slice(b"\x1b\\");
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            self.poll_once()?;
            if self.raw_output.windows(needle.len()).any(|w| w == needle) {
                return Ok(());
            }
            sleep(Duration::from_millis(10)).await;
        }
        let tail_start = self.raw_output.len().saturating_sub(1024);
        let tail = String::from_utf8_lossy(&self.raw_output[tail_start..]);
        bail!("{label}: timed out; tail={tail:?}");
    }
}

#[cfg(unix)]
fn spawn_tui(runtime: &Path, views: &Path) -> Result<(Child, PtyHandle)> {
    let size = Winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let pty = openpty(&size, None).context("opening TUI PTY")?;
    fcntl(&pty.master, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    fcntl(&pty.slave, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    let flags = OFlag::from_bits_retain(fcntl(&pty.master, FcntlArg::F_GETFL)?);
    fcntl(&pty.master, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;

    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_corvid"));
    command
        .arg("--runtime-dir")
        .arg(runtime)
        .arg("attach")
        .env("CORVID_ALLOW_CLIPBOARD_WRITE", "0")
        .env("CORVID_VIEW_STATE_DIR", views);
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
        .context("starting TUI")?;
    Ok((child, PtyHandle::new(File::from(pty.master))))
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
struct PtyHandle {
    input: std::sync::Arc<std::sync::Mutex<Box<dyn Write + Send>>>,
    _master: Box<dyn portable_pty::MasterPty + Send>,
    screen: std::sync::Arc<std::sync::Mutex<vt100::Parser<ConsoleReplies>>>,
    raw_output: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
}

#[cfg(windows)]
impl PtyHandle {
    fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        let mut input = self.input.lock().unwrap();
        input.write_all(bytes)?;
        input.flush()?;
        Ok(())
    }

    async fn wait_for_screen(&mut self, expected: &str, label: &str) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if self
                .screen
                .lock()
                .unwrap()
                .screen()
                .contents()
                .contains(expected)
            {
                return Ok(());
            }
            sleep(Duration::from_millis(15)).await;
        }
        let contents = self.screen.lock().unwrap().screen().contents();
        bail!("{label}: timed out; screen={contents:?}");
    }

    async fn wait_without_screen(&mut self, retired: &str, label: &str) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if !self
                .screen
                .lock()
                .unwrap()
                .screen()
                .contents()
                .contains(retired)
            {
                return Ok(());
            }
            sleep(Duration::from_millis(15)).await;
        }
        let contents = self.screen.lock().unwrap().screen().contents();
        bail!("{label}: timed out waiting for {retired:?} to clear; screen={contents:?}");
    }

    async fn wait_for_osc52(&mut self, b64: &[u8], label: &str) -> Result<()> {
        let mut st = Vec::from(&b"\x1b]52;c;"[..]);
        st.extend_from_slice(b64);
        st.extend_from_slice(b"\x1b\\");
        let mut bel = Vec::from(&b"\x1b]52;c;"[..]);
        bel.extend_from_slice(b64);
        bel.push(0x07);

        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            {
                let raw = self.raw_output.lock().unwrap();
                if raw.windows(st.len()).any(|w| w == st)
                    || raw.windows(bel.len()).any(|w| w == bel)
                {
                    return Ok(());
                }
            }
            sleep(Duration::from_millis(15)).await;
        }
        let raw = self.raw_output.lock().unwrap();
        let tail_start = raw.len().saturating_sub(1024);
        let tail = String::from_utf8_lossy(&raw[tail_start..]);
        bail!("{label}: timed out; tail={tail:?}");
    }
}

#[cfg(windows)]
fn spawn_tui(
    runtime: &Path,
    views: &Path,
) -> Result<(Box<dyn portable_pty::Child + Send + Sync>, PtyHandle)> {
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
    let screen = Arc::new(Mutex::new(vt100::Parser::new_with_callbacks(
        NonZeroU16::new(24).unwrap(),
        NonZeroU16::new(80).unwrap(),
        0,
        ConsoleReplies::default(),
    )));
    let raw_output = Arc::new(Mutex::new(Vec::new()));
    let input_for_reader = Arc::clone(&input);
    let screen_for_reader = Arc::clone(&screen);
    let raw_for_reader = Arc::clone(&raw_output);
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(count @ 1..) = reader.read(&mut buf) {
            raw_for_reader
                .lock()
                .unwrap()
                .extend_from_slice(&buf[..count]);
            let replies = {
                let mut parser = screen_for_reader.lock().unwrap();
                parser.process(&buf[..count]);
                std::mem::take(&mut parser.callbacks_mut().bytes)
            };
            if !replies.is_empty() {
                let mut writer = input_for_reader.lock().unwrap();
                let _ = writer.write_all(&replies);
                let _ = writer.flush();
            }
        }
    });

    let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_corvid"));
    command.arg("--runtime-dir");
    command.arg(runtime);
    command.arg("attach");
    command.env("CORVID_ALLOW_CLIPBOARD_WRITE", "0");
    command.env("CORVID_VIEW_STATE_DIR", views);
    let child = pair.slave.spawn_command(command).context("starting TUI")?;
    Ok((
        child,
        PtyHandle {
            input,
            _master: pair.master,
            screen,
            raw_output,
        },
    ))
}
