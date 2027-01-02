//! `libghostty-vt` screen adapter managing terminal modes, query replies,
//! reflow, scrollback, idle page compression, and Kitty graphics policy.
//!
//! When `OSC 3008` indicates a nested remote context (for example SSH or
//! container), file-transfer Kitty graphics are downgraded to direct transfers
//! only so remote apps cannot request local host file reads.

mod cold_snapshot;
mod commands;
mod history;
mod projection;
mod reply_filter;

use std::cell::{OnceCell, RefCell};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use corvid_core::Viewport;
use corvid_ghostty_vt::kitty::graphics::{ImageFormat, RustPngDecoder, set_png_decoder};
use corvid_ghostty_vt::screen::{CellContentTag, CellWide, Screen as ActiveScreen};
use corvid_ghostty_vt::style::{Id as StyleId, Palette, RgbColor, Style as RawStyle};
use corvid_ghostty_vt::terminal::{
    ClipboardLocation, ClipboardWritePolicy, ColorScheme, CompressionActivity, CompressionMode,
    CompressionResult, DeviceAttributes, Event, Mode, Options, OscTerminator, Point,
    PointCoordinate, SemanticPromptKind, SemanticPromptPromptKind, Terminal, UnknownSequence,
};
use corvid_protocol::ansi_screen::{Hyperlink, Screen, Style as FrameStyle};
use corvid_protocol::wire::{
    MouseTrackingMode, PaletteOverride, ReportedDirectory, TerminalColors, TerminalHistory,
    TerminalImagePlacement, WheelEncoding,
};
use corvid_protocol::{
    CLIPBOARD_WRITE_MAX_BYTES, DEFAULT_TERMINAL_BACKGROUND_RGB, DEFAULT_TERMINAL_FOREGROUND_RGB,
    TERMINAL_HISTORY_MAX_ROWS, TERMINAL_IMAGE_MAX_BYTES, TERMINAL_IMAGE_MAX_DECODED_BYTES,
    TERMINAL_IMAGE_MAX_DIMENSION, valid_clipboard_text,
};

pub use self::cold_snapshot::ColdSnapshotExport;
use self::cold_snapshot::{
    COLD_RESTORE_SANITIZE_SEQ, CountingWriter, KittyStripWriter, append_restored_divider,
};
use self::commands::{CommandTracker, ResolvedCommand};
use self::projection::{Projection, cell_style, read_hyperlink};
use super::MAX_REPLY_BYTES;
use super::sgr::colors::ColorSnapshot;
use super::sgr::program_resume::{
    ProgramResumeEvent, ProgramResumeHandoff, ProgramResumeRecord, ProgramResumes,
};
use super::sgr::program_status::Programs;
use super::sgr::shell_markers::{Osc633Action, ShellMarker, parse_osc633};
use history::{HistoryBuilder, HistoryLineBuilder};
use reply_filter::profile_reply;

/// Per-terminal in-memory scrollback byte limit (8 MiB).
const SCROLLBACK_BYTES: usize = 8 * 1024 * 1024;
/// Maximum buffered continuation bytes retained between fragmented VT chunks.
const CONTINUATION_MAX_BYTES: usize = 64 * 1024;
/// Maximum raw byte length accepted for unknown-sequence callbacks.
const UNKNOWN_MAX_BYTES: usize = 4096;
/// Maximum Unicode codepoints retained per terminal cell.
const MAX_CELL_CODEPOINTS: usize = 24;
/// Minimum interval between forwarded terminal bell events.
const BELL_COOLDOWN: Duration = Duration::from_millis(100);
/// Upper bound on synchronized-output (`?2026`) frame holds before forcing paint.
const RENDER_HOLD_TIMEOUT: Duration = Duration::from_secs(1);
/// Idle period before beginning incremental cold scrollback compression.
const COMPRESSION_IDLE: Duration = Duration::from_secs(2);
/// Minimum interval between incremental cold scrollback compression steps.
const COMPRESSION_INTERVAL: Duration = Duration::from_millis(250);

/// Metadata persisted alongside a `libghostty-vt` binary snapshot during handoff.
#[derive(Clone, Debug, PartialEq)]
pub struct GhosttyHandoffMeta {
    pub viewport: Viewport,
    pub cell_width_px: u32,
    pub cell_height_px: u32,
    pub kitty_graphics_policy: crate::KittyGraphicsPolicy,
    pub current_dark_mode: Option<bool>,
    pub title: String,
    pub reported_directory: Option<ReportedDirectory>,
    pub prompt_phase: Option<bool>,
    pub base_colors: Option<TerminalColors>,
}

pub(super) struct Ghostty {
    // TrackedGridRefs hold non-owning pointers to `terminal` and must drop first.
    commands: CommandTracker,
    terminal: Terminal,
    programs: Programs,
    program_resumes: ProgramResumes,
    surface: OnceCell<Screen>,
    projection: RefCell<Option<Projection>>,
    compression: Option<IdleCompression>,
    prompt_phase: Option<bool>,
    render_hold_since: Option<Instant>,
    pending_bell: bool,
    last_bell: Option<Instant>,
    pending_notifications: Vec<(String, String)>,
    clipboard_enabled: bool,
    discard_inflight_clipboard: bool,
    pending_clipboard: Option<String>,
    pending_session_hint: Option<String>,
    pub(super) kitty_graphics_policy: crate::KittyGraphicsPolicy,
    current_dark_mode: Option<bool>,
    base_colors: Option<TerminalColors>,
    cell_width_px: u32,
    cell_height_px: u32,
    pub(super) viewport: Viewport,
    pub(super) title: String,
    pub(super) reported_directory: Option<ReportedDirectory>,
}

static PNG_DECODER_INIT: std::sync::Once = std::sync::Once::new();

impl Ghostty {
    pub(super) fn new(viewport: Viewport) -> Result<Self> {
        let mut terminal = Terminal::new(Options {
            cols: viewport.cols.get(),
            rows: viewport.rows.get(),
            max_scrollback: SCROLLBACK_BYTES,
        })?;
        let kitty_graphics_policy = crate::KittyGraphicsPolicy::disabled();
        configure_terminal_runtime(&mut terminal, kitty_graphics_policy)?;
        apply_default_colors(&mut terminal)?;
        terminal.resize(viewport.cols.get(), viewport.rows.get(), 0, 0)?;
        Ok(Self {
            commands: CommandTracker::default(),
            terminal,
            programs: Programs::default(),
            program_resumes: ProgramResumes::default(),
            surface: OnceCell::new(),
            projection: RefCell::new(None),
            compression: Some(IdleCompression::new(Instant::now())),
            prompt_phase: None,
            render_hold_since: None,
            pending_bell: false,
            last_bell: None,
            pending_notifications: Vec::new(),
            clipboard_enabled: false,
            discard_inflight_clipboard: false,
            pending_clipboard: None,
            pending_session_hint: None,
            kitty_graphics_policy,
            current_dark_mode: Some(true),
            base_colors: None,
            cell_width_px: 0,
            cell_height_px: 0,
            viewport,
            title: String::new(),
            reported_directory: None,
        })
    }

