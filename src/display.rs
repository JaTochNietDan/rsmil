//! The presentation owns the native window. Decoders publish only their latest frame.
mod alpha;
mod clip;
mod composite;
mod input;
#[cfg(target_os = "macos")]
mod takeover;
use crate::player::exclusive::Pause;
use crate::{
    layout::{Paint, Scene},
    transition::Visual,
};
use anyhow::{Context, Result, ensure};
use composite::Shader;
use eframe::{
    egui,
    glow::{self, HasContext},
};
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as app;
use input::{Hit, Router};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct Display {
    ctx: egui::Context,
    reload: Option<Arc<crate::Reload>>,
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    run: u64,
    scene: Arc<Scene>,
    layers: Vec<Weak<Layer>>,
    router: Option<Router>,
    event_areas: std::collections::HashMap<roxmltree::NodeId, crate::area::events::Span>,
}

struct Caption {
    cache: Mutex<crate::smil_text::Cache>,
    content: Arc<crate::smil_text::Text>,
    offset: i64,
    frozen: std::sync::OnceLock<i64>,
}

impl Caption {
    fn elapsed(&self, visual: Visual) -> i64 {
        self.frozen
            .get()
            .copied()
            .unwrap_or_else(|| self.offset.saturating_add(visual.elapsed()))
    }
}

#[derive(Clone)]
enum Content {
    Brush(egui::Color32),
    Texture(usize),
    Text(Arc<Caption>),
}

enum Source {
    Video,
    Inline(Content),
    Audio,
}

struct Layer {
    source: Source,
    visual: Mutex<Visual>,
    frame: Mutex<Option<gst::Sample>>,
}

pub struct Output {
    layer: Option<Arc<Layer>>,
    ctx: egui::Context,
}
impl Output {
    pub fn pause_visual(&self, mode: Option<Pause>) {
        if let Some(layer) = &self.layer {
            let mut visual = layer.visual.lock().unwrap();
            if let Some((_, at)) = visual.paused.take() {
                visual.started += at.elapsed();
            }
            visual.paused = mode.map(|m| (m, Instant::now()));
            drop(visual);
            self.ctx.request_repaint();
        }
    }

    pub fn freeze_motion(&self) {
        if let Some(layer) = &self.layer {
            let mut visual = layer.visual.lock().unwrap();
            if visual.natural_active_end && visual.frozen_time.is_none() {
                // An unbounded stream may report only EOS. Its held frame can
                // still be the target of an animation beginning at that point.
                let elapsed = visual.offset.saturating_add(visual.elapsed());
                visual.active_duration = elapsed.max(visual.minimum_duration);
            }
            visual.frozen_time = Some(visual.simple_time());
            self.ctx.request_repaint();
        }
    }

    pub fn freeze_text(&self) {
        if let Some(layer) = &self.layer
            && let Source::Inline(Content::Text(text)) = &layer.source
        {
            let _ = text.frozen.set(text.elapsed(*layer.visual.lock().unwrap()));
            self.ctx.request_repaint();
        }
    }
    pub fn set_remaining(&self, remaining: i64) {
        if let Some(layer) = &self.layer {
            let mut visual = layer.visual.lock().unwrap();
            if !visual.natural_active_end {
                return;
            }
            let elapsed = visual.offset.saturating_add(visual.elapsed());
            visual.measure_duration(elapsed.saturating_add(remaining));
            drop(visual);
            self.ctx.request_repaint();
        }
    }
}
impl Drop for Output {
    fn drop(&mut self) {
        self.layer.take();
        self.ctx.request_repaint();
    }
}

impl Display {
    pub fn area_changed(&self, node: roxmltree::NodeId, span: crate::area::events::Span) {
        self.state.lock().unwrap().event_areas.insert(node, span);
        self.ctx.request_repaint();
    }

    fn sample_area(&self, area: &crate::area::Area, visual: Visual) -> (Option<i64>, Option<i64>) {
        if !area.event_timed {
            return area.sample(visual);
        }
        self.state
            .lock()
            .unwrap()
            .event_areas
            .get(&area.node)
            .map_or((None, None), |span| span.sample(visual))
    }

