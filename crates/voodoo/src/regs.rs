//! Register numbers (byte offset / 4) and small helpers for bit fields.
//! The layout follows MAME's `voodoo_regs.h`, by Aaron Giles (BSD-3-Clause).

#![allow(dead_code)]

macro_rules! regs {
    ($($name:ident = $off:expr;)*) => { $(pub const $name: usize = $off / 4;)* };
}

regs! {
    STATUS = 0x000;
    INTR_CTRL = 0x004;
    VERTEX_AX = 0x008;
    VERTEX_AY = 0x00c;
    VERTEX_BX = 0x010;
    VERTEX_BY = 0x014;
    VERTEX_CX = 0x018;
    VERTEX_CY = 0x01c;
    START_R = 0x020;
    START_G = 0x024;
    START_B = 0x028;
    START_Z = 0x02c;
    START_A = 0x030;
    START_S = 0x034;
    START_T = 0x038;
    START_W = 0x03c;
    DR_DX = 0x040;
    DG_DX = 0x044;
    DB_DX = 0x048;
    DZ_DX = 0x04c;
    DA_DX = 0x050;
    DS_DX = 0x054;
    DT_DX = 0x058;
    DW_DX = 0x05c;
    DR_DY = 0x060;
    DG_DY = 0x064;
    DB_DY = 0x068;
    DZ_DY = 0x06c;
    DA_DY = 0x070;
    DS_DY = 0x074;
    DT_DY = 0x078;
    DW_DY = 0x07c;
    TRIANGLE_CMD = 0x080;
    FVERTEX_AX = 0x088;
    FVERTEX_CY = 0x09c;
    FSTART_R = 0x0a0;
    FSTART_S = 0x0b4;
    FSTART_W = 0x0bc;
    FDW_DY = 0x0fc;
    FTRIANGLE_CMD = 0x100;
    FBZ_COLOR_PATH = 0x104;
    FOG_MODE = 0x108;
    ALPHA_MODE = 0x10c;
    FBZ_MODE = 0x110;
    LFB_MODE = 0x114;
    CLIP_LEFT_RIGHT = 0x118;
    CLIP_LOW_Y_HIGH_Y = 0x11c;
    NOP_CMD = 0x120;
    FASTFILL_CMD = 0x124;
    SWAPBUFFER_CMD = 0x128;
    FOG_COLOR = 0x12c;
    ZA_COLOR = 0x130;
    CHROMA_KEY = 0x134;
    CHROMA_RANGE = 0x138;
    USER_INTR_CMD = 0x13c;
    STIPPLE = 0x140;
    COLOR0 = 0x144;
    COLOR1 = 0x148;
    FBI_PIXELS_IN = 0x14c;
    FBI_CHROMA_FAIL = 0x150;
    FBI_ZFUNC_FAIL = 0x154;
    FBI_AFUNC_FAIL = 0x158;
    FBI_PIXELS_OUT = 0x15c;
    FOG_TABLE = 0x160;
    CMDFIFO_BASE_ADDR = 0x1e0;
    CMDFIFO_BUMP = 0x1e4;
    CMDFIFO_RD_PTR = 0x1e8;
    CMDFIFO_AMIN = 0x1ec;
    CMDFIFO_AMAX = 0x1f0;
    CMDFIFO_DEPTH = 0x1f4;
    CMDFIFO_HOLES = 0x1f8;
    FBI_INIT4 = 0x200;
    V_RETRACE = 0x204;
    BACK_PORCH = 0x208;
    VIDEO_DIMENSIONS = 0x20c;
    FBI_INIT0 = 0x210;
    FBI_INIT1 = 0x214;
    FBI_INIT2 = 0x218;
    FBI_INIT3 = 0x21c;
    H_SYNC = 0x220;
    V_SYNC = 0x224;
    CLUT_DATA = 0x228;
    DAC_DATA = 0x22c;
    BORDER_COLOR = 0x23c;
    HV_RETRACE = 0x240;
    FBI_INIT5 = 0x244;
    FBI_INIT6 = 0x248;
    FBI_INIT7 = 0x24c;
    FBI_SWAP_HISTORY = 0x258;
    FBI_TRIANGLES_OUT = 0x25c;
    S_SETUP_MODE = 0x260;
    S_VX = 0x264;
    S_VY = 0x268;
    S_ARGB = 0x26c;
    S_RED = 0x270;
    S_GREEN = 0x274;
    S_BLUE = 0x278;
    S_ALPHA = 0x27c;
    S_VZ = 0x280;
    S_WB = 0x284;
    S_W_TMU0 = 0x288;
    S_S_W0 = 0x28c;
    S_T_W0 = 0x290;
    S_W_TMU1 = 0x294;
    S_S_W1 = 0x298;
    S_T_W1 = 0x29c;
    S_DRAW_TRI_CMD = 0x2a0;
    S_BEGIN_TRI_CMD = 0x2a4;
    BLT_SRC_BASE_ADDR = 0x2c0;
    BLT_DST_BASE_ADDR = 0x2c4;
    BLT_XY_STRIDES = 0x2c8;
    BLT_SRC_CHROMA_RANGE = 0x2cc;
    BLT_DST_CHROMA_RANGE = 0x2d0;
    BLT_CLIP_X = 0x2d4;
    BLT_CLIP_Y = 0x2d8;
    BLT_SRC_XY = 0x2e0;
    BLT_DST_XY = 0x2e4;
    BLT_SIZE = 0x2e8;
    BLT_ROP = 0x2ec;
    BLT_COLOR = 0x2f0;
    BLT_COMMAND = 0x2f8;
    BLT_DATA = 0x2fc;
    TEXTURE_MODE = 0x300;
    T_LOD = 0x304;
    T_DETAIL = 0x308;
    TEX_BASE_ADDR = 0x30c;
    TEX_BASE_ADDR_1 = 0x310;
    TEX_BASE_ADDR_2 = 0x314;
    TEX_BASE_ADDR_3_8 = 0x318;
    TREX_INIT0 = 0x31c;
    TREX_INIT1 = 0x320;
    NCC_TABLE = 0x324;
    NCC_TABLE_LAST = 0x380;
}

