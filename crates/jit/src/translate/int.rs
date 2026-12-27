//! Integer instructions that flat and segmented code translate alike and that
//! compilers seldom use: rotates through carry by any count, 16-bit double
//! shifts and bit scans, the BCD adjustments, ENTER with levels, BOUND and ARPL.

use a64::{Cond, Logic, Reg, Shift, Size, Width, ZR};
use x86::decode::{Insn, MemOperand, Rep};

use super::{Emit, Ow, SS, SegKind, Step, T_A, T_ADDR, T_B, T_C, T_D, T_E, T_RES};
use crate::runtime::{AF_AUX, PF_RESULT, guest_reg};

impl Emit {
    /// Translates `insn` when it is one of this file's; None leaves it to the others.
    pub(super) fn int_insn(&mut self, insn: &Insn, eip: u32) -> Option<Step> {
        if insn.rep != Rep::None {
            return None;
        }
        let (op, reg) = (insn.op, insn.reg());
        let ow = if insn.op32 { Ow::D } else { Ow::H };
        let protected = self.seg.is_none_or(|s| s.kind == SegKind::Pm);
        match op {
            0xc0 | 0xc1 | 0xd0..=0xd3 if matches!(reg, 2 | 3) => {
                let count = match op {
                    0xc0 | 0xc1 => Some(insn.imm),
                    0xd0 | 0xd1 => Some(1),
                    _ => None,
                };
                self.rotate_carry(insn, Ow::of(op, insn.op32), count)?;
            }
            0x1a4 | 0x1a5 | 0x1ac | 0x1ad if !insn.op32 => self.double_shift16(insn)?,
            0x1bc | 0x1bd if !insn.op32 => self.bit_scan16(insn)?,
            0x1b7 | 0x1bf if !insn.op32 => {
                let v = self.rm_w(insn, Ow::H, false)?;
                self.write_gpr(Ow::H, reg, v);
            }
            0x1c8..=0x1cf if !insn.op32 => {
                let r = guest_reg((op & 7) as usize);
                self.a.bfi(Size::W, r, ZR, 0, 16);
            }
            0x27 | 0x2f => self.daa_das(op == 0x2f),
            0x37 | 0x3f => self.aaa_aas(op == 0x3f),
            0xd4 if insn.imm & 0xff != 0 => {
                self.read_r8(0, T_A);
                self.a.movz(Size::W, T_B, insn.imm & 0xff, 0);
                self.a.udiv(Size::W, T_C, T_A, T_B);
                self.a.msub(Size::W, T_A, T_C, T_B, T_A);
                self.write_r8(4, T_C);
                self.write_r8(0, T_A);
                self.alu(4, Ow::B, T_A, T_A);
            }
            0xd5 => {
                self.read_r8(4, T_B);
                self.a.movz(Size::W, T_C, insn.imm & 0xff, 0);
                self.a.mul(Size::W, T_B, T_B, T_C);
                self.a.ubfx(Size::W, T_B, T_B, 0, 8);
                self.read_r8(0, T_A);
                self.a.add(Size::W, T_C, T_A, T_B);
                self.a.ubfx(Size::W, T_C, T_C, 0, 8);
                self.write_gpr(Ow::H, 0, T_C);
                self.alu(0, Ow::B, T_A, T_B);
            }
            0xd6 => {
                self.a.cset(Size::W, T_A, Cond::Lo);
                self.a.sub(Size::W, T_A, ZR, T_A);
                self.write_r8(0, T_A);
            }
            0xc8 => self.enter(insn, ow),
            0x62 => {
                let m = insn.mem?;
                let n = if insn.op32 { 4 } else { 2 };
                self.ea(insn, &m);
                self.bound_operand(ow, T_A);
                self.ea(insn, &MemOperand { disp: m.disp.wrapping_add(n), ..m });
                self.bound_operand(ow, T_B);
                let idx = guest_reg(reg);
                if insn.op32 {
                    self.a.sxtw(T_C, idx);
                } else {
                    self.a.sxth(Size::X, T_C, idx);
                }
                let (slow, done) = (self.a.label(), self.a.label());
                self.a.sub(Size::X, T_A, T_C, T_A);
                self.a.sub(Size::X, T_B, T_B, T_C);
                self.a.orr(Size::X, T_A, T_A, T_B);
                self.a.tbnz(T_A, 63, slow);
                self.cold_exit(slow, eip);
                self.a.bind(done);
            }
            0x63 if protected => {
                let v = self.rm_w(insn, Ow::H, false)?;
                self.a.mov(Size::W, T_RES, v);
                self.a.ubfx(Size::W, T_B, guest_reg(reg), 0, 2);
                self.a.ubfx(Size::W, T_C, T_RES, 0, 2);
                self.a.sub(Size::W, T_C, T_C, T_B);
                self.a.lsr_imm(Size::W, T_E, T_C, 31);
                self.a.bfi(Size::W, T_RES, T_B, 0, 2);
                let same = self.a.label();
                self.a.cbz(Size::W, T_E, same);
                self.write_rm(insn, Ow::H, T_RES);
                self.a.bind(same);
                self.a.rmif(T_E, 62, 0b0100);
            }
            0xce => {
                let (slow, done) = (self.a.label(), self.a.label());
                self.a.b_cond(Cond::Vs, slow);
                self.cold_exit(slow, eip);
                self.a.bind(done);
            }
            0x1c7 if reg == 1 && self.seg.is_some() => self.seg_cmpxchg8b(insn)?,
            _ => return None,
        }
        Some(Step::Next)
    }

