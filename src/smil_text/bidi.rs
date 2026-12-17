//! Shape bidirectional captions and captions that request system typefaces. Keep the font database
//! shared, but release glyph pixels and GPU storage with the visible caption.
use super::{Mode, Style, Text, Writing};
use cosmic_text::{
    Attrs, Buffer, Family, FontSystem, Metrics, Shaping, SwashCache, SwashContent, SwashImage,
};
use eframe::egui::{self, Color32, ColorImage, Pos2, Rect, Vec2, pos2, vec2};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
};

pub(super) fn needed(text: &str) -> bool {
    use unicode_bidi::BidiClass::*;
    !text.is_ascii()
        && text
            .chars()
            .any(|c| matches!(unicode_bidi::bidi_class(c), R | AL | RLE | RLO | RLI))
}

// COSMIC requires at least one matching face, even on minimal kiosk images.
// Reuse the UI's embedded fonts when the device has no regular face.
fn ensure_regular(fonts: &mut FontSystem) {
    if !fonts.db().faces().any(|face| {
        face.style == cosmic_text::Style::Normal && face.stretch == cosmic_text::Stretch::Normal
    }) {
        for data in egui::FontDefinitions::default().font_data.values() {
            fonts.db_mut().load_font_data(data.font.to_vec());
        }
    }
}

// Only installed font names are retained. A playlist cannot grow this table.
pub(super) fn family(list: &str) -> Family<'static> {
    static NAMES: OnceLock<HashMap<String, String>> = OnceLock::new();
    for name in list
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        match name {
            "monospace" => return Family::Monospace,
            "sansSerif" | "sans-serif" => return Family::SansSerif,
            "serif" => return Family::Serif,
            _ => {}
        }
        let names = NAMES.get_or_init(|| {
            fonts()
                .db()
                .faces()
                .flat_map(|face| &face.families)
                .map(|(name, _)| (name.to_lowercase(), name.clone()))
                .collect()
        });
        if let Some(found) = names.get(&name.trim_matches(['\'', '"']).to_lowercase()) {
            return Family::Name(found);
        }
    }
    Family::Monospace
}

fn configure_families(system: &mut FontSystem) {
    ensure_regular(system);
    let db = system.db_mut();
    // The font database's generic defaults are not installed on every OS.
    let installed = |names: &[&'static str]| {
        names.iter().copied().find(|name| {
            db.faces()
                .any(|f| f.families.iter().any(|(n, _)| n == name))
        })
    };
    let serif = installed(&[
        "Times New Roman",
        "Times",
        "Noto Serif",
        "Liberation Serif",
        "DejaVu Serif",
        "Georgia",
    ]);
    let sans = installed(&[
        "Arial",
        "Helvetica",
        "Noto Sans",
        "Liberation Sans",
        "DejaVu Sans",
        "Open Sans",
        "Ubuntu",
    ]);
    let mono = installed(&[
        "Menlo",
        "Consolas",
        "DejaVu Sans Mono",
        "Liberation Mono",
        "Noto Sans Mono",
        "Courier New",
        "Hack",
    ]);
    if let Some(name) = serif {
        db.set_serif_family(name);
    }
    if let Some(name) = sans {
        db.set_sans_serif_family(name);
    }
    if let Some(name) = mono {
        db.set_monospace_family(name);
    } else if let Some(data) = egui::FontDefinitions::default().font_data.get("Hack") {
        db.load_font_data(data.font.to_vec());
        db.set_monospace_family("Hack");
    }
}

fn fonts() -> std::sync::MutexGuard<'static, FontSystem> {
    static SYSTEM: OnceLock<Mutex<FontSystem>> = OnceLock::new();
    SYSTEM
        .get_or_init(|| {
            let mut system = FontSystem::new();
            configure_families(&mut system);
            Mutex::new(system)
        })
        .lock()
        .unwrap()
}

