//! Creative's EMU10K1, PCI 1102:0002, as a Sound Blaster Live! Value has it:
//! 64 wavetable voices that play from guest memory, the FX8010 DSP that mixes
//! them, recording engines, and an AC'97 codec at the front outputs.
//!
//! The registers follow Linux's sound/pci/emu10k1 and emu10k1.h (Jaroslav
//! Kysela, Lee Revell, James Courtier-Dutton, Oswald Buddenhagen, Creative
//! Labs; GPL-2.0-or-later). Nothing is connected to the inputs, and the rear
//! and digital outputs are not heard. The chip can catch accesses to an old
//! Sound Blaster's ports for DOS; those bits are kept but catch nothing.

mod capture;
mod envelope;
mod fx8010;
mod reg;
#[cfg(test)]
mod tests;
mod voice;

use ac97::codec::{Codec, Model};
use capture::Capture;
use fx8010::{ExternalTram, Fx8010};
use reg::{hcfg, io, ipr};
use snapshot::Snap;
use sound::{AudioOut, Clocked, DmaMemory, Pacer};
use voice::{BLOCK, BUSES, SampleMemory, Voice};

pub const PCI_VENDOR: u16 = 0x1102;
pub const PCI_DEVICE: u16 = 0x0002;
/// Multimedia device, audio.
pub const PCI_CLASS_CODE: u32 = 0x04_01_00;
pub const PCI_REVISION: u8 = 0x07;
/// The Sound Blaster Live! Value CT4830.
pub const PCI_SUBSYSTEM: u16 = 0x8026;
/// Size of the I/O BAR, BAR 0.
pub const IO_LEN: u32 = 0x20;

/// The game port, the card's second function.
pub mod gameport {
    pub const PCI_DEVICE: u16 = 0x7002;
    /// Input device, game port.
    pub const PCI_CLASS_CODE: u32 = 0x09_80_00;
    pub const PCI_SUBSYSTEM: u16 = 0x0020;
    pub const IO_LEN: u32 = 8;
    /// What every port reads with no joystick: no button is down and no axis ever settles.
    pub const NO_JOYSTICK: u8 = 0xff;
}

const RATE: u32 = 48000;
/// DSP outputs below this are zero in 16 bits.
const INAUDIBLE: u32 = 0x8000;
const VOICES: usize = 64;
const GLOBALS: usize = 0x40;
const CAPTURE_RATES: [u32; 8] = [48000, 44100, 32000, 24000, 22050, 16000, 11025, 8000];
/// The output pairs that the recording engine takes: line and mic.
const ADC_OUTPUTS: [usize; 2] = [0x0a, 0x0b];
const MIC_OUTPUT: usize = 0x0c;

#[derive(Snap)]
pub struct Emu10k1 {
    #[snap(skip)]
    out: Box<dyn AudioOut>,
    #[snap(skip)]
    pacer: Pacer,
    #[snap(skip)]
    clocked: Clocked,
    /// Frames that are due but make no whole block yet.
    owed: usize,
    codec: Codec,
    ptr: u32,
    /// Latched interrupts; those of the voices come from their own registers.
    pending: u32,
    enabled: u32,
    config: u32,
    ac97_address: u8,
    timer: u32,
    timer_count: u32,
    /// What the MPU-401 port has to say, always acknowledgements.
    midi_in: Vec<u8>,
    voices: Vec<Voice>,
    /// The chip's registers from 0x40 on.
    globals: [u32; GLOBALS],
    loop_pending: u64,
    half_loop_pending: u64,
    dsp: Fx8010,
    /// For how many frames no voice has played and no output has been heard.
    #[snap(skip)]
    silence: u32,
    /// The DSP waits for a register to change, because nothing is left in its delay lines to be heard.
    #[snap(skip)]
    resting: bool,
    adc: Capture,
    adc_phase: u32,
    mic: Capture,
    mic_phase: u32,
    effects: Capture,
    frames: u64,
}

fn join(low: u32, high: u32) -> u64 {
    low as u64 | (high as u64) << 32
}

fn top(v: i32) -> i16 {
    (v >> 16) as i16
}

/// Counts a recording's samples down to `rate`; whether this one is taken.
fn takes(phase: &mut u32, rate: u32) -> bool {
    *phase += rate;
    let take = *phase >= RATE;
    if take {
        *phase -= RATE;
    }
    take
}

