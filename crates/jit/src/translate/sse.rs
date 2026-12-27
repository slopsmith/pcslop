//! SSE, SSE2, SSE3 and SSSE3 on NEON. XMM registers live in the runtime state and are
//! loaded per instruction. Arithmetic runs on the A64 FPU in FEAT_AFP mode
//! (see `state::fpcr_for` and docs/sse-neon.md), whose NaN, MIN/MAX, flush and
//! flag rules match x86; FPSR then accumulates the MXCSR flags, except DE,
//! which A64 has no equivalent for: translated code never sets MXCSR.DE.

use a64::{Fcm, Label, Logic, Size, V, Width};
use x86::decode::{Insn, MemOperand, NO_REG, Rep};

use super::{Emit, T_A, T_ADDR, T_B, T_C, T_D, simd_three};
use crate::runtime::{AF_AUX, PF_RESULT, STATE, guest_reg};
use crate::state;

pub(super) const XA: V = V(22);
pub(super) const XB: V = V(23);
pub(super) const XR: V = V(24);
pub(super) const XT: V = V(25);

pub(super) const NP: u8 = 0;
pub(super) const P66: u8 = 1;
pub(super) const F3: u8 = 2;
pub(super) const F2: u8 = 3;

pub(super) fn prefix(insn: &Insn) -> u8 {
    match insn.rep {
        Rep::Rep => F3,
        Rep::Repne => F2,
        Rep::None if insn.opsize_prefix => P66,
        Rep::None => NP,
    }
}

fn xmm(n: usize) -> i32 {
    (state::XMM + 16 * n) as i32
}

/// Whether `insn` is an SSE instruction this module handles, given its opcode
/// and mandatory prefix; the translator tries it before anything else.
pub(super) fn is_sse(insn: &Insn) -> bool {
    if insn.op < 0x100 {
        return false;
    }
    let pfx = prefix(insn);
    let mem = insn.mem.is_some();
    match insn.op {
        0x110 | 0x111 | 0x158 | 0x159 | 0x15c | 0x15e | 0x15d | 0x15f | 0x151 | 0x1c2 => true,
        0x128 | 0x129 | 0x114 | 0x115 | 0x154..=0x157 | 0x1c6 | 0x12e | 0x12f => pfx <= P66,
        0x12b => pfx <= P66 && mem,
        0x112 => pfx == NP || pfx >= F3 || (pfx == P66 && mem),
        0x116 => pfx == NP || pfx == F3 || (pfx == P66 && mem),
        0x1f0 => pfx == F2 && mem,
        0x17c | 0x17d => pfx == P66 || pfx == F2,
        0x1d0 => pfx == P66 || pfx == F2,
        0x200..=0x20b | 0x21c..=0x21e | 0x30f => pfx == P66,
        0x113 | 0x117 => pfx <= P66 && mem,
        0x15a => true,
        0x12a | 0x12c | 0x12d => pfx >= F3,
        0x152 | 0x153 => pfx == F3 || pfx == NP,
        0x15b => pfx != F2,
        0x1e6 => pfx != NP,
        0x16f | 0x17f => pfx == P66 || pfx == F3,
        0x170 => pfx != NP,
        0x16e | 0x1d6 | 0x1db | 0x1df | 0x1eb | 0x1ef => pfx == P66,
        0x17e => pfx == P66 || pfx == F3,
        0x1e7 => pfx == P66 && mem,
        0x160..=0x16d | 0x1d4 | 0x1fb | 0x1e4 | 0x1e5 | 0x1f4..=0x1f6 => pfx == P66,
        op if simd_three(op).is_some() => pfx == P66,
        0x171 | 0x172 => pfx == P66 && !mem && matches!(insn.reg(), 2 | 4 | 6),
        0x173 => pfx == P66 && !mem && matches!(insn.reg(), 2 | 3 | 6 | 7),
        0x1c4 => pfx == P66,
        0x1c5 | 0x1d7 => pfx == P66 && !mem,
        0x150 => pfx <= P66 && !mem,
        0x1d1..=0x1d3 | 0x1e1 | 0x1e2 | 0x1f1..=0x1f3 => pfx == P66,
        _ => false,
    }
}

/// Whether `insn` is an SSE instruction that also uses an MMX register.
pub(super) fn is_sse_mmx(insn: &Insn) -> bool {
    match insn.op {
        0x12a | 0x12c | 0x12d => prefix(insn) <= P66,
        0x1d6 => prefix(insn) >= F3 && insn.mem.is_none(),
        _ => false,
    }
}

/// The bytes of memory an SSE instruction accesses, and whether it writes them.
fn mem_access(insn: &Insn) -> (u32, bool) {
    let pfx = prefix(insn);
    let write = matches!(insn.op, 0x111 | 0x113 | 0x117 | 0x129 | 0x12b | 0x17f | 0x1d6 | 0x1e7) || (insn.op == 0x17e && pfx == P66);
    let lane = match pfx {
        F3 => 4,
        F2 => 8,
        _ => 16,
    };
    let n = match insn.op {
        0x110 | 0x111 | 0x158 | 0x159 | 0x15c..=0x15f | 0x151 | 0x1c2 | 0x152 | 0x153 => lane,
        0x112 | 0x116 if pfx != F3 => 8,
        0x113 | 0x117 | 0x1d6 => 8,
        0x12a if pfx >= F3 => 4,
        0x12a => 8,
        0x12c | 0x12d | 0x15a if pfx == NP => 8,
        0x12c | 0x12d | 0x15a => lane,
        0x12e | 0x12f if pfx == NP => 4,
        0x12e | 0x12f => 8,
        0x16e => 4,
        0x17e if pfx == P66 => 4,
        0x17e => 8,
        0x1e6 if pfx == F3 => 8,
        0x1c4 => 2,
        _ => 16,
    };
    (n, write)
}

