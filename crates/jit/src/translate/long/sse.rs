//! SSE to SSE3 for 64-bit code, with XMM0..15 in v16..v31 all the time. The
//! operations and the reasons for them are those of `super::super::sse`.

use a64::{Cond, Fcm, Label, Logic, Narrow, Shift, Size, V, Width};
use x86::decode::Insn;

use super::super::simd_three;
use super::super::sse::{F2, F3, NP, P66, prefix};
use super::{AF_AUX, Emit, Mem, PF_RESULT, STATE, Step, T_A, T_B, T_C, T_D, ZR, flags, guest_reg};
use crate::state::{self, long};

const XB: V = V(1);
const XR: V = V(2);
const XT: V = V(3);

const fn xmm(n: usize) -> V {
    V(16 + n as u8)
}

pub fn is_sse(insn: &Insn) -> bool {
    !matches!(insn.op, 0x152 | 0x153 | 0x200..=0x3ff) && super::super::sse::is_sse(insn)
}

impl Emit {
    pub(super) fn vmov(&mut self, d: V, s: V) {
        if d != s {
            self.a.vec3(true, false, 2, 0b00011, d, s, s);
        }
    }

    fn vzero(&mut self, d: V) {
        self.a.vec3(true, true, 0, 0b00011, d, d, d);
    }

    fn vload(&mut self, bytes: u32, d: V, m: Mem) {
        let (base, off) = self.near(m, bytes as i64);
        self.a.ldst_v(true, bytes.trailing_zeros(), d, base, off);
    }

    fn vstore(&mut self, bytes: u32, s: V, m: Mem) {
        self.stored = true;
        let (base, off) = self.near(m, bytes as i64);
        self.a.ldst_v(false, bytes.trailing_zeros(), s, base, off);
    }

    /// `m` after a check that it is aligned to 16 bytes.
    fn aligned(&mut self, m: Mem, bail: Label) -> Mem {
        let base = self.address(m);
        self.logic(Logic::And, Size::W, T_B, base, 15);
        self.a.cbnz(Size::W, T_B, bail);
        Mem { base, disp: 0 }
    }

    /// The operand ModRM names: its register, or `bytes` of memory in XB,
    /// which must be aligned when they are 16 and `aligned` is set.
    fn vsrc(&mut self, insn: &Insn, m: Option<Mem>, bytes: u32, aligned: bool, bail: Label) -> V {
        let Some(m) = m else { return xmm(insn.rm()) };
        let m = if aligned && bytes == 16 { self.aligned(m, bail) } else { m };
        self.vload(bytes, XB, m);
        XB
    }

    /// Branches to `bail` unless SSE instructions may run, and arithmetic ones
    /// with `arith`.
    fn check_sse(&mut self, arith: bool, bail: Label) {
        let need = if arith { 2 } else { 1 };
        if self.sse_checked & need == 0 {
            self.a.ldr(Width::W, T_A, STATE, if arith { long::SSE_FP_OK } else { long::SSE_OK } as i32);
            self.a.cbz(Size::W, T_A, bail);
            self.sse_checked |= if arith { 3 } else { 1 };
        }
    }

