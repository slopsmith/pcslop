//! The programmable vertex shader (PVS), interpreted one vertex at a time.
//! Its encoding follows Mesa's r300 driver: r300_reg.h, r3xx_vertprog.c and
//! the older r300_vertprog.c for LIT (MIT license; Nicolai Hähnle, Ben
//! Skeggs, Jerome Glisse, Corbin Simpson and others). Dual-math
//! instructions, predicates, conditional writes and flow control follow
//! chapter 7.5 of AMD's R5xx Acceleration guide.

use super::V4;

/// Where a chip keeps each part of a vertex program in vector memory.
#[derive(Clone, Copy)]
pub(crate) struct Layout {
    /// Instructions the code memory holds. It is a ring: XP's ATI driver
    /// uploads a program that does not fit before the last slot in two
    /// pieces, the rest from slot 0, and sets PVS_FIRST_INST past
    /// PVS_LAST_INST.
    pub code: usize,
    pub consts: usize,
    /// The six user clip planes.
    pub ucp: usize,
}

/// The R500's temporaries, more than an R300 program names.
pub(crate) const TEMPS: usize = 128;
const ALTS: usize = 64;
pub(crate) const INPUTS: usize = 32;
pub(crate) const OUTPUTS: usize = 16;
/// Where attributes are with PVS_BYPASS, after the position.
pub(crate) const POINT_SIZE: usize = 1;
pub(crate) const COLOURS: usize = 2;
pub(crate) const TEXTURES: usize = 6;

pub(crate) struct Program<'a> {
    /// The VAP's vector memory, four dwords per vector.
    pub mem: &'a [u32],
    pub first: usize,
    pub last: usize,
    pub const_start: usize,
    /// Instructions in the code memory.
    pub slots: usize,
    pub flow: Vec<FlowOp>,
}

/// One of VAP_PVS_FLOW_CNTL's 16 operations, which take effect once the
/// instruction at `act` has run.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FlowOp {
    /// 1 jumps, 2 loops and 3 calls a subroutine.
    pub op: u32,
    pub act: usize,
    /// Where to jump, or how often to loop.
    pub target: usize,
    /// The last instruction of the loop or subroutine.
    pub last: usize,
    /// The first instruction of the loop, or the one after the call.
    pub ret: usize,
    /// VAP_PVS_FLOW_CNTL_LOOP_INDEX.
    pub index: u32,
}

/// `Src::rel` and `Dst::rel` for the loop index register, after A0's four
/// components.
pub(crate) const LOOP_INDEX: u8 = 4;

/// A source operand with its fields pulled out of the instruction word.
#[derive(Clone, Copy)]
pub(crate) struct Src {
    pub class: u8,
    pub base: i32,
    /// The address register component added to `base`, if relative.
    pub rel: Option<u8>,
    /// Per component: 0-3 a register component, 4 zero, 5 one.
    pub swizzle: [u8; 4],
    pub negate: [bool; 4],
    pub abs: bool,
}

