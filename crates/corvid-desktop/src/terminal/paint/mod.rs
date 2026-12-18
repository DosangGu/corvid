use std::ops::Range;

use corvid_protocol::ansi_screen::{
    Cell, Color, CursorShape, Screen, UnderlineStyle as CellUnderlineStyle,
};
use corvid_protocol::{
    DEFAULT_TERMINAL_BACKGROUND_RGB, DEFAULT_TERMINAL_FOREGROUND_RGB, default_palette_256,
};
use gpui::{
    App, Bounds, FontStyle, FontWeight, PathBuilder, Pixels, Point, SharedString, TextRun,
    UnderlineStyle, Window, fill, point, px, rgb, size,
};

use crate::terminal::session::Grid;

mod graphic;

pub const BACKGROUND: u32 = DEFAULT_TERMINAL_BACKGROUND_RGB;
const FOREGROUND: u32 = DEFAULT_TERMINAL_FOREGROUND_RGB;
const DIM_FOREGROUND: u32 = 0x8b8b95;

#[derive(Clone, Copy)]
pub struct PaintColors {
    pub background: u32,
    pub foreground: u32,
    pub dim_foreground: u32,
    pub cursor: Option<u32>,
    pub palette: [u32; 256],
    pub dimmed: bool,
}

impl Default for PaintColors {
    fn default() -> Self {
        Self {
            background: BACKGROUND,
            foreground: FOREGROUND,
            dim_foreground: DIM_FOREGROUND,
            cursor: None,
            palette: default_palette_256(None),
            dimmed: false,
        }
    }
}

impl PaintColors {
    pub fn from_effective(
        base_bg: u32,
        base_fg: u32,
        override_colors: Option<&corvid_protocol::wire::TerminalColors>,
    ) -> Self {
        let background = override_colors
            .and_then(|c| c.background_rgb)
            .unwrap_or(base_bg);
        let foreground = override_colors
            .and_then(|c| c.foreground_rgb)
            .unwrap_or(base_fg);
        let cursor = override_colors.and_then(|c| c.cursor_rgb);
        let ansi_16 = override_colors
            .map(|c| c.ansi_palette.as_slice())
            .filter(|p| p.len() == 16);
        let mut palette = default_palette_256(ansi_16);
        if let Some(colors) = override_colors {
            for entry in &colors.extended_palette {
                if (16..=255).contains(&entry.index) && entry.rgb <= 0x00ff_ffff {
                    palette[entry.index as usize] = entry.rgb;
                }
            }
        }
        Self {
            background,
            foreground,
            dim_foreground: dim_foreground(foreground, background),
            cursor,
            palette,
            dimmed: false,
        }
    }
}

#[derive(Clone, Copy)]
pub struct Metrics {
    column: Pixels,
    pub row: Pixels,
    font_size: Pixels,
    baseline: Pixels,
    underline_offset: Pixels,
    scale_factor: f32,
}

impl Metrics {
    pub fn measure(window: &Window, family: &SharedString, font_size: Pixels) -> Self {
        let line = window.text_system().shape_line(
            "M".into(),
            font_size,
            &[text_run(1, Style::default(), family)],
            None,
        );
        let mut metrics = Self::from_reference(line.width, line.ascent, line.descent, font_size);
        metrics.scale_factor = window.scale_factor().max(1.0);
        metrics
    }

    fn from_reference(width: Pixels, ascent: Pixels, descent: Pixels, font_size: Pixels) -> Self {
        let row = (ascent + descent).max(font_size);
        Self {
            column: width.max(px(1.)),
            row,
            font_size,
            baseline: centered_baseline(row, ascent, descent),
            underline_offset: descent * 0.618,
            scale_factor: 1.0,
        }
    }

    pub fn scale_factor(self) -> f32 {
        self.scale_factor
    }

    #[cfg(test)]
    pub fn with_scale_factor(mut self, scale_factor: f32) -> Self {
        self.scale_factor = scale_factor.max(1.0);
        self
    }

    #[cfg(test)]
    pub(crate) fn for_test(column: Pixels, row: Pixels, scale_factor: f32) -> Self {
        Self::from_reference(column, row, px(0.), row).with_scale_factor(scale_factor)
    }

    pub fn grid(self, bounds: Bounds<Pixels>) -> Grid {
        Grid::with_cell_size(
            (f32::from(bounds.size.height) / f32::from(self.row)) as u16,
            (f32::from(bounds.size.width) / f32::from(self.column)) as u16,
            (f32::from(self.column) * self.scale_factor)
                .round()
                .max(1.0) as u32,
            (f32::from(self.row) * self.scale_factor).round().max(1.0) as u32,
        )
    }

