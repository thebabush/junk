//! The session thread: a tokio runtime of its own that scans, connects and runs
//! [`junk_app::live`], writing what happens into the [`Shared`] state and waking the
//! window after every change.
//!
//! The window never touches Bluetooth: it sends a [`Command`] and reads the state. The
//! link is not `Send`, which is why the whole session is run with `block_on` on this one
//! thread rather than spawned.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use eframe::egui;
use junk_app::{Progress, describe_event, describe_req, summary, workout_summary};
use junk_ble::{Adapter, BleConfig, BleLink};
use junk_colmi::Bpm;
use junk_colmi::proto::{Ev, Req, Resp};
use junk_colmi::wire::{Notification, WorkoutAction};
use tokio::sync::{mpsc, oneshot};

use crate::state::{Activity, Phase, Shared, Stored};

/// What the window can ask of the worker.
#[derive(Debug)]
pub enum Command {
    /// Scan for rings and list them.
    Scan,
    /// Scan if needed, connect to the ring and run a workout.
    Start {
        /// The ring's name substring or exact id; without it, the one ring found.
        device: Option<String>,
        /// The sport type, as the app numbers them.
        sport: u8,
        /// How long the workout may run before it is stopped anyway.
        max_seconds: u64,
    },
    /// Stop the thread.
    Quit,
}

/// How the worker finds the ring.
#[derive(Clone, Debug)]
pub struct Options {
    /// The link and scan configuration.
    pub ble: BleConfig,
    /// Run on synthesized samples instead of a ring.
    pub demo: bool,
}

/// The state and the window, as the worker holds them.
#[derive(Clone)]
pub struct Sink {
    shared: Arc<Mutex<Shared>>,
    ctx: egui::Context,
}

impl Sink {
    /// Runs `f` on the state and wakes the window.
    fn with<R>(&self, f: impl FnOnce(&mut Shared) -> R) -> R {
        let result = f(&mut self.shared.lock().unwrap_or_else(PoisonError::into_inner));
        self.ctx.request_repaint();
        result
    }

    fn phase(&self, phase: Phase) {
        self.with(|s| s.phase = phase);
    }

    fn log(&self, line: impl Into<String>) {
        self.with(|s| s.log(line));
    }
}

/// Starts the worker thread; the sender is how the window talks to it.
pub fn spawn(
    shared: Arc<Mutex<Shared>>,
    ctx: egui::Context,
    options: Options,
) -> mpsc::UnboundedSender<Command> {
    let (tx, rx) = mpsc::unbounded_channel();
    let sink = Sink { shared, ctx };
    std::thread::Builder::new()
        .name("junk-live-worker".to_owned())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(err) => {
                    sink.phase(Phase::Failed(format!(
                        "cannot start the async runtime: {err}"
                    )));
                    return;
                }
            };
            runtime.block_on(run(rx, sink, options));
        })
        .expect("the worker thread can be spawned");
    tx
}

/// The worker's loop: one command at a time.
async fn run(mut rx: mpsc::UnboundedReceiver<Command>, sink: Sink, options: Options) {
    let mut adapter: Option<Adapter> = None;
    while let Some(command) = rx.recv().await {
        match command {
            Command::Quit => break,
            Command::Scan if options.demo => {
                sink.log("demo mode: there is no ring to scan for");
            }
            Command::Scan => {
                sink.phase(Phase::Scanning);
                match scan(&mut adapter, &options.ble).await {
                    Ok(found) => {
                        sink.with(|s| {
                            s.log(format!("scan: {} ring(s)", found.len()));
                            s.found = found;
                            s.phase = Phase::Idle;
                        });
                    }
                    Err(err) => sink.phase(Phase::Failed(err.to_string())),
                }
            }
            Command::Start {
                device,
                sport,
                max_seconds,
            } => {
                let (stop_tx, stop_rx) = oneshot::channel();
                sink.with(|s| {
                    s.reset_session();
                    s.stop = Some(stop_tx);
                });
                let until = async move {
                    let _ = stop_rx.await;
                };
                let result = if options.demo {
                    demo(&sink, max_seconds, until).await;
                    Ok(())
                } else {
                    live(
                        &sink,
                        &mut adapter,
                        &options.ble,
                        device,
                        sport,
                        max_seconds,
                        until,
                    )
                    .await
                };
                sink.with(|s| {
                    s.stop = None;
                    s.phase = match result {
                        Ok(()) => Phase::Done,
                        Err(err) => Phase::Failed(format!("{err:#}")),
                    };
                });
            }
        }
    }
}

