use anyhow::{Context, Result};
use eframe::egui::{self, Color32, RichText};
use std::{
    ffi::OsString,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::Duration,
};

pub fn open() -> Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([560., 515.])
            .with_min_inner_size([430., 300.]),
        ..Default::default()
    };
    eframe::run_native(
        "RSMIL Player",
        options,
        Box::new(|cc| {
            let mut visuals = egui::Visuals::dark();
            visuals.selection.bg_fill = Color32::from_rgb(32, 94, 83);
            visuals.widgets.inactive.bg_fill = Color32::from_rgb(46, 56, 63);
            cc.egui_ctx.set_visuals(visuals);
            cc.egui_ctx.style_mut(|style| {
                style.spacing.item_spacing = egui::vec2(10., 8.);
                style.spacing.button_padding = egui::vec2(12., 6.);
                style.spacing.interact_size.y = 28.;
            });
            Ok(Box::new(Window {
                cache_size: crate::cache::DEFAULT_CACHE_MIB,
                ..Default::default()
            }))
        }),
    )
    .map_err(|e| anyhow::anyhow!("opening playlist window: {e}"))
}

enum Event {
    Ready,
    Stale,
    MediaError,
    Retry(String),
    End(String),
}

struct Session {
    child: Child,
    events: Receiver<Event>,
    diagnostics: Option<String>,
    media_warning: Option<std::time::Instant>,
}

impl Session {
    fn start(
        source: OsString,
        refresh: Option<u32>,
        fullscreen: bool,
        stream: bool,
        cache_size: u32,
        cache_dir: Option<&Path>,
    ) -> Result<Self> {
        let mut command = Command::new(std::env::current_exe()?);
        command.arg("--cache-size-mib").arg(cache_size.to_string());
        if let Some(dir) = cache_dir {
            command.arg("--cache-dir").arg(dir);
        }
        if let Some(seconds) = refresh {
            command.arg("--refresh-seconds").arg(seconds.to_string());
        }
        if fullscreen {
            command.arg("--fullscreen");
        }
        if stream {
            command.arg("--stream-media");
        }
        let mut child = command
            .arg("--")
            .arg(source)
            .env("RSMIL_CONTROLLER", "1")
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("starting playback")?;
        let pipe = child.stderr.take().unwrap();
        let (sender, events) = mpsc::channel();
        thread::spawn(move || {
            let mut detail = String::new();
            for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                if line == "RSMIL_READY" {
                    let _ = sender.send(Event::Ready);
                } else if line == "RSMIL_STALE" {
                    let _ = sender.send(Event::Stale);
                } else if line == "RSMIL_MEDIA_ERROR" {
                    let _ = sender.send(Event::MediaError);
                } else if let Some(message) = line.strip_prefix("RSMIL_RETRY ") {
                    let _ = sender.send(Event::Retry(message.to_owned()));
                } else if !line.trim().is_empty() {
                    detail.push_str(&line);
                    detail.push('\n');
                    if detail.len() > 4096 {
                        let keep = detail.ceil_char_boundary(detail.len() - 4096);
                        detail.drain(..keep);
                    }
                }
            }
            let _ = sender.send(Event::End(detail.trim().to_owned()));
        });
        Ok(Self {
            child,
            events,
            diagnostics: None,
            media_warning: None,
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Default, PartialEq, Eq)]
enum Refresh {
    #[default]
    Playlist,
    Interval,
    Off,
}

#[derive(Default)]
struct Window {
    refresh: Refresh,
    seconds: u32,
    stream: bool,
    cache_size: u32,
    cache_dir: Option<PathBuf>,
    fullscreen: bool,
    network: bool,
    file: Option<PathBuf>,
    url: String,
    session: Option<Session>,
    status: String,
    error: bool,
}

impl Window {
    fn play(&mut self) -> Result<()> {
        let input = if self.network {
            OsString::from(crate::source::network_url(&self.url)?.as_str())
        } else {
            self.file
                .as_ref()
                .context("Choose a playlist first")?
                .as_os_str()
                .to_owned()
        };
        self.session = Some(Session::start(
            input,
            match self.refresh {
                Refresh::Playlist => None,
                Refresh::Interval => Some(self.seconds.max(1)),
                Refresh::Off => Some(0),
            },
            self.fullscreen,
            self.stream,
            self.cache_size,
            self.cache_dir.as_deref(),
        )?);
        self.status = "Opening playlist…".into();
        Ok(())
    }

