use cosmic_text::Weight;

use crate::canvas::{OffscreenCanvas, TextRenderer, mix_rgb};
use crate::ui::{
    ButtonVariant, UiRect, draw_badge_pill, draw_button, draw_chevron_left, draw_chevron_right,
    draw_split_flip_icon, draw_swap_icon, layout_companion_header,
};

use super::{CodeReaderModel, ContentView};

impl CodeReaderModel {
    pub(super) fn render_companion_header(
        &mut self,
        canvas: &mut OffscreenCanvas<'_>,
        text: &mut TextRenderer,
        top_bar: UiRect,
    ) {
        let bg = self.theme.background_rgb;
        let surface = self.theme.surface_rgb;
        let fg = self.theme.foreground_rgb;
        let muted = self.theme.muted_rgb;
        let accent = self.theme.accent_rgb;
        let border = self.theme.border_rgb;
        let dark = self.theme.dark;

        canvas.fill_linear_gradient_rounded_rect(
            top_bar.x,
            top_bar.y,
            top_bar.w,
            top_bar.h,
            0,
            false,
            mix_rgb(surface, fg, if dark { 6 } else { 2 }),
            255,
            surface,
            255,
        );
        canvas.draw_hline(top_bar.x, top_bar.y + top_bar.h - 1, top_bar.w, border, 255);

        let step_info = self.step_position();
        let step_text = step_info
            .map(|(cur, total)| format!("{cur}/{total}"))
            .unwrap_or_default();
        let step_label_w = if step_info.is_some() {
            text.measure_text_weight(&step_text, 11.0, true, Weight::MEDIUM) + 12
        } else {
            0
        };

        let fold_label = if self.focus_context_folded {
            "Full"
        } else {
            "Focus"
        };
        let fold_width = (self.view != ContentView::Diff && self.viewer.anchor_start.is_some())
            .then(|| text.measure_text_weight(fold_label, 11.0, false, Weight::MEDIUM) + 16);

        let diff_label = if self.view == ContentView::Diff {
            "Code"
        } else {
            "Diff"
        };
        let diff_width =
            (self.diff.loaded || self.view == ContentView::Diff || self.viewer.state.is_some())
                .then(|| text.measure_text_weight(diff_label, 11.0, false, Weight::MEDIUM) + 16);

        let follow_label = if self.following_agent {
            "Follow"
        } else {
            "Detour"
        };
        let follow_width = text.measure_text_weight(follow_label, 11.0, false, Weight::MEDIUM) + 28;

        let slots =
            layout_companion_header(top_bar, step_label_w, fold_width, diff_width, follow_width);

        if let (Some(prev_r), Some(label_r), Some(next_r), Some((cur, total))) = (
            slots.step_prev,
            slots.step_label,
            slots.step_next,
            step_info,
        ) {
            let can_prev = cur > 1;
            let can_next = cur < total;
            let disabled_col = mix_rgb(muted, bg, 70);
            draw_chevron_left(canvas, prev_r, if can_prev { fg } else { disabled_col });
            let lw = text.measure_text_weight(&step_text, 11.0, true, Weight::MEDIUM);
            text.draw_text_weight(
                canvas,
                label_r.x + (label_r.w - lw) / 2,
                label_r.y + 5,
                &step_text,
                11.0,
                14.0,
                fg,
                true,
                Weight::MEDIUM,
            );
            draw_chevron_right(canvas, next_r, if can_next { fg } else { disabled_col });
            self.hits.step_prev = prev_r;
            self.hits.step_next = next_r;
        }

        if let Some(fold_r) = slots.fold_toggle {
            draw_badge_pill(
                canvas,
                text,
                fold_r.x,
                fold_r.y,
                fold_r.h,
                fold_label,
                None,
                if self.focus_context_folded {
                    muted
                } else {
                    accent
                },
                mix_rgb(surface, bg, 50),
                Some(border),
                false,
            );
            self.hits.fold_toggle = fold_r;
        }

        if let Some(diff_r) = slots.diff_toggle {
            let active = self.view == ContentView::Diff;
            draw_badge_pill(
                canvas,
                text,
                diff_r.x,
                diff_r.y,
                diff_r.h,
                diff_label,
                None,
                if active { accent } else { fg },
                if active {
                    mix_rgb(surface, accent, 44)
                } else {
                    mix_rgb(surface, bg, 50)
                },
                Some(if active {
                    mix_rgb(border, accent, 120)
                } else {
                    border
                }),
                false,
            );
            self.hits.diff_toggle = diff_r;
        }

        if let Some(follow_r) = slots.follow_toggle {
            let dot_col = if self.following_agent {
                0x4ade80
            } else {
                muted
            };
            if self.following_agent {
                canvas.fill_circle(
                    follow_r.x as f32 + 10.0,
                    follow_r.y as f32 + 12.0,
                    5.5,
                    dot_col,
                    44,
                );
            }
            draw_badge_pill(
                canvas,
                text,
                follow_r.x,
                follow_r.y,
                follow_r.h,
                follow_label,
                Some(dot_col),
                if self.following_agent { fg } else { muted },
                if self.following_agent {
                    mix_rgb(surface, accent, 34)
                } else {
                    mix_rgb(surface, bg, 50)
                },
                Some(if self.following_agent {
                    mix_rgb(border, accent, 115)
                } else {
                    border
                }),
                false,
            );
            self.hits.follow_toggle = follow_r;
        }

        if let (Some(flip_r), Some(swap_r)) = (slots.layout_flip, slots.layout_swap) {
            draw_split_flip_icon(canvas, flip_r, muted);
            draw_swap_icon(canvas, swap_r, muted);
            self.hits.layout_flip = flip_r;
            self.hits.layout_swap = swap_r;
        }

        // Left: parent/ (muted) + filename (bright semibold), no language badge pill.
        let path_label = if self.view == ContentView::Diff {
            "workspace.diff"
        } else {
            self.viewer
                .state
                .as_ref()
                .map(|s| s.path.as_str())
                .unwrap_or("No file")
        };
        let title_w = (slots.title_max_x - 14).max(0);
        if title_w > 24 {
            let mut tx = 14;
            canvas.with_clip(tx, top_bar.y, title_w, top_bar.h, |c| {
                if let Some(pos) = path_label.rfind('/') {
                    let parent = &path_label[..=pos];
                    let file = &path_label[pos + 1..];
                    tx += text.draw_text(c, tx, top_bar.y + 14, parent, 12.0, 16.0, muted, true);
                    text.draw_text_weight(
                        c,
                        tx,
                        top_bar.y + 14,
                        file,
                        12.0,
                        16.0,
                        fg,
                        true,
                        Weight::SEMIBOLD,
                    );
                } else {
                    text.draw_text_weight(
                        c,
                        tx,
                        top_bar.y + 14,
                        path_label,
                        12.0,
                        16.0,
                        fg,
                        true,
                        Weight::SEMIBOLD,
                    );
                }
            });
        }
    }

