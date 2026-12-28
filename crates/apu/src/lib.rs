//! The audio processing unit (APU) of the Xbox's MCPX south bridge, PCI
//! 10de:01b0: a voice processor that mixes up to 256 voices into 32 bins, a
//! global processor (GP) that makes speaker channels of the bins and an encode
//! processor (EP) that writes the final output into guest memory. From there
//! the board's AC'97 controller plays it; [`Card`] has both.
//!
//! The registers and the order of events follow xemu's hw/xbox/mcpx/apu
//! (espes, Jannik Vogel, Matt Borgerson; LGPL-2.0-or-later).

mod adpcm;
mod card;
mod dsp;
mod filter;
mod pages;
mod processor;
mod reg;
mod voice;

pub use card::{Card, Lines, Part};
pub use sound::{AudioOut, DmaMemory, NullOut};

use processor::Processor;
use reg::Registers;
use snapshot::Snap;
use voice::{AMPLITUDE, Done, FILTER, Mixer, State, VOICES, Voice, fields, phase};

pub const PCI_VENDOR: u16 = 0x10de;
pub const PCI_DEVICE: u16 = 0x01b0;
pub const PCI_REVISION: u8 = 0xb1;
/// Multimedia device, audio.
pub const PCI_CLASS_CODE: u32 = 0x04_01_00;
/// Size of the register window, BAR 0.
pub const BAR_LEN: u32 = 0x8_0000;

/// Samples of a frame, the unit in which everything runs, at 48 kHz.
pub const FRAME: usize = 32;
const BINS: usize = 32;
type Stereo = [f32; 2];

/// Clock cycles of a DSP during a frame, at 160 MHz.
const FRAME_CYCLES: i64 = 160_000_000 / (48_000 / FRAME as i64);
/// The encode processor works on this many frames at once.
const ENCODE_FRAMES: u32 = 8;

/// Runs that a frame waits at most for the guest to let go of a voice or to handle a trap.
const PATIENCE: u32 = 4;

/// Notifications lie behind two that belong to no voice, four for each voice.
const NOTIFICATIONS: u32 = 2;

mod method {
    pub const FREE: u32 = 0x10;
    pub const SET_ANTECEDENT_VOICE: u32 = 0x120;
    pub const VOICE_ON: u32 = 0x124;
    pub const VOICE_OFF: u32 = 0x128;
    pub const VOICE_RELEASE: u32 = 0x12c;
    pub const VOICE_PAUSE: u32 = 0x140;
    pub const SET_CURRENT_HRTF_ENTRY: u32 = 0x160;
    pub const SET_CURRENT_SSL: u32 = 0x190;
    pub const SET_SUBMIX_HEADROOM: u32 = 0x200;
    pub const SET_HRTF_HEADROOM: u32 = 0x280;
    pub const SET_HRTF_SUBMIXES: u32 = 0x2c0;
    pub const SET_CURRENT_VOICE: u32 = 0x2f8;
    pub const VOICE_LOCK: u32 = 0x2fc;
    /// The methods that set a word of the current voice are here, in the order of its words.
    pub const SET_VOICE: u32 = 0x300;
    pub const SET_VOICE_TAR_HRTF: u32 = 0x31c;
    pub const SET_VOICE_SSL_A: u32 = 0x320;
    pub const SET_VOICE_SSL_B: u32 = 0x35c;
    pub const SET_VOICE_TAR_PITCH: u32 = 0x37c;
    pub const SET_VOICE_CFG_BUF_BASE: u32 = 0x3a0;
    pub const SET_VOICE_CFG_BUF_LBO: u32 = 0x3a4;
    pub const SET_VOICE_BUF_CBO: u32 = 0x3d8;
    pub const SET_VOICE_CFG_BUF_EBO: u32 = 0x3dc;
    pub const SET_HRIR: u32 = 0x400;
    pub const SET_HRIR_X: u32 = 0x43c;
    pub const SET_SSL_SEGMENT: u32 = 0x600;
    pub const SET_CURRENT_INBUF_SGE: u32 = 0x804;
    pub const SET_CURRENT_INBUF_SGE_OFFSET: u32 = 0x808;
    /// Base and length of the global processor's four output FIFOs.
    pub const SET_OUTBUF: u32 = 0x1000;
    pub const SET_CURRENT_OUTBUF_SGE: u32 = 0x1800;
    pub const SET_CURRENT_OUTBUF_SGE_OFFSET: u32 = 0x1808;
    /// What the setup engine sends the front end for a voice in a list that does not play.
    pub const IDLE_VOICE: u32 = 0x8000;
}

