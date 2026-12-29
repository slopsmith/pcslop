use super::*;
use crate::mem::Place;
use crate::pcie::*;
use crate::regs::{CLOCK_CNTL_DATA, CLOCK_CNTL_INDEX, PLL_CHIP_ID, WAIT_2D_3D_IDLE, WAIT_UNTIL};
use crate::{Chip, NoBus};

fn card() -> Radeon {
    Radeon::new(Chip::Rv530, vec![0x55, 0xaa])
}

fn mc(r: &mut Radeon, index: usize, v: u32) {
    r.mmio_write(MC_IND_INDEX, 4, index as u32 | MC_IND_WR_EN, &mut NoBus);
    r.mmio_write(MC_IND_DATA, 4, v, &mut NoBus);
}

fn pcie(r: &mut Radeon, index: usize, v: u32) {
    r.mmio_write(PCIE_INDEX, 4, index as u32, &mut NoBus);
    r.mmio_write(PCIE_DATA, 4, v, &mut NoBus);
}

#[test]
fn memory_controller_writes_need_their_enable_bit() {
    let mut r = card();
    mc(&mut r, MC_FB_LOCATION, 0x1fff_1000);
    r.mmio_write(MC_IND_INDEX, 4, MC_FB_LOCATION as u32, &mut NoBus);
    r.mmio_write(MC_IND_DATA, 4, 0, &mut NoBus);
    assert_eq!(r.mmio_read(MC_IND_DATA, 4), 0x1fff_1000);
    r.mmio_write(MC_IND_INDEX, 4, MC_STATUS as u32, &mut NoBus);
    assert_eq!(r.mmio_read(MC_IND_DATA, 4), MC_STATUS_IDLE);
}

#[test]
fn the_gart_maps_pages_through_its_table_in_vram() {
    let mut r = card();
    mc(&mut r, MC_FB_LOCATION, 0x1fff_1000);
    pcie(&mut r, PCIE_TX_GART_BASE, 0x1010_0000);
    pcie(&mut r, PCIE_TX_GART_START_LO, 0x2000_0000);
    pcie(&mut r, PCIE_TX_GART_END_LO, 0x2000_3000);
    r.vram_mut()[0x10_0008..0x10_000c].copy_from_slice(&(0x0765_4000u32 >> 8 | 0xc).to_le_bytes());
    let bus = |r: &Radeon, addr| match r.mc_place(&mut NoBus, addr) {
        Place::Bus(a) => Some(a),
        _ => None,
    };
    assert_eq!(bus(&r, 0x2000_2123), Some(0x2000_2123), "the GART is off");
    pcie(&mut r, PCIE_TX_GART_CNTL, GART_EN | GART_INVALIDATE);
    assert_eq!(r.mmio_read(PCIE_DATA, 4), GART_EN, "an invalidation must end at once");
    assert_eq!(bus(&r, 0x2000_2123), Some(0x0765_4123));
    assert!(r.surface_vram(0x2000_3fff).is_none() && r.surface_vram(0x2000_4000).is_some());
    assert!(matches!(r.mc_place(&mut NoBus, 0x1010_0008), Place::Vram(0x10_0008)));
}

#[test]
fn apples_driver_finds_the_chip_and_its_idle_engines() {
    let mut r = card();
    r.mmio_write(CLOCK_CNTL_INDEX, 4, PLL_CHIP_ID as u32, &mut NoBus);
    assert_eq!(r.mmio_read(CLOCK_CNTL_DATA, 4), u16::from_le_bytes([r.config[2], r.config[3]]) as u32);
    assert_eq!(r.mmio_read(WAIT_UNTIL, 4), WAIT_2D_3D_IDLE);
}

#[test]
fn a_gart_that_ends_at_4_gib_reaches_up_to_the_last_page() {
    let mut r = card();
    mc(&mut r, MC_FB_LOCATION, 0xcfff_c000);
    pcie(&mut r, PCIE_TX_GART_BASE, 0xcff4_0000);
    pcie(&mut r, PCIE_TX_GART_START_LO, 0xd000_0000);
    pcie(&mut r, PCIE_TX_GART_END_LO, 0);
    pcie(&mut r, PCIE_TX_GART_END_HI, 1);
    pcie(&mut r, PCIE_TX_GART_CNTL, GART_EN);
    r.vram_mut()[0x0fff_fffc..].copy_from_slice(&(0x0765_4000u32 >> 8 | 0xc).to_le_bytes());
    assert_eq!(r.mc_place(&mut NoBus, 0xffff_f123), Place::Bus(0x0765_4123));
    assert!(r.surface_vram(0xd000_0000).is_none());
    assert_eq!(r.gart_table(), Some((0x0ff4_0000, 0x1000_0000)));
}
