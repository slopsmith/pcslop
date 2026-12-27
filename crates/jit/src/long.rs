//! The host's side of long mode: 64-bit code, and compatibility mode at CPL 3
//! with flat segments. While a CPU is in long mode its JIT has another
//! runtime (`runtime::long`), another translator (`translate::long`), shadow
//! trees of four levels and other lookup keys. PCSLOP_JIT_LONG=off leaves
//! long mode to the interpreter.

use hvf::{reg, sysreg};
use x86::bus::Bus;
use x86::cpu::{CS, Cpu, DS, ES, FS, GS, SS, Segment, attr, cr0, cr4, flags};
use x86::{interp, msr};

use super::{BLOCK_BYTES, BlockInfo, Ctx, FxHasher, Jit, VERIFY_RUNS, load_fpu, probe_code, store_fpu};
use crate::layout::{self, Space};
use crate::runtime::long::{EPOCHS, HASH_SHIFT, KEY_CODE32, KEY_USER, TAG_CODE32, TAG_EPOCH, TAG_GLOBAL, TAG_USER};
use crate::state::{self, switched, walk};
use crate::translate::long::{Params, canonical, compile};

const KEY_PAGE: u32 = 34;
/// Pages of RIP that keys can name.
const MAX_PAGES: usize = 1 << 28;

/// The pages blocks lie on, by the number their keys have for them.
#[derive(Default)]
pub(super) struct Pages {
    rips: Vec<u64>,
    ids: std::collections::HashMap<u64, u32, std::hash::BuildHasherDefault<FxHasher>>,
}

impl Pages {
    fn id(&mut self, page: u64) -> u32 {
        *self.ids.entry(page).or_insert_with(|| {
            self.rips.push(page);
            self.rips.len() as u32 - 1
        })
    }
}

fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| !std::env::var("PCSLOP_JIT_LONG").is_ok_and(|v| v == "off"))
}

pub(super) fn ctx(cpu: &Cpu) -> Ctx {
    let code64 = cpu.code64();
    let flat = |s: usize| cpu.segs[s].base == 0 && cpu.segs[s].limit == 0xffff_ffff;
    let runs = match cpu.cpl() {
        _ if code64 && !canonical(cpu.eip) => false,
        0 => code64,
        3 => code64 || (cpu.segs[CS].big() && [CS, SS, DS, ES].iter().all(|&s| flat(s))),
        _ => false,
    };
    if runs && enabled() && !cpu.flag(flags::TF) { Ctx::Long { code64 } } else { Ctx::Unsupported }
}

/// The segments of the 64-bit user code that the interpreter returned to last,
/// CS and SS, and their descriptors in the GDT.
#[derive(Clone, Copy)]
pub(super) struct Iret {
    segs: [Segment; 2],
    descs: [u64; 2],
}

/// What SYSCALL and SYSRET load into CS and SS.
fn star_selectors(star: u64, user: bool) -> [u16; 2] {
    if user {
        let base = (star >> 48) as u16 | 3;
        return [base.wrapping_add(16), base.wrapping_add(8)];
    }
    let base = (star >> 32) as u16 & !3;
    [base, base.wrapping_add(8)]
}

impl Jit {
    /// Takes a `step` of the interpreter, which shows where IRETQ goes to.
    pub(super) fn watch_iret<B: Bus, E>(&mut self, cpu: &mut Cpu, bus: &mut B, step: impl FnOnce(&mut Cpu, &mut B) -> E) -> E {
        let kernel = (cpu.cpl() == 0).then_some([cpu.segs[CS], cpu.segs[SS]]);
        let e = step(cpu, bus);
        if let Some(kernel) = kernel
            && cpu.code64()
            && cpu.cpl() == 3
        {
            let segs = [cpu.segs[CS], cpu.segs[SS]];
            let mut k = cpu.clone();
            [k.segs[CS], k.segs[SS]] = kernel;
            let mut read = |sel: u16| {
                let lin = k.gdtr.base.wrapping_add(sel as u64 & !7);
                let (phys, _) = interp::translate_global(&mut k, bus, lin, false).ok()?;
                (sel & 4 == 0 && phys & 0xfff <= 0xff8).then(|| bus.read64(phys))
            };
            self.iret = (|| Some(Iret { segs, descs: [read(segs[0].selector)?, read(segs[1].selector)?] }))();
        }
        e
    }

