//! The Intel 82801AA (ICH) AC'97 audio controller, PCI 8086:2415, with one
//! codec on its AC-link.
//!
//! Register behaviour follows QEMU's hw/audio/ac97.c (InnoTek Systemberatung
//! GmbH, from VirtualBox OSE; GPL-2.0-or-later) and the 82801AA datasheet,
//! section 5.17. The bus masters move data when [`Ac97::run`] is called,
//! all three at their sample rate in host time: PCM out into the host
//! output, which it keeps a fixed latency ahead of the speaker, and the two
//! inputs filled with silence. A [`sound::Worker`] calls it on its own thread.
//!
//! [`via`] has VIA's controller, which has other registers.

pub mod codec;
mod pcm;
pub mod via;

pub use codec::Codec;
pub use sound::{AudioOut, DmaMemory, NullOut};

pub const PCI_VENDOR: u16 = 0x8086;
pub const PCI_DEVICE: u16 = 0x2415;
/// The ICH2's AC'97 function (82801BA), register-compatible with the ICH through its I/O BARs.
pub const ICH2_PCI_DEVICE: u16 = 0x2445;
/// The ICH5's (82801EB), which also has both register blocks in memory BARs.
pub const ICH5_PCI_DEVICE: u16 = 0x24d5;
/// Multimedia device, audio.
pub const PCI_CLASS_CODE: u32 = 0x04_01_00;
/// Size of the mixer (NAM) I/O BAR, BAR 0.
pub const NAM_LEN: u16 = 256;
/// Size of the bus master (NABM) I/O BAR, BAR 1.
pub const NABM_LEN: u16 = 64;

/// The same on NVIDIA's controllers, which have a fourth bus master for S/PDIF.
pub const NVIDIA_NABM_LEN: u16 = 128;

/// Status register bits.
pub mod sr {
    pub const DCH: u16 = 1;
    pub const CELV: u16 = 2;
    pub const LVBCI: u16 = 4;
    pub const BCIS: u16 = 8;
    pub const FIFOE: u16 = 16;
}

/// Control register bits.
pub mod cr {
    pub const RPBM: u8 = 1;
    pub const RR: u8 = 2;
    pub const LVBIE: u8 = 4;
    pub const FEIE: u8 = 8;
    pub const IOCE: u8 = 16;
}

/// Buffer descriptor control bits.
pub const BD_IOC: u32 = 1 << 31;
pub const BD_BUP: u32 = 1 << 30;

/// Bus master register offsets within a channel's block.
pub mod bm {
    pub const BDBAR: u16 = 0x00;
    pub const CIV: u16 = 0x04;
    pub const LVI: u16 = 0x05;
    pub const SR: u16 = 0x06;
    pub const PICB: u16 = 0x08;
    pub const PIV: u16 = 0x0a;
    pub const CR: u16 = 0x0b;
}

/// Channel blocks in the NABM BAR.
pub const PCM_IN: u16 = 0x00;
pub const PCM_OUT: u16 = 0x10;
pub const MIC_IN: u16 = 0x20;
/// NVIDIA's S/PDIF output, by Linux's intel8x0.c.
pub const NVIDIA_DIGITAL_OUT: u16 = 0x70;
pub const GLOB_CNT: u16 = 0x2c;
pub const GLOB_STA: u16 = 0x30;
pub const CAS: u16 = 0x34;

const GC_CR: u32 = 2;
const GC_WR: u32 = 4;
const GC_VALID: u32 = 0x3f;
const GS_S0CR: u32 = 1 << 8;
const GS_INT: [u32; 4] = [1 << 5, 1 << 6, 1 << 7, 1 << 4];
const GS_WCLEAR: u32 = 1 << 15 | 1 << 11 | 1 << 10 | 1;
const GS_WRITABLE: u32 = 1 << 17 | 1 << 16;

const SR_WCLEAR: u16 = sr::FIFOE | sr::BCIS | sr::LVBCI;
const CR_KEPT_ON_RESET: u8 = cr::IOCE | cr::FEIE | cr::LVBIE;
const BDL_ENTRIES: u8 = 32;

#[derive(Default, snapshot::Snap)]
struct Channel {
    bdbar: u32,
    civ: u8,
    lvi: u8,
    sr: u16,
    picb: u16,
    piv: u8,
    cr: u8,
    bd_valid: bool,
    bd_addr: u32,
    bd_ctl: u32,
}

impl Channel {
    fn new() -> Self {
        Channel { sr: sr::DCH, ..Default::default() }
    }