    pub fn install(
        &self,
        scene: Arc<Scene>,
        playlist: &crate::playlist::Item,
        wake: mpsc::SyncSender<()>,
    ) -> mpsc::Receiver<(crate::timing::Input, Instant)> {
        let (send, receive) = mpsc::sync_channel(128);
        let mut triggers = std::collections::HashSet::new();
        playlist.inputs(&mut triggers);
        let router = (!triggers.is_empty()).then(|| Router::new(triggers, send, wake));
        let mut state = self.state.lock().unwrap();
        let title = (state.scene.info.title != scene.info.title).then(|| scene.info.window_title());
        *state = State {
            run: state.run.wrapping_add(1),
            scene,
            layers: Vec::new(),
            event_areas: Default::default(),
            router,
        };
        drop(state);
        if let Some(title) = title {
            self.ctx
                .send_viewport_cmd(egui::ViewportCommand::Title(title));
        }
        self.ctx.request_repaint();
        receive
    }

    pub fn inline(&self, content: crate::playlist::Inline, visual: Visual, offset: i64) -> Output {
        let inline = match content {
            crate::playlist::Inline::Brush(color) => Content::Brush(color),
            crate::playlist::Inline::Text(content) => Content::Text(Arc::new(Caption {
                content,
                offset,
                cache: Default::default(),
                frozen: Default::default(),
            })),
        };
        let layer = self.add(visual, Source::Inline(inline));
        self.ctx.request_repaint();
        Output {
            layer: Some(layer),
            ctx: self.ctx.clone(),
        }
    }

    // Only interactive audio needs a clock in the presentation. It never
    // acquires a texture, video sink or pointer hit box.
    pub fn audio_links(&self, visual: Visual) -> Option<Output> {
        if !self
            .state
            .lock()
            .unwrap()
            .scene
            .areas
            .contains_key(&visual.node)
        {
            return None;
        }
        let layer = self.add(visual, Source::Audio);
        self.ctx.request_repaint();
        Some(Output {
            layer: Some(layer),
            ctx: self.ctx.clone(),
        })
    }

    fn add(&self, visual: Visual, source: Source) -> Arc<Layer> {
        let layer = Arc::new(Layer {
            source,
            visual: Mutex::new(visual),
            frame: Default::default(),
        });
        self.state
            .lock()
            .unwrap()
            .layers
            .push(Arc::downgrade(&layer));
        layer
    }

    pub fn attach(&self, playbin: &gst::Element, visual: Visual, image: bool) -> Output {
        let layer = self.add(visual, Source::Video);
        let target = Arc::downgrade(&layer);
        let ctx = self.ctx.clone();
        let publish = move |sample: gst::Sample| {
            let target = target.upgrade().ok_or(gst::FlowError::Flushing)?;
            *target.frame.lock().unwrap() = Some(sample);
            ctx.request_repaint();
            Ok(gst::FlowSuccess::Ok)
        };
        let still = publish.clone();
        let sink = app::AppSink::builder()
            .caps(
                &gst::Caps::builder("video/x-raw")
                    .field("format", "RGBA")
                    .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
                    .build(),
            )
            .max_buffers(1)
            .enable_last_sample(false)
            .callbacks(
                app::AppSinkCallbacks::builder()
                    .new_preroll(move |s| {
                        // Video prerolls before the initial seek. Only still images
                        // need to display a buffer while the pipeline is paused.
                        if image {
                            still(s.pull_preroll().map_err(|_| gst::FlowError::Eos)?)
                        } else {
                            Ok(gst::FlowSuccess::Ok)
                        }
                    })
                    .new_sample(move |s| publish(s.pull_sample().map_err(|_| gst::FlowError::Eos)?))
                    .build(),
            )
            .build();
        playbin.set_property("video-sink", sink);
        Output {
            layer: Some(layer),
            ctx: self.ctx.clone(),
        }
    }
}

struct Texture {
    native: glow::Texture,
    id: egui::TextureId,
    size: [i32; 2],
    owner: Weak<Layer>,
    idle_since: Option<Instant>,
    hit_sample: Option<gst::Sample>,
}

