//! Passes over a region's IR.

use super::ir::*;

pub const CF: u8 = 1;
pub const PF: u8 = 2;
pub const AF: u8 = 4;
pub const ZF: u8 = 8;
pub const SF: u8 = 16;
pub const OF: u8 = 32;
pub const ALL: u8 = 63;

/// Flags x86 condition `cc` reads.
pub fn cond_reads(cc: u8) -> u8 {
    match cc >> 1 {
        0 => OF,
        1 => CF,
        2 => ZF,
        3 => CF | ZF,
        4 => SF,
        5 => PF,
        6 => SF | OF,
        _ => ZF | SF | OF,
    }
}

pub fn run(f: &mut Func) {
    // Forwarding partial registers can leave constants to fold.
    for _ in 0..2 {
        fold(f);
        simplify(f);
    }
    demand_flags(f);
    unshift_flags(f);
    dce(f);
    signed_loads(f);
}

/// An upper bound on the low bits that can be set in `v`.
fn zbits(f: &Func, v: Val, depth: u8) -> u8 {
    if depth == 0 {
        return 32;
    }
    let of = |v| zbits(f, v, depth - 1);
    match f.op(v) {
        Op::Const(c) => 32 - c.leading_zeros() as u8,
        Op::Extract { width, signed: false, .. } => width,
        Op::Load { w: Width::B, signed: false, .. } => 8,
        Op::Load { w: Width::H, signed: false, .. } => 16,
        Op::Cond(..) => 1,
        Op::Bin(Alu::And, a, b, None) => of(a).min(of(b)),
        Op::Bin(Alu::Or | Alu::Xor, a, b, None) => of(a).max(of(b)),
        _ => 32,
    }
}

/// A value with the same low `width` bits as `v` that needs less work.
fn low_bits(f: &Func, mut v: Val, width: u8) -> Val {
    loop {
        v = match f.op(v) {
            Op::Extract { v: x, lsb: 0, width: w, .. } if w >= width => x,
            Op::Insert { src, lsb: 0, width: w, .. } if w >= width => src,
            Op::Insert { dst, lsb, .. } if lsb >= width => dst,
            _ => return v,
        }
    }
}

/// `op` reading past the partial register writes and extensions that do not
/// change its result.
fn forward(f: &Func, mut op: Op) -> Op {
    match &mut op {
        Op::Store { w: Width::B, val, .. } => *val = low_bits(f, *val, 8),
        Op::Store { w: Width::H, val, .. } => *val = low_bits(f, *val, 16),
        Op::Insert { dst, src, lsb, width } => {
            *src = low_bits(f, *src, *width);
            while let Op::Insert { dst: inner, lsb: l, width: w, .. } = f.op(*dst)
                && l >= *lsb
                && l + w <= *lsb + *width
            {
                *dst = inner;
            }
        }
        Op::Extract { v, lsb, width, .. } => loop {
            match f.op(*v) {
                Op::Insert { src, lsb: l, width: w, .. } if *lsb >= l && *lsb + *width <= l + w => {
                    *v = src;
                    *lsb -= l;
                }
                Op::Insert { dst, lsb: l, width: w, .. } if *lsb >= l + w || *lsb + *width <= l => *v = dst,
                Op::Extract { v: x, lsb: l, width: w, .. } if *lsb + *width <= w => {
                    *v = x;
                    *lsb += l;
                }
                _ => break,
            }
        },
        _ => {}
    }
    op
}

/// Computes 8- and 16-bit flags from the operands as they are where the flags
/// read come out the same as from operands shifted to the top.
fn unshift_flags(f: &mut Func) {
    for i in 0..f.insts.len() {
        let Op::Flags { op, a, b, c, r, shift, bits } = f.insts[i].op else { continue };
        if shift == 0 {
            continue;
        }
        let fits = |v| zbits(f, v, 4) <= 32 - shift;
        let same = match op {
            Alu::Sub => bits & (SF | OF) == 0 && fits(a) && fits(b),
            _ if op.logic() => bits & SF == 0 && fits(r),
            _ => false,
        };
        if same {
            f.insts[i].op = Op::Flags { op, a, b, c, r, shift: 0, bits };
        }
    }
}

/// Turns a narrow load only a sign extension uses into a signed load.
fn signed_loads(f: &mut Func) {
    let mut uses = vec![0u32; f.insts.len()];
    for b in &f.blocks {
        for &v in &b.insts {
            f.op(v).args().iter().for_each(|&a| uses[a as usize] += 1);
            f.snaps.get(&v).into_iter().flatten().for_each(|&a| uses[a as usize] += 1);
        }
        b.outs.iter().for_each(|&a| uses[a as usize] += 1);
    }
    let mut repl: Vec<Val> = (0..f.insts.len() as Val).collect();
    for b in 0..f.blocks.len() {
        for i in 0..f.blocks[b].insts.len() {
            let v = f.blocks[b].insts[i];
            if let Op::Extract { v: l, lsb: 0, width, signed: true } = f.op(v)
                && let Op::Load { w, signed: false, addr } = f.op(l)
                && matches!((w, width), (Width::B, 8) | (Width::H, 16))
                && uses[l as usize] == 1
            {
                f.insts[l as usize].op = Op::Load { w, signed: true, addr };
                repl[v as usize] = l;
            }
        }
    }
    replace(f, &repl);
}

