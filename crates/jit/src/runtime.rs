//! Code that runs at EL1 inside the VM: exception vectors, the dispatcher and
//! the paths that hand control back to the host.

use std::mem::offset_of;

use a64::{Asm, Cond, Extend, Hidden, Label, Logic, Reg, Shift, Size, Width, ZR, r, sysreg};

pub mod fault;
pub mod long;
mod cr3;
pub mod seg;

use x86::bus::ApicImage;

use crate::layout::{self, Space};
use crate::state::{self, fill, reason, walk};

/// x86 EAX..EDI live in w19..w26 while translated code runs.
pub const fn guest_reg(n: usize) -> Reg {
    Reg(19 + n as u8)
}

pub const PF_RESULT: Reg = Reg(27);
pub const AF_AUX: Reg = Reg(18);
pub const STATE: Reg = Reg(28);
pub const ICOUNT: Reg = Reg(17);
/// The linear page of the running block in flat CPL 3 code, where `moves` says so.
pub const CODE_PAGE: Reg = Reg(29);

/// Whether flat CPL 3 code runs at any linear address, so that one translation
/// serves every mapping of its physical page. QEMU's `CF_PCREL` does the same
/// with an offset it adds to EIP. PCSLOP_JIT_MOVE=off turns it off.
pub fn moves(space: Space) -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // `Space::Full48` has another use for the register.
    space == Space::Low32 && *ON.get_or_init(|| !std::env::var("PCSLOP_JIT_MOVE").is_ok_and(|v| v == "off") && !x86::interp::tracing_any_exec())
}

/// 2^64 / golden ratio, for the block lookup's Fibonacci hash.
pub const HASH_MUL: u64 = 0x9e37_79b9_7f4a_7c15;

/// Offsets (from the start of the runtime region) of entry points that
/// translated code branches to.
#[derive(Clone, Copy, Debug)]
pub struct Entries {
    /// Reloads guest state from `State` and dispatches at `State::eip`.
    pub resume: usize,
    /// Dispatches at the EIP in w0.
    pub dispatch: usize,
    /// Saves guest state and exits with EIP in w0 and the reason in w1.
    pub exit: usize,
    /// Called with BL: rebuilds the 80-bit form of every x87 register held
    /// only as a double, as MMX code needs. Uses x10..x15.
    pub unstale: usize,
    /// Called with BL: x15 = the 8 bytes at linear address x9 read as a
    /// supervisor would, or 0 when they are not present or not in RAM. Uses x16.
    pub desc_read: usize,
    /// See `seg::load`.
    pub load_seg: usize,
    /// Does what `State::ctl` asks for and exits with HVC 2, for the host to
    /// put back x0..x2 from `State::flush_saved`. NZCV stays.
    pub flush: usize,
    /// Other CPUs run at the same time, so read-modify-writes are atomic.
    pub smp: bool,
    pub space: Space,
    /// In long mode, where SYSCALL and SYSRET go with the next RIP in x0.
    pub syscall: usize,
    pub sysret: usize,
    /// IRETQ to CPL 3: RIP in x0 and RFLAGS in x3; RSP and the checks are done.
    pub iret: usize,
    /// Called with BL in long mode with the current RIP in x0: INVLPG of the
    /// address in x7, and MOV CR3 of the value there. Both use x1 to x6 and
    /// leave for the interpreter instead of returning when they have to.
    /// For MOV CR3 in 32-bit code see `cr3::load`.
    pub invlpg: usize,
    pub write_cr3: usize,
    /// Called with BL in 32-bit code, see `fault::int`.
    pub int: usize,
}

/// Words of each of `Entries::far_jumps`.
const FAR_JUMP: usize = 4;

impl Entries {
    /// The entries translated code branches to, and a register each leaves its callers.
    fn used_by_blocks(&mut self) -> [(&mut usize, Reg); 11] {
        [
            (&mut self.dispatch, Reg(30)),
            (&mut self.exit, Reg(30)),
            (&mut self.syscall, Reg(30)),
            (&mut self.sysret, Reg(30)),
            (&mut self.iret, Reg(30)),
            (&mut self.unstale, Reg(15)),
            (&mut self.desc_read, Reg(16)),
            (&mut self.load_seg, Reg(16)),
            (&mut self.invlpg, Reg(1)),
            (&mut self.write_cr3, Reg(1)),
            (&mut self.int, Reg(16)),
        ]
    }

    /// Code for offset `at` that jumps to the entries from out of a branch's reach.
    pub fn far_jumps(mut self, at: usize) -> Vec<u32> {
        let mut a = Asm::new();
        for (i, (entry, tmp)) in self.used_by_blocks().into_iter().enumerate() {
            let pc = at + 4 * FAR_JUMP * i;
            a.adrp_offset(tmp, (*entry >> 12) as i64 - (pc >> 12) as i64);
            a.add_imm(Size::X, tmp, tmp, *entry as u32 & 0xfff);
            a.br(tmp);
            a.nop();
        }
        a.finish()
    }

    /// The entries as `far_jumps` at offset `at` has them.
    pub fn moved_to(mut self, at: usize) -> Entries {
        for (i, (entry, _)) in self.used_by_blocks().into_iter().enumerate() {
            *entry = at + 4 * FAR_JUMP * i;
        }
        self
    }
}

/// Where `STATE` and `STATE_FAR` point in `Space::Full48`, as offsets in the state.
pub const STATE_AT: i32 = 256;
pub const STATE_FAR_AT: i32 = 768;
pub const STATE_FAR: Reg = Reg(29);

/// An assembler for code that runs in `space`. It turns accesses through
/// `STATE` into ones PAN lets through. x30 is free for it anywhere, since a
/// fill clobbers it at any guest access.
pub fn asm(space: Space) -> Asm {
    Asm::with_hidden(match space {
        Space::Low32 => None,
        Space::Full48 => Some(Hidden { base: STATE, base_at: STATE_AT, far: STATE_FAR, far_at: STATE_FAR_AT, tmp: Reg(30) }),
    })
}

/// Writes `new` where `[at]` still holds `old`, or branches to `changed`.
/// Clobbers `t`.
fn replace(a: &mut Asm, at: Reg, old: Reg, new: Reg, t: Reg, changed: Label) {
    a.mov(Size::W, t, old);
    a.casal(Width::W, t, new, at);
    a.eor(Size::W, t, t, old);
    a.cbnz(Size::W, t, changed);
}

/// Does what `State::ctl` asks for. Clobbers x0..x2; NZCV stays.
fn ctl_maintenance(a: &mut Asm) {
    let done = a.label();
    let no_all = a.label();
    let no_page = a.label();
    let no_ic = a.label();
    a.ldr(Width::W, r(1), STATE, state::CTL as i32);
    a.cbz(Size::W, r(1), done);
    a.tbz(r(1), 0, no_all);
    a.tlbi_vmalle1();
    a.bind(no_all);
    a.tbz(r(1), 2, no_page);
    a.ldr(Width::X, r(2), STATE, state::TLBI_PAGE as i32);
    a.tlbi_vaae1(r(2));
    a.bind(no_page);
    a.dsb(0xb);
    let (no_lines, line) = (a.label(), a.label());
    a.tbz(r(1), 3, no_lines);
    a.ldr(Width::W, r(0), STATE, state::IC_COUNT as i32);
    // The host may have had `Entries::flush` do all this when a kick stopped it halfway.
    a.cbz(Size::W, r(0), no_lines);
    a.bind(line);
    a.sub_imm(Size::W, r(0), r(0), 1);
    a.add_shift(Size::X, r(2), STATE, r(0), Shift::Lsl, 3);
    a.ldr_at(Width::X, r(2), r(2), state::IC_LINES as i32);
    a.ic_ivau(r(2));
    a.cbnz(Size::W, r(0), line);
    a.str(Width::W, ZR, STATE, state::IC_COUNT as i32);
    a.dsb(0xb);
    a.bind(no_lines);
    a.tbz(r(1), 1, no_ic);
    a.ic_iallu();
    a.dsb(0xb);
    a.bind(no_ic);
    a.isb();
    a.str(Width::W, ZR, STATE, state::CTL as i32);
    a.bind(done);
}