/// What became of a frame that was to run.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Progress {
    Ran,
    /// The guest has the APU stopped.
    Off,
    /// The guest is about to change something that the frame needs.
    Waiting,
}

/// The APU.
#[derive(Snap)]
pub struct Apu {
    regs: Registers,
    states: Vec<State>,
    locked: [bool; VOICES],
    mixer: Mixer,
    hrtf_entry: u32,
    segment_base: u32,
    /// The page table entries that the next addresses go to, for input and output buffers.
    entries: [u32; 2],
    global: Processor,
    encode: Processor,
    /// Frames until the encode processor runs.
    encode_in: u32,
    #[snap(skip)]
    waited: u32,
    #[snap(skip)]
    bytes: Vec<u8>,
    #[snap(skip)]
    samples: Vec<Stereo>,
}

impl Default for Apu {
    fn default() -> Self {
        Apu::new()
    }
}

impl Apu {
    pub fn new() -> Apu {
        Apu {
            regs: Registers::new(),
            states: (0..VOICES).map(|_| State::default()).collect(),
            locked: [false; VOICES],
            mixer: Mixer::new(),
            hrtf_entry: 0,
            segment_base: 0,
            entries: [0; 2],
            global: Processor::global(),
            encode: Processor::encode(),
            encode_in: 0,
            waited: 0,
            bytes: Vec::new(),
            samples: Vec::new(),
        }
    }

    /// Level of the interrupt line.
    pub fn irq(&self) -> bool {
        let enabled = self.regs.get(reg::IEN);
        enabled & reg::GINT != 0 && self.regs.get(reg::ISTS) & enabled & !reg::GINT != 0
    }

    fn raise(&mut self, interrupts: u32) {
        self.regs.set(reg::ISTS, self.regs.get(reg::ISTS) | interrupts);
    }

    fn trapped(&self) -> bool {
        self.regs.get(reg::FECTL) & reg::METHOD_MODE == reg::TRAPPED
    }

    /// Reads the 32-bit register at `offset` of BAR 0.
    pub fn read(&self, offset: u32) -> u32 {
        match offset {
            reg::ISTS => self.regs.get(reg::ISTS) & !reg::GINT | self.irq() as u32,
            0..reg::LEN => self.regs.get(offset),
            0x2_0000..0x3_0000 => {
                if offset & 0xffff == method::FREE {
                    0x80
                } else {
                    0
                }
            }
            0x3_0000..0x4_0000 => self.global.read(offset & 0xffff),
            0x5_0000..0x6_0000 => self.encode.read(offset & 0xffff),
            _ => 0,
        }
    }

    pub fn write(&mut self, offset: u32, value: u32, mem: &mut dyn DmaMemory) {
        match offset {
            reg::ISTS => {
                self.regs.set(reg::ISTS, self.regs.get(reg::ISTS) & !value);
                if self.trapped() {
                    self.raise(reg::FETINT);
                }
            }
            reg::FECTL => {
                self.regs.set(reg::FECTL, value);
                if self.trapped() {
                    self.raise(reg::FETINT);
                }
            }
            reg::FEMEMDATA => {
                mem.write_phys(self.regs.get(reg::FEMEMADDR), &value.to_le_bytes());
                self.regs.set(offset, value);
            }
            0..reg::LEN => self.regs.set(offset, value),
            0x2_0000..0x3_0000 => self.method(offset & 0xffff, value, mem),
            0x3_0000..0x4_0000 => self.global.write(offset & 0xffff, value, &mut self.regs, mem),
            0x5_0000..0x6_0000 => {
                if offset & 0xffff == processor::RESET {
                    self.encode_in = 0;
                }
                self.encode.write(offset & 0xffff, value, &mut self.regs, mem);
            }
            _ => {}
        }
    }