    fn reset(&mut self) {
        *self = Channel { cr: self.cr & CR_KEPT_ON_RESET, ..Channel::new() };
    }

    fn running(&self) -> bool {
        self.cr & cr::RPBM != 0 && self.sr & sr::DCH == 0
    }

    fn irq(&self) -> bool {
        (self.sr & sr::LVBCI != 0 && self.cr & cr::LVBIE != 0)
            || (self.sr & sr::BCIS != 0 && self.cr & cr::IOCE != 0)
            || (self.sr & sr::FIFOE != 0 && self.cr & cr::FEIE != 0)
    }

    fn image(&self) -> [u8; 12] {
        let mut b = [0; 12];
        b[0..4].copy_from_slice(&self.bdbar.to_le_bytes());
        b[4] = self.civ;
        b[5] = self.lvi;
        b[6..8].copy_from_slice(&self.sr.to_le_bytes());
        b[8..10].copy_from_slice(&self.picb.to_le_bytes());
        b[10] = self.piv;
        b[11] = self.cr;
        b
    }

    fn fetch(&mut self, mem: &mut dyn DmaMemory) {
        let mut b = [0; 8];
        mem.read_phys(self.bdbar.wrapping_add(self.civ as u32 * 8), &mut b);
        self.bd_valid = true;
        self.bd_addr = u32::from_le_bytes(b[0..4].try_into().unwrap()) & !1;
        self.bd_ctl = u32::from_le_bytes(b[4..8].try_into().unwrap());
        self.picb = self.bd_ctl as u16;
    }

    fn advance(&mut self, mem: &mut dyn DmaMemory) {
        self.civ = self.piv;
        self.piv = (self.piv + 1) % BDL_ENTRIES;
        self.fetch(mem);
    }

    /// Moves up to `budget` bytes through the buffer descriptor list. `data`
    /// gets each guest buffer piece as (address, length). Returns the bytes moved.
    fn transfer(&mut self, mut budget: u32, loops: bool, mem: &mut dyn DmaMemory, data: &mut dyn FnMut(&mut dyn DmaMemory, u32, u32)) -> u32 {
        let mut moved = 0;
        for _ in 0..2 * BDL_ENTRIES {
            if !self.running() || budget < 2 {
                break;
            }
            if !self.bd_valid {
                self.fetch(mem);
            }
            if self.picb == 0 {
                if self.civ == self.lvi {
                    self.sr |= sr::DCH;
                    break;
                }
                self.sr &= !sr::CELV;
                self.advance(mem);
                continue;
            }
            let n = (self.picb as u32 * 2).min(budget & !1);
            data(mem, self.bd_addr, n);
            self.bd_addr = self.bd_addr.wrapping_add(n);
            self.picb -= (n / 2) as u16;
            budget -= n;
            moved += n;
            if self.picb == 0 {
                let mut new_sr = self.sr & !sr::CELV;
                if self.bd_ctl & BD_IOC != 0 {
                    new_sr |= sr::BCIS;
                }
                if self.civ == self.lvi && loops {
                    new_sr |= sr::LVBCI;
                    self.fetch(mem);
                } else if self.civ == self.lvi {
                    new_sr |= sr::LVBCI | sr::DCH | sr::CELV;
                } else {
                    self.advance(mem);
                }
                self.sr = new_sr;
            }
        }
        moved
    }
}

/// The channels without a connection to the host: the inputs get silence, and nothing is plugged into the S/PDIF output.
const UNHEARD: [usize; 3] = [0, 2, DIGITAL_OUT];
const DIGITAL_OUT: usize = 3;

#[derive(snapshot::Snap)]
pub struct Ac97 {
    pub codec: Codec,
    /// PCM in, PCM out, mic in and NVIDIA's S/PDIF output.
    ch: [Channel; 4],
    #[snap(skip)]
    nvidia: bool,
    /// The last valid buffer plays over and over instead of stopping its channel.
    #[snap(skip)]
    loops: bool,
    glob_cnt: u32,
    glob_sta: u32,
    cas: bool,
    #[snap(skip)]
    out: Box<dyn AudioOut>,
    /// Byte of a PCM out sample split across two buffers.
    carry: Vec<u8>,
    /// Host time that each channel in `UNHEARD` has run up to.
    unheard_ns: [Option<u64>; UNHEARD.len()],
    #[snap(skip)]
    pacer: sound::Pacer,
}

