//! x87 and MMX instructions, FXSAVE and FXRSTOR of 64-bit code, by the
//! 32-bit translator. Its registers are partly the guest's here, so a run of
//! such instructions is a window: those registers are put away before it and
//! come back after it. In between, V8..V15 hold x87 or MMX registers as they
//! do in 32-bit code.
//!
//! The host cannot abandon a block inside a window. It continues at a stub
//! instead, code behind the block that closes the window and leaves for the
//! interpreter at the start of the instruction.

use a64::{Reg, Size, V, Width, ZR, r};
use x86::decode::{Insn, Rep};

use super::super::x87::{classify, needs_wide};
use super::super::{Emit as Flat, T_ADDR as FLAT_ADDR, mmx_supported};
use super::{Emit, FS, STATE, Step, T_F, canonical};
use crate::layout::Space;
use crate::runtime::long::{SEG_BASE, asm, guest_reg};
use crate::state::{self, long, reason};

/// XMM registers that the 32-bit translator uses, which V0 and up keep.
const KEPT: [V; 8] = [V(16), V(17), V(18), V(19), V(20), V(21), V(26), V(27)];
/// Those that only a few instructions need; `State::long` keeps them.
const WIDE: [V; 4] = [V(28), V(29), V(30), V(31)];

pub struct Window {
    /// The upper half of the RIPs, where translated code only has the lower one.
    high: u64,
    code64: bool,
    user: bool,
    /// Where each instruction with a memory operand starts, and its stub.
    stubs: Vec<(u32, u32)>,
}

impl Flat {
    /// Goes on after the `len` bytes at `eip`, or with `len` 0 in the interpreter there.
    pub(in super::super) fn leave_window(&mut self, eip: u32, len: u8) {
        let w = self.window.as_ref().expect("only called in a window");
        let (at, code64) = (w.high | eip as u64, w.code64);
        self.end_window();
        let next = if code64 { at.wrapping_add(len as u64) } else { eip.wrapping_add(len as u32) as u64 };
        self.a.mov_imm(Size::X, r(0), next);
        if len == 0 || (code64 && !canonical(next)) {
            self.a.movz(Size::W, r(1), reason::INTERP, 0);
            let off = self.branch_offset(self.exit_va);
            return self.a.b_offset(off);
        }
        let off = self.branch_offset(self.dispatch_va);
        self.a.b_offset(off);
    }

    /// Writes everything back and gives the guest its registers.
    fn end_window(&mut self) {
        self.x87_flush();
        self.restore_sse_fp();
        if self.x87.wide {
            self.keep_wide(false);
        }
        for i in (0..8).step_by(2) {
            self.a.ldp(Size::X, r(8 + i), r(9 + i), STATE, long::KEPT as i32 + 8 * i as i32);
        }
        for (i, v) in KEPT.into_iter().enumerate() {
            self.a.vec3(true, false, 2, 0b00011, v, V(i as u8), V(i as u8));
        }
    }

    fn keep_wide(&mut self, save: bool) {
        let (x, v) = (r(10), V(16));
        for (i, wide) in WIDE.into_iter().enumerate() {
            let at = (long::KEPT_V + 16 * i) as i32;
            if !save {
                self.a.ldr_q(wide, STATE, at);
                continue;
            }
            self.a.fmov_xd(x, wide);
            self.a.str(Width::X, x, STATE, at);
            self.a.ins(3, v, 0, wide, 1);
            self.a.fmov_xd(x, v);
            self.a.str(Width::X, x, STATE, at + 8);
        }
    }

    /// FIP, FCS and FOP after an instruction, from `x87::Snap::note`.
    pub(in super::super) fn note_long(&mut self, (eip, fop): (u32, u32)) {
        let t = r(8);
        let high = self.window.as_ref().map_or(0, |w| w.high);
        self.a.mov_imm(Size::X, t, high | eip as u64);
        self.a.str(Width::X, t, STATE, state::FIP as i32);
        self.a.mov_imm(Size::W, t, fop as u64 & 0x7ff);
        self.a.str(Width::W, t, STATE, state::FOP as i32);
        self.a.ldr(Width::W, t, STATE, state::CS_SEL as i32);
        self.a.str(Width::W, t, STATE, state::FCS as i32);
    }