fn store_guest(a: &mut Asm, nzcv_from_spsr: Option<Reg>) {
    for i in (0..8).step_by(2) {
        a.stp(Size::W, guest_reg(i), guest_reg(i + 1), STATE, (state::REGS + i * 4) as i32);
    }
    match nzcv_from_spsr {
        Some(spsr) => {
            let ok = a.logic_imm(Logic::And, Size::W, r(9), spsr, 0xf000_0000);
            assert!(ok);
        }
        None => a.mrs(r(9), sysreg::NZCV),
    }
    a.str(Width::W, r(9), STATE, state::NZCV as i32);
    a.str(Width::W, PF_RESULT, STATE, state::PF_RESULT as i32);
    a.str(Width::W, AF_AUX, STATE, state::AF_AUX as i32);
    a.str(Width::X, ICOUNT, STATE, state::ICOUNT as i32);
    // After x87 code the live FPSR holds x87 flags; the MXCSR ones are saved.
    let (live, merge) = (a.label(), a.label());
    a.ldr(Width::W, r(9), STATE, state::X87_TAINT as i32);
    a.cbz(Size::W, r(9), live);
    a.ldr(Width::W, r(9), STATE, state::FPSR_SAVED as i32);
    a.str(Width::W, ZR, STATE, state::FPSR_SAVED as i32);
    a.b(merge);
    a.bind(live);
    a.mrs(r(9), sysreg::FPSR);
    a.bind(merge);
    a.ldr(Width::W, r(10), STATE, state::FPSR as i32);
    a.orr(Size::W, r(10), r(10), r(9));
    a.str(Width::W, r(10), STATE, state::FPSR as i32);
    a.msr(sysreg::FPSR, ZR);
}

fn load_guest(a: &mut Asm) {
    for i in (0..8).step_by(2) {
        a.ldp(Size::W, guest_reg(i), guest_reg(i + 1), STATE, (state::REGS + i * 4) as i32);
    }
    a.ldr(Width::W, r(9), STATE, state::NZCV as i32);
    a.msr(sysreg::NZCV, r(9));
    a.ldr(Width::W, PF_RESULT, STATE, state::PF_RESULT as i32);
    a.ldr(Width::W, AF_AUX, STATE, state::AF_AUX as i32);
    a.ldr(Width::X, ICOUNT, STATE, state::ICOUNT as i32);
}

fn save_scratch(a: &mut Asm) {
    for i in (0..18).step_by(2) {
        a.stp(Size::X, r(i as u8), r(i as u8 + 1), STATE, (state::SCRATCH + i * 8) as i32);
    }
}

fn restore_scratch(a: &mut Asm) {
    for i in (0..18).step_by(2) {
        a.ldp(Size::X, r(i as u8), r(i as u8 + 1), STATE, (state::SCRATCH + i * 8) as i32);
    }
}

/// `dst` = `base` | 1 << 33 | GEPOCH << 34, the dispatcher tag of code on a global page.
fn global_tag(a: &mut Asm, dst: Reg, base: Reg) {
    a.ldr(Width::W, r(2), STATE, state::GEPOCH as i32);
    a.logic_shift(Logic::Orr, false, Size::X, dst, base, r(2), Shift::Lsl, 34);
    let ok = a.logic_imm(Logic::Orr, Size::X, dst, dst, 1 << 33);
    assert!(ok);
}

/// x1 = the current shadow tree's leaf for the page of linear address `lin`,
/// or a branch to `absent`. Clobbers x2 and x4.
fn shadow_leaf(a: &mut Asm, space: Space, lin: Reg, absent: Label) {
    a.ldr(Width::X, r(1), STATE, state::SHADOW_ROOT as i32);
    for (shift, bits) in [(30, 2), (21, 9)] {
        a.ubfx(Size::X, r(2), lin, shift, bits);
        a.add_shift(Size::X, r(1), r(1), r(2), Shift::Lsl, 3);
        a.ldr_h(Width::X, r(2), r(1), 0);
        a.tbz(r(2), 0, absent);
        let ok = a.logic_imm(Logic::And, Size::X, r(2), r(2), layout::TABLE_OFFSET);
        assert!(ok);
        a.mov_imm(Size::X, r(4), space.runtime_va());
        a.add(Size::X, r(1), r(2), r(4));
    }
    a.ubfx(Size::X, r(2), lin, 12, 9);
    a.add_shift(Size::X, r(1), r(1), r(2), Shift::Lsl, 3);
    a.ldr_h(Width::X, r(1), r(1), 0);
    a.tbz(r(1), 0, absent);
}

/// What the runtime has to know about the machine.
#[derive(Clone, Copy)]
pub struct Board {
    /// More than one CPU uses the RAM.
    pub smp: bool,
    /// RAM from 0xA0000 to 0xFFFFF is left to the bus.
    pub hole: bool,
}

