use std::sync::{Arc, Mutex};

use super::*;
use crate::reg::*;

struct Ram(Vec<u8>);

impl DmaMemory for Ram {
    fn read_phys(&mut self, addr: u32, buf: &mut [u8]) {
        buf.copy_from_slice(&self.0[addr as usize..][..buf.len()]);
    }
    fn write_phys(&mut self, addr: u32, buf: &[u8]) {
        self.0[addr as usize..][..buf.len()].copy_from_slice(buf);
    }
}

#[derive(Clone, Default)]
struct Heard(Arc<Mutex<Vec<[i16; 2]>>>);

impl AudioOut for Heard {
    fn queued(&self) -> usize {
        480
    }
    fn latency(&self, _rate: u32) -> usize {
        480
    }
    fn push(&mut self, _rate: u32, frames: &[[i16; 2]]) {
        self.0.lock().unwrap().extend(frames);
    }
}

const TABLE: u32 = 0x10000;
const SAMPLES: u32 = 0x20000;
const MS: u64 = 1_000_000;

struct Rig {
    chip: Emu10k1,
    ram: Ram,
    heard: Heard,
    now: u64,
}

impl Rig {
    /// A card that plays, with the first 16 pages of sample memory at `SAMPLES`, last page first.
    fn new() -> Rig {
        let heard = Heard::default();
        let mut r = Rig { chip: Emu10k1::new(Box::new(heard.clone())), ram: Ram(vec![0; 0x40000]), heard, now: 0 };
        for page in 0..16u32 {
            let entry = (SAMPLES + (15 - page) * 0x1000) << 1 | page;
            r.ram.write_phys(TABLE + page * 4, &entry.to_le_bytes());
        }
        r.set(PTB, 0, TABLE);
        r.chip.write(0x14, 4, hcfg::AUDIOENABLE);
        r.codec(0x02, 0);
        r.codec(0x18, 0x0808);
        r.run(1);
        r
    }

    fn codec(&mut self, r: u32, v: u32) {
        self.chip.write(0x1e, 1, r);
        self.chip.write(0x1c, 2, v);
    }

    fn set(&mut self, r: usize, voice: u32, v: u32) {
        self.chip.write(0, 4, (r as u32) << 16 | voice);
        self.chip.write(4, 4, v);
    }

    fn get(&mut self, r: usize, voice: u32) -> u32 {
        self.chip.write(0, 4, (r as u32) << 16 | voice);
        self.chip.read(4, 4, self.now)
    }

    fn put_sample(&mut self, at: u32, v: i16) {
        let addr = SAMPLES + (15 - ((at * 2) >> 12)) * 0x1000 + ((at * 2) & 0xfff);
        self.ram.write_phys(addr, &v.to_le_bytes());
    }

    /// Starts a voice over `start..end` at full volume, sending to bus `left` only.
    fn play(&mut self, voice: u32, start: u32, end: u32, pitch: u32, left: u32) {
        self.set(CPF, voice, 0);
        self.set(FXRT, voice, left << 16 | 0xfed0_0000);
        self.set(PSST, voice, start);
        self.set(DSL, voice, end);
        self.set(CCCA, voice, start);
        self.set(VTFT, voice, 0xffff_ffff);
        self.set(CVCF, voice, 0xffff_ffff);
        self.set(PTRX, voice, pitch << 16 | 0xff00);
        self.set(CPF, voice, pitch << 16);
    }

    fn run(&mut self, ms: u64) {
        for _ in 0..ms {
            self.now += MS;
            self.chip.run(self.now, &mut self.ram);
        }
    }

    fn channel(&self, c: usize) -> Vec<i16> {
        self.heard.0.lock().unwrap().iter().map(|f| f[c]).collect()
    }
}

/// How often a signal crosses zero upwards.
fn cycles(signal: &[i16]) -> usize {
    signal.windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count()
}

fn sine(r: &mut Rig, frames: u32, cycles: u32) {
    for n in 0..frames {
        let v = (n as f32 * cycles as f32 / frames as f32 * std::f32::consts::TAU).sin() * 32000.0;
        r.put_sample(n, v as i16);
    }
}

