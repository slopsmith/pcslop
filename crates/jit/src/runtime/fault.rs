//! Delivery of guest page faults and INT n inside the VM. The fill handler comes here
//! once the x86 page tables show that the guest has to handle the fault.
//! Everything is checked before anything the guest can see changes, so any
//! case that is not plain goes to the host as if this code had not run.

use a64::{Asm, Cond, Extend, Label, Logic, Reg, Shift, Size, Width, ZR, r, sysreg};
use x86::cpu::flags;
use x86::interp::vector;

use super::{AF_AUX, Board, CODE_PAGE, ICOUNT, PF_RESULT, STATE, guest_reg, long as rt64};
use crate::layout::{self, Space};
use crate::state::{self, long, site, switched, walk};

const FAR: Reg = r(1);
const EIP: Reg = r(2);
/// `State::walk_flags`.
const FLAGS: Reg = r(3);
const ERROR: Reg = r(4);
const GATE: Reg = r(5);
const SEL: Reg = r(6);
const SP: Reg = r(7);
const PHYS_VA: Reg = r(8);
const RAM: Reg = r(9);
const USER: Reg = r(11);

const SS: u32 = 2;

/// What `walk` takes, and returns: where the runtime sees the byte, the AND
/// of the entries on the way, the last entry and the physical address. It
/// also clobbers x16 and x17.
const LIN: Reg = r(10);
const AT: Reg = r(12);
const PERMS: Reg = r(13);
const LEAF: Reg = r(14);
const PHYS: Reg = r(15);

/// A flat 32-bit segment at DPL 0, accessed, with the bit that is free for software set.
pub const FLAT_CODE: u64 = 0x00df_9b00_0000_ffff;
const FLAT_DATA: u64 = 0x00df_9300_0000_ffff;
const FLAT_CODE64: u64 = 0x00bf_9b00_0000_ffff;

fn logic(a: &mut Asm, op: Logic, sz: Size, rd: Reg, rn: Reg, imm: u64) {
    let ok = a.logic_imm(op, sz, rd, rn, imm);
    assert!(ok, "{imm:#x} is no logical immediate");
}

/// Where the fill handler branches to with ESR, FAR, `State::user` and the
/// kind of access in x0, x1, x12 and x13, and x3, x8 and x9 as above.
#[derive(Clone, Copy)]
pub struct Entry {
    /// An entry on the way is not present.
    pub absent: Label,
    /// The page is there but not for this access.
    pub denied: Label,
}

impl Entry {
    pub fn new(a: &mut Asm) -> Entry {
        Entry { absent: a.label(), denied: a.label() }
    }
}