fn reuse_delay(idle_since: &mut Option<Instant>, now: Instant) -> Option<Duration> {
    let elapsed = now.saturating_duration_since(*idle_since.get_or_insert(now));
    Duration::from_secs(1)
        .checked_sub(elapsed)
        .filter(|wait| !wait.is_zero())
}

impl Texture {
    fn new(frame: &mut eframe::Frame) -> Result<Self> {
        let gl = frame.gl().context("OpenGL unavailable")?;
        // The UI thread owns the current context. eframe takes ownership of the texture.
        let native = unsafe {
            let texture = gl.create_texture().map_err(anyhow::Error::msg)?;
            gl.bind_texture(glow::TEXTURE_2D, Some(texture));
            for filter in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, filter, glow::LINEAR as i32);
            }
            for axis in [glow::TEXTURE_WRAP_S, glow::TEXTURE_WRAP_T] {
                gl.tex_parameter_i32(glow::TEXTURE_2D, axis, glow::CLAMP_TO_EDGE as i32);
            }
            gl.bind_texture(glow::TEXTURE_2D, None);
            texture
        };
        Ok(Self {
            native,
            id: frame.register_native_glow_texture(native),
            size: [0, 0],
            owner: Weak::new(),
            idle_since: None,
            hit_sample: None,
        })
    }

    // eframe owns registered texture names for the life of the window. Give
    // storage back to GL after a short reuse period without invalidating the ID.
    fn trim(&mut self, gl: &glow::Context, now: Instant) -> Option<Duration> {
        if self.size == [0, 0] || self.owner.strong_count() != 0 {
            return None;
        }
        self.hit_sample = None;
        if let Some(wait) = reuse_delay(&mut self.idle_since, now) {
            return Some(wait);
        }
        unsafe {
            gl.bind_texture(glow::TEXTURE_2D, Some(self.native));
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA8 as i32,
                0,
                0,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(None),
            );
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
        self.size = [0, 0];
        self.owner = Weak::new();
        self.idle_since = None;
        None
    }

    fn upload(
        &mut self,
        gl: &glow::Context,
        sample: &gst::Sample,
        fallback: Option<crate::layout::Chroma>,
        scratch: &mut Vec<u8>,
    ) -> Result<()> {
        let caps = sample
            .caps()
            .and_then(|c| c.structure(0))
            .context("missing frame caps")?;
        let w = caps.get::<i32>("width")?;
        let h = caps.get::<i32>("height")?;
        let pixels = sample
            .buffer()
            .context("missing video buffer")?
            .map_readable()?;
        ensure!(
            w > 0
                && h > 0
                && (w as usize)
                    .checked_mul(h as usize)
                    .and_then(|n| n.checked_mul(4))
                    == Some(pixels.len()),
            "invalid packed RGBA frame"
        );
        // A tightly packed GStreamer RGBA buffer stays mapped throughout the upload.
        // Reuse GPU storage for all frames of the same size, including across clips.
        unsafe {
            gl.bind_texture(glow::TEXTURE_2D, Some(self.native));
            let data =
                || glow::PixelUnpackData::Slice(fallback.is_none().then_some(pixels.as_slice()));
            if self.size != [w, h] {
                // egui_glow's built-in painter expects sRGB textures on drivers
                // with sRGB support. The custom shader consumes raw color bytes.
                let srgb = fallback.is_some()
                    && ((gl.version().is_embedded && gl.version().major >= 3)
                        || gl
                            .supported_extensions()
                            .iter()
                            .any(|ext| ext.contains("sRGB")));
                let format = if srgb {
                    glow::SRGB8_ALPHA8
                } else {
                    glow::RGBA8
                };
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    format as i32,
                    w,
                    h,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    data(),
                );
                self.size = [w, h];
            } else if fallback.is_none() {
                gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    0,
                    0,
                    w,
                    h,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    data(),
                );
            }
            if let Some(chroma) = fallback {
                let row = w as usize * 4;
                let strip = (262144 / row).max(1) * row;
                for (i, chunk) in pixels.as_slice().chunks(strip).enumerate() {
                    scratch.clear();
                    scratch.extend_from_slice(chunk);
                    composite::premultiply(scratch, chroma);
                    gl.tex_sub_image_2d(
                        glow::TEXTURE_2D,
                        0,
                        0,
                        (i * strip / row) as i32,
                        w,
                        (chunk.len() / row) as i32,
                        glow::RGBA,
                        glow::UNSIGNED_BYTE,
                        glow::PixelUnpackData::Slice(Some(scratch)),
                    );
                }
            }
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
        Ok(())
    }
}