    /// Moves to the runtime, tables and keys of long mode, or back.
    pub(super) fn set_long(&mut self, on: bool) {
        self.reset_code_cache();
        self.ahead_cache.clear();
        self.long = on;
        for (tree, top) in self.shadow.iter_mut().zip(layout::LONG_TOP) {
            tree.set_top(self.mem.as_mut_slice(), on.then_some(top));
        }
        self.epoch_ctx = None;
        self.recycle_epochs();
        // The tag of an unused entry is all ones, which epoch 0 would make a RIP.
        let first = on as u32;
        self.space = if on { Space::Full48 } else { self.home };
        let (tops, ttbr0, ttbr1) = (
            layout::LONG_TOP.map(|at| self.space.va(at)),
            [0, 1].map(|r| self.ttbr0(r)),
            [0, 1].map(|r| self.ttbr1(r)),
        );
        let s = self.state();
        (s.vepoch, s.gepoch) = (first, first);
        (s.long.tops, s.long.ttbr0, s.long.ttbr1) = (tops, ttbr0, ttbr1);
        self.fpcr = u64::MAX;
        self.set_up_space().expect("setting up the vCPU's address space");
        self.vcpu.set_reg(reg::CPSR, 0x3c5).expect("CPSR write");
    }

    pub(super) fn load_long(&mut self, cpu: &Cpu, code64: bool) {
        self.seg = None;
        self.key_ctx = if code64 { 0 } else { KEY_CODE32 };
        if self.afp {
            let fpcr = state::fpcr_for(cpu.mxcsr);
            if fpcr != self.fpcr {
                self.fpcr = fpcr;
                self.vcpu.set_reg(reg::FPCR, fpcr).expect("FPCR write");
                self.state().fpcr_mode = (fpcr & state::FPCR_MODE_MASK) as u32;
            }
        }
        let (vm_fill, afp, iret) = (self.vm_fill, self.afp, self.iret);
        let read = |n| cpu.msrs.read(cpu.model, n).unwrap_or(0);
        let sys_sels = [0, 1].map(|user| star_selectors(read(msr::STAR), user != 0).map(u32::from));
        let pf_in_vm = vm_fill
            && !self.verify
            && code64
            && cpu.tr.present()
            && matches!(cpu.tr.attr & 0x1f, 9 | 11)
            && cpu.tr.limit >= 0x67
            && cpu.idtr.limit >= 16 * interp::vector::PF as u16 + 15
            && cpu.gdtr.limit as u32 >= sys_sels[0][0] | 7
            && !interp::tracing_page_faults();
        let pm_timer = self.pm_timer.filter(|_| !self.verify);
        let s = self.state();
        (s.fpcr_x87, s.x87_taint, s.fpsr_saved) = (0, 0, 0);
        s.set_eflags(cpu.eflags);
        s.eflags_rest = cpu.eflags & !(flags::ARITH | flags::IF | flags::DF);
        s.if_flag = cpu.flag(flags::IF) as u32;
        s.df = cpu.flag(flags::DF) as u32;
        s.eip = cpu.eip as u32;
        let mut f = walk::PAE;
        for (set, bit) in [
            (vm_fill && cpu.cr3 >> 32 == 0, walk::ON),
            (cpu.no_execute, walk::NX),
            (cpu.cr4 & cr4::PGE != 0, walk::PGE),
            (cpu.cr0 & cr0::WP != 0, walk::WP),
        ] {
            if set {
                f |= bit;
            }
        }
        s.walk_flags = f;
        s.walk_cr3 = cpu.cr3 as u32 & !0xfff;
        s.pf_in_vm = pf_in_vm as u32;
        s.mxcsr = cpu.mxcsr;
        s.fpsr = 0;
        load_fpu(s, cpu, afp);
        for (slot, seg) in
            [(&mut s.es_sel, ES), (&mut s.cs_sel, CS), (&mut s.ss_sel, SS), (&mut s.ds_sel, DS), (&mut s.fs_sel, FS), (&mut s.gs_sel, GS)]
        {
            *slot = cpu.segs[seg].selector as u32;
        }
        s.seg_loaded = 0;
        s.gdt_limit = cpu.gdtr.limit as u32;
        (s.tsc_origin, s.tsc_mul, s.tsc_last) = (cpu.tsc_origin, cpu.tsc_mul, cpu.tsc);
        let (port, mul, add) = pm_timer.map_or((u32::MAX, 0, 0), |(p, m, a)| (p as u32, m, a));
        (s.pm_port, s.pm_mul, s.pm_add) = (port, mul, add);
        let l = &mut s.long;
        l.regs = cpu.regs;
        l.rip = cpu.eip;
        l.xmm = cpu.xmm;
        (l.fs_base, l.gs_base, l.kernel_gs) = (cpu.segs[FS].base, cpu.segs[GS].base, cpu.kernel_gs_base);
        l.cr = [cpu.cr0 as u64, 0, cpu.cr2, cpu.cr3, cpu.cr4 as u64];
        l.switched = 0;
        (l.lstar, l.sfmask) = (read(msr::LSTAR), read(msr::SFMASK));
        let calls = read(msr::EFER) & msr::SCE != 0;
        l.syscall_ok = (calls && canonical(l.lstar)) as u32;
        l.sys_sels = sys_sels;
        // On the way to CPL 3 segments of the kernel's become null.
        let users = [ES, DS, FS, GS].iter().all(|&s| cpu.segs[s].selector == 0 || cpu.segs[s].attr >> 5 & 3 == 3);
        (l.gdt, l.idt, l.tss) = (cpu.gdtr.base, cpu.idtr.base, cpu.tr.base);
        l.iret_sels = 0;
        if let Some(i) = iret
            && users
            && i.segs.iter().all(|s| s.selector as u32 | 7 <= cpu.gdtr.limit as u32)
        {
            l.iret_sels = i.segs[0].selector as u32 | (i.segs[1].selector as u32) << 16;
            l.iret_descs = i.descs;
        }
        let sse = cpu.cr0 & (cr0::TS | cr0::EM) == 0 && cpu.cr4 & cr4::OSFXSR != 0;
        l.sse_ok = sse as u32;
        l.sse_fp_ok = (sse && afp && cpu.mxcsr & 0x1f80 == 0x1f80) as u32;
    }