    pub(super) fn export_snapshot(
        &self,
        writer: &mut dyn std::io::Write,
    ) -> Result<GhosttyHandoffMeta> {
        corvid_ghostty_vt::snapshot::encode_to(&self.terminal, writer)?;
        Ok(GhosttyHandoffMeta {
            viewport: self.viewport,
            cell_width_px: self.cell_width_px,
            cell_height_px: self.cell_height_px,
            kitty_graphics_policy: self.kitty_graphics_policy,
            current_dark_mode: self.current_dark_mode,
            title: self.title.clone(),
            reported_directory: self.reported_directory.clone(),
            prompt_phase: self.prompt_phase,
            base_colors: self.base_colors.clone(),
        })
    }

    pub(super) fn from_snapshot(
        reader: impl std::io::Read,
        meta: GhosttyHandoffMeta,
        program_status: Option<corvid_protocol::wire::ProgramStatus>,
        program_resume: ProgramResumeHandoff,
    ) -> Result<Self> {
        let mut decoder = corvid_ghostty_vt::snapshot::Decoder::new(reader)?;
        decoder.set_max_continuation_bytes(CONTINUATION_MAX_BYTES)?;
        decoder.set_retain_continuation(false)?;
        let mut terminal = decoder.decode()?;
        configure_terminal_runtime(&mut terminal, meta.kitty_graphics_policy)?;
        if meta.cell_width_px > 0 && meta.cell_height_px > 0 {
            terminal.resize(
                meta.viewport.cols.get(),
                meta.viewport.rows.get(),
                meta.cell_width_px,
                meta.cell_height_px,
            )?;
        }
        if let Some(dark) = meta.current_dark_mode {
            terminal.set_color_scheme(Some(if dark {
                ColorScheme::Dark
            } else {
                ColorScheme::Light
            }));
        }
        Ok(Self {
            commands: CommandTracker::default(),
            terminal,
            programs: Programs::from_summary(program_status),
            program_resumes: ProgramResumes::from_handoff(program_resume),
            surface: OnceCell::new(),
            projection: RefCell::new(None),
            compression: Some(IdleCompression::new(Instant::now())),
            prompt_phase: meta.prompt_phase,
            render_hold_since: None,
            pending_bell: false,
            last_bell: None,
            pending_notifications: Vec::new(),
            clipboard_enabled: false,
            discard_inflight_clipboard: false,
            pending_clipboard: None,
            pending_session_hint: None,
            kitty_graphics_policy: meta.kitty_graphics_policy,
            current_dark_mode: meta.current_dark_mode,
            base_colors: meta.base_colors,
            cell_width_px: meta.cell_width_px,
            cell_height_px: meta.cell_height_px,
            viewport: meta.viewport,
            title: meta.title,
            reported_directory: meta.reported_directory,
        })
    }

    pub(super) fn export_cold_snapshot(
        &self,
        writer: &mut dyn std::io::Write,
        include_kitty_images: bool,
    ) -> Result<ColdSnapshotExport> {
        let keep_kitty = include_kitty_images && self.kitty_graphics_policy.enabled;
        let uncompressed_bytes = if keep_kitty {
            let mut counting = CountingWriter::new(writer);
            corvid_ghostty_vt::snapshot::encode_to(&self.terminal, &mut counting)?;
            counting.written_bytes()
        } else {
            let mut strip = KittyStripWriter::new(writer);
            corvid_ghostty_vt::snapshot::encode_to(&self.terminal, &mut strip)?;
            strip.written_bytes()
        };
        Ok(ColdSnapshotExport {
            uncompressed_bytes,
            cols: self.viewport.cols.get(),
            rows: self.viewport.rows.get(),
            includes_kitty_images: keep_kitty,
        })
    }

    pub(super) fn from_cold_snapshot(
        reader: impl std::io::Read,
        viewport: Viewport,
        kitty_graphics_policy: crate::KittyGraphicsPolicy,
        banner_label: Option<&str>,
    ) -> Result<Self> {
        let mut decoder = corvid_ghostty_vt::snapshot::Decoder::new(reader)?;
        decoder.set_max_continuation_bytes(CONTINUATION_MAX_BYTES)?;
        decoder.set_retain_continuation(false)?;
        let mut terminal = decoder.decode()?;
        configure_terminal_runtime(&mut terminal, kitty_graphics_policy)?;
        apply_default_colors(&mut terminal)?;
        terminal.vt_write(COLD_RESTORE_SANITIZE_SEQ);
        let _ = terminal.events().count();
        let old_cols = terminal.cols()?;
        let old_rows = terminal.rows()?;
        let cell_width_px = terminal.width_px().unwrap_or(0) / u32::from(old_cols.max(1));
        let cell_height_px = terminal.height_px().unwrap_or(0) / u32::from(old_rows.max(1));
        if old_cols != viewport.cols.get() || old_rows != viewport.rows.get() {
            terminal.resize(
                viewport.cols.get(),
                viewport.rows.get(),
                cell_width_px,
                cell_height_px,
            )?;
            let _ = terminal.events().count();
        }
        append_restored_divider(&mut terminal, viewport, banner_label)?;
        Ok(Self {
            commands: CommandTracker::default(),
            terminal,
            programs: Programs::default(),
            program_resumes: ProgramResumes::default(),
            surface: OnceCell::new(),
            projection: RefCell::new(None),
            compression: Some(IdleCompression::new(Instant::now())),
            prompt_phase: None,
            render_hold_since: None,
            pending_bell: false,
            last_bell: None,
            pending_notifications: Vec::new(),
            clipboard_enabled: false,
            discard_inflight_clipboard: false,
            pending_clipboard: None,
            pending_session_hint: None,
            kitty_graphics_policy,
            current_dark_mode: Some(true),
            base_colors: None,
            cell_width_px,
            cell_height_px,
            viewport,
            title: String::new(),
            reported_directory: None,
        })
    }

