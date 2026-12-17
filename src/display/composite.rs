//! Convert straight RGBA decoder samples to egui's premultiplied blend format.
//! The GPU samples the original texture directly. Older GL drivers use a small
//! strip buffer during upload rather than a second full video frame.
use crate::layout::Chroma;
use anyhow::{Context, Result, ensure};
use eframe::{
    egui, egui_glow,
    glow::{self, HasContext},
};
use std::sync::Arc;

const VERTEX: &str = r#"
uniform vec4 crop;
uniform vec3 edge;
out float distanceToEdge;
out vec2 uv;
void main() {
    vec2 corner = vec2(float(gl_VertexID & 1), float(gl_VertexID >> 1));
    gl_Position = vec4(corner.x*2.0-1.0, 1.0-corner.y*2.0, 0.0, 1.0);
    uv = mix(crop.xy, crop.zw, corner);
    distanceToEdge = dot(edge,vec3(corner,1.0));
}
"#;

const FRAGMENT: &str = r#"
uniform sampler2D media;
uniform vec4 key;
uniform vec4 tolerance;
in vec2 uv;
in float distanceToEdge;
out vec4 color;
vec4 keyed(ivec2 coord, ivec2 size) {
    vec4 texel = texelFetch(media,clamp(coord,ivec2(0),size-1),0);
    vec3 delta = abs(texel.rgb*255.0-key.rgb);
    bool matched = all(lessThanEqual(delta,tolerance.rgb+0.5));
    float alpha = texel.a * tolerance.a * (matched ? key.a : 1.0);
    return vec4(texel.rgb*alpha,alpha);
}
void main() {
    if (distanceToEdge < 0.0) discard;
    if (key.a >= 1.0) {
        vec4 texel = texture(media,uv);
        color = vec4(texel.rgb,1.0) * (texel.a*tolerance.a);
    } else {
        // Key before filtering so scaled edges do not retain the key color.
        ivec2 size = textureSize(media,0);
        vec2 p = uv*vec2(size)-0.5;
        ivec2 a = ivec2(floor(p));
        vec2 f = fract(p);
        color = mix(mix(keyed(a,size),keyed(a+ivec2(1,0),size),f.x),
                    mix(keyed(a+ivec2(0,1),size),keyed(a+ivec2(1,1),size),f.x),f.y);
    }
}
"#;

#[derive(Clone, Copy)]
pub(super) struct Shader {
    program: glow::Program,
    vao: glow::VertexArray,
    crop: glow::UniformLocation,
    edge: glow::UniformLocation,
    key: glow::UniformLocation,
    tolerance: glow::UniformLocation,
}

impl Shader {
    // The presentation owns these GL objects from creation until on_exit.
    pub(super) fn new(gl: &glow::Context) -> Result<Self> {
        let version = if gl.version().is_embedded {
            "#version 300 es\nprecision highp float;\n"
        } else {
            "#version 140\n"
        };
        unsafe {
            let program = gl.create_program().map_err(anyhow::Error::msg)?;
            let build = || -> Result<Self> {
                for (kind, source) in [
                    (glow::VERTEX_SHADER, VERTEX),
                    (glow::FRAGMENT_SHADER, FRAGMENT),
                ] {
                    let shader = gl.create_shader(kind).map_err(anyhow::Error::msg)?;
                    gl.shader_source(shader, &format!("{version}{source}"));
                    gl.compile_shader(shader);
                    let compiled = gl.get_shader_compile_status(shader);
                    if compiled {
                        gl.attach_shader(program, shader);
                    }
                    let log = gl.get_shader_info_log(shader);
                    gl.delete_shader(shader);
                    ensure!(compiled, "compositing shader: {log}");
                }
                gl.link_program(program);
                ensure!(
                    gl.get_program_link_status(program),
                    "linking compositing shader: {}",
                    gl.get_program_info_log(program)
                );
                let uniform = |s| {
                    gl.get_uniform_location(program, s)
                        .with_context(|| format!("missing uniform {s}"))
                };
                Ok(Self {
                    program,
                    crop: uniform("crop")?,
                    edge: uniform("edge")?,
                    key: uniform("key")?,
                    tolerance: uniform("tolerance")?,
                    vao: gl.create_vertex_array().map_err(anyhow::Error::msg)?,
                })
            };
            let result = build();
            if result.is_err() {
                gl.delete_program(program);
            }
            result
        }
    }