#[test]
fn a_looping_voice_plays_its_samples_at_its_pitch_through_the_page_table() {
    for (pitch, hz) in [(0x4000, 1000), (0x2000, 500), (0x8000, 2000), (15053, 919)] {
        let mut r = Rig::new();
        sine(&mut r, 4800, 100);
        r.play(0, 0, 4800, pitch, 0);
        r.run(1000);
        let left = r.channel(0);
        let n = cycles(&left);
        assert!(n.abs_diff(hz) <= 3, "pitch {pitch:#x}: {n} Hz");
        let peak = left.iter().copied().max().unwrap();
        assert!((7900..8050).contains(&peak), "a quarter of full scale: {peak}");
        assert!(r.channel(1).iter().all(|&v| v == 0));
    }
}

#[test]
fn a_tone_without_harmonics_stays_clean_when_resampled() {
    let mut r = Rig::new();
    sine(&mut r, 4410, 100);
    r.play(0, 0, 4410, 15053, 0);
    r.run(1100);
    let s: Vec<f64> = r.channel(0)[4800..52800].iter().map(|&v| v as f64).collect();
    let step = std::f64::consts::TAU * (100.0 / 4410.0) * 15053.0 / 16384.0;
    let part = |f: fn(f64) -> f64| s.iter().enumerate().map(|(i, v)| v * f(i as f64 * step)).sum::<f64>() * 2.0 / s.len() as f64;
    let (a, b) = (part(f64::sin), part(f64::cos));
    let rest = s.iter().enumerate().map(|(i, v)| (v - a * (i as f64 * step).sin() - b * (i as f64 * step).cos()).powi(2)).sum::<f64>() / s.len() as f64;
    let noise = 10.0 * (rest / ((a * a + b * b) / 2.0)).log10();
    assert!(noise < -60.0, "{noise} dB");
}

#[test]
fn a_stereo_pair_plays_interleaved_frames() {
    let mut r = Rig::new();
    for n in 0..480 {
        r.put_sample(2 * n, 16000);
        r.put_sample(2 * n + 1, -8000);
    }
    r.play(2, 0, 480, 0x4000, 0);
    r.play(3, 0, 480, 0, 1);
    r.set(CPF, 3, 0x8000);
    r.set(CPF, 2, 0x4000_8000);
    r.run(20);
    let last = *r.heard.0.lock().unwrap().last().unwrap();
    assert!((last[0] - 3984).abs() < 8 && (last[1] + 1992).abs() < 8, "{last:?}");
    assert_eq!(r.get(CCCA, 3), r.get(CCCA, 2));
}

#[test]
fn eight_bit_samples_are_unsigned() {
    let mut r = Rig::new();
    for n in 0..240 {
        r.put_sample(n, 0xc0c0u16 as i16);
    }
    r.play(0, 0, 480, 0x4000, 0);
    r.set(CCCA, 0, CCCA_8BIT);
    r.run(20);
    let v = *r.channel(0).last().unwrap();
    assert!((v - 4080).abs() < 8, "{v}");
}

#[test]
fn the_position_runs_64_frames_ahead_of_what_is_heard() {
    let mut r = Rig::new();
    r.put_sample(100, 32000);
    r.play(0, 0, 10000, 0x4000, 0);
    let before = r.channel(0).len();
    r.set(CCR, 0, 0);
    r.run(4);
    let heard = r.channel(0)[before..].iter().position(|&v| v > 1000).unwrap() as i32;
    assert!((heard - 164).abs() <= 4, "{heard}");
    let played = r.channel(0).len() - before;
    assert_eq!(r.get(CCCA, 0) as usize, played);
}

#[test]
fn an_invalidated_cache_is_filled_with_what_lies_before_the_position() {
    let mut r = Rig::new();
    r.put_sample(10, 32000);
    r.play(0, 0, 10000, 0x4000, 0);
    r.set(CCCA, 0, 64);
    r.set(CCR, 0, 64 << 25);
    let before = r.channel(0).len();
    r.run(4);
    let heard = r.channel(0)[before..].iter().position(|&v| v > 1000).unwrap();
    assert!((6..=14).contains(&heard), "{heard}");
}