    pub(super) fn set_colors(&mut self, colors: &TerminalColors) -> Result<Option<&'static [u8]>> {
        self.base_colors = Some(colors.clone());
        if let Some(fg) = colors.foreground_rgb {
            self.terminal.set_default_fg_color(Some(rgb_color(fg)))?;
        }
        if let Some(bg) = colors.background_rgb {
            self.terminal.set_default_bg_color(Some(rgb_color(bg)))?;
        }
        self.terminal
            .set_default_cursor_color(colors.cursor_rgb.map(rgb_color))?;
        let palette = if colors.ansi_palette.len() == 16 {
            default_palette(Some(&colors.ansi_palette))
        } else {
            default_palette(None)
        };
        self.terminal.set_default_color_palette(Some(palette))?;
        Ok(corvid_protocol::terminal_colors_is_dark(colors)
            .and_then(|dark| self.set_color_scheme(dark)))
    }

    pub(super) fn snapshot_color_overrides(&self) -> Result<ColorSnapshot> {
        let fg_default = self.terminal.default_fg_color()?.map(rgb_u32);
        let fg_effective = self.terminal.fg_color()?.map(rgb_u32);
        let bg_default = self.terminal.default_bg_color()?.map(rgb_u32);
        let bg_effective = self.terminal.bg_color()?.map(rgb_u32);
        let cursor_default = self.terminal.default_cursor_color()?.map(rgb_u32);
        let cursor_effective = self.terminal.cursor_color()?.map(rgb_u32);

        let default_palette = self.terminal.default_color_palette()?;
        let effective_palette = self.terminal.color_palette()?;
        let mut palette_overrides = Vec::new();
        for (index, (effective, default)) in effective_palette
            .0
            .iter()
            .zip(default_palette.0.iter())
            .enumerate()
        {
            if effective != default {
                palette_overrides.push((index as u8, rgb_u32(*effective)));
            }
        }

        Ok(ColorSnapshot {
            foreground_rgb: (fg_effective != fg_default)
                .then_some(fg_effective)
                .flatten(),
            background_rgb: (bg_effective != bg_default)
                .then_some(bg_effective)
                .flatten(),
            cursor_rgb: (cursor_effective != cursor_default)
                .then_some(cursor_effective)
                .flatten(),
            palette_overrides,
        })
    }

    pub(super) fn effective_colors(&self) -> Option<TerminalColors> {
        let overrides = self.snapshot_color_overrides().ok()?;
        if overrides.is_empty() {
            return None;
        }
        let has_ansi_override = overrides
            .palette_overrides
            .iter()
            .any(|&(index, _)| index < 16);
        let ansi_palette = if has_ansi_override {
            let effective = self.terminal.color_palette().ok()?;
            effective.0[..16].iter().copied().map(rgb_u32).collect()
        } else {
            Vec::new()
        };
        let extended_palette = overrides
            .palette_overrides
            .iter()
            .filter(|&&(index, _)| index >= 16)
            .map(|&(index, rgb)| PaletteOverride {
                index: u32::from(index),
                rgb,
            })
            .collect();
        Some(TerminalColors {
            foreground_rgb: overrides
                .foreground_rgb
                .or_else(|| self.base_colors.as_ref().and_then(|c| c.foreground_rgb)),
            background_rgb: overrides
                .background_rgb
                .or_else(|| self.base_colors.as_ref().and_then(|c| c.background_rgb)),
            ansi_palette,
            dark_mode: self.base_colors.as_ref().and_then(|c| c.dark_mode),
            cursor_rgb: overrides
                .cursor_rgb
                .or_else(|| self.base_colors.as_ref().and_then(|c| c.cursor_rgb)),
            extended_palette,
        })
    }

    pub(super) fn apply_color_overrides(&mut self, snapshot: &ColorSnapshot) -> Result<()> {
        if !self.terminal.is_vt_ground().unwrap_or(false) {
            return Ok(());
        }
        // Reset palette and apply OSC 21 updates directly in libghostty-vt so
        // queries, render state, and effective_colors stay authoritative.
        let mut seq = String::from("\x1b]104\x1b\\\x1b]21");
        append_kitty_dynamic(&mut seq, "foreground", snapshot.foreground_rgb);
        append_kitty_dynamic(&mut seq, "background", snapshot.background_rgb);
        append_kitty_dynamic(&mut seq, "cursor", snapshot.cursor_rgb);
        seq.push_str("\x1b\\");

        // Chunk palette updates well below libghostty-vt's 2048-byte fixed OSC buffer.
        const PALETTE_BATCH: usize = 48;
        for chunk in snapshot.palette_overrides.chunks(PALETTE_BATCH) {
            seq.push_str("\x1b]21");
            for &(index, rgb) in chunk {
                let _ = std::fmt::Write::write_fmt(
                    &mut seq,
                    format_args!(
                        ";{index}=rgb:{:02x}/{:02x}/{:02x}",
                        (rgb >> 16) & 0xff,
                        (rgb >> 8) & 0xff,
                        rgb & 0xff
                    ),
                );
            }
            seq.push_str("\x1b\\");
        }

        self.surface.take();
        self.terminal.vt_write(seq.as_bytes());
        self.drain_events(&mut Vec::new())
    }

    pub(super) fn reset_dynamic_colors(&mut self) -> Result<()> {
        if !self.terminal.is_vt_ground().unwrap_or(false) {
            return Ok(());
        }
        self.surface.take();
        self.terminal
            .vt_write(b"\x1b]110\x1b\\\x1b]111\x1b\\\x1b]112\x1b\\");
        self.drain_events(&mut Vec::new())
    }

    pub(super) fn configure_clipboard(&mut self, enabled: bool, reset: bool) {
        if !enabled || reset {
            self.pending_clipboard = None;
        }
        if reset || !enabled || !self.clipboard_enabled {
            self.discard_inflight_clipboard = !self.terminal.is_vt_ground().unwrap_or(true);
        }
        self.clipboard_enabled = enabled;
        self.terminal.set_clipboard_write_policy(if enabled {
            ClipboardWritePolicy::Allow
        } else {
            ClipboardWritePolicy::Deny
        });
    }

    pub(super) fn take_clipboard(&mut self) -> Option<String> {
        self.pending_clipboard.take()
    }

    pub(super) fn set_program_session_hint(&mut self, session_id: String) {
        self.pending_session_hint = Some(session_id);
    }

    pub(super) fn program_status(&self) -> Option<corvid_protocol::wire::ProgramStatus> {
        self.programs.summary()
    }

    pub(super) fn take_program_status_transitions(
        &mut self,
    ) -> Vec<Option<corvid_protocol::wire::ProgramStatus>> {
        self.programs.take_transitions()
    }

    pub(super) fn expire_program_status(&mut self) {
        self.programs.expire_active();
    }

    pub(super) fn set_program_resume_token(&mut self, token: Option<String>) {
        self.program_resumes.set_token(token);
    }

    #[cfg(test)]
    pub(super) fn set_program_resume_clock_for_test(&mut self, now_unix_secs: Option<u64>) {
        self.program_resumes.set_clock_for_test(now_unix_secs);
    }

    pub(super) fn program_resume_records(&self) -> Vec<ProgramResumeRecord> {
        self.program_resumes.records()
    }

    pub(super) fn take_program_resume_events(&mut self) -> Vec<ProgramResumeEvent> {
        self.program_resumes.take_events()
    }

    pub(super) fn export_program_resume_handoff(&self) -> ProgramResumeHandoff {
        self.program_resumes.export_handoff()
    }

    pub(super) fn process(&mut self, bytes: &[u8], replies: &mut Vec<u8>) -> Result<()> {
        self.surface.take();
        if let Some(compression) = &mut self.compression {
            compression.defer(Instant::now());
        }
        let mut remaining = bytes;
        let mut error = None;
        let mut sink = EventSink {
            commands: &mut self.commands,
            programs: &mut self.programs,
            program_resumes: &mut self.program_resumes,
            prompt_phase: &mut self.prompt_phase,
            render_hold_since: &mut self.render_hold_since,
            pending_bell: &mut self.pending_bell,
            last_bell: &mut self.last_bell,
            pending_notifications: &mut self.pending_notifications,
            pending_clipboard: &mut self.pending_clipboard,
            pending_session_hint: &mut self.pending_session_hint,
            clipboard_enabled: self.clipboard_enabled,
            viewport: self.viewport,
            title: &mut self.title,
            reported_directory: &mut self.reported_directory,
        };
        if self.discard_inflight_clipboard && !remaining.is_empty() {
            let consumed =
                self.terminal
                    .vt_write_until_ground_with_observer(remaining, |term, event| {
                        if error.is_none()
                            && let Err(err) = sink.handle(term, event, false, replies)
                        {
                            error = Some(err);
                        }
                    })?;
            if let Some(err) = error {
                self.pending_session_hint = None;
                return Err(err);
            }
            if let Some(consumed) = consumed {
                self.discard_inflight_clipboard = false;
                remaining = &remaining[consumed..];
            } else {
                remaining = &[];
            }
        }
        if !remaining.is_empty() {
            self.terminal
                .vt_write_with_observer(remaining, |term, event| {
                    if error.is_none()
                        && let Err(err) = sink.handle(term, event, true, replies)
                    {
                        error = Some(err);
                    }
                });
        }
        self.pending_session_hint = None;
        match error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    fn drain_events(&mut self, replies: &mut Vec<u8>) -> Result<()> {
        let events: Vec<Event> = self.terminal.events().collect();
        let mut sink = EventSink {
            commands: &mut self.commands,
            programs: &mut self.programs,
            program_resumes: &mut self.program_resumes,
            prompt_phase: &mut self.prompt_phase,
            render_hold_since: &mut self.render_hold_since,
            pending_bell: &mut self.pending_bell,
            last_bell: &mut self.last_bell,
            pending_notifications: &mut self.pending_notifications,
            pending_clipboard: &mut self.pending_clipboard,
            pending_session_hint: &mut self.pending_session_hint,
            clipboard_enabled: self.clipboard_enabled,
            viewport: self.viewport,
            title: &mut self.title,
            reported_directory: &mut self.reported_directory,
        };
        for event in events {
            sink.handle(&self.terminal, event, true, replies)?;
        }
        Ok(())
    }

    pub(super) fn record_marker(&mut self, marker: ShellMarker) {
        record_marker_with_terminal(
            &self.terminal,
            &mut self.commands,
            &mut self.prompt_phase,
            self.viewport,
            marker,
        );
    }

    pub(super) fn set_kitty_graphics_policy(
        &mut self,
        policy: crate::KittyGraphicsPolicy,
    ) -> Result<()> {
        apply_kitty_graphics_policy(&mut self.terminal, policy)?;
        self.kitty_graphics_policy = policy;
        Ok(())
    }

    pub(super) fn set_color_scheme(&mut self, dark: bool) -> Option<&'static [u8]> {
        if self.current_dark_mode == Some(dark) {
            return None;
        }
        self.current_dark_mode = Some(dark);
        self.terminal.set_color_scheme(Some(if dark {
            ColorScheme::Dark
        } else {
            ColorScheme::Light
        }));
        self.color_scheme_report().then_some(if dark {
            b"\x1b[?997;1n"
        } else {
            b"\x1b[?997;2n"
        })
    }

    pub(super) fn resize(&mut self, viewport: Viewport) -> Result<Vec<u8>> {
        self.resize_with_cell_size(viewport, self.cell_width_px, self.cell_height_px)
    }

    pub(super) fn resize_with_cell_size(
        &mut self,
        viewport: Viewport,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Result<Vec<u8>> {
        self.terminal.resize(
            viewport.cols.get(),
            viewport.rows.get(),
            cell_width_px,
            cell_height_px,
        )?;
        let mut replies = Vec::new();
        self.drain_events(&mut replies)?;
        self.viewport = viewport;
        self.cell_width_px = cell_width_px;
        self.cell_height_px = cell_height_px;
        self.surface.take();
        self.projection.get_mut().take();
        if let Some(compression) = &mut self.compression {
            compression.defer(Instant::now());
        }
        Ok(replies)
    }

    pub(super) fn tick_kitty_animations(&mut self, now_ms: u64) -> Result<Option<u64>> {
        if !self.kitty_graphics_policy.enabled {
            return Ok(None);
        }
        let next = self.terminal.tick_kitty_animations(now_ms)?;
        self.surface.take();
        Ok(next)
    }

    pub(super) fn next_compression_deadline(&self) -> Option<Instant> {
        self.compression
            .as_ref()
            .and_then(IdleCompression::next_deadline)
    }

    pub(super) fn compress_idle(&mut self, now: Instant) {
        if let Some(scheduler) = &mut self.compression
            && !scheduler.poll(&mut self.terminal, now)
        {
            self.compression = None;
        }
    }

    pub(super) fn take_bell(&mut self) -> bool {
        std::mem::take(&mut self.pending_bell)
    }

    pub(super) fn take_desktop_notifications(&mut self) -> Vec<(String, String)> {
        std::mem::take(&mut self.pending_notifications)
    }

    pub(super) fn render_hold_deadline(&self) -> Option<Instant> {
        self.render_hold_since
            .map(|since| since + RENDER_HOLD_TIMEOUT)
    }

    pub(super) fn is_render_held(&mut self, now: Instant) -> bool {
        let Some(since) = self.render_hold_since else {
            return false;
        };
        if now.saturating_duration_since(since) >= RENDER_HOLD_TIMEOUT {
            let _ = self.terminal.set_mode(Mode::SYNC_OUTPUT, false);
            self.render_hold_since = None;
            return false;
        }
        true
    }

    pub(super) fn alternate_screen(&self) -> bool {
        matches!(self.terminal.active_screen(), Ok(ActiveScreen::Alternate))
    }

    pub(super) fn bracketed_paste(&self) -> bool {
        self.mode(Mode::BRACKETED_PASTE)
    }

    pub(super) fn kitty_keyboard_flags(&self) -> u32 {
        self.terminal
            .kitty_keyboard_flags()
            .map_or(0, |flags| u32::from(flags.bits()))
    }

    pub(super) fn focus_events(&self) -> bool {
        self.mode(Mode::FOCUS_EVENT)
    }

    pub(super) fn color_scheme_report(&self) -> bool {
        self.mode(Mode::COLOR_SCHEME_REPORT)
    }

    pub(super) fn alt_scroll(&self) -> bool {
        self.mode(Mode::ALT_SCROLL)
    }

    pub(super) fn urxvt_mouse(&self) -> bool {
        self.mode(Mode::URXVT_MOUSE)
    }

    pub(super) fn sgr_pixels_mouse(&self) -> bool {
        self.mode(Mode::SGR_PIXELS_MOUSE)
    }

    pub(super) fn shell_prompt(&self) -> Option<bool> {
        self.prompt_phase
    }

    pub(super) fn wheel_encoding(&self) -> WheelEncoding {
        if ![
            Mode::X10_MOUSE,
            Mode::NORMAL_MOUSE,
            Mode::BUTTON_MOUSE,
            Mode::ANY_MOUSE,
        ]
        .into_iter()
        .any(|mode| self.mode(mode))
        {
            return WheelEncoding::Disabled;
        }
        if self.mode(Mode::SGR_MOUSE) {
            WheelEncoding::Sgr
        } else if self.mode(Mode::UTF8_MOUSE) {
            WheelEncoding::Utf8
        } else {
            WheelEncoding::Legacy
        }
    }

    pub(super) fn mouse_tracking(&self) -> MouseTrackingMode {
        if self.mode(Mode::ANY_MOUSE) {
            MouseTrackingMode::Any
        } else if self.mode(Mode::BUTTON_MOUSE) {
            MouseTrackingMode::Button
        } else if self.mode(Mode::NORMAL_MOUSE) {
            MouseTrackingMode::Normal
        } else if self.mode(Mode::X10_MOUSE) {
            MouseTrackingMode::X10
        } else {
            MouseTrackingMode::None
        }
    }

    pub(super) fn screen(&self) -> Result<Screen> {
        if let Some(screen) = self.surface.get() {
            return Ok(screen.clone());
        }
        let mut projection = self.projection.borrow_mut();
        let active_projection = match projection.as_mut() {
            Some(existing) => existing,
            None => projection.insert(Projection::new(self.viewport)?),
        };
        let update_result = active_projection.update(&self.terminal);
        match update_result {
            Ok(screen) => Ok(self.surface.get_or_init(|| screen).clone()),
            Err(error) => {
                projection.take();
                Err(error)
            }
        }
    }

    pub(super) fn image_placements(&self) -> Result<Vec<TerminalImagePlacement>> {
        if !self.kitty_graphics_policy.enabled {
            return Ok(Vec::new());
        }
        let mut projection = self.projection.borrow_mut();
        let active_projection = match projection.as_mut() {
            Some(existing) => existing,
            None => projection.insert(Projection::new(self.viewport)?),
        };
        active_projection.image_placements(&self.terminal, self.cell_width_px, self.cell_height_px)
    }

    pub(super) fn encode_image_png(
        &self,
        image_id: u32,
    ) -> Result<Option<crate::EncodedTerminalImage>> {
        if !self.kitty_graphics_policy.enabled {
            return Ok(None);
        }
        let graphics = self.terminal.kitty_graphics()?;
        let Some(img) = graphics.image(image_id) else {
            return Ok(None);
        };
        let width = img.width()?;
        let height = img.height()?;
        if width == 0
            || height == 0
            || width > TERMINAL_IMAGE_MAX_DIMENSION
            || height > TERMINAL_IMAGE_MAX_DIMENSION
        {
            return Ok(None);
        }
        let generation = img.generation()?;
        let format = img.format()?;
        let data = img.data()?;
        let png_bytes = match format {
            ImageFormat::Png => {
                if data.len() > TERMINAL_IMAGE_MAX_BYTES {
                    return Ok(None);
                }
                data.to_vec()
            }
            ImageFormat::Rgba => {
                let Some(encoded) = encode_png_buffer(
                    width,
                    height,
                    image::ColorType::Rgba8,
                    data,
                    TERMINAL_IMAGE_MAX_BYTES,
                )?
                else {
                    return Ok(None);
                };
                encoded
            }
            ImageFormat::Rgb => {
                let Some(encoded) = encode_png_buffer(
                    width,
                    height,
                    image::ColorType::Rgb8,
                    data,
                    TERMINAL_IMAGE_MAX_BYTES,
                )?
                else {
                    return Ok(None);
                };
                encoded
            }
            ImageFormat::GrayAlpha => {
                let Some(encoded) = encode_png_buffer(
                    width,
                    height,
                    image::ColorType::La8,
                    data,
                    TERMINAL_IMAGE_MAX_BYTES,
                )?
                else {
                    return Ok(None);
                };
                encoded
            }
            ImageFormat::Gray => {
                let Some(encoded) = encode_png_buffer(
                    width,
                    height,
                    image::ColorType::L8,
                    data,
                    TERMINAL_IMAGE_MAX_BYTES,
                )?
                else {
                    return Ok(None);
                };
                encoded
            }
            _ => return Ok(None),
        };
        if png_bytes.len() > TERMINAL_IMAGE_MAX_BYTES {
            return Ok(None);
        }
        Ok(Some(crate::EncodedTerminalImage {
            generation,
            width,
            height,
            png_bytes,
        }))
    }

    pub(super) fn history(&mut self) -> Result<TerminalHistory> {
        if let Some(compression) = &mut self.compression {
            compression.defer(Instant::now());
        }
        let alternate_screen = self.alternate_screen();
        let resolved_commands: Vec<ResolvedCommand> = if alternate_screen {
            Vec::new()
        } else {
            self.commands.resolve_live_commands()
        };
        let mut needed_rows = ResolvedCommand::needed_rows(&resolved_commands);

        let columns = self.viewport.cols.get();
        let rows = u32::try_from(self.terminal.total_rows()?)?;
        let reserved_bytes = resolved_commands.len() * 32;
        let mut history = HistoryBuilder::new(columns, reserved_bytes);
        let mut link_buf = Vec::new();
        let mut codepoints = ['\0'; MAX_CELL_CODEPOINTS];
        for y in (0..rows).rev() {
            let track = needed_rows.contains_key(&y);
            let mut line_builder = HistoryLineBuilder::new(usize::from(columns), track);
            let mut wrapped = false;
            let mut row_has_hyperlink = false;
            let mut last_link: Option<Arc<Hyperlink>> = None;
            let mut cached_style: Option<(StyleId, RawStyle, FrameStyle)> = None;
            for x in 0..columns {
                let reference = self
                    .terminal
                    .grid_ref(Point::Screen(PointCoordinate { x, y }))?;
                if x == 0 {
                    let row = reference.row()?;
                    wrapped = row.is_wrapped()?;
                    row_has_hyperlink = row.has_hyperlink()?;
                }
                let cell = reference.cell()?;
                let summary = cell.summary()?;
                if matches!(summary.wide, CellWide::SpacerTail | CellWide::SpacerHead) {
                    line_builder.push_continuation();
                    continue;
                }
                let has_cell_bg = matches!(
                    summary.content_tag,
                    CellContentTag::BgColorRgb | CellContentTag::BgColorPalette
                );
                let has_hyperlink = row_has_hyperlink && summary.has_hyperlink;
                if summary.codepoint == 0 && !summary.has_styling && !has_cell_bg && !has_hyperlink
                {
                    last_link = None;
                    line_builder.push_plain_empty();
                    continue;
                }
                let hyperlink = if has_hyperlink {
                    read_hyperlink(&reference, &mut link_buf, &mut last_link)?
                } else {
                    last_link = None;
                    None
                };
                let (style, invisible) = if !summary.has_styling {
                    let style = if has_cell_bg {
                        cell_style(cell, summary.content_tag, RawStyle::default())?
                    } else {
                        FrameStyle::default()
                    };
                    (style, false)
                } else if let Some((cached_id, raw_style, frame_style)) = cached_style
                    && cached_id == summary.style_id
                {
                    let style = if has_cell_bg {
                        cell_style(cell, summary.content_tag, raw_style)?
                    } else {
                        frame_style
                    };
                    (style, raw_style.invisible)
                } else {
                    let raw_style = reference.style()?;
                    let base_frame_style = cell_style(cell, CellContentTag::Codepoint, raw_style)?;
                    cached_style = Some((summary.style_id, raw_style, base_frame_style));
                    let style = if has_cell_bg {
                        cell_style(cell, summary.content_tag, raw_style)?
                    } else {
                        base_frame_style
                    };
                    (style, raw_style.invisible)
                };
                if invisible || has_cell_bg {
                    line_builder.push_empty(style, hyperlink.as_ref());
                    continue;
                }
                match summary.content_tag {
                    CellContentTag::Codepoint => {
                        if summary.codepoint == 0 {
                            line_builder.push_empty(style, hyperlink.as_ref());
                        } else if let Some(ch) = char::from_u32(summary.codepoint) {
                            line_builder.push_char(style, hyperlink.as_ref(), ch);
                        } else {
                            line_builder.push_empty(style, hyperlink.as_ref());
                        }
                    }
                    CellContentTag::CodepointGrapheme => {
                        match reference.graphemes(&mut codepoints) {
                            Ok(count) => {
                                line_builder.push_chars(
                                    style,
                                    hyperlink.as_ref(),
                                    &codepoints[..count],
                                );
                            }
                            Err(corvid_ghostty_vt::Error::OutOfSpace { .. }) => {
                                if let Some(ch) = char::from_u32(summary.codepoint) {
                                    line_builder.push_char(style, hyperlink.as_ref(), ch);
                                } else {
                                    line_builder.push_empty(style, hyperlink.as_ref());
                                }
                            }
                            Err(error) => return Err(error.into()),
                        }
                    }
                    CellContentTag::BgColorRgb | CellContentTag::BgColorPalette => {
                        line_builder.push_empty(style, hyperlink.as_ref());
                    }
                }
            }
            let (line, offsets) = line_builder.finish(wrapped);
            if !history.push(line, wrapped) {
                break;
            }
            if let Some(offsets) = offsets {
                needed_rows.insert(y, offsets);
            }
        }
        let (mut snapshot, exported_rows) = history.finish();
        let base_y = rows.saturating_sub(u32::try_from(exported_rows)?);
        for cmd in resolved_commands {
            if let Some(exported) = cmd.export(base_y, &needed_rows) {
                snapshot.commands.push(exported);
            }
        }
        if !alternate_screen {
            snapshot.marks = self.commands.export_marks(base_y);
        }
        snapshot.alternate_screen = Some(alternate_screen);
        Ok(snapshot)
    }

    fn mode(&self, mode: Mode) -> bool {
        self.terminal.mode(mode).unwrap_or(false)
    }
}

