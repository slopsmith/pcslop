//! 3DNow! on NEON. Arithmetic runs with FPCR rounding to nearest and flushing
//! denormal inputs (`enter_three_d_now`), in FEAT_AFP mode for x86's NaN and
//! MIN/MAX rules.

use a64::{Fcm, Narrow, Size, V};
use x86::decode::Insn;
use x86::interp::three_d_now_op;

use super::{Emit, T_B};

const VT: V = V(18);

/// Whether the instruction's suffix byte names an operation.
pub(super) fn assigned(insn: &Insn) -> bool {
    three_d_now_op(insn.imm as u8, 0, 0).is_some()
}

/// Whether the operation depends on FPCR or changes FPSR.
pub(super) fn uses_fpu(insn: &Insn) -> bool {
    !matches!(insn.imm as u8, 0x0c | 0x0d | 0xa6 | 0xa7 | 0xb6 | 0xb7 | 0xbb | 0xbf)
}

impl Emit {
    /// The operation `suffix` on destination `d` and source `s`, into `d`;
    /// clobbers `s`.
    pub(super) fn three_d_now(&mut self, suffix: u8, d: V, s: V) {
        let a = &mut self.a;
        match suffix {
            0x0c => {
                a.shl_v(false, 32, d, s, 16);
                a.shr_v(false, true, 32, d, d, 16);
                a.scvtf_v(false, d, d);
            }
            0x0d => {
                // Exact as doubles; dropping the bits a single lacks truncates.
                a.sxtl_2d(d, s);
                a.scvtf_v(true, d, d);
                a.shr_v(true, false, 64, d, d, 29);
                a.shl_v(true, 64, d, d, 29);
                a.vec2(false, false, 1, 0b10110, d, d);
            }
            0x1c => {
                a.fcvtzs_4s(d, s);
                a.narrow(Narrow::Sqxtn, 1, d, d);
                a.zip(false, 1, false, d, d, d);
                a.shr_v(false, true, 32, d, d, 16);
            }
            0x1d => a.fcvtzs_4s(d, s),
            0x8a | 0x8e | 0xae => {
                a.uzp(false, 2, false, VT, d, s);
                a.uzp(false, 2, true, d, d, s);
                if suffix == 0x8e {
                    a.vec3(false, false, 2, 0b11010, s, VT, d);
                }
                a.vec3(false, false, if suffix == 0x8a { 2 } else { 0 }, 0b11010, d, VT, d);
                if suffix == 0x8e {
                    a.ins(2, d, 0, s, 0);
                }
            }
            0x90 => a.fcm_v(Fcm::Ge, false, d, d, s),
            0xa0 => a.fcm_v(Fcm::Gt, false, d, d, s),
            0xb0 => a.fcm_v(Fcm::Eq, false, d, d, s),
            0x94 => a.vec3(false, false, 2, 0b11110, d, d, s),
            0xa4 => a.vec3(false, false, 0, 0b11110, d, d, s),
            0x9a => a.vec3(false, false, 2, 0b11010, d, d, s),
            0xaa => a.vec3(false, false, 2, 0b11010, d, s, d),
            0x9e => a.vec3(false, false, 0, 0b11010, d, d, s),
            0xb4 => a.vec3(false, true, 0, 0b11011, d, d, s),
            0x96 | 0x97 => {
                a.movz(Size::W, T_B, 0x3f80, 1);
                a.fmov_sw(VT, T_B);
                if suffix == 0x96 {
                    a.fp2(false, 1, d, VT, s);
                } else {
                    a.fp1(false, 1, d, s);
                    a.fp1(false, 3, d, d);
                    a.fp2(false, 1, d, VT, d);
                    a.shr_v(false, false, 32, s, s, 31);
                    a.shl_v(false, 32, s, s, 31);
                    a.vec3(false, false, 2, 0b00011, d, d, s);
                }
                a.zip(false, 2, false, d, d, d);
            }
            // PFRCP and PFRSQRT are exact already, so refining them is a move.
            0xa6 | 0xa7 | 0xb6 => a.vec3(false, false, 2, 0b00011, d, s, s),
            0xb7 => {
                a.mull(true, 1, d, d, s);
                a.rshrn(16, d, d, 16);
            }
            0xbb => a.vec2(false, false, 2, 0b00000, d, s),
            0xbf => a.vec3(false, true, 0, 0b00010, d, d, s),
            _ => unreachable!("3DNow! suffix {suffix:#x} is not assigned"),
        }
        if matches!(suffix, 0x8a | 0x8e | 0x96 | 0x9a | 0x9e | 0xaa | 0xae | 0xb4) {
            // FMAX with itself flushes a denormal and keeps the rest. FPCR.FZ
            // would also flush what the interpreter rounds up to 2^-126.
            a.vec3(false, false, 0, 0b11110, d, d, d);
        }
        if matches!(suffix, 0x8a | 0x8e | 0x96 | 0x97 | 0x9a | 0x9e | 0xaa | 0xae | 0xb4) {
            // The largest finite magnitude, for negative and then for positive results.
            a.mvni_2s(VT, 0x80, 2);
            a.vec3(false, true, 2, 0b01101, d, d, VT);
            a.bic_imm_2s(VT, 0x80, 3);
            a.vec3(false, false, 2, 0b01101, d, d, VT);
        }
    }
}
