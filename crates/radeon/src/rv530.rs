//! What the RV530 (Radeon X1600) adds outside its display engine and the PCI
//! Express block (`pcie`): the memory controller's registers behind an index
//! and data pair. Names and layouts follow AMD's M56
//! register manual and Linux's radeon driver (rv515d.h, rs600d.h;
//! MIT license; Advanced Micro Devices, Inc. and Red Hat Inc.).

use crate::regs::MMIO_CONFIG_R500;
use crate::Radeon;

pub(crate) const MC_IND_INDEX: u32 = 0x0070;
pub(crate) const MC_IND_DATA: u32 = 0x0074;
const MC_IND_WR_EN: u32 = 1 << 23;

const MC_STATUS: usize = 0x00;
/// Memory sequencers done and the controller idle.
const MC_STATUS_IDLE: u32 = 0x1f;
const MC_FB_LOCATION: usize = 0x04;
const MC_AGP_LOCATION: usize = 0x05;
const AGP_BASE: usize = 0x06;

#[derive(snapshot::Snap)]
pub(crate) struct Indirect {
    mc: Vec<u32>,
    pub(crate) pcie: Vec<u32>,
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
            _ => return false,
        }
        true
    }

    pub(crate) fn rv530_fb_location(&self) -> u32 {
        self.indirect.mc[MC_FB_LOCATION]
    }

    /// The AGP aperture's range, and where on the bus it starts.
    pub(crate) fn rv530_agp(&self) -> (u32, u32) {
        (self.indirect.mc[MC_AGP_LOCATION], self.indirect.mc[AGP_BASE])
    }
}

#[cfg(test)]
#[path = "rv530_tests.rs"]
mod tests;