struct IdleCompression {
    activity: Option<CompressionActivity>,
    next: Instant,
    complete: bool,
    pending_check: bool,
}

impl IdleCompression {
    fn new(now: Instant) -> Self {
        Self {
            activity: None,
            next: now + COMPRESSION_IDLE,
            complete: false,
            pending_check: true,
        }
    }

    fn defer(&mut self, now: Instant) {
        self.next = now + COMPRESSION_IDLE;
        self.pending_check = true;
    }

    fn next_deadline(&self) -> Option<Instant> {
        (!self.complete || self.pending_check).then_some(self.next)
    }

    fn poll(&mut self, terminal: &mut Terminal, now: Instant) -> bool {
        if now < self.next {
            return true;
        }
        self.next = now + COMPRESSION_INTERVAL;
        self.pending_check = false;
        let Ok(activity) = terminal.compression_activity() else {
            return false;
        };
        if self.activity.replace(activity) != Some(activity) {
            self.complete = false;
        }
        if self.complete {
            return true;
        }
        match terminal.compress(CompressionMode::Incremental) {
            Ok(CompressionResult::Pending) => true,
            Ok(CompressionResult::Complete) => {
                self.complete = true;
                true
            }
            Ok(CompressionResult::Unsupported) | Err(_) => false,
        }
    }
}

