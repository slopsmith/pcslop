//! OHCI host controller (Open Host Controller Interface for USB, release
//! 1.0a). Isochronous endpoints are skipped, as no device here has one.

use crate::{DmaMemory, Pid, Reply, UsbDevice};

/// The most root ports a controller can have here.
pub const PORTS: usize = 8;
/// Bytes of memory-mapped registers.
pub const REGS_LEN: u32 = 0x1000;

const FRAME_NS: u64 = 1_000_000;
/// After a long stall, frames older than this are skipped instead of replayed.
const MAX_FRAMES_BEHIND: u64 = 128;
const MAX_FRAMES_PER_RUN: u64 = 16;
/// Full-speed bandwidth per frame, in bytes.
const FRAME_BANDWIDTH: usize = 1280;
/// How many endpoints one frame looks at, in case the guest links them in a circle.
const MAX_ENDPOINTS: usize = 256;

mod reg {
    pub const REVISION: u32 = 0x00;
    pub const CONTROL: u32 = 0x04;
    pub const COMMAND: u32 = 0x08;
    pub const INT_STATUS: u32 = 0x0c;
    pub const INT_ENABLE: u32 = 0x10;
    pub const INT_DISABLE: u32 = 0x14;
    pub const HCCA: u32 = 0x18;
    pub const PERIOD_CURRENT: u32 = 0x1c;
    pub const CONTROL_HEAD: u32 = 0x20;
    pub const CONTROL_CURRENT: u32 = 0x24;
    pub const BULK_HEAD: u32 = 0x28;
    pub const BULK_CURRENT: u32 = 0x2c;
    pub const DONE_HEAD: u32 = 0x30;
    pub const FRAME_INTERVAL: u32 = 0x34;
    pub const FRAME_REMAINING: u32 = 0x38;
    pub const FRAME_NUMBER: u32 = 0x3c;
    pub const PERIODIC_START: u32 = 0x40;
    pub const LOW_SPEED: u32 = 0x44;
    pub const HUB_A: u32 = 0x48;
    pub const HUB_B: u32 = 0x4c;
    pub const HUB_STATUS: u32 = 0x50;
    pub const PORTS: u32 = 0x54;
}

mod control {
    pub const PERIODIC: u32 = 1 << 2;
    pub const CONTROL: u32 = 1 << 4;
    pub const BULK: u32 = 1 << 5;
    pub const STATE: u32 = 3 << 6;
    pub const RESET: u32 = 0 << 6;
    pub const RESUME: u32 = 1 << 6;
    pub const OPERATIONAL: u32 = 2 << 6;
    pub const SUSPEND: u32 = 3 << 6;
    pub const INTERRUPT_ROUTING: u32 = 1 << 8;
    pub const WRITABLE: u32 = 0x7ff;
}

mod command {
    pub const RESET: u32 = 1 << 0;
    pub const CONTROL_FILLED: u32 = 1 << 1;
    pub const BULK_FILLED: u32 = 1 << 2;
    pub const OWNERSHIP_CHANGE: u32 = 1 << 3;
}

mod int {
    pub const DONE: u32 = 1 << 1;
    pub const START_OF_FRAME: u32 = 1 << 2;
    pub const RESUME: u32 = 1 << 3;
    pub const FRAME_OVERFLOW: u32 = 1 << 5;
    pub const HUB: u32 = 1 << 6;
    pub const OWNERSHIP: u32 = 1 << 30;
    pub const MASTER: u32 = 1 << 31;
    pub const ALL: u32 = 0x7f | OWNERSHIP;
}

mod port {
    pub const CONNECTED: u32 = 1 << 0;
    pub const ENABLED: u32 = 1 << 1;
    pub const SUSPENDED: u32 = 1 << 2;
    pub const RESET: u32 = 1 << 4;
    pub const POWER: u32 = 1 << 8;
    pub const LOW_SPEED: u32 = 1 << 9;
    pub const CONNECT_CHANGE: u32 = 1 << 16;
    pub const SUSPEND_CHANGE: u32 = 1 << 18;
    pub const RESET_CHANGE: u32 = 1 << 20;
    pub const CHANGES: u32 = 0x1f << 16;
    /// What writes to the status bits do instead: clear enable, and clear suspend.
    pub const DISABLE: u32 = 1 << 0;
    pub const RESUME: u32 = 1 << 3;
}

