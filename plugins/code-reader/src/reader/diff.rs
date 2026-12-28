use crate::canvas::{OffscreenCanvas, TextRenderer, mix_rgb};
use crate::ui::{UiRect, draw_scrollbar};

use super::CodeReaderModel;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiffViewState {
    pub raw_text: Option<String>,
    pub lines: Vec<String>,
    pub scroll_line: usize,
    pub truncated: bool,
    pub loaded: bool,
    pub error: Option<String>,
}

impl DiffViewState {
    pub fn apply_git_diff(&mut self, stdout: &[u8], truncated: bool) {
        let text = String::from_utf8_lossy(stdout).into_owned();
        let lines = text.lines().map(str::to_owned).collect();
        self.raw_text = Some(text);
        self.lines = lines;
        self.scroll_line = 0;
        self.truncated = truncated;
        self.loaded = true;
        self.error = None;
    }

    pub fn set_error(&mut self, err: String) {
        self.raw_text = None;
        self.lines.clear();
        self.scroll_line = 0;
        self.truncated = false;
        self.loaded = true;
        self.error = Some(err);
    }

    pub fn scroll_up(&mut self, step: usize) {
        self.scroll_line = self.scroll_line.saturating_sub(step);
    }

    pub fn scroll_down(&mut self, step: usize) {
        let max_scroll = self.lines.len().saturating_sub(1);
        self.scroll_line = self.scroll_line.saturating_add(step).min(max_scroll);
    }
}

impl CodeReaderModel {
    pub(super) fn render_diff(
        &mut self,
        canvas: &mut OffscreenCanvas<'_>,
        text: &mut TextRenderer,
        area: UiRect,
    ) {
        let fg = self.theme.foreground_rgb;
        let muted = self.theme.muted_rgb;
        let surface = self.theme.surface_rgb;
        let accent = self.theme.accent_rgb;
        let dark = self.theme.dark;
        let dy = area.y;

        if let Some(err) = &self.diff.error {
            text.draw_text(
                canvas,
                area.x + 24,
                dy + 20,
                &format!("Diff unavailable: {err}"),
                12.5,
                18.0,
                if dark { 0xf87171 } else { 0xb91c1c },
                false,
            );
            return;
        }
        if !self.diff.loaded {
            text.draw_text(
                canvas,
                area.x + 24,
                dy + 20,
                "Loading diff...",
                12.5,
                18.0,
                muted,
                false,
            );
            return;
        }
        if self.diff.lines.is_empty() {
            text.draw_text(
                canvas,
                area.x + 24,
                dy + 20,
                "Working tree has no unstaged diff.",
                12.5,
                18.0,
                muted,
                false,
            );
            return;
        }

        let rem_h = (area.y + area.h - dy).max(0);
        let visible = (rem_h / 20).max(1) as usize;
        let max_scroll = self.diff.lines.len().saturating_sub(visible);
        if self.diff.scroll_line > max_scroll {
            self.diff.scroll_line = max_scroll;
        }

        let mut ly = dy + 4;
        for offset in 0..visible {
            let idx = self.diff.scroll_line + offset;
            if idx >= self.diff.lines.len() {
                break;
            }
            let line = &self.diff.lines[idx];
            let (bg_tint, col) = if line.starts_with('+') && !line.starts_with("+++") {
                (Some(0x163826u32), 0x86efacu32)
            } else if line.starts_with('-') && !line.starts_with("---") {
                (Some(0x3b181du32), 0xfca5a5u32)
            } else if line.starts_with("@@") {
                (Some(mix_rgb(surface, accent, 38)), accent)
            } else if line.starts_with("diff ")
                || line.starts_with("index ")
                || line.starts_with("+++")
                || line.starts_with("---")
            {
                (None, accent)
            } else {
                (None, fg)
            };
            if let Some(bg_col) = bg_tint {
                canvas.fill_rect(area.x, ly, area.w, 20, bg_col, 255);
            }
            let prefix = format!("{:>4}  ", idx + 1);
            canvas.with_clip(area.x + 10, ly, (area.w - 24).max(0), 20, |c| {
                let nw = text.draw_text(c, area.x + 10, ly + 1, &prefix, 12.0, 18.0, muted, true);
                text.draw_text(c, area.x + 10 + nw, ly + 1, line, 12.0, 18.0, col, true);
            });
            ly += 20;
        }
        draw_scrollbar(
            canvas,
            area.x + area.w - 2,
            dy + 4,
            (rem_h - 8).max(0),
            self.diff.lines.len(),
            visible,
            self.diff.scroll_line,
            muted,
        );
    }
}
