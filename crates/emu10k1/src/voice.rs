//! The wavetable voices: each fetches samples through the page table into its
//! cache, resamples, filters and scales them, and sends them to four buses.
//!
//! The filter is the one of 86Box's snd_emu8k.c (Miran Grca, Fred N. van
//! Kempen, TheCollector1995 and the 86Box team; GPL-2.0-or-later). How the
//! cache moves follows the notes in Linux's emu10k1.h.

use std::f32::consts::PI;
use std::sync::LazyLock;

use snapshot::Snap;
use sound::DmaMemory;

use crate::envelope::{Envelope, Lfo, Shape};
use crate::reg::{self, ADDRESS};

/// Frames that the chip renders in one go. Envelopes move once for each.
pub const BLOCK: usize = 16;
pub const BUSES: usize = 16;
pub type Buses = [[f32; BLOCK]; BUSES];

const CACHE: usize = 64;
const UNITY: u32 = 0x4000;
const TAPS: usize = 8;
const PHASES: usize = 1024;

/// Windowed sinc between the fourth and the fifth of eight samples.
static INTERPOLATOR: LazyLock<Box<[[f32; TAPS]]>> = LazyLock::new(|| {
    (0..PHASES)
        .map(|p| {
            let at = p as f32 / PHASES as f32;
            let taps: [f32; TAPS] = std::array::from_fn(|i| {
                let x = i as f32 - 3.0 - at;
                let sinc = if x == 0.0 { 1.0 } else { (PI * x).sin() / (PI * x) };
                sinc * (PI * x / TAPS as f32).cos().powi(2)
            });
            let sum: f32 = taps.iter().sum();
            taps.map(|t| t / sum)
        })
        .collect()
});

/// Coefficients for each resonance and cutoff.
static FILTERS: LazyLock<Box<[[[f32; 3]; 256]]>> = LazyLock::new(|| {
    (0..16)
        .map(|q| {
            std::array::from_fn(|c| {
                let w = (2.0 * PI * 125.0 * 1.016_378_3f32.powi(c as i32) / 48000.0).sin();
                let rest = 1.0 - w;
                let p = w + 0.8 * w * rest;
                let resonance = (1.0 - (-(q as f32) * 24.0 / 90.0).exp2()) * 0.8;
                [p, p + p - 1.0, resonance * (1.0 + 0.5 * rest * (w + 5.6 * rest * rest))]
            })
        })
        .collect()
});

/// Sample memory as the voices see it, through the page table in guest memory.
pub struct SampleMemory<'a> {
    mem: &'a mut dyn DmaMemory,
    table: u32,
    expanded: bool,
    line: u32,
    data: [u8; 64],
}

impl<'a> SampleMemory<'a> {
    pub fn new(mem: &'a mut dyn DmaMemory, table: u32, expanded: bool) -> Self {
        SampleMemory { mem, table: table & !0xfff, expanded, line: u32::MAX, data: [0; 64] }
    }

    fn line(&mut self, addr: u32) -> &[u8; 64] {
        let line = addr & !63;
        if line != self.line {
            let mut entry = [0; 4];
            self.mem.read_phys(self.table.wrapping_add((addr >> 12 & 0x1fff) * 4), &mut entry);
            let entry = u32::from_le_bytes(entry);
            let page = if self.expanded { entry & !0xfff } else { (entry & !0x1fff) >> 1 };
            self.mem.read_phys(page | (line & 0xfff), &mut self.data);
            self.line = line;
        }
        &self.data
    }

    /// The left and right samples of a frame; both are the same in mono.
    fn frame(&mut self, at: u32, eight_bit: bool, stereo: bool) -> [i16; 2] {
        let shift = !eight_bit as u32 + stereo as u32;
        let addr = (at & ADDRESS) << shift;
        let i = (addr & 63) as usize;
        let line = self.line(addr);
        let sample = |n: usize| {
            if eight_bit { i16::from(line[i + n] ^ 0x80) << 8 } else { i16::from_le_bytes([line[i + 2 * n], line[i + 2 * n + 1]]) }
        };
        [sample(0), sample(stereo as usize)]
    }
}

/// What happened to a voice while it ran.
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub struct Passed {
    pub half: bool,
    pub end: bool,
}

#[derive(Snap)]
pub struct Voice {
    /// The registers as written, for all that the voice does not move itself.
    regs: [u32; 32],
    address: u32,
    fraction: u32,
    pitch: u32,
    volume: u32,
    cutoff: u32,
    cache: [i16; CACHE],
    /// The cached frame to play next, the oldest one.
    read: u32,
    /// How many of the newest cached frames still have to be fetched.
    invalid: u32,
    filter: [f32; 5],
    volume_envelope: Envelope,
    modulation: Envelope,
    lfo: [Lfo; 2],
}

