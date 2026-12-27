//! A voice's envelopes and LFOs.
//!
//! The timing follows 86Box's snd_emu8k.c (Miran Grca, Fred N. van Kempen,
//! TheCollector1995 and the 86Box team; GPL-2.0-or-later), which models the
//! engine's predecessor, and the comments in Linux's emu10k1.h.

use snapshot::Snap;

/// Samples that a delay register counts down.
pub fn delay_samples(v: u32) -> u32 {
    if v & 0x8000 != 0 { 0 } else { (0x8000 - (v & 0x7fff)) * 32 }
}

/// Milliseconds that an attack from nothing to the peak takes; none for time 0, which never ends.
fn attack_ms(time: u32) -> Option<f32> {
    match time {
        0 => None,
        1..32 => Some(11878.0 / time as f32),
        _ => Some(360.0 * (-(time as f32 - 32.0) / 16.0).exp2()),
    }
}

/// Milliseconds of a decay over the envelope's whole range.
fn decay_ms(time: u32) -> Option<f32> {
    match time {
        0 => None,
        1..32 => Some(45120.0 / time as f32),
        _ => Some(1443.0 * (-(time as f32 - 32.0) / 15.8).exp2()),
    }
}

/// How much of its range an envelope covers in `samples`.
fn step(ms: Option<f32>, samples: u32) -> f32 {
    ms.map_or(0.0, |ms| samples as f32 / (ms * 48.0))
}

#[derive(Snap, Clone, Copy, PartialEq, Eq, Debug, Default)]
enum Phase {
    #[default]
    Idle,
    Delay,
    Attack,
    Hold,
    Decay,
}

/// One envelope, from 0 for nothing to 1 for its peak.
#[derive(Snap, Clone, Default)]
pub struct Envelope {
    phase: Phase,
    left: u32,
    /// Linear during the attack, in decibels or octaves after it.
    level: f32,
}

/// An envelope's registers.
pub struct Shape {
    pub delay: u32,
    pub attack_hold: u32,
    pub decay_sustain: u32,
    /// Samples of hold time for each step of its register.
    pub hold_unit: u32,
    /// Where the level that the attack reached lies on the decay's scale.
    pub after_attack: fn(f32) -> f32,
}

impl Envelope {
    pub fn trigger(&mut self, shape: &Shape) {
        if shape.attack_hold & 0x8000 == 0 {
            *self = Envelope { phase: Phase::Delay, left: delay_samples(shape.delay), level: 0.0 };
        }
    }

    pub fn release(&mut self, shape: &Shape) {
        if self.phase == Phase::Attack {
            self.level = (shape.after_attack)(self.level);
        }
        self.phase = Phase::Decay;
    }

    /// The level after `samples` more, and whether it still is the attack's linear one.
    pub fn advance(&mut self, shape: &Shape, samples: u32) -> (f32, bool) {
        match self.phase {
            Phase::Idle => {}
            Phase::Delay => match self.left.checked_sub(samples) {
                Some(left) if left > 0 => self.left = left,
                _ => self.phase = Phase::Attack,
            },
            Phase::Attack => {
                self.level += step(attack_ms(shape.attack_hold & 0x7f), samples);
                if self.level >= 1.0 {
                    self.level = 1.0;
                    self.left = (0x7f - (shape.attack_hold >> 8 & 0x7f)) * shape.hold_unit;
                    self.phase = Phase::Hold;
                    return (1.0, false);
                }
            }
            Phase::Hold => match self.left.checked_sub(samples) {
                Some(left) if left > 0 => self.left = left,
                _ => self.phase = Phase::Decay,
            },
            Phase::Decay => {
                let sustain = (shape.decay_sustain >> 8 & 0x7f) as f32 / 127.0;
                let by = step(decay_ms(shape.decay_sustain & 0x7f), samples);
                self.level += (sustain - self.level).clamp(-by, by);
            }
        }
        (self.level, matches!(self.phase, Phase::Delay | Phase::Attack))
    }
}

/// A triangle from -1 to 1 that starts at 0 after its delay.
#[derive(Snap, Clone, Default)]
pub struct Lfo {
    left: u32,
    phase: f32,
}

impl Lfo {
    pub fn trigger(&mut self, delay: u32) {
        *self = Lfo { left: delay_samples(delay), phase: 0.0 };
    }

    pub fn advance(&mut self, frequency: u32, samples: u32) -> f32 {
        if self.left > 0 {
            self.left = self.left.saturating_sub(samples);
            return 0.0;
        }
        let hz = 0.01 + 0.042 * frequency as f32;
        self.phase = (self.phase + hz * samples as f32 / 48000.0).fract();
        let p = (self.phase + 0.25).fract();
        1.0 - (4.0 * p - 2.0).abs()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(delay: u32, attack_hold: u32, decay_sustain: u32) -> Shape {
        Shape { delay, attack_hold, decay_sustain, hold_unit: 4096, after_attack: |v| v }
    }

    #[test]
    fn an_envelope_waits_attacks_holds_and_decays_to_its_sustain_level() {
        let s = shape(0x7ffe, 0x7e7f, 0x4060);
        let mut e = Envelope::default();
        e.trigger(&s);
        assert_eq!(e.advance(&s, 32).0, 0.0, "delay");
        let mut to_peak = 32;
        while e.advance(&s, 16).0 < 1.0 {
            to_peak += 16;
        }
        assert!((200..500).contains(&to_peak), "an attack of 5.9 ms, not {to_peak} samples");
        assert_eq!(e.advance(&s, 4000).0, 1.0, "hold");
        e.advance(&s, 100);
        let decaying = e.advance(&s, 100).0;
        assert!(decaying < 1.0 && decaying > 0.9, "{decaying}");
        for _ in 0..1000 {
            e.advance(&s, 100);
        }
        assert_eq!(e.advance(&s, 100).0, 64.0 / 127.0);
    }

    #[test]
    fn a_release_falls_from_where_the_attack_got_to() {
        let s = shape(0x8000, 0x7f20, 0x7f7f);
        let mut e = Envelope::default();
        e.trigger(&s);
        for _ in 0..100 {
            e.advance(&s, 100);
        }
        let s = shape(0x8000, 0x7f20, 0x807f);
        let before = e.advance(&s, 1).0;
        assert!(before > 0.4 && before < 0.8, "{before}");
        e.release(&s);
        for _ in 0..100 {
            e.advance(&s, 100);
        }
        assert_eq!(e.advance(&s, 1).0, 0.0);
    }

    #[test]
    fn an_lfo_swings_both_ways_at_its_frequency() {
        let mut l = Lfo::default();
        l.trigger(0x8000);
        let swing: Vec<f32> = (0..4800).map(|_| l.advance(119, 16)).collect();
        let rises = swing.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
        assert!((7..=9).contains(&rises), "5 Hz for 1.6 s: {rises}");
        assert!(swing.iter().any(|&v| v > 0.95) && swing.iter().any(|&v| v < -0.95));
    }
}
