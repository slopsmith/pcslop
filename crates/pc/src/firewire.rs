//! Agere FW323 FireWire controller (PCI 11C1:5811, revision 0x61), an OHCI
//! 1394 link with a three-port IEEE 1394a PHY, and nothing plugged into it.
//!
//! Registers, descriptors and self-ID packets follow the 1394 Open Host
//! Controller Interface Specification 1.1 and IEEE 1394a-2000, with the names
//! and the behaviour drivers rely on from Linux's drivers/firewire/ohci.c and
//! ohci.h (Copyright (C) 2003-2006 Kristian Hoegsberg, GPL-2.0-or-later).
//!
//! The machine is the only node on its bus. A bus reset ends with its own
//! self-ID packet, and nobody acknowledges what it sends to others.
//! Isochronous contexts start, but no packet ever goes through them.

use net::DmaMemory;
use snapshot::{Reader, Result, Snap, Writer};

use crate::core::{Core, NoDma, RamDma};
use crate::device::{Claims, Device, Mmio, floating};
use crate::pci::{self, BarKind, ConfigSpace};
use crate::pci_bus::PciBus;

const REGISTERS_BAR: usize = 0;
const REGISTERS_SIZE: u32 = 0x1000;

pub(crate) fn config() -> ConfigSpace {
    const AGERE: u16 = 0x11c1;
    const FW323: u16 = 0x5811;
    const OHCI_1394: u32 = 0x0c_00_10;
    let mut c = ConfigSpace::new(AGERE, FW323, OHCI_1394, 0x61, 0);
    c.set16(pci::SUBSYSTEM, AGERE);
    c.set16(pci::SUBSYSTEM + 2, FW323);
    c.add_bar(REGISTERS_BAR, BarKind::Mem, REGISTERS_SIZE);
    c.data[pci::INTERRUPT_PIN] = 1;
    c.writable[0x0c] = 0xff;
    c.data[0x3e] = 0x0c;
    c.data[0x3f] = 0x18;
    let pm = c.add_capability(0x44, pci::CAP_PM);
    c.set16(pm + 2, 0xfe02);
    c.lock(pm, 8);
    c.writable[pm + 4] = 0x03;
    c.writable[pm + 5] = 0x01;
    c
}

mod reg {
    pub const VERSION: usize = 0x000;
    pub const AT_RETRIES: usize = 0x008;
    pub const CSR_DATA: usize = 0x00c;
    pub const CSR_COMPARE: usize = 0x010;
    pub const CSR_CONTROL: usize = 0x014;
    pub const CONFIG_ROM_HEADER: usize = 0x018;
    pub const BUS_ID: usize = 0x01c;
    pub const BUS_OPTIONS: usize = 0x020;
    pub const GUID_HI: usize = 0x024;
    pub const GUID_LO: usize = 0x028;
    pub const CONFIG_ROM_MAP: usize = 0x034;
    pub const HC_CONTROL: usize = 0x050;
    pub const SELF_ID_BUFFER: usize = 0x064;
    pub const SELF_ID_COUNT: usize = 0x068;
    pub const MULTI_CHANNEL_HI: usize = 0x070;
    pub const MULTI_CHANNEL_LO: usize = 0x078;
    pub const INT_EVENT: usize = 0x080;
    pub const INT_MASK: usize = 0x088;
    pub const ISO_XMIT_EVENT: usize = 0x090;
    pub const ISO_XMIT_MASK: usize = 0x098;
    pub const ISO_RECV_EVENT: usize = 0x0a0;
    pub const ISO_RECV_MASK: usize = 0x0a8;
    pub const INITIAL_BANDWIDTH: usize = 0x0b0;
    pub const INITIAL_CHANNELS_HI: usize = 0x0b4;
    pub const INITIAL_CHANNELS_LO: usize = 0x0b8;
    pub const LINK_CONTROL: usize = 0x0e0;
    pub const NODE_ID: usize = 0x0e8;
    pub const PHY_CONTROL: usize = 0x0ec;
    pub const CYCLE_TIMER: usize = 0x0f0;
    pub const REQUEST_FILTER_HI: usize = 0x100;
    pub const REQUEST_FILTER_LO: usize = 0x108;
    pub const PHYSICAL_FILTER_HI: usize = 0x110;
    pub const PHYSICAL_FILTER_LO: usize = 0x118;
    pub const PHYSICAL_UPPER_BOUND: usize = 0x120;
    pub const CONTEXTS: usize = 0x180;
}

/// Register pairs of which one address sets bits and the next one clears them.
const SET_CLEAR: [usize; 14] = [
    reg::HC_CONTROL,
    reg::MULTI_CHANNEL_HI,
    reg::MULTI_CHANNEL_LO,
    reg::INT_EVENT,
    reg::INT_MASK,
    reg::ISO_XMIT_EVENT,
    reg::ISO_XMIT_MASK,
    reg::ISO_RECV_EVENT,
    reg::ISO_RECV_MASK,
    reg::LINK_CONTROL,
    reg::REQUEST_FILTER_HI,
    reg::REQUEST_FILTER_LO,
    reg::PHYSICAL_FILTER_HI,
    reg::PHYSICAL_FILTER_LO,
];

mod control {
    pub const PROGRAM_PHY_ENABLE: u32 = 1 << 23;
    pub const LINK_POWER: u32 = 1 << 19;
    pub const LINK_ENABLE: u32 = 1 << 17;
    pub const SOFT_RESET: u32 = 1 << 16;
    pub const WRITABLE: u32 = 0xe0ce_0000;
}

