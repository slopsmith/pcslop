//! The noncoherent HyperTransport chain behind an AMD K8. Every chip on it
//! starts at a unit that is strapped, and firmware can move it by writing the
//! base unit ID in the capability of its first function. The K8's own
//! functions are on device 18h.

use crate::core::Core;
use crate::pci::{CAP_HYPERTRANSPORT, ConfigSpace};
use crate::pci_bus::PciBus;

const CAPABILITY: usize = 0x44;
const UNIT: usize = CAPABILITY + 2;
const UNIT_BITS: u8 = 0x1f;
/// Link width and frequency of both links, which only a cold reset clears.
const KEPT: [usize; 4] = [CAPABILITY + 7, CAPABILITY + 0xb, CAPABILITY + 0xd, CAPABILITY + 0x11];

/// The chip's place after a reset and what its two links can do: the link control and configuration registers after a cold reset.
pub(crate) struct Links {
    pub base_unit: u8,
    pub first: u32,
    pub second: u32,
    pub second_frequencies: u16,
}

/// 200 MHz to 1 GHz.
pub(crate) const UP_TO_1_GHZ: u16 = 0x807f;

/// Gives `c` the capability of a chip with 15 units.
pub(crate) fn add_capability(c: &mut ConfigSpace, links: Links) {
    c.add_capability(CAPABILITY, CAP_HYPERTRANSPORT);
    c.lock(CAPABILITY, 0x1c);
    c.set16(UNIT, 15 << 5 | links.base_unit as u16);
    c.writable[UNIT] = UNIT_BITS;
    for (at, link) in [(CAPABILITY + 4, links.first), (CAPABILITY + 8, links.second)] {
        c.set32(at, link);
        c.set_mask32(at, 0x7700_f0ca);
    }
    c.data[CAPABILITY + 0xc] = 0x23;
    c.set16(CAPABILITY + 0xe, UP_TO_1_GHZ);
    c.data[CAPABILITY + 0x10] = 0x03;
    c.set16(CAPABILITY + 0x12, links.second_frequencies);
    c.writable[CAPABILITY + 0xd] = 0x0f;
    c.writable[CAPABILITY + 0x11] = 0x0f;
    c.writable[CAPABILITY + 0x14..CAPABILITY + 0x1c].fill(0xff);
}

/// A chip on the chain.
pub(crate) struct Slave {
    /// Its functions and their device numbers from the base unit on. The first one has the capability.
    functions: Vec<(usize, u8)>,
    kept: [u8; KEPT.len()],
}

impl Slave {
    pub fn new(functions: Vec<(usize, u8)>) -> Slave {
        Slave { functions, kept: [0; _] }
    }

    fn unit(&self, pci: &PciBus) -> u8 {
        pci.cfg(self.functions[0].0).data[UNIT] & UNIT_BITS
    }

    /// Moves the chip to its base unit. A chip nearer to the CPU at the same one covers it.
    pub fn follow(&mut self, nearer: Option<&dyn Fn(&PciBus) -> u8>, core: &mut Core) {
        let base = self.unit(&core.pci);
        let covered = nearer.is_some_and(|unit| unit(&core.pci) == base);
        for &(f, dev) in &self.functions {
            let f = &mut core.pci.functions_mut()[f];
            f.at.dev = base + dev;
            f.covered = covered;
        }
        let first = core.pci.cfg(self.functions[0].0);
        self.kept = KEPT.map(|at| first.data[at]);
    }

    /// Gives the links back what a warm reset leaves alone.
    pub fn restore(&self, core: &mut Core) {
        let first = core.pci.cfg_mut(self.functions[0].0);
        for (at, v) in KEPT.into_iter().zip(self.kept) {
            first.data[at] = v;
        }
    }
}

/// The base unit of the chip whose first function is `f`.
pub(crate) fn unit_of(f: usize) -> impl Fn(&PciBus) -> u8 {
    move |pci| pci.cfg(f).data[UNIT] & UNIT_BITS
}
