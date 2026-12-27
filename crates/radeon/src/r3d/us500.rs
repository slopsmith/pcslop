//! The R500's fragment shader unit: one stream of ALU, texture and flow
//! control instructions over 128 temporaries and 256 constants, interpreted
//! on 2x2 pixel quads. The semantics follow chapter 8 of AMD's R5xx
//! Acceleration guide and the field layout Mesa's r300_reg.h and
//! r500_fragprog_emit.c (MIT license; Ben Skeggs, Jerome Glisse, Corbin
//! Simpson and others).

use super::V4;
use super::us::{Lanes, Output, Quad, TEMPS, omod, presub};

pub(crate) const CODE_SLOTS: usize = 512;
pub(crate) const CONSTS: usize = 256;
/// The deepest nesting of loops and of calls in full flow control mode.
pub(crate) const STACK: usize = 4;
/// Instructions one quad may run before a program counts as hung.
const MAX_STEPS: usize = 1 << 16;

/// Where an ALU operand comes from; `true` adds aL to the address.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Source {
    Temp(u8, bool),
    Const(u8, bool),
    Inline(f32),
}

impl Source {
    fn new(a: u32) -> Self {
        let (n, rel) = (a as u8, a & (1 << 9) != 0);
        if a & (1 << 8) != 0 {
            Source::Const(n, rel)
        } else if a & (1 << 7) != 0 {
            Source::Inline(inline(a & 0x7f))
        } else {
            Source::Temp(n, rel)
        }
    }
}

/// An inline constant: four bits of exponent, biased by 7, and three of
/// mantissa. Zero stands for 2^-10.
fn inline(v: u32) -> f32 {
    let (e, m) = ((v >> 3) as i32, (v & 7) as f32);
    match (e, v & 7) {
        (0, 0) => (2f32).powi(-10),
        (0, _) => m * (2f32).powi(-9),
        _ => (1.0 + m / 8.0) * (2f32).powi(e - 7),
    }
}

/// An ALU input: which of src0-2 or the presubtract result (3) it reads,
/// what each component takes from it (0-3 a component, 4 zero, 5 one half,
/// 6 one), and the modifier (1 negates, 2 takes the absolute value).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Arg {
    pub sel: u8,
    pub swizzle: [u8; 3],
    pub modifier: u8,
}

impl Arg {
    fn rgb(v: u32) -> Self {
        Arg { sel: (v & 3) as u8, swizzle: [2, 5, 8].map(|s| ((v >> s) & 7) as u8), modifier: ((v >> 11) & 3) as u8 }
    }

    fn alpha(v: u32) -> Self {
        Arg { sel: (v & 3) as u8, swizzle: [((v >> 2) & 7) as u8; 3], modifier: ((v >> 5) & 3) as u8 }
    }
}

/// A predicate select: 0 none, 1 each channel's own bit, 2-5 the bit of R,
/// G, B or A for every channel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Pred {
    pub sel: u8,
    pub inv: bool,
}

impl Pred {
    /// The predicate bit that `channel` reads, or None without predication.
    pub fn bit(self, channel: usize) -> Option<usize> {
        match self.sel {
            1 => Some(channel),
            s @ 2..=5 => Some(s as usize - 2),
            _ => None,
        }
    }

