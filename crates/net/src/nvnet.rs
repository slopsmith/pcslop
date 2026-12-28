//! NVIDIA's nForce Ethernet controller as the original Xbox has it (PCI
//! 10DE:01C3), with an ICS1893 PHY behind it.
//!
//! NVIDIA never published a manual. Register names and behaviour follow xemu's
//! hw/xbox/mcpx/nvnet (Copyright (c) 2013 espes, (c) 2015-2025 Matt Borgerson,
//! LGPL-2.0-or-later) and Linux's forcedeth (Copyright (C) 2003-2005 Manfred
//! Spraul, (C) 2004 Andrew de Quincey, (C) 2004 Carl-Daniel Hailfinger, (c)
//! 2004-2009 NVIDIA Corporation, GPL-2.0-or-later).

use crate::{Backend, DmaMemory, Stats};

pub const PCI_VENDOR: u16 = 0x10de;
pub const PCI_DEVICE: u16 = 0x01c3;
pub const PCI_REVISION: u8 = 0xb1;
pub const PCI_CLASS_CODE: u32 = 0x02_00_00;
pub const REGS_SIZE: u32 = 0x400;
pub const IO_SIZE: u32 = 8;

mod reg {
    pub const IRQ_STATUS: usize = 0x000;
    pub const IRQ_MASK: usize = 0x004;
    pub const TIMER_CONTROL: usize = 0x008;
    pub const TIMER_INTERVAL: usize = 0x00c;
    pub const TX_CONTROL: usize = 0x084;
    pub const TX_STATUS: usize = 0x088;
    pub const PACKET_FILTER: usize = 0x08c;
    pub const RX_CONTROL: usize = 0x094;
    pub const RX_STATUS: usize = 0x098;
    pub const MAC: [usize; 2] = [0x0a8, 0x0ac];
    pub const MULTICAST: [usize; 2] = [0x0b0, 0x0b4];
    pub const MULTICAST_MASK: [usize; 2] = [0x0b8, 0x0bc];
    pub const TX_RING: usize = 0x100;
    pub const RX_RING: usize = 0x104;
    pub const RING_SIZE: usize = 0x108;
    pub const TX_CURRENT: usize = 0x11c;
    pub const RX_CURRENT: usize = 0x120;
    pub const SETUP5: usize = 0x130;
    pub const TX_NEXT: usize = 0x134;
    pub const RX_NEXT: usize = 0x138;
    pub const DMA_CONTROL: usize = 0x144;
    pub const MII_STATUS: usize = 0x180;
    pub const MII_MASK: usize = 0x184;
    pub const ADAPTER_CONTROL: usize = 0x188;
    pub const MDIO_ADDR: usize = 0x190;
    pub const MDIO_DATA: usize = 0x194;
}

mod irq {
    pub const RX: u32 = 1 << 1;
    pub const RX_NO_BUFFER: u32 = 1 << 2;
    pub const TX: u32 = 1 << 4;
    pub const TIMER: u32 = 1 << 5;
    pub const MII: u32 = 1 << 6;
}

const TIMER_ON: u32 = 3;
const TIMER_COUNTS_PER_MS: u64 = 97;
const START: u32 = 1 << 0;

const FILTER_MY_ADDRESS: u32 = 1 << 5;
const FILTER_PROMISCUOUS: u32 = 1 << 7;

const DMA_KICK: u32 = 1 << 0;
const DMA_KICK_RX: u32 = 1 << 1;
const DMA_STOP: u32 = 1 << 2;
const DMA_IDLE: u32 = 1 << 3;
const DMA_RESET: u32 = 1 << 4;
const SETUP5_DONE: u32 = 1 << 31;

const MII_ERROR: u32 = 1 << 0;
const MII_LINK_CHANGE: u32 = 1 << 3;
const ADAPTER_LINK_UP: u32 = 1 << 2;

const MDIO_IN_USE: u32 = 1 << 15;
const MDIO_WRITE: u32 = 1 << 10;

const DESCRIPTOR_LEN: u32 = 8;
const TX_VALID: u16 = 1 << 15;
const TX_ERRORS: u16 = 0x7c08;
const TX_LAST: u16 = 1 << 0;
const RX_AVAILABLE: u16 = 1 << 15;
const RX_OK: u16 = 1 << 4 | 1 << 0;

mod phy {
    pub const ADDRESS: u32 = 1;
    pub const ID: [u16; 2] = [0x0015, 0xf441];
    pub const CTRL: usize = 0;
    pub const STAT: usize = 1;
    pub const ID0: usize = 2;
    pub const ID1: usize = 3;
    pub const ADVERTISE: usize = 4;
    pub const PARTNER: usize = 5;
    pub const EXPANSION: usize = 6;
    pub const QUICK_POLL: usize = 17;

