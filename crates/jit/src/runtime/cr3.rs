//! MOV CR3 in 32-bit code. The leaf tables of the address space the CPU leaves
//! are taken out of the shadow trees, and those of the one it enters go back
//! in once the x86 entries they came from are checked. See docs/architecture.md.

use a64::{Asm, Cond, Extend, Label, Logic, Reg, Shift, Size, Width, ZR, r, sysreg};

use super::STATE;
use crate::layout::{self, Space, regions};
use crate::state::{self, NO_CR3, NO_EPOCH, region, walk};

const RT: Reg = r(2);
const PHYS: Reg = r(3);
const LIST: Reg = r(4);
const HEAD: Reg = r(5);
const CR3: Reg = r(6);
const OLD: Reg = r(7);
const NEW: Reg = r(8);
const LEFT: Reg = r(9);
const ID: Reg = r(10);
const BASE: Reg = r(16);
const LEAVES: Reg = r(17);

/// `rd` = `BASE` + `area` + (`id` << `shift`)
fn part(a: &mut Asm, rd: Reg, area: usize, id: Reg, shift: u32) {
    a.add_shift(Size::X, rd, BASE, id, Shift::Lsl, shift);
    a.add_imm(Size::X, rd, rd, area as u32);
}

fn head_of(a: &mut Asm, rd: Reg, id: Reg) {
    part(a, rd, regions::HEADS, id, region::BYTES.trailing_zeros());
}

fn index_of(a: &mut Asm, rd: Reg, id: Reg) {
    part(a, rd, regions::INDEX, id, regions::INDEX_BYTES.trailing_zeros());
}

fn values_of(a: &mut Asm, rd: Reg, id: Reg) {
    part(a, rd, regions::VALUES, id, 12);
}

fn list_of(a: &mut Asm, rd: Reg, space: Reg, tree: usize) {
    part(a, rd, regions::LISTS, space, regions::LIST_BYTES.trailing_zeros() + 1);
    if tree == 1 {
        a.add_imm(Size::X, rd, rd, regions::LIST_BYTES as u32);
    }
}

/// Runs `body` for each region of `space` in `tree`, with `ID` and `HEAD` set.
fn each_region(a: &mut Asm, space: Reg, tree: usize, body: impl FnOnce(&mut Asm)) {
    let (top, end) = (a.label(), a.label());
    a.add_shift(Size::X, LIST, STATE, space, Shift::Lsl, 3);
    a.ldr_at(Width::W, LEFT, LIST, (state::SPACE_COUNT + 4 * tree) as i32);
    list_of(a, LIST, space, tree);
    a.bind(top);
    a.cbz(Size::W, LEFT, end);
    a.sub_imm(Size::W, LEFT, LEFT, 1);
    a.ldst_index(true, Width::H, ID, LIST, 2, false);
    head_of(a, HEAD, ID);
    body(a);
    a.b(top);
    a.bind(end);
}

/// Clears and frees the region in `ID` and `HEAD`. With `live` its
/// translations leave the TLB, too. Clobbers x11 to x15.
fn free(a: &mut Asm, live: bool) {
    let (n, table, index, i, page) = (r(11), r(12), r(13), r(14), r(15));
    let (top, empty) = (a.label(), a.label());
    a.ldr(Width::W, n, HEAD, region::COUNT);
    a.str(Width::W, ZR, HEAD, region::COUNT);
    part(a, table, regions::TABLES, ID, 12);
    index_of(a, index, ID);
    a.ldr(Width::W, page, HEAD, region::PAGE);
    a.bind(top);
    a.cbz(Size::W, n, empty);
    a.sub_imm(Size::W, n, n, 1);
    a.ldst_index(true, Width::H, i, index, 2, false);
    a.ldst_reg(false, Width::X, false, true, ZR, table, i, Extend::Uxtw, true);
    if live {
        a.add(Size::W, i, i, page);
        a.tlbi_vaae1(i);
    }
    a.b(top);
    a.bind(empty);
    if live {
        a.tlbi_vaae1(page);
    }
    for i in 0..4 {
        a.stp(Size::X, ZR, ZR, HEAD, region::BITMAP + 16 * i);
    }
    a.ldr(Width::W, n, STATE, state::REGIONS_FREE as i32);
    part(a, table, regions::FREE, n, 1);
    a.str(Width::H, ID, table, 0);
    a.add_imm(Size::W, n, n, 1);
    a.str(Width::W, n, STATE, state::REGIONS_FREE as i32);
}