/// The adapter, opened on first use.
async fn adapter(slot: &mut Option<Adapter>) -> anyhow::Result<Adapter> {
    if let Some(adapter) = slot {
        return Ok(adapter.clone());
    }
    let adapter = junk_ble::adapter()
        .await
        .map_err(|err| anyhow::anyhow!("{err}"))?;
    *slot = Some(adapter.clone());
    Ok(adapter)
}

/// The rings in range.
async fn scan(
    slot: &mut Option<Adapter>,
    config: &BleConfig,
) -> anyhow::Result<Vec<junk_ble::Found>> {
    let adapter = adapter(slot).await?;
    junk_ble::scan(&adapter, &junk_colmi::GATT, config)
        .await
        .map_err(|err| anyhow::anyhow!("{err}"))
}

/// Finds the ring, opens it and runs the live script, reporting into the state.
async fn live(
    sink: &Sink,
    slot: &mut Option<Adapter>,
    config: &BleConfig,
    device: Option<String>,
    sport: u8,
    max_seconds: u64,
    until: impl Future<Output = ()>,
) -> anyhow::Result<()> {
    let known = sink.with(|s| s.found.clone());
    let found = if known.is_empty() {
        sink.phase(Phase::Scanning);
        let found = scan(slot, config).await?;
        sink.with(|s| s.found.clone_from(&found));
        found
    } else {
        known
    };
    let ring =
        junk_ble::choose(found, device.as_deref()).map_err(|err| anyhow::anyhow!("{err}"))?;
    let name = junk_ble::name_of(&ring).to_owned();
    sink.with(|s| {
        s.device = Some(name.clone());
        s.phase = Phase::Connecting(name.clone());
        s.log(format!("connecting to {}", junk_ble::describe(&ring)));
    });
    let adapter = adapter(slot).await?;
    let link = BleLink::open(&adapter, &ring.id, *config)
        .await
        .map_err(|err| anyhow::anyhow!("{err}"))?;

    let observe = |progress: Progress<'_>| sink.with(|s| observe(s, &progress));
    let run = junk_app::live(link, sport, max_seconds, until, observe).await;
    sink.with(|s| {
        if let Some(battery) = run.session.device.battery {
            s.battery = Some(battery.percent.get());
        }
        if let Some(workout) = &run.session.workout {
            s.stored = Some(Stored {
                summary: workout_summary(&workout.record),
                sample_second: workout.descriptor.sample_second,
                heart_rates: workout
                    .heart_rates
                    .iter()
                    .map(|bpm| match bpm {
                        Bpm::Valid(value) => Some(*value),
                        Bpm::Invalid => None,
                    })
                    .collect(),
            });
        }
    });
    run.result
}

/// Folds one step of the live script into the state.
fn observe(s: &mut Shared, progress: &Progress<'_>) {
    match progress {
        Progress::Connected { mtu, .. } => {
            s.mtu = Some(*mtu);
            s.log(format!("connected, mtu {mtu}"));
        }
        Progress::Asking(Req::WorkoutCtl {
            action: WorkoutAction::Start,
            ..
        }) => {
            s.started = Some(Instant::now());
            s.phase = Phase::Starting;
        }
        Progress::Asking(Req::WorkoutCtl {
            action: WorkoutAction::Stop,
            ..
        }) => s.mark_stopped(),
        Progress::Asking(_) => {}
        Progress::Answered { req, resp } => {
            s.log(format!("{}: {}", describe_req(req), summary(resp)));
            match (req, resp) {
                (
                    Req::WorkoutCtl {
                        action: WorkoutAction::Start,
                        ..
                    },
                    Resp::WorkoutCtl { .. },
                ) => s.phase = Phase::Streaming,
                (
                    Req::WorkoutCtl {
                        action: WorkoutAction::Stop,
                        ..
                    },
                    _,
                ) => s.phase = Phase::Fetching,
                _ => {}
            }
        }
        Progress::Failed { req, err } => s.log(format!("{}: {err}", describe_req(req))),
        Progress::Event(Ev::Workout { seq, bpm, .. }) => {
            let bpm = match bpm {
                Bpm::Valid(value) => Some(*value),
                Bpm::Invalid => None,
            };
            s.push_sample(*seq, bpm);
        }
        Progress::Event(ev) => {
            match ev {
                Ev::Battery(battery) => s.battery = Some(battery.percent.get()),
                Ev::Notification(Notification::Battery(percent)) => s.battery = Some(percent.get()),
                Ev::Notification(Notification::LiveActivity {
                    steps,
                    cal,
                    distance_m,
                }) => {
                    s.activity = Some(Activity {
                        steps: *steps,
                        cal: *cal,
                        distance_m: *distance_m,
                    });
                }
                _ => {}
            }
            s.log(describe_event(ev));
        }
        Progress::LinkError(err) => s.log(format!("link error: {err}")),
        Progress::WorkoutStoreTimeout => {
            s.log("no 'workout stored' notification in time; fetching anyway");
        }
        Progress::Interrupted => {
            s.phase = Phase::Stopping;
            s.log("stopping");
        }
        Progress::Disconnected => s.log("disconnected"),
    }
}

