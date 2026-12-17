//! Clip brushes, caption glyphs and fallback images against the same
//! moving edge as the video shader. No offscreen render target is needed.
use crate::transition::Window;
use eframe::egui::{
    Mesh, Painter, Rect, Shape,
    epaint::{ClippedPrimitive, ClippedShape, Primitive, Vertex},
};

#[derive(Default)]
pub(super) struct Layer {
    primitives: Option<Vec<ClippedPrimitive>>,
}

impl Layer {
    pub fn paint(
        &mut self,
        painter: &Painter,
        surface: Rect,
        window: Window,
        shape: impl FnOnce() -> Shape,
    ) {
        if window.edge.is_none() {
            painter.add(shape());
            return;
        }
        // Multiple blades and repeated tiles share the same source geometry.
        let primitives = self.primitives.get_or_insert_with(|| {
            painter.ctx().tessellate(
                vec![ClippedShape {
                    clip_rect: surface,
                    shape: shape(),
                }],
                painter.ctx().pixels_per_point(),
            )
        });
        for item in primitives {
            if let Primitive::Mesh(src) = &item.primitive {
                let mesh = intersect(src, window);
                if !mesh.indices.is_empty() {
                    painter.add(Shape::mesh(mesh));
                }
            }
        }
    }
}

fn intersect(src: &Mesh, window: Window) -> Mesh {
    let edge = window.edge.unwrap();
    let mut dst = Mesh::with_texture(src.texture_id);
    for tri in src.indices.as_chunks::<3>().0 {
        let vertices = tri.map(|index| src.vertices[index as usize]);
        if !Rect::from_points(&vertices.map(|v| v.pos)).intersects(window.bounds) {
            continue;
        }
        let mut prev = vertices[2];
        let mut d = edge.distance(prev.pos);
        let first = dst.vertices.len() as u32;
        for v in vertices {
            let next = edge.distance(v.pos);
            if (d < 0.) != (next < 0.) {
                let t = d / (d - next);
                dst.vertices.push(Vertex {
                    pos: prev.pos.lerp(v.pos, t),
                    uv: prev.uv.lerp(v.uv, t),
                    color: prev.color.lerp_to_gamma(v.color, t),
                });
            }
            if next >= 0. {
                dst.vertices.push(v);
            }
            prev = v;
            d = next;
        }
        // One half-plane leaves at most a quad from a triangle.
        for i in first + 2..dst.vertices.len() as u32 {
            dst.indices.extend([first, i - 1, i]);
        }
    }
    dst
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transition::{Draw, Transition};
    use eframe::egui::{Color32, pos2, vec2};

    #[test]
    fn diagonal_clipping_preserves_texture_coordinates_and_vertex_alpha() {
        let doc = roxmltree::Document::parse(
            r#"<transition type="singleSweepWipe" subtype="clockwiseTopLeft"/>"#,
        )
        .unwrap();
        let mut draw = Draw::default();
        Transition::parse(doc.root_element())
            .unwrap()
            .unwrap()
            .render(&mut draw, 0.5, false);
        let rect = Rect::from_min_size(pos2(8., 9.), vec2(100., 100.));
        let window = draw.windows(rect).next().unwrap();
        let mut src = Mesh::default();
        let uv = Rect::from_min_max(pos2(0.5, 0.), pos2(1., 0.5));
        let color = Color32::from_white_alpha(128);
        src.add_rect_with_uv(rect, uv, color);
        let dst = intersect(&src, window);
        assert!(dst.is_valid());
        let mut area = 0.;
        for tri in dst.indices.as_chunks::<3>().0 {
            let [a, b, c] = tri.map(|i| dst.vertices[i as usize].pos);
            let (x, y) = (b - a, c - a);
            area += (x.x * y.y - x.y * y.x).abs() / 2.;
        }
        assert!((area - 5000.).abs() < 0.01);
        for v in dst.vertices {
            assert_eq!(v.color, color);
            assert!(window.edge.unwrap().distance(v.pos) >= -0.001);
            let expected = uv.lerp_inside((v.pos - rect.min) / rect.size());
            assert!(expected.distance(v.uv) < 0.0001);
        }
    }
}
