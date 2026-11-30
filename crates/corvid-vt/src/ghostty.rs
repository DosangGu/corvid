use std::cell::{OnceCell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, ensure};
use corvid_core::Viewport;
use corvid_protocol::ansi_screen::{
    Cell as FrameCell, Color, Cursor, CursorShape, Hyperlink, MAX_HYPERLINK_URI_BYTES, Screen,
    Style as FrameStyle, UnderlineStyle, Width, sanitize_hyperlink,
};
use corvid_protocol::wire::{
    HistoryCommand, HistoryMark, ImageLayer as WireImageLayer, MouseTrackingMode,
    ReportedDirectory, TerminalColors, TerminalHistory, TerminalImagePlacement, WheelEncoding,
};
use corvid_protocol::{
    DEFAULT_ANSI_PALETTE_16, DEFAULT_TERMINAL_BACKGROUND_RGB, DEFAULT_TERMINAL_FOREGROUND_RGB,
    TERMINAL_HISTORY_MAX_COMMANDS, TERMINAL_HISTORY_MAX_ROWS, TERMINAL_IMAGE_MAX_BYTES,
    TERMINAL_IMAGE_MAX_DIMENSION, TERMINAL_IMAGE_MAX_PLACEMENTS,
};
use ghostty_vt::kitty::graphics::{ImageFormat, RustPngDecoder, set_png_decoder};
use ghostty_vt::render::{
    CellIterator, CursorVisualStyle, ImageIterator, ImageLayer, KittyPlacementKind, RenderState,
    RowIterator,
};
use ghostty_vt::screen::{Cell, CellContentTag, CellWide, Screen as ActiveScreen, TrackedGridRef};
use ghostty_vt::style::{Palette, RgbColor, Style, StyleColor, Underline};
use ghostty_vt::terminal::{
    ClipboardWritePolicy, ColorScheme, DeviceAttributes, Event, Mode, Options, Point,
    PointCoordinate, PointSpace, Terminal,
};
#[cfg(target_os = "linux")]
use ghostty_vt::terminal::{CompressionActivity, CompressionMode, CompressionResult};

use super::history::{ColumnOffsets, HistoryBuilder, HistoryLine};
use super::{DEVICE_ATTRIBUTES, MAX_REPLY_BYTES, is_bidi_control};

const SCROLLBACK_BYTES: usize = 8 * 1024 * 1024;
const MAX_CELL_CODEPOINTS: usize = 24;
const MAX_HISTORY_MARKS: usize = 256;
const MAX_ANNOTATION_BYTES: usize = 128;
const BELL_COOLDOWN: Duration = Duration::from_millis(100);
const RENDER_HOLD_TIMEOUT: Duration = Duration::from_secs(1);
#[cfg(target_os = "linux")]
const COMPRESSION_IDLE: Duration = Duration::from_secs(2);
#[cfg(target_os = "linux")]
const COMPRESSION_INTERVAL: Duration = Duration::from_millis(250);

pub(super) struct Ghostty {
    // TrackedGridRefs hold non-owning pointers to `terminal` and must drop first.
    commands: VecDeque<TrackedCommand>,
    marks: VecDeque<TrackedMark>,
    terminal: Terminal,
    surface: OnceCell<Screen>,
    projection: RefCell<Option<Projection>>,
    #[cfg(target_os = "linux")]
    compression: Option<IdleCompression>,
    prompt_parser: vte::Parser,
    prompt: Prompt,
    pending_st_marker: Option<ShellMarker>,
    render_hold_since: Option<Instant>,
    pending_bell: bool,
    last_bell: Option<Instant>,
    pending_notifications: Vec<(String, String)>,
    kitty_graphics_enabled: bool,
    cell_width_px: u32,
    cell_height_px: u32,
    pub(super) viewport: Viewport,
    pub(super) title: String,
    pub(super) reported_directory: Option<ReportedDirectory>,
}

struct TrackedAnchor {
    grid: TrackedGridRef,
    inclusive: bool,
}

struct TrackedCommand {
    prompt: Option<TrackedGridRef>,
    output_start: Option<TrackedAnchor>,
    output_end: Option<TrackedAnchor>,
    finished: bool,
}

#[derive(Clone)]
enum ShellMarker {
    PromptStart { continuation: bool },
    PromptEnd,
    CommandStart,
    CommandEnd,
    Mark { label: Option<String> },
    Reset,
}

struct TrackedMark {
    grid: TrackedGridRef,
    label: Option<String>,
}

static PNG_DECODER_INIT: std::sync::Once = std::sync::Once::new();