impl Src {
    fn new(s: u32) -> Self {
        Src {
            class: (s & 3) as u8,
            base: ((s >> 5) & 0xff) as i32,
            rel: relative(s & (1 << 4) != 0, s & (1 << 31) != 0, s >> 29),
            swizzle: [0, 1, 2, 3].map(|c| match (s >> (13 + 3 * c)) & 7 {
                sw @ 0..=3 => sw as u8,
                5 => 5,
                _ => 4,
            }),
            negate: [0, 1, 2, 3].map(|c| s & (1 << (25 + c)) != 0),
            abs: s & (1 << 3) != 0,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Dst {
    /// PVS_DST_REG_TYPE: 0 temporary, 1 A0, 2 output, 3 output with x
    /// replicated, 4 alternate temporary, 5 input.
    pub kind: u8,
    pub base: i32,
    pub rel: Option<u8>,
    pub mask: u8,
    pub sat: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum Engine {
    Vector(u32),
    Math(u32),
    Macro(u32),
}

/// The math half of a dual-math instruction, which XP's ATI driver emits:
/// two scalars from `src`'s X and Y swizzles, written to one component of
/// an alternate temporary.
#[derive(Clone, Copy)]
pub(crate) struct DualMath {
    pub src: Src,
    pub op: u32,
    pub index: usize,
    pub comp: usize,
    pub sat: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct Inst {
    pub engine: Engine,
    pub src: [Src; 3],
    pub dst: Dst,
    pub dual: Option<DualMath>,
    /// The value of the predicate bit that lets the instruction write.
    pub pred: Option<bool>,
}

fn relative(a0: bool, i0: bool, component: u32) -> Option<u8> {
    if i0 { Some(LOOP_INDEX) } else { a0.then_some((component & 3) as u8) }
}

/// A part of a program with its jumps and calls followed, which never
/// depend on a vertex.
#[derive(Clone)]
pub(crate) enum Step {
    Inst(Inst, [u32; 4]),
    /// The loop index starts at `init`, or where the enclosing loop's is.
    Loop {
        count: u32,
        init: Option<i32>,
        step: i32,
        body: Vec<Step>,
    },
}

pub(crate) fn decode(d: &[u32]) -> Inst {
    let d0 = d[0];
    let op = d0 & 0x3f;
    let engine = if d0 & (1 << 6) != 0 {
        Engine::Math(op)
    } else if d0 & (1 << 7) != 0 {
        Engine::Macro(op)
    } else {
        Engine::Vector(op)
    };
    let dst = Dst {
        kind: ((d0 >> 8) & 0xf) as u8,
        base: ((d0 >> 13) & 0x7f) as i32,
        rel: relative(d0 & (1 << 31) != 0, d0 & (1 << 12) != 0, d0 >> 29),
        mask: ((d0 >> 20) & 0xf) as u8,
        sat: if d0 & (1 << 6) != 0 { d0 & (1 << 25) != 0 } else { d0 & (1 << 24) != 0 },
    };
    let s = d[3];
    let dual = (matches!(engine, Engine::Vector(_)) && d0 & (1 << 28) != 0).then(|| DualMath {
        src: Src::new(s),
        op: (s >> 21) & 0xf | ((s >> 2) & 1) << 4,
        index: ((s >> 19) & 3) as usize,
        comp: ((s >> 27) & 3) as usize,
        sat: d0 & (1 << 25) != 0,
    });
    Inst { engine, src: [Src::new(d[1]), Src::new(d[2]), Src::new(d[3])], dst, dual, pred: (d0 & (1 << 26) != 0).then_some(d0 & (1 << 27) != 0) }
}

/// A program decoded once for a draw, with its constants as floats.
pub(crate) struct Decoded {
    pub steps: Vec<Step>,
    pub consts: Vec<V4>,
}

struct Machine<'a> {
    prog: &'a Decoded,
    temps: [V4; TEMPS],
    alt: [V4; ALTS],
    inputs: [V4; INPUTS],
    out: [V4; OUTPUTS],
    /// A0, then the loop index.
    a0: [i32; 5],
    pred: bool,
}

impl Machine<'_> {
    fn index(&self, base: i32, rel: Option<u8>) -> usize {
        let rel = rel.map_or(0, |c| self.a0[c as usize]);
        base.saturating_add(rel).max(0) as usize
    }

    #[inline(always)]
    fn register(&self, s: &Src) -> V4 {
        let i = self.index(s.base, s.rel);
        match s.class {
            0 => self.temps.get(i).copied(),
            1 => self.inputs.get(i).copied(),
            2 => self.prog.consts.get(i).copied(),
            _ => self.alt.get(i).copied(),
        }
        .unwrap_or([0.0; 4])
    }

    #[inline(always)]
    fn component(s: &Src, reg: &V4, c: usize) -> f32 {
        let mut v = match s.swizzle[c] {
            sw @ 0..=3 => reg[sw as usize],
            5 => 1.0,
            _ => 0.0,
        };
        if s.abs {
            v = v.abs();
        }
        if s.negate[c] {
            v = -v;
        }
        v
    }

    #[inline(always)]
    fn read(&self, s: &Src) -> V4 {
        let reg = self.register(s);
        let mut v = [0.0; 4];
        for (c, x) in v.iter_mut().enumerate() {
            *x = Self::component(s, &reg, c);
        }
        v
    }

    fn write(&mut self, d: &Dst, v: V4) {
        let index = self.index(d.base, d.rel);
        let v = if d.sat { v.map(|x| x.clamp(0.0, 1.0)) } else { v };
        let reg = match d.kind {
            0 => self.temps.get_mut(index),
            1 => {
                for (c, (a0, x)) in self.a0.iter_mut().zip(v).enumerate() {
                    if d.mask & (1 << c) != 0 {
                        *a0 = x.floor() as i32;
                    }
                }
                return;
            }
            2 | 3 => self.out.get_mut(index),
            4 => self.alt.get_mut(index),
            5 => self.inputs.get_mut(index),
            _ => None,
        };
        let Some(reg) = reg else { return };
        for c in 0..4 {
            if d.mask & (1 << c) != 0 {
                reg[c] = if d.kind == 3 { v[0] } else { v[c] };
            }
        }
    }

    fn dual_math(&self, m: &DualMath) -> Option<f32> {
        let reg = self.register(&m.src);
        let (x, y) = (Self::component(&m.src, &reg, 0), Self::component(&m.src, &reg, 1));
        let r = math(m.op, [x; 4], [y; 4], [y; 4])?[0];
        Some(if m.sat { r.clamp(0.0, 1.0) } else { r })
    }

    fn set_predicate(&mut self, (bit, v): (bool, f32)) -> V4 {
        self.pred = bit;
        [v; 4]
    }

    fn run(&mut self, steps: &[Step], each: &mut impl FnMut(&mut Self, &Inst)) {
        for s in steps {
            match s {
                Step::Inst(i, _) => each(self, i),
                Step::Loop { count, init, step, body } => {
                    let outer = self.a0[4];
                    self.a0[4] = init.unwrap_or(outer);
                    for _ in 0..*count {
                        self.run(body, each);
                        self.a0[4] += step;
                    }
                    self.a0[4] = outer;
                }
            }
        }
    }

    fn step(&mut self, inst: &Inst) {
        let pred = self.pred;
        let (a, b, c) = (self.read(&inst.src[0]), self.read(&inst.src[1]), self.read(&inst.src[2]));
        let side = inst.dual.and_then(|m| self.dual_math(&m).map(|v| (m.index, m.comp, v)));
        let mut dst = inst.dst;
        let v = match inst.engine {
            Engine::Math(op @ 21..=28) => Some(self.set_predicate(math_predicate(op, a[0]))),
            Engine::Math(op) => math(op, a, b, c),
            Engine::Macro(op) => Some(if op == 1 { mad2x(a, b, c) } else { mad(a, b, c) }),
            Engine::Vector(op @ 15..=18) => {
                let holds = a[3] == 0.0 && compare(op - 15, b[3]);
                Some(self.set_predicate((holds, if holds { 0.0 } else { a[3] + 1.0 })))
            }
            Engine::Vector(op @ 19..=22) => {
                dst.mask &= (0..4).fold(0, |m, i| m | (compare(op - 19, a[i]) as u8) << i);
                Some(b)
            }
            Engine::Vector(op) => vector(op, a, b, c),
        };
        if inst.pred.is_some_and(|sense| sense != pred) {
            return;
        }
        if let Some(v) = v {
            self.write(&dst, v);
        }
        if let Some((index, comp, m)) = side {
            self.alt[index][comp] = m;
        }
    }
}

fn zip(a: V4, b: V4, f: impl Fn(f32, f32) -> f32) -> V4 {
    [0, 1, 2, 3].map(|i| f(a[i], b[i]))
}

fn mad(a: V4, b: V4, c: V4) -> V4 {
    [0, 1, 2, 3].map(|i| a[i] * b[i] + c[i])
}

fn mad2x(a: V4, b: V4, c: V4) -> V4 {
    [0, 1, 2, 3].map(|i| 2.0 * a[i] * b[i] + c[i])
}

/// The comparisons with zero, in the order the opcodes list them.
fn compare(op: u32, v: f32) -> bool {
    match op {
        0 => v == 0.0,
        1 => v > 0.0,
        2 => v >= 0.0,
        _ => v != 0.0,
    }
}

/// The predicate bit a math opcode from 21 on sets, and the counter of
/// false branches it returns.
fn math_predicate(op: u32, v: f32) -> (bool, f32) {
    let unless = |bit: bool, count: f32| (bit, if bit { 0.0 } else { count });
    match op {
        21..=24 => unless(compare(op - 21, v), 1.0),
        25 => (true, f32::MAX),
        26 => unless(v == 1.0, if v == 0.0 { 1.0 } else { v }),
        27 => unless(v - 1.0 < 0.0, v - 1.0),
        _ => unless(v == 0.0, v),
    }
}

fn set(cond: bool) -> f32 {
    if cond { 1.0 } else { 0.0 }
}

fn vector(op: u32, a: V4, b: V4, c: V4) -> Option<V4> {
    Some(match op {
        1 => [a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3]; 4],
        2 => zip(a, b, |x, y| x * y),
        3 => zip(a, b, |x, y| x + y),
        4 => mad(a, b, c),
        5 => [1.0, a[1] * b[1], a[2], b[3]],
        6 => a.map(|x| x - x.floor()),
        7 => zip(a, b, f32::max),
        8 => zip(a, b, f32::min),
        9 => zip(a, b, |x, y| set(x >= y)),
        10 => zip(a, b, |x, y| set(x < y)),
        11 => mad2x(a, b, c),
        12 => zip(a, b, |x, y| (x * y).clamp(0.0, 1.0)),
        13 => a.map(f32::floor),
        14 => a.map(|x| (x + 0.5).floor()),
        23..=25 => [0, 1, 2, 3].map(|i| if compare(op - 23, a[i]) { b[i] } else { c[i] }),
        26 => zip(a, b, |x, y| set(x > y)),
        27 => zip(a, b, |x, y| set(x == y)),
        28 => zip(a, b, |x, y| set(x != y)),
        _ => return None,
    })
}

/// LIT takes N.H from the first operand's w, N.L from the second's and the
/// exponent from the third's. Mesa's classic driver rotated one vector into
/// the three operands; XP's ATI driver passes three separate scalars.
fn lit(a: V4, b: V4, c: V4) -> V4 {
    let (ndoth, ndotl, exponent) = (a[3], b[3], c[3].clamp(-128.0, 128.0));
    let spec = if ndotl > 0.0 { ndoth.max(0.0).powf(exponent) } else { 0.0 };
    [1.0, ndotl.max(0.0), spec, 1.0]
}

fn math(op: u32, a: V4, b: V4, c: V4) -> Option<V4> {
    let x = a[0];
    let s = match op {
        1 => {
            let f = x.floor();
            return Some([f.exp2(), x - f, x.exp2(), 1.0]);
        }
        2 => {
            let l = x.abs().log2();
            let f = l.floor();
            return Some([f, x.abs() / f.exp2(), l, 1.0]);
        }
        3 => x.exp(),
        4 => return Some(lit(a, b, c)),
        5 | 13 | 14 | 15 => x.powf(c[0]),
        6 | 7 | 19 => {
            if op == 7 && x == 0.0 {
                f32::MAX
            } else {
                1.0 / x
            }
        }
        8 | 9 | 20 => {
            let r = 1.0 / x.abs().sqrt();
            if op == 9 && r.is_infinite() { f32::MAX } else { r }
        }
        10 => x * b[0],
        11 => x.exp2(),
        12 | 18 => x.abs().log2(),
        16 => x.sin(),
        17 => x.cos(),
        _ => return None,
    };
    Some([s; 4])
}

/// Instructions a decoded program may have, once its calls are inlined.
const MAX_STEPS: usize = 4096;

struct Walk<'a> {
    program: &'a Program<'a>,
    /// The operations under way, by their place in `Program::flow`.
    active: Vec<usize>,
    left: usize,
}

impl Walk<'_> {
    fn slot(&self, i: usize) -> usize {
        i % self.program.slots
    }