mod link {
    pub const RECEIVE_SELF_ID: u32 = 1 << 9;
    pub const CYCLE_TIMER_ENABLE: u32 = 1 << 20;
    pub const WRITABLE: u32 = 0x0070_0640;
}

mod event {
    pub const REQUEST_SENT: u32 = 1 << 0;
    pub const RESPONSE_SENT: u32 = 1 << 1;
    pub const REQUEST_BUFFER: u32 = 1 << 2;
    pub const REQUEST_PACKET: u32 = 1 << 4;
    pub const ISO_SENT: u32 = 1 << 6;
    pub const ISO_RECEIVED: u32 = 1 << 7;
    pub const SELF_ID_COMPLETE_2: u32 = 1 << 15;
    pub const SELF_ID_COMPLETE: u32 = 1 << 16;
    pub const BUS_RESET: u32 = 1 << 17;
    pub const CYCLE_START: u32 = 1 << 20;
    pub const CYCLE_64_SECONDS: u32 = 1 << 21;
    pub const PHY_REGISTER_READ: u32 = 1 << 26;
    pub const MASTER_ENABLE: u32 = 1 << 31;
}

mod node {
    pub const ID_VALID: u32 = 1 << 31;
    pub const ROOT: u32 = 1 << 30;
    pub const CABLE_POWER: u32 = 1 << 27;
    pub const BUS_NUMBER: u32 = 0xffc0;
}

mod context {
    pub const RUN: u32 = 1 << 15;
    pub const WAKE: u32 = 1 << 12;
    pub const DEAD: u32 = 1 << 11;
    pub const ACTIVE: u32 = 1 << 10;
    pub const EVENT: u32 = 0xff;
    /// What the driver sets in an isochronous context.
    pub const ISO_OPTIONS: u32 = 0xffff_0000;

    pub const MISSING_ACK: u32 = 0x03;
    pub const BAD_DESCRIPTOR: u32 = 0x06;
    pub const BUS_RESET: u32 = 0x09;
    pub const ACK_COMPLETE: u32 = 0x11;

    pub const SET: usize = 0x00;
    pub const CLEAR: usize = 0x04;
    pub const COMMAND: usize = 0x0c;
    pub const MATCH: usize = 0x10;
}

mod descriptor {
    pub const LAST: u16 = 1 << 12;
    pub const IMMEDIATE: u16 = 0b010 << 8;
    pub const KEY: u16 = 0b111 << 8;
    pub const INTERRUPT: u16 = 0b11 << 4;
    pub const INTERRUPT_ON_ERROR: u16 = 0b01 << 4;
    pub const SIZE: u32 = 16;
}

const REQUEST_SEND: usize = 0;
const RESPONSE_SEND: usize = 1;
const REQUEST_RECEIVE: usize = 2;
const ASYNC_CONTEXTS: usize = 4;
const ISO_XMIT: usize = ASYNC_CONTEXTS;
/// How many contexts the FW323 has in each isochronous direction.
const ISO_CONTEXTS: usize = 8;
const ISO_MASK: u32 = (1 << ISO_CONTEXTS) - 1;
const ISO_RECV: usize = ISO_XMIT + ISO_CONTEXTS;
const CONTEXTS: usize = ISO_RECV + ISO_CONTEXTS;

/// OHCI 1.1, without a GUID ROM.
const VERSION: u32 = 0x0001_0010;
/// "1394"
const BUS_ID: u32 = 0x3133_3934;
/// 400 Mbit/s.
const LINK_SPEED: u32 = 2;
const MAX_RECORD_2048: u32 = 0xa << 12;
/// Apple's prefix. Nothing else is ever on the bus.
const GUID: [u32; 2] = [0x0016_cbff, 0xfe36_0001];
const NO_BUS_MANAGER: u32 = 0x3f;
const BANDWIDTH: u32 = 4915;

/// Cycles run at 8 kHz, and the timer counts 3072 ticks in each.
const TICKS_PER_CYCLE: u64 = 3072;
const CYCLE_NS: u64 = 125_000;
const CYCLES_PER_SECOND: u64 = 8000;
/// The timer has 7 bits of seconds.
const CYCLES: u64 = 128 * CYCLES_PER_SECOND;
/// From the start of a bus reset until the self-ID packets are in.
const BUS_RESET_NS: u64 = 200_000;
/// Descriptor blocks that a context runs before the guest gets its turn.
const MAX_BLOCKS: usize = 256;

mod phy {
    pub const PORTS: u8 = 3;
    pub const GAP_COUNT: u8 = 0x3f;
    pub const INITIATE_RESET: u8 = 1 << 6;
    pub const LINK_ON: u8 = 1 << 7;
    pub const CONTENDER: u8 = 1 << 6;
    pub const SHORT_RESET: u8 = 1 << 6;
    pub const STATUS: u8 = 0x3c;
}

#[derive(Snap)]
struct Phy {
    gap: u8,
    /// Register 1's root hold-off bit.
    hold_off: u8,
    link: u8,
    options: u8,
    page: u8,
}

impl Phy {
    fn new() -> Phy {
        Phy { gap: phy::GAP_COUNT, hold_off: 0, link: phy::LINK_ON, options: 0, page: 0 }
    }