    pub(super) fn store_long(&mut self, cpu: &mut Cpu) {
        let s = self.state();
        cpu.regs = s.long.regs;
        cpu.eip = s.long.rip;
        cpu.xmm = s.long.xmm;
        let own = flags::ARITH | flags::IF | flags::DF;
        cpu.eflags = s.merge_eflags(cpu.eflags) & own | s.eflags_rest;
        let (if_flag, df) = (s.if_flag != 0, s.df != 0);
        cpu.set_flag(flags::IF, if_flag);
        cpu.set_flag(flags::DF, df);
        cpu.tsc = s.tsc_last;
        cpu.mxcsr = s.mxcsr | state::mxcsr_flags(s.fpsr);
        s.fpsr = 0;
        store_fpu(s, cpu);
    }

    /// Takes in what translated code and delivered page faults did to the
    /// segment registers and bases.
    pub(super) fn sync_long(&mut self, cpu: &mut Cpu) {
        self.sync_switch(cpu);
        let s = self.state();
        let loaded = std::mem::take(&mut s.seg_loaded);
        if loaded != 0 {
            let sels = [s.es_sel, s.cs_sel, s.ss_sel, s.ds_sel, s.fs_sel, s.gs_sel];
            for seg in (0..6).filter(|&i| loaded & 1 << i != 0) {
                let (sel, d) = (sels[seg] as u16, s.seg_desc[seg]);
                cpu.segs[seg] = if d == 0 { Segment { selector: sel, ..Default::default() } } else { super::segment(sel, d) };
            }
        }
        (cpu.segs[FS].base, cpu.segs[GS].base, cpu.kernel_gs_base) = (s.long.fs_base, s.long.gs_base, s.long.kernel_gs);
    }

    /// Takes in a SYSCALL, SYSRET, IRETQ or page fault that switched CS and SS.
    fn sync_switch(&mut self, cpu: &mut Cpu) {
        let s = self.state();
        s.eip = s.long.rip as u32;
        let user = s.user != 0;
        let how = std::mem::take(&mut s.long.switched);
        match how {
            0 => return,
            switched::IRETQ => {
                let i = self.iret.expect("IRETQ needs what the interpreter saw");
                (cpu.segs[CS], cpu.segs[SS]) = (i.segs[0], i.segs[1]);
                return;
            }
            _ => {}
        }
        let star = cpu.msrs.read(cpu.model, msr::STAR).unwrap_or(0);
        let flat = attr::P | attr::S | attr::RW | attr::ACCESSED | attr::G;
        let ([cs, ss], dpl) = (star_selectors(star, user), if user { 3 << 5 } else { 0 });
        cpu.segs[CS] = Segment { selector: cs, attr: flat | attr::CODE | attr::L | dpl, base: 0, limit: 0xffff_ffff };
        cpu.segs[SS] = Segment { selector: ss, attr: flat | attr::DB | dpl, base: 0, limit: 0xffff_ffff };
        if how == switched::FAULT {
            cpu.segs[SS] = Segment::default();
        }
    }