    /// The sign-extended BOUND limit at T_ADDR into the 64-bit `dst`.
    fn bound_operand(&mut self, w: Ow, dst: Reg) {
        self.load(w.mem(), dst);
        if w == Ow::D {
            self.a.sxtw(dst, dst);
        } else {
            self.a.sxth(Size::X, dst, dst);
        }
    }

    /// RCL and RCR: a rotate of CF and the operand together, one bit wider
    /// than the operand. Only CF and OF change.
    fn rotate_carry(&mut self, insn: &Insn, w: Ow, count: Option<u32>) -> Option<()> {
        let bits: u32 = match w {
            Ow::B => 8,
            Ow::H => 16,
            Ow::D => 32,
        };
        let left = insn.reg() == 2;
        if count == Some(1) {
            return self.rotate_carry1(insn, bits);
        }
        let a = self.rm_w(insn, w, true)?;
        let skip = self.a.label();
        match count {
            Some(n) => {
                let n = (n & 31) % (bits + 1);
                if n == 0 {
                    return Some(());
                }
                self.a.movz(Size::W, T_D, n, 0);
            }
            None => {
                self.a.ubfx(Size::W, T_D, guest_reg(1), 0, 5);
                if bits < 32 {
                    self.a.movz(Size::W, T_C, bits + 1, 0);
                    self.a.udiv(Size::W, T_B, T_D, T_C);
                    self.a.msub(Size::W, T_D, T_B, T_C, T_D);
                }
                self.a.cbz(Size::W, T_D, skip);
            }
        }
        self.a.ubfx(Size::X, T_A, a, 0, bits);
        self.a.cset(Size::W, T_B, Cond::Lo);
        // RCR takes OF from the operand before the rotate.
        self.a.ubfx(Size::W, T_E, T_A, bits - 1, 1);
        self.a.eor(Size::W, T_E, T_E, T_B);
        self.a.logic_shift(Logic::Orr, false, Size::X, T_A, T_A, T_B, Shift::Lsl, bits);
        self.a.movz(Size::W, T_C, bits + 1, 0);
        self.a.sub(Size::W, T_C, T_C, T_D);
        let (l, r) = if left { (T_D, T_C) } else { (T_C, T_D) };
        self.a.lslv(Size::X, T_RES, T_A, l);
        self.a.lsrv(Size::X, T_B, T_A, r);
        self.a.orr(Size::X, T_RES, T_RES, T_B);
        self.a.ubfx(Size::X, T_B, T_RES, bits, 1);
        if left {
            self.a.ubfx(Size::X, T_C, T_RES, bits - 1, 1);
            self.a.eor(Size::W, T_C, T_C, T_B);
        } else {
            self.a.mov(Size::W, T_C, T_E);
        }
        self.a.ubfx(Size::X, T_RES, T_RES, 0, bits);
        self.cf_of_flags();
        self.write_rm(insn, w, T_RES);
        self.a.bind(skip);
        Some(())
    }

