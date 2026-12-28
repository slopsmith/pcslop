//! Translates basic blocks of x86 code to ARM64: 32-bit flat-mode code, and
//! segmented code (real mode, V86 mode and protected mode with segment bases),
//! whose memory accesses add segment bases and check limits.
//!
//! Every x86 instruction finishes its memory accesses before it writes guest
//! registers, so a fault on any access leaves the x86 state of the
//! instruction's start (apart from NZCV, which a restart recomputes).

use a64::{Asm, Cond, Extend, Label, Logic, Narrow, Reg, Shift, Size, V, Width, ZR, r};
use x86::decode::{CodeSize, Insn, MemOperand, NO_REG, Rep};
use x86::isa::{self, Isa};

use crate::code::{Code, Fetch};
use crate::layout::{self, Space};
use crate::runtime::{self, AF_AUX, CODE_PAGE, Entries, ICOUNT, PF_RESULT, STATE, guest_reg};
use crate::state::{self, reason};
use seg::seg_shared;

mod flags;
mod int;
mod locked;
pub mod long;
mod seg;
mod sse;
mod system;
mod three_d_now;
pub mod tier2;
mod x87;

pub use x87::Snap as X87Snap;

const MAX_INSNS: usize = 64;

const T_ADDR: Reg = Reg(9);
const T_A: Reg = Reg(10);
const T_RES: Reg = Reg(11);
const T_B: Reg = Reg(12);
const T_C: Reg = Reg(13);
const T_D: Reg = Reg(14);
const T_E: Reg = Reg(15);
const CHAIN_TMP: Reg = Reg(16);
/// The AArch64 link register: a guest CALL's `bl` leaves its return path here.
const RA: Reg = Reg(30);
/// The linear address of a segmented access, and a scratch register for its
/// check. x87 code only keeps values in these within an instruction.
const T_LIN: Reg = Reg(8);
const T_LIM: Reg = Reg(7);

const SS: usize = 2;

/// How segmented code forms addresses and loads segment registers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SegKind {
    /// Real mode: a segment's base is its selector times 16.
    Real,
    /// Virtual-8086 mode: as real mode, at CPL 3.
    V86,
    /// Protected mode: segment registers load descriptors.
    Pm,
}

/// What a block of segmented code is translated for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Seg {
    pub kind: SegKind,
    /// 16-bit default operand and address size.
    pub code16: bool,
    /// The stack is addressed with SP rather than ESP.
    pub stack16: bool,
    /// CS base when translating; it turns EIPs into linear addresses.
    pub cs_base: u32,
}

/// Where a branch to `next + rel` goes, or None when a 32-bit branch in 16-bit
/// code leaves the 64 KiB segment, which faults, and for a 16-bit branch in
/// code that `moves`, whose target depends on where that code is.
fn rel_target(code16: bool, moves: bool, insn: &Insn, next: u32, rel: u32) -> Option<u32> {
    let t = next.wrapping_add(rel);
    if insn.op32 {
        return (!code16 || t <= 0xffff).then_some(t);
    }
    (!moves).then_some(t & 0xffff)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ow {
    B,
    H,
    D,
}

impl Ow {
    fn of(op: u16, op32: bool) -> Ow {
        if op & 1 == 0 {
            Ow::B
        } else if op32 {
            Ow::D
        } else {
            Ow::H
        }
    }

    fn mem(self) -> Width {
        match self {
            Ow::B => Width::B,
            Ow::H => Width::H,
            Ow::D => Width::W,
        }
    }

    fn mask(self) -> u64 {
        match self {
            Ow::B => 0xff,
            Ow::H => 0xffff,
            Ow::D => 0xffff_ffff,
        }
    }
}

pub struct Compiled {
    pub code: Vec<u32>,
    /// (ARM word index, x86 EIP) at the start of each translated instruction.
    pub boundaries: Vec<(u32, u32)>,
    pub insns: usize,
    /// (ARM word index of a patchable `b`, target EIP on the same page).
    pub chains: Vec<(u32, u32)>,
    /// Branches predicted returns land on (ARM word index, instruction word).
    /// They go on in this code, so they must be patched out along with it.
    pub returns: Vec<(u32, u32)>,
    /// The first word of an instruction in a `long::Window`, and of the code
    /// that leaves the block at its start.
    pub stubs: Vec<(u32, u32)>,
    /// The block contains a REP string instruction or RDTSC, which PCSLOP_JIT_VERIFY
    /// cannot replay to the same result.
    pub unverifiable: bool,
    /// The block uses a translation from the latest batch (PCSLOP_JIT_VERIFY=new). Only known in verify mode.
    pub recent: bool,
    /// The block leaves for the interpreter after this many instructions.
    pub interp_after: Option<usize>,
    /// Its first instruction runs onto a page that was not mapped; translate
    /// it again once the interpreter has run it.
    pub retry: bool,
    /// The x87 state held in registers at instruction boundaries (ARM word index).
    pub x87: Vec<(u32, X87Snap)>,
    /// Whether a jump back to the start keeps x87 values in registers.
    pub x87_loop: bool,
    /// Counted exits' targets; counter 0 counts entries, counter k+1 exit k.
    pub exits: Vec<u32>,
}

impl Compiled {
    /// Leaves its buffers to the thread's next translation.
    pub fn recycle(self) {
        a64::recycle(self.code);
        if let Some(mut s) = SCRATCH.take() {
            (s.boundaries, s.chains) = (self.boundaries, self.chains);
            SCRATCH.set(Some(s));
        }
    }

    /// Appends `tail`, translated for the address right after this code.
    pub fn append(mut self, tail: Compiled) -> Compiled {
        let off = self.code.len() as u32;
        self.code.extend(tail.code);
        self.boundaries.extend(tail.boundaries.into_iter().map(|(w, e)| (w + off, e)));
        self.chains.extend(tail.chains.into_iter().map(|(w, e)| (w + off, e)));
        self.x87.extend(tail.x87.into_iter().map(|(w, s)| (w + off, s)));
        self.unverifiable |= tail.unverifiable;
        self.x87_loop |= tail.x87_loop;
        self
    }
}

struct Emit {
    a: Asm,
    space: Space,
    block_va: u64,
    dispatch_va: u64,
    exit_va: u64,
    unstale_va: u64,
    desc_read_va: u64,
    load_seg_va: u64,
    write_cr3_va: u64,
    /// Linear page of the block start; jumps within it may be chained.
    page: Option<u32>,
    /// The linear page of code that runs at any address (see `runtime::moves`),
    /// which takes its own from `CODE_PAGE`.
    moves: Option<u32>,
    chains: Vec<(u32, u32)>,
    /// Translating CPL 3 code: privileged instructions go to the interpreter.
    user: bool,
    /// Set by `store`, so a self-checking block can see writes near its own code.
    stored: bool,
    /// The `flags` bits the current instruction must produce.
    need: u8,
    x87: x87::X87Block,
    /// What FPSR and FPCR are known to be set up for on the straight-line path.
    fp_mode: FpMode,
    // SSE_OK (1) and SSE_FP_OK (2) as proven on the straight-line path.
    sse_checked: u8,
    // Since an MMX instruction with no x87 code after it: MM_USED bits set so
    // far, bit 14 once AFP was checked, bit 15 once FP64_VALID is clear.
    mmx_known: Option<u16>,
    xmm: XmmCache,
    /// Whether a conditional branch may leave through a side exit and go on.
    superblock: bool,
    /// Translating the instruction after STI: its exits must let a pending
    /// interrupt in, as Windows 98's VMM runs `sti; jmp; cli` waiting for one.
    sti_shadow: bool,
    /// The memory operand `load` and `store` use instead of T_ADDR, set by `ea_fold`.
    fold: Option<Fold>,
    /// Whether `ea_fold` may fold: self-checking blocks need T_ADDR after a store.
    fold_ok: bool,
    /// EIP of the instruction being translated.
    at: u32,
    lp: X87Loop,
    /// Set for segmented code.
    seg: Option<Seg>,
    /// The segment register of the offset in T_ADDR, for segmented code.
    mseg: Option<usize>,
    // T_ADDR already holds a checked linear address, in segmented code.
    linear: bool,
    /// Address of the block's first execution counter, when counting.
    counters: Option<u64>,
    /// Targets of the exits counted after the entry counter, in counter order.
    exits: Vec<u32>,
    /// See `Compiled::returns`.
    returns: Vec<u32>,
    /// Other CPUs run at the same time, so LOCK has to be honoured.
    smp: bool,
    /// Rarely run code to emit after the block's hot path, with the code
    /// position and x87 state when it was deferred (see `defer`).
    cold: Vec<(usize, x87::X87Block, XmmCache, Cold)>,
    /// Each instruction's first code word and how much cold code preceded it.
    starts: Vec<(usize, usize)>,
    /// Set when this translates x87 and MMX instructions of 64-bit code.
    window: Option<long::Window>,
}

/// Code that wants FPSR and FPCR its own way.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FpMode {
    Unknown,
    Sse,
    ThreeDNow,
}

type Cold = Box<dyn FnOnce(&mut Emit)>;

/// XMM registers held in V0..V7 on the straight-line path, and which of
/// them are newer than the state. MMX registers have V8..V15, which hold x87
/// values in x87 code.
#[derive(Clone, Copy, Default)]
pub(super) struct XmmCache {
    pub cached: u8,
    pub dirty: u8,
    pub mm_cached: u8,
    pub mm_dirty: u8,
}

/// A block that jumps back to its own start with x87 values in registers.
#[derive(Default)]
struct X87Loop {
    start: u32,
    /// Where the body starts and the x87 state it was translated for.
    head: Option<(a64::Label, x87::X87Block)>,
    /// The state at the first balanced jump back to `start`.
    seen: Option<x87::X87Block>,
    /// ICOUNT adds on jumps to `head`, which skip the block's first one.
    counts: Vec<usize>,
}

/// `[base + disp]`. An index is not folded: x86 code often holds negative
/// offsets in it, which would pass 4 GiB every time.
#[derive(Clone, Copy)]
struct Fold(Reg, i32);

enum Step {
    Next,
    /// A conditional branch left through a side exit; the block goes on after it.
    Branch,
    End,
    Unsupported,
    /// STI: the next instruction must run before the dispatcher can take an interrupt.
    Sti,
}

fn x86_cond(cc: u16) -> Option<Cond> {
    Some(match cc & 0xf {
        0x0 => Cond::Vs,
        0x1 => Cond::Vc,
        0x2 => Cond::Lo,
        0x3 => Cond::Hs,
        0x4 => Cond::Eq,
        0x5 => Cond::Ne,
        0x6 => Cond::Ls,
        0x7 => Cond::Hi,
        0x8 => Cond::Mi,
        0x9 => Cond::Pl,
        0xc => Cond::Lt,
        0xd => Cond::Ge,
        0xe => Cond::Le,
        0xf => Cond::Gt,
        _ => return None,
    })
}

impl Emit {
    /// A translator whose block and runtime are nowhere in particular.
    fn new(a: Asm, user: bool, smp: bool, seg: Option<Seg>) -> Emit {
        Emit {
            a,
            space: Space::Low32,
            block_va: 0,
            dispatch_va: 0x1000,
            exit_va: 0x2000,
            unstale_va: 0x3000,
            desc_read_va: 0x4000,
            load_seg_va: 0x5000,
            write_cr3_va: 0x6000,
            page: None,
            moves: None,
            chains: Vec::new(),
            user,
            stored: false,
            need: flags::ALL,
            x87: x87::X87Block::default(),
            fp_mode: FpMode::Unknown,
            sse_checked: 0,
            mmx_known: None,
            xmm: XmmCache::default(),
            superblock: false,
            sti_shadow: false,
            fold: None,
            fold_ok: false,
            at: 0,
            lp: X87Loop::default(),
            counters: None,
            exits: Vec::new(),
            returns: Vec::new(),
            cold: Vec::new(),
            starts: Vec::new(),
            smp,
            seg,
            mseg: None,
            linear: false,
            window: None,
        }
    }

    fn lin(&self, eip: u32) -> u32 {
        eip.wrapping_add(self.seg.map_or(0, |s| s.cs_base))
    }

    /// `rd` = `eip`, an address near this code. NZCV stays.
    fn eip_to(&mut self, rd: Reg, eip: u32) {
        let Some(page) = self.moves else { return self.a.mov_imm(Size::W, rd, eip as u64) };
        let d = eip.wrapping_sub(page) as i32;
        let (hi, lo) = (d & !0xfff, d as u32 & 0xfff);
        if hi.unsigned_abs() >= 1 << 24 {
            self.a.mov_imm(Size::W, rd, d as u32 as u64);
            return self.a.add(Size::W, rd, rd, CODE_PAGE);
        }
        match hi {
            0 => return self.a.add_imm(Size::W, rd, CODE_PAGE, lo),
            1.. => self.a.add_imm(Size::W, rd, CODE_PAGE, hi as u32),
            _ => self.a.sub_imm(Size::W, rd, CODE_PAGE, hi.unsigned_abs()),
        }
        if lo != 0 {
            self.a.add_imm(Size::W, rd, rd, lo);
        }
    }

    /// Sets `CODE_PAGE` before a jump to the code at `eip`, if that needs it.
    fn enter_page(&mut self, eip: Reg) {
        if self.moves.is_some() {
            let ok = self.a.logic_imm(Logic::And, Size::W, CODE_PAGE, eip, 0xffff_f000);
            assert!(ok);
        }
    }

    /// W0 = `eip`, on another page, and sets `CODE_PAGE` for the jump there.
    fn enter_page_of(&mut self, eip: u32) {
        let hi = self.moves.map_or(0, |page| (eip & !0xfff).wrapping_sub(page) as i32);
        if hi == 0 || hi.unsigned_abs() >= 1 << 24 {
            self.eip_to(r(0), eip);
            return self.enter_page(r(0));
        }
        if hi > 0 {
            self.a.add_imm(Size::W, CODE_PAGE, CODE_PAGE, hi as u32);
        } else {
            self.a.sub_imm(Size::W, CODE_PAGE, CODE_PAGE, hi.unsigned_abs());
        }
        self.a.add_imm(Size::W, r(0), CODE_PAGE, eip & 0xfff);
    }

    fn stack16(&self) -> bool {
        self.seg.is_some_and(|s| s.stack16)
    }

    fn branch_offset(&self, target_va: u64) -> i32 {
        ((target_va as i64 - (self.block_va + self.a.pos() as u64 * 4) as i64) / 4) as i32
    }

    /// Adds one to execution counter `n` of the block, when counting.
    fn bump(&mut self, n: usize) {
        let Some(base) = self.counters else { return };
        let va = base + 4 * n as u64;
        let pc = self.block_va + 4 * self.a.pos() as u64;
        self.a.adrp_offset(CHAIN_TMP, (va >> 12) as i64 - (pc >> 12) as i64);
        let lo = (va & 0xfff) as i32;
        self.a.ldr_h(Width::W, T_E, CHAIN_TMP, lo);
        self.a.add_imm(Size::W, T_E, T_E, 1);
        self.a.str_h(Width::W, T_E, CHAIN_TMP, lo);
    }

    /// `rd` = the address of page-aligned `offset` in the runtime region.
    fn runtime_page(&mut self, rd: Reg, offset: usize) {
        match self.space {
            Space::Low32 => self.a.add_imm(Size::X, rd, STATE, (offset - layout::STATE) as u32),
            Space::Full48 => {
                let pc = self.block_va + 4 * self.a.pos() as u64;
                self.a.adrp_offset(rd, (self.space.va(offset) >> 12) as i64 - (pc >> 12) as i64);
            }
        }
    }

    fn goto(&mut self, eip: u32) {
        if self.counters.is_some() {
            self.exits.push(eip);
            self.bump(self.exits.len());
        }
        if eip == self.lp.start && self.page.is_some() {
            if let Some((head, h)) = self.lp.head
                && self.x87.fits(&h)
            {
                let slow = self.a.label();
                self.a.ldr(Width::W, CHAIN_TMP, STATE, state::PENDING as i32);
                self.a.cbnz(Size::W, CHAIN_TMP, slow);
                self.x87_loop_back(&h);
                self.xmm_flush();
                self.bump(0);
                self.lp.counts.push(self.a.pos());
                self.a.nop();
                self.a.b(head);
                self.a.bind(slow);
            } else if self.lp.seen.is_none() && self.x87.balanced() {
                self.lp.seen = Some(self.x87);
            }
        }
        self.x87_flush();
        if self.page == Some(self.lin(eip) & !0xfff) {
            let slow = self.a.label();
            // Only a backward jump can close a loop of chained blocks.
            if eip <= self.at || self.sti_shadow {
                self.a.ldr(Width::W, CHAIN_TMP, STATE, state::PENDING as i32);
                self.a.cbnz(Size::W, CHAIN_TMP, slow);
            }
            self.chains.push((self.a.pos() as u32, eip));
            self.a.b(slow);
            self.a.bind(slow);
        } else if self.page.is_some() {
            // Another page cannot be chained, but a probe of its own predicts better than the dispatcher.
            return self.flushed(|e| {
                e.enter_page_of(eip);
                e.probe();
            });
        }
        self.flushed(|e| e.goto_dispatch(eip));
    }

    /// Ends a CALL returning to `next`, pushing the prediction `ret_predicted` checks.
    /// `inside` is the code at `next` when it is part of this translation.
    fn call_predicted(&mut self, next: u32, inside: Option<Label>, jump: impl FnOnce(&mut Self)) {
        if self.page.is_none() {
            return jump(self);
        }
        self.x87_flush();
        self.flushed(|e| {
            let go = e.a.label();
            e.a.bl(go);
            // The RET that comes back here set `CODE_PAGE` for `next`, which may be on the next page.
            let page = e.moves.map(|_| next & !0xfff);
            let page = std::mem::replace(&mut e.moves, page);
            match inside {
                Some(l) => {
                    e.returns.push(e.a.pos() as u32);
                    e.a.b(l);
                    e.goto_dispatch(next);
                }
                None => e.goto(next),
            }
            e.moves = page;
            e.a.bind(go);
            let (top, slot, tag) = (T_B, T_D, T_E);
            e.a.ldr(Width::W, top, STATE, state::RS_TOP as i32);
            e.a.add_imm(Size::W, top, top, 16);
            let ok = e.a.logic_imm(Logic::And, Size::W, top, top, layout::RSTACK_BYTES as u64 - 1);
            assert!(ok);
            e.a.str(Width::W, top, STATE, state::RS_TOP as i32);
            e.runtime_page(slot, layout::RSTACK);
            e.a.add(Size::X, slot, slot, top);
            e.a.ldr(Width::W, top, STATE, state::VEPOCH as i32);
            if e.moves.is_some() {
                e.eip_to(tag, next);
                let ok = e.a.logic_imm(Logic::Orr, Size::X, tag, tag, 1 << 32);
                assert!(ok);
            } else {
                e.a.mov_imm(Size::X, tag, next as u64 | (e.user as u64) << 32);
            }
            e.a.logic_shift(Logic::Orr, false, Size::X, tag, tag, top, Shift::Lsl, 33);
            e.a.stp_h(Size::X, tag, RA, slot, 0);
            jump(e);
        });
    }

    /// Ends a RET to `eip`, skipping the dispatcher when the newest prediction names it.
    fn ret_predicted(&mut self, eip: Reg) {
        if self.page.is_some() {
            self.a.mov(Size::W, r(0), eip);
            let eip = r(0);
            self.x87_flush();
            let (top, slot, want, host, tag) = (T_B, T_D, T_E, T_C, T_RES);
            let miss = self.a.label();
            self.a.ldr(Width::W, top, STATE, state::RS_TOP as i32);
            self.runtime_page(slot, layout::RSTACK);
            self.a.add(Size::X, slot, slot, top);
            self.a.ldp_h(Size::X, want, host, slot, 0);
            self.a.sub_imm(Size::W, top, top, 16);
            let ok = self.a.logic_imm(Logic::And, Size::W, top, top, layout::RSTACK_BYTES as u64 - 1);
            assert!(ok);
            self.a.str(Width::W, top, STATE, state::RS_TOP as i32);
            // An interrupt a TPR write just unmasked must arrive before the caller
            // runs on: NT 4 completes synchronous IRPs in the APC it triggers.
            self.a.ldr(Width::W, top, STATE, state::PENDING as i32);
            self.a.cbnz(Size::W, top, miss);
            self.a.ldr(Width::W, top, STATE, state::VEPOCH as i32);
            self.a.mov_imm(Size::X, tag, (self.user as u64) << 32);
            self.a.logic_shift(Logic::Orr, false, Size::X, tag, tag, eip, Shift::Lsl, 0);
            self.a.logic_shift(Logic::Orr, false, Size::X, tag, tag, top, Shift::Lsl, 33);
            self.a.eor(Size::X, tag, tag, want);
            self.a.cbnz(Size::X, tag, miss);
            self.enter_page(eip);
            self.a.ret_to(host);
            self.a.bind(miss);
            return self.flushed(|e| e.goto_indirect(eip));
        }
        self.goto_indirect(eip);
    }

