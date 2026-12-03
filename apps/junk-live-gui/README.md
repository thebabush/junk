# junk-live-gui

A desktop proof of concept over the junk stack: start a workout on a Colmi ring, watch its
heart rate stream in, smoothed and placed in a training zone, and hear it as a noise whose
pitch follows the pulse. It is a toy for playing the "try to calm down" game, not a product.

It is a shell in the sense of `SPEC.md` §4, like `junk live`: the session is
`junk_app::live`, the link is `junk-ble`, and nothing here parses a frame. What it adds is a
window ([egui](https://github.com/emilk/egui) through eframe), a little signal processing, and
an audio stream ([cpal](https://github.com/RustAudio/cpal)).

## Building

This crate is **not** part of the repository's workspace: eframe pulls in a large dependency
tree, and `cargo build --workspace`, the tests and CI must stay light. It is its own
workspace with its own `Cargo.lock` and `target/`. Build it from here:

```sh
cd apps/junk-live-gui
cargo run --release -- --demo          # no ring: synthesized samples, to try the window and the sound
cargo run --release -- --device R10    # a ring: scan, connect, start a workout
```

or from the repository root with `--manifest-path apps/junk-live-gui/Cargo.toml`. It needs
Rust 1.95 (eframe 0.36). On Linux it wants the usual winit and ALSA development packages.

## What it shows

- **Top bar**: scan, pick a ring, the sport type and a time limit, start and stop, where the
  session is, the ring's name, MTU and battery.
- **Tiles**: the instant bpm the ring last sent, the smoothed bpm, the zone it is in, the time
  since the start, and today's totals when the ring volunteers them.
- **Zone bar**: time spent in each zone so far.
- **Plot**: the raw stream as a thin line (gaps where the sensor had no reading), the smoothed
  one bold, the five zones as shaded bands, and after a stop the record the ring stored,
  dashed, so the live stream and the ring's own account can be compared. The window follows
  the last 2, 5 or 15 minutes, or shows everything.
- **Sidebar**: the smoothing knobs, the maximum heart rate the zones are cut from, the audio
  settings, the plot window and the log.

## Smoothing

The ring's stream is one byte a second and noisy: spikes of ten to forty bpm that last a
sample, and zeros while the sensor has not locked on. Two causal stages, both recomputed from
the raw samples every frame so the knobs act on the whole plot:

1. a trailing **median** over the last *n* valid readings (default 5) removes the spikes;
2. a one-pole **exponential** smoother with time constant *tau* (default 8 s), whose
   coefficient is computed from the real gap between samples, follows what is left.

Zeros are skipped and leave no trace. The zones are the usual percentages of a maximum heart
rate: 50–60, 60–70, 70–80, 80–90 and 90–100 %, with "rest" below.

## Sound

Two ways to hear the smoothed bpm, both driven from the window every frame and glided in the
audio callback so nothing clicks:

- **pitch follows bpm**: white or brown noise through a resonant band-pass filter whose
  centre frequency is 110 Hz at the target bpm and climbs one octave every *n* bpm above it
  (default 20). Calm is low, excited is shrill.
- **louder above target**: silence at or below the target, full noise *n* bpm above it.

A thump at the current rate can be added on top. Audio is off until switched on in the
sidebar; the output device is opened then.

## Flags

```
--device <name|id>   the ring; without it, the one ring found
--timeout <secs>     how long to scan (10)
--mtu <n>            the ATT MTU to assume when the platform does not report one
--sport <n>          the sport type, as the app numbers them (7)
--minutes <n>        the time limit of a workout (120); Stop ends it earlier
--max-hr <bpm>       the maximum heart rate the zones are cut from (190)
--demo               synthesized samples, no Bluetooth
--autostart          start as soon as the window opens
--snapshot <png> --snapshot-after <secs>
                     save the window as a PNG some seconds after opening (for the docs)
```

Closing the window while a workout runs stops the workout first and fetches its record, as
Ctrl-C does in `junk live`; the window goes once the ring has answered.

## Not here

No trace recording (`junk live --record` does that), no history, no persistence: the plot is
gone when the window is. The demo bypasses the stack and feeds the window directly; it
exercises the window and the sound, not the driver.