impl Ghostty {
    pub(super) fn new(viewport: Viewport) -> Result<Self> {
        PNG_DECODER_INIT.call_once(|| {
            let _ = set_png_decoder(Some(Box::new(RustPngDecoder::new())));
        });
        let mut terminal = Terminal::new(Options {
            cols: viewport.cols.get(),
            rows: viewport.rows.get(),
            max_scrollback: SCROLLBACK_BYTES,
        })?;
        // Ghostty prunes whole pages. Keep enough rows to report when the
        // smaller exported history limit truncates a snapshot.
        terminal.set_scrollback_max_lines(Some(TERMINAL_HISTORY_MAX_ROWS * 2))?;
        // The text-only render protocol cannot present or acknowledge images.
        terminal.set_kitty_image_storage_limit(0)?;
        terminal.set_glyph_protocol_enabled(false)?;
        terminal.set_apc_max_bytes(Some(4096))?;
        terminal.set_clipboard_write_max_bytes(Some(0))?;
        terminal.set_clipboard_write_policy(ClipboardWritePolicy::Deny);
        if cfg!(windows) {
            terminal.set_resize_pull_scrollback(false)?;
        }
        terminal.set_terminfo_name(Some("xterm-256color"))?;
        terminal.set_device_attributes(Some(DeviceAttributes::default()));
        terminal.set_xtversion(Some(format!("corvid {}", env!("CARGO_PKG_VERSION"))));
        terminal.set_color_scheme(Some(ColorScheme::Dark));
        terminal.set_default_fg_color(Some(rgb_color(DEFAULT_TERMINAL_FOREGROUND_RGB)))?;
        terminal.set_default_bg_color(Some(rgb_color(DEFAULT_TERMINAL_BACKGROUND_RGB)))?;
        terminal.set_default_color_palette(Some(default_palette(None)))?;
        terminal.resize(viewport.cols.get(), viewport.rows.get(), 0, 0)?;
        Ok(Self {
            commands: VecDeque::new(),
            marks: VecDeque::new(),
            terminal,
            surface: OnceCell::new(),
            projection: RefCell::new(None),
            #[cfg(target_os = "linux")]
            compression: Some(IdleCompression::new(Instant::now())),
            prompt_parser: vte::Parser::new(),
            prompt: Prompt::default(),
            pending_st_marker: None,
            render_hold_since: None,
            pending_bell: false,
            last_bell: None,
            pending_notifications: Vec::new(),
            kitty_graphics_enabled: false,
            cell_width_px: 0,
            cell_height_px: 0,
            viewport,
            title: String::new(),
            reported_directory: None,
        })
    }

    pub(super) fn set_colors(&mut self, colors: &TerminalColors) -> Result<()> {
        if let Some(fg) = colors.foreground_rgb {
            self.terminal.set_default_fg_color(Some(rgb_color(fg)))?;
        }
        if let Some(bg) = colors.background_rgb {
            self.terminal.set_default_bg_color(Some(rgb_color(bg)))?;
        }
        if colors.ansi_palette.len() == 16 {
            self.terminal
                .set_default_color_palette(Some(default_palette(Some(&colors.ansi_palette))))?;
        }
        Ok(())
    }

    pub(super) fn process(&mut self, bytes: &[u8], replies: &mut Vec<u8>) -> Result<()> {
        self.surface.take();
        #[cfg(target_os = "linux")]
        if let Some(compression) = &mut self.compression {
            compression.defer(Instant::now());
        }
        let mut remaining = bytes;
        while !remaining.is_empty() {
            if let Some(marker) = self.pending_st_marker.take() {
                let (first, rest) = remaining.split_at(1);
                self.prompt_parser.advance(&mut self.prompt, first);
                self.terminal.vt_write(first);
                self.drain_events(replies)?;
                if first == b"\\" {
                    self.record_marker(marker);
                }
                remaining = rest;
                continue;
            }
            let consumed = self
                .prompt_parser
                .advance_until_terminated(&mut self.prompt, remaining);
            let (chunk, rest) = remaining.split_at(consumed);
            self.terminal.vt_write(chunk);
            self.drain_events(replies)?;
            if let Some(dir) = self.prompt.pending_directory.take() {
                self.reported_directory = Some(dir);
            }
            if let Some(marker) = self.prompt.terminated.take() {
                if self.prompt.awaiting_st {
                    self.prompt.awaiting_st = false;
                    self.pending_st_marker = Some(marker);
                } else {
                    self.record_marker(marker);
                }
            }
            remaining = rest;
        }
        Ok(())
    }