/// Fills a shadow leaf for the current fault from the x86 page tables; cases
/// for the host branch to `fail` and ones for the guest to `guest`, with
/// x0..x17 saved in `State::scratch`.
fn try_fill(a: &mut Asm, space: Space, fail: Label, guest: fault::Entry, board: Board) {
    let (esr, far, flags, count, leaf, t6, t7, phys_va, ram) = (r(0), r(1), r(3), r(4), r(5), r(6), r(7), r(8), r(9));
    let (pde_va, pde, user, write, eff, pte_va, pte) = (r(10), r(11), r(12), r(13), r(2), r(15), r(16));
    let phys = r(14);
    let logic = |a: &mut Asm, op: Logic, sz: Size, rd: Reg, rn: Reg, imm: u64| {
        let ok = a.logic_imm(op, sz, rd, rn, imm);
        assert!(ok);
    };
    a.mrs(esr, sysreg::ESR_EL1);
    a.ubfx(Size::X, t6, esr, 26, 6);
    a.cmp_imm(Size::W, t6, 0x25);
    a.b_cond(Cond::Ne, fail);
    logic(a, Logic::And, Size::W, t6, esr, 0x3f);
    let kind_ok = a.label();
    a.lsr_imm(Size::W, t7, t6, 2);
    a.cmp_imm(Size::W, t7, 1); // no translation, at any level
    a.b_cond(Cond::Eq, kind_ok);
    a.cmp_imm(Size::W, t6, 0x0f);
    a.b_cond(Cond::Ne, fail);
    a.bind(kind_ok);
    a.mrs(far, sysreg::FAR_EL1);
    a.lsr_imm(Size::X, t6, far, 32);
    a.cbnz(Size::X, t6, fail);
    a.ldr(Width::W, flags, STATE, state::WALK_FLAGS as i32);
    a.tbz(flags, walk::ON.trailing_zeros(), fail);
    a.ldr(Width::W, count, STATE, state::FILL_COUNT as i32);
    a.cmp_imm(Size::W, count, layout::FILL_LOG_ENTRIES as u32);
    a.b_cond(Cond::Hs, fail);

    let (leaf_free, no_table, no_slot) = (a.label(), a.label(), a.label());
    let (was_valid, slot) = (r(30), r(17));
    a.mov(Size::X, was_valid, ZR);
    a.ldr(Width::X, leaf, STATE, state::SHADOW_ROOT as i32);
    for (shift, bits, absent) in [(30, 2, no_slot), (21, 9, no_table)] {
        a.ubfx(Size::X, t6, far, shift, bits);
        a.add_shift(Size::X, slot, leaf, t6, Shift::Lsl, 3);
        a.ldr(Width::X, t7, slot, 0);
        a.tbz(t7, 0, absent);
        logic(a, Logic::And, Size::X, t7, t7, layout::TABLE_OFFSET);
        a.mov_imm(Size::X, t6, space.runtime_va());
        a.add(Size::X, leaf, t7, t6);
    }
    a.ubfx(Size::X, t6, far, 12, 9);
    a.add_shift(Size::X, leaf, leaf, t6, Shift::Lsl, 3);
    a.ldr(Width::X, t7, leaf, 0);
    a.ubfx(Size::X, was_valid, t7, 0, 1);
    a.tbz(t7, 0, leaf_free);
    logic(a, Logic::And, Size::W, t6, esr, 0x3f);
    a.cmp_imm(Size::W, t6, 0x07);
    a.b_cond(Cond::Eq, fail);
    a.tbz(t7, crate::shadow::LEAF_RO.trailing_zeros(), fail);
    a.b(leaf_free);
    // Without a table to take from `layout::regions` this is the host's, but
    // the guest may have to handle the fault first.
    a.bind(no_slot);
    a.mov(Size::X, slot, ZR);
    a.bind(no_table);
    a.mov(Size::X, leaf, ZR);
    a.bind(leaf_free);

    a.mov_imm(Size::X, phys_va, space.phys_va());
    a.ldr(Width::W, ram, STATE, state::RAM_SIZE as i32);
    a.ldr(Width::W, user, STATE, state::USER as i32);
    a.ubfx(Size::X, write, esr, 6, 1);
    a.mov(Size::W, pte, ZR);
    let (pae, have_eff) = (a.label(), a.label());
    a.tbnz(flags, walk::PAE.trailing_zeros(), pae);
    a.ldr(Width::W, t6, STATE, state::WALK_CR3 as i32);
    logic(a, Logic::And, Size::W, t6, t6, 0xffff_f000);
    a.lsr_imm(Size::W, t7, far, 22);
    a.add_shift(Size::W, t6, t6, t7, Shift::Lsl, 2);
    a.subs(Size::W, ZR, t6, ram);
    a.b_cond(Cond::Hs, fail);
    a.addsub_ext(Size::X, false, false, pde_va, phys_va, t6, Extend::Uxtw, 0);
    a.ldr(Width::W, pde, pde_va, 0);
    a.tbz(pde, 0, guest.absent);

    let small = a.label();
    let big = a.label();
    a.tbz(flags, walk::PSE.trailing_zeros(), small);
    a.tbz(pde, 7, small);
    a.mov(Size::W, eff, pde);
    a.b(big);
    a.bind(small);
    logic(a, Logic::And, Size::W, t6, pde, 0xffff_f000);
    a.ubfx(Size::W, t7, far, 12, 10);
    a.add_shift(Size::W, t6, t6, t7, Shift::Lsl, 2);
    a.subs(Size::W, ZR, t6, ram);
    a.b_cond(Cond::Hs, fail);
    a.addsub_ext(Size::X, false, false, pte_va, phys_va, t6, Extend::Uxtw, 0);
    a.ldr(Width::W, pte, pte_va, 0);
    a.tbz(pte, 0, guest.absent);
    a.and(Size::W, eff, pde, pte);
    a.b(have_eff);

    // PAE: 64-bit entries whose high halves must be zero but for XD, as
    // physical addresses have 32 bits; anything else goes to the host.
    a.bind(pae);
    let entry = |a: &mut Asm, va: Reg, dst: Reg| {
        a.subs(Size::W, ZR, t6, ram);
        a.b_cond(Cond::Hs, fail);
        a.addsub_ext(Size::X, false, false, va, phys_va, t6, Extend::Uxtw, 0);
        a.ldr(Width::X, dst, va, 0);
        a.tbz(dst, 0, guest.absent);
        a.ubfx(Size::X, t7, dst, 32, 31);
        a.cbnz(Size::X, t7, fail);
        let no_xd = a.label();
        a.lsr_imm(Size::X, t7, dst, 63);
        a.cbz(Size::X, t7, no_xd);
        a.tbz(flags, walk::NX.trailing_zeros(), fail);
        a.bind(no_xd);
    };
    a.ldr(Width::W, t6, STATE, state::WALK_CR3 as i32);
    a.lsr_imm(Size::W, t7, far, 30);
    a.add_shift(Size::W, t6, t6, t7, Shift::Lsl, 3);
    entry(a, pte_va, eff);
    a.lsr_imm(Size::X, t7, eff, 63);
    a.cbnz(Size::X, t7, fail);
    for reserved in [0x1e0, 0x6] {
        logic(a, Logic::And, Size::W, t7, eff, reserved);
        a.cbnz(Size::W, t7, fail);
    }
    logic(a, Logic::And, Size::W, t6, eff, 0xffff_f000);
    a.ubfx(Size::W, t7, far, 21, 9);
    a.add_shift(Size::W, t6, t6, t7, Shift::Lsl, 3);
    entry(a, pde_va, pde);
    let pae_small = a.label();
    a.tbz(pde, 7, pae_small);
    logic(a, Logic::And, Size::W, t7, pde, 0x1f_e000);
    a.cbnz(Size::W, t7, fail);
    a.mov(Size::W, eff, pde);
    a.b(have_eff);
    a.bind(pae_small);
    logic(a, Logic::And, Size::W, t6, pde, 0xffff_f000);
    a.ubfx(Size::W, t7, far, 12, 9);
    a.add_shift(Size::W, t6, t6, t7, Shift::Lsl, 3);
    entry(a, pte_va, pte);
    a.and(Size::W, eff, pde, pte);
    a.bind(big);
    a.bind(have_eff);

    let kernel = a.label();
    let perm_ok = a.label();
    a.cbz(Size::W, user, kernel);
    a.tbz(eff, 2, guest.denied);
    a.cbz(Size::X, write, perm_ok);
    a.tbz(eff, 1, guest.denied);
    a.b(perm_ok);
    a.bind(kernel);
    a.cbz(Size::X, write, perm_ok);
    a.tbz(flags, walk::WP.trailing_zeros(), perm_ok);
    a.tbz(eff, 1, guest.denied);
    a.bind(perm_ok);
    let has_table = a.label();
    a.cbnz(Size::X, leaf, has_table);
    a.cbz(Size::X, slot, fail);
    a.ldr(Width::X, t6, slot, 0);
    a.cmp_imm(Size::X, t6, state::region::AWAY as u32);
    a.b_cond(Cond::Ne, fail);
    a.bind(has_table);

    // Accessed (and Dirty on writes) go into the entry that maps the page, as on x86.
    let is_small = a.label();
    let bits_done = a.label();
    a.cbnz(Size::W, pte, is_small);
    let (pae_big, big_phys) = (a.label(), a.label());
    a.tbnz(flags, walk::PAE.trailing_zeros(), pae_big);
    logic(a, Logic::And, Size::W, phys, pde, 0xffc0_0000);
    a.ubfx(Size::W, t6, far, 12, 10);
    a.b(big_phys);
    a.bind(pae_big);
    logic(a, Logic::And, Size::W, phys, pde, 0xffe0_0000);
    a.ubfx(Size::W, t6, far, 12, 9);
    a.bind(big_phys);
    a.add_shift(Size::W, phys, phys, t6, Shift::Lsl, 12);
    logic(a, Logic::Orr, Size::W, t6, pde, 0x20);
    a.logic_shift(Logic::Orr, false, Size::W, t6, t6, write, Shift::Lsl, 6);
    if board.smp {
        replace(a, pde_va, pde, t6, t7, fail);
    } else {
        a.str(Width::W, t6, pde_va, 0);
    }
    a.mov(Size::W, pde, t6);
    a.ubfx(Size::W, t7, pde, 8, 1);
    a.movz(Size::W, t6, fill::BIG, 0);
    a.b(bits_done);
    a.bind(is_small);
    if board.smp {
        let dir_done = a.label();
        a.tbnz(pde, 5, dir_done);
        logic(a, Logic::Orr, Size::W, t6, pde, 0x20);
        replace(a, pde_va, pde, t6, t7, fail);
        a.mov(Size::W, pde, t6);
        a.bind(dir_done);
        let entry_done = a.label();
        logic(a, Logic::Orr, Size::W, t6, pte, 0x20);
        a.logic_shift(Logic::Orr, false, Size::W, t6, t6, write, Shift::Lsl, 6);
        a.eor(Size::W, t7, t6, pte);
        a.cbz(Size::W, t7, entry_done);
        replace(a, pte_va, pte, t6, t7, fail);
        a.mov(Size::W, pte, t6);
        a.bind(entry_done);
    } else {
        logic(a, Logic::Orr, Size::W, pde, pde, 0x20);
        a.str(Width::W, pde, pde_va, 0);
        logic(a, Logic::Orr, Size::W, pte, pte, 0x20);
        a.logic_shift(Logic::Orr, false, Size::W, pte, pte, write, Shift::Lsl, 6);
        a.str(Width::W, pte, pte_va, 0);
    }
    logic(a, Logic::And, Size::W, phys, pte, 0xffff_f000);
    a.ubfx(Size::W, t7, pte, 8, 1);
    a.mov(Size::W, t6, ZR);
    a.bind(bits_done);
    // t7: x86 G bit, t6: fill flags so far.
    a.ubfx(Size::W, eff, flags, walk::PGE.trailing_zeros(), 1);
    a.and(Size::W, t7, t7, eff);
    a.logic_shift(Logic::Orr, false, Size::W, t6, t6, t7, Shift::Lsl, 1);

    map_leaf(a, space, fail, board, false);
}