/// HcRhDescriptorA without the number of ports, which are always powered and don't report overcurrent.
const HUB_A: u32 = 0x0100_1200;
const FRAME_BITS: u32 = 12_000;
const FRAME_INTERVAL: u32 = FRAME_BITS - 1;
const LOW_SPEED: u32 = 0x628;

/// Offsets in the host controller communications area.
const HCCA_FRAME: u32 = 0x80;
const HCCA_DONE: u32 = 0x84;

const POINTER: u32 = !0xf;
const HALTED: u32 = 1 << 0;
const CARRY: u32 = 1 << 1;

/// Completion codes.
mod code {
    pub const NO_ERROR: u32 = 0;
    pub const STALL: u32 = 4;
    pub const NOT_RESPONDING: u32 = 5;
    pub const DATA_OVERRUN: u32 = 8;
    pub const DATA_UNDERRUN: u32 = 9;
}

/// The delay of a transfer that asks for no interrupt.
const NO_INTERRUPT: u32 = 7;

struct Endpoint {
    addr: u32,
    flags: u32,
    tail: u32,
    head: u32,
    next: u32,
}

impl Endpoint {
    fn read(mem: &mut dyn DmaMemory, addr: u32) -> Endpoint {
        let [flags, tail, head, next] = read_words(mem, addr);
        Endpoint { addr, flags, tail, head, next }
    }

    fn skipped(&self) -> bool {
        const SKIP: u32 = 1 << 14;
        const ISOCHRONOUS: u32 = 1 << 15;
        self.flags & (SKIP | ISOCHRONOUS) != 0 || self.head & HALTED != 0
    }

    fn empty(&self) -> bool {
        (self.head ^ self.tail) & POINTER == 0
    }

    fn max_packet(&self) -> usize {
        (self.flags >> 16 & 0x7ff) as usize
    }
}

struct Transfer {
    flags: u32,
    buffer: u32,
    next: u32,
    end: u32,
}

impl Transfer {
    const TOGGLE: u32 = 1 << 24;
    const OWN_TOGGLE: u32 = 1 << 25;
    const SHORT_OK: u32 = 1 << 18;

    fn read(mem: &mut dyn DmaMemory, addr: u32) -> Transfer {
        let [flags, buffer, next, end] = read_words(mem, addr);
        Transfer { flags, buffer, next, end }
    }

    fn write(&self, mem: &mut dyn DmaMemory, addr: u32) {
        for (i, w) in [self.flags, self.buffer, self.next, self.end].into_iter().enumerate() {
            mem.write_phys(addr + 4 * i as u32, &w.to_le_bytes());
        }
    }

    /// Bytes left in the buffer, which may be on two pages that are not neighbours.
    fn left(&self) -> usize {
        match self.buffer {
            0 => 0,
            b if (b ^ self.end) & !0xfff == 0 => (self.end + 1).saturating_sub(b) as usize,
            b => (0x1000 - (b & 0xfff) + (self.end & 0xfff) + 1) as usize,
        }
    }

    /// The address `n` bytes into the buffer.
    fn at(&self, n: usize) -> u32 {
        let first = (0x1000 - (self.buffer & 0xfff)) as usize;
        if n < first || (self.buffer ^ self.end) & !0xfff == 0 { self.buffer + n as u32 } else { (self.end & !0xfff) + (n - first) as u32 }
    }

    /// The next `len` bytes of the buffer, by page: where each piece is, and its place in the packet.
    fn pieces(&self, len: usize) -> [(u32, std::ops::Range<usize>); 2] {
        let first = ((0x1000 - (self.buffer & 0xfff)) as usize).min(len);
        [(self.buffer, 0..first), (self.at(first), first..len)]
    }

    fn finish(&mut self, code: u32) {
        self.flags = self.flags & 0x0fff_ffff | code << 28;
    }

    fn delay(&self) -> u32 {
        self.flags >> 21 & 7
    }
}

/// What became of the transfer at the head of an endpoint's queue.
#[derive(PartialEq, Eq)]
enum Step {
    /// One packet went over the bus.
    Moved(usize),
    /// The endpoint has nothing more to do in this frame.
    Wait,
}

