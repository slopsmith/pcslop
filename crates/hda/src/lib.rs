//! The Intel 82801GB (ICH7) High Definition Audio controller, PCI 8086:27d8,
//! with one codec on its link.
//!
//! Register behaviour follows the Intel High Definition Audio Specification
//! 1.0a, the ICH7 datasheet, section 17, and QEMU's hw/audio/intel-hda.c
//! (Gerd Hoffmann, Red Hat; GPL-2.0-or-later). The stream DMA engines move
//! data when [`Hda::run`] is called, each at its sample rate in host time:
//! the output stream the codec's DACs play feeds the host output, which it
//! keeps a fixed latency ahead of the speaker; other output streams are read
//! and dropped, and input streams are filled with silence.

pub mod codec;

pub use codec::Codec;
use sound::{AudioOut, Clocked, DmaMemory, Pacer};

pub const PCI_VENDOR: u16 = 0x8086;
pub const PCI_DEVICE: u16 = 0x27d8;
/// Multimedia device, HD Audio.
pub const PCI_CLASS_CODE: u32 = 0x04_03_00;
pub const PCI_REVISION: u8 = 0x01;
/// Size of the memory BAR, BAR 0.
pub const MMIO_LEN: u32 = 0x4000;
/// HDCTL in PCI configuration space; bit 0 selects HD Audio over AC'97.
pub const PCI_HDCTL: usize = 0x40;
/// TCSEL in PCI configuration space, the traffic class Linux programs.
pub const PCI_TCSEL: usize = 0x44;

pub mod reg {
    pub const GCAP: u32 = 0x00;
    pub const VMIN: u32 = 0x02;
    pub const VMAJ: u32 = 0x03;
    pub const OUTPAY: u32 = 0x04;
    pub const INPAY: u32 = 0x06;
    pub const GCTL: u32 = 0x08;
    pub const WAKEEN: u32 = 0x0c;
    pub const STATESTS: u32 = 0x0e;
    pub const GSTS: u32 = 0x10;
    pub const INTCTL: u32 = 0x20;
    pub const INTSTS: u32 = 0x24;
    pub const WALCLK: u32 = 0x30;
    pub const SSYNC: u32 = 0x34;
    pub const CORBLBASE: u32 = 0x40;
    pub const CORBUBASE: u32 = 0x44;
    pub const CORBWP: u32 = 0x48;
    pub const CORBRP: u32 = 0x4a;
    pub const CORBCTL: u32 = 0x4c;
    pub const CORBSTS: u32 = 0x4d;
    pub const CORBSIZE: u32 = 0x4e;
    pub const RIRBLBASE: u32 = 0x50;
    pub const RIRBUBASE: u32 = 0x54;
    pub const RIRBWP: u32 = 0x58;
    pub const RINTCNT: u32 = 0x5a;
    pub const RIRBCTL: u32 = 0x5c;
    pub const RIRBSTS: u32 = 0x5d;
    pub const RIRBSIZE: u32 = 0x5e;
    pub const ICOI: u32 = 0x60;
    pub const IRII: u32 = 0x64;
    pub const ICIS: u32 = 0x68;
    pub const DPLBASE: u32 = 0x70;
    pub const DPUBASE: u32 = 0x74;
    /// Stream descriptor n starts at SD0 + n * SD_LEN: input streams 0-3,
    /// then output streams 4-7.
    pub const SD0: u32 = 0x80;
    pub const SD_LEN: u32 = 0x20;
    /// Read-only aliases of WALCLK and each stream's LPIB.
    pub const ALIAS: u32 = 0x2000;
}

/// Register offsets within a stream descriptor.
pub mod sd {
    pub const CTL: u32 = 0x00;
    pub const STS: u32 = 0x03;
    pub const LPIB: u32 = 0x04;
    pub const CBL: u32 = 0x08;
    pub const LVI: u32 = 0x0c;
    pub const FIFOW: u32 = 0x0e;
    pub const FIFOS: u32 = 0x10;
    pub const FMT: u32 = 0x12;
    pub const BDPL: u32 = 0x18;
    pub const BDPU: u32 = 0x1c;
}

