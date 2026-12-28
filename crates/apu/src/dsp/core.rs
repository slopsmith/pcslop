//! The DSP56300's registers and what each decoded instruction does to them.

use super::decode::{Alu, AluOp, BitOp, By, Ea, Field, Move, Op, Place, Space, Target, XyHalf, decode};
use super::{Bus, Memory, reg};
use snapshot::Snap;

#[cfg(test)]
mod tests;

const PERIPHERALS: u32 = 0xff_ff80;
const WORD: u32 = 0xff_ffff;
const M56: u64 = (1 << 56) - 1;

mod sr {
    pub const C: u32 = 1 << 0;
    pub const V: u32 = 1 << 1;
    pub const Z: u32 = 1 << 2;
    pub const N: u32 = 1 << 3;
    pub const U: u32 = 1 << 4;
    pub const E: u32 = 1 << 5;
    pub const L: u32 = 1 << 6;
    pub const S: u32 = 1 << 7;
    /// Scaling mode, two bits.
    pub const SCALE_SHIFT: u32 = 10;
    pub const SCALE: u32 = 3 << SCALE_SHIFT;
    pub const LF: u32 = 1 << 15;
    pub const FV: u32 = 1 << 16;
    /// Arithmetic saturation.
    pub const SM: u32 = 1 << 20;
    /// Two's complement rounding, not convergent.
    pub const RM: u32 = 1 << 21;
    pub const WRITABLE: u32 = 0xfb_efff;
}

/// What runs an instruction, like [`Core::execute`].
pub type Handler = fn(&mut Core, &Op, u32, &mut dyn Bus) -> bool;

/// ALU operations with handlers of their own.
const COMMON: [AluOp; 9] =
    [AluOp::None, AluOp::Mpy, AluOp::Mpyr, AluOp::Mac, AluOp::Macr, AluOp::Add, AluOp::Sub, AluOp::Tfr, AluOp::Clr];

/// Moves with handlers of their own, most of them through `(Rn)+`.
mod with {
    pub const NOTHING: usize = 0;
    pub const LOAD_X: usize = 1;
    pub const LOAD_Y: usize = 2;
    pub const STORE_X: usize = 3;
    pub const STORE_Y: usize = 4;
    pub const LOAD_BOTH: usize = 5;
    pub const REG: usize = 6;
    pub const ANY: usize = 7;
}

macro_rules! handlers {
    ($($alu:literal)*) => {
        [$([
            Core::common::<$alu, 0>, Core::common::<$alu, 1>, Core::common::<$alu, 2>, Core::common::<$alu, 3>,
            Core::common::<$alu, 4>, Core::common::<$alu, 5>, Core::common::<$alu, 6>, Core::common::<$alu, 7>,
        ]),*]
    };
}

const HANDLERS: [[Handler; 8]; COMMON.len()] = handlers!(0 1 2 3 4 5 6 7 8);

/// The fastest handler for `op`.
pub fn handler(op: &Op) -> Handler {
    let (alu, mv) = match op {
        Op::Alu(alu) => (alu, with::NOTHING),
        Op::Parallel(alu, mv) => {
            let mv = match *mv {
                Move::Load { space: Space::X, ea: Ea::Ind { mode: 3, .. }, .. } => with::LOAD_X,
                Move::Load { space: Space::Y, ea: Ea::Ind { mode: 3, .. }, .. } => with::LOAD_Y,
                Move::Store { space: Space::X, ea: Ea::Ind { mode: 3, .. }, .. } => with::STORE_X,
                Move::Store { space: Space::Y, ea: Ea::Ind { mode: 3, .. }, .. } => with::STORE_Y,
                Move::XandY { x: XyHalf { mode: 3, load: true, .. }, y: XyHalf { mode: 3, load: true, .. } } => with::LOAD_BOTH,
                Move::Reg { .. } => with::REG,
                _ => with::ANY,
            };
            (alu, mv)
        }
        _ => return Core::execute,
    };
    match COMMON.iter().position(|&common| common == alu.op) {
        Some(row) => HANDLERS[row][mv],
        None => Core::execute,
    }
}

/// No address, so that no instruction ends a loop there.
const NO_LOOP: u32 = u32::MAX;

#[derive(Snap)]
pub struct Core {
    pub memory: Memory,
    pub pc: u32,
    /// The accumulators, sign-extended from 56 bits.
    acc: [i64; 2],
    /// Every register that is a plain word, by its number.
    regs: [u32; 64],
    sr: u32,
    /// The accumulator value that E, U, N and Z of `sr` still have to follow.
    result: i64,
    stale: bool,
    stack: [[u32; 2]; 16],
    /// The address behind a hardware loop's last word.
    loop_end: u32,
    stopped: bool,
}

fn sext24(value: u32) -> i64 {
    ((value << 8) as i32 >> 8) as i64
}

fn sext56(value: i64) -> i64 {
    value << 8 >> 8
}

/// A word as an accumulator's middle part.
fn fraction(value: u32) -> i64 {
    sext24(value) << 24
}

fn reverse24(value: u32) -> u32 {
    value.reverse_bits() >> 8
}

fn long(high: u32, low: u32) -> i64 {
    sext24(high) << 24 | low as i64
}

/// Whether an accumulator's bits from `bit` up are not all alike.
fn exceeds(value: i64, bit: u32) -> bool {
    let top = value >> bit;
    top != 0 && top != -1
}

impl Core {
    pub fn new(memory: Memory) -> Core {
        let mut core = Core {
            memory,
            pc: 0,
            acc: [0; 2],
            regs: [0; 64],
            sr: 0,
            result: 0,
            stale: false,
            stack: [[0; 2]; 16],
            loop_end: NO_LOOP,
            stopped: false,
        };
        core.reset();
        core
    }

    /// Resets the registers. The memories keep what they hold.
    pub fn reset(&mut self) {
        self.pc = 0;
        self.acc = [0; 2];
        self.regs = [0; 64];
        for m in 0..8 {
            self.regs[(reg::M0 + m) as usize & 63] = WORD;
        }
        self.regs[reg::VBA as usize] = 0xff_0000;
        self.regs[reg::OMR as usize] = 0x30f;
        self.regs[reg::LA as usize] = WORD;
        self.sr = 0xc0_0300;
        self.stale = false;
        self.stack = [[0; 2]; 16];
        self.loop_end = NO_LOOP;
        self.stopped = false;
    }