#[derive(snapshot::Snap)]
struct Port {
    status: u32,
    #[snap(skip)]
    dev: Option<Box<dyn UsbDevice>>,
}

#[derive(snapshot::Snap)]
pub struct Ohci {
    control: u32,
    command: u32,
    status: u32,
    enable: u32,
    hcca: u32,
    control_head: u32,
    control_current: u32,
    bulk_head: u32,
    bulk_current: u32,
    done_head: u32,
    /// Frames until the done queue goes to the guest, or `NO_INTERRUPT`.
    done_delay: u32,
    frame_interval: u32,
    periodic_start: u32,
    low_speed: u32,
    frame_number: u16,
    ports: [Port; PORTS],
    #[snap(skip)]
    port_count: usize,
    /// Host time at which the next frame is due, while the controller is operational.
    next_frame: Option<u64>,
    /// Frames run since power-on.
    frames: u64,
}

impl Default for Ohci {
    fn default() -> Self {
        Self::new()
    }
}

impl Ohci {
    pub fn new() -> Ohci {
        Ohci::with_ports(PORTS)
    }

    pub fn with_ports(port_count: usize) -> Ohci {
        Ohci {
            port_count,
            control: 0,
            command: 0,
            status: 0,
            enable: 0,
            hcca: 0,
            control_head: 0,
            control_current: 0,
            bulk_head: 0,
            bulk_current: 0,
            done_head: 0,
            done_delay: NO_INTERRUPT,
            frame_interval: FRAME_INTERVAL,
            periodic_start: 0,
            low_speed: LOW_SPEED,
            frame_number: 0,
            ports: std::array::from_fn(|_| Port { status: port::POWER, dev: None }),
            next_frame: None,
            frames: 0,
        }
    }

    /// Plugs `dev` into root port `port` (0-based).
    pub fn attach(&mut self, port: usize, dev: Box<dyn UsbDevice>) {
        let p = &mut self.ports[port];
        p.status |= port::CONNECTED | port::CONNECT_CHANGE | if dev.low_speed() { port::LOW_SPEED } else { 0 };
        p.dev = Some(dev);
    }

    /// `attach` while the machine runs.
    pub fn plug(&mut self, port: usize, dev: Box<dyn UsbDevice>) {
        self.attach(port, dev);
        self.note_hub_changes();
    }

    pub fn unplug(&mut self, port: usize) {
        let p = &mut self.ports[port];
        if p.dev.take().is_some() {
            p.status = p.status & port::CHANGES | port::POWER | port::CONNECT_CHANGE;
            self.note_hub_changes();
        }
    }

    /// The first port with nothing plugged in.
    pub fn free_port(&self) -> Option<usize> {
        self.ports[..self.port_count].iter().position(|p| p.dev.is_none())
    }

    pub fn device<T: UsbDevice>(&self, port: usize) -> Option<&T> {
        let dev: &dyn std::any::Any = self.ports[port].dev.as_deref()?;
        dev.downcast_ref()
    }

    pub fn device_mut<T: UsbDevice>(&mut self, port: usize) -> Option<&mut T> {
        let dev: &mut dyn std::any::Any = self.ports[port].dev.as_deref_mut()?;
        dev.downcast_mut()
    }

    /// Whether the host is running the schedule.
    pub fn running(&self) -> bool {
        self.control & control::STATE == control::OPERATIONAL
    }

    /// Hardware reset.
    pub fn reset(&mut self) {
        let ports = std::mem::replace(&mut self.ports, Ohci::new().ports);
        *self = Ohci { frames: self.frames, ..Ohci::with_ports(self.port_count) };
        for (n, p) in ports.into_iter().enumerate() {
            if let Some(mut d) = p.dev {
                d.reset();
                self.attach(n, d);
            }
        }
    }

    /// The reset that software asks for, which leaves the root hub alone.
    fn soft_reset(&mut self) {
        let ports = std::mem::replace(&mut self.ports, Ohci::new().ports);
        *self = Ohci { frames: self.frames, ports, control: self.control & control::INTERRUPT_ROUTING | control::SUSPEND, ..Ohci::with_ports(self.port_count) };
    }

