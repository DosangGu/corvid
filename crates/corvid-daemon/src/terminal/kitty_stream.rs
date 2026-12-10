use std::collections::VecDeque;

use corvid_async::mpsc;
use corvid_core::InputRoute;
use uuid::Uuid;

use super::handle::Event;

const MAX_SENT_IMAGES: usize = 64;

#[derive(Default)]
pub(super) struct SentImageCache {
    entries: VecDeque<((Uuid, u32), u64)>,
}

impl SentImageCache {
    pub(super) fn touch(&mut self, terminal_id: Uuid, image_id: u32, generation: u64) -> bool {
        let key = (terminal_id, image_id);
        let Some(index) = self
            .entries
            .iter()
            .rposition(|(existing, img_gen)| *existing == key && *img_gen == generation)
        else {
            return false;
        };
        if index + 1 < self.entries.len()
            && let Some(entry) = self.entries.remove(index)
        {
            self.entries.push_back(entry);
        }
        true
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }

    pub(super) fn insert(&mut self, terminal_id: Uuid, image_id: u32, generation: u64) {
        let key = (terminal_id, image_id);
        self.entries.retain(|(existing, _)| *existing != key);
        self.entries.push_back((key, generation));
        while self.entries.len() > MAX_SENT_IMAGES {
            self.entries.pop_front();
        }
    }
}

pub(super) struct PendingImageUpload {
    pub(super) terminal_id: Uuid,
    pub(super) pane_id: String,
    pub(super) image_id: u32,
    pub(super) generation: u64,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) png_bytes: Vec<u8>,
    pub(super) next_chunk_idx: usize,
}

impl PendingImageUpload {
    pub(super) fn send_available(
        &mut self,
        route: InputRoute,
        events: &mpsc::Sender<Event>,
    ) -> bool {
        let total_bytes = self.png_bytes.len() as u32;
        let chunks = self
            .png_bytes
            .chunks(corvid_protocol::TERMINAL_IMAGE_CHUNK_BYTES);
        for (idx, chunk) in chunks.enumerate().skip(self.next_chunk_idx) {
            if events.capacity().is_some_and(|cap| events.len() + 1 >= cap) {
                return false;
            }
            let offset = (idx * corvid_protocol::TERMINAL_IMAGE_CHUNK_BYTES) as u32;
            let image = corvid_protocol::wire::TerminalImage {
                pane_id: self.pane_id.clone(),
                image_id: self.image_id,
                image_generation: self.generation,
                width: self.width,
                height: self.height,
                total_bytes,
                offset,
                png_chunk: chunk.to_vec(),
            };
            if events
                .try_send(Event::TerminalImage { route, image })
                .is_err()
            {
                return false;
            }
            self.next_chunk_idx = idx + 1;
        }
        true
    }
}

fn scale_round(value: u32, numer: u32, denom: u32) -> u32 {
    if denom == 0 {
        return 0;
    }
    ((u64::from(value) * u64::from(numer) + u64::from(denom) / 2) / u64::from(denom)) as u32
}