impl Default for Voice {
    fn default() -> Self {
        Voice {
            regs: [0; 32],
            address: 0,
            fraction: 0,
            pitch: 0,
            volume: 0,
            cutoff: 0xffff,
            cache: [0; CACHE],
            read: 0,
            invalid: 0,
            filter: [0.0; 5],
            volume_envelope: Envelope::default(),
            modulation: Envelope::default(),
            lfo: Default::default(),
        }
    }
}

impl Voice {
    pub fn read(&self, r: usize) -> u32 {
        match r {
            reg::CPF => self.pitch << 16 | self.regs[r] & (reg::CPF_STEREO | reg::CPF_STOP) | self.fraction,
            reg::CVCF => self.volume << 16 | self.cutoff,
            reg::CCCA => self.regs[r] & !ADDRESS | self.address,
            reg::CCR => self.invalid << 25 | self.read << 16 | self.regs[r] & 0xffff,
            reg::CD0.. => {
                let at = (r - reg::CD0) * 2;
                self.cache[at] as u16 as u32 | (self.cache[at + 1] as u16 as u32) << 16
            }
            _ => self.regs[r],
        }
    }

    pub fn write(&mut self, r: usize, v: u32) {
        if let reg::CD0.. = r {
            self.write_cache(r - reg::CD0, v);
            return;
        }
        let was = std::mem::replace(&mut self.regs[r], v);
        match r {
            reg::CPF => {
                self.pitch = v >> 16;
                self.fraction = v & reg::CPF_FRACTION;
            }
            reg::CVCF => {
                self.volume = v >> 16;
                self.cutoff = v & 0xffff;
            }
            reg::CCCA => self.address = v & ADDRESS,
            reg::CCR => {
                self.invalid = (v >> 25).min(CACHE as u32);
                self.read = v >> 16 & 63;
            }
            reg::Z1 | reg::Z2 => self.filter = [0.0; 5],
            reg::DCYSUSV if v & reg::ENGINE_ON != 0 => {
                if was & reg::ENGINE_ON == 0 {
                    self.volume_envelope.trigger(&self.volume_shape());
                    self.modulation.trigger(&self.modulation_shape());
                    self.lfo[0].trigger(self.regs[reg::LFOVAL1]);
                    self.lfo[1].trigger(self.regs[reg::LFOVAL2]);
                }
                if v & reg::RELEASE != 0 {
                    self.volume_envelope.release(&self.volume_shape());
                }
            }
            reg::ATKHLDV if self.engine_on() => self.volume_envelope.trigger(&self.volume_shape()),
            reg::ATKHLDM if self.engine_on() => self.modulation.trigger(&self.modulation_shape()),
            reg::DCYSUSM if v & reg::RELEASE != 0 => self.modulation.release(&self.modulation_shape()),
            _ => {}
        }
    }

    fn write_cache(&mut self, n: usize, v: u32) {
        if self.eight_bit() {
            for (i, b) in v.to_le_bytes().into_iter().enumerate() {
                self.cache[(n * 4 + i) % CACHE] = i16::from(b ^ 0x80) << 8;
            }
        } else {
            self.cache[n * 2] = v as i16;
            self.cache[n * 2 + 1] = (v >> 16) as i16;
        }
    }

    fn eight_bit(&self) -> bool {
        self.regs[reg::CCCA] & reg::CCCA_8BIT != 0
    }

    pub fn stereo(&self) -> bool {
        self.regs[reg::CPF] & reg::CPF_STEREO != 0
    }

    fn engine_on(&self) -> bool {
        self.regs[reg::DCYSUSV] & reg::ENGINE_ON != 0
    }

    pub fn playing(&self) -> bool {
        self.pitch != 0 && self.regs[reg::CPF] & reg::CPF_STOP == 0
    }

    fn silent(&self) -> bool {
        self.volume == 0 && self.regs[reg::VTFT] >> 16 == 0
    }

    /// Whether running it would change nothing.
    pub fn idle(&self) -> bool {
        !self.engine_on() && self.silent() && self.pitch == 0 && self.regs[reg::PTRX] >> 16 == 0
    }