    /// Runs for about `cycles`, or until the program stops the core. Returns
    /// the cycles that are left; none are when the program is still going.
    pub fn run(&mut self, cycles: i64, bus: &mut dyn Bus) -> i64 {
        let mut left = cycles;
        self.stopped = false;
        while left > 0 && !self.stopped {
            let pc = self.pc;
            left -= match self.memory.code.get(pc as usize) {
                Some(&slot) if !matches!(slot.op, Op::Undecoded | Op::Rep { .. }) => {
                    self.pc = pc + slot.len as u32;
                    if (slot.run)(self, &slot.op, pc, bus) && self.pc == self.loop_end {
                        self.end_of_loop();
                    }
                    slot.cycles as i64
                }
                _ => self.step(bus),
            };
        }
        if self.stopped { left.max(0) } else { 0 }
    }

    /// Runs one instruction, or a repeated one to its end.
    #[inline(never)]
    fn step(&mut self, bus: &mut dyn Bus) -> i64 {
        let pc = self.pc;
        let Some(&(mut slot)) = self.memory.code.get(pc as usize) else {
            self.stopped = true;
            return 1;
        };
        if let Op::Undecoded = slot.op {
            slot = decode(self.memory.p(pc), self.memory.p(pc + 1), pc);
            self.memory.code[pc as usize] = slot;
        }
        let mut cycles = slot.cycles as i64;
        self.pc = pc + slot.len as u32;
        let next = if let Op::Rep { count } = slot.op {
            cycles += self.repeat(count, bus);
            true
        } else {
            (slot.run)(self, &slot.op, pc, bus)
        };
        if next && self.pc == self.loop_end {
            self.end_of_loop();
        }
        cycles
    }

    fn repeat(&mut self, count: Place, bus: &mut dyn Bus) -> i64 {
        let count = self.count(count, bus);
        let pc = self.pc;
        let mut slot = self.memory.code.get(pc as usize).copied().unwrap_or(super::decode::UNDECODED);
        if let Op::Undecoded = slot.op {
            slot = decode(self.memory.p(pc), self.memory.p(pc + 1), pc);
        }
        self.pc = pc + 1;
        for _ in 0..count {
            (slot.run)(self, &slot.op, pc, bus);
        }
        count as i64 * slot.cycles as i64
    }

    fn end_of_loop(&mut self) {
        let lc = self.regs[reg::LC as usize].wrapping_sub(1) & WORD;
        self.regs[reg::LC as usize] = lc;
        if lc == 0 && self.sr & sr::FV == 0 {
            self.leave_loop();
        } else {
            self.pc = self.top()[0];
        }
    }

    fn enter_loop(&mut self, last: u32, count: u32, forever: bool) {
        self.push([self.regs[reg::LA as usize], self.regs[reg::LC as usize]]);
        let status = self.status();
        self.push([self.pc, status]);
        self.regs[reg::LA as usize] = last;
        self.regs[reg::LC as usize] = count;
        self.sr = self.sr & !sr::FV | sr::LF | if forever { sr::FV } else { 0 };
        self.loop_changed();
    }

    fn leave_loop(&mut self) {
        let [_, status] = self.pop();
        self.sr = self.sr & !(sr::LF | sr::FV) | status & (sr::LF | sr::FV);
        let [la, lc] = self.pop();
        self.regs[reg::LA as usize] = la;
        self.regs[reg::LC as usize] = lc;
        self.loop_changed();
    }

    fn loop_changed(&mut self) {
        let la = self.regs[reg::LA as usize];
        self.loop_end = if self.sr & sr::LF != 0 { la + 1 } else { NO_LOOP };
    }

    // The hardware stack.

    fn top(&mut self) -> &mut [u32; 2] {
        &mut self.stack[(self.regs[reg::SP as usize] & 15) as usize]
    }

    fn raise(&mut self) {
        let sp = &mut self.regs[reg::SP as usize];
        *sp = *sp & 0x30 | ((*sp & 15) + 1);
        let used = &mut self.regs[reg::SC as usize];
        *used = (*used + 1) & 0x1f;
    }

    fn push(&mut self, entry: [u32; 2]) {
        self.raise();
        *self.top() = entry;
    }

    fn pop(&mut self) -> [u32; 2] {
        let entry = *self.top();
        let sp = &mut self.regs[reg::SP as usize];
        *sp = *sp & 0x30 | (*sp & 15).wrapping_sub(1) & 0x3f;
        let used = &mut self.regs[reg::SC as usize];
        *used = used.wrapping_sub(1) & 0x1f;
        entry
    }

    // Registers.

    fn status(&mut self) -> u32 {
        if self.stale {
            self.stale = false;
            let v = self.result;
            let (e, u) = match (self.sr & sr::SCALE) >> sr::SCALE_SHIFT {
                0 => (exceeds(v, 47), (v >> 47 ^ v >> 46) & 1 == 0),
                1 => (exceeds(v, 48), (v >> 48 ^ v >> 47) & 1 == 0),
                2 => (exceeds(v, 46), (v >> 46 ^ v >> 45) & 1 == 0),
                _ => (false, false),
            };
            let mut flags = self.sr & !(sr::E | sr::U | sr::N | sr::Z);
            flags |= if e { sr::E } else { 0 };
            flags |= if u { sr::U } else { 0 };
            flags |= if v < 0 { sr::N } else { 0 };
            flags |= if v == 0 { sr::Z } else { 0 };
            self.sr = flags;
        }
        self.sr
    }

    fn set_status(&mut self, value: u32) {
        self.stale = false;
        self.sr = value & sr::WRITABLE;
        self.loop_changed();
    }

    /// Sets E, U, N and Z from an accumulator, at the next look at them.
    #[inline(always)]
    fn follow(&mut self, value: i64) {
        self.result = value;
        self.stale = true;
    }

    #[inline(always)]
    fn put_flags(&mut self, mask: u32, flags: u32) {
        self.sr = self.sr & !mask | flags;
    }