#[test]
fn a_silent_voice_interrupts_at_each_loop_until_acknowledged() {
    let mut r = Rig::new();
    r.play(40, 100, 580, 0x4000, 0);
    r.set(VTFT, 40, 0);
    r.set(CVCF, 40, 0);
    r.run(20);
    assert!(!r.chip.irq(), "not enabled");
    r.set(CLIEH, 0, 1 << 8);
    r.run(11);
    assert!(r.chip.irq());
    let pending = r.chip.read(8, 4, 0);
    assert_eq!(pending & 0x7f, 0x40 | 40);
    assert_eq!(r.get(CLIPH, 0), 1 << 8);
    r.set(CLIPH, 0, 1 << 8);
    r.chip.write(8, 4, pending);
    assert!(!r.chip.irq());
    r.run(11);
    assert!(r.chip.irq(), "the next loop");
}

#[test]
fn a_voice_told_to_stop_at_its_loop_end_does() {
    let mut r = Rig::new();
    r.play(0, 0, 100, 0x4000, 0);
    r.set(SOLEL, 0, 1);
    r.run(10);
    let at = r.get(CCCA, 0);
    r.run(10);
    assert_eq!(r.get(CCCA, 0), at);
    assert_eq!(r.get(CPF, 0) >> 16, 0);
}

#[test]
fn the_envelope_engine_plays_a_note_and_releases_it() {
    let mut r = Rig::new();
    sine(&mut r, 4800, 100);
    r.play(0, 0, 4800, 0, 0);
    for (reg, v) in [(VTFT, 0xffff), (CVCF, 0xffff), (IP, 0xe000), (IFATN, 0xff00), (ENVVOL, 0x8000), (ATKHLDV, 0x7f7f), (DCYSUSV, 0x7fff)] {
        r.set(reg, 0, v);
    }
    r.run(100);
    let loud = r.channel(0)[2400..].iter().copied().max().unwrap();
    assert!(loud > 7800, "{loud}");
    r.set(DCYSUSV, 0, 0x80ff);
    r.run(100);
    assert_eq!(r.get(CVCF, 0) >> 16, 0);
}

#[test]
fn a_low_filter_cutoff_takes_out_high_tones() {
    let mut r = Rig::new();
    sine(&mut r, 4800, 1000);
    r.play(0, 0, 4800, 0x4000, 0);
    r.set(VTFT, 0, 0xffff_4000);
    r.run(100);
    let peak = r.channel(0)[2400..].iter().copied().max().unwrap();
    assert!(peak < 100, "10 kHz through a filter at 350 Hz: {peak}");
}

#[test]
fn the_interval_timer_interrupts_at_its_rate() {
    let mut r = Rig::new();
    r.chip.write(0x1a, 2, 480);
    r.chip.write(0x0c, 4, INTE_TIMER);
    let mut ticks = 0;
    for _ in 0..100 {
        r.run(1);
        ticks += r.chip.irq() as u32;
        r.chip.write(8, 4, ipr::INTERVALTIMER);
    }
    assert!((9..=11).contains(&ticks), "{ticks} in 100 ms");
    assert_eq!(r.chip.read(0x1a, 2, 0), 480);
}

#[test]
fn the_sample_counter_follows_the_clock() {
    let mut r = Rig::new();
    let a = r.chip.read(0x10, 4, 10 * MS) >> 6;
    let b = r.chip.read(0x10, 4, 20 * MS) >> 6;
    assert_eq!(b - a, 480);
}

#[test]
fn recording_fills_its_ring_and_marks_both_halves() {
    let mut r = Rig::new();
    r.set(ADCBA, 0, 0x5000);
    r.set(ADCCR, 0, 0x18);
    r.chip.write(0x0c, 4, 0x40);
    r.ram.0[0x5000..0x5200].fill(0xaa);
    r.set(ADCBS, 0, 1);
    r.run(1);
    assert_eq!((r.chip.irq(), r.chip.read(8, 4, 0) & ipr::ADC), (true, 0x4000), "192 bytes are half");
    r.run(1);
    assert_eq!(r.chip.read(8, 4, 0) & ipr::ADC, 0xc000);
    assert!(r.ram.0[0x5000..0x5180].iter().all(|&b| b == 0));
    assert_eq!(r.ram.0[0x5180], 0xaa);
    assert!(r.get(ADCIDX, 0) < 384);
}

