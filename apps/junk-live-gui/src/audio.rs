//! Hearing the heart rate: a noise bed shaped by the smoothed bpm, and an optional thump
//! on every beat.
//!
//! The UI decides every frame what the sound should be doing ([`Control`]) from the
//! smoothed heart rate and the settings; the audio callback only reads that and renders
//! it, gliding the cutoff and the gain between frames so the knobs never click. Two ways of
//! hearing the heart rate are offered: a band-pass filter whose centre frequency follows
//! the bpm, so the noise's pitch is the heart rate, and a plain gain that rises with the
//! bpm above a target, so quiet is the reward for calming down.

use std::f32::consts::PI;
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context as _, anyhow};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample, StreamConfig};

/// The colour of the noise before any shaping.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Noise {
    /// Flat spectrum: hiss.
    White,
    /// Integrated white noise, falling 6 dB per octave: a rumble.
    Brown,
}

/// How the heart rate shapes the noise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// A band-pass filter whose centre frequency is [`Control::cutoff_hz`].
    Filter,
    /// A gain of [`Control::gain`], no filter.
    Volume,
}

/// What the sound should be doing right now. The UI writes it, the callback reads it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Control {
    /// Master volume, `0..=1`.
    pub volume: f32,
    /// How the heart rate shapes the noise.
    pub mode: Mode,
    /// The colour of the noise.
    pub noise: Noise,
    /// [`Mode::Filter`]: the band-pass centre, in hertz.
    pub cutoff_hz: f32,
    /// [`Mode::Filter`]: how narrow the band is, `0..=1`; higher is more whistle-like.
    pub resonance: f32,
    /// [`Mode::Volume`]: the gain the heart rate asks for, `0..=1`.
    pub gain: f32,
    /// The thump rate in beats per second, or `None` for no thump.
    pub beat_hz: Option<f32>,
}

impl Default for Control {
    fn default() -> Self {
        Control {
            volume: 0.5,
            mode: Mode::Filter,
            noise: Noise::White,
            cutoff_hz: 220.0,
            resonance: 0.7,
            gain: 0.0,
            beat_hz: None,
        }
    }
}

/// An open output stream rendering a [`Control`]. Dropping it stops the sound.
pub struct Audio {
    /// Kept alive for the sound to go on; nothing reads it.
    _stream: cpal::Stream,
    /// Where the UI writes and the callback reads.
    control: Arc<Mutex<Control>>,
    /// What the device was opened as, for the UI to show.
    description: String,
}

impl Audio {
    /// Opens the default output device and starts rendering `control`.
    ///
    /// # Errors
    ///
    /// If there is no output device, its format is unsupported, or the stream cannot be
    /// built or started.
    pub fn start(control: Control) -> anyhow::Result<Audio> {
        let host = cpal::default_host();
        let device = host
            .default_output_device()
            .ok_or_else(|| anyhow!("no audio output device"))?;
        let supported = device
            .default_output_config()
            .context("no default output format")?;
        let description = format!(
            "{} ch, {} Hz, {:?}",
            supported.channels(),
            supported.sample_rate(),
            supported.sample_format()
        );
        let config: StreamConfig = supported.into();
        let shared = Arc::new(Mutex::new(control));
        let stream = match supported.sample_format() {
            SampleFormat::F32 => build::<f32>(&device, &config, &shared),
            SampleFormat::I16 => build::<i16>(&device, &config, &shared),
            SampleFormat::U16 => build::<u16>(&device, &config, &shared),
            SampleFormat::I32 => build::<i32>(&device, &config, &shared),
            SampleFormat::F64 => build::<f64>(&device, &config, &shared),
            other => return Err(anyhow!("unsupported sample format {other:?}")),
        }?;
        stream.play().context("cannot start the audio stream")?;
        Ok(Audio {
            _stream: stream,
            control: shared,
            description,
        })
    }

    /// Replaces what the sound should be doing.
    pub fn set(&self, control: Control) {
        *self.control.lock().unwrap_or_else(PoisonError::into_inner) = control;
    }

    /// The device format the stream was opened with.
    #[must_use]
    pub fn description(&self) -> &str {
        &self.description
    }
}

/// Builds the output stream for sample type `T`.
fn build<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    control: &Arc<Mutex<Control>>,
) -> anyhow::Result<cpal::Stream>
where
    T: SizedSample + FromSample<f32>,
{
    #[allow(clippy::cast_precision_loss)]
    let sample_rate = config.sample_rate as f32;
    let channels = usize::from(config.channels);
    let mut synth = Synth::new(sample_rate);
    let control = Arc::clone(control);
    let stream = device
        .build_output_stream(
            *config,
            move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
                // A contended lock keeps the last control rather than block the callback.
                if let Ok(latest) = control.try_lock() {
                    synth.target = *latest;
                }
                for frame in data.chunks_mut(channels) {
                    let value = T::from_sample(synth.next());
                    for sample in frame.iter_mut() {
                        *sample = value;
                    }
                }
            },
            |err| eprintln!("audio: {err}"),
            None,
        )
        .context("cannot build the audio stream")?;
    Ok(stream)
}

/// The renderer's state, owned by the callback.
struct Synth {
    /// Samples per second.
    sample_rate: f32,
    /// What the UI last asked for.
    target: Control,
    /// The xorshift state of the noise.
    rng: u64,
    /// The brown-noise integrator.
    brown: f32,
    /// The state-variable filter's low-pass and band-pass states.
    low: f32,
    band: f32,
    /// The cutoff and the overall gain as they glide toward the target.
    cutoff: f32,
    level: f32,
    /// The thump: where in the beat we are, in seconds, and its decaying envelope.
    beat_clock: f32,
    thump: f32,
    thump_phase: f32,
}