    /// A register's bare contents.
    fn get(&mut self, r: u8) -> u32 {
        match r {
            reg::A0 | reg::B0 => self.acc[(r - reg::A0) as usize & 1] as u32 & WORD,
            reg::A1 | reg::B1 => (self.acc[(r - reg::A1) as usize & 1] >> 24) as u32 & WORD,
            reg::A2 | reg::B2 => (self.acc[(r - reg::A2) as usize & 1] >> 48) as u32 & 0xff,
            reg::SR => self.status(),
            reg::SSH => self.top()[0],
            reg::SSL => self.top()[1],
            _ => self.regs[r as usize & 63],
        }
    }

    fn set(&mut self, r: u8, value: u32) {
        let value = value & WORD;
        match r {
            reg::A0 | reg::B0 => {
                let acc = &mut self.acc[(r - reg::A0) as usize & 1];
                *acc = *acc & !(WORD as i64) | value as i64;
            }
            reg::A1 | reg::B1 => self.set_middle((r - reg::A1) as usize, value),
            reg::A2 | reg::B2 => {
                let acc = &mut self.acc[(r - reg::A2) as usize & 1];
                *acc = *acc & ((1 << 48) - 1) | (value as u8 as i8 as i64) << 48;
            }
            reg::SR => self.set_status(value),
            reg::OMR => self.regs[r as usize & 63] = value & 0xff_ffdf,
            reg::SP => self.regs[r as usize & 63] = value & 0x3f,
            reg::SC => self.regs[r as usize & 63] = value & 0x1f,
            reg::VBA => self.regs[r as usize & 63] = value & 0xff_ff00,
            reg::SSL => self.top()[1] = value,
            reg::LA => {
                self.regs[r as usize & 63] = value;
                self.loop_changed();
            }
            _ => self.regs[r as usize & 63] = value,
        }
    }

    fn set_middle(&mut self, d: usize, value: u32) {
        self.acc[d] = self.acc[d] & !((WORD as i64) << 24) | (value as i64) << 24;
    }

    /// An accumulator through the shifter and limiter, and whether it was limited.
    fn limited(&mut self, d: usize) -> (u32, bool) {
        let v = self.acc[d];
        let (top, shift) = match (self.sr & sr::SCALE) >> sr::SCALE_SHIFT {
            1 => (48, 25),
            2 => (46, 23),
            _ => (47, 24),
        };
        if (v >> (top - 1) ^ v >> (top - 2)) & 1 != 0 {
            self.sr |= sr::S;
        }
        if exceeds(v, top) {
            self.sr |= sr::L;
            (if v < 0 { 0x80_0000 } else { 0x7f_ffff }, true)
        } else {
            ((v >> shift) as u32 & WORD, false)
        }
    }

    /// A register as a move reads it.
    #[inline(always)]
    fn read(&mut self, r: u8) -> u32 {
        match r {
            reg::X0..=reg::Y1 | reg::R0..=0x27 => self.regs[r as usize & 63],
            reg::A | reg::B => self.limited((r - reg::A) as usize).0,
            reg::A2 | reg::B2 => self.get(r) as u8 as i8 as u32 & WORD,
            reg::SSH => self.pop()[0],
            _ => self.get(r),
        }
    }

    /// A register as a move writes it.
    #[inline(always)]
    fn write(&mut self, r: u8, value: u32) {
        match r {
            reg::X0..=reg::Y1 | reg::R0..=0x27 => self.regs[r as usize & 63] = value & WORD,
            reg::A | reg::B => self.acc[(r - reg::A) as usize & 1] = fraction(value),
            reg::SSH => {
                self.raise();
                self.top()[0] = value;
            }
            _ => self.set(r, value),
        }
    }

    // Memory.

    #[inline(always)]
    fn load(&mut self, space: Space, address: u32, bus: &mut dyn Bus) -> u32 {
        match space {
            Space::X if address >= PERIPHERALS => bus.read(address),
            Space::X => self.memory.x(address),
            Space::Y => self.memory.y(address),
            Space::P => self.memory.p(address),
        }
    }

    #[inline(always)]
    fn store(&mut self, space: Space, address: u32, value: u32, bus: &mut dyn Bus) {
        match space {
            Space::X if address >= PERIPHERALS => self.stopped |= bus.write(&mut self.memory, address, value),
            Space::X => self.memory.set_x(address, value),
            Space::Y => self.memory.set_y(address, value),
            Space::P => self.memory.set_p(address, value),
        }
    }

    fn load_ea(&mut self, space: Space, ea: Ea, bus: &mut dyn Bus) -> u32 {
        match ea {
            Ea::Imm(value) => value,
            _ => {
                let address = self.address(ea);
                self.load(space, address, bus)
            }
        }
    }

    #[inline(always)]
    fn address(&mut self, ea: Ea) -> u32 {
        match ea {
            Ea::Abs(address) | Ea::Imm(address) => address,
            Ea::Ind { mode, r } => self.indirect(mode, r),
            Ea::Disp { r, by } => self.regs[(reg::R0 + r) as usize & 63].wrapping_add_signed(by) & WORD,
        }
    }

    #[inline(always)]
    fn indirect(&mut self, mode: u8, r: u8) -> u32 {
        let at = (reg::R0 + r) as usize & 63;
        let address = self.regs[at];
        match mode {
            2 => self.regs[at] = self.moved(r, -1),
            3 => self.regs[at] = self.moved(r, 1),
            4 => {}
            7 => {
                self.regs[at] = self.moved(r, -1);
                return self.regs[at];
            }
            _ => {
                let n = sext24(self.regs[(reg::N0 + r) as usize & 63]) as i32;
                let moved = self.moved(r, if mode == 0 { -n } else { n });
                if mode == 5 {
                    return moved;
                }
                self.regs[at] = moved;
            }
        }
        address
    }

    /// An address register moved by `by`, in the way its modifier register says.
    #[inline(always)]
    fn moved(&self, r: u8, by: i32) -> u32 {
        let address = self.regs[(reg::R0 + r) as usize & 63];
        let modifier = self.regs[(reg::M0 + r) as usize & 63];
        if modifier == WORD { address.wrapping_add_signed(by) & WORD } else { wrapped(address, by, modifier) }
    }

    fn count(&mut self, place: Place, bus: &mut dyn Bus) -> u32 {
        match place {
            Place::Imm(count) => count,
            Place::Reg(r) => self.read(r),
            Place::Mem(space, ea) => self.load_ea(space, ea, bus),
        }
    }

