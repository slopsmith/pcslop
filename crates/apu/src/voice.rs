//! The voice processor: 256 voices that read samples from guest memory and mix them into 32 bins.
//!
//! What the fields of a voice mean, and the envelopes, follow xemu's
//! hw/xbox/mcpx/apu/vp/vp.c (espes, Jannik Vogel, Matt Borgerson;
//! LGPL-2.0-or-later).

use std::sync::LazyLock;

use crate::filter::{Hrtf, LowPass, Resampler, Response};
use crate::pages::{Pages, read_u32};
use crate::reg::{self, Registers};
use crate::{BINS, FRAME, Stereo, adpcm};
use snapshot::Snap;
use sound::DmaMemory;

pub const VOICES: usize = 256;
/// The first voices have the HRTF filter.
const VOICES_3D: usize = 64;
const WORDS: usize = 32;
/// The end of a voice list, and the handle of no HRTF entry.
pub const NONE: u32 = 0xffff;
const HRTF_ENTRIES: usize = 128;

pub type Bins = [[f32; FRAME]; BINS];

/// Some bits of one word of a voice's structure in memory.
#[derive(Clone, Copy)]
pub struct Field {
    pub word: usize,
    pub mask: u32,
}

const fn field(word: usize, mask: u32) -> Field {
    Field { word, mask }
}

pub mod fields {
    use super::{Field, field};

    pub const BIN: [Field; 8] = [
        field(0, 0x1f),
        field(0, 0x1f << 5),
        field(0, 0x1f << 10),
        field(0, 0x1f << 16),
        field(0, 0x1f << 21),
        field(0, 0x1f << 26),
        field(1, 0x1f),
        field(1, 0x1f << 5),
    ];
    /// Containers of a block less one, or the bin that a multipass voice reads.
    pub const BLOCK: Field = field(1, 0x1f << 16);
    pub const MULTIPASS: Field = field(1, 1 << 21);
    pub const PERSIST: Field = field(1, 1 << 23);
    pub const STREAM: Field = field(1, 1 << 24);
    pub const LOOP: Field = field(1, 1 << 25);
    pub const CLEAR_MIX: Field = field(1, 1 << 26);
    pub const STEREO: Field = field(1, 1 << 27);
    pub const SAMPLE_SIZE: Field = field(1, 3 << 28);
    pub const CONTAINER: Field = field(1, 3 << 30);
    pub const PITCH_SCALE: Field = field(2, 0xff << 24);
    pub const FILTER_MODE: Field = field(6, 3 << 16);
    pub const HRTF: Field = field(7, 0xffff);
    pub const BASE: Field = field(8, 0xff_ffff);
    pub const LOOP_START: Field = field(9, 0xff_ffff);
    pub const PAUSED: Field = field(21, 1 << 18);
    pub const NEW: Field = field(21, 1 << 20);
    pub const ACTIVE: Field = field(21, 1 << 21);
    pub const POSITION: Field = field(22, 0xff_ffff);
    pub const END: Field = field(23, 0xff_ffff);
    pub const VOLUMES: usize = 24;
    pub const CUTOFF: usize = 29;
    pub const NEXT: Field = field(31, 0xffff);
    pub const PITCH: Field = field(31, 0xffff << 16);
}
use fields::*;

/// Where the parameters and the state of one of a voice's two envelopes are.
pub struct Envelope {
    pub delay: Field,
    attack: Field,
    pub hold: Field,
    decay: Field,
    sustain: Field,
    pub release: Field,
    level: Field,
    pub count: Field,
    pub phase: Field,
}

pub const AMPLITUDE: Envelope = Envelope {
    delay: field(2, 0xfff << 12),
    attack: field(2, 0xfff),
    hold: field(3, 0xfff << 12),
    decay: field(3, 0xfff),
    sustain: field(3, 0xff << 24),
    release: field(27, 0xfff),
    level: field(22, 0xff << 24),
    count: field(13, 0xffff),
    phase: field(21, 0xf << 28),
};
pub const FILTER: Envelope = Envelope {
    delay: field(4, 0xfff << 12),
    attack: field(4, 0xfff),
    hold: field(5, 0xfff << 12),
    decay: field(5, 0xfff),
    sustain: field(5, 0xff << 24),
    release: field(6, 0xfff),
    level: field(23, 0xff << 24),
    count: field(13, 0xffff << 16),
    phase: field(21, 0xf << 24),
};