/// Whether the operation depends on FPCR or changes FPSR.
pub(super) fn is_arith(op: u16) -> bool {
    matches!(op, 0x17c | 0x17d | 0x1d0 | 0x1e6 | 0x158 | 0x159 | 0x15c | 0x15e | 0x15d | 0x15f | 0x151 | 0x1c2 | 0x12e | 0x12f | 0x12a | 0x12c | 0x12d | 0x15a | 0x152 | 0x153 | 0x15b)
}

/// The registers an instruction `is_sse` accepts uses.
pub(super) struct Uses {
    /// XMM registers it reads or writes, and those it writes.
    pub touched: u8,
    pub written: u8,
    pub gpr_written: Option<usize>,
    /// It reads general registers, or can leave for the interpreter.
    pub guest: bool,
    pub flags: bool,
}

pub(super) fn uses(insn: &Insn) -> Uses {
    let (op, mem) = (insn.op, insn.mem.is_some());
    let reg_gpr = matches!(op, 0x150 | 0x1c5 | 0x1d7 | 0x12c | 0x12d);
    let shift_imm = matches!(op, 0x171..=0x173);
    let movd_store = op == 0x17e && prefix(insn) == P66;
    let rm_gpr = matches!(op, 0x16e | 0x12a | 0x1c4) || movd_store;
    let store = matches!(op, 0x129 | 0x12b | 0x17f | 0x1d6 | 0x1e7 | 0x111 | 0x113 | 0x117) || movd_store;
    let flags = matches!(op, 0x12e | 0x12f);
    let reg = if reg_gpr || shift_imm { 0 } else { 1 << insn.reg() };
    let rm = if mem || rm_gpr { 0 } else { 1 << insn.rm() };
    Uses {
        touched: reg | rm,
        written: if store || shift_imm {
            rm
        } else if flags {
            0
        } else {
            reg
        },
        gpr_written: if reg_gpr { Some(insn.reg()) } else { (movd_store && !mem).then(|| insn.rm()) },
        guest: mem || (rm_gpr && !movd_store) || matches!(op, 0x152 | 0x153),
        flags,
    }
}

