//! The instructions whose segmented form differs from the flat one: the stack
//! with SP or ESP, near branches that wrap IP at 64 KiB, segment register
//! loads, far transfers within a privilege level, the interrupt flag under
//! IOPL, and 16-bit multiply and divide. Protected-mode loads read their
//! descriptor in the VM where the current shadow tree maps it; anything
//! unusual (gates, privilege changes, faults, a CPL 3 reader of a supervisor
//! page) goes to the interpreter.

use a64::{Cond, Label, Logic, Reg, Shift, Size, Width, ZR, r};
use x86::decode::{Insn, Rep};

use super::{CHAIN_TMP, Emit, Ow, SS, Seg, SegKind, Step, T_A, T_ADDR, T_B, T_C, T_D, T_E, T_RES, rel_target};
use crate::layout;
use crate::runtime::seg::{self as load, outcome};
use crate::runtime::{AF_AUX, PF_RESULT, STATE, guest_reg};
use crate::state;

const CS: usize = 1;

const SEL: [usize; 6] = [state::ES_SEL, state::CS_SEL, state::SS_SEL, state::DS_SEL, state::FS_SEL, state::GS_SEL];

/// Whether `Emit::insn` translates `insn` the same way for segmented code:
/// it reaches memory only through `ea`, `load` and `store`, and handles
/// 16-bit operands.
pub(super) fn seg_shared(insn: &Insn) -> bool {
    let (op, reg, op32) = (insn.op, insn.reg(), insn.op32);
    if super::sse::is_sse(insn) || super::sse::is_sse_mmx(insn) {
        return true;
    }
    if insn.rep != Rep::None {
        return false;
    }
    match op {
        0x118..=0x11f | 0x10d | 0x1c3 | 0x1f7 | 0x1ae | 0xd8..=0xdf | 0x9b => true,
        0x160..=0x17f | 0x1c4 | 0x1c5 | 0x1d0..=0x1ff | 0x200..=0x2ff | 0x30f | 0x10f | 0x10e => true,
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
        0x140..=0x14f => true,
        0x1af | 0x1bc | 0x1bd => op32,
        0x69 | 0x6b => op32,
        0x190..=0x19f | 0x1b6 | 0x1be | 0x1ba | 0x1c8..=0x1cf => true,
        0x1b7 | 0x1bf => op32,
        0x1a3 | 0x1ab | 0x1b3 | 0x1bb => true,
        0x1b0 | 0x1c0 | 0x1b1 | 0x1c1 => true,
        0x1a4 | 0x1a5 | 0x1ac | 0x1ad => op32,
        _ => false,
    }
}

/// What flat code would be if it had segments.
const FLAT: Seg = Seg { kind: SegKind::Pm, code16: false, stack16: false, cs_base: 0 };

/// Whether flat code translates `insn` as segmented code does: 16-bit operand
/// and address sizes, and stack and segment register forms too rare to have a
/// flat version.
pub(super) fn flat_shared(insn: &Insn) -> bool {
    let (op, reg) = (insn.op, insn.reg());
    let own_base = !insn.addr32 || matches!(insn.seg_override, Some(4 | 5));
    match op {
        0x06 | 0x0e | 0x1e | 0x1a0 | 0x1a8 | 0x07 | 0x1f | 0x1a1 | 0x1a9 => !insn.op32,
        0x50..=0x5f | 0x60 | 0x68 | 0x6a | 0x70..=0x7f | 0x180..=0x18f | 0x9c | 0x9d | 0xc2 | 0xc3 | 0xc9 | 0xe8 | 0xe9 | 0xeb => !insn.op32,
        0x16 | 0x17 | 0x61 | 0xc4 | 0xc5 | 0xc8 | 0x1b2 | 0x1b4 | 0x1b5 => true,
        0x8e => reg == SS,
        0x8f => reg == 0,
        0xff => !insn.op32 && matches!(reg, 2 | 4 | 6),
        0xe0..=0xe3 => !insn.op32 || !insn.addr32,
        0xa4..=0xa7 | 0xaa..=0xaf | 0xd7 => own_base,
        _ => false,
    }
}

/// Whether `insn` can load a segment register, with code that uses the
/// registers x87 code keeps its state in.
pub(super) fn loads_segment(insn: &Insn) -> bool {
    match insn.op {
        0x07 | 0x17 | 0x1f | 0x1a1 | 0x1a9 | 0x8e | 0xc4 | 0xc5 | 0x1b2 | 0x1b4 | 0x1b5 | 0x9a | 0xea | 0xca..=0xcf => true,
        0xff => matches!(insn.reg(), 3 | 5),
        _ => false,
    }
}