    fn sti(&mut self) {
        self.a.movz(Size::W, T_B, 1, 0);
        self.a.str(Width::W, T_B, STATE, state::IF_FLAG as i32);
        let none = self.a.label();
        self.a.ldr(Width::W, T_C, STATE, state::IRQ as i32);
        self.a.cbz(Size::W, T_C, none);
        self.a.str(Width::W, T_B, STATE, state::PENDING as i32);
        self.a.bind(none);
    }

    /// Jumps through the dispatcher even within the page, so it can check for interrupts.
    fn goto_dispatch(&mut self, eip: u32) {
        self.x87_flush();
        self.eip_to(r(0), eip);
        let off = self.branch_offset(self.dispatch_va);
        self.a.b_offset(off);
    }

    /// Like `goto_reg` for indirect branches that keep the CPL, probing the
    /// dispatcher's EIP cache here so each site has its own `br` to predict.
    fn goto_indirect(&mut self, eip: Reg) {
        if eip != r(0) {
            self.a.mov(Size::W, r(0), eip);
        }
        self.x87_flush();
        if self.page.is_some() {
            self.enter_page(r(0));
        }
        self.probe();
    }

    /// Goes to the address in W0, where `CODE_PAGE` already is.
    fn probe(&mut self) {
        if self.page.is_some() {
            let slow = self.a.label();
            let (tag, slot, epoch, base) = (r(6), r(7), r(3), r(2));
            self.a.ldr(Width::W, CHAIN_TMP, STATE, state::PENDING as i32);
            self.a.cbnz(Size::W, CHAIN_TMP, slow);
            // User code is never on global pages; kernel code nearly always is.
            if self.user {
                let ok = self.a.logic_imm(Logic::Orr, Size::X, tag, r(0), 1 << 32);
                assert!(ok);
                self.a.ldr(Width::W, epoch, STATE, state::VEPOCH as i32);
            } else {
                let ok = self.a.logic_imm(Logic::Orr, Size::X, tag, r(0), 1 << 33);
                assert!(ok);
                self.a.ldr(Width::W, epoch, STATE, state::GEPOCH as i32);
            }
            self.a.logic_shift(Logic::Orr, false, Size::X, tag, tag, epoch, Shift::Lsl, 34);
            self.a.logic_shift(Logic::Eor, false, Size::W, slot, r(0), r(0), Shift::Lsr, 16);
            let ok = self.a.logic_imm(Logic::And, Size::W, slot, slot, layout::VLOOKUP_ENTRIES as u64 - 1);
            assert!(ok);
            self.a.ldr(Width::X, base, STATE, state::VLOOKUP as i32);
            self.a.add_shift(Size::X, slot, base, slot, Shift::Lsl, 4);
            self.a.ldp_h(Size::X, r(4), r(5), slot, 0);
            self.a.eor(Size::X, r(4), r(4), tag);
            self.a.cbnz(Size::X, r(4), slow);
            self.a.br(r(5));
            self.a.bind(slow);
        }
        self.flushed(|e| e.goto_reg(r(0)));
    }

    fn goto_reg(&mut self, eip: Reg) {
        if eip != r(0) {
            self.a.mov(Size::W, r(0), eip);
        }
        self.x87_flush();
        let off = self.branch_offset(self.dispatch_va);
        self.a.b_offset(off);
    }

    /// Branches to `slow` unless memory at linear `at` holds `bytes` (1 to 15),
    /// for the part of an instruction that lies on the next page. NZCV stays.
    fn check_code_bytes(&mut self, at: u32, bytes: &[u8], slow: Label) {
        self.eip_to(T_ADDR, at);
        for (i, chunk) in bytes.chunks(8).enumerate() {
            let mut want = 0u64;
            for (j, &b) in chunk.iter().enumerate() {
                want |= (b as u64) << (8 * j);
            }
            self.a.ldr(Width::X, T_B, T_ADDR, 8 * i as i32);
            let drop = 64 - 8 * chunk.len() as u32;
            if drop != 0 {
                self.a.lsl_imm(Size::X, T_B, T_B, drop);
            }
            self.a.mov_imm(Size::X, T_C, want << drop);
            self.a.eor(Size::X, T_B, T_B, T_C);
            self.a.cbnz(Size::X, T_B, slow);
        }
    }

    /// Ends the block in cold code after `insn` at `eip`.
    fn end_after(&mut self, eip: u32, insn: &Insn) {
        if self.window.is_some() {
            return self.leave_window(eip, insn.len);
        }
        self.eip_to(T_A, eip.wrapping_add(insn.len as u32));
        self.goto_indirect(T_A);
    }

    /// Leaves for the interpreter at `eip` from `slow`, in cold code.
    fn cold_exit(&mut self, slow: Label, eip: u32) {
        self.defer(move |e| {
            e.a.bind(slow);
            e.exit_interp(eip);
        });
    }

    /// Emits `f` after the block's hot path, with the x87 state as it is now.
    fn defer(&mut self, f: impl FnOnce(&mut Emit) + 'static) {
        self.defer_with(self.xmm, f);
    }

    /// `defer` for a path that leaves with the XMM registers as `xmm` says.
    fn defer_with(&mut self, xmm: XmmCache, f: impl FnOnce(&mut Emit) + 'static) {
        self.cold.push((self.a.pos(), self.x87, xmm, Box::new(f)));
    }

    fn emit_cold(&mut self) {
        let mut i = 0;
        while i < self.cold.len() {
            let (_, x87, xmm, f) = std::mem::replace(&mut self.cold[i], (0, Default::default(), Default::default(), Box::new(|_| {})));
            let saved = std::mem::replace(&mut self.x87, x87);
            let saved_xmm = std::mem::replace(&mut self.xmm, xmm);
            let sse = (self.fp_mode, self.sse_checked, self.mmx_known);
            (self.fp_mode, self.sse_checked, self.mmx_known) = (FpMode::Unknown, 0, None);
            self.fold = None;
            self.linear = false;
            f(self);
            self.x87 = saved;
            self.xmm = saved_xmm;
            (self.fp_mode, self.sse_checked, self.mmx_known) = sse;
            i += 1;
        }
        self.cold.clear();
    }

    /// Drops the code from word `start` on, with what refers to it.
    fn truncate_to(&mut self, start: usize) {
        self.a.truncate(start);
        self.chains.retain(|&(w, _)| (w as usize) < start);
        self.lp.counts.retain(|&w| w < start);
        match self.starts.iter().find(|m| m.0 == start) {
            Some(&(_, n)) => self.cold.truncate(n),
            None => self.cold.retain(|c| c.0 < start),
        }
    }

    /// Knows nothing of the x87, MMX and SSE state from here on.
    fn forget_x87(&mut self) {
        (self.x87, self.xmm) = (Default::default(), Default::default());
        (self.fp_mode, self.sse_checked, self.mmx_known) = (FpMode::Unknown, 0, None);
    }

    /// Drops the code from an STI on and leaves the STI to the interpreter,
    /// which runs the instruction after it before taking interrupts.
    fn back_to_sti(&mut self, (start, eip, insns, nb): (usize, u32, usize, usize), pc: &mut u32, n: &mut usize, boundaries: &mut Vec<(u32, u32)>) {
        self.truncate_to(start);
        boundaries.truncate(nb + 1);
        *pc = eip;
        *n = insns;
        self.exit_interp(eip);
    }

    /// Like `check_code_bytes` for bytes on one page starting at `at`, never
    /// loading outside that page.
    fn check_bytes_in_page(&mut self, at: u32, bytes: &[u8], slow: Label) {
        let full = bytes.len() / 8 * 8;
        if full > 0 {
            self.check_code_bytes(at, &bytes[..full], slow);
        }
        let rest = &bytes[full..];
        if rest.is_empty() {
            return;
        }
        let end = at.wrapping_add(bytes.len() as u32);
        let from = end.wrapping_sub(8);
        if from & !0xfff == at & !0xfff {
            let mut want = 0u64;
            for (j, &b) in rest.iter().enumerate() {
                want |= (b as u64) << (8 * (8 - rest.len() + j));
            }
            let drop = 64 - 8 * rest.len() as u32;
            self.eip_to(T_ADDR, from);
            self.a.ldr(Width::X, T_B, T_ADDR, 0);
            self.a.lsr_imm(Size::X, T_B, T_B, drop);
            self.a.mov_imm(Size::X, T_C, want >> drop);
            self.a.eor(Size::X, T_B, T_B, T_C);
            self.a.cbnz(Size::X, T_B, slow);
        } else {
            self.check_code_bytes(at.wrapping_add(full as u32), rest, slow);
        }
    }

    fn exit_with(&mut self, eip: u32, why: u32) {
        self.x87_flush();
        self.eip_to(r(0), eip);
        self.a.movz(Size::W, r(1), why, 0);
        let off = self.branch_offset(self.exit_va);
        self.a.b_offset(off);
    }

    /// Bit 0 of `dst` becomes 1 when the last result's low byte has odd parity,
    /// that is when PF is clear. NZCV holds guest flags, so this avoids it.
    fn pf_result(&self) -> Reg {
        if self.window.is_some() { runtime::long::PF_RESULT } else { PF_RESULT }
    }

    fn parity_odd(&mut self, dst: Reg) {
        self.a.ubfx(Size::W, dst, self.pf_result(), 0, 8);
        for sh in [4, 2, 1] {
            self.a.logic_shift(a64::Logic::Eor, false, Size::W, dst, dst, dst, Shift::Lsr, sh);
        }
    }

    fn exit_interp(&mut self, eip: u32) {
        if self.window.is_some() {
            return self.leave_window(eip, 0);
        }
        self.x87_flush();
        self.eip_to(r(0), eip);
        self.a.movz(Size::W, r(1), reason::INTERP, 0);
        let off = self.branch_offset(self.exit_va);
        self.a.b_offset(off);
    }

    fn add_const(&mut self, dst: Reg, src: Reg, v: u32) {
        if v == 0 {
            if dst != src {
                self.a.mov(Size::W, dst, src);
            }
        } else if v < 4096 {
            self.a.add_imm(Size::W, dst, src, v);
        } else if v.wrapping_neg() < 4096 {
            self.a.sub_imm(Size::W, dst, src, v.wrapping_neg());
        } else {
            self.a.mov_imm(Size::W, T_D, v as u64);
            self.a.add(Size::W, dst, src, T_D);
        }
    }

    /// Like `ea`, but the next `load`/`store` address memory from guest registers.
    /// Past 4 GiB, where x86 wraps, that faults and the host interprets it.
    fn ea_fold(&mut self, insn: &Insn, m: &MemOperand) -> bool {
        if !(self.fold_ok && insn.addr32 && insn.seg_override.is_none_or(|s| s < 4)) {
            return self.ea(insn, m);
        }
        let disp = m.disp as i32;
        let base = match (m.base, m.index) {
            (NO_REG, NO_REG) => return self.ea(insn, m),
            (b, NO_REG) => guest_reg(b as usize),
            (NO_REG, i) => {
                self.a.lsl_imm(Size::W, T_ADDR, guest_reg(i as usize), m.scale as u32);
                T_ADDR
            }
            (b, i) => {
                self.a.add_shift(Size::W, T_ADDR, guest_reg(b as usize), guest_reg(i as usize), Shift::Lsl, m.scale as u32);
                T_ADDR
            }
        };
        // Sums of guest values stay 32-bit, so they wrap as on x86; only the
        // final offset in the access itself can pass 4 GiB.
        let (base, off) = if (-256..4096).contains(&disp) {
            (base, disp)
        } else if disp > 0 && disp < 1 << 24 {
            self.a.add_imm(Size::W, T_ADDR, base, disp as u32 & !0xfff);
            (T_ADDR, disp & 0xfff)
        } else if disp < 0 && disp > -(1 << 24) {
            let hi = (disp.unsigned_abs() + 0xfff) & !0xfff;
            self.a.sub_imm(Size::W, T_ADDR, base, hi);
            (T_ADDR, hi as i32 + disp)
        } else {
            self.add_const(T_ADDR, base, disp as u32);
            (T_ADDR, 0)
        };
        self.fold = Some(Fold(base, off));
        true
    }

    /// The folded operand for an access of width `w`, or None after putting
    /// its address in T_ADDR when no A64 form fits.
    fn folded(&mut self, w: Width) -> Option<Fold> {
        let f = self.fold?;
        let size = match w {
            Width::B => 1,
            Width::H => 2,
            Width::W => 4,
            Width::X => 8,
        };
        let Fold(b, d) = f;
        if (d >= 0 && d % size == 0 && d / size < 4096) || (-256..256).contains(&d) {
            return Some(f);
        }
        self.fold = None;
        self.add_const(T_ADDR, b, d as u32);
        None
    }

    fn ldst_folded(&mut self, load: bool, w: Width, rt: Reg, Fold(b, d): Fold) {
        self.a.ldst(load, w, false, load && w == Width::X, rt, b, d);
    }

    /// Computes the effective (linear) address of `m` into T_ADDR; for
    /// segmented code, the offset, which `load` and `store` check and relocate.
    fn ea(&mut self, insn: &Insn, m: &MemOperand) -> bool {
        self.fold = None;
        self.linear = false;
        if self.seg.is_some() {
            self.mseg = Some(insn.seg(m));
            self.offset(m);
            if !insn.addr32 {
                self.a.uxth(T_ADDR, T_ADDR);
            }
            return true;
        }
        self.offset(m);
        if !insn.addr32 {
            self.a.uxth(T_ADDR, T_ADDR);
        }
        self.add_flat_base(insn.seg_override.unwrap_or(3) as usize);
        true
    }

    /// The linear address of `m` into T_ADDR for an access of `size` bytes, which
    /// segmented code checks here rather than in `load` and `store`.
    fn mem_ea(&mut self, insn: &Insn, m: &MemOperand, size: u32, write: bool) {
        if self.window.is_some() {
            return;
        }
        self.ea(insn, m);
        self.linearize(size, write);
    }

    /// Turns the offset in T_ADDR into a linear address, as `mem_ea` leaves it.
    fn linearize(&mut self, size: u32, write: bool) {
        if self.seg.is_some() {
            self.seg_check(size, write);
            self.a.mov(Size::W, T_ADDR, T_LIN);
            self.linear = true;
        }
    }

    /// Adds the base of `seg` to T_ADDR in flat code, where only FS and GS have one.
    fn add_flat_base(&mut self, seg: usize) {
        let base = match seg {
            4 => state::FS_BASE,
            5 => state::GS_BASE,
            _ => return,
        };
        if self.seg.is_none() {
            self.a.ldr(Width::W, T_D, STATE, base as i32);
            self.a.add(Size::W, T_ADDR, T_ADDR, T_D);
        }
    }

    /// `base + (index << scale) + disp` of `m` into T_ADDR.
    fn offset(&mut self, m: &MemOperand) {
        match (m.base, m.index) {
            (NO_REG, NO_REG) => self.a.mov_imm(Size::W, T_ADDR, m.disp as u64),
            (b, NO_REG) => self.add_const(T_ADDR, guest_reg(b as usize), m.disp),
            (NO_REG, i) => {
                self.a.mov_imm(Size::W, T_ADDR, m.disp as u64);
                self.a.add_shift(Size::W, T_ADDR, T_ADDR, guest_reg(i as usize), Shift::Lsl, m.scale as u32);
            }
            (b, i) => {
                self.a.add_shift(Size::W, T_ADDR, guest_reg(b as usize), guest_reg(i as usize), Shift::Lsl, m.scale as u32);
                self.add_const(T_ADDR, T_ADDR, m.disp);
            }
        }
    }

    /// Puts the linear address of a `w`-sized access at offset T_ADDR in
    /// segment `mseg` into T_LIN, leaving for the interpreter, which raises the
    /// fault, when the segment's limit or type does not allow it. NZCV stays.
    fn seg_lin(&mut self, w: Width, write: bool) {
        self.seg_check(
            match w {
                Width::B => 1,
                Width::H => 2,
                Width::W => 4,
                Width::X => 8,
            },
            write,
        );
    }

    /// `seg_lin` for `size` bytes.
    fn seg_check(&mut self, size: u32, write: bool) {
        let seg = self.mseg.expect("a segmented access without a segment");
        let lim = if write { state::SEG_WLIM } else { state::SEG_RLIM } + 8 * seg;
        let slow = self.a.label();
        self.a.add_imm(Size::X, T_LIN, T_ADDR, size);
        self.a.ldr(Width::X, T_LIM, STATE, lim as i32);
        self.a.sub(Size::X, T_LIM, T_LIM, T_LIN);
        self.a.tbnz(T_LIM, 63, slow);
        self.a.ldr(Width::X, T_LIM, STATE, (state::SEG_LO + 8 * seg) as i32);
        self.a.sub(Size::X, T_LIM, T_ADDR, T_LIM);
        self.a.tbnz(T_LIM, 63, slow);
        self.a.ldr(Width::W, T_LIM, STATE, state::seg_base(seg) as i32);
        self.a.add(Size::W, T_LIN, T_ADDR, T_LIM);
        self.cold_exit(slow, self.at);
    }

    fn load(&mut self, w: Width, dst: Reg) {
        if self.seg.is_some() && !self.linear {
            self.seg_lin(w, false);
            return self.a.ldr(w, dst, T_LIN, 0);
        }
        match self.folded(w) {
            Some(f) => self.ldst_folded(true, w, dst, f),
            None => self.a.ldr(w, dst, T_ADDR, 0),
        }
    }

    /// A sign-extending 8- or 16-bit load into a W register.
    fn load_signed(&mut self, w: Width, dst: Reg) {
        if self.seg.is_some() && !self.linear {
            self.seg_lin(w, false);
            return self.a.ldrs(w, Size::W, dst, T_LIN, 0);
        }
        match self.folded(w) {
            Some(Fold(b, d)) => self.a.ldst(true, w, true, false, dst, b, d),
            None => self.a.ldrs(w, Size::W, dst, T_ADDR, 0),
        }
    }

    fn store(&mut self, w: Width, src: Reg) {
        self.stored = true;
        if self.seg.is_some() && !self.linear {
            self.seg_lin(w, true);
            return self.a.str(w, src, T_LIN, 0);
        }
        match self.folded(w) {
            Some(f) => self.ldst_folded(false, w, src, f),
            None => self.a.str(w, src, T_ADDR, 0),
        }
    }

    fn read_r8(&mut self, n: usize, dst: Reg) {
        self.a.ubfx(Size::W, dst, guest_reg(n & 3), if n < 4 { 0 } else { 8 }, 8);
    }

    fn write_r8(&mut self, n: usize, src: Reg) {
        self.a.bfi(Size::W, guest_reg(n & 3), src, if n < 4 { 0 } else { 8 }, 8);
    }

    fn set_af(&mut self, a: Reg, b: Reg, res: Reg) {
        self.a.eor(Size::W, AF_AUX, a, b);
        self.a.eor(Size::W, AF_AUX, AF_AUX, res);
    }

    fn needs(&self, f: u8) -> bool {
        self.need & f != 0
    }

    fn result_flags(&mut self, a: Reg, b: Reg, logic: bool) {
        self.result_flags_of(T_RES, a, b, logic);
    }

    fn result_flags_of(&mut self, res: Reg, a: Reg, b: Reg, logic: bool) {
        if self.needs(flags::PF) {
            self.a.mov(Size::W, PF_RESULT, res);
        }
        if self.needs(flags::AF) {
            if logic {
                self.a.mov(Size::W, AF_AUX, ZR);
            } else {
                self.set_af(a, b, res);
            }
        }
    }