impl Emit {
    /// Translates an SSE instruction that `is_sse` accepted; false leaves it
    /// to the interpreter.
    pub(super) fn sse(&mut self, insn: &Insn, eip: u32) -> bool {
        self.enter_sse();
        let before = self.xmm;
        let pfx = prefix(insn);
        let (op, reg, rm) = (insn.op, insn.reg(), insn.rm());
        let scalar = pfx >= F3;
        let double = pfx == P66 || pfx == F2;
        let arith = is_arith(op);
        let bail = self.a.label();
        let done = self.a.label();
        if let Some(m) = insn.mem {
            let (n, write) = mem_access(insn);
            self.mem_ea(insn, &m, n, write);
        }
        let need = if arith { 2 } else { 1 };
        if self.sse_checked & need == 0 {
            self.a.ldr(Width::W, T_A, STATE, if arith { state::SSE_FP_OK } else { state::SSE_OK } as i32);
            self.a.cbz(Size::W, T_A, bail);
            self.sse_checked |= if arith { 3 } else { 1 };
        }
        match (op, pfx) {
            (0x150, _) => {
                let d = guest_reg(reg);
                self.xsync(rm);
                self.a.ldr(Width::X, T_A, STATE, xmm(rm));
                self.a.ldr(Width::X, T_B, STATE, xmm(rm) + 8);
                if pfx == P66 {
                    self.a.lsr_imm(Size::X, d, T_A, 63);
                    self.a.lsr_imm(Size::X, T_C, T_B, 63);
                    self.a.logic_shift(Logic::Orr, false, Size::W, d, d, T_C, a64::Shift::Lsl, 1);
                } else {
                    self.a.ubfx(Size::X, d, T_A, 31, 1);
                    for (src, bit, at) in [(T_A, 63, 1), (T_B, 31, 2), (T_B, 63, 3)] {
                        self.a.ubfx(Size::X, T_C, src, bit, 1);
                        self.a.logic_shift(Logic::Orr, false, Size::W, d, d, T_C, a64::Shift::Lsl, at);
                    }
                }
            }
            (0x110, NP | P66) | (0x128, _) | (0x16f, _) => {
                self.src(insn, 16, op != 0x110 && !(op == 0x16f && pfx == F3), XB, bail);
                self.xst(XB, reg);
            }
            (0x111, NP | P66) | (0x129, _) | (0x12b, _) | (0x17f, _) | (0x1e7, _) => {
                self.xld(XA, reg);
                let aligned = !(op == 0x111 || (op == 0x17f && pfx == F3));
                self.dst16(insn, XA, aligned, bail);
            }
            (0x110, _) => {
                let n = if pfx == F3 { 4 } else { 8 };
                if insn.mem.is_some() {
                    self.load_mem(n, XB);
                    self.xst(XB, reg);
                } else {
                    self.xld(XA, reg);
                    self.xld(XB, rm);
                    self.a.ins(if n == 4 { 2 } else { 3 }, XA, 0, XB, 0);
                    self.xst(XA, reg);
                }
            }
            (0x111, _) => {
                let n = if pfx == F3 { 4 } else { 8 };
                if insn.mem.is_some() {
                    let r = self.xreg(reg);
                    if n == 4 {
                        self.a.fmov_ws(T_A, r)
                    } else {
                        self.a.fmov_xd(T_A, r)
                    }
                    self.store(if n == 4 { Width::W } else { Width::X }, T_A);
                } else {
                    self.xld(XA, rm);
                    self.xld(XB, reg);
                    self.a.ins(if n == 4 { 2 } else { 3 }, XA, 0, XB, 0);
                    self.xst(XA, rm);
                }
            }
            (0x112, F2) => {
                match insn.mem {
                    Some(_) => self.load_mem(8, XB),
                    None => self.xld(XB, rm),
                }
                self.a.ins(3, XR, 0, XB, 0);
                self.a.ins(3, XR, 1, XB, 0);
                self.xst(XR, reg);
            }
            (0x112 | 0x116, F3) => {
                self.src(insn, 16, true, XB, bail);
                let odd = (op == 0x116) as u32;
                for i in 0..4 {
                    self.a.ins(2, XR, i, XB, (i & !1) | odd);
                }
                self.xst(XR, reg);
            }
            (0x1f0, _) => {
                self.load_mem(16, XB);
                self.xst(XB, reg);
            }
            (0x17c, _) => {
                self.xld(XA, reg);
                self.src(insn, 16, true, XB, bail);
                self.a.vec3(true, true, (pfx == P66) as u32, 0b11010, XR, XA, XB);
                self.xst(XR, reg);
            }
            (0x17d, _) => {
                self.xld(XA, reg);
                self.src(insn, 16, true, XB, bail);
                let double = pfx == P66;
                self.a.uzp(true, 2 + double as u32, false, XR, XA, XB);
                self.a.uzp(true, 2 + double as u32, true, XT, XA, XB);
                self.a.vec3(true, false, 2 | double as u32, 0b11010, XR, XR, XT);
                self.xst(XR, reg);
            }
            (0x30f, _) => {
                self.xld(XA, reg);
                self.src(insn, 16, true, XB, bail);
                let n = insn.imm & 0xff;
                match n {
                    0 => self.a.vec3(true, false, 2, 0b00011, XR, XB, XB),
                    1..=15 => self.a.ext(XR, XB, XA, n),
                    16 => self.a.vec3(true, false, 2, 0b00011, XR, XA, XA),
                    17..=31 => {
                        self.a.vec3(true, true, 0, 0b00011, XT, XT, XT);
                        self.a.ext(XR, XA, XT, n - 16);
                    }
                    _ => self.a.vec3(true, true, 0, 0b00011, XR, XR, XR),
                }
                self.xst(XR, reg);
            }
            (0x200..=0x2ff, _) => {
                self.xld(XA, reg);
                self.src(insn, 16, true, XB, bail);
                self.ssse3(op, true);
                self.xst(XR, reg);
            }
            (0x112 | 0x116, _) => {
                self.xld(XA, reg);
                let lane = (op == 0x116) as u32;
                if insn.mem.is_some() {
                    self.load_mem(8, XB);
                    self.a.ins(3, XA, lane, XB, 0);
                } else {
                    self.xld(XB, rm);
                    self.a.ins(3, XA, lane, XB, 1 - lane);
                }
                self.xst(XA, reg);
            }
            (0x113 | 0x117, _) => {
                self.xsync(reg);
                self.a.ldr(Width::X, T_A, STATE, xmm(reg) + 8 * (op == 0x117) as i32);
                self.store(Width::X, T_A);
            }
            (0x114 | 0x115, _) => {
                self.xld(XA, reg);
                self.src(insn, 16, true, XB, bail);
                self.a.zip(true, if double { 3 } else { 2 }, op == 0x115, XR, XA, XB);
                self.xst(XR, reg);
            }
            (0x154..=0x157, _) | (0x1db | 0x1df | 0x1eb | 0x1ef, _) => {
                self.xld(XA, reg);
                self.src(insn, 16, true, XB, bail);
                match op {
                    0x154 | 0x1db => self.a.vec3(true, false, 0, 0b00011, XR, XA, XB),
                    0x155 | 0x1df => self.a.vec3(true, false, 1, 0b00011, XR, XB, XA),
                    0x156 | 0x1eb => self.a.vec3(true, false, 2, 0b00011, XR, XA, XB),
                    _ => self.a.vec3(true, true, 0, 0b00011, XR, XA, XB),
                }
                self.xst(XR, reg);
            }
            (0x1c6, _) => {
                self.xld(XA, reg);
                self.src(insn, 16, true, XB, bail);
                let imm = insn.imm;
                if double {
                    self.a.ins(3, XR, 0, XA, imm & 1);
                    self.a.ins(3, XR, 1, XB, (imm >> 1) & 1);
                } else {
                    for i in 0..4 {
                        self.a.ins(2, XR, i, if i < 2 { XA } else { XB }, (imm >> (2 * i)) & 3);
                    }
                }
                self.xst(XR, reg);
            }
            (0x170, F3 | F2) => {
                self.src(insn, 16, true, XR, bail);
                self.a.vec3(true, false, 2, 0b00011, XB, XR, XR);
                let first = if pfx == F3 { 4 } else { 0 };
                for i in 0..4 {
                    self.a.ins(1, XR, first + i, XB, first + ((insn.imm >> (2 * i)) & 3));
                }
                self.xst(XR, reg);
            }
            (0x170, _) => {
                self.src(insn, 16, true, XB, bail);
                for i in 0..4 {
                    self.a.ins(2, XR, i, XB, (insn.imm >> (2 * i)) & 3);
                }
                self.xst(XR, reg);
            }
            (0x171..=0x173, _) => {
                self.xld(XA, rm);
                let n = insn.imm & 0xff;
                let esize = match op {
                    0x171 => 16,
                    0x172 => 32,
                    _ => 64,
                };
                match (op, reg) {
                    (0x173, 3 | 7) if n >= 16 => self.a.vec3(true, true, 0, 0b00011, XA, XA, XA),
                    (0x173, 3 | 7) if n > 0 => {
                        self.a.vec3(true, true, 0, 0b00011, XT, XT, XT);
                        if reg == 3 { self.a.ext(XA, XA, XT, n) } else { self.a.ext(XA, XT, XA, 16 - n) }
                    }
                    (_, 2 | 6) if n >= esize => self.a.vec3(true, true, 0, 0b00011, XA, XA, XA),
                    (_, 6) if n > 0 => self.a.shl_v(true, esize, XA, XA, n),
                    (_, 2) if n > 0 => self.a.shr_v(true, false, esize, XA, XA, n),
                    (_, 4) if n > 0 => self.a.shr_v(true, true, esize, XA, XA, n.min(esize)),
                    _ => {}
                }
                self.xst(XA, rm);
            }
            (0x1d1..=0x1d3 | 0x1e1 | 0x1e2 | 0x1f1..=0x1f3, _) => {
                self.src(insn, 16, true, XB, bail);
                let log = self.shift_counts(op, XB, XT);
                self.xld(XA, reg);
                self.a.vec3(true, op & 0xf0 != 0xe0, log - 3, 0b01000, XA, XA, XT);
                self.xst(XA, reg);
            }
            (0x1c4, _) => {
                self.xld(XA, reg);
                match insn.mem {
                    Some(_) => self.load(Width::H, T_A),
                    None => self.a.mov(Size::W, T_A, guest_reg(rm)),
                }
                self.a.ins_h(XA, insn.imm & 7, T_A);
                self.xst(XA, reg);
            }
            (0x1c5, _) => {
                self.xld(XB, rm);
                self.a.umov_h(guest_reg(reg), XB, insn.imm & 7);
            }
            (0x1d7, _) => {
                self.xld(XB, rm);
                self.sign_bits(XB, true, XR);
                self.a.mov(Size::W, guest_reg(reg), T_A);
            }
            (_, P66) if matches!(op, 0x160..=0x16d | 0x1d4 | 0x1fb | 0x1e4 | 0x1e5 | 0x1f4..=0x1f6) || simd_three(op).is_some() => {
                self.xld(XA, reg);
                self.src(insn, 16, true, XB, bail);
                self.sse_int(op);
                self.xst(XR, reg);
            }
            (0x16e, _) => {
                match insn.mem {
                    Some(_) => self.a.ldr_s(XR, T_ADDR, 0),
                    None => self.a.fmov_sw(XR, guest_reg(rm)),
                }
                self.xst(XR, reg);
            }
            (0x17e, P66) => {
                let r = self.xreg(reg);
                self.a.fmov_ws(T_A, r);
                match insn.mem {
                    Some(_) => self.store(Width::W, T_A),
                    None => self.a.mov(Size::W, guest_reg(rm), T_A),
                }
            }
            (0x17e, _) => {
                match insn.mem {
                    Some(_) => self.a.ldr_d(XR, T_ADDR, 0),
                    None => {
                        let r = self.xreg(rm);
                        self.a.fmov_xd(T_A, r);
                        self.a.fmov_dx(XR, T_A);
                    }
                }
                self.xst(XR, reg);
            }
            (0x1d6, _) => match insn.mem {
                Some(_) => {
                    let r = self.xreg(reg);
                    self.a.fmov_xd(T_A, r);
                    self.store(Width::X, T_A);
                }
                None => {
                    let r = self.xreg(reg);
                    self.a.fmov_xd(T_A, r);
                    self.a.fmov_dx(XR, T_A);
                    self.xst(XR, rm);
                }
            },
            (0x158 | 0x159 | 0x15c | 0x15e | 0x15d | 0x15f, _) => {
                self.xld(XA, reg);
                self.fp_src(insn, scalar, double, bail);
                let (u, size, opc, sop) = match op {
                    0x158 => (false, 0, 0b11010, 2),
                    0x15c => (false, 2, 0b11010, 3),
                    0x159 => (true, 0, 0b11011, 0),
                    0x15e => (true, 0, 0b11111, 1),
                    0x15d => (false, 2, 0b11110, 5),
                    _ => (false, 0, 0b11110, 4),
                };
                if scalar {
                    self.a.fp2(double, sop, XR, XA, XB);
                } else {
                    self.a.vec3(true, u, size | double as u32, opc, XR, XA, XB);
                }
                self.commit_fp(reg, scalar, double);
            }
            (0x151, _) => {
                self.xld(XA, reg);
                self.fp_src(insn, scalar, double, bail);
                if scalar {
                    self.a.fp1(double, 3, XR, XB);
                } else {
                    self.a.fsqrt_v(double, XR, XB);
                }
                self.commit_fp(reg, scalar, double);
            }
            (0x152 | 0x153, NP) => {
                self.a.ldr(Width::W, T_A, STATE, state::MXCSR as i32);
                let ok = self.a.logic_imm(Logic::And, Size::W, T_A, T_A, 0x6000);
                assert!(ok);
                self.a.cbnz(Size::W, T_A, bail);
                self.src(insn, 16, true, XB, bail);
                let saturated = self.a.label();
                self.a.movz(Size::W, T_D, 0, 0);
                self.mxcsr_flags_all_set(T_C, saturated);
                self.a.movz(Size::W, T_D, 1, 0);
                self.a.mrs(T_C, a64::sysreg::FPSR);
                self.a.bind(saturated);
                self.flush_singles(XB);
                if op == 0x152 {
                    self.a.fsqrt_v(false, XB, XB);
                }
                self.a.movz(Size::W, T_A, 0x3f80, 1);
                self.a.dup_4s(XT, T_A);
                self.a.vec3(true, true, 0, 0b11111, XR, XT, XB);
                let kept = self.a.label();
                self.a.cbz(Size::W, T_D, kept);
                self.a.msr(a64::sysreg::FPSR, T_C);
                self.a.bind(kept);
                self.flush_singles(XR);
                self.xst(XR, reg);
            }
            (0x15b, NP) => {
                self.src(insn, 16, true, XB, bail);
                self.a.scvtf_v(false, XR, XB);
                self.xst(XR, reg);
            }
            (0x15b, P66) => {
                self.src(insn, 16, true, XB, bail);
                self.round_int32(false, false);
                self.xst(XR, reg);
            }
            (0x1e6, P66 | F2) => {
                self.src(insn, 16, true, XB, bail);
                self.round_int32(true, pfx == P66);
                self.xst(XR, reg);
            }
            (0x15a, NP) => {
                self.src(insn, 8, false, XB, bail);
                // FCVTL
                self.a.vec2(false, false, 1, 0b10111, XR, XB);
                self.xst(XR, reg);
            }
            (0x15a, P66) => {
                self.src(insn, 16, true, XB, bail);
                // FCVTN
                self.a.vec2(false, false, 1, 0b10110, XR, XB);
                self.xst(XR, reg);
            }
            (0x1d0, _) => {
                self.xld(XA, reg);
                self.src(insn, 16, true, XB, bail);
                self.add_sub(pfx == P66);
                self.xst(XR, reg);
            }
            (0x15b, _) => {
                self.src(insn, 16, true, XB, bail);
                self.a.fcvtzs_4s(XR, XB);
                self.a.mov_imm(Size::W, T_A, 0x7fff_ffff);
                self.a.dup_4s(XT, T_A);
                self.a.vec3(true, true, 2, 0b10001, XT, XR, XT);
                self.a.fcm_v(Fcm::Eq, false, XA, XB, XB);
                self.a.not_v(XA, XA);
                self.a.vec3(true, false, 2, 0b00011, XT, XT, XA);
                self.a.movz(Size::W, T_A, 0x8000, 1);
                self.a.dup_4s(XA, T_A);
                self.a.vec3(true, true, 2, 0b00011, XR, XA, XT);
                self.xst(XR, reg);
            }
            (0x1e6, _) => {
                match insn.mem {
                    Some(_) => self.load_mem(8, XB),
                    None => self.xld(XB, rm),
                }
                self.a.sxtl_2d(XB, XB);
                self.a.scvtf_v(true, XR, XB);
                self.xst(XR, reg);
            }
            (0x152 | 0x153, _) => {
                self.xld(XA, reg);
                self.a.ldr(Width::W, T_A, STATE, state::MXCSR as i32);
                let ok = self.a.logic_imm(Logic::And, Size::W, T_A, T_A, 0x6000);
                assert!(ok);
                self.a.cbnz(Size::W, T_A, bail);
                self.fp_src(insn, true, false, bail);
                let saturated = self.a.label();
                self.a.movz(Size::W, T_D, 0, 0);
                self.mxcsr_flags_all_set(T_C, saturated);
                self.a.movz(Size::W, T_D, 1, 0);
                self.a.mrs(T_C, a64::sysreg::FPSR);
                self.a.bind(saturated);
                self.a.fmov_ws(T_A, XB);
                self.flush_single(T_A);
                self.a.fmov_sw(XB, T_A);
                if op == 0x152 {
                    self.a.fp1(false, 3, XB, XB);
                }
                self.a.movz(Size::W, T_A, 0x3f80, 1);
                self.a.fmov_sw(XT, T_A);
                self.a.fp2(false, 1, XR, XT, XB);
                let kept = self.a.label();
                self.a.cbz(Size::W, T_D, kept);
                self.a.msr(a64::sysreg::FPSR, T_C);
                self.a.bind(kept);
                self.a.fmov_ws(T_A, XR);
                self.flush_single(T_A);
                self.a.fmov_sw(XR, T_A);
                self.commit_fp(reg, true, false);
            }
            (0x1c2, _) => {
                self.xld(XA, reg);
                self.fp_src(insn, scalar, double, bail);
                self.cmp_pred(insn.imm as u8 & 7, scalar, double);
                self.commit_fp(reg, scalar, double);
            }
            (0x12e | 0x12f, _) => {
                self.xld(XA, reg);
                self.fp_src(insn, true, double, bail);
                self.a.fcmp(double, op == 0x12f, XA, XB);
                self.a.cset(Size::W, PF_RESULT, a64::Cond::Vc);
                self.a.axflag();
                self.a.movz(Size::W, AF_AUX, 0, 0);
            }
            (0x12a, _) => {
                self.xld(XA, reg);
                match insn.mem {
                    Some(_) => self.a.ldr(Width::W, T_A, T_ADDR, 0),
                    None => self.a.mov(Size::W, T_A, guest_reg(rm)),
                }
                self.a.scvtf(double, Size::W, XR, T_A);
                self.commit_fp(reg, true, double);
            }
            (0x12c | 0x12d, _) => {
                self.fp_src(insn, true, double, bail);
                self.a.fp1(double, if op == 0x12c { 16 } else { 17 }, XR, XB);
                self.a.fcvtzs(double, Size::W, T_A, XR);
                self.a.mov(Size::W, guest_reg(reg), T_A);
            }
            (0x15a, _) => {
                self.xld(XA, reg);
                self.fp_src(insn, true, pfx == F2, bail);
                self.a.fp1(pfx == F2, if pfx == F3 { 5 } else { 4 }, XR, XB);
                self.commit_fp(reg, true, pfx == F3);
            }
            _ => unreachable!("is_sse accepted {op:#x} with prefix {pfx}"),
        }
        self.defer_with(before, move |e| {
            e.a.bind(bail);
            e.exit_interp(eip);
        });
        self.a.bind(done);
        true
    }

