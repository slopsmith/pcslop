//! Turns DSP56300 program words into operations that the core can run without
//! looking at the encoding again.
//!
//! The opcode table follows Matt Borgerson's dsp56300 (MIT, see
//! LICENSE.dsp56300 next to this crate's Cargo.toml), which corrects the DSP56300 Family Manual
//! after probes on an Xbox. In a template, `0` and `1` are fixed bits and each
//! letter is a field. An `M` field also takes an absolute address or an
//! immediate from the next word; an `m` field does not.

use super::core::{Core, Handler, handler};
use super::reg;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Space {
    X,
    Y,
    P,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ea {
    Abs(u32),
    Imm(u32),
    /// The six ways to go through an address register, by the manual's MMM.
    Ind {
        mode: u8,
        r: u8,
    },
    /// An address register plus a displacement, never wrapped.
    Disp {
        r: u8,
        by: i32,
    },
}

/// What a bit instruction or a loop count refers to.
#[derive(Clone, Copy, Debug)]
pub enum Place {
    Mem(Space, Ea),
    Reg(u8),
    Imm(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AluOp {
    None,
    Tfr,
    Addr,
    Tst,
    Cmp,
    Subr,
    Cmpm,
    Add,
    Rnd,
    Addl,
    Clr,
    Sub,
    Max,
    Maxm,
    Subl,
    Not,
    Adc,
    Sbc,
    Asr,
    Lsr,
    Abs,
    Ror,
    Asl,
    Lsl,
    Neg,
    Rol,
    Or,
    Eor,
    And,
    Mpy,
    Mpyr,
    Mac,
    Macr,
}

/// An operation of the data ALU, as the low byte of a parallel instruction has it.
#[derive(Clone, Copy, Debug)]
pub struct Alu {
    pub op: AluOp,
    pub neg: bool,
    pub s1: u8,
    pub s2: u8,
    pub d: u8,
}

/// The data move beside an ALU operation.
#[derive(Clone, Copy, Debug)]
pub enum Move {
    Update { mode: u8, r: u8 },
    Reg { src: u8, dst: u8 },
    Imm { dst: u8, value: u32 },
    Load { space: Space, ea: Ea, dst: u8 },
    Store { space: Space, ea: Ea, src: u8 },
    LoadLong { ea: Ea, pair: u8 },
    StoreLong { ea: Ea, pair: u8 },
    XandY { x: XyHalf, y: XyHalf },
    LoadAndReg { space: Space, ea: Ea, dst: u8, src2: u8, dst2: u8 },
    StoreAndReg { space: Space, ea: Ea, src: u8, src2: u8, dst2: u8 },
    /// An accumulator goes to memory while X0 or Y0 goes into it.
    Swap { space: Space, ea: Ea, acc: u8 },
}

#[derive(Clone, Copy, Debug)]
pub struct XyHalf {
    pub mode: u8,
    pub r: u8,
    pub reg: u8,
    pub load: bool,
}

#[derive(Clone, Copy, Debug)]
pub enum Target {
    Abs(u32),
    Ea(Ea),
    /// Relative to this instruction, by an address register.
    Rel(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitOp {
    Change,
    Clear,
    Set,
    Test,
}

#[derive(Clone, Copy, Debug)]
pub enum By {
    Imm(u8),
    Reg(u8),
}

/// A field of a bit-field instruction: width and offset, or where they are.
#[derive(Clone, Copy, Debug)]
pub enum Field {
    Imm(u32),
    Reg(u8),
}

#[derive(Clone, Copy, Debug)]
pub enum Op {
    Undecoded,
    Nop,
    Alu(Alu),
    Parallel(Alu, Move),
    IfCc { cc: u8, update: bool, alu: Alu },
    AluImm { op: AluOp, d: u8, imm: u32 },
    AndControl { imm: u8, dest: u8 },
    OrControl { imm: u8, dest: u8 },
    Asl { by: By, s: u8, d: u8 },
    Asr { by: By, s: u8, d: u8 },
    Lsl { by: By, d: u8 },
    Lsr { by: By, d: u8 },
    Jump { cc: Option<u8>, to: Target, link: bool },
    BitJump { place: Place, bit: u8, set: bool, to: u32, link: bool },
    Bit { place: Place, bit: u8, op: BitOp },
    Do { count: Place, last: u32 },
    DoForever { last: u32 },
    Rep { count: Place },
    EndDo,
    Break { cc: u8 },
    MoveReg { src: u8, dst: u8 },
    Load { space: Space, ea: Ea, dst: u8 },
    Store { space: Space, ea: Ea, src: u8 },
    Copy { from: (Space, Ea), to: (Space, Ea) },
    Lua { mode: u8, r: u8, dst: u8 },
    Lea { r: u8, by: i32, dst: u8 },
    LoadConst { dst: u8, value: u32 },
    /// Multiplies a register by a constant; `by` is a power of two or an immediate.
    MulImm { op: AluOp, neg: bool, d: u8, src: u8, by: u32 },
    MulShift { op: AluOp, neg: bool, d: u8, src: u8, shift: u8 },
    /// `s1` or `s2` is taken as unsigned.
    MulMixed { mac: bool, neg: bool, u1: bool, d: u8, s1: u8, s2: u8 },
    Dmac { neg: bool, u1: bool, u2: bool, d: u8, s1: u8, s2: u8 },
    Inc { d: u8 },
    Dec { d: u8 },
    Div { s: u8, d: u8 },
    Norm { r: u8, d: u8 },
    Normf { s: u8, d: u8 },
    Clb { s: u8, d: u8 },
    Extract { field: Field, s: u8, d: u8, signed: bool },
    Insert { field: Field, s: u8, d: u8 },
    Merge { s: u8, d: u8 },
    CmpU { s: u8, d: u8 },
    Tcc { cc: u8, acc: Option<(u8, u8)>, r: Option<(u8, u8)> },
    Viterbi { s: u8, ea: Ea, bit: u8 },
    Rts,
    Rti,
    Stop,
}

/// A decoded program word.
#[derive(Clone, Copy, Debug)]
pub struct Slot {
    pub op: Op,
    pub run: Handler,
    /// Program words, one or two.
    pub len: u8,
    pub cycles: u8,
}

pub const UNDECODED: Slot = Slot { op: Op::Undecoded, run: Core::execute, len: 1, cycles: 1 };

impl Slot {
    fn new(op: Op, len: u8, cycles: u8) -> Slot {
        Slot { op, run: handler(&op), len, cycles }
    }
}

/// One instruction while it is taken apart.
struct Word<'a> {
    op: u32,
    ext: u32,
    pc: u32,
    template: &'a str,
    long: bool,
}

impl Word<'_> {
    fn get(&self, letter: u8) -> u32 {
        let mut value = 0;
        for (i, &c) in self.template.as_bytes().iter().enumerate() {
            if c == letter {
                value = value << 1 | self.op >> (23 - i) & 1;
            }
        }
        value
    }

    fn u8(&self, letter: u8) -> u8 {
        self.get(letter) as u8
    }

    fn bit(&self, letter: u8) -> bool {
        self.get(letter) != 0
    }

    fn signed(&self, letter: u8, bits: u32) -> i32 {
        let shift = 32 - bits;
        (self.get(letter) << shift) as i32 >> shift
    }

    fn next(&mut self) -> u32 {
        self.long = true;
        self.ext
    }

    /// The next word as an address relative to this instruction.
    fn relative(&mut self) -> u32 {
        self.pc.wrapping_add(self.next()) & 0xff_ffff
    }

    fn near(&self) -> u32 {
        self.pc.wrapping_add_signed(self.signed(b'a', 9)) & 0xff_ffff
    }

    fn space(&self, letter: u8) -> Space {
        if self.bit(letter) { Space::Y } else { Space::X }
    }

    fn ea(&mut self) -> Ea {
        let mode = self.u8(b'M') | self.u8(b'm');
        self.ea_of(mode, self.u8(b'R'))
    }

    fn ea_of(&mut self, mode: u8, r: u8) -> Ea {
        match (mode, r) {
            (6, 4..) => Ea::Imm(self.next()),
            (6, _) => Ea::Abs(self.next()),
            _ => Ea::Ind { mode, r },
        }
    }

    /// An address to write to or jump to, where an immediate makes no sense.
    fn ea_address(&mut self) -> Ea {
        match self.ea() {
            Ea::Imm(address) => Ea::Abs(address),
            ea => ea,
        }
    }

    fn mem(&mut self) -> Place {
        let ea = self.ea_address();
        Place::Mem(self.space(b'S'), ea)
    }

    fn short(&self) -> Place {
        Place::Mem(self.space(b'S'), Ea::Abs(self.get(b'a')))
    }

    /// The upper peripheral registers.
    fn pp(&self) -> Place {
        Place::Mem(self.space(b'S'), Ea::Abs(0xff_ffc0 + self.get(b'p')))
    }

    /// The lower peripheral registers.
    fn qq(&self) -> Place {
        Place::Mem(self.space(b'S'), Ea::Abs(0xff_ff80 + self.get(b'q')))
    }

    fn reg(&self) -> Place {
        Place::Reg(self.u8(b'D'))
    }

    fn count(&self) -> Place {
        Place::Imm(self.get(b'h') << 8 | self.get(b'i'))
    }
}

const PAIR_REG: [u8; 4] = [reg::X0, reg::Y0, reg::X1, reg::Y1];
/// The register pairs of a multiplication, by QQQQ.
const FACTORS: [(u8, u8); 16] = [
    (reg::X0, reg::X0),
    (reg::Y0, reg::Y0),
    (reg::X1, reg::X0),
    (reg::Y1, reg::Y0),
    (reg::X0, reg::Y1),
    (reg::Y0, reg::X0),
    (reg::X1, reg::Y0),
    (reg::Y1, reg::X1),
    (reg::X1, reg::X1),
    (reg::Y1, reg::Y1),
    (reg::X0, reg::X1),
    (reg::Y0, reg::Y1),
    (reg::Y1, reg::X0),
    (reg::X0, reg::Y0),
    (reg::Y0, reg::X1),
    (reg::X1, reg::Y1),
];
const SHIFT_FACTOR: [u8; 4] = [reg::Y1, reg::X0, reg::Y0, reg::X1];
const MULS: [AluOp; 4] = [AluOp::Mpy, AluOp::Mpyr, AluOp::Mac, AluOp::Macr];

/// The first operand of a shift or bit-field instruction.
fn sss(code: u8) -> u8 {
    [reg::NONE, reg::NONE, reg::A1, reg::B1, reg::X0, reg::Y0, reg::X1, reg::Y1][code as usize]
}

fn qqq(code: u8) -> u8 {
    [reg::NONE, reg::NONE, reg::A0, reg::B0, reg::X0, reg::Y0, reg::X1, reg::Y1][code as usize]
}

fn bit_jump(w: &mut Word, place: Place, set: bool, relative: bool, link: bool) -> Op {
    let to = if relative { w.relative() } else { w.next() };
    Op::BitJump { place, bit: w.u8(b'b'), set, to, link }
}

fn bit_op(w: &Word, place: Place, op: BitOp) -> Op {
    Op::Bit { place, bit: w.u8(b'b'), op }
}

fn do_loop(w: &mut Word, count: Place, relative: bool) -> Op {
    let last = if relative { w.relative() } else { w.next() };
    Op::Do { count, last }
}

fn alu_short(w: &Word, op: AluOp) -> Op {
    Op::AluImm { op, d: w.u8(b'd'), imm: w.get(b'i') }
}

fn alu_long(w: &mut Word, op: AluOp) -> Op {
    Op::AluImm { op, d: w.u8(b'd'), imm: w.next() }
}

fn jump(cc: Option<u8>, to: Target, link: bool) -> Op {
    Op::Jump { cc, to, link }
}

/// A move between a register and memory; `W` set means into the register.
fn transfer(w: &Word, space: Space, ea: Ea, reg: u8) -> Op {
    match (w.bit(b'W'), ea) {
        (true, _) => Op::Load { space, ea, dst: reg },
        (false, Ea::Imm(address)) => Op::Store { space, ea: Ea::Abs(address), src: reg },
        (false, _) => Op::Store { space, ea, src: reg },
    }
}

/// A move between a peripheral register and memory; `W` set means to the peripheral.
fn peripheral(w: &Word, io: (Space, u32), mem: (Space, Ea)) -> Op {
    let io = (io.0, Ea::Abs(io.1));
    match (w.bit(b'W'), mem) {
        (true, _) => Op::Copy { from: mem, to: io },
        (false, (space, Ea::Imm(address))) => Op::Copy { from: io, to: (space, Ea::Abs(address)) },
        (false, _) => Op::Copy { from: io, to: mem },
    }
}

type Decoder = fn(&mut Word) -> Op;

#[rustfmt::skip]
const TABLE: &[(&str, u8, Decoder)] = &[
    ("0000000101iiiiii1000d000", 1, |w| alu_short(w, AluOp::Add)),
    ("00000001010000001100d000", 2, |w| alu_long(w, AluOp::Add)),
    ("0000000101iiiiii1000d110", 1, |w| alu_short(w, AluOp::And)),
    ("00000001010000001100d110", 2, |w| alu_long(w, AluOp::And)),
    ("0000000101iiiiii1000d101", 1, |w| alu_short(w, AluOp::Cmp)),
    ("00000001010000001100d101", 2, |w| alu_long(w, AluOp::Cmp)),
    ("0000000101iiiiii1000d011", 1, |w| alu_short(w, AluOp::Eor)),
    ("00000001010000001100d011", 2, |w| alu_long(w, AluOp::Eor)),
    ("0000000101iiiiii1000d010", 1, |w| alu_short(w, AluOp::Or)),
    ("00000001010000001100d010", 2, |w| alu_long(w, AluOp::Or)),
    ("0000000101iiiiii1000d100", 1, |w| alu_short(w, AluOp::Sub)),
    ("00000001010000001100d100", 2, |w| alu_long(w, AluOp::Sub)),
    ("00000000iiiiiiii101110EE", 3, |w| Op::AndControl { imm: w.u8(b'i'), dest: w.u8(b'E') }),
    ("00000000iiiiiiii111110EE", 3, |w| Op::OrControl { imm: w.u8(b'i'), dest: w.u8(b'E') }),

    ("0000110000011101SiiiiiiD", 1, |w| Op::Asl { by: By::Imm(w.u8(b'i')), s: w.u8(b'S'), d: w.u8(b'D') }),
    ("0000110000011110010SsssD", 1, |w| Op::Asl { by: By::Reg(sss(w.u8(b's'))), s: w.u8(b'S'), d: w.u8(b'D') }),
    ("0000110000011100SiiiiiiD", 1, |w| Op::Asr { by: By::Imm(w.u8(b'i')), s: w.u8(b'S'), d: w.u8(b'D') }),
    ("0000110000011110011SsssD", 1, |w| Op::Asr { by: By::Reg(sss(w.u8(b's'))), s: w.u8(b'S'), d: w.u8(b'D') }),
    ("000011000001111010iiiiiD", 1, |w| Op::Lsl { by: By::Imm(w.u8(b'i')), d: w.u8(b'D') }),
    ("00001100000111100001sssD", 1, |w| Op::Lsl { by: By::Reg(sss(w.u8(b's'))), d: w.u8(b'D') }),
    ("000011000001111011iiiiiD", 1, |w| Op::Lsr { by: By::Imm(w.u8(b'i')), d: w.u8(b'D') }),
    ("00001100000111100011sssD", 1, |w| Op::Lsr { by: By::Reg(sss(w.u8(b's'))), d: w.u8(b'D') }),

    ("00001101000100000100CCCC", 5, |w| { let to = w.relative(); jump(Some(w.u8(b'C')), Target::Abs(to), false) }),
    ("00000101CCCC01aaaa0aaaaa", 4, |w| jump(Some(w.u8(b'C')), Target::Abs(w.near()), false)),
    ("0000110100011RRR0100CCCC", 4, |w| jump(Some(w.u8(b'C')), Target::Rel(w.u8(b'R')), false)),
    ("000011010001000011000000", 4, |w| { let to = w.relative(); jump(None, Target::Abs(to), false) }),
    ("00000101000011aaaa0aaaaa", 4, |w| jump(None, Target::Abs(w.near()), false)),
    ("0000110100011RRR11000000", 4, |w| jump(None, Target::Rel(w.u8(b'R')), false)),
    ("00001101000100000000CCCC", 5, |w| { let to = w.relative(); jump(Some(w.u8(b'C')), Target::Abs(to), true) }),
    ("00000101CCCC00aaaa0aaaaa", 4, |w| jump(Some(w.u8(b'C')), Target::Abs(w.near()), true)),
    ("0000110100011RRR0000CCCC", 4, |w| jump(Some(w.u8(b'C')), Target::Rel(w.u8(b'R')), true)),
    ("000011010001000010000000", 5, |w| { let to = w.relative(); jump(None, Target::Abs(to), true) }),
    ("00000101000010aaaa0aaaaa", 4, |w| jump(None, Target::Abs(w.near()), true)),
    ("0000110100011RRR10000000", 4, |w| jump(None, Target::Rel(w.u8(b'R')), true)),
    ("00001110CCCCaaaaaaaaaaaa", 4, |w| jump(Some(w.u8(b'C')), Target::Abs(w.get(b'a')), false)),
    ("0000101011MMMRRR1010CCCC", 4, |w| { let to = w.ea_address(); jump(Some(w.u8(b'C')), Target::Ea(to), false) }),
    ("0000101011MMMRRR10000000", 3, |w| { let to = w.ea_address(); jump(None, Target::Ea(to), false) }),
    ("000011000000aaaaaaaaaaaa", 3, |w| jump(None, Target::Abs(w.get(b'a')), false)),
    ("00001111CCCCaaaaaaaaaaaa", 4, |w| jump(Some(w.u8(b'C')), Target::Abs(w.get(b'a')), true)),
    ("0000101111MMMRRR1010CCCC", 4, |w| { let to = w.ea_address(); jump(Some(w.u8(b'C')), Target::Ea(to), true) }),
    ("0000101111MMMRRR10000000", 3, |w| { let to = w.ea_address(); jump(None, Target::Ea(to), true) }),
    ("000011010000aaaaaaaaaaaa", 3, |w| jump(None, Target::Abs(w.get(b'a')), true)),
    ("000000000000000000001100", 3, |_| Op::Rts),
    ("000000000000000000000100", 3, |_| Op::Rti),

    ("0000101101MMMRRR0S0bbbbb", 2, |w| { let p = w.mem(); bit_op(w, p, BitOp::Change) }),
    ("0000101100aaaaaa0S0bbbbb", 2, |w| bit_op(w, w.short(), BitOp::Change)),
    ("0000101110pppppp0S0bbbbb", 2, |w| bit_op(w, w.pp(), BitOp::Change)),
    ("0000000101qqqqqq0S0bbbbb", 2, |w| bit_op(w, w.qq(), BitOp::Change)),
    ("0000101111DDDDDD010bbbbb", 2, |w| bit_op(w, w.reg(), BitOp::Change)),
    ("0000101001MMMRRR0S0bbbbb", 2, |w| { let p = w.mem(); bit_op(w, p, BitOp::Clear) }),
    ("0000101000aaaaaa0S0bbbbb", 2, |w| bit_op(w, w.short(), BitOp::Clear)),
    ("0000101010pppppp0S0bbbbb", 2, |w| bit_op(w, w.pp(), BitOp::Clear)),
    ("0000000100qqqqqq0S0bbbbb", 2, |w| bit_op(w, w.qq(), BitOp::Clear)),
    ("0000101011DDDDDD010bbbbb", 2, |w| bit_op(w, w.reg(), BitOp::Clear)),
    ("0000101001MMMRRR0S1bbbbb", 2, |w| { let p = w.mem(); bit_op(w, p, BitOp::Set) }),
    ("0000101000aaaaaa0S1bbbbb", 2, |w| bit_op(w, w.short(), BitOp::Set)),
    ("0000101010pppppp0S1bbbbb", 2, |w| bit_op(w, w.pp(), BitOp::Set)),
    ("0000000100qqqqqq0S1bbbbb", 2, |w| bit_op(w, w.qq(), BitOp::Set)),
    ("0000101011DDDDDD011bbbbb", 2, |w| bit_op(w, w.reg(), BitOp::Set)),
    ("0000101101MMMRRR0S1bbbbb", 2, |w| { let p = w.mem(); bit_op(w, p, BitOp::Test) }),
    ("0000101100aaaaaa0S1bbbbb", 2, |w| bit_op(w, w.short(), BitOp::Test)),
    ("0000101110pppppp0S1bbbbb", 2, |w| bit_op(w, w.pp(), BitOp::Test)),
    ("0000000101qqqqqq0S1bbbbb", 2, |w| bit_op(w, w.qq(), BitOp::Test)),
    ("0000101111DDDDDD011bbbbb", 2, |w| bit_op(w, w.reg(), BitOp::Test)),

    ("0000110010mmmRRR0S0bbbbb", 5, |w| { let p = w.mem(); bit_jump(w, p, false, true, false) }),
    ("0000110010aaaaaa1S0bbbbb", 5, |w| { let p = w.short(); bit_jump(w, p, false, true, false) }),
    ("0000110011pppppp0S0bbbbb", 5, |w| { let p = w.pp(); bit_jump(w, p, false, true, false) }),
    ("0000010010qqqqqq0S0bbbbb", 5, |w| { let p = w.qq(); bit_jump(w, p, false, true, false) }),
    ("0000110011DDDDDD100bbbbb", 5, |w| { let p = w.reg(); bit_jump(w, p, false, true, false) }),
    ("0000110010mmmRRR0S1bbbbb", 5, |w| { let p = w.mem(); bit_jump(w, p, true, true, false) }),
    ("0000110010aaaaaa1S1bbbbb", 5, |w| { let p = w.short(); bit_jump(w, p, true, true, false) }),
    ("0000110011pppppp0S1bbbbb", 5, |w| { let p = w.pp(); bit_jump(w, p, true, true, false) }),
    ("0000010010qqqqqq0S1bbbbb", 5, |w| { let p = w.qq(); bit_jump(w, p, true, true, false) }),
    ("0000110011DDDDDD101bbbbb", 5, |w| { let p = w.reg(); bit_jump(w, p, true, true, false) }),
    ("0000110110mmmRRR0S0bbbbb", 5, |w| { let p = w.mem(); bit_jump(w, p, false, true, true) }),
    ("0000110110aaaaaa1S0bbbbb", 5, |w| { let p = w.short(); bit_jump(w, p, false, true, true) }),
    ("0000010010qqqqqq1S0bbbbb", 5, |w| { let p = w.qq(); bit_jump(w, p, false, true, true) }),
    ("0000110111pppppp0S0bbbbb", 5, |w| { let p = w.pp(); bit_jump(w, p, false, true, true) }),
    ("0000110111DDDDDD100bbbbb", 5, |w| { let p = w.reg(); bit_jump(w, p, false, true, true) }),
    ("0000110110mmmRRR0S1bbbbb", 5, |w| { let p = w.mem(); bit_jump(w, p, true, true, true) }),
    ("0000110110aaaaaa1S1bbbbb", 5, |w| { let p = w.short(); bit_jump(w, p, true, true, true) }),
    ("0000110111pppppp0S1bbbbb", 5, |w| { let p = w.pp(); bit_jump(w, p, true, true, true) }),
    ("0000010010qqqqqq1S1bbbbb", 5, |w| { let p = w.qq(); bit_jump(w, p, true, true, true) }),
    ("0000110111DDDDDD101bbbbb", 5, |w| { let p = w.reg(); bit_jump(w, p, true, true, true) }),
    ("0000101001mmmRRR1S0bbbbb", 4, |w| { let p = w.mem(); bit_jump(w, p, false, false, false) }),
    ("0000101000aaaaaa1S0bbbbb", 4, |w| { let p = w.short(); bit_jump(w, p, false, false, false) }),
    ("0000101010pppppp1S0bbbbb", 4, |w| { let p = w.pp(); bit_jump(w, p, false, false, false) }),
    ("0000000110qqqqqq1S0bbbbb", 4, |w| { let p = w.qq(); bit_jump(w, p, false, false, false) }),
    ("0000101011DDDDDD000bbbbb", 4, |w| { let p = w.reg(); bit_jump(w, p, false, false, false) }),
    ("0000101101mmmRRR1S0bbbbb", 4, |w| { let p = w.mem(); bit_jump(w, p, false, false, true) }),
    ("0000101100aaaaaa1S0bbbbb", 4, |w| { let p = w.short(); bit_jump(w, p, false, false, true) }),
    ("0000101110pppppp1S0bbbbb", 4, |w| { let p = w.pp(); bit_jump(w, p, false, false, true) }),
    ("0000000111qqqqqq1S0bbbbb", 4, |w| { let p = w.qq(); bit_jump(w, p, false, false, true) }),
    ("0000101111DDDDDD000bbbbb", 4, |w| { let p = w.reg(); bit_jump(w, p, false, false, true) }),
    ("0000101001mmmRRR1S1bbbbb", 4, |w| { let p = w.mem(); bit_jump(w, p, true, false, false) }),
    ("0000101000aaaaaa1S1bbbbb", 4, |w| { let p = w.short(); bit_jump(w, p, true, false, false) }),
    ("0000101010pppppp1S1bbbbb", 4, |w| { let p = w.pp(); bit_jump(w, p, true, false, false) }),
    ("0000000110qqqqqq1S1bbbbb", 4, |w| { let p = w.qq(); bit_jump(w, p, true, false, false) }),
    ("0000101011DDDDDD001bbbbb", 4, |w| { let p = w.reg(); bit_jump(w, p, true, false, false) }),
    ("0000101101mmmRRR1S1bbbbb", 4, |w| { let p = w.mem(); bit_jump(w, p, true, false, true) }),
    ("0000101100aaaaaa1S1bbbbb", 4, |w| { let p = w.short(); bit_jump(w, p, true, false, true) }),
    ("0000101110pppppp1S1bbbbb", 4, |w| { let p = w.pp(); bit_jump(w, p, true, false, true) }),
    ("0000000111qqqqqq1S1bbbbb", 4, |w| { let p = w.qq(); bit_jump(w, p, true, false, true) }),
    ("0000101111DDDDDD001bbbbb", 4, |w| { let p = w.reg(); bit_jump(w, p, true, false, true) }),

    ("0000011001mmmRRR0S000000", 5, |w| { let c = w.mem(); do_loop(w, c, false) }),
    ("0000011000aaaaaa0S000000", 5, |w| { let c = w.short(); do_loop(w, c, false) }),
    ("00000110iiiiiiii1000hhhh", 5, |w| { let c = w.count(); do_loop(w, c, false) }),
    ("0000011011DDDDDD00000000", 5, |w| { let c = w.reg(); do_loop(w, c, false) }),
    ("000000000000001000000011", 4, |w| Op::DoForever { last: w.next() }),
    ("0000011001mmmRRR0S010000", 5, |w| { let c = w.mem(); do_loop(w, c, true) }),
    ("0000011000aaaaaa0S010000", 5, |w| { let c = w.short(); do_loop(w, c, true) }),
    ("00000110iiiiiiii1001hhhh", 5, |w| { let c = w.count(); do_loop(w, c, true) }),
    ("0000011011DDDDDD00010000", 5, |w| { let c = w.reg(); do_loop(w, c, true) }),
    ("000000000000001000000010", 4, |w| Op::DoForever { last: w.relative() }),
    ("000000000000000010001100", 1, |_| Op::EndDo),
    ("00000000000000100001CCCC", 5, |w| Op::Break { cc: w.u8(b'C') }),
    ("0000011001mmmRRR0S100000", 5, |w| Op::Rep { count: w.mem() }),
    ("0000011000aaaaaa0S100000", 5, |w| Op::Rep { count: w.short() }),
    ("00000110iiiiiiii1010hhhh", 5, |w| Op::Rep { count: w.count() }),
    ("0000011011DDDDDD00100000", 5, |w| Op::Rep { count: w.reg() }),

    ("0000001aaaaaaRRR1asWDDDD", 2, |w| transfer(w, w.space(b's'), Ea::Disp { r: w.u8(b'R'), by: w.signed(b'a', 7) }, w.u8(b'D'))),
    ("0000101s01110RRR1WDDDDDD", 3, |w| { let by = w.next() as i32; transfer(w, w.space(b's'), Ea::Disp { r: w.u8(b'R'), by }, w.u8(b'D')) }),
    ("00000101W1MMMRRR0s1ddddd", 1, |w| { let ea = w.ea(); transfer(w, w.space(b's'), ea, 0x20 | w.u8(b'd')) }),
    ("00000101W0aaaaaa0s1ddddd", 1, |w| transfer(w, w.space(b's'), Ea::Abs(w.get(b'a')), 0x20 | w.u8(b'd'))),
    ("00000100W1eeeeee101ddddd", 1, |w| {
        let (e, d) = (w.u8(b'e'), 0x20 | w.u8(b'd'));
        if w.bit(b'W') { Op::MoveReg { src: e, dst: d } } else { Op::MoveReg { src: d, dst: e } }
    }),
    ("00000101iiiiiiii101ddddd", 1, |w| Op::LoadConst { dst: 0x20 | w.u8(b'd'), value: w.get(b'i') }),
    ("00000111W1MMMRRR10dddddd", 6, |w| { let ea = w.ea_address(); transfer(w, Space::P, ea, w.u8(b'd')) }),
    ("00000111W0aaaaaa00dddddd", 6, |w| transfer(w, Space::P, Ea::Abs(w.get(b'a')), w.u8(b'd'))),
    ("0000100sW1MMMRRR1Spppppp", 2, |w| { let ea = w.ea(); peripheral(w, (w.space(b's'), 0xff_ffc0 + w.get(b'p')), (w.space(b'S'), ea)) }),
    ("00000111W1MMMRRR0Sqqqqqq", 2, |w| { let ea = w.ea(); peripheral(w, (Space::X, 0xff_ff80 + w.get(b'q')), (w.space(b'S'), ea)) }),
    ("00000111W0MMMRRR1Sqqqqqq", 2, |w| { let ea = w.ea(); peripheral(w, (Space::Y, 0xff_ff80 + w.get(b'q')), (w.space(b'S'), ea)) }),
    ("0000100sW1MMMRRR01pppppp", 6, |w| { let ea = w.ea_address(); peripheral(w, (w.space(b's'), 0xff_ffc0 + w.get(b'p')), (Space::P, ea)) }),
    ("000000001WMMMRRR0sqqqqqq", 6, |w| { let ea = w.ea_address(); peripheral(w, (w.space(b's'), 0xff_ff80 + w.get(b'q')), (Space::P, ea)) }),
    ("0000100sW1dddddd00pppppp", 1, |w| io_reg(w, w.space(b's'), 0xff_ffc0 + w.get(b'p'))),
    ("00000100W1dddddd1q0qqqqq", 1, |w| io_reg(w, Space::X, 0xff_ff80 + w.get(b'q'))),
    ("00000100W1dddddd0q1qqqqq", 1, |w| io_reg(w, Space::Y, 0xff_ff80 + w.get(b'q'))),
    ("00000100010MMRRR000ddddd", 3, |w| Op::Lua { mode: w.u8(b'M'), r: w.u8(b'R'), dst: w.u8(b'd') }),
    ("0000010000aaaRRRaaaadddd", 3, |w| {
        let d = w.u8(b'd');
        Op::Lea { r: w.u8(b'R'), by: w.signed(b'a', 7), dst: if d & 8 != 0 { reg::N0 } else { reg::R0 } + (d & 7) }
    }),
    ("0000010011000RRR000ddddd", 3, |w| Op::Lea { r: w.u8(b'R'), by: w.pc as i32, dst: w.u8(b'd') }),
    ("0000010001000000010ddddd", 3, |w| Op::LoadConst { value: w.relative(), dst: w.u8(b'd') }),

    ("00000001000sssss11QQdk10", 1, |w| mul_shift(w, AluOp::Mac)),
    ("00000001000sssss11QQdk11", 1, |w| mul_shift(w, AluOp::Macr)),
    ("00000001000sssss11QQdk00", 1, |w| mul_shift(w, AluOp::Mpy)),
    ("00000001000sssss11QQdk01", 1, |w| mul_shift(w, AluOp::Mpyr)),
    ("000000010100000111qqdkoo", 2, |w| Op::MulImm {
        op: MULS[w.get(b'o') as usize], neg: w.bit(b'k'), d: w.u8(b'd'), src: PAIR_REG[w.get(b'q') as usize], by: w.next(),
    }),
    ("00000001001001101sdkQQQQ", 1, |w| mul_mixed(w, true)),
    ("00000001001001111sdkQQQQ", 1, |w| mul_mixed(w, false)),
    ("000000010010010s1sdkQQQQ", 1, |w| {
        let (s1, s2) = FACTORS[w.get(b'Q') as usize];
        let ss = w.get(b's');
        Op::Dmac { neg: w.bit(b'k'), u1: ss & 1 != 0, u2: ss & 2 != 0, d: w.u8(b'd'), s1, s2 }
    }),

    ("00000000000000000000100d", 1, |w| Op::Inc { d: w.u8(b'd') }),
    ("00000000000000000000101d", 1, |w| Op::Dec { d: w.u8(b'd') }),
    ("000000011000000001JJd000", 1, |w| Op::Div { s: PAIR_REG[w.get(b'J') as usize], d: w.u8(b'd') }),
    ("0000000111011RRR0001d101", 5, |w| Op::Norm { r: w.u8(b'R'), d: w.u8(b'd') }),
    ("00001100000111100010sssD", 1, |w| Op::Normf { s: sss(w.u8(b's')), d: w.u8(b'D') }),
    ("0000110000011110000000SD", 1, |w| Op::Clb { s: w.u8(b'S'), d: w.u8(b'D') }),
    ("0000110000011010000sSSSD", 1, |w| Op::Extract { field: Field::Reg(sss(w.u8(b'S'))), s: w.u8(b's'), d: w.u8(b'D'), signed: true }),
    ("0000110000011000000s000D", 2, |w| Op::Extract { field: Field::Imm(w.next()), s: w.u8(b's'), d: w.u8(b'D'), signed: true }),
    ("0000110000011010100sSSSD", 1, |w| Op::Extract { field: Field::Reg(sss(w.u8(b'S'))), s: w.u8(b's'), d: w.u8(b'D'), signed: false }),
    ("0000110000011000100s000D", 2, |w| Op::Extract { field: Field::Imm(w.next()), s: w.u8(b's'), d: w.u8(b'D'), signed: false }),
    ("00001100000110110qqqSSSD", 1, |w| Op::Insert { field: Field::Reg(sss(w.u8(b'S'))), s: qqq(w.u8(b'q')), d: w.u8(b'D') }),
    ("00001100000110010qqq000D", 2, |w| Op::Insert { field: Field::Imm(w.next()), s: qqq(w.u8(b'q')), d: w.u8(b'D') }),
    ("00001100000110111000sssD", 1, |w| Op::Merge { s: sss(w.u8(b's')), d: w.u8(b'D') }),
    ("00001100000111111111gggd", 1, |w| {
        let d = w.u8(b'd');
        let g = w.u8(b'g');
        Op::CmpU { s: if g == 0 { reg::A + (d ^ 1) } else { sss(g) }, d }
    }),
    ("00000010CCCC00000JJJd000", 1, |w| tcc(w, true, false)),
    ("00000011CCCC0ttt0JJJdTTT", 1, |w| tcc(w, true, true)),
    ("00000010CCCC1ttt00000TTT", 1, |w| tcc(w, false, true)),
    ("0000101S11MMMRRR110i0000", 1, |w| { let ea = w.ea_address(); Op::Viterbi { s: w.u8(b'S'), ea, bit: w.u8(b'i') } }),
    ("000000000000000010000110", 1, |_| Op::Stop),
    ("000000000000000010000111", 1, |_| Op::Stop),
    ("0000101111MMMRRR10000001", 1, |w| { let ea = w.ea_address(); cache_lock(ea) }),
    ("0000101011MMMRRR10000001", 1, |w| { let ea = w.ea_address(); cache_lock(ea) }),
    ("00000000000000000000111u", 1, |w| { w.next(); Op::Nop }),
];

/// The program has no cache to lock, but the address register still moves.
fn cache_lock(ea: Ea) -> Op {
    match ea {
        Ea::Ind { mode, r } => Op::Parallel(alu(0), Move::Update { mode, r }),
        _ => Op::Nop,
    }
}

fn io_reg(w: &Word, space: Space, address: u32) -> Op {
    let reg = w.u8(b'd');
    if w.bit(b'W') {
        Op::Store { space, ea: Ea::Abs(address), src: reg }
    } else {
        Op::Load { space, ea: Ea::Abs(address), dst: reg }
    }
}

fn mul_shift(w: &Word, op: AluOp) -> Op {
    Op::MulShift { op, neg: w.bit(b'k'), d: w.u8(b'd'), src: SHIFT_FACTOR[w.get(b'Q') as usize], shift: w.u8(b's') }
}

fn mul_mixed(w: &Word, mac: bool) -> Op {
    let (s1, s2) = FACTORS[w.get(b'Q') as usize];
    Op::MulMixed { mac, neg: w.bit(b'k'), u1: w.bit(b's'), d: w.u8(b'd'), s1, s2 }
}

fn tcc(w: &Word, acc: bool, r: bool) -> Op {
    let d = w.u8(b'd');
    let src = match w.get(b'J') {
        0 => reg::A + (d ^ 1),
        jjj @ 4.. => PAIR_REG[(jjj & 3) as usize],
        _ => return Op::Nop,
    };
    Op::Tcc { cc: w.u8(b'C'), acc: acc.then_some((src, d)), r: r.then(|| (w.u8(b't'), w.u8(b'T'))) }
}

struct Entry {
    mask: u32,
    value: u32,
}

const fn entry(template: &str) -> Entry {
    let bytes = template.as_bytes();
    assert!(bytes.len() == 24);
    let (mut mask, mut value, mut i) = (0, 0, 0);
    while i < 24 {
        let bit = 1 << (23 - i);
        if bytes[i] == b'0' || bytes[i] == b'1' {
            mask |= bit;
        }
        if bytes[i] == b'1' {
            value |= bit;
        }
        i += 1;
    }
    Entry { mask, value }
}

const ENTRIES: [Entry; TABLE.len()] = {
    let mut entries = [const { Entry { mask: 0, value: 0 } }; TABLE.len()];
    let mut i = 0;
    while i < TABLE.len() {
        entries[i] = entry(TABLE[i].0);
        i += 1;
    }
    entries
};

/// The table's rows that can match, by the instruction's bits 16 to 19.
struct Buckets {
    rows: [[u8; 40]; 16],
    len: [u8; 16],
}

static BUCKETS: Buckets = {
    let mut b = Buckets { rows: [[0; 40]; 16], len: [0; 16] };
    let mut i = 0;
    while i < TABLE.len() {
        let mut key = 0;
        while key < 16 {
            if (key as u32) << 16 & ENTRIES[i].mask == ENTRIES[i].value & 0xf_0000 {
                b.rows[key][b.len[key] as usize] = i as u8;
                b.len[key] += 1;
            }
            key += 1;
        }
        i += 1;
    }
    b
};

/// Decodes the instruction `op` at `pc`; `ext` is the word behind it.
pub fn decode(op: u32, ext: u32, pc: u32) -> Slot {
    if op >= 0x10_0000 || op & 0xfe_4000 == 0x08_0000 {
        return parallel(op, ext);
    }
    let key = (op >> 16) as usize & 15;
    for &row in &BUCKETS.rows[key][..BUCKETS.len[key] as usize] {
        let row = row as usize;
        if op & ENTRIES[row].mask != ENTRIES[row].value {
            continue;
        }
        let (template, cycles, decoder) = TABLE[row];
        let mut w = Word { op, ext, pc, template, long: false };
        let takes = |letter| template.as_bytes().contains(&letter);
        if op >> 11 & 7 == 6 && (takes(b'm') || takes(b'M') && template.as_bytes()[10] == b'M' && op >> 8 & 3 != 0) {
            continue;
        }
        let op = decoder(&mut w);
        return Slot::new(op, 1 + w.long as u8, cycles);
    }
    Slot::new(Op::Nop, 1, 1)
}

fn alu(byte: u8) -> Alu {
    use AluOp::*;
    let d = byte >> 3 & 1;
    let row = byte >> 4 & 7;
    let col = (byte & 7) as usize;
    let other = reg::A + (d ^ 1);
    if byte & 0x80 != 0 {
        let (s1, s2) = FACTORS[row as usize];
        return Alu { op: MULS[col & 3], neg: byte & 4 != 0, s1, s2, d };
    }
    let (op, s1) = match row {
        0 => ([None, Tfr, Addr, Tst, None, Cmp, Subr, Cmpm][col], other),
        1 => ([Add, Rnd, Addl, Clr, Sub, if d == 0 { Maxm } else { Max }, Subl, Not][col], other),
        2 => ([Add, Adc, Asr, Lsr, Sub, Sbc, Abs, Ror][col], reg::X),
        3 => ([Add, Adc, Asl, Lsl, Sub, Sbc, Neg, Rol][col], reg::Y),
        _ => ([Add, Tfr, Or, Eor, Sub, Cmp, And, Cmpm][col], PAIR_REG[row as usize & 3]),
    };
    Alu { op, neg: false, s1, s2: 0, d }
}

fn parallel(op: u32, ext: u32) -> Slot {
    let alu = alu(op as u8);
    let mut w = Word { op, ext, pc: 0, template: "", long: false };
    let mode = (op >> 11 & 7) as u8;
    let r = (op >> 8 & 7) as u8;
    let short = Ea::Abs(op >> 8 & 0x3f);
    let load = op & 1 << 15 != 0;
    let acc = |bit: u32| reg::A + (op >> bit & 1) as u8;
    let x_reg = |code: u32| [reg::X0, reg::X1, reg::A, reg::B][code as usize & 3];
    let y_reg = |code: u32| [reg::Y0, reg::Y1, reg::A, reg::B][code as usize & 3];
    let address = |ea: Ea| if let Ea::Imm(a) = ea { Ea::Abs(a) } else { ea };
    let mv = match op >> 20 {
        0 => Move::Swap {
            space: if load { Space::Y } else { Space::X },
            ea: address(w.ea_of(mode, r)),
            acc: (op >> 16 & 1) as u8,
        },
        1 => {
            let ea = w.ea_of(mode, r);
            let (space, reg, src2, dst2) = if op & 1 << 14 != 0 {
                (Space::Y, y_reg(op >> 16), acc(19), reg::X0 + (op >> 18 & 1) as u8)
            } else {
                (Space::X, x_reg(op >> 18), acc(17), reg::Y0 + (op >> 16 & 1) as u8)
            };
            if load {
                Move::LoadAndReg { space, ea, dst: reg, src2, dst2 }
            } else {
                Move::StoreAndReg { space, ea: address(ea), src: reg, src2, dst2 }
            }
        }
        2 | 3 => match op >> 8 {
            0x2000 => return Slot::new(Op::Alu(alu), 1, 1),
            0x2020..=0x203f => {
                let ifcc = Op::IfCc { cc: (op >> 8 & 15) as u8, update: op & 0x1000 != 0, alu };
                return Slot::new(ifcc, 1, 1);
            }
            0x2040..=0x205f => Move::Update { mode: mode & 3, r },
            0x2001..=0x201f | 0x2060..=0x23ff => Move::Reg { src: (op >> 13 & 0x1f) as u8, dst: (op >> 8 & 0x1f) as u8 },
            _ => {
                let dst = (op >> 16 & 0x1f) as u8;
                let fraction = matches!(dst, reg::X0..=reg::Y1 | reg::A | reg::B);
                Move::Imm { dst, value: (op >> 8 & 0xff) << if fraction { 16 } else { 0 } }
            }
        },
        4..=7 => {
            let ea = if op & 1 << 14 != 0 { w.ea_of(mode, r) } else { short };
            if op & 0xf4_0000 == 0x40_0000 {
                let pair = (op >> 16 & 3 | op >> 17 & 4) as u8;
                if load {
                    Move::LoadLong { ea: address(ea), pair }
                } else {
                    Move::StoreLong { ea: address(ea), pair }
                }
            } else {
                let space = if op & 1 << 19 != 0 { Space::Y } else { Space::X };
                let reg = (op >> 16 & 7 | op >> 17 & 0x18) as u8;
                match ea {
                    Ea::Imm(value) if load => Move::Imm { dst: reg, value },
                    _ if load => Move::Load { space, ea, dst: reg },
                    _ => Move::Store { space, ea: address(ea), src: reg },
                }
            }
        }
        _ => {
            let mode_of = |mm: u32| if mm & 3 == 0 { 4 } else { (mm & 3) as u8 };
            Move::XandY {
                x: XyHalf { mode: mode_of(op >> 11), r, reg: x_reg(op >> 18), load },
                y: XyHalf {
                    mode: mode_of(op >> 20),
                    r: (op >> 13 & 3) as u8 | (r & 4 ^ 4),
                    reg: y_reg(op >> 16),
                    load: op & 1 << 22 != 0,
                },
            }
        }
    };
    let (op, extra) = match mv {
        Move::Update { .. } => (Op::Parallel(alu, mv), 0),
        _ => (Op::Parallel(alu, mv), w.long as u8),
    };
    Slot::new(op, 1 + w.long as u8, 1 + extra)
}