    fn drain_events(&mut self, replies: &mut Vec<u8>) -> Result<()> {
        for event in self.terminal.events() {
            match event {
                Event::TitleChanged(title) => self.title = corvid_core::layout::clean_title(&title),
                Event::PwdChanged(pwd) => {
                    if pwd.is_empty() {
                        self.reported_directory = None;
                    } else if let Some(dir) =
                        corvid_protocol::reported_directory::parse_osc7_or_pwd(&pwd)
                    {
                        self.reported_directory = Some(dir);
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
                Event::RenderHold(held) => {
                    self.render_hold_since = held.then(Instant::now);
                }
                Event::Bell => {
                    let now = Instant::now();
                    if self
                        .last_bell
                        .is_none_or(|last| now.saturating_duration_since(last) >= BELL_COOLDOWN)
                    {
                        self.pending_bell = true;
                        self.last_bell = Some(now);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn record_marker(&mut self, marker: ShellMarker) {
        match marker {
            ShellMarker::PromptStart { .. } | ShellMarker::PromptEnd => {
                self.prompt.phase = Some(true);
            }
            ShellMarker::CommandStart => {
                self.prompt.phase = Some(false);
            }
            ShellMarker::CommandEnd | ShellMarker::Reset => {
                self.prompt.phase = None;
            }
            ShellMarker::Mark { .. } => {}
        }
        if matches!(marker, ShellMarker::Reset) {
            self.commands.clear();
            self.marks.clear();
            self.reported_directory = None;
            return;
        }
        if self.alternate_screen() {
            return;
        }
        let cols = self.viewport.cols.get();
        let rows = self.viewport.rows.get();
        let x = self
            .terminal
            .cursor_x()
            .unwrap_or(0)
            .min(cols.saturating_sub(1));
        let y = u32::from(
            self.terminal
                .cursor_y()
                .unwrap_or(0)
                .min(rows.saturating_sub(1)),
        );
        let pending_wrap = self.terminal.is_cursor_pending_wrap().unwrap_or(false);
        let track = |terminal: &Terminal| {
            terminal
                .track_grid_ref(Point::Active(PointCoordinate { x, y }))
                .ok()
        };

        match marker {
            ShellMarker::PromptStart { continuation } => {
                if continuation {
                    return;
                }
                let scrollback =
                    u32::try_from(self.terminal.scrollback_rows().unwrap_or(0)).unwrap_or(u32::MAX);
                let current_screen_y = scrollback.saturating_add(y);
                if let Some(last) = self.commands.back_mut() {
                    if last.output_start.is_none()
                        && last
                            .prompt
                            .as_ref()
                            .and_then(|grid| grid.point(PointSpace::Screen).ok().flatten())
                            .is_some_and(|point| point.y >= current_screen_y)
                    {
                        last.prompt = track(&self.terminal);
                        return;
                    }
                    if last.output_start.is_some() && last.output_end.is_none() {
                        last.output_end = track(&self.terminal).map(|grid| TrackedAnchor {
                            grid,
                            inclusive: false,
                        });
                        last.finished = true;
                    }
                }
                self.push_command(TrackedCommand {
                    prompt: track(&self.terminal),
                    output_start: None,
                    output_end: None,
                    finished: false,
                });
            }
            ShellMarker::PromptEnd | ShellMarker::Reset => {}
            ShellMarker::Mark { label } => {
                let Some(grid) = track(&self.terminal) else {
                    return;
                };
                while self
                    .marks
                    .front()
                    .is_some_and(|mark| !mark.grid.has_value())
                {
                    self.marks.pop_front();
                }
                if self.marks.len() >= MAX_HISTORY_MARKS {
                    self.marks.pop_front();
                }
                self.marks.push_back(TrackedMark { grid, label });
            }
            ShellMarker::CommandStart => {
                let Some(grid) = track(&self.terminal) else {
                    return;
                };
                let anchor = TrackedAnchor {
                    grid,
                    inclusive: pending_wrap,
                };
                if let Some(last) = self.commands.back_mut()
                    && last.output_start.is_none()
                {
                    last.output_start = Some(anchor);
                } else {
                    self.push_command(TrackedCommand {
                        prompt: None,
                        output_start: Some(anchor),
                        output_end: None,
                        finished: false,
                    });
                }
            }
            ShellMarker::CommandEnd => {
                if let Some(last) = self.commands.back_mut()
                    && last.output_start.is_some()
                    && last.output_end.is_none()
                {
                    last.output_end = track(&self.terminal).map(|grid| TrackedAnchor {
                        grid,
                        inclusive: pending_wrap,
                    });
                    last.finished = true;
                }
            }
        }
    }

    fn push_command(&mut self, command: TrackedCommand) {
        while self
            .commands
            .front()
            .is_some_and(|cmd| !cmd.has_live_anchor())
        {
            self.commands.pop_front();
        }
        if self.commands.len() >= TERMINAL_HISTORY_MAX_COMMANDS {
            self.commands.pop_front();
        }
        self.commands.push_back(command);
    }

    pub(super) fn set_kitty_graphics_enabled(&mut self, enabled: bool) -> Result<()> {
        if enabled {
            self.terminal
                .set_kitty_image_storage_limit(32 * 1024 * 1024)?;
            self.terminal.set_apc_max_bytes_kitty(Some(1024 * 1024))?;
            self.terminal.set_kitty_image_from_file_allowed(false)?;
            self.terminal
                .set_kitty_image_from_shared_mem_allowed(false)?;
        } else {
            self.terminal.set_kitty_image_storage_limit(0)?;
            self.terminal.set_apc_max_bytes_kitty(Some(4096))?;
        }
        self.kitty_graphics_enabled = enabled;
        Ok(())
    }

    pub(super) fn set_color_scheme(&mut self, dark: bool) {
        self.terminal.set_color_scheme(Some(if dark {
            ColorScheme::Dark
        } else {
            ColorScheme::Light
        }));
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
        #[cfg(target_os = "linux")]
        if let Some(compression) = &mut self.compression {
            compression.defer(Instant::now());
        }
        Ok(replies)
    }

    pub(super) fn tick_kitty_animations(&mut self, now_ms: u64) -> Result<Option<u64>> {
        if !self.kitty_graphics_enabled {
            return Ok(None);
        }
        let next = self.terminal.tick_kitty_animations(now_ms)?;
        self.surface.take();
        Ok(next)
    }

    #[cfg(target_os = "linux")]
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

    pub(super) fn backarrow_key_mode(&self) -> bool {
        self.mode(Mode::BACKARROW_KEY_MODE)
    }

    pub(super) fn alt_esc_prefix(&self) -> bool {
        self.mode(Mode::ALT_ESC_PREFIX)
    }

    pub(super) fn ignore_keypad_with_numlock(&self) -> bool {
        self.mode(Mode::NUMLOCK_KEYPAD)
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
        self.prompt.phase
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
        if projection.is_none() {
            *projection = Some(Projection::new(self.viewport)?);
        }
        match projection.as_mut().unwrap().update(&self.terminal) {
            Ok(screen) => Ok(self.surface.get_or_init(|| screen).clone()),
            Err(error) => {
                projection.take();
                Err(error)
            }
        }
    }

    pub(super) fn image_placements(&self) -> Result<Vec<TerminalImagePlacement>> {
        if !self.kitty_graphics_enabled {
            return Ok(Vec::new());
        }
        let mut projection = self.projection.borrow_mut();
        if projection.is_none() {
            *projection = Some(Projection::new(self.viewport)?);
        }
        projection
            .as_mut()
            .unwrap()
            .image_placements(&self.terminal)
    }

    pub(super) fn encode_image_png(
        &self,
        image_id: u32,
    ) -> Result<Option<crate::EncodedTerminalImage>> {
        if !self.kitty_graphics_enabled {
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
            ImageFormat::Rgba => encode_png_buffer(width, height, image::ColorType::Rgba8, data)?,
            ImageFormat::Rgb => encode_png_buffer(width, height, image::ColorType::Rgb8, data)?,
            ImageFormat::GrayAlpha => {
                encode_png_buffer(width, height, image::ColorType::La8, data)?
            }
            ImageFormat::Gray => encode_png_buffer(width, height, image::ColorType::L8, data)?,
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
        #[cfg(target_os = "linux")]
        if let Some(compression) = &mut self.compression {
            compression.defer(Instant::now());
        }
        let alternate_screen = self.alternate_screen();
        let resolved_commands: Vec<ResolvedCommand> = if alternate_screen {
            Vec::new()
        } else {
            while self
                .commands
                .front()
                .is_some_and(|cmd| !cmd.has_live_anchor())
            {
                self.commands.pop_front();
            }
            self.commands.iter().map(TrackedCommand::resolve).collect()
        };
        let mut needed_rows = HashMap::<u32, ColumnOffsets>::new();
        for cmd in &resolved_commands {
            if let Some((y, _, _)) = cmd.start {
                needed_rows.entry(y).or_insert_with(|| ColumnOffsets {
                    starts: Vec::new(),
                    ends: Vec::new(),
                });
            }
            if let Some((y, _, _)) = cmd.end {
                needed_rows.entry(y).or_insert_with(|| ColumnOffsets {
                    starts: Vec::new(),
                    ends: Vec::new(),
                });
            }
        }

        let columns = self.viewport.cols.get();
        let rows = u32::try_from(self.terminal.total_rows()?)?;
        let reserved_bytes = resolved_commands.len() * 32;
        let mut history = HistoryBuilder::new(columns, reserved_bytes);
        let mut cells = Vec::with_capacity(usize::from(columns));
        let mut link_buf = Vec::new();
        for y in (0..rows).rev() {
            cells.clear();
            let mut wrapped = false;
            let mut last_link: Option<Arc<Hyperlink>> = None;
            for x in 0..columns {
                let reference = self
                    .terminal
                    .grid_ref(Point::Screen(PointCoordinate { x, y }))?;
                if x == 0 {
                    wrapped = reference.row()?.is_wrapped()?;
                }
                let cell = reference.cell()?;
                let hyperlink = if cell.has_hyperlink()? {
                    read_hyperlink(&reference, &mut link_buf, &mut last_link)?
                } else {
                    last_link = None;
                    None
                };
                let raw_style = reference.style()?;
                let style = cell_style(cell, cell.content_tag()?, raw_style)?;
                let width = match cell.wide()? {
                    CellWide::Wide => Width::Wide,
                    CellWide::SpacerTail | CellWide::SpacerHead => Width::Continuation,
                    CellWide::Narrow => Width::Single,
                };
                let mut codepoints = ['\0'; MAX_CELL_CODEPOINTS];
                let text = if raw_style.invisible || width == Width::Continuation {
                    String::new()
                } else {
                    match reference.graphemes(&mut codepoints) {
                        Ok(count) => codepoints[..count].iter().copied().collect(),
                        Err(ghostty_vt::Error::OutOfSpace { .. }) => {
                            char::from_u32(cell.codepoint()?).into_iter().collect()
                        }
                        Err(error) => return Err(error.into()),
                    }
                };
                cells.push(FrameCell::new(&text, width, style).with_hyperlink(hyperlink));
            }
            let track = needed_rows.contains_key(&y);
            let (line, offsets) = HistoryLine::from_cells(&cells, wrapped, track);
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
            while self
                .marks
                .front()
                .is_some_and(|mark| !mark.grid.has_value())
            {
                self.marks.pop_front();
            }
            for mark in &self.marks {
                if let Some(point) = mark.grid.point(PointSpace::Screen).ok().flatten()
                    && let Some(row) = point.y.checked_sub(base_y)
                {
                    snapshot.marks.push(HistoryMark {
                        row,
                        label: mark.label.clone(),
                    });
                }
            }
        }
        snapshot.alternate_screen = Some(alternate_screen);
        Ok(snapshot)
    }

    fn mode(&self, mode: Mode) -> bool {
        self.terminal.mode(mode).unwrap_or(false)
    }
}

#[cfg(target_os = "linux")]
struct IdleCompression {
    activity: Option<CompressionActivity>,
    next: Instant,
    complete: bool,
}

#[cfg(target_os = "linux")]
impl IdleCompression {
    fn new(now: Instant) -> Self {
        Self {
            activity: None,
            next: now + COMPRESSION_IDLE,
            complete: false,
        }
    }

    fn defer(&mut self, now: Instant) {
        self.next = now + COMPRESSION_IDLE;
    }

    fn poll(&mut self, terminal: &mut Terminal, now: Instant) -> bool {
        if now < self.next {
            return true;
        }
        self.next = now + COMPRESSION_INTERVAL;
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

#[cfg(all(test, target_os = "linux"))]
#[test]
fn idle_compression_preserves_history_and_restarts_after_scroll() -> Result<()> {
    let mut engine = Ghostty::new(Viewport::new(100, 30).unwrap())?;
    let text = b"\x1b[36ma repeated line in the scrollback buffer\x1b[0m\r\n".repeat(2600);
    engine.process(&text, &mut Vec::new())?;
    let before = engine.history()?;
    let first_deadline = engine.compression.as_ref().unwrap().next;
    engine.compress_idle(first_deadline - Duration::from_millis(1));
    assert!(engine.compression.as_ref().unwrap().activity.is_none());
    for step in 0..128 {
        engine.compress_idle(first_deadline + COMPRESSION_INTERVAL * step);
        let state = engine
            .compression
            .as_ref()
            .expect("Linux supports incremental compression");
        if state.complete {
            break;
        }
    }
    assert!(engine.compression.as_ref().unwrap().complete);
    let activity = engine.compression.as_ref().unwrap().activity;
    let after = engine.history()?;
    assert_eq!(after.lines, before.lines);
    assert_eq!(after.styles, before.styles);

    engine.process(b"\x1b[31mnew row\x1b[0m\r\n", &mut Vec::new())?;
    let deadline = engine.compression.as_ref().unwrap().next;
    engine.compress_idle(deadline - Duration::from_millis(1));
    assert_eq!(engine.compression.as_ref().unwrap().activity, activity);
    engine.compress_idle(deadline);
    assert_ne!(engine.compression.as_ref().unwrap().activity, activity);
    assert!(engine.history()?.lines.contains(&"new row".into()));
    Ok(())
}

struct Projection {
    render: RenderState,
    rows: RowIterator,
    cells: CellIterator,
    images: ImageIterator,
    screen: Screen,
}

impl Projection {
    fn new(viewport: Viewport) -> Result<Self> {
        Ok(Self {
            render: RenderState::new()?,
            rows: RowIterator::new()?,
            cells: CellIterator::new()?,
            images: ImageIterator::new()?,
            screen: Screen::new(viewport.rows, viewport.cols),
        })
    }

    fn image_placements(&mut self, terminal: &Terminal) -> Result<Vec<TerminalImagePlacement>> {
        let snapshot = self.render.update(terminal)?;
        let mut iter = self.images.update(&snapshot)?;
        let mut placements = Vec::new();
        while let Some(item) = iter.next() {
            if placements.len() >= TERMINAL_IMAGE_MAX_PLACEMENTS {
                break;
            }
            let p = item?;
            if !matches!(
                p.kind,
                KittyPlacementKind::Fixed
                    | KittyPlacementKind::Virtual
                    | KittyPlacementKind::Relative
            ) {
                continue;
            }
            let layer = match p.layer {
                ImageLayer::BelowBackground => WireImageLayer::BelowBackground,
                ImageLayer::BelowText => WireImageLayer::BelowText,
                ImageLayer::AboveText => WireImageLayer::AboveText,
            };
            placements.push(TerminalImagePlacement {
                image_id: p.image_id,
                image_generation: p.image_generation,
                layer: layer.into(),
                z: p.z,
                viewport_col: p.viewport_col,
                viewport_row: p.viewport_row,
                grid_cols: p.grid_cols,
                grid_rows: p.grid_rows,
                cell_offset_x: p.cell_offset_x,
                cell_offset_y: p.cell_offset_y,
                pixel_width: p.pixel_width,
                pixel_height: p.pixel_height,
                source_x: p.source_x,
                source_y: p.source_y,
                source_width: p.source_width,
                source_height: p.source_height,
                placement_id: p.placement_id,
            });
        }
        Ok(placements)
    }

    fn update(&mut self, terminal: &Terminal) -> Result<Screen> {
        // Refresh the owned grid using Ghostty damage. Each client's last
        // acknowledged grid remains the independent baseline for ANSI diffs.
        let snapshot = self.render.update(terminal)?;
        let mut rows = self.rows.update(&snapshot)?;
        let columns = usize::from(self.screen.size().1.get());
        let mut text = String::new();
        let mut link_buf = Vec::new();
        while let Some((index, row)) = rows.next_dirty() {
            let wrapped = row.raw_row()?.is_wrapped()?;
            let row_has_hyperlink = row.raw_row()?.has_hyperlink()?;
            let mut cells = self.cells.update(row)?;
            let mut line: Vec<FrameCell> = Vec::with_capacity(columns);
            let mut last_link: Option<Arc<Hyperlink>> = None;
            while let Some(cell) = cells.next() {
                let col = line.len() as u16;
                let raw = cell.raw_cell()?;
                let has_hyperlink = row_has_hyperlink && raw.has_hyperlink()?;
                let tag = raw.content_tag()?;
                let codepoint = raw.codepoint()?;
                let styled = raw.has_styling()?
                    || matches!(
                        tag,
                        CellContentTag::BgColorRgb | CellContentTag::BgColorPalette
                    );
                if codepoint == 0 && !styled && !has_hyperlink {
                    last_link = None;
                    // Only the cell immediately after a wide glyph can be an
                    // unstyled continuation. Other empty cells share defaults.
                    let cell = if line.last().is_some_and(FrameCell::is_wide) {
                        FrameCell::new("", Width::Continuation, FrameStyle::default())
                    } else {
                        FrameCell::default()
                    };
                    line.push(cell);
                    continue;
                }
                if !styled
                    && !has_hyperlink
                    && tag == CellContentTag::Codepoint
                    && (32..=126).contains(&codepoint)
                {
                    last_link = None;
                    let ascii = [codepoint as u8];
                    line.push(FrameCell::new(
                        std::str::from_utf8(&ascii).unwrap(),
                        Width::Single,
                        FrameStyle::default(),
                    ));
                    continue;
                }
                let hyperlink = if has_hyperlink {
                    let reference = terminal.grid_ref(Point::Viewport(PointCoordinate {
                        x: col,
                        y: u32::from(index),
                    }))?;
                    read_hyperlink(&reference, &mut link_buf, &mut last_link)?
                } else {
                    last_link = None;
                    None
                };
                let (style, invisible) = if styled {
                    let attributes = cell.style()?;
                    (cell_style(raw, tag, attributes)?, attributes.invisible)
                } else {
                    (FrameStyle::default(), false)
                };
                text.clear();
                if !invisible && codepoint != 0 {
                    if tag == CellContentTag::CodepointGrapheme
                        && cell.graphemes_len()? <= MAX_CELL_CODEPOINTS
                    {
                        cell.graphemes_utf8(&mut text)?;
                    } else if let Some(base) = char::from_u32(codepoint) {
                        text.push(base);
                    }
                }
                text.retain(|ch| !ch.is_control() && !is_bidi_control(ch));
                line.push(FrameCell::new(&text, cell_width(raw)?, style).with_hyperlink(hyperlink));
            }
            self.screen.replace_row(index, line, wrapped);
        }
        let render_cursor = snapshot.cursor()?;
        let cursor_color = snapshot.cursor_color()?;
        snapshot.clean()?;
        let attributes = terminal.cursor_style()?;
        self.screen.cursor = Cursor {
            row: terminal.cursor_y()?,
            col: terminal.cursor_x()?,
            wrap_pending: terminal.is_cursor_pending_wrap()?,
            hidden: !terminal.is_cursor_visible()?,
            style: convert_style(attributes, attributes.bg_color),
            shape: match render_cursor.visual_style {
                CursorVisualStyle::Bar => CursorShape::Bar,
                CursorVisualStyle::Underline => CursorShape::Underline,
                CursorVisualStyle::BlockHollow => CursorShape::BlockHollow,
                _ => CursorShape::Block,
            },
            blinking: render_cursor.blinking,
            color: cursor_color.map(|c| (c.r, c.g, c.b)),
        };
        self.screen.application_cursor = terminal.mode(Mode::DECCKM)?;
        self.screen.application_keypad = terminal.mode(Mode::KEYPAD_KEYS)?;
        self.screen.reverse_video = terminal.mode(Mode::REVERSE_COLORS)?;
        Ok(self.screen.clone())
    }
}

fn read_hyperlink(
    reference: &ghostty_vt::screen::GridRef<'_>,
    buf: &mut Vec<u8>,
    last_link: &mut Option<Arc<Hyperlink>>,
) -> Result<Option<Arc<Hyperlink>>> {
    if buf.is_empty() {
        buf.resize(256, 0);
    }
    let len = match reference.hyperlink_uri(buf) {
        Ok(0) => {
            *last_link = None;
            return Ok(None);
        }
        Ok(len) => len,
        Err(ghostty_vt::Error::OutOfSpace { required }) => {
            if required > MAX_HYPERLINK_URI_BYTES {
                *last_link = None;
                return Ok(None);
            }
            buf.resize(required, 0);
            reference.hyperlink_uri(buf)?
        }
        Err(error) => return Err(error.into()),
    };
    let Ok(uri) = std::str::from_utf8(&buf[..len]) else {
        *last_link = None;
        return Ok(None);
    };
    if let Some(prev) = last_link.as_ref().filter(|prev| prev.uri == uri) {
        return Ok(Some(Arc::clone(prev)));
    }
    let link = sanitize_hyperlink(uri, None).map(Arc::new);
    *last_link = link.clone();
    Ok(link)
}

fn cell_style(cell: Cell, tag: CellContentTag, style: Style) -> Result<FrameStyle> {
    let bg = match tag {
        CellContentTag::BgColorRgb => StyleColor::Rgb(cell.bg_color_rgb()?),
        CellContentTag::BgColorPalette => StyleColor::Palette(cell.bg_color_palette()?),
        _ => style.bg_color,
    };
    Ok(convert_style(style, bg))
}

fn convert_style(style: Style, bg: StyleColor) -> FrameStyle {
    let underline = match style.underline {
        Underline::None => UnderlineStyle::None,
        Underline::Single => UnderlineStyle::Single,
        Underline::Double => UnderlineStyle::Double,
        Underline::Curly => UnderlineStyle::Curly,
        Underline::Dotted => UnderlineStyle::Dotted,
        Underline::Dashed => UnderlineStyle::Dashed,
        _ => UnderlineStyle::Single,
    };
    FrameStyle {
        fg: color(style.fg_color),
        bg: color(bg),
        underline_color: color(style.underline_color),
        bold: style.bold,
        dim: style.faint,
        italic: style.italic,
        blink: style.blink,
        underline,
        inverse: style.inverse,
        strikethrough: style.strikethrough,
        overline: style.overline,
    }
}

fn color(color: StyleColor) -> Color {
    match color {
        StyleColor::None => Color::Default,
        StyleColor::Palette(index) => Color::Indexed(index.0),
        StyleColor::Rgb(rgb) => Color::Rgb(rgb.r, rgb.g, rgb.b),
    }
}

fn cell_width(cell: Cell) -> Result<Width> {
    Ok(match cell.wide()? {
        CellWide::Wide => Width::Wide,
        CellWide::SpacerTail => Width::Continuation,
        CellWide::Narrow | CellWide::SpacerHead => Width::Single,
    })
}

fn rgb_color(rgb: u32) -> RgbColor {
    RgbColor {
        r: ((rgb >> 16) & 0xff) as u8,
        g: ((rgb >> 8) & 0xff) as u8,
        b: (rgb & 0xff) as u8,
    }
}

fn default_palette(ansi_16: Option<&[u32]>) -> Palette {
    let mut colors = [RgbColor { r: 0, g: 0, b: 0 }; 256];
    let base_16 = ansi_16.unwrap_or(&DEFAULT_ANSI_PALETTE_16);
    for (slot, &rgb) in colors[..16].iter_mut().zip(base_16.iter()) {
        *slot = rgb_color(rgb);
    }
    let level = [0u8, 95, 135, 175, 215, 255];
    for (offset, slot) in colors[16..232].iter_mut().enumerate() {
        *slot = RgbColor {
            r: level[offset / 36],
            g: level[(offset / 6) % 6],
            b: level[offset % 6],
        };
    }
    for (offset, slot) in colors[232..256].iter_mut().enumerate() {
        let gray = 8 + (offset as u8) * 10;
        *slot = RgbColor {
            r: gray,
            g: gray,
            b: gray,
        };
    }
    Palette(colors)
}

fn profile_reply(bytes: &[u8]) -> Option<&[u8]> {
    if let Some(osc) = bytes.strip_prefix(b"\x1b]") {
        let body = osc
            .strip_suffix(b"\x07")
            .or_else(|| osc.strip_suffix(b"\x1b\\"))?;
        if let Some(rgb) = body
            .strip_prefix(b"10;rgb:")
            .or_else(|| body.strip_prefix(b"11;rgb:"))
        {
            return osc_rgb_triplet(rgb).then_some(bytes);
        }
        if let Some(rest) = body.strip_prefix(b"4;")
            && let Some((index, rgb)) = split_once_bytes(rest, b";rgb:")
            && valid_palette_index(index)
            && osc_rgb_triplet(rgb)
        {
            return Some(bytes);
        }
        return None;
    }

    if let Some(dcs) = bytes
        .strip_prefix(b"\x1bP")
        .and_then(|rest| rest.strip_suffix(b"\x1b\\"))
    {
        if let Some(version) = dcs.strip_prefix(b">|") {
            return (version.len() <= 128
                && version.iter().all(|byte| (0x20..=0x7e).contains(byte)))
            .then_some(bytes);
        }
        let payload = dcs
            .strip_prefix(b"1+r")
            .or_else(|| dcs.strip_prefix(b"0+r"))?;
        return payload
            .iter()
            .all(|byte| byte.is_ascii_hexdigit() || matches!(byte, b'=' | b';'))
            .then_some(bytes);
    }

    if let Some(apc) = bytes
        .strip_prefix(b"\x1b_G")
        .and_then(|rest| rest.strip_suffix(b"\x1b\\"))
    {
        return (apc.len() <= 512 && apc.iter().all(|byte| (0x20..=0x7e).contains(byte)))
            .then_some(bytes);
    }

    let body = bytes.strip_prefix(b"\x1b[")?;
    if body == b"0n" {
        Some(bytes)
    } else if let Some(decrqm) = body
        .strip_prefix(b"?")
        .and_then(|rest| rest.strip_suffix(b"$y"))
        && let Some((mode, status)) = split_once_bytes(decrqm, b";")
        && numeric_fields(mode, Some(1))
        && matches!(status, b"0" | b"1" | b"2" | b"3" | b"4")
    {
        Some(bytes)
    } else if let Some(attributes) = body
        .strip_prefix(b"?")
        .and_then(|rest| rest.strip_suffix(b"c"))
    {
        numeric_fields(attributes, None).then_some(DEVICE_ATTRIBUTES.as_bytes())
    } else if let Some(attributes) = body
        .strip_prefix(b">")
        .and_then(|rest| rest.strip_suffix(b"c"))
    {
        numeric_fields(attributes, None).then_some(bytes)
    } else if let Some(cursor) = body.strip_suffix(b"R") {
        numeric_fields(cursor, Some(2)).then_some(bytes)
    } else if let Some(size) = body
        .strip_prefix(b"4;")
        .and_then(|rest| rest.strip_suffix(b"t"))
    {
        numeric_fields(size, Some(2)).then_some(bytes)
    } else if let Some(size) = body
        .strip_prefix(b"6;")
        .and_then(|rest| rest.strip_suffix(b"t"))
    {
        numeric_fields(size, Some(2)).then_some(bytes)
    } else if let Some(size) = body
        .strip_prefix(b"8;")
        .and_then(|rest| rest.strip_suffix(b"t"))
    {
        numeric_fields(size, Some(2)).then_some(bytes)
    } else if let Some(size) = body
        .strip_prefix(b"48;")
        .and_then(|rest| rest.strip_suffix(b"t"))
    {
        numeric_fields(size, Some(4)).then_some(bytes)
    } else if let Some(scheme) = body
        .strip_prefix(b"?997;")
        .and_then(|rest| rest.strip_suffix(b"n"))
    {
        matches!(scheme, b"1" | b"2").then_some(bytes)
    } else if let Some(kitty) = body
        .strip_prefix(b"?")
        .and_then(|rest| rest.strip_suffix(b"u"))
    {
        numeric_fields(kitty, Some(1)).then_some(bytes)
    } else {
        None
    }
}

fn split_once_bytes<'a>(bytes: &'a [u8], needle: &[u8]) -> Option<(&'a [u8], &'a [u8])> {
    let pos = bytes
        .windows(needle.len())
        .position(|window| window == needle)?;
    Some((&bytes[..pos], &bytes[pos + needle.len()..]))
}

fn valid_palette_index(bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && bytes.len() <= 3
        && bytes.iter().all(u8::is_ascii_digit)
        && std::str::from_utf8(bytes)
            .ok()
            .and_then(|s| s.parse::<u8>().ok())
            .is_some()
}

fn osc_rgb_triplet(bytes: &[u8]) -> bool {
    let mut parts = bytes.split(|&byte| byte == b'/');
    let Some(r) = parts.next() else { return false };
    let Some(g) = parts.next() else { return false };
    let Some(b) = parts.next() else { return false };
    parts.next().is_none()
        && [r, g, b]
            .into_iter()
            .all(|part| (1..=4).contains(&part.len()) && part.iter().all(u8::is_ascii_hexdigit))
}

fn numeric_fields(bytes: &[u8], count: Option<usize>) -> bool {
    let fields = bytes.split(|&byte| byte == b';');
    count.is_none_or(|count| fields.clone().count() == count)
        && fields
            .into_iter()
            .all(|field| !field.is_empty() && field.iter().all(u8::is_ascii_digit))
}

impl TrackedAnchor {
    fn resolve(&self) -> Option<(u32, u16, bool)> {
        let point = self.grid.point(PointSpace::Screen).ok().flatten()?;
        Some((point.y, point.x, self.inclusive))
    }
}

impl TrackedCommand {
    fn has_live_anchor(&self) -> bool {
        self.prompt.as_ref().is_some_and(TrackedGridRef::has_value)
            || self
                .output_start
                .as_ref()
                .is_some_and(|anchor| anchor.grid.has_value())
            || self
                .output_end
                .as_ref()
                .is_some_and(|anchor| anchor.grid.has_value())
    }

    fn resolve(&self) -> ResolvedCommand {
        ResolvedCommand {
            had_prompt: self.prompt.is_some(),
            prompt_y: self
                .prompt
                .as_ref()
                .and_then(|grid| grid.point(PointSpace::Screen).ok().flatten())
                .map(|point| point.y),
            had_start: self.output_start.is_some(),
            start: self.output_start.as_ref().and_then(TrackedAnchor::resolve),
            end: self.output_end.as_ref().and_then(TrackedAnchor::resolve),
            finished: self.finished,
        }
    }
}

struct ResolvedCommand {
    had_prompt: bool,
    prompt_y: Option<u32>,
    had_start: bool,
    start: Option<(u32, u16, bool)>,
    end: Option<(u32, u16, bool)>,
    finished: bool,
}

impl ResolvedCommand {
    fn export(self, base_y: u32, offsets: &HashMap<u32, ColumnOffsets>) -> Option<HistoryCommand> {
        if let Some((end_y, _, _)) = self.end
            && end_y < base_y
        {
            return None;
        }
        if !self.had_start && self.prompt_y.is_none_or(|prompt_y| prompt_y < base_y) {
            return None;
        }

        let prompt_row = self.prompt_y.and_then(|y| y.checked_sub(base_y));
        let mut truncated = self.had_prompt && prompt_row.is_none();

        let (output_start_row, output_start_offset) = if self.had_start {
            match self.start {
                Some((y, x, inclusive)) if y >= base_y => {
                    let row = y - base_y;
                    let offset = resolve_offset(offsets.get(&y), x, inclusive);
                    (Some(row), Some(offset))
                }
                _ => {
                    truncated = true;
                    (Some(0), Some(0))
                }
            }
        } else {
            (None, None)
        };

        let (output_end_row, output_end_offset) = if let Some((y, x, inclusive)) = self.end {
            if let (Some(sr), Some(so)) = (output_start_row, output_start_offset) {
                let row = y.checked_sub(base_y)?;
                let offset = resolve_offset(offsets.get(&y), x, inclusive);
                if (row, offset) < (sr, so) {
                    (Some(sr), Some(so))
                } else {
                    (Some(row), Some(offset))
                }
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

        Some(HistoryCommand {
            prompt_row,
            output_start_row,
            output_start_offset,
            output_end_row,
            output_end_offset,
            finished: self.finished,
            truncated,
        })
    }
}

fn resolve_offset(offsets: Option<&ColumnOffsets>, x: u16, inclusive: bool) -> u32 {
    let Some(offsets) = offsets else {
        return 0;
    };
    let slice = if inclusive {
        &offsets.ends
    } else {
        &offsets.starts
    };
    slice
        .get(usize::from(x))
        .copied()
        .unwrap_or_else(|| slice.last().copied().unwrap_or(0)) as u32
}

#[derive(Default)]
struct Prompt {
    phase: Option<bool>,
    terminated: Option<ShellMarker>,
    awaiting_st: bool,
    pending_directory: Option<ReportedDirectory>,
}

impl vte::Perform for Prompt {
    fn osc_dispatch(&mut self, params: &[&[u8]], bell_terminated: bool) {
        if let [b"633", b"P", prop, ..] = params
            && let Some(raw) = prop.strip_prefix(b"Cwd=")
        {
            if let Ok(value) = std::str::from_utf8(raw) {
                self.pending_directory =
                    corvid_protocol::reported_directory::parse_osc7_or_pwd(value);
            }
            return;
        }
        let marker = match params {
            [b"133" | b"633", b"A", rest @ ..] => ShellMarker::PromptStart {
                continuation: is_continuation_prompt(rest),
            },
            [b"133" | b"633", b"B", ..] => ShellMarker::PromptEnd,
            [b"133" | b"633", b"C", ..] => ShellMarker::CommandStart,
            [b"133" | b"633", b"D", ..] => ShellMarker::CommandEnd,
            [b"1337", b"SetMark", ..] => ShellMarker::Mark { label: None },
            [b"1337", param, ..] if param.starts_with(b"AddAnnotation=") => {
                let raw = param.strip_prefix(b"AddAnnotation=").unwrap_or_default();
                ShellMarker::Mark {
                    label: sanitize_annotation(raw),
                }
            }
            _ => return,
        };
        self.terminated = Some(marker);
        self.awaiting_st = !bell_terminated;
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], ignore: bool, byte: u8) {
        if !ignore && intermediates.is_empty() && byte == b'c' {
            self.terminated = Some(ShellMarker::Reset);
            self.awaiting_st = false;
        }
    }

    fn terminated(&self) -> bool {
        self.terminated.is_some()
    }
}

fn is_continuation_prompt(rest: &[&[u8]]) -> bool {
    rest.iter().any(|param| {
        param
            .split(|&byte| byte == b':')
            .any(|part| matches!(part, b"k=c" | b"k=s"))
    })
}

fn sanitize_annotation(raw: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(raw).ok()?.trim();
    if text.is_empty() || text.chars().any(char::is_control) {
        return None;
    }
    let mut end = text.len().min(MAX_ANNOTATION_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let clipped = text[..end].trim();
    (!clipped.is_empty()).then(|| clipped.to_owned())
}

fn encode_png_buffer(
    width: u32,
    height: u32,
    color: image::ColorType,
    data: &[u8],
) -> Result<Vec<u8>> {
    use image::ImageEncoder;
    let mut out = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new(&mut out);
    encoder.write_image(data, width, height, color.into())?;
    Ok(out)
}
