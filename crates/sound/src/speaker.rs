//! The PC speaker: a timer channel switched on and off by port 0x61. The
//! emulator reports each change of what drives the speaker with the time it
//! happened, and the player turns that into sound a little later. Every sample
//! is the average of the line over its length, so tones do not alias and
//! speech played by pulse width comes out as speech.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Rate of the timer's clock. All times here are in its ticks.
pub const TICK_HZ: u64 = 1_193_182;

const VOLUME: f32 = 0.2;
/// The speaker's cone returns to rest, so a level that stays makes one click.
const DC_DECAY: f32 = 0.995;
/// How far playback may drift from the emulator's clock before it jumps.
const MAX_LAG_SECONDS: f64 = 0.15;
const MAX_DRIFT: f64 = 0.005;
/// Changes kept for a player that does not take them.
const MAX_CHANGES: usize = 1 << 15;

/// What drives the speaker.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Line {
    Held(bool),
    /// The output of an 8254 counter in `mode` that began to count down from `period` at tick `start`.
    Counter {
        mode: u8,
        period: u64,
        start: u64,
    },
}

impl Line {
    /// For how many of the `t` ticks since the counter's start its output was high.
    fn high_since_start(mode: u8, period: f64, t: f64) -> f64 {
        let t = t.max(0.0);
        let cycles = (t / period).floor();
        let rest = t - cycles * period;
        match mode {
            0 | 1 => (t - period).max(0.0),
            2 => cycles * (period - 1.0) + rest.min(period - 1.0),
            3 => {
                let high = (period / 2.0).ceil();
                cycles * high + rest.min(high)
            }
            _ => t,
        }
    }

    fn high_ticks(self, from: f64, to: f64) -> f64 {
        match self {
            Line::Held(high) => f64::from(high as u8) * (to - from),
            Line::Counter { mode, period, start } => {
                let at = |t: f64| Self::high_since_start(mode, period as f64, t - start as f64);
                at(to) - at(from)
            }
        }
    }

    /// When and as what `next`, written at `now`, takes over from this line. A
    /// square wave finishes its half cycle first, so sweeps do not crackle.
    fn hand_over(self, next: Line, now: f64) -> (f64, Line) {
        let (Line::Counter { mode: 3, period, start }, Line::Counter { mode: 3, period: new, .. }) = (self, next) else {
            return (now, next);
        };
        let begun = start as f64 + ((now - start as f64).max(0.0) / period as f64).floor() * period as f64;
        let low_from = begun + period.div_ceil(2) as f64;
        if now < low_from {
            let start = (low_from as u64).saturating_sub(new.div_ceil(2));
            (low_from, Line::Counter { mode: 3, period: new, start })
        } else {
            let end = begun + period as f64;
            (end, Line::Counter { mode: 3, period: new, start: end as u64 })
        }
    }
}

struct Shared {
    changes: Mutex<Vec<(u64, Line)>>,
    epoch: Instant,
    /// The emulator's clock minus the time since `epoch`, in nanoseconds.
    offset_ns: AtomicI64,
    muted: AtomicBool,
}

/// The emulator's end of the speaker.
#[derive(Clone)]
pub struct Speaker(Arc<Shared>);

/// The player's end of the speaker.
pub struct SpeakerPlayer {
    shared: Arc<Shared>,
    latency: f64,
    incoming: Vec<(u64, Line)>,
    changes: VecDeque<(u64, Line)>,
    line: Line,
    next: Option<(f64, Line)>,
    pos: Option<f64>,
    step: f64,
    level: f32,
    out: f32,
}

/// A speaker that sounds `latency_ms` after the emulator drives it.
pub fn speaker(latency_ms: u32) -> (Speaker, SpeakerPlayer) {
    let shared = Arc::new(Shared {
        changes: Mutex::new(Vec::with_capacity(1024)),
        epoch: Instant::now(),
        offset_ns: AtomicI64::new(0),
        muted: AtomicBool::new(false),
    });
    let player = SpeakerPlayer {
        shared: shared.clone(),
        latency: latency_ms as f64 / 1000.0 * TICK_HZ as f64,
        incoming: Vec::with_capacity(1024),
        changes: VecDeque::with_capacity(1024),
        line: Line::Held(false),
        next: None,
        pos: None,
        step: 0.0,
        level: 0.0,
        out: 0.0,
    };
    (Speaker(shared), player)
}

impl Speaker {
    /// `line` drives the speaker from tick `at`, which is `now_ns` on the emulator's clock.
    pub fn drive(&self, at: u64, now_ns: u64, line: Line) {
        let since_epoch = self.0.epoch.elapsed().as_nanos() as i64;
        self.0.offset_ns.store(now_ns as i64 - since_epoch, Ordering::Release);
        let mut changes = self.0.changes.lock().unwrap();
        if changes.len() == MAX_CHANGES {
            changes.clear();
        }
        changes.push((at, line));
    }

    /// Silences the speaker while the emulator is paused, since its clock runs on.
    pub fn mute(&self, muted: bool) {
        self.0.muted.store(muted, Ordering::Relaxed);
    }
}

impl SpeakerPlayer {
    /// Takes in the changes so far. Call it before each block of samples at `rate` Hz.
    pub fn begin(&mut self, rate: f64) {
        let ns = self.shared.epoch.elapsed().as_nanos() as i64 + self.shared.offset_ns.load(Ordering::Acquire);
        self.begin_at(ns as f64 * TICK_HZ as f64 / 1e9, rate);
    }