/// Stream descriptor control bits.
pub mod ctl {
    pub const SRST: u32 = 1 << 0;
    pub const RUN: u32 = 1 << 1;
    pub const IOCE: u32 = 1 << 2;
    pub const FEIE: u32 = 1 << 3;
    pub const DEIE: u32 = 1 << 4;
    pub const STRM_SHIFT: u32 = 20;
}

/// Stream descriptor status bits.
pub mod sts {
    pub const BCIS: u8 = 1 << 2;
    pub const FIFOE: u8 = 1 << 3;
    pub const DESE: u8 = 1 << 4;
    pub const FIFORDY: u8 = 1 << 5;
}

pub const GCTL_CRST: u32 = 1 << 0;
pub const GCTL_FCNTRL: u32 = 1 << 1;
pub const GCTL_UNSOL: u32 = 1 << 8;
pub const INT_CIE: u32 = 1 << 30;
pub const INT_GIE: u32 = 1 << 31;
pub const CORBCTL_RUN: u8 = 1 << 1;
pub const CORBRP_RST: u16 = 1 << 15;
pub const RIRBWP_RST: u16 = 1 << 15;
pub const RIRBCTL_RINTCTL: u8 = 1 << 0;
pub const RIRBCTL_DMAEN: u8 = 1 << 1;
pub const RIRBCTL_OIC: u8 = 1 << 2;
pub const RIRBSTS_RINTFL: u8 = 1 << 0;
pub const RIRBSTS_RIRBOIS: u8 = 1 << 2;
pub const ICIS_ICB: u16 = 1 << 0;
pub const ICIS_IRV: u16 = 1 << 1;
pub const DPLBASE_ENABLE: u32 = 1;
/// Buffer descriptor flag: interrupt on completion.
pub const BD_IOC: u32 = 1;

pub const STREAMS: usize = 8;
pub const INPUT_STREAMS: usize = 4;

/// Four output, four input and no bidirectional streams, one SDO line,
/// 64-bit addressing, as the ICH7 reports.
const GCAP: u16 = 0x4401;
const OUTPAY: u16 = 0x3c;
const INPAY: u16 = 0x1d;
/// 256 entries, the only size the rings support.
const RING_SIZE: u8 = 0x42;
const RING_ENTRIES: u16 = 256;
const FIFO_SIZE: u16 = 0x100;
const CTL_WRITABLE: u32 = 0xff_001f;
const FMT_WRITABLE: u16 = 0x7f7f;
const CHUNK: usize = 4096;
/// Codec addresses with a codec behind them.
const CODECS: u16 = 1;

#[derive(Default, snapshot::Snap)]
struct Stream {
    ctl: u32,
    sts: u8,
    lpib: u32,
    cbl: u32,
    lvi: u16,
    fifow: u16,
    fmt: u16,
    bdpl: u32,
    bdpu: u32,
    /// Buffer descriptor list entry being transferred, and how far into it.
    bde: u16,
    bd_off: u32,
    bd_valid: bool,
    bd_addr: u32,
    bd_len: u32,
    bd_flags: u32,
}

impl Stream {
    fn running(&self) -> bool {
        self.ctl & (ctl::RUN | ctl::SRST) == ctl::RUN
    }

    fn tag(&self) -> u8 {
        (self.ctl >> ctl::STRM_SHIFT & 0xf) as u8
    }

    fn irq(&self) -> bool {
        (self.sts & sts::BCIS != 0 && self.ctl & ctl::IOCE != 0)
            || (self.sts & sts::FIFOE != 0 && self.ctl & ctl::FEIE != 0)
            || (self.sts & sts::DESE != 0 && self.ctl & ctl::DEIE != 0)
    }

