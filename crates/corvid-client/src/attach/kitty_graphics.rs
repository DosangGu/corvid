use std::collections::{HashMap, VecDeque};
use std::io::Write as _;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use corvid_protocol::TERMINAL_IMAGE_MAX_BYTES;
use corvid_protocol::wire::{TerminalImage, TerminalImagePlacement};

const MAX_IMAGES: usize = 64;
const MAX_CACHED_BYTES: usize = 64 * 1024 * 1024;
const MAX_PENDING: usize = 16;
const MAX_PENDING_BYTES: usize = 16 * 1024 * 1024;
const BASE64_CHUNK_BYTES: usize = 4096;

struct PendingImageChunks {
    total_bytes: usize,
    received: Vec<std::ops::Range<usize>>,
    data: Vec<u8>,
}

impl PendingImageChunks {
    fn record_range(&mut self, start: usize, end: usize) {
        self.received.push(start..end);
        self.received.sort_by_key(|range| (range.start, range.end));
        let mut merged: Vec<std::ops::Range<usize>> = Vec::with_capacity(self.received.len());
        for range in self.received.drain(..) {
            if let Some(last) = merged.last_mut()
                && range.start <= last.end
            {
                last.end = last.end.max(range.end);
            } else {
                merged.push(range);
            }
        }
        self.received = merged;
    }

    fn is_complete(&self) -> bool {
        self.received.len() == 1 && self.received[0] == (0..self.total_bytes)
    }
}

struct CachedImage {
    key: (String, u32, u64),
    outer_id: u32,
    png_bytes: Vec<u8>,
    uploaded: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DisplayedPlacement {
    outer_id: u32,
    placement_id: u32,
    placement: TerminalImagePlacement,
}

/// Manages Kitty Graphics image caching, chunk reassembly, and outer-TTY
/// escape sequence emission for `corvid-client`.
pub(crate) struct TuiKittyGraphics {
    entries: VecDeque<CachedImage>,
    pending: VecDeque<((String, u32, u64), PendingImageChunks)>,
    pending_deletes: Vec<u32>,
    next_outer_id: u32,
    current_pane: String,
    cell_size: (u32, u32),
    desired_placements: Vec<TerminalImagePlacement>,
    displayed: Vec<DisplayedPlacement>,
}

impl Default for TuiKittyGraphics {
    fn default() -> Self {
        Self {
            entries: VecDeque::new(),
            pending: VecDeque::new(),
            pending_deletes: Vec::new(),
            next_outer_id: 1,
            current_pane: String::new(),
            cell_size: (0, 0),
            desired_placements: Vec::new(),
            displayed: Vec::new(),
        }
    }
}

impl TuiKittyGraphics {
    pub(crate) fn set_cell_size(&mut self, cell_width_px: u32, cell_height_px: u32) {
        self.cell_size = (cell_width_px, cell_height_px);
    }
    pub(crate) fn ingest_image(
        &mut self,
        chunk: TerminalImage,
        emit_upload: bool,
    ) -> Option<Vec<u8>> {
        let key = (
            chunk.pane_id.clone(),
            chunk.image_id,
            chunk.image_generation,
        );
        if !self.ingest_chunk(chunk) {
            return None;
        }
        if !emit_upload || key.0 != self.current_pane {
            return None;
        }
        let needs_emit = self.desired_placements.iter().any(|p| {
            p.image_id == key.1
                && p.image_generation == key.2
                && !self.displayed.iter().any(|d| d.placement == *p)
        });
        if !needs_emit {
            return None;
        }
        let pane = self.current_pane.clone();
        let desired = self.desired_placements.clone();
        Some(self.render_frame(&[], &pane, &desired, false))
    }

