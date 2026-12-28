//! MOV CR3 in 32-bit code. The leaves of the address space the CPU leaves stay
//! in its list, and those of the one it enters go back into the shadow trees,
//! unless the x86 page tables changed under them. See docs/architecture.md.

use a64::{Asm, Cond, Extend, Label, Logic, Shift, Size, Width, ZR, r, sysreg};

use super::STATE;
use crate::layout::{self, Space};
use crate::state::{self, NO_CR3, NO_EPOCH, leaf, walk};

/// `Entries::write_cr3` of 32-bit code, which has put the new CR3 into the
/// state. Clobbers x0 to x16.
pub fn load(a: &mut Asm, space: Space) {
    let (back, nzcv, rt, phys) = (r(0), r(1), r(2), r(3));
    let (cr3, old, new, bitmap) = (r(6), r(7), r(8), r(16));
    let logic = |a: &mut Asm, sz: Size, rd, rn, imm: u64| {
        let ok = a.logic_imm(Logic::And, sz, rd, rn, imm);
        assert!(ok);
    };
    a.mov(Size::X, back, r(30));
    a.mrs(nzcv, sysreg::NZCV);
    a.pan(false);
    a.mov_imm(Size::X, rt, space.runtime_va());
    a.mov_imm(Size::X, phys, space.phys_va());
    a.ldr(Width::W, old, STATE, state::SPACE as i32);

    for tree in 0..2 {
        let (n, list, at, desc) = (r(9), r(10), r(11), r(12));
        let (top, empty) = (a.label(), a.label());
        a.ldr(Width::W, n, STATE, (state::NG_COUNT + 4 * tree) as i32);
        a.ldr(Width::X, list, STATE, (state::NG_LIST + 8 * tree) as i32);
        a.add_shift(Size::X, list, list, n, Shift::Lsl, leaf::BYTES.trailing_zeros());
        // From the newest on: of two entries for a leaf, that one describes it.
        a.bind(top);
        a.cbz(Size::W, n, empty);
        a.sub_imm(Size::W, n, n, 1);
        a.sub_imm(Size::X, list, list, leaf::BYTES as u32);
        a.ldr(Width::W, at, list, leaf::AT);
        a.ldst_reg(true, Width::X, false, true, desc, rt, at, Extend::Uxtw, false);
        a.ldst_reg(false, Width::X, false, true, ZR, rt, at, Extend::Uxtw, false);
        a.str(Width::X, desc, list, leaf::DESC);
        a.b(top);
        a.bind(empty);
    }
    {
        let (n0, n1, t, at) = (r(9), r(10), r(11), r(12));
        let few = a.label();
        a.ldr(Width::W, n0, STATE, state::NG_COUNT as i32);
        a.ldr(Width::W, n1, STATE, (state::NG_COUNT + 4) as i32);
        a.add_shift(Size::X, at, STATE, old, Shift::Lsl, 3);
        a.str_at(Width::W, n0, at, state::SPACE_COUNT as i32);
        a.str_at(Width::W, n1, at, (state::SPACE_COUNT + 4) as i32);
        a.add_shift(Size::X, at, STATE, old, Shift::Lsl, 2);
        a.ldr(Width::W, t, STATE, state::VEPOCH as i32);
        a.str_at(Width::W, t, at, state::SPACE_EPOCH as i32);
        a.add(Size::W, t, n0, n1);
        a.cmp_imm(Size::W, t, layout::KEPT_LEAVES);
        a.b_cond(Cond::Ls, few);
        a.mov_imm(Size::W, t, NO_CR3 as u64);
        a.str_at(Width::W, t, at, state::SPACE_CR3 as i32);
        a.bind(few);
    }
    a.dsb(0xb);

    let (found, entered) = (a.label(), a.label());
    a.ldr(Width::W, cr3, STATE, state::WALK_CR3 as i32);
    for i in 0..layout::SPACES {
        a.movz(Size::W, new, i as u32, 0);
        a.ldr(Width::W, r(9), STATE, (state::SPACE_CR3 + 4 * i) as i32);
        a.cmp(Size::W, r(9), cr3);
        a.b_cond(Cond::Eq, found);
    }
    {
        let (t, at, asid) = (r(9), r(10), r(11));
        a.ldr(Width::W, new, STATE, state::SPACE_NEXT as i32);
        a.cmp(Size::W, new, old);
        a.cinc(Size::W, new, new, Cond::Eq);
        logic(a, Size::W, new, new, layout::SPACES as u64 - 1);
        a.add_imm(Size::W, t, new, 1);
        logic(a, Size::W, t, t, layout::SPACES as u64 - 1);
        a.str(Width::W, t, STATE, state::SPACE_NEXT as i32);
        a.add_shift(Size::X, at, STATE, new, Shift::Lsl, 2);
        a.str_at(Width::W, cr3, at, state::SPACE_CR3 as i32);
        a.mov_imm(Size::W, t, NO_EPOCH as u64);
        a.str_at(Width::W, t, at, state::SPACE_EPOCH as i32);
        a.add_shift(Size::X, at, STATE, new, Shift::Lsl, 3);
        a.str_at(Width::W, ZR, at, state::SPACE_COUNT as i32);
        a.str_at(Width::W, ZR, at, (state::SPACE_COUNT + 4) as i32);
        // What the TLB still has of the address space that was here.
        a.sub(Size::W, t, new, old);
        for tree in 0..2 {
            a.ldr(Width::X, asid, STATE, (state::TTBR0 + 8 * tree) as i32);
            a.add_shift(Size::X, asid, asid, t, Shift::Lsl, 49);
            a.tlbi_aside1(asid);
        }
        a.dsb(0xb);
    }
    a.bind(found);
    a.cmp(Size::W, new, old);
    a.b_cond(Cond::Eq, entered);
    {
        // Its own ASIDs, before its leaves go in: the CPU may load any of them into the TLB at once.
        let (delta, t, list) = (r(9), r(10), r(11));
        a.str(Width::W, new, STATE, state::SPACE as i32);
        a.sub(Size::W, delta, new, old);
        a.mov_imm(Size::X, list, space.va(layout::LEAF_LISTS));
        a.add_shift(Size::X, list, list, new, Shift::Lsl, layout::LEAF_LIST.trailing_zeros() + 1);
        for tree in [1, 0] {
            a.ldr(Width::X, t, STATE, (state::TTBR0 + 8 * tree) as i32);
            a.add_shift(Size::X, t, t, delta, Shift::Lsl, 49);
            a.str(Width::X, t, STATE, (state::TTBR0 + 8 * tree) as i32);
        }
        a.msr(sysreg::TTBR0_EL1, t);
        a.isb();
        a.str(Width::X, list, STATE, state::NG_LIST as i32);
        a.mov_imm(Size::X, t, layout::LEAF_LIST as u64);
        a.add(Size::X, list, list, t);
        a.str(Width::X, list, STATE, (state::NG_LIST + 8) as i32);
    }
    a.bind(entered);

    a.mov_imm(Size::X, bitmap, space.va(layout::CODE_BITMAP));
    for tree in 0..2 {
        enter_tree(a, tree);
    }
    a.dsb(0xb);
    a.isb();
    let (t, at, have) = (r(9), r(10), a.label());
    a.add_shift(Size::X, at, STATE, new, Shift::Lsl, 2);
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
    a.msr(sysreg::NZCV, nzcv);
    a.pan(true);
    a.ret_to(back);
}

