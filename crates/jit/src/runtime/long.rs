//! The runtime for long mode, for 64-bit code and for compatibility mode. It
//! is laid out like the other one, with these differences:
//!
//! - x8..x15 are R8..R15, x16 counts instructions, x17 is what PF comes from
//!   and x27 the base of GS at CPL 0 and of FS at CPL 3. v16..v31 are XMM0..15.
//! - The dispatcher's tags are a RIP with its upper 16 bits, which repeat bit
//!   47, XORed with `State::long.tag_v` or `tag_g`: bit 48 is CPL 3, bit 49
//!   compatibility mode, bit 50 a global page and the rest an epoch.
//! - A bucket of `layout::LOOKUP` holds one block: its physical address and
//!   mode, its RIP and its code.
//! - Both halves of the address space have a top table (`layout::LONG_TOP`).

use a64::{Asm, Cond, Hidden, Label, Logic, Reg, Shift, Size, Width, ZR, r, sysreg};
use x86::cpu::{SS, cr4, flags};

use super::{Board, Entries, HASH_MUL, STATE, STATE_AT, STATE_FAR, ctl_maintenance, fault, map_leaf, replace, restore_scratch, save_scratch, apic_access};
use crate::layout::{self, Space};
use crate::shadow;
use crate::state::{self, fill, long, reason, switched, walk};

const SPACE: Space = Space::Full48;

/// The register that holds x86 register `n`.
pub const fn guest_reg(n: usize) -> Reg {
    Reg(if n < 8 { 19 + n as u8 } else { n as u8 })
}

pub const PF_RESULT: Reg = Reg(17);
pub const AF_AUX: Reg = Reg(18);
pub const ICOUNT: Reg = Reg(16);
pub const SEG_BASE: Reg = Reg(27);

/// Where `STATE_FAR` points: into the middle of the part of `State::long` that
/// translated code uses.
pub const STATE_FAR_AT: i32 = long::AT as i32 + 256;

pub const TAG_USER: u64 = 1 << 48;
pub const TAG_CODE32: u64 = 1 << 49;
pub const TAG_GLOBAL: u64 = 1 << 50;
pub const TAG_EPOCH: u32 = 51;
/// Epochs from here on do not fit in a tag.
pub const EPOCHS: u32 = 1 << 13;
/// Moves the key against RIP in the lookup's hash: in a kernel's image the two
/// differ by a constant, which would send all of its blocks to one bucket.
pub const HASH_SHIFT: u32 = 20;
pub const KEY_USER: u64 = 1 << 32;
pub const KEY_CODE32: u64 = 1 << 33;

pub fn asm() -> Asm {
    Asm::with_hidden(Some(Hidden { base: STATE, base_at: STATE_AT, far: STATE_FAR, far_at: STATE_FAR_AT, tmp: Reg(30) }))
}

fn logic(a: &mut Asm, op: Logic, sz: Size, rd: Reg, rn: Reg, imm: u64) {
    let ok = a.logic_imm(op, sz, rd, rn, imm);
    assert!(ok, "{imm:#x} is no logical immediate");
}

/// Offset of field `at` of the state from the start of `State::long`.
fn off(at: usize) -> i32 {
    (at - long::AT) as i32
}

/// Runs with PAN clear and clobbers x1..x7.
fn load_guest(a: &mut Asm) {
    let base = r(7);
    a.sub_imm(Size::X, base, STATE_FAR, 256);
    for i in (0..16).step_by(2) {
        a.ldp(Size::X, guest_reg(i), guest_reg(i + 1), base, off(long::REGS) + 8 * i as i32);
    }
    for i in 0..16 {
        a.ldst_v(true, 4, a64::V(16 + i), base, off(long::XMM) + 16 * i as i32);
    }
    let kernel = a.label();
    a.ldr(Width::W, r(1), STATE, state::USER as i32);
    a.ldr(Width::X, SEG_BASE, base, off(long::GS_BASE));
    a.cbz(Size::W, r(1), kernel);
    a.ldr(Width::X, SEG_BASE, base, off(long::FS_BASE));
    a.bind(kernel);
    a.ldr(Width::W, r(1), STATE, state::NZCV as i32);
    a.msr(sysreg::NZCV, r(1));
    a.ldr(Width::W, PF_RESULT, STATE, state::PF_RESULT as i32);
    a.ldr(Width::W, AF_AUX, STATE, state::AF_AUX as i32);
    a.ldr(Width::X, ICOUNT, STATE, state::ICOUNT as i32);
}

