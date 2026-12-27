//! Translates 64-bit code, and compatibility mode at CPL 3 with flat segments,
//! for the runtime in `runtime::long`. What it does not know goes to the
//! interpreter one instruction at a time.

use a64::{Asm, Cond, Label, Logic, Reg, Shift, Size, Width, ZR, r};
use x86::cpu::{cr4, flags as eflags};
use x86::decode::{CodeSize, Insn, MemOperand, NO_REG, RIP, Rep, decode_as};
use x86::isa::{self, Isa};

use super::{Compiled, flags, x86_cond};
use crate::layout;
use crate::runtime::long::{AF_AUX, ICOUNT, PF_RESULT, SEG_BASE, asm, check_canonical, guest_reg, load_eflags, read_eflags, write_flags};
use crate::runtime::{Entries, STATE};
use crate::state::{self, long, reason};

mod sse;
mod x87;

pub use x87::Window;

const MAX_INSNS: usize = 64;

/// Where the dispatcher takes the next RIP.
const T_F: Reg = Reg(0);
const T_A: Reg = Reg(1);
const T_B: Reg = Reg(2);
const T_C: Reg = Reg(3);
const T_D: Reg = Reg(4);
const T_E: Reg = Reg(5);
const T_RES: Reg = Reg(6);
const T_ADDR: Reg = Reg(7);
/// The link register, and scratch for the assembler's far state accesses.
const RA: Reg = Reg(30);

const FS: u8 = 4;
const GS: u8 = 5;
const SS: usize = 2;
const SP: usize = 4;
const CX: usize = 1;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ow {
    B,
    H,
    D,
    Q,
}

impl Ow {
    /// The width of operands of `insn`, whose even opcodes in the usual
    /// pairs work on bytes.
    fn of(insn: &Insn) -> Ow {
        if insn.op & 1 == 0 { Ow::B } else { Ow::full(insn) }
    }

    fn full(insn: &Insn) -> Ow {
        match (insn.op64, insn.op32) {
            (true, _) => Ow::Q,
            (_, true) => Ow::D,
            _ => Ow::H,
        }
    }

    fn bits(self) -> u32 {
        8 << self as u32
    }

    fn mem(self) -> Width {
        [Width::B, Width::H, Width::W, Width::X][self as usize]
    }

    fn size(self) -> Size {
        if self == Ow::Q { Size::X } else { Size::W }
    }

    fn narrow(self) -> bool {
        matches!(self, Ow::B | Ow::H)
    }

    fn mask(self) -> u64 {
        u64::MAX >> (64 - self.bits())
    }
}

/// A memory operand: the address in `base` plus `disp`.
#[derive(Clone, Copy)]
struct Mem {
    base: Reg,
    disp: i64,
}

enum Step {
    Next,
    /// A conditional branch whose taken side left the block.
    Branch,
    End,
    /// Like `Next`, but interrupts wait until the next instruction is done.
    Shadow,
    Unsupported,
}

pub struct Params<'a> {
    pub rip: u64,
    pub isa: Isa,
    pub block_va: u64,
    pub rt_va: u64,
    pub rt: &'a Entries,
    /// Blocks jump to each other directly, which verify mode does not want.
    pub chain: bool,
    pub user: bool,
    pub code64: bool,
    pub self_check: bool,
}

type Cold = Box<dyn FnOnce(&mut Emit)>;

struct Emit {
    a: Asm,
    block_va: u64,
    rt_va: u64,
    rt: Entries,
    page: u64,
    chain: bool,
    user: bool,
    code64: bool,
    /// The current instruction and the next one.
    at: u64,
    next: u64,
    /// The instruction before held interrupts off until after this one.
    in_shadow: bool,
    /// The arithmetic flags the current instruction must produce.
    need: u8,
    stored: bool,
    chains: Vec<(u32, u32)>,
    /// Code for after the hot path, by the word it was asked for at.
    cold: Vec<(usize, Cold)>,
    /// `state::long::SSE_OK` and `SSE_FP_OK` checks already done (bits 0 and 1).
    sse_checked: u8,
    /// The translator that `x87` borrows, and where the open window starts.
    flat: Option<Box<super::Emit>>,
    window: Option<usize>,
}

pub fn canonical(v: u64) -> bool {
    (v << 16) as i64 >> 16 == v as i64
}

fn decode_for(isa: Isa, code64: bool, mut byte: impl FnMut(u32) -> Option<u8>) -> Option<Insn> {
    let size = if code64 { CodeSize::Bits64 } else { CodeSize::Bits32 };
    decode_as::<()>(size, |i| byte(i).ok_or(())).ok().filter(|insn| isa.runs(isa::needs(insn)))
}

/// `flags::effect`, which knows 32-bit code only.
fn effect(insn: &Insn) -> flags::Effect {
    use flags::{ALL, Effect, Flow};
    let quiet = Effect { reads: 0, writes: 0, may: 0, flow: Flow::Next };
    match insn.op {
        0x63 if insn.code64 => return quiet,
        0xc9 => return quiet,
        0xcf | 0x105 | 0x107 | x86::decode::INVALID => return Effect { reads: ALL, writes: 0, may: 0, flow: Flow::End },
        _ => {}
    }
    let mut plain = *insn;
    // Only opcode groups look at the register field, where REX.R means nothing.
    plain.rex &= !4;
    if insn.op64 && matches!(insn.op, 0xc1) {
        plain.imm = (insn.imm & 63).min(1);
    }
    let e = flags::effect(&plain);
    if matches!(insn.op, 0xdb | 0xdf) {
        // FCOMI leaves the flags alone when it raises an unmasked exception.
        return Effect { writes: 0, may: e.writes, ..e };
    }
    e
}

fn sext8(v: u32) -> i64 {
    v as u8 as i8 as i64
}

fn sext32(v: u32) -> i64 {
    v as i32 as i64
}

/// The displacement of a relative branch.
fn relative(insn: &Insn) -> i64 {
    if matches!(insn.op, 0x70..=0x7f | 0xe0..=0xe3 | 0xeb) { sext8(insn.imm) } else { sext32(insn.imm) }
}

fn lockable(insn: &Insn) -> bool {
    let reg = insn.ext();
    insn.mem.is_some()
        && match insn.op {
            0x00..=0x37 => insn.op & 7 < 2,
            0x80..=0x83 => reg != 7,
            0x86 | 0x87 => true,
            0xf6 | 0xf7 => matches!(reg, 2 | 3),
            0xfe | 0xff => reg < 2,
            0x1ab | 0x1b3 | 0x1bb | 0x1b0 | 0x1b1 | 0x1c0 | 0x1c1 => true,
            0x1ba => reg >= 5,
            0x1c7 => reg == 1,
            _ => false,
        }
}

impl Emit {
    fn new(p: &Params) -> Emit {
        Emit {
            a: asm(),
            block_va: p.block_va,
            rt_va: p.rt_va,
            rt: *p.rt,
            page: p.rip & !0xfff,
            chain: p.chain,
            user: p.user,
            code64: p.code64,
            at: p.rip,
            next: p.rip,
            in_shadow: false,
            need: flags::ALL,
            stored: false,
            chains: Vec::new(),
            cold: Vec::new(),
            sse_checked: 0,
            flat: None,
            window: None,
        }
    }

    /// `rip` as this code sees it: EIP wraps in compatibility mode.
    fn wrap(&self, rip: u64) -> u64 {
        if self.code64 { rip } else { rip & 0xffff_ffff }
    }

    fn on_page(&self, rip: u64) -> bool {
        rip & !0xfff == self.page
    }

    fn branch_to(&mut self, entry: usize) {
        let from = self.block_va + self.a.pos() as u64 * 4;
        self.a.b_offset(((self.rt_va + entry as u64) as i64 - from as i64) as i32 / 4);
    }

    fn call_runtime(&mut self, entry: usize) {
        let from = self.block_va + self.a.pos() as u64 * 4;
        self.a.bl_offset(((self.rt_va + entry as u64) as i64 - from as i64) as i32 / 4);
    }

    fn logic(&mut self, op: Logic, sz: Size, rd: Reg, rn: Reg, imm: u64) {
        let ok = self.a.logic_imm(op, sz, rd, rn, imm);
        assert!(ok, "{imm:#x} is no logical immediate");
    }

    fn needs(&self, f: u8) -> bool {
        self.need & f != 0
    }

    // Leaving the block.

    fn exit_with(&mut self, rip: u64, why: u32) {
        self.a.mov_imm(Size::X, T_F, rip);
        self.a.movz(Size::W, r(1), why, 0);
        self.branch_to(self.rt.exit);
    }

    fn exit_interp(&mut self, rip: u64) {
        self.exit_with(rip, reason::INTERP);
    }

    /// Emits `f` behind the block. Comes before the branch there, so that both are kept or dropped by `truncate_to`.
    fn defer(&mut self, f: impl FnOnce(&mut Emit) + 'static) {
        self.cold.push((self.a.pos(), Box::new(f)));
    }

    /// A label from where the interpreter runs the current instruction instead.
    fn bail(&mut self) -> Label {
        let (l, at) = (self.a.label(), self.at);
        self.defer(move |e| {
            e.a.bind(l);
            e.exit_interp(at);
        });
        l
    }

    fn emit_cold(&mut self) {
        while !self.cold.is_empty() {
            for (_, f) in std::mem::take(&mut self.cold) {
                f(self);
            }
        }
    }

    fn truncate_to(&mut self, start: usize) {
        self.a.truncate(start);
        self.chains.retain(|&(w, _)| (w as usize) < start);
        self.cold.retain(|c| c.0 < start);
        self.truncate_windows(start);
    }

    fn goto_dispatch(&mut self, rip: u64) {
        if self.code64 && !canonical(rip) {
            return self.exit_interp(rip);
        }
        self.a.mov_imm(Size::X, T_F, rip);
        self.branch_to(self.rt.dispatch);
    }

    /// Goes on at `rip`, which must be canonical unless the code falls through to it.
    fn goto(&mut self, rip: u64) {
        if self.code64 && !canonical(rip) {
            return self.exit_interp(rip);
        }
        if !self.chain {
            return self.goto_dispatch(rip);
        }
        if !self.on_page(rip) {
            self.a.mov_imm(Size::X, T_F, rip);
            return self.goto_indirect();
        }
        let slow = self.a.label();
        // Only a backward jump can close a loop of chained blocks.
        if rip <= self.at || self.in_shadow {
            self.a.ldr(Width::W, T_A, STATE, state::PENDING as i32);
            self.a.cbnz(Size::W, T_A, slow);
        }
        self.chains.push((self.a.pos() as u32, rip as u32));
        self.a.b(slow);
        self.a.bind(slow);
        self.goto_dispatch(rip);
    }

    /// Goes on at the RIP in T_F, which must be canonical, with a probe of the
    /// dispatcher's cache here so that each site has its own `br` to predict.
    fn goto_indirect(&mut self) {
        if self.chain {
            let slow = self.a.label();
            let (tag, slot) = (T_E, T_ADDR);
            self.a.ldr(Width::W, T_A, STATE, state::PENDING as i32);
            self.a.cbnz(Size::W, T_A, slow);
            // User code is never on global pages; kernel code nearly always is.
            self.a.ldr(Width::X, tag, STATE, if self.user { long::TAG_V } else { long::TAG_G } as i32);
            self.a.eor(Size::X, tag, tag, T_F);
            self.a.logic_shift(Logic::Eor, false, Size::W, slot, T_F, T_F, Shift::Lsr, 16);
            self.logic(Logic::And, Size::W, slot, slot, layout::VLOOKUP_ENTRIES as u64 - 1);
            self.a.ldr(Width::X, T_B, STATE, state::VLOOKUP as i32);
            self.a.add_shift(Size::X, slot, T_B, slot, Shift::Lsl, 4);
            self.a.ldp_h(Size::X, T_A, T_B, slot, 0);
            self.a.eor(Size::X, T_A, T_A, tag);
            self.a.cbnz(Size::X, T_A, slow);
            self.a.br(T_B);
            self.a.bind(slow);
        }
        self.branch_to(self.rt.dispatch);
    }

    fn runtime_page(&mut self, rd: Reg, offset: usize) {
        let pc = self.block_va + 4 * self.a.pos() as u64;
        self.a.adrp_offset(rd, ((self.rt_va + offset as u64) >> 12) as i64 - (pc >> 12) as i64);
    }

    /// Ends a CALL returning to `next` with `jump`, and pushes the prediction
    /// that `ret_predicted` checks.
    fn call_predicted(&mut self, next: u64, jump: impl FnOnce(&mut Self)) {
        if !self.chain || (self.code64 && !canonical(next)) {
            return jump(self);
        }
        let go = self.a.label();
        self.a.bl(go);
        self.goto(next);
        self.a.bind(go);
        let (top, slot, tag) = (T_A, T_D, T_E);
        self.a.ldr(Width::W, top, STATE, state::RS_TOP as i32);
        self.a.add_imm(Size::W, top, top, 16);
        self.logic(Logic::And, Size::W, top, top, layout::RSTACK_BYTES as u64 - 1);
        // RA is the scratch register of a far access.
        self.a.mov(Size::X, T_C, RA);
        self.a.str(Width::W, top, STATE, state::RS_TOP as i32);
        self.runtime_page(slot, layout::RSTACK);
        self.a.add(Size::X, slot, slot, top);
        self.a.ldr(Width::X, top, STATE, long::TAG_V as i32);
        self.a.mov_imm(Size::X, tag, next);
        self.a.eor(Size::X, tag, tag, top);
        self.a.stp_h(Size::X, tag, T_C, slot, 0);
        jump(self);
    }

    /// Ends a RET to the RIP in T_F, without the dispatcher when the newest
    /// prediction names it. T_F must be canonical.
    fn ret_predicted(&mut self) {
        if self.chain {
            let (top, slot, want, host, tag) = (T_A, T_D, T_E, T_C, T_RES);
            let miss = self.a.label();
            self.a.ldr(Width::W, top, STATE, state::RS_TOP as i32);
            self.runtime_page(slot, layout::RSTACK);
            self.a.add(Size::X, slot, slot, top);
            self.a.ldp_h(Size::X, want, host, slot, 0);
            self.a.sub_imm(Size::W, top, top, 16);
            self.logic(Logic::And, Size::W, top, top, layout::RSTACK_BYTES as u64 - 1);
            self.a.str(Width::W, top, STATE, state::RS_TOP as i32);
            self.a.ldr(Width::W, top, STATE, state::PENDING as i32);
            self.a.cbnz(Size::W, top, miss);
            self.a.ldr(Width::X, tag, STATE, long::TAG_V as i32);
            self.a.eor(Size::X, tag, tag, T_F);
            self.a.eor(Size::X, tag, tag, want);
            self.a.cbnz(Size::X, tag, miss);
            self.a.ret_to(host);
            self.a.bind(miss);
        }
        self.goto_indirect();
    }

    // Addresses and memory.

