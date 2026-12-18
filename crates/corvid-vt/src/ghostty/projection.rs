use std::sync::Arc;

use anyhow::Result;
use corvid_core::Viewport;
use corvid_ghostty_vt::render::{
    CellIterator, CursorVisualStyle, ImageIterator, ImageLayer, KittyPlacementKind, RenderState,
    RowIterator,
};
use corvid_ghostty_vt::screen::{Cell, CellContentTag, CellWide, GridRef};
use corvid_ghostty_vt::style::{Style, StyleColor, Underline};
use corvid_ghostty_vt::terminal::{Mode, Point, PointCoordinate, Terminal};
use corvid_protocol::TERMINAL_IMAGE_MAX_PLACEMENTS;
use corvid_protocol::ansi_screen::{
    Cell as FrameCell, Color, Cursor, CursorShape, Hyperlink, MAX_HYPERLINK_URI_BYTES, Screen,
    Style as FrameStyle, UnderlineStyle, Width, sanitize_hyperlink,
};
use corvid_protocol::wire::{ImageLayer as WireImageLayer, TerminalImagePlacement};

use super::super::is_bidi_control;
use super::MAX_CELL_CODEPOINTS;

const MAX_RAW_IMAGE_PLACEMENTS: usize = 8192;

pub(super) struct Projection {
    render: RenderState,
    rows: RowIterator,
    cells: CellIterator,
    images: ImageIterator,
    cached_image_generation: Option<u64>,
    cached_image_placements: Vec<TerminalImagePlacement>,
    screen: Screen,
}

impl Projection {
    pub(super) fn new(viewport: Viewport) -> Result<Self> {
        Ok(Self {
            render: RenderState::new()?,
            rows: RowIterator::new()?,
            cells: CellIterator::new()?,
            images: ImageIterator::new()?,
            cached_image_generation: None,
            cached_image_placements: Vec::new(),
            screen: Screen::new(viewport.rows, viewport.cols),
        })
    }

