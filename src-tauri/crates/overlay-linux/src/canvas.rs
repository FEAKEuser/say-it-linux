//! tiny-skia 软件画布：实现 sayit-overlay-core 的 Canvas，输出 RGBA 预乘像素。

use crate::text::{Glyph, Layout, LinuxText};
use sayit_overlay_core::blur::fast_blur_premultiplied;
use sayit_overlay_core::canvas::{Canvas, SvgIcon, TextTint};
use sayit_overlay_core::geom::{Color, LineCap, LineJoin, Point, Rect, Stroke, Transform};
use sayit_overlay_core::svg::{parse_svg_path, SvgSeg};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use tiny_skia::{
    FillRule, LineCap as SkCap, LineJoin as SkJoin, Mask, Paint, Path, PathBuilder, Pixmap, Shader,
    Stroke as SkStroke, Transform as SkTransform,
};

#[derive(Clone, Copy, Debug)]
struct CanvasTransform {
    scale: f32,
    dx: f32,
    dy: f32,
}

impl CanvasTransform {
    fn sk(self) -> SkTransform {
        SkTransform::from_row(self.scale, 0.0, 0.0, self.scale, self.dx, self.dy)
    }
    fn apply(self, p: Point) -> (f32, f32) {
        (p.x * self.scale + self.dx, p.y * self.scale + self.dy)
    }
    fn concat(self, t: Transform) -> Self {
        Self {
            scale: self.scale * t.scale,
            dx: self.dx + self.scale * t.dx,
            dy: self.dy + self.scale * t.dy,
        }
    }
}

pub(crate) struct LinuxCanvas<'a> {
    pixmap: Pixmap,
    text: &'a LinuxText,
    dpi: u32,
    base_scale: f32,
    transform: CanvasTransform,
    clip: Option<Rc<Mask>>,
    saved: Vec<(CanvasTransform, Option<Rc<Mask>>)>,
}

impl<'a> LinuxCanvas<'a> {
    pub(crate) fn new(width: u32, height: u32, dpi: u32, text: &'a LinuxText) -> Option<Self> {
        let (width, height) = (width.max(1), height.max(1));
        let pixmap = Pixmap::new(width, height)?;
        let base_scale = (dpi as f32 / 96.0).max(0.1);
        Some(Self {
            pixmap,
            text,
            dpi,
            base_scale,
            transform: CanvasTransform {
                scale: base_scale,
                dx: 0.0,
                dy: 0.0,
            },
            clip: None,
            saved: Vec::new(),
        })
    }

    pub(crate) fn pixels(&self) -> &[u8] {
        self.pixmap.data()
    }

    pub(crate) fn apply_opacity(&mut self, alpha: f32) {
        let alpha = alpha.clamp(0.0, 1.0);
        if alpha >= 0.999 {
            return;
        }
        let factor = (alpha * 255.0).round() as u32;
        for px in self.pixmap.data_mut().chunks_exact_mut(4) {
            // 预乘 RGBA 一起缩放即可保持颜色不变。
            for channel in px.iter_mut() {
                *channel = ((u32::from(*channel) * factor + 127) / 255) as u8;
            }
        }
    }

    fn paint(color: Color, anti_alias: bool) -> Option<Paint<'static>> {
        let c = tiny_skia::Color::from_rgba(
            color.r.clamp(0.0, 1.0),
            color.g.clamp(0.0, 1.0),
            color.b.clamp(0.0, 1.0),
            color.a.clamp(0.0, 1.0),
        )?;
        Some(Paint {
            shader: Shader::SolidColor(c),
            anti_alias,
            ..Default::default()
        })
    }

    fn fill_sk_path(&mut self, path: &Path, color: Color) {
        let Some(paint) = Self::paint(color, true) else {
            return;
        };
        self.pixmap.fill_path(
            path,
            &paint,
            FillRule::Winding,
            self.transform.sk(),
            self.clip.as_deref(),
        );
    }

    fn stroke_sk_path(&mut self, path: &Path, color: Color, stroke: Stroke) {
        let Some(paint) = Self::paint(color, true) else {
            return;
        };
        let sk_stroke = SkStroke {
            width: stroke.width.max(0.0),
            line_cap: match stroke.cap {
                LineCap::Flat => SkCap::Butt,
                LineCap::Round => SkCap::Round,
            },
            line_join: match stroke.join {
                LineJoin::Miter => SkJoin::Miter,
                LineJoin::Round => SkJoin::Round,
            },
            miter_limit: 10.0,
            ..Default::default()
        };
        self.pixmap.stroke_path(
            path,
            &paint,
            &sk_stroke,
            self.transform.sk(),
            self.clip.as_deref(),
        );
    }
}