    fn raised(&self) -> bool {
        self.enable & int::MASTER != 0 && self.status & self.enable & int::ALL != 0
    }

    /// Level of the controller's interrupt line.
    pub fn irq(&self) -> bool {
        self.raised() && self.control & control::INTERRUPT_ROUTING == 0
    }

    /// The controller asks for an SMI in place of its interrupt.
    pub fn smi(&self) -> bool {
        let owner_changes = self.enable & self.status & int::OWNERSHIP != 0;
        owner_changes || (self.raised() && self.control & control::INTERRUPT_ROUTING != 0)
    }

    /// Host time of the next frame, if the schedule is running.
    pub fn next_frame_ns(&self) -> Option<u64> {
        self.next_frame
    }

    pub fn read(&self, off: u32, now: u64) -> u32 {
        match off {
            reg::REVISION => 0x10,
            reg::CONTROL => self.control,
            reg::COMMAND => self.command,
            reg::INT_STATUS => self.status,
            reg::INT_ENABLE | reg::INT_DISABLE => self.enable,
            reg::HCCA => self.hcca,
            reg::PERIOD_CURRENT => 0,
            reg::CONTROL_HEAD => self.control_head,
            reg::CONTROL_CURRENT => self.control_current,
            reg::BULK_HEAD => self.bulk_head,
            reg::BULK_CURRENT => self.bulk_current,
            reg::DONE_HEAD => self.done_head,
            reg::FRAME_INTERVAL => self.frame_interval,
            reg::FRAME_REMAINING => {
                let left = self.next_frame.map_or(0, |t| t.saturating_sub(now).min(FRAME_NS));
                (left * FRAME_INTERVAL as u64 / FRAME_NS) as u32 | self.frame_interval & 1 << 31
            }
            reg::FRAME_NUMBER => self.frame_number as u32,
            reg::PERIODIC_START => self.periodic_start,
            reg::LOW_SPEED => self.low_speed,
            reg::HUB_A => HUB_A | self.port_count as u32,
            reg::HUB_B | reg::HUB_STATUS => 0,
            _ => self.port(off).map_or(0, |n| self.ports[n].status),
        }
    }

    fn port(&self, off: u32) -> Option<usize> {
        off.checked_sub(reg::PORTS).map(|o| o as usize / 4).filter(|&n| n < self.port_count)
    }

    pub fn write(&mut self, off: u32, v: u32, now: u64) {
        match off {
            reg::CONTROL => self.write_control(v & control::WRITABLE, now),
            reg::COMMAND => {
                if v & command::RESET != 0 {
                    return self.soft_reset();
                }
                self.command |= v & (command::CONTROL_FILLED | command::BULK_FILLED);
                if v & command::OWNERSHIP_CHANGE != 0 {
                    self.status |= int::OWNERSHIP;
                }
            }
            reg::INT_STATUS => self.status &= !v,
            reg::INT_ENABLE => self.enable |= v & (int::ALL | int::MASTER),
            reg::INT_DISABLE => self.enable &= !v,
            reg::HCCA => self.hcca = v & !0xff,
            reg::CONTROL_HEAD => self.control_head = v & POINTER,
            reg::CONTROL_CURRENT => self.control_current = v & POINTER,
            reg::BULK_HEAD => self.bulk_head = v & POINTER,
            reg::BULK_CURRENT => self.bulk_current = v & POINTER,
            reg::FRAME_INTERVAL => self.frame_interval = v & 0xffff_3fff,
            reg::PERIODIC_START => self.periodic_start = v & 0x3fff,
            reg::LOW_SPEED => self.low_speed = v & 0xfff,
            _ => {
                if let Some(n) = self.port(off) {
                    self.write_port(n, v);
                }
            }
        }
    }

    fn write_control(&mut self, v: u32, now: u64) {
        let old = self.control & control::STATE;
        self.control = v;
        match v & control::STATE {
            new if new == old => {}
            control::OPERATIONAL => self.next_frame = Some(now + FRAME_NS),
            new => {
                self.next_frame = None;
                if new == control::RESET {
                    for p in &mut self.ports {
                        p.status &= !(port::ENABLED | port::SUSPENDED);
                        if let Some(d) = &mut p.dev {
                            d.reset();
                        }
                    }
                }
            }
        }
    }