    fn read(&self, at: u8) -> u8 {
        const ROOT_WITH_CABLE_POWER: u8 = 0b11;
        const EXTENDED: u8 = 0b111 << 5;
        const S400: u8 = 0b010 << 5;
        const AGERE: [u8; 3] = [0x00, 0x60, 0x1d];
        const FW323: [u8; 3] = [0x03, 0x23, 0x00];
        match (at, self.page >> 5) {
            (0, _) => ROOT_WITH_CABLE_POWER,
            (1, _) => self.hold_off | self.gap,
            (2, _) => EXTENDED | phy::PORTS,
            (3, _) => S400,
            (4, _) => self.link,
            (5, _) => self.options,
            (7, _) => self.page,
            (8, 1) => 1,
            (10..=12, 1) => AGERE[at as usize - 10],
            (13..=15, 1) => FW323[at as usize - 13],
            _ => 0,
        }
    }

    /// Returns whether the write starts a bus reset.
    fn write(&mut self, at: u8, v: u8) -> bool {
        match at {
            1 => {
                self.gap = v & phy::GAP_COUNT;
                self.hold_off = v & 0x80;
                v & phy::INITIATE_RESET != 0
            }
            4 => {
                self.link = v & 0xc7;
                false
            }
            5 => {
                self.options = v & !(phy::STATUS | phy::SHORT_RESET);
                v & phy::SHORT_RESET != 0
            }
            7 => {
                self.page = v & 0xef;
                false
            }
            _ => false,
        }
    }

    fn self_id(&self, link_powered: bool) -> u32 {
        const SELF_ID: u32 = 0b10 << 30;
        const S400: u32 = 0b10 << 14;
        const INITIATED_RESET: u32 = 1 << 1;
        const NOTHING_CONNECTED: u32 = 0b01;
        let link = (link_powered && self.link & phy::LINK_ON != 0) as u32;
        let contender = (self.link & phy::CONTENDER != 0) as u32;
        let ports = (0..phy::PORTS).fold(0, |v, n| v | NOTHING_CONNECTED << (6 - 2 * n));
        SELF_ID | link << 22 | (self.gap as u32) << 16 | S400 | contender << 11 | (self.link as u32 & 7) << 8 | ports | INITIATED_RESET
    }
}

#[derive(Clone, Copy, Default, Snap)]
struct Context {
    control: u32,
    /// The block to run next, with its length in the lowest bits.
    command: u32,
    /// The last descriptor of the block that ran before, whose branch the
    /// driver may still fill in.
    ran: Option<u32>,
    match_: u32,
}

#[derive(Snap)]
struct Link {
    regs: Vec<u32>,
    /// Bus manager ID, bandwidth and channels.
    csrs: [u32; 4],
    phy: Phy,
    contexts: Vec<Context>,
    generation: u8,
    self_id_at: Option<u64>,
    /// The cycle timer in cycles at `timer_ns`, which moves on while it runs.
    timer: u64,
    timer_ns: u64,
}

impl Link {
    fn new() -> Link {
        let mut l = Link {
            regs: vec![0; reg::CONTEXTS / 4],
            csrs: [0; 4],
            phy: Phy::new(),
            contexts: vec![Context::default(); CONTEXTS],
            generation: 0,
            self_id_at: None,
            timer: 0,
            timer_ns: 0,
        };
        l.reset();
        l
    }

    fn reset(&mut self) {
        self.regs.fill(0);
        for (at, v) in [
            (reg::VERSION, VERSION),
            (reg::BUS_ID, BUS_ID),
            (reg::BUS_OPTIONS, MAX_RECORD_2048 | LINK_SPEED),
            (reg::GUID_HI, GUID[0]),
            (reg::GUID_LO, GUID[1]),
            (reg::HC_CONTROL, control::PROGRAM_PHY_ENABLE),
            (reg::INITIAL_BANDWIDTH, BANDWIDTH),
            (reg::INITIAL_CHANNELS_HI, u32::MAX),
            (reg::INITIAL_CHANNELS_LO, u32::MAX),
            (reg::NODE_ID, node::BUS_NUMBER),
        ] {
            self.set(at, v);
        }
        self.phy = Phy::new();
        self.contexts.fill(Context::default());
        self.self_id_at = None;
        self.timer = 0;
        self.reset_csrs();
    }

    fn reset_csrs(&mut self) {
        let initial = |at| self.get(at);
        self.csrs = [NO_BUS_MANAGER, initial(reg::INITIAL_BANDWIDTH), initial(reg::INITIAL_CHANNELS_HI), initial(reg::INITIAL_CHANNELS_LO)];
    }

    fn get(&self, at: usize) -> u32 {
        self.regs[at / 4]
    }

    fn set(&mut self, at: usize, v: u32) {
        self.regs[at / 4] = v;
    }

    fn raise(&mut self, events: u32) {
        self.set(reg::INT_EVENT, self.get(reg::INT_EVENT) | events);
    }

    fn events(&self) -> u32 {
        let iso = |event, mask, bit| if self.get(event) & self.get(mask) != 0 { bit } else { 0 };
        self.get(reg::INT_EVENT)
            | iso(reg::ISO_XMIT_EVENT, reg::ISO_XMIT_MASK, event::ISO_SENT)
            | iso(reg::ISO_RECV_EVENT, reg::ISO_RECV_MASK, event::ISO_RECEIVED)
    }

    fn irq(&self) -> bool {
        let mask = self.get(reg::INT_MASK);
        mask & event::MASTER_ENABLE != 0 && self.events() & mask != 0
    }

    fn timer_runs(&self) -> bool {
        self.get(reg::LINK_CONTROL) & link::CYCLE_TIMER_ENABLE != 0
    }

