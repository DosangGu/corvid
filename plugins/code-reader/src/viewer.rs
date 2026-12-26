use corvid_plugin_sdk::{
    FileViewerState, HostClient, PaneCursorShape, PaneInput, PaneModifiers, PanePointerButton,
    PanePointerKind, PaneThemePalette, PresentOptions, WorkspaceReadFileRequest,
};

use crate::canvas::{OffscreenCanvas, TextRenderer, mix_rgb};
use crate::syntax::{GrammarPackRegistry, StyledSpan, TokenKind, token_color};

pub const READ_PAGE_BYTES: u32 = 128 * 1024;
const HEADER_HEIGHT_PX: i32 = 40;
const STATUS_BAR_HEIGHT_PX: i32 = 24;
const LINE_HEIGHT_PX: i32 = 20;
const FONT_SIZE_PX: f32 = 13.0;
const UI_FONT_SIZE_PX: f32 = 12.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ButtonRect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl ButtonRect {
    fn contains(self, px: f32, py: f32) -> bool {
        let x = px as i32;
        let y = py as i32;
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ViewerContent {
    Empty,
    Binary {
        total_bytes: u64,
    },
    Error(String),
    Text {
        lines: Vec<String>,
        loaded_bytes: u64,
        total_bytes: u64,
        truncated: bool,
    },
}

pub enum ViewerAction {
    None,
    Redraw,
    CopyText(String),
    Reload,
    LoadMore,
}

#[derive(Clone, Copy, Debug, Default)]
struct HeaderButtons {
    load_more: Option<ButtonRect>,
    copy_path: ButtonRect,
    reload: ButtonRect,
}

pub struct FileViewerModel {
    pub state: Option<FileViewerState>,
    pub content: ViewerContent,
    pub scroll_line: usize,
    pub anchor_start: Option<u32>,
    pub anchor_end: Option<u32>,
    pub search_active: bool,
    pub search_query: String,
    pub search_matches: Vec<(usize, usize)>,
    pub active_match: usize,
    pub theme: PaneThemePalette,
    pub width_px: u32,
    pub height_px: u32,
    pub scale_factor: f32,
    pub notice: Option<String>,
    header_buttons: HeaderButtons,
    gutter_width_px: i32,
    highlighted_lines: Vec<Vec<StyledSpan>>,
    highlight_cache_key: Option<(String, usize, u64)>,
}

impl FileViewerModel {
    pub fn new(theme: PaneThemePalette, width_px: u32, height_px: u32, scale_factor: f32) -> Self {
        Self {
            state: None,
            content: ViewerContent::Empty,
            scroll_line: 0,
            anchor_start: None,
            anchor_end: None,
            search_active: false,
            search_query: String::new(),
            search_matches: Vec::new(),
            active_match: 0,
            theme,
            width_px,
            height_px,
            scale_factor: scale_factor.max(1.0),
            notice: None,
            header_buttons: HeaderButtons::default(),
            gutter_width_px: 56,
            highlighted_lines: Vec::new(),
            highlight_cache_key: None,
        }
    }

    pub fn invalidate_highlights(&mut self) {
        self.highlight_cache_key = None;
        self.highlighted_lines.clear();
    }

    pub fn ensure_highlights(&mut self, grammars: &GrammarPackRegistry) {
        let ViewerContent::Text {
            lines,
            loaded_bytes,
            ..
        } = &self.content
        else {
            self.invalidate_highlights();
            return;
        };
        let path = self
            .state
            .as_ref()
            .map(|s| s.path.as_str())
            .unwrap_or("plain");
        let next_key = (path.to_owned(), lines.len(), *loaded_bytes);
        if self.highlight_cache_key.as_ref() == Some(&next_key) {
            return;
        }
        self.highlighted_lines = grammars.highlight_document(path, lines);
        self.highlight_cache_key = Some(next_key);
    }

    pub fn cached_line_spans(&self, line_idx: usize) -> Option<&[StyledSpan]> {
        self.highlighted_lines.get(line_idx).map(Vec::as_slice)
    }

    pub fn apply_state(&mut self, state: FileViewerState) {
        self.anchor_start = state.start_line;
        self.anchor_end = state.end_line.or(state.start_line);
        self.scroll_line = 0;
        self.search_active = false;
        self.search_query.clear();
        self.search_matches.clear();
        self.active_match = 0;
        self.notice = None;
        self.invalidate_highlights();
        self.state = Some(state);
    }

    pub fn load_file(&mut self, host: &HostClient, append: bool) {
        let Some(state) = self.state.clone() else {
            self.content = ViewerContent::Empty;
            return;
        };
        let offset = if append {
            match &self.content {
                ViewerContent::Text {
                    loaded_bytes,
                    truncated: true,
                    ..
                } => *loaded_bytes,
                _ => return,
            }
        } else {
            0
        };
        let req = WorkspaceReadFileRequest {
            workspace_id: state.workspace_id,
            relative_path: state.path.clone(),
            max_bytes: Some(READ_PAGE_BYTES),
            offset: Some(offset),
            host_id: state.host_id,
        };
        match host.workspace_read_file(req) {
            Ok(resp) => {
                if resp.is_binary {
                    self.content = ViewerContent::Binary {
                        total_bytes: resp.total_bytes,
                    };
                    self.scroll_line = 0;
                    return;
                }
                let text = String::from_utf8_lossy(&resp.content);
                let new_lines: Vec<String> = text.lines().map(str::to_owned).collect();
                let new_loaded = offset.saturating_add(resp.content.len() as u64);
                if append
                    && let ViewerContent::Text {
                        lines,
                        loaded_bytes,
                        total_bytes,
                        truncated,
                    } = &mut self.content
                {
                    lines.extend(new_lines);
                    *loaded_bytes = new_loaded;
                    *total_bytes = resp.total_bytes;
                    *truncated = resp.truncated;
                } else {
                    self.content = ViewerContent::Text {
                        lines: new_lines,
                        loaded_bytes: new_loaded,
                        total_bytes: resp.total_bytes,
                        truncated: resp.truncated,
                    };
                    self.scroll_to_anchor();
                }
                self.invalidate_highlights();
                self.recompute_search_matches();
            }
            Err(err) => {
                self.content = ViewerContent::Error(err.to_string());
            }
        }
    }

    pub fn scroll_to_anchor(&mut self) {
        let Some(start) = self.anchor_start else {
            return;
        };
        let visible = self.visible_rows();
        let target_idx = start.saturating_sub(1) as usize;
        let context_top = visible / 3;
        self.scroll_line = target_idx.saturating_sub(context_top);
        self.clamp_scroll();
    }

    fn visible_rows(&self) -> usize {
        let body_h =
            (self.height_px as i32 - HEADER_HEIGHT_PX - STATUS_BAR_HEIGHT_PX).max(LINE_HEIGHT_PX);
        (body_h / LINE_HEIGHT_PX).max(1) as usize
    }

    fn line_count(&self) -> usize {
        match &self.content {
            ViewerContent::Text { lines, .. } => lines.len(),
            _ => 0,
        }
    }

    fn clamp_scroll(&mut self) {
        let total = self.line_count();
        let max_scroll = total.saturating_sub(self.visible_rows());
        if self.scroll_line > max_scroll {
            self.scroll_line = max_scroll;
        }
    }

    fn recompute_search_matches(&mut self) {
        self.search_matches.clear();
        self.active_match = 0;
        let query = self.search_query.to_ascii_lowercase();
        if query.is_empty() {
            return;
        }
        if let ViewerContent::Text { lines, .. } = &self.content {
            for (row, line) in lines.iter().enumerate() {
                let lower = line.to_ascii_lowercase();
                if let Some(col) = lower.find(&query) {
                    self.search_matches.push((row, col));
                }
            }
        }
    }

    fn jump_to_match(&mut self, index: usize) {
        if self.search_matches.is_empty() {
            return;
        }
        self.active_match = index % self.search_matches.len();
        let (row, _) = self.search_matches[self.active_match];
        let visible = self.visible_rows();
        if row < self.scroll_line || row >= self.scroll_line + visible {
            self.scroll_line = row.saturating_sub(visible / 3);
            self.clamp_scroll();
        }
    }

    fn copy_target_text(&self) -> Option<String> {
        let state = self.state.as_ref()?;
        if let (Some(start), ViewerContent::Text { lines, .. }) = (self.anchor_start, &self.content)
        {
            let end = self.anchor_end.unwrap_or(start).max(start);
            let s_idx = start.saturating_sub(1) as usize;
            let e_idx = (end as usize).min(lines.len());
            if s_idx < e_idx {
                return Some(lines[s_idx..e_idx].join("\n"));
            }
        }
        Some(state.path.clone())
    }

    pub fn status_summary(&self) -> String {
        let Some(state) = &self.state else {
            return "File Viewer (empty)".to_owned();
        };
        let anchor = match (self.anchor_start, self.anchor_end) {
            (Some(s), Some(e)) if e > s => format!(":{s}-{e}"),
            (Some(s), _) => format!(":{s}"),
            _ => String::new(),
        };
        let detail = match &self.content {
            ViewerContent::Empty => "empty".to_owned(),
            ViewerContent::Binary { total_bytes } => format!("binary {total_bytes}B"),
            ViewerContent::Error(_) => "error".to_owned(),
            ViewerContent::Text {
                lines, truncated, ..
            } => {
                if *truncated {
                    format!("{} lines+", lines.len())
                } else {
                    format!("{} lines", lines.len())
                }
            }
        };
        format!("{}{anchor} ({detail})", state.path)
    }

    pub fn handle_input(&mut self, input: PaneInput) -> ViewerAction {
        match input {
            PaneInput::Theme(theme) => {
                self.theme = theme;
                ViewerAction::Redraw
            }
            PaneInput::Resize {
                width_px,
                height_px,
                scale_factor,
            } => {
                self.width_px = width_px;
                self.height_px = height_px;
                self.scale_factor = scale_factor.max(1.0);
                self.clamp_scroll();
                ViewerAction::Redraw
            }
            PaneInput::Scroll { delta_y, .. } => {
                let step = if delta_y.abs() >= 1.0 {
                    (delta_y.abs() / 16.0).ceil().max(1.0) as usize
                } else {
                    1
                };
                if delta_y > 0.0 {
                    self.scroll_line = self.scroll_line.saturating_sub(step);
                } else if delta_y < 0.0 {
                    self.scroll_line = self.scroll_line.saturating_add(step);
                }
                self.clamp_scroll();
                ViewerAction::Redraw
            }
            PaneInput::Pointer {
                kind: PanePointerKind::Down,
                button: PanePointerButton::Left,
                x,
                y,
                ..
            } => self.handle_click(x, y),
            PaneInput::Key {
                pressed: true,
                key,
                text,
                modifiers,
                ..
            } => self.handle_key(&key, text.as_deref(), modifiers),
            PaneInput::ImeCommit { text } if self.search_active => {
                self.search_query.push_str(&text);
                self.invalidate_highlights();
                self.recompute_search_matches();
                self.jump_to_match(0);
                ViewerAction::Redraw
            }
            _ => ViewerAction::None,
        }
    }

    fn handle_click(&mut self, x: f32, y: f32) -> ViewerAction {
        if self.header_buttons.reload.contains(x, y) {
            return ViewerAction::Reload;
        }
        if self.header_buttons.copy_path.contains(x, y)
            && let Some(state) = &self.state
        {
            self.notice = Some("Copied path".to_owned());
            return ViewerAction::CopyText(state.path.clone());
        }
        if let Some(rect) = self.header_buttons.load_more
            && rect.contains(x, y)
        {
            return ViewerAction::LoadMore;
        }
        let iy = y as i32;
        if iy >= HEADER_HEIGHT_PX
            && iy < self.height_px as i32 - STATUS_BAR_HEIGHT_PX
            && (x as i32) < self.gutter_width_px
        {
            let clicked_row =
                self.scroll_line + ((iy - HEADER_HEIGHT_PX) / LINE_HEIGHT_PX) as usize;
            if clicked_row < self.line_count() {
                let line_no = (clicked_row + 1) as u32;
                self.anchor_start = Some(line_no);
                self.anchor_end = Some(line_no);
                return ViewerAction::Redraw;
            }
        }
        ViewerAction::None
    }

    fn handle_key(
        &mut self,
        key: &str,
        text: Option<&str>,
        modifiers: PaneModifiers,
    ) -> ViewerAction {
        if self.search_active {
            match key {
                "escape" => {
                    self.search_active = false;
                    return ViewerAction::Redraw;
                }
                "enter" => {
                    self.search_active = false;
                    self.jump_to_match(self.active_match);
                    return ViewerAction::Redraw;
                }
                "backspace" => {
                    self.search_query.pop();
                    self.invalidate_highlights();
                    self.recompute_search_matches();
                    return ViewerAction::Redraw;
                }
                _ => {
                    if let Some(t) = text
                        && !modifiers.ctrl
                        && !modifiers.meta
                    {
                        self.search_query.push_str(t);
                        self.invalidate_highlights();
                        self.recompute_search_matches();
                        self.jump_to_match(0);
                        return ViewerAction::Redraw;
                    }
                    return ViewerAction::None;
                }
            }
        }

        if (modifiers.ctrl || modifiers.meta) && key.eq_ignore_ascii_case("c") {
            if let Some(text) = self.copy_target_text() {
                self.notice = Some("Copied selection".to_owned());
                return ViewerAction::CopyText(text);
            }
            return ViewerAction::None;
        }

        match key {
            "j" | "down" => {
                self.scroll_line = self.scroll_line.saturating_add(1);
                self.clamp_scroll();
                ViewerAction::Redraw
            }
            "k" | "up" => {
                self.scroll_line = self.scroll_line.saturating_sub(1);
                ViewerAction::Redraw
            }
            "pagedown" | "space" => {
                let page = self.visible_rows().saturating_sub(2).max(1);
                self.scroll_line = self.scroll_line.saturating_add(page);
                self.clamp_scroll();
                ViewerAction::Redraw
            }
            "pageup" => {
                let page = self.visible_rows().saturating_sub(2).max(1);
                self.scroll_line = self.scroll_line.saturating_sub(page);
                ViewerAction::Redraw
            }
            "g" if !modifiers.shift => {
                self.scroll_line = 0;
                ViewerAction::Redraw
            }
            "G" => {
                self.scroll_line = self.line_count();
                self.clamp_scroll();
                ViewerAction::Redraw
            }
            "/" => {
                self.search_active = true;
                ViewerAction::Redraw
            }
            "n" => {
                if !self.search_matches.is_empty() {
                    self.jump_to_match(self.active_match + 1);
                }
                ViewerAction::Redraw
            }
            "N" => {
                if !self.search_matches.is_empty() {
                    let prev = self
                        .active_match
                        .checked_sub(1)
                        .unwrap_or(self.search_matches.len() - 1);
                    self.jump_to_match(prev);
                }
                ViewerAction::Redraw
            }
            "c" => {
                if let Some(text) = self.copy_target_text() {
                    self.notice = Some("Copied".to_owned());
                    ViewerAction::CopyText(text)
                } else {
                    ViewerAction::None
                }
            }
            "r" => ViewerAction::Reload,
            "m" => ViewerAction::LoadMore,
            _ => ViewerAction::None,
        }
    }

    pub fn render(
        &mut self,
        buf: &mut [u8],
        stride_bytes: u32,
        text_renderer: &mut TextRenderer,
        grammars: &GrammarPackRegistry,
    ) -> PresentOptions {
        let w = self.width_px as i32;
        let h = self.height_px as i32;
        let bg = self.theme.background_rgb;
        let surface = self.theme.surface_rgb;
        let fg = self.theme.foreground_rgb;
        let muted = self.theme.muted_rgb;
        let accent = self.theme.accent_rgb;
        let border = self.theme.border_rgb;
        let dark = self.theme.dark;

        let mut canvas = OffscreenCanvas::new(buf, self.width_px, self.height_px, stride_bytes);
        canvas.clear(bg);

        // Header bar
        canvas.fill_rect(0, 0, w, HEADER_HEIGHT_PX, surface, 255);
        canvas.draw_hline(0, HEADER_HEIGHT_PX - 1, w, border, 255);

        self.ensure_highlights(grammars);
        let path_label = self
            .state
            .as_ref()
            .map(|s| s.path.as_str())
            .unwrap_or("No file opened");
        let syntax_badge = self
            .state
            .as_ref()
            .map(|s| grammars.badge_for_path(&s.path))
            .unwrap_or_else(|| "plain".to_owned());

        let mut right_x = w - 10;
        let reload_w = 58;
        let reload_rect = ButtonRect {
            x: right_x - reload_w,
            y: 8,
            w: reload_w,
            h: 24,
        };
        draw_button(
            &mut canvas,
            text_renderer,
            reload_rect,
            "Reload",
            surface,
            border,
            fg,
            accent,
        );
        right_x = reload_rect.x - 6;

        let copy_w = 78;
        let copy_rect = ButtonRect {
            x: right_x - copy_w,
            y: 8,
            w: copy_w,
            h: 24,
        };
        draw_button(
            &mut canvas,
            text_renderer,
            copy_rect,
            "Copy Path",
            surface,
            border,
            fg,
            accent,
        );
        right_x = copy_rect.x - 6;

        let load_more_rect = if matches!(
            self.content,
            ViewerContent::Text {
                truncated: true,
                ..
            }
        ) {
            let lm_w = 82;
            let rect = ButtonRect {
                x: right_x - lm_w,
                y: 8,
                w: lm_w,
                h: 24,
            };
            draw_button(
                &mut canvas,
                text_renderer,
                rect,
                "Load More",
                surface,
                accent,
                accent,
                accent,
            );
            right_x = rect.x - 6;
            Some(rect)
        } else {
            None
        };
        self.header_buttons = HeaderButtons {
            load_more: load_more_rect,
            copy_path: copy_rect,
            reload: reload_rect,
        };

        let badge_w = text_renderer.measure_text(&syntax_badge, 11.0, true) + 14;
        let badge_x = right_x - badge_w;
        let title_right = if badge_x > 140 {
            canvas.fill_rounded_rect(
                badge_x,
                10,
                badge_w,
                20,
                4,
                mix_rgb(surface, accent, 45),
                255,
            );
            text_renderer.draw_text(
                &mut canvas,
                badge_x + 7,
                11,
                &syntax_badge,
                11.0,
                18.0,
                accent,
                true,
            );
            badge_x
        } else {
            right_x
        };

        let title_clip_w = (title_right - 18).max(0);
        if title_clip_w > 16 {
            canvas.with_clip(12, 0, title_clip_w, HEADER_HEIGHT_PX, |c| {
                text_renderer.draw_text(c, 12, 10, path_label, FONT_SIZE_PX, 20.0, fg, true);
            });
        }

        // Body
        let body_y = HEADER_HEIGHT_PX;
        let body_h = (h - HEADER_HEIGHT_PX - STATUS_BAR_HEIGHT_PX).max(0);
        match &self.content {
            ViewerContent::Empty => {
                text_renderer.draw_text(
                    &mut canvas,
                    24,
                    body_y + 24,
                    "Click a remote OSC 8 file:// link or open a file from a workspace.",
                    FONT_SIZE_PX,
                    20.0,
                    muted,
                    false,
                );
            }
            ViewerContent::Binary { total_bytes } => {
                let msg = format!("Binary file ({total_bytes} bytes) — preview disabled.");
                text_renderer.draw_text(
                    &mut canvas,
                    24,
                    body_y + 24,
                    &msg,
                    FONT_SIZE_PX,
                    20.0,
                    muted,
                    false,
                );
            }
            ViewerContent::Error(err) => {
                let msg = format!("Unable to read file: {err}");
                let err_color = if dark { 0xf87171 } else { 0xb91c1c };
                text_renderer.draw_text(
                    &mut canvas,
                    24,
                    body_y + 24,
                    &msg,
                    FONT_SIZE_PX,
                    20.0,
                    err_color,
                    false,
                );
            }
            ViewerContent::Text { lines, .. } => {
                let digits = lines.len().max(1).to_string().len().max(3);
                self.gutter_width_px = (digits as i32 * 9 + 20).clamp(48, 96);
                let gutter_bg = mix_rgb(bg, surface, 120);
                canvas.fill_rect(0, body_y, self.gutter_width_px, body_h, gutter_bg, 255);
                canvas.draw_vline(self.gutter_width_px - 1, body_y, body_h, border, 255);

                let visible = self.visible_rows();
                let anchor_bg = mix_rgb(bg, accent, 48);
                let match_bg = mix_rgb(bg, 0xeab308, 64);

                for row_offset in 0..visible {
                    let idx = self.scroll_line + row_offset;
                    if idx >= lines.len() {
                        break;
                    }
                    let line_no = (idx + 1) as u32;
                    let y = body_y + row_offset as i32 * LINE_HEIGHT_PX;
                    let anchored = match (self.anchor_start, self.anchor_end) {
                        (Some(s), Some(e)) => line_no >= s && line_no <= e.max(s),
                        (Some(s), None) => line_no == s,
                        _ => false,
                    };
                    if anchored {
                        canvas.fill_rect(0, y, w, LINE_HEIGHT_PX, anchor_bg, 255);
                        canvas.fill_rect(0, y, 3, LINE_HEIGHT_PX, accent, 255);
                    } else if self.search_matches.iter().any(|(r, _)| *r == idx) {
                        canvas.fill_rect(
                            self.gutter_width_px,
                            y,
                            w - self.gutter_width_px,
                            LINE_HEIGHT_PX,
                            match_bg,
                            180,
                        );
                    }

                    let num_str = line_no.to_string();
                    let num_w = text_renderer.measure_text(&num_str, FONT_SIZE_PX, true);
                    let num_color = if anchored { accent } else { muted };
                    text_renderer.draw_text(
                        &mut canvas,
                        (self.gutter_width_px - num_w - 10).max(4),
                        y + 1,
                        &num_str,
                        FONT_SIZE_PX,
                        LINE_HEIGHT_PX as f32,
                        num_color,
                        true,
                    );

                    let line = &lines[idx];
                    let fallback;
                    let spans = match self.highlighted_lines.get(idx) {
                        Some(cached) => cached.as_slice(),
                        None => {
                            fallback = grammars.highlight_line(path_label, line);
                            &fallback
                        }
                    };
                    let code_x = self.gutter_width_px + 10;
                    canvas.with_clip(code_x, y, (w - code_x - 10).max(0), LINE_HEIGHT_PX, |c| {
                        let mut cx = code_x;
                        for span in spans {
                            let Some(segment) = line.get(span.start..span.end) else {
                                continue;
                            };
                            let color = token_color(span.kind, fg, muted, accent, dark);
                            if span.kind == TokenKind::DiffAdd {
                                c.fill_rect(
                                    self.gutter_width_px,
                                    y,
                                    w - self.gutter_width_px,
                                    LINE_HEIGHT_PX,
                                    if dark { 0x163826 } else { 0xdcfce7 },
                                    255,
                                );
                            } else if span.kind == TokenKind::DiffRemove {
                                c.fill_rect(
                                    self.gutter_width_px,
                                    y,
                                    w - self.gutter_width_px,
                                    LINE_HEIGHT_PX,
                                    if dark { 0x3b181d } else { 0xfee2e2 },
                                    255,
                                );
                            }
                            cx += text_renderer.draw_text(
                                c,
                                cx,
                                y + 1,
                                segment,
                                FONT_SIZE_PX,
                                LINE_HEIGHT_PX as f32,
                                color,
                                true,
                            );
                        }
                    });
                }

                // Scrollbar
                if lines.len() > visible && body_h > 12 {
                    let bar_h = ((body_h as usize * visible) / lines.len()).max(20) as i32;
                    let max_scroll = lines.len().saturating_sub(visible).max(1);
                    let bar_y =
                        body_y + ((body_h - bar_h) * self.scroll_line as i32) / max_scroll as i32;
                    canvas.fill_rounded_rect(w - 7, bar_y, 5, bar_h, 2, muted, 150);
                }
            }
        }

        // Status bar
        let status_y = h - STATUS_BAR_HEIGHT_PX;
        canvas.fill_rect(0, status_y, w, STATUS_BAR_HEIGHT_PX, surface, 255);
        canvas.draw_hline(0, status_y, w, border, 255);
        let status_text = if self.search_active {
            format!(
                "/{}  ({} matches)",
                self.search_query,
                self.search_matches.len()
            )
        } else if let Some(notice) = &self.notice {
            format!("{notice} · {}", self.status_summary())
        } else {
            format!(
                "{} · j/k scroll · / search · c copy · r reload",
                self.status_summary()
            )
        };
        text_renderer.draw_text(
            &mut canvas,
            10,
            status_y + 3,
            &status_text,
            UI_FONT_SIZE_PX,
            18.0,
            muted,
            false,
        );

        PresentOptions {
            dirty_rects: Vec::new(),
            cursor_shape: PaneCursorShape::Default,
            ime_cursor_rect: None,
            status_summary: Some(self.status_summary()),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_button(
    canvas: &mut OffscreenCanvas<'_>,
    text_renderer: &mut TextRenderer,
    rect: ButtonRect,
    label: &str,
    surface: u32,
    border: u32,
    fg: u32,
    _accent: u32,
) {
    canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, 4, surface, 255);
    canvas.stroke_rect(rect.x, rect.y, rect.w, rect.h, border, 255);
    let tw = text_renderer.measure_text(label, 11.0, false);
    text_renderer.draw_text(
        canvas,
        rect.x + ((rect.w - tw) / 2).max(4),
        rect.y + 4,
        label,
        11.0,
        16.0,
        fg,
        false,
    );
}