    fn add_const(&mut self, sz: Size, rd: Reg, rn: Reg, v: i64) {
        let n = v.unsigned_abs();
        if n == 0 {
            if rd != rn || sz == Size::W {
                self.a.mov(sz, rd, rn);
            }
        } else if n < 4096 || (n & 0xfff == 0 && n >> 12 < 4096) {
            let n = n as u32;
            if v < 0 { self.a.sub_imm(sz, rd, rn, n) } else { self.a.add_imm(sz, rd, rn, n) }
        } else {
            let t = if rn == RA { rd } else { RA };
            let v = if sz == Size::W { v as u32 as u64 } else { v as u64 };
            self.a.mov_imm(sz, t, v);
            self.a.add(sz, rd, rn, t);
        }
    }

    /// The register with the base of FS or GS, loaded into RA if need be.
    fn seg_base(&mut self, seg: u8) -> Reg {
        if seg == if self.user { FS } else { GS } {
            return SEG_BASE;
        }
        self.a.ldr(Width::X, RA, STATE, if seg == FS { long::FS_BASE } else { long::GS_BASE } as i32);
        RA
    }

    /// Clobbers T_ADDR. None leaves the instruction to the interpreter.
    fn ea(&mut self, insn: &Insn, m: &MemOperand) -> Option<Mem> {
        let seg = insn.seg_override.filter(|s| *s >= FS);
        let disp = sext32(m.disp);
        if !insn.code64 && !insn.addr32 {
            return None;
        }
        if !insn.addr64 {
            self.ea32(insn, m, T_ADDR);
            let Some(seg) = seg else { return Some(Mem { base: T_ADDR, disp: 0 }) };
            let base = self.seg_base(seg);
            self.a.add(if insn.code64 { Size::X } else { Size::W }, T_ADDR, T_ADDR, base);
            return Some(Mem { base: T_ADDR, disp: 0 });
        }
        let (base, index) = (self.address_reg(m.base, T_F), self.address_reg(m.index, T_A));
        let plain = match (m.base, m.index) {
            (RIP, _) => {
                self.a.mov_imm(Size::X, T_ADDR, self.next.wrapping_add(disp as u64));
                Mem { base: T_ADDR, disp: 0 }
            }
            (NO_REG, NO_REG) if seg.is_some() => {
                let base = self.seg_base(seg?);
                if base == RA {
                    self.a.mov(Size::X, T_ADDR, RA);
                    return Some(Mem { base: T_ADDR, disp });
                }
                return Some(Mem { base, disp });
            }
            (NO_REG, NO_REG) => {
                self.a.mov_imm(Size::X, T_ADDR, disp as u64);
                Mem { base: T_ADDR, disp: 0 }
            }
            (_, NO_REG) => Mem { base, disp },
            (NO_REG, _) => {
                self.a.lsl_imm(Size::X, T_ADDR, index, m.scale as u32);
                Mem { base: T_ADDR, disp }
            }
            _ => {
                self.a.add_shift(Size::X, T_ADDR, base, index, Shift::Lsl, m.scale as u32);
                Mem { base: T_ADDR, disp }
            }
        };
        let Some(seg) = seg else { return Some(plain) };
        let base = self.seg_base(seg);
        self.a.add(Size::X, T_ADDR, plain.base, base);
        Some(Mem { base: T_ADDR, disp: plain.disp })
    }

    /// The effective address of `m` into `rd` in 32 bits, without a segment.
    fn ea32(&mut self, insn: &Insn, m: &MemOperand, rd: Reg) {
        let (base, index) = (self.address_reg(m.base, T_F), self.address_reg(m.index, T_A));
        let disp = sext32(m.disp);
        match (m.base, m.index) {
            (RIP, _) if insn.code64 => self.a.mov_imm(Size::W, rd, self.next.wrapping_add(disp as u64) as u32 as u64),
            (NO_REG, NO_REG) => self.a.mov_imm(Size::W, rd, disp as u32 as u64),
            (_, NO_REG) => self.add_const(Size::W, rd, base, disp),
            (NO_REG, _) => {
                self.a.lsl_imm(Size::W, rd, index, m.scale as u32);
                self.add_const(Size::W, rd, rd, disp);
            }
            _ => {
                self.a.add_shift(Size::W, rd, base, index, Shift::Lsl, m.scale as u32);
                self.add_const(Size::W, rd, rd, disp);
            }
        }
    }

    /// `m` with a displacement that a load or store of `bytes` can encode.
    fn near(&mut self, m: Mem, bytes: i64) -> (Reg, i32) {
        if (-256..256).contains(&m.disp) || (m.disp >= 0 && m.disp % bytes == 0 && m.disp / bytes < 4096) {
            return (m.base, m.disp as i32);
        }
        self.add_const(Size::X, T_ADDR, m.base, m.disp);
        (T_ADDR, 0)
    }

    /// `m` in a form that several accesses of `bytes` can use.
    fn settle(&mut self, m: Mem, bytes: i64) -> Mem {
        let (base, off) = self.near(m, bytes);
        Mem { base, disp: off as i64 }
    }

    fn address(&mut self, m: Mem) -> Reg {
        if m.disp == 0 {
            return m.base;
        }
        self.add_const(Size::X, T_ADDR, m.base, m.disp);
        T_ADDR
    }

    fn load(&mut self, w: Width, rd: Reg, m: Mem) {
        let (base, off) = self.near(m, 1 << w as i64);
        self.a.ldr(w, rd, base, off);
    }

    fn store(&mut self, w: Width, rs: Reg, m: Mem) {
        self.stored = true;
        let (base, off) = self.near(m, 1 << w as i64);
        self.a.str(w, rs, base, off);
    }

    // Registers and operands.

    /// Byte register `n` of `insn` is AH, CH, DH or BH.
    fn high_byte(insn: &Insn, n: usize) -> bool {
        insn.rex == 0 && (4..8).contains(&n)
    }

    /// A register whose low bits are guest register `n` of width `w`; the
    /// rest may be anything. AH and the like go to `scratch`.
    fn read_gpr(&mut self, insn: &Insn, w: Ow, n: usize, scratch: Reg) -> Reg {
        if w == Ow::B && Self::high_byte(insn, n) {
            self.a.ubfx(Size::W, scratch, guest_reg(n - 4), 8, 8);
            return scratch;
        }
        guest_reg(n)
    }

    fn write_gpr(&mut self, insn: &Insn, w: Ow, n: usize, src: Reg) {
        match w {
            Ow::B if Self::high_byte(insn, n) => self.a.bfi(Size::X, guest_reg(n - 4), src, 8, 8),
            Ow::B | Ow::H => self.a.bfi(Size::X, guest_reg(n), src, 0, w.bits()),
            _ if src == guest_reg(n) && w == Ow::Q => {}
            _ => self.a.mov(w.size(), guest_reg(n), src),
        }
    }

    /// The operand ModRM names, from memory into T_A, and where it is. With
    /// `probe`, a memory operand is written back first, so that the store at
    /// the end cannot fault after an instruction that reads the flags has
    /// changed them.
    fn read_rm(&mut self, insn: &Insn, w: Ow, probe: bool) -> Option<(Reg, Option<Mem>)> {
        let Some(m) = insn.mem else { return Some((self.read_gpr(insn, w, insn.rm(), T_A), None)) };
        let m = self.ea(insn, &m)?;
        let m = self.settle(m, w.bits() as i64 / 8);
        self.load(w.mem(), T_A, m);
        if probe {
            self.store(w.mem(), T_A, m);
        }
        Some((T_A, Some(m)))
    }

    fn write_rm(&mut self, insn: &Insn, w: Ow, at: Option<Mem>, src: Reg) {
        match at {
            Some(m) => self.store(w.mem(), src, m),
            None => self.write_gpr(insn, w, insn.rm(), src),
        }
    }

    // Arithmetic.

    fn result_flags(&mut self, res: Reg, a: Reg, b: Reg, logic: bool) {
        if self.needs(flags::PF) {
            self.a.mov(Size::W, PF_RESULT, res);
        }
        if self.needs(flags::AF) {
            if logic {
                self.a.mov(Size::W, AF_AUX, ZR);
            } else {
                self.a.eor(Size::W, AF_AUX, a, b);
                self.a.eor(Size::W, AF_AUX, AF_AUX, res);
            }
        }
    }

    /// Where an ALU operation on `w` that writes guest register `n` may put
    /// its result: there, unless AF still needs an operand it would overwrite.
    fn alu_dst(&self, w: Ow, n: usize, a: Reg, b: Reg) -> Reg {
        let d = guest_reg(n);
        if w.narrow() || (self.needs(flags::AF) && (d == a || d == b)) { T_RES } else { d }
    }

    /// Group-1 operation `op`. Narrow ones need T_RES as `d` and clobber T_C,
    /// T_D and, for ADC and SBB, T_E.
    fn alu(&mut self, op: usize, w: Ow, d: Reg, a: Reg, b: Reg) {
        if w.narrow() {
            return self.alu_narrow(op, w, a, b);
        }
        let (sz, nzcv) = (w.size(), self.needs(flags::NZCV));
        match op {
            0 if nzcv => {
                self.a.adds(sz, d, a, b);
                self.a.cfinv();
            }
            0 => self.a.add(sz, d, a, b),
            1 | 4 | 6 => {
                let kind = [Logic::Orr, Logic::And, Logic::Eor][op / 2 - op / 4];
                self.a.logic(kind, sz, d, a, b);
                if nzcv {
                    self.a.tst(sz, d, d);
                    self.a.cfinv();
                }
            }
            2 => {
                self.a.cfinv();
                self.a.adcs(sz, d, a, b);
                self.a.cfinv();
            }
            3 => self.a.sbcs(sz, d, a, b),
            _ if nzcv => self.a.subs(sz, d, a, b),
            _ => self.a.sub(sz, d, a, b),
        }
        self.result_flags(d, a, b, matches!(op, 1 | 4 | 6));
    }

    /// `alu` with an immediate that an instruction can hold. False when
    /// nothing was emitted.
    fn alu_imm(&mut self, op: usize, w: Ow, d: Reg, a: Reg, imm: i64) -> bool {
        if w.narrow() || matches!(op, 2 | 3) || (self.needs(flags::AF) && d == a) {
            return false;
        }
        let (sz, nzcv) = (w.size(), self.needs(flags::NZCV));
        let logic = matches!(op, 1 | 4 | 6);
        if logic {
            let kind = [Logic::Orr, Logic::And, Logic::Eor][op / 2 - op / 4];
            if !self.a.logic_imm(kind, sz, d, a, imm as u64 & w.mask()) {
                return false;
            }
            if nzcv {
                self.a.tst(sz, d, d);
                self.a.cfinv();
            }
        } else {
            let n = imm.unsigned_abs();
            if !(n < 4096 || (n & 0xfff == 0 && n >> 12 < 4096)) {
                return false;
            }
            // Subtracting n leaves the carry that adding -n does, but not for 0.
            let (n, sub) = (n as u32, (op != 0) != (imm < 0));
            match (sub, nzcv) {
                (true, true) => self.a.subs_imm(sz, d, a, n),
                (true, false) => self.a.sub_imm(sz, d, a, n),
                (false, true) => self.a.adds_imm(sz, d, a, n),
                (false, false) => self.a.add_imm(sz, d, a, n),
            }
            if op == 0 && nzcv {
                self.a.cfinv();
            }
        }
        if self.needs(flags::PF) {
            self.a.mov(Size::W, PF_RESULT, d);
        }
        if self.needs(flags::AF) {
            if logic {
                self.a.mov(Size::W, AF_AUX, ZR);
            } else {
                self.a.eor(Size::W, AF_AUX, a, d);
                if imm & 0x10 != 0 {
                    self.logic(Logic::Eor, Size::W, AF_AUX, AF_AUX, 0x10);
                }
            }
        }
        true
    }

    /// 8- and 16-bit operations are done in the top bits of a W register so
    /// that NZCV come out right. The result goes to T_RES.
    fn alu_narrow(&mut self, op: usize, w: Ow, a: Reg, b: Reg) {
        let shift = 32 - w.bits();
        if matches!(op, 2 | 3) {
            return self.adc_sbb_narrow(op == 3, w, a, b);
        }
        let logic = matches!(op, 1 | 4 | 6);
        let nzcv = self.needs(flags::NZCV);
        let (x, y) = if nzcv { (T_C, T_D) } else { (a, b) };
        if nzcv {
            self.a.lsl_imm(Size::W, x, a, shift);
            self.a.lsl_imm(Size::W, y, b, shift);
        }
        match op {
            0 if nzcv => {
                self.a.adds(Size::W, T_RES, x, y);
                self.a.cfinv();
            }
            0 => self.a.add(Size::W, T_RES, x, y),
            1 | 4 | 6 => {
                let kind = [Logic::Orr, Logic::And, Logic::Eor][op / 2 - op / 4];
                self.a.logic(kind, Size::W, T_RES, x, y);
                if nzcv {
                    self.a.tst(Size::W, T_RES, T_RES);
                    self.a.cfinv();
                }
            }
            _ if nzcv => self.a.subs(Size::W, T_RES, x, y),
            _ => self.a.sub(Size::W, T_RES, x, y),
        }
        if nzcv {
            self.a.lsr_imm(Size::W, T_RES, T_RES, shift);
        }
        self.result_flags(T_RES, a, b, logic);
    }

    /// Carry from a zero-extended sum, N, Z and V from a sign-extended one.
    fn adc_sbb_narrow(&mut self, sub: bool, w: Ow, a: Reg, b: Reg) {
        let width = w.bits();
        let arith = |e: &mut Self, d: Reg, x: Reg, y: Reg| {
            if sub { e.a.sub(Size::W, d, x, y) } else { e.a.add(Size::W, d, x, y) }
        };
        self.a.cset(Size::W, T_D, Cond::Lo);
        self.a.ubfx(Size::W, T_C, a, 0, width);
        self.a.ubfx(Size::W, T_RES, b, 0, width);
        arith(self, T_C, T_C, T_RES);
        arith(self, T_C, T_C, T_D);
        self.a.sbfx(Size::W, T_E, a, 0, width);
        self.a.sbfx(Size::W, T_RES, b, 0, width);
        arith(self, T_E, T_E, T_RES);
        arith(self, T_E, T_E, T_D);
        if w == Ow::B {
            self.a.setf8(T_E);
        } else {
            self.a.setf16(T_E);
        }
        self.a.ubfx(Size::W, T_D, T_C, width, 1);
        self.logic(Logic::Eor, Size::W, T_D, T_D, 1);
        self.a.rmif(T_D, 63, 0b0010);
        self.a.ubfx(Size::W, T_RES, T_C, 0, width);
        self.need |= flags::PF | flags::AF;
        self.result_flags(T_RES, a, b, false);
    }

    /// `alu` of `a` and an immediate, into guest register `n` or, for a
    /// memory operand (None), T_RES. Returns where the result is.
    fn alu_with_imm(&mut self, op: usize, w: Ow, n: Option<usize>, a: Reg, imm: i64) -> Reg {
        let d = match n {
            Some(n) if op != 7 => self.alu_dst(w, n, a, a),
            _ => T_RES,
        };
        if !self.alu_imm(op, w, d, a, imm) {
            self.a.mov_imm(w.size(), T_B, imm as u64 & w.mask());
            self.alu(op, w, d, a, T_B);
        }
        d
    }