    /// Brings the cycle timer and the bus reset up to `now`.
    fn catch_up(&mut self, now: u64, dma: &mut dyn DmaMemory) {
        const HALF: u64 = CYCLES / 2;
        let cycles = now.saturating_sub(self.timer_ns) / CYCLE_NS;
        if !self.timer_runs() {
            self.timer_ns = now;
        } else if cycles > 0 {
            if self.timer / HALF != (self.timer + cycles) / HALF {
                self.raise(event::CYCLE_64_SECONDS);
            }
            self.raise(event::CYCLE_START);
            self.timer = (self.timer + cycles) % CYCLES;
            self.timer_ns += cycles * CYCLE_NS;
        }
        if self.self_id_at.is_some_and(|at| at <= now) {
            self.finish_bus_reset(dma);
        }
    }

    fn next_event_ns(&self) -> Option<u64> {
        let wanted = |e| self.get(reg::INT_MASK) & e != 0 && self.get(reg::INT_EVENT) & e == 0;
        let timer = |cycles: u64| self.timer_runs().then_some(self.timer_ns + cycles * CYCLE_NS);
        let cycle = if wanted(event::CYCLE_START) { timer(1) } else { None };
        let long = if wanted(event::CYCLE_64_SECONDS) { timer(CYCLES / 2 - self.timer % (CYCLES / 2)) } else { None };
        [self.self_id_at, cycle, long].into_iter().flatten().min()
    }

    fn cycle_timer(&self, now: u64) -> u32 {
        let ticks = now.saturating_sub(self.timer_ns).min(CYCLE_NS - 1) * TICKS_PER_CYCLE / CYCLE_NS;
        let (seconds, cycle) = (self.timer / CYCLES_PER_SECOND, self.timer % CYCLES_PER_SECOND);
        (seconds << 25 | cycle << 12 | ticks) as u32
    }

    fn start_bus_reset(&mut self, now: u64) {
        self.raise(event::BUS_RESET);
        self.set(reg::NODE_ID, self.get(reg::NODE_ID) & node::BUS_NUMBER);
        for n in [REQUEST_SEND, RESPONSE_SEND] {
            self.contexts[n].control &= !context::ACTIVE;
        }
        const ANY_BUS: u32 = 1 << 31;
        self.set(reg::REQUEST_FILTER_HI, self.get(reg::REQUEST_FILTER_HI) & ANY_BUS);
        for at in [reg::REQUEST_FILTER_LO, reg::PHYSICAL_FILTER_HI, reg::PHYSICAL_FILTER_LO] {
            self.set(at, 0);
        }
        self.reset_csrs();
        self.self_id_at = Some(now + BUS_RESET_NS);
    }

    fn finish_bus_reset(&mut self, dma: &mut dyn DmaMemory) {
        self.self_id_at = None;
        self.generation = self.generation.wrapping_add(1);
        let id = self.get(reg::NODE_ID) & node::BUS_NUMBER;
        self.set(reg::NODE_ID, id | node::ID_VALID | node::ROOT | node::CABLE_POWER);
        if self.get(reg::HC_CONTROL) & control::LINK_ENABLE == 0 {
            return;
        }
        let generation = (self.generation as u32) << 16;
        self.receive_reset_packet(generation, dma);
        if self.get(reg::LINK_CONTROL) & link::RECEIVE_SELF_ID != 0 {
            let packet = self.phy.self_id(true);
            let received = [generation, packet, !packet];
            write_words(dma, self.get(reg::SELF_ID_BUFFER), &received);
            self.set(reg::SELF_ID_COUNT, generation | size_of_val(&received) as u32);
            self.raise(event::SELF_ID_COMPLETE | event::SELF_ID_COMPLETE_2);
        }
    }

    /// Tells the driver in its stream of received requests where the bus was reset.
    fn receive_reset_packet(&mut self, generation: u32, dma: &mut dyn DmaMemory) {
        const PHY_PACKET: u32 = 0xe << 4;
        let c = &mut self.contexts[REQUEST_RECEIVE];
        if c.control & context::ACTIVE == 0 {
            return;
        }
        c.control = c.control & !context::EVENT | context::BUS_RESET;
        let status = c.control & 0xffff;
        let mut events = 0;
        let packet = [PHY_PACKET, 0, generation, status << 16];
        let mut left = &packet[..];
        for _ in 0..MAX_BLOCKS {
            if left.is_empty() || c.command & 0xf == 0 {
                break;
            }
            let at = c.command & !0xf;
            let [head, data, branch, state] = read_words(dma, at);
            let (size, free) = (head & 0xffff, state & 0xffff);
            let n = (free / 4).min(left.len() as u32);
            write_words(dma, data.wrapping_add(size.wrapping_sub(free)), &left[..n as usize]);
            left = &left[n as usize..];
            let free = free - 4 * n;
            if n > 0 {
                write_words(dma, at + 12, &[status << 16 | free]);
            }
            if free < 4 {
                if n > 0 {
                    events |= event::REQUEST_BUFFER;
                }
                if branch & 0xf == 0 {
                    break;
                }
                c.command = branch;
            }
        }
        self.raise(events | event::REQUEST_PACKET);
    }

    fn context_at(at: usize) -> Option<(usize, usize)> {
        let (base, first, size) = match at {
            0x180..0x200 => (0x180, 0, 0x20),
            0x200..0x280 => (0x200, ISO_XMIT, 0x10),
            0x400..0x500 => (0x400, ISO_RECV, 0x20),
            _ => return None,
        };
        Some((first + (at - base) / size, (at - base) % size))
    }

