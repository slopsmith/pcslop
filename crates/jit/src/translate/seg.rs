//! The instructions whose segmented form differs from the flat one: the stack
//! with SP or ESP, near branches that wrap IP at 64 KiB, segment register
//! loads in real and V86 mode, the interrupt flag under IOPL, and 16-bit
//! multiply and divide. Far transfers, interrupts and protected-mode segment
//! loads go to the interpreter, since they change what code is translated for.

use a64::{Cond, Logic, Reg, Shift, Size, Width, ZR, r};
use x86::decode::{Insn, Rep};

use super::{Emit, Ow, SS, SegKind, Step, T_A, T_ADDR, T_B, T_C, T_D, T_RES, rel_target};
use crate::runtime::{AF_AUX, PF_RESULT, STATE, guest_reg};
use crate::state;

const SEL: [usize; 6] = [state::ES_SEL, state::CS_SEL, state::SS_SEL, state::DS_SEL, state::FS_SEL, state::GS_SEL];

/// Whether `Emit::insn` translates `insn` the same way for segmented code:
/// it reaches memory only through `ea`, `load` and `store`, and handles
/// 16-bit operands.
pub(super) fn seg_shared(insn: &Insn) -> bool {
    let (op, reg, op32) = (insn.op, insn.reg(), insn.op32);
    if insn.rep != Rep::None && insn.op != 0x90 {
        return false;
    }
    match op {
        0x00..=0x3f => op & 7 < 6,
        0x40..=0x4f | 0x80..=0x8d | 0x90 | 0x9e | 0x9f | 0xa0..=0xa3 | 0xa8 | 0xa9 | 0xb0..=0xbf => true,
        0x91..=0x99 => op32,
        0xc0 | 0xd0 | 0xd2 => true,
        0xc1 | 0xd1 | 0xd3 => true,
        0xc6 | 0xc7 => reg == 0,
        0xf5 | 0xf8 | 0xf9 | 0xfc | 0xfd => true,
        0xf6 | 0xf7 => reg <= 3 || (op32 && op == 0xf7),
        0xfe => reg < 2,
        0xff => reg < 2,
        0x131 => true,
        0x140..=0x14f | 0x1af | 0x1bc | 0x1bd => op32,
        0x69 | 0x6b => op32,
        0x190..=0x19f | 0x1b6 | 0x1be | 0x1ba | 0x1c8..=0x1cf => true,
        0x1b7 | 0x1bf => op32,
        0x1b0 | 0x1c0 => true,
        0x1b1 | 0x1c1 => op32,
        0x1a4 | 0x1a5 | 0x1ac | 0x1ad => op32,
        _ => false,
    }
}