impl Emu10k1 {
    pub fn new(out: Box<dyn AudioOut>) -> Emu10k1 {
        Emu10k1 {
            out,
            pacer: Pacer::default(),
            clocked: Clocked::default(),
            owed: 0,
            codec: Codec::new(Model::Stac9700),
            ptr: 0,
            pending: 0,
            enabled: 0,
            config: 0,
            ac97_address: 0,
            timer: 0,
            timer_count: 0,
            midi_in: Vec::new(),
            voices: (0..VOICES).map(|_| Voice::default()).collect(),
            globals: [0; GLOBALS],
            loop_pending: 0,
            half_loop_pending: 0,
            dsp: Fx8010::default(),
            silence: 0,
            resting: false,
            adc: Capture::default(),
            adc_phase: 0,
            mic: Capture::default(),
            mic_phase: 0,
            effects: Capture::default(),
            frames: 0,
        }
    }

    pub fn reset(&mut self) {
        let out = std::mem::replace(&mut self.out, Box::new(sound::NullOut));
        *self = Emu10k1::new(out);
    }

    /// Paces playback anew, as after a load.
    pub fn resync(&mut self) {
        self.pacer.restart();
        self.clocked.restart();
    }

    pub fn describe(&self) -> String {
        let playing = self.voices.iter().filter(|v| v.playing()).count();
        format!(
            "emu10k1: hcfg {:#x} inte {:#x} ipr {:#x} | {playing} voices playing, dsp {} of {} instructions{} | {} frames | {}",
            self.config,
            self.enabled,
            self.interrupts(),
            self.dsp.program_len(),
            fx8010::PROGRAM,
            if self.dsp_stopped() { ", stopped" } else if self.resting { ", resting" } else { "" },
            self.frames,
            self.out.describe()
        )
    }

    fn global(&self, r: usize) -> u32 {
        self.globals[r - GLOBALS]
    }

    fn dsp_stopped(&self) -> bool {
        self.global(reg::DBG) & reg::DBG_SINGLE_STEP != 0
    }

    /// Voices with an enabled loop interrupt that is pending.
    fn looped_voices(&self) -> u64 {
        self.loop_pending & join(self.global(reg::CLIEL), self.global(reg::CLIEH))
            | self.half_loop_pending & join(self.global(reg::HLIEL), self.global(reg::HLIEH))
    }

    /// IPR as the guest reads it.
    fn interrupts(&self) -> u32 {
        let midi = if self.midi_in.is_empty() { 0 } else { ipr::MIDIRX };
        match self.looped_voices().checked_ilog2() {
            Some(highest) => self.pending | midi | ipr::CHANNELLOOP | highest,
            None => self.pending | midi,
        }
    }

    pub fn irq(&self) -> bool {
        let enabled = reg::INTE_IPR.iter().filter(|(on, _)| self.enabled & on != 0).fold(ipr::CHANNELLOOP, |m, (_, bits)| m | bits);
        let forced = self.enabled & reg::INTE_FORCEINT != 0;
        forced || self.interrupts() & enabled != 0
    }

    /// Reads `size` bytes of the I/O BAR at `off`, at board time `now_ns`.
    pub fn read(&mut self, off: u16, size: u8, now_ns: u64) -> u32 {
        let at = off & 0x1c;
        let shift = 8 * (off & 3) as u32;
        let v = match at {
            io::PTR => self.ptr,
            io::DATA => self.read_indirect(),
            io::IPR => self.interrupts(),
            io::INTE => self.enabled,
            // Channels take turns within each sample.
            io::WC => (now_ns as u128 * (RATE as u128 * VOICES as u128) / 1_000_000_000) as u32 & 0x03ff_ffff,
            io::HCFG => self.config,
            io::MUDATA => {
                let status = if self.midi_in.is_empty() { 0x80 } else { 0 };
                let data = if off & 3 == 0 && !self.midi_in.is_empty() { self.midi_in.remove(0) } else { 0xff };
                data as u32 | status << 8 | self.timer << 16
            }
            _ => self.codec.read(self.ac97_address & 0x7f) as u32 | (self.ac97_address as u32 | 0x80) << 16,
        };
        let v = v >> shift;
        match size {
            1 => v & 0xff,
            2 => v & 0xffff,
            _ => v,
        }
    }

    pub fn write(&mut self, off: u16, size: u8, v: u32) {
        let at = off & 0x1c;
        let shift = 8 * (off & 3) as u32;
        let mask = match size {
            1 => 0xffu32,
            2 => 0xffff,
            _ => u32::MAX,
        } << shift;
        let v = v << shift;
        let merge = |old: u32| old & !mask | v & mask;
        match at {
            io::PTR => self.ptr = merge(self.ptr),
            io::DATA => {
                let v = if mask == u32::MAX { v } else { merge(self.read_indirect()) };
                self.write_indirect(v);
            }
            io::IPR => self.acknowledge(v & mask),
            io::INTE => self.enabled = merge(self.enabled),
            io::HCFG => {
                let legacy = self.config & hcfg::LEGACYINT & !(v & mask);
                self.config = merge(self.config) & !hcfg::LEGACYINT | legacy;
                self.wake();
            }
            io::MUDATA => {
                if mask & 0xff != 0 {
                    self.pending |= ipr::MIDITX;
                }
                if mask & 0xff00 != 0 && matches!(v >> 8 & 0xff, 0x3f | 0xff) {
                    self.midi_in = vec![0xfe];
                }
                if mask & 0x03ff_0000 != 0 {
                    self.timer = merge(self.timer << 16) >> 16 & 0x3ff;
                    self.timer_count = 0;
                }
            }
            io::AC97DATA => {
                if mask & 0x00ff_0000 != 0 {
                    self.ac97_address = (v >> 16) as u8 & 0x7f;
                }
                if mask & 0xffff != 0 {
                    self.codec.write(self.ac97_address, v as u16);
                }
            }
            _ => {}
        }
    }