#[test]
fn a_recording_interrupt_finds_the_index_at_its_mark() {
    let mut r = Rig::new();
    r.set(ADCCR, 0, 0x19);
    r.set(ADCBS, 0, 21);
    let mut marks = Vec::new();
    for _ in 0..400 {
        r.run(1);
        let mark = r.chip.read(8, 4, 0) & ipr::ADC;
        if mark != 0 {
            marks.push((mark, r.get(ADCIDX, 0)));
            r.chip.write(8, 4, mark);
        }
    }
    assert_eq!(marks[..4], [(0x4000, 6144), (0x8000, 0), (0x4000, 6144), (0x8000, 0)]);
    assert!((11..=12).contains(&marks.len()), "34.8 ms each at 44.1 kHz: {}", marks.len());
}

#[test]
fn the_midi_port_acknowledges_commands() {
    let mut r = Rig::new();
    assert_eq!(r.chip.read(0x19, 1, 0), 0x80);
    r.chip.write(0x19, 1, 0xff);
    assert_eq!(r.chip.read(0x19, 1, 0), 0);
    assert_eq!(r.chip.read(0x18, 1, 0), 0xfe);
    assert_eq!(r.chip.read(0x19, 1, 0), 0x80);
}

#[test]
fn the_pointer_register_takes_its_halves_apart() {
    let mut r = Rig::new();
    r.chip.write(2, 2, IP as u32);
    for v in 0..4 {
        r.chip.write(0, 2, v);
        r.chip.write(4, 4, 0x1000 + v);
    }
    assert_eq!(r.get(IP, 3), 0x1003);
}

#[test]
fn a_loaded_card_plays_on_where_the_saved_one_was() {
    let mut r = Rig::new();
    sine(&mut r, 4800, 100);
    r.play(0, 0, 4800, 0x4000, 0);
    r.run(50);
    let mut w = snapshot::Writer::new();
    w.put(&r.chip);
    let heard = Heard::default();
    let mut other = Emu10k1::new(Box::new(heard.clone()));
    let mut s = snapshot::Reader::new(&w.buf);
    s.get(&mut other).unwrap();
    assert!(s.is_empty());
    let at = r.heard.0.lock().unwrap().len();
    let resumed = std::mem::replace(&mut r.chip, other);
    let resumed_at = r.now;
    r.run(10);
    let after = heard.0.lock().unwrap().clone();
    r.chip = resumed;
    r.now = resumed_at;
    r.run(9);
    let straight = r.heard.0.lock().unwrap()[at..].to_vec();
    assert_eq!(after[..400], straight[..400]);
}

#[test]
fn an_idle_card_rests_until_a_voice_or_the_dsp_has_something_to_do() {
    let mut r = Rig::new();
    sine(&mut r, 4800, 100);
    r.run(1100);
    assert!(r.chip.describe().contains("resting"));
    r.play(0, 0, 4800, 0x4000, 0);
    r.run(50);
    assert!(!r.chip.describe().contains("resting"));
    assert!(r.channel(0).iter().any(|&v| v > 7000));
    r.set(PTRX, 0, 0);
    r.set(VTFT, 0, 0xffff);
    r.set(CVCF, 0, 0xffff);
    r.set(CPF, 0, 0);
    r.run(1100);
    assert!(r.chip.describe().contains("resting"));
}

#[test]
fn an_echo_from_the_far_end_of_the_delay_memory_is_waited_for() {
    const BUS: u32 = 0x00;
    const ZERO: u32 = 0x40;
    const LEFT: u32 = 0x20;
    let mut r = Rig::new();
    r.ram.0.resize(0x100000, 0);
    r.set(TCB, 0, 0x80000);
    r.set(TCBS, 0, 4);
    for (n, (to, from)) in [(0x280, BUS), (LEFT, 0x281)].into_iter().enumerate() {
        r.set(0x400 + 2 * n, 0, ZERO << 10 | ZERO);
        r.set(0x401 + 2 * n, 0, 6 << 20 | to << 10 | from);
    }
    r.set(0x380, 0, 1 << 21);
    r.set(0x381, 0, 1 << 20 | 120_000);
    sine(&mut r, 4800, 100);
    r.play(0, 0, 4800, 0x4000, 0);
    r.run(50);
    r.set(PTRX, 0, 0);
    r.set(VTFT, 0, 0xffff);
    r.set(CVCF, 0, 0xffff);
    r.set(CPF, 0, 0);
    let before = r.channel(0).len();
    r.run(2600);
    assert!(r.channel(0)[before + 110_000..].iter().any(|&v| v > 7000));
    r.run(3000);
    assert!(r.chip.describe().contains("resting"));
}
