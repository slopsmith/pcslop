//! A floppy controller (Intel 82077AA) with up to two 3.5" or 5.25" drives.
//! Sectors move over ISA DMA channel 2 in one go when a command arrives;
//! non-DMA mode is not offered. Status bytes follow the 82077AA datasheet and
//! QEMU's `hw/block/fdc.c` (the QEMU project authors).

use std::collections::VecDeque;
use std::io;

use ide::{BlockBackend, DmaMemory};

use crate::dma::Dma;

pub const DMA_CHANNEL: usize = 2;
pub const DRIVES: usize = 2;

const MSR_RQM: u8 = 0x80;
const MSR_DIO: u8 = 0x40;
const MSR_BUSY: u8 = 0x10;
const DOR_RESET_OFF: u8 = 0x04;
const DOR_IRQ_DMA: u8 = 0x08;
/// SENSE INTERRUPT answers owed after a reset, one per drive.
const RESET_SENSES: u8 = 4;
const ST0_ABNORMAL: u8 = 0x40;
const ST0_INVALID: u8 = 0x80;
const ST0_SEEK_END: u8 = 0x20;
const ST0_EQUIPMENT: u8 = 0x10;
/// ST0 for a command on a missing drive: abnormal termination, equipment check.
const ST0_NO_DRIVE: u8 = ST0_ABNORMAL | ST0_EQUIPMENT;
const ST1_END_OF_CYLINDER: u8 = 0x80;
const ST1_OVERRUN: u8 = 0x10;
const ST1_NO_DATA: u8 = 0x04;
const ST1_NOT_WRITABLE: u8 = 0x02;
const ST1_MISSING_ADDRESS: u8 = 0x01;
const ST3_WRITE_PROTECTED: u8 = 0x40;
const ST3_READY: u8 = 0x20;
const ST3_TRACK0: u8 = 0x10;
const ST3_TWO_SIDED: u8 = 0x08;
const SECTOR: usize = 512;

/// The layout of a disk and the data rates (CCR values, as a bit mask) a drive reads it at.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Geometry {
    pub tracks: u8,
    pub heads: u8,
    pub sectors: u8,
    rates: u8,
    /// The CMOS drive type of a drive made for this disk.
    pub drive_type: u8,
}

const fn geo(tracks: u8, heads: u8, sectors: u8, rates: u8, drive_type: u8) -> Geometry {
    Geometry { tracks, heads, sectors, rates, drive_type }
}

const RATE_500K: u8 = 1 << 0;
const RATE_300K: u8 = 1 << 1;
const RATE_250K: u8 = 1 << 2;
const RATE_1M: u8 = 1 << 3;

/// Disk image sizes and their layouts. 5.25" disks get a 1.2 MB drive, the
/// rest a 3.5" drive.
const FORMATS: &[(u64, Geometry)] = &[
    (163_840, geo(40, 1, 8, RATE_300K | RATE_250K, 2)),
    (184_320, geo(40, 1, 9, RATE_300K | RATE_250K, 2)),
    (327_680, geo(40, 2, 8, RATE_300K | RATE_250K, 2)),
    (368_640, geo(40, 2, 9, RATE_300K | RATE_250K, 2)),
    (737_280, geo(80, 2, 9, RATE_250K, 4)),
    (1_228_800, geo(80, 2, 15, RATE_500K, 2)),
    (1_474_560, geo(80, 2, 18, RATE_500K, 4)),
    (1_720_320, geo(80, 2, 21, RATE_500K, 4)),
    (2_949_120, geo(80, 2, 36, RATE_1M, 5)),
];

impl Geometry {
    /// The layout of a disk image of `len` bytes, if it is a standard size.
    pub fn for_size(len: u64) -> Option<Geometry> {
        FORMATS.iter().find(|(size, _)| *size == len).map(|(_, g)| *g)
    }
}

/// CMOS drive type of a 1.44 MB 3.5" drive, for a drive with no disk in it.
pub const DEFAULT_DRIVE_TYPE: u8 = 4;

struct Disk {
    image: Box<dyn BlockBackend>,
    geometry: Geometry,
}

#[derive(Default)]
struct Drive {
    present: bool,
    disk: Option<Disk>,
}