#[test]
fn idle_compression_preserves_history_and_restarts_after_scroll() -> Result<()> {
    let mut engine = Ghostty::new(Viewport::new(100, 30).unwrap())?;
    let text = b"\x1b[36ma repeated line in the scrollback buffer\x1b[0m\r\n".repeat(2600);
    engine.process(&text, &mut Vec::new())?;
    let before = engine.history()?;
    let usage_before = engine.terminal.memory_usage()?;
    let first_deadline = engine
        .next_compression_deadline()
        .expect("idle compression starts scheduled");

    #[cfg(all(
        target_pointer_width = "64",
        any(target_os = "linux", target_os = "macos", windows)
    ))]
    assert!(
        usage_before.compression_supported,
        "64-bit Linux, macOS, and Windows support scrollback compression"
    );

    engine.compress_idle(first_deadline - Duration::from_millis(1));
    assert!(engine.compression.as_ref().unwrap().activity.is_none());
    assert_eq!(engine.next_compression_deadline(), Some(first_deadline));

    if !usage_before.compression_supported {
        engine.compress_idle(first_deadline);
        assert!(engine.compression.is_none());
        assert_eq!(engine.next_compression_deadline(), None);
        let after = engine.history()?;
        assert_eq!(after.lines, before.lines);
        assert_eq!(after.styles, before.styles);
        return Ok(());
    }

    for step in 0..128 {
        engine.compress_idle(first_deadline + COMPRESSION_INTERVAL * step);
        let state = engine
            .compression
            .as_ref()
            .expect("supported target keeps incremental compression enabled");
        if state.complete {
            break;
        }
    }
    assert!(engine.compression.as_ref().unwrap().complete);
    assert_eq!(engine.next_compression_deadline(), None);

    let usage_after = engine.terminal.memory_usage()?;
    assert!(usage_after.primary_compressed_pages > 0);
    assert!(usage_after.primary_compressed_bytes > 0);
    assert!(usage_after.primary_resident_bytes < usage_before.primary_resident_bytes);
    assert!(usage_after.primary_resident_bytes < usage_after.primary_virtual_bytes);

    let activity = engine.compression.as_ref().unwrap().activity;
    let after = engine.history()?;
    assert_eq!(after.lines, before.lines);
    assert_eq!(after.styles, before.styles);
    assert!(engine.next_compression_deadline().is_some());

    engine.process(b"\x1b[31mnew row\x1b[0m\r\n", &mut Vec::new())?;
    let deadline = engine
        .next_compression_deadline()
        .expect("new output reschedules idle compression");
    engine.compress_idle(deadline - Duration::from_millis(1));
    assert_eq!(engine.compression.as_ref().unwrap().activity, activity);
    engine.compress_idle(deadline);
    assert_ne!(engine.compression.as_ref().unwrap().activity, activity);
    assert!(engine.history()?.lines.contains(&"new row".into()));
    Ok(())
}

