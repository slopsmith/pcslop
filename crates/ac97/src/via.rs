//! The AC'97 audio controller of the VIA VT82C686B south bridge, PCI
//! 1106:3058, with one codec on its AC-link.
//!
//! Registers follow the VT82C686A datasheet, revision 1.1, pages 100 to 107.
//! What it leaves open follows 86Box's snd_ac97_via.c, by RichardG and
//! Xeon3D, and Linux's sound/pci/via82xx.c, by Jaroslav Kysela, Tjeerd
//! Mulder and Takashi Iwai (all GPL-2.0-or-later). The streams run in host
//! time like the Intel controller's. The capture stream records silence. The
//! FM stream moves but is not heard, and the Sound Blaster and FM ports that
//! would feed it are left out.

use crate::codec::{self, Codec};
use crate::pcm::{self, Format};
use crate::{AudioOut, DmaMemory};

pub const PCI_VENDOR: u16 = 0x1106;
pub const PCI_DEVICE: u16 = 0x3058;
pub const PCI_REVISION: u8 = 0x50;
/// Size of the scatter-gather and codec registers' I/O BAR, BAR 0.
pub const REGS_LEN: u16 = 256;

/// The streams' register blocks.
pub const PLAYBACK: u16 = 0x00;
pub const CAPTURE: u16 = 0x10;
pub const FM: u16 = 0x20;
/// Codec command and status.
pub const CODEC: u16 = 0x80;
/// Status bits of all streams in one place.
pub const SHADOW: u16 = 0x84;

/// Register offsets within a stream's block.
pub mod reg {
    pub const STATUS: u16 = 0x0;
    pub const CONTROL: u16 = 0x1;
    pub const TYPE: u16 = 0x2;
    /// Writes set the table's base, reads give the address after the current entry.
    pub const TABLE: u16 = 0x4;
    pub const COUNT: u16 = 0xc;
}

pub mod status {
    pub const FLAG: u8 = 1 << 0;
    pub const EOL: u8 = 1 << 1;
    pub const STOPPED: u8 = 1 << 2;
    pub const QUEUED: u8 = 1 << 3;
    pub const PAUSED: u8 = 1 << 6;
    pub const ACTIVE: u8 = 1 << 7;
}

pub mod control {
    pub const PAUSE: u8 = 1 << 3;
    pub const TERMINATE: u8 = 1 << 6;
    pub const START: u8 = 1 << 7;
}

/// Bits of the type register. The interrupt enables sit where the status bits they enable do.
pub mod kind {
    pub const INT_FLAG: u8 = 1 << 0;
    pub const INT_EOL: u8 = 1 << 1;
    pub const STEREO: u8 = 1 << 4;
    pub const WIDE: u8 = 1 << 5;
    pub const AUTO_START: u8 = 1 << 7;
}

/// Table entry bits, above the 24-bit byte count.
pub mod entry {
    pub const STOP: u32 = 1 << 29;
    pub const FLAG: u32 = 1 << 30;
    pub const EOL: u32 = 1 << 31;
}

/// AC-link control, which is in PCI configuration space.
pub mod link {
    pub const FM: u8 = 1 << 1;
    pub const PCM: u8 = 1 << 2;
    pub const VARIABLE_RATE: u8 = 1 << 3;
    pub const RESET_N: u8 = 1 << 6;
    pub const ENABLE: u8 = 1 << 7;
}

/// Codec command bits, from bit 16 up.
const CODEC_READ: u8 = 1 << 7;
/// From bit 24 up: the codec's number, and whether the first or second codec has answered.
const CODEC_ID: u8 = 0xc0;
const PRIMARY_VALID: u8 = 1 << 1;
const VALID: u8 = PRIMARY_VALID | 1 << 3;

const COUNT_MASK: u32 = 0xff_ffff;
const FIXED_RATE: u32 = 48000;
/// 86Box found the undocumented FM stream to be 16-bit stereo at this rate.
const FM_RATE: u32 = 24000;
/// Table entries one run may walk, so that a loop of empty ones ends.
const MAX_ENTRIES: usize = 512;

#[derive(Default, snapshot::Snap)]
struct Stream {
    status: u8,
    kind: u8,
    table: u32,
    /// The entry after the current one.
    next: u32,
    addr: u32,
    /// Bytes left of the current entry, and its bits.
    count: u32,
    entry: u32,
    /// The current entry has ended and nothing has followed it yet.
    ended: bool,
}