impl Synth {
    /// How fast the cutoff and the level glide: a one-pole with this time constant.
    const GLIDE_SECONDS: f32 = 0.08;
    /// The thump's pitch and how fast it dies away.
    const THUMP_HZ: f32 = 55.0;
    const THUMP_DECAY_SECONDS: f32 = 0.12;

    fn new(sample_rate: f32) -> Synth {
        let target = Control::default();
        Synth {
            sample_rate,
            target,
            rng: 0x9e37_79b9_7f4a_7c15,
            brown: 0.0,
            low: 0.0,
            band: 0.0,
            cutoff: target.cutoff_hz,
            level: 0.0,
            beat_clock: 0.0,
            thump: 0.0,
            thump_phase: 0.0,
        }
    }

    /// A uniform sample in `-1..1`.
    fn white(&mut self) -> f32 {
        // xorshift64*: cheap and good enough for noise.
        self.rng ^= self.rng >> 12;
        self.rng ^= self.rng << 25;
        self.rng ^= self.rng >> 27;
        let bits = self.rng.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 40;
        #[allow(clippy::cast_precision_loss)]
        let unit = bits as f32 / 16_777_216.0;
        unit * 2.0 - 1.0
    }

    /// The next output sample, in `-1..1`.
    fn next(&mut self) -> f32 {
        let glide = 1.0 - (-1.0 / (Self::GLIDE_SECONDS * self.sample_rate)).exp();
        let white = self.white();
        // Leaky integration; the scale brings brown roughly back to white's loudness.
        self.brown = (self.brown + 0.02 * white) / 1.02;
        let source = match self.target.noise {
            Noise::White => white,
            Noise::Brown => self.brown * 3.5,
        };

        let (wanted_level, shaped) = match self.target.mode {
            Mode::Filter => {
                let wanted = self.target.cutoff_hz.clamp(30.0, self.sample_rate / 8.0);
                self.cutoff += glide * (wanted - self.cutoff);
                // Chamberlin state-variable filter, band-pass output.
                let f = 2.0 * (PI * self.cutoff / self.sample_rate).sin();
                let damping = (1.0 - self.target.resonance.clamp(0.0, 1.0)).mul_add(1.4, 0.1);
                self.low += f * self.band;
                let high = source - self.low - damping * self.band;
                self.band += f * high;
                // A narrow band is quiet; lift it so the knob changes timbre, not loudness.
                let lift = (1.0 / damping).sqrt();
                (self.target.volume, (self.band * lift).clamp(-1.0, 1.0))
            }
            Mode::Volume => (
                self.target.volume * self.target.gain.clamp(0.0, 1.0),
                source,
            ),
        };
        self.level += glide * (wanted_level.clamp(0.0, 1.0) - self.level);

        let mut out = shaped * self.level * 0.5;
        if let Some(beat_hz) = self.target.beat_hz.filter(|hz| *hz > 0.0) {
            self.beat_clock += 1.0 / self.sample_rate;
            if self.beat_clock >= 1.0 / beat_hz {
                self.beat_clock = 0.0;
                self.thump = 1.0;
                self.thump_phase = 0.0;
            }
            if self.thump > 0.001 {
                self.thump_phase += 2.0 * PI * Self::THUMP_HZ / self.sample_rate;
                self.thump *= (-1.0 / (Self::THUMP_DECAY_SECONDS * self.sample_rate)).exp();
                out += self.thump_phase.sin() * self.thump * self.target.volume * 0.6;
            }
        } else {
            self.beat_clock = 0.0;
            self.thump = 0.0;
        }
        out.clamp(-1.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Opens the machine's output device for a moment. Ignored because a build machine may
    /// have none; run it with `cargo test -- --ignored` where there is one.
    #[test]
    #[ignore = "needs an audio output device"]
    fn the_default_output_device_opens_and_plays() {
        let audio = Audio::start(Control::default()).expect("an output device");
        assert_ne!(audio.description(), "");
        audio.set(Control {
            volume: 0.1,
            ..Control::default()
        });
        std::thread::sleep(std::time::Duration::from_millis(300));
    }

    #[test]
    fn white_noise_stays_in_range_and_is_not_constant() {
        let mut synth = Synth::new(48_000.0);
        let samples: Vec<f32> = (0..10_000).map(|_| synth.white()).collect();
        assert!(samples.iter().all(|s| (-1.0..1.0).contains(s)));
        let mean = samples.iter().sum::<f32>() / 10_000.0;
        assert!(mean.abs() < 0.05, "mean {mean}");
    }

    #[test]
    fn filter_output_is_bounded_at_every_cutoff_and_resonance() {
        for cutoff in [30.0, 110.0, 440.0, 2000.0, 6000.0] {
            for resonance in [0.0, 0.5, 1.0] {
                let mut synth = Synth::new(48_000.0);
                synth.target = Control {
                    volume: 1.0,
                    cutoff_hz: cutoff,
                    resonance,
                    beat_hz: Some(1.2),
                    ..Control::default()
                };
                for _ in 0..48_000 {
                    let value = synth.next();
                    assert!(
                        value.is_finite() && value.abs() <= 1.0,
                        "{cutoff} Hz: {value}"
                    );
                }
            }
        }
    }

    #[test]
    fn volume_mode_is_silent_at_zero_gain() {
        let mut synth = Synth::new(48_000.0);
        synth.target = Control {
            mode: Mode::Volume,
            gain: 0.0,
            ..Control::default()
        };
        let loud = (0..4_800).map(|_| synth.next().abs()).fold(0.0, f32::max);
        assert!(loud < 1e-3, "{loud}");
    }
}