// Match the closest real face in the selected family. Asking COSMIC for
// an unavailable exact weight can otherwise select an unrelated family.
fn font_attrs(fonts: &FontSystem, s: Style) -> Attrs<'static> {
    use cosmic_text::{Style as Slant, Weight, fontdb::Query};
    let query = Query {
        families: &[s.family],
        weight: if s.bold { Weight::BOLD } else { Weight::NORMAL },
        style: if s.italic {
            Slant::Italic
        } else {
            Slant::Normal
        },
        ..Default::default()
    };
    let db = fonts.db();
    let attrs = Attrs::new().family(s.family);
    match db.query(&query).and_then(|id| db.face(id)) {
        Some(face) => attrs
            .weight(face.weight)
            .style(face.style)
            .stretch(face.stretch),
        None => attrs.weight(query.weight),
    }
}

fn metrics(style: Style, scale: f32) -> Metrics {
    let size = (style.size * scale).clamp(1., 512.);
    Metrics::new(size, size * 1.25)
}

fn shape(
    fonts: &mut FontSystem,
    text: &Text,
    end: usize,
    width: f32,
    scale: f32,
) -> (Buffer, Vec<Style>) {
    let style = text.style;
    let mut buffer = Buffer::new(fonts, metrics(style, scale));
    buffer.set_size(
        fonts,
        (style.wrap && style.mode != Mode::Crawl).then_some(width),
        None,
    );
    let first = text.fragments[end - 1].first;
    let mut styles = vec![style];
    let mut spans = Vec::new();
    let mut start = true;
    let mut faces = HashMap::new();
    for run in text.fragments[first..end].iter().flat_map(|f| &f.runs) {
        let s = run.style;
        let mut value = String::new();
        // COSMIC detects the first strong character per paragraph. Honor the
        // authored base direction even when the first word uses another script.
        for line in run.value.split_inclusive('\n') {
            let part = line.trim_end_matches('\n');
            if start {
                value.push(if s.writing == Writing::RlTb {
                    '\u{200f}'
                } else {
                    '\u{200e}'
                });
            }
            if let Some(c) = s.direction {
                value.push(c);
            }
            value.push_str(part);
            if s.direction.is_some() {
                value.push('\u{202c}');
            }
            start = line.ends_with('\n');
            if start {
                value.push('\n');
            }
        }
        let attrs = faces
            .entry((s.family, s.bold, s.italic))
            .or_insert_with(|| font_attrs(fonts, s))
            .clone()
            .metadata(styles.len())
            .metrics(metrics(s, scale));
        styles.push(s);
        spans.push((value, attrs));
    }
    buffer.set_rich_text(
        fonts,
        spans.iter().map(|(v, a)| (v.as_str(), a.clone())),
        &Attrs::new(),
        Shaping::Advanced,
        Some(cosmic_text::Align::Left),
    );
    (buffer, styles)
}

fn extent(buffer: &Buffer) -> Vec2 {
    buffer.layout_runs().fold(Vec2::ZERO, |v, r| {
        vec2(v.x.max(r.line_w), r.line_top + r.line_height)
    })
}

pub(super) fn measure(text: &Text, width: f32) -> Vec2 {
    extent(&shape(&mut fonts(), text, text.fragments.len(), width, 1.).0)
}

struct Atlas {
    image: ColorImage,
    x: usize,
    y: usize,
    next: usize,
}
#[derive(Clone, Copy)]
struct Slot {
    pixels: Rect,
    offset: Vec2,
    color: bool,
}

