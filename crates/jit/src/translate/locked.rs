//! LOCKed instructions for guests with several CPUs, on the atomics of ARM's
//! LSE extension. One that ARM cannot do atomically because it crosses 16
//! bytes faults, and the host runs it with the other CPUs stopped.

use a64::{Logic, Reg, Size, Width, ZR, sysreg};
use x86::decode::{Insn, Rep};

use super::{Emit, Ow, T_A, T_ADDR, T_B, T_C, T_D, T_E, T_LIN, T_RES, flags};
use crate::runtime::guest_reg;

const OLD_NZCV: Reg = Reg(5);
const NEW_NZCV: Reg = Reg(6);
const OPERAND: Reg = Reg(1);

impl Emit {
    /// The register that addresses a locked operand of width `w` at T_ADDR,
    /// after checks that it can be written.
    pub(super) fn locked_at(&mut self, w: Width) -> Reg {
        self.stored = true;
        if self.seg.is_none() {
            return T_ADDR;
        }
        self.seg_lin(w, true);
        T_LIN
    }

    /// False leaves the instruction to the interpreter.
    pub(super) fn locked(&mut self, insn: &Insn) -> bool {
        let Some(m) = insn.mem else { return false };
        if insn.rep != Rep::None {
            return false;
        }
        let (op, reg) = (insn.op, insn.reg());
        let w = Ow::of(op, insn.op32);
        match op {
            0x00..=0x37 if op & 7 < 2 => {
                if !self.ea(insn, &m) {
                    return false;
                }
                let b = self.read_gpr(w, reg, T_B);
                self.locked_alu((op >> 3) as usize & 7, w, b);
            }
            0x80..=0x83 if reg != 7 => {
                if !self.ea(insn, &m) {
                    return false;
                }
                let imm = if op == 0x81 { insn.imm } else { insn.imm as u8 as i8 as i32 as u32 };
                self.a.mov_imm(Size::W, T_B, imm as u64 & w.mask());
                self.locked_alu(reg, w, T_B);
            }
            0x86 | 0x87 => {
                if !self.ea(insn, &m) {
                    return false;
                }
                let v = self.read_gpr(w, reg, T_B);
                let at = self.locked_at(w.mem());
                self.a.swpal(w.mem(), v, T_A, at);
                self.write_gpr(w, reg, T_A);
            }
            0xf6 | 0xf7 if reg == 2 => {
                if !self.ea(insn, &m) {
                    return false;
                }
                self.a.mov_imm(Size::W, T_B, w.mask());
                let at = self.locked_at(w.mem());
                self.a.ldeoral(w.mem(), T_B, T_A, at);
            }
            0xf6 | 0xf7 if reg == 3 => {
                if !self.ea(insn, &m) {
                    return false;
                }
                self.locked_loop(w, |e| match w {
                    Ow::D => e.not_neg(true, T_RES, T_A),
                    _ => {
                        e.alu(5, w, ZR, T_A);
                    }
                });
            }
            0xfe | 0xff if reg < 2 => {
                if !self.ea(insn, &m) {
                    return false;
                }
                let dec = reg == 1;
                self.a.mov_imm(Size::W, T_B, if dec { w.mask() } else { 1 });
                let at = self.locked_at(w.mem());
                self.a.ldaddal(w.mem(), T_B, T_A, at);
                match w {
                    Ow::D => self.inc_dec(dec, T_RES, T_A),
                    Ow::H => self.inc_dec_narrow(dec, T_A, 16),
                    Ow::B => self.inc_dec_narrow(dec, T_A, 8),
                }
            }
            0x1ab | 0x1b3 | 0x1bb if insn.op32 && self.seg.is_none() => {
                if !self.ea(insn, &m) {
                    return false;
                }
                let idx = guest_reg(reg);
                self.a.asr_imm(Size::W, T_B, idx, 5);
                self.a.add_shift(Size::W, T_ADDR, T_ADDR, T_B, a64::Shift::Lsl, 2);
                let ok = self.a.logic_imm(Logic::And, Size::W, T_C, idx, 31);
                assert!(ok);
                self.locked_bit((op as usize >> 3) & 3, Ow::D);
            }
            0x1ba if reg > 4 => {
                if !self.ea(insn, &m) {
                    return false;
                }
                self.a.movz(Size::W, T_C, insn.imm & if insn.op32 { 31 } else { 15 }, 0);
                self.locked_bit(reg - 4, if insn.op32 { Ow::D } else { Ow::H });
            }
            0x1c0 | 0x1c1 => {
                if !self.ea(insn, &m) {
                    return false;
                }
                let b = self.read_gpr(w, reg, T_B);
                let at = self.locked_at(w.mem());
                self.a.ldaddal(w.mem(), b, T_E, at);
                self.a.mov(Size::W, T_A, T_E);
                self.alu(0, w, T_A, b);
                self.write_gpr(w, reg, T_E);
            }
            0x1b0 | 0x1b1 => {
                if !self.ea(insn, &m) {
                    return false;
                }
                let new = self.read_gpr(w, reg, T_D);
                let acc = self.read_gpr(w, 0, T_B);
                self.a.mov(Size::W, T_E, acc);
                let at = self.locked_at(w.mem());
                self.a.casal(w.mem(), T_E, new, at);
                self.need = flags::ALL;
                self.alu(7, w, acc, T_E);
                self.locked_failure();
                self.write_gpr(w, 0, T_E);
            }
            0x1c7 if reg == 1 && self.seg.is_none() => {
                if !self.ea(insn, &m) {
                    return false;
                }
                let pair = |e: &mut Self, dst: Reg, lo: usize, hi: usize| {
                    e.a.mov(Size::W, dst, guest_reg(lo));
                    e.a.bfi(Size::X, dst, guest_reg(hi), 32, 32);
                };
                pair(self, T_A, 0, 2);
                pair(self, T_B, 3, 1);
                self.a.mov(Size::X, T_E, T_A);
                let at = self.locked_at(Width::X);
                self.a.casal(Width::X, T_E, T_B, at);
                self.a.eor(Size::X, T_A, T_A, T_E);
                self.a.mov(Size::W, guest_reg(0), T_E);
                self.a.lsr_imm(Size::X, guest_reg(2), T_E, 32);
                let (differ, done) = (self.a.label(), self.a.label());
                self.a.movz(Size::W, T_C, 4, 0);
                self.a.cbz(Size::X, T_A, done);
                self.a.bind(differ);
                self.a.dmb(0xb);
                self.a.mov(Size::W, T_C, ZR);
                self.a.bind(done);
                self.a.rmif(T_C, 0, 0b0100);
            }
            _ => return false,
        }
        true
    }

