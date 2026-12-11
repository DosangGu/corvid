use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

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

#[derive(Default)]
pub(super) struct TerminalImageCache {
    entries: VecDeque<((String, u32, u64), Arc<gpui::RenderImage>)>,
    pending: HashMap<(String, u32, u64), PendingImageChunks>,
    evicted: Vec<Arc<gpui::RenderImage>>,
}

impl TerminalImageCache {
    const MAX_IMAGES: usize = 64;
    const MAX_PENDING: usize = 16;

    pub(super) fn drain_evicted(&mut self) -> Vec<Arc<gpui::RenderImage>> {
        std::mem::take(&mut self.evicted)
    }

    pub(super) fn drain_all(&mut self) -> Vec<Arc<gpui::RenderImage>> {
        self.pending.clear();
        let mut all = std::mem::take(&mut self.evicted);
        all.extend(self.entries.drain(..).map(|(_, image)| image));
        all
    }

    pub(super) fn evict_all(&mut self) {
        self.pending.clear();
        self.evicted
            .extend(self.entries.drain(..).map(|(_, image)| image));
    }

    pub(super) fn remove_pane(&mut self, pane_id: &str) {
        self.pending.retain(|(p, _, _), _| p != pane_id);
        let mut retained = VecDeque::with_capacity(self.entries.len());
        while let Some((key, image)) = self.entries.pop_front() {
            if key.0 == pane_id {
                self.evicted.push(image);
            } else {
                retained.push_back((key, image));
            }
        }
        self.entries = retained;
    }

    pub(super) fn get(
        &mut self,
        pane_id: &str,
        image_id: u32,
        generation: u64,
    ) -> Option<Arc<gpui::RenderImage>> {
        let index = self.entries.iter().rposition(|((p, id, img_gen), _)| {
            p == pane_id && *id == image_id && *img_gen == generation
        })?;
        if index + 1 < self.entries.len() {
            let entry = self.entries.remove(index)?;
            self.entries.push_back(entry);
        }
        self.entries.back().map(|(_, image)| image.clone())
    }

    pub(super) fn has(&self, pane_id: &str, image_id: u32, generation: u64) -> bool {
        self.entries
            .iter()
            .any(|((p, id, img_gen), _)| p == pane_id && *id == image_id && *img_gen == generation)
    }

    pub(super) fn insert_decoded(
        &mut self,
        pane_id: &str,
        image_id: u32,
        generation: u64,
        image: Arc<gpui::RenderImage>,
    ) -> bool {
        if self.get(pane_id, image_id, generation).is_some() {
            return false;
        }
        let key = (pane_id.to_owned(), image_id, generation);
        self.entries.retain(|(existing, img)| {
            if existing == &key {
                self.evicted.push(img.clone());
                false
            } else {
                true
            }
        });
        self.entries.push_back((key, image));
        while self.entries.len() > Self::MAX_IMAGES {
            if let Some((_, evicted)) = self.entries.pop_front() {
                self.evicted.push(evicted);
            }
        }
        true
    }

    #[cfg(test)]
    pub(super) fn insert_png(
        &mut self,
        pane_id: &str,
        image_id: u32,
        generation: u64,
        png_bytes: &[u8],
    ) -> bool {
        if self.get(pane_id, image_id, generation).is_some() {
            return false;
        }
        let Some(image) = decode_png_to_render_image(png_bytes) else {
            return false;
        };
        self.insert_decoded(pane_id, image_id, generation, image)
    }

    pub(super) fn assemble_chunk(
        &mut self,
        chunk: corvid_protocol::wire::TerminalImage,
    ) -> Option<((String, u32, u64), Vec<u8>)> {
        let total = chunk.total_bytes as usize;
        let offset = chunk.offset as usize;
        if total == 0
            || total > corvid_protocol::TERMINAL_IMAGE_MAX_BYTES
            || offset.saturating_add(chunk.png_chunk.len()) > total
        {
            return None;
        }
        let key = (chunk.pane_id, chunk.image_id, chunk.image_generation);
        if self.has(&key.0, key.1, key.2) {
            self.pending.remove(&key);
            return None;
        }
        if offset == 0 && chunk.png_chunk.len() == total {
            self.pending.remove(&key);
            return Some((key, chunk.png_chunk));
        }
        if offset == 0 {
            self.pending.remove(&key);
        }
        if !self.pending.contains_key(&key)
            && self.pending.len() >= Self::MAX_PENDING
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
            return None;
        }
        let end = offset + chunk.png_chunk.len();
        entry.data[offset..end].copy_from_slice(&chunk.png_chunk);
        entry.record_range(offset, end);
        if entry.is_complete() {
            let finished = self.pending.remove(&key).unwrap();
            return Some((key, finished.data));
        }
        None
    }

    #[cfg(test)]
    pub(super) fn ingest_chunk(&mut self, chunk: corvid_protocol::wire::TerminalImage) -> bool {
        let Some(((pane_id, image_id, generation), png_bytes)) = self.assemble_chunk(chunk) else {
            return false;
        };
        let Some(image) = decode_png_to_render_image(&png_bytes) else {
            return false;
        };
        self.insert_decoded(&pane_id, image_id, generation, image)
    }
}