/// Controller and drive state that snapshots keep beside `Fdc`'s own fields.
#[derive(Default, snapshot::Snap)]
pub struct State {
    rate: u8,
    track: [u8; DRIVES],
    head: [u8; DRIVES],
    sector: [u8; DRIVES],
    changed: [bool; DRIVES],
    specify: [u8; 2],
    config: u8,
    precomp: u8,
    lock: bool,
    perpendicular: u8,
}

#[derive(Default, snapshot::Snap)]
pub struct Fdc {
    dor: u8,
    tdr: u8,
    command: Vec<u8>,
    result: VecDeque<u8>,
    reset_senses: u8,
    /// ST0 of a finished RECALIBRATE or SEEK, for the next SENSE INTERRUPT.
    seek_st0: Option<u8>,
    irq: bool,
    #[snap(skip)]
    state: State,
    #[snap(skip)]
    drives: [Drive; DRIVES],
}

/// Bytes in a command, including the command byte, by its low five bits.
fn command_len(cmd: u8) -> usize {
    match cmd & 0x1f {
        0x02 | 0x05 | 0x06 | 0x09 | 0x0c | 0x11 | 0x16 | 0x19 | 0x1d => 9,
        0x0d => 6,
        0x13 => 4,
        0x03 | 0x0f => 3,
        0x04 | 0x07 | 0x0a | 0x12 => 2,
        _ => 1,
    }
}

/// Where a multi-sector command continues after sector `r` of track `c`, head `h`.
fn next_sector(c: u8, h: u8, r: u8, eot: u8, mt: bool) -> (u8, u8, u8) {
    if r < eot {
        (c, h, r + 1)
    } else if mt && h == 0 {
        (c, 1, 1)
    } else {
        (c.wrapping_add(1), if mt { 0 } else { h }, 1)
    }
}

impl Fdc {
    /// True while the controller requests IRQ 6.
    pub fn irq(&self) -> bool {
        self.irq && self.dor & DOR_IRQ_DMA != 0
    }

    /// Connects drive `n`, which then answers commands even without a disk.
    pub fn add_drive(&mut self, n: usize) {
        self.drives[n].present = true;
        self.state.changed[n] = true;
    }

    pub fn has_drive(&self, n: usize) -> bool {
        self.drives[n].present
    }