    /// FDP and FDS for the operand at `FLAT_ADDR` in segment `seg`.
    pub(in super::super) fn note_long_operand(&mut self, seg: u8) {
        let t = r(8);
        let (code64, user) = self.window.as_ref().map_or((true, true), |w| (w.code64, w.user));
        let at = if seg >= FS {
            let own = if user { FS } else { FS + 1 };
            let base = if seg == own { SEG_BASE } else { t };
            if seg != own {
                self.a.ldr(Width::X, t, STATE, if seg == FS { long::FS_BASE } else { long::GS_BASE } as i32);
            }
            self.a.sub(if code64 { Size::X } else { Size::W }, t, FLAT_ADDR, base);
            t
        } else {
            FLAT_ADDR
        };
        self.a.str(Width::X, at, STATE, state::FDP as i32);
        let sel = [state::ES_SEL, state::CS_SEL, state::SS_SEL, state::DS_SEL, state::FS_SEL, state::GS_SEL][seg as usize];
        self.a.ldr(Width::W, t, STATE, sel as i32);
        self.a.str(Width::W, t, STATE, state::FDS as i32);
    }

    pub(in super::super) fn clear_pointers(&mut self) {
        for at in [state::FIP, state::FDP] {
            self.a.str(Width::X, ZR, STATE, at as i32);
        }
        for at in [state::FCS, state::FOP, state::FDS] {
            self.a.str(Width::W, ZR, STATE, at as i32);
        }
    }
}

impl Emit {
    /// Whether `insn` belongs in a window.
    pub(super) fn windowed(&self, insn: &Insn) -> bool {
        if insn.lock || (insn.mem.is_some() && !insn.code64 && !insn.addr32) {
            return false;
        }
        let plain = Insn { rex: 0, ..*insn };
        let bare = insn.rep == Rep::None && !insn.opsize_prefix;
        match insn.op {
            0xd8..=0xdf => (insn.op == 0xdb && insn.mem.is_none() && insn.modrm == 0xe3) || classify(&plain).is_some(),
            0x9b => self.window.is_some(),
            0x10e | 0x177 => bare,
            0x1ae => bare && insn.mem.is_some() && insn.ext() < 2,
            0x16e | 0x17e if insn.op64 => false,
            0x16e | 0x17e | 0x1c4 if insn.mem.is_none() && insn.rm() > 7 => false,
            0x1c5 | 0x1d7 if insn.reg() > 7 => false,
            0x200..=0x3ff => false,
            _ => bare && mmx_supported(&plain),
        }
    }

    /// Runs `f` on the 32-bit translator, which goes on with this block's code.
    fn flat<R>(&mut self, f: impl FnOnce(&mut Flat) -> R) -> R {
        let mut flat = self.flat.take().unwrap_or_else(|| {
            let mut flat = Flat::new(asm(), self.user, self.rt.smp, None);
            flat.space = Space::Full48;
            flat.block_va = self.block_va;
            (flat.dispatch_va, flat.exit_va) = (self.rt_va + self.rt.dispatch as u64, self.rt_va + self.rt.exit as u64);
            flat.window = Some(Window { high: self.at & !0xffff_ffff, code64: self.code64, user: self.user, stubs: Vec::new() });
            Box::new(flat)
        });
        std::mem::swap(&mut self.a, &mut flat.a);
        let out = f(&mut flat);
        std::mem::swap(&mut self.a, &mut flat.a);
        self.stored |= std::mem::take(&mut flat.stored);
        self.flat = Some(flat);
        out
    }