impl Atlas {
    fn new(side: usize) -> Self {
        let mut image = ColorImage::new([side, 1], Color32::TRANSPARENT);
        image.pixels[0] = Color32::WHITE;
        Self {
            image,
            x: 2,
            y: 1,
            next: 1,
        }
    }
    fn insert(&mut self, img: SwashImage, sideways: bool) -> Option<Slot> {
        let p = img.placement;
        let (src_w, src_h) = (p.width as usize, p.height as usize);
        let (w, h) = if sideways {
            (src_h, src_w)
        } else {
            (src_w, src_h)
        };
        let side = self.image.width();
        if self.x + w + 1 > side {
            self.x = 1;
            self.y = self.next;
        }
        if self.x + w + 1 > side || self.y + h + 1 > side {
            return None;
        }
        if self.y + h + 1 > self.next {
            self.next = self.y + h + 1;
            self.image.size[1] = self.next;
            self.image
                .pixels
                .resize(self.next * side, Color32::TRANSPARENT);
        }
        let color = img.content == SwashContent::Color;
        for i in 0..w * h {
            let pixel = match img.content {
                SwashContent::Mask => Color32::from_white_alpha(img.data[i]),
                SwashContent::Color => Color32::from_rgba_unmultiplied(
                    img.data[4 * i],
                    img.data[4 * i + 1],
                    img.data[4 * i + 2],
                    img.data[4 * i + 3],
                ),
                SwashContent::SubpixelMask => Color32::from_white_alpha(img.data[4 * i + 1]),
            };
            // Rotate in the atlas once so clipping and pointer sampling use
            // the same axis-aligned quads for upright and sideways glyphs.
            let (x, y) = (i % src_w, i / src_w);
            let (x, y) = if sideways { (src_h - 1 - y, x) } else { (x, y) };
            self.image.pixels[(self.y + y) * side + self.x + x] = pixel;
        }
        let pixels =
            Rect::from_min_size(pos2(self.x as f32, self.y as f32), vec2(w as f32, h as f32));
        self.x += w + 1;
        Some(Slot {
            pixels,
            offset: if sideways {
                vec2(p.top as f32 - src_h as f32, p.left as f32)
            } else {
                vec2(p.left as f32, -(p.top as f32))
            },
            color,
        })
    }
}

struct Quad {
    rect: Rect,
    pixels: Rect,
    tint: Color32,
}
struct Raster {
    atlas: Atlas,
    backgrounds: Vec<Quad>,
    glyphs: Vec<Quad>,
}
impl Raster {
    fn new(
        fonts: &mut FontSystem,
        buffer: &Buffer,
        styles: &[Style],
        size: Vec2,
        side: usize,
        ppp: f32,
    ) -> Option<Self> {
        let mut atlas = Atlas::new(side);
        let mut swash = SwashCache::new();
        let mut slots = HashMap::new();
        let mut backgrounds = vec![];
        let mut glyphs = vec![];

        let writing = styles[0].writing;
        for line in buffer.layout_runs() {
            let column = writing.column(size.y, line.line_top, line.line_height);
            let baseline = line.line_y - line.line_top;
            let align = line
                .glyphs
                .first()
                .map_or(styles[0], |g| styles[g.metadata])
                .alignment(false);
            let left = (size.x - line.line_w) * align.to_factor();
            for g in line.glyphs {
                let style = styles[g.metadata];
                if style.bg.a() > 0 && g.w > 0. {
                    backgrounds.push(Quad {
                        rect: Rect::from_min_size(
                            writing.axes(vec2(left + g.x, column)).to_pos2(),
                            writing.axes(vec2(g.w, line.line_height)),
                        ),
                        pixels: Rect::from_min_max(pos2(0.5, 0.5), pos2(0.5, 0.5)),
                        tint: style.bg,
                    });
                }
                let glyph = g.physical((0., 0.), ppp);
                let sideways = writing.vertical()
                    && line
                        .text
                        .get(g.start..)
                        .and_then(|s| s.chars().next())
                        .is_some_and(|c| {
                            matches!(
                                unicode_vo::char_orientation(c),
                                unicode_vo::Orientation::Rotated
                                    | unicode_vo::Orientation::TransformedOrRotated
                            )
                        });
                let key = (glyph.cache_key, sideways);
                if let std::collections::hash_map::Entry::Vacant(entry) = slots.entry(key) {
                    let slot = match swash.get_image_uncached(fonts, glyph.cache_key) {
                        Some(img) if img.placement.width > 0 && img.placement.height > 0 => {
                            let slot = atlas.insert(img, sideways);
                            if slot.is_none() && ppp > 0.03125 {
                                return None;
                            }
                            slot
                        }
                        _ => None,
                    };
                    entry.insert(slot);
                }
                if let Some(slot) = slots[&key] {
                    let pos = vec2(glyph.x as f32, glyph.y as f32) / ppp;
                    let anchor = if sideways {
                        pos2(column + line.line_height - baseline - pos.y, left + pos.x)
                    } else if writing.vertical() {
                        // Keep East Asian glyphs upright in the column cell.
                        let inset = (line.line_height - g.w) * 0.5;
                        pos2(
                            column + inset + (pos.x - g.x),
                            left + g.x - inset + baseline + pos.y,
                        )
                    } else {
                        pos2(left, line.line_y) + pos
                    };
                    let min = anchor + slot.offset / ppp;
                    glyphs.push(Quad {
                        rect: Rect::from_min_size(min, slot.pixels.size() / ppp),
                        pixels: slot.pixels,
                        tint: if slot.color {
                            Color32::from_white_alpha(style.fg.a())
                        } else {
                            style.fg
                        },
                    });
                }
            }
        }
        Some(Self {
            atlas,
            backgrounds,
            glyphs,
        })
    }
}

