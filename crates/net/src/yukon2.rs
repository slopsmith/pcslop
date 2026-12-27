//! Marvell Yukon 2 EC Gigabit Ethernet controller, 88E8053 (PCI 11AB:4362,
//! revision 0x22), with the 88E1111 PHY in it.
//!
//! Marvell never published a manual. Registers, bits and list elements follow
//! FreeBSD's sys/dev/msk/if_mskreg.h (Copyright (C) Marvell International Ltd.,
//! BSD-type license; Copyright (c) 1997-2000 Bill Paul, BSD-4-Clause and
//! BSD-3-Clause; Copyright (c) 2003 Nathan L. Binkert, ISC). How drivers use
//! them comes from FreeBSD's if_msk.c (Pyun YongHyeon and the same authors) and
//! from reading Linux's sky2.c (Copyright (C) 2005 Stephen Hemminger,
//! GPL-2.0-only), of which nothing is copied.
//!
//! The chip works on rings of 8-byte list elements: one for transmission, one
//! for reception, and one where it reports on both.

use crate::rtl8139::ip_checksum;
use crate::{Backend, DmaMemory, Stats};

pub const PCI_VENDOR: u16 = 0x11ab;
pub const PCI_DEVICE: u16 = 0x4362;
pub const PCI_REVISION: u8 = 0x22;
/// Marvell's reference design for the 88E8053.
pub const PCI_SUBSYSTEM: u16 = 0x5321;
pub const PCI_CLASS_CODE: u32 = 0x02_00_00;
pub const REGS_SIZE: u32 = 0x4000;
pub const IO_SIZE: u32 = 0x100;
/// Where the registers repeat the PCI configuration space, and how far.
pub const CONFIG_WINDOW: std::ops::Range<u16> = 0x1c00..0x2000;

mod reg {
    /// Picks the 128 bytes that the upper half of the I/O ports reach.
    pub const RAP: usize = 0x0000;
    pub const CTST: usize = 0x0004;
    pub const ISRC: usize = 0x0008;
    pub const IMSK: usize = 0x000c;
    /// The interrupt source; reading it masks the interrupt.
    pub const SP_ISRC2: usize = 0x001c;
    pub const SP_ISRC3: usize = 0x0020;
    pub const SP_EISR: usize = 0x0024;
    pub const SP_LISR: usize = 0x0028;
    pub const SP_ICR: usize = 0x002c;
    pub const MACS: [usize; 3] = [0x0100, 0x0108, 0x0110];
    pub const CONN_TYP: usize = 0x0118;
    pub const E_0: usize = 0x011c;
    pub const TI_INI: usize = 0x0130;
    pub const TI_VAL: usize = 0x0134;
    pub const TI_CTRL: usize = 0x0138;
    pub const TST_CTRL1: usize = 0x0158;
    pub const I2C_CTRL: usize = 0x0160;
    pub const I2C_IRQ: usize = 0x0168;

    pub const STAT_CTRL: usize = 0x0e80;
    pub const STAT_LAST_IDX: usize = 0x0e84;
    pub const STAT_LIST_LO: usize = 0x0e88;
    pub const STAT_LIST_HI: usize = 0x0e8c;
    pub const STAT_TXA1_RIDX: usize = 0x0e90;
    pub const STAT_TX_IDX_TH: usize = 0x0e98;
    pub const STAT_PUT_IDX: usize = 0x0e9c;
    pub const STAT_TX_TIMER_INI: usize = 0x0ec0;
    pub const STAT_TX_TIMER_CTRL: usize = 0x0ec8;

    pub const TIST_VAL: usize = 0x0e14;
    pub const TIST_CTRL: usize = 0x0e18;
    pub const RX_GMF_CTRL: usize = 0x0c48;
    pub const TX_GMF_CTRL: usize = 0x0d48;
    pub const GMAC_CTRL: usize = 0x0f00;
    pub const GPHY_CTRL: usize = 0x0f04;

    pub const GM: usize = 0x2800;
    pub const GM_LEN: usize = 0x260;
    pub const GP_STAT: usize = GM;
    pub const GP_CTRL: usize = GM + 0x04;
    pub const RX_CTRL: usize = GM + 0x0c;
    pub const SRC_ADDRS: [usize; 2] = [GM + 0x1c, GM + 0x28];
    pub const MC_HASH: usize = GM + 0x34;
    pub const SMI_CTRL: usize = GM + 0x80;
    pub const SMI_DATA: usize = GM + 0x84;
    pub const PHY_ADDR: usize = GM + 0x88;
    pub const MIB: usize = GM + 0x100;
}

/// Registers of a queue, from its base.
mod queue {
    pub const RX: usize = 0x0400;
    pub const TX: usize = 0x0680;
    pub const DONE: usize = 0x24;
    pub const CSR: usize = 0x34;
    pub const PREFETCH_CTRL: usize = 0x50;
    pub const LAST_IDX: usize = 0x54;
    pub const ADDR_LO: usize = 0x58;
    pub const ADDR_HI: usize = 0x5c;
    pub const GET_IDX: usize = 0x60;
    pub const PUT_IDX: usize = 0x64;
}

/// Bits of the interrupt source.
mod irq {
    pub const STATUS: u32 = 1 << 30;
    pub const TWSI: u32 = 1 << 26;
    pub const SOFTWARE: u32 = 1 << 25;
    pub const TIMER: u32 = 1 << 24;
    pub const PHY: u32 = 1 << 4;
}

/// Opcodes of the list elements, without the owner bit.
mod op {
    pub const CHECKSUM: std::ops::RangeInclusive<u8> = 0x10..=0x1f;
    pub const CHECKSUM_WRITE: u8 = 0x01;
    pub const CHECKSUM_START: u8 = 0x02;
    pub const CHECKSUM_INIT: u8 = 0x04;
    pub const SETUP: std::ops::RangeInclusive<u8> = 0x20..=0x2f;
    pub const ADDR64: u8 = 0x01;
    pub const VLAN: u8 = 0x02;
    pub const LARGE_LEN: u8 = 0x04;
    pub const BUFFER: u8 = 0x40;
    pub const PACKET: u8 = 0x41;
    pub const LARGE_SEND: u8 = 0x43;