    /// The operation to start before running `pc`: of loops that begin
    /// together, the outermost.
    fn due(&self, pc: usize) -> Option<usize> {
        let flow = &self.program.flow;
        let starts = |i: &usize| flow[*i].op != 0 && self.slot(flow[*i].act + 1) == pc && !self.active.contains(i);
        (0..flow.len()).filter(starts).max_by_key(|&i| flow[i].last)
    }

    /// The instructions from `pc` to `last`. `arrived` is false when a jump
    /// led to `pc`, so that nothing before it has run.
    fn range(&mut self, mut pc: usize, last: usize, mut arrived: bool) -> Vec<Step> {
        let mut out = Vec::new();
        while self.left > 0 {
            if let Some(i) = self.due(pc).filter(|_| arrived && self.active.len() < 8) {
                let f = self.program.flow[i];
                self.left -= 1;
                if f.op == 1 {
                    pc = self.slot(f.target);
                    arrived = false;
                    continue;
                }
                self.active.push(i);
                let from = self.slot(if f.op == 2 { f.ret } else { f.target });
                let body = self.range(from, self.slot(f.last), f.op == 2);
                self.active.pop();
                if f.op == 2 {
                    let init = (f.index & (1 << 31) == 0).then_some((f.index & 0xff) as i32);
                    out.push(Step::Loop { count: f.target as u32 & 0xff, init, step: (f.index >> 8) as i8 as i32, body });
                    pc = self.slot(f.last);
                } else {
                    out.extend(body);
                    pc = self.slot(f.ret);
                    arrived = false;
                    continue;
                }
            } else {
                let Some(words) = self.program.mem.get(4 * pc..).and_then(|m| m.first_chunk::<4>()) else { break };
                out.push(Step::Inst(decode(words), *words));
                self.left -= 1;
            }
            if pc == last {
                break;
            }
            pc = self.slot(pc + 1);
            arrived = true;
        }
        out
    }
}