    /// Puts `image` in drive `n`, or takes the disk out with `None`. The
    /// guest sees the disk change line go active.
    pub fn insert(&mut self, n: usize, image: Option<Box<dyn BlockBackend>>) -> io::Result<()> {
        let disk = match image {
            Some(image) => {
                let geometry = Geometry::for_size(image.len()).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, format!("{} bytes is not a floppy disk size", image.len()))
                })?;
                Some(Disk { image, geometry })
            }
            None => None,
        };
        self.drives[n].disk = disk;
        self.state.changed[n] = true;
        Ok(())
    }

    pub fn flush(&mut self) -> io::Result<()> {
        for d in self.drives.iter_mut().filter_map(|d| d.disk.as_mut()) {
            d.image.flush()?;
        }
        Ok(())
    }

    pub fn state_mut(&mut self) -> &mut State {
        &mut self.state
    }

    /// Resets the controller as the board's reset line does; the drives and their disks stay.
    pub fn power_on(&mut self) {
        let drives = std::mem::take(&mut self.drives);
        let changed = self.state.changed;
        *self = Fdc { drives, ..Fdc::default() };
        self.state.changed = changed;
    }

    pub fn read(&mut self, port: u16) -> u8 {
        match port & 7 {
            2 => self.dor,
            3 => self.tdr,
            4 => {
                if !self.result.is_empty() {
                    MSR_RQM | MSR_DIO | MSR_BUSY
                } else if !self.command.is_empty() {
                    MSR_RQM | MSR_BUSY
                } else {
                    MSR_RQM
                }
            }
            5 => {
                self.irq = false;
                self.result.pop_front().unwrap_or(0)
            }
            7 => {
                let d = (self.dor & 1) as usize;
                if self.drives[d].present { (self.state.changed[d] as u8) << 7 } else { 0xff }
            }
            _ => 0xff,
        }
    }

    pub fn write(&mut self, port: u16, v: u8, dma: &mut Dma, mem: &mut dyn DmaMemory) {
        match port & 7 {
            2 => {
                let leaving_reset = self.dor & DOR_RESET_OFF == 0 && v & DOR_RESET_OFF != 0;
                self.dor = v;
                if v & DOR_RESET_OFF == 0 {
                    self.command.clear();
                    self.result.clear();
                    self.irq = false;
                } else if leaving_reset {
                    self.reset();
                }
            }
            3 => self.tdr = v,
            4 => {
                self.state.rate = v & 3;
                if v & 0x80 != 0 {
                    self.reset();
                }
            }
            5 => {
                self.irq = false;
                self.result.clear();
                self.command.push(v);
                if self.command.len() >= command_len(self.command[0]) {
                    let cmd = std::mem::take(&mut self.command);
                    self.execute(&cmd, dma, mem);
                }
            }
            7 => self.state.rate = v & 3,
            _ => {}
        }
    }

    fn reset(&mut self) {
        self.command.clear();
        self.result.clear();
        self.seek_st0 = None;
        self.reset_senses = RESET_SENSES;
        self.irq = true;
    }

    fn execute(&mut self, cmd: &[u8], dma: &mut Dma, mem: &mut dyn DmaMemory) {
        let drive = cmd.get(1).map_or(0, |b| b & 3);
        let head = cmd.get(1).map_or(0, |b| b >> 2 & 1);
        let present = (drive as usize) < DRIVES && self.drives[drive as usize].present;
        match cmd[0] & 0x1f {
            0x08 => {
                self.irq = false;
                if self.reset_senses > 0 {
                    let d = RESET_SENSES - self.reset_senses;
                    self.reset_senses -= 1;
                    self.result.extend([0xc0 | d, self.state.track.get(d as usize).copied().unwrap_or(0)]);
                } else if let Some(st0) = self.seek_st0.take() {
                    let track = self.state.track.get((st0 & 3) as usize).copied().unwrap_or(0);
                    self.result.extend([st0, track]);
                } else {
                    self.result.push_back(ST0_INVALID);
                }
            }
            0x07 | 0x0f => {
                self.seek_st0 = Some(if present {
                    let d = drive as usize;
                    self.state.track[d] = if cmd[0] & 0x1f == 0x0f { cmd[2] } else { 0 };
                    self.state.head[d] = head;
                    if self.drives[d].disk.is_some() {
                        self.state.changed[d] = false;
                    }
                    ST0_SEEK_END | head << 2 | drive
                } else {
                    ST0_NO_DRIVE | ST0_SEEK_END | drive
                });
                self.irq = true;
            }
            0x04 => {
                let mut st3 = head << 2 | drive;
                if present {
                    let d = drive as usize;
                    st3 |= ST3_READY | ST3_TWO_SIDED;
                    if self.state.track[d] == 0 {
                        st3 |= ST3_TRACK0;
                    }
                    if self.drives[d].disk.as_ref().is_none_or(|disk| disk.image.read_only()) {
                        st3 |= ST3_WRITE_PROTECTED;
                    }
                }
                self.result.push_back(st3);
            }
            0x03 => self.state.specify = [cmd[1], cmd[2]],
            0x10 => self.result.push_back(0x90),
            0x12 => self.state.perpendicular = cmd[1],
            0x13 => {
                self.state.config = cmd[2];
                self.state.precomp = cmd[3];
            }
            0x14 => {
                self.state.lock = cmd[0] & 0x80 != 0;
                self.result.push_back((self.state.lock as u8) << 4);
            }
            0x18 => self.result.push_back(0x41),
            0x0e => {
                let s = &self.state;
                self.result.extend([s.track[0], s.track[1], 0, 0, s.specify[0], s.specify[1], 0]);
                self.result.extend([(s.lock as u8) << 7 | s.perpendicular & 0x7f, s.config, s.precomp]);
            }
            0x0a => self.read_id(drive, head),
            0x02 | 0x05 | 0x06 | 0x09 | 0x0c | 0x16 => self.transfer(cmd, dma, mem),
            0x0d => self.format(cmd, dma, mem),
            0x11 | 0x19 | 0x1d => {
                let chrn = [cmd[2], cmd[3], cmd[4], cmd[5]];
                self.finish([ST0_ABNORMAL | head << 2 | drive, ST1_NO_DATA, 0], chrn);
            }
            _ => self.result.push_back(ST0_INVALID),
        }
    }

    fn finish(&mut self, st: [u8; 3], chrn: [u8; 4]) {
        self.result.extend(st);
        self.result.extend(chrn);
        self.irq = true;
    }

    /// The ST0 and ST1 error bits for a read or write on `drive`, if its disk cannot be accessed.
    fn access_error(&self, drive: u8) -> Option<(u8, u8)> {
        let Some(d) = self.drives.get(drive as usize).filter(|d| d.present) else {
            return Some((ST0_NO_DRIVE, 0));
        };
        match &d.disk {
            Some(disk) if disk.geometry.rates & 1 << self.state.rate != 0 => None,
            _ => Some((ST0_ABNORMAL, ST1_MISSING_ADDRESS)),
        }
    }

    fn read_id(&mut self, drive: u8, head: u8) {
        let st0 = head << 2 | drive;
        if let Some((e0, e1)) = self.access_error(drive) {
            return self.finish([st0 | e0, e1, 0], [0, head, 1, 2]);
        }
        let d = drive as usize;
        let sectors = self.drives[d].disk.as_ref().unwrap().geometry.sectors;
        let r = self.state.sector[d].clamp(1, sectors);
        self.state.sector[d] = r % sectors + 1;
        self.finish([st0, 0, 0], [self.state.track[d], head, r, 2]);
    }

    /// READ DATA, WRITE DATA and their variants, and VERIFY.
    fn transfer(&mut self, cmd: &[u8], dma: &mut Dma, mem: &mut dyn DmaMemory) {
        let op = cmd[0] & 0x1f;
        let mt = cmd[0] & 0x80 != 0;
        let writing = matches!(op, 0x05 | 0x09);
        let verify = op == 0x16;
        let drive = cmd[1] & 3;
        let d = drive as usize;
        let (mut c, mut h, mut r, n, eot) = (cmd[2], cmd[3] & 1, cmd[4], cmd[5], cmd[6]);
        if op == 0x02 {
            r = 1;
        }
        let mut st0 = drive;
        let mut st1 = 0;
        if let Some((e0, e1)) = self.access_error(drive) {
            return self.finish([st0 | h << 2 | e0, e1, 0], [c, h, r, n]);
        }
        self.state.track[d] = c;
        let disk = self.drives[d].disk.as_mut().unwrap();
        let g = disk.geometry;
        if writing && disk.image.read_only() {
            st0 |= ST0_ABNORMAL;
            st1 |= ST1_NOT_WRITABLE;
        } else if !verify && !dma.ready(DMA_CHANNEL, !writing) {
            st0 |= ST0_ABNORMAL;
            st1 |= ST1_OVERRUN;
        } else if n != 2 {
            st0 |= ST0_ABNORMAL;
            st1 |= ST1_NO_DATA;
        } else {
            let mut buf = [0u8; SECTOR];
            loop {
                if c >= g.tracks || h >= g.heads || r == 0 || r > g.sectors {
                    st0 |= ST0_ABNORMAL;
                    st1 |= ST1_NO_DATA;
                    break;
                }
                let lba = (c as u64 * g.heads as u64 + h as u64) * g.sectors as u64 + r as u64 - 1;
                let off = lba * SECTOR as u64;
                let (moved, tc) = if verify {
                    (SECTOR, false)
                } else if writing {
                    let (moved, tc) = dma.transfer(DMA_CHANNEL, mem, &mut buf);
                    buf[moved..].fill(0);
                    if disk.image.write_at(off, &buf).is_err() {
                        st0 |= ST0_ABNORMAL;
                        st1 |= ST1_NOT_WRITABLE;
                        break;
                    }
                    (moved, tc)
                } else {
                    if disk.image.read_at(off, &mut buf).is_err() {
                        st0 |= ST0_ABNORMAL;
                        st1 |= ST1_NO_DATA;
                        break;
                    }
                    dma.transfer(DMA_CHANNEL, mem, &mut buf)
                };
                let last_on_cylinder = r >= eot && !(mt && h == 0);
                (c, h, r) = next_sector(c, h, r, eot, mt);
                if tc || moved < SECTOR {
                    break;
                }
                if last_on_cylinder {
                    if !verify {
                        st0 |= ST0_ABNORMAL;
                        st1 |= ST1_END_OF_CYLINDER;
                    }
                    break;
                }
            }
        }
        self.state.head[d] = h;
        self.state.sector[d] = r;
        self.finish([st0 | h << 2, st1, 0], [c, h, r, n]);
    }

    fn format(&mut self, cmd: &[u8], dma: &mut Dma, mem: &mut dyn DmaMemory) {
        let drive = cmd[1] & 3;
        let head = cmd[1] >> 2 & 1;
        let (n, count, fill) = (cmd[2], cmd[3], cmd[5]);
        let st0 = head << 2 | drive;
        if let Some((e0, e1)) = self.access_error(drive) {
            return self.finish([st0 | e0, e1, 0], [0, head, 1, n]);
        }
        let d = drive as usize;
        let track = self.state.track[d];
        let disk = self.drives[d].disk.as_mut().unwrap();
        if disk.image.read_only() {
            return self.finish([st0 | ST0_ABNORMAL, ST1_NOT_WRITABLE, 0], [track, head, 1, n]);
        }
        if !dma.ready(DMA_CHANNEL, false) {
            return self.finish([st0 | ST0_ABNORMAL, ST1_OVERRUN, 0], [track, head, 1, n]);
        }
        let g = disk.geometry;
        let mut id = [track, head, 1, n];
        let sector = [fill; SECTOR];
        for _ in 0..count {
            let (moved, tc) = dma.transfer(DMA_CHANNEL, mem, &mut id);
            if moved < id.len() {
                break;
            }
            let [c, h, r, _] = id;
            if c < g.tracks && h < g.heads && (1..=g.sectors).contains(&r) {
                let lba = (c as u64 * g.heads as u64 + h as u64) * g.sectors as u64 + r as u64 - 1;
                if disk.image.write_at(lba * SECTOR as u64, &sector).is_err() {
                    return self.finish([st0 | ST0_ABNORMAL, ST1_NOT_WRITABLE, 0], id);
                }
            }
            if tc {
                break;
            }
        }
        self.finish([st0, 0, 0], id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Mem(Vec<u8>);

    impl DmaMemory for Mem {
        fn read_phys(&mut self, addr: u32, buf: &mut [u8]) {
            buf.copy_from_slice(&self.0[addr as usize..addr as usize + buf.len()]);
        }
        fn write_phys(&mut self, addr: u32, buf: &[u8]) {
            self.0[addr as usize..addr as usize + buf.len()].copy_from_slice(buf);
        }
    }

    struct Pc {
        fdc: Fdc,
        dma: Dma,
        mem: Mem,
    }

    impl Pc {
        fn new() -> Pc {
            Pc { fdc: Fdc::default(), dma: Dma::new(), mem: Mem(vec![0; 0x2_0000]) }
        }

        /// A PC with drive A holding a 1.44 MB disk whose sectors are filled with their LBA.
        fn with_disk(read_only: bool) -> Pc {
            let mut pc = Pc::new();
            let mut data = vec![0u8; 1_474_560];
            for (i, s) in data.chunks_mut(SECTOR).enumerate() {
                s.fill(i as u8);
            }
            pc.fdc.add_drive(0);
            pc.fdc.insert(0, Some(Box::new(ide::MemBackend::new(data, read_only)))).unwrap();
            pc.out(0x3f2, 0x1c);
            for _ in 0..4 {
                pc.sense();
            }
            pc
        }

        fn out(&mut self, port: u16, v: u8) {
            self.fdc.write(port, v, &mut self.dma, &mut self.mem);
        }

        fn command(&mut self, bytes: &[u8]) -> Vec<u8> {
            for &b in bytes {
                self.out(0x3f5, b);
            }
            let mut out = Vec::new();
            while self.fdc.read(0x3f4) & MSR_DIO != 0 {
                out.push(self.fdc.read(0x3f5));
            }
            out
        }

        fn sense(&mut self) -> Vec<u8> {
            self.command(&[0x08])
        }

        fn dma(&mut self, mode: u8, addr: u16, len: u16) {
            let count = len - 1;
            for (port, v) in [(0x0a, 6), (0x0c, 0), (0x0b, mode), (0x04, addr as u8), (0x04, (addr >> 8) as u8)] {
                self.dma.write(port, v);
            }
            for (port, v) in [(0x81, 0), (0x05, count as u8), (0x05, (count >> 8) as u8), (0x0a, 2)] {
                self.dma.write(port, v);
            }
        }

        fn image(&mut self, off: usize, len: usize) -> Vec<u8> {
            let mut buf = vec![0; len];
            self.fdc.drives[0].disk.as_mut().unwrap().image.read_at(off as u64, &mut buf).unwrap();
            buf
        }
    }

    #[test]
    fn reset_raises_the_interrupt_and_answers_four_senses() {
        let mut pc = Pc::new();
        pc.out(0x3f2, 0x08);
        pc.out(0x3f2, 0x0c);
        assert!(pc.fdc.irq());
        for d in 0..4 {
            assert_eq!(pc.sense(), [0xc0 | d, 0]);
        }
        assert!(!pc.fdc.irq());
        assert_eq!(pc.sense(), [0x80]);
    }

    #[test]
    fn recalibrate_reports_a_missing_drive() {
        let mut pc = Pc::new();
        pc.out(0x3f2, 0x0c);
        for _ in 0..4 {
            pc.sense();
        }
        pc.out(0x3f5, 0x07);
        assert_eq!(pc.fdc.read(0x3f4) & MSR_BUSY, MSR_BUSY);
        pc.out(0x3f5, 0x01);
        assert!(pc.fdc.irq());
        assert_eq!(pc.sense(), [0x71, 0]);
    }

    #[test]
    fn version_says_82077() {
        let mut pc = Pc::new();
        assert_eq!(pc.command(&[0x10]), [0x90]);
        assert_eq!(pc.fdc.read(0x3f4), MSR_RQM);
    }

    #[test]
    fn reading_the_result_drops_the_interrupt_for_the_next_command() {
        let mut pc = Pc::with_disk(false);
        pc.dma(0x46, 0x1000, SECTOR as u16);
        pc.command(&[0x66, 0x00, 0, 0, 1, 2, 1, 0x1b, 0xff]);
        assert!(!pc.fdc.irq());
        pc.dma(0x46, 0x1000, SECTOR as u16);
        for b in [0x66, 0x00, 0, 0, 1, 2, 1, 0x1b, 0xff] {
            pc.out(0x3f5, b);
        }
        assert!(pc.fdc.irq());
    }

    #[test]
    fn seek_moves_the_head_and_reports_the_track() {
        let mut pc = Pc::with_disk(false);
        assert!(pc.command(&[0x0f, 0x00, 5]).is_empty());
        assert!(pc.fdc.irq());
        assert_eq!(pc.sense(), [0x20, 5]);
    }

    #[test]
    fn read_data_copies_sectors_into_memory_by_dma() {
        let mut pc = Pc::with_disk(false);
        pc.dma(0x46, 0x1000, 2 * SECTOR as u16);
        let res = pc.command(&[0xe6, 0x04, 1, 1, 17, 2, 18, 0x1b, 0xff]);
        assert_eq!(res, [0x00, 0, 0, 2, 0, 1, 2]);
        let lba = 3 * 18 + 16;
        assert!(pc.mem.0[0x1000..0x1200].iter().all(|&b| b == lba));
        assert!(pc.mem.0[0x1200..0x1400].iter().all(|&b| b == lba + 1));
        assert_eq!(pc.mem.0[0x1400], 0);
    }

    #[test]
    fn multitrack_read_continues_on_the_second_head() {
        let mut pc = Pc::with_disk(false);
        pc.dma(0x46, 0x1000, 2 * SECTOR as u16);
        let res = pc.command(&[0xe6, 0x00, 0, 0, 18, 2, 18, 0x1b, 0xff]);
        assert_eq!(res, [0x04, 0, 0, 0, 1, 2, 2]);
        assert!(pc.mem.0[0x1000..0x1200].iter().all(|&b| b == 17));
        assert!(pc.mem.0[0x1200..0x1400].iter().all(|&b| b == 18));
    }

    #[test]
    fn read_past_the_end_of_the_cylinder_ends_abnormally() {
        let mut pc = Pc::with_disk(false);
        pc.dma(0x46, 0x1000, 4 * SECTOR as u16);
        let res = pc.command(&[0x66, 0x00, 0, 0, 17, 2, 18, 0x1b, 0xff]);
        assert_eq!(res, [0x40, 0x80, 0, 1, 0, 1, 2]);
    }

    #[test]
    fn write_data_stores_memory_on_the_disk() {
        let mut pc = Pc::with_disk(false);
        pc.mem.0[0x3000..0x3200].fill(0xab);
        pc.dma(0x4a, 0x3000, SECTOR as u16);
        let res = pc.command(&[0xc5, 0x00, 2, 0, 3, 2, 3, 0x1b, 0xff]);
        assert_eq!(res, [0x04, 0, 0, 2, 1, 1, 2]);
        let off = (2 * 36 + 2) * SECTOR;
        assert!(pc.image(off, SECTOR).iter().all(|&b| b == 0xab));
        assert!(pc.image(off + SECTOR, 1)[0] != 0xab);
    }

    #[test]
    fn writing_a_write_protected_disk_fails() {
        let mut pc = Pc::with_disk(true);
        pc.dma(0x4a, 0x3000, SECTOR as u16);
        let res = pc.command(&[0xc5, 0x00, 0, 0, 1, 2, 1, 0x1b, 0xff]);
        assert_eq!(&res[..2], [0x40, ST1_NOT_WRITABLE]);
        assert_eq!(pc.command(&[0x04, 0x00])[0] & ST3_WRITE_PROTECTED, ST3_WRITE_PROTECTED);
    }

    #[test]
    fn reading_at_the_wrong_data_rate_finds_no_address_mark() {
        let mut pc = Pc::with_disk(false);
        pc.out(0x3f7, 2);
        pc.dma(0x46, 0x1000, SECTOR as u16);
        let res = pc.command(&[0x66, 0x00, 0, 0, 1, 2, 18, 0x1b, 0xff]);
        assert_eq!(&res[..2], [0x40, ST1_MISSING_ADDRESS]);
    }

    #[test]
    fn reading_an_empty_drive_fails() {
        let mut pc = Pc::new();
        pc.fdc.add_drive(0);
        pc.out(0x3f2, 0x1c);
        pc.dma(0x46, 0x1000, SECTOR as u16);
        let res = pc.command(&[0x66, 0x00, 0, 0, 1, 2, 18, 0x1b, 0xff]);
        assert_eq!(res[0] & 0xc0, ST0_ABNORMAL);
    }

    #[test]
    fn format_fills_the_sectors_named_by_the_ids() {
        let mut pc = Pc::with_disk(false);
        pc.command(&[0x0f, 0x00, 3]);
        pc.sense();
        let ids: Vec<u8> = (1..=18).flat_map(|r| [3, 0, r, 2]).collect();
        pc.mem.0[0x4000..0x4000 + ids.len()].copy_from_slice(&ids);
        pc.dma(0x4a, 0x4000, ids.len() as u16);
        let res = pc.command(&[0x4d, 0x00, 2, 18, 0x54, 0xf6]);
        assert_eq!(res[..3], [0, 0, 0]);
        let off = 3 * 36 * SECTOR;
        assert!(pc.image(off, 18 * SECTOR).iter().all(|&b| b == 0xf6));
        assert!(pc.image(off + 18 * SECTOR, 1)[0] != 0xf6);
    }

    #[test]
    fn disk_change_line_clears_after_a_seek_with_a_disk_in() {
        let mut pc = Pc::with_disk(false);
        assert_eq!(pc.fdc.read(0x3f7) & 0x80, 0x80);
        pc.command(&[0x0f, 0x00, 1]);
        pc.sense();
        assert_eq!(pc.fdc.read(0x3f7) & 0x80, 0);
        pc.fdc.insert(0, None).unwrap();
        assert_eq!(pc.fdc.read(0x3f7) & 0x80, 0x80);
    }

    #[test]
    fn read_id_reports_the_current_track() {
        let mut pc = Pc::with_disk(false);
        pc.command(&[0x0f, 0x00, 7]);
        pc.sense();
        let res = pc.command(&[0x4a, 0x00]);
        assert_eq!(&res[..4], [0, 0, 0, 7]);
        assert_eq!(res[6], 2);
    }

    #[test]
    fn odd_image_sizes_are_refused() {
        let mut f = Fdc::default();
        f.add_drive(0);
        assert!(f.insert(0, Some(Box::new(ide::MemBackend::new(vec![0; 1000], false)))).is_err());
    }
}