    /// Points both halves of the address space at the tree for `r`.
    pub(super) fn set_long_root(&mut self, r: usize) {
        if r != self.root {
            self.root = r;
            let (low, high) = (self.ttbr0(r), self.ttbr1(r));
            self.vcpu.set_sys_reg(sysreg::TTBR0_EL1, low).expect("TTBR0 write");
            self.vcpu.set_sys_reg(sysreg::TTBR1_EL1, high).expect("TTBR1 write");
        }
        self.state().user = r as u32;
        self.set_tags();
    }

    pub(super) fn ttbr1(&self, r: usize) -> u64 {
        layout::ipa(self.cpu) + (layout::LONG_TOP[r] + 0x1000) as u64
    }

    /// Gives the dispatcher the tags and key bits for the current mode and epochs.
    pub(super) fn set_tags(&mut self) {
        let code32 = self.key_ctx & KEY_CODE32 != 0;
        let s = self.state();
        let user = s.user != 0;
        let mode = if user { TAG_USER } else { 0 } | if code32 { TAG_CODE32 } else { 0 };
        s.long.tag_v = mode | (s.vepoch as u64) << TAG_EPOCH;
        s.long.tag_g = mode | TAG_GLOBAL | (s.gepoch as u64) << TAG_EPOCH;
        s.long.key_mode = if user { KEY_USER } else { 0 } | if code32 { KEY_CODE32 } else { 0 };
        s.long.top = s.long.tops[user as usize];
    }

    /// The highest epoch before they start over.
    pub(super) fn long_epochs_spent(epoch: u32) -> bool {
        epoch >= EPOCHS
    }

    pub(super) fn long_key(&mut self, phys: u32, rip: u64, user: bool) -> u64 {
        let id = self.pages.id(rip & !0xfff);
        phys as u64 | if user { KEY_USER } else { 0 } | self.key_ctx | (id as u64) << KEY_PAGE
    }

    pub(super) fn long_key_rip(&self, key: u64) -> u64 {
        self.pages.rips[(key >> KEY_PAGE) as usize] | key & 0xfff
    }

    /// The key the dispatcher computes for the block, and where its entry is.
    fn long_entry(&self, key: u64) -> (u64, u64, usize) {
        let (short, rip) = (key & ((1 << KEY_PAGE) - 1), self.long_key_rip(key));
        (short, rip, super::bucket(rip ^ short << HASH_SHIFT))
    }

    pub(super) fn insert_long(&mut self, key: u64, va: u64) {
        let (short, rip, at) = self.long_entry(key);
        let m = self.mem.as_mut_slice();
        for (i, v) in [short, rip, va].into_iter().enumerate() {
            m[at + 8 * i..at + 8 * i + 8].copy_from_slice(&v.to_le_bytes());
        }
    }

    pub(super) fn clear_long(&mut self, key: u64) {
        let (short, rip, at) = self.long_entry(key);
        let slot = &mut self.mem.as_mut_slice()[at..at + 32];
        let word = |i: usize| u64::from_le_bytes(slot[8 * i..8 * i + 8].try_into().unwrap());
        if word(0) == short && word(1) == rip {
            slot.fill(0xff);
        }
    }

    pub(super) fn forget_pages(&mut self) {
        self.pages = Pages::default();
    }

