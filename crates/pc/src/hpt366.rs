//! The HighPoint HPT366 Ultra ATA/66 controller, a PCI function for each of
//! its two channels, with no drives on them. Its registers follow 86Box's
//! hdc_ide_hpt366.c, by James Weidner.

use crate::core::Core;
use crate::device::{Claims, Device, Io};
use crate::pci::{BarKind, ConfigSpace};
use crate::pci_bus::PciBus;

const COMMAND_BAR: usize = 0;
const CONTROL_BAR: usize = 1;
const BUS_MASTER_BAR: usize = 4;
/// From here to `MIRROR_END` the bus master BAR shows the configuration space.
const MIRROR: u16 = 0x20;
const MIRROR_END: u16 = 0x7c;
/// A channel without drives: the pull-down on DD7 says that it is not busy.
const NO_DRIVE: u8 = 0x7f;

fn channel(interrupt_pin: u8) -> ConfigSpace {
    let mut c = ConfigSpace::new(0x1103, 0x0004, 0x01_80_00, 0x01, 0x80);
    c.set16(0x06, 0x0200);
    c.add_bar(COMMAND_BAR, BarKind::Io, 8);
    c.add_bar(CONTROL_BAR, BarKind::Io, 4);
    c.add_bar(BUS_MASTER_BAR, BarKind::Io, 256);
    c.set32(0x2c, 0x0004_1103);
    c.data[0x3d] = interrupt_pin;
    c.set32(0x40, 0x0120_a7a7);
    c.set32(0x44, 0x0120_a7a7);
    c.data[0x50] = 0x30;
    c.writable[0x51] = 0xf0;
    c
}

pub(crate) fn first_channel() -> ConfigSpace {
    channel(1)
}

pub(crate) fn second_channel() -> ConfigSpace {
    channel(2)
}

pub(crate) struct Channel {
    function: usize,
}

impl Channel {
    pub fn new(function: usize) -> Channel {
        Channel { function }
    }
}

impl Device for Channel {
    fn name(&self) -> &'static str {
        "HPT366"
    }

    fn claims(&self, pci: &PciBus, c: &mut Claims) {
        for bar in [COMMAND_BAR, CONTROL_BAR, BUS_MASTER_BAR] {
            c.io_bar(pci, self.function, bar);
        }
    }

    fn io_read8(&mut self, at: Io, core: &mut Core) -> u8 {
        match (at.region as usize, at.off) {
            (BUS_MASTER_BAR, MIRROR..MIRROR_END) => core.pci.cfg(self.function).data[at.off as usize],
            (BUS_MASTER_BAR, _) => 0,
            _ => NO_DRIVE,
        }
    }

    fn io_write8(&mut self, at: Io, v: u8, core: &mut Core) {
        // The BARs are in the mirror as well, but moving one takes a configuration cycle here.
        if at.region as usize == BUS_MASTER_BAR && (0x40..MIRROR_END).contains(&at.off) {
            core.pci.cfg_mut(self.function).write(at.off as usize, 1, v as u32);
        }
    }
}