pub(super) fn decode_png_to_render_image(png_bytes: &[u8]) -> Option<Arc<gpui::RenderImage>> {
    let (w, h) =
        image::ImageReader::with_format(std::io::Cursor::new(png_bytes), image::ImageFormat::Png)
            .into_dimensions()
            .ok()?;
    if w == 0
        || h == 0
        || w > corvid_protocol::TERMINAL_IMAGE_MAX_DIMENSION
        || h > corvid_protocol::TERMINAL_IMAGE_MAX_DIMENSION
    {
        return None;
    }
    let img = image::load_from_memory_with_format(png_bytes, image::ImageFormat::Png).ok()?;
    let mut rgba = img.into_rgba8();
    if rgba.width() == 0
        || rgba.height() == 0
        || rgba.width() > corvid_protocol::TERMINAL_IMAGE_MAX_DIMENSION
        || rgba.height() > corvid_protocol::TERMINAL_IMAGE_MAX_DIMENSION
    {
        return None;
    }
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Some(Arc::new(gpui::RenderImage::new(vec![image::Frame::new(
        rgba,
    )])))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_png() -> Vec<u8> {
        use image::ImageEncoder;
        let mut out = Vec::new();
        let encoder = image::codecs::png::PngEncoder::new(&mut out);
        encoder
            .write_image(&[255, 0, 0, 255], 1, 1, image::ExtendedColorType::Rgba8)
            .unwrap();
        out
    }

    #[test]
    fn reassembles_chunks_rejects_oversized_and_enforces_lru_eviction() {
        let png = test_png();
        let mut cache = TerminalImageCache::default();

        // Single-chunk ingest + RGBA -> BGRA swap.
        assert!(cache.ingest_chunk(corvid_protocol::wire::TerminalImage {
            pane_id: "p1".into(),
            image_id: 1,
            image_generation: 1,
            width: 1,
            height: 1,
            total_bytes: png.len() as u32,
            offset: 0,
            png_chunk: png.clone(),
        }));
        let decoded = cache.get("p1", 1, 1).unwrap();
        assert_eq!(decoded.as_bytes(0).unwrap(), &[0, 0, 255, 255]);

        // Multi-chunk reassembly.
        let split = png.len() / 2;
        assert!(!cache.ingest_chunk(corvid_protocol::wire::TerminalImage {
            pane_id: "p1".into(),
            image_id: 2,
            image_generation: 1,
            width: 1,
            height: 1,
            total_bytes: png.len() as u32,
            offset: 0,
            png_chunk: png[..split].to_vec(),
        }));
        assert!(cache.ingest_chunk(corvid_protocol::wire::TerminalImage {
            pane_id: "p1".into(),
            image_id: 2,
            image_generation: 1,
            width: 1,
            height: 1,
            total_bytes: png.len() as u32,
            offset: split as u32,
            png_chunk: png[split..].to_vec(),
        }));
        assert!(cache.has("p1", 2, 1));

        // Oversized rejection.
        assert!(!cache.ingest_chunk(corvid_protocol::wire::TerminalImage {
            pane_id: "p1".into(),
            image_id: 3,
            image_generation: 1,
            width: 1,
            height: 1,
            total_bytes: (corvid_protocol::TERMINAL_IMAGE_MAX_BYTES + 1) as u32,
            offset: 0,
            png_chunk: png.clone(),
        }));

        // LRU eviction: touch id=1 so id=2 is oldest, then insert MAX_IMAGES new entries.
        assert!(cache.get("p1", 1, 1).is_some());
        for i in 10..(10 + TerminalImageCache::MAX_IMAGES as u32) {
            assert!(cache.insert_png("p1", i, 1, &png));
        }
        assert!(!cache.has("p1", 1, 1));
        assert!(!cache.has("p1", 2, 1));
        assert_eq!(cache.drain_evicted().len(), 2);
        assert!(cache.drain_evicted().is_empty());
    }

    #[test]
    fn duplicate_and_retried_chunks_recover_without_corrupting_image() {
        let png = test_png();
        let split = png.len() / 2;
        let mut cache = TerminalImageCache::default();

        // Receive chunk 0, then duplicate chunk 0 (must not prematurely complete).
        assert!(!cache.ingest_chunk(corvid_protocol::wire::TerminalImage {
            pane_id: "p1".into(),
            image_id: 9,
            image_generation: 1,
            width: 1,
            height: 1,
            total_bytes: png.len() as u32,
            offset: 0,
            png_chunk: png[..split].to_vec(),
        }));
        assert!(!cache.ingest_chunk(corvid_protocol::wire::TerminalImage {
            pane_id: "p1".into(),
            image_id: 9,
            image_generation: 1,
            width: 1,
            height: 1,
            total_bytes: png.len() as u32,
            offset: 0,
            png_chunk: png[..split].to_vec(),
        }));
        assert!(!cache.has("p1", 9, 1));

        // Finish with chunk 1.
        assert!(cache.ingest_chunk(corvid_protocol::wire::TerminalImage {
            pane_id: "p1".into(),
            image_id: 9,
            image_generation: 1,
            width: 1,
            height: 1,
            total_bytes: png.len() as u32,
            offset: split as u32,
            png_chunk: png[split..].to_vec(),
        }));
        assert!(cache.has("p1", 9, 1));
    }

    #[test]
    fn rejects_oversized_png_dimensions_before_decoding() {
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&(corvid_protocol::TERMINAL_IMAGE_MAX_DIMENSION + 1).to_be_bytes());
        ihdr.extend_from_slice(&1u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        png.extend_from_slice(&(ihdr.len() as u32).to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&ihdr);
        let crc = crc32_ieee(&png[12..]);
        png.extend_from_slice(&crc.to_be_bytes());
        assert!(decode_png_to_render_image(&png).is_none());
    }

    fn crc32_ieee(bytes: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }
}