    pub(crate) fn render_frame(
        &mut self,
        ansi: &[u8],
        pane_id: &str,
        placements: &[TerminalImagePlacement],
        full_redraw: bool,
    ) -> Vec<u8> {
        self.current_pane = pane_id.to_owned();
        self.desired_placements = placements.to_vec();
        let (cell_w, cell_h) = self.cell_size;
        let normalized: Vec<TerminalImagePlacement> = placements
            .iter()
            .filter_map(|p| clip_and_normalize_placement(p, cell_w, cell_h))
            .collect();

        let mut out = Vec::with_capacity(ansi.len() + 256);
        out.extend_from_slice(b"\x1b[?2026h");

        if full_redraw {
            if !self.displayed.is_empty() {
                out.extend_from_slice(b"\x1b_Ga=d,d=a,q=2\x1b\\");
                self.displayed.clear();
            }
        } else {
            self.emit_stale_deletes(&mut out, pane_id, &normalized);
        }

        for outer_id in self.pending_deletes.drain(..) {
            let _ = write!(out, "\x1b_Ga=d,d=I,i={outer_id},q=2\x1b\\");
        }

        out.extend_from_slice(ansi);

        let placement_ids = assign_outer_placement_ids(&normalized);
        let mut next_displayed = Vec::with_capacity(normalized.len());
        for (placement, pid) in normalized.iter().zip(placement_ids) {
            let Some((outer_id, uploaded)) =
                self.touch_image(pane_id, placement.image_id, placement.image_generation)
            else {
                continue;
            };
            if !uploaded {
                self.emit_transmit(&mut out, outer_id);
            }
            let already_displayed = !full_redraw
                && self.displayed.iter().any(|d| {
                    d.outer_id == outer_id && d.placement_id == pid && d.placement == *placement
                });
            if !already_displayed {
                emit_placement(&mut out, outer_id, pid, placement, cell_w, cell_h);
            }
            next_displayed.push(DisplayedPlacement {
                outer_id,
                placement_id: pid,
                placement: *placement,
            });
        }
        self.displayed = next_displayed;

        out.extend_from_slice(b"\x1b[?2026l");
        out
    }

    pub(crate) fn clear_all(&mut self) -> &'static [u8] {
        self.desired_placements.clear();
        if self.displayed.is_empty() {
            return b"";
        }
        self.displayed.clear();
        b"\x1b_Ga=d,d=a,q=2\x1b\\"
    }

    fn emit_stale_deletes(
        &mut self,
        out: &mut Vec<u8>,
        pane_id: &str,
        placements: &[TerminalImagePlacement],
    ) {
        let placement_ids = assign_outer_placement_ids(placements);
        let mut kept = Vec::with_capacity(self.displayed.len());
        let displayed = std::mem::take(&mut self.displayed);
        for d in displayed {
            let still_present = placements.iter().zip(&placement_ids).any(|(p, &pid)| {
                self.lookup_outer_id(pane_id, p.image_id, p.image_generation) == Some(d.outer_id)
                    && pid == d.placement_id
                    && *p == d.placement
            });
            if still_present {
                kept.push(d);
            } else {
                let _ = write!(
                    out,
                    "\x1b_Ga=d,d=i,i={},p={},q=2\x1b\\",
                    d.outer_id, d.placement_id
                );
            }
        }
        self.displayed = kept;
    }

    fn lookup_outer_id(&self, pane_id: &str, image_id: u32, generation: u64) -> Option<u32> {
        self.entries
            .iter()
            .find(|e| e.key.0 == pane_id && e.key.1 == image_id && e.key.2 == generation)
            .map(|e| e.outer_id)
    }

    fn touch_image(
        &mut self,
        pane_id: &str,
        image_id: u32,
        generation: u64,
    ) -> Option<(u32, bool)> {
        let index = self
            .entries
            .iter()
            .rposition(|e| e.key.0 == pane_id && e.key.1 == image_id && e.key.2 == generation)?;
        if index + 1 < self.entries.len()
            && let Some(entry) = self.entries.remove(index)
        {
            self.entries.push_back(entry);
        }
        let back = self.entries.back()?;
        Some((back.outer_id, back.uploaded))
    }

    fn emit_transmit(&mut self, out: &mut Vec<u8>, outer_id: u32) {
        let Some(entry) = self.entries.iter_mut().find(|e| e.outer_id == outer_id) else {
            return;
        };
        let encoded = STANDARD.encode(&entry.png_bytes);
        let bytes = encoded.as_bytes();
        let total = bytes.len();
        let mut offset = 0;
        let mut first = true;
        while offset < total || first {
            let end = (offset + BASE64_CHUNK_BYTES).min(total);
            let more = u8::from(end < total);
            if first {
                let _ = write!(out, "\x1b_Ga=t,f=100,i={outer_id},q=2,m={more};");
                first = false;
            } else {
                let _ = write!(out, "\x1b_Gm={more};");
            }
            out.extend_from_slice(&bytes[offset..end]);
            out.extend_from_slice(b"\x1b\\");
            offset = end;
            if total == 0 {
                break;
            }
        }
        entry.uploaded = true;
    }