/// `Entries::write_cr3` of 32-bit code, which has put the new CR3 into the
/// state. Clobbers x0 to x16.
pub fn load(a: &mut Asm, space: Space) {
    let logic = |a: &mut Asm, sz: Size, rd, rn, imm: u64| {
        let ok = a.logic_imm(Logic::And, sz, rd, rn, imm);
        assert!(ok);
    };
    a.mrs(r(0), sysreg::NZCV);
    a.pan(false);
    a.str(Width::X, r(30), STATE, state::CR3_SAVED as i32);
    a.str(Width::X, r(0), STATE, (state::CR3_SAVED + 8) as i32);
    a.str(Width::X, LEAVES, STATE, (state::CR3_SAVED + 16) as i32);
    a.mov_imm(Size::X, RT, space.runtime_va());
    a.mov_imm(Size::X, PHYS, space.phys_va());
    a.mov_imm(Size::X, BASE, space.va(regions::BASE));
    a.ldr(Width::W, OLD, STATE, state::SPACE as i32);

    a.mov(Size::W, LEAVES, ZR);
    let (slot, count, away) = (r(11), r(12), r(13));
    a.movz(Size::W, away, region::AWAY as u32, 0);
    for tree in 0..2 {
        each_region(a, OLD, tree, |a| {
            a.ldp(Size::W, slot, count, HEAD, region::SLOT);
            a.add(Size::W, LEAVES, LEAVES, count);
            a.ldst_reg(false, Width::X, false, true, away, RT, slot, Extend::Uxtw, false);
        });
    }
    {
        let (t, at, few) = (r(11), r(12), a.label());
        a.add_shift(Size::X, at, STATE, OLD, Shift::Lsl, 2);
        a.ldr(Width::W, t, STATE, state::CODE_GEN as i32);
        a.str_at(Width::W, t, at, state::SPACE_CODE_GEN as i32);
        a.ldr(Width::W, t, STATE, state::VEPOCH as i32);
        a.str_at(Width::W, t, at, state::SPACE_EPOCH as i32);
        a.ldr_at(Width::W, t, at, state::SPACE_CHECKED as i32);
        a.add(Size::W, t, t, LEAVES);
        a.str_at(Width::W, t, at, state::SPACE_CHECKED as i32);
        a.lsr_imm(Size::W, t, t, layout::MAX_CHECKED.trailing_zeros());
        a.cbz(Size::W, t, few);
        a.mov_imm(Size::W, t, NO_CR3 as u64);
        a.str_at(Width::W, t, at, state::SPACE_CR3 as i32);
        a.bind(few);
    }
    a.dsb(0xb);

    let (found, entered) = (a.label(), a.label());
    a.ldr(Width::W, CR3, STATE, state::WALK_CR3 as i32);
    for i in 0..layout::SPACES {
        a.movz(Size::W, NEW, i as u32, 0);
        a.ldr(Width::W, r(9), STATE, (state::SPACE_CR3 + 4 * i) as i32);
        a.cmp(Size::W, r(9), CR3);
        a.b_cond(Cond::Eq, found);
    }
    {
        let (t, at, asid) = (r(9), r(10), r(11));
        a.ldr(Width::W, NEW, STATE, state::SPACE_NEXT as i32);
        a.cmp(Size::W, NEW, OLD);
        a.cinc(Size::W, NEW, NEW, Cond::Eq);
        logic(a, Size::W, NEW, NEW, layout::SPACES as u64 - 1);
        a.add_imm(Size::W, t, NEW, 1);
        logic(a, Size::W, t, t, layout::SPACES as u64 - 1);
        a.str(Width::W, t, STATE, state::SPACE_NEXT as i32);
        a.add_shift(Size::X, at, STATE, NEW, Shift::Lsl, 2);
        a.str_at(Width::W, CR3, at, state::SPACE_CR3 as i32);
        a.str_at(Width::W, ZR, at, state::SPACE_CHECKED as i32);
        a.mov_imm(Size::W, t, NO_EPOCH as u64);
        a.str_at(Width::W, t, at, state::SPACE_EPOCH as i32);
        // What the TLB still has of the address space that was here.
        a.sub(Size::W, t, NEW, OLD);
        for tree in 0..2 {
            a.ldr(Width::X, asid, STATE, (state::TTBR0 + 8 * tree) as i32);
            a.add_shift(Size::X, asid, asid, t, Shift::Lsl, 49);
            a.tlbi_aside1(asid);
        }
        for tree in 0..2 {
            each_region(a, NEW, tree, |a| free(a, false));
        }
        a.add_shift(Size::X, at, STATE, NEW, Shift::Lsl, 3);
        for tree in 0..2 {
            a.str_at(Width::W, ZR, at, (state::SPACE_COUNT + 4 * tree) as i32);
        }
        a.dsb(0xb);
    }
    a.bind(found);
    a.cmp(Size::W, NEW, OLD);
    a.b_cond(Cond::Eq, entered);
    {
        // Its own ASIDs, before its tables go in: the CPU may load any leaf into the TLB at once.
        let (delta, t) = (r(9), r(10));
        a.str(Width::W, NEW, STATE, state::SPACE as i32);
        a.sub(Size::W, delta, NEW, OLD);
        for tree in [1, 0] {
            a.ldr(Width::X, t, STATE, (state::TTBR0 + 8 * tree) as i32);
            a.add_shift(Size::X, t, t, delta, Shift::Lsl, 49);
            a.str(Width::X, t, STATE, (state::TTBR0 + 8 * tree) as i32);
        }
        a.msr(sysreg::TTBR0_EL1, t);
        a.isb();
    }
    a.bind(entered);

    a.mov(Size::W, LEAVES, ZR);
    a.str(Width::W, ZR, STATE, state::REGIONS_GONE as i32);
    for tree in 0..2 {
        enter_tree(a, tree);
    }
    drop_code(a, space);
    a.dsb(0xb);
    a.isb();
    let (t, at, have, whole) = (r(9), r(10), a.label(), a.label());
    a.add_shift(Size::X, at, STATE, NEW, Shift::Lsl, 2);
    // The dispatcher may know code by a mapping that is gone.
    a.ldr(Width::W, t, STATE, state::REGIONS_GONE as i32);
    a.cbz(Size::W, t, whole);
    a.mov_imm(Size::W, t, NO_EPOCH as u64);
    a.str_at(Width::W, t, at, state::SPACE_EPOCH as i32);
    a.bind(whole);
    a.ldr_at(Width::W, t, at, state::SPACE_EPOCH as i32);
    a.cmn_imm(Size::W, t, 1);
    a.b_cond(Cond::Ne, have);
    a.ldr(Width::W, t, STATE, state::EPOCH_NEXT as i32);
    a.add_imm(Size::W, t, t, 1);
    a.str(Width::W, t, STATE, state::EPOCH_NEXT as i32);
    a.bind(have);
    a.str(Width::W, t, STATE, state::VEPOCH as i32);
    a.ldr(Width::W, t, STATE, state::CR3_SWITCHED as i32);
    a.add_imm(Size::W, t, t, 1);
    a.str(Width::W, t, STATE, state::CR3_SWITCHED as i32);
    a.ldr(Width::X, t, STATE, state::LEAVES_KEPT as i32);
    a.add(Size::X, t, t, LEAVES);
    a.str(Width::X, t, STATE, state::LEAVES_KEPT as i32);
    a.ldr(Width::X, r(0), STATE, (state::CR3_SAVED + 8) as i32);
    a.ldr(Width::X, r(1), STATE, state::CR3_SAVED as i32);
    a.ldr(Width::X, LEAVES, STATE, (state::CR3_SAVED + 16) as i32);
    a.msr(sysreg::NZCV, r(0));
    a.pan(true);
    a.ret_to(r(1));
}

