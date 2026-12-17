use anyhow::{Context, Result};
use eframe::egui::{self, Color32, RichText};
use std::{
    ffi::OsString,
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

pub(crate) fn check_shortcut(input: &egui::InputState) -> bool {
    input.events.iter().any(|event| {
        matches!(
            event,
            egui::Event::Key {
                key: egui::Key::F5,
                pressed: true,
                repeat: false,
                ..
            }
        )
    })
}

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
            visuals.widgets.noninteractive.fg_stroke.color = Color32::from_rgb(193, 204, 210);
            visuals.widgets.inactive.fg_stroke.color = Color32::from_rgb(221, 231, 235);
            visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(46, 56, 63);
            visuals.selection.bg_fill = Color32::from_rgb(32, 94, 83);
            visuals.widgets.inactive.bg_fill = Color32::from_rgb(46, 56, 63);
            cc.egui_ctx.set_visuals(visuals);
            cc.egui_ctx.style_mut(|style| {
                for kind in [egui::TextStyle::Body, egui::TextStyle::Button] {
                    style
                        .text_styles
                        .insert(kind, egui::FontId::proportional(14.));
                }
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

#[derive(Default, Clone)]
struct PlaybackStatus {
    info: crate::metadata::Info,
    visible: bool,
    loaded: bool,
    state_fallback: bool,
    failure: Option<String>,
    media_warning: Option<std::time::Instant>,
    cache_warning: Option<std::time::Instant>,
    checking: bool,
    last_check: Option<String>,
    poll: Option<u32>,
    diagnostics: String,
    closed: bool,
}

impl PlaybackStatus {
    fn record(&mut self, line: &str) {
        if line.is_empty() {
            return;
        }
        let keep = line.ceil_char_boundary(line.len().saturating_sub(4096));
        self.diagnostics.push_str(&line[keep..]);
        self.diagnostics.push('\n');
        let keep = self
            .diagnostics
            .ceil_char_boundary(self.diagnostics.len().saturating_sub(4096));
        self.diagnostics.drain(..keep);
    }

    fn checked(&mut self, message: &str) {
        self.checking = false;
        self.last_check = Some(format!(
            "{} · {message}",
            chrono::Local::now().format("%H:%M:%S")
        ));
    }

    fn receive(&mut self, line: &str) -> bool {
        match line {
            "RSMIL_CHECKING" => self.checking = true,
            "RSMIL_UPDATED" | "RSMIL_UNCHANGED" => {
                self.checked(if line == "RSMIL_UPDATED" {
                    "Playlist updated"
                } else {
                    "Up to date"
                });
                self.failure = None;
            }
            "RSMIL_REALIGNED" => self.record("Rejoined the wall-clock schedule."),
            "RSMIL_READY" => {
                self.checking = false;
                self.loaded = true;
                self.state_fallback = false;
                self.failure = None;
            }
            "RSMIL_STATE_FALLBACK" => self.state_fallback = true,
            "RSMIL_VISIBLE" => self.visible = true,
            "RSMIL_IDLE" => self.visible = false,
            "RSMIL_STALE" => {
                self.checked("Check failed");
                self.failure = Some("Refresh failed · Continuing the previous playlist".into())
            }
            "RSMIL_CACHE_BYPASS" => self.cache_warning = Some(std::time::Instant::now()),
            "RSMIL_MEDIA_ERROR" => self.media_warning = Some(std::time::Instant::now()),
            _ => {
                if let Some(seconds) = line
                    .strip_prefix("RSMIL_POLL ")
                    .and_then(|s| s.parse().ok())
                {
                    self.poll = Some(seconds);
                    return true;
                }
                if let Some(json) = line.strip_prefix("RSMIL_INFO ") {
                    let Ok(info) = serde_json::from_str(json) else {
                        return false;
                    };
                    self.info = info;
                    return true;
                }
                let Some(message) = line.strip_prefix("RSMIL_RETRY ") else {
                    return false;
                };
                self.record(message);
                self.checking = false;
                self.failure = Some(if message.contains("://") || message.len() > 60 {
                    "Playlist unavailable · Retrying every 5 seconds".into()
                } else {
                    format!("Retrying every 5 seconds · {message}")
                });
                self.loaded = false;
                self.media_warning = None;
            }
        }
        true
    }

    fn message(&self, now: std::time::Instant) -> (&str, bool, Option<Duration>) {
        if self.checking && !self.loaded {
            return ("Retrying playlist…", false, None);
        }
        if let Some(text) = &self.failure {
            return (text, true, None);
        }
        for (warning, message) in [
            (
                self.media_warning,
                "Media unavailable · Schedule still running",
            ),
            (
                self.cache_warning,
                "Disk cache unavailable · Using network playback",
            ),
        ] {
            if let Some(at) = warning
                && let Some(remaining) =
                    Duration::from_secs(8).checked_sub(now.saturating_duration_since(at))
                && !remaining.is_zero()
            {
                return (message, true, Some(remaining));
            }
        }
        if self.state_fallback {
            return ("External data unavailable · Using inline state", true, None);
        }
        let message = if !self.loaded {
            "Opening playlist…"
        } else if self.visible {
            "Playing · Esc to stop"
        } else {
            "Schedule running · Waiting for visuals"
        };
        (message, false, None)
    }
}

struct Session {
    child: Child,
    // Keep the stderr reader draining even if the launcher is hidden for days.
    status: Arc<Mutex<PlaybackStatus>>,
}

impl Session {
    fn start(source: OsString, config: &Window, ctx: egui::Context) -> Result<Self> {
        let refresh = match config.refresh {
            Refresh::Playlist => None,
            Refresh::Interval => Some(config.seconds.max(1)),
            Refresh::Off => Some(0),
        };
        let mut command = Command::new(std::env::current_exe()?);
        command
            .arg("--cache-size-mib")
            .arg(config.cache_size.to_string());
        if let Some(dir) = &config.cache_dir {
            command.arg("--cache-dir").arg(dir);
        }
        if let Some(seconds) = refresh {
            command.arg("--refresh-seconds").arg(seconds.to_string());
        }
        if config.fullscreen {
            command.arg("--fullscreen");
        }
        if config.blank_idle {
            command.arg("--blank-idle");
        }
        if config.stream {
            command.arg("--stream-media");
        }
        let mut child = command
            .arg("--")
            .arg(source)
            .env("RSMIL_CONTROLLER", "pipe")
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("starting playback")?;
        let pipe = child.stderr.take().unwrap();
        let status = Arc::new(Mutex::new(PlaybackStatus::default()));
        let latest = status.clone();
        thread::spawn(move || {
            for line in BufReader::new(pipe).split(b'\n').map_while(Result::ok) {
                let line = String::from_utf8_lossy(&line);
                let line = line.trim_end();
                let mut state = latest.lock().unwrap();
                if !state.receive(line) {
                    state.record(line);
                }
                drop(state);
                ctx.request_repaint();
            }
            latest.lock().unwrap().closed = true;
            ctx.request_repaint();
        });
        Ok(Self { child, status })
    }

    fn check(&mut self) {
        let mut state = self.status.lock().unwrap();
        if state.checking || state.closed {
            return;
        }
        // At most one byte outstanding until the child reports the result.
        if self
            .child
            .stdin
            .as_mut()
            .is_some_and(|pipe| pipe.write_all(b"R").is_ok())
        {
            state.checking = true;
        } else {
            state.failure = Some("Could not reach the presentation window".into());
        }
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
    blank_idle: bool,
    network: bool,
    file: Option<PathBuf>,
    url: String,
    session: Option<Session>,
    status: String,
    error: bool,
}

impl Window {
    fn play(&mut self, ctx: &egui::Context) -> Result<()> {
        let input = if self.network {
            OsString::from(crate::source::network_url(&self.url)?.as_str())
        } else {
            self.file
                .as_ref()
                .context("Choose a playlist first")?
                .as_os_str()
                .to_owned()
        };
        self.session = Some(Session::start(input, self, ctx.clone())?);
        self.status.clear();
        Ok(())
    }

    fn source_label(&self) -> String {
        if self.network {
            let Ok(url) = crate::source::network_url(&self.url) else {
                return "Network playlist".into();
            };
            // Never show credentials, query strings or fragments in the live summary.
            return format!("{}{}", url.origin().ascii_serialization(), url.path());
        }
        self.file
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    }

    fn summary(&self, ui: &mut egui::Ui, status: &PlaybackStatus, accent: Color32) {
        ui.add_space(6.);
        let source = self.source_label();
        let title = status.info.byline();
        let refresh = match status.poll {
            Some(0) => "Manual only".to_owned(),
            Some(1) => "Every second".to_owned(),
            Some(n) => format!("Every {n} seconds"),
            None => "Waiting for playlist".to_owned(),
        };
        let mode = if self.fullscreen {
            "Full-screen takeover"
        } else {
            "Windowed"
        };
        let storage = if self.stream {
            "Stream media directly".to_owned()
        } else {
            format!("{} MiB cache target", self.cache_size)
        };
        egui::Frame::new()
            .fill(Color32::from_rgb(32, 41, 46))
            .corner_radius(8.)
            .inner_margin(16)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new(if self.network {
                        "Network playlist"
                    } else {
                        "Local playlist"
                    })
                    .size(12.)
                    .color(accent),
                );
                if !title.is_empty() {
                    ui.add(egui::Label::new(RichText::new(title).size(18.).strong()).truncate())
                        .on_hover_text(status.info.summary());
                }
                ui.add(egui::Label::new(&source).truncate())
                    .on_hover_text(&source);
                if !status.info.description.is_empty() {
                    ui.add(
                        egui::Label::new(
                            RichText::new(&status.info.description)
                                .color(Color32::from_rgb(151, 171, 181)),
                        )
                        .truncate(),
                    )
                    .on_hover_text(&status.info.description);
                }
                ui.add_space(4.);
                ui.separator();
                ui.add_space(4.);
                egui::Grid::new("live summary")
                    .min_col_width(110.)
                    .spacing([16., 10.])
                    .show(ui, |ui| {
                        for (name, value) in [
                            ("Display", mode),
                            ("Refresh", refresh.as_str()),
                            ("Media", storage.as_str()),
                        ] {
                            ui.label(RichText::new(name).color(Color32::from_rgb(151, 171, 181)));
                            ui.label(value);
                            ui.end_row();
                        }
                    });
            });
    }

    fn controls(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        playback: Option<&PlaybackStatus>,
        accent: Color32,
    ) {
        let active = self.session.is_some();
        ui.horizontal(|ui| {
            let ready = if self.network {
                !self.url.trim().is_empty()
            } else {
                self.file.is_some()
            };
            let checking = playback.is_some_and(|s| s.checking);
            let label = if active {
                if checking {
                    "Checking…"
                } else if playback.is_some_and(|s| !s.loaded && s.failure.is_none()) {
                    "Opening…"
                } else if playback.is_some_and(|s| !s.loaded) {
                    "Retry now"
                } else {
                    "Check now"
                }
            } else if self.fullscreen {
                "Start takeover"
            } else {
                "Play"
            };
            let enabled = if active {
                playback
                    .is_some_and(|s| !s.closed && !s.checking && (s.loaded || s.failure.is_some()))
            } else {
                ready
            };
            let action = ui.add_enabled(
                enabled,
                egui::Button::new(RichText::new(label).strong().color(Color32::BLACK))
                    .fill(accent)
                    .min_size([if active { 110. } else { 76. }, 32.].into()),
            );
            let clicked = action.clicked();
            if active {
                action.on_hover_text(
                    "Check the playlist and external data now. F5 also works in the presentation.",
                );
                if enabled
                    && (clicked || ui.input(check_shortcut))
                    && let Some(session) = &mut self.session
                {
                    session.check();
                    ctx.request_repaint();
                }
            } else if clicked {
                self.start(ctx);
            }
            if ui
                .add_enabled(
                    active,
                    egui::Button::new("Stop").min_size([64., 32.].into()),
                )
                .clicked()
            {
                self.session = None;
                ctx.request_repaint();
                self.error = false;
                self.status = "Stopped".into();
            }
            if let Some(status) = playback {
                if checking {
                    ui.spinner();
                } else if let Some(last) = &status.last_check {
                    ui.add(egui::Label::new(RichText::new(last).size(12.)).truncate());
                }
            }
        });
    }

    fn playback_status(&mut self, ctx: &egui::Context) -> Result<Option<PlaybackStatus>> {
        let Some(session) = &mut self.session else {
            return Ok(None);
        };
        let status = session.status.lock().unwrap().clone();
        if status.closed {
            let message = status.diagnostics.trim();
            if let Some(exit) = session.child.try_wait()? {
                self.error = !exit.success();
                self.status = if exit.success() {
                    "Playback finished".into()
                } else if message.is_empty() {
                    format!("Player exited with {exit}")
                } else {
                    message.to_owned()
                };
                self.session = None;
                return Ok(None);
            }
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        Ok(Some(status))
    }

    fn start(&mut self, ctx: &egui::Context) {
        self.error = false;
        if let Err(e) = self.play(ctx) {
            self.error = true;
            self.status = format!("{e:#}");
        }
        ctx.request_repaint();
    }
}

impl eframe::App for Window {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        let playback = self.playback_status(ctx).unwrap_or_else(|e| {
            self.session = None;
            self.error = true;
            self.status = format!("{e:#}");
            None
        });
        let active = self.session.is_some();
        let accent = Color32::from_rgb(115, 221, 194);
        let mut submit = false;
        egui::TopBottomPanel::bottom("controls")
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(18, 23, 26))
                    .inner_margin(egui::Margin::symmetric(24, 14)),
            )
            .show(ctx, |ui| {
                self.controls(ui, ctx, playback.as_ref(), accent);

                let (message, warning, wake) = if self.session.is_some() {
                    playback
                        .as_ref()
                        .map_or(("Opening playlist…", false, None), |status| {
                            status.message(std::time::Instant::now())
                        })
                } else if self.status.is_empty() {
                    ("Playlists loop until you press Esc or Stop.", false, None)
                } else {
                    (self.status.as_str(), self.error, None)
                };
                if let Some(delay) = wake {
                    ctx.request_repaint_after(delay);
                }
                let color = if warning {
                    Color32::LIGHT_RED
                } else if self.session.is_some() {
                    accent
                } else {
                    Color32::LIGHT_GRAY
                };
                ui.add(egui::Label::new(RichText::new(message).color(color)).truncate())
                    .on_hover_text(message);
            });
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(24, 30, 34))
                    .inner_margin(24),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.heading(RichText::new("RSMIL Player").size(26.).strong());
                    if let Some(status) = playback.as_ref() {
                        self.summary(ui, status, accent);
                        let detail = status.diagnostics.trim();
                        if !detail.is_empty() {
                            ui.collapsing("Playback details", |ui| {
                                ui.horizontal(|ui| {
                                    if ui.button("Copy details").clicked() {
                                        ui.ctx().copy_text(detail.to_owned());
                                    }
                                    ui.label(
                                        RichText::new("May include URLs and file paths").size(12.),
                                    );
                                });
                                egui::ScrollArea::vertical()
                                    .id_salt("diagnostics")
                                    .max_height(100.)
                                    .stick_to_bottom(true)
                                    .show(ui, |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(detail).monospace().size(12.),
                                            )
                                            .wrap()
                                            .selectable(true),
                                        );
                                    });
                            });
                        }
                        ui.add_space(6.);
                        ui.label(
                            RichText::new(
                                "F5 checks for updates. Stop playback to change settings.",
                            )
                            .color(Color32::from_rgb(151, 171, 181)),
                        );
                        return;
                    }
                    if let Some(path) =
                        ctx.input(|i| i.raw.dropped_files.iter().find_map(|f| f.path.clone()))
                    {
                        self.network = false;
                        self.file = Some(path);
                        self.status.clear();
                        self.error = false;
                    }

                    ui.add_space(8.);
                    ui.add_enabled_ui(self.session.is_none(), |ui| {
                        let network = self.network;
                        ui.horizontal(|ui| {
                            ui.selectable_value(&mut self.network, false, "Local file");
                            ui.selectable_value(&mut self.network, true, "Network URL");
                        });
                        if network != self.network {
                            self.status.clear();
                            self.error = false;
                        }
                        ui.add_space(8.);
                        if self.network {
                            ui.label("Playlist URL");
                            let input = ui.add(
                                egui::TextEdit::singleline(&mut self.url)
                                    .desired_width(f32::INFINITY)
                                    .hint_text("https://example.com/playlist.smil"),
                            );
                            if input.changed() {
                                self.error = false;
                                self.status.clear();
                            }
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
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Display");
                            ui.selectable_value(&mut self.fullscreen, false, "Windowed");
                            ui.selectable_value(&mut self.fullscreen, true, "Full-screen takeover");
                        });
                        ui.checkbox(&mut self.blank_idle, "Hide waiting message during gaps");
                        ui.horizontal_wrapped(|ui| {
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
                });
            });
        if submit && !active && self.session.is_none() && !self.url.trim().is_empty() {
            self.start(ctx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    #[test]
    fn only_the_initial_f5_press_requests_a_check() {
        let mut input = egui::InputState::default();
        for (key, pressed, repeat, expected) in [
            (egui::Key::F5, true, false, true),
            (egui::Key::F5, true, true, false),
            (egui::Key::F5, false, false, false),
            (egui::Key::F4, true, false, false),
        ] {
            input.events = vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat,
                modifiers: Default::default(),
            }];
            assert_eq!(check_shortcut(&input), expected);
        }
    }

    #[test]
    fn summary_omits_network_credentials_and_tokens() {
        let window = Window {
            network: true,
            url: "https://user:pass@example.com:8443/playlist.smil?access=secret#id".into(),
            ..Default::default()
        };
        assert_eq!(
            window.source_label(),
            "https://example.com:8443/playlist.smil"
        );
        let mut status = PlaybackStatus::default();
        assert!(status.receive("RSMIL_POLL 90"));
        assert_eq!(status.poll, Some(90));
    }

    #[test]
    fn refresh_reports_are_independent_of_visible_frames() {
        let mut s = PlaybackStatus::default();
        for line in [
            "RSMIL_READY",
            "RSMIL_VISIBLE",
            "RSMIL_CHECKING",
            "RSMIL_STALE",
        ] {
            assert!(s.receive(line));
        }
        assert!(s.visible && s.loaded && !s.checking && s.failure.is_some());
        assert!(s.last_check.as_ref().unwrap().ends_with("Check failed"));
        for (event, label) in [
            ("RSMIL_UNCHANGED", "Up to date"),
            ("RSMIL_UPDATED", "Playlist updated"),
        ] {
            s.receive("RSMIL_CHECKING");
            assert!(s.checking);
            s.receive(event);
            assert!(s.visible && !s.checking && s.failure.is_none());
            assert!(s.last_check.as_ref().unwrap().ends_with(label));
        }
    }

    #[test]
    fn diagnostic_history_stays_bounded_and_keeps_recent_unicode_errors() {
        let mut s = PlaybackStatus::default();
        s.record(&"🖥".repeat(5000));
        s.record("latest error");
        assert!(s.diagnostics.len() <= 4096);
        assert!(s.diagnostics.ends_with("latest error\n"));
    }

    #[test]
    fn external_state_fallback_survives_frame_changes_and_clears_on_recovery() {
        let mut status = PlaybackStatus::default();
        for signal in [
            "RSMIL_READY",
            "RSMIL_STATE_FALLBACK",
            "RSMIL_IDLE",
            "RSMIL_VISIBLE",
        ] {
            assert!(status.receive(signal));
        }
        assert!(status.message(Instant::now()).0.contains("inline"));
        status.receive("RSMIL_READY");
        assert!(!status.message(Instant::now()).1);
    }

    #[test]
    fn schedule_readiness_does_not_claim_a_frame_was_displayed() {
        let mut s = PlaybackStatus::default();
        let now = Instant::now();
        assert!(s.receive("RSMIL_IDLE"));
        assert_eq!(s.message(now).0, "Opening playlist…");
        s.receive("RSMIL_READY");
        assert!(s.message(now).0.contains("Waiting"));
        s.receive("RSMIL_VISIBLE");
        assert!(s.message(now).0.contains("Playing"));
        s.receive("RSMIL_IDLE");
        assert!(s.message(now).0.contains("Waiting"));
        assert!(!s.receive("unrelated decoder diagnostic"));
    }

    #[test]
    fn controller_metadata_changes_do_not_clear_playback_warnings() {
        let mut s = PlaybackStatus::default();
        for line in [
            "RSMIL_READY",
            "RSMIL_VISIBLE",
            "RSMIL_STALE",
            r#"RSMIL_INFO {"title":"Brunch","creator":"Kitchen","description":"Fresh"}"#,
        ] {
            assert!(s.receive(line));
        }
        assert_eq!(s.info.byline(), "Brunch · Kitchen");
        assert!(!s.receive("RSMIL_INFO malformed"));
        assert_eq!(s.info.title, "Brunch");
        assert!(s.receive(r#"RSMIL_INFO {"title":"","creator":"","description":""}"#));
        assert!(s.info.byline().is_empty());
        assert!(s.message(Instant::now()).0.contains("Refresh failed"));
    }

    #[test]
    fn refresh_and_retry_failures_survive_visual_changes_until_ready() {
        let mut s = PlaybackStatus::default();
        let now = Instant::now();
        for line in [
            "RSMIL_VISIBLE",
            "RSMIL_READY",
            "RSMIL_STALE",
            "RSMIL_IDLE",
            "RSMIL_VISIBLE",
        ] {
            s.receive(line);
        }
        assert!(s.message(now).0.contains("Refresh failed"));
        assert!(s.message(now).1);
        s.receive("RSMIL_READY");
        assert!(!s.message(now).1);
        s.receive("RSMIL_RETRY unavailable");
        s.receive("RSMIL_IDLE");
        assert!(s.message(now).0.contains("unavailable"));
        s.receive("RSMIL_READY");
        assert!(s.message(now).0.contains("Waiting"));
    }

    #[test]
    fn cache_warning_does_not_hide_failures_or_replace_playback_status() {
        let mut s = PlaybackStatus::default();
        for line in ["RSMIL_CACHE_BYPASS", "RSMIL_READY", "RSMIL_VISIBLE"] {
            assert!(s.receive(line));
        }
        let start = s.cache_warning.unwrap();
        assert!(s.message(start).0.contains("network playback"));
        assert!(
            s.message(start + Duration::from_secs(8))
                .0
                .contains("Playing")
        );
        s.receive("RSMIL_STALE");
        assert!(s.message(start).0.contains("Refresh failed"));
    }

    #[test]
    fn temporary_media_warning_expires_without_status_polling() {
        let mut s = PlaybackStatus::default();
        for line in ["RSMIL_READY", "RSMIL_MEDIA_ERROR", "RSMIL_VISIBLE"] {
            s.receive(line);
        }
        let start = s.media_warning.unwrap();
        assert_eq!(s.message(start).2, Some(Duration::from_secs(8)));
        let (text, warning, wake) = s.message(start + Duration::from_secs(8));
        assert!(text.contains("Playing"));
        assert!(!warning);
        assert_eq!(wake, None);
    }
}
