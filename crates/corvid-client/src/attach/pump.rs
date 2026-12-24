use std::future::pending;
use std::io::ErrorKind;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use compio::time::{sleep_until, timeout};
use corvid_core::Viewport;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{Detach, Envelope, FrameApplied, MoveTab, RouteToken, ViewChanged};
use corvid_protocol::{
    COMMAND_HISTORY_CAPABILITY, COMMAND_TIMEOUT, Frame, FrameError, ProtocolFault, RenderFrame,
};

use uuid::Uuid;

use super::kitty_keyboard::KeyTranslator;
use super::tty_ui::{
    PendingResize, TerminalNotificationMode, TuiTerminalModes, clipboard_write_enabled,
    format_tty_notification, wrap_synchronized_frame,
};
use super::{INPUT_CHUNK, RESIZE_INTERVAL};
use crate::attach::keys::Decoder;
use crate::attach::tty::Tty;
use crate::transport::endpoint::TuiConnection;
use crate::view_state::{Recorder, Target};

pub(super) struct Interactive {
    pub(super) saved_view: Option<(Recorder, Target)>,
    pub(super) connection: TuiConnection,
    pub(super) route: RouteToken,
    pub(super) viewport: Viewport,
    pub(super) pending_resize: Option<PendingResize>,
    pub(super) keys: Decoder,
    pub(super) input_sequence: u64,
    pub(super) applied: Option<(u64, u64)>,
    pub(super) restoring: bool,
    pub(super) pending_redraw_id: Option<String>,
    pub(super) notification: Option<TerminalNotificationMode>,
    pub(super) clipboard_write: bool,
    pub(super) command_history: bool,
    pub(super) kitty_graphics: Option<crate::attach::kitty_graphics::TuiKittyGraphics>,
    pub(super) kitty_dnd: Option<crate::attach::kitty_dnd::TuiKittyDnd>,
    pub(super) terminal_modes: TuiTerminalModes,
    pub(super) translator: KeyTranslator,
    pub(super) palette_v2: bool,
    pub(super) current_pane: String,
    pub(super) fallback_cell_size: (u32, u32),
}

