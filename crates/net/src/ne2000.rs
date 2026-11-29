//! NE2000-compatible PCI card: a Realtek RTL8029AS (PCI 10EC:8029), which is
//! a DP8390 core with 16 KiB of buffer RAM behind a remote DMA data port.
//!
//! Closely follows QEMU's hw/net/ne2000.c and hw/net/ne2000-pci.c
//! (Copyright (c) 2003-2004 Fabrice Bellard; GPL-2.0-or-later). Unlike QEMU,
//! the receive filter uses PAR0-5, a full ring raises ISR.OVW, and the
//! "send packet" remote DMA command is implemented.

use crate::Backend;
use crate::Stats;

pub const PCI_VENDOR: u16 = 0x10ec;
pub const PCI_DEVICE: u16 = 0x8029;
pub const PCI_REVISION: u8 = 0;
/// Network controller, Ethernet.
pub const PCI_CLASS_CODE: u32 = 0x02_00_00;
/// Size of the I/O BAR, the card's only BAR.
pub const REGS_SIZE: u32 = 0x20;

const CR_STP: u8 = 0x01;
const CR_TXP: u8 = 0x04;
const CR_RD_MASK: u8 = 0x38;
const CR_RD_READ: u8 = 0x08;
const CR_RD_WRITE: u8 = 0x10;
const CR_RD_SEND: u8 = 0x18;
const CR_RD_ABORT: u8 = 0x20;

/// Interrupt status and mask bits.
pub mod isr {
    pub const PRX: u8 = 0x01;
    pub const PTX: u8 = 0x02;
    pub const OVW: u8 = 0x10;
    pub const RDC: u8 = 0x40;
    pub const RST: u8 = 0x80;
}

const RCR_AR: u8 = 0x02;
const RCR_AB: u8 = 0x04;
const RCR_AM: u8 = 0x08;
const RCR_PRO: u8 = 0x10;
const RCR_MON: u8 = 0x20;

const RSR_PRX: u8 = 0x01;
const RSR_PHY: u8 = 0x20;
const TSR_PTX: u8 = 0x01;
const TCR_LOOPBACK: u8 = 0x06;
const DCR_WTS: u8 = 0x01;

const DATA_PORT: u8 = 0x10;
const RESET_PORT: u8 = 0x18;

const PROM_SIZE: u16 = 32;
const RAM_START: u16 = 0x4000;
const RAM_SIZE: usize = 0x4000;
const RAM_START_PAGE: u8 = 0x40;
const RAM_END_PAGE: u8 = 0x80;
const MIN_FRAME: usize = 60;
const PAGE: u32 = 256;

enum Rx {
    Consumed,
    /// Stopped, or the ring has no room: offer the frame again later.
    Retry {
        full: bool,
    },
}

#[derive(snapshot::Snap)]
pub struct Ne2000 {
    mac: [u8; 6],
    prom: [u8; PROM_SIZE as usize],
    ram: Vec<u8>,
    cmd: u8,
    pstart: u8,
    pstop: u8,
    bnry: u8,
    curr: u8,
    tpsr: u8,
    tbcr: u16,
    rsar: u16,
    rbcr: u16,
    isr: u8,
    imr: u8,
    rcr: u8,
    tcr: u8,
    dcr: u8,
    tsr: u8,
    rsr: u8,
    par: [u8; 6],
    mar: [u8; 8],
    /// Where BNRY goes once a "send packet" remote read completes.
    send_next: Option<u8>,
    #[snap(skip)]
    backend: Box<dyn Backend>,
    #[snap(skip)]
    pending_rx: Option<Vec<u8>>,
    #[snap(skip)]
    pub stats: Stats,
}

/// The multicast filter hash, as QEMU's `net_crc32` computes it.
fn multicast_hash(mac: &[u8]) -> usize {
    let mut crc = 0xffff_ffffu32;
    for &byte in mac {
        let mut b = byte;
        for _ in 0..8 {
            let carry = (crc >> 31) ^ (b & 1) as u32;
            crc <<= 1;
            b >>= 1;
            if carry != 0 {
                crc = (crc ^ 0x04c1_1db6) | carry;
            }
        }
    }
    (crc >> 26) as usize
}