    fn total_cached_bytes(&self) -> usize {
        self.entries.iter().fold(0usize, |acc, entry| {
            acc.saturating_add(entry.png_bytes.len())
        })
    }

    fn pending_bytes(&self) -> usize {
        self.pending.iter().fold(0usize, |acc, (_, entry)| {
            acc.saturating_add(entry.data.len())
        })
    }

    fn ingest_chunk(&mut self, chunk: TerminalImage) -> bool {
        let total = chunk.total_bytes as usize;
        let offset = chunk.offset as usize;
        let chunk_len = chunk.png_chunk.len();
        if total == 0
            || chunk_len == 0
            || total > TERMINAL_IMAGE_MAX_BYTES
            || offset.saturating_add(chunk_len) > total
        {
            return false;
        }
        if offset == 0 && chunk_len == total {
            return self.insert_png(
                &chunk.pane_id,
                chunk.image_id,
                chunk.image_generation,
                chunk.png_chunk,
            );
        }
        let key = (chunk.pane_id, chunk.image_id, chunk.image_generation);
        let mut entry = if offset == 0 {
            self.pending.retain(|(existing, _)| existing != &key);
            PendingImageChunks {
                total_bytes: total,
                received: Vec::new(),
                data: Vec::new(),
            }
        } else if let Some(pos) = self
            .pending
            .iter()
            .position(|(existing, _)| existing == &key)
        {
            let (_, existing) = self.pending.remove(pos).unwrap();
            if existing.total_bytes != total {
                return false;
            }
            existing
        } else {
            PendingImageChunks {
                total_bytes: total,
                received: Vec::new(),
                data: Vec::new(),
            }
        };
        let end = offset + chunk_len;
        let new_len = entry.data.len().max(end);
        if new_len > MAX_PENDING_BYTES {
            return false;
        }
        while !self.pending.is_empty()
            && (self.pending.len() >= MAX_PENDING
                || self.pending_bytes().saturating_add(new_len) > MAX_PENDING_BYTES)
        {
            self.pending.pop_front();
        }
        if new_len > entry.data.len() {
            entry.data.resize(new_len, 0);
        }
        entry.data[offset..end].copy_from_slice(&chunk.png_chunk);
        entry.record_range(offset, end);
        if entry.is_complete() {
            return self.insert_png(&key.0, key.1, key.2, entry.data);
        }
        self.pending.push_back((key, entry));
        false
    }

    fn insert_png(
        &mut self,
        pane_id: &str,
        image_id: u32,
        generation: u64,
        png_bytes: Vec<u8>,
    ) -> bool {
        if png_bytes.is_empty() || png_bytes.len() > TERMINAL_IMAGE_MAX_BYTES {
            return false;
        }
        if self.touch_image(pane_id, image_id, generation).is_some() {
            return false;
        }
        let outer_id = self.next_outer_id;
        self.next_outer_id = self.next_outer_id.wrapping_add(1).max(1);
        let key = (pane_id.to_owned(), image_id, generation);
        self.entries.retain(|existing| existing.key != key);
        self.entries.push_back(CachedImage {
            key,
            outer_id,
            png_bytes,
            uploaded: false,
        });
        while self.entries.len() > MAX_IMAGES
            || (self.entries.len() > 1 && self.total_cached_bytes() > MAX_CACHED_BYTES)
        {
            if let Some(evicted) = self.entries.pop_front()
                && evicted.uploaded
            {
                self.pending_deletes.push(evicted.outer_id);
            }
        }
        true
    }
}

fn assign_outer_placement_ids(placements: &[TerminalImagePlacement]) -> Vec<u32> {
    let mut used: HashMap<(u32, u64), Vec<u32>> = HashMap::new();
    let mut ids = Vec::with_capacity(placements.len());
    for placement in placements {
        let key = (placement.image_id, placement.image_generation);
        let seen = used.entry(key).or_default();
        let pid = if placement.placement_id > 0 && !seen.contains(&placement.placement_id) {
            placement.placement_id
        } else {
            (1..=u32::MAX)
                .find(|candidate| !seen.contains(candidate))
                .unwrap_or(u32::MAX)
        };
        seen.push(pid);
        ids.push(pid);
    }
    ids
}