    fn inc_dec(&mut self, dec: bool, w: Ow, d: Reg, a: Reg) -> Reg {
        let nzcv = self.needs(flags::NZCV);
        if w.narrow() {
            if nzcv {
                self.a.cset(Size::W, T_E, Cond::Hs);
            }
            self.a.movz(Size::W, T_B, 1, 0);
            self.alu_narrow(if dec { 5 } else { 0 }, w, a, T_B);
            if nzcv {
                self.a.rmif(T_E, 63, 0b0010);
            }
            return T_RES;
        }
        let sz = w.size();
        if nzcv {
            self.a.cset(Size::W, T_E, Cond::Hs);
        }
        match (dec, nzcv) {
            (true, true) => self.a.subs_imm(sz, d, a, 1),
            (false, true) => self.a.adds_imm(sz, d, a, 1),
            (true, false) => self.a.sub_imm(sz, d, a, 1),
            (false, false) => self.a.add_imm(sz, d, a, 1),
        }
        if nzcv {
            self.a.rmif(T_E, 63, 0b0010);
        }
        if self.needs(flags::PF) {
            self.a.mov(Size::W, PF_RESULT, d);
        }
        if self.needs(flags::AF) {
            self.a.eor(Size::W, AF_AUX, a, d);
        }
        d
    }

    /// Sets C and V from x86's CF in T_B and OF in T_C (each 0 or 1).
    fn cf_of(&mut self) {
        self.logic(Logic::Eor, Size::W, T_B, T_B, 1);
        self.a.logic_shift(Logic::Orr, false, Size::W, T_C, T_C, T_B, Shift::Lsl, 1);
        self.a.rmif(T_C, 0, 0b0011);
    }

    /// Flags of the result in T_RES, with CF in bit 0 of T_B and OF in T_C.
    fn shift_flags(&mut self, w: Ow) {
        if self.needs(flags::NZCV) {
            self.logic(Logic::And, Size::W, T_B, T_B, 1);
            if w.narrow() {
                self.a.lsl_imm(Size::W, T_D, T_RES, 32 - w.bits());
                self.a.tst(Size::W, T_D, T_D);
            } else {
                self.a.tst(w.size(), T_RES, T_RES);
            }
            self.cf_of();
        }
        if self.needs(flags::PF) {
            self.a.mov(Size::W, PF_RESULT, T_RES);
        }
    }

    /// Group-2 operation by `count`, or by CL.
    fn shift(&mut self, insn: &Insn, w: Ow, count: Option<u32>) -> Step {
        let kind = insn.ext();
        if matches!(kind, 2 | 3) {
            return if count == Some(1) { self.rotate_carry(insn, w) } else { Step::Unsupported };
        }
        let count = count.map(|n| n & if w == Ow::Q { 63 } else { 31 });
        let Some((a, at)) = self.read_rm(insn, w, false) else { return Step::Unsupported };
        if count == Some(0) {
            match at {
                Some(_) => self.write_rm(insn, w, at, a),
                None if w == Ow::D => self.a.mov(Size::W, a, a),
                None => {}
            }
            return Step::Next;
        }
        if w.narrow() {
            self.shift_narrow(kind, w, a, count);
        } else {
            self.shift_wide(kind, w, a, count);
        }
        self.write_rm(insn, w, at, T_RES);
        Step::Next
    }

    /// RCL and RCR by one.
    fn rotate_carry(&mut self, insn: &Insn, w: Ow) -> Step {
        let (sz, top) = (w.size(), w.bits() - 1);
        let Some((a, at)) = self.read_rm(insn, w, true) else { return Step::Unsupported };
        self.a.cset(Size::W, T_D, Cond::Lo);
        if insn.ext() == 2 {
            self.a.ubfx(sz, T_B, a, top, 1);
            self.a.add_shift(sz, T_RES, T_D, a, Shift::Lsl, 1);
            self.a.ubfx(sz, T_C, T_RES, top, 1);
            self.a.eor(Size::W, T_C, T_C, T_B);
        } else {
            self.a.ubfx(sz, T_B, a, 0, 1);
            self.a.ubfx(sz, T_C, a, top, 1);
            self.a.eor(Size::W, T_C, T_C, T_D);
            self.a.ubfx(sz, T_RES, a, 1, top);
            self.a.bfi(sz, T_RES, T_D, top, 1);
        }
        self.write_rm(insn, w, at, T_RES);
        if self.needs(flags::NZCV) {
            self.cf_of();
        }
        Step::Next
    }

    /// Shifts or rotates the 32 or 64 bits of `a` into T_RES.
    fn shift_wide(&mut self, kind: usize, w: Ow, a: Reg, count: Option<u32>) {
        let (sz, bits, top) = (w.size(), w.bits(), w.bits() - 1);
        let rotate = kind < 2;
        let done = self.a.label();
        match count {
            Some(n) => match kind {
                0 => self.a.ror_imm(sz, T_RES, a, (bits - n) % bits),
                1 => self.a.ror_imm(sz, T_RES, a, n),
                4 | 6 => self.a.lsl_imm(sz, T_RES, a, n),
                5 => self.a.lsr_imm(sz, T_RES, a, n),
                _ => self.a.asr_imm(sz, T_RES, a, n),
            },
            None => {
                let cl = guest_reg(CX);
                match kind {
                    0 => {
                        self.a.neg(Size::W, T_D, cl);
                        self.a.rorv(sz, T_RES, a, T_D);
                    }
                    1 => self.a.rorv(sz, T_RES, a, cl),
                    4 | 6 => self.a.lslv(sz, T_RES, a, cl),
                    5 => self.a.lsrv(sz, T_RES, a, cl),
                    _ => self.a.asrv(sz, T_RES, a, cl),
                }
                if self.needs(flags::NZCV | flags::PF) {
                    self.logic(Logic::And, Size::W, T_D, cl, top as u64);
                    self.a.cbz(Size::W, T_D, done);
                }
            }
        }
        if rotate {
            if self.needs(flags::NZCV) {
                let (cf, other) = if kind == 0 { (0, top) } else { (top, top - 1) };
                self.a.ubfx(sz, T_B, T_RES, cf, 1);
                self.a.ubfx(sz, T_C, T_RES, other, 1);
                self.a.eor(Size::W, T_C, T_C, T_B);
                self.cf_of();
            }
            self.a.bind(done);
            return;
        }
        if self.needs(flags::NZCV) {
            // CF is the last bit shifted out.
            match (count, kind) {
                (Some(n), 4 | 6) => self.a.ubfx(sz, T_B, a, bits - n, 1),
                (Some(n), _) => self.a.ubfx(sz, T_B, a, n - 1, 1),
                (None, 4 | 6) => {
                    self.a.neg(Size::W, T_B, T_D);
                    self.a.lsrv(sz, T_B, a, T_B);
                }
                (None, _) => {
                    self.a.sub_imm(Size::W, T_B, T_D, 1);
                    self.a.lsrv(sz, T_B, a, T_B);
                }
            }
            match kind {
                4 | 6 => {
                    self.a.ubfx(sz, T_C, T_RES, top, 1);
                    self.logic(Logic::And, Size::W, T_B, T_B, 1);
                    self.a.eor(Size::W, T_C, T_C, T_B);
                }
                5 => self.a.ubfx(sz, T_C, a, top, 1),
                _ => self.a.mov(Size::W, T_C, ZR),
            }
        }
        self.shift_flags(w);
        self.a.bind(done);
    }

    /// Shifts or rotates the 8 or 16 bits of `a` into T_RES.
    fn shift_narrow(&mut self, kind: usize, w: Ow, a: Reg, count: Option<u32>) {
        let bits = w.bits();
        let done = self.a.label();
        self.a.ubfx(Size::W, T_RES, a, 0, bits);
        match count {
            Some(n) => self.a.movz(Size::W, T_D, n, 0),
            None => {
                self.logic(Logic::And, Size::W, T_D, guest_reg(CX), 31);
                self.a.cbz(Size::W, T_D, done);
            }
        }
        if kind < 2 {
            // Two copies side by side turn a rotation into a shift.
            self.logic(Logic::And, Size::W, T_E, T_D, bits as u64 - 1);
            self.a.logic_shift(Logic::Orr, false, Size::W, T_RES, T_RES, T_RES, Shift::Lsl, bits);
            if kind == 0 {
                self.a.neg(Size::W, T_E, T_E);
                self.logic(Logic::And, Size::W, T_E, T_E, bits as u64 - 1);
            }
            self.a.lsrv(Size::W, T_RES, T_RES, T_E);
            self.a.ubfx(Size::W, T_RES, T_RES, 0, bits);
            let (cf, other) = if kind == 0 { (0, bits - 1) } else { (bits - 1, bits - 2) };
            self.a.ubfx(Size::W, T_B, T_RES, cf, 1);
            self.a.ubfx(Size::W, T_C, T_RES, other, 1);
            self.a.eor(Size::W, T_C, T_C, T_B);
            self.cf_of();
            self.a.bind(done);
            return;
        }
        match kind {
            4 | 6 => {
                self.a.lslv(Size::W, T_RES, T_RES, T_D);
                self.a.ubfx(Size::W, T_B, T_RES, bits, 1);
                self.a.ubfx(Size::W, T_RES, T_RES, 0, bits);
                self.a.ubfx(Size::W, T_C, T_RES, bits - 1, 1);
                self.a.eor(Size::W, T_C, T_C, T_B);
            }
            _ => {
                if kind == 7 {
                    self.a.sbfx(Size::W, T_RES, a, 0, bits);
                }
                self.a.sub_imm(Size::W, T_B, T_D, 1);
                self.a.asrv(Size::W, T_B, T_RES, T_B);
                if kind == 5 {
                    self.a.ubfx(Size::W, T_C, T_RES, bits - 1, 1);
                } else {
                    self.a.mov(Size::W, T_C, ZR);
                }
                self.a.asrv(Size::W, T_RES, T_RES, T_D);
                self.a.ubfx(Size::W, T_RES, T_RES, 0, bits);
            }
        }
        self.shift_flags(w);
        self.a.bind(done);
    }

    /// SHLD and SHRD of 32 or 64 bits.
    fn double_shift(&mut self, insn: &Insn) -> Step {
        let w = Ow::full(insn);
        if w == Ow::H {
            return Step::Unsupported;
        }
        let (sz, bits) = (w.size(), w.bits());
        let left = insn.op < 0x1a8;
        let count = (insn.op & 1 == 0).then_some(insn.imm & (bits - 1));
        let Some((a, at)) = self.read_rm(insn, w, false) else { return Step::Unsupported };
        let b = guest_reg(insn.reg());
        let done = self.a.label();
        match count {
            Some(0) => {
                match at {
                    Some(_) => self.write_rm(insn, w, at, a),
                    None if w == Ow::D => self.a.mov(Size::W, a, a),
                    None => {}
                }
                return Step::Next;
            }
            Some(n) => {
                if left {
                    self.a.extr(sz, T_RES, a, b, bits - n);
                } else {
                    self.a.extr(sz, T_RES, b, a, n);
                }
                if self.needs(flags::NZCV) {
                    self.a.ubfx(sz, T_B, a, if left { bits - n } else { n - 1 }, 1);
                }
            }
            None => {
                self.a.mov(sz, T_RES, a);
                self.logic(Logic::And, Size::W, T_D, guest_reg(CX), bits as u64 - 1);
                self.a.cbz(Size::W, T_D, done);
                self.a.neg(Size::W, T_C, T_D);
                if left {
                    self.a.lslv(sz, T_RES, a, T_D);
                    self.a.lsrv(sz, T_E, b, T_C);
                    self.a.lsrv(sz, T_B, a, T_C);
                } else {
                    self.a.lsrv(sz, T_RES, a, T_D);
                    self.a.lslv(sz, T_E, b, T_C);
                    self.a.sub_imm(Size::W, T_B, T_D, 1);
                    self.a.lsrv(sz, T_B, a, T_B);
                }
                self.a.orr(sz, T_RES, T_RES, T_E);
            }
        }
        if self.needs(flags::NZCV) {
            self.a.eor(sz, T_C, T_RES, a);
            self.a.ubfx(sz, T_C, T_C, bits - 1, 1);
        }
        self.shift_flags(w);
        self.a.bind(done);
        self.write_rm(insn, w, at, T_RES);
        Step::Next
    }

    /// The flags of a multiplication whose low half is in T_RES, with T_B
    /// not zero when the product does not fit in that.
    fn mul_flags(&mut self, w: Ow) {
        if self.needs(flags::NZCV) {
            self.a.cmp_imm(Size::X, T_B, 0);
            self.a.cset(Size::W, T_B, Cond::Ne);
            if w.narrow() {
                self.a.lsl_imm(Size::W, T_D, T_RES, 32 - w.bits());
                self.a.tst(Size::W, T_D, T_D);
            } else {
                self.a.tst(w.size(), T_RES, T_RES);
            }
            self.a.mov(Size::W, T_C, T_B);
            self.cf_of();
        }
        self.result_flags(T_RES, ZR, ZR, true);
    }

    /// IMUL with a register destination, of 16 bits or more, into T_RES.
    fn imul(&mut self, w: Ow, a: Reg, b: Reg) {
        let nzcv = self.needs(flags::NZCV);
        match w {
            Ow::Q => {
                self.a.mul(Size::X, T_RES, a, b);
                if nzcv {
                    self.a.smulh(T_B, a, b);
                    self.a.logic_shift(Logic::Eor, false, Size::X, T_B, T_B, T_RES, Shift::Asr, 63);
                }
            }
            Ow::D => {
                self.a.smull(T_RES, a, b);
                if nzcv {
                    self.a.sxtw(T_B, T_RES);
                    self.a.eor(Size::X, T_B, T_B, T_RES);
                }
            }
            _ => {
                self.a.sxth(Size::W, T_C, a);
                self.a.sxth(Size::W, T_D, b);
                self.a.mul(Size::W, T_RES, T_C, T_D);
                if nzcv {
                    self.a.sxth(Size::W, T_B, T_RES);
                    self.a.eor(Size::W, T_B, T_B, T_RES);
                }
            }
        }
        self.mul_flags(w);
    }

    /// MUL and one-operand IMUL.
    fn mul_wide(&mut self, insn: &Insn, w: Ow, signed: bool) -> Step {
        let Some((b, _)) = self.read_rm(insn, w, false) else { return Step::Unsupported };
        let (ax, dx) = (guest_reg(0), guest_reg(2));
        let high = T_E;
        match w {
            Ow::Q => {
                self.a.mul(Size::X, T_RES, ax, b);
                if signed {
                    self.a.smulh(high, ax, b);
                    self.a.logic_shift(Logic::Eor, false, Size::X, T_B, high, T_RES, Shift::Asr, 63);
                } else {
                    self.a.umulh(high, ax, b);
                    self.a.mov(Size::X, T_B, high);
                }
            }
            Ow::D => {
                if signed {
                    self.a.smull(T_RES, ax, b);
                    self.a.sxtw(T_B, T_RES);
                    self.a.eor(Size::X, T_B, T_B, T_RES);
                } else {
                    self.a.umull(T_RES, ax, b);
                    self.a.lsr_imm(Size::X, T_B, T_RES, 32);
                }
                self.a.lsr_imm(Size::X, high, T_RES, 32);
            }
            _ => {
                let bits = w.bits();
                if signed {
                    self.a.sbfx(Size::W, T_C, ax, 0, bits);
                    self.a.sbfx(Size::W, T_D, b, 0, bits);
                } else {
                    self.a.ubfx(Size::W, T_C, ax, 0, bits);
                    self.a.ubfx(Size::W, T_D, b, 0, bits);
                }
                self.a.mul(Size::W, T_RES, T_C, T_D);
                if signed {
                    self.a.sbfx(Size::W, T_B, T_RES, 0, bits);
                    self.a.eor(Size::W, T_B, T_B, T_RES);
                } else {
                    self.a.lsr_imm(Size::W, T_B, T_RES, bits);
                }
                self.a.ubfx(Size::W, high, T_RES, bits, bits);
            }
        }
        self.mul_flags(w);
        match w {
            Ow::B => self.a.bfi(Size::X, ax, T_RES, 0, 16),
            _ => {
                self.write_gpr(insn, w, 0, T_RES);
                self.write_gpr(insn, w, 2, high);
                debug_assert!(dx == guest_reg(2));
            }
        }
        Step::Next
    }

