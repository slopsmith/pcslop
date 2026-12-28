//! What a voice's samples go through: pitch, the low-pass filter and the
//! head-related transfer function (HRTF) of the 3D voices.

use crate::{FRAME, Stereo};
use snapshot::Snap;

/// Reads a voice's samples at any speed, with a cubic curve through the four around each output.
#[derive(Snap, Default)]
pub struct Resampler {
    line: [Stereo; 4],
    at: f32,
    primed: bool,
}

impl Resampler {
    /// Fills `out` at `step` input samples for each output, from `fetch`, which appends that many samples.
    pub fn run(&mut self, step: f32, input: &mut Vec<Stereo>, fetch: impl FnOnce(&mut Vec<Stereo>, usize), out: &mut [Stereo; FRAME]) {
        let next = self.at + step * FRAME as f32;
        let used = next as usize;
        input.clear();
        if self.primed { input.extend(self.line) } else { input.push([0.0; 2]) }
        let len = used + 4;
        let missing = len - input.len();
        fetch(input, missing);
        input.resize(len, [0.0; 2]);
        self.primed = true;
        for (i, out) in out.iter_mut().enumerate() {
            let at = self.at + step * i as f32;
            let index = (at as usize).min(used);
            let [a, b, c, d]: [Stereo; 4] = input[index..index + 4].try_into().unwrap();
            let t = at - index as f32;
            *out = std::array::from_fn(|ch| cubic([a[ch], b[ch], c[ch], d[ch]], t));
        }
        self.line = input[used..].try_into().unwrap();
        self.at = next - used as f32;
    }
}

/// The Catmull-Rom curve from `b` to `c`.
fn cubic([a, b, c, d]: [f32; 4], t: f32) -> f32 {
    b + 0.5 * t * (c - a + t * (2.0 * a - 5.0 * b + 4.0 * c - d + t * (3.0 * (b - c) + d - a)))
}

/// Chamberlin's state variable filter, of which only the low-pass output is used.
#[derive(Snap, Default, Clone, Copy)]
pub struct LowPass {
    low: f32,
    band: f32,
}

impl LowPass {
    /// `cutoff` is 1 when all passes. `damping` of 1 has no resonance; a lower one has
    /// more, and as DLS level 2 asks, the level falls by half of what the peak rises.
    pub fn run(&mut self, cutoff: f32, damping: f32, sample: f32) -> f32 {
        let high = sample * damping.sqrt() - self.low - damping * self.band;
        self.band += cutoff * high;
        self.low += cutoff * self.band;
        self.low.clamp(-1.0, 1.0)
    }
}

pub const TAPS: usize = 31;
/// Samples that sound takes from one ear to the other at most.
const MOST_DELAY: usize = 42;
const HISTORY: usize = TAPS + MOST_DELAY;
/// Samples after which the filter moves towards its target again.
const STEP: usize = 8;
/// How far it moves then: 1% for each sample.
const SMOOTH: f32 = 0.0773;

/// A pair of impulse responses, and how much later the left ear hears the sound.
#[derive(Snap, Clone, Copy)]
pub struct Response {
    pub taps: [[f32; TAPS]; 2],
    pub delay: f32,
}

impl Default for Response {
    fn default() -> Self {
        Response { taps: [[0.0; TAPS]; 2], delay: 0.0 }
    }
}

/// The HRTF filter of a voice. Its smoothing and its gain follow xemu's
/// hw/xbox/mcpx/apu/vp/hrtf.h (Matt Borgerson, LGPL-2.0-or-later).
#[derive(Snap)]
pub struct Hrtf {
    now: Response,
    target: Response,
    history: [[f32; HISTORY]; 2],
}

impl Default for Hrtf {
    fn default() -> Self {
        Hrtf { now: Response::default(), target: Response::default(), history: [[0.0; HISTORY]; 2] }
    }
}

impl Hrtf {
    /// Starts a new sound, right at the target.
    pub fn restart(&mut self) {
        self.now = self.target;
        self.history = [[0.0; HISTORY]; 2];
    }

    pub fn aim(&mut self, response: &Response) {
        self.target = *response;
        self.target.delay = response.delay.clamp(-(MOST_DELAY as f32), MOST_DELAY as f32);
        for taps in &mut self.target.taps {
            let gain: f32 = taps.iter().map(|t| t.abs()).sum();
            if gain != 0.0 {
                taps.iter_mut().for_each(|t| *t /= gain);
            }
        }
    }

    fn approach(&mut self) {
        let step = |now: &mut f32, target: f32| *now += SMOOTH * (target - *now);
        for (now, target) in self.now.taps.iter_mut().flatten().zip(self.target.taps.iter().flatten()) {
            step(now, *target);
        }
        step(&mut self.now.delay, self.target.delay);
    }

    pub fn run(&mut self, samples: &mut [Stereo; FRAME]) {
        let lines: [[f32; HISTORY + FRAME]; 2] = std::array::from_fn(|ch| {
            std::array::from_fn(|i| if i < HISTORY { self.history[ch][i] } else { samples[i - HISTORY][ch] })
        });
        for start in (0..FRAME).step_by(STEP) {
            self.approach();
            for (ch, line) in lines.iter().enumerate() {
                let delay = if ch == 0 { self.now.delay } else { -self.now.delay }.max(0.0);
                let whole = (delay as usize).min(MOST_DELAY);
                let part = delay - whole as f32;
                let first = HISTORY + start + 1 - TAPS - whole;
                let late = &line[first..][..STEP + TAPS - 1];
                let later = &line[first - 1..][..STEP + TAPS - 1];
                let heard: [f32; STEP + TAPS - 1] = std::array::from_fn(|i| late[i] + (later[i] - late[i]) * part);
                let mut sums = [0.0; STEP];
                for (k, tap) in self.now.taps[ch].iter().enumerate() {
                    for (sum, heard) in sums.iter_mut().zip(&heard[TAPS - 1 - k..]) {
                        *sum += tap * heard;
                    }
                }
                for (sample, sum) in samples[start..].iter_mut().zip(sums) {
                    sample[ch] = sum;
                }
            }
        }
        for (history, line) in self.history.iter_mut().zip(&lines) {
            history.copy_from_slice(&line[FRAME..]);
        }
    }
}