    pub const RX_STATUS: u8 = 0x60;
    pub const RX_TIMESTAMP: u8 = 0x61;
    pub const RX_VLAN: u8 = 0x62;
    pub const RX_CHECKSUMS: u8 = 0x64;
    pub const TX_INDEX: u8 = 0x68;
    pub const OWNER: u8 = 0x80;
}

// Control bits of a transmit element.
const CALCULATE_SUM: u8 = 1 << 1;
const INSERT_VLAN: u8 = 1 << 5;
const END_OF_PACKET: u8 = 1 << 7;

// Most commands come in pairs of bits that switch something on and off.
const RESET_SET: u32 = 1 << 0;
const RESET_CLEAR: u32 = 1 << 1;
const OP_OFF: u32 = 1 << 2;
const OP_ON: u32 = 1 << 3;
const OPERATION: &[(u32, u32)] = &[(RESET_SET, RESET_CLEAR), (OP_ON, OP_OFF)];

const STOP_MASTER: u32 = 1 << 4;
const STOP_DONE: u32 = 1 << 5;
const CLEAR_SW_IRQ: u32 = 1 << 6;
const SET_SW_IRQ: u32 = 1 << 7;
const VAUX_VMAIN_AVAILABLE: u32 = 3 << 16;

const STAT_CLEAR_IRQ: u32 = 1 << 4;

const QUEUE_RX_CHECKSUM: u32 = 1 << 13;
const QUEUE_IDLE: u32 = 1 << 31;
const QUEUE_PAIRS: &[(u32, u32)] = &[
    (RESET_SET, RESET_CLEAR),
    (OP_ON, OP_OFF),
    (1 << 7, 1 << 6),
    (1 << 8, 1 << 9),
    (QUEUE_RX_CHECKSUM, 1 << 12),
    (1 << 15, 1 << 14),
];

/// Strips the VLAN tags of received frames, or inserts those of sent ones.
const VLAN_ON: u32 = 1 << 25;
const FIFO_PAIRS: &[(u32, u32)] = &[(RESET_SET, RESET_CLEAR), (OP_ON, OP_OFF), (1 << 7, 1 << 6), (VLAN_ON, 1 << 24), (1 << 27, 1 << 26)];

const TIMER_CLEAR_IRQ: u32 = 1 << 0;
const TIMER_START: u32 = 1 << 2;
const TIMER_PAIRS: &[(u32, u32)] = &[(TIMER_START, 1 << 1)];

const CONFIG_WRITE_ON: u32 = 1 << 1;
const I2C_FLAG: u32 = 1 << 31;

const GP_TX_ENABLE: u32 = 1 << 12;
const GP_RX_ENABLE: u32 = 1 << 11;
const RX_UNICAST_FILTER: u32 = 1 << 15;
const RX_MULTICAST_FILTER: u32 = 1 << 14;
const RX_STRIP_CRC: u32 = 1 << 13;
const SMI_READ: u32 = 1 << 5;
const SMI_READ_VALID: u32 = 1 << 4;
const PHY_CLEAR_MIB: u32 = 1 << 5;

const FRAME_TOO_LONG: u32 = 1 << 4;
const FRAME_OK: u32 = 1 << 8;
const FRAME_BROADCAST: u32 = 1 << 9;
const FRAME_MULTICAST: u32 = 1 << 10;
const FRAME_VLAN: u32 = 1 << 13;

/// Offsets of the statistics that the MAC keeps. The broadcast and multicast
/// frames of each direction follow its unicast ones, 8 and 24 bytes on.
mod mib {
    pub const RX_FRAMES: usize = 0;
    pub const RX_OCTETS: usize = 48;
    pub const TX_FRAMES: usize = 192;
    pub const TX_OCTETS: usize = 224;
}

mod phy {
    pub const CTRL: usize = 0;
    pub const STAT: usize = 1;
    pub const ID0: usize = 2;
    pub const ID1: usize = 3;
    pub const ADVERTISE: usize = 4;
    pub const PARTNER: usize = 5;
    pub const EXPANSION: usize = 6;
    pub const CTRL_1000: usize = 9;
    pub const STAT_1000: usize = 10;
    pub const EXT_STAT: usize = 15;
    pub const SPECIFIC_CTRL: usize = 16;
    pub const SPECIFIC_STAT: usize = 17;
    pub const INT_MASK: usize = 18;
    pub const INT_STAT: usize = 19;

    pub const RESET: u16 = 1 << 15;
    pub const SPEED_100: u16 = 1 << 13;
    pub const AUTONEGOTIATE: u16 = 1 << 12;
    pub const POWER_DOWN: u16 = 1 << 11;
    pub const RESTART: u16 = 1 << 9;
    pub const FULL_DUPLEX: u16 = 1 << 8;
    pub const SPEED_1000: u16 = 1 << 6;

    pub const INT_LINK: u16 = 1 << 10;
    /// Speed and duplex changed, and autonegotiation completed.
    pub const INT_NEGOTIATED: u16 = 1 << 14 | 1 << 13 | 1 << 11;
}

const PHY_ID: [u16; 2] = [0x0141, 0x0cc2];
/// How long the PHY takes to bring the link up. The real one needs seconds.
const LINK_UP_NS: u64 = 100_000_000;
const CLOCK_NS: u64 = 8;
const MIN_FRAME: usize = 60;
const VLAN_TYPE: [u8; 2] = [0x81, 0x00];
/// More than any frame or large send the drivers hand over.
const MAX_TX_BYTES: usize = 0x2_0000;