fn rect_path(rect: Rect) -> Option<Path> {
    if rect.right <= rect.left || rect.bottom <= rect.top {
        return None;
    }
    let r = tiny_skia::Rect::from_ltrb(rect.left, rect.top, rect.right, rect.bottom)?;
    Some(PathBuilder::from_rect(r))
}

fn rounded_rect_path(rect: Rect, radius: f32) -> Option<Path> {
    let w = rect.right - rect.left;
    let h = rect.bottom - rect.top;
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let r = radius.max(0.0).min(w * 0.5).min(h * 0.5);
    if r <= 0.01 {
        return rect_path(rect);
    }
    let k = 0.552_284_8 * r;
    let (l, t, ri, b) = (rect.left, rect.top, rect.right, rect.bottom);
    let mut pb = PathBuilder::new();
    pb.move_to(l + r, t);
    pb.line_to(ri - r, t);
    pb.cubic_to(ri - r + k, t, ri, t + r - k, ri, t + r);
    pb.line_to(ri, b - r);
    pb.cubic_to(ri, b - r + k, ri - r + k, b, ri - r, b);
    pb.line_to(l + r, b);
    pb.cubic_to(l + r - k, b, l, b - r + k, l, b - r);
    pb.line_to(l, t + r);
    pb.cubic_to(l, t + r - k, l + r - k, t, l + r, t);
    pb.close();
    pb.finish()
}

fn circle_path(center: Point, radius: f32) -> Option<Path> {
    if radius <= 0.0 {
        return None;
    }
    let mut pb = PathBuilder::new();
    pb.push_circle(center.x, center.y, radius);
    pb.finish()
}

fn stroke_icon_path(segs: &[SvgSeg]) -> Option<Path> {
    svg_segments_to_path(segs)
}

fn svg_segments_to_path(segs: &[SvgSeg]) -> Option<Path> {
    let mut pb = PathBuilder::new();
    let mut cur = (0.0f32, 0.0f32);
    let mut start = cur;
    for seg in segs {
        match *seg {
            SvgSeg::Move(x, y) => {
                pb.move_to(x, y);
                cur = (x, y);
                start = cur;
            }
            SvgSeg::Line(x, y) => {
                pb.line_to(x, y);
                cur = (x, y);
            }
            SvgSeg::Bezier(x1, y1, x2, y2, x, y) => {
                pb.cubic_to(x1, y1, x2, y2, x, y);
                cur = (x, y);
            }
            SvgSeg::Arc {
                x,
                y,
                rx,
                ry,
                rotation,
                large,
                sweep,
            } => {
                append_svg_arc(&mut pb, cur, (x, y), rx, ry, rotation, large, sweep);
                cur = (x, y);
            }
            SvgSeg::Close => {
                pb.close();
                cur = start;
            }
        }
    }
    pb.finish()
}

