//! What the emulated sound cards share: how they reach guest memory, the
//! host output they play into, how they pace that output against host time,
//! and the thread that runs their DMA engines.

pub mod speaker;
mod worker;

pub use worker::{Shared, Worker};

/// Guest physical memory as seen by a sound card's DMA engines.
pub trait DmaMemory {
    fn read_phys(&mut self, addr: u32, buf: &mut [u8]);
    fn write_phys(&mut self, addr: u32, buf: &[u8]);
}

/// Where a sound card's output goes: a queue that a player drains in real time.
pub trait AudioOut: Send {
    /// Stereo frames queued ahead of the speaker.
    fn queued(&self) -> usize;
    /// How many frames at `rate` Hz to keep queued. The card fills the queue
    /// this far from guest memory whenever it runs low, and slows down or
    /// speeds up slightly to hold it there.
    fn latency(&self, rate: u32) -> usize;
    fn push(&mut self, rate: u32, frames: &[[i16; 2]]);

    /// The output's state, for debugging.
    fn describe(&self) -> String {
        String::new()
    }
}

/// Plays to nowhere, as if it always had its latency queued.
pub struct NullOut;

impl AudioOut for NullOut {
    fn queued(&self) -> usize {
        480
    }

    fn latency(&self, _rate: u32) -> usize {
        480
    }

    fn push(&mut self, _rate: u32, _frames: &[[i16; 2]]) {}
}

/// A sound card whose DMA engines a [`Worker`] runs.
pub trait Card: Send {
    /// Runs the DMA engines up to host time `now_ns`.
    fn run(&mut self, now_ns: u64, mem: &mut dyn DmaMemory);
    /// Level of the card's interrupt line.
    fn irq(&self) -> bool;
}

/// Drift correction only moves the guest's play position, never the pitch.
const DRIFT_GAIN: f64 = 0.01;
const MAX_DRIFT: f64 = 0.005;

/// Paces an output stream: how many frames to fetch from the guest at each
/// run so that the host queue stays at its latency.
#[derive(Default)]
pub struct Pacer {
    /// Host time output has been paced up to.
    last_ns: Option<u64>,
    /// Fraction of a frame that was due but not yet fetched.
    frac: f64,
}

impl Pacer {
    /// Starts over at the next [`Pacer::due`], as when the stream stopped or
    /// the host clock jumped.
    pub fn restart(&mut self) {
        self.last_ns = None;
    }

    /// How many frames are due at `now_ns`: host time at the sample rate,
    /// nudged to hold the output queue at its latency. A queue that ran low,
    /// as at the start or after the guest fell behind, is topped up at once;
    /// a full one (twice the latency) holds playback.
    pub fn due(&mut self, now_ns: u64, rate: u32, out: &dyn AudioOut) -> usize {
        let target = out.latency(rate).max(1);
        let queued = out.queued();
        let n = match self.last_ns.replace(now_ns) {
            None => {
                self.frac = 0.0;
                0
            }
            Some(last) => {
                let error = (target as f64 - queued as f64) / target as f64;
                let speed = 1.0 + (error * DRIFT_GAIN).clamp(-MAX_DRIFT, MAX_DRIFT);
                let due = self.frac + now_ns.saturating_sub(last) as f64 * rate as f64 / 1e9 * speed;
                self.frac = due.fract();
                due as usize
            }
        };
        if queued + n < target * 3 / 4 { target - queued } else { n.min((2 * target).saturating_sub(queued)) }
    }
}

/// Counts frames of a stream that runs at its rate in host time without a
/// host queue behind it, as a capture stream or one nobody listens to.
#[derive(Default)]
pub struct Clocked {
    since_ns: Option<u64>,
}

impl Clocked {
    pub fn restart(&mut self) {
        self.since_ns = None;
    }

    /// Frames at `rate` Hz that passed since the last call.
    pub fn due(&mut self, now_ns: u64, rate: u32) -> u64 {
        let rate = rate as u64;
        if rate == 0 {
            self.since_ns = None;
            return 0;
        }
        let since = *self.since_ns.get_or_insert(now_ns);
        let frames = now_ns.saturating_sub(since) * rate / 1_000_000_000;
        if frames > 0 {
            self.since_ns = Some(since + frames * 1_000_000_000 / rate);
        }
        frames
    }
}