    /// DIV and IDIV of 32 or 64 bits; errors and 128-bit dividends go to the interpreter.
    fn div(&mut self, insn: &Insn, w: Ow, signed: bool) -> Step {
        if w.narrow() {
            return Step::Unsupported;
        }
        let Some((b, _)) = self.read_rm(insn, w, false) else { return Step::Unsupported };
        let (ax, dx) = (guest_reg(0), guest_reg(2));
        let slow = self.bail();
        let sz = w.size();
        self.a.cbz(sz, b, slow);
        if w == Ow::Q {
            if signed {
                self.a.logic_shift(Logic::Eor, false, Size::X, T_C, dx, ax, Shift::Asr, 63);
                self.a.cbnz(Size::X, T_C, slow);
                // Only the most negative number has no quotient by -1.
                let fine = self.a.label();
                self.a.mvn(Size::X, T_C, b);
                self.a.cbnz(Size::X, T_C, fine);
                self.a.lsl_imm(Size::X, T_C, ax, 1);
                self.a.cbz(Size::X, T_C, slow);
                self.a.bind(fine);
                self.a.sdiv(Size::X, T_RES, ax, b);
            } else {
                self.a.cbnz(Size::X, dx, slow);
                self.a.udiv(Size::X, T_RES, ax, b);
            }
            self.a.msub(Size::X, T_D, T_RES, b, ax);
            self.a.mov(Size::X, ax, T_RES);
            self.a.mov(Size::X, dx, T_D);
            return Step::Next;
        }
        self.a.mov(Size::W, T_C, ax);
        self.a.bfi(Size::X, T_C, dx, 32, 32);
        if signed {
            self.a.sxtw(T_B, b);
            self.a.sdiv(Size::X, T_RES, T_C, T_B);
            self.a.sxtw(T_D, T_RES);
            self.a.eor(Size::X, T_D, T_D, T_RES);
        } else {
            self.a.mov(Size::W, T_B, b);
            self.a.udiv(Size::X, T_RES, T_C, T_B);
            self.a.lsr_imm(Size::X, T_D, T_RES, 32);
        }
        self.a.cbnz(Size::X, T_D, slow);
        self.a.msub(Size::X, T_D, T_RES, T_B, T_C);
        self.a.mov(Size::W, ax, T_RES);
        self.a.mov(Size::W, dx, T_D);
        Step::Next
    }

    /// BT, BTS, BTR and BTC of 32 or 64 bits.
    fn bit_op(&mut self, insn: &Insn, kind: usize, from_reg: bool) -> Step {
        let w = Ow::full(insn);
        if w == Ow::H && from_reg {
            return Step::Unsupported;
        }
        // The bit's offset would have to wrap before the segment's base is added.
        if from_reg && insn.mem.is_some() && insn.code64 && !insn.addr64 && insn.seg_override.is_some_and(|s| s >= FS) {
            return Step::Unsupported;
        }
        let (sz, bits) = (w.size(), if w == Ow::H { 16 } else { w.bits() });
        let idx = guest_reg(insn.reg());
        let mut at = None;
        let a = match insn.mem {
            Some(m) => {
                let Some(mut m) = self.ea(insn, &m) else { return Step::Unsupported };
                if from_reg {
                    let base = self.address(m);
                    let log = bits.trailing_zeros();
                    if w == Ow::Q {
                        self.a.asr_imm(Size::X, T_B, idx, log);
                    } else {
                        self.a.sxtw(T_B, idx);
                        self.a.asr_imm(Size::X, T_B, T_B, log);
                    }
                    self.a.add_shift(if insn.addr64 { Size::X } else { Size::W }, T_ADDR, base, T_B, Shift::Lsl, log - 3);
                    m = Mem { base: T_ADDR, disp: 0 };
                }
                m = self.settle(m, bits as i64 / 8);
                self.load(w.mem(), T_A, m);
                at = Some(m);
                T_A
            }
            None => guest_reg(insn.rm()),
        };
        let bit = if from_reg {
            self.logic(Logic::And, Size::W, T_C, idx, bits as u64 - 1);
            None
        } else {
            Some(insn.imm & (bits - 1))
        };
        match bit {
            Some(n) => self.a.ubfx(sz, T_B, a, n, 1),
            None => {
                self.a.lsrv(sz, T_B, a, T_C);
                self.logic(Logic::And, Size::W, T_B, T_B, 1);
            }
        }
        if kind != 0 {
            match bit {
                Some(n) => {
                    let op = [Logic::Orr, Logic::And, Logic::Eor][kind - 1];
                    let v = if kind == 2 { !(1u64 << n) & if sz == Size::X { u64::MAX } else { 0xffff_ffff } } else { 1 << n };
                    self.logic(op, sz, T_RES, a, v);
                }
                None => {
                    self.a.movz(Size::W, T_D, 1, 0);
                    self.a.lslv(sz, T_D, T_D, T_C);
                    let (op, invert) = [(Logic::Orr, false), (Logic::And, true), (Logic::Eor, false)][kind - 1];
                    self.a.logic_shift(op, invert, sz, T_RES, a, T_D, Shift::Lsl, 0);
                }
            }
            self.write_rm(insn, w, at, T_RES);
        }
        if self.needs(flags::CF) {
            self.logic(Logic::Eor, Size::W, T_B, T_B, 1);
            self.a.rmif(T_B, 63, 0b0010);
        }
        Step::Next
    }

    // The stack.

    /// Bytes a PUSH or a near CALL moves RSP by.
    fn slot(&self) -> i64 {
        if self.code64 { 8 } else { 4 }
    }

    fn slot_width(&self) -> Width {
        if self.code64 { Width::X } else { Width::W }
    }

    fn sp_size(&self) -> Size {
        if self.code64 { Size::X } else { Size::W }
    }

    fn push(&mut self, v: Reg) {
        let (sp, n) = (guest_reg(SP), self.slot());
        if self.code64 {
            self.store(Width::X, v, Mem { base: sp, disp: -n });
            self.a.sub_imm(Size::X, sp, sp, n as u32);
        } else {
            self.a.sub_imm(Size::W, T_ADDR, sp, n as u32);
            self.store(Width::W, v, Mem { base: T_ADDR, disp: 0 });
            self.a.mov(Size::W, sp, T_ADDR);
        }
    }

    /// The top of the stack as an operand.
    fn stack_top(&mut self) -> Mem {
        if self.code64 {
            return Mem { base: guest_reg(SP), disp: 0 };
        }
        self.a.mov(Size::W, T_ADDR, guest_reg(SP));
        Mem { base: T_ADDR, disp: 0 }
    }

    /// Near branches and stack operations with an operand-size prefix are 16 bits wide.
    fn odd_stack(insn: &Insn) -> bool {
        insn.opsize_prefix && !insn.op64
    }

    // Control flow.

    fn branch_if(&mut self, op: u16, taken: Label, invert: bool) {
        match x86_cond(op) {
            Some(c) => self.a.b_cond(if invert { c.invert() } else { c }, taken),
            None => {
                self.parity_odd(T_B);
                // Condition 10 is PF set, which is even parity.
                if (op & 1 == 0) != invert {
                    self.a.tbz(T_B, 0, taken);
                } else {
                    self.a.tbnz(T_B, 0, taken);
                }
            }
        }
    }

    fn parity_odd(&mut self, rd: Reg) {
        self.a.ubfx(Size::W, rd, PF_RESULT, 0, 8);
        for sh in [4, 2, 1] {
            self.a.logic_shift(Logic::Eor, false, Size::W, rd, rd, rd, Shift::Lsr, sh);
        }
    }

    /// The target of a relative branch, if the interpreter is not needed to
    /// raise #GP for it.
    fn target(&self, insn: &Insn) -> Option<u64> {
        let t = self.wrap(self.next.wrapping_add(relative(insn) as u64));
        (!self.code64 || canonical(t)).then_some(t)
    }

    /// Checks that the RIP in T_F is canonical.
    fn check_target(&mut self) {
        if self.code64 {
            let bad = self.bail();
            check_canonical(&mut self.a, T_F, T_B, bad);
        }
    }

    fn call(&mut self, jump: impl FnOnce(&mut Self)) -> Step {
        let next = self.next;
        self.a.mov_imm(self.sp_size(), T_B, next);
        self.push(T_B);
        self.call_predicted(next, jump);
        Step::End
    }

    // Strings.

    fn string(&mut self, insn: &Insn) -> Step {
        let w = Ow::of(insn);
        let asize = if insn.addr64 { Size::X } else { Size::W };
        if insn.seg_override.is_some_and(|s| s >= FS) || !insn.addr32 || (insn.code64 && !insn.addr64) {
            return Step::Unsupported;
        }
        self.need = flags::ALL;
        if !insn.code64 {
            for n in [6, 7] {
                self.a.mov(Size::W, guest_reg(n), guest_reg(n));
            }
        }
        let (back, done) = (self.a.label(), self.a.label());
        self.a.ldr(Width::W, T_D, STATE, state::DF as i32);
        self.a.cbnz(Size::W, T_D, back);
        self.string_loop(insn, w, asize, false);
        self.a.b(done);
        self.a.bind(back);
        self.string_loop(insn, w, asize, true);
        self.a.bind(done);
        self.stored = matches!(insn.op, 0xa4 | 0xa5 | 0xaa | 0xab);
        Step::Next
    }

    fn string_loop(&mut self, insn: &Insn, w: Ow, asize: Size, back: bool) {
        let op = insn.op;
        let (si, di, cx) = (guest_reg(6), guest_reg(7), guest_reg(CX));
        let rep = insn.rep != Rep::None;
        let n = w.bits() / 8;
        let (top, done) = (self.a.label(), self.a.label());
        let step = |e: &mut Self, r: Reg| {
            if back { e.a.sub_imm(asize, r, r, n) } else { e.a.add_imm(asize, r, r, n) }
        };
        if rep && matches!(op, 0xa4 | 0xa5 | 0xaa | 0xab) {
            self.bulk_string(insn, w, asize, back);
        }
        self.a.bind(top);
        if rep {
            self.a.cbz(asize, cx, done);
        }
        match op {
            0xa4 | 0xa5 => {
                self.a.ldr(w.mem(), T_A, si, 0);
                self.a.str(w.mem(), T_A, di, 0);
                step(self, si);
                step(self, di);
            }
            0xaa | 0xab => {
                self.a.str(w.mem(), guest_reg(0), di, 0);
                step(self, di);
            }
            0xac | 0xad => {
                self.a.ldr(w.mem(), T_A, si, 0);
                self.write_gpr(insn, w, 0, T_A);
                step(self, si);
            }
            0xa6 | 0xa7 => {
                self.a.ldr(w.mem(), T_A, si, 0);
                self.a.ldr(w.mem(), T_B, di, 0);
                step(self, si);
                step(self, di);
            }
            _ => {
                self.a.ldr(w.mem(), T_B, di, 0);
                step(self, di);
            }
        }
        if rep {
            self.a.sub_imm(asize, cx, cx, 1);
        }
        if matches!(op, 0xa6 | 0xa7 | 0xae | 0xaf) {
            let a = if op >= 0xae { guest_reg(0) } else { T_A };
            self.alu(7, w, T_RES, a, T_B);
            match insn.rep {
                Rep::Rep => self.a.b_cond(Cond::Eq, top),
                Rep::Repne => self.a.b_cond(Cond::Ne, top),
                Rep::None => {}
            }
        } else if rep {
            self.a.b(top);
        }
        self.a.bind(done);
    }

    /// REP MOVS and STOS 16 bytes at a time while that much is left. Single
    /// registers keep MMIO syndromes valid; registers advance after each chunk.
    fn bulk_string(&mut self, insn: &Insn, w: Ow, asize: Size, back: bool) {
        let (si, di, cx) = (guest_reg(6), guest_reg(7), guest_reg(CX));
        let n = w.bits() / 8;
        let movs = matches!(insn.op, 0xa4 | 0xa5);
        let (top, out) = (self.a.label(), self.a.label());
        if movs {
            // Up to 16 bytes ahead of its source, a copy goes element by
            // element: later ones read what earlier ones wrote. Two addresses
            // of one page count, too, so only the offsets in it matter.
            let (to, from) = if back { (si, di) } else { (di, si) };
            self.a.sub(Size::W, T_B, to, from);
            self.a.sub_imm(Size::W, T_B, T_B, 1);
            self.a.ubfx(Size::W, T_B, T_B, 4, 8);
            self.a.cbz(Size::W, T_B, out);
        } else {
            let ax = guest_reg(0);
            match w {
                Ow::Q => self.a.mov(Size::X, T_B, ax),
                Ow::D => {
                    self.a.mov(Size::W, T_B, ax);
                    self.a.logic_shift(Logic::Orr, false, Size::X, T_B, T_B, T_B, Shift::Lsl, 32);
                }
                _ => {
                    self.a.mov_imm(Size::X, T_C, u64::MAX / w.mask());
                    self.a.ubfx(Size::W, T_B, ax, 0, w.bits());
                    self.a.mul(Size::X, T_B, T_B, T_C);
                }
            }
        }
        // Backwards, a chunk ends with the element at RSI and RDI.
        let lo = if back { n as i32 - 16 } else { 0 };
        let step = |e: &mut Self, r: Reg| {
            if back { e.a.sub_imm(asize, r, r, 16) } else { e.a.add_imm(asize, r, r, 16) }
        };
        self.a.bind(top);
        self.a.lsr_imm(asize, T_C, cx, (16 / n).trailing_zeros());
        self.a.cbz(asize, T_C, out);
        if movs {
            self.a.ldr(Width::X, T_A, si, lo);
            self.a.ldr(Width::X, T_D, si, lo + 8);
            self.a.str(Width::X, T_A, di, lo);
            self.a.str(Width::X, T_D, di, lo + 8);
            step(self, si);
        } else {
            self.a.str(Width::X, T_B, di, lo);
            self.a.str(Width::X, T_B, di, lo + 8);
        }
        step(self, di);
        self.a.sub_imm(asize, cx, cx, 16 / n);
        self.a.b(top);
        self.a.bind(out);
    }

    // Several CPUs.