/// 把 SVG 椭圆弧（端点参数化）按标准算法转成若干三次贝塞尔段。
fn append_svg_arc(
    pb: &mut PathBuilder,
    from: (f32, f32),
    to: (f32, f32),
    rx_in: f32,
    ry_in: f32,
    rotation_deg: f32,
    large: bool,
    sweep: bool,
) {
    if (from.0 - to.0).abs() < 1e-6 && (from.1 - to.1).abs() < 1e-6 {
        return;
    }
    let mut rx = rx_in.abs();
    let mut ry = ry_in.abs();
    if rx < 1e-6 || ry < 1e-6 {
        pb.line_to(to.0, to.1);
        return;
    }
    let phi = rotation_deg.to_radians();
    let (sin_phi, cos_phi) = phi.sin_cos();
    let dx2 = (from.0 - to.0) * 0.5;
    let dy2 = (from.1 - to.1) * 0.5;
    let x1p = cos_phi * dx2 + sin_phi * dy2;
    let y1p = -sin_phi * dx2 + cos_phi * dy2;
    let lambda = (x1p * x1p) / (rx * rx) + (y1p * y1p) / (ry * ry);
    if lambda > 1.0 {
        let scale = lambda.sqrt();
        rx *= scale;
        ry *= scale;
    }
    let rx2 = rx * rx;
    let ry2 = ry * ry;
    let x1p2 = x1p * x1p;
    let y1p2 = y1p * y1p;
    let numerator = (rx2 * ry2 - rx2 * y1p2 - ry2 * x1p2).max(0.0);
    let denominator = rx2 * y1p2 + ry2 * x1p2;
    let coef = if denominator <= 1e-9 {
        0.0
    } else {
        (numerator / denominator).sqrt() * if large == sweep { -1.0 } else { 1.0 }
    };
    let cxp = coef * (rx * y1p / ry);
    let cyp = coef * (-ry * x1p / rx);
    let cx = cos_phi * cxp - sin_phi * cyp + (from.0 + to.0) * 0.5;
    let cy = sin_phi * cxp + cos_phi * cyp + (from.1 + to.1) * 0.5;
    let angle = |ux: f32, uy: f32, vx: f32, vy: f32| -> f32 {
        (ux * vy - uy * vx).atan2(ux * vx + uy * vy)
    };
    let theta1 = angle(1.0, 0.0, (x1p - cxp) / rx, (y1p - cyp) / ry);
    let mut delta = angle(
        (x1p - cxp) / rx,
        (y1p - cyp) / ry,
        (-x1p - cxp) / rx,
        (-y1p - cyp) / ry,
    );
    if !sweep && delta > 0.0 {
        delta -= std::f32::consts::TAU;
    } else if sweep && delta < 0.0 {
        delta += std::f32::consts::TAU;
    }
    let segments = (delta.abs() / (std::f32::consts::FRAC_PI_2))
        .ceil()
        .max(1.0) as usize;
    let step = delta / segments as f32;
    let alpha = (4.0 / 3.0) * (step * 0.25).tan();
    let point_at = |t: f32| -> (f32, f32) {
        let (s, c) = t.sin_cos();
        let x = cx + rx * c * cos_phi - ry * s * sin_phi;
        let y = cy + rx * c * sin_phi + ry * s * cos_phi;
        (x, y)
    };
    let derivative_at = |t: f32| -> (f32, f32) {
        let (s, c) = t.sin_cos();
        let dx = -rx * s * cos_phi - ry * c * sin_phi;
        let dy = -rx * s * sin_phi + ry * c * cos_phi;
        (dx, dy)
    };
    for i in 0..segments {
        let t1 = theta1 + step * i as f32;
        let t2 = t1 + step;
        let (p1x, p1y) = if i == 0 { from } else { point_at(t1) };
        let (p2x, p2y) = point_at(t2);
        let (d1x, d1y) = derivative_at(t1);
        let (d2x, d2y) = derivative_at(t2);
        pb.cubic_to(
            p1x + alpha * d1x,
            p1y + alpha * d1y,
            p2x - alpha * d2x,
            p2y - alpha * d2y,
            p2x,
            p2y,
        );
    }
}

thread_local! {
    static SVG_CACHE: RefCell<HashMap<&'static str, Vec<SvgSeg>>> = RefCell::new(HashMap::new());
}

fn icon_segments(icon: &SvgIcon) -> Vec<SvgSeg> {
    SVG_CACHE.with(|cache| {
        if let Some(segs) = cache.borrow().get(icon.key) {
            return segs.clone();
        }
        let segs = parse_svg_path(icon.d).unwrap_or_default();
        cache.borrow_mut().insert(icon.key, segs.clone());
        segs
    })
}

struct OutlinePath<'a> {
    pb: &'a mut PathBuilder,
    origin_x: f32,
    baseline: f32,
    scale: f32,
}

impl ttf_parser::OutlineBuilder for OutlinePath<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        self.pb.move_to(
            self.origin_x + x * self.scale,
            self.baseline - y * self.scale,
        );
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.pb.line_to(
            self.origin_x + x * self.scale,
            self.baseline - y * self.scale,
        );
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.pb.quad_to(
            self.origin_x + x1 * self.scale,
            self.baseline - y1 * self.scale,
            self.origin_x + x * self.scale,
            self.baseline - y * self.scale,
        );
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.pb.cubic_to(
            self.origin_x + x1 * self.scale,
            self.baseline - y1 * self.scale,
            self.origin_x + x2 * self.scale,
            self.baseline - y2 * self.scale,
            self.origin_x + x * self.scale,
            self.baseline - y * self.scale,
        );
    }
    fn close(&mut self) {
        self.pb.close();
    }
}

fn glyph_color(base: Color, tints: &[TextTint], glyph: &Glyph) -> Color {
    let end = glyph.utf16_start + glyph.utf16_len;
    for tint in tints {
        let tint_end = tint.utf16_start + tint.utf16_len;
        if glyph.utf16_start < tint_end && glyph.utf16_start.max(tint.utf16_start) < end {
            return tint.color;
        }
    }
    base
}

