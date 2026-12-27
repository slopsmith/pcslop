//! What the RV530 (Radeon X1600) adds outside its display engine: the memory
//! controller's and PCI Express block's registers behind index and data
//! pairs, and the PCI Express GART. Names and layouts follow AMD's M56
//! register manual and Linux's radeon driver (rv515d.h, rs600d.h, r300.c;
//! MIT license; Advanced Micro Devices, Inc. and Red Hat Inc.).

use crate::mem::{Place, location};
use crate::regs::MMIO_CONFIG_R500;
use crate::Radeon;

pub(crate) const PCIE_INDEX: u32 = 0x0030;
pub(crate) const PCIE_DATA: u32 = 0x0034;
pub(crate) const MC_IND_INDEX: u32 = 0x0070;
pub(crate) const MC_IND_DATA: u32 = 0x0074;
const MC_IND_WR_EN: u32 = 1 << 23;

const MC_STATUS: usize = 0x00;
/// Memory sequencers done and the controller idle.
const MC_STATUS_IDLE: u32 = 0x1f;
const MC_FB_LOCATION: usize = 0x04;
const MC_AGP_LOCATION: usize = 0x05;
const AGP_BASE: usize = 0x06;

const PCIE_TX_GART_CNTL: usize = 0x10;
const GART_EN: u32 = 1 << 0;
const GART_INVALIDATE: u32 = 1 << 8;
const PCIE_TX_GART_BASE: usize = 0x13;
const PCIE_TX_GART_START_LO: usize = 0x14;
const PCIE_TX_GART_START_HI: usize = 0x15;
const PCIE_TX_GART_END_LO: usize = 0x16;
const PCIE_TX_GART_END_HI: usize = 0x17;
const PCIE_TX_GART_ERROR: usize = 0x18;
/// The low bits of a GART entry, whose upper bits are the page's address over 256.
const PTE_FLAGS: u32 = 0xf;

#[derive(snapshot::Snap)]
pub(crate) struct Indirect {
    mc: Vec<u32>,
    pcie: Vec<u32>,
}

impl Default for Indirect {
    fn default() -> Self {
        Indirect { mc: vec![0; 256], pcie: vec![0; 256] }
    }
}

impl Radeon {
    pub(crate) fn indirect_read(&self, reg: u32) -> Option<u32> {
        let i = &self.indirect;
        Some(match reg {
            MC_IND_DATA => match self.reg(MC_IND_INDEX) as usize & 0xff {
                MC_STATUS => i.mc[MC_STATUS] | MC_STATUS_IDLE,
                n => i.mc[n],
            },
            PCIE_DATA => match self.reg(PCIE_INDEX) as usize & 0xff {
                PCIE_TX_GART_ERROR => 0,
                n => i.pcie[n],
            },
            MMIO_CONFIG_R500..=0x50ff => {
                let at = (reg - MMIO_CONFIG_R500) as usize;
                u32::from_le_bytes(self.config[at..at + 4].try_into().unwrap())
            }
            _ => return None,
        })
    }

    pub(crate) fn indirect_write(&mut self, reg: u32, v: u32, mask: u32) -> bool {
        let merge = |old: u32| (old & !mask) | (v & mask);
        match reg {
            MC_IND_DATA => {
                let index = self.reg(MC_IND_INDEX);
                if index & MC_IND_WR_EN != 0 {
                    let r = &mut self.indirect.mc[index as usize & 0xff];
                    *r = merge(*r);
                }
            }
            PCIE_DATA => {
                let n = self.reg(PCIE_INDEX) as usize & 0xff;
                let new = merge(self.indirect.pcie[n]);
                self.indirect.pcie[n] = if n == PCIE_TX_GART_CNTL { new & !GART_INVALIDATE } else { new };
            }
            _ => return false,
        }
        true
    }

    /// Which register an access to a data port reaches, for the trace.
    pub(crate) fn indirect_name(&self, reg: u32) -> Option<String> {
        match reg {
            MC_IND_DATA => Some(format!("mc {:#04x}", self.reg(MC_IND_INDEX) & 0xffff)),
            PCIE_DATA => Some(format!("pcie {:#04x}", self.reg(PCIE_INDEX))),
            _ => None,
        }
    }

    pub(crate) fn rv530_fb_location(&self) -> u32 {
        self.indirect.mc[MC_FB_LOCATION]
    }

    fn gart_range(&self) -> Option<std::ops::RangeInclusive<u32>> {
        let p = &self.indirect.pcie;
        if p[PCIE_TX_GART_CNTL] & GART_EN == 0 || p[PCIE_TX_GART_START_HI] != 0 {
            return None;
        }
        // Vista's driver ends the range at 4 GiB, past the engines' 32-bit addresses.
        let end = if p[PCIE_TX_GART_END_HI] != 0 { u32::MAX } else { p[PCIE_TX_GART_END_LO] | 0xfff };
        Some(p[PCIE_TX_GART_START_LO] & !0xfff..=end)
    }

    /// The VRAM that holds the PCI Express GART's entries.
    pub(crate) fn gart_table(&self) -> Option<(usize, usize)> {
        if self.chip != crate::Chip::Rv530 {
            return None;
        }
        let pages = self.gart_range()?;
        let start = self.vram_of(self.indirect.pcie[PCIE_TX_GART_BASE]);
        Some((start, start + ((pages.end().wrapping_sub(*pages.start()) >> 12) as usize + 1) * 4))
    }

    pub(crate) fn rv530_place(&self, addr: u32) -> Place {
        let (fb, fb_end) = location(self.rv530_fb_location());
        if (fb..=fb_end).contains(&addr) {
            return Place::Vram((addr - fb) as usize % self.vram_size());
        }
        if let Some(r) = self.gart_range()
            && r.contains(&addr)
        {
            let table = self.indirect.pcie[PCIE_TX_GART_BASE].wrapping_sub(fb) as usize;
            let at = (table + ((addr - r.start()) >> 12) as usize * 4) % self.vram_size();
            let entry = u32::from_le_bytes(self.vram()[at..at + 4].try_into().unwrap());
            return Place::Bus((entry & !PTE_FLAGS) << 8 | addr & 0xfff);
        }
        let (agp, agp_end) = location(self.indirect.mc[MC_AGP_LOCATION]);
        if (agp..=agp_end).contains(&addr) {
            return Place::Bus(self.indirect.mc[AGP_BASE].wrapping_add(addr - agp));
        }
        Place::Bus(addr)
    }

    pub(crate) fn rv530_in_system(&self, addr: u32) -> bool {
        let within = |v: u32| {
            let (start, end) = location(v);
            (start..=end).contains(&addr)
        };
        !within(self.rv530_fb_location()) && (within(self.indirect.mc[MC_AGP_LOCATION]) || self.gart_range().is_some_and(|r| r.contains(&addr)))
    }
}

#[cfg(test)]
#[path = "rv530_tests.rs"]
mod tests;