impl Ne2000 {
    pub fn new(mac: [u8; 6], backend: Box<dyn Backend>) -> Self {
        let mut nic = Ne2000 {
            mac,
            prom: [0; PROM_SIZE as usize],
            ram: vec![0; RAM_SIZE],
            cmd: 0,
            pstart: 0,
            pstop: 0,
            bnry: 0,
            curr: 0,
            tpsr: 0,
            tbcr: 0,
            rsar: 0,
            rbcr: 0,
            isr: 0,
            imr: 0,
            rcr: 0,
            tcr: 0,
            dcr: 0,
            tsr: 0,
            rsr: 0,
            par: mac,
            mar: [0; 8],
            send_next: None,
            backend,
            pending_rx: None,
            stats: Stats::default(),
        };
        nic.reset();
        nic
    }

    /// Plugs the card into another network. A frame the old one delivered
    /// but the guest has not taken yet is dropped.
    pub fn set_backend(&mut self, backend: Box<dyn Backend>) {
        self.backend = backend;
        self.pending_rx = None;
    }

    /// The INTA# level.
    pub fn irq(&self) -> bool {
        self.isr & self.imr & 0x7f != 0
    }

    /// PCI reset, and also what a read of the reset port does. The ring
    /// setup, PAR and MAR survive, as on the DP8390.
    pub fn reset(&mut self) {
        let mut prom16 = [0u8; 16];
        prom16[..6].copy_from_slice(&self.mac);
        prom16[14] = 0x57;
        prom16[15] = 0x57;
        for (i, b) in prom16.into_iter().enumerate() {
            self.prom[2 * i] = b;
            self.prom[2 * i + 1] = b;
        }
        self.cmd = CR_STP | CR_RD_ABORT;
        self.isr = isr::RST;
        self.imr = 0;
        self.tcr = 0;
        self.dcr = 0;
        self.send_next = None;
        self.pending_rx = None;
    }

    /// The card has no timers.
    pub fn next_event_ns(&self) -> Option<u64> {
        None
    }

    /// Hands the guest whatever frames the backend has.
    pub fn poll(&mut self, _now: u64) {
        self.receive_pending();
    }

    fn receive_pending(&mut self) {
        loop {
            let (frame, fresh) = match self.pending_rx.take() {
                Some(f) => (f, false),
                None => match self.backend.recv() {
                    Some(f) => (f, true),
                    None => return,
                },
            };
            if let Rx::Retry { full } = self.receive(&frame, false) {
                if full && fresh {
                    self.isr |= isr::OVW;
                }
                self.pending_rx = Some(frame);
                return;
            }
        }
    }

    /// RSR's PHY bit for a frame the filter accepts, or None if it drops it.
    fn address_filter(&self, frame: &[u8]) -> Option<u8> {
        let group = frame[0] & 1 != 0;
        let phy = if group { RSR_PHY } else { 0 };
        if self.rcr & RCR_PRO != 0 {
            return Some(phy);
        }
        if frame[..6] == [0xff; 6] {
            return (self.rcr & RCR_AB != 0).then_some(phy);
        }
        if group {
            let h = multicast_hash(&frame[..6]);
            let hit = self.rcr & RCR_AM != 0 && self.mar[h >> 3] & 1 << (h & 7) != 0;
            return hit.then_some(phy);
        }
        (frame[..6] == self.par).then_some(0)
    }

    /// Free bytes in the ring between CURR and BNRY. CURR == BNRY reads as
    /// empty, so the card always leaves at least one page unwritten.
    fn ring_room(&self) -> u32 {
        let start = self.pstart as u32 * PAGE;
        let stop = self.pstop as u32 * PAGE;
        let index = self.curr as u32 * PAGE;
        let boundary = self.bnry as u32 * PAGE;
        if index < boundary { boundary - index } else { (stop - start) - (index - boundary) }
    }