    pub const RESET: u16 = 1 << 15;
    pub const SPEED_100: u16 = 1 << 13;
    pub const AUTONEGOTIATE: u16 = 1 << 12;
    pub const POWER_DOWN: u16 = 1 << 11;
    pub const RESTART: u16 = 1 << 9;
    pub const FULL_DUPLEX: u16 = 1 << 8;
}

/// How long the PHY takes to bring the link up. The real one needs seconds.
const LINK_UP_NS: u64 = 100_000_000;
/// How soon to look again for a receive buffer when there was none.
const RETRY_NS: u64 = 1_000_000;
const MIN_FRAME: usize = 60;
/// More than any frame the drivers hand over.
const MAX_TX_BYTES: usize = 0x1_0000;

struct Descriptor {
    at: u32,
    buffer: u32,
    len: u16,
    flags: u16,
}

impl Descriptor {
    fn read(at: u32, dma: &mut dyn DmaMemory) -> Descriptor {
        let mut d = [0; DESCRIPTOR_LEN as usize];
        dma.read_phys(at as u64, &mut d);
        Descriptor {
            at,
            buffer: u32::from_le_bytes([d[0], d[1], d[2], d[3]]),
            len: u16::from_le_bytes([d[4], d[5]]),
            flags: u16::from_le_bytes([d[6], d[7]]),
        }
    }

    fn capacity(&self) -> usize {
        self.len as usize + 1
    }

    fn give_back(&self, len: u16, flags: u16, dma: &mut dyn DmaMemory) {
        let [l0, l1] = len.to_le_bytes();
        let [f0, f1] = flags.to_le_bytes();
        dma.write_phys(self.at as u64 + 4, &[l0, l1, f0, f1]);
    }
}

#[derive(snapshot::Snap)]
pub struct Nvnet {
    #[snap(skip)]
    backend: Box<dyn Backend>,
    #[snap(skip)]
    pub stats: Stats,
    mac: [u8; 6],
    regs: [u32; REGS_SIZE as usize / 4],
    phy: [u16; 32],
    link: bool,
    link_up_at: Option<u64>,
    timer_at: Option<u64>,
    pending_rx: Option<Vec<u8>>,
    retry_at: Option<u64>,
}

impl Nvnet {
    pub fn new(mac: [u8; 6], backend: Box<dyn Backend>) -> Nvnet {
        let mut nic = Nvnet {
            backend,
            stats: Stats::default(),
            mac,
            regs: [0; REGS_SIZE as usize / 4],
            phy: [0; 32],
            link: false,
            link_up_at: None,
            timer_at: None,
            pending_rx: None,
            retry_at: None,
        };
        nic.reset();
        nic
    }

    /// Plugs the card into another network. A frame the old one delivered
    /// but the guest has not taken yet is dropped.
    pub fn set_backend(&mut self, backend: Box<dyn Backend>) {
        self.backend = backend;
        self.pending_rx = None;
        self.retry_at = None;
    }

    pub fn reset(&mut self) {
        self.regs.fill(0);
        // Firmware leaves the address in here back to front.
        let [a, b, c, d, e, f] = self.mac;
        self.set(reg::MAC[0], u32::from_le_bytes([f, e, d, c]));
        self.set(reg::MAC[1], u32::from_le_bytes([b, a, 0, 0]));
        self.timer_at = None;
        self.pending_rx = None;
        self.retry_at = None;
        self.reset_phy();
    }

    fn reset_phy(&mut self) {
        self.phy.fill(0);
        self.phy[phy::CTRL] = phy::SPEED_100 | phy::AUTONEGOTIATE | phy::FULL_DUPLEX;
        [self.phy[phy::ID0], self.phy[phy::ID1]] = phy::ID;
        self.phy[phy::ADVERTISE] = 0x01e1;
        self.drop_link();
    }

    fn get(&self, r: usize) -> u32 {
        self.regs[r / 4]
    }

    fn set(&mut self, r: usize, v: u32) {
        self.regs[r / 4] = v;
    }

    pub fn irq(&self) -> bool {
        self.get(reg::IRQ_STATUS) & self.get(reg::IRQ_MASK) != 0
    }

    fn raise(&mut self, bits: u32) {
        self.regs[reg::IRQ_STATUS / 4] |= bits;
    }

    pub fn next_event_ns(&self) -> Option<u64> {
        let timer = self.timer_at.filter(|_| self.get(reg::IRQ_MASK) & irq::TIMER != 0);
        [self.link_up_at, timer, self.retry_at].into_iter().flatten().min()
    }