    /// Restarts DMA at the start of the buffer descriptor list.
    fn rewind(&mut self) {
        self.lpib = 0;
        self.bde = 0;
        self.bd_off = 0;
        self.bd_valid = false;
    }

    fn fetch(&mut self, mem: &mut dyn DmaMemory) {
        let mut b = [0; 16];
        mem.read_phys(self.bdpl.wrapping_add(self.bde as u32 * 16), &mut b);
        let word = |i: usize| u32::from_le_bytes(b[i..i + 4].try_into().unwrap());
        self.bd_addr = word(0);
        self.bd_len = word(8);
        self.bd_flags = word(12);
        self.bd_off = 0;
        self.bd_valid = true;
    }

    /// Moves up to `budget` bytes through the buffer descriptor list. `data`
    /// gets each guest buffer piece as (address, length).
    fn transfer(&mut self, mut budget: u32, mem: &mut dyn DmaMemory, data: &mut dyn FnMut(&mut dyn DmaMemory, u32, u32)) {
        let mut empty = 0;
        while budget > 0 && self.running() && self.cbl > 0 && empty <= self.lvi {
            if !self.bd_valid {
                self.fetch(mem);
            }
            let n = budget.min(self.bd_len - self.bd_off.min(self.bd_len)).min(self.cbl - self.lpib);
            if n == 0 {
                empty += 1;
            } else {
                empty = 0;
                data(mem, self.bd_addr.wrapping_add(self.bd_off), n);
                self.bd_off += n;
                self.lpib += n;
                budget -= n;
                if self.lpib >= self.cbl {
                    self.lpib = 0;
                }
            }
            if self.bd_off >= self.bd_len {
                if n > 0 && self.bd_flags & BD_IOC != 0 {
                    self.sts |= sts::BCIS;
                }
                self.bde = if self.bde >= self.lvi { 0 } else { self.bde + 1 };
                self.bd_valid = false;
            }
        }
    }
}

/// A stream format: sample rate, bytes per sample in memory and channels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Format {
    pub rate: u32,
    pub bytes: u32,
    pub channels: u32,
}

impl Format {
    pub fn decode(fmt: u16) -> Format {
        let base = if fmt & 1 << 14 != 0 { 44_100 } else { 48_000 };
        let mult = (fmt >> 11 & 7) as u32 + 1;
        let div = (fmt >> 8 & 7) as u32 + 1;
        let bytes = match fmt >> 4 & 7 {
            0 => 1,
            1 => 2,
            _ => 4,
        };
        Format { rate: base * mult / div, bytes, channels: (fmt & 0xf) as u32 + 1 }
    }

    fn frame_bytes(&self) -> u32 {
        self.bytes * self.channels
    }

    /// Channel `ch` of the frame at the start of `f`, as a 16-bit sample.
    fn sample(&self, f: &[u8], ch: u32) -> i16 {
        let at = (ch.min(self.channels - 1) * self.bytes) as usize;
        match self.bytes {
            1 => (f[at] as i16 - 128) << 8,
            2 => i16::from_le_bytes([f[at], f[at + 1]]),
            _ => i16::from_le_bytes([f[at + 2], f[at + 3]]),
        }
    }
}

#[derive(snapshot::Snap)]
pub struct Hda {
    pub codec: Codec,
    gctl: u32,
    wakeen: u16,
    statests: u16,
    gsts: u16,
    intctl: u32,
    ssync: u32,
    corb_base: [u32; 2],
    corb_wp: u16,
    corb_rp: u16,
    corb_rp_reset: bool,
    corbctl: u8,
    corbsts: u8,
    rirb_base: [u32; 2],
    rirb_wp: u16,
    rintcnt: u16,
    rirbctl: u8,
    rirbsts: u8,
    /// Responses since RIRBSTS last raised RINTFL.
    rirb_count: u16,
    icoi: u32,
    irii: u32,
    icis: u16,
    dp_base: [u32; 2],
    sd: [Stream; STREAMS],
    /// Byte of an output frame split across two buffers.
    carry: Vec<u8>,
    #[snap(skip)]
    out: Box<dyn AudioOut>,
    /// The stream that plays into `out`, paced by `pacer`.
    #[snap(skip)]
    playing: Option<usize>,
    #[snap(skip)]
    pacer: Pacer,
    #[snap(skip)]
    clocks: [Clocked; STREAMS],
}

