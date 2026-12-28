//! Vertex programs: decoding, and running them on the CPU.
//!
//! The instruction set and its corner cases follow xemu's vsh-prog.c, which
//! is based on Cxbx-Reloaded's VertexShader.cpp: Copyright (c) 2014 Jannik
//! Vogel, 2012 espes, 2007 David Moore; LGPL version 2 or later.

use crate::context::{ATTRIBUTES, CONSTANTS, PROGRAM_SLOTS};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum Mac {
    Nop,
    Mov,
    Mul,
    Add,
    Mad,
    Dp3,
    Dph,
    Dp4,
    Dst,
    Min,
    Max,
    Slt,
    Sge,
    Arl,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum Ilu {
    Nop,
    Mov,
    Rcp,
    Rcc,
    Rsq,
    Exp,
    Log,
    Lit,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum Bank {
    /// Temporary; 12 is the position output.
    R(u8),
    V(u8),
    /// Constant, and whether the address register is added.
    C(u8, bool),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) struct Src {
    pub bank: Bank,
    pub negate: bool,
    pub swizzle: [u8; 4],
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) enum Dest {
    Output(u8),
    Constant(u8),
}

/// Masks have x in bit 0.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) struct Instr {
    pub mac: Mac,
    pub ilu: Ilu,
    pub a: Src,
    pub b: Src,
    pub c: Src,
    /// Temporary written by the MAC unit.
    pub mac_temp: (u8, u8),
    /// Temporary written by the ILU.
    pub ilu_temp: (u8, u8),
    /// Output or constant, its mask, and whether the ILU feeds it.
    pub dest: Option<(Dest, u8, bool)>,
}

/// Output numbers.
pub(crate) mod out {
    pub const POS: usize = 0;
    pub const D0: usize = 3;
    pub const D1: usize = 4;
    pub const FOG: usize = 5;
    pub const PTS: usize = 6;
    pub const B0: usize = 7;
    pub const B1: usize = 8;
    pub const T0: usize = 9;
    pub const COUNT: usize = 13;
}

fn mask(bits: u32) -> u8 {
    ((bits & 15) as u8).reverse_bits() >> 4
}

pub(crate) fn decode(w: &[u32; 4]) -> Instr {
    let bits = |word: usize, at: u32, n: u32| w[word] >> at & ((1 << n) - 1);
    let mac = match bits(1, 21, 4) {
        1 => Mac::Mov,
        2 => Mac::Mul,
        3 => Mac::Add,
        4 => Mac::Mad,
        5 => Mac::Dp3,
        6 => Mac::Dph,
        7 => Mac::Dp4,
        8 => Mac::Dst,
        9 => Mac::Min,
        10 => Mac::Max,
        11 => Mac::Slt,
        12 => Mac::Sge,
        13 => Mac::Arl,
        _ => Mac::Nop,
    };
    let ilu = match bits(1, 25, 3) {
        0 => Ilu::Nop,
        1 => Ilu::Mov,
        2 => Ilu::Rcp,
        3 => Ilu::Rcc,
        4 => Ilu::Rsq,
        5 => Ilu::Exp,
        6 => Ilu::Log,
        _ => Ilu::Lit,
    };
    let relative = bits(3, 1, 1) != 0;
    let src = |mux: u32, temp: u32, negate: u32, swizzle: u32| Src {
        bank: match mux {
            2 => Bank::V(bits(1, 9, 4) as u8),
            3 => Bank::C(bits(1, 13, 8) as u8, relative),
            _ => Bank::R(temp as u8),
        },
        negate: negate != 0,
        swizzle: std::array::from_fn(|i| (swizzle >> (6 - 2 * i) & 3) as u8),
    };
    let a = src(bits(2, 26, 2), bits(2, 28, 4), bits(1, 8, 1), bits(1, 0, 8));
    let b = src(bits(2, 11, 2), bits(2, 13, 4), bits(2, 25, 1), bits(2, 17, 8));
    let c = src(bits(3, 28, 2), bits(2, 0, 2) << 2 | bits(3, 30, 2), bits(2, 10, 1), bits(2, 2, 8));

    let temp = bits(3, 20, 4) as u8;
    let mut mac_temp = (temp, mask(bits(3, 24, 4)));
    let mut ilu_temp = (temp, mask(bits(3, 16, 4)));
    if mac != Mac::Nop && ilu != Ilu::Nop {
        // In a pair the ILU can only write R1, and the MAC unit cannot.
        ilu_temp.0 = 1;
        if temp == 1 {
            mac_temp.1 = 0;
        }
    }
    if matches!(mac, Mac::Nop | Mac::Arl) {
        mac_temp.1 = 0;
    }
    if ilu == Ilu::Nop {
        ilu_temp.1 = 0;
    }
    let from_ilu = bits(3, 2, 1) != 0;
    let out_mask = mask(bits(3, 12, 4));
    let runs = if from_ilu { ilu != Ilu::Nop } else { !matches!(mac, Mac::Nop | Mac::Arl) };
    let address = bits(3, 3, 8) as u8;
    let dest = if bits(3, 11, 1) != 0 { Dest::Output(address & 15) } else { Dest::Constant(address) };
    let dest = (runs && out_mask != 0).then_some((dest, out_mask, from_ilu));
    Instr { mac, ilu, a, b, c, mac_temp, ilu_temp, dest }
}

/// The program from its start slot to the instruction with the final bit.
pub(crate) fn program(slots: &[[u32; 4]], start: u32) -> Vec<Instr> {
    let mut out = Vec::new();
    for slot in slots.iter().take(PROGRAM_SLOTS).skip(start as usize) {
        out.push(decode(slot));
        if slot[3] & 1 != 0 {
            break;
        }
    }
    out
}

pub(crate) type V4 = [f32; 4];

/// Anything times zero is zero, also infinity.
pub(crate) fn mul(a: f32, b: f32) -> f32 {
    if a == 0.0 || b == 0.0 { 0.0 } else { a * b }
}

pub(crate) fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).fold(0.0, |sum, (a, b)| sum + mul(*a, *b))
}