    /// Where a 32-bit ALU op writing guest register `n` may put its result:
    /// the register itself, unless AF still needs an operand it would overwrite.
    fn alu_dst(&self, n: usize, a: Reg, b: Reg) -> Reg {
        let d = guest_reg(n);
        if self.needs(flags::AF) && (d == a || d == b) { T_RES } else { d }
    }

    /// Group-1 operation `op` on 32-bit values; result in T_RES, flags in NZCV.
    fn alu32(&mut self, op: usize, a: Reg, b: Reg) -> bool {
        self.alu32_to(op, T_RES, a, b)
    }

    /// `alu32` with the result in `d`, which may be `a` or `b` only while AF is dead.
    fn alu32_to(&mut self, op: usize, d: Reg, a: Reg, b: Reg) -> bool {
        let nzcv = self.needs(flags::NZCV);
        match op {
            0 if nzcv => {
                self.a.adds(Size::W, d, a, b);
                self.a.cfinv();
            }
            0 => self.a.add(Size::W, d, a, b),
            1 | 4 | 6 => {
                match op {
                    1 => self.a.orr(Size::W, d, a, b),
                    4 => self.a.and(Size::W, d, a, b),
                    _ => self.a.eor(Size::W, d, a, b),
                }
                if nzcv {
                    self.a.tst(Size::W, d, d);
                    self.a.cfinv();
                }
                self.result_flags_of(d, a, b, true);
                return true;
            }
            2 => {
                self.a.cfinv();
                self.a.adcs(Size::W, d, a, b);
                self.a.cfinv();
            }
            3 => self.a.sbcs(Size::W, d, a, b),
            _ if nzcv => self.a.subs(Size::W, d, a, b),
            _ => self.a.sub(Size::W, d, a, b),
        }
        self.result_flags_of(d, a, b, false);
        true
    }

    /// `alu32` with an immediate `b`, when an A64 immediate form fits and AF,
    /// which needs `b` in a register, is dead. False when nothing was emitted.
    fn alu32_imm(&mut self, op: usize, d: Reg, a: Reg, b: u32) -> bool {
        if self.needs(flags::AF) || matches!(op, 2 | 3) {
            return false;
        }
        let nzcv = self.needs(flags::NZCV);
        let arith_ok = b < 4096 || (b & 0xfff == 0 && b >> 12 < 4096);
        match op {
            0 if arith_ok && nzcv => {
                self.a.adds_imm(Size::W, d, a, b);
                self.a.cfinv();
            }
            0 if arith_ok => self.a.add_imm(Size::W, d, a, b),
            5 | 7 if arith_ok && nzcv => self.a.subs_imm(Size::W, d, a, b),
            5 | 7 if arith_ok => self.a.sub_imm(Size::W, d, a, b),
            1 | 4 | 6 => {
                let kind = match op {
                    1 => Logic::Orr,
                    4 => Logic::And,
                    _ => Logic::Eor,
                };
                if !self.a.logic_imm(kind, Size::W, d, a, b as u64) {
                    return false;
                }
                if nzcv {
                    self.a.tst(Size::W, d, d);
                    self.a.cfinv();
                }
            }
            _ => return false,
        }
        if self.needs(flags::PF) {
            self.a.mov(Size::W, PF_RESULT, d);
        }
        true
    }

    fn alu8(&mut self, op: usize, a: Reg, b: Reg) -> bool {
        self.alu_narrow(op, a, b, 24)
    }

    /// Group-1 operation on the low 32 - `shift` bits of `a` and `b`, done in
    /// the top bits so NZCV come out right.
    fn alu_narrow(&mut self, op: usize, a: Reg, b: Reg, shift: u32) -> bool {
        if op == 2 || op == 3 {
            self.adc_sbb_narrow(op == 3, a, b, 32 - shift);
            return true;
        }
        let logic = matches!(op, 1 | 4 | 6);
        if !self.needs(flags::NZCV) {
            match op {
                0 => self.a.add(Size::W, T_RES, a, b),
                1 => self.a.orr(Size::W, T_RES, a, b),
                4 => self.a.and(Size::W, T_RES, a, b),
                6 => self.a.eor(Size::W, T_RES, a, b),
                _ => self.a.sub(Size::W, T_RES, a, b),
            }
            self.result_flags(a, b, logic);
            return true;
        }
        self.a.lsl_imm(Size::W, T_C, a, shift);
        self.a.lsl_imm(Size::W, T_D, b, shift);
        match op {
            0 => {
                self.a.adds(Size::W, T_RES, T_C, T_D);
                self.a.cfinv();
            }
            1 | 4 | 6 => {
                match op {
                    1 => self.a.orr(Size::W, T_RES, T_C, T_D),
                    4 => self.a.and(Size::W, T_RES, T_C, T_D),
                    _ => self.a.eor(Size::W, T_RES, T_C, T_D),
                }
                self.a.tst(Size::W, T_RES, T_RES);
                self.a.cfinv();
            }
            _ => self.a.subs(Size::W, T_RES, T_C, T_D),
        }
        self.a.lsr_imm(Size::W, T_RES, T_RES, shift);
        self.result_flags(a, b, logic);
        true
    }

    /// 8- or 16-bit ADC/SBB: carry from a zero-extended sum, N/Z/V from a
    /// sign-extended one through SETF8/SETF16.
    fn adc_sbb_narrow(&mut self, sub: bool, a: Reg, b: Reg, width: u32) {
        let arith = |e: &mut Self, d: Reg, x: Reg, y: Reg| {
            if sub { e.a.sub(Size::W, d, x, y) } else { e.a.add(Size::W, d, x, y) }
        };
        self.a.cset(Size::W, T_D, Cond::Lo);
        self.a.ubfx(Size::W, T_C, a, 0, width);
        self.a.ubfx(Size::W, T_RES, b, 0, width);
        arith(self, T_C, T_C, T_RES);
        arith(self, T_C, T_C, T_D);
        self.a.sbfx(Size::W, T_E, a, 0, width);
        self.a.sbfx(Size::W, T_RES, b, 0, width);
        arith(self, T_E, T_E, T_RES);
        arith(self, T_E, T_E, T_D);
        if width == 8 {
            self.a.setf8(T_E);
        } else {
            self.a.setf16(T_E);
        }
        self.a.ubfx(Size::W, T_D, T_C, width, 1);
        let ok = self.a.logic_imm(a64::Logic::Eor, Size::W, T_D, T_D, 1);
        assert!(ok);
        self.a.rmif(T_D, 63, 0b0010);
        self.a.ubfx(Size::W, T_RES, T_C, 0, width);
        self.a.mov(Size::W, PF_RESULT, T_RES);
        self.set_af(a, b, T_RES);
    }

    fn push(&mut self, value: Reg) {
        self.push_n(value, Width::W);
    }

    /// Pushes the low `w` bytes of `value`.
    fn push_n(&mut self, value: Reg, w: Width) {
        let esp = guest_reg(4);
        self.fold = None;
        self.a.sub_imm(Size::W, T_ADDR, esp, if w == Width::H { 2 } else { 4 });
        if self.stack16() {
            self.a.uxth(T_ADDR, T_ADDR);
        }
        self.mseg = Some(SS);
        self.store(w, value);
        self.set_sp(T_ADDR);
    }

    /// Pops `w` bytes into `dst`, which must not be T_ADDR.
    fn pop_n(&mut self, dst: Reg, w: Width) {
        let esp = guest_reg(4);
        self.fold = None;
        if self.stack16() {
            self.a.uxth(T_ADDR, esp);
        } else {
            self.a.mov(Size::W, T_ADDR, esp);
        }
        self.mseg = Some(SS);
        self.load(w, dst);
        self.a.add_imm(Size::W, T_ADDR, T_ADDR, if w == Width::H { 2 } else { 4 });
        self.set_sp(T_ADDR);
    }

    /// Sets ESP, or only SP for a 16-bit stack, from `v`.
    fn set_sp(&mut self, v: Reg) {
        if self.stack16() {
            self.a.bfi(Size::W, guest_reg(4), v, 0, 16);
        } else {
            self.a.mov(Size::W, guest_reg(4), v);
        }
    }

    /// Reads the r/m32 operand into a register (T_A for memory).
    fn rm32(&mut self, insn: &Insn) -> Option<Reg> {
        match insn.mem {
            Some(m) => {
                if !self.ea(insn, &m) {
                    return None;
                }
                self.load(Width::W, T_A);
                Some(T_A)
            }
            None => Some(guest_reg(insn.rm())),
        }
    }

    fn rm8(&mut self, insn: &Insn) -> Option<Reg> {
        match insn.mem {
            Some(m) => {
                if !self.ea_fold(insn, &m) {
                    return None;
                }
                self.load(Width::B, T_A);
            }
            None => self.read_r8(insn.rm(), T_A),
        }
        Some(T_A)
    }

    fn read_gpr(&mut self, w: Ow, n: usize, scratch: Reg) -> Reg {
        match w {
            Ow::D => guest_reg(n),
            Ow::B => {
                self.read_r8(n, scratch);
                scratch
            }
            Ow::H => {
                self.a.uxth(scratch, guest_reg(n));
                scratch
            }
        }
    }

    /// `read_gpr` for an operand of group-1 `op`: with NZCV dead only its low
    /// bits matter (but ADC/SBB's carry), so AL..BL and 16-bit registers are used in place.
    fn read_alu_operand(&mut self, op: usize, w: Ow, n: usize, scratch: Reg) -> Reg {
        let in_place = match w {
            Ow::D => true,
            Ow::H => true,
            Ow::B => n < 4,
        };
        if in_place && !self.needs(flags::NZCV) && !matches!(op, 2 | 3) { guest_reg(n) } else { self.read_gpr(w, n, scratch) }
    }

    fn write_gpr(&mut self, w: Ow, n: usize, src: Reg) {
        match w {
            Ow::D => {
                if guest_reg(n) != src {
                    self.a.mov(Size::W, guest_reg(n), src);
                }
            }
            Ow::B => self.write_r8(n, src),
            Ow::H => self.a.bfi(Size::W, guest_reg(n), src, 0, 16),
        }
    }

    fn alu(&mut self, op: usize, w: Ow, a: Reg, b: Reg) -> bool {
        match w {
            Ow::D => self.alu32(op, a, b),
            Ow::H => self.alu_narrow(op, a, b, 16),
            Ow::B => self.alu_narrow(op, a, b, 24),
        }
    }

    /// With `probe`, a memory operand is written back first, so the later store
    /// cannot fault after an instruction that reads the flags has changed them.
    fn rm_w(&mut self, insn: &Insn, w: Ow, probe: bool) -> Option<Reg> {
        match insn.mem {
            Some(m) => {
                if !self.ea_fold(insn, &m) {
                    return None;
                }
                self.load(w.mem(), T_A);
                if probe {
                    self.store(w.mem(), T_A);
                }
                Some(T_A)
            }
            None => Some(self.read_gpr(w, insn.rm(), T_A)),
        }
    }

    fn write_rm(&mut self, insn: &Insn, w: Ow, src: Reg) {
        match insn.mem {
            Some(_) => self.store(w.mem(), src),
            None => self.write_gpr(w, insn.rm(), src),
        }
    }

    /// Sets NZCV from T_RES, with x86 CF in T_B and OF in T_C (each 0 or 1).
    fn shift_flags(&mut self) {
        if !self.needs(flags::NZCV) {
            if self.needs(flags::PF) {
                self.a.mov(Size::W, PF_RESULT, T_RES);
            }
            return;
        }
        self.a.tst(Size::W, T_RES, T_RES);
        let ok = self.a.logic_imm(a64::Logic::Eor, Size::W, T_B, T_B, 1);
        assert!(ok);
        self.a.logic_shift(a64::Logic::Orr, false, Size::W, T_C, T_C, T_B, Shift::Lsl, 1);
        self.a.rmif(T_C, 0, 0b0011);
        self.a.mov(Size::W, PF_RESULT, T_RES);
    }

    fn shift_cl(&mut self, kind: usize, a: Reg) {
        let n = T_D;
        let ok = self.a.logic_imm(a64::Logic::And, Size::W, n, guest_reg(1), 31);
        assert!(ok);
        match kind {
            4 | 6 => {
                self.a.lslv(Size::W, T_RES, a, n);
                self.a.movz(Size::W, T_C, 32, 0);
                self.a.sub(Size::W, T_C, T_C, n);
                self.a.lsrv(Size::W, T_B, a, T_C);
                self.a.lsr_imm(Size::W, T_C, T_RES, 31);
            }
            5 => {
                self.a.lsrv(Size::W, T_RES, a, n);
                self.a.sub_imm(Size::W, T_C, n, 1);
                self.a.lsrv(Size::W, T_B, a, T_C);
                self.a.lsr_imm(Size::W, T_C, a, 31);
            }
            _ => {
                self.a.asrv(Size::W, T_RES, a, n);
                self.a.sub_imm(Size::W, T_C, n, 1);
                self.a.asrv(Size::W, T_B, a, T_C);
                self.a.mov(Size::W, T_C, ZR);
            }
        }
        let ok = self.a.logic_imm(a64::Logic::And, Size::W, T_B, T_B, 1);
        assert!(ok);
        if matches!(kind, 4 | 6) {
            self.a.eor(Size::W, T_C, T_C, T_B);
        }
        self.shift_flags();
    }

    /// Signed 32x32 multiply into `dst`, with x86 IMUL flags.
    fn imul32(&mut self, dst: Reg, a: Reg, b: Reg) {
        if self.need == 0 {
            self.a.mul(Size::W, dst, a, b);
            return;
        }
        self.a.smull(T_RES, a, b);
        self.a.addsub_ext(Size::X, true, true, ZR, T_RES, T_RES, Extend::Sxtw, 0);
        self.a.cset(Size::W, T_B, Cond::Ne);
        self.a.tst(Size::W, T_RES, T_RES);
        self.a.movz(Size::W, T_C, 2, 0);
        self.a.sub(Size::W, T_C, T_C, T_B);
        self.a.rmif(T_C, 0, 0b0011);
        self.a.mov(Size::W, PF_RESULT, T_RES);
        self.a.mov(Size::W, AF_AUX, ZR);
        self.a.mov(Size::W, dst, T_RES);
    }

    fn shift_imm(&mut self, kind: usize, dst: Reg, a: Reg, n: u32) -> bool {
        let n = n & 31;
        if n == 0 {
            if dst != a {
                self.a.mov(Size::W, dst, a);
            }
            return true;
        }
        if !self.needs(flags::NZCV) {
            let out = if self.needs(flags::PF) { T_RES } else { dst };
            match kind {
                4 | 6 => self.a.lsl_imm(Size::W, out, a, n),
                5 => self.a.lsr_imm(Size::W, out, a, n),
                7 => self.a.asr_imm(Size::W, out, a, n),
                _ => return false,
            }
            if out == T_RES {
                self.a.mov(Size::W, PF_RESULT, T_RES);
                if dst != T_RES {
                    self.a.mov(Size::W, dst, T_RES);
                }
            }
            return true;
        }
        match kind {
            4 | 6 => {
                self.a.lsl_imm(Size::W, T_RES, a, n);
                self.a.ubfx(Size::W, T_B, a, 32 - n, 1);
                self.a.lsr_imm(Size::W, T_C, T_RES, 31);
                self.a.eor(Size::W, T_C, T_C, T_B);
            }
            5 => {
                self.a.lsr_imm(Size::W, T_RES, a, n);
                self.a.ubfx(Size::W, T_B, a, n - 1, 1);
                self.a.lsr_imm(Size::W, T_C, a, 31);
            }
            7 => {
                self.a.asr_imm(Size::W, T_RES, a, n);
                self.a.ubfx(Size::W, T_B, a, n - 1, 1);
                self.a.mov(Size::W, T_C, ZR);
            }
            _ => return false,
        }
        self.a.tst(Size::W, T_RES, T_RES);
        let ok = self.a.logic_imm(a64::Logic::Eor, Size::W, T_B, T_B, 1);
        assert!(ok);
        self.a.logic_shift(a64::Logic::Orr, false, Size::W, T_C, T_C, T_B, Shift::Lsl, 1);
        self.a.rmif(T_C, 0, 0b0011);
        self.a.mov(Size::W, PF_RESULT, T_RES);
        if dst != T_RES {
            self.a.mov(Size::W, dst, T_RES);
        }
        true
    }

    /// MOVS/STOS/LODS/CMPS/SCAS with optional REP/REPE/REPNE. DF=1 falls
    /// back to the interpreter at run time.
    fn string_op(&mut self, insn: &Insn) {
        let op = insn.op;
        self.need = flags::ALL;
        let w = Ow::of(op, insn.op32);
        let n = match w {
            Ow::B => 1,
            Ow::H => 2,
            Ow::D => 4,
        };
        let (back, done) = (self.a.label(), self.a.label());
        self.a.ldr(Width::W, T_D, STATE, state::DF as i32);
        self.a.cbnz(Size::W, T_D, back);
        self.string_loop(insn, w, n, false);
        self.a.b(done);
        self.a.bind(back);
        self.string_loop(insn, w, n, true);
        self.a.bind(done);
    }

    /// One string instruction (with its REP loop) stepping forward, or back for DF = 1.
    fn string_loop(&mut self, insn: &Insn, w: Ow, n: u32, back: bool) {
        let op = insn.op;
        let (esi, edi, ecx) = (guest_reg(6), guest_reg(7), guest_reg(1));
        let rep = insn.rep != Rep::None;
        let compares = matches!(op, 0xa6 | 0xa7 | 0xae | 0xaf);
        let (top, done) = (self.a.label(), self.a.label());
        let step = |e: &mut Self, r: Reg| {
            if back {
                e.a.sub_imm(Size::W, r, r, n);
            } else {
                e.a.add_imm(Size::W, r, r, n);
            }
        };
        if rep && matches!(op, 0xa4 | 0xa5 | 0xaa | 0xab) {
            self.bulk_string(op, w, n, back);
        }
        self.a.bind(top);
        if rep {
            self.a.cbz(Size::W, ecx, done);
        }
        match op {
            0xa4 | 0xa5 => {
                self.a.ldr(w.mem(), T_A, esi, 0);
                self.a.str(w.mem(), T_A, edi, 0);
                step(self, esi);
                step(self, edi);
            }
            0xaa | 0xab => {
                let v = self.read_gpr(w, 0, T_A);
                self.a.str(w.mem(), v, edi, 0);
                step(self, edi);
            }
            0xac | 0xad => {
                self.a.ldr(w.mem(), T_A, esi, 0);
                self.write_gpr(w, 0, T_A);
                step(self, esi);
            }
            0xa6 | 0xa7 => {
                self.a.ldr(w.mem(), T_A, esi, 0);
                self.a.ldr(w.mem(), T_B, edi, 0);
                step(self, esi);
                step(self, edi);
            }
            _ => {
                self.a.ldr(w.mem(), T_B, edi, 0);
                step(self, edi);
            }
        }
        if rep {
            self.a.sub_imm(Size::W, ecx, ecx, 1);
        }
        if compares {
            let a = if matches!(op, 0xae | 0xaf) { self.read_gpr(w, 0, T_A) } else { T_A };
            self.alu(7, w, a, T_B);
            match insn.rep {
                Rep::Rep => self.a.b_cond(Cond::Eq, top),
                Rep::Repne => self.a.b_cond(Cond::Ne, top),
                Rep::None => {}
            }
        } else if rep {
            self.a.b(top);
        }
        self.a.bind(done);
    }

