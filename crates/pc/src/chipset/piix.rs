//! The ISA bridge of the PIIX3 and PIIX4.

use crate::chipset::isa;
use crate::core::Core;
use crate::device::{Claims, Device, Io};
use crate::pci::{self, ConfigSpace};
use crate::pci_bus::{Inputs, PciBus, Wiring};

/// How the PIIX routes PCI interrupts, with its function at index `router`,
/// on a board whose slots are wired like QEMU's.
pub(crate) fn wiring(router: usize) -> Wiring {
    fn route(router: &ConfigSpace, pirq: usize) -> Option<u8> {
        pci::pirq_route(router.data[pci::PIRQRC + pirq])
    }
    Wiring { pirq: |at, pin| (at.bus == 0).then(|| pci::pirq_for(at.dev, pin)), router, route, inputs: Inputs::Own }
}

pub(crate) struct IsaBridge {
    function: usize,
}

impl IsaBridge {
    pub fn new(function: usize) -> IsaBridge {
        IsaBridge { function }
    }
}

impl Device for IsaBridge {
    fn name(&self) -> &'static str {
        "ISA bridge"
    }

    fn claims(&self, _pci: &PciBus, c: &mut Claims) {
        isa::claims(c);
    }

    fn io_read8(&mut self, at: Io, core: &mut Core) -> u8 {
        isa::read(at, core)
    }

    fn io_write8(&mut self, at: Io, v: u8, core: &mut Core) {
        isa::write(at, v, core)
    }

    fn reset(&mut self, core: &mut Core) {
        core.pci.cfg_mut(self.function).data[pci::PIRQRC..pci::PIRQRC + 4].fill(0x80);
    }
}
