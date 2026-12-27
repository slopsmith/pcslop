//! NVIDIA's C51 (GeForce 6100 and 6150): a HyperTransport chip with PCI
//! Express root ports. Its graphics are left out. NVIDIA published no
//! manual, so identities and capabilities are those of real boards, and the
//! host bridge's memory window is what a BIOS's ACPI tables read back.

use crate::chipset::hypertransport::{self, Links, Slave, UP_TO_1_GHZ};
use crate::core::Core;
use crate::device::Device;
use crate::pci::{self, CAP_HYPERTRANSPORT, CAP_MSI, CAP_PCI_EXPRESS, CAP_PM, CAP_SUBSYSTEM, ConfigSpace};

pub(crate) const VENDOR: u16 = 0x10de;
/// Where NVIDIA's functions take the subsystem IDs that they show.
const SUBSYSTEM_ALIAS: usize = 0x40;

/// An NVIDIA function whose status register reads `status`.
pub(crate) fn function(device: u16, class: u32, revision: u8, header_type: u8, status: u16) -> ConfigSpace {
    let mut c = ConfigSpace::new(VENDOR, device, class, revision, header_type);
    c.set16(0x06, status);
    c.subsystem_alias = Some(SUBSYSTEM_ALIAS);
    c
}

/// One whose subsystem IDs are written in their usual place.
pub(crate) fn function_with_subsystem(device: u16, class: u32, revision: u8, header_type: u8, status: u16) -> ConfigSpace {
    let mut c = function(device, class, revision, header_type, status);
    c.subsystem_alias = None;
    c.writable[pci::SUBSYSTEM..pci::SUBSYSTEM + 4].fill(0xff);
    c
}

const RAM: u32 = 0x05_00_00;

/// The functions of the chip's first device: the host bridge and the memory controllers.
pub(crate) const HOST_FUNCTIONS: [fn() -> ConfigSpace; 8] = [
    || {
        let mut c = function(0x02f0, RAM, 0xa2, 0x80, 0x00a0);
        add_msi_mapping(&mut c, 0xe0);
        hypertransport::add_capability(&mut c, Links { base_unit: 0, first: 0x0011_0020, second: 0x0011_0020, second_frequencies: UP_TO_1_GHZ });
        c
    },
    || function_with_subsystem(0x02fa, RAM, 0xa2, 0x80, 0x0020),
    || function(0x02fe, RAM, 0xa2, 0x80, 0x0020),
    || {
        let mut c = function(0x02f8, RAM, 0xa2, 0x80, 0x00a0);
        // Gigabyte's BIOS sets 0x8C bit 6 and waits for this bit.
        c.data[0x90] = 1;
        c.writable[0x90] &= !1;
        c
    },
    || function_with_subsystem(0x02f9, RAM, 0xa2, 0x00, 0x00a0),
    || function_with_subsystem(0x02ff, RAM, 0xa2, 0x80, 0x00b0),
    || function_with_subsystem(0x027f, RAM, 0xa2, 0x80, 0x0020),
    || function(0x027e, RAM, 0xa2, 0x80, 0x0020),
];

/// A capability that maps MSIs at the local APICs' address to HyperTransport interrupts.
pub(crate) fn add_msi_mapping(c: &mut ConfigSpace, off: usize) {
    c.add_capability(off, CAP_HYPERTRANSPORT);
    c.set16(off + 2, 0xa800);
    c.set32(off + 4, 0xfee0_0000);
    c.lock(off, 8);
    c.writable[off + 2] = 0x01;
}

/// The root ports by device number: two with one lane, and the x16 slot's.
pub(crate) const ROOT_PORTS: [(u8, fn() -> ConfigSpace); 3] = [
    (2, || root_port(0x02fc, 0x0211_3c11, 0x1011)),
    (3, || root_port(0x02fd, 0x0111_3c11, 0x1011)),
    (GRAPHICS_PORT, || root_port(0x02fb, 0x0011_3d01, 0x1101)),
];
pub(crate) const GRAPHICS_PORT: u8 = 4;

fn root_port(device: u16, link: u32, link_status: u16) -> ConfigSpace {
    let mut c = pci::express_bridge(device, 0xa1);
    c.set16(0x00, VENDOR);
    c.set16(0x06, 0x0010);
    c.data[pci::INTERRUPT_PIN] = 0;
    let e = c.add_capability(0x80, CAP_PCI_EXPRESS);
    c.set16(e + 2, 0x0141);
    c.set32(e + 4, 0x0000_04c0);
    c.set32(e + 8, 0x0000_2810);
    c.set32(e + 0xc, link);
    c.set16(e + 0x12, link_status);
    c.set16(e + 0x18, 0x01c0);
    c.lock(e + 2, 6);
    c.lock(e + 0xc, 4);
    c.lock(e + 0x12, 2);
    add_msi_mapping(&mut c, 0x60);
    let msi = c.add_capability(0x50, CAP_MSI);
    c.data[msi + 2] = 0x82;
    c.lock(msi, 2);
    c.writable[msi + 2] = 0x71;
    let pm = c.add_capability(0x48, CAP_PM);
    c.set16(pm + 2, 0xf802);
    c.lock(pm, 4);
    c.add_capability(0x40, CAP_SUBSYSTEM);
    c.lock(0x40, 4);
    c
}

/// The host bridge register that places the memory-mapped configuration space.
const CONFIG_WINDOW: usize = 0x90;
const CONFIG_WINDOW_ON: u32 = 1 << 31;

/// The base address and length of the memory-mapped configuration space.
fn config_window(v: u32) -> Option<(u32, u32)> {
    let base = (v & 0x7fff) << 25;
    let len = 0x1000_0000 >> (v >> 28 & 3);
    (v & CONFIG_WINDOW_ON != 0 && base != 0).then_some((base, len))
}

pub(crate) struct C51 {
    host: usize,
    slave: Slave,
}

impl C51 {
    /// `functions` are the chip's own with their device numbers, the host bridge first.
    pub fn new(functions: Vec<(usize, u8)>) -> C51 {
        C51 { host: functions[0].0, slave: Slave::new(functions) }
    }

    fn follow_registers(&mut self, core: &mut Core) {
        self.slave.follow(None, core);
        core.pci.window = config_window(core.pci.cfg(self.host).read(CONFIG_WINDOW, 4));
    }
}

impl Device for C51 {
    fn name(&self) -> &'static str {
        "C51"
    }

    fn config_written(&mut self, core: &mut Core) {
        self.follow_registers(core);
    }

    fn reset(&mut self, core: &mut Core) {
        self.slave.restore(core);
        self.follow_registers(core);
    }

    fn loaded(&mut self, core: &mut Core) {
        self.follow_registers(core);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_configuration_window_has_a_base_a_length_and_a_switch() {
        assert_eq!(config_window(0x8000_0070), Some((0xe000_0000, 0x1000_0000)));
        assert_eq!(config_window(0xa000_0070), Some((0xe000_0000, 0x0400_0000)));
        assert_eq!(config_window(0x0000_0070), None);
    }
}
