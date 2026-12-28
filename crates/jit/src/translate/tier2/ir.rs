//! The second tier's IR: a region as a control-flow graph of blocks in SSA
//! form. Every block takes the eight guest registers and the x86 flags as
//! parameters and hands their values at its end to its successors.

use std::fmt;

use x86::decode::Insn;

pub type Val = u32;
pub type Blk = u32;

/// Number of block parameters: EAX..EDI, then the flags.
pub const PARAMS: usize = 9;
pub const FLAGS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Alu {
    Add,
    Or,
    Adc,
    Sbb,
    And,
    Sub,
    Xor,
    Shl,
    Shr,
    Sar,
    /// Rotates right.
    Ror,
    /// The low half of a 32x32 product.
    Mul,
    /// The high half of a signed or unsigned product. As a `Flags` op: the
    /// flags of IMUL or MUL, whose CF and OF say the high half is needed.
    SMulHi,
    UMulHi,
}

impl Alu {
    /// The x86 group-1 operation with ModRM reg field `n`.
    pub fn group1(n: usize) -> Alu {
        [Alu::Add, Alu::Or, Alu::Adc, Alu::Sbb, Alu::And, Alu::Sub, Alu::Xor, Alu::Sub][n]
    }

    pub fn logic(self) -> bool {
        matches!(self, Alu::Or | Alu::And | Alu::Xor)
    }

    pub fn mul(self) -> bool {
        matches!(self, Alu::Mul | Alu::SMulHi | Alu::UMulHi)
    }
}

pub(crate) use super::super::x87::Src as FSrc;

