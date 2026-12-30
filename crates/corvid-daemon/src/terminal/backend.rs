use std::path::Path;
use std::sync::Arc;

use super::screen::ScreenSnapshot;
use anyhow::{Context as _, Result, ensure};
use corvid_core::Viewport;
use corvid_protocol::wire::{TerminalHistory, WheelEncoding};
use portable_pty::{CommandBuilder, ExitStatus};
use uuid::Uuid;

use super::host::{Client, HostConfig, Operation};
use super::session::{ReadState, TerminalSession};
use corvid_vt::input::WriteFailure;

pub(super) enum Backend {
    Local(Box<TerminalSession>),
    Hosted(Box<Client>),
}

pub(super) struct Tick {
    pub(super) title: String,
    pub(super) program_status: Option<corvid_protocol::wire::ProgramStatus>,
    pub(super) program_status_transitions: Vec<Option<corvid_protocol::wire::ProgramStatus>>,
    pub(super) reported_directory: Option<corvid_protocol::wire::ReportedDirectory>,
    pub(super) execution_context: Option<corvid_protocol::wire::ExecutionContext>,
    pub(super) user_vars: Vec<corvid_protocol::wire::UserVar>,
    pub(super) output: bool,
    pub(super) exit: Option<ExitStatus>,
    pub(super) failure: Option<WriteFailure>,
    pub(super) clipboard: Option<String>,
    pub(super) notifications: Vec<corvid_protocol::wire::TerminalNotification>,
    pub(super) dnd_requests: Vec<corvid_protocol::wire::TerminalDndRequest>,
    pub(super) program_resume_events: Vec<corvid_vt::ProgramResumeEvent>,
}

impl Backend {
    pub(super) fn start(
        host: Option<&HostConfig>,
        id: Uuid,
        command: CommandBuilder,
        viewport: Viewport,
        cold_seed: Option<crate::sync::cold_snapshots::ColdSnapshotSeed>,
    ) -> Result<Self> {
        if let Some(host) = host {
            return Ok(Self::Hosted(Box::new(Client::start(
                host,
                id,
                command,
                viewport,
                cold_seed.as_ref(),
            )?)));
        }
        Ok(Self::Local(Box::new(
            TerminalSession::start_with_cold_snapshot(command, viewport, cold_seed)?,
        )))
    }

    pub(super) fn recover(
        host: Option<&HostConfig>,
        root: &Path,
        saved: &super::RetainedTerminal,
    ) -> Result<Self> {
        let host_id = saved.host_id.unwrap_or(saved.id);
        #[cfg_attr(windows, allow(unused_mut))]
        let mut client = Client::connect_at(root, host_id, saved.id, false)?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if client.host_outdated()
            && client.supports_live_migrate()
            && let Some(config) = host
            && let Ok(migrated) = client.migrate_to(config, saved.id)
        {
            client = migrated;
        }
        #[cfg(windows)]
        let _ = host;
        Ok(Self::Hosted(Box::new(client)))
    }

    pub(super) fn next_local_compression_deadline(&self) -> Option<std::time::Instant> {
        match self {
            Self::Local(session) => session.screen.next_compression_deadline(),
            Self::Hosted(_) => None,
        }
    }

    pub(super) fn compress_local_if_idle(&mut self) {
        if let Self::Local(session) = self {
            session.screen.compress_idle(std::time::Instant::now());
        }
    }

    pub(super) fn has_pending_local_input(&self) -> bool {
        match self {
            Self::Local(session) => !session.input.is_idle(),
            Self::Hosted(_) => false,
        }
    }