    /// LDMXCSR that keeps the control bits, which FPCR and other state follow,
    /// and STMXCSR.
    pub(super) fn mxcsr(&mut self, insn: &Insn) -> Step {
        let Some(m) = insn.mem else { return Step::Unsupported };
        let Some(m) = self.ea(insn, &m) else { return Step::Unsupported };
        let bail = self.bail();
        self.check_sse(false, bail);
        if insn.ext() == 2 {
            self.load(Width::W, T_A, m);
            self.a.ldr(Width::W, T_B, STATE, state::MXCSR as i32);
            self.a.eor(Size::W, T_B, T_B, T_A);
            self.a.lsr_imm(Size::W, T_B, T_B, 6);
            self.a.cbnz(Size::W, T_B, bail);
            self.a.str(Width::W, T_A, STATE, state::MXCSR as i32);
            self.a.str(Width::W, ZR, STATE, state::FPSR as i32);
            self.a.msr(a64::sysreg::FPSR, ZR);
            return Step::Next;
        }
        self.a.mrs(T_A, a64::sysreg::FPSR);
        self.a.ldr(Width::W, T_B, STATE, state::FPSR as i32);
        self.a.orr(Size::W, T_A, T_A, T_B);
        self.a.ldr(Width::W, T_B, STATE, state::MXCSR as i32);
        for (bit, to) in [(0, 0), (1, 2), (2, 3), (3, 4), (4, 5)] {
            self.a.ubfx(Size::W, T_C, T_A, bit, 1);
            self.a.logic_shift(Logic::Orr, false, Size::W, T_B, T_B, T_C, Shift::Lsl, to);
        }
        self.store(Width::W, T_B, m);
        Step::Next
    }

