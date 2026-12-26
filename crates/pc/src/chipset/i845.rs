//! The Intel 82845 memory controller hub and its AGP bridge. Register
//! offsets follow the 845G GMCH datasheet (290746), whose host bridge
//! matches the 82845's.

use crate::agp::{Aperture, INTEL_VALID};
use crate::core::{Core, Smram, shadow_from_pam};
use crate::device::Device;
use crate::pci::{self, BarKind, CAP_AGP, ConfigSpace, bx};

const AGPM: usize = 0x51;
/// AGPM: Aperture Access Global Enable.
const APEN: u8 = 1 << 1;
const DRB: usize = 0x60;
/// Each DRAM row boundary counts 32 MiB units.
const DRB_SHIFT: u32 = 25;
const PAM0: usize = 0x90;
const PAM_REGISTERS: usize = 7;
const SMRAM: usize = 0x9d;
/// SMRAM: SMM space open, so A0000-BFFFF reaches RAM outside SMM.
const D_OPEN: u8 = 1 << 6;
const G_SMRAME: u8 = 1 << 3;
const ESMRAMC: usize = 0x9e;

/// The host bridge, 8086:1A30, with `ram_bytes` in its row boundaries.
pub(crate) fn config_space(ram_bytes: u32) -> ConfigSpace {
    let mut c = ConfigSpace::new(0x8086, 0x1a30, 0x06_00_00, 0x04, 0x00);
    c.set16(0x04, 0x0006);
    c.data[0x06] = 0x90;
    c.writable[0x2c..0x30].fill(0xff);
    c.add_bar(0, BarKind::MemPrefetch, 4 << 20);
    let cap = c.add_capability(bx::ACAPID, CAP_AGP);
    c.data[cap + 2] = 0x20;
    c.set32(bx::AGPSTAT, 0x1f00_0217);
    c.lock(bx::ACAPID, 8);
    c.set_mask32(bx::AGPCMD, 0x0000_0337);
    c.set_mask32(bx::AGPCTRL, 0x0000_0080);
    c.writable[bx::APSIZE] = 0x3f;
    c.lock(bx::APSIZE + 1, 3);
    c.set_mask32(bx::ATTBASE, 0xffff_f000);
    let rows = (ram_bytes >> DRB_SHIFT).clamp(1, 0xff) as u8;
    c.data[DRB..DRB + 4].fill(rows);
    c.data[SMRAM] = 0x02;
    c.writable[SMRAM] = 0x78;
    c.data[ESMRAMC] = 0x38;
    pci::i440bx_update(&mut c);
    c
}

/// The PCI-to-AGP bridge, 8086:1A31.
pub(crate) fn agp_bridge() -> ConfigSpace {
    let mut c = pci::i440bx_agp_bridge();
    c.set16(0x02, 0x1a31);
    c.data[0x08] = 0x04;
    c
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
        let host = core.pci.cfg(self.function);
        let shadow = shadow_from_pam(&host.data[PAM0..PAM0 + PAM_REGISTERS]);
        let smram = Smram { enabled: host.data[SMRAM] & G_SMRAME != 0, open: host.data[SMRAM] & D_OPEN != 0 };
        let gtlb = host.read(bx::AGPCTRL, 4) & bx::GTLB_ENABLE != 0;
        let size = 0x1000_0000u32 >> (host.data[bx::APSIZE] & 0x3f).count_ones();
        let attbase = host.read(bx::ATTBASE, 4) & !0xfff;
        let aperture = host.mem_bar(0).filter(|_| host.data[AGPM] & APEN != 0).map(|base| Aperture { base, size, attbase, valid: INTEL_VALID });
        core.set_shadow(shadow);
        core.smram = smram;
        core.aperture = aperture;
        core.gtlb = gtlb;
        core.gtlb_epoch += 1;
    }
}

impl Device for Mch {
    fn name(&self) -> &'static str {
        "82845 MCH"
    }

    fn config_written(&mut self, core: &mut Core) {
        pci::i440bx_update(core.pci.cfg_mut(self.function));
        self.follow_registers(core);
    }

    fn reset(&mut self, core: &mut Core) {
        *core.pci.cfg_mut(self.function) = config_space(core.mem.ram.len() as u32);
        *core.pci.cfg_mut(self.agp_bridge) = agp_bridge();
        self.follow_registers(core);
    }

    fn loaded(&mut self, core: &mut Core) {
        pci::i440bx_update(core.pci.cfg_mut(self.function));
        self.follow_registers(core);
    }
}