    pub(super) fn local_render_held(&mut self) -> bool {
        match self {
            Self::Local(session) => session.screen.is_render_held(std::time::Instant::now()),
            Self::Hosted(_) => false,
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn event_raw_fd(&self) -> Option<std::os::fd::RawFd> {
        match self {
            Self::Local(session) => session.pty_raw_fd(),
            Self::Hosted(client) => client.notify_raw_fd(),
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn drain_event(&mut self) -> bool {
        match self {
            Self::Local(_) => true,
            Self::Hosted(client) => client.drain_notify(),
        }
    }

    pub(super) fn poll(&mut self, clipboard_enabled: bool, clipboard_reset: bool) -> Result<Tick> {
        match self {
            Self::Local(session) => {
                session
                    .screen
                    .configure_clipboard(clipboard_enabled, clipboard_reset);
                let (state, output) = session.read_output()?;
                let exit = if matches!(state, ReadState::BudgetUsed) {
                    None
                } else {
                    session.try_wait()?
                };
                let eof = matches!(state, ReadState::Eof);
                if exit.is_some() {
                    session.screen.expire_program_status();
                }
                let failure = if exit.is_some() {
                    session.input.interrupted_paste()
                } else if eof {
                    None
                } else {
                    session.flush_input().err()
                };
                let mut program_status_transitions = Vec::new();
                let mut notifications = Vec::new();
                let mut program_resume_events = Vec::new();
                for event in session.screen.take_vt_events() {
                    match event {
                        corvid_vt::VtEvent::ProgramStatusChanged(status) => {
                            program_status_transitions.push(status);
                        }
                        corvid_vt::VtEvent::Notification(notification) => {
                            notifications.push(notification);
                        }
                        corvid_vt::VtEvent::ProgramResume(resume) => {
                            program_resume_events.push(resume);
                        }
                    }
                }
                Ok(Tick {
                    title: session.screen.title().to_owned(),
                    program_status: session.screen.program_status(),
                    program_status_transitions,
                    reported_directory: session.screen.reported_directory(),
                    execution_context: session.screen.execution_context(),
                    user_vars: session.screen.user_vars(),
                    output,
                    exit,
                    failure,
                    clipboard: session.screen.take_clipboard(),
                    notifications,
                    dnd_requests: session.screen.take_dnd_requests(),
                    program_resume_events,
                })
            }
            Self::Hosted(client) => {
                let response = client.poll(clipboard_enabled, clipboard_reset)?;
                ensure!(!response.rejected, "terminal host poll failed");
                let exit = response.status();
                let failure = response.write_failure();
                let program_status_transitions = response
                    .program_status_transitions
                    .into_iter()
                    .map(|transition| transition.status)
                    .collect();
                let program_resume_events = response
                    .program_resume_events
                    .into_iter()
                    .filter_map(super::host::ProgramResumeEventWire::into_vt)
                    .collect();
                Ok(Tick {
                    title: response.title.clone(),
                    program_status: response.program_status,
                    program_status_transitions,
                    reported_directory: response.reported_directory,
                    execution_context: response.execution_context,
                    user_vars: response.user_vars,
                    output: response.changed,
                    exit,
                    failure,
                    clipboard: response.clipboard,
                    notifications: response.notifications,
                    dnd_requests: response.dnd_requests,
                    program_resume_events,
                })
            }
        }
    }

    pub(super) fn paste_pending(&self) -> bool {
        match self {
            Self::Local(session) => session.input.paste_pending(),
            Self::Hosted(client) => client.paste_pending,
        }
    }

    pub(super) fn keys(&mut self, bytes: Vec<u8>) -> bool {
        match self {
            Self::Local(session) => session.input.user(bytes),
            Self::Hosted(client) => client
                .command(Operation::Keys, bytes)
                .is_ok_and(|reply| !reply.rejected),
        }
    }

    pub(super) fn paste(&mut self, bytes: Vec<u8>) -> bool {
        match self {
            Self::Local(session) => session.input.paste(bytes, session.screen.bracketed_paste()),
            Self::Hosted(client) => client
                .command(Operation::Paste, bytes)
                .is_ok_and(|reply| !reply.rejected),
        }
    }

    pub(super) fn fence(&mut self) -> Result<()> {
        match self {
            Self::Local(session) => session.fence_input(),
            Self::Hosted(client) => {
                ensure!(
                    !client.command(Operation::Fence, Vec::new())?.rejected,
                    "terminal input could not be fenced"
                );
                Ok(())
            }
        }
    }

    pub(super) fn resize(&mut self, viewport: Viewport) -> Result<()> {
        self.resize_with_cell_size(viewport, 0, 0)
    }

    pub(super) fn resize_with_cell_size(
        &mut self,
        viewport: Viewport,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Result<()> {
        match self {
            Self::Local(session) => {
                session.resize_with_cell_size(viewport, cell_width_px, cell_height_px)
            }
            Self::Hosted(client) => {
                client.resize_with_cell_size(viewport, cell_width_px, cell_height_px, false)
            }
        }
    }

    pub(super) fn set_kitty_graphics_policy(
        &mut self,
        policy: corvid_vt::KittyGraphicsPolicy,
    ) -> Result<()> {
        match self {
            Self::Local(session) => session.screen.set_kitty_graphics_policy(policy),
            Self::Hosted(client) => client.set_kitty_graphics_policy(policy),
        }
    }

    pub(super) fn encode_image_png(
        &mut self,
        image_id: u32,
    ) -> Result<Option<corvid_vt::EncodedTerminalImage>> {
        match self {
            Self::Local(session) => session.screen.encode_image_png(image_id),
            Self::Hosted(client) => client.encode_image_png(image_id),
        }
    }

    pub(super) fn tick_kitty_animations(&mut self, now_ms: u64) -> Result<Option<u64>> {
        match self {
            Self::Local(session) => session.screen.tick_kitty_animations(now_ms),
            Self::Hosted(client) => client.tick_kitty_animations(now_ms),
        }
    }

    pub(super) fn resize_active_with_cell_size(
        &mut self,
        viewport: Viewport,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Result<()> {
        match self {
            Self::Local(session) => {
                session.complete_input_write()?;
                session.resize_with_cell_size(viewport, cell_width_px, cell_height_px)?;
                session.input.fence();
                Ok(())
            }
            Self::Hosted(client) => {
                client.resize_with_cell_size(viewport, cell_width_px, cell_height_px, true)
            }
        }
    }

    pub(super) fn preview(&mut self) -> Result<(Viewport, Vec<u8>, Vec<u32>)> {
        match self {
            Self::Local(session) => {
                let viewport = session.screen.viewport();
                let snapshot = session.screen.snapshot()?;
                let wrapped = sanitize_wrapped_rows(snapshot.wrapped_rows(), viewport.rows.get());
                Ok((
                    viewport,
                    session.screen.redraw(viewport)?.into_bytes(),
                    wrapped,
                ))
            }
            Self::Hosted(client) => {
                let (viewport, bytes, wrapped) = client.preview()?;
                Ok((
                    viewport,
                    bytes,
                    sanitize_wrapped_rows(wrapped, viewport.rows.get()),
                ))
            }
        }
    }

    pub(super) fn preview_snapshot(&mut self) -> Result<(Viewport, Arc<ScreenSnapshot>)> {
        match self {
            Self::Local(session) => {
                let viewport = session.screen.viewport();
                Ok((viewport, Arc::new(session.screen.snapshot()?)))
            }
            Self::Hosted(client) => {
                let (viewport, bytes, wrapped) = client.preview()?;
                let mut snapshot = ScreenSnapshot::from_ansi(viewport, &bytes, None);
                snapshot.set_wrapped_rows(&sanitize_wrapped_rows(wrapped, viewport.rows.get()));
                Ok((viewport, Arc::new(snapshot)))
            }
        }
    }

    pub(super) fn history(&mut self, shell_only: bool) -> Result<TerminalHistory> {
        match self {
            Self::Local(session) => session.history(shell_only),
            Self::Hosted(client) => client.history(shell_only),
        }
    }

    pub(super) fn render(
        &mut self,
        previous: Option<&Option<Box<ScreenSnapshot>>>,
        outer: Viewport,
        footer: Option<(u16, &str)>,
    ) -> Result<(String, Option<Box<ScreenSnapshot>>)> {
        match self {
            Self::Local(session) => {
                let previous = previous.and_then(Option::as_deref);
                let ansi = session.screen.render(previous, outer, footer)?;
                Ok((ansi, Some(Box::new(session.screen.snapshot()?))))
            }
            Self::Hosted(client) => Ok((client.render(previous.is_some(), outer, footer)?, None)),
        }
    }

    pub(super) fn rendered_wheel_encoding(&self) -> WheelEncoding {
        match self {
            Self::Local(session) => session.screen.wheel_encoding(),
            Self::Hosted(client) => client.rendered_meta.wheel_encoding,
        }
    }

    pub(super) fn rendered_meta(&self) -> corvid_protocol::TerminalFrameMeta {
        match self {
            Self::Local(session) => session.screen.frame_meta(),
            Self::Hosted(client) => client.rendered_meta.clone(),
        }
    }

    pub(super) fn rendered_wrapped_rows(&self) -> Vec<u32> {
        match self {
            Self::Local(session) => session
                .screen
                .snapshot()
                .map(|snapshot| snapshot.wrapped_rows())
                .unwrap_or_default(),
            Self::Hosted(client) => client.rendered_wrapped_rows.clone(),
        }
    }

    pub(super) fn set_colors(
        &mut self,
        colors: corvid_protocol::wire::TerminalColors,
    ) -> Result<()> {
        match self {
            Self::Local(session) => session.set_colors(&colors),
            Self::Hosted(client) => client.set_colors(colors),
        }
    }

    pub(super) fn export_cold_snapshot(
        &mut self,
        host_root: Option<&Path>,
        include_kitty_images: bool,
        max_compressed_bytes: u64,
    ) -> Result<crate::sync::cold_snapshots::ExportedColdSnapshot> {
        match self {
            Self::Local(session) => crate::sync::cold_snapshots::compress_cold_snapshot(
                &session.screen,
                include_kitty_images,
                max_compressed_bytes,
            ),
            Self::Hosted(client) => {
                let root = host_root.context("missing terminal host root")?;
                client.export_cold_snapshot(root, include_kitty_images, max_compressed_bytes)
            }
        }
    }

    pub(super) fn retain(&mut self, retain: bool) -> Result<bool> {
        let Self::Hosted(client) = self else {
            return Ok(false);
        };
        let operation = if retain {
            Operation::Retain
        } else {
            Operation::CancelRetain
        };
        let response = client.command(operation, Vec::new())?;
        ensure!(
            !response.rejected,
            "terminal host could not prepare handoff"
        );
        Ok(response.exit_code.is_none())
    }

    pub(super) fn is_retained(&self) -> bool {
        matches!(self, Self::Hosted(client) if client.retained)
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(super) fn pid(&self) -> Option<u32> {
        match self {
            Self::Local(session) => session.pid(),
            Self::Hosted(client) => client.pid,
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(super) fn expected_parent_pid(&self) -> Option<u32> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            match self {
                Self::Local(_) => Some(std::process::id()),
                Self::Hosted(client) => client.host_pid,
            }
        }
        #[cfg(windows)]
        {
            let _ = self;
            None
        }
    }

    pub(super) fn host_id(&self) -> Option<Uuid> {
        match self {
            Self::Local(_) => None,
            Self::Hosted(client) => Some(client.host_id),
        }
    }

    pub(super) fn host_version(&self) -> Option<String> {
        match self {
            Self::Local(_) => Some(env!("CARGO_PKG_VERSION").to_owned()),
            Self::Hosted(client) => Some(client.host_version.clone()),
        }
    }

    pub(super) fn host_outdated(&self) -> bool {
        match self {
            Self::Local(_) => false,
            Self::Hosted(client) => client.host_outdated(),
        }
    }

    pub(super) fn stop(&mut self) -> Option<ExitStatus> {
        match self {
            Self::Local(session) => session.stop(),
            Self::Hosted(client) => client.command(Operation::Stop, Vec::new()).ok()?.status(),
        }
    }
}

pub(super) fn sanitize_wrapped_rows(rows: Vec<u32>, row_limit: u16) -> Vec<u32> {
    let limit = u32::from(row_limit);
    let mut sanitized = Vec::with_capacity(
        rows.len()
            .min(corvid_protocol::TERMINAL_RENDER_MAX_WRAPPED_ROWS),
    );
    let mut previous: Option<u32> = None;
    for row in rows {
        if row >= limit || previous.is_some_and(|prev| row <= prev) {
            continue;
        }
        sanitized.push(row);
        previous = Some(row);
        if sanitized.len() == corvid_protocol::TERMINAL_RENDER_MAX_WRAPPED_ROWS {
            break;
        }
    }
    sanitized
}

#[cfg(test)]
mod tests {
    use super::sanitize_wrapped_rows;

    #[test]
    fn sanitize_wrapped_rows_enforces_order_bounds_and_limit() {
        assert_eq!(sanitize_wrapped_rows(vec![0, 2, 4], 5), vec![0, 2, 4]);
        assert_eq!(
            sanitize_wrapped_rows(vec![1, 1, 0, 3, 2, 5, 6], 5),
            vec![1, 3]
        );
        let over_limit: Vec<u32> =
            (0..=(corvid_protocol::TERMINAL_RENDER_MAX_WRAPPED_ROWS as u32 + 10)).collect();
        let sanitized = sanitize_wrapped_rows(over_limit, u16::MAX);
        assert_eq!(
            sanitized.len(),
            corvid_protocol::TERMINAL_RENDER_MAX_WRAPPED_ROWS
        );
        assert_eq!(sanitized.first().copied(), Some(0));
        assert_eq!(
            sanitized.last().copied(),
            Some((corvid_protocol::TERMINAL_RENDER_MAX_WRAPPED_ROWS - 1) as u32)
        );
    }
}
