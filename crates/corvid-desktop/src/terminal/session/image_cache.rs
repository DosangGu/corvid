use std::collections::VecDeque;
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

pub(super) struct DecodedRenderImage {
    pub(super) image: Arc<gpui::RenderImage>,
    pub(super) decoded_bytes: usize,
}

struct CachedImageEntry {
    key: (String, u32, u64),
    image: Arc<gpui::RenderImage>,
    decoded_bytes: usize,
}

#[derive(Default)]
pub(super) struct TerminalImageCache {
    entries: VecDeque<CachedImageEntry>,
    pending: VecDeque<((String, u32, u64), PendingImageChunks)>,
    evicted: Vec<Arc<gpui::RenderImage>>,
}

impl TerminalImageCache {
    const MAX_IMAGES: usize = 64;
    const MAX_TOTAL_DECODED_BYTES: usize = 128 * 1024 * 1024;
    const MAX_PENDING: usize = 16;
    const MAX_PENDING_BYTES: usize = 16 * 1024 * 1024;

    fn total_decoded_bytes(&self) -> usize {
        self.entries
            .iter()
            .fold(0usize, |acc, entry| acc.saturating_add(entry.decoded_bytes))
    }

    fn pending_bytes(&self) -> usize {
        self.pending.iter().fold(0usize, |acc, (_, entry)| {
            acc.saturating_add(entry.data.len())
        })
    }

    pub(super) fn drain_evicted(&mut self) -> Vec<Arc<gpui::RenderImage>> {
        std::mem::take(&mut self.evicted)
    }

    pub(super) fn drain_all(&mut self) -> Vec<Arc<gpui::RenderImage>> {
        self.pending.clear();
        let mut all = std::mem::take(&mut self.evicted);
        all.extend(self.entries.drain(..).map(|entry| entry.image));
        all
    }

    pub(super) fn evict_all(&mut self) {
        self.pending.clear();
        self.evicted
            .extend(self.entries.drain(..).map(|entry| entry.image));
    }

