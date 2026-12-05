use std::collections::{HashMap, VecDeque};
use std::io::Write as _;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use corvid_protocol::TERMINAL_IMAGE_MAX_BYTES;
use corvid_protocol::wire::{TerminalImage, TerminalImagePlacement};

const MAX_IMAGES: usize = 64;
const MAX_PENDING: usize = 16;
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
    pending: HashMap<(String, u32, u64), PendingImageChunks>,
    pending_deletes: Vec<u32>,
    next_outer_id: u32,
    current_pane: String,
    desired_placements: Vec<TerminalImagePlacement>,
    displayed: Vec<DisplayedPlacement>,
}

impl Default for TuiKittyGraphics {
    fn default() -> Self {
        Self {
            entries: VecDeque::new(),
            pending: HashMap::new(),
            pending_deletes: Vec::new(),
            next_outer_id: 1,
            current_pane: String::new(),
            desired_placements: Vec::new(),
            displayed: Vec::new(),
        }
    }
}

impl TuiKittyGraphics {
    pub(crate) fn ingest_image(&mut self, chunk: TerminalImage) -> Option<Vec<u8>> {
        let key = (
            chunk.pane_id.clone(),
            chunk.image_id,
            chunk.image_generation,
        );
        if !self.ingest_chunk(chunk) {
            return None;
        }
        if key.0 != self.current_pane {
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

        let mut out = Vec::with_capacity(ansi.len() + 256);
        out.extend_from_slice(b"\x1b[?2026h");

        if full_redraw {
            if !self.displayed.is_empty() {
                out.extend_from_slice(b"\x1b_Ga=d,d=a,q=2\x1b\\");
                self.displayed.clear();
            }
        } else {
            self.emit_stale_deletes(&mut out, pane_id, placements);
        }

        for outer_id in self.pending_deletes.drain(..) {
            let _ = write!(out, "\x1b_Ga=d,d=I,i={outer_id},q=2\x1b\\");
        }

        out.extend_from_slice(ansi);

        let placement_ids = assign_outer_placement_ids(placements);
        let mut next_displayed = Vec::with_capacity(placements.len());
        for (placement, pid) in placements.iter().zip(placement_ids) {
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
                emit_placement(&mut out, outer_id, pid, placement);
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

    fn ingest_chunk(&mut self, chunk: TerminalImage) -> bool {
        let total = chunk.total_bytes as usize;
        let offset = chunk.offset as usize;
        if total == 0
            || total > TERMINAL_IMAGE_MAX_BYTES
            || offset.saturating_add(chunk.png_chunk.len()) > total
        {
            return false;
        }
        if offset == 0 && chunk.png_chunk.len() == total {
            return self.insert_png(
                &chunk.pane_id,
                chunk.image_id,
                chunk.image_generation,
                chunk.png_chunk,
            );
        }
        let key = (chunk.pane_id, chunk.image_id, chunk.image_generation);
        if offset == 0 {
            self.pending.remove(&key);
        }
        if !self.pending.contains_key(&key)
            && self.pending.len() >= MAX_PENDING
            && let Some(oldest) = self.pending.keys().next().cloned()
        {
            self.pending.remove(&oldest);
        }
        let entry = self
            .pending
            .entry(key.clone())
            .or_insert_with(|| PendingImageChunks {
                total_bytes: total,
                received: Vec::new(),
                data: vec![0; total],
            });
        if entry.total_bytes != total {
            self.pending.remove(&key);
            return false;
        }
        let end = offset + chunk.png_chunk.len();
        entry.data[offset..end].copy_from_slice(&chunk.png_chunk);
        entry.record_range(offset, end);
        if entry.is_complete() {
            let finished = self.pending.remove(&key).unwrap();
            return self.insert_png(&key.0, key.1, key.2, finished.data);
        }
        false
    }

    fn insert_png(
        &mut self,
        pane_id: &str,
        image_id: u32,
        generation: u64,
        png_bytes: Vec<u8>,
    ) -> bool {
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
        while self.entries.len() > MAX_IMAGES {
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

fn emit_placement(
    out: &mut Vec<u8>,
    outer_id: u32,
    placement_id: u32,
    placement: &TerminalImagePlacement,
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
    if placement.grid_cols > 0 {
        let _ = write!(out, ",c={}", placement.grid_cols);
    }
    if placement.grid_rows > 0 {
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
            kg.ingest_image(TerminalImage {
                pane_id: "p1".into(),
                image_id: 7,
                image_generation: 1,
                width: 1,
                height: 1,
                total_bytes: png.len() as u32,
                offset: 0,
                png_chunk: png[..split].to_vec(),
            })
            .is_none()
        );
        assert!(
            kg.ingest_image(TerminalImage {
                pane_id: "p1".into(),
                image_id: 7,
                image_generation: 1,
                width: 1,
                height: 1,
                total_bytes: png.len() as u32,
                offset: split as u32,
                png_chunk: png[split..].to_vec(),
            })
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
            .ingest_image(TerminalImage {
                pane_id: "p1".into(),
                image_id: 9,
                image_generation: 2,
                width: 1,
                height: 1,
                total_bytes: png.len() as u32,
                offset: 0,
                png_chunk: png,
            })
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
                kg.ingest_image(TerminalImage {
                    pane_id: "p1".into(),
                    image_id: 11,
                    image_generation: 1,
                    width: 1,
                    height: 1,
                    total_bytes: png.len() as u32,
                    offset: 0,
                    png_chunk: png[..split].to_vec(),
                })
                .is_none()
            );
        }
        assert!(kg.entries.is_empty());

        // Retry from offset 0 resets pending state cleanly, then second half completes it.
        assert!(
            kg.ingest_image(TerminalImage {
                pane_id: "p1".into(),
                image_id: 11,
                image_generation: 1,
                width: 1,
                height: 1,
                total_bytes: png.len() as u32,
                offset: 0,
                png_chunk: png[..split].to_vec(),
            })
            .is_none()
        );
        assert!(
            kg.ingest_image(TerminalImage {
                pane_id: "p1".into(),
                image_id: 11,
                image_generation: 1,
                width: 1,
                height: 1,
                total_bytes: png.len() as u32,
                offset: split as u32,
                png_chunk: png[split..].to_vec(),
            })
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
            kg.ingest_image(TerminalImage {
                pane_id: "p1".into(),
                image_id: 7,
                image_generation: 1,
                width: 16,
                height: 32,
                total_bytes: png.len() as u32,
                offset: 0,
                png_chunk: png,
            })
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
}