    /// 16-bit SHLD and SHRD, which shift through dst:src:dst like the interpreter.
    fn double_shift16(&mut self, insn: &Insn) -> Option<()> {
        let left = insn.op < 0x1a8;
        let dst = self.rm_w(insn, Ow::H, true)?;
        let skip = self.a.label();
        if insn.op & 1 == 0 {
            if insn.imm & 31 == 0 {
                return Some(());
            }
            self.a.movz(Size::W, T_D, insn.imm & 31, 0);
        } else {
            self.a.ubfx(Size::W, T_D, guest_reg(1), 0, 5);
            self.a.cbz(Size::W, T_D, skip);
        }
        self.a.uxth(T_E, dst);
        self.a.mov(Size::W, T_A, T_E);
        self.a.bfi(Size::X, T_A, guest_reg(insn.reg()), 16, 16);
        self.a.bfi(Size::X, T_A, T_E, 32, 16);
        // The result starts at bit T_C, and CF is bit T_D.
        if left {
            self.a.movz(Size::W, T_C, 32, 0);
            self.a.sub(Size::W, T_C, T_C, T_D);
            self.a.add_imm(Size::W, T_D, T_C, 16);
        } else {
            self.a.mov(Size::W, T_C, T_D);
            self.a.sub_imm(Size::W, T_D, T_D, 1);
        }
        self.a.lsrv(Size::X, T_RES, T_A, T_C);
        self.a.uxth(T_RES, T_RES);
        self.a.lsrv(Size::X, T_B, T_A, T_D);
        self.a.ubfx(Size::W, T_B, T_B, 0, 1);
        self.a.eor(Size::W, T_C, T_RES, T_E);
        self.a.ubfx(Size::W, T_C, T_C, 15, 1);
        self.a.lsl_imm(Size::W, T_E, T_RES, 16);
        self.a.tst(Size::W, T_E, T_E);
        self.cf_of_flags();
        self.a.mov(Size::W, PF_RESULT, T_RES);
        self.write_rm(insn, Ow::H, T_RES);
        self.a.bind(skip);
        Some(())
    }

    /// BSF and BSR of 16-bit operands; a zero one leaves the destination alone.
    fn bit_scan16(&mut self, insn: &Insn) -> Option<()> {
        let v = self.rm_w(insn, Ow::H, false)?;
        self.a.uxth(T_A, v);
        let zero = self.a.label();
        self.a.movz(Size::W, T_D, 4, 0);
        self.a.cbz(Size::W, T_A, zero);
        if insn.op == 0x1bc {
            self.a.rbit(Size::W, T_B, T_A);
            self.a.clz(Size::W, T_B, T_B);
        } else {
            self.a.clz(Size::W, T_C, T_A);
            self.a.movz(Size::W, T_B, 31, 0);
            self.a.sub(Size::W, T_B, T_B, T_C);
        }
        self.write_gpr(Ow::H, insn.reg(), T_B);
        self.a.mov(Size::W, T_D, ZR);
        self.a.bind(zero);
        self.a.rmif(T_D, 0, 0b0100);
        Some(())
    }

    /// `dst` = 1 when DAA and its like adjust the low digit of AL, which is in
    /// `al`: it is above 9, or AF is set.
    fn low_digit_adjusts(&mut self, al: Reg, dst: Reg) {
        self.a.ubfx(Size::W, dst, al, 0, 4);
        self.a.add_imm(Size::W, dst, dst, 6);
        self.a.logic_shift(Logic::Orr, false, Size::W, dst, dst, AF_AUX, Shift::Lsl, 0);
        self.a.ubfx(Size::W, dst, dst, 4, 1);
    }

    fn daa_das(&mut self, sub: bool) {
        self.read_r8(0, T_A);
        self.low_digit_adjusts(T_A, T_B);
        self.a.cset(Size::W, T_C, Cond::Lo);
        // CF: AL above 0x99 or CF set, or DAS borrowing from the low digit.
        self.a.add_imm(Size::W, T_D, T_A, 0x66);
        self.a.logic_shift(Logic::Orr, false, Size::W, T_C, T_C, T_D, Shift::Lsr, 8);
        self.a.movz(Size::W, T_D, 6, 0);
        self.a.mul(Size::W, T_D, T_D, T_B);
        self.a.movz(Size::W, T_E, 0x60, 0);
        self.a.mul(Size::W, T_E, T_E, T_C);
        if sub {
            self.a.sub(Size::W, T_A, T_A, T_D);
            self.a.logic_shift(Logic::Orr, false, Size::W, T_C, T_C, T_A, Shift::Lsr, 31);
            self.a.sub(Size::W, T_A, T_A, T_E);
        } else {
            self.a.add(Size::W, T_A, T_A, T_D);
            self.a.add(Size::W, T_A, T_A, T_E);
        }
        self.a.ubfx(Size::W, T_A, T_A, 0, 8);
        self.write_r8(0, T_A);
        self.a.lsl_imm(Size::W, AF_AUX, T_B, 4);
        self.a.mov(Size::W, PF_RESULT, T_A);
        // N, Z and the inverse of CF at bits 3 to 1.
        self.a.lsr_imm(Size::W, T_D, T_A, 7);
        self.a.sub_imm(Size::W, T_E, T_A, 1);
        self.a.lsr_imm(Size::W, T_E, T_E, 31);
        self.a.bfi(Size::W, T_E, T_D, 1, 1);
        self.a.lsl_imm(Size::W, T_E, T_E, 2);
        let ok = self.a.logic_imm(Logic::Eor, Size::W, T_C, T_C, 1);
        assert!(ok);
        self.a.bfi(Size::W, T_E, T_C, 1, 1);
        self.a.rmif(T_E, 0, 0b1110);
    }

