use cosmic_text::{Attrs, Buffer, Color, Family, FontSystem, Metrics, Shaping, SwashCache};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixelClip {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

/// Framework-neutral software canvas targeting a double-buffered BGRA8 slice.
pub struct OffscreenCanvas<'a> {
    buf: &'a mut [u8],
    width: i32,
    height: i32,
    stride: usize,
    clip: PixelClip,
}

impl<'a> OffscreenCanvas<'a> {
    pub fn new(buf: &'a mut [u8], width: u32, height: u32, stride_bytes: u32) -> Self {
        let w = i32::try_from(width).unwrap_or(i32::MAX);
        let h = i32::try_from(height).unwrap_or(i32::MAX);
        Self {
            buf,
            width: w,
            height: h,
            stride: stride_bytes as usize,
            clip: PixelClip {
                x0: 0,
                y0: 0,
                x1: w,
                y1: h,
            },
        }
    }

    pub fn width(&self) -> u32 {
        self.width.max(0) as u32
    }

    pub fn height(&self) -> u32 {
        self.height.max(0) as u32
    }

    pub fn with_clip(&mut self, x: i32, y: i32, w: i32, h: i32, draw: impl FnOnce(&mut Self)) {
        let prev = self.clip;
        self.clip = PixelClip {
            x0: prev.x0.max(x),
            y0: prev.y0.max(y),
            x1: prev.x1.min(x.saturating_add(w)),
            y1: prev.y1.min(y.saturating_add(h)),
        };
        draw(self);
        self.clip = prev;
    }

    pub fn clear(&mut self, rgb: u32) {
        let [b, g, r] = [
            (rgb & 0xff) as u8,
            ((rgb >> 8) & 0xff) as u8,
            ((rgb >> 16) & 0xff) as u8,
        ];
        for y in 0..self.height as usize {
            let row_start = y.saturating_mul(self.stride);
            let row_end = row_start
                .saturating_add((self.width as usize).saturating_mul(4))
                .min(self.buf.len());
            if row_start >= self.buf.len() {
                break;
            }
            for px in self.buf[row_start..row_end].as_chunks_mut::<4>().0 {
                px[0] = b;
                px[1] = g;
                px[2] = r;
                px[3] = 255;
            }
        }
    }

    #[inline]
    pub fn blend_pixel(&mut self, x: i32, y: i32, rgb: u32, alpha: u8) {
        if alpha == 0
            || x < self.clip.x0
            || x >= self.clip.x1
            || y < self.clip.y0
            || y >= self.clip.y1
        {
            return;
        }
        let idx = (y as usize)
            .saturating_mul(self.stride)
            .saturating_add((x as usize).saturating_mul(4));
        if idx + 4 > self.buf.len() {
            return;
        }
        let sr = (rgb >> 16) & 0xff;
        let sg = (rgb >> 8) & 0xff;
        let sb = rgb & 0xff;
        if alpha == 255 {
            self.buf[idx] = sb as u8;
            self.buf[idx + 1] = sg as u8;
            self.buf[idx + 2] = sr as u8;
            self.buf[idx + 3] = 255;
        } else {
            let a = u32::from(alpha);
            let inv = 255 - a;
            self.buf[idx] = ((sb * a + u32::from(self.buf[idx]) * inv) / 255) as u8;
            self.buf[idx + 1] = ((sg * a + u32::from(self.buf[idx + 1]) * inv) / 255) as u8;
            self.buf[idx + 2] = ((sr * a + u32::from(self.buf[idx + 2]) * inv) / 255) as u8;
            self.buf[idx + 3] = 255;
        }
    }