    pub fn cell(self, origin: Point<Pixels>, row: u16, col: u16, count: u16) -> Bounds<Pixels> {
        Bounds {
            origin: origin + point(self.column * f32::from(col), self.row * f32::from(row)),
            size: size(self.column * f32::from(count), self.row),
        }
    }

    pub fn position(self, bounds: Bounds<Pixels>, point: Point<Pixels>) -> (u16, u16) {
        let grid = self.grid(bounds);
        let relative = point - bounds.origin;
        let row = ((relative.y / self.row) as u16).min(grid.rows.get() - 1);
        let col = ((relative.x / self.column) as u16).min(grid.cols.get() - 1);
        (row, col)
    }
}

#[derive(Clone, Copy)]
struct PaintCursor {
    row: u16,
    col: u16,
    width: u16,
    shape: CursorShape,
    color: u32,
}

pub struct Frame {
    spans: Vec<Span>,
    cursor: Option<PaintCursor>,
    ime_cursor: Option<(u16, u16)>,
    background: u32,
    pub images: Vec<(
        corvid_protocol::wire::TerminalImagePlacement,
        std::sync::Arc<gpui::RenderImage>,
    )>,
    pub image_cell_size: Option<(u32, u32)>,
}

impl Default for Frame {
    fn default() -> Self {
        Self {
            spans: Vec::new(),
            cursor: None,
            ime_cursor: None,
            background: BACKGROUND,
            images: Vec::new(),
            image_cell_size: None,
        }
    }
}

struct Span {
    row: u16,
    col: u16,
    width: u16,
    style: Style,
    text: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Style {
    fg: u32,
    bg: u32,
    underline_color: Option<u32>,
    bold: bool,
    italic: bool,
    underline: CellUnderlineStyle,
    strikethrough: bool,
    overline: bool,
}

impl Default for Style {
    fn default() -> Self {
        Self {
            fg: FOREGROUND,
            bg: BACKGROUND,
            underline_color: None,
            bold: false,
            italic: false,
            underline: CellUnderlineStyle::None,
            strikethrough: false,
            overline: false,
        }
    }
}

impl Style {
    fn from_cell(cell: &Cell, colors: &PaintColors, frame_bg: u32) -> Self {
        let mut fg = color(cell.style.fg, colors.foreground, &colors.palette);
        let mut bg = color(cell.style.bg, colors.background, &colors.palette);
        if cell.style.inverse {
            std::mem::swap(&mut fg, &mut bg);
        }
        if cell.style.dim {
            fg = if !cell.style.inverse
                && cell.style.fg == Color::Default
                && cell.style.bg == Color::Default
            {
                colors.dim_foreground
            } else {
                dim_foreground(fg, bg)
            };
        }
        let mut underline_color = match cell.style.underline_color {
            Color::Default => None,
            other => Some(color(other, fg, &colors.palette)),
        };
        if colors.dimmed {
            fg = dim_pane_color(fg, frame_bg);
            bg = if bg == colors.background {
                frame_bg
            } else {
                dim_pane_color(bg, frame_bg)
            };
            underline_color = underline_color.map(|color| dim_pane_color(color, frame_bg));
        }
        Self {
            fg,
            bg,
            underline_color,
            bold: cell.style.bold,
            italic: cell.style.italic,
            underline: cell.style.underline,
            strikethrough: cell.style.strikethrough,
            overline: cell.style.overline,
        }
    }
}

fn dim_foreground(fg: u32, bg: u32) -> u32 {
    let [_, fr, fg, fb] = fg.to_be_bytes();
    let [_, br, bg, bb] = bg.to_be_bytes();
    u32::from_be_bytes([0, fr.midpoint(br), fg.midpoint(bg), fb.midpoint(bb)])
}

fn blend_rgb(color: u32, target: u32, numerator: u32) -> u32 {
    let keep = 256 - numerator;
    let [_, r1, g1, b1] = color.to_be_bytes();
    let [_, r2, g2, b2] = target.to_be_bytes();
    let mix = |a: u8, b: u8| ((u32::from(a) * keep + u32::from(b) * numerator + 128) >> 8) as u8;
    u32::from_be_bytes([0, mix(r1, r2), mix(g1, g2), mix(b1, b2)])
}

/// Subtle 12.5% darkening toward black so inactive split panes sit slightly recessed.
pub fn dim_pane_background(bg: u32) -> u32 {
    blend_rgb(bg, 0x000000, 32)
}

/// Pull inactive split pane foreground and cell colors ~30% toward the dimmed background.
fn dim_pane_color(color: u32, dimmed_bg: u32) -> u32 {
    blend_rgb(color, dimmed_bg, 77)
}

impl Frame {
    #[cfg(test)]
    pub fn new(screen: &Screen, grid: Grid) -> Self {
        Self::selected(screen, grid, None)
    }

