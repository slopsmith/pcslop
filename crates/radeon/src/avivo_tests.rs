use super::*;
use crate::NoBus;

fn write(r: &mut Radeon, reg: u32, v: u32) {
    r.mmio_write(reg, 4, v, &mut NoBus);
}

/// A card that shows 640x480 at 32 bits from VRAM offset 0x1000.
fn card() -> Radeon {
    let mut r = Radeon::new(Chip::Rv530, vec![0x55, 0xaa]);
    write(&mut r, D1CRTC_V_TOTAL, 524);
    write(&mut r, D1CRTC_V_BLANK_START_END, 480);
    write(&mut r, D1GRPH_CONTROL, 2);
    write(&mut r, D1GRPH_PITCH, 640);
    write(&mut r, D1MODE_VIEWPORT_SIZE, 640 << 16 | 480);
    write(&mut r, D1GRPH_PRIMARY_SURFACE_ADDRESS, 0x1000);
    write(&mut r, D1GRPH_ENABLE, 1);
    write(&mut r, D1CRTC_CONTROL, MASTER_EN);
    r
}

#[test]
fn the_first_crtc_scans_out_its_surface() {
    let mut r = card();
    r.vram_mut()[0x1000..0x1004].copy_from_slice(&0x0012_3456u32.to_le_bytes());
    r.vram_mut()[0x1000 + (2 * 640 + 3) * 4..][..4].copy_from_slice(&0x00ab_cdefu32.to_le_bytes());
    let mut out = Vec::new();
    assert_eq!(r.render(&mut out), Some((640, 480)));
    assert_eq!(out[0], 0x12_3456);
    write(&mut r, D1MODE_VIEWPORT_START, 3 << 16 | 2);
    r.render(&mut out);
    assert_eq!(out[0], 0xab_cdef, "the viewport must pan over the surface");
    write(&mut r, D1CRTC_BLANK_CONTROL, BLANK_DATA_EN);
    assert_eq!(r.render(&mut out), None);
}

#[test]
fn palette_writes_go_through_the_index_that_advances() {
    let mut r = card();
    write(&mut r, DC_LUT_RW_INDEX, 5);
    for v in [0x1200, 0x3400, 0x5600] {
        write(&mut r, DC_LUT_SEQ_COLOR, v);
    }
    write(&mut r, DC_LUT_30_COLOR, 0xab << 22 | 0xcd << 12 | 0xef << 2);
    assert_eq!(r.avivo_palette()[5..8], [0x12_3456, 0xab_cdef, 0]);
}

#[test]
fn a_flip_stays_pending_until_the_next_frame() {
    let mut r = card();
    r.set_time(10 * FRAME_NS);
    write(&mut r, D1GRPH_PRIMARY_SURFACE_ADDRESS, 0x20_0000);
    assert_ne!(r.mmio_read(D1GRPH_UPDATE, 4) & SURFACE_UPDATE_PENDING, 0);
    r.set_time(11 * FRAME_NS);
    assert_eq!(r.mmio_read(D1GRPH_UPDATE, 4) & SURFACE_UPDATE_PENDING, 0);
}

#[test]
fn a_vertical_blank_interrupts_until_acknowledged() {
    let mut r = card();
    write(&mut r, DXMODE_INT_MASK, D1_VBLANK_INT);
    r.set_time(10 * FRAME_NS);
    assert!(r.irq());
    assert_eq!(r.mmio_read(DISP_INTERRUPT_STATUS, 4), LB_D1_VBLANK_INTERRUPT);
    write(&mut r, D1MODE_VBLANK_STATUS, VBLANK_ACK);
    assert!(!r.irq());
    assert_eq!(r.mmio_read(DISP_INTERRUPT_STATUS, 4), 0);
    r.set_time(11 * FRAME_NS);
    assert!(r.irq());
}

fn i2c(r: &mut Radeon, line: u32, bytes: &[u8], receive: u32) -> u32 {
    write(r, DC_I2C_STATUS1, DC_I2C_EVENTS);
    write(r, DC_I2C_RESET, 1);
    for &b in bytes {
        write(r, DC_I2C_DATA, b as u32);
    }
    write(r, DC_I2C_CONTROL1, line << 16 | if receive > 0 { DC_I2C_RECEIVE } else { 0 });
    write(r, DC_I2C_CONTROL2, receive << 8);
    write(r, DC_I2C_STATUS1, DC_I2C_GO);
    r.mmio_read(DC_I2C_STATUS1, 4)
}

#[test]
fn the_i2c_engine_reads_the_edid_from_the_monitors_line_only() {
    let mut r = card();
    assert_eq!(i2c(&mut r, MONITOR_DDC, &[0xa0, 0x36], 0), I2C_DONE);
    assert_eq!(i2c(&mut r, MONITOR_DDC, &[0xa1], 4), I2C_DONE);
    let got: Vec<u8> = (0..4).map(|_| r.mmio_read(DC_I2C_DATA, 4) as u8).collect();
    assert_eq!(got, crate::ddc::edid(false)[0x36..0x3a]);
    assert_eq!(i2c(&mut r, MONITOR_DDC + 1, &[0xa0, 0], 0), I2C_NACK);
}
