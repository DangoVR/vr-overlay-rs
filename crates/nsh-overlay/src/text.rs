use std::cell::{RefCell, RefMut};
use std::sync::{Arc, OnceLock};

use cosmic_text::{
    Align, Attrs, AttrsList, Buffer, Color, Ellipsize, EllipsizeHeightLimit, Family, FeatureTag,
    FontSystem, LayoutRun, Metrics, PhysicalGlyph, Renderer, Shaping, Style, SwashCache,
    UnderlineStyle, Weight, Wrap, fontdb, render_decoration,
    skrifa::{FontRef, MetadataProvider, Tag},
};
use nsh_core::platform::Locale;
use nsh_core::{
    AttributedText, DecorationStyle, EllipsizeMode, FamilyName, Points, ResolvedTextStyle, Size,
    TextAlign, TextEngine, TextLayout, TextLine, font_families, text_edit,
};
use tiny_skia::{FilterQuality, IntRect, Paint, Pattern, Pixmap, SpreadMode, Transform};

pub(crate) struct Fonts {
    scale: f32,
    system: RefCell<FontSystem>,
    sans_families: &'static [&'static str],
    regional_sans: RefCell<Option<RegionalSans>>,
    cache: RefCell<SwashCache>,
}

pub(crate) struct Prepared {
    buffer: RefCell<Buffer>,
    max_lines: usize,
    direction_mark: usize,
    natural_height: bool,
}

impl Prepared {
    fn runs<'a>(&self, buffer: &'a Buffer) -> impl Iterator<Item = LayoutRun<'a>> {
        let lines = buffer
            .lines
            .iter()
            .filter_map(|line| line.layout_opt())
            .flatten();
        let natural = self.natural_height;
        let mut top = 0.0;
        buffer
            .layout_runs()
            .zip(lines)
            .take(self.max_lines)
            .map(move |(mut run, line)| {
                if natural {
                    let height = line.max_ascent + line.max_descent;
                    if height > 0.0 {
                        run.line_height = height;
                        run.line_y = top + line.max_ascent;
                    } else {
                        run.line_y += top - run.line_top;
                    }
                    run.line_top = top;
                    top += run.line_height;
                }
                run
            })
    }
}

struct Layout {
    lines: Vec<TextLine>,
    raster: Option<(IntRect, Pixmap)>,
}

fn sans_families(locale: Locale) -> &'static [&'static str] {
    let script = locale.as_str().split('-').nth(1);
    match (locale.language(), script, locale.region()) {
        ("zh", Some("Hans"), _) => SIMPLIFIED_CHINESE,
        ("zh", _, Some("HK" | "MO")) => &[
            "Noto Sans HK",
            "Noto Sans CJK HK",
            "PingFang HK",
            "Noto Sans TC",
            "Noto Sans CJK TC",
            "Microsoft JhengHei UI",
            "Microsoft JhengHei",
        ],
        ("zh", Some("Hant"), _) | ("zh", _, Some("TW")) => &[
            "Noto Sans TC",
            "Noto Sans CJK TC",
            "Microsoft JhengHei UI",
            "Microsoft JhengHei",
            "PingFang TC",
        ],
        ("zh", _, _) => SIMPLIFIED_CHINESE,
        ("ja", _, _) => &[
            "Noto Sans JP",
            "Noto Sans CJK JP",
            "Yu Gothic UI",
            "Yu Gothic",
            "Meiryo UI",
            "Meiryo",
            "Hiragino Sans",
        ],
        ("ko", _, _) => &[
            "Noto Sans KR",
            "Noto Sans CJK KR",
            "Malgun Gothic",
            "Apple SD Gothic Neo",
        ],
        _ => &[],
    }
}

const SIMPLIFIED_CHINESE: &[&str] = &[
    "Noto Sans SC UI",
    "Noto Sans SC",
    "Noto Sans CJK SC",
    "Microsoft YaHei UI",
    "Microsoft YaHei",
    "PingFang SC",
];

struct RegionalSans {
    name: &'static str,
    weights: Vec<(u16, u16)>,
}