#[derive(Default)]
pub(crate) struct Cache(Option<Box<Frame>>);
struct Frame {
    key: (usize, f32, f32, f32),
    size: Vec2,
    rows: Vec<f32>,
    texture: egui::TextureHandle,
    image: Arc<ColorImage>,
    backgrounds: Vec<Quad>,
    glyphs: Vec<Quad>,
}
impl Cache {
    pub(super) fn layout(
        &mut self,
        text: &Text,
        end: usize,
        width: f32,
        scale: f32,
        ctx: &egui::Context,
    ) -> Vec2 {
        let key = (end, width, scale, ctx.pixels_per_point());
        if let Some(frame) = &self.0
            && frame.key == key
        {
            return frame.size;
        }
        let mut fonts = fonts();
        let (buffer, styles) = shape(&mut fonts, text, end, width, scale);
        let mut size = extent(&buffer);
        // Blocks with different alignments share the whole viewport.
        if text.style.mode != Mode::Crawl
            && styles
                .iter()
                .any(|s| s.alignment(false) != text.style.alignment(false))
        {
            size.x = width;
        }
        let rows = buffer.layout_runs().map(|r| r.line_top).collect();
        let side = ctx.input(|i| i.max_texture_side.min(2048));
        let mut ppp = ctx.pixels_per_point().min(2.);
        // Bound GPU memory even with hundreds of unique, oversized glyphs.
        let raster = loop {
            if let Some(r) = Raster::new(&mut fonts, &buffer, &styles, size, side, ppp) {
                break r;
            }
            ppp *= 0.5;
        };
        drop(fonts);
        let image = Arc::new(raster.atlas.image);
        let texture = ctx.load_texture("SMIL glyphs", image.clone(), egui::TextureOptions::LINEAR);
        self.0 = Some(Box::new(Frame {
            key,
            size,
            rows,
            texture,
            image,
            backgrounds: raster.backgrounds,
            glyphs: raster.glyphs,
        }));
        size
    }
    pub(crate) fn image(&self) -> &ColorImage {
        &self.0.as_ref().unwrap().image
    }
    pub(super) fn rows(&self) -> &[f32] {
        &self.0.as_ref().unwrap().rows
    }
    pub(super) fn paint(
        &self,
        origin: Pos2,
        bounds: Rect,
        region: crate::layout::Region,
    ) -> egui::Shape {
        let frame = self.0.as_ref().unwrap();
        let mut mesh = egui::Mesh::with_texture(frame.texture.id());
        let dim = frame.texture.size_vec2();
        for (quads, opacity) in [
            (&frame.backgrounds, region.media_background_opacity),
            (&frame.glyphs, region.media_opacity),
        ] {
            for q in quads {
                let rect = q.rect.translate(origin.to_vec2());
                if rect.intersects(bounds) {
                    let uv = Rect::from_min_max(
                        (q.pixels.min.to_vec2() / dim).to_pos2(),
                        (q.pixels.max.to_vec2() / dim).to_pos2(),
                    );
                    mesh.add_rect_with_uv(rect, uv, q.tint.gamma_multiply(opacity.unwrap_or(1.)));
                }
            }
        }
        egui::Shape::mesh(mesh)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smil_text::Styles;
    use roxmltree::Document;

    fn parse(xml: &str) -> Text {
        Text::parse(
            Document::parse(xml).unwrap().root_element(),
            &Styles::default(),
        )
        .unwrap()
    }

    #[test]
    fn sideways_glyph_pixels_and_bearings_rotate_clockwise() {
        let mut image = SwashImage::new();
        image.placement.width = 2;
        image.placement.height = 3;
        image.placement.left = -1;
        image.placement.top = 5;
        image.data = vec![1, 2, 3, 4, 5, 6];
        let mut atlas = Atlas::new(32);
        let slot = atlas.insert(image, true).unwrap();
        assert_eq!(slot.pixels.size(), vec2(3., 2.));
        assert_eq!(slot.offset, vec2(2., -1.));
        let x = slot.pixels.left() as usize;
        let y = slot.pixels.top() as usize;
        let pixels: Vec<_> = (0..6)
            .map(|i| atlas.image[(x + i % 3, y + i / 3)].a())
            .collect();
        assert_eq!(pixels, [5, 3, 1, 6, 4, 2]);
    }

    fn vertical_frame(text: &Text, view: Vec2, elapsed: i64) -> (Rect, Arc<egui::Mesh>) {
        let ctx = egui::Context::default();
        let mut frame = None;
        let _ = ctx.run(Default::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let bounds = Rect::from_min_size(pos2(10., 15.), view);
            let (rect, shape) = text.prepare(
                &painter,
                bounds,
                1.,
                (elapsed, false),
                &mut Cache::default(),
                Default::default(),
            );
            let egui::Shape::Mesh(mesh) = shape else {
                panic!("expected shaped vertical text")
            };
            frame = Some((rect, mesh));
        });
        frame.unwrap()
    }