    pub(super) fn sse(&mut self, insn: &Insn) -> Step {
        let pfx = prefix(insn);
        let (op, reg, rm) = (insn.op, insn.reg(), insn.rm());
        let (d, scalar) = (xmm(reg), pfx >= F3);
        let double = pfx == P66 || pfx == F2;
        let m = match insn.mem {
            Some(m) => {
                let Some(m) = self.ea(insn, &m) else { return Step::Unsupported };
                Some(m)
            }
            None => None,
        };
        let bail = self.bail();
        let arith = super::super::sse::is_arith(op);
        self.check_sse(arith, bail);
        let scalar_bytes = if double { 8 } else { 4 };
        let fp_bytes = if scalar { scalar_bytes } else { 16 };
        let wide = if insn.op64 { Size::X } else { Size::W };
        match (op, pfx) {
            (0x150, _) => {
                let g = guest_reg(reg);
                self.a.fmov_xd(T_A, xmm(rm));
                self.a.ins(3, XT, 0, xmm(rm), 1);
                self.a.fmov_xd(T_B, XT);
                if pfx == P66 {
                    self.a.lsr_imm(Size::X, T_A, T_A, 63);
                    self.a.lsr_imm(Size::X, T_B, T_B, 63);
                    self.a.logic_shift(Logic::Orr, false, Size::W, g, T_A, T_B, Shift::Lsl, 1);
                } else {
                    self.a.ubfx(Size::X, T_D, T_A, 31, 1);
                    for (src, bit, at) in [(T_A, 63, 1), (T_B, 31, 2), (T_B, 63, 3)] {
                        self.a.ubfx(Size::X, T_C, src, bit, 1);
                        self.a.logic_shift(Logic::Orr, false, Size::W, T_D, T_D, T_C, Shift::Lsl, at);
                    }
                    self.a.mov(Size::W, g, T_D);
                }
            }
            (0x110, NP | P66) | (0x128, _) | (0x16f, _) | (0x1f0, _) => {
                let aligned = !matches!(op, 0x110 | 0x1f0) && !(op == 0x16f && pfx == F3);
                match m {
                    Some(m) => {
                        let m = if aligned { self.aligned(m, bail) } else { m };
                        self.vload(16, d, m);
                    }
                    None => self.vmov(d, xmm(rm)),
                }
            }
            (0x111, NP | P66) | (0x129, _) | (0x12b, _) | (0x17f, _) | (0x1e7, _) => match m {
                Some(m) => {
                    let m = if op == 0x111 || (op == 0x17f && pfx == F3) { m } else { self.aligned(m, bail) };
                    self.vstore(16, d, m);
                }
                None => self.vmov(xmm(rm), d),
            },
            (0x110, _) => match m {
                Some(m) => self.vload(scalar_bytes, d, m),
                None => self.a.ins(scalar_bytes.trailing_zeros(), d, 0, xmm(rm), 0),
            },
            (0x111, _) => match m {
                Some(m) => self.vstore(scalar_bytes, d, m),
                None => self.a.ins(scalar_bytes.trailing_zeros(), xmm(rm), 0, d, 0),
            },
            (0x112, F2) => {
                let s = self.vsrc(insn, m, 8, false, bail);
                self.a.zip(true, 3, false, d, s, s);
            }
            (0x112 | 0x116, F3) => {
                let s = self.vsrc(insn, m, 16, true, bail);
                let odd = (op == 0x116) as u32;
                for i in 0..4 {
                    self.a.ins(2, XR, i, s, (i & !1) | odd);
                }
                self.vmov(d, XR);
            }
            (0x112 | 0x116, _) => {
                let lane = (op == 0x116) as u32;
                match m {
                    Some(m) => {
                        self.vload(8, XB, m);
                        self.a.ins(3, d, lane, XB, 0);
                    }
                    None => self.a.ins(3, d, lane, xmm(rm), 1 - lane),
                }
            }
            (0x113 | 0x117, _) => {
                let Some(m) = m else { return Step::Unsupported };
                let s = if op == 0x117 {
                    self.a.ins(3, XT, 0, d, 1);
                    XT
                } else {
                    d
                };
                self.vstore(8, s, m);
            }
            (0x114 | 0x115, _) => {
                let s = self.vsrc(insn, m, 16, true, bail);
                self.a.zip(true, if double { 3 } else { 2 }, op == 0x115, d, d, s);
            }
            (0x154..=0x157, _) | (0x1db | 0x1df | 0x1eb | 0x1ef, _) => {
                let s = self.vsrc(insn, m, 16, true, bail);
                match op {
                    0x154 | 0x1db => self.a.vec3(true, false, 0, 0b00011, d, d, s),
                    0x155 | 0x1df => self.a.vec3(true, false, 1, 0b00011, d, s, d),
                    0x156 | 0x1eb => self.a.vec3(true, false, 2, 0b00011, d, d, s),
                    _ => self.a.vec3(true, true, 0, 0b00011, d, d, s),
                }
            }
            (0x1c6, _) => {
                let s = self.vsrc(insn, m, 16, true, bail);
                let imm = insn.imm;
                if double {
                    self.a.ins(3, XR, 0, d, imm & 1);
                    self.a.ins(3, XR, 1, s, (imm >> 1) & 1);
                } else {
                    for i in 0..4 {
                        self.a.ins(2, XR, i, if i < 2 { d } else { s }, (imm >> (2 * i)) & 3);
                    }
                }
                self.vmov(d, XR);
            }
            (0x170, P66) => {
                let s = self.vsrc(insn, m, 16, true, bail);
                for i in 0..4 {
                    self.a.ins(2, XR, i, s, (insn.imm >> (2 * i)) & 3);
                }
                self.vmov(d, XR);
            }
            (0x171..=0x173, _) => {
                let (x, n) = (xmm(rm), insn.imm & 0xff);
                let esize = 16 << (op - 0x171);
                match (op, insn.ext()) {
                    (0x173, 3 | 7) if n >= 16 => self.vzero(x),
                    (0x173, 3 | 7) if n > 0 => {
                        self.vzero(XT);
                        if insn.ext() == 3 { self.a.ext(x, x, XT, n) } else { self.a.ext(x, XT, x, 16 - n) }
                    }
                    (_, 2 | 6) if n >= esize => self.vzero(x),
                    (_, 6) if n > 0 => self.a.shl_v(true, esize, x, x, n),
                    (_, 2) if n > 0 => self.a.shr_v(true, false, esize, x, x, n),
                    (_, 4) if n > 0 => self.a.shr_v(true, true, esize, x, x, n.min(esize)),
                    _ => {}
                }
            }
            (0x1d1..=0x1d3 | 0x1e1 | 0x1e2 | 0x1f1..=0x1f3, _) => {
                let (esize, log) = match op & 3 {
                    1 => (16, 4),
                    2 => (32, 5),
                    _ => (64, 6),
                };
                let (right, arith) = (op < 0x1f0, op & 0xf0 == 0xe0);
                let s = self.vsrc(insn, m, 16, true, bail);
                self.a.fmov_xd(T_C, s);
                let small = self.a.label();
                self.a.lsr_imm(Size::X, T_D, T_C, log);
                self.a.cbz(Size::X, T_D, small);
                self.a.movz(Size::W, T_C, esize, 0);
                self.a.bind(small);
                if right {
                    self.a.neg(Size::W, T_C, T_C);
                }
                self.logic(Logic::And, Size::W, T_C, T_C, 0xff);
                if esize == 16 {
                    self.a.logic_shift(Logic::Orr, false, Size::W, T_C, T_C, T_C, Shift::Lsl, 16);
                }
                if esize <= 32 {
                    self.a.logic_shift(Logic::Orr, false, Size::X, T_C, T_C, T_C, Shift::Lsl, 32);
                }
                self.a.fmov_dx(XT, T_C);
                self.a.ins(3, XT, 1, XT, 0);
                self.a.vec3(true, !arith, log - 3, 0b01000, d, d, XT);
            }
            (0x1c4, _) => {
                let g = match m {
                    Some(m) => {
                        self.load(Width::H, T_A, m);
                        T_A
                    }
                    None => guest_reg(rm),
                };
                self.a.ins_h(d, insn.imm & 7, g);
            }
            (0x1c5, _) => self.a.umov_h(guest_reg(reg), xmm(rm), insn.imm & 7),
            (0x1d7, _) => {
                self.a.shr_v(true, false, 8, XR, xmm(rm), 7);
                self.a.usra(true, 16, XR, XR, 7);
                self.a.usra(true, 32, XR, XR, 14);
                self.a.usra(true, 64, XR, XR, 28);
                self.a.umov_b(T_A, XR, 0);
                self.a.umov_b(T_B, XR, 8);
                self.a.logic_shift(Logic::Orr, false, Size::W, guest_reg(reg), T_A, T_B, Shift::Lsl, 8);
            }
            (_, P66) if matches!(op, 0x160..=0x16d | 0x1d4 | 0x1fb | 0x1e4 | 0x1e5 | 0x1f4..=0x1f6) || simd_three(op).is_some() => {
                let s = self.vsrc(insn, m, 16, true, bail);
                self.sse_int(op, d, s);
            }
            (0x16e, _) => match (m, insn.op64) {
                (Some(m), op64) => self.vload(if op64 { 8 } else { 4 }, d, m),
                (None, true) => self.a.fmov_dx(d, guest_reg(rm)),
                (None, false) => self.a.fmov_sw(d, guest_reg(rm)),
            },
            (0x17e, P66) => match (m, insn.op64) {
                (Some(m), op64) => self.vstore(if op64 { 8 } else { 4 }, d, m),
                (None, true) => self.a.fmov_xd(guest_reg(rm), d),
                (None, false) => self.a.fmov_ws(guest_reg(rm), d),
            },
            (0x17e, _) => match m {
                Some(m) => self.vload(8, d, m),
                None => self.low_half(d, xmm(rm)),
            },
            (0x1d6, _) => match m {
                Some(m) => self.vstore(8, d, m),
                None => self.low_half(xmm(rm), d),
            },
            (0x158 | 0x159 | 0x15c | 0x15e | 0x15d | 0x15f, _) => {
                let s = self.vsrc(insn, m, fp_bytes, true, bail);
                let (u, size, opc, sop) = match op {
                    0x158 => (false, 0, 0b11010, 2),
                    0x15c => (false, 2, 0b11010, 3),
                    0x159 => (true, 0, 0b11011, 0),
                    0x15e => (true, 0, 0b11111, 1),
                    0x15d => (false, 2, 0b11110, 5),
                    _ => (false, 0, 0b11110, 4),
                };
                if scalar {
                    self.a.fp2(double, sop, XR, d, s);
                    self.low_lane(d, double);
                } else {
                    self.a.vec3(true, u, size | double as u32, opc, d, d, s);
                }
            }
            (0x17c, _) => {
                let s = self.vsrc(insn, m, 16, true, bail);
                self.a.vec3(true, true, (pfx == P66) as u32, 0b11010, d, d, s);
            }
            (0x17d, _) => {
                let s = self.vsrc(insn, m, 16, true, bail);
                let double = pfx == P66;
                self.a.uzp(true, 2 + double as u32, false, XR, d, s);
                self.a.uzp(true, 2 + double as u32, true, XT, d, s);
                self.a.vec3(true, false, 2 | double as u32, 0b11010, d, XR, XT);
            }
            (0x151, _) => {
                let s = self.vsrc(insn, m, fp_bytes, true, bail);
                if scalar {
                    self.a.fp1(double, 3, XR, s);
                    self.low_lane(d, double);
                } else {
                    self.a.fsqrt_v(double, d, s);
                }
            }
            (0x15b, NP) => {
                let s = self.vsrc(insn, m, 16, true, bail);
                self.a.scvtf_v(false, d, s);
            }
            (0x15b, _) => {
                let s = self.vsrc(insn, m, 16, true, bail);
                self.round_int32(false, pfx == F3, s);
                self.vmov(d, XR);
            }
            (0x1e6, P66 | F2) => {
                let s = self.vsrc(insn, m, 16, true, bail);
                self.round_int32(true, pfx == P66, s);
                self.vmov(d, XR);
            }
            (0x1e6, _) => {
                let s = self.vsrc(insn, m, 8, false, bail);
                self.a.sxtl_2d(XB, s);
                self.a.scvtf_v(true, d, XB);
            }
            (0x1c2, _) => {
                let s = self.vsrc(insn, m, fp_bytes, true, bail);
                self.cmp_pred(insn.imm as u8 & 7, scalar, double, d, s);
                if scalar {
                    self.low_lane(d, double);
                } else {
                    self.vmov(d, XR);
                }
            }
            (0x12e | 0x12f, _) => {
                let s = self.vsrc(insn, m, scalar_bytes, false, bail);
                self.a.fcmp(double, op == 0x12f, d, s);
                if self.needs(flags::PF) {
                    self.a.cset(Size::W, PF_RESULT, Cond::Vc);
                }
                self.a.axflag();
                self.a.movz(Size::W, AF_AUX, 0, 0);
            }
            (0x12a, _) => {
                let g = match m {
                    Some(m) => {
                        self.load(if insn.op64 { Width::X } else { Width::W }, T_A, m);
                        T_A
                    }
                    None => guest_reg(rm),
                };
                self.a.scvtf(double, wide, XR, g);
                self.low_lane(d, double);
            }
            (0x12c | 0x12d, _) => {
                // FRINT32Z and its kind give the most negative number for what does not fit.
                let s = self.vsrc(insn, m, scalar_bytes, false, bail);
                self.a.fp1(double, 16 + (op == 0x12d) as u32 + 2 * insn.op64 as u32, XR, s);
                self.a.fcvtzs(double, wide, guest_reg(reg), XR);
            }
            (0x15a, NP) => {
                let s = self.vsrc(insn, m, 8, false, bail);
                // FCVTL
                self.a.vec2(false, false, 1, 0b10111, d, s);
            }
            (0x15a, P66) => {
                let s = self.vsrc(insn, m, 16, true, bail);
                // FCVTN
                self.a.vec2(false, false, 1, 0b10110, d, s);
            }
            (0x15a, _) => {
                let s = self.vsrc(insn, m, scalar_bytes, false, bail);
                self.a.fp1(pfx == F2, if pfx == F3 { 5 } else { 4 }, XR, s);
                self.low_lane(d, pfx == F3);
            }
            _ => return Step::Unsupported,
        }
        Step::Next
    }