/// Puts the regions of `tree` in address space `NEW` back, without the leaves
/// whose x86 entries are not what the fill saw.
fn enter_tree(a: &mut Asm, tree: usize) {
    let to = r(30);
    list_of(a, to, NEW, tree);
    each_region(a, NEW, tree, |a| {
        let (pde_at, pde, t) = (r(11), r(12), r(13));
        let (narrow, same_dir, bad, some, good, next) = (a.label(), a.label(), a.label(), a.label(), a.label(), a.label());
        // The directory has to be the one that this CR3 names, with the same
        // entry. XD, which 32-bit code does not heed, may differ.
        a.ldp(Size::W, pde_at, pde, HEAD, region::PDE_AT);
        a.ldr(Width::W, t, STATE, state::WALK_FLAGS as i32);
        a.tbz(t, walk::PAE.trailing_zeros(), narrow);
        a.ldr(Width::W, t, HEAD, region::PAGE);
        a.lsr_imm(Size::W, t, t, 18);
        a.add_shift(Size::W, t, CR3, t, Shift::Lsl, 3);
        a.ldst_reg(true, Width::X, false, true, t, PHYS, t, Extend::Uxtw, false);
        a.tbz(t, 0, bad);
        a.eor(Size::X, t, t, pde_at);
        a.lsr_imm(Size::X, t, t, 12);
        a.cbnz(Size::X, t, bad);
        a.ldst_reg(true, Width::X, false, true, t, PHYS, pde_at, Extend::Uxtw, false);
        a.eor(Size::X, t, t, pde);
        a.lsl_imm(Size::X, t, t, 1);
        a.cbnz(Size::X, t, bad);
        a.b(same_dir);
        a.bind(narrow);
        a.eor(Size::W, t, CR3, pde_at);
        a.lsr_imm(Size::W, t, t, 12);
        a.cbnz(Size::W, t, bad);
        a.ldst_reg(true, Width::W, false, false, t, PHYS, pde_at, Extend::Uxtw, false);
        a.eor(Size::W, t, t, pde);
        a.cbnz(Size::W, t, bad);
        a.bind(same_dir);

        let (n, index, values, i, value, ptes, diff, pte) = (r(0), r(1), r(7), r(11), r(12), r(13), r(14), r(15));
        a.ldp(Size::W, ptes, i, HEAD, region::PTES);
        a.ldr(Width::W, n, HEAD, region::COUNT);
        a.cbz(Size::W, n, bad);
        a.cbnz(Size::W, i, some);
        a.cbz(Size::W, ptes, good);
        a.add(Size::X, ptes, ptes, PHYS);
        index_of(a, index, ID);
        values_of(a, values, ID);
        a.mov(Size::X, diff, ZR);
        let (narrow, compared) = (a.label(), a.label());
        a.ldr(Width::W, i, STATE, state::WALK_FLAGS as i32);
        a.tbz(i, walk::PAE.trailing_zeros(), narrow);
        for wide in [true, false] {
            let top = a.label();
            a.bind(top);
            a.ldst_index(true, Width::H, i, index, 2, false);
            a.sub_imm(Size::W, n, n, 1);
            a.ldst_reg(true, Width::X, false, true, value, values, i, Extend::Uxtw, true);
            a.ldst_reg(true, if wide { Width::X } else { Width::W }, false, wide, pte, ptes, i, Extend::Uxtw, true);
            a.eor(Size::X, pte, pte, value);
            a.orr(Size::X, diff, diff, pte);
            a.cbnz(Size::W, n, top);
            if wide {
                a.lsl_imm(Size::X, diff, diff, 1);
                a.b(compared);
                a.bind(narrow);
            }
        }
        a.bind(compared);
        a.cbz(Size::X, diff, good);

        a.bind(some);
        keep_same(a, bad);
        a.bind(good);
        let (slot, count, desc) = (r(11), r(12), r(13));
        a.ldp(Size::W, slot, count, HEAD, region::SLOT);
        a.ldr(Width::X, desc, STATE, state::REGION_DESC as i32);
        a.add_shift(Size::X, desc, desc, ID, Shift::Lsl, 12);
        a.ldst_reg(false, Width::X, false, true, desc, RT, slot, Extend::Uxtw, false);
        a.add(Size::W, LEAVES, LEAVES, count);
        a.ldst_index(false, Width::H, ID, to, 2, false);
        a.b(next);

        a.bind(bad);
        free(a, true);
        a.movz(Size::W, r(11), 1, 0);
        a.str(Width::W, r(11), STATE, state::REGIONS_GONE as i32);
        a.bind(next);
    });
    let list = r(11);
    list_of(a, list, NEW, tree);
    a.sub(Size::X, to, to, list);
    a.lsr_imm(Size::X, to, to, 1);
    a.add_shift(Size::X, list, STATE, NEW, Shift::Lsl, 3);
    a.str_at(Width::W, to, list, (state::SPACE_COUNT + 4 * tree) as i32);
}