impl Hda {
    pub fn new(out: Box<dyn AudioOut>) -> Self {
        let mut h = Hda { out, ..Hda::new_raw() };
        h.reset();
        h
    }

    /// Power-on reset. The controller comes up in reset (CRST clear), with
    /// the codec already reporting itself in STATESTS, as QEMU does.
    pub fn reset(&mut self) {
        self.link_reset();
        self.gctl = 0;
        self.statests = CODECS;
    }

    /// What clearing CRST does: every register but GCTL goes back to its
    /// default, and the codec is reset with the link.
    fn link_reset(&mut self) {
        let out = std::mem::replace(&mut self.out, Box::new(sound::NullOut));
        *self = Hda { out, ..Hda::new_raw() };
    }

    fn new_raw() -> Hda {
        Hda {
            codec: Codec::default(),
            gctl: 0,
            wakeen: 0,
            statests: 0,
            gsts: 0,
            intctl: 0,
            ssync: 0,
            corb_base: [0; 2],
            corb_wp: 0,
            corb_rp: 0,
            corb_rp_reset: false,
            corbctl: 0,
            corbsts: 0,
            rirb_base: [0; 2],
            rirb_wp: 0,
            rintcnt: 0,
            rirbctl: 0,
            rirbsts: 0,
            rirb_count: 0,
            icoi: 0,
            irii: 0,
            icis: 0,
            dp_base: [0; 2],
            sd: Default::default(),
            carry: Vec::new(),
            out: Box::new(sound::NullOut),
            playing: None,
            pacer: Pacer::default(),
            clocks: Default::default(),
        }
    }

    /// Restarts stream pacing at the next [`Hda::run`], as after a restore
    /// whose host clock has nothing to do with the last run's.
    pub fn resync(&mut self) {
        self.pacer.restart();
        self.playing = None;
        for c in &mut self.clocks {
            c.restart();
        }
    }

    /// The playing stream and codec state, for debugging.
    pub fn describe(&self) -> String {
        let streams: Vec<String> = (0..STREAMS)
            .filter(|&i| self.sd[i].ctl & ctl::RUN != 0)
            .map(|i| {
                let s = &self.sd[i];
                format!("sd{i} tag {} fmt {:#x} lpib {}/{} bde {}/{} sts {:#x}", s.tag(), s.fmt, s.lpib, s.cbl, s.bde, s.lvi, s.sts)
            })
            .collect();
        format!(
            "hda: gctl {:#x} intctl {:#x} intsts {:#x} corb {}/{} rirb {} | {} | playing {:?} | {} | codec {}",
            self.gctl,
            self.intctl,
            self.intsts(),
            self.corb_rp,
            self.corb_wp,
            self.rirb_wp,
            streams.join(", "),
            self.playing,
            self.out.describe(),
            self.codec.describe()
        )
    }

    fn controller_irq(&self) -> bool {
        (self.rirbsts & RIRBSTS_RINTFL != 0 && self.rirbctl & RIRBCTL_RINTCTL != 0)
            || (self.rirbsts & RIRBSTS_RIRBOIS != 0 && self.rirbctl & RIRBCTL_OIC != 0)
            || self.statests & self.wakeen != 0
    }

