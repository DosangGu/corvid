use std::path::Path;
use std::sync::Arc;

use super::screen::ScreenSnapshot;
use anyhow::{Result, ensure};
use corvid_core::Viewport;
use corvid_protocol::wire::{TerminalHistory, WheelEncoding};
use portable_pty::{CommandBuilder, ExitStatus};
use uuid::Uuid;

use super::host::{Client, HostConfig, Operation};
use super::input::WriteFailure;
use super::session::{ReadState, TerminalSession};

pub(super) enum Backend {
    Local(Box<TerminalSession>),
    Hosted(Client),
}

pub(super) struct Tick {
    pub(super) title: String,
    pub(super) program_status: Option<corvid_protocol::wire::ProgramStatus>,
    pub(super) reported_directory: Option<corvid_protocol::wire::ReportedDirectory>,
    pub(super) execution_context: Option<corvid_protocol::wire::ExecutionContext>,
    pub(super) user_vars: Vec<corvid_protocol::wire::UserVar>,
    pub(super) output: bool,
    pub(super) exit: Option<ExitStatus>,
    pub(super) failure: Option<WriteFailure>,
    pub(super) clipboard: Option<String>,
    pub(super) notifications: Vec<corvid_protocol::wire::TerminalNotification>,
}

impl Backend {
    pub(super) fn start(
        host: Option<&HostConfig>,
        id: Uuid,
        command: CommandBuilder,
        viewport: Viewport,
    ) -> Result<Self> {
        if let Some(host) = host {
            return Ok(Self::Hosted(Client::start(host, id, command, viewport)?));
        }
        Ok(Self::Local(Box::new(TerminalSession::start(
            command, viewport,
        )?)))
    }

    pub(super) fn recover(root: &Path, id: Uuid) -> Result<Self> {
        Ok(Self::Hosted(Client::connect(root, id, false)?))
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
                Ok(Tick {
                    title: session.screen.title().to_owned(),
                    program_status: session.screen.program_status(),
                    reported_directory: session.screen.reported_directory(),
                    execution_context: session.screen.execution_context(),
                    user_vars: session.screen.user_vars(),
                    output,
                    exit,
                    failure,
                    clipboard: session.screen.take_clipboard(),
                    notifications: session.screen.take_notifications(),
                })
            }
            Self::Hosted(client) => {
                let response = client.poll(clipboard_enabled, clipboard_reset)?;
                ensure!(!response.rejected, "terminal host poll failed");
                let exit = response.status();
                let failure = response.write_failure();
                Ok(Tick {
                    title: response.title.clone(),
                    program_status: response.program_status,
                    reported_directory: response.reported_directory,
                    execution_context: response.execution_context,
                    user_vars: response.user_vars,
                    output: response.changed,
                    exit,
                    failure,
                    clipboard: response.clipboard,
                    notifications: response.notifications,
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
                client.resize_with_cell_size(viewport, cell_width_px, cell_height_px)
            }
        }
    }

    pub(super) fn set_kitty_graphics_enabled(&mut self, enabled: bool) -> Result<()> {
        match self {
            Self::Local(session) => session.screen.set_kitty_graphics_enabled(enabled),
            Self::Hosted(client) => client.set_kitty_graphics_enabled(enabled),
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

    pub(super) fn resize_active(&mut self, viewport: Viewport) -> Result<()> {
        if let Self::Local(session) = self {
            session.complete_input_write()?;
            session.resize(viewport)?;
            session.input.fence();
            return Ok(());
        }
        self.resize(viewport)
    }

    pub(super) fn preview(&mut self) -> Result<(Viewport, Vec<u8>)> {
        match self {
            Self::Local(session) => {
                let viewport = session.screen.viewport();
                Ok((viewport, session.screen.redraw(viewport)?.into_bytes()))
            }
            Self::Hosted(client) => client.preview(),
        }
    }

    pub(super) fn preview_snapshot(&mut self) -> Result<(Viewport, Arc<ScreenSnapshot>)> {
        match self {
            Self::Local(session) => {
                let viewport = session.screen.viewport();
                Ok((viewport, Arc::new(session.screen.snapshot()?)))
            }
            Self::Hosted(client) => {
                let (viewport, bytes) = client.preview()?;
                Ok((
                    viewport,
                    Arc::new(ScreenSnapshot::from_ansi(viewport, &bytes, None)),
                ))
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

    pub(super) fn rendered_alternate_screen(&self) -> Option<bool> {
        match self {
            Self::Local(session) => Some(session.screen.alternate_screen()),
            Self::Hosted(client) => client.rendered_alternate_screen,
        }
    }

    pub(super) fn rendered_wheel_encoding(&self) -> WheelEncoding {
        match self {
            Self::Local(session) => session.screen.wheel_encoding(),
            Self::Hosted(client) => client.rendered_wheel_encoding,
        }
    }

    pub(super) fn rendered_mouse_tracking(&self) -> corvid_protocol::wire::MouseTrackingMode {
        match self {
            Self::Local(session) => session.screen.mouse_tracking(),
            Self::Hosted(client) => client.rendered_mouse_tracking,
        }
    }

    pub(super) fn rendered_terminal_colors(&self) -> Option<corvid_protocol::wire::TerminalColors> {
        match self {
            Self::Local(session) => session.screen.effective_colors(),
            Self::Hosted(client) => client.rendered_terminal_colors.clone(),
        }
    }

    pub(super) fn rendered_pointer_shape(&self) -> Option<corvid_protocol::wire::PointerShape> {
        match self {
            Self::Local(session) => session.screen.pointer_shape(),
            Self::Hosted(client) => client.rendered_pointer_shape,
        }
    }

    pub(super) fn rendered_kitty_keyboard_flags(&self) -> u32 {
        match self {
            Self::Local(session) => session.screen.kitty_keyboard_flags(),
            Self::Hosted(client) => client.rendered_kitty_keyboard_flags,
        }
    }

    pub(super) fn rendered_focus_events(&self) -> bool {
        match self {
            Self::Local(session) => session.screen.focus_events(),
            Self::Hosted(client) => client.rendered_focus_events,
        }
    }

    pub(super) fn rendered_image_placements(
        &self,
    ) -> Vec<corvid_protocol::wire::TerminalImagePlacement> {
        match self {
            Self::Local(session) => session.screen.image_placements().unwrap_or_default(),
            Self::Hosted(client) => client.rendered_image_placements.clone(),
        }
    }

    pub(super) fn set_colors(
        &mut self,
        colors: corvid_protocol::wire::TerminalColors,
    ) -> Result<()> {
        match self {
            Self::Local(session) => session.screen.set_colors(&colors),
            Self::Hosted(client) => client.set_colors(colors),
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

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn pid(&self) -> Option<u32> {
        match self {
            Self::Local(session) => session.pid(),
            Self::Hosted(client) => client.pid,
        }
    }

    pub(super) fn status(&mut self) -> Result<Option<ExitStatus>> {
        match self {
            Self::Local(session) => Ok(session.try_wait()?),
            Self::Hosted(client) => Ok(client.command(Operation::Poll, Vec::new())?.status()),
        }
    }

    #[cfg(windows)]
    pub(super) fn process_key(&self) -> Option<crate::native_process::ProcessKey> {
        match self {
            Self::Local(session) => session.process_key(),
            Self::Hosted(client) => client.process_key,
        }
    }

    pub(super) fn stop(&mut self) -> Option<ExitStatus> {
        match self {
            Self::Local(session) => session.stop(),
            Self::Hosted(client) => client.command(Operation::Stop, Vec::new()).ok()?.status(),
        }
    }
}