    /// `looped` frames come from our own transmitter; short ones are runts.
    fn receive(&mut self, frame: &[u8], looped: bool) -> Rx {
        if self.cmd & CR_STP != 0 {
            return Rx::Retry { full: false };
        }
        if frame.len() < 6 || (looped && frame.len() < MIN_FRAME && self.rcr & RCR_AR == 0) {
            self.stats.rx_dropped += 1;
            return Rx::Consumed;
        }
        let padded;
        let frame = if frame.len() < MIN_FRAME && !looped {
            padded = [frame, &[0; MIN_FRAME][frame.len()..]].concat();
            &padded[..]
        } else {
            frame
        };
        let Some(phy) = self.address_filter(frame) else {
            self.stats.rx_dropped += 1;
            return Rx::Consumed;
        };
        if self.rcr & RCR_MON != 0 {
            self.stats.rx_dropped += 1;
            return Rx::Consumed;
        }
        let ring_ok =
            self.pstart >= RAM_START_PAGE && self.pstart < self.pstop && self.pstop <= RAM_END_PAGE && (self.pstart..self.pstop).contains(&self.curr);
        if !ring_ok {
            return Rx::Retry { full: true };
        }
        let start = self.pstart as u32 * PAGE;
        let stop = self.pstop as u32 * PAGE;
        let total_len = frame.len() as u32 + 4;
        let needed = (total_len + 4 + PAGE - 1) & !(PAGE - 1);
        if needed >= self.ring_room() {
            return Rx::Retry { full: true };
        }
        let mut index = self.curr as u32 * PAGE;
        let mut next = index + needed;
        if next >= stop {
            next -= stop - start;
        }
        self.rsr = RSR_PRX | phy;
        let header = [self.rsr, (next / PAGE) as u8, total_len as u8, (total_len >> 8) as u8];
        self.ram_slice(index, 4).copy_from_slice(&header);
        index += 4;
        let mut data = frame;
        while !data.is_empty() {
            let len = data.len().min((stop - index) as usize);
            self.ram_slice(index, len).copy_from_slice(&data[..len]);
            data = &data[len..];
            index += len as u32;
            if index == stop {
                index = start;
            }
        }
        self.curr = (next / PAGE) as u8;
        self.isr |= isr::PRX;
        self.stats.rx_frames += 1;
        Rx::Consumed
    }

    fn ram_slice(&mut self, addr: u32, len: usize) -> &mut [u8] {
        let at = addr as usize - RAM_START as usize;
        &mut self.ram[at..at + len]
    }

    fn mem_read(&self, addr: u16) -> u8 {
        match addr {
            0..PROM_SIZE => self.prom[addr as usize],
            RAM_START..0x8000 => self.ram[(addr - RAM_START) as usize],
            _ => 0xff,
        }
    }

    fn mem_write(&mut self, addr: u16, val: u8) {
        if (RAM_START..0x8000).contains(&addr) {
            self.ram[(addr - RAM_START) as usize] = val;
        }
    }

    fn transmit(&mut self) {
        let start = self.tpsr as usize * PAGE as usize;
        let len = self.tbcr as usize;
        let ram = RAM_START as usize..RAM_START as usize + RAM_SIZE;
        if ram.contains(&start) && start + len <= ram.end {
            let frame = self.ram[start - ram.start..][..len].to_vec();
            self.stats.tx_frames += 1;
            if self.tcr & TCR_LOOPBACK != 0 {
                if let Rx::Retry { .. } = self.receive(&frame, true) {
                    self.stats.rx_dropped += 1;
                }
            } else {
                self.backend.send(&frame);
            }
        }
        self.tsr = TSR_PTX;
        self.isr |= isr::PTX;
        self.cmd &= !CR_TXP;
    }

    fn dma_advance(&mut self, len: u16) {
        self.rsar = self.rsar.wrapping_add(len);
        if self.rsar == self.pstop as u16 * PAGE as u16 {
            self.rsar = self.pstart as u16 * PAGE as u16;
        }
        if self.rbcr <= len {
            self.rbcr = 0;
            self.isr |= isr::RDC;
            if let Some(next) = self.send_next.take() {
                self.bnry = next;
            }
        } else {
            self.rbcr -= len;
        }
    }

    fn dma_width(&self, size: u8) -> u16 {
        match size {
            4 => 4,
            _ if self.dcr & DCR_WTS != 0 => 2,
            _ => 1,
        }
    }

    fn data_read(&mut self, size: u8) -> u32 {
        let width = self.dma_width(size);
        let addr = if width > 1 { self.rsar & !1 } else { self.rsar };
        let v = (0..width).fold(0, |acc, i| acc | (self.mem_read(addr.wrapping_add(i)) as u32) << (8 * i));
        self.dma_advance(width);
        v
    }

