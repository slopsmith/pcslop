//! Translates an R500 fragment program into Metal Shading Language with the
//! semantics of us500.rs. Metal runs each pixel on its own, so a jump is
//! simply taken by the pixels that want it and the hardware's branch
//! counters are not needed: straight-line programs become straight-line
//! code, others a block per jump target that runs when `pc` names it.

use super::V4;
use super::us500::{Alu, Arg, Flow, Inst, Op, Pred, Program, STACK, Source, Tex, TexAddr, fc_op, tex_op};
use std::collections::BTreeSet;
use std::fmt::Write;

const COMP: [&str; 4] = ["x", "y", "z", "w"];
/// Vectors before the float constants: 32 integers, then the booleans.
const HEADER: usize = 9;
const END: u32 = 0xffff;

/// The constant buffer `body` reads as `fc`.
pub(crate) fn consts(p: &Program) -> Vec<V4> {
    let mut words: Vec<u32> = p.ints.clone();
    words.resize(32, 0);
    words.extend([p.bools, 0, 0, 0]);
    let header = words.as_chunks::<4>().0.iter().map(|w| w.map(f32::from_bits));
    header.chain(p.consts.iter().take(p.consts_used()).copied()).collect()
}

struct Gen<'a> {
    p: &'a Program,
    temps: usize,
    consts: usize,
    mulz: bool,
}

/// Statements running `p` on `t`, `out`, `depth` and `killed`, which the
/// caller declares.
pub(crate) fn body(p: &Program) -> String {
    let divides = p.insts.iter().any(|(_, i)| matches!(&i.op, Op::Alu(a) if matches!(a.alpha_op, 8..=11)));
    let g = Gen { p, temps: p.temps_used(), consts: p.consts_used(), mulz: p.legacy_zero && divides };
    let mut f = String::from("    bool4 pr = false;\n");
    if !p.flows {
        for (_, i) in &p.insts {
            g.inst(&mut f, i);
            if i.last {
                break;
            }
        }
        return f;
    }
    let order = |pc: usize| p.insts.iter().position(|(q, _)| *q == pc);
    let mut leaders = BTreeSet::from([0]);
    let mut backward = false;
    for (n, (pc, i)) in p.insts.iter().enumerate() {
        if let Op::Flow(fl) = &i.op {
            leaders.extend(order(fl.target));
            leaders.extend(order(next(*pc)));
            backward |= fl.a_op == 1 || order(fl.target).is_some_and(|t| t <= n);
        }
        if order(next(*pc)) != Some(n + 1) {
            leaders.insert(n + 1);
        }
    }
    let _ = writeln!(f, "    uint pc = {};\n    bool ar = false;\n    int lp = 0, rp = 0, cnt[{STACK}] = {{0}}, als[{STACK}] = {{0}}, stp[{STACK}] = {{0}};", p.start);
    let _ = writeln!(f, "    uint ret[{STACK}] = {{0}};\n    int al = 0;");
    f.push_str(if backward { "    for (uint n = 0; pc != 0xffffu && n < 4096; n++) {\n" } else { "    {\n" });
    let starts: Vec<usize> = leaders.into_iter().filter(|&l| l < p.insts.len()).collect();
    for (k, &s) in starts.iter().enumerate() {
        let e = starts.get(k + 1).copied().unwrap_or(p.insts.len());
        let _ = writeln!(f, "    if (pc == {}u) {{", p.insts[s].0);
        let mut jumped = false;
        for (pc, i) in &p.insts[s..e] {
            let after = if *pc == p.end { END } else { next(*pc) as u32 };
            if let Op::Flow(fl) = &i.op {
                g.flow(&mut f, fl, i.pred, after);
                jumped = true;
            } else {
                g.inst(&mut f, i);
                if i.last || after == END {
                    let _ = writeln!(f, "    pc = {END}u;");
                    jumped = true;
                    break;
                }
            }
        }
        if !jumped {
            let _ = writeln!(f, "    pc = {}u;", next(p.insts[e - 1].0));
        }
        f.push_str("    }\n");
    }
    f.push_str("    }\n");
    f
}

fn next(pc: usize) -> usize {
    (pc + 1) % super::us500::CODE_SLOTS
}

fn index(reg: u8, rel: bool, flows: bool, n: usize) -> String {
    if rel && flows { format!("clamp({reg} + al, 0, {})", n - 1) } else { reg.to_string() }
}

