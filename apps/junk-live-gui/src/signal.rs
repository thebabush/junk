//! What is done to the heart-rate stream before it is shown or heard: gap handling, a
//! despiking median, an exponential smoother, and the zone model.
//!
//! Everything here is pure and recomputed from the raw samples every frame: at one sample
//! a second even an hour of workout is a few thousand points, and recomputing is what lets
//! the smoothing knobs act on the whole plot, not only on what comes next.

use std::collections::VecDeque;

/// One raw sample of the live stream, as the ring sent it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    /// Seconds since the workout was started.
    pub t: f64,
    /// Beats per minute, or `None` where the sensor had no reading.
    pub bpm: Option<u8>,
}

/// The smoothing knobs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Smoothing {
    /// How many of the latest valid samples the median takes; `1` disables it. Even values
    /// are treated as the next odd one.
    pub median: usize,
    /// The time constant of the exponential smoother, in seconds; `0` disables it.
    pub tau: f64,
}

impl Default for Smoothing {
    fn default() -> Self {
        Smoothing {
            median: 5,
            tau: 8.0,
        }
    }
}

/// The smoothed series: `[t, bpm]` for every valid raw sample, in order.
///
/// Both stages are causal: a trailing median over the last `median` valid readings
/// takes the spikes out, then a one-pole smoother with time constant `tau` follows, with
/// its coefficient computed from the actual gap between samples so a dropped second does
/// not make it twitch. Invalid readings are skipped and leave no trace in the output.
#[must_use]
pub fn smooth(samples: &[Sample], knobs: &Smoothing) -> Vec<[f64; 2]> {
    let window = knobs.median.max(1) | 1;
    let mut recent: VecDeque<f64> = VecDeque::with_capacity(window);
    let mut scratch: Vec<f64> = Vec::with_capacity(window);
    let mut out = Vec::with_capacity(samples.len());
    let mut state: Option<(f64, f64)> = None;
    for sample in samples {
        let Some(bpm) = sample.bpm else { continue };
        if recent.len() == window {
            recent.pop_front();
        }
        recent.push_back(f64::from(bpm));
        scratch.clear();
        scratch.extend(recent.iter().copied());
        scratch.sort_by(f64::total_cmp);
        let despiked = scratch[scratch.len() / 2];
        let value = match state {
            Some((last_t, last_y)) if knobs.tau > 0.0 => {
                let dt = (sample.t - last_t).max(0.0);
                let alpha = 1.0 - (-dt / knobs.tau).exp();
                last_y + alpha * (despiked - last_y)
            }
            _ => despiked,
        };
        state = Some((sample.t, value));
        out.push([sample.t, value]);
    }
    out
}

/// The raw series cut into runs the plot can draw as lines: a run ends at an invalid
/// reading or where more than `max_gap` seconds passed between two samples.
#[must_use]
pub fn runs(samples: &[Sample], max_gap: f64) -> Vec<Vec<[f64; 2]>> {
    let mut runs: Vec<Vec<[f64; 2]>> = Vec::new();
    let mut current: Vec<[f64; 2]> = Vec::new();
    for sample in samples {
        match sample.bpm {
            Some(bpm) => {
                if let Some(last) = current.last()
                    && sample.t - last[0] > max_gap
                {
                    runs.push(std::mem::take(&mut current));
                }
                current.push([sample.t, f64::from(bpm)]);
            }
            None => {
                if !current.is_empty() {
                    runs.push(std::mem::take(&mut current));
                }
            }
        }
    }
    if !current.is_empty() {
        runs.push(current);
    }
    runs
}

/// A training zone, as a band of the maximum heart rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Zone {
    /// Its short name.
    pub short: &'static str,
    /// What it is for.
    pub name: &'static str,
    /// Where it starts, in percent of the maximum.
    pub lo: u8,
    /// Where it ends, in percent of the maximum; the last zone has no ceiling.
    pub hi: u8,
}

/// The five zones, bottom to top. Below the first is rest.
pub const ZONES: [Zone; 5] = [
    Zone {
        short: "Z1",
        name: "Recovery",
        lo: 50,
        hi: 60,
    },
    Zone {
        short: "Z2",
        name: "Aerobic",
        lo: 60,
        hi: 70,
    },
    Zone {
        short: "Z3",
        name: "Tempo",
        lo: 70,
        hi: 80,
    },
    Zone {
        short: "Z4",
        name: "Threshold",
        lo: 80,
        hi: 90,
    },
    Zone {
        short: "Z5",
        name: "Max",
        lo: 90,
        hi: 100,
    },
];

/// A bucket of the zone tally: `Rest` below the first zone, else a zone's index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bucket {
    /// Below 50 % of the maximum.
    Rest,
    /// In [`ZONES`]`[index]`.
    Zone(usize),
}

impl Bucket {
    /// Every bucket, bottom to top.
    pub const ALL: [Bucket; 6] = [
        Bucket::Rest,
        Bucket::Zone(0),
        Bucket::Zone(1),
        Bucket::Zone(2),
        Bucket::Zone(3),
        Bucket::Zone(4),
    ];

    /// Its position in [`Bucket::ALL`].
    #[must_use]
    pub const fn index(self) -> usize {
        match self {
            Bucket::Rest => 0,
            Bucket::Zone(index) => index + 1,
        }
    }

    /// Its name for a label: `Z2 Aerobic`, or just `Rest`.
    #[must_use]
    pub fn title(self) -> String {
        match self {
            Bucket::Rest => "Rest".to_owned(),
            Bucket::Zone(index) => format!("{} {}", ZONES[index].short, ZONES[index].name),
        }
    }
}