    /// What a bit test sees. Looking at SSH takes it off the stack.
    fn tested(&mut self, place: Place, bus: &mut dyn Bus) -> u32 {
        match place {
            Place::Reg(reg::SSH) => self.pop()[0],
            Place::Reg(r) => self.get(r),
            _ => self.count(place, bus),
        }
    }

    fn condition(&mut self, cc: u8) -> bool {
        let sr = match cc & 7 {
            0 | 6 => self.sr,
            _ => self.status(),
        };
        let is = |flag: u32| sr & flag != 0;
        let met = match cc & 7 {
            0 => !is(sr::C),
            1 => is(sr::N) == is(sr::V),
            2 => !is(sr::Z),
            3 => !is(sr::N),
            4 => !is(sr::Z) && (is(sr::U) || is(sr::E)),
            5 => !is(sr::E),
            6 => !is(sr::L),
            _ => !is(sr::Z) && is(sr::N) == is(sr::V),
        };
        met != (cc & 8 != 0)
    }

    // The data ALU.

    /// An ALU operand as wide as an accumulator.
    #[inline]
    fn operand(&self, r: u8) -> i64 {
        match r {
            reg::A | reg::B => self.acc[(r - reg::A) as usize & 1],
            reg::X => long(self.regs[reg::X1 as usize], self.regs[reg::X0 as usize]),
            reg::Y => long(self.regs[reg::Y1 as usize], self.regs[reg::Y0 as usize]),
            _ => fraction(self.regs[r as usize & 63]),
        }
    }

    /// Clamps to 48 bits in the saturation mode, which also flags it.
    #[inline(always)]
    fn saturate(&mut self, value: i64, rounded: bool) -> i64 {
        if self.sr & sr::SM == 0 || !exceeds(value, 47) {
            return value;
        }
        self.sr |= sr::V | sr::L;
        match (value < 0, rounded) {
            (true, _) => -1 << 47,
            (false, false) => (1 << 47) - 1,
            (false, true) => (1 << 47) - (1 << 24),
        }
    }

    #[inline(always)]
    fn keep(&mut self, d: usize, value: i64) {
        let value = self.saturate(value, false);
        self.acc[d] = value;
        self.follow(value);
    }

    #[inline(always)]
    fn overflow(&mut self, overflow: bool) {
        self.put_flags(sr::V, if overflow { sr::V | sr::L } else { 0 });
    }

    /// Sets C from bit 56 of `raw`, and V.
    #[inline(always)]
    fn carry_and_overflow(&mut self, raw: u64, overflow: bool) {
        let v = if overflow { sr::V | sr::L } else { 0 };
        self.put_flags(sr::C | sr::V, (raw >> 56) as u32 & sr::C | v);
    }

    #[inline(always)]
    fn add(&mut self, a: i64, b: i64, carry: u32) -> i64 {
        let raw = (a as u64 & M56) + (b as u64 & M56) + carry as u64;
        let sum = sext56(raw as i64);
        self.carry_and_overflow(raw, (a ^ sum) & (b ^ sum) < 0);
        sum
    }

    #[inline(always)]
    fn sub(&mut self, a: i64, b: i64, borrow: u32) -> i64 {
        let raw = (a as u64 & M56).wrapping_sub(b as u64 & M56).wrapping_sub(borrow as u64);
        let difference = sext56(raw as i64);
        self.carry_and_overflow(raw, (a ^ b) & (a ^ difference) < 0);
        difference
    }

    fn round(&self, value: i64) -> i64 {
        let convergent = self.sr & sr::RM == 0;
        let unit = match (self.sr & sr::SCALE) >> sr::SCALE_SHIFT {
            1 | 3 => 1i64 << 25,
            2 => 1 << 23,
            _ => 1 << 24,
        };
        let sum = sext56(value + unit / 2);
        let low = sum & (unit - 1);
        // A tie goes to the even neighbour.
        if convergent && low == 0 { sum & !(2 * unit - 1) } else { sum - low }
    }

    #[inline(always)]
    fn product(&self, s1: u8, s2: u8, neg: bool) -> i64 {
        let product = sext24(self.regs[s1 as usize & 63]) * sext24(self.regs[s2 as usize & 63]) * 2;
        if neg { -product } else { product }
    }

    /// The end of every multiplication: accumulates and rounds as `op` says.
    #[inline(always)]
    fn multiplied(&mut self, op: AluOp, d: usize, product: i64) {
        let before = self.acc[d];
        let accumulate = matches!(op, AluOp::Mac | AluOp::Macr);
        let round = matches!(op, AluOp::Mpyr | AluOp::Macr);
        let mut value = if accumulate { sext56(before + product) } else { product };
        if round {
            value = self.round(value);
        }
        self.put_flags(sr::V, 0);
        let saturated = self.saturate(value, round);
        self.acc[d] = saturated;
        if accumulate && (before ^ saturated) & (product ^ saturated) < 0 {
            self.sr |= sr::V | sr::L;
        }
        self.follow(saturated);
    }

    /// N, Z and V as the logic instructions set them.
    fn logic(&mut self, d: usize, value: u32) {
        self.set_middle(d, value);
        self.logic_flags(value);
    }

    fn logic_flags(&mut self, value: u32) {
        self.status();
        let n = if value & 0x80_0000 != 0 { sr::N } else { 0 };
        let z = if value == 0 { sr::Z } else { 0 };
        self.put_flags(sr::N | sr::Z | sr::V, n | z);
    }

    fn shifted_out(&mut self, carry: bool) {
        self.put_flags(sr::C, carry as u32);
    }

    /// Shifts left by up to 63 places; V tells whether the sign ever changed.
    fn shift_left(&mut self, value: i64, by: u32) -> i64 {
        let changed = by != 0 && if by > 55 { value != 0 && (by > 56 || value != -1) } else { exceeds(value, 55 - by) };
        self.overflow(changed);
        if by > 55 { 0 } else { sext56(value << by) }
    }

    fn middle(&self, d: usize) -> u32 {
        (self.acc[d] >> 24) as u32 & WORD
    }