impl Emit {
    /// Translates `insn` when its segmented form is its own; None leaves it
    /// to `insn` and `seg_shared`.
    pub(super) fn seg_insn(&mut self, insn: &Insn, eip: u32) -> Option<Step> {
        let seg = self.seg?;
        let op = insn.op;
        if insn.rep != Rep::None && !matches!(op, 0xa4..=0xa7 | 0xaa..=0xaf) {
            return None;
        }
        let next = eip.wrapping_add(insn.len as u32);
        let (w, ow) = if insn.op32 { (Width::W, Ow::D) } else { (Width::H, Ow::H) };
        let code16 = seg.code16;
        let real = seg.kind != SegKind::Pm;
        let rel8 = insn.imm as u8 as i8 as i32 as u32;
        // Near branches keep their operand size's IP width only.
        let target = |rel: u32| rel_target(code16, insn, next, rel);
        Some(match op {
            0x50..=0x57 => {
                self.push_n(guest_reg((op & 7) as usize), w);
                Step::Next
            }
            0x58..=0x5f => {
                self.pop_n(T_A, w);
                self.write_gpr(ow, (op & 7) as usize, T_A);
                Step::Next
            }
            0x68 | 0x6a => {
                let v = if op == 0x6a { rel8 } else { insn.imm };
                self.a.mov_imm(Size::W, T_B, v as u64);
                self.push_n(T_B, w);
                Step::Next
            }
            0x06 | 0x0e | 0x16 | 0x1e | 0x1a0 | 0x1a8 if !insn.op32 => {
                let s = match op {
                    0x06 => 0,
                    0x0e => 1,
                    0x16 => 2,
                    0x1e => 3,
                    0x1a0 => 4,
                    _ => 5,
                };
                self.a.ldr(Width::W, T_A, STATE, SEL[s] as i32);
                self.push_n(T_A, Width::H);
                Step::Next
            }
            0x07 | 0x17 | 0x1f | 0x1a1 | 0x1a9 if real && !insn.op32 => {
                let s = match op {
                    0x07 => 0,
                    0x17 => 2,
                    0x1f => 3,
                    0x1a1 => 4,
                    _ => 5,
                };
                self.pop_n(T_A, Width::H);
                self.real_seg_load(s, T_A);
                if s == SS { Step::Sti } else { Step::Next }
            }
            0x8e if real && insn.reg() < 6 && insn.reg() != 1 => {
                let s = insn.reg();
                let v = self.rm_w(insn, Ow::H, false)?;
                if v != T_A {
                    self.a.uxth(T_A, v);
                }
                self.real_seg_load(s, T_A);
                if s == SS { Step::Sti } else { Step::Next }
            }
            0xc4 | 0xc5 | 0x1b2 | 0x1b4 | 0x1b5 if real && insn.mem.is_some() => {
                let s = match op {
                    0xc4 => 0,
                    0xc5 => 3,
                    0x1b2 => 2,
                    0x1b4 => 4,
                    _ => 5,
                };
                let m = insn.mem.unwrap();
                self.ea(insn, &m);
                self.load(w, T_A);
                self.a.add_imm(Size::W, T_ADDR, T_ADDR, if insn.op32 { 4 } else { 2 });
                if !insn.addr32 {
                    self.a.uxth(T_ADDR, T_ADDR);
                }
                self.load(Width::H, T_B);
                self.real_seg_load(s, T_B);
                self.write_gpr(ow, insn.reg(), T_A);
                if s == SS { Step::Sti } else { Step::Next }
            }
            0x70..=0x7f | 0x180..=0x18f => {
                let rel = if op < 0x100 { rel8 } else { insn.imm };
                let Some(t) = target(rel) else { return Some(Step::Unsupported) };
                self.jcc(op, next, t)
            }
            0xe9 | 0xeb => {
                let Some(t) = target(if op == 0xeb { rel8 } else { insn.imm }) else { return Some(Step::Unsupported) };
                self.goto(t);
                Step::End
            }
            0xe8 => {
                let Some(t) = target(insn.imm) else { return Some(Step::Unsupported) };
                self.a.mov_imm(Size::W, T_B, next as u64);
                self.push_n(T_B, w);
                self.call_predicted(next, |e| e.goto(t));
                Step::End
            }
            0xc2 | 0xc3 if insn.op32 != code16 => {
                self.pop_n(T_A, w);
                if op == 0xc2 && insn.imm & 0xffff != 0 {
                    self.add_const(T_B, guest_reg(4), insn.imm & 0xffff);
                    self.set_sp(T_B);
                }
                self.ret_predicted(T_A);
                Step::End
            }
            0xe0..=0xe3 => {
                let Some(t) = target(rel8) else { return Some(Step::Unsupported) };
                self.loop_cx(insn, next, t);
                Step::End
            }
            0xff if matches!(insn.reg(), 2 | 4) => {
                if insn.op32 == code16 {
                    return Some(Step::Unsupported);
                }
                let t = self.rm_w(insn, ow, false)?;
                self.a.mov(Size::W, T_C, t);
                if insn.reg() == 2 {
                    self.a.mov_imm(Size::W, T_B, next as u64);
                    self.push_n(T_B, w);
                    self.a.mov(Size::W, r(0), T_C);
                    self.call_predicted(next, |e| e.goto_indirect(r(0)));
                } else {
                    self.goto_indirect(T_C);
                }
                Step::End
            }
            0xff if insn.reg() == 6 => {
                let v = self.rm_w(insn, ow, false)?;
                self.a.mov(Size::W, T_B, v);
                self.push_n(T_B, w);
                Step::Next
            }
            0x8f if insn.reg() == 0 && insn.mem.is_none() => {
                self.pop_n(T_A, w);
                self.write_gpr(ow, insn.rm(), T_A);
                Step::Next
            }
            0x60 => {
                let (n, sp0) = (if insn.op32 { 4 } else { 2 }, T_B);
                self.a.mov(Size::W, sp0, guest_reg(4));
                for i in 0..8 {
                    self.a.sub_imm(Size::W, T_ADDR, sp0, n * (i as u32 + 1));
                    if seg.stack16 {
                        self.a.uxth(T_ADDR, T_ADDR);
                    }
                    self.mseg = Some(SS);
                    self.store(w, if i == 4 { sp0 } else { guest_reg(i) });
                }
                self.set_sp(T_ADDR);
                Step::Next
            }
            0x61 => {
                let n = if insn.op32 { 4 } else { 2 };
                for i in (0..8).filter(|&i| i != 4) {
                    self.a.add_imm(Size::W, T_ADDR, guest_reg(4), n * (7 - i as u32));
                    if seg.stack16 {
                        self.a.uxth(T_ADDR, T_ADDR);
                    }
                    self.mseg = Some(SS);
                    self.load(w, T_A);
                    self.write_gpr(ow, i, T_A);
                }
                self.a.add_imm(Size::W, T_B, guest_reg(4), 8 * n);
                self.set_sp(T_B);
                Step::Next
            }
            0xc9 => {
                if seg.stack16 {
                    self.a.uxth(T_ADDR, guest_reg(5));
                } else {
                    self.a.mov(Size::W, T_ADDR, guest_reg(5));
                }
                self.mseg = Some(SS);
                self.load(w, T_A);
                self.a.add_imm(Size::W, T_ADDR, T_ADDR, if insn.op32 { 4 } else { 2 });
                self.set_sp(T_ADDR);
                self.write_gpr(ow, 5, T_A);
                Step::Next
            }
            0xcb if !insn.op32 && code16 => {
                let slow = self.a.label();
                self.stack_at(0);
                self.load(Width::H, T_A);
                self.stack_at(2);
                self.load(Width::H, T_B);
                self.a.ldr(Width::W, T_C, STATE, state::CS_SEL as i32);
                self.a.eor(Size::W, T_C, T_C, T_B);
                self.a.cbnz(Size::W, T_C, slow);
                self.a.add_imm(Size::W, T_B, guest_reg(4), 4);
                self.set_sp(T_B);
                self.goto_indirect(T_A);
                self.a.bind(slow);
                self.exit_interp(eip);
                Step::End
            }
            0x9c => {
                if seg.kind == SegKind::V86 {
                    self.need_iopl3(eip);
                }
                self.flags_image(T_A);
                self.push_n(T_A, w);
                Step::Next
            }
            0x9d => return Some(self.seg_popf(insn, eip, next)),
            0xfa | 0xfb => {
                if seg.kind == SegKind::V86 || (seg.kind == SegKind::Pm && self.user) {
                    self.need_iopl3(eip);
                }
                if op == 0xfa {
                    self.a.str(Width::W, ZR, STATE, state::IF_FLAG as i32);
                    Step::Next
                } else {
                    self.a.movz(Size::W, T_B, 1, 0);
                    self.a.str(Width::W, T_B, STATE, state::IF_FLAG as i32);
                    Step::Sti
                }
            }
            0xd7 => {
                self.a.ubfx(Size::W, T_A, guest_reg(0), 0, 8);
                self.a.add(Size::W, T_ADDR, guest_reg(3), T_A);
                if !insn.addr32 {
                    self.a.uxth(T_ADDR, T_ADDR);
                }
                self.mseg = Some(insn.seg_override.unwrap_or(3) as usize);
                self.load(Width::B, T_A);
                self.a.bfi(Size::W, guest_reg(0), T_A, 0, 8);
                Step::Next
            }
            0x98 if !insn.op32 => {
                self.a.sxtb(Size::W, T_A, guest_reg(0));
                self.a.bfi(Size::W, guest_reg(0), T_A, 0, 16);
                Step::Next
            }
            0x99 if !insn.op32 => {
                self.a.sxth(Size::W, T_A, guest_reg(0));
                self.a.asr_imm(Size::W, T_A, T_A, 15);
                self.a.bfi(Size::W, guest_reg(2), T_A, 0, 16);
                Step::Next
            }
            0x91..=0x97 if !insn.op32 => {
                let g = guest_reg((op & 7) as usize);
                self.a.mov(Size::W, T_A, guest_reg(0));
                self.a.bfi(Size::W, guest_reg(0), g, 0, 16);
                self.a.bfi(Size::W, g, T_A, 0, 16);
                Step::Next
            }
            0xf6 | 0xf7 if matches!(insn.reg(), 4 | 5) && !(op == 0xf7 && insn.op32) => {
                let bits = if op == 0xf6 { 8 } else { 16 };
                self.mul_narrow(insn, bits)?;
                Step::Next
            }
            0xf6 | 0xf7 if matches!(insn.reg(), 6 | 7) && !(op == 0xf7 && insn.op32) => {
                let bits = if op == 0xf6 { 8 } else { 16 };
                self.div_narrow(insn, eip, bits)?;
                Step::Next
            }
            0xf7 if matches!(insn.reg(), 6 | 7) => {
                if !self.div32(insn, eip, insn.reg() == 7) {
                    return Some(Step::Unsupported);
                }
                Step::Next
            }
            _ => return None,
        })
    }