    fn write_port(&mut self, n: usize, v: u32) {
        let p = &mut self.ports[n];
        p.status &= !(v & port::CHANGES);
        if v & port::DISABLE != 0 {
            p.status &= !port::ENABLED;
        }
        let connected = p.status & port::CONNECTED != 0;
        if v & (port::ENABLED | port::SUSPENDED | port::RESET) != 0 && !connected {
            p.status |= port::CONNECT_CHANGE;
        } else {
            p.status |= v & (port::ENABLED | port::SUSPENDED);
        }
        if v & port::RESUME != 0 && p.status & port::SUSPENDED != 0 {
            p.status = p.status & !port::SUSPENDED | port::SUSPEND_CHANGE;
        }
        if let Some(d) = p.dev.as_mut().filter(|_| v & port::RESET != 0) {
            d.reset();
            p.status = p.status & !port::SUSPENDED | port::ENABLED | port::RESET_CHANGE;
        }
        self.note_hub_changes();
    }

    fn note_hub_changes(&mut self) {
        if self.ports.iter().any(|p| p.status & port::CHANGES != 0) {
            self.status |= int::HUB;
        }
    }

    fn take_wakeups(&mut self) {
        let mut woke = false;
        for p in &mut self.ports {
            let wants = p.dev.as_mut().is_some_and(|d| d.take_wakeup());
            if wants && p.status & port::SUSPENDED != 0 {
                p.status = p.status & !port::SUSPENDED | port::SUSPEND_CHANGE;
                woke = true;
            }
            woke |= wants && self.control & control::STATE == control::SUSPEND;
        }
        if woke {
            self.note_hub_changes();
            if self.control & control::STATE == control::SUSPEND {
                self.control = self.control & !control::STATE | control::RESUME;
                self.status |= int::RESUME;
            }
        }
    }

    /// Runs every frame that is due by host time `now`.
    pub fn run(&mut self, now: u64, mem: &mut dyn DmaMemory) {
        self.take_wakeups();
        let Some(mut due) = self.next_frame else { return };
        if now < due {
            return;
        }
        let mut frames = (now - due) / FRAME_NS + 1;
        if frames > MAX_FRAMES_BEHIND {
            let skipped = frames - MAX_FRAMES_BEHIND;
            due += skipped * FRAME_NS;
            self.frame_number = self.frame_number.wrapping_add(skipped as u16);
            frames = MAX_FRAMES_BEHIND;
        }
        for _ in 0..frames.min(MAX_FRAMES_PER_RUN) {
            self.frames += 1;
            for d in self.ports.iter_mut().filter_map(|p| p.dev.as_mut()) {
                d.start_frame(self.frames);
            }
            self.process_frame(mem);
            due += FRAME_NS;
            self.next_frame = Some(due);
        }
    }

    fn process_frame(&mut self, mem: &mut dyn DmaMemory) {
        let old = self.frame_number;
        self.frame_number = old.wrapping_add(1);
        mem.write_phys(self.hcca + HCCA_FRAME, &(self.frame_number as u32).to_le_bytes());
        if (old ^ self.frame_number) & 0x8000 != 0 {
            self.status |= int::FRAME_OVERFLOW;
        }
        let mut left = FRAME_BANDWIDTH;
        if self.control & control::PERIODIC != 0 {
            let head = read_words::<1>(mem, self.hcca + 4 * (self.frame_number as u32 & 31))[0] & POINTER;
            self.serve_list(head, &mut left, mem);
        }
        if self.control & control::CONTROL != 0 && self.command & command::CONTROL_FILLED != 0 && !self.serve_list(self.control_head, &mut left, mem) {
            self.command &= !command::CONTROL_FILLED;
        }
        if self.control & control::BULK != 0 && self.command & command::BULK_FILLED != 0 && !self.serve_list(self.bulk_head, &mut left, mem) {
            self.command &= !command::BULK_FILLED;
        }
        self.hand_over_done(mem);
        self.status |= int::START_OF_FRAME;
    }

