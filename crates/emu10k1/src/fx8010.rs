//! The FX8010 DSP: 512 instructions that run once per sample over a file of
//! 32-bit registers, with delay lines in TRAM.
//!
//! The instruction set follows Linux's emu10k1 driver and Daniel Bertrand's
//! as10k1 manual. LOG and EXP follow his public domain explog.c.

use snapshot::Snap;
use sound::DmaMemory;

/// Register numbers as the microcode has them.
const FXBUS: usize = 0x00;
const EXTOUT: usize = 0x20;
const CONSTANTS: usize = 0x40;
const ACCU: usize = 0x56;
const CCR: usize = 0x57;
const NOISE: usize = 0x58;
const IRQ: usize = 0x5a;
const DBAC: usize = 0x5b;
/// An address without a register, for writes that must not have an effect.
const SINK: usize = 0xff;
const GPR: usize = 0x100;
const TRAM_DATA: usize = 0x200;
const TRAM_ADDR: usize = 0x300;
const REGS: usize = 0x400;
pub const PROGRAM: usize = 512;

const INTERNAL_LINES: usize = 0x80;
const LINES: usize = 0xa0;
const INTERNAL_SAMPLES: u32 = 0x2000;

const READ: u32 = 1 << 20;
const WRITE: u32 = 1 << 21;
const CLEAR: u32 = 1 << 23;

mod cc {
    pub const NORMALIZED: u32 = 0x01;
    pub const BORROW: u32 = 0x02;
    pub const MINUS: u32 = 0x04;
    pub const ZERO: u32 = 0x08;
    pub const SATURATED: u32 = 0x10;
}

const CONSTANT: [u32; 22] = [
    0,
    1,
    2,
    3,
    4,
    8,
    0x10,
    0x20,
    0x100,
    0x1_0000,
    0x8_0000,
    0x1000_0000,
    0x2000_0000,
    0x4000_0000,
    0x8000_0000,
    0x7fff_ffff,
    0xffff_ffff,
    0xffff_fffe,
    0xc000_0000,
    0x4f1b_bcdc,
    0x5a7e_f9db,
    0x0010_0000,
];

#[derive(Clone, Copy, Default)]
struct Op {
    code: u8,
    /// A is the accumulator with all its bits.
    from_acc: bool,
    /// Whether the next instruction can see this one's condition codes.
    sets_cc: bool,
    r: u16,
    a: u16,
    x: u16,
    y: u16,
}

#[derive(Snap)]
pub struct Fx8010 {
    regs: [i32; REGS],
    microcode: [u32; PROGRAM * 2],
    /// The high part of each TRAM address register, which the program cannot see.
    line_ops: [u32; LINES],
    internal: Vec<i32>,
    /// TRAM's address counter, which falls by one per sample.
    counter: u32,
    accumulator: i128,
    noise: u32,
    irq: bool,
    #[snap(skip)]
    decoded: Decoded,
}

#[derive(Default)]
struct Decoded {
    valid: bool,
    ops: Vec<Op>,
    /// Bit n: the program writes output n, so no bus goes there by itself.
    outputs: u32,
    lines: Vec<usize>,
}

impl Default for Fx8010 {
    fn default() -> Self {
        let mut regs = [0; REGS];
        for (r, c) in regs[CONSTANTS..].iter_mut().zip(CONSTANT) {
            *r = c as i32;
        }
        Fx8010 {
            regs,
            microcode: [0; PROGRAM * 2],
            line_ops: [0; LINES],
            internal: vec![0; INTERNAL_SAMPLES as usize],
            counter: 0,
            accumulator: 0,
            noise: 0x1234_5678,
            irq: false,
            decoded: Decoded::default(),
        }
    }
}

/// External TRAM: a ring of `samples` compressed ones in guest memory.
pub struct ExternalTram<'a> {
    pub mem: &'a mut dyn DmaMemory,
    pub base: u32,
    pub samples: u32,
}

fn saturate(v: i128) -> i32 {
    v.clamp(i32::MIN as i128, i32::MAX as i128) as i32
}

/// Splits a logarithm's operand: how many exponent bits a largest exponent of `max` takes.
fn exponent_bits(max: u32) -> u32 {
    match max {
        16.. => 5,
        8..16 => 4,
        4..8 => 3,
        _ => 2,
    }
}

fn with_sign(v: u32, negative: bool, control: u32) -> i32 {
    let complement = match control & 3 {
        0 => negative,
        1 => false,
        2 => true,
        _ => !negative,
    };
    (if complement { !v } else { v }) as i32
}