    /// REP MOVS/STOS 16 bytes at a time while that much is left. Single
    /// registers keep MMIO syndromes valid; registers advance after each chunk.
    fn bulk_string(&mut self, op: u16, w: Ow, n: u32, back: bool) {
        let (esi, edi, ecx) = (guest_reg(6), guest_reg(7), guest_reg(1));
        let per = 16 / n;
        let (top, out) = (self.a.label(), self.a.label());
        if matches!(op, 0xa4 | 0xa5) {
            // Less than 16 bytes ahead of the source, a copy must see each
            // element's copy. Less than 16 bytes behind, a chunk's first store
            // would change its source before the second one page-faults, after
            // which the instruction starts over from there.
            self.a.sub(Size::W, T_B, edi, esi);
            self.a.add_imm(Size::W, T_B, T_B, 15);
            self.a.lsr_imm(Size::W, T_B, T_B, 5);
            self.a.cbz(Size::W, T_B, out);
        } else {
            let v = self.read_gpr(w, 0, T_A);
            match w {
                Ow::B => {
                    self.a.mov_imm(Size::X, T_C, 0x0101_0101_0101_0101);
                    self.a.uxtb(T_B, v);
                    self.a.mul(Size::X, T_B, T_B, T_C);
                }
                Ow::H => {
                    self.a.mov_imm(Size::X, T_C, 0x0001_0001_0001_0001);
                    self.a.uxth(T_B, v);
                    self.a.mul(Size::X, T_B, T_B, T_C);
                }
                Ow::D => {
                    self.a.mov(Size::W, T_B, v);
                    self.a.logic_shift(Logic::Orr, false, Size::X, T_B, T_B, T_B, Shift::Lsl, 32);
                }
            }
        }
        // Backwards, a chunk ends with the element at ESI/EDI.
        let lo = if back { n as i32 - 16 } else { 0 };
        self.a.bind(top);
        self.a.sub_imm(Size::W, T_C, ecx, per);
        self.a.tbnz(T_C, 31, out);
        if matches!(op, 0xa4 | 0xa5) {
            self.a.ldr(Width::X, T_A, esi, lo);
            self.a.ldr(Width::X, T_D, esi, lo + 8);
            self.a.str(Width::X, T_A, edi, lo);
            self.a.str(Width::X, T_D, edi, lo + 8);
            if back {
                self.a.sub_imm(Size::W, esi, esi, 16);
            } else {
                self.a.add_imm(Size::W, esi, esi, 16);
            }
        } else {
            self.a.str(Width::X, T_B, edi, lo);
            self.a.str(Width::X, T_B, edi, lo + 8);
        }
        if back {
            self.a.sub_imm(Size::W, edi, edi, 16);
        } else {
            self.a.add_imm(Size::W, edi, edi, 16);
        }
        self.a.mov(Size::W, ecx, T_C);
        self.a.b(top);
        self.a.bind(out);
    }

    /// 32-bit DIV/IDIV; division by zero and quotient overflow go to the
    /// interpreter, which raises #DE.
    fn div32(&mut self, insn: &Insn, eip: u32, signed: bool) -> bool {
        let Some(d) = self.rm_w(insn, Ow::D, false) else { return false };
        let (eax, edx) = (guest_reg(0), guest_reg(2));
        let slow = self.a.label();
        let done = self.a.label();
        self.a.mov(Size::W, T_B, d);
        self.a.cbz(Size::W, T_B, slow);
        self.a.lsl_imm(Size::X, T_C, edx, 32);
        self.a.orr(Size::X, T_C, T_C, eax);
        if signed {
            self.a.sxtw(T_B, T_B);
            self.a.sdiv(Size::X, T_RES, T_C, T_B);
            self.a.sxtw(T_D, T_RES);
            self.a.eor(Size::X, T_D, T_D, T_RES);
        } else {
            self.a.udiv(Size::X, T_RES, T_C, T_B);
            self.a.lsr_imm(Size::X, T_D, T_RES, 32);
        }
        self.a.cbnz(Size::X, T_D, slow);
        self.a.msub(Size::X, T_D, T_RES, T_B, T_C);
        self.a.mov(Size::W, eax, T_RES);
        self.a.mov(Size::W, edx, T_D);
        self.cold_exit(slow, eip);
        self.a.bind(done);
        true
    }

    /// A conditional branch on condition `op & 15` to `target`, else to `next`.
    fn jcc(&mut self, op: u16, next: u32, target: u32) -> Step {
        if self.superblock {
            let not_taken = self.a.label();
            match x86_cond(op) {
                Some(c) => self.a.b_cond(c.invert(), not_taken),
                None => {
                    self.parity_odd(T_B);
                    if op & 1 == 0 {
                        self.a.tbnz(T_B, 0, not_taken);
                    } else {
                        self.a.tbz(T_B, 0, not_taken);
                    }
                }
            }
            self.goto(target);
            self.a.bind(not_taken);
            return Step::Branch;
        }
        let taken = self.a.label();
        match x86_cond(op) {
            Some(c) => self.a.b_cond(c, taken),
            None => {
                self.parity_odd(T_B);
                if op & 1 == 0 {
                    self.a.tbz(T_B, 0, taken);
                } else {
                    self.a.tbnz(T_B, 0, taken);
                }
            }
        }
        self.goto(next);
        self.a.bind(taken);
        self.goto(target);
        Step::End
    }