    fn intsts(&self) -> u32 {
        let mut v = (0..STREAMS).filter(|&i| self.sd[i].irq()).fold(0, |a, i| a | 1 << i);
        if self.controller_irq() {
            v |= INT_CIE;
        }
        if v != 0 {
            v |= INT_GIE;
        }
        v
    }

    /// Level of INTA#.
    pub fn irq(&self) -> bool {
        let sts = self.intsts();
        self.intctl & INT_GIE != 0 && sts & self.intctl & (INT_CIE | 0xff) != 0
    }

    /// The register dword at `off`, 4-byte aligned.
    fn dword(&self, off: u32, now_ns: u64) -> u32 {
        let lo16 = |a: u16, b: u16| a as u32 | (b as u32) << 16;
        let bytes = |a: u8, b: u8, c: u8, d: u8| u32::from_le_bytes([a, b, c, d]);
        match off {
            reg::GCAP => lo16(GCAP, 0x0100),
            reg::OUTPAY => lo16(OUTPAY, INPAY),
            reg::GCTL => self.gctl,
            reg::WAKEEN => lo16(self.wakeen, self.statests),
            reg::GSTS => self.gsts as u32,
            reg::INTCTL => self.intctl,
            reg::INTSTS => self.intsts(),
            reg::WALCLK => (now_ns as u128 * 24 / 1000) as u32,
            reg::SSYNC => self.ssync,
            reg::CORBLBASE => self.corb_base[0],
            reg::CORBUBASE => self.corb_base[1],
            reg::CORBWP => lo16(self.corb_wp, self.corb_rp | if self.corb_rp_reset { CORBRP_RST } else { 0 }),
            reg::CORBCTL => bytes(self.corbctl, self.corbsts, RING_SIZE, 0),
            reg::RIRBLBASE => self.rirb_base[0],
            reg::RIRBUBASE => self.rirb_base[1],
            reg::RIRBWP => lo16(self.rirb_wp, self.rintcnt),
            reg::RIRBCTL => bytes(self.rirbctl, self.rirbsts, RING_SIZE, 0),
            reg::ICOI => self.icoi,
            reg::IRII => self.irii,
            reg::ICIS => self.icis as u32,
            reg::DPLBASE => self.dp_base[0],
            reg::DPUBASE => self.dp_base[1],
            reg::SD0..0x180 => {
                let s = &self.sd[((off - reg::SD0) / reg::SD_LEN) as usize];
                match (off - reg::SD0) % reg::SD_LEN {
                    sd::CTL => s.ctl | ((s.sts | sts::FIFORDY) as u32) << 24,
                    sd::LPIB => s.lpib,
                    sd::CBL => s.cbl,
                    sd::LVI => lo16(s.lvi, s.fifow),
                    sd::FIFOS => lo16(FIFO_SIZE, s.fmt),
                    sd::BDPL => s.bdpl,
                    sd::BDPU => s.bdpu,
                    _ => 0,
                }
            }
            _ if off == reg::ALIAS + reg::WALCLK => self.dword(reg::WALCLK, now_ns),
            _ if (reg::ALIAS + reg::SD0..reg::ALIAS + 0x180).contains(&off) && off % reg::SD_LEN == sd::LPIB => self.dword(off - reg::ALIAS, now_ns),
            _ => 0,
        }
    }

    /// Reads `size` bytes (1, 2 or 4) of the memory BAR at `off`; WALCLK
    /// counts at 24 MHz in host time `now_ns`.
    pub fn mmio_read(&mut self, off: u32, size: u8, now_ns: u64) -> u32 {
        (0..size as u32).fold(0, |v, i| {
            let at = off + i;
            v | (self.dword(at & !3, now_ns) >> (8 * (at & 3)) & 0xff) << (8 * i)
        })
    }