    /// LOCKed instructions, and XCHG with memory, when other CPUs run. One
    /// that crosses 16 bytes faults, and the host runs it.
    fn locked(&mut self, insn: &Insn) -> Step {
        let Some(m) = insn.mem else { return Step::Unsupported };
        let (op, w) = (insn.op, Ow::of(insn));
        let sz = w.size();
        let all_w = |e: &mut Self, at: Mem| e.address(at);
        if insn.op == 0x1c7 && insn.op64 {
            return Step::Unsupported;
        }
        let bits_from_reg = matches!(op, 0x1ab | 0x1b3 | 0x1bb);
        if (bits_from_reg || op == 0x1ba) && !insn.op32 {
            return Step::Unsupported;
        }
        // ADC and SBB need a loop around their flags; rare enough.
        let group1 = match op {
            0x00..=0x37 => Some((op >> 3) as usize & 7),
            0x80..=0x83 => Some(insn.ext()),
            _ => None,
        };
        if matches!(group1, Some(2 | 3)) || (matches!(op, 0xf6 | 0xf7) && insn.ext() == 3) {
            return Step::Unsupported;
        }
        let Some(m) = self.ea(insn, &m) else { return Step::Unsupported };
        self.stored = true;
        if let Some(op1) = group1 {
            let b = if op < 0x80 {
                self.read_gpr(insn, w, insn.reg(), T_B)
            } else {
                let imm = if op == 0x81 { sext32(insn.imm) } else { sext8(insn.imm) };
                self.a.mov_imm(sz, T_B, imm as u64 & w.mask());
                T_B
            };
            let at = all_w(self, m);
            match op1 {
                0 => self.a.ldaddal(w.mem(), b, T_A, at),
                1 => self.a.ldsetal(w.mem(), b, T_A, at),
                4 => {
                    self.a.mvn(sz, T_C, b);
                    self.a.ldclral(w.mem(), T_C, T_A, at);
                }
                5 => {
                    self.a.neg(sz, T_C, b);
                    self.a.ldaddal(w.mem(), T_C, T_A, at);
                }
                _ => self.a.ldeoral(w.mem(), b, T_A, at),
            }
            self.alu(op1, w, T_RES, T_A, b);
            return Step::Next;
        }
        match op {
            0x86 | 0x87 => {
                let v = self.read_gpr(insn, w, insn.reg(), T_B);
                let at = all_w(self, m);
                self.a.swpal(w.mem(), v, T_A, at);
                self.write_gpr(insn, w, insn.reg(), T_A);
            }
            0xf6 | 0xf7 => {
                self.a.movn(sz, T_B, 0, 0);
                let at = all_w(self, m);
                self.a.ldeoral(w.mem(), T_B, T_A, at);
            }
            0xfe | 0xff => {
                let dec = insn.ext() == 1;
                self.a.mov_imm(sz, T_B, if dec { sz_mask(sz) } else { 1 });
                let at = all_w(self, m);
                self.a.ldaddal(w.mem(), T_B, T_A, at);
                self.inc_dec(dec, w, T_RES, T_A);
            }
            0x1ab | 0x1b3 | 0x1bb | 0x1ba => {
                let w = Ow::full(insn);
                let (sz, bits) = (w.size(), w.bits());
                let kind = if bits_from_reg { (op as usize >> 3) & 3 } else { insn.ext() - 4 };
                let mut at = all_w(self, m);
                if bits_from_reg {
                    let (idx, log) = (guest_reg(insn.reg()), bits.trailing_zeros());
                    if w == Ow::Q {
                        self.a.asr_imm(Size::X, T_B, idx, log);
                    } else {
                        self.a.sxtw(T_B, idx);
                        self.a.asr_imm(Size::X, T_B, T_B, log);
                    }
                    self.a.add_shift(if insn.addr64 { Size::X } else { Size::W }, T_ADDR, at, T_B, Shift::Lsl, log - 3);
                    at = T_ADDR;
                    self.logic(Logic::And, Size::W, T_C, idx, bits as u64 - 1);
                } else {
                    self.a.movz(Size::W, T_C, insn.imm & (bits - 1), 0);
                }
                self.a.movz(Size::W, T_D, 1, 0);
                self.a.lslv(sz, T_D, T_D, T_C);
                match kind {
                    1 => self.a.ldsetal(w.mem(), T_D, T_A, at),
                    2 => self.a.ldclral(w.mem(), T_D, T_A, at),
                    _ => self.a.ldeoral(w.mem(), T_D, T_A, at),
                }
                self.a.lsrv(sz, T_B, T_A, T_C);
                self.logic(Logic::And, Size::W, T_B, T_B, 1);
                self.logic(Logic::Eor, Size::W, T_B, T_B, 1);
                self.a.rmif(T_B, 63, 0b0010);
            }
            0x1c0 | 0x1c1 => {
                let b = self.read_gpr(insn, w, insn.reg(), T_B);
                let at = all_w(self, m);
                self.a.ldaddal(w.mem(), b, T_A, at);
                self.alu(0, w, T_RES, T_A, b);
                self.write_gpr(insn, w, insn.reg(), T_A);
            }
            0x1b0 | 0x1b1 => {
                let new = self.read_gpr(insn, w, insn.reg(), T_B);
                let at = all_w(self, m);
                self.a.mov(Size::X, T_A, guest_reg(0));
                self.a.casal(w.mem(), T_A, new, at);
                self.cmpxchg_done(insn, w);
            }
            0x1c7 => {
                let at = all_w(self, m);
                self.a.mov(Size::W, T_A, guest_reg(0));
                self.a.bfi(Size::X, T_A, guest_reg(2), 32, 32);
                self.a.mov(Size::W, T_B, guest_reg(3));
                self.a.bfi(Size::X, T_B, guest_reg(CX), 32, 32);
                self.a.mov(Size::X, T_E, T_A);
                self.a.casal(Width::X, T_E, T_B, at);
                self.cmpxchg8b_done();
            }
            _ => return Step::Unsupported,
        }
        Step::Next
    }

    /// The flags and register writes of a CMPXCHG that found T_A in memory.
    fn cmpxchg_done(&mut self, insn: &Insn, w: Ow) {
        self.need = flags::ALL;
        self.alu(7, w, T_RES, guest_reg(0), T_A);
        let stored = self.a.label();
        self.a.b_cond(Cond::Eq, stored);
        if self.rt.smp {
            // A failed CASAL only orders later accesses, while x86 has a full barrier.
            self.a.dmb(0xb);
        }
        // AL, not a REX-less high byte.
        self.write_gpr(insn, w, 0, T_A);
        self.a.bind(stored);
    }

    /// The same for CMPXCHG8B, which expected T_A and found T_E.
    fn cmpxchg8b_done(&mut self) {
        let done = self.a.label();
        self.a.eor(Size::X, T_A, T_A, T_E);
        self.a.movz(Size::W, T_C, 4, 0);
        self.a.cbz(Size::X, T_A, done);
        if self.rt.smp {
            self.a.dmb(0xb);
        }
        self.a.mov(Size::W, guest_reg(0), T_E);
        self.a.lsr_imm(Size::X, guest_reg(2), T_E, 32);
        self.a.mov(Size::W, T_C, ZR);
        self.a.bind(done);
        self.a.rmif(T_C, 0, 0b0100);
    }

    // System instructions.

    /// IRETQ to the same CPL, or to the user's segments that the interpreter
    /// returned to last while their descriptors are the same.
    fn iretq(&mut self, insn: &Insn) -> Step {
        if !self.code64 || self.user || !insn.op64 {
            return Step::Unsupported;
        }
        let slow = self.bail();
        let sp = guest_reg(SP);
        let (sels, rflags, rsp) = (T_A, T_C, T_D);
        for (i, rd) in [T_F, sels, rflags, rsp, T_E].into_iter().enumerate() {
            self.load(Width::X, rd, Mem { base: sp, disp: 8 * i as i64 });
        }
        self.a.ubfx(Size::W, sels, sels, 0, 16);
        self.a.bfi(Size::W, sels, T_E, 16, 16);
        self.check_target();
        self.a.tbnz(rflags, eflags::TF.trailing_zeros(), slow);
        self.a.ldr(Width::W, T_B, STATE, state::EFLAGS_REST as i32);
        self.a.tbnz(T_B, eflags::NT.trailing_zeros(), slow);

        let outer = self.a.label();
        self.a.ldr(Width::W, T_B, STATE, state::CS_SEL as i32);
        self.a.ldr(Width::W, T_E, STATE, state::SS_SEL as i32);
        self.a.logic_shift(Logic::Orr, false, Size::W, T_B, T_B, T_E, Shift::Lsl, 16);
        self.a.eor(Size::W, T_B, T_B, sels);
        self.a.cbnz(Size::W, T_B, outer);
        self.a.mov(Size::X, sp, rsp);
        load_eflags(&mut self.a, rflags);
        self.branch_to(self.rt.dispatch);

        self.a.bind(outer);
        self.a.ldr(Width::W, T_B, STATE, long::IRET_SELS as i32);
        self.a.eor(Size::W, T_B, T_B, sels);
        self.a.cbnz(Size::W, T_B, slow);
        for i in 0..2 {
            self.a.ldr(Width::X, T_ADDR, STATE, long::GDT as i32);
            self.a.ubfx(Size::W, T_B, sels, 16 * i + 3, 13);
            self.a.add_shift(Size::X, T_ADDR, T_ADDR, T_B, Shift::Lsl, 3);
            self.load(Width::X, T_B, Mem { base: T_ADDR, disp: 0 });
            self.a.ldr(Width::X, T_E, STATE, (long::IRET_DESCS + 8 * i as usize) as i32);
            self.a.eor(Size::X, T_B, T_B, T_E);
            self.a.cbnz(Size::X, T_B, slow);
        }
        self.a.mov(Size::X, sp, rsp);
        self.branch_to(self.rt.iret);
        Step::End
    }

    fn popf(&mut self) -> Step {
        let slow = self.bail();
        let top = self.stack_top();
        self.load(self.slot_width(), T_A, top);
        let mut rest = eflags::NT | eflags::AC | eflags::ID;
        if !self.user {
            rest |= eflags::IOPL;
        }
        self.a.ldr(Width::W, T_B, STATE, state::EFLAGS_REST as i32);
        self.a.eor(Size::W, T_C, T_B, T_A);
        self.a.tbnz(T_C, eflags::TF.trailing_zeros(), slow);
        self.a.mov_imm(Size::W, T_C, (rest | eflags::RF) as u64);
        self.a.bic(Size::W, T_B, T_B, T_C);
        self.a.mov_imm(Size::W, T_C, rest as u64);
        self.a.and(Size::W, T_C, T_A, T_C);
        self.a.orr(Size::W, T_B, T_B, T_C);
        self.a.str(Width::W, T_B, STATE, state::EFLAGS_REST as i32);
        write_flags(&mut self.a, T_A, T_B, T_C);
        let (sp, n) = (guest_reg(SP), self.slot() as u32);
        self.a.add_imm(self.sp_size(), sp, sp, n);
        if self.user {
            return Step::Next;
        }
        self.a.ubfx(Size::W, T_B, T_A, 9, 1);
        self.a.str(Width::W, T_B, STATE, state::IF_FLAG as i32);
        self.goto_dispatch(self.next);
        Step::End
    }

    fn sti(&mut self) {
        self.a.movz(Size::W, T_B, 1, 0);
        self.a.str(Width::W, T_B, STATE, state::IF_FLAG as i32);
        let none = self.a.label();
        self.a.ldr(Width::W, T_C, STATE, state::IRQ as i32);
        self.a.cbz(Size::W, T_C, none);
        self.a.str(Width::W, T_B, STATE, state::PENDING as i32);
        self.a.bind(none);
    }

    fn rdtsc(&mut self) {
        if self.user {
            let slow = self.bail();
            self.a.ldr(Width::W, T_A, STATE, (long::CR + 32) as i32);
            self.a.tbnz(T_A, cr4::TSD.trailing_zeros(), slow);
        }
        if self.rt.smp {
            self.a.isb();
        }
        self.a.mrs(T_A, a64::sysreg::CNTVCT_EL0);
        self.a.ldr(Width::X, T_B, STATE, state::TSC_ORIGIN as i32);
        self.a.sub(Size::X, T_A, T_A, T_B);
        self.a.ldr(Width::X, T_B, STATE, state::TSC_MUL as i32);
        self.a.mul(Size::X, T_A, T_A, T_B);
        self.a.ldr(Width::X, T_B, STATE, state::TSC_LAST as i32);
        if !self.rt.smp {
            self.a.add_imm(Size::X, T_B, T_B, 1);
        }
        // max(now, last) without a compare, since NZCV holds guest flags.
        self.a.sub(Size::X, T_C, T_A, T_B);
        self.a.logic_shift(Logic::And, false, Size::X, T_C, T_C, T_C, Shift::Asr, 63);
        self.a.sub(Size::X, T_A, T_A, T_C);
        self.a.str(Width::X, T_A, STATE, state::TSC_LAST as i32);
        self.a.mov(Size::W, guest_reg(0), T_A);
        self.a.lsr_imm(Size::X, guest_reg(2), T_A, 32);
    }

    /// MOV to and from control registers, but for the ones whose writes the
    /// host has to see.
    fn mov_cr(&mut self, insn: &Insn) -> Step {
        let (n, reg) = (insn.reg(), guest_reg(insn.rm()));
        if self.user || !self.code64 || !matches!(n, 0 | 2 | 3 | 4 | 8) {
            return Step::Unsupported;
        }
        if insn.op == 0x120 {
            if n == 8 {
                self.a.ldr(Width::W, T_A, STATE, state::TPR as i32);
                self.a.ubfx(Size::W, reg, T_A, 4, 4);
            } else {
                self.a.ldr(Width::X, reg, STATE, (long::CR + 8 * n) as i32);
            }
            return Step::Next;
        }
        if n == 3 {
            self.a.mov(Size::X, T_ADDR, reg);
            self.a.mov_imm(Size::X, T_F, self.at);
            self.call_runtime(self.rt.write_cr3);
            return Step::Next;
        }
        if n != 8 {
            return Step::Unsupported;
        }
        let slow = self.bail();
        self.a.lsr_imm(Size::X, T_A, reg, 4);
        self.a.cbnz(Size::X, T_A, slow);
        self.a.lsl_imm(Size::W, T_A, reg, 4);
        self.a.str(Width::W, T_A, STATE, state::TPR as i32);
        // Below the threshold an interrupt waits for this write.
        let (due, next) = (self.a.label(), self.next);
        self.a.ldr(Width::W, T_B, STATE, state::TPR_THRESHOLD as i32);
        self.a.sub(Size::W, T_B, T_A, T_B);
        self.defer(move |e| {
            e.a.bind(due);
            e.a.movz(Size::W, T_B, 1, 0);
            e.a.str(Width::W, T_B, STATE, state::PENDING as i32);
            e.goto_dispatch(next);
        });
        self.a.tbnz(T_B, 31, due);
        Step::Next
    }

