//! Virtual terminal wrapper over `libghostty-vt` plus residual OSC/CSI sidecars.
//!
//! Corvid treats terminal OSC parsing as a native-only responsibility: all
//! framing, bounding, sanitization, and cryptographic checks execute inside
//! `corvid-vt` and `corvid-daemon`. Plugins never receive raw PTY byte streams
//! or per-PTY authentication secrets (`OSC7577_TOKEN`).
//!
//! Four-tier OSC trust model:
//! - **Tier 0 (Display-only)**: titles (`OSC 0/2`), palette/colors (`OSC 4/10-12/21`),
//!   hyperlinks (`OSC 8`). Untrusted text; no side effects or persistence.
//! - **Tier 1 (Observation & hints)**: `OSC 7`/`9;9` CWD, `OSC 9;4` progress fallback,
//!   `OSC 9`/`777`/`99` notifications, `OSC 133`/`633` shell markers, `OSC 1337;SetUserVar`,
//!   `OSC 3008` execution context, and `OSC 7501` program status.
//! - **Tier 2 (Writer-gated host mediation)**: `OSC 52` clipboard writes (write-only,
//!   64 KiB cap) and `OSC 72` Kitty drag-and-drop scoped to the active writer route.
//! - **Tier 3 (Token-authenticated control)**: `OSC 7577` program resume reports verified
//!   with per-PTY `OSC7577_TOKEN` + SHA-256 MAC + monotonic timestamp; survives `RIS`.

use anyhow::Result;
use corvid_core::Viewport;
use corvid_protocol::wire::{TerminalHistory, WheelEncoding};
#[cfg(test)]
use corvid_protocol::{TERMINAL_HISTORY_MAX_BYTES, TERMINAL_HISTORY_MAX_ROWS};

mod ghostty;
pub mod input;
pub mod mouse;
mod sgr;
pub mod shell;
mod snapshot;

pub use corvid_protocol::ansi_screen::Width as CellWidth;
pub use ghostty::{ColdSnapshotExport, GhosttyHandoffMeta};
pub use sgr::NormalizerHandoff;
pub use sgr::colors::{ColorSnapshot, ColorStackHandoff, MAX_COLOR_STACK_DEPTH};
pub use sgr::program_resume::{
    MAX_PROGRAM_RESUME_ARGV, PROGRAM_RESUME_TOKEN_ENV, ProgramResumeEvent, ProgramResumeHandoff,
    ProgramResumeRecord, format_program_resume_osc,
    is_absolute_path as is_program_resume_absolute_path, valid_program_resume_argv0,
    valid_program_resume_token,
};
pub use snapshot::ScreenSnapshot;

/// Serializable engine and sidecar metadata transferred during `live_migrate.v1` handoff.
#[derive(Clone, Debug, PartialEq)]
pub struct TerminalHandoff {
    pub engine: GhosttyHandoffMeta,
    pub sidecar: NormalizerHandoff,
}

const MAX_REPLY_BYTES: usize = 32 * 1024;
const DEVICE_ATTRIBUTES: &str = "\x1b[?6c";
pub const GHOSTTY_COMPAT_VERSION: &str = corvid_ghostty_vt::GHOSTTY_VERSION;

/// Policy governing Kitty graphics decoding and file-transfer permissions for a PTY.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KittyGraphicsPolicy {
    pub enabled: bool,
    pub allow_file_transfer: bool,
}

impl KittyGraphicsPolicy {
    pub const fn disabled() -> Self {
        Self {
            enabled: false,
            allow_file_transfer: false,
        }
    }

    pub const fn local() -> Self {
        Self {
            enabled: true,
            allow_file_transfer: true,
        }
    }

    pub const fn remote() -> Self {
        Self {
            enabled: true,
            allow_file_transfer: false,
        }
    }
}

/// Bounded PNG-encoded Kitty graphics image ready for wire transmission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedTerminalImage {
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    pub png_bytes: Vec<u8>,
}