/// Looks at the leaves of the region in `ID` and `HEAD` one by one and clears
/// those that are not as the fill saw them. To `none` if no leaf is left.
fn keep_same(a: &mut Asm, none: Label) {
    let (n, index, values, i, value, ptes, out, t) = (r(0), r(1), r(7), r(11), r(12), r(13), r(14), r(15));
    let (top, end, gone, large, narrow, read) = (a.label(), a.label(), a.label(), a.label(), a.label(), a.label());
    index_of(a, index, ID);
    values_of(a, values, ID);
    a.mov(Size::X, out, index);
    a.ldr(Width::W, n, HEAD, region::COUNT);
    a.bind(top);
    a.cbz(Size::W, n, end);
    a.sub_imm(Size::W, n, n, 1);
    a.ldst_index(true, Width::H, i, index, 2, false);
    a.ldst_reg(true, Width::X, false, true, value, values, i, Extend::Uxtw, true);
    // The host does not say which entry its leaves came from.
    a.tbz(value, 0, gone);
    a.ldr(Width::W, ptes, HEAD, region::PTES);
    a.cbz(Size::W, ptes, large);
    a.add(Size::X, ptes, ptes, PHYS);
    a.ldr(Width::W, t, STATE, state::WALK_FLAGS as i32);
    a.tbz(t, walk::PAE.trailing_zeros(), narrow);
    a.ldst_reg(true, Width::X, false, true, t, ptes, i, Extend::Uxtw, true);
    a.b(read);
    a.bind(narrow);
    a.ldst_reg(true, Width::W, false, false, t, ptes, i, Extend::Uxtw, true);
    a.bind(read);
    a.eor(Size::X, t, t, value);
    a.lsl_imm(Size::X, t, t, 1);
    a.cbnz(Size::X, t, gone);
    a.bind(large);
    a.ldst_index(false, Width::H, i, out, 2, false);
    a.b(top);

    a.bind(gone);
    part(a, t, regions::TABLES, ID, 12);
    a.ldst_reg(false, Width::X, false, true, ZR, t, i, Extend::Uxtw, true);
    a.ldr(Width::W, t, HEAD, region::PAGE);
    a.add(Size::W, t, t, i);
    a.tlbi_vaae1(t);
    a.lsr_imm(Size::W, t, i, 6);
    a.add_shift(Size::X, value, HEAD, t, Shift::Lsl, 3);
    a.ldr(Width::X, t, value, region::BITMAP);
    a.rorv(Size::X, t, t, i);
    let ok = a.logic_imm(Logic::And, Size::X, t, t, !1);
    assert!(ok);
    a.neg(Size::X, i, i);
    a.rorv(Size::X, t, t, i);
    a.str(Width::X, t, value, region::BITMAP);
    a.movz(Size::W, t, 1, 0);
    a.str(Width::W, t, STATE, state::REGIONS_GONE as i32);
    a.b(top);

    a.bind(end);
    a.str(Width::W, ZR, HEAD, region::HOST);
    index_of(a, index, ID);
    a.sub(Size::X, n, out, index);
    a.lsr_imm(Size::X, n, n, 1);
    a.str(Width::W, n, HEAD, region::COUNT);
    a.cbz(Size::W, n, none);
    a.dsb(0xa);
}

