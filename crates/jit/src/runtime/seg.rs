//! Loads of segment registers in 32-bit protected mode, for flat code and for
//! code in `state::WINDOW`.

use a64::{Asm, Label, Logic, Reg, Shift, Size, Width, ZR, r};

use super::STATE;
use crate::state;

const SS: u32 = 2;
/// The selector, which survives.
pub const SEL: Reg = r(10);
/// The number of the segment register.
pub const SEG: Reg = r(12);
/// Where the descriptor is, for `outcome::ACCESSED`.
pub const AT: Reg = r(9);
pub const RESULT: Reg = r(15);

/// Bits of `RESULT`, which is 0 when the segment is loaded.
pub mod outcome {
    /// Nothing changed; the interpreter has to run the instruction.
    pub const REFUSED: u32 = 0;
    /// Loaded, and the code after it runs in the other of flat and `state::WINDOW`.
    pub const SWITCH: u32 = 1;
    /// Nothing changed; set the Accessed bit of the descriptor and try again.
    pub const ACCESSED: u32 = 2;
}

fn logic(a: &mut Asm, op: Logic, sz: Size, rd: Reg, rn: Reg, imm: u64) {
    let ok = a.logic_imm(op, sz, rd, rn, imm);
    assert!(ok, "{imm:#x} is no logical immediate");
}