struct Presentation {
    #[cfg(target_os = "macos")]
    takeover: Option<takeover::Takeover>,
    display: Display,
    textures: Vec<Texture>,
    shader: Option<Shader>,
    scratch: Vec<u8>,
    previous: Vec<(Option<Content>, Visual)>,
    run: u64,
    scene: Arc<Scene>,
    activation: Vec<usize>,
    plan: Vec<Paint>,
    blank_since: Option<Instant>,
    fullscreen: bool,
    blank_idle: bool,
    controller: bool,
    last_visible: Option<bool>,
    worker: Option<Box<dyn FnOnce() + Send>>,
    finished: std::sync::mpsc::Receiver<()>,
}

impl Presentation {
    fn present(&mut self, run: u64, scene: Arc<Scene>, ready: Vec<(Option<Content>, Visual)>) {
        // Replays can share immutable layout data. Each run still needs
        // independent region activation order and input focus.
        let changed = self.run != run;
        self.run = run;
        if changed {
            self.activation.clear();
        }
        let indices =
            |(_, visual): &(Option<Content>, Visual)| (visual.region.index, visual.region.z);
        if changed
            || self
                .previous
                .iter()
                .map(indices)
                .ne(ready.iter().map(indices))
        {
            self.plan = scene.plan_with_depth(
                &ready
                    .iter()
                    .map(|(_, v)| v.region.index)
                    .collect::<Vec<_>>(),
                &mut self.activation,
                |i| ready[i].1.region.z,
            );
        }
        self.scene = scene;
        self.previous = ready;
    }