    /// Writes `size` bytes (1, 2 or 4) of the memory BAR at `off`.
    pub fn mmio_write(&mut self, off: u32, size: u8, v: u32, mem: &mut dyn DmaMemory) {
        let mut i = 0;
        while i < size as u32 {
            let at = off + i;
            let base = at & !3;
            let n = (4 - (at & 3)).min(size as u32 - i);
            let mask = (u32::MAX >> (32 - 8 * n)) << (8 * (at & 3));
            let val = (v >> (8 * i)) << (8 * (at & 3));
            self.write_dword(base, val & mask, mask, mem);
            i += n;
        }
    }

    fn write_dword(&mut self, off: u32, v: u32, m: u32, mem: &mut dyn DmaMemory) {
        let merge = |old: u32| old & !m | v & m;
        let lo = m & 0xffff != 0;
        let hi = m & 0xffff_0000 != 0;
        let byte = |i: u32| m >> (8 * i) & 0xff != 0;
        match off {
            reg::GCTL => {
                let old = self.gctl;
                let new = merge(old) & (GCTL_CRST | GCTL_FCNTRL | GCTL_UNSOL);
                if new & GCTL_CRST == 0 {
                    self.link_reset();
                } else if old & GCTL_CRST == 0 {
                    self.statests |= CODECS;
                }
                if new & GCTL_FCNTRL != 0 {
                    self.gsts |= 2;
                }
                self.gctl = new & !GCTL_FCNTRL;
            }
            reg::WAKEEN => {
                if lo {
                    self.wakeen = merge(self.wakeen as u32) as u16 & 0x7fff;
                }
                if hi {
                    self.statests &= !((v >> 16) as u16);
                }
            }
            reg::GSTS => self.gsts &= !(v as u16 & 2),
            reg::INTCTL => self.intctl = merge(self.intctl) & (INT_GIE | INT_CIE | 0xff),
            reg::SSYNC => self.ssync = merge(self.ssync) & 0xff,
            reg::CORBLBASE => self.corb_base[0] = merge(self.corb_base[0]) & !0x7f,
            reg::CORBUBASE => self.corb_base[1] = merge(self.corb_base[1]),
            reg::CORBWP => {
                if hi {
                    let rp = (v >> 16) as u16;
                    self.corb_rp_reset = rp & CORBRP_RST != 0;
                    if self.corb_rp_reset {
                        self.corb_rp = 0;
                    }
                }
                if byte(0) {
                    self.corb_wp = v as u16 & 0xff;
                    self.run_corb(mem);
                }
            }
            reg::CORBCTL => {
                if byte(0) {
                    self.corbctl = v as u8 & 3;
                    self.run_corb(mem);
                }
                if byte(1) {
                    self.corbsts &= !((v >> 8) as u8 & 1);
                }
            }
            reg::RIRBLBASE => self.rirb_base[0] = merge(self.rirb_base[0]) & !0x7f,
            reg::RIRBUBASE => self.rirb_base[1] = merge(self.rirb_base[1]),
            reg::RIRBWP => {
                if lo && v as u16 & RIRBWP_RST != 0 {
                    self.rirb_wp = 0;
                }
                if hi {
                    self.rintcnt = (merge((self.rintcnt as u32) << 16) >> 16) as u16 & 0xff;
                }
            }
            reg::RIRBCTL => {
                if byte(0) {
                    self.rirbctl = v as u8 & 7;
                }
                if byte(1) {
                    self.rirbsts &= !((v >> 8) as u8 & (RIRBSTS_RINTFL | RIRBSTS_RIRBOIS));
                }
            }
            reg::ICOI => self.icoi = merge(self.icoi),
            reg::ICIS => {
                if v as u16 & ICIS_IRV != 0 {
                    self.icis &= !ICIS_IRV;
                }
                if v as u16 & ICIS_ICB != 0 {
                    let verb = self.icoi;
                    if let Some(r) = self.send(verb) {
                        self.irii = r;
                        self.icis |= ICIS_IRV;
                    }
                }
            }
            reg::DPLBASE => self.dp_base[0] = merge(self.dp_base[0]) & !0x7e,
            reg::DPUBASE => self.dp_base[1] = merge(self.dp_base[1]),
            reg::SD0..0x180 => self.write_stream(((off - reg::SD0) / reg::SD_LEN) as usize, (off - reg::SD0) % reg::SD_LEN, v, m),
            _ => {}
        }
    }

