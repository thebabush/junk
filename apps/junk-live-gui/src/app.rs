//! The window: a status bar, a settings sidebar, the stat tiles, the zone bar, the plot
//! and a log. It reads the [`Shared`] state every frame and never blocks on it for long.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, ComboBox, DragValue, Event, Layout, RichText, Sense, Slider,
    Stroke, UserData, ViewportCommand, vec2,
};
use egui_plot::{
    Corner, HoverPosition, Legend, Line, LineStyle, Plot, PlotBounds, PlotPoint, Polygon, Text,
};
use junk_ble::Found;
use tokio::sync::mpsc;

use crate::audio::{Audio, Control, Mode, Noise};
use crate::signal::{self, Bucket, Sample, Smoothing, ZONES};
use crate::state::{Phase, Shared, Stored};
use crate::worker::Command;

/// How much of the stream the plot shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Window {
    /// The last two minutes.
    TwoMinutes,
    /// The last five minutes.
    FiveMinutes,
    /// The last quarter of an hour.
    FifteenMinutes,
    /// Everything since the start.
    All,
}

impl Window {
    const ALL: [Window; 4] = [
        Window::TwoMinutes,
        Window::FiveMinutes,
        Window::FifteenMinutes,
        Window::All,
    ];

    fn seconds(self) -> Option<f64> {
        match self {
            Window::TwoMinutes => Some(120.0),
            Window::FiveMinutes => Some(300.0),
            Window::FifteenMinutes => Some(900.0),
            Window::All => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Window::TwoMinutes => "2 min",
            Window::FiveMinutes => "5 min",
            Window::FifteenMinutes => "15 min",
            Window::All => "all",
        }
    }
}

/// What the window starts out set to, from the command line.
#[derive(Clone, Debug)]
pub struct Settings {
    /// The ring to look for, as `--device` named it.
    pub device: Option<String>,
    /// The sport type to start.
    pub sport: u8,
    /// How many minutes a workout may run.
    pub max_minutes: u64,
    /// The maximum heart rate the zones are cut from.
    pub max_hr: u8,
    /// Whether the worker is a demo.
    pub demo: bool,
    /// Whether to start the workout as soon as the window opens.
    pub autostart: bool,
    /// Where to save a PNG of the window, and how long after opening.
    pub snapshot: Option<(PathBuf, Duration)>,
}

/// What the UI copies out of the shared state each frame, so the lock is held briefly.
struct Snapshot {
    phase: Phase,
    found: Vec<Found>,
    device: Option<String>,
    mtu: Option<u16>,
    battery: Option<u8>,
    activity: Option<crate::state::Activity>,
    stored: Option<Stored>,
    samples: Vec<Sample>,
    elapsed: f64,
    log: Vec<String>,
}

/// The window's state.
// The toggles are what a settings panel is made of.
#[allow(clippy::struct_excessive_bools)]
pub struct App {
    shared: Arc<Mutex<Shared>>,
    worker: mpsc::UnboundedSender<Command>,
    settings: Settings,
    /// The id of the ring picked in the combo box; `None` is the command line's choice.
    picked: Option<String>,
    smoothing: Smoothing,
    max_hr: u8,
    window: Window,
    audio: Option<Audio>,
    audio_on: bool,
    audio_error: Option<String>,
    control: Control,
    /// The bpm the sound is centred on.
    target_bpm: f32,
    /// [`Mode::Filter`]: how many bpm move the band one octave.
    bpm_per_octave: f32,
    /// [`Mode::Volume`]: over how many bpm above the target the noise reaches full gain.
    span_bpm: f32,
    beat: bool,
    show_log: bool,
    /// Whether the window was asked to close and waits for the session to stop.
    closing: bool,
    /// When the window opened, for the snapshot.
    opened: Instant,
    /// Whether the snapshot has been asked for.
    snapshot_asked: bool,
}