/// Runs with PAN clear and clobbers x1..x3 and x7.
fn store_guest(a: &mut Asm, nzcv_from_spsr: Option<Reg>) {
    let base = r(7);
    match nzcv_from_spsr {
        Some(spsr) => logic(a, Logic::And, Size::W, r(2), spsr, 0xf000_0000),
        None => a.mrs(r(2), sysreg::NZCV),
    }
    a.str(Width::W, r(2), STATE, state::NZCV as i32);
    a.sub_imm(Size::X, base, STATE_FAR, 256);
    for i in (0..16).step_by(2) {
        a.stp(Size::X, guest_reg(i), guest_reg(i + 1), base, off(long::REGS) + 8 * i as i32);
    }
    for i in 0..16 {
        a.ldst_v(false, 4, a64::V(16 + i), base, off(long::XMM) + 16 * i as i32);
    }
    a.str(Width::W, PF_RESULT, STATE, state::PF_RESULT as i32);
    a.str(Width::W, AF_AUX, STATE, state::AF_AUX as i32);
    a.str(Width::X, ICOUNT, STATE, state::ICOUNT as i32);
    // As in the other runtime, x87 code has the MXCSR flags saved.
    let (live, merge) = (a.label(), a.label());
    a.ldr(Width::W, r(2), STATE, state::X87_TAINT as i32);
    a.cbz(Size::W, r(2), live);
    a.ldr(Width::W, r(2), STATE, state::FPSR_SAVED as i32);
    a.str(Width::W, ZR, STATE, state::FPSR_SAVED as i32);
    a.b(merge);
    a.bind(live);
    a.mrs(r(2), sysreg::FPSR);
    a.bind(merge);
    a.ldr(Width::W, r(3), STATE, state::FPSR as i32);
    a.orr(Size::W, r(3), r(3), r(2));
    a.str(Width::W, r(3), STATE, state::FPSR as i32);
    a.msr(sysreg::FPSR, ZR);
}

/// `leaf` = the address of the leaf for `lin` in the tree whose top table is
/// at `leaf`, or a branch to `absent` when it has no table there. Clobbers `t`
/// and `t2`.
fn leaf_address(a: &mut Asm, lin: Reg, leaf: Reg, t: Reg, t2: Reg, absent: Label) {
    a.ubfx(Size::X, t, lin, 39, 9);
    // The upper half's table follows the lower half's.
    logic(a, Logic::And, Size::X, t2, t, 0x100);
    a.add_shift(Size::X, t, t, t2, Shift::Lsl, 1);
    a.add_shift(Size::X, leaf, leaf, t, Shift::Lsl, 3);
    for shift in [30, 21, 12] {
        a.ldr_h(Width::X, t, leaf, 0);
        a.tbz(t, 0, absent);
        logic(a, Logic::And, Size::X, t, t, layout::TABLE_OFFSET);
        a.mov_imm(Size::X, t2, SPACE.runtime_va());
        a.add(Size::X, leaf, t, t2);
        a.ubfx(Size::X, t, lin, shift, 9);
        a.add_shift(Size::X, leaf, leaf, t, Shift::Lsl, 3);
    }
}

/// Branches to `bad` unless `lin` is canonical. Clobbers `t`.
pub fn check_canonical(a: &mut Asm, lin: Reg, t: Reg, bad: Label) {
    a.sbfx(Size::X, t, lin, 0, 48);
    a.eor(Size::X, t, t, lin);
    a.cbnz(Size::X, t, bad);
}