/// Keeps a divisor within 2^-64 and 2^64 of zero, on its side.
pub(crate) fn away_from_zero(v: f32) -> f32 {
    let (min, max) = (f32::from_bits(0x1f80_0000), f32::from_bits(0x5f80_0000));
    if v.is_sign_negative() { v.max(-max).min(-min) } else { v.min(max).max(min) }
}

pub(crate) fn ilu(op: Ilu, c: V4) -> V4 {
    let x = c[0];
    match op {
        Ilu::Nop => [0.0; 4],
        Ilu::Mov => c,
        Ilu::Rcp => [1.0 / x; 4],
        Ilu::Rcc => [away_from_zero(1.0 / x); 4],
        Ilu::Rsq => [if x.is_infinite() { 0.0 } else { 1.0 / x.abs().sqrt() }; 4],
        Ilu::Exp => [x.floor().exp2(), x - x.floor(), x.exp2(), 1.0],
        Ilu::Log if x == 0.0 => [f32::NEG_INFINITY, 1.0, f32::NEG_INFINITY, 1.0],
        Ilu::Log => {
            let l = x.abs().log2();
            [l.floor(), x.abs() / l.floor().exp2(), l, 1.0]
        }
        Ilu::Lit => {
            let limit = 128.0 - 1.0 / 256.0;
            let power = c[3].clamp(-limit, limit);
            let specular = if x > 0.0 { mul(power, c[1].max(0.0).log2()).exp2() } else { 0.0 };
            [1.0, x.max(0.0), specular, 1.0]
        }
    }
}

pub(crate) fn mac(op: Mac, a: V4, b: V4, c: V4) -> V4 {
    let each = |f: &dyn Fn(usize) -> f32| std::array::from_fn(f);
    match op {
        Mac::Nop | Mac::Arl => [0.0; 4],
        Mac::Mov => a,
        Mac::Mul => each(&|i| mul(a[i], b[i])),
        Mac::Add => each(&|i| a[i] + c[i]),
        Mac::Mad => each(&|i| mul(a[i], b[i]) + c[i]),
        Mac::Dp3 => [dot(&a[..3], &b[..3]); 4],
        Mac::Dph => [dot(&a[..3], &b[..3]) + b[3]; 4],
        Mac::Dp4 => [dot(&a, &b); 4],
        Mac::Dst => [1.0, mul(a[1], b[1]), a[2], b[3]],
        Mac::Min => each(&|i| if a[i] < b[i] { a[i] } else { b[i] }),
        Mac::Max => each(&|i| if a[i] >= b[i] { a[i] } else { b[i] }),
        Mac::Slt => each(&|i| (a[i] < b[i]) as u32 as f32),
        Mac::Sge => each(&|i| (a[i] >= b[i]) as u32 as f32),
    }
}