/// Clears the writable leaves of pages that became code while the address
/// space was away. The tables are in already: if the host makes code of a page
/// from here on, it finds the leaf.
fn drop_code(a: &mut Asm, space: Space) {
    let (t, at, same) = (r(9), r(10), a.label());
    a.add_shift(Size::X, at, STATE, NEW, Shift::Lsl, 2);
    a.ldr_at(Width::W, at, at, state::SPACE_CODE_GEN as i32);
    a.ldr(Width::W, t, STATE, state::CODE_GEN as i32);
    a.cmp(Size::W, t, at);
    a.b_cond(Cond::Eq, same);
    let bitmap = r(7);
    a.mov_imm(Size::X, bitmap, space.va(layout::CODE_BITMAP));
    for tree in 0..2 {
        each_region(a, NEW, tree, |a| {
            let (n, index, table, i, desc, t, bit) = (r(0), r(1), r(11), r(12), r(13), r(14), r(15));
            let (top, end) = (a.label(), a.label());
            a.ldr(Width::W, n, HEAD, region::COUNT);
            index_of(a, index, ID);
            part(a, table, regions::TABLES, ID, 12);
            a.bind(top);
            a.cbz(Size::W, n, end);
            a.sub_imm(Size::W, n, n, 1);
            a.ldst_index(true, Width::H, i, index, 2, false);
            a.ldst_reg(true, Width::X, false, true, desc, table, i, Extend::Uxtw, true);
            a.tbz(desc, 0, top);
            a.tbnz(desc, crate::shadow::LEAF_RO.trailing_zeros(), top);
            a.ubfx(Size::X, t, desc, 15, 17);
            a.ldst_reg(true, Width::B, false, false, t, bitmap, t, Extend::Uxtw, false);
            a.ubfx(Size::W, bit, desc, 12, 3);
            a.lsrv(Size::W, t, t, bit);
            a.tbz(t, 0, top);
            a.ldst_reg(false, Width::X, false, true, ZR, table, i, Extend::Uxtw, true);
            a.dsb(0xb);
            a.ldr(Width::W, t, HEAD, region::PAGE);
            a.add(Size::W, t, t, i);
            a.tlbi_vaae1(t);
            a.movz(Size::W, t, 1, 0);
            a.str(Width::W, t, STATE, state::REGIONS_GONE as i32);
            a.b(top);
            a.bind(end);
        });
    }
    a.bind(same);
}

