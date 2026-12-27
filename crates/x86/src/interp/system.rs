//! Protected-mode machinery: descriptors, segment loads, interrupt delivery
//! and far control transfers.

use super::{Ctx, Exception, Res, Source, Trap, gp, ud, vector};
use super::mem::{Access, canonical};
use crate::bus::Bus;
use crate::cpu::{CS, DS, ES, FS, GS, SS, Segment, attr, cr0, cr4, flags};
use crate::msr;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Descriptor {
    pub lo: u32,
    pub hi: u32,
}

impl Descriptor {
    pub fn attr(&self) -> u16 {
        ((self.hi >> 8) & 0xf0ff) as u16
    }

    pub fn base(&self) -> u32 {
        (self.lo >> 16) | (self.hi & 0xff) << 16 | (self.hi & 0xff00_0000)
    }

    pub fn limit(&self) -> u32 {
        let raw = (self.lo & 0xffff) | (self.hi & 0x000f_0000);
        if self.hi & (1 << 23) != 0 { raw << 12 | 0xfff } else { raw }
    }

    pub fn present(&self) -> bool {
        self.hi & (1 << 15) != 0
    }

    pub fn dpl(&self) -> u8 {
        ((self.hi >> 13) & 3) as u8
    }

    pub fn system(&self) -> bool {
        self.hi & (1 << 12) == 0
    }

    pub fn typ(&self) -> u8 {
        ((self.hi >> 8) & 0xf) as u8
    }

    pub fn is_code(&self) -> bool {
        !self.system() && self.typ() & 8 != 0
    }

    pub fn conforming(&self) -> bool {
        self.is_code() && self.typ() & 4 != 0
    }

    pub fn readable(&self) -> bool {
        !self.system() && (self.typ() & 8 == 0 || self.typ() & 2 != 0)
    }

    /// 64-bit code, for a CPU in long mode.
    pub fn long(&self) -> bool {
        self.is_code() && self.hi & (1 << 21) != 0
    }

    pub fn big(&self) -> bool {
        self.hi & (1 << 22) != 0
    }

    pub fn writable_data(&self) -> bool {
        !self.system() && self.typ() & 0xa == 2
    }

    pub fn segment(&self, selector: u16) -> Segment {
        Segment { selector, attr: self.attr(), base: self.base() as u64, limit: self.limit() }
    }

    /// Gate target offset (bits 0..=15 and 48..=63).
    pub fn gate_offset(&self) -> u32 {
        (self.lo & 0xffff) | (self.hi & 0xffff_0000)
    }

