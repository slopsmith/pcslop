use super::mem::Loc;
use super::{Ctx, Res, alu};
use crate::bus::Bus;
use crate::cpu::{DS, ECX, EDI, EDX, ES, ESI, flags};
use crate::decode::Rep;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StrOp {
    Movs,
    Cmps,
    Stos,
    Lods,
    Scas,
    Ins,
    Outs,
}

impl<B: Bus> Ctx<'_, B> {
    pub(super) fn index(&self, r: usize) -> u64 {
        self.cpu.regs[r] & self.addr_mask()
    }

    fn advance(&mut self, r: usize, sz: u32) {
        let delta = if self.cpu.flag(flags::DF) { (sz as u64).wrapping_neg() } else { sz as u64 };
        self.set_index(r, self.cpu.regs[r].wrapping_add(delta));
    }

    /// Sets as much of a register as the address size covers.
    pub(super) fn set_index(&mut self, r: usize, v: u64) {
        match self.addr_mask() {
            0xffff => self.cpu.set_reg16(r, v as u16),
            mask => self.cpu.regs[r] = v & mask,
        }
    }

    pub fn string_op(&mut self, op: StrOp, sz: u32) -> Res<()> {
        let rep = self.insn.rep;
        let src_seg = self.insn.seg_override.map_or(DS, |s| s as usize);
        if matches!(op, StrOp::Ins | StrOp::Outs) {
            self.check_io(self.cpu.reg16(EDX), sz)?;
        }
        loop {
            if rep != Rep::None && self.index(ECX) == 0 {
                return Ok(());
            }
            match op {
                StrOp::Movs => {
                    let v = self.read_seg(src_seg, self.index(ESI), sz)?;
                    self.write_seg(ES, self.index(EDI), sz, v)?;
                    self.advance(ESI, sz);
                    self.advance(EDI, sz);
                }
                StrOp::Cmps => {
                    let a = self.read_seg(src_seg, self.index(ESI), sz)?;
                    let b = self.read_seg(ES, self.index(EDI), sz)?;
                    let (_, f) = alu::sub(a, b, false, sz);
                    self.set_arith(f);
                    self.advance(ESI, sz);
                    self.advance(EDI, sz);
                }
                StrOp::Stos => {
                    let v = self.get_reg(0, sz);
                    self.write_seg(ES, self.index(EDI), sz, v)?;
                    self.advance(EDI, sz);
                }
                StrOp::Lods => {
                    let v = self.read_seg(src_seg, self.index(ESI), sz)?;
                    self.set_reg(0, sz, v);
                    self.advance(ESI, sz);
                }
                StrOp::Scas => {
                    let b = self.read_seg(ES, self.index(EDI), sz)?;
                    let (_, f) = alu::sub(self.get_reg(0, sz), b, false, sz);
                    self.set_arith(f);
                    self.advance(EDI, sz);
                }
                StrOp::Ins => {
                    self.probe_write(Loc::Mem(ES, self.index(EDI)), sz)?;
                    let v = self.bus.io_read(self.cpu.reg16(EDX), sz as u8) as u64;
                    self.write_seg(ES, self.index(EDI), sz, v)?;
                    self.advance(EDI, sz);
                }
                StrOp::Outs => {
                    let v = self.read_seg(src_seg, self.index(ESI), sz)?;
                    self.bus.io_write(self.cpu.reg16(EDX), sz as u8, v as u32);
                    self.advance(ESI, sz);
                }
            }
            if rep == Rep::None {
                return Ok(());
            }
            let count = self.index(ECX).wrapping_sub(1);
            self.set_index(ECX, count);
            if matches!(op, StrOp::Cmps | StrOp::Scas) {
                let zf = self.cpu.flag(flags::ZF);
                if (rep == Rep::Rep && !zf) || (rep == Rep::Repne && zf) {
                    return Ok(());
                }
            }
            if count != 0 && self.cpu.flag(flags::TF) {
                // A debugger steps through the repetitions one by one.
                self.cpu.eip = self.start_eip;
                if self.cpu.long_mode {
                    self.cpu.eflags |= flags::RF;
                }
                return Ok(());
            }
        }
    }
}