/// Runs a program. Constant writes go to `constants` when it has them.
pub(crate) fn run(program: &[Instr], v: &[V4; ATTRIBUTES], constants: &mut [V4]) -> [V4; out::COUNT] {
    let mut r = [[0.0; 4]; 13];
    let mut o = [[0.0, 0.0, 0.0, 1.0]; out::COUNT];
    let mut a0 = 0i32;
    for i in program {
        let read = |s: &Src| -> V4 {
            let value = match s.bank {
                Bank::R(12) => o[out::POS],
                Bank::R(n) => r[(n as usize).min(12)],
                Bank::V(n) => v[n as usize],
                Bank::C(n, relative) => {
                    let row = n as i32 + if relative { a0 } else { 0 };
                    if (0..CONSTANTS as i32).contains(&row) { constants[row as usize] } else { [0.0; 4] }
                }
            };
            let value = s.swizzle.map(|c| value[c as usize]);
            if s.negate { value.map(|x| -x) } else { value }
        };
        let (a, b, c) = (read(&i.a), read(&i.b), read(&i.c));
        let from_mac = mac(i.mac, a, b, c);
        let from_ilu = ilu(i.ilu, c);
        if i.mac == Mac::Arl {
            a0 = (a[0] + 0.001).floor() as i32;
        }
        let write = |to: &mut V4, mask: u8, value: &V4| {
            for (n, to) in to.iter_mut().enumerate() {
                if mask & 1 << n != 0 {
                    *to = value[n];
                }
            }
        };
        write(&mut r[(i.mac_temp.0 as usize).min(12)], i.mac_temp.1, &from_mac);
        write(&mut r[(i.ilu_temp.0 as usize).min(12)], i.ilu_temp.1, &from_ilu);
        if let Some((dest, mask, ilu)) = i.dest {
            let value = if ilu { from_ilu } else { from_mac };
            match dest {
                Dest::Constant(n) => {
                    if let Some(c) = constants.get_mut(n as usize) {
                        write(c, mask, &value);
                    }
                }
                // Fog takes the first component written.
                Dest::Output(5) => o[out::FOG] = [value[mask.trailing_zeros() as usize]; 4],
                Dest::Output(n) if (n as usize) < out::COUNT => write(&mut o[n as usize], mask, &value),
                Dest::Output(_) => {}
            }
        }
    }
    o
}

/// Assembles instructions for tests.
#[cfg(test)]
pub(crate) mod asm {
    pub const X: u32 = 8;
    pub const Y: u32 = 4;
    pub const Z: u32 = 2;
    pub const W: u32 = 1;
    pub const XYZW: u32 = 15;

    #[derive(Clone, Copy)]
    pub enum S {
        R(u32),
        V(u32),
        C(u32),
    }

    fn parts(s: S) -> (u32, u32) {
        match s {
            S::R(n) => (1, n),
            S::V(_) => (2, 0),
            S::C(_) => (3, 0),
        }
    }

    const IDENTITY: u32 = 0x1b;

    /// `op` is the MAC and ILU number, `out` and `temp` a register and mask.
    pub fn op(op: (u32, u32), a: S, b: S, c: S, out: (u32, u32), temp: (u32, u32)) -> [u32; 4] {
        let mut w = [0u32; 4];
        w[1] = op.1 << 25 | op.0 << 21 | IDENTITY;
        for s in [a, b, c] {
            match s {
                S::V(n) => w[1] |= n << 9,
                S::C(n) => w[1] |= n << 13,
                S::R(_) => {}
            }
        }
        let ((am, ar), (bm, br), (cm, cr)) = (parts(a), parts(b), parts(c));
        w[2] = ar << 28 | am << 26 | IDENTITY << 17 | br << 13 | bm << 11 | IDENTITY << 2 | cr >> 2;
        let ilu = (op.0 == 0) as u32;
        w[3] = (cr & 3) << 30 | cm << 28 | temp.0 << 20 | out.1 << 12 | 1 << 11 | out.0 << 3 | ilu << 2;
        w[3] |= if ilu != 0 { temp.1 << 16 } else { temp.1 << 24 };
        w
    }

