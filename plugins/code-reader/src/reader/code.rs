use cosmic_text::Weight;

use crate::canvas::{OffscreenCanvas, TextRenderer, mix_rgb};
use crate::syntax::{GrammarPackRegistry, token_color};
use crate::ui::{UiRect, draw_chevron_down, draw_chevron_up, draw_scrollbar};
use crate::viewer::ViewerContent;

use super::{CODE_LINE_H, CodeReaderModel, FOLD_BAR_H};

impl CodeReaderModel {
    pub(super) fn render_code_companion(
        &mut self,
        canvas: &mut OffscreenCanvas<'_>,
        text: &mut TextRenderer,
        grammars: &GrammarPackRegistry,
        area: UiRect,
    ) {
        let fg = self.theme.foreground_rgb;
        let muted = self.theme.muted_rgb;
        let surface = self.theme.surface_rgb;
        let accent = self.theme.accent_rgb;
        let border = self.theme.border_rgb;
        let bg = self.theme.background_rgb;
        let dark = self.theme.dark;

        self.viewer.ensure_highlights(grammars);
        let path_label = self
            .viewer
            .state
            .as_ref()
            .map(|s| s.path.clone())
            .unwrap_or_default();

        let mut area = area;
        if matches!(self.viewer.content, ViewerContent::Text { .. })
            && area.h > 110
            && let Some(expl) = self.active_explanation().map(str::to_owned)
        {
            let single_line = text.measure_text(&expl, 12.0, false) <= (area.w - 40).max(40);
            let callout_h = if single_line { 34 } else { 50 };
            canvas.fill_rect(
                area.x,
                area.y,
                area.w,
                callout_h,
                mix_rgb(surface, accent, if dark { 20 } else { 14 }),
                255,
            );
            canvas.fill_rect(area.x, area.y, 3, callout_h, accent, 255);
            canvas.draw_hline(area.x, area.y + callout_h - 1, area.w, border, 255);
            if single_line {
                canvas.with_clip(area.x + 14, area.y, (area.w - 28).max(0), callout_h, |c| {
                    text.draw_text(c, area.x + 14, area.y + 9, &expl, 12.0, 16.0, fg, false);
                });
            } else {
                text.draw_text_wrapped(
                    canvas,
                    area.x + 14,
                    area.y + 7,
                    (area.w - 28).max(24) as f32,
                    (callout_h - 14).max(16) as f32,
                    &expl,
                    12.0,
                    17.0,
                    fg,
                    false,
                    Weight::NORMAL,
                );
            }
            area = UiRect::new(
                area.x,
                area.y + callout_h,
                area.w,
                (area.h - callout_h).max(CODE_LINE_H),
            );
        }

        let ViewerContent::Text { lines, .. } = &self.viewer.content else {
            let (card_title, card_msg, title_col) = match &self.viewer.content {
                ViewerContent::Binary { total_bytes } => (
                    "Binary File",
                    format!("Binary file ({total_bytes} bytes) — text preview is disabled."),
                    fg,
                ),
                ViewerContent::Error(err) => (
                    "Read Error",
                    format!("Unable to read file: {err}"),
                    if dark { 0xf87171 } else { 0xb91c1c },
                ),
                ViewerContent::Empty | ViewerContent::Text { .. } => (
                    "Code Reader",
                    "Focused code appears here when an agent highlights a file, or click a file link in a terminal.".to_owned(),
                    fg,
                ),
            };
            let card_w = (area.w - 40).clamp(160, 440);
            let card_h = 108;
            let card_x = area.x + ((area.w - card_w) / 2).max(16);
            let card_y = area.y + ((area.h - card_h) / 2).max(16);
            canvas.draw_soft_shadow(
                card_x,
                card_y,
                card_w,
                card_h,
                12,
                12,
                6,
                0x000000,
                if dark { 64 } else { 20 },
            );
            canvas.fill_linear_gradient_rounded_rect(
                card_x,
                card_y,
                card_w,
                card_h,
                12,
                false,
                mix_rgb(surface, fg, 6),
                255,
                surface,
                255,
            );
            canvas.stroke_rounded_rect(card_x, card_y, card_w, card_h, 12.0, 1.0, border, 255);
            canvas.draw_top_specular_edge(
                card_x,
                card_y,
                card_w,
                12,
                0xffffff,
                if dark { 32 } else { 90 },
            );
            text.draw_text_weight(
                canvas,
                card_x + 20,
                card_y + 22,
                card_title,
                14.5,
                20.0,
                title_col,
                false,
                Weight::SEMIBOLD,
            );
            text.draw_text_wrapped(
                canvas,
                card_x + 20,
                card_y + 48,
                (card_w - 40) as f32,
                40.0,
                &card_msg,
                12.0,
                17.0,
                muted,
                false,
                Weight::NORMAL,
            );
            return;
        };

        let digits = lines.len().max(1).to_string().len().max(3);
        let gutter_w = (digits as i32 * 8 + 18).clamp(44, 72);
        let code_x = area.x + gutter_w + 12;
        let code_w = (area.w - gutter_w - 20).max(0);

        if let Some((vis_start, vis_end, focus_s, focus_e)) = self.folded_window(lines.len()) {
            let lines_snapshot = lines.clone();
            let has_above = vis_start > 0;
            let has_below = vis_end < lines_snapshot.len();
            let top_bar_h = if has_above { FOLD_BAR_H } else { 0 };
            let bot_bar_h = if has_below { FOLD_BAR_H } else { 0 };
            let mut cy = area.y;

            if has_above {
                self.render_fold_bar(
                    canvas,
                    text,
                    UiRect::new(area.x, cy, area.w, FOLD_BAR_H),
                    vis_start,
                    true,
                );
                cy += FOLD_BAR_H;
            }

            let avail_code_h = (area.h - top_bar_h - bot_bar_h - 4).max(CODE_LINE_H);
            let max_visible_rows = (avail_code_h / CODE_LINE_H).max(1) as usize;
            let window_len = vis_end - vis_start;
            let max_scroll = window_len.saturating_sub(max_visible_rows);
            if self.folded_scroll > max_scroll {
                self.folded_scroll = max_scroll;
            }
            let draw_start = vis_start + self.folded_scroll;
            let draw_end = (draw_start + max_visible_rows).min(vis_end);

            cy += 4;
            for (idx, line_text) in lines_snapshot
                .iter()
                .enumerate()
                .take(draw_end)
                .skip(draw_start)
            {
                let line_no = (idx + 1) as u32;
                let focused = idx >= focus_s && idx <= focus_e;
                if focused {
                    canvas.fill_linear_gradient_rounded_rect(
                        area.x,
                        cy,
                        area.w,
                        CODE_LINE_H,
                        0,
                        true,
                        mix_rgb(bg, accent, if dark { 48 } else { 32 }),
                        255,
                        mix_rgb(bg, accent, if dark { 14 } else { 10 }),
                        255,
                    );
                    canvas.fill_rounded_rect(area.x, cy, 3, CODE_LINE_H, 1, accent, 255);
                }
                let num_str = line_no.to_string();
                let nw = text.measure_text(&num_str, 12.0, true);
                text.draw_text(
                    canvas,
                    (area.x + gutter_w - nw - 6).max(area.x + 4),
                    cy + 2,
                    &num_str,
                    12.0,
                    18.0,
                    if focused { accent } else { muted },
                    true,
                );
                let dim = !focused && self.dim_surrounding;
                let fallback;
                let spans = match self.viewer.cached_line_spans(idx) {
                    Some(cached) => cached,
                    None => {
                        fallback = grammars.highlight_line(&path_label, line_text);
                        &fallback
                    }
                };
                canvas.with_clip(code_x, cy, code_w, CODE_LINE_H, |c| {
                    let mut lx = code_x;
                    for span in spans {
                        if let Some(seg) = line_text.get(span.start..span.end) {
                            let base_col = token_color(span.kind, fg, muted, accent, dark);
                            let col = if dim {
                                mix_rgb(base_col, bg, 86)
                            } else {
                                base_col
                            };
                            lx += text.draw_text(c, lx, cy + 2, seg, 12.5, 18.0, col, true);
                        }
                    }
                });
                cy += CODE_LINE_H;
            }

            if has_below {
                self.render_fold_bar(
                    canvas,
                    text,
                    UiRect::new(
                        area.x,
                        cy.min(area.y + area.h - FOLD_BAR_H),
                        area.w,
                        FOLD_BAR_H,
                    ),
                    lines_snapshot.len() - vis_end,
                    false,
                );
            }
            if window_len > max_visible_rows {
                draw_scrollbar(
                    canvas,
                    area.x + area.w - 2,
                    area.y + top_bar_h + 4,
                    avail_code_h,
                    window_len,
                    max_visible_rows,
                    self.folded_scroll,
                    muted,
                );
            }
            return;
        }

        let visible = ((area.h - 8).max(CODE_LINE_H) / CODE_LINE_H) as usize;
        let anchor_s = self.viewer.anchor_start;
        let anchor_e = self.viewer.anchor_end.or(anchor_s);
        let mut cy = area.y + 6;
        for offset in 0..visible {
            let idx = self.viewer.scroll_line + offset;
            if idx >= lines.len() {
                break;
            }
            let line_no = (idx + 1) as u32;
            let focused = match (anchor_s, anchor_e) {
                (Some(s), Some(e)) => line_no >= s && line_no <= e.max(s),
                _ => false,
            };
            if focused {
                canvas.fill_linear_gradient_rounded_rect(
                    area.x,
                    cy,
                    area.w,
                    CODE_LINE_H,
                    0,
                    true,
                    mix_rgb(bg, accent, if dark { 48 } else { 32 }),
                    255,
                    mix_rgb(bg, accent, if dark { 14 } else { 10 }),
                    255,
                );
                canvas.fill_rounded_rect(area.x, cy, 3, CODE_LINE_H, 1, accent, 255);
            }
            let num_str = line_no.to_string();
            let nw = text.measure_text(&num_str, 12.0, true);
            text.draw_text(
                canvas,
                (area.x + gutter_w - nw - 6).max(area.x + 4),
                cy + 2,
                &num_str,
                12.0,
                18.0,
                if focused { accent } else { muted },
                true,
            );
            let dim = !focused && self.dim_surrounding && anchor_s.is_some();
            let fallback;
            let spans = match self.viewer.cached_line_spans(idx) {
                Some(cached) => cached,
                None => {
                    fallback = grammars.highlight_line(&path_label, &lines[idx]);
                    &fallback
                }
            };
            canvas.with_clip(code_x, cy, code_w, CODE_LINE_H, |c| {
                let mut lx = code_x;
                for span in spans {
                    if let Some(seg) = lines[idx].get(span.start..span.end) {
                        let base_col = token_color(span.kind, fg, muted, accent, dark);
                        let col = if dim {
                            mix_rgb(base_col, bg, 118)
                        } else {
                            base_col
                        };
                        lx += text.draw_text(c, lx, cy + 2, seg, 12.5, 18.0, col, true);
                    }
                }
            });
            cy += CODE_LINE_H;
        }
        draw_scrollbar(
            canvas,
            area.x + area.w - 2,
            area.y + 4,
            (area.h - 8).max(0),
            lines.len(),
            visible,
            self.viewer.scroll_line,
            muted,
        );
    }