    fn acknowledge(&mut self, v: u32) {
        self.pending &= !v;
        if v & ipr::CHANNELLOOP != 0 {
            let voice = !(1u64 << (v & ipr::CHANNELNUMBER));
            self.loop_pending &= voice;
            self.half_loop_pending &= voice;
        }
    }

    fn indirect(&self) -> (usize, usize) {
        ((self.ptr >> 16 & 0x7ff) as usize, (self.ptr & 0x3f) as usize)
    }

    fn read_indirect(&self) -> u32 {
        let (r, voice) = self.indirect();
        match r {
            0..0x40 => self.voices[voice].read(r),
            reg::CLIPL => self.loop_pending as u32,
            reg::CLIPH => (self.loop_pending >> 32) as u32,
            reg::HLIPL => self.half_loop_pending as u32,
            reg::HLIPH => (self.half_loop_pending >> 32) as u32,
            reg::MICIDX => self.mic.index,
            reg::ADCIDX => self.adc.index,
            reg::FXIDX => self.effects.index,
            0x40..0x80 => self.global(r),
            reg::FXGPR.. => self.dsp.read(r),
            _ => 0,
        }
    }

    fn wake(&mut self) {
        self.silence = 0;
        self.resting = false;
    }

    fn write_indirect(&mut self, v: u32) {
        self.wake();
        let (r, voice) = self.indirect();
        match r {
            0..0x40 => self.voices[voice].write(r, v),
            reg::CLIPL => self.loop_pending &= !join(v, 0),
            reg::CLIPH => self.loop_pending &= !join(0, v),
            reg::HLIPL => self.half_loop_pending &= !join(v, 0),
            reg::HLIPH => self.half_loop_pending &= !join(0, v),
            // The digital inputs' status, of which there is none.
            reg::CDCS | reg::GPSCS | reg::CDSRCS | reg::GPSRCS | reg::ZVSRCS | reg::MICIDX | reg::ADCIDX | reg::FXIDX => {}
            0x40..0x80 => {
                self.globals[r - GLOBALS] = v;
                match r {
                    reg::MICBA => self.mic.base = v,
                    reg::ADCBA => self.adc.base = v,
                    reg::FXBA => self.effects.base = v,
                    reg::MICBS => self.mic.set_size(v),
                    reg::ADCBS => self.adc.set_size(v),
                    reg::FXBS => self.effects.set_size(v),
                    reg::DBG if v & reg::DBG_ZC != 0 => self.dsp.zero_counter(),
                    _ => {}
                }
            }
            reg::FXGPR.. => self.dsp.write(r, v),
            _ => {}
        }
    }

    /// Runs the chip up to host time `now_ns`, for as many frames as its output takes.
    pub fn run(&mut self, now_ns: u64, mem: &mut dyn DmaMemory) {
        let heard = self.config & hcfg::AUDIOENABLE != 0;
        self.owed += if heard {
            self.clocked.restart();
            self.pacer.due(now_ns, RATE, &*self.out)
        } else {
            self.pacer.restart();
            self.clocked.due(now_ns, RATE).min(RATE as u64 / 10) as usize
        };
        while self.owed >= BLOCK {
            let block = self.render(mem);
            if heard {
                self.out.push(RATE, &block);
            }
            self.owed -= BLOCK;
        }
        for (engine, bits) in [(&mut self.adc, ipr::ADC), (&mut self.mic, ipr::MIC), (&mut self.effects, ipr::EFX)] {
            let marks = engine.flush(mem);
            // The half mark is the lower one of each engine's two bits.
            let half = bits.isolate_lowest_one();
            self.pending |= if marks.half { half } else { 0 } | if marks.full { bits & !half } else { 0 };
        }
    }