    pub fn poll(&mut self, now: u64, dma: &mut dyn DmaMemory) {
        self.follow_link(now, dma);
        if self.timer_at.is_some_and(|t| now >= t) {
            self.raise(irq::TIMER);
            self.start_timer(now);
        }
        self.receive(now, dma);
    }

    fn start_timer(&mut self, now: u64) {
        let on = self.get(reg::TIMER_CONTROL) & TIMER_ON == TIMER_ON;
        let period = self.get(reg::TIMER_INTERVAL).max(1) as u64 * 1_000_000 / TIMER_COUNTS_PER_MS;
        self.timer_at = on.then_some(now + period);
    }

    fn drop_link(&mut self) {
        self.link_up_at = None;
        if std::mem::take(&mut self.link) {
            self.mii_event(MII_LINK_CHANGE);
        }
    }

    fn follow_link(&mut self, now: u64, dma: &mut dyn DmaMemory) {
        if self.phy[phy::CTRL] & phy::POWER_DOWN != 0 || !self.backend.connected() {
            self.drop_link();
        } else if !self.link && now >= *self.link_up_at.get_or_insert(now + LINK_UP_NS) {
            self.link = true;
            self.link_up_at = None;
            self.mii_event(MII_LINK_CHANGE);
            self.transmit(dma);
        }
    }

    fn mii_event(&mut self, bits: u32) {
        self.regs[reg::MII_STATUS / 4] |= bits;
        if self.get(reg::MII_MASK) & bits != 0 {
            self.raise(irq::MII);
        }
    }

    fn read_phy(&self, r: usize) -> u16 {
        const QUICK_POLL_100_FULL_DONE_UP: u16 = 1 << 15 | 1 << 14 | 1 << 4 | 1 << 0;
        let up = |v: u16| if self.link { v } else { 0 };
        match r {
            phy::STAT => 0x7849 | up(0x0024),
            phy::PARTNER => up(0x41e1),
            phy::EXPANSION => up(0x0001),
            phy::QUICK_POLL => up(QUICK_POLL_100_FULL_DONE_UP),
            _ => self.phy[r],
        }
    }

    fn write_phy(&mut self, r: usize, v: u16) {
        match r {
            phy::CTRL if v & phy::RESET != 0 => self.reset_phy(),
            phy::CTRL => {
                self.phy[r] = v & !phy::RESTART;
                if v & phy::RESTART != 0 {
                    self.drop_link();
                }
            }
            phy::STAT | phy::ID0 | phy::ID1 | phy::PARTNER | phy::EXPANSION | phy::QUICK_POLL => {}
            _ => self.phy[r] = v,
        }
    }

    fn mdio(&mut self, v: u32) {
        self.set(reg::MDIO_ADDR, v & !MDIO_IN_USE);
        if v & MDIO_IN_USE != 0 {
            return;
        }
        let r = v as usize & 0x1f;
        let there = v >> 5 & 0x1f == phy::ADDRESS;
        match v & MDIO_WRITE != 0 {
            true if there => self.write_phy(r, self.get(reg::MDIO_DATA) as u16),
            true => {}
            false => self.set(reg::MDIO_DATA, if there { self.read_phy(r) as u32 } else { 0xffff }),
        }
        if !there {
            self.mii_event(MII_ERROR);
        }
    }

    pub fn read(&mut self, off: u16, size: u8, _now: u64) -> u32 {
        self.stats.reads += 1;
        let r = off as usize & !3;
        let v = match r {
            _ if r >= REGS_SIZE as usize => 0,
            reg::TX_STATUS | reg::RX_STATUS => 0,
            reg::SETUP5 => self.get(r) | SETUP5_DONE,
            reg::DMA_CONTROL => self.get(r) | DMA_IDLE,
            reg::ADAPTER_CONTROL => self.get(r) & !ADAPTER_LINK_UP | if self.link { ADAPTER_LINK_UP } else { 0 },
            _ => self.get(r),
        };
        v >> (8 * (off & 3)) & lanes(size)
    }

    pub fn write(&mut self, off: u16, size: u8, v: u32, now: u64, dma: &mut dyn DmaMemory) {
        self.stats.writes += 1;
        let r = off as usize & !3;
        if r >= REGS_SIZE as usize {
            return;
        }
        let shift = 8 * (off & 3);
        let v = (v & lanes(size)) << shift;
        match r {
            reg::IRQ_STATUS | reg::MII_STATUS => return self.set(r, self.get(r) & !v),
            _ => self.set(r, self.get(r) & !(lanes(size) << shift) | v),
        }
        let v = self.get(r);
        match r {
            reg::TIMER_CONTROL | reg::TIMER_INTERVAL => self.start_timer(now),
            reg::TX_RING => self.set(reg::TX_NEXT, v),
            reg::RX_RING => self.set(reg::RX_NEXT, v),
            reg::MDIO_ADDR => self.mdio(v),
            reg::TX_CONTROL => self.transmit(dma),
            reg::RX_CONTROL => self.receive(now, dma),
            reg::DMA_CONTROL => {
                self.set(r, v & DMA_STOP);
                if v & DMA_RESET != 0 {
                    self.set(reg::TX_NEXT, self.get(reg::TX_RING));
                    self.set(reg::RX_NEXT, self.get(reg::RX_RING));
                }
                if v & DMA_KICK != 0 {
                    self.transmit(dma);
                }
                if v & (DMA_KICK | DMA_KICK_RX) != 0 {
                    self.receive(now, dma);
                }
            }
            _ => {}
        }
    }

