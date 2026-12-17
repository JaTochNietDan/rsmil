//! Sample only the pointer location. No framebuffer readback or per-frame
//! alpha mask is needed, even for a full-screen interactive video.
use crate::layout::Chroma;
use eframe::egui::{self, Pos2, Rect, Shape, Vec2};
use gstreamer as gst;

fn bilinear(size: [usize; 2], at: Pos2, fetch: impl Fn(usize) -> f32) -> f32 {
    let [w, h] = size;
    if w == 0 || h == 0 {
        return 0.;
    }
    let x = (at.x - 0.5).clamp(0., (w - 1) as f32);
    let y = (at.y - 0.5).clamp(0., (h - 1) as f32);
    let (i, j) = (x as usize, y as usize);
    let row = |r| {
        egui::lerp(
            fetch(r * w + i)..=fetch(r * w + (i + 1).min(w - 1)),
            x.fract(),
        )
    };
    egui::lerp(row(j)..=row((j + 1).min(h - 1)), y.fract())
}

pub(super) fn texture(
    sample: &gst::Sample,
    size: [i32; 2],
    image: Rect,
    uv: Rect,
    pos: Pos2,
    key: Chroma,
) -> f32 {
    if !image.is_positive() || !image.contains(pos) {
        return 0.;
    }
    let Some(pixels) = sample.buffer().and_then(|b| b.map_readable().ok()) else {
        return 1.;
    };
    rgba(
        &pixels,
        size.map(|v| v as usize),
        uv.lerp_inside((pos - image.min) / image.size()),
        key,
    )
}

fn rgba(bytes: &[u8], size: [usize; 2], uv: Pos2, key: Chroma) -> f32 {
    let point = (uv.to_vec2() * Vec2::from(size.map(|n| n as f32))).to_pos2();
    bilinear(size, point, |index| {
        let [r, g, b, a] = bytes.as_chunks::<4>().0[index];
        f32::from(a) / 255. * key.factor([r, g, b])
    })
}

pub(super) fn shaped(image: &egui::ColorImage, mesh: &egui::Mesh, pos: Pos2) -> f32 {
    let mut alpha = 0.;
    for [a, _, _, d] in mesh.vertices.as_chunks::<4>().0 {
        let rect = Rect::from_min_max(a.pos, d.pos);
        if rect.is_positive() && rect.contains(pos) {
            let uv = a.uv + (d.uv - a.uv) * ((pos - a.pos) / rect.size());
            let point = (uv.to_vec2() * Vec2::from(image.size.map(|n| n as f32))).to_pos2();
            let coverage = bilinear(image.size, point, |i| f32::from(image.pixels[i].a()) / 255.);
            alpha += coverage * f32::from(a.color.a()) / 255. * (1. - alpha);
        }
    }
    alpha
}

// egui emits a quad per text background and per glyph. The vertical offset
// also determines horizontal shear for italics. UVs are in font atlas texels.
pub(super) fn caption(ctx: &egui::Context, shape: &Shape, pos: Pos2) -> f32 {
    let Shape::Text(text) = shape else { return 0. };
    let local = pos - text.pos.to_vec2();
    let atlas = ctx.fonts(|fonts| fonts.texture_atlas());
    let atlas = atlas.lock();
    let image = atlas.image();
    let mut alpha = 0.;
    for row in &text.galley.rows {
        if !row.visuals.mesh_bounds.contains(local) {
            continue;
        }
        for [a, b, c, _] in row.visuals.mesh.vertices.as_chunks::<4>().0 {
            let height = c.pos.y - a.pos.y;
            let width = b.pos.x - a.pos.x;
            if height <= 0. || width <= 0. {
                continue;
            }
            let v = (local.y - a.pos.y) / height;
            let u = (local.x - egui::lerp(a.pos.x..=c.pos.x, v)) / width;
            if !(0. ..1.).contains(&u) || !(0. ..1.).contains(&v) {
                continue;
            }
            let uv = a.uv + (b.uv - a.uv) * u + (c.uv - a.uv) * v;
            let coverage = bilinear(image.size, uv, |idx| image.pixels[idx].powf(0.55));
            let source = coverage * f32::from(a.color.a()) / 255.;
            alpha += source * (1. - alpha);
        }
    }
    alpha
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Color32, pos2, vec2};

    #[test]
    fn shaped_caption_coverage_combines_texture_and_run_opacity() {
        let mut image = egui::ColorImage::new([2, 1], Color32::TRANSPARENT);
        image.pixels[1] = Color32::WHITE;
        let mut mesh = egui::Mesh::default();
        mesh.add_rect_with_uv(
            Rect::from_min_size(pos2(10., 10.), vec2(20., 10.)),
            Rect::from_min_max(pos2(0., 0.), pos2(1., 1.)),
            Color32::from_white_alpha(128),
        );
        assert_eq!(shaped(&image, &mesh, pos2(15., 15.)), 0.);
        assert!((shaped(&image, &mesh, pos2(20., 15.)) - 64. / 255.).abs() < 0.001);
        assert!((shaped(&image, &mesh, pos2(25., 15.)) - 128. / 255.).abs() < 0.001);
    }

    #[test]
    fn keying_precedes_alpha_interpolation_and_source_edges_clamp() {
        let pixels = [0, 255, 0, 255, 255, 0, 0, 255, 0, 0, 255, 128, 255, 0, 0, 0];
        let key = Chroma {
            key: Some([0, 255, 0]),
            ..Default::default()
        };
        let at = |x, y| rgba(&pixels, [2, 2], pos2(x, y), key);
        assert_eq!(at(0., 0.), 0.);
        assert_eq!(at(0.5, 0.25), 0.5);
        assert_eq!(at(1., 0.), 1.);
        assert_eq!(at(1., 1.), 0.);
        assert_eq!(at(0., 1.), 128. / 255.);
    }

    #[test]
    fn projected_texture_hits_use_uv_crop_and_exclude_padding() {
        gst::init().unwrap();
        let buffer = gst::Buffer::from_slice(vec![0u8, 0, 0, 0, 255, 255, 255, 255]);
        let sample = gst::Sample::builder().buffer(&buffer).build();
        let image = Rect::from_min_size(pos2(50., 30.), vec2(100., 40.));
        let uv = Rect::from_min_max(pos2(0.5, 0.), pos2(1., 1.));
        let at = |x| texture(&sample, [2, 1], image, uv, pos2(x, 50.), Chroma::default());
        assert_eq!(at(49.), 0.);
        assert_eq!(at(50.), 0.5);
        assert_eq!(at(100.), 1.);
    }

    #[test]
    fn text_hit_uses_glyph_coverage_and_explicit_background() {
        let ctx = egui::Context::default();
        let _ = ctx.run(Default::default(), |ctx| {
            let painter = ctx.layer_painter(egui::LayerId::background());
            let mut job = egui::text::LayoutJob::default();
            job.append(
                "M   M",
                0.,
                egui::TextFormat {
                    font_id: egui::FontId::monospace(50.),
                    color: Color32::WHITE,
                    background: Color32::from_black_alpha(64),
                    ..Default::default()
                },
            );
            let galley = painter.layout_job(job);
            let gap = galley.rect.center();
            let shape = Shape::galley(pos2(0., 0.), galley, Color32::WHITE);
            assert!((caption(ctx, &shape, gap) - 64. / 255.).abs() < 0.001);
            assert_eq!(caption(ctx, &shape, pos2(-10., 0.)), 0.);
            assert!((0..30).any(|x| caption(ctx, &shape, pos2(x as f32, gap.y)) > 0.9));
        });
    }
}