    /// The next block of the front outputs.
    fn render(&mut self, mem: &mut dyn DmaMemory) -> [[i16; 2]; BLOCK] {
        let mut buses = [[0.0; BLOCK]; BUSES];
        if !self.resting {
            self.run_voices(mem, &mut buses);
        }
        self.frames += BLOCK as u64;
        self.count_timer();

        let external = self.config & hcfg::LOCKTANKCACHE == 0 && self.global(reg::TCB) != 0;
        let samples = if external { 0x2000 << (self.global(reg::TCBS) & 7) } else { 0 };
        let mut tram = ExternalTram {
            mem,
            base: self.global(reg::TCB) & !0xfff,
            samples,
        };
        let stopped = self.dsp_stopped();
        let gain = self.codec.out_gain();
        let quiet = !self.resting && self.voices.iter().all(Voice::idle) && buses.iter().all(|b| b[BLOCK - 1] == 0.0);
        let mut silent = quiet;
        let block = std::array::from_fn(|i| {
            if stopped {
                return [0; 2];
            }
            if self.resting {
                self.dsp.rest(1);
                self.record();
                return self.front(gain);
            }
            for (to, from) in self.dsp.bus().iter_mut().zip(&buses) {
                *to = from[i] as i32 & !0xff;
            }
            self.dsp.run(&mut tram);
            if self.dsp.take_irq() {
                self.pending |= ipr::FXDSP;
                silent = false;
            }
            silent &= self.dsp.outputs().iter().all(|v| v.unsigned_abs() < INAUDIBLE);
            self.record();
            self.front(gain)
        });
        self.silence = if silent { self.silence + BLOCK as u32 } else { 0 };
        self.resting |= self.silence > samples.max(RATE);
        block
    }

    /// What the front outputs play for the DSP's last sample.
    fn front(&self, gain: [f32; 2]) -> [i16; 2] {
        let out = self.dsp.outputs();
        [0, 1].map(|c| (out[c] as f32 / 65536.0 * gain[c]).round() as i16)
    }

    fn run_voices(&mut self, mem: &mut dyn DmaMemory, buses: &mut voice::Buses) {
        let mut samples = SampleMemory::new(mem, self.global(reg::PTB), self.config & hcfg::EXPANDED_MEM != 0);
        let stop = join(self.global(reg::SOLEL), self.global(reg::SOLEH));
        for (pair, voices) in self.voices.as_chunks_mut().0.iter_mut().enumerate() {
            let [left, right] = voices;
            let stereo = left.stereo();
            let passed = if !stereo {
                [left, right].map(|v| if v.idle() { voice::Passed::default() } else { v.run(None, &mut samples, buses) })
            } else if left.idle() && right.idle() {
                continue;
            } else {
                [left.run(Some(right), &mut samples, buses), voice::Passed::default()]
            };
            for (n, passed) in passed.into_iter().enumerate() {
                let bit = 1u64 << (2 * pair + n);
                self.half_loop_pending |= if passed.half { bit & join(self.globals[reg::HLIEL - GLOBALS], self.globals[reg::HLIEH - GLOBALS]) } else { 0 };
                if passed.end {
                    self.loop_pending |= bit & join(self.globals[reg::CLIEL - GLOBALS], self.globals[reg::CLIEH - GLOBALS]);
                    if stop & bit != 0 {
                        voices[n].stop();
                    }
                }
            }
        }
    }

    fn count_timer(&mut self) {
        let period = if self.timer == 0 { 1024 } else { self.timer };
        self.timer_count += BLOCK as u32;
        if self.timer_count >= period {
            self.timer_count %= period;
            if self.enabled & reg::INTE_TIMER != 0 {
                self.pending |= ipr::INTERVALTIMER;
            }
        }
    }

    /// Hands one sample of the DSP's outputs to the engines that record.
    fn record(&mut self) {
        let out = self.dsp.outputs();
        let control = self.globals[reg::ADCCR - GLOBALS];
        if self.adc.on() && control & 0x18 != 0 && takes(&mut self.adc_phase, CAPTURE_RATES[(control & 7) as usize]) {
            for (_, output) in ADC_OUTPUTS.into_iter().enumerate().filter(|(n, _)| control & 8 << n != 0) {
                self.adc.push(top(out[output]));
            }
        }
        if self.mic.on() && takes(&mut self.mic_phase, 8000) {
            self.mic.push(top(out[MIC_OUTPUT]));
        }
        let channels = self.globals[reg::FXWC - GLOBALS];
        if self.effects.on() && channels != 0 {
            for (_, v) in out.iter().enumerate().filter(|(n, _)| channels >> n & 1 != 0) {
                self.effects.push(top(*v));
            }
        }
    }
}

impl sound::Card for Emu10k1 {
    fn run(&mut self, now_ns: u64, mem: &mut dyn DmaMemory) {
        Emu10k1::run(self, now_ns, mem);
    }

    fn irq(&self) -> bool {
        Emu10k1::irq(self)
    }
}