    /// Gives the guest the queue of finished transfers once it took the last one.
    fn hand_over_done(&mut self, mem: &mut dyn DmaMemory) {
        if self.done_delay == 0 && self.done_head != 0 && self.status & int::DONE == 0 {
            let others = self.status & self.enable & int::ALL != 0;
            mem.write_phys(self.hcca + HCCA_DONE, &(self.done_head | others as u32).to_le_bytes());
            self.done_head = 0;
            self.done_delay = NO_INTERRUPT;
            self.status |= int::DONE;
        } else if (1..NO_INTERRUPT).contains(&self.done_delay) {
            self.done_delay -= 1;
        }
    }

    /// Serves the endpoints from `head` on. Returns whether any of them had something to do.
    fn serve_list(&mut self, head: u32, left: &mut usize, mem: &mut dyn DmaMemory) -> bool {
        let mut addr = head;
        let mut active = false;
        for _ in 0..MAX_ENDPOINTS {
            if addr == 0 {
                break;
            }
            let mut e = Endpoint::read(mem, addr);
            while !e.skipped() && !e.empty() {
                active = true;
                if *left == 0 {
                    return true;
                }
                match self.serve_endpoint(&mut e, mem) {
                    Step::Moved(n) => *left = left.saturating_sub(n.max(8)),
                    Step::Wait => break,
                }
            }
            addr = e.next & POINTER;
        }
        active
    }

    fn find_device(&mut self, addr: u8) -> Option<&mut dyn UsbDevice> {
        let ports = self.ports.iter_mut().filter(|p| p.status & (port::ENABLED | port::SUSPENDED) == port::ENABLED);
        ports.filter_map(|p| p.dev.as_deref_mut()).find_map(|d| crate::at_address(d, addr))
    }

    /// Runs one packet of the first transfer in the endpoint's queue.
    fn serve_endpoint(&mut self, e: &mut Endpoint, mem: &mut dyn DmaMemory) -> Step {
        let at = e.head & POINTER;
        let mut t = Transfer::read(mem, at);
        let pid = match e.flags >> 11 & 3 {
            1 => Pid::Out,
            2 => Pid::In,
            _ => match t.flags >> 19 & 3 {
                0 => Pid::Setup,
                1 => Pid::Out,
                _ => Pid::In,
            },
        };
        let left = t.left();
        let len = left.min(e.max_packet());
        let mut buf = [0u8; 0x800];
        let buf = &mut buf[..len];
        let pieces = t.pieces(len);
        if pid != Pid::In {
            pieces.iter().for_each(|(addr, r)| mem.read_phys(*addr, &mut buf[r.clone()]));
        }
        let reply = self.find_device(e.flags as u8 & 0x7f).map(|d| d.transact(pid, (e.flags >> 7) as u8 & 0xf, buf));
        let moved = match reply {
            Some(Reply::Nak) => return Step::Wait,
            Some(Reply::Stall) => Err(code::STALL),
            None => Err(code::NOT_RESPONDING),
            Some(Reply::Ack(n)) if pid == Pid::In && n > len => Err(code::DATA_OVERRUN),
            Some(Reply::Ack(n)) => Ok(if pid == Pid::In { n } else { len }),
        };
        let n = match moved {
            Ok(n) => n,
            Err(code) => {
                self.retire(e, &mut t, code, mem);
                return Step::Moved(0);
            }
        };
        if pid == Pid::In {
            pieces.iter().for_each(|(addr, r)| mem.write_phys(*addr, &buf[r.start.min(n)..r.end.min(n)]));
        }
        let toggle = if t.flags & Transfer::OWN_TOGGLE != 0 { t.flags & Transfer::TOGGLE != 0 } else { e.head & CARRY != 0 };
        t.flags = t.flags & !Transfer::TOGGLE | Transfer::OWN_TOGGLE | if toggle { 0 } else { Transfer::TOGGLE };
        e.head = e.head & !CARRY | if toggle { 0 } else { CARRY };
        t.buffer = if n == left { 0 } else { t.at(n) };
        if n == len && n < left {
            t.write(mem, at);
            mem.write_phys(e.addr + 8, &e.head.to_le_bytes());
        } else {
            let short = n < left && t.flags & Transfer::SHORT_OK == 0;
            self.retire(e, &mut t, if short { code::DATA_UNDERRUN } else { code::NO_ERROR }, mem);
        }
        Step::Moved(n)
    }