    /// The sign bits of the bytes of `v` into T_A, all sixteen or the low
    /// eight: the shift-and-accumulate gathering of sse2neon's
    /// _mm_movemask_epi8 (sse2neon contributors, MIT licence).
    pub(super) fn sign_bits(&mut self, v: V, q: bool, tmp: V) {
        self.a.shr_v(q, false, 8, tmp, v, 7);
        self.a.usra(q, 16, tmp, tmp, 7);
        self.a.usra(q, 32, tmp, tmp, 14);
        self.a.usra(true, 64, tmp, tmp, 28);
        self.a.umov_b(T_A, tmp, 0);
        if q {
            self.a.umov_b(T_B, tmp, 8);
            self.a.logic_shift(Logic::Orr, false, Size::W, T_A, T_A, T_B, a64::Shift::Lsl, 8);
        }
    }

    /// The count in the low half of `count`, for the shift by register `op`,
    /// into every lane of `out` as SSHL and USHL want it. Returns the log2 of
    /// the lane size.
    pub(super) fn shift_counts(&mut self, op: u16, count: V, out: V) -> u32 {
        let log = 3 + (op & 3) as u32;
        let esize = 1 << log;
        self.a.fmov_xd(T_C, count);
        let small = self.a.label();
        self.a.lsr_imm(Size::X, T_D, T_C, log);
        self.a.cbz(Size::X, T_D, small);
        self.a.movz(Size::W, T_C, esize, 0);
        self.a.bind(small);
        if op < 0x1f0 {
            self.a.neg(Size::W, T_C, T_C);
        }
        let ok = self.a.logic_imm(Logic::And, Size::W, T_C, T_C, 0xff);
        assert!(ok);
        if esize == 16 {
            self.a.logic_shift(Logic::Orr, false, Size::W, T_C, T_C, T_C, a64::Shift::Lsl, 16);
        }
        if esize <= 32 {
            self.a.logic_shift(Logic::Orr, false, Size::X, T_C, T_C, T_C, a64::Shift::Lsl, 32);
        }
        self.a.fmov_dx(out, T_C);
        self.a.ins(3, out, 1, out, 0);
        log
    }

