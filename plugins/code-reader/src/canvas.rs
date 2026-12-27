use cosmic_text::{
    Attrs, Buffer, Color, Family, FontSystem, Metrics, Shaping, SwashCache, Weight, Wrap,
};
use tiny_skia::{
    FillRule, GradientStop, LineCap, LineJoin, LinearGradient, Paint, Path, PathBuilder, Pixmap,
    PixmapMut, Point, RadialGradient, Rect, Shader, SpreadMode, Stroke, Transform,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixelClip {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

#[inline]
fn bgra_skia_color(rgb: u32, alpha: u8) -> tiny_skia::Color {
    let r = ((rgb >> 16) & 0xff) as u8;
    let g = ((rgb >> 8) & 0xff) as u8;
    let b = (rgb & 0xff) as u8;
    // tiny-skia assumes RGBA byte order; swapping R and B writes premultiplied BGRA8 directly.
    tiny_skia::Color::from_rgba8(b, g, r, alpha)
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<Path> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let radius = r.clamp(0.0, w.min(h) * 0.5);
    if radius <= 0.01 {
        let rect = Rect::from_xywh(x, y, w, h)?;
        return Some(PathBuilder::from_rect(rect));
    }
    // Cubic Bezier approximation of a quarter-circle arc: (4/3) * (sqrt(2) - 1).
    let k = radius * 0.552_284_8;
    let x1 = x + w;
    let y1 = y + h;
    let mut pb = PathBuilder::new();
    pb.move_to(x + radius, y);
    pb.line_to(x1 - radius, y);
    pb.cubic_to(x1 - radius + k, y, x1, y + radius - k, x1, y + radius);
    pb.line_to(x1, y1 - radius);
    pb.cubic_to(x1, y1 - radius + k, x1 - radius + k, y1, x1 - radius, y1);
    pb.line_to(x + radius, y1);
    pb.cubic_to(x + radius - k, y1, x, y1 - radius + k, x, y1 - radius);
    pb.line_to(x, y + radius);
    pb.cubic_to(x, y + radius - k, x + radius - k, y, x + radius, y);
    pb.close();
    pb.finish()
}

/// Framework-neutral software canvas targeting a double-buffered BGRA8 slice.
/// Uses `tiny-skia` for anti-aliased vector shapes directly in premultiplied BGRA8.
pub struct OffscreenCanvas<'a> {
    buf: &'a mut [u8],
    width: i32,
    height: i32,
    stride: usize,
    clip: PixelClip,
    scale: f32,
}

impl<'a> OffscreenCanvas<'a> {
    pub fn new(buf: &'a mut [u8], width: u32, height: u32, stride_bytes: u32) -> Self {
        Self::new_scaled(buf, width, height, stride_bytes, 1.0)
    }

    pub fn new_scaled(
        buf: &'a mut [u8],
        width: u32,
        height: u32,
        stride_bytes: u32,
        scale_factor: f32,
    ) -> Self {
        let w = i32::try_from(width).unwrap_or(i32::MAX);
        let h = i32::try_from(height).unwrap_or(i32::MAX);
        let scale = if scale_factor.is_finite() {
            scale_factor.max(1.0)
        } else {
            1.0
        };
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
            scale,
        }
    }

    pub fn scale(&self) -> f32 {
        self.scale
    }

    pub fn width(&self) -> u32 {
        self.width.max(0) as u32
    }

    pub fn height(&self) -> u32 {
        self.height.max(0) as u32
    }

    pub fn logical_width(&self) -> u32 {
        ((self.width.max(0) as f32) / self.scale).round().max(1.0) as u32
    }

    pub fn logical_height(&self) -> u32 {
        ((self.height.max(0) as f32) / self.scale).round().max(1.0) as u32
    }

    pub fn clip(&self) -> PixelClip {
        self.clip
    }

    pub fn with_clip(&mut self, x: i32, y: i32, w: i32, h: i32, draw: impl FnOnce(&mut Self)) {
        let prev = self.clip;
        let s = self.scale;
        let px0 = (x as f32 * s).floor() as i32;
        let py0 = (y as f32 * s).floor() as i32;
        let px1 = (x.saturating_add(w) as f32 * s).ceil() as i32;
        let py1 = (y.saturating_add(h) as f32 * s).ceil() as i32;
        self.clip = PixelClip {
            x0: prev.x0.max(px0),
            y0: prev.y0.max(py0),
            x1: prev.x1.min(px1),
            y1: prev.y1.min(py1),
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

    #[inline]
    fn blend_premul_bgra(&mut self, x: i32, y: i32, b: u8, g: u8, r: u8, a: u8) {
        if a == 0 || x < self.clip.x0 || x >= self.clip.x1 || y < self.clip.y0 || y >= self.clip.y1
        {
            return;
        }
        let idx = (y as usize)
            .saturating_mul(self.stride)
            .saturating_add((x as usize).saturating_mul(4));
        if idx + 4 > self.buf.len() {
            return;
        }
        if a == 255 {
            self.buf[idx] = b;
            self.buf[idx + 1] = g;
            self.buf[idx + 2] = r;
            self.buf[idx + 3] = 255;
        } else {
            let inv = 255 - u32::from(a);
            self.buf[idx] =
                (u32::from(b) + (u32::from(self.buf[idx]) * inv + 127) / 255).min(255) as u8;
            self.buf[idx + 1] =
                (u32::from(g) + (u32::from(self.buf[idx + 1]) * inv + 127) / 255).min(255) as u8;
            self.buf[idx + 2] =
                (u32::from(r) + (u32::from(self.buf[idx + 2]) * inv + 127) / 255).min(255) as u8;
            self.buf[idx + 3] = 255;
        }
    }

    fn is_tightly_packed(&self) -> bool {
        self.width > 0 && self.height > 0 && self.stride == (self.width as usize).saturating_mul(4)
    }

    fn paint_path(
        &mut self,
        path: &Path,
        bounds: PixelClip,
        stroke: Option<&Stroke>,
        rgb: u32,
        alpha: u8,
    ) {
        if alpha == 0 {
            return;
        }
        let mut paint = Paint::default();
        paint.set_color(bgra_skia_color(rgb, alpha));
        paint.anti_alias = true;
        self.paint_path_with_paint(path, bounds, stroke, &paint);
    }

    fn paint_path_with_paint(
        &mut self,
        path: &Path,
        bounds: PixelClip,
        stroke: Option<&Stroke>,
        paint: &Paint<'_>,
    ) {
        let cx0 = bounds.x0.max(self.clip.x0).max(0);
        let cy0 = bounds.y0.max(self.clip.y0).max(0);
        let cx1 = bounds.x1.min(self.clip.x1).min(self.width);
        let cy1 = bounds.y1.min(self.clip.y1).min(self.height);
        if cx0 >= cx1 || cy0 >= cy1 {
            return;
        }

        let fully_inside_clip = bounds.x0 >= self.clip.x0
            && bounds.y0 >= self.clip.y0
            && bounds.x1 <= self.clip.x1
            && bounds.y1 <= self.clip.y1;

        if self.is_tightly_packed()
            && fully_inside_clip
            && let Some(mut pixmap) =
                PixmapMut::from_bytes(self.buf, self.width as u32, self.height as u32)
        {
            if let Some(stroke) = stroke {
                pixmap.stroke_path(path, paint, stroke, Transform::identity(), None);
            } else {
                pixmap.fill_path(path, paint, FillRule::Winding, Transform::identity(), None);
            }
            return;
        }

        let cw = (cx1 - cx0) as u32;
        let ch = (cy1 - cy0) as u32;
        let Some(mut scratch) = Pixmap::new(cw, ch) else {
            return;
        };
        let transform = Transform::from_translate(-(cx0 as f32), -(cy0 as f32));
        if let Some(stroke) = stroke {
            scratch.stroke_path(path, paint, stroke, transform, None);
        } else {
            scratch.fill_path(path, paint, FillRule::Winding, transform, None);
        }
        let data = scratch.data();
        for sy in 0..ch as usize {
            let row = sy * cw as usize * 4;
            for sx in 0..cw as usize {
                let i = row + sx * 4;
                let a = data[i + 3];
                if a != 0 {
                    self.blend_premul_bgra(
                        cx0 + sx as i32,
                        cy0 + sy as i32,
                        data[i],
                        data[i + 1],
                        data[i + 2],
                        a,
                    );
                }
            }
        }
    }

    fn paint_shader_path(&mut self, path: &Path, bounds: PixelClip, shader: Shader<'_>) {
        let paint = Paint {
            shader,
            anti_alias: true,
            ..Paint::default()
        };
        self.paint_path_with_paint(path, bounds, None, &paint);
    }

    /// Paints a smooth elliptical radial glow using `tiny-skia` shaders directly in BGRA8.
    #[allow(clippy::too_many_arguments)]
    pub fn fill_radial_glow(
        &mut self,
        cx: f32,
        cy: f32,
        rx: f32,
        ry: f32,
        rgb: u32,
        center_alpha: u8,
    ) {
        let s = self.scale;
        let cx = cx * s;
        let cy = cy * s;
        let rx = rx * s;
        let ry = ry * s;
        if center_alpha == 0 || rx <= 1.0 || ry <= 1.0 {
            return;
        }
        let Some(rect) = Rect::from_xywh(cx - rx, cy - ry, rx * 2.0, ry * 2.0) else {
            return;
        };
        let path = PathBuilder::from_rect(rect);
        let stops = vec![
            GradientStop::new(0.0, bgra_skia_color(rgb, center_alpha)),
            GradientStop::new(0.55, bgra_skia_color(rgb, center_alpha / 3)),
            GradientStop::new(1.0, bgra_skia_color(rgb, 0)),
        ];
        let transform = Transform::from_row(rx, 0.0, 0.0, ry, cx, cy);
        let Some(shader) = RadialGradient::new(
            Point::from_xy(0.0, 0.0),
            0.0,
            Point::from_xy(0.0, 0.0),
            1.0,
            stops,
            SpreadMode::Pad,
            transform,
        ) else {
            return;
        };
        let bounds = PixelClip {
            x0: (cx - rx).floor() as i32,
            y0: (cy - ry).floor() as i32,
            x1: (cx + rx).ceil() as i32,
            y1: (cy + ry).ceil() as i32,
        };
        self.paint_shader_path(&path, bounds, shader);
    }

    /// Paints a smooth vertical or horizontal linear gradient inside a rounded rectangle.
    #[allow(clippy::too_many_arguments)]
    pub fn fill_linear_gradient_rounded_rect(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        r: i32,
        horizontal: bool,
        start_rgb: u32,
        start_alpha: u8,
        end_rgb: u32,
        end_alpha: u8,
    ) {
        if w <= 0 || h <= 0 || (start_alpha == 0 && end_alpha == 0) {
            return;
        }
        let s = self.scale;
        let sx = (x as f32 * s).round();
        let sy = (y as f32 * s).round();
        let sw = (w as f32 * s).round().max(1.0);
        let sh = (h as f32 * s).round().max(1.0);
        let sr = (r.max(0) as f32) * s;
        let Some(path) = rounded_rect_path(sx, sy, sw, sh, sr) else {
            return;
        };
        let (p0, p1) = if horizontal {
            (Point::from_xy(sx, sy), Point::from_xy(sx + sw, sy))
        } else {
            (Point::from_xy(sx, sy), Point::from_xy(sx, sy + sh))
        };
        let stops = vec![
            GradientStop::new(0.0, bgra_skia_color(start_rgb, start_alpha)),
            GradientStop::new(1.0, bgra_skia_color(end_rgb, end_alpha)),
        ];
        let Some(shader) =
            LinearGradient::new(p0, p1, stops, SpreadMode::Pad, Transform::identity())
        else {
            return;
        };
        let bounds = PixelClip {
            x0: sx.floor() as i32 - 1,
            y0: sy.floor() as i32 - 1,
            x1: (sx + sw).ceil() as i32 + 1,
            y1: (sy + sh).ceil() as i32 + 1,
        };
        self.paint_shader_path(&path, bounds, shader);
    }

    /// Paints a subtle 3-layer soft elevation shadow around a rounded rectangle.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_soft_shadow(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        r: i32,
        spread: i32,
        offset_y: i32,
        rgb: u32,
        max_alpha: u8,
    ) {
        if w <= 0 || h <= 0 || max_alpha == 0 || spread <= 0 {
            return;
        }
        let layers = [
            (spread, max_alpha / 5),
            ((spread * 2) / 3, max_alpha / 3),
            ((spread / 3).max(1), (max_alpha * 2) / 3),
        ];
        for (pad, alpha) in layers {
            if alpha == 0 {
                continue;
            }
            self.fill_rounded_rect(
                x - pad,
                y + offset_y - pad / 2,
                w + pad * 2,
                h + pad * 2,
                r + pad,
                rgb,
                alpha,
            );
        }
    }

    /// Paints a subtle horizontal specular highlight fading from 0 -> alpha -> 0.
    pub fn draw_top_specular_edge(&mut self, x: i32, y: i32, w: i32, r: i32, rgb: u32, alpha: u8) {
        let inset = r.max(2);
        let ew = w - inset * 2;
        if ew <= 4 || alpha == 0 {
            return;
        }
        let s = self.scale;
        let sx = (x + inset) as f32 * s;
        let sy = (y + 1) as f32 * s;
        let sew = ew as f32 * s;
        let seh = s.max(1.0);
        let Some(rect) = Rect::from_xywh(sx, sy, sew, seh) else {
            return;
        };
        let path = PathBuilder::from_rect(rect);
        let stops = vec![
            GradientStop::new(0.0, bgra_skia_color(rgb, 0)),
            GradientStop::new(0.5, bgra_skia_color(rgb, alpha)),
            GradientStop::new(1.0, bgra_skia_color(rgb, 0)),
        ];
        let Some(shader) = LinearGradient::new(
            Point::from_xy(sx, sy),
            Point::from_xy(sx + sew, sy),
            stops,
            SpreadMode::Pad,
            Transform::identity(),
        ) else {
            return;
        };
        let bounds = PixelClip {
            x0: sx.floor() as i32 - 1,
            y0: sy.floor() as i32 - 1,
            x1: (sx + sew).ceil() as i32 + 1,
            y1: (sy + seh).ceil() as i32 + 1,
        };
        self.paint_shader_path(&path, bounds, shader);
    }

    pub fn fill_rect(&mut self, x: i32, y: i32, w: i32, h: i32, rgb: u32, alpha: u8) {
        if alpha == 0 || w <= 0 || h <= 0 {
            return;
        }
        let s = self.scale;
        let px = (x as f32 * s).round() as i32;
        let py = (y as f32 * s).round() as i32;
        let pw = (w as f32 * s).round().max(1.0) as i32;
        let ph = (h as f32 * s).round().max(1.0) as i32;
        let x0 = px.max(self.clip.x0);
        let y0 = py.max(self.clip.y0);
        let x1 = px.saturating_add(pw).min(self.clip.x1);
        let y1 = py.saturating_add(ph).min(self.clip.y1);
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
        if alpha == 0 || w <= 0 || h <= 0 {
            return;
        }
        if r <= 0 {
            self.fill_rect(x, y, w, h, rgb, alpha);
            return;
        }
        let s = self.scale;
        let sx = (x as f32 * s).round();
        let sy = (y as f32 * s).round();
        let sw = (w as f32 * s).round().max(1.0);
        let sh = (h as f32 * s).round().max(1.0);
        let sr = (r as f32) * s;
        let Some(path) = rounded_rect_path(sx, sy, sw, sh, sr) else {
            return;
        };
        let bounds = PixelClip {
            x0: sx.floor() as i32 - 1,
            y0: sy.floor() as i32 - 1,
            x1: (sx + sw).ceil() as i32 + 1,
            y1: (sy + sh).ceil() as i32 + 1,
        };
        self.paint_path(&path, bounds, None, rgb, alpha);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn stroke_rounded_rect(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        r: f32,
        stroke_width: f32,
        rgb: u32,
        alpha: u8,
    ) {
        if alpha == 0 || w <= 0 || h <= 0 || stroke_width <= 0.0 {
            return;
        }
        let s = self.scale;
        let sx = (x as f32 * s).round();
        let sy = (y as f32 * s).round();
        let pw = (w as f32 * s).round().max(1.0);
        let ph = (h as f32 * s).round().max(1.0);
        let pr = r * s;
        let pstroke = (stroke_width * s).max(1.0);
        let inset = pstroke * 0.5;
        let sw = (pw - pstroke).max(0.0);
        let sh = (ph - pstroke).max(0.0);
        if sw <= 0.0 || sh <= 0.0 {
            self.fill_rounded_rect(x, y, w, h, r.round() as i32, rgb, alpha);
            return;
        }
        let Some(path) = rounded_rect_path(sx + inset, sy + inset, sw, sh, (pr - inset).max(0.0))
        else {
            return;
        };
        let stroke = Stroke {
            width: pstroke,
            ..Stroke::default()
        };
        let pad = pstroke.ceil() as i32 + 1;
        let bounds = PixelClip {
            x0: (sx.floor() as i32).saturating_sub(pad),
            y0: (sy.floor() as i32).saturating_sub(pad),
            x1: (sx + pw).ceil() as i32 + pad,
            y1: (sy + ph).ceil() as i32 + pad,
        };
        self.paint_path(&path, bounds, Some(&stroke), rgb, alpha);
    }

    pub fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, rgb: u32, alpha: u8) {
        let s = self.scale;
        let cx = cx * s;
        let cy = cy * s;
        let r = r * s;
        if alpha == 0 || r <= 0.0 {
            return;
        }
        let Some(path) = PathBuilder::from_circle(cx, cy, r) else {
            return;
        };
        let pad = r.ceil() as i32 + 2;
        let bounds = PixelClip {
            x0: (cx.floor() as i32).saturating_sub(pad),
            y0: (cy.floor() as i32).saturating_sub(pad),
            x1: (cx.ceil() as i32).saturating_add(pad),
            y1: (cy.ceil() as i32).saturating_add(pad),
        };
        self.paint_path(&path, bounds, None, rgb, alpha);
    }

    pub fn stroke_polyline(
        &mut self,
        points: &[(f32, f32)],
        stroke_width: f32,
        rgb: u32,
        alpha: u8,
    ) {
        if alpha == 0 || points.len() < 2 || stroke_width <= 0.0 {
            return;
        }
        let s = self.scale;
        let pstroke = (stroke_width * s).max(1.0);
        let mut pb = PathBuilder::new();
        let x0 = points[0].0 * s;
        let y0 = points[0].1 * s;
        pb.move_to(x0, y0);
        let mut min_x = x0;
        let mut min_y = y0;
        let mut max_x = x0;
        let mut max_y = y0;
        for &(px, py) in &points[1..] {
            let spx = px * s;
            let spy = py * s;
            pb.line_to(spx, spy);
            min_x = min_x.min(spx);
            min_y = min_y.min(spy);
            max_x = max_x.max(spx);
            max_y = max_y.max(spy);
        }
        let Some(path) = pb.finish() else {
            return;
        };
        let stroke = Stroke {
            width: pstroke,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        let pad = pstroke.ceil() as i32 + 2;
        let bounds = PixelClip {
            x0: (min_x.floor() as i32).saturating_sub(pad),
            y0: (min_y.floor() as i32).saturating_sub(pad),
            x1: (max_x.ceil() as i32).saturating_add(pad),
            y1: (max_y.ceil() as i32).saturating_add(pad),
        };
        self.paint_path(&path, bounds, Some(&stroke), rgb, alpha);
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
        self.draw_text_weight(
            canvas,
            x,
            y,
            text,
            font_size_px,
            line_height_px,
            rgb,
            monospace,
            Weight::NORMAL,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_text_weight(
        &mut self,
        canvas: &mut OffscreenCanvas<'_>,
        x: i32,
        y: i32,
        text: &str,
        font_size_px: f32,
        line_height_px: f32,
        rgb: u32,
        monospace: bool,
        weight: Weight,
    ) -> i32 {
        if text.is_empty() {
            return 0;
        }
        let s = canvas.scale();
        let phys_x = (x as f32 * s).round() as i32;
        let phys_y = (y as f32 * s).round() as i32;
        if !self.has_fonts {
            let phys_w = draw_bitmap_fallback(canvas, phys_x, phys_y, text, rgb);
            return (phys_w as f32 / s).ceil() as i32;
        }
        let scaled_size = (font_size_px * s).max(8.0);
        let scaled_lh = (line_height_px * s).max(scaled_size + 2.0 * s);
        let metrics = Metrics::new(scaled_size, scaled_lh);
        let mut buffer = Buffer::new(&mut self.font_system, metrics);
        buffer.set_size(Some(4096.0 * s), Some(scaled_lh * 2.0));
        let family = if monospace {
            Family::Monospace
        } else {
            Family::SansSerif
        };
        let attrs = Attrs::new().family(family).weight(weight);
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
                canvas.blend_pixel(
                    phys_x.saturating_add(px),
                    phys_y.saturating_add(py),
                    c_rgb,
                    c.a(),
                );
            },
        );
        (max_w / s).ceil() as i32
    }

    /// Draws word-wrapped text bounded by logical `(max_w, max_h)` and returns logical height.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_text_wrapped(
        &mut self,
        canvas: &mut OffscreenCanvas<'_>,
        x: i32,
        y: i32,
        max_w: f32,
        max_h: f32,
        text: &str,
        font_size_px: f32,
        line_height_px: f32,
        rgb: u32,
        monospace: bool,
        weight: Weight,
    ) -> i32 {
        if text.is_empty() || max_w <= 4.0 || max_h <= 4.0 {
            return 0;
        }
        let s = canvas.scale();
        let phys_x = (x as f32 * s).round() as i32;
        let phys_y = (y as f32 * s).round() as i32;
        let lh = line_height_px.max(font_size_px + 2.0);
        if !self.has_fonts {
            let mut cy = y;
            let cols = (max_w / 6.0).floor().max(1.0) as usize;
            let mut line = String::new();
            for word in text.split_whitespace() {
                if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > cols {
                    if cy + lh as i32 > y + max_h as i32 {
                        break;
                    }
                    let line_py = (cy as f32 * s).round() as i32;
                    draw_bitmap_fallback(canvas, phys_x, line_py, &line, rgb);
                    cy += lh as i32;
                    line.clear();
                }
                if !line.is_empty() {
                    line.push(' ');
                }
                line.push_str(word);
            }
            if !line.is_empty() && cy < y + max_h as i32 {
                let line_py = (cy as f32 * s).round() as i32;
                draw_bitmap_fallback(canvas, phys_x, line_py, &line, rgb);
                cy += lh as i32;
            }
            return (cy - y).max(0);
        }

        let scaled_size = (font_size_px * s).max(8.0);
        let scaled_lh = lh * s;
        let metrics = Metrics::new(scaled_size, scaled_lh);
        let mut buffer = Buffer::new(&mut self.font_system, metrics);
        buffer.set_wrap(Wrap::Word);
        buffer.set_size(Some(max_w * s), Some(max_h * s));
        let family = if monospace {
            Family::Monospace
        } else {
            Family::SansSerif
        };
        let attrs = Attrs::new().family(family).weight(weight);
        buffer.set_text(text, &attrs, Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut self.font_system, false);

        let color = Color::rgb(
            ((rgb >> 16) & 0xff) as u8,
            ((rgb >> 8) & 0xff) as u8,
            (rgb & 0xff) as u8,
        );
        let line_count = buffer.layout_runs().count();
        let draw_h = max_h.ceil() as i32;
        let draw_w = max_w.ceil() as i32;
        canvas.with_clip(x, y, draw_w, draw_h, |c| {
            buffer.draw(
                &mut self.font_system,
                &mut self.swash_cache,
                color,
                |px, py, _w, _h, col| {
                    let c_rgb =
                        (u32::from(col.r()) << 16) | (u32::from(col.g()) << 8) | u32::from(col.b());
                    c.blend_pixel(
                        phys_x.saturating_add(px),
                        phys_y.saturating_add(py),
                        c_rgb,
                        col.a(),
                    );
                },
            );
        });
        ((line_count as f32) * lh).ceil().min(max_h) as i32
    }

    pub fn measure_text(&mut self, text: &str, font_size_px: f32, monospace: bool) -> i32 {
        self.measure_text_weight(text, font_size_px, monospace, Weight::NORMAL)
    }

    pub fn measure_text_weight(
        &mut self,
        text: &str,
        font_size_px: f32,
        monospace: bool,
        weight: Weight,
    ) -> i32 {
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
        let attrs = Attrs::new().family(family).weight(weight);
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
    fn offscreen_canvas_clears_and_renders_vector_shapes_and_text() {
        let width = 128;
        let height = 64;
        let stride = width * 4;
        let mut buf = vec![0u8; (stride * height) as usize];
        let mut canvas = OffscreenCanvas::new(&mut buf, width, height, stride);
        canvas.clear(0x102030);
        assert_eq!(&canvas.buf[0..4], &[0x30, 0x20, 0x10, 0xff]);

        // Verify tiny-skia writes exact BGRA8 order without swapping R and B.
        canvas.fill_rounded_rect(4, 4, 40, 20, 6, 0x4488cc, 255);
        let center = ((14 * width + 24) * 4) as usize;
        assert_eq!(&canvas.buf[center..center + 4], &[0xcc, 0x88, 0x44, 0xff]);

        canvas.stroke_rounded_rect(4, 4, 40, 20, 6.0, 1.0, 0xe0e8f0, 255);
        canvas.fill_circle(80.0, 20.0, 6.0, 0x4ade80, 255);
        let dot = ((20 * width + 80) * 4) as usize;
        assert_eq!(&canvas.buf[dot..dot + 4], &[0x80, 0xde, 0x4a, 0xff]);

        canvas.stroke_polyline(
            &[(96.0, 10.0), (104.0, 18.0), (112.0, 10.0)],
            1.5,
            0xffffff,
            255,
        );

        let mut text = TextRenderer::new();
        let adv = text.draw_text_weight(
            &mut canvas,
            10,
            34,
            "src/main.rs:10",
            13.0,
            18.0,
            0xffffff,
            true,
            Weight::SEMIBOLD,
        );
        assert!(adv > 0);
        let wrapped_h = text.draw_text_wrapped(
            &mut canvas,
            10,
            48,
            60.0,
            16.0,
            "hello world wrapped line",
            11.0,
            14.0,
            0xaaaaaa,
            false,
            Weight::NORMAL,
        );
        assert!(wrapped_h > 0);

        let non_bg = buf
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| **px != [0x30, 0x20, 0x10, 0xff])
            .count();
        assert!(non_bg > 200);
    }

    #[test]
    fn clipped_vector_draw_respects_clip_bounds() {
        let width = 64;
        let height = 40;
        let stride = width * 4;
        let mut buf = vec![0u8; (stride * height) as usize];
        let mut canvas = OffscreenCanvas::new(&mut buf, width, height, stride);
        canvas.clear(0x000000);
        canvas.with_clip(10, 10, 16, 16, |c| {
            c.fill_rounded_rect(0, 0, 40, 40, 8, 0xff0000, 255);
        });
        let outside = ((5 * width + 5) * 4) as usize;
        assert_eq!(&buf[outside..outside + 4], &[0x00, 0x00, 0x00, 0xff]);
        let inside = ((18 * width + 18) * 4) as usize;
        assert_eq!(&buf[inside..inside + 4], &[0x00, 0x00, 0xff, 0xff]);
    }

    #[test]
    fn gradient_and_glow_preserve_bgra8_order() {
        let width = 80;
        let height = 40;
        let stride = width * 4;
        let mut buf = vec![0u8; (stride * height) as usize];
        let mut canvas = OffscreenCanvas::new(&mut buf, width, height, stride);
        canvas.clear(0x101014);

        // Linear gradient from pure blue (0x0000ff) to pure red (0xff0000).
        canvas
            .fill_linear_gradient_rounded_rect(4, 4, 72, 16, 4, true, 0x0000ff, 255, 0xff0000, 255);
        let left_px = ((12 * width + 6) * 4) as usize;
        let right_px = ((12 * width + 74) * 4) as usize;
        assert!(
            canvas.buf[left_px] > canvas.buf[left_px + 2],
            "left should be blue-heavy in BGRA8"
        );
        assert!(
            canvas.buf[right_px + 2] > canvas.buf[right_px],
            "right should be red-heavy in BGRA8"
        );

        // Radial glow in green (0x00ff00) brightens G channel at center.
        canvas.clear(0x000000);
        canvas.fill_radial_glow(40.0, 20.0, 24.0, 16.0, 0x00ff00, 180);
        let center_px = ((20 * width + 40) * 4) as usize;
        assert!(buf[center_px + 1] > 100, "center green channel should glow");
        assert_eq!(buf[center_px], 0);
        assert_eq!(buf[center_px + 2], 0);
    }

    #[test]
    fn scaled_canvas_maps_logical_coords_to_physical_pixels() {
        let width = 160;
        let height = 80;
        let stride = width * 4;
        let mut buf = vec![0u8; (stride * height) as usize];
        let mut canvas = OffscreenCanvas::new_scaled(&mut buf, width, height, stride, 2.0);
        assert_eq!(canvas.logical_width(), 80);
        assert_eq!(canvas.logical_height(), 40);
        canvas.clear(0x101010);
        canvas.fill_rect(10, 10, 20, 10, 0x336699, 255);

        // Logical (6, 6) -> physical (12, 12) stays background.
        let outside = ((12 * width + 12) * 4) as usize;
        assert_eq!(&buf[outside..outside + 4], &[0x10, 0x10, 0x10, 0xff]);
        // Logical (15, 15) -> physical (30, 30) and (58, 38) receive fill color.
        let inside_a = ((30 * width + 30) * 4) as usize;
        let inside_b = ((38 * width + 58) * 4) as usize;
        assert_eq!(&buf[inside_a..inside_a + 4], &[0x99, 0x66, 0x33, 0xff]);
        assert_eq!(&buf[inside_b..inside_b + 4], &[0x99, 0x66, 0x33, 0xff]);
    }
}