    fn method(&mut self, method: u32, value: u32, mem: &mut dyn DmaMemory) {
        if !self.trapped() {
            self.regs.set(reg::FEDECMETH, method);
            self.regs.set(reg::FEDECPARAM, value);
        }
        let current = self.regs.get(reg::FECV);
        match method {
            method::SET_ANTECEDENT_VOICE => self.regs.set(reg::FEAV, value),
            method::VOICE_ON => self.voice_on(value, mem),
            method::VOICE_OFF => {
                let handle = value & 0xffff;
                let mut done = [false; 2];
                if let Some(state) = self.states.get(handle as usize) {
                    let mut voice = Voice::load(handle, &self.regs, mem);
                    voice::stop(&mut voice, state, &mut done);
                    voice.store(mem);
                    self.notify(handle, done, mem);
                }
            }
            method::VOICE_RELEASE => self.change(value & 0xffff, mem, |voice| {
                voice.start(&AMPLITUDE, phase::RELEASE);
                voice.start(&FILTER, phase::RELEASE);
            }),
            method::VOICE_PAUSE => self.change(value & 0xffff, mem, |voice| voice.set(fields::PAUSED, value >> 18 & 1)),
            method::SET_CURRENT_HRTF_ENTRY => self.hrtf_entry = value & 0xffff,
            method::SET_CURRENT_SSL => self.segment_base = value & 0x3f_ffc0,
            method::SET_SUBMIX_HEADROOM..0x280 => self.mixer.headroom[(method - method::SET_SUBMIX_HEADROOM) as usize / 4] = value as u8 & 7,
            method::SET_HRTF_HEADROOM => self.mixer.hrtf_headroom = value as u8 & 7,
            method::SET_HRTF_SUBMIXES => self.mixer.hrtf_bins = value.to_le_bytes().map(|bin| bin & 0x1f),
            method::SET_CURRENT_VOICE => self.regs.set(reg::FECV, value),
            method::VOICE_LOCK => {
                if let Some(locked) = self.locked.get_mut(current as usize) {
                    *locked = value & 1 != 0;
                }
            }
            method::SET_VOICE_TAR_HRTF => {
                let handle = value & 0xffff;
                self.change(current, mem, |voice| voice.set(fields::HRTF, handle));
                if let (Some(state), Some(response)) = (self.states.get_mut(current as usize), self.mixer.responses.get(handle as usize)) {
                    state.hrtf.aim(response);
                }
            }
            method::SET_VOICE_SSL_A | method::SET_VOICE_SSL_B => {
                if let Some(state) = self.states.get_mut(current as usize) {
                    let list = (method == method::SET_VOICE_SSL_B) as usize;
                    state.stream.base[list] = value >> 8;
                    state.stream.count[list] = value & 0xff;
                }
            }
            method::SET_VOICE_TAR_PITCH => self.change(current, mem, |voice| voice.set(fields::PITCH, value >> 16)),
            method::SET_VOICE_CFG_BUF_BASE => self.change(current, mem, |voice| voice.set(fields::BASE, value)),
            method::SET_VOICE_CFG_BUF_LBO => self.change(current, mem, |voice| voice.set(fields::LOOP_START, value)),
            method::SET_VOICE_BUF_CBO => self.change(current, mem, |voice| voice.set(fields::POSITION, value)),
            method::SET_VOICE_CFG_BUF_EBO => self.change(current, mem, |voice| voice.set(fields::END, value)),
            method::SET_VOICE..=0x318 | 0x360..=0x36c | 0x374 | 0x378 => {
                let word = (method - method::SET_VOICE) as usize / 4;
                self.change(current, mem, |voice| voice.set(voice::Field { word, mask: u32::MAX }, value));
            }
            method::SET_HRIR..=method::SET_HRIR_X => self.set_response((method - method::SET_HRIR) as usize / 4 * 2, value),
            method::SET_SSL_SEGMENT..0x800 => {
                let list = self.regs.get(reg::VPSSLADDR).wrapping_add(self.segment_base * 8);
                mem.write_phys(list.wrapping_add(method - method::SET_SSL_SEGMENT), &value.to_le_bytes());
            }
            method::SET_CURRENT_INBUF_SGE => self.entries[0] = value,
            method::SET_CURRENT_OUTBUF_SGE => self.entries[1] = value,
            method::SET_CURRENT_INBUF_SGE_OFFSET => self.set_page(reg::VPSGEADDR, self.entries[0], value, mem),
            method::SET_CURRENT_OUTBUF_SGE_OFFSET => self.set_page(reg::GPFADDR, self.entries[1], value, mem),
            method::SET_OUTBUF..0x1020 => {
                let fifo = reg::GPOFBASE0 + (method - method::SET_OUTBUF) / 8 * 0x10;
                let value = value & 0x7f_ff00;
                match method & 4 {
                    0 => self.regs.set(fifo, value),
                    _ => self.regs.set(fifo + 4, self.regs.get(fifo) + value),
                }
            }
            method::IDLE_VOICE if self.regs.get(reg::FETFORCE1) & method::IDLE_VOICE != 0 => {
                let control = self.regs.get(reg::FECTL) & !(reg::METHOD_MODE | reg::TRAP_REASON);
                self.regs.set(reg::FECTL, control | reg::TRAPPED | reg::TRAP_REQUESTED);
                self.raise(reg::FETINT);
            }
            _ => {}
        }
    }