/// The lower edge of `zone`, in bpm, for `max_hr`.
#[must_use]
pub fn zone_floor(zone: &Zone, max_hr: f64) -> f64 {
    max_hr * f64::from(zone.lo) / 100.0
}

/// The bucket `bpm` falls in for `max_hr`: the highest zone whose floor it reaches.
#[must_use]
pub fn bucket_of(bpm: f64, max_hr: f64) -> Bucket {
    ZONES
        .iter()
        .rposition(|zone| bpm >= zone_floor(zone, max_hr))
        .map_or(Bucket::Rest, Bucket::Zone)
}

/// Seconds spent in each bucket, indexed as [`Bucket::ALL`]: each point of the smoothed
/// series counts for the time until the next one, and the last one for nothing.
#[must_use]
pub fn time_in_buckets(smoothed: &[[f64; 2]], max_hr: f64) -> [f64; 6] {
    let mut tally = [0.0; 6];
    for pair in smoothed.windows(2) {
        let dt = (pair[1][0] - pair[0][0]).max(0.0);
        tally[bucket_of(pair[0][1], max_hr).index()] += dt;
    }
    tally
}

/// `seconds` as `m:ss`, or `h:mm:ss` from an hour on.
#[must_use]
pub fn clock(seconds: f64) -> String {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let whole = seconds.max(0.0).round() as u64;
    let (h, m, s) = (whole / 3600, whole / 60 % 60, whole % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[cfg(test)]
#[allow(clippy::float_cmp, clippy::cast_precision_loss)]
mod tests {
    use super::*;

    fn series(values: &[Option<u8>]) -> Vec<Sample> {
        values
            .iter()
            .enumerate()
            .map(|(i, &bpm)| Sample { t: i as f64, bpm })
            .collect()
    }

    #[test]
    fn median_takes_a_spike_out_and_the_smoother_is_disabled_by_zero_tau() {
        let raw = series(&[Some(70), Some(70), Some(130), Some(70), Some(70)]);
        let knobs = Smoothing {
            median: 3,
            tau: 0.0,
        };
        let out = smooth(&raw, &knobs);
        assert_eq!(out.len(), 5);
        assert!(out.iter().all(|[_, y]| (*y - 70.0).abs() < f64::EPSILON));
    }

    #[test]
    fn disabled_median_passes_values_through() {
        let raw = series(&[Some(60), Some(90)]);
        let knobs = Smoothing {
            median: 1,
            tau: 0.0,
        };
        assert_eq!(smooth(&raw, &knobs), vec![[0.0, 60.0], [1.0, 90.0]]);
    }

    #[test]
    fn smoother_converges_toward_a_step() {
        let mut values = vec![Some(60); 1];
        values.extend(std::iter::repeat_n(Some(100), 60));
        let raw = series(&values);
        let knobs = Smoothing {
            median: 1,
            tau: 5.0,
        };
        let out = smooth(&raw, &knobs);
        // After one time constant the step is about 63 % done; well after it, done.
        let at_tau = out[5][1];
        assert!((at_tau - 60.0 - 40.0 * (1.0 - (-1.0f64).exp())).abs() < 0.5);
        assert!(out.last().unwrap()[1] > 99.9);
        // It never overshoots.
        assert!(out.iter().all(|[_, y]| *y <= 100.0 && *y >= 60.0));
    }

    #[test]
    fn invalid_readings_are_skipped_without_a_trace() {
        let raw = series(&[None, Some(70), None, None, Some(72)]);
        let out = smooth(&raw, &Smoothing::default());
        assert_eq!(out.len(), 2);
        assert_eq!(out[0][0], 1.0);
        assert_eq!(out[1][0], 4.0);
    }

    #[test]
    fn runs_break_on_invalid_readings_and_long_gaps() {
        let mut raw = series(&[Some(70), Some(71), None, Some(72)]);
        raw.push(Sample {
            t: 20.0,
            bpm: Some(73),
        });
        let runs = runs(&raw, 5.0);
        assert_eq!(
            runs,
            vec![
                vec![[0.0, 70.0], [1.0, 71.0]],
                vec![[3.0, 72.0]],
                vec![[20.0, 73.0]],
            ]
        );
    }

    #[test]
    fn buckets_follow_the_zone_floors() {
        let max = 200.0;
        assert_eq!(bucket_of(99.0, max), Bucket::Rest);
        assert_eq!(bucket_of(100.0, max), Bucket::Zone(0));
        assert_eq!(bucket_of(139.0, max), Bucket::Zone(1));
        assert_eq!(bucket_of(140.0, max), Bucket::Zone(2));
        assert_eq!(bucket_of(180.0, max), Bucket::Zone(4));
        assert_eq!(bucket_of(250.0, max), Bucket::Zone(4));
    }

    #[test]
    fn time_in_buckets_sums_to_the_span() {
        let smoothed = vec![[0.0, 90.0], [1.0, 110.0], [3.0, 150.0], [6.0, 150.0]];
        let tally = time_in_buckets(&smoothed, 200.0);
        assert_eq!(tally[Bucket::Rest.index()], 1.0);
        assert_eq!(tally[Bucket::Zone(0).index()], 2.0);
        assert_eq!(tally[Bucket::Zone(2).index()], 3.0);
        assert!((tally.iter().sum::<f64>() - 6.0).abs() < f64::EPSILON);
    }

    #[test]
    fn bucket_titles() {
        assert_eq!(Bucket::Rest.title(), "Rest");
        assert_eq!(Bucket::Zone(1).title(), "Z2 Aerobic");
    }

    #[test]
    fn clock_formats_minutes_and_hours() {
        assert_eq!(clock(0.0), "0:00");
        assert_eq!(clock(65.4), "1:05");
        assert_eq!(clock(3600.0), "1:00:00");
        assert_eq!(clock(-3.0), "0:00");
    }
}