/// Phases of an envelope.
pub mod phase {
    pub const DELAY: u32 = 1;
    pub const ATTACK: u32 = 2;
    pub const HOLD: u32 = 3;
    pub const DECAY: u32 = 4;
    pub const SUSTAIN: u32 = 5;
    pub const RELEASE: u32 = 6;
}

/// A copy of a voice's structure, which goes back to memory where it changed.
pub struct Voice {
    address: u32,
    words: [u32; WORDS],
    was: [u32; WORDS],
}

impl Voice {
    pub fn load(handle: u32, regs: &Registers, mem: &mut dyn DmaMemory) -> Voice {
        let address = regs.get(reg::VPVADDR).wrapping_add(handle * WORDS as u32 * 4);
        let mut bytes = [0; WORDS * 4];
        mem.read_phys(address, &mut bytes);
        let words = std::array::from_fn(|i| u32::from_le_bytes(bytes[i * 4..][..4].try_into().unwrap()));
        Voice { address, words, was: words }
    }

    pub fn store(&self, mem: &mut dyn DmaMemory) {
        for (i, (word, was)) in self.words.iter().zip(&self.was).enumerate() {
            if word != was {
                mem.write_phys(self.address.wrapping_add(i as u32 * 4), &word.to_le_bytes());
            }
        }
    }

    pub fn get(&self, field: Field) -> u32 {
        (self.words[field.word] & field.mask) >> field.mask.trailing_zeros()
    }

    pub fn set(&mut self, field: Field, value: u32) {
        let word = &mut self.words[field.word];
        *word = *word & !field.mask | value << field.mask.trailing_zeros() & field.mask;
    }

    fn is(&self, field: Field) -> bool {
        self.get(field) != 0
    }

    pub fn active(&self) -> bool {
        self.is(ACTIVE)
    }

    /// Volumes are 12 bits each; those of the last two bins are spread over three words.
    fn volumes(&self) -> [u32; 8] {
        let words = &self.words[VOLUMES..VOLUMES + 3];
        let spread = |shift: u32| (0..3).fold(0, |v, i| v | (words[i] >> shift & 15) << (4 * i));
        std::array::from_fn(|i| if i < 6 { words[i / 2] >> (4 + 16 * (i % 2)) & 0xfff } else { spread(16 * (i as u32 - 6)) })
    }

    /// Moves an envelope on by a frame and returns its level.
    fn step(&mut self, e: &Envelope) -> f32 {
        const FULL: f32 = 255.0;
        let count = self.get(e.count);
        let (level, shown) = match self.get(e.phase) {
            0 => {
                self.set(e.count, 0);
                (FULL, true)
            }
            phase::DELAY => {
                self.count_down(e, count, phase::ATTACK, 0);
                (0.0, true)
            }
            phase::ATTACK => {
                let length = self.get(e.attack) * 16;
                let level = if count < length { (count * 255 / length) as f32 } else { FULL };
                if count == length {
                    self.set(e.phase, phase::HOLD);
                    self.set(e.count, self.get(e.hold) * 16);
                } else {
                    self.set(e.count, count + 1);
                }
                (level, true)
            }
            phase::HOLD => {
                self.count_down(e, count, phase::DECAY, self.get(e.decay) * 16);
                (FULL, true)
            }
            phase::DECAY => {
                let rate = self.get(e.decay);
                let gone = (rate * 16).saturating_sub(count) * 4096;
                let level = gone.checked_div(rate).map_or(0.0, |gone| FULL * 0.999_888_f32.powi(gone as i32));
                let decayed = level <= self.get(e.sustain) as f32 + 0.2;
                if decayed {
                    self.set(e.phase, phase::SUSTAIN);
                } else {
                    self.set(e.count, count.saturating_sub(1));
                }
                (level, !decayed)
            }
            phase::SUSTAIN => {
                self.set(e.count, 0);
                (self.get(e.sustain) as f32, true)
            }
            phase::RELEASE => {
                let length = self.get(e.release) * 16;
                if count == 0 || length == 0 {
                    self.set(e.phase, phase::RELEASE + 1);
                    (0.0, false)
                } else {
                    self.set(e.count, count - 1);
                    let gone = (1.0 - count as f32 / length as f32).max(0.0);
                    (self.get(e.level) as f32 * (-6.91 * gone).exp(), false)
                }
            }
            _ => (0.0, false),
        };
        if shown {
            self.set(e.level, level as u32);
        }
        level / FULL
    }