    /// Sets the page that an entry of a page table names.
    fn set_page(&self, table: u32, entry: u32, page: u32, mem: &mut dyn DmaMemory) {
        let address = self.regs.get(table).wrapping_add(entry.wrapping_mul(8));
        mem.write_phys(address, &(page & 0xffff_f000).to_le_bytes());
    }

    fn change(&self, handle: u32, mem: &mut dyn DmaMemory, change: impl FnOnce(&mut Voice)) {
        if (handle as usize) < VOICES {
            let mut voice = Voice::load(handle, &self.regs, mem);
            change(&mut voice);
            voice.store(mem);
        }
    }

    /// Links a voice into a list and starts it.
    fn voice_on(&mut self, value: u32, mem: &mut dyn DmaMemory) {
        let handle = value & 0xffff;
        let Some(state) = self.states.get_mut(handle as usize) else { return };
        state.restart();
        let antecedent = self.regs.get(reg::FEAV);
        let next = match antecedent >> 16 & 3 {
            0 => {
                let mut next = voice::NONE;
                self.change(antecedent & 0xffff, mem, |before| {
                    next = before.get(fields::NEXT);
                    before.set(fields::NEXT, handle);
                });
                next
            }
            list => {
                let top = reg::TVL2D + (list - 1) * 12;
                let next = self.regs.get(top);
                self.regs.set(top, handle);
                next
            }
        };
        self.change(handle, mem, |voice| {
            voice.set(fields::NEXT, next);
            voice.set(fields::POSITION, 0);
            voice.start(&AMPLITUDE, value >> 28);
            voice.start(&FILTER, value >> 24 & 15);
            voice.set(fields::ACTIVE, 1);
        });
    }

    /// Sets two taps of the current HRTF entry, or the last one with the delay between the ears.
    fn set_response(&mut self, tap: usize, value: u32) {
        let Some(response) = self.mixer.responses.get_mut(self.hrtf_entry as usize) else { return };
        let bytes = value.to_le_bytes().map(|b| b as i8 as f32 / 128.0);
        for (side, taps) in response.taps.iter_mut().enumerate() {
            taps[tap] = bytes[side];
            if let Some(next) = taps.get_mut(tap + 1) {
                *next = bytes[2 + side];
            }
        }
        if tap + 1 == filter::TAPS {
            response.delay = (value >> 16) as i16 as f32 / 512.0;
        }
    }

    /// Tells the guest what voice `handle` finished.
    fn notify(&mut self, handle: u32, done: Done, mem: &mut dyn DmaMemory) {
        for (list, _) in done.into_iter().enumerate().filter(|(_, done)| *done) {
            const SUCCESS: u8 = 1;
            let at = 16 * (NOTIFICATIONS + handle * 4 + list as u32);
            mem.write_phys(self.regs.get(reg::FENADDR).wrapping_add(at + 14), &[1, SUCCESS]);
            self.raise(reg::FEVINT | reg::FENINT);
        }
    }