/// Normalized single-pass VT observation events emitted between poll ticks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VtEvent {
    ProgramStatusChanged(Option<corvid_protocol::wire::ProgramStatus>),
    Notification(corvid_protocol::wire::TerminalNotification),
    ProgramResume(ProgramResumeEvent),
}

/// Per-PTY terminal screen owning the `libghostty-vt` instance and residual sidecars.
pub struct TerminalScreen {
    engine: ghostty::Ghostty,
    sgr: sgr::Normalizer,
    color_stack: sgr::colors::ColorStack,
    base_kitty_graphics_policy: KittyGraphicsPolicy,
    local_hostname: Option<String>,
}

impl TerminalScreen {
    pub fn new(viewport: Viewport) -> Result<Self> {
        Ok(Self {
            engine: ghostty::Ghostty::new(viewport)?,
            sgr: sgr::Normalizer::default(),
            color_stack: sgr::colors::ColorStack::default(),
            base_kitty_graphics_policy: KittyGraphicsPolicy::disabled(),
            local_hostname: None,
        })
    }

    /// Exports the terminal snapshot and sidecar state for live daemon handoff.
    pub fn export_handoff(
        &self,
        snapshot_writer: &mut dyn std::io::Write,
    ) -> Result<TerminalHandoff> {
        let mut engine = self.engine.export_snapshot(snapshot_writer)?;
        engine.kitty_graphics_policy = self.base_kitty_graphics_policy;
        let mut sidecar = self.sgr.export_handoff();
        sidecar.program_status = self.engine.program_status();
        sidecar.program_resume = self.engine.export_program_resume_handoff();
        sidecar.color_stack = self.color_stack.export_handoff();
        Ok(TerminalHandoff { engine, sidecar })
    }

    /// Reconstructs a live terminal screen from a `live_migrate.v1` handoff stream.
    pub fn from_handoff(
        snapshot_reader: impl std::io::Read,
        mut handoff: TerminalHandoff,
    ) -> Result<Self> {
        let base_kitty_graphics_policy = handoff.engine.kitty_graphics_policy;
        let program_status = handoff.sidecar.program_status.take();
        let program_resume = std::mem::take(&mut handoff.sidecar.program_resume);
        let engine = ghostty::Ghostty::from_snapshot(
            snapshot_reader,
            handoff.engine,
            program_status,
            program_resume,
        )?;
        let color_stack =
            sgr::colors::ColorStack::from_handoff(std::mem::take(&mut handoff.sidecar.color_stack));
        let sgr = sgr::Normalizer::from_handoff(handoff.sidecar);
        let mut screen = Self {
            engine,
            sgr,
            color_stack,
            base_kitty_graphics_policy,
            local_hostname: None,
        };
        screen.sync_effective_kitty_policy(screen.sgr.execution_context().as_ref())?;
        Ok(screen)
    }

    /// Exports a `GHOSTSNP` cold scrollback snapshot, optionally stripping Kitty image data.
    pub fn export_cold_snapshot(
        &self,
        writer: &mut dyn std::io::Write,
        include_kitty_images: bool,
    ) -> Result<ColdSnapshotExport> {
        self.engine
            .export_cold_snapshot(writer, include_kitty_images)
    }

    /// Seeds a new terminal screen from a validated cold snapshot and optional divider label.
    pub fn from_cold_snapshot(
        reader: impl std::io::Read,
        viewport: Viewport,
        kitty_graphics_policy: KittyGraphicsPolicy,
        banner_label: Option<&str>,
    ) -> Result<Self> {
        let engine = ghostty::Ghostty::from_cold_snapshot(
            reader,
            viewport,
            kitty_graphics_policy,
            banner_label,
        )?;
        Ok(Self {
            engine,
            sgr: sgr::Normalizer::default(),
            color_stack: sgr::colors::ColorStack::default(),
            base_kitty_graphics_policy: kitty_graphics_policy,
            local_hostname: None,
        })
    }

    pub fn title(&self) -> &str {
        &self.engine.title
    }