    /// MASKMOVQ and MASKMOVDQU; those that may cross a page are left to the
    /// interpreter, so that no store can fault after another.
    pub(super) fn masked_store(&mut self, insn: &Insn, eip: u32) -> bool {
        // The offset wraps at 64 KiB, which T_ADDR with a base added does not show.
        if self.seg.is_none() && !insn.addr32 && matches!(insn.seg_override, Some(4 | 5)) {
            return false;
        }
        let q = insn.opsize_prefix;
        let n = if q { 16 } else { 8 };
        let bail = self.a.label();
        if q {
            self.enter_sse();
            self.a.ldr(Width::W, T_A, STATE, state::SSE_OK as i32);
            self.a.cbz(Size::W, T_A, bail);
        } else {
            self.mmx_enter(eip);
        }
        let m = MemOperand { base: 7, index: NO_REG, scale: 0, disp: 0, default_seg: 3 };
        self.ea(insn, &m);
        for linear in [false, true] {
            if linear {
                self.linearize(n, true);
            } else if self.seg.is_none() || insn.addr32 {
                continue;
            }
            let ok = self.a.logic_imm(Logic::And, Size::W, T_A, T_ADDR, 0xfff);
            assert!(ok);
            self.a.add_imm(Size::W, T_A, T_A, n - 1);
            self.a.tbnz(T_A, 12, bail);
        }
        let (data, mask) = if q {
            self.xld(XA, insn.reg());
            self.xld(XB, insn.rm());
            (XA, XB)
        } else {
            (self.mreg(insn.reg()), self.mreg(insn.rm()))
        };
        self.cold_exit(bail, eip);
        self.sign_bits(mask, q, XR);
        for i in 0..n {
            let skip = self.a.label();
            self.a.tbz(T_A, i, skip);
            self.a.umov_b(T_B, data, i);
            self.a.str(Width::B, T_B, T_ADDR, i as i32);
            self.a.bind(skip);
        }
        self.stored = true;
        if !q {
            self.mmx_wrote(None);
        }
        true
    }