    pub(super) fn destroy(self, gl: &glow::Context) {
        unsafe {
            gl.delete_vertex_array(self.vao);
            gl.delete_program(self.program);
        }
    }

    pub(super) fn paint(
        self,
        painter: &egui::Painter,
        texture: glow::Texture,
        (image, uv): (egui::Rect, egui::Rect),
        edge: Option<crate::transition::Edge>,
        chroma: Chroma,
        opacity: f32,
    ) {
        // Crop to the visible viewport before issuing GL commands. A zoomed
        // source can have projected bounds far beyond the GL viewport limit.
        let rect = image.intersect(painter.clip_rect());
        if !rect.is_positive() || opacity <= 0. {
            return;
        }
        let [x, y, d] = edge.map_or([0., 0., 1.], |e| e.equation(rect));
        let coord = |p| uv.lerp_inside((p - image.min) / image.size());
        let lo = coord(rect.min);
        let hi = coord(rect.max);
        let [r, g, b] = chroma.key.unwrap_or_default().map(f32::from);
        let k = chroma.key.map_or(1., |_| chroma.opacity);
        let [tr, tg, tb] = chroma.tolerance.map(f32::from);
        painter.add(egui::PaintCallback {
            rect,
            callback: Arc::new(egui_glow::CallbackFn::new(move |_, renderer| {
                // egui_glow sets the scissor, viewport and blend mode for
                // this callback and restores its own pipeline afterwards.
                let gl = renderer.gl();
                unsafe {
                    gl.use_program(Some(self.program));
                    gl.bind_vertex_array(Some(self.vao));
                    gl.active_texture(glow::TEXTURE0);
                    gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                    gl.uniform_3_f32(Some(&self.edge), x, y, d);
                    gl.uniform_4_f32(Some(&self.crop), lo.x, lo.y, hi.x, hi.y);
                    gl.uniform_4_f32(Some(&self.key), r, g, b, k);
                    gl.uniform_4_f32(Some(&self.tolerance), tr, tg, tb, opacity);
                    gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
                }
            })),
        });
    }
}

pub(super) fn premultiply(bytes: &mut [u8], chroma: Chroma) {
    for p in bytes.as_chunks_mut::<4>().0 {
        let opacity = chroma.factor([p[0], p[1], p[2]]);
        let alpha = (p[3] as f32 * opacity).round() as u8;
        if alpha != 255 {
            for v in &mut p[..3] {
                *v = ((u16::from(*v) * u16::from(alpha) + 127) / 255) as u8;
            }
            p[3] = alpha;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_combines_with_intrinsic_alpha_and_accepts_inclusive_tolerance() {
        let chroma = Chroma {
            key: Some([0, 255, 10]),
            tolerance: [5, 10, 2],
            opacity: 0.5,
        };
        let mut pixels = [
            0, 255, 10, 255, 5, 245, 8, 128, 6, 245, 8, 255, 0, 244, 8, 255, 0, 255, 13, 255, 255,
            0, 0, 0,
        ];
        premultiply(&mut pixels, chroma);
        assert_eq!(
            pixels,
            [
                0, 128, 5, 128, 1, 61, 2, 64, 6, 245, 8, 255, 0, 244, 8, 255, 0, 255, 13, 255, 0,
                0, 0, 0,
            ]
        );
    }

    #[test]
    fn no_key_preserves_opaque_black_and_premultiplies_partial_alpha() {
        let mut pixels = [0, 0, 0, 255, 255, 128, 0, 128];
        premultiply(&mut pixels, Chroma::default());
        assert_eq!(pixels, [0, 0, 0, 255, 128, 64, 0, 128]);
    }
}