    /// Loads segment register `s` with the selector in `v` as real and V86 mode do.
    fn real_seg_load(&mut self, s: usize, v: Reg) {
        self.a.str(Width::W, v, STATE, SEL[s] as i32);
        self.a.lsl_imm(Size::W, T_C, v, 4);
        self.a.str(Width::W, T_C, STATE, state::seg_base(s) as i32);
    }

    /// T_ADDR = SP + `n` (or ESP + `n`), a stack offset.
    fn stack_at(&mut self, n: u32) {
        self.a.add_imm(Size::W, T_ADDR, guest_reg(4), n);
        if self.stack16() {
            self.a.uxth(T_ADDR, T_ADDR);
        }
        self.mseg = Some(SS);
    }

    /// Leaves for the interpreter at `eip`, which raises #GP, unless IOPL is 3.
    fn need_iopl3(&mut self, eip: u32) {
        let (slow, done) = (self.a.label(), self.a.label());
        self.a.ldr(Width::W, T_B, STATE, state::EFLAGS_REST as i32);
        self.a.ubfx(Size::W, T_B, T_B, 12, 2);
        let ok = self.a.logic_imm(Logic::Eor, Size::W, T_B, T_B, 3);
        assert!(ok);
        self.a.cbnz(Size::W, T_B, slow);
        self.cold_exit(slow, eip);
        self.a.bind(done);
    }

