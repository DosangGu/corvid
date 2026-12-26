use corvid_plugin_sdk::PaneThemePalette;
use cosmic_text::Weight;
use taffy::prelude::*;

use crate::canvas::{OffscreenCanvas, TextRenderer, mix_rgb};

pub const TOP_BAR_H: i32 = 44;
pub const BANNER_H: i32 = 32;
pub const STATUS_H: i32 = 26;
pub const SIDEBAR_BREAKPOINT_W: i32 = 640;
pub const SIDEBAR_W: i32 = 224;
pub const BREADCRUMB_H: i32 = 30;
pub const COMPOSER_H: i32 = 50;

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
    pub top_bar: UiRect,
    pub banner: Option<UiRect>,
    pub body: UiRect,
    pub status_bar: UiRect,
    pub sidebar: Option<UiRect>,
    pub breadcrumb: Option<UiRect>,
    pub code_area: UiRect,
    pub composer: Option<UiRect>,
}

pub fn compute_reader_shell(
    width_px: u32,
    height_px: u32,
    has_banner: bool,
    walkthrough_split: bool,
    composer_open: bool,
) -> ReaderShellLayout {
    let mut tree: TaffyTree<()> = TaffyTree::new();
    let top_bar_node = tree
        .new_leaf(Style {
            size: Size {
                width: percent(1.0),
                height: length(TOP_BAR_H as f32),
            },
            flex_shrink: 0.0,
            ..Style::default()
        })
        .expect("taffy leaf");
    let banner_node = has_banner.then(|| {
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

    let use_sidebar = walkthrough_split && width_px as i32 >= SIDEBAR_BREAKPOINT_W;
    let use_breadcrumb = walkthrough_split && !use_sidebar;

    let sidebar_node = use_sidebar.then(|| {
        tree.new_leaf(Style {
            size: Size {
                width: length(SIDEBAR_W as f32),
                height: percent(1.0),
            },
            flex_shrink: 0.0,
            ..Style::default()
        })
        .expect("taffy leaf")
    });
    let breadcrumb_node = use_breadcrumb.then(|| {
        tree.new_leaf(Style {
            size: Size {
                width: percent(1.0),
                height: length(BREADCRUMB_H as f32),
            },
            flex_shrink: 0.0,
            ..Style::default()
        })
        .expect("taffy leaf")
    });
    let composer_node = composer_open.then(|| {
        tree.new_leaf(Style {
            size: Size {
                width: percent(1.0),
                height: length(COMPOSER_H as f32),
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

    let mut right_children = Vec::with_capacity(3);
    if let Some(bc) = breadcrumb_node {
        right_children.push(bc);
    }
    right_children.push(code_node);
    if let Some(cmp) = composer_node {
        right_children.push(cmp);
    }
    let right_col = tree
        .new_with_children(
            Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                flex_grow: 1.0,
                size: Size {
                    width: auto(),
                    height: percent(1.0),
                },
                min_size: Size {
                    width: length(0.0),
                    height: length(0.0),
                },
                ..Style::default()
            },
            &right_children,
        )
        .expect("taffy container");

    let mut body_children = Vec::with_capacity(2);
    if let Some(sb) = sidebar_node {
        body_children.push(sb);
    }
    body_children.push(right_col);
    let body_node = tree
        .new_with_children(
            Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Row,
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
        .expect("taffy container");

    let mut root_children = Vec::with_capacity(4);
    root_children.push(top_bar_node);
    if let Some(b) = banner_node {
        root_children.push(b);
    }
    root_children.push(body_node);
    root_children.push(status_node);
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

    let top_bar = UiRect::from_taffy(tree.layout(top_bar_node).unwrap(), 0.0, 0.0);
    let banner = banner_node.map(|n| UiRect::from_taffy(tree.layout(n).unwrap(), 0.0, 0.0));
    let body_layout = tree.layout(body_node).unwrap();
    let body = UiRect::from_taffy(body_layout, 0.0, 0.0);
    let status_bar = UiRect::from_taffy(tree.layout(status_node).unwrap(), 0.0, 0.0);

    let bx = body_layout.location.x;
    let by = body_layout.location.y;
    let sidebar = sidebar_node.map(|n| UiRect::from_taffy(tree.layout(n).unwrap(), bx, by));

    let right_layout = tree.layout(right_col).unwrap();
    let rx = bx + right_layout.location.x;
    let ry = by + right_layout.location.y;
    let breadcrumb = breadcrumb_node.map(|n| UiRect::from_taffy(tree.layout(n).unwrap(), rx, ry));
    let code_area = UiRect::from_taffy(tree.layout(code_node).unwrap(), rx, ry);
    let composer = composer_node.map(|n| UiRect::from_taffy(tree.layout(n).unwrap(), rx, ry));

    ReaderShellLayout {
        top_bar,
        banner,
        body,
        status_bar,
        sidebar,
        breadcrumb,
        code_area,
        composer,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StarterCardLayout {
    pub card: UiRect,
    pub title: UiRect,
    pub subtitle: UiRect,
    pub scope_bar: UiRect,
    pub pr_panel: Option<UiRect>,
    pub prompt_box: UiRect,
    pub presets_row: UiRect,
    pub actions_row: UiRect,
    pub launch_btn: UiRect,
    pub copy_btn: UiRect,
}

pub fn compute_starter_card(body: UiRect, show_pr_panel: bool) -> StarterCardLayout {
    let mut tree: TaffyTree<()> = TaffyTree::new();
    let title_node = tree
        .new_leaf(Style {
            size: Size {
                width: percent(1.0),
                height: length(24.0),
            },
            ..Style::default()
        })
        .expect("taffy leaf");
    let subtitle_node = tree
        .new_leaf(Style {
            size: Size {
                width: percent(1.0),
                height: length(36.0),
            },
            ..Style::default()
        })
        .expect("taffy leaf");
    let scope_node = tree
        .new_leaf(Style {
            size: Size {
                width: percent(1.0),
                height: length(32.0),
            },
            ..Style::default()
        })
        .expect("taffy leaf");
    let pr_node = show_pr_panel.then(|| {
        tree.new_leaf(Style {
            size: Size {
                width: percent(1.0),
                height: length(114.0),
            },
            ..Style::default()
        })
        .expect("taffy leaf")
    });
    let prompt_h = if show_pr_panel { 66.0 } else { 88.0 };
    let prompt_node = tree
        .new_leaf(Style {
            size: Size {
                width: percent(1.0),
                height: length(prompt_h),
            },
            ..Style::default()
        })
        .expect("taffy leaf");
    let presets_node = tree
        .new_leaf(Style {
            size: Size {
                width: percent(1.0),
                height: length(26.0),
            },
            ..Style::default()
        })
        .expect("taffy leaf");

    let launch_node = tree
        .new_leaf(Style {
            size: Size {
                width: if body.w < 360 {
                    percent(1.0)
                } else {
                    length(172.0)
                },
                height: length(34.0),
            },
            flex_shrink: 0.0,
            ..Style::default()
        })
        .expect("taffy leaf");
    let copy_node = tree
        .new_leaf(Style {
            size: Size {
                width: if body.w < 360 {
                    percent(1.0)
                } else {
                    length(116.0)
                },
                height: length(34.0),
            },
            flex_shrink: 0.0,
            ..Style::default()
        })
        .expect("taffy leaf");
    let stack_actions = body.w < 360;
    let actions_node = tree
        .new_with_children(
            Style {
                display: Display::Flex,
                flex_direction: if stack_actions {
                    FlexDirection::Column
                } else {
                    FlexDirection::Row
                },
                gap: Size {
                    width: length(10.0),
                    height: length(8.0),
                },
                size: Size {
                    width: percent(1.0),
                    height: length(if stack_actions { 76.0 } else { 34.0 }),
                },
                ..Style::default()
            },
            &[launch_node, copy_node],
        )
        .expect("taffy row");

    let mut card_children = Vec::with_capacity(7);
    card_children.push(title_node);
    card_children.push(subtitle_node);
    card_children.push(scope_node);
    if let Some(p) = pr_node {
        card_children.push(p);
    }
    card_children.push(prompt_node);
    card_children.push(presets_node);
    card_children.push(actions_node);

    let outer_pad = if body.w < 360 { 12.0 } else { 20.0 };
    let card_pad = if body.w < 360 { 14.0 } else { 22.0 };
    let card_node = tree
        .new_with_children(
            Style {
                display: Display::Flex,
                flex_direction: FlexDirection::Column,
                size: Size {
                    width: percent(1.0),
                    height: auto(),
                },
                max_size: Size {
                    width: length(520.0),
                    height: auto(),
                },
                padding: Rect {
                    left: length(card_pad),
                    right: length(card_pad),
                    top: length(card_pad),
                    bottom: length(card_pad),
                },
                gap: Size {
                    width: length(0.0),
                    height: length(12.0),
                },
                ..Style::default()
            },
            &card_children,
        )
        .expect("taffy card");

    let justify = if body.h >= 460 {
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
                    top: length(16.0),
                    bottom: length(16.0),
                },
                ..Style::default()
            },
            &[card_node],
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

    let card_layout = tree.layout(card_node).unwrap();
    let cx = body.x as f32 + card_layout.location.x;
    let cy = body.y as f32 + card_layout.location.y;
    let card = UiRect::from_taffy(card_layout, body.x as f32, body.y as f32);

    let actions_layout = tree.layout(actions_node).unwrap();
    let ax = cx + actions_layout.location.x;
    let ay = cy + actions_layout.location.y;

    StarterCardLayout {
        card,
        title: UiRect::from_taffy(tree.layout(title_node).unwrap(), cx, cy),
        subtitle: UiRect::from_taffy(tree.layout(subtitle_node).unwrap(), cx, cy),
        scope_bar: UiRect::from_taffy(tree.layout(scope_node).unwrap(), cx, cy),
        pr_panel: pr_node.map(|n| UiRect::from_taffy(tree.layout(n).unwrap(), cx, cy)),
        prompt_box: UiRect::from_taffy(tree.layout(prompt_node).unwrap(), cx, cy),
        presets_row: UiRect::from_taffy(tree.layout(presets_node).unwrap(), cx, cy),
        actions_row: UiRect::from_taffy(actions_layout, cx, cy),
        launch_btn: UiRect::from_taffy(tree.layout(launch_node).unwrap(), ax, ay),
        copy_btn: UiRect::from_taffy(tree.layout(copy_node).unwrap(), ax, ay),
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
    let radius = 6.0_f32;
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

/// Draws a recessed segmented pill control and returns the hit rectangle for each item.
pub fn draw_segmented_pill(
    canvas: &mut OffscreenCanvas<'_>,
    text: &mut TextRenderer,
    rect: UiRect,
    labels: &[&str],
    active_idx: usize,
    font_size: f32,
    theme: &PaneThemePalette,
) -> Vec<UiRect> {
    if labels.is_empty() || rect.w <= 8 || rect.h <= 8 {
        return Vec::new();
    }
    let track_bg = mix_rgb(theme.background_rgb, theme.surface_rgb, 130);
    canvas.fill_rounded_rect(rect.x, rect.y, rect.w, rect.h, 7, track_bg, 255);
    canvas.stroke_rounded_rect(
        rect.x,
        rect.y,
        rect.w,
        rect.h,
        7.0,
        1.0,
        mix_rgb(theme.border_rgb, theme.surface_rgb, 110),
        255,
    );

    let pad = 2;
    let inner_w = (rect.w - pad * 2).max(0);
    let inner_h = (rect.h - pad * 2).max(0);
    let raw_widths: Vec<i32> = labels
        .iter()
        .enumerate()
        .map(|(idx, label)| {
            let weight = if idx == active_idx {
                Weight::SEMIBOLD
            } else {
                Weight::NORMAL
            };
            text.measure_text_weight(label, font_size, false, weight) + 18
        })
        .collect();
    let total_raw: i32 = raw_widths.iter().sum::<i32>().max(1);
    let mut hits = Vec::with_capacity(labels.len());
    let mut sx = rect.x + pad;

    for (idx, label) in labels.iter().enumerate() {
        let sw = if idx + 1 == labels.len() {
            ((rect.x + rect.w - pad) - sx).max(0)
        } else if total_raw <= inner_w {
            let extra = (inner_w - total_raw) / labels.len() as i32;
            (raw_widths[idx] + extra).max(0)
        } else {
            ((raw_widths[idx] * inner_w) / total_raw).max(16)
        };
        let seg = UiRect::new(sx, rect.y + pad, sw, inner_h);
        sx += sw;
        let active = idx == active_idx;
        if active {
            let pill_fill = mix_rgb(theme.surface_rgb, theme.accent_rgb, 52);
            canvas.fill_rounded_rect(seg.x, seg.y, seg.w, seg.h, 5, pill_fill, 255);
            canvas.stroke_rounded_rect(
                seg.x,
                seg.y,
                seg.w,
                seg.h,
                5.0,
                1.0,
                mix_rgb(theme.border_rgb, theme.accent_rgb, 130),
                255,
            );
        }
        let weight = if active {
            Weight::SEMIBOLD
        } else {
            Weight::NORMAL
        };
        let fg = if active {
            theme.foreground_rgb
        } else {
            theme.muted_rgb
        };
        let tw = text.measure_text_weight(label, font_size, false, weight);
        let lh = font_size + 4.0;
        let tx = seg.x + ((seg.w - tw) / 2).max(3);
        let ty = seg.y + ((seg.h as f32 - lh) * 0.5).round() as i32;
        canvas.with_clip(seg.x + 2, seg.y, (seg.w - 4).max(0), seg.h, |c| {
            text.draw_text_weight(c, tx, ty, label, font_size, lh, fg, false, weight);
        });
        hits.push(seg);
    }
    hits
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
    let r = (h / 2).min(9);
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
    fn reader_shell_collapses_sidebar_responsively_and_never_overlaps() {
        for (w, h) in [(300u32, 400u32), (640, 480), (1280, 900)] {
            let shell = compute_reader_shell(w, h, true, true, true);
            assert_eq!(shell.top_bar.h, TOP_BAR_H);
            assert_eq!(shell.status_bar.h, STATUS_H);
            assert_eq!(shell.status_bar.y + shell.status_bar.h, h as i32);

            let mut top_level = vec![shell.top_bar, shell.body, shell.status_bar];
            if let Some(b) = shell.banner {
                top_level.push(b);
            }
            assert_non_overlapping(&top_level);

            if w as i32 >= SIDEBAR_BREAKPOINT_W {
                assert!(shell.sidebar.is_some());
                assert!(shell.breadcrumb.is_none());
                assert_non_overlapping(&[
                    shell.sidebar.unwrap(),
                    shell.code_area,
                    shell.composer.unwrap(),
                ]);
            } else {
                assert!(shell.sidebar.is_none());
                assert!(shell.breadcrumb.is_some());
                assert_non_overlapping(&[
                    shell.breadcrumb.unwrap(),
                    shell.code_area,
                    shell.composer.unwrap(),
                ]);
            }
        }
    }

    #[test]
    fn starter_card_centers_and_fits_all_viewports() {
        for (w, h) in [(300u32, 400u32), (640, 480), (1280, 900)] {
            let shell = compute_reader_shell(w, h, false, false, false);
            let card = compute_starter_card(shell.body, true);
            assert!(card.card.x >= shell.body.x);
            assert!(card.card.x + card.card.w <= shell.body.x + shell.body.w);
            assert!(card.card.w <= 520);
            if w >= 640 {
                let left_gap = card.card.x - shell.body.x;
                let right_gap = (shell.body.x + shell.body.w) - (card.card.x + card.card.w);
                assert!((left_gap - right_gap).abs() <= 2);
            }
            let mut rows = vec![
                card.title,
                card.subtitle,
                card.scope_bar,
                card.prompt_box,
                card.presets_row,
                card.actions_row,
            ];
            if let Some(pr) = card.pr_panel {
                rows.push(pr);
            }
            assert_non_overlapping(&rows);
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