    /// Moves the endpoint's first transfer to the done queue. An error halts the endpoint.
    fn retire(&mut self, e: &mut Endpoint, t: &mut Transfer, code: u32, mem: &mut dyn DmaMemory) {
        let at = e.head & POINTER;
        t.finish(code);
        e.head = t.next & POINTER | e.head & CARRY | if code == code::NO_ERROR { 0 } else { HALTED };
        t.next = self.done_head;
        self.done_head = at;
        self.done_delay = self.done_delay.min(if code == code::NO_ERROR { t.delay() } else { 0 });
        t.write(mem, at);
        mem.write_phys(e.addr + 8, &e.head.to_le_bytes());
    }
}

fn read_words<const N: usize>(mem: &mut dyn DmaMemory, addr: u32) -> [u32; N] {
    std::array::from_fn(|i| {
        let mut b = [0; 4];
        mem.read_phys(addr + 4 * i as u32, &mut b);
        u32::from_le_bytes(b)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Tablet;

    struct FakeRam(Vec<u8>);

    impl DmaMemory for FakeRam {
        fn read_phys(&mut self, addr: u32, buf: &mut [u8]) {
            let a = addr as usize;
            buf.copy_from_slice(&self.0[a..a + buf.len()]);
        }

        fn write_phys(&mut self, addr: u32, buf: &[u8]) {
            let a = addr as usize;
            self.0[a..a + buf.len()].copy_from_slice(buf);
        }
    }

    impl FakeRam {
        fn put(&mut self, addr: u32, words: &[u32]) {
            for (i, w) in words.iter().enumerate() {
                self.write_phys(addr + 4 * i as u32, &w.to_le_bytes());
            }
        }

        fn word(&mut self, addr: u32) -> u32 {
            read_words::<1>(self, addr)[0]
        }
    }

    const HCCA: u32 = 0x1000;
    const ED: u32 = 0x2000;
    const SETUP: u32 = 0x2100;
    const DATA: u32 = 0x2110;
    const STATUS: u32 = 0x2120;
    const TAIL: u32 = 0x2130;
    const SETUP_BUF: u32 = 0x3000;
    /// The data stage starts 4 bytes before the end of a page and goes on in another one.
    const DATA_BUF: u32 = 0x4ffc;
    const DATA_END: u32 = 0x700d;

    /// GET_DESCRIPTOR(DEVICE) in packets of 8 bytes, to a tablet on port 0.
    fn setup() -> (Ohci, FakeRam) {
        let mut ram = FakeRam(vec![0; 0x10000]);
        ram.put(ED, &[8 << 16, TAIL, SETUP, 0]);
        ram.put(SETUP, &[2 << 24 | 7 << 21, SETUP_BUF, DATA, SETUP_BUF + 7]);
        ram.put(DATA, &[3 << 24 | 7 << 21 | 2 << 19, DATA_BUF, STATUS, DATA_END]);
        ram.put(STATUS, &[3 << 24 | 1 << 19, 0, TAIL, 0]);
        ram.put(SETUP_BUF, &[0x0100_0680, 0x0012_0000]);
        let mut o = Ohci::new();
        o.attach(0, Box::new(Tablet::new()));
        o.write(reg::PORTS, port::RESET, 0);
        o.write(reg::HCCA, HCCA, 0);
        o.write(reg::CONTROL_HEAD, ED, 0);
        o.write(reg::INT_ENABLE, int::MASTER | int::DONE, 0);
        o.write(reg::COMMAND, command::CONTROL_FILLED, 0);
        o.write(reg::CONTROL, control::OPERATIONAL | control::CONTROL, 0);
        (o, ram)
    }

    #[test]
    fn a_control_transfer_ends_on_the_done_queue() {
        let (mut o, mut ram) = setup();
        o.run(FRAME_NS, &mut ram);
        assert_eq!(ram.word(ED + 8) & !CARRY, TAIL);
        assert_eq!([SETUP, DATA, STATUS].map(|t| ram.word(t) >> 28), [code::NO_ERROR; 3]);
        assert_eq!(ram.word(DATA_BUF), 0x0100_0112);
        assert_eq!(ram.word(0x7000) & 0xff, 0, "the device class goes to the second page");
        assert_eq!(ram.word(0x7000) >> 24, 8, "the packet size goes to the second page");
        assert_eq!(ram.word(HCCA + HCCA_DONE), STATUS);
        assert_eq!([STATUS, DATA, SETUP].map(|t| ram.word(t + 8)), [DATA, SETUP, 0]);
        assert_eq!(ram.word(HCCA + HCCA_FRAME), 1);
        assert!(o.irq());
        o.write(reg::INT_STATUS, int::DONE, 0);
        assert!(!o.irq());
    }

    #[test]
    fn a_missing_device_halts_the_endpoint() {
        let (mut o, mut ram) = setup();
        ram.put(ED, &[8 << 16 | 5]);
        o.run(FRAME_NS, &mut ram);
        assert_eq!(ram.word(SETUP) >> 28, code::NOT_RESPONDING);
        assert_eq!(ram.word(ED + 8), DATA | HALTED);
        assert!(o.irq());
    }

    #[test]
    fn firmware_can_take_the_interrupt_as_an_smi() {
        let (mut o, mut ram) = setup();
        o.write(reg::CONTROL, control::OPERATIONAL | control::CONTROL | control::INTERRUPT_ROUTING, 0);
        o.run(FRAME_NS, &mut ram);
        assert_eq!((o.irq(), o.smi()), (false, true));
    }

    #[test]
    fn a_port_reset_enables_the_port_and_tells_the_hub_driver() {
        let mut o = Ohci::new();
        o.write(reg::PORTS + 4, port::RESET, 0);
        assert_eq!(o.read(reg::PORTS + 4, 0), port::POWER | port::CONNECT_CHANGE, "an empty port only reports that it is empty");
        o.attach(0, Box::new(Tablet::new()));
        o.write(reg::PORTS, port::CONNECT_CHANGE | port::RESET, 0);
        assert_eq!(o.read(reg::PORTS, 0), port::POWER | port::CONNECTED | port::ENABLED | port::RESET_CHANGE);
        assert_eq!(o.read(reg::INT_STATUS, 0), int::HUB);
    }

    #[test]
    fn a_device_that_comes_or_goes_while_the_machine_runs_is_news_to_the_hub_driver() {
        let mut o = Ohci::with_ports(4);
        assert_eq!(o.read(reg::HUB_A, 0) & 0xff, 4);
        o.plug(3, Box::new(Tablet::new()));
        o.write(reg::PORTS + 12, port::RESET | port::CONNECT_CHANGE, 0);
        o.write(reg::INT_STATUS, int::HUB, 0);
        o.unplug(3);
        assert_eq!(o.read(reg::INT_STATUS, 0), int::HUB);
        assert_eq!(o.read(reg::PORTS + 12, 0) & !port::RESET_CHANGE, port::POWER | port::CONNECT_CHANGE);
        assert_eq!(o.read(reg::PORTS + 16, 0), 0, "there is no fifth port");
    }

    #[test]
    fn a_transfer_reaches_a_device_behind_a_hub() {
        let (mut o, mut ram) = setup();
        let mut hub = crate::Hub::default();
        hub.attach(0, Box::new(Tablet::new()));
        crate::control::request(&mut hub, 0x00, 5, 9, 0, &mut []).unwrap();
        crate::control::request(&mut hub, 0x23, 3, 4, 1, &mut []).unwrap();
        o.ports[0].dev = Some(Box::new(hub));
        o.run(FRAME_NS, &mut ram);
        assert_eq!(ram.word(DATA_BUF), 0x0100_0112);
        assert_eq!(ram.word(0x7000) & 0xff, 0, "the tablet answered at address 0, not the hub");
    }

    #[test]
    fn a_soft_reset_suspends_the_bus_and_keeps_the_ports() {
        let (mut o, _) = setup();
        o.write(reg::COMMAND, command::RESET, 0);
        assert_eq!(o.read(reg::CONTROL, 0), control::SUSPEND);
        assert_ne!(o.read(reg::PORTS, 0) & port::ENABLED, 0);
        assert_eq!(o.next_frame_ns(), None);
    }
}