impl App {
    /// A window over `shared`, talking to `worker`.
    pub fn new(
        shared: Arc<Mutex<Shared>>,
        worker: mpsc::UnboundedSender<Command>,
        settings: Settings,
    ) -> App {
        if settings.autostart {
            let device = settings.device.clone();
            let _ = worker.send(Command::Start {
                device,
                sport: settings.sport,
                max_seconds: settings.max_minutes.saturating_mul(60),
            });
        }
        App {
            max_hr: settings.max_hr,
            shared,
            worker,
            settings,
            picked: None,
            smoothing: Smoothing::default(),
            window: Window::FiveMinutes,
            audio: None,
            audio_on: false,
            audio_error: None,
            control: Control::default(),
            target_bpm: 70.0,
            bpm_per_octave: 20.0,
            span_bpm: 20.0,
            beat: false,
            show_log: false,
            closing: false,
            opened: Instant::now(),
            snapshot_asked: false,
        }
    }

    /// Asks for the window's pixels once the time comes, and saves them when they arrive.
    fn handle_snapshot(&mut self, ctx: &egui::Context) {
        let Some((path, after)) = &self.settings.snapshot else {
            return;
        };
        if !self.snapshot_asked && self.opened.elapsed() >= *after {
            self.snapshot_asked = true;
            eprintln!("snapshot: asking for the window's pixels");
            ctx.send_viewport_cmd(ViewportCommand::Screenshot(UserData::default()));
        }
        let image = ctx.input(|i| {
            i.events.iter().find_map(|event| match event {
                Event::Screenshot { image, .. } => Some(Arc::clone(image)),
                _ => None,
            })
        });
        if let Some(image) = image {
            let [width, height] = image.size;
            let saved = u32::try_from(width)
                .ok()
                .zip(u32::try_from(height).ok())
                .ok_or_else(|| anyhow::anyhow!("image too large"))
                .and_then(|(w, h)| {
                    image::save_buffer(path, image.as_raw(), w, h, image::ColorType::Rgba8)
                        .map_err(anyhow::Error::from)
                });
            match saved {
                Ok(()) => eprintln!("saved {}", path.display()),
                Err(err) => eprintln!("cannot save {}: {err}", path.display()),
            }
        }
    }

    fn snapshot(&self) -> Snapshot {
        let s = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        Snapshot {
            phase: s.phase.clone(),
            found: s.found.clone(),
            device: s.device.clone(),
            mtu: s.mtu,
            battery: s.battery,
            activity: s.activity,
            stored: s.stored.clone(),
            samples: s.samples.clone(),
            elapsed: s.elapsed(),
            log: if self.show_log {
                s.log.iter().rev().take(12).rev().cloned().collect()
            } else {
                Vec::new()
            },
        }
    }

    fn send(&self, command: Command) {
        let _ = self.worker.send(command);
    }

    fn start(&self) {
        let device = self.picked.clone().or_else(|| self.settings.device.clone());
        self.send(Command::Start {
            device,
            sport: self.settings.sport,
            max_seconds: self.settings.max_minutes.saturating_mul(60),
        });
    }

    fn stop(&self) {
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .request_stop();
    }