impl LinuxCanvas<'_> {
    fn draw_text_internal(
        &mut self,
        layout: &Layout,
        origin: Point,
        color: Color,
        tints: &[TextTint],
    ) {
        for glyph in &layout.glyphs {
            if glyph.glyph_id == 0 {
                continue;
            }
            let parsed = match ttf_parser::Face::parse(&glyph.face.data, glyph.face.index) {
                Ok(parsed) => parsed,
                Err(_) => continue,
            };
            let upem = f32::from(parsed.units_per_em()).max(1.0);
            let scale = glyph.size / upem;
            let mut pb = PathBuilder::new();
            let mut builder = OutlinePath {
                pb: &mut pb,
                origin_x: origin.x + glyph.x,
                baseline: origin.y + glyph.baseline,
                scale,
            };
            if parsed
                .outline_glyph(ttf_parser::GlyphId(glyph.glyph_id), &mut builder)
                .is_none()
            {
                continue;
            }
            if let Some(path) = pb.finish() {
                let glyph_color = glyph_color(color, tints, glyph);
                self.fill_sk_path(&path, glyph_color);
            }
            if glyph.underline || glyph.strikethrough {
                let glyph_color = glyph_color(color, tints, glyph);
                let thickness = (glyph.size * 0.065).max(0.7);
                let x0 = origin.x + glyph.x;
                let x1 = x0 + glyph.advance;
                if glyph.underline {
                    let y = origin.y + glyph.baseline + glyph.size * 0.12;
                    self.fill_rounded_rect(Rect::new(x0, y, x1, y + thickness), 0.0, glyph_color);
                }
                if glyph.strikethrough {
                    let y = origin.y + glyph.baseline - glyph.size * 0.3;
                    self.fill_rounded_rect(Rect::new(x0, y, x1, y + thickness), 0.0, glyph_color);
                }
            }
        }
    }
}