    /// Loads the selector in T_A into `seg`: a null one, or at CPL 0 one of a
    /// data segment in the GDT that was loaded before. Keeps the stack pointer.
    fn load_seg(&mut self, seg: usize) -> Step {
        let wide = seg >= FS as usize;
        if !self.code64 && !wide {
            return Step::Unsupported;
        }
        let slow = self.bail();
        let (sels, desc) = ([state::ES_SEL, state::CS_SEL, state::SS_SEL, state::DS_SEL, state::FS_SEL, state::GS_SEL], T_D);
        let done = self.a.label();
        let store = |e: &mut Self, desc: Reg| {
            e.a.str(Width::W, T_A, STATE, sels[seg] as i32);
            e.a.str(Width::X, desc, STATE, (state::SEG_DESC + 8 * seg) as i32);
            e.a.ldr(Width::W, T_B, STATE, state::SEG_LOADED as i32);
            e.logic(Logic::Orr, Size::W, T_B, T_B, 1 << seg);
            e.a.str(Width::W, T_B, STATE, state::SEG_LOADED as i32);
        };
        if self.user {
            // The GDT is not the user's to read.
            self.a.cbnz(Size::W, T_A, slow);
            if seg == SS {
                return Step::Unsupported;
            }
            store(self, ZR);
            return Step::Next;
        }
        if seg != SS {
            let some = self.a.label();
            self.a.cbnz(Size::W, T_A, some);
            store(self, ZR);
            self.a.b(done);
            self.a.bind(some);
        }
        self.a.tbnz(T_A, 2, slow);
        self.logic(Logic::Orr, Size::W, T_B, T_A, 7);
        self.a.ldr(Width::W, T_C, STATE, state::GDT_LIMIT as i32);
        self.a.sub(Size::W, T_C, T_C, T_B);
        self.a.tbnz(T_C, 31, slow);
        self.logic(Logic::And, Size::W, T_B, T_A, 0xfff8);
        self.a.ldr(Width::X, T_C, STATE, long::GDT as i32);
        self.a.cbz(Size::W, T_B, slow);
        self.a.add(Size::X, T_ADDR, T_C, T_B);
        self.load(Width::X, desc, Mem { base: T_ADDR, disp: 0 });
        // Present, no system segment, no code, accessed, and writable for SS.
        let (mask, want) = if seg == SS { (0x9b, 0x93) } else { (0x99, 0x91) };
        self.a.ubfx(Size::X, T_B, desc, 40, 8);
        self.a.mov_imm(Size::W, T_C, mask);
        self.a.and(Size::W, T_B, T_B, T_C);
        self.a.mov_imm(Size::W, T_C, want);
        self.a.eor(Size::W, T_B, T_B, T_C);
        self.a.cbnz(Size::W, T_B, slow);
        self.a.ubfx(Size::X, T_B, desc, 45, 2);
        self.logic(Logic::And, Size::W, T_C, T_A, 3);
        if seg == SS {
            self.a.orr(Size::W, T_B, T_B, T_C);
            self.a.cbnz(Size::W, T_B, slow);
        } else {
            self.a.sub(Size::W, T_C, T_B, T_C);
            self.a.tbnz(T_C, 31, slow);
            // IRETQ to CPL 3 would have to clear a segment of the kernel's.
            let theirs = self.a.label();
            self.logic(Logic::Eor, Size::W, T_B, T_B, 3);
            self.a.cbz(Size::W, T_B, theirs);
            self.a.str(Width::W, ZR, STATE, long::IRET_SELS as i32);
            self.a.bind(theirs);
        }
        if wide {
            self.a.ubfx(Size::X, T_B, desc, 16, 24);
            self.a.lsr_imm(Size::X, T_C, desc, 56);
            self.a.logic_shift(Logic::Orr, false, Size::X, T_B, T_B, T_C, Shift::Lsl, 24);
            if seg == GS as usize {
                self.a.mov(Size::X, SEG_BASE, T_B);
            }
            self.a.str(Width::X, T_B, STATE, if seg == GS as usize { long::GS_BASE } else { long::FS_BASE } as i32);
        }
        store(self, desc);
        self.a.bind(done);
        if seg == SS { Step::Shadow } else { Step::Next }
    }

    /// WRMSR and RDMSR of FS.BASE, GS.BASE and KERNEL_GS.BASE.
    fn base_msr(&mut self, write: bool) {
        let slow = self.bail();
        let (ax, dx) = (guest_reg(0), guest_reg(2));
        let (at, v) = ([long::FS_BASE, long::GS_BASE, long::KERNEL_GS], T_B);
        self.a.mov_imm(Size::W, T_A, x86::msr::FS_BASE as u64);
        self.a.sub(Size::W, T_A, guest_reg(CX), T_A);
        if write {
            self.a.mov(Size::W, v, ax);
            self.a.bfi(Size::X, v, dx, 32, 32);
            check_canonical(&mut self.a, v, T_C, slow);
        }
        let done = self.a.label();
        for (i, at) in at.into_iter().enumerate() {
            let next = self.a.label();
            if i != 0 {
                self.a.sub_imm(Size::W, T_A, T_A, 1);
            }
            self.a.cbnz(Size::W, T_A, if i == 2 { slow } else { next });
            if write {
                self.a.str(Width::X, v, STATE, at as i32);
                if i == 1 {
                    self.a.mov(Size::X, SEG_BASE, v);
                }
            } else {
                self.a.ldr(Width::X, v, STATE, at as i32);
            }
            if i != 2 {
                self.a.b(done);
            }
            self.a.bind(next);
        }
        self.a.bind(done);
        if !write {
            self.a.mov(Size::W, ax, v);
            self.a.lsr_imm(Size::X, dx, v, 32);
        }
    }

    /// IN EAX, DX from the ACPI PM timer.
    fn read_pm_timer(&mut self) {
        let slow = self.bail();
        self.a.ubfx(Size::W, T_B, guest_reg(2), 0, 16);
        self.a.ldr(Width::W, T_A, STATE, state::PM_PORT as i32);
        self.a.eor(Size::W, T_A, T_A, T_B);
        self.a.cbnz(Size::W, T_A, slow);
        self.a.mrs(T_A, a64::sysreg::CNTVCT_EL0);
        self.a.ldr(Width::X, T_B, STATE, state::PM_MUL as i32);
        self.a.umulh(T_A, T_A, T_B);
        self.a.ldr(Width::X, T_B, STATE, state::PM_ADD as i32);
        self.a.add(Size::X, T_A, T_A, T_B);
        self.a.ubfx(Size::W, guest_reg(0), T_A, 0, 24);
    }

    fn syscall(&mut self) -> Step {
        if !self.code64 || !self.user {
            return Step::Unsupported;
        }
        let slow = self.bail();
        self.a.ldr(Width::W, T_A, STATE, long::SYSCALL_OK as i32);
        self.a.cbz(Size::W, T_A, slow);
        self.a.mov_imm(Size::X, T_F, self.next);
        self.branch_to(self.rt.syscall);
        Step::End
    }

    fn sysret(&mut self, insn: &Insn) -> Step {
        if !self.code64 || self.user || !insn.op64 {
            return Step::Unsupported;
        }
        let slow = self.bail();
        self.a.ldr(Width::W, T_A, STATE, long::SYSCALL_OK as i32);
        self.a.cbz(Size::W, T_A, slow);
        check_canonical(&mut self.a, guest_reg(CX), T_A, slow);
        self.a.tbnz(guest_reg(11), eflags::TF.trailing_zeros(), slow);
        self.branch_to(self.rt.sysret);
        Step::End
    }

