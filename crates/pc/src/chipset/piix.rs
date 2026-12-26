//! The ISA bridge of the PIIX3 and PIIX4, and the PC/AT ports around it:
//! the interrupt and DMA controllers, port 0x92 and the POST code.

use crate::core::Core;
use crate::device::{Claims, Device, Io};
use crate::dma::Dma;
use crate::pci::{self, ConfigSpace};
use crate::pci_bus::{PciBus, Wiring};

const POST: u16 = 0x80;
const PORT92: u16 = 0x92;

/// How the PIIX routes PCI interrupts, with its function at index `router`,
/// on a board whose slots are wired like QEMU's.
pub(crate) fn wiring(router: usize) -> Wiring {
    fn route(router: &ConfigSpace, pirq: usize) -> Option<u8> {
        pci::pirq_route(router.data[pci::PIRQRC + pirq])
    }
    Wiring { pirq: pci::pirq_for, router, route }
}

pub(crate) struct IsaBridge {
    function: usize,
}

const PIC: u8 = 0;
const DMA: u8 = 1;
const SYSTEM: u8 = 2;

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
        for base in [0x20, 0xa0, 0x4d0] {
            c.ports(PIC, base..base + 2);
        }
        for r in Dma::PORTS {
            c.ports(DMA, r);
        }
        c.ports(SYSTEM, POST..POST + 1);
        c.ports(SYSTEM, PORT92..PORT92 + 1);
    }

    fn io_read8(&mut self, at: Io, core: &mut Core) -> u8 {
        match at.region {
            PIC => core.irq.pic.io_read(at.port),
            DMA => core.dma.read(at.port),
            _ if at.port == PORT92 => (core.a20.port92 as u8) << 1,
            _ => 0xff,
        }
    }

    fn io_write8(&mut self, at: Io, v: u8, core: &mut Core) {
        match at.region {
            PIC => core.irq.pic.io_write(at.port, v),
            DMA => core.dma.write(at.port, v),
            _ if at.port == PORT92 => {
                core.a20.set_port92(v & 2 != 0);
                if v & 1 != 0 {
                    core.reset_requested = true;
                }
            }
            _ => core.post_code = v,
        }
    }

    fn reset(&mut self, core: &mut Core) {
        core.pci.cfg_mut(self.function).data[pci::PIRQRC..pci::PIRQRC + 4].fill(0x80);
    }
}