    /// The state of the front end and the lists, for debugging.
    pub fn describe(&self) -> String {
        let regs = |offsets: &[u32]| offsets.iter().map(|&at| format!(" {at:x}={:x}", self.regs.get(at))).collect::<String>();
        let front = regs(&[reg::ISTS, reg::IEN, reg::FECTL, reg::FEDECMETH, reg::FEDECPARAM, reg::SECTL, reg::XGSCNT]);
        let lists = regs(&[reg::TVL2D, reg::TVL2D + 12, reg::TVL2D + 24]);
        format!("{front} lists{lists} gp {} ep {}", self.global.describe(), self.encode.describe())
    }

    /// Runs the APU for [`FRAME`] samples.
    fn frame(&mut self, mem: &mut dyn DmaMemory) -> Progress {
        if self.regs.get(reg::SECTL) & reg::COUNTER_MODE == 0 {
            return Progress::Off;
        }
        if self.regs.get(reg::FECTL) & reg::HALTED != 0 {
            return self.wait();
        }
        let lists: [Vec<u32>; 3] = std::array::from_fn(|list| self.voices(list as u32, mem));
        let locked = lists.iter().flatten().any(|&handle| self.locked[handle as usize]);
        if locked && self.waited < PATIENCE {
            return self.wait();
        }
        self.waited = if locked { PATIENCE } else { 0 };
        let mut bins = [[0.0; FRAME]; BINS];
        for &handle in lists.iter().flatten() {
            if self.locked[handle as usize] {
                continue;
            }
            if !Voice::load(handle, &self.regs, mem).active() {
                self.idle(handle, mem);
                continue;
            }
            let mut processor = voice::Processor {
                regs: &self.regs,
                mem,
                mixer: &self.mixer,
                bytes: &mut self.bytes,
                samples: &mut self.samples,
            };
            let done = processor.play(handle as usize, &mut self.states[handle as usize], &mut bins);
            self.notify(handle, done, mem);
        }
        self.mix(&bins, mem);
        self.regs.set(reg::XGSCNT, self.regs.get(reg::XGSCNT).wrapping_add(FRAME as u32));
        Progress::Ran
    }

    fn wait(&mut self) -> Progress {
        self.waited += 1;
        if self.waited > PATIENCE { Progress::Off } else { Progress::Waiting }
    }

    /// The voices of a list from its top.
    fn voices(&mut self, list: u32, mem: &mut dyn DmaMemory) -> Vec<u32> {
        let registers = reg::TVL2D + list * 12;
        let mut voices = Vec::new();
        let mut handle = self.regs.get(registers) & 0xffff;
        while (handle as usize) < VOICES && voices.len() < VOICES {
            voices.push(handle);
            handle = Voice::load(handle, &self.regs, mem).get(fields::NEXT);
        }
        self.regs.set(registers + 4, handle);
        self.regs.set(registers + 8, handle);
        voices
    }

    fn idle(&mut self, handle: u32, mem: &mut dyn DmaMemory) {
        if !self.trapped() && self.regs.get(reg::FETFORCE1) & method::IDLE_VOICE != 0 {
            self.method(method::IDLE_VOICE, handle, mem);
        }
    }

    /// Gives the voices' bins to the global processor, and runs it and the encode processor.
    fn mix(&mut self, bins: &voice::Bins, mem: &mut dyn DmaMemory) {
        for (word, sample) in self.global.mixbuf().iter_mut().zip(bins.as_flattened()) {
            *word = (sample * 8_388_608.0).clamp(-8_388_608.0, 8_388_607.0) as i32 as u32 & 0xff_ffff;
        }
        if self.global.running() {
            self.global.frame(FRAME_CYCLES, &mut self.regs, mem);
        }
        if self.encode_in == 0 {
            self.encode_in = ENCODE_FRAMES;
            if self.encode.running() {
                self.encode.frame(FRAME_CYCLES * ENCODE_FRAMES as i64, &mut self.regs, mem);
            }
        }
        self.encode_in -= 1;
    }
}

#[cfg(test)]
mod tests;