    fn count_down(&mut self, e: &Envelope, count: u32, next: u32, length: u32) {
        if count == 0 {
            self.set(e.phase, next);
            self.set(e.count, length);
        } else {
            self.set(e.count, count - 1);
        }
    }

    /// Starts an envelope at `phase`.
    pub fn start(&mut self, e: &Envelope, phase: u32) {
        self.set(e.phase, phase);
        match phase {
            phase::DELAY => self.set(e.count, self.get(e.delay) * 16),
            phase::ATTACK => self.set(e.count, 0),
            phase::HOLD => self.set(e.count, self.get(e.hold) * 16),
            phase::RELEASE => self.set(e.count, self.get(e.release) * 16),
            _ => {}
        }
    }
}

/// Which list of segments a stream voice plays, and where it is in it.
#[derive(Snap, Default, Clone, Copy)]
pub struct Stream {
    pub base: [u32; 2],
    pub count: [u32; 2],
    pub list: u32,
    pub segment: u32,
}

/// What a voice has besides its structure in memory.
#[derive(Snap, Default)]
pub struct State {
    pub stream: Stream,
    resampler: Resampler,
    low_pass: [LowPass; 2],
    pub hrtf: Hrtf,
    /// The ADPCM block that was decoded last.
    #[snap(skip)]
    block: Option<(u32, [[i16; adpcm::SAMPLES]; 2])>,
}

impl State {
    pub fn restart(&mut self) {
        self.stream.list = 0;
        self.stream.segment = 0;
        self.resampler = Resampler::default();
        self.low_pass = Default::default();
        self.hrtf.restart();
        self.block = None;
    }
}

/// Notifications of a voice: that it played its first or its second list of segments.
pub type Done = [bool; 2];

const PCM8: u32 = 0;
const PCM16: u32 = 1;
const PCM24: u32 = 2;
const ADPCM: u32 = 2;

/// Where the samples of a voice are at the moment.
struct Source {
    pages: Option<Pages>,
    address: u32,
    end: u32,
}

impl Source {
    fn read(&self, mem: &mut dyn DmaMemory, at: u32, buf: &mut [u8]) {
        let at = self.address.wrapping_add(at);
        match self.pages {
            Some(pages) => pages.read(mem, at, buf),
            None => mem.read_phys(at, buf),
        }
    }
}

pub struct Processor<'a> {
    pub regs: &'a Registers,
    pub mem: &'a mut dyn DmaMemory,
    pub mixer: &'a Mixer,
    pub bytes: &'a mut Vec<u8>,
    pub samples: &'a mut Vec<Stereo>,
}

/// How loud a volume is: 1/64 dB down for each step, and silence at the last.
fn gain(volume: u32) -> f32 {
    static GAINS: LazyLock<Vec<f32>> = LazyLock::new(|| {
        let mut gains: Vec<f32> = (0..0x1000).map(|v| 10f32.powf(v as f32 / (64.0 * -20.0))).collect();
        gains[0xfff] = 0.0;
        gains
    });
    GAINS[volume as usize & 0xfff]
}

/// Settings that all voices share.
#[derive(Snap)]
pub struct Mixer {
    /// Bits by which each bin is quieter, for room when voices add up.
    pub headroom: [u8; BINS],
    pub hrtf_headroom: u8,
    /// The first four bins of all 3D voices.
    pub hrtf_bins: [u8; 4],
    pub responses: Vec<Response>,
}

impl Mixer {
    pub fn new() -> Mixer {
        Mixer { headroom: [0; BINS], hrtf_headroom: 0, hrtf_bins: [0; 4], responses: vec![Response::default(); HRTF_ENTRIES] }
    }
}