    /// The singles or doubles in XB as 32-bit integers in XR, rounded as FPCR
    /// says or truncated; those out of range give 0x80000000, as on x86.
    fn round_int32(&mut self, double: bool, truncate: bool) {
        // FRINT32Z and FRINT32X
        self.a.vec2(true, !truncate, double as u32, 0b11110, XR, XB);
        // FCVTZS
        self.a.vec2(true, false, 2 | double as u32, 0b11011, XR, XR);
        if double {
            self.a.narrow(a64::Narrow::Xtn, 2, XR, XR);
        }
    }

    /// ADDSUBPS and ADDSUBPD of XA and XB into XR. Each half computes on zeros
    /// in the lanes of the other, so those raise no flags.
    fn add_sub(&mut self, double: bool) {
        const EVEN: V = V(16);
        const SUM: V = V(17);
        if double {
            self.a.mov_imm(Size::X, T_A, u64::MAX);
            self.a.fmov_dx(EVEN, T_A);
        } else {
            self.a.mov_imm(Size::X, T_A, 0xffff_ffff);
            self.a.fmov_dx(EVEN, T_A);
            self.a.ins_d1(EVEN, EVEN);
        }
        let (and, bic) = (0, 1);
        for (rd, rn, size) in [(XR, XA, and), (XT, XB, and), (XA, XA, bic), (XB, XB, bic)] {
            self.a.vec3(true, false, size, 0b00011, rd, rn, EVEN);
        }
        let d = double as u32;
        self.a.vec3(true, false, 2 | d, 0b11010, XR, XR, XT);
        self.a.vec3(true, false, d, 0b11010, SUM, XA, XB);
        self.a.vec3(true, false, and, 0b00011, XR, XR, EVEN);
        self.a.vec3(true, false, bic, 0b00011, SUM, SUM, EVEN);
        self.a.vec3(true, false, 2, 0b00011, XR, XR, SUM);
    }

    /// Translates an instruction `is_sse_mmx` accepts.
    pub(super) fn sse_mmx(&mut self, insn: &Insn, eip: u32) {
        self.enter_sse();
        let (op, reg, rm, pfx) = (insn.op, insn.reg(), insn.rm(), prefix(insn));
        let bail = self.a.label();
        let need = if op == 0x1d6 { 1 } else { 2 };
        if self.sse_checked & need == 0 {
            self.a.ldr(Width::W, T_A, STATE, if need == 2 { state::SSE_FP_OK } else { state::SSE_OK } as i32);
            self.a.cbz(Size::W, T_A, bail);
            self.sse_checked |= if need == 2 { 3 } else { 1 };
        }
        self.cold_exit(bail, eip);
        let converts_memory = op == 0x12a && insn.mem.is_some();
        if !converts_memory {
            self.mmx_enter(eip);
        }
        if let Some(m) = insn.mem {
            let (n, _) = mem_access(insn);
            self.mem_ea(insn, &m, n, false);
            if n == 16 {
                let unaligned = self.a.label();
                self.check_align(unaligned);
                self.cold_exit(unaligned, eip);
            }
            self.load_mem(n, XB);
        } else if op == 0x12a || (op == 0x1d6 && pfx == F3) {
            let b = self.mreg(rm);
            self.a.fp1(true, 0, XB, b);
        } else {
            self.xld(XB, rm);
        }
        let written = match (op, pfx) {
            (0x12a, NP) => {
                self.xld(XA, reg);
                self.a.scvtf_v(false, XR, XB);
                self.a.ins(3, XA, 0, XR, 0);
                self.xst(XA, reg);
                None
            }
            (0x12a, _) => {
                self.a.sxtl_2d(XB, XB);
                self.a.scvtf_v(true, XR, XB);
                self.xst(XR, reg);
                None
            }
            (0x1d6, F3) => {
                self.xst(XB, reg);
                None
            }
            (0x1d6, _) => Some(XB),
            _ => {
                if pfx == NP {
                    self.a.fp1(true, 0, XB, XB);
                }
                self.round_int32(pfx == P66, op == 0x12c);
                Some(XR)
            }
        };
        if let Some(v) = written {
            let d = self.mreg_written(reg);
            self.a.fp1(true, 0, d, v);
        }
        if !converts_memory {
            self.mmx_wrote(written.map(|_| reg));
        }
    }