impl Emit {
    /// Translates `insn` when its segmented form is its own; None leaves it
    /// to `insn` and `seg_shared`. Flat code comes here for `flat_shared`.
    pub(super) fn seg_insn(&mut self, insn: &Insn, eip: u32) -> Option<Step> {
        let seg = self.seg.unwrap_or(FLAT);
        let op = insn.op;
        if insn.rep != Rep::None && !matches!(op, 0xa4..=0xa7 | 0xaa..=0xaf) {
            return None;
        }
        let next = eip.wrapping_add(insn.len as u32);
        let (w, ow) = if insn.op32 { (Width::W, Ow::D) } else { (Width::H, Ow::H) };
        let code16 = seg.code16;
        let rel8 = insn.imm as u8 as i8 as i32 as u32;
        // Near branches keep their operand size's IP width only.
        let target = |rel: u32| rel_target(code16, self.moves.is_some(), insn, next, rel);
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
            0x06 | 0x0e | 0x16 | 0x1e | 0x1a0 | 0x1a8 => {
                let s = match op {
                    0x06 => 0,
                    0x0e => 1,
                    0x16 => 2,
                    0x1e => 3,
                    0x1a0 => 4,
                    _ => 5,
                };
                self.a.ldr(Width::W, T_A, STATE, SEL[s] as i32);
                self.push_n(T_A, w);
                Step::Next
            }
            0x07 | 0x17 | 0x1f | 0x1a1 | 0x1a9 => {
                let s = match op {
                    0x07 => 0,
                    0x17 => 2,
                    0x1f => 3,
                    0x1a1 => 4,
                    _ => 5,
                };
                self.stack_at(0);
                self.load(Width::H, T_A);
                let n = if insn.op32 { 4 } else { 2 };
                self.load_sreg(s, eip, next, move |e| {
                    e.a.add_imm(Size::W, T_B, guest_reg(4), n);
                    e.set_sp(T_B);
                });
                if s == SS { Step::Sti } else { Step::Next }
            }
            0x8e if insn.reg() < 6 && insn.reg() != 1 => {
                let s = insn.reg();
                let v = self.rm_w(insn, Ow::H, false)?;
                if v != T_A {
                    self.a.uxth(T_A, v);
                }
                self.load_sreg(s, eip, next, |_| {});
                if s == SS { Step::Sti } else { Step::Next }
            }
            0xc4 | 0xc5 | 0x1b2 | 0x1b4 | 0x1b5 if insn.mem.is_some() => {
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
                self.a.mov(Size::W, T_RES, T_A);
                self.ea(insn, &x86::decode::MemOperand { disp: m.disp.wrapping_add(if insn.op32 { 4 } else { 2 }), ..m });
                self.load(Width::H, T_A);
                let reg = insn.reg();
                self.load_sreg(s, eip, next, move |e| e.write_gpr(ow, reg, T_RES));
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
                self.eip_to(T_B, next);
                self.push_n(T_B, w);
                self.call_predicted(next, None, |e| e.goto(t));
                Step::End
            }
            0xc2 | 0xc3 if insn.op32 && code16 => {
                let slow = self.a.label();
                self.stack_at(0);
                self.load(Width::W, T_A);
                self.a.lsr_imm(Size::W, T_B, T_A, 16);
                self.a.cbnz(Size::W, T_B, slow);
                self.cold_exit(slow, eip);
                self.add_const(T_B, guest_reg(4), 4 + if op == 0xc2 { insn.imm & 0xffff } else { 0 });
                self.set_sp(T_B);
                self.ret_predicted(T_A);
                Step::End
            }
            0xc2 | 0xc3 => {
                self.pop_n(T_A, w);
                if op == 0xc2 && insn.imm & 0xffff != 0 {
                    self.add_const(T_B, guest_reg(4), insn.imm & 0xffff);
                    self.set_sp(T_B);
                }
                self.ret_predicted(T_A);
                Step::End
            }
            0xe2 if insn.imm as u8 == 0xfe => Step::Unsupported,
            0xe0..=0xe3 => {
                let Some(t) = target(rel8) else { return Some(Step::Unsupported) };
                self.loop_cx(insn, next, t);
                Step::End
            }
            0xff if matches!(insn.reg(), 2 | 4) => {
                let t = self.rm_w(insn, ow, false)?;
                self.a.mov(Size::W, T_C, t);
                if insn.op32 && code16 {
                    let slow = self.a.label();
                    self.a.lsr_imm(Size::W, T_B, T_C, 16);
                    self.a.cbnz(Size::W, T_B, slow);
                    self.cold_exit(slow, eip);
                }
                if insn.reg() == 2 {
                    self.eip_to(T_B, next);
                    self.push_n(T_B, w);
                    self.a.mov(Size::W, r(0), T_C);
                    self.call_predicted(next, None, |e| e.goto_indirect(r(0)));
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
                // A fault in the middle must leave every register alone.
                let vals = [T_A, T_RES, T_B, T_C, T_D, T_E, r(0), r(1)];
                for (i, v) in vals.into_iter().enumerate() {
                    self.stack_at(n * i as u32);
                    self.load(w, v);
                }
                for (i, v) in vals.into_iter().rev().enumerate().filter(|&(i, _)| i != 4) {
                    self.write_gpr(ow, i, v);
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
            0x9a | 0xea | 0xca | 0xcb | 0xff if code16 && !insn.op32 && (op != 0xff || (matches!(insn.reg(), 3 | 5) && insn.mem.is_some())) => {
                self.far(insn, eip, next);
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
            0xcd if seg.kind == SegKind::Real && !x86::interp::tracing_ints() => {
                self.real_int(insn, eip, next);
                Step::End
            }
            0xcf if seg.kind == SegKind::Real && !insn.op32 => {
                self.real_iret(eip);
                Step::End
            }
            0xfa | 0xfb => {
                if seg.kind == SegKind::V86 || (seg.kind == SegKind::Pm && self.user) {
                    self.need_iopl3(eip);
                }
                if op == 0xfa {
                    self.a.str(Width::W, ZR, STATE, state::IF_FLAG as i32);
                    Step::Next
                } else {
                    self.sti();
                    Step::Sti
                }
            }
            0xd7 => {
                self.a.ubfx(Size::W, T_A, guest_reg(0), 0, 8);
                self.a.add(Size::W, T_ADDR, guest_reg(3), T_A);
                if !insn.addr32 {
                    self.a.uxth(T_ADDR, T_ADDR);
                }
                let s = insn.seg_override.unwrap_or(3) as usize;
                self.mseg = Some(s);
                self.add_flat_base(s);
                self.load(Width::B, T_A);
                self.a.bfi(Size::W, guest_reg(0), T_A, 0, 8);
                Step::Next
            }
            0xa4..=0xa7 | 0xaa..=0xaf => {
                self.seg_string(insn);
                Step::Next
            }
            0x8f if insn.reg() == 0 => {
                let (mut m, n) = (insn.mem?, if insn.op32 { 4 } else { 2 });
                if m.base == 4 {
                    // The address uses the ESP the pop leaves behind.
                    m.disp = m.disp.wrapping_add(n);
                    if seg.stack16 {
                        let (slow, done) = (self.a.label(), self.a.label());
                        self.a.uxth(T_A, guest_reg(4));
                        self.a.add_imm(Size::W, T_A, T_A, n);
                        self.a.tbnz(T_A, 16, slow);
                        self.cold_exit(slow, eip);
                        self.a.bind(done);
                    }
                }
                self.stack_at(0);
                self.load(w, T_A);
                self.ea(insn, &m);
                self.store(w, T_A);
                self.a.add_imm(Size::W, T_B, guest_reg(4), n);
                self.set_sp(T_B);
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

    /// Translates 16-bit and 8-bit operand forms that flat and segmented code
    /// share; None leaves `insn` to the other translators.
    pub(super) fn narrow_insn(&mut self, insn: &Insn, eip: u32) -> Option<Step> {
        if insn.rep != Rep::None {
            return None;
        }
        let op = insn.op;
        Some(match op {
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
                if self.mul_narrow(insn, bits).is_none() {
                    return Some(Step::Unsupported);
                }
                Step::Next
            }
            0xf6 | 0xf7 if matches!(insn.reg(), 6 | 7) && !(op == 0xf7 && insn.op32) => {
                let bits = if op == 0xf6 { 8 } else { 16 };
                if self.div_narrow(insn, eip, bits).is_none() {
                    return Some(Step::Unsupported);
                }
                Step::Next
            }
            0x69 | 0x6b | 0x1af if !insn.op32 => {
                let Some(b) = self.rm_w(insn, Ow::H, false) else { return Some(Step::Unsupported) };
                self.a.sxth(Size::W, T_D, b);
                if op == 0x1af {
                    self.a.sxth(Size::W, T_C, guest_reg(insn.reg()));
                } else {
                    let imm = if op == 0x6b { insn.imm as u8 as i8 as i32 as u32 } else { insn.imm as u16 as i16 as i32 as u32 };
                    self.a.mov_imm(Size::W, T_C, imm as u64);
                }
                self.imul16(insn.reg());
                Step::Next
            }
            0x102 | 0x103 if self.seg.is_none_or(|s| s.kind == SegKind::Pm) => {
                if self.descriptor_check(insn, eip).is_none() {
                    return Some(Step::Unsupported);
                }
                Step::Next
            }
            _ => return None,
        })
    }

    /// Loads segment register `s` with the selector in T_A and emits `finish`,
    /// the rest of the instruction, which changes nothing if the interpreter
    /// has to run it. T_RES survives until then.
    pub(super) fn load_sreg(&mut self, s: usize, eip: u32, next: u32, finish: impl Fn(&mut Emit) + Copy + 'static) {
        let slow = self.a.label();
        let window = self.seg.map(|g| g == FLAT);
        if window == Some(false) {
            self.seg_load(s, slow);
            finish(self);
            return self.cold_exit(slow, eip);
        }
        let loaded = self.a.label();
        if window.is_none() && s < 4 {
            let change = self.a.label();
            self.a.ldr(Width::W, T_B, STATE, SEL[s] as i32);
            self.a.eor(Size::W, T_B, T_B, T_A);
            self.a.cbnz(Size::W, T_B, change);
            self.defer(move |e| {
                e.a.bind(change);
                e.load_descriptor(s, slow, next, finish);
                e.a.b(loaded);
            });
        } else {
            self.load_descriptor(s, slow, next, finish);
        }
        self.a.bind(loaded);
        finish(self);
        self.cold_exit(slow, eip);
    }

    /// Calls the runtime to load `s`, and leaves for `next` when that puts the
    /// CPU in or out of `state::WINDOW`.
    fn load_descriptor(&mut self, s: usize, slow: Label, next: u32, finish: impl Fn(&mut Emit) + Copy + 'static) {
        let (again, other) = (self.a.label(), self.a.label());
        self.a.bind(again);
        self.a.movz(Size::W, load::SEG, s as u32, 0);
        let off = self.branch_offset(self.load_seg_va);
        self.a.bl_offset(off);
        self.a.cbnz(Size::W, load::RESULT, other);
        self.set_selector(s);
        self.defer(move |e| {
            let switch = e.a.label();
            e.a.bind(other);
            e.a.tbnz(load::RESULT, outcome::REFUSED, slow);
            e.a.tbnz(load::RESULT, outcome::SWITCH, switch);
            e.a.ldr(Width::B, T_B, load::AT, 5);
            e.orrw(T_B, T_B, 1);
            e.a.str(Width::B, T_B, load::AT, 5);
            e.a.b(again);
            e.a.bind(switch);
            e.set_selector(s);
            finish(e);
            e.leave_or_enter_window();
            e.a.mov_imm(Size::W, r(0), next as u64);
            e.goto_reg(r(0));
        });
    }

    fn set_selector(&mut self, s: usize) {
        self.a.str(Width::W, T_A, STATE, SEL[s] as i32);
        self.mark_loaded(s);
    }

    /// Goes on in `state::WINDOW` from flat code, or the other way round.
    fn leave_or_enter_window(&mut self) {
        let enter = self.seg.is_none();
        self.a.mov_imm(Size::X, T_B, if enter { state::WINDOW } else { 0 });
        self.a.str(Width::X, T_B, STATE, state::KEY_CTX as i32);
        for at in [state::VEPOCH, state::GEPOCH] {
            self.a.ldr(Width::W, T_B, STATE, at as i32);
            if enter {
                self.orrw(T_B, T_B, state::WINDOW_EPOCH);
            } else {
                self.andw(T_B, T_B, !state::WINDOW_EPOCH);
            }
            self.a.str(Width::W, T_B, STATE, at as i32);
        }
    }

    /// Loads segment register `s` with the selector in T_A, or branches to
    /// `slow` before changing anything. Uses T_A..T_E, T_RES excepted, and x3..x6.
    fn seg_load(&mut self, s: usize, slow: Label) {
        if self.seg.unwrap().kind != SegKind::Pm {
            self.a.str(Width::W, T_A, STATE, SEL[s] as i32);
            self.a.lsl_imm(Size::W, T_C, T_A, 4);
            self.a.str(Width::W, T_C, STATE, state::seg_base(s) as i32);
            return self.mark_loaded(s);
        }
        let cpl = if self.user { 3 } else { 0 };
        let (null, store) = (self.a.label(), self.a.label());
        let (lim, lo, rlim, wlim) = (T_D, r(6), r(4), r(5));
        self.andw(T_B, T_A, 0xfffc);
        self.a.cbz(Size::W, T_B, if s == SS { slow } else { null });
        self.fetch_desc(T_A, slow);
        self.a.ubfx(Size::X, T_B, T_E, 40, 8);
        if s == SS {
            // A present, accessed, writable data segment at DPL = RPL = CPL, as wide as the stack translated for.
            self.andw(T_C, T_B, !4 & 0xff);
            self.eorw(T_C, T_C, 0x93 | cpl << 5);
            self.a.cbnz(Size::W, T_C, slow);
            self.andw(T_C, T_A, 3);
            self.eorw(T_C, T_C, cpl);
            self.a.cbnz(Size::W, T_C, slow);
            if self.stack16() {
                self.a.tbnz(T_E, 54, slow);
            } else {
                self.a.tbz(T_E, 54, slow);
            }
        } else {
            let privileged = self.a.label();
            self.andw(T_C, T_B, 0x91);
            self.eorw(T_C, T_C, 0x91);
            self.a.cbnz(Size::W, T_C, slow);
            let data = self.a.label();
            self.a.tbz(T_B, 3, data);
            self.a.tbz(T_B, 1, slow);
            self.a.tbnz(T_B, 2, privileged);
            self.a.bind(data);
            self.a.ubfx(Size::W, T_C, T_B, 5, 2);
            if cpl == 3 {
                self.eorw(T_C, T_C, 3);
                self.a.cbnz(Size::W, T_C, slow);
            } else {
                self.andw(T_D, T_A, 3);
                self.a.sub(Size::W, T_C, T_C, T_D);
                self.a.tbnz(T_C, 31, slow);
            }
            self.a.bind(privileged);
        }
        self.desc_base(r(3));
        self.desc_limit(lim);
        // Code is read-only; expand-down data spans from past the limit to 64 KiB or 4 GiB.
        let (data, up, small, done) = (self.a.label(), self.a.label(), self.a.label(), self.a.label());
        self.a.mov(Size::X, lo, ZR);
        self.a.mov(Size::X, rlim, lim);
        self.a.mov(Size::X, wlim, lim);
        self.a.tbz(T_B, 3, data);
        self.a.mov(Size::X, wlim, ZR);
        self.a.b(done);
        self.a.bind(data);
        self.a.tbz(T_B, 2, up);
        self.a.mov(Size::X, lo, lim);
        self.a.movz(Size::X, rlim, 1, 1);
        self.a.tbz(T_E, 54, small);
        self.a.movz(Size::X, rlim, 1, 2);
        self.a.bind(small);
        self.a.mov(Size::X, wlim, rlim);
        self.a.bind(up);
        self.a.tbnz(T_B, 1, done);
        self.a.mov(Size::X, wlim, ZR);
        self.a.bind(done);
        self.a.b(store);
        self.a.bind(null);
        for reg in [r(3), lo, rlim, wlim, T_E] {
            self.a.mov(Size::X, reg, ZR);
        }
        self.a.bind(store);
        self.a.str(Width::W, T_A, STATE, SEL[s] as i32);
        self.a.str(Width::W, r(3), STATE, state::seg_base(s) as i32);
        self.a.str(Width::X, lo, STATE, (state::SEG_LO + 8 * s) as i32);
        self.a.str(Width::X, rlim, STATE, (state::SEG_RLIM + 8 * s) as i32);
        self.a.str(Width::X, wlim, STATE, (state::SEG_WLIM + 8 * s) as i32);
        self.a.str(Width::X, T_E, STATE, (state::SEG_DESC + 8 * s) as i32);
        self.mark_loaded(s);
    }

    fn mark_loaded(&mut self, s: usize) {
        self.a.ldr(Width::W, T_B, STATE, state::SEG_LOADED as i32);
        self.orrw(T_B, T_B, 1 << s);
        self.a.str(Width::W, T_B, STATE, state::SEG_LOADED as i32);
    }

    /// T_E = the descriptor of the non-null selector in `sel`, or 0 when the VM
    /// cannot read it; branches to `slow` past the table's limit. Uses T_ADDR and x3..x6.
    fn fetch_desc(&mut self, sel: Reg, slow: Label) {
        let (idx, limit, base, t) = (r(3), r(4), r(5), r(6));
        let (ldt, have) = (self.a.label(), self.a.label());
        self.andw(idx, sel, 0xfff8);
        self.a.tbnz(sel, 2, ldt);
        self.a.ldr(Width::W, limit, STATE, state::GDT_LIMIT as i32);
        self.a.ldr(Width::W, base, STATE, state::GDT_BASE as i32);
        self.a.b(have);
        self.a.bind(ldt);
        self.a.ldr(Width::W, limit, STATE, state::LDT_LIMIT as i32);
        self.a.ldr(Width::W, base, STATE, state::LDT_BASE as i32);
        self.a.bind(have);
        self.a.add_imm(Size::W, t, idx, 7);
        self.a.sub(Size::X, limit, limit, t);
        self.a.tbnz(limit, 63, slow);
        self.a.add(Size::W, T_ADDR, base, idx);
        let off = self.branch_offset(self.desc_read_va);
        self.a.bl_offset(off);
        self.a.cbz(Size::X, T_E, slow);
    }

    /// `dst` = the base of the descriptor in T_E.
    fn desc_base(&mut self, dst: Reg) {
        self.a.ubfx(Size::X, dst, T_E, 16, 24);
        self.a.lsr_imm(Size::X, T_C, T_E, 56);
        self.a.bfi(Size::W, dst, T_C, 24, 8);
    }

    /// `dst` = the limit plus one of the descriptor in T_E, as 64 bits.
    fn desc_limit(&mut self, dst: Reg) {
        let bytes = self.a.label();
        self.andw(dst, T_E, 0xffff);
        self.a.ubfx(Size::X, T_C, T_E, 48, 4);
        self.a.bfi(Size::W, dst, T_C, 16, 4);
        self.a.tbz(T_E, 55, bytes);
        self.a.lsl_imm(Size::W, dst, dst, 12);
        self.orrw(dst, dst, 0xfff);
        self.a.bind(bytes);
        self.a.add_imm(Size::X, dst, dst, 1);
    }

    /// A 16-bit far CALL, JMP or RETF to a code segment of the same privilege
    /// and size; anything else goes to the interpreter.
    fn far(&mut self, insn: &Insn, eip: u32, next: u32) {
        let seg = self.seg.unwrap();
        let op = insn.op;
        let ret = matches!(op, 0xca | 0xcb);
        let call = op == 0x9a || (op == 0xff && insn.reg() == 3);
        let slow = self.a.label();
        let (sel, off) = (T_A, T_RES);
        match op {
            0x9a | 0xea => {
                self.a.mov_imm(Size::W, off, (insn.imm & 0xffff) as u64);
                self.a.mov_imm(Size::W, sel, (insn.imm2 & 0xffff) as u64);
            }
            0xff => {
                let m = insn.mem.unwrap();
                self.ea(insn, &m);
                self.load(Width::H, off);
                self.a.add_imm(Size::W, T_ADDR, T_ADDR, 2);
                if !insn.addr32 {
                    self.a.uxth(T_ADDR, T_ADDR);
                }
                self.load(Width::H, sel);
            }
            _ => {
                self.stack_at(0);
                self.load(Width::H, off);
                self.stack_at(2);
                self.load(Width::H, sel);
            }
        }
        let base = r(3);
        if seg.kind == SegKind::Pm {
            let cpl = if self.user { 3 } else { 0 };
            self.andw(T_B, sel, 0xfffc);
            self.a.cbz(Size::W, T_B, slow);
            if ret || cpl == 0 {
                // RETF stays at the same privilege; CALL and JMP need RPL <= CPL.
                self.andw(T_B, sel, 3);
                self.eorw(T_B, T_B, cpl);
                self.a.cbnz(Size::W, T_B, slow);
            }
            self.fetch_desc(sel, slow);
            // A present, accessed, non-conforming 16-bit code segment at DPL = CPL.
            self.a.ubfx(Size::X, T_B, T_E, 40, 8);
            self.andw(T_C, T_B, 0xfd);
            self.eorw(T_C, T_C, 0x99 | cpl << 5);
            self.a.cbnz(Size::W, T_C, slow);
            self.a.tbnz(T_E, 54, slow);
            self.desc_limit(r(4));
            self.a.add_imm(Size::X, T_C, off, 1);
            self.a.sub(Size::X, T_C, r(4), T_C);
            self.a.tbnz(T_C, 63, slow);
            self.desc_base(base);
        } else {
            if ret {
                self.a.ldr(Width::X, r(4), STATE, (state::SEG_RLIM + 8 * CS) as i32);
                self.a.add_imm(Size::X, T_C, off, 1);
                self.a.sub(Size::X, T_C, r(4), T_C);
                self.a.tbnz(T_C, 63, slow);
            }
            self.a.lsl_imm(Size::W, base, sel, 4);
        }
        self.ctx_epoch(slow);
        if call {
            self.a.ldr(Width::W, T_B, STATE, state::CS_SEL as i32);
            self.push_n(T_B, Width::H);
            self.a.mov_imm(Size::W, T_B, next as u64);
            self.push_n(T_B, Width::H);
        }
        if ret {
            let release = 4 + if op == 0xca { insn.imm & 0xffff } else { 0 };
            self.add_const(T_B, guest_reg(4), release);
            self.set_sp(T_B);
        }
        if seg.kind == SegKind::Pm {
            let cpl = if self.user { 3 } else { 0 };
            self.andw(T_B, sel, 0xfffc);
            if cpl != 0 {
                self.orrw(T_B, T_B, cpl);
            }
            self.a.str(Width::W, T_B, STATE, state::CS_SEL as i32);
            self.a.ubfx(Size::X, T_B, T_E, 41, 1);
            self.a.sub(Size::X, T_B, ZR, T_B);
            self.a.and(Size::X, r(4), r(4), T_B);
            self.a.str(Width::X, r(4), STATE, (state::SEG_RLIM + 8 * CS) as i32);
            self.a.str(Width::X, ZR, STATE, (state::SEG_WLIM + 8 * CS) as i32);
            self.a.str(Width::X, ZR, STATE, (state::SEG_LO + 8 * CS) as i32);
            self.a.str(Width::X, T_E, STATE, (state::SEG_DESC + 8 * CS) as i32);
        } else {
            self.a.str(Width::W, sel, STATE, state::CS_SEL as i32);
        }
        self.enter_ctx(off);
        self.a.bind(slow);
        self.exit_interp(eip);
    }

    /// x5 = the dispatcher epoch of the context with CS base x3 (and the
    /// current mode), or a branch to `slow` when the host gave it none. Uses T_C, T_D and x6.
    fn ctx_epoch(&mut self, slow: Label) {
        let (base, epoch) = (r(3), r(5));
        self.a.lsr_imm(Size::W, epoch, base, 4);
        self.a.logic_shift(Logic::Eor, false, Size::W, epoch, epoch, base, Shift::Lsr, 16);
        self.andw(epoch, epoch, layout::CTX_ENTRIES as u32 - 1);
        self.runtime_page(r(6), layout::CTX_TABLE);
        self.a.add_shift(Size::X, r(6), r(6), epoch, Shift::Lsl, 4);
        self.a.ldr(Width::X, T_C, STATE, state::EKEY_MODE as i32);
        self.a.orr(Size::X, T_C, T_C, base);
        self.a.ldr_h(Width::X, T_D, r(6), 0);
        self.a.eor(Size::X, T_D, T_D, T_C);
        self.a.cbnz(Size::X, T_D, slow);
        self.a.ldr_h(Width::W, epoch, r(6), 8);
        self.a.ldr(Width::W, T_D, STATE, state::SEG_GEN as i32);
        self.a.add(Size::W, epoch, epoch, T_D);
    }

    /// Switches to the context with CS base x3 and epoch x5 and dispatches at `ip`.
    fn enter_ctx(&mut self, ip: Reg) {
        let (base, epoch) = (r(3), r(5));
        self.a.str(Width::W, base, STATE, state::CS_BASE as i32);
        self.a.str(Width::W, base, STATE, state::seg_base(CS) as i32);
        self.a.ldr(Width::X, T_C, STATE, state::KEY_CTX as i32);
        self.a.bfi(Size::X, T_C, base, 37, 12);
        self.a.str(Width::X, T_C, STATE, state::KEY_CTX as i32);
        self.a.str(Width::W, epoch, STATE, state::VEPOCH as i32);
        self.a.str(Width::W, epoch, STATE, state::GEPOCH as i32);
        self.mark_loaded(CS);
        self.goto_reg(ip);
    }

    /// INT n in real mode, through the interrupt vector table.
    fn real_int(&mut self, insn: &Insn, eip: u32, next: u32) {
        use x86::cpu::flags;
        let n = insn.imm & 0xff;
        let (slow, sel, off, base) = (self.a.label(), T_A, T_RES, r(3));
        self.a.ldr(Width::W, T_B, STATE, state::EFLAGS_REST as i32);
        self.a.tbnz(T_B, flags::TF.trailing_zeros(), slow);
        self.a.ldr(Width::W, T_D, STATE, state::IDT_LIMIT as i32);
        self.a.sub_imm(Size::W, T_D, T_D, n * 4 + 3);
        self.a.tbnz(T_D, 31, slow);
        self.a.ldr(Width::W, T_C, STATE, state::IDT_BASE as i32);
        self.add_const(T_ADDR, T_C, n * 4);
        self.a.ldr(Width::W, T_C, T_ADDR, 0);
        self.a.lsr_imm(Size::W, sel, T_C, 16);
        self.a.uxth(off, T_C);
        self.a.lsl_imm(Size::W, base, sel, 4);
        self.ctx_epoch(slow);
        self.flags_image(T_D);
        self.push_n(T_D, Width::H);
        self.a.ldr(Width::W, T_D, STATE, state::CS_SEL as i32);
        self.push_n(T_D, Width::H);
        self.a.mov_imm(Size::W, T_D, next as u64);
        self.push_n(T_D, Width::H);
        self.a.str(Width::W, ZR, STATE, state::IF_FLAG as i32);
        self.a.ldr(Width::W, T_B, STATE, state::EFLAGS_REST as i32);
        self.andw(T_B, T_B, !flags::AC);
        self.a.str(Width::W, T_B, STATE, state::EFLAGS_REST as i32);
        self.a.str(Width::W, sel, STATE, state::CS_SEL as i32);
        self.enter_ctx(off);
        self.a.bind(slow);
        self.exit_interp(eip);
    }

    /// A 16-bit IRET in real mode.
    fn real_iret(&mut self, eip: u32) {
        use x86::cpu::flags;
        let (slow, sel, off, base, fl) = (self.a.label(), T_A, T_RES, r(3), r(4));
                self.stack_at(0);
        self.load(Width::H, off);
        self.stack_at(2);
        self.load(Width::H, sel);
        self.stack_at(4);
        self.load(Width::H, fl);
        self.a.ldr(Width::X, T_D, STATE, (state::SEG_RLIM + 8 * CS) as i32);
        self.a.add_imm(Size::X, T_C, off, 1);
        self.a.sub(Size::X, T_C, T_D, T_C);
        self.a.tbnz(T_C, 63, slow);
        self.a.lsl_imm(Size::W, base, sel, 4);
        self.ctx_epoch(slow);
        self.apply_flags(fl, flags::NT | flags::IOPL, slow);
        self.a.ubfx(Size::W, T_B, fl, 9, 1);
        self.a.str(Width::W, T_B, STATE, state::IF_FLAG as i32);
        self.a.add_imm(Size::W, T_B, guest_reg(4), 6);
        self.set_sp(T_B);
        self.a.str(Width::W, sel, STATE, state::CS_SEL as i32);
        self.enter_ctx(off);
        self.a.bind(slow);
        self.exit_interp(eip);
    }

    /// `d` = `n` & `imm`, for any `imm`.
    fn andw(&mut self, d: Reg, n: Reg, imm: u32) {
        if !self.a.logic_imm(Logic::And, Size::W, d, n, imm as u64) {
            self.a.mov_imm(Size::W, CHAIN_TMP, imm as u64);
            self.a.and(Size::W, d, n, CHAIN_TMP);
        }
    }

    fn orrw(&mut self, d: Reg, n: Reg, imm: u32) {
        let ok = self.a.logic_imm(Logic::Orr, Size::W, d, n, imm as u64);
        assert!(ok);
    }

    /// `d` = `n` ^ `imm`, for any `imm`.
    fn eorw(&mut self, d: Reg, n: Reg, imm: u32) {
        if imm == 0 {
            self.a.mov(Size::W, d, n);
        } else if !self.a.logic_imm(Logic::Eor, Size::W, d, n, imm as u64) {
            self.a.mov_imm(Size::W, CHAIN_TMP, imm as u64);
            self.a.eor(Size::W, d, n, CHAIN_TMP);
        }
    }

    /// T_ADDR = SP + `n` (or ESP + `n`), a stack offset.
    fn stack_at(&mut self, n: u32) {
        self.fold = None;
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
        let seg = self.seg.unwrap_or(FLAT);
        let cpl0 = seg.kind == SegKind::Real || (seg.kind == SegKind::Pm && !self.user);
        let slow = self.a.label();
        // Below IOPL 3, V86 mode faults and protected mode keeps IF.
        let keep_if = self.a.label();
        let iopl_not3 = |e: &mut Self, to: Label| {
            e.a.ldr(Width::W, T_B, STATE, state::EFLAGS_REST as i32);
            e.a.ubfx(Size::W, T_B, T_B, 12, 2);
            e.eorw(T_B, T_B, 3);
            e.a.cbnz(Size::W, T_B, to);
        };
        if seg.kind == SegKind::V86 {
            iopl_not3(self, slow);
        }
        let w = if insn.op32 { Width::W } else { Width::H };
        self.stack_at(0);
        self.load(w, T_A);
        let mut rest = flags::NT | if cpl0 { flags::IOPL } else { 0 };
        if insn.op32 {
            rest |= flags::RF | flags::AC | flags::ID;
        }
        self.apply_flags(T_A, rest, slow);
        if !cpl0 && seg.kind == SegKind::Pm {
            iopl_not3(self, keep_if);
        }
        self.a.ubfx(Size::W, T_B, T_A, 9, 1);
        self.a.str(Width::W, T_B, STATE, state::IF_FLAG as i32);
        self.a.bind(keep_if);
        self.a.add_imm(Size::W, T_B, guest_reg(4), if insn.op32 { 4 } else { 2 });
        self.set_sp(T_B);
        self.goto_dispatch(next);
        self.a.bind(slow);
        self.exit_interp(eip);
        Step::End
    }

    /// Loads the flags POPF and IRET take from `v` but IF: the arithmetic
    /// flags, DF, and the bits of `rest` into `State::eflags_rest`; branches to
    /// `slow` first if TF would change. Uses T_B and T_C.
    fn apply_flags(&mut self, v: Reg, rest: u32, slow: Label) {
        use x86::cpu::flags;
        self.a.ldr(Width::W, T_B, STATE, state::EFLAGS_REST as i32);
        self.a.eor(Size::W, T_C, T_B, v);
        self.a.tbnz(T_C, flags::TF.trailing_zeros(), slow);
        self.a.mov_imm(Size::W, T_C, rest as u64);
        self.a.bic(Size::W, T_B, T_B, T_C);
        self.a.and(Size::W, T_C, v, T_C);
        self.a.orr(Size::W, T_B, T_B, T_C);
        self.a.str(Width::W, T_B, STATE, state::EFLAGS_REST as i32);
        self.a.ubfx(Size::W, T_C, v, 7, 1);
        self.a.ubfx(Size::W, T_B, v, 6, 1);
        self.a.logic_shift(Logic::Orr, false, Size::W, T_C, T_B, T_C, Shift::Lsl, 1);
        self.a.ubfx(Size::W, T_B, v, 0, 1);
        let ok = self.a.logic_imm(Logic::Eor, Size::W, T_B, T_B, 1);
        assert!(ok);
        self.a.logic_shift(Logic::Orr, false, Size::W, T_C, T_B, T_C, Shift::Lsl, 1);
        self.a.ubfx(Size::W, T_B, v, 11, 1);
        self.a.logic_shift(Logic::Orr, false, Size::W, T_C, T_B, T_C, Shift::Lsl, 1);
        self.a.rmif(T_C, 0, 0b1111);
        self.a.ubfx(Size::W, T_B, v, 2, 1);
        let ok = self.a.logic_imm(Logic::Eor, Size::W, PF_RESULT, T_B, 1);
        assert!(ok);
        let ok = self.a.logic_imm(Logic::And, Size::W, AF_AUX, v, flags::AF as u64);
        assert!(ok);
        self.a.ubfx(Size::W, T_B, v, 10, 1);
        self.a.str(Width::W, T_B, STATE, state::DF as i32);
    }

    /// LAR, LSL, VERR and VERW: ZF tells whether the code or data segment is
    /// visible, and for VERR and VERW readable or writable; LAR and LSL then load
    /// its access rights or limit. System descriptors go to the interpreter.
    pub(super) fn descriptor_check(&mut self, insn: &Insn, eip: u32) -> Option<()> {
        // `fetch_desc` uses registers x87 code keeps its state in.
        self.x87_leave();
        let v = self.rm_w(insn, Ow::H, false)?;
        if v != T_A {
            self.a.uxth(T_A, v);
        }
        let (slow, fail, ok, check, done) = (self.a.label(), self.a.label(), self.a.label(), self.a.label(), self.a.label());
        self.andw(T_B, T_A, 0xfffc);
        self.a.cbz(Size::W, T_B, fail);
        self.fetch_desc(T_A, fail);
        self.a.ubfx(Size::X, T_B, T_E, 40, 8);
        self.a.tbz(T_B, 4, slow);
        self.a.tbz(T_B, 3, check);
        self.a.tbnz(T_B, 2, ok);
        self.a.bind(check);
        self.a.ubfx(Size::W, T_C, T_B, 5, 2);
        if self.user {
            self.eorw(T_C, T_C, 3);
            self.a.cbnz(Size::W, T_C, fail);
        } else {
            self.andw(T_D, T_A, 3);
            self.a.sub(Size::W, T_C, T_C, T_D);
            self.a.tbnz(T_C, 31, fail);
        }
        self.a.bind(ok);
        if insn.op == 0x100 {
            let right = self.a.label();
            if insn.reg() == 5 {
                self.a.tbnz(T_B, 3, fail);
            } else {
                self.a.tbz(T_B, 3, right);
            }
            self.a.tbz(T_B, 1, fail);
            self.a.bind(right);
        } else if insn.op == 0x103 {
            self.desc_limit(T_D);
            self.a.sub_imm(Size::X, T_D, T_D, 1);
        } else {
            self.a.lsr_imm(Size::X, T_D, T_E, 32);
            self.andw(T_D, T_D, 0x00ff_ff00);
        }
        if insn.op != 0x100 {
            self.write_gpr(if insn.op32 { Ow::D } else { Ow::H }, insn.reg(), T_D);
        }
        self.a.movz(Size::W, T_C, 4, 0);
        self.a.rmif(T_C, 0, 0b0100);
        self.a.b(done);
        self.a.bind(fail);
        self.a.movz(Size::W, T_C, 0, 0);
        self.a.rmif(T_C, 0, 0b0100);
        self.cold_exit(slow, eip);
        self.a.bind(done);
        Some(())
    }

    /// MOVS, STOS, LODS, CMPS and SCAS, with their REP loop, indexing with SI,
    /// DI and CX or their 32-bit forms by address size.
    fn seg_string(&mut self, insn: &Insn) {
        self.need = super::flags::ALL;
        let (back, done) = (self.a.label(), self.a.label());
        self.a.ldr(Width::W, T_D, STATE, state::DF as i32);
        self.a.cbnz(Size::W, T_D, back);
        self.seg_string_loop(insn, false);
        self.a.b(done);
        self.a.bind(back);
        self.seg_string_loop(insn, true);
        self.a.bind(done);
    }

    fn seg_string_loop(&mut self, insn: &Insn, back: bool) {
        let op = insn.op;
        let w = Ow::of(op, insn.op32);
        let n = match w {
            Ow::B => 1,
            Ow::H => 2,
            Ow::D => 4,
        };
        let a16 = !insn.addr32;
        let (esi, edi, ecx) = (guest_reg(6), guest_reg(7), guest_reg(1));
        let src = insn.seg_override.unwrap_or(3) as usize;
        let rep = insn.rep != Rep::None;
        let compares = matches!(op, 0xa6 | 0xa7 | 0xae | 0xaf);
        let (top, done) = (self.a.label(), self.a.label());
        let at = |e: &mut Self, r: Reg, seg: usize| {
            if a16 {
                e.a.uxth(T_ADDR, r);
            } else {
                e.a.mov(Size::W, T_ADDR, r);
            }
            e.mseg = Some(seg);
            e.add_flat_base(seg);
        };
        let step = |e: &mut Self, r: Reg| {
            if back {
                e.a.sub_imm(Size::W, T_C, r, n);
            } else {
                e.a.add_imm(Size::W, T_C, r, n);
            }
            if a16 {
                e.a.bfi(Size::W, r, T_C, 0, 16);
            } else {
                e.a.mov(Size::W, r, T_C);
            }
        };
        self.a.bind(top);
        if rep {
            if a16 {
                self.a.uxth(T_C, ecx);
                self.a.cbz(Size::W, T_C, done);
            } else {
                self.a.cbz(Size::W, ecx, done);
            }
        }
        match op {
            0xa4 | 0xa5 => {
                at(self, esi, src);
                self.load(w.mem(), T_A);
                at(self, edi, 0);
                self.store(w.mem(), T_A);
                step(self, esi);
                step(self, edi);
            }
            0xaa | 0xab => {
                at(self, edi, 0);
                let v = self.read_gpr(w, 0, T_A);
                self.store(w.mem(), v);
                step(self, edi);
            }
            0xac | 0xad => {
                at(self, esi, src);
                self.load(w.mem(), T_A);
                self.write_gpr(w, 0, T_A);
                step(self, esi);
            }
            0xa6 | 0xa7 => {
                at(self, esi, src);
                self.load(w.mem(), T_A);
                at(self, edi, 0);
                self.load(w.mem(), T_B);
                step(self, esi);
                step(self, edi);
            }
            _ => {
                at(self, edi, 0);
                self.load(w.mem(), T_B);
                step(self, edi);
            }
        }
        if rep {
            self.a.sub_imm(Size::W, T_C, ecx, 1);
            if a16 {
                self.a.bfi(Size::W, ecx, T_C, 0, 16);
            } else {
                self.a.mov(Size::W, ecx, T_C);
            }
        }
        if compares {
            let a = if matches!(op, 0xae | 0xaf) { self.read_gpr(w, 0, T_A) } else { T_A };
            self.alu(7, w, a, T_B);
            match insn.rep {
                Rep::Rep => self.a.b_cond(Cond::Eq, top),
                Rep::Repne => self.a.b_cond(Cond::Ne, top),
                Rep::None => {}
            }
        } else if rep {
            self.a.b(top);
        }
        self.a.bind(done);
    }

    /// RCL or RCR by one: only CF and OF change.
    pub(super) fn rotate_carry1(&mut self, insn: &Insn, bits: u32) -> Option<()> {
        let w = match bits {
            8 => Ow::B,
            16 => Ow::H,
            _ => Ow::D,
        };
        let a = self.rm_w(insn, w, true)?;
        let left = insn.reg() == 2;
        let (cf, out, of) = (T_B, T_C, T_D);
        self.a.cset(Size::W, cf, Cond::Lo);
        if left {
            self.a.ubfx(Size::W, out, a, bits - 1, 1);
            self.a.lsl_imm(Size::W, T_RES, a, 1);
            self.a.orr(Size::W, T_RES, T_RES, cf);
            self.a.ubfx(Size::W, of, T_RES, bits - 1, 1);
            self.a.eor(Size::W, of, of, out);
        } else {
            self.a.ubfx(Size::W, of, a, bits - 1, 1);
            self.a.eor(Size::W, of, of, cf);
            self.a.ubfx(Size::W, out, a, 0, 1);
            self.a.ubfx(Size::W, T_RES, a, 1, bits - 1);
            self.a.bfi(Size::W, T_RES, cf, bits - 1, 1);
        }
        // NZCV holds the inverse of CF in C.
        self.eorw(out, out, 1);
        self.a.logic_shift(Logic::Orr, false, Size::W, of, of, out, Shift::Lsl, 1);
        self.a.rmif(of, 0, 0b0011);
        self.write_rm(insn, w, T_RES);
        Some(())
    }

    /// 16-bit IMUL of the sign-extended T_C and T_D into register `dst`.
    fn imul16(&mut self, dst: usize) {
        self.a.mul(Size::W, T_RES, T_C, T_D);
        if self.need != 0 {
            self.a.sxth(Size::W, T_C, T_RES);
            self.a.eor(Size::W, T_C, T_C, T_RES);
            self.a.cmp_imm(Size::W, T_C, 0);
            self.a.cset(Size::W, T_B, Cond::Ne);
            self.a.lsl_imm(Size::W, T_C, T_RES, 16);
            self.a.tst(Size::W, T_C, T_C);
            self.a.movz(Size::W, T_C, 2, 0);
            self.a.sub(Size::W, T_C, T_C, T_B);
            self.a.rmif(T_C, 0, 0b0011);
            self.a.mov(Size::W, PF_RESULT, T_RES);
            self.a.mov(Size::W, AF_AUX, ZR);
        }
        self.a.bfi(Size::W, guest_reg(dst), T_RES, 0, 16);
    }

    /// LOOPNE, LOOPE, LOOP and JCXZ to `target`, counting CX or ECX by address size.
    pub(super) fn loop_cx(&mut self, insn: &Insn, next: u32, target: u32) {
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
