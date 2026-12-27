//! The northbridge inside an AMD K8: its HyperTransport, address map, DRAM
//! controller and miscellaneous functions, on device 18h. Registers follow
//! AMD's BIOS and Kernel Developer's Guide (26094, revision 3.30). Memory is
//! in one piece from 0 on whatever the chip select registers say.

use crate::core::Core;
use crate::device::Device;
use crate::pci::{Bdf, CAP_HYPERTRANSPORT, ConfigSpace};

pub(crate) const FUNCTIONS: u8 = 4;

pub(crate) const fn at(func: u8) -> Bdf {
    Bdf::new(0, 0x18, func)
}

const LINK: usize = 0x80;
const INIT_CONTROL: usize = 0x6c;
/// INIT_CONTROL: firmware marks that it was here, to tell a warm reset from a cold one.
const RESET_DETECT: u8 = 3 << 4;
/// The link's width and frequency, and INIT_CONTROL. A warm reset leaves them alone.
const KEPT: [usize; 3] = [LINK + 7, LINK + 9, INIT_CONTROL];

const DRAM_CONFIG: usize = 0x90;
/// DRAM_CONFIG: starts the DRAM's initialization, and reads as 0 once that is over.
const DRAM_INIT: u32 = 1 << 8;
const DRAM_ENABLED: u32 = 1 << 10;
const MEMORY_CLEARED: u32 = 1 << 11;

/// The function's configuration space.
pub(crate) fn config(func: u8) -> ConfigSpace {
    let mut c = ConfigSpace::new(0x1022, 0x1100 + func as u16, 0x06_00_00, 0x00, 0x80);
    c.lock(0x04, 2);
    c.lock(0x0d, 1);
    c.lock(0x3c, 1);
    match func {
        0 => {
            for node in 0..8 {
                c.set32(0x40 + 4 * node, 0x0001_0101);
            }
            c.lock(0x60, 4);
            c.data[0x64] = 0xe4;
            c.set32(0x68, 0x0f00_0000);
            c.data[INIT_CONTROL] = 0x01;
            c.add_capability(LINK, CAP_HYPERTRANSPORT);
            c.set16(LINK + 2, 0x2101);
            // One link of up to 16 bits and 800 MHz, up and leading to a noncoherent chain.
            c.set32(LINK + 4, 0x0011_0020);
            c.set32(LINK + 8, 0x0075_0022);
            c.data[LINK + 0x18] = 0x07;
            c.lock(LINK, 4);
            c.set_mask32(LINK + 4, 0x7700_ebda);
            c.set_mask32(LINK + 8, 0x0000_0f00);
            c.lock(LINK + 0x18, 0x100 - LINK - 0x18);
        }
        1 => {
            for n in 1..8 {
                c.set32(0x44 + 8 * n, n as u32);
            }
        }
        2 => {}
        _ => {
            c.set32(0x70, 0x5102_0111);
            c.set32(0x74, 0x5070_8021);
            c.set32(0x78, 0x0800_3800);
            c.set32(0x7c, 0x0000_221b);
            c.set32(0xe4, 0x0000_0020);
            c.lock(0xe4, 4);
            // An on-chip memory controller, 64 bits wide.
            c.set32(0xe8, 0x0000_0100);
            c.lock(0xe8, 4);
        }
    }
    c
}

pub(crate) struct Northbridge {
    /// Index of the first of the functions, which follow each other.
    first: usize,
    kept: [u8; KEPT.len()],
}

impl Northbridge {
    pub fn new(first: usize) -> Northbridge {
        let c = config(0);
        Northbridge { first, kept: KEPT.map(|at| c.data[at]) }
    }
}

impl Device for Northbridge {
    fn name(&self) -> &'static str {
        "K8 northbridge"
    }

    fn config_written(&mut self, core: &mut Core) {
        let dram = core.pci.cfg_mut(self.first + 2);
        let v = dram.read(DRAM_CONFIG, 4);
        if v & DRAM_INIT != 0 {
            dram.set32(DRAM_CONFIG, v & !DRAM_INIT | DRAM_ENABLED | MEMORY_CLEARED);
        }
        let links = core.pci.cfg(self.first);
        self.kept = KEPT.map(|at| links.data[at]);
    }

    fn reset(&mut self, core: &mut Core) {
        let links = core.pci.cfg_mut(self.first);
        for (at, v) in KEPT.into_iter().zip(self.kept) {
            links.data[at] = if at == INIT_CONTROL { v & RESET_DETECT | 0x01 } else { v };
        }
    }

    fn loaded(&mut self, core: &mut Core) {
        let links = core.pci.cfg(self.first);
        self.kept = KEPT.map(|at| links.data[at]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interrupts::Interrupts;
    use crate::pci_bus::{Inputs, PciBus, Wiring};

    fn northbridge() -> (Northbridge, Core) {
        let wiring = Wiring { pirq: |_, _| None, router: 0, route: |_, _| None, inputs: Inputs::Own };
        let mut core = Core::new(1 << 20, vec![0; 0x2_0000], Interrupts::new(0), PciBus::new(wiring));
        for func in 0..FUNCTIONS {
            core.pci.add(at(func), config(func), Some(0));
        }
        (Northbridge::new(0), core)
    }

    #[test]
    fn a_warm_reset_keeps_the_link_speed_and_the_firmwares_mark() {
        let (mut n, mut core) = northbridge();
        core.pci.cfg_mut(0).write(LINK + 7, 1, 0x11);
        core.pci.cfg_mut(0).write(LINK + 9, 1, 0x05);
        core.pci.cfg_mut(0).write(INIT_CONTROL, 1, 0x70);
        n.config_written(&mut core);
        core.pci.reset();
        n.reset(&mut core);
        let c = core.pci.cfg(0);
        assert_eq!((c.data[LINK + 7], c.data[LINK + 9], c.data[INIT_CONTROL]), (0x11, 0x05, 0x31));
    }

    #[test]
    fn dram_initialization_is_over_at_once() {
        let (mut n, mut core) = northbridge();
        core.pci.cfg_mut(2).write(DRAM_CONFIG, 4, DRAM_INIT | 8);
        n.config_written(&mut core);
        assert_eq!(core.pci.cfg(2).read(DRAM_CONFIG, 4), DRAM_ENABLED | MEMORY_CLEARED | 8);
    }
}