    pub fn end(mut program: Vec<[u32; 4]>) -> Vec<[u32; 4]> {
        program.last_mut().unwrap()[3] |= 1;
        program
    }
}

#[cfg(test)]
mod tests {
    use super::asm::*;
    use super::*;

    const NONE: (u32, u32) = (0, 0);

    fn run_with(program: Vec<[u32; 4]>, v0: V4, c0: V4) -> [V4; out::COUNT] {
        let mut v = [[0.0; 4]; 16];
        v[0] = v0;
        let mut c = vec![[0.0; 4]; CONSTANTS];
        c[0] = c0;
        run(&super::program(&end(program), 0), &v, &mut c)
    }

    #[test]
    fn dot_product_writes_only_the_masked_component() {
        let o = run_with(vec![op((7, 0), S::V(0), S::C(0), S::R(0), (3, Y), NONE)], [1.0, 2.0, 3.0, 4.0], [1.0; 4]);
        assert_eq!(o[out::D0], [0.0, 10.0, 0.0, 1.0]);
    }

    #[test]
    fn lit_raises_zero_to_the_power_of_zero_as_one() {
        assert_eq!(ilu(Ilu::Lit, [1.0, 0.0, 0.0, 0.0]), [1.0, 1.0, 1.0, 1.0]);
    }

    #[test]
    fn zero_times_infinity_is_zero() {
        let o = run_with(vec![op((2, 0), S::V(0), S::C(0), S::R(0), (3, XYZW), NONE)], [0.0, 1.0, 2.0, 0.0], [f32::INFINITY; 4]);
        assert_eq!(o[out::D0], [0.0, f32::INFINITY, f32::INFINITY, 0.0]);
    }

    #[test]
    fn a_program_ends_at_its_final_bit() {
        let mov = |out| op((1, 0), S::V(0), S::R(0), S::R(0), (out, XYZW), NONE);
        let mut slots = end(vec![mov(3)]);
        slots.push(mov(4));
        assert_eq!(program(&slots, 0).len(), 1);
    }

    #[test]
    fn register_twelve_reads_the_position_back() {
        let o = run_with(
            vec![
                op((1, 0), S::V(0), S::R(0), S::R(0), (0, XYZW), NONE),
                op((3, 0), S::R(12), S::R(0), S::R(12), (9, XYZW), NONE),
            ],
            [1.0, 2.0, 3.0, 4.0],
            [0.0; 4],
        );
        assert_eq!(o[out::T0], [2.0, 4.0, 6.0, 8.0]);
    }

    #[test]
    fn paired_instructions_write_the_scalar_result_to_r1() {
        let mut pair = op((1, 2), S::V(0), S::R(0), S::V(0), (0, 0), (5, XYZW));
        pair[3] |= XYZW << 16;
        let o = run_with(
            vec![
                pair,
                op((1, 0), S::R(1), S::R(0), S::R(0), (9, XYZW), NONE),
                op((1, 0), S::R(5), S::R(0), S::R(0), (10, XYZW), NONE),
            ],
            [4.0, 2.0, 3.0, 4.0],
            [0.0; 4],
        );
        assert_eq!(o[out::T0], [0.25; 4]);
        assert_eq!(o[out::T0 + 1], [4.0, 2.0, 3.0, 4.0]);
    }

    #[test]
    fn lit_gives_a_specular_power() {
        let o = run_with(vec![op((0, 7), S::R(0), S::R(0), S::V(0), (3, XYZW), NONE)], [0.5, 0.25, 0.0, 2.0], [0.0; 4]);
        assert_eq!(o[out::D0], [1.0, 0.5, 0.0625, 1.0]);
    }
}