    fn draw(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) -> Result<()> {
        let (run, scene, layers, interactive, selects) = {
            let mut state = self.display.state.lock().unwrap();
            state.layers.retain(|l| l.strong_count() > 0);
            (
                state.run,
                state.scene.clone(),
                state
                    .layers
                    .iter()
                    .filter_map(Weak::upgrade)
                    .collect::<Vec<_>>(),
                state.router.is_some(),
                state.router.as_ref().is_some_and(|r| r.selects),
            )
        };
        let screen = ui.max_rect();
        let mut ready = Vec::with_capacity(layers.len());
        // Pin the entire snapshot until painting finishes. A scheduler handoff
        // must not let another layer reuse a slot referenced by this frame.
        for layer in &layers {
            let visual = *layer.visual.lock().unwrap();
            if matches!(visual.paused, Some((Pause::Hide, _))) {
                continue;
            }
            match &layer.source {
                Source::Video => {}
                Source::Inline(content) => {
                    ready.push((Some(content.clone()), visual));
                    continue;
                }
                Source::Audio => {
                    ready.push((None, visual));
                    continue;
                }
            }
            let owner = Arc::downgrade(layer);
            let slot = self
                .textures
                .iter()
                .position(|t| t.owner.ptr_eq(&owner))
                .or_else(|| {
                    self.textures
                        .iter()
                        .position(|t| t.owner.strong_count() == 0)
                })
                .unwrap_or(self.textures.len());
            let sample = layer.frame.lock().unwrap().take();
            if slot == self.textures.len() {
                if sample.is_none() {
                    continue;
                }
                self.textures.push(Texture::new(frame)?);
            }
            let texture = &mut self.textures[slot];
            if let Some(sample) = sample {
                texture.upload(
                    frame.gl().unwrap(),
                    &sample,
                    self.shader.is_none().then_some(visual.region.chroma),
                    &mut self.scratch,
                )?;
                // Retain a reference to the displayed sample only for a real
                // per-pixel threshold. The next frame replaces it without a copy.
                let threshold = matches!(visual.region.sensitivity,
                    crate::layout::Sensitivity::Threshold(v) if v > 0. && v <= 1.);
                texture.hit_sample = (selects && threshold).then_some(sample);
                texture.owner = owner;
                texture.idle_since = None;
            } else if !texture.owner.ptr_eq(&owner) {
                continue;
            }
            ready.push((Some(Content::Texture(slot)), visual));
        }
        for (_, visual) in &mut ready {
            if let Some(delay) = scene.stack_level(visual)
                && visual.paused.is_none()
            {
                ui.ctx()
                    .request_repaint_after(Duration::from_millis(delay as u64));
            }
        }
        // Bridge short decoder handoffs with the last frame. A scheduled gap must
        // still clear a previous creative even if the decoder sends no more events.
        if ready.is_empty() && self.previous.iter().any(|(c, _)| c.is_some()) {
            let elapsed = self.blank_since.get_or_insert_with(Instant::now).elapsed();
            let grace = Duration::from_millis(120);
            if elapsed < grace {
                ui.ctx().request_repaint_after(grace - elapsed);
            } else {
                self.blank_since = None;
                self.present(run, scene, ready);
            }
        } else {
            self.blank_since = None;
            self.present(run, scene, ready);
        }
        // During handoff the previous plan may still reference a retired layer.
        if self.blank_since.is_none()
            && let Some(gl) = frame.gl()
        {
            let now = Instant::now();
            if let Some(delay) = self
                .textures
                .iter_mut()
                .filter_map(|t| t.trim(gl, now))
                .min()
            {
                ui.ctx().request_repaint_after(delay);
            }
        }
        let pointer = interactive
            .then(|| ui.input(input::pointer_position))
            .flatten();
        let mut hits = Vec::new();
        for op in &self.plan {
            let (content, visual) = match *op {
                Paint::Background(index, color) => {
                    let clip = self.scene.region(index).clip(screen);
                    if clip.is_positive() {
                        ui.painter().rect_filled(clip, 0., color);
                        if interactive && color.a() > 0 {
                            hits.push(Hit {
                                node: None,
                                bounds: clip,
                                visible: clip,
                                captures: self
                                    .scene
                                    .region(index)
                                    .sensitivity
                                    .captures(|| f32::from(color.a()) / 255.),
                                ..Default::default()
                            });
                        }
                    }
                    continue;
                }
                Paint::Media(index) => &self.previous[index],
            };
            let mut visual = *visual;

            let paused = visual.paused.is_some();
            let schedule = |wake: Option<i64>| {
                if !paused && let Some(ms) = wake {
                    ui.ctx()
                        .request_repaint_after(Duration::from_millis(ms as u64));
                }
            };
            let Some(content) = content else {
                if interactive
                    && !matches!(visual.paused, Some((Pause::Disable, _)))
                    && let Some(areas) = self.scene.areas.get(&visual.node)
                {
                    for area in areas.iter().rev().filter(|a| a.temporal() && !a.nohref) {
                        let (active, wake) = self.display.sample_area(area, visual);
                        schedule(wake);
                        if let Some(at) = active {
                            hits.push(Hit::link(area, visual.region.index, at, true));
                        }
                    }
                }
                continue;
            };
            let (background, motion_wake) = self.scene.move_media(&mut visual);
            let (brush, wake, draw) = self.scene.animate(&mut visual);
            schedule(motion_wake);
            schedule(wake);
            let region = visual.region;
            let clip = region.clip(screen);
            if !clip.is_positive() {
                continue;
            }
            let mut texture = None;
            let rect = match content {
                Content::Texture(slot) => {
                    let [w, h] = self.textures[*slot].size;
                    let projection =
                        self.scene
                            .project(visual, screen, egui::vec2(w as f32, h as f32));
                    schedule(projection.wake);
                    texture = Some((projection.image, projection.uv));
                    projection.bounds
                }
                Content::Brush(_) | Content::Text(_) => region.bounds(screen).0,
            };
            if !rect.is_positive() {
                continue;
            }
            let painter = ui.painter().with_clip_rect(clip);
            if let Some(ms) = draw.wake_ms {
                if ms == 0 {
                    ui.ctx().request_repaint();
                } else {
                    ui.ctx()
                        .request_repaint_after(Duration::from_millis(ms as u64));
                }
            }
            if let Some(color) = background {
                painter.rect_filled(clip, 0., color);
                if interactive && color.a() > 0 {
                    hits.push(Hit {
                        node: None,
                        bounds: clip,
                        visible: clip,
                        captures: region.sensitivity.captures(|| f32::from(color.a()) / 255.),
                        ..Default::default()
                    });
                }
            }
            if let Some(color) = draw.color {
                painter.rect_filled(rect, 0., color);
            }
            let first_hit = hits.len();
            let mut caption = None;
            let media_alpha = region.media_opacity.unwrap_or(1.);
            let mut opacity = draw.opacity * media_alpha;
            // Wipes span the displayed media. Letterbox bars are outside
            // the transition and must not delay its first visible step.
            let surface = rect.intersect(clip);
            if !surface.is_positive() {
                continue;
            }
            let mut layer = clip::Layer::default();
            for window in draw.windows(surface) {
                let visible = window.bounds;
                let mut painter = painter.with_clip_rect(visible);

                let bounds = match content {
                    Content::Texture(slot) => {
                        if let Some((image, uv)) = texture
                            && image.is_positive()
                        {
                            if let Some(shader) = self.shader {
                                shader.paint(
                                    &painter,
                                    self.textures[*slot].native,
                                    (image, uv),
                                    window.edge,
                                    region.chroma,
                                    opacity,
                                );
                            } else {
                                painter.set_opacity(opacity);
                                layer.paint(&painter, surface, window, || {
                                    egui::Shape::image(
                                        self.textures[*slot].id,
                                        image,
                                        uv,
                                        egui::Color32::WHITE,
                                    )
                                });
                            }
                        }
                        rect
                    }
                    Content::Brush(color) => {
                        let c = brush.unwrap_or(*color);
                        opacity = draw.opacity
                            * media_alpha
                            * region.chroma.factor([c.r(), c.g(), c.b()]);
                        painter.set_opacity(opacity);
                        layer.paint(&painter, surface, window, || {
                            egui::Shape::rect_filled(rect, 0., c)
                        });
                        rect
                    }
                    Content::Text(text) => {
                        painter.set_opacity(draw.opacity);
                        let (_, scale) = region.bounds(screen);
                        let (bounds, shape) = caption.get_or_insert_with(|| {
                            text.content.prepare(
                                &painter,
                                rect,
                                scale,
                                (
                                    text.elapsed(visual),
                                    text.frozen.get().is_none() && visual.paused.is_none(),
                                ),
                                &mut text.cache.lock().unwrap(),
                                region,
                            )
                        });
                        layer.paint(&painter, surface, window, || shape.clone());
                        *bounds
                    }
                }
                .intersect(clip);
                if interactive && bounds.is_positive() {
                    let visible = bounds.intersect(visible);
                    let captures = pointer
                        .filter(|p| bounds.contains(*p) && window.contains(*p))
                        .is_some_and(|pos| {
                            region.sensitivity.captures(|| match content {
                                Content::Brush(color) => {
                                    opacity * f32::from(brush.unwrap_or(*color).a()) / 255.
                                }
                                Content::Texture(slot) => {
                                    let t = &self.textures[*slot];
                                    let Some((image, uv)) = texture else {
                                        return 0.;
                                    };
                                    opacity
                                        * t.hit_sample.as_ref().map_or(1., |s| {
                                            alpha::texture(s, t.size, image, uv, pos, region.chroma)
                                        })
                                }
                                Content::Text(text) => caption.as_ref().map_or(0., |(_, shape)| {
                                    draw.opacity
                                        * match shape {
                                            egui::Shape::Mesh(mesh) => alpha::shaped(
                                                text.cache.lock().unwrap().image(),
                                                mesh,
                                                pos,
                                            ),
                                            _ => alpha::caption(ui.ctx(), shape, pos),
                                        }
                                }),
                            })
                        });
                    hits.push(Hit {
                        node: (!matches!(visual.paused, Some((Pause::Disable, _))))
                            .then_some(visual.node),
                        bounds,
                        visible,
                        captures,
                        ..Default::default()
                    });
                }
            }
            if interactive
                && !matches!(visual.paused, Some((Pause::Disable, _)))
                && let Some(areas) = self.scene.areas.get(&visual.node)
            {
                let (_, scale) = region.bounds(screen);
                let surface = caption.as_ref().map_or(rect, |(bounds, _)| *bounds);
                let sensitive = hits[first_hit..].iter().any(|hit| hit.captures);
                let mut next = None;
                // The router searches back to front. Earlier areas win overlaps.
                for area in areas.iter().rev() {
                    let (active, wake) = self.display.sample_area(area, visual);
                    next = next.into_iter().chain(wake).min();
                    let Some(at) = active else { continue };
                    let (bounds, inside) = area.geometry(surface, scale, pointer);
                    let visible = bounds.intersect(clip);
                    if !visible.is_positive() {
                        continue;
                    }
                    hits.push(Hit {
                        bounds: if inside { visible } else { egui::Rect::NOTHING },
                        visible,
                        captures: sensitive && inside,
                        ..Hit::link(area, region.index, at, false)
                    });
                }
                schedule(next);
            }
        }
        if interactive {
            if self.blank_since.is_some() {
                hits.clear();
            }
            let mut state = self.display.state.lock().unwrap();
            if state.run == self.run
                && let Some(router) = &mut state.router
            {
                let focused = router.route(ui, &hits, self.fullscreen);
                drop(state);
                if let Some(id) = focused {
                    let label = self.scene.link_labels.get(&id);
                    if let Some(hit) = hits
                        .iter()
                        .find(|h| h.node == Some(id) && h.visible.is_positive())
                    {
                        if let Some(label) = label {
                            input::focus_label(ui, label, hit.visible);
                        }
                    } else if let Some(hit) = hits.iter().find(|h| h.node == Some(id) && h.audio) {
                        let fallback = hit.key.map_or_else(
                            || "Audio link".to_owned(),
                            |k| format!("Audio link · {k}"),
                        );
                        input::focus_label(ui, label.unwrap_or(&fallback), screen);
                    }
                }
            }
        }
        let visible = self.previous.iter().any(|(c, _)| c.is_some());
        if self.controller && self.last_visible != Some(visible) {
            self.last_visible = Some(visible);
            eprintln!(
                "{}",
                if visible {
                    "RSMIL_VISIBLE"
                } else {
                    "RSMIL_IDLE"
                }
            );
        }
        if !visible && !self.blank_idle {
            ui.painter().text(
                screen.center(),
                egui::Align2::CENTER_CENTER,
                if hits.iter().any(|h| h.audio && h.node.is_some()) {
                    "Press Tab to explore audio links"
                } else {
                    "Waiting for content"
                },
                egui::FontId::proportional(18.),
                egui::Color32::from_gray(138),
            );
        }
        Ok(())
    }
}