/// `try_fill` for the four levels of long mode. Directories the CPU has not
/// marked accessed yet are left to the host, as are large pages of 1 GiB.
fn try_fill(a: &mut Asm, fail: Label, guest: fault::Entry, board: Board) {
    let (esr, far, eff, flags, count, leaf, t6, t7, phys_va, ram) = (r(0), r(1), r(2), r(3), r(4), r(5), r(6), r(7), r(8), r(9));
    let (entry_va, pde, user, write, phys, pte, nx) = (r(10), r(11), r(12), r(13), r(14), r(16), r(17));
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
    check_canonical(a, far, t6, fail);
    a.ldr(Width::W, flags, STATE, state::WALK_FLAGS as i32);
    a.tbz(flags, walk::ON.trailing_zeros(), fail);
    a.ldr(Width::W, count, STATE, state::FILL_COUNT as i32);
    a.cmp_imm(Size::W, count, layout::FILL_LOG_ENTRIES as u32);
    a.b_cond(Cond::Hs, fail);

    let (leaf_free, no_table, absent) = (a.label(), a.label(), a.label());
    a.ldr(Width::X, leaf, STATE, long::TOP as i32);
    leaf_address(a, far, leaf, t6, t7, no_table);
    let was_valid = r(30);
    a.ldr(Width::X, t7, leaf, 0);
    a.ubfx(Size::X, was_valid, t7, 0, 1);
    a.tbz(t7, 0, leaf_free);
    logic(a, Logic::And, Size::W, t6, esr, 0x3f);
    a.cmp_imm(Size::W, t6, 0x07);
    a.b_cond(Cond::Eq, fail);
    a.tbz(t7, shadow::LEAF_RO.trailing_zeros(), fail);
    a.b(leaf_free);
    // Only the host makes tables, but the guest may have to handle the fault first.
    a.bind(no_table);
    a.mov(Size::X, leaf, ZR);
    a.bind(leaf_free);

    a.mov_imm(Size::X, phys_va, SPACE.phys_va());
    a.ldr(Width::W, ram, STATE, state::RAM_SIZE as i32);
    a.ldr(Width::W, user, STATE, state::USER as i32);
    a.ubfx(Size::X, write, esr, 6, 1);
    a.mov(Size::W, pte, ZR);
    a.mov(Size::W, nx, ZR);
    // Reads the entry for the bits of `far` from `shift` up out of the table
    // at physical `t6`. Bits 32 to 51 would name memory above 4 GiB.
    let entry = |a: &mut Asm, shift: u32, dst: Reg| {
        a.ubfx(Size::X, t7, far, shift, 9);
        a.add_shift(Size::W, t6, t6, t7, Shift::Lsl, 3);
        a.subs(Size::W, ZR, t6, ram);
        a.b_cond(Cond::Hs, fail);
        a.add(Size::X, entry_va, phys_va, t6);
        a.ldr(Width::X, dst, entry_va, 0);
        a.tbz(dst, 0, absent);
        a.ubfx(Size::X, t7, dst, 32, 20);
        a.cbnz(Size::X, t7, fail);
        a.logic_shift(Logic::Orr, false, Size::X, nx, nx, dst, Shift::Lsr, 63);
    };
    a.ldr(Width::W, t6, STATE, state::WALK_CR3 as i32);
    logic(a, Logic::And, Size::W, t6, t6, 0xffff_f000);
    a.movn(Size::W, eff, 0, 0);
    for shift in [39, 30] {
        entry(a, shift, pde);
        a.tbnz(pde, 7, fail);
        a.tbz(pde, 5, fail);
        a.and(Size::W, eff, eff, pde);
        logic(a, Logic::And, Size::W, t6, pde, 0xffff_f000);
    }
    entry(a, 21, pde);
    let (small, walked) = (a.label(), a.label());
    a.tbz(pde, 7, small);
    logic(a, Logic::And, Size::W, t7, pde, 0x1f_e000);
    a.cbnz(Size::W, t7, fail);
    a.b(walked);
    a.bind(small);
    a.tbz(pde, 5, fail);
    logic(a, Logic::And, Size::W, t6, pde, 0xffff_f000);
    a.and(Size::W, eff, eff, pde);
    entry(a, 12, pte);
    a.bind(walked);
    let (no_nx, last, have_last) = (a.label(), r(15), a.label());
    a.cbz(Size::W, nx, no_nx);
    a.tbz(flags, walk::NX.trailing_zeros(), fail);
    a.bind(no_nx);
    a.mov(Size::W, last, pte);
    a.cbnz(Size::W, pte, have_last);
    a.mov(Size::W, last, pde);
    a.bind(have_last);
    a.and(Size::W, eff, eff, last);

    let (kernel, perm_ok) = (a.label(), a.label());
    a.cbz(Size::W, user, kernel);
    a.tbz(eff, 2, guest.denied);
    a.cbz(Size::X, write, perm_ok);
    a.tbz(eff, 1, guest.denied);
    a.b(perm_ok);
    // Without XD its bit is reserved, which counts before the missing entry below it.
    a.bind(absent);
    a.cbz(Size::W, nx, guest.absent);
    a.tbnz(flags, walk::NX.trailing_zeros(), guest.absent);
    a.b(fail);
    a.bind(kernel);
    a.cbz(Size::X, write, perm_ok);
    a.tbz(flags, walk::WP.trailing_zeros(), perm_ok);
    a.tbz(eff, 1, guest.denied);
    a.bind(perm_ok);
    a.cbz(Size::X, leaf, fail);

    let marked = a.label();
    logic(a, Logic::Orr, Size::W, t6, last, 0x20);
    a.logic_shift(Logic::Orr, false, Size::W, t6, t6, write, Shift::Lsl, 6);
    a.eor(Size::W, t7, t6, last);
    a.cbz(Size::W, t7, marked);
    if board.smp {
        replace(a, entry_va, last, t6, t7, fail);
    } else {
        a.str(Width::W, t6, entry_va, 0);
    }
    a.bind(marked);

    let (is_small, bits_done) = (a.label(), a.label());
    a.cbnz(Size::W, pte, is_small);
    logic(a, Logic::And, Size::W, phys, t6, 0xffe0_0000);
    a.ubfx(Size::X, t7, far, 12, 9);
    a.add_shift(Size::W, phys, phys, t7, Shift::Lsl, 12);
    a.mov(Size::W, pde, t6);
    a.ubfx(Size::W, t7, t6, 8, 1);
    a.movz(Size::W, t6, fill::BIG, 0);
    a.b(bits_done);
    a.bind(is_small);
    a.mov(Size::W, pte, t6);
    logic(a, Logic::And, Size::W, phys, pte, 0xffff_f000);
    a.ubfx(Size::W, t7, pte, 8, 1);
    a.mov(Size::W, t6, ZR);
    a.bind(bits_done);
    // `map_leaf` takes R/W from `pde` and, for a small page, from `pte`.
    a.ubfx(Size::W, r(15), eff, 1, 1);
    a.bfi(Size::W, pde, r(15), 1, 1);
    a.ubfx(Size::W, eff, flags, walk::PGE.trailing_zeros(), 1);
    a.and(Size::W, t7, t7, eff);
    a.logic_shift(Logic::Orr, false, Size::W, t6, t6, t7, Shift::Lsl, 1);
    map_leaf(a, SPACE, fail, board, true);
}