pub const CHIP_FBI: u32 = 1;
pub const CHIP_TMU0: u32 = 2;
pub const CHIP_TMU1: u32 = 4;

/// `n` bits of `v` from bit `lo`.
#[inline(always)]
pub const fn bits(v: u32, lo: u32, n: u32) -> u32 {
    (v >> lo) & ((1 << n) - 1)
}

#[inline(always)]
pub const fn bit(v: u32, n: u32) -> bool {
    v >> n & 1 != 0
}

/// The low `n` bits of `v`, sign-extended.
#[inline(always)]
pub const fn sext(v: u32, n: u32) -> i32 {
    ((v << (32 - n)) as i32) >> (32 - n)
}

/// Whether writes to `reg` go through the FIFO with the drawing commands.
/// The rest take effect at once.
pub fn is_queued(reg: usize) -> bool {
    !matches!(reg, INTR_CTRL | CMDFIFO_BASE_ADDR..=CMDFIFO_HOLES | FBI_INIT4..=FBI_INIT7)
}

/// How many bits of `reg` the chip keeps.
pub fn width(reg: usize) -> u32 {
    match reg {
        FBZ_COLOR_PATH => 30,
        FOG_MODE => 8,
        FBZ_MODE => 22,
        LFB_MODE => 17,
        CLIP_LEFT_RIGHT | CLIP_LOW_Y_HIGH_Y | BLT_XY_STRIDES | FBI_INIT7 => 28,
        CMDFIFO_BASE_ADDR | BLT_CLIP_X | BLT_CLIP_Y => 26,
        BACK_PORCH => 25,
        BLT_SRC_XY | VIDEO_DIMENSIONS => 27,
        FBI_INIT0 | FBI_INIT6 => 31,
        S_SETUP_MODE => 20,
        BLT_SRC_BASE_ADDR | BLT_DST_BASE_ADDR => 22,
        BLT_ROP => 16,
        TEX_BASE_ADDR..=TEX_BASE_ADDR_3_8 => 19,
        _ => 32,
    }
}

/// The register a triangle register number stands for in the alternate map,
/// which groups each parameter with its gradients.
pub fn remapped(reg: usize) -> usize {
    const GROUPS: [usize; 8] = [START_R, START_G, START_B, START_Z, START_A, START_S, START_T, START_W];
    let (half, n) = (reg & 0x20, reg & 0x1f);
    if reg >= 0x40 || n < 8 {
        return reg;
    }
    let (param, part) = ((n - 8) / 3, (n - 8) % 3);
    half + GROUPS[param] + part * (DR_DX - START_R)
}

fn fixed(data: u32, frac: i32) -> (u64, i32) {
    let shift = (data >> 23 & 0xff) as i32 - 127 - 23 + frac;
    ((data & 0x7f_ffff | 0x80_0000) as u64, shift)
}

/// An IEEE single as fixed point with `frac` fraction bits, rounded towards
/// zero as the chip's input converter does.
pub fn float_to_i32(data: u32, frac: i32) -> i32 {
    let (m, shift) = fixed(data, frac);
    let v = match shift {
        i32::MIN..=-32 => 0,
        -31..=-1 => (m >> -shift) as i32,
        0..=31 => (m as u32).wrapping_shl(shift as u32) as i32,
        _ => i32::MAX,
    };
    if data >> 31 != 0 { v.wrapping_neg() } else { v }
}

/// [`float_to_i32`] with a 64-bit result.
pub fn float_to_i64(data: u32, frac: i32) -> i64 {
    let (m, shift) = fixed(data, frac);
    let v = match shift {
        i32::MIN..=-64 => 0,
        -63..=-1 => (m >> -shift) as i64,
        0..=63 => m.wrapping_shl(shift as u32) as i64,
        _ => i64::MAX,
    };
    if data >> 31 != 0 { v.wrapping_neg() } else { v }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_alternate_map_groups_each_parameter_with_its_gradients() {
        assert_eq!([8, 9, 10, 11].map(remapped), [START_R, DR_DX, DR_DY, START_G]);
        assert_eq!([0x1d, 0x1e, 0x1f].map(remapped), [START_W, DW_DX, DW_DY]);
        assert_eq!(remapped(0x28), FSTART_R);
        assert_eq!(remapped(0x3f), FDW_DY);
        assert_eq!([2, 0x20, 0x44].map(remapped), [2, 0x20, 0x44]);
    }

    #[test]
    fn floats_become_fixed_point() {
        assert_eq!(float_to_i32(1.5f32.to_bits(), 4), 24);
        assert_eq!(float_to_i32((-1.5f32).to_bits(), 12), -6144);
        assert_eq!(float_to_i32(0f32.to_bits(), 12), 0);
        assert_eq!(float_to_i64(256f32.to_bits(), 32), 256 << 32);
        assert_eq!(float_to_i64((-0.5f32).to_bits(), 32), -(1 << 31));
    }
}