/// The rest of a fill, once the walk found that `far` maps to `phys`. `pde`
/// and `pte` are the entries, `pte` 0 for a large page, and `t6` has the
/// `fill` flags so far. In long mode `pde` holds the whole walk's R/W in its
/// bit 1, and x17 whether the page may not be executed.
fn map_leaf(a: &mut Asm, space: Space, fail: Label, board: Board, long: bool) {
    let (far, flags, count, leaf, t6, t7, ram) = (r(1), r(3), r(4), r(5), r(6), r(7), r(9));
    let (pde_va, pde, user, write, eff, phys, pte_va, pte) = (r(10), r(11), r(12), r(13), r(2), r(14), r(15), r(16));
    let was_valid = r(30);
    let logic = |a: &mut Asm, op: Logic, sz: Size, rd: Reg, rn: Reg, imm: u64| {
        let ok = a.logic_imm(op, sz, rd, rn, imm);
        assert!(ok);
    };
    let tlbi = |a: &mut Asm| {
        if long {
            a.ubfx(Size::X, t7, far, 12, 44);
        } else {
            a.lsr_imm(Size::X, t7, far, 12);
        }
        a.tlbi_vaae1(t7);
    };
    a.subs(Size::W, ZR, phys, ram);
    a.b_cond(Cond::Hs, fail);
    if board.hole {
        let not_hole = a.label();
        a.mov_imm(Size::W, t7, 0xa_0000);
        a.subs(Size::W, ZR, phys, t7);
        a.b_cond(Cond::Lo, not_hole);
        a.mov_imm(Size::W, t7, 0x10_0000);
        a.subs(Size::W, ZR, phys, t7);
        a.b_cond(Cond::Lo, fail);
        a.bind(not_hole);
    }

    let (read_only, mapped, writable, write_path) = (a.label(), a.label(), a.label(), a.label());
    let code_page = |a: &mut Asm, code: Label| {
        a.mov_imm(Size::X, t7, space.va(layout::CODE_BITMAP));
        a.lsr_imm(Size::W, eff, phys, 15);
        a.add(Size::X, t7, t7, eff);
        a.ldr(Width::B, t7, t7, 0);
        a.ubfx(Size::W, eff, phys, 12, 3);
        a.lsrv(Size::W, t7, t7, eff);
        a.tbnz(t7, 0, code);
    };
    a.cbnz(Size::X, write, write_path);
    // A read of a page already Dirty and writable maps it writable at once,
    // which saves the write fault that would follow.
    let (small_d, d_known, kernel_rw, rw_ok) = (a.label(), a.label(), a.label(), a.label());
    a.cbnz(Size::W, pte, small_d);
    a.mov(Size::W, t7, pde);
    a.mov(Size::W, eff, pde);
    a.b(d_known);
    a.bind(small_d);
    a.and(Size::W, t7, pde, pte);
    a.mov(Size::W, eff, pte);
    a.bind(d_known);
    a.tbz(eff, 6, read_only);
    a.cbz(Size::W, user, kernel_rw);
    a.tbz(t7, 1, read_only);
    a.b(rw_ok);
    a.bind(kernel_rw);
    a.tbz(flags, walk::WP.trailing_zeros(), rw_ok);
    a.tbz(t7, 1, read_only);
    a.bind(rw_ok);
    code_page(a, read_only);
    a.b(writable);
    a.bind(write_path);
    code_page(a, fail);
    a.bind(writable);
    logic(a, Logic::Orr, Size::W, t6, t6, fill::WRITABLE as u64);
    a.mov_imm(Size::X, t7, crate::shadow::LEAF_ATTRS);
    a.b(mapped);
    a.bind(read_only);
    a.mov_imm(Size::X, t7, crate::shadow::LEAF_ATTRS | crate::shadow::LEAF_RO);
    a.bind(mapped);
    a.orr(Size::X, t7, t7, phys);
    a.ubfx(Size::X, eff, t6, fill::GLOBAL.trailing_zeros(), 1);
    a.logic_shift(Logic::Orr, false, Size::X, t7, t7, eff, Shift::Lsl, crate::shadow::LEAF_GLOBAL.trailing_zeros());
    if long {
        a.logic_shift(Logic::Orr, false, Size::X, t7, t7, r(17), Shift::Lsl, crate::shadow::LEAF_NX.trailing_zeros());
    }
    if !long {
        let desc = write;
        a.mov(Size::X, desc, t7);
        let slot = r(17);
        let fill = cr3::Fill { far, leaf, flags: t6, pde_at: pde_va, pde, pte_at: pte_va, pte, desc, was_valid, slot, user };
        cr3::record(a, space, &fill, fail);
        a.mov(Size::X, t7, desc);
    }
    a.str(Width::X, t7, leaf, 0);

    if long {
        let (global_leaf, overflow, tracked) = (a.label(), a.label(), a.label());
        let (list, n, at) = (r(8), r(9), write);
        a.tbnz(t6, fill::GLOBAL.trailing_zeros(), global_leaf);
        a.add_shift(Size::X, at, STATE, user, Shift::Lsl, 2);
        a.ldr_at(Width::W, n, at, state::NG_COUNT as i32);
        a.cmp_imm(Size::W, n, layout::NONGLOBAL_ENTRIES as u32);
        a.b_cond(Cond::Hs, overflow);
        a.mov_imm(Size::X, eff, space.runtime_va());
        a.sub(Size::X, eff, leaf, eff);
        a.mov_imm(Size::X, list, space.va(layout::NONGLOBAL));
        a.add_shift(Size::X, list, list, user, Shift::Lsl, (layout::NONGLOBAL_ENTRIES * 4).trailing_zeros());
        a.add_shift(Size::X, list, list, n, Shift::Lsl, 2);
        a.str(Width::W, eff, list, 0);
        a.add_imm(Size::W, n, n, 1);
        a.b(tracked);
        a.bind(overflow);
        a.mov_imm(Size::W, n, layout::NONGLOBAL_ENTRIES as u64 + 1);
        a.bind(tracked);
        a.str_at(Width::W, n, at, state::NG_COUNT as i32);
        a.bind(global_leaf);
    }

    a.mov_imm(Size::X, t7, space.va(layout::FILL_LOG));
    a.add_shift(Size::X, t7, t7, count, Shift::Lsl, 5);
    a.mov_imm(Size::X, eff, space.runtime_va());
    a.sub(Size::X, eff, leaf, eff);
    a.str(Width::W, eff, t7, 0);
    a.str(Width::W, far, t7, 4);
    a.orr(Size::W, eff, phys, t6);
    a.ldr(Width::W, t6, STATE, state::USER as i32);
    a.logic_shift(Logic::Orr, false, Size::W, eff, eff, t6, Shift::Lsl, 3);
    a.str(Width::W, eff, t7, 8);
    if board.smp {
        a.mov(Size::W, t6, eff);
    }
    if long {
        a.lsr_imm(Size::X, eff, far, 32);
        a.str(Width::W, eff, t7, 12);
    } else {
        a.str(Width::W, pde, t7, 12);
        a.str(Width::W, pte, t7, 16);
    }
    a.add_imm(Size::W, count, count, 1);
    a.str(Width::W, count, STATE, state::FILL_COUNT as i32);

    if board.smp {
        // Another CPU may have made code of the page since the check above,
        // while the host had this one stopped.
        let (keep, undo) = (a.label(), a.label());
        a.tbz(t6, fill::WRITABLE.trailing_zeros(), keep);
        code_page(a, undo);
        a.b(keep);
        a.bind(undo);
        a.str(Width::X, ZR, leaf, 0);
        a.dsb(0xb);
        tlbi(a);
        a.dsb(0xb);
        a.isb();
        a.b(fail);
        a.bind(keep);
    }

    // Entries that fault are never in the TLB, so a new leaf needs only the
    // barrier; the ERET after it synchronises the context.
    let (stale, done) = (a.label(), a.label());
    a.cbnz(Size::W, was_valid, stale);
    a.dsb(0xa);
    a.b(done);
    a.bind(stale);
    a.dsb(0xb);
    tlbi(a);
    a.dsb(0xb);
    a.isb();
    a.bind(done);
}