    /// The EFLAGS image PUSHF stores, with VM and RF clear, into `rd`.
    fn flags_image(&mut self, rd: Reg) {
        use x86::cpu::flags;
        self.a.ldr(Width::W, T_C, STATE, state::EFLAGS_REST as i32);
        let ok = self.a.logic_imm(Logic::And, Size::W, T_C, T_C, !((flags::RF | flags::VM) as u64) & 0xffff_ffff);
        assert!(ok);
        self.arith_flags(rd);
        self.a.orr(Size::W, rd, rd, T_C);
        self.a.cset(Size::W, T_B, Cond::Vs);
        self.a.logic_shift(Logic::Orr, false, Size::W, rd, rd, T_B, Shift::Lsl, 11);
        self.a.ldr(Width::W, T_B, STATE, state::IF_FLAG as i32);
        self.a.logic_shift(Logic::Orr, false, Size::W, rd, rd, T_B, Shift::Lsl, 9);
        self.a.ldr(Width::W, T_B, STATE, state::DF as i32);
        self.a.logic_shift(Logic::Orr, false, Size::W, rd, rd, T_B, Shift::Lsl, 10);
    }

    /// POPF: real mode and CPL 0 may change IF and IOPL; elsewhere only IOPL 3
    /// stays here, where IF may change but IOPL may not.
    fn seg_popf(&mut self, insn: &Insn, eip: u32, next: u32) -> Step {
        use x86::cpu::flags;
        let seg = self.seg.unwrap();
        let cpl0 = seg.kind == SegKind::Real || (seg.kind == SegKind::Pm && !self.user);
        let slow = self.a.label();
        if !cpl0 {
            self.a.ldr(Width::W, T_B, STATE, state::EFLAGS_REST as i32);
            self.a.ubfx(Size::W, T_B, T_B, 12, 2);
            let ok = self.a.logic_imm(Logic::Eor, Size::W, T_B, T_B, 3);
            assert!(ok);
            self.a.cbnz(Size::W, T_B, slow);
        }
        let w = if insn.op32 { Width::W } else { Width::H };
        self.stack_at(0);
        self.load(w, T_A);
        let mut rest = flags::NT | if cpl0 { flags::IOPL } else { 0 };
        if insn.op32 {
            rest |= flags::RF | flags::AC | flags::ID;
        }
        self.a.ldr(Width::W, T_B, STATE, state::EFLAGS_REST as i32);
        self.a.eor(Size::W, T_C, T_B, T_A);
        self.a.tbnz(T_C, flags::TF.trailing_zeros(), slow);
        self.a.mov_imm(Size::W, T_C, rest as u64);
        self.a.bic(Size::W, T_B, T_B, T_C);
        self.a.and(Size::W, T_C, T_A, T_C);
        self.a.orr(Size::W, T_B, T_B, T_C);
        self.a.str(Width::W, T_B, STATE, state::EFLAGS_REST as i32);
        self.a.ubfx(Size::W, T_C, T_A, 7, 1);
        self.a.ubfx(Size::W, T_B, T_A, 6, 1);
        self.a.logic_shift(Logic::Orr, false, Size::W, T_C, T_B, T_C, Shift::Lsl, 1);
        self.a.ubfx(Size::W, T_B, T_A, 0, 1);
        let ok = self.a.logic_imm(Logic::Eor, Size::W, T_B, T_B, 1);
        assert!(ok);
        self.a.logic_shift(Logic::Orr, false, Size::W, T_C, T_B, T_C, Shift::Lsl, 1);
        self.a.ubfx(Size::W, T_B, T_A, 11, 1);
        self.a.logic_shift(Logic::Orr, false, Size::W, T_C, T_B, T_C, Shift::Lsl, 1);
        self.a.rmif(T_C, 0, 0b1111);
        self.a.ubfx(Size::W, T_B, T_A, 2, 1);
        let ok = self.a.logic_imm(Logic::Eor, Size::W, PF_RESULT, T_B, 1);
        assert!(ok);
        let ok = self.a.logic_imm(Logic::And, Size::W, AF_AUX, T_A, flags::AF as u64);
        assert!(ok);
        self.a.ubfx(Size::W, T_B, T_A, 10, 1);
        self.a.str(Width::W, T_B, STATE, state::DF as i32);
        self.a.ubfx(Size::W, T_B, T_A, 9, 1);
        self.a.str(Width::W, T_B, STATE, state::IF_FLAG as i32);
        self.a.add_imm(Size::W, T_B, guest_reg(4), if insn.op32 { 4 } else { 2 });
        self.set_sp(T_B);
        self.goto_dispatch(next);
        self.a.bind(slow);
        self.exit_interp(eip);
        Step::End
    }