/// The value `v` was replaced by, following chains.
fn find(repl: &[Val], mut v: Val) -> Val {
    while repl[v as usize] != v {
        v = repl[v as usize];
    }
    v
}

/// Uses `repl[v]` for every `v`, dropping the values replaced.
fn replace(f: &mut Func, repl: &[Val]) {
    for b in 0..f.blocks.len() {
        f.blocks[b].insts.retain(|&v| repl[v as usize] == v);
        for i in 0..f.blocks[b].insts.len() {
            let v = f.blocks[b].insts[i];
            f.insts[v as usize].op.map_args(|a| find(repl, a));
        }
        f.blocks[b].outs.iter_mut().for_each(|o| *o = find(repl, *o));
        if let Term::Branch { cond, .. } = &mut f.blocks[b].term {
            *cond = find(repl, *cond);
        }
    }
    f.snaps.values_mut().flatten().for_each(|s| *s = find(repl, *s));
}

/// Replaces values by equal earlier ones: identities (`x & x`, `x + 0`) and
/// repeated pure operations within a block.
fn simplify(f: &mut Func) {
    let n = f.insts.len();
    let mut repl: Vec<Val> = (0..n as Val).collect();
    for b in 0..f.blocks.len() {
        let mut seen: std::collections::HashMap<Op, Val> = std::collections::HashMap::new();
        for i in 0..f.blocks[b].insts.len() {
            let v = f.blocks[b].insts[i];
            let mut op = f.insts[v as usize].op;
            op.map_args(|a| find(&repl, a));
            op = forward(f, op);
            let konst = |x: Val| match f.insts[x as usize].op {
                Op::Const(c) => Some(c),
                _ => None,
            };
            let same = match op {
                Op::Bin(Alu::And | Alu::Or, x, y, None) if x == y => Some(x),
                Op::Bin(Alu::Add | Alu::Sub | Alu::Or | Alu::Xor | Alu::Shl | Alu::Shr | Alu::Sar | Alu::Ror, x, y, None) if konst(y) == Some(0) => Some(x),
                Op::Bin(Alu::Add | Alu::Or | Alu::Xor, x, y, None) if konst(x) == Some(0) => Some(y),
                Op::Bin(Alu::And, x, y, None) if konst(y) == Some(u32::MAX) => Some(x),
                Op::Extract { v: x, lsb: 0, width, signed } if zbits(f, x, 4) <= width - signed as u8 => Some(x),
                _ => None,
            };
            if let Op::Bin(Alu::Xor | Alu::Sub, x, y, None) = op
                && x == y
            {
                op = Op::Const(0);
            }
            f.insts[v as usize].op = op;
            if let Some(x) = same {
                repl[v as usize] = x;
                continue;
            }
            if op.pure() {
                match seen.get(&op) {
                    Some(&w) => repl[v as usize] = w,
                    None => {
                        seen.insert(op, v);
                    }
                }
            }
        }
    }
    replace(f, &repl);
}

/// Folds operations on constants and drops identities.
fn fold(f: &mut Func) {
    let konst = |f: &Func, v: Val| match f.op(v) {
        Op::Const(c) => Some(c),
        _ => None,
    };
    for b in 0..f.blocks.len() {
        for i in 0..f.blocks[b].insts.len() {
            let v = f.blocks[b].insts[i];
            let new = match f.op(v) {
                Op::Bin(op, a, bb, None) => match (konst(f, a), konst(f, bb)) {
                    (Some(x), Some(y)) => eval(op, x, y).map(Op::Const),
                    _ => None,
                },
                Op::Extract { v: src, lsb, width, signed } => konst(f, src).map(|x| {
                    let field = (x >> lsb) & mask(width);
                    Op::Const(if signed { sign_extend(field, width) } else { field })
                }),
                Op::Insert { dst, src, lsb, width } => match (konst(f, dst), konst(f, src)) {
                    (Some(d), Some(s)) => {
                        let m = mask(width) << lsb;
                        Some(Op::Const((d & !m) | ((s << lsb) & m)))
                    }
                    _ => None,
                },
                _ => None,
            };
            if let Some(op) = new {
                f.insts[v as usize].op = op;
            }
        }
    }
}