/// A made-up ring: a heart rate that wanders, with noise, spikes and dropouts, one sample
/// a second, so the window and the sound can be tried with nothing on the finger.
async fn demo(sink: &Sink, max_seconds: u64, until: impl Future<Output = ()>) {
    sink.with(|s| {
        s.device = Some("demo ring".to_owned());
        s.mtu = Some(247);
        s.battery = Some(94);
        s.started = Some(Instant::now());
        s.phase = Phase::Streaming;
        s.log("demo: synthesizing samples");
    });
    let mut rng = 0x1234_5678_9abc_def0_u64;
    let mut next = move || {
        rng ^= rng >> 12;
        rng ^= rng << 25;
        rng ^= rng >> 27;
        #[allow(clippy::cast_precision_loss)]
        let unit = (rng.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 11) as f64 / (1u64 << 53) as f64;
        unit
    };
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    let deadline = tokio::time::sleep(Duration::from_secs(max_seconds));
    tokio::pin!(deadline);
    tokio::pin!(until);
    let mut seq: u8 = 0;
    let mut tick: u32 = 0;
    let mut steps: u32 = 1400;
    let mut heart_rates = Vec::new();
    loop {
        tokio::select! {
            _ = ticker.tick() => {}
            () = &mut deadline => break,
            () = &mut until => break,
        }
        tick += 1;
        let t = f64::from(tick);
        // A slow climb from rest up through the zones and back, a breath-rate wobble, and
        // gaussian-ish noise from a sum of uniforms.
        let drift = (t / 150.0)
            .sin()
            .mul_add(45.0, (t / 23.0).sin().mul_add(4.0, 100.0));
        let noise = (0..4).map(|_| next()).sum::<f64>() - 2.0;
        let mut value = noise.mul_add(3.0, drift);
        let roll = next();
        if roll < 0.04 {
            value += 35.0;
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let bpm = if tick <= 4 || (0.04..0.07).contains(&roll) {
            None
        } else {
            Some(value.round().clamp(30.0, 220.0) as u8)
        };
        heart_rates.push(bpm);
        steps += u32::from(next() < 0.6);
        sink.with(|s| {
            s.push_sample(seq, bpm);
            if tick.is_multiple_of(15) {
                s.activity = Some(Activity {
                    steps,
                    cal: steps * 45,
                    distance_m: steps * 7 / 10,
                });
            }
        });
        seq = seq.wrapping_add(1);
    }
    sink.with(|s| {
        s.mark_stopped();
        s.phase = Phase::Fetching;
    });
    tokio::time::sleep(Duration::from_millis(600)).await;
    let valid: Vec<u8> = heart_rates.iter().flatten().copied().collect();
    let summary = if valid.is_empty() {
        "demo record: no readings".to_owned()
    } else {
        format!(
            "demo record: duration {} s, rate avg {}, min {}, max {}",
            heart_rates.len(),
            valid.iter().map(|&v| u32::from(v)).sum::<u32>()
                / u32::try_from(valid.len()).unwrap_or(1),
            valid.iter().min().copied().unwrap_or(0),
            valid.iter().max().copied().unwrap_or(0),
        )
    };
    sink.with(|s| {
        s.stored = Some(Stored {
            summary,
            sample_second: 1,
            heart_rates,
        });
        s.log("demo: stopped");
    });
}