/// `rd` = SF, ZF, AF, PF and CF where EFLAGS has them, with the reserved bit 1.
pub fn arith_flags(a: &mut Asm, rd: Reg, t: Reg) {
    a.movz(Size::W, rd, 2, 0);
    for (c, bit) in [(Cond::Mi, 7), (Cond::Eq, 6), (Cond::Lo, 0)] {
        a.cset(Size::W, t, c);
        a.logic_shift(Logic::Orr, false, Size::W, rd, rd, t, Shift::Lsl, bit);
    }
    a.ubfx(Size::W, t, PF_RESULT, 0, 8);
    for sh in [4, 2, 1] {
        a.logic_shift(Logic::Eor, false, Size::W, t, t, t, Shift::Lsr, sh);
    }
    logic(a, Logic::And, Size::W, t, t, 1);
    logic(a, Logic::Eor, Size::W, t, t, 1);
    a.logic_shift(Logic::Orr, false, Size::W, rd, rd, t, Shift::Lsl, 2);
    logic(a, Logic::And, Size::W, t, AF_AUX, flags::AF as u64);
    a.orr(Size::W, rd, rd, t);
}

/// `rd` = EFLAGS as PUSHF and SYSCALL store it, without RF.
pub fn read_eflags(a: &mut Asm, rd: Reg, t: Reg) {
    arith_flags(a, rd, t);
    a.cset(Size::W, t, Cond::Vs);
    a.logic_shift(Logic::Orr, false, Size::W, rd, rd, t, Shift::Lsl, 11);
    for (at, bit) in [(state::IF_FLAG, 9), (state::DF, 10)] {
        a.ldr(Width::W, t, STATE, at as i32);
        a.logic_shift(Logic::Orr, false, Size::W, rd, rd, t, Shift::Lsl, bit);
    }
    a.ldr(Width::W, t, STATE, state::EFLAGS_REST as i32);
    logic(a, Logic::And, Size::W, t, t, !(flags::RF as u64) & 0xffff_ffff);
    a.orr(Size::W, rd, rd, t);
}

/// Loads the arithmetic flags and DF from the EFLAGS value in `v`.
pub fn write_flags(a: &mut Asm, v: Reg, t: Reg, t2: Reg) {
    a.ubfx(Size::W, t2, v, 7, 1);
    for bit in [6, 0, 11] {
        a.ubfx(Size::W, t, v, bit, 1);
        if bit == 0 {
            logic(a, Logic::Eor, Size::W, t, t, 1);
        }
        a.logic_shift(Logic::Orr, false, Size::W, t2, t, t2, Shift::Lsl, 1);
    }
    a.rmif(t2, 0, 0b1111);
    a.ubfx(Size::W, t, v, 2, 1);
    logic(a, Logic::Eor, Size::W, PF_RESULT, t, 1);
    logic(a, Logic::And, Size::W, AF_AUX, v, flags::AF as u64);
    a.ubfx(Size::W, t, v, 10, 1);
    a.str(Width::W, t, STATE, state::DF as i32);
}