    fn write_stream(&mut self, i: usize, off: u32, v: u32, m: u32) {
        let merge = |old: u32| old & !m | v & m;
        let s = &mut self.sd[i];
        match off {
            sd::CTL => {
                if m & 0xff00_0000 != 0 {
                    s.sts &= !((v >> 24) as u8 & (sts::BCIS | sts::FIFOE | sts::DESE));
                }
                if m & 0xff_ffff == 0 {
                    return;
                }
                let old = s.ctl;
                let new = merge(old) & CTL_WRITABLE;
                if new & ctl::SRST != 0 {
                    *s = Stream {
                        ctl: ctl::SRST,
                        cbl: s.cbl,
                        lvi: s.lvi,
                        fifow: s.fifow,
                        fmt: s.fmt,
                        bdpl: s.bdpl,
                        bdpu: s.bdpu,
                        ..Stream::default()
                    };
                } else {
                    s.ctl = new;
                    if new & ctl::RUN != 0 && (old & ctl::RUN == 0 || old & ctl::SRST != 0) {
                        s.rewind();
                    }
                }
                if !s.running() {
                    self.clocks[i].restart();
                    if self.playing == Some(i) {
                        self.playing = None;
                    }
                }
            }
            sd::LPIB => {}
            sd::CBL => s.cbl = merge(s.cbl),
            sd::LVI => {
                s.lvi = merge(s.lvi as u32) as u16 & 0xff;
                s.fifow = (merge((s.fifow as u32) << 16) >> 16) as u16 & 7;
            }
            sd::FIFOS => {
                s.fmt = (merge((s.fmt as u32) << 16) >> 16) as u16 & FMT_WRITABLE;
            }
            sd::BDPL => s.bdpl = merge(s.bdpl) & !0x7f,
            sd::BDPU => s.bdpu = merge(s.bdpu),
            _ => {}
        }
    }

    /// Sends `verb` to the codec it addresses and returns the response, or
    /// None when no codec answers.
    fn send(&mut self, verb: u32) -> Option<u32> {
        let cad = verb >> 28;
        if CODECS & 1 << cad == 0 || verb & 1 << 27 != 0 {
            return None;
        }
        Some(self.codec.command((verb >> 20 & 0x7f) as u8, verb & 0xf_ffff))
    }

    /// Runs the commands queued in the CORB and writes their responses to the RIRB.
    fn run_corb(&mut self, mem: &mut dyn DmaMemory) {
        let mut answered = false;
        while self.corbctl & CORBCTL_RUN != 0 && self.corb_rp != self.corb_wp {
            self.corb_rp = (self.corb_rp + 1) % RING_ENTRIES;
            let mut b = [0; 4];
            mem.read_phys(self.corb_base[0].wrapping_add(4 * self.corb_rp as u32), &mut b);
            let Some(r) = self.send(u32::from_le_bytes(b)) else { continue };
            if self.rirbctl & RIRBCTL_DMAEN == 0 {
                continue;
            }
            self.rirb_wp = (self.rirb_wp + 1) % RING_ENTRIES;
            let mut e = [0; 8];
            e[..4].copy_from_slice(&r.to_le_bytes());
            mem.write_phys(self.rirb_base[0].wrapping_add(8 * self.rirb_wp as u32), &e);
            answered = true;
            self.rirb_count += 1;
            let count = if self.rintcnt == 0 { RING_ENTRIES } else { self.rintcnt };
            if self.rirb_count >= count {
                self.rirbsts |= RIRBSTS_RINTFL;
                self.rirb_count = 0;
            }
        }
        if answered && self.rirb_count > 0 {
            self.rirbsts |= RIRBSTS_RINTFL;
            self.rirb_count = 0;
        }
    }