/// Serves the CPL 0 accesses on `State::apic_va` that need no other part of the
/// machine from `State::tpr` and `State::apic`; the rest go to `other` with
/// x0..x17 still saved.
fn apic_access(a: &mut Asm, other: Label) {
    const TPR: u32 = 0x8;
    const EOI: u32 = 0xb;
    const ISR: i32 = 0x10;
    let (esr, far, t2, t3, srt, val, t6, t7, image) = (r(0), r(1), r(2), r(3), r(4), r(5), r(6), r(7), r(8));
    let logic = |a: &mut Asm, op: Logic, sz: Size, rd: Reg, rn: Reg, imm: u64| {
        let ok = a.logic_imm(op, sz, rd, rn, imm);
        assert!(ok);
    };
    a.ldr(Width::X, t2, STATE, state::APIC_VA as i32);
    a.cbz(Size::X, t2, other);
    a.mrs(far, sysreg::FAR_EL1);
    logic(a, Logic::And, Size::X, t3, far, !0xfff);
    logic(a, Logic::Orr, Size::X, t3, t3, 1);
    a.cmp(Size::X, t3, t2);
    a.b_cond(Cond::Ne, other);
    // The register's number: its offset in the page over 16.
    let n = t2;
    logic(a, Logic::And, Size::W, t3, far, 0xf);
    a.cbnz(Size::W, t3, other);
    a.ubfx(Size::X, n, far, 4, 8);
    a.cmp_imm(Size::W, n, 64);
    a.b_cond(Cond::Hs, other);
    a.ldr(Width::W, t3, STATE, state::USER as i32);
    a.cbnz(Size::W, t3, other);
    a.mrs(esr, sysreg::ESR_EL1);
    a.ubfx(Size::X, t3, esr, 26, 6);
    a.cmp_imm(Size::W, t3, 0x25);
    a.b_cond(Cond::Ne, other);
    // ESR_EL1.ISV is 0 for these stage 1 faults, so read the instruction:
    // only the 32-bit LDR, STR, LDUR and STUR that translated code emits.
    let plain = a.label();
    a.mrs(t6, sysreg::ELR_EL1);
    a.ldr(Width::W, esr, t6, 0);
    logic(a, Logic::And, Size::W, t3, esr, 0xff80_0000);
    a.mov_imm(Size::W, t7, 0xb900_0000);
    a.cmp(Size::W, t3, t7);
    a.b_cond(Cond::Eq, plain);
    a.mov_imm(Size::W, t3, 0xffa0_0c00);
    a.and(Size::W, t3, esr, t3);
    a.mov_imm(Size::W, t7, 0xb800_0000);
    a.cmp(Size::W, t3, t7);
    a.b_cond(Cond::Ne, other);
    a.bind(plain);
    a.ubfx(Size::X, srt, esr, 0, 5);
    a.mov_imm(Size::X, image, state::APIC as u64);
    a.add(Size::X, image, STATE, image);
    let one_of = |a: &mut Asm, set: u64| {
        a.mov_imm(Size::X, t3, set);
        a.lsrv(Size::X, t3, t3, n);
        a.tbz(t3, 0, other);
    };

    let (write, done, got, high) = (a.label(), a.label(), a.label(), a.label());
    a.tbz(esr, 22, write);
    let have = a.label();
    a.ldr(Width::W, val, STATE, state::TPR as i32);
    a.cmp_imm(Size::W, n, TPR);
    a.b_cond(Cond::Eq, have);
    one_of(a, ApicImage::READABLE);
    a.ldst_reg(true, Width::W, false, false, val, image, n, Extend::Uxtx, true);
    a.bind(have);
    a.cmp_imm(Size::W, srt, 31);
    a.b_cond(Cond::Eq, done);
    a.cmp_imm(Size::W, srt, 18);
    a.b_cond(Cond::Hs, high);
    a.add_shift(Size::X, t6, STATE, srt, Shift::Lsl, 3);
    a.str_at(Width::X, val, t6, state::SCRATCH as i32);
    a.b(done);
    let table = a.label();
    a.bind(high);
    a.adr(t6, table);
    a.sub_imm(Size::W, t7, srt, 18);
    a.add_shift(Size::X, t6, t6, t7, Shift::Lsl, 3);
    a.br(t6);
    a.bind(table);
    for n in 18..31 {
        a.mov(Size::X, Reg(n), val);
        a.b(done);
    }

    let (write_high, write_table) = (a.label(), a.label());
    a.bind(write);
    a.mov(Size::W, val, ZR);
    a.cmp_imm(Size::W, srt, 31);
    a.b_cond(Cond::Eq, got);
    a.cmp_imm(Size::W, srt, 18);
    a.b_cond(Cond::Hs, write_high);
    a.add_shift(Size::X, t6, STATE, srt, Shift::Lsl, 3);
    a.ldr_at(Width::X, val, t6, state::SCRATCH as i32);
    a.b(got);
    a.bind(write_high);
    a.adr(t6, write_table);
    a.sub_imm(Size::W, t7, srt, 18);
    a.add_shift(Size::X, t6, t6, t7, Shift::Lsl, 3);
    a.br(t6);
    a.bind(write_table);
    for n in 18..31 {
        a.mov(Size::X, val, Reg(n));
        a.b(got);
    }
    a.bind(got);
    let (tpr, eoi, timer) = (a.label(), a.label(), a.label());
    a.cmp_imm(Size::W, n, TPR);
    a.b_cond(Cond::Eq, tpr);
    a.cmp_imm(Size::W, n, ApicImage::TIMER_INITIAL as u32);
    a.b_cond(Cond::Eq, timer);
    a.cmp_imm(Size::W, n, EOI);
    a.b_cond(Cond::Eq, eoi);
    one_of(a, ApicImage::SETTLED);
    a.ldst_reg(true, Width::W, false, false, t3, image, n, Extend::Uxtx, true);
    a.cmp(Size::W, t3, val);
    a.b_cond(Cond::Ne, other);
    a.b(done);

    a.bind(eoi);
    a.ldr(Width::W, t3, image, offset_of!(ApicImage, eoi) as i32);
    a.cbz(Size::W, t3, other);
    a.str(Width::W, ZR, image, offset_of!(ApicImage, eoi) as i32);
    a.str(Width::W, t3, STATE, state::APIC_EOI as i32);
    for i in [0, 16] {
        a.stp(Size::X, ZR, ZR, image, 4 * ISR + i);
    }
    a.b(done);

    a.bind(timer);
    a.str(Width::W, val, image, 4 * ApicImage::TIMER_INITIAL as i32);
    a.mrs(t3, sysreg::CNTVCT_EL0);
    a.str(Width::X, t3, image, offset_of!(ApicImage, timer_at) as i32);
    a.b(done);

    a.bind(tpr);
    logic(a, Logic::And, Size::W, val, val, 0xff);
    a.str(Width::W, val, STATE, state::TPR as i32);
    a.ldr(Width::W, t6, STATE, state::TPR_THRESHOLD as i32);
    logic(a, Logic::And, Size::W, t7, val, 0xf0);
    a.cmp(Size::W, t7, t6);
    a.b_cond(Cond::Hs, done);
    a.movz(Size::W, t6, 1, 0);
    a.str(Width::W, t6, STATE, state::PENDING as i32);

    a.bind(done);
    a.ldr(Width::X, t6, STATE, state::TPR_FAST as i32);
    a.add_imm(Size::X, t6, t6, 1);
    a.str(Width::X, t6, STATE, state::TPR_FAST as i32);
    a.mrs(t6, sysreg::ELR_EL1);
    a.add_imm(Size::X, t6, t6, 4);
    a.msr(sysreg::ELR_EL1, t6);
    restore_scratch(a);
    a.eret();
}