impl Processor<'_> {
    /// Plays a frame of a voice into the bins.
    pub fn play(&mut self, handle: usize, state: &mut State, bins: &mut Bins) -> Done {
        let mut voice = Voice::load(handle as u32, self.regs, self.mem);
        let mut done = [false; 2];
        if voice.is(PAUSED) {
            return done;
        }
        voice.set(NEW, 0);
        let filter = voice.step(&FILTER);
        if voice.get(AMPLITUDE.phase) > phase::RELEASE {
            stop(&mut voice, state, &mut done);
        } else {
            let level = voice.step(&AMPLITUDE);
            let samples = self.sound(&mut voice, state, filter, bins, &mut done);
            self.mix(handle, &voice, state, level, samples, bins);
        }
        voice.store(self.mem);
        done
    }

    fn sound(&mut self, voice: &mut Voice, state: &mut State, filter: f32, bins: &mut Bins, done: &mut Done) -> [Stereo; FRAME] {
        if voice.is(MULTIPASS) {
            let bin = &mut bins[voice.get(BLOCK) as usize];
            let samples = bin.map(|sample| [sample; 2]);
            if voice.is(CLEAR_MIX) {
                *bin = [0.0; FRAME];
            }
            return samples;
        }
        let mut samples = [[0.0; 2]; FRAME];
        let scale = voice.get(PITCH_SCALE) as u8 as i8;
        let pitch = voice.get(PITCH) as u16 as i16;
        let step = ((pitch as f32 + scale as f32 * 32.0 * filter) / 4096.0).exp2();
        let mut resampler = std::mem::take(&mut state.resampler);
        let mut input = std::mem::take(self.samples);
        resampler.run(step, &mut input, |input, len| self.fetch(voice, state, input, len, done), &mut samples);
        *self.samples = input;
        state.resampler = resampler;
        samples
    }

    /// Appends up to `len` samples of the voice, fewer when it ends.
    fn fetch(&mut self, voice: &mut Voice, state: &mut State, out: &mut Vec<Stereo>, len: usize, done: &mut Done) {
        let full = out.len() + len;
        let mut empty = 0;
        while out.len() < full && voice.active() && empty < 2 {
            let before = out.len();
            let Some(source) = self.source(voice, state, done) else { return };
            let at = voice.get(POSITION);
            let len = (full - before).min((source.end + 1).saturating_sub(at) as usize);
            if voice.get(CONTAINER) == ADPCM {
                self.decode(voice, state, &source, at, len, out);
            } else {
                self.convert(voice, &source, at, len, out);
            }
            empty = if len == 0 { empty + 1 } else { 0 };
            let at = at + len as u32;
            voice.set(POSITION, at);
            if at > source.end {
                state.block = None;
                self.end(voice, state, &source, done);
            }
        }
    }

    /// Finds the samples to play, or stops a stream that has none.
    fn source(&mut self, voice: &mut Voice, state: &mut State, done: &mut Done) -> Option<Source> {
        if !voice.is(STREAM) {
            let pages = Pages { list: self.regs.get(reg::VPSGEADDR), last: u32::MAX };
            return Some(Source { pages: Some(pages), address: voice.get(BASE), end: voice.get(END) });
        }
        let persists = voice.is(PERSIST);
        if !persists && voice.get(AMPLITUDE.phase) < phase::RELEASE {
            stop(voice, state, done);
            return None;
        }
        let stream = &mut state.stream;
        let list = stream.list as usize & 1;
        if stream.count[list] == 0 {
            voice.set(POSITION, 0);
            stream.segment = 0;
            if persists {
                done[list] = true;
            } else {
                stream.list = 0;
                stop(voice, state, done);
            }
            return None;
        }
        let entry = self.regs.get(reg::VPSSLADDR).wrapping_add(stream.base[list].wrapping_add(stream.segment).wrapping_mul(8));
        let address = read_u32(self.mem, entry);
        let samples = read_u32(self.mem, entry.wrapping_add(4)) & 0xffff;
        if samples == 0 {
            voice.set(POSITION, 1);
        }
        Some(Source { pages: None, address, end: samples.saturating_sub(1) })
    }

    fn end(&mut self, voice: &mut Voice, state: &mut State, source: &Source, done: &mut Done) {
        if voice.is(STREAM) {
            let stream = &mut state.stream;
            let list = stream.list as usize & 1;
            voice.set(POSITION, 0);
            stream.segment += 1;
            if stream.segment >= stream.count[list] {
                stream.segment = 0;
                stream.list = 1 - list as u32;
                done[list] = true;
            }
        } else if voice.is(LOOP) {
            voice.set(POSITION, voice.get(LOOP_START));
        } else {
            voice.set(POSITION, source.end);
            stop(voice, state, done);
        }
    }

    fn convert(&mut self, voice: &Voice, source: &Source, at: u32, len: usize, out: &mut Vec<Stereo>) {
        let container = [1, 2, 0, 4][voice.get(CONTAINER) as usize];
        let stride = container * (voice.get(BLOCK) as usize + 1);
        let second = if voice.is(STEREO) { container } else { 0 };
        let format = voice.get(SAMPLE_SIZE);
        // A word more, for samples larger than their container.
        self.bytes.clear();
        self.bytes.resize(len * stride + 8, 0);
        let used = if len == 0 { 0 } else { (len - 1) * stride + second + container };
        source.read(self.mem, at.wrapping_mul(stride as u32), &mut self.bytes[..used]);
        let sample = |at: usize| {
            let word = u32::from_le_bytes(self.bytes[at..at + 4].try_into().unwrap());
            let top = match format {
                PCM8 => (word ^ 0x80) << 24,
                PCM16 => word << 16,
                PCM24 => word << 8,
                _ => word,
            };
            top as i32 as f32 / (1u32 << 31) as f32
        };
        out.extend((0..len).map(|i| [sample(i * stride), sample(i * stride + second)]));
    }

    fn decode(&mut self, voice: &Voice, state: &mut State, source: &Source, at: u32, len: usize, out: &mut Vec<Stereo>) {
        let channels = if voice.is(STEREO) { 2 } else { 1 };
        let stride = (adpcm::BLOCK as u32) * (voice.get(BLOCK) + 1);
        for at in at..at + len as u32 {
            let (index, sample) = (at / adpcm::SAMPLES as u32, at as usize % adpcm::SAMPLES);
            if state.block.as_ref().is_none_or(|(of, _)| *of != index) {
                let mut bytes = [0; 2 * adpcm::BLOCK];
                let bytes = &mut bytes[..channels * adpcm::BLOCK];
                source.read(self.mem, index.wrapping_mul(stride), bytes);
                let left = adpcm::decode(bytes, 0, channels);
                let right = if channels == 2 { adpcm::decode(bytes, 1, channels) } else { left };
                state.block = Some((index, [left, right]));
            }
            if let Some((_, block)) = &state.block {
                out.push(block.map(|channel| channel[sample] as f32 / 32768.0));
            }
        }
    }

    fn mix(&mut self, handle: usize, voice: &Voice, state: &mut State, level: f32, mut samples: [Stereo; FRAME], bins: &mut Bins) {
        let in_3d = handle < VOICES_3D;
        let stereo = voice.is(STEREO);
        let mode = voice.get(FILTER_MODE);
        if mode == 1 || (mode == 3 && !in_3d && !stereo) {
            for (ch, filter) in state.low_pass.iter_mut().enumerate() {
                let word = voice.words[CUTOFF + if stereo { ch } else { 0 }];
                let cutoff = (word as i16 as f32 / 4096.0).exp2().clamp(0.003_906, 1.0);
                let damping = ((word >> 16) as f32 / 32768.0).clamp(0.079_407, 1.0);
                for sample in &mut samples {
                    sample[ch] = filter.run(cutoff, damping, sample[ch]);
                }
            }
        }
        let heard_in_3d = in_3d && voice.get(HRTF) != NONE;
        if heard_in_3d {
            state.hrtf.run(&mut samples);
        }
        let two_sided = stereo || heard_in_3d;
        for (i, volume) in voice.volumes().into_iter().enumerate() {
            let shared = in_3d && i < 4;
            let bin = if shared { self.mixer.hrtf_bins[i] as usize } else { voice.get(BIN[i]) as usize };
            let headroom = if shared { self.mixer.hrtf_headroom } else { self.mixer.headroom[bin] };
            let gain = level * gain(volume) / (1u32 << headroom) as f32;
            if gain == 0.0 {
                continue;
            }
            let side = if two_sided { i % 2 } else { 0 };
            for (sum, sample) in bins[bin].iter_mut().zip(&samples) {
                *sum += gain * sample[side];
            }
        }
    }
}

/// Ends a voice.
pub fn stop(voice: &mut Voice, state: &State, done: &mut Done) {
    voice.set(ACTIVE, 0);
    done[if voice.is(STREAM) { state.stream.list as usize & 1 } else { 0 }] = true;
}