    fn read(&mut self, at: usize, now: u64, dma: &mut dyn DmaMemory) -> u32 {
        self.catch_up(now, dma);
        if let Some((n, r)) = Link::context_at(at) {
            let c = &self.contexts[n];
            return match r {
                context::SET | context::CLEAR => c.control,
                context::COMMAND => c.command,
                context::MATCH => c.match_,
                _ => 0,
            };
        }
        if at >= reg::CONTEXTS {
            return 0;
        }
        // The address that clears bits reads as the masked events.
        let masked = |event: usize, mask: usize| self.get(event) & self.get(mask);
        match at {
            reg::CYCLE_TIMER => self.cycle_timer(now),
            reg::INT_EVENT => self.events(),
            0x084 => self.events() & self.get(reg::INT_MASK),
            0x094 => masked(reg::ISO_XMIT_EVENT, reg::ISO_XMIT_MASK),
            0x0a4 => masked(reg::ISO_RECV_EVENT, reg::ISO_RECV_MASK),
            _ if SET_CLEAR.contains(&(at.wrapping_sub(4))) => self.get(at - 4),
            _ => self.get(at),
        }
    }

    fn write(&mut self, at: usize, v: u32, now: u64, dma: &mut dyn DmaMemory) {
        self.catch_up(now, dma);
        if let Some((n, r)) = Link::context_at(at) {
            return self.write_context(n, r, v, dma);
        }
        if SET_CLEAR.contains(&at) {
            return self.set_bits(at, v, now);
        }
        if at >= 4 && SET_CLEAR.contains(&(at - 4)) {
            return self.clear_bits(at - 4, v, dma);
        }
        match at {
            reg::AT_RETRIES | reg::CSR_DATA | reg::CSR_COMPARE | reg::CONFIG_ROM_HEADER => self.set(at, v),
            reg::INITIAL_BANDWIDTH => self.set(at, v & 0x1fff),
            reg::INITIAL_CHANNELS_HI | reg::INITIAL_CHANNELS_LO | reg::PHYSICAL_UPPER_BOUND => self.set(at, v),
            reg::CSR_CONTROL => {
                const DONE: u32 = 1 << 31;
                let csr = (v & 3) as usize;
                let old = self.csrs[csr];
                if old == self.get(reg::CSR_COMPARE) {
                    self.csrs[csr] = self.get(reg::CSR_DATA);
                }
                self.set(reg::CSR_DATA, old);
                self.set(at, DONE | v & 3);
            }
            reg::BUS_OPTIONS => self.set(at, v & !7 | LINK_SPEED),
            reg::CONFIG_ROM_MAP => self.set(at, v & !0x3ff),
            reg::SELF_ID_BUFFER => self.set(at, v & !0x7ff),
            reg::NODE_ID => self.set(at, self.get(at) & !node::BUS_NUMBER | v & node::BUS_NUMBER),
            reg::PHY_CONTROL => self.access_phy(v, now),
            reg::CYCLE_TIMER => {
                let cycle = (v >> 12 & 0x1fff) as u64 % CYCLES_PER_SECOND;
                self.timer = (v >> 25) as u64 * CYCLES_PER_SECOND + cycle;
                self.timer_ns = now;
            }
            _ => {}
        }
    }

    fn set_bits(&mut self, at: usize, v: u32, now: u64) {
        let allowed = match at {
            reg::HC_CONTROL if v & control::SOFT_RESET != 0 => {
                self.reset();
                self.timer_ns = now;
                return;
            }
            reg::HC_CONTROL => control::WRITABLE & !control::PROGRAM_PHY_ENABLE,
            reg::LINK_CONTROL => link::WRITABLE,
            reg::ISO_XMIT_EVENT | reg::ISO_XMIT_MASK | reg::ISO_RECV_EVENT | reg::ISO_RECV_MASK => ISO_MASK,
            reg::INT_EVENT => !event::MASTER_ENABLE,
            _ => u32::MAX,
        };
        self.set(at, self.get(at) | v & allowed);
    }

    fn clear_bits(&mut self, at: usize, v: u32, dma: &mut dyn DmaMemory) {
        // Only a reset turns the link off again.
        let kept = if at == reg::HC_CONTROL { control::LINK_ENABLE } else { 0 };
        self.set(at, self.get(at) & (!v | kept));
        if at == reg::INT_EVENT && v & event::BUS_RESET != 0 {
            self.transmit(REQUEST_SEND, dma);
            self.transmit(RESPONSE_SEND, dma);
        }
    }

    fn access_phy(&mut self, v: u32, now: u64) {
        const READ: u32 = 1 << 15;
        const WRITE: u32 = 1 << 14;
        const READ_DONE: u32 = 1 << 31;
        if self.get(reg::HC_CONTROL) & control::LINK_POWER == 0 {
            return;
        }
        let at = v >> 8 & 0xf;
        let mut done = v & 0xfff;
        if v & READ != 0 {
            done |= READ_DONE | at << 24 | (self.phy.read(at as u8) as u32) << 16;
            self.raise(event::PHY_REGISTER_READ);
        } else if v & WRITE != 0 && self.phy.write(at as u8, v as u8) {
            self.start_bus_reset(now);
        }
        self.set(reg::PHY_CONTROL, done);
    }

    fn write_context(&mut self, n: usize, r: usize, v: u32, dma: &mut dyn DmaMemory) {
        let options = if n >= ISO_XMIT { context::ISO_OPTIONS } else { 0 };
        let c = &mut self.contexts[n];
        match r {
            context::SET => {
                let starts = v & context::RUN != 0 && c.control & context::RUN == 0;
                c.control |= v & (context::RUN | options);
                if starts {
                    c.control &= !context::EVENT;
                    c.ran = None;
                }
                if c.control & context::DEAD == 0 && c.control & context::RUN != 0 && (starts || v & context::WAKE != 0) {
                    match n {
                        REQUEST_SEND | RESPONSE_SEND => self.transmit(n, dma),
                        _ => c.control |= context::ACTIVE,
                    }
                }
            }
            context::CLEAR => {
                c.control &= !(v & (context::RUN | options));
                if c.control & context::RUN == 0 {
                    c.control &= !(context::ACTIVE | context::DEAD);
                }
            }
            context::COMMAND if c.control & context::ACTIVE == 0 => c.command = v,
            context::MATCH => c.match_ = v,
            _ => {}
        }
    }