impl RegionalSans {
    fn resolve(db: &fontdb::Database, names: &[&'static str]) -> Option<Self> {
        for &name in names {
            let mut weights = Vec::new();
            for face in db
                .faces()
                .filter(|f| f.families.iter().any(|(n, _)| n == name))
            {
                let range = db.with_face_data(face.id, |data, index| {
                    let font = FontRef::from_index(data, index).ok()?;
                    let axis = font.axes().get_by_tag(Tag::new(b"wght"))?;
                    Some((
                        axis.min_value().ceil() as u16,
                        axis.max_value().floor() as u16,
                    ))
                });
                weights.push(range.flatten().unwrap_or((face.weight.0, face.weight.0)));
            }
            if !weights.is_empty() {
                return Some(Self { name, weights });
            }
        }
        None
    }

    // cosmic-text skips a family entirely if no face supports the requested weight.
    fn nearest_weight(&self, requested: u16) -> Weight {
        Weight(
            self.weights
                .iter()
                .map(|&(min, max)| requested.clamp(min, max))
                .min_by_key(|w| w.abs_diff(requested))
                .unwrap_or(requested),
        )
    }
}

fn configure_generic_families(db: &mut fontdb::Database) {
    db.set_monospace_family("Noto Sans Mono");
    db.set_sans_serif_family("Open Sans");
    db.set_serif_family("DejaVu Serif");
    for (generic, names) in [
        (
            Family::SansSerif,
            &["Segoe UI", "Noto Sans", "DejaVu Sans", "Liberation Sans"][..],
        ),
        (
            Family::Monospace,
            &[
                "Consolas",
                "Noto Sans Mono",
                "DejaVu Sans Mono",
                "Liberation Mono",
            ][..],
        ),
        (
            Family::Serif,
            &[
                "Times New Roman",
                "Noto Serif",
                "DejaVu Serif",
                "Liberation Serif",
            ][..],
        ),
    ] {
        if let Some(name) = names.iter().copied().find(|name| {
            db.query(&fontdb::Query {
                families: &[Family::Name(name)],
                ..Default::default()
            })
            .is_some()
        }) {
            match generic {
                Family::Monospace => db.set_monospace_family(name),
                Family::Serif => db.set_serif_family(name),
                _ => db.set_sans_serif_family(name),
            }
        }
    }
}

fn base_system_font_db() -> &'static fontdb::Database {
    static SYSTEM_FONT_DB: OnceLock<fontdb::Database> = OnceLock::new();
    SYSTEM_FONT_DB.get_or_init(|| {
        let mut db = fontdb::Database::new();
        db.load_system_fonts();
        configure_generic_families(&mut db);
        db
    })
}

impl Fonts {
    pub(crate) fn new(
        scale: f32,
        locale: Locale,
        files: &[&std::path::Path],
    ) -> Result<Self, String> {
        let mut db = base_system_font_db().clone();
        if !files.is_empty() {
            for file in files {
                let before = db.len();
                db.load_font_file(file)
                    .map_err(|e| format!("{}: {e}", file.display()))?;
                if db.len() == before {
                    return Err(format!("{}: no font faces found", file.display()));
                }
            }
            configure_generic_families(&mut db);
        }
        let sans_families = sans_families(locale);
        let regional_sans = RegionalSans::resolve(&db, sans_families);
        Ok(Self {
            scale,
            sans_families,
            regional_sans: RefCell::new(regional_sans),
            system: RefCell::new(FontSystem::new_with_locale_and_db(
                locale.as_str().into(),
                db,
            )),
            cache: RefCell::new(SwashCache::new()),
        })
    }

    fn flow<'a>(&self, prepared: &'a Prepared, width: Option<Points>) -> RefMut<'a, Buffer> {
        let mut buffer = prepared.buffer.borrow_mut();
        buffer.set_size(width.map(|w| w.0 * self.scale), None);
        buffer.shape_until_scroll(&mut self.system.borrow_mut(), false);
        buffer
    }
}