    /// XR = the lanes of `s` as 32-bit integers, the most negative one for what
    /// does not fit.
    fn round_int32(&mut self, double: bool, truncate: bool, s: V) {
        // FRINT32Z and FRINT32X
        self.a.vec2(true, !truncate, double as u32, 0b11110, XR, s);
        // FCVTZS
        self.a.vec2(true, false, 2 | double as u32, 0b11011, XR, XR);
        if double {
            self.a.narrow(Narrow::Xtn, 2, XR, XR);
        }
    }

    /// `d` = the low 64 bits of `s`, zero-extended.
    fn low_half(&mut self, d: V, s: V) {
        self.a.fmov_xd(T_A, s);
        self.a.fmov_dx(d, T_A);
    }

    /// Puts the low lane of XR into that of `d`.
    fn low_lane(&mut self, d: V, double: bool) {
        self.a.ins(2 + double as u32, d, 0, XR, 0);
    }

    /// The 128-bit integer operation `op` of `d` and `s` into `d`.
    fn sse_int(&mut self, op: u16, d: V, s: V) {
        match op {
            0x160..=0x162 => self.a.zip(true, (op - 0x160) as u32, false, d, d, s),
            0x16c => self.a.zip(true, 3, false, d, d, s),
            0x168..=0x16a => self.a.zip(true, (op - 0x168) as u32, true, d, d, s),
            0x16d => self.a.zip(true, 3, true, d, d, s),
            0x163 | 0x167 | 0x16b => {
                let (kind, size) = match op {
                    0x163 => (Narrow::Sqxtn, 0),
                    0x167 => (Narrow::Sqxtun, 0),
                    _ => (Narrow::Sqxtn, 1),
                };
                self.a.narrow(kind, size, XR, d);
                self.a.narrow_hi(kind, size, XR, s);
                self.vmov(d, XR);
            }
            0x1d4 => self.a.vec3(true, false, 3, 0b10000, d, d, s),
            0x1fb => self.a.vec3(true, true, 3, 0b10000, d, d, s),
            0x1e4 | 0x1e5 => {
                self.a.mull(op == 0x1e5, 1, XR, d, s);
                self.a.mull_hi(op == 0x1e5, 1, XT, d, s);
                self.a.uzp(true, 1, true, d, XR, XT);
            }
            0x1f5 => {
                self.a.mull(true, 1, XR, d, s);
                self.a.mull_hi(true, 1, XT, d, s);
                self.a.vec3(true, false, 2, 0b10111, d, XR, XT);
            }
            0x1f4 => {
                self.a.narrow(Narrow::Xtn, 2, XR, d);
                self.a.narrow(Narrow::Xtn, 2, XT, s);
                self.a.mull(false, 2, d, XR, XT);
            }
            0x1f6 => {
                self.a.vec3(true, true, 0, 0b01110, XR, d, s);
                self.a.uaddlp(true, 0, XR, XR);
                self.a.uaddlp(true, 1, XR, XR);
                self.a.uaddlp(true, 2, d, XR);
            }
            _ => {
                let (u, size, opcode) = simd_three(op).expect("checked by is_sse");
                self.a.vec3(true, u, size, opcode, d, d, s);
            }
        }
    }

    /// CMPPS-family predicate `pred` on `a` and `b` into XR.
    fn cmp_pred(&mut self, pred: u8, scalar: bool, double: bool, a: V, b: V) {
        let fcm = |e: &mut Emit, k: Fcm, rd: V, rn: V, rm: V| {
            if scalar { e.a.fcm(k, double, rd, rn, rm) } else { e.a.fcm_v(k, double, rd, rn, rm) }
        };
        match pred & 3 {
            0 => fcm(self, Fcm::Eq, XR, a, b),
            1 => fcm(self, Fcm::Gt, XR, b, a),
            2 => fcm(self, Fcm::Ge, XR, b, a),
            _ => {
                fcm(self, Fcm::Eq, XR, a, a);
                fcm(self, Fcm::Eq, XT, b, b);
                self.a.vec3(true, false, 0, 0b00011, XR, XR, XT);
            }
        }
        if matches!(pred, 3..=6) {
            self.a.not_v(XR, XR);
        }
    }
}
