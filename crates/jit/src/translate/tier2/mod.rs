//! The second tier: recompiles hot code through an IR. See docs/jit-tier2.md.

mod back;
mod front;
pub mod ir;
mod opt;

use super::{Compiled, Emit, FpMode, X87Loop, flags, x87};
use crate::runtime::{self, Entries};

/// Whether tier 2 handles the instruction at `eip`.
#[cfg(test)]
pub fn takes_first(eip: u32, isa: x86::isa::Isa, byte: &mut dyn FnMut(u32) -> Option<u8>, user: bool, x87: Option<(u16, u8)>) -> bool {
    front::build(eip, isa, byte, user, x87, false).or_else(|| front::build(eip, isa, byte, user, None, true)).is_some()
}

/// The region starting at `eip` compiled for `block_va`, or None when tier 2
/// does not handle its first instruction or runs out of registers. Its code
/// ends where the tier-1 translation of the same entry must follow, which
/// it falls back to when its entry checks fail.
/// `x87` is the control word and the slots full (relative to TOP) as the
/// region is entered, when x87 code may be compiled.
#[allow(clippy::too_many_arguments)]
pub fn compile_region(
    eip: u32,
    isa: x86::isa::Isa,
    byte: &mut dyn FnMut(u32) -> Option<u8>,
    block_va: u64,
    rt_va: u64,
    rt: &Entries,
    user: bool,
    x87: Option<(u16, u8)>,
) -> Option<Compiled> {
    // The entry checks for x87 or SSE code only pay off when the entry block runs some.
    let entry_runs = |f: &ir::Func, kind: fn(&ir::Op) -> bool| f.blocks[0].insts.iter().any(|&v| kind(&f.op(v)));
    let x87_region = x87.and_then(|_| front::build(eip, isa, byte, user, x87, false)).filter(|f| entry_runs(f, ir::Op::is_x87));
    let mut f = match x87_region {
        Some(f) => f,
        None => match front::build(eip, isa, byte, user, None, true)? {
            f if entry_runs(&f, |op| matches!(op, ir::Op::Sse { .. })) => f,
            _ => front::build(eip, isa, byte, user, None, false)?,
        },
    };
    opt::run(&mut f);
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
        int_va: rt_va + rt.int as u64,
        page: Some(eip & !0xfff),
        moves: (user && runtime::moves(rt.space)).then_some(eip & !0xfff),
        chains: Vec::new(),
        user,
        stored: false,
        need: flags::ALL,
        x87: x87::X87Block::default(),
        fp_mode: FpMode::Unknown,
        sse_checked: 0,
        mmx_known: None,
        xmm: Default::default(),
        superblock: false,
        sti_shadow: false,
        fold: None,
        fold_ok: false,
        at: eip,
        lp: X87Loop::default(),
        counters: None,
        exits: Vec::new(),
        returns: Vec::new(),
        cold: Vec::new(),
        starts: Vec::new(),
        smp: rt.smp,
        seg: None,
        mseg: None,
        linear: false,
        window: None,
    };
    if std::env::var_os("PCSLOP_TIER2_DUMP").is_some() {
        eprintln!("{f}");
    }
    let fallback = e.a.label();
    let lowered = back::lower(&mut e, &f, fallback)?;
    e.emit_cold();
    e.a.bind(fallback);
    let code = e.a.try_finish()?;
    let returns = e.returns.iter().map(|&w| (w, code[w as usize])).collect();
    Some(Compiled {
        stubs: Vec::new(),
        code,
        boundaries: lowered.boundaries,
        insns: lowered.insns,
        chains: e.chains,
        returns,
        unverifiable: false,
        recent: false,
        interp_after: None,
        retry: false,
        x87: lowered.x87,
        x87_loop: false,
        exits: e.exits,
    })
}