fn color(value: nsh_core::Color) -> Color {
    let [r, g, b, a] = value.0.to_be_bytes();
    Color::rgba(r, g, b, a)
}

fn metrics(style: &ResolvedTextStyle, scale: f32) -> Metrics {
    let size = style.font_size.0.max(0.01) * scale;
    let height = if style.line_height.0 > 0.0 {
        style.line_height.0 * scale
    } else {
        size
    };
    Metrics::new(size, height)
}

fn attributes<'a>(
    style: &ResolvedTextStyle,
    db: &'a fontdb::Database,
    regional_sans: Option<&RegionalSans>,
    scale: f32,
    strut: f32,
) -> Attrs<'a> {
    let family = style.font_family.and_then(|family| {
        font_families(&family.name()).find_map(|name| match name {
            FamilyName::Monospace => Some(Family::Monospace),
            FamilyName::Serif => Some(Family::Serif),
            FamilyName::Named(name) => db.faces().find_map(|face| {
                face.families
                    .iter()
                    .find(|(f, _)| f.eq_ignore_ascii_case(name))
                    .map(|(f, _)| Family::Name(f))
            }),
            _ => Some(Family::SansSerif),
        })
    });
    let (family, weight) = match (family.unwrap_or(Family::SansSerif), regional_sans) {
        (Family::SansSerif, Some(sans)) => (
            Family::Name(sans.name),
            sans.nearest_weight(style.font_weight),
        ),
        (family, _) => (family, Weight(style.font_weight)),
    };
    let mut m = metrics(style, scale);
    m.line_height = m.line_height.max(strut);
    let mut attrs = Attrs::new()
        .family(family)
        .weight(weight)
        .style(if style.italic {
            Style::Italic
        } else {
            Style::Normal
        })
        .metrics(m)
        .letter_spacing(style.letter_spacing.0 * scale / m.font_size)
        .color(if style.hidden {
            Color(0)
        } else {
            color(style.color)
        })
        .metadata((style.baseline_shift.0 * scale).to_bits() as usize);
    for (tag, value) in style.font_feature_settings.effective(style.font_variant) {
        attrs.font_features.set(FeatureTag::new(&tag), value);
    }
    if !style.hidden {
        if style.decoration.underline {
            attrs = attrs.underline(if style.decoration_style == DecorationStyle::Double {
                UnderlineStyle::Double
            } else {
                UnderlineStyle::Single
            });
        }
        if style.decoration.line_through {
            attrs = attrs.strikethrough();
        }
        if let Some(c) = style.decoration_color {
            attrs = attrs
                .underline_color(color(c))
                .strikethrough_color(color(c));
        }
    }
    attrs
}

impl TextEngine for Fonts {
    type Prepared = Prepared;

    fn register_font(&self, data: &[u8]) -> Result<(), String> {
        let data = nsh_core::font_data(data)?.into_owned();
        let source = fontdb::Source::Binary(Arc::new(data));
        let mut system = self.system.borrow_mut();
        let db = system.db_mut();
        if db.load_font_source(source).is_empty() {
            return Err("No font faces found in overlay font data".into());
        }
        *self.regional_sans.borrow_mut() = RegionalSans::resolve(db, self.sans_families);
        Ok(())
    }