    /// Translates `insn`, whose code starts at word `start`.
    fn insn(&mut self, insn: &Insn, start: usize) -> Step {
        let (op, w) = (insn.op, Ow::of(insn));
        // Writes through CS fault.
        if !insn.code64 && insn.seg_override == Some(1) && (insn.mem.is_some() || matches!(op, 0xa0..=0xa3)) {
            return Step::Unsupported;
        }
        if sse::is_sse(insn) {
            return self.sse(insn);
        }
        if self.windowed(insn) {
            return self.x87(insn, start);
        }
        if insn.lock && !lockable(insn) {
            return Step::Unsupported;
        }
        if self.rt.smp && (insn.lock || super::is_mem_xchg(insn)) {
            return self.locked(insn);
        }
        if insn.lock && insn.op == 0x1c7 && insn.op64 {
            return Step::Unsupported;
        }
        match op {
            0x00..=0x3f if op & 7 < 6 => {
                let kind = (op >> 3) as usize & 7;
                match op & 7 {
                    0 | 1 => {
                        let Some((a, at)) = self.read_rm(insn, w, matches!(kind, 2 | 3)) else { return Step::Unsupported };
                        let b = self.read_gpr(insn, w, insn.reg(), T_B);
                        let d = if at.is_none() && kind != 7 { self.alu_dst(w, insn.rm(), a, b) } else { T_RES };
                        self.alu(kind, w, d, a, b);
                        if kind != 7 && d == T_RES {
                            self.write_rm(insn, w, at, T_RES);
                        }
                    }
                    2 | 3 => {
                        let Some((b, _)) = self.read_rm(insn, w, false) else { return Step::Unsupported };
                        let a = self.read_gpr(insn, w, insn.reg(), T_B);
                        let d = if kind != 7 { self.alu_dst(w, insn.reg(), a, b) } else { T_RES };
                        self.alu(kind, w, d, a, b);
                        if kind != 7 && d == T_RES {
                            self.write_gpr(insn, w, insn.reg(), T_RES);
                        }
                    }
                    _ => {
                        let d = self.alu_with_imm(kind, w, Some(0), guest_reg(0), sext32(insn.imm));
                        if kind != 7 && d == T_RES {
                            self.write_gpr(insn, w, 0, T_RES);
                        }
                    }
                }
            }
            0x40..=0x4f => {
                let w = Ow::full(insn);
                let n = insn.op_reg();
                let a = guest_reg(n);
                let d = self.alu_dst(w, n, a, a);
                self.inc_dec(op >= 0x48, w, d, a);
                if d == T_RES {
                    self.write_gpr(insn, w, n, T_RES);
                }
            }
            0x50..=0x57 if !Self::odd_stack(insn) => self.push(guest_reg(insn.op_reg())),
            0x58..=0x5f if !Self::odd_stack(insn) => {
                let (sp, n, dst) = (guest_reg(SP), self.slot() as u32, insn.op_reg());
                let top = self.stack_top();
                if dst == SP {
                    self.load(self.slot_width(), sp, top);
                } else {
                    self.load(self.slot_width(), guest_reg(dst), top);
                    self.a.add_imm(self.sp_size(), sp, sp, n);
                }
            }
            0x63 if insn.code64 => {
                let w = Ow::full(insn);
                let d = guest_reg(insn.reg());
                match insn.mem {
                    Some(m) if w == Ow::Q => {
                        let Some(m) = self.ea(insn, &m) else { return Step::Unsupported };
                        let (base, off) = self.near(m, 4);
                        self.a.ldrs(Width::W, Size::X, d, base, off);
                    }
                    None if w == Ow::Q => self.a.sxtw(d, guest_reg(insn.rm())),
                    _ => return Step::Unsupported,
                }
            }
            0x68 | 0x6a if !Self::odd_stack(insn) => {
                let v = if op == 0x6a { sext8(insn.imm) } else { sext32(insn.imm) };
                self.a.mov_imm(Size::X, T_B, v as u64);
                self.push(T_B);
            }
            0x69 | 0x6b | 0x1af => {
                let w = Ow::full(insn);
                let Some((a, _)) = self.read_rm(insn, w, false) else { return Step::Unsupported };
                let b = if op == 0x1af {
                    guest_reg(insn.reg())
                } else {
                    let v = if op == 0x6b { sext8(insn.imm) } else { sext32(insn.imm) };
                    self.a.mov_imm(w.size(), T_B, v as u64 & sz_mask(w.size()));
                    // The flags take T_B.
                    self.a.mov(Size::X, T_E, T_B);
                    T_E
                };
                self.imul(w, a, b);
                self.write_gpr(insn, w, insn.reg(), T_RES);
            }
            0x70..=0x7f | 0x180..=0x18f if !Self::odd_stack(insn) => {
                let Some(target) = self.target(insn) else { return Step::Unsupported };
                let skip = self.a.label();
                self.branch_if(op, skip, true);
                self.goto(target);
                self.a.bind(skip);
                return Step::Branch;
            }
            0x80 | 0x81 | 0x83 => {
                let kind = insn.ext();
                let imm = if op == 0x81 { sext32(insn.imm) } else { sext8(insn.imm) };
                let Some((a, at)) = self.read_rm(insn, w, matches!(kind, 2 | 3)) else { return Step::Unsupported };
                let d = self.alu_with_imm(kind, w, at.is_none().then(|| insn.rm()), a, imm);
                if kind != 7 && d == T_RES {
                    self.write_rm(insn, w, at, T_RES);
                }
            }
            0x84 | 0x85 => {
                let Some((a, _)) = self.read_rm(insn, w, false) else { return Step::Unsupported };
                let b = self.read_gpr(insn, w, insn.reg(), T_B);
                self.alu(4, w, T_RES, a, b);
            }
            0x86 | 0x87 => {
                let Some((a, at)) = self.read_rm(insn, w, false) else { return Step::Unsupported };
                let b = self.read_gpr(insn, w, insn.reg(), T_B);
                self.a.mov(Size::X, T_C, a);
                self.a.mov(Size::X, T_D, b);
                self.write_rm(insn, w, at, T_D);
                self.write_gpr(insn, w, insn.reg(), T_C);
            }
            0x88 | 0x89 => {
                let v = self.read_gpr(insn, w, insn.reg(), T_B);
                match insn.mem {
                    Some(m) => {
                        let Some(m) = self.ea(insn, &m) else { return Step::Unsupported };
                        self.store(w.mem(), v, m);
                    }
                    None => self.write_gpr(insn, w, insn.rm(), v),
                }
            }
            0x8a | 0x8b => match insn.mem {
                Some(m) if !w.narrow() => {
                    let Some(m) = self.ea(insn, &m) else { return Step::Unsupported };
                    self.load(w.mem(), guest_reg(insn.reg()), m);
                }
                _ => {
                    let Some((v, _)) = self.read_rm(insn, w, false) else { return Step::Unsupported };
                    self.write_gpr(insn, w, insn.reg(), v);
                }
            },
            0x8c if insn.ext() < 6 => {
                let at = [state::ES_SEL, state::CS_SEL, state::SS_SEL, state::DS_SEL, state::FS_SEL, state::GS_SEL][insn.ext()];
                let m = match insn.mem {
                    Some(m) => {
                        let Some(m) = self.ea(insn, &m) else { return Step::Unsupported };
                        Some(m)
                    }
                    None => None,
                };
                self.a.ldr(Width::W, T_A, STATE, at as i32);
                match m {
                    Some(m) => self.store(Width::H, T_A, m),
                    None => self.write_gpr(insn, Ow::full(insn), insn.rm(), T_A),
                }
            }
            0x8e if matches!(insn.ext(), 0 | 2..=5) => {
                let Some((v, _)) = self.read_rm(insn, Ow::H, false) else { return Step::Unsupported };
                self.logic(Logic::And, Size::W, T_A, v, 0xffff);
                return self.load_seg(insn.ext());
            }
            0x1a0 | 0x1a8 if insn.code64 && !Self::odd_stack(insn) => {
                self.a.ldr(Width::W, T_A, STATE, if op == 0x1a0 { state::FS_SEL } else { state::GS_SEL } as i32);
                self.push(T_A);
            }
            0x1a1 | 0x1a9 if insn.code64 && !Self::odd_stack(insn) => {
                let top = self.stack_top();
                self.load(Width::H, T_A, top);
                let step = self.load_seg(if op == 0x1a1 { FS } else { GS } as usize);
                self.a.add_imm(Size::X, guest_reg(SP), guest_reg(SP), 8);
                return step;
            }
            0x8d => {
                let Some(m) = insn.mem else { return Step::Unsupported };
                let w = Ow::full(insn);
                let d = if w.narrow() { T_RES } else { guest_reg(insn.reg()) };
                if insn.addr64 && m.base == RIP {
                    self.a.mov_imm(w.size(), d, self.next.wrapping_add(sext32(m.disp) as u64) & sz_mask(w.size()));
                } else if insn.addr64 {
                    let plain = Insn { seg_override: None, ..*insn };
                    let Some(m) = self.ea(&plain, &m) else { return Step::Unsupported };
                    self.add_const(w.size(), d, m.base, m.disp);
                } else if insn.addr32 {
                    self.ea32(insn, &m, d);
                } else {
                    return Step::Unsupported;
                }
                if w.narrow() {
                    self.write_gpr(insn, w, insn.reg(), T_RES);
                }
            }
            0x90 if insn.rex & 1 == 0 => {}
            0x90..=0x97 => {
                let w = Ow::full(insn);
                let (a, b) = (guest_reg(0), guest_reg(insn.op_reg()));
                self.a.mov(Size::X, T_A, a);
                self.a.mov(Size::X, T_B, b);
                self.write_gpr(insn, w, 0, T_B);
                self.write_gpr(insn, w, insn.op_reg(), T_A);
            }
            0x98 => {
                let ax = guest_reg(0);
                match Ow::full(insn) {
                    Ow::Q => self.a.sxtw(ax, ax),
                    Ow::D => self.a.sxth(Size::W, ax, ax),
                    _ => {
                        self.a.sxtb(Size::W, T_A, ax);
                        self.a.bfi(Size::X, ax, T_A, 0, 16);
                    }
                }
            }
            0x99 => {
                let (ax, dx) = (guest_reg(0), guest_reg(2));
                match Ow::full(insn) {
                    Ow::H => {
                        self.a.sbfx(Size::W, T_A, ax, 15, 1);
                        self.a.bfi(Size::X, dx, T_A, 0, 16);
                    }
                    w => self.a.asr_imm(w.size(), dx, ax, w.bits() - 1),
                }
            }
            0x9c if !Self::odd_stack(insn) => {
                read_eflags(&mut self.a, T_A, T_B);
                self.push(T_A);
            }
            0x9d if !Self::odd_stack(insn) => return self.popf(),
            0xa0..=0xa3 if insn.addr64 || !insn.code64 && insn.addr32 => {
                let mut at = insn.imm as u64;
                if insn.addr64 {
                    at |= (insn.imm2 as u64) << 32;
                }
                self.a.mov_imm(Size::X, T_ADDR, at);
                if let Some(seg) = insn.seg_override.filter(|s| *s >= FS) {
                    let base = self.seg_base(seg);
                    self.a.add(if insn.code64 { Size::X } else { Size::W }, T_ADDR, T_ADDR, base);
                }
                let m = Mem { base: T_ADDR, disp: 0 };
                if op < 0xa2 {
                    self.load(w.mem(), T_A, m);
                    self.write_gpr(insn, w, 0, T_A);
                } else {
                    self.store(w.mem(), guest_reg(0), m);
                }
            }
            0xa4..=0xa7 | 0xaa..=0xaf => return self.string(insn),
            0xa8 | 0xa9 => {
                self.alu_with_imm(4, w, None, guest_reg(0), sext32(insn.imm));
            }
            0xb0..=0xb7 => {
                self.a.movz(Size::W, T_A, insn.imm & 0xff, 0);
                self.write_gpr(insn, Ow::B, insn.op_reg(), T_A);
            }
            0xb8..=0xbf => {
                let d = guest_reg(insn.op_reg());
                match Ow::full(insn) {
                    Ow::Q => self.a.mov_imm(Size::X, d, insn.imm as u64 | (insn.imm2 as u64) << 32),
                    Ow::D => self.a.mov_imm(Size::W, d, insn.imm as u64),
                    _ => {
                        self.a.movz(Size::W, T_A, insn.imm & 0xffff, 0);
                        self.a.bfi(Size::X, d, T_A, 0, 16);
                    }
                }
            }
            0xc0 | 0xc1 => return self.shift(insn, w, Some(insn.imm & 0xff)),
            0xd0 | 0xd1 => return self.shift(insn, w, Some(1)),
            0xd2 | 0xd3 => return self.shift(insn, w, None),
            0xc2 | 0xc3 if !Self::odd_stack(insn) => {
                let top = self.stack_top();
                self.load(self.slot_width(), T_F, top);
                self.check_target();
                let n = self.slot() + if op == 0xc2 { insn.imm as i64 & 0xffff } else { 0 };
                self.add_const(self.sp_size(), guest_reg(SP), guest_reg(SP), n);
                self.ret_predicted();
                return Step::End;
            }
            0xc6 | 0xc7 if insn.ext() == 0 => {
                let v = if op == 0xc6 { insn.imm as i64 } else { sext32(insn.imm) } as u64 & w.mask();
                match insn.mem {
                    Some(m) => {
                        let Some(m) = self.ea(insn, &m) else { return Step::Unsupported };
                        let src = if v == 0 { ZR } else { T_B };
                        if v != 0 {
                            self.a.mov_imm(w.size(), T_B, v);
                        }
                        self.store(w.mem(), src, m);
                    }
                    None if w.narrow() => {
                        self.a.movz(Size::W, T_B, v as u32, 0);
                        self.write_gpr(insn, w, insn.rm(), T_B);
                    }
                    None => self.a.mov_imm(w.size(), guest_reg(insn.rm()), v),
                }
            }
            0xc9 if !Self::odd_stack(insn) => {
                let (sp, bp, n) = (guest_reg(SP), guest_reg(5), self.slot() as u32);
                let sz = self.sp_size();
                if sz == Size::W {
                    self.a.mov(Size::W, T_ADDR, bp);
                }
                let base = if sz == Size::W { T_ADDR } else { bp };
                self.load(self.slot_width(), T_A, Mem { base, disp: 0 });
                self.a.add_imm(sz, sp, bp, n);
                self.a.mov(sz, bp, T_A);
            }
            0xcf => return self.iretq(insn),
            0xe0..=0xe3 if !insn.addr32 || Self::odd_stack(insn) => return Step::Unsupported,
            0xe3 => {
                let Some(target) = self.target(insn) else { return Step::Unsupported };
                let sz = if insn.addr64 { Size::X } else { Size::W };
                let skip = self.a.label();
                self.a.cbnz(sz, guest_reg(CX), skip);
                self.goto(target);
                self.a.bind(skip);
                self.goto(self.next);
                return Step::End;
            }
            0xe0..=0xe2 => {
                let Some(target) = self.target(insn) else { return Step::Unsupported };
                let sz = if insn.addr64 { Size::X } else { Size::W };
                let (skip, cx) = (self.a.label(), guest_reg(CX));
                self.a.sub_imm(sz, cx, cx, 1);
                self.a.cbz(sz, cx, skip);
                match op {
                    0xe0 => self.a.b_cond(Cond::Eq, skip),
                    0xe1 => self.a.b_cond(Cond::Ne, skip),
                    _ => {}
                }
                self.goto(target);
                self.a.bind(skip);
                self.goto(self.next);
                return Step::End;
            }
            0xed if insn.op32 && !self.user => self.read_pm_timer(),
            0xe8 if !Self::odd_stack(insn) => {
                let Some(target) = self.target(insn) else { return Step::Unsupported };
                return self.call(move |e| e.goto(target));
            }
            0xe9 | 0xeb if !Self::odd_stack(insn) => {
                let Some(target) = self.target(insn) else { return Step::Unsupported };
                self.goto(target);
                return Step::End;
            }
            0xf5 => self.a.cfinv(),
            0xf8 | 0xf9 => {
                self.a.movz(Size::W, T_B, (op == 0xf8) as u32, 0);
                self.a.rmif(T_B, 63, 0b0010);
            }
            0xfa if !self.user => self.a.str(Width::W, ZR, STATE, state::IF_FLAG as i32),
            0xfb if !self.user => {
                self.sti();
                return Step::Shadow;
            }
            0xfc => self.a.str(Width::W, ZR, STATE, state::DF as i32),
            0xfd => {
                self.a.movz(Size::W, T_B, 1, 0);
                self.a.str(Width::W, T_B, STATE, state::DF as i32);
            }
            0xf6 | 0xf7 => match insn.ext() {
                0 | 1 => {
                    let Some((a, _)) = self.read_rm(insn, w, false) else { return Step::Unsupported };
                    let imm = if op == 0xf6 { insn.imm as i64 } else { sext32(insn.imm) };
                    self.alu_with_imm(4, w, None, a, imm);
                }
                2 => {
                    let Some((a, at)) = self.read_rm(insn, w, false) else { return Step::Unsupported };
                    self.a.mvn(w.size(), T_RES, a);
                    self.write_rm(insn, w, at, T_RES);
                }
                3 => {
                    let Some((a, at)) = self.read_rm(insn, w, false) else { return Step::Unsupported };
                    self.alu(5, w, T_RES, ZR, a);
                    self.write_rm(insn, w, at, T_RES);
                }
                4 | 5 => return self.mul_wide(insn, w, insn.ext() == 5),
                _ => return self.div(insn, w, insn.ext() == 7),
            },
            0xfe | 0xff if insn.ext() < 2 => {
                let Some((a, at)) = self.read_rm(insn, w, false) else { return Step::Unsupported };
                let d = if at.is_none() { self.alu_dst(w, insn.rm(), a, a) } else { T_RES };
                self.inc_dec(insn.ext() == 1, w, d, a);
                if d == T_RES {
                    self.write_rm(insn, w, at, T_RES);
                }
            }
            0xff if matches!(insn.ext(), 2 | 4 | 6) && !Self::odd_stack(insn) => {
                let w = if self.code64 { Ow::Q } else { Ow::D };
                let Some((v, _)) = self.read_rm(insn, w, false) else { return Step::Unsupported };
                if insn.ext() == 6 {
                    self.push(v);
                    return Step::Next;
                }
                self.a.mov(w.size(), T_F, v);
                self.check_target();
                if insn.ext() == 2 {
                    return self.call(|e| e.goto_indirect());
                }
                self.goto_indirect();
                return Step::End;
            }
            0x101 if insn.code64 && insn.modrm == 0xf8 && !self.user => {
                self.a.ldr(Width::X, T_A, STATE, long::KERNEL_GS as i32);
                self.a.str(Width::X, SEG_BASE, STATE, long::KERNEL_GS as i32);
                self.a.str(Width::X, T_A, STATE, long::GS_BASE as i32);
                self.a.mov(Size::X, SEG_BASE, T_A);
            }
            0x101 if insn.ext() == 7 && insn.mem.is_some() && insn.code64 && !self.user => {
                let Some(m) = self.ea(insn, &insn.mem.unwrap()) else { return Step::Unsupported };
                self.add_const(Size::X, T_ADDR, m.base, m.disp);
                self.a.mov_imm(Size::X, T_F, self.at);
                self.call_runtime(self.rt.invlpg);
            }
            0x105 => return self.syscall(),
            0x107 => return self.sysret(insn),
            0x10d | 0x118 if insn.mem.is_some() => {}
            0x119..=0x11f => {}
            0x120 | 0x122 => return self.mov_cr(insn),
            0x130 | 0x132 if insn.code64 && !self.user => self.base_msr(op == 0x130),
            0x131 => self.rdtsc(),
            0x140..=0x14f => {
                let w = Ow::full(insn);
                let Some((v, _)) = self.read_rm(insn, w, false) else { return Step::Unsupported };
                let d = guest_reg(insn.reg());
                if w == Ow::H {
                    self.a.mov(Size::X, T_C, d);
                    self.a.bfi(Size::X, T_C, v, 0, 16);
                }
                let (sz, v) = if w == Ow::H { (Size::X, T_C) } else { (w.size(), v) };
                match x86_cond(op) {
                    Some(c) => self.a.csel(sz, d, v, d, c),
                    None => {
                        let (skip, keep) = (self.a.label(), self.a.label());
                        self.branch_if(op, skip, true);
                        self.a.mov(sz, d, v);
                        self.a.b(keep);
                        self.a.bind(skip);
                        self.a.mov(sz, d, d);
                        self.a.bind(keep);
                    }
                }
            }
            0x190..=0x19f => {
                let m = match insn.mem {
                    Some(m) => {
                        let Some(m) = self.ea(insn, &m) else { return Step::Unsupported };
                        Some(m)
                    }
                    None => None,
                };
                match x86_cond(op) {
                    Some(c) => self.a.cset(Size::W, T_RES, c),
                    None => {
                        self.parity_odd(T_RES);
                        self.logic(Logic::And, Size::W, T_RES, T_RES, 1);
                        if op & 1 == 0 {
                            self.logic(Logic::Eor, Size::W, T_RES, T_RES, 1);
                        }
                    }
                }
                self.write_rm(insn, Ow::B, m, T_RES);
            }
            0x1a3 | 0x1ab | 0x1b3 | 0x1bb => return self.bit_op(insn, (op as usize >> 3) & 3, true),
            0x1ba if insn.ext() >= 4 => return self.bit_op(insn, insn.ext() - 4, false),
            0x1a4 | 0x1a5 | 0x1ac | 0x1ad => return self.double_shift(insn),
            0x9b => {
                let slow = self.bail();
                self.a.ldr(Width::W, T_A, STATE, state::X87_BASE as i32);
                self.a.cbz(Size::W, T_A, slow);
            }
            0x1ae if insn.mem.is_none() && matches!(insn.modrm, 0xe8 | 0xf0 | 0xf8) => self.a.dmb(0xb),
            0x1ae if insn.rep == Rep::None && !insn.opsize_prefix && matches!(insn.ext(), 2 | 3) => return self.mxcsr(insn),
            0x108 | 0x109 if !self.user => {}
            0x1b0 | 0x1b1 => {
                let Some((a, at)) = self.read_rm(insn, w, false) else { return Step::Unsupported };
                self.a.mov(Size::X, T_A, a);
                let new = self.read_gpr(insn, w, insn.reg(), T_B);
                self.a.mov(Size::X, T_B, new);
                self.need = flags::ALL;
                // The store may fault, so it comes before the flags change.
                let (same, stored) = (self.a.label(), self.a.label());
                let ax = guest_reg(0);
                self.a.eor(Size::X, T_C, T_A, ax);
                if w != Ow::Q {
                    self.logic(Logic::And, Size::X, T_C, T_C, w.mask());
                }
                self.a.cbz(Size::X, T_C, same);
                if let Some(m) = at {
                    self.store(w.mem(), T_A, m);
                }
                self.alu(7, w, T_RES, ax, T_A);
                self.write_gpr(insn, w, 0, T_A);
                self.a.b(stored);
                self.a.bind(same);
                if let Some(m) = at {
                    self.store(w.mem(), T_B, m);
                }
                self.alu(7, w, T_RES, ax, T_A);
                if at.is_none() {
                    self.write_gpr(insn, w, insn.rm(), T_B);
                }
                self.a.bind(stored);
            }
            0x1b6 | 0x1b7 | 0x1be | 0x1bf => {
                let from = Ow::of(insn);
                let from = if from == Ow::B { Ow::B } else { Ow::H };
                let w = Ow::full(insn);
                let signed = op >= 0x1be;
                let d = if w == Ow::H { T_RES } else { guest_reg(insn.reg()) };
                match insn.mem {
                    Some(m) => {
                        let Some(m) = self.ea(insn, &m) else { return Step::Unsupported };
                        let (base, off) = self.near(m, from.bits() as i64 / 8);
                        if signed {
                            self.a.ldrs(from.mem(), w.size(), d, base, off);
                        } else {
                            self.a.ldr(from.mem(), d, base, off);
                        }
                    }
                    None => {
                        let v = self.read_gpr(insn, from, insn.rm(), T_A);
                        if signed {
                            self.a.sbfx(w.size(), d, v, 0, from.bits());
                        } else {
                            self.a.ubfx(Size::W, d, v, 0, from.bits());
                        }
                    }
                }
                if w == Ow::H {
                    self.write_gpr(insn, w, insn.reg(), T_RES);
                }
            }
            0x1bc | 0x1bd if insn.op32 => {
                let w = Ow::full(insn);
                let sz = w.size();
                let Some((v, _)) = self.read_rm(insn, w, false) else { return Step::Unsupported };
                let d = guest_reg(insn.reg());
                self.a.mov(sz, T_A, v);
                let done = self.a.label();
                self.a.movz(Size::W, T_B, 4, 0);
                self.a.cbz(sz, T_A, done);
                if op == 0x1bc {
                    self.a.rbit(sz, T_A, T_A);
                    self.a.clz(sz, d, T_A);
                } else {
                    self.a.clz(sz, T_A, T_A);
                    self.logic(Logic::Eor, Size::W, d, T_A, w.bits() as u64 - 1);
                }
                self.a.mov(Size::W, T_B, ZR);
                self.a.bind(done);
                if self.needs(flags::ZF) {
                    self.a.rmif(T_B, 0, 0b0100);
                }
            }
            0x1c0 | 0x1c1 => {
                let Some((a, at)) = self.read_rm(insn, w, false) else { return Step::Unsupported };
                self.a.mov(Size::X, T_A, a);
                let b = self.read_gpr(insn, w, insn.reg(), T_B);
                self.alu(0, w, T_RES, T_A, b);
                if at.is_some() {
                    self.write_rm(insn, w, at, T_RES);
                    self.write_gpr(insn, w, insn.reg(), T_A);
                } else {
                    self.write_gpr(insn, w, insn.reg(), T_A);
                    self.write_rm(insn, w, None, T_RES);
                }
            }
            0x1c3 if insn.mem.is_some() && insn.rep == Rep::None && !insn.opsize_prefix => {
                let Some(m) = self.ea(insn, &insn.mem.unwrap()) else { return Step::Unsupported };
                self.store(Ow::full(insn).mem(), guest_reg(insn.reg()), m);
            }
            0x1c7 if insn.ext() == 1 && !insn.op64 && insn.mem.is_some() => {
                let Some(m) = self.ea(insn, &insn.mem.unwrap()) else { return Step::Unsupported };
                let m = self.settle(m, 8);
                self.load(Width::X, T_E, m);
                self.a.mov(Size::W, T_A, guest_reg(0));
                self.a.bfi(Size::X, T_A, guest_reg(2), 32, 32);
                self.a.mov(Size::W, T_B, guest_reg(3));
                self.a.bfi(Size::X, T_B, guest_reg(CX), 32, 32);
                let same = self.a.label();
                self.a.eor(Size::X, T_C, T_A, T_E);
                self.a.cbz(Size::X, T_C, same);
                self.a.mov(Size::X, T_B, T_E);
                self.a.bind(same);
                self.store(Width::X, T_B, m);
                self.cmpxchg8b_done();
            }
            0x1c8..=0x1cf => {
                let d = guest_reg(insn.op_reg());
                match Ow::full(insn) {
                    Ow::H => self.a.bfi(Size::X, d, ZR, 0, 16),
                    w => self.a.rev(w.size(), d, d),
                }
            }
            _ => return Step::Unsupported,
        }
        Step::Next
    }