impl eframe::App for Presentation {
    fn on_exit(&mut self, gl: Option<&glow::Context>) {
        if let (Some(shader), Some(gl)) = (self.shader.take(), gl) {
            shader.destroy(gl);
        }
    }

    fn clear_color(&self, _: &egui::Visuals) -> [f32; 4] {
        [0., 0., 0., 1.]
    }
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if let Some(reload) = &self.display.reload
            && ctx.input(crate::gui::check_shortcut)
        {
            reload.request();
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        #[cfg(target_os = "macos")]
        if let Some(takeover) = &mut self.takeover {
            takeover.update(ctx);
        }
        if self.fullscreen {
            ctx.set_cursor_icon(egui::CursorIcon::None);
        }
        // CreationContext precedes native viewport input. Take a single
        // monitor snapshot on the first frame, before parsing the playlist.
        if let Some(worker) = self.worker.take() {
            if let Some(size) = ctx.input(|i| i.viewport().monitor_size) {
                let pixels = size * ctx.pixels_per_point();
                let _ =
                    crate::content::SCREEN.set([pixels.x.round() as u32, pixels.y.round() as u32]);
            }
            std::thread::spawn(worker);
        }
        if self.finished.try_recv().is_ok() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(egui::Color32::BLACK))
            .show(ctx, |ui| {
                if let Err(err) = self.draw(ui, frame) {
                    eprintln!("Presentation: {err:#}");
                }
            });
    }
}

