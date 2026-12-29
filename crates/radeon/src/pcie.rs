//! The PCI Express block of the RV370 and later: its registers behind an index
//! and data pair, and the GART whose table is in VRAM. Names and layouts follow
//! AMD's M56 register manual and Linux's radeon driver (radeon_reg.h, r300.c;
//! MIT license; Advanced Micro Devices, Inc. and Red Hat Inc.).

use crate::mem::Place;
use crate::rv530::{MC_IND_DATA, MC_IND_INDEX};
use crate::{Chip, Radeon};

pub(crate) const PCIE_INDEX: u32 = 0x0030;
pub(crate) const PCIE_DATA: u32 = 0x0034;

pub(crate) const PCIE_TX_GART_CNTL: usize = 0x10;
pub(crate) const GART_EN: u32 = 1 << 0;
pub(crate) const GART_INVALIDATE: u32 = 1 << 8;
pub(crate) const PCIE_TX_GART_BASE: usize = 0x13;
pub(crate) const PCIE_TX_GART_START_LO: usize = 0x14;
const PCIE_TX_GART_START_HI: usize = 0x15;
pub(crate) const PCIE_TX_GART_END_LO: usize = 0x16;
pub(crate) const PCIE_TX_GART_END_HI: usize = 0x17;
const PCIE_TX_GART_ERROR: usize = 0x18;
/// The low bits of a GART entry, whose upper bits are the page's address over 256.
const PTE_FLAGS: u32 = 0xf;

impl Radeon {
    pub(crate) fn pcie_read(&self, reg: u32) -> Option<u32> {
        (reg == PCIE_DATA).then(|| match self.reg(PCIE_INDEX) as usize & 0xff {
            PCIE_TX_GART_ERROR => 0,
            n => self.indirect.pcie[n],
        })
    }

    pub(crate) fn pcie_write(&mut self, reg: u32, v: u32, mask: u32) -> bool {
        if reg != PCIE_DATA {
            return false;
        }
        let n = self.reg(PCIE_INDEX) as usize & 0xff;
        let new = (self.indirect.pcie[n] & !mask) | (v & mask);
        self.indirect.pcie[n] = if n == PCIE_TX_GART_CNTL { new & !GART_INVALIDATE } else { new };
        true
    }

    /// Which register an access to a data port reaches, for the trace.
    pub(crate) fn indirect_name(&self, reg: u32) -> Option<String> {
        match reg {
            MC_IND_DATA if self.chip == Chip::Rv530 => Some(format!("mc {:#04x}", self.reg(MC_IND_INDEX) & 0xffff)),
            PCIE_DATA if self.chip.express() => Some(format!("pcie {:#04x}", self.reg(PCIE_INDEX))),
            _ => None,
        }
    }

    pub(crate) fn gart_range(&self) -> Option<std::ops::RangeInclusive<u32>> {
        let p = &self.indirect.pcie;
        if p[PCIE_TX_GART_CNTL] & GART_EN == 0 || p[PCIE_TX_GART_START_HI] != 0 {
            return None;
        }
        // Vista's driver ends the range at 4 GiB, past the engines' 32-bit addresses.
        let end = if p[PCIE_TX_GART_END_HI] != 0 { u32::MAX } else { p[PCIE_TX_GART_END_LO] | 0xfff };
        Some(p[PCIE_TX_GART_START_LO] & !0xfff..=end)
    }

    /// The VRAM that holds the GART's entries.
    pub(crate) fn gart_table(&self) -> Option<(usize, usize)> {
        let pages = self.gart_range()?;
        let start = self.vram_of(self.indirect.pcie[PCIE_TX_GART_BASE]);
        Some((start, start + ((pages.end().wrapping_sub(*pages.start()) >> 12) as usize + 1) * 4))
    }

    /// Where the GART sends `addr`, if that is in its range.
    pub(crate) fn gart_place(&self, addr: u32) -> Option<Place> {
        let r = self.gart_range().filter(|r| r.contains(&addr))?;
        let table = self.vram_of(self.indirect.pcie[PCIE_TX_GART_BASE]);
        let at = (table + ((addr - r.start()) >> 12) as usize * 4) % self.vram_size();
        let entry = u32::from_le_bytes(self.vram()[at..at + 4].try_into().unwrap());
        Some(Place::Bus((entry & !PTE_FLAGS) << 8 | addr & 0xfff))
    }
}

#[cfg(test)]
#[path = "pcie_tests.rs"]
mod tests;