    #[cfg(test)]
    pub fn selected(screen: &Screen, grid: Grid, selection: Option<&Range<(u16, u16)>>) -> Self {
        Self::with_colors(screen, grid, selection, PaintColors::default())
    }

    pub fn with_colors(
        screen: &Screen,
        grid: Grid,
        selection: Option<&Range<(u16, u16)>>,
        mut colors: PaintColors,
    ) -> Self {
        if screen.reverse_video {
            std::mem::swap(&mut colors.foreground, &mut colors.background);
        }
        let frame_bg = if colors.dimmed {
            dim_pane_background(colors.background)
        } else {
            colors.background
        };
        let (rows, cols) = screen.size();
        let mut spans: Vec<Span> = Vec::new();
        for row in 0..rows.get().min(grid.rows.get()) {
            for col in 0..cols.get().min(grid.cols.get()) {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                let mut style = Style::from_cell(cell, &colors, frame_bg);
                if selection.is_some_and(|selection| selection.contains(&(row, col))) {
                    style.bg = 0x2e3642;
                    if style.fg == style.bg {
                        style.fg = colors.foreground;
                    }
                }
                if !cell.has_contents() && style.bg == frame_bg {
                    continue;
                }
                let text = if cell.has_contents() {
                    cell.contents()
                } else {
                    " "
                };
                if text.len() == 1
                    && let Some(previous) = spans.last_mut()
                    && previous.row == row
                    && previous.col + previous.width == col
                    && previous.style == style
                    && previous.text.is_ascii()
                {
                    previous.text.push_str(text);
                    previous.width += 1;
                } else {
                    spans.push(Span {
                        row,
                        col,
                        width: if cell.is_wide() { 2 } else { 1 },
                        style,
                        text: text.to_owned(),
                    });
                }
            }
        }
        let (row, col) = screen.cursor_position();
        let cursor_color = screen
            .cursor
            .color
            .map(|(r, g, b)| u32::from_be_bytes([0, r, g, b]))
            .or(colors.cursor)
            .unwrap_or(colors.foreground);
        let cursor_col = col.min(grid.cols.get() - 1);
        let cursor_width = screen
            .cell(row, cursor_col)
            .filter(|cell| cell.is_wide() && cursor_col + 1 < grid.cols.get())
            .map_or(1, |_| 2);
        let cursor = (selection.is_none() && !screen.hide_cursor() && row < grid.rows.get())
            .then_some(PaintCursor {
                row,
                col: cursor_col,
                width: cursor_width,
                shape: screen.cursor.shape,
                color: cursor_color,
            });
        let ime_cursor = (row < grid.rows.get()).then_some((row, cursor_col));
        Self {
            spans,
            cursor,
            ime_cursor,
            background: frame_bg,
            images: Vec::new(),
            image_cell_size: None,
        }
    }