impl Program<'_> {
    /// The program with its jumps, loops and calls followed.
    pub fn steps(&self) -> Vec<Step> {
        let mut walk = Walk { program: self, active: Vec::new(), left: MAX_STEPS };
        walk.range(self.first % self.slots, self.last % self.slots, true)
    }

    /// Decodes the program from PVS_FIRST_INST to PVS_LAST_INST and the
    /// constants from the constant base on.
    pub fn decode(&self) -> Decoded {
        let steps = self.steps();
        let start = self.const_start * 4;
        let consts = self.mem.get(start..).unwrap_or(&[]).as_chunks::<4>().0.iter().map(|d| d.map(f32::from_bits)).collect();
        Decoded { steps, consts }
    }
}

impl Decoded {
    /// Runs the program on one vertex's inputs and returns its outputs.
    pub fn run(&self, inputs: &[V4; INPUTS]) -> [V4; OUTPUTS] {
        let mut m = Machine {
            prog: self,
            temps: [[0.0; 4]; TEMPS],
            alt: [[0.0; 4]; ALTS],
            inputs: *inputs,
            out: [[0.0, 0.0, 0.0, 1.0]; OUTPUTS],
            a0: [0; 5],
            pred: false,
        };
        m.run(&self.steps, &mut |m, inst| m.step(inst));
        m.out
    }

