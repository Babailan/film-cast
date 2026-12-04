//! film-cast desktop app (egui).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui;
use film_cast::controller::{AppStatus, Controller, is_video_file};
use film_cast::discovery::{self, Device};
use film_cast::plan::Prefs;
use film_cast::{DEFAULT_HTTP_PORT, fmt_time};
use tokio::runtime::Runtime;
use tokio::sync::watch;

fn main() -> eframe::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "film_cast=info".into()),
        )
        .init();

    let rt = Runtime::new().expect("tokio runtime");
    let ctl = match rt.block_on(Controller::start(DEFAULT_HTTP_PORT)) {
        Ok(c) => c,
        Err(_) => rt
            .block_on(Controller::start(0))
            .expect("could not start the HTTP server"),
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("film-cast")
            .with_inner_size([820.0, 560.0])
            .with_min_inner_size([560.0, 380.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        "film-cast",
        options,
        Box::new(move |_cc| Ok(Box::new(App::new(rt, ctl)))),
    )
}

struct App {
    rt: Runtime,
    ctl: Arc<Controller>,
    status: watch::Receiver<AppStatus>,
    devices: Arc<Mutex<Option<Vec<Device>>>>,
    scanning: Arc<Mutex<bool>>,
    selected_device: Option<usize>,
    playlist: Vec<PathBuf>,
    selected_item: Option<usize>,
    prefs: Prefs,
    error: Arc<Mutex<Option<String>>>,
    seek_drag: Option<f64>,
    volume: f32,
}

impl App {
    fn new(rt: Runtime, ctl: Arc<Controller>) -> Self {
        let status = ctl.status();
        let mut app = App {
            rt,
            ctl,
            status,
            devices: Arc::default(),
            scanning: Arc::default(),
            selected_device: None,
            playlist: Vec::new(),
            selected_item: None,
            prefs: Prefs::default(),
            error: Arc::default(),
            seek_drag: None,
            volume: 0.5,
        };
        app.scan();
        app
    }

    fn scan(&mut self) {
        let (devices, scanning) = (self.devices.clone(), self.scanning.clone());
        *scanning.lock().unwrap() = true;
        self.rt.spawn_blocking(move || {
            let found = discovery::discover(Duration::from_secs(4)).unwrap_or_default();
            *devices.lock().unwrap() = Some(found);
            *scanning.lock().unwrap() = false;
        });
    }

    fn device(&self) -> Option<Device> {
        let devices = self.devices.lock().unwrap();
        let list = devices.as_ref()?;
        self.selected_device
            .and_then(|i| list.get(i))
            .or(list.first())
            .cloned()
    }

    /// Run a controller action in the background and surface its error.
    fn run<F>(&self, f: impl FnOnce(Arc<Controller>) -> F + Send + 'static)
    where
        F: std::future::Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let (ctl, err) = (self.ctl.clone(), self.error.clone());
        self.rt.spawn(async move {
            if let Err(e) = f(ctl).await {
                *err.lock().unwrap() = Some(format!("{e:#}"));
            }
        });
    }

    fn play_item(&mut self, index: usize) {
        let Some(file) = self.playlist.get(index).cloned() else {
            return;
        };
        let Some(device) = self.device() else {
            *self.error.lock().unwrap() = Some("No Cast device selected".into());
            return;
        };
        self.selected_item = Some(index);
        *self.error.lock().unwrap() = None;
        let prefs = self.prefs.clone();
        self.run(move |ctl| async move { ctl.cast(device, file, 0.0, prefs).await });
    }

    fn add_files(&mut self, files: impl IntoIterator<Item = PathBuf>) {
        for f in files {
            if is_video_file(&f) && !self.playlist.contains(&f) {
                self.playlist.push(f);
            }
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        ctx.request_repaint_after(Duration::from_millis(400));
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        self.add_files(dropped);
        let st = self.status.borrow().clone();

        egui::Panel::top("devices").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("film-cast");
                ui.separator();
                ui.label("Device:");
                let devices = self.devices.lock().unwrap().clone();
                let names: Vec<String> = devices
                    .as_ref()
                    .map(|d| {
                        d.iter()
                            .map(|d| format!("{} ({})", d.name, d.model))
                            .collect()
                    })
                    .unwrap_or_default();
                let current = self
                    .selected_device
                    .and_then(|i| names.get(i).cloned())
                    .or_else(|| names.first().cloned())
                    .unwrap_or_else(|| "none found".into());
                egui::ComboBox::from_id_salt("device")
                    .selected_text(current)
                    .width(260.0)
                    .show_ui(ui, |ui| {
                        for (i, n) in names.iter().enumerate() {
                            ui.selectable_value(&mut self.selected_device, Some(i), n);
                        }
                    });
                let scanning = *self.scanning.lock().unwrap();
                if ui
                    .add_enabled(
                        !scanning,
                        egui::Button::new(if scanning { "Scanning…" } else { "Refresh" }),
                    )
                    .clicked()
                {
                    self.scan();
                }
            });
        });

        egui::Panel::bottom("player")
            .min_size(120.0)
            .show(ui, |ui| {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.strong(if st.title.is_empty() {
                        "Nothing playing"
                    } else {
                        &st.title
                    });
                    if let Some(d) = &st.device {
                        ui.label(format!("on {d}"));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(if st.player_state.is_empty() {
                            &st.phase
                        } else {
                            &st.player_state
                        });
                    });
                });

                let duration = st.duration.unwrap_or(0.0).max(1.0);
                ui.horizontal(|ui| {
                    let mut pos = self.seek_drag.unwrap_or(st.position);
                    ui.label(fmt_time(pos));
                    let width = ui.available_width() - 70.0;
                    ui.spacing_mut().slider_width = width.max(100.0);
                    let r = ui.add_enabled(
                        st.duration.is_some() && !st.busy,
                        egui::Slider::new(&mut pos, 0.0..=duration).show_value(false),
                    );
                    if r.dragged() || r.changed() {
                        self.seek_drag = Some(pos);
                    }
                    if (r.drag_stopped() || (r.changed() && !r.dragged()))
                        && let Some(t) = self.seek_drag.take()
                    {
                        self.run(move |ctl| async move { ctl.seek(t).await });
                    }
                    ui.label(fmt_time(duration));
                });
                ui.horizontal(|ui| {
                    let playing = st.player_state == "PLAYING" || st.player_state == "BUFFERING";
                    if ui
                        .button(if playing { "⏸ Pause" } else { "▶ Play" })
                        .clicked()
                    {
                        if st.title.is_empty() {
                            let i = self.selected_item.unwrap_or(0);
                            self.play_item(i);
                        } else {
                            self.run(|ctl| async move { ctl.toggle_pause().await });
                        }
                    }
                    if ui.button("⏹ Stop").clicked() {
                        self.run(|ctl| async move { ctl.stop().await });
                    }
                    if ui.button("⏭ Next").clicked() {
                        let next = self.selected_item.map(|i| i + 1).unwrap_or(0);
                        self.play_item(next);
                    }
                    ui.separator();
                    ui.label("🔊");
                    let r =
                        ui.add(egui::Slider::new(&mut self.volume, 0.0..=1.0).show_value(false));
                    if r.drag_stopped() || (r.changed() && !r.dragged()) {
                        let v = self.volume as f64;
                        self.run(move |ctl| async move { ctl.set_volume(v).await });
                    }
                    if !st.busy
                        && let Some(v) = st.volume
                        && !r.dragged()
                    {
                        self.volume = v as f32;
                    }
                    ui.separator();
                    if st.buffered_until > 0.0 {
                        ui.weak(format!("converted to {}", fmt_time(st.buffered_until)));
                    }
                });
                if !st.plan.is_empty() {
                    ui.weak(&st.plan);
                }
                let err = self.error.lock().unwrap().clone();
                if st.busy {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(&st.message);
                    });
                } else if let Some(e) =
                    err.or_else(|| (!st.message.is_empty()).then(|| st.message.clone()))
                {
                    ui.colored_label(ui.visuals().warn_fg_color, e);
                }
                ui.add_space(4.0);
            });

        egui::Panel::right("options")
            .resizable(false)
            .default_size(200.0)
            .show(ui, |ui| {
                ui.heading("Options");
                ui.checkbox(&mut self.prefs.force_transcode, "Always convert");
                ui.checkbox(&mut self.prefs.no_hevc, "Device has no HEVC");
                ui.label("Max convert height:");
                let mut h = self.prefs.max_transcode_height.unwrap_or(1080);
                egui::ComboBox::from_id_salt("maxh")
                    .selected_text(format!("{h}p"))
                    .show_ui(ui, |ui| {
                        for v in [720, 1080, 1440, 2160] {
                            ui.selectable_value(&mut h, v, format!("{v}p"));
                        }
                    });
                self.prefs.max_transcode_height = Some(h);
                ui.separator();
                ui.weak(format!("Serving on port {}", self.ctl.port()));
                ui.weak("Subtitles: put a .srt or .vtt with the same name next to the video.");
            });

        egui::CentralPanel::default().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Playlist");
                if ui.button("Add files…").clicked()
                    && let Some(files) = rfd::FileDialog::new()
                        .add_filter(
                            "Video",
                            &[
                                "mkv", "mp4", "m4v", "mov", "avi", "wmv", "ts", "m2ts", "webm",
                                "mpg", "mpeg",
                            ],
                        )
                        .pick_files()
                {
                    self.add_files(files);
                }
                if ui.button("Clear").clicked() {
                    self.playlist.clear();
                    self.selected_item = None;
                }
            });
            ui.separator();
            if self.playlist.is_empty() {
                ui.centered_and_justified(|ui| {
                    ui.weak("Drop video files here or use “Add files…”")
                });
                return;
            }
            let mut play = None;
            let mut remove = None;
            egui::ScrollArea::vertical().show(ui, |ui| {
                for (i, path) in self.playlist.iter().enumerate() {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let r = ui
                        .selectable_label(self.selected_item == Some(i), name)
                        .on_hover_text(path.display().to_string());
                    if r.double_clicked() {
                        play = Some(i);
                    } else if r.clicked() {
                        self.selected_item = Some(i);
                    }
                    r.context_menu(|ui| {
                        if ui.button("Play").clicked() {
                            play = Some(i);
                            ui.close();
                        }
                        if ui.button("Remove").clicked() {
                            remove = Some(i);
                            ui.close();
                        }
                    });
                }
            });
            if let Some(i) = play {
                self.play_item(i);
            }
            if let Some(i) = remove {
                self.playlist.remove(i);
                self.selected_item = None;
            }
        });
    }

    fn on_exit(&mut self) {
        let ctl = self.ctl.clone();
        let _ = self.rt.block_on(async move {
            tokio::time::timeout(Duration::from_secs(3), ctl.stop()).await
        });
    }
}
