//! `junk-live-gui`: a desktop proof of concept over the junk stack. It starts a workout on a
//! Colmi ring, plots the heart rate it streams, smooths it, says which training zone it is
//! in, and can turn it into sound: a noise whose pitch, or loudness, follows the pulse.
//!
//! It is a shell like `junk live` is: the session is [`junk_app::live`], the link is
//! `junk-ble`, and nothing here knows a frame or a byte. `--demo` runs it on synthesized
//! samples with no ring.
#![warn(missing_docs)]

mod app;
mod audio;
mod signal;
mod state;
mod worker;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::anyhow;
use clap::Parser;
use eframe::egui;
use junk_ble::{BleConfig, DEFAULT_SCAN_TIMEOUT};

/// Live heart rate from a Colmi ring, smoothed, zoned, plotted and heard.
#[derive(Parser, Debug)]
#[command(name = "junk-live-gui", version)]
struct Cli {
    /// The ring: a substring of its name (case aside) or its exact id. Without it, the one
    /// ring found.
    #[arg(long)]
    device: Option<String>,
    /// How long to scan for it, in seconds.
    #[arg(long, default_value_t = DEFAULT_SCAN_TIMEOUT.as_secs())]
    timeout: u64,
    /// The ATT MTU to assume when the platform does not report the negotiated one.
    #[arg(long)]
    mtu: Option<u16>,
    /// The sport type, as the app numbers them.
    #[arg(long, default_value_t = 7)]
    sport: u8,
    /// How many minutes a workout may run before it is stopped anyway.
    #[arg(long, default_value_t = 120)]
    minutes: u64,
    /// The maximum heart rate the zones are cut from.
    #[arg(long, default_value_t = 190)]
    max_hr: u8,
    /// Run on synthesized samples: no Bluetooth, no ring.
    #[arg(long)]
    demo: bool,
    /// Start the workout as soon as the window opens.
    #[arg(long)]
    autostart: bool,
    /// Save a PNG of the window to this path after `--snapshot-after` seconds.
    #[arg(long)]
    snapshot: Option<std::path::PathBuf>,
    /// How many seconds after opening the snapshot is taken.
    #[arg(long, default_value_t = 30)]
    snapshot_after: u64,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let defaults = BleConfig::default();
    let options = worker::Options {
        ble: BleConfig {
            assumed_mtu: cli.mtu.unwrap_or(defaults.assumed_mtu),
            scan_timeout: Duration::from_secs(cli.timeout),
        },
        demo: cli.demo,
    };
    let settings = app::Settings {
        device: cli.device,
        sport: cli.sport,
        max_minutes: cli.minutes,
        max_hr: cli.max_hr,
        demo: cli.demo,
        autostart: cli.autostart,
        snapshot: cli
            .snapshot
            .map(|path| (path, Duration::from_secs(cli.snapshot_after))),
    };
    let native = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("junk live")
            .with_inner_size([1120.0, 720.0])
            .with_min_inner_size([820.0, 540.0]),
        ..eframe::NativeOptions::default()
    };
    eframe::run_native(
        "junk live",
        native,
        Box::new(move |cc| {
            let shared = Arc::new(Mutex::new(state::Shared::default()));
            let worker = worker::spawn(Arc::clone(&shared), cc.egui_ctx.clone(), options);
            Ok(Box::new(app::App::new(shared, worker, settings)))
        }),
    )
    .map_err(|err| anyhow!("{err}"))
}
