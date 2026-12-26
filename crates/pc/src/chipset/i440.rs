//! The host bridges of the 440FX and the 440BX. Their PAM registers have
//! the same layout.

use crate::agp::{Aperture, INTEL_VALID};
use crate::core::{Core, Smram, shadow_from_pam};
use crate::device::Device;
use crate::pci::{self, ConfigSpace, PAM0, bx};
use crate::smbus::ranks;

const PAM_REGISTERS: usize = 7;

const SMRAM: usize = 0x72;
/// SMRAM: SMM space open, so A0000-BFFFF reaches RAM outside SMM.
const D_OPEN: u8 = 1 << 6;
const G_SMRAME: u8 = 1 << 3;
const ESMRAMC: usize = 0x73;

/// DRAMC, with the DRAM type in bits 4:3.
const DRAMC: usize = 0x57;
const DRAM_TYPE: u8 = 3 << 3;
const SDRAM: u8 = 1 << 3;
/// Each row boundary counts 8 MiB units.
const DRB_SHIFT: u32 = 23;

/// The 440BX as power-on leaves it for a real BIOS to set up, with a DIMM
/// of each size in `memory`, in MiB. A BIOS finds the DRAM type and the row
/// sizes by trying values until RAM answers. RAM always answers here, so as
/// in 86Box (mem/spd.c by RichardG) the row boundaries keep what fits the
/// DIMMs, and so does the DRAM type.
pub(crate) fn i440bx_after_reset(memory: &[u32]) -> ConfigSpace {
    let mut c = pci::i440bx_host(0);
    c.data[0x2c..0x30].fill(0);
    c.writable[0x2c..0x30].fill(0xff);
    let mut top = 0;
    for dimm in 0..4 {
        let (size, count) = memory.get(dimm).map_or((0, 0), |&mib| ranks(mib));
        for row in 0..2 {
            top += if row < count { (size >> DRB_SHIFT) as u8 } else { 0 };
            c.data[bx::DRB + 2 * dimm + row as usize] = top;
        }
    }
    c.lock(bx::DRB, 8);
    c.data[DRAMC] = SDRAM;
    c.writable[DRAMC] = !DRAM_TYPE;
    c.data[bx::APSIZE] = 0;
    c.data[SMRAM] = 0x02;
    c.writable[SMRAM] = 0x78;
    c.data[ESMRAMC] = 0x38;
    pci::i440bx_update(&mut c);
    c
}

/// What power-on leaves for a BIOS to set up.
struct AfterReset {
    memory: Vec<u32>,
    agp_bridge: usize,
}

pub(crate) struct HostBridge {
    function: usize,
    agp: bool,
    /// On a board whose own BIOS sets it up.
    bios_sets_up: Option<AfterReset>,
    /// The AGP card that power-on leaves enabled, as a 440BX board's firmware would.
    agp_card: Option<usize>,
}

impl HostBridge {
    pub fn i440fx(function: usize) -> HostBridge {
        HostBridge { function, agp: false, bios_sets_up: None, agp_card: None }
    }

    pub fn i440bx(function: usize) -> HostBridge {
        HostBridge { function, agp: true, bios_sets_up: None, agp_card: None }
    }

    /// A 440BX that a real BIOS sets up, with the AGP bridge at PCI function `agp_bridge`.
    pub fn i440bx_with_bios(function: usize, agp_bridge: usize, memory: &[u32]) -> HostBridge {
        HostBridge { bios_sets_up: Some(AfterReset { memory: memory.to_vec(), agp_bridge }), ..HostBridge::i440bx(function) }
    }

    /// Has the bridge set up AGP with the card at PCI function `card`, now and after each reset.
    pub fn enable_agp_with(&mut self, card: usize, core: &mut Core) {
        self.agp_card = Some(card);
        self.enable_agp(core);
    }

    fn enable_agp(&self, core: &mut Core) {
        if let Some(card) = self.agp_card {
            let (host, card) = core.pci.cfg_pair_mut(self.function, card);
            pci::enable_agp(host, card);
        }
    }

    fn follow_registers(&self, core: &mut Core) {
        let host = core.pci.cfg(self.function);
        let shadow = shadow_from_pam(&host.data[PAM0..PAM0 + PAM_REGISTERS]);
        if self.bios_sets_up.is_some() {
            core.smram = Smram { enabled: host.data[SMRAM] & G_SMRAME != 0, open: host.data[SMRAM] & D_OPEN != 0 };
        }
        if self.agp {
            // The 82443BX caches GATT entries in its GTLB and only rereads them once
            // software clears AGPCTRL.GTLB_EN (datasheet 3.3.34). Linux's intel-agp
            // does that after every GATT update (intel_tlbflush), so translations
            // stay valid until the next host bridge configuration write, and while
            // the GTLB is off nothing may be cached at all.
            let gtlb = host.read(bx::AGPCTRL, 4) & bx::GTLB_ENABLE != 0;
            let attbase = host.read(bx::ATTBASE, 4) & !0xfff;
            core.aperture = pci::i440bx_aperture(host).map(|(base, size)| Aperture { base, size, attbase, valid: INTEL_VALID });
            core.gtlb = gtlb;
            core.gtlb_epoch += 1;
        }
        core.set_shadow(shadow);
    }
}

impl Device for HostBridge {
    fn name(&self) -> &'static str {
        "host bridge"
    }

    fn config_written(&mut self, core: &mut Core) {
        if self.agp {
            pci::i440bx_update(core.pci.cfg_mut(self.function));
        }
        self.follow_registers(core);
    }

    fn reset(&mut self, core: &mut Core) {
        if let &Some(AfterReset { ref memory, agp_bridge }) = &self.bios_sets_up {
            *core.pci.cfg_mut(self.function) = i440bx_after_reset(memory);
            *core.pci.cfg_mut(agp_bridge) = pci::i440bx_agp_bridge();
        }
        core.pci.cfg_mut(self.function).data[PAM0..PAM0 + PAM_REGISTERS].fill(0);
        self.enable_agp(core);
        self.follow_registers(core);
    }

    fn loaded(&mut self, core: &mut Core) {
        if self.bios_sets_up.is_some() {
            pci::i440bx_update(core.pci.cfg_mut(self.function));
        }
        self.follow_registers(core);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_row_boundaries_and_dram_type_describe_the_dimms_whatever_the_bios_tries() {
        let mut c = i440bx_after_reset(&[256, 64]);
        c.write(bx::DRB, 4, 0);
        c.write(DRAMC, 1, 0x01);
        assert_eq!(c.data[bx::DRB..bx::DRB + 8], [32, 32, 40, 40, 40, 40, 40, 40]);
        assert_eq!(c.data[DRAMC], SDRAM | 1);
    }
}