pub(super) fn translate_and_clip_placements(
    placements: &mut Vec<corvid_protocol::wire::TerminalImagePlacement>,
    body: corvid_core::navigation::Rect,
    cell_width_px: u32,
    cell_height_px: u32,
) {
    let body_x = i32::from(body.x);
    let body_y = i32::from(body.y);
    let body_right = body_x + i32::from(body.width);
    let body_bottom = body_y + i32::from(body.height);
    placements.retain_mut(|placement| {
        let mut col = placement.viewport_col.saturating_add(body_x);
        let mut row = placement.viewport_row.saturating_add(body_y);

        // Clip left edge.
        if col < body_x {
            let trim_cols = (body_x - col) as u32;
            if trim_cols >= placement.grid_cols {
                return false;
            }
            if placement.pixel_width > 0 && cell_width_px > 0 {
                let trim_px = trim_cols
                    .saturating_mul(cell_width_px)
                    .saturating_sub(placement.cell_offset_x);
                if trim_px >= placement.pixel_width {
                    return false;
                }
                let old_px = placement.pixel_width;
                placement.pixel_width = old_px - trim_px;
                if placement.source_width > 0 {
                    let src_trim = scale_round(placement.source_width, trim_px, old_px)
                        .min(placement.source_width);
                    placement.source_x = placement.source_x.saturating_add(src_trim);
                    placement.source_width -= src_trim;
                    if placement.source_width == 0 {
                        return false;
                    }
                }
                placement.cell_offset_x = 0;
            } else if placement.source_width > 0 {
                let src_trim = scale_round(placement.source_width, trim_cols, placement.grid_cols)
                    .min(placement.source_width);
                placement.source_x = placement.source_x.saturating_add(src_trim);
                placement.source_width -= src_trim;
                if placement.source_width == 0 {
                    return false;
                }
                placement.cell_offset_x = 0;
            }
            placement.grid_cols -= trim_cols;
            col = body_x;
        }

        // Clip top edge.
        if row < body_y {
            let trim_rows = (body_y - row) as u32;
            if trim_rows >= placement.grid_rows {
                return false;
            }
            if placement.pixel_height > 0 && cell_height_px > 0 {
                let trim_px = trim_rows
                    .saturating_mul(cell_height_px)
                    .saturating_sub(placement.cell_offset_y);
                if trim_px >= placement.pixel_height {
                    return false;
                }
                let old_px = placement.pixel_height;
                placement.pixel_height = old_px - trim_px;
                if placement.source_height > 0 {
                    let src_trim = scale_round(placement.source_height, trim_px, old_px)
                        .min(placement.source_height);
                    placement.source_y = placement.source_y.saturating_add(src_trim);
                    placement.source_height -= src_trim;
                    if placement.source_height == 0 {
                        return false;
                    }
                }
                placement.cell_offset_y = 0;
            } else if placement.source_height > 0 {
                let src_trim = scale_round(placement.source_height, trim_rows, placement.grid_rows)
                    .min(placement.source_height);
                placement.source_y = placement.source_y.saturating_add(src_trim);
                placement.source_height -= src_trim;
                if placement.source_height == 0 {
                    return false;
                }
                placement.cell_offset_y = 0;
            }
            placement.grid_rows -= trim_rows;
            row = body_y;
        }

        if col >= body_right || row >= body_bottom {
            return false;
        }
        placement.viewport_col = col;
        placement.viewport_row = row;

        let max_cols = u32::try_from(body_right - col).unwrap_or(0);
        let max_rows = u32::try_from(body_bottom - row).unwrap_or(0);
        if max_cols == 0 || max_rows == 0 {
            return false;
        }

        // Clip right edge.
        if placement.grid_cols > max_cols {
            if placement.pixel_width > 0 && cell_width_px > 0 {
                let max_px = max_cols
                    .saturating_mul(cell_width_px)
                    .saturating_sub(placement.cell_offset_x);
                if max_px == 0 {
                    return false;
                }
                if placement.pixel_width > max_px {
                    let old_px = placement.pixel_width;
                    placement.pixel_width = max_px;
                    if placement.source_width > 0 {
                        placement.source_width =
                            scale_round(placement.source_width, max_px, old_px).max(1);
                    }
                }
            } else if placement.source_width > 0 {
                placement.source_width =
                    scale_round(placement.source_width, max_cols, placement.grid_cols).max(1);
            }
            placement.grid_cols = max_cols;
        }

        // Clip bottom edge.
        if placement.grid_rows > max_rows {
            if placement.pixel_height > 0 && cell_height_px > 0 {
                let max_px = max_rows
                    .saturating_mul(cell_height_px)
                    .saturating_sub(placement.cell_offset_y);
                if max_px == 0 {
                    return false;
                }
                if placement.pixel_height > max_px {
                    let old_px = placement.pixel_height;
                    placement.pixel_height = max_px;
                    if placement.source_height > 0 {
                        placement.source_height =
                            scale_round(placement.source_height, max_px, old_px).max(1);
                    }
                }
            } else if placement.source_height > 0 {
                placement.source_height =
                    scale_round(placement.source_height, max_rows, placement.grid_rows).max(1);
            }
            placement.grid_rows = max_rows;
        }

        true
    });
}

#[cfg(test)]
mod kitty_placement_tests {
    use super::*;
    use corvid_core::navigation::Rect;
    use corvid_protocol::wire::TerminalImagePlacement;

