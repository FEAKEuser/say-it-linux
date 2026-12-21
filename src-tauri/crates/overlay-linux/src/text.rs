//! Linux 原生浮窗的文字排版：fontdb 选字 + ttf-parser 取字形轮廓，光栅化交给 tiny-skia。
//!
//! 与 Windows/macOS 的 TextEngine 语义对齐：布局坐标是 DIP，绘制时按画布 dpi 缩放；
//! 字形索引与外层模型一致按 UTF-16 计数。

use sayit_overlay_core::canvas::{
    FontFamily, ParagraphAlign, TextAlign, TextEngine, TextMetrics, TextRun, TextStyle,
    UniformLineSpacing,
};
use sayit_overlay_core::geom::{Point, Rect};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum FamilyKey {
    SystemUi,
    Monospace,
    Named(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct FontKey {
    family: FamilyKey,
    weight: u16,
    italic: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RunStyle {
    pub bold: bool,
    pub italic: bool,
    pub mono: bool,
    pub underline: bool,
    pub strikethrough: bool,
}

impl RunStyle {
    fn weight(self, base: u16) -> u16 {
        if self.bold {
            base.max(700)
        } else {
            base
        }
    }
}

pub(crate) struct FaceData {
    pub data: Vec<u8>,
    pub index: u32,
}

#[derive(Clone)]
pub(crate) struct Glyph {
    pub utf16_start: u32,
    pub utf16_len: u32,
    pub x: f32,
    pub baseline: f32,
    pub size: f32,
    pub face: Rc<FaceData>,
    pub glyph_id: u16,
    pub advance: f32,
    pub underline: bool,
    pub strikethrough: bool,
}

#[derive(Clone)]
pub(crate) struct LayoutLine {
    pub top: f32,
    pub x: f32,
    pub glyph_start: usize,
    pub glyph_end: usize,
}

#[derive(Clone)]
pub struct Layout {
    pub width: f32,
    pub height: f32,
    pub top: f32,
    pub line_count: u32,
    pub line_height: f32,
    pub(crate) lines: Vec<LayoutLine>,
    pub(crate) glyphs: Vec<Glyph>,
}

pub struct LinuxText {
    db: fontdb::Database,
    faces: RefCell<HashMap<fontdb::ID, Option<Rc<FaceData>>>>,
    resolved: RefCell<HashMap<FontKey, Option<Rc<FaceData>>>>,
    fallback: RefCell<HashMap<(char, FontKey), Option<Rc<FaceData>>>>,
}

impl LinuxText {
    pub fn new() -> Self {
        let mut db = fontdb::Database::new();
        db.load_system_fonts();
        Self {
            db,
            faces: RefCell::new(HashMap::new()),
            resolved: RefCell::new(HashMap::new()),
            fallback: RefCell::new(HashMap::new()),
        }
    }

    fn load_face(&self, id: fontdb::ID) -> Option<Rc<FaceData>> {
        if let Some(cached) = self.faces.borrow().get(&id) {
            return cached.clone();
        }
        let loaded = self.db.with_face_data(id, |data, index| {
            Rc::new(FaceData {
                data: data.to_vec(),
                index,
            })
        });
        self.faces.borrow_mut().insert(id, loaded.clone());
        loaded
    }

    fn family_candidates(key: &FamilyKey) -> Vec<String> {
        match key {
            FamilyKey::Named(name) => {
                let mut list = vec![name.clone()];
                list.extend(Self::family_candidates(&FamilyKey::SystemUi));
                list
            }
            FamilyKey::SystemUi => [
                "Noto Sans SC",
                "Noto Sans CJK SC",
                "Source Han Sans SC",
                "WenQuanYi Micro Hei",
                "Droid Sans Fallback",
                "Microsoft YaHei UI",
                "Microsoft YaHei",
                "DejaVu Sans",
                "Liberation Sans",
                "Noto Sans",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
            FamilyKey::Monospace => [
                "Noto Sans Mono",
                "DejaVu Sans Mono",
                "Liberation Mono",
                "Noto Sans Mono CJK SC",
                "Hack",
                "FreeMono",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
        }
    }

    fn query_family(&self, families: &[String], weight: u16, italic: bool) -> Option<Rc<FaceData>> {
        let names: Vec<fontdb::Family<'_>> = families
            .iter()
            .map(|name| fontdb::Family::Name(name.as_str()))
            .collect();
        let query = fontdb::Query {
            families: &names,
            weight: fontdb::Weight(weight),
            stretch: fontdb::Stretch::Normal,
            style: if italic {
                fontdb::Style::Italic
            } else {
                fontdb::Style::Normal
            },
        };
        let id = self.db.query(&query)?;
        self.load_face(id)
    }

    fn primary(&self, key: &FontKey) -> Option<Rc<FaceData>> {
        if let Some(cached) = self.resolved.borrow().get(key) {
            return cached.clone();
        }
        let families = Self::family_candidates(&key.family);
        let mut resolved = self.query_family(&families, key.weight, key.italic);
        if resolved.is_none() && !key.italic {
            resolved = self.query_family(&families, key.weight, false);
        }
        self.resolved
            .borrow_mut()
            .insert(key.clone(), resolved.clone());
        resolved
    }

    fn face_has_char(face: &FaceData, ch: char) -> bool {
        ttf_parser::Face::parse(&face.data, face.index)
            .map(|parsed| parsed.glyph_index(ch).is_some())
            .unwrap_or(false)
    }

    fn font_for_char(&self, ch: char, key: &FontKey) -> Option<Rc<FaceData>> {
        let cache_key = (ch, key.clone());
        if let Some(cached) = self.fallback.borrow().get(&cache_key) {
            return cached.clone();
        }
        let primary = self.primary(key);
        if let Some(face) = primary.as_ref() {
            if Self::face_has_char(face, ch) {
                self.fallback
                    .borrow_mut()
                    .insert(cache_key, primary.clone());
                return primary;
            }
        }
        // 首选族缺字时按系统字体顺序找覆盖该字符的字体（中文/符号回退）。
        for family in [
            FamilyKey::SystemUi,
            FamilyKey::Named("Noto Sans SC".into()),
            FamilyKey::Named("Noto Sans CJK SC".into()),
            FamilyKey::Named("Droid Sans Fallback".into()),
            FamilyKey::Named("DejaVu Sans".into()),
        ] {
            let fallback_key = FontKey {
                family,
                weight: 400,
                italic: false,
            };
            if let Some(face) = self.primary(&fallback_key) {
                if Self::face_has_char(&face, ch) {
                    self.fallback
                        .borrow_mut()
                        .insert(cache_key, Some(face.clone()));
                    return Some(face);
                }
            }
        }
        // 最后扫描系统字体表；只扫描一次并按字符缓存。
        let mut found = None;
        for info in self.db.faces() {
            let id = info.id;
            let has = self
                .db
                .with_face_data(id, |data, index| {
                    ttf_parser::Face::parse(data, index)
                        .map(|face| face.glyph_index(ch).is_some())
                        .unwrap_or(false)
                })
                .unwrap_or(false);
            if has {
                found = self.load_face(id);
                if found.is_some() {
                    break;
                }
            }
        }
        self.fallback.borrow_mut().insert(cache_key, found.clone());
        found
    }

    fn face_metrics(face: &FaceData, size: f32) -> (f32, f32) {
        let parsed = ttf_parser::Face::parse(&face.data, face.index);
        if let Ok(parsed) = parsed {
            let upem = f32::from(parsed.units_per_em()).max(1.0);
            let scale = size / upem;
            let ascent = f32::from(parsed.ascender()) * scale;
            let descent = -f32::from(parsed.descender()) * scale;
            let ascent = ascent.max(size * 0.8);
            let descent = descent.max(size * 0.2);
            (ascent, descent)
        } else {
            (size * 0.9, size * 0.3)
        }
    }

    fn advance(face: &FaceData, glyph_id: u16, size: f32) -> f32 {
        let parsed = ttf_parser::Face::parse(&face.data, face.index);
        match parsed {
            Ok(parsed) => {
                let upem = f32::from(parsed.units_per_em()).max(1.0);
                let adv = parsed
                    .glyph_hor_advance(ttf_parser::GlyphId(glyph_id))
                    .unwrap_or(0);
                f32::from(adv) * size / upem
            }
            Err(_) => size,
        }
    }

    fn layout_internal(
        &self,
        text: &str,
        style: &TextStyle<'_>,
        runs: &[TextRun],
        max_width: f32,
        max_height: f32,
    ) -> Option<Layout> {
        if !style.size.is_finite()
            || style.size <= 0.0
            || !max_width.is_finite()
            || max_width <= 0.0
            || !max_height.is_finite()
            || max_height <= 0.0
        {
            return None;
        }
        if style.line_spacing.is_some_and(|spacing| {
            !spacing.height.is_finite() || spacing.height <= 0.0 || !spacing.baseline.is_finite()
        }) {
            return None;
        }
        let base_family = match style.family {
            FontFamily::SystemUi => FamilyKey::SystemUi,
            FontFamily::Named(name) => FamilyKey::Named(name.to_string()),
            FontFamily::Monospace => FamilyKey::Monospace,
        };
        let base_style = RunStyle::default();
        let run_style_at = |utf16: u32| -> RunStyle {
            for run in runs {
                if utf16 >= run.utf16_start && utf16 < run.utf16_start.saturating_add(run.utf16_len)
                {
                    return RunStyle {
                        bold: run.bold,
                        italic: run.italic,
                        mono: run.mono,
                        underline: run.underline,
                        strikethrough: run.strikethrough,
                    };
                }
            }
            base_style
        };

        struct PendingGlyph {
            ch: char,
            utf16_start: u32,
            utf16_len: u32,
            face: Rc<FaceData>,
            glyph_id: u16,
            advance: f32,
            run: RunStyle,
        }
        struct PendingLine {
            glyphs: Vec<PendingGlyph>,
            natural_width: f32,
        }
        let mut lines: Vec<PendingLine> = Vec::new();
        let mut current = PendingLine {
            glyphs: Vec::new(),
            natural_width: 0.0,
        };
        let wrap = style.wrap;
        let mut utf16_cursor: u32 = 0;

        let compute_glyph = |ch: char, utf16_start: u32| -> Option<PendingGlyph> {
            let run = run_style_at(utf16_start);
            let family = if run.mono {
                FamilyKey::Monospace
            } else {
                base_family.clone()
            };
            let key = FontKey {
                family,
                weight: run.weight(style.weight),
                italic: run.italic,
            };
            let face = self.font_for_char(ch, &key)?;
            let glyph_id = ttf_parser::Face::parse(&face.data, face.index)
                .ok()
                .and_then(|parsed| parsed.glyph_index(ch))
                .map(|id| id.0)
                .unwrap_or(0);
            let advance = Self::advance(&face, glyph_id, style.size);
            Some(PendingGlyph {
                ch,
                utf16_start,
                utf16_len: ch.len_utf16() as u32,
                face,
                glyph_id,
                advance,
                run,
            })
        };

        let flush_line = |pending: &mut PendingLine, lines: &mut Vec<PendingLine>| {
            lines.push(PendingLine {
                glyphs: std::mem::take(&mut pending.glyphs),
                natural_width: pending.natural_width,
            });
            pending.natural_width = 0.0;
        };

        for ch in text.chars() {
            let utf16_start = utf16_cursor;
            utf16_cursor += ch.len_utf16() as u32;
            if ch == '\r' {
                continue;
            }
            if ch == '\n' {
                flush_line(&mut current, &mut lines);
                continue;
            }
            let Some(glyph) = compute_glyph(ch, utf16_start) else {
                continue;
            };
            if wrap
                && !current.glyphs.is_empty()
                && current.natural_width + glyph.advance > max_width + 0.01
            {
                let break_at = current
                    .glyphs
                    .iter()
                    .rposition(|item| item.ch == ' ' || item.ch == '\t');
                if let Some(index) = break_at {
                    if index + 1 < current.glyphs.len() || index == 0 {
                        let tail: Vec<PendingGlyph> = current.glyphs.split_off(index + 1);
                        let had_tail = !tail.is_empty();
                        let removed_space = current.glyphs.pop();
                        let removed_advance = removed_space.as_ref().map_or(0.0, |g| g.advance);
                        current.natural_width = (current.natural_width - removed_advance).max(0.0);
                        flush_line(&mut current, &mut lines);
                        for tail_glyph in tail {
                            current.natural_width += tail_glyph.advance;
                            current.glyphs.push(tail_glyph);
                        }
                        if had_tail && current.natural_width + glyph.advance > max_width + 0.01 {
                            flush_line(&mut current, &mut lines);
                        }
                    } else {
                        current.glyphs.pop();
                        current.natural_width = (current.natural_width - glyph.advance).max(0.0);
                        flush_line(&mut current, &mut lines);
                    }
                } else {
                    flush_line(&mut current, &mut lines);
                }
            }
            current.natural_width += glyph.advance;
            current.glyphs.push(glyph);
        }
        flush_line(&mut current, &mut lines);
        if lines.is_empty() {
            lines.push(PendingLine {
                glyphs: Vec::new(),
                natural_width: 0.0,
            });
        }

        let mut first_face = None;
        for line in &lines {
            if let Some(g) = line.glyphs.first() {
                first_face = Some(g.face.clone());
                break;
            }
        }
        let face = first_face.or_else(|| {
            self.font_for_char(
                '中',
                &FontKey {
                    family: base_family,
                    weight: style.weight,
                    italic: false,
                },
            )
        })?;
        let (ascent, descent) = Self::face_metrics(&face, style.size);
        let (line_height, baseline_in_line) = match style.line_spacing {
            Some(UniformLineSpacing { height, baseline }) => (height, baseline),
            None => (ascent + descent, ascent),
        };

        let line_count = lines.len();
        let total_height = line_height * line_count as f32;
        let y_offset = if style.paragraph == ParagraphAlign::Center && max_height > total_height {
            (max_height - total_height) * 0.5
        } else {
            0.0
        };

        let mut layout_lines = Vec::with_capacity(line_count);
        let mut glyphs = Vec::new();
        let mut max_line_width = 0.0f32;
        for (line_index, line) in lines.into_iter().enumerate() {
            let top = y_offset + line_index as f32 * line_height;
            let baseline = top + baseline_in_line;
            let visible_end = line
                .glyphs
                .iter()
                .rposition(|g| !g.ch.is_whitespace())
                .map_or(0, |index| index + 1);
            let visible_width: f32 = line.glyphs[..visible_end].iter().map(|g| g.advance).sum();
            let x_offset = if style.align == TextAlign::Center && max_width > visible_width {
                (max_width - visible_width) * 0.5
            } else {
                0.0
            };
            let glyph_start = glyphs.len();
            let mut pen_x = x_offset;
            for g in line.glyphs {
                glyphs.push(Glyph {
                    utf16_start: g.utf16_start,
                    utf16_len: g.utf16_len,
                    x: pen_x,
                    baseline,
                    size: style.size,
                    face: g.face,
                    glyph_id: g.glyph_id,
                    advance: g.advance,
                    underline: g.run.underline,
                    strikethrough: g.run.strikethrough,
                });
                pen_x += g.advance;
            }
            max_line_width = max_line_width.max(visible_width);
            layout_lines.push(LayoutLine {
                top,
                x: x_offset,
                glyph_start,
                glyph_end: glyphs.len(),
            });
        }

        Some(Layout {
            width: max_line_width,
            height: total_height,
            top: y_offset,
            line_count: line_count as u32,
            line_height,
            lines: layout_lines,
            glyphs,
        })
    }
}

impl Default for LinuxText {
    fn default() -> Self {
        Self::new()
    }
}

impl TextEngine for LinuxText {
    type Layout = Layout;

    fn layout(
        &self,
        text: &str,
        style: &TextStyle<'_>,
        max_width: f32,
        max_height: f32,
    ) -> Option<Self::Layout> {
        self.layout_internal(text, style, &[], max_width, max_height)
    }

    fn layout_rich(
        &self,
        text: &str,
        style: &TextStyle<'_>,
        runs: &[TextRun],
        max_width: f32,
        max_height: f32,
    ) -> Option<Self::Layout> {
        if runs.is_empty() {
            return self.layout(text, style, max_width, max_height);
        }
        self.layout_internal(text, style, runs, max_width, max_height)
    }

    fn metrics(&self, layout: &Self::Layout) -> TextMetrics {
        TextMetrics {
            left: 0.0,
            top: layout.top,
            width: layout.width,
            height: layout.height,
            line_count: layout.line_count,
        }
    }

    fn hit_test(&self, layout: &Self::Layout, point: Point) -> u32 {
        let Some(line) = layout
            .lines
            .iter()
            .find(|line| point.y >= line.top && point.y < line.top + layout.line_height)
            .or_else(|| layout.lines.last())
        else {
            return 0;
        };
        if let Some(first) = layout.glyphs.get(line.glyph_start) {
            if point.x <= first.x {
                return first.utf16_start;
            }
        }
        for glyph in &layout.glyphs[line.glyph_start..line.glyph_end] {
            if point.x < glyph.x + glyph.advance {
                if point.x < glyph.x + glyph.advance * 0.5 {
                    return glyph.utf16_start;
                }
                return glyph.utf16_start + glyph.utf16_len;
            }
        }
        layout
            .glyphs
            .get(line.glyph_end.saturating_sub(1))
            .map(|g| g.utf16_start + g.utf16_len)
            .unwrap_or(0)
    }

    fn caret_rect(&self, layout: &Self::Layout, index: u32) -> Rect {
        for line in &layout.lines {
            let line_start = layout
                .glyphs
                .get(line.glyph_start)
                .map_or(0, |g| g.utf16_start);
            let line_end = layout
                .glyphs
                .get(line.glyph_end.saturating_sub(1))
                .map_or(line_start, |g| g.utf16_start + g.utf16_len);
            if index >= line_start && (index <= line_end || line.glyph_start == line.glyph_end) {
                let x = layout.glyphs[line.glyph_start..line.glyph_end]
                    .iter()
                    .find_map(|g| {
                        if index >= g.utf16_start && index < g.utf16_start + g.utf16_len {
                            Some(g.x)
                        } else if index == g.utf16_start + g.utf16_len {
                            Some(g.x + g.advance)
                        } else {
                            None
                        }
                    })
                    .unwrap_or(line.x);
                return Rect::new(x, line.top, x, line.top + layout.line_height);
            }
        }
        Rect::new(0.0, 0.0, 0.0, layout.line_height)
    }

    fn range_rects(&self, layout: &Self::Layout, start: u32, len: u32) -> Vec<Rect> {
        if len == 0 {
            return Vec::new();
        }
        let end = start.saturating_add(len);
        let mut rects = Vec::new();
        for line in &layout.lines {
            let mut min_x: Option<f32> = None;
            let mut max_x: Option<f32> = None;
            for glyph in &layout.glyphs[line.glyph_start..line.glyph_end] {
                let glyph_end = glyph.utf16_start + glyph.utf16_len;
                if glyph_end > start && glyph.utf16_start < end {
                    min_x = Some(min_x.map_or(glyph.x, |v: f32| v.min(glyph.x)));
                    max_x = Some(max_x.map_or(glyph.x + glyph.advance, |v: f32| {
                        v.max(glyph.x + glyph.advance)
                    }));
                }
            }
            if let (Some(left), Some(right)) = (min_x, max_x) {
                rects.push(Rect::new(
                    left,
                    line.top,
                    right,
                    line.top + layout.line_height,
                ));
            }
        }
        rects
    }
}