/// Puts the error code in ERROR, EIP in EIP and `State::user` in USER.
/// Branches to `host` when the instruction is not in `layout::FAULT_SITES`.
fn identify(a: &mut Asm, space: Space, at: Entry, probe: Label, host: Label) {
    let (user, write) = (r(12), r(13));
    let (elr, word, slot, t) = (r(5), r(6), r(7), r(10));
    let (common, translated, known) = (a.label(), a.label(), a.label());
    a.bind(at.absent);
    a.movz(Size::W, ERROR, 0, 0);
    a.b(common);
    a.bind(at.denied);
    a.movz(Size::W, ERROR, 1, 0);
    a.bind(common);
    a.ldr(Width::W, t, STATE, state::PF_IN_VM as i32);
    a.cbz(Size::W, t, host);
    a.mov(Size::W, USER, user);
    a.logic_shift(Logic::Orr, false, Size::W, ERROR, ERROR, write, Shift::Lsl, 1);
    a.logic_shift(Logic::Orr, false, Size::W, ERROR, ERROR, user, Shift::Lsl, 2);

    a.mrs(elr, sysreg::ELR_EL1);
    a.adr(t, probe);
    a.cmp(Size::X, elr, t);
    a.b_cond(Cond::Ne, translated);
    // The dispatcher looked for the code at the address in x0.
    a.ldr(Width::X, EIP, STATE, state::SCRATCH as i32);
    a.ubfx(Size::W, t, FLAGS, walk::NX.trailing_zeros(), 1);
    a.ubfx(Size::W, slot, FLAGS, walk::PAE.trailing_zeros(), 1);
    a.and(Size::W, t, t, slot);
    a.logic_shift(Logic::Orr, false, Size::W, ERROR, ERROR, t, Shift::Lsl, 4);
    a.b(known);

    a.bind(translated);
    a.mov_imm(Size::X, t, space.runtime_va());
    a.sub(Size::X, word, elr, t);
    a.lsr_imm(Size::X, word, word, 2);
    logic(a, Logic::And, Size::X, slot, word, layout::FAULT_SITE_ENTRIES as u64 - 1);
    a.mov_imm(Size::X, t, space.va(layout::FAULT_SITES));
    a.add_shift(Size::X, slot, t, slot, Shift::Lsl, 4);
    a.ldr(Width::W, t, slot, site::WORD);
    a.cmp(Size::X, t, word);
    a.b_cond(Cond::Ne, host);
    a.ldr(Width::W, t, slot, site::ERROR);
    a.orr(Size::W, ERROR, ERROR, t);
    a.ldr(Width::X, EIP, slot, site::EIP);
    if super::moves(space) {
        a.tbz(EIP, site::ON_PAGE.trailing_zeros(), known);
        a.add(Size::W, EIP, EIP, CODE_PAGE);
    }
    a.bind(known);
}

/// Goes to `host` if `bytes` bytes at `LIN` do not end on their page.
fn within_page(a: &mut Asm, bytes: u32, host: Label) {
    let t = r(16);
    logic(a, Logic::And, Size::W, t, LIN, 0xfff);
    a.cmp_imm(Size::W, t, 0x1000 - bytes);
    a.b_cond(Cond::Hi, host);
}

/// Goes to `code` if the page of PHYS holds translated code.
fn check_code(a: &mut Asm, space: Space, code: Label) {
    let (t, bit) = (r(16), r(17));
    a.mov_imm(Size::X, t, space.va(layout::CODE_BITMAP));
    a.lsr_imm(Size::W, bit, PHYS, 15);
    a.ldst_reg(true, Width::B, false, false, t, t, bit, Extend::Uxtw, false);
    a.ubfx(Size::W, bit, PHYS, 12, 3);
    a.lsrv(Size::W, t, t, bit);
    a.tbnz(t, 0, code);
}

/// `rd` = CF, PF, AF, ZF, SF, OF, IF and DF where EFLAGS has them, with the
/// arithmetic ones as they were at the fault, and `State::eflags_rest`.
fn eflags(a: &mut Asm, rd: Reg, t: Reg, pf_result: Reg) {
    a.mrs(t, sysreg::SPSR_EL1);
    logic(a, Logic::And, Size::X, t, t, 0xf000_0000);
    a.msr(sysreg::NZCV, t);
    a.ldr(Width::W, rd, STATE, state::EFLAGS_REST as i32);
    for (c, bit) in [(Cond::Lo, 0), (Cond::Eq, 6), (Cond::Mi, 7), (Cond::Vs, 11)] {
        a.cset(Size::W, t, c);
        a.logic_shift(Logic::Orr, false, Size::W, rd, rd, t, Shift::Lsl, bit);
    }
    for (at, bit) in [(state::IF_FLAG, 9), (state::DF, 10)] {
        a.ldr(Width::W, t, STATE, at as i32);
        a.logic_shift(Logic::Orr, false, Size::W, rd, rd, t, Shift::Lsl, bit);
    }
    a.ubfx(Size::W, t, pf_result, 0, 8);
    for sh in [4, 2, 1] {
        a.logic_shift(Logic::Eor, false, Size::W, t, t, t, Shift::Lsr, sh);
    }
    logic(a, Logic::And, Size::W, t, t, 1);
    logic(a, Logic::Eor, Size::W, t, t, 1);
    a.logic_shift(Logic::Orr, false, Size::W, rd, rd, t, Shift::Lsl, 2);
    logic(a, Logic::And, Size::W, t, AF_AUX, flags::AF as u64);
    a.orr(Size::W, rd, rd, t);
}