    /// Sends what is queued in transmit context `n`.
    fn transmit(&mut self, n: usize, dma: &mut dyn DmaMemory) {
        let c = &self.contexts[n];
        let stopped = c.control & context::RUN == 0 || c.control & context::DEAD != 0;
        if stopped || self.get(reg::INT_EVENT) & event::BUS_RESET != 0 || self.get(reg::HC_CONTROL) & control::LINK_ENABLE == 0 {
            return;
        }
        for _ in 0..MAX_BLOCKS {
            let c = &mut self.contexts[n];
            if let Some(last) = c.ran {
                c.command = read_words::<4>(dma, last)[2];
            }
            if c.command & 0xf == 0 {
                break;
            }
            let Some(last) = self.send_block(n, dma) else {
                let c = &mut self.contexts[n];
                c.control = c.control & !(context::EVENT | context::ACTIVE) | context::DEAD | context::BAD_DESCRIPTOR;
                return;
            };
            self.contexts[n].ran = Some(last);
        }
        self.contexts[n].control &= !context::ACTIVE;
    }

    /// Runs one descriptor block and returns the address of its last descriptor.
    fn send_block(&mut self, n: usize, dma: &mut dyn DmaMemory) -> Option<u32> {
        const PHY_PACKET: u32 = 0xe;
        let command = self.contexts[n].command;
        let (first, count) = (command & !0xf, command & 0xf);
        let packet = read_words::<8>(dma, first);
        if (packet[0] >> 16) as u16 & descriptor::KEY != descriptor::IMMEDIATE {
            return None;
        }
        let mut at = first;
        let flags = loop {
            if at >= first + count * descriptor::SIZE {
                return None;
            }
            let flags = (read_words::<4>(dma, at)[0] >> 16) as u16;
            if flags & descriptor::LAST != 0 {
                break flags;
            }
            at += if flags & descriptor::KEY == descriptor::IMMEDIATE { 2 * descriptor::SIZE } else { descriptor::SIZE };
        };
        let code = packet[4] >> 4 & 0xf;
        let status = if code == PHY_PACKET {
            self.send_phy_packet(packet[5]);
            context::ACK_COMPLETE
        } else {
            context::MISSING_ACK
        };
        let c = &mut self.contexts[n];
        c.control = c.control & !context::EVENT | context::ACTIVE | status;
        let sent_at = ((self.timer / CYCLES_PER_SECOND % 8) << 13) | (self.timer % CYCLES_PER_SECOND);
        write_words(dma, at + 12, &[(c.control & 0xffff) << 16 | sent_at as u32]);
        let failed = status != context::ACK_COMPLETE;
        let interrupts = match flags & descriptor::INTERRUPT {
            descriptor::INTERRUPT => true,
            descriptor::INTERRUPT_ON_ERROR => failed,
            _ => false,
        };
        if interrupts {
            self.raise(if n == REQUEST_SEND { event::REQUEST_SENT } else { event::RESPONSE_SENT });
        }
        Some(at)
    }

    /// The PHY hears what the link sends to all others.
    fn send_phy_packet(&mut self, packet: u32) {
        const CONFIGURATION: u32 = 0b00;
        const SETS_GAP_COUNT: u32 = 1 << 22;
        if packet >> 30 == CONFIGURATION && packet & SETS_GAP_COUNT != 0 {
            self.phy.gap = (packet >> 16) as u8 & phy::GAP_COUNT;
        }
    }
}

fn read_words<const N: usize>(dma: &mut dyn DmaMemory, at: u32) -> [u32; N] {
    let mut out = [0; N];
    for (n, w) in out.iter_mut().enumerate() {
        let mut b = [0; 4];
        dma.read_phys(at.wrapping_add(4 * n as u32) as u64, &mut b);
        *w = u32::from_le_bytes(b);
    }
    out
}

fn write_words(dma: &mut dyn DmaMemory, at: u32, words: &[u32]) {
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    dma.write_phys(at as u64, &bytes);
}

pub(crate) struct FireWire {
    link: Link,
    function: usize,
    /// The interrupt line as the board last saw it.
    raised: bool,
}

impl FireWire {
    pub fn new(function: usize) -> FireWire {
        FireWire { link: Link::new(), function, raised: false }
    }

    fn with_link<T>(&mut self, core: &mut Core, f: impl FnOnce(&mut Link, u64, &mut dyn DmaMemory) -> T) -> T {
        let now = core.now_ns();
        let out = if core.pci.cfg(self.function).bus_master() {
            f(&mut self.link, now, &mut RamDma(&mut core.mem))
        } else {
            f(&mut self.link, now, &mut NoDma)
        };
        let irq = self.link.irq();
        core.irq.pci_changed |= irq != self.raised;
        self.raised = irq;
        out
    }
}