impl Stream {
    fn active(&self) -> bool {
        self.status & status::ACTIVE != 0
    }

    fn paused(&self) -> bool {
        self.status & status::PAUSED != 0
    }

    /// Whether the stream waits for the guest.
    fn held(&self) -> bool {
        self.status & (status::PAUSED | status::STOPPED | status::FLAG) != 0
    }

    fn irq(&self) -> bool {
        self.status & self.kind & (status::FLAG | status::EOL) != 0
    }

    fn format(&self) -> Format {
        Format { wide: self.kind & kind::WIDE != 0, stereo: self.kind & kind::STEREO != 0 }
    }

    fn fetch(&mut self, mem: &mut dyn DmaMemory) {
        let mut b = [0; 8];
        mem.read_phys(self.next, &mut b);
        self.addr = u32::from_le_bytes(b[..4].try_into().unwrap());
        self.entry = u32::from_le_bytes(b[4..].try_into().unwrap());
        self.count = self.entry & COUNT_MASK;
        self.next = self.next.wrapping_add(8);
        self.ended = false;
    }

    fn proceed(&mut self, mem: &mut dyn DmaMemory) {
        if self.ended && self.active() && !self.held() {
            self.fetch(mem);
        }
    }

    fn end_entry(&mut self, mem: &mut dyn DmaMemory) {
        self.ended = true;
        for (bit, raised) in [(entry::FLAG, status::FLAG), (entry::STOP, status::STOPPED), (entry::EOL, status::EOL)] {
            if self.entry & bit != 0 {
                self.status |= raised;
            }
        }
        if self.entry & entry::EOL != 0 {
            if self.status & status::QUEUED != 0 || self.kind & kind::AUTO_START != 0 {
                self.next = self.table;
            } else {
                self.status &= !status::ACTIVE;
            }
            self.status &= !status::QUEUED;
        }
        self.proceed(mem);
    }

    /// Moves up to `budget` bytes through the table. `data` gets each guest
    /// buffer piece as (address, length). Returns the bytes moved.
    fn transfer(&mut self, budget: u32, mem: &mut dyn DmaMemory, data: &mut dyn FnMut(&mut dyn DmaMemory, u32, u32)) -> u32 {
        let mut left = budget;
        for _ in 0..MAX_ENTRIES {
            if left == 0 || !self.active() || self.held() {
                break;
            }
            let n = self.count.min(left);
            if n > 0 {
                data(mem, self.addr, n);
                self.addr = self.addr.wrapping_add(n);
                self.count -= n;
                left -= n;
            }
            if self.count == 0 {
                self.end_entry(mem);
            }
        }
        budget - left
    }

    fn control(&mut self, v: u8, mem: &mut dyn DmaMemory) {
        if v & control::START != 0 {
            if self.active() {
                self.status |= status::QUEUED;
            } else {
                self.status = status::ACTIVE;
                self.next = self.table;
                self.fetch(mem);
            }
        }
        if v & control::TERMINATE != 0 {
            self.status &= !(status::ACTIVE | status::QUEUED);
        }
        self.status = self.status & !status::PAUSED | if v & control::PAUSE != 0 { status::PAUSED } else { 0 };
        self.proceed(mem);
    }

    fn read(&self, off: u16) -> u8 {
        match off {
            reg::STATUS => self.status,
            reg::CONTROL if self.paused() => control::PAUSE,
            reg::TYPE => self.kind,
            reg::TABLE..=0x7 => self.next.to_le_bytes()[(off - reg::TABLE) as usize],
            reg::COUNT..=0xf => self.count.to_le_bytes()[(off - reg::COUNT) as usize],
            _ => 0,
        }
    }

    fn write(&mut self, off: u16, v: u8, mem: &mut dyn DmaMemory) {
        match off {
            reg::STATUS => {
                self.status &= !(v & (status::FLAG | status::EOL | status::STOPPED));
                self.proceed(mem);
            }
            reg::CONTROL => self.control(v, mem),
            reg::TYPE => self.kind = v & 0xbf,
            reg::TABLE..=0x7 => {
                let mut b = self.table.to_le_bytes();
                b[(off - reg::TABLE) as usize] = v;
                self.table = u32::from_le_bytes(b) & !1;
                if !self.active() {
                    self.next = self.table;
                }
            }
            _ => {}
        }
    }
}