fn rgb_color(rgb: u32) -> RgbColor {
    RgbColor {
        r: ((rgb >> 16) & 0xff) as u8,
        g: ((rgb >> 8) & 0xff) as u8,
        b: (rgb & 0xff) as u8,
    }
}

fn rgb_u32(color: RgbColor) -> u32 {
    (u32::from(color.r) << 16) | (u32::from(color.g) << 8) | u32::from(color.b)
}

fn append_kitty_dynamic(seq: &mut String, key: &str, rgb: Option<u32>) {
    let _ = std::fmt::Write::write_fmt(seq, format_args!(";{key}="));
    if let Some(rgb) = rgb {
        let _ = std::fmt::Write::write_fmt(
            seq,
            format_args!(
                "rgb:{:02x}/{:02x}/{:02x}",
                (rgb >> 16) & 0xff,
                (rgb >> 8) & 0xff,
                rgb & 0xff
            ),
        );
    }
}

fn default_palette(ansi_16: Option<&[u32]>) -> Palette {
    let colors = corvid_protocol::default_palette_256(ansi_16).map(rgb_color);
    Palette(colors)
}

struct LimitWriter {
    buf: Vec<u8>,
    limit: usize,
    exceeded: bool,
}

impl std::io::Write for LimitWriter {
    fn write(&mut self, input: &[u8]) -> std::io::Result<usize> {
        if self.buf.len().saturating_add(input.len()) > self.limit {
            self.exceeded = true;
            return Err(std::io::Error::other("encoded PNG exceeds limit"));
        }
        self.buf.extend_from_slice(input);
        Ok(input.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn encode_png_buffer(
    width: u32,
    height: u32,
    color: image::ColorType,
    data: &[u8],
    limit: usize,
) -> Result<Option<Vec<u8>>> {
    use image::ImageEncoder;
    let mut writer = LimitWriter {
        buf: Vec::new(),
        limit,
        exceeded: false,
    };
    let encoder = image::codecs::png::PngEncoder::new(&mut writer);
    match encoder.write_image(data, width, height, color.into()) {
        Ok(()) => Ok(Some(writer.buf)),
        Err(_) if writer.exceeded => Ok(None),
        Err(err) => Err(err.into()),
    }
}

#[test]
fn encode_png_buffer_stops_immediately_at_limit() {
    let data = [0x5au8; 64 * 64 * 4];
    assert!(
        encode_png_buffer(64, 64, image::ColorType::Rgba8, &data, 32)
            .unwrap()
            .is_none()
    );
    let encoded = encode_png_buffer(64, 64, image::ColorType::Rgba8, &data, 16 * 1024)
        .unwrap()
        .expect("solid image fits comfortably within 16 KiB");
    assert!(!encoded.is_empty());
    assert!(encoded.len() <= 16 * 1024);
}

fn apply_default_colors(terminal: &mut Terminal) -> Result<()> {
    terminal.set_color_scheme(Some(ColorScheme::Dark));
    terminal.set_default_fg_color(Some(rgb_color(DEFAULT_TERMINAL_FOREGROUND_RGB)))?;
    terminal.set_default_bg_color(Some(rgb_color(DEFAULT_TERMINAL_BACKGROUND_RGB)))?;
    terminal.set_default_color_palette(Some(default_palette(None)))?;
    Ok(())
}

struct EventSink<'a> {
    commands: &'a mut CommandTracker,
    programs: &'a mut Programs,
    program_resumes: &'a mut ProgramResumes,
    prompt_phase: &'a mut Option<bool>,
    render_hold_since: &'a mut Option<Instant>,
    pending_bell: &'a mut bool,
    last_bell: &'a mut Option<Instant>,
    pending_notifications: &'a mut Vec<(String, String)>,
    pending_clipboard: &'a mut Option<String>,
    pending_session_hint: &'a mut Option<String>,
    clipboard_enabled: bool,
    viewport: Viewport,
    title: &'a mut String,
    reported_directory: &'a mut Option<ReportedDirectory>,
}

impl EventSink<'_> {
    fn handle(
        &mut self,
        terminal: &Terminal,
        event: Event,
        allow_clipboard: bool,
        replies: &mut Vec<u8>,
    ) -> Result<()> {
        match event {
            Event::TitleChanged(title) => {
                *self.title = corvid_core::layout::clean_title(&title);
            }
            Event::PwdChanged(pwd) => {
                if pwd.is_empty() {
                    *self.reported_directory = None;
                } else if let Some(dir) =
                    corvid_protocol::reported_directory::parse_osc7_or_pwd(&pwd)
                {
                    *self.reported_directory = Some(dir);
                }
            }
            Event::PtyWrite(bytes) => {
                if let Some(reply) = profile_reply(&bytes) {
                    ensure!(
                        replies.len() + reply.len() <= MAX_REPLY_BYTES,
                        "terminal query reply limit exceeded"
                    );
                    replies.extend_from_slice(reply);
                }
            }
            Event::DesktopNotification { title, body } => {
                self.pending_notifications.push((title, body));
            }
            Event::ClipboardWrite(write) => {
                if allow_clipboard
                    && self.clipboard_enabled
                    && write.location == ClipboardLocation::Standard
                    && write.contents.len() == 1
                {
                    let data = &write.contents[0].data;
                    if !data.is_empty()
                        && data.len() <= CLIPBOARD_WRITE_MAX_BYTES
                        && let Ok(text) = std::str::from_utf8(data)
                        && valid_clipboard_text(text)
                    {
                        *self.pending_clipboard = Some(text.to_owned());
                    }
                }
            }
            Event::ProgressReport { state, progress } => {
                self.programs.apply_progress(state, progress);
            }
            Event::ProgramStatus(report) => {
                let session_hint = self.pending_session_hint.take();
                self.programs.apply_program_status(report, session_hint);
            }
            Event::SemanticPrompt(prompt) => {
                let marker = match prompt.kind {
                    SemanticPromptKind::PromptStart => ShellMarker::PromptStart {
                        continuation: matches!(
                            prompt.prompt_kind,
                            SemanticPromptPromptKind::Continuation
                                | SemanticPromptPromptKind::Secondary
                        ),
                    },
                    SemanticPromptKind::InputStart => ShellMarker::PromptEnd,
                    SemanticPromptKind::OutputStart => ShellMarker::CommandStart,
                    SemanticPromptKind::CommandEnd => ShellMarker::CommandEnd,
                };
                let is_prompt_start = matches!(marker, ShellMarker::PromptStart { .. });
                record_marker_with_terminal(
                    terminal,
                    self.commands,
                    self.prompt_phase,
                    self.viewport,
                    marker,
                );
                if is_prompt_start {
                    self.programs.expire_active();
                }
            }
            Event::UnknownSequence(UnknownSequence::Osc {
                content,
                truncated: false,
                terminator,
            }) => {
                if let Some(rest) = content.strip_prefix(b"633;") {
                    match parse_osc633(rest) {
                        Some(Osc633Action::Marker(marker)) => {
                            let is_prompt_start = matches!(marker, ShellMarker::PromptStart { .. });
                            record_marker_with_terminal(
                                terminal,
                                self.commands,
                                self.prompt_phase,
                                self.viewport,
                                marker,
                            );
                            if is_prompt_start {
                                self.programs.expire_active();
                            }
                        }
                        Some(Osc633Action::Directory(dir)) => {
                            *self.reported_directory = Some(dir);
                        }
                        None => {}
                    }
                } else if let Some(rest) = content.strip_prefix(b"7577;") {
                    let overhead = match terminator {
                        OscTerminator::Bel => 3,
                        OscTerminator::St => 4,
                    };
                    self.program_resumes
                        .apply_osc(rest, content.len() + overhead);
                }
            }
            Event::Reset => {
                self.title.clear();
                *self.reported_directory = None;
                *self.prompt_phase = None;
                self.commands.clear();
                self.programs.reset();
            }
            Event::RenderHold(held) => {
                *self.render_hold_since = held.then(Instant::now);
            }
            Event::Bell => {
                let now = Instant::now();
                if self
                    .last_bell
                    .is_none_or(|last| now.saturating_duration_since(last) >= BELL_COOLDOWN)
                {
                    *self.pending_bell = true;
                    *self.last_bell = Some(now);
                }
            }
            Event::UnknownSequence(_) => {}
        }
        Ok(())
    }
}

fn record_marker_with_terminal(
    terminal: &Terminal,
    commands: &mut CommandTracker,
    prompt_phase: &mut Option<bool>,
    viewport: Viewport,
    marker: ShellMarker,
) {
    match marker {
        ShellMarker::PromptStart { .. } | ShellMarker::PromptEnd => {
            *prompt_phase = Some(true);
        }
        ShellMarker::CommandStart => {
            *prompt_phase = Some(false);
        }
        ShellMarker::CommandEnd => {
            *prompt_phase = None;
        }
        ShellMarker::Mark { .. } => {}
    }
    if matches!(terminal.active_screen(), Ok(ActiveScreen::Alternate)) {
        return;
    }
    commands.record_marker(terminal, viewport, marker);
}

fn configure_terminal_runtime(
    terminal: &mut Terminal,
    policy: crate::KittyGraphicsPolicy,
) -> Result<()> {
    PNG_DECODER_INIT.call_once(|| {
        let _ = set_png_decoder(Some(Box::new(RustPngDecoder::with_limits(
            TERMINAL_IMAGE_MAX_DIMENSION,
            TERMINAL_IMAGE_MAX_DECODED_BYTES,
        ))));
    });
    // Ghostty prunes whole pages. Keep enough rows to report when the
    // smaller exported history limit truncates a snapshot.
    terminal.set_scrollback_max_lines(Some(TERMINAL_HISTORY_MAX_ROWS * 2))?;
    terminal.set_default_cursor_style(Some(corvid_ghostty_vt::terminal::CursorStyle::Bar))?;
    terminal.set_glyph_protocol_enabled(false)?;
    terminal.set_apc_max_bytes(Some(4096))?;
    terminal.set_unknown_max_bytes(UNKNOWN_MAX_BYTES)?;
    terminal.set_clipboard_write_max_bytes(Some(0))?;
    terminal.set_clipboard_write_policy(ClipboardWritePolicy::Deny);
    if cfg!(windows) {
        terminal.set_resize_pull_scrollback(false)?;
    }
    terminal.set_terminfo_name(Some("xterm-256color"))?;
    terminal.set_device_attributes(Some(DeviceAttributes::default()));
    terminal.set_xtversion(Some(format!(
        "ghostty {} (corvid {})",
        crate::GHOSTTY_COMPAT_VERSION,
        env!("CARGO_PKG_VERSION")
    )));
    terminal.set_continuation_max_bytes(CONTINUATION_MAX_BYTES)?;
    apply_kitty_graphics_policy(terminal, policy)
}

fn apply_kitty_graphics_policy(
    terminal: &mut Terminal,
    policy: crate::KittyGraphicsPolicy,
) -> Result<()> {
    if policy.enabled {
        terminal.set_kitty_image_storage_limit(TERMINAL_IMAGE_MAX_DECODED_BYTES as u64)?;
        terminal.set_apc_max_bytes_kitty(Some(1024 * 1024))?;
        terminal.set_kitty_image_from_file_allowed(policy.allow_file_transfer)?;
        terminal.set_kitty_image_from_shared_mem_allowed(policy.allow_file_transfer)?;
        let temp_dir = policy.allow_file_transfer.then(std::env::temp_dir);
        terminal.set_kitty_image_temp_file_dir(temp_dir.as_deref().and_then(|p| p.to_str()))?;
    } else {
        terminal.set_kitty_image_storage_limit(0)?;
        terminal.set_apc_max_bytes_kitty(Some(4096))?;
        terminal.set_kitty_image_from_file_allowed(false)?;
        terminal.set_kitty_image_from_shared_mem_allowed(false)?;
        terminal.set_kitty_image_temp_file_dir(None)?;
    }
    Ok(())
}