fn scale_round(value: u32, numer: u32, denom: u32) -> u32 {
    if denom == 0 {
        return 0;
    }
    ((u64::from(value) * u64::from(numer) + u64::from(denom) / 2) / u64::from(denom)) as u32
}

fn clip_and_normalize_placement(
    placement: &TerminalImagePlacement,
    cell_width_px: u32,
    cell_height_px: u32,
) -> Option<TerminalImagePlacement> {
    let mut p = *placement;
    if p.viewport_col < 0 {
        let trim_cols = p.viewport_col.unsigned_abs();
        if trim_cols >= p.grid_cols {
            return None;
        }
        if p.pixel_width > 0 && cell_width_px > 0 {
            let trim_px = trim_cols
                .saturating_mul(cell_width_px)
                .saturating_sub(p.cell_offset_x);
            if trim_px >= p.pixel_width {
                return None;
            }
            let old_px = p.pixel_width;
            p.pixel_width = old_px - trim_px;
            if p.source_width > 0 {
                let src_trim = scale_round(p.source_width, trim_px, old_px).min(p.source_width);
                p.source_x = p.source_x.saturating_add(src_trim);
                p.source_width -= src_trim;
                if p.source_width == 0 {
                    return None;
                }
            }
            p.cell_offset_x = 0;
        } else if p.source_width > 0 {
            let src_trim = scale_round(p.source_width, trim_cols, p.grid_cols).min(p.source_width);
            p.source_x = p.source_x.saturating_add(src_trim);
            p.source_width -= src_trim;
            if p.source_width == 0 {
                return None;
            }
            p.cell_offset_x = 0;
        }
        p.grid_cols -= trim_cols;
        p.viewport_col = 0;
    }
    if p.viewport_row < 0 {
        let trim_rows = p.viewport_row.unsigned_abs();
        if trim_rows >= p.grid_rows {
            return None;
        }
        if p.pixel_height > 0 && cell_height_px > 0 {
            let trim_px = trim_rows
                .saturating_mul(cell_height_px)
                .saturating_sub(p.cell_offset_y);
            if trim_px >= p.pixel_height {
                return None;
            }
            let old_px = p.pixel_height;
            p.pixel_height = old_px - trim_px;
            if p.source_height > 0 {
                let src_trim = scale_round(p.source_height, trim_px, old_px).min(p.source_height);
                p.source_y = p.source_y.saturating_add(src_trim);
                p.source_height -= src_trim;
                if p.source_height == 0 {
                    return None;
                }
            }
            p.cell_offset_y = 0;
        } else if p.source_height > 0 {
            let src_trim =
                scale_round(p.source_height, trim_rows, p.grid_rows).min(p.source_height);
            p.source_y = p.source_y.saturating_add(src_trim);
            p.source_height -= src_trim;
            if p.source_height == 0 {
                return None;
            }
            p.cell_offset_y = 0;
        }
        p.grid_rows -= trim_rows;
        p.viewport_row = 0;
    }
    if cell_width_px > 0 && p.cell_offset_x >= cell_width_px {
        let advance_cols = p.cell_offset_x / cell_width_px;
        p.viewport_col = p
            .viewport_col
            .saturating_add(i32::try_from(advance_cols).unwrap_or(i32::MAX));
        p.grid_cols = p.grid_cols.saturating_sub(advance_cols).max(1);
        p.cell_offset_x %= cell_width_px;
    }
    if cell_height_px > 0 && p.cell_offset_y >= cell_height_px {
        let advance_rows = p.cell_offset_y / cell_height_px;
        p.viewport_row = p
            .viewport_row
            .saturating_add(i32::try_from(advance_rows).unwrap_or(i32::MAX));
        p.grid_rows = p.grid_rows.saturating_sub(advance_rows).max(1);
        p.cell_offset_y %= cell_height_px;
    }
    Some(p)
}