fn log(a: i32, max: u32, control: u32) -> i32 {
    let max = (max & 0x1f).max(2);
    let mut v = (if a < 0 { !a } else { a }) as u32;
    let mut exponent = max + 1;
    while v != 0 && v < 0x8000_0000 && exponent > 0 {
        v <<= 1;
        exponent -= 1;
    }
    if v == 0 {
        exponent = 0;
    } else if exponent > 0 {
        v <<= 1;
    }
    let bits = exponent_bits(max);
    with_sign(v >> (bits + 1) | exponent << (31 - bits), a < 0, control)
}

fn exp(a: i32, max: u32, control: u32) -> i32 {
    let max = (max & 0x1f).max(2);
    let v = (if a < 0 { !a } else { a }) as u32;
    let bits = exponent_bits(max);
    let mut exponent = v >> (31 - bits);
    let mut mantissa = v << bits;
    if exponent != 0 {
        mantissa |= 0x8000_0000;
        exponent -= 1;
    } else {
        mantissa &= 0x7fff_ffff;
    }
    with_sign(mantissa >> max.saturating_sub(exponent).min(31), a < 0, control)
}

/// TRAM keeps a sign, a 3-bit exponent and 12 bits of mantissa in 16 bits.
fn compress(v: i32) -> i16 {
    (log(v, 7, 0) >> 16) as i16
}

fn expand(v: i16) -> i32 {
    exp((v as i32) << 16 | if v < 0 { 0xffff } else { 0 }, 7, 0)
}

/// Whether SKIP jumps: `test` picks flags that must be set or clear in three groups.
fn skips(flags: u32, test: u32) -> bool {
    let all = |g: u32| {
        let g = test >> (10 * g) & 0x3ff;
        g != 0 && flags & g & 0x1f == g & 0x1f && !flags & g >> 5 == g >> 5
    };
    let any = |g: u32| {
        let g = test >> (10 * g) & 0x3ff;
        flags & g & 0x1f != 0 || !flags & g >> 5 != 0
    };
    match test >> 30 {
        0 => all(0) || all(1) || all(2),
        1 => any(0) && any(1) && any(2),
        2 => all(0) || all(1) || any(2),
        _ => any(0) && any(1) && all(2),
    }
}

impl Fx8010 {
    /// Host access to registers from GPR 0x100 up, or to the microcode from 0x400.
    pub fn read(&self, r: usize) -> u32 {
        match r {
            0x400.. => self.microcode[r & 0x3ff],
            TRAM_ADDR..REGS => (self.regs[r] as u32 >> 11 & 0xf_ffff) | self.line_ops.get(r - TRAM_ADDR).copied().unwrap_or(0),
            TRAM_DATA..TRAM_ADDR => self.regs[r] as u32 >> 12,
            _ => self.regs[r] as u32,
        }
    }

    pub fn write(&mut self, r: usize, v: u32) {
        match r {
            0x400.. => {
                self.microcode[r & 0x3ff] = v;
                self.decoded.valid = false;
            }
            TRAM_ADDR..REGS => {
                self.regs[r] = ((v & 0xf_ffff) << 11) as i32;
                if let Some(op) = self.line_ops.get_mut(r - TRAM_ADDR) {
                    *op = v & 0x00f0_0000;
                }
                self.decoded.valid = false;
            }
            TRAM_DATA..TRAM_ADDR => self.regs[r] = (v << 12) as i32,
            GPR..TRAM_DATA => self.regs[r] = v as i32,
            _ => {}
        }
    }

    pub fn zero_counter(&mut self) {
        self.counter = 0;
    }

    /// Whether the program raised its interrupt since the last call.
    pub fn take_irq(&mut self) -> bool {
        std::mem::take(&mut self.irq)
    }

    pub fn bus(&mut self) -> &mut [i32] {
        &mut self.regs[FXBUS..FXBUS + 16]
    }

    /// The 16 outputs and the 16 that only the host can record.
    pub fn outputs(&self) -> &[i32] {
        &self.regs[EXTOUT..EXTOUT + 32]
    }

    /// Instructions up to the last that does something.
    pub fn program_len(&self) -> usize {
        self.decoded.ops.len()
    }