    // Checks of the code bytes.

    /// Branches to `slow` unless memory at `at`, all on one page, holds `bytes`.
    fn check_bytes(&mut self, at: u64, bytes: &[u8], slow: Label) {
        self.a.mov_imm(Size::X, T_ADDR, at);
        let mut off = 0;
        while off < bytes.len() {
            let n = match bytes.len() - off {
                8.. => 8,
                4.. => 4,
                2.. => 2,
                _ => 1,
            };
            let want = bytes[off..off + n].iter().rev().fold(0u64, |v, &b| v << 8 | b as u64);
            let w = [Width::B, Width::H, Width::W, Width::X][n.trailing_zeros() as usize];
            if off > 248 {
                self.a.mov_imm(Size::X, T_ADDR, at + off as u64);
                self.a.ldr(w, T_B, T_ADDR, 0);
            } else {
                self.a.ldr(w, T_B, T_ADDR, off as i32);
            }
            self.a.mov_imm(Size::X, T_C, want);
            self.a.eor(Size::X, T_B, T_B, T_C);
            self.a.cbnz(Size::X, T_B, slow);
            off += n;
        }
    }
}

fn sz_mask(sz: Size) -> u64 {
    if sz == Size::X { u64::MAX } else { 0xffff_ffff }
}

/// Whether the translator handles this instruction rather than leaving it to
/// the interpreter.
pub fn translatable(insn: &Insn, rip: u64, user: bool, rt: &Entries) -> bool {
    let p = Params { rip, isa: Isa::Mmx, block_va: 0, rt_va: 0, rt, chain: false, user, code64: insn.code64, self_check: false };
    let mut e = Emit::new(&p);
    e.next = e.wrap(rip.wrapping_add(insn.len as u64));
    !matches!(e.insn(insn, 0), Step::Unsupported)
}

/// The end of `insn` at `pc`, if all of it lies on `page`.
fn end_on(page: u64, pc: u64, insn: &Insn) -> Option<u64> {
    let last = pc.wrapping_add(insn.len as u64 - 1);
    (last & !0xfff == page).then(|| last.wrapping_add(1))
}

/// Flags that code at `at` may read before it writes them, looking only at `page`.
fn live_in(p: &Params, byte: &mut impl FnMut(u64) -> Option<u8>, at: u64) -> u8 {
    let page = p.rip & !0xfff;
    let (mut live, mut written, mut pc) = (0, 0, at);
    for _ in 0..16 {
        if pc & !0xfff != page {
            break;
        }
        let Some(insn) = decode_for(p.isa, p.code64, |i| byte(pc.wrapping_add(i as u64))) else { break };
        let Some(end) = end_on(page, pc, &insn) else { break };
        let e = effect(&insn);
        live |= e.reads & !written;
        if e.flow != flags::Flow::Next {
            break;
        }
        written |= e.writes;
        if live | written == flags::ALL {
            return live;
        }
        pc = end;
    }
    live | (flags::ALL & !written)
}

/// The flags that each instruction of the block must produce.
fn flag_needs(p: &Params, byte: &mut impl FnMut(u64) -> Option<u8>) -> Vec<u8> {
    let page = p.rip & !0xfff;
    let mut effects = Vec::new();
    let mut pc = p.rip;
    let mut live_out = None;
    while effects.len() < MAX_INSNS {
        let Some(insn) = decode_for(p.isa, p.code64, |i| byte(pc.wrapping_add(i as u64))) else { break };
        let Some(end) = end_on(page, pc, &insn) else { break };
        let mut e = effect(&insn);
        if e.flow == flags::Flow::Branch {
            let target = end.wrapping_add(relative(&insn) as u64);
            e.reads |= live_in(p, byte, target);
            e.flow = flags::Flow::Next;
        }
        let flow = e.flow;
        effects.push(e);
        pc = end;
        if flow == flags::Flow::End {
            live_out = Some(match insn.op {
                0xe9 | 0xeb => live_in(p, byte, end.wrapping_add(relative(&insn) as u64)),
                _ => flags::ALL,
            });
            break;
        }
    }
    let live_out = live_out.unwrap_or_else(|| live_in(p, byte, pc));
    flags::needed(&effects, live_out)
}

/// Translates the block at `p.rip`; `byte` reads its code by linear address,
/// from its page and the next one.
pub fn compile(p: &Params, mut byte: impl FnMut(u64) -> Option<u8>) -> Compiled {
    // Verify mode compares the flags wherever a block ends.
    let need = if p.self_check || !p.chain { Vec::new() } else { flag_needs(p, &mut byte) };
    let mut max = MAX_INSNS;
    loop {
        match compile_pass(p, &mut byte, &need, max) {
            Some(c) => return c,
            None => max /= 2,
        }
    }
}

/// One translation of at most `max_insns` instructions, or None when the code
/// is too long for its branches.
fn compile_pass(p: &Params, byte: &mut impl FnMut(u64) -> Option<u8>, need: &[u8], max_insns: usize) -> Option<Compiled> {
    let mut e = Emit::new(p);
    let page = e.page;
    let mut boundaries = Vec::new();
    let (mut pc, mut insns) = (p.rip, 0);
    let (mut unverifiable, mut retry, mut interp_after) = (false, false, None);
    let mut code_end = p.rip;
    // ICOUNT is added where each stretch between side exits starts: (word, instructions before it).
    let mut count_sites = vec![(0usize, 0usize)];
    e.a.nop();
    let (check, body) = (e.a.label(), e.a.label());
    if p.self_check {
        e.a.b(check);
    }
    e.a.bind(body);
    // Where the instruction whose interrupt shadow is open starts.
    let mut shadow: Option<(usize, u64, usize, usize)> = None;
    let stop = |e: &mut Emit, at: u64, start: usize| {
        e.truncate_to(start);
        e.exit_interp(at);
    };
    loop {
        let mut missing = false;
        let insn = decode_for(p.isa, p.code64, |i| {
            let b = byte(pc.wrapping_add(i as u64));
            missing |= b.is_none();
            b
        });
        let crosses = insn.is_some_and(|insn| end_on(page, pc, &insn).is_none());
        if crosses || !insn.is_some_and(|insn| !sse::is_sse(&insn) && e.windowed(&insn)) {
            e.close_window();
        }
        let start = e.a.pos();
        let Some(insn) = insn else {
            code_end = code_end.max(pc.wrapping_add(15));
            match shadow {
                Some((start, at, n, nb)) => {
                    boundaries.truncate(nb + 1);
                    insns = n;
                    stop(&mut e, at, start);
                }
                None if insns == 0 => {
                    e.exit_interp(pc);
                    interp_after = Some(0);
                    retry = missing;
                }
                None => e.goto(pc),
            }
            break;
        };
        let nb = boundaries.len();
        boundaries.push((start as u32, pc as u32));
        unverifiable |= (insn.rep != Rep::None && matches!(insn.op, 0xa4..=0xa7 | 0xaa..=0xaf)) || insn.op == 0x131;
        let end = e.wrap(pc.wrapping_add(insn.len as u64));
        (e.at, e.next) = (pc, end);
        e.stored = false;
        e.need = need.get(insns).copied().unwrap_or(flags::ALL);
        e.in_shadow = shadow.is_some();
        if crosses {
            if let Some((start, at, n, nb)) = shadow {
                boundaries.truncate(nb + 1);
                insns = n;
                stop(&mut e, at, start);
                break;
            }
            let next_page = page.wrapping_add(0x1000);
            let tail: Vec<u8> = (0..insn.len as u64).map(|i| pc.wrapping_add(i)).filter(|a| a & !0xfff != page).map(|a| byte(a).unwrap_or(0)).collect();
            if (p.code64 && !canonical(next_page)) || (!p.code64 && next_page >> 32 != 0) {
                e.exit_interp(pc);
                interp_after.get_or_insert(insns);
                break;
            }
            let slow = e.bail();
            e.check_bytes(next_page, &tail, slow);
            e.need = flags::ALL;
        } else {
            code_end = code_end.max(pc.wrapping_add(insn.len as u64));
        }
        let mut step = e.insn(&insn, start);
        if shadow.is_some() && !matches!(step, Step::Next | Step::Branch | Step::End) {
            step = Step::Unsupported;
        }
        match step {
            Step::Unsupported => {
                match shadow {
                    Some((start, at, n, nb)) => {
                        boundaries.truncate(nb + 1);
                        insns = n;
                        stop(&mut e, at, start);
                    }
                    None => stop(&mut e, pc, start),
                }
                interp_after.get_or_insert(insns);
                break;
            }
            Step::End => {
                insns += 1;
                break;
            }
            Step::Next | Step::Branch | Step::Shadow => {}
        }
        insns += 1;
        pc = end;
        if shadow.is_some() || crosses || insns >= max_insns || !e.on_page(pc) || (p.self_check && e.stored) {
            e.close_window();
        }
        if shadow.is_some() || (p.self_check && e.stored) {
            // Interrupts, or a check of the code the store may have changed.
            e.goto_dispatch(pc);
            break;
        }
        if matches!(step, Step::Shadow) {
            if insns >= max_insns || !e.on_page(pc) || crosses {
                boundaries.truncate(nb + 1);
                insns -= 1;
                let at = e.at;
                stop(&mut e, at, start);
                interp_after.get_or_insert(insns);
                break;
            }
            shadow = Some((start, e.at, insns - 1, nb));
            continue;
        }
        if crosses || insns >= max_insns || !e.on_page(pc) {
            e.goto(pc);
            break;
        }
        if matches!(step, Step::Branch) {
            count_sites.push((e.a.pos(), insns));
            e.a.nop();
        }
    }
    count_sites.retain(|&(_, n)| n <= insns);
    e.emit_cold();
    let stubs = e.finish_windows();
    if p.self_check {
        e.a.bind(check);
        let len = (code_end.wrapping_sub(p.rip)).min(0x1000 - (p.rip & 0xfff));
        let bytes: Vec<u8> = (0..len).map(|i| byte(p.rip + i).unwrap_or(0)).collect();
        let stale = e.a.label();
        e.check_bytes(p.rip, &bytes, stale);
        e.a.b(body);
        e.a.bind(stale);
        e.exit_with(p.rip, reason::STALE);
    }
    let mut code = e.a.try_finish()?;
    for (k, &(word, before)) in count_sites.iter().enumerate() {
        let n = count_sites.get(k + 1).map_or(insns, |s| s.1) - before;
        let mut count = Asm::new();
        count.add_imm(Size::X, ICOUNT, ICOUNT, n as u32);
        code[word] = count.finish()[0];
    }
    Some(Compiled {
        code,
        returns: Vec::new(),
        stubs,
        boundaries,
        insns,
        chains: e.chains,
        unverifiable,
        recent: true,
        interp_after,
        retry,
        x87: Vec::new(),
        x87_loop: false,
        exits: Vec::new(),
    })
}
