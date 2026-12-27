//! The PC/AT ports every south bridge has: the interrupt and DMA
//! controllers, port 0x92 and the POST code.

use crate::core::Core;
use crate::device::{Claims, Io};
use crate::dma::Dma;

const POST: u16 = 0x80;
const PORT92: u16 = 0x92;

const PIC: u8 = 0;
const DMA: u8 = 1;
const SYSTEM: u8 = 2;

pub(crate) fn claims(c: &mut Claims) {
    claims_from(0, c);
}

/// Claims the ports in regions from `first` on, for a chip with regions of its own.
pub(crate) fn claims_from(first: u8, c: &mut Claims) {
    for base in [0x20, 0xa0, 0x4d0] {
        c.ports(first + PIC, base..base + 2);
    }
    for r in Dma::PORTS {
        c.ports(first + DMA, r);
    }
    c.ports(first + SYSTEM, POST..POST + 1);
    c.ports(first + SYSTEM, PORT92..PORT92 + 1);
}

pub(crate) fn read(at: Io, core: &mut Core) -> u8 {
    match at.region {
        PIC => core.irq.pic.io_read(at.port),
        DMA => core.dma.read(at.port),
        _ if at.port == PORT92 => (core.a20.port92 as u8) << 1,
        _ => 0xff,
    }
}

pub(crate) fn write(at: Io, v: u8, core: &mut Core) {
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
