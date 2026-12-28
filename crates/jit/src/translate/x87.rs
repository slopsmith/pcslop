//! x87 instructions on the A64 FPU, matching the interpreter: registers stay in
//! the 80-bit format in the runtime state, and arithmetic rounds the operands to
//! f64 as the interpreter does. Anything unusual (NaNs, infinities, denormals,
//! stack faults, exceptions other than inexact) leaves for the interpreter
//! before any state changes. Nothing here may set NZCV, which holds the guest
//! flags, except FCOMI writing them on purpose.

use a64::{Asm, Fcm, Label, Logic, Reg, Shift, Size, V, Width, ZR, sysreg};
use x86::decode::Insn;
use x86::trig::{self, Op as TrigOp};

use super::{Emit, FpMode, T_A, T_ADDR, T_B, T_C, T_D, T_E, T_RES};
use crate::runtime::{AF_AUX, STATE, guest_reg};
use crate::state;

const TOP: Reg = Reg(2);
const TAGS: Reg = Reg(3);
const SW: Reg = Reg(4);
const P: Reg = Reg(5);
const M: Reg = Reg(6);
const S: Reg = Reg(7);
const U: Reg = Reg(8);
const FA: V = V(18);
const FB: V = V(19);
const FR: V = V(20);
const FS: V = V(21);
const E1: V = V(26);
const E2: V = V(27);
const W0: V = V(28);
const W1: V = V(29);
const W2: V = V(30);
const W3: V = V(31);

const C0: u32 = 1 << 8;
const C1: u32 = 1 << 9;
const C2: u32 = 1 << 10;
const C3: u32 = 1 << 14;
const PE_SHIFT: u32 = 5;
const OE_SHIFT: u32 = 3;
const SINGLE: u32 = 16;
const SQRT: u32 = 9;

/// Puts FPCR's RMode for the x86 rounding control at bit `rc` of `control` in `mode`.
fn rounding_mode(a: &mut Asm, mode: Reg, control: Reg, rc: u32, t: Reg) {
    a.ubfx(Size::W, t, control, rc, 1);
    a.ubfx(Size::W, mode, control, rc + 1, 1);
    a.logic_shift(Logic::Orr, false, Size::W, mode, mode, t, Shift::Lsl, 1);
    a.lsl_imm(Size::W, mode, mode, 22);
}

/// Adds FPCR's FZ and FIZ for `mxcsr` to `mode`.
fn flush_bits(a: &mut Asm, mode: Reg, mxcsr: Reg, [t, u]: [Reg; 2]) {
    a.ubfx(Size::W, t, mxcsr, 15, 1);
    a.ubfx(Size::W, u, mxcsr, 11, 1);
    a.and(Size::W, t, t, u);
    a.logic_shift(Logic::Orr, false, Size::W, mode, mode, t, Shift::Lsl, 24);
    a.ubfx(Size::W, t, mxcsr, 6, 1);
    a.orr(Size::W, mode, mode, t);
}

/// Sets the bits of FPCR that `fpcr_mode` tracks, unless they are `mode` already.
fn write_fpcr_mode(a: &mut Asm, mode: Reg, [t, u, v]: [Reg; 3]) {
    let same = a.label();
    a.ldr(Width::W, u, STATE, state::FPCR_MODE as i32);
    a.eor(Size::W, u, u, mode);
    a.cbz(Size::W, u, same);
    a.str(Width::W, mode, STATE, state::FPCR_MODE as i32);
    a.mov_imm(Size::X, v, state::FPCR_MODE_MASK);
    a.mrs(t, sysreg::FPCR);
    a.bic(Size::X, t, t, v);
    a.orr(Size::X, t, t, mode);
    a.msr(sysreg::FPCR, t);
    a.bind(same);
}

/// Loads `value` into MXCSR for code that has FPCR set up for SSE. Goes to
/// `slow` for changes other than to the flags and, while `fp_ok`, RC and FTZ.
pub(super) fn load_mxcsr(a: &mut Asm, value: Reg, fp_ok: usize, slow: Label, [t, u, v, w]: [Reg; 4]) {
    let flags_only = a.label();
    a.ldr(Width::W, t, STATE, state::MXCSR as i32);
    a.eor(Size::W, t, t, value);
    a.lsr_imm(Size::W, u, t, 6);
    a.cbz(Size::W, u, flags_only);
    a.ubfx(Size::W, u, t, 6, 7);
    a.cbnz(Size::W, u, slow);
    a.lsr_imm(Size::W, u, t, 16);
    a.cbnz(Size::W, u, slow);
    a.ldr(Width::W, u, STATE, fp_ok as i32);
    a.cbz(Size::W, u, slow);
    rounding_mode(a, t, value, 13, u);
    flush_bits(a, t, value, [u, v]);
    write_fpcr_mode(a, t, [u, v, w]);
    a.bind(flags_only);
    a.str(Width::W, value, STATE, state::MXCSR as i32);
    a.str(Width::W, ZR, STATE, state::FPSR as i32);
    a.msr(sysreg::FPSR, ZR);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FpcrFor {
    X87,
    Sse,
    ThreeDNow,
}

/// What the translator knows about the x87 state at the current point of a
/// block. Registers TOP (as it was at the block's first x87 instruction),
/// TAGS and SW stay loaded from then on; stack slots are numbered relative to
/// that TOP, and TAGS is rotated to match, its bit r tagging slot r. Results stay in V8 plus their slot until the block leaves, when
/// `x87_flush` writes them back (see `Snap` for faults in between).
#[derive(Default, Clone, Copy)]
pub(super) struct X87Block {
    entered: bool,
    rc_checked: bool,
    /// FPCR holds FCW's rounding mode for x87 arithmetic.
    fpcr: bool,
    /// How far TOP moved since entry, mod 8 (a push adds 7).
    d: u8,
    /// Slots whose f64 value is in V8 plus the slot number.
    cached: u8,
    /// Cached slots whose 80-bit value in the runtime state is stale.
    dirty: u8,
    full: u8,
    empty: u8,
    /// SW, TAGS, FIP and FOP are newer in registers than in the state; FIP and
    /// FOP of the last instruction are `note`.
    meta: bool,
    note: (u32, u32),
    /// The FDS selector this block already stored, plus 0x100.
    fds: u32,
    /// SSE code ran since entry: FPSR must be saved again before more x87 code.
    resave: bool,
    /// The cached values can also be infinities, NaNs and denormals, as in tier 2.
    any_value: bool,
    /// In a tier-2 region, what SW's TOP field and TAGS do not show yet.
    stack: Option<Stack>,
    /// In a window of `long::x87`, whether W0..W3 are the guest's and saved.
    pub wide: bool,
}

/// The x87 stack at a point of a tier-2 region, where TOP and TAGS stay as
/// they were at the region's entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stack {
    /// How far TOP moved since entry, mod 8.
    pub d: u8,
    /// The slots of `known` that are full now.
    pub full: u8,
    pub known: u8,
    /// `full` at entry.
    pub entry_full: u8,
}

impl Stack {
    /// SW and TAGS (rotated by the entry's `top`) as they should be, from
    /// the values the region's registers hold.
    pub fn apply(&self, top: u32, sw: u32, tags: u32) -> (u32, u32) {
        let top = (top + self.d as u32) & 7;
        ((sw & !(7 << 11)) | top << 11, (tags & !(self.known as u32)) | self.full as u32)
    }
}

/// What the host needs to write the x87 state back when it abandons a block
/// at an instruction boundary: TOP, TAGS (rotated by TOP) and SW are in x2,
/// x3 and x4.
#[derive(Clone, Copy, Debug)]
pub struct Snap {
    pub dirty: u8,
    /// XMM registers whose V0..V7 copy is newer than the state.
    pub xmm: u8,
    /// MMX registers whose V8..V15 copy is newer than the state.
    pub mm: u8,
    pub meta: bool,
    pub note: (u32, u32),
    /// Set when x3 and x4 are behind, in tier-2 regions.
    pub stack: Option<Stack>,
}

impl X87Block {
    pub(super) fn snap(&self) -> Option<Snap> {
        (self.entered && (self.dirty != 0 || self.meta)).then_some(Snap { dirty: self.dirty, xmm: 0, mm: 0, meta: self.meta, note: self.note, stack: self.stack })
    }

    /// The state at a point of a tier-2 region that leaves it: the `dirty`
    /// slots are written back from their registers, with SW and TAGS.
    pub(super) fn region_body(dirty: u8, stack: Stack) -> X87Block {
        X87Block { entered: true, fpcr: true, cached: dirty, dirty, meta: true, any_value: true, stack: Some(stack), ..X87Block::default() }
    }

    /// Whether a jump back to the block's start with this state could keep
    /// the cached registers: x87 code ran and TOP is back where it started.
    pub(super) fn balanced(&self) -> bool {
        self.entered && self.d == 0
    }

    /// The state a loop head assumes, from the state at its back edge: the
    /// full slots stay cached, all of them counted dirty so exits write them.
    pub(super) fn loop_head(&self) -> X87Block {
        let cached = self.cached & self.full;
        X87Block {
            cached,
            dirty: cached,
            full: self.full,
            empty: self.empty,
            rc_checked: self.rc_checked,
            fpcr: self.fpcr,
            entered: true,
            ..X87Block::default()
        }
    }

    /// Whether this state may continue at a loop head assuming `head`.
    pub(super) fn fits(&self, head: &X87Block) -> bool {
        self.balanced()
            && self.cached & head.cached == head.cached
            && self.full & head.full == head.full
            && self.empty & head.empty == head.empty
            && (self.rc_checked || !head.rc_checked)
            && (self.fpcr || !head.fpcr)
            && !self.resave
    }
}