    fn volume_shape(&self) -> Shape {
        Shape {
            delay: self.regs[reg::ENVVOL],
            attack_hold: self.regs[reg::ATKHLDV],
            decay_sustain: self.regs[reg::DCYSUSV],
            hold_unit: 4096,
            after_attack: |v| (1.0 + 20.0 * v.log10() / 96.0).max(0.0),
        }
    }

    fn modulation_shape(&self) -> Shape {
        Shape {
            delay: self.regs[reg::ENVVAL],
            attack_hold: self.regs[reg::ATKHLDM],
            decay_sustain: self.regs[reg::DCYSUSM],
            hold_unit: 2048,
            after_attack: |v| (1.0 + v).log2(),
        }
    }

    /// Runs the envelope engine for a block and sets the targets from it.
    fn modulate(&mut self) {
        let samples = BLOCK as u32;
        let (volume, linear) = self.volume_envelope.advance(&self.volume_shape(), samples);
        let gain = match (volume, linear) {
            (0.0, _) => 0.0,
            (v, true) => v,
            (v, false) => 10f32.powf((v - 1.0) * 96.0 / 20.0),
        };
        let (level, linear) = self.modulation.advance(&self.modulation_shape(), samples);
        let modulation = if linear { (1.0 + level).log2() } else { level };
        let lfo1 = self.lfo[0].advance(self.regs[reg::TREMFRQ] & 0xff, samples);
        let lfo2 = self.lfo[1].advance(self.regs[reg::FM2FRQ2] & 0xff, samples);
        let amount = |r: usize, shift: u32| (self.regs[r] >> shift) as u8 as i8 as f32 / 128.0;

        let octaves = amount(reg::PEFE, 8) * modulation + amount(reg::FMMOD, 8) * lfo1 + amount(reg::FM2FRQ2, 8) * lfo2;
        let pitch = (self.regs[reg::IP] & 0xffff) as f32;
        let pitch = if pitch == 0.0 { 0.0 } else { ((pitch - 57344.0) / 4096.0 + octaves).exp2() * UNITY as f32 };
        let cutoff = (self.regs[reg::IFATN] & 0xff00) as f32 + (amount(reg::PEFE, 0) * modulation + amount(reg::FMMOD, 0) * lfo1 * 0.5) * 65536.0;
        let decibels = (self.regs[reg::IFATN] & 0xff) as f32 * 0.375 + amount(reg::TREMFRQ, 8) * lfo1 * 12.0;
        let volume = if self.regs[reg::IFATN] & 0xff == 0xff { 0.0 } else { gain * 10f32.powf(-decibels / 20.0) * 65535.0 };

        self.regs[reg::PTRX] = (pitch.min(65535.0) as u32) << 16 | self.regs[reg::PTRX] & 0xffff;
        self.regs[reg::VTFT] = (volume.min(65535.0) as u32) << 16 | cutoff.clamp(0.0, 65535.0) as u32;
    }

    /// Moves on by one frame's pitch and calls `fetch` for each source frame
    /// that comes into the cache, with its slot and address.
    #[inline]
    fn step(&mut self, passed: &mut Passed, mut fetch: impl FnMut(&mut Voice, usize, u32)) {
        let at = self.fraction + self.pitch;
        self.fraction = at & reg::CPF_FRACTION;
        let (start, end) = (self.regs[reg::PSST] & ADDRESS, self.regs[reg::DSL] & ADDRESS);
        let half = start + end.saturating_sub(start) / 2;
        for _ in 0..at >> 14 {
            let (slot, from) = (self.read as usize, self.address);
            fetch(self, slot, from);
            self.read = (self.read + 1) % CACHE as u32;
            self.address = (self.address + 1) & ADDRESS;
            passed.half |= self.address == half;
            if self.address >= end {
                passed.end = true;
                if end > start {
                    self.address -= end - start;
                }
            }
        }
    }

    fn fill(&mut self, other: Option<&mut Voice>, mem: &mut SampleMemory, eight_bit: bool) {
        let stereo = other.is_some();
        let mut right = other;
        for i in 1..=self.invalid {
            let slot = (self.read + CACHE as u32 - i) as usize % CACHE;
            let [l, r] = mem.frame(self.address.wrapping_sub(i), eight_bit, stereo);
            self.cache[slot] = l;
            if let Some(o) = &mut right {
                o.cache[slot] = r;
            }
        }
        self.invalid = 0;
    }