    /// A compare-and-swap that stores nothing only orders later accesses on
    /// ARM, while it is a full barrier on x86. Runs with Z set when it stored.
    fn locked_failure(&mut self) {
        let done = self.a.label();
        self.a.b_cond(a64::Cond::Eq, done);
        self.a.dmb(0xb);
        self.a.bind(done);
    }

    /// Group-1 operation `op` (not CMP) of the operand at T_ADDR and `b`.
    fn locked_alu(&mut self, op: usize, w: Ow, b: Reg) {
        if matches!(op, 2 | 3) {
            self.a.mov(Size::W, OPERAND, b);
            return self.locked_loop(w, |e| {
                e.alu(op, w, T_A, OPERAND);
            });
        }
        let at = self.locked_at(w.mem());
        match op {
            0 => self.a.ldaddal(w.mem(), b, T_A, at),
            1 => self.a.ldsetal(w.mem(), b, T_A, at),
            4 => {
                self.a.mvn(Size::W, T_C, b);
                self.a.ldclral(w.mem(), T_C, T_A, at);
            }
            5 => {
                self.a.neg(Size::W, T_C, b);
                self.a.ldaddal(w.mem(), T_C, T_A, at);
            }
            _ => self.a.ldeoral(w.mem(), b, T_A, at),
        }
        self.alu(op, w, T_A, b);
    }

    /// Sets (1), clears (2) or flips (3) bit T_C of the operand at T_ADDR; CF
    /// becomes what it was.
    fn locked_bit(&mut self, kind: usize, w: Ow) {
        self.a.movz(Size::W, T_D, 1, 0);
        self.a.lslv(Size::W, T_D, T_D, T_C);
        let at = self.locked_at(w.mem());
        match kind {
            1 => self.a.ldsetal(w.mem(), T_D, T_A, at),
            2 => self.a.ldclral(w.mem(), T_D, T_A, at),
            _ => self.a.ldeoral(w.mem(), T_D, T_A, at),
        }
        self.a.lsrv(Size::W, T_B, T_A, T_C);
        let ok = self.a.logic_imm(Logic::And, Size::W, T_B, T_B, 1);
        assert!(ok);
        let ok = self.a.logic_imm(Logic::Eor, Size::W, T_B, T_B, 1);
        assert!(ok);
        self.a.lsl_imm(Size::W, T_B, T_B, 1);
        self.a.rmif(T_B, 0, 0b0010);
    }

    /// Replaces the operand at T_ADDR by what `f` makes of T_A in T_RES,
    /// again if it changed meanwhile.
    fn locked_loop(&mut self, w: Ow, f: impl Fn(&mut Self)) {
        let at = self.locked_at(w.mem());
        let (again, done) = (self.a.label(), self.a.label());
        self.a.mrs(OLD_NZCV, sysreg::NZCV);
        self.a.bind(again);
        self.a.ldr(w.mem(), T_A, at, 0);
        f(self);
        // The store can still fault, and then the instruction starts over.
        self.a.mrs(NEW_NZCV, sysreg::NZCV);
        self.a.msr(sysreg::NZCV, OLD_NZCV);
        self.a.mov(Size::W, T_B, T_A);
        self.a.casal(w.mem(), T_B, T_RES, at);
        self.a.eor(Size::W, T_B, T_B, T_A);
        self.a.cbz(Size::W, T_B, done);
        self.a.b(again);
        self.a.bind(done);
        self.a.msr(sysreg::NZCV, NEW_NZCV);
    }
}