    pub fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: u32, alpha: u8) {
        if alpha == 0 || w <= 0 || h <= 0 {
            return;
        }
        let x0 = x.max(self.clip.x0);
        let y0 = y.max(self.clip.y0);
        let x1 = x.saturating_add(w).min(self.clip.x1);
        let y1 = y.saturating_add(h).min(self.clip.y1);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        for py in y0..y1 {
            if alpha == 255 {
                let [b, g, r] = [
                    (rgb & 0xff) as u8,
                    ((rgb >> 8) & 0xff) as u8,
                    ((rgb >> 16) & 0xff) as u8,
                ];
                let start = (py as usize)
                    .saturating_mul(self.stride)
                    .saturating_add((x0 as usize).saturating_mul(4));
                let end = (py as usize)
                    .saturating_mul(self.stride)
                    .saturating_add((x1 as usize).saturating_mul(4))
                    .min(self.buf.len());
                if start >= end {
                    continue;
                }
                for px in self.buf[start..end].as_chunks_mut::<4>().0 {
                    px[0] = b;
                    px[1] = g;
                    px[2] = r;
                    px[3] = 255;
                }
            } else {
                for px in x0..x1 {
                    self.blend_pixel(px, py, rgb, alpha);
                }
            }
        }
    }

    pub fn stroke_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: u32, alpha: u8) {
        if w <= 0 || h <= 0 {
            return;
        }
        self.fill_rect(x, y, w, 1, rgb, alpha);
        if h > 1 {
            self.fill_rect(x, y + h - 1, w, 1, rgb, alpha);
        }
        if h > 2 {
            self.fill_rect(x, y + 1, 1, h - 2, rgb, alpha);
            if w > 1 {
                self.fill_rect(x + w - 1, y + 1, 1, h - 2, rgb, alpha);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn fill_rounded_rect(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        r: i32,
        rgb: u32,
        alpha: u8,
    ) {
        if r <= 0 || w < r * 2 || h < r * 2 {
            self.fill_rect(x, y, w, h, rgb, alpha);
            return;
        }
        self.fill_rect(x + r, y, w - r * 2, h, rgb, alpha);
        self.fill_rect(x, y + r, r, h - r * 2, rgb, alpha);
        self.fill_rect(x + w - r, y + r, r, h - r * 2, rgb, alpha);
        let r2 = r * r;
        for dy in 0..r {
            for dx in 0..r {
                let cx = r - 1 - dx;
                let cy = r - 1 - dy;
                if cx * cx + cy * cy <= r2 {
                    self.blend_pixel(x + dx, y + dy, rgb, alpha);
                    self.blend_pixel(x + w - 1 - dx, y + dy, rgb, alpha);
                    self.blend_pixel(x + dx, y + h - 1 - dy, rgb, alpha);
                    self.blend_pixel(x + w - 1 - dx, y + h - 1 - dy, rgb, alpha);
                }
            }
        }
    }

    pub fn draw_hline(&mut self, x: i32, y: i32, w: i32, rgb: u32, alpha: u8) {
        self.fill_rect(x, y, w, 1, rgb, alpha);
    }

    pub fn draw_vline(&mut self, x: i32, y: i32, h: i32, rgb: u32, alpha: u8) {
        self.fill_rect(x, y, 1, h, rgb, alpha);
    }
}

pub fn mix_rgb(a: u32, b: u32, t_b_255: u32) -> u32 {
    let inv = 255 - t_b_255.min(255);
    let t = t_b_255.min(255);
    let r = (((a >> 16) & 0xff) * inv + ((b >> 16) & 0xff) * t) / 255;
    let g = (((a >> 8) & 0xff) * inv + ((b >> 8) & 0xff) * t) / 255;
    let bl = ((a & 0xff) * inv + (b & 0xff) * t) / 255;
    (r << 16) | (g << 8) | bl
}

/// Text rasterizer backed by `cosmic-text` with full Unicode/CJK fallback and a
/// tiny 5x7 ASCII bitmap fallback for fontless headless containers.
pub struct TextRenderer {
    font_system: FontSystem,
    swash_cache: SwashCache,
    has_fonts: bool,
}

impl Default for TextRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl TextRenderer {
    pub fn new() -> Self {
        let font_system = FontSystem::new();
        let has_fonts = font_system.db().faces().next().is_some();
        Self {
            font_system,
            swash_cache: SwashCache::new(),
            has_fonts,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_text(
        &mut self,
        canvas: &mut OffscreenCanvas<'_>,
        x: i32,
        y: i32,
        text: &str,
        font_size_px: f32,
        line_height_px: f32,
        rgb: u32,
        monospace: bool,
    ) -> i32 {
        if text.is_empty() {
            return 0;
        }
        if !self.has_fonts {
            return draw_bitmap_fallback(canvas, x, y, text, rgb);
        }
        let metrics = Metrics::new(
            font_size_px.max(8.0),
            line_height_px.max(font_size_px + 2.0),
        );
        let mut buffer = Buffer::new(&mut self.font_system, metrics);
        buffer.set_size(Some(4096.0), Some(line_height_px * 2.0));
        let family = if monospace {
            Family::Monospace
        } else {
            Family::SansSerif
        };
        let attrs = Attrs::new().family(family);
        buffer.set_text(text, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut self.font_system, false);

        let color = Color::rgb(
            ((rgb >> 16) & 0xff) as u8,
            ((rgb >> 8) & 0xff) as u8,
            (rgb & 0xff) as u8,
        );
        let mut max_w: f32 = 0.0;
        for run in buffer.layout_runs() {
            max_w = max_w.max(run.line_w);
        }
        buffer.draw(
            &mut self.font_system,
            &mut self.swash_cache,
            color,
            |px, py, _w, _h, c| {
                let c_rgb = (u32::from(c.r()) << 16) | (u32::from(c.g()) << 8) | u32::from(c.b());
                canvas.blend_pixel(x.saturating_add(px), y.saturating_add(py), c_rgb, c.a());
            },
        );
        max_w.ceil() as i32
    }

    pub fn measure_text(&mut self, text: &str, font_size_px: f32, monospace: bool) -> i32 {
        if text.is_empty() {
            return 0;
        }
        if !self.has_fonts {
            return (text.chars().count() as i32).saturating_mul(6);
        }
        let metrics = Metrics::new(font_size_px.max(8.0), (font_size_px + 4.0).max(12.0));
        let mut buffer = Buffer::new(&mut self.font_system, metrics);
        buffer.set_size(Some(4096.0), Some(64.0));
        let family = if monospace {
            Family::Monospace
        } else {
            Family::SansSerif
        };
        let attrs = Attrs::new().family(family);
        buffer.set_text(text, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut self.font_system, false);
        buffer
            .layout_runs()
            .fold(0.0_f32, |acc, run| acc.max(run.line_w))
            .ceil() as i32
    }
}

fn draw_bitmap_fallback(
    canvas: &mut OffscreenCanvas<'_>,
    x: i32,
    y: i32,
    text: &str,
    rgb: u32,
) -> i32 {
    let mut cx = x;
    for ch in text.chars() {
        let bits = ascii_glyph_5x7(ch);
        for (row, &mask) in bits.iter().enumerate() {
            for col in 0..5 {
                if (mask & (1 << (4 - col))) != 0 {
                    canvas.blend_pixel(cx + col, y + 3 + row as i32, rgb, 255);
                }
            }
        }
        cx += 6;
    }
    cx - x
}

fn ascii_glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        ' ' => [0; 7],
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        ':' => [0x00, 0x04, 0x04, 0x00, 0x04, 0x04, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x04],
        '-' => [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
        '/' => [0x01, 0x01, 0x02, 0x04, 0x08, 0x10, 0x10],
        _ => [0x1F, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1F],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offscreen_canvas_clears_and_renders_rects_and_text() {
        let width = 128;
        let height = 48;
        let stride = width * 4;
        let mut buf = vec![0u8; (stride * height) as usize];
        let mut canvas = OffscreenCanvas::new(&mut buf, width, height, stride);
        canvas.clear(0x102030);
        assert_eq!(&canvas.buf[0..4], &[0x30, 0x20, 0x10, 0xff]);
        canvas.fill_rounded_rect(4, 4, 40, 20, 4, 0x4488cc, 255);
        let mut text = TextRenderer::new();
        let adv = text.draw_text(
            &mut canvas,
            10,
            8,
            "src/main.rs:10",
            13.0,
            18.0,
            0xffffff,
            true,
        );
        assert!(adv > 0);
        let non_bg = buf
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| **px != [0x30, 0x20, 0x10, 0xff])
            .count();
        assert!(non_bg > 50);
    }
}