    /// Runs the voice for a block and adds it to the buses. A stereo pair's
    /// right half comes as `right` and follows this one's position.
    pub fn run(&mut self, mut right: Option<&mut Voice>, mem: &mut SampleMemory, buses: &mut Buses) -> Passed {
        let mut passed = Passed::default();
        for v in [Some(&mut *self), right.as_deref_mut()].into_iter().flatten() {
            if v.engine_on() {
                v.modulate();
            }
        }
        let stopped = self.regs[reg::CPF] & reg::CPF_STOP != 0;
        let (mut left_source, mut right_source) = ([0.0; BLOCK], [0.0; BLOCK]);
        if self.silent() && right.as_ref().is_none_or(|r| r.silent()) {
            for _ in 0..BLOCK {
                self.pitch = if stopped { 0 } else { self.regs[reg::PTRX] >> 16 };
                self.step(&mut passed, |v, _, _| v.invalid = (v.invalid + 1).min(CACHE as u32));
            }
        } else {
            let eight_bit = self.eight_bit();
            let taps = &*INTERPOLATOR;
            if let Some(r) = right.as_deref_mut() {
                r.read = self.read;
            }
            self.fill(right.as_deref_mut(), mem, eight_bit);
            for (l, r) in left_source.iter_mut().zip(&mut right_source) {
                let taps = &taps[(self.fraction as usize * PHASES) >> 14];
                *l = self.interpolate(self.read, taps);
                if let Some(v) = &right {
                    *r = v.interpolate(self.read, taps);
                }
                self.pitch = if stopped { 0 } else { self.regs[reg::PTRX] >> 16 };
                self.step(&mut passed, |v, slot, from| {
                    let [l, r] = mem.frame(from, eight_bit, right.is_some());
                    v.cache[slot] = l;
                    if let Some(o) = &mut right {
                        o.cache[slot] = r;
                    }
                });
            }
            self.mix(&left_source, buses);
        }
        if let Some(r) = right {
            r.mix(&right_source, buses);
            (r.address, r.fraction, r.pitch, r.read, r.invalid) = (self.address, self.fraction, self.pitch, self.read, self.invalid);
        }
        passed
    }

    /// Ends playback at a loop end that the driver asked to stop at.
    pub fn stop(&mut self) {
        self.regs[reg::CPF] |= reg::CPF_STOP;
        self.pitch = 0;
    }

    #[inline]
    fn interpolate(&self, at: u32, taps: &[f32; TAPS]) -> f32 {
        let mut sum = 0.0;
        for (i, t) in taps.iter().enumerate() {
            sum += self.cache[(at as usize + i) % CACHE] as f32 * t;
        }
        sum
    }

    fn mix(&mut self, source: &[f32; BLOCK], buses: &mut Buses) {
        let target = self.regs[reg::VTFT] >> 16;
        if self.volume == 0 && target == 0 {
            self.cutoff = self.regs[reg::VTFT] & 0xffff;
            return;
        }
        let q = (self.regs[reg::CCCA] >> 28) as usize;
        let mut out = [0.0; BLOCK];
        for (o, s) in out.iter_mut().zip(source) {
            self.cutoff = self.regs[reg::VTFT] & 0xffff;
            let s = if q == 0 && self.cutoff >> 8 == 0xff { *s } else { self.filter(*s, &FILTERS[q][(self.cutoff >> 8) as usize]) };
            *o = s * self.volume as f32;
            self.volume = if self.volume < target { target.min(self.volume + 0x400) } else { target.max(self.volume.saturating_sub(0x400)) };
        }
        let (ab, routes) = (self.regs[reg::PTRX], self.regs[reg::FXRT]);
        let sends = [ab >> 8 & 0xff, ab & 0xff, self.regs[reg::PSST] >> 24, self.regs[reg::DSL] >> 24];
        for (n, send) in sends.into_iter().enumerate().filter(|s| s.1 != 0) {
            // A sample at full volume and send leaves two bits of headroom on the bus.
            let gain = send as f32 / 1024.0;
            for (b, o) in buses[(routes >> (16 + 4 * n) & 0xf) as usize].iter_mut().zip(&out) {
                *b += o * gain;
            }
        }
    }

    fn filter(&mut self, s: f32, &[p, f, q]: &[f32; 3]) -> f32 {
        const LIMIT: f32 = 65536.0;
        let z = &mut self.filter;
        let mut x = (s - q * z[4]).clamp(-LIMIT, LIMIT);
        let mut before = std::mem::replace(&mut z[0], x);
        for stage in &mut z[1..] {
            let was = *stage;
            *stage = ((x + before) * p - was * f).clamp(-LIMIT, LIMIT);
            (x, before) = (*stage, was);
        }
        x.clamp(-32768.0, 32767.0)
    }
}