/// Builds the vectors and runtime code. The returned words are placed at
/// `layout::VECTORS`; `Entries` offsets are relative to the runtime region.
pub fn build(board: Board, space: Space) -> (Vec<u32>, Entries) {
    let mut a = asm(space);
    let fault = a.label();
    let unexpected = a.label();
    for slot in 0..16 {
        assert_eq!(a.pos() * 4, slot * 0x80);
        a.b(if slot == 4 { fault } else { unexpected });
        while a.pos() * 4 < (slot + 1) * 0x80 {
            a.brk(slot as u16);
        }
    }
    assert_eq!(a.pos() * 4, layout::RUNTIME_CODE);

    let resume = a.label();
    let dispatch = a.label();
    let exit = a.label();
    let miss = a.label();
    let pending = a.label();

    a.bind(resume);
    let resume_pos = a.pos();
    a.pan(false);
    ctl_maintenance(&mut a);
    load_guest(&mut a);
    a.ldr(Width::W, r(0), STATE, state::EIP as i32);
    a.pan(true);

    a.bind(dispatch);
    let dispatch_pos = a.pos();
    a.ldr(Width::W, r(1), STATE, state::PENDING as i32);
    a.cbnz(Size::W, r(1), pending);
    let no_irq = a.label();
    a.ldr(Width::W, r(1), STATE, state::IRQ as i32);
    a.cbz(Size::W, r(1), no_irq);
    a.ldr(Width::W, r(1), STATE, state::IF_FLAG as i32);
    a.cbnz(Size::W, r(1), pending);
    a.bind(no_irq);
    let unlimited = a.label();
    a.ldr(Width::W, r(1), STATE, state::BUDGET as i32);
    a.cbz(Size::W, r(1), unlimited);
    a.sub_imm(Size::W, r(1), r(1), 1);
    a.str(Width::W, r(1), STATE, state::BUDGET as i32);
    a.cbz(Size::W, r(1), pending);
    a.bind(unlimited);
    if moves(space) {
        let ok = a.logic_imm(Logic::And, Size::W, CODE_PAGE, r(0), 0xffff_f000);
        assert!(ok);
    }
    // Tags are EIP | user << 32 | global << 33 | epoch << 34, with `GEPOCH`
    // for code on x86-global pages and `VEPOCH` for the rest.
    let (base, entry, tag_v) = (r(6), r(7), r(3));
    let (translate, not_vepoch) = (a.label(), a.label());
    a.ldr(Width::W, base, STATE, state::USER as i32);
    a.logic_shift(Logic::Orr, false, Size::X, base, r(0), base, Shift::Lsl, 32);
    a.ldr(Width::W, entry, STATE, state::VEPOCH as i32);
    a.logic_shift(Logic::Orr, false, Size::X, tag_v, base, entry, Shift::Lsl, 34);
    a.logic_shift(Logic::Eor, false, Size::W, entry, r(0), r(0), Shift::Lsr, 16);
    let ok = a.logic_imm(Logic::And, Size::W, entry, entry, layout::VLOOKUP_ENTRIES as u64 - 1);
    assert!(ok);
    a.ldr(Width::X, r(2), STATE, state::VLOOKUP as i32);
    a.add_shift(Size::X, entry, r(2), entry, Shift::Lsl, 4);
    a.ldp_h(Size::X, r(4), r(5), entry, 0);
    a.eor(Size::X, r(2), r(4), tag_v);
    a.cbnz(Size::X, r(2), not_vepoch);
    a.br(r(5));
    a.bind(not_vepoch);
    global_tag(&mut a, r(1), base);
    a.eor(Size::X, r(1), r(4), r(1));
    a.cbnz(Size::X, r(1), translate);
    a.br(r(5));
    a.bind(translate);
    let (probe, translated, nonglobal, tagged) = (a.label(), a.label(), a.label(), a.label());
    let (desc_load, desc_done, desc_fail) = (a.label(), a.label(), a.label());
    let lin = r(8);
    a.ldr(Width::W, lin, STATE, state::CS_BASE as i32);
    a.add(Size::W, lin, r(0), lin);
    shadow_leaf(&mut a, space, lin, probe);
    a.b(translated);
    // The code page is not in the shadow tree: a load from it lets the fault
    // handler fill it, or resume at `miss` when the x86 page tables lack it.
    a.bind(probe);
    a.ldr(Width::B, ZR, lin, 0);
    shadow_leaf(&mut a, space, lin, miss);
    a.bind(translated);
    a.tbz(r(1), crate::shadow::LEAF_GLOBAL.trailing_zeros(), nonglobal);
    global_tag(&mut a, base, base);
    a.b(tagged);
    a.bind(nonglobal);
    a.mov(Size::X, base, tag_v);
    a.bind(tagged);
    let ok = a.logic_imm(Logic::And, Size::X, r(1), r(1), 0xffff_f000);
    assert!(ok);
    a.bfxil(Size::X, r(1), lin, 0, 12);
    a.ldr(Width::W, r(2), STATE, state::USER as i32);
    a.logic_shift(Logic::Orr, false, Size::X, r(1), r(1), r(2), Shift::Lsl, 32);
    let (keyed, with_page) = (a.label(), a.label());
    if moves(space) {
        a.cbz(Size::W, r(2), with_page);
        a.ldr(Width::X, r(2), STATE, state::KEY_CTX as i32);
        a.cbz(Size::X, r(2), keyed);
    }
    a.bind(with_page);
    a.ubfx(Size::X, r(2), r(0), 12, 20);
    a.logic_shift(Logic::Orr, false, Size::X, r(1), r(1), r(2), Shift::Lsl, 33);
    a.ldr(Width::X, r(2), STATE, state::KEY_CTX as i32);
    a.orr(Size::X, r(1), r(1), r(2));
    a.bind(keyed);
    a.ldr(Width::X, r(2), STATE, state::LOOKUP as i32);
    a.mov_imm(Size::X, r(3), HASH_MUL);
    a.mul(Size::X, r(3), r(1), r(3));
    a.lsr_imm(Size::X, r(3), r(3), 64 - (layout::LOOKUP_ENTRIES.trailing_zeros() - 1));
    a.add_shift(Size::X, r(2), r(2), r(3), Shift::Lsl, 5);
    let second = a.label();
    a.ldp_h(Size::X, r(4), r(5), r(2), 0);
    a.eor(Size::X, r(4), r(4), r(1));
    a.cbnz(Size::X, r(4), second);
    a.stp_h(Size::X, base, r(5), entry, 0);
    a.br(r(5));
    a.bind(second);
    a.ldp_h(Size::X, r(4), r(5), r(2), 16);
    a.eor(Size::X, r(4), r(4), r(1));
    a.cbnz(Size::X, r(4), miss);
    a.stp_h(Size::X, base, r(5), entry, 0);
    a.br(r(5));

    a.bind(miss);
    a.movz(Size::W, r(1), reason::MISS, 0);
    a.b(exit);
    a.bind(pending);
    a.str(Width::W, ZR, STATE, state::PENDING as i32);
    a.movz(Size::W, r(1), reason::PENDING, 0);

    a.bind(exit);
    let exit_pos = a.pos();
    a.pan(false);
    a.str(Width::W, r(0), STATE, state::EIP as i32);
    a.str(Width::W, r(1), STATE, state::REASON as i32);
    store_guest(&mut a, None);
    // Hypervisor.framework answers HVC itself when x0 reads as an SMCCC fast
    // call it implements (0x8xxxff03 asks for a revision), so x0 must not be guest data.
    a.movz(Size::W, r(0), 0, 0);
    a.hvc(0);
    a.b(resume);

    for (label, why) in [(fault, reason::FAULT), (unexpected, reason::UNEXPECTED)] {
        a.bind(label);
        a.pan(false);
        save_scratch(&mut a);
        if why == reason::FAULT {
            let (slow, fill) = (a.label(), a.label());
            apic_access(&mut a, fill);
            a.bind(fill);
            let guest = fault::Entry::new(&mut a);
            try_fill(&mut a, space, slow, guest, board);
            restore_scratch(&mut a);
            a.eret();
            fault::deliver(&mut a, space, board, guest, probe, dispatch, slow);
            a.bind(slow);
            a.mrs(r(2), sysreg::ELR_EL1);
            let other = a.label();
            a.adr(r(3), desc_load);
            a.cmp(Size::X, r(2), r(3));
            a.b_cond(Cond::Ne, other);
            desc_walk(&mut a, space, desc_done, desc_fail, board.smp);
            a.bind(other);
            let other = a.label();
            a.adr(r(3), probe);
            a.cmp(Size::X, r(2), r(3));
            a.b_cond(Cond::Ne, other);
            a.adr(r(2), miss);
            a.msr(sysreg::ELR_EL1, r(2));
            restore_scratch(&mut a);
            a.eret();
            a.bind(other);
        }
        a.mrs(r(0), sysreg::ESR_EL1);
        a.mrs(r(1), sysreg::FAR_EL1);
        a.mrs(r(2), sysreg::ELR_EL1);
        a.mrs(r(3), sysreg::SPSR_EL1);
        a.stp(Size::X, r(0), r(1), STATE, state::INFO as i32);
        a.stp(Size::X, r(2), r(3), STATE, (state::INFO + 16) as i32);
        a.ldr(Width::X, ICOUNT, STATE, (state::SCRATCH + 8 * ICOUNT.0 as usize) as i32);
        store_guest(&mut a, Some(r(3)));
        a.movz(Size::W, r(1), why, 0);
        a.str(Width::W, r(1), STATE, state::REASON as i32);
        // Hypervisor.framework answers HVC itself when x0 reads as an SMCCC fast
        // call it implements (0x8xxxff03 asks for a revision), so x0 must not be guest data.
        a.movz(Size::W, r(0), 0, 0);
        a.hvc(1);
        ctl_maintenance(&mut a);
        let redispatch = a.label();
        a.ldr(Width::W, r(0), STATE, state::RESUME as i32);
        a.cbnz(Size::W, r(0), redispatch);
        restore_scratch(&mut a);
        a.eret();
        a.bind(redispatch);
        a.adr(r(0), resume);
        a.msr(sysreg::ELR_EL1, r(0));
        a.movz(Size::W, r(0), 0x3c5, 0);
        a.msr(sysreg::SPSR_EL1, r(0));
        a.eret();
    }

    let unstale_pos = a.pos();
    unstale(&mut a);

    // The fill on a fault in the load uses x30; x16 survives it.
    a.assume_pan(true);
    let desc_read = a.label();
    a.bind(desc_read);
    let desc_read_pos = a.pos();
    a.mov(Size::X, r(16), r(30));
    a.bind(desc_load);
    a.ldr(Width::X, r(15), r(9), 0);
    a.bind(desc_done);
    a.ret_to(r(16));
    a.bind(desc_fail);
    a.movz(Size::X, r(15), 0, 0);
    a.ret_to(r(16));

    let load_seg_pos = a.pos();
    seg::load(&mut a, desc_read);

    let write_cr3_pos = a.pos();
    cr3::load(&mut a, space);

    let int_pos = a.pos();
    fault::int(&mut a, space, board, dispatch);

    let flush_pos = a.pos();
    a.pan(false);
    a.stp(Size::X, r(0), r(1), STATE, state::FLUSH_SAVED as i32);
    a.str(Width::X, r(2), STATE, (state::FLUSH_SAVED + 16) as i32);
    ctl_maintenance(&mut a);
    a.pan(true);
    a.movz(Size::W, r(0), 0, 0);
    a.hvc(2);

    let code = a.finish();
    let entries = Entries {
        resume: resume_pos * 4,
        dispatch: dispatch_pos * 4,
        exit: exit_pos * 4,
        unstale: unstale_pos * 4,
        desc_read: desc_read_pos * 4,
        load_seg: load_seg_pos * 4,
        flush: flush_pos * 4,
        smp: board.smp,
        space,
        syscall: 0,
        invlpg: 0,
        write_cr3: write_cr3_pos * 4,
        int: int_pos * 4,
        sysret: 0,
        iret: 0,
    };
    (code, entries)
}