/// Goes to `host` unless a supervisor may write what `walk` found, the page
/// is marked dirty, and no translated code would have to notice.
fn check_writable(a: &mut Asm, space: Space, host: Label) {
    let no_wp = a.label();
    a.tbz(LEAF, 6, host);
    a.tbz(FLAGS, walk::WP.trailing_zeros(), no_wp);
    a.tbz(PERMS, 1, host);
    a.bind(no_wp);
    check_code(a, space, host);
}

/// Clears IF for an interrupt gate, and the flags every gate clears.
fn enter_flags(a: &mut Asm, t: Reg) {
    let trap = a.label();
    a.tbnz(GATE, 40, trap);
    a.str(Width::W, ZR, STATE, state::IF_FLAG as i32);
    a.bind(trap);
    a.ldr(Width::W, t, STATE, state::EFLAGS_REST as i32);
    for bits in [flags::TF, flags::NT, flags::VM | flags::RF] {
        logic(a, Logic::And, Size::W, t, t, !(bits as u64) & 0xffff_ffff);
    }
    a.str(Width::W, t, STATE, state::EFLAGS_REST as i32);
}

/// Adds one to the 64-bit counter at `at` in the state.
fn count(a: &mut Asm, at: usize, t: Reg) {
    a.ldr(Width::X, t, STATE, at as i32);
    a.add_imm(Size::X, t, t, 1);
    a.str(Width::X, t, STATE, at as i32);
}

/// GATE = the first half of the `size`-byte gate at `LIN`, or `host` unless it
/// is a present 32- or 64-bit interrupt or trap gate.
fn read_gate(a: &mut Asm, size: u32, walk: Label, host: Label) {
    let (t, mask) = (r(16), r(17));
    within_page(a, size, host);
    a.bl(walk);
    a.ldr(Width::X, GATE, AT, 0);
    a.ubfx(Size::X, t, GATE, 40, 8);
    a.movz(Size::W, mask, 0x9e, 0);
    a.and(Size::W, t, t, mask);
    a.cmp_imm(Size::W, t, 0x8e);
    a.b_cond(Cond::Ne, host);
    a.ubfx(Size::X, SEL, GATE, 16, 16);
    logic(a, Logic::And, Size::W, SEL, SEL, 0xfffc);
    a.tbnz(SEL, 2, host);
    a.cbz(Size::W, SEL, host);
}

/// Goes to `host` unless `desc`, whose bit for software is set here, is `want`.
fn check_descriptor(a: &mut Asm, desc: Reg, want: u64, host: Label) {
    let t = r(17);
    logic(a, Logic::Orr, Size::X, desc, desc, 1 << 52);
    a.mov_imm(Size::X, t, want);
    a.cmp(Size::X, desc, t);
    a.b_cond(Cond::Ne, host);
}

/// Delivers the fault to a 32-bit kernel.
pub fn deliver(a: &mut Asm, space: Space, board: Board, at: Entry, probe: Label, dispatch: Label, host: Label) {
    let (t, walk) = (r(16), a.label());
    identify(a, space, at, probe, host);
    a.ldr(Width::X, t, STATE, state::KEY_CTX as i32);
    a.cbnz(Size::X, t, host);
    a.ldr(Width::W, LIN, STATE, state::IDT_BASE as i32);
    a.add_imm(Size::W, LIN, LIN, vector::PF as u32 * 8);
    read_gate(a, 8, walk, host);
    enter_kernel(a, space, board.smp, true, walk, dispatch, host);
    a.assume_pan(false);
    walk_tables(a, walk, host, board.hole);
}

