use super::mem::{Access, Loc, canonical, mask, sext, sign};
use super::string::StrOp;
use super::{Ctx, Exception, Leave, Res, SHORT_REP, Source, Trap, alu, gp, ud, vector};
use crate::bus::Bus;
use crate::cpu::{CS, DS, EAX, EBP, EBX, ECX, EDX, ES, FS, GS, Monitor, SS, attr, cr0, cr4, flags};
use crate::cpuid::Model;
use crate::msr;
use crate::decode::{CodeSize, DecodeError, Insn, MAX_LEN, Rep, decode_as, decode_window};
use crate::isa::Isa;

/// IA32_DEBUGCTL bits a family 15 CPU has: LBR, BTF, TR, BTS, BTINT, BTS_OFF_OS, BTS_OFF_USR.
const DEBUGCTL_BITS: u32 = 0x7f;

fn lockable(op: u16, reg: usize) -> bool {
    match op {
        0x00..=0x37 => op & 7 < 2,
        0x80..=0x83 => reg != 7,
        0x86 | 0x87 => true,
        0xf6 | 0xf7 => reg == 2 || reg == 3,
        0xfe | 0xff => reg < 2,
        0x1ab | 0x1b3 | 0x1bb | 0x1b0 | 0x1b1 | 0x1c0 | 0x1c1 => true,
        0x1ba => reg >= 5,
        0x1c7 => reg == 1,
        _ => false,
    }
}

/// Quotient and remainder, or None if the quotient takes more than 64 bits.
fn divide_128(n: u128, divisor: u64, signed: bool) -> Option<(u64, u64)> {
    if signed {
        let (n, d) = (n as i128, divisor as i64 as i128);
        let q = i64::try_from(n.checked_div(d)?).ok()?;
        Some((q as u64, (n % d) as u64))
    } else {
        Some((u64::try_from(n / divisor as u128).ok()?, (n % divisor as u128) as u64))
    }
}

/// Whether a LOCK prefix on `insn` raises #UD.
pub fn bad_lock(insn: &Insn) -> bool {
    insn.lock && !(lockable(insn.op, insn.ext()) && insn.mem.is_some())
}

