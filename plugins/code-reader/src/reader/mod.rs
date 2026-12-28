mod code;
mod diff;
mod header;

use corvid_code_guide::protocol::{
    CODE_GUIDE_SERVICE_ID, CodeSpotlight, ReadingSession, UserReadingContext,
};
use corvid_plugin_sdk::{
    FileViewerState, HostClient, PaneCursorShape, PaneInput, PaneModifiers, PanePixelRect,
    PanePointerButton, PanePointerKind, PaneThemePalette, PresentOptions, WorkspaceGitQueryRequest,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::canvas::{OffscreenCanvas, TextRenderer};
use crate::syntax::GrammarPackRegistry;
use crate::ui::{UiRect, compute_reader_shell};
use crate::viewer::FileViewerModel;

pub use diff::DiffViewState;

pub const CODE_READER_VIEW_KIND: &str = "code_reader";
const FOLD_BAR_H: i32 = 30;
const CODE_LINE_H: i32 = 22;
const DEFAULT_CONTEXT_LINES: usize = 3;
const EXPAND_STEP_LINES: usize = 20;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentView {
    #[default]
    Code,
    Diff,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeReaderPaneState {
    #[serde(default)]
    pub host_id: Option<Uuid>,
    pub workspace_id: Uuid,
    #[serde(default)]
    pub session_id: Option<Uuid>,
    #[serde(default)]
    pub view: ContentView,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryEntry {
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub step_id: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct HitMap {
    pub(crate) follow_toggle: UiRect,
    pub(crate) banner_follow: Option<UiRect>,
    pub(crate) step_prev: UiRect,
    pub(crate) step_next: UiRect,
    pub(crate) layout_flip: UiRect,
    pub(crate) layout_swap: UiRect,
    pub(crate) fold_toggle: UiRect,
    pub(crate) diff_toggle: UiRect,
    pub(crate) fold_above_bar: Option<UiRect>,
    pub(crate) fold_above_plus: Option<UiRect>,
    pub(crate) fold_above_all: Option<UiRect>,
    pub(crate) fold_below_bar: Option<UiRect>,
    pub(crate) fold_below_plus: Option<UiRect>,
    pub(crate) fold_below_all: Option<UiRect>,
}

pub enum ReaderAction {
    None,
    Redraw,
    CopyText(String),
    LoadDiff,
    SyncContext,
    FlipSplitAxis,
    SwapPanes,
}

pub struct CodeReaderModel {
    pub host_id: Option<Uuid>,
    pub workspace_id: Uuid,
    pub tab_id: Uuid,
    pub pane_id: Uuid,
    pub view: ContentView,
    pub session: Option<ReadingSession>,
    pub active_step_id: Option<String>,
    pub active_spotlight: Option<CodeSpotlight>,
    pub following_agent: bool,
    pub pending_spotlight: Option<CodeSpotlight>,
    pub dim_surrounding: bool,
    pub last_pane_title: Option<String>,
    pub focus_context_folded: bool,
    pub context_before: usize,
    pub context_after: usize,
    pub folded_scroll: usize,
    pub history: Vec<HistoryEntry>,
    pub history_idx: usize,
    pub viewer: FileViewerModel,
    pub diff: DiffViewState,
    pub notice: Option<String>,
    pub guide_available: bool,
    pub theme: PaneThemePalette,
    pub width_px: u32,
    pub height_px: u32,
    pub scale_factor: f32,
    pub(crate) hits: HitMap,
}

impl CodeReaderModel {
    pub fn new(
        host_id: Option<Uuid>,
        workspace_id: Uuid,
        theme: PaneThemePalette,
        width_px: u32,
        height_px: u32,
        scale_factor: f32,
    ) -> Self {
        Self {
            host_id,
            workspace_id,
            tab_id: Uuid::nil(),
            pane_id: Uuid::nil(),
            view: ContentView::Code,
            session: None,
            active_step_id: None,
            active_spotlight: None,
            following_agent: true,
            pending_spotlight: None,
            dim_surrounding: true,
            last_pane_title: None,
            focus_context_folded: true,
            context_before: DEFAULT_CONTEXT_LINES,
            context_after: DEFAULT_CONTEXT_LINES,
            folded_scroll: 0,
            history: Vec::new(),
            history_idx: 0,
            viewer: FileViewerModel::new(theme, width_px, height_px, scale_factor),
            diff: DiffViewState::default(),
            notice: None,
            guide_available: false,
            theme,
            width_px,
            height_px,
            scale_factor: scale_factor.max(1.0),
            hits: HitMap::default(),
        }
    }

    pub fn logical_width(&self) -> u32 {
        let scale = self.scale_factor.max(1.0);
        ((self.width_px as f32 / scale).round() as u32).max(1)
    }

    pub fn logical_height(&self) -> u32 {
        let scale = self.scale_factor.max(1.0);
        ((self.height_px as f32 / scale).round() as u32).max(1)
    }

    /// Returns 1-based `(current_step, total_steps)` when the active session has steps.
    pub fn step_position(&self) -> Option<(usize, usize)> {
        let session = self.session.as_ref()?;
        let total = session.steps.len();
        if total == 0 {
            return None;
        }
        let idx = self
            .active_step_id
            .as_deref()
            .and_then(|id| session.steps.iter().position(|s| s.id == id))
            .unwrap_or(0);
        Some((idx + 1, total))
    }

    pub fn pane_title(&self) -> String {
        let raw = if let Some(path) = self.viewer.state.as_ref().map(|s| s.path.as_str()) {
            let file = path.rsplit('/').next().unwrap_or(path);
            format!("Code Reader · {file}")
        } else if let Some(title) = self
            .session
            .as_ref()
            .map(|s| s.title.trim())
            .filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case("Quick Spotlight"))
        {
            format!("Code Reader · {title}")
        } else {
            "Code Reader".to_owned()
        };
        let cleaned = sanitize_title(&raw);
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            "Code Reader".to_owned()
        } else {
            truncate_chars_with_ellipsis(trimmed, 42)
        }
    }

    pub fn sync_pane_title(&mut self, instance_id: Uuid, host: &HostClient) {
        let next = self.pane_title();
        if self.last_pane_title.as_deref() == Some(next.as_str()) {
            return;
        }
        if host
            .update_pane_meta(instance_id, Some(Some(next.clone())), None, None)
            .is_ok()
        {
            self.last_pane_title = Some(next);
        }
    }

    pub fn reset_fold_window(&mut self) {
        self.context_before = DEFAULT_CONTEXT_LINES;
        self.context_after = DEFAULT_CONTEXT_LINES;
        self.folded_scroll = 0;
    }

    /// Computes `(vis_start, vis_end, focus_start, focus_end)` 0-indexed line bounds when folded.
    pub fn folded_window(&self, total_lines: usize) -> Option<(usize, usize, usize, usize)> {
        if !self.focus_context_folded || total_lines == 0 {
            return None;
        }
        let start = self.viewer.anchor_start?;
        let end = self.viewer.anchor_end.unwrap_or(start).max(start);
        let focus_s = start.saturating_sub(1) as usize;
        if focus_s >= total_lines {
            return None;
        }
        let focus_e = (end.saturating_sub(1) as usize).min(total_lines - 1);
        let vis_start = focus_s.saturating_sub(self.context_before);
        let vis_end = focus_e
            .saturating_add(1)
            .saturating_add(self.context_after)
            .min(total_lines);
        Some((vis_start, vis_end, focus_s, focus_e))
    }

    pub fn apply_session(&mut self, session: ReadingSession, host: Option<&HostClient>) {
        let should_follow = self.following_agent || self.session.is_none();
        self.session = Some(session.clone());
        if let Some(spot) = session.spotlight {
            self.apply_spotlight(spot, host);
        } else if should_follow && let Some(first) = session.steps.first() {
            self.active_spotlight = None;
            self.active_step_id = Some(first.id.clone());
            self.view = ContentView::Code;
            self.open_pointer(
                &first.primary_target.relative_path,
                first.primary_target.start_line,
                first.primary_target.end_line,
                Some(first.id.clone()),
                host,
            );
        }
    }

    pub fn apply_spotlight(&mut self, spotlight: CodeSpotlight, host: Option<&HostClient>) {
        if self.following_agent {
            self.pending_spotlight = None;
            self.active_spotlight = Some(spotlight.clone());
            self.active_step_id = spotlight.step_id.clone();
            self.dim_surrounding = spotlight.dim_surrounding;
            self.view = ContentView::Code;
            self.open_pointer(
                &spotlight.target.relative_path,
                spotlight.target.start_line,
                spotlight.target.end_line,
                spotlight.step_id,
                host,
            );
        } else {
            self.pending_spotlight = Some(spotlight);
        }
    }

    pub fn apply_file_state(&mut self, state: FileViewerState, host: Option<&HostClient>) {
        self.active_spotlight = None;
        self.active_step_id = None;
        self.view = ContentView::Code;
        if let Some(start) = state.start_line {
            let end = state.end_line.unwrap_or(start).max(start);
            self.open_pointer(&state.path, start, end, None, host);
            return;
        }
        self.focus_context_folded = false;
        self.folded_scroll = 0;
        self.viewer.apply_state(state);
        if let Some(host) = host {
            self.viewer.load_file(host, false);
        }
    }

    pub fn open_pointer(
        &mut self,
        path: &str,
        start_line: u32,
        end_line: u32,
        step_id: Option<String>,
        host: Option<&HostClient>,
    ) {
        let entry = HistoryEntry {
            path: path.to_owned(),
            start_line: start_line.max(1),
            end_line: end_line.max(start_line.max(1)),
            step_id,
        };
        if self.history_idx + 1 < self.history.len() {
            self.history.truncate(self.history_idx + 1);
        }
        if self.history.last() != Some(&entry) {
            self.history.push(entry.clone());
            if self.history.len() > 64 {
                self.history.remove(0);
            }
            self.history_idx = self.history.len().saturating_sub(1);
        }
        self.reset_fold_window();
        self.viewer.apply_state(FileViewerState {
            host_id: self.host_id,
            workspace_id: self.workspace_id,
            path: entry.path,
            start_line: Some(entry.start_line),
            end_line: Some(entry.end_line),
            source_uri: None,
        });
        if let Some(host) = host {
            self.viewer.load_file(host, false);
        }
    }

    pub fn step_prev(&mut self, host: Option<&HostClient>) -> bool {
        let Some((cur, _)) = self.step_position() else {
            return false;
        };
        if cur <= 1 {
            return false;
        }
        self.select_step_by_index(cur - 2, host)
    }

    pub fn step_next(&mut self, host: Option<&HostClient>) -> bool {
        let Some((cur, total)) = self.step_position() else {
            return false;
        };
        if cur >= total {
            return false;
        }
        self.select_step_by_index(cur, host)
    }

    fn select_step_by_index(&mut self, idx: usize, host: Option<&HostClient>) -> bool {
        let Some(step) = self
            .session
            .as_ref()
            .and_then(|s| s.steps.get(idx))
            .cloned()
        else {
            return false;
        };
        self.active_step_id = Some(step.id.clone());
        self.active_spotlight = None;
        self.following_agent = false;
        self.view = ContentView::Code;
        self.open_pointer(
            &step.primary_target.relative_path,
            step.primary_target.start_line,
            step.primary_target.end_line,
            Some(step.id),
            host,
        );
        true
    }

    pub fn history_back(&mut self, host: Option<&HostClient>) -> bool {
        if self.history.is_empty() || self.history_idx == 0 {
            return false;
        }
        self.history_idx -= 1;
        self.following_agent = false;
        self.load_history_entry(host);
        true
    }

    pub fn history_forward(&mut self, host: Option<&HostClient>) -> bool {
        if self.history_idx + 1 >= self.history.len() {
            return false;
        }
        self.history_idx += 1;
        self.following_agent = false;
        self.load_history_entry(host);
        true
    }

    fn load_history_entry(&mut self, host: Option<&HostClient>) {
        let Some(entry) = self.history.get(self.history_idx).cloned() else {
            return;
        };
        self.active_step_id = entry.step_id;
        self.view = ContentView::Code;
        self.reset_fold_window();
        self.viewer.apply_state(FileViewerState {
            host_id: self.host_id,
            workspace_id: self.workspace_id,
            path: entry.path,
            start_line: Some(entry.start_line),
            end_line: Some(entry.end_line),
            source_uri: None,
        });
        if let Some(host) = host {
            self.viewer.load_file(host, false);
        }
    }

    pub fn current_context(&self) -> UserReadingContext {
        UserReadingContext {
            workspace_id: self.workspace_id,
            session_id: self.session.as_ref().map(|s| s.session_id),
            active_step_id: self.active_step_id.clone(),
            active_path: self.viewer.state.as_ref().map(|s| s.path.clone()),
            selection_start_line: self.viewer.anchor_start,
            selection_end_line: self.viewer.anchor_end,
            following_agent: self.following_agent,
            updated_unix_ms: 0,
        }
    }

    pub fn status_summary(&self) -> String {
        match self.view {
            ContentView::Diff => "Code Reader · Diff".to_owned(),
            ContentView::Code => {
                let follow = if self.following_agent {
                    "follow"
                } else {
                    "detour"
                };
                if let (Some(session), Some((cur, total))) = (&self.session, self.step_position()) {
                    format!("{} ({cur}/{total}, {follow})", session.title)
                } else if self.viewer.state.is_some() {
                    self.viewer.status_summary()
                } else {
                    format!("Code Reader · {follow}")
                }
            }
        }
    }

    pub fn load_git_diff(&mut self, host: &HostClient) {
        let resp = host.workspace_git_query(WorkspaceGitQueryRequest {
            workspace_id: self.workspace_id,
            op: "diff".to_owned(),
            args: Vec::new(),
            max_bytes: Some(128 * 1024),
            host_id: self.host_id,
        });
        match resp {
            Ok(diff) => {
                self.diff.apply_git_diff(&diff.stdout, diff.truncated);
                self.notice = None;
            }
            Err(err) => {
                let msg = err.to_string();
                self.diff.set_error(msg.clone());
                self.notice = Some(format!("Diff unavailable: {msg}"));
            }
        }
    }

    pub fn sync_context(&self, host: &HostClient) {
        let _ = call_guide_json::<_, UserReadingContext>(
            host,
            self.host_id,
            "update_reader_context",
            &self.current_context(),
        );
    }

    pub fn handle_input(&mut self, input: PaneInput, host: Option<&HostClient>) -> ReaderAction {
        match input {
            PaneInput::Theme(theme) => {
                self.theme = theme;
                self.viewer.theme = theme;
                ReaderAction::Redraw
            }
            PaneInput::Resize {
                width_px,
                height_px,
                scale_factor,
            } => {
                self.width_px = width_px;
                self.height_px = height_px;
                self.scale_factor = scale_factor.max(1.0);
                self.viewer.width_px = width_px;
                self.viewer.height_px = height_px;
                self.viewer.scale_factor = self.scale_factor;
                ReaderAction::Redraw
            }
            PaneInput::Scroll {
                delta_x,
                delta_y,
                x,
                y,
                pixel_delta,
                modifiers,
            } => {
                let scale = self.scale_factor.max(1.0);
                let logical_dy = if pixel_delta {
                    delta_y / scale
                } else {
                    delta_y
                };
                let step = if logical_dy.abs() >= 1.0 {
                    (logical_dy.abs() / 16.0).ceil().max(1.0) as usize
                } else {
                    1
                };
                if self.view == ContentView::Diff {
                    if logical_dy > 0.0 {
                        self.diff.scroll_up(step);
                    } else if logical_dy < 0.0 {
                        self.diff.scroll_down(step);
                    }
                    return ReaderAction::Redraw;
                }
                if self.focus_context_folded && self.viewer.anchor_start.is_some() {
                    if logical_dy > 0.0 {
                        self.folded_scroll = self.folded_scroll.saturating_sub(step);
                    } else if logical_dy < 0.0 {
                        self.folded_scroll = self.folded_scroll.saturating_add(step);
                    }
                    return ReaderAction::Redraw;
                }
                let _ = self.viewer.handle_input(PaneInput::Scroll {
                    delta_x,
                    delta_y,
                    x,
                    y,
                    pixel_delta,
                    modifiers,
                });
                ReaderAction::Redraw
            }
            PaneInput::Pointer {
                kind: PanePointerKind::Down,
                button: PanePointerButton::Left,
                x,
                y,
                ..
            } => {
                let scale = self.scale_factor.max(1.0);
                self.handle_click(x / scale, y / scale, host)
            }
            PaneInput::Key {
                pressed: true,
                key,
                text,
                modifiers,
                ..
            } => self.handle_key(&key, text.as_deref(), modifiers, host),
            other => {
                if self.view == ContentView::Code {
                    let _ = self.viewer.handle_input(other);
                    return ReaderAction::Redraw;
                }
                ReaderAction::None
            }
        }
    }

    fn handle_click(&mut self, x: f32, y: f32, host: Option<&HostClient>) -> ReaderAction {
        if self.hits.step_prev.contains(x, y) {
            if self.step_prev(host) {
                return ReaderAction::SyncContext;
            }
            return ReaderAction::None;
        }
        if self.hits.step_next.contains(x, y) {
            if self.step_next(host) {
                return ReaderAction::SyncContext;
            }
            return ReaderAction::None;
        }
        if self.hits.diff_toggle.contains(x, y) {
            if self.view == ContentView::Diff {
                self.view = ContentView::Code;
                return ReaderAction::Redraw;
            }
            self.view = ContentView::Diff;
            return ReaderAction::LoadDiff;
        }
        if self.hits.fold_toggle.contains(x, y) {
            self.focus_context_folded = !self.focus_context_folded;
            if !self.focus_context_folded {
                self.viewer.scroll_to_anchor();
            } else {
                self.folded_scroll = 0;
            }
            return ReaderAction::Redraw;
        }
        if self.hits.follow_toggle.contains(x, y) {
            self.following_agent = !self.following_agent;
            if self.following_agent
                && let Some(spot) = self.pending_spotlight.take()
            {
                self.apply_spotlight(spot, host);
            }
            return ReaderAction::SyncContext;
        }
        if let Some(banner_btn) = self.hits.banner_follow
            && banner_btn.contains(x, y)
            && let Some(spot) = self.pending_spotlight.take()
        {
            self.following_agent = true;
            self.apply_spotlight(spot, host);
            return ReaderAction::SyncContext;
        }
        if self.hits.layout_flip.contains(x, y) {
            return ReaderAction::FlipSplitAxis;
        }
        if self.hits.layout_swap.contains(x, y) {
            return ReaderAction::SwapPanes;
        }

        if self.view == ContentView::Code {
            if let Some(all_btn) = self.hits.fold_above_all
                && all_btn.contains(x, y)
            {
                self.focus_context_folded = false;
                self.viewer.scroll_to_anchor();
                return ReaderAction::Redraw;
            }
            if let Some(plus_btn) = self.hits.fold_above_plus
                && plus_btn.contains(x, y)
            {
                self.context_before = self.context_before.saturating_add(EXPAND_STEP_LINES);
                return ReaderAction::Redraw;
            }
            if let Some(bar) = self.hits.fold_above_bar
                && bar.contains(x, y)
            {
                self.context_before = self.context_before.saturating_add(EXPAND_STEP_LINES);
                return ReaderAction::Redraw;
            }
            if let Some(all_btn) = self.hits.fold_below_all
                && all_btn.contains(x, y)
            {
                self.focus_context_folded = false;
                self.viewer.scroll_to_anchor();
                return ReaderAction::Redraw;
            }
            if let Some(plus_btn) = self.hits.fold_below_plus
                && plus_btn.contains(x, y)
            {
                self.context_after = self.context_after.saturating_add(EXPAND_STEP_LINES);
                return ReaderAction::Redraw;
            }
            if let Some(bar) = self.hits.fold_below_bar
                && bar.contains(x, y)
            {
                self.context_after = self.context_after.saturating_add(EXPAND_STEP_LINES);
                return ReaderAction::Redraw;
            }
        }
        ReaderAction::None
    }

    fn handle_key(
        &mut self,
        key: &str,
        text: Option<&str>,
        modifiers: PaneModifiers,
        host: Option<&HostClient>,
    ) -> ReaderAction {
        if modifiers.alt && key == "left" {
            self.history_back(host);
            return ReaderAction::SyncContext;
        }
        if modifiers.alt && key == "right" {
            self.history_forward(host);
            return ReaderAction::SyncContext;
        }

        match key {
            "[" => {
                if self.step_prev(host) {
                    ReaderAction::SyncContext
                } else {
                    ReaderAction::None
                }
            }
            "]" => {
                if self.step_next(host) {
                    ReaderAction::SyncContext
                } else {
                    ReaderAction::None
                }
            }
            "d" => {
                self.dim_surrounding = !self.dim_surrounding;
                ReaderAction::Redraw
            }
            "e" if self.view == ContentView::Code => {
                self.focus_context_folded = !self.focus_context_folded;
                if !self.focus_context_folded {
                    self.viewer.scroll_to_anchor();
                } else {
                    self.folded_scroll = 0;
                }
                ReaderAction::Redraw
            }
            "f" => {
                self.following_agent = !self.following_agent;
                if self.following_agent
                    && let Some(spot) = self.pending_spotlight.take()
                {
                    self.apply_spotlight(spot, host);
                }
                ReaderAction::SyncContext
            }
            _ => {
                if self.view == ContentView::Diff {
                    match key {
                        "j" | "down" => self.diff.scroll_down(1),
                        "k" | "up" => self.diff.scroll_up(1),
                        "pagedown" => self.diff.scroll_down(15),
                        "pageup" => self.diff.scroll_up(15),
                        "home" => self.diff.scroll_line = 0,
                        "end" => self.diff.scroll_line = self.diff.lines.len().saturating_sub(1),
                        _ => return ReaderAction::None,
                    }
                    return ReaderAction::Redraw;
                }
                let _ = self.viewer.handle_input(PaneInput::Key {
                    pressed: true,
                    repeat: false,
                    key: key.to_owned(),
                    text: text.map(str::to_owned),
                    modifiers,
                });
                ReaderAction::Redraw
            }
        }
    }

    pub fn ime_cursor_rect(&self) -> Option<PanePixelRect> {
        None
    }

    pub fn render(
        &mut self,
        buf: &mut [u8],
        stride_bytes: u32,
        text_renderer: &mut TextRenderer,
        grammars: &GrammarPackRegistry,
    ) -> PresentOptions {
        let logical_w = self.logical_width();
        let logical_h = self.logical_height();
        let shell =
            compute_reader_shell(logical_w, logical_h, true, self.pending_spotlight.is_some());

        let bg = self.theme.background_rgb;
        let surface = self.theme.surface_rgb;
        let muted = self.theme.muted_rgb;
        let border = self.theme.border_rgb;

        let mut canvas = OffscreenCanvas::new_scaled(
            buf,
            self.width_px,
            self.height_px,
            stride_bytes,
            self.scale_factor,
        );
        canvas.clear(bg);
        self.hits = HitMap::default();

        if let Some(top_bar) = shell.top_bar {
            self.render_companion_header(&mut canvas, text_renderer, top_bar);
        }
        if let (Some(banner), Some(spot)) = (shell.banner, self.pending_spotlight.clone()) {
            self.render_spotlight_banner(&mut canvas, text_renderer, banner, &spot);
        }
        match self.view {
            ContentView::Diff => {
                self.render_diff(&mut canvas, text_renderer, shell.code_area);
            }
            ContentView::Code => {
                self.render_code_companion(&mut canvas, text_renderer, grammars, shell.code_area);
            }
        }
        if let Some(status) = shell.status_bar {
            canvas.fill_rect(status.x, status.y, status.w, status.h, surface, 255);
            canvas.draw_hline(status.x, status.y, status.w, border, 255);
            let status_text = if let Some(notice) = &self.notice {
                format!("{notice} · {}", self.status_summary())
            } else if self.step_position().is_some() {
                format!(
                    "{} · [/] steps · e full/focus · f follow · d dim",
                    self.status_summary()
                )
            } else {
                format!(
                    "{} · e full/focus · f follow · d dim",
                    self.status_summary()
                )
            };
            canvas.with_clip(12, status.y, (status.w - 24).max(0), status.h, |c| {
                text_renderer.draw_text(
                    c,
                    12,
                    status.y + 4,
                    &status_text,
                    10.5,
                    16.0,
                    muted,
                    false,
                );
            });
        }

        PresentOptions {
            dirty_rects: Vec::new(),
            cursor_shape: PaneCursorShape::Default,
            ime_cursor_rect: None,
            status_summary: Some(self.status_summary()),
        }
    }

    pub(super) fn active_explanation(&self) -> Option<&str> {
        if let Some(text) = self
            .active_spotlight
            .as_ref()
            .and_then(|s| s.explanation.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(text);
        }
        let step_id = self.active_step_id.as_deref()?;
        self.session
            .as_ref()?
            .steps
            .iter()
            .find(|s| s.id == step_id)
            .map(|s| s.title.trim())
            .filter(|t| !t.is_empty())
    }
}

pub fn call_guide_json<Req: Serialize, Resp: for<'de> Deserialize<'de>>(
    host: &HostClient,
    host_id: Option<Uuid>,
    method: &str,
    req: &Req,
) -> Result<Resp, String> {
    match host_id {
        Some(target) => host
            .call_service_json_on_host(target, CODE_GUIDE_SERVICE_ID, method, req)
            .map_err(|e| e.to_string()),
        None => host
            .call_service_json(CODE_GUIDE_SERVICE_ID, method, req)
            .map_err(|e| e.to_string()),
    }
}

fn sanitize_title(raw: &str) -> String {
    raw.chars()
        .filter(|ch| {
            !ch.is_control()
                && !matches!(
                    *ch,
                    '\u{061C}'
                        | '\u{200E}'
                        | '\u{200F}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{2066}'..='\u{2069}'
                )
        })
        .collect()
}

fn truncate_chars_with_ellipsis(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::viewer::ViewerContent;
    use corvid_code_guide::protocol::{CodePointer, ReadingScope, WalkthroughStep};

    fn test_theme() -> PaneThemePalette {
        PaneThemePalette {
            background_rgb: 0x18181b,
            surface_rgb: 0x222228,
            foreground_rgb: 0xe4e4e7,
            muted_rgb: 0x9ca3af,
            accent_rgb: 0x60a5fa,
            border_rgb: 0x3f3f46,
            dark: true,
        }
    }

    fn mk_step(id: &str, order: u32, path: &str, start: u32, end: u32) -> WalkthroughStep {
        WalkthroughStep {
            id: id.into(),
            order,
            chapter: None,
            title: format!("Step {order}"),
            markdown: String::new(),
            primary_target: CodePointer {
                relative_path: path.into(),
                start_line: start,
                end_line: end,
                anchor_text: None,
                label: None,
                git_ref: None,
                drifted: false,
                snap_delta: 0,
                file_modified: false,
            },
            secondary_targets: Vec::new(),
            callouts: Vec::new(),
        }
    }

    #[test]
    fn follow_detour_history_and_no_ime_rect_behave_correctly() {
        let ws = Uuid::new_v4();
        let mut model = CodeReaderModel::new(None, ws, test_theme(), 800, 500, 1.0);
        assert!(model.ime_cursor_rect().is_none());

        model.open_pointer("a.rs", 1, 5, Some("s1".into()), None);
        model.open_pointer("b.rs", 10, 12, Some("s2".into()), None);
        assert!(model.history_back(None));
        assert!(!model.following_agent);
        assert_eq!(model.viewer.state.as_ref().unwrap().path, "a.rs");

        let spot = CodeSpotlight {
            session_id: Uuid::new_v4(),
            workspace_id: Some(ws),
            source_pane_id: None,
            step_id: Some("s3".into()),
            target: CodePointer {
                relative_path: "c.rs".into(),
                start_line: 4,
                end_line: 6,
                anchor_text: None,
                label: None,
                git_ref: None,
                drifted: false,
                snap_delta: 0,
                file_modified: false,
            },
            explanation: None,
            dim_surrounding: true,
            updated_unix_ms: 1,
        };
        model.apply_spotlight(spot.clone(), None);
        assert_eq!(model.pending_spotlight, Some(spot));
        assert_eq!(model.viewer.state.as_ref().unwrap().path, "a.rs");

        let _ = model.handle_input(
            PaneInput::Key {
                pressed: true,
                repeat: false,
                key: "f".into(),
                text: Some("f".into()),
                modifiers: PaneModifiers::default(),
            },
            None,
        );
        assert!(model.following_agent);
        assert!(model.pending_spotlight.is_none());
        assert_eq!(model.viewer.state.as_ref().unwrap().path, "c.rs");
    }

    #[test]
    fn diff_toggle_preserves_viewer_state_content_anchor_and_scroll() {
        let ws = Uuid::new_v4();
        let mut model = CodeReaderModel::new(None, ws, test_theme(), 800, 600, 1.0);
        model.open_pointer("src/lib.rs", 12, 16, None, None);
        model.viewer.content = ViewerContent::Text {
            lines: (1..=40).map(|i| format!("let line_{i} = {i};")).collect(),
            loaded_bytes: 500,
            total_bytes: 500,
            truncated: false,
        };
        model.focus_context_folded = false;
        model.viewer.scroll_line = 7;

        model.view = ContentView::Diff;
        model
            .diff
            .apply_git_diff(b"diff --git a/x b/x\n+added\n-removed\n", false);
        assert_eq!(model.viewer.state.as_ref().unwrap().path, "src/lib.rs");
        assert_eq!(model.viewer.anchor_start, Some(12));
        assert_eq!(model.viewer.scroll_line, 7);

        let mut text = TextRenderer::new();
        let grammars = GrammarPackRegistry::default();
        let mut buf = vec![0u8; 800 * 600 * 4];
        model.render(&mut buf, 800 * 4, &mut text, &grammars);
        model.diff.scroll_down(1);

        // Toggle back to Code and verify viewer state is intact.
        let diff_btn = model.hits.diff_toggle;
        model.handle_click(diff_btn.x as f32 + 4.0, diff_btn.y as f32 + 4.0, None);
        assert_eq!(model.view, ContentView::Code);
        assert_eq!(model.viewer.state.as_ref().unwrap().path, "src/lib.rs");
        assert_eq!(model.viewer.anchor_start, Some(12));
        assert_eq!(model.viewer.anchor_end, Some(16));
        assert_eq!(model.viewer.scroll_line, 7);

        // Empty diff also preserves viewer state.
        model.view = ContentView::Diff;
        model.diff.apply_git_diff(b"", false);
        model.render(&mut buf, 800 * 4, &mut text, &grammars);
        model.view = ContentView::Code;
        assert_eq!(model.viewer.state.as_ref().unwrap().path, "src/lib.rs");
    }

    #[test]
    fn inline_stepper_uses_one_based_index_and_stays_visible_on_narrow_panes() {
        let ws = Uuid::new_v4();
        let mut model = CodeReaderModel::new(None, ws, test_theme(), 360, 500, 1.0);
        let session = ReadingSession {
            session_id: Uuid::new_v4(),
            workspace_id: ws,
            source_pane_id: None,
            title: "Tour".into(),
            scope: ReadingScope::Topic {
                query: "tour".into(),
            },
            summary: None,
            steps: vec![
                mk_step("s1", 1, "src/a.rs", 1, 3),
                mk_step("s2", 2, "src/b.rs", 10, 12),
                mk_step("s3", 3, "src/c.rs", 20, 22),
            ],
            spotlight: None,
            updated_unix_ms: 1,
        };
        model.apply_session(session, None);
        assert_eq!(model.step_position(), Some((1, 3)));
        assert_eq!(model.status_summary(), "Tour (1/3, follow)");

        let mut text = TextRenderer::new();
        let grammars = GrammarPackRegistry::default();
        let mut buf = vec![0u8; 360 * 500 * 4];
        model.render(&mut buf, 360 * 4, &mut text, &grammars);
        assert!(model.hits.step_prev.w > 0);
        assert!(model.hits.step_next.w > 0);

        // Clicking next advances to 2/3, clicking prev at 1/3 is a no-op.
        let next_btn = model.hits.step_next;
        assert!(matches!(
            model.handle_click(next_btn.x as f32 + 4.0, next_btn.y as f32 + 4.0, None),
            ReaderAction::SyncContext
        ));
        assert_eq!(model.step_position(), Some((2, 3)));
        assert_eq!(model.viewer.state.as_ref().unwrap().path, "src/b.rs");
        assert_eq!(model.status_summary(), "Tour (2/3, detour)");

        // Keyboard `]` advances to 3/3, `[` rewinds.
        assert!(matches!(
            model.handle_input(
                PaneInput::Key {
                    pressed: true,
                    repeat: false,
                    key: "]".into(),
                    text: Some("]".into()),
                    modifiers: PaneModifiers::default(),
                },
                None,
            ),
            ReaderAction::SyncContext
        ));
        assert_eq!(model.step_position(), Some((3, 3)));
        assert_eq!(model.viewer.state.as_ref().unwrap().path, "src/c.rs");

        // Clamped at upper bound.
        assert!(matches!(
            model.handle_input(
                PaneInput::Key {
                    pressed: true,
                    repeat: false,
                    key: "]".into(),
                    text: Some("]".into()),
                    modifiers: PaneModifiers::default(),
                },
                None,
            ),
            ReaderAction::None
        ));
        assert_eq!(model.step_position(), Some((3, 3)));
    }

    #[test]
    fn focus_context_folds_expands_toggles_and_resets_on_new_pointer() {
        let ws = Uuid::new_v4();
        let mut model = CodeReaderModel::new(None, ws, test_theme(), 640, 600, 1.0);
        model.open_pointer("src/main.rs", 25, 28, Some("s1".into()), None);
        model.viewer.content = ViewerContent::Text {
            lines: (1..=60).map(|i| format!("let x{i} = {i};")).collect(),
            loaded_bytes: 600,
            total_bytes: 600,
            truncated: false,
        };

        assert_eq!(model.folded_window(60), Some((21, 31, 24, 27)));

        let mut text = TextRenderer::new();
        let grammars = GrammarPackRegistry::default();
        let mut buf = vec![0u8; 640 * 600 * 4];
        model.render(&mut buf, 640 * 4, &mut text, &grammars);

        let plus_above = model.hits.fold_above_plus.expect("fold above +20 pill");
        model.handle_click(plus_above.x as f32 + 2.0, plus_above.y as f32 + 2.0, None);
        assert_eq!(
            model.context_before,
            DEFAULT_CONTEXT_LINES + EXPAND_STEP_LINES
        );
        assert_eq!(model.folded_window(60), Some((1, 31, 24, 27)));

        let plus_below = model.hits.fold_below_plus.expect("fold below +20 pill");
        model.handle_click(plus_below.x as f32 + 2.0, plus_below.y as f32 + 2.0, None);
        assert_eq!(
            model.context_after,
            DEFAULT_CONTEXT_LINES + EXPAND_STEP_LINES
        );
        assert_eq!(model.folded_window(60), Some((1, 51, 24, 27)));

        let _ = model.handle_input(
            PaneInput::Key {
                pressed: true,
                repeat: false,
                key: "e".into(),
                text: Some("e".into()),
                modifiers: PaneModifiers::default(),
            },
            None,
        );
        assert!(!model.focus_context_folded);
        assert_eq!(model.folded_window(60), None);
        let _ = model.handle_input(
            PaneInput::Key {
                pressed: true,
                repeat: false,
                key: "e".into(),
                text: Some("e".into()),
                modifiers: PaneModifiers::default(),
            },
            None,
        );
        assert!(model.focus_context_folded);

        model.open_pointer("src/main.rs", 10, 12, Some("s2".into()), None);
        assert_eq!(model.context_before, DEFAULT_CONTEXT_LINES);
        assert_eq!(model.context_after, DEFAULT_CONTEXT_LINES);
    }

    #[test]
    fn hidpi_scale_handles_physical_pointer_scroll() {
        let ws = Uuid::new_v4();
        let mut model = CodeReaderModel::new(None, ws, test_theme(), 1800, 1200, 2.0);
        assert_eq!(model.logical_width(), 900);
        assert_eq!(model.logical_height(), 600);

        model.open_pointer("src/main.rs", 25, 28, None, None);
        model.viewer.content = ViewerContent::Text {
            lines: (1..=60).map(|i| format!("let x{i} = {i};")).collect(),
            loaded_bytes: 600,
            total_bytes: 600,
            truncated: false,
        };
        let mut text = TextRenderer::new();
        let grammars = GrammarPackRegistry::default();
        let mut buf = vec![0u8; 1800 * 1200 * 4];
        model.render(&mut buf, 1800 * 4, &mut text, &grammars);

        let flip = model.hits.layout_flip;
        assert!(flip.w > 0 && flip.h > 0);
        let action = model.handle_input(
            PaneInput::Pointer {
                kind: PanePointerKind::Down,
                button: PanePointerButton::Left,
                x: (flip.x as f32 + 4.0) * 2.0,
                y: (flip.y as f32 + 4.0) * 2.0,
                modifiers: PaneModifiers::default(),
                click_count: 1,
            },
            None,
        );
        assert!(matches!(action, ReaderAction::FlipSplitAxis));

        model.context_before = 40;
        let _ = model.handle_input(
            PaneInput::Scroll {
                delta_x: 0.0,
                delta_y: -32.0,
                x: 0.0,
                y: 0.0,
                pixel_delta: true,
                modifiers: PaneModifiers::default(),
            },
            None,
        );
        assert_eq!(model.folded_scroll, 1);
    }

    #[test]
    fn standalone_spotlight_updates_pane_title_and_renders_explanation() {
        let ws = Uuid::new_v4();
        let pane_id = Uuid::new_v4();
        let mut model = CodeReaderModel::new(None, ws, test_theme(), 900, 600, 1.0);
        model.apply_spotlight(
            CodeSpotlight {
                session_id: Uuid::new_v4(),
                workspace_id: Some(ws),
                source_pane_id: Some(pane_id),
                step_id: None,
                target: CodePointer {
                    relative_path: "src/engine.rs".into(),
                    start_line: 10,
                    end_line: 14,
                    anchor_text: None,
                    label: None,
                    git_ref: None,
                    drifted: false,
                    snap_delta: 0,
                    file_modified: false,
                },
                explanation: Some(
                    "Handles focus updates without requiring a walkthrough session.".into(),
                ),
                dim_surrounding: true,
                updated_unix_ms: 42,
            },
            None,
        );
        model.viewer.content = ViewerContent::Text {
            lines: (1..=30).map(|i| format!("fn line_{i}() {{}}")).collect(),
            loaded_bytes: 400,
            total_bytes: 400,
            truncated: false,
        };
        assert_eq!(model.pane_title(), "Code Reader · engine.rs");
        assert_eq!(
            model.active_explanation(),
            Some("Handles focus updates without requiring a walkthrough session.")
        );

        let mut text = TextRenderer::new();
        let grammars = GrammarPackRegistry::default();
        let mut buf = vec![0u8; 900 * 600 * 4];
        let opts = model.render(&mut buf, 900 * 4, &mut text, &grammars);
        assert_eq!(
            opts.status_summary.as_deref(),
            Some("src/engine.rs:10-14 (30 lines)")
        );
    }

    #[test]
    fn companion_header_layout_flip_and_swap_buttons_trigger_actions() {
        let ws = Uuid::new_v4();
        let mut model = CodeReaderModel::new(None, ws, test_theme(), 900, 600, 1.0);
        let mut text = TextRenderer::new();
        let grammars = GrammarPackRegistry::default();
        let mut buf = vec![0u8; 900 * 600 * 4];
        model.render(&mut buf, 900 * 4, &mut text, &grammars);

        let flip = model.hits.layout_flip;
        let swap = model.hits.layout_swap;
        assert!(flip.w > 0 && flip.h > 0);
        assert!(swap.w > 0 && swap.h > 0);
        assert!(matches!(
            model.handle_click(flip.x as f32 + 4.0, flip.y as f32 + 4.0, None),
            ReaderAction::FlipSplitAxis
        ));
        assert!(matches!(
            model.handle_click(swap.x as f32 + 4.0, swap.y as f32 + 4.0, None),
            ReaderAction::SwapPanes
        ));
    }
}