    #[inline(always)]
    fn alu(&mut self, alu: &Alu) {
        let d = alu.d as usize & 1;
        match alu.op {
            AluOp::None => {}
            AluOp::Mpy | AluOp::Mpyr | AluOp::Mac | AluOp::Macr => {
                let product = self.product(alu.s1, alu.s2, alu.neg);
                self.multiplied(alu.op, d, product);
            }
            AluOp::Tfr => self.acc[d] = self.operand(alu.s1),
            AluOp::Tst => {
                self.put_flags(sr::V, 0);
                self.follow(self.acc[d]);
            }
            AluOp::Clr => {
                self.acc[d] = 0;
                self.stale = false;
                self.put_flags(sr::E | sr::N | sr::V, sr::U | sr::Z);
            }
            AluOp::Or => self.logic(d, self.middle(d) | self.regs[alu.s1 as usize & 63]),
            AluOp::Eor => self.logic(d, self.middle(d) ^ self.regs[alu.s1 as usize & 63]),
            AluOp::And => self.logic(d, self.middle(d) & self.regs[alu.s1 as usize & 63]),
            AluOp::Not => self.logic(d, !self.middle(d) & WORD),
            AluOp::Lsl | AluOp::Rol => {
                let value = self.middle(d);
                let carry = if alu.op == AluOp::Rol { self.sr & sr::C } else { 0 };
                self.logic(d, value << 1 & WORD | carry);
                self.shifted_out(value & 0x80_0000 != 0);
            }
            AluOp::Lsr | AluOp::Ror => {
                let value = self.middle(d);
                let carry = if alu.op == AluOp::Ror { self.sr & sr::C } else { 0 };
                self.logic(d, value >> 1 | carry << 23);
                self.shifted_out(value & 1 != 0);
            }
            op => self.arithmetic(op, d, self.operand(alu.s1)),
        }
    }

    #[inline]
    fn arithmetic(&mut self, op: AluOp, d: usize, s: i64) {
        let a = self.acc[d];
        let value = match op {
            AluOp::Add => self.add(a, s, 0),
            AluOp::Adc => self.add(a, s, self.sr & sr::C),
            AluOp::Sub => self.sub(a, s, 0),
            AluOp::Sbc => self.sub(a, s, self.sr & sr::C),
            AluOp::Addr => self.add(a >> 1, s, 0),
            AluOp::Subr => self.sub(a >> 1, s, 0),
            AluOp::Addl | AluOp::Subl => {
                let doubled = sext56(a << 1);
                let value = if op == AluOp::Addl { self.add(doubled, s, 0) } else { self.sub(doubled, s, 0) };
                if a ^ doubled < 0 {
                    self.sr |= sr::V | sr::L;
                }
                value
            }
            AluOp::Cmp => {
                let value = self.sub(a, s, 0);
                return self.follow(value);
            }
            AluOp::Cmpm => {
                let value = self.sub(sext56(a.abs()), sext56(s.abs()), 0);
                return self.follow(value);
            }
            AluOp::Asl => {
                self.shifted_out(a < 0);
                self.shift_left(a, 1)
            }
            AluOp::Asr => {
                self.put_flags(sr::V, 0);
                self.shifted_out(a & 1 != 0);
                a >> 1
            }
            AluOp::Neg | AluOp::Abs => {
                let value = if op == AluOp::Neg || a < 0 { sext56(-a) } else { a };
                self.overflow(a == -1 << 55);
                value
            }
            AluOp::Rnd => {
                let value = self.round(a);
                self.put_flags(sr::V, 0);
                let value = self.saturate(value, true);
                if a >= 0 && value < 0 {
                    self.sr |= sr::V | sr::L;
                }
                self.acc[d] = value;
                return self.follow(value);
            }
            _ => return self.maximum(op == AluOp::Maxm),
        };
        self.keep(d, value);
    }

    /// B becomes the larger of both, by magnitude or not.
    fn maximum(&mut self, magnitude: bool) {
        let [a, b] = self.acc;
        let difference = if magnitude { sext56(b.abs()) - sext56(a.abs()) } else { b - a };
        let take = sext56(difference) <= 0;
        if take {
            self.acc[1] = a;
        }
        self.shifted_out(!take);
        if self.sr & sr::V != 0 {
            self.sr |= sr::L;
        }
    }

    // Moves.

    #[inline(always)]
    fn parallel(&mut self, alu: &Alu, mv: &Move, bus: &mut dyn Bus) {
        match *mv {
            Move::Load { space, ea, dst } => {
                let address = self.address(ea);
                let value = self.load(space, address, bus);
                self.alu(alu);
                self.write(dst, value);
            }
            Move::Store { space, ea, src } => {
                let address = self.address(ea);
                let value = self.read(src);
                self.alu(alu);
                self.store(space, address, value, bus);
            }
            Move::XandY { x, y } => {
                let at_x = self.indirect(x.mode, x.r);
                let at_y = self.indirect(y.mode, y.r);
                let from_x = self.half(&x, Space::X, at_x, bus);
                let from_y = self.half(&y, Space::Y, at_y, bus);
                self.alu(alu);
                if x.load { self.write(x.reg, from_x) } else { self.store(Space::X, at_x, from_x, bus) }
                if y.load { self.write(y.reg, from_y) } else { self.store(Space::Y, at_y, from_y, bus) }
            }
            Move::Reg { src, dst } => {
                let value = self.read(src);
                self.alu(alu);
                self.write(dst, value);
            }
            Move::Imm { dst, value } => {
                self.alu(alu);
                self.write(dst, value);
            }
            Move::Update { mode, r } => {
                self.indirect(mode, r);
                self.alu(alu);
            }
            Move::LoadLong { ea, pair } => {
                let address = self.address(ea);
                let high = self.load(Space::X, address, bus);
                let low = self.load(Space::Y, address, bus);
                self.alu(alu);
                self.write_pair(pair, high, low);
            }
            Move::StoreLong { ea, pair } => {
                let address = self.address(ea);
                let (high, low) = self.read_pair(pair);
                self.alu(alu);
                self.store(Space::X, address, high, bus);
                self.store(Space::Y, address, low, bus);
            }
            Move::LoadAndReg { space, ea, dst, src2, dst2 } => {
                let value = self.load_ea(space, ea, bus);
                let other = self.read(src2);
                self.alu(alu);
                self.write(dst, value);
                self.write(dst2, other);
            }
            Move::StoreAndReg { space, ea, src, src2, dst2 } => {
                let address = self.address(ea);
                let value = self.read(src);
                let other = self.read(src2);
                self.alu(alu);
                self.store(space, address, value, bus);
                self.write(dst2, other);
            }
            Move::Swap { space, ea, acc } => {
                let address = self.address(ea);
                let old = self.acc[acc as usize];
                let value = self.read(reg::A + acc);
                let new = self.regs[if space == Space::X { reg::X0 } else { reg::Y0 } as usize];
                self.alu(alu);
                self.store(space, address, value, bus);
                if self.acc[acc as usize] == old {
                    self.acc[acc as usize] = fraction(new);
                }
            }
        }
    }