    pub fn reported_directory(&self) -> Option<corvid_protocol::wire::ReportedDirectory> {
        self.engine.reported_directory.clone()
    }

    /// Feeds ordered PTY bytes through sidecars and `libghostty-vt`, returning queued query replies.
    pub fn process(&mut self, bytes: &[u8]) -> Result<Vec<u8>> {
        let mut replies = Vec::new();
        let mut result = Ok(());
        self.sgr.process(bytes, |output| {
            if result.is_err() {
                return;
            }
            match output {
                sgr::Output::Chunk(chunk) => {
                    result = self.engine.process(chunk, &mut replies);
                }
                sgr::Output::Reply(reply) => {
                    if replies.len() + reply.len() > MAX_REPLY_BYTES {
                        result = Err(anyhow::anyhow!("terminal query reply limit exceeded"));
                    } else {
                        replies.extend_from_slice(reply);
                    }
                }
                sgr::Output::ShellMarker(marker) => {
                    self.engine.record_marker(marker);
                }
                sgr::Output::ProgramSessionHint(session_id) => {
                    self.engine.set_program_session_hint(session_id);
                }
                sgr::Output::ColorStack(command) => {
                    result = match command {
                        sgr::colors::ColorStackCommand::Push(slot) => self
                            .engine
                            .snapshot_color_overrides()
                            .map(|snapshot| self.color_stack.push(slot, snapshot)),
                        sgr::colors::ColorStackCommand::Pop(slot) => {
                            if let Some(snapshot) = self.color_stack.pop(slot) {
                                self.engine.apply_color_overrides(&snapshot)
                            } else {
                                Ok(())
                            }
                        }
                        sgr::colors::ColorStackCommand::Report => {
                            let reply = self.color_stack.format_report();
                            if replies.len() + reply.len() > MAX_REPLY_BYTES {
                                Err(anyhow::anyhow!("terminal query reply limit exceeded"))
                            } else {
                                replies.extend_from_slice(reply.as_bytes());
                                Ok(())
                            }
                        }
                        sgr::colors::ColorStackCommand::Reset => {
                            self.color_stack.reset();
                            self.engine.reset_dynamic_colors()
                        }
                    };
                }
                sgr::Output::ExecutionContextChanged(ctx) => {
                    let effective = effective_kitty_graphics_policy(
                        self.base_kitty_graphics_policy,
                        ctx.as_ref(),
                        self.local_hostname.as_deref(),
                    );
                    result = self.engine.set_kitty_graphics_policy(effective);
                }
            }
        });
        result?;
        for (title, body) in self.engine.take_desktop_notifications() {
            self.sgr.push_desktop_notification(title, body);
        }
        Ok(replies)
    }

    pub fn configure_clipboard(&mut self, enabled: bool, reset: bool) {
        self.engine.configure_clipboard(enabled, reset);
    }

    pub fn set_colors(
        &mut self,
        colors: &corvid_protocol::wire::TerminalColors,
    ) -> Result<Vec<u8>> {
        Ok(self.engine.set_colors(colors)?.unwrap_or_default().to_vec())
    }

    pub fn effective_colors(&self) -> Option<corvid_protocol::wire::TerminalColors> {
        self.engine.effective_colors()
    }

    pub fn pointer_shape(&self) -> Option<corvid_protocol::wire::PointerShape> {
        self.sgr.pointer_shape()
    }

    pub fn take_clipboard(&mut self) -> Option<String> {
        self.engine.take_clipboard()
    }

    pub fn take_notifications(&mut self) -> Vec<corvid_protocol::wire::TerminalNotification> {
        self.sgr.take_notifications()
    }

    pub fn execution_context(&self) -> Option<corvid_protocol::wire::ExecutionContext> {
        self.sgr.execution_context()
    }

    pub fn user_vars(&self) -> Vec<corvid_protocol::wire::UserVar> {
        self.sgr.user_vars()
    }

    pub fn program_status(&self) -> Option<corvid_protocol::wire::ProgramStatus> {
        self.engine.program_status()
    }