pub(super) fn cv(slot: usize) -> V {
    V(8 + slot as u8)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Src {
    F32,
    F64,
    I16,
    I32,
}

#[derive(Clone, Copy)]
pub(super) enum K {
    LdMem(Src),
    Ild(Width),
    Ld80,
    St80,
    StMem {
        double: bool,
        pop: bool,
    },
    /// FIST, FISTP, or FISTTP (`trunc`), which rounds toward zero.
    Ist {
        w: Width,
        pop: bool,
        trunc: bool,
    },
    LdReg(usize),
    StReg {
        i: usize,
        pop: bool,
    },
    Xch(usize),
    /// FFREE, or FFREEP: tags ST(i) empty.
    Free {
        i: usize,
        pop: bool,
    },
    /// FPREM: the remainder of ST(0) / ST(1), truncating.
    Prem,
    /// FPREM1: the remainder of ST(0) / ST(1), rounding the quotient to nearest.
    Prem1,
    /// FXTRACT: ST(0)'s exponent, then its significand pushed.
    Xtract,
    /// FNOP, FNENI, FNDISI and FNSETPM.
    Nop,
    /// FDECSTP and FINCSTP: how far TOP moves, mod 8.
    Step(u8),
    Chs,
    Abs,
    LdConst {
        mant: u64,
    },
    /// FLDL2T, FLDL2E, FLDPI, FLDLG2 and FLDLN2, which no double holds: the
    /// value nearest to the constant, and whether that lies above it.
    LdWide {
        se: u16,
        mant: u64,
        above: bool,
    },
    Arith {
        reg: usize,
        i: usize,
        dst: usize,
        pop: bool,
    },
    ArithMem {
        reg: usize,
        src: Src,
    },
    Com {
        i: usize,
        pops: u32,
    },
    ComMem {
        src: Src,
        pop: bool,
    },
    Tst,
    Xam,
    Clex,
    Comi {
        i: usize,
        pop: bool,
    },
    /// FCMOVcc from ST(i) on x86 condition `cc`.
    Cmov {
        cc: u16,
        i: usize,
    },
    Sqrt,
    Trig(TrigOp),
    /// FPATAN: ST(1) = atan2(ST(1), ST(0)), popping.
    Atan,
    /// F2XM1: 2^ST(0) - 1.
    Exp2m1,
    /// FYL2X: ST(1) * log2(ST(0)), popping.
    Log2,
    /// FYL2XP1: ST(1) * log2(ST(0) + 1), popping.
    Log2p1,
    /// FSCALE: ST(0) * 2^trunc(ST(1)).
    Scale,
    Rndint,
    StswAx,
    StswMem,
    StcwMem,
    Ldcw,
}

/// What `Emit::to_f64` does with a value between two doubles.
#[derive(Clone, Copy)]
enum Wide {
    Round,
    To(Label),
}

pub(super) fn classify(insn: &Insn) -> Option<K> {
    let op = (insn.op & 7) as u8;
    let reg = insn.reg();
    let modrm = insn.modrm;
    let i = (modrm & 7) as usize;
    if insn.mem.is_some() {
        return Some(match (op, reg) {
            (0, 2 | 3) => K::ComMem { src: Src::F32, pop: reg == 3 },
            (4, 2 | 3) => K::ComMem { src: Src::F64, pop: reg == 3 },
            (0, _) => K::ArithMem { reg, src: Src::F32 },
            (4, _) => K::ArithMem { reg, src: Src::F64 },
            (2, 2 | 3) => K::ComMem { src: Src::I32, pop: reg == 3 },
            (6, 2 | 3) => K::ComMem { src: Src::I16, pop: reg == 3 },
            (2, _) => K::ArithMem { reg, src: Src::I32 },
            (6, _) => K::ArithMem { reg, src: Src::I16 },
            (1, 0) => K::LdMem(Src::F32),
            (5, 0) => K::LdMem(Src::F64),
            (3, 0) => K::Ild(Width::W),
            (7, 0) => K::Ild(Width::H),
            (7, 5) => K::Ild(Width::X),
            (3, 5) => K::Ld80,
            (3, 7) => K::St80,
            (1, 2 | 3) => K::StMem { double: false, pop: reg == 3 },
            (5, 2 | 3) => K::StMem { double: true, pop: reg == 3 },
            (3, 2 | 3) => K::Ist { w: Width::W, pop: reg == 3, trunc: false },
            (7, 2 | 3) => K::Ist { w: Width::H, pop: reg == 3, trunc: false },
            (7, 7) => K::Ist { w: Width::X, pop: true, trunc: false },
            (3, 1) => K::Ist { w: Width::W, pop: true, trunc: true },
            (7, 1) => K::Ist { w: Width::H, pop: true, trunc: true },
            (5, 1) => K::Ist { w: Width::X, pop: true, trunc: true },
            (1, 5) => K::Ldcw,
            (1, 7) => K::StcwMem,
            (5, 7) => K::StswMem,
            _ => return None,
        });
    }
    Some(match (op, modrm) {
        (0 | 4, 0xd0..=0xdf) => K::Com { i, pops: (reg == 3) as u32 },
        (0, _) => K::Arith { reg, i, dst: 0, pop: false },
        (4, 0xc0..=0xcf | 0xe0..=0xff) => K::Arith { reg, i, dst: i, pop: false },
        (6, 0xc0..=0xcf | 0xe0..=0xff) => K::Arith { reg, i, dst: i, pop: true },
        (6, 0xd0..=0xd7) => K::Com { i, pops: 1 },
        (6, 0xd9) => K::Com { i: 1, pops: 2 },
        (5, 0xe0..=0xe7) => K::Com { i, pops: 0 },
        (5, 0xe8..=0xef) => K::Com { i, pops: 1 },
        (2, 0xe9) => K::Com { i: 1, pops: 2 },
        (1, 0xc0..=0xc7) => K::LdReg(i),
        (1 | 5 | 7, 0xc8..=0xcf) => K::Xch(i),
        (5 | 7, 0xc0..=0xc7) => K::Free { i, pop: op == 7 },
        (1, 0xd0) | (3, 0xe0 | 0xe1 | 0xe4) => K::Nop,
        (1, 0xf6) => K::Step(7),
        (1, 0xf7) => K::Step(1),
        (1, 0xf4) => K::Xtract,
        (1, 0xf5) => K::Prem1,
        (1, 0xf8) => K::Prem,
        (5, 0xd0..=0xd7) => K::StReg { i, pop: false },
        (1 | 5, 0xd8..=0xdf) | (7, 0xd0..=0xdf) => K::StReg { i, pop: true },
        (1, 0xe0) => K::Chs,
        (1, 0xe1) => K::Abs,
        (1, 0xe4) => K::Tst,
        (1, 0xe5) => K::Xam,
        (2 | 3, 0xc0..=0xdf) => K::Cmov { cc: [2, 4, 6, 10][reg & 3] | (op == 3) as u16, i },
        (3, 0xe2) => K::Clex,
        (1, 0xe8) => K::LdConst { mant: 1 << 63 },
        (1, 0xe9) => K::LdWide { se: 0x4000, mant: 0xd49a_784b_cd1b_8afe, above: false },
        (1, 0xea) => K::LdWide { se: 0x3fff, mant: 0xb8aa_3b29_5c17_f0bc, above: true },
        (1, 0xeb) => K::LdWide { se: 0x4000, mant: 0xc90f_daa2_2168_c235, above: true },
        (1, 0xec) => K::LdWide { se: 0x3ffd, mant: 0x9a20_9a84_fbcf_f799, above: true },
        (1, 0xed) => K::LdWide { se: 0x3ffe, mant: 0xb172_17f7_d1cf_79ac, above: true },
        (1, 0xee) => K::LdConst { mant: 0 },
        (1, 0xfa) => K::Sqrt,
        (1, 0xfe) => K::Trig(TrigOp::Sin),
        (1, 0xff) => K::Trig(TrigOp::Cos),
        (1, 0xf2) => K::Trig(TrigOp::Tan),
        (1, 0xfb) => K::Trig(TrigOp::SinCos),
        (1, 0xf3) => K::Atan,
        (1, 0xf0) => K::Exp2m1,
        (1, 0xf1) => K::Log2,
        (1, 0xf9) => K::Log2p1,
        (1, 0xfd) => K::Scale,
        (1, 0xfc) => K::Rndint,
        (3, 0xe8..=0xf7) => K::Comi { i, pop: false },
        (7, 0xe8..=0xf7) => K::Comi { i, pop: true },
        (7, 0xe0) => K::StswAx,
        _ => return None,
    })
}

/// Whether `insn` uses W0..W3.
pub(super) fn needs_wide(insn: &Insn) -> bool {
    matches!(classify(insn), Some(K::Trig(_) | K::Atan | K::Exp2m1 | K::Log2 | K::Log2p1))
}

/// The bytes of memory an x87 instruction accesses, and whether it writes them.
fn mem_access(insn: &Insn) -> (u32, bool) {
    let (op, reg) = (insn.op & 7, insn.reg());
    let n = match (op, reg) {
        (3, 5 | 7) => 10,
        (1, 5 | 7) | (5, 7) | (6, _) | (7, 0..=3) => 2,
        (4 | 5, _) | (7, _) => 8,
        _ => 4,
    };
    (n, op & 1 != 0 && !matches!((op, reg), (_, 0) | (1 | 3 | 7, 5)))
}

impl Emit {
    /// Translates an x87 instruction (D8..DF); false when it is left to the interpreter.
    pub(super) fn x87(&mut self, insn: &Insn, eip: u32) -> bool {
        let Some(k) = classify(insn) else { return false };
        let control = matches!(k, K::StswAx | K::StswMem | K::StcwMem | K::Ldcw | K::Clex) || (matches!(k, K::Nop) && insn.op & 7 == 3);
        let bail = self.a.label();
        let done = self.a.label();
        let mut seg = None;
        if let Some(m) = insn.mem {
            let (size, write) = mem_access(insn);
            self.mem_ea(insn, &m, size, write);
            seg = Some(insn.seg_override.unwrap_or(m.default_seg));
        }
        self.x87_enter(bail);
        if matches!(k, K::Arith { .. } | K::ArithMem { .. } | K::Sqrt | K::Trig(_) | K::Atan | K::Exp2m1 | K::Log2 | K::Log2p1 | K::Prem | K::Prem1 | K::StMem { double: false, .. }) {
            self.x87_fpcr();
        }
        let before = self.x87;
        let mut comi = None;
        match k {
            K::LdMem(src) => {
                self.x87_need(7, false, bail);
                let special = matches!(src, Src::F32 | Src::F64).then(|| self.a.label());
                let (denormal, loaded) = (self.a.label(), self.a.label());
                self.load_src_with(src, FB, bail, special, (src == Src::F32).then_some(denormal));
                if let Some(special) = special {
                    let insn = *insn;
                    self.defer(move |e| e.fld_special(special, src, bail, &insn, eip, seg));
                }
                if src == Src::F32 {
                    self.defer(move |e| e.fld_denormal(denormal, loaded));
                }
                self.a.bind(loaded);
                self.clear_c1();
                self.fpush_val(FB);
            }
            K::Ld80 => {
                self.x87_need(7, false, bail);
                self.a.ldr(Width::X, M, T_ADDR, 0);
                self.a.ldr(Width::H, S, T_ADDR, 8);
                self.clear_c1();
                self.fpush();
            }
            K::St80 => {
                self.x87_need(0, true, bail);
                let r = self.slot(0);
                if self.x87.dirty & 1 << r != 0 {
                    self.f80_from_cache(r);
                    self.x87.dirty &= !(1 << r);
                } else {
                    self.fget(0, M, S);
                }
                self.store(Width::X, M);
                self.a.str(Width::H, S, T_ADDR, 8);
                self.fpop();
            }
            K::Ild(Width::X) => {
                self.x87_need(7, false, bail);
                self.a.ldr(Width::X, T_A, T_ADDR, 0);
                self.int_to_f80();
                self.clear_c1();
                self.fpush();
            }
            K::Ild(w) => {
                self.x87_need(7, false, bail);
                match w {
                    Width::W => self.a.ldr(Width::W, T_A, T_ADDR, 0),
                    _ => self.a.ldrs(w, Size::W, T_A, T_ADDR, 0),
                }
                self.a.scvtf(true, Size::W, FB, T_A);
                self.clear_c1();
                self.fpush_val(FB);
            }
            K::StMem { double, pop } => {
                self.x87_need(0, true, bail);
                if double && !self.is_cached(0) {
                    // Rounding to a double only depends on RC when the value is not exact.
                    let (directed, stored, finite) = (self.a.label(), self.a.label(), self.a.label());
                    self.fget(0, M, S);
                    // Quiet NaNs and infinities store exactly, without exceptions.
                    self.and_imm(Size::W, T_A, S, 0x7fff);
                    let ok = self.a.logic_imm(Logic::Eor, Size::W, T_A, T_A, 0x7fff);
                    assert!(ok);
                    self.a.cbnz(Size::W, T_A, finite);
                    self.a.tbz(M, 63, bail);
                    self.a.lsl_imm(Size::X, T_C, M, 1);
                    let inf = self.a.label();
                    self.a.cbz(Size::X, T_C, inf);
                    self.a.tbz(M, 62, bail);
                    self.a.bind(inf);
                    self.a.lsr_imm(Size::X, T_C, T_C, 12);
                    self.a.mov_imm(Size::X, T_A, 0x7ff << 52);
                    self.a.orr(Size::X, T_C, T_C, T_A);
                    self.a.lsr_imm(Size::W, T_A, S, 15);
                    self.a.logic_shift(Logic::Orr, false, Size::X, T_C, T_C, T_A, Shift::Lsl, 63);
                    self.a.b(stored);
                    self.a.bind(finite);
                    self.a.ldr(Width::W, T_A, STATE, state::FCW as i32);
                    self.a.ubfx(Size::W, T_A, T_A, 10, 2);
                    self.a.cbnz(Size::W, T_A, directed);
                    self.to_f64(bail, Wide::Round);
                    self.and_imm(Size::X, T_B, M, 0x7ff);
                    self.flag_nonzero_to_pe(T_B);
                    self.a.b(stored);
                    self.a.bind(directed);
                    self.to_f64(bail, Wide::To(bail));
                    self.a.bind(stored);
                    self.store(Width::X, T_C);
                } else if double {
                    self.a.fmov_xd(T_C, cv(self.slot(0)));
                    self.store(Width::X, T_C);
                } else {
                    if !self.is_cached(0) {
                        let special = self.a.label();
                        self.fget(0, M, S);
                        self.and_imm(Size::W, T_A, S, 0x7fff);
                        let ok = self.a.logic_imm(Logic::Eor, Size::W, T_A, T_A, 0x7fff);
                        assert!(ok);
                        // Code behind the block has no boundary for a fault in its store.
                        if self.window.is_some() {
                            self.a.cbz(Size::W, T_A, bail);
                        } else {
                            self.a.cbz(Size::W, T_A, special);
                            let insn = *insn;
                            self.defer(move |e| e.fst_special(special, pop, bail, &insn, eip, seg));
                        }
                    }
                    let v = self.st_val(0, bail);
                    self.a.fp1(true, 4, FB, v);
                    self.a.fmov_ws(T_A, FB);
                    let (normal, zero, wide) = (self.a.label(), self.a.label(), self.a.label());
                    self.a.ubfx(Size::W, T_B, T_A, 23, 8);
                    self.a.add_imm(Size::W, T_C, T_B, 2);
                    self.a.tbnz(T_C, 8, wide);
                    self.a.sub_imm(Size::W, T_C, T_B, 1);
                    self.a.cbz(Size::W, T_C, bail);
                    self.a.cbnz(Size::W, T_B, normal);
                    self.a.fp1(false, 5, E1, FB);
                    self.a.fcm(Fcm::Eq, true, E1, E1, v);
                    self.a.fmov_xd(T_B, E1);
                    self.a.mvn(Size::X, T_B, T_B);
                    self.a.cbz(Size::X, T_B, zero);
                    let ok = self.a.logic_imm(Logic::Orr, Size::W, SW, SW, 3 << 4);
                    assert!(ok);
                    self.a.b(zero);
                    self.a.bind(normal);
                    let exact = self.a.label();
                    self.a.tbnz(SW, PE_SHIFT, exact);
                    self.a.fp1(false, 5, E1, FB);
                    self.a.fcm(Fcm::Eq, true, E1, E1, v);
                    self.a.fmov_xd(T_B, E1);
                    self.a.mvn(Size::X, T_B, T_B);
                    self.flag_nonzero_to_pe(T_B);
                    self.a.b(exact);
                    // A finite value that rounds to infinity overflowed, masked.
                    self.a.bind(wide);
                    self.a.ldr(Width::W, T_C, STATE, state::FCW as i32);
                    self.a.ubfx(Size::W, T_C, T_C, 10, 2);
                    self.a.cbnz(Size::W, T_C, bail);
                    self.a.sub_imm(Size::W, T_C, T_B, 254);
                    self.a.cbz(Size::W, T_C, normal);
                    for bit in [OE_SHIFT, PE_SHIFT] {
                        let ok = self.a.logic_imm(Logic::Orr, Size::W, SW, SW, 1 << bit);
                        assert!(ok);
                    }
                    self.a.bind(exact);
                    self.a.bind(zero);
                    self.store(Width::W, T_A);
                }
                if pop {
                    self.fpop();
                }
            }
            // NaNs, infinities and values out of range store the integer
            // indefinite with IE, masked; C1 stays.
            K::Ist { w, pop, trunc } => {
                self.x87_need(0, true, bail);
                let (invalid, stored) = (self.a.label(), self.a.label());
                let checked = pop && !self.is_cached(0);
                if checked {
                    // Magnitudes from 2^64 up, NaNs and unsupported encodings.
                    self.fget(0, M, S);
                    self.and_imm(Size::W, T_E, S, 0x7fff);
                    self.a.mov_imm(Size::W, T_D, 0x403f);
                    self.a.sub(Size::W, T_E, T_E, T_D);
                    self.a.tbz(T_E, 31, invalid);
                }
                let v = self.st_val(0, bail);
                if trunc {
                    self.a.fp1(true, 11, FB, v);
                } else {
                    self.round_by_rc(FB, v);
                }
                self.a.fcvtzs(true, Size::X, T_A, FB);
                match w {
                    Width::X => {
                        self.a.mov_imm(Size::X, T_E, i64::MAX as u64);
                        self.a.eor(Size::X, T_E, T_E, T_A);
                        self.a.cbz(Size::X, T_E, invalid);
                        self.a.mov_imm(Size::X, T_E, i64::MIN as u64);
                        self.a.eor(Size::X, T_E, T_E, T_A);
                        self.a.cbz(Size::X, T_E, bail);
                    }
                    Width::W => {
                        self.a.sxtw(T_E, T_A);
                        self.a.sub(Size::X, T_E, T_E, T_A);
                        self.a.cbnz(Size::X, T_E, invalid);
                    }
                    _ => {
                        self.a.sxth(Size::X, T_E, T_A);
                        self.a.sub(Size::X, T_E, T_E, T_A);
                        self.a.cbnz(Size::X, T_E, invalid);
                    }
                }
                self.a.fcm(Fcm::Eq, true, FR, FB, v);
                self.a.fmov_xd(T_B, FR);
                self.a.mvn(Size::X, T_B, T_B);
                self.flag_nonzero_to_pe(T_B);
                self.a.fcm(Fcm::Agt, true, FR, FB, v);
                self.a.fmov_xd(T_B, FR);
                self.a.bfi(Size::W, SW, T_B, 9, 1);
                self.store(w, T_A);
                self.a.b(stored);
                self.a.bind(invalid);
                let indefinite = match w {
                    Width::X => 1u64 << 63,
                    Width::W => 1 << 31,
                    _ => 1 << 15,
                };
                self.a.mov_imm(Size::X, T_A, indefinite);
                self.store(w, T_A);
                let ok = self.a.logic_imm(Logic::Orr, Size::W, SW, SW, 1);
                assert!(ok);
                self.a.bind(stored);
                if pop {
                    self.fpop();
                    if checked {
                        self.x87.cached &= !(1 << self.slot(7));
                    }
                }
            }
            // Registers move as their doubles; values that are not an exact
            // double leave for the interpreter, as they do for arithmetic.
            K::LdReg(i) => {
                self.x87_need(i, true, bail);
                self.x87_need(7, false, bail);
                let v = self.st_val(i, bail);
                self.clear_c1();
                self.fpush_val(v);
            }
            K::StReg { i, pop } => {
                self.x87_need(0, true, bail);
                let v = self.st_val(0, bail);
                self.clear_c1();
                self.fset(i, v);
                if pop {
                    self.fpop();
                }
            }
            K::Prem | K::Prem1 => {
                self.x87_need(0, true, bail);
                self.x87_need(1, true, bail);
                let a = self.st_val(0, bail);
                let b = self.st_val(1, bail);
                let (zero, done) = (self.a.label(), self.a.label());
                self.a.fmov_xd(T_A, b);
                self.a.lsl_imm(Size::X, T_A, T_A, 1);
                self.a.cbz(Size::X, T_A, bail);
                // n = trunc(a / b), below 2^52 so that a - n * b is exact.
                self.a.fp2(true, 1, FR, a, b);
                self.a.fp1(true, if matches!(k, K::Prem) { 11 } else { 8 }, FR, FR);
                self.a.fmov_xd(T_A, FR);
                self.a.ubfx(Size::X, T_B, T_A, 52, 11);
                self.a.sub_imm(Size::W, T_B, T_B, 1023 + 52);
                self.a.tbz(T_B, 31, bail);
                self.a.fmadd_d(true, FS, FR, b, a);
                // A remainder of the wrong sign means a / b rounded up to n.
                self.a.fmov_xd(T_A, FS);
                self.a.lsl_imm(Size::X, T_B, T_A, 1);
                self.a.cbz(Size::X, T_B, zero);
                self.a.ubfx(Size::X, T_C, T_A, 52, 11);
                self.a.cbz(Size::X, T_C, bail);
                if matches!(k, K::Prem) {
                    self.a.fmov_xd(T_C, a);
                    self.a.eor(Size::X, T_C, T_C, T_A);
                    self.a.tbnz(T_C, 63, bail);
                } else {
                    // So does one of half of b or more, or a tie.
                    self.a.fp2(true, 2, FA, FS, FS);
                    self.a.fmov_xd(T_C, FA);
                    self.a.ubfx(Size::X, T_C, T_C, 0, 63);
                    self.a.fmov_xd(T_B, b);
                    self.a.ubfx(Size::X, T_B, T_B, 0, 63);
                    self.a.sub(Size::X, T_C, T_C, T_B);
                    self.a.tbz(T_C, 63, bail);
                }
                self.a.b(done);
                self.a.bind(zero);
                self.a.fmov_xd(T_C, a);
                self.a.lsr_imm(Size::X, T_C, T_C, 63);
                self.a.lsl_imm(Size::X, T_C, T_C, 63);
                self.a.fmov_dx(FS, T_C);
                self.a.bind(done);
                self.a.fcvtzs(true, Size::X, T_A, FR);
                self.a.asr_imm(Size::X, T_B, T_A, 63);
                self.a.eor(Size::X, T_A, T_A, T_B);
                self.a.sub(Size::X, T_A, T_A, T_B);
                self.a.mov_imm(Size::W, T_B, (C0 | C1 | C2 | C3) as u64);
                self.a.bic(Size::W, SW, SW, T_B);
                for (bit, at) in [(1, 14), (0, 9), (2, 8)] {
                    self.a.ubfx(Size::W, T_B, T_A, bit, 1);
                    self.a.logic_shift(Logic::Orr, false, Size::W, SW, SW, T_B, Shift::Lsl, at);
                }
                self.fset(0, FS);
            }
            K::Free { i, pop } => {
                let bit = 1u8 << self.slot(i);
                self.set_tag(i, false);
                self.x87.full &= !bit;
                self.x87.empty |= bit;
                if pop {
                    self.fpop();
                }
            }
            K::Nop => {}
            K::Step(n) => {
                self.clear_c1();
                self.a.ubfx(Size::W, P, SW, 11, 3);
                self.a.add_imm(Size::W, P, P, n as u32);
                self.a.bfi(Size::W, SW, P, 11, 3);
                self.x87.d = (self.x87.d + n) & 7;
            }
            K::Xtract => {
                self.x87_need(0, true, bail);
                self.x87_need(7, false, bail);
                let a = self.st_val(0, bail);
                self.a.fmov_xd(T_A, a);
                self.a.ubfx(Size::X, T_B, T_A, 52, 11);
                self.a.cbz(Size::X, T_B, bail);
                self.a.sub_imm(Size::W, T_B, T_B, 1023);
                self.a.scvtf(true, Size::W, FR, T_B);
                self.a.movz(Size::X, T_B, 0x3ff, 0);
                self.a.bfi(Size::X, T_A, T_B, 52, 11);
                self.a.fmov_dx(FS, T_A);
                self.clear_c1();
                self.fset(0, FR);
                self.fpush_val(FS);
            }
            K::Xch(i) => {
                self.x87_need(0, true, bail);
                self.x87_need(i, true, bail);
                self.st_val(0, bail);
                self.st_val(i, bail);
                self.clear_c1();
                let (a, b) = (self.slot(0), self.slot(i));
                self.a.fp1(true, 0, FS, cv(a));
                self.a.fp1(true, 0, cv(a), cv(b));
                self.a.fp1(true, 0, cv(b), FS);
                if a != b {
                    self.x87.dirty |= 1 << a | 1 << b;
                }
            }
            K::Chs | K::Abs => {
                self.x87_need(0, true, bail);
                let v = self.st_val(0, bail);
                self.clear_c1();
                self.a.fp1(true, if matches!(k, K::Chs) { 2 } else { 1 }, v, v);
                self.fset(0, v);
            }
            K::LdConst { mant } => {
                self.x87_need(7, false, bail);
                let bits = if mant == 0 { 0 } else { 1.0f64.to_bits() };
                self.a.mov_imm(Size::X, T_C, bits);
                self.a.fmov_dx(FB, T_C);
                self.clear_c1();
                self.fpush_val(FB);
            }
            K::LdWide { se, mant, above } => {
                self.x87_need(7, false, bail);
                self.a.ldr(Width::W, T_B, STATE, state::FCW as i32);
                self.a.mov_imm(Size::X, M, mant);
                if above {
                    // Rounding down and toward zero, the modes with RC's low bit set.
                    self.a.ubfx(Size::W, T_B, T_B, 10, 1);
                    self.a.sub(Size::X, M, M, T_B);
                } else {
                    self.a.ubfx(Size::W, T_C, T_B, 11, 1);
                    self.a.ubfx(Size::W, T_B, T_B, 10, 1);
                    self.a.bic(Size::W, T_B, T_C, T_B);
                    self.a.add(Size::X, M, M, T_B);
                }
                self.a.mov_imm(Size::W, S, se as u64);
                self.clear_c1();
                self.fpush();
            }
            K::Arith { reg, i, dst, pop } => {
                self.x87_need(0, true, bail);
                self.x87_need(i, true, bail);
                let kept = if i == 0 || pop && dst == i { None } else { Some(if dst == 0 { i } else { 0 }) };
                let wide = self.a.label();
                if let Some(kept) = kept {
                    let insn = *insn;
                    self.defer(move |e| e.arith_wide(wide, kept, bail, &insn, eip));
                }
                let [a, b] = [0, i].map(|n| if kept == Some(n) { self.st_val_or(n, wide, bail) } else { self.st_rounded(n, bail) });
                self.arith(reg, a, b, bail);
                self.fset(dst, FR);
                if pop {
                    self.fpop();
                }
            }
            K::ArithMem { reg, src } => {
                self.x87_need(0, true, bail);
                self.load_src(src, FB, bail);
                let a = self.st_rounded(0, bail);
                self.arith(reg, a, FB, bail);
                self.fset(0, FR);
            }
            K::Com { i, pops } => {
                self.x87_need(0, true, bail);
                self.x87_need(i, true, bail);
                let a = self.st_val(0, bail);
                let b = self.st_val(i, bail);
                self.set_cc(a, b);
                for _ in 0..pops {
                    self.fpop();
                }
            }
            K::ComMem { src, pop } => {
                self.x87_need(0, true, bail);
                self.load_src(src, FB, bail);
                let a = self.st_val(0, bail);
                self.set_cc(a, FB);
                if pop {
                    self.fpop();
                }
            }
            K::Tst => {
                self.x87_need(0, true, bail);
                let a = self.st_val(0, bail);
                self.a.fmov_dx(FB, ZR);
                self.set_cc(a, FB);
            }
            K::Xam => {
                // `st_val` leaves for anything but a zero or a normal value.
                self.x87_need(0, true, bail);
                let a = self.st_val(0, bail);
                self.a.fmov_xd(T_A, a);
                self.a.mov_imm(Size::W, T_B, (C0 | C1 | C2 | C3) as u64);
                self.a.bic(Size::W, SW, SW, T_B);
                self.a.lsr_imm(Size::X, T_B, T_A, 63);
                self.a.bfi(Size::W, SW, T_B, 9, 1);
                self.a.lsl_imm(Size::X, T_A, T_A, 1);
                self.a.clz(Size::X, T_A, T_A);
                self.a.lsr_imm(Size::W, T_A, T_A, 6);
                self.a.bfi(Size::W, SW, T_A, 14, 1);
                let ok = self.a.logic_imm(Logic::Eor, Size::W, T_A, T_A, 1);
                assert!(ok);
                self.a.bfi(Size::W, SW, T_A, 10, 1);
            }
            K::Clex => {
                // A pending unmasked exception asserts FERR#, which the interpreter handles.
                self.a.tbnz(SW, 7, bail);
                self.a.mov_imm(Size::W, T_A, 0x80ff);
                self.a.bic(Size::W, SW, SW, T_A);
                self.x87.meta = true;
            }
            K::Comi { i, pop } => {
                self.x87_need(0, true, bail);
                self.x87_need(i, true, bail);
                let a = self.st_val(0, bail);
                let b = self.st_val(i, bail);
                self.a.fp1(true, 0, FA, a);
                self.a.fp1(true, 0, FB, b);
                comi = Some(());
                if pop {
                    self.fpop();
                }
            }
            K::Cmov { cc, i } => {
                self.x87_need(0, true, bail);
                self.x87_need(i, true, bail);
                let src = self.st_val(i, bail);
                let old = self.st_val(0, bail);
                self.clear_c1();
                self.fselect(FR, cc, src, old, U);
                self.fset(0, FR);
            }
            K::Sqrt => {
                self.x87_need(0, true, bail);
                let a = self.st_rounded(0, bail);
                self.a.fp1(true, 3, FR, a);
                self.check_result(FR, None, bail);
                self.track_inexact(SQRT, a, a);
                self.apply_precision(bail);
                self.clear_c1();
                self.fset(0, FR);
            }
            K::Trig(op) => {
                self.x87_need(0, true, bail);
                if matches!(op, TrigOp::Tan | TrigOp::SinCos) {
                    self.x87_need(7, false, bail);
                }
                self.check_rc_nearest(bail);
                let a = self.st_rounded(0, bail);
                self.and_imm(Size::W, SW, SW, !(C1 | C2) as u64);
                self.trig(op, a, bail);
                self.fset(0, FR);
                if matches!(op, TrigOp::Tan | TrigOp::SinCos) {
                    self.fpush_val(FS);
                }
            }
            K::Atan => {
                self.x87_need(0, true, bail);
                self.x87_need(1, true, bail);
                self.check_rc_nearest(bail);
                let x = self.st_rounded(0, bail);
                let y = self.st_rounded(1, bail);
                self.clear_c1();
                self.atan2(y, x, bail);
                self.fset(1, FR);
                self.fpop();
            }
            K::Exp2m1 => {
                self.x87_need(0, true, bail);
                self.check_rc_nearest(bail);
                let x = self.st_rounded(0, bail);
                self.clear_c1();
                self.exp2m1(x, bail);
                self.fset(0, FR);
            }
            K::Log2 | K::Log2p1 => {
                self.x87_need(0, true, bail);
                self.x87_need(1, true, bail);
                self.check_rc_nearest(bail);
                let x = self.st_rounded(0, bail);
                let y = self.st_rounded(1, bail);
                if matches!(k, K::Log2) { self.log2(x, bail) } else { self.log2p1(x, bail) }
                self.a.fp1(true, 0, FB, FR);
                self.a.fp2(true, 0, FR, y, FB);
                self.check_result(FR, Some((FB, Some(y))), bail);
                self.clear_c1();
                self.set_pe();
                self.fset(1, FR);
                self.fpop();
            }
            K::Scale => {
                self.x87_need(0, true, bail);
                self.x87_need(1, true, bail);
                let x = self.st_val(0, bail);
                let n = self.st_val(1, bail);
                let zero = self.a.label();
                self.a.fp1(true, 0, FR, x);
                self.a.fmov_xd(T_C, x);
                self.a.ubfx(Size::X, T_B, T_C, 52, 11);
                self.a.cbz(Size::X, T_B, zero);
                self.a.fcvtzs(true, Size::W, T_A, n);
                self.a.sxtw(T_A, T_A);
                self.a.add(Size::X, T_B, T_B, T_A);
                // The new exponent must stay in 1..=2046.
                self.a.sub_imm(Size::X, T_E, T_B, 1);
                self.a.lsr_imm(Size::X, T_E, T_E, 11);
                self.a.cbnz(Size::X, T_E, bail);
                self.a.add_imm(Size::X, T_E, T_B, 1);
                self.a.lsr_imm(Size::X, T_E, T_E, 11);
                self.a.cbnz(Size::X, T_E, bail);
                self.a.add_shift(Size::X, T_C, T_C, T_A, Shift::Lsl, 52);
                self.a.fmov_dx(FR, T_C);
                self.a.bind(zero);
                self.clear_c1();
                self.fset(0, FR);
            }
            K::Rndint => {
                self.x87_need(0, true, bail);
                let a = self.st_val(0, bail);
                self.round_by_rc(FR, a);
                self.a.fcm(Fcm::Eq, true, FS, FR, a);
                self.a.fmov_xd(T_B, FS);
                self.a.mvn(Size::X, T_B, T_B);
                self.flag_nonzero_to_pe(T_B);
                self.clear_c1();
                self.fset(0, FR);
            }
            K::StswAx => self.a.bfi(if self.window.is_some() { Size::X } else { Size::W }, guest_reg(0), SW, 0, 16),
            K::StswMem => self.store(Width::H, SW),
            K::StcwMem => {
                self.a.ldr(Width::W, T_A, STATE, state::FCW as i32);
                self.store(Width::H, T_A);
            }
            K::Ldcw => self.fldcw(bail),
        }
        if !control {
            self.x87_commit(eip, insn, seg);
        }
        if comi.is_some() {
            self.a.fcmp(true, false, FA, FB);
            self.a.axflag();
            self.a.movz(Size::W, self.pf_result(), 1, 0);
            self.a.movz(Size::W, AF_AUX, 0, 0);
        }
        self.a.b(done);
        self.x87_bail(bail, before, eip);
        self.a.bind(done);
        true
    }

    /// Leaves for the interpreter at `eip` from `bail`, writing back the x87
    /// state `before` the instruction, in cold code.
    fn x87_bail(&mut self, bail: Label, before: X87Block, eip: u32) {
        self.defer(move |e| {
            e.a.bind(bail);
            e.x87 = before;
            e.exit_interp(eip);
        });
    }

    /// `dst` gets `t` when x86 condition `cc` holds, else `f`; clobbers `tmp`.
    pub(super) fn fselect(&mut self, dst: V, cc: u16, t: V, f: V, tmp: Reg) {
        if let Some(c) = super::x86_cond(cc) {
            return self.a.fcsel_d(dst, t, f, c);
        }
        let (other, done) = (self.a.label(), self.a.label());
        self.parity_odd(tmp);
        self.a.tbnz(tmp, 0, other);
        self.a.fp1(true, 0, dst, if cc & 1 == 0 { t } else { f });
        self.a.b(done);
        self.a.bind(other);
        self.a.fp1(true, 0, dst, if cc & 1 == 0 { f } else { t });
        self.a.bind(done);
    }

    fn fconst(&mut self, v: V, bits: u64) {
        self.a.mov_imm(Size::X, T_C, bits);
        self.a.fmov_dx(v, T_C);
    }

    fn set_pe(&mut self) {
        let ok = self.a.logic_imm(Logic::Orr, Size::W, SW, SW, 1 << PE_SHIFT);
        assert!(ok);
    }

    /// FR = `x86::trig::exp2m1(x)` by the same operations in order; ±0 is
    /// exact and leaves PE alone, as in the interpreter.
    fn exp2m1(&mut self, x: V, bail: Label) {
        let (nonzero, out, positive, reduced, small) = (self.a.label(), self.a.label(), self.a.label(), self.a.label(), self.a.label());
        self.a.fmov_xd(T_A, x);
        self.a.lsl_imm(Size::X, T_B, T_A, 1);
        self.a.cbnz(Size::X, T_B, nonzero);
        self.a.fp1(true, 0, FR, x);
        self.a.b(out);
        self.a.bind(nonzero);
        self.a.lsr_imm(Size::X, T_B, T_B, 1);
        self.a.lsr_imm(Size::X, T_E, T_B, 52);
        self.a.sub_imm(Size::W, T_E, T_E, trig::EXP2M1_MIN_EXP as u32);
        self.a.tbnz(T_E, 31, bail);
        self.a.mov_imm(Size::X, T_C, 1.0f64.to_bits());
        self.a.sub(Size::X, T_E, T_C, T_B);
        self.a.tbnz(T_E, 63, bail);

        self.a.mov_imm(Size::X, T_C, 0.5f64.to_bits());
        self.a.sub(Size::X, T_E, T_C, T_B);
        self.a.tbz(T_E, 63, small);
        self.fconst(E2, 1.0f64.to_bits());
        self.a.tbz(T_A, 63, positive);
        self.a.fp2(true, 2, FS, x, E2);
        self.fconst(FB, (-1.0f64).to_bits());
        self.fconst(FA, 0.5f64.to_bits());
        self.a.b(reduced);
        self.a.bind(positive);
        self.a.fp2(true, 3, FS, x, E2);
        self.fconst(FB, 0.5f64.to_bits());
        self.fconst(FA, 2.0f64.to_bits());
        self.a.b(reduced);
        self.a.bind(small);
        self.a.fp1(true, 0, FS, x);
        self.a.fmov_dx(FB, ZR);
        self.fconst(FA, 1.0f64.to_bits());
        self.a.bind(reduced);

        self.fconst(E2, trig::LN_2);
        self.a.fp2(true, 0, FS, FS, E2);
        self.fconst(E2, 0.5f64.to_bits());
        self.a.fp2(true, 0, W0, E2, FS);
        self.a.fp2(true, 0, W1, FS, W0);
        self.fconst(W2, trig::EXPM1_Q[4]);
        let q = trig::EXPM1_Q;
        for c in [q[3], q[2], q[1], q[0], 1.0f64.to_bits()] {
            self.fconst(E2, c);
            self.a.fmadd_d(false, W2, W1, W2, E2);
        }
        self.fconst(E2, 3.0f64.to_bits());
        self.a.fmadd_d(true, W3, W2, W0, E2);
        self.fconst(E2, 6.0f64.to_bits());
        self.a.fmadd_d(true, E1, FS, W3, E2);
        self.a.fp2(true, 3, W2, W2, W3);
        self.a.fp2(true, 1, W2, W2, E1);
        self.a.fp2(true, 0, W2, W1, W2);
        self.a.fp1(true, 2, W1, W1);
        self.a.fmadd_d(false, W2, FS, W2, W1);
        self.a.fp2(true, 2, FR, FS, FB);
        self.a.fp2(true, 3, FR, FR, W2);
        self.a.fp2(true, 0, FR, FA, FR);
        self.set_pe();
        self.a.bind(out);
    }

    /// FR = `x86::trig::log2(x)` by the same operations in order.
    fn log2(&mut self, x: V, bail: Label) {
        self.a.fmov_xd(T_A, x);
        self.a.lsr_imm(Size::X, T_B, T_A, 52);
        self.a.sub_imm(Size::W, T_C, T_B, 1);
        self.a.tbnz(T_C, 31, bail);
        self.a.mov_imm(Size::W, T_C, 0x7ff);
        self.a.sub(Size::W, T_C, T_B, T_C);
        self.a.tbz(T_C, 31, bail);

        self.a.mov_imm(Size::X, T_C, 1.0f64.to_bits() - trig::SQRT_HALF_HI);
        self.a.add(Size::X, T_A, T_A, T_C);
        self.a.lsr_imm(Size::X, T_B, T_A, 52);
        self.a.sub_imm(Size::W, T_B, T_B, 1023);
        self.a.scvtf(true, Size::W, FA, T_B);
        self.and_imm(Size::X, T_A, T_A, (1 << 52) - 1);
        self.a.mov_imm(Size::X, T_C, trig::SQRT_HALF_HI);
        self.a.add(Size::X, T_A, T_A, T_C);
        self.a.fmov_dx(FB, T_A);
        self.fconst(E2, 1.0f64.to_bits());
        self.a.fp2(true, 3, FB, FB, E2);
        self.log2_near_one();
    }

    /// FR = `x86::trig::log2p1(x)`.
    fn log2p1(&mut self, x: V, bail: Label) {
        let (zero, done, positive) = (self.a.label(), self.a.label(), self.a.label());
        self.a.fmov_xd(T_A, x);
        self.a.ubfx(Size::X, T_B, T_A, 0, 63);
        self.a.cbz(Size::X, T_B, zero);
        self.a.mov_imm(Size::X, T_C, trig::LOG2P1_MAX[0]);
        self.a.tbz(T_A, 63, positive);
        self.a.mov_imm(Size::X, T_C, trig::LOG2P1_MAX[1]);
        self.a.bind(positive);
        self.a.sub(Size::X, T_C, T_C, T_B);
        self.a.tbnz(T_C, 63, bail);
        self.a.fp1(true, 0, FB, x);
        self.a.fmov_dx(FA, ZR);
        self.log2_near_one();
        self.a.b(done);
        self.a.bind(zero);
        self.a.fp1(true, 0, FR, x);
        self.a.bind(done);
    }

    /// FR = FA + log2(1 + FB), as `x86::trig` computes it.
    fn log2_near_one(&mut self) {
        self.fconst(E2, 0.5f64.to_bits());
        self.a.fp2(true, 0, W0, E2, FB);
        self.a.fp2(true, 0, W0, W0, FB);
        self.fconst(E2, 2.0f64.to_bits());
        self.a.fp2(true, 2, W1, E2, FB);
        self.a.fp2(true, 1, W1, FB, W1);
        self.a.fp2(true, 0, W2, W1, W1);
        self.a.fp2(true, 0, W3, W2, W2);
        let lg = trig::LG;
        self.fconst(FS, lg[5]);
        for c in [lg[3], lg[1]] {
            self.fconst(E2, c);
            self.a.fmadd_d(false, FS, W3, FS, E2);
        }
        self.fconst(FR, lg[6]);
        for c in [lg[4], lg[2], lg[0]] {
            self.fconst(E2, c);
            self.a.fmadd_d(false, FR, W3, FR, E2);
        }
        self.a.fp2(true, 0, FS, W3, FS);
        self.a.fmadd_d(false, FS, W2, FR, FS);
        self.a.fp2(true, 2, FS, FS, W0);
        self.a.fp2(true, 0, FS, W1, FS);

        self.a.fp2(true, 3, W1, FB, W0);
        self.a.fmov_xd(T_A, W1);
        self.and_imm(Size::X, T_A, T_A, !0xffff_ffff);
        self.a.fmov_dx(W1, T_A);
        self.a.fp2(true, 3, E1, FB, W1);
        self.a.fp2(true, 3, E1, E1, W0);
        self.a.fp2(true, 2, E1, E1, FS);
        self.fconst(W2, trig::IVLN2_HI);
        self.a.fp2(true, 0, W3, W1, W2);
        self.a.fp2(true, 0, FS, E1, W2);
        self.a.fp2(true, 2, E1, E1, W1);
        self.fconst(E2, trig::IVLN2_LO);
        self.a.fmadd_d(false, FS, E1, E2, FS);
        self.a.fp2(true, 2, FR, FA, W3);
        self.a.fp2(true, 3, E1, FA, FR);
        self.a.fp2(true, 2, E1, E1, W3);
        self.a.fp2(true, 2, E1, FS, E1);
        self.a.fp2(true, 2, FR, E1, FR);
    }

    /// FR = `x86::trig::eval(x, op).0` and FS the value to push, by the same
    /// operations in order; ±0 is exact and leaves PE alone, as in the interpreter.
    fn trig(&mut self, op: TrigOp, x: V, bail: Label) {
        let (nonzero, out) = (self.a.label(), self.a.label());
        self.a.fp1(true, 0, FA, x);
        self.a.fmov_xd(T_A, FA);
        self.a.lsl_imm(Size::X, T_B, T_A, 1);
        self.a.cbnz(Size::X, T_B, nonzero);
        self.fconst(FS, 1.0f64.to_bits());
        self.a.fp1(true, 0, FR, if op == TrigOp::Cos { FS } else { FA });
        self.a.b(out);
        self.a.bind(nonzero);
        self.a.ubfx(Size::X, T_B, T_A, 52, 11);
        self.a.sub_imm(Size::W, T_B, T_B, trig::MIN_EXP as u32);
        let (tiny, set_pe) = (self.a.label(), self.a.label());
        self.a.tbnz(T_B, 31, tiny);
        self.defer(move |e| {
            e.a.bind(tiny);
            e.fconst(FS, 1.0f64.to_bits());
            e.a.fp1(true, 0, FR, if op == TrigOp::Cos { FS } else { FA });
            e.a.b(set_pe);
        });
        self.a.sub_imm(Size::W, T_B, T_B, (trig::MAX_EXP - trig::MIN_EXP) as u32);
        self.a.tbz(T_B, 31, bail);

        self.fconst(E2, trig::INVPIO2);
        self.a.fp2(true, 0, FB, FA, E2);
        self.a.fp1(true, 8, FB, FB);
        self.a.fcvtzs(true, Size::X, T_A, FB);
        self.fconst(E2, trig::PIO2[0]);
        self.a.fmadd_d(true, FR, FB, E2, FA);
        for part in &trig::PIO2[1..] {
            self.fconst(E2, *part);
            self.a.fmadd_d(true, FR, FB, E2, FR);
        }
        self.a.fp2(true, 0, FS, FR, FR);

        self.fconst(E1, trig::S[5]);
        for c in trig::S[..5].iter().rev() {
            self.fconst(E2, *c);
            self.a.fmadd_d(false, E1, FS, E1, E2);
        }
        self.a.fp2(true, 0, W2, FS, FR);
        self.a.fmadd_d(false, W0, W2, E1, FR);

        self.fconst(E1, trig::C[2]);
        for c in [trig::C[1], trig::C[0]] {
            self.fconst(E2, c);
            self.a.fmadd_d(false, E1, FS, E1, E2);
        }
        self.fconst(W1, trig::C[5]);
        for c in [trig::C[4], trig::C[3]] {
            self.fconst(E2, c);
            self.a.fmadd_d(false, W1, FS, W1, E2);
        }
        self.a.fp2(true, 0, W2, FS, FS);
        self.a.fp2(true, 0, W2, W2, W2);
        self.a.fp2(true, 0, W3, FS, E1);
        self.a.fmadd_d(false, E1, W2, W1, W3);
        self.fconst(E2, 0.5f64.to_bits());
        self.a.fp2(true, 0, W3, E2, FS);
        self.fconst(E2, 1.0f64.to_bits());
        self.a.fp2(true, 3, W2, E2, W3);
        self.a.fp2(true, 3, FB, E2, W2);
        self.a.fp2(true, 3, FB, FB, W3);
        self.a.fmadd_d(false, FB, FS, E1, FB);
        self.a.fp2(true, 2, W1, W2, FB);

        // W0 = sin r, W1 = cos r; the low bits of T_A pick the quadrant.
        if op == TrigOp::Tan {
            let (even, done) = (self.a.label(), self.a.label());
            self.a.fmov_xd(T_B, W0);
            self.a.lsl_imm(Size::X, T_B, T_B, 1);
            self.a.cbz(Size::X, T_B, bail);
            self.a.tbz(T_A, 0, even);
            self.a.fp2(true, 1, FR, W1, W0);
            self.a.fp1(true, 2, FR, FR);
            self.a.b(done);
            self.a.bind(even);
            self.a.fp2(true, 1, FR, W0, W1);
            self.a.bind(done);
            self.fconst(FS, 1.0f64.to_bits());
        } else {
            self.trig_quadrant(op);
        }
        self.a.bind(set_pe);
        let ok = self.a.logic_imm(Logic::Orr, Size::W, SW, SW, 1 << PE_SHIFT);
        assert!(ok);
        self.a.bind(out);
    }

    /// FR = `x86::trig::atan2(y, x)` by the same operations in order, with PE
    /// set; leaves for quotients that underflow.
    fn atan2(&mut self, y: V, x: V, bail: Label) {
        let (swapped, divided, done, tiny) = (self.a.label(), self.a.label(), self.a.label(), self.a.label());
        let (y_zero, x_zero) = (self.a.label(), self.a.label());
        self.a.fp1(true, 1, FA, y);
        self.a.fp1(true, 1, FB, x);
        self.a.fmov_xd(T_A, FB);
        self.a.fmov_xd(T_B, FA);
        self.a.cbz(Size::X, T_B, y_zero);
        self.a.cbz(Size::X, T_A, x_zero);
        self.defer(move |e| {
            let (pi, signed) = (e.a.label(), e.a.label());
            e.a.bind(y_zero);
            e.a.fmov_xd(T_A, x);
            e.a.tbnz(T_A, 63, pi);
            e.a.fp1(true, 0, FR, y);
            e.a.b(done);
            e.a.bind(pi);
            e.a.mov_imm(Size::X, T_B, trig::PI_HI);
            e.a.b(signed);
            e.a.bind(x_zero);
            e.a.mov_imm(Size::X, T_B, trig::PIO2_HI);
            e.a.bind(signed);
            e.a.fmov_xd(T_A, y);
            e.a.lsr_imm(Size::X, T_A, T_A, 63);
            e.a.logic_shift(Logic::Orr, false, Size::X, T_B, T_B, T_A, Shift::Lsl, 63);
            e.a.fmov_dx(FR, T_B);
            e.a.b(done);
        });
        // T_D's sign: |y| > |x|, so t = |x| / |y| and the angle is pi/2 - atan t.
        self.a.sub(Size::X, T_D, T_A, T_B);
        self.a.tbnz(T_D, 63, swapped);
        self.a.fp2(true, 1, FR, FA, FB);
        self.a.b(divided);
        self.a.bind(swapped);
        self.a.fp2(true, 1, FR, FB, FA);
        self.a.bind(divided);

        self.a.fmov_xd(T_B, FR);
        self.a.lsr_imm(Size::X, T_C, T_B, 52);
        self.a.cbz(Size::X, T_C, bail);
        self.a.sub_imm(Size::W, T_C, T_C, trig::ATAN_TINY as u32);
        self.a.tbnz(T_C, 31, tiny);
        let (low, mid, poly) = (self.a.label(), self.a.label(), self.a.label());
        self.a.mov_imm(Size::X, T_C, trig::ATAN_SPLIT[0]);
        self.a.sub(Size::X, T_E, T_B, T_C);
        self.a.tbnz(T_E, 63, low);
        self.a.mov_imm(Size::X, T_C, trig::ATAN_SPLIT[1]);
        self.a.sub(Size::X, T_E, T_B, T_C);
        self.a.tbnz(T_E, 63, mid);
        self.fconst(E2, 1.0f64.to_bits());
        self.a.fp2(true, 3, W0, FR, E2);
        self.a.fp2(true, 2, W1, FR, E2);
        self.a.fp2(true, 1, FS, W0, W1);
        self.a.movz(Size::W, T_E, 2, 0);
        self.a.b(poly);
        self.a.bind(mid);
        self.a.fp2(true, 2, W0, FR, FR);
        self.fconst(E2, 1.0f64.to_bits());
        self.a.fp2(true, 3, W0, W0, E2);
        self.fconst(E2, 2.0f64.to_bits());
        self.a.fp2(true, 2, W1, E2, FR);
        self.a.fp2(true, 1, FS, W0, W1);
        self.a.movz(Size::W, T_E, 1, 0);
        self.a.b(poly);
        self.a.bind(low);
        self.a.fp1(true, 0, FS, FR);
        self.a.movz(Size::W, T_E, 0, 0);

        // FS = x of the reduction, T_E = 0 for none or 1 + the table index.
        self.a.bind(poly);
        self.a.fp2(true, 0, W0, FS, FS);
        self.a.fp2(true, 0, W1, W0, W0);
        self.fconst(E1, trig::AT[10]);
        self.fconst(E2, trig::AT[8]);
        self.a.fmadd_d(false, W2, W1, E1, E2);
        for c in [trig::AT[6], trig::AT[4], trig::AT[2], trig::AT[0]] {
            self.fconst(E2, c);
            self.a.fmadd_d(false, W2, W1, W2, E2);
        }
        self.fconst(E1, trig::AT[9]);
        self.fconst(E2, trig::AT[7]);
        self.a.fmadd_d(false, W3, W1, E1, E2);
        for c in [trig::AT[5], trig::AT[3], trig::AT[1]] {
            self.fconst(E2, c);
            self.a.fmadd_d(false, W3, W1, W3, E2);
        }
        self.a.fp2(true, 0, W3, W1, W3);
        self.a.fmadd_d(false, W2, W0, W2, W3);
        let (table, second) = (self.a.label(), self.a.label());
        self.a.cbnz(Size::W, T_E, table);
        self.a.fmadd_d(true, FR, FS, W2, FS);
        self.a.b(tiny);
        self.a.bind(table);
        let (hi, lo) = (trig::ATAN_HI, trig::ATAN_LO);
        self.a.tbnz(T_E, 1, second);
        self.fconst(E1, hi[0]);
        self.fconst(E2, lo[0] ^ 1 << 63);
        let combined = self.a.label();
        self.a.b(combined);
        self.a.bind(second);
        self.fconst(E1, hi[1]);
        self.fconst(E2, lo[1] ^ 1 << 63);
        self.a.bind(combined);
        self.a.fmadd_d(false, W0, FS, W2, E2);
        self.a.fp2(true, 3, W0, W0, FS);
        self.a.fp2(true, 3, FR, E1, W0);

        self.a.bind(tiny);
        let (no_swap, x_pos) = (self.a.label(), self.a.label());
        self.a.tbz(T_D, 63, no_swap);
        self.fconst(E2, trig::PIO2_LO);
        self.a.fp2(true, 3, W0, FR, E2);
        self.fconst(E2, trig::PIO2_HI);
        self.a.fp2(true, 3, FR, E2, W0);
        self.a.bind(no_swap);
        self.a.fmov_xd(T_A, x);
        self.a.tbz(T_A, 63, x_pos);
        self.fconst(E2, trig::PI_LO);
        self.a.fp2(true, 3, W0, FR, E2);
        self.fconst(E2, trig::PI_HI);
        self.a.fp2(true, 3, FR, E2, W0);
        self.a.bind(x_pos);
        self.a.fmov_xd(T_A, y);
        self.a.tbz(T_A, 63, done);
        self.a.fp1(true, 2, FR, FR);
        self.a.bind(done);
        let ok = self.a.logic_imm(Logic::Orr, Size::W, SW, SW, 1 << PE_SHIFT);
        assert!(ok);
    }

    /// FR (and FS for FSINCOS) from W0 = sin r and W1 = cos r for quadrant T_A.
    fn trig_quadrant(&mut self, op: TrigOp) {
        let swap = self.a.label();
        self.a.tbz(T_A, 0, swap);
        self.a.fp1(true, 0, FA, W0);
        self.a.fp1(true, 0, W0, W1);
        self.a.fp1(true, 0, W1, FA);
        self.a.bind(swap);
        let (sin_pos, cos_pos) = (self.a.label(), self.a.label());
        self.a.tbz(T_A, 1, sin_pos);
        self.a.fp1(true, 2, W0, W0);
        self.a.bind(sin_pos);
        self.a.logic_shift(Logic::Eor, false, Size::W, T_B, T_A, T_A, Shift::Lsr, 1);
        self.a.tbz(T_B, 0, cos_pos);
        self.a.fp1(true, 2, W1, W1);
        self.a.bind(cos_pos);
        let (first, second) = match op {
            TrigOp::Sin => (W0, None),
            TrigOp::Cos => (W1, None),
            _ => (W0, Some(W1)),
        };
        self.a.fp1(true, 0, FR, first);
        if let Some(v) = second {
            self.a.fp1(true, 0, FS, v);
        }
    }

    /// FNINIT (`init`) or EMMS. Both empty every tag; FNINIT also resets FCW,
    /// FSW and the instruction and operand pointers.
    pub(super) fn fpu_reset(&mut self, eip: u32, init: bool) {
        self.fp_mode = FpMode::Unknown;
        self.mmx_known = None;
        self.mm_drop();
        self.x87_flush();
        self.x87 = X87Block::default();
        let ok = self.a.label();
        self.a.ldr(Width::W, U, STATE, state::X87_BASE as i32);
        self.a.cbnz(Size::W, U, ok);
        self.exit_interp(eip);
        self.a.bind(ok);
        // An MMX instruction since the last exit left TOP at 0 and every tag valid.
        let (no_mmx, done) = (self.a.label(), self.a.label());
        self.a.ldr(Width::W, T_B, STATE, state::MM_USED as i32);
        self.a.tbz(T_B, 8, no_mmx);
        // MMX writes set the exponent to all ones; do it now, before x87 code
        // after this reuses the registers.
        self.a.mov_imm(Size::W, T_A, 0xffff);
        for i in 0..8 {
            let kept = self.a.label();
            self.a.tbz(T_B, i, kept);
            self.a.str(Width::H, T_A, STATE, (state::FSE + 2 * i as usize) as i32);
            self.a.bind(kept);
        }
        self.a.str(Width::W, ZR, STATE, state::MM_USED as i32);
        if !init {
            self.a.ldr(Width::W, T_B, STATE, state::FSW as i32);
            self.and_imm(Size::W, T_B, T_B, !0x3800u32 as u64);
            self.a.str(Width::W, T_B, STATE, state::FSW as i32);
        }
        self.a.bind(no_mmx);
        self.a.str(Width::W, ZR, STATE, state::FTAGS as i32);
        if init {
            self.a.mov_imm(Size::W, T_A, 0x37f);
            self.a.str(Width::W, T_A, STATE, state::FCW as i32);
            self.a.str(Width::W, U, STATE, state::X87_OK as i32);
            for at in [state::FSW, state::FNOTE, state::FDSEG] {
                self.a.str(Width::W, ZR, STATE, at as i32);
            }
            if self.window.is_some() {
                self.clear_pointers();
            } else {
                self.a.movz(Size::W, T_A, 1, 0);
                self.a.str(Width::W, T_A, STATE, state::FINIT as i32);
            }
            self.a.ldr(Width::W, T_B, STATE, state::FPCR_X87 as i32);
            self.a.cbz(Size::W, T_B, done);
            self.a.movz(Size::W, T_B, 2, 0);
            self.a.str(Width::W, T_B, STATE, state::FPCR_X87 as i32);
        }
        self.a.bind(done);
    }

    /// FWAIT: nothing to do unless an x87 exception could be pending.
    pub(super) fn fwait(&mut self, eip: u32) {
        let ok = self.a.label();
        self.a.ldr(Width::W, U, STATE, state::X87_BASE as i32);
        self.a.cbnz(Size::W, U, ok);
        self.exit_interp(eip);
        self.a.bind(ok);
    }

    /// Only control words that mask every exception stay here, so X87_OK
    /// holds and the block keeps its registers.
    fn fldcw(&mut self, bail: Label) {
        self.fp_mode = FpMode::Unknown;
        self.mmx_known = None;
        self.a.ldr(Width::H, T_A, T_ADDR, 0);
        let ok = self.a.logic_imm(Logic::Orr, Size::W, T_A, T_A, 0x40);
        assert!(ok);
        self.a.mvn(Size::W, T_B, T_A);
        self.and_imm(Size::W, T_B, T_B, 0x3f);
        self.a.cbnz(Size::W, T_B, bail);
        self.a.str(Width::W, T_A, STATE, state::FCW as i32);
        self.a.ubfx(Size::W, T_B, T_A, 8, 2);
        self.a.sub_imm(Size::W, T_B, T_B, 1);
        self.a.lsr_imm(Size::W, T_B, T_B, 31);
        self.a.bfi(Size::W, SW, T_B, SINGLE, 1);
        self.x87.rc_checked = false;
        self.x87.fpcr = false;
        let sse_fpcr = self.a.label();
        self.a.ldr(Width::W, T_B, STATE, state::FPCR_X87 as i32);
        self.a.cbz(Size::W, T_B, sse_fpcr);
        self.a.movz(Size::W, T_B, 2, 0);
        self.a.str(Width::W, T_B, STATE, state::FPCR_X87 as i32);
        self.a.bind(sse_fpcr);
    }

    fn and_imm(&mut self, sz: Size, rd: Reg, rn: Reg, imm: u64) {
        let ok = self.a.logic_imm(Logic::And, sz, rd, rn, imm);
        assert!(ok);
    }

    /// Tags ST(i) full or empty.
    fn set_tag(&mut self, i: usize, full: bool) {
        let bit = 1u64 << self.slot(i);
        let ok = if full {
            self.a.logic_imm(Logic::Orr, Size::W, TAGS, TAGS, bit)
        } else {
            self.a.logic_imm(Logic::And, Size::W, TAGS, TAGS, !bit & 0xffff_ffff)
        };
        assert!(ok);
    }

    pub(super) fn x87_enter(&mut self, bail: Label) {
        self.fp_mode = FpMode::Unknown;
        self.mmx_known = None;
        if self.x87.entered {
            if self.x87.resave {
                self.save_sse_fpsr();
                self.x87.resave = false;
            }
            return;
        }
        self.mm_drop();
        self.x87 = X87Block { entered: true, wide: self.x87.wide, ..X87Block::default() };
        self.a.ldr(Width::W, U, STATE, state::X87_OK as i32);
        self.a.cbz(Size::W, U, bail);
        self.a.ldr(Width::W, U, STATE, state::MM_USED as i32);
        self.a.tbnz(U, 8, bail);
        self.a.ldr(Width::W, SW, STATE, state::FSW as i32);
        self.a.ubfx(Size::W, TOP, SW, 11, 3);
        // SW bit 16 notes FCW's 24-bit precision. `State::fsw` may keep it, so only its low half is FSW.
        self.a.ldr(Width::W, U, STATE, state::FCW as i32);
        self.a.ubfx(Size::W, U, U, 8, 2);
        self.a.sub_imm(Size::W, U, U, 1);
        self.a.lsr_imm(Size::W, U, U, 31);
        self.a.bfi(Size::W, SW, U, SINGLE, 1);
        self.a.ldr(Width::W, TAGS, STATE, state::FTAGS as i32);
        self.a.logic_shift(Logic::Orr, false, Size::W, TAGS, TAGS, TAGS, Shift::Lsl, 8);
        self.a.lsrv(Size::W, TAGS, TAGS, TOP);
        self.and_imm(Size::W, TAGS, TAGS, 0xff);
        self.save_sse_fpsr();
    }

    /// Keeps the SSE flags in FPSR_SAVED before x87 code changes FPSR.
    fn save_sse_fpsr(&mut self) {
        let tainted = self.a.label();
        self.a.ldr(Width::W, U, STATE, state::X87_TAINT as i32);
        self.a.cbnz(Size::W, U, tainted);
        // With every MXCSR flag already set, x87 code cannot change what the
        // guest sees there, and FPSR traffic serialises the pipeline.
        self.mxcsr_flags_all_set(U, tainted);
        self.a.mrs(U, sysreg::FPSR);
        self.a.str(Width::W, U, STATE, state::FPSR_SAVED as i32);
        self.a.movz(Size::W, U, 1, 0);
        self.a.str(Width::W, U, STATE, state::X87_TAINT as i32);
        self.a.bind(tainted);
    }

    /// Sets FPSR and FPCR up for SSE code, keeping the x87 state in
    /// registers for x87 code later in the block.
    pub(super) fn enter_sse(&mut self) {
        if self.fp_mode == FpMode::Sse {
            return;
        }
        if !self.x87.entered {
            return self.leave_x87_fp();
        }
        self.restore_sse_fp();
        self.x87.fpcr = false;
        self.x87.resave = true;
        self.fp_mode = FpMode::Sse;
    }

    /// Sets FPCR for x87 arithmetic once per block, as late as possible:
    /// writing FPCR is slow, and code toggling RC around FISTP never needs it.
    pub(super) fn x87_fpcr(&mut self) {
        self.fp_mode = FpMode::Unknown;
        self.mmx_known = None;
        if self.x87.fpcr {
            return;
        }
        self.x87.fpcr = true;
        let done = self.a.label();
        self.a.ldr(Width::W, U, STATE, state::FPCR_X87 as i32);
        self.a.sub_imm(Size::W, U, U, 1);
        self.a.cbz(Size::W, U, done);
        self.set_fpcr(FpcrFor::X87);
        self.a.movz(Size::W, U, 1, 0);
        self.a.str(Width::W, U, STATE, state::FPCR_X87 as i32);
        self.a.bind(done);
    }

    /// Branches to `yes` when all six MXCSR exception flags are set; clobbers
    /// `t` and leaves NZCV alone.
    pub(super) fn mxcsr_flags_all_set(&mut self, t: Reg, yes: Label) {
        self.a.ldr(Width::W, t, STATE, state::MXCSR as i32);
        self.a.mvn(Size::W, t, t);
        self.and_imm(Size::W, t, t, 0x3f);
        self.a.cbz(Size::W, t, yes);
    }

    /// Ends the block's x87 work and puts FPSR and FPCR back as SSE code
    /// needs them, if x87 code changed them.
    pub(super) fn leave_x87_fp(&mut self) {
        if self.fp_mode == FpMode::Sse {
            return;
        }
        self.x87_state_flush();
        self.x87 = X87Block::default();
        self.restore_sse_fp();
        self.fp_mode = FpMode::Sse;
    }

    pub(super) fn restore_sse_fp(&mut self) {
        let (clean, sse_fpcr) = (self.a.label(), self.a.label());
        self.a.ldr(Width::W, T_E, STATE, state::X87_TAINT as i32);
        self.a.cbz(Size::W, T_E, clean);
        self.a.ldr(Width::W, T_E, STATE, state::FPSR_SAVED as i32);
        self.a.msr(sysreg::FPSR, T_E);
        self.a.str(Width::W, ZR, STATE, state::X87_TAINT as i32);
        self.a.bind(clean);
        self.a.ldr(Width::W, T_E, STATE, state::FPCR_X87 as i32);
        self.a.cbz(Size::W, T_E, sse_fpcr);
        self.set_fpcr(FpcrFor::Sse);
        self.a.str(Width::W, ZR, STATE, state::FPCR_X87 as i32);
        self.a.bind(sse_fpcr);
    }

    /// Sets FPSR and FPCR up for 3DNow! arithmetic, whose exceptions the guest
    /// never sees.
    pub(super) fn enter_three_d_now(&mut self) {
        if self.fp_mode == FpMode::ThreeDNow {
            return;
        }
        self.save_sse_fpsr();
        let done = self.a.label();
        self.a.ldr(Width::W, U, STATE, state::FPCR_X87 as i32);
        self.a.sub_imm(Size::W, U, U, 3);
        self.a.cbz(Size::W, U, done);
        self.set_fpcr(FpcrFor::ThreeDNow);
        self.a.movz(Size::W, U, 3, 0);
        self.a.str(Width::W, U, STATE, state::FPCR_X87 as i32);
        self.a.bind(done);
        self.fp_mode = FpMode::ThreeDNow;
    }

    /// Sets FPCR's rounding mode and flush bits for x87 code (FCW's RC, no
    /// flushing), for SSE code (MXCSR's RC, FTZ and DAZ, as `fpcr_for`) or for
    /// 3DNow! code (to nearest, denormal inputs flushed).
    fn set_fpcr(&mut self, code: FpcrFor) {
        self.fp_mode = FpMode::Unknown;
        self.mmx_known = None;
        if code == FpcrFor::ThreeDNow {
            self.a.movz(Size::W, M, 1, 0);
        } else {
            let (at, rc) = if code == FpcrFor::X87 { (state::FCW, 10) } else { (state::MXCSR, 13) };
            self.a.ldr(Width::W, T_E, STATE, at as i32);
            rounding_mode(&mut self.a, M, T_E, rc, S);
            if code == FpcrFor::Sse {
                flush_bits(&mut self.a, M, T_E, [S, U]);
            }
        }
        write_fpcr_mode(&mut self.a, M, [S, U, T_E]);
    }

    /// The slot of ST(i), relative to TOP at the block's first x87 instruction.
    fn slot(&self, i: usize) -> usize {
        (self.x87.d as usize + i) & 7
    }

    fn is_cached(&self, i: usize) -> bool {
        self.x87.cached & 1 << self.slot(i) != 0
    }

    fn phys(&mut self, i: usize) {
        let r = self.slot(i);
        if r == 0 {
            self.a.mov(Size::W, P, TOP);
        } else {
            self.a.add_imm(Size::W, P, TOP, r as u32);
            self.and_imm(Size::W, P, P, 7);
        }
    }

    /// Leaves unless ST(i) is full (`full`) or empty.
    pub(super) fn x87_need(&mut self, i: usize, full: bool, bail: Label) {
        let bit = 1u8 << self.slot(i);
        let known = if full { self.x87.full } else { self.x87.empty };
        if known & bit != 0 {
            return;
        }
        let slot = self.slot(i) as u32;
        if full {
            self.a.tbz(TAGS, slot, bail);
            self.x87.full |= bit;
        } else {
            self.a.tbnz(TAGS, slot, bail);
            self.x87.empty |= bit;
        }
    }

    /// The V register holding ST(i) as an exact f64, loading it if needed;
    /// leaves unless the value is zero or a normal f64.
    pub(super) fn st_val(&mut self, i: usize, bail: Label) -> V {
        self.st_load(i, Wide::To(bail), bail)
    }

    /// `st_val`, going to `wide` for a value between two doubles.
    fn st_val_or(&mut self, i: usize, wide: Label, bail: Label) -> V {
        self.st_load(i, Wide::To(wide), bail)
    }

    /// ST(i) rounded to the nearest f64, as arithmetic reads it. Only for an
    /// instruction that overwrites or pops ST(i): its register no longer
    /// stands for the whole value.
    fn st_rounded(&mut self, i: usize, bail: Label) -> V {
        self.st_load(i, Wide::Round, bail)
    }

    fn st_load(&mut self, i: usize, wide: Wide, bail: Label) -> V {
        let r = self.slot(i);
        if self.x87.cached & 1 << r == 0 {
            let (convert, done) = (self.a.label(), self.a.label());
            self.phys(i);
            self.a.ldr(Width::W, T_E, STATE, state::FP64_VALID as i32);
            self.a.lsrv(Size::W, T_E, T_E, P);
            self.a.tbz(T_E, 0, convert);
            self.a.add_shift(Size::X, U, STATE, P, Shift::Lsl, 3);
            self.a.ldr_d_at(cv(r), U, state::FP64 as i32);
            self.defer(move |e| {
                e.a.bind(convert);
                e.fget(i, M, S);
                e.to_f64(bail, wide);
                e.a.fmov_dx(cv(r), T_C);
                e.a.b(done);
            });
            self.a.bind(done);
            self.x87.cached |= 1 << r;
        }
        cv(r)
    }

    fn cache_set(&mut self, i: usize, v: V) {
        let r = self.slot(i);
        if v != cv(r) {
            self.a.fp1(true, 0, cv(r), v);
        }
        self.x87.cached |= 1 << r;
    }

    /// Makes `v` the value of ST(i), leaving the state's copy stale.
    fn fset(&mut self, i: usize, v: V) {
        let bit = 1u8 << self.slot(i);
        if self.x87.full & bit == 0 {
            self.set_tag(i, true);
        }
        self.cache_set(i, v);
        self.x87.dirty |= bit;
        self.x87.full |= bit;
        self.x87.empty &= !bit;
    }

    fn fpush_val(&mut self, v: V) {
        self.phys(7);
        self.a.bfi(Size::W, SW, P, 11, 3);
        self.x87.d = (self.x87.d + 7) & 7;
        self.fset(0, v);
    }

    fn f80_from_cache(&mut self, r: usize) {
        let (zero, done) = (self.a.label(), self.a.label());
        self.a.fmov_xd(T_A, cv(r));
        self.a.ubfx(Size::X, T_B, T_A, 52, 11);
        self.a.cbz(Size::W, T_B, zero);
        self.a.lsl_imm(Size::X, M, T_A, 11);
        let ok = self.a.logic_imm(Logic::Orr, Size::X, M, M, 1 << 63);
        assert!(ok);
        self.a.mov_imm(Size::W, T_C, 0x3c00);
        self.a.add(Size::W, S, T_B, T_C);
        self.a.lsr_imm(Size::X, T_E, T_A, 63);
        self.a.logic_shift(Logic::Orr, false, Size::W, S, S, T_E, Shift::Lsl, 15);
        self.a.b(done);
        self.a.bind(zero);
        self.a.movz(Size::X, M, 0, 0);
        self.a.lsr_imm(Size::X, S, T_A, 63);
        self.a.lsl_imm(Size::W, S, S, 15);
        self.a.bind(done);
        if r == 0 {
            self.a.mov(Size::W, P, TOP);
        } else {
            self.a.add_imm(Size::W, P, TOP, r as u32);
            self.and_imm(Size::W, P, P, 7);
        }
        self.a.add_shift(Size::X, U, STATE, P, Shift::Lsl, 3);
        self.a.str_at(Width::X, M, U, state::MM as i32);
        self.a.str_d_at(cv(r), U, state::FP64 as i32);
        self.a.add_shift(Size::X, U, STATE, P, Shift::Lsl, 1);
        self.a.str_at(Width::H, S, U, state::FSE as i32);
        self.a.movz(Size::W, U, 1, 0);
        self.a.lslv(Size::W, U, U, P);
        self.a.ldr(Width::W, T_E, STATE, state::FP64_VALID as i32);
        self.a.orr(Size::W, T_E, T_E, U);
        self.a.str(Width::W, T_E, STATE, state::FP64_VALID as i32);
        self.a.ldr(Width::W, T_E, STATE, state::FP80_STALE as i32);
        self.a.bic(Size::W, T_E, T_E, U);
        self.a.str(Width::W, T_E, STATE, state::FP80_STALE as i32);
    }

    /// Emits `f` as if the x87 cache were already flushed.
    pub(super) fn flushed(&mut self, f: impl FnOnce(&mut Self)) {
        let entered = std::mem::replace(&mut self.x87.entered, false);
        let xmm = self.xmm;
        (self.xmm.dirty, self.xmm.mm_dirty) = (0, 0);
        f(self);
        self.x87.entered = entered;
        self.xmm = xmm;
    }

    /// What the host must recover from registers at this instruction boundary.
    pub(super) fn boundary_snap(&self) -> Option<Snap> {
        match self.x87.snap() {
            Some(s) => Some(Snap { xmm: self.xmm.dirty, mm: self.xmm.mm_dirty, ..s }),
            None => (self.xmm.dirty | self.xmm.mm_dirty != 0).then_some(Snap {
                dirty: 0,
                xmm: self.xmm.dirty,
                mm: self.xmm.mm_dirty,
                meta: false,
                note: (0, 0),
                stack: None,
            }),
        }
    }

    /// Writes everything newer in registers back to the state, on the path
    /// being emitted; the translator's view stays as it was.
    pub(super) fn x87_flush(&mut self) {
        self.xmm_flush();
        self.x87_state_flush();
    }

    /// `x87_flush` without the XMM registers, for code that stays in the block.
    pub(super) fn x87_state_flush(&mut self) {
        if !self.x87.entered {
            return;
        }
        let saved = self.x87;
        self.write_back(saved.cached, saved.dirty);
        if let Some(stack) = saved.stack {
            self.write_stack(stack);
        }
        if saved.meta {
            self.write_meta(saved.note);
        }
        self.x87 = saved;
    }

    /// Ends the block's x87 state in registers, for code that needs them.
    pub(super) fn x87_leave(&mut self) {
        self.x87_state_flush();
        self.x87 = X87Block::default();
    }

    /// Copies SW, if a register has it, to `spare` or back.
    pub(super) fn copy_sw(&mut self, spare: Reg, back: bool) {
        if self.x87.entered {
            let (to, from) = if back { (SW, spare) } else { (spare, SW) };
            self.a.mov(Size::W, to, from);
        }
    }

    /// Brings SW and TAGS up to date with `stack`.
    fn write_stack(&mut self, stack: Stack) {
        if stack.d != 0 {
            self.a.add_imm(Size::W, U, TOP, stack.d as u32);
            self.and_imm(Size::W, U, U, 7);
            self.a.bfi(Size::W, SW, U, 11, 3);
        }
        let (now_full, now_empty) = (stack.full & !stack.entry_full, stack.entry_full & stack.known & !stack.full);
        if now_full != 0 {
            self.a.mov_imm(Size::W, U, now_full as u64);
            self.a.orr(Size::W, TAGS, TAGS, U);
        }
        if now_empty != 0 {
            self.a.mov_imm(Size::W, U, now_empty as u64);
            self.a.bic(Size::W, TAGS, TAGS, U);
        }
    }

    /// Stores the `cached` slots as doubles, marking the `dirty` ones' 80-bit
    /// copies stale; `fget` and the host make the 80-bit form when needed.
    fn write_back(&mut self, cached: u8, dirty: u8) {
        if cached == 0 {
            return;
        }
        for r in (0..8).filter(|r| cached & 1 << r != 0) {
            if r == 0 {
                self.a.mov(Size::W, P, TOP);
            } else {
                self.a.add_imm(Size::W, P, TOP, r as u32);
                self.and_imm(Size::W, P, P, 7);
            }
            self.a.add_shift(Size::X, U, STATE, P, Shift::Lsl, 3);
            self.a.str_d_at(cv(r), U, state::FP64 as i32);
        }
        let mut marked = None;
        for (mask, field) in [(cached, state::FP64_VALID), (cached & dirty, state::FP80_STALE)] {
            if mask == 0 {
                continue;
            }
            if marked != Some(mask) {
                marked = Some(mask);
                // Slot r is register (TOP + r) & 7.
                self.a.movz(Size::W, T_D, mask as u32 * 0x101, 0);
                self.a.lslv(Size::W, T_D, T_D, TOP);
                self.a.ubfx(Size::W, T_D, T_D, 8, 8);
            }
            self.a.ldr(Width::W, T_E, STATE, field as i32);
            self.a.orr(Size::W, T_E, T_E, T_D);
            self.a.str(Width::W, T_E, STATE, field as i32);
        }
        if self.x87.any_value {
            for r in (0..8).filter(|r| cached & dirty & 1 << r != 0) {
                self.keep_extended(r);
            }
        }
    }

    /// Gives slot `r` its 80-bit value instead of the double just written
    /// back unless that is a zero or normal, the only doubles tier 1 expects.
    fn keep_extended(&mut self, r: usize) {
        let (special, done) = (self.a.label(), self.a.label());
        self.a.fmov_xd(T_C, cv(r));
        self.a.ubfx(Size::X, T_E, T_C, 52, 11);
        self.a.add_imm(Size::W, U, T_E, 1);
        self.and_imm(Size::W, U, U, 0x7fe);
        self.a.cbz(Size::W, U, special);
        self.a.bind(done);
        self.defer(move |e| {
            let (denormal, store) = (e.a.label(), e.a.label());
            e.a.bind(special);
            e.a.lsl_imm(Size::X, M, T_C, 12);
            e.a.cbz(Size::W, T_E, denormal);
            e.a.lsr_imm(Size::X, M, M, 1);
            let ok = e.a.logic_imm(Logic::Orr, Size::X, M, M, 1 << 63);
            assert!(ok);
            e.a.mov_imm(Size::W, S, 0x7fff);
            e.a.b(store);
            e.a.bind(denormal);
            e.a.cbz(Size::X, M, done);
            e.a.clz(Size::X, U, M);
            e.a.lslv(Size::X, M, M, U);
            e.a.mov_imm(Size::W, S, 0x3c00);
            e.a.sub(Size::W, S, S, U);
            e.a.bind(store);
            e.a.lsr_imm(Size::X, U, T_C, 63);
            e.a.logic_shift(Logic::Orr, false, Size::W, S, S, U, Shift::Lsl, 15);
            e.a.add_imm(Size::W, P, TOP, r as u32);
            e.and_imm(Size::W, P, P, 7);
            e.a.add_shift(Size::X, U, STATE, P, Shift::Lsl, 3);
            e.a.str(Width::X, M, U, state::MM as i32);
            e.a.add_shift(Size::X, U, STATE, P, Shift::Lsl, 1);
            e.a.str(Width::H, S, U, state::FSE as i32);
            e.a.movz(Size::W, U, 1, 0);
            e.a.lslv(Size::W, U, U, P);
            for at in [state::FP64_VALID, state::FP80_STALE] {
                e.a.ldr(Width::W, T_E, STATE, at as i32);
                e.a.bic(Size::W, T_E, T_E, U);
                e.a.str(Width::W, T_E, STATE, at as i32);
            }
            e.a.b(done);
        });
    }

    /// Stores SW and TAGS, and FIP and FOP unless no instruction set them
    /// since entry (a note always has bit 31 set).
    fn write_meta(&mut self, note: (u32, u32)) {
        self.a.str(Width::W, SW, STATE, state::FSW as i32);
        self.a.logic_shift(Logic::Orr, false, Size::W, U, TAGS, TAGS, Shift::Lsl, 8);
        self.a.lslv(Size::W, U, U, TOP);
        self.a.lsr_imm(Size::W, U, U, 8);
        self.and_imm(Size::W, U, U, 0xff);
        self.a.str(Width::W, U, STATE, state::FTAGS as i32);
        if note.1 == 0 {
            return;
        }
        if self.window.is_some() {
            return self.note_long(note);
        }
        self.eip_to(U, note.0);
        self.a.str(Width::W, U, STATE, state::FIP as i32);
        self.a.mov_imm(Size::W, U, note.1 as u64);
        self.a.str(Width::W, U, STATE, state::FNOTE as i32);
    }

    /// On a back edge that `fits` `head`: writes back what the head does not
    /// track, so the loop body can run again with its registers as they are.
    pub(super) fn x87_loop_back(&mut self, head: &X87Block) {
        let extra = self.x87.dirty & !head.dirty;
        self.write_back(extra, extra);
        if self.x87.meta {
            self.write_meta(self.x87.note);
        }
    }

    /// Establishes `head` on entry from outside the loop: loads the cached
    /// slots and checks the tags it relies on, or leaves for the interpreter.
    pub(super) fn x87_loop_prologue(&mut self, head: X87Block, eip: u32) {
        let (bail, done) = (self.a.label(), self.a.label());
        self.x87_enter(bail);
        let before = self.x87;
        for i in 0..8 {
            if head.full & 1 << i != 0 {
                self.x87_need(i, true, bail);
            } else if head.empty & 1 << i != 0 {
                self.x87_need(i, false, bail);
            }
        }
        if head.rc_checked {
            self.check_rc_nearest(bail);
        }
        if head.fpcr {
            self.x87_fpcr();
        }
        for i in 0..8 {
            if head.cached & 1 << i != 0 {
                self.st_val(i, bail);
            }
        }
        self.a.b(done);
        self.x87_bail(bail, before, eip);
        self.a.bind(done);
        self.x87 = head;
    }

    /// Leaves unless `v` needs no flag but PE: not infinite, NaN or denormal, and a
    /// zero only when one of `zero_needs` (factors, or a dividend) is zero.
    fn check_result(&mut self, v: V, zero_needs: Option<(V, Option<V>)>, bail: Label) {
        let ok = self.a.label();
        self.a.fmov_xd(T_A, v);
        self.a.ubfx(Size::X, T_B, T_A, 52, 11);
        self.a.add_imm(Size::W, T_C, T_B, 2);
        self.a.tbnz(T_C, 11, bail);
        self.a.sub_imm(Size::W, T_C, T_B, 1);
        self.a.cbz(Size::W, T_C, bail);
        self.a.cbnz(Size::W, T_B, ok);
        self.a.lsl_imm(Size::X, T_C, T_A, 1);
        self.a.cbnz(Size::X, T_C, bail);
        if let Some((x, y)) = zero_needs {
            for f in [Some(x), y].into_iter().flatten() {
                self.a.fmov_xd(T_C, f);
                self.a.lsl_imm(Size::X, T_C, T_C, 1);
                self.a.cbz(Size::X, T_C, ok);
            }
            self.a.b(bail);
        }
        self.a.bind(ok);
    }

    /// Sets PE unless FR is exactly `x` op `y` (op as in `fp2`, or SQRT of `x`);
    /// skipped once PE is set, as it is sticky.
    fn track_inexact(&mut self, op: u32, x: V, y: V) {
        let done = self.a.label();
        self.a.tbnz(SW, PE_SHIFT, done);
        match op {
            2 | 3 => {
                let nearest = self.a.label();
                self.a.ldr(Width::W, T_B, STATE, state::FCW as i32);
                self.a.ubfx(Size::W, T_B, T_B, 10, 2);
                self.a.cbz(Size::W, T_B, nearest);
                self.a.msr(sysreg::FPSR, ZR);
                self.a.fp2(true, op, E1, x, y);
                self.a.mrs(T_B, sysreg::FPSR);
                self.a.ubfx(Size::W, T_B, T_B, 4, 1);
                self.flag_nonzero_to_pe(T_B);
                self.a.b(done);
                self.a.bind(nearest);
                let sub = op == 3;
                self.a.fp2(true, 3, E1, FR, x);
                self.a.fp2(true, 3, E2, FR, E1);
                self.a.fp2(true, 3, E2, x, E2);
                self.a.fp2(true, if sub { 2 } else { 3 }, E1, y, E1);
                if sub {
                    self.a.fp2(true, 3, E1, E2, E1);
                } else {
                    self.a.fp2(true, 2, E1, E2, E1);
                }
            }
            SQRT => self.a.fmadd_d(true, E1, FR, FR, x),
            0 => self.a.fmadd_d(true, E1, x, y, FR),
            _ => self.a.fmadd_d(true, E1, FR, y, x),
        }
        self.a.fmov_xd(T_B, E1);
        self.a.lsl_imm(Size::X, T_B, T_B, 1);
        self.flag_nonzero_to_pe(T_B);
        self.a.bind(done);
    }

    /// The 80-bit ST(i) into `m` (significand) and `s` (sign and exponent).
    fn fget(&mut self, i: usize, m: Reg, s: Reg) {
        let (stale, zero, done) = (self.a.label(), self.a.label(), self.a.label());
        self.phys(i);
        self.a.ldr(Width::W, T_E, STATE, state::FP80_STALE as i32);
        self.a.lsrv(Size::W, T_E, T_E, P);
        self.a.tbnz(T_E, 0, stale);
        self.a.add_shift(Size::X, U, STATE, P, Shift::Lsl, 3);
        self.a.ldr_at(Width::X, m, U, state::MM as i32);
        self.a.add_shift(Size::X, U, STATE, P, Shift::Lsl, 1);
        self.a.ldr_at(Width::H, s, U, state::FSE as i32);
        self.a.b(done);
        // Only zeros and normal doubles reach `fp64`.
        self.a.bind(stale);
        self.a.add_shift(Size::X, U, STATE, P, Shift::Lsl, 3);
        self.a.ldr_at(Width::X, T_C, U, state::FP64 as i32);
        self.a.ubfx(Size::X, T_E, T_C, 52, 11);
        self.a.cbz(Size::W, T_E, zero);
        self.a.lsl_imm(Size::X, m, T_C, 11);
        let ok = self.a.logic_imm(Logic::Orr, Size::X, m, m, 1 << 63);
        assert!(ok);
        self.a.add_imm(Size::W, s, T_E, 0xc00);
        self.a.add_imm(Size::W, s, s, 0x3000);
        self.a.lsr_imm(Size::X, U, T_C, 63);
        self.a.logic_shift(Logic::Orr, false, Size::W, s, s, U, Shift::Lsl, 15);
        self.a.b(done);
        self.a.bind(zero);
        self.a.movz(Size::X, m, 0, 0);
        self.a.lsr_imm(Size::X, s, T_C, 63);
        self.a.lsl_imm(Size::W, s, s, 15);
        self.a.bind(done);
    }

    fn write_phys(&mut self, m: Reg, s: Reg) {
        self.a.add_shift(Size::X, U, STATE, P, Shift::Lsl, 3);
        self.a.str_at(Width::X, m, U, state::MM as i32);
        self.a.add_shift(Size::X, U, STATE, P, Shift::Lsl, 1);
        self.a.str_at(Width::H, s, U, state::FSE as i32);
        self.a.movz(Size::W, U, 1, 0);
        self.a.lslv(Size::W, U, U, P);
        self.set_tag(7, true);
        for at in [state::FP64_VALID, state::FP80_STALE] {
            self.a.ldr(Width::W, T_E, STATE, at as i32);
            self.a.bic(Size::W, T_E, T_E, U);
            self.a.str(Width::W, T_E, STATE, at as i32);
        }
    }

    fn fpush(&mut self) {
        self.phys(7);
        self.write_phys(M, S);
        self.a.bfi(Size::W, SW, P, 11, 3);
        self.x87.d = (self.x87.d + 7) & 7;
        let bit = 1u8 << self.slot(0);
        self.x87.full |= bit;
        self.x87.empty &= !bit;
        self.x87.cached &= !bit;
        self.x87.dirty &= !bit;
    }

    fn fpop(&mut self) {
        self.set_tag(0, false);
        self.a.ubfx(Size::W, P, SW, 11, 3);
        self.a.add_imm(Size::W, P, P, 1);
        self.a.bfi(Size::W, SW, P, 11, 3);
        let bit = 1u8 << self.slot(0);
        self.x87.full &= !bit;
        self.x87.empty |= bit;
        if self.x87.dirty & bit == 0 {
            self.x87.cached &= !bit;
        }
        self.x87.d = (self.x87.d + 1) & 7;
    }

    fn clear_c1(&mut self) {
        self.and_imm(Size::W, SW, SW, !C1 as u64);
    }

    /// Ors PE into SW when `r` is non-zero.
    fn flag_nonzero_to_pe(&mut self, r: Reg) {
        let zero = self.a.label();
        self.a.cbz(Size::X, r, zero);
        let ok = self.a.logic_imm(Logic::Orr, Size::W, SW, SW, 1 << PE_SHIFT);
        assert!(ok);
        self.a.bind(zero);
    }

    /// Leaves unless the x87 rounding control is nearest.
    fn check_rc_nearest(&mut self, bail: Label) {
        if self.x87.rc_checked {
            return;
        }
        self.x87.rc_checked = true;
        self.a.ldr(Width::W, T_A, STATE, state::FCW as i32);
        self.a.ubfx(Size::W, T_A, T_A, 10, 2);
        self.a.cbnz(Size::W, T_A, bail);
    }

    fn x87_commit(&mut self, eip: u32, insn: &Insn, seg: Option<u8>) {
        let fop = ((insn.op as u32 & 7) << 8) | insn.modrm as u32;
        self.x87.meta = true;
        self.x87.note = (eip, 1 << 31 | fop);
        if let Some(seg) = seg {
            if self.window.is_some() {
                self.note_long_operand(seg);
            } else if self.seg.is_some() || seg >= 4 {
                self.a.ldr(Width::W, U, STATE, state::seg_base(seg as usize) as i32);
                self.a.sub(Size::W, U, T_ADDR, U);
                self.a.str(Width::W, U, STATE, state::FDP as i32);
            } else {
                self.a.str(Width::W, T_ADDR, STATE, state::FDP as i32);
            }
            if self.window.is_none() && self.x87.fds != 0x100 | seg as u32 {
                self.x87.fds = 0x100 | seg as u32;
                self.a.movz(Size::W, U, self.x87.fds, 0);
                self.a.str(Width::W, U, STATE, state::FDSEG as i32);
            }
        }
    }

    /// The f64 bits of the 80-bit M and S into T_C, rounded to nearest as in
    /// `F80::to_f64`; leaves unless zero or normal in f64 range.
    #[allow(clippy::wrong_self_convention)]
    fn to_f64(&mut self, bail: Label, wide: Wide) {
        let (slow, done) = (self.a.label(), self.a.label());
        self.and_imm(Size::W, T_A, S, 0x7fff);
        self.a.mov_imm(Size::W, T_C, 0x3c01);
        self.a.sub(Size::W, T_B, T_A, T_C);
        self.a.tbnz(T_B, 31, slow);
        self.a.add_imm(Size::W, T_C, T_B, 3);
        self.a.lsr_imm(Size::W, T_C, T_C, 11);
        self.a.cbnz(Size::W, T_C, slow);
        self.a.tbz(M, 63, bail);
        if let Wide::To(inexact) = wide {
            self.and_imm(Size::X, T_C, M, 0x7ff);
            self.a.cbnz(Size::X, T_C, inexact);
        }
        self.a.lsr_imm(Size::X, T_C, M, 11);
        if matches!(wide, Wide::Round) {
            self.and_imm(Size::X, T_A, M, 0x7ff);
            self.and_imm(Size::X, T_E, T_C, 1);
            self.a.add(Size::X, T_A, T_A, T_E);
            self.a.add_imm(Size::X, T_A, T_A, 0x3ff);
            self.a.lsr_imm(Size::X, T_A, T_A, 11);
        }
        self.and_imm(Size::X, T_C, T_C, (1 << 52) - 1);
        self.a.add_imm(Size::W, T_B, T_B, 1);
        self.a.logic_shift(Logic::Orr, false, Size::X, T_C, T_C, T_B, Shift::Lsl, 52);
        if matches!(wide, Wide::Round) {
            self.a.add(Size::X, T_C, T_C, T_A);
        }
        self.a.lsr_imm(Size::W, T_E, S, 15);
        self.a.logic_shift(Logic::Orr, false, Size::X, T_C, T_C, T_E, Shift::Lsl, 63);
        self.a.b(done);
        self.a.bind(slow);
        self.a.cbnz(Size::W, T_A, bail);
        self.a.cbnz(Size::X, M, bail);
        self.a.lsr_imm(Size::W, T_E, S, 15);
        self.a.lsl_imm(Size::X, T_C, T_E, 63);
        self.a.bind(done);
    }

    /// The signed integer in T_A as an exact 80-bit M and S.
    fn int_to_f80(&mut self) {
        let done = self.a.label();
        self.a.movz(Size::X, M, 0, 0);
        self.a.movz(Size::W, S, 0, 0);
        self.a.cbz(Size::X, T_A, done);
        self.a.asr_imm(Size::X, T_B, T_A, 63);
        self.a.eor(Size::X, T_C, T_A, T_B);
        self.a.sub(Size::X, T_C, T_C, T_B);
        self.a.clz(Size::X, T_E, T_C);
        self.a.lslv(Size::X, M, T_C, T_E);
        self.a.mov_imm(Size::W, S, 0x403e);
        self.a.sub(Size::W, S, S, T_E);
        self.and_imm(Size::W, T_B, T_B, 1);
        self.a.logic_shift(Logic::Orr, false, Size::W, S, S, T_B, Shift::Lsl, 15);
        self.a.bind(done);
    }

    /// FLD of a quiet NaN or infinity, whose raw bits are in T_A: pushes
    /// it in the 80-bit form, uncached, and ends the block after it.
    fn fld_special(&mut self, at: Label, src: Src, bail: Label, insn: &Insn, eip: u32, seg: Option<u8>) {
        self.linear = true;
        self.a.bind(at);
        let (frac, quiet, shift, sign) = if src == Src::F32 { (23, 22, 40, 31) } else { (52, 51, 11, 63) };
        self.a.ubfx(Size::X, M, T_A, 0, frac);
        let inf = self.a.label();
        self.a.cbz(Size::X, M, inf);
        self.a.tbz(M, quiet, bail);
        self.a.bind(inf);
        self.a.lsl_imm(Size::X, M, M, shift);
        let ok = self.a.logic_imm(Logic::Orr, Size::X, M, M, 1 << 63);
        assert!(ok);
        self.a.ubfx(Size::X, S, T_A, sign, 1);
        self.a.lsl_imm(Size::W, S, S, 15);
        let ok = self.a.logic_imm(Logic::Orr, Size::W, S, S, 0x7fff);
        assert!(ok);
        self.clear_c1();
        self.fpush();
        self.x87_commit(eip, insn, seg);
        self.end_after(eip, insn);
    }

    /// FLD m32 of a denormal, whose bits are in T_A: FB = its exact double,
    /// built with integer operations (FPCR may flush denormals), and DE set.
    fn fld_denormal(&mut self, at: Label, back: Label) {
        self.a.bind(at);
        self.a.ubfx(Size::W, T_B, T_A, 0, 23);
        self.a.clz(Size::W, T_C, T_B);
        self.a.add_imm(Size::W, T_E, T_C, 21);
        self.a.lslv(Size::X, T_B, T_B, T_E);
        self.and_imm(Size::X, T_B, T_B, (1 << 52) - 1);
        self.a.mov_imm(Size::W, T_E, 1023 - 149 + 31);
        self.a.sub(Size::W, T_E, T_E, T_C);
        self.a.logic_shift(Logic::Orr, false, Size::X, T_B, T_B, T_E, Shift::Lsl, 52);
        self.a.lsr_imm(Size::W, T_C, T_A, 31);
        self.a.logic_shift(Logic::Orr, false, Size::X, T_B, T_B, T_C, Shift::Lsl, 63);
        self.a.fmov_dx(FB, T_B);
        let ok = self.a.logic_imm(Logic::Orr, Size::W, SW, SW, x86::fpu::exc::DE as u64);
        assert!(ok);
        self.a.b(back);
    }

    /// FST m32 of a quiet NaN or infinity in M and S, which stores without
    /// exceptions; ends the block after it, leaving ST(0) uncached.
    fn fst_special(&mut self, at: Label, pop: bool, bail: Label, insn: &Insn, eip: u32, seg: Option<u8>) {
        self.linear = true;
        self.a.bind(at);
        let inf = self.a.label();
        self.a.tbz(M, 63, bail);
        self.a.lsl_imm(Size::X, T_C, M, 1);
        self.a.cbz(Size::X, T_C, inf);
        self.a.tbz(M, 62, bail);
        self.a.bind(inf);
        self.a.lsr_imm(Size::X, T_C, T_C, 41);
        self.a.mov_imm(Size::W, T_A, 0xff << 23);
        self.a.orr(Size::W, T_C, T_C, T_A);
        self.a.lsr_imm(Size::W, T_A, S, 15);
        self.a.logic_shift(Logic::Orr, false, Size::W, T_C, T_C, T_A, Shift::Lsl, 31);
        self.store(Width::W, T_C);
        if pop {
            self.fpop();
        }
        self.x87_commit(eip, insn, seg);
        self.end_after(eip, insn);
    }

    /// The memory operand at T_ADDR as f64 in `dst`; leaves for NaNs,
    /// infinities and denormals, which the interpreter flags.
    fn load_src(&mut self, src: Src, dst: V, bail: Label) {
        self.load_src_or(src, dst, bail, None);
    }

    /// As `load_src`, but a float with an all-ones exponent goes to `special`
    /// with its bits in T_A.
    fn load_src_or(&mut self, src: Src, dst: V, bail: Label, special: Option<Label>) {
        self.load_src_with(src, dst, bail, special, None);
    }

    /// As `load_src_or`, but an f32 denormal goes to `denormal` with its bits in T_A.
    fn load_src_with(&mut self, src: Src, dst: V, bail: Label, special: Option<Label>, denormal: Option<Label>) {
        let special = special.unwrap_or(bail);
        match src {
            Src::F32 => {
                let ok = self.a.label();
                self.a.ldr(Width::W, T_A, T_ADDR, 0);
                self.a.ubfx(Size::W, T_B, T_A, 23, 8);
                self.a.add_imm(Size::W, T_C, T_B, 1);
                self.a.tbnz(T_C, 8, special);
                self.a.cbnz(Size::W, T_B, ok);
                self.a.lsl_imm(Size::W, T_C, T_A, 1);
                self.a.cbnz(Size::W, T_C, denormal.unwrap_or(bail));
                self.a.bind(ok);
                self.a.fmov_sw(dst, T_A);
                self.a.fp1(false, 5, dst, dst);
            }
            Src::F64 => {
                let ok = self.a.label();
                self.a.ldr(Width::X, T_A, T_ADDR, 0);
                self.a.ubfx(Size::X, T_B, T_A, 52, 11);
                self.a.add_imm(Size::W, T_C, T_B, 1);
                self.a.tbnz(T_C, 11, special);
                self.a.cbnz(Size::W, T_B, ok);
                self.a.lsl_imm(Size::X, T_C, T_A, 1);
                self.a.cbnz(Size::X, T_C, bail);
                self.a.bind(ok);
                self.a.fmov_dx(dst, T_A);
            }
            Src::I32 => {
                self.a.ldr(Width::W, T_A, T_ADDR, 0);
                self.a.scvtf(true, Size::W, dst, T_A);
            }
            Src::I16 => {
                self.a.ldrs(Width::H, Size::W, T_A, T_ADDR, 0);
                self.a.scvtf(true, Size::W, dst, T_A);
            }
        }
    }

    /// `a` op `b`, or the reverse, by the ModRM operation; result in FR.
    /// Arithmetic whose operand ST(`kept`) survives and lies between two
    /// doubles. Ends the block after it, leaving that register uncached.
    fn arith_wide(&mut self, at: Label, kept: usize, bail: Label, insn: &Insn, eip: u32) {
        self.a.bind(at);
        self.fget(kept, M, S);
        self.to_f64(bail, Wide::Round);
        self.a.fmov_dx(FB, T_C);
        let dst = (insn.modrm & 7) as usize - kept;
        let v = self.st_rounded(dst, bail);
        let (a, b) = if kept == 0 { (FB, v) } else { (v, FB) };
        self.arith(insn.reg(), a, b, bail);
        self.fset(dst, FR);
        self.x87_commit(eip, insn, None);
        self.end_after(eip, insn);
    }

    fn arith(&mut self, reg: usize, a: V, b: V, bail: Label) {
        let (x, y) = if reg == 5 || reg == 7 { (b, a) } else { (a, b) };
        let op = match reg {
            0 => 2,
            1 => 0,
            4 | 5 => 3,
            _ => 1,
        };
        self.a.fp2(true, op, FR, x, y);
        let zero_needs = match op {
            0 => Some((x, Some(y))),
            1 => Some((x, None)),
            _ => None,
        };
        self.check_result(FR, zero_needs, bail);
        self.track_inexact(op, x, y);
        self.apply_precision(bail);
        self.clear_c1();
    }

    /// Single precision rounds the significand to 24 bits and keeps the exponent range.
    fn apply_precision(&mut self, bail: Label) {
        let (normal, inexact_known, done, wide) = (self.a.label(), self.a.label(), self.a.label(), self.a.label());
        self.a.tbz(SW, SINGLE, done);
        self.a.fp1(true, 4, FS, FR);
        self.a.fmov_ws(T_A, FS);
        self.a.ubfx(Size::W, T_B, T_A, 23, 8);
        self.a.add_imm(Size::W, T_C, T_B, 2);
        self.a.tbnz(T_C, 8, wide);
        self.a.sub_imm(Size::W, T_C, T_B, 1);
        self.a.cbz(Size::W, T_C, wide);
        self.a.cbnz(Size::W, T_B, normal);
        self.a.lsl_imm(Size::W, T_B, T_A, 1);
        self.a.cbnz(Size::W, T_B, wide);
        self.a.fmov_xd(T_B, FR);
        self.a.lsl_imm(Size::X, T_B, T_B, 1);
        self.a.cbz(Size::X, T_B, done);
        self.a.b(wide);
        self.a.bind(normal);
        self.a.fp1(false, 5, E1, FS);
        self.a.tbnz(SW, PE_SHIFT, inexact_known);
        self.a.fcm(Fcm::Eq, true, E2, E1, FR);
        self.a.fmov_xd(T_B, E2);
        self.a.mvn(Size::X, T_B, T_B);
        self.flag_nonzero_to_pe(T_B);
        self.a.bind(inexact_known);
        self.a.fp1(true, 0, FR, E1);
        self.a.b(done);
        // Near or past the ends of f32's range: precision control keeps the
        // exponent, so round the double's significand to 24 bits, to nearest even.
        self.a.bind(wide);
        self.a.ldr(Width::W, T_C, STATE, state::FCW as i32);
        self.a.ubfx(Size::W, T_C, T_C, 10, 2);
        self.a.cbnz(Size::W, T_C, bail);
        self.a.fmov_xd(T_B, FR);
        self.a.ubfx(Size::X, T_C, T_B, 52, 11);
        self.a.cbz(Size::W, T_C, bail);
        self.a.add_imm(Size::W, T_C, T_C, 1);
        self.a.tbnz(T_C, 11, bail);
        self.and_imm(Size::X, T_C, T_B, 0x1fff_ffff);
        self.a.cbz(Size::X, T_C, done);
        self.a.ubfx(Size::X, T_E, T_B, 29, 1);
        self.a.add(Size::X, T_B, T_B, T_E);
        self.a.mov_imm(Size::X, T_E, 0x0fff_ffff);
        self.a.add(Size::X, T_B, T_B, T_E);
        self.and_imm(Size::X, T_B, T_B, !0x1fff_ffffu64);
        self.a.ubfx(Size::X, T_C, T_B, 52, 11);
        self.a.add_imm(Size::W, T_C, T_C, 1);
        self.a.tbnz(T_C, 11, bail);
        let ok = self.a.logic_imm(Logic::Orr, Size::W, SW, SW, 1 << PE_SHIFT);
        assert!(ok);
        self.a.fmov_dx(FR, T_B);
        self.a.bind(done);
    }

    /// FCOM's condition codes for `a` against `b`.
    fn set_cc(&mut self, a: V, b: V) {
        self.a.mov_imm(Size::W, T_A, (C0 | C1 | C2 | C3) as u64);
        self.a.bic(Size::W, SW, SW, T_A);
        self.a.fcm(Fcm::Eq, true, FR, a, b);
        self.a.fmov_xd(T_A, FR);
        self.and_imm(Size::W, T_A, T_A, 1);
        self.a.logic_shift(Logic::Orr, false, Size::W, SW, SW, T_A, Shift::Lsl, 14);
        self.a.fcm(Fcm::Gt, true, FR, b, a);
        self.a.fmov_xd(T_A, FR);
        self.and_imm(Size::W, T_A, T_A, 1);
        self.a.logic_shift(Logic::Orr, false, Size::W, SW, SW, T_A, Shift::Lsl, 8);
    }

    /// `src` rounded to an integral value into `dst` by the control word's RC.
    fn round_by_rc(&mut self, dst: V, src: V) {
        let (z, m, p, done) = (self.a.label(), self.a.label(), self.a.label(), self.a.label());
        self.a.ldr(Width::W, T_E, STATE, state::FCW as i32);
        self.a.ubfx(Size::W, T_E, T_E, 10, 2);
        self.a.tbnz(T_E, 0, z);
        self.a.tbnz(T_E, 1, p);
        self.a.fp1(true, 8, dst, src);
        self.a.b(done);
        self.a.bind(z);
        self.a.tbz(T_E, 1, m);
        self.a.fp1(true, 11, dst, src);
        self.a.b(done);
        self.a.bind(m);
        self.a.fp1(true, 10, dst, src);
        self.a.b(done);
        self.a.bind(p);
        self.a.fp1(true, 9, dst, src);
        self.a.bind(done);
    }
}

impl Emit {
    /// FXSAVE and FXRSTOR in flat or 64-bit code. The interpreter takes unaligned or
    /// wrapping images, MMX state the host has yet to apply, and an FXRSTOR
    /// that changes FCW or MXCSR's control bits or leaves an x87 exception pending.
    pub(super) fn fxsave_fxrstor(&mut self, insn: &Insn, eip: u32) -> bool {
        let Some(m) = insn.mem else { return false };
        let window = self.window.is_some();
        if !window {
            self.x87_state_flush();
            self.x87 = X87Block::default();
            self.leave_x87_fp();
            self.xmm_flush();
        }
        self.mem_ea(insn, &m, 512, insn.reg() == 0);
        let slow = self.a.label();
        self.a.ldr(Width::W, T_B, STATE, if window { state::long::SSE_OK } else { state::SSE_OK } as i32);
        self.a.cbz(Size::W, T_B, slow);
        self.and_imm(Size::W, T_B, T_ADDR, 15);
        self.a.cbnz(Size::W, T_B, slow);
        if !insn.code64 {
            self.a.add_imm(Size::X, T_B, T_ADDR, 511);
            self.a.lsr_imm(Size::X, T_B, T_B, 32);
            self.a.cbnz(Size::W, T_B, slow);
        }
        if insn.reg() == 0 {
            self.fxsave(slow, insn.op64);
        } else {
            self.fxrstor(slow, insn.op64);
        }
        self.cold_exit(slow, eip);
        true
    }

    /// The XMM registers of long mode are left to `long::x87`. With `op64`,
    /// the pointers have 64 bits and no selectors.
    fn fxsave(&mut self, slow: Label, op64: bool) {
        for at in [state::MM_USED, state::FINIT] {
            self.a.ldr(Width::W, T_B, STATE, at as i32);
            self.a.cbnz(Size::W, T_B, slow);
        }
        self.stored = true;
        let (r3, r4) = (Reg(3), Reg(4));
        self.a.ldr(Width::W, T_A, STATE, state::FCW as i32);
        self.a.ldr(Width::H, T_B, STATE, state::FSW as i32);
        self.a.add_shift(Size::X, T_A, T_A, T_B, Shift::Lsl, 16);
        self.a.ldr(Width::W, T_B, STATE, state::FTAGS as i32);
        self.a.add_shift(Size::X, T_A, T_A, T_B, Shift::Lsl, 32);
        let no_note = self.a.label();
        self.a.ldr(Width::W, T_C, STATE, state::FNOTE as i32);
        self.a.ldr(Width::W, T_B, STATE, state::FOP as i32);
        self.a.ldr(Width::W, r3, STATE, state::FCS as i32);
        self.a.cbz(Size::W, T_C, no_note);
        self.and_imm(Size::W, T_B, T_C, 0x7ff);
        self.a.ldr(Width::W, r3, STATE, state::CS_SEL as i32);
        self.a.bind(no_note);
        self.a.add_shift(Size::X, T_A, T_A, T_B, Shift::Lsl, 48);
        if op64 {
            self.a.ldr(Width::X, T_RES, STATE, state::FIP as i32);
        } else {
            self.a.ldr(Width::W, T_RES, STATE, state::FIP as i32);
            self.a.add_shift(Size::X, T_RES, T_RES, r3, Shift::Lsl, 32);
        }
        self.a.stp(Size::X, T_A, T_RES, T_ADDR, 0);
        let fds = self.a.label();
        self.a.ldr(Width::W, T_A, STATE, state::FDP as i32);
        self.a.ldr(Width::W, T_C, STATE, state::FDSEG as i32);
        self.a.ldr(Width::W, T_B, STATE, state::FDS as i32);
        self.a.cbz(Size::W, T_C, fds);
        let sels = [state::ES_SEL, state::CS_SEL, state::SS_SEL, state::DS_SEL, state::FS_SEL, state::GS_SEL];
        for (i, at) in sels.into_iter().enumerate() {
            let next = self.a.label();
            self.and_imm(Size::W, T_D, T_C, 7);
            if i != 0 {
                self.a.sub_imm(Size::W, T_D, T_D, i as u32);
            }
            self.a.cbnz(Size::W, T_D, next);
            self.a.ldr(Width::W, T_B, STATE, at as i32);
            self.a.b(fds);
            self.a.bind(next);
        }
        self.a.b(slow);
        self.a.bind(fds);
        if op64 {
            self.a.ldr(Width::X, T_A, STATE, state::FDP as i32);
        } else {
            self.a.add_shift(Size::X, T_A, T_A, T_B, Shift::Lsl, 32);
        }
        self.a.mrs(T_B, sysreg::FPSR);
        self.a.ldr(Width::W, T_C, STATE, state::FPSR as i32);
        self.a.orr(Size::W, T_B, T_B, T_C);
        self.a.ldr(Width::W, T_RES, STATE, state::MXCSR as i32);
        for (bit, to) in [(0, 0), (1, 2), (2, 3), (3, 4), (4, 5)] {
            self.a.ubfx(Size::W, T_D, T_B, bit, 1);
            self.a.logic_shift(Logic::Orr, false, Size::W, T_RES, T_RES, T_D, Shift::Lsl, to);
        }
        self.a.mov_imm(Size::W, T_B, x86::cpu::mxcsr::WRITABLE as u64);
        self.a.add_shift(Size::X, T_RES, T_RES, T_B, Shift::Lsl, 32);
        self.a.stp(Size::X, T_A, T_RES, T_ADDR, 16);
        self.a.ldr(Width::W, T_E, STATE, state::FSW as i32);
        self.a.ubfx(Size::W, T_E, T_E, 11, 3);
        self.a.ldr(Width::W, T_D, STATE, state::FP80_STALE as i32);
        for i in 0..8 {
            let (stale, zero, done) = (self.a.label(), self.a.label(), self.a.label());
            self.a.add_imm(Size::W, r4, T_E, i);
            self.and_imm(Size::W, r4, r4, 7);
            self.a.lsrv(Size::W, T_C, T_D, r4);
            self.a.tbnz(T_C, 0, stale);
            self.a.add_shift(Size::X, T_C, STATE, r4, Shift::Lsl, 3);
            self.a.ldr_at(Width::X, T_A, T_C, state::MM as i32);
            self.a.add_shift(Size::X, T_C, STATE, r4, Shift::Lsl, 1);
            self.a.ldr_at(Width::H, T_B, T_C, state::FSE as i32);
            self.a.b(done);
            // Only zeros and normal doubles reach `fp64`.
            self.a.bind(stale);
            self.a.add_shift(Size::X, T_C, STATE, r4, Shift::Lsl, 3);
            self.a.ldr_at(Width::X, T_C, T_C, state::FP64 as i32);
            self.a.ubfx(Size::X, T_B, T_C, 52, 11);
            self.a.cbz(Size::W, T_B, zero);
            self.a.lsl_imm(Size::X, T_A, T_C, 11);
            let ok = self.a.logic_imm(Logic::Orr, Size::X, T_A, T_A, 1 << 63);
            assert!(ok);
            self.a.add_imm(Size::W, T_B, T_B, 0xc00);
            self.a.add_imm(Size::W, T_B, T_B, 0x3000);
            self.a.lsr_imm(Size::X, T_C, T_C, 63);
            self.a.logic_shift(Logic::Orr, false, Size::W, T_B, T_B, T_C, Shift::Lsl, 15);
            self.a.b(done);
            self.a.bind(zero);
            self.a.movz(Size::X, T_A, 0, 0);
            self.a.lsr_imm(Size::X, T_B, T_C, 63);
            self.a.lsl_imm(Size::W, T_B, T_B, 15);
            self.a.bind(done);
            self.a.stp(Size::X, T_A, T_B, T_ADDR, 32 + 16 * i as i32);
        }
        if self.window.is_some() {
            return;
        }
        for n in 0..8 {
            self.a.ldr_q(W0, STATE, (state::XMM + 16 * n) as i32);
            self.a.str_q(W0, T_ADDR, 160 + 16 * n as i32);
        }
    }

    fn fxrstor(&mut self, slow: Label, op64: bool) {
        let (r3, r4, r5, r6) = (Reg(3), Reg(4), Reg(5), Reg(6));
        // An x87 exception pending before or after needs FERR# and the
        // x87_base/mmx_ok checks redone.
        self.a.ldr(Width::W, T_B, STATE, state::FSW as i32);
        self.a.tbnz(T_B, 7, slow);
        // Touches both pages the image can span before anything changes.
        self.a.ldr(Width::X, T_B, T_ADDR, 504);
        self.a.ldp(Size::X, T_A, T_RES, T_ADDR, 0);
        self.a.ldp(Size::X, r3, r4, T_ADDR, 16);
        self.and_imm(Size::W, T_B, T_A, 0xffff);
        let ok = self.a.logic_imm(Logic::Orr, Size::W, T_B, T_B, 0x40);
        assert!(ok);
        self.a.ldr(Width::W, T_C, STATE, state::FCW as i32);
        self.a.eor(Size::W, T_B, T_B, T_C);
        self.a.cbnz(Size::W, T_B, slow);
        self.a.ubfx(Size::W, T_D, T_A, 16, 16);
        self.a.bic(Size::W, T_E, T_D, T_C);
        self.and_imm(Size::W, T_E, T_E, 0x3f);
        self.a.cbnz(Size::W, T_E, slow);
        self.a.ldr(Width::W, T_C, STATE, state::MXCSR as i32);
        self.a.eor(Size::W, T_C, T_C, r4);
        self.a.lsr_imm(Size::W, T_C, T_C, 6);
        self.a.cbnz(Size::W, T_C, slow);
        self.a.str(Width::W, r4, STATE, state::MXCSR as i32);
        self.a.str(Width::W, ZR, STATE, state::FPSR as i32);
        self.a.msr(sysreg::FPSR, ZR);
        self.a.mov_imm(Size::W, T_B, 0x8080);
        self.a.bic(Size::W, T_D, T_D, T_B);
        self.a.str(Width::W, T_D, STATE, state::FSW as i32);
        self.a.ubfx(Size::X, T_B, T_A, 32, 8);
        self.a.str(Width::W, T_B, STATE, state::FTAGS as i32);
        self.a.ubfx(Size::X, T_B, T_A, 48, 11);
        self.a.str(Width::W, T_B, STATE, state::FOP as i32);
        for (from, pointer, sel) in [(T_RES, state::FIP, state::FCS), (r3, state::FDP, state::FDS)] {
            if op64 {
                self.a.str(Width::X, from, STATE, pointer as i32);
                self.a.str(Width::W, ZR, STATE, sel as i32);
                continue;
            }
            self.a.str(Width::W, from, STATE, pointer as i32);
            if self.window.is_some() {
                self.a.str(Width::W, ZR, STATE, pointer as i32 + 4);
            }
            self.a.ubfx(Size::X, T_B, from, 32, 16);
            self.a.str(Width::W, T_B, STATE, sel as i32);
        }
        for at in [state::FNOTE, state::FDSEG, state::FINIT, state::FP64_VALID, state::FP80_STALE, state::MM_USED] {
            self.a.str(Width::W, ZR, STATE, at as i32);
        }
        self.a.ubfx(Size::W, T_E, T_D, 11, 3);
        for i in 0..8 {
            self.a.ldp(Size::X, r5, r6, T_ADDR, 32 + 16 * i as i32);
            self.a.add_imm(Size::W, r4, T_E, i);
            self.and_imm(Size::W, r4, r4, 7);
            self.a.add_shift(Size::X, T_C, STATE, r4, Shift::Lsl, 3);
            self.a.str_at(Width::X, r5, T_C, state::MM as i32);
            self.a.add_shift(Size::X, T_C, STATE, r4, Shift::Lsl, 1);
            self.a.str_at(Width::H, r6, T_C, state::FSE as i32);
        }
        if self.window.is_some() {
            return;
        }
        for n in 0..8 {
            self.a.ldr_q(W0, T_ADDR, 160 + 16 * n as i32);
            self.a.str_q(W0, STATE, (state::XMM + 16 * n) as i32);
        }
        self.xmm = Default::default();
        (self.sse_checked, self.mmx_known) = (0, None);
    }
}