    fn prepare(&self, text: &AttributedText) -> Prepared {
        let system = self.system.borrow();
        let root = text.paragraph_strut_or_first();
        let m = metrics(&root, self.scale);
        let sans = self.regional_sans.borrow();
        let attrs =
            |style| attributes(style, system.db(), sans.as_ref(), self.scale, m.line_height);
        let default = attrs(text.spans.first().map_or(&root, |s| &s.style));
        let mut buffer = Buffer::new_empty(m);
        let align = match text.align {
            TextAlign::Auto if text.rtl => Some(Align::Right),
            TextAlign::Auto => None,
            TextAlign::Left => Some(Align::Left),
            TextAlign::Right => Some(Align::Right),
            TextAlign::Center => Some(Align::Center),
            TextAlign::Justify => Some(Align::Justified),
        };
        buffer.set_text(&text.text, &default, Shaping::Advanced, align);
        let mark = match text.writing_direction {
            Some(true) => "\u{200f}",
            Some(false) => "\u{200e}",
            None => "",
        };
        if text.spans.len() > 1 || !mark.is_empty() {
            let mut spans = text.spans.iter().peekable();
            let mut offset = 0;
            for line in &mut buffer.lines {
                let mut list = AttrsList::new(&default);
                let mut start = 0;
                while let Some(span) = spans.peek() {
                    if span.end <= offset {
                        spans.next();
                        continue;
                    }
                    let rest = &line.text()[start..];
                    if rest.is_empty() {
                        break;
                    }
                    let len = text_edit::utf16_to_byte(rest, span.end - offset);
                    list.add_span(
                        start + mark.len()..start + mark.len() + len,
                        &attrs(&span.style),
                    );
                    offset += text_edit::utf16_len(&rest[..len]) as u32;
                    start += len;
                }
                offset += line.ending().as_str().len() as u32;
                if mark.is_empty() {
                    line.set_attrs_list(list);
                } else {
                    let marked = format!("{mark}{}", line.text());
                    line.set_text(marked, line.ending(), list);
                }
            }
        }
        if text.no_wrap {
            buffer.set_wrap(Wrap::None);
        }
        let max_lines = if text.max_lines == 0 {
            usize::MAX
        } else {
            let limit = EllipsizeHeightLimit::Lines(text.max_lines as usize);
            buffer.set_ellipsize(match text.ellipsize {
                EllipsizeMode::Tail => Ellipsize::End(limit),
                EllipsizeMode::Head => Ellipsize::Start(limit),
                EllipsizeMode::Middle => Ellipsize::Middle(limit),
                EllipsizeMode::Clip => Ellipsize::None,
            });
            text.max_lines as usize
        };
        Prepared {
            buffer: RefCell::new(buffer),
            max_lines,
            direction_mark: mark.len(),
            natural_height: root.line_height.0 <= 0.0
                && text.spans.iter().all(|s| s.style.line_height.0 <= 0.0),
        }
    }

    fn measure(&self, prepared: &Prepared, width: Option<Points>) -> Size<Points> {
        let buffer = self.flow(prepared, width);
        let mut w = 0.0_f32;
        let mut h = 0.0;
        for run in prepared.runs(&buffer) {
            w = w.max(run.line_w);
            h = run.line_top + run.line_height;
        }
        Size::new(Points(w / self.scale), Points(h / self.scale))
    }

    fn first_baseline(&self, prepared: &Prepared, width: Points) -> Option<Points> {
        let buffer = self.flow(prepared, Some(width));
        prepared
            .runs(&buffer)
            .next()
            .map(|run| Points(run.line_y / self.scale))
    }

    fn layout(&self, prepared: &Prepared, size: Size<Points>) -> TextLayout {
        let buffer = self.flow(prepared, Some(size.width));
        let mut raster = Raster {
            system: &mut self.system.borrow_mut(),
            cache: &mut self.cache.borrow_mut(),
            parts: Vec::new(),
        };
        let mut lines = Vec::new();
        let mut paragraph = 0;
        let mut offset = 0;
        let mut byte = prepared.direction_mark;
        let pt = |v: f32| Points(v / self.scale);
        for run in prepared.runs(&buffer) {
            if paragraph != run.line_i {
                let prev = &buffer.lines[paragraph];
                offset += text_edit::utf16_len(&prev.text()[byte..]) as u32
                    + prev.ending().as_str().len() as u32;
                paragraph = run.line_i;
                byte = prepared.direction_mark;
            }
            let mut left = f32::INFINITY;
            let mut start = run.text.len();
            let mut end = 0;
            for glyph in run.glyphs {
                let shift = f32::from_bits(glyph.metadata as u32);
                let physical = glyph.physical((0.0, run.line_y - shift), 1.0);
                raster.glyph(physical, glyph.color_opt.unwrap_or(Color(0)));
                left = left.min(glyph.x);
                start = start.min(glyph.start);
                end = end.max(glyph.end);
            }
            render_decoration(&mut raster, &run, Color(0));
            let start = start.max(byte);
            let end = end.max(start);
            let first = offset + text_edit::utf16_len(&run.text[byte..start]) as u32;
            offset = first + text_edit::utf16_len(&run.text[start..end]) as u32;
            byte = end;
            lines.push(TextLine {
                start: first,
                end: offset,
                x: pt(if left.is_finite() { left } else { 0.0 }),
                y: pt(run.line_top),
                width: pt(run.line_w),
                height: pt(run.line_height),
                ascender: pt(run.line_y - run.line_top),
                descender: pt(run.line_top + run.line_height - run.line_y),
                ..Default::default()
            });
        }
        TextLayout(Arc::new(Layout {
            lines,
            raster: raster.finish(),
        }))
    }