/// `Entries::int`: INT of the vector in w1, with the EIP after it in w2, in
/// 32-bit code. Returns when it is up to the interpreter.
pub fn int(a: &mut Asm, space: Space, board: Board, dispatch: Label) {
    let (vector, t, t2) = (r(1), r(16), r(17));
    let (host, walk, from_kernel) = (a.label(), a.label(), a.label());
    let saved = |r: Reg| (state::SCRATCH + 8 * r.0 as usize) as i32;
    a.assume_pan(true);
    a.pan(false);
    a.str(Width::X, ICOUNT, STATE, saved(ICOUNT));
    a.str(Width::X, r(30), STATE, saved(r(0)));
    a.mrs(t, sysreg::NZCV);
    a.msr(sysreg::SPSR_EL1, t);

    a.ldr(Width::W, t, STATE, state::PF_IN_VM as i32);
    a.cbz(Size::W, t, host);
    a.ldr(Width::X, t, STATE, state::KEY_CTX as i32);
    a.cbnz(Size::X, t, host);
    a.ldr(Width::W, FLAGS, STATE, state::WALK_FLAGS as i32);
    a.tbz(FLAGS, walk::ON.trailing_zeros(), host);
    a.mov_imm(Size::X, PHYS_VA, space.phys_va());
    a.ldr(Width::W, RAM, STATE, state::RAM_SIZE as i32);
    a.ldr(Width::W, USER, STATE, state::USER as i32);

    a.lsl_imm(Size::W, t, vector, 3);
    a.ldr(Width::W, LIN, STATE, state::IDT_BASE as i32);
    a.add(Size::W, LIN, LIN, t);
    a.add_imm(Size::W, t, t, 7);
    a.ldr(Width::W, t2, STATE, state::IDT_LIMIT as i32);
    a.cmp(Size::W, t, t2);
    a.b_cond(Cond::Hi, host);
    read_gate(a, 8, walk, host);
    a.cbz(Size::W, USER, from_kernel);
    a.ubfx(Size::X, t, GATE, 45, 2);
    a.cmp_imm(Size::W, t, 3);
    a.b_cond(Cond::Ne, host);
    a.bind(from_kernel);
    enter_kernel(a, space, board.smp, false, walk, dispatch, host);

    a.assume_pan(false);
    a.bind(host);
    a.ldr(Width::X, ICOUNT, STATE, saved(ICOUNT));
    a.ldr(Width::X, r(30), STATE, saved(r(0)));
    a.mrs(t, sysreg::SPSR_EL1);
    a.msr(sysreg::NZCV, t);
    a.pan(true);
    a.ret();
    a.assume_pan(false);
    walk_tables(a, walk, host, board.hole);
}