    /// LOOPNE, LOOPE, LOOP and JCXZ to `target`, counting CX or ECX by address size.
    fn loop_cx(&mut self, insn: &Insn, next: u32, target: u32) {
        let ecx = guest_reg(1);
        let not_taken = self.a.label();
        let count = if insn.addr32 { ecx } else { T_B };
        if insn.op != 0xe3 {
            if insn.addr32 {
                self.a.sub_imm(Size::W, ecx, ecx, 1);
            } else {
                self.a.sub_imm(Size::W, T_B, ecx, 1);
                self.a.bfi(Size::W, ecx, T_B, 0, 16);
            }
        }
        if !insn.addr32 {
            self.a.uxth(T_B, ecx);
        }
        if insn.op == 0xe3 {
            self.a.cbnz(Size::W, count, not_taken);
        } else {
            self.a.cbz(Size::W, count, not_taken);
            match insn.op {
                0xe0 => self.a.b_cond(Cond::Eq, not_taken),
                0xe1 => self.a.b_cond(Cond::Ne, not_taken),
                _ => {}
            }
        }
        self.goto(target);
        self.a.bind(not_taken);
        self.goto(next);
    }

    /// MUL and IMUL of AL or AX by an 8- or 16-bit operand.
    fn mul_narrow(&mut self, insn: &Insn, bits: u32) -> Option<()> {
        let w = if bits == 8 { Ow::B } else { Ow::H };
        let b = self.rm_w(insn, w, false)?;
        let signed = insn.reg() == 5;
        let eax = guest_reg(0);
        let ext = |e: &mut Self, d: Reg, s: Reg| match (signed, bits) {
            (true, 8) => e.a.sxtb(Size::W, d, s),
            (true, _) => e.a.sxth(Size::W, d, s),
            (false, 8) => e.a.ubfx(Size::W, d, s, 0, 8),
            (false, _) => e.a.uxth(d, s),
        };
        ext(self, T_C, b);
        ext(self, T_D, eax);
        self.a.mul(Size::W, T_RES, T_D, T_C);
        if self.need != 0 {
            if signed {
                ext(self, T_C, T_RES);
                self.a.eor(Size::W, T_C, T_C, T_RES);
            } else {
                self.a.lsr_imm(Size::W, T_C, T_RES, bits);
            }
            self.a.cmp_imm(Size::W, T_C, 0);
            self.a.cset(Size::W, T_B, Cond::Ne);
            self.a.lsl_imm(Size::W, T_C, T_RES, 32 - bits);
            self.a.tst(Size::W, T_C, T_C);
            self.a.movz(Size::W, T_C, 2, 0);
            self.a.sub(Size::W, T_C, T_C, T_B);
            self.a.rmif(T_C, 0, 0b0011);
            self.a.mov(Size::W, PF_RESULT, T_RES);
            self.a.mov(Size::W, AF_AUX, ZR);
        }
        if bits == 8 {
            self.a.bfi(Size::W, eax, T_RES, 0, 16);
        } else {
            self.a.bfi(Size::W, eax, T_RES, 0, 16);
            self.a.lsr_imm(Size::W, T_RES, T_RES, 16);
            self.a.bfi(Size::W, guest_reg(2), T_RES, 0, 16);
        }
        Some(())
    }