    pub(super) fn translate_long<B: Bus>(&mut self, cpu: &mut Cpu, bus: &mut B, rip: u64, phys: u32, user: bool) {
        if self.pages.rips.len() >= MAX_PAGES {
            self.reset_code_cache();
        }
        self.make_room(BLOCK_BYTES);
        let key = self.long_key(phys, rip, user);
        if self.interp_profile.is_some() {
            *self.translated_at.entry(rip as u32).or_default() += 1;
        }
        let page = phys & !0xfff;
        let self_check = self.self_check.contains(&page);
        if !self_check {
            self.claim(page);
        }
        let block_va = self.space.va(self.cache.next());
        let lin_page = rip & !0xfff;
        let next_lin = lin_page.wrapping_add(0x1000);
        let mut next_phys: Option<Option<u32>> = None;
        let isa = cpu.model.isa();
        let entries = self.near_entries();
        let params = Params {
            rip,
            isa,
            block_va,
            rt_va: self.space.runtime_va(),
            rt: &entries,
            chain: !self.verify,
            user,
            code64: self.key_ctx & KEY_CODE32 == 0,
            self_check,
        };
        let compiled = compile(&params, |a| match a & !0xfff {
            p if p == lin_page => Some(bus.read8(page | (a & 0xfff) as u32)),
            p if p == next_lin && canonical(p) => {
                let p = *next_phys.get_or_insert_with(|| probe_code(cpu, bus, next_lin));
                p.map(|p| bus.read8(p | (a & 0xfff) as u32))
            }
            _ => None,
        });
        let bytes = compiled.code.len() * 4;
        if self.make_room(bytes) {
            return self.translate_long(cpu, bus, rip, phys, user);
        }
        let code_off = self.cache.next();
        let site = self.cache.site(code_off);
        self.mem.write_words(code_off, &compiled.code);
        self.code_changed(code_off, bytes);
        self.cache.put(bytes, key);
        self.link_chains(key, block_va, page, user, &compiled.chains);
        let trusted = compiled.unverifiable || self.verify_seg_only;
        if !self.verify || trusted {
            self.insert_lookup(key, block_va);
        }
        if compiled.retry {
            self.retry.insert(key);
        }
        self.stats.blocks += 1;
        self.stats.translated_insns += compiled.insns as u64;
        let info = BlockInfo {
            va: block_va,
            site,
            boundaries: compiled.boundaries.into(),
            insns: compiled.insns as u32,
            interp_after: compiled.interp_after.map(|n| n as u32),
            x87: Box::default(),
            stubs: compiled.stubs.into(),
            verified: if trusted { VERIFY_RUNS } else { 0 },
            chains: compiled.chains.into(),
            returns: Box::default(),
            counters: None,
            tier2: false,
            x87_entry: None,
            source: None,
        };
        self.blocks.insert(key, Box::new(info));
        if !self_check {
            self.add_code_page(bus, key, phys);
        }
    }

    /// Where to go on when the block cannot at `pc`, in an instruction of a
    /// window of `translate::long::x87`.
    pub(super) fn window_stub(&self, pc: u64) -> Option<u64> {
        let (_, b) = self.block_at(pc)?;
        let word = ((pc - b.va) / 4) as u32;
        let &(start, _) = b.boundaries.iter().rev().find(|(w, _)| *w <= word)?;
        b.stubs.iter().find(|s| s.0 == start).map(|s| b.va + 4 * s.1 as u64)
    }

    /// Makes the VM go on at the stub for a fault at `elr`, if there is one.
    pub(super) fn leave_window(&mut self, elr: u64) -> bool {
        let Some(stub) = self.window_stub(elr) else { return false };
        self.vcpu.set_sys_reg(sysreg::ELR_EL1, stub).expect("ELR write");
        self.state().resume = state::resume::RETRY;
        true
    }

    /// Reads the guest state out of the vCPU's registers, which stopped in the
    /// middle of a block at `rip`.
    pub(super) fn take_long_regs(&mut self, rip: u64) -> hvf::Result<()> {
        for n in 0..16 {
            let host = crate::runtime::long::guest_reg(n).0 as u32;
            let v = self.vcpu.reg(reg::X0 + host)?;
            let x = self.vcpu.simd_reg(16 + n as u32)?;
            let l = &mut self.state().long;
            (l.regs[n], l.xmm[n]) = (v, x);
        }
        let nzcv = (self.vcpu.reg(reg::CPSR)? & 0xf000_0000) as u32;
        let (icount, pf, af) = (self.vcpu.reg(reg::X0 + 16)?, self.vcpu.reg(reg::X0 + 17)?, self.vcpu.reg(reg::X0 + 18)?);
        let s = self.state();
        (s.nzcv, s.pf_result, s.af_aux, s.icount) = (nzcv, pf as u32, af as u32, icount);
        s.long.rip = rip;
        Ok(())
    }
}
