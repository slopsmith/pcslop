//! A USB 2.0 controller (EHCI 1.0), as in the ICH5 (datasheet 252516, chapter
//! 13) and NVIDIA's MCP51. Everything plugged in runs at full or low speed
//! and stays with the companion controllers, so its own ports read as empty and its schedules have
//! nothing to do.

use snapshot::{Reader, Result, Snap, Writer};

use crate::core::Core;
use crate::device::{Claims, Device, Mmio, bytes_le};
use crate::pci::{BarKind, CAP_DEBUG_PORT, CAP_PM, ConfigSpace, INTERRUPT_PIN};
use crate::pci_bus::PciBus;

const BAR_LEN: u32 = 0x400;
/// The operational registers follow the capability registers.
const OPERATIONAL: u32 = 0x20;
const PORTS: usize = 8;
/// CAPLENGTH and HCIVERSION.
const VERSION: u32 = 0x0100_0000 | OPERATIONAL;

/// What the capability registers say.
pub(crate) struct Model {
    /// HCSPARAMS: the ports and how they are spread over the companions.
    structure: u32,
    /// HCCPARAMS.
    abilities: u32,
    /// Offset of the legacy support capability in configuration space.
    legacy: usize,
}

/// 8 ports, 2 on each of 4 companions, debug port 1. 64-bit addresses.
pub(crate) const ICH: Model = Model { structure: 0x0010_4208, abilities: 0x0000_6871, legacy: 0x68 };
/// 8 ports, all on one companion, debug port 1.
pub(crate) const MCP51: Model = Model { structure: 0x0010_1808, abilities: 0x0000_a086, legacy: 0xa0 };

mod op {
    pub const USBCMD: u32 = 0x00;
    pub const USBSTS: u32 = 0x04;
    pub const USBINTR: u32 = 0x08;
    pub const FRINDEX: u32 = 0x0c;
    pub const CTRLDSSEGMENT: u32 = 0x10;
    pub const PERIODICLISTBASE: u32 = 0x14;
    pub const ASYNCLISTADDR: u32 = 0x18;
    pub const CONFIGFLAG: u32 = 0x40;
    pub const PORTSC: u32 = 0x44;
}

mod cmd {
    pub const RUN: u32 = 1 << 0;
    pub const RESET: u32 = 1 << 1;
    pub const PERIODIC: u32 = 1 << 4;
    pub const ASYNC: u32 = 1 << 5;
    pub const DOORBELL: u32 = 1 << 6;
    pub const DEFAULT: u32 = 0x0008_0000;
}

mod sts {
    pub const ROLLOVER: u32 = 1 << 3;
    pub const ASYNC_ADVANCE: u32 = 1 << 5;
    pub const EVENTS: u32 = 0x3f;
    pub const HALTED: u32 = 1 << 12;
    pub const PERIODIC: u32 = 1 << 14;
    pub const ASYNC: u32 = 1 << 15;
}

mod portsc {
    pub const POWER: u32 = 1 << 12;
    pub const OWNER: u32 = 1 << 13;
    pub const WRITABLE: u32 = 0x007f_e100;
}

/// USB legacy support: firmware and the OS take turns to own the controller.
mod legacy {
    pub const OS_OWNS: usize = 3;
    pub const CONTROL: usize = 4;
    pub const STATUS: usize = CONTROL + 3;
    /// CONTROL and STATUS: the OS took or gave back the controller.
    pub const OWNERSHIP: u8 = 1 << 5;
}

const MICROFRAME_NS: u64 = 125_000;
const FRAME_INDEX_BITS: u32 = 14;

/// The controller, 8086:24DD.
pub(crate) fn config_space() -> ConfigSpace {
    let mut c = ConfigSpace::new(0x8086, 0x24dd, 0x0c_03_20, 0x02, 0x00);
    c.set16(0x06, 0x0280);
    c.lock(0x40, 0xc0);
    c.add_bar(0, BarKind::Mem, BAR_LEN);
    c.writable[0x2c..0x30].fill(0xff);
    c.data[INTERRUPT_PIN] = 4;
    c.add_capability(0x58, CAP_DEBUG_PORT);
    c.set16(0x5a, 0x20a0);
    c.add_capability(0x50, CAP_PM);
    c.set16(0x52, 0xc9c2);
    c.writable[0x54] = 0x03;
    c.writable[0x55] = 0x01;
    c.data[0x60] = 0x20;
    c.data[0x61] = 0x20;
    c.writable[0x61] = 0x3f;
    c.set16(0x62, 0x01ff);
    c.writable[0x62..0x64].fill(0xff);
    add_legacy_support(&mut c, &ICH);
    c.writable[0x80] = 0x01;
    c
}