    fn render_fold_bar(
        &mut self,
        canvas: &mut OffscreenCanvas<'_>,
        text: &mut TextRenderer,
        rect: UiRect,
        hidden_count: usize,
        is_above: bool,
    ) {
        let surface = self.theme.surface_rgb;
        let bg = self.theme.background_rgb;
        let muted = self.theme.muted_rgb;
        let accent = self.theme.accent_rgb;
        let border = self.theme.border_rgb;

        let bar_bg = mix_rgb(bg, surface, 120);
        canvas.fill_rect(rect.x, rect.y, rect.w, rect.h, bar_bg, 255);
        if is_above {
            canvas.draw_hline(rect.x, rect.y + rect.h - 1, rect.w, border, 220);
        } else {
            canvas.draw_hline(rect.x, rect.y, rect.w, border, 220);
        }

        let icon_r = UiRect::new(rect.x + 12, rect.y + 8, 14, 14);
        if is_above {
            draw_chevron_up(canvas, icon_r, mix_rgb(muted, accent, 80));
        } else {
            draw_chevron_down(canvas, icon_r, mix_rgb(muted, accent, 80));
        }

        let dir = if is_above { "above" } else { "below" };
        let label = format!("{hidden_count} lines {dir}");
        let all_btn = UiRect::new(rect.x + rect.w - 46, rect.y + 5, 36, 20);
        let plus_btn = UiRect::new(all_btn.x - 46, rect.y + 5, 40, 20);

        canvas.with_clip(
            rect.x + 32,
            rect.y,
            (plus_btn.x - (rect.x + 40)).max(0),
            rect.h,
            |c| {
                text.draw_text(c, rect.x + 32, rect.y + 7, &label, 11.0, 16.0, muted, true);
            },
        );
        canvas.fill_rounded_rect(
            plus_btn.x,
            plus_btn.y,
            plus_btn.w,
            plus_btn.h,
            6,
            mix_rgb(surface, accent, 30),
            255,
        );
        canvas.stroke_rounded_rect(
            plus_btn.x,
            plus_btn.y,
            plus_btn.w,
            plus_btn.h,
            6.0,
            1.0,
            mix_rgb(border, accent, 90),
            255,
        );
        let pw = text.measure_text_weight("+20", 10.5, true, Weight::MEDIUM);
        text.draw_text_weight(
            canvas,
            plus_btn.x + (plus_btn.w - pw) / 2,
            plus_btn.y + 3,
            "+20",
            10.5,
            14.0,
            accent,
            true,
            Weight::MEDIUM,
        );

        canvas.fill_rounded_rect(all_btn.x, all_btn.y, all_btn.w, all_btn.h, 6, surface, 255);
        canvas.stroke_rounded_rect(
            all_btn.x, all_btn.y, all_btn.w, all_btn.h, 6.0, 1.0, border, 255,
        );
        let aw = text.measure_text_weight("All", 10.5, true, Weight::MEDIUM);
        text.draw_text_weight(
            canvas,
            all_btn.x + (all_btn.w - aw) / 2,
            all_btn.y + 3,
            "All",
            10.5,
            14.0,
            muted,
            true,
            Weight::MEDIUM,
        );

        if is_above {
            self.hits.fold_above_bar = Some(rect);
            self.hits.fold_above_plus = Some(plus_btn);
            self.hits.fold_above_all = Some(all_btn);
        } else {
            self.hits.fold_below_bar = Some(rect);
            self.hits.fold_below_plus = Some(plus_btn);
            self.hits.fold_below_all = Some(all_btn);
        }
    }
}