/// Finishes a faulting descriptor read (x9 holds the linear address) at EL1,
/// as the supervisor access it is on x86: walks the x86 page tables, setting
/// Accessed bits, puts the 8 bytes in the saved x15 and resumes at `done`, or
/// at `fail` when they are not present or not in RAM. x0..x17 are saved in
/// `State::scratch`.
fn desc_walk(a: &mut Asm, space: Space, done: Label, fail: Label, smp: bool) {
    let (phys_va, ram, cr4, at, t, entry, lin) = (r(2), r(4), r(3), r(6), r(7), r(8), r(9));
    let logic = |a: &mut Asm, op: Logic, rd: Reg, rn: Reg, imm: u64| {
        let ok = a.logic_imm(op, Size::W, rd, rn, imm);
        assert!(ok);
    };
    let (failed, nopaging, small, have) = (a.label(), a.label(), a.label(), a.label());
    let again = a.label();
    a.bind(again);
    // Marks the entry just read as accessed.
    let accessed = |a: &mut Asm| {
        if smp {
            let (new, tmp, set) = (r(5), r(10), a.label());
            a.tbnz(entry, 5, set);
            logic(a, Logic::Orr, new, entry, 0x20);
            replace(a, t, entry, new, tmp, again);
            a.bind(set);
        } else {
            logic(a, Logic::Orr, entry, entry, 0x20);
            a.str(Width::W, entry, t, 0);
        }
    };
    a.ldr(Width::X, lin, STATE, (state::SCRATCH + 9 * 8) as i32);
    a.mov_imm(Size::X, phys_va, space.phys_va());
    a.ldr(Width::W, ram, STATE, state::RAM_SIZE as i32);
    logic(a, Logic::And, t, lin, 0xfff);
    a.cmp_imm(Size::W, t, 0xff8);
    a.b_cond(Cond::Hi, failed);
    a.ldr(Width::W, t, STATE, state::CR0 as i32);
    a.tbz(t, x86::cpu::cr0::PG.trailing_zeros(), nopaging);
    a.ldr(Width::W, cr4, STATE, state::CR4 as i32);
    a.tbnz(cr4, x86::cpu::cr4::PAE.trailing_zeros(), failed);
    a.ldr(Width::W, at, STATE, state::WALK_CR3 as i32);
    logic(a, Logic::And, at, at, 0xffff_f000);
    a.lsr_imm(Size::W, t, lin, 22);
    a.add_shift(Size::W, at, at, t, Shift::Lsl, 2);
    a.subs(Size::W, ZR, at, ram);
    a.b_cond(Cond::Hs, failed);
    a.addsub_ext(Size::X, false, false, t, phys_va, at, Extend::Uxtw, 0);
    a.ldr(Width::W, entry, t, 0);
    a.tbz(entry, 0, failed);
    accessed(a);
    a.tbz(cr4, x86::cpu::cr4::PSE.trailing_zeros(), small);
    a.tbz(entry, 7, small);
    logic(a, Logic::And, at, entry, 0xffc0_0000);
    a.ubfx(Size::W, t, lin, 0, 22);
    a.orr(Size::W, at, at, t);
    a.b(have);
    a.bind(small);
    logic(a, Logic::And, at, entry, 0xffff_f000);
    a.ubfx(Size::W, t, lin, 12, 10);
    a.add_shift(Size::W, at, at, t, Shift::Lsl, 2);
    a.subs(Size::W, ZR, at, ram);
    a.b_cond(Cond::Hs, failed);
    a.addsub_ext(Size::X, false, false, t, phys_va, at, Extend::Uxtw, 0);
    a.ldr(Width::W, entry, t, 0);
    a.tbz(entry, 0, failed);
    accessed(a);
    logic(a, Logic::And, at, entry, 0xffff_f000);
    a.ubfx(Size::W, t, lin, 0, 12);
    a.orr(Size::W, at, at, t);
    a.b(have);
    a.bind(nopaging);
    a.mov(Size::W, at, lin);
    a.bind(have);
    a.add_imm(Size::W, t, at, 8);
    a.subs(Size::W, ZR, ram, t);
    a.b_cond(Cond::Lo, failed);
    a.addsub_ext(Size::X, false, false, t, phys_va, at, Extend::Uxtw, 0);
    a.ldr(Width::X, entry, t, 0);
    a.str(Width::X, entry, STATE, (state::SCRATCH + 15 * 8) as i32);
    a.adr(t, done);
    a.msr(sysreg::ELR_EL1, t);
    restore_scratch(a);
    a.eret();
    a.bind(failed);
    a.adr(t, fail);
    a.msr(sysreg::ELR_EL1, t);
    restore_scratch(a);
    a.eret();
}

