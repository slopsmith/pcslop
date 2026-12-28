use std::sync::{Arc, Mutex};

use super::*;
use snapshot::round_trip;

struct Ram(Vec<u8>);

impl DmaMemory for Ram {
    fn read_phys(&mut self, addr: u32, buf: &mut [u8]) {
        match self.0.get(addr as usize..addr as usize + buf.len()) {
            Some(bytes) => buf.copy_from_slice(bytes),
            None => buf.fill(0xff),
        }
    }
    fn write_phys(&mut self, addr: u32, buf: &[u8]) {
        if let Some(bytes) = self.0.get_mut(addr as usize..addr as usize + buf.len()) {
            bytes.copy_from_slice(buf);
        }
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

const RAM: usize = 0x10_0000;
const VOICE_TABLE: u32 = 0x1_0000;
const SAMPLE_PAGES: u32 = 0x2_0000;
const SEGMENTS: u32 = 0x2_1000;
const NOTES: u32 = 0x2_2000;
const GP_SCRATCH_PAGES: u32 = 0x2_7000;
const GP_RING_PAGES: u32 = 0x2_7100;
const EP_SCRATCH_PAGES: u32 = 0x2_7200;
const EP_RING_PAGES: u32 = 0x2_7300;
const DESCRIPTORS: u32 = 0x2_7400;
const GP_SCRATCH: u32 = 0x3_0000;
const GP_RING: u32 = 0x3_8000;
const EP_SCRATCH: u32 = 0x4_0000;
const EP_RING: u32 = 0x4_8000;
const SAMPLES: u32 = 0x8_0000;
const PAGE: u32 = 0x1000;
/// Bytes of the ring that a DSP writes and the AC'97 controller plays.
const RING: u32 = 0x1000;

const METHODS: u32 = 0x2_0000;
const GP: u32 = 0x3_0000;
const EP: u32 = 0x5_0000;
const MS: u64 = 1_000_000;

/// At each new frame: halves the first two bins and writes them to FIFO 0 as 16-bit stereo.
const GP_PROGRAM: [u32; 18] = [
    0x0a8581, 0x00000f, // jclr #1,x:$ffffc5,halt
    0x08f485, 0x000002, // movep #2,x:$ffffc5
    0x60f400, 0x001400, // move #>$1400,r0
    0x064080, 0x00000a, // do #64,end
    0x56e000, // move x:(r0),a
    0x200022, // asr a
    0x565800, // end: move a,x:(r0)+
    0x08f494, 0x000000, // movep #0,x:$ffffd4
    0x08f496, 0x000001, // movep #1,x:$ffffd6
    0x08f484, 0x000001, // halt: movep #1,x:$ffffc4
    0x0c0000, // jmp 0
];
const GP_BLOCK: [u32; 7] = [0x4000, 0x403, 0x201, 0x1400, 0, 0, 0];

/// A loop of parallel moves and multiplications that never waits for a frame.
const BUSY: [u32; 9] = [0x300000, 0x340000, 0x06e883, 0x000007, 0xf098d2, 0x45d8cf, 0x21e760, 0x566000, 0x0c0000];

/// At each new frame: runs the DMA list at X:0.
const EP_PROGRAM: [u32; 11] = [0x0a8581, 0x000008, 0x08f485, 0x000002, 0x08f494, 0x000000, 0x08f496, 0x000001, 0x08f484, 0x000001, 0x0c0000];
/// 512 words of scratch memory at $3000 to X:$100, and from there to FIFO 0 as 16-bit samples.
const EP_BLOCKS: [[u32; 7]; 2] = [[7, 0x9e0, 512, 0x100, 0, 0x3000, 0xfff], [0x4000, 0x402, 512, 0x100, 0, 0, 0]];

const PCM16_MONO: u32 = 0x5000_0000;
const PCM16_STEREO: u32 = 0x5800_0000 | 1 << 16;
const ADPCM_MONO: u32 = 0xa000_0000;
const LOOP: u32 = 1 << 25;
const STREAM: u32 = 1 << 24;
const PERSIST: u32 = 1 << 23;
const MULTIPASS: u32 = 1 << 21;
const CLEAR_MIX: u32 = 1 << 26;

/// The first voice that is not a 3D one.
const FLAT: u32 = 64;

struct Rig {
    card: Card,
    ram: Ram,
    heard: Heard,
    now: u64,
}

impl Rig {
    /// The APU without DSP programs. Buffers lie in memory with their pages in reverse.
    fn new() -> Rig {
        let heard = Heard::default();
        let mut r = Rig { card: Card::new(Box::new(heard.clone())), ram: Ram(vec![0; RAM]), heard, now: 0 };
        r.card.set_master(Part::Apu, true);
        r.card.set_master(Part::Ac97, true);
        for (list, first, pages) in [
            (SAMPLE_PAGES, SAMPLES, 64),
            (GP_SCRATCH_PAGES, GP_SCRATCH, 4),
            (GP_RING_PAGES, GP_RING, 1),
            (EP_SCRATCH_PAGES, EP_SCRATCH, 4),
            (EP_RING_PAGES, EP_RING, 1),
        ] {
            for page in 0..pages {
                r.poke(list + page * 8, first + (pages - 1 - page) * PAGE);
            }
        }
        for (register, value) in [
            (reg::VPVADDR, VOICE_TABLE),
            (reg::VPSGEADDR, SAMPLE_PAGES),
            (reg::VPSSLADDR, SEGMENTS),
            (reg::FENADDR, NOTES),
            (reg::GPSADDR, GP_SCRATCH_PAGES),
            (reg::GPSMAXSGE, 3),
            (reg::GPFADDR, GP_RING_PAGES),
            (reg::EPSADDR, EP_SCRATCH_PAGES),
            (reg::EPSMAXSGE, 3),
            (reg::EPFADDR, EP_RING_PAGES),
            (reg::GPOFBASE0 + 4, RING),
            (reg::EPOFBASE0 + 4, RING),
            (reg::TVL2D, voice::NONE),
            (reg::TVL2D + 12, voice::NONE),
            (reg::TVL2D + 24, voice::NONE),
            (reg::SECTL, 8),
        ] {
            r.set(register, value);
        }
        r
    }

    /// The same with a GP program that plays the first two bins at half their level.
    fn with_gp() -> Rig {
        let mut r = Rig::new();
        r.program(GP, GP_SCRATCH, &GP_PROGRAM, &GP_BLOCK);
        r.listen(GP_RING);
        r
    }

    /// Starts a DSP, whose program lies in the last of the scratch memory's pages.
    fn program(&mut self, window: u32, scratch: u32, program: &[u32], blocks: &[u32]) {
        for (i, &word) in program.iter().enumerate() {
            self.poke(scratch + 3 * PAGE + i as u32 * 4, word);
        }
        for (i, &word) in blocks.iter().enumerate() {
            self.set(window + i as u32 * 4, word);
        }
        self.set(window + processor::RESET, 3);
    }

    /// Starts the AC'97 controller's PCM output on a ring.
    fn listen(&mut self, ring: u32) {
        for i in 0..32 {
            self.poke(DESCRIPTORS + i * 8, ring + i % 2 * RING / 2);
            self.poke(DESCRIPTORS + i * 8 + 4, RING / 4);
        }
        for (register, size, value) in [(0x110, 4, DESCRIPTORS), (0x115, 1, 31), (0x11b, 1, 1)] {
            self.card.ac97_write(register, size, value, &mut self.ram);
        }
    }

    fn poke(&mut self, address: u32, value: u32) {
        self.ram.write_phys(address, &value.to_le_bytes());
    }

    fn peek(&mut self, address: u32) -> u32 {
        pages::read_u32(&mut self.ram, address)
    }

    fn set(&mut self, register: u32, value: u32) {
        self.card.apu.write(register, value, &mut self.ram);
    }

    fn method(&mut self, method: u32, value: u32) {
        self.set(METHODS + method, value);
    }

    /// Writes bytes into the voices' sample memory.
    fn sample_bytes(&mut self, at: u32, bytes: &[u8]) {
        for (at, byte) in (at..).zip(bytes) {
            self.ram.write_phys(SAMPLES + (63 - at / PAGE) * PAGE + at % PAGE, &[*byte]);
        }
    }

    fn samples(&mut self, samples: impl IntoIterator<Item = i16>) {
        let bytes: Vec<u8> = samples.into_iter().flat_map(i16::to_le_bytes).collect();
        self.sample_bytes(0, &bytes);
    }

    /// Sets up a voice over `len` samples that goes to bin 0, at full volume.
    fn voice(&mut self, voice: u32, format: u32, len: u32) {
        self.method(0x2f8, voice);
        for (method, value) in [(0x300, 0), (0x304, format), (0x360, 0xffff_000f), (0x364, 0xffff_ffff), (0x368, 0xffff_ffff), (0x3dc, len - 1), (0x31c, 0xffff)] {
            self.method(method, value);
        }
    }

    /// Puts a voice on top of a list, 1 for the 2D one, and starts it without envelopes.
    fn start(&mut self, voice: u32, list: u32) {
        self.method(method::SET_ANTECEDENT_VOICE, list << 16);
        self.method(method::VOICE_ON, voice);
    }

    fn run(&mut self, ms: u64) {
        for _ in 0..ms {
            self.now += MS;
            sound::Card::run(&mut self.card, self.now, &mut self.ram);
        }
    }

    /// Runs the APU alone and returns a bin.
    fn bin(&mut self, bin: u32, frames: usize) -> Vec<f32> {
        let mut heard = Vec::new();
        for _ in 0..frames {
            assert_eq!(self.card.apu.frame(&mut self.ram), Progress::Ran);
            heard.extend((0..32).map(|i| (self.card.apu.read(GP + 0x5000 + (bin * 32 + i) * 4) << 8) as i32 as f32 / (1u32 << 31) as f32));
        }
        heard
    }

    fn heard(&self) -> Vec<[i16; 2]> {
        self.heard.0.lock().unwrap().clone()
    }
}

/// How strong the tone of `hz` is in 48 kHz samples: 1 for one at full level.
fn tone(samples: &[f32], hz: f32) -> f32 {
    let (sin, cos) = samples.iter().enumerate().fold((0.0, 0.0), |(sin, cos), (i, s)| {
        let angle = i as f64 * hz as f64 * std::f64::consts::TAU / 48_000.0;
        (sin + *s as f64 * angle.sin(), cos + *s as f64 * angle.cos())
    });
    (sin.hypot(cos) * 2.0 / samples.len() as f64) as f32
}

fn sine(hz: f32, rate: f32, len: usize) -> impl Iterator<Item = i16> {
    (0..len).map(move |i| ((i as f32 * hz / rate * std::f32::consts::TAU).sin() * 16384.0) as i16)
}

/// Writes what was heard to the file that `APU_WAV` names, to listen to it.
fn save_wav(frames: &[[i16; 2]]) {
    let Ok(path) = std::env::var("APU_WAV") else { return };
    let data: Vec<u8> = frames.as_flattened().iter().flat_map(|s| s.to_le_bytes()).collect();
    let words = |words: &[u32]| words.iter().flat_map(|w| w.to_le_bytes()).collect::<Vec<u8>>();
    let len = data.len() as u32;
    let header = [&b"RIFF"[..], &words(&[36 + len]), b"WAVEfmt ", &words(&[16, 2 << 16 | 1, 48_000, 192_000, 16 << 16 | 4]), b"data", &words(&[len])];
    std::fs::write(path, [&header.concat()[..], &data].concat()).unwrap();
}

#[test]
fn a_voice_is_heard_once_through_the_global_processor_and_the_codec() {
    let mut r = Rig::with_gp();
    r.samples((1..=1000).map(|i| i * 16));
    r.voice(FLAT, PCM16_MONO, 1000);
    r.start(FLAT, 1);
    r.run(40);
    let heard = r.heard();
    assert_eq!((0..1000).find(|&i| heard[i] != [(i as i16 + 1) * 8, 0]), None);
    assert!(heard[1000..].iter().all(|f| *f == [0; 2]), "it plays once");
    assert!((1870..=1920).contains(&heard.len()), "in real time: {}", heard.len());
}

#[test]
fn a_22050_hz_sine_comes_out_at_its_frequency_and_half_level() {
    let mut r = Rig::with_gp();
    r.samples(sine(441.0, 22_050.0, 22_050));
    r.voice(FLAT, PCM16_MONO, 22_050);
    r.method(0x300, 1 << 5);
    r.method(0x360, 0x000f_000f);
    let pitch = (4096.0 * (22_050f32 / 48_000.0).log2()).round() as i32;
    r.method(method::SET_VOICE_TAR_PITCH, (pitch as u32) << 16);
    r.start(FLAT, 1);
    r.run(300);
    let heard = r.heard();
    save_wav(&heard);
    for side in 0..2 {
        let samples: Vec<f32> = heard[480..12_480].iter().map(|f| f[side] as f32 / 32768.0).collect();
        assert!((tone(&samples, 441.0) - 0.25).abs() < 0.003, "{}", tone(&samples, 441.0));
        let power = samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32;
        assert!((power - 0.03125).abs() < 0.0003, "nothing but the tone: {power}");
    }
}

#[test]
fn output_that_starts_between_two_frames_plays_only_what_the_apu_has_written() {
    let mut r = Rig::new();
    r.program(GP, GP_SCRATCH, &GP_PROGRAM, &GP_BLOCK);
    r.run(2);
    r.set(reg::GPOFBASE0 + 8, 0);
    r.samples(0..20_000);
    r.voice(FLAT, PCM16_MONO, 20_000);
    r.start(FLAT, 1);
    r.listen(GP_RING);
    r.run(100);
    let left: Vec<i16> = r.heard().iter().map(|frame| frame[0]).collect();
    assert!(left.len() > 2 * RING as usize / 4 && left.windows(2).all(|pair| (0..=1).contains(&(pair[1] - pair[0]))));
}

#[test]
fn methods_choose_where_the_global_processor_writes() {
    let mut r = Rig::with_gp();
    r.method(method::SET_CURRENT_OUTBUF_SGE, 1);
    r.method(method::SET_CURRENT_OUTBUF_SGE_OFFSET, SAMPLES);
    r.set(reg::GPFMAXSGE, 1);
    r.method(method::SET_OUTBUF, PAGE);
    r.method(method::SET_OUTBUF + 4, 0x100);
    r.samples([0x4000; 1000]);
    r.voice(FLAT, PCM16_MONO, 1000);
    r.start(FLAT, 1);
    r.ram.0[SAMPLES as usize..][..0x200].fill(0x55);
    r.bin(0, 3);
    assert_eq!([0, 0xfc, 0x100].map(|at| r.peek(SAMPLES + at)), [0x2000, 0x2000, 0x5555_5555]);
}

#[test]
fn a_looped_voice_goes_on_from_its_loop_start() {
    let mut r = Rig::new();
    r.samples([1024, 2048, 3072, 4096]);
    r.voice(FLAT, PCM16_MONO | LOOP, 4);
    r.method(method::SET_VOICE_CFG_BUF_LBO, 2);
    r.start(FLAT, 1);
    let heard: Vec<f32> = r.bin(0, 1).iter().map(|s| s * 32.0).collect();
    assert_eq!(heard[..8], [1.0, 2.0, 3.0, 4.0, 3.0, 4.0, 3.0, 4.0]);
}

#[test]
fn stereo_voices_send_left_to_even_bins_and_right_to_odd_ones() {
    let mut r = Rig::new();
    r.samples([8192, -8192].repeat(64));
    r.voice(FLAT, PCM16_STEREO, 64);
    r.method(0x300, 1 << 5);
    r.method(0x360, 0x000f_000f);
    r.start(FLAT, 1);
    assert_eq!(r.bin(0, 1), [0.25; 32]);
    assert_eq!(r.bin(1, 1), [-0.25; 32]);
}

#[test]
fn volume_attenuates_by_a_64th_of_a_decibel_for_each_step() {
    let mut r = Rig::new();
    r.samples([16384; 64]);
    r.voice(FLAT, PCM16_MONO, 64);
    r.method(0x360, 0xffff_000f | 385 << 4);
    r.start(FLAT, 1);
    let level = r.bin(0, 1)[5];
    assert!((20.0 * (level * 2.0).log10() + 385.0 / 64.0).abs() < 0.001, "{level}");
}

#[test]
fn every_container_and_sample_size_plays_at_the_same_level() {
    let quarter: [(u32, &[u8]); 4] =
        [(0, &[0xa0]), (0x5000_0000, &[0, 0x20]), (0xe000_0000, &[0, 0, 0x20, 0x55]), (0xf000_0000, &[0, 0, 0, 0x20])];
    for (format, sample) in quarter {
        let mut r = Rig::new();
        r.sample_bytes(0, &sample.repeat(64));
        r.voice(FLAT, format, 64);
        r.start(FLAT, 1);
        assert_eq!(r.bin(0, 1), [0.25; 32], "{format:x}");
    }
}

#[test]
fn adpcm_voices_follow_the_ima_algorithm_across_blocks() {
    let mut r = Rig::new();
    let mut blocks = [0u8; 72];
    blocks[..4].copy_from_slice(&[0x00, 0x10, 0, 0]);
    blocks[4..6].copy_from_slice(&[0x77, 0x0f]);
    blocks[36..40].copy_from_slice(&[0x00, 0x20, 0, 0]);
    r.sample_bytes(0, &blocks);
    r.voice(FLAT, ADPCM_MONO, 128);
    r.start(FLAT, 1);
    let heard: Vec<i32> = r.bin(0, 4).iter().map(|s| (s * 32768.0) as i32).collect();
    assert_eq!(heard[..5], [4096, 4107, 4137, 4074, 4083]);
    assert_eq!(heard[64], 8192);
}

#[test]
fn a_streamed_voice_plays_both_lists_and_tells_when_each_is_done() {
    let mut r = Rig::new();
    for (segment, (level, len)) in [(8192i16, 16u32), (4096, 16), (-8192, 32)].into_iter().enumerate() {
        let at = SAMPLES + segment as u32 * 0x100;
        r.ram.write_phys(at, &level.to_le_bytes().repeat(len as usize));
        r.method(method::SET_CURRENT_SSL, segment as u32 / 2 * 0x40);
        r.method(method::SET_SSL_SEGMENT + segment as u32 % 2 * 8, at);
        r.method(method::SET_SSL_SEGMENT + segment as u32 % 2 * 8 + 4, len | 1 << 16);
    }
    r.voice(FLAT, PCM16_MONO | STREAM | PERSIST, 1);
    r.method(method::SET_VOICE_SSL_A, 2);
    r.method(method::SET_VOICE_SSL_B, 0x40 << 8 | 1);
    r.start(FLAT, 1);
    let status = |r: &mut Rig, list: u32| r.peek(NOTES + 16 * (2 + FLAT * 4 + list) + 12) >> 24;
    let first = r.bin(0, 1);
    assert_eq!((first[0], first[15], first[16], first[31]), (0.25, 0.25, 0.125, 0.125));
    assert_eq!(status(&mut r, 0), 1);
    assert_eq!(status(&mut r, 1), 0);
    r.method(method::SET_VOICE_SSL_A, 0);
    assert_eq!(r.bin(0, 1)[..28], [-0.25; 28]);
    assert_eq!(status(&mut r, 1), 1);
}

#[test]
fn a_voice_that_ends_notifies_the_guest_and_then_traps_as_idle() {
    let mut r = Rig::new();
    r.samples([0; 8]);
    r.voice(FLAT, PCM16_MONO, 8);
    r.start(FLAT, 1);
    r.set(reg::IEN, reg::GINT | reg::FEVINT | reg::FETINT);
    r.set(reg::FETFORCE1, method::IDLE_VOICE);
    r.bin(0, 1);
    assert_eq!(r.peek(NOTES + 16 * (2 + FLAT * 4) + 12), 0x0101_0000);
    assert_eq!(r.card.apu.read(reg::ISTS), reg::GINT | reg::FEVINT | reg::FENINT);
    r.set(reg::ISTS, reg::FEVINT | reg::FENINT);
    assert!(!r.card.apu.irq());
    r.bin(0, 1);
    assert!(r.card.apu.irq());
    assert_eq!(r.card.apu.read(reg::FEDECMETH), method::IDLE_VOICE);
    assert_eq!(r.card.apu.read(reg::FEDECPARAM), FLAT);
    r.method(method::VOICE_OFF, 3);
    assert_eq!(r.card.apu.read(reg::FEDECPARAM), FLAT, "the trap stays readable");
    assert_eq!(r.card.apu.frame(&mut r.ram), Progress::Waiting);
    r.set(reg::FECTL, 0);
    r.set(reg::ISTS, u32::MAX);
    assert!(!r.card.apu.irq());
}

#[test]
fn an_envelope_attacks_holds_decays_and_releases() {
    let mut r = Rig::new();
    r.samples([16384; 1]);
    r.voice(FLAT, PCM16_MONO | LOOP, 1);
    r.method(0x308, 1);
    r.method(0x30c, 0x80 << 24 | 1 << 12 | 1);
    r.method(0x36c, 1);
    r.method(method::SET_ANTECEDENT_VOICE, 1 << 16);
    r.method(method::VOICE_ON, phase::ATTACK << 28 | FLAT);
    let levels: Vec<f32> = r.bin(0, 70).chunks(32).map(|frame| frame[31] * 2.0).collect();
    assert_eq!(levels[0], 0.0);
    assert!((levels[8] - 0.5).abs() < 0.01, "{}", levels[8]);
    assert_eq!(levels[16..34], [1.0; 18]);
    assert!(levels[35] < 1.0);
    assert!((levels[69] - 128.0 / 255.0).abs() < 0.001, "{}", levels[69]);
    r.method(method::VOICE_RELEASE, FLAT);
    let levels: Vec<f32> = r.bin(0, 20).chunks(32).map(|frame| frame[31] * 2.0).collect();
    assert!(levels.is_sorted_by(|a, b| a >= b));
    assert_eq!(levels[17..], [0.0; 3]);
    assert_eq!(r.peek(VOICE_TABLE + FLAT * 0x80 + 0x54) >> 21 & 1, 0, "the voice is off");
}

#[test]
fn a_multipass_voice_plays_the_bin_that_others_filled_and_clears_it() {
    let mut r = Rig::new();
    r.samples([8192; 64]);
    r.voice(FLAT, PCM16_MONO, 64);
    r.method(0x300, 31);
    r.voice(FLAT + 1, PCM16_MONO | MULTIPASS | CLEAR_MIX | 31 << 16, 1);
    r.start(FLAT + 1, 3);
    r.start(FLAT, 3);
    assert_eq!(r.bin(0, 1), [0.25; 32]);
    assert_eq!(r.bin(31, 1), [0.0; 32]);
}

#[test]
fn the_low_pass_filter_keeps_low_tones_and_removes_high_ones() {
    for (hz, range) in [(200.0, 0.48..0.52), (12_000.0, 0.0..0.01)] {
        let mut r = Rig::new();
        r.samples(sine(hz, 48_000.0, 4800));
        r.voice(FLAT, PCM16_MONO, 4800);
        r.method(0x318, 1 << 16);
        let cutoff = (4096.0 * 0.13f32.log2()) as i16 as u16;
        r.method(0x374, 0x8000 << 16 | cutoff as u32);
        r.start(FLAT, 1);
        let level = tone(&r.bin(0, 140)[480..], hz);
        assert!(range.contains(&level), "{hz}: {level}");
    }
}

#[test]
fn a_3d_voice_reaches_the_far_ear_later() {
    let mut r = Rig::new();
    let mut click = [0i16; 512];
    click[100] = 16384;
    r.samples(click);
    r.method(method::SET_CURRENT_HRTF_ENTRY, 5);
    r.method(method::SET_HRIR, 0x7f7f);
    r.method(method::SET_HRIR_X, (10 * 512) << 16);
    r.method(method::SET_HRTF_SUBMIXES, 0x0908_0706);
    r.voice(0, PCM16_MONO, 512);
    r.method(method::SET_VOICE_TAR_HRTF, 5);
    r.method(0x360, 0x000f_000f);
    let peak = |samples: Vec<f32>| samples.iter().position(|s| (s - 0.5).abs() < 0.001);
    r.start(0, 2);
    let mut ears = [Vec::new(), Vec::new()];
    for _ in 0..5 {
        r.bin(6, 1);
        for (ear, heard) in ears.iter_mut().enumerate() {
            heard.extend((0..32).map(|i| (r.card.apu.read(GP + 0x5000 + ((6 + ear as u32) * 32 + i) * 4) << 8) as i32 as f32 / (1u32 << 31) as f32));
        }
    }
    let [left, right] = ears;
    assert_eq!((peak(left), peak(right)), (Some(110), Some(100)));
}

#[test]
fn the_encode_processor_writes_scratch_memory_to_its_fifo_every_eighth_frame() {
    let mut r = Rig::new();
    let page = EP_SCRATCH;
    for i in 0..512 {
        r.poke(page + i * 4, i << 8);
        r.poke(page + 0x800 + i * 4, 0);
    }
    r.program(EP, EP_SCRATCH, &EP_PROGRAM, EP_BLOCKS.as_flattened());
    r.poke(EP_SCRATCH, 0x7f_ff00);
    r.bin(0, 1);
    assert_eq!(r.card.apu.read(reg::EPOFBASE0 + 8), 0x400);
    r.bin(0, 7);
    assert_eq!(r.card.apu.read(reg::EPOFBASE0 + 8), 0x400);
    r.bin(0, 1);
    assert_eq!(r.card.apu.read(reg::EPOFBASE0 + 8), 0x800);
    assert_eq!(r.peek(EP_RING), 0x0001_7fff);
    assert_eq!(r.peek(EP_RING + 0x3fc), 0x01ff_01fe);
}

#[test]
fn a_program_that_sets_itself_up_first_still_handles_the_first_frame() {
    let mut r = Rig::new();
    let setup = [0x08f485, 0x000002]; // movep #2,x:$ffffc5
    let program: Vec<u32> = setup.into_iter().chain(EP_PROGRAM.iter().enumerate().map(|(i, &word)| if i == 1 { word + 2 } else { word })).collect();
    let (last, wait) = (program.len() - 1, 0x0c0002);
    let program: Vec<u32> = program.into_iter().enumerate().map(|(i, word)| if i == last { wait } else { word }).collect();
    r.program(EP, EP_SCRATCH, &program, EP_BLOCKS.as_flattened());
    r.bin(0, 1);
    assert_eq!(r.card.apu.read(reg::EPOFBASE0 + 8), 0x400);
}

#[test]
fn a_voice_under_change_holds_the_frame_for_a_few_milliseconds_only() {
    let mut r = Rig::with_gp();
    r.samples([8192; 4]);
    r.voice(FLAT, PCM16_MONO | LOOP, 4);
    r.start(FLAT, 1);
    r.run(2);
    let before = r.heard().len();
    r.method(method::VOICE_LOCK, 1);
    r.run(2);
    assert_eq!(r.heard().len(), before - before % 32 + 32);
    r.run(20);
    let heard = r.heard();
    assert!(heard.len() > before + 480);
    assert_eq!(*heard.last().unwrap(), [0; 2]);
}

#[test]
fn a_snapshot_goes_on_where_the_sound_was() {
    let play = |saved: bool| {
        let mut r = Rig::with_gp();
        r.samples(sine(700.0, 48_000.0, 4000));
        r.voice(FLAT, PCM16_MONO, 4000);
        r.method(0x318, 1 << 16);
        r.method(0x374, 0x4000_e000);
        r.method(method::SET_VOICE_TAR_PITCH, 0xf800 << 16);
        r.start(FLAT, 1);
        r.bin(0, 20);
        if saved {
            r.card = round_trip(&r.card);
        }
        r.bin(0, 20)
    };
    assert_eq!(play(true), play(false));
}

#[test]
fn nothing_the_guest_writes_upsets_the_apu() {
    let mut seed = 1u32;
    let mut random = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    for _ in 0..200 {
        let mut r = Rig::with_gp();
        for at in (0..RAM as u32 / 8).step_by(4) {
            let value = random();
            r.poke(VOICE_TABLE + at, value >> (value & 31));
        }
        for _ in 0..200 {
            let offset = [0x1000, 0x2000, 0x3000, METHODS, METHODS + 0x100, METHODS + 0x300, METHODS + 0x600, GP, GP + 0xa000, EP][random() as usize % 10];
            let value = random();
            r.set(offset + (random() & 0x3fc), value >> (random() & 31));
        }
        r.set(reg::SECTL, 8);
        r.set(reg::FECTL, 0);
        for list in 0..3 {
            r.set(reg::TVL2D + list * 12, random() & 0xff);
        }
        r.set(GP + processor::RESET, 3);
        r.set(EP + processor::RESET, 3);
        r.run(3);
    }
}

#[test]
#[ignore = "a measurement: run it alone with --ignored --nocapture"]
fn cost_of_a_second_of_sound() {
    let all: [(&str, u32, bool, &[u32]); 4] = [
        ("no voices", 0, false, &GP_PROGRAM),
        ("192 flat voices", 192, false, &GP_PROGRAM),
        ("64 3D voices", 64, true, &GP_PROGRAM),
        ("a GP program that never waits", 0, false, &BUSY),
    ];
    for (name, voices, in_3d, program) in all {
        let mut r = Rig::new();
        r.program(GP, GP_SCRATCH, program, &GP_BLOCK);
        r.samples(sine(441.0, 48_000.0, 40_000));
        for i in 0..voices {
            let voice = if in_3d { i } else { FLAT + i };
            r.voice(voice, PCM16_MONO | LOOP, 40_000);
            r.method(method::SET_VOICE_TAR_PITCH, 0xf800 << 16);
            r.method(0x318, 1 << 16);
            r.method(0x374, 0x4000_e000);
            r.method(method::SET_VOICE_TAR_HRTF, if in_3d { 5 } else { 0xffff });
            r.start(voice, 1);
        }
        let start = std::time::Instant::now();
        for _ in 0..1500 {
            r.card.apu.frame(&mut r.ram);
        }
        println!("{name}: {:.2} ms", start.elapsed().as_secs_f64() * 1e3);
    }
}