#[derive(snapshot::Snap)]
pub struct Via686 {
    codec: Codec,
    playback: Stream,
    capture: Stream,
    fm: Stream,
    link: u8,
    /// The codec register's bytes: data, command, and codec number with valid bits.
    codec_data: u16,
    codec_command: u8,
    codec_status: u8,
    #[snap(skip)]
    out: Box<dyn AudioOut>,
    carry: Vec<u8>,
    /// Playback waited for the guest while the host's queue drained.
    behind: bool,
    #[snap(skip)]
    pacer: sound::Pacer,
    #[snap(skip)]
    capture_clock: sound::Clocked,
    #[snap(skip)]
    fm_clock: sound::Clocked,
}

impl Via686 {
    pub fn new(codec: codec::Model, out: Box<dyn AudioOut>) -> Via686 {
        Via686 {
            codec: Codec::new(codec),
            playback: Stream::default(),
            capture: Stream::default(),
            fm: Stream::default(),
            link: 0,
            codec_data: 0,
            codec_command: 0,
            codec_status: 0,
            out,
            carry: Vec::new(),
            behind: false,
            pacer: sound::Pacer::default(),
            capture_clock: sound::Clocked::default(),
            fm_clock: sound::Clocked::default(),
        }
    }

    pub fn reset(&mut self) {
        for s in [&mut self.playback, &mut self.capture, &mut self.fm] {
            *s = Stream::default();
        }
        self.codec.reset();
        self.link = 0;
        self.codec_data = 0;
        self.codec_command = 0;
        self.codec_status = 0;
        self.carry.clear();
        self.resync();
    }

    /// Restarts pacing at the next [`Via686::run`], as after a restore.
    pub fn resync(&mut self) {
        self.behind = false;
        self.pacer.restart();
        self.capture_clock.restart();
        self.fm_clock.restart();
    }

    /// Follows the AC-link control register.
    pub fn set_link(&mut self, control: u8) {
        self.link = control;
        if control & link::RESET_N == 0 {
            self.codec.reset();
        }
    }

    /// Whether the codec answers on the AC-link.
    pub fn codec_ready(&self) -> bool {
        self.linked(0)
    }

    fn linked(&self, also: u8) -> bool {
        let need = link::ENABLE | link::RESET_N | also;
        self.link & need == need
    }

    /// The rate the link carries: the codec's while it may ask for samples, or else the fixed one.
    fn rate(&self, codec: u32) -> u32 {
        if self.link & link::VARIABLE_RATE != 0 { codec } else { FIXED_RATE }
    }

    /// The playback stream and codec state, for debugging.
    pub fn describe(&self) -> String {
        let p = &self.playback;
        format!(
            "via ac97: status {:#x} type {:#x} table {:#x} next {:#x} count {:#x} | link {:#x} rate {} gain {:?} irq {} | {}",
            p.status,
            p.kind,
            p.table,
            p.next,
            p.count,
            self.link,
            self.rate(self.codec.dac_rate()),
            self.codec.out_gain(),
            self.irq(),
            self.out.describe()
        )
    }

    /// Level of the function's interrupt.
    pub fn irq(&self) -> bool {
        self.playback.irq() || self.capture.irq() || self.fm.irq()
    }

    fn shadow(&self) -> u32 {
        [&self.playback, &self.capture, &self.fm].iter().enumerate().fold(0, |v, (i, s)| {
            let bits = [(status::FLAG, 0), (status::EOL, 4), (status::STOPPED, 8), (status::ACTIVE, 12)];
            bits.iter().filter(|(bit, _)| s.status & bit != 0).fold(v, |v, (_, at)| v | 1 << (at + i))
        })
    }

    fn read8(&self, off: u16) -> u8 {
        match off {
            PLAYBACK..CAPTURE => self.playback.read(off),
            CAPTURE..FM => self.capture.read(off - CAPTURE),
            FM..0x30 => self.fm.read(off - FM),
            0x80 | 0x81 => self.codec_data.to_le_bytes()[(off - CODEC) as usize],
            0x82 => self.codec_command,
            0x83 => self.codec_status,
            SHADOW..0x88 => self.shadow().to_le_bytes()[(off - SHADOW) as usize],
            _ => 0,
        }
    }

