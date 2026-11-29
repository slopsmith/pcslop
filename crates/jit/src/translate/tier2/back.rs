//! Lowers a region's IR to A64 inside a tier-1 `Emit`, whose exits, chains
//! and fault bookkeeping it reuses.
//!
//! At every block boundary and at every guest memory access the guest
//! registers are in their home registers (w19..w26) and live flags are in
//! tier 1's form (NZCV with CF inverted, PF and AF from w27 and w18), so a
//! fault anywhere is handled exactly as in a tier-1 block. Between those
//! points values live in temporaries, allocated block by block.

use std::collections::HashMap;

use a64::{Cond, Label, Logic, Reg, Shift, Size, Width as AW};

use a64::V;

use super::super::x87::{Snap, X87Block, cv};
use super::super::{Emit, ICOUNT, x86_cond};
use super::ir::*;
use super::opt::{AF, CF, OF, PF, SF, ZF, cond_reads};
use crate::runtime::{AF_AUX, PF_RESULT, STATE, guest_reg};
use crate::state;

const NZCV_BITS: u8 = CF | ZF | SF | OF;
/// Temporaries the allocator hands out; x9 and x15..x16 stay free for
/// addresses and for tier 1's exit code.
const TEMPS: [u8; 13] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 11, 12, 13];
const SCRATCH: Reg = Reg(9);
const SCRATCH2: Reg = Reg(14);

pub struct Lowered {
    pub boundaries: Vec<(u32, u32)>,
    pub insns: usize,
    pub x87: Vec<(u32, Snap)>,
}

const FA: V = V(18);
const FB: V = V(19);

/// Emits `f` into `e`, or None when the allocator ran out of registers.
/// Emits `f` into `e`, or None when the allocator ran out of registers. A
/// region whose entry checks can fail branches to `fallback` then: the tier-1
/// translation of the same code, placed right after the region.
pub fn lower(e: &mut Emit, f: &Func, fallback: Label) -> Option<Lowered> {
    let labels: Vec<Label> = (0..f.blocks.len()).map(|_| e.a.label()).collect();
    let mut boundaries = Vec::new();
    let mut insns = 0;
    if let Some(x) = f.x87 {
        x87_prologue(e, &x, fallback);
    }
    let order = layout(f);
    for (i, &b) in order.iter().enumerate() {
        e.a.bind(labels[b]);
        let next = order.get(i + 1).map(|&n| labels[n]);
        BlockLower::new(e, f, b, &labels, next, &mut boundaries).run()?;
        insns += f.blocks[b].insns as usize;
    }
    let x87 = match f.x87 {
        Some(x) => boundaries.iter().map(|&(w, _)| (w, Snap { dirty: x.touched, xmm: 0, meta: true, note: (0, 0) })).collect(),
        None => Vec::new(),
    };
    Some(Lowered { boundaries, insns, x87 })
}

/// Block order: traces from the entry, each block followed by its likely
/// successor (a loop's back edge, else the x86 fall-through).
fn layout(f: &Func) -> Vec<usize> {
    let mut placed = vec![false; f.blocks.len()];
    let mut order = Vec::with_capacity(f.blocks.len());
    for start in 0..f.blocks.len() {
        let mut b = start;
        while !placed[b] {
            placed[b] = true;
            order.push(b);
            let back = |t: Blk| f.blocks[t as usize].eip <= f.blocks[b].eip;
            let likely = match f.blocks[b].term {
                Term::Jump(t) => vec![t],
                Term::Branch { t, f: fb, .. } if back(t) && !back(fb) => vec![t, fb],
                Term::Branch { t, f: fb, .. } => vec![fb, t],
                Term::Exit(_) => vec![],
            };
            match likely.into_iter().find(|&t| !placed[t as usize]) {
                Some(t) => b = t as usize,
                None => break,
            }
        }
    }
    order
}

/// Checks the control word the region was compiled for and the stack tags
/// it relies on, and loads the slots it reads; any mismatch goes to `fallback`.
fn x87_prologue(e: &mut Emit, x: &X87Info, fallback: Label) {
    let bail = e.a.label();
    // Masked exceptions; FPCR follows RC and precision is checked per result.
    e.a.ldr(AW::W, Reg(15), STATE, state::FCW as i32);
    e.a.mvn(Size::W, Reg(15), Reg(15));
    let ok = e.a.logic_imm(Logic::And, Size::W, Reg(15), Reg(15), 0x3f);
    assert!(ok, "0x3f must encode");
    e.a.cbnz(Size::W, Reg(15), fallback);
    e.x87_enter(bail);
    e.x87_fpcr();
    for i in 0..8 {
        if x.touched & 1 << i != 0 {
            e.x87_need(i, x.entry_full & 1 << i != 0, bail);
        }
    }
    for i in 0..8 {
        if x.touched & x.entry_full & 1 << i != 0 {
            e.st_val(i, bail);
        }
    }
    e.defer(move |e| {
        e.a.bind(bail);
        e.a.b(fallback);
    });
    e.x87 = X87Block::region_body(x.touched);
}

struct BlockLower<'a> {
    e: &'a mut Emit,
    f: &'a Func,
    b: usize,
    labels: &'a [Label],
    next: Option<Label>,
    boundaries: &'a mut Vec<(u32, u32)>,
    /// Index in the block of each value's last use; `END` for live-out.
    last: HashMap<Val, usize>,
    temp_of: HashMap<Val, Reg>,
    free: Vec<Reg>,
    home: [Val; 8],
    /// `Cond` values the branch at the end consumes from NZCV directly.
    fused_cond: Option<Val>,
    /// Bin results whose flags were set by the instruction computing them.
    flags_done: Vec<Val>,
    /// `base + constant` values used only as addresses: each access adds the
    /// constant itself, so they are never computed.
    folded: HashMap<Val, (Val, i32)>,
    /// `base + constant` address values computed without the constant's low
    /// 12 bits, which each access adds itself.
    split: HashMap<Val, i32>,
    /// Single-use `x << n` values each `add` taking them shifts itself.
    shifted: HashMap<Val, (Val, u32)>,
    /// The guest register each value will be committed to, if any.
    want_home: HashMap<Val, usize>,
    /// Index of the instruction being lowered.
    cur: usize,
}