impl Ac97 {
    pub fn new(codec: codec::Model, out: Box<dyn AudioOut>) -> Self {
        Ac97 {
            codec: Codec::new(codec),
            ch: std::array::from_fn(|_| Channel::new()),
            nvidia: false,
            loops: false,
            glob_cnt: 0,
            glob_sta: 0,
            cas: false,
            out,
            carry: Vec::new(),
            unheard_ns: [None; _],
            pacer: sound::Pacer::default(),
        }
    }

    /// NVIDIA's controller, with a fourth bus master.
    pub fn nvidia(codec: codec::Model, out: Box<dyn AudioOut>) -> Self {
        Ac97 { nvidia: true, ..Ac97::new(codec, out) }
    }

    /// The Xbox's controller. Its kernel plays the boot sound from a ring that
    /// is a single buffer, and only clears the interrupt when that ends.
    pub fn xbox(out: Box<dyn AudioOut>) -> Self {
        Ac97 { loops: true, ..Ac97::nvidia(codec::Model::Wm9709, out) }
    }

    /// Plays into `out` from now on.
    pub fn plug_speakers(&mut self, out: Box<dyn AudioOut>) {
        self.out = out;
        self.pacer.restart();
    }

    /// Power-on reset. The codec is reset too: QEMU found that XP's driver
    /// reads the codec's vendor ID before it resets the codec itself.
    pub fn reset(&mut self) {
        for c in &mut self.ch {
            c.reset();
        }
        self.codec.reset();
        self.glob_cnt = 0;
        self.glob_sta = 0;
        self.cas = false;
        self.carry.clear();
        self.resync();
    }

    /// Restarts PCM out pacing at the next [`Ac97::run`], as after a
    /// restore whose host clock has nothing to do with the last run's.
    pub fn resync(&mut self) {
        self.pacer.restart();
        self.unheard_ns = [None; _];
    }

    /// The PCM out channel and codec state, for debugging.
    pub fn describe(&self) -> String {
        let c = &self.ch[1];
        format!(
            "ac97: po civ {} lvi {} piv {} sr {:#x} cr {:#x} picb {} bdbar {:#x} bd {:#x}/{:#x} | rate {} gain {:?} glob_cnt {:#x} irq {} | {}",
            c.civ,
            c.lvi,
            c.piv,
            c.sr,
            c.cr,
            c.picb,
            c.bdbar,
            c.bd_addr,
            c.bd_ctl,
            self.codec.dac_rate(),
            self.codec.out_gain(),
            self.glob_cnt,
            self.irq(),
            self.out.describe()
        )
    }

    /// Level of INTA#.
    pub fn irq(&self) -> bool {
        self.ch.iter().any(Channel::irq)
    }

    pub fn nam_read(&mut self, off: u16, size: u8) -> u32 {
        self.cas = false;
        match size {
            2 => self.codec.read(off as u8) as u32,
            _ => u32::MAX >> (32 - 8 * size as u32),
        }
    }

    pub fn nam_write(&mut self, off: u16, size: u8, v: u32) {
        self.cas = false;
        if size == 2 {
            self.codec.write(off as u8, v as u16);
        }
    }

    fn glob_sta(&self) -> u32 {
        let ints = (0..4).filter(|&i| self.ch[i].irq()).fold(0, |a, i| a | GS_INT[i]);
        self.glob_sta | GS_S0CR | ints
    }

    /// The channel with a register at `off`.
    fn channel(&self, off: u16) -> Option<usize> {
        match off {
            0..GLOB_CNT => Some((off >> 4) as usize),
            NVIDIA_DIGITAL_OUT..NVIDIA_NABM_LEN if self.nvidia => Some(DIGITAL_OUT),
            _ => None,
        }
    }

    fn nabm_byte(&mut self, off: u16) -> u8 {
        match off {
            GLOB_CNT..=0x2f => (self.glob_cnt >> (8 * (off - GLOB_CNT))) as u8,
            GLOB_STA..=0x33 => (self.glob_sta() >> (8 * (off - GLOB_STA))) as u8,
            CAS => std::mem::replace(&mut self.cas, true) as u8,
            _ => match self.channel(off) {
                Some(c) if off & 0xf < 12 => self.ch[c].image()[(off & 0xf) as usize],
                _ => 0xff,
            },
        }
    }

    pub fn nabm_read(&mut self, off: u16, size: u8) -> u32 {
        (0..size as u16).fold(0, |v, i| v | (self.nabm_byte(off + i) as u32) << (8 * i))
    }