    fn update_status(&mut self) -> Result<()> {
        let Some(session) = &mut self.session else {
            return Ok(());
        };
        for event in session.events.try_iter() {
            match event {
                Event::Ready => {
                    self.error = false;
                    self.status = "Playing · Esc to stop".into();
                }
                Event::Stale => {
                    self.error = true;
                    self.status = "Refresh failed · Continuing the previous playlist".into();
                }
                Event::MediaError => {
                    session.media_warning = Some(std::time::Instant::now());
                }
                Event::Retry(message) => {
                    self.error = true;
                    self.status = format!("Retrying in 5 seconds · {message}");
                }
                Event::End(text) => session.diagnostics = Some(text),
            }
        }
        if let Some(message) = &session.diagnostics
            && let Some(exit) = session.child.try_wait()?
        {
            self.error = !exit.success();
            self.status = if exit.success() {
                "Playback finished".into()
            } else if message.is_empty() {
                format!("Player exited with {exit}")
            } else {
                message.clone()
            };
            self.session = None;
        }
        Ok(())
    }
}

impl eframe::App for Window {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        if let Err(e) = self.update_status() {
            self.session = None;
            self.error = true;
            self.status = format!("{e:#}");
        }
        let active = self.session.is_some();
        if active {
            ctx.request_repaint_after(Duration::from_millis(120));
        }
        let accent = Color32::from_rgb(115, 221, 194);
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(24, 30, 34))
                    .inner_margin(24),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.heading(RichText::new("RSMIL Player").size(26.).strong());
                    if !active
                        && let Some(path) =
                            ctx.input(|i| i.raw.dropped_files.iter().find_map(|f| f.path.clone()))
                    {
                        self.network = false;
                        self.file = Some(path);
                        self.status.clear();
                        self.error = false;
                    }
                    let mut submit = false;
                    ui.add_space(16.);
                    ui.add_enabled_ui(!active, |ui| {
                        ui.horizontal(|ui| {
                            ui.selectable_value(&mut self.network, false, "Local file");
                            ui.selectable_value(&mut self.network, true, "Network URL");
                        });
                        ui.add_space(14.);
                        if self.network {
                            ui.label("Playlist URL");
                            let input = ui.add(
                                egui::TextEdit::singleline(&mut self.url)
                                    .desired_width(f32::INFINITY)
                                    .hint_text("https://example.com/playlist.smil"),
                            );
                            submit =
                                input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        } else {
                            ui.label("Playlist file");
                            ui.horizontal(|ui| {
                                if ui.button("Browse…").clicked()
                                    && let Some(path) = rfd::FileDialog::new()
                                        .add_filter("SMIL playlists", &["smil", "smi", "xml"])
                                        .add_filter("All files", &["*"])
                                        .pick_file()
                                {
                                    self.file = Some(path);
                                    self.status.clear();
                                    self.error = false;
                                }
                                let name = self
                                    .file
                                    .as_ref()
                                    .map(|p| p.display().to_string())
                                    .unwrap_or_else(|| "Or drop a playlist here".into());
                                ui.add(egui::Label::new(&name).truncate())
                                    .on_hover_text(&name);
                            });
                        }
                        ui.add_space(8.);
                        ui.horizontal(|ui| {
                            ui.label("Display");
                            ui.selectable_value(&mut self.fullscreen, false, "Windowed");
                            ui.selectable_value(&mut self.fullscreen, true, "Full-screen takeover");
                        });
                        ui.horizontal(|ui| {
                            ui.label("Playlist refresh");
                            egui::ComboBox::from_id_salt("refresh")
                                .selected_text(match self.refresh {
                                    Refresh::Playlist => "Use playlist setting",
                                    Refresh::Interval => "Custom interval",
                                    Refresh::Off => "Off",
                                })
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(
                                        &mut self.refresh,
                                        Refresh::Playlist,
                                        "Use playlist setting",
                                    );
                                    if ui
                                        .selectable_value(
                                            &mut self.refresh,
                                            Refresh::Interval,
                                            "Custom interval",
                                        )
                                        .clicked()
                                        && self.seconds == 0
                                    {
                                        self.seconds = 60;
                                    }
                                    ui.selectable_value(&mut self.refresh, Refresh::Off, "Off");
                                });
                            if self.refresh == Refresh::Interval {
                                ui.add(
                                    egui::DragValue::new(&mut self.seconds)
                                        .range(1..=u32::MAX)
                                        .suffix(" s"),
                                );
                            }
                        });
                        ui.collapsing("Storage and streaming", |ui| {
                            ui.horizontal(|ui| {
                                ui.label("Disk cache target");
                                ui.add(
                                    egui::DragValue::new(&mut self.cache_size)
                                        .range(1..=u32::MAX)
                                        .suffix(" MiB"),
                                );
                            });
                            ui.horizontal(|ui| {
                                if ui.button("Cache folder…").clicked()
                                    && let Some(path) = rfd::FileDialog::new().pick_folder()
                                {
                                    self.cache_dir = Some(path);
                                }
                                if self.cache_dir.is_some() && ui.button("Reset").clicked() {
                                    self.cache_dir = None;
                                }
                                let folder = self.cache_dir.clone().or_else(|| {
                                    std::env::var_os("RSMIL_CACHE_DIR").map(PathBuf::from)
                                });
                                let label = folder
                                    .map(|p| p.display().to_string())
                                    .unwrap_or_else(|| "System cache folder".into());
                                ui.add(egui::Label::new(&label).truncate())
                                    .on_hover_text(label);
                            });

                            ui.checkbox(&mut self.stream, "Stream media without caching");
                        });
                    });
                    ui.add_space(20.);
                    ui.separator();
                    ui.add_space(8.);
                    ui.horizontal(|ui| {
                        let ready = if self.network {
                            !self.url.trim().is_empty()
                        } else {
                            self.file.is_some()
                        };
                        if ui
                            .add_enabled(
                                !active && ready,
                                egui::Button::new(
                                    RichText::new(if self.fullscreen {
                                        "Start takeover"
                                    } else {
                                        "Play"
                                    })
                                    .strong()
                                    .color(Color32::BLACK),
                                )
                                .fill(accent)
                                .min_size([76., 32.].into()),
                            )
                            .clicked()
                            || (submit && ready && !active)
                        {
                            self.error = false;
                            if let Err(e) = self.play() {
                                self.error = true;
                                self.status = format!("{e:#}");
                            }
                        }
                        if ui
                            .add_enabled(
                                active,
                                egui::Button::new("Stop").min_size([64., 32.].into()),
                            )
                            .clicked()
                        {
                            self.session = None;
                            self.error = false;
                            self.status = "Stopped".into();
                        }
                    });
                    ui.add_space(8.);
                    let media_warning = !self.error
                        && self
                            .session
                            .as_ref()
                            .and_then(|s| s.media_warning)
                            .is_some_and(|t| t.elapsed() < Duration::from_secs(8));
                    ui.colored_label(
                        if self.error || media_warning {
                            Color32::LIGHT_RED
                        } else {
                            Color32::LIGHT_GRAY
                        },
                        if media_warning {
                            "Media unavailable · Schedule still running"
                        } else if self.status.is_empty() {
                            "Playlists loop until you press Esc or Stop."
                        } else {
                            &self.status
                        },
                    );
                });
            });
    }
}