const END: usize = usize::MAX;

impl<'a> BlockLower<'a> {
    fn new(e: &'a mut Emit, f: &'a Func, b: usize, labels: &'a [Label], next: Option<Label>, boundaries: &'a mut Vec<(u32, u32)>) -> Self {
        let blk = &f.blocks[b];
        let mut home = [0; 8];
        home.copy_from_slice(&blk.params[..8]);
        BlockLower {
            e,
            f,
            b,
            labels,
            next,
            boundaries,
            last: HashMap::new(),
            temp_of: HashMap::new(),
            // x2..x4 hold TOP, TAGS and SW in regions with x87 code, as in tier 1.
            free: TEMPS.iter().rev().filter(|&&n| f.x87.is_none() || !(2..=4).contains(&n)).map(|&n| Reg(n)).collect(),
            home,
            fused_cond: None,
            flags_done: Vec::new(),
            folded: HashMap::new(),
            split: HashMap::new(),
            shifted: HashMap::new(),
            want_home: HashMap::new(),
            cur: 0,
        }
    }

    fn blk(&self) -> &'a Block {
        &self.f.blocks[self.b]
    }

    fn op(&self, v: Val) -> Op {
        self.f.op(v)
    }

    /// Finds address arithmetic the accesses can absorb (see `folded`).
    fn find_folds(&mut self) {
        let blk = self.blk();
        let mut uses: HashMap<Val, (usize, usize)> = HashMap::new();
        let mut widths: HashMap<Val, Vec<i32>> = HashMap::new();
        for &v in &blk.insts {
            let op = self.op(v);
            let fw = |src: FSrc| match src {
                FSrc::F64 => Width::W,
                FSrc::I16 => Width::H,
                _ => Width::B,
            };
            let addr = match op {
                Op::Load { addr, w } | Op::Store { addr, w, .. } => Some((addr, w)),
                Op::FLoad { addr, src, .. }
                | Op::FStore { addr, dst: src, .. }
                | Op::FArith { b: FOperand::Mem(src, addr), .. }
                | Op::FCom { b: FOperand::Mem(src, addr), .. } => Some((addr, fw(src))),
                _ => None,
            };
            for a in op.args() {
                let e = uses.entry(a).or_default();
                e.0 += 1;
                if let Some((addr, w)) = addr
                    && a == addr
                    && !matches!(op, Op::Store { val, .. } if val == a)
                {
                    e.1 += 1;
                    let n = match (w, op.is_x87()) {
                        (Width::B, false) => 1,
                        (Width::H, _) => 2,
                        (Width::W, true) => 8,
                        _ => 4,
                    };
                    widths.entry(a).or_default().push(n);
                }
            }
        }
        let fits =
            |v: Val, d: i32| widths.get(&v).is_some_and(|ws| ws.iter().all(|&n| (-256..256).contains(&d) || (d >= 0 && d % n == 0 && d / n < 4096)));
        let escapes = |v: Val| {
            blk.outs.contains(&v) || self.f.snaps.values().any(|s| s.contains(&v)) || matches!(blk.term, Term::Branch { cond, .. } if cond == v)
        };
        for &v in &blk.insts {
            if let Op::Bin(Alu::Add, x, y, None) = self.op(v)
                && let Some(d) = self.konst(y)
                && fits(v, d as i32)
                && uses.get(&v).is_some_and(|&(all, addr)| all == addr && all > 0)
                && !escapes(v)
                && self.konst(x).is_none()
            {
                self.folded.insert(v, (x, d as i32));
            }
            if let Op::Bin(Alu::Add, x, y, None) = self.op(v)
                && !self.folded.contains_key(&v)
                && let Some(d) = self.konst(y)
                && (4096..1 << 24).contains(&d)
                && d & 0xfff != 0
                && fits(v, (d & 0xfff) as i32)
                && uses.get(&v).is_some_and(|&(all, addr)| all == addr && all > 0)
                && !escapes(v)
                && self.konst(x).is_none()
            {
                self.split.insert(v, (d & 0xfff) as i32);
            }
        }
        for &v in &blk.insts {
            if let Op::Bin(Alu::Add, x, y, None) = self.op(v)
                && !self.folded.contains_key(&v)
                && !self.split.contains_key(&v)
            {
                for (other, sh) in [(x, y), (y, x)] {
                    if let Op::Bin(Alu::Shl, z, n, None) = self.op(sh)
                        && let Some(n) = self.konst(n)
                        && n < 32
                        && self.konst(z).is_none()
                        && self.konst(other).is_none()
                        && sh != other
                        && blk.insts.contains(&sh)
                        && uses.get(&sh).is_some_and(|&(all, _)| all == 1)
                        && !escapes(sh)
                    {
                        self.shifted.insert(sh, (z, n));
                        break;
                    }
                }
            }
        }
    }

    fn liveness(&mut self) {
        self.find_folds();
        let blk = self.blk();
        for (i, &v) in blk.insts.iter().enumerate() {
            for a in self.op(v).args() {
                let a = self.folded.get(&a).map_or(a, |&(x, _)| x);
                let a = self.shifted.get(&a).map_or(a, |&(z, _)| z);
                self.last.insert(a, i);
            }
            if let Some(snap) = self.f.snaps.get(&v) {
                for &s in &snap[..8] {
                    self.last.insert(s, i);
                }
            }
        }
        for (r, &v) in blk.outs[..8].iter().enumerate() {
            self.last.insert(v, END);
            self.want_home.entry(v).or_insert(r);
        }
        for &v in &blk.insts {
            if let Some(snap) = self.f.snaps.get(&v) {
                for (r, &s) in snap[..8].iter().enumerate() {
                    self.want_home.entry(s).or_insert(r);
                }
            }
        }
        if let Term::Branch { cond, .. } = blk.term {
            self.last.insert(cond, END);
            if let Some(&lastv) = blk.insts.last()
                && lastv == cond
                && x86_cond(self.cond_cc(cond) as u16).is_some()
                && blk.insts.iter().filter(|&&v| self.op(v).args().contains(&cond)).count() == 0
            {
                self.fused_cond = Some(cond);
            }
        }
    }

    fn cond_cc(&self, v: Val) -> u8 {
        match self.op(v) {
            Op::Cond(cc, _) => cc,
            _ => unreachable!("branch on a value that is not a condition"),
        }
    }

    fn run(mut self) -> Option<()> {
        self.liveness();
        let blk = self.blk();
        if blk.insns > 0 {
            self.e.a.add_imm(Size::X, ICOUNT, ICOUNT, blk.insns);
        }
        let mut eip = None;
        for (i, &v) in blk.insts.iter().enumerate() {
            let at = self.f.insts[v as usize].eip;
            if eip != Some(at) {
                eip = Some(at);
                self.boundaries.push((self.e.a.pos() as u32, at));
                self.e.at = at;
            }
            if let Some(snap) = self.f.snaps.get(&v) {
                let snap = *snap;
                for (r, &s) in snap[..8].iter().enumerate() {
                    self.commit(r, s, i)?;
                }
            }
            self.cur = i;
            self.inst(v, i)?;
            self.release(i);
        }
        if eip.is_none() {
            self.boundaries.push((self.e.a.pos() as u32, blk.eip));
        }
        self.term()
    }

    fn release(&mut self, i: usize) {
        let dead: Vec<Val> = self.temp_of.keys().copied().filter(|v| self.last.get(v).is_none_or(|&l| l != END && l <= i)).collect();
        for v in dead {
            let r = self.temp_of.remove(&v).unwrap();
            self.free.push(r);
        }
    }

    fn alloc(&mut self, v: Val) -> Option<Reg> {
        if let Some(&h) = self.want_home.get(&v) {
            let old = self.home[h];
            let dead = self.last.get(&old).is_none_or(|&l| l != END && l <= self.cur);
            let elsewhere = self.home.iter().enumerate().any(|(o, &x)| o != h && x == old) || self.temp_of.contains_key(&old);
            if old != v && (dead || elsewhere) && self.konst(v).is_none() {
                self.home[h] = v;
                return Some(guest_reg(h));
            }
        }
        self.alloc_temp(v)
    }

    fn alloc_temp(&mut self, v: Val) -> Option<Reg> {
        let r = self.free.pop()?;
        self.temp_of.insert(v, r);
        Some(r)
    }

    /// The register holding `v`, materialising a constant into SCRATCH if
    /// `scratch` is given (it must not be reused before the use).
    fn get(&mut self, v: Val, scratch: Reg) -> Reg {
        if let Some(&r) = self.temp_of.get(&v) {
            return r;
        }
        if let Some(h) = self.home.iter().position(|&x| x == v) {
            return guest_reg(h);
        }
        match self.op(v) {
            Op::Const(c) => {
                self.e.a.mov_imm(Size::W, scratch, c as u64);
                scratch
            }
            Op::FsBase => {
                self.e.a.ldr(AW::W, scratch, STATE, state::FS_BASE as i32);
                scratch
            }
            other => panic!("tier 2 lost the value v{v} = {other:?}"),
        }
    }

    fn konst(&self, v: Val) -> Option<u32> {
        match self.op(v) {
            Op::Const(c) => Some(c),
            _ => None,
        }
    }

    /// Puts `v` into guest register `r`'s home before instruction `i`.
    fn commit(&mut self, r: usize, v: Val, i: usize) -> Option<()> {
        let old = self.home[r];
        if old == v {
            return Some(());
        }
        let elsewhere = self.temp_of.contains_key(&old) || self.home.iter().enumerate().any(|(h, &x)| h != r && x == old);
        let needed = self.last.get(&old).is_some_and(|&l| l == END || l >= i);
        if needed && !elsewhere && self.konst(old).is_none() {
            let t = self.alloc_temp(old)?;
            self.e.a.mov(Size::W, t, guest_reg(r));
        }
        if let Some(c) = self.konst(v) {
            self.e.a.mov_imm(Size::W, guest_reg(r), c as u64);
        } else {
            let src = self.get(v, SCRATCH);
            if src != guest_reg(r) {
                self.e.a.mov(Size::W, guest_reg(r), src);
            }
        }
        self.home[r] = v;
        Some(())
    }

    fn commit_outs(&mut self) -> Option<()> {
        let outs = self.blk().outs;
        let n = self.blk().insts.len();
        for (r, &v) in outs[..8].iter().enumerate() {
            self.commit(r, v, n)?;
        }
        Some(())
    }

    /// The Flags value right after `bin` in the block that takes its result
    /// with NZCV demanded and nothing in between that forbids setting them early.
    fn fusable_flags(&self, bin: Val, i: usize) -> Option<Val> {
        let Op::Bin(bop, ba, bb, _) = self.op(bin) else { return None };
        let insts = &self.blk().insts;
        for (j, &v) in insts.iter().enumerate().skip(i + 1) {
            match self.op(v) {
                Op::Flags { r, op, a, b, .. } if r == bin && (op != bop || a != ba || b != bb) => return None,
                Op::Flags { r, bits, op, .. } if r == bin => {
                    let stores_between = insts[i + 1..j].iter().any(|&w| matches!(self.op(w), Op::Store { .. }));
                    return (bits & NZCV_BITS != 0 && !(stores_between && matches!(op, Alu::Adc | Alu::Sbb))).then_some(v);
                }
                op if op.is_flags() => return None,
                Op::Cond(..) => return None,
                _ => {}
            }
        }
        None
    }

    fn inst(&mut self, v: Val, i: usize) -> Option<()> {
        if self.op(v).is_x87() {
            return self.x87(v);
        }
        match self.op(v) {
            Op::Const(_) | Op::Param(_) | Op::FsBase => {}
            Op::Bin(op, a, b, c) => self.bin(v, i, op, a, b, c)?,
            Op::Flags { op, a, b, r, shift, bits, .. } => self.flags(v, op, a, b, r, shift, bits),
            Op::IncDecFlags { dec, a, r, .. } => self.inc_dec_flags(v, dec, a, r),
            Op::ShiftFlags { op, a, n, r, .. } => self.shift_flags(v, op, a, n, r),
            Op::Cond(cc, _) => {
                if self.fused_cond != Some(v) {
                    let d = self.alloc(v)?;
                    self.cond_to_reg(cc, d);
                }
            }
            Op::Extract { v: src, lsb, width, signed } => {
                let s = self.get(src, SCRATCH);
                let d = self.alloc(v)?;
                if signed {
                    self.e.a.sbfx(Size::W, d, s, lsb as u32, width as u32);
                } else {
                    self.e.a.ubfx(Size::W, d, s, lsb as u32, width as u32);
                }
            }
            Op::Insert { dst, src, lsb, width } => {
                let mut s = self.get(src, SCRATCH2);
                let dreg = self.get(dst, SCRATCH);
                let d = self.alloc(v)?;
                if s == d && dreg != d {
                    self.e.a.mov(Size::W, SCRATCH2, s);
                    s = SCRATCH2;
                }
                self.e.a.mov(Size::W, d, dreg);
                self.e.a.bfi(Size::W, d, s, lsb as u32, width as u32);
            }
            Op::Load { w, addr } => {
                let (base, off) = self.address(addr);
                let d = self.alloc(v)?;
                self.e.a.ldst(true, aw(w), false, false, d, base, off);
            }
            Op::Store { w, addr, val } => {
                let s = self.get(val, SCRATCH2);
                let (base, off) = self.address(addr);
                self.e.a.ldst(false, aw(w), false, false, s, base, off);
            }
            _ => unreachable!("x87 operations are lowered by x87"),
        }
        Some(())
    }

    /// Loads an x87 memory operand into `dst` as a double.
    fn fload(&mut self, src: FSrc, addr: Val, dst: V) {
        let (base, off) = self.address(addr);
        let e = &mut self.e.a;
        match src {
            FSrc::F32 => {
                e.ldst(true, AW::W, false, false, Reg(15), base, off);
                e.fmov_sw(dst, Reg(15));
                e.fp1(false, 5, dst, dst);
            }
            FSrc::F64 => {
                e.ldst(true, AW::X, false, false, Reg(15), base, off);
                e.fmov_dx(dst, Reg(15));
            }
            FSrc::I32 => {
                e.ldst(true, AW::W, false, false, Reg(15), base, off);
                e.scvtf(true, Size::W, dst, Reg(15));
            }
            FSrc::I16 => {
                e.ldst(true, AW::H, true, false, Reg(15), base, off);
                e.scvtf(true, Size::W, dst, Reg(15));
            }
        }
    }

    /// Single precision (SW bit 16) rounds the significand to 24 bits and keeps the exponent.
    fn precision(&mut self, r: V) {
        let (done, wide) = (self.e.a.label(), self.e.a.label());
        let (bits, t) = (Reg(16), Reg(15));
        let a = &mut self.e.a;
        a.tbz(Reg(4), 16, done);
        a.fmov_xd(bits, r);
        // NZCV holds guest flags here, so the range check must not set them.
        a.ubfx(Size::X, t, bits, 52, 11);
        a.sub_imm(Size::W, t, t, 0x37e);
        a.lsr_imm(Size::W, SCRATCH, t, 8);
        a.cbnz(Size::W, SCRATCH, wide);
        a.sub_imm(Size::W, SCRATCH, t, 3);
        a.tbnz(SCRATCH, 31, wide);
        a.fp1(true, 4, r, r);
        a.fp1(false, 5, r, r);
        a.b(done);
        let (nearest, chop, mask) = (a.label(), a.label(), a.label());
        a.bind(wide);
        a.ldr(AW::W, t, STATE, state::FCW as i32);
        a.ubfx(Size::W, t, t, 10, 2);
        a.cbz(Size::W, t, nearest);
        a.sub_imm(Size::W, SCRATCH, t, 3);
        a.cbz(Size::W, SCRATCH, chop);
        // Down rounds negative magnitudes up, up rounds positive ones up.
        a.sub_imm(Size::W, t, t, 1);
        a.lsr_imm(Size::X, SCRATCH, bits, 63);
        a.eor(Size::W, SCRATCH, SCRATCH, t);
        a.cbz(Size::W, SCRATCH, chop);
        a.mov_imm(Size::X, t, 0x1fff_ffff);
        a.add(Size::X, bits, bits, t);
        a.b(mask);
        a.bind(nearest);
        a.ubfx(Size::X, t, bits, 29, 1);
        a.add(Size::X, bits, bits, t);
        a.mov_imm(Size::X, t, 0x0fff_ffff);
        a.add(Size::X, bits, bits, t);
        a.bind(chop);
        a.bind(mask);
        let ok = a.logic_imm(Logic::And, Size::X, bits, bits, !0x1fff_ffffu64);
        assert!(ok, "the significand mask is a valid logical immediate");
        a.fmov_dx(r, bits);
        a.bind(done);
    }

    fn x87(&mut self, v: Val) -> Option<()> {
        let s = |slot: u8| cv(slot as usize);
        match self.op(v) {
            Op::FLoad { slot, src, addr } => self.fload(src, addr, s(slot)),
            Op::FStore { slot, dst, addr } => {
                let src = s(slot);
                match dst {
                    FSrc::F32 => {
                        self.e.a.fp1(true, 4, FA, src);
                        self.e.a.fmov_ws(Reg(15), FA);
                    }
                    FSrc::F64 => self.e.a.fmov_xd(Reg(15), src),
                    _ => {
                        let ok = self.e.a.label();
                        // FRINTI rounds by FPCR, which x87_fpcr set from RC.
                        self.e.a.fp1(true, 15, FA, src);
                        self.e.a.fcvtzs(true, Size::X, Reg(15), FA);
                        if dst == FSrc::I32 {
                            self.e.a.sxtw(Reg(16), Reg(15));
                        } else {
                            self.e.a.sxth(Size::X, Reg(16), Reg(15));
                        }
                        self.e.a.sub(Size::X, Reg(16), Reg(16), Reg(15));
                        self.e.a.cbz(Size::X, Reg(16), ok);
                        self.e.a.mov_imm(Size::W, Reg(15), if dst == FSrc::I32 { 0x8000_0000 } else { 0x8000 });
                        self.e.a.bind(ok);
                    }
                }
                let w = match dst {
                    FSrc::F64 => AW::X,
                    FSrc::I16 => AW::H,
                    _ => AW::W,
                };
                let (base, off) = self.address(addr);
                self.e.a.ldst(false, w, false, false, Reg(15), base, off);
            }
            Op::FCopy { dst, src } => self.e.a.fp1(true, 0, s(dst), s(src)),
            Op::FConst { slot, one } => {
                self.e.a.mov_imm(Size::X, Reg(15), if one { 1.0f64.to_bits() } else { 0 });
                self.e.a.fmov_dx(s(slot), Reg(15));
            }
            Op::FArith { reg, dst, a, b } => {
                let y = match b {
                    FOperand::Slot(b) => s(b),
                    FOperand::Mem(src, addr) => {
                        self.fload(src, addr, FB);
                        FB
                    }
                };
                let x = s(a);
                let (x, y) = if reg == 5 || reg == 7 { (y, x) } else { (x, y) };
                let op = match reg {
                    0 => 2,
                    1 => 0,
                    4 | 5 => 3,
                    _ => 1,
                };
                self.e.a.fp2(true, op, s(dst), x, y);
                self.precision(s(dst));
            }
            Op::FUnary { op, slot } => {
                self.e.a.fp1(true, [2, 1, 3][op as usize], s(slot), s(slot));
                if op == 2 {
                    self.precision(s(slot));
                }
            }
            Op::FXch { a, b } => {
                self.e.a.fp1(true, 0, FA, s(a));
                self.e.a.fp1(true, 0, s(a), s(b));
                self.e.a.fp1(true, 0, s(b), FA);
            }
            Op::FCom { a, b } => {
                let y = match b {
                    FOperand::Slot(b) => s(b),
                    FOperand::Mem(src, addr) => {
                        self.fload(src, addr, FB);
                        FB
                    }
                };
                let x = s(a);
                let sw = Reg(4);
                let e = &mut self.e.a;
                e.mov_imm(Size::W, SCRATCH, (1 << 8 | 1 << 9 | 1 << 10 | 1 << 14) as u64);
                e.bic(Size::W, sw, sw, SCRATCH);
                e.fcm(a64::Fcm::Eq, true, FA, x, y);
                e.fmov_xd(SCRATCH, FA);
                let ok = e.logic_imm(Logic::And, Size::W, SCRATCH, SCRATCH, 1);
                assert!(ok, "and with 1 must encode");
                e.logic_shift(Logic::Orr, false, Size::W, sw, sw, SCRATCH, a64::Shift::Lsl, 14);
                e.fcm(a64::Fcm::Gt, true, FA, y, x);
                e.fmov_xd(SCRATCH, FA);
                let ok = e.logic_imm(Logic::And, Size::W, SCRATCH, SCRATCH, 1);
                assert!(ok, "and with 1 must encode");
                e.logic_shift(Logic::Orr, false, Size::W, sw, sw, SCRATCH, a64::Shift::Lsl, 8);
            }
            Op::FComi { a, b } => {
                let e = &mut self.e.a;
                e.fcmp(true, false, s(a), s(b));
                e.axflag();
                e.movz(Size::W, PF_RESULT, 1, 0);
                e.movz(Size::W, AF_AUX, 0, 0);
            }
            Op::FSw => {
                let d = self.alloc(v)?;
                self.e.a.mov(Size::W, d, Reg(4));
            }
            Op::FTop { d, set, clear } => {
                let e = &mut self.e.a;
                e.add_imm(Size::W, SCRATCH, Reg(2), d as u32);
                let ok = e.logic_imm(Logic::And, Size::W, SCRATCH, SCRATCH, 7);
                assert!(ok, "and with 7 must encode");
                e.bfi(Size::W, Reg(4), SCRATCH, 11, 3);
                if set != 0 {
                    let ok = e.logic_imm(Logic::Orr, Size::W, Reg(3), Reg(3), set as u64);
                    assert!(ok, "a single tag bit must encode");
                }
                if clear != 0 {
                    let ok = e.logic_imm(Logic::And, Size::W, Reg(3), Reg(3), !(clear as u32) as u64);
                    assert!(ok, "all but one tag bit must encode");
                }
            }
            _ => unreachable!("not an x87 operation"),
        }
        Some(())
    }

    /// Base register and offset for an access to `addr`, folding a small
    /// constant added to a register.
    fn address(&mut self, addr: Val) -> (Reg, i32) {
        if let Some(&(x, d)) = self.folded.get(&addr) {
            return (self.get(x, SCRATCH), d);
        }
        if let Some(&lo) = self.split.get(&addr) {
            return (self.get(addr, SCRATCH), lo);
        }
        (self.get(addr, SCRATCH), 0)
    }

    fn bin(&mut self, v: Val, i: usize, op: Alu, a: Val, b: Val, c: Option<Val>) -> Option<()> {
        if self.folded.contains_key(&v)
            || self.shifted.contains_key(&v)
            || (!self.last.contains_key(&v) && self.fusable_flags(v, i).is_none() && c.is_none())
        {
            return Some(());
        }
        if let Some(&lo) = self.split.get(&v) {
            let x = self.get(a, SCRATCH);
            let d = self.alloc(v)?;
            let k = self.konst(b).unwrap();
            self.e.a.add_imm(Size::W, d, x, k & !0xfff);
            debug_assert_eq!(lo as u32, k & 0xfff);
            return Some(());
        }
        let fused = self.fusable_flags(v, i);
        if op == Alu::Add && fused.is_none() {
            let sh = [(a, b), (b, a)].into_iter().find_map(|(o, s)| self.shifted.get(&s).map(|&(z, n)| (o, z, n)));
            if let Some((o, z, n)) = sh {
                let x = self.get(o, SCRATCH);
                let zr = self.get(z, SCRATCH2);
                let d = self.alloc(v)?;
                self.e.a.add_shift(Size::W, d, x, zr, Shift::Lsl, n);
                return Some(());
            }
        }
        let flags = fused.is_some();
        let cf = fused.is_some_and(|fl| matches!(self.op(fl), Op::Flags { bits, .. } if bits & CF != 0));
        if flags {
            self.flags_done.push(v);
        }
        let imm = self.konst(b);
        if let (Alu::Add | Alu::Sub, Some(k)) = (op, imm)
            && !flags
            && k > 0x8000_0000
            && k.wrapping_neg() < 4096
        {
            let x = self.get(a, SCRATCH);
            let d = self.alloc(v)?;
            if op == Alu::Add {
                self.e.a.sub_imm(Size::W, d, x, k.wrapping_neg())
            } else {
                self.e.a.add_imm(Size::W, d, x, k.wrapping_neg())
            }
            return Some(());
        }
        if let (Alu::Add | Alu::Sub, Some(k)) = (op, imm)
            && !flags
        {
            let (sub, k) = if k > 0x8000_0000 { (op == Alu::Add, k.wrapping_neg()) } else { (op == Alu::Sub, k) };
            if (4096..1 << 24).contains(&k) && k & 0xfff != 0 {
                let x = self.get(a, SCRATCH);
                let d = self.alloc(v)?;
                let e = &mut self.e.a;
                if sub {
                    e.sub_imm(Size::W, d, x, k & !0xfff);
                    e.sub_imm(Size::W, d, d, k & 0xfff);
                } else {
                    e.add_imm(Size::W, d, x, k & !0xfff);
                    e.add_imm(Size::W, d, d, k & 0xfff);
                }
                return Some(());
            }
        }
        let x = self.get(a, SCRATCH);
        let imm_ok = match op {
            Alu::Add | Alu::Sub => imm.is_some_and(|k| k < 4096 || (k & 0xfff == 0 && k >> 12 < 4096)),
            Alu::And | Alu::Or | Alu::Xor => imm.is_some_and(|k| a64::encode_bitmask(k as u64, Size::W).is_some()),
            Alu::Shl | Alu::Shr | Alu::Sar => imm.is_some(),
            _ => false,
        };
        let y = if imm_ok { SCRATCH2 } else { self.get(b, SCRATCH2) };
        let d = self.alloc(v)?;
        let e = &mut self.e.a;
        match op {
            Alu::Add | Alu::Sub if imm.is_some_and(|k| k < 4096 || (k & 0xfff == 0 && k >> 12 < 4096)) => {
                let k = imm.unwrap();
                match (op, flags) {
                    (Alu::Add, true) => {
                        e.adds_imm(Size::W, d, x, k);
                        if cf {
                            e.cfinv();
                        }
                    }
                    (Alu::Add, false) => e.add_imm(Size::W, d, x, k),
                    (_, true) => e.subs_imm(Size::W, d, x, k),
                    _ => e.sub_imm(Size::W, d, x, k),
                }
            }
            Alu::And | Alu::Or | Alu::Xor if imm.is_some() && a64::encode_bitmask(imm.unwrap() as u64, Size::W).is_some() => {
                let kind = match op {
                    Alu::And => Logic::And,
                    Alu::Or => Logic::Orr,
                    _ => Logic::Eor,
                };
                let ok = e.logic_imm(kind, Size::W, d, x, imm.unwrap() as u64);
                assert!(ok, "an encodable logical immediate was refused");
                if flags {
                    e.tst(Size::W, d, d);
                    if cf {
                        e.cfinv();
                    }
                }
            }
            Alu::Shl | Alu::Shr | Alu::Sar if imm.is_some() => {
                let k = imm.unwrap() & 31;
                match op {
                    Alu::Shl => e.lsl_imm(Size::W, d, x, k),
                    Alu::Shr => e.lsr_imm(Size::W, d, x, k),
                    _ => e.asr_imm(Size::W, d, x, k),
                }
            }
            _ => {
                let e = &mut self.e.a;
                match op {
                    Alu::Add if flags => {
                        e.adds(Size::W, d, x, y);
                        if cf {
                            e.cfinv();
                        }
                    }
                    Alu::Add => e.add(Size::W, d, x, y),
                    Alu::Sub if flags => e.subs(Size::W, d, x, y),
                    Alu::Sub => e.sub(Size::W, d, x, y),
                    Alu::And | Alu::Or | Alu::Xor => {
                        match op {
                            Alu::And => e.and(Size::W, d, x, y),
                            Alu::Or => e.orr(Size::W, d, x, y),
                            _ => e.eor(Size::W, d, x, y),
                        }
                        if flags {
                            e.tst(Size::W, d, d);
                            if cf {
                                e.cfinv();
                            }
                        }
                    }
                    Alu::Adc => {
                        e.cfinv();
                        if flags {
                            e.adcs(Size::W, d, x, y)
                        } else {
                            e.adc(Size::W, d, x, y)
                        }
                        e.cfinv();
                    }
                    Alu::Sbb => {
                        if flags {
                            e.sbcs(Size::W, d, x, y)
                        } else {
                            e.sbc(Size::W, d, x, y)
                        }
                    }
                    Alu::Shl => e.lslv(Size::W, d, x, y),
                    Alu::Shr => e.lsrv(Size::W, d, x, y),
                    Alu::Sar => e.asrv(Size::W, d, x, y),
                    Alu::Mul => e.mul(Size::W, d, x, y),
                    Alu::SMulHi | Alu::UMulHi => {
                        if op == Alu::SMulHi {
                            e.smull(d, x, y)
                        } else {
                            e.umull(d, x, y)
                        }
                        e.lsr_imm(Size::X, d, d, 32);
                    }
                }
            }
        }
        Some(())
    }

    #[allow(clippy::too_many_arguments)]
    fn flags(&mut self, _v: Val, op: Alu, a: Val, b: Val, r: Val, shift: u8, bits: u8) {
        if bits == 0 {
            return;
        }
        if bits & NZCV_BITS != 0 && !self.flags_done.contains(&r) {
            // Set NZCV again from the operands, after a store that had to come first.
            let x = self.get(a, SCRATCH);
            let y = self.get(b, SCRATCH2);
            let e = &mut self.e.a;
            let cf = bits & CF != 0;
            match op {
                Alu::Add => {
                    e.adds(Size::W, Reg(31), x, y);
                    if cf {
                        e.cfinv();
                    }
                }
                Alu::Sub => e.subs(Size::W, Reg(31), x, y),
                Alu::Adc => {
                    e.cfinv();
                    e.adcs(Size::W, Reg(31), x, y);
                    e.cfinv();
                }
                Alu::Sbb => e.sbcs(Size::W, Reg(31), x, y),
                Alu::SMulHi | Alu::UMulHi => {
                    // CF and OF: the product needs its high half. NZ from the low half.
                    if op == Alu::SMulHi {
                        e.smull(SCRATCH, x, y);
                        e.addsub_ext(Size::X, true, true, Reg(31), SCRATCH, SCRATCH, a64::Extend::Sxtw, 0);
                    } else {
                        e.umull(SCRATCH, x, y);
                        e.lsr_imm(Size::X, SCRATCH, SCRATCH, 32);
                        e.cmp_imm(Size::X, SCRATCH, 0);
                    }
                    e.cset(Size::W, SCRATCH2, Cond::Ne);
                    let rr = self.get(r, SCRATCH);
                    let e = &mut self.e.a;
                    e.tst(Size::W, rr, rr);
                    e.movz(Size::W, SCRATCH, 2, 0);
                    e.sub(Size::W, SCRATCH, SCRATCH, SCRATCH2);
                    e.rmif(SCRATCH, 0, 0b0011);
                }
                _ => {
                    let rr = self.get(r, SCRATCH);
                    let e = &mut self.e.a;
                    e.tst(Size::W, rr, rr);
                    if cf {
                        e.cfinv();
                    }
                }
            }
        }
        if bits & PF != 0 {
            let rr = self.get(r, SCRATCH);
            if shift > 0 {
                self.e.a.lsr_imm(Size::W, PF_RESULT, rr, shift as u32);
            } else {
                self.e.a.mov(Size::W, PF_RESULT, rr);
            }
        }
        if bits & AF != 0 {
            if op.logic() || op.mul() {
                self.e.a.mov(Size::W, AF_AUX, Reg(31));
            } else {
                let x = self.get(a, SCRATCH);
                let y = self.get(b, SCRATCH2);
                self.e.a.eor(Size::W, AF_AUX, x, y);
                let rr = self.get(r, SCRATCH);
                self.e.a.eor(Size::W, AF_AUX, AF_AUX, rr);
                if shift > 0 {
                    self.e.a.lsr_imm(Size::W, AF_AUX, AF_AUX, shift as u32);
                }
            }
        }
    }

    fn inc_dec_flags(&mut self, v: Val, dec: bool, a: Val, r: Val) {
        let bits = self.demanded(v);
        if bits == 0 {
            return;
        }
        if bits & NZCV_BITS != 0 {
            let x = self.get(a, SCRATCH);
            let e = &mut self.e.a;
            e.cset(Size::W, SCRATCH2, Cond::Hs);
            if dec {
                e.subs_imm(Size::W, Reg(31), x, 1)
            } else {
                e.adds_imm(Size::W, Reg(31), x, 1)
            }
            e.rmif(SCRATCH2, 63, 0b0010);
        }
        if bits & PF != 0 {
            let rr = self.get(r, SCRATCH);
            self.e.a.mov(Size::W, PF_RESULT, rr);
        }
        if bits & AF != 0 {
            let x = self.get(a, SCRATCH);
            let rr = self.get(r, SCRATCH2);
            self.e.a.eor(Size::W, AF_AUX, x, rr);
            let ok = self.e.a.logic_imm(Logic::Eor, Size::W, AF_AUX, AF_AUX, 1);
            assert!(ok, "eor with 1 must encode");
        }
    }

    /// CF is the last bit shifted out; OF is SHL's CF ^ SF, SHR's old sign, SAR's 0.
    fn shift_flags(&mut self, v: Val, op: Alu, a: Val, n: u8, r: Val) {
        let bits = self.demanded(v);
        if bits & NZCV_BITS != 0 {
            let n = n as u32;
            let rr = self.get(r, SCRATCH);
            self.e.a.tst(Size::W, rr, rr);
            match op {
                Alu::Shl => {
                    self.e.a.lsr_imm(Size::W, SCRATCH, rr, 31);
                    let x = self.get(a, SCRATCH2);
                    let e = &mut self.e.a;
                    e.ubfx(Size::W, SCRATCH2, x, 32 - n, 1);
                    e.eor(Size::W, SCRATCH, SCRATCH, SCRATCH2);
                }
                Alu::Shr => {
                    let x = self.get(a, SCRATCH);
                    let e = &mut self.e.a;
                    e.ubfx(Size::W, SCRATCH2, x, n - 1, 1);
                    e.lsr_imm(Size::W, SCRATCH, x, 31);
                }
                _ => {
                    let x = self.get(a, SCRATCH);
                    let e = &mut self.e.a;
                    e.ubfx(Size::W, SCRATCH2, x, n - 1, 1);
                    e.mov(Size::W, SCRATCH, Reg(31));
                }
            }
            let e = &mut self.e.a;
            let ok = e.logic_imm(Logic::Eor, Size::W, SCRATCH2, SCRATCH2, 1);
            assert!(ok, "eor with 1 must encode");
            e.logic_shift(Logic::Orr, false, Size::W, SCRATCH, SCRATCH, SCRATCH2, Shift::Lsl, 1);
            e.rmif(SCRATCH, 0, 0b0011);
        }
        if bits & PF != 0 {
            let rr = self.get(r, SCRATCH);
            self.e.a.mov(Size::W, PF_RESULT, rr);
        }
    }

    /// Flags of INC/DEC values carry no `bits`; anything reading them counts.
    fn demanded(&self, v: Val) -> u8 {
        let mut bits = 0;
        for blk in &self.f.blocks {
            for &w in &blk.insts {
                match self.op(w) {
                    Op::Cond(cc, fl) if fl == v => bits |= cond_reads(cc),
                    Op::Bin(_, _, _, Some(c)) if c == v => bits |= CF,
                    Op::Flags { c: Some(c), bits: b, .. } if c == v && b != 0 => bits |= CF,
                    Op::IncDecFlags { old, .. } if old == v => bits |= CF,
                    Op::ShiftFlags { old, .. } if old == v => bits |= AF,
                    _ => {}
                }
            }
            if blk.outs[FLAGS] == v {
                bits |= super::opt::ALL;
            }
        }
        bits
    }

    /// Sets `d` to 1 when x86 condition `cc` holds for the flags in tier 1's form.
    fn cond_to_reg(&mut self, cc: u8, d: Reg) {
        match x86_cond(cc as u16) {
            Some(c) => self.e.a.cset(Size::W, d, c),
            None => {
                self.e.parity_odd(d);
                self.e.a.and_imm1(d);
                if cc & 1 == 0 {
                    let ok = self.e.a.logic_imm(Logic::Eor, Size::W, d, d, 1);
                    assert!(ok, "eor with 1 must encode");
                }
            }
        }
    }

    /// Whether an edge to `t` must look for a pending interrupt first.
    fn backward(&self, t: Blk) -> bool {
        self.f.blocks[t as usize].eip <= self.blk().eip
    }

    /// Goes to block `t` from the end of this block.
    fn jump(&mut self, t: Blk) {
        if self.backward(t) {
            let slow = self.e.a.label();
            self.e.a.ldr(AW::W, Reg(16), STATE, state::PENDING as i32);
            self.e.a.cbnz(Size::W, Reg(16), slow);
            let eip = self.f.blocks[t as usize].eip;
            self.e.defer(move |e| {
                e.a.bind(slow);
                e.goto_dispatch(eip);
            });
        }
        if Some(self.labels[t as usize]) != self.next {
            self.e.a.b(self.labels[t as usize]);
        }
    }

    /// Branches to block `t` when `cond` (x86 condition `cc`, inverted with `flip`) holds.
    fn branch_to(&mut self, cond: Val, cc: u8, flip: bool, t: Blk) {
        let target = if self.backward(t) {
            let stub = self.e.a.label();
            let (label, eip) = (self.labels[t as usize], self.f.blocks[t as usize].eip);
            self.e.defer(move |e| {
                let slow = e.a.label();
                e.a.bind(stub);
                e.a.ldr(AW::W, Reg(16), STATE, state::PENDING as i32);
                e.a.cbnz(Size::W, Reg(16), slow);
                e.a.b(label);
                e.a.bind(slow);
                e.goto_dispatch(eip);
            });
            stub
        } else {
            self.labels[t as usize]
        };
        self.cond_branch(cond, cc, flip, target);
    }

    fn cond_branch(&mut self, cond: Val, cc: u8, flip: bool, target: Label) {
        if self.fused_cond == Some(cond) {
            self.e.a.b_cond(x86_cond((cc ^ flip as u8) as u16).unwrap(), target);
        } else {
            let c = self.get(cond, SCRATCH);
            if flip { self.e.a.cbz(Size::W, c, target) } else { self.e.a.cbnz(Size::W, c, target) }
        }
    }

    fn term(&mut self) -> Option<()> {
        self.commit_outs()?;
        match self.blk().term.clone() {
            Term::Exit(eip) => self.e.goto(eip),
            Term::Jump(t) => self.jump(t),
            Term::Branch { cond, t, f } => {
                let cc = self.cond_cc(cond);
                // A loop edge is likely taken: check for interrupts inline
                // and go round with one taken branch.
                if self.backward(t) && !self.backward(f) {
                    self.cond_branch(cond, cc, true, self.labels[f as usize]);
                    self.jump(t);
                } else if self.backward(f) && !self.backward(t) {
                    self.cond_branch(cond, cc, false, self.labels[t as usize]);
                    self.jump(f);
                } else if Some(self.labels[t as usize]) == self.next && !self.backward(t) {
                    self.branch_to(cond, cc, true, f);
                    self.jump(t);
                } else {
                    self.branch_to(cond, cc, false, t);
                    self.jump(f);
                }
            }
        }
        Some(())
    }
}

fn aw(w: Width) -> AW {
    match w {
        Width::B => AW::B,
        Width::H => AW::H,
        Width::W => AW::W,
    }
}

trait AndImm1 {
    fn and_imm1(&mut self, d: Reg);
}

impl AndImm1 for a64::Asm {
    fn and_imm1(&mut self, d: Reg) {
        let ok = self.logic_imm(Logic::And, Size::W, d, d, 1);
        assert!(ok, "and with 1 must encode");
    }
}