    fn insn(&mut self, insn: &Insn, eip: u32) -> Step {
        self.fold = None;
        self.mseg = None;
        self.linear = false;
        let next = eip.wrapping_add(insn.len as u32);
        let op = insn.op;
        let op32 = insn.op32;
        if x86::interp::tracing_exec(eip) {
            return Step::Unsupported;
        }
        if self.seg.is_some() && seg::loads_segment(insn) {
            self.x87_leave();
        }
        if let Some(step) = self.narrow_insn(insn, eip) {
            return step;
        }
        if self.smp && (insn.lock || is_mem_xchg(insn)) {
            return if self.locked(insn) { Step::Next } else { Step::Unsupported };
        }
        if let Some(step) = self.int_insn(insn, eip) {
            return step;
        }
        if let Some(step) = self.system_insn(insn, eip) {
            return step;
        }
        if self.seg.is_some() || seg::flat_shared(insn) {
            if let Some(step) = self.seg_insn(insn, eip) {
                return step;
            }
            // Real mode reaches the control and debug registers as flat code does.
            let system = !self.user && (matches!(op, 0x106 | 0x120 | 0x121 | 0x123) || (op == 0x122 && insn.reg() == 0));
            if self.seg.is_some() && !system && !seg_shared(insn) {
                return Step::Unsupported;
            }
        }
        if sse::is_sse_mmx(insn) {
            self.sse_mmx(insn, eip);
            return Step::Next;
        }
        if sse::is_sse(insn) {
            return if self.sse(insn, eip) { Step::Next } else { Step::Unsupported };
        }
        let string = matches!(op, 0xa4..=0xa7 | 0xaa..=0xaf);
        if insn.rep != Rep::None && !string {
            return Step::Unsupported;
        }
        match op {
            0x90 => {}
            0x00..=0x3f if op & 7 < 6 => {
                let aop = (op >> 3) as usize & 7;
                let w = Ow::of(op, op32);
                let writes = aop != 7;
                match op & 7 {
                    0 | 1 => {
                        let a = match insn.mem {
                            None => self.read_alu_operand(aop, w, insn.rm(), T_A),
                            Some(_) => {
                                let Some(a) = self.rm_w(insn, w, writes && matches!(aop, 2 | 3)) else { return Step::Unsupported };
                                a
                            }
                        };
                        let b = self.read_alu_operand(aop, w, insn.reg(), T_B);
                        let d = if writes && insn.mem.is_none() && matches!(w, Ow::D) { self.alu_dst(insn.rm(), a, b) } else { T_RES };
                        if d == T_RES {
                            self.alu(aop, w, a, b);
                        } else {
                            self.alu32_to(aop, d, a, b);
                        }
                        if writes && d == T_RES {
                            self.write_rm(insn, w, T_RES);
                        }
                    }
                    2 | 3 => {
                        let b = match insn.mem {
                            None => self.read_alu_operand(aop, w, insn.rm(), T_A),
                            Some(_) => {
                                let Some(b) = self.rm_w(insn, w, false) else { return Step::Unsupported };
                                b
                            }
                        };
                        let a = self.read_alu_operand(aop, w, insn.reg(), T_B);
                        let d = if writes && matches!(w, Ow::D) { self.alu_dst(insn.reg(), a, b) } else { T_RES };
                        if d == T_RES {
                            self.alu(aop, w, a, b);
                        } else {
                            self.alu32_to(aop, d, a, b);
                        }
                        if writes && d == T_RES {
                            self.write_gpr(w, insn.reg(), T_RES);
                        }
                    }
                    _ => {
                        let a = self.read_gpr(w, 0, T_A);
                        let d = if writes && matches!(w, Ow::D) { self.alu_dst(0, a, a) } else { T_RES };
                        if !(matches!(w, Ow::D) && self.alu32_imm(aop, d, a, insn.imm)) {
                            self.a.mov_imm(Size::W, T_B, insn.imm as u64 & w.mask());
                            if d == T_RES {
                                self.alu(aop, w, a, T_B);
                            } else {
                                self.alu32_to(aop, d, a, T_B);
                            }
                        }
                        if writes && d == T_RES {
                            self.write_gpr(w, 0, T_RES);
                        }
                    }
                }
            }
            0x40..=0x4f if op32 => {
                let reg = guest_reg((op & 7) as usize);
                self.inc_dec(op >= 0x48, reg, reg);
            }
            0xd7 => {
                self.a.ubfx(Size::W, T_A, guest_reg(0), 0, 8);
                self.a.add(Size::W, T_ADDR, guest_reg(3), T_A);
                self.load(Width::B, T_A);
                self.a.bfi(Size::W, guest_reg(0), T_A, 0, 8);
            }
            0x50..=0x57 if op32 => self.push(guest_reg((op & 7) as usize)),
            0x58..=0x5f if op32 => {
                let esp = guest_reg(4);
                self.a.mov(Size::W, T_ADDR, esp);
                self.load(Width::W, T_A);
                self.a.add_imm(Size::W, esp, esp, 4);
                self.a.mov(Size::W, guest_reg((op & 7) as usize), T_A);
            }
            0x68 | 0x6a if op32 => {
                let v = if op == 0x6a { insn.imm as u8 as i8 as i32 as u32 } else { insn.imm };
                self.a.mov_imm(Size::W, T_B, v as u64);
                self.push(T_B);
            }
            0x70..=0x7f | 0x180..=0x18f => {
                let rel = if op < 0x100 { insn.imm as u8 as i8 as i32 as u32 } else { insn.imm };
                return self.jcc(op, next, next.wrapping_add(rel));
            }
            0x80..=0x83 => {
                let aop = insn.reg();
                let w = Ow::of(op, op32);
                let imm = if op == 0x81 { insn.imm } else { insn.imm as u8 as i8 as i32 as u32 };
                let Some(a) = self.rm_w(insn, w, matches!(aop, 2 | 3)) else { return Step::Unsupported };
                let d = if aop != 7 && insn.mem.is_none() && matches!(w, Ow::D) { self.alu_dst(insn.rm(), a, a) } else { T_RES };
                if !(matches!(w, Ow::D) && self.alu32_imm(aop, d, a, imm)) {
                    self.a.mov_imm(Size::W, T_B, imm as u64 & w.mask());
                    if d == T_RES {
                        self.alu(aop, w, a, T_B);
                    } else {
                        self.alu32_to(aop, d, a, T_B);
                    }
                }
                if aop != 7 && d == T_RES {
                    self.write_rm(insn, w, T_RES);
                }
            }
            0x84 | 0x85 => {
                let w = Ow::of(op, op32);
                let Some(a) = self.rm_w(insn, w, false) else { return Step::Unsupported };
                let b = self.read_gpr(w, insn.reg(), T_B);
                self.alu(4, w, a, b);
            }
            0x86 | 0x87 => {
                let w = Ow::of(op, op32);
                let Some(a) = self.rm_w(insn, w, false) else { return Step::Unsupported };
                self.a.mov(Size::W, T_C, a);
                let b = self.read_gpr(w, insn.reg(), T_B);
                self.write_rm(insn, w, b);
                self.write_gpr(w, insn.reg(), T_C);
            }
            0x89 | 0x8b | 0xa1 | 0xa3 | 0xc7 if self.seg.is_none() && self.tpr_mov(insn) => {}
            0x88 | 0x89 => {
                let w = Ow::of(op, op32);
                let v = self.read_gpr(w, insn.reg(), T_B);
                match insn.mem {
                    Some(m) => {
                        if !self.ea_fold(insn, &m) {
                            return Step::Unsupported;
                        }
                        self.store(w.mem(), v);
                    }
                    None => self.write_gpr(w, insn.rm(), v),
                }
            }
            0x8b if op32 && insn.mem.is_some() => {
                let m = insn.mem.unwrap();
                if !self.ea_fold(insn, &m) {
                    return Step::Unsupported;
                }
                self.load(Width::W, guest_reg(insn.reg()));
            }
            0x8a | 0x8b => {
                let w = Ow::of(op, op32);
                let Some(v) = self.rm_w(insn, w, false) else { return Step::Unsupported };
                self.write_gpr(w, insn.reg(), v);
            }
            0x8d => {
                let Some(m) = insn.mem else { return Step::Unsupported };
                let plain = Insn { seg_override: None, ..*insn };
                if !self.ea(&plain, &m) {
                    return Step::Unsupported;
                }
                self.write_gpr(if op32 { Ow::D } else { Ow::H }, insn.reg(), T_ADDR);
            }
            0xa4..=0xa7 | 0xaa..=0xaf => self.string_op(insn),
            0xcb if op32 => {
                let esp = guest_reg(4);
                let slow = self.a.label();
                self.a.mov(Size::W, T_ADDR, esp);
                self.load(Width::W, T_A);
                self.a.ldr(Width::H, T_B, esp, 4);
                self.a.ldr(Width::W, T_C, STATE, state::CS_SEL as i32);
                self.a.eor(Size::W, T_C, T_C, T_B);
                self.a.cbnz(Size::W, T_C, slow);
                self.a.add_imm(Size::W, esp, esp, 8);
                self.goto_indirect(T_A);
                self.a.bind(slow);
                self.exit_interp(eip);
                return Step::End;
            }
            0xfe if insn.reg() < 2 => {
                let Some(a) = self.rm_w(insn, Ow::B, false) else { return Step::Unsupported };
                self.inc_dec_narrow(insn.reg() == 1, a, 8);
                self.write_rm(insn, Ow::B, T_RES);
            }
            0xfc => self.a.str(Width::W, ZR, STATE, state::DF as i32),
            0xfd => {
                self.a.movz(Size::W, T_B, 1, 0);
                self.a.str(Width::W, T_B, STATE, state::DF as i32);
            }
            0xfa | 0xfb if self.user => return Step::Unsupported,
            0xfa => self.a.str(Width::W, ZR, STATE, state::IF_FLAG as i32),
            0xfb => {
                self.sti();
                return Step::Sti;
            }
            0x98 if op32 => self.a.sxth(Size::W, guest_reg(0), guest_reg(0)),
            0x99 if op32 => self.a.asr_imm(Size::W, guest_reg(2), guest_reg(0), 31),
            0xed if !self.user => {
                let (slow, not_timer, done) = (self.a.label(), self.a.label(), self.a.label());
                self.a.ubfx(Size::W, T_B, guest_reg(2), 0, 16);
                if op32 {
                    self.a.ldr(Width::W, T_A, STATE, state::PM_PORT as i32);
                    self.a.eor(Size::W, T_A, T_A, T_B);
                    self.a.cbnz(Size::W, T_A, not_timer);
                    self.a.mrs(T_A, a64::sysreg::CNTVCT_EL0);
                    self.a.ldr(Width::X, T_B, STATE, state::PM_MUL as i32);
                    self.a.umulh(T_A, T_A, T_B);
                    self.a.ldr(Width::X, T_B, STATE, state::PM_ADD as i32);
                    self.a.add(Size::X, T_A, T_A, T_B);
                    self.a.ubfx(Size::W, guest_reg(0), T_A, 0, 24);
                    self.a.b(done);
                }
                self.a.bind(not_timer);
                let size = if op32 { 4 } else { 2 };
                self.a.ldr(Width::W, T_A, STATE, state::PORT_KEY as i32);
                self.a.eor(Size::W, T_A, T_A, T_B);
                self.a.mov_imm(Size::W, T_B, state::port_key(0, size).into());
                self.a.eor(Size::W, T_A, T_A, T_B);
                self.a.cbnz(Size::W, T_A, slow);
                self.a.ldr(Width::W, T_A, STATE, state::PORT_AT as i32);
                self.a.ldr(Width::W, T_B, STATE, state::PORT_END as i32);
                self.a.sub(Size::W, T_B, T_B, T_A);
                self.a.cbz(Size::W, T_B, slow);
                self.a.add(Size::X, T_B, STATE, T_A);
                self.a.add_imm(Size::W, T_A, T_A, size.into());
                self.a.str(Width::W, T_A, STATE, state::PORT_AT as i32);
                let w = if op32 { Ow::D } else { Ow::H };
                self.a.ldr_at(if op32 { Width::W } else { Width::H }, T_B, T_B, state::PORT_DATA as i32);
                self.write_gpr(w, 0, T_B);
                self.cold_exit(slow, eip);
                self.a.bind(done);
            }
            0x131 => {
                if self.user {
                    let slow = self.a.label();
                    self.a.ldr(Width::W, T_A, STATE, state::CR4 as i32);
                    self.a.tbnz(T_A, x86::cpu::cr4::TSD.trailing_zeros(), slow);
                    self.cold_exit(slow, eip);
                }
                if self.smp {
                    self.a.isb();
                }
                self.a.mrs(T_A, a64::sysreg::CNTVCT_EL0);
                self.a.ldr(Width::X, T_B, STATE, state::TSC_ORIGIN as i32);
                self.a.sub(Size::X, T_A, T_A, T_B);
                self.a.ldr(Width::X, T_B, STATE, state::TSC_MUL as i32);
                self.a.mul(Size::X, T_A, T_A, T_B);
                // max(now, last + 1) without a compare, since NZCV holds guest flags.
                let (g0, g2) = (guest_reg(0), guest_reg(2));
                self.a.ldr(Width::X, T_B, STATE, state::TSC_LAST as i32);
                if !self.smp {
                    self.a.add_imm(Size::X, T_B, T_B, 1);
                }
                self.a.sub(Size::X, g2, T_A, T_B);
                self.a.asr_imm(Size::X, g0, g2, 63);
                self.a.and(Size::X, g2, g2, g0);
                self.a.sub(Size::X, T_A, T_A, g2);
                self.a.str(Width::X, T_A, STATE, state::TSC_LAST as i32);
                self.a.mov(Size::W, guest_reg(0), T_A);
                self.a.lsr_imm(Size::X, guest_reg(2), T_A, 32);
            }
            0xa0..=0xa3 => {
                let w = Ow::of(op, op32);
                let m = MemOperand { base: NO_REG, index: NO_REG, scale: 0, disp: insn.imm, default_seg: 3 };
                if !self.ea(insn, &m) {
                    return Step::Unsupported;
                }
                if op < 0xa2 {
                    self.load(w.mem(), T_A);
                    self.write_gpr(w, 0, T_A);
                } else {
                    let v = self.read_gpr(w, 0, T_B);
                    self.store(w.mem(), v);
                }
            }
            0xa8 | 0xa9 => {
                let w = Ow::of(op, op32);
                let a = self.read_gpr(w, 0, T_A);
                self.a.mov_imm(Size::W, T_B, insn.imm as u64 & w.mask());
                self.alu(4, w, a, T_B);
            }
            0xb0..=0xb7 => {
                self.a.mov_imm(Size::W, T_B, insn.imm as u64 & 0xff);
                self.write_r8((op & 7) as usize, T_B);
            }
            0xb8..=0xbf if op32 => self.a.mov_imm(Size::W, guest_reg((op & 7) as usize), insn.imm as u64),
            0xb8..=0xbf => {
                self.a.mov_imm(Size::W, T_B, insn.imm as u64 & 0xffff);
                self.write_gpr(Ow::H, (op & 7) as usize, T_B);
            }
            0xc9 if op32 => {
                let ebp = guest_reg(5);
                self.a.mov(Size::W, T_ADDR, ebp);
                self.load(Width::W, T_A);
                self.a.add_imm(Size::W, guest_reg(4), ebp, 4);
                self.a.mov(Size::W, ebp, T_A);
            }
            0xd3 if op32 && matches!(insn.reg(), 4..=7) => {
                let Some(a) = self.rm_w(insn, Ow::D, true) else { return Step::Unsupported };
                let skip = self.a.label();
                let ok = self.a.logic_imm(a64::Logic::And, Size::W, T_D, guest_reg(1), 31);
                assert!(ok);
                self.a.cbz(Size::W, T_D, skip);
                self.shift_cl(insn.reg(), a);
                self.write_rm(insn, Ow::D, T_RES);
                self.a.bind(skip);
            }
            0xe3 => {
                let rel = insn.imm as u8 as i8 as i32 as u32;
                let taken = self.a.label();
                self.a.cbz(Size::W, guest_reg(1), taken);
                self.goto(next);
                self.a.bind(taken);
                self.goto(next.wrapping_add(rel));
                return Step::End;
            }
            0xe2 if insn.imm as u8 == 0xfe => return Step::Unsupported,
            0xe0..=0xe2 => {
                self.loop_cx(insn, next, next.wrapping_add(insn.imm as u8 as i8 as i32 as u32));
                return Step::End;
            }
            0x69 | 0x6b if op32 => {
                let Some(a) = self.rm_w(insn, Ow::D, false) else { return Step::Unsupported };
                let imm = if op == 0x6b { insn.imm as u8 as i8 as i32 as u32 } else { insn.imm };
                self.a.mov(Size::W, T_A, a);
                self.a.mov_imm(Size::W, T_D, imm as u64);
                self.imul32(guest_reg(insn.reg()), T_A, T_D);
            }
            0xc1 | 0xd1 if op32 => {
                let n = if op == 0xc1 { insn.imm } else { 1 };
                let kind = insn.reg();
                if !matches!(kind, 0 | 1 | 4..=7) {
                    return Step::Unsupported;
                }
                match insn.mem {
                    Some(m) => {
                        if !self.ea(insn, &m) {
                            return Step::Unsupported;
                        }
                        self.load(Width::W, T_A);
                        self.store(Width::W, T_A);
                        if !self.shift_or_rotate(kind, T_RES, T_A, n) {
                            return Step::Unsupported;
                        }
                        self.store(Width::W, T_RES);
                    }
                    None => {
                        let rg = guest_reg(insn.rm());
                        if !self.shift_or_rotate(kind, rg, rg, n) {
                            return Step::Unsupported;
                        }
                    }
                }
            }
            0xc2 | 0xc3 if op32 => {
                let esp = guest_reg(4);
                self.a.mov(Size::W, T_ADDR, esp);
                self.load(Width::W, T_A);
                let release = 4 + if op == 0xc2 { insn.imm & 0xffff } else { 0 };
                self.add_const(esp, esp, release);
                self.ret_predicted(T_A);
                return Step::End;
            }
            0xc6 if insn.reg() == 0 => {
                self.a.mov_imm(Size::W, T_B, insn.imm as u64 & 0xff);
                match insn.mem {
                    Some(m) => {
                        if !self.ea(insn, &m) {
                            return Step::Unsupported;
                        }
                        self.store(Width::B, T_B);
                    }
                    None => self.write_r8(insn.rm(), T_B),
                }
            }
            0xc7 if insn.reg() == 0 => {
                let w = Ow::of(op, op32);
                self.a.mov_imm(Size::W, T_B, insn.imm as u64 & w.mask());
                match insn.mem {
                    Some(m) => {
                        if !self.ea(insn, &m) {
                            return Step::Unsupported;
                        }
                        self.store(w.mem(), T_B);
                    }
                    None => self.write_gpr(w, insn.rm(), T_B),
                }
            }
            0xe8 if op32 => {
                self.eip_to(T_B, next);
                self.push(T_B);
                self.call_predicted(next, None, |e| e.goto(next.wrapping_add(insn.imm)));
                return Step::End;
            }
            0xe9 | 0xeb if op32 => {
                let rel = if op == 0xeb { insn.imm as u8 as i8 as i32 as u32 } else { insn.imm };
                self.goto(next.wrapping_add(rel));
                return Step::End;
            }
            0xf6 if insn.reg() < 2 => {
                let Some(a) = self.rm8(insn) else { return Step::Unsupported };
                self.a.mov_imm(Size::W, T_B, insn.imm as u64 & 0xff);
                self.alu8(4, a, T_B);
            }
            0xf7 if !op32 && insn.reg() < 2 => {
                let Some(a) = self.rm_w(insn, Ow::H, false) else { return Step::Unsupported };
                self.a.mov_imm(Size::W, T_B, insn.imm as u64 & 0xffff);
                self.alu(4, Ow::H, a, T_B);
            }
            0xf7 if op32 && !matches!(insn.reg(), 4 | 5) => match insn.reg() {
                6 | 7 => {
                    if !self.div32(insn, eip, insn.reg() == 7) {
                        return Step::Unsupported;
                    }
                }
                0 | 1 => {
                    let Some(a) = self.rm32(insn) else { return Step::Unsupported };
                    self.a.mov_imm(Size::W, T_B, insn.imm as u64);
                    self.alu32(4, a, T_B);
                }
                2 | 3 => {
                    let neg = insn.reg() == 3;
                    match insn.mem {
                        Some(m) => {
                            if !self.ea(insn, &m) {
                                return Step::Unsupported;
                            }
                            self.load(Width::W, T_A);
                            self.store(Width::W, T_A);
                            self.not_neg(neg, T_RES, T_A);
                            self.store(Width::W, T_RES);
                        }
                        None => {
                            let rg = guest_reg(insn.rm());
                            self.not_neg(neg, rg, rg);
                        }
                    }
                }
                _ => return Step::Unsupported,
            },
            0xff if op32 => match insn.reg() {
                0 | 1 => match insn.mem {
                    Some(m) => {
                        if !self.ea(insn, &m) {
                            return Step::Unsupported;
                        }
                        self.load(Width::W, T_A);
                        self.store(Width::W, T_A);
                        self.inc_dec(insn.reg() == 1, T_RES, T_A);
                        self.store(Width::W, T_RES);
                    }
                    None => {
                        let rg = guest_reg(insn.rm());
                        self.inc_dec(insn.reg() == 1, rg, rg);
                    }
                },
                2 | 4 => {
                    let Some(t) = self.rm32(insn) else { return Step::Unsupported };
                    self.a.mov(Size::W, T_C, t);
                    if insn.reg() == 2 {
                        self.eip_to(T_B, next);
                        self.push(T_B);
                        self.a.mov(Size::W, r(0), T_C);
                        self.call_predicted(next, None, |e| e.goto_indirect(r(0)));
                    } else {
                        self.goto_indirect(T_C);
                    }
                    return Step::End;
                }
                6 => {
                    let Some(v) = self.rm32(insn) else { return Step::Unsupported };
                    self.a.mov(Size::W, T_B, v);
                    self.push(T_B);
                }
                _ => return Step::Unsupported,
            },
            0x140..=0x14f if op32 => {
                let Some(v) = self.rm32(insn) else { return Step::Unsupported };
                let dst = guest_reg(insn.reg());
                match x86_cond(op) {
                    Some(c) => self.a.csel(Size::W, dst, v, dst, c),
                    None => {
                        let skip = self.a.label();
                        self.parity_odd(T_B);
                        if op & 1 == 0 {
                            self.a.tbnz(T_B, 0, skip);
                        } else {
                            self.a.tbz(T_B, 0, skip);
                        }
                        self.a.mov(Size::W, dst, v);
                        self.a.bind(skip);
                    }
                }
            }
            0x140..=0x14f => {
                let Some(v) = self.rm_w(insn, Ow::H, false) else { return Step::Unsupported };
                let (dst, skip) = (guest_reg(insn.reg()), self.a.label());
                match x86_cond(op ^ 1) {
                    Some(c) => self.a.b_cond(c, skip),
                    None => {
                        self.parity_odd(T_B);
                        if op & 1 == 0 { self.a.tbnz(T_B, 0, skip) } else { self.a.tbz(T_B, 0, skip) }
                    }
                }
                self.a.bfi(Size::W, dst, v, 0, 16);
                self.a.bind(skip);
            }
            0x190..=0x19f => {
                match x86_cond(op) {
                    Some(c) => self.a.cset(Size::W, T_B, c),
                    None => {
                        self.parity_odd(T_B);
                        let ok = self.a.logic_imm(a64::Logic::And, Size::W, T_B, T_B, 1);
                        assert!(ok);
                        if op & 1 == 0 {
                            let ok = self.a.logic_imm(a64::Logic::Eor, Size::W, T_B, T_B, 1);
                            assert!(ok);
                        }
                    }
                }
                match insn.mem {
                    Some(m) => {
                        if !self.ea(insn, &m) {
                            return Step::Unsupported;
                        }
                        self.store(Width::B, T_B);
                    }
                    None => self.write_r8(insn.rm(), T_B),
                }
            }
            0x1af if op32 => {
                let Some(b) = self.rm_w(insn, Ow::D, false) else { return Step::Unsupported };
                let dst = guest_reg(insn.reg());
                self.imul32(dst, dst, b);
            }
            0x1b6 | 0x1be => {
                let signed = op == 0x1be;
                let to = if op32 { guest_reg(insn.reg()) } else { T_A };
                match insn.mem {
                    Some(m) => {
                        if !self.ea_fold(insn, &m) {
                            return Step::Unsupported;
                        }
                        if signed {
                            self.load_signed(Width::B, to);
                        } else {
                            self.load(Width::B, to);
                        }
                    }
                    None => {
                        self.read_r8(insn.rm(), to);
                        if signed {
                            self.a.sxtb(Size::W, to, to);
                        }
                    }
                }
                if !op32 {
                    self.a.bfi(Size::W, guest_reg(insn.reg()), T_A, 0, 16);
                }
            }
            0x1b7 | 0x1bf if op32 => {
                let signed = op == 0x1bf;
                match insn.mem {
                    Some(m) => {
                        if !self.ea_fold(insn, &m) {
                            return Step::Unsupported;
                        }
                        if signed {
                            self.load_signed(Width::H, T_A);
                        } else {
                            self.load(Width::H, T_A);
                        }
                    }
                    None => {
                        let src = guest_reg(insn.rm());
                        if signed {
                            self.a.sxth(Size::W, T_A, src);
                        } else {
                            self.a.uxth(T_A, src);
                        }
                    }
                }
                self.a.mov(Size::W, guest_reg(insn.reg()), T_A);
            }
            0xd3 if op32 && insn.reg() < 2 => {
                let Some(a) = self.rm_w(insn, Ow::D, true) else { return Step::Unsupported };
                let skip = self.a.label();
                let ok = self.a.logic_imm(a64::Logic::And, Size::W, T_D, guest_reg(1), 31);
                assert!(ok);
                self.a.cbz(Size::W, T_D, skip);
                if insn.reg() == 0 {
                    self.a.neg(Size::W, T_D, T_D);
                }
                self.a.rorv(Size::W, T_RES, a, T_D);
                self.rotate_flags(insn.reg() == 0);
                self.write_rm(insn, Ow::D, T_RES);
                self.a.bind(skip);
            }
            0xf6 | 0xf7 if matches!(insn.reg(), 2 | 3) && !(op == 0xf7 && op32) => {
                let w = Ow::of(op, op32);
                let Some(a) = self.rm_w(insn, w, false) else { return Step::Unsupported };
                if insn.reg() == 3 {
                    self.alu_narrow(5, ZR, a, if w == Ow::B { 24 } else { 16 });
                } else {
                    self.a.mvn(Size::W, T_RES, a);
                }
                self.write_rm(insn, w, T_RES);
            }
            0x40..=0x4f => {
                let n = (op & 7) as usize;
                let a = self.read_gpr(Ow::H, n, T_A);
                self.inc_dec_narrow(op >= 0x48, a, 16);
                self.write_gpr(Ow::H, n, T_RES);
            }
            0xff if insn.reg() < 2 => {
                let Some(a) = self.rm_w(insn, Ow::H, false) else { return Step::Unsupported };
                self.inc_dec_narrow(insn.reg() == 1, a, 16);
                self.write_rm(insn, Ow::H, T_RES);
            }
            0x1c0 | 0x1c1 => {
                let w = Ow::of(op, op32);
                let Some(a) = self.rm_w(insn, w, true) else { return Step::Unsupported };
                self.a.mov(Size::W, T_E, a);
                let b = self.read_gpr(w, insn.reg(), T_B);
                self.alu(0, w, T_E, b);
                // The destination is written last, but a store must not see a new base.
                if insn.mem.is_some() {
                    self.write_rm(insn, w, T_RES);
                    self.write_gpr(w, insn.reg(), T_E);
                } else {
                    self.write_gpr(w, insn.reg(), T_E);
                    self.write_rm(insn, w, T_RES);
                }
            }
            0x1b0 | 0x1b1 => {
                let w = Ow::of(op, op32);
                let Some(a) = self.rm_w(insn, w, true) else { return Step::Unsupported };
                self.a.mov(Size::W, T_E, a);
                let acc = self.read_gpr(w, 0, T_B);
                self.need = flags::ALL;
                self.alu(7, w, acc, T_E);
                let (differ, done) = (self.a.label(), self.a.label());
                self.a.b_cond(Cond::Ne, differ);
                let src = self.read_gpr(w, insn.reg(), T_D);
                self.write_rm(insn, w, src);
                self.a.b(done);
                self.a.bind(differ);
                self.write_gpr(w, 0, T_E);
                self.a.bind(done);
            }
            0x1c7 if insn.reg() == 1 => {
                let Some(m) = insn.mem else { return Step::Unsupported };
                if !self.ea(insn, &m) {
                    return Step::Unsupported;
                }
                self.a.ldr(Width::W, T_A, T_ADDR, 0);
                self.a.ldr(Width::W, T_B, T_ADDR, 4);
                self.a.str(Width::W, T_A, T_ADDR, 0);
                self.a.str(Width::W, T_B, T_ADDR, 4);
                self.a.eor(Size::W, T_C, T_A, guest_reg(0));
                self.a.eor(Size::W, T_D, T_B, guest_reg(2));
                self.a.orr(Size::W, T_C, T_C, T_D);
                let (differ, done) = (self.a.label(), self.a.label());
                self.a.cbnz(Size::W, T_C, differ);
                self.a.str(Width::W, guest_reg(3), T_ADDR, 0);
                self.a.str(Width::W, guest_reg(1), T_ADDR, 4);
                self.a.movz(Size::W, T_C, 4, 0);
                self.a.b(done);
                self.a.bind(differ);
                self.a.mov(Size::W, guest_reg(0), T_A);
                self.a.mov(Size::W, guest_reg(2), T_B);
                self.a.mov(Size::W, T_C, ZR);
                self.a.bind(done);
                self.a.rmif(T_C, 0, 0b0100);
            }
            0x1a4 | 0x1a5 | 0x1ac | 0x1ad if op32 => {
                let left = op < 0x1a8;
                let Some(dst) = self.rm_w(insn, Ow::D, true) else { return Step::Unsupported };
                self.a.mov(Size::W, T_E, dst);
                let src = guest_reg(insn.reg());
                if op & 1 == 0 {
                    let n = insn.imm & 31;
                    if n != 0 {
                        if left {
                            self.a.extr(Size::W, T_RES, T_E, src, 32 - n);
                            self.a.ubfx(Size::W, T_B, T_E, 32 - n, 1);
                        } else {
                            self.a.extr(Size::W, T_RES, src, T_E, n);
                            self.a.ubfx(Size::W, T_B, T_E, n - 1, 1);
                        }
                        self.double_shift_done(insn);
                    }
                } else {
                    let skip = self.a.label();
                    let ok = self.a.logic_imm(a64::Logic::And, Size::W, T_D, guest_reg(1), 31);
                    assert!(ok);
                    self.a.cbz(Size::W, T_D, skip);
                    self.a.movz(Size::W, T_C, 32, 0);
                    self.a.sub(Size::W, T_C, T_C, T_D);
                    if left {
                        self.a.lslv(Size::W, T_RES, T_E, T_D);
                        self.a.lsrv(Size::W, T_A, src, T_C);
                        self.a.lsrv(Size::W, T_B, T_E, T_C);
                    } else {
                        self.a.lsrv(Size::W, T_RES, T_E, T_D);
                        self.a.lslv(Size::W, T_A, src, T_C);
                        self.a.sub_imm(Size::W, T_C, T_D, 1);
                        self.a.lsrv(Size::W, T_B, T_E, T_C);
                    }
                    self.a.orr(Size::W, T_RES, T_RES, T_A);
                    let ok = self.a.logic_imm(a64::Logic::And, Size::W, T_B, T_B, 1);
                    assert!(ok);
                    self.double_shift_done(insn);
                    self.a.bind(skip);
                }
            }
            0x1c8..=0x1cf if op32 => {
                let r = guest_reg((op & 7) as usize);
                self.a.rev(Size::W, r, r);
            }
            0xc0 | 0xd0 | 0xd2 => {
                let count = match op {
                    0xc0 => Some(insn.imm),
                    0xd0 => Some(1),
                    _ => None,
                };
                if !self.shift_narrow(insn, Ow::B, insn.reg(), count) {
                    return Step::Unsupported;
                }
            }
            0xc1 | 0xd1 | 0xd3 if !op32 => {
                let count = match op {
                    0xc1 => Some(insn.imm),
                    0xd1 => Some(1),
                    _ => None,
                };
                if !self.shift_narrow(insn, Ow::H, insn.reg(), count) {
                    return Step::Unsupported;
                }
            }
            0x9e => {
                self.a.ubfx(Size::W, T_A, guest_reg(0), 8, 8);
                self.a.ubfx(Size::W, T_C, T_A, 7, 1);
                self.a.ubfx(Size::W, T_B, T_A, 6, 1);
                self.a.logic_shift(a64::Logic::Orr, false, Size::W, T_C, T_B, T_C, Shift::Lsl, 1);
                self.a.ubfx(Size::W, T_B, T_A, 0, 1);
                let ok = self.a.logic_imm(a64::Logic::Eor, Size::W, T_B, T_B, 1);
                assert!(ok);
                self.a.logic_shift(a64::Logic::Orr, false, Size::W, T_C, T_B, T_C, Shift::Lsl, 1);
                self.a.lsl_imm(Size::W, T_C, T_C, 1);
                self.a.rmif(T_C, 0, 0b1110);
                self.a.ubfx(Size::W, T_B, T_A, 2, 1);
                let ok = self.a.logic_imm(a64::Logic::Eor, Size::W, PF_RESULT, T_B, 1);
                assert!(ok);
                let ok = self.a.logic_imm(a64::Logic::And, Size::W, AF_AUX, T_A, x86::cpu::flags::AF as u64);
                assert!(ok);
            }
            0x9f => {
                self.arith_flags(T_A);
                self.a.bfi(Size::W, guest_reg(0), T_A, 8, 8);
            }
            0x9c if op32 => self.pushf(),
            0x9d if op32 => return self.popf(eip, next),
            0x1ba if insn.reg() >= 4 => {
                let w = if op32 { Ow::D } else { Ow::H };
                let bit = insn.imm & if op32 { 31 } else { 15 };
                let kind = insn.reg() - 4;
                let Some(a) = self.rm_w(insn, w, kind != 0) else { return Step::Unsupported };
                self.a.ubfx(Size::W, T_B, a, bit, 1);
                if kind != 0 {
                    let (logic, imm) = match kind {
                        1 => (a64::Logic::Orr, 1u64 << bit),
                        2 => (a64::Logic::And, !(1u64 << bit) & 0xffff_ffff),
                        _ => (a64::Logic::Eor, 1u64 << bit),
                    };
                    let ok = self.a.logic_imm(logic, Size::W, T_RES, a, imm);
                    assert!(ok);
                    self.write_rm(insn, w, T_RES);
                }
                let ok = self.a.logic_imm(a64::Logic::Eor, Size::W, T_B, T_B, 1);
                assert!(ok);
                self.a.lsl_imm(Size::W, T_B, T_B, 1);
                self.a.rmif(T_B, 0, 0b0010);
            }
            0xf5 => self.a.cfinv(),
            0xf8 | 0xf9 => {
                self.a.movz(Size::W, T_B, if op == 0xf8 { 2 } else { 0 }, 0);
                self.a.rmif(T_B, 0, 0b0010);
            }
            0x06 | 0x0e | 0x1e | 0x1a0 | 0x1a8 if op32 => {
                let at = match op {
                    0x06 => state::ES_SEL,
                    0x0e => state::CS_SEL,
                    0x1e => state::DS_SEL,
                    0x1a0 => state::FS_SEL,
                    _ => state::GS_SEL,
                };
                self.a.ldr(Width::W, T_A, STATE, at as i32);
                self.push(T_A);
            }
            0x60 if op32 => {
                let esp = guest_reg(4);
                self.a.mov(Size::W, T_B, esp);
                for r in 0..8 {
                    self.a.sub_imm(Size::W, T_ADDR, T_B, 4 * (r as u32 + 1));
                    self.store(Width::W, if r == 4 { T_B } else { guest_reg(r) });
                }
                self.a.mov(Size::W, esp, T_ADDR);
            }
            0x91..=0x97 if op32 => {
                let r = guest_reg((op & 7) as usize);
                self.a.mov(Size::W, T_A, guest_reg(0));
                self.a.mov(Size::W, guest_reg(0), r);
                self.a.mov(Size::W, r, T_A);
            }
            0xf7 if op32 && matches!(insn.reg(), 4 | 5) => {
                let Some(b) = self.rm32(insn) else { return Step::Unsupported };
                let (eax, edx) = (guest_reg(0), guest_reg(2));
                let signed = insn.reg() == 5;
                if signed {
                    self.a.smull(T_RES, eax, b);
                } else {
                    self.a.umull(T_RES, eax, b);
                }
                if self.need != 0 {
                    if signed {
                        self.a.addsub_ext(Size::X, true, true, ZR, T_RES, T_RES, Extend::Sxtw, 0);
                    } else {
                        self.a.lsr_imm(Size::X, T_C, T_RES, 32);
                        self.a.cmp_imm(Size::X, T_C, 0);
                    }
                    self.a.cset(Size::W, T_B, Cond::Ne);
                    self.a.tst(Size::W, T_RES, T_RES);
                    self.a.movz(Size::W, T_C, 2, 0);
                    self.a.sub(Size::W, T_C, T_C, T_B);
                    self.a.rmif(T_C, 0, 0b0011);
                    self.a.mov(Size::W, PF_RESULT, T_RES);
                    self.a.mov(Size::W, AF_AUX, ZR);
                }
                self.a.lsr_imm(Size::X, edx, T_RES, 32);
                self.a.mov(Size::W, eax, T_RES);
            }
            0x1bc | 0x1bd if op32 => {
                let Some(v) = self.rm_w(insn, Ow::D, false) else { return Step::Unsupported };
                let (zero, done) = (self.a.label(), self.a.label());
                self.a.cbz(Size::W, v, zero);
                if op == 0x1bc {
                    self.a.rbit(Size::W, T_B, v);
                    self.a.clz(Size::W, guest_reg(insn.reg()), T_B);
                } else {
                    self.a.clz(Size::W, T_B, v);
                    self.a.movz(Size::W, T_C, 31, 0);
                    self.a.sub(Size::W, guest_reg(insn.reg()), T_C, T_B);
                }
                self.a.movz(Size::W, T_C, 0, 0);
                self.a.rmif(T_C, 0, 0b0100);
                self.a.b(done);
                self.a.bind(zero);
                self.a.movz(Size::W, T_C, 4, 0);
                self.a.rmif(T_C, 0, 0b0100);
                self.a.bind(done);
            }
            0x07 | 0x1f | 0x1a1 | 0x1a9 => {
                let seg = match op {
                    0x07 => 0,
                    0x1f => 3,
                    0x1a1 => 4,
                    _ => 5,
                };
                self.pop_seg(eip, next, seg);
            }
            0x8c if insn.reg() <= 5 => {
                let at = [state::ES_SEL, state::CS_SEL, state::SS_SEL, state::DS_SEL, state::FS_SEL, state::GS_SEL][insn.reg()];
                self.a.ldr(Width::W, T_B, STATE, at as i32);
                match insn.mem {
                    Some(m) => {
                        if !self.ea(insn, &m) {
                            return Step::Unsupported;
                        }
                        self.store(Width::H, T_B);
                    }
                    None => self.write_gpr(if op32 { Ow::D } else { Ow::H }, insn.rm(), T_B),
                }
            }
            0x8e => {
                if !self.mov_to_seg(insn, eip, next) {
                    return Step::Unsupported;
                }
            }
            0xcf => return self.iret(insn, eip),
            0x121 | 0x123 => {
                if !self.mov_dr(insn, op == 0x123) {
                    return Step::Unsupported;
                }
            }
            0x100 if insn.reg() == 2 => {
                if !self.lldt(insn, eip) {
                    return Step::Unsupported;
                }
            }
            0x134 => return self.sysenter(eip),
            0x135 => return self.sysexit(eip),
            0x122 if insn.reg() == 0 && insn.mem.is_none() => {
                if !self.write_cr0_ts(Some(guest_reg(insn.rm())), eip) {
                    return Step::Unsupported;
                }
            }
            0x101 if insn.reg() == 7 && insn.mem.is_some() => {
                if !self.invlpg(insn, eip) {
                    return Step::Unsupported;
                }
            }
            0x122 if insn.reg() == 3 && insn.mem.is_none() => {
                if !self.write_cr3(guest_reg(insn.rm()), eip) {
                    return Step::Unsupported;
                }
            }
            0x106 => {
                if !self.write_cr0_ts(None, eip) {
                    return Step::Unsupported;
                }
            }
            0x120 => {
                if !self.mov_from_cr(insn) {
                    return Step::Unsupported;
                }
            }
            0x1ae if insn.mem.is_some() && insn.reg() < 2 => {
                if !self.fxsave_fxrstor(insn, eip) {
                    return Step::Unsupported;
                }
                if insn.reg() == 1 {
                    self.goto(next);
                    return Step::End;
                }
            }
            0x1ae if insn.mem.is_none() && insn.reg() >= 5 => self.a.dmb(0xb),
            0x1ae if insn.reg() == 7 => {
                // CLFLUSH faults like a one-byte read.
                let Some(m) = insn.mem else { return Step::Unsupported };
                self.ea(insn, &m);
                self.load(Width::B, T_A);
            }
            0x1ae if matches!(insn.reg(), 2 | 3) => {
                let Some(m) = insn.mem else { return Step::Unsupported };
                self.leave_x87_fp();
                if !self.ea(insn, &m) {
                    return Step::Unsupported;
                }
                let (slow, done) = (self.a.label(), self.a.label());
                self.a.ldr(Width::W, T_B, STATE, state::SSE_OK as i32);
                self.a.cbz(Size::W, T_B, slow);
                if insn.reg() == 3 {
                    self.a.mrs(T_B, a64::sysreg::FPSR);
                    self.a.ldr(Width::W, T_C, STATE, state::FPSR as i32);
                    self.a.orr(Size::W, T_B, T_B, T_C);
                    self.a.ldr(Width::W, T_C, STATE, state::MXCSR as i32);
                    for (bit, to) in [(0, 0), (1, 2), (2, 3), (3, 4), (4, 5)] {
                        self.a.ubfx(Size::W, T_D, T_B, bit, 1);
                        self.a.logic_shift(a64::Logic::Orr, false, Size::W, T_C, T_C, T_D, Shift::Lsl, to);
                    }
                    self.store(Width::W, T_C);
                } else {
                    // Only a load that keeps the control bits stays here: FPCR,
                    // SSE_FP_OK and the x87 rounding check all follow them.
                    self.load(Width::W, T_B);
                    self.a.ldr(Width::W, T_C, STATE, state::MXCSR as i32);
                    self.a.eor(Size::W, T_C, T_C, T_B);
                    self.a.lsr_imm(Size::W, T_C, T_C, 6);
                    self.a.cbnz(Size::W, T_C, slow);
                    self.a.str(Width::W, T_B, STATE, state::MXCSR as i32);
                    self.a.str(Width::W, ZR, STATE, state::FPSR as i32);
                    self.a.msr(a64::sysreg::FPSR, ZR);
                }
                self.cold_exit(slow, eip);
                self.a.bind(done);
            }
            0x1a3 | 0x1ab | 0x1b3 | 0x1bb => self.bit_reg(insn),
            0xdb if insn.modrm == 0xe3 => self.fpu_reset(eip, true),
            0x177 if !insn.opsize_prefix && insn.rep == Rep::None => self.fpu_reset(eip, false),
            0x10e => self.fpu_reset(eip, false),
            0x10f => {
                if !self.mmx(insn, eip) {
                    return Step::Unsupported;
                }
            }
            0xd8..=0xdf => {
                if !self.x87(insn, eip) {
                    return Step::Unsupported;
                }
            }
            0x9b => self.fwait(eip),
            0x118..=0x11f => {}
            0x10d if insn.mem.is_some() => {}
            0x1c3 if !insn.opsize_prefix && insn.rep == Rep::None => {
                let Some(m) = insn.mem else { return Step::Unsupported };
                self.ea(insn, &m);
                self.store(Width::W, guest_reg(insn.reg()));
            }
            0x1f7 if insn.mem.is_none() && insn.rep == Rep::None => {
                if !self.masked_store(insn, eip) {
                    return Step::Unsupported;
                }
            }
            0x160..=0x17f | 0x1c4 | 0x1c5 | 0x1d0..=0x1ff | 0x200..=0x2ff | 0x30f if !insn.opsize_prefix && insn.rep == Rep::None => {
                if !self.mmx(insn, eip) {
                    return Step::Unsupported;
                }
            }
            _ => return Step::Unsupported,
        }
        Step::Next
    }