/// What a fill in the VM knows when it is about to write a non-global leaf.
pub struct Fill {
    pub far: Reg,
    pub leaf: Reg,
    /// `fill` flags.
    pub flags: Reg,
    pub pde_at: Reg,
    pub pde: Reg,
    pub pte_at: Reg,
    /// 0 for a large page.
    pub pte: Reg,
    /// The leaf's descriptor, and whether there was a valid one.
    pub desc: Reg,
    pub was_valid: Reg,
    /// Where the leaf table goes into the tree, if `leaf` is 0.
    pub slot: Reg,
    pub user: Reg,
}

/// Records the fill `f` with its region, which it takes and puts into the tree
/// if there is none. Leaves outside of regions are global: `fail` for others,
/// and when the host has to make room. Clobbers x0, x2, x7 to x9 and `f.slot`.
pub fn record(a: &mut Asm, space: Space, f: &Fill, fail: Label) {
    let (base, t, u, id, w) = (r(0), r(2), r(7), r(8), r(9));
    let part = |a: &mut Asm, rd: Reg, area: usize, id: Reg, shift: u32| {
        a.add_shift(Size::X, rd, base, id, Shift::Lsl, shift);
        a.add_imm(Size::X, rd, rd, area as u32);
    };
    let head_of = |a: &mut Asm, rd: Reg| part(a, rd, regions::HEADS, id, region::BYTES.trailing_zeros());
    let (take, ours, done) = (a.label(), a.label(), a.label());
    a.mov_imm(Size::X, base, space.va(regions::BASE));
    a.cbz(Size::X, f.leaf, take);
    a.sub(Size::X, id, f.leaf, base);
    a.lsr_imm(Size::X, id, id, 12);
    a.lsr_imm(Size::X, t, id, regions::COUNT.trailing_zeros());
    a.cbz(Size::X, t, ours);
    a.tbz(f.flags, state::fill::GLOBAL.trailing_zeros(), fail);
    a.b(done);

    a.bind(take);
    a.ldr(Width::W, w, STATE, state::REGIONS_FREE as i32);
    a.cbz(Size::W, w, fail);
    a.sub_imm(Size::W, w, w, 1);
    a.str(Width::W, w, STATE, state::REGIONS_FREE as i32);
    part(a, t, regions::FREE, w, 1);
    a.ldr(Width::H, id, t, 0);
    head_of(a, u);
    a.mov_imm(Size::X, t, space.runtime_va());
    a.sub(Size::X, t, f.slot, t);
    a.stp(Size::W, t, ZR, u, region::SLOT);
    a.stp(Size::W, ZR, ZR, u, region::PDE_AT);
    a.stp(Size::W, ZR, ZR, u, region::PTES);
    let ok = a.logic_imm(Logic::And, Size::W, t, f.far, 0xffe0_0000);
    assert!(ok);
    a.lsr_imm(Size::W, t, t, 12);
    a.str(Width::W, t, u, region::PAGE);
    a.ldr(Width::W, t, STATE, state::SPACE as i32);
    a.add_shift(Size::X, t, f.user, t, Shift::Lsl, 1);
    a.add_shift(Size::X, u, STATE, t, Shift::Lsl, 2);
    a.ldr_at(Width::W, w, u, state::SPACE_COUNT as i32);
    a.add_shift(Size::X, t, w, t, Shift::Lsl, regions::LIST_BYTES.trailing_zeros() - 1);
    part(a, t, regions::LISTS, t, 1);
    a.str(Width::H, id, t, 0);
    a.add_imm(Size::W, w, w, 1);
    a.str_at(Width::W, w, u, state::SPACE_COUNT as i32);
    a.ldr(Width::X, t, STATE, state::REGION_DESC as i32);
    a.add_shift(Size::X, t, t, id, Shift::Lsl, 12);
    a.str(Width::X, t, f.slot, 0);
    part(a, f.leaf, regions::TABLES, id, 12);
    a.ubfx(Size::X, t, f.far, 12, 9);
    a.add_shift(Size::X, f.leaf, f.leaf, t, Shift::Lsl, 3);
    a.mov(Size::W, f.was_valid, ZR);

    a.bind(ours);
    let (adopt, same, stale, listed, pae) = (a.label(), a.label(), a.label(), a.label(), a.label());
    let head = f.slot;
    head_of(a, head);
    a.ldp(Size::W, t, w, head, region::PDE_AT);
    a.cbz(Size::W, t, adopt);
    a.cmp(Size::W, t, f.pde_at);
    a.b_cond(Cond::Ne, stale);
    a.eor(Size::W, w, w, f.pde);
    a.cbz(Size::W, w, same);
    // A large page became dirty, which leaves the others of it as they are.
    a.cmp_imm(Size::W, w, 0x40);
    a.b_cond(Cond::Ne, stale);
    a.tbnz(f.pde, 6, adopt);
    a.bind(stale);
    a.movz(Size::W, t, 1, 0);
    a.str(Width::W, t, STATE, state::REGION_STALE as i32);
    a.b(fail);
    a.bind(adopt);
    a.stp(Size::W, f.pde_at, f.pde, head, region::PDE_AT);
    a.ubfx(Size::X, u, f.far, 12, 9);
    a.ldr(Width::W, t, STATE, state::WALK_FLAGS as i32);
    a.sub_shift(Size::X, w, f.pte_at, u, Shift::Lsl, 3);
    a.tbnz(t, walk::PAE.trailing_zeros(), pae);
    a.sub_shift(Size::X, w, f.pte_at, u, Shift::Lsl, 2);
    a.bind(pae);
    a.cmp_imm(Size::W, f.pte, 0);
    a.csel(Size::W, w, ZR, w, Cond::Eq);
    a.str(Width::W, w, head, region::PTES);
    a.bind(same);

    a.ubfx(Size::X, u, f.far, 12, 9);
    a.cmp_imm(Size::W, f.pte, 0);
    a.csel(Size::W, w, f.pde, f.pte, Cond::Eq);
    part(a, t, regions::VALUES, id, 12);
    a.ldst_reg(false, Width::X, false, true, w, t, u, Extend::Uxtw, true);
    a.lsr_imm(Size::W, t, u, 6);
    a.add_shift(Size::X, t, head, t, Shift::Lsl, 3);
    a.ldr(Width::X, w, t, region::BITMAP);
    a.lsrv(Size::X, w, w, u);
    a.tbnz(w, 0, listed);
    a.ldr(Width::X, w, t, region::BITMAP);
    a.str(Width::X, f.leaf, STATE, state::CR3_SAVED as i32);
    a.movz(Size::X, f.leaf, 1, 0);
    a.lslv(Size::X, f.leaf, f.leaf, u);
    a.orr(Size::X, w, w, f.leaf);
    a.ldr(Width::X, f.leaf, STATE, state::CR3_SAVED as i32);
    a.str(Width::X, w, t, region::BITMAP);
    a.ldr(Width::W, w, head, region::COUNT);
    part(a, t, regions::INDEX, id, regions::INDEX_BYTES.trailing_zeros());
    a.ldst_reg(false, Width::H, false, false, u, t, w, Extend::Uxtw, true);
    a.add_imm(Size::W, w, w, 1);
    a.str(Width::W, w, head, region::COUNT);
    a.bind(listed);
    for (reg, bit, sz) in [(f.flags, state::fill::GLOBAL as u64, Size::W), (f.desc, crate::shadow::LEAF_GLOBAL, Size::X)] {
        let ok = a.logic_imm(Logic::And, sz, reg, reg, if sz == Size::W { !bit & 0xffff_ffff } else { !bit });
        assert!(ok);
    }
    a.bind(done);
}