    /// Installs or clears the per-PTY secret token used to authenticate `OSC 7577` reports.
    pub fn set_program_resume_token(&mut self, token: Option<String>) {
        self.engine.set_program_resume_token(token);
    }

    #[cfg(test)]
    pub(crate) fn set_program_resume_clock_for_test(&mut self, now_unix_secs: Option<u64>) {
        self.engine.set_program_resume_clock_for_test(now_unix_secs);
    }

    pub fn program_resume_records(&self) -> Vec<ProgramResumeRecord> {
        self.engine.program_resume_records()
    }

    /// Drains all queued status transitions, notifications, and `OSC 7577` resume events.
    pub fn take_vt_events(&mut self) -> Vec<VtEvent> {
        let transitions = self
            .engine
            .take_program_status_transitions()
            .into_iter()
            .map(VtEvent::ProgramStatusChanged);
        let notifications = self
            .sgr
            .take_notifications()
            .into_iter()
            .map(VtEvent::Notification);
        let resumes = self
            .engine
            .take_program_resume_events()
            .into_iter()
            .map(VtEvent::ProgramResume);
        transitions.chain(notifications).chain(resumes).collect()
    }

    pub fn expire_program_status(&mut self) {
        self.engine.expire_program_status();
    }

    pub fn render_hold_deadline(&self) -> Option<std::time::Instant> {
        self.engine.render_hold_deadline()
    }

    pub fn is_render_held(&mut self, now: std::time::Instant) -> bool {
        self.engine.is_render_held(now)
    }

    pub fn take_bell(&mut self) -> bool {
        self.engine.take_bell()
    }

    pub fn next_compression_deadline(&self) -> Option<std::time::Instant> {
        self.engine.next_compression_deadline()
    }

    pub fn compress_idle(&mut self, now: std::time::Instant) {
        self.engine.compress_idle(now);
    }