    fn lines(&self, layout: &TextLayout) -> Vec<TextLine> {
        layout
            .downcast::<Layout>()
            .map_or_else(Vec::new, |l| l.lines.clone())
    }
}

struct Raster<'a> {
    system: &'a mut FontSystem,
    cache: &'a mut SwashCache,
    parts: Vec<(IntRect, Color, Option<PhysicalGlyph>)>,
}

impl Renderer for Raster<'_> {
    fn rectangle(&mut self, x: i32, y: i32, w: u32, h: u32, color: Color) {
        if let Some(rect) = IntRect::from_xywh(x, y, w, h) {
            self.parts.push((rect, color, None));
        }
    }

    fn glyph(&mut self, glyph: PhysicalGlyph, color: Color) {
        if color.a() == 0 {
            return;
        }
        if let Some(image) = self.cache.get_image(self.system, glyph.cache_key) {
            let p = image.placement;
            if let Some(rect) =
                IntRect::from_xywh(glyph.x + p.left, glyph.y - p.top, p.width, p.height)
            {
                self.parts.push((rect, color, Some(glyph)));
            }
        }
    }
}

impl Raster<'_> {
    fn finish(self) -> Option<(IntRect, Pixmap)> {
        let mut bounds = self.parts.first()?.0;
        for (r, _, _) in &self.parts[1..] {
            bounds = IntRect::from_ltrb(
                bounds.left().min(r.left()),
                bounds.top().min(r.top()),
                bounds.right().max(r.right()),
                bounds.bottom().max(r.bottom()),
            )?;
        }
        let mut pixmap = Pixmap::new(bounds.width(), bounds.height())?;
        for (rect, base, glyph) in self.parts {
            if let Some(glyph) = glyph {
                let data = pixmap.data_mut();
                self.cache
                    .with_pixels(self.system, glyph.cache_key, base, |x, y, pixel| {
                        let [r, g, b, coverage] = pixel.as_rgba();
                        let a = (u32::from(coverage) * u32::from(base.a()) + 127) / 255;
                        if a == 0 {
                            return;
                        }
                        let x = (glyph.x + x - bounds.x()) as usize;
                        let y = (glyph.y + y - bounds.y()) as usize;
                        let i = (y * bounds.width() as usize + x) * 4;
                        for (dst, src) in data[i..i + 4].iter_mut().zip([r, g, b, 255]) {
                            *dst = ((u32::from(src) * a + u32::from(*dst) * (255 - a) + 127) / 255)
                                as u8;
                        }
                    });
            } else {
                let [r, g, b, a] = base.as_rgba();
                let mut paint = Paint::default();
                paint.set_color_rgba8(r, g, b, a);
                let local = rect.translate(-bounds.x(), -bounds.y())?;
                pixmap.fill_rect(local.to_rect(), &paint, Transform::identity(), None);
            }
        }
        Some((bounds, pixmap))
    }
}