    pub(super) fn image_placements(
        &mut self,
        terminal: &Terminal,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Result<Vec<TerminalImagePlacement>> {
        let snapshot = self.render.update(terminal)?;
        let generation = snapshot.image_placements_generation()?;
        if self.cached_image_generation == Some(generation) {
            return Ok(self.cached_image_placements.clone());
        }
        let mut iter = self.images.update(&snapshot)?;
        let mut placements = Vec::new();
        while let Some(item) = iter.next() {
            if placements.len() >= MAX_RAW_IMAGE_PLACEMENTS {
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
        let placements = coalesce_image_placements(placements, cell_width_px, cell_height_px);
        self.cached_image_generation = Some(generation);
        self.cached_image_placements = placements.clone();
        Ok(placements)
    }

    pub(super) fn update(&mut self, terminal: &Terminal) -> Result<Screen> {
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
            let mut has_spacer_head = false;
            let mut cells = self.cells.update(row)?;
            let mut line: Vec<FrameCell> = Vec::with_capacity(columns);
            let mut last_link: Option<Arc<Hyperlink>> = None;
            while let Some(cell) = cells.next() {
                let col = line.len() as u16;
                let raw = cell.raw_cell()?;
                if wrapped && usize::from(col) + 1 == columns && raw.wide()? == CellWide::SpacerHead
                {
                    has_spacer_head = true;
                }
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
                if !invisible && codepoint != 0 && codepoint != 0x10EEEE {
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
            if wrapped {
                preserve_wrapped_trailing_spaces(&mut line, has_spacer_head);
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

pub(super) fn read_hyperlink(
    reference: &GridRef<'_>,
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
        Err(corvid_ghostty_vt::Error::OutOfSpace { required }) => {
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

pub(super) fn cell_style(cell: Cell, tag: CellContentTag, style: Style) -> Result<FrameStyle> {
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

fn preserve_wrapped_trailing_spaces(line: &mut [FrameCell], has_spacer_head: bool) {
    let trailing_end = if has_spacer_head {
        line.len().saturating_sub(1)
    } else {
        line.len()
    };
    let mut start = trailing_end;
    while start > 0 {
        let cell = &line[start - 1];
        if cell.has_contents() || cell.is_wide_continuation() {
            break;
        }
        start -= 1;
    }
    for cell in &mut line[start..trailing_end] {
        *cell = FrameCell::new(" ", cell.width, cell.style)
            .with_hyperlink(cell.hyperlink_arc().cloned());
    }
}

fn coalesce_image_placements(
    mut placements: Vec<TerminalImagePlacement>,
    cell_width_px: u32,
    cell_height_px: u32,
) -> Vec<TerminalImagePlacement> {
    if placements.len() <= 1 {
        return placements;
    }

    // Pass 1: merge horizontally adjacent tiles on the same row.
    placements.sort_by_key(|p| {
        (
            p.layer,
            p.z,
            p.image_id,
            p.image_generation,
            p.viewport_row,
            p.cell_offset_y,
            p.viewport_col,
            p.placement_id,
        )
    });
    let mut row_merged: Vec<TerminalImagePlacement> = Vec::with_capacity(placements.len());
    for next in placements {
        if let Some(prev) = row_merged.last_mut()
            && try_merge_horizontal(prev, &next, cell_width_px)
        {
            continue;
        }
        row_merged.push(next);
    }

    // Pass 2: merge vertically adjacent strips with identical horizontal spans.
    row_merged.sort_by_key(|p| {
        (
            p.layer,
            p.z,
            p.image_id,
            p.image_generation,
            p.viewport_col,
            p.cell_offset_x,
            p.viewport_row,
            p.placement_id,
        )
    });
    let mut rect_merged: Vec<TerminalImagePlacement> = Vec::with_capacity(row_merged.len());
    for next in row_merged {
        if let Some(prev) = rect_merged.last_mut()
            && try_merge_vertical(prev, &next, cell_height_px)
        {
            continue;
        }
        rect_merged.push(next);
    }

    rect_merged.sort_by_key(|p| {
        (
            p.layer,
            p.z,
            p.viewport_row,
            p.viewport_col,
            p.image_id,
            p.placement_id,
        )
    });
    rect_merged.truncate(TERMINAL_IMAGE_MAX_PLACEMENTS);
    rect_merged
}

fn same_image_plane(a: &TerminalImagePlacement, b: &TerminalImagePlacement) -> bool {
    a.image_id == b.image_id
        && a.image_generation == b.image_generation
        && a.layer == b.layer
        && a.z == b.z
        && a.source_width > 0
        && a.source_height > 0
        && b.source_width > 0
        && b.source_height > 0
}

fn axis_pixels_match(
    prev_offset_px: u32,
    prev_px: u32,
    next_px: u32,
    prev_cells: u32,
    cell_px: u32,
    prev_src: u32,
    next_src: u32,
) -> bool {
    if prev_px == 0 && next_px == 0 {
        return prev_offset_px == 0;
    }
    if prev_px == 0 || next_px == 0 {
        return false;
    }
    if cell_px > 0 {
        let prev_end_px = prev_offset_px.saturating_add(prev_px);
        let target_end_px = prev_cells.saturating_mul(cell_px);
        let aligned = prev_end_px == target_end_px
            || (prev_offset_px > 0 && prev_end_px.abs_diff(target_end_px) <= 1);
        if !aligned {
            return false;
        }
    }
    let lhs = u64::from(prev_px).saturating_mul(u64::from(next_src));
    let rhs = u64::from(next_px).saturating_mul(u64::from(prev_src));
    let tolerance = u64::from(prev_px)
        .saturating_add(u64::from(next_px))
        .saturating_add(u64::from(prev_src))
        .saturating_add(u64::from(next_src));
    lhs.abs_diff(rhs) <= tolerance
}

fn try_merge_horizontal(
    prev: &mut TerminalImagePlacement,
    next: &TerminalImagePlacement,
    cell_width_px: u32,
) -> bool {
    let Ok(prev_cols) = i32::try_from(prev.grid_cols) else {
        return false;
    };
    let Some(prev_src_end) = prev.source_x.checked_add(prev.source_width) else {
        return false;
    };
    let Some(next_src_end) = next.source_x.checked_add(next.source_width) else {
        return false;
    };
    if !same_image_plane(prev, next)
        || prev.viewport_row != next.viewport_row
        || prev.grid_rows != next.grid_rows
        || prev.cell_offset_y != next.cell_offset_y
        || next.cell_offset_x != 0
        || prev.viewport_col.checked_add(prev_cols) != Some(next.viewport_col)
        || prev.source_y != next.source_y
        || prev.source_height != next.source_height
        || prev.source_x > next.source_x
        || prev_src_end.abs_diff(next.source_x) > 1
        || next_src_end < prev_src_end
        || prev.pixel_height != next.pixel_height
        || !axis_pixels_match(
            prev.cell_offset_x,
            prev.pixel_width,
            next.pixel_width,
            prev.grid_cols,
            cell_width_px,
            prev.source_width,
            next.source_width,
        )
    {
        return false;
    }
    let Some(grid_cols) = prev.grid_cols.checked_add(next.grid_cols) else {
        return false;
    };
    let prev_span = if cell_width_px > 0 && prev.pixel_width > 0 {
        prev.grid_cols
            .saturating_mul(cell_width_px)
            .saturating_sub(prev.cell_offset_x)
    } else {
        prev.pixel_width
    };
    let Some(pixel_width) = prev_span.checked_add(next.pixel_width) else {
        return false;
    };
    let source_width = next_src_end - prev.source_x;
    prev.grid_cols = grid_cols;
    prev.pixel_width = pixel_width;
    prev.source_width = source_width;
    true
}

fn try_merge_vertical(
    prev: &mut TerminalImagePlacement,
    next: &TerminalImagePlacement,
    cell_height_px: u32,
) -> bool {
    let Ok(prev_rows) = i32::try_from(prev.grid_rows) else {
        return false;
    };
    let Some(prev_src_end) = prev.source_y.checked_add(prev.source_height) else {
        return false;
    };
    let Some(next_src_end) = next.source_y.checked_add(next.source_height) else {
        return false;
    };
    if !same_image_plane(prev, next)
        || prev.viewport_col != next.viewport_col
        || prev.grid_cols != next.grid_cols
        || prev.cell_offset_x != next.cell_offset_x
        || next.cell_offset_y != 0
        || prev.pixel_width != next.pixel_width
        || prev.source_x != next.source_x
        || prev.source_width != next.source_width
        || prev.viewport_row.checked_add(prev_rows) != Some(next.viewport_row)
        || prev.source_y > next.source_y
        || prev_src_end.abs_diff(next.source_y) > 1
        || next_src_end < prev_src_end
        || !axis_pixels_match(
            prev.cell_offset_y,
            prev.pixel_height,
            next.pixel_height,
            prev.grid_rows,
            cell_height_px,
            prev.source_height,
            next.source_height,
        )
    {
        return false;
    }
    let Some(grid_rows) = prev.grid_rows.checked_add(next.grid_rows) else {
        return false;
    };
    let prev_span = if cell_height_px > 0 && prev.pixel_height > 0 {
        prev.grid_rows
            .saturating_mul(cell_height_px)
            .saturating_sub(prev.cell_offset_y)
    } else {
        prev.pixel_height
    };
    let Some(pixel_height) = prev_span.checked_add(next.pixel_height) else {
        return false;
    };
    let source_height = next_src_end - prev.source_y;
    prev.grid_rows = grid_rows;
    prev.pixel_height = pixel_height;
    prev.source_height = source_height;
    true
}