    fn aaa_aas(&mut self, sub: bool) {
        let eax = guest_reg(0);
        self.read_r8(0, T_A);
        self.low_digit_adjusts(T_A, T_B);
        self.a.movz(Size::W, T_C, 0x106, 0);
        self.a.mul(Size::W, T_C, T_C, T_B);
        if sub {
            self.a.sub(Size::W, T_A, eax, T_C);
        } else {
            self.a.add(Size::W, T_A, eax, T_C);
        }
        self.a.bfi(Size::W, T_A, ZR, 4, 4);
        self.write_gpr(Ow::H, 0, T_A);
        self.a.lsl_imm(Size::W, AF_AUX, T_B, 4);
        let ok = self.a.logic_imm(Logic::Eor, Size::W, T_B, T_B, 1);
        assert!(ok);
        self.a.rmif(T_B, 63, 0b0010);
    }

    /// T_ADDR = `base` - `n`, a stack offset.
    fn stack_below(&mut self, base: Reg, n: u32) {
        self.fold = None;
        self.a.sub_imm(Size::W, T_ADDR, base, n);
        if self.stack16() {
            self.a.uxth(T_ADDR, T_ADDR);
        }
        self.mseg = Some(SS);
    }

    /// ENTER: registers change only after every access, so a fault leaves them alone.
    fn enter(&mut self, insn: &Insn, ow: Ow) {
        let (size, level) = (insn.imm & 0xffff, insn.imm2 & 0x1f);
        let (w, n) = (ow.mem(), if insn.op32 { 4 } else { 2 });
        let (esp, ebp) = (guest_reg(4), guest_reg(5));
        if size > 0 {
            self.stack_below(esp, n * (level + 1));
            self.add_const(T_ADDR, T_ADDR, size.wrapping_neg());
            if self.stack16() {
                self.a.uxth(T_ADDR, T_ADDR);
            }
            // ENTER faults when a write at the final stack pointer would.
            let at = self.locked_at(Width::B);
            self.a.ldsetal(Width::B, ZR, T_B, at);
        }
        self.stack_below(esp, n);
        self.a.mov(Size::W, T_E, T_ADDR);
        if self.stack16() {
            self.a.lsr_imm(Size::W, T_E, esp, 16);
            self.a.logic_shift(Logic::Orr, false, Size::W, T_E, T_ADDR, T_E, Shift::Lsl, 16);
        }
        self.store(w, ebp);
        for i in 1..level {
            self.stack_below(ebp, n * i);
            self.load(w, T_B);
            self.stack_below(T_E, n * i);
            self.store(w, T_B);
        }
        if level > 0 {
            self.stack_below(T_E, n * level);
            self.store(w, T_E);
        }
        self.add_const(T_B, T_E, (n * level + size).wrapping_neg());
        self.write_gpr(ow, 5, T_E);
        self.set_sp(T_B);
    }

    fn seg_cmpxchg8b(&mut self, insn: &Insn) -> Option<()> {
        let m = insn.mem?;
        let (eax, ecx, edx, ebx) = (guest_reg(0), guest_reg(1), guest_reg(2), guest_reg(3));
        self.ea(insn, &m);
        self.load(Width::W, T_A);
        self.store(Width::W, T_A);
        self.a.add_imm(Size::W, T_ADDR, T_ADDR, 4);
        self.load(Width::W, T_B);
        self.store(Width::W, T_B);
        self.a.eor(Size::W, T_C, T_A, eax);
        self.a.eor(Size::W, T_D, T_B, edx);
        self.a.orr(Size::W, T_C, T_C, T_D);
        let (differ, done) = (self.a.label(), self.a.label());
        self.a.cbnz(Size::W, T_C, differ);
        self.store(Width::W, ecx);
        self.a.sub_imm(Size::W, T_ADDR, T_ADDR, 4);
        self.store(Width::W, ebx);
        self.a.movz(Size::W, T_C, 4, 0);
        self.a.b(done);
        self.a.bind(differ);
        self.a.mov(Size::W, eax, T_A);
        self.a.mov(Size::W, edx, T_B);
        self.a.mov(Size::W, T_C, ZR);
        self.a.bind(done);
        self.a.rmif(T_C, 0, 0b0100);
        Some(())
    }
}