impl<B: Bus> Ctx<'_, B> {
    pub fn set_arith(&mut self, f: u32) {
        self.cpu.eflags = (self.cpu.eflags & !flags::ARITH) | (f & flags::ARITH);
    }

    pub(super) fn opsz(&self) -> u32 {
        if self.insn.op64 {
            8
        } else if self.insn.op32 {
            4
        } else {
            2
        }
    }

    /// Byte size for even opcodes, operand size for odd ones.
    fn bsz(&self) -> u32 {
        if self.insn.op & 1 == 0 { 1 } else { self.opsz() }
    }

    /// Operand size of the stack and of near branches, which 64-bit code has no 32-bit form of.
    fn near_sz(&self) -> u32 {
        if self.insn.code64 && self.insn.op32 { 8 } else { self.opsz() }
    }

    /// Operand size of port accesses, which have no 64-bit form.
    fn port_sz(&self) -> u32 {
        self.bsz().min(4)
    }

    /// Operand size of far pointers, which have no 64-bit offset on AMD's CPUs.
    fn far_sz(&self) -> u32 {
        self.opsz().min(4)
    }

    fn imm(&self) -> u64 {
        self.insn.imm as i32 as u64
    }

    fn imm8(&self) -> u64 {
        self.insn.imm as i8 as u64
    }

    /// The immediate that is as wide as the operand or address.
    fn full_imm(&self) -> u64 {
        self.insn.imm as u64 | (self.insn.imm2 as u64) << 32
    }

    /// Checks a branch target and cuts it to the operand size.
    fn near_target(&self, target: u64) -> Res<u64> {
        let target = target & mask(self.near_sz());
        let ok = if self.insn.code64 { canonical(target) } else { target <= self.cpu.segs[CS].limit as u64 };
        if ok { Ok(target) } else { gp(0) }
    }

    pub(super) fn cond(&self, cc: u16) -> bool {
        let f = |m| self.cpu.flag(m);
        let r = match cc >> 1 {
            0 => f(flags::OF),
            1 => f(flags::CF),
            2 => f(flags::ZF),
            3 => f(flags::CF) || f(flags::ZF),
            4 => f(flags::SF),
            5 => f(flags::PF),
            6 => f(flags::SF) != f(flags::OF),
            _ => f(flags::ZF) || f(flags::SF) != f(flags::OF),
        };
        r ^ (cc & 1 != 0)
    }

    fn jump_to(&mut self, target: u64) -> Res<()> {
        self.cpu.eip = self.near_target(target)?;
        Ok(())
    }

    fn jump_rel(&mut self, rel: u64) -> Res<()> {
        self.jump_to(self.cpu.eip.wrapping_add(rel))
    }

    fn call_near(&mut self, target: u64) -> Res<()> {
        let target = self.near_target(target)?;
        self.push(self.cpu.eip, self.near_sz())?;
        self.cpu.eip = target;
        Ok(())
    }

    /// Offset of a later part of a multi-part memory operand; wraps at the
    /// address size.
    pub(super) fn off_add(&self, off: u64, n: u32) -> u64 {
        off.wrapping_add(n as u64) & self.addr_mask()
    }

    /// The address `n` bytes into an operand at `off`, which runs past the end
    /// of a 16-bit address range instead of wrapping.
    pub(super) fn wide_add(&self, off: u64, n: u32) -> u64 {
        let v = off.wrapping_add(n as u64);
        if self.cpu.code64() { v } else { v & 0xffff_ffff }
    }

    pub(super) fn require_mem(&self) -> Res<(usize, u64)> {
        match self.rm_loc() {
            Loc::Mem(seg, off) => Ok((seg, off)),
            Loc::Reg(_) => ud(),
        }
    }

    // Windows 95's IOS divides 10^10 by the milliseconds a million `LOOP $`
    // passes take; at JIT speed that overflows, so each pass costs real time.
    fn delay_loop(&mut self) {
        const SLICE: u64 = 4096;
        const NS_PER_PASS: u64 = 10;
        let left = self.count_reg().wrapping_sub(1) & self.addr_mask();
        let slice = if self.cpu.flag(flags::TF) { 1 } else { SLICE };
        let passes = left.min(slice - 1) + 1;
        self.set_index(ECX, left - (passes - 1));
        if left >= slice {
            // Behind any prefixes
            self.cpu.eip = self.start_eip.wrapping_add(self.insn.len as u64 - 2);
        }
        let until = std::time::Instant::now() + std::time::Duration::from_nanos(passes * NS_PER_PASS);
        while std::time::Instant::now() < until {
            std::hint::spin_loop();
        }
        self.bus.time_passed();
    }

    fn count_reg(&self) -> u64 {
        self.cpu.regs[ECX] & self.addr_mask()
    }

    pub(super) fn pm(&self) -> bool {
        self.cpu.protected_mode() && !self.cpu.v86_mode()
    }

    fn require_cpl0(&self) -> Res<()> {
        if self.cpu.protected_mode() && self.cpu.cpl() != 0 { gp(0) } else { Ok(()) }
    }

    /// Raises #UD, as a real CPU does for opcodes it doesn't define (CPU-Z
    /// probes VIA's 0F 3F this way), and logs each opcode the first time.
    fn undefined_opcode<T>(&self) -> Res<T> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEEN: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
        let op = self.insn.op as usize & 0x1ff;
        if SEEN[op / 64].fetch_or(1 << (op % 64), Ordering::Relaxed) & 1 << (op % 64) == 0 {
            let Err(Trap::Unimplemented(what)) = self.unimplemented::<()>() else { unreachable!() };
            eprintln!("#UD for undefined {what} at {:#x}", self.cpu.eip);
        }
        ud()
    }

    pub(super) fn unimplemented<T>(&self) -> Res<T> {
        let i = &self.insn;
        let what = if i.has_modrm { format!("opcode {:#05x} /{} (modrm {:#04x})", i.op, i.ext(), i.modrm) } else { format!("opcode {:#05x}", i.op) };
        Err(Trap::Unimplemented(what))
    }

    fn software_int(&mut self, vec: u8) -> Res<()> {
        self.raise(Exception::new(vec), Source::Software)
    }

    fn decode_slow(&mut self, eip: u64, size: CodeSize) -> Result<Insn, DecodeError<Trap>> {
        let this = &mut *self;
        decode_as(size, |i| this.fetch8(this.eip_add(eip, i)))
    }

    fn eip_add(&self, eip: u64, n: u32) -> u64 {
        let v = eip.wrapping_add(n as u64);
        if self.cpu.code64() { v } else { v & 0xffff_ffff }
    }

    fn code_window(&mut self, eip: u64) -> Option<(u32, u32)> {
        let limit = if self.cpu.code64() { u64::MAX } else { self.cpu.segs[CS].limit as u64 };
        let in_limit = limit.checked_sub(eip)?;
        let lin = self.seg_check(CS, eip, 1, Access::Fetch).ok()?;
        let in_page = 0xfff - (lin & 0xfff);
        let avail = in_limit.min(in_page).saturating_add(1).min(MAX_LEN as u64);
        let phys = self.translate(lin, Access::Fetch, self.cpu.cpl() == 3).ok()?;
        Some((phys, avail as u32))
    }

    pub(super) fn exec(&mut self) -> Res<()> {
        let eip = self.cpu.eip;
        let size = if self.cpu.code64() {
            CodeSize::Bits64
        } else if self.cpu.segs[CS].big() {
            CodeSize::Bits32
        } else {
            CodeSize::Bits16
        };
        let insn = match self.code_window(eip) {
            Some((phys, avail)) => {
                let bus = &mut *self.bus;
                let window = if avail as usize == MAX_LEN { bus.code_bytes(phys) } else { None };
                let fast = match window {
                    Some(w) => decode_window(size, w).ok_or(DecodeError::TooLong),
                    None => decode_as(size, |i| if i < avail { Ok(bus.read8(phys + i)) } else { Err(()) }),
                };
                match fast {
                    Ok(i) => Ok(i),
                    Err(DecodeError::TooLong) => Err(DecodeError::TooLong),
                    Err(DecodeError::Fetch(())) => self.decode_slow(eip, size),
                }
            }
            None => self.decode_slow(eip, size),
        };
        let insn = match insn {
            Ok(i) => i,
            Err(DecodeError::TooLong) => return gp(0),
            Err(DecodeError::Fetch(t)) => return Err(t),
        };
        self.insn = insn;
        self.cpu.eip = self.eip_add(eip, insn.len as u32);
        if bad_lock(&insn) {
            return ud();
        }
        if self.leave.is_some_and(|l| self.leaves(l)) {
            return Err(Trap::Left);
        }
        if insn.lock || matches!(insn.op, 0x86 | 0x87) && insn.mem.is_some() {
            self.bus.lock();
        }
        if insn.op >= 0x100 && !self.cpu.model.isa().runs(crate::isa::needs(&insn)) {
            return ud();
        }
        match insn.op >> 8 {
            0 => self.exec_1(),
            1 => self.exec_0f(),
            _ => self.ssse3(),
        }
    }

    fn leaves(&self, what: Leave) -> bool {
        let i = &self.insn;
        let locked = i.lock || matches!(i.op, 0x86 | 0x87) && i.mem.is_some();
        let string = i.rep != Rep::None && matches!(i.op, 0x6c..=0x6f | 0xa4..=0xa7 | 0xaa..=0xaf);
        string && self.index(ECX) > SHORT_REP || locked && what == Leave::Locked
    }

    fn exec_1(&mut self) -> Res<()> {
        let insn = self.insn;
        let op = insn.op;
        match op {
            0x00..=0x3f if op & 7 < 6 => {
                let aop = (op >> 3) as usize & 7;
                let sz = self.bsz();
                let cf = self.cpu.flag(flags::CF);
                match op & 7 {
                    0 | 1 => {
                        let loc = self.rm_loc();
                        if aop != 7 {
                            self.probe_write(loc, sz)?;
                        }
                        let a = self.read(loc, sz)?;
                        let b = self.get_reg(insn.reg(), sz);
                        let (r, f) = alu::group1(aop, a, b, cf, sz);
                        if aop != 7 {
                            self.write(loc, sz, r)?;
                        }
                        self.set_arith(f);
                    }
                    2 | 3 => {
                        let b = self.read(self.rm_loc(), sz)?;
                        let a = self.get_reg(insn.reg(), sz);
                        let (r, f) = alu::group1(aop, a, b, cf, sz);
                        if aop != 7 {
                            self.set_reg(insn.reg(), sz, r);
                        }
                        self.set_arith(f);
                    }
                    _ => {
                        let a = self.get_reg(EAX, sz);
                        let (r, f) = alu::group1(aop, a, self.imm() & mask(sz), cf, sz);
                        if aop != 7 {
                            self.set_reg(EAX, sz, r);
                        }
                        self.set_arith(f);
                    }
                }
            }
            0x06 | 0x0e | 0x16 | 0x1e => {
                let seg = (op >> 3) as usize;
                self.push(self.cpu.segs[seg].selector as u64, self.near_sz())?;
            }
            0x07 | 0x17 | 0x1f => {
                let seg = (op >> 3) as usize;
                let sel = self.peek(0, 2)? as u16;
                let mask = self.stack_mask();
                let sp = self.sp().wrapping_add(self.near_sz() as u64);
                self.load_seg(seg, sel)?;
                // POP SS moves the stack pointer as the old stack does.
                match mask {
                    0xffff => self.cpu.set_reg16(4, sp as u16),
                    _ => self.cpu.regs[4] = sp & mask,
                }
            }
            0x27 | 0x2f => self.daa_das(op == 0x2f),
            0x37 | 0x3f => self.aaa_aas(op == 0x3f),
            0x40..=0x4f => {
                let r = (op & 7) as usize;
                let sz = self.opsz();
                let a = self.get_reg(r, sz);
                let (v, f) = if op < 0x48 { alu::inc(a, sz) } else { alu::dec(a, sz) };
                self.set_reg(r, sz, v);
                self.set_arith((f & !flags::CF) | (self.cpu.eflags & flags::CF));
            }
            0x50..=0x57 => {
                let sz = self.near_sz();
                self.push(self.get_reg(insn.op_reg(), sz), sz)?;
            }
            0x58..=0x5f => {
                let sz = self.near_sz();
                let v = self.pop(sz)?;
                self.set_reg(insn.op_reg(), sz, v);
            }
            0x60 => {
                let sz = self.opsz();
                let sp = self.get_reg(4, sz);
                let saved = self.cpu.regs[4];
                for r in 0..8 {
                    let v = if r == 4 { sp } else { self.get_reg(r, sz) };
                    if let Err(e) = self.push(v, sz) {
                        self.cpu.regs[4] = saved;
                        return Err(e);
                    }
                }
            }
            0x61 => {
                let sz = self.opsz();
                let mut vals = [0; 8];
                for (i, v) in vals.iter_mut().enumerate() {
                    *v = self.peek(i as u32 * sz, sz)?;
                }
                for r in 0..8 {
                    if r != 4 {
                        self.set_reg(r, sz, vals[7 - r]);
                    }
                }
                self.set_sp(self.sp().wrapping_add(8 * sz as u64));
            }
            0x62 => {
                let (seg, off) = self.require_mem()?;
                let sz = self.opsz();
                let lo = sext(self.read_seg(seg, off, sz)?, sz) as i64;
                let hi = sext(self.read_seg(seg, self.off_add(off, sz), sz)?, sz) as i64;
                let idx = sext(self.get_reg(insn.reg(), sz), sz) as i64;
                if idx < lo || idx > hi {
                    return Err(Exception::new(vector::BR).into());
                }
            }
            0x63 if insn.code64 => {
                let sz = self.opsz();
                let src_sz = sz.min(4);
                let v = self.read(self.rm_loc(), src_sz)?;
                self.set_reg(insn.reg(), sz, sext(v, src_sz));
            }
            0x63 => {
                if !self.pm() {
                    return ud();
                }
                let loc = self.rm_loc();
                let dst = self.read(loc, 2)?;
                let src = self.get_reg(insn.reg(), 2);
                if dst & 3 < src & 3 {
                    self.write(loc, 2, (dst & !3) | (src & 3))?;
                    self.cpu.set_flag(flags::ZF, true);
                } else {
                    self.cpu.set_flag(flags::ZF, false);
                }
            }
            0x68 => self.push(self.imm(), self.near_sz())?,
            0x6a => self.push(self.imm8(), self.near_sz())?,
            0x69 | 0x6b => {
                let sz = self.opsz();
                let a = self.read(self.rm_loc(), sz)?;
                let b = if op == 0x6b { self.imm8() } else { self.imm() };
                let r = self.imul2(a, b, sz);
                self.set_reg(insn.reg(), sz, r);
            }
            0x6c | 0x6d => self.string_op(StrOp::Ins, self.port_sz())?,
            0x6e | 0x6f => self.string_op(StrOp::Outs, self.port_sz())?,
            0x70..=0x7f => {
                if self.cond(op & 0xf) {
                    self.jump_rel(self.imm8())?;
                }
            }
            0x80..=0x83 => {
                let sz = self.bsz();
                let imm = if op == 0x81 { self.imm() } else { self.imm8() };
                let loc = self.rm_loc();
                let aop = insn.ext();
                if aop != 7 {
                    self.probe_write(loc, sz)?;
                }
                let a = self.read(loc, sz)?;
                let (r, f) = alu::group1(aop, a, imm & mask(sz), self.cpu.flag(flags::CF), sz);
                if aop != 7 {
                    self.write(loc, sz, r)?;
                }
                self.set_arith(f);
            }
            0x84 | 0x85 => {
                let sz = self.bsz();
                let a = self.read(self.rm_loc(), sz)?;
                let (_, f) = alu::logic(a & self.get_reg(insn.reg(), sz), sz);
                self.set_arith(f);
            }
            0x86 | 0x87 => {
                let sz = self.bsz();
                let loc = self.rm_loc();
                self.probe_write(loc, sz)?;
                let a = self.read(loc, sz)?;
                let b = self.get_reg(insn.reg(), sz);
                self.write(loc, sz, b)?;
                self.set_reg(insn.reg(), sz, a);
            }
            0x88 | 0x89 => {
                let sz = self.bsz();
                let v = self.get_reg(insn.reg(), sz);
                self.write(self.rm_loc(), sz, v)?;
            }
            0x8a | 0x8b => {
                let sz = self.bsz();
                let v = self.read(self.rm_loc(), sz)?;
                self.set_reg(insn.reg(), sz, v);
            }
            0x8c => {
                if insn.ext() > 5 {
                    return ud();
                }
                let sel = self.cpu.segs[insn.ext()].selector as u64;
                match self.rm_loc() {
                    Loc::Reg(r) => self.set_reg(r, self.opsz(), sel),
                    loc => self.write(loc, 2, sel)?,
                }
            }
            0x8d => {
                let m = insn.mem.ok_or(()).or_else(|_| ud())?;
                let ea = self.ea(&m);
                self.set_reg(insn.reg(), self.opsz(), ea);
            }
            0x8e => {
                let seg = insn.ext();
                if seg == CS || seg > 5 {
                    return ud();
                }
                let sel = self.read(self.rm_loc(), 2)? as u16;
                self.load_seg(seg, sel)?;
            }
            0x8f => {
                if insn.ext() != 0 {
                    return ud();
                }
                let sz = self.near_sz();
                let saved = self.cpu.regs[4];
                let v = self.pop(sz)?;
                let loc = self.rm_loc();
                if let Err(e) = self.write(loc, sz, v) {
                    self.cpu.regs[4] = saved;
                    return Err(e);
                }
            }
            0x90 if insn.op_reg() == EAX => {}
            0x90..=0x97 => {
                let sz = self.opsz();
                let r = insn.op_reg();
                let a = self.get_reg(EAX, sz);
                let b = self.get_reg(r, sz);
                self.set_reg(EAX, sz, b);
                self.set_reg(r, sz, a);
            }
            0x98 => {
                let sz = self.opsz();
                let v = sext(self.cpu.regs[EAX], sz / 2);
                self.set_reg(EAX, sz, v);
            }
            0x99 => {
                let sz = self.opsz();
                let neg = self.get_reg(EAX, sz) & sign(sz) != 0;
                self.set_reg(EDX, sz, if neg { u64::MAX } else { 0 });
            }
            0x9a => self.call_far(insn.imm2 as u16, insn.imm as u64, self.opsz())?,
            0x9b => self.fwait()?,
            0x9c => {
                if self.cpu.v86_mode() && self.cpu.iopl() < 3 {
                    return gp(0);
                }
                let v = self.cpu.eflags & !(flags::VM | flags::RF);
                self.push(v as u64, self.near_sz())?;
            }
            0x9d => {
                if self.cpu.v86_mode() && self.cpu.iopl() < 3 {
                    return gp(0);
                }
                let sz = self.near_sz();
                let v = self.pop(sz)? as u32;
                if !self.cpu.protected_mode() {
                    let w = if sz == 2 { flags::WRITABLE & 0xffff } else { flags::WRITABLE & !(flags::VM | flags::VIP | flags::VIF) };
                    self.cpu.eflags = (self.cpu.eflags & !w) | (v & w) | flags::FIXED1;
                } else if self.cpu.v86_mode() {
                    let w = flags::WRITABLE & !(flags::VM | flags::VIP | flags::VIF | flags::IOPL) & mask(sz) as u32;
                    self.cpu.eflags = (self.cpu.eflags & !w) | (v & w) | flags::FIXED1;
                } else {
                    let cpl = self.cpu.cpl();
                    // IRET alone brings RF back.
                    let v = if self.cpu.long_mode { v & !flags::RF } else { v };
                    self.write_eflags(v, sz, cpl);
                }
            }
            0x9e | 0x9f if insn.code64 && !self.cpu.model.isa().runs(Isa::Lahf64) => return ud(),
            0x9e => {
                let m = flags::SF | flags::ZF | flags::AF | flags::PF | flags::CF;
                let ah = self.cpu.reg8(4) as u32;
                self.cpu.eflags = (self.cpu.eflags & !m) | (ah & m) | flags::FIXED1;
            }
            0x9f => {
                let v = (self.cpu.eflags & 0xd5) | flags::FIXED1;
                self.cpu.set_reg8(4, v as u8);
            }
            0xa0..=0xa3 => {
                let sz = self.bsz();
                let seg = insn.seg_override.map_or(DS, |s| s as usize);
                if op < 0xa2 {
                    let v = self.read_seg(seg, self.full_imm(), sz)?;
                    self.set_reg(EAX, sz, v);
                } else {
                    let v = self.get_reg(EAX, sz);
                    self.write_seg(seg, self.full_imm(), sz, v)?;
                }
            }
            0xa4 | 0xa5 => self.string_op(StrOp::Movs, self.bsz())?,
            0xa6 | 0xa7 => self.string_op(StrOp::Cmps, self.bsz())?,
            0xa8 | 0xa9 => {
                let sz = self.bsz();
                let (_, f) = alu::logic(self.get_reg(EAX, sz) & self.imm(), sz);
                self.set_arith(f);
            }
            0xaa | 0xab => self.string_op(StrOp::Stos, self.bsz())?,
            0xac | 0xad => self.string_op(StrOp::Lods, self.bsz())?,
            0xae | 0xaf => self.string_op(StrOp::Scas, self.bsz())?,
            0xb0..=0xb7 => self.set_reg(insn.op_reg(), 1, insn.imm as u64),
            0xb8..=0xbf => self.set_reg(insn.op_reg(), self.opsz(), self.full_imm()),
            0xc0 | 0xc1 | 0xd0..=0xd3 => {
                let sz = self.bsz();
                let count = match op {
                    0xc0 | 0xc1 => insn.imm,
                    0xd0 | 0xd1 => 1,
                    _ => self.cpu.reg8(ECX) as u32,
                };
                let loc = self.rm_loc();
                self.probe_write(loc, sz)?;
                let a = self.read(loc, sz)?;
                let cf = self.cpu.flag(flags::CF);
                if let Some((r, f)) = alu::shift(insn.ext(), a, count, cf, self.cpu.eflags, sz) {
                    self.write(loc, sz, r)?;
                    self.set_arith(f);
                } else if insn.code64 {
                    // A 32-bit register loses its upper half all the same.
                    self.write(loc, sz, a)?;
                }
            }
            0xc2 | 0xc3 => {
                let sz = self.near_sz();
                let target = self.peek(0, sz)?;
                self.jump_to(target)?;
                let release = if op == 0xc2 { insn.imm } else { 0 };
                self.set_sp(self.sp().wrapping_add((sz + release) as u64));
            }
            0xc4 | 0xc5 => {
                let (seg, off) = self.require_mem()?;
                let sz = self.opsz();
                let v = self.read_seg(seg, off, sz)?;
                let sel = self.read_seg(seg, self.off_add(off, sz), 2)? as u16;
                self.load_seg(if op == 0xc4 { ES } else { DS }, sel)?;
                self.set_reg(insn.reg(), sz, v);
            }
            0xc6 | 0xc7 => {
                if insn.ext() != 0 {
                    return ud();
                }
                self.write(self.rm_loc(), self.bsz(), self.imm())?;
            }
            0xc8 => self.enter(insn.imm & 0xffff, insn.imm2 & 0x1f)?,
            0xc9 => {
                let sz = self.near_sz();
                let bp = self.cpu.regs[EBP] & self.stack_mask();
                let v = self.read_seg(SS, bp, sz)?;
                self.set_sp(bp.wrapping_add(sz as u64));
                self.set_reg(EBP, sz, v);
            }
            0xca | 0xcb => {
                let imm = if op == 0xca { insn.imm } else { 0 };
                self.ret_far(self.opsz(), imm)?;
            }
            0xcc => self.software_int(vector::BP)?,
            0xcd => self.software_int(insn.imm as u8)?,
            0xce => {
                if self.cpu.flag(flags::OF) {
                    self.software_int(vector::OF)?;
                }
            }
            0xcf => self.iret(self.opsz())?,
            0xd4 => {
                let base = insn.imm & 0xff;
                if base == 0 {
                    return Err(Exception::new(vector::DE).into());
                }
                let al = self.cpu.reg8(0) as u32;
                self.cpu.set_reg8(4, (al / base) as u8);
                self.cpu.set_reg8(0, (al % base) as u8);
                let (_, f) = alu::logic((al % base) as u64, 1);
                self.set_arith(f);
            }
            0xd5 => {
                let al = self.cpu.reg8(0) as u64;
                let ah = self.cpu.reg8(4) as u64;
                let (r, f) = alu::add(al, (ah * self.imm()) & 0xff, false, 1);
                self.cpu.set_reg16(EAX, r as u16);
                self.set_arith(f);
            }
            0xd6 => {
                let v = if self.cpu.flag(flags::CF) { 0xff } else { 0 };
                self.cpu.set_reg8(0, v);
            }
            0xd7 => {
                let seg = insn.seg_override.map_or(DS, |s| s as usize);
                let off = self.cpu.regs[EBX].wrapping_add(self.cpu.reg8(0) as u64) & self.addr_mask();
                let v = self.read_seg(seg, off, 1)?;
                self.cpu.set_reg8(0, v as u8);
            }
            0xd8..=0xdf => self.x87()?,
            0xe2 if insn.imm as u8 == 0xfe => self.delay_loop(),
            0xe0..=0xe2 => {
                let count = self.count_reg().wrapping_sub(1) & self.addr_mask();
                self.set_index(ECX, count);
                let zf = self.cpu.flag(flags::ZF);
                let take = count != 0
                    && match op {
                        0xe0 => !zf,
                        0xe1 => zf,
                        _ => true,
                    };
                if take {
                    self.jump_rel(self.imm8())?;
                }
            }
            0xe3 => {
                if self.count_reg() == 0 {
                    self.jump_rel(self.imm8())?;
                }
            }
            0xe4 | 0xe5 | 0xec | 0xed => {
                let sz = self.port_sz();
                let port = if op < 0xec { insn.imm as u16 } else { self.cpu.reg16(EDX) };
                self.check_io(port, sz)?;
                self.port_access = crate::smm::io_misc_info(1 | (((op < 0xec) as u32) << 3), port, sz);
                let v = self.bus.io_read(port, sz as u8) as u64;
                self.set_reg(EAX, sz, v);
            }
            0xe6 | 0xe7 | 0xee | 0xef => {
                let sz = self.port_sz();
                let port = if op < 0xee { insn.imm as u16 } else { self.cpu.reg16(EDX) };
                self.check_io(port, sz)?;
                self.port_access = crate::smm::io_misc_info((op < 0xee) as u32 * 8, port, sz);
                let v = self.get_reg(EAX, sz);
                self.bus.io_write(port, sz as u8, v as u32);
            }
            0xe8 => self.call_near(self.cpu.eip.wrapping_add(self.imm()))?,
            0xe9 => self.jump_rel(self.imm())?,
            0xea => self.jmp_far(insn.imm2 as u16, insn.imm as u64)?,
            0xeb => self.jump_rel(self.imm8())?,
            0xf1 => self.raise(Exception::new(vector::DB), Source::External)?,
            0xf4 => {
                self.require_cpl0()?;
                self.cpu.halted = true;
                self.cpu.monitor = None;
            }
            0xf5 => self.cpu.eflags ^= flags::CF,
            0xf6 | 0xf7 => self.group3()?,
            0xf8 => self.cpu.set_flag(flags::CF, false),
            0xf9 => self.cpu.set_flag(flags::CF, true),
            0xfa | 0xfb => {
                let allowed = if !self.cpu.protected_mode() {
                    true
                } else if self.cpu.v86_mode() {
                    self.cpu.iopl() == 3
                } else {
                    self.cpu.cpl() <= self.cpu.iopl()
                };
                if !allowed {
                    return gp(0);
                }
                if op == 0xfb && !self.cpu.flag(flags::IF) {
                    self.cpu.interrupt_shadow = true;
                }
                self.cpu.set_flag(flags::IF, op == 0xfb);
                if op == 0xfb && self.cpu.halts_in_xbox_idle && self.waits_in_xbox_idle_loop()? {
                    self.cpu.halted = true;
                    self.cpu.interrupt_shadow = false;
                }
            }
            0xfc => self.cpu.set_flag(flags::DF, false),
            0xfd => self.cpu.set_flag(flags::DF, true),
            0xfe => {
                if insn.ext() > 1 {
                    return ud();
                }
                self.inc_dec_rm(1)?;
            }
            0xff => self.group5()?,
            _ => return ud(),
        }
        Ok(())
    }

    fn inc_dec_rm(&mut self, sz: u32) -> Res<()> {
        let loc = self.rm_loc();
        self.probe_write(loc, sz)?;
        let a = self.read(loc, sz)?;
        let (v, f) = if self.insn.ext() == 0 { alu::inc(a, sz) } else { alu::dec(a, sz) };
        self.write(loc, sz, v)?;
        self.set_arith((f & !flags::CF) | (self.cpu.eflags & flags::CF));
        Ok(())
    }

    fn group5(&mut self) -> Res<()> {
        match self.insn.ext() {
            0 | 1 => self.inc_dec_rm(self.opsz()),
            2 => {
                let target = self.read(self.rm_loc(), self.near_sz())?;
                self.call_near(target)
            }
            3 | 5 => {
                let (seg, off) = self.require_mem()?;
                let sz = self.far_sz();
                let eip = self.read_seg(seg, off, sz)?;
                let sel = self.read_seg(seg, self.off_add(off, sz), 2)? as u16;
                if self.insn.ext() == 3 { self.call_far(sel, eip, sz) } else { self.jmp_far(sel, eip) }
            }
            4 => {
                let target = self.read(self.rm_loc(), self.near_sz())?;
                self.jump_to(target)
            }
            6 => {
                let sz = self.near_sz();
                let v = self.read(self.rm_loc(), sz)?;
                self.push(v, sz)
            }
            _ => ud(),
        }
    }

    fn group3(&mut self) -> Res<()> {
        let sz = self.bsz();
        let loc = self.rm_loc();
        match self.insn.ext() {
            0 | 1 => {
                let a = self.read(loc, sz)?;
                let (_, f) = alu::logic(a & self.imm(), sz);
                self.set_arith(f);
            }
            2 => {
                self.probe_write(loc, sz)?;
                let a = self.read(loc, sz)?;
                self.write(loc, sz, !a & mask(sz))?;
            }
            3 => {
                self.probe_write(loc, sz)?;
                let a = self.read(loc, sz)?;
                let (r, f) = alu::sub(0, a, false, sz);
                self.write(loc, sz, r)?;
                self.set_arith(f);
            }
            4 | 5 => {
                let b = self.read(loc, sz)?;
                let a = self.get_reg(EAX, sz);
                let bits = sz * 8;
                let (lo, hi, overflow) = if self.insn.ext() == 5 {
                    let p = sext(a, sz) as i64 as i128 * sext(b, sz) as i64 as i128;
                    let lo = p as u64 & mask(sz);
                    (lo, (p >> bits) as u64 & mask(sz), p != sext(lo, sz) as i64 as i128)
                } else {
                    let p = a as u128 * b as u128;
                    let hi = (p >> bits) as u64;
                    (p as u64 & mask(sz), hi, hi != 0)
                };
                if sz == 1 {
                    self.cpu.set_reg16(EAX, (hi << 8 | lo) as u16);
                } else {
                    self.set_reg(EAX, sz, lo);
                    self.set_reg(EDX, sz, hi);
                }
                let (_, f) = alu::logic(lo, sz);
                let f = (f & !(flags::CF | flags::OF)) | if overflow { flags::CF | flags::OF } else { 0 };
                self.set_arith(f);
            }
            _ => {
                let divisor = self.read(loc, sz)?;
                let signed = self.insn.ext() == 7;
                let bits = sz * 8;
                let (lo, hi) = if sz == 1 { (self.cpu.reg8(0) as u64, self.cpu.reg8(4) as u64) } else { (self.get_reg(EAX, sz), self.get_reg(EDX, sz)) };
                let quotient = if divisor == 0 {
                    None
                } else if sz == 8 {
                    divide_128((hi as u128) << 64 | lo as u128, divisor, signed)
                } else if signed {
                    let n = sext(hi << bits | lo, 2 * sz) as i64;
                    let d = sext(divisor, sz) as i64;
                    let q = n.wrapping_div(d);
                    (sext(q as u64, sz) == q as u64).then(|| (q as u64 & mask(sz), n.wrapping_rem(d) as u64 & mask(sz)))
                } else {
                    let n = hi << bits | lo;
                    let q = n / divisor;
                    (q <= mask(sz)).then(|| (q, n % divisor))
                };
                let Some((q, r)) = quotient else { return Err(Exception::new(vector::DE).into()) };
                if sz == 1 {
                    self.cpu.set_reg16(EAX, (r << 8 | q) as u16);
                } else {
                    self.set_reg(EAX, sz, q);
                    self.set_reg(EDX, sz, r);
                }
            }
        }
        Ok(())
    }

    fn imul2(&mut self, a: u64, b: u64, sz: u32) -> u64 {
        let p = sext(a, sz) as i64 as i128 * sext(b, sz) as i64 as i128;
        let r = p as u64 & mask(sz);
        let overflow = p != sext(r, sz) as i64 as i128;
        let (_, f) = alu::logic(r, sz);
        let f = (f & !(flags::CF | flags::OF)) | if overflow { flags::CF | flags::OF } else { 0 };
        self.set_arith(f);
        r
    }

    fn daa_das(&mut self, sub: bool) {
        let old_al = self.cpu.reg8(0);
        let old_cf = self.cpu.flag(flags::CF);
        let mut al = old_al;
        let mut cf = false;
        let mut af = false;
        if al & 0xf > 9 || self.cpu.flag(flags::AF) {
            let (v, carry) = if sub { al.overflowing_sub(6) } else { al.overflowing_add(6) };
            al = v;
            cf = old_cf || carry;
            af = true;
        }
        if old_al > 0x99 || old_cf {
            al = if sub { al.wrapping_sub(0x60) } else { al.wrapping_add(0x60) };
            cf = true;
        }
        self.cpu.set_reg8(0, al);
        let (_, mut f) = alu::logic(al as u64, 1);
        if cf {
            f |= flags::CF;
        }
        if af {
            f |= flags::AF;
        }
        f |= self.cpu.eflags & flags::OF;
        self.set_arith(f);
    }

    fn aaa_aas(&mut self, sub: bool) {
        let al = self.cpu.reg8(0);
        let adjust = al & 0xf > 9 || self.cpu.flag(flags::AF);
        if adjust {
            let ax = self.cpu.reg16(EAX);
            let ax = if sub { ax.wrapping_sub(6).wrapping_sub(0x100) } else { ax.wrapping_add(0x106) };
            self.cpu.set_reg16(EAX, ax);
        }
        let al = self.cpu.reg8(0) & 0xf;
        self.cpu.set_reg8(0, al);
        let keep = self.cpu.eflags & (flags::ARITH & !(flags::CF | flags::AF));
        self.set_arith(keep | if adjust { flags::CF | flags::AF } else { 0 });
    }

    fn enter(&mut self, size: u32, level: u32) -> Res<()> {
        let sz = self.near_sz();
        let saved_sp = self.cpu.regs[4];
        let saved_bp = self.cpu.regs[EBP];
        let result = (|| -> Res<()> {
            let bp = self.get_reg(EBP, sz);
            self.push(bp, sz)?;
            let frame = self.cpu.regs[4];
            if level > 0 {
                let mut bp = self.cpu.regs[EBP] & self.stack_mask();
                for _ in 1..level {
                    bp = bp.wrapping_sub(sz as u64) & self.stack_mask();
                    let v = self.read_seg(SS, bp, sz)?;
                    self.push(v, sz)?;
                }
                self.push(frame, sz)?;
            }
            let new_sp = self.sp().wrapping_sub(size as u64) & self.stack_mask();
            if size > 0 {
                self.probe_write(Loc::Mem(SS, new_sp), 1)?;
            }
            self.set_reg(EBP, sz, frame);
            self.set_sp(new_sp);
            Ok(())
        })();
        if result.is_err() {
            self.cpu.regs[4] = saved_sp;
            self.cpu.regs[EBP] = saved_bp;
        }
        result
    }

    fn bit_op(&mut self, kind: usize, bit_from_reg: bool) -> Res<()> {
        let sz = self.opsz();
        let bits = sz * 8;
        let offset = if bit_from_reg { self.get_reg(self.insn.reg(), sz) } else { self.insn.imm as u64 };
        let loc = match self.rm_loc() {
            Loc::Mem(seg, off) if bit_from_reg => {
                let signed = sext(offset, sz) as i64;
                let delta = (signed >> bits.trailing_zeros()) * sz as i64;
                Loc::Mem(seg, off.wrapping_add(delta as u64) & self.addr_mask())
            }
            loc => loc,
        };
        let bit = offset & (bits as u64 - 1);
        if kind != 0 {
            self.probe_write(loc, sz)?;
        }
        let v = self.read(loc, sz)?;
        let old = v >> bit & 1 != 0;
        let new = match kind {
            1 => v | 1 << bit,
            2 => v & !(1 << bit),
            3 => v ^ 1 << bit,
            _ => v,
        };
        if kind != 0 {
            self.write(loc, sz, new)?;
        }
        self.cpu.set_flag(flags::CF, old);
        Ok(())
    }

    fn exec_0f(&mut self) -> Res<()> {
        let insn = self.insn;
        let op = insn.op & 0xff;
        match op {
            0x00 => {
                if !self.pm() {
                    return ud();
                }
                match insn.ext() {
                    0 | 1 => {
                        let sel = if insn.ext() == 0 { self.cpu.ldtr.selector } else { self.cpu.tr.selector };
                        match self.rm_loc() {
                            Loc::Reg(r) => self.set_reg(r, self.opsz(), sel as u64),
                            loc => self.write(loc, 2, sel as u64)?,
                        }
                    }
                    2 | 3 => {
                        self.require_cpl0()?;
                        let sel = self.read(self.rm_loc(), 2)? as u16;
                        if insn.ext() == 2 { self.lldt(sel)? } else { self.ltr(sel)? }
                    }
                    4 | 5 => {
                        let sel = self.read(self.rm_loc(), 2)? as u16;
                        let ok = self.verify(sel, insn.ext() == 5)?;
                        self.cpu.set_flag(flags::ZF, ok);
                    }
                    _ => return ud(),
                }
            }
            0x01 => match insn.ext() {
                1 if insn.modrm == 0xc8 && matches!(self.cpu.model, Model::Core2 | Model::CoreDuo) => {
                    self.require_cpl0()?;
                    let off = self.cpu.regs[EAX] & self.addr_mask();
                    let lin = self.seg_check(insn.seg_override.map_or(DS, |s| s as usize), off, 1, Access::Read)?;
                    let line = self.translate(lin, Access::Read, false)? & !63;
                    let seen = self.line(line);
                    self.cpu.monitor = Some(Monitor::new(line, seen));
                }
                1 if insn.modrm == 0xc9 && matches!(self.cpu.model, Model::Core2 | Model::CoreDuo) => {
                    self.require_cpl0()?;
                    let masked_interrupts = self.cpu.regs[ECX] & 1 != 0;
                    if let Some(m) = &mut self.cpu.monitor {
                        m.masked_interrupts = masked_interrupts;
                    }
                    self.cpu.halted = self.cpu.monitor.is_some() && !self.monitored_line_written();
                    if !self.cpu.halted {
                        self.cpu.monitor = None;
                    }
                }
                0 | 1 => {
                    let (seg, off) = self.require_mem()?;
                    let t = if insn.ext() == 0 { self.cpu.gdtr } else { self.cpu.idtr };
                    self.write_seg(seg, off, 2, t.limit as u64)?;
                    let (base, sz) = self.table_base(t.base);
                    self.write_seg(seg, self.off_add(off, 2), sz, base)?;
                }
                2 | 3 => {
                    let (seg, off) = self.require_mem()?;
                    self.require_cpl0()?;
                    let limit = self.read_seg(seg, off, 2)? as u16;
                    let (_, sz) = self.table_base(0);
                    let base = self.read_seg(seg, self.off_add(off, 2), sz)?;
                    let (base, _) = self.table_base(base);
                    if insn.code64 && !canonical(base) {
                        return gp(0);
                    }
                    let t = crate::cpu::DescriptorTable { base, limit };
                    if insn.ext() == 2 {
                        self.cpu.gdtr = t;
                    } else {
                        self.cpu.idtr = t;
                    }
                }
                4 => {
                    let v = self.cpu.cr0 as u64;
                    match self.rm_loc() {
                        Loc::Reg(r) => self.set_reg(r, self.opsz(), v),
                        loc => self.write(loc, 2, v)?,
                    }
                }
                6 => {
                    self.require_cpl0()?;
                    let v = self.read(self.rm_loc(), 2)? as u32;
                    let keep_pe = self.cpu.cr0 & cr0::PE;
                    let old = self.cpu.cr0;
                    self.cpu.cr0 = (self.cpu.cr0 & !0xe) | (v & 0xf) | keep_pe;
                    if (old ^ self.cpu.cr0) & cr0::PE != 0 {
                        self.cpu.tlb.flush();
                    }
                }
                7 if insn.code64 && insn.modrm == 0xf8 => {
                    self.require_cpl0()?;
                    std::mem::swap(&mut self.cpu.segs[GS].base, &mut self.cpu.kernel_gs_base);
                }
                7 => {
                    let (seg, off) = self.require_mem()?;
                    self.require_cpl0()?;
                    let lin = if insn.code64 {
                        if seg == FS || seg == GS { self.cpu.segs[seg].base.wrapping_add(off) } else { off }
                    } else {
                        self.cpu.segs[seg].base.wrapping_add(off) & 0xffff_ffff
                    };
                    self.cpu.tlb.flush_page(lin);
                }
                _ => return ud(),
            },
            0x02 | 0x03 => {
                if !self.pm() {
                    return ud();
                }
                let sel = self.read(self.rm_loc(), 2)? as u16;
                match self.lar_lsl(sel, op == 0x03)? {
                    Some(v) => {
                        self.set_reg(insn.reg(), self.opsz(), v as u64);
                        self.cpu.set_flag(flags::ZF, true);
                    }
                    None => self.cpu.set_flag(flags::ZF, false),
                }
            }
            0x06 => {
                self.require_cpl0()?;
                self.cpu.cr0 &= !cr0::TS;
            }
            0x08 | 0x09 => self.require_cpl0()?,
            0x0b | 0xb9 | 0xff => return ud(),
            0x18..=0x1f => {}
            0x20 | 0x22 => {
                self.require_cpl0()?;
                let sz = if insn.code64 { 8 } else { 4 };
                let r = insn.rm();
                let n = insn.reg();
                if op == 0x20 {
                    let v = match n {
                        0 => self.cpu.cr0 as u64,
                        2 => self.cpu.cr2,
                        3 => self.cpu.cr3,
                        4 => self.cpu.cr4 as u64,
                        8 => (self.bus.apic_tpr() >> 4) as u64,
                        _ => return ud(),
                    };
                    self.set_reg(r, sz, v);
                } else {
                    let v = self.get_reg(r, sz);
                    match n {
                        0 => self.set_cr0(v)?,
                        2 => self.cpu.cr2 = v,
                        3 => {
                            if v >> 52 != 0 {
                                return gp(0);
                            }
                            self.cpu.cr3 = v;
                            if self.cpu.cr4 & cr4::PGE != 0 {
                                self.cpu.tlb.flush_nonglobal();
                            } else {
                                self.cpu.tlb.flush();
                            }
                        }
                        4 => {
                            if v & !(self.cpu.model.cr4_bits() as u64) != 0 {
                                return gp(0);
                            }
                            let (old, new) = (self.cpu.cr4, v as u32);
                            if self.cpu.long_mode && new & cr4::PAE == 0 {
                                return gp(0);
                            }
                            self.cpu.cr4 = new;
                            if (old ^ new) & (cr4::PSE | cr4::PGE | cr4::PAE) != 0 {
                                self.cpu.tlb.flush();
                            }
                        }
                        8 => {
                            if v > 0xf {
                                return gp(0);
                            }
                            self.bus.set_apic_tpr((v as u8) << 4);
                        }
                        _ => return ud(),
                    }
                }
            }
            0x21 | 0x23 => {
                self.require_cpl0()?;
                let sz = if insn.code64 { 8 } else { 4 };
                let r = insn.rm();
                let n = match insn.reg() {
                    4 | 5 if self.cpu.cr4 & cr4::DE != 0 => return ud(),
                    4 => 6,
                    5 => 7,
                    8.. => return ud(),
                    n => n,
                };
                if op == 0x21 {
                    self.set_reg(r, sz, self.cpu.dr[n]);
                } else {
                    let v = self.get_reg(r, sz);
                    if n >= 6 && v >> 32 != 0 {
                        return gp(0);
                    }
                    self.cpu.dr[n] = v;
                }
            }
            0x30 => {
                self.require_cpl0()?;
                let v = self.edx_eax();
                self.wrmsr(self.cpu.regs[ECX] as u32, v)?;
            }
            0x31 => {
                if self.cpu.cr4 & cr4::TSD != 0 && self.cpu.protected_mode() && self.cpu.cpl() != 0 {
                    return gp(0);
                }
                let t = self.cpu.read_tsc();
                self.set_edx_eax(t);
            }
            0x32 => {
                self.require_cpl0()?;
                let v = self.rdmsr(self.cpu.regs[ECX] as u32)?;
                self.set_edx_eax(v);
            }
            0x05 => self.syscall()?,
            0x07 => self.sysret()?,
            // PREFETCH and PREFETCHW
            0x0d => drop(self.require_mem()?),
            0x0e => self.femms()?,
            0x0f => self.three_d_now()?,
            0x34 => self.sysenter()?,
            0x35 => self.sysexit()?,
            0x40..=0x4f => {
                let sz = self.opsz();
                let v = self.read(self.rm_loc(), sz)?;
                let v = if self.cond(op & 0xf) { v } else { self.get_reg(insn.reg(), sz) };
                self.set_reg(insn.reg(), sz, v);
            }
            0x80..=0x8f => {
                if self.cond(op & 0xf) {
                    self.jump_rel(self.imm())?;
                }
            }
            0x90..=0x9f => {
                let v = self.cond(op & 0xf) as u64;
                self.write(self.rm_loc(), 1, v)?;
            }
            0xa0 | 0xa8 => {
                let seg = if op == 0xa0 { FS } else { GS };
                self.push(self.cpu.segs[seg].selector as u64, self.near_sz())?;
            }
            0xa1 | 0xa9 => {
                let seg = if op == 0xa1 { FS } else { GS };
                let sel = self.peek(0, 2)? as u16;
                self.load_seg(seg, sel)?;
                self.set_sp(self.sp().wrapping_add(self.near_sz() as u64));
            }
            0xa2 => {
                let model = self.cpu.model;
                let without_psn = self.cpu.msrs.serial_number_off(model);
                let cpuid = if without_psn { crate::cpuid::cpuid_without_serial_number } else { crate::cpuid::cpuid };
                let leaf = self.cpu.regs[EAX] as u32;
                let [a, b, mut c, mut d] = match leaf {
                    0x8000_0002..=0x8000_0004 if model.amd() => self.cpu.msrs.brand(model, leaf - 0x8000_0002),
                    _ => cpuid(model, leaf, self.cpu.regs[ECX] as u32),
                };
                if let Some(features) = self.cpu.msrs.features(model, leaf) {
                    (c, d) = features;
                }
                if leaf == 1 || leaf == 0x8000_0001 && model.amd() {
                    d = d & !crate::cpuid::edx::APIC | if self.bus.apic_present() { crate::cpuid::edx::APIC } else { 0 };
                }
                if model == Model::CoreDuo && leaf == 0x8000_0001 && self.xd_disabled() {
                    d &= !crate::cpuid::edx::XD;
                }
                let b = if leaf == 1 { b | (self.cpu.apic_id as u32) << 24 } else { b };
                self.cpu.regs[EAX] = a as u64;
                self.cpu.regs[EBX] = b as u64;
                self.cpu.regs[ECX] = c as u64;
                self.cpu.regs[EDX] = d as u64;
            }
            0xaa => {
                if !self.cpu.smm {
                    return ud();
                }
                crate::smm::rsm(self.cpu, self.bus);
            }
            0xa3 => self.bit_op(0, true)?,
            0xab => self.bit_op(1, true)?,
            0xb3 => self.bit_op(2, true)?,
            0xbb => self.bit_op(3, true)?,
            0xba => {
                if insn.ext() < 4 {
                    return ud();
                }
                self.bit_op(insn.ext() - 4, false)?;
            }
            0xa4 | 0xa5 | 0xac | 0xad => {
                let sz = self.opsz();
                let count = if op & 1 == 0 { insn.imm } else { self.cpu.reg8(ECX) as u32 };
                let loc = self.rm_loc();
                self.probe_write(loc, sz)?;
                let dst = self.read(loc, sz)?;
                let src = self.get_reg(insn.reg(), sz);
                if let Some((r, f)) = alu::shift_double(op < 0xa8, dst, src, count, self.cpu.eflags, sz) {
                    self.write(loc, sz, r)?;
                    self.set_arith(f);
                } else if insn.code64 {
                    // A 32-bit register loses its upper half all the same.
                    self.write(loc, sz, dst)?;
                }
            }
            0xae => self.group15()?,
            0x10..=0x17 | 0x28..=0x2f | 0x50..=0x7f | 0xc2..=0xc6 | 0xd0..=0xfe => self.simd()?,
            0xaf => {
                let sz = self.opsz();
                let b = self.read(self.rm_loc(), sz)?;
                let a = self.get_reg(insn.reg(), sz);
                let r = self.imul2(a, b, sz);
                self.set_reg(insn.reg(), sz, r);
            }
            0xb0 | 0xb1 => {
                let sz = self.bsz();
                let loc = self.rm_loc();
                self.probe_write(loc, sz)?;
                let dst = self.read(loc, sz)?;
                let acc = self.get_reg(EAX, sz);
                let (_, f) = alu::sub(acc, dst, false, sz);
                self.set_arith(f);
                if acc == dst {
                    let src = self.get_reg(insn.reg(), sz);
                    self.write(loc, sz, src)?;
                } else {
                    // Memory gets a write either way. A register keeps even its upper half.
                    if insn.mem.is_some() {
                        self.write(loc, sz, dst)?;
                    }
                    self.set_reg(EAX, sz, dst);
                }
            }
            0xb2 | 0xb4 | 0xb5 => {
                let (seg, off) = self.require_mem()?;
                let sz = self.far_sz();
                let v = self.read_seg(seg, off, sz)?;
                let sel = self.read_seg(seg, self.off_add(off, sz), 2)? as u16;
                let target = match op {
                    0xb2 => SS,
                    0xb4 => FS,
                    _ => GS,
                };
                self.load_seg(target, sel)?;
                self.set_reg(insn.reg(), sz, v);
            }
            0xb6 | 0xb7 | 0xbe | 0xbf => {
                let src_sz = if op & 1 == 0 { 1 } else { 2 };
                let v = self.read(self.rm_loc(), src_sz)?;
                let v = if op >= 0xbe { sext(v, src_sz) } else { v };
                self.set_reg(insn.reg(), self.opsz(), v);
            }
            0xbc | 0xbd => {
                let sz = self.opsz();
                let v = self.read(self.rm_loc(), sz)?;
                if v == 0 {
                    self.cpu.set_flag(flags::ZF, true);
                } else {
                    let idx = if op == 0xbc { v.trailing_zeros() } else { 63 - v.leading_zeros() };
                    self.set_reg(insn.reg(), sz, idx as u64);
                    self.cpu.set_flag(flags::ZF, false);
                }
            }
            0xc0 | 0xc1 => {
                let sz = self.bsz();
                let loc = self.rm_loc();
                self.probe_write(loc, sz)?;
                let dst = self.read(loc, sz)?;
                let src = self.get_reg(insn.reg(), sz);
                let (r, f) = alu::add(dst, src, false, sz);
                self.set_reg(insn.reg(), sz, dst);
                self.write(loc, sz, r)?;
                self.set_arith(f);
            }
            0xc7 => {
                if insn.ext() != 1 || insn.op64 && !self.cpu.model.isa().runs(Isa::Cx16) {
                    return ud();
                }
                let sz = if insn.op64 { 8 } else { 4 };
                let (seg, off) = self.require_mem()?;
                if insn.op64 && self.seg_check(seg, off, 16, Access::Write)? & 15 != 0 {
                    return gp(0);
                }
                let upper = self.wide_add(off, sz);
                self.probe_write(Loc::Mem(seg, off), sz)?;
                self.probe_write(Loc::Mem(seg, upper), sz)?;
                let lo = self.read_seg(seg, off, sz)?;
                let hi = self.read_seg(seg, upper, sz)?;
                let equal = lo == self.get_reg(EAX, sz) && hi == self.get_reg(EDX, sz);
                let (new_lo, new_hi) = if equal { (self.get_reg(EBX, sz), self.get_reg(ECX, sz)) } else { (lo, hi) };
                self.write_seg(seg, off, sz, new_lo)?;
                self.write_seg(seg, upper, sz, new_hi)?;
                if !equal {
                    self.set_reg(EAX, sz, lo);
                    self.set_reg(EDX, sz, hi);
                }
                self.cpu.set_flag(flags::ZF, equal);
            }
            0xc8..=0xcf => {
                let r = insn.op_reg();
                let v = self.cpu.regs[r];
                match self.opsz() {
                    8 => self.cpu.regs[r] = v.swap_bytes(),
                    4 => self.cpu.regs[r] = (v as u32).swap_bytes() as u64,
                    _ => self.cpu.set_reg16(r, 0),
                }
            }
            _ => return self.undefined_opcode(),
        }
        Ok(())
    }

    /// The part of a descriptor table's base that SGDT and LGDT move, and its size in memory.
    fn table_base(&self, base: u64) -> (u64, u32) {
        if self.insn.code64 {
            (base, 8)
        } else if self.insn.op32 {
            (base & 0xffff_ffff, 4)
        } else {
            (base & 0x00ff_ffff, 4)
        }
    }

    fn edx_eax(&self) -> u64 {
        self.cpu.regs[EDX] << 32 | self.cpu.regs[EAX] & 0xffff_ffff
    }

    fn set_edx_eax(&mut self, v: u64) {
        self.cpu.regs[EAX] = v & 0xffff_ffff;
        self.cpu.regs[EDX] = v >> 32;
    }

    /// Paging goes on and off here, and with it long mode if EFER.LME is set.
    fn set_cr0(&mut self, v: u64) -> Res<()> {
        let new = v as u32;
        if v >> 32 != 0 || new & cr0::PG != 0 && new & cr0::PE == 0 {
            return gp(0);
        }
        let old = self.cpu.cr0;
        if (old ^ new) & cr0::PG != 0 {
            if new & cr0::PG != 0 && self.efer() & msr::LME != 0 {
                if self.cpu.cr4 & cr4::PAE == 0 || self.cpu.segs[CS].attr & attr::L != 0 {
                    return gp(0);
                }
                self.cpu.long_mode = true;
            } else {
                if self.cpu.code64() {
                    return gp(0);
                }
                self.cpu.long_mode = false;
            }
        }
        self.cpu.cr0 = new | cr0::ET;
        if (old ^ self.cpu.cr0) & (cr0::PG | cr0::WP | cr0::PE) != 0 {
            self.cpu.tlb.flush();
        }
        Ok(())
    }

    fn verify(&mut self, sel: u16, write: bool) -> Res<bool> {
        if sel & !3 == 0 {
            return Ok(false);
        }
        let Ok((d, _)) = self.descriptor(sel) else { return Ok(false) };
        if d.system() {
            return Ok(false);
        }
        let cpl = self.cpu.cpl();
        let rpl = (sel & 3) as u8;
        if !d.conforming() && (d.dpl() < cpl || d.dpl() < rpl) {
            return Ok(false);
        }
        Ok(if write { d.writable_data() } else { d.readable() })
    }

    fn lar_lsl(&mut self, sel: u16, lsl: bool) -> Res<Option<u32>> {
        if sel & !3 == 0 {
            return Ok(None);
        }
        let Ok((d, _)) = self.descriptor(sel) else { return Ok(None) };
        if d.system() && self.cpu.long_mode {
            if !matches!(d.typ(), 2 | 9 | 11) && (lsl || d.typ() != 12) {
                return Ok(None);
            }
        } else if d.system() {
            let ok = if lsl { matches!(d.typ(), 1 | 2 | 3 | 9 | 11) } else { matches!(d.typ(), 1..=5 | 9 | 11 | 12) };
            if !ok {
                return Ok(None);
            }
        }
        let cpl = self.cpu.cpl();
        let rpl = (sel & 3) as u8;
        if !d.conforming() && (d.dpl() < cpl || d.dpl() < rpl) {
            return Ok(None);
        }
        Ok(Some(if lsl { d.limit() } else { d.hi & 0x00ff_ff00 }))
    }

    fn xd_disabled(&self) -> bool {
        self.cpu.msrs.read(self.cpu.model, msr::MISC_ENABLE).is_some_and(|v| v & crate::cpuid::XD_DISABLE != 0)
    }

    pub(super) fn efer(&self) -> u64 {
        self.cpu.msrs.read(self.cpu.model, msr::EFER).unwrap_or(0)
    }

    fn rdmsr(&mut self, msr: u32) -> Res<u64> {
        Ok(match msr {
            msr::EFER if self.cpu.long_mode => self.efer() | msr::LMA,
            msr::FS_BASE if self.cpu.model.long_mode() => self.cpu.segs[FS].base,
            msr::GS_BASE if self.cpu.model.long_mode() => self.cpu.segs[GS].base,
            msr::KERNEL_GS_BASE if self.cpu.model.long_mode() => self.cpu.kernel_gs_base,
            msr::EFER if self.cpu.model == Model::CoreDuo && !self.xd_disabled() => self.cpu.no_execute as u64 * msr::NXE,
            0x10 => self.cpu.read_tsc(),
            0x17 if !self.cpu.model.amd() => self.cpu.model.platform_id(),
            0x8b if self.cpu.model.amd() => self.cpu.microcode as u64,
            0x8b => (self.cpu.microcode as u64) << 32,
            0x17a if self.cpu.model.netburst_or_later() && self.cpu.model != Model::Pentium4Ht => 0,
            0x2a if self.cpu.model == Model::Core2 => crate::cpuid::CORE2_EBL_CR_POWERON,
            0xcd if self.cpu.model == Model::Core2 => crate::cpuid::CORE2_FSB_FREQ,
            0x198 if self.cpu.model == Model::Core2 => crate::cpuid::CORE2_PERF_STATUS,
            0x199 if self.cpu.model == Model::Core2 => crate::cpuid::CORE2_PERF_STATUS & 0xffff,
            0xe2 if self.cpu.model == Model::Core2 => 0,
            0x2c if self.cpu.model.netburst_or_later() => self.cpu.model.ebc_frequency_id(),
            0x1a0 if self.cpu.model.netburst_or_later() => crate::cpuid::MISC_ENABLE,
            0x174 => self.cpu.sysenter_cs as u64,
            0x175 => self.cpu.sysenter_esp as u64,
            0x176 => self.cpu.sysenter_eip as u64,
            0x1d7 | 0x1d8 | 0x1da..=0x1de => 0,
            0x1d9 => self.cpu.debugctl as u64,
            0x277 => self.cpu.pat,
            msr::SMM_BASE if self.cpu.model.amd() => self.cpu.smbase as u64,
            _ => match self.cpu.msrs.read(self.cpu.model, msr) {
                Some(v) => v,
                None => return self.bus.rdmsr(msr).map_or_else(|| gp(0), Ok),
            },
        })
    }

    /// Takes the revision of a microcode update whose data is at `lin`, if it is
    /// for this CPU (SDM vol. 3, 11.11). Nothing else of it matters here.
    fn waits_in_xbox_idle_loop(&mut self) -> Res<bool> {
        const LOOP: u64 = u64::from_le_bytes(super::XBOX_IDLE_LOOP);
        const NEXT_THREAD: u64 = 0x2c;
        let eip = self.cpu.eip;
        if self.cpu.cpl() != 0 || self.read_seg(CS, eip, 8)? != LOOP {
            return Ok(false);
        }
        let (processor, deferred_calls) = (self.cpu.regs[EBX], self.cpu.regs[EBP]);
        Ok(self.read_seg(DS, deferred_calls, 4)? == deferred_calls && self.read_seg(DS, processor + NEXT_THREAD, 4)? == 0)
    }

    fn load_microcode(&mut self, lin: u64) -> Res<()> {
        const HEADER_LEN: u64 = 48;
        let header = lin.wrapping_sub(HEADER_LEN);
        let revision = self.read_sys32(header.wrapping_add(4))?;
        let signature = self.read_sys32(header.wrapping_add(12))?;
        let platforms = self.read_sys32(header.wrapping_add(24))?;
        let platform = 1 << (self.cpu.model.platform_id() >> 50 & 7);
        if signature == self.cpu.model.signature() && platforms & platform != 0 {
            self.cpu.microcode = revision;
        }
        Ok(())
    }

    fn wrmsr(&mut self, msr: u32, v: u64) -> Res<()> {
        match msr {
            0x10 => self.cpu.write_tsc(v),
            0x79 if !self.cpu.model.amd() => self.load_microcode(v)?,
            0x8b => {}
            0x1a0 if self.cpu.model.netburst_or_later() => {}
            msr::EFER if self.cpu.model.amd() => {
                let known = match self.cpu.model {
                    Model::Sempron => msr::SCE | msr::NXE | msr::FFXSE,
                    Model::Athlon64 => msr::SCE | msr::LME | msr::LMA | msr::NXE,
                    _ => msr::SCE,
                };
                let paging = self.cpu.cr0 & cr0::PG != 0;
                // LMA is read-only. A K8 refuses to set it, and clearing it does nothing.
                if v & !known != 0 || v & msr::LMA != 0 && !self.cpu.long_mode || paging && (v ^ self.efer()) & msr::LME != 0 {
                    return gp(0);
                }
                self.cpu.msrs.write(self.cpu.model, msr, v & !msr::LMA);
                self.cpu.no_execute = v & msr::NXE != 0;
                self.cpu.tlb.flush();
            }
            msr::LSTAR | msr::CSTAR | msr::FS_BASE | msr::GS_BASE | msr::KERNEL_GS_BASE if self.cpu.model.long_mode() => {
                if !canonical(v) {
                    return gp(0);
                }
                match msr {
                    msr::FS_BASE => self.cpu.segs[FS].base = v,
                    msr::GS_BASE => self.cpu.segs[GS].base = v,
                    msr::KERNEL_GS_BASE => self.cpu.kernel_gs_base = v,
                    _ => drop(self.cpu.msrs.write(self.cpu.model, msr, v)),
                }
            }
            msr::PATCH_LOADER if self.cpu.model.k8() => self.cpu.microcode = self.read_sys32(v.wrapping_add(4))?,
            msr::EFER if self.cpu.model == Model::CoreDuo && !self.xd_disabled() && v & !msr::NXE == 0 => {
                self.cpu.no_execute = v != 0;
                self.cpu.tlb.flush();
            }
            msr::SMM_BASE if self.cpu.model.amd() => self.cpu.smbase = v as u32 & !0x7fff,
            0xe2 | 0x199 if self.cpu.model == Model::Core2 => {}
            0x174 => self.cpu.sysenter_cs = v as u32,
            0x175 => self.cpu.sysenter_esp = v as u32,
            0x176 => self.cpu.sysenter_eip = v as u32,
            0x1d9 => self.cpu.debugctl = v as u32 & DEBUGCTL_BITS,
            0x277 if v.to_le_bytes().iter().all(|&t| matches!(t, 0 | 1 | 4..=7)) => self.cpu.pat = v,
            _ if self.cpu.msrs.write(self.cpu.model, msr, v) => {
                if self.cpu.model.amd() {
                    self.bus.set_legacy_memory(self.cpu.msrs.legacy_memory(self.cpu.model));
                }
            }
            _ if self.bus.wrmsr(msr, v) => {}
            _ => return gp(0),
        }
        Ok(())
    }
}
