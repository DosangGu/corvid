use corvid_plugin_sdk::PaneThemePalette;
use cosmic_text::Weight;
use taffy::prelude::*;

use crate::canvas::{OffscreenCanvas, TextRenderer, mix_rgb};

pub const TOP_BAR_H: i32 = 44;
pub const BANNER_H: i32 = 30;
pub const STATUS_H: i32 = 24;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UiRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl UiRect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(self, px: f32, py: f32) -> bool {
        if self.w <= 0 || self.h <= 0 {
            return false;
        }
        let x = px as i32;
        let y = py as i32;
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }

    pub fn inset(self, pad: i32) -> Self {
        Self {
            x: self.x + pad,
            y: self.y + pad,
            w: (self.w - pad * 2).max(0),
            h: (self.h - pad * 2).max(0),
        }
    }

    fn from_taffy(layout: &Layout, ox: f32, oy: f32) -> Self {
        Self {
            x: (ox + layout.location.x).round() as i32,
            y: (oy + layout.location.y).round() as i32,
            w: layout.size.width.round().max(0.0) as i32,
            h: layout.size.height.round().max(0.0) as i32,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReaderShellLayout {
    pub top_bar: Option<UiRect>,
    pub banner: Option<UiRect>,
    pub body: UiRect,
    pub code_area: UiRect,
    pub status_bar: Option<UiRect>,
}

pub fn compute_reader_shell(
    width_px: u32,
    height_px: u32,
    show_header: bool,
    has_banner: bool,
) -> ReaderShellLayout {
    let mut tree: TaffyTree<()> = TaffyTree::new();
    let top_bar_node = show_header.then(|| {
        tree.new_leaf(Style {
            size: Size {
                width: percent(1.0),
                height: length(TOP_BAR_H as f32),
            },
            flex_shrink: 0.0,
            ..Style::default()
        })
        .expect("taffy leaf")
    });
    let banner_node = (show_header && has_banner).then(|| {
        tree.new_leaf(Style {
            size: Size {
                width: percent(1.0),
                height: length(BANNER_H as f32),
            },
            flex_shrink: 0.0,
            ..Style::default()
        })
        .expect("taffy leaf")
    });
    let status_node = show_header.then(|| {
        tree.new_leaf(Style {
            size: Size {
                width: percent(1.0),
                height: length(STATUS_H as f32),
            },
            flex_shrink: 0.0,
            ..Style::default()
        })
        .expect("taffy leaf")
    });

    let code_node = tree
        .new_leaf(Style {
            flex_grow: 1.0,
            size: Size {
                width: percent(1.0),
                height: auto(),
            },
            min_size: Size {
                width: length(0.0),
                height: length(0.0),
            },
            ..Style::default()
        })
        .expect("taffy leaf");

    let body_node = tree
        .new_with_children(
            Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                flex_grow: 1.0,
                size: Size {
                    width: percent(1.0),
                    height: auto(),
                },
                min_size: Size {
                    width: length(0.0),
                    height: length(0.0),
                },
                ..Style::default()
            },
            &[code_node],
        )
        .expect("taffy body");

    let mut root_children = Vec::with_capacity(4);
    if let Some(t) = top_bar_node {
        root_children.push(t);
    }
    if let Some(b) = banner_node {
        root_children.push(b);
    }
    root_children.push(body_node);
    if let Some(s) = status_node {
        root_children.push(s);
    }
    let root = tree
        .new_with_children(
            Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                size: Size {
                    width: length(width_px as f32),
                    height: length(height_px as f32),
                },
                ..Style::default()
            },
            &root_children,
        )
        .expect("taffy root");

    tree.compute_layout(
        root,
        Size {
            width: AvailableSpace::Definite(width_px as f32),
            height: AvailableSpace::Definite(height_px as f32),
        },
    )
    .expect("compute_layout");

    let top_bar = top_bar_node.map(|n| UiRect::from_taffy(tree.layout(n).unwrap(), 0.0, 0.0));
    let banner = banner_node.map(|n| UiRect::from_taffy(tree.layout(n).unwrap(), 0.0, 0.0));
    let body_layout = tree.layout(body_node).unwrap();
    let body = UiRect::from_taffy(body_layout, 0.0, 0.0);
    let bx = body_layout.location.x;
    let by = body_layout.location.y;
    let code_area = UiRect::from_taffy(tree.layout(code_node).unwrap(), bx, by);
    let status_bar = status_node.map(|n| UiRect::from_taffy(tree.layout(n).unwrap(), 0.0, 0.0));

    ReaderShellLayout {
        top_bar,
        banner,
        body,
        code_area,
        status_bar,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompanionHeaderSlots {
    pub title_max_x: i32,
    pub step_prev: Option<UiRect>,
    pub step_label: Option<UiRect>,
    pub step_next: Option<UiRect>,
    pub fold_toggle: Option<UiRect>,
    pub diff_toggle: Option<UiRect>,
    pub follow_toggle: Option<UiRect>,
    pub layout_flip: Option<UiRect>,
    pub layout_swap: Option<UiRect>,
}

/// Priority-tiered responsive layout for the companion header bar.
///
/// Tier 1 (always visible when active): file path + `< 1/N >` stepper + `Follow`
/// Tier 2 (medium width): `Full/Focus` + `Diff`
/// Tier 3 (wide): `Flip` + `Swap`
pub fn layout_companion_header(
    top_bar: UiRect,
    step_label_width: i32,
    fold_width: Option<i32>,
    diff_width: Option<i32>,
    follow_width: i32,
) -> CompanionHeaderSlots {
    const LEFT_PAD: i32 = 14;
    const MIN_TITLE_W: i32 = 88;
    const RIGHT_CHROME_PAD: i32 = 54;
    const BTN_H: i32 = 24;
    const GAP: i32 = 6;

    let btn_y = top_bar.y + 10;
    let right_edge = (top_bar.x + top_bar.w - RIGHT_CHROME_PAD).max(top_bar.x + LEFT_PAD);
    let min_left_limit = (top_bar.x + LEFT_PAD + MIN_TITLE_W).min(right_edge);

    // Reserve Tier 1 controls first so narrow panes never hide step navigation or Follow.
    let mut tier1_w = follow_width;
    let stepper_w = if step_label_width > 0 {
        22 + step_label_width + 22 + 8
    } else {
        0
    };
    if stepper_w > 0 {
        tier1_w += GAP + stepper_w;
    }

    let available_controls = (right_edge - min_left_limit).max(0);
    let mut rem_extra = (available_controls - tier1_w).max(0);

    let show_diff = diff_width.filter(|&w| {
        if rem_extra >= w + GAP {
            rem_extra -= w + GAP;
            true
        } else {
            false
        }
    });
    let show_fold = fold_width.filter(|&w| {
        if rem_extra >= w + GAP {
            rem_extra -= w + GAP;
            true
        } else {
            false
        }
    });
    let layout_w = 22 + 2 + 22;
    let show_layout = rem_extra >= layout_w + GAP;

    let mut rx = right_edge;
    let mut slots = CompanionHeaderSlots::default();

    if show_layout {
        let swap_r = UiRect::new(rx - 22, btn_y, 22, BTN_H);
        let flip_r = UiRect::new(swap_r.x - 24, btn_y, 22, BTN_H);
        slots.layout_swap = Some(swap_r);
        slots.layout_flip = Some(flip_r);
        rx = flip_r.x - GAP;
    }

    if rx - follow_width >= top_bar.x + LEFT_PAD {
        let follow_r = UiRect::new(rx - follow_width, btn_y, follow_width, BTN_H);
        slots.follow_toggle = Some(follow_r);
        rx = follow_r.x - GAP;
    }

    if let Some(dw) = show_diff {
        let diff_r = UiRect::new(rx - dw, btn_y, dw, BTN_H);
        slots.diff_toggle = Some(diff_r);
        rx = diff_r.x - GAP;
    }

    if let Some(fw) = show_fold {
        let fold_r = UiRect::new(rx - fw, btn_y, fw, BTN_H);
        slots.fold_toggle = Some(fold_r);
        rx = fold_r.x - GAP;
    }

    if stepper_w > 0 && rx - stepper_w >= top_bar.x + LEFT_PAD {
        let next_r = UiRect::new(rx - 22, btn_y, 22, BTN_H);
        let label_r = UiRect::new(next_r.x - step_label_width, btn_y, step_label_width, BTN_H);
        let prev_r = UiRect::new(label_r.x - 22, btn_y, 22, BTN_H);
        slots.step_next = Some(next_r);
        slots.step_label = Some(label_r);
        slots.step_prev = Some(prev_r);
        rx = prev_r.x - GAP;
    }

    slots.title_max_x = rx.max(top_bar.x + LEFT_PAD);
    slots
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ViewerShellLayout {
    pub header: UiRect,
    pub body: UiRect,
    pub status_bar: UiRect,
    pub empty_card: UiRect,
}

pub fn compute_viewer_shell(width_px: u32, height_px: u32) -> ViewerShellLayout {
    let mut tree: TaffyTree<()> = TaffyTree::new();
    let header_node = tree
        .new_leaf(Style {
            size: Size {
                width: percent(1.0),
                height: length(42.0),
            },
            flex_shrink: 0.0,
            ..Style::default()
        })
        .expect("taffy leaf");
    let status_node = tree
        .new_leaf(Style {
            size: Size {
                width: percent(1.0),
                height: length(STATUS_H as f32),
            },
            flex_shrink: 0.0,
            ..Style::default()
        })
        .expect("taffy leaf");
    let empty_node = tree
        .new_leaf(Style {
            max_size: Size {
                width: length(420.0),
                height: length(116.0),
            },
            size: Size {
                width: percent(1.0),
                height: length(116.0),
            },
            ..Style::default()
        })
        .expect("taffy leaf");
    let body_node = tree
        .new_with_children(
            Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                align_items: AlignItems::CENTER,
                justify_content: JustifyContent::CENTER,
                flex_grow: 1.0,
                padding: Rect {
                    left: length(16.0),
                    right: length(16.0),
                    top: length(16.0),
                    bottom: length(16.0),
                },
                size: Size {
                    width: percent(1.0),
                    height: auto(),
                },
                min_size: Size {
                    width: length(0.0),
                    height: length(0.0),
                },
                ..Style::default()
            },
            &[empty_node],
        )
        .expect("taffy body");
    let root = tree
        .new_with_children(
            Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                size: Size {
                    width: length(width_px as f32),
                    height: length(height_px as f32),
                },
                ..Style::default()
            },
            &[header_node, body_node, status_node],
        )
        .expect("taffy root");

    tree.compute_layout(
        root,
        Size {
            width: AvailableSpace::Definite(width_px as f32),
            height: AvailableSpace::Definite(height_px as f32),
        },
    )
    .expect("compute_layout");

    let body_layout = tree.layout(body_node).unwrap();
    ViewerShellLayout {
        header: UiRect::from_taffy(tree.layout(header_node).unwrap(), 0.0, 0.0),
        body: UiRect::from_taffy(body_layout, 0.0, 0.0),
        status_bar: UiRect::from_taffy(tree.layout(status_node).unwrap(), 0.0, 0.0),
        empty_card: UiRect::from_taffy(
            tree.layout(empty_node).unwrap(),
            body_layout.location.x,
            body_layout.location.y,
        ),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonVariant {
    Primary,
    Secondary,
    Ghost,
}

#[allow(clippy::too_many_arguments)]
pub fn draw_button(
    canvas: &mut OffscreenCanvas<'_>,
    text: &mut TextRenderer,
    rect: UiRect,
    label: &str,
    font_size: f32,
    variant: ButtonVariant,
    theme: &PaneThemePalette,
) {
    if rect.w <= 0 || rect.h <= 0 {
        return;
    }
    let radius = 7.0_f32;
    let (fill, stroke, fg, weight) = match variant {
        ButtonVariant::Primary => (
            theme.accent_rgb,
            None,
            theme.background_rgb,
            Weight::SEMIBOLD,
        ),
        ButtonVariant::Secondary => (
            mix_rgb(theme.surface_rgb, theme.background_rgb, 40),
            Some(theme.border_rgb),
            theme.foreground_rgb,
            Weight::MEDIUM,
        ),
        ButtonVariant::Ghost => (
            mix_rgb(theme.surface_rgb, theme.foreground_rgb, 14),
            None,
            theme.muted_rgb,
            Weight::MEDIUM,
        ),
    };
    canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, radius as i32, fill, 255);
    if let Some(stroke_col) = stroke {
        canvas.stroke_rounded_rect(rect.x, rect.y, rect.w, rect.h, radius, 1.0, stroke_col, 255);
    }
    let tw = text.measure_text_weight(label, font_size, false, weight);
    let lh = font_size + 4.0;
    let tx = rect.x + ((rect.w - tw) / 2).max(4);
    let ty = rect.y + ((rect.h as f32 - lh) * 0.5).round() as i32;
    canvas.with_clip(rect.x + 2, rect.y, (rect.w - 4).max(0), rect.h, |c| {
        text.draw_text_weight(c, tx, ty, label, font_size, lh, fg, false, weight);
    });
}

#[allow(clippy::too_many_arguments)]
pub fn draw_badge_pill(
    canvas: &mut OffscreenCanvas<'_>,
    text: &mut TextRenderer,
    x: i32,
    y: i32,
    h: i32,
    label: &str,
    dot_rgb: Option<u32>,
    fg: u32,
    bg_fill: u32,
    border_opt: Option<u32>,
    monospace: bool,
) -> i32 {
    let font_size = 11.0;
    let lh = 15.0;
    let dot_space = if dot_rgb.is_some() { 12 } else { 0 };
    let tw = text.measure_text_weight(label, font_size, monospace, Weight::MEDIUM);
    let pw = tw + dot_space + 16;
    let r = (h / 2).min(10);
    canvas.fill_rounded_rect(x, y, pw, h, r, bg_fill, 255);
    if let Some(border) = border_opt {
        canvas.stroke_rounded_rect(x, y, pw, h, r as f32, 1.0, border, 255);
    }
    if let Some(dot) = dot_rgb {
        canvas.fill_circle(x as f32 + 10.0, y as f32 + h as f32 * 0.5, 3.0, dot, 255);
    }
    let tx = x + 8 + dot_space;
    let ty = y + ((h as f32 - lh) * 0.5).round() as i32;
    text.draw_text_weight(
        canvas,
        tx,
        ty,
        label,
        font_size,
        lh,
        fg,
        monospace,
        Weight::MEDIUM,
    );
    pw
}

pub fn draw_sparkle_icon(canvas: &mut OffscreenCanvas<'_>, rect: UiRect, rgb: u32) {
    let cx = rect.x as f32 + rect.w as f32 * 0.5;
    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    let r = (rect.w.min(rect.h) as f32) * 0.42;
    let pts = [
        (cx, cy - r),
        (cx + r * 0.28, cy - r * 0.28),
        (cx + r, cy),
        (cx + r * 0.28, cy + r * 0.28),
        (cx, cy + r),
        (cx - r * 0.28, cy + r * 0.28),
        (cx - r, cy),
        (cx - r * 0.28, cy - r * 0.28),
        (cx, cy - r),
    ];
    canvas.stroke_polyline(&pts, 1.5, rgb, 255);
    canvas.fill_circle(cx, cy, r * 0.26, rgb, 255);
}

pub fn draw_close_x(canvas: &mut OffscreenCanvas<'_>, rect: UiRect, rgb: u32) {
    let cx = rect.x as f32 + rect.w as f32 * 0.5;
    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    let d = 3.2;
    canvas.stroke_polyline(&[(cx - d, cy - d), (cx + d, cy + d)], 1.45, rgb, 255);
    canvas.stroke_polyline(&[(cx + d, cy - d), (cx - d, cy + d)], 1.45, rgb, 255);
}

pub fn draw_chevron_left(canvas: &mut OffscreenCanvas<'_>, rect: UiRect, rgb: u32) {
    let cx = rect.x as f32 + rect.w as f32 * 0.5;
    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    let pts = [(cx + 2.2, cy - 4.2), (cx - 2.2, cy), (cx + 2.2, cy + 4.2)];
    canvas.stroke_polyline(&pts, 1.6, rgb, 255);
}

pub fn draw_chevron_right(canvas: &mut OffscreenCanvas<'_>, rect: UiRect, rgb: u32) {
    let cx = rect.x as f32 + rect.w as f32 * 0.5;
    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    let pts = [(cx - 2.2, cy - 4.2), (cx + 2.2, cy), (cx - 2.2, cy + 4.2)];
    canvas.stroke_polyline(&pts, 1.6, rgb, 255);
}

pub fn draw_chevron_down(canvas: &mut OffscreenCanvas<'_>, rect: UiRect, rgb: u32) {
    let cx = rect.x as f32 + rect.w as f32 * 0.5;
    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    let pts = [(cx - 3.6, cy - 1.8), (cx, cy + 1.8), (cx + 3.6, cy - 1.8)];
    canvas.stroke_polyline(&pts, 1.5, rgb, 255);
}

pub fn draw_chevron_up(canvas: &mut OffscreenCanvas<'_>, rect: UiRect, rgb: u32) {
    let cx = rect.x as f32 + rect.w as f32 * 0.5;
    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    let pts = [(cx - 3.6, cy + 1.8), (cx, cy - 1.8), (cx + 3.6, cy + 1.8)];
    canvas.stroke_polyline(&pts, 1.5, rgb, 255);
}

pub fn draw_checkmark(canvas: &mut OffscreenCanvas<'_>, rect: UiRect, rgb: u32) {
    let cx = rect.x as f32 + rect.w as f32 * 0.5;
    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    let pts = [
        (cx - 3.6, cy + 0.2),
        (cx - 1.0, cy + 2.8),
        (cx + 3.8, cy - 2.8),
    ];
    canvas.stroke_polyline(&pts, 1.7, rgb, 255);
}

/// Split orientation toggle icon: outer pane frame with a vertical divider and tiny swap hint.
pub fn draw_split_flip_icon(canvas: &mut OffscreenCanvas<'_>, rect: UiRect, rgb: u32) {
    let cx = (rect.x + rect.w / 2) as f32;
    let cy = (rect.y + rect.h / 2) as f32;
    let x = cx - 5.5;
    let y = cy - 4.5;
    canvas.stroke_rounded_rect(x as i32, y as i32, 11, 9, 1.8, 1.3, rgb, 255);
    canvas.stroke_polyline(&[(cx, y + 0.5), (cx, y + 8.5)], 1.2, rgb, 255);
    canvas.stroke_polyline(&[(x + 2.0, cy), (cx - 1.5, cy)], 1.1, rgb, 150);
}

/// Pane swap icon: opposing horizontal arrows.
pub fn draw_swap_icon(canvas: &mut OffscreenCanvas<'_>, rect: UiRect, rgb: u32) {
    let cx = rect.x as f32 + rect.w as f32 * 0.5;
    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    // Top arrow pointing right
    canvas.stroke_polyline(
        &[(cx - 4.5, cy - 2.2), (cx + 4.2, cy - 2.2)],
        1.35,
        rgb,
        255,
    );
    canvas.stroke_polyline(
        &[
            (cx + 2.1, cy - 4.2),
            (cx + 4.3, cy - 2.2),
            (cx + 2.1, cy - 0.3),
        ],
        1.3,
        rgb,
        255,
    );
    // Bottom arrow pointing left
    canvas.stroke_polyline(
        &[(cx + 4.5, cy + 2.3), (cx - 4.2, cy + 2.3)],
        1.35,
        rgb,
        255,
    );
    canvas.stroke_polyline(
        &[
            (cx - 2.1, cy + 0.3),
            (cx - 4.3, cy + 2.3),
            (cx - 2.1, cy + 4.3),
        ],
        1.3,
        rgb,
        255,
    );
}

#[allow(clippy::too_many_arguments)]
pub fn draw_scrollbar(
    canvas: &mut OffscreenCanvas<'_>,
    right_x: i32,
    y: i32,
    h: i32,
    total_items: usize,
    visible_items: usize,
    scroll_pos: usize,
    rgb: u32,
) {
    if total_items <= visible_items || h <= 16 || visible_items == 0 {
        return;
    }
    let bar_h = ((h as usize * visible_items) / total_items).clamp(20, h as usize) as i32;
    let max_scroll = total_items.saturating_sub(visible_items).max(1);
    let clamped = scroll_pos.min(max_scroll);
    let bar_y = y + ((h - bar_h) * clamped as i32) / max_scroll as i32;
    canvas.fill_rounded_rect(right_x - 6, bar_y, 4, bar_h, 2, rgb, 150);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_non_overlapping(rects: &[UiRect]) {
        for i in 0..rects.len() {
            for j in (i + 1)..rects.len() {
                let a = rects[i];
                let b = rects[j];
                let overlap_x = a.x < b.x + b.w && b.x < a.x + a.w;
                let overlap_y = a.y < b.y + b.h && b.y < a.y + a.h;
                assert!(!(overlap_x && overlap_y), "rects overlap: {a:?} and {b:?}");
            }
        }
    }

    #[test]
    fn reader_shell_is_chrome_free_in_setup_and_full_width_in_companion() {
        for (w, h) in [(300u32, 400u32), (640, 480), (1280, 900)] {
            let setup = compute_reader_shell(w, h, false, false);
            assert!(setup.top_bar.is_none());
            assert!(setup.banner.is_none());
            assert!(setup.status_bar.is_none());
            assert_eq!(setup.body, UiRect::new(0, 0, w as i32, h as i32));

            let companion = compute_reader_shell(w, h, true, true);
            assert_eq!(companion.top_bar.unwrap().h, TOP_BAR_H);
            assert_eq!(companion.banner.unwrap().h, BANNER_H);
            assert_eq!(companion.code_area.w, w as i32);
            assert_eq!(companion.status_bar.unwrap().h, STATUS_H);
            assert_non_overlapping(&[
                companion.top_bar.unwrap(),
                companion.banner.unwrap(),
                companion.code_area,
                companion.status_bar.unwrap(),
            ]);
        }
    }

    #[test]
    fn companion_header_keeps_tier1_stepper_visible_on_narrow_panes() {
        let narrow = layout_companion_header(
            UiRect::new(0, 0, 340, TOP_BAR_H),
            36,
            Some(52),
            Some(46),
            72,
        );
        assert!(narrow.step_prev.is_some());
        assert!(narrow.step_next.is_some());
        assert!(narrow.follow_toggle.is_some());
        assert!(narrow.layout_flip.is_none());

        let wide = layout_companion_header(
            UiRect::new(0, 0, 720, TOP_BAR_H),
            36,
            Some(52),
            Some(46),
            72,
        );
        assert!(wide.step_prev.is_some());
        assert!(wide.fold_toggle.is_some());
        assert!(wide.diff_toggle.is_some());
        assert!(wide.layout_flip.is_some());
        assert!(wide.layout_swap.is_some());
    }

    #[test]
    fn viewer_shell_centers_empty_card_within_body() {
        for (w, h) in [(300u32, 400u32), (640, 480), (1280, 900)] {
            let shell = compute_viewer_shell(w, h);
            assert_non_overlapping(&[shell.header, shell.body, shell.status_bar]);
            assert!(shell.empty_card.x >= shell.body.x);
            assert!(shell.empty_card.x + shell.empty_card.w <= shell.body.x + shell.body.w);
            assert!(shell.empty_card.y >= shell.body.y);
            assert!(shell.empty_card.y + shell.empty_card.h <= shell.body.y + shell.body.h);
        }
    }
}
