//! The Intel 82815 memory controller hub in AGP mode (datasheet 290688),
//! without its internal graphics. Firmware that looks for them finds none.

use crate::agp::{Aperture, INTEL_VALID};
use crate::core::{Core, Smram, shadow_from_pam};
use crate::device::Device;
use crate::pci::{self, BarKind, Bdf, CAP_AGP, CAP_VENDOR, ConfigSpace, PAM0, bx};

const GMCHCFG: usize = 0x50;
const APCONT: usize = 0x51;
/// APCONT: internal graphics instead of the AGP port.
const GRAPHICS_MODE: u8 = 1 << 0;
/// APCONT: Aperture Access Global Enable.
const APEN: u8 = 1 << 1;
/// APCONT: GRAPHICS_MODE is read-only.
const MODE_LOCKED: u8 = 1 << 2;
const DRP: usize = 0x52;
const DRP2: usize = 0x54;
const PAM_REGISTERS: usize = 7;
const SMRAM: usize = 0x70;
/// SMRAM: this register and the DRAM row population are read-only.
const D_LCK: u8 = 1 << 1;
/// SMRAM bits 3:2: what A0000-BFFFF is.
const LSMM_SHIFT: u8 = 2;
const LSMM_RAM: u8 = 1;
const CAPID: usize = 0x88;
/// 133 MHz bus, display cache, AGP and internal graphics, version 1.
const CAPABILITIES: u8 = 0xf1;
/// APSIZE: 32 MiB instead of 64 MiB.
const APSIZE_32M: u8 = 1 << 3;

pub(crate) const AGP_BRIDGE_DEVICE: u8 = 1;

/// The host bridge, 8086:1130, strapped for a 133 MHz memory bus.
pub(crate) fn config_space() -> ConfigSpace {
    const STRAPS_133_MHZ: u8 = 1 << 4 | 1 << 2;
    let mut c = ConfigSpace::new(0x8086, 0x1130, 0x06_00_00, 0x02, 0x00);
    c.set16(0x04, 0x0006);
    c.data[0x06] = 0x90;
    c.writable[0x2c..0x30].fill(0xff);
    c.add_bar(0, BarKind::MemPrefetch, 32 << 20);
    c.data[GMCHCFG] = 1 << 6 | STRAPS_133_MHZ;
    c.writable[APCONT] = GRAPHICS_MODE | APEN | MODE_LOCKED;
    c.writable[DRP2] = 0x0f;
    let agp = c.add_capability(bx::ACAPID, CAP_AGP);
    c.data[agp + 2] = 0x20;
    c.set32(bx::AGPSTAT, 0x1f00_0207);
    c.lock(bx::ACAPID, 8);
    c.set_mask32(bx::AGPCMD, 0x0000_0307);
    c.set_mask32(bx::AGPCTRL, 0x0000_0081);
    c.writable[bx::APSIZE] = APSIZE_32M;
    c.lock(bx::APSIZE + 1, 3);
    c.set_mask32(bx::ATTBASE, 0x1fff_f000);
    let capid = c.add_capability(CAPID, CAP_VENDOR);
    c.data[capid + 2] = 4;
    c.data[capid + 3] = CAPABILITIES;
    c.lock(CAPID, 4);
    update(&mut c);
    c
}

/// The PCI-to-AGP bridge, 8086:1131.
pub(crate) fn agp_bridge() -> ConfigSpace {
    let mut c = pci::i440bx_agp_bridge();
    c.set16(0x02, 0x1131);
    c.data[0x08] = 0x02;
    c
}

fn aperture_size(c: &ConfigSpace) -> u32 {
    if c.data[bx::APSIZE] & APSIZE_32M != 0 { 32 << 20 } else { 64 << 20 }
}

