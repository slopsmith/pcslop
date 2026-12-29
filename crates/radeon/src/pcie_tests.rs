use super::*;
use crate::NoBus;
use crate::regs::{AGP_BASE, MC_AGP_LOCATION, MC_FB_LOCATION, MSI_REARM, MSI_REARM_EN};

fn card(chip: Chip) -> Radeon {
    let mut r = Radeon::new(chip, vec![0x55, 0xaa]);
    r.mmio_write(MC_FB_LOCATION, 4, 0xd7ff_d000, &mut NoBus);
    for (index, v) in [(PCIE_TX_GART_BASE, 0xd010_0000), (PCIE_TX_GART_START_LO, 0x2000_0000), (PCIE_TX_GART_END_LO, 0x2000_3000), (PCIE_TX_GART_CNTL, GART_EN)] {
        r.mmio_write(PCIE_INDEX, 4, index as u32, &mut NoBus);
        r.mmio_write(PCIE_DATA, 4, v, &mut NoBus);
    }
    r.vram_mut()[0x10_0008..0x10_000c].copy_from_slice(&(0x0765_4000u32 >> 8 | 0xc).to_le_bytes());
    r
}

#[test]
fn the_x300_has_the_r300s_memory_controller_and_a_pci_express_gart() {
    let mut r = card(Chip::Rv370);
    assert_eq!(r.mc_place(&mut NoBus, 0x2000_2123), Place::Bus(0x0765_4123));
    assert_eq!(r.mc_place(&mut NoBus, 0xd010_0008), Place::Vram(0x10_0008));
    assert_eq!((r.surface_vram(0x2000_3fff), r.surface_vram(0xd000_0040)), (None, Some(0x40)));
    r.mmio_write(MC_AGP_LOCATION, 4, 0xe3ff_e000, &mut NoBus);
    r.mmio_write(AGP_BASE, 4, 0x1000_0000, &mut NoBus);
    assert_eq!(r.mc_place(&mut NoBus, 0xe000_0010), Place::Bus(0x1000_0010));
    r.mmio_write(MSI_REARM_EN, 4, MSI_REARM, &mut NoBus);
    assert!(r.msi_rearmed);
}

#[test]
fn the_9700_has_no_pci_express_block() {
    let r = card(Chip::R300);
    assert_eq!((r.gart_range(), r.mc_place(&mut NoBus, 0x2000_2123)), (None, Place::Bus(0x2000_2123)));
}