/// Goes through GATE from EIP, with the page fault of ERROR and FAR if `fault`.
/// The kernel's code segment and stack segment must be flat, as the host
/// assumes when they change here (see `Jit::sync_mode`).
fn enter_kernel(a: &mut Asm, space: Space, smp: bool, fault: bool, walk: Label, dispatch: Label, host: Label) {
    let (t, t2, size) = (r(16), r(17), r(0));
    let esp = guest_reg(4);
    let code_bytes = if fault { 4 } else { 0 };
    a.add_imm(Size::W, t, SEL, 15);
    a.ldr(Width::W, t2, STATE, state::GDT_LIMIT as i32);
    a.cmp(Size::W, t, t2);
    a.b_cond(Cond::Hi, host);
    a.ldr(Width::W, LIN, STATE, state::GDT_BASE as i32);
    a.add(Size::W, LIN, LIN, SEL);
    within_page(a, 16, host);
    a.bl(walk);
    let (code, data) = (r(13), r(14));
    a.ldp(Size::X, code, data, AT, 0);
    check_descriptor(a, code, FLAT_CODE, host);

    let (same_stack, have_stack) = (a.label(), a.label());
    a.cbz(Size::W, USER, same_stack);
    check_descriptor(a, data, FLAT_DATA, host);
    a.ldr(Width::W, LIN, STATE, state::TSS_BASE as i32);
    a.add_imm(Size::W, LIN, LIN, 4);
    within_page(a, 8, host);
    a.bl(walk);
    a.ldp(Size::W, SP, t, AT, 0);
    a.uxth(t, t);
    a.sub_imm(Size::W, t, t, 8);
    a.cmp(Size::W, t, SEL);
    a.b_cond(Cond::Ne, host);
    a.movz(Size::W, size, 20 + code_bytes, 0);
    a.b(have_stack);
    a.bind(same_stack);
    a.mov(Size::W, SP, esp);
    a.movz(Size::W, size, 12 + code_bytes, 0);
    a.bind(have_stack);
    a.sub(Size::W, SP, SP, size);
    logic(a, Logic::And, Size::W, t, SP, 0xfff);
    a.add(Size::W, t, t, size);
    a.cmp_imm(Size::W, t, 0x1000);
    a.b_cond(Cond::Hi, host);
    a.mov(Size::W, LIN, SP);
    a.bl(walk);
    check_writable(a, space, host);

    let stored = a.label();
    eflags(a, t, t2, PF_RESULT);
    if fault {
        a.str(Width::W, ERROR, AT, 0);
        a.add_imm(Size::X, AT, AT, 4);
    }
    a.ldr(Width::W, t2, STATE, state::CS_SEL as i32);
    a.stp(Size::W, EIP, t2, AT, 0);
    a.str(Width::W, t, AT, 8);
    a.cbz(Size::W, USER, stored);
    a.ldr(Width::W, t2, STATE, state::SS_SEL as i32);
    a.stp(Size::W, esp, t2, AT, 12);
    a.bind(stored);
    if smp {
        // Another CPU may have made code of the page since the check. The
        // host then writes the same frame again, and its write is noticed.
        a.dmb(0xb);
        check_code(a, space, host);
    }

    let entered = a.label();
    a.mov(Size::W, esp, SP);
    enter_flags(a, t);
    if fault {
        a.str(Width::W, FAR, STATE, state::CR2 as i32);
        count(a, state::PF_DELIVERED, t);
    } else {
        count(a, state::SYSCALLS, t);
    }
    a.str(Width::W, SEL, STATE, state::CS_SEL as i32);
    a.cbz(Size::W, USER, entered);
    a.add_imm(Size::W, t, SEL, 8);
    a.str(Width::W, t, STATE, state::SS_SEL as i32);
    a.str(Width::W, ZR, STATE, state::USER as i32);
    a.ldr(Width::X, t, STATE, state::TTBR0 as i32);
    a.msr(sysreg::TTBR0_EL1, t);
    a.isb();
    a.ldr(Width::X, t, STATE, state::ROOTS as i32);
    a.str(Width::X, t, STATE, state::SHADOW_ROOT as i32);
    a.ldr(Width::W, t, STATE, state::SEG_LOADED as i32);
    logic(a, Logic::And, Size::W, t, t, !(1 << SS) & 0xffff_ffff);
    a.str(Width::W, t, STATE, state::SEG_LOADED as i32);
    a.bind(entered);
    a.lsr_imm(Size::X, r(0), GATE, 32);
    a.bfxil(Size::X, r(0), GATE, 0, 16);
    a.mrs(t, sysreg::SPSR_EL1);
    logic(a, Logic::And, Size::X, t, t, 0xf000_0000);
    a.msr(sysreg::NZCV, t);
    a.ldr(Width::X, ICOUNT, STATE, (state::SCRATCH + 8 * ICOUNT.0 as usize) as i32);
    a.pan(true);
    a.b(dispatch);
}