/// Only zeros and normal doubles are ever stale, so the 80-bit form is exact.
fn unstale(a: &mut Asm) {
    let (stale, p, d, m, e, t) = (r(10), r(11), r(12), r(13), r(14), r(15));
    let (top, next, zero, store) = (a.label(), a.label(), a.label(), a.label());
    a.pan(false);
    a.ldr(Width::W, stale, STATE, state::FP80_STALE as i32);
    a.movz(Size::W, p, 0, 0);
    a.bind(top);
    a.lsrv(Size::W, t, stale, p);
    a.tbz(t, 0, next);
    a.add_shift(Size::X, t, STATE, p, Shift::Lsl, 3);
    a.ldr_at(Width::X, d, t, state::FP64 as i32);
    a.ubfx(Size::X, e, d, 52, 11);
    a.cbz(Size::W, e, zero);
    a.lsl_imm(Size::X, m, d, 11);
    let ok = a.logic_imm(Logic::Orr, Size::X, m, m, 1 << 63);
    assert!(ok);
    a.add_imm(Size::W, e, e, 0xc00);
    a.add_imm(Size::W, e, e, 0x3000);
    a.b(store);
    a.bind(zero);
    a.movz(Size::X, m, 0, 0);
    a.bind(store);
    a.lsr_imm(Size::X, d, d, 63);
    a.logic_shift(Logic::Orr, false, Size::W, e, e, d, Shift::Lsl, 15);
    a.str_at(Width::X, m, t, state::MM as i32);
    a.add_shift(Size::X, t, STATE, p, Shift::Lsl, 1);
    a.str_at(Width::H, e, t, state::FSE as i32);
    a.bind(next);
    a.add_imm(Size::W, p, p, 1);
    a.sub_imm(Size::W, t, p, 8);
    a.cbnz(Size::W, t, top);
    a.str(Width::W, ZR, STATE, state::FP80_STALE as i32);
    a.pan(true);
    a.ret();
}