/// `Entries::load_seg`: puts what the descriptor of `SEL` says into the state,
/// apart from the selector and `State::seg_loaded`. Clobbers x0, x1, x9 and
/// x12 to x16; NZCV stays.
pub fn load(a: &mut Asm, desc_read: Label) {
    let (back, t, desc, attr, base) = (r(0), r(1), r(15), r(14), r(13));
    let (refuse, null, loaded, answer) = (a.label(), a.label(), a.label(), a.label());
    a.mov(Size::X, back, r(30));
    logic(a, Logic::And, Size::W, t, SEL, 0xfffc);
    a.cbz(Size::W, t, null);
    {
        let (ldt, have) = (a.label(), a.label());
        let (index, limit) = (r(13), r(14));
        logic(a, Logic::And, Size::W, index, SEL, 0xfff8);
        a.tbnz(SEL, 2, ldt);
        a.ldr(Width::W, limit, STATE, state::GDT_LIMIT as i32);
        a.ldr(Width::W, AT, STATE, state::GDT_BASE as i32);
        a.b(have);
        a.bind(ldt);
        a.ldr(Width::W, limit, STATE, state::LDT_LIMIT as i32);
        a.ldr(Width::W, AT, STATE, state::LDT_BASE as i32);
        a.bind(have);
        a.add_imm(Size::W, t, index, 7);
        a.sub(Size::X, limit, limit, t);
        a.tbnz(limit, 63, refuse);
        a.add(Size::W, AT, AT, index);
    }
    a.bl(desc_read);
    a.cbz(Size::X, desc, refuse);
    a.pan(false);

    a.ubfx(Size::X, attr, desc, 40, 8);
    let (data, privileged, accessed) = (a.label(), a.label(), a.label());
    // Present, and not a system descriptor.
    a.movz(Size::W, t, 0x90, 0);
    a.bic(Size::W, t, t, attr);
    a.cbnz(Size::W, t, refuse);
    a.sub_imm(Size::W, t, SEG, SS);
    a.cbnz(Size::W, t, data);
    // SS takes a writable data segment at DPL = RPL = CPL, with ESP.
    a.tbnz(attr, 3, refuse);
    a.tbz(attr, 1, refuse);
    a.tbz(desc, 54, refuse);
    a.ldr(Width::W, t, STATE, state::USER as i32);
    a.sub(Size::W, t, ZR, t);
    logic(a, Logic::And, Size::W, t, t, 3);
    a.eor(Size::W, r(13), t, SEL);
    logic(a, Logic::And, Size::W, r(13), r(13), 3);
    a.cbnz(Size::W, r(13), refuse);
    a.ubfx(Size::W, r(13), attr, 5, 2);
    a.eor(Size::W, r(13), r(13), t);
    a.cbnz(Size::W, r(13), refuse);
    a.b(privileged);
    a.bind(data);
    let (is_data, cpl0) = (a.label(), a.label());
    a.tbz(attr, 3, is_data);
    a.tbz(attr, 1, refuse);
    a.tbnz(attr, 2, privileged);
    a.bind(is_data);
    a.ubfx(Size::W, r(13), attr, 5, 2);
    logic(a, Logic::And, Size::W, t, SEL, 3);
    a.ldr(Width::W, r(16), STATE, state::USER as i32);
    a.cbz(Size::W, r(16), cpl0);
    a.movz(Size::W, t, 3, 0);
    a.bind(cpl0);
    a.sub(Size::W, t, r(13), t);
    a.tbnz(t, 31, refuse);
    a.bind(privileged);
    a.tbz(attr, 0, accessed);

    a.ubfx(Size::X, base, desc, 16, 24);
    a.lsr_imm(Size::X, t, desc, 56);
    a.bfi(Size::W, base, t, 24, 8);
    // The end of the segment, or for an expand-down one its start.
    let (end, lo, rlim, wlim) = (r(16), r(16), AT, t);
    let (bytes, up, read_only) = (a.label(), a.label(), a.label());
    logic(a, Logic::And, Size::W, end, desc, 0xffff);
    a.ubfx(Size::X, t, desc, 48, 4);
    a.bfi(Size::W, end, t, 16, 4);
    a.tbz(desc, 55, bytes);
    a.lsl_imm(Size::W, end, end, 12);
    logic(a, Logic::Orr, Size::W, end, end, 0xfff);
    a.bind(bytes);
    a.add_imm(Size::X, rlim, end, 1);
    a.mov(Size::X, lo, ZR);
    logic(a, Logic::And, Size::W, t, attr, 0xc);
    a.sub_imm(Size::W, t, t, 4);
    a.cbnz(Size::W, t, up);
    a.mov(Size::X, lo, rlim);
    a.movz(Size::X, rlim, 1, 1);
    a.tbz(desc, 54, up);
    a.movz(Size::X, rlim, 1, 2);
    a.bind(up);
    a.mov(Size::X, wlim, ZR);
    a.tbnz(attr, 3, read_only);
    a.tbz(attr, 1, read_only);
    a.mov(Size::X, wlim, rlim);
    a.bind(read_only);
    // x14 = 0 if an access through the segment needs neither its base nor a check.
    a.eor(Size::X, attr, wlim, rlim);
    a.orr(Size::X, attr, attr, base);
    a.orr(Size::X, attr, attr, lo);
    let whole = r(30);
    a.movz(Size::X, whole, 1, 2);
    a.eor(Size::X, whole, whole, rlim);
    a.orr(Size::X, attr, attr, whole);
    let store = a.label();
    a.sub_imm(Size::W, whole, SEG, SS);
    a.cbnz(Size::W, whole, store);
    // An SS that changes the kind of code would end the block, and with it the interrupt shadow.
    a.cbnz(Size::X, attr, refuse);
    a.b(store);

    a.bind(null);
    a.sub_imm(Size::W, t, SEG, SS);
    a.cbz(Size::W, t, refuse);
    a.pan(false);
    for z in [base, desc, lo, rlim, wlim] {
        a.mov(Size::X, z, ZR);
    }
    a.movz(Size::W, attr, 1, 0);

    a.bind(store);
    let at = r(30);
    a.add_shift(Size::X, at, STATE, SEG, Shift::Lsl, 3);
    for (v, field) in [(lo, state::SEG_LO), (rlim, state::SEG_RLIM), (wlim, state::SEG_WLIM), (desc, state::SEG_DESC)] {
        a.str_at(Width::X, v, at, field as i32);
    }
    let (data_base, switch) = (a.label(), a.label());
    a.tbz(SEG, 2, data_base);
    a.str_at(Width::W, base, at, state::FS_BASE as i32 - 8 * 4);
    a.b(loaded);
    a.bind(data_base);
    a.add_shift(Size::X, at, STATE, SEG, Shift::Lsl, 2);
    a.str_at(Width::W, base, at, state::SEG_BASE as i32);
    a.ldr(Width::X, t, STATE, state::KEY_CTX as i32);
    let in_window = a.label();
    a.cbnz(Size::X, t, in_window);
    a.cbz(Size::X, attr, loaded);
    a.bind(switch);
    a.movz(Size::W, RESULT, 1 << outcome::SWITCH, 0);
    a.b(answer);
    // Flat again once ES, SS and DS all are.
    a.bind(in_window);
    a.cbnz(Size::X, attr, loaded);
    a.sub_imm(Size::W, t, SEG, SS);
    a.cbz(Size::W, t, loaded);
    for s in [0usize, 2, 3] {
        a.ldr(Width::X, t, STATE, (state::SEG_WLIM + 8 * s) as i32);
        logic(a, Logic::Eor, Size::X, t, t, 1 << 32);
        a.orr(Size::X, attr, attr, t);
        a.ldr(Width::X, t, STATE, (state::SEG_LO + 8 * s) as i32);
        a.orr(Size::X, attr, attr, t);
        a.ldr(Width::W, t, STATE, (state::SEG_BASE + 4 * s) as i32);
        a.orr(Size::X, attr, attr, t);
    }
    a.cbz(Size::X, attr, switch);

    a.bind(loaded);
    a.movz(Size::W, RESULT, 0, 0);
    a.b(answer);
    a.bind(accessed);
    // The descriptor is the kernel's to write.
    a.ldr(Width::W, t, STATE, state::USER as i32);
    a.cbnz(Size::W, t, refuse);
    a.movz(Size::W, RESULT, 1 << outcome::ACCESSED, 0);
    a.b(answer);
    a.bind(refuse);
    a.movz(Size::W, RESULT, 1 << outcome::REFUSED, 0);
    a.bind(answer);
    a.pan(true);
    a.ret_to(back);
}