pub(crate) fn paint(
    layout: &TextLayout,
    target: &mut Pixmap,
    origin: [f32; 2],
    clip: IntRect,
    opacity: f32,
) {
    let Some((bounds, raster)) = layout.downcast::<Layout>().and_then(|l| l.raster.as_ref()) else {
        return;
    };
    let Some(rect) = bounds.translate(origin[0].round() as i32, origin[1].round() as i32) else {
        return;
    };
    let Some(visible) = rect.intersect(&clip) else {
        return;
    };
    let paint = Paint {
        shader: Pattern::new(
            raster.as_ref(),
            SpreadMode::Pad,
            FilterQuality::Nearest,
            opacity,
            Transform::from_translate(rect.x() as f32, rect.y() as f32),
        ),
        anti_alias: false,
        ..Default::default()
    };
    target.fill_rect(visible.to_rect(), &paint, Transform::identity(), None);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semibold_uses_the_nearest_static_face_or_the_exact_variable_weight() {
        let mut sans = RegionalSans {
            name: "Noto Sans CJK SC",
            weights: vec![(400, 400), (700, 700)],
        };
        assert_eq!(sans.nearest_weight(600), Weight(700));
        sans.weights = vec![(400, 700)];
        assert_eq!(sans.nearest_weight(600), Weight(600));
    }

    #[test]
    #[ignore = "uses installed regional CJK fonts"]
    fn regional_sans_shapes_han_at_body_and_heading_weights() {
        for (tag, region) in [
            ("zh-Hans-CN", "SC"),
            ("zh-Hant", "TC"),
            ("zh-TW", "TC"),
            ("zh-Hant-HK", "HK"),
            ("ja-JP", "JP"),
            ("ko-KR", "KR"),
        ] {
            let fonts = Fonts::new(1.0, Locale::parse(tag).unwrap(), &[]).unwrap();
            let family = format!("Noto Sans CJK {region}");
            let standalone = format!("Noto Sans {region}");
            let matches_region = |face: &fontdb::FaceInfo| {
                face.families.iter().any(|(name, _)| {
                    name == &family
                        || name == &standalone
                        || (region == "SC" && name == "Noto Sans SC UI")
                })
            };
            if !fonts.system.borrow().db().faces().any(matches_region) {
                continue;
            }
            for font_weight in [400, 600] {
                let mut text = AttributedText::default();
                text.push(
                    "浅",
                    ResolvedTextStyle {
                        font_weight,
                        ..Default::default()
                    },
                );
                let prepared = fonts.prepare(&text);
                let buffer = fonts.flow(&prepared, None);
                let glyph = &buffer.layout_runs().next().unwrap().glyphs[0];
                assert_ne!(glyph.glyph_id, 0, "{tag} {font_weight}");
                let system = fonts.system.borrow();
                let face = system.db().face(glyph.font_id).unwrap();
                assert!(
                    matches_region(face),
                    "{tag} {font_weight}: {:?}",
                    face.families
                );
            }
        }
    }

    #[test]
    fn scaled_right_aligned_text_respects_clip_and_alpha() {
        let fonts = Fonts::new(2.0, Locale::EN_US, &[]).unwrap();
        let mut text = AttributedText {
            align: TextAlign::Right,
            ..Default::default()
        };
        text.push(
            "WW",
            ResolvedTextStyle {
                color: nsh_core::Color::rgba(255, 0, 0, 128),
                line_height: Points(24.0),
                ..Default::default()
            },
        );
        let prepared = fonts.prepare(&text);
        let measured = fonts.measure(&prepared, None);
        assert_eq!(measured.height, Points(24.0));
        let layout = fonts.layout(&prepared, Size::new(Points(120.0), measured.height));
        let mut target = Pixmap::new(280, 64).unwrap();
        let clip = IntRect::from_xywh(0, 0, 248, 64).unwrap();
        paint(&layout, &mut target, [20.0, 6.0], clip, 0.5);
        let mut ink = false;
        for (i, pixel) in target.pixels().iter().enumerate() {
            if pixel.alpha() != 0 {
                ink = true;
                let x = (i % 280) as f32;
                assert!(x >= 260.0 - measured.width.0 * 2.0 - 2.0 && x < 248.0);
                assert_eq!(pixel.red(), pixel.alpha());
                assert_eq!((pixel.green(), pixel.blue()), (0, 0));
                assert!(pixel.alpha() <= 65);
            }
        }
        assert!(ink);
    }
}