pub(crate) fn add_legacy_support(c: &mut ConfigSpace, model: &Model) {
    let cap = model.legacy;
    c.lock(cap, 8);
    c.data[cap] = 0x01;
    c.writable[cap + 2] = 0x01;
    c.writable[cap + legacy::OS_OWNS] = 0x01;
    c.writable[cap + legacy::CONTROL] = 0x3f;
    c.writable[cap + legacy::CONTROL + 1] = 0xe0;
    c.clear_on_one[cap + legacy::STATUS] = 0xe0;
}

#[derive(Snap)]
pub(crate) struct Ehci {
    #[snap(skip)]
    model: &'static Model,
    #[snap(skip)]
    function: usize,
    cmd: u32,
    events: u32,
    intr: u32,
    /// The frame index while the controller is halted, and where it started from otherwise.
    frame: u32,
    started_ns: u64,
    /// Rollovers of the frame index already reported.
    rollovers: u64,
    segment: u32,
    periodic: u32,
    async_list: u32,
    configured: bool,
    ports: [u32; PORTS],
    os_owned: bool,
}

impl Ehci {
    pub fn new(function: usize) -> Ehci {
        Ehci::with(&ICH, function)
    }

    pub fn with(model: &'static Model, function: usize) -> Ehci {
        Ehci {
            model,
            function,
            cmd: cmd::DEFAULT,
            events: 0,
            intr: 0,
            frame: 0,
            started_ns: 0,
            rollovers: 0,
            segment: 0,
            periodic: 0,
            async_list: 0,
            configured: false,
            ports: [portsc::POWER | portsc::OWNER; PORTS],
            os_owned: false,
        }
    }

    fn running(&self) -> bool {
        self.cmd & cmd::RUN != 0
    }

    fn frame_count(&self, now: u64) -> u64 {
        let since = if self.running() { now.saturating_sub(self.started_ns) / MICROFRAME_NS } else { 0 };
        self.frame as u64 + since
    }

    fn status(&self) -> u32 {
        let active = |enable, status| if self.running() && self.cmd & enable != 0 { status } else { 0 };
        let halted = if self.running() { 0 } else { sts::HALTED };
        self.events | halted | active(cmd::PERIODIC, sts::PERIODIC) | active(cmd::ASYNC, sts::ASYNC)
    }

    fn irq(&self) -> bool {
        self.events & self.intr & sts::EVENTS != 0
    }

    fn write_command(&mut self, v: u32, now: u64) {
        if v & cmd::RESET != 0 {
            *self = Ehci { os_owned: self.os_owned, ..Ehci::with(self.model, self.function) };
            return;
        }
        let frame = self.frame_count(now) as u32 & ((1 << FRAME_INDEX_BITS) - 1);
        let was_running = self.running();
        self.cmd = v & !cmd::DOORBELL;
        if self.running() != was_running {
            (self.frame, self.started_ns, self.rollovers) = (frame, now, frame as u64 >> (FRAME_INDEX_BITS - 1));
        }
        if v & cmd::DOORBELL != 0 {
            self.events |= sts::ASYNC_ADVANCE;
        }
    }

    fn read(&self, off: u32, now: u64) -> u32 {
        let Some(off) = off.checked_sub(OPERATIONAL) else {
            return [VERSION, self.model.structure, self.model.abilities].get(off as usize / 4).copied().unwrap_or(0);
        };
        match off {
            op::USBCMD => self.cmd,
            op::USBSTS => self.status(),
            op::USBINTR => self.intr,
            op::FRINDEX => self.frame_count(now) as u32 & ((1 << FRAME_INDEX_BITS) - 1),
            op::CTRLDSSEGMENT => self.segment,
            op::PERIODICLISTBASE => self.periodic,
            op::ASYNCLISTADDR => self.async_list,
            op::CONFIGFLAG => self.configured as u32,
            _ => self.port(off).map_or(0, |p| self.ports[p]),
        }
    }

    fn port(&self, off: u32) -> Option<usize> {
        off.checked_sub(op::PORTSC).map(|o| o as usize / 4).filter(|&p| p < PORTS)
    }

    fn write(&mut self, off: u32, v: u32, now: u64) {
        let Some(off) = off.checked_sub(OPERATIONAL) else { return };
        match off {
            op::USBCMD => self.write_command(v, now),
            op::USBSTS => self.events &= !(v & sts::EVENTS),
            op::USBINTR => self.intr = v & sts::EVENTS,
            op::FRINDEX if !self.running() => self.frame = v & ((1 << FRAME_INDEX_BITS) - 1),
            op::CTRLDSSEGMENT => self.segment = v,
            op::PERIODICLISTBASE => self.periodic = v & !0xfff,
            op::ASYNCLISTADDR => self.async_list = v & !0x1f,
            op::CONFIGFLAG => {
                self.configured = v & 1 != 0;
                for p in &mut self.ports {
                    *p = if self.configured { *p & !portsc::OWNER } else { *p | portsc::OWNER };
                }
            }
            _ => {
                if let Some(p) = self.port(off) {
                    self.ports[p] = (self.ports[p] & !portsc::WRITABLE) | v & portsc::WRITABLE;
                }
            }
        }
    }