    /// Lets the session stop before the window goes: the first close request becomes a
    /// stop, the window closes once the worker is idle.
    fn handle_close(&mut self, ctx: &egui::Context, busy: bool) {
        if ctx.input(|i| i.viewport().close_requested()) && busy && !self.closing {
            self.closing = true;
            self.stop();
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
        }
        if self.closing && !busy {
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
    }

    /// Keeps the sound following the smoothed heart rate.
    fn drive_audio(&mut self, bpm: Option<f64>) {
        if self.audio_on && self.audio.is_none() {
            match Audio::start(self.control) {
                Ok(audio) => {
                    self.audio = Some(audio);
                    self.audio_error = None;
                }
                Err(err) => {
                    self.audio_error = Some(format!("{err:#}"));
                    self.audio_on = false;
                }
            }
        }
        if !self.audio_on {
            self.audio = None;
            return;
        }
        #[allow(clippy::cast_possible_truncation)]
        let bpm = bpm.map(|bpm| bpm as f32);
        let above = bpm.map_or(0.0, |bpm| bpm - self.target_bpm);
        self.control.cutoff_hz = 110.0 * (above / self.bpm_per_octave.max(1.0)).exp2();
        self.control.gain = (above / self.span_bpm.max(1.0)).clamp(0.0, 1.0);
        self.control.beat_hz = match (self.beat, bpm) {
            (true, Some(bpm)) => Some(bpm / 60.0),
            _ => None,
        };
        if let Some(audio) = &self.audio {
            audio.set(self.control);
        }
    }

    fn top_bar(&mut self, ui: &mut egui::Ui, snap: &Snapshot) {
        let busy = snap.phase.is_busy();
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!busy && !self.settings.demo, egui::Button::new("Scan"))
                .clicked()
            {
                self.send(Command::Scan);
            }
            let picked_text = self
                .picked
                .as_ref()
                .and_then(|id| snap.found.iter().find(|f| f.id.to_string() == *id))
                .map(junk_ble::describe)
                .or_else(|| self.settings.device.clone())
                .unwrap_or_else(|| {
                    if self.settings.demo {
                        "demo ring".to_owned()
                    } else {
                        "the one ring found".to_owned()
                    }
                });
            ui.add_enabled_ui(!busy && !self.settings.demo, |ui| {
                ComboBox::from_id_salt("device")
                    .selected_text(picked_text)
                    .width(260.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.picked, None, "the one ring found");
                        for found in &snap.found {
                            let id = found.id.to_string();
                            ui.selectable_value(
                                &mut self.picked,
                                Some(id),
                                junk_ble::describe(found),
                            );
                        }
                    });
            });
            ui.add_enabled_ui(!busy, |ui| {
                ui.label("sport");
                ui.add(DragValue::new(&mut self.settings.sport).range(0..=255));
                ui.label("limit");
                ui.add(
                    DragValue::new(&mut self.settings.max_minutes)
                        .range(1..=600)
                        .suffix(" min"),
                );
            });
            if ui.add_enabled(!busy, egui::Button::new("Start")).clicked() {
                self.start();
            }
            if ui
                .add_enabled(snap.phase.can_stop(), egui::Button::new("Stop"))
                .clicked()
            {
                self.stop();
            }
            ui.separator();
            let (dot, label) = match &snap.phase {
                Phase::Streaming => (Color32::from_rgb(0x0c, 0xa3, 0x0c), snap.phase.label()),
                Phase::Failed(_) => (Color32::from_rgb(0xd0, 0x3b, 0x3b), snap.phase.label()),
                Phase::Idle | Phase::Done => (ui.visuals().weak_text_color(), snap.phase.label()),
                _ => (Color32::from_rgb(0xfa, 0xb2, 0x19), snap.phase.label()),
            };
            let label = if self.closing {
                format!("{label}, closing")
            } else {
                label
            };
            let (rect, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
            ui.painter().circle_filled(rect.center(), 4.5, dot);
            ui.label(label);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if let Some(battery) = snap.battery {
                    ui.weak(format!("battery {battery} %"));
                }
                if let Some(mtu) = snap.mtu {
                    ui.weak(format!("mtu {mtu}"));
                }
                if let Some(device) = &snap.device {
                    ui.weak(device);
                }
            });
        });
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        ui.strong("Smoothing");
        ui.add(Slider::new(&mut self.smoothing.median, 1..=15).text("median"));
        ui.add(
            Slider::new(&mut self.smoothing.tau, 0.0..=30.0)
                .suffix(" s")
                .text("tau"),
        );
        ui.add_space(8.0);
        ui.strong("Zones");
        ui.horizontal(|ui| {
            ui.label("max hr");
            ui.add(
                DragValue::new(&mut self.max_hr)
                    .range(100..=230)
                    .suffix(" bpm"),
            );
        });
        let dark = ui.visuals().dark_mode;
        let max_hr = f64::from(self.max_hr);
        for (i, zone) in ZONES.iter().enumerate().rev() {
            ui.horizontal(|ui| {
                let (swatch, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                ui.painter()
                    .rect_filled(swatch, 2.0, bucket_color(Bucket::Zone(i), dark));
                let from = signal::zone_floor(zone, max_hr).round();
                let to = ZONES.get(i + 1).map_or_else(String::new, |next| {
                    format!("–{:.0}", signal::zone_floor(next, max_hr).round() - 1.0)
                });
                ui.small(format!("{} {}  {from:.0}{to}", zone.short, zone.name));
            });
        }
        ui.add_space(8.0);
        self.audio_settings(ui);
        ui.add_space(8.0);
        ui.strong("View");
        ui.horizontal_wrapped(|ui| {
            for window in Window::ALL {
                ui.selectable_value(&mut self.window, window, window.label());
            }
        });
        ui.checkbox(&mut self.show_log, "show log");
    }

    fn audio_settings(&mut self, ui: &mut egui::Ui) {
        ui.strong("Audio");
        ui.checkbox(&mut self.audio_on, "sound on");
        if let Some(err) = &self.audio_error {
            ui.colored_label(Color32::from_rgb(0xd0, 0x3b, 0x3b), err);
        }
        ui.horizontal(|ui| {
            ui.label("mode");
            ComboBox::from_id_salt("mode")
                .selected_text(match self.control.mode {
                    Mode::Filter => "pitch follows bpm",
                    Mode::Volume => "louder above target",
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.control.mode, Mode::Filter, "pitch follows bpm");
                    ui.selectable_value(
                        &mut self.control.mode,
                        Mode::Volume,
                        "louder above target",
                    );
                });
        });
        ui.horizontal(|ui| {
            ui.label("noise");
            ui.selectable_value(&mut self.control.noise, Noise::White, "white");
            ui.selectable_value(&mut self.control.noise, Noise::Brown, "brown");
        });
        ui.horizontal(|ui| {
            ui.label("target");
            ui.add(
                DragValue::new(&mut self.target_bpm)
                    .range(40.0..=200.0)
                    .suffix(" bpm"),
            );
        });
        match self.control.mode {
            Mode::Filter => {
                ui.horizontal(|ui| {
                    ui.label("octave per");
                    ui.add(
                        DragValue::new(&mut self.bpm_per_octave)
                            .range(5.0..=60.0)
                            .suffix(" bpm"),
                    );
                });
                ui.add(Slider::new(&mut self.control.resonance, 0.0..=1.0).text("narrow"));
                ui.small(format!("band at {:.0} Hz", self.control.cutoff_hz));
            }
            Mode::Volume => {
                ui.horizontal(|ui| {
                    ui.label("full at +");
                    ui.add(
                        DragValue::new(&mut self.span_bpm)
                            .range(1.0..=60.0)
                            .suffix(" bpm"),
                    );
                });
                ui.small(format!("gain {:.0} %", self.control.gain * 100.0));
            }
        }
        ui.add(Slider::new(&mut self.control.volume, 0.0..=1.0).text("volume"));
        ui.checkbox(&mut self.beat, "thump on every beat");
        if let Some(audio) = &self.audio {
            ui.small(audio.description());
        }
        ui.add_space(8.0);
    }

    fn tiles(&self, ui: &mut egui::Ui, snap: &Snapshot, smoothed: &[[f64; 2]]) {
        let instant = snap.samples.iter().rev().find_map(|s| s.bpm);
        let current = smoothed.last().map(|p| p[1]);
        let dark = ui.visuals().dark_mode;
        let max_hr = f64::from(self.max_hr);
        ui.horizontal(|ui| {
            tile(
                ui,
                &instant.map_or_else(|| "–".to_owned(), |bpm| bpm.to_string()),
                "instant bpm",
                None,
            );
            tile(
                ui,
                &current.map_or_else(|| "–".to_owned(), |bpm| format!("{bpm:.1}")),
                "smoothed bpm",
                None,
            );
            let bucket = current.map(|bpm| signal::bucket_of(bpm, max_hr));
            let (name, sub) = match bucket {
                Some(Bucket::Zone(i)) => (
                    Bucket::Zone(i).title(),
                    format!("{}–{} % of {}", ZONES[i].lo, ZONES[i].hi, self.max_hr),
                ),
                Some(Bucket::Rest) => (
                    Bucket::Rest.title(),
                    format!("below 50 % of {}", self.max_hr),
                ),
                None => ("–".to_owned(), "zone".to_owned()),
            };
            tile(ui, &name, &sub, bucket.map(|b| bucket_color(b, dark)));
            tile(ui, &signal::clock(snap.elapsed), "elapsed", None);
            if let Some(activity) = snap.activity {
                tile(
                    ui,
                    &format!(
                        "{} · {:.0} kcal · {:.1} km",
                        activity.steps,
                        f64::from(activity.cal) / 1000.0,
                        f64::from(activity.distance_m) / 1000.0
                    ),
                    "today: steps, energy, distance",
                    None,
                );
            }
        });
    }

    fn zone_bar(&self, ui: &mut egui::Ui, smoothed: &[[f64; 2]]) {
        let dark = ui.visuals().dark_mode;
        let tally = signal::time_in_buckets(smoothed, f64::from(self.max_hr));
        let total: f64 = tally.iter().sum();
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 14.0), Sense::hover());
        let painter = ui.painter();
        painter.rect_filled(rect, 3.0, ui.visuals().faint_bg_color);
        if total > 0.0 {
            let mut x = rect.left();
            for bucket in Bucket::ALL {
                let seconds = tally[bucket.index()];
                if seconds <= 0.0 {
                    continue;
                }
                #[allow(clippy::cast_possible_truncation)]
                let width = (seconds / total * f64::from(rect.width())) as f32;
                let segment = egui::Rect::from_min_size(
                    egui::pos2(x, rect.top()),
                    vec2((width - 1.0).max(0.0), rect.height()),
                );
                painter.rect_filled(segment, 2.0, bucket_color(bucket, dark));
                x += width;
            }
        }
        ui.horizontal_wrapped(|ui| {
            for bucket in Bucket::ALL {
                let seconds = tally[bucket.index()];
                if seconds <= 0.0 {
                    continue;
                }
                let (swatch, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                ui.painter()
                    .rect_filled(swatch, 2.0, bucket_color(bucket, dark));
                ui.weak(format!("{} {}", bucket.title(), signal::clock(seconds)));
                ui.add_space(6.0);
            }
            if total <= 0.0 {
                ui.weak("time in zones appears here");
            }
        });
    }

    fn plot(&self, ui: &mut egui::Ui, snap: &Snapshot, smoothed: &[[f64; 2]]) {
        let visuals = ui.visuals().clone();
        let dark = visuals.dark_mode;
        let max_hr = f64::from(self.max_hr);
        let t_end = snap.samples.last().map_or(0.0, |s| s.t).max(snap.elapsed);
        let (x_min, x_max) = match self.window.seconds() {
            Some(span) => {
                let start = (t_end - span).max(0.0);
                (start, start + span)
            }
            None => (0.0, t_end.max(60.0) * 1.02),
        };
        let raw_max = snap
            .samples
            .iter()
            .filter_map(|s| s.bpm)
            .map(f64::from)
            .fold(0.0, f64::max);
        let y_min = 40.0;
        let y_max = (max_hr * 1.05).max(raw_max + 5.0);

        let raw_color = visuals.weak_text_color().gamma_multiply(0.7);
        let smooth_color = visuals.strong_text_color();
        let stored_color = if dark {
            Color32::from_rgb(0x39, 0x87, 0xe5)
        } else {
            Color32::from_rgb(0x2a, 0x78, 0xd6)
        };
        let label_color = visuals.weak_text_color();
        let runs = signal::runs(&snap.samples, 5.0);
        let stored = snap.stored.as_ref().map(|stored| {
            let step = f64::from(stored.sample_second.max(1));
            stored
                .heart_rates
                .iter()
                .enumerate()
                .filter_map(|(i, bpm)| {
                    #[allow(clippy::cast_precision_loss)]
                    let t = i as f64 * step;
                    bpm.map(|bpm| [t, f64::from(bpm)])
                })
                .collect::<Vec<_>>()
        });

        Plot::new("heart-rate")
            .legend(Legend::default().position(Corner::LeftTop))
            .allow_drag(false)
            .allow_zoom(false)
            .allow_scroll(false)
            .allow_boxed_zoom(false)
            .allow_double_click_reset(false)
            .y_axis_label("bpm")
            .x_axis_formatter(|mark, _| signal::clock(mark.value))
            .x_grid_spacer(|input| time_grid(&input))
            .label_formatter(|pos| match pos {
                HoverPosition::NearDataPoint {
                    plot_name,
                    position,
                    ..
                } if !plot_name.is_empty() => Some(format!(
                    "{plot_name}\n{}  {:.0} bpm",
                    signal::clock(position.x),
                    position.y
                )),
                HoverPosition::NearDataPoint { position, .. }
                | HoverPosition::Elsewhere { position } => Some(format!(
                    "{}  {:.0} bpm",
                    signal::clock(position.x),
                    position.y
                )),
            })
            .show(ui, |plot_ui| {
                plot_ui.set_plot_bounds(PlotBounds::from_min_max([x_min, y_min], [x_max, y_max]));
                zone_bands(
                    plot_ui,
                    [x_min, x_max],
                    [y_min, y_max],
                    max_hr,
                    dark,
                    label_color,
                );
                for run in runs {
                    plot_ui.line(Line::new("raw", run).color(raw_color).width(1.0));
                }
                plot_ui.line(
                    Line::new("smoothed", smoothed.to_vec())
                        .color(smooth_color)
                        .width(2.0),
                );
                if let Some(stored) = stored {
                    plot_ui.line(
                        Line::new("ring's record", stored)
                            .color(stored_color)
                            .width(1.5)
                            .style(LineStyle::dashed_dense()),
                    );
                }
            });
    }
}