/// Applies the bits that change other bits, or lock them.
fn update(c: &mut ConfigSpace) {
    let mask = !(aperture_size(c) - 1);
    c.set_mask32(bx::APBASE, mask);
    let base = c.read(bx::APBASE, 4);
    c.set32(bx::APBASE, base & mask | 8);
    let four_x = if c.data[bx::AGPCTRL] & 1 == 0 { 1 << 2 } else { 0 };
    c.data[bx::AGPSTAT] = 0x03 | four_x;
    if c.data[APCONT] & MODE_LOCKED != 0 {
        c.writable[APCONT] = APEN;
    }
    if c.data[SMRAM] & D_LCK != 0 {
        // With the upper bit set, software may still switch SMM data accesses.
        c.writable[SMRAM] = (c.data[SMRAM] >> 1) & 1 << LSMM_SHIFT;
        c.lock(DRP, 1);
        c.lock(DRP2, 1);
    } else {
        c.writable[SMRAM] = !1;
    }
}

pub(crate) struct Mch {
    function: usize,
    agp_bridge: usize,
}

impl Mch {
    pub fn new(function: usize, agp_bridge: usize) -> Mch {
        Mch { function, agp_bridge }
    }

    fn follow_registers(&self, core: &mut Core) {
        update(core.pci.cfg_mut(self.function));
        let host = core.pci.cfg(self.function);
        let shadow = shadow_from_pam(&host.data[PAM0..PAM0 + PAM_REGISTERS]);
        let lsmm = host.data[SMRAM] >> LSMM_SHIFT & 3;
        let agp = host.data[APCONT] & GRAPHICS_MODE == 0;
        let gtlb = host.read(bx::AGPCTRL, 4) & bx::GTLB_ENABLE != 0;
        let size = aperture_size(host);
        let attbase = host.read(bx::ATTBASE, 4) & !0xfff;
        let decodes = agp && host.data[APCONT] & APEN != 0;
        let aperture = host.mem_bar(0).filter(|_| decodes).map(|base| Aperture { base, size, attbase, valid: INTEL_VALID });
        core.set_shadow(shadow);
        core.smram = Smram { enabled: lsmm > LSMM_RAM, open: lsmm == LSMM_RAM };
        core.pci.set_hidden(Bdf::new(0, AGP_BRIDGE_DEVICE, 0), !agp);
        core.aperture = aperture;
        core.gtlb = gtlb;
        core.gtlb_epoch += 1;
    }
}

impl Device for Mch {
    fn name(&self) -> &'static str {
        "82815 GMCH"
    }

    fn config_written(&mut self, core: &mut Core) {
        self.follow_registers(core);
    }

    fn reset(&mut self, core: &mut Core) {
        *core.pci.cfg_mut(self.function) = config_space();
        *core.pci.cfg_mut(self.agp_bridge) = agp_bridge();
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
    fn the_capability_list_starts_with_what_the_chip_can_do() {
        let c = config_space();
        assert_eq!((c.data[0x34], c.read(CAPID, 4)), (CAPID as u8, 0xf104_a009));
        assert_eq!(c.read(bx::ACAPID, 4), 0x0020_0002);
    }

    #[test]
    fn a_smaller_aperture_gives_its_base_one_more_bit() {
        let mut c = config_space();
        c.write(bx::APBASE, 4, 0xe200_0000);
        assert_eq!(c.read(bx::APBASE, 4), 0xe000_0008);
        c.write(bx::APSIZE, 1, 0xff);
        update(&mut c);
        c.write(bx::APBASE, 4, 0xe200_0000);
        assert_eq!((c.read(bx::APBASE, 4), aperture_size(&c)), (0xe200_0008, 32 << 20));
    }

    #[test]
    fn locked_smram_hides_from_software_until_a_reset() {
        let mut c = config_space();
        c.write(DRP, 1, 0x99);
        c.write(SMRAM, 1, 0x0e);
        update(&mut c);
        c.write(SMRAM, 1, 0x04);
        c.write(DRP, 1, 0);
        assert_eq!((c.data[SMRAM], c.data[DRP]), (0x0e, 0x99));
        c.write(SMRAM, 1, 0);
        assert_eq!(c.data[SMRAM], 0x0a);
    }
}