    #[test]
    fn composition_translation_offsets_and_clips_placements() {
        let mut placements = vec![
            TerminalImagePlacement {
                image_id: 1,
                viewport_col: 2,
                viewport_row: 3,
                grid_cols: 10,
                grid_rows: 8,
                ..Default::default()
            },
            TerminalImagePlacement {
                image_id: 2,
                viewport_col: 20,
                viewport_row: 1,
                grid_cols: 4,
                grid_rows: 4,
                ..Default::default()
            },
            TerminalImagePlacement {
                image_id: 3,
                viewport_col: -1,
                viewport_row: 1,
                grid_cols: 4,
                grid_rows: 4,
                ..Default::default()
            },
        ];
        let body = Rect {
            x: 10,
            y: 2,
            width: 8,
            height: 6,
        };
        translate_and_clip_placements(&mut placements, body, 0, 0);
        assert_eq!(placements.len(), 2);
        assert_eq!(placements[0].image_id, 1);
        assert_eq!(placements[0].viewport_col, 12);
        assert_eq!(placements[0].viewport_row, 5);
        assert_eq!(placements[0].grid_cols, 6);
        assert_eq!(placements[0].grid_rows, 3);
        assert_eq!(placements[1].image_id, 3);
        assert_eq!(placements[1].viewport_col, 10);
        assert_eq!(placements[1].viewport_row, 3);
        assert_eq!(placements[1].grid_cols, 3);
        assert_eq!(placements[1].grid_rows, 4);
    }

    #[test]
    fn composition_clipping_scales_pixels_and_source_rects_on_all_four_edges() {
        let mut placements = vec![TerminalImagePlacement {
            image_id: 9,
            viewport_col: -1,
            viewport_row: -1,
            grid_cols: 4,
            grid_rows: 4,
            cell_offset_x: 0,
            cell_offset_y: 0,
            pixel_width: 32,
            pixel_height: 64,
            source_x: 0,
            source_y: 0,
            source_width: 64,
            source_height: 128,
            ..Default::default()
        }];
        let body = Rect {
            x: 5,
            y: 3,
            width: 2,
            height: 2,
        };
        translate_and_clip_placements(&mut placements, body, 8, 16);
        assert_eq!(placements.len(), 1);
        let p = &placements[0];
        assert_eq!(p.viewport_col, 5);
        assert_eq!(p.viewport_row, 3);
        assert_eq!(p.grid_cols, 2);
        assert_eq!(p.grid_rows, 2);
        assert_eq!(p.pixel_width, 16);
        assert_eq!(p.pixel_height, 32);
        assert_eq!(p.source_x, 16);
        assert_eq!(p.source_y, 32);
        assert_eq!(p.source_width, 32);
        assert_eq!(p.source_height, 64);
    }

    #[test]
    fn sent_image_cache_evicts_oldest_after_max_entries() {
        let mut cache = SentImageCache::default();
        let tid = Uuid::new_v4();
        for id in 0..(MAX_SENT_IMAGES as u32) {
            cache.insert(tid, id, 1);
        }
        assert!(cache.touch(tid, 0, 1));
        cache.insert(tid, 999, 1);
        assert!(cache.touch(tid, 0, 1));
        assert!(!cache.touch(tid, 1, 1));
    }

    #[test]
    fn pending_image_upload_resumes_from_interrupted_chunk_index() {
        let (tx, mut rx) = mpsc::channel(2);
        let mut upload = PendingImageUpload {
            terminal_id: Uuid::new_v4(),
            pane_id: "p1".into(),
            image_id: 42,
            generation: 1,
            width: 10,
            height: 10,
            png_bytes: vec![0xab; corvid_protocol::TERMINAL_IMAGE_CHUNK_BYTES * 2 + 10],
            next_chunk_idx: 0,
        };
        let route = InputRoute {
            client_id: Uuid::new_v4(),
            connection_generation: 1,
            view_revision: 1,
            terminal_id: upload.terminal_id,
            writer_lease_generation: 1,
        };
        // Capacity 2 reserves 1 slot for Event::Render, so 1 chunk sends per drain.
        assert!(!upload.send_available(route, &tx));
        assert_eq!(upload.next_chunk_idx, 1);
        let _ = rx.try_recv().unwrap();

        assert!(!upload.send_available(route, &tx));
        assert_eq!(upload.next_chunk_idx, 2);
        let _ = rx.try_recv().unwrap();

        assert!(upload.send_available(route, &tx));
        assert_eq!(upload.next_chunk_idx, 3);
        let last = rx.try_recv().unwrap();
        match last {
            Event::TerminalImage { image, .. } => {
                assert_eq!(
                    image.offset as usize,
                    corvid_protocol::TERMINAL_IMAGE_CHUNK_BYTES * 2
                );
                assert_eq!(image.png_chunk.len(), 10);
            }
            _ => panic!("expected TerminalImage"),
        }
    }
}
