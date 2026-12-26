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
    pub questions_drawer: Option<UiRect>,
    pub status_bar: Option<UiRect>,
}

pub fn compute_reader_shell(
    width_px: u32,
    height_px: u32,
    show_header: bool,
    has_banner: bool,
    questions_drawer_open: bool,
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

    let drawer_h = ((height_px as f32) * 0.38).clamp(112.0, 220.0);
    let drawer_node = (show_header && questions_drawer_open).then(|| {
        tree.new_leaf(Style {
            size: Size {
                width: percent(1.0),
                height: length(drawer_h.min((height_px as f32 - 96.0).max(80.0))),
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

    let mut body_children = Vec::with_capacity(2);
    body_children.push(code_node);
    if let Some(d) = drawer_node {
        body_children.push(d);
    }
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
            &body_children,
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
    let questions_drawer = drawer_node.map(|n| UiRect::from_taffy(tree.layout(n).unwrap(), bx, by));
    let status_bar = status_node.map(|n| UiRect::from_taffy(tree.layout(n).unwrap(), 0.0, 0.0));

    ReaderShellLayout {
        top_bar,
        banner,
        body,
        code_area,
        questions_drawer,
        status_bar,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StarterHeroLayout {
    pub hero_badge: UiRect,
    pub hero_title: UiRect,
    pub hero_subtitle: UiRect,
    pub composer: UiRect,
    pub pr_chip_row: Option<UiRect>,
    pub prompt_area: UiRect,
    pub toolbar: UiRect,
    pub suggestions_row: UiRect,
    pub pr_picker: Option<UiRect>,
}

pub fn compute_starter_hero(
    body: UiRect,
    has_attached_pr: bool,
    show_pr_picker: bool,
) -> StarterHeroLayout {
    let mut tree: TaffyTree<()> = TaffyTree::new();

    let badge_node = tree
        .new_leaf(Style {
            size: Size {
                width: length(38.0),
                height: length(38.0),
            },
            align_self: Some(AlignSelf::CENTER),
            margin: Rect {
                bottom: length(10.0),
                ..Rect::zero()
            },
            ..Style::default()
        })
        .expect("taffy leaf");
    let title_node = tree
        .new_leaf(Style {
            size: Size {
                width: percent(1.0),
                height: length(30.0),
            },
            margin: Rect {
                bottom: length(6.0),
                ..Rect::zero()
            },
            ..Style::default()
        })
        .expect("taffy leaf");
    let subtitle_node = tree
        .new_leaf(Style {
            size: Size {
                width: percent(1.0),
                height: length(20.0),
            },
            margin: Rect {
                bottom: length(22.0),
                ..Rect::zero()
            },
            ..Style::default()
        })
        .expect("taffy leaf");

    let pr_chip_node = has_attached_pr.then(|| {
        tree.new_leaf(Style {
            size: Size {
                width: percent(1.0),
                height: length(30.0),
            },
            margin: Rect {
                top: length(10.0),
                left: length(14.0),
                right: length(14.0),
                bottom: length(0.0),
            },
            ..Style::default()
        })
        .expect("taffy leaf")
    });
    let prompt_node = tree
        .new_leaf(Style {
            size: Size {
                width: percent(1.0),
                height: length(82.0),
            },
            padding: Rect {
                left: length(18.0),
                right: length(18.0),
                top: length(14.0),
                bottom: length(10.0),
            },
            ..Style::default()
        })
        .expect("taffy leaf");
    let toolbar_node = tree
        .new_leaf(Style {
            size: Size {
                width: percent(1.0),
                height: length(48.0),
            },
            ..Style::default()
        })
        .expect("taffy leaf");

    let mut composer_children = Vec::with_capacity(3);
    if let Some(chip) = pr_chip_node {
        composer_children.push(chip);
    }
    composer_children.push(prompt_node);
    composer_children.push(toolbar_node);
    let composer_node = tree
        .new_with_children(
            Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                size: Size {
                    width: percent(1.0),
                    height: auto(),
                },
                ..Style::default()
            },
            &composer_children,
        )
        .expect("taffy composer");

    let suggestions_node = tree
        .new_leaf(Style {
            size: Size {
                width: percent(1.0),
                height: length(30.0),
            },
            margin: Rect {
                top: length(14.0),
                ..Rect::zero()
            },
            ..Style::default()
        })
        .expect("taffy leaf");

    let pr_picker_node = show_pr_picker.then(|| {
        tree.new_leaf(Style {
            size: Size {
                width: percent(1.0),
                height: length(148.0),
            },
            margin: Rect {
                top: length(12.0),
                ..Rect::zero()
            },
            ..Style::default()
        })
        .expect("taffy leaf")
    });

    let mut stack_children = Vec::with_capacity(6);
    stack_children.push(badge_node);
    stack_children.push(title_node);
    stack_children.push(subtitle_node);
    stack_children.push(composer_node);
    stack_children.push(suggestions_node);
    if let Some(picker) = pr_picker_node {
        stack_children.push(picker);
    }
    let stack_node = tree
        .new_with_children(
            Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                size: Size {
                    width: percent(1.0),
                    height: auto(),
                },
                max_size: Size {
                    width: length(640.0),
                    height: auto(),
                },
                ..Style::default()
            },
            &stack_children,
        )
        .expect("taffy stack");

    let outer_pad = if body.w < 420 { 16.0 } else { 28.0 };
    let justify = if body.h >= 440 {
        JustifyContent::CENTER
    } else {
        JustifyContent::FLEX_START
    };
    let root = tree
        .new_with_children(
            Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                align_items: AlignItems::CENTER,
                justify_content: justify,
                size: Size {
                    width: length(body.w.max(0) as f32),
                    height: length(body.h.max(0) as f32),
                },
                padding: Rect {
                    left: length(outer_pad),
                    right: length(outer_pad),
                    top: length(20.0),
                    bottom: length(36.0),
                },
                ..Style::default()
            },
            &[stack_node],
        )
        .expect("taffy root");

    tree.compute_layout(
        root,
        Size {
            width: AvailableSpace::Definite(body.w.max(0) as f32),
            height: AvailableSpace::Definite(body.h.max(0) as f32),
        },
    )
    .expect("compute_layout");

    let sl = tree.layout(stack_node).unwrap();
    let sx = body.x as f32 + sl.location.x;
    let sy = body.y as f32 + sl.location.y;

    let cl = tree.layout(composer_node).unwrap();
    let cx = sx + cl.location.x;
    let cy = sy + cl.location.y;

    StarterHeroLayout {
        hero_badge: UiRect::from_taffy(tree.layout(badge_node).unwrap(), sx, sy),
        hero_title: UiRect::from_taffy(tree.layout(title_node).unwrap(), sx, sy),
        hero_subtitle: UiRect::from_taffy(tree.layout(subtitle_node).unwrap(), sx, sy),
        composer: UiRect::from_taffy(cl, sx, sy),
        pr_chip_row: pr_chip_node.map(|n| UiRect::from_taffy(tree.layout(n).unwrap(), cx, cy)),
        prompt_area: UiRect::from_taffy(tree.layout(prompt_node).unwrap(), cx, cy),
        toolbar: UiRect::from_taffy(tree.layout(toolbar_node).unwrap(), cx, cy),
        suggestions_row: UiRect::from_taffy(tree.layout(suggestions_node).unwrap(), sx, sy),
        pr_picker: pr_picker_node.map(|n| UiRect::from_taffy(tree.layout(n).unwrap(), sx, sy)),
    }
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

pub fn draw_pr_icon(canvas: &mut OffscreenCanvas<'_>, rect: UiRect, rgb: u32) {
    let cx = rect.x as f32 + rect.w as f32 * 0.5;
    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    let lx = cx - 3.2;
    let rx = cx + 3.2;
    let ty = cy - 4.0;
    let by = cy + 4.0;
    canvas.stroke_polyline(&[(lx, ty + 1.8), (lx, by - 1.8)], 1.35, rgb, 255);
    canvas.stroke_polyline(&[(rx, ty + 0.5), (rx, by - 1.8)], 1.35, rgb, 255);
    canvas.stroke_polyline(&[(lx + 1.8, ty + 0.5), (rx, ty + 0.5)], 1.35, rgb, 255);
    canvas.fill_circle(lx, ty, 1.85, rgb, 255);
    canvas.fill_circle(lx, by, 1.85, rgb, 255);
    canvas.fill_circle(rx, by, 1.85, rgb, 255);
}

pub fn draw_arrow_right(canvas: &mut OffscreenCanvas<'_>, rect: UiRect, rgb: u32) {
    let cx = rect.x as f32 + rect.w as f32 * 0.5;
    let cy = rect.y as f32 + rect.h as f32 * 0.5;
    canvas.stroke_polyline(&[(cx - 4.5, cy), (cx + 4.0, cy)], 1.6, rgb, 255);
    canvas.stroke_polyline(
        &[(cx + 0.8, cy - 3.4), (cx + 4.2, cy), (cx + 0.8, cy + 3.4)],
        1.6,
        rgb,
        255,
    );
}

pub fn draw_copy_icon(canvas: &mut OffscreenCanvas<'_>, rect: UiRect, rgb: u32) {
    let x = rect.x + (rect.w - 11) / 2;
    let y = rect.y + (rect.h - 11) / 2;
    canvas.stroke_rounded_rect(x + 3, y, 8, 8, 1.8, 1.2, rgb, 200);
    canvas.stroke_rounded_rect(x, y + 3, 8, 8, 1.8, 1.2, rgb, 255);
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
            let setup = compute_reader_shell(w, h, false, false, false);
            assert!(setup.top_bar.is_none());
            assert!(setup.banner.is_none());
            assert!(setup.questions_drawer.is_none());
            assert!(setup.status_bar.is_none());
            assert_eq!(setup.body, UiRect::new(0, 0, w as i32, h as i32));

            let companion = compute_reader_shell(w, h, true, true, true);
            assert_eq!(companion.top_bar.unwrap().h, TOP_BAR_H);
            assert_eq!(companion.banner.unwrap().h, BANNER_H);
            assert_eq!(companion.code_area.w, w as i32);
            assert!(companion.questions_drawer.is_some());
            assert_eq!(companion.status_bar.unwrap().h, STATUS_H);
            assert_non_overlapping(&[
                companion.top_bar.unwrap(),
                companion.banner.unwrap(),
                companion.code_area,
                companion.questions_drawer.unwrap(),
                companion.status_bar.unwrap(),
            ]);
        }
    }

    #[test]
    fn starter_hero_centers_and_fits_all_viewports() {
        for (w, h) in [(300u32, 400u32), (640, 480), (1280, 900)] {
            let shell = compute_reader_shell(w, h, false, false, false);
            let hero = compute_starter_hero(shell.body, true, true);
            assert!(hero.composer.x >= shell.body.x);
            assert!(hero.composer.x + hero.composer.w <= shell.body.x + shell.body.w);
            assert!(hero.composer.w <= 640);
            if w >= 700 {
                let left_gap = hero.composer.x - shell.body.x;
                let right_gap = (shell.body.x + shell.body.w) - (hero.composer.x + hero.composer.w);
                assert!((left_gap - right_gap).abs() <= 2);
            }
            let inner = [hero.pr_chip_row.unwrap(), hero.prompt_area, hero.toolbar];
            assert_non_overlapping(&inner);
            let outer = [
                hero.hero_badge,
                hero.hero_title,
                hero.hero_subtitle,
                hero.composer,
                hero.suggestions_row,
                hero.pr_picker.unwrap(),
            ];
            assert_non_overlapping(&outer);
        }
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