struct Element {
    addr: u32,
    len: u16,
    ctrl: u8,
    op: u8,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Speed {
    Mbps10,
    Mbps100,
    Mbps1000,
}

/// What the elements before a frame set up for it, and for those after it.
#[derive(Default, snapshot::Snap)]
struct TxSetup {
    high: u32,
    vlan: [u8; 2],
    /// The longest frame of a large send, with its headers.
    large_len: u32,
    sum_start: u16,
    sum_at: u16,
    sum_init: u16,
}

#[derive(snapshot::Snap)]
pub struct Yukon2 {
    #[snap(skip)]
    backend: Box<dyn Backend>,
    #[snap(skip)]
    pub stats: Stats,
    mac: [u8; 6],
    /// Every register that is nothing but storage, and the switches that pairs of command bits set.
    regs: [u8; REGS_SIZE as usize],
    phy: [u16; 32],
    link: bool,
    link_up_at: Option<u64>,
    masked: bool,
    sw_irq: bool,
    twsi_irq: bool,
    timer_irq: bool,
    timer_at: Option<u64>,
    status_irq: bool,
    /// The status ring's index when the driver last looked for work.
    status_seen: u16,
    /// The driver acknowledged the status interrupt without having seen all of the ring.
    status_again: bool,
    tx: TxSetup,
    tx_frame: Vec<u8>,
    tx_large: bool,
    /// What the elements of the frame so far ask for. Some drivers only set it on the first.
    tx_ctrl: u8,
    /// Transmit elements the chip is done with and has not reported.
    tx_unreported: u32,
    tx_report_at: Option<u64>,
    rx_high: u32,
    rx_sum_starts: [u16; 2],
    pending_rx: Option<Vec<u8>>,
}

fn latch(state: u32, v: u32, pairs: &[(u32, u32)]) -> u32 {
    pairs.iter().fold(state, |s, &(on, off)| if v & off != 0 { s & !on } else { s | v & on })
}

/// Sums 16-bit words as the Internet checksum does, without the final inversion.
fn sum(data: &[u8], init: u16) -> u16 {
    let mut sum = data.chunks(2).map(|c| u16::from_le_bytes([c[0], *c.get(1).unwrap_or(&0)]) as u64).sum::<u64>() + init as u64;
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    sum as u16
}

fn multicast_hash(mac: &[u8]) -> usize {
    ((!crc32fast::hash(mac)).reverse_bits() & 63) as usize
}

fn insert_vlan(frame: &mut Vec<u8>, tag: [u8; 2]) {
    if frame.len() >= 12 {
        frame.splice(12..12, [VLAN_TYPE, tag].concat());
    }
}

/// Cuts a large TCP over IPv4 send into frames of at most `max` bytes.
fn segment(frame: &[u8], max: usize, mut send: impl FnMut(Vec<u8>)) -> Option<()> {
    const FIN_PSH: u8 = 0x09;
    const CWR: u8 = 0x80;
    let be16 = |at: usize| frame.get(at..at + 2).map(|b| u16::from_be_bytes([b[0], b[1]]));
    let ip = if frame.get(12..14)? == VLAN_TYPE { 18 } else { 14 };
    let ip_len = 4 * (*frame.get(ip)? & 0xf) as usize;
    let tcp = ip + ip_len;
    let body = tcp + 4 * (*frame.get(tcp + 12)? >> 4) as usize;
    let mss = max.checked_sub(body).filter(|&n| n > 0)?;
    if be16(ip - 2)? != 0x0800 || ip_len < 20 || body < tcp + 20 || frame.len() <= body {
        return None;
    }
    let id = be16(ip + 4)?;
    let seq = u32::from_be_bytes(frame[tcp + 4..tcp + 8].try_into().ok()?);
    let count = (frame.len() - body).div_ceil(mss);
    for (n, data) in frame[body..].chunks(mss).enumerate() {
        let mut out = [&frame[..body], data].concat();
        let len = out.len();
        out[ip + 2..ip + 4].copy_from_slice(&((len - ip) as u16).to_be_bytes());
        out[ip + 4..ip + 6].copy_from_slice(&id.wrapping_add(n as u16).to_be_bytes());
        out[ip + 10..ip + 12].fill(0);
        let header = ip_checksum(&out[ip..tcp]);
        out[ip + 10..ip + 12].copy_from_slice(&header);
        out[tcp + 4..tcp + 8].copy_from_slice(&seq.wrapping_add((n * mss) as u32).to_be_bytes());
        if n + 1 < count {
            out[tcp + 13] &= !FIN_PSH;
        }
        if n > 0 {
            out[tcp + 13] &= !CWR;
        }
        out[tcp + 16..tcp + 18].fill(0);
        let pseudo = [&out[ip + 12..ip + 20], &[0, out[ip + 9]], &((len - tcp) as u16).to_be_bytes()].concat();
        let total = !sum(&out[tcp..], sum(&pseudo, 0));
        out[tcp + 16..tcp + 18].copy_from_slice(&total.to_le_bytes());
        send(out);
    }
    Some(())
}

impl Yukon2 {
    pub fn new(mac: [u8; 6], backend: Box<dyn Backend>) -> Yukon2 {
        let mut nic = Yukon2 {
            backend,
            stats: Stats::default(),
            mac,
            regs: [0; REGS_SIZE as usize],
            phy: [0; 32],
            link: false,
            link_up_at: None,
            masked: false,
            sw_irq: false,
            twsi_irq: false,
            timer_irq: false,
            timer_at: None,
            status_irq: false,
            status_seen: 0,
            status_again: false,
            tx: TxSetup::default(),
            tx_frame: Vec::new(),
            tx_large: false,
            tx_ctrl: 0,
            tx_unreported: 0,
            tx_report_at: None,
            rx_high: 0,
            rx_sum_starts: [0; 2],
            pending_rx: None,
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

    /// The board's reset signal, after which the chip reads its address from its EEPROM again.
    pub fn reset(&mut self) {
        self.reset_chip();
        for at in reg::MACS {
            self.regs[at..at + 6].copy_from_slice(&self.mac);
        }
        self.reset_phy();
    }

    fn reset_chip(&mut self) {
        const ONE_COPPER_PORT: [u8; 4] = [b'J', b'T', 2 << 4, 0xb6];
        const RAM_48K_AND_LINK_1: [u8; 4] = [48 / 4, 0, 0x01, 0];
        let macs = reg::MACS.map(|at| self.regs[at..at + 6].to_vec());
        self.regs.fill(0);
        for (at, mac) in reg::MACS.into_iter().zip(macs) {
            self.regs[at..at + 6].copy_from_slice(&mac);
        }
        self.regs[reg::CONN_TYP..reg::CONN_TYP + 4].copy_from_slice(&ONE_COPPER_PORT);
        self.regs[reg::E_0..reg::E_0 + 4].copy_from_slice(&RAM_48K_AND_LINK_1);
        self.masked = false;
        self.sw_irq = false;
        self.twsi_irq = false;
        self.timer_irq = false;
        self.timer_at = None;
        self.reset_status();
        self.reset_tx();
        self.rx_high = 0;
        self.rx_sum_starts = [0; 2];
    }

    fn reset_status(&mut self) {
        self.set(reg::STAT_PUT_IDX, 0);
        self.status_irq = false;
        self.status_seen = 0;
        self.status_again = false;
        self.tx_unreported = 0;
        self.tx_report_at = None;
    }

    fn reset_tx(&mut self) {
        self.tx = TxSetup::default();
        self.tx_frame.clear();
        self.tx_large = false;
        self.tx_ctrl = 0;
    }

    fn reset_phy(&mut self) {
        self.phy = [0; 32];
        self.phy[phy::CTRL] = phy::AUTONEGOTIATE | phy::FULL_DUPLEX | phy::SPEED_1000;
        self.phy[phy::ID0] = PHY_ID[0];
        self.phy[phy::ID1] = PHY_ID[1];
        self.phy[phy::ADVERTISE] = 0x0de1;
        self.phy[phy::CTRL_1000] = 0x0300;
        self.phy[phy::EXT_STAT] = 0x3000;
        self.phy[phy::SPECIFIC_CTRL] = 0x0068;
        self.drop_link();
    }

    fn get(&self, at: usize) -> u32 {
        u32::from_le_bytes([self.regs[at], self.regs[at + 1], self.regs[at + 2], self.regs[at + 3]])
    }

    fn set(&mut self, at: usize, v: u32) {
        self.regs[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn latch(&mut self, at: usize, v: u32, pairs: &[(u32, u32)]) {
        self.set(at, latch(self.get(at), v, pairs));
    }

    /// Whether the driver may write the PCI configuration space through the registers.
    pub fn config_writable(&self) -> bool {
        self.get(reg::TST_CTRL1) & CONFIG_WRITE_ON != 0
    }

    /// The register that offset `off` of the I/O ports reaches.
    pub fn io_register(&self, off: u16) -> u16 {
        match off & 0x80 {
            0 => off & 0x7f,
            _ => (self.regs[reg::RAP] as u16 & 0x7f) << 7 | off & 0x7f,
        }
    }

    fn sources(&self) -> u32 {
        let phy = self.phy[phy::INT_STAT] & self.phy[phy::INT_MASK] != 0;
        [
            (self.status_irq, irq::STATUS),
            (self.twsi_irq, irq::TWSI),
            (self.sw_irq, irq::SOFTWARE),
            (self.timer_irq, irq::TIMER),
            (phy, irq::PHY),
        ]
        .into_iter()
        .filter_map(|(on, bit)| on.then_some(bit))
        .sum()
    }

    pub fn irq(&self) -> bool {
        !self.masked && self.sources() & self.get(reg::IMSK) != 0
    }

    /// When `poll` has to run next, however long the network stays quiet.
    pub fn next_event_ns(&self) -> Option<u64> {
        let again = self.status_again.then_some(0);
        [self.link_up_at, self.timer_at, self.tx_report_at, again].into_iter().flatten().min()
    }

    pub fn poll(&mut self, now: u64, dma: &mut dyn DmaMemory) {
        self.follow_link(now, dma);
        if self.timer_at.is_some_and(|t| now >= t) {
            self.timer_irq = true;
            self.start_timer(now);
        }
        if std::mem::take(&mut self.status_again) {
            self.status_irq = true;
        }
        if self.tx_report_at.is_some_and(|t| now >= t) {
            self.report_tx(dma);
        }
        self.receive_pending(now, dma);
    }

    fn start_timer(&mut self, now: u64) {
        self.timer_at = Some(now + self.get(reg::TI_INI).max(1) as u64 * CLOCK_NS);
    }

    fn drop_link(&mut self) {
        if self.link {
            self.phy[phy::INT_STAT] |= phy::INT_LINK;
        }
        self.link = false;
        self.link_up_at = None;
    }

    fn follow_link(&mut self, now: u64, dma: &mut dyn DmaMemory) {
        let powered = self.phy[phy::CTRL] & phy::POWER_DOWN == 0 && self.get(reg::GPHY_CTRL) & RESET_SET == 0;
        if !powered || !self.backend.connected() {
            self.drop_link();
        } else if !self.link {
            let at = *self.link_up_at.get_or_insert(now + LINK_UP_NS);
            if now >= at {
                self.link = true;
                self.link_up_at = None;
                self.phy[phy::INT_STAT] |= phy::INT_LINK | phy::INT_NEGOTIATED;
                self.transmit(now, dma);
            }
        }
    }

    fn speed(&self) -> Speed {
        const ADVERTISE_1000: u16 = 0x0300;
        const ADVERTISE_100: u16 = 0x0180;
        let ctrl = self.phy[phy::CTRL];
        let (gigabit, fast) = match ctrl & phy::AUTONEGOTIATE {
            0 => (ctrl & phy::SPEED_1000 != 0, ctrl & phy::SPEED_100 != 0),
            _ => (self.phy[phy::CTRL_1000] & ADVERTISE_1000 != 0, self.phy[phy::ADVERTISE] & ADVERTISE_100 != 0),
        };
        match (gigabit, fast) {
            (true, _) => Speed::Mbps1000,
            (false, true) => Speed::Mbps100,
            (false, false) => Speed::Mbps10,
        }
    }

    fn read_phy(&mut self, r: usize) -> u16 {
        let up = |v: u16| if self.link { v } else { 0 };
        match r {
            phy::STAT => 0x7949 | up(0x0024),
            phy::PARTNER => up(0x41e1),
            phy::EXPANSION => up(0x0001),
            phy::STAT_1000 => up(0x3800),
            phy::SPECIFIC_STAT => {
                const RESOLVED_FULL_DUPLEX_UP: u16 = 1 << 13 | 1 << 11 | 1 << 10;
                let speed = match self.speed() {
                    Speed::Mbps1000 => 2 << 14,
                    Speed::Mbps100 => 1 << 14,
                    Speed::Mbps10 => 0,
                };
                up(speed | RESOLVED_FULL_DUPLEX_UP)
            }
            phy::INT_STAT => std::mem::take(&mut self.phy[r]),
            _ => self.phy[r],
        }
    }

    fn write_phy(&mut self, r: usize, v: u16) {
        match r {
            phy::CTRL if v & phy::RESET != 0 => {
                // A software reset keeps what the driver chose, and applies it.
                self.phy[r] = v & !(phy::RESET | phy::RESTART);
                self.drop_link();
            }
            phy::CTRL => {
                let changed = (self.phy[r] ^ v) & !phy::RESTART != 0;
                self.phy[r] = v & !phy::RESTART;
                if changed || v & phy::RESTART != 0 {
                    self.drop_link();
                }
            }
            phy::STAT | phy::ID0 | phy::ID1 | phy::PARTNER..=phy::EXPANSION | phy::STAT_1000 | phy::EXT_STAT => {}
            phy::SPECIFIC_STAT | phy::INT_STAT => {}
            _ => self.phy[r] = v,
        }
    }

    fn management(&mut self, command: u32) {
        let (addr, r) = (command >> 11 & 0x1f, (command >> 6 & 0x1f) as usize);
        let mut done = command & !SMI_READ_VALID & 0xffe0;
        if command & SMI_READ != 0 {
            let v = if addr == 0 { self.read_phy(r) } else { 0xffff };
            self.set(reg::SMI_DATA, v as u32);
            done |= SMI_READ_VALID;
        } else if addr == 0 {
            self.write_phy(r, self.get(reg::SMI_DATA) as u16);
        }
        self.set(reg::SMI_CTRL, done);
    }

    pub fn read(&mut self, off: u16, size: u8, now: u64) -> u32 {
        self.stats.reads += 1;
        let at = off as usize & 0x3fff;
        let shift = 8 * (at & 3);
        let v = self.read_reg(at & !3, now) >> shift;
        v & (u32::MAX >> (32 - 8 * size as u32))
    }

    fn read_reg(&mut self, at: usize, now: u64) -> u32 {
        let pending = self.sources();
        let asserted = pending & self.get(reg::IMSK);
        if let reg::ISRC | reg::SP_ISRC2 | reg::SP_ISRC3 | reg::SP_EISR | reg::SP_LISR | reg::STAT_PUT_IDX = at {
            self.status_seen = self.get(reg::STAT_PUT_IDX) as u16;
        }
        match at {
            reg::CTST => {
                let state = self.get(at);
                let stopped = if state & STOP_MASTER != 0 { STOP_DONE } else { 0 };
                state | stopped | VAUX_VMAIN_AVAILABLE | if self.sw_irq { SET_SW_IRQ } else { 0 }
            }
            reg::ISRC => pending,
            reg::SP_ISRC3 => asserted,
            // On a shared line, a driver that reads zero leaves without unmasking.
            reg::SP_ISRC2 | reg::SP_EISR => {
                self.masked |= asserted != 0;
                asserted
            }
            reg::SP_LISR => {
                self.masked = false;
                asserted
            }
            reg::TI_VAL => self.timer_at.map_or(0, |t| (t.saturating_sub(now) / CLOCK_NS) as u32),
            reg::TIST_VAL => (now / CLOCK_NS) as u32,
            reg::GP_STAT => {
                const UP_FULL_DUPLEX: u32 = 1 << 14 | 1 << 12;
                let speed = match self.speed() {
                    Speed::Mbps1000 => 1 << 4,
                    Speed::Mbps100 => 1 << 15,
                    Speed::Mbps10 => 0,
                };
                if self.link { speed | UP_FULL_DUPLEX } else { 0 }
            }
            _ if at == queue::RX + queue::CSR || at == queue::TX + queue::CSR => self.get(at) | QUEUE_IDLE,
            _ => self.get(at),
        }
    }

    pub fn write(&mut self, off: u16, size: u8, v: u32, now: u64, dma: &mut dyn DmaMemory) {
        self.stats.writes += 1;
        let at = off as usize & 0x3fff;
        let shift = 8 * (at & 3) as u32;
        if shift + 8 * size as u32 > 32 {
            return;
        }
        let mask = (u32::MAX >> (32 - 8 * size as u32)) << shift;
        self.write_reg(at & !3, (v << shift) & mask, mask, now, dma);
    }

    /// Writes the bytes in `mask` of the register at `at`. `v` is 0 in the others.
    fn write_reg(&mut self, at: usize, v: u32, mask: u32, now: u64, dma: &mut dyn DmaMemory) {
        match at {
            reg::CTST => {
                if v & RESET_SET != 0 {
                    self.reset_chip();
                }
                self.latch(at, v, &[(RESET_SET, RESET_CLEAR), (1 << 2, 1 << 3)]);
                let kept = self.get(at) & !STOP_MASTER;
                self.set(at, kept | v & STOP_MASTER);
                self.sw_irq = (self.sw_irq || v & SET_SW_IRQ != 0) && v & CLEAR_SW_IRQ == 0;
            }
            reg::ISRC | reg::SP_ISRC2 | reg::SP_ISRC3 | reg::SP_EISR | reg::SP_LISR => {}
            reg::SP_ICR => {
                const UNMASK: u32 = 1 << 1;
                if v & UNMASK != 0 {
                    self.masked = false;
                }
            }
            reg::CONN_TYP => {}
            reg::TI_CTRL => {
                self.latch(at, v, TIMER_PAIRS);
                if v & TIMER_CLEAR_IRQ != 0 {
                    self.timer_irq = false;
                }
                if v & TIMER_START != 0 {
                    self.start_timer(now);
                } else if self.get(at) & TIMER_START == 0 {
                    self.timer_at = None;
                }
            }
            reg::TST_CTRL1 => self.latch(at, v, &[(CONFIG_WRITE_ON, 1 << 0)]),
            // Nothing is on the bus, so reads see ones. The flag flips when a transfer is over.
            reg::I2C_CTRL => {
                self.set(at, v ^ I2C_FLAG);
                self.set(at + 4, u32::MAX);
                self.twsi_irq = true;
            }
            reg::I2C_IRQ => self.twsi_irq = false,

            reg::STAT_CTRL => {
                self.latch(at, v, OPERATION);
                if v & RESET_SET != 0 {
                    self.reset_status();
                }
                if v & STAT_CLEAR_IRQ != 0 {
                    self.status_irq = false;
                    self.status_again = self.status_seen != self.get(reg::STAT_PUT_IDX) as u16;
                }
            }
            reg::STAT_PUT_IDX | reg::STAT_TXA1_RIDX => {}
            reg::STAT_TX_TIMER_CTRL | reg::TIST_CTRL => self.latch(at, v, TIMER_PAIRS),
            reg::RX_GMF_CTRL | reg::TX_GMF_CTRL => self.latch(at, v, FIFO_PAIRS),
            reg::GMAC_CTRL => {
                self.latch(at, v, OPERATION);
                if v & RESET_SET != 0 {
                    self.regs[reg::GM..reg::GM + reg::GM_LEN].fill(0);
                }
            }
            reg::GPHY_CTRL => {
                self.latch(at, v, &[(RESET_SET, RESET_CLEAR)]);
                if v & RESET_SET != 0 {
                    self.reset_phy();
                }
            }
            reg::GP_STAT => {}
            reg::GP_CTRL => {
                self.store(at, v, mask);
                self.transmit(now, dma);
            }
            reg::SMI_CTRL => {
                self.management(v);
                self.follow_link(now, dma);
            }
            reg::PHY_ADDR => {
                self.store(at, v, mask);
                if v & PHY_CLEAR_MIB != 0 {
                    self.regs[reg::MIB..reg::GM + reg::GM_LEN].fill(0);
                }
            }
            _ => {
                let base = at & !0x7f;
                match at - base {
                    r if base == queue::RX || base == queue::TX => self.write_queue(base, r, v, mask, now, dma),
                    _ => self.store(at, v, mask),
                }
            }
        }
    }

    fn store(&mut self, at: usize, v: u32, mask: u32) {
        self.set(at, self.get(at) & !mask | v);
    }

    fn write_queue(&mut self, q: usize, r: usize, v: u32, mask: u32, now: u64, dma: &mut dyn DmaMemory) {
        match r {
            queue::CSR => self.latch(q + r, v, QUEUE_PAIRS),
            queue::PREFETCH_CTRL => {
                self.latch(q + r, v, OPERATION);
                if v & RESET_SET != 0 {
                    self.regs[q + queue::LAST_IDX..q + queue::PUT_IDX + 4].fill(0);
                    if q == queue::TX {
                        self.reset_tx();
                        self.tx_unreported = 0;
                        self.tx_report_at = None;
                    } else {
                        self.rx_high = 0;
                    }
                }
            }
            queue::GET_IDX | queue::DONE => return,
            _ => self.store(q + r, v, mask),
        }
        if q == queue::TX {
            self.transmit(now, dma);
        } else {
            self.receive_pending(now, dma);
        }
    }

    fn queue_runs(&self, q: usize) -> bool {
        (self.get(q + queue::CSR) & self.get(q + queue::PREFETCH_CTRL) & OP_ON) != 0
    }

    /// The next element of the ring of `q`, if the driver has added one.
    fn next_element(&self, q: usize, dma: &mut dyn DmaMemory) -> Option<Element> {
        let at = self.get(q + queue::GET_IDX) & 0xffff;
        if at == self.get(q + queue::PUT_IDX) & 0xffff {
            return None;
        }
        let ring = (self.get(q + queue::ADDR_HI) as u64) << 32 | self.get(q + queue::ADDR_LO) as u64;
        let mut e = [0; 8];
        dma.read_phys(ring + 8 * at as u64, &mut e);
        let [a, b, c, d, l, m, ctrl, op] = e;
        Some(Element { addr: u32::from_le_bytes([a, b, c, d]), len: u16::from_le_bytes([l, m]), ctrl, op: op & !op::OWNER })
    }

    fn consume(&mut self, q: usize) {
        let at = self.get(q + queue::GET_IDX) & 0xffff;
        let next = if at >= self.get(q + queue::LAST_IDX) & 0xffff { 0 } else { at + 1 };
        self.set(q + queue::GET_IDX, next);
        self.set(q + queue::DONE, next);
    }

    fn ring_len(&self, q: usize) -> u32 {
        (self.get(q + queue::LAST_IDX) & 0xffff) + 1
    }

    fn transmit(&mut self, now: u64, dma: &mut dyn DmaMemory) {
        if !self.queue_runs(queue::TX) || !self.link || self.get(reg::GP_CTRL) & GP_TX_ENABLE == 0 {
            return;
        }
        for _ in 0..self.ring_len(queue::TX) {
            let Some(e) = self.next_element(queue::TX, dma) else { break };
            self.consume(queue::TX);
            self.tx_unreported += 1;
            self.transmit_element(&e, dma);
        }
        if self.tx_unreported == 0 {
            return;
        }
        let timer = self.get(reg::STAT_TX_TIMER_CTRL) & TIMER_START != 0;
        if !timer || self.tx_unreported >= self.get(reg::STAT_TX_IDX_TH) & 0xfff {
            self.report_tx(dma);
        } else {
            let wait = self.get(reg::STAT_TX_TIMER_INI) as u64 * CLOCK_NS;
            self.tx_report_at.get_or_insert(now + wait);
        }
    }

    fn transmit_element(&mut self, e: &Element, dma: &mut dyn DmaMemory) {
        let t = &mut self.tx;
        match e.op {
            o if op::CHECKSUM.contains(&o) => {
                if o & op::CHECKSUM_START != 0 {
                    t.sum_start = (e.addr >> 16) as u16;
                }
                if o & op::CHECKSUM_WRITE != 0 {
                    t.sum_at = e.addr as u16;
                }
                if o & op::CHECKSUM_INIT != 0 {
                    t.sum_init = e.len;
                }
            }
            o if op::SETUP.contains(&o) => {
                if o & op::ADDR64 != 0 {
                    t.high = e.addr;
                }
                if o & op::VLAN != 0 {
                    t.vlan = e.len.to_le_bytes();
                }
                if o & op::LARGE_LEN != 0 {
                    t.large_len = e.addr;
                }
            }
            op::BUFFER | op::PACKET | op::LARGE_SEND => {
                if e.op != op::BUFFER {
                    self.tx_frame.clear();
                    self.tx_large = e.op == op::LARGE_SEND;
                    self.tx_ctrl = 0;
                }
                self.tx_ctrl |= e.ctrl;
                let start = self.tx_frame.len();
                if start + e.len as usize <= MAX_TX_BYTES {
                    self.tx_frame.resize(start + e.len as usize, 0);
                    dma.read_phys((t.high as u64) << 32 | e.addr as u64, &mut self.tx_frame[start..]);
                }
                if e.ctrl & END_OF_PACKET != 0 {
                    self.finish_frame();
                }
            }
            _ => {}
        }
    }

    fn finish_frame(&mut self) {
        let ctrl = self.tx_ctrl;
        let mut frame = std::mem::take(&mut self.tx_frame);
        let vlan = (ctrl & INSERT_VLAN != 0 && self.get(reg::TX_GMF_CTRL) & VLAN_ON != 0).then_some(self.tx.vlan);
        if self.tx_large {
            let max = self.tx.large_len as usize;
            let mut out = Vec::new();
            if segment(&frame, max, |f| out.push(f)).is_some() {
                out.into_iter().for_each(|f| self.send(f, vlan));
                return;
            }
        }
        let TxSetup { sum_start, sum_at, sum_init, .. } = self.tx;
        let (start, at) = (sum_start as usize, sum_at as usize);
        if ctrl & CALCULATE_SUM != 0 && start < frame.len() && at + 2 <= frame.len() {
            const UDP: u8 = 1 << 0;
            let total = match !sum(&frame[start..], sum_init) {
                0 if ctrl & UDP != 0 => 0xffff,
                total => total,
            };
            frame[at..at + 2].copy_from_slice(&total.to_le_bytes());
        }
        self.send(frame, vlan);
    }

    fn send(&mut self, mut frame: Vec<u8>, vlan: Option<[u8; 2]>) {
        if let Some(tag) = vlan {
            insert_vlan(&mut frame, tag);
        }
        if frame.len() < 14 {
            return;
        }
        if frame.len() < MIN_FRAME {
            frame.resize(MIN_FRAME, 0);
        }
        self.count(mib::TX_FRAMES, mib::TX_OCTETS, &frame);
        self.stats.tx_frames += 1;
        self.backend.send(&frame);
    }

    fn count(&mut self, frames: usize, octets: usize, frame: &[u8]) {
        let kind = match frame[0] & 1 {
            0 => 0,
            _ if frame[..6] == [0xff; 6] => 8,
            _ => 24,
        };
        for (counter, by) in [(frames + kind, 1), (octets, frame.len() as u64 + 4)] {
            let words = [0, 4, 8, 12].map(|n| reg::MIB + counter + n);
            let wide = counter == octets;
            let used = if wide { &words[..] } else { &words[..2] };
            let old = used.iter().rev().fold(0, |v, &at| v << 16 | (self.get(at) & 0xffff) as u64);
            for (n, &at) in used.iter().enumerate() {
                self.set(at, ((old + by) >> (16 * n)) as u32 & 0xffff);
            }
        }
    }

    fn status_runs(&self) -> bool {
        self.get(reg::STAT_CTRL) & OP_ON != 0
    }

    fn report(&mut self, status: u32, len: u16, op: u8, dma: &mut dyn DmaMemory) {
        if !self.status_runs() {
            return;
        }
        let at = self.get(reg::STAT_PUT_IDX);
        let ring = (self.get(reg::STAT_LIST_HI) as u64) << 32 | self.get(reg::STAT_LIST_LO) as u64;
        let e = (op as u64 | op::OWNER as u64) << 56 | (len as u64) << 32 | status as u64;
        dma.write_phys(ring + 8 * at as u64, &e.to_le_bytes());
        let next = if at >= self.get(reg::STAT_LAST_IDX) & 0xffff { 0 } else { at + 1 };
        self.set(reg::STAT_PUT_IDX, next);
        self.status_irq = true;
    }

    fn report_tx(&mut self, dma: &mut dyn DmaMemory) {
        let done = self.get(queue::TX + queue::GET_IDX) & 0xfff;
        self.set(reg::STAT_TXA1_RIDX, done);
        self.report(done, 0, op::TX_INDEX, dma);
        self.tx_unreported = 0;
        self.tx_report_at = None;
    }

    fn receive_pending(&mut self, now: u64, dma: &mut dyn DmaMemory) {
        let before = self.get(reg::STAT_PUT_IDX);
        while let Some(frame) = self.pending_rx.take().or_else(|| self.backend.recv()) {
            let runs = self.queue_runs(queue::RX) && self.status_runs() && self.link;
            if !runs || self.get(reg::GP_CTRL) & GP_RX_ENABLE == 0 || frame.len() < 14 || !self.accepts(&frame) {
                self.stats.rx_dropped += 1;
                continue;
            }
            if !self.find_rx_buffer(dma) {
                self.pending_rx = Some(frame);
                break;
            }
            self.receive(frame, now, dma);
        }
        // The driver will look at the ring anyway.
        if self.tx_unreported > 0 && self.get(reg::STAT_PUT_IDX) != before {
            self.report_tx(dma);
        }
    }

    fn accepts(&self, frame: &[u8]) -> bool {
        let ctrl = self.get(reg::RX_CTRL);
        let to = &frame[..6];
        if to == [0xff; 6] {
            true
        } else if to[0] & 1 != 0 {
            let hash = multicast_hash(to);
            let word = self.get(reg::MC_HASH + 4 * (hash / 16));
            ctrl & RX_MULTICAST_FILTER == 0 || word >> (hash % 16) & 1 != 0
        } else {
            let own = |base: usize| (0..6).all(|i| self.regs[base + 4 * (i / 2) + i % 2] == to[i]);
            ctrl & RX_UNICAST_FILTER == 0 || reg::SRC_ADDRS.into_iter().any(own)
        }
    }

    fn setup_rx(&mut self, e: &Element) {
        if op::CHECKSUM.contains(&e.op) && e.op & op::CHECKSUM_START != 0 {
            self.rx_sum_starts = [e.addr as u16, (e.addr >> 16) as u16];
        }
        if op::SETUP.contains(&e.op) && e.op & op::ADDR64 != 0 {
            self.rx_high = e.addr;
        }
    }

    /// Skips to the element with the first buffer of a frame.
    fn find_rx_buffer(&mut self, dma: &mut dyn DmaMemory) -> bool {
        for _ in 0..self.ring_len(queue::RX) {
            match self.next_element(queue::RX, dma) {
                None => return false,
                Some(e) if e.op == op::PACKET => return true,
                Some(e) => {
                    self.setup_rx(&e);
                    self.consume(queue::RX);
                }
            }
        }
        false
    }

    fn receive(&mut self, mut frame: Vec<u8>, now: u64, dma: &mut dyn DmaMemory) {
        if frame.len() < MIN_FRAME {
            frame.resize(MIN_FRAME, 0);
        }
        self.count(mib::RX_FRAMES, mib::RX_OCTETS, &frame);
        self.stats.rx_frames += 1;
        let mut flags = match frame[0] & 1 {
            0 => FRAME_OK,
            _ if frame[..6] == [0xff; 6] => FRAME_OK | FRAME_BROADCAST,
            _ => FRAME_OK | FRAME_MULTICAST,
        };
        let crc = (self.get(reg::RX_CTRL) & RX_STRIP_CRC == 0).then(|| crc32fast::hash(&frame).to_le_bytes());
        let mut len = frame.len();
        let mut tag = None;
        if frame[12..14] == VLAN_TYPE {
            flags |= FRAME_VLAN;
            if self.get(reg::RX_GMF_CTRL) & VLAN_ON != 0 {
                tag = Some(u16::from_le_bytes([frame[14], frame[15]]));
                frame.drain(12..16);
            }
        }
        let sums = self.rx_sum_starts.map(|s| frame.get(s as usize..).map_or(0, |d| sum(d, 0)));
        if let Some(crc) = crc {
            frame.extend(crc);
            len += crc.len();
        }

        let mut left = &frame[..];
        let mut first = true;
        while let Some(e) = self.next_element(queue::RX, dma) {
            match e.op {
                op::PACKET if !first => break,
                op::PACKET | op::BUFFER => {
                    let n = left.len().min(e.len as usize);
                    dma.write_phys((self.rx_high as u64) << 32 | e.addr as u64, &left[..n]);
                    left = &left[n..];
                    first = false;
                }
                _ => self.setup_rx(&e),
            }
            self.consume(queue::RX);
        }
        if !left.is_empty() {
            flags = flags & !FRAME_OK | FRAME_TOO_LONG;
        }

        if self.get(reg::TIST_CTRL) & TIMER_START != 0 {
            self.report((now / CLOCK_NS) as u32, 0, op::RX_TIMESTAMP, dma);
        }
        let with_tag = if tag.is_some() { op::RX_VLAN } else { 0 };
        if self.get(queue::RX + queue::CSR) & QUEUE_RX_CHECKSUM != 0 {
            let status = (sums[1] as u32) << 16 | sums[0] as u32;
            self.report(status, tag.unwrap_or(0), op::RX_CHECKSUMS | with_tag, dma);
        } else if let Some(tag) = tag {
            self.report(0, tag, op::RX_VLAN, dma);
        }
        self.report((len as u32) << 16 | flags, frame.len() as u16, op::RX_STATUS, dma);
    }
}

#[cfg(test)]
mod tests;