    /// Asks for an SMI when the OS takes the controller from the firmware or gives it back.
    fn follow_ownership(&mut self, core: &mut Core) {
        let cap = self.model.legacy;
        let c = core.pci.cfg_mut(self.function);
        let os_owned = c.data[cap + legacy::OS_OWNS] & 1 != 0;
        if os_owned != self.os_owned {
            self.os_owned = os_owned;
            c.data[cap + legacy::STATUS] |= legacy::OWNERSHIP;
        }
        let asks = c.data[cap + legacy::STATUS] & legacy::OWNERSHIP != 0 && c.data[cap + legacy::CONTROL + 1] & legacy::OWNERSHIP != 0;
        core.usb2_smi = asks;
    }
}

impl Device for Ehci {
    fn name(&self) -> &'static str {
        "EHCI"
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        c.mem_bar(pci, self.function, 0);
    }

    fn mmio_read(&mut self, at: Mmio, core: &mut Core) -> u32 {
        let v = self.read(at.off & !3, core.now_ns());
        bytes_le(at.size, |i| v.to_le_bytes().get((at.off & 3) as usize + i).copied().unwrap_or(0))
    }

    fn mmio_write(&mut self, at: Mmio, v: u32, core: &mut Core) {
        if at.size == 4 {
            self.write(at.off & !3, v, core.now_ns());
            core.irq.pci_changed = true;
        }
    }

    fn intx(&self) -> bool {
        self.irq()
    }

    fn ticks(&self) -> bool {
        true
    }

    fn tick(&mut self, now: u64, core: &mut Core) {
        let rollovers = self.frame_count(now) >> (FRAME_INDEX_BITS - 1);
        if self.running() && rollovers != self.rollovers {
            self.rollovers = rollovers;
            self.events |= sts::ROLLOVER;
            core.irq.pci_changed = true;
        }
    }

    fn config_written(&mut self, core: &mut Core) {
        self.follow_ownership(core);
    }

    fn reset(&mut self, _core: &mut Core) {
        *self = Ehci::with(self.model, self.function);
    }

    fn schema(&self) -> u64 {
        Self::SCHEMA
    }

    fn save(&mut self, w: &mut Writer) {
        w.put(self)
    }

    fn load(&mut self, r: &mut Reader<'_>) -> Result<()> {
        r.get(self)
    }

    fn loaded(&mut self, core: &mut Core) {
        self.follow_ownership(core);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CMD: u32 = OPERATIONAL + op::USBCMD;
    const STS: u32 = OPERATIONAL + op::USBSTS;

    #[test]
    fn runs_halts_and_answers_the_doorbell() {
        let mut e = Ehci::new(0);
        assert_eq!(e.read(STS, 0), sts::HALTED);
        e.write(CMD, cmd::RUN | cmd::ASYNC, 0);
        assert_eq!(e.read(STS, 0), sts::ASYNC);
        assert_eq!(e.read(OPERATIONAL + op::FRINDEX, 10 * MICROFRAME_NS), 10);
        e.write(OPERATIONAL + op::USBINTR, sts::ASYNC_ADVANCE, 0);
        e.write(CMD, cmd::RUN | cmd::ASYNC | cmd::DOORBELL, 0);
        assert!(e.irq());
        e.write(STS, sts::ASYNC_ADVANCE, 0);
        assert!(!e.irq());
        e.write(CMD, 0, 20 * MICROFRAME_NS);
        assert_eq!((e.read(STS, 0), e.read(OPERATIONAL + op::FRINDEX, u64::MAX)), (sts::HALTED, 20));
    }

    #[test]
    fn the_configure_flag_takes_the_empty_ports_from_the_companions() {
        let mut e = Ehci::new(0);
        let port = OPERATIONAL + op::PORTSC + 4 * 7;
        assert_ne!(e.read(port, 0) & portsc::OWNER, 0);
        e.write(OPERATIONAL + op::CONFIGFLAG, 1, 0);
        assert_eq!(e.read(port, 0), portsc::POWER);
        e.write(CMD, cmd::RESET, 0);
        assert_ne!(e.read(port, 0) & portsc::OWNER, 0);
    }
}