    /// 8- or 16-bit group-2 shift or rotate (not RCL/RCR) by `count`, or by CL when None.
    fn shift_narrow(&mut self, insn: &Insn, w: Ow, kind: usize, count: Option<u32>) -> bool {
        if !matches!(kind, 0 | 1 | 4..=7) {
            return false;
        }
        let bits = if w == Ow::B { 8 } else { 16 };
        if count.is_some_and(|n| n & 31 == 0) {
            return insn.mem.is_none() || self.rm_w(insn, w, false).is_some();
        }
        let Some(a) = self.rm_w(insn, w, true) else { return false };
        if a != T_A {
            self.a.mov(Size::W, T_A, a);
        }
        let skip = self.a.label();
        match count {
            Some(n) => self.a.movz(Size::W, T_D, n & 31, 0),
            None => {
                let ok = self.a.logic_imm(a64::Logic::And, Size::W, T_D, guest_reg(1), 31);
                assert!(ok);
                self.a.cbz(Size::W, T_D, skip);
            }
        }
        match kind {
            0 | 1 => {
                let ok = self.a.logic_imm(a64::Logic::And, Size::W, T_E, T_D, bits as u64 - 1);
                assert!(ok);
                self.a.movz(Size::W, T_C, bits, 0);
                self.a.sub(Size::W, T_C, T_C, T_E);
                if kind == 0 {
                    self.a.lslv(Size::W, T_RES, T_A, T_E);
                    self.a.lsrv(Size::W, T_B, T_A, T_C);
                } else {
                    self.a.lsrv(Size::W, T_RES, T_A, T_E);
                    self.a.lslv(Size::W, T_B, T_A, T_C);
                }
                self.a.orr(Size::W, T_RES, T_RES, T_B);
                self.a.ubfx(Size::W, T_RES, T_RES, 0, bits);
                if kind == 0 {
                    self.a.ubfx(Size::W, T_B, T_RES, 0, 1);
                    self.a.ubfx(Size::W, T_C, T_RES, bits - 1, 1);
                } else {
                    self.a.ubfx(Size::W, T_B, T_RES, bits - 1, 1);
                    self.a.ubfx(Size::W, T_C, T_RES, bits - 2, 1);
                }
                self.a.eor(Size::W, T_C, T_C, T_B);
                self.cf_of_flags();
                self.write_rm(insn, w, T_RES);
                self.a.bind(skip);
                return true;
            }
            4 | 6 => {
                self.a.lslv(Size::W, T_RES, T_A, T_D);
                self.a.ubfx(Size::W, T_B, T_RES, bits, 1);
                self.a.ubfx(Size::W, T_RES, T_RES, 0, bits);
                self.a.ubfx(Size::W, T_C, T_RES, bits - 1, 1);
                self.a.eor(Size::W, T_C, T_C, T_B);
            }
            5 => {
                self.a.ubfx(Size::W, T_C, T_A, bits - 1, 1);
                self.a.lsrv(Size::W, T_RES, T_A, T_D);
                self.a.sub_imm(Size::W, T_E, T_D, 1);
                self.a.lsrv(Size::W, T_B, T_A, T_E);
            }
            _ => {
                self.a.sbfx(Size::W, T_E, T_A, 0, bits);
                self.a.asrv(Size::W, T_RES, T_E, T_D);
                self.a.sub_imm(Size::W, T_C, T_D, 1);
                self.a.asrv(Size::W, T_B, T_E, T_C);
                self.a.ubfx(Size::W, T_RES, T_RES, 0, bits);
                self.a.mov(Size::W, T_C, ZR);
            }
        }
        let ok = self.a.logic_imm(a64::Logic::And, Size::W, T_B, T_B, 1);
        assert!(ok);
        self.a.lsl_imm(Size::W, T_E, T_RES, 32 - bits);
        self.a.tst(Size::W, T_E, T_E);
        self.cf_of_flags();
        self.a.mov(Size::W, PF_RESULT, T_RES);
        self.write_rm(insn, w, T_RES);
        self.a.bind(skip);
        true
    }

    /// The address of the 16- or 32-bit element that holds bit `reg` of the bit
    /// string at `m`, into T_ADDR.
    fn bit_ea(&mut self, insn: &Insn, m: &MemOperand) {
        let idx = guest_reg(insn.reg());
        self.mseg = Some(insn.seg(m));
        self.offset(m);
        if insn.op32 {
            self.a.asr_imm(Size::W, T_B, idx, 5);
        } else {
            self.a.sbfx(Size::W, T_B, idx, 4, 12);
        }
        self.a.add_shift(Size::W, T_ADDR, T_ADDR, T_B, Shift::Lsl, if insn.op32 { 2 } else { 1 });
        if !insn.addr32 {
            self.a.uxth(T_ADDR, T_ADDR);
        }
        self.add_flat_base(insn.seg_override.unwrap_or(3) as usize);
    }

    /// BT, BTS, BTR and BTC with the bit number in a register.
    fn bit_reg(&mut self, insn: &Insn) {
        let kind = (insn.op as usize >> 3) & 3;
        let w = if insn.op32 { Ow::D } else { Ow::H };
        let a = match insn.mem {
            Some(m) => {
                self.bit_ea(insn, &m);
                self.load(w.mem(), T_A);
                T_A
            }
            None => guest_reg(insn.rm()),
        };
        let bits = if insn.op32 { 31 } else { 15 };
        let ok = self.a.logic_imm(a64::Logic::And, Size::W, T_C, guest_reg(insn.reg()), bits);
        assert!(ok);
        self.a.lsrv(Size::W, T_B, a, T_C);
        if kind != 0 {
            self.a.movz(Size::W, T_D, 1, 0);
            self.a.lslv(Size::W, T_D, T_D, T_C);
            let (logic, invert) = match kind {
                1 => (a64::Logic::Orr, false),
                2 => (a64::Logic::And, true),
                _ => (a64::Logic::Eor, false),
            };
            self.a.logic_shift(logic, invert, Size::W, T_RES, a, T_D, Shift::Lsl, 0);
            self.write_rm(insn, w, T_RES);
        }
        let ok = self.a.logic_imm(a64::Logic::And, Size::W, T_B, T_B, 1);
        assert!(ok);
        let ok = self.a.logic_imm(a64::Logic::Eor, Size::W, T_B, T_B, 1);
        assert!(ok);
        self.a.lsl_imm(Size::W, T_B, T_B, 1);
        self.a.rmif(T_B, 0, 0b0010);
    }

    /// Sets ARM C and V from x86 CF in T_B and OF in T_C (each 0 or 1); N and Z stay.
    fn cf_of_flags(&mut self) {
        let ok = self.a.logic_imm(a64::Logic::Eor, Size::W, T_B, T_B, 1);
        assert!(ok);
        self.a.logic_shift(a64::Logic::Orr, false, Size::W, T_C, T_C, T_B, Shift::Lsl, 1);
        self.a.rmif(T_C, 0, 0b0011);
    }

    fn pushf(&mut self) {
        use x86::cpu::flags;
        self.a.ldr(Width::W, T_C, STATE, state::EFLAGS_REST as i32);
        let ok = self.a.logic_imm(a64::Logic::And, Size::W, T_C, T_C, !(flags::RF as u64) & 0xffff_ffff);
        assert!(ok);
        self.arith_flags(T_A);
        self.a.orr(Size::W, T_A, T_A, T_C);
        self.a.cset(Size::W, T_B, Cond::Vs);
        self.a.logic_shift(a64::Logic::Orr, false, Size::W, T_A, T_A, T_B, Shift::Lsl, 11);
        self.a.ldr(Width::W, T_B, STATE, state::IF_FLAG as i32);
        self.a.logic_shift(a64::Logic::Orr, false, Size::W, T_A, T_A, T_B, Shift::Lsl, 9);
        self.a.ldr(Width::W, T_B, STATE, state::DF as i32);
        self.a.logic_shift(a64::Logic::Orr, false, Size::W, T_A, T_A, T_B, Shift::Lsl, 10);
        self.push(T_A);
    }

    /// SF, ZF, AF, PF and CF in `rd` where EFLAGS keeps them, with the
    /// reserved bit 1 set: what LAHF puts in AH. Clobbers T_B.
    fn arith_flags(&mut self, rd: Reg) {
        use x86::cpu::flags;
        self.a.movz(Size::W, rd, 2, 0);
        for (c, bit) in [(Cond::Mi, 7), (Cond::Eq, 6), (Cond::Lo, 0)] {
            self.a.cset(Size::W, T_B, c);
            self.a.logic_shift(a64::Logic::Orr, false, Size::W, rd, rd, T_B, Shift::Lsl, bit);
        }
        self.a.ubfx(Size::W, T_B, PF_RESULT, 0, 8);
        for sh in [4, 2, 1] {
            self.a.logic_shift(a64::Logic::Eor, false, Size::W, T_B, T_B, T_B, Shift::Lsr, sh);
        }
        let ok = self.a.logic_imm(a64::Logic::And, Size::W, T_B, T_B, 1);
        assert!(ok);
        let ok = self.a.logic_imm(a64::Logic::Eor, Size::W, T_B, T_B, 1);
        assert!(ok);
        self.a.logic_shift(a64::Logic::Orr, false, Size::W, rd, rd, T_B, Shift::Lsl, 2);
        let ok = self.a.logic_imm(a64::Logic::And, Size::W, T_B, AF_AUX, flags::AF as u64);
        assert!(ok);
        self.a.orr(Size::W, rd, rd, T_B);
    }

    /// POPF that leaves the system flags alone; anything else goes to the
    /// interpreter. In kernel mode IF may change, so the block ends at the dispatcher.
    fn popf(&mut self, eip: u32, next: u32) -> Step {
        let esp = guest_reg(4);
        let slow = self.a.label();
        self.a.mov(Size::W, T_ADDR, esp);
        self.load(Width::W, T_A);
        if self.user {
            // The interpreter knows whether IOPL lets IF change.
            self.a.ldr(Width::W, T_B, STATE, state::IF_FLAG as i32);
            self.a.logic_shift(Logic::Eor, false, Size::W, T_B, T_B, T_A, Shift::Lsr, 9);
            self.a.tbnz(T_B, 0, slow);
        }
        self.load_eflags(slow, !self.user);
        self.a.add_imm(Size::W, esp, esp, 4);
        if self.user {
            let done = self.a.label();
            self.cold_exit(slow, eip);
            self.a.bind(done);
            return Step::Next;
        }
        self.goto_dispatch(next);
        self.a.bind(slow);
        self.exit_interp(eip);
        Step::End
    }