/// Shades the plot with one band per zone and names each at its right edge.
fn zone_bands(
    plot_ui: &mut egui_plot::PlotUi<'_>,
    [x_min, x_max]: [f64; 2],
    [y_min, y_max]: [f64; 2],
    max_hr: f64,
    dark: bool,
    label_color: Color32,
) {
    for (i, zone) in ZONES.iter().enumerate() {
        let lo = signal::zone_floor(zone, max_hr);
        let hi = ZONES
            .get(i + 1)
            .map_or(y_max, |next| signal::zone_floor(next, max_hr));
        if hi <= y_min || lo >= y_max {
            continue;
        }
        let (lo, hi) = (lo.max(y_min), hi.min(y_max));
        let fill =
            bucket_color(Bucket::Zone(i), dark).gamma_multiply(if dark { 0.22 } else { 0.14 });
        plot_ui.polygon(
            Polygon::new("", vec![[x_min, lo], [x_max, lo], [x_max, hi], [x_min, hi]])
                .fill_color(fill)
                .stroke(Stroke::NONE)
                .allow_hover(false),
        );
        plot_ui.text(
            Text::new(
                "",
                PlotPoint::new(x_max - (x_max - x_min) * 0.005, f64::midpoint(lo, hi)),
                RichText::new(format!("{} {}", zone.short, zone.name))
                    .small()
                    .color(label_color),
            )
            .anchor(Align2::RIGHT_CENTER)
            .allow_hover(false),
        );
    }
}