fn emit_placement(
    out: &mut Vec<u8>,
    outer_id: u32,
    placement_id: u32,
    placement: &TerminalImagePlacement,
    cell_width_px: u32,
    cell_height_px: u32,
) {
    let row = u32::try_from(placement.viewport_row.max(0))
        .unwrap_or(0)
        .saturating_add(1);
    let col = u32::try_from(placement.viewport_col.max(0))
        .unwrap_or(0)
        .saturating_add(1);
    let _ = write!(out, "\x1b7\x1b[{row};{col}H");
    let _ = write!(
        out,
        "\x1b_Ga=p,i={outer_id},p={placement_id},C=1,q=2,z={}",
        placement.z
    );
    let native_1_to_1 = placement.pixel_width > 0
        && placement.pixel_height > 0
        && placement.source_width > 0
        && placement.source_height > 0
        && placement.pixel_width == placement.source_width
        && placement.pixel_height == placement.source_height;
    let (emit_cols, emit_rows) = if native_1_to_1 {
        (false, false)
    } else if cell_width_px > 0
        && cell_height_px > 0
        && placement.pixel_width > 0
        && placement.pixel_height > 0
    {
        let fits_cols = placement.grid_cols > 0
            && placement
                .cell_offset_x
                .saturating_add(placement.pixel_width)
                .abs_diff(placement.grid_cols.saturating_mul(cell_width_px))
                <= 1;
        let fits_rows = placement.grid_rows > 0
            && placement
                .cell_offset_y
                .saturating_add(placement.pixel_height)
                .abs_diff(placement.grid_rows.saturating_mul(cell_height_px))
                <= 1;
        if fits_cols && fits_rows {
            (true, true)
        } else if fits_cols {
            (true, false)
        } else if fits_rows {
            (false, true)
        } else if placement.source_width == placement.pixel_width
            || placement.source_height == placement.pixel_height
        {
            (false, false)
        } else if u64::from(placement.pixel_width) * u64::from(cell_height_px)
            >= u64::from(placement.pixel_height) * u64::from(cell_width_px)
        {
            (placement.grid_cols > 0, false)
        } else {
            (false, placement.grid_rows > 0)
        }
    } else {
        (placement.grid_cols > 0, placement.grid_rows > 0)
    };
    if emit_cols && placement.grid_cols > 0 {
        let _ = write!(out, ",c={}", placement.grid_cols);
    }
    if emit_rows && placement.grid_rows > 0 {
        let _ = write!(out, ",r={}", placement.grid_rows);
    }
    if placement.cell_offset_x > 0 {
        let _ = write!(out, ",X={}", placement.cell_offset_x);
    }
    if placement.cell_offset_y > 0 {
        let _ = write!(out, ",Y={}", placement.cell_offset_y);
    }
    if placement.source_width > 0 && placement.source_height > 0 {
        let _ = write!(
            out,
            ",x={},y={},w={},h={}",
            placement.source_x, placement.source_y, placement.source_width, placement.source_height
        );
    }
    out.extend_from_slice(b"\x1b\\\x1b8");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reassembles_chunks_uploads_once_places_and_clears() {
        let mut kg = TuiKittyGraphics::default();
        let png = b"\x89PNG\r\n\x1a\nfake-png-payload".to_vec();
        let split = png.len() / 2;

        assert!(
            kg.ingest_image(
                TerminalImage {
                    pane_id: "p1".into(),
                    image_id: 7,
                    image_generation: 1,
                    width: 1,
                    height: 1,
                    total_bytes: png.len() as u32,
                    offset: 0,
                    png_chunk: png[..split].to_vec(),
                },
                true,
            )
            .is_none()
        );
        assert!(
            kg.ingest_image(
                TerminalImage {
                    pane_id: "p1".into(),
                    image_id: 7,
                    image_generation: 1,
                    width: 1,
                    height: 1,
                    total_bytes: png.len() as u32,
                    offset: split as u32,
                    png_chunk: png[split..].to_vec(),
                },
                true,
            )
            .is_none()
        );

        let placement = TerminalImagePlacement {
            image_id: 7,
            image_generation: 1,
            viewport_col: 4,
            viewport_row: 2,
            grid_cols: 10,
            grid_rows: 5,
            placement_id: 1,
            ..Default::default()
        };

        let frame1 =
            String::from_utf8(kg.render_frame(b"HELLO", "p1", &[placement], false)).unwrap();
        assert!(frame1.starts_with("\x1b[?2026h"));
        assert!(frame1.ends_with("\x1b[?2026l"));
        assert!(frame1.contains("HELLO"));
        assert!(frame1.contains("\x1b_Ga=t,f=100,i=1,q=2,m=0;"));
        assert!(frame1.contains("\x1b7\x1b[3;5H\x1b_Ga=p,i=1,p=1,C=1,q=2,z=0,c=10,r=5\x1b\\\x1b8"));

        // Second frame with identical placement does not re-transmit or re-place.
        let frame2 = String::from_utf8(kg.render_frame(b"", "p1", &[placement], false)).unwrap();
        assert!(!frame2.contains("a=t"));
        assert!(!frame2.contains("a=p"));

        // Removing placement emits targeted delete.
        let frame3 = String::from_utf8(kg.render_frame(b"", "p1", &[], false)).unwrap();
        assert!(frame3.contains("\x1b_Ga=d,d=i,i=1,p=1,q=2\x1b\\"));
    }

    #[test]
    fn deferred_image_chunk_triggers_emission_for_pending_placement() {
        let mut kg = TuiKittyGraphics::default();
        let placement = TerminalImagePlacement {
            image_id: 9,
            image_generation: 2,
            viewport_col: 0,
            viewport_row: 0,
            grid_cols: 3,
            grid_rows: 2,
            ..Default::default()
        };
        let frame = String::from_utf8(kg.render_frame(b"TEXT", "p1", &[placement], false)).unwrap();
        assert!(!frame.contains("a=p"));

        let png = b"\x89PNG\r\n\x1a\nlate-image".to_vec();
        let deferred = kg
            .ingest_image(
                TerminalImage {
                    pane_id: "p1".into(),
                    image_id: 9,
                    image_generation: 2,
                    width: 1,
                    height: 1,
                    total_bytes: png.len() as u32,
                    offset: 0,
                    png_chunk: png,
                },
                true,
            )
            .unwrap();
        let text = String::from_utf8(deferred).unwrap();
        assert!(text.contains("\x1b_Ga=t,f=100,i=1,q=2,m=0;"));
        assert!(text.contains("\x1b7\x1b[1;1H\x1b_Ga=p,i=1,p=1,C=1,q=2,z=0,c=3,r=2\x1b\\\x1b8"));
        assert!(!kg.clear_all().is_empty());
        assert!(kg.clear_all().is_empty());
    }

    #[test]
    fn deduplicates_overlapping_chunks_and_resets_on_retry_from_zero() {
        let mut kg = TuiKittyGraphics::default();
        let png = b"\x89PNG\r\n\x1a\nretry-dedup-payload".to_vec();
        let split = png.len() / 2;

        // First half arrives twice (duplicate/overlap must not prematurely finish).
        for _ in 0..2 {
            assert!(
                kg.ingest_image(
                    TerminalImage {
                        pane_id: "p1".into(),
                        image_id: 11,
                        image_generation: 1,
                        width: 1,
                        height: 1,
                        total_bytes: png.len() as u32,
                        offset: 0,
                        png_chunk: png[..split].to_vec(),
                    },
                    true,
                )
                .is_none()
            );
        }
        assert!(kg.entries.is_empty());

        // Retry from offset 0 resets pending state cleanly, then second half completes it.
        assert!(
            kg.ingest_image(
                TerminalImage {
                    pane_id: "p1".into(),
                    image_id: 11,
                    image_generation: 1,
                    width: 1,
                    height: 1,
                    total_bytes: png.len() as u32,
                    offset: 0,
                    png_chunk: png[..split].to_vec(),
                },
                true,
            )
            .is_none()
        );
        assert!(
            kg.ingest_image(
                TerminalImage {
                    pane_id: "p1".into(),
                    image_id: 11,
                    image_generation: 1,
                    width: 1,
                    height: 1,
                    total_bytes: png.len() as u32,
                    offset: split as u32,
                    png_chunk: png[split..].to_vec(),
                },
                true,
            )
            .is_none()
        );
        assert_eq!(kg.entries.len(), 1);
        assert_eq!(kg.entries[0].png_bytes, png);
    }

    #[test]
    fn assigns_distinct_outer_placement_ids_when_strips_share_placement_id() {
        let mut kg = TuiKittyGraphics::default();
        let png = b"\x89PNG\r\n\x1a\nmulti-strip".to_vec();
        assert!(
            kg.ingest_image(
                TerminalImage {
                    pane_id: "p1".into(),
                    image_id: 7,
                    image_generation: 1,
                    width: 16,
                    height: 32,
                    total_bytes: png.len() as u32,
                    offset: 0,
                    png_chunk: png,
                },
                true,
            )
            .is_none()
        );

        let strip_a = TerminalImagePlacement {
            image_id: 7,
            image_generation: 1,
            layer: corvid_protocol::wire::ImageLayer::BelowText.into(),
            z: -1,
            viewport_col: 0,
            viewport_row: 0,
            grid_cols: 2,
            grid_rows: 1,
            cell_offset_x: 0,
            cell_offset_y: 0,
            pixel_width: 16,
            pixel_height: 16,
            source_x: 0,
            source_y: 0,
            source_width: 16,
            source_height: 16,
            placement_id: 1,
        };
        let strip_b = TerminalImagePlacement {
            viewport_row: 1,
            source_y: 16,
            ..strip_a
        };

        let rendered =
            String::from_utf8(kg.render_frame(b"", "p1", &[strip_a, strip_b], false)).unwrap();
        assert!(rendered.contains("p=1,"), "missing p=1 in {rendered:?}");
        assert!(rendered.contains("p=2,"), "missing p=2 in {rendered:?}");
    }

    #[test]
    fn preserves_aspect_ratio_clips_negative_rows_and_normalizes_cell_offsets() {
        let mut kg = TuiKittyGraphics::default();
        kg.set_cell_size(8, 16);
        let png = b"\x89PNG\r\n\x1a\naspect".to_vec();
        assert!(
            kg.ingest_image(
                TerminalImage {
                    pane_id: "p1".into(),
                    image_id: 21,
                    image_generation: 1,
                    width: 100,
                    height: 100,
                    total_bytes: png.len() as u32,
                    offset: 0,
                    png_chunk: png,
                },
                true,
            )
            .is_none()
        );

        // 1) 1:1 native pixel partial tile omits both c= and r=.
        let native_tile = TerminalImagePlacement {
            image_id: 21,
            image_generation: 1,
            layer: corvid_protocol::wire::ImageLayer::BelowText.into(),
            z: -1,
            viewport_col: 1,
            viewport_row: 1,
            grid_cols: 1,
            grid_rows: 1,
            cell_offset_x: 0,
            cell_offset_y: 0,
            pixel_width: 4,
            pixel_height: 8,
            source_x: 0,
            source_y: 0,
            source_width: 4,
            source_height: 8,
            placement_id: 1,
        };
        let out_native =
            String::from_utf8(kg.render_frame(b"", "p1", &[native_tile], true)).unwrap();
        assert!(
            !out_native.contains(",c="),
            "unexpected c= in {out_native:?}"
        );
        assert!(
            !out_native.contains(",r="),
            "unexpected r= in {out_native:?}"
        );

        // 2) Landscape letterboxed placement (fits cols, shorter than rows) emits c= only.
        let landscape = TerminalImagePlacement {
            grid_cols: 10,
            grid_rows: 5,
            cell_offset_y: 12,
            pixel_width: 80,
            pixel_height: 56,
            source_width: 100,
            source_height: 70,
            ..native_tile
        };
        let out_land = String::from_utf8(kg.render_frame(b"", "p1", &[landscape], true)).unwrap();
        assert!(out_land.contains(",c=10"), "missing c=10 in {out_land:?}");
        assert!(!out_land.contains(",r="), "unexpected r= in {out_land:?}");

        // 3) Portrait letterboxed placement (fits rows, narrower than cols) emits r= only.
        let portrait = TerminalImagePlacement {
            grid_cols: 10,
            grid_rows: 5,
            cell_offset_x: 10, // >= cell_w (8) -> normalizes to col + 1, X=2
            pixel_width: 56,
            pixel_height: 80,
            source_width: 70,
            source_height: 100,
            ..native_tile
        };
        let out_port = String::from_utf8(kg.render_frame(b"", "p1", &[portrait], true)).unwrap();
        assert!(
            out_port.contains("\x1b[2;3H"),
            "expected normalized col 3 in {out_port:?}"
        );
        assert!(out_port.contains(",X=2"), "expected X=2 in {out_port:?}");
        assert!(out_port.contains(",r=5"), "missing r=5 in {out_port:?}");
        assert!(!out_port.contains(",c="), "unexpected c= in {out_port:?}");

        // 4) Negative viewport_row clips top rows proportionally; completely off-screen drops.
        let scrolled = TerminalImagePlacement {
            viewport_row: -1,
            grid_cols: 4,
            grid_rows: 4,
            pixel_width: 32,
            pixel_height: 64,
            source_x: 0,
            source_y: 0,
            source_width: 32,
            source_height: 128,
            ..native_tile
        };
        let offscreen = TerminalImagePlacement {
            viewport_row: -2,
            grid_rows: 2,
            ..scrolled
        };
        let out_scroll =
            String::from_utf8(kg.render_frame(b"", "p1", &[scrolled, offscreen], true)).unwrap();
        assert!(
            out_scroll.contains("\x1b[1;2H"),
            "expected row 1 in {out_scroll:?}"
        );
        assert!(
            out_scroll.contains(",y=32,"),
            "expected y=32 in {out_scroll:?}"
        );
        assert!(
            out_scroll.contains(",h=96"),
            "expected h=96 in {out_scroll:?}"
        );
        assert!(
            !out_scroll.contains("p=2,"),
            "offscreen placement must be dropped"
        );
    }

    #[test]
    fn deferred_ingest_uploads_on_next_frame_and_extreme_coords_do_not_overflow() {
        let mut kg = TuiKittyGraphics::default();
        kg.set_cell_size(8, 16);
        let chunk = TerminalImage {
            pane_id: "p1".into(),
            image_id: 7,
            image_generation: 1,
            width: 1,
            height: 1,
            total_bytes: 4,
            offset: 0,
            png_chunk: b"PNG!".to_vec(),
        };
        assert!(kg.ingest_image(chunk, false).is_none());
        let placement = TerminalImagePlacement {
            image_id: 7,
            image_generation: 1,
            placement_id: 1,
            viewport_col: 0,
            viewport_row: 0,
            grid_cols: 1,
            grid_rows: 1,
            ..Default::default()
        };
        let frame = String::from_utf8(kg.render_frame(b"", "p1", &[placement], false)).unwrap();
        assert!(frame.contains("\x1b_Ga=t,f=100,i="));

        let extreme = TerminalImagePlacement {
            viewport_col: i32::MIN,
            viewport_row: i32::MIN,
            grid_cols: 1,
            grid_rows: 1,
            ..placement
        };
        assert!(clip_and_normalize_placement(&extreme, 8, 16).is_none());
    }

    #[test]
    fn bounds_cached_bytes_and_lazy_pending_chunks() {
        let mut kg = TuiKittyGraphics::default();
        kg.set_cell_size(8, 16);
        let declared = TERMINAL_IMAGE_MAX_BYTES;
        assert!(!kg.ingest_chunk(TerminalImage {
            pane_id: "p1".into(),
            image_id: 1,
            image_generation: 1,
            width: 1,
            height: 1,
            total_bytes: declared as u32,
            offset: 0,
            png_chunk: vec![1],
        }));
        assert_eq!(kg.pending_bytes(), 1);

        let tail_offset = (declared - 1) as u32;
        for id in 2..=7u32 {
            assert!(!kg.ingest_chunk(TerminalImage {
                pane_id: "p1".into(),
                image_id: id,
                image_generation: 1,
                width: 1,
                height: 1,
                total_bytes: declared as u32,
                offset: tail_offset,
                png_chunk: vec![id as u8],
            }));
            assert!(kg.pending_bytes() <= MAX_PENDING_BYTES);
        }

        // Fill cache beyond MAX_CACHED_BYTES (18 * 3.9 MiB > 64 MiB) and confirm uploaded
        // evicted entries emit delete commands.
        let payload = vec![0u8; TERMINAL_IMAGE_MAX_BYTES];
        for id in 1..=18u32 {
            assert!(kg.insert_png("p1", id, 1, payload.clone()));
            if let Some(entry) = kg.entries.back_mut() {
                entry.uploaded = true;
            }
        }
        assert!(kg.total_cached_bytes() <= MAX_CACHED_BYTES);
        assert!(!kg.pending_deletes.is_empty());
        assert_eq!(kg.pending_deletes[0], 1);
    }
}