impl Canvas for LinuxCanvas<'_> {
    type Text = LinuxText;

    fn text(&self) -> &Self::Text {
        self.text
    }

    fn dpi(&self) -> u32 {
        self.dpi
    }

    fn save(&mut self) {
        self.saved.push((self.transform, self.clip.clone()));
    }

    fn restore(&mut self) {
        if let Some((transform, clip)) = self.saved.pop() {
            self.transform = transform;
            self.clip = clip;
        }
    }

    fn clip_rect(&mut self, rect: Rect) {
        let (x0, y0) = self.transform.apply(Point::new(rect.left, rect.top));
        let (x1, y1) = self.transform.apply(Point::new(rect.right, rect.bottom));
        let (left, top, right, bottom) = (x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1));
        let Some(mut mask) = Mask::new(self.pixmap.width(), self.pixmap.height()) else {
            return;
        };
        let rect_path = if right > left && bottom > top {
            rect_path(Rect::new(left, top, right, bottom))
        } else {
            None
        };
        match &self.clip {
            Some(existing) => {
                mask.data_mut().copy_from_slice(existing.data());
                match &rect_path {
                    Some(path) => {
                        mask.intersect_path(
                            path,
                            FillRule::Winding,
                            false,
                            SkTransform::identity(),
                        );
                    }
                    None => mask.clear(),
                }
            }
            None => {
                if let Some(path) = &rect_path {
                    mask.fill_path(path, FillRule::Winding, false, SkTransform::identity());
                }
            }
        }
        self.clip = Some(Rc::new(mask));
    }

    fn concat_transform(&mut self, transform: Transform) {
        self.transform = self.transform.concat(transform);
    }

    fn fill_rounded_rect(&mut self, rect: Rect, radius: f32, color: Color) {
        if let Some(path) = rounded_rect_path(rect, radius) {
            self.fill_sk_path(&path, color);
        }
    }

    fn stroke_rounded_rect(&mut self, rect: Rect, radius: f32, color: Color, stroke: Stroke) {
        if let Some(path) = rounded_rect_path(rect, radius) {
            self.stroke_sk_path(&path, color, stroke);
        }
    }

    fn fill_circle(&mut self, center: Point, radius: f32, color: Color) {
        if let Some(path) = circle_path(center, radius) {
            self.fill_sk_path(&path, color);
        }
    }

    fn stroke_circle(&mut self, center: Point, radius: f32, color: Color, stroke: Stroke) {
        if let Some(path) = circle_path(center, radius) {
            self.stroke_sk_path(&path, color, stroke);
        }
    }

    fn line(&mut self, from: Point, to: Point, color: Color, stroke: Stroke) {
        let mut pb = PathBuilder::new();
        pb.move_to(from.x, from.y);
        pb.line_to(to.x, to.y);
        if let Some(path) = pb.finish() {
            self.stroke_sk_path(&path, color, stroke);
        }
    }

    fn fill_icon(&mut self, icon: &SvgIcon, color: Color) {
        let segs = icon_segments(icon);
        if let Some(path) = svg_segments_to_path(&segs) {
            self.fill_sk_path(&path, color);
        }
    }

    fn stroke_icon(&mut self, icon: &SvgIcon, color: Color, stroke: Stroke) {
        let segs = icon_segments(icon);
        if let Some(path) = stroke_icon_path(&segs) {
            self.stroke_sk_path(&path, color, stroke);
        }
    }

    fn fill_path(&mut self, path: &[SvgSeg], color: Color) {
        if let Some(path) = svg_segments_to_path(path) {
            self.fill_sk_path(&path, color);
        }
    }

    fn stroke_path(&mut self, path: &[SvgSeg], color: Color, stroke: Stroke) {
        if let Some(path) = svg_segments_to_path(path) {
            self.stroke_sk_path(&path, color, stroke);
        }
    }

    fn draw_text(&mut self, layout: &Layout, origin: Point, color: Color, tint: Option<TextTint>) {
        match tint {
            Some(tint) => self.draw_text_internal(layout, origin, color, &[tint]),
            None => self.draw_text_internal(layout, origin, color, &[]),
        }
    }

    fn draw_text_tinted(
        &mut self,
        layout: &Layout,
        origin: Point,
        color: Color,
        tints: &[TextTint],
    ) {
        self.draw_text_internal(layout, origin, color, tints);
    }

    fn draw_text_blurred(
        &mut self,
        layout: &Layout,
        bounds: Rect,
        offset: Point,
        color: Color,
        sigma: f32,
    ) -> Result<(), String> {
        if !bounds.left.is_finite()
            || !bounds.top.is_finite()
            || !bounds.right.is_finite()
            || !bounds.bottom.is_finite()
            || !offset.x.is_finite()
            || !offset.y.is_finite()
            || !sigma.is_finite()
            || sigma < 0.0
        {
            return Err("invalid text blur parameters".into());
        }
        let width = ((bounds.width() + 36.0) * self.base_scale).ceil().max(1.0);
        let height = ((bounds.height() + 36.0) * self.base_scale).ceil().max(1.0);
        if width > 8192.0 || height > 8192.0 {
            return Err("text blur bitmap too large".into());
        }
        let (width, height) = (width as u32, height as u32);
        let mut temp = LinuxCanvas::new(width, height, self.dpi, self.text)
            .ok_or_else(|| "text blur bitmap allocation failed".to_string())?;
        temp.draw_text_internal(
            layout,
            Point::new(18.0 + offset.x, 18.0 + offset.y),
            color,
            &[],
        );
        let blurred =
            fast_blur_premultiplied(temp.pixmap.take(), width, height, sigma * self.base_scale)
                .ok_or_else(|| "invalid text blur buffer".to_string())?;
        let dest_x =
            ((bounds.left - 18.0) * self.transform.scale + self.transform.dx).round() as i32;
        let dest_y =
            ((bounds.top - 18.0) * self.transform.scale + self.transform.dy).round() as i32;
        let dst_w = self.pixmap.width() as i32;
        let dst_h = self.pixmap.height() as i32;
        let src_w = width as i32;
        let src_h = height as i32;
        let data = self.pixmap.data_mut();
        for sy in 0..src_h {
            let dy = dest_y + sy;
            if dy < 0 || dy >= dst_h {
                continue;
            }
            for sx in 0..src_w {
                let dx = dest_x + sx;
                if dx < 0 || dx >= dst_w {
                    continue;
                }
                let dst_index = ((dy * dst_w + dx) * 4) as usize;
                let mask_alpha = self
                    .clip
                    .as_deref()
                    .map_or(255u32, |mask| u32::from(mask.data()[dst_index / 4]));
                if mask_alpha == 0 {
                    continue;
                }
                let src_index = ((sy * src_w + sx) * 4) as usize;
                let sr = u32::from(blurred[src_index]);
                let sg = u32::from(blurred[src_index + 1]);
                let sb = u32::from(blurred[src_index + 2]);
                let sa = u32::from(blurred[src_index + 3]) * mask_alpha / 255;
                if sa == 0 && sr == 0 && sg == 0 && sb == 0 {
                    continue;
                }
                let inv = 255 - sa;
                for (channel, src) in [sr, sg, sb, sa].into_iter().enumerate() {
                    let dst = u32::from(data[dst_index + channel]);
                    let out = (src + (dst * inv + 127) / 255).min(255);
                    data[dst_index + channel] = out as u8;
                }
            }
        }
        Ok(())
    }
}