    #[inline(always)]
    fn half(&mut self, half: &XyHalf, space: Space, address: u32, bus: &mut dyn Bus) -> u32 {
        if half.load { self.load(space, address, bus) } else { self.read(half.reg) }
    }

    fn read_pair(&mut self, pair: u8) -> (u32, u32) {
        match pair {
            0 | 1 => (self.get(reg::A1 + pair), self.get(reg::A0 + pair)),
            2 => (self.regs[reg::X1 as usize], self.regs[reg::X0 as usize]),
            3 => (self.regs[reg::Y1 as usize], self.regs[reg::Y0 as usize]),
            4 | 5 => match self.limited(pair as usize - 4) {
                (high, false) => (high, self.get(reg::A0 + pair - 4)),
                (high, true) => (high, if high & 0x80_0000 != 0 { 0 } else { WORD }),
            },
            6 => (self.read(reg::A), self.read(reg::B)),
            _ => (self.read(reg::B), self.read(reg::A)),
        }
    }

    fn write_pair(&mut self, pair: u8, high: u32, low: u32) {
        match pair {
            0 | 1 => {
                self.set(reg::A1 + pair, high);
                self.set(reg::A0 + pair, low);
            }
            2 | 3 => {
                let x0 = if pair == 2 { reg::X0 } else { reg::Y0 } as usize;
                self.regs[x0 + 1] = high;
                self.regs[x0] = low;
            }
            4 | 5 => self.acc[pair as usize - 4] = long(high, low),
            _ => {
                self.acc[pair as usize - 6] = fraction(high);
                self.acc[7 - pair as usize] = fraction(low);
            }
        }
    }

    // Everything else.

    fn target(&mut self, to: Target, pc: u32) -> u32 {
        match to {
            Target::Abs(address) => address,
            Target::Ea(ea) => self.address(ea),
            Target::Rel(r) => pc.wrapping_add(self.regs[(reg::R0 + r) as usize & 63]) & WORD,
        }
    }

    fn jump(&mut self, to: u32, link: bool) {
        if link {
            let status = self.status();
            self.push([self.pc, status]);
        }
        self.pc = to;
    }

    /// Runs `op`, whose `pc` already points behind it. Returns whether the
    /// program goes on there, so that a hardware loop can end.
    pub fn execute(&mut self, op: &Op, pc: u32, bus: &mut dyn Bus) -> bool {
        match *op {
            Op::Parallel(ref alu, ref mv) => self.parallel(alu, mv, bus),
            Op::Alu(ref alu) => self.alu(alu),
            Op::Jump { cc, to, link } => {
                let to = self.target(to, pc);
                if cc.is_none_or(|cc| self.condition(cc)) {
                    self.jump(to, link);
                    return false;
                }
            }
            Op::BitJump { place, bit, set, to, link } => {
                let value = self.tested(place, bus);
                if (value >> bit & 1 != 0) == set {
                    self.jump(to, link);
                    return false;
                }
            }
            _ => return self.execute_other(op, bus),
        }
        true
    }

    /// [`Core::execute`] for the ALU operation `COMMON[ALU]` beside the move `MOVE`.
    fn common<const ALU: usize, const MOVE: usize>(&mut self, op: &Op, pc: u32, bus: &mut dyn Bus) -> bool {
        let (alu, mv) = match op {
            Op::Alu(alu) if MOVE == with::NOTHING => (alu, None),
            Op::Parallel(alu, mv) if MOVE != with::NOTHING => (alu, Some(mv)),
            _ => return self.execute(op, pc, bus),
        };
        let alu = Alu { op: COMMON[ALU], ..*alu };
        let Some(mv) = mv else {
            self.alu(&alu);
            return true;
        };
        let space = if matches!(MOVE, with::LOAD_X | with::STORE_X) { Space::X } else { Space::Y };
        let mv = match (MOVE, *mv) {
            (with::LOAD_X | with::LOAD_Y, Move::Load { ea: Ea::Ind { r, .. }, dst, .. }) => {
                Move::Load { space, ea: Ea::Ind { mode: 3, r }, dst }
            }
            (with::STORE_X | with::STORE_Y, Move::Store { ea: Ea::Ind { r, .. }, src, .. }) => {
                Move::Store { space, ea: Ea::Ind { mode: 3, r }, src }
            }
            (with::LOAD_BOTH, Move::XandY { x, y }) => {
                Move::XandY { x: XyHalf { mode: 3, load: true, ..x }, y: XyHalf { mode: 3, load: true, ..y } }
            }
            (with::REG, Move::Reg { src, dst }) => Move::Reg { src, dst },
            (_, mv) => mv,
        };
        self.parallel(&alu, &mv, bus);
        true
    }