/// One big figure with a caption, and a colour chip when the figure stands for a zone.
fn tile(ui: &mut egui::Ui, big: &str, caption: &str, chip: Option<Color32>) {
    ui.allocate_ui_with_layout(vec2(150.0, 64.0), Layout::top_down(Align::Min), |ui| {
        ui.horizontal(|ui| {
            if let Some(color) = chip {
                let (rect, _) = ui.allocate_exact_size(vec2(12.0, 28.0), Sense::hover());
                ui.painter().rect_filled(rect, 3.0, color);
            }
            ui.label(RichText::new(big).size(30.0).strong());
        });
        ui.weak(caption);
    });
    ui.add_space(18.0);
}

/// Grid marks on the time axis at round seconds and minutes: three levels, the finest
/// no denser than the plot asks for.
fn time_grid(input: &egui_plot::GridInput) -> Vec<egui_plot::GridMark> {
    const STEPS: [f64; 7] = [1.0, 5.0, 15.0, 60.0, 300.0, 900.0, 3600.0];
    let first = STEPS
        .iter()
        .position(|step| *step >= input.base_step_size)
        .unwrap_or(STEPS.len() - 1);
    let (lo, hi) = input.bounds;
    let mut marks = Vec::new();
    for (level, step) in STEPS.iter().enumerate().skip(first).take(3) {
        let coarser = STEPS.get(level + 1).copied();
        let mut value = (lo / step).floor() * step;
        while value <= hi {
            // A value the coarser level also marks is left to it, so it is drawn once.
            let covered = coarser.is_some_and(|c| (value / c - (value / c).round()).abs() < 1e-9);
            if value >= lo && !covered {
                marks.push(egui_plot::GridMark {
                    value,
                    step_size: *step,
                });
            }
            value += step;
        }
    }
    marks
}