/// The condition a write to `channel` is predicated on.
fn predicate(p: Pred, channel: usize) -> Option<String> {
    p.bit(channel).map(|b| format!("{}pr.{}", if p.inv { "!" } else { "" }, COMP[b]))
}

fn compare(op: u8, v: &str) -> String {
    format!("{v} {} 0.0", ["==", "<", ">=", "!="][(op & 3) as usize])
}

fn assign(f: &mut String, cond: Option<String>, target: &str, value: &str) {
    let guard = cond.map_or(String::new(), |c| format!("if ({c}) "));
    let _ = writeln!(f, "        {guard}{target} = {value};");
}

impl Gen<'_> {
    fn temp(&self, reg: u8, rel: bool) -> String {
        format!("t[{}]", index(reg, rel, self.p.flows, self.temps))
    }

    fn source(&self, s: Source) -> String {
        match s {
            Source::Temp(r, rel) => self.temp(r, rel),
            Source::Const(c, rel) => format!("fc[{HEADER} + {}]", index(c, rel, self.p.flows, self.consts)),
            Source::Inline(v) => format!("float4({v:?})"),
        }
    }

    fn mul(&self, a: &str, b: &str) -> String {
        if self.mulz { format!("mulz({a}, {b})") } else { format!("{a} * {b}") }
    }

    /// The swizzled components of an operand, without its modifier.
    fn component(sel: u8, swizzle: u8) -> String {
        match (swizzle, sel) {
            (4, _) => "0.0".into(),
            (5, _) => "0.5".into(),
            (6 | 7, _) => "1.0".into(),
            (3, 3) => "pa".into(),
            (c, 3) => format!("p.{}", COMP[c as usize]),
            (3, s) => format!("a{s}.w"),
            (c, s) => format!("r{s}.{}", COMP[c as usize]),
        }
    }

    fn modify(e: String, m: u8) -> String {
        match m {
            1 => format!("(-{e})"),
            2 => format!("abs({e})"),
            3 => format!("(-abs({e}))"),
            _ => e,
        }
    }

    fn rgb(a: &Arg) -> String {
        let c = a.swizzle.map(|s| Self::component(a.sel, s));
        let e = if a.swizzle.iter().all(|&s| s < 3) && a.sel < 3 {
            format!("r{}.{}", a.sel, a.swizzle.map(|s| COMP[s as usize]).join(""))
        } else if c[0] == c[1] && c[1] == c[2] {
            format!("float3({})", c[0])
        } else {
            format!("float3({})", c.join(", "))
        };
        Self::modify(e, a.modifier)
    }

    fn alpha(a: &Arg) -> String {
        Self::modify(Self::component(a.sel, a.swizzle[0]), a.modifier)
    }

    /// A quad difference: src0 of the left (top) pixel times B plus src0 of
    /// its right (bottom) neighbour.
    fn difference(v: &str, args: &[Arg; 3], b: &str, vertical: bool) -> String {
        let (d, odd) = if vertical { ("dfdy", "y") } else { ("dfdx", "x") };
        let near = format!("({v} - {d}({v}) * float(int(in.position.{odd}) & 1))");
        let far = format!("({near} + {d}({v}))");
        format!("{} * {b} + {}", Self::modify(near, args[0].modifier), Self::modify(far, args[2].modifier))
    }

    fn alu(&self, f: &mut String, a: &Alu, i: &Inst) {
        let mut e = String::new();
        let rgb_wanted = i.wmask & 7 != 0 || a.omask & 7 != 0 || a.result.is_some_and(|r| r.0 == 0);
        let alpha_wanted = i.wmask & 8 != 0 || a.omask & 8 != 0 || a.writes_w || a.result.is_some_and(|r| r.0 == 3) || a.op == 10;
        let dot_wanted = rgb_wanted && matches!(a.op, 1..=3) || alpha_wanted && a.alpha_op == 1;
        for k in 0..3 {
            let _ = writeln!(e, "        float3 c{k} = {};", Self::rgb(&a.args[k]));
            let _ = writeln!(e, "        float s{k} = {};", Self::alpha(&a.alpha_args[k]));
        }
        if dot_wanted {
            let m = |c: &str| self.mul(&format!("c0.{c}"), &format!("c1.{c}"));
            let last = match a.op {
                2 => format!("{} + {}", m("z"), self.mul("s0", "s1")),
                3 => "c2.z".into(),
                _ => m("z"),
            };
            let _ = writeln!(e, "        float dp = {} + {} + {last};", m("x"), m("y"));
        }
        let finish = |v: String, scale: u32, clamp: bool| match (scale, clamp) {
            (7, _) => v,
            (s, false) => format!("omod({v}, {s})"),
            (s, true) => format!("clamp(omod({v}, {s}), 0.0, 1.0)"),
        };
        if alpha_wanted {
            let v = match a.alpha_op {
                0 => format!("{} + s2", self.mul("s0", "s1")),
                1 => "dp".into(),
                2 => "min(s0, s1)".into(),
                3 => "max(s0, s1)".into(),
                5 => "(s2 > 0.5 ? s0 : s1)".into(),
                6 => "(s2 >= 0.0 ? s0 : s1)".into(),
                7 => "fract(s0)".into(),
                8 => "exp2(s0)".into(),
                9 => "log2(s0)".into(),
                10 => "1.0 / s0".into(),
                11 => "rsqrt(s0)".into(),
                12 => "sin(s0 * 6.2831853)".into(),
                13 => "cos(s0 * 6.2831853)".into(),
                14 | 15 => Self::difference("a0.w", &a.alpha_args, "s1", a.alpha_op == 15),
                _ => "0.0".into(),
            };
            let _ = writeln!(e, "        float rw = {v};\n        float ra = {};", finish("rw".into(), a.omod[1], a.clamp[1]));
        }
        if rgb_wanted {
            let v = match a.op {
                0 if self.mulz => "float3(mulz(c0.x, c1.x), mulz(c0.y, c1.y), mulz(c0.z, c1.z)) + c2".into(),
                0 => "c0 * c1 + c2".into(),
                1..=3 => "float3(dp)".into(),
                4 => "min(c0, c1)".into(),
                5 => "max(c0, c1)".into(),
                7 => "select(c1, c0, c2 > 0.5)".into(),
                8 => "select(c1, c0, c2 >= 0.0)".into(),
                9 => "fract(c0)".into(),
                10 => "float3(rw)".into(),
                11 | 12 => Self::difference("r0.xyz", &a.args, "c1", a.op == 12),
                _ => "float3(0.0)".into(),
            };
            let _ = writeln!(e, "        float3 rc = {};", finish(v, a.omod[0], a.clamp[0]));
        }
        let value = |c: usize| if c == 3 { "ra".to_string() } else { format!("rc.{}", COMP[c]) };
        let pred = |c: usize| predicate(if c == 3 { i.alpha_pred } else { i.pred }, c);
        for (c, name) in COMP.iter().enumerate() {
            if i.wmask & 1 << c != 0 {
                let d = if c == 3 { a.alpha_dst } else { a.dst };
                assign(&mut e, pred(c), &format!("{}.{name}", self.temp(d.0, d.1)), &value(c));
            }
            if a.output && a.omask & 1 << c != 0 {
                assign(&mut e, pred(c), &format!("out[{}].{name}", a.target[(c == 3) as usize]), &value(c));
            }
        }
        if a.output && a.writes_w {
            assign(&mut e, pred(3), "depth", "ra");
        }
        if !a.output {
            for (c, name) in COMP.iter().enumerate().filter(|(c, _)| a.omask & 1 << c != 0) {
                assign(&mut e, None, &format!("pr.{name}"), &compare(a.target[(c == 3) as usize], &value(c)));
            }
        }
        if let Some((c, op)) = a.result.filter(|_| self.p.flows) {
            assign(&mut e, None, "ar", &compare(op, &value(c)));
        }
        f.push_str("    {\n");
        let presub = [e.contains("p."), e.contains("pa")];
        for k in 0..3 {
            let needed = |r: char, p: bool| e.contains(&format!("{r}{k}.")) || p && k < 2;
            if needed('r', presub[0]) {
                let _ = writeln!(f, "        float4 r{k} = {};", self.source(a.src[k]));
            }
            if needed('a', presub[1]) {
                let _ = writeln!(f, "        float4 a{k} = {};", self.source(a.alpha_src[k]));
            }
        }
        if presub[0] {
            let _ = writeln!(f, "        float3 p = presub3({}, r0.xyz, r1.xyz);", a.presub[0]);
        }
        if presub[1] {
            let _ = writeln!(f, "        float pa = presub({}, a0.w, a1.w);", a.presub[1]);
        }
        f.push_str(&e);
        f.push_str("    }\n");
    }

    fn tex(&self, f: &mut String, t: &Tex, i: &Inst) {
        let read = |a: &TexAddr| format!("{}.{}", self.temp(a.reg, a.rel), a.swizzle.map(|c| COMP[c as usize]).join(""));
        let pred = |c: usize| predicate(if c == 3 { i.alpha_pred } else { i.pred }, c);
        match t.op {
            tex_op::NOP => {}
            tex_op::KILL => {
                let src = self.temp(t.src.reg, t.src.rel);
                for (c, name) in COMP.iter().enumerate().filter(|(c, _)| i.wmask & 1 << c != 0) {
                    assign(f, pred(c), "killed", &format!("killed || {src}.{name} < 0.0"));
                }
            }
            _ => {
                let op = t.op.min(tex_op::LOD) | (t.unscaled as u32) << 3;
                let bind = format!("u.tex[{}], images, samplers, {}", t.id, read(&t.src));
                let v = if t.op == tex_op::DXDY {
                    format!("sample_tex_grad({bind}, {}.xy, {}.xy, {})", read(&t.grad[0]), read(&t.grad[1]), op & 8 | 1)
                } else {
                    format!("sample_tex({bind}, {op})")
                };
                let _ = writeln!(f, "    {{\n        float4 v = {v};");
                for (c, name) in COMP.iter().enumerate().filter(|(c, _)| i.wmask & 1 << c != 0) {
                    let dst = self.temp(t.dst.reg, t.dst.rel);
                    assign(f, pred(c), &format!("{dst}.{name}"), &format!("v.{}", COMP[t.dst.swizzle[c] as usize]));
                }
                f.push_str("    }\n");
            }
        }
    }

    fn inst(&self, f: &mut String, i: &Inst) {
        match &i.op {
            Op::Alu(a) => self.alu(f, a, i),
            Op::Tex(t) => self.tex(f, t, i),
            Op::Flow(_) => {}
        }
    }

    fn flow(&self, f: &mut String, fl: &Flow, pred: Pred, after: u32) {
        let target = fl.target;
        let want = match fl.func {
            _ if fl.b_else => "true".into(),
            0 => "false".into(),
            0xff => "true".into(),
            func => {
                let p = predicate(pred, 0).unwrap_or("true".into());
                format!("({func}u >> ((ar ? 4 : 0) + ({p} ? 2 : 0) + ((as_type<uint>(fc[8].x) >> {}) & 1))) & 1", fl.boolean)
            }
        };
        let top = STACK - 1;
        let pop = "lp = max(lp - 1, 0); al = lp > 0 ? als[lp - 1] : 0;";
        match fl.op {
            fc_op::LOOP | fc_op::REP => {
                let k = format!("as_type<uint>(fc[{}].{})", fl.int / 4, COMP[fl.int % 4]);
                let (init, step) = if fl.op == fc_op::LOOP { ("int((k >> 8) & 0xff)", "int(k << 8) >> 24") } else { ("al", "0") };
                let _ = writeln!(
                    f,
                    "    {{ uint k = {k};\n        if ((k & 0xff) == 0) pc = {target}u;\n        else {{ int s = min(lp, {top}); cnt[s] = int(k & 0xff); als[s] = {init}; stp[s] = {step}; al = als[s]; lp = s + 1; pc = {after}u; }} }}"
                );
            }
            fc_op::ENDLOOP | fc_op::ENDREP => {
                let _ = writeln!(
                    f,
                    "    {{ int s = max(lp - 1, 0);\n        if (--cnt[s] > 0) {{ als[s] += stp[s]; al = als[s]; pc = {target}u; }}\n        else {{ {pop} pc = {after}u; }} }}"
                );
            }
            fc_op::BREAKLOOP | fc_op::BREAKREP => {
                let _ = writeln!(f, "    if ({want}) {{ {pop} pc = {target}u; }} else pc = {after}u;");
            }
            _ => {
                let taken = match fl.a_op {
                    1 => "{ rp = max(rp - 1, 0); pc = ret[rp]; }".to_string(),
                    2 => format!("{{ ret[min(rp, {top})] = {after}u; rp = min(rp + 1, {STACK}); pc = {target}u; }}"),
                    _ => format!("pc = {target}u;"),
                };
                let _ = writeln!(f, "    if ({want}) {taken} else pc = {after}u;");
            }
        }
        f.push_str("    ar = false;\n");
    }
}