    /// DIV and IDIV of AX (by an 8-bit operand) or DX:AX (by a 16-bit one);
    /// a zero divisor or a quotient too wide leaves for the interpreter.
    fn div_narrow(&mut self, insn: &Insn, eip: u32, bits: u32) -> Option<()> {
        let w = if bits == 8 { Ow::B } else { Ow::H };
        let d = self.rm_w(insn, w, false)?;
        let signed = insn.reg() == 7;
        let (eax, edx) = (guest_reg(0), guest_reg(2));
        let (slow, done) = (self.a.label(), self.a.label());
        match (signed, bits) {
            (true, 8) => self.a.sxtb(Size::W, T_B, d),
            (true, _) => self.a.sxth(Size::W, T_B, d),
            (false, 8) => self.a.ubfx(Size::W, T_B, d, 0, 8),
            (false, _) => self.a.uxth(T_B, d),
        }
        self.a.cbz(Size::W, T_B, slow);
        if bits == 8 {
            if signed {
                self.a.sxth(Size::W, T_C, eax);
            } else {
                self.a.uxth(T_C, eax);
            }
        } else {
            self.a.uxth(T_C, eax);
            self.a.bfi(Size::W, T_C, edx, 16, 16);
        }
        if signed {
            self.a.sdiv(Size::W, T_RES, T_C, T_B);
            if bits == 8 {
                self.a.sxtb(Size::W, T_D, T_RES);
            } else {
                self.a.sxth(Size::W, T_D, T_RES);
            }
            self.a.eor(Size::W, T_D, T_D, T_RES);
        } else {
            self.a.udiv(Size::W, T_RES, T_C, T_B);
            self.a.lsr_imm(Size::W, T_D, T_RES, bits);
        }
        self.a.cbnz(Size::W, T_D, slow);
        self.a.msub(Size::W, T_D, T_RES, T_B, T_C);
        if bits == 8 {
            self.a.bfi(Size::W, eax, T_RES, 0, 8);
            self.a.bfi(Size::W, eax, T_D, 8, 8);
        } else {
            self.a.bfi(Size::W, eax, T_RES, 0, 16);
            self.a.bfi(Size::W, edx, T_D, 0, 16);
        }
        self.cold_exit(slow, eip);
        self.a.bind(done);
        Some(())
    }
}