    /// Loads EFLAGS from T_A as POPF does (IF and IOPL only with `cpl0`), or
    /// branches to `slow` before changing anything if TF would change.
    fn load_eflags(&mut self, slow: Label, cpl0: bool) {
        use x86::cpu::flags;
        let mut rest = flags::NT | flags::RF | flags::AC | flags::ID;
        if cpl0 {
            rest |= flags::IOPL;
        }
        self.a.ldr(Width::W, T_B, STATE, state::EFLAGS_REST as i32);
        self.a.eor(Size::W, T_C, T_B, T_A);
        self.a.tbnz(T_C, flags::TF.trailing_zeros(), slow);
        self.a.mov_imm(Size::W, T_C, rest as u64);
        self.a.bic(Size::W, T_B, T_B, T_C);
        self.a.and(Size::W, T_C, T_A, T_C);
        self.a.orr(Size::W, T_B, T_B, T_C);
        self.a.str(Width::W, T_B, STATE, state::EFLAGS_REST as i32);
        self.a.ubfx(Size::W, T_C, T_A, 7, 1);
        self.a.ubfx(Size::W, T_B, T_A, 6, 1);
        self.a.logic_shift(a64::Logic::Orr, false, Size::W, T_C, T_B, T_C, Shift::Lsl, 1);
        self.a.ubfx(Size::W, T_B, T_A, 0, 1);
        let ok = self.a.logic_imm(a64::Logic::Eor, Size::W, T_B, T_B, 1);
        assert!(ok);
        self.a.logic_shift(a64::Logic::Orr, false, Size::W, T_C, T_B, T_C, Shift::Lsl, 1);
        self.a.ubfx(Size::W, T_B, T_A, 11, 1);
        self.a.logic_shift(a64::Logic::Orr, false, Size::W, T_C, T_B, T_C, Shift::Lsl, 1);
        self.a.rmif(T_C, 0, 0b1111);
        self.a.ubfx(Size::W, T_B, T_A, 2, 1);
        let ok = self.a.logic_imm(a64::Logic::Eor, Size::W, PF_RESULT, T_B, 1);
        assert!(ok);
        let ok = self.a.logic_imm(a64::Logic::And, Size::W, AF_AUX, T_A, flags::AF as u64);
        assert!(ok);
        self.a.ubfx(Size::W, T_B, T_A, 10, 1);
        self.a.str(Width::W, T_B, STATE, state::DF as i32);
        if cpl0 {
            self.a.ubfx(Size::W, T_B, T_A, 9, 1);
            self.a.str(Width::W, T_B, STATE, state::IF_FLAG as i32);
        }
    }

    fn mm_off(n: usize) -> i32 {
        (state::MM + 8 * n) as i32
    }

    /// The host register holding MMX register `n` for the rest of the straight-line path.
    fn mreg(&mut self, n: usize) -> V {
        let v = V(8 + n as u8);
        if self.xmm.mm_cached & 1 << n == 0 {
            self.a.ldr_d(v, STATE, Self::mm_off(n));
            self.xmm.mm_cached |= 1 << n;
        }
        v
    }

    /// The host register of MMX register `n`, which the caller overwrites.
    fn mreg_written(&mut self, n: usize) -> V {
        self.xmm.mm_cached |= 1 << n;
        self.xmm.mm_dirty |= 1 << n;
        V(8 + n as u8)
    }

    fn mm_flush(&mut self) {
        for n in 0..8 {
            if self.xmm.mm_dirty & 1 << n == 0 {
                continue;
            }
            if self.window.is_some() {
                self.a.fmov_xd(T_A, V(8 + n as u8));
                self.a.str(Width::X, T_A, STATE, Self::mm_off(n));
            } else {
                self.a.str_d(V(8 + n as u8), STATE, Self::mm_off(n));
            }
        }
    }

    /// Writes the MMX registers back and frees V8..V15, before x87 code or
    /// anything that changes the state's copies.
    fn mm_drop(&mut self) {
        self.mm_flush();
        (self.xmm.mm_cached, self.xmm.mm_dirty) = (0, 0);
    }

    /// The register with the `rm` MMX operand: its own, or `tmp` loaded from
    /// memory (64 bits, or the low 32 when `half`).
    fn mm_src(&mut self, insn: &Insn, tmp: V, half: bool) -> Option<V> {
        let Some(m) = insn.mem else { return Some(self.mreg(insn.rm())) };
        self.mem_ea(insn, &m, if half { 4 } else { 8 }, false);
        // Through a general register: SIMD loads from MMIO give the
        // host no syndrome to emulate them with.
        self.a.ldr(if half { Width::W } else { Width::X }, T_A, T_ADDR, 0);
        self.a.fmov_dx(tmp, T_A);
        Some(tmp)
    }

    /// Leaves for the interpreter when an MMX instruction would fault, and
    /// makes the registers' MMX halves current.
    fn mmx_enter(&mut self, eip: u32) {
        self.x87_leave();
        if self.mmx_known.is_some() {
            return;
        }
        self.mm_drop();
        let (ok, slow) = (self.a.label(), self.a.label());
        self.a.ldr(Width::W, T_B, STATE, state::MMX_OK as i32);
        self.a.cbz(Size::W, T_B, slow);
        self.a.ldr(Width::W, T_B, STATE, state::FP80_STALE as i32);
        if self.window.is_some() {
            self.a.cbnz(Size::W, T_B, slow);
        } else {
            self.a.cbz(Size::W, T_B, ok);
            let off = self.branch_offset(self.unstale_va);
            self.a.bl_offset(off);
        }
        self.cold_exit(slow, eip);
        self.a.bind(ok);
        self.mmx_known = Some(0);
    }

    /// Notes that an MMX instruction ran and wrote register `written`.
    fn mmx_wrote(&mut self, written: Option<usize>) {
        let known = self.mmx_known.unwrap_or(0);
        let bits = 1u16 << 8 | written.map_or(0, |n| 1u16 << n);
        if bits & !known != 0 {
            self.a.ldr(Width::W, T_B, STATE, state::MM_USED as i32);
            self.a.mov_imm(Size::W, T_C, bits as u64);
            self.a.orr(Size::W, T_B, T_B, T_C);
            self.a.str(Width::W, T_B, STATE, state::MM_USED as i32);
        }
        let mut now = known | bits;
        if written.is_some() && known & 1 << 15 == 0 {
            self.a.str(Width::W, ZR, STATE, state::FP64_VALID as i32);
            now |= 1 << 15;
        }
        self.mmx_known = Some(now);
    }

    /// MMX instructions; at run time they leave faulting cases (CR0.EM/TS, a
    /// pending x87 exception) to the interpreter.
    fn mmx(&mut self, insn: &Insn, eip: u32) -> bool {
        const VA: V = V(16);
        const VB: V = V(17);
        let (op, reg, rm) = (insn.op, insn.reg(), insn.rm());
        let three = simd_three;
        if !mmx_supported(insn) {
            return false;
        }
        self.mmx_enter(eip);
        if op == 0x10f && three_d_now::uses_fpu(insn) {
            let known = self.mmx_known.unwrap_or(0);
            if known & 1 << 14 == 0 {
                let slow = self.a.label();
                self.a.ldr(Width::W, T_B, STATE, state::AFP as i32);
                self.a.cbz(Size::W, T_B, slow);
                self.cold_exit(slow, eip);
            }
            self.enter_three_d_now();
            self.mmx_known = Some(known | 1 << 14);
        }
        let written = match op {
            0x16e => {
                let src = match insn.mem {
                    Some(m) => {
                        self.mem_ea(insn, &m, 4, false);
                        self.a.ldr(Width::W, T_A, T_ADDR, 0);
                        T_A
                    }
                    None => guest_reg(rm),
                };
                let d = self.mreg_written(reg);
                self.a.fmov_sw(d, src);
                Some(reg)
            }
            0x17e => {
                let v = self.mreg(reg);
                match insn.mem {
                    Some(m) => {
                        self.mem_ea(insn, &m, 4, true);
                        self.a.fmov_ws(T_A, v);
                        self.store(Width::W, T_A);
                    }
                    None => self.a.fmov_ws(guest_reg(rm), v),
                }
                None
            }
            0x16f => {
                let Some(v) = self.mm_src(insn, VA, false) else { return false };
                let d = self.mreg_written(reg);
                self.a.fp1(true, 0, d, v);
                Some(reg)
            }
            0x17f | 0x1e7 => {
                let v = self.mreg(reg);
                match insn.mem {
                    Some(m) => {
                        self.mem_ea(insn, &m, 8, true);
                        self.a.fmov_xd(T_A, v);
                        self.store(Width::X, T_A);
                        None
                    }
                    None => {
                        let d = self.mreg_written(rm);
                        self.a.fp1(true, 0, d, v);
                        Some(rm)
                    }
                }
            }
            0x170 => {
                let Some(b) = self.mm_src(insn, VB, false) else { return false };
                self.a.fp1(true, 0, VB, b);
                let d = self.mreg_written(reg);
                for i in 0..4 {
                    self.a.ins(1, d, i, VB, (insn.imm >> (2 * i)) & 3);
                }
                Some(reg)
            }
            0x1c4 => {
                let src = match insn.mem {
                    Some(m) => {
                        self.mem_ea(insn, &m, 2, false);
                        self.a.ldr(Width::H, T_A, T_ADDR, 0);
                        T_A
                    }
                    None => guest_reg(rm),
                };
                let d = self.mreg(reg);
                self.a.ins_h(d, insn.imm & 3, src);
                self.mreg_written(reg);
                Some(reg)
            }
            0x1c5 => {
                let v = self.mreg(rm);
                self.a.umov_h(guest_reg(reg), v, insn.imm & 3);
                None
            }
            0x1d7 => {
                let v = self.mreg(rm);
                self.sign_bits(v, false, VA);
                self.a.mov(Size::W, guest_reg(reg), T_A);
                None
            }
            0x1d1..=0x1d3 | 0x1e1 | 0x1e2 | 0x1f1..=0x1f3 => {
                let Some(count) = self.mm_src(insn, VB, false) else { return false };
                let log = self.shift_counts(op, count, VB);
                let d = self.mreg(reg);
                self.a.vec3(log == 6, op & 0xf0 != 0xe0, log - 3, 0b01000, d, d, VB);
                self.mreg_written(reg);
                Some(reg)
            }
            0x200..=0x2ff | 0x30f => {
                let Some(b) = self.mm_src(insn, VB, false) else { return false };
                self.a.fp1(true, 0, sse::XB, b);
                let d = self.mreg(reg);
                self.a.fp1(true, 0, sse::XA, d);
                if op == 0x30f {
                    self.a.ins(3, sse::XB, 1, sse::XA, 0);
                    self.a.vec3(true, true, 0, 0b00011, VA, VA, VA);
                    match insn.imm & 0xff {
                        n @ 0..=15 => self.a.ext(sse::XR, sse::XB, VA, n),
                        _ => self.a.fp1(true, 0, sse::XR, VA),
                    }
                } else {
                    self.ssse3(op, false);
                }
                self.a.fp1(true, 0, d, sse::XR);
                self.mreg_written(reg);
                Some(reg)
            }
            0x171..=0x173 => {
                let (q, esize) = [(false, 16), (false, 32), (true, 64)][op as usize - 0x171];
                let n = insn.imm & 0xff;
                let v = self.mreg(rm);
                match reg {
                    2 | 6 if n >= esize => self.a.vec3(false, true, 0, 0b00011, v, v, v),
                    6 if n > 0 => self.a.shl_v(q, esize, v, v, n),
                    2 if n > 0 => self.a.shr_v(q, false, esize, v, v, n),
                    4 if n > 0 => self.a.shr_v(q, true, esize, v, v, n.min(esize)),
                    _ => {}
                }
                self.mreg_written(rm);
                Some(rm)
            }
            0x10f => {
                let Some(b) = self.mm_src(insn, VB, false) else { return false };
                let d = self.mreg(reg);
                self.a.fp1(true, 0, VA, d);
                self.a.fp1(true, 0, VB, b);
                self.three_d_now(insn.imm as u8, VA, VB);
                self.a.fp1(true, 0, d, VA);
                self.mreg_written(reg);
                Some(reg)
            }
            _ => {
                let Some(b) = self.mm_src(insn, VB, matches!(op, 0x160..=0x162)) else { return false };
                let d = self.mreg(reg);
                match op {
                    0x1db => self.a.vec3(false, false, 0, 0b00011, d, d, b),
                    0x1df => self.a.vec3(false, false, 1, 0b00011, d, b, d),
                    0x1eb => self.a.vec3(false, false, 2, 0b00011, d, d, b),
                    0x1ef => self.a.vec3(false, true, 0, 0b00011, d, d, b),
                    0x1d4 => self.a.vec3(true, false, 3, 0b10000, d, d, b),
                    0x1fb => self.a.vec3(true, true, 3, 0b10000, d, d, b),
                    0x160..=0x162 => self.a.zip(false, (op - 0x160) as u32, false, d, d, b),
                    0x168..=0x16a => self.a.zip(false, (op - 0x168) as u32, true, d, d, b),
                    0x163 | 0x167 | 0x16b => {
                        self.a.ins_d1(d, b);
                        let (kind, size) = match op {
                            0x163 => (Narrow::Sqxtn, 0),
                            0x167 => (Narrow::Sqxtun, 0),
                            _ => (Narrow::Sqxtn, 1),
                        };
                        self.a.narrow(kind, size, d, d);
                    }
                    0x1e4 | 0x1e5 => {
                        self.a.mull(op == 0x1e5, 1, VA, d, b);
                        self.a.shrn(16, d, VA, 16);
                    }
                    0x1f5 => {
                        self.a.mull(true, 1, VA, d, b);
                        self.a.vec3(true, false, 2, 0b10111, d, VA, VA);
                    }
                    0x1f4 => self.a.mull(false, 2, d, d, b),
                    0x1f6 => {
                        self.a.vec3(false, true, 0, 0b01110, d, d, b);
                        for size in 0..3 {
                            self.a.uaddlp(true, size, d, d);
                        }
                    }
                    _ => {
                        let (u, size, opcode) = three(op).expect("checked above");
                        self.a.vec3(false, u, size, opcode, d, d, b);
                    }
                }
                self.mreg_written(reg);
                Some(reg)
            }
        };
        self.mmx_wrote(written);
        true
    }

    /// Group-2 shift or rotate by an immediate count.
    fn shift_or_rotate(&mut self, kind: usize, dst: Reg, a: Reg, n: u32) -> bool {
        if kind > 1 {
            return self.shift_imm(kind, dst, a, n);
        }
        let n = n & 31;
        if n == 0 {
            if dst != a {
                self.a.mov(Size::W, dst, a);
            }
            return true;
        }
        self.a.ror_imm(Size::W, T_RES, a, if kind == 0 { 32 - n } else { n });
        self.rotate_flags(kind == 0);
        if dst != T_RES {
            self.a.mov(Size::W, dst, T_RES);
        }
        true
    }

    /// Sets CF and OF after ROL or ROR left the result in T_RES; other flags stay.
    fn rotate_flags(&mut self, left: bool) {
        if left {
            self.a.ubfx(Size::W, T_B, T_RES, 0, 1);
            self.a.lsr_imm(Size::W, T_C, T_RES, 31);
        } else {
            self.a.lsr_imm(Size::W, T_B, T_RES, 31);
            self.a.ubfx(Size::W, T_C, T_RES, 30, 1);
        }
        self.a.eor(Size::W, T_C, T_C, T_B);
        self.cf_of_flags();
    }

    /// Flags and write-back for SHLD/SHRD: result in T_RES, CF in T_B, old destination in T_E.
    fn double_shift_done(&mut self, insn: &Insn) {
        self.a.eor(Size::W, T_C, T_RES, T_E);
        self.a.lsr_imm(Size::W, T_C, T_C, 31);
        self.shift_flags();
        self.write_rm(insn, Ow::D, T_RES);
    }

    /// 8- or 16-bit INC/DEC of `a` into T_RES, keeping CF.
    fn inc_dec_narrow(&mut self, dec: bool, a: Reg, width: u32) {
        self.a.mov(Size::W, T_A, a);
        self.a.movz(Size::W, T_B, 1, 0);
        let nzcv = self.needs(flags::NZCV);
        if nzcv {
            self.a.cset(Size::W, T_E, Cond::Hs);
        }
        self.alu_narrow(if dec { 5 } else { 0 }, T_A, T_B, 32 - width);
        if nzcv {
            self.a.rmif(T_E, 63, 0b0010);
        }
    }

    fn inc_dec(&mut self, dec: bool, dst: Reg, src: Reg) {
        if self.need == 0 {
            if dec {
                self.a.sub_imm(Size::W, dst, src, 1)
            } else {
                self.a.add_imm(Size::W, dst, src, 1)
            }
            return;
        }
        let nzcv = self.needs(flags::NZCV);
        if nzcv {
            self.a.cset(Size::W, T_B, Cond::Hs);
        }
        match (dec, nzcv) {
            (true, true) => self.a.subs_imm(Size::W, T_RES, src, 1),
            (false, true) => self.a.adds_imm(Size::W, T_RES, src, 1),
            (true, false) => self.a.sub_imm(Size::W, T_RES, src, 1),
            (false, false) => self.a.add_imm(Size::W, T_RES, src, 1),
        }
        if nzcv {
            self.a.rmif(T_B, 63, 0b0010);
        }
        if self.needs(flags::PF) {
            self.a.mov(Size::W, PF_RESULT, T_RES);
        }
        if self.needs(flags::AF) {
            self.a.eor(Size::W, AF_AUX, src, T_RES);
        }
        if dst != T_RES {
            self.a.mov(Size::W, dst, T_RES);
        }
    }

    fn not_neg(&mut self, neg: bool, dst: Reg, src: Reg) {
        if neg {
            if self.needs(flags::NZCV) {
                self.a.subs(Size::W, T_RES, ZR, src);
            } else {
                self.a.sub(Size::W, T_RES, ZR, src);
            }
            if self.needs(flags::PF) {
                self.a.mov(Size::W, PF_RESULT, T_RES);
            }
            if self.needs(flags::AF) {
                self.a.eor(Size::W, AF_AUX, src, T_RES);
            }
            if dst != T_RES {
                self.a.mov(Size::W, dst, T_RES);
            }
        } else {
            self.a.mvn(Size::W, dst, src);
        }
    }
}

/// Whether `Emit::mmx` translates `insn`.
fn mmx_supported(insn: &Insn) -> bool {
    if insn.op < 0x100 {
        return false;
    }
    let (op, reg) = (insn.op, insn.reg());
    matches!(op, 0x16e | 0x17e | 0x16f | 0x17f | 0x1db | 0x1df | 0x1eb | 0x1ef | 0x1d4 | 0x1fb)
        || matches!(op, 0x170 | 0x1c4 | 0x1d1..=0x1d3 | 0x1e1 | 0x1e2 | 0x1f1..=0x1f4 | 0x1f6 | 0x200..=0x20b | 0x21c..=0x21e | 0x30f)
        || (matches!(op, 0x1c5 | 0x1d7) && insn.mem.is_none())
        || (op == 0x1e7 && insn.mem.is_some())
        || simd_three(op).is_some()
        || (op == 0x10f && three_d_now::assigned(insn))
        || matches!(op, 0x160..=0x163 | 0x167..=0x16b | 0x1e4 | 0x1e5 | 0x1f5)
        || (matches!(op, 0x171 | 0x172) && matches!(reg, 2 | 4 | 6) && insn.mem.is_none())
        || (op == 0x173 && matches!(reg, 2 | 6) && insn.mem.is_none())
}

/// The NEON three-same op (U bit, size, opcode) for an MMX or SSE2 integer opcode.
fn simd_three(op: u16) -> Option<(bool, u32, u32)> {
    Some(match op {
        0x1fc => (false, 0, 0b10000),
        0x1fd => (false, 1, 0b10000),
        0x1fe => (false, 2, 0b10000),
        0x1f8 => (true, 0, 0b10000),
        0x1f9 => (true, 1, 0b10000),
        0x1fa => (true, 2, 0b10000),
        0x1ec => (false, 0, 0b00001),
        0x1ed => (false, 1, 0b00001),
        0x1dc => (true, 0, 0b00001),
        0x1dd => (true, 1, 0b00001),
        0x1e8 => (false, 0, 0b00101),
        0x1e9 => (false, 1, 0b00101),
        0x1d8 => (true, 0, 0b00101),
        0x1d9 => (true, 1, 0b00101),
        0x174 => (true, 0, 0b10001),
        0x175 => (true, 1, 0b10001),
        0x176 => (true, 2, 0b10001),
        0x164 => (false, 0, 0b00110),
        0x165 => (false, 1, 0b00110),
        0x166 => (false, 2, 0b00110),
        0x1d5 => (false, 1, 0b10011),
        0x1e0 => (true, 0, 0b00010),
        0x1e3 => (true, 1, 0b00010),
        0x1da => (true, 0, 0b01101),
        0x1de => (true, 0, 0b01100),
        0x1ea => (false, 1, 0b01101),
        0x1ee => (false, 1, 0b01100),
        _ => return None,
    })
}