    fn execute_other(&mut self, op: &Op, bus: &mut dyn Bus) -> bool {
        match *op {
            Op::Load { space, ea, dst } => {
                let value = self.load_ea(space, ea, bus);
                self.write(dst, value);
            }
            Op::Store { space, ea, src } => {
                let address = self.address(ea);
                let value = self.read(src);
                self.store(space, address, value, bus);
            }
            Op::MoveReg { src, dst } => {
                let value = self.read(src);
                self.write(dst, value);
            }
            Op::LoadConst { dst, value } => self.write(dst, value),
            Op::Copy { from, to } => {
                // The address in memory moves first, whichever side it is on.
                let source = if let Ea::Imm(_) = from.1 { from.1 } else { Ea::Abs(self.address(from.1)) };
                let address = self.address(to.1);
                let value = self.load_ea(from.0, source, bus);
                self.store(to.0, address, value, bus);
            }
            Op::Do { count, last } => {
                let count = self.count(count, bus) & WORD;
                self.enter_loop(last, count, false);
                if count == 0 {
                    self.leave_loop();
                    self.pc = (last + 1) & WORD;
                    return false;
                }
            }
            Op::DoForever { last } => self.enter_loop(last, self.regs[reg::LC as usize], true),
            Op::EndDo => self.leave_loop(),
            Op::Break { cc } => {
                if self.condition(cc) {
                    self.pc = (self.regs[reg::LA as usize] + 1) & WORD;
                    self.leave_loop();
                    return false;
                }
            }
            Op::Rts => {
                self.pc = self.pop()[0];
                return false;
            }
            Op::Rti => {
                let [pc, status] = self.pop();
                self.pc = pc;
                self.set_status(status);
                return false;
            }
            Op::Bit { place, bit, op } => self.bit(place, bit, op, bus),
            Op::IfCc { cc, update, ref alu } => {
                let met = self.condition(cc);
                let status = self.status();
                if met {
                    self.alu(alu);
                }
                if !update {
                    self.stale = false;
                    self.sr = status;
                }
            }
            Op::AluImm { op, d, imm } => {
                let at = d as usize;
                match op {
                    AluOp::And => self.logic(at, self.middle(at) & imm),
                    AluOp::Or => self.logic(at, self.middle(at) | imm),
                    AluOp::Eor => self.logic(at, self.middle(at) ^ imm),
                    _ => self.arithmetic(op, at, fraction(imm)),
                }
            }
            Op::AndControl { imm, dest } => {
                let (r, shift) = control(dest);
                let value = self.get(r) & !(0xff << shift) | self.get(r) & (imm as u32) << shift;
                self.set(r, value);
            }
            Op::OrControl { imm, dest } => {
                let (r, shift) = control(dest);
                let value = self.get(r) | (imm as u32) << shift;
                self.set(r, value);
            }
            Op::Asl { by, s, d } => {
                let by = self.places(by);
                let a = self.acc[s as usize];
                let value = self.shift_left(a, by);
                self.shifted_out((1..=56).contains(&by) && a as u64 >> (56 - by) & 1 != 0);
                self.keep(d as usize, value);
            }
            Op::Asr { by, s, d } => {
                let by = self.places(by);
                let a = self.acc[s as usize];
                self.put_flags(sr::V, 0);
                self.shifted_out((1..=56).contains(&by) && a >> (by - 1) & 1 != 0);
                self.keep(d as usize, a >> by);
            }
            Op::Lsl { by, d } => {
                let by = self.places(by);
                let value = self.middle(d as usize) as u64;
                self.logic(d as usize, (value << (by & 31)) as u32 & WORD);
                self.shifted_out(value >> (24u32.wrapping_sub(by) & 31) & 1 != 0);
            }
            Op::Lsr { by, d } => {
                let by = self.places(by);
                let value = self.middle(d as usize);
                self.logic(d as usize, value >> (by & 31));
                self.shifted_out(value >> (by.wrapping_sub(1) & 31) & 1 != 0);
            }
            Op::Lua { mode, r, dst } => {
                let at = (reg::R0 + r) as usize & 63;
                let old = self.regs[at];
                self.indirect(mode, r);
                let value = std::mem::replace(&mut self.regs[at], old);
                self.write(dst, value);
            }
            Op::Lea { r, by, dst } => {
                let value = self.address(Ea::Disp { r, by });
                self.write(dst, value);
            }
            Op::MulImm { op, neg, d, src, by } => {
                let product = sext24(self.regs[src as usize & 63]) * sext24(by) * 2;
                self.multiplied(op, d as usize, if neg { -product } else { product });
            }
            Op::MulShift { op, neg, d, src, shift } => {
                let product = if (1..24).contains(&shift) { sext24(self.regs[src as usize & 63]) << (24 - shift) } else { 0 };
                self.multiplied(op, d as usize, if neg { -product } else { product });
            }
            Op::MulMixed { mac, neg, u1, d, s1, s2 } => {
                let product = self.mixed_product(s1, u1, s2, true, neg);
                let a = if mac { self.acc[d as usize] } else { 0 };
                let value = sext56(a + product);
                self.overflow((a ^ value) & (product ^ value) < 0);
                self.acc[d as usize] = value;
                self.follow(value);
            }
            Op::Dmac { neg, u1, u2, d, s1, s2 } => {
                let product = self.mixed_product(s1, u1, s2, u2, neg);
                self.put_flags(sr::V, 0);
                let mut value = sext56((self.acc[d as usize] >> 24) + product);
                if !u1 && !u2 {
                    value = self.saturate(value, false);
                }
                self.acc[d as usize] = value;
                self.follow(value);
            }
            Op::Inc { d } => self.arithmetic(AluOp::Add, d as usize, 1),
            Op::Dec { d } => self.arithmetic(AluOp::Sub, d as usize, 1),
            Op::Div { s, d } => self.divide(s, d as usize),
            Op::Norm { r, d } => self.normalize(r, d as usize),
            Op::Normf { s, d } => {
                let by = sext24(self.get(s));
                let a = self.acc[d as usize];
                let value = if by < 0 {
                    self.shift_left(a, by.unsigned_abs() as u32 & 63)
                } else {
                    self.put_flags(sr::V, 0);
                    a >> (by & 63)
                };
                self.keep(d as usize, value);
            }
            Op::Clb { s, d } => {
                let a = self.acc[s as usize];
                let alike = (if a < 0 { !a } else { a } << 8).leading_zeros().min(56);
                let value = if a == 0 { 0 } else { 9 - alike as i32 } as u32 & WORD;
                self.acc[d as usize] = fraction(value);
                self.logic_flags(value);
            }
            Op::Extract { field, s, d, signed } => {
                let (width, offset) = self.field(field);
                let field = (self.acc[s as usize] as u64 & M56) >> offset & ((1 << width) - 1);
                let sign = signed && width > 0 && field >> (width - 1) & 1 != 0;
                let value = if sign { field | !((1 << width) - 1) } else { field };
                self.put_flags(sr::V | sr::C, 0);
                self.acc[d as usize] = sext56(value as i64);
                self.follow(self.acc[d as usize]);
            }
            Op::Insert { field, s, d } => {
                let (width, offset) = self.field(field);
                let mask = (1u64 << width) - 1;
                let bits = (self.get(s) as u64 & mask) << offset;
                self.put_flags(sr::V | sr::C, 0);
                self.acc[d as usize] = sext56((self.acc[d as usize] as u64 & !(mask << offset) | bits) as i64);
                self.follow(self.acc[d as usize]);
            }
            Op::Merge { s, d } => {
                let value = (self.get(s) & 0xfff) << 12 | self.middle(d as usize) & 0xfff;
                self.logic(d as usize, value);
            }
            Op::CmpU { s, d } => {
                const M48: u64 = (1 << 48) - 1;
                let a = self.acc[d as usize] as u64 & M48;
                let b = if s >= reg::A { self.acc[(s - reg::A) as usize] as u64 & M48 } else { (self.get(s) as u64) << 24 };
                self.status();
                let n = if a < b { sr::N | sr::C } else { 0 };
                self.put_flags(sr::N | sr::Z | sr::V | sr::C, n | if a == b { sr::Z } else { 0 });
            }
            Op::Tcc { cc, acc, r } => {
                if self.condition(cc) {
                    if let Some((src, d)) = acc {
                        self.acc[d as usize] = self.operand(src);
                    }
                    if let Some((src, dst)) = r {
                        self.regs[(reg::R0 + dst) as usize & 63] = self.regs[(reg::R0 + src) as usize & 63];
                    }
                }
            }
            Op::Viterbi { s, ea, bit } => {
                let address = self.address(ea);
                let high = self.middle(s as usize);
                let low = (self.acc[s as usize] as u32) << 1 & WORD | bit as u32;
                self.store(Space::X, address, high, bus);
                self.store(Space::Y, address, low, bus);
            }
            Op::Stop => self.stopped = true,
            _ => {}
        }
        true
    }