    fn decode(&mut self) {
        let mut ops: Vec<Op> = self
            .microcode
            .as_chunks()
            .0
            .iter()
            .map(|w: &[u32; 2]| Op {
                code: (w[1] >> 20 & 0xf) as u8,
                from_acc: (w[1] & 0x3ff) as usize == ACCU,
                sets_cc: false,
                r: (w[1] >> 10 & 0x3ff) as u16,
                a: (w[1] & 0x3ff) as u16,
                x: (w[0] >> 10 & 0x3ff) as u16,
                y: (w[0] & 0x3ff) as u16,
            })
            .collect();
        let constant = |r: u16| (CONSTANTS..CONSTANTS + CONSTANT.len()).contains(&(r as usize));
        let len = ops.iter().rposition(|o| o.code == 0xf || !constant(o.r)).map_or(0, |n| n + 1);
        ops.truncate(len);
        let reads_cc: Vec<bool> = ops.iter().map(|o| o.code == 0xf || [o.a, o.x, o.y].contains(&(CCR as u16))).collect();
        // After a skip any instruction can come next, so then all of them keep their codes.
        let skips = ops.iter().any(|o| o.code == 0xf);
        let skipped_to = skips && ops.iter().zip(&reads_cc).any(|(o, r)| *r && o.code != 0xf);
        for (i, o) in ops.iter_mut().enumerate() {
            o.sets_cc = skipped_to || reads_cc.get(i + 1).copied().unwrap_or(false);
        }
        let outputs = (0..32).fold(0, |m, n| m | (ops.iter().any(|o| o.r as usize == EXTOUT + n) as u32) << n);
        for o in ops.iter_mut().filter(|o| (CONSTANTS..=CCR).contains(&(o.r as usize)) || (o.r as usize) < EXTOUT) {
            o.r = SINK as u16;
        }
        self.decoded = Decoded {
            valid: true,
            outputs,
            lines: (0..LINES).filter(|&n| self.line_ops[n] & (READ | WRITE | CLEAR) != 0).collect(),
            ops,
        };
    }

    /// Lets `samples` go by without running the program.
    pub fn rest(&mut self, samples: u32) {
        self.counter = self.counter.wrapping_sub(samples) & 0xf_ffff;
    }

    /// Runs the program for one sample over what is on the buses.
    pub fn run(&mut self, tram: &mut ExternalTram) {
        if !self.decoded.valid {
            self.decode();
        }
        self.noise = self.noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        self.regs[NOISE] = self.noise as i32;
        self.regs[NOISE + 1] = self.noise.rotate_left(13) as i32;
        self.regs[DBAC] = (self.counter << 11) as i32;
        self.execute();
        for n in (0..32).filter(|n| self.decoded.outputs >> n & 1 == 0) {
            self.regs[EXTOUT + n] = self.regs[FXBUS + n];
        }
        if std::mem::take(&mut self.regs[IRQ]) < 0 {
            self.irq = true;
        }
        self.move_tram(tram);
    }

    fn move_tram(&mut self, tram: &mut ExternalTram) {
        for &n in &self.decoded.lines {
            let at = (self.regs[TRAM_ADDR + n] as u32 >> 11).wrapping_add(self.counter);
            let data = TRAM_DATA + n;
            let op = self.line_ops[n];
            let write = if op & CLEAR != 0 { Some(0) } else { (op & WRITE != 0).then_some(self.regs[data]) };
            if n < INTERNAL_LINES {
                let cell = &mut self.internal[(at % INTERNAL_SAMPLES) as usize];
                if op & READ != 0 {
                    self.regs[data] = *cell;
                }
                if let Some(v) = write {
                    *cell = expand(compress(v));
                }
            } else if tram.samples != 0 {
                let at = tram.base.wrapping_add(at % tram.samples * 2);
                if op & READ != 0 {
                    let mut b = [0; 2];
                    tram.mem.read_phys(at, &mut b);
                    self.regs[data] = expand(i16::from_le_bytes(b));
                }
                if let Some(v) = write {
                    tram.mem.write_phys(at, &compress(v).to_le_bytes());
                }
            }
        }
        self.counter = self.counter.wrapping_sub(1) & 0xf_ffff;
    }