impl Device for FireWire {
    fn name(&self) -> &'static str {
        "FireWire"
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        c.mem_bar(pci, self.function, REGISTERS_BAR);
    }

    fn mmio_read(&mut self, at: Mmio, core: &mut Core) -> u32 {
        let v = self.with_link(core, |l, now, dma| l.read(at.off as usize & !3, now, dma));
        v >> (8 * (at.off & 3)) & floating(at.size)
    }

    fn mmio_write(&mut self, at: Mmio, v: u32, core: &mut Core) {
        if at.size == 4 && at.off & 3 == 0 {
            self.with_link(core, |l, now, dma| l.write(at.off as usize, v, now, dma));
        }
    }

    fn intx(&self) -> bool {
        self.link.irq()
    }

    fn ticks(&self) -> bool {
        true
    }

    fn tick(&mut self, _now: u64, core: &mut Core) {
        self.with_link(core, |l, now, dma| l.catch_up(now, dma));
    }

    fn next_event_ns(&self, now: u64, _core: &Core) -> Option<u64> {
        self.link.next_event_ns().map(|t| t.saturating_sub(now))
    }

    fn reset(&mut self, core: &mut Core) {
        self.with_link(core, |l, _, _| l.reset());
    }

    fn schema(&self) -> u64 {
        Link::SCHEMA
    }

    fn save(&mut self, w: &mut Writer) {
        w.put(&self.link);
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        r.get(&mut self.link)
    }

    fn loaded(&mut self, core: &mut Core) {
        self.with_link(core, |_, _, _| ());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SELF_IDS: u32 = 0x800;
    const QUEUE: u32 = 0x1000;
    const RECEIVED: u32 = 0x2000;
    const RESET_DONE: u64 = 2 * BUS_RESET_NS;
    const SET: usize = 0;
    const CLEAR: usize = 4;
    const SEND: usize = 0x180;
    const RECEIVE: usize = 0x1c0;

    struct Ram(Vec<u8>);

    impl DmaMemory for Ram {
        fn read_phys(&mut self, at: u64, buf: &mut [u8]) {
            buf.copy_from_slice(&self.0[at as usize..][..buf.len()]);
        }

        fn write_phys(&mut self, at: u64, buf: &[u8]) {
            self.0[at as usize..][..buf.len()].copy_from_slice(buf);
        }
    }

    struct Rig {
        link: Link,
        ram: Ram,
        now: u64,
    }

    impl Rig {
        fn w(&mut self, at: usize, v: u32) {
            self.link.write(at, v, self.now, &mut self.ram);
        }

        fn r(&mut self, at: usize) -> u32 {
            self.link.read(at, self.now, &mut self.ram)
        }

        fn phy(&mut self, at: u32) -> u32 {
            self.w(reg::PHY_CONTROL, at << 8 | 1 << 15);
            self.r(reg::PHY_CONTROL) >> 16 & 0xff
        }

        fn reset_bus(&mut self) {
            self.w(reg::PHY_CONTROL, 1 << 8 | 1 << 14 | 0x7f);
        }

        /// A controller as a driver leaves it, after its first bus reset.
        fn running() -> Rig {
            let mut r = Rig { link: Link::new(), ram: Ram(vec![0; 0x4000]), now: 0 };
            r.w(reg::HC_CONTROL + SET, control::LINK_POWER);
            r.w(reg::SELF_ID_BUFFER, SELF_IDS);
            r.w(reg::LINK_CONTROL + SET, link::RECEIVE_SELF_ID | link::CYCLE_TIMER_ENABLE);
            r.w(reg::HC_CONTROL + SET, control::LINK_ENABLE);
            r.reset_bus();
            r.now += RESET_DONE;
            r.r(reg::NODE_ID);
            r.w(reg::INT_EVENT + CLEAR, u32::MAX);
            r
        }

        fn put(&mut self, at: u32, words: &[u32]) {
            write_words(&mut self.ram, at, words);
        }

        /// Queues a packet as Linux does: an immediate descriptor that is the last one.
        fn queue(&mut self, at: u32, header: [u32; 4]) {
            let flags = (descriptor::LAST | descriptor::IMMEDIATE | descriptor::INTERRUPT) as u32 | 0b11 << 2;
            self.put(at, &[flags << 16 | 16, 0, 0, 0]);
            self.put(at + 16, &header);
        }

        fn word(&mut self, at: u32) -> u32 {
            read_words::<1>(&mut self.ram, at)[0]
        }
    }

    const READ_REQUEST_TO_NODE_5: [u32; 4] = [2 << 16 | 4 << 4, 0xffc5_ffff, 0xf000_0400, 0];

    #[test]
    fn a_bus_reset_finds_only_the_machine_itself() {
        let mut r = Rig::running();
        r.w(reg::INT_MASK + SET, event::MASTER_ENABLE | event::SELF_ID_COMPLETE);
        r.reset_bus();
        assert_eq!(r.r(reg::NODE_ID) & node::ID_VALID, 0);
        assert!(!r.link.irq());
        assert_eq!(r.link.next_event_ns(), Some(r.now + BUS_RESET_NS));
        r.now += RESET_DONE;
        assert_eq!(r.r(reg::NODE_ID), node::ID_VALID | node::ROOT | node::CABLE_POWER | node::BUS_NUMBER);
        assert!(r.link.irq());
        let count = r.r(reg::SELF_ID_COUNT);
        assert_eq!(count & 0xffff, 12);
        assert_eq!(r.word(SELF_IDS), count & 0xff_0000);
        let id = r.word(SELF_IDS + 4);
        assert_eq!(r.word(SELF_IDS + 8), !id);
        assert_eq!(id >> 24, 0x80, "a self-ID packet of node 0");
        assert_eq!(id & 0xfc, 0b01_01_01 << 2, "three ports with nothing connected");
    }

    #[test]
    fn nobody_acknowledges_a_request() {
        let mut r = Rig::running();
        r.queue(QUEUE, READ_REQUEST_TO_NODE_5);
        r.w(SEND + context::COMMAND, QUEUE | 2);
        r.w(SEND + SET, context::RUN);
        assert_eq!(r.word(QUEUE + 12) >> 16 & 0x1f, context::MISSING_ACK);
        assert_ne!(r.r(reg::INT_EVENT) & event::REQUEST_SENT, 0);
        assert_eq!(r.r(SEND) & context::ACTIVE, 0);
    }

    #[test]
    fn a_wake_continues_at_the_branch_the_driver_added() {
        let mut r = Rig::running();
        r.queue(QUEUE, READ_REQUEST_TO_NODE_5);
        r.w(SEND + context::COMMAND, QUEUE | 2);
        r.w(SEND + SET, context::RUN);
        let phy_configuration = 7 << 16 | 1 << 22;
        r.queue(QUEUE + 0x40, [0xe << 4, phy_configuration, !phy_configuration, 0]);
        r.put(QUEUE + 8, &[(QUEUE + 0x40) | 2]);
        r.w(SEND + SET, context::WAKE);
        assert_eq!(r.word(QUEUE + 0x40 + 12) >> 16 & 0x1f, context::ACK_COMPLETE);
        assert_eq!(r.phy(1) & 0x3f, 7, "the PHY takes the gap count from the packet");
    }

    #[test]
    fn nothing_is_sent_until_the_driver_has_seen_the_bus_reset() {
        let mut r = Rig::running();
        r.reset_bus();
        r.now += RESET_DONE;
        r.queue(QUEUE, READ_REQUEST_TO_NODE_5);
        r.w(SEND + context::COMMAND, QUEUE | 2);
        r.w(SEND + SET, context::RUN);
        assert_eq!(r.word(QUEUE + 12), 0);
        r.w(reg::INT_EVENT + CLEAR, event::BUS_RESET);
        assert_ne!(r.word(QUEUE + 12), 0);
    }

    #[test]
    fn a_block_without_a_last_descriptor_kills_its_context() {
        let mut r = Rig::running();
        r.put(QUEUE, &[(descriptor::IMMEDIATE as u32) << 16 | 16, 0, 0, 0]);
        r.w(SEND + context::COMMAND, QUEUE | 2);
        r.w(SEND + SET, context::RUN);
        assert_ne!(r.r(SEND) & context::DEAD, 0);
        r.w(SEND + CLEAR, context::RUN);
        assert_eq!(r.r(SEND) & context::DEAD, 0);
    }

    #[test]
    fn a_bus_reset_shows_up_among_the_received_requests() {
        let mut r = Rig::running();
        r.put(QUEUE, &[0x2000 << 16 | 8, RECEIVED, (QUEUE + 0x20) | 1, 8]);
        r.put(QUEUE + 0x20, &[0x2000 << 16 | 64, RECEIVED + 0x100, 0, 64]);
        r.w(RECEIVE + context::COMMAND, QUEUE | 1);
        r.w(RECEIVE + SET, context::RUN);
        r.reset_bus();
        r.now += RESET_DONE;
        let generation = r.r(reg::SELF_ID_COUNT) & 0xff_0000;
        assert_eq!(r.word(RECEIVED), 0xe << 4);
        assert_eq!(r.word(RECEIVED + 0x100), generation);
        assert_eq!(r.word(RECEIVED + 0x104) >> 16 & 0x1f, context::BUS_RESET);
        assert_eq!((r.word(QUEUE + 12) & 0xffff, r.word(QUEUE + 0x2c) & 0xffff), (0, 56));
    }

    #[test]
    fn a_lock_swaps_a_csr_only_if_it_has_the_expected_value() {
        const BANDWIDTH_AVAILABLE: u32 = 1;
        let mut r = Rig::running();
        for (expected, new, left) in [(1, 2, BANDWIDTH), (BANDWIDTH, 1000, 1000)] {
            r.w(reg::CSR_DATA, new);
            r.w(reg::CSR_COMPARE, expected);
            r.w(reg::CSR_CONTROL, BANDWIDTH_AVAILABLE);
            assert_eq!(r.r(reg::CSR_CONTROL) >> 31, 1);
            assert_eq!(r.r(reg::CSR_DATA), BANDWIDTH, "the old value");
            assert_eq!(r.link.csrs[1], left);
        }
    }

    #[test]
    fn the_cycle_timer_counts_seconds_cycles_and_ticks() {
        let mut r = Rig::running();
        r.w(reg::CYCLE_TIMER, 63 << 25 | 7999 << 12);
        r.w(reg::INT_EVENT + CLEAR, u32::MAX);
        r.w(reg::INT_MASK + SET, event::MASTER_ENABLE | event::CYCLE_64_SECONDS);
        assert_eq!(r.link.next_event_ns(), Some(r.now + CYCLE_NS));
        r.now += CYCLE_NS + CYCLE_NS / 2;
        assert_eq!(r.r(reg::CYCLE_TIMER), 64 << 25 | 1536);
        assert!(r.link.irq());
    }

    #[test]
    fn a_soft_reset_turns_the_link_off() {
        let mut r = Rig::running();
        r.w(reg::HC_CONTROL + CLEAR, control::LINK_ENABLE);
        assert_ne!(r.r(reg::HC_CONTROL) & control::LINK_ENABLE, 0);
        r.w(reg::HC_CONTROL + SET, control::SOFT_RESET);
        assert_eq!(r.r(reg::HC_CONTROL), control::PROGRAM_PHY_ENABLE);
    }
}
