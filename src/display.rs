//! The presentation owns the native window. Decoders publish only their latest frame.
use anyhow::{Context, Result, ensure};
use eframe::{
    egui,
    glow::{self, HasContext},
};
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app as app;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct Display {
    ctx: egui::Context,
    layers: Arc<Mutex<Vec<Weak<Layer>>>>,
}

#[derive(Default)]
struct Layer {
    region: crate::layout::Region,
    frame: Mutex<Option<gst::Sample>>,
}

pub struct Output {
    layer: Option<Arc<Layer>>,
    ctx: egui::Context,
}
impl Drop for Output {
    fn drop(&mut self) {
        self.layer.take();
        self.ctx.request_repaint();
    }
}

impl Display {
    pub fn attach(&self, playbin: &gst::Element, region: crate::layout::Region) -> Output {
        let layer = Arc::new(Layer {
            region,
            ..Default::default()
        });
        self.layers.lock().unwrap().push(Arc::downgrade(&layer));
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
                    .new_preroll(move |s| still(s.pull_preroll().map_err(|_| gst::FlowError::Eos)?))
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
        })
    }

    fn upload(&mut self, gl: &glow::Context, sample: &gst::Sample) -> Result<()> {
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
            w > 0 && h > 0 && pixels.len() == w as usize * h as usize * 4,
            "invalid packed RGBA frame"
        );
        // A tightly packed GStreamer RGBA buffer stays mapped throughout the upload.
        // Reuse GPU storage for all frames of the same size, including across clips.
        unsafe {
            gl.bind_texture(glow::TEXTURE_2D, Some(self.native));
            let data = glow::PixelUnpackData::Slice(Some(pixels.as_slice()));
            if self.size != [w, h] {
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    w,
                    h,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    data,
                );
                self.size = [w, h];
            } else {
                gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    0,
                    0,
                    w,
                    h,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    data,
                );
            }
            gl.bind_texture(glow::TEXTURE_2D, None);
        }
        Ok(())
    }
}

struct Presentation {
    display: Display,
    textures: Vec<Texture>,
    previous: Vec<(usize, crate::layout::Region)>,
    blank_since: Option<Instant>,
    fullscreen: bool,
    finished: std::sync::mpsc::Receiver<Result<()>>,
}

impl Presentation {
    fn draw(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) -> Result<()> {
        let mut layers: Vec<_> = {
            let mut layers = self.display.layers.lock().unwrap();
            layers.retain(|l| l.strong_count() > 0);
            layers.iter().filter_map(Weak::upgrade).collect()
        };
        let screen = ui.max_rect();
        layers.sort_by_key(|layer| layer.region.z);
        let mut ready = Vec::with_capacity(layers.len());
        for layer in layers {
            let owner = Arc::downgrade(&layer);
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
                texture.upload(frame.gl().unwrap(), &sample)?;
                texture.owner = owner;
            } else if !texture.owner.ptr_eq(&owner) {
                continue;
            }
            ready.push((slot, layer.region));
        }
        // Bridge short decoder handoffs with the last frame. A scheduled gap must
        // still clear a previous creative even if the decoder sends no more events.
        if ready.is_empty() && !self.previous.is_empty() {
            let elapsed = self.blank_since.get_or_insert_with(Instant::now).elapsed();
            let grace = Duration::from_millis(120);
            if elapsed < grace {
                ui.ctx().request_repaint_after(grace - elapsed);
            } else {
                self.previous.clear();
            }
        } else {
            self.blank_since = None;
            self.previous = ready;
        }
        if let Some((_, region)) = self.previous.first()
            && let Some(color) = region.backdrop
        {
            ui.painter().rect_filled(region.canvas(screen), 0., color);
        }
        for &(slot, region) in &self.previous {
            let texture = &self.textures[slot];
            let [w, h] = texture.size;
            let (clip, rect) = region.rects(screen, egui::vec2(w as f32, h as f32));
            let painter = ui.painter().with_clip_rect(clip);
            if let Some(color) = region.background {
                painter.rect_filled(clip, 0., color);
            }
            painter.image(
                texture.id,
                rect,
                egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1., 1.)),
                egui::Color32::WHITE,
            );
        }
        if self.previous.is_empty() {
            ui.painter().text(
                screen.center(),
                egui::Align2::CENTER_CENTER,
                "Waiting for content",
                egui::FontId::proportional(18.),
                egui::Color32::from_gray(138),
            );
        }
        Ok(())
    }
}

impl eframe::App for Presentation {
    fn clear_color(&self, _: &egui::Visuals) -> [f32; 4] {
        [0., 0., 0., 1.]
    }
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if self.fullscreen {
            ctx.set_cursor_icon(egui::CursorIcon::None);
        }
        if let Ok(result) = self.finished.try_recv() {
            if let Err(err) = result {
                eprintln!("{err:#}");
            }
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
    play: impl FnOnce(Display) -> Result<()> + Send + 'static,
) -> Result<()> {
    let viewport = egui::ViewportBuilder::default()
        .with_inner_size([960., 540.])
        .with_resizable(!fullscreen)
        .with_decorations(!fullscreen)
        .with_fullscreen(fullscreen);
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "RSMIL Presentation",
        options,
        Box::new(move |cc| {
            if let Some(size) = cc.egui_ctx.input(|i| i.viewport().monitor_size) {
                let pixels = size * cc.egui_ctx.pixels_per_point();
                let _ =
                    crate::content::SCREEN.set([pixels.x.round() as u32, pixels.y.round() as u32]);
            }
            let display = Display {
                ctx: cc.egui_ctx.clone(),
                layers: Default::default(),
            };
            let output = display.clone();
            let ctx = display.ctx.clone();
            let (send, finished) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = send.send(play(output));
                ctx.request_repaint();
            });
            Ok(Box::new(Presentation {
                display,
                textures: Vec::new(),
                previous: Vec::new(),
                blank_since: None,
                fullscreen,
                finished,
            }))
        }),
    )
    .map_err(|err| anyhow::anyhow!("opening presentation: {err}"))
}