/// XCHG with memory, which locks the bus even without a LOCK prefix.
pub fn is_mem_xchg(insn: &Insn) -> bool {
    matches!(insn.op, 0x86 | 0x87) && insn.mem.is_some()
}

/// Instructions whose translations are new enough to verify on their own.
fn is_recent(insn: &Insn) -> bool {
    let (op, reg, op32) = (insn.op, insn.reg(), insn.op32);
    match op {
        0x1c8..=0x1cf | 0xc0 | 0xd0 | 0xd2 | 0x9c | 0x9d | 0x1ba | 0xf5 | 0xf8 | 0xf9 | 0x10d..=0x10f | 0x118 | 0x11f | 0x12b => true,
        0x1ae | 0x1a3 | 0x1ab | 0x1b3 | 0x1bb | 0x7a | 0x7b | 0x18a | 0x18b | 0x14a | 0x14b | 0x19a | 0x19b | 0xed | 0x9e => true,
        0x1c0 | 0x1c1 | 0x1b0 | 0x1b1 | 0x1c7 | 0x1a4 | 0x1a5 | 0x1ac | 0x1ad | 0xfb => true,
        0xd8..=0xdf | 0x9b => true,
        _ if sse::is_sse(insn) || seg::flat_shared(insn) || !insn.addr32 => true,
        0x160..=0x17f | 0x1d0..=0x1ff => !insn.opsize_prefix && insn.rep == Rep::None,
        0xc1 | 0xd1 | 0xd3 => !op32 || reg < 2,
        0xf6 | 0xf7 => matches!(reg, 2 | 3) && !(op == 0xf7 && op32),
        0x40..=0x4f => !op32,
        0xff => reg < 2 && !op32,
        _ => false,
    }
}

/// Whether the translator handles this instruction rather than exiting to the interpreter.
pub fn translatable(insn: &Insn, pc: u32, user: bool, smp: bool, seg: Option<Seg>) -> bool {
    let mut e = Emit::new(Asm::new(), user, smp, seg);
    !x86::interp::bad_lock(insn) && !matches!(e.insn(&without_idle_rep(*insn), pc), Step::Unsupported)
}

/// The flags each instruction of the block at `eip` must produce, `superblock`
/// meaning conditional branches leave through side exits. `exact` is verify mode.
#[allow(clippy::too_many_arguments)]
fn flag_needs(
    eip: u32,
    isa: Isa,
    code: &mut Code<impl Fetch>,
    s: &mut Scratch,
    user: bool,
    exact: bool,
    superblock: bool,
    moves: bool,
    seg: Option<Seg>,
) {
    let Scratch { effects, need, .. } = s;
    effects.clear();
    let base = seg.map_or(0, |s| s.cs_base);
    let code16 = seg.is_some_and(|s| s.code16);
    let page = eip.wrapping_add(base) & !0xfff;
    let mut pc = eip;
    let mut stop_after_next = false;
    let mut live_out = None;
    while effects.len() < MAX_INSNS {
        let Ok(insn) = insn_at(code, isa, seg, pc) else { break };
        let end = pc.wrapping_add(insn.len as u32);
        if end.wrapping_sub(1).wrapping_add(base) & !0xfff != page {
            break;
        }
        let mut e = flags::effect(&insn);
        if exact && !translatable(&insn, pc, user, false, seg) {
            e = flags::Effect { reads: flags::ALL, writes: 0, may: 0, flow: flags::Flow::End };
        }
        let rel = if matches!(insn.op, 0x70..=0x7f | 0xeb) { insn.imm as u8 as i8 as i32 as u32 } else { insn.imm };
        let target = rel_target(code16, moves, &insn, end, rel);
        if e.flow == flags::Flow::Branch && target.is_none() {
            e = flags::Effect { reads: flags::ALL, writes: 0, may: 0, flow: flags::Flow::End };
        }
        if let (flags::Flow::Branch, Some(target)) = (e.flow, target) {
            let taken = if exact { flags::ALL } else { live_in(target, isa, code, page, seg) };
            e.reads |= taken;
            e.flow = if superblock && !stop_after_next { flags::Flow::Next } else { flags::Flow::End };
            if e.flow == flags::Flow::End {
                live_out = Some(if exact { flags::ALL } else { live_in(end, isa, code, page, seg) });
            }
        }
        effects.push(e);
        pc = end;
        if stop_after_next || e.flow == flags::Flow::End {
            if live_out.is_none()
                && !exact
                && matches!(insn.op, 0xe9 | 0xeb)
                && let Some(target) = target
            {
                live_out = Some(live_in(target, isa, code, page, seg));
            }
            break;
        }
        stop_after_next = e.flow == flags::Flow::EndAfterNext;
    }
    let live_out = live_out.unwrap_or(if exact || effects.last().is_some_and(|e| e.flow == flags::Flow::End) {
        flags::ALL
    } else {
        live_in(pc, isa, code, page, seg)
    });
    flags::needed(effects, live_out, need)
}

/// `add icount, icount, #n`.
fn add_count(icount: Reg, n: u32) -> u32 {
    assert!(n < 1 << 12);
    0x9100_0000 | n << 10 | (icount.0 as u32) << 5 | icount.0 as u32
}

/// What translations on one thread use one after the other, so that they do not
/// allocate it each time.
#[derive(Default)]
struct Scratch {
    effects: Vec<flags::Effect>,
    /// The flags each instruction of the block must produce. Empty for all of them.
    need: Vec<u8>,
    boundaries: Vec<(u32, u32)>,
    chains: Vec<(u32, u32)>,
    starts: Vec<(usize, usize)>,
    cold: Vec<(usize, x87::X87Block, XmmCache, Cold)>,
    /// See `compile_pass`.
    count_sites: Vec<(usize, usize)>,
}

thread_local! {
    static SCRATCH: std::cell::Cell<Option<Box<Scratch>>> = const { std::cell::Cell::new(None) };
}

fn with_scratch<R>(f: impl FnOnce(&mut Scratch) -> R) -> R {
    let mut s = SCRATCH.take().unwrap_or_default();
    s.need.clear();
    let r = f(&mut s);
    SCRATCH.set(Some(s));
    r
}

fn emptied<T>(v: &mut Vec<T>) -> Vec<T> {
    v.clear();
    std::mem::take(v)
}

/// `insn` without a REP prefix that it ignores: outside string instructions
/// and the SIMD opcodes that one selects.
fn without_idle_rep(mut insn: Insn) -> Insn {
    let used = matches!(insn.op, 0x6c..=0x6f | 0xa4..=0xa7 | 0xaa..=0xaf | 0x110..=0x117 | 0x128..=0x12f | 0x150..=0x17f | 0x1c2..=0x1c6 | 0x1d0..=0x3ff);
    if !used {
        insn.rep = Rep::None;
    }
    insn
}

/// The instruction at EIP `pc`, unless a CPU with `isa` has no such one: it then
/// goes to the interpreter, which raises #UD. The error is that of `Code::insn`,
/// which also misses the bytes past the end of a 16-bit code segment.
pub(crate) fn insn_at(code: &mut Code<impl Fetch>, isa: Isa, seg: Option<Seg>, pc: u32) -> Result<Insn, bool> {
    let (base, code16) = seg.map_or((0, false), |s| (s.cs_base, s.code16));
    let byte = |i: u32| {
        let at = pc.wrapping_add(i);
        (!code16 || at <= 0xffff).then(|| at.wrapping_add(base) as u64)
    };
    let size = if code16 { CodeSize::Bits16 } else { CodeSize::Bits32 };
    let known = |insn: Insn| (isa.runs(isa::needs(&insn)) && !x86::interp::bad_lock(&insn)).then(|| without_idle_rep(insn));
    code.insn(pc.wrapping_add(base) as u64, size, byte, known)
}

/// Flags code at EIP `at` may read before writing them. Stays on the linear
/// `page`, whose code cannot change without dropping the block that asked.
pub(super) fn live_in(at: u32, isa: Isa, code: &mut Code<impl Fetch>, page: u32, seg: Option<Seg>) -> u8 {
    let base = seg.map_or(0, |s| s.cs_base);
    let (mut live, mut written) = (0, 0);
    let mut pc = at;
    for _ in 0..16 {
        if pc.wrapping_add(base) & !0xfff != page {
            break;
        }
        let Ok(insn) = insn_at(code, isa, seg, pc) else { break };
        let end = pc.wrapping_add(insn.len as u32);
        if end.wrapping_sub(1).wrapping_add(base) & !0xfff != page {
            break;
        }
        let e = flags::effect(&insn);
        live |= e.reads & !written;
        if e.flow != flags::Flow::Next {
            break;
        }
        written |= e.writes;
        if live | written == flags::ALL {
            return live;
        }
        pc = end;
    }
    live | (flags::ALL & !written)
}

/// Translates the block at `eip`.
#[allow(clippy::too_many_arguments)]
pub fn compile(
    eip: u32,
    isa: Isa,
    code: &mut Code<impl Fetch>,
    block_va: u64,
    rt_va: u64,
    rt: &Entries,
    chain: bool,
    user: bool,
    self_check: bool,
    exact_flags: bool,
    counters: Option<u64>,
    seg: Option<Seg>,
) -> Compiled {
    let superblock = chain;
    let moves = user && seg.is_none() && runtime::moves(rt.space);
    with_scratch(|s| {
        if !self_check {
            flag_needs(eip, isa, code, s, user, exact_flags, superblock, moves, seg);
        }
        let mut pass =
            |head, max_insns| compile_pass(eip, isa, code, s, block_va, rt_va, rt, chain, user, self_check, exact_flags, head, max_insns, counters, moves, seg);
        let mut max_insns = MAX_INSNS;
        let (mut out, mut seen) = loop {
            match pass(None, max_insns) {
                Some(done) => break done,
                None => max_insns /= 2,
            }
        };
        // A loop of x87 code: translate it again assuming at its start the x87
        // state its back edge has, until the back edge matches.
        for _ in 0..3 {
            let Some(back) = seen.filter(|_| chain && !self_check) else { break };
            let Some((code, again)) = pass(Some(back.loop_head()), max_insns) else { break };
            if code.x87_loop {
                out = code;
                break;
            }
            seen = again;
        }
        out
    })
}

/// One translation of up to `max_insns` instructions, or None when the code
/// is too long for its branches.
#[allow(clippy::too_many_arguments)]
fn compile_pass(
    eip: u32,
    isa: Isa,
    source: &mut Code<impl Fetch>,
    s: &mut Scratch,
    block_va: u64,
    rt_va: u64,
    rt: &Entries,
    chain: bool,
    user: bool,
    self_check: bool,
    verify: bool,
    head: Option<x87::X87Block>,
    max_insns: usize,
    counters: Option<u64>,
    moves: bool,
    seg: Option<Seg>,
) -> Option<(Compiled, Option<x87::X87Block>)> {
    let base = seg.map_or(0, |s| s.cs_base);
    let lin = |pc: u32| pc.wrapping_add(base);
    let mut e = Emit {
        a: runtime::asm(rt.space),
        space: rt.space,
        block_va,
        dispatch_va: rt_va + rt.dispatch as u64,
        exit_va: rt_va + rt.exit as u64,
        unstale_va: rt_va + rt.unstale as u64,
        desc_read_va: rt_va + rt.desc_read as u64,
        load_seg_va: rt_va + rt.load_seg as u64,
        write_cr3_va: rt_va + rt.write_cr3 as u64,
        page: chain.then_some(lin(eip) & !0xfff),
        moves: moves.then_some(eip & !0xfff),
        chains: emptied(&mut s.chains),
        user,
        stored: false,
        need: flags::ALL,
        x87: x87::X87Block::default(),
        fp_mode: FpMode::Unknown,
        sse_checked: 0,
        mmx_known: None,
        xmm: XmmCache::default(),
        superblock: false,
        sti_shadow: false,
        fold: None,
        fold_ok: false,
        at: 0,
        lp: X87Loop::default(),
        counters: None,
        exits: Vec::new(),
        returns: Vec::new(),
        cold: emptied(&mut s.cold),
        starts: emptied(&mut s.starts),
        smp: rt.smp,
        seg,
        mseg: None,
        linear: false,
        window: None,
    };
    let superblock = chain;
    e.fold_ok = !self_check && seg.is_none();
    e.lp.start = eip;
    e.counters = counters;
    let mut boundaries = emptied(&mut s.boundaries);
    let mut pc = eip;
    let mut insns = 0;
    let mut unverifiable = false;
    let mut sti: Option<(usize, u32, usize, usize)> = None;
    let page = lin(eip) & !0xfff;
    let on_page = |pc: u32| lin(pc) & !0xfff == page;
    e.a.nop();
    let check = e.a.label();
    let body = e.a.label();
    if self_check {
        e.a.b(check);
    }
    e.a.bind(body);
    e.bump(0);
    if let Some(h) = head {
        e.x87_loop_prologue(h, eip);
        let l = e.a.label();
        e.a.bind(l);
        e.lp.head = Some((l, h));
    }
    let mut code_end = eip;
    let mut recent = false;
    let mut interp_after = None;
    let mut retry = false;
    let mut x87_snaps = Vec::new();
    let mut sti_x87 = x87::X87Block::default();
    // ICOUNT is added where each stretch between side exits starts: (word, instructions before it).
    let mut count_sites = emptied(&mut s.count_sites);
    count_sites.push((0usize, 0usize));
    loop {
        let insn = insn_at(source, isa, seg, pc);
        let Ok(insn) = insn else {
            if let Some(at) = sti {
                e.x87 = sti_x87;
                e.back_to_sti(at, &mut pc, &mut insns, &mut boundaries);
            } else if insns == 0 {
                e.exit_interp(pc);
                interp_after = Some(0);
                retry = insn == Err(true);
            } else {
                e.goto(pc);
            }
            break;
        };
        boundaries.push((e.a.pos() as u32, pc));
        if let Some(snap) = e.boundary_snap() {
            x87_snaps.push((e.a.pos() as u32, snap));
        }
        let x87_before = e.x87;
        e.starts.push((e.a.pos(), e.cold.len()));
        unverifiable |= (insn.rep != Rep::None && matches!(insn.op, 0xa4..=0xa7 | 0xaa..=0xaf)) || insn.op == 0x131;
        if insn.op == 0xed && !insn.op32 {
            interp_after.get_or_insert(insns);
        }
        let start = e.a.pos();
        let end = pc.wrapping_add(insn.len as u32);
        code_end = code_end.max(end);
        recent |= verify && (is_recent(&insn) || !on_page(end.wrapping_sub(1)));
        if !on_page(end.wrapping_sub(1)) {
            if let Some(at) = sti {
                e.x87 = sti_x87;
                e.back_to_sti(at, &mut pc, &mut insns, &mut boundaries);
                break;
            }
            let tail: Vec<u8> = (page.wrapping_add(0x1000)..lin(end)).map(|a| source.byte(a as u64).unwrap_or(0)).collect();
            let slow = e.a.label();
            e.check_code_bytes(page.wrapping_add(0x1000), &tail, slow);
            e.need = flags::ALL;
            e.superblock = false;
            e.at = pc;
            match e.insn(&insn, pc) {
                Step::Next | Step::Branch => {
                    insns += 1;
                    e.goto(end);
                }
                Step::End => insns += 1,
                Step::Unsupported | Step::Sti => {
                    e.truncate_to(start);
                    e.x87 = x87_before;
                    e.exit_interp(pc);
                    interp_after.get_or_insert(insns);
                    break;
                }
            }
            e.a.bind(slow);
            e.x87 = x87_before;
            e.exit_interp(pc);
            break;
        }
        e.stored = false;
        e.need = s.need.get(insns).copied().unwrap_or(flags::ALL);
        e.superblock = superblock && sti.is_none();
        e.sti_shadow = sti.is_some();
        e.at = pc;
        let step = e.insn(&insn, pc);
        if self_check && e.stored && matches!(step, Step::Next | Step::Sti) {
            // T_ADDR still holds the address of the last store: leave through
            // the dispatcher when it hit this page, so the entry check sees it.
            let next = pc.wrapping_add(insn.len as u32);
            let same = e.a.label();
            let cont = e.a.label();
            let stored_at = if seg.is_some() && !e.linear { T_LIN } else { T_ADDR };
            e.eip_to(T_C, page);
            e.a.eor(Size::W, T_B, stored_at, T_C);
            e.a.lsr_imm(Size::W, T_B, T_B, 12);
            e.a.cbz(Size::W, T_B, same);
            e.a.b(cont);
            e.a.bind(same);
            e.goto_dispatch(next);
            e.a.bind(cont);
        }
        match step {
            Step::Sti if sti.is_none() => {
                sti = Some((start, pc, insns, boundaries.len() - 1));
                sti_x87 = x87_before;
                insns += 1;
                pc = pc.wrapping_add(insn.len as u32);
                if insns >= max_insns || !on_page(pc) {
                    e.x87 = sti_x87;
                    e.back_to_sti(sti.unwrap(), &mut pc, &mut insns, &mut boundaries);
                    break;
                }
            }
            Step::Next if sti.is_some() => {
                insns += 1;
                pc = pc.wrapping_add(insn.len as u32);
                e.goto_dispatch(pc);
                break;
            }
            Step::Next => {
                insns += 1;
                pc = pc.wrapping_add(insn.len as u32);
                if insns >= max_insns || !on_page(pc) {
                    e.goto(pc);
                    break;
                }
            }
            Step::Branch => {
                insns += 1;
                pc = end;
                count_sites.push((e.a.pos(), insns));
                e.a.nop();
                if insns >= max_insns || !on_page(pc) {
                    e.goto(pc);
                    break;
                }
            }
            Step::End => {
                insns += 1;
                break;
            }
            Step::Unsupported | Step::Sti => {
                if let Some(at) = sti {
                    e.x87 = sti_x87;
                    e.back_to_sti(at, &mut pc, &mut insns, &mut boundaries);
                } else {
                    e.truncate_to(start);
                    e.x87 = x87_before;
                    e.exit_interp(pc);
                    interp_after.get_or_insert(insns);
                }
                break;
            }
        }
    }
    e.emit_cold();
    if self_check {
        e.a.bind(check);
        let page_end = page.wrapping_add(0x1000);
        let (start, code_end) = (lin(eip), lin(code_end));
        let last = if code_end > page_end || code_end < start { page_end } else { code_end };
        let bytes: Vec<u8> = (start..last).map(|a| source.byte(a as u64).unwrap_or(0)).collect();
        let stale = e.a.label();
        e.check_bytes_in_page(start, &bytes, stale);
        e.a.b(body);
        e.a.bind(stale);
        // The check runs before the block has loaded any register.
        (e.x87, e.xmm) = Default::default();
        e.exit_with(eip, reason::STALE);
    }
    let mut code = e.a.try_finish()?;
    let segment = |k: usize| count_sites.get(k + 1).map_or(insns, |&(_, n)| n) - count_sites[k].1;
    let sites = count_sites.iter().enumerate().map(|(k, &(word, _))| (word, segment(k)));
    for (word, n) in sites.chain(e.lp.counts.iter().map(|&w| (w, segment(0)))) {
        code[word] = add_count(ICOUNT, n as u32);
    }
    let x87_loop = !e.lp.counts.is_empty();
    (s.cold, s.starts, s.count_sites) = (e.cold, e.starts, count_sites);
    let compiled =
        Compiled { code, boundaries, insns, chains: e.chains, returns: Vec::new(), stubs: Vec::new(), unverifiable, recent, interp_after, retry, x87: x87_snaps, x87_loop, exits: e.exits };
    Some((compiled, e.lp.seen))
}