    /// The host register caching XMM `n` for the rest of the straight-line path.
    pub(super) fn xreg(&mut self, n: usize) -> V {
        let r = V(n as u8);
        if self.xmm.cached & 1 << n == 0 {
            self.a.ldr_q(r, STATE, xmm(n));
            self.xmm.cached |= 1 << n;
        }
        r
    }

    fn xld(&mut self, v: V, n: usize) {
        let r = self.xreg(n);
        self.a.vec3(true, false, 2, 0b00011, v, r, r);
    }

    fn xst(&mut self, v: V, n: usize) {
        let r = V(n as u8);
        self.a.vec3(true, false, 2, 0b00011, r, v, v);
        self.xmm.cached |= 1 << n;
        self.xmm.dirty |= 1 << n;
    }

    /// Writes XMM `n` back to the state if its register is newer, for code
    /// that reads the state directly.
    pub(super) fn xsync(&mut self, n: usize) {
        if self.xmm.dirty & 1 << n != 0 {
            self.a.str_q(V(n as u8), STATE, xmm(n));
            self.xmm.dirty &= !(1 << n);
        }
    }

    /// Writes every newer XMM and MMX register back, on the path being emitted.
    pub(super) fn xmm_flush(&mut self) {
        self.mm_flush();
        for n in 0..8 {
            if self.xmm.dirty & 1 << n != 0 {
                self.a.str_q(V(n as u8), STATE, xmm(n));
            }
        }
    }

    /// A 128-bit integer operation on XA and XB into XR.
    fn sse_int(&mut self, op: u16) {
        use a64::Narrow;
        match op {
            0x160..=0x162 => self.a.zip(true, (op - 0x160) as u32, false, XR, XA, XB),
            0x16c => self.a.zip(true, 3, false, XR, XA, XB),
            0x168..=0x16a => self.a.zip(true, (op - 0x168) as u32, true, XR, XA, XB),
            0x16d => self.a.zip(true, 3, true, XR, XA, XB),
            0x163 | 0x167 | 0x16b => {
                let (kind, size) = match op {
                    0x163 => (Narrow::Sqxtn, 0),
                    0x167 => (Narrow::Sqxtun, 0),
                    _ => (Narrow::Sqxtn, 1),
                };
                self.a.narrow(kind, size, XR, XA);
                self.a.narrow_hi(kind, size, XR, XB);
            }
            0x1d4 => self.a.vec3(true, false, 3, 0b10000, XR, XA, XB),
            0x1fb => self.a.vec3(true, true, 3, 0b10000, XR, XA, XB),
            0x1e4 | 0x1e5 => {
                self.a.mull(op == 0x1e5, 1, XR, XA, XB);
                self.a.mull_hi(op == 0x1e5, 1, XT, XA, XB);
                self.a.uzp(true, 1, true, XR, XR, XT);
            }
            0x1f5 => {
                self.a.mull(true, 1, XR, XA, XB);
                self.a.mull_hi(true, 1, XT, XA, XB);
                self.a.vec3(true, false, 2, 0b10111, XR, XR, XT);
            }
            0x1f4 => {
                self.a.narrow(Narrow::Xtn, 2, XR, XA);
                self.a.narrow(Narrow::Xtn, 2, XT, XB);
                self.a.mull(false, 2, XR, XR, XT);
            }
            0x1f6 => {
                self.a.vec3(true, true, 0, 0b01110, XR, XA, XB);
                self.a.uaddlp(true, 0, XR, XR);
                self.a.uaddlp(true, 1, XR, XR);
                self.a.uaddlp(true, 2, XR, XR);
            }
            _ => {
                let (u, size, opcode) = simd_three(op).expect("checked by is_sse");
                self.a.vec3(true, u, size, opcode, XR, XA, XB);
            }
        }
    }