/// Loads all of EFLAGS but TF, VM and RF, which must be clear or do not
/// matter, from the value in `v`. Clobbers x4 and x5.
pub fn load_eflags(a: &mut Asm, v: Reg) {
    let (t, t2) = (r(4), r(5));
    write_flags(a, v, t, t2);
    a.ubfx(Size::W, t, v, 9, 1);
    a.str(Width::W, t, STATE, state::IF_FLAG as i32);
    let rest = flags::WRITABLE & !(flags::ARITH | flags::IF | flags::DF | flags::RF | flags::VM);
    a.mov_imm(Size::W, t2, rest as u64);
    a.and(Size::W, t, v, t2);
    logic(a, Logic::Orr, Size::W, t, t, flags::FIXED1 as u64);
    a.str(Width::W, t, STATE, state::EFLAGS_REST as i32);
}

/// Makes the CPL 0 (or, with `user`, the CPL 3) side of the address space,
/// the dispatcher's tags and FS or GS current. Clobbers x1 and x2.
pub fn switch_cpl(a: &mut Asm, user: bool, how: u32) {
    let (t, u) = (r(1), r(2));
    if how == switched::SYSCALL {
        for (i, at) in [state::CS_SEL, state::SS_SEL].into_iter().enumerate() {
            a.ldr(Width::W, t, STATE, (long::SYS_SELS + 8 * user as usize + 4 * i) as i32);
            a.str(Width::W, t, STATE, at as i32);
        }
    }
    // An earlier load of SS no longer counts.
    a.ldr(Width::W, t, STATE, state::SEG_LOADED as i32);
    logic(a, Logic::And, Size::W, t, t, !(1 << SS) & 0xffff_ffff);
    a.str(Width::W, t, STATE, state::SEG_LOADED as i32);
    a.movz(Size::W, t, user as u32, 0);
    a.str(Width::W, t, STATE, state::USER as i32);
    // The host may stop the VM at any point here, and then takes in the
    // segments that go with `user`.
    a.movz(Size::W, t, how, 0);
    a.str(Width::W, t, STATE, long::SWITCHED as i32);
    for (at, bit) in [(long::TAG_V, TAG_USER), (long::TAG_G, TAG_USER), (long::KEY_MODE, KEY_USER)] {
        a.ldr(Width::X, t, STATE, at as i32);
        logic(a, Logic::Eor, Size::X, t, t, bit);
        a.str(Width::X, t, STATE, at as i32);
    }
    let i = 8 * user as i32;
    a.ldr(Width::X, t, STATE, long::TOPS as i32 + i);
    a.str(Width::X, t, STATE, long::TOP as i32);
    // Between the two writes the walker sees one half of each tree. Leaves of
    // the CPL 3 tree may enter the TLB for CPL 0 then, but not the reverse.
    let mut halves = [(long::TTBR0, sysreg::TTBR0_EL1), (long::TTBR1, sysreg::TTBR1_EL1)];
    if user {
        halves.reverse();
    }
    for (at, reg) in halves {
        a.ldr(Width::X, u, STATE, at as i32 + i);
        a.msr(reg, u);
        a.isb();
    }
    a.ldr(Width::X, SEG_BASE, STATE, if user { long::FS_BASE } else { long::GS_BASE } as i32);
}

/// Gives the code on pages that are not global (and, with `global`, all code)
/// a new epoch, or goes to `slow` when none is left. Clobbers x1 to x3.
fn new_epochs(a: &mut Asm, global: bool, slow: Label) {
    let (epoch, tag, t) = (r(1), r(2), r(3));
    let both = [(state::VEPOCH, long::TAG_V), (state::GEPOCH, long::TAG_G)];
    let which = &both[..1 + global as usize];
    for &(at, _) in which {
        a.ldr(Width::W, epoch, STATE, at as i32);
        a.add_imm(Size::W, epoch, epoch, 1);
        a.lsr_imm(Size::W, epoch, epoch, EPOCHS.trailing_zeros());
        a.cbnz(Size::W, epoch, slow);
    }
    a.mov_imm(Size::X, t, 1 << TAG_EPOCH);
    for &(at, tag_at) in which {
        a.ldr(Width::W, epoch, STATE, at as i32);
        a.add_imm(Size::W, epoch, epoch, 1);
        a.str(Width::W, epoch, STATE, at as i32);
        a.ldr(Width::X, tag, STATE, tag_at as i32);
        a.add(Size::X, tag, tag, t);
        a.str(Width::X, tag, STATE, tag_at as i32);
    }
}