    pub fn set_color_scheme(&mut self, dark: bool) -> Option<&'static [u8]> {
        self.engine.set_color_scheme(dark)
    }

    pub fn resize(&mut self, viewport: Viewport) -> Result<Vec<u8>> {
        self.engine.resize(viewport)
    }

    pub fn resize_with_cell_size(
        &mut self,
        viewport: Viewport,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Result<Vec<u8>> {
        self.engine
            .resize_with_cell_size(viewport, cell_width_px, cell_height_px)
    }

    pub fn set_local_hostname(&mut self, hostname: Option<String>) -> Result<()> {
        self.local_hostname = hostname;
        let ctx = self.sgr.execution_context();
        self.sync_effective_kitty_policy(ctx.as_ref())
    }

    pub fn set_kitty_graphics_policy(&mut self, policy: KittyGraphicsPolicy) -> Result<()> {
        self.base_kitty_graphics_policy = policy;
        let ctx = self.sgr.execution_context();
        self.sync_effective_kitty_policy(ctx.as_ref())
    }

    fn sync_effective_kitty_policy(
        &mut self,
        ctx: Option<&corvid_protocol::wire::ExecutionContext>,
    ) -> Result<()> {
        let effective = effective_kitty_graphics_policy(
            self.base_kitty_graphics_policy,
            ctx,
            self.local_hostname.as_deref(),
        );
        self.engine.set_kitty_graphics_policy(effective)
    }

    pub fn tick_kitty_animations(&mut self, now_ms: u64) -> Result<Option<u64>> {
        self.engine.tick_kitty_animations(now_ms)
    }

    pub fn image_placements(&self) -> Result<Vec<corvid_protocol::wire::TerminalImagePlacement>> {
        self.engine.image_placements()
    }

    pub fn dnd_accept_mimes(&self) -> Vec<String> {
        self.sgr.dnd_accept_mimes()
    }

    pub fn take_dnd_requests(&mut self) -> Vec<corvid_protocol::wire::TerminalDndRequest> {
        self.sgr.take_dnd_requests()
    }

    pub fn frame_meta(&self) -> corvid_protocol::TerminalFrameMeta {
        corvid_protocol::TerminalFrameMeta {
            wheel_encoding: self.wheel_encoding(),
            mouse_tracking: Some(self.mouse_tracking()),
            alternate_screen: Some(self.alternate_screen()),
            terminal_colors: self.effective_colors(),
            pointer_shape: self.pointer_shape(),
            kitty_keyboard_flags: self.kitty_keyboard_flags(),
            focus_events: self.focus_events(),
            sgr_pixels_mouse: self.sgr_pixels_mouse(),
            image_placements: self.image_placements().unwrap_or_default(),
            dnd_accept_mimes: self.dnd_accept_mimes(),
            tui_overlay_active: false,
        }
    }

    pub fn encode_image_png(&self, image_id: u32) -> Result<Option<EncodedTerminalImage>> {
        self.engine.encode_image_png(image_id)
    }

    pub fn redraw(&self, outer: Viewport) -> Result<String> {
        self.snapshot()?
            .encode(None, self.bracketed_paste(), outer, None)
    }

    pub fn viewport(&self) -> Viewport {
        self.engine.viewport
    }

    pub fn bracketed_paste(&self) -> bool {
        self.engine.bracketed_paste()
    }

    pub fn kitty_keyboard_flags(&self) -> u32 {
        self.engine.kitty_keyboard_flags()
    }

    pub fn focus_events(&self) -> bool {
        self.engine.focus_events()
    }

    pub fn color_scheme_report(&self) -> bool {
        self.engine.color_scheme_report()
    }

    pub fn alt_scroll(&self) -> bool {
        self.engine.alt_scroll()
    }

    pub fn urxvt_mouse(&self) -> bool {
        self.engine.urxvt_mouse()
    }

    pub fn sgr_pixels_mouse(&self) -> bool {
        self.engine.sgr_pixels_mouse()
    }

    pub fn shell_prompt(&self) -> Option<bool> {
        self.engine.shell_prompt()
    }

    pub fn allows_shell_history(&self) -> bool {
        !self.alternate_screen()
            && self.shell_prompt() != Some(false)
            && self.wheel_encoding() == WheelEncoding::Disabled
    }

    pub fn alternate_screen(&self) -> bool {
        self.engine.alternate_screen()
    }

    pub fn wheel_encoding(&self) -> WheelEncoding {
        self.engine.wheel_encoding()
    }

    pub fn mouse_tracking(&self) -> corvid_protocol::wire::MouseTrackingMode {
        self.engine.mouse_tracking()
    }

    pub fn snapshot(&self) -> Result<ScreenSnapshot> {
        self.engine.screen().map(ScreenSnapshot)
    }

    pub fn history(&mut self) -> Result<TerminalHistory> {
        self.engine.history()
    }

    #[cfg(test)]
    pub(crate) fn effective_kitty_graphics_policy_for_test(&self) -> KittyGraphicsPolicy {
        self.engine.kitty_graphics_policy
    }

    pub fn render(
        &self,
        previous: Option<&ScreenSnapshot>,
        outer: Viewport,
        footer: Option<(u16, &str)>,
    ) -> Result<String> {
        self.snapshot()?.encode(previous, true, outer, footer)
    }
}

fn effective_kitty_graphics_policy(
    base: KittyGraphicsPolicy,
    ctx: Option<&corvid_protocol::wire::ExecutionContext>,
    local_host: Option<&str>,
) -> KittyGraphicsPolicy {
    if base.enabled
        && base.allow_file_transfer
        && corvid_protocol::execution_context::is_nested_remote(ctx, local_host)
    {
        KittyGraphicsPolicy::remote()
    } else {
        base
    }
}

/// Returns `true` when `data` contains no unsafe paste control sequences.
pub fn is_safe_paste(data: &str) -> bool {
    corvid_ghostty_vt::paste::is_safe(data)
}

/// Returns `true` when `ch` is a Unicode bidirectional formatting character.
pub fn is_bidi_control(ch: char) -> bool {
    corvid_core::layout::is_bidi_format_char(ch)
}

#[cfg(test)]
mod tests;