    pub fn paint(
        self,
        bounds: Bounds<Pixels>,
        metrics: Metrics,
        marked: Option<&str>,
        family: &SharedString,
        window: &mut Window,
        cx: &mut App,
    ) {
        // ShapedLine::paint creates a scene layer per span. A terminal can have
        // thousands of one-cell spans; inserting each into GPUI's bounds tree
        // is costly on the UI thread. Batch backgrounds and glyphs in separate layers.
        paint_image_layer(
            bounds,
            metrics,
            &self.images,
            self.image_cell_size,
            corvid_protocol::wire::ImageLayer::BelowBackground,
            window,
        );
        window.paint_layer(|window| {
            for span in &self.spans {
                let cell = metrics.cell(bounds.origin, span.row, span.col, span.width);
                if span.style.bg != self.background {
                    window.paint_quad(fill(
                        graphic::snap(cell, window.scale_factor()),
                        rgb(span.style.bg),
                    ));
                }
            }
        });
        paint_image_layer(
            bounds,
            metrics,
            &self.images,
            self.image_cell_size,
            corvid_protocol::wire::ImageLayer::BelowText,
            window,
        );
        window.paint_layer(|window| {
            for span in self.spans {
                let cell = metrics.cell(bounds.origin, span.row, span.col, span.width);
                if graphic::paint(&span.text, cell, rgb(span.style.fg), window) {
                    if !span.style.underline.is_none() {
                        let ul_color = span.style.underline_color.unwrap_or(span.style.fg);
                        window.paint_quad(fill(
                            Bounds::new(
                                cell.origin + point(px(0.), metrics.row - px(2.)),
                                size(cell.size.width, px(1.)),
                            ),
                            rgb(ul_color),
                        ));
                    }
                    if span.style.strikethrough {
                        window.paint_quad(fill(
                            Bounds::new(
                                cell.origin + point(px(0.), metrics.row * 0.5),
                                size(cell.size.width, px(1.)),
                            ),
                            rgb(span.style.fg),
                        ));
                    }
                    if span.style.overline {
                        window.paint_quad(fill(
                            Bounds::new(cell.origin, size(cell.size.width, px(1.))),
                            rgb(span.style.fg),
                        ));
                    }
                } else {
                    paint_text(span.text, span.style, cell, family, metrics, window);
                }
            }
        });
        if let Some(marked) = marked {
            if marked.is_empty() {
                if let Some(cursor) = self.cursor {
                    let cell = metrics.cell(bounds.origin, cursor.row, cursor.col, cursor.width);
                    paint_cursor(cell, cursor, window);
                }
            } else if let Some((row, col)) = self.ime_cursor {
                let cell = metrics.cell(bounds.origin, row, col, 1);
                let style = Style {
                    fg: 0xededf0,
                    bg: 0x252529,
                    underline: CellUnderlineStyle::Single,
                    ..Style::default()
                };
                let marked = window.text_system().shape_line(
                    marked.to_owned().into(),
                    metrics.font_size,
                    &[text_run(marked.len(), style, family)],
                    None,
                );
                window.paint_quad(fill(
                    Bounds {
                        origin: cell.origin,
                        size: size(marked.width, metrics.row),
                    },
                    rgb(style.bg),
                ));
                let marked_baseline = centered_baseline(metrics.row, marked.ascent, marked.descent);
                let origin = cell.origin + point(px(0.), metrics.baseline - marked_baseline);
                let _ = marked.paint(origin, metrics.row, gpui::TextAlign::Left, None, window, cx);
            }
        }
        paint_image_layer(
            bounds,
            metrics,
            &self.images,
            self.image_cell_size,
            corvid_protocol::wire::ImageLayer::AboveText,
            window,
        );
    }
}

fn paint_cursor(cell: Bounds<Pixels>, cursor: PaintCursor, window: &mut Window) {
    let snapped = graphic::snap(cell, window.scale_factor());
    match cursor.shape {
        CursorShape::Bar => {
            window.paint_quad(fill(
                Bounds::new(snapped.origin, size(px(2.), snapped.size.height)),
                rgb(cursor.color),
            ));
        }
        CursorShape::Underline => {
            window.paint_quad(fill(
                Bounds::new(
                    snapped.origin + point(px(0.), snapped.size.height - px(2.)),
                    size(snapped.size.width, px(2.)),
                ),
                rgb(cursor.color),
            ));
        }
        CursorShape::BlockHollow => {
            window.paint_quad(gpui::outline(
                snapped,
                rgb(cursor.color),
                gpui::BorderStyle::Solid,
            ));
        }
        CursorShape::Block => {
            window.paint_quad(fill(snapped, gpui::rgba((cursor.color << 8) | 0x55)));
        }
    }
}

fn paint_image_layer(
    bounds: Bounds<Pixels>,
    metrics: Metrics,
    images: &[(
        corvid_protocol::wire::TerminalImagePlacement,
        std::sync::Arc<gpui::RenderImage>,
    )],
    cell_size_override: Option<(u32, u32)>,
    layer: corvid_protocol::wire::ImageLayer,
    window: &mut Window,
) {
    let mut layer_items: Vec<_> = images
        .iter()
        .filter(|(placement, _)| placement.layer() == layer)
        .collect();
    if layer_items.is_empty() {
        return;
    }
    layer_items.sort_by_key(|(placement, _)| placement.z);
    let scale_factor = window.scale_factor();
    window.paint_layer(|window| {
        for (placement, image) in layer_items {
            let dest = image_dest_bounds(
                bounds.origin,
                metrics,
                scale_factor,
                cell_size_override,
                placement,
            );
            let Some((clip, image_bounds)) =
                image_paint_bounds(bounds, dest, image.size(0), placement)
            else {
                continue;
            };
            let _ = window.paint_image(
                clip,
                image_bounds,
                gpui::Corners::default(),
                image.clone(),
                0,
                false,
            );
        }
    });
}

fn image_dest_bounds(
    pane_origin: Point<Pixels>,
    metrics: Metrics,
    scale_factor: f32,
    cell_size_override: Option<(u32, u32)>,
    placement: &corvid_protocol::wire::TerminalImagePlacement,
) -> Bounds<Pixels> {
    let cell_w = cell_size_override
        .and_then(|(w, _)| (w > 0).then_some(w as f32))
        .unwrap_or_else(|| {
            (f32::from(metrics.column) * metrics.scale_factor)
                .round()
                .max(1.0)
        });
    let cell_h = cell_size_override
        .and_then(|(_, h)| (h > 0).then_some(h as f32))
        .unwrap_or_else(|| {
            (f32::from(metrics.row) * metrics.scale_factor)
                .round()
                .max(1.0)
        });
    let scale_x = f32::from(metrics.column) / cell_w;
    let scale_y = f32::from(metrics.row) / cell_h;
    let x = pane_origin.x
        + metrics.column * (placement.viewport_col as f32)
        + px(placement.cell_offset_x as f32 * scale_x);
    let y = pane_origin.y
        + metrics.row * (placement.viewport_row as f32)
        + px(placement.cell_offset_y as f32 * scale_y);
    let w = if placement.pixel_width > 0 {
        px(placement.pixel_width as f32 * scale_x)
    } else {
        metrics.column * (placement.grid_cols.max(1) as f32)
    };
    let h = if placement.pixel_height > 0 {
        px(placement.pixel_height as f32 * scale_y)
    } else {
        metrics.row * (placement.grid_rows.max(1) as f32)
    };
    graphic::snap(Bounds::new(point(x, y), size(w, h)), scale_factor)
}

fn image_paint_bounds(
    pane_bounds: Bounds<Pixels>,
    dest: Bounds<Pixels>,
    image_size: gpui::Size<gpui::DevicePixels>,
    placement: &corvid_protocol::wire::TerminalImagePlacement,
) -> Option<(Bounds<Pixels>, Bounds<Pixels>)> {
    let clip = pane_bounds.intersect(&dest);
    if clip.size.width <= px(0.)
        || clip.size.height <= px(0.)
        || dest.size.width <= px(0.)
        || dest.size.height <= px(0.)
    {
        return None;
    }
    let img_w = image_size.width.0 as f32;
    let img_h = image_size.height.0 as f32;
    if img_w <= 0.0 || img_h <= 0.0 {
        return None;
    }
    if placement.source_width > 0
        && placement.source_height > 0
        && (placement.source_x > 0
            || placement.source_y > 0
            || placement.source_width as f32 != img_w
            || placement.source_height as f32 != img_h)
    {
        let src_x = (placement.source_x as f32).min(img_w);
        let src_y = (placement.source_y as f32).min(img_h);
        let src_w = (placement.source_width as f32).min((img_w - src_x).max(0.0));
        let src_h = (placement.source_height as f32).min((img_h - src_y).max(0.0));
        if src_w <= 0.0 || src_h <= 0.0 {
            return None;
        }
        let scale_x = f32::from(dest.size.width) / src_w;
        let scale_y = f32::from(dest.size.height) / src_h;
        let image_bounds = Bounds::new(
            point(
                dest.origin.x - px(src_x * scale_x),
                dest.origin.y - px(src_y * scale_y),
            ),
            size(px(img_w * scale_x), px(img_h * scale_y)),
        );
        Some((clip, image_bounds))
    } else {
        Some((clip, dest))
    }
}

pub fn link_underline(
    bounds: Bounds<Pixels>,
    metrics: Metrics,
    spans: &[Range<(u16, u16)>],
    window: &mut Window,
) {
    window.paint_layer(|window| {
        for range in spans {
            for row in range.start.0..=range.end.0 {
                let start = if row == range.start.0 {
                    range.start.1
                } else {
                    0
                };
                let end = range.end.1;
                if end <= start {
                    continue;
                }
                let line = metrics.cell(bounds.origin, row, start, end - start);
                let mut path = PathBuilder::stroke(px(1.25)).dash_array(&[px(1.5), px(2.)]);
                let origin = line.origin + point(px(0.), metrics.row - px(2.));
                path.move_to(origin);
                path.line_to(origin + point(line.size.width, px(0.)));
                if let Ok(path) = path.build() {
                    window.paint_path(path, rgb(0x93b8e8));
                }
            }
        }
    });
}

fn centered_baseline(row: Pixels, ascent: Pixels, descent: Pixels) -> Pixels {
    (row - ascent - descent) / 2. + ascent
}

fn paint_text(
    text: String,
    style: Style,
    cell: Bounds<Pixels>,
    family: &SharedString,
    metrics: Metrics,
    window: &mut Window,
) {
    if text.trim().is_empty() {
        if style.underline.is_none() && !style.strikethrough && !style.overline {
            return;
        }
        let baseline = cell.origin + point(px(0.), metrics.baseline);
        let ul_color = style.underline_color.unwrap_or(style.fg);
        if !style.underline.is_none() {
            window.paint_underline(
                baseline + point(px(0.), metrics.underline_offset),
                cell.size.width,
                &UnderlineStyle {
                    thickness: px(1.),
                    color: Some(rgb(ul_color).into()),
                    wavy: style.underline == CellUnderlineStyle::Curly,
                },
            );
            if style.underline == CellUnderlineStyle::Double {
                window.paint_underline(
                    baseline + point(px(0.), metrics.underline_offset - px(2.)),
                    cell.size.width,
                    &UnderlineStyle {
                        thickness: px(1.),
                        color: Some(rgb(ul_color).into()),
                        wavy: false,
                    },
                );
            }
        }
        if style.strikethrough {
            window.paint_quad(fill(
                Bounds::new(
                    cell.origin + point(px(0.), metrics.row * 0.5),
                    size(cell.size.width, px(1.)),
                ),
                rgb(style.fg),
            ));
        }
        if style.overline {
            window.paint_quad(fill(
                Bounds::new(cell.origin, size(cell.size.width, px(1.))),
                rgb(style.fg),
            ));
        }
        return;
    }
    let run = text_run(text.len(), style, family);
    let line = window
        .text_system()
        .shape_line(text.into(), metrics.font_size, &[run], None);
    // Text with different fallback faces still shares the row's baseline.
    let baseline = cell.origin + point(px(0.), metrics.baseline);
    for run in &line.runs {
        for glyph in &run.glyphs {
            let position = baseline + point(glyph.position.x, px(0.));
            if glyph.is_emoji {
                let _ = window.paint_emoji(position, run.font_id, glyph.id, metrics.font_size);
            } else {
                let _ = window.paint_glyph(
                    position,
                    run.font_id,
                    glyph.id,
                    metrics.font_size,
                    rgb(style.fg).into(),
                );
            }
        }
    }
    let ul_color = style.underline_color.unwrap_or(style.fg);
    if !style.underline.is_none() {
        let first_x = line
            .runs
            .iter()
            .flat_map(|run| &run.glyphs)
            .next()
            .map_or(px(0.), |glyph| glyph.position.x);
        window.paint_underline(
            baseline + point(first_x, metrics.underline_offset),
            line.width,
            &UnderlineStyle {
                thickness: px(1.),
                color: Some(rgb(ul_color).into()),
                wavy: style.underline == CellUnderlineStyle::Curly,
            },
        );
        if style.underline == CellUnderlineStyle::Double {
            window.paint_underline(
                baseline + point(first_x, metrics.underline_offset - px(2.)),
                line.width,
                &UnderlineStyle {
                    thickness: px(1.),
                    color: Some(rgb(ul_color).into()),
                    wavy: false,
                },
            );
        }
    }
    if style.strikethrough {
        window.paint_quad(fill(
            Bounds::new(
                cell.origin + point(px(0.), metrics.row * 0.5),
                size(line.width, px(1.)),
            ),
            rgb(style.fg),
        ));
    }
    if style.overline {
        window.paint_quad(fill(
            Bounds::new(cell.origin, size(line.width, px(1.))),
            rgb(style.fg),
        ));
    }
}

fn text_run(len: usize, style: Style, family: &SharedString) -> TextRun {
    let mut font = crate::config::desktop_font::with_symbols(family.clone());
    if style.bold {
        font.weight = FontWeight::BOLD;
    }
    if style.italic {
        font.style = FontStyle::Italic;
    }
    TextRun {
        len,
        font,
        color: rgb(style.fg).into(),
        background_color: None,
        underline: (!style.underline.is_none()).then_some(UnderlineStyle {
            thickness: px(1.),
            color: style.underline_color.map(|c| rgb(c).into()),
            wavy: style.underline == CellUnderlineStyle::Curly,
        }),
        strikethrough: None,
    }
}

fn color(color: Color, default: u32, palette: &[u32; 256]) -> u32 {
    match color {
        Color::Default => default,
        Color::Rgb(r, g, b) => u32::from_be_bytes([0, r, g, b]),
        Color::Indexed(index) => palette[usize::from(index)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_the_row_baseline_and_underline_from_the_reference_font() {
        let metrics = Metrics::from_reference(px(9.), px(12.), px(3.), px(17.));

        assert_eq!(metrics.row, px(17.));
        assert_eq!(metrics.baseline, px(13.));
        assert_eq!(metrics.underline_offset, px(3.) * 0.618);
    }

    #[test]
    fn dims_text_against_the_displayed_background_until_intensity_resets() {
        let grid = Grid::new(1, 6);
        let mut parser = corvid_protocol::ansi_screen::Decoder::new(grid.rows, grid.cols);
        parser.process(b"\x1b[2mA\x1b[38;2;240;200;160;48;2;32;64;96mB\x1b[7mC\x1b[22mD");

        let frame = Frame::new(parser.screen(), grid);
        let colors: Vec<_> = frame
            .spans
            .iter()
            .map(|span| (span.text.as_str(), span.style.fg, span.style.bg))
            .collect();
        assert_eq!(
            colors,
            [
                ("A", DIM_FOREGROUND, BACKGROUND),
                ("B", 0x888480, 0x204060),
                ("C", 0x888480, 0xf0c8a0),
                ("D", 0x204060, 0xf0c8a0),
            ]
        );
    }

    fn test_placement(
        source_x: u32,
        source_y: u32,
        source_width: u32,
        source_height: u32,
    ) -> corvid_protocol::wire::TerminalImagePlacement {
        corvid_protocol::wire::TerminalImagePlacement {
            image_id: 1,
            image_generation: 1,
            layer: corvid_protocol::wire::ImageLayer::BelowText.into(),
            z: -1,
            viewport_col: 0,
            viewport_row: 0,
            grid_cols: 1,
            grid_rows: 1,
            cell_offset_x: 0,
            cell_offset_y: 0,
            pixel_width: 8,
            pixel_height: 16,
            source_x,
            source_y,
            source_width,
            source_height,
            placement_id: 1,
        }
    }

    #[test]
    fn image_paint_bounds_computes_source_crop_and_pane_clip() {
        let pane = Bounds::new(point(px(10.), px(20.)), size(px(100.), px(80.)));
        let img = gpui::size(gpui::DevicePixels(256), gpui::DevicePixels(256));

        // Full image placement uses dest directly.
        let dest = Bounds::new(point(px(10.), px(20.)), size(px(64.), px(64.)));
        let (clip, image_bounds) =
            image_paint_bounds(pane, dest, img, &test_placement(0, 0, 256, 256)).unwrap();
        assert_eq!(clip, dest);
        assert_eq!(image_bounds, dest);

        // Cropped tile (source 16,32 8x16 -> dest 8x16 at (18, 52)):
        // virtual full image must sit at (18 - 16, 52 - 32) with size 256x256.
        let tile_dest = Bounds::new(point(px(18.), px(52.)), size(px(8.), px(16.)));
        let (clip, image_bounds) =
            image_paint_bounds(pane, tile_dest, img, &test_placement(16, 32, 8, 16)).unwrap();
        assert_eq!(clip, tile_dest);
        assert_eq!(
            image_bounds,
            Bounds::new(point(px(2.), px(20.)), size(px(256.), px(256.)))
        );

        // Partial edge tile (source 250,0 6x16 -> dest 6x16):
        let partial_dest = Bounds::new(point(px(90.), px(20.)), size(px(6.), px(16.)));
        let (clip, image_bounds) =
            image_paint_bounds(pane, partial_dest, img, &test_placement(250, 0, 6, 16)).unwrap();
        assert_eq!(clip, partial_dest);
        assert_eq!(
            image_bounds,
            Bounds::new(point(px(-160.), px(20.)), size(px(256.), px(256.)))
        );

        // Placement outside pane returns None.
        let outside = Bounds::new(point(px(200.), px(200.)), size(px(8.), px(16.)));
        assert!(image_paint_bounds(pane, outside, img, &test_placement(0, 0, 8, 16)).is_none());
    }

    #[test]
    fn image_dest_bounds_scales_fractional_cell_metrics_without_horizontal_seams() {
        let metrics = Metrics::from_reference(px(8.3), px(13.4), px(4.0), px(14.));
        assert_eq!(metrics.row, px(17.4));
        let origin = point(px(12.), px(24.));

        let mut top = test_placement(0, 0, 80, 12);
        top.grid_cols = 10;
        top.grid_rows = 1;
        top.cell_offset_y = 5;
        top.pixel_width = 80;
        top.pixel_height = 12;

        let mut middle = test_placement(0, 12, 80, 85);
        middle.viewport_row = 1;
        middle.grid_cols = 10;
        middle.grid_rows = 5;
        middle.pixel_width = 80;
        middle.pixel_height = 85;

        let mut bottom = test_placement(0, 97, 80, 12);
        bottom.viewport_row = 6;
        bottom.grid_cols = 10;
        bottom.grid_rows = 1;
        bottom.pixel_width = 80;
        bottom.pixel_height = 12;

        for scale in [1.0_f32, 1.5_f32] {
            let b0 = image_dest_bounds(origin, metrics, scale, None, &top);
            let b1 = image_dest_bounds(origin, metrics, scale, None, &middle);
            let b2 = image_dest_bounds(origin, metrics, scale, None, &bottom);
            assert_eq!(b0.bottom_right().y, b1.origin.y);
            assert_eq!(b1.bottom_right().y, b2.origin.y);
        }

        // 2x Retina: Metrics::grid reports 2x physical cell size (17x35),
        // and image_dest_bounds maps physical placement coordinates back to logical Pixels.
        let retina = metrics.with_scale_factor(2.0);
        let grid = retina.grid(Bounds::new(point(px(0.), px(0.)), size(px(83.), px(174.))));
        assert_eq!((grid.cell_width_px, grid.cell_height_px), (17, 35));
        let mut p_2x = test_placement(0, 0, 170, 350);
        p_2x.grid_cols = 10;
        p_2x.grid_rows = 10;
        p_2x.pixel_width = 170;
        p_2x.pixel_height = 350;
        let b_2x = image_dest_bounds(origin, retina, 2.0, None, &p_2x);
        assert!((f32::from(b_2x.size.height) - 174.0).abs() <= 0.5);

        // Observe mode override: writer cell size (8x16) differs from local cell size.
        let mut p_obs = test_placement(0, 0, 80, 16);
        p_obs.grid_cols = 10;
        p_obs.grid_rows = 1;
        p_obs.pixel_width = 80;
        p_obs.pixel_height = 16;
        let b_obs = image_dest_bounds(origin, metrics, 1.0, Some((8, 16)), &p_obs);
        assert_eq!(b_obs.size.height, px(17.));
    }

    #[test]
    fn frame_preserves_ime_cursor_when_terminal_hides_cursor() {
        let grid = Grid::new(10, 20);
        let mut decoder = corvid_protocol::ansi_screen::Decoder::new(grid.rows, grid.cols);
        decoder.process(b"abc\x1b[?25l");
        let frame = Frame::with_colors(
            decoder.screen(),
            grid,
            None,
            PaintColors::from_effective(BACKGROUND, FOREGROUND, None),
        );
        assert!(frame.cursor.is_none());
        assert_eq!(frame.ime_cursor, Some((0, 3)));
    }

    #[test]
    fn dimmed_pane_colors_darken_themes_and_pull_foreground_and_cell_backgrounds() {
        assert_eq!(dim_pane_background(0x1c1c20), 0x19191c);
        assert_eq!(dim_pane_background(0x141312), 0x121110);
        assert_eq!(dim_pane_background(0x0e1014), 0x0c0e12);

        let grid = Grid::new(1, 5);
        let mut decoder = corvid_protocol::ansi_screen::Decoder::new(grid.rows, grid.cols);
        decoder.process(b"A\x1b[48;2;96;52;20mB\x1b[0m");

        let active_colors = PaintColors::from_effective(BACKGROUND, FOREGROUND, None);
        let active = Frame::with_colors(decoder.screen(), grid, None, active_colors);
        assert_eq!(active.background, BACKGROUND);
        assert_eq!(active.spans.len(), 2);
        assert_eq!(active.spans[0].style.fg, FOREGROUND);
        assert_eq!(active.spans[0].style.bg, BACKGROUND);
        assert_eq!(active.spans[1].style.bg, 0x603414);

        let mut dimmed_colors = active_colors;
        dimmed_colors.dimmed = true;
        let dimmed = Frame::with_colors(decoder.screen(), grid, None, dimmed_colors);
        assert_eq!(dimmed.background, 0x19191c);
        // Trailing blank cell with default background is skipped cleanly against frame_bg.
        assert_eq!(dimmed.spans.len(), 2);
        assert_eq!(dimmed.spans[0].style.fg, 0x9c9c9f);
        assert_eq!(dimmed.spans[0].style.bg, 0x19191c);
        assert_eq!(dimmed.spans[1].style.bg, 0x4b2c16);
    }

    #[test]
    fn applies_extended_256_palette_overrides_without_clobbering_defaults() {
        let grid = Grid::new(1, 4);
        let mut parser = corvid_protocol::ansi_screen::Decoder::new(grid.rows, grid.cols);
        parser.process(b"\x1b[38;5;196;48;5;232mA\x1b[38;5;197;48;5;233mB");

        let effective = corvid_protocol::wire::TerminalColors {
            extended_palette: vec![
                corvid_protocol::wire::PaletteOverride {
                    index: 196,
                    rgb: 0x123456,
                },
                corvid_protocol::wire::PaletteOverride {
                    index: 232,
                    rgb: 0xabcdef,
                },
            ],
            ..Default::default()
        };
        let colors = PaintColors::from_effective(BACKGROUND, FOREGROUND, Some(&effective));
        let frame = Frame::with_colors(parser.screen(), grid, None, colors);
        let spans: Vec<_> = frame
            .spans
            .iter()
            .map(|span| (span.text.as_str(), span.style.fg, span.style.bg))
            .collect();
        assert_eq!(
            spans,
            [("A", 0x123456, 0xabcdef), ("B", 0xff005f, 0x121212)]
        );
    }
}