    pub fn gate_selector(&self) -> u16 {
        (self.lo >> 16) as u16
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TaskSwitch {
    /// Through a task gate in the IDT, saving this EIP in the old task.
    Gate(u64),
    /// IRET with NT set, back to the task in the TSS back link.
    Iret,
    /// A far jump, which leaves the old task for good.
    Jump,
    /// A far call, which the new task returns from with IRET.
    Call,
}

fn ts<T>(sel: u16) -> Res<T> {
    Err(Exception::with_error(vector::TS, sel_error(sel)).into())
}

fn sel_error(sel: u16) -> u32 {
    (sel & !3) as u32
}

/// The null SS that 64-bit code runs with after an interrupt from an outer level.
fn null_ss(sel: u16, cpl: u8) -> Segment {
    Segment { selector: sel, attr: (cpl as u16) << 5, limit: 0, base: 0 }
}

impl<B: Bus> Ctx<'_, B> {
    /// Reads the descriptor for `sel`; faults with `#GP(sel)` when it lies outside the table.
    pub fn descriptor(&mut self, sel: u16) -> Res<(Descriptor, u64)> {
        let (base, limit) = if sel & 4 != 0 {
            if !self.cpu.ldtr.present() {
                return gp(sel_error(sel));
            }
            (self.cpu.ldtr.base, self.cpu.ldtr.limit)
        } else {
            (self.cpu.gdtr.base, self.cpu.gdtr.limit as u32)
        };
        let off = (sel & !7) as u32;
        if off + 7 > limit {
            return gp(sel_error(sel));
        }
        let addr = base.wrapping_add(off as u64);
        Ok((self.read_descriptor(addr)?, addr))
    }

    fn read_descriptor(&mut self, addr: u64) -> Res<Descriptor> {
        Ok(Descriptor { lo: self.read_sys32(addr)?, hi: self.read_sys32(addr.wrapping_add(4))? })
    }

    /// The upper half of the 16-byte system descriptor at `addr`: bits 63:32 of its base or offset.
    fn upper_half(&mut self, sel: u16, addr: u64) -> Res<u64> {
        let (base, limit) = if sel & 4 != 0 { (self.cpu.ldtr.base, self.cpu.ldtr.limit) } else { (self.cpu.gdtr.base, self.cpu.gdtr.limit as u32) };
        if addr.wrapping_sub(base) + 15 > limit as u64 {
            return gp(sel_error(sel));
        }
        let upper = self.read_descriptor(addr.wrapping_add(8))?;
        if upper.hi & 0x1f00 != 0 {
            return gp(sel_error(sel));
        }
        Ok((upper.lo as u64) << 32)
    }

    /// Checks a new instruction pointer against the code segment that it is for.
    fn check_target(&self, sel: u16, d: &Descriptor, eip: u64) -> Res<()> {
        if self.cpu.long_mode && d.long() {
            if d.big() {
                return gp(sel_error(sel));
            }
            return if canonical(eip) { Ok(()) } else { gp(0) };
        }
        if eip > d.limit() as u64 { gp(0) } else { Ok(()) }
    }

    fn set_accessed(&mut self, d: &mut Descriptor, addr: u64) -> Res<()> {
        if d.hi & (1 << 8) == 0 {
            d.hi |= 1 << 8;
            self.write_sys(addr.wrapping_add(4), 4, d.hi as u64)?;
        }
        Ok(())
    }

    /// MOV/POP/LxS to a data or stack segment register.
    pub fn load_seg(&mut self, seg: usize, sel: u16) -> Res<()> {
        if !self.cpu.protected_mode() || self.cpu.v86_mode() {
            let v86 = self.cpu.v86_mode();
            let s = &mut self.cpu.segs[seg];
            s.selector = sel;
            s.base = (sel as u64) << 4;
            if v86 {
                *s = Segment::real(sel);
                s.attr |= 3 << 5;
                if seg == CS {
                    s.attr |= attr::CODE;
                }
            }
            if seg == SS {
                self.cpu.interrupt_shadow = true;
            }
            return Ok(());
        }
        debug_assert!(seg != CS);
        let cpl = self.cpu.cpl();
        if sel & !3 == 0 {
            if seg == SS {
                if !self.cpu.code64() || cpl == 3 || (sel & 3) as u8 != cpl {
                    return gp(0);
                }
                self.cpu.segs[SS] = null_ss(sel, cpl);
                self.cpu.interrupt_shadow = true;
                return Ok(());
            }
            self.load_null(seg, sel);
            return Ok(());
        }
        let (mut d, addr) = self.descriptor(sel)?;
        let rpl = (sel & 3) as u8;
        if seg == SS {
            if rpl != cpl || d.dpl() != cpl || !d.writable_data() {
                return gp(sel_error(sel));
            }
            if !d.present() {
                return Err(Exception::with_error(vector::SS, sel_error(sel)).into());
            }
            self.cpu.interrupt_shadow = true;
        } else {
            if !d.readable() {
                return gp(sel_error(sel));
            }
            if !d.conforming() && (rpl > d.dpl() || cpl > d.dpl()) {
                return gp(sel_error(sel));
            }
            if !d.present() {
                return Err(Exception::with_error(vector::NP, sel_error(sel)).into());
            }
        }
        self.set_accessed(&mut d, addr)?;
        self.cpu.segs[seg] = d.segment(sel);
        Ok(())
    }

    /// AMD's CPUs keep the base of FS and GS, which matters only in long mode.
    fn load_null(&mut self, seg: usize, sel: u16) {
        let base = if self.cpu.long_mode && matches!(seg, FS | GS) { self.cpu.segs[seg].base } else { 0 };
        self.cpu.segs[seg] = Segment { selector: sel, base, ..Default::default() };
    }

    fn load_cs_checked(&mut self, sel: u16, d: &mut Descriptor, addr: u64, new_cpl: u8) -> Res<()> {
        self.set_accessed(d, addr)?;
        let mut s = d.segment((sel & !3) | new_cpl as u16);
        s.attr |= attr::ACCESSED;
        self.cpu.segs[CS] = s;
        Ok(())
    }

    /// Validates a code-segment target for JMP/CALL far within the same privilege level.
    fn code_target(&mut self, sel: u16) -> Res<(Descriptor, u64)> {
        if sel & !3 == 0 {
            return gp(0);
        }
        let (d, addr) = self.descriptor(sel)?;
        let cpl = self.cpu.cpl();
        if !d.is_code() {
            if d.system() && !self.cpu.long_mode {
                return Err(Trap::Unimplemented(format!("far transfer through system descriptor type {}", d.typ())));
            }
            return gp(sel_error(sel));
        }
        let rpl = (sel & 3) as u8;
        let ok = if d.conforming() { d.dpl() <= cpl } else { rpl <= cpl && d.dpl() == cpl };
        if !ok {
            return gp(sel_error(sel));
        }
        if !d.present() {
            return Err(Exception::with_error(vector::NP, sel_error(sel)).into());
        }
        Ok((d, addr))
    }

    pub fn jmp_far(&mut self, sel: u16, eip: u64) -> Res<()> {
        if !self.cpu.protected_mode() || self.cpu.v86_mode() {
            self.load_cs_real(sel);
            self.cpu.eip = eip;
            return Ok(());
        }
        if let Some(gate) = self.call_gate(sel)? {
            return self.through_call_gate(sel, gate, false);
        }
        if let Some(tss) = self.task(sel)? {
            return self.task_switch(tss, TaskSwitch::Jump, None);
        }
        let (mut d, addr) = self.code_target(sel)?;
        self.check_target(sel, &d, eip)?;
        let cpl = self.cpu.cpl();
        self.load_cs_checked(sel, &mut d, addr, cpl)?;
        self.cpu.eip = eip;
        Ok(())
    }

    /// The TSS that a far transfer to `sel` switches to, straight or through a task gate.
    fn task(&mut self, sel: u16) -> Res<Option<u16>> {
        if sel & !3 == 0 {
            return Ok(None);
        }
        let (d, _) = self.descriptor(sel)?;
        if !d.system() || !matches!(d.typ(), 1 | 3 | 5 | 9 | 11) || self.cpu.long_mode {
            return Ok(None);
        }
        if d.dpl() < self.cpu.cpl().max((sel & 3) as u8) {
            return gp(sel_error(sel));
        }
        if d.typ() != 5 {
            return Ok(Some(sel));
        }
        if !d.present() {
            return Err(Exception::with_error(vector::NP, sel_error(sel)).into());
        }
        Ok(Some(d.gate_selector()))
    }

    /// The descriptor for `sel` when it is a 16- or 32-bit call gate.
    fn call_gate(&mut self, sel: u16) -> Res<Option<Descriptor>> {
        if sel & !3 == 0 {
            return Ok(None);
        }
        let (d, _) = self.descriptor(sel)?;
        Ok((d.system() && (d.typ() == 12 || d.typ() == 4 && !self.cpu.long_mode)).then_some(d))
    }

    fn through_call_gate(&mut self, gate_sel: u16, gate: Descriptor, call: bool) -> Res<()> {
        let cpl = self.cpu.cpl();
        if gate.dpl() < cpl || gate.dpl() < (gate_sel & 3) as u8 {
            return gp(sel_error(gate_sel));
        }
        if !gate.present() {
            return Err(Exception::with_error(vector::NP, sel_error(gate_sel)).into());
        }
        let sel = gate.gate_selector();
        if sel & !3 == 0 {
            return gp(0);
        }
        if self.cpu.long_mode {
            return self.through_long_call_gate(gate_sel, gate, call);
        }
        let (mut d, addr) = self.descriptor(sel)?;
        let inner = !d.conforming() && d.dpl() < cpl;
        if !d.is_code() || d.dpl() > cpl || (!call && inner) {
            return gp(sel_error(sel));
        }
        if !d.present() {
            return Err(Exception::with_error(vector::NP, sel_error(sel)).into());
        }
        let sz = if gate.typ() == 12 { 4 } else { 2 };
        let offset = if sz == 4 { gate.gate_offset() } else { gate.gate_offset() & 0xffff };
        if offset > d.limit() {
            return gp(0);
        }
        let offset = offset as u64;
        let old_cs = self.cpu.segs[CS].selector as u64;
        let ret = self.cpu.eip;
        if !call {
            self.load_cs_checked(sel, &mut d, addr, cpl)?;
        } else if inner {
            let new_cpl = d.dpl();
            let (new_ss, new_esp) = self.tss_stack(new_cpl)?;
            let count = gate.hi & 0x1f;
            let params = (0..count).map(|i| self.peek(i * sz, sz)).collect::<Res<Vec<u64>>>()?;
            let old_ss = self.cpu.segs[SS].selector as u64;
            let old_esp = self.sp();
            let saved = (self.cpu.segs, self.cpu.regs[4]);
            let result = (|| -> Res<()> {
                self.load_cs_checked(sel, &mut d, addr, new_cpl)?;
                self.load_ss_for_cpl(new_ss, new_cpl)?;
                self.cpu.regs[4] = new_esp;
                self.push(old_ss, sz)?;
                self.push(old_esp, sz)?;
                for &p in params.iter().rev() {
                    self.push(p, sz)?;
                }
                self.push(old_cs, sz)?;
                self.push(ret, sz)
            })();
            if let Err(err) = result {
                self.cpu.segs = saved.0;
                self.cpu.regs[4] = saved.1;
                return Err(err);
            }
        } else {
            let saved_sp = self.cpu.regs[4];
            if let Err(e) = self.push(old_cs, sz).and_then(|_| self.push(ret, sz)) {
                self.cpu.regs[4] = saved_sp;
                return Err(e);
            }
            self.load_cs_checked(sel, &mut d, addr, cpl)?;
        }
        self.cpu.eip = offset;
        Ok(())
    }

    fn through_long_call_gate(&mut self, gate_sel: u16, gate: Descriptor, call: bool) -> Res<()> {
        let cpl = self.cpu.cpl();
        let (_, gate_addr) = self.descriptor(gate_sel)?;
        let offset = self.upper_half(gate_sel, gate_addr)? | gate.gate_offset() as u64;
        let sel = gate.gate_selector();
        let (mut d, addr) = self.descriptor(sel)?;
        let inner = !d.conforming() && d.dpl() < cpl;
        if !d.long() || d.big() || d.dpl() > cpl || (!call && inner) {
            return gp(sel_error(sel));
        }
        if !d.present() {
            return Err(Exception::with_error(vector::NP, sel_error(sel)).into());
        }
        if !canonical(offset) {
            return gp(0);
        }
        let new_cpl = if inner { d.dpl() } else { cpl };
        if call {
            let old = (self.cpu.segs[CS].selector as u64, self.cpu.segs[SS].selector as u64, self.cpu.regs[4], self.cpu.eip);
            let (cs, ss, rsp, ret) = old;
            if inner {
                let stack = self.long_stack(4 + 8 * new_cpl as u32)?;
                self.push_frame(stack, new_cpl, &[ret, cs, rsp, ss])?;
                self.cpu.segs[SS] = null_ss(new_cpl as u16, new_cpl);
            } else {
                self.push_frame(rsp, cpl, &[ret, cs])?;
            }
        }
        self.load_cs_checked(sel, &mut d, addr, new_cpl)?;
        self.cpu.eip = offset;
        Ok(())
    }

    /// Reads a stack pointer from the 64-bit TSS.
    fn long_stack(&mut self, off: u32) -> Res<u64> {
        let tr = self.cpu.tr;
        if off + 7 > tr.limit {
            return Err(Exception::with_error(vector::TS, sel_error(tr.selector)).into());
        }
        self.read_sys(tr.base.wrapping_add(off as u64), 8)
    }

    /// Stores quadwords below `rsp`, the first one lowest, and moves RSP there.
    /// Nothing has changed if it faults.
    fn push_frame(&mut self, rsp: u64, cpl: u8, frame: &[u64]) -> Res<()> {
        let at = |i: usize| rsp.wrapping_sub(8 * (frame.len() - i) as u64);
        if !canonical(at(0)) || !canonical(rsp.wrapping_sub(1)) {
            return Err(Exception::with_error(vector::SS, 0).into());
        }
        for lin in [at(frame.len() - 1), at(0)] {
            self.translate(lin, Access::Write, cpl == 3)?;
        }
        for (i, &v) in frame.iter().enumerate() {
            self.write_lin(at(i), 8, v, cpl == 3)?;
        }
        self.cpu.regs[4] = at(0);
        Ok(())
    }

    pub fn call_far(&mut self, sel: u16, eip: u64, sz: u32) -> Res<()> {
        let old_cs = self.cpu.segs[CS].selector as u64;
        let ret = self.cpu.eip;
        if !self.cpu.protected_mode() || self.cpu.v86_mode() {
            self.push(old_cs, sz)?;
            self.push(ret, sz)?;
            self.load_cs_real(sel);
            self.cpu.eip = eip;
            return Ok(());
        }
        if let Some(gate) = self.call_gate(sel)? {
            return self.through_call_gate(sel, gate, true);
        }
        if let Some(tss) = self.task(sel)? {
            return self.task_switch(tss, TaskSwitch::Call, None);
        }
        let (mut d, addr) = self.code_target(sel)?;
        self.check_target(sel, &d, eip)?;
        let saved_sp = self.cpu.regs[4];
        if let Err(e) = self.push(old_cs, sz).and_then(|_| self.push(ret, sz)) {
            self.cpu.regs[4] = saved_sp;
            return Err(e);
        }
        let cpl = self.cpu.cpl();
        self.load_cs_checked(sel, &mut d, addr, cpl)?;
        self.cpu.eip = eip;
        Ok(())
    }

    pub fn load_cs_real(&mut self, sel: u16) {
        let s = &mut self.cpu.segs[CS];
        s.selector = sel;
        s.base = (sel as u64) << 4;
        if self.cpu.eflags & flags::VM != 0 {
            *s = Segment::real(sel);
            s.attr |= attr::CODE | 3 << 5;
        }
    }

    /// RETF with an optional extra stack release of `imm` bytes.
    pub fn ret_far(&mut self, sz: u32, imm: u32) -> Res<()> {
        let eip = self.peek(0, sz)?;
        let sel = self.peek(sz, sz)? as u16;
        if !self.cpu.protected_mode() || self.cpu.v86_mode() {
            if eip > self.cpu.segs[CS].limit as u64 {
                return gp(0);
            }
            self.set_sp(self.sp().wrapping_add((2 * sz + imm) as u64));
            self.load_cs_real(sel);
            self.cpu.eip = if sz == 2 { eip & 0xffff } else { eip };
            return Ok(());
        }
        let cpl = self.cpu.cpl();
        let rpl = (sel & 3) as u8;
        if sel & !3 == 0 || rpl < cpl {
            return gp(sel_error(sel));
        }
        let (mut d, addr) = self.descriptor(sel)?;
        if !d.is_code() || (d.conforming() && d.dpl() > rpl) || (!d.conforming() && d.dpl() != rpl) {
            return gp(sel_error(sel));
        }
        if !d.present() {
            return Err(Exception::with_error(vector::NP, sel_error(sel)).into());
        }
        self.check_target(sel, &d, eip)?;
        if rpl == cpl {
            self.set_sp(self.sp().wrapping_add((2 * sz + imm) as u64));
            self.load_cs_checked(sel, &mut d, addr, cpl)?;
            self.cpu.eip = eip;
            return Ok(());
        }
        let esp = self.peek(2 * sz + imm, sz)?;
        let ss = self.peek(3 * sz + imm, sz)? as u16;
        self.load_outer(sel, &mut d, addr, ss, rpl)?;
        self.cpu.eip = eip;
        self.set_sp(esp.wrapping_add(imm as u64));
        self.invalidate_data_segs(rpl);
        Ok(())
    }

    /// Loads CS and SS for a return, neither if one faults.
    fn load_outer(&mut self, sel: u16, d: &mut Descriptor, addr: u64, ss: u16, cpl: u8) -> Res<()> {
        let old = self.cpu.segs[CS];
        self.load_cs_checked(sel, d, addr, cpl)?;
        let null = ss & !3 == 0 && self.cpu.code64() && cpl != 3 && (ss & 3) as u8 == cpl;
        if null {
            self.cpu.segs[SS] = null_ss(ss, cpl);
            return Ok(());
        }
        self.load_ss_for_cpl(ss, cpl).inspect_err(|_| self.cpu.segs[CS] = old)
    }

    fn load_ss_for_cpl(&mut self, sel: u16, cpl: u8) -> Res<()> {
        if sel & !3 == 0 {
            return gp(0);
        }
        let (mut d, addr) = self.descriptor(sel)?;
        if (sel & 3) as u8 != cpl || d.dpl() != cpl || !d.writable_data() {
            return gp(sel_error(sel));
        }
        if !d.present() {
            return Err(Exception::with_error(vector::SS, sel_error(sel)).into());
        }
        self.set_accessed(&mut d, addr)?;
        self.cpu.segs[SS] = d.segment(sel);
        Ok(())
    }

    fn invalidate_data_segs(&mut self, cpl: u8) {
        for seg in [ES, DS, FS, GS] {
            let s = self.cpu.segs[seg];
            let data_or_nonconforming = s.attr & attr::CODE == 0 || s.attr & attr::DC == 0;
            if data_or_nonconforming && s.dpl() < cpl {
                self.load_null(seg, 0);
            }
        }
    }

    pub fn iret(&mut self, sz: u32) -> Res<()> {
        if !self.cpu.protected_mode() {
            let eip = self.peek(0, sz)?;
            let cs = self.peek(sz, sz)? as u16;
            let fl = self.peek(2 * sz, sz)? as u32;
            if eip > self.cpu.segs[CS].limit as u64 {
                return gp(0);
            }
            self.set_sp(self.sp().wrapping_add(3 * sz as u64));
            self.load_cs_real(cs);
            self.cpu.eip = eip;
            let writable = if sz == 2 { flags::WRITABLE & 0xffff } else { flags::WRITABLE & !(flags::VM | flags::VIP | flags::VIF) };
            self.cpu.eflags = (self.cpu.eflags & !writable) | (fl & writable) | flags::FIXED1;
            return Ok(());
        }
        if self.cpu.v86_mode() {
            if self.cpu.iopl() < 3 {
                return gp(0);
            }
            let eip = self.peek(0, sz)?;
            let cs = self.peek(sz, sz)? as u16;
            let fl = self.peek(2 * sz, sz)? as u32;
            self.set_sp(self.sp().wrapping_add(3 * sz as u64));
            self.load_cs_real(cs);
            self.cpu.eip = eip;
            let writable = if sz == 2 { 0xffff } else { 0xffff_ffff } & flags::WRITABLE & !(flags::IOPL | flags::VM | flags::VIP | flags::VIF);
            self.cpu.eflags = (self.cpu.eflags & !writable) | (fl & writable) | flags::FIXED1;
            return Ok(());
        }
        let long_mode = self.cpu.long_mode;
        if self.cpu.flag(flags::NT) && long_mode {
            return gp(0);
        }
        if self.cpu.flag(flags::NT) {
            let back = self.read_sys(self.cpu.tr.base, 2)? as u16;
            return self.task_switch(back, TaskSwitch::Iret, None);
        }
        let eip = self.peek(0, sz)?;
        let sel = self.peek(sz, sz)? as u16;
        let fl = self.peek(2 * sz, sz)? as u32;
        let cpl = self.cpu.cpl();
        if sz == 4 && fl & flags::VM != 0 && cpl == 0 && !long_mode {
            return self.iret_to_v86(eip, sel, fl);
        }
        let rpl = (sel & 3) as u8;
        if sel & !3 == 0 || rpl < cpl {
            return gp(sel_error(sel));
        }
        let (mut d, addr) = self.descriptor(sel)?;
        if !d.is_code() || (d.conforming() && d.dpl() > rpl) || (!d.conforming() && d.dpl() != rpl) {
            return gp(sel_error(sel));
        }
        if !d.present() {
            return Err(Exception::with_error(vector::NP, sel_error(sel)).into());
        }
        self.check_target(sel, &d, eip)?;
        // 64-bit code always pops the stack pointer.
        if rpl == cpl && !self.cpu.code64() {
            self.set_sp(self.sp().wrapping_add(3 * sz as u64));
            self.load_cs_checked(sel, &mut d, addr, rpl)?;
        } else {
            let esp = self.peek(3 * sz, sz)?;
            let ss = self.peek(4 * sz, sz)? as u16;
            self.load_outer(sel, &mut d, addr, ss, rpl)?;
            self.set_sp(esp);
            if rpl != cpl {
                self.invalidate_data_segs(rpl);
            }
        }
        self.cpu.eip = eip;
        self.write_eflags(fl, sz, cpl);
        if long_mode && cpl == 0 && sz != 2 {
            const VIRTUAL: u32 = flags::VIF | flags::VIP;
            self.cpu.eflags = self.cpu.eflags & !VIRTUAL | fl & VIRTUAL;
        }
        Ok(())
    }

    fn iret_to_v86(&mut self, eip: u64, cs: u16, fl: u32) -> Res<()> {
        let esp = self.peek(12, 4)?;
        let ss = self.peek(16, 4)? as u16;
        let es = self.peek(20, 4)? as u16;
        let ds = self.peek(24, 4)? as u16;
        let fs = self.peek(28, 4)? as u16;
        let gs = self.peek(32, 4)? as u16;
        self.cpu.eflags = (fl & flags::WRITABLE) | flags::FIXED1;
        for (seg, sel) in [(CS, cs), (SS, ss), (ES, es), (DS, ds), (FS, fs), (GS, gs)] {
            let mut s = Segment::real(sel);
            s.attr |= 3 << 5;
            if seg == CS {
                s.attr |= attr::CODE;
            }
            self.cpu.segs[seg] = s;
        }
        self.cpu.regs[4] = esp;
        self.cpu.eip = eip & 0xffff;
        Ok(())
    }

    /// POPF/IRET flag update rules for protected mode.
    pub fn write_eflags(&mut self, v: u32, sz: u32, cpl: u8) {
        let mut writable = flags::WRITABLE & !(flags::VM | flags::VIP | flags::VIF);
        if cpl > 0 {
            writable &= !flags::IOPL;
        }
        if cpl > self.cpu.iopl() {
            writable &= !flags::IF;
        }
        if sz == 2 {
            writable &= 0xffff;
        }
        self.cpu.eflags = (self.cpu.eflags & !writable) | (v & writable) | flags::FIXED1;
    }

    /// Delivers an exception or interrupt through the IVT or IDT.
    pub(super) fn raise(&mut self, e: Exception, source: Source) -> Res<()> {
        self.trace_raise(e, source);
        let ret_eip = if source == Source::Fault { self.start_eip } else { self.cpu.eip };
        let vec = e.vector as u32;
        if !self.cpu.protected_mode() {
            if vec * 4 + 3 > self.cpu.idtr.limit as u32 {
                return gp(0);
            }
            let entry = self.read_sys32(self.cpu.idtr.base.wrapping_add(vec as u64 * 4))?;
            let fl = self.cpu.eflags as u64;
            self.push(fl, 2)?;
            self.push(self.cpu.segs[CS].selector as u64, 2)?;
            self.push(ret_eip, 2)?;
            self.cpu.eflags &= !(flags::IF | flags::TF | flags::AC);
            self.load_cs_real((entry >> 16) as u16);
            self.cpu.eip = (entry & 0xffff) as u64;
            return Ok(());
        }
        if self.cpu.long_mode {
            return self.raise_long(e, source, ret_eip);
        }

        let ext = (source != Source::Software) as u32;
        let idt_err = vec << 3 | 2 | ext;
        if vec * 8 + 7 > self.cpu.idtr.limit as u32 {
            return gp(idt_err);
        }
        let gate = self.read_descriptor(self.cpu.idtr.base.wrapping_add(vec as u64 * 8))?;
        let cpl = self.cpu.cpl();
        if source == Source::Software && self.cpu.v86_mode() && self.cpu.iopl() < 3 {
            return gp(0);
        }
        if source == Source::Software && gate.dpl() < cpl {
            return gp(idt_err);
        }
        if !gate.present() {
            return Err(Exception::with_error(vector::NP, idt_err).into());
        }
        let (gate32, trap) = match gate.typ() {
            5 => return self.task_switch(gate.gate_selector(), TaskSwitch::Gate(ret_eip), e.error),
            6 => (false, false),
            7 => (false, true),
            14 => (true, false),
            15 => (true, true),
            _ => return gp(idt_err),
        };
        let sel = gate.gate_selector();
        if sel & !3 == 0 {
            return gp(ext);
        }
        let (mut d, addr) = self.descriptor(sel)?;
        if !d.is_code() || d.dpl() > cpl {
            return gp(sel_error(sel) | ext);
        }
        if !d.present() {
            return Err(Exception::with_error(vector::NP, sel_error(sel) | ext).into());
        }
        let sz = if gate32 { 4 } else { 2 };
        let offset = if gate32 { gate.gate_offset() } else { gate.gate_offset() & 0xffff };
        let old_flags = self.cpu.eflags as u64;
        let old_cs = self.cpu.segs[CS].selector as u64;
        let from_v86 = self.cpu.v86_mode();

        if !d.conforming() && d.dpl() < cpl {
            let new_cpl = d.dpl();
            if from_v86 && new_cpl != 0 {
                return gp(sel_error(sel));
            }
            let (new_ss, new_esp) = self.tss_stack(new_cpl)?;
            let old_ss = self.cpu.segs[SS].selector as u64;
            let old_esp = self.cpu.regs[4];
            let saved = (self.cpu.segs, self.cpu.regs[4], self.cpu.eflags);
            let result = (|| -> Res<()> {
                self.cpu.eflags &= !flags::VM;
                self.load_cs_checked(sel, &mut d, addr, new_cpl)?;
                self.load_ss_for_cpl(new_ss, new_cpl)?;
                self.cpu.regs[4] = new_esp;
                if from_v86 {
                    for seg in [GS, FS, DS, ES] {
                        let s = saved.0[seg].selector as u64;
                        self.push(s, sz)?;
                    }
                }
                self.push(old_ss, sz)?;
                self.push(old_esp, sz)?;
                self.push(old_flags, sz)?;
                self.push(old_cs, sz)?;
                self.push(ret_eip, sz)?;
                if let Some(code) = e.error {
                    self.push(code as u64, sz)?;
                }
                Ok(())
            })();
            if let Err(err) = result {
                self.cpu.segs = saved.0;
                self.cpu.regs[4] = saved.1;
                self.cpu.eflags = saved.2;
                return Err(err);
            }
            if from_v86 {
                for seg in [ES, DS, FS, GS] {
                    self.cpu.segs[seg] = Segment::default();
                }
            }
        } else {
            if from_v86 {
                return gp(sel_error(sel));
            }
            let saved_sp = self.cpu.regs[4];
            let result = (|| -> Res<()> {
                self.push(old_flags, sz)?;
                self.push(old_cs, sz)?;
                self.push(ret_eip, sz)?;
                if let Some(code) = e.error {
                    self.push(code as u64, sz)?;
                }
                Ok(())
            })();
            if let Err(err) = result {
                self.cpu.regs[4] = saved_sp;
                return Err(err);
            }
            self.load_cs_checked(sel, &mut d, addr, cpl)?;
        }
        if offset > self.cpu.segs[CS].limit {
            return gp(0);
        }
        self.cpu.eip = offset as u64;
        self.cpu.eflags &= !(flags::TF | flags::NT | flags::VM | flags::RF);
        if !trap {
            self.cpu.eflags &= !flags::IF;
        }
        Ok(())
    }

    /// Delivers through a 16-byte gate, which only 64-bit code can handle.
    fn raise_long(&mut self, e: Exception, source: Source, ret: u64) -> Res<()> {
        let vec = e.vector as u32;
        let ext = (source != Source::Software) as u32;
        let idt_err = vec << 3 | 2 | ext;
        if vec * 16 + 15 > self.cpu.idtr.limit as u32 {
            return gp(idt_err);
        }
        let at = self.cpu.idtr.base.wrapping_add(vec as u64 * 16);
        let gate = self.read_descriptor(at)?;
        let upper = self.read_descriptor(at.wrapping_add(8))?;
        let cpl = self.cpu.cpl();
        if !gate.system() || !matches!(gate.typ(), 14 | 15) || upper.hi & 0x1f00 != 0 || source == Source::Software && gate.dpl() < cpl {
            return gp(idt_err);
        }
        if !gate.present() {
            return Err(Exception::with_error(vector::NP, idt_err).into());
        }
        let sel = gate.gate_selector();
        if sel & !3 == 0 {
            return gp(ext);
        }
        let (mut d, addr) = self.descriptor(sel)?;
        if !d.long() || d.big() || d.dpl() > cpl {
            return gp(sel_error(sel) | ext);
        }
        if !d.present() {
            return Err(Exception::with_error(vector::NP, sel_error(sel) | ext).into());
        }
        let offset = (upper.lo as u64) << 32 | gate.gate_offset() as u64;
        if !canonical(offset) {
            return gp(ext);
        }
        let new_cpl = if d.conforming() { cpl } else { d.dpl() };
        const IST: u32 = 0x1c;
        const RSP: u32 = 4;
        let rsp = match gate.hi & 7 {
            0 if new_cpl == cpl => self.cpu.regs[4],
            0 => self.long_stack(RSP + 8 * new_cpl as u32)?,
            n => self.long_stack(IST + 8 * n)?,
        };
        let [cs, ss] = [CS, SS].map(|s| self.cpu.segs[s].selector as u64);
        let resume = if source == Source::Fault { flags::RF } else { 0 };
        let frame = [e.error.unwrap_or(0) as u64, ret, cs, (self.cpu.eflags | resume) as u64, self.cpu.regs[4], ss];
        self.set_accessed(&mut d, addr)?;
        self.push_frame(rsp & !0xf, new_cpl, &frame[e.error.is_none() as usize..])?;
        self.load_cs_checked(sel, &mut d, addr, new_cpl)?;
        if new_cpl != cpl {
            self.cpu.segs[SS] = null_ss(new_cpl as u16, new_cpl);
        }
        self.cpu.eip = offset;
        self.cpu.eflags &= !(flags::TF | flags::NT | flags::RF);
        if gate.typ() == 14 {
            self.cpu.eflags &= !flags::IF;
        }
        Ok(())
    }

    /// Switches to the task whose 32-bit TSS `sel` names (Intel SDM vol. 3A, 7.3), pushing `error` on the new stack.
    fn task_switch(&mut self, sel: u16, how: TaskSwitch, error: Option<u32>) -> Res<()> {
        if sel & 4 != 0 {
            return ts(sel);
        }
        let (mut d, addr) = self.descriptor(sel)?;
        let want = if how == TaskSwitch::Iret { 11 } else { 9 };
        if !d.system() {
            return gp(sel_error(sel));
        }
        if d.typ() & !2 == 1 {
            return Err(Trap::Unimplemented("16-bit task switch".into()));
        }
        if d.typ() != want {
            return if how == TaskSwitch::Iret { ts(sel) } else { gp(sel_error(sel)) };
        }
        if !d.present() {
            return Err(Exception::with_error(vector::NP, sel_error(sel)).into());
        }
        if d.limit() < 0x67 {
            return ts(sel);
        }

        let new = d.base() as u64;
        let mut regs = [0u32; 8];
        for (i, r) in regs.iter_mut().enumerate() {
            *r = self.read_sys32(new.wrapping_add(0x28 + 4 * i as u64))?;
        }
        let new_cr3 = self.read_sys(new.wrapping_add(0x1c), 4)?;
        let new_eip = self.read_sys(new.wrapping_add(0x20), 4)?;
        let mut new_flags = self.read_sys32(new.wrapping_add(0x24))?;
        let mut sels = [0u16; 6];
        for (i, s) in sels.iter_mut().enumerate() {
            *s = self.read_sys(new.wrapping_add(0x48 + 4 * i as u64), 2)? as u16;
        }
        let new_ldt = self.read_sys(new.wrapping_add(0x60), 2)? as u16;

        let old = self.cpu.tr;
        let eip = match how {
            TaskSwitch::Gate(eip) => eip,
            _ => self.cpu.eip,
        };
        let mut old_flags = self.cpu.eflags;
        if how == TaskSwitch::Iret {
            old_flags &= !flags::NT;
        }
        self.write_sys(old.base.wrapping_add(0x20), 4, eip)?;
        self.write_sys(old.base.wrapping_add(0x24), 4, old_flags as u64)?;
        for i in 0..8 {
            self.write_sys(old.base.wrapping_add(0x28 + 4 * i as u64), 4, self.cpu.regs[i])?;
        }
        for i in 0..6 {
            self.write_sys(old.base.wrapping_add(0x48 + 4 * i as u64), 2, self.cpu.segs[i].selector as u64)?;
        }

        if matches!(how, TaskSwitch::Iret | TaskSwitch::Jump) {
            let (mut od, oaddr) = self.descriptor(old.selector)?;
            od.hi &= !(2 << 8);
            self.write_sys(oaddr.wrapping_add(4), 4, od.hi as u64)?;
        } else {
            self.write_sys(new, 2, old.selector as u64)?;
            new_flags |= flags::NT;
        }
        if how != TaskSwitch::Iret {
            d.hi |= 2 << 8;
            self.write_sys(addr.wrapping_add(4), 4, d.hi as u64)?;
        }
        self.cpu.tr = d.segment(sel);
        self.cpu.cr0 |= cr0::TS;

        if self.cpu.cr0 & cr0::PG != 0 && new_cr3 != self.cpu.cr3 {
            self.cpu.cr3 = new_cr3;
            if self.cpu.cr4 & cr4::PGE != 0 {
                self.cpu.tlb.flush_nonglobal();
            } else {
                self.cpu.tlb.flush();
            }
        }
        self.cpu.set_regs32(regs);
        self.cpu.eip = new_eip;
        self.cpu.eflags = new_flags | flags::FIXED1;
        if new_flags & flags::VM != 0 {
            for (i, &s) in sels.iter().enumerate() {
                let mut seg = Segment::real(s);
                seg.attr |= 3 << 5;
                if i == CS {
                    seg.attr |= attr::CODE;
                }
                self.cpu.segs[i] = seg;
            }
            return Ok(());
        }

        // Errors while loading the new task's segments surface as #TS in its context.
        if new_ldt & 4 != 0 {
            return ts(new_ldt);
        }
        self.lldt(new_ldt).or_else(|_| ts(new_ldt))?;
        let cpl = (sels[CS] & 3) as u8;
        let (cs_d, _) = self.descriptor(sels[CS]).or_else(|_| ts(sels[CS]))?;
        if sels[CS] & !3 == 0 || !cs_d.is_code() {
            return ts(sels[CS]);
        }
        if !cs_d.present() {
            return Err(Exception::with_error(vector::NP, sel_error(sels[CS])).into());
        }
        self.cpu.segs[CS] = cs_d.segment(sels[CS]);
        let (ss_d, _) = self.descriptor(sels[SS]).or_else(|_| ts(sels[SS]))?;
        if sels[SS] & !3 == 0 || (sels[SS] & 3) as u8 != cpl || ss_d.dpl() != cpl || !ss_d.writable_data() {
            return ts(sels[SS]);
        }
        if !ss_d.present() {
            return Err(Exception::with_error(vector::SS, sel_error(sels[SS])).into());
        }
        self.cpu.segs[SS] = ss_d.segment(sels[SS]);
        for seg in [DS, ES, FS, GS] {
            let s = sels[seg];
            if s & !3 == 0 {
                self.cpu.segs[seg] = Segment { selector: s, ..Default::default() };
                continue;
            }
            let (sd, _) = self.descriptor(s).or_else(|_| ts(s))?;
            if !sd.readable() {
                return ts(s);
            }
            if !sd.present() {
                return Err(Exception::with_error(vector::NP, sel_error(s)).into());
            }
            self.cpu.segs[seg] = sd.segment(s);
        }
        if let Some(code) = error {
            self.push(code as u64, 4)?;
        }
        Ok(())
    }

    fn tss_stack(&mut self, cpl: u8) -> Res<(u16, u64)> {
        let tr = self.cpu.tr;
        match tr.attr & 0xf {
            9 | 11 => {
                let off = 4 + cpl as u32 * 8;
                if off + 5 > tr.limit {
                    return Err(Exception::with_error(vector::TS, sel_error(tr.selector)).into());
                }
                let esp = self.read_sys(tr.base.wrapping_add(off as u64), 4)?;
                let ss = self.read_sys(tr.base.wrapping_add(off as u64 + 4), 2)? as u16;
                Ok((ss, esp))
            }
            _ => {
                let off = 2 + cpl as u32 * 4;
                if off + 3 > tr.limit {
                    return Err(Exception::with_error(vector::TS, sel_error(tr.selector)).into());
                }
                let sp = self.read_sys(tr.base.wrapping_add(off as u64), 2)?;
                let ss = self.read_sys(tr.base.wrapping_add(off as u64 + 2), 2)? as u16;
                Ok((ss, sp))
            }
        }
    }

    pub fn lldt(&mut self, sel: u16) -> Res<()> {
        if sel & !3 == 0 {
            self.cpu.ldtr = Segment { selector: sel, ..Default::default() };
            return Ok(());
        }
        if sel & 4 != 0 {
            return gp(sel_error(sel));
        }
        let (d, addr) = self.descriptor(sel)?;
        if !d.system() || d.typ() != 2 {
            return gp(sel_error(sel));
        }
        if !d.present() {
            return Err(Exception::with_error(vector::NP, sel_error(sel)).into());
        }
        let upper = if self.cpu.long_mode { self.upper_half(sel, addr)? } else { 0 };
        self.cpu.ldtr = d.segment(sel);
        self.cpu.ldtr.base |= upper;
        Ok(())
    }

    pub fn ltr(&mut self, sel: u16) -> Res<()> {
        if sel & !3 == 0 || sel & 4 != 0 {
            return gp(sel_error(sel));
        }
        let (mut d, addr) = self.descriptor(sel)?;
        if !d.system() || !matches!(d.typ(), 1 | 9) || self.cpu.long_mode && d.typ() == 1 {
            return gp(sel_error(sel));
        }
        if !d.present() {
            return Err(Exception::with_error(vector::NP, sel_error(sel)).into());
        }
        let upper = if self.cpu.long_mode { self.upper_half(sel, addr)? } else { 0 };
        d.hi |= 2 << 8;
        self.write_sys(addr.wrapping_add(4), 4, d.hi as u64)?;
        self.cpu.tr = d.segment(sel);
        self.cpu.tr.base |= upper;
        Ok(())
    }

    /// SYSENTER (Intel SDM vol. 2B). AMD's CPUs have neither it nor SYSEXIT in long mode.
    pub fn sysenter(&mut self) -> Res<()> {
        if self.cpu.long_mode {
            return ud();
        }
        let cs = self.cpu.sysenter_cs as u16;
        if !self.cpu.protected_mode() || cs & !3 == 0 {
            return gp(0);
        }
        self.cpu.eflags &= !(flags::VM | flags::IF | flags::RF);
        self.load_flat_cs_ss(cs & !3, 0);
        self.cpu.regs[4] = self.cpu.sysenter_esp as u64;
        self.cpu.eip = self.cpu.sysenter_eip as u64;
        Ok(())
    }

    pub fn sysexit(&mut self) -> Res<()> {
        if self.cpu.long_mode {
            return ud();
        }
        let cs = self.cpu.sysenter_cs as u16;
        if !self.cpu.protected_mode() || cs & !3 == 0 || self.cpu.cpl() != 0 {
            return gp(0);
        }
        self.load_flat_cs_ss(cs + 16, 3);
        self.cpu.regs[4] = self.cpu.regs[1] & 0xffff_ffff;
        self.cpu.eip = self.cpu.regs[2] & 0xffff_ffff;
        Ok(())
    }

    /// Flat 32-bit code at `cs` and stack at the descriptor after it, whatever the GDT says.
    fn load_flat_cs_ss(&mut self, cs: u16, rpl: u16) {
        let flat = |selector, kind| Segment {
            selector: selector | rpl,
            attr: attr::P | attr::S | attr::RW | attr::ACCESSED | attr::DB | attr::G | kind | rpl << 5,
            base: 0,
            limit: 0xffff_ffff,
        };
        self.cpu.segs[CS] = flat(cs, attr::CODE);
        self.cpu.segs[SS] = flat(cs + 8, 0);
    }

    fn system_call_msr(&self, msr: u32) -> u64 {
        self.cpu.msrs.read(self.cpu.model, msr).unwrap_or(0)
    }

    fn star(&self) -> Res<u64> {
        if self.efer() & msr::SCE == 0 { ud() } else { Ok(self.system_call_msr(msr::STAR)) }
    }

    pub fn syscall(&mut self) -> Res<()> {
        let star = self.star()?;
        if !self.cpu.protected_mode() {
            return ud();
        }
        let cs = (star >> 32) as u16 & !3;
        self.cpu.regs[1] = self.cpu.eip;
        if self.cpu.long_mode {
            let target = if self.cpu.code64() { msr::LSTAR } else { msr::CSTAR };
            self.cpu.regs[11] = (self.cpu.eflags & !flags::RF) as u64;
            self.cpu.eflags &= !(self.system_call_msr(msr::SFMASK) as u32 | flags::RF) | flags::FIXED1;
            self.load_flat_cs_ss(cs, 0);
            self.set_code64();
            self.cpu.eip = self.system_call_msr(target);
            return Ok(());
        }
        self.cpu.eflags &= !(flags::VM | flags::IF | flags::RF);
        self.load_flat_cs_ss(cs, 0);
        self.cpu.eip = star & 0xffff_ffff;
        Ok(())
    }

    /// SS gets flat attributes, too, though the K8 leaves them as they were.
    pub fn sysret(&mut self) -> Res<()> {
        let star = self.star()?;
        if !self.cpu.protected_mode() || self.cpu.cpl() != 0 {
            return gp(0);
        }
        if self.cpu.code64() {
            let writable = flags::WRITABLE & !(flags::RF | flags::VM);
            self.cpu.eflags = self.cpu.regs[11] as u32 & writable | flags::FIXED1;
        } else {
            self.cpu.eflags |= flags::IF;
        }
        let to_code64 = self.insn.op64;
        self.load_flat_cs_ss((star >> 48) as u16 & !3, 3);
        if to_code64 {
            self.cpu.segs[CS].selector += 16;
            self.set_code64();
            self.cpu.eip = self.cpu.regs[1];
        } else {
            self.cpu.eip = self.cpu.regs[1] & 0xffff_ffff;
        }
        Ok(())
    }

    fn set_code64(&mut self) {
        let cs = &mut self.cpu.segs[CS].attr;
        *cs = *cs & !attr::DB | attr::L;
    }
}