    fn execute(&mut self) {
        let regs = &mut self.regs;
        let mut acc = self.accumulator;
        let ops = &self.decoded.ops[..];
        let mut pc = 0;
        while let Some(&op) = ops.get(pc) {
            pc += 1;
            let a = regs[op.a as usize & (REGS - 1)];
            let x = regs[op.x as usize & (REGS - 1)];
            let y = regs[op.y as usize & (REGS - 1)];
            let product = x as i64 * y as i64;
            // The exact result where overflow counts, and what goes to R.
            let (exact, r) = match op.code {
                0x0..=0x3 => {
                    let product = if op.code & 1 == 0 { product } else { -product };
                    let sum = if op.from_acc {
                        acc += product as i128;
                        acc >> 31
                    } else {
                        let sum = ((a as i64) << 31) + product;
                        acc = sum as i128;
                        (sum >> 31) as i128
                    };
                    (sum, if op.code < 2 { saturate(sum) } else { sum as i32 })
                }
                0x4 | 0x5 => {
                    acc = if op.from_acc { acc } else { a as i128 } + product as i128;
                    (acc, if op.code == 4 { saturate(acc) } else { acc as i32 & i32::MAX })
                }
                0x6 => {
                    let sum = if op.from_acc { acc >> 31 } else { a as i128 } + x as i128 + y as i128;
                    acc = sum << 31;
                    (sum, saturate(sum))
                }
                0x7 => {
                    let r = if op.from_acc { saturate(acc >> 31) } else { a };
                    acc += product as i128;
                    (r as i128, r)
                }
                0xf => {
                    let flags = a as u32;
                    regs[op.r as usize & (REGS - 1)] = regs[CCR];
                    if skips(flags, x as u32) {
                        pc += y as u32 as usize & 0x3ff;
                    }
                    continue;
                }
                code => {
                    let r = match code {
                        0x8 => (a & x) ^ y,
                        0x9 => if a >= y { x } else { !x },
                        0xa => if a >= y { x } else { y },
                        0xb => if a < y { x } else { y },
                        0xc => log(a, x as u32, y as u32),
                        0xd => exp(a, x as u32, y as u32),
                        _ => {
                            acc = ((a as i128) << 31) + x as i128 * (y as i128 - a as i128);
                            saturate(acc >> 31)
                        }
                    };
                    if code != 0xe {
                        acc = (r as i128) << 31;
                    }
                    (r as i128, r)
                }
            };
            if op.sets_cc {
                let borrow = matches!(op.code, 0x9..=0xb) && a < y;
                let flags = [
                    (cc::ZERO, r == 0),
                    (cc::MINUS, r < 0),
                    (cc::NORMALIZED, (r ^ r << 1) < 0),
                    (cc::BORROW, borrow),
                    (cc::SATURATED, exact != r as i128),
                ];
                regs[CCR] = flags.iter().filter(|f| f.1).fold(0, |c, f| c | f.0) as i32;
            }
            regs[op.r as usize & (REGS - 1)] = r;
        }
        self.accumulator = acc;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MACS: u32 = 0;
    const MACMV: u32 = 7;
    const SKIP: u32 = 15;
    const C0: usize = 0x40;
    const HALF: usize = 0x4d;
    const G0: usize = 0x100;

    struct Ram(Vec<u8>);

    impl DmaMemory for Ram {
        fn read_phys(&mut self, addr: u32, buf: &mut [u8]) {
            buf.copy_from_slice(&self.0[addr as usize..][..buf.len()]);
        }
        fn write_phys(&mut self, addr: u32, buf: &[u8]) {
            self.0[addr as usize..][..buf.len()].copy_from_slice(buf);
        }
    }

    fn load(program: &[(u32, usize, usize, usize, usize)]) -> Fx8010 {
        let mut f = Fx8010::default();
        for n in 0..PROGRAM {
            let (op, r, a, x, y) = program.get(n).copied().unwrap_or((6, C0, C0, C0, C0));
            f.write(0x400 + 2 * n, (x << 10 | y) as u32);
            f.write(0x401 + 2 * n, op << 20 | (r << 10 | a) as u32);
        }
        f
    }

    fn step(f: &mut Fx8010) {
        f.run(&mut ExternalTram { mem: &mut Ram(vec![]), base: 0, samples: 0 });
    }

    /// Runs one instruction on A, X and Y and gives back R.
    fn one(op: u32, a: i32, x: i32, y: i32) -> i32 {
        let mut f = load(&[(op, G0, G0 + 1, G0 + 2, G0 + 3)]);
        for (n, v) in [a, x, y].into_iter().enumerate() {
            f.write(G0 + 1 + n, v as u32);
        }
        step(&mut f);
        f.read(G0) as i32
    }

    #[test]
    fn arithmetic_saturates_or_wraps_as_each_instruction_has_it() {
        let max = i32::MAX;
        assert_eq!(one(0, 1000, 0x4000_0000, 600), 1300, "MACS");
        assert_eq!(one(0, max, 0x4000_0000, 600), max, "MACS saturates");
        assert_eq!(one(1, 1000, 0x4000_0000, 600), 700, "MACS1");
        assert_eq!(one(2, max, 0x4000_0000, 2), i32::MIN, "MACW wraps");
        assert_eq!(one(4, 7, 6, 5), 37, "MACINTS");
        assert_eq!(one(4, 0, max, 5), max, "MACINTS saturates");
        assert_eq!(one(5, 1, max, 1), 0, "MACINTW wraps without a sign");
        assert_eq!(one(6, 1, 2, -7), -4, "ACC3");
        assert_eq!(one(6, max, max, 1), max, "ACC3 saturates");
        assert_eq!(one(0xe, 100, 0x4000_0000, 300), 200, "INTERP");
    }

    #[test]
    fn logic_instructions_choose_by_comparing() {
        assert_eq!(one(8, 0b1100, 0b1010, 0b0001), 0b1001, "ANDXOR");
        assert_eq!([one(9, 5, 3, 5), one(9, 4, 3, 5)], [3, !3], "TSTNEG");
        assert_eq!([one(10, 5, 3, 4), one(10, 3, 3, 4)], [3, 4], "LIMITGE");
        assert_eq!([one(11, 5, 3, 4), one(11, 3, 3, 4)], [4, 3], "LIMITLT");
    }

    #[test]
    fn exp_undoes_log() {
        for max in [2, 7, 15, 31] {
            for v in [0, 1 << 20, 0x1234_5678, i32::MAX, -(1 << 24), i32::MIN] {
                let back = one(0xd, one(0xc, v, max, 0), max, 0);
                assert!((back as i64 - v as i64).abs() < 1 << 8, "{v:x} with {max} came back as {back:x}");
            }
        }
    }

    #[test]
    fn log_gives_the_values_of_the_as10k1_manual() {
        for (linear, log) in [(0x4000_4000, 0x7000_1000), (0x1000_1000, 0x5000_1000), (0x0100_0100, 0x1000_1000), (0x0080_0080, 0x0800_0800)] {
            assert_eq!(one(0xc, linear, 7, 0), log);
        }
    }

    #[test]
    fn macmv_shifts_a_delay_line_and_sums_its_taps() {
        let mut f = load(&[
            (MACS, C0, C0, C0, C0),
            (MACMV, G0 + 1, G0, G0 + 1, HALF),
            (MACMV, G0, FXBUS, G0, HALF),
            (MACS, EXTOUT, ACCU, FXBUS, HALF),
        ]);
        let heard: Vec<i32> = [800, 0, 0, 0]
            .into_iter()
            .map(|v| {
                f.bus()[0] = v;
                step(&mut f);
                f.outputs()[0]
            })
            .collect();
        assert_eq!(heard, [400, 400, 400, 0]);
    }

    #[test]
    fn skip_jumps_over_instructions_when_its_flags_match() {
        let program = [(6, G0, G0 + 1, C0, C0), (SKIP, 0x57, 0x57, G0 + 2, 0x41), (6, EXTOUT, C0, C0, 0x44), (6, EXTOUT + 1, C0, C0, 0x44)];
        let mut f = load(&program);
        f.write(G0 + 2, cc::ZERO);
        for (v, heard) in [(5, [4, 4]), (0, [9, 4])] {
            f.write(G0 + 1, v);
            f.regs[EXTOUT] = 9;
            step(&mut f);
            assert_eq!(f.outputs()[..2], heard, "{v}");
        }
    }

    #[test]
    fn a_bus_reaches_the_output_of_its_number_unless_the_program_writes_it() {
        let mut f = load(&[(6, EXTOUT, C0, C0, 0x44)]);
        f.bus()[..2].copy_from_slice(&[77, 88]);
        step(&mut f);
        assert_eq!(f.outputs()[..2], [4, 88]);
    }

    #[test]
    fn tram_delays_by_the_distance_between_its_lines() {
        for external in [false, true] {
            let mut ram = Ram(vec![0; 0x8000]);
            let (write, read) = if external { (0x80, 0x81) } else { (0, 1) };
            let mut f = load(&[(6, TRAM_DATA + write, FXBUS, C0, C0), (6, EXTOUT, TRAM_DATA + read, C0, C0)]);
            f.write(TRAM_ADDR + write, WRITE | 0x10);
            f.write(TRAM_ADDR + read, READ | 0x1a);
            let mut heard = Vec::new();
            for n in 0..20 {
                f.bus()[0] = if n == 0 { 0x1000_0000 } else { 0 };
                f.run(&mut ExternalTram { mem: &mut ram, base: 0x2000, samples: 0x2000 });
                heard.push(f.outputs()[0]);
            }
            let at = heard.iter().position(|&v| v != 0);
            assert_eq!((at, heard[11]), (Some(11), 0x1000_0000), "external: {external}");
        }
    }

    #[test]
    fn a_program_raises_the_interrupt_by_writing_its_register() {
        let mut f = load(&[(6, IRQ, C0, C0, 0x4e)]);
        step(&mut f);
        assert!(f.take_irq());
        assert!(!f.take_irq());
    }
}