    /// Runs the stream DMA engines up to host time `now_ns`.
    pub fn run(&mut self, now_ns: u64, mem: &mut dyn DmaMemory) {
        let playing = (INPUT_STREAMS..STREAMS).find(|&i| self.sd[i].running() && self.codec.output_gain(self.sd[i].tag()).is_some());
        if playing != self.playing {
            self.pacer.restart();
            self.carry.clear();
            if let Some(i) = playing {
                self.clocks[i].restart();
            }
            self.playing = playing;
        }
        for i in 0..STREAMS {
            if !self.sd[i].running() {
                self.clocks[i].restart();
                continue;
            }
            if Some(i) == playing {
                self.run_output(i, now_ns, mem);
                continue;
            }
            let f = Format::decode(self.sd[i].fmt);
            let frames = self.clocks[i].due(now_ns, f.rate);
            if frames == 0 {
                continue;
            }
            let budget = (frames * f.frame_bytes() as u64).min(u32::MAX as u64) as u32;
            if i < INPUT_STREAMS {
                let zeros = [0u8; CHUNK];
                self.sd[i].transfer(budget, mem, &mut |mem, addr, len| {
                    for at in (0..len).step_by(CHUNK) {
                        mem.write_phys(addr + at, &zeros[..(len - at).min(CHUNK as u32) as usize]);
                    }
                });
            } else {
                self.sd[i].transfer(budget, mem, &mut |_, _, _| {});
            }
        }
        self.write_positions(mem);
    }

    fn run_output(&mut self, i: usize, now_ns: u64, mem: &mut dyn DmaMemory) {
        let s = &mut self.sd[i];
        let f = Format::decode(s.fmt);
        let gain = self.codec.output_gain(s.tag()).unwrap_or([0.0; 2]);
        let due = self.pacer.due(now_ns, f.rate, &*self.out) as u32;
        if due == 0 {
            return;
        }
        let frame = f.frame_bytes() as usize;
        let (out, carry) = (&mut self.out, &mut self.carry);
        let mut buf = [0u8; CHUNK];
        let mut frames = Vec::with_capacity(CHUNK / 2);
        let budget = (due * frame as u32).saturating_sub(carry.len() as u32);
        s.transfer(budget, mem, &mut |mem, addr, len| {
            for at in (0..len).step_by(CHUNK) {
                let n = (len - at).min(CHUNK as u32) as usize;
                mem.read_phys(addr + at, &mut buf[..n]);
                carry.extend_from_slice(&buf[..n]);
                let whole = carry.len() / frame * frame;
                frames.clear();
                frames.extend(carry[..whole].chunks_exact(frame).map(|fr| {
                    let s = |c: usize| (f.sample(fr, c as u32) as f32 * gain[c]).clamp(i16::MIN as f32, i16::MAX as f32) as i16;
                    [s(0), s(1)]
                }));
                carry.drain(..whole);
                out.push(f.rate, &frames);
            }
        });
    }

    /// Writes each stream's LPIB to the DMA position buffer, if the guest enabled it.
    fn write_positions(&mut self, mem: &mut dyn DmaMemory) {
        if self.dp_base[0] & DPLBASE_ENABLE == 0 {
            return;
        }
        let base = self.dp_base[0] & !0x7f;
        for (i, s) in self.sd.iter().enumerate() {
            if s.running() {
                mem.write_phys(base + 8 * i as u32, &s.lpib.to_le_bytes());
            }
        }
    }
}

impl sound::Card for Hda {
    fn run(&mut self, now_ns: u64, mem: &mut dyn DmaMemory) {
        Hda::run(self, now_ns, mem)
    }

    fn irq(&self) -> bool {
        Hda::irq(self)
    }
}

#[cfg(test)]
mod tests;