/// `Entries::invlpg`, which does what the host would for `FlushKind::Page`.
fn invlpg(a: &mut Asm, slow: Label) {
    let (lin, back, leaf, t, t2) = (r(7), r(6), r(3), r(4), r(5));
    a.mov(Size::X, back, r(30));
    check_canonical(a, lin, t, slow);
    // This may be a large page (see `x86::cpu::invlpg_pages`).
    a.ubfx(Size::X, t, lin, 12, 9);
    a.cbz(Size::X, t, slow);
    a.ldr(Width::X, t, STATE, state::APIC_VA as i32);
    logic(a, Logic::And, Size::X, t2, lin, !0xfff);
    logic(a, Logic::Orr, Size::X, t2, t2, 1);
    a.eor(Size::X, t, t, t2);
    a.cbz(Size::X, t, slow);
    new_epochs(a, true, slow);
    for tree in 0..2 {
        let absent = a.label();
        a.ldr(Width::X, leaf, STATE, (long::TOPS + 8 * tree) as i32);
        leaf_address(a, lin, leaf, t, t2, absent);
        a.str_h(Width::X, ZR, leaf, 0);
        a.bind(absent);
    }
    a.dsb(0xb);
    a.ubfx(Size::X, t, lin, 12, 44);
    a.tlbi_vaae1(t);
    a.dsb(0xb);
    a.isb();
    a.ldr(Width::W, t, STATE, state::INVLPGS as i32);
    a.add_imm(Size::W, t, t, 1);
    a.str(Width::W, t, STATE, state::INVLPGS as i32);
    a.ret_to(back);
}

/// `Entries::write_cr3`: with global pages on, clears the leaves recorded in
/// `layout::NONGLOBAL`, as `Jit::flush_nonglobal_shadow` does.
fn write_cr3(a: &mut Asm, slow: Label) {
    let (new, back, count, list, leaf, base) = (r(7), r(6), r(2), r(3), r(4), r(5));
    let t = r(1);
    a.mov(Size::X, back, r(30));
    // The walker in the VM has no page tables above 4 GiB.
    a.lsr_imm(Size::X, t, new, 32);
    a.cbnz(Size::X, t, slow);
    a.ldr(Width::X, t, STATE, (long::CR + 32) as i32);
    a.tbz(t, cr4::PGE.trailing_zeros(), slow);
    for tree in 0..2 {
        a.ldr(Width::W, count, STATE, (state::NG_COUNT + 4 * tree) as i32);
        a.mov_imm(Size::W, t, layout::NONGLOBAL_ENTRIES as u64);
        a.sub(Size::W, t, t, count);
        a.tbnz(t, 31, slow);
    }
    new_epochs(a, false, slow);
    let keep_apic = a.label();
    a.ldr(Width::W, t, STATE, state::APIC_GLOBAL as i32);
    a.cbnz(Size::W, t, keep_apic);
    a.str(Width::X, ZR, STATE, state::APIC_VA as i32);
    a.bind(keep_apic);
    a.str(Width::X, new, STATE, (long::CR + 24) as i32);
    logic(a, Logic::And, Size::W, t, new, 0xffff_f000);
    a.str(Width::W, t, STATE, state::WALK_CR3 as i32);
    a.mov_imm(Size::X, base, SPACE.runtime_va());
    for tree in 0..2 {
        let (top, empty) = (a.label(), a.label());
        a.ldr(Width::W, count, STATE, (state::NG_COUNT + 4 * tree) as i32);
        a.mov_imm(Size::X, list, SPACE.va(layout::NONGLOBAL + tree * layout::NONGLOBAL_ENTRIES * 4));
        a.bind(top);
        a.cbz(Size::W, count, empty);
        a.sub_imm(Size::W, count, count, 1);
        a.ldst_reg_h(true, Width::W, leaf, list, count, a64::Extend::Uxtw, true);
        a.ldst_reg_h(false, Width::X, ZR, base, leaf, a64::Extend::Uxtw, false);
        a.b(top);
        a.bind(empty);
        a.str(Width::W, ZR, STATE, (state::NG_COUNT + 4 * tree) as i32);
    }
    a.dsb(0xb);
    a.tlbi_vmalle1();
    a.dsb(0xb);
    a.isb();
    a.ldr(Width::W, t, STATE, state::CR3_SWITCHED as i32);
    a.add_imm(Size::W, t, t, 1);
    a.str(Width::W, t, STATE, state::CR3_SWITCHED as i32);
    a.ret_to(back);
}