    /// Like `run`, also describing what each instruction wrote.
    pub fn run_logged(&self, inputs: &[V4; INPUTS], log: &mut Vec<String>) -> [V4; OUTPUTS] {
        let mut m = Machine {
            prog: self,
            temps: [[0.0; 4]; TEMPS],
            alt: [[0.0; 4]; ALTS],
            inputs: *inputs,
            out: [[0.0, 0.0, 0.0, 1.0]; OUTPUTS],
            a0: [0; 5],
            pred: false,
        };
        let mut i = 0;
        m.run(&self.steps, &mut |m, inst| {
            let srcs: Vec<String> = inst
                .src
                .iter()
                .map(|s| {
                    format!(
                        "{}{}{}={:?}",
                        ["t", "in", "c", "alt"][s.class as usize],
                        s.base,
                        s.rel.map_or(String::new(), |c| format!("+a0.{c}")),
                        m.read(s)
                    )
                })
                .collect();
            m.step(inst);
            i += 1;
            let d = &inst.dst;
            let now = match d.kind {
                0 => m.temps.get(m.index(d.base, d.rel)).copied(),
                2 | 3 => m.out.get(m.index(d.base, d.rel)).copied(),
                4 => m.alt.get(m.index(d.base, d.rel)).copied(),
                _ => None,
            };
            let engine = match inst.engine {
                Engine::Vector(o) => format!("vec{o}"),
                Engine::Math(o) => format!("math{o}"),
                Engine::Macro(o) => format!("macro{o}"),
            };
            log.push(format!("{i} {engine} dst kind{} {}.{:04b} = {now:?} a0 {:?} <- {}", d.kind, d.base, d.mask, m.a0, srcs.join(" ")));
        });
        m.out
    }
}