    /// An SSSE3 operation on XA and XB into XR, or on their low halves without `q`.
    pub(super) fn ssse3(&mut self, op: u16, q: bool) {
        let size = (op & 3) as u32;
        match op {
            0x200 => {
                // Bit 7 set gives an index of 128 or more, which TBL turns into zero, like PSHUFB.
                self.a.mov_imm(Size::W, T_A, if q { 0x8f8f_8f8f } else { 0x8787_8787 });
                self.a.dup_4s(XT, T_A);
                self.a.vec3(true, false, 0, 0b00011, XT, XB, XT);
                self.a.tbl(XR, XA, XT);
            }
            0x201 | 0x202 => self.a.vec3(q, false, size, 0b10111, XR, XA, XB),
            0x203 | 0x205..=0x207 => {
                let size = if op == 0x206 { 2 } else { 1 };
                self.a.uzp(q, size, false, XR, XA, XB);
                self.a.uzp(q, size, true, XT, XA, XB);
                match op {
                    0x203 => self.a.vec3(true, false, 1, 0b00001, XR, XR, XT),
                    0x207 => self.a.vec3(true, false, 1, 0b00101, XR, XR, XT),
                    _ => self.a.vec3(true, true, size, 0b10000, XR, XR, XT),
                }
            }
            0x208..=0x20a => {
                let size = (op - 0x208) as u32;
                self.a.vec2(true, false, size, 0b01010, XT, XB);
                self.a.vec2(true, true, size, 0b01011, XR, XA);
                self.a.vec3(true, true, 1, 0b00011, XT, XR, XA);
                self.a.vec2(true, false, size, 0b01001, XR, XB);
                self.a.vec3(true, false, 1, 0b00011, XR, XT, XR);
            }
            0x204 => {
                // The products of the even and of the odd bytes, as in sse2neon's
                // _mm_maddubs_epi16 (sse2neon contributors, MIT licence).
                self.a.shr_v(true, false, 16, XT, XA, 8);
                self.a.shr_v(true, true, 16, XR, XB, 8);
                self.a.vec3(true, false, 1, 0b10011, XT, XT, XR);
                self.a.shl_v(true, 16, XA, XA, 8);
                self.a.shr_v(true, false, 16, XA, XA, 8);
                self.a.shl_v(true, 16, XB, XB, 8);
                self.a.shr_v(true, true, 16, XB, XB, 8);
                self.a.vec3(true, false, 1, 0b10011, XR, XA, XB);
                self.a.vec3(true, false, 1, 0b00001, XR, XR, XT);
            }
            0x20b => {
                // SQRDMULH would saturate -1 times -1.
                self.a.mull(true, 1, XR, XA, XB);
                self.a.mull_hi(true, 1, XT, XA, XB);
                self.a.movz(Size::W, T_A, 0x4000, 0);
                self.a.dup_4s(XA, T_A);
                for v in [XR, XT] {
                    self.a.vec3(true, false, 2, 0b10000, v, v, XA);
                    self.a.shl_v(true, 32, v, v, 1);
                }
                self.a.uzp(true, 1, true, XR, XR, XT);
            }
            0x21c..=0x21e => self.a.vec2(true, false, (op - 0x21c) as u32, 0b01011, XR, XB),
            _ => unreachable!("is_sse accepted SSSE3 op {op:#x}"),
        }
    }

    /// The `rm` operand into `dst`: `n` bytes from memory (zero-extended), or
    /// the whole register. `aligned` memory operands must be 16-byte aligned.
    fn src(&mut self, insn: &Insn, n: u32, aligned: bool, dst: V, bail: Label) {
        match insn.mem {
            Some(_) => {
                if aligned {
                    self.check_align(bail);
                }
                self.load_mem(n, dst);
            }
            None => self.xld(dst, insn.rm()),
        }
    }

    fn load_mem(&mut self, n: u32, dst: V) {
        match n {
            4 => self.a.ldr_s(dst, T_ADDR, 0),
            8 => self.a.ldr_d(dst, T_ADDR, 0),
            _ => self.a.ldr_q(dst, T_ADDR, 0),
        }
    }

    fn dst16(&mut self, insn: &Insn, v: V, aligned: bool, bail: Label) {
        match insn.mem {
            Some(_) => {
                if aligned {
                    self.check_align(bail);
                }
                self.stored = true;
                self.a.str_q(v, T_ADDR, 0);
            }
            None => self.xst(v, insn.rm()),
        }
    }

    fn check_align(&mut self, bail: Label) {
        let ok = self.a.logic_imm(Logic::And, Size::W, T_B, T_ADDR, 15);
        assert!(ok);
        self.a.cbnz(Size::W, T_B, bail);
    }

    /// `flush_single` on each lane of `v`; clobbers XA, XT and T_A.
    fn flush_singles(&mut self, v: V) {
        self.a.mov_imm(Size::W, T_A, 0x7f80_0000);
        self.a.dup_4s(XT, T_A);
        self.a.vec3(true, false, 0, 0b00011, XA, v, XT);
        self.a.cmeq0_4s(XA, XA);
        self.a.movz(Size::W, T_A, 0x8000, 1);
        self.a.dup_4s(XT, T_A);
        self.a.vec3(true, false, 0, 0b00011, XT, v, XT);
        self.a.vec3(true, true, 2, 0b00011, v, XT, XA);
    }

    /// Replaces the single-precision subnormal in `r` with a zero of its
    /// sign, leaving NZCV (the guest's flags) alone.
    fn flush_single(&mut self, r: a64::Reg) {
        let normal = self.a.label();
        let ok = self.a.logic_imm(Logic::And, Size::W, T_B, r, 0x7f80_0000);
        assert!(ok);
        self.a.cbnz(Size::W, T_B, normal);
        let ok = self.a.logic_imm(Logic::And, Size::W, r, r, 0x8000_0000);
        assert!(ok);
        self.a.bind(normal);
    }

    fn fp_src(&mut self, insn: &Insn, scalar: bool, double: bool, bail: Label) {
        let n = if !scalar {
            16
        } else if double {
            8
        } else {
            4
        };
        self.src(insn, n, !scalar, XB, bail);
    }

    /// Writes XR to XMM `reg`: the whole register, or for scalar operations
    /// only its low lane into XA (the old destination).
    fn commit_fp(&mut self, reg: usize, scalar: bool, double: bool) {
        if scalar {
            self.a.ins(if double { 3 } else { 2 }, XA, 0, XR, 0);
            self.xst(XA, reg);
        } else {
            self.xst(XR, reg);
        }
    }

    /// CMPPS-family predicate `pred` on XA and XB into XR.
    fn cmp_pred(&mut self, pred: u8, scalar: bool, double: bool) {
        let fcm = |e: &mut Emit, k: Fcm, rd: V, rn: V, rm: V| {
            if scalar { e.a.fcm(k, double, rd, rn, rm) } else { e.a.fcm_v(k, double, rd, rn, rm) }
        };
        match pred & 3 {
            0 => fcm(self, Fcm::Eq, XR, XA, XB),
            1 => fcm(self, Fcm::Gt, XR, XB, XA),
            2 => fcm(self, Fcm::Ge, XR, XB, XA),
            _ => {
                fcm(self, Fcm::Eq, XR, XA, XA);
                fcm(self, Fcm::Eq, XT, XB, XB);
                self.a.vec3(true, false, 0, 0b00011, XR, XR, XT);
            }
        }
        if matches!(pred, 3..=6) {
            self.a.not_v(XR, XR);
        }
    }
}