    #[test]
    fn vertical_backgrounds_follow_column_order_and_alignment() {
        for mode in ["tb-lr", "tb-rl"] {
            let t = parse(&format!(
                r#"<smilText textWritingMode="{mode}" textAlign="end" textBackgroundColor="red">A<br/><span textBackgroundColor="blue">B</span></smilText>"#
            ));
            let (rect, mesh) = vertical_frame(&t, vec2(300., 180.), 0);
            let cell = |color| {
                mesh.vertices
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .find(|q| q[0].color == color)
                    .map(|[a, _, _, d]| Rect::from_min_max(a.pos, d.pos))
                    .unwrap()
            };
            let a = cell(Color32::RED);
            let b = cell(Color32::BLUE);
            assert_eq!(a.left() < b.left(), mode == "tb-lr");
            if mode == "tb-lr" {
                assert_eq!(rect.left(), 10.);
            } else {
                assert_eq!(rect.right(), 310.);
            }
            assert!((a.bottom() - 195.).abs() < 0.01);
            assert!((b.bottom() - 195.).abs() < 0.01);
        }
    }

    #[test]
    fn vertical_wrap_uses_region_height_and_jump_moves_whole_columns() {
        let t = parse(
            r#"<smilText textWritingMode="tb-rl">one two three four five six seven</smilText>"#,
        );
        let (short, _) = vertical_frame(&t, vec2(600., 72.), 0);
        let (tall, _) = vertical_frame(&t, vec2(600., 900.), 0);
        assert!(short.width() > tall.width());
        assert!(short.height() <= 72.01);
        let jump = parse(
            r#"<smilText textWritingMode="tb-rl" textMode="jump">A<br/>B<tev begin="1s"/><br/>C</smilText>"#,
        );
        let (two, _) = vertical_frame(&jump, vec2(50., 100.), 999);
        let (three, _) = vertical_frame(&jump, vec2(50., 100.), 1000);
        assert_eq!(two.right(), 60.);
        assert_eq!(three.right(), 85.);
        assert_eq!(three.left(), two.left());
    }