/// Puts the leaves listed for `tree` of the address space in x8 back, and takes
/// those out of the list whose x86 entries are not what the fill saw.
fn enter_tree(a: &mut Asm, tree: usize) {
    let (rt, phys, from, to, cr3, n, new, bitmap) = (r(2), r(3), r(4), r(5), r(6), r(7), r(8), r(16));
    // The entry in pairs: where the leaf is and its page, the addresses of
    // the PTE and PDE, their values, and the descriptor.
    let (place, addrs, values, desc) = (r(9), r(10), r(11), r(12));
    let (t, t2, flags) = (r(13), r(14), r(15));
    let guest = |a: &mut Asm, w: Width, at| a.ldst_reg(true, w, false, w == Width::X, t, phys, at, Extend::Uxtw, false);
    let (top, done, narrow, good, keep, code, gone) = (a.label(), a.label(), a.label(), a.label(), a.label(), a.label(), a.label());
    let same = |a: &mut Asm, gone: Label| {
        // XD, which 32-bit code does not heed, may differ.
        a.lsl_imm(Size::X, t, t, 1);
        a.cbnz(Size::X, t, gone);
    };
    a.add_shift(Size::X, t, STATE, new, Shift::Lsl, 3);
    a.ldr_at(Width::W, n, t, (state::SPACE_COUNT + 4 * tree) as i32);
    a.ldr(Width::X, from, STATE, (state::NG_LIST + 8 * tree) as i32);
    a.mov(Size::X, to, from);
    a.ldr(Width::W, flags, STATE, state::WALK_FLAGS as i32);

    a.bind(top);
    a.cbz(Size::W, n, done);
    a.sub_imm(Size::W, n, n, 1);
    a.ldp(Size::X, values, desc, from, 16);
    a.ldp_post(Size::X, place, addrs, from, leaf::BYTES as i32);
    a.cbz(Size::X, desc, top);
    a.tbz(place, 32 + leaf::RECORDED.trailing_zeros(), gone);
    a.lsr_imm(Size::X, t2, addrs, 32);
    a.tbz(flags, walk::PAE.trailing_zeros(), narrow);
    // The directory has to be the one that this CR3 names for the address.
    a.lsr_imm(Size::X, t, place, 62);
    a.add_shift(Size::W, t, cr3, t, Shift::Lsl, 3);
    guest(a, Width::X, t);
    a.tbz(t, 0, gone);
    a.eor(Size::X, t, t, t2);
    a.lsr_imm(Size::X, t, t, 12);
    a.cbnz(Size::X, t, gone);
    guest(a, Width::X, t2);
    a.logic_shift(Logic::Eor, false, Size::X, t, t, values, Shift::Lsr, 32);
    same(a, gone);
    guest(a, Width::X, addrs);
    a.mov(Size::W, t2, values);
    a.eor(Size::X, t, t, t2);
    same(a, gone);
    a.b(good);
    a.bind(narrow);
    guest(a, Width::W, t2);
    a.logic_shift(Logic::Eor, false, Size::X, t, t, values, Shift::Lsr, 32);
    a.cbnz(Size::X, t, gone);
    guest(a, Width::W, addrs);
    a.eor(Size::W, t, t, values);
    a.cbnz(Size::W, t, gone);

    // The leaf first: if another CPU makes code of the page, the host either
    // finds the leaf or has set the bit before this looks.
    a.bind(good);
    a.ldst_reg(false, Width::X, false, true, desc, rt, place, Extend::Uxtw, false);
    a.tbnz(desc, crate::shadow::LEAF_RO.trailing_zeros(), keep);
    a.ubfx(Size::X, t, desc, 15, 17);
    a.ldst_reg(true, Width::B, false, false, t, bitmap, t, Extend::Uxtw, false);
    a.ubfx(Size::W, t2, desc, 12, 3);
    a.lsrv(Size::W, t, t, t2);
    a.tbnz(t, 0, code);
    a.bind(keep);
    a.stp(Size::X, values, desc, to, 16);
    a.stp(Size::X, place, addrs, to, 0);
    a.add_imm(Size::X, to, to, leaf::BYTES as u32);
    a.b(top);
    a.bind(code);
    a.ldst_reg(false, Width::X, false, true, ZR, rt, place, Extend::Uxtw, false);
    a.dsb(0xb);
    a.bind(gone);
    a.lsr_imm(Size::X, t, place, 32 + 12);
    a.tlbi_vaae1(t);
    a.b(top);

    a.bind(done);
    let whole = a.label();
    a.ldr(Width::X, t, STATE, (state::NG_LIST + 8 * tree) as i32);
    a.sub(Size::X, t, to, t);
    a.lsr_imm(Size::X, t, t, leaf::BYTES.trailing_zeros());
    a.str(Width::W, t, STATE, (state::NG_COUNT + 4 * tree) as i32);
    a.ldr(Width::X, t2, STATE, state::LEAVES_KEPT as i32);
    a.add(Size::X, t2, t2, t);
    a.str(Width::X, t2, STATE, state::LEAVES_KEPT as i32);
    a.cmp(Size::X, from, to);
    a.b_cond(Cond::Eq, whole);
    // The dispatcher may know code by a mapping that is gone.
    a.add_shift(Size::X, t, STATE, new, Shift::Lsl, 2);
    a.mov_imm(Size::W, t2, NO_EPOCH as u64);
    a.str_at(Width::W, t2, t, state::SPACE_EPOCH as i32);
    a.bind(whole);
}