    fn begin_at(&mut self, now: f64, rate: f64) {
        // The emulator holds the lock only to add a change, so the next block gets them.
        if let Ok(mut c) = self.shared.changes.try_lock() {
            std::mem::swap(&mut *c, &mut self.incoming);
        }
        self.changes.extend(self.incoming.drain(..));
        let target = now - self.latency;
        let second = TICK_HZ as f64;
        let idle = self.changes.is_empty() && self.next.is_none() && matches!(self.line, Line::Held(_));
        let lag = self.pos.map_or(f64::MAX, |p| target - p);
        if idle || lag.abs() > MAX_LAG_SECONDS * second {
            self.pos = Some(target);
        }
        let drift = if idle { 0.0 } else { (lag / second).clamp(-MAX_DRIFT, MAX_DRIFT) };
        self.step = second / rate * (1.0 + drift);
    }

    /// The next sample, from -1 to 1.
    pub fn sample(&mut self) -> f32 {
        let Some(from) = self.pos else { return 0.0 };
        let to = from + self.step;
        let (mut at, mut high) = (from, 0.0);
        loop {
            if let Some((_, line)) = self.next.filter(|n| n.0 <= at) {
                self.line = line;
                self.next = None;
            } else if let Some(&(t, line)) = self.changes.front().filter(|c| c.0 as f64 <= at) {
                self.changes.pop_front();
                self.next = Some(self.line.hand_over(line, t as f64));
            } else if at >= to {
                break;
            } else {
                let changes = [self.next.map(|n| n.0), self.changes.front().map(|c| c.0 as f64)];
                let end = changes.into_iter().flatten().fold(to, f64::min);
                high += self.line.high_ticks(at, end);
                at = end;
            }
        }
        self.pos = Some(to);
        let level = if self.shared.muted.load(Ordering::Relaxed) { 0.0 } else { (high / self.step) as f32 };
        self.out = level - self.level + DC_DECAY * self.out;
        self.level = level;
        if self.out.abs() < 1e-4 {
            self.out = 0.0;
        }
        self.out * VOLUME
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f64 = 48000.0;

    fn play(changes: &[(u64, Line)], seconds: f64) -> Vec<f32> {
        let (speaker, mut player) = speaker(0);
        player.begin_at(0.0, RATE);
        for &(at, line) in changes {
            speaker.drive(at, 0, line);
        }
        let n = (seconds * RATE) as usize;
        let mut out = Vec::new();
        while out.len() < n {
            player.begin_at(out.len() as f64 / RATE * TICK_HZ as f64, RATE);
            out.extend((0..480).map(|_| player.sample()));
        }
        out
    }

    fn rises(samples: &[f32]) -> usize {
        samples.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count()
    }

    fn square(period: u64, start: u64) -> Line {
        Line::Counter { mode: 3, period, start }
    }

    #[test]
    fn square_wave_has_the_frequency_of_its_counter() {
        let s = play(&[(0, square(TICK_HZ / 1000, 0))], 1.0);
        assert!((995..=1005).contains(&rises(&s)), "{}", rises(&s));
    }

    #[test]
    fn tone_stops_when_the_line_is_let_go() {
        let s = play(&[(0, square(1193, 0)), (TICK_HZ / 10, Line::Held(false))], 0.4);
        assert!(s[..4700].iter().any(|v| v.abs() > 0.05));
        assert!(s[9600..].iter().all(|v| *v == 0.0));
    }

    #[test]
    fn held_line_clicks_and_goes_quiet() {
        let s = play(&[(TICK_HZ / 100, Line::Held(true))], 0.3);
        assert!(s.iter().any(|v| *v > 0.1));
        assert!(s[9600..].iter().all(|v| *v == 0.0));
    }

    #[test]
    fn tone_above_hearing_is_silent() {
        let s = play(&[(0, square(20, 0))], 0.3);
        assert!(s[4800..].iter().all(|v| v.abs() < 0.02));
    }

    #[test]
    fn pulse_widths_set_the_level() {
        let pulse = TICK_HZ / 16000;
        let sine = |n: u64| (n as f64 / 16000.0 * 500.0 * std::f64::consts::TAU).sin();
        let changes: Vec<_> = (0..8000)
            .map(|n| (n * pulse, Line::Counter { mode: 0, period: (pulse as f64 * (0.5 + 0.4 * sine(n))) as u64, start: n * pulse }))
            .collect();
        let s = play(&changes, 0.5);
        let smooth: Vec<f32> = s.windows(9).map(|w| w.iter().sum::<f32>() / 9.0).collect();
        assert!((245..=258).contains(&rises(&smooth)), "{}", rises(&smooth));
    }

    #[test]
    fn new_count_waits_for_the_half_cycle_to_end() {
        assert_eq!(square(100, 0).hand_over(square(60, 30), 30.0), (50.0, square(60, 20)));
        assert_eq!(square(100, 0).hand_over(square(60, 270), 270.0), (300.0, square(60, 300)));
    }

    #[test]
    fn muted_speaker_is_silent() {
        let (speaker, mut player) = speaker(0);
        speaker.drive(0, 0, square(1193, 0));
        speaker.mute(true);
        player.begin_at(0.0, RATE);
        assert!((0..4800).all(|_| player.sample() == 0.0));
    }
}