    fn data_write(&mut self, size: u8, val: u32) {
        let width = self.dma_width(size);
        let addr = if width > 1 { self.rsar & !1 } else { self.rsar };
        for i in 0..width {
            self.mem_write(addr.wrapping_add(i), (val >> (8 * i)) as u8);
        }
        self.dma_advance(width);
    }

    /// Reads a register. `size` is 1, 2 or 4.
    pub fn read(&mut self, off: u8, size: u8, _now: u64) -> u32 {
        self.stats.reads += 1;
        match off {
            DATA_PORT..RESET_PORT => self.data_read(size),
            RESET_PORT..=0x1f => {
                self.reset();
                0
            }
            _ => (0..size).fold(0, |acc, i| acc | (self.reg_read(off + i) as u32) << (8 * i)),
        }
    }

    /// Writes a register. `size` is 1, 2 or 4.
    pub fn write(&mut self, off: u8, size: u8, val: u32, _now: u64) {
        self.stats.writes += 1;
        match off {
            DATA_PORT..RESET_PORT => self.data_write(size, val),
            RESET_PORT..=0x1f => {}
            _ => {
                for i in 0..size {
                    self.reg_write(off + i, (val >> (8 * i)) as u8);
                }
            }
        }
    }

    fn reg_read(&self, off: u8) -> u8 {
        if off >= DATA_PORT {
            return 0;
        }
        if off == 0 {
            return self.cmd;
        }
        match off | (self.cmd >> 6) << 4 {
            0x03 => self.bnry,
            0x04 => self.tsr,
            0x07 => self.isr,
            0x08 => self.rsar as u8,
            0x09 => (self.rsar >> 8) as u8,
            0x0a => 0x50,
            0x0b => 0x43,
            0x0c => self.rsr,
            o @ 0x11..=0x16 => self.par[(o - 0x11) as usize],
            0x17 => self.curr,
            o @ 0x18..=0x1f => self.mar[(o - 0x18) as usize],
            0x21 => self.pstart,
            0x22 => self.pstop,
            0x24 => self.tpsr,
            0x2c => self.rcr,
            0x2d => self.tcr,
            0x2e => self.dcr,
            0x2f => self.imr,
            // RTL8029 CONFIG2 and CONFIG3: 10BASE-T, full duplex.
            0x35 | 0x36 => 0x40,
            _ => 0,
        }
    }

    fn reg_write(&mut self, off: u8, val: u8) {
        if off >= DATA_PORT {
            return;
        }
        if off == 0 {
            self.write_cr(val);
            return;
        }
        let lo = |w: u16| (w & 0xff00) | val as u16;
        let hi = |w: u16| (w & 0x00ff) | (val as u16) << 8;
        match off | (self.cmd >> 6) << 4 {
            0x01 if val <= RAM_END_PAGE => self.pstart = val,
            0x02 if val <= RAM_END_PAGE => self.pstop = val,
            0x03 if val < RAM_END_PAGE => {
                self.bnry = val;
                self.receive_pending();
            }
            0x04 => self.tpsr = val,
            0x05 => self.tbcr = lo(self.tbcr),
            0x06 => self.tbcr = hi(self.tbcr),
            0x07 => self.isr &= !(val & 0x7f),
            0x08 => self.rsar = lo(self.rsar),
            0x09 => self.rsar = hi(self.rsar),
            0x0a => self.rbcr = lo(self.rbcr),
            0x0b => self.rbcr = hi(self.rbcr),
            0x0c => self.rcr = val,
            0x0d => self.tcr = val,
            0x0e => self.dcr = val,
            0x0f => self.imr = val,
            o @ 0x11..=0x16 => self.par[(o - 0x11) as usize] = val,
            0x17 if val < RAM_END_PAGE => self.curr = val,
            o @ 0x18..=0x1f => self.mar[(o - 0x18) as usize] = val,
            _ => {}
        }
    }