impl Interactive {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        connection: TuiConnection,
        viewport: Viewport,
        route: RouteToken,
        escape_delay: Duration,
        notification: Option<TerminalNotificationMode>,
        kitty_graphics: bool,
        kitty_dnd: bool,
        kitty_keyboard_supported: bool,
        client_disambiguate: bool,
        translator: KeyTranslator,
        palette_v2: bool,
        current_pane: String,
        fallback_cell_size: (u32, u32),
    ) -> Self {
        let clipboard_write = clipboard_write_enabled(connection.session());
        let command_history = connection
            .session()
            .capabilities
            .iter()
            .any(|cap| cap == COMMAND_HISTORY_CAPABILITY);
        Self {
            saved_view: None,
            connection,
            route,
            viewport,
            pending_resize: None,
            keys: Decoder::new(escape_delay),
            input_sequence: 0,
            applied: None,
            restoring: false,
            pending_redraw_id: None,
            notification,
            clipboard_write,
            command_history,
            kitty_graphics: kitty_graphics.then(|| {
                let mut kg = crate::attach::kitty_graphics::TuiKittyGraphics::default();
                kg.set_cell_size(fallback_cell_size.0, fallback_cell_size.1);
                kg
            }),
            kitty_dnd: kitty_dnd.then(crate::attach::kitty_dnd::TuiKittyDnd::default),
            terminal_modes: TuiTerminalModes::new(kitty_keyboard_supported, client_disambiguate),
            translator,
            palette_v2,
            current_pane,
            fallback_cell_size,
        }
    }

    pub(super) async fn configure_layout(
        &mut self,
        tty: &Tty,
        move_tab: Option<(Uuid, Uuid)>,
    ) -> Result<()> {
        if let Some((tab, destination)) = move_tab {
            let tab_id = tab.to_string();
            let destination_workspace_id = destination.to_string();
            let request = Body::MoveTab(MoveTab {
                expected_view_revision: Some(self.route.view_revision),
                tab_id: tab_id.clone(),
                destination_workspace_id: destination_workspace_id.clone(),
            });
            let reply = self.layout_request(tty, request).await?;
            let Body::TabMoved(moved) = reply else {
                bail!("unexpected tab move reply");
            };
            ensure!(
                moved.commit_sequence > 0
                    && moved.location.is_some_and(|location| {
                        location.workspace_id == destination_workspace_id
                            && location.tab_id == tab_id
                    }),
                "tab move reply has an unexpected location"
            );
        }
        Ok(())
    }

    async fn layout_request(&mut self, tty: &Tty, request: Body) -> Result<Body> {
        let request_id = self.send(request).await?;
        timeout(COMMAND_TIMEOUT, async {
            loop {
                let frame = self
                    .connection
                    .next_frame()
                    .await?
                    .context("daemon closed during layout setup")?;
                match frame {
                    Frame::Render(render) => {
                        let applied = self.render(tty, render).await?;
                        self.send(Body::FrameApplied(applied)).await?;
                    }
                    Frame::Structured(payload) => {
                        let envelope = self.scoped_envelope(&payload)?;
                        if envelope.request_id.as_deref() == Some(&request_id) {
                            return match envelope.body.context("missing layout response")? {
                                Body::Error(error) => Err(ProtocolFault::from_wire(&error).into()),
                                body => Ok(body),
                            };
                        }
                        ensure!(
                            self.event(tty, envelope).await?.is_none(),
                            "terminal closed during layout setup"
                        );
                    }
                }
            }
        })
        .await
        .context("layout request timed out")?
    }

    pub(super) async fn run(&mut self, tty: &Tty) -> Result<u32> {
        let mut buffer = [0; INPUT_CHUNK];
        self.resize().await?;
        #[cfg(unix)]
        {
            let mut resize_recheck = false;
            let mut watcher = tty
                .receives_sigwinch()
                .then(SigwinchWatcher::new)
                .and_then(Result::ok);
            let mut next_resize = Instant::now() + RESIZE_INTERVAL;
            loop {
                let input_deadline = self.keys.deadline();
                let resize_deadline = self.pending_resize.as_ref().map(|resize| resize.deadline);
                let use_fallback = watcher.is_none();
                let fallback_resize = async {
                    if use_fallback {
                        sleep_until(next_resize).await;
                        let now = Instant::now();
                        let offset = now.saturating_duration_since(next_resize).as_nanos()
                            % RESIZE_INTERVAL.as_nanos();
                        next_resize = now + RESIZE_INTERVAL - Duration::from_nanos(offset as u64);
                    } else {
                        pending::<()>().await;
                    }
                };
                let sigwinch = async {
                    match watcher.as_mut() {
                        Some(watcher) => watcher.wait().await.is_ok(),
                        None => pending::<bool>().await,
                    }
                };
                corvid_async::select! {
                    item = self.connection.next_frame() => {
                        let frame = item?.context("daemon closed the attached connection")?;
                        if let Some(status) = self.receive(tty, frame).await? {
                            return Ok(status);
                        }
                    }
                    count = tty.read(&mut buffer) => {
                        let count = count?;
                        if count == 0 {
                            return self.detach().await;
                        }
                        if self.restoring {
                            continue;
                        }
                        let events = self.keys.feed(&buffer[..count], self.pending_resize.is_none())?;
                        self.forward(tty, events).await?;
                    }
                    ok = sigwinch => {
                        if ok {
                            if self.pending_resize.is_some() || self.keys.capturing_paste() {
                                resize_recheck = true;
                            } else {
                                self.resize().await?;
                            }
                        } else {
                            watcher = None;
                            next_resize = Instant::now() + RESIZE_INTERVAL;
                        }
                    }
                    _ = fallback_resize => {
                        self.resize().await?;
                    }
                    _ = wait_until(resize_deadline) => {
                        self.resize().await?;
                    }
                    _ = wait_until(input_deadline) => {
                        let events = self.keys.expire()?;
                        self.forward(tty, events).await?;
                    }
                }
                if resize_recheck && self.pending_resize.is_none() && !self.keys.capturing_paste() {
                    resize_recheck = false;
                    self.resize().await?;
                }
            }
        }
        #[cfg(not(unix))]
        {
            let mut next_resize = Instant::now() + RESIZE_INTERVAL;
            loop {
                let input_deadline = self.keys.deadline();
                let resized = async {
                    sleep_until(next_resize).await;
                    let now = Instant::now();
                    let offset = now.saturating_duration_since(next_resize).as_nanos()
                        % RESIZE_INTERVAL.as_nanos();
                    next_resize = now + RESIZE_INTERVAL - Duration::from_nanos(offset as u64);
                };
                corvid_async::select! {
                    item = self.connection.next_frame() => {
                        let frame = item?.context("daemon closed the attached connection")?;
                        if let Some(status) = self.receive(tty, frame).await? {
                            return Ok(status);
                        }
                    }
                    count = tty.read(&mut buffer) => {
                        let count = count?;
                        if count == 0 {
                            return self.detach().await;
                        }
                        if self.restoring {
                            continue;
                        }
                        let events = self.keys.feed(&buffer[..count], self.pending_resize.is_none())?;
                        self.forward(tty, events).await?;
                    }
                    _ = resized => self.resize().await?,
                    _ = wait_until(input_deadline) => {
                        let events = self.keys.expire()?;
                        self.forward(tty, events).await?;
                    }
                }
            }
        }
    }

    async fn receive(&mut self, tty: &Tty, frame: Frame) -> Result<Option<u32>> {
        match frame {
            Frame::Render(render) => {
                let applied = self.render(tty, render).await?;
                self.acknowledge_frame(applied).await
            }
            Frame::Structured(payload) => {
                let envelope = self.scoped_envelope(&payload)?;
                self.event(tty, envelope).await
            }
        }
    }

    pub(super) async fn acknowledge_frame(&mut self, applied: FrameApplied) -> Result<Option<u32>> {
        let Err(error) = self.send(Body::FrameApplied(applied)).await else {
            return Ok(None);
        };

        if let Some(FrameError::Io(io)) = error.downcast_ref()
            && peer_disconnected(io)
            && let Some(status) = self.read_final_status().await?
        {
            return Ok(Some(status));
        }
        Err(error).context("acknowledging the terminal frame")
    }

    async fn read_final_status(&mut self) -> Result<Option<u32>> {
        // The daemon can queue the final event and close its end of the stream
        // before a render acknowledgement reaches it.
        timeout(COMMAND_TIMEOUT, async {
            while let Some(frame) = self.connection.next_frame().await? {
                if let Frame::Structured(payload) = frame
                    && let Some(status) = self.final_status(&self.scoped_envelope(&payload)?)?
                {
                    return Ok(Some(status));
                }
            }
            Ok(None)
        })
        .await
        .context("waiting for the daemon's final terminal status")?
    }

    fn final_status(&self, envelope: &Envelope) -> Result<Option<u32>> {
        match &envelope.body {
            Some(Body::TerminalExited(exited)) => {
                ensure!(
                    exited.terminal_id == self.route.terminal_id,
                    "unexpected terminal exit"
                );
                Ok(Some(exited.exit_code))
            }
            Some(Body::Detach(_)) => Ok(Some(0)),
            _ => Ok(None),
        }
    }

    fn scoped_envelope(&self, payload: &[u8]) -> Result<Envelope> {
        self.connection.decode_scoped(payload)
    }

    async fn event(&mut self, tty: &Tty, envelope: Envelope) -> Result<Option<u32>> {
        match envelope.body {
            Some(Body::ViewChanged(view)) => {
                let paste_discarded = view.paste_discarded || self.keys.capturing_paste();
                let clear = self.view_changed(tty, view)?;
                if !clear.is_empty() {
                    timeout(COMMAND_TIMEOUT, tty.write_all(&clear)).await??;
                }
                if paste_discarded {
                    timeout(COMMAND_TIMEOUT, tty.write_all(b"\x07")).await??;
                }
            }
            Some(Body::ClipboardWrite(clipboard)) => {
                if (self.clipboard_write || (clipboard.user_initiated && self.command_history))
                    && clipboard.route_token.as_ref() == Some(&self.route)
                    && self.pending_resize.is_none()
                    && corvid_protocol::valid_clipboard_text(&clipboard.text)
                {
                    let encoded = STANDARD.encode(clipboard.text);
                    let osc = format!("\x1b]52;c;{encoded}\x1b\\");
                    timeout(COMMAND_TIMEOUT, tty.write_all(osc.as_bytes())).await??;
                }
            }
            Some(Body::TerminalNotification(notification)) => {
                if notification.route_token.as_ref() == Some(&self.route)
                    && self.pending_resize.is_none()
                    && corvid_protocol::valid_terminal_notification(&notification)
                    && notification.action()
                        == corvid_protocol::wire::TerminalNotificationAction::Show
                    && let Some(kind) = self.notification
                {
                    match kind {
                        TerminalNotificationMode::Bell => {
                            timeout(COMMAND_TIMEOUT, tty.write_all(b"\x07")).await??;
                        }
                        TerminalNotificationMode::Osc9 => {
                            let summary = format_tty_notification(&notification);
                            if !summary.is_empty() {
                                let osc = format!("\x1b]9;Corvid: {summary}\x1b\\");
                                timeout(COMMAND_TIMEOUT, tty.write_all(osc.as_bytes())).await??;
                            }
                        }
                    }
                }
            }
            Some(Body::TerminalImage(image)) => {
                let emit_upload = !self.restoring;
                if let Some(kg) = &mut self.kitty_graphics
                    && let Some(bytes) = kg.ingest_image(image, emit_upload)
                {
                    timeout(COMMAND_TIMEOUT, tty.write_all(&bytes)).await??;
                }
            }
            Some(Body::TerminalDndRequest(request)) => {
                if let Some(dnd) = &self.kitty_dnd
                    && !self.restoring
                {
                    let bytes = dnd.relay_request(&request);
                    timeout(COMMAND_TIMEOUT, tty.write_all(&bytes)).await??;
                }
            }
            Some(Body::Error(error)) if error.code == "InputBusy" => {
                if self.pending_resize.as_ref().is_some_and(|resize| {
                    envelope.request_id.as_deref() == Some(resize.request_id.as_str())
                }) {
                    self.pending_resize = None;
                } else {
                    timeout(COMMAND_TIMEOUT, tty.write_all(b"\x07")).await??;
                }
            }
            Some(Body::Error(error))
                if matches!(
                    error.code.as_str(),
                    "StaleRoute" | "WorkspaceBusy" | "WriterRequired" | "TargetGone" | "NoTerminal"
                ) =>
            {
                if self.pending_resize.as_ref().is_some_and(|resize| {
                    envelope.request_id.as_deref() == Some(resize.request_id.as_str())
                }) {
                    self.pending_resize = None;
                }
                if self
                    .pending_redraw_id
                    .as_deref()
                    .is_some_and(|id| envelope.request_id.as_deref() == Some(id))
                {
                    self.pending_redraw_id = None;
                    self.restoring = false;
                }
                timeout(COMMAND_TIMEOUT, tty.write_all(b"\x07")).await??;
            }
            Some(Body::Error(error)) => return Err(ProtocolFault::from_wire(&error).into()),
            Some(Body::TerminalExited(_) | Body::Detach(_)) => {
                return self.final_status(&envelope);
            }
            Some(Body::WorkspaceClientsDisconnected(_)) => {}
            _ => bail!("unsupported daemon event"),
        }
        Ok(None)
    }

    async fn render(&mut self, tty: &Tty, render: RenderFrame) -> Result<FrameApplied> {
        let header = render.header;
        ensure!(
            header.host_id == self.connection.session().host_id
                && header.server_epoch == self.connection.session().server_epoch
                && header.client_id == self.route.client_id
                && header.view_revision == self.route.view_revision,
            "render frame targets a different connection or view"
        );
        match (self.applied, header.base_frame_id) {
            (None, None) => {}
            (Some((generation, frame_id)), Some(base)) => {
                ensure!(
                    generation == header.render_generation && frame_id == base,
                    "render base mismatch"
                );
            }
            (Some((generation, frame_id)), None) => {
                ensure!(
                    header.render_generation > generation && header.frame_id > frame_id,
                    "stale full render"
                );
            }
            _ => bail!("render stream requires a full redraw"),
        }

        if !self.restoring || header.base_frame_id.is_none() {
            let framed = if let Some(kg) = &mut self.kitty_graphics {
                kg.render_frame(
                    &render.ansi,
                    &self.current_pane,
                    &header.image_placements,
                    header.base_frame_id.is_none(),
                )
            } else {
                wrap_synchronized_frame(&render.ansi)
            };
            timeout(COMMAND_TIMEOUT, tty.write_all(&framed)).await??;
            if let Some(dnd) = &mut self.kitty_dnd
                && let Some(bytes) = dnd.sync_accept_mimes(&header.dnd_accept_mimes)
            {
                timeout(COMMAND_TIMEOUT, tty.write_all(&bytes)).await??;
            }
            let mode_bytes = self.terminal_modes.sync(&header);
            tty.set_kitty_keyboard_active(self.terminal_modes.outer_kitty_flags != 0);
            tty.set_focus_events_active(self.terminal_modes.focus_events);
            tty.set_pointer_shape_active(self.terminal_modes.pointer_shape.is_some());
            if !mode_bytes.is_empty() {
                timeout(COMMAND_TIMEOUT, tty.write_all(&mode_bytes)).await??;
            }
            self.restoring = false;
            self.pending_redraw_id = None;
        }
        self.applied = Some((header.render_generation, header.frame_id));
        Ok(FrameApplied {
            render_generation: header.render_generation,
            frame_id: header.frame_id,
        })
    }

    fn view_changed(&mut self, tty: &Tty, view: ViewChanged) -> Result<Vec<u8>> {
        let route = view.route_token.context("view update has no input route")?;
        ensure!(
            route.view_revision == view.view_revision,
            "inconsistent view revision"
        );
        if route == self.route {
            return Ok(Vec::new());
        }
        ensure!(
            route.client_id == self.route.client_id
                && route.connection_generation == self.route.connection_generation
                && route.writer_lease_generation > 0
                && Uuid::parse_str(&route.terminal_id).is_ok()
                && self.route.view_revision.checked_add(1) == Some(route.view_revision),
            "view update targets a different or retired route"
        );
        let pending = self.pending_resize.take();
        self.viewport = match view.viewport {
            Some(viewport) => {
                Viewport::new(u16::try_from(viewport.cols)?, u16::try_from(viewport.rows)?)?
            }
            None => pending.context("view update has no viewport")?.viewport,
        };
        self.drain_retired_input(tty)?;
        if let Some(selection) = &view.selection {
            self.current_pane.clone_from(&selection.pane_id);
        }
        let mut clear_bytes = Vec::new();
        if let Some(kg) = &mut self.kitty_graphics {
            clear_bytes.extend_from_slice(kg.clear_all());
        }
        if let Some(dnd) = &mut self.kitty_dnd {
            clear_bytes.extend_from_slice(dnd.clear());
        }
        clear_bytes.extend_from_slice(&self.terminal_modes.clear_for_view_change());
        tty.set_kitty_keyboard_active(self.terminal_modes.outer_kitty_flags != 0);
        tty.set_focus_events_active(false);
        tty.set_pointer_shape_active(false);
        if let (Some((recorder, target)), Some(selection)) = (&self.saved_view, &view.selection) {
            recorder.record(
                target.clone(),
                &self.connection.session().host_id,
                selection,
            );
        }
        self.route = route;
        self.applied = None;
        Ok(clear_bytes)
    }

    fn drain_retired_input(&mut self, tty: &Tty) -> Result<()> {
        self.keys.retire();
        let mut bytes = [0; INPUT_CHUNK];
        for _ in 0..8 {
            match tty.try_read(&mut bytes) {
                Ok(0) => return Ok(()),
                Ok(count) => {
                    self.keys.feed(&bytes[..count], false)?;
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => return Ok(()),
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
        bail!("TTY input did not drain during route change")
    }

    pub(super) async fn send(&mut self, body: Body) -> Result<String> {
        Ok(timeout(COMMAND_TIMEOUT, self.connection.send_request(body)).await??)
    }

    pub(super) async fn detach(&mut self) -> Result<u32> {
        self.send(Body::Detach(Detach {})).await?;
        Ok(0)
    }
}

pub(super) fn peer_disconnected(error: &std::io::Error) -> bool {
    #[cfg(windows)]
    {
        // Compio's IOCP driver reports closed named-pipe writes as zero bytes.
        // Recovery still requires a final event from the daemon.
        if error.kind() == ErrorKind::WriteZero
            || error.raw_os_error().map(|code| code as u32)
                == Some(windows_sys::Win32::Foundation::ERROR_PIPE_NOT_CONNECTED)
        {
            return true;
        }
    }
    matches!(
        error.kind(),
        ErrorKind::BrokenPipe
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::NotConnected
    )
}

#[cfg(unix)]
struct SigwinchWatcher {
    read_fd: compio::runtime::fd::PollFd<std::os::fd::OwnedFd>,
    _write_fd: std::os::fd::OwnedFd,
    previous: nix::sys::signal::SigAction,
}

#[cfg(unix)]
static SIGWINCH_WRITE_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[cfg(unix)]
extern "C" fn handle_sigwinch(_: nix::libc::c_int) {
    let fd = SIGWINCH_WRITE_FD.load(std::sync::atomic::Ordering::Relaxed);
    if fd >= 0 {
        let byte = 1u8;
        let _ = unsafe { nix::libc::write(fd, (&byte as *const u8).cast(), 1) };
    }
}

#[cfg(unix)]
impl SigwinchWatcher {
    fn new() -> std::io::Result<Self> {
        use std::os::fd::AsRawFd as _;

        use nix::fcntl::{FcntlArg, FdFlag, OFlag, fcntl};
        use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
        use nix::unistd::pipe;

        let (read_fd, write_fd) = pipe().map_err(std::io::Error::from)?;
        for fd in [&read_fd, &write_fd] {
            fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).map_err(std::io::Error::from)?;
            let flags = OFlag::from_bits_truncate(
                fcntl(fd, FcntlArg::F_GETFL).map_err(std::io::Error::from)?,
            );
            fcntl(fd, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))
                .map_err(std::io::Error::from)?;
        }
        let poll_fd = compio::runtime::fd::PollFd::new(read_fd)?;
        let raw_write = write_fd.as_raw_fd();
        SIGWINCH_WRITE_FD.store(raw_write, std::sync::atomic::Ordering::Release);
        let action = SigAction::new(
            SigHandler::Handler(handle_sigwinch),
            SaFlags::SA_RESTART,
            SigSet::empty(),
        );
        let previous = match unsafe { sigaction(Signal::SIGWINCH, &action) } {
            Ok(previous) => previous,
            Err(error) => {
                SIGWINCH_WRITE_FD.store(-1, std::sync::atomic::Ordering::Release);
                return Err(std::io::Error::from(error));
            }
        };
        Ok(Self {
            read_fd: poll_fd,
            _write_fd: write_fd,
            previous,
        })
    }

    async fn wait(&mut self) -> std::io::Result<()> {
        use std::os::fd::AsRawFd as _;

        self.read_fd.read_ready().await?;
        let raw_read = self.read_fd.as_raw_fd();
        let mut buf = [0u8; 64];
        loop {
            let count = unsafe { nix::libc::read(raw_read, buf.as_mut_ptr().cast(), buf.len()) };
            if count > 0 {
                continue;
            }
            if count < 0 && std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        Ok(())
    }
}

#[cfg(unix)]
impl Drop for SigwinchWatcher {
    fn drop(&mut self) {
        use nix::sys::signal::{Signal, sigaction};

        SIGWINCH_WRITE_FD.store(-1, std::sync::atomic::Ordering::Release);
        let _ = unsafe { sigaction(Signal::SIGWINCH, &self.previous) };
    }
}

pub(super) async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline).await,
        None => pending().await,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn sigwinch_watcher_stays_silent_when_idle_and_wakes_on_signal() {
        let runtime = compio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let mut watcher = SigwinchWatcher::new().unwrap();
            assert!(
                timeout(Duration::from_millis(80), watcher.wait())
                    .await
                    .is_err()
            );
            let start = Instant::now();
            nix::sys::signal::raise(nix::sys::signal::Signal::SIGWINCH).unwrap();
            timeout(Duration::from_secs(2), watcher.wait())
                .await
                .expect("SIGWINCH wait timed out")
                .expect("SIGWINCH wait failed");
            assert!(start.elapsed() < Duration::from_millis(500));
        });
    }
}