/// `deliver` for 64-bit code. The gate has to lead to the kernel's code segment
/// for SYSCALL, which a kernel that faults must already be in.
pub fn deliver_long(a: &mut Asm, space: Space, board: Board, at: Entry, probe: Label, dispatch: Label, host: Label) {
    const FRAME: u32 = 48;
    let (t, t2, target) = (r(16), r(17), r(0));
    let rsp = rt64::guest_reg(4);
    let walk = a.label();
    identify(a, space, at, probe, host);

    a.ldr(Width::X, LIN, STATE, long::IDT as i32);
    a.add_imm(Size::X, LIN, LIN, vector::PF as u32 * 16);
    read_gate(a, 16, walk, host);
    a.ldr(Width::X, target, AT, 8);
    a.ubfx(Size::X, t, target, 40, 5);
    a.cbnz(Size::X, t, host);
    a.lsl_imm(Size::X, target, target, 32);
    a.ubfx(Size::X, t, GATE, 48, 16);
    a.logic_shift(Logic::Orr, false, Size::X, target, target, t, Shift::Lsl, 16);
    a.bfxil(Size::X, target, GATE, 0, 16);
    rt64::check_canonical(a, target, t, host);
    a.ldr(Width::W, t, STATE, long::SYS_SELS as i32);
    a.cmp(Size::W, t, SEL);
    a.b_cond(Cond::Ne, host);
    let from_user = a.label();
    a.cbnz(Size::W, USER, from_user);
    a.ldr(Width::W, t, STATE, state::CS_SEL as i32);
    a.cmp(Size::W, t, SEL);
    a.b_cond(Cond::Ne, host);
    a.bind(from_user);
    a.ldr(Width::X, LIN, STATE, long::GDT as i32);
    a.add(Size::X, LIN, LIN, SEL);
    within_page(a, 8, host);
    a.bl(walk);
    a.ldr(Width::X, t, AT, 0);
    check_descriptor(a, t, FLAT_CODE64, host);

    let (same_stack, have_stack, from_tss) = (a.label(), a.label(), a.label());
    a.ubfx(Size::X, t, GATE, 32, 3);
    a.lsl_imm(Size::W, t2, t, 3);
    a.add_imm(Size::W, t2, t2, 0x1c);
    a.cbnz(Size::W, t, from_tss);
    a.movz(Size::W, t2, 4, 0);
    a.cbz(Size::W, USER, same_stack);
    a.bind(from_tss);
    a.ldr(Width::X, LIN, STATE, long::TSS as i32);
    a.add(Size::X, LIN, LIN, t2);
    within_page(a, 8, host);
    a.bl(walk);
    a.ldr(Width::X, SP, AT, 0);
    a.b(have_stack);
    a.bind(same_stack);
    a.mov(Size::X, SP, rsp);
    a.bind(have_stack);
    logic(a, Logic::And, Size::X, SP, SP, !0xf);
    a.sub_imm(Size::X, SP, SP, FRAME);
    a.mov(Size::X, LIN, SP);
    within_page(a, FRAME, host);
    a.bl(walk);
    check_writable(a, space, host);

    a.ldr(Width::X, LIN, STATE, (state::SCRATCH + 8 * rt64::PF_RESULT.0 as usize) as i32);
    eflags(a, t, t2, LIN);
    logic(a, Logic::Orr, Size::W, t, t, flags::RF as u64);
    a.stp(Size::X, ERROR, EIP, AT, 0);
    a.ldr(Width::W, t2, STATE, state::CS_SEL as i32);
    a.stp(Size::X, t2, t, AT, 16);
    a.ldr(Width::W, t2, STATE, state::SS_SEL as i32);
    a.stp(Size::X, rsp, t2, AT, 32);
    if board.smp {
        // As in `deliver`.
        a.dmb(0xb);
        check_code(a, space, host);
    }

    let entered = a.label();
    a.str(Width::X, FAR, STATE, (long::CR + 16) as i32);
    a.mov(Size::X, rsp, SP);
    enter_flags(a, t);
    count(a, state::PF_DELIVERED, t);
    a.cbz(Size::W, USER, entered);
    a.str(Width::W, SEL, STATE, state::CS_SEL as i32);
    a.str(Width::W, ZR, STATE, state::SS_SEL as i32);
    rt64::switch_cpl(a, false, switched::FAULT);
    a.bind(entered);
    a.mrs(t, sysreg::SPSR_EL1);
    logic(a, Logic::And, Size::X, t, t, 0xf000_0000);
    a.msr(sysreg::NZCV, t);
    for i in (8..18).step_by(2) {
        a.ldp(Size::X, r(i), r(i + 1), STATE, (state::SCRATCH + 8 * i as usize) as i32);
    }
    a.pan(true);
    a.b(dispatch);

    a.assume_pan(false);
    walk_long(a, walk, host, board.hole);
}