    fn write_cr(&mut self, val: u8) {
        self.cmd = val;
        if val & CR_STP != 0 {
            self.isr |= isr::RST;
            return;
        }
        self.isr &= !isr::RST;
        self.send_next = None;
        if val & CR_RD_MASK == CR_RD_SEND {
            self.rsar = self.bnry as u16 * PAGE as u16;
            let header = self.rsar;
            self.send_next = Some(self.mem_read(header + 1));
            self.rbcr = u16::from_le_bytes([self.mem_read(header + 2), self.mem_read(header + 3)]);
        }
        if matches!(val & CR_RD_MASK, CR_RD_READ | CR_RD_WRITE | CR_RD_SEND) && self.rbcr == 0 {
            self.isr |= isr::RDC;
        }
        if val & CR_TXP != 0 {
            self.transmit();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::DEFAULT_MAC;

    #[derive(Default)]
    struct Wire {
        sent: Vec<Vec<u8>>,
        incoming: VecDeque<Vec<u8>>,
    }

    #[derive(Clone, Default)]
    struct FakeBackend(Arc<Mutex<Wire>>);

    impl Backend for FakeBackend {
        fn send(&mut self, frame: &[u8]) {
            self.0.lock().unwrap().sent.push(frame.to_vec());
        }

        fn recv(&mut self) -> Option<Vec<u8>> {
            self.0.lock().unwrap().incoming.pop_front()
        }
    }

    const OTHER_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0xaa, 0xbb, 0xcc];
    const TX_PAGE: u8 = 0x40;
    const RX_START: u8 = 0x46;
    const RX_STOP: u8 = 0x80;

    struct Rig {
        nic: Ne2000,
        wire: FakeBackend,
    }

    impl Rig {
        fn new() -> Rig {
            let wire = FakeBackend::default();
            Rig { nic: Ne2000::new(DEFAULT_MAC, Box::new(wire.clone())), wire }
        }

        fn r8(&mut self, off: u8) -> u8 {
            self.nic.read(off, 1, 0) as u8
        }

        fn w8(&mut self, off: u8, v: u8) {
            self.nic.write(off, 1, v as u32, 0);
        }

        fn page(&mut self, p: u8) {
            self.w8(0, (p << 6) | CR_RD_ABORT | 0x02);
        }

        /// Sets the card up as Linux's 8390 driver does, in word mode.
        fn start(&mut self, rcr: u8, pstart: u8, pstop: u8) {
            self.r8(RESET_PORT);
            self.w8(0, CR_STP | CR_RD_ABORT);
            self.w8(0x0e, 0x49);
            self.w8(0x01, pstart);
            self.w8(0x02, pstop);
            self.w8(0x03, pstart);
            self.w8(0x0c, rcr);
            self.w8(0x07, 0xff);
            self.w8(0x0f, 0x3f);
            self.w8(0, 0x40 | CR_STP | CR_RD_ABORT);
            self.w8(0x07, pstart + 1);
            self.page(0);
        }

        fn remote(&mut self, cmd: u8, addr: u16, count: u16) {
            self.w8(0x08, addr as u8);
            self.w8(0x09, (addr >> 8) as u8);
            self.w8(0x0a, count as u8);
            self.w8(0x0b, (count >> 8) as u8);
            self.w8(0, cmd | 0x02);
        }

        fn read_mem(&mut self, addr: u16, len: u16) -> Vec<u8> {
            self.remote(CR_RD_READ, addr, len);
            (0..len.div_ceil(2)).flat_map(|_| (self.nic.read(DATA_PORT, 2, 0) as u16).to_le_bytes()).take(len as usize).collect()
        }

        fn deliver(&mut self, frame: Vec<u8>) {
            self.wire.0.lock().unwrap().incoming.push_back(frame);
            self.nic.poll(0);
        }
    }

    fn frame_to(dst: [u8; 6], len: usize) -> Vec<u8> {
        let mut f = dst.to_vec();
        f.extend_from_slice(&OTHER_MAC);
        f.extend_from_slice(&[0x08, 0x00]);
        f.extend((0..len - 14).map(|i| i as u8));
        f
    }

    #[test]
    fn prom_holds_the_mac_doubled() {
        let mut r = Rig::new();
        r.start(RCR_AB, RX_START, RX_STOP);
        let prom = r.read_mem(0, 32);
        let mac: Vec<u8> = (0..6).map(|i| prom[2 * i]).collect();
        assert_eq!(mac, DEFAULT_MAC);
        assert!((0..16).all(|i| prom[2 * i] == prom[2 * i + 1]));
        assert_eq!(prom[28..32], [0x57; 4]);
        assert_ne!(r.r8(0x07) & isr::RDC, 0);
    }

    #[test]
    fn identifies_as_an_rtl8029() {
        let mut r = Rig::new();
        r.page(0);
        assert_eq!((r.r8(0x0a), r.r8(0x0b)), (0x50, 0x43));
    }

    #[test]
    fn reset_port_sets_isr_rst_and_stops_the_card() {
        let mut r = Rig::new();
        r.start(RCR_AB, RX_START, RX_STOP);
        assert_eq!(r.r8(0x07) & isr::RST, 0);
        r.r8(0x1f);
        assert_ne!(r.r8(0x07) & isr::RST, 0);
        assert_eq!(r.r8(0) & CR_STP, CR_STP);
        assert!(!r.nic.irq(), "RST never interrupts");
    }

    #[test]
    fn transmitted_frame_reaches_the_backend() {
        let mut r = Rig::new();
        r.start(RCR_AB, RX_START, RX_STOP);
        let frame = frame_to(OTHER_MAC, 64);
        r.remote(CR_RD_WRITE, TX_PAGE as u16 * 256, 64);
        for pair in frame.chunks(4) {
            r.nic.write(DATA_PORT, 4, u32::from_le_bytes(pair.try_into().unwrap()), 0);
        }
        assert_ne!(r.r8(0x07) & isr::RDC, 0);
        r.w8(0x04, TX_PAGE);
        r.w8(0x05, 64);
        r.w8(0x06, 0);
        r.w8(0, CR_TXP | CR_RD_ABORT | 0x02);
        assert_eq!(r.wire.0.lock().unwrap().sent, vec![frame]);
        assert_ne!(r.r8(0x07) & isr::PTX, 0);
        assert_eq!(r.r8(0x04), TSR_PTX);
        assert_eq!(r.r8(0) & CR_TXP, 0);
        assert!(r.nic.irq());
    }

    #[test]
    fn received_frame_lands_in_the_ring_and_interrupts() {
        let mut r = Rig::new();
        r.start(RCR_AB, RX_START, RX_STOP);
        r.w8(0x07, 0xff);
        assert!(!r.nic.irq());
        let frame = frame_to(DEFAULT_MAC, 100);
        r.deliver(frame.clone());
        let at = (RX_START + 1) as u16 * 256;
        let got = r.read_mem(at, 104);
        assert_eq!(got[..4], [RSR_PRX, RX_START + 2, 104, 0]);
        assert_eq!(got[4..], frame[..]);
        assert_ne!(r.r8(0x07) & isr::PRX, 0);
        assert!(r.nic.irq());
        r.page(1);
        assert_eq!(r.r8(0x07), RX_START + 2);
    }

    #[test]
    fn short_frames_are_padded_and_broadcasts_marked() {
        let mut r = Rig::new();
        r.start(RCR_AB, RX_START, RX_STOP);
        r.deliver(frame_to([0xff; 6], 20));
        let got = r.read_mem((RX_START + 1) as u16 * 256, 4 + 60);
        assert_eq!(got[..4], [RSR_PRX | RSR_PHY, RX_START + 2, 64, 0]);
        assert!(got[24..].iter().all(|&b| b == 0));
    }

    #[test]
    fn filter_follows_rcr_and_the_multicast_hash() {
        let mut r = Rig::new();
        r.start(0, RX_START, RX_STOP);
        r.deliver(frame_to([0xff; 6], 64));
        r.deliver(frame_to(OTHER_MAC, 64));
        let group = [0x01, 0x00, 0x5e, 0x00, 0x00, 0x01];
        r.deliver(frame_to(group, 64));
        assert_eq!(r.nic.stats.rx_frames, 0);
        let h = multicast_hash(&group);
        r.w8(0x0c, RCR_AM);
        r.page(1);
        r.w8(0x08 + (h >> 3) as u8, 1 << (h & 7));
        r.page(0);
        r.deliver(frame_to(group, 64));
        assert_eq!(r.nic.stats.rx_frames, 1);
        r.w8(0x0c, RCR_PRO);
        r.deliver(frame_to(OTHER_MAC, 64));
        assert_eq!(r.nic.stats.rx_frames, 2);
    }

    #[test]
    fn frames_wrap_from_pstop_to_pstart() {
        let mut r = Rig::new();
        r.start(RCR_AB, RX_START, RX_STOP);
        r.w8(0x03, RX_STOP - 3);
        r.page(1);
        r.w8(0x07, RX_STOP - 2);
        r.page(0);
        let frame = frame_to(DEFAULT_MAC, 600);
        r.deliver(frame.clone());
        let first = 2 * 256 - 4;
        let head = r.read_mem((RX_STOP - 2) as u16 * 256, 4 + first as u16);
        let next = RX_START + 1;
        assert_eq!(head[..4], [RSR_PRX, next, (604 & 0xff) as u8, (604 >> 8) as u8]);
        assert_eq!(head[4..], frame[..first]);
        let tail = r.read_mem(RX_START as u16 * 256, (600 - first) as u16);
        assert_eq!(tail, frame[first..]);
        r.page(1);
        assert_eq!(r.r8(0x07), next);
    }

    #[test]
    fn send_packet_command_reads_the_frame_and_moves_bnry() {
        let mut r = Rig::new();
        r.start(RCR_AB, RX_START, RX_STOP);
        r.w8(0x03, RX_START + 1);
        let frame = frame_to(DEFAULT_MAC, 64);
        r.deliver(frame.clone());
        r.w8(0, CR_RD_SEND | 0x02);
        let got: Vec<u8> = (0..34).flat_map(|_| (r.nic.read(DATA_PORT, 2, 0) as u16).to_le_bytes()).collect();
        assert_eq!(got[4..], frame[..]);
        assert_eq!(r.r8(0x03), RX_START + 2);
        assert_ne!(r.r8(0x07) & isr::RDC, 0);
    }

    #[test]
    fn full_ring_raises_overflow_and_keeps_the_frame() {
        let mut r = Rig::new();
        r.start(RCR_AB, RX_START, RX_START + 8);
        for _ in 0..3 {
            r.deliver(frame_to(DEFAULT_MAC, 400));
        }
        assert_eq!(r.nic.stats.rx_frames, 3);
        assert_eq!(r.r8(0x07) & isr::OVW, 0);
        r.deliver(frame_to(DEFAULT_MAC, 400));
        assert_eq!(r.nic.stats.rx_frames, 3);
        assert_ne!(r.r8(0x07) & isr::OVW, 0);
        r.w8(0x07, isr::OVW);
        r.w8(0x03, RX_START + 6);
        assert_eq!(r.nic.stats.rx_frames, 4);
        assert_eq!(r.r8(0x07) & isr::OVW, 0);
    }

    #[test]
    fn loopback_delivers_to_our_own_ring() {
        let mut r = Rig::new();
        r.start(RCR_AB, RX_START, RX_STOP);
        r.w8(0x0d, 0x02);
        let frame = frame_to(DEFAULT_MAC, 64);
        r.remote(CR_RD_WRITE, TX_PAGE as u16 * 256, 64);
        for b in frame.chunks(2) {
            r.nic.write(DATA_PORT, 2, u16::from_le_bytes([b[0], b[1]]) as u32, 0);
        }
        r.w8(0x04, TX_PAGE);
        r.w8(0x05, 64);
        r.w8(0, CR_TXP | CR_RD_ABORT | 0x02);
        assert!(r.wire.0.lock().unwrap().sent.is_empty());
        assert_eq!(r.nic.stats.rx_frames, 1);
    }

    #[test]
    fn stopped_card_holds_frames_until_started() {
        let mut r = Rig::new();
        r.start(RCR_AB, RX_START, RX_STOP);
        r.w8(0, CR_STP | CR_RD_ABORT);
        r.deliver(frame_to(DEFAULT_MAC, 64));
        assert_eq!(r.nic.stats.rx_frames, 0);
        r.w8(0, CR_RD_ABORT | 0x02);
        r.nic.poll(0);
        assert_eq!(r.nic.stats.rx_frames, 1);
    }
}