/// The second operand of x87 arithmetic and compares: a stack slot or memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FOperand {
    Slot(u8),
    Mem(FSrc, Val),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Width {
    B,
    H,
    W,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Op {
    Const(u32),
    /// Block parameter `n`.
    Param(u8),
    /// A 32-bit operation. ADC and SBB take the carry from the flags value `c`.
    Bin(Alu, Val, Val, Option<Val>),
    /// The x86 flags of `op` on `a` and `b`, with `c` as in `Bin` and the
    /// result `r`. 8- and 16-bit operations only define the low bits of
    /// these: NZCV come from them shifted left by `shift`. `bits` are the
    /// flags anything reads, here and in the other flags values.
    Flags {
        op: Alu,
        a: Val,
        b: Val,
        c: Option<Val>,
        r: Val,
        shift: u8,
        bits: u8,
    },
    /// Flags of INC or DEC: CF stays as in `old`.
    IncDecFlags {
        dec: bool,
        a: Val,
        r: Val,
        old: Val,
        shift: u8,
        bits: u8,
    },
    /// Flags of a SHL, SHR or SAR of `a` by `n` (1 to its width minus 1)
    /// giving `r`: AF stays as in `old`. Narrow operands take the low
    /// `32 - shift` bits.
    ShiftFlags {
        op: Alu,
        a: Val,
        n: u8,
        r: Val,
        old: Val,
        shift: u8,
        bits: u8,
    },
    /// Flags of a 32-bit shift by the low five bits of `n`: all stay as in
    /// `old` when those are 0.
    ShiftVarFlags {
        op: Alu,
        a: Val,
        n: Val,
        r: Val,
        old: Val,
        bits: u8,
    },
    /// Flags of a 32-bit ROL or ROR giving `r`: only CF and OF change.
    RotateFlags {
        left: bool,
        r: Val,
        old: Val,
        bits: u8,
    },
    /// 1 when x86 condition `cc` (the low nibble of a Jcc) holds for the flags.
    Cond(u8, Val),
    /// `t` when x86 condition `cc` holds for `flags`, else `f`.
    Select {
        cc: u8,
        flags: Val,
        t: Val,
        f: Val,
    },
    /// `v` with bits `lsb..lsb + width` sign- or zero-extended.
    Extract {
        v: Val,
        lsb: u8,
        width: u8,
        signed: bool,
    },
    /// `dst` with bits `lsb..lsb + width` replaced by the low bits of `src`.
    Insert {
        dst: Val,
        src: Val,
        lsb: u8,
        width: u8,
    },
    Load {
        w: Width,
        signed: bool,
        addr: Val,
    },
    Store {
        w: Width,
        addr: Val,
        val: Val,
    },
    /// A load or store at a constant address that is the APIC's TPR if its
    /// page is the APIC's.
    LoadTpr {
        addr: Val,
    },
    StoreTpr {
        addr: Val,
        val: Val,
    },
    /// The FS segment base.
    FsBase,
    /// An address on the region's page or right after it, where the region now runs.
    Eip(u32),
    // x87 operations name stack slots relative to TOP at the region's entry.
    FLoad {
        slot: u8,
        src: FSrc,
        addr: Val,
    },
    /// Stores a slot as a float or, for I32 and I16, rounded to an integer.
    FStore {
        slot: u8,
        dst: FSrc,
        addr: Val,
    },
    FCopy {
        dst: u8,
        src: u8,
    },
    FConst {
        slot: u8,
        one: bool,
    },
    /// Slot `dst` gets slot `a` and `b` combined by the ModRM operation `reg`.
    FArith {
        reg: u8,
        dst: u8,
        a: u8,
        b: FOperand,
    },
    /// FCHS (0), FABS (1) or FSQRT (2) on a slot.
    FUnary {
        op: u8,
        slot: u8,
    },
    FXch {
        a: u8,
        b: u8,
    },
    /// Sets C0, C2 and C3 of the status word from comparing slot `a` with `b`.
    FCom {
        a: u8,
        b: FOperand,
    },
    /// The x86 flags FCOMI sets from comparing slot `a` with slot `b`.
    FComi {
        a: u8,
        b: u8,
    },
    /// Slot `dst` gets slot `src` when x86 condition `cc` holds for `flags`.
    FSelect {
        cc: u8,
        flags: Val,
        dst: u8,
        src: u8,
    },
    /// The status word.
    FSw,
    /// `Func::sse`'s instruction `i`, emitted by tier 1's translator. The
    /// value is the general register it writes, or with `flags` the x86 flags.
    Sse {
        i: u32,
        flags: bool,
    },
    /// TOP is now `d` slots from where it was at entry; `set` and `clear`
    /// are slots that became full or empty.
    FTop {
        d: u8,
        set: u8,
        clear: u8,
    },
}

impl Op {
    pub fn args(&self) -> Vec<Val> {
        match *self {
            Op::Const(_) | Op::Param(_) | Op::FsBase | Op::Eip(_) => vec![],
            Op::Bin(_, a, b, c) => [Some(a), Some(b), c].into_iter().flatten().collect(),
            Op::Flags { a, b, c, r, .. } => [Some(a), Some(b), c, Some(r)].into_iter().flatten().collect(),
            Op::IncDecFlags { a, r, old, .. } | Op::ShiftFlags { a, r, old, .. } => vec![a, r, old],
            Op::ShiftVarFlags { a, n, r, old, .. } => vec![a, n, r, old],
            Op::RotateFlags { r, old, .. } => vec![r, old],
            Op::Cond(_, f) | Op::FSelect { flags: f, .. } => vec![f],
            Op::Select { flags, t, f, .. } => vec![flags, t, f],
            Op::Extract { v, .. } => vec![v],
            Op::Insert { dst, src, .. } => vec![dst, src],
            Op::Load { addr, .. } | Op::LoadTpr { addr } => vec![addr],
            Op::Store { addr, val, .. } | Op::StoreTpr { addr, val } => vec![addr, val],
            Op::FLoad { addr, .. } | Op::FStore { addr, .. } => vec![addr],
            Op::FArith { b: FOperand::Mem(_, addr), .. } | Op::FCom { b: FOperand::Mem(_, addr), .. } => vec![addr],
            Op::FCopy { .. }
            | Op::FConst { .. }
            | Op::FArith { .. }
            | Op::FUnary { .. }
            | Op::FXch { .. }
            | Op::FCom { .. }
            | Op::FComi { .. }
            | Op::FSw
            | Op::Sse { .. }
            | Op::FTop { .. } => vec![],
        }
    }

    /// The operands needed to compute the value given which flags are read:
    /// all of them but for flags values.
    pub fn used_args(&self) -> Vec<Val> {
        use super::opt::{AF, CF, OF, PF};
        let nzcv = |bits: u8| bits & !(PF | AF) != 0;
        let mut v = Vec::new();
        match *self {
            Op::Flags { op, a, b, c, r, shift, bits } => {
                if nzcv(bits) && (op.mul() || !op.logic() || op == Alu::And && shift == 0) {
                    v.extend([a, b]);
                    v.extend(c);
                }
                if nzcv(bits) && (op.mul() || op.logic() && !(op == Alu::And && shift == 0)) || bits & PF != 0 {
                    v.push(r);
                }
                if bits & AF != 0 && !op.logic() && !op.mul() {
                    v.extend([a, b, r]);
                }
            }
            Op::IncDecFlags { a, r, old, bits, .. } => {
                if nzcv(bits) || bits & AF != 0 {
                    v.push(a);
                }
                if bits & (PF | AF) != 0 {
                    v.push(r);
                }
                if bits & CF != 0 {
                    v.push(old);
                }
            }
            Op::ShiftFlags { a, r, old, bits, .. } => {
                if bits & (CF | OF) != 0 {
                    v.push(a);
                }
                if nzcv(bits) || bits & PF != 0 {
                    v.push(r);
                }
                if bits & AF != 0 {
                    v.push(old);
                }
            }
            Op::ShiftVarFlags { a, n, r, old, bits, .. } if bits != 0 => {
                v.extend([n, old]);
                if bits & (CF | OF) != 0 {
                    v.push(a);
                }
                if bits & !AF != 0 {
                    v.push(r);
                }
            }
            Op::ShiftVarFlags { .. } => {}
            Op::RotateFlags { r, old, bits, .. } => {
                if bits & (CF | OF) != 0 {
                    v.push(r);
                }
                if bits & !(CF | OF) != 0 {
                    v.push(old);
                }
            }
            _ => return self.args(),
        }
        v
    }

    /// Replaces every operand with `f(operand)`.
    pub fn map_args(&mut self, f: impl Fn(Val) -> Val) {
        match self {
            Op::Const(_) | Op::Param(_) | Op::FsBase | Op::Eip(_) => {}
            Op::Bin(_, a, b, c) => {
                *a = f(*a);
                *b = f(*b);
                if let Some(c) = c {
                    *c = f(*c);
                }
            }
            Op::Flags { a, b, c, r, .. } => {
                *a = f(*a);
                *b = f(*b);
                *r = f(*r);
                if let Some(c) = c {
                    *c = f(*c);
                }
            }
            Op::IncDecFlags { a, r, old, .. } | Op::ShiftFlags { a, r, old, .. } => {
                *a = f(*a);
                *r = f(*r);
                *old = f(*old);
            }
            Op::ShiftVarFlags { a, n, r, old, .. } => {
                *a = f(*a);
                *n = f(*n);
                *r = f(*r);
                *old = f(*old);
            }
            Op::RotateFlags { r, old, .. } => {
                *r = f(*r);
                *old = f(*old);
            }
            Op::Cond(_, fl) | Op::FSelect { flags: fl, .. } => *fl = f(*fl),
            Op::Select { flags, t, f: e, .. } => {
                *flags = f(*flags);
                *t = f(*t);
                *e = f(*e);
            }
            Op::Extract { v, .. } => *v = f(*v),
            Op::Insert { dst, src, .. } => {
                *dst = f(*dst);
                *src = f(*src);
            }
            Op::Load { addr, .. } | Op::LoadTpr { addr } => *addr = f(*addr),
            Op::Store { addr, val, .. } | Op::StoreTpr { addr, val } => {
                *addr = f(*addr);
                *val = f(*val);
            }
            Op::FLoad { addr, .. } | Op::FStore { addr, .. } => *addr = f(*addr),
            Op::FArith { b: FOperand::Mem(_, addr), .. } | Op::FCom { b: FOperand::Mem(_, addr), .. } => *addr = f(*addr),
            _ => {}
        }
    }

    /// Whether two values with this operation and operands are always equal.
    pub fn pure(&self) -> bool {
        matches!(self, Op::Const(_) | Op::Bin(_, _, _, None) | Op::Extract { .. } | Op::Insert { .. } | Op::FsBase | Op::Eip(_))
    }

    pub fn has_effect(&self) -> bool {
        matches!(self, Op::Store { .. } | Op::Load { .. } | Op::LoadTpr { .. } | Op::StoreTpr { .. } | Op::Sse { .. }) || self.is_x87()
    }

    /// The x87 slots whose value the operation changes.
    pub fn x87_written(&self) -> u8 {
        match *self {
            Op::FLoad { slot, .. } | Op::FConst { slot, .. } | Op::FUnary { slot, .. } => 1 << slot,
            Op::FCopy { dst, .. } | Op::FArith { dst, .. } | Op::FSelect { dst, .. } => 1 << dst,
            Op::FXch { a, b } => 1 << a | 1 << b,
            _ => 0,
        }
    }

    pub fn is_x87(&self) -> bool {
        matches!(
            self,
            Op::FLoad { .. }
                | Op::FStore { .. }
                | Op::FCopy { .. }
                | Op::FConst { .. }
                | Op::FArith { .. }
                | Op::FUnary { .. }
                | Op::FXch { .. }
                | Op::FCom { .. }
                | Op::FComi { .. }
                | Op::FSelect { .. }
                | Op::FSw
                | Op::FTop { .. }
        )
    }

    pub fn is_flags(&self) -> bool {
        matches!(
            self,
            Op::Flags { .. } | Op::IncDecFlags { .. } | Op::ShiftFlags { .. } | Op::ShiftVarFlags { .. } | Op::RotateFlags { .. } | Op::FComi { .. } | Op::Sse { flags: true, .. }
        )
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Inst {
    pub op: Op,
    /// The x86 instruction it came from.
    pub eip: u32,
}

#[derive(Clone, Debug)]
pub enum Term {
    Jump(Blk),
    /// To `t` when `cond` (a `Cond` value) is 1, else to `f`.
    Branch {
        cond: Val,
        t: Blk,
        f: Blk,
    },
    /// Leaves the region for tier 1 at `eip`.
    Exit(u32),
    /// A CALL whose return address `next` is pushed already. The return comes
    /// back to `inside` when that is in the region.
    Call {
        to: Target,
        next: u32,
        inside: Option<Blk>,
    },
    /// A RET to the address in a value, or another indirect jump.
    Ret(Val),
    Indirect(Val),
}

#[derive(Clone, Copy, Debug)]
pub enum Target {
    Eip(u32),
    Reg(Val),
}

impl Term {
    /// The value the terminator itself reads.
    pub fn arg(&self) -> Option<Val> {
        match *self {
            Term::Branch { cond: v, .. } | Term::Call { to: Target::Reg(v), .. } | Term::Ret(v) | Term::Indirect(v) => Some(v),
            _ => None,
        }
    }

    pub fn arg_mut(&mut self) -> Option<&mut Val> {
        match self {
            Term::Branch { cond: v, .. } | Term::Call { to: Target::Reg(v), .. } | Term::Ret(v) | Term::Indirect(v) => Some(v),
            _ => None,
        }
    }

    pub fn leaves(&self) -> bool {
        !matches!(self, Term::Jump(_) | Term::Branch { .. })
    }
}

#[derive(Clone, Debug)]
pub struct Block {
    /// EIP of the first x86 instruction.
    pub eip: u32,
    /// x86 instructions in the block, for ICOUNT.
    pub insns: u32,
    pub params: [Val; PARAMS],
    pub insts: Vec<Val>,
    /// Values of the guest registers and flags at the end.
    pub outs: [Val; PARAMS],
    pub term: Term,
    /// x87 TOP relative to the entry's and the full slots, at the block's start.
    pub x87_in: (u8, u8),
    /// Where the block leaves the region, the flags the code after it may read.
    pub exit_flags: u8,
}

#[derive(Clone, Debug, Default)]
pub struct Func {
    pub insts: Vec<Inst>,
    pub blocks: Vec<Block>,
    /// For each guest memory access, the guest registers and flags as its x86
    /// instruction found them: what a fault there must leave in place.
    pub snaps: std::collections::HashMap<Val, [Val; PARAMS]>,
    pub x87: Option<X87Info>,
    pub sse: Option<SseInfo>,
}

/// The SSE code of a region. XMM registers it touches stay in V0..V7 from
/// its entry on.
#[derive(Clone, Debug, Default)]
pub struct SseInfo {
    pub insns: Vec<Insn>,
    pub touched: u8,
    pub written: u8,
}

/// What a region with x87 code assumes and touches.
#[derive(Clone, Copy, Debug)]
pub struct X87Info {
    /// Slots full at entry, relative to TOP.
    pub entry_full: u8,
    /// Slots the region reads or writes.
    pub touched: u8,
    pub written: u8,
}

impl Func {
    pub fn push(&mut self, op: Op, eip: u32) -> Val {
        self.insts.push(Inst { op, eip });
        (self.insts.len() - 1) as Val
    }

    pub fn op(&self, v: Val) -> Op {
        self.insts[v as usize].op
    }

    pub fn succs(&self, b: Blk) -> Vec<Blk> {
        match self.blocks[b as usize].term {
            Term::Jump(t) => vec![t],
            Term::Branch { t, f, .. } => vec![t, f],
            Term::Call { inside, .. } => inside.into_iter().collect(),
            Term::Exit(_) | Term::Ret(_) | Term::Indirect(_) => vec![],
        }
    }
}

impl fmt::Display for Func {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, b) in self.blocks.iter().enumerate() {
            writeln!(f, "b{i} @{:08x} params {:?}", b.eip, b.params)?;
            for &v in &b.insts {
                writeln!(f, "  v{v} = {:?}", self.op(v))?;
            }
            writeln!(f, "  outs {:?}", b.outs)?;
            writeln!(f, "  {:?}", b.term)?;
        }
        Ok(())
    }
}