    pub fn read(&self, off: u16, size: u8) -> u32 {
        (0..size as u16).fold(0, |v, i| v | (self.read8(off + i) as u32) << (8 * i))
    }

    fn command(&mut self, v: u8) {
        self.codec_command = v;
        if !self.codec_ready() || self.codec_status & CODEC_ID != 0 {
            return;
        }
        let odd = v & 1 != 0;
        if v & CODEC_READ != 0 {
            self.codec_data = if odd { 0 } else { self.codec.read(v & !CODEC_READ) };
            self.codec_status |= PRIMARY_VALID;
        } else if !odd {
            self.codec.write(v, self.codec_data);
        }
    }

    fn write8(&mut self, off: u16, v: u8, mem: &mut dyn DmaMemory) {
        match off {
            PLAYBACK..CAPTURE => {
                if !self.playback.active() {
                    self.carry.clear();
                }
                self.playback.write(off, v, mem);
            }
            CAPTURE..FM => self.capture.write(off - CAPTURE, v, mem),
            FM..0x30 => self.fm.write(off - FM, v, mem),
            0x80 => self.codec_data = self.codec_data & 0xff00 | v as u16,
            0x81 => self.codec_data = self.codec_data & 0x00ff | (v as u16) << 8,
            0x82 => self.command(v),
            0x83 => self.codec_status = v & CODEC_ID | self.codec_status & VALID & !v,
            _ => {}
        }
    }

    pub fn write(&mut self, off: u16, size: u8, v: u32, mem: &mut dyn DmaMemory) {
        // The command byte starts the access, so it goes after the rest of its register.
        const COMMAND: u16 = CODEC + 2;
        let bytes = (0..size as u16).map(|i| (off + i, (v >> (8 * i)) as u8));
        let (command, rest): (Vec<_>, Vec<_>) = bytes.partition(|b| b.0 == COMMAND);
        for (off, v) in rest.into_iter().chain(command) {
            self.write8(off, v, mem);
        }
    }

    /// Runs the streams up to host time `now_ns`.
    pub fn run(&mut self, now_ns: u64, mem: &mut dyn DmaMemory) {
        self.run_playback(now_ns, mem);
        let rate = if self.capture.active() && self.codec_ready() { self.rate(self.codec.adc_rate()) } else { 0 };
        let format = self.capture.format();
        let budget = self.capture_clock.due(now_ns, rate) * format.frame_bytes() as u64;
        self.capture.transfer(budget.min(u32::MAX as u64) as u32, mem, &mut |mem, addr, len| pcm::fill(mem, addr, len, format.silence()));
        let rate = if self.fm.active() && self.linked(link::FM) { FM_RATE } else { 0 };
        let budget = self.fm_clock.due(now_ns, rate) * Format::STEREO_16.frame_bytes() as u64;
        self.fm.transfer(budget.min(u32::MAX as u64) as u32, mem, &mut |_, _, _| {});
    }

    fn run_playback(&mut self, now_ns: u64, mem: &mut dyn DmaMemory) {
        let rate = self.rate(self.codec.dac_rate());
        if !self.playback.active() || self.playback.paused() || !self.linked(link::PCM) || rate == 0 {
            self.behind = false;
            self.pacer.restart();
            return;
        }
        let mut due = self.pacer.due(now_ns, rate, &*self.out);
        if self.behind {
            due = due.max(self.out.latency(rate).saturating_sub(self.out.queued()));
        }
        let (format, gain) = (self.playback.format(), self.codec.out_gain());
        let budget = ((due * format.frame_bytes()) as u32).saturating_sub(self.carry.len() as u32);
        let (out, carry) = (&mut *self.out, &mut self.carry);
        let moved = self.playback.transfer(budget, mem, &mut |mem, addr, len| pcm::play(out, carry, format, rate, gain, mem, addr, len));
        self.behind |= moved < budget;
        self.behind &= self.playback.held();
    }
}

impl sound::Card for Via686 {
    fn run(&mut self, now_ns: u64, mem: &mut dyn DmaMemory) {
        Via686::run(self, now_ns, mem)
    }

    fn irq(&self) -> bool {
        Via686::irq(self)
    }
}