/// The colour a bucket is drawn in: rest and the first zone cool and quiet, then the
/// status ramp from good to critical.
fn bucket_color(bucket: Bucket, dark: bool) -> Color32 {
    match bucket {
        Bucket::Rest => {
            if dark {
                Color32::from_rgb(0x8a, 0x90, 0x98)
            } else {
                Color32::from_rgb(0x9a, 0xa0, 0xa8)
            }
        }
        Bucket::Zone(0) => Color32::from_rgb(0x6b, 0x7f, 0x99),
        Bucket::Zone(1) => Color32::from_rgb(0x0c, 0xa3, 0x0c),
        Bucket::Zone(2) => Color32::from_rgb(0xfa, 0xb2, 0x19),
        Bucket::Zone(3) => Color32::from_rgb(0xec, 0x83, 0x5a),
        Bucket::Zone(_) => Color32::from_rgb(0xd0, 0x3b, 0x3b),
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let ctx = &ctx;
        let snap = self.snapshot();
        let busy = snap.phase.is_busy();
        self.handle_close(ctx, busy);
        self.handle_snapshot(ctx);
        if busy {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        let smoothed = signal::smooth(&snap.samples, &self.smoothing);
        self.drive_audio(smoothed.last().map(|p| p[1]));

        egui::Panel::top("status").show(ui, |ui| {
            ui.add_space(4.0);
            self.top_bar(ui, &snap);
            ui.add_space(4.0);
        });
        if self.show_log {
            egui::Panel::bottom("log").resizable(true).show(ui, |ui| {
                ui.add_space(2.0);
                for line in &snap.log {
                    ui.monospace(line);
                }
                if snap.log.is_empty() {
                    ui.weak("nothing yet");
                }
            });
        }
        egui::Panel::left("settings")
            .default_size(230.0)
            .show(ui, |ui| self.sidebar(ui));
        egui::CentralPanel::default_margins().show(ui, |ui| {
            ui.add_space(6.0);
            self.tiles(ui, &snap, &smoothed);
            self.zone_bar(ui, &smoothed);
            ui.add_space(6.0);
            self.plot(ui, &snap, &smoothed);
        });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.stop();
        self.send(Command::Quit);
    }
}