    fn running(&self, control: usize) -> bool {
        self.link && self.get(control) & START != 0 && self.get(reg::DMA_CONTROL) & DMA_STOP == 0
    }

    /// Moves a ring on past the descriptor at `at`, the last of whose `size` leads back to the first.
    fn advance(&mut self, at: u32, ring: usize, size: u32, [current, next]: [usize; 2]) {
        let start = self.get(ring);
        let after = at.wrapping_add(DESCRIPTOR_LEN);
        self.set(current, at);
        self.set(next, if after.wrapping_sub(start) >= size * DESCRIPTOR_LEN { start } else { after });
    }

    fn transmit(&mut self, dma: &mut dyn DmaMemory) {
        if !self.running(reg::TX_CONTROL) {
            return;
        }
        let size = (self.get(reg::RING_SIZE) & 0xffff) + 1;
        let mut frame = Vec::new();
        for _ in 0..size {
            let d = Descriptor::read(self.get(reg::TX_NEXT), dma);
            if d.flags & TX_VALID == 0 {
                break;
            }
            if frame.len() + d.capacity() <= MAX_TX_BYTES {
                let start = frame.len();
                frame.resize(start + d.capacity(), 0);
                dma.read_phys(d.buffer as u64, &mut frame[start..]);
            }
            d.give_back(d.len, d.flags & !(TX_VALID | TX_ERRORS), dma);
            self.advance(d.at, reg::TX_RING, size, [reg::TX_CURRENT, reg::TX_NEXT]);
            if d.flags & TX_LAST != 0 {
                self.backend.send(&frame);
                self.stats.tx_frames += 1;
                self.raise(irq::TX);
                frame.clear();
            }
        }
    }

    fn accepts(&self, frame: &[u8]) -> bool {
        let filter = self.get(reg::PACKET_FILTER);
        let Some(to) = frame.first_chunk::<6>() else { return false };
        let words = [u32::from_le_bytes([to[0], to[1], to[2], to[3]]), u16::from_le_bytes([to[4], to[5]]) as u32];
        if filter & FILTER_PROMISCUOUS != 0 || filter & FILTER_MY_ADDRESS == 0 || *to == [0xff; 6] {
            return true;
        }
        let (address, mask) = match to[0] & 1 {
            0 => (reg::MAC, [u32::MAX; 2]),
            _ => (reg::MULTICAST, reg::MULTICAST_MASK.map(|r| self.get(r))),
        };
        (0..2).all(|n| (words[n] ^ self.get(address[n])) & mask[n] & [u32::MAX, 0xffff][n] == 0)
    }

    fn receive(&mut self, now: u64, dma: &mut dyn DmaMemory) {
        self.retry_at = None;
        if !self.running(reg::RX_CONTROL) {
            return;
        }
        let size = (self.get(reg::RING_SIZE) >> 16) + 1;
        loop {
            let waited = self.pending_rx.is_some();
            let Some(mut frame) = self.pending_rx.take().or_else(|| self.backend.recv()) else { return };
            if !self.accepts(&frame) {
                continue;
            }
            frame.resize(frame.len().max(MIN_FRAME), 0);
            let d = Descriptor::read(self.get(reg::RX_NEXT), dma);
            if d.flags & RX_AVAILABLE == 0 {
                self.pending_rx = Some(frame);
                self.retry_at = Some(now + RETRY_NS);
                if !waited {
                    self.raise(irq::RX_NO_BUFFER);
                }
                return;
            }
            if frame.len() > d.capacity() {
                self.stats.rx_dropped += 1;
                continue;
            }
            dma.write_phys(d.buffer as u64, &frame);
            d.give_back(frame.len() as u16, RX_OK, dma);
            self.advance(d.at, reg::RX_RING, size, [reg::RX_CURRENT, reg::RX_NEXT]);
            self.stats.rx_frames += 1;
            self.raise(irq::RX);
        }
    }
}

fn lanes(size: u8) -> u32 {
    u32::MAX >> (32 - 8 * size.clamp(1, 4) as u32)
}

#[cfg(test)]
mod tests;