    pub fn nabm_write(&mut self, off: u16, size: u8, v: u32, mem: &mut dyn DmaMemory) {
        let channel = self.channel(off);
        let reg = if channel.is_some() { off & 0xf } else { off };
        let c = &mut self.ch[channel.unwrap_or(0)];
        match (reg, size) {
            (bm::LVI, 1) => {
                if c.cr & cr::RPBM != 0 && c.sr & sr::DCH != 0 {
                    c.sr &= !(sr::DCH | sr::CELV);
                    c.advance(mem);
                }
                c.lvi = v as u8 % BDL_ENTRIES;
            }
            (bm::CR, 1) => {
                if v as u8 & cr::RR != 0 {
                    c.reset();
                } else {
                    c.cr = v as u8 & 0x1f;
                    if c.cr & cr::RPBM == 0 {
                        c.sr |= sr::DCH;
                    } else {
                        c.advance(mem);
                        c.sr &= !sr::DCH;
                    }
                }
                if let Some(slot) = UNHEARD.iter().position(|&c| Some(c) == channel) {
                    self.unheard_ns[slot] = None;
                }
            }
            (bm::SR, 1 | 2) => c.sr &= !(v as u16 & SR_WCLEAR),
            (bm::BDBAR, 4) => c.bdbar = v & !7,
            (GLOB_CNT, 4) => {
                if v & (GC_WR | GC_CR) == 0 {
                    self.glob_cnt = v & GC_VALID;
                }
            }
            (GLOB_STA, 4) => {
                self.glob_sta &= !(v & GS_WCLEAR);
                self.glob_sta = (self.glob_sta & !GS_WRITABLE) | (v & GS_WRITABLE);
            }
            _ => {}
        }
        if !self.ch[1].running() {
            self.pacer.restart();
        }
    }

    /// Runs the bus masters up to host time `now_ns`.
    pub fn run(&mut self, now_ns: u64, mem: &mut dyn DmaMemory) {
        let due = self.output_due(now_ns);
        self.play(due, mem);
        self.run_unheard(now_ns, mem);
    }

    /// Runs the bus masters whose samples nobody hears up to host time `now_ns`.
    pub fn run_unheard(&mut self, now_ns: u64, mem: &mut dyn DmaMemory) {
        for (slot, i) in UNHEARD.into_iter().enumerate() {
            let rate = match i {
                0 => self.codec.adc_rate() as u64,
                DIGITAL_OUT => 48_000,
                _ => self.codec.mic_rate() as u64,
            };
            if !self.ch[i].running() || rate == 0 {
                self.unheard_ns[slot] = None;
                continue;
            }
            let since = *self.unheard_ns[slot].get_or_insert(now_ns);
            let frames = now_ns.saturating_sub(since) * rate / 1_000_000_000;
            if frames == 0 {
                continue;
            }
            self.unheard_ns[slot] = Some(since + frames * 1_000_000_000 / rate);
            let frame_bytes = if i == 2 { 2 } else { 4 };
            let budget = (frames * frame_bytes).min(u32::MAX as u64) as u32;
            self.ch[i].transfer(budget, self.loops, mem, &mut |mem, addr, len| {
                if i != DIGITAL_OUT {
                    pcm::fill(mem, addr, len, 0)
                }
            });
        }
    }

    /// Whether PCM out has samples to play.
    pub fn playing(&self) -> bool {
        self.ch[1].running() && self.codec.dac_rate() != 0
    }

    /// Frames that the host output needs from PCM out at host time `now_ns`.
    pub fn output_due(&mut self, now_ns: u64) -> u32 {
        if !self.playing() {
            self.pacer.restart();
            return 0;
        }
        self.pacer.due(now_ns, self.codec.dac_rate(), &*self.out) as u32
    }

    /// Plays the next `frames` of PCM out.
    pub fn play(&mut self, frames: u32, mem: &mut dyn DmaMemory) {
        if frames == 0 || !self.playing() {
            return;
        }
        let rate = self.codec.dac_rate();
        let gain = self.codec.out_gain();
        let (out, carry) = (&mut *self.out, &mut self.carry);
        let budget = (frames * 4).saturating_sub(carry.len() as u32);
        self.ch[1].transfer(budget, self.loops, mem, &mut |mem, addr, len| pcm::play(out, carry, pcm::Format::STEREO_16, rate, gain, mem, addr, len));
        if !self.ch[1].running() {
            self.pacer.restart();
        }
    }
}

impl sound::Card for Ac97 {
    fn run(&mut self, now_ns: u64, mem: &mut dyn DmaMemory) {
        Ac97::run(self, now_ns, mem)
    }

    fn irq(&self) -> bool {
        Ac97::irq(self)
    }
}

#[cfg(test)]
mod tests;