    fn mixed_product(&self, s1: u8, u1: bool, s2: u8, u2: bool, neg: bool) -> i64 {
        let factor = |r: u8, unsigned: bool| {
            let word = self.regs[r as usize & 63];
            if unsigned { word as i64 } else { sext24(word) }
        };
        let product = factor(s1, u1) * factor(s2, u2) * 2;
        if neg { -product } else { product }
    }

    fn places(&mut self, by: By) -> u32 {
        match by {
            By::Imm(by) => by as u32,
            By::Reg(r) => self.get(r) & 63,
        }
    }

    /// Width and offset of a bit field.
    fn field(&mut self, field: Field) -> (u32, u32) {
        let control = match field {
            Field::Imm(control) => control,
            Field::Reg(r) => self.get(r),
        };
        (control >> 12 & 63, control & 63)
    }

    fn bit(&mut self, place: Place, bit: u8, op: BitOp, bus: &mut dyn Bus) {
        let mask = 1u32 << bit;
        let changed = |value: u32| match op {
            BitOp::Change => value ^ mask,
            BitOp::Clear => value & !mask,
            BitOp::Set => value | mask,
            BitOp::Test => value,
        };
        let old = match place {
            Place::Mem(space, ea) => {
                let address = self.address(ea);
                let old = self.load(space, address, bus);
                if op != BitOp::Test {
                    self.store(space, address, changed(old), bus);
                }
                old
            }
            Place::Reg(r @ (reg::A | reg::B)) => {
                let old = self.read(r);
                if op != BitOp::Test {
                    self.write(r, changed(old));
                }
                old
            }
            Place::Reg(reg::SSH) if op == BitOp::Test => self.pop()[0],
            Place::Reg(reg::SSH) => {
                let old = self.top()[0];
                self.top()[0] = changed(old);
                old
            }
            Place::Reg(r) => {
                let old = self.get(r);
                if op != BitOp::Test {
                    self.set(r, changed(old));
                    if r == reg::SR {
                        return;
                    }
                }
                old
            }
            Place::Imm(value) => value,
        };
        self.shifted_out(old & mask != 0);
    }

    /// One step of a division, a quotient bit at a time.
    fn divide(&mut self, s: u8, d: usize) {
        let a = self.acc[d];
        let divisor = fraction(self.regs[s as usize]);
        let doubled = sext56(a << 1) | (self.sr & sr::C) as i64;
        let value = sext56(if a ^ divisor < 0 { doubled + divisor } else { doubled - divisor });
        self.overflow(a ^ doubled < 0);
        self.shifted_out(value >= 0);
        self.acc[d] = value;
    }

    fn normalize(&mut self, r: u8, d: usize) {
        let status = self.status();
        let a = self.acc[d];
        let r = &mut self.regs[(reg::R0 + r) as usize & 63];
        let value = if status & sr::E != 0 {
            *r = (*r + 1) & WORD;
            self.put_flags(sr::V, 0);
            a >> 1
        } else if status & (sr::U | sr::Z) == sr::U {
            *r = r.wrapping_sub(1) & WORD;
            self.shift_left(a, 1)
        } else {
            self.put_flags(sr::V, 0);
            a
        };
        self.keep(d, value);
    }
}

/// The register and shift of a control byte: MR, CCR, COM or EOM.
fn control(dest: u8) -> (u8, u32) {
    [(reg::SR, 8), (reg::SR, 0), (reg::OMR, 0), (reg::OMR, 8)][dest as usize & 3]
}

/// Moves an address in a circular or bit-reversed buffer.
#[inline(never)]
fn wrapped(address: u32, by: i32, modifier: u32) -> u32 {
    if modifier == 0 {
        let step = reverse24(by.unsigned_abs() & WORD);
        let reversed = reverse24(address);
        let moved = if by < 0 { reversed.wrapping_sub(step) } else { reversed.wrapping_add(step) };
        return reverse24(moved & WORD);
    }
    if modifier & 0xc000 == 0x8000 {
        let mask = modifier & 0x3fff;
        return address & !mask | address.wrapping_add_signed(by) & mask;
    }
    if modifier >= 0x80_0000 {
        return address;
    }
    let len = modifier + 1;
    let size = len.next_power_of_two();
    let base = address & !(size - 1);
    let (address, size, len, base) = (address as i64, size as i64, len as i64, base as i64);
    let mut by = by as i64;
    let mut moved = address;
    if by > len && by > size {
        let whole = (by - 1) / size * size;
        moved += whole;
        by -= whole;
    }
    moved += by;
    if by != len && by > 0 && moved >= base + len {
        moved -= len;
    } else if by < 0 && moved < base {
        moved += len;
    }
    moved as u32 & WORD
}