    fn open_window(&mut self) {
        if self.window.is_some() {
            return;
        }
        self.window = Some(self.a.pos());
        for i in (0..8).step_by(2) {
            self.a.stp(Size::X, r(8 + i), r(9 + i), STATE, long::KEPT as i32 + 8 * i as i32);
        }
        for (i, v) in KEPT.into_iter().enumerate() {
            self.vmov(V(i as u8), v);
        }
        self.flat(|f| f.forget_x87());
    }

    pub(super) fn close_window(&mut self) {
        if self.window.take().is_some() {
            self.flat(|f| f.end_window());
        }
    }

    /// The register that holds guest register `n` for an address, in a window perhaps `t`.
    pub(super) fn address_reg(&mut self, n: u8, t: Reg) -> Reg {
        if self.window.is_none() || !(8..16).contains(&n) {
            return guest_reg(n as usize & 15);
        }
        self.a.ldr(Width::X, t, STATE, (long::KEPT + 8 * (n as usize - 8)) as i32);
        t
    }

    /// An instruction that `windowed` accepts, whose code starts at `start`.
    pub(super) fn x87(&mut self, insn: &Insn, start: usize) -> Step {
        let fx = insn.op == 0x1ae;
        if fx {
            self.close_window();
        }
        self.open_window();
        let eip = self.at as u32;
        if let Some(m) = insn.mem {
            let Some(at) = self.ea(insn, &m) else { return Step::Unsupported };
            let at = self.address(at);
            self.a.mov(Size::X, FLAT_ADDR, at);
            self.flat(|f| {
                // A store sets flags in SW before it can fault.
                f.copy_sw(r(1), false);
                f.defer(move |f| {
                    let stub = f.a.pos() as u32;
                    f.window.as_mut().expect("set for good").stubs.push((start as u32, stub));
                    f.copy_sw(r(1), true);
                    f.leave_window(eip, 0);
                })
            });
        }
        let plain = Insn { rex: 0, ..*insn };
        let done = self.flat(|f| match plain.op {
            0x9b => {
                f.fwait(eip);
                true
            }
            0xdb if plain.mem.is_none() && plain.modrm == 0xe3 => {
                f.fpu_reset(eip, true);
                true
            }
            0x10e | 0x177 => {
                f.fpu_reset(eip, false);
                true
            }
            0x1ae => f.fxsave_fxrstor(&plain, eip),
            0xd8..=0xdf if needs_wide(&plain) => {
                f.keep_wide(true);
                f.x87.wide = true;
                let done = f.x87(&plain, eip);
                f.x87.wide = false;
                f.keep_wide(false);
                done
            }
            0xd8..=0xdf => f.x87(&plain, eip),
            _ => f.mmx(&plain, eip),
        });
        assert!(done, "`windowed` promised a translation of {insn:x?}");
        if fx {
            self.fx_xmm(insn);
        }
        Step::Next
    }

    /// The XMM registers of FXSAVE and FXRSTOR, whose image is at `FLAT_ADDR`.
    fn fx_xmm(&mut self, insn: &Insn) {
        // Closing the window leaves T_F alone.
        self.a.mov(Size::X, T_F, FLAT_ADDR);
        self.close_window();
        for n in 0..if self.code64 { 16 } else { 8 } {
            self.a.ldst_v(insn.ext() == 1, 4, V(16 + n), T_F, 160 + 16 * n as i32);
        }
    }

    /// Emits what the 32-bit translator deferred, and returns its stubs.
    pub(super) fn finish_windows(&mut self) -> Vec<(u32, u32)> {
        if self.flat.is_none() {
            return Vec::new();
        }
        self.flat(|f| {
            f.emit_cold();
            std::mem::take(&mut f.window.as_mut().expect("set for good").stubs)
        })
    }

    /// Forgets the windows from word `start` on, whose code is dropped.
    pub(super) fn truncate_windows(&mut self, start: usize) {
        self.window = self.window.filter(|&at| at < start);
        if self.flat.is_some() {
            self.flat(|f| f.cold.retain(|c| c.0 < start));
        }
    }
}