    #[test]
    fn vertical_crawl_scroll_and_duration_use_the_same_axes() {
        for mode in ["tb-lr", "tb-rl"] {
            for motion in ["crawl", "scroll"] {
                let t = parse(&format!(
                    r#"<smilText textWritingMode="{mode}" textMode="{motion}" textRate="50" textConceal="both">AB</smilText>"#
                ));
                let view = vec2(300., 120.);
                let (start, _) = vertical_frame(&t, view, 0);
                let (later, _) = vertical_frame(&t, view, 1000);
                let seconds = if motion == "crawl" {
                    assert_eq!(start.top(), 135.);
                    assert_eq!(later.top(), 85.);
                    (view.y + start.height()) / 50.
                } else {
                    if mode == "tb-rl" {
                        assert_eq!(start.right(), 10.);
                        assert_eq!(later.right(), 60.);
                    } else {
                        assert_eq!(start.left(), 310.);
                        assert_eq!(later.left(), 260.);
                    }
                    (view.x + start.width()) / 50.
                };
                assert!((t.motion_duration(view) as f32 - seconds * 1000.).abs() <= 1.);
            }
        }
    }

    #[test]
    fn ordered_family_selection_uses_installed_names_then_generic_fallbacks() {
        let name = fonts().db().family_name(&Family::Monospace).to_owned();
        let list = format!("No Such RSMIL Font, '{}', serif", name.to_lowercase());
        assert_eq!(family(&list), Family::Name(&name));
        assert_eq!(family("serif, monospace"), Family::Serif);
        assert_eq!(family("Missing RSMIL, sansSerif"), Family::SansSerif);
        assert_eq!(family("No Such RSMIL Font"), Family::Monospace);
        let text = parse(&format!(
            r#"<smilText textFontFamily="{list}">Menu</smilText>"#
        ));
        assert!(text.shaped);
        let mut system = fonts();
        let (buf, _) = shape(&mut system, &text, 1, 500., 1.);
        let line = buf.layout_runs().next().unwrap();
        let glyph = line.glyphs.iter().find(|g| g.w > 0.).unwrap();
        let face = system.db().face(glyph.font_id).unwrap();
        assert!(face.families.iter().any(|(n, _)| n == &name));
    }

    #[test]
    fn bold_styles_reach_the_selected_face_and_normal_resets_the_weight() {
        let text = parse(
            r#"<smilText textFontWeight="bold" textFontSize="large">A<span textFontWeight="normal" textFontSize="smaller">B</span>C</smilText>"#,
        );
        assert!(text.shaped);
        let mut system = fonts();
        let (buf, _) = shape(&mut system, &text, 1, 500., 1.);
        let line = buf.layout_runs().next().unwrap();
        let visible: Vec<_> = line.glyphs.iter().filter(|g| g.w > 0.).collect();
        assert_eq!(visible.len(), 3);
        assert_eq!(visible[0].font_size, 24.);
        assert_eq!(visible[1].font_size, 20.);
        assert_eq!(visible[0].font_id, visible[2].font_id);
        let db = system.db();
        let selected = db.family_name(&Family::SansSerif);
        if db.faces().any(|f| {
            f.weight == cosmic_text::Weight::BOLD
                && f.style == cosmic_text::Style::Normal
                && f.families.iter().any(|(n, _)| n == selected)
        }) {
            assert_eq!(
                db.face(visible[0].font_id).unwrap().weight,
                cosmic_text::Weight::BOLD
            );
            assert_eq!(
                db.face(visible[1].font_id).unwrap().weight,
                cosmic_text::Weight::NORMAL
            );
        }
    }