    fn test(self, bits: &[bool; 4], channel: usize) -> bool {
        self.bit(channel).is_none_or(|b| bits[b] != self.inv)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Alu {
    /// Writes a render target rather than the predicate bits.
    pub output: bool,
    pub src: [Source; 3],
    pub alpha_src: [Source; 3],
    pub presub: [u32; 2],
    pub args: [Arg; 3],
    pub alpha_args: [Arg; 3],
    pub op: u32,
    pub alpha_op: u32,
    pub dst: (u8, bool),
    pub alpha_dst: (u8, bool),
    pub omod: [u32; 2],
    pub clamp: [bool; 2],
    /// The render targets, or the comparisons that set the predicate.
    pub target: [u8; 2],
    pub omask: u8,
    pub writes_w: bool,
    /// The channel (0 red, 3 alpha) and comparison that set the ALU result.
    pub result: Option<(usize, u8)>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct TexAddr {
    pub reg: u8,
    pub rel: bool,
    pub swizzle: [u8; 4],
}

impl TexAddr {
    fn new(v: u32) -> Self {
        TexAddr { reg: (v & 0x7f) as u8, rel: v & (1 << 7) != 0, swizzle: [8, 10, 12, 14].map(|s| ((v >> s) & 3) as u8) }
    }
}

/// What a texture instruction does.
pub(crate) mod tex_op {
    pub const NOP: u32 = 0;
    pub const KILL: u32 = 2;
    pub const LOD: u32 = 5;
    pub const DXDY: u32 = 6;
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Tex {
    pub op: u32,
    pub id: usize,
    pub src: TexAddr,
    pub dst: TexAddr,
    pub grad: [TexAddr; 2],
    /// Coordinates are in texels.
    pub unscaled: bool,
}

pub(crate) mod fc_op {
    pub const LOOP: u32 = 1;
    pub const ENDLOOP: u32 = 2;
    pub const REP: u32 = 3;
    pub const ENDREP: u32 = 4;
    pub const BREAKLOOP: u32 = 5;
    pub const BREAKREP: u32 = 6;
    pub const CONTINUE: u32 = 7;
}

/// What a flow control instruction does to the branch counters.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum BranchOp {
    None,
    Decrement,
    Increment,
}

impl BranchOp {
    fn new(v: u32) -> Self {
        match v & 3 {
            1 => BranchOp::Decrement,
            2 => BranchOp::Increment,
            _ => BranchOp::None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Flow {
    pub op: u32,
    pub b_else: bool,
    pub jump_any: bool,
    /// 1 pops the address stack, 2 pushes to it.
    pub a_op: u32,
    /// Bit `alu result * 4 + predicate * 2 + boolean` says whether to jump.
    pub func: u32,
    pub pop: i32,
    pub on_stay: BranchOp,
    pub on_jump: BranchOp,
    pub ignore_uncovered: bool,
    pub boolean: u32,
    pub int: usize,
    pub target: usize,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Op {
    Alu(Alu),
    Tex(Tex),
    Flow(Flow),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Inst {
    pub op: Op,
    pub pred: Pred,
    pub alpha_pred: Pred,
    /// Temporary write mask, RGBA from bit 0.
    pub wmask: u8,
    pub write_inactive: bool,
    pub last: bool,
}

/// Decodes one instruction; jumps not marked global are relative to `offset`.
pub(crate) fn decode(w: &[u32; 6], offset: usize) -> Inst {
    let [cmn, w1, w2, w3, w4, w5] = *w;
    let op = match cmn & 3 {
        2 => Op::Flow(Flow {
            op: w2 & 7,
            b_else: w2 & (1 << 4) != 0,
            jump_any: w2 & (1 << 5) != 0,
            a_op: (w2 >> 6) & 3,
            func: (w2 >> 8) & 0xff,
            pop: ((w2 >> 16) & 0x1f) as i32,
            on_stay: BranchOp::new(w2 >> 24),
            on_jump: BranchOp::new(w2 >> 26),
            ignore_uncovered: w2 & (1 << 28) != 0,
            boolean: w3 & 31,
            int: ((w3 >> 8) & 31) as usize,
            target: (((w3 >> 16) & 0x1ff) as usize + if w3 & (1 << 31) != 0 { 0 } else { offset }) % CODE_SLOTS,
        }),
        3 => {
            let dst = w2 >> 16;
            Op::Tex(Tex {
                op: (w1 >> 22) & 7,
                id: ((w1 >> 16) & 15) as usize,
                src: TexAddr::new(w2),
                dst: TexAddr::new(dst),
                grad: [TexAddr::new(w3), TexAddr::new(w3 >> 16)],
                unscaled: w1 & (1 << 27) != 0,
            })
        }
        kind => Op::Alu(Alu {
            output: kind == 1,
            src: [0, 10, 20].map(|s| Source::new(w1 >> s)),
            alpha_src: [0, 10, 20].map(|s| Source::new(w2 >> s)),
            presub: [w1 >> 30, w2 >> 30],
            args: [Arg::rgb(w3), Arg::rgb(w3 >> 13), Arg::rgb(w5 >> 12)],
            alpha_args: [Arg::alpha(w4 >> 12), Arg::alpha(w4 >> 19), Arg::alpha(w5 >> 25)],
            op: w5 & 15,
            alpha_op: w4 & 15,
            dst: (((w5 >> 4) & 0x7f) as u8, w5 & (1 << 11) != 0),
            alpha_dst: (((w4 >> 4) & 0x7f) as u8, w4 & (1 << 11) != 0),
            omod: [(w3 >> 26) & 7, (w4 >> 26) & 7],
            clamp: [cmn & (1 << 19) != 0, cmn & (1 << 20) != 0],
            target: [((w3 >> 29) & 3) as u8, ((w4 >> 29) & 3) as u8],
            omask: ((cmn >> 15) & 15) as u8,
            writes_w: w4 & (1 << 31) != 0,
            result: (w3 & (1 << 31) != 0).then_some((if cmn & (1 << 21) != 0 { 3 } else { 0 }, ((cmn >> 23) & 3) as u8)),
        }),
    };
    Inst {
        op,
        pred: Pred { sel: ((cmn >> 3) & 7) as u8, inv: cmn & (1 << 6) != 0 },
        alpha_pred: Pred { sel: ((cmn >> 25) & 7) as u8, inv: cmn & (1 << 22) != 0 },
        wmask: ((cmn >> 11) & 15) as u8,
        write_inactive: cmn & (1 << 7) != 0,
        last: cmn & (1 << 8) != 0,
    }
}

/// The active shader: the instructions a pixel can reach and its constants.
#[derive(Clone, Default)]
pub(crate) struct Program {
    /// Each instruction and its slot, in slot order from the first one on.
    pub insts: Vec<(usize, Inst)>,
    /// The words of `insts`.
    pub words: Vec<u32>,
    pub start: usize,
    pub end: usize,
    pub flows: bool,
    pub consts: Vec<V4>,
    pub ints: Vec<u32>,
    pub bools: u32,
    /// US_CONFIG's ZERO_TIMES_ANYTHING_EQUALS_ZERO.
    pub legacy_zero: bool,
}

/// One of the comparisons with zero that set predicates and ALU results.
fn compare(op: u8, v: f32) -> bool {
    match op {
        0 => v == 0.0,
        1 => v < 0.0,
        2 => v >= 0.0,
        _ => v != 0.0,
    }
}

fn modify(v: f32, m: u8) -> f32 {
    let v = if m & 2 != 0 { v.abs() } else { v };
    if m & 1 != 0 { -v } else { v }
}

fn pick(v: V4, swizzle: u8) -> f32 {
    match swizzle {
        0..=3 => v[swizzle as usize],
        4 => 0.0,
        5 => 0.5,
        _ => 1.0,
    }
}

fn finish(v: f32, scale: u32, clamp: bool) -> f32 {
    if scale == 7 {
        return v;
    }
    let v = omod(v, scale);
    if clamp { v.clamp(0.0, 1.0) } else { v }
}

struct Loop {
    count: u32,
    al: i32,
    step: i32,
    broken: [bool; 4],
}

/// Pixel masks and stacks of a quad.
struct State {
    pred: Lanes<[bool; 4]>,
    result: [bool; 4],
    /// None while active, else how many conditional blocks to leave first.
    branch: [Option<i32>; 4],
    broken: [bool; 4],
    continued: [bool; 4],
    done: [bool; 4],
    loops: Vec<Loop>,
    calls: Vec<usize>,
}

impl State {
    fn active(&self, l: usize) -> bool {
        self.branch[l].is_none() && !self.broken[l] && !self.continued[l]
    }

    fn al(&self) -> i32 {
        self.loops.last().map_or(0, |l| l.al)
    }

    fn branch_op(&mut self, op: BranchOp, pop: i32, wants: &[bool; 4], jump: bool) {
        let active = [0, 1, 2, 3].map(|l| self.active(l));
        for (l, branch) in self.branch.iter_mut().enumerate() {
            match (op, *branch) {
                (BranchOp::Decrement, Some(n)) => *branch = (n >= pop).then_some(n - pop),
                (BranchOp::Increment, Some(n)) => *branch = Some(n + 1),
                (BranchOp::Increment, None) if active[l] && wants[l] != jump => *branch = Some(0),
                _ => {}
            }
        }
    }
}

fn relative((n, rel): (u8, bool), al: i32) -> usize {
    (n as i32 + if rel { al } else { 0 }).clamp(0, 255) as usize
}

impl Program {
    /// Finds the instructions of the program in the shader memory `mem` that
    /// runs from slot `start` to `end`.
    pub fn new(mem: &[u32], start: usize, end: usize, offset: usize) -> Self {
        let mut insts = Vec::new();
        let mut seen = [false; CODE_SLOTS];
        let mut todo = vec![start % CODE_SLOTS];
        let mut flows = false;
        while let Some(pc) = todo.pop() {
            if std::mem::replace(&mut seen[pc], true) {
                continue;
            }
            let Some(w) = mem.get(6 * pc..).and_then(|m| m.first_chunk::<6>()) else { continue };
            let inst = decode(w, offset);
            if let Op::Flow(f) = &inst.op {
                flows = true;
                todo.push(f.target);
            }
            if pc != end && (!inst.last || flows) {
                todo.push((pc + 1) % CODE_SLOTS);
            }
            insts.push((pc, inst));
        }
        insts.sort_by_key(|(pc, _)| (pc + CODE_SLOTS - start) % CODE_SLOTS);
        let words = insts.iter().flat_map(|(pc, _)| mem[6 * pc..6 * pc + 6].iter().copied()).collect();
        Program { insts, words, start: start % CODE_SLOTS, end, flows, ..Default::default() }
    }

    fn inst(&self, at: usize) -> Option<&Inst> {
        let order = |pc: usize| (pc + CODE_SLOTS - self.start) % CODE_SLOTS;
        self.insts.binary_search_by_key(&order(at), |(pc, _)| order(*pc)).ok().map(|i| &self.insts[i].1)
    }

    fn alus(&self) -> impl Iterator<Item = &Alu> {
        self.insts.iter().filter_map(|(_, i)| match &i.op {
            Op::Alu(a) => Some(a),
            _ => None,
        })
    }

    pub fn targets(&self) -> u32 {
        self.alus().filter(|a| a.output).fold(0, |m, a| {
            let rgb = (a.omask & 7 != 0) as u32;
            let alpha = (a.omask & 8 != 0) as u32;
            m | rgb << a.target[0] | alpha << a.target[1]
        })
    }

    /// The words that tell its Metal code apart from any other program's.
    pub fn key(&self) -> Vec<u32> {
        let mut k = vec![u32::MAX, self.end as u32, self.legacy_zero as u32, self.insts.len() as u32];
        if self.flows {
            k.extend(self.insts.iter().map(|(pc, _)| *pc as u32));
        } else {
            k[1] = 0;
        }
        k.extend(&self.words);
        k
    }

    /// One past the highest temporary the program names, or all of them if
    /// it addresses any relative to aL.
    pub fn temps_used(&self) -> usize {
        let mut n = 1;
        let mut see = |r: u8, rel: bool| n = n.max(if rel { TEMPS } else { r as usize + 1 });
        for (_, i) in &self.insts {
            match &i.op {
                Op::Alu(a) => {
                    for s in a.src.iter().chain(&a.alpha_src) {
                        if let Source::Temp(r, rel) = *s {
                            see(r, rel);
                        }
                    }
                    see(a.dst.0, a.dst.1);
                    see(a.alpha_dst.0, a.alpha_dst.1);
                }
                Op::Tex(t) => {
                    for r in [&t.src, &t.dst].into_iter().chain(t.grad.iter().filter(|_| t.op == tex_op::DXDY)) {
                        see(r.reg, r.rel);
                    }
                }
                Op::Flow(_) => {}
            }
        }
        n
    }

    /// As `temps_used`, for the constants.
    pub fn consts_used(&self) -> usize {
        self.alus().flat_map(|a| a.src.iter().chain(&a.alpha_src)).fold(0, |n, s| match *s {
            Source::Const(_, true) => CONSTS,
            Source::Const(c, false) => n.max(c as usize + 1),
            _ => n,
        })
    }

    fn read(&self, temps: &[V4], s: Source, al: i32) -> V4 {
        match s {
            Source::Temp(n, rel) => temps.get(relative((n, rel), al)).copied().unwrap_or([0.0; 4]),
            Source::Const(n, rel) => self.consts.get(relative((n, rel), al)).copied().unwrap_or([0.0; 4]),
            Source::Inline(v) => [v; 4],
        }
    }

    fn mul(&self, a: f32, b: f32) -> f32 {
        if self.legacy_zero && (a == 0.0 || b == 0.0) { 0.0 } else { a * b }
    }

    fn alu(&self, a: &Alu, quad: &Lanes<[V4; TEMPS]>, l: usize, al: i32) -> V4 {
        let sources = |l: usize| -> [V4; 4] {
            let [s0, s1, s2] = [0, 1, 2].map(|i| {
                let c = self.read(&quad[l], a.src[i], al);
                [c[0], c[1], c[2], self.read(&quad[l], a.alpha_src[i], al)[3]]
            });
            let p = [0, 1, 2, 3].map(|c| presub(a.presub[(c == 3) as usize], s0[c], s1[c]));
            [s0, s1, s2, p]
        };
        let s = sources(l);
        let rgb = |i: usize| a.args[i].swizzle.map(|w| modify(pick(s[a.args[i].sel as usize], w), a.args[i].modifier));
        let alpha = |i: usize| {
            let g = a.alpha_args[i];
            modify(pick(s[g.sel as usize], g.swizzle[0]), g.modifier)
        };
        let (x, y, z) = (rgb(0), rgb(1), rgb(2));
        let (ax, ay, az) = (alpha(0), alpha(1), alpha(2));
        let dp3 = self.mul(x[0], y[0]) + self.mul(x[1], y[1]) + self.mul(x[2], y[2]);
        let dp = match a.op {
            2 => dp3 + self.mul(ax, ay),
            3 => self.mul(x[0], y[0]) + self.mul(x[1], y[1]) + z[2],
            _ => dp3,
        };
        let mad = |x: f32, y: f32, z: f32| self.mul(x, y) + z;
        let pair = |vertical: bool| (sources(0)[0], sources(if vertical { 2 } else { 1 })[0]);
        let turn = std::f32::consts::TAU;
        let w = match a.alpha_op {
            0 => mad(ax, ay, az),
            1 => dp,
            2 => if ax < ay { ax } else { ay },
            3 => if ax >= ay { ax } else { ay },
            5 => if az > 0.5 { ax } else { ay },
            6 => if az >= 0.0 { ax } else { ay },
            7 => ax - ax.floor(),
            8 => ax.exp2(),
            9 => ax.log2(),
            10 => 1.0 / ax,
            11 => 1.0 / ax.sqrt(),
            12 => (ax * turn).sin(),
            13 => (ax * turn).cos(),
            14 | 15 => {
                let (near, far) = pair(a.alpha_op == 15);
                mad(modify(near[3], a.alpha_args[0].modifier), ay, modify(far[3], a.alpha_args[2].modifier))
            }
            _ => 0.0,
        };
        let c = |i: usize| match a.op {
            0 => mad(x[i], y[i], z[i]),
            1..=3 => dp,
            4 => if x[i] < y[i] { x[i] } else { y[i] },
            5 => if x[i] >= y[i] { x[i] } else { y[i] },
            7 => if z[i] > 0.5 { x[i] } else { y[i] },
            8 => if z[i] >= 0.0 { x[i] } else { y[i] },
            9 => x[i] - x[i].floor(),
            10 => w,
            11 | 12 => {
                let (near, far) = pair(a.op == 12);
                mad(modify(near[i], a.args[0].modifier), y[i], modify(far[i], a.args[2].modifier))
            }
            _ => 0.0,
        };
        let v = [c(0), c(1), c(2)].map(|v| finish(v, a.omod[0], a.clamp[0]));
        [v[0], v[1], v[2], finish(w, a.omod[1], a.clamp[1])]
    }

    fn flow(&self, f: &Flow, pred: Pred, s: &mut State, live: &[bool; 4], pc: usize) -> usize {
        let boolean = self.bools >> f.boolean & 1;
        let mut stay = false;
        let mut forced = None;
        match f.op {
            fc_op::LOOP | fc_op::REP => {
                let k = self.ints[f.int];
                if k & 0xff == 0 {
                    forced = Some(true);
                } else {
                    let (al, step) = if f.op == fc_op::LOOP { ((k >> 8 & 0xff) as i32, (k >> 16) as i8 as i32) } else { (s.al(), 0) };
                    if s.loops.len() < STACK {
                        let broken = s.broken;
                        s.loops.push(Loop { count: k & 0xff, al, step, broken });
                    }
                    forced = Some(false);
                }
            }
            fc_op::ENDLOOP | fc_op::ENDREP => {
                s.continued = [false; 4];
                if let Some(l) = s.loops.last_mut() {
                    l.count -= 1;
                    forced = Some(l.count > 0);
                }
            }
            _ => {}
        }
        let mut turned_off = [false; 4];
        if f.b_else {
            for (l, off) in turned_off.iter_mut().enumerate() {
                match s.branch[l] {
                    None if s.active(l) => {
                        s.branch[l] = Some(0);
                        *off = true;
                    }
                    Some(0) => s.branch[l] = None,
                    _ => {}
                }
            }
        }
        let wants = [0, 1, 2, 3].map(|l| {
            let p = pred.test(&s.pred[l], 0) as u32;
            turned_off[l] || f.func >> (4 * s.result[l] as u32 + 2 * p + boolean) & 1 != 0
        });
        let counts = [0, 1, 2, 3].map(|l| s.active(l) && !s.done[l] && (live[l] || !f.ignore_uncovered));
        let mut any = false;
        for l in 0..4 {
            if counts[l] {
                any |= wants[l];
                stay |= !wants[l];
            }
        }
        if matches!(f.op, fc_op::BREAKLOOP | fc_op::BREAKREP | fc_op::CONTINUE) {
            stay |= (0..4).any(|l| s.branch[l].is_some() || (f.op != fc_op::CONTINUE && s.continued[l] && !s.broken[l]));
        }
        let jump = forced.unwrap_or(if f.jump_any { any } else { !stay });
        match f.op {
            fc_op::ENDLOOP | fc_op::ENDREP => {
                if jump {
                    if let Some(l) = s.loops.last_mut() {
                        l.al += l.step;
                    }
                } else if let Some(l) = s.loops.pop() {
                    s.broken = l.broken;
                }
            }
            fc_op::BREAKLOOP | fc_op::BREAKREP if jump => {
                if let Some(l) = s.loops.pop() {
                    s.broken = l.broken;
                }
                s.continued = [false; 4];
            }
            fc_op::BREAKLOOP | fc_op::BREAKREP => (0..4).filter(|&l| counts[l] && wants[l]).for_each(|l| s.broken[l] = true),
            fc_op::CONTINUE if !jump => (0..4).filter(|&l| counts[l] && wants[l]).for_each(|l| s.continued[l] = true),
            _ => {}
        }
        s.branch_op(if jump { f.on_jump } else { f.on_stay }, f.pop, &wants, jump);
        s.result = [false; 4];
        if !jump {
            return (pc + 1) % CODE_SLOTS;
        }
        match f.a_op {
            1 => s.calls.pop().unwrap_or(f.target),
            2 => {
                s.calls.push((pc + 1) % CODE_SLOTS);
                f.target
            }
            _ => f.target,
        }
    }

    /// Runs the program on a quad, of which the lanes in `cover` are inside
    /// the primitive. With `log`, also describes what each instruction did
    /// to one lane.
    pub fn run(&self, q: &mut Quad<'_>, cover: [bool; 4], mut log: Option<(usize, &mut Vec<String>)>) -> Output {
        let mut out = Output::default();
        let mut s = State {
            pred: [[false; 4]; 4],
            result: [false; 4],
            branch: [None; 4],
            broken: [false; 4],
            continued: [false; 4],
            done: [false; 4],
            loops: Vec::new(),
            calls: Vec::new(),
        };
        let mut pc = self.start;
        for _ in 0..MAX_STEPS {
            let Some(inst) = self.inst(pc).copied() else { break };
            let al = s.al();
            let writes = |s: &State, l: usize| inst.write_inactive || s.active(l) && !s.done[l];
            let enabled = |s: &State, l: usize, c: usize| (if c == 3 { inst.alpha_pred } else { inst.pred }).test(&s.pred[l], c);
            let mut next = (pc + 1) % CODE_SLOTS;
            match &inst.op {
                Op::Alu(a) => {
                    let r = [0, 1, 2, 3].map(|l| self.alu(a, &q.temps, l, al));
                    for (l, temps) in q.temps.iter_mut().enumerate() {
                        if !writes(&s, l) {
                            continue;
                        }
                        let allowed = [0, 1, 2, 3].map(|c| enabled(&s, l, c));
                        let (d, da) = (relative(a.dst, al), relative(a.alpha_dst, al));
                        for c in 0..4 {
                            if inst.wmask & 1 << c != 0
                                && allowed[c]
                                && let Some(t) = temps.get_mut(if c == 3 { da } else { d })
                            {
                                t[c] = r[l][c];
                            }
                            if a.omask & 1 << c != 0 {
                                let target = a.target[(c == 3) as usize];
                                if !a.output {
                                    s.pred[l][c] = compare(target, r[l][c]);
                                } else if allowed[c] {
                                    out.colour[l][target as usize][c] = r[l][c];
                                }
                            }
                        }
                        if a.output && a.writes_w && allowed[3] {
                            out.depth[l] = Some(r[l][3]);
                        }
                        if let Some((c, op)) = a.result {
                            s.result[l] = compare(op, r[l][c]);
                        }
                    }
                    if let Some((l, log)) = log.as_mut() {
                        log.push(format!("alu {pc} t{}/t{} mask {:04b} o{:04b} = {:?} active {}", a.dst.0, a.alpha_dst.0, inst.wmask, a.omask, r[*l], s.active(*l)));
                    }
                }
                Op::Tex(t) if t.op == tex_op::NOP => {}
                Op::Tex(t) if t.op == tex_op::KILL => {
                    let src = relative((t.src.reg, t.src.rel), al);
                    for l in 0..4 {
                        let v = q.temps[l].get(src).copied().unwrap_or([0.0; 4]);
                        if writes(&s, l) && (0..4).any(|c| inst.wmask & 1 << c != 0 && enabled(&s, l, c) && v[c] < 0.0) {
                            out.killed[l] = true;
                        }
                    }
                }
                Op::Tex(t) => {
                    let fetch = |a: &TexAddr| {
                        let r = relative((a.reg, a.rel), al);
                        [0, 1, 2, 3].map(|l| {
                            let v = q.temps[l].get(r).copied().unwrap_or([0.0; 4]);
                            a.swizzle.map(|c| v[c as usize])
                        })
                    };
                    let coords = fetch(&t.src);
                    let grad = (t.op == tex_op::DXDY).then(|| [fetch(&t.grad[0]), fetch(&t.grad[1])]);
                    let texels = q.lookup(t.id, t.op, coords, t.unscaled, grad.as_ref(), None);
                    let dst = relative((t.dst.reg, t.dst.rel), al);
                    for (l, temps) in q.temps.iter_mut().enumerate() {
                        for c in 0..4 {
                            if writes(&s, l)
                                && inst.wmask & 1 << c != 0
                                && enabled(&s, l, c)
                                && let Some(r) = temps.get_mut(dst)
                            {
                                r[c] = texels[l][t.dst.swizzle[c] as usize];
                            }
                        }
                    }
                    if let Some((l, log)) = log.as_mut() {
                        log.push(format!("tex {pc} op {} id {} t{dst} = {:?} at {:?}", t.op, t.id, texels[*l], coords[*l]));
                    }
                }
                Op::Flow(f) => {
                    let live = [0, 1, 2, 3].map(|l| cover[l] && !out.killed[l]);
                    next = self.flow(f, inst.pred, &mut s, &live, pc);
                    if let Some((l, log)) = log.as_mut() {
                        log.push(format!("fc {pc} op {} -> {next} active {}", f.op, s.active(*l)));
                    }
                }
            }
            if inst.last {
                for l in 0..4 {
                    s.done[l] |= s.active(l);
                }
                if s.done == [true; 4] {
                    break;
                }
            }
            if pc == self.end {
                break;
            }
            pc = next;
        }
        out
    }
}
