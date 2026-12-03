//! What the worker knows and the window shows: one structure behind a mutex, written by
//! the session thread as the ring speaks and read by the UI every frame.

use std::collections::VecDeque;
use std::time::Instant;

use junk_ble::Found;
use tokio::sync::oneshot;

use crate::signal::Sample;

/// How many log lines are kept.
const LOG_LINES: usize = 300;

/// Where the session is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Nothing is going on.
    Idle,
    /// Looking for rings.
    Scanning,
    /// Opening the link to the named ring.
    Connecting(String),
    /// Connected; the workout has been asked to start.
    Starting,
    /// The workout runs and samples arrive.
    Streaming,
    /// The stop was asked for; the workout is being stopped.
    Stopping,
    /// The workout is stopped; its stored record is being fetched.
    Fetching,
    /// The session ended as it should.
    Done,
    /// The session ended with this failure.
    Failed(String),
}

impl Phase {
    /// Whether a session is in progress, so that a start must wait and a close must stop
    /// it first.
    #[must_use]
    pub const fn is_busy(&self) -> bool {
        matches!(
            self,
            Phase::Scanning
                | Phase::Connecting(_)
                | Phase::Starting
                | Phase::Streaming
                | Phase::Stopping
                | Phase::Fetching
        )
    }

    /// Whether the stop button does anything now.
    #[must_use]
    pub const fn can_stop(&self) -> bool {
        matches!(self, Phase::Starting | Phase::Streaming)
    }

    /// A few words for the status line.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            Phase::Idle => "idle".to_owned(),
            Phase::Scanning => "scanning".to_owned(),
            Phase::Connecting(name) => format!("connecting to {name}"),
            Phase::Starting => "starting workout".to_owned(),
            Phase::Streaming => "streaming".to_owned(),
            Phase::Stopping => "stopping".to_owned(),
            Phase::Fetching => "fetching the record".to_owned(),
            Phase::Done => "done".to_owned(),
            Phase::Failed(err) => format!("failed: {err}"),
        }
    }
}

/// Today's totals, as the ring volunteers them during a workout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Activity {
    /// Steps so far today.
    pub steps: u32,
    /// Small calories so far today.
    pub cal: u32,
    /// Metres so far today.
    pub distance_m: u32,
}

/// The record the ring stored for the workout, fetched after the stop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stored {
    /// Its summary line, as `junk live` prints it.
    pub summary: String,
    /// Seconds between two of its samples.
    pub sample_second: u8,
    /// Its heart rates, one per interval; `None` where the ring stored a zero.
    pub heart_rates: Vec<Option<u8>>,
}

/// Everything the worker reports.
#[derive(Debug)]
pub struct Shared {
    /// Where the session is.
    pub phase: Phase,
    /// The rings the last scan saw.
    pub found: Vec<Found>,
    /// The ring the session is on, by name.
    pub device: Option<String>,
    /// The ATT MTU the link came up with.
    pub mtu: Option<u16>,
    /// When the workout was asked to start; the samples' zero.
    pub started: Option<Instant>,
    /// When it was asked to stop; the elapsed time freezes there.
    pub stopped: Option<Instant>,
    /// The live samples, in order, one per distinct sequence number.
    pub samples: Vec<Sample>,
    /// The sequence number of the last sample kept, to drop the ring's repeats.
    pub last_seq: Option<u8>,
    /// The charge, as the ring last said.
    pub battery: Option<u8>,
    /// Today's totals, as the ring last said.
    pub activity: Option<Activity>,
    /// The stored record, once fetched.
    pub stored: Option<Stored>,
    /// The last [`LOG_LINES`] things that happened, oldest first.
    pub log: VecDeque<String>,
    /// Pressing this ends the live stream; `None` when none is running.
    pub stop: Option<oneshot::Sender<()>>,
}

impl Default for Shared {
    fn default() -> Self {
        Shared {
            phase: Phase::Idle,
            found: Vec::new(),
            device: None,
            mtu: None,
            started: None,
            stopped: None,
            samples: Vec::new(),
            last_seq: None,
            battery: None,
            activity: None,
            stored: None,
            log: VecDeque::new(),
            stop: None,
        }
    }
}

impl Shared {
    /// Adds a line to the log, dropping the oldest past [`LOG_LINES`].
    pub fn log(&mut self, line: impl Into<String>) {
        if self.log.len() == LOG_LINES {
            self.log.pop_front();
        }
        self.log.push_back(line.into());
    }

    /// Clears what a previous session left, keeping the scan results.
    pub fn reset_session(&mut self) {
        self.mtu = None;
        self.started = None;
        self.stopped = None;
        self.samples.clear();
        self.last_seq = None;
        self.activity = None;
        self.stored = None;
        self.stop = None;
    }

    /// Keeps a live sample unless it repeats the last sequence number.
    pub fn push_sample(&mut self, seq: u8, bpm: Option<u8>) {
        if self.last_seq == Some(seq) {
            return;
        }
        self.last_seq = Some(seq);
        let t = self
            .started
            .map_or(0.0, |started| started.elapsed().as_secs_f64());
        self.samples.push(Sample { t, bpm });
    }

    /// Seconds from the start to the stop, or to now while the workout runs; zero before
    /// a start.
    #[must_use]
    pub fn elapsed(&self) -> f64 {
        let Some(started) = self.started else {
            return 0.0;
        };
        self.stopped
            .map_or_else(
                || started.elapsed(),
                |stopped| stopped.duration_since(started),
            )
            .as_secs_f64()
    }

    /// Marks the workout as stopping, once.
    pub fn mark_stopped(&mut self) {
        if self.stopped.is_none() {
            self.stopped = Some(Instant::now());
        }
    }

    /// Fires the stop, if a stream is running.
    pub fn request_stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
            if self.phase.can_stop() {
                self.phase = Phase::Stopping;
            }
        }
    }
}