pub fn run(
    fullscreen: bool,
    blank_idle: bool,
    reload: Option<Arc<crate::Reload>>,
    play: impl FnOnce(Display) -> Result<()> + Send + 'static,
) -> Result<()> {
    let viewport = egui::ViewportBuilder::default()
        .with_inner_size([960., 540.])
        .with_resizable(!fullscreen)
        .with_decorations(!fullscreen)
        .with_fullscreen(fullscreen && !cfg!(target_os = "macos"));
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    let (report, result) = std::sync::mpsc::channel();
    eframe::run_native(
        "RSMIL Presentation",
        options,
        Box::new(move |cc| {
            #[cfg(target_os = "macos")]
            let takeover = fullscreen.then(|| takeover::Takeover::start(cc)).flatten();
            #[cfg(target_os = "macos")]
            if fullscreen && takeover.is_none() {
                cc.egui_ctx
                    .send_viewport_cmd(egui::ViewportCommand::Fullscreen(true));
            }
            let display = Display {
                reload,
                ctx: cc.egui_ctx.clone(),
                state: Default::default(),
            };
            let output = display.clone();
            let ctx = display.ctx.clone();
            let (send, finished) = std::sync::mpsc::channel();
            let worker = Box::new(move || {
                let _ = report.send(play(output));
                let _ = send.send(());
                ctx.request_repaint();
            });
            Ok(Box::new(Presentation {
                #[cfg(target_os = "macos")]
                takeover,
                display,
                textures: Vec::new(),
                shader: cc.gl.as_ref().and_then(|gl| {
                    Shader::new(gl)
                        .inspect_err(|err| eprintln!("Using software compositing: {err}"))
                        .ok()
                }),
                scratch: Vec::new(),
                previous: Vec::new(),
                run: 0,
                scene: Default::default(),
                activation: Vec::new(),
                plan: Vec::new(),
                blank_since: None,
                fullscreen,
                blank_idle,
                controller: std::env::var_os("RSMIL_CONTROLLER").is_some(),
                last_visible: None,
                worker: Some(worker),
                finished,
            }))
        }),
    )
    .map_err(|err| anyhow::anyhow!("opening presentation: {err}"))?;
    // A user closing the window can precede worker completion.
    result.try_recv().unwrap_or(Ok(()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_scene_replays_reset_layers_and_disconnect_the_old_router() {
        let (playlist,scene) = crate::playlist::parse_scene(
            r#"<smil><body><par><brush dur="1s"/><brush begin="accesskey(x)" dur="1s"/></par></body></smil>"#,
            &url::Url::parse("file:///test.smil").unwrap(),chrono::Utc::now()).unwrap();
        let display = Display {
            reload: None,
            ctx: Default::default(),
            state: Default::default(),
        };
        let (wake, _) = mpsc::sync_channel(1);
        let scene = Arc::new(scene);
        let first = display.install(scene.clone(), &playlist, wake.clone());
        let run = {
            let mut state = display.state.lock().unwrap();
            state.layers.push(Weak::new());
            state.run
        };
        let second = display.install(scene.clone(), &playlist, wake);
        let state = display.state.lock().unwrap();
        assert!(Arc::ptr_eq(&state.scene, &scene));
        assert_ne!(state.run, run);
        assert!(state.layers.is_empty());
        assert_eq!(first.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        assert_eq!(second.try_recv(), Err(mpsc::TryRecvError::Empty));
    }

    #[test]
    fn texture_reuse_deadline_does_not_slide_on_each_repaint() {
        let mut idle = None;
        let start = Instant::now();
        assert_eq!(reuse_delay(&mut idle, start), Some(Duration::from_secs(1)));
        assert_eq!(
            reuse_delay(&mut idle, start + Duration::from_millis(900)),
            Some(Duration::from_millis(100))
        );
        assert_eq!(reuse_delay(&mut idle, start + Duration::from_secs(1)), None);
        assert_eq!(reuse_delay(&mut idle, start + Duration::from_secs(2)), None);
    }
}