/// Builds the vectors and code, to be placed at `layout::LONG_VECTORS`.
pub fn build(board: Board) -> (Vec<u32>, Entries) {
    let mut a = asm();
    let (fault, unexpected) = (a.label(), a.label());
    for slot in 0..16 {
        assert_eq!(a.pos() * 4, slot * 0x80);
        a.b(if slot == 4 { fault } else { unexpected });
        while a.pos() * 4 < (slot + 1) * 0x80 {
            a.brk(slot as u16);
        }
    }

    let (resume, dispatch, exit, miss, pending) = (a.label(), a.label(), a.label(), a.label(), a.label());
    a.bind(resume);
    let resume_pos = a.pos();
    a.pan(false);
    ctl_maintenance(&mut a);
    load_guest(&mut a);
    a.ldr(Width::X, r(0), STATE, long::RIP as i32);
    a.pan(true);

    a.bind(dispatch);
    let dispatch_pos = a.pos();
    let (no_irq, unlimited) = (a.label(), a.label());
    a.ldr(Width::W, r(1), STATE, state::PENDING as i32);
    a.cbnz(Size::W, r(1), pending);
    a.ldr(Width::W, r(1), STATE, state::IRQ as i32);
    a.cbz(Size::W, r(1), no_irq);
    a.ldr(Width::W, r(1), STATE, state::IF_FLAG as i32);
    a.cbnz(Size::W, r(1), pending);
    a.bind(no_irq);
    a.ldr(Width::W, r(1), STATE, state::BUDGET as i32);
    a.cbz(Size::W, r(1), unlimited);
    a.sub_imm(Size::W, r(1), r(1), 1);
    a.str(Width::W, r(1), STATE, state::BUDGET as i32);
    a.cbz(Size::W, r(1), pending);
    a.bind(unlimited);

    let (rip, tag_v, tag_g, slot) = (r(0), r(3), r(6), r(7));
    let (not_v, translate, probe, translated, tagged) = (a.label(), a.label(), a.label(), a.label(), a.label());
    a.ldr(Width::X, tag_v, STATE, long::TAG_V as i32);
    a.eor(Size::X, tag_v, tag_v, rip);
    a.logic_shift(Logic::Eor, false, Size::W, slot, rip, rip, Shift::Lsr, 16);
    logic(&mut a, Logic::And, Size::W, slot, slot, layout::VLOOKUP_ENTRIES as u64 - 1);
    a.ldr(Width::X, r(2), STATE, state::VLOOKUP as i32);
    a.add_shift(Size::X, slot, r(2), slot, Shift::Lsl, 4);
    a.ldp_h(Size::X, r(4), r(5), slot, 0);
    a.eor(Size::X, r(2), r(4), tag_v);
    a.cbnz(Size::X, r(2), not_v);
    a.br(r(5));
    a.bind(not_v);
    a.ldr(Width::X, tag_g, STATE, long::TAG_G as i32);
    a.eor(Size::X, tag_g, tag_g, rip);
    a.eor(Size::X, r(2), r(4), tag_g);
    a.cbnz(Size::X, r(2), translate);
    a.br(r(5));

    a.bind(translate);
    let (leaf, t, t2) = (r(1), r(2), r(4));
    let valid = |a: &mut Asm, absent: Label| {
        a.ldr(Width::X, leaf, STATE, long::TOP as i32);
        leaf_address(a, rip, leaf, t, t2, absent);
        a.ldr_h(Width::X, leaf, leaf, 0);
        a.tbz(leaf, 0, absent);
    };
    valid(&mut a, probe);
    a.b(translated);
    // The code page is not in the shadow tree: a load from it lets the fault
    // handler fill it, or resume at `miss` when the x86 page tables lack it.
    a.bind(probe);
    a.ldr(Width::B, ZR, rip, 0);
    valid(&mut a, miss);
    a.bind(translated);
    a.tbnz(leaf, shadow::LEAF_NX.trailing_zeros(), miss);
    a.tbnz(leaf, shadow::LEAF_GLOBAL.trailing_zeros(), tagged);
    a.mov(Size::X, tag_g, tag_v);
    a.bind(tagged);
    let (tag, key) = (tag_g, leaf);
    logic(&mut a, Logic::And, Size::X, key, leaf, 0xffff_f000);
    a.bfxil(Size::X, key, rip, 0, 12);
    a.ldr(Width::X, t, STATE, long::KEY_MODE as i32);
    a.orr(Size::X, key, key, t);
    a.logic_shift(Logic::Eor, false, Size::X, t, rip, key, Shift::Lsl, HASH_SHIFT);
    a.mov_imm(Size::X, t2, HASH_MUL);
    a.mul(Size::X, t, t, t2);
    a.lsr_imm(Size::X, t, t, 64 - (layout::LOOKUP_ENTRIES.trailing_zeros() - 1));
    a.ldr(Width::X, r(5), STATE, state::LOOKUP as i32);
    a.add_shift(Size::X, r(5), r(5), t, Shift::Lsl, 5);
    a.ldp_h(Size::X, t, t2, r(5), 0);
    a.eor(Size::X, t, t, key);
    a.eor(Size::X, t2, t2, rip);
    a.orr(Size::X, t, t, t2);
    a.cbnz(Size::X, t, miss);
    a.ldr_h(Width::X, r(5), r(5), 16);
    a.stp_h(Size::X, tag, r(5), slot, 0);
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
    a.str(Width::X, r(0), STATE, long::RIP as i32);
    a.str(Width::W, r(1), STATE, state::REASON as i32);
    store_guest(&mut a, None);
    // Not guest data in x0, for the reason `super::build` gives.
    a.movz(Size::W, r(0), 0, 0);
    a.hvc(0);
    a.b(resume);

    for (label, why) in [(fault, reason::FAULT), (unexpected, reason::UNEXPECTED)] {
        a.bind(label);
        a.pan(false);
        save_scratch(&mut a);
        if why == reason::FAULT {
            let (slow, fill, other) = (a.label(), a.label(), a.label());
            apic_access(&mut a, fill);
            a.bind(fill);
            let guest = fault::Entry::new(&mut a);
            try_fill(&mut a, slow, guest, board);
            restore_scratch(&mut a);
            a.eret();
            fault::deliver_long(&mut a, SPACE, board, guest, probe, dispatch, slow);
            a.bind(slow);
            a.mrs(r(2), sysreg::ELR_EL1);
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
        for i in (8..18).step_by(2) {
            a.ldp(Size::X, r(i as u8), r(i as u8 + 1), STATE, (state::SCRATCH + i * 8) as i32);
        }
        store_guest(&mut a, Some(r(3)));
        a.movz(Size::W, r(1), why, 0);
        a.str(Width::W, r(1), STATE, state::REASON as i32);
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

    let flush_pos = a.pos();
    a.pan(false);
    a.stp(Size::X, r(0), r(1), STATE, state::FLUSH_SAVED as i32);
    a.str(Width::X, r(2), STATE, (state::FLUSH_SAVED + 16) as i32);
    ctl_maintenance(&mut a);
    a.pan(true);
    a.movz(Size::W, r(0), 0, 0);
    a.hvc(2);

    let syscall_pos = a.pos();
    a.mov(Size::X, guest_reg(1), r(0));
    read_eflags(&mut a, r(1), r(2));
    a.mov(Size::W, guest_reg(11), r(1));
    a.ldr(Width::W, r(2), STATE, long::SFMASK as i32);
    a.bic(Size::W, r(1), r(1), r(2));
    load_eflags(&mut a, r(1));
    a.ldr(Width::X, r(1), STATE, state::SYSCALLS as i32);
    a.add_imm(Size::X, r(1), r(1), 1);
    a.str(Width::X, r(1), STATE, state::SYSCALLS as i32);
    switch_cpl(&mut a, false, switched::SYSCALL);
    a.ldr(Width::X, r(0), STATE, long::LSTAR as i32);
    a.b(dispatch);

    let sysret_pos = a.pos();
    load_eflags(&mut a, guest_reg(11));
    switch_cpl(&mut a, true, switched::SYSCALL);
    a.mov(Size::X, r(0), guest_reg(1));
    a.b(dispatch);

    let iret_pos = a.pos();
    load_eflags(&mut a, r(3));
    a.ldr(Width::W, r(1), STATE, long::IRET_SELS as i32);
    a.ubfx(Size::W, r(2), r(1), 0, 16);
    a.str(Width::W, r(2), STATE, state::CS_SEL as i32);
    a.lsr_imm(Size::W, r(2), r(1), 16);
    a.str(Width::W, r(2), STATE, state::SS_SEL as i32);
    switch_cpl(&mut a, true, switched::IRETQ);
    a.b(dispatch);

    let slow = a.label();
    let invlpg_pos = a.pos();
    invlpg(&mut a, slow);
    let write_cr3_pos = a.pos();
    write_cr3(&mut a, slow);
    a.bind(slow);
    a.movz(Size::W, r(1), reason::INTERP, 0);
    a.b(exit);

    let code = a.finish();
    assert!(layout::LONG_VECTORS + code.len() * 4 <= layout::STATE);
    let at = |pos: usize| layout::LONG_VECTORS + pos * 4;
    let entries = Entries {
        resume: at(resume_pos),
        dispatch: at(dispatch_pos),
        exit: at(exit_pos),
        unstale: 0,
        desc_read: 0,
        load_seg: 0,
        flush: at(flush_pos),
        smp: board.smp,
        space: SPACE,
        syscall: at(syscall_pos),
        sysret: at(sysret_pos),
        iret: at(iret_pos),
        invlpg: at(invlpg_pos),
        write_cr3: at(write_cr3_pos),
        int: 0,
    };
    (code, entries)
}