fn mask(width: u8) -> u32 {
    if width >= 32 { u32::MAX } else { (1 << width) - 1 }
}

fn sign_extend(v: u32, width: u8) -> u32 {
    let sh = 32 - width as u32;
    (((v << sh) as i32) >> sh) as u32
}

pub fn eval(op: Alu, x: u32, y: u32) -> Option<u32> {
    Some(match op {
        Alu::Add => x.wrapping_add(y),
        Alu::Sub => x.wrapping_sub(y),
        Alu::And => x & y,
        Alu::Or => x | y,
        Alu::Xor => x ^ y,
        Alu::Shl => x << (y & 31),
        Alu::Shr => x >> (y & 31),
        Alu::Sar => ((x as i32) >> (y & 31)) as u32,
        Alu::Ror => x.rotate_right(y & 31),
        Alu::Mul => x.wrapping_mul(y),
        Alu::SMulHi => ((x as i32 as i64 * y as i32 as i64) >> 32) as u32,
        Alu::UMulHi => ((x as u64 * y as u64) >> 32) as u32,
        Alu::Adc | Alu::Sbb => return None,
    })
}

/// Narrows every flags value to the bits something reads: conditions, the
/// carry ADC, SBB and INC/DEC pass on, successors, and exits (all of them).
fn demand_flags(f: &mut Func) {
    let n = f.insts.len();
    let mut want = vec![0u8; n];
    let mut changed = true;
    while changed {
        changed = false;
        for b in (0..f.blocks.len()).rev() {
            let blk = &f.blocks[b];
            let out = blk.outs[FLAGS] as usize;
            let mut need = match blk.term {
                Term::Exit(_) => blk.exit_flags,
                _ => 0,
            };
            for s in f.succs(b as Blk) {
                need |= want[f.blocks[s as usize].params[FLAGS] as usize];
            }
            if want[out] | need != want[out] {
                want[out] |= need;
                changed = true;
            }
            for &v in blk.insts.iter().rev() {
                let add: Vec<(Val, u8)> = match f.op(v) {
                    Op::Cond(cc, fl) | Op::Select { cc, flags: fl, .. } => vec![(fl, cond_reads(cc))],
                    Op::ShiftVarFlags { old, .. } => vec![(old, want[v as usize])],
                    Op::RotateFlags { old, .. } => vec![(old, want[v as usize] & !(CF | OF))],
                    Op::Bin(_, _, _, Some(c)) => vec![(c, CF)],
                    Op::Flags { c: Some(c), .. } if want[v as usize] != 0 => vec![(c, CF)],
                    Op::IncDecFlags { old, .. } if want[v as usize] & CF != 0 => vec![(old, CF)],
                    Op::ShiftFlags { old, .. } if want[v as usize] & AF != 0 => vec![(old, AF)],
                    _ => vec![],
                };
                for (src, bits) in add {
                    if want[src as usize] | bits != want[src as usize] {
                        want[src as usize] |= bits;
                        changed = true;
                    }
                }
            }
        }
        for b in 0..f.blocks.len() {
            let p = f.blocks[b].params[FLAGS] as usize;
            let w = want[p];
            for pred in 0..f.blocks.len() {
                if f.succs(pred as Blk).contains(&(b as Blk)) {
                    let out = f.blocks[pred].outs[FLAGS] as usize;
                    if want[out] | w != want[out] {
                        want[out] |= w;
                        changed = true;
                    }
                }
            }
        }
    }
    for (v, inst) in f.insts.iter_mut().enumerate() {
        if let Op::Flags { bits, .. }
        | Op::IncDecFlags { bits, .. }
        | Op::ShiftFlags { bits, .. }
        | Op::ShiftVarFlags { bits, .. }
        | Op::RotateFlags { bits, .. } = &mut inst.op
        {
            *bits = want[v];
        }
    }
}

/// Removes values nothing uses, keeping memory accesses.
fn dce(f: &mut Func) {
    let n = f.insts.len();
    let mut live = vec![false; n];
    let mut stack: Vec<Val> = Vec::new();
    for b in &f.blocks {
        stack.extend(b.outs);
        if let Term::Branch { cond, .. } = b.term {
            stack.push(cond);
        }
        for &v in &b.insts {
            if f.op(v).has_effect() {
                stack.push(v);
            }
        }
        for (_, snap) in f.snaps.iter().filter(|(v, _)| b.insts.contains(v)) {
            stack.extend(snap[..FLAGS].iter().copied());
        }
    }
    while let Some(v) = stack.pop() {
        if std::mem::replace(&mut live[v as usize], true) {
            continue;
        }
        stack.extend(f.insts[v as usize].op.used_args());
    }
    for b in &mut f.blocks {
        b.insts.retain(|&v| live[v as usize]);
    }
}