    pub(super) fn render_spotlight_banner(
        &mut self,
        canvas: &mut OffscreenCanvas<'_>,
        text: &mut TextRenderer,
        banner: UiRect,
        spot: &corvid_code_guide::protocol::CodeSpotlight,
    ) {
        let fg = self.theme.foreground_rgb;
        let surface = self.theme.surface_rgb;
        let accent = self.theme.accent_rgb;
        let border = self.theme.border_rgb;

        canvas.fill_rect(
            banner.x,
            banner.y,
            banner.w,
            banner.h,
            mix_rgb(surface, accent, 36),
            255,
        );
        canvas.draw_hline(
            banner.x,
            banner.y + banner.h - 1,
            banner.w,
            mix_rgb(border, accent, 90),
            255,
        );
        canvas.fill_circle(
            banner.x as f32 + 16.0,
            banner.y as f32 + banner.h as f32 * 0.5,
            3.2,
            accent,
            255,
        );
        let msg = format!(
            "Agent spotlight: {}:{}",
            spot.target.relative_path, spot.target.start_line
        );
        let btn = UiRect::new(banner.x + banner.w - 76, banner.y + 4, 64, 22);
        canvas.with_clip(
            banner.x + 26,
            banner.y,
            (btn.x - (banner.x + 34)).max(0),
            banner.h,
            |c| {
                text.draw_text_weight(
                    c,
                    banner.x + 26,
                    banner.y + 7,
                    &msg,
                    11.5,
                    16.0,
                    fg,
                    true,
                    Weight::MEDIUM,
                );
            },
        );
        draw_button(
            canvas,
            text,
            btn,
            "Follow",
            11.0,
            ButtonVariant::Primary,
            &self.theme,
        );
        self.hits.banner_follow = Some(btn);
    }
}