    pub(super) fn remove_pane(&mut self, pane_id: &str) {
        self.pending.retain(|((p, _, _), _)| p != pane_id);
        let mut retained = VecDeque::with_capacity(self.entries.len());
        while let Some(entry) = self.entries.pop_front() {
            if entry.key.0 == pane_id {
                self.evicted.push(entry.image);
            } else {
                retained.push_back(entry);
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
        let index = self.entries.iter().rposition(|entry| {
            entry.key.0 == pane_id && entry.key.1 == image_id && entry.key.2 == generation
        })?;
        if index + 1 < self.entries.len() {
            let entry = self.entries.remove(index)?;
            self.entries.push_back(entry);
        }
        self.entries.back().map(|entry| entry.image.clone())
    }

    pub(super) fn has(&self, pane_id: &str, image_id: u32, generation: u64) -> bool {
        self.entries.iter().any(|entry| {
            entry.key.0 == pane_id && entry.key.1 == image_id && entry.key.2 == generation
        })
    }

    pub(super) fn insert_decoded(
        &mut self,
        pane_id: &str,
        image_id: u32,
        generation: u64,
        decoded: DecodedRenderImage,
    ) -> bool {
        if decoded.decoded_bytes > Self::MAX_TOTAL_DECODED_BYTES {
            return false;
        }
        if self.get(pane_id, image_id, generation).is_some() {
            return false;
        }
        let key = (pane_id.to_owned(), image_id, generation);
        let mut retained = VecDeque::with_capacity(self.entries.len() + 1);
        while let Some(entry) = self.entries.pop_front() {
            if entry.key == key {
                self.evicted.push(entry.image);
            } else {
                retained.push_back(entry);
            }
        }
        self.entries = retained;
        self.entries.push_back(CachedImageEntry {
            key,
            image: decoded.image,
            decoded_bytes: decoded.decoded_bytes,
        });
        while self.entries.len() > Self::MAX_IMAGES
            || (self.entries.len() > 1
                && self.total_decoded_bytes() > Self::MAX_TOTAL_DECODED_BYTES)
        {
            if let Some(evicted) = self.entries.pop_front() {
                self.evicted.push(evicted.image);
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
        let Some(decoded) = decode_png_to_render_image(png_bytes) else {
            return false;
        };
        self.insert_decoded(pane_id, image_id, generation, decoded)
    }

    pub(super) fn assemble_chunk(
        &mut self,
        chunk: corvid_protocol::wire::TerminalImage,
    ) -> Option<((String, u32, u64), Vec<u8>)> {
        let total = chunk.total_bytes as usize;
        let offset = chunk.offset as usize;
        let chunk_len = chunk.png_chunk.len();
        if total == 0
            || chunk_len == 0
            || total > corvid_protocol::TERMINAL_IMAGE_MAX_BYTES
            || offset.saturating_add(chunk_len) > total
        {
            return None;
        }
        let key = (chunk.pane_id, chunk.image_id, chunk.image_generation);
        if self.has(&key.0, key.1, key.2) {
            self.pending.retain(|(existing, _)| existing != &key);
            return None;
        }
        if offset == 0 && chunk_len == total {
            self.pending.retain(|(existing, _)| existing != &key);
            return Some((key, chunk.png_chunk));
        }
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
                return None;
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
        if new_len > Self::MAX_PENDING_BYTES {
            return None;
        }
        while !self.pending.is_empty()
            && (self.pending.len() >= Self::MAX_PENDING
                || self.pending_bytes().saturating_add(new_len) > Self::MAX_PENDING_BYTES)
        {
            self.pending.pop_front();
        }
        if new_len > entry.data.len() {
            entry.data.resize(new_len, 0);
        }
        entry.data[offset..end].copy_from_slice(&chunk.png_chunk);
        entry.record_range(offset, end);
        if entry.is_complete() {
            return Some((key, entry.data));
        }
        self.pending.push_back((key, entry));
        None
    }

    #[cfg(test)]
    pub(super) fn ingest_chunk(&mut self, chunk: corvid_protocol::wire::TerminalImage) -> bool {
        let Some(((pane_id, image_id, generation), png_bytes)) = self.assemble_chunk(chunk) else {
            return false;
        };
        let Some(decoded) = decode_png_to_render_image(&png_bytes) else {
            return false;
        };
        self.insert_decoded(&pane_id, image_id, generation, decoded)
    }
}

pub(super) fn decode_png_to_render_image(png_bytes: &[u8]) -> Option<DecodedRenderImage> {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(corvid_protocol::TERMINAL_IMAGE_MAX_DIMENSION);
    limits.max_image_height = Some(corvid_protocol::TERMINAL_IMAGE_MAX_DIMENSION);
    // Allow modest parser/zlib headroom above the decoded RGBA8 cap while blocking
    // 16-bit 4096x4096 (~128 MiB) or compressed metadata bombs.
    limits.max_alloc =
        Some((corvid_protocol::TERMINAL_IMAGE_MAX_DECODED_BYTES + 4 * 1024 * 1024) as u64);

    let mut dim_reader =
        image::ImageReader::with_format(std::io::Cursor::new(png_bytes), image::ImageFormat::Png);
    dim_reader.limits(limits.clone());
    let (w, h) = dim_reader.into_dimensions().ok()?;
    let pixel_bytes = usize::try_from(w)
        .ok()?
        .checked_mul(usize::try_from(h).ok()?)?
        .checked_mul(4)?;
    if w == 0
        || h == 0
        || w > corvid_protocol::TERMINAL_IMAGE_MAX_DIMENSION
        || h > corvid_protocol::TERMINAL_IMAGE_MAX_DIMENSION
        || pixel_bytes > corvid_protocol::TERMINAL_IMAGE_MAX_DECODED_BYTES
    {
        return None;
    }

    let mut reader =
        image::ImageReader::with_format(std::io::Cursor::new(png_bytes), image::ImageFormat::Png);
    reader.limits(limits);
    let img = reader.decode().ok()?;
    let mut rgba = img.into_rgba8();
    if rgba.width() == 0
        || rgba.height() == 0
        || rgba.width() > corvid_protocol::TERMINAL_IMAGE_MAX_DIMENSION
        || rgba.height() > corvid_protocol::TERMINAL_IMAGE_MAX_DIMENSION
        || rgba.len() > corvid_protocol::TERMINAL_IMAGE_MAX_DECODED_BYTES
    {
        return None;
    }
    let decoded_bytes = rgba.len();
    for pixel in rgba.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Some(DecodedRenderImage {
        image: Arc::new(gpui::RenderImage::new(vec![image::Frame::new(rgba)])),
        decoded_bytes,
    })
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

    fn synthetic_ihdr_png(width: u32, height: u32) -> Vec<u8> {
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        png.extend_from_slice(&(ihdr.len() as u32).to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&ihdr);
        let crc = crc32_ieee(&png[12..]);
        png.extend_from_slice(&crc.to_be_bytes());
        png
    }

    #[test]
    fn rejects_oversized_png_dimensions_before_decoding() {
        let png = synthetic_ihdr_png(corvid_protocol::TERMINAL_IMAGE_MAX_DIMENSION + 1, 1);
        assert!(decode_png_to_render_image(&png).is_none());
    }

    #[test]
    fn rejects_png_exceeding_decoded_byte_budget() {
        let png = synthetic_ihdr_png(4096, 2049);
        assert!(decode_png_to_render_image(&png).is_none());
    }

    #[test]
    fn evicts_cached_images_when_decoded_byte_budget_is_exceeded() {
        let template = decode_png_to_render_image(&test_png()).unwrap();
        let mut cache = TerminalImageCache::default();
        let chunk_bytes = 32 * 1024 * 1024;
        for id in 1..=5u32 {
            assert!(cache.insert_decoded(
                "p1",
                id,
                1,
                DecodedRenderImage {
                    image: Arc::clone(&template.image),
                    decoded_bytes: chunk_bytes,
                },
            ));
        }
        assert!(!cache.has("p1", 1, 1));
        assert!(cache.has("p1", 2, 1));
        assert!(cache.has("p1", 5, 1));
        assert_eq!(cache.drain_evicted().len(), 1);
        assert!(cache.total_decoded_bytes() <= TerminalImageCache::MAX_TOTAL_DECODED_BYTES);
        assert!(!cache.insert_decoded(
            "p1",
            99,
            1,
            DecodedRenderImage {
                image: template.image,
                decoded_bytes: TerminalImageCache::MAX_TOTAL_DECODED_BYTES + 1,
            },
        ));
    }

    #[test]
    fn bounds_pending_chunk_allocations_lazily_and_evicts_oldest() {
        let mut cache = TerminalImageCache::default();
        let total = corvid_protocol::TERMINAL_IMAGE_MAX_BYTES;
        assert!(
            cache
                .assemble_chunk(corvid_protocol::wire::TerminalImage {
                    pane_id: "p1".into(),
                    image_id: 1,
                    image_generation: 1,
                    width: 1,
                    height: 1,
                    total_bytes: total as u32,
                    offset: 0,
                    png_chunk: vec![1],
                })
                .is_none()
        );
        assert_eq!(cache.pending_bytes(), 1);

        let tail_offset = (total - 1) as u32;
        for id in 2..=7u32 {
            assert!(
                cache
                    .assemble_chunk(corvid_protocol::wire::TerminalImage {
                        pane_id: "p1".into(),
                        image_id: id,
                        image_generation: 1,
                        width: 1,
                        height: 1,
                        total_bytes: total as u32,
                        offset: tail_offset,
                        png_chunk: vec![id as u8],
                    })
                    .is_none()
            );
            assert!(cache.pending_bytes() <= TerminalImageCache::MAX_PENDING_BYTES);
        }
        assert!(
            !cache
                .pending
                .iter()
                .any(|((_, id, _), _)| *id == 1 || *id == 2)
        );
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