/// `walk_tables` for the four levels of long mode, without pages of 1 GiB.
fn walk_long(a: &mut Asm, walk: Label, host: Label, hole: bool) {
    let (table, t) = (r(16), r(17));
    let (big, found) = (a.label(), a.label());
    a.bind(walk);
    rt64::check_canonical(a, LIN, t, host);
    a.ldr(Width::W, LEAF, STATE, state::WALK_CR3 as i32);
    a.movn(Size::W, PERMS, 0, 0);
    for shift in [39, 30, 21, 12] {
        logic(a, Logic::And, Size::W, table, LEAF, 0xffff_f000);
        a.ubfx(Size::X, t, LIN, shift, 9);
        a.add_shift(Size::W, table, table, t, Shift::Lsl, 3);
        a.cmp(Size::W, table, RAM);
        a.b_cond(Cond::Hs, host);
        a.ldst_reg(true, Width::X, false, true, LEAF, PHYS_VA, table, Extend::Uxtw, false);
        a.tbz(LEAF, 0, host);
        a.tbz(LEAF, 5, host);
        a.ubfx(Size::X, t, LEAF, 32, 20);
        a.cbnz(Size::X, t, host);
        let no_xd = a.label();
        a.tbz(LEAF, 63, no_xd);
        a.tbz(FLAGS, walk::NX.trailing_zeros(), host);
        a.bind(no_xd);
        a.and(Size::W, PERMS, PERMS, LEAF);
        match shift {
            39 | 30 => a.tbnz(LEAF, 7, host),
            21 => a.tbnz(LEAF, 7, big),
            _ => {}
        }
    }
    logic(a, Logic::And, Size::W, PHYS, LEAF, 0xffff_f000);
    a.bfxil(Size::W, PHYS, LIN, 0, 12);
    a.b(found);
    a.bind(big);
    logic(a, Logic::And, Size::W, t, LEAF, 0x1f_e000);
    a.cbnz(Size::W, t, host);
    logic(a, Logic::And, Size::W, PHYS, LEAF, 0xffe0_0000);
    a.bfxil(Size::W, PHYS, LIN, 0, 21);
    a.bind(found);
    in_ram(a, host, hole);
    a.ret();
}