    #[test]
    fn minimal_device_without_system_fonts_still_lays_out_captions() {
        let mut system = FontSystem::new_with_locale_and_db(
            "en-US".into(),
            cosmic_text::fontdb::Database::new(),
        );
        configure_families(&mut system);
        let text = parse(r#"<smilText textWritingMode="rl" textFontStyle="italic">ABC</smilText>"#);
        let (buffer, _) = shape(&mut system, &text, 1, 500., 1.);
        assert!(extent(&buffer).x > 0.);
    }

    #[test]
    fn mixed_direction_detection_and_physical_vs_logical_alignment() {
        assert!(!parse("<smilText>Crème brûlée</smilText>").shaped);
        assert!(parse("<smilText>Lunch שלום</smilText>").shaped);
        assert!(parse("<smilText>مرحبا</smilText>").shaped);
        for (align, physical, logical) in [
            ("start", 1., 0.),
            ("end", 0., 1.),
            ("left", 0., 1.),
            ("right", 1., 0.),
            ("center", 0.5, 0.5),
        ] {
            let t = parse(&format!(
                r#"<smilText textWritingMode="rl" textAlign="{align}">ABC</smilText>"#
            ));
            assert_eq!(t.style.alignment(false).to_factor(), physical);
            assert_eq!(t.style.alignment(true).to_factor(), logical);
        }
        for xml in [
            r#"<smilText textWritingMode="unknown"/>"#,
            r#"<smilText><span textDirection="rl"/></smilText>"#,
        ] {
            assert!(
                Text::parse(
                    Document::parse(xml).unwrap().root_element(),
                    &Styles::default()
                )
                .is_err()
            );
        }
    }

    #[test]
    fn bidi_override_reorders_latin_and_preserves_styles_and_block_direction() {
        let doc=Document::parse(r#"<root><styles><textStyle id="reverse" textDirection="rtlo"/></styles><smilText textWritingMode="rl-tb"><span textStyle="reverse" textColor="red">ABC</span><br/>ABC<p textWritingMode="lr">ABC</p></smilText></root>"#).unwrap();
        let mut styles = Styles::default();
        styles
            .read(doc.root_element().first_element_child().unwrap())
            .unwrap();
        let text = Text::parse(doc.root_element().last_element_child().unwrap(), &styles).unwrap();
        let (buffer, styles) = shape(&mut fonts(), &text, 1, 500., 1.);
        let mut runs = buffer.layout_runs();
        for (rtl, expected) in [(true, "CBA"), (true, "ABC"), (false, "ABC")] {
            let line = runs.next().unwrap();
            assert_eq!(line.rtl, rtl);
            let mut letters: Vec<_> = line
                .glyphs
                .iter()
                .filter(|g| line.text.as_bytes()[g.start].is_ascii_alphabetic())
                .collect();
            letters.sort_by(|a, b| a.x.total_cmp(&b.x));
            let visual: String = letters
                .iter()
                .map(|g| line.text.as_bytes()[g.start] as char)
                .collect();
            assert_eq!(visual, expected);
            if expected == "CBA" {
                assert!(
                    letters
                        .iter()
                        .all(|g| styles[g.metadata].fg == Color32::RED)
                );
            }
        }
    }

    #[test]
    fn rtl_crawl_moves_right_reuses_texture_and_rebuilds_after_clear() {
        let t = parse(
            r#"<smilText textWritingMode="rl" textMode="crawl" textConceal="both" textRate="100">ABC<clear begin="2s"/>D</smilText>"#,
        );
        let ctx = egui::Context::default();
        let mut cache = Cache::default();
        let _ = ctx.run(Default::default(), |ctx| {
            let p = ctx.layer_painter(egui::LayerId::background());
            let bounds = Rect::from_min_size(Pos2::ZERO, vec2(400., 100.));
            let mut frame = |ms| {
                let (r, s) = t.prepare(&p, bounds, 1., (ms, false), &mut cache, Default::default());
                let egui::Shape::Mesh(mesh) = s else { panic!() };
                (r, mesh.texture_id, mesh.vertices.len())
            };
            let (start, tex, _) = frame(0);
            assert!(start.right().abs() < 0.01);
            let (later, reused, vertices) = frame(1000);
            assert!(vertices > 0);
            assert!((later.right() - 100.).abs() < 0.01);
            assert_eq!(tex, reused);
            let (next, changed, _) = frame(2000);
            assert_ne!(tex, changed);
            assert!(next.right().abs() < 0.01);
            assert!(next.width() < start.width());
        });
    }
}