/// The subroutine at `walk`: finds linear address `LIN` in the x86 page
/// tables for a supervisor's read. Goes to `host` if it is not in RAM that the
/// tables map and the CPU has marked as accessed.
fn walk_tables(a: &mut Asm, walk: Label, host: Label, hole: bool) {
    let (table, t) = (r(16), r(17));
    let read = |a: &mut Asm, w: Width| {
        a.cmp(Size::W, table, RAM);
        a.b_cond(Cond::Hs, host);
        a.ldst_reg(true, w, false, w == Width::X, LEAF, PHYS_VA, table, Extend::Uxtw, false);
        a.tbz(LEAF, 0, host);
    };
    // Bits 32 up must be zero, but for XD when there is one.
    let read_pae = |a: &mut Asm| {
        read(a, Width::X);
        let no_xd = a.label();
        a.ubfx(Size::X, t, LEAF, 32, 31);
        a.cbnz(Size::X, t, host);
        a.tbz(LEAF, 63, no_xd);
        a.tbz(FLAGS, walk::NX.trailing_zeros(), host);
        a.bind(no_xd);
    };
    let (pae, small, small_pae, page, found) = (a.label(), a.label(), a.label(), a.label(), a.label());
    a.bind(walk);
    a.ldr(Width::W, table, STATE, state::WALK_CR3 as i32);
    a.tbnz(FLAGS, walk::PAE.trailing_zeros(), pae);
    logic(a, Logic::And, Size::W, table, table, 0xffff_f000);
    a.lsr_imm(Size::W, t, LIN, 22);
    a.add_shift(Size::W, table, table, t, Shift::Lsl, 2);
    read(a, Width::W);
    a.mov(Size::W, PERMS, LEAF);
    a.tbz(FLAGS, walk::PSE.trailing_zeros(), small);
    a.tbz(LEAF, 7, small);
    logic(a, Logic::And, Size::W, PHYS, LEAF, 0xffc0_0000);
    a.bfxil(Size::W, PHYS, LIN, 0, 22);
    a.b(found);
    a.bind(small);
    a.tbz(LEAF, 5, host);
    logic(a, Logic::And, Size::W, table, LEAF, 0xffff_f000);
    a.ubfx(Size::W, t, LIN, 12, 10);
    a.add_shift(Size::W, table, table, t, Shift::Lsl, 2);
    read(a, Width::W);
    a.b(page);

    a.bind(pae);
    a.lsr_imm(Size::W, t, LIN, 30);
    a.add_shift(Size::W, table, table, t, Shift::Lsl, 3);
    read_pae(a);
    a.tbnz(LEAF, 63, host);
    for reserved in [0x1e0, 0x6] {
        logic(a, Logic::And, Size::W, t, LEAF, reserved);
        a.cbnz(Size::W, t, host);
    }
    logic(a, Logic::And, Size::W, table, LEAF, 0xffff_f000);
    a.ubfx(Size::W, t, LIN, 21, 9);
    a.add_shift(Size::W, table, table, t, Shift::Lsl, 3);
    read_pae(a);
    a.mov(Size::W, PERMS, LEAF);
    a.tbz(LEAF, 7, small_pae);
    logic(a, Logic::And, Size::W, t, LEAF, 0x1f_e000);
    a.cbnz(Size::W, t, host);
    logic(a, Logic::And, Size::W, PHYS, LEAF, 0xffe0_0000);
    a.bfxil(Size::W, PHYS, LIN, 0, 21);
    a.b(found);
    a.bind(small_pae);
    a.tbz(LEAF, 5, host);
    logic(a, Logic::And, Size::W, table, LEAF, 0xffff_f000);
    a.ubfx(Size::W, t, LIN, 12, 9);
    a.add_shift(Size::W, table, table, t, Shift::Lsl, 3);
    read_pae(a);

    a.bind(page);
    a.and(Size::W, PERMS, PERMS, LEAF);
    logic(a, Logic::And, Size::W, PHYS, LEAF, 0xffff_f000);
    a.bfxil(Size::W, PHYS, LIN, 0, 12);
    a.bind(found);
    in_ram(a, host, hole);
    a.ret();
}

/// Ends a walk: checks the last entry's Accessed bit and that PHYS is RAM, and sets AT.
fn in_ram(a: &mut Asm, host: Label, hole: bool) {
    let (t, t2) = (r(16), r(17));
    a.tbz(LEAF, 5, host);
    a.cmp(Size::W, PHYS, RAM);
    a.b_cond(Cond::Hs, host);
    if hole {
        a.mov_imm(Size::W, t, 0xa_0000);
        a.sub(Size::W, t, PHYS, t);
        a.mov_imm(Size::W, t2, 0x6_0000);
        a.cmp(Size::W, t, t2);
        a.b_cond(Cond::Lo, host);
    }
    a.addsub_ext(Size::X, false, false, AT, PHYS_VA, PHYS, Extend::Uxtw, 0);
}
