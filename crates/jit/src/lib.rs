//! Runs x86 code by translating it to ARM64 and executing it inside a
//! Hypervisor.framework VM. See docs/architecture.md, "VM runtime layout".

mod block;
mod cache;
mod code;
mod heat;
pub mod layout;
mod long;
mod opkey;
mod runtime;
pub mod shadow;
mod shared;
pub mod state;
mod translate;

use std::hash::{BuildHasherDefault, Hasher};
use std::sync::Arc;

use hvf::{Exit, GuestMemory, Vcpu, VcpuKicker, mem, reg, sysreg};
use x86::bus::Bus;
use x86::cpu::{CS, Cpu, DS, EDX, ES, FS, GS, SS};
use x86::decode::CodeSize;
use x86::interp;

use layout::Space;
use opkey::OpKey;
use runtime::Entries;

/// The Fx hash from rustc-hash (originally Firefox's hash, by the Rust project
/// developers): far cheaper than SipHash for the integer keys used here.
#[derive(Default, Clone, Copy)]
struct FxHasher(u64);

impl Hasher for FxHasher {
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u64(b as u64);
        }
    }

    fn write_u64(&mut self, v: u64) {
        self.0 = (self.0.rotate_left(5) ^ v).wrapping_mul(0x517c_c1b7_2722_0a95);
    }

    fn write_u32(&mut self, v: u32) {
        self.write_u64(v as u64);
    }

    fn write_usize(&mut self, v: usize) {
        self.write_u64(v as u64);
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

type HashMap<K, V> = std::collections::HashMap<K, V, BuildHasherDefault<FxHasher>>;
type HashSet<K> = std::collections::HashSet<K, BuildHasherDefault<FxHasher>>;
use shadow::Shadow;
pub use shared::{MAX_CODE_CACHE, SharedVm};
use block::{BlockInfo, Lists, Rare};
use cache::{CodeCache, Sites};
use code::{Code, Fetch, Reads};
use shared::Request;
use state::{State, ctl, reason, resume};

/// VGA window plus the PAM-controlled ROM/shadow area: left unmapped so every
/// access goes through the board, which knows the current PAM settings.
const LEGACY_HOLE: std::ops::Range<u32> = 0xa_0000..0x10_0000;

/// The fault status of a data abort for an unaligned atomic access.
const ALIGNMENT_FAULT: u64 = 0x21;

/// Blocks by their start EIP.
type DeadBlocks = Vec<(u32, Box<BlockInfo>)>;

/// Blocks of a code page that was written, kept in case an identical page
/// shows up elsewhere (a copy-on-write copy of the same code).
struct DeadPage {
    page: u32,
    blocks: DeadBlocks,
}

/// Copies of one page of code whose blocks `revive` moved between them.
#[derive(Default)]
struct Moves {
    /// The physical pages that lost their blocks.
    from: Vec<u32>,
    /// Times one of those ran again.
    back: u8,
}

/// Times blocks may move back before every copy of the page gets its own.
const MOVES_BACK: u8 = 2;

/// Dead pages kept for `revive`.
const DEAD_PAGES: usize = 4096;

/// Invalidations after which a page switches to self-checking blocks.
const SELF_CHECK_AFTER: u32 = 4;
/// Room for nearly every block's code; the rest are translated again in the next chunk.
const BLOCK_BYTES: usize = 8 << 10;
/// More than any block's code, which may run past its chunk's end before it moves to the next.
const MAX_BLOCK_BYTES: usize = 256 << 10;
/// How far B and BL reach.
const BRANCH_REACH: usize = 128 << 20;

/// Executions of each block that verify mode checks before running it freely.
const VERIFY_RUNS: u8 = 3;

/// Reads through to the real bus, keeps writes to itself; used to run the
/// interpreter alongside translated code without touching guest memory.
struct Overlay<'a, B: Bus> {
    inner: &'a mut B,
    writes: HashMap<u32, u8>,
}

impl<B: Bus> Bus for Overlay<'_, B> {
    fn read8(&mut self, addr: u32) -> u8 {
        match self.writes.get(&addr) {
            Some(&v) => v,
            None => self.inner.read8(addr),
        }
    }

    fn write8(&mut self, addr: u32, value: u8) {
        self.writes.insert(addr, value);
    }

    fn io_read(&mut self, _port: u16, _size: u8) -> u32 {
        0xffff_ffff
    }

    fn io_write(&mut self, _port: u16, _size: u8, _value: u32) {}
}

/// Adds the time until it is dropped to the stats bucket for one exit kind.
struct ExitTimer {
    start: std::time::Instant,
    slot: u8,
    stats: *mut Stats,
}

impl Drop for ExitTimer {
    fn drop(&mut self) {
        let ns = self.start.elapsed().as_nanos() as u64;
        let s = unsafe { &mut *self.stats };
        match self.slot {
            0 => s.miss_ns += ns,
            1 => s.interp_ns += ns,
            2 => s.fault_ns += ns,
            3 => s.mmio_ns += ns,
            _ => {}
        }
    }
}

/// The code on a block's page and the next one, read through the bus.
struct BusCode<'a, B: Bus> {
    cpu: &'a mut Cpu,
    bus: &'a mut B,
    /// The block's page, as a linear and a physical address.
    page: (u64, u32),
    /// The linear page after it, if there is one, and its physical address once that is known.
    next: Option<u64>,
    next_phys: Option<Option<u32>>,
}

impl<B: Bus> Fetch for BusCode<'_, B> {
    fn byte(&mut self, at: u64) -> Option<u8> {
        let page = match at & !0xfff {
            p if p == self.page.0 => self.page.1,
            p if Some(p) == self.next => (*self.next_phys.get_or_insert_with(|| probe_code(self.cpu, self.bus, p)))?,
            _ => return None,
        };
        Some(self.bus.read8(page | at as u32 & 0xfff))
    }

    fn window(&mut self, at: u64) -> Option<u128> {
        self.bus.code_bytes(self.page.1 | at as u32 & 0xfff)
    }
}

struct Expected {
    cpu: Cpu,
    writes: HashMap<u32, u8>,
    eip: u64,
    key: u64,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Stats {
    pub blocks: u64,
    pub translated_insns: u64,
    pub interp_exits: u64,
    pub miss_exits: u64,
    pub shadow_fills: u64,
    pub page_faults: u64,
    /// Guest page faults delivered inside the VM without an exit.
    pub vm_page_faults: u64,
    pub mmio_exits: u64,
    pub smc_invalidations: u64,
    /// Locked accesses that ARM's atomics cannot do, across a 16-byte boundary.
    pub split_locks: u64,
    /// Folded addresses that passed 4 GiB and ran in the interpreter.
    pub wrapped_accesses: u64,
    pub stale_blocks: u64,
    pub vcache_bumps: u64,
    /// MISS exits for blocks that exist but had lost their lookup slot.
    pub lookup_misses: u64,
    /// Shadow entries filled inside the VM without an exit.
    pub vm_fills: u64,
    pub flushes: u64,
    /// Chunks of the code cache emptied for new code, and the blocks that were in them.
    pub cache_evictions: u64,
    pub evicted_blocks: u64,
    /// Times every translation was dropped at once.
    pub cache_resets: u64,
    /// Blocks the interpreter ran because they were not reached often yet.
    pub cold_blocks: u64,
    pub flush_tlb_gen: u64,
    pub nonglobal_flushes: u64,
    /// MOV CR3 done in the VM.
    pub vm_cr3_switches: u64,
    /// Shadow leaves that MOV CR3 in the VM put back instead of leaving them to the next fill.
    pub leaves_kept: u64,
    pub flush_single_all: u64,
    pub flush_multi: u64,
    /// Several interpreter TLB ops taken in without a full flush.
    pub flush_multi_avoided: u64,
    /// Full TLB flushes that dropped the shadow leaves and kept the tables.
    pub leaf_flushes: u64,
    pub leaves_dropped: u64,
    /// Blocks reused for an identical copy of their code page.
    pub revived_blocks: u64,
    /// Blocks that loop back to their start keeping x87 values in registers.
    pub x87_loops: u64,
    /// Blocks compiled by tier 2.
    pub tier2_regions: u64,
    pub flush_pool: u64,
    /// Shadow entries that map the graphics aperture straight to RAM.
    pub aperture_fills: u64,
    /// Times those entries were dropped because the aperture changed.
    pub aperture_flushes: u64,
    /// APIC TPR accesses served inside the VM.
    pub tpr_fast: u64,
    /// SYSENTERs run in translated code.
    pub syscalls: u64,
    /// Nanoseconds inside `hv_vcpu_run`, and handling each kind of exit.
    pub vm_ns: u64,
    pub miss_ns: u64,
    pub interp_ns: u64,
    /// Time following the interpreter's TLB flushes, part of the exit times.
    pub shadow_ns: u64,
    pub fault_ns: u64,
    pub mmio_ns: u64,
}

/// Why `Jit::run` returned.
#[derive(Debug)]
pub enum RunExit {
    /// The CPU left the modes the translator handles, halted, or the
    /// interpreter reported something other than `Continue`.
    Interp(interp::Exit),
    /// The vCPU was kicked; the caller should service devices.
    Kicked,
}

pub struct Jit {
    vcpu: Vcpu,
    mem: GuestMemory,
    space: Space,
    /// The space for code outside long mode.
    home: Space,
    /// Whether everything is set up for long mode (see `long.rs`).
    long: bool,
    /// In long mode, what block keys have in place of EIP's page.
    pages: long::Pages,
    iret: Option<long::Iret>,
    entries: Entries,
    /// Shadow trees for CPL 0 and CPL 3 (only x86 user pages).
    shadow: [Shadow; 2],
    /// Which tree TTBR0 points at.
    root: usize,
    shadow_key: Option<u64>,
    /// Whether new blocks count their entries and exits.
    counting: bool,
    /// Whether every block goes through tier 2 first (PCSLOP_JIT_TIER2=eager).
    tier2_eager: bool,
    /// Whether x87 code stays with tier 1 (PCSLOP_JIT_TIER2_X87=exact).
    tier2_exact_x87: bool,
    /// Whether blocks that turn out hot are compiled again by tier 2 (on unless PCSLOP_JIT_TIER2=off).
    tier2_auto: bool,
    /// Samples per tier-1 block, from the periodic kicks.
    tier2_samples: HashMap<u64, u32>,
    /// Blocks to compile with tier 2 at the next dispatch.
    tier2_queue: Vec<u64>,
    /// Blocks tier 2 already compiled or declined.
    tier2_tried: HashSet<u64>,
    /// Next free counter in `layout::COUNTERS`.
    counters_next: usize,
    /// Whether the shadow tables were filled with x86 paging enabled.
    shadow_paged: bool,
    /// Physical APIC page and whether its x86 mapping is global, while
    /// `State::apic_va` is set.
    apic: Option<(u32, bool)>,
    cache: CodeCache,
    blocks: HashMap<u64, Box<BlockInfo>>,
    ahead_cache: HashMap<u64, Ahead>,
    /// Blocks translated while their first instruction could not be read.
    retry: HashSet<u64>,
    code_pages: HashMap<u32, Vec<u64>>,
    /// Dead pages by (linear page, user), oldest first.
    dead: HashMap<(u32, bool), Vec<DeadPage>>,
    dead_order: std::collections::VecDeque<(u32, bool)>,
    /// Physical code pages by the (linear page, user) of their blocks.
    code_by_lin: HashMap<(u32, bool), Vec<u32>>,
    moves: HashMap<(u32, bool), Moves>,
    /// Times each physical page lost its translations to writes.
    smc_counts: HashMap<u32, u32>,
    /// Pages written too often to write-protect: their blocks check their own
    /// code bytes on entry instead.
    self_check: HashSet<u32>,
    /// Chain sites (code cache offsets) waiting for a block at a physical address.
    chain_wanted: HashMap<u64, Sites>,
    /// Chain sites patched to jump straight into the block at a physical address.
    chain_in: HashMap<u64, Sites>,
    /// Linear pages mapped writable in the shadow tables, by physical page, but
    /// for the leaves in the list of an address space (see `listed`).
    writable: [HashMap<u32, Vec<u64>>; 2],
    /// Shadow leaf entries for physical addresses above RAM (the aperture
    /// among them), cleared when `Bus::aperture_epoch` changes.
    aperture_leaves: [HashSet<usize>; 2],
    aperture_epoch: u64,
    pub stats: Stats,
    /// Runs each block against the interpreter and stops at the first difference.
    pub verify: bool,
    /// Whether the interpreter goes on where translated code would soon come back to it. Off in tests.
    pub interp_runs: bool,
    /// The visit at which a block is translated, for a fixed one. The interpreter runs it before that.
    pub warmup: Option<u8>,
    reads: Box<Reads>,
    heat: heat::Heat,
    /// Fills shadow entries inside the VM; PCSLOP_JIT_NO_VM_FILL turns it off.
    pub vm_fill: bool,
    /// FEAT_AFP works in the guest, so SSE arithmetic can run on the A64 FPU.
    afp: bool,
    fpcr: u64,
    /// Verify only blocks with recent translations (PCSLOP_JIT_VERIFY=new).
    verify_recent_only: bool,
    /// Verify only segmented blocks (PCSLOP_JIT_VERIFY=seg).
    verify_seg_only: bool,
    /// Measures time spent in the VM and per exit kind (PCSLOP_JIT_PROFILE).
    timing: bool,
    audit: bool,
    /// Audit every this many runs (the value of PCSLOP_JIT_AUDIT).
    audit_every: u32,
    audit_tick: u32,
    audit_seen: HashSet<(usize, u64, u32)>,
    /// Interpreter exits by opcode, and untranslated instructions interpreted
    /// after an exit without one of their own, when profiling is on.
    interp_profile: Option<HashMap<OpKey, (u64, u64)>>,
    /// Interpreter exits by `Mode`, when profiling is on.
    interp_modes: [u64; Mode::ALL.len()],
    /// Interpreter exits and the nanoseconds their first instruction took, by (opcode, site), when profiling is on.
    interp_sites: HashMap<(OpKey, u32), (u64, u64)>,
    /// Translations by block start, when profiling is on.
    translated_at: HashMap<u32, u64>,
    /// Where the vCPU was at each kick while profiling: guest EIP of the
    /// translated block, or a runtime offset (negative keys, 64-byte buckets).
    pc_samples: HashMap<i64, u64>,
    /// Profile samples per block key.
    block_samples: HashMap<u64, u64>,
    /// Profile samples per host PC in the code cache.
    host_samples: HashMap<u64, u64>,
    /// What the state loaded into the VM translates for: None for flat code.
    seg: Option<translate::Seg>,
    /// `seg_key` of `seg`, or 0.
    key_ctx: u64,
    /// Flat code's VEPOCH and GEPOCH while the state holds a segmented context's.
    flat_epochs: (u32, u32),
    /// A small index for each segmented context (by `epoch_key`): its epoch,
    /// both VEPOCH and GEPOCH while it runs, is `seg_gen` plus the index.
    seg_index: HashMap<u64, u32>,
    /// The first epoch of the current generation; each bump starts a new one.
    seg_gen: u32,
    /// The segmented context whose epoch the state holds, or None for flat code.
    epoch_ctx: Option<u64>,
    pm_timer: Option<(u16, u64, u64)>,
    port_loans_short: u32,
    port_loan_pause: u32,
    /// This CPU's number in `shared`.
    cpu: usize,
    /// `Request`s that wait until no translated code is running.
    deferred: Vec<Request>,
    /// Declared last so it is dropped after the vCPU.
    shared: Arc<SharedVm>,
}

/// Offset of the two-entry lookup bucket for `key`; the runtime's dispatcher
/// computes the same Fibonacci hash.
fn bucket(key: u64) -> usize {
    let shift = 64 - (layout::LOOKUP_ENTRIES.trailing_zeros() - 1);
    layout::LOOKUP + ((key.wrapping_mul(runtime::HASH_MUL) >> shift) as usize) * 32
}

/// Blocks are looked up by physical address, EIP page (their code embeds
/// EIPs) and whether they run at CPL 3; segmented blocks OR in `seg_key`.
/// Blocks that run at any address leave the page out (see `Jit::block_key`).
fn block_key(phys: u32, eip: u32, user: bool) -> u64 {
    phys as u64 | (user as u64) << 32 | ((eip >> 12) as u64) << 33
}

/// How `interp_run` treats the instruction at an address; REP string ops Stop,
/// since the interpreter would run them to the end, and so do LOCKed ones when
/// other CPUs would have to wait for them.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ahead {
    Exits,
    Runs,
    Stop,
    /// IN from DX with this many bytes.
    In(u8),
}

/// Firmware expects an SMI that it sends itself to come at once.
fn interrupt_due<B: Bus>(cpu: &Cpu, bus: &mut B) -> bool {
    cpu.flag(x86::cpu::flags::IF) && bus.intr() || !cpu.smm && bus.smi_due()
}

/// The visit at which a block is translated once the code cache has been full.
/// Until then it is the first: most blocks run again, and a visit to the
/// interpreter costs half a translation. In a full cache, those that do not run
/// again also push out others.
const WARMUP_FULL: u8 = 2;
const INTERP_RUN_MAX: usize = 4096;
/// Lists of a page's writable mappings this long are checked before they grow.
const WRITERS_PRUNE_MIN: usize = 16;
const INTERP_RUN_TAIL: usize = 12;
const INTERP_RUN_SHORT: usize = 4;

/// Accesses that make up for the trip into the VM. After `PORT_LOAN_TRIES`
/// loans in a row that saw fewer, `PORT_LOAN_PAUSE` port reads go without.
const PORT_LOAN_WORTH: u32 = 8;
const PORT_LOAN_TRIES: u32 = 4;
const PORT_LOAN_PAUSE: u32 = 256;

/// CPU modes, as the emulator reports where interpreted time goes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// 32-bit protected mode with flat CS, SS, DS and ES.
    Flat,
    Real,
    V86,
    /// Protected mode with a 16-bit code segment.
    Pm16,
    /// Any other 32-bit protected mode state: segment bases or limits, or CPL 1 or 2.
    Seg32,
    /// Long mode, compatibility mode included.
    Long,
}

impl Mode {
    pub const ALL: [Mode; 6] = [Mode::Real, Mode::V86, Mode::Pm16, Mode::Seg32, Mode::Flat, Mode::Long];

    pub fn name(self) -> &'static str {
        match self {
            Mode::Flat => "flat",
            Mode::Real => "real",
            Mode::V86 => "v86",
            Mode::Pm16 => "pm16",
            Mode::Seg32 => "seg32",
            Mode::Long => "long",
        }
    }
}

pub fn mode(cpu: &Cpu) -> Mode {
    if !cpu.protected_mode() {
        Mode::Real
    } else if cpu.long_mode {
        Mode::Long
    } else if cpu.v86_mode() {
        Mode::V86
    } else if !cpu.segs[CS].big() {
        Mode::Pm16
    } else if [CS, SS, DS, ES].iter().all(|&s| cpu.segs[s].base == 0 && cpu.segs[s].limit == 0xffff_ffff) && matches!(cpu.cpl(), 0 | 3) {
        Mode::Flat
    } else {
        Mode::Seg32
    }
}

/// What the translator makes of the code at CS:EIP.
enum Ctx {
    /// 32-bit protected mode at CPL 0 or 3 with flat CS, SS, DS and ES.
    Flat,
    Seg(translate::Seg),
    /// Long mode, with 64-bit code or in compatibility mode.
    Long {
        code64: bool,
    },
    Unsupported,
}

/// Whether segmented code runs translated; PCSLOP_JIT_SEG=off leaves it to the interpreter.
fn seg_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| !std::env::var("PCSLOP_JIT_SEG").is_ok_and(|v| v == "off"))
}

/// The address space new CPUs start with; PCSLOP_JIT_SPACE=48 picks the one for 64-bit guests.
fn default_space() -> Space {
    if std::env::var("PCSLOP_JIT_SPACE").is_ok_and(|v| v == "48") { Space::Full48 } else { Space::Low32 }
}

/// PCSLOP_JIT_WARMUP=N translates blocks when they are reached for the Nth time.
fn default_warmup() -> Option<u8> {
    std::env::var("PCSLOP_JIT_WARMUP").ok()?.parse().ok()
}

fn ctx(cpu: &Cpu) -> Ctx {
    use translate::SegKind;
    // SMRAM decodes only in SMM, which translated code knows nothing about.
    if cpu.smm {
        return Ctx::Unsupported;
    }
    if cpu.long_mode {
        return long::ctx(cpu);
    }
    let cs = &cpu.segs[CS];
    let flat = |s: usize| cpu.segs[s].base == 0 && cpu.segs[s].limit == 0xffff_ffff;
    let pm = cpu.protected_mode() && !cpu.v86_mode();
    let whole = |s: usize| flat(s) && seg_limits(cpu, s) == (0, 1 << 32, 1 << 32);
    if pm && matches!(cpu.cpl(), 0 | 3) && cs.big() && flat(CS) && [SS, DS, ES].iter().all(|&s| whole(s)) {
        return Ctx::Flat;
    }
    if !seg_enabled() {
        return Ctx::Unsupported;
    }
    let kind = if !cpu.protected_mode() {
        SegKind::Real
    } else if cpu.v86_mode() {
        SegKind::V86
    } else if matches!(cpu.cpl(), 0 | 3) {
        SegKind::Pm
    } else {
        return Ctx::Unsupported;
    };
    let code16 = !cs.big();
    // 32-bit segmented code keeps EIP's page in its lookup key, and so needs
    // a page-aligned CS base.
    if !code16 && (kind != SegKind::Pm || cs.base & 0xfff != 0) {
        return Ctx::Unsupported;
    }
    Ctx::Seg(translate::Seg { kind, code16, stack16: !cpu.segs[SS].big(), cs_base: cs.base as u32 })
}

/// `interp::translate_code` for a page that nothing may be fetched from: CR2 stays as it is.
fn probe_code<B: Bus>(cpu: &mut Cpu, bus: &mut B, lin: u64) -> Option<u32> {
    let cr2 = cpu.cr2;
    let phys = interp::translate_code(cpu, bus, lin).ok();
    cpu.cr2 = cr2;
    phys
}

fn code_size(cpu: &Cpu) -> CodeSize {
    match (cpu.code64(), cpu.segs[CS].big()) {
        (true, _) => CodeSize::Bits64,
        (_, true) => CodeSize::Bits32,
        _ => CodeSize::Bits16,
    }
}

/// True for CPU states whose code the translator can run.
pub fn supported(cpu: &Cpu) -> bool {
    !matches!(ctx(cpu), Ctx::Unsupported)
}

/// The bits a segmented block's lookup key adds to `block_key`: bit 63, the
/// kind and sizes, and for 16-bit code (whose EIP page fits in 4 bits) the low
/// bits of the CS base, so the key determines EIP from the physical address.
fn seg_key(s: &translate::Seg) -> u64 {
    let low = if s.code16 { ((s.cs_base & 0xfff) as u64) << 37 } else { 0 };
    1 << 63 | (s.kind as u64) << 53 | (s.code16 as u64) << 55 | (s.stack16 as u64) << 56 | low
}

/// Identifies a segmented context for dispatcher epochs: everything the code
/// at an EIP depends on.
fn epoch_key(s: &translate::Seg, user: bool) -> u64 {
    s.cs_base as u64 | (s.kind as u64) << 32 | (s.code16 as u64) << 34 | (s.stack16 as u64) << 35 | (user as u64) << 36
}

/// Whether an `epoch_key` is that of `state::WINDOW`, at either CPL.
fn in_window(c: u64) -> bool {
    c & !(1 << 36) == (translate::SegKind::Pm as u64) << 32
}

/// The EIP of the block with lookup key `key`.
fn key_eip(key: u64) -> u32 {
    let phys = key as u32;
    if key >> 63 != 0 && key >> 55 & 1 != 0 {
        let cs_low = (key >> 37) as u32 & 0xfff;
        ((key >> 33) as u32 & 0xf) << 12 | (phys.wrapping_sub(cs_low) & 0xfff)
    } else {
        ((key >> 33) as u32 & 0xf_ffff) << 12 | (phys & 0xfff)
    }
}

/// The offsets accesses through segment register `seg` may use, as
/// `State::seg_lo`, `seg_rlim` and `seg_wlim` hold them.
fn seg_limits(cpu: &Cpu, seg: usize) -> (u64, u64, u64) {
    use x86::cpu::attr;
    let s = &cpu.segs[seg];
    let (lo, end) = if s.attr & (attr::CODE | attr::DC) == attr::DC {
        (s.limit as u64 + 1, if s.big() { 1 << 32 } else { 1 << 16 })
    } else {
        (0, s.limit as u64 + 1)
    };
    if !cpu.protected_mode() || cpu.v86_mode() {
        return (lo, end, end);
    }
    if !s.present() || s.attr & attr::S == 0 {
        return (0, 0, 0);
    }
    let (code, rw) = (s.attr & attr::CODE != 0, s.attr & attr::RW != 0);
    (lo, if code && !rw { 0 } else { end }, if code || !rw { 0 } else { end })
}

/// The `layout::CTX_TABLE` entry for contexts with CS base `base`; translated
/// far transfers compute the same.
fn ctx_slot(base: u32) -> usize {
    ((base >> 4 ^ base >> 16) as usize) & (layout::CTX_ENTRIES - 1)
}

/// First epoch of segmented contexts; flat code's stay below it.
const SEG_EPOCH0: u32 = 1 << 29;
/// Segmented contexts per generation of epochs.
const SEG_STRIDE: u32 = 1 << 13;

/// A counted block's first EIP, entries, and exits as (target, taken).
pub type BlockCount = (u32, u64, Vec<(u32, u64)>);

fn state_in(mem: &GuestMemory) -> &State {
    // SAFETY: the state is there from the start, and any bytes make a valid one.
    unsafe { &*(mem.as_ptr().add(layout::STATE) as *const State) }
}

/// What loading `sel` with descriptor `d` puts into a segment register.
fn segment(sel: u16, d: u64) -> x86::cpu::Segment {
    let base = (d >> 16) as u32 & 0xff_ffff | ((d >> 56) as u32) << 24;
    let raw = d as u32 & 0xffff | ((d >> 48) as u32 & 0xf) << 16;
    let limit = if d >> 55 & 1 != 0 { raw << 12 | 0xfff } else { raw };
    x86::cpu::Segment { selector: sel, attr: (d >> 40) as u16 & 0xf0ff, base: base as u64, limit }
}

impl Jit {
    /// Creates a VM with one CPU and `ram` (the board's RAM, at guest physical 0) mapped in.
    ///
    /// # Safety
    /// `ram` must stay valid for `ram_len` bytes for the lifetime of the `Jit`.
    pub unsafe fn new(ram: *mut u8, ram_len: usize) -> hvf::Result<Jit> {
        Jit::for_cpu(Arc::new(unsafe { SharedVm::new(ram, ram_len, 1)? }), 0)
    }

    /// The JIT of CPU `cpu`, for the thread that runs it.
    pub fn for_cpu(shared: Arc<SharedVm>, cpu: usize) -> hvf::Result<Jit> {
        Jit::with_space(shared, cpu, default_space())
    }

    fn with_space(shared: Arc<SharedVm>, cpu: usize, space: Space) -> hvf::Result<Jit> {
        let (vm, smp, ram_len) = (shared.vm(), shared.smp(), shared.ram().1);
        let ipa = layout::ipa(cpu);
        let cache = CodeCache::new(shared.code_cache());
        let size = cache.end().next_multiple_of(2 << 20);
        let mut rt = GuestMemory::new(size).expect("runtime memory");
        let (_, entries) = runtime::build(smp, space);
        rt.as_mut_slice()[layout::LOOKUP..layout::LOOKUP + layout::LOOKUP_ENTRIES * 16].fill(0xff);
        rt.as_mut_slice()[layout::RSTACK..layout::RSTACK + layout::RSTACK_BYTES].fill(0xff);
        rt.as_mut_slice()[layout::FAULT_SITES..layout::FAULT_SITES_END].fill(0xff);
        rt.as_mut_slice()[layout::CTX_TABLE..layout::CTX_TABLE + layout::CTX_ENTRIES * 16].fill(0xff);
        unsafe { vm.map(rt.as_ptr(), ipa, size, mem::RWX)? };

        let vcpu = Vcpu::new(vm)?;
        let mut jit = Jit {
            vcpu,
            mem: rt,
            space,
            home: space,
            long: false,
            pages: Default::default(),
            iret: None,
            entries,
            shadow: {
                let mid = (layout::SHADOW_POOL + layout::SHADOW_POOL_END) / 2;
                [Shadow::new(ipa, layout::SHADOW_POOL, mid), Shadow::new(ipa, mid, layout::SHADOW_POOL_END)]
            },
            root: 0,
            shadow_key: None,
            counting: std::env::var_os("PCSLOP_JIT_PROFILE").is_some() || std::env::var_os("PCSLOP_JIT_COUNT").is_some(),
            counters_next: 0,
            tier2_eager: std::env::var("PCSLOP_JIT_TIER2").is_ok_and(|v| v == "eager"),
            tier2_exact_x87: std::env::var("PCSLOP_JIT_TIER2_X87").is_ok_and(|v| v == "exact"),
            tier2_auto: !std::env::var("PCSLOP_JIT_TIER2").is_ok_and(|v| v == "off" || v == "eager"),
            tier2_samples: HashMap::default(),
            tier2_queue: Vec::new(),
            tier2_tried: HashSet::default(),
            shadow_paged: false,
            apic: None,
            cache,
            blocks: HashMap::default(),
            ahead_cache: HashMap::default(),
            retry: HashSet::default(),
            code_pages: HashMap::default(),
            dead: HashMap::default(),
            dead_order: Default::default(),
            code_by_lin: HashMap::default(),
            moves: HashMap::default(),
            smc_counts: HashMap::default(),
            self_check: Default::default(),
            writable: [HashMap::default(), HashMap::default()],
            aperture_leaves: [HashSet::default(), HashSet::default()],
            aperture_epoch: 0,
            chain_wanted: HashMap::default(),
            chain_in: HashMap::default(),
            stats: Stats::default(),
            interp_profile: std::env::var_os("PCSLOP_JIT_PROFILE").map(|_| HashMap::default()),
            interp_modes: [0; Mode::ALL.len()],
            interp_sites: HashMap::default(),
            translated_at: HashMap::default(),
            pc_samples: HashMap::default(),
            block_samples: HashMap::default(),
            host_samples: HashMap::default(),
            verify: !smp && std::env::var_os("PCSLOP_JIT_VERIFY").is_some(),
            seg: None,
            key_ctx: 0,
            flat_epochs: (0, 0),
            seg_index: HashMap::default(),
            seg_gen: SEG_EPOCH0,
            epoch_ctx: None,
            interp_runs: true,
            warmup: default_warmup(),
            reads: Box::default(),
            heat: heat::Heat::new(),
            vm_fill: std::env::var_os("PCSLOP_JIT_NO_VM_FILL").is_none(),
            afp: false,
            fpcr: 0,
            verify_recent_only: std::env::var("PCSLOP_JIT_VERIFY").is_ok_and(|v| v == "new"),
            verify_seg_only: std::env::var("PCSLOP_JIT_VERIFY").is_ok_and(|v| v == "seg"),
            timing: std::env::var_os("PCSLOP_JIT_PROFILE").is_some(),
            audit: std::env::var_os("PCSLOP_JIT_AUDIT").is_some(),
            audit_every: std::env::var("PCSLOP_JIT_AUDIT").ok().and_then(|v| v.parse().ok()).unwrap_or(1).max(1),
            audit_tick: 0,
            audit_seen: HashSet::default(),
            pm_timer: None,
            port_loans_short: 0,
            port_loan_pause: 0,
            cpu,
            deferred: Vec::new(),
            shared,
        };
        for t in &mut jit.shadow {
            t.flush(jit.mem.as_mut_slice());
        }
        jit.state().ram_size = ram_len as u32;
        let pending = &mut jit.state().pending as *mut u32;
        jit.shared.plug_in(cpu, jit.vcpu.kicker(), pending);
        let v = &jit.vcpu;
        if smp {
            v.set_tso(true)?;
        }
        v.set_sys_reg(sysreg::MAIR_EL1, 0xff)?;
        v.set_sys_reg(sysreg::CPACR_EL1, 3 << 20)?;
        v.set_vtimer_offset(0)?;
        v.set_sys_reg(sysreg::SCTLR_EL1, 0x30d0_0800 | 1 | 1 << 2 | 1 << 12)?;
        v.set_reg(reg::CPSR, 0x3c5)?;
        let probe = state::fpcr_for(x86::cpu::mxcsr::RESET);
        v.set_reg(reg::FPCR, probe)?;
        jit.afp = v.reg(reg::FPCR)? == probe && std::env::var_os("PCSLOP_JIT_NO_SSE").is_none();
        jit.fpcr = if jit.afp { probe } else { 0 };
        if !jit.afp {
            v.set_reg(reg::FPCR, 0)?;
        }
        jit.state().fpcr_mode = (jit.fpcr & state::FPCR_MODE_MASK) as u32;
        jit.set_up_space()?;
        Ok(jit)
    }

    /// Puts the runtime where `space` has it and points the vCPU there.
    fn set_up_space(&mut self) -> hvf::Result<()> {
        const BOTH: u64 = 1 << 8 | 1 << 10 | 3 << 12 | 1 << 24 | 1 << 26 | 3 << 28 | 2 << 30 | 1 << 32 | 1 << 36;
        let (space, smp, ipa) = (self.space, self.shared.smp(), layout::ipa(self.cpu));
        let (code, entries) = runtime::build(smp, space);
        assert!(layout::VECTORS + code.len() * 4 <= layout::LONG_VECTORS);
        self.entries = entries;
        self.mem.write_words(layout::VECTORS, &code);
        let long = self.long;
        if long {
            let (code, entries) = runtime::long::build(smp);
            self.entries = entries;
            self.mem.write_words(layout::LONG_VECTORS, &code);
        }
        shadow::build_ttbr1(self.mem.as_mut_slice(), ipa, smp, space);
        let (sizes, top, state_at) = match space {
            Space::Low32 => (32 | 25 << 16, layout::TTBR1_L1, 0),
            Space::Full48 => {
                for (tree, top) in self.shadow.iter().zip(layout::TTBR0_L0) {
                    tree.link_top(self.mem.as_mut_slice(), top);
                }
                (16 | 16 << 16, layout::TTBR1_L0, runtime::STATE_AT as u64)
            }
        };
        let (vectors, ttbr1, far_at) = if long {
            (layout::LONG_VECTORS, self.ttbr1(self.root), runtime::long::STATE_FAR_AT)
        } else {
            (layout::VECTORS, ipa + top as u64, runtime::STATE_FAR_AT)
        };
        let (root, ttbr0) = (self.shadow[self.root].root_va(space), self.ttbr0(self.root));
        let s = self.state();
        s.shadow_root = root;
        s.lookup = space.va(layout::LOOKUP);
        s.vlookup = space.va(layout::VLOOKUP);
        // The lines noted so far have addresses of the old space.
        s.ctl = s.ctl & !ctl::IC_LINES | ctl::TLBI_ALL | ctl::IC_IALLU;
        s.ic_count = 0;
        let v = &self.vcpu;
        v.set_sys_reg(sysreg::TCR_EL1, BOTH | sizes)?;
        v.set_sys_reg(sysreg::TTBR0_EL1, ttbr0)?;
        v.set_sys_reg(sysreg::TTBR1_EL1, ttbr1)?;
        v.set_sys_reg(sysreg::VBAR_EL1, space.va(vectors))?;
        v.set_sys_reg(sysreg::SP_EL1, space.va(layout::STACK_TOP))?;
        v.set_reg(reg::PC, space.va(self.entries.resume))?;
        let state = space.va(layout::STATE);
        v.set_reg(reg::X0 + u32::from(runtime::STATE.0), state + state_at)?;
        v.set_reg(reg::X0 + u32::from(runtime::STATE_FAR.0), state + far_at as u64)
    }

    pub fn shared(&self) -> &Arc<SharedVm> {
        &self.shared
    }

    /// TTBR0 for shadow tree `r`. Each tree has its own ASID on each CPU and
    /// in each of its address spaces.
    fn ttbr0(&self, r: usize) -> u64 {
        let root = match self.space {
            _ if self.long => layout::ipa(self.cpu) + layout::LONG_TOP[r] as u64,
            Space::Low32 => self.shadow[r].root_ipa(),
            Space::Full48 => layout::ipa(self.cpu) + layout::TTBR0_L0[r] as u64,
        };
        let space = state_in(&self.mem).space as usize;
        root | ((2 * (self.cpu * layout::SPACES + space) + r + 1) as u64) << 48
    }

    /// Compares every shadow mapping with the x86 page tables and reports
    /// mappings that disagree (PCSLOP_JIT_AUDIT).
    fn audit<B: Bus>(&mut self, cpu: &Cpu, bus: &mut B) {
        if cpu.cr0 & x86::cpu::cr0::PG == 0 || cpu.cr4 & x86::cpu::cr4::PAE != 0 {
            return;
        }
        self.audit_tick += 1;
        if !self.audit_tick.is_multiple_of(self.audit_every) {
            return;
        }
        let pse = cpu.cr4 & x86::cpu::cr4::PSE != 0;
        let pge = cpu.cr4 & x86::cpu::cr4::PGE != 0;
        let mut reported = 0;
        for r in 0..2 {
            let tracked: HashSet<usize> = self.nonglobal_leaves(r).into_iter().collect();
            for (lin64, phys, writable, off) in self.shadow[r].leaves(self.mem.as_slice()) {
                let lin = lin64 as u32;
                let pde = bus.read32((cpu.cr3 as u32 & !0xfff) + (lin >> 22) * 4);
                let want = if pde & 1 == 0 {
                    None
                } else if pde & 0x80 != 0 && pse {
                    Some(((pde & 0xffc0_0000) | (lin & 0x3f_f000), pde, pde))
                } else {
                    let pte = bus.read32((pde & !0xfff) + ((lin >> 12) & 0x3ff) * 4);
                    (pte & 1 != 0).then_some((pte & !0xfff, pde & pte, pte))
                };
                if writable && self.code_pages.contains_key(&phys) {
                    let listed = tracked.contains(&off) || self.writable[r].get(&phys).is_some_and(|l| l.contains(&lin64));
                    eprintln!("AUDIT writable code page: root {r} lin {lin:#010x} phys {phys:#x} listed {listed} x86 {want:x?}");
                }
                let want = want.map(|(p, perms, leaf)| (if p != phys { bus.aperture_page(p).unwrap_or(p) } else { p }, perms, leaf));
                let why = match want {
                    None => "not present",
                    Some((p, _, _)) if p != phys => "other page",
                    Some((_, perms, _)) if writable && perms & 2 == 0 => "writable",
                    Some((_, perms, _)) if r == 1 && perms & 4 == 0 => "supervisor page in user tree",
                    Some((_, _, leaf)) if !(pge && leaf & 0x100 != 0) && !tracked.contains(&off) => "untracked non-global",
                    _ => continue,
                };
                if reported < 10 && self.audit_seen.insert((r, lin64, phys)) {
                    reported += 1;
                    eprintln!(
                        "AUDIT {why}: root {r} lin {lin:#010x} shadow {phys:#x}{} x86 {want:x?} gen {}",
                        if writable { " rw" } else { " ro" },
                        cpu.tlb.generation
                    );
                }
            }
        }
    }

    /// The runtime's shared state fields, for the control socket.
    pub fn debug_state(&mut self) -> String {
        let s = self.state();
        format!(
            "jit eip={:#x} reason={} pending={} irq={} if={} budget={} user={} ctl={}",
            s.eip, s.reason, s.pending, s.irq, s.if_flag, s.budget, s.user, s.ctl
        )
    }

    pub fn profiling(&self) -> bool {
        self.interp_profile.is_some()
    }

    /// Turns exit timing and the interpreter-exit histogram on or off.
    pub fn set_profiling(&mut self, on: bool) {
        self.timing = on;
        self.interp_profile = on.then(HashMap::default);
        self.interp_modes = [0; Mode::ALL.len()];
        self.interp_sites.clear();
        self.translated_at.clear();
        self.pc_samples.clear();
        self.block_samples.clear();
        self.host_samples.clear();
        let n = 4 * self.counters_next;
        self.mem.as_mut_slice()[layout::COUNTERS..layout::COUNTERS + n].fill(0);
        let s = &mut self.stats;
        (s.vm_ns, s.miss_ns, s.interp_ns, s.fault_ns, s.mmio_ns, s.shadow_ns) = (0, 0, 0, 0, 0, 0);
    }

    /// Time per exit kind and the most frequent interpreted opcodes since profiling began.
    pub fn profile_report(&self) -> String {
        let Some(p) = &self.interp_profile else { return "profiling is off (profile on)".into() };
        let s = &self.stats;
        let ms = |ns: u64| ns as f64 / 1e6;
        let exits: u64 = p.values().map(|n| n.0).sum();
        let mut v: Vec<_> = p.iter().collect();
        v.sort_by_key(|(_, n)| std::cmp::Reverse(n.0 + n.1));
        let top: String = v
            .iter()
            .take(40)
            .map(|(k, n)| format!("{:>10} {:5.1}% {:>10}  {k}\n", n.0, n.0 as f64 * 100.0 / exits.max(1) as f64, n.1))
            .collect();
        let mut sites: Vec<_> = self.interp_sites.iter().collect();
        sites.sort_by_key(|s| std::cmp::Reverse(s.1.0));
        let site = |((k, eip), n): &(&(OpKey, u32), &(u64, u64))| format!("[{k}]@{eip:08x}:{}", n.0);
        let by_count: Vec<String> = sites.iter().take(20).map(site).collect();
        sites.sort_by_key(|s| std::cmp::Reverse(s.1.1));
        let by_time: Vec<String> = sites.iter().take(20).map(|s| format!("{}/{:.1}ms", site(s), s.1.1 as f64 / 1e6)).collect();
        let mut again: Vec<_> = self.translated_at.iter().filter(|(_, n)| **n > 1).collect();
        again.sort_by(|a, b| b.1.cmp(a.1));
        let retranslated: u64 = again.iter().map(|(_, n)| **n - 1).sum();
        let again: Vec<String> = again.iter().take(12).map(|(eip, n)| format!("{eip:08x}:{n}")).collect();
        let total: u64 = self.pc_samples.values().sum();
        let mut pcs: Vec<_> = self.pc_samples.iter().collect();
        pcs.sort_by(|a, b| b.1.cmp(a.1));
        let runtime: u64 = self.pc_samples.iter().filter(|(k, _)| **k < 0).map(|(_, n)| n).sum();
        let hot: Vec<String> =
            pcs.iter().take(30).map(|(k, n)| if **k < 0 { format!("rt+{:#x}:{n}", -**k - 1) } else { format!("{:#x}:{n}", **k) }).collect();
        format!(
            "ms in vm {:.0} miss {:.0} interp {:.0} fault {:.0} mmio {:.0} (shadow flushes {:.0})\ninterpreter exits by mode: {}\ninterpreter exits by opcode (exits, share, interpreted after another exit, form):\n{}by site: {}\nby time in the exiting instruction: {}\n{} translations, {retranslated} of blocks translated before; most often: {}\n{total} samples, {runtime} in the runtime; hottest: {}",
            ms(s.vm_ns),
            ms(s.miss_ns),
            ms(s.interp_ns),
            ms(s.fault_ns),
            ms(s.mmio_ns),
            ms(s.shadow_ns),
            Mode::ALL.iter().map(|&m| format!("{} {}", m.name(), self.interp_modes[m as usize])).collect::<Vec<_>>().join(" "),
            top,
            by_count.join(" "),
            by_time.join(" "),
            self.translated_at.values().sum::<u64>(),
            again.join(" "),
            hot.join(" ")
        )
    }

    /// Writes the `n` blocks with the most profile samples into `dir`: for
    /// each, `NN.x86` (guest code from the block's first instruction) and
    /// `NN.a64` (its translation), plus `index.txt` listing rank, samples,
    /// guest address, instruction count and host size. `scripts/jit-blocks`
    /// disassembles them side by side.
    /// With `by_count`, ranks blocks by entries times x86 instructions from the
    /// execution counters instead of by samples, and writes `NN.exits`: each
    /// counted exit's target and how often it was taken.
    pub fn dump_hot_blocks<B: Bus>(&self, bus: &mut B, dir: &std::path::Path, n: usize, by_count: bool) -> std::io::Result<String> {
        std::fs::create_dir_all(dir)?;
        let counter = |i: usize| {
            let at = layout::COUNTERS + 4 * i;
            u32::from_le_bytes(self.mem.as_slice()[at..at + 4].try_into().unwrap()) as u64
        };
        let entries = |b: &BlockInfo| b.counters().map_or(0, |c| counter(c.0));
        let mut hot: Vec<(u64, u64)> = if by_count {
            self.blocks.iter().map(|(k, b)| (*k, entries(b) * b.insns as u64)).filter(|(_, w)| *w > 0).collect()
        } else {
            self.block_samples.iter().map(|(k, n)| (*k, *n)).collect()
        };
        hot.sort_by_key(|h| std::cmp::Reverse(h.1));
        let total: u64 = if by_count { hot.iter().map(|h| h.1).sum() } else { self.pc_samples.values().sum() };
        let what = if by_count { "x86 instructions run" } else { "samples" };
        let mut index = format!("# rank weight share eip phys user insns host_bytes entries tier (weight: {what}, of {total})\n");
        for (rank, (key, samples)) in hot.iter().take(n).enumerate() {
            let Some(b) = self.blocks.get(key) else { continue };
            if let Some((i, exits)) = b.counters() {
                let lines: String = exits.iter().enumerate().map(|(k, t)| format!("{t:08x} {}\n", counter(i + 1 + k))).collect();
                std::fs::write(dir.join(format!("{rank:02}.exits")), lines)?;
            }
            let off = b.site.at();
            let host = &self.mem.as_slice()[off..self.cache.block_end(off)];
            let phys = *key as u32;
            let first = b.boundaries().next().map_or(0, |(_, e)| e);
            let last = b.boundaries().next_back().map_or(first, |(_, e)| e);
            let len = (last.wrapping_sub(first) + 16).min(4096);
            let guest: Vec<u8> = (0..len).map(|i| bus.read8(phys.wrapping_add(i))).collect();
            std::fs::write(dir.join(format!("{rank:02}.x86")), &guest)?;
            std::fs::write(dir.join(format!("{rank:02}.a64")), host)?;
            let mut hits = String::new();
            for word in 0..host.len() / 4 {
                if let Some(n) = self.host_samples.get(&(b.va + 4 * word as u64)) {
                    hits += &format!("{word} {n}\n");
                }
            }
            std::fs::write(dir.join(format!("{rank:02}.hits")), hits)?;
            let map: String = b.boundaries().map(|(w, eip)| format!("{w} {eip:08x}\n")).collect();
            std::fs::write(dir.join(format!("{rank:02}.map")), map)?;
            index += &format!(
                "{rank:02} {samples} {:.1}% {first:08x} {phys:08x} {} {} {} {} {}\n",
                *samples as f64 * 100.0 / total.max(1) as f64,
                (key >> 32) & 1,
                b.insns,
                host.len(),
                entries(b),
                1 + b.tier2 as u8
            );
        }
        std::fs::write(dir.join("index.txt"), &index)?;
        Ok(index)
    }

    /// Each counted block's first EIP, entries, and exits as (target, taken).
    pub fn block_counts(&self) -> Vec<BlockCount> {
        let counter = |i: usize| {
            let at = layout::COUNTERS + 4 * i;
            u32::from_le_bytes(self.mem.as_slice()[at..at + 4].try_into().unwrap()) as u64
        };
        self.blocks
            .values()
            .filter_map(|b| {
                let (i, exits) = b.counters()?;
                let eip = b.boundaries().next()?.1;
                Some((eip, counter(*i), exits.iter().enumerate().map(|(k, &t)| (t, counter(i + 1 + k))).collect()))
            })
            .collect()
    }

    /// The x87, MMX and SSE state held in registers at the boundary before `pc`.
    fn snap_at(&self, pc: u64) -> Option<translate::X87Snap> {
        let (key, b) = self.block_at(pc)?;
        let word = ((pc - b.va) / 4) as u32;
        let (start, _) = b.boundaries().rev().find(|(w, _)| *w <= word)?;
        let mut snap = b.x87().iter().rev().find(|(w, _)| *w == start)?.1;
        if snap.note.1 != 0 {
            snap.note.0 = self.where_run(key, snap.note.0);
        }
        Some(snap)
    }

    /// Writes back the x87 state held in registers at the boundary before `pc`
    /// when the host abandons a block; `xregs` are x2..x4 (TOP, TAGS, SW).
    fn x87_deopt(&mut self, pc: u64, xregs: [u64; 3]) -> hvf::Result<()> {
        let Some(snap) = self.snap_at(pc) else { return Ok(()) };
        for n in 0..8 {
            if snap.xmm & 1 << n != 0 {
                let v = self.vcpu.simd_reg(n as u32)?;
                self.state().xmm[n] = v;
            }
            if snap.mm & 1 << n != 0 {
                self.state().mm[n] = self.vcpu.simd_reg(8 + n as u32)? as u64;
            }
        }
        let top = xregs[0] as usize & 7;
        for r in 0..8 {
            if snap.dirty & 1 << r != 0 {
                let v = f64::from_bits(self.vcpu.simd_reg(8 + r as u32)? as u64);
                let f = x86::fpu::F80::from_f64(v);
                let p = (top + r) & 7;
                let s = self.state();
                s.mm[p] = f.mant;
                s.fse[p] = f.se;
                s.fp80_stale &= !(1 << p);
            }
        }
        if snap.meta {
            let (mut tags, mut sw) = (xregs[1] as u32, xregs[2] as u32);
            if let Some(stack) = snap.stack {
                (sw, tags) = stack.apply(top as u32, sw, tags);
            }
            let s = self.state();
            s.ftags = ((((tags & 0xff) * 0x101) << top) >> 8) & 0xff;
            s.fsw = sw;
            if snap.note.1 != 0 {
                s.fip = snap.note.0 as u64;
                s.fnote = snap.note.1;
            }
        }
        Ok(())
    }

    /// `x87_deopt` for a FAULT exit, where the runtime saved x0..x17 in `scratch`.
    fn deopt_at_fault(&mut self, elr: u64) {
        let s = self.state();
        let xregs = [s.scratch[2], s.scratch[3], s.scratch[4]];
        self.x87_deopt(elr, xregs).expect("reading the vCPU's SIMD registers");
    }

    /// Logs where the vCPU is when kicks keep ending runs that never reach
    /// a dispatch, which would otherwise hang the emulator silently.
    fn report_stuck(&mut self) -> hvf::Result<()> {
        let pc = self.vcpu.reg(reg::PC)?;
        let regs: Vec<String> = (0..31).map(|i| self.vcpu.reg(reg::X0 + i).map(|v| format!("x{i}={v:x}"))).collect::<hvf::Result<_>>()?;
        let (elr, esr, far) = (self.vcpu.sys_reg(sysreg::ELR_EL1)?, self.vcpu.sys_reg(sysreg::ESR_EL1)?, self.vcpu.sys_reg(sysreg::FAR_EL1)?);
        let (eip, reason) = (self.state().eip, self.state().reason);
        eprintln!(
            "jit: 4000 kicked runs in a row never reached a dispatch: pc {pc:#x} (x86 {:x?}) elr {elr:#x} esr {esr:#x} far {far:#x}, last exit eip {eip:#x} reason {reason}\n{}",
            self.eip_at(pc),
            regs.join(" ")
        );
        Ok(())
    }

    /// Counts a kick's sample against the tier-1 block the vCPU was in, and
    /// queues the block for tier 2 once it is clearly hot.
    fn tier2_sample(&mut self) -> hvf::Result<()> {
        const HOT: u32 = 8;
        let pc = self.vcpu.reg(reg::PC)?;
        let Some((key, b)) = self.block_at(pc) else { return Ok(()) };
        if self.tier2_tried.contains(&key) || b.tier2 || b.source.is_none() {
            return Ok(());
        }
        let n = self.tier2_samples.entry(key).or_default();
        *n += 1;
        if *n == HOT {
            self.tier2_queue.push(key);
        }
        Ok(())
    }

    /// Compiles the queued hot blocks with tier 2, at a dispatch so no
    /// translated code is running.
    fn tier_up<B: Bus>(&mut self, cpu: &mut Cpu, bus: &mut B) {
        for key in std::mem::take(&mut self.tier2_queue) {
            self.tier2_tried.insert(key);
            self.tier2_samples.remove(&key);
            let Some((x87, eip)) = self.blocks.get(&key).map(|b| (b.x87_entry, b.eip)) else { continue };
            let (phys, user) = (key as u32, key >> 32 & 1 != 0);
            self.remove_block(key);
            self.translate_block_as(cpu, bus, eip, phys, user, Some(x87));
        }
    }

    fn sample_pc(&mut self) -> hvf::Result<()> {
        let pc = self.vcpu.reg(reg::PC)?;
        let code = self.space.va(layout::CODE_CACHE)..self.space.va(self.cache.end());
        let key = if code.contains(&pc) {
            if let Some((block, _)) = self.block_at(pc) {
                *self.block_samples.entry(block).or_default() += 1;
            }
            *self.host_samples.entry(pc).or_default() += 1;
            self.eip_at(pc).map_or(-1, |e| e as i64)
        } else {
            -((pc.wrapping_sub(self.space.runtime_va()) & !63) as i64) - 1
        };
        *self.pc_samples.entry(key).or_default() += 1;
        Ok(())
    }

    /// The ACPI PM timer's port and formula from `Board::pm_timer`, so
    /// translated kernel code reads it without an exit.
    pub fn set_pm_timer(&mut self, timer: Option<(u16, u64, u64)>) {
        self.pm_timer = timer;
    }

    /// Drops every translation and shadow mapping, for when guest memory
    /// and CPU state were replaced wholesale, as by restoring a snapshot.
    pub fn forget_guest(&mut self) {
        self.reset_code_cache();
        self.ahead_cache.clear();
        self.smc_counts.clear();
        self.self_check.clear();
        self.shadow_key = None;
        self.shadow_paged = false;
        self.state().ctl |= ctl::IC_IALLU;
    }

    /// Bytes of the code cache that hold translations, and its size.
    pub fn code_cache(&self) -> (usize, usize) {
        (self.cache.used(), self.cache.end() - layout::CODE_CACHE)
    }

    /// x86 instructions retired by translated code so far.
    pub fn instructions(&mut self) -> u64 {
        self.state().icount
    }

    pub fn kicker(&self) -> VcpuKicker {
        self.vcpu.kicker()
    }

    fn state(&mut self) -> &mut State {
        unsafe { &mut *(self.mem.as_ptr().add(layout::STATE) as *mut State) }
    }

    fn load_state(&mut self, cpu: &Cpu) {
        let ctx = ctx(cpu);
        let long = matches!(ctx, Ctx::Long { .. });
        if long != self.long {
            self.set_long(long);
        }
        let seg = match ctx {
            Ctx::Long { code64 } => return self.load_long(cpu, code64),
            Ctx::Seg(g) => Some(g),
            _ => None,
        };
        self.seg = seg;
        self.key_ctx = seg.map_or(0, |g| seg_key(&g));
        let (key_ctx, seg_gen) = (self.key_ctx, self.seg_gen);
        let limits: [(u64, u64, u64); 6] = std::array::from_fn(|i| seg_limits(cpu, i));
        // The verifier's interpreter reads the timer later than translated code would.
        let pm_timer = self.pm_timer.filter(|_| !self.verify);
        let vm_fill = self.vm_fill;
        let pf_in_vm = vm_fill
            && !self.verify
            && cpu.eflags & x86::cpu::flags::TF == 0
            && cpu.tr.present()
            && matches!(cpu.tr.attr & 0x1f, 9 | 11)
            && cpu.tr.limit >= 11
            && cpu.idtr.limit >= 8 * interp::vector::PF as u16 + 7
            && !interp::tracing_page_faults();
        let afp = self.afp;
        let ttbr0 = [0, 1].map(|r| self.ttbr0(r));
        let roots = [0, 1].map(|r| self.shadow[r].root_va(self.space));
        let va_base = self.space.va(layout::LEAF_LISTS);
        let s = self.state();
        let x87_fpcr = std::mem::take(&mut s.fpcr_x87) != 0;
        (s.x87_taint, s.fpsr_saved) = (0, 0);
        if x87_fpcr {
            self.fpcr = u64::MAX;
        }
        if afp {
            let fpcr = state::fpcr_for(cpu.mxcsr);
            if fpcr != self.fpcr {
                self.fpcr = fpcr;
                self.vcpu.set_reg(reg::FPCR, fpcr).expect("FPCR write");
                self.state().fpcr_mode = (fpcr & state::FPCR_MODE_MASK) as u32;
            }
        }
        let s = self.state();
        s.regs = cpu.regs32();
        s.eip = cpu.eip as u32;
        s.set_eflags(cpu.eflags);
        {
            use x86::cpu::flags::*;
            s.eflags_rest = cpu.eflags & !(ARITH | IF | DF);
        }
        s.if_flag = cpu.flag(x86::cpu::flags::IF) as u32;
        s.df = cpu.flag(x86::cpu::flags::DF) as u32;
        s.fs_base = cpu.segs[FS].base as u32;
        s.cs_sel = cpu.segs[CS].selector as u32;
        s.gs_base = cpu.segs[GS].base as u32;
        s.cs_base = seg.map_or(0, |g| g.cs_base);
        s.key_ctx = key_ctx;
        s.seg_base = [ES, CS, SS, DS].map(|i| cpu.segs[i].base as u32);
        s.seg_lo = limits.map(|l| l.0);
        s.seg_rlim = limits.map(|l| l.1);
        s.seg_wlim = limits.map(|l| l.2);
        s.seg_loaded = 0;
        let ldt = cpu.ldtr.present() && cpu.ldtr.attr & 0x1f == 2;
        (s.ldt_base, s.ldt_limit) = if ldt { (cpu.ldtr.base as u32, cpu.ldtr.limit) } else { (0, 0) };
        s.ekey_mode = seg.map_or(0, |g| epoch_key(&g, cpu.cpl() == 3) & !0xffff_ffff);
        (s.idt_base, s.idt_limit) = (cpu.idtr.base as u32, cpu.idtr.limit as u32);
        s.seg_gen = seg_gen;
        {
            use x86::cpu::{cr0, cr4};
            let mut f = 0;
            if vm_fill && cpu.cr0 & cr0::PG != 0 {
                f |= state::walk::ON;
            }
            if cpu.cr4 & cr4::PAE != 0 {
                f |= state::walk::PAE;
            }
            if cpu.no_execute {
                f |= state::walk::NX;
            }
            if cpu.cr4 & cr4::PSE != 0 {
                f |= state::walk::PSE;
            }
            if cpu.cr4 & cr4::PGE != 0 {
                f |= state::walk::PGE;
            }
            if cpu.cr0 & cr0::WP != 0 {
                f |= state::walk::WP;
            }
            s.walk_flags = f;
            s.walk_cr3 = cpu.cr3 as u32 & !0x1f;
        }
        s.enter_space();
        s.ng_list = [0, 1].map(|r| va_base + ((2 * s.space as usize + r) * layout::LEAF_LIST) as u64);
        load_fpu(s, cpu, afp);
        (s.fip, s.fdp) = (s.fip as u32 as u64, s.fdp as u32 as u64);
        let ts_em = x86::cpu::cr0::TS | x86::cpu::cr0::EM;
        let sse_ok = cpu.cr0 & ts_em == 0 && cpu.cr4 & x86::cpu::cr4::OSFXSR != 0;
        s.sse_ok = sse_ok as u32;
        s.xmm.copy_from_slice(&cpu.xmm[..8]);
        s.mxcsr = cpu.mxcsr;
        s.fpsr = 0;
        s.ds_sel = cpu.segs[DS].selector as u32;
        s.ss_sel = cpu.segs[SS].selector as u32;
        s.es_sel = cpu.segs[ES].selector as u32;
        s.fs_sel = cpu.segs[FS].selector as u32;
        s.gs_sel = cpu.segs[GS].selector as u32;
        s.gdt_base = cpu.gdtr.base as u32;
        s.gdt_limit = cpu.gdtr.limit as u32;
        s.sysenter_cs = cpu.sysenter_cs;
        s.sysenter_esp = cpu.sysenter_esp;
        s.sysenter_eip = cpu.sysenter_eip;
        s.cr0 = cpu.cr0;
        s.cr2 = cpu.cr2 as u32;
        s.cr3 = cpu.cr3 as u32;
        s.cr4 = cpu.cr4;
        s.ttbr0 = ttbr0;
        s.roots = roots;
        s.tsc_origin = cpu.tsc_origin;
        s.tsc_mul = cpu.tsc_mul;
        s.tsc_last = cpu.tsc;
        let (port, mul, add) = pm_timer.map_or((u32::MAX, 0, 0), |(p, m, a)| (p as u32, m, a));
        (s.pm_port, s.pm_mul, s.pm_add) = (port, mul, add);
        s.dr = cpu.dr.map(|v| v as u32);
        s.ldtr_nulled = 0;
        s.ldtr_sel = cpu.ldtr.selector as u32;
        s.tr_sel = cpu.tr.selector as u32;
        s.tss_base = cpu.tr.base as u32;
        s.pf_in_vm = pf_in_vm as u32;
        s.sse_fp_ok = (sse_ok && afp && cpu.mxcsr & 0x1f80 == 0x1f80) as u32;
        self.set_epoch_ctx(seg.map(|g| epoch_key(&g, cpu.cpl() == 3)));
    }

    /// Puts the dispatcher epochs of segmented context `ctx` (an `epoch_key`),
    /// or flat code's for None, in the state.
    fn set_epoch_ctx(&mut self, ctx: Option<u64>) {
        if self.epoch_ctx == ctx {
            return;
        }
        let flat = self.flat_epochs();
        self.epoch_ctx = ctx;
        self.set_flat_epochs(flat);
        if let Some(c) = ctx.filter(|&c| !in_window(c)) {
            let e = self.seg_epoch(c);
            let s = self.state();
            (s.vepoch, s.gepoch) = (e, e);
        }
    }

    fn flat_epochs(&mut self) -> (u32, u32) {
        let s = self.state();
        let live = (s.vepoch & !state::WINDOW_EPOCH, s.gepoch & !state::WINDOW_EPOCH);
        match self.epoch_ctx {
            Some(c) if !in_window(c) => self.flat_epochs,
            _ => live,
        }
    }

    /// Gives flat code and `state::WINDOW` these epochs, now or when they run again.
    fn set_flat_epochs(&mut self, (v, g): (u32, u32)) {
        let bit = match self.epoch_ctx {
            None => 0,
            Some(c) if in_window(c) => state::WINDOW_EPOCH,
            Some(_) => return self.flat_epochs = (v, g),
        };
        let s = self.state();
        (s.vepoch, s.gepoch) = (v | bit, g | bit);
    }

    /// The epoch of segmented context `c`, whose index also goes into
    /// `layout::CTX_TABLE` for far transfers in the VM.
    fn seg_epoch(&mut self, c: u64) -> u32 {
        let i = match self.seg_index.get(&c) {
            Some(&i) => i,
            None => {
                if self.seg_index.len() as u32 == SEG_STRIDE {
                    self.seg_index.clear();
                    self.mem.as_mut_slice()[layout::CTX_TABLE..layout::CTX_TABLE + layout::CTX_ENTRIES * 16].fill(0xff);
                    self.new_seg_generation();
                }
                let i = self.seg_index.len() as u32;
                self.seg_index.insert(c, i);
                i
            }
        };
        let at = layout::CTX_TABLE + ctx_slot(c as u32) * 16;
        let m = self.mem.as_mut_slice();
        m[at..at + 8].copy_from_slice(&c.to_le_bytes());
        m[at + 8..at + 12].copy_from_slice(&i.to_le_bytes());
        self.seg_gen + i
    }

    /// Puts the context the interpreter just entered in `layout::CTX_TABLE`, so
    /// translated far transfers to it stay in the VM even when it never ran
    /// translated code: the interpreter may leave it again before returning to the VM.
    fn register_ctx(&mut self, cpu: &Cpu) {
        let Ctx::Seg(g) = ctx(cpu) else { return };
        let c = epoch_key(&g, cpu.cpl() == 3);
        if !self.seg_index.contains_key(&c) && self.seg_index.len() as u32 + 1 >= SEG_STRIDE {
            return;
        }
        self.seg_epoch(c);
    }

    /// Clears the dispatcher cache and the return predictions, so epochs can start over.
    fn recycle_epochs(&mut self) {
        let m = self.mem.as_mut_slice();
        m[layout::VLOOKUP..layout::VLOOKUP + layout::VLOOKUP_ENTRIES * 16].fill(0xff);
        m[layout::RSTACK..layout::RSTACK + layout::RSTACK_BYTES].fill(0xff);
        self.seg_gen = SEG_EPOCH0;
        self.state().seg_gen = SEG_EPOCH0;
    }

    /// Moves every segmented context to epochs no cache entry carries yet.
    fn new_seg_generation(&mut self) {
        self.seg_gen += SEG_STRIDE;
        if self.seg_gen + SEG_STRIDE > 1 << 30 {
            self.recycle_epochs();
        }
        self.state().seg_gen = self.seg_gen;
    }

    /// Gives every segmented context a new epoch after a bump, since their
    /// code may sit on any page.
    fn forget_seg_epochs(&mut self) {
        self.new_seg_generation();
        if let Some(c) = self.epoch_ctx.filter(|&c| !in_window(c)) {
            let e = self.seg_epoch(c);
            let s = self.state();
            (s.vepoch, s.gepoch) = (e, e);
        }
    }

    /// The linear address of `eip` in the context the state was loaded for.
    fn lin(&self, eip: u64) -> u64 {
        if self.long {
            return eip;
        }
        (eip as u32).wrapping_add(self.seg.map_or(0, |g| g.cs_base)).into()
    }

    /// RIP or EIP in the state.
    fn eip(&mut self) -> u64 {
        let long = self.long;
        let s = self.state();
        if long { s.long.rip } else { s.eip.into() }
    }

    fn set_eip(&mut self, eip: u64) {
        let s = self.state();
        (s.eip, s.long.rip) = (eip as u32, eip);
    }

    /// The key of the block at `eip`, in the context the state was loaded for.
    fn key(&mut self, phys: u32, eip: u64, user: bool) -> u64 {
        if self.long {
            return self.long_key(phys, eip, user);
        }
        self.block_key(phys, eip as u32, user, self.key_ctx)
    }

    /// The key of a block outside long mode, with the bits `ctx` of its context.
    fn block_key(&self, phys: u32, eip: u32, user: bool, ctx: u64) -> u64 {
        let key = block_key(phys, eip, user) | ctx;
        if self.moves(key) { key & 0x1_ffff_ffff } else { key }
    }

    /// Whether the block for `key` runs at any linear address.
    fn moves(&self, key: u64) -> bool {
        !self.long && runtime::moves(self.space) && key >> 63 == 0 && key >> 32 & 1 != 0
    }

    fn key_eip(&self, key: u64) -> u64 {
        if self.long { self.long_key_rip(key) } else { key_eip(key).into() }
    }

    fn store_state(&mut self, cpu: &mut Cpu) {
        if self.long {
            return self.store_long(cpu);
        }
        let s = self.state();
        cpu.set_regs32(s.regs);
        cpu.eip = s.eip as u64;
        cpu.cr0 = s.cr0;
        let (if_flag, df) = (s.if_flag != 0, s.df != 0);
        {
            use x86::cpu::flags::{ARITH, DF, IF};
            cpu.eflags = s.merge_eflags(cpu.eflags) & (ARITH | IF | DF) | s.eflags_rest;
        }
        cpu.set_flag(x86::cpu::flags::IF, if_flag);
        cpu.set_flag(x86::cpu::flags::DF, df);
        cpu.xmm[..8].copy_from_slice(&s.xmm);
        cpu.dr = s.dr.map(u64::from);
        cpu.tsc = s.tsc_last;
        cpu.mxcsr = s.mxcsr | state::mxcsr_flags(s.fpsr);
        s.fpsr = 0;
        store_fpu(s, cpu);
    }

    /// Takes in the INVLPGs and MOV CR3s that translated code did.
    fn sync_mappings(&mut self, cpu: &mut Cpu) {
        let long = self.long;
        let invlpgs = std::mem::take(&mut self.state().invlpgs);
        let switches = std::mem::take(&mut self.state().cr3_switched);
        // Flat code dropped mappings in the VM and moved its own epochs on;
        // segmented contexts' epochs must move too.
        if !long && (invlpgs != 0 || switches != 0) {
            self.new_seg_generation();
        }
        if invlpgs != 0 {
            // The VM already dropped the pages from the shadow trees.
            cpu.tlb.flush();
            cpu.tlb.take_ops();
            self.shadow_key = Some(cpu.tlb.generation);
        }
        if switches != 0 {
            // The VM already cleared the non-global shadow leaves.
            let s = self.state();
            cpu.cr3 = if long { s.long.cr[3] } else { s.cr3 as u64 };
            cpu.tlb.flush_nonglobal();
            cpu.tlb.take_ops();
            self.shadow_key = Some(cpu.tlb.generation);
            self.stats.vm_cr3_switches += switches as u64;
        }
    }

    /// Takes in what SYSENTER, SYSEXIT, IRET and segment loads did in the VM:
    /// they switch CPL, segments and the shadow tree without an exit.
    fn sync_mode(&mut self, cpu: &mut Cpu) {
        self.sync_mappings(cpu);
        let long = self.long;
        let s = self.state();
        let (delivered, cr2) = (s.pf_delivered, if long { s.long.cr[2] } else { s.cr2 as u64 });
        if std::mem::replace(&mut self.stats.vm_page_faults, delivered) != delivered {
            cpu.cr2 = cr2;
        }
        if self.long {
            self.root = self.state().user as usize;
            return self.sync_long(cpu);
        }
        use x86::cpu::{Segment, attr};
        let s = self.state();
        let (user, cs, ss, key_ctx, loaded) = (s.user, s.cs_sel, s.ss_sel, s.key_ctx, s.seg_loaded);
        if std::mem::take(&mut s.ldtr_nulled) != 0 {
            cpu.ldtr = Segment { selector: s.ldtr_sel as u16, ..Default::default() };
        }
        self.root = user as usize;
        if key_ctx != self.key_ctx && (key_ctx == 0 || key_ctx == state::WINDOW) {
            let window = translate::Seg { kind: translate::SegKind::Pm, code16: false, stack16: false, cs_base: 0 };
            self.key_ctx = key_ctx;
            self.seg = (key_ctx != 0).then_some(window);
        }
        // A change of CPL in the VM moves between these two; flat code and the window share their epochs.
        if self.seg.is_none() || key_ctx == state::WINDOW {
            self.epoch_ctx = self.seg.map(|g| epoch_key(&g, user != 0));
            let flat = attr::P | attr::S | attr::RW | attr::ACCESSED | attr::DB | attr::G | if user != 0 { 3 << 5 } else { 0 };
            // A kick may have come between the stores that switch CPL, with CS new and `user` old.
            let switched = (user != 0) != (cpu.cpl() == 3);
            if switched || cs != cpu.segs[CS].selector as u32 {
                cpu.segs[CS] = Segment { selector: cs as u16, attr: flat | attr::CODE, base: 0, limit: 0xffff_ffff };
                if switched || loaded & 1 << SS == 0 {
                    cpu.segs[SS] = Segment { selector: ss as u16, attr: flat, base: 0, limit: 0xffff_ffff };
                }
            }
        }
        let kind = self.seg.map_or(translate::SegKind::Pm, |g| g.kind);
        self.sync_segs(cpu, kind);
    }

    /// Takes in the segment registers translated code loaded in the VM, and the
    /// context a far transfer there switched to.
    fn sync_segs(&mut self, cpu: &mut Cpu, kind: translate::SegKind) {
        use x86::cpu::{Segment, attr};
        let loaded = std::mem::take(&mut self.state().seg_loaded);
        if loaded == 0 {
            return;
        }
        let (sels, descs) = {
            let s = self.state();
            ([s.es_sel, s.cs_sel, s.ss_sel, s.ds_sel, s.fs_sel, s.gs_sel], s.seg_desc)
        };
        for seg in (0..6).filter(|&i| loaded & 1 << i != 0) {
            let sel = sels[seg] as u16;
            let s = &mut cpu.segs[seg];
            match kind {
                translate::SegKind::Pm => {
                    let d = descs[seg];
                    *s = if d == 0 {
                        Segment { selector: sel, ..Default::default() }
                    } else {
                        segment(sel, d)
                    };
                }
                translate::SegKind::V86 => {
                    *s = Segment::real(sel);
                    s.attr |= 3 << 5 | if seg == CS { attr::CODE } else { 0 };
                }
                translate::SegKind::Real => {
                    s.selector = sel;
                    s.base = (sel as u64) << 4;
                }
            }
        }
        if loaded & 1 << CS != 0
            && let Ctx::Seg(n) = ctx(cpu)
        {
            self.seg = Some(n);
            self.key_ctx = seg_key(&n);
            self.epoch_ctx = Some(epoch_key(&n, cpu.cpl() == 3));
        }
    }

    /// Points TTBR0 at the shadow tree for the current CPL, each with its own ASID.
    fn set_root(&mut self, cpu: &Cpu) {
        let r = (cpu.cpl() == 3) as usize;
        if self.long {
            return self.set_long_root(r);
        }
        if r != self.root {
            self.root = r;
            let ttbr = self.ttbr0(r);
            self.vcpu.set_sys_reg(sysreg::TTBR0_EL1, ttbr).expect("TTBR0 write");
            let root = self.shadow[r].root_va(self.space);
            self.state().shadow_root = root;
        }
        self.state().user = r as u32;
    }

    /// Invalidates every dispatcher cache entry.
    fn bump_vcache(&mut self) {
        self.bump_epochs(true);
    }

    /// Invalidates the dispatcher cache entries for code on non-global pages.
    fn bump_vcache_nonglobal(&mut self) {
        self.bump_epochs(false);
    }

    fn bump_epochs(&mut self, global: bool) {
        self.stats.vcache_bumps += 1;
        let (mut v, mut g) = if self.long { (self.state().vepoch, self.state().gepoch) } else { self.flat_epochs() };
        if global {
            g = g.wrapping_add(1);
        }
        if self.long {
            v = v.wrapping_add(1);
            if Self::long_epochs_spent(v.max(g)) {
                self.recycle_epochs();
                (v, g) = (1, 1);
            }
            let s = self.state();
            (s.vepoch, s.gepoch) = (v, g);
            return self.set_tags();
        }
        let s = self.state();
        if global {
            s.space_epoch = [state::NO_EPOCH; layout::SPACES];
        }
        s.epoch_next += 1;
        v = s.epoch_next;
        if v.max(g) >= state::WINDOW_EPOCH / 2 {
            self.recycle_epochs();
            let s = self.state();
            (s.epoch_next, s.space_epoch) = (0, [state::NO_EPOCH; layout::SPACES]);
            (v, g) = (0, 0);
        }
        self.set_flat_epochs((v, g));
        self.forget_seg_epochs();
    }

    /// Where the list of non-global leaves of tree `r` is, and the size of an entry.
    fn leaf_list(&mut self, r: usize) -> (usize, usize) {
        if self.long {
            return (layout::NONGLOBAL + r * layout::NONGLOBAL_ENTRIES * 4, 4);
        }
        (layout::LEAF_LISTS + (2 * self.state().space as usize + r) * layout::LEAF_LIST, state::leaf::BYTES)
    }

    /// Records a shadow leaf of a non-global x86 page.
    fn track_nonglobal(&mut self, r: usize, lin: u64, leaf: usize) {
        let n = self.state().ng_count[r] as usize;
        if n >= layout::NONGLOBAL_ENTRIES {
            self.state().ng_count[r] = layout::NONGLOBAL_ENTRIES as u32 + 1;
            return;
        }
        let (list, size) = self.leaf_list(r);
        let entry = &mut self.mem.as_mut_slice()[list + n * size..][..size];
        entry[..4].copy_from_slice(&(leaf as u32).to_le_bytes());
        if let Some(page) = entry.get_mut(state::leaf::PAGE as usize..state::leaf::PTE_AT as usize) {
            page.copy_from_slice(&(lin as u32 & !0xfff).to_le_bytes());
        }
        self.state().ng_count[r] = n as u32 + 1;
    }

    fn nonglobal_leaves(&mut self, r: usize) -> Vec<usize> {
        let n = (self.state().ng_count[r] as usize).min(layout::NONGLOBAL_ENTRIES);
        let (list, size) = self.leaf_list(r);
        let entries = self.mem.as_slice()[list..list + n * size].chunks_exact(size);
        entries.map(|e| u32::from_le_bytes(e[..4].try_into().unwrap()) as usize).collect()
    }

    fn disarm_apic(&mut self) {
        self.apic = None;
        self.state().apic_va = 0;
    }

    fn flush_shadow(&mut self) {
        self.disarm_apic();
        self.bump_vcache();
        for t in &mut self.shadow {
            t.flush(self.mem.as_mut_slice());
        }
        for r in 0..2 {
            self.writable[r].clear();
            self.aperture_leaves[r].clear();
        }
        self.state().forget_spaces();
        self.state().ctl |= ctl::TLBI_ALL;
        self.stats.flushes += 1;
    }

    /// Follows the interpreter's TLB: CR3/CR0/CR4 writes and INVLPG flush it.
    fn check_shadow<B: Bus>(&mut self, cpu: &mut Cpu, bus: &mut B) {
        let t = self.timing.then(std::time::Instant::now);
        self.follow_tlb(cpu, bus);
        if let Some(t) = t {
            self.stats.shadow_ns += t.elapsed().as_nanos() as u64;
        }
    }

    fn follow_tlb<B: Bus>(&mut self, cpu: &mut Cpu, bus: &mut B) {
        self.check_aperture(bus);
        let s = self.state();
        if s.epoch_next.max(s.gepoch & !state::WINDOW_EPOCH) >= state::WINDOW_EPOCH / 2 && !self.long && self.seg.is_none() {
            self.bump_vcache();
        }
        let key = cpu.tlb.generation;
        let ops = cpu.tlb.take_ops();
        let paged = cpu.cr0 & x86::cpu::cr0::PG != 0;
        let was_paged = std::mem::replace(&mut self.shadow_paged, paged);
        match self.shadow_key {
            Some(k) if k == key => {}
            Some(_) if !paged && !was_paged => self.shadow_key = Some(key),
            Some(k) if key - k == ops.count && !ops.all => {
                self.shadow_key = Some(key);
                if ops.nonglobal && !self.flush_nonglobal_shadow() {
                    return;
                }
                if !ops.pages.is_empty() {
                    self.bump_vcache();
                }
                for &page in &ops.pages {
                    let lin = if self.long { page } else { page as u32 as u64 };
                    let pages = x86::cpu::invlpg_pages(lin);
                    if (self.state().apic_va & !1).wrapping_sub(lin) < pages << 12 {
                        self.disarm_apic();
                    }
                    for i in 0..pages {
                        for t in &mut self.shadow {
                            t.unmap(self.mem.as_mut_slice(), lin + (i << 12));
                        }
                    }
                    if pages > 1 {
                        self.state().ctl |= ctl::TLBI_ALL;
                    }
                    self.tlbi_page(lin);
                }
                if ops.count > 1 {
                    self.stats.flush_multi_avoided += 1;
                }
            }
            Some(_) if paged && was_paged => {
                self.shadow_key = Some(key);
                self.flush_leaves();
            }
            Some(k) => {
                if k + 1 == key {
                    self.stats.flush_single_all += 1;
                } else {
                    self.stats.flush_multi += 1;
                }
                self.shadow_key = Some(key);
                self.stats.flush_tlb_gen += 1;
                self.flush_shadow();
            }
            None => {
                self.shadow_key = Some(key);
                self.flush_shadow();
            }
        }
    }

    /// A full flush that drops every leaf but keeps the tables, so the
    /// in-VM fill can map pages again. Leaves must go even when their x86
    /// entry is unchanged: an OS may point an entry at another page without
    /// INVLPG once a flush emptied the TLB and nothing touched the page since
    /// (Windows 98's pager does).
    fn flush_leaves(&mut self) {
        self.disarm_apic();
        self.bump_vcache();
        for r in 0..2 {
            self.aperture_leaves[r].clear();
            self.writable[r].clear();
            let mut dead = Vec::new();
            self.shadow[r].for_each_leaf(self.mem.as_slice(), |_, _, off| dead.push(off));
            self.stats.leaves_dropped += dead.len() as u64;
            for off in dead {
                self.shadow[r].clear_leaf(self.mem.as_mut_slice(), off);
            }
        }
        self.state().forget_spaces();
        self.state().ctl |= ctl::TLBI_ALL;
        self.stats.leaf_flushes += 1;
    }

    /// Clears the non-global shadow leaves, or flushes everything when the
    /// leaf list overflowed; false after the full flush.
    fn flush_nonglobal_shadow(&mut self) -> bool {
        if self.apic.is_some_and(|(_, global)| !global) {
            self.disarm_apic();
        }
        if self.state().ng_count.iter().any(|&n| n as usize > layout::NONGLOBAL_ENTRIES) {
            self.flush_shadow();
            return false;
        }
        self.bump_vcache_nonglobal();
        for r in 0..2 {
            for off in self.nonglobal_leaves(r) {
                self.shadow[r].clear_leaf(self.mem.as_mut_slice(), off);
            }
            self.state().ng_count[r] = 0;
        }
        self.state().ctl |= ctl::TLBI_ALL;
        self.stats.nonglobal_flushes += 1;
        true
    }

    /// Drops the shadow entries of addresses above RAM once the chipset's
    /// aperture translations may have changed, so they fill again.
    fn check_aperture<B: Bus>(&mut self, bus: &mut B) {
        let epoch = bus.aperture_epoch();
        if epoch == self.aperture_epoch {
            return;
        }
        self.aperture_epoch = epoch;
        if self.aperture_leaves.iter().all(HashSet::is_empty) {
            return;
        }
        for r in 0..2 {
            for off in std::mem::take(&mut self.aperture_leaves[r]) {
                self.shadow[r].clear_leaf(self.mem.as_mut_slice(), off);
            }
        }
        self.bump_vcache();
        self.state().ctl |= ctl::TLBI_ALL;
        self.stats.aperture_flushes += 1;
    }

    fn tlbi_page(&mut self, lin: u64) {
        let page = lin << 8 >> 20;
        let s = self.state();
        if s.ctl & ctl::TLBI_PAGE != 0 && s.tlbi_page != page {
            s.ctl |= ctl::TLBI_ALL;
        }
        s.tlbi_page = page;
        s.ctl |= ctl::TLBI_PAGE;
    }

    fn map_shadow(&mut self, lin: u64, phys: u32, writable: bool, global: bool) -> usize {
        let r = self.root;
        // The TLB may hold the entry this replaces, possibly writable to a page
        // that is about to become code.
        if let Some(old) = self.shadow[r].phys(self.mem.as_slice(), lin) {
            self.tlbi_page(lin);
            if old != phys & !0xfff {
                self.bump_vcache();
            }
        }
        let leaf = match self.shadow[r].map(self.mem.as_mut_slice(), lin, phys, writable, global) {
            Some(off) => off,
            None => {
                self.stats.flush_pool += 1;
                self.flush_shadow();
                self.shadow[r].map(self.mem.as_mut_slice(), lin, phys, writable, global).expect("shadow pool smaller than one mapping")
            }
        };
        if !global {
            self.track_nonglobal(r, lin, leaf);
        }
        if writable && !(self.listed(r) && !global) {
            self.note_writable(r, phys & !0xfff, lin & !0xfff);
        }
        self.stats.shadow_fills += 1;
        leaf
    }

    /// Points the `b` at `site` to `target_va`, or back to the slow path right
    /// after it, which also takes over when the target is out of reach.
    fn patch_chain(&mut self, site: usize, target_va: Option<u64>) {
        let word = match target_va {
            Some(va) if va.abs_diff(self.space.va(site)) < BRANCH_REACH as u64 => {
                let delta = (va as i64 - self.space.va(site) as i64) / 4;
                0x1400_0000 | (delta as u32 & 0x03ff_ffff)
            }
            _ => 0x1400_0001,
        };
        self.mem.write_words(site, &[word]);
        self.code_changed(site, 4);
    }

    /// Has the runtime drop `len` bytes of code at offset `at` from the
    /// instruction cache. Flushing all of it makes the guest fetch its code again.
    fn code_changed(&mut self, at: usize, len: usize) {
        let (first, last) = (at / state::IC_LINE, (at + len - 1) / state::IC_LINE);
        let base = self.space.va(0);
        let s = self.state();
        if s.ctl & ctl::IC_IALLU != 0 {
            return;
        }
        for line in first..=last {
            let (n, va) = (s.ic_count as usize, base + (line * state::IC_LINE) as u64);
            if n > 0 && s.ic_lines[n - 1] == va {
                continue;
            }
            if n == state::IC_LINES_MAX {
                s.ctl = s.ctl & !ctl::IC_LINES | ctl::IC_IALLU;
                s.ic_count = 0;
                return;
            }
            s.ic_lines[n] = va;
            s.ic_count += 1;
            s.ctl |= ctl::IC_LINES;
        }
    }

    /// Drops the blocks of memory below 1 MiB that can be RAM or ROM.
    fn drop_legacy_code(&mut self) {
        self.shared.drop_legacy_code(self.cpu);
        self.drop_own_legacy_code();
    }

    fn drop_own_legacy_code(&mut self) {
        for page in LEGACY_HOLE.step_by(0x1000) {
            self.drop_code_page(page);
        }
        self.ahead_cache.clear();
    }

    fn invalidate_code_page(&mut self, page: u32) {
        if !self.drop_code_page(page) {
            return;
        }
        self.stats.smc_invalidations += 1;
        let n = self.smc_counts.entry(page).or_default();
        *n += 1;
        if *n >= SELF_CHECK_AFTER && !LEGACY_HOLE.contains(&page) {
            self.self_check.insert(page);
        }
    }

    /// Removes the blocks of a physical page, keeping them for `revive`.
    /// False when the page had none.
    fn drop_code_page(&mut self, page: u32) -> bool {
        let Some(keys) = self.code_pages.remove(&page) else { return false };
        if self.shared.release(self.cpu, page) {
            self.set_code_bit(page, false);
        }
        let mut dead: HashMap<(u32, bool), DeadBlocks> = HashMap::default();
        let mut moved = false;
        for key in keys {
            let info = self.unlink_block(key);
            let start = info.as_ref().map_or_else(|| self.key_eip(key) as u32, |b| b.eip);
            let slot = (start & !0xfff, key >> 32 & 1 != 0);
            if let Some(pages) = self.code_by_lin.get_mut(&slot) {
                pages.retain(|&p| p != page);
            }
            let Some(b) = info else { continue };
            moved |= self.moves(key);
            if b.source.is_some() {
                dead.entry(slot).or_default().push((start, b));
            }
        }
        if moved {
            self.bump_vcache();
        }
        for (slot, blocks) in dead {
            if self.dead_order.len() == DEAD_PAGES
                && let Some(old) = self.dead_order.pop_front()
                && let Some(list) = self.dead.get_mut(&old)
            {
                list.remove(0);
                if list.is_empty() {
                    self.dead.remove(&old);
                }
            }
            self.dead.entry(slot).or_default().push(DeadPage { page, blocks });
            self.dead_order.push_back(slot);
        }
        true
    }

    /// Forgets the block for `key`: unlinks chains into it and clears its lookup slot.
    fn remove_block(&mut self, key: u64) {
        if self.unlink_block(key).is_some() && self.moves(key) {
            self.bump_vcache();
        }
    }

    /// `remove_block` that leaves a block that `moves` in the dispatcher's EIP
    /// cache, which may have it at several addresses.
    fn unlink_block(&mut self, key: u64) -> Option<Box<BlockInfo>> {
        self.retry.remove(&key);
        for site in self.chain_in.remove(&key).unwrap_or_default() {
            if self.cache.holds(site) {
                self.patch_chain(site.at(), None);
                self.chain_wanted.entry(key).or_default().push(site);
            }
        }
        let info = self.blocks.remove(&key);
        if let Some(b) = &info {
            if !self.moves(key) {
                self.forget_dispatch(self.key_eip(key) as u32, b.va);
            }
            if self.cache.holds(b.site) {
                for (word, _) in b.returns() {
                    self.patch_chain(b.site.at() + word as usize * 4, None);
                }
            }
        }
        self.clear_lookup(key);
        info
    }

    /// Drops the dispatcher's EIP cache entry for the block at `va`. Predicted
    /// returns into its code stay valid: they land on a chained jump.
    fn forget_dispatch(&mut self, eip: u32, va: u64) {
        let m = self.mem.as_mut_slice();
        let slot = layout::VLOOKUP + (((eip ^ eip >> 16) as usize) & (layout::VLOOKUP_ENTRIES - 1)) * 16;
        if u64::from_le_bytes(m[slot + 8..slot + 16].try_into().unwrap()) == va {
            m[slot..slot + 8].fill(0xff);
        }
    }

    fn clear_lookup(&mut self, key: u64) {
        if self.long {
            return self.clear_long(key);
        }
        let b = bucket(key);
        for off in [b, b + 16] {
            let slot = &mut self.mem.as_mut_slice()[off..off + 16];
            if u64::from_le_bytes(slot[..8].try_into().unwrap()) == key {
                slot.fill(0xff);
            }
        }
    }

    fn reset_code_cache(&mut self) {
        self.stats.cache_resets += 1;
        self.bump_vcache();
        self.retry.clear();
        self.moves.clear();
        // Firmware that goes in and out of long mode comes here thousands of times with a few blocks.
        let few = self.blocks.len() < 1024;
        if few {
            for key in self.blocks.keys().copied().collect::<Vec<_>>() {
                self.clear_lookup(key);
            }
        } else {
            self.mem.as_mut_slice()[layout::LOOKUP..layout::LOOKUP + layout::LOOKUP_ENTRIES * 16].fill(0xff);
        }
        let old = (
            std::mem::take(&mut self.chain_wanted),
            std::mem::take(&mut self.chain_in),
            std::mem::take(&mut self.blocks),
            std::mem::take(&mut self.code_pages),
            std::mem::take(&mut self.dead),
            std::mem::take(&mut self.dead_order),
            std::mem::take(&mut self.code_by_lin),
        );
        if !few {
            // Freeing what describes a full cache takes about 50 ms.
            std::thread::spawn(move || drop(old));
        }
        self.forget_pages();
        self.shared.release_all(self.cpu);
        let counters = 4 * std::mem::take(&mut self.counters_next);
        self.tier2_samples.clear();
        self.tier2_queue.clear();
        self.tier2_tried.clear();
        self.mem.as_mut_slice()[layout::COUNTERS..layout::COUNTERS + counters].fill(0);
        self.mem.as_mut_slice()[layout::CODE_BITMAP..layout::CODE_BITMAP_END].fill(0);
        self.cache.reset();
        self.open_chunk();
        self.mem.as_mut_slice()[layout::FAULT_SITES..layout::FAULT_SITES_END].fill(0xff);
        self.flush_shadow();
    }

    /// Moves on to the next chunk unless `bytes` of code fit. True when it did.
    fn make_room(&mut self, bytes: usize) -> bool {
        if self.cache.fits(bytes) {
            return false;
        }
        let old = self.cache.advance();
        self.open_chunk();
        if self.cache.at_start() {
            self.forget_old_sites();
        }
        if !old.is_empty() {
            self.evict(old);
        }
        true
    }

    /// Drops the blocks that were put at these offsets. No translated code may
    /// be running, since it returns there.
    fn evict(&mut self, old: Vec<(u32, u64)>) {
        self.stats.cache_evictions += 1;
        let mut pages = HashSet::default();
        self.forget_fault_sites(self.cache.current());
        for (at, key) in old {
            let live = self.blocks.get(&key).map(|b| b.site.at() == at as usize);
            if live != Some(false) {
                self.tier2_tried.remove(&key);
                self.tier2_samples.remove(&key);
            }
            if live == Some(true) {
                self.unlink_block(key);
                pages.insert(key as u32 & !0xfff);
                self.stats.evicted_blocks += 1;
            }
        }
        for page in pages {
            let Some(keys) = self.code_pages.get_mut(&page) else { continue };
            if keys.iter().any(|k| self.blocks.contains_key(k)) {
                keys.retain(|k| self.blocks.contains_key(k));
            } else {
                self.drop_code_page(page);
            }
        }
        // Predicted returns and the dispatcher's cache still name the code.
        self.bump_vcache();
    }

    /// Forgets the page faults of the code in `gone`, whose place other code takes.
    fn forget_fault_sites(&mut self, gone: std::ops::Range<usize>) {
        let sites = &mut self.mem.as_mut_slice()[layout::FAULT_SITES..layout::FAULT_SITES_END];
        for site in sites.as_chunks_mut::<{ state::site::BYTES }>().0 {
            let word = u32::from_le_bytes(site[state::site::WORD as usize..][..4].try_into().unwrap());
            if gone.contains(&(word as usize * 4)) {
                site.fill(0xff);
            }
        }
    }

    /// Drops the records of code whose chunk has been emptied since.
    fn forget_old_sites(&mut self) {
        let cache = &self.cache;
        for sites in [&mut self.chain_wanted, &mut self.chain_in] {
            sites.retain(|_, list| {
                list.retain(|s| cache.holds(s));
                !list.is_empty()
            });
        }
        for page in self.dead.values_mut().flatten() {
            page.blocks.retain(|(_, b)| cache.holds(b.site));
        }
    }

    /// Where blocks in the current chunk branch to: the runtime, or if that is
    /// too far, jumps to it at the start of the chunk.
    fn near_entries(&self) -> Entries {
        if self.runtime_in_reach() { self.entries } else { self.entries.moved_to(self.cache.current().start) }
    }

    fn runtime_in_reach(&self) -> bool {
        self.cache.current().end + MAX_BLOCK_BYTES <= BRANCH_REACH
    }

    fn open_chunk(&mut self) {
        let chunk = self.cache.current();
        if !self.runtime_in_reach() {
            let code = self.entries.far_jumps(chunk.start);
            self.mem.write_words(chunk.start, &code);
            self.code_changed(chunk.start, code.len() * 4);
            self.cache.take(code.len() * 4);
        }
    }

    fn translate_block<B: Bus>(&mut self, cpu: &mut Cpu, bus: &mut B, eip: u32, phys: u32, user: bool) {
        self.translate_block_as(cpu, bus, eip, phys, user, None);
    }

    /// `tier2` sends the block through tier 2 with that x87 entry state.
    fn translate_block_as<B: Bus>(&mut self, cpu: &mut Cpu, bus: &mut B, eip: u32, phys: u32, user: bool, tier2: Option<Option<(u16, u8)>>) {
        self.make_room(BLOCK_BYTES);
        let key = self.block_key(phys, eip, user, self.key_ctx);
        let seg = self.seg;
        if self.interp_profile.is_some() {
            *self.translated_at.entry(eip).or_default() += 1;
        }
        let page = phys & !0xfff;
        let lin_page = self.lin(eip.into()) as u32 & !0xfff;
        if !self.self_check.contains(&page) {
            self.claim(page);
        }
        let next_lin = lin_page.wrapping_add(0x1000);
        let self_check = self.self_check.contains(&page);
        if !self.verify && !self_check && tier2.is_none() && seg.is_none() && self.revive(bus, eip, page, user) {
            return;
        }
        const MAX_COUNTERS: usize = 1024;
        if self.counting && layout::COUNTERS + 4 * (self.counters_next + MAX_COUNTERS) > layout::COUNTERS_END {
            self.reset_code_cache();
        }
        let counter_base = self.counting.then_some(self.counters_next);
        let block_va = self.space.va(self.cache.next());
        let rt_va = self.space.runtime_va();
        let entries = self.near_entries();
        let exact_x87 = self.tier2_exact_x87;
        let x87_entry = {
            let st = self.state();
            let top = (st.fsw >> 11) & 7;
            let rel = (0..8).fold(0u8, |m, s| m | (((st.ftags >> ((top + s) & 7)) & 1) as u8) << s);
            (!exact_x87).then_some((st.fcw as u16, rel))
        };
        // Only flat blocks are revived or go to tier 2, which need their source.
        let isa = cpu.model.isa();
        let next = (next_lin != 0).then_some(next_lin as u64);
        let mut code = Code::new(&mut self.reads, lin_page as u64, BusCode { cpu: &mut *cpu, bus: &mut *bus, page: (lin_page as u64, page), next, next_phys: None });
        let (want_tier2, tier2_x87) = match tier2 {
            Some(x) => (true, x),
            None => (self.tier2_eager, x87_entry),
        };
        let tier2_asked = tier2;
        let tier2 = (want_tier2 && !self.verify && !self_check && seg.is_none())
            .then(|| translate::tier2::compile_region(eip, isa, &mut |a| code.byte(a as u64), block_va, rt_va, &entries, user, tier2_x87))
            .flatten();
        let tier2_done = tier2.is_some();
        self.stats.tier2_regions += tier2.is_some() as u64;
        let counter_base = counter_base.filter(|_| tier2.is_none());
        let compiled = match tier2 {
            Some(c) => {
                let tail_va = block_va + 4 * c.code.len() as u64;
                let tail = translate::compile(eip, isa, &mut code, tail_va, rt_va, &entries, true, user, false, false, None, None);
                c.append(tail)
            }
            None => translate::compile(
                eip,
                isa,
                &mut code,
                block_va,
                rt_va,
                &entries,
                !self.verify,
                user,
                self_check,
                self.verify,
                counter_base.map(|n| self.space.va(layout::COUNTERS + 4 * n)),
                seg,
            ),
        };
        assert!(compiled.exits.len() < MAX_COUNTERS, "a block has more exits than counters were set aside for");
        self.stats.x87_loops += compiled.x87_loop as u64;
        let bytes = compiled.code.len() * 4;
        if self.make_room(bytes) {
            return self.translate_block_as(cpu, bus, eip, phys, user, tier2_asked);
        }
        let code_off = self.cache.next();
        let site = self.cache.site(code_off);
        self.mem.write_words(code_off, &compiled.code);
        self.cache.put(bytes, key);
        self.link_chains(key, block_va, page, user, &compiled.chains);
        if !self.verify {
            self.insert_lookup(key, block_va);
        }
        // REP string ops are too slow to replay and RDTSC never replays the same.
        let trusted = compiled.unverifiable || (self.verify_recent_only && !compiled.recent) || (self.verify_seg_only && seg.is_none());
        let verified = if trusted { VERIFY_RUNS } else { 0 };
        if self.verify && trusted {
            self.insert_lookup(key, block_va);
        }
        if compiled.retry {
            self.retry.insert(key);
        }
        // Only flat blocks are revived or go to tier 2, which need their source.
        let source = if seg.is_none() && !compiled.retry { self.reads.source() } else { None };
        let counters = counter_base.map(|n| (n, compiled.exits.clone()));
        let rare = (counters.is_some() || !compiled.x87.is_empty()).then(|| Box::new(Rare { x87: compiled.x87[..].into(), counters }));
        let info = BlockInfo {
            va: block_va,
            site,
            eip,
            insns: compiled.insns as u32,
            interp_after: compiled.interp_after.map(|n| n as u16),
            x87_entry,
            verified,
            tier2: tier2_done,
            lists: Lists::new(eip, &compiled.boundaries, &compiled.chains, &compiled.stubs, &compiled.returns),
            source,
            rare,
        };
        if counter_base.is_some() {
            self.counters_next += 1 + compiled.exits.len();
        }
        self.blocks.insert(key, Box::new(info));
        self.stats.blocks += 1;
        self.stats.translated_insns += compiled.insns as u64;
        self.code_changed(code_off, bytes);
        compiled.recycle();
        if self_check {
            return;
        }
        self.add_code_page(bus, key, phys, eip);
    }

    /// Records `key`, translated for `eip`, as a block on its physical page, which starts being
    /// watched for writes if it is the page's first.
    fn add_code_page(&mut self, bus: &mut impl Bus, key: u64, phys: u32, eip: u32) {
        let page = phys & !0xfff;
        if key >> 63 == 0 && !self.long {
            let by_lin = self.code_by_lin.entry((eip & !0xfff, key >> 32 & 1 != 0)).or_default();
            if !by_lin.contains(&page) {
                by_lin.push(page);
            }
        }
        let pages = self.code_pages.entry(page).or_default();
        let new_page = pages.is_empty();
        pages.push(key);
        bus.watch_code_page(phys);
        if new_page {
            self.claim(page);
            self.protect_code_page(page);
        }
    }

    /// Keeps the other CPUs from writing to `page` unnoticed, before this one
    /// reads the code there.
    fn claim(&mut self, page: u32) {
        if self.shared.smp() && page < self.shared.ram().1 as u32 {
            self.shared.claim(self.cpu, page);
            self.protect_code_page(page);
        }
    }

    /// Makes writes to `page` fault on this CPU.
    fn protect_code_page(&mut self, page: u32) {
        self.set_code_bit(page, true);
        for r in 0..2 {
            for lin in self.writable[r].remove(&page).unwrap_or_default() {
                if self.shadow[r].write_protect(self.mem.as_mut_slice(), lin, page) {
                    self.tlbi_page(lin);
                }
            }
            if !self.long {
                self.protect_listed(r, page);
            }
        }
    }

    /// `protect_code_page` for the listed leaves of tree `r`.
    fn protect_listed(&mut self, r: usize, page: u32) {
        use state::leaf;
        // While the runtime puts leaves back, only `space_count` knows how many there are.
        let s = self.state();
        let n = s.ng_count[r].max(s.space_count[s.space as usize][r]) as usize;
        let (list, _) = self.leaf_list(r);
        for i in 0..n.min(layout::NONGLOBAL_ENTRIES) {
            let entry = self.mem.as_slice()[list + i * leaf::BYTES..].first_chunk::<8>().unwrap();
            let (at, lin) = (u32::from_le_bytes(entry[..4].try_into().unwrap()), u32::from_le_bytes(entry[4..].try_into().unwrap()));
            if self.shadow[r].protect_leaf(self.mem.as_mut_slice(), at as usize, page) {
                self.tlbi_page(lin as u64);
            }
        }
    }

    /// Takes in what other CPUs, and this one through the bus, asked for.
    /// What drops translations waits in `deferred` until `at_boundary`.
    fn take_requests(&mut self, at_boundary: bool) {
        for r in self.shared.take_requests(self.cpu) {
            match r {
                Request::Protect(page) => self.protect_code_page(page),
                _ => self.deferred.push(r),
            }
        }
        if self.deferred.is_empty() {
            return;
        }
        if !at_boundary {
            self.state().pending = 1;
            return;
        }
        for r in std::mem::take(&mut self.deferred) {
            match r {
                Request::Drop(page) => self.invalidate_code_page(page),
                Request::DropLegacy => self.drop_own_legacy_code(),
                Request::Protect(_) => unreachable!("protecting a page does not wait"),
            }
        }
    }

    /// Drops the translations of pages written since the last call.
    fn take_written_code<B: Bus>(&mut self, bus: &mut B) {
        if self.shared.smp() {
            return self.take_requests(true);
        }
        for page in bus.take_written_code_pages() {
            self.invalidate_code_page(page << 12);
        }
    }

    /// Whether writes to `page` must drop translations, on this CPU or another.
    fn is_code_page(&mut self, page: u32) -> bool {
        if !self.shared.smp() {
            return self.code_pages.contains_key(&page);
        }
        let code = self.shared.is_code(page);
        if !code {
            self.set_code_bit(page, false);
        }
        code
    }

    /// Carries out the TLB maintenance `State::ctl` asks for in the middle of
    /// a block, which the runtime would only do at the next dispatch.
    fn flush_tlb_now(&mut self) -> hvf::Result<()> {
        let pc = self.vcpu.reg(reg::PC)?;
        // The vCPU may have stopped in the runtime, where PAN can be clear.
        let cpsr = if self.space == Space::Full48 { Some(self.vcpu.reg(reg::CPSR)?) } else { None };
        self.vcpu.set_reg(reg::PC, self.space.va(self.entries.flush))?;
        loop {
            match self.vcpu.run()? {
                Exit::Canceled => {}
                e if e.ec() == Some(0x16) => break,
                e => panic!("unexpected VM exit {e:?} while flushing the TLB"),
            }
        }
        let saved = self.state().flush_saved;
        for (i, v) in saved.into_iter().enumerate() {
            self.vcpu.set_reg(reg::X0 + i as u32, v)?;
        }
        if let Some(cpsr) = cpsr {
            self.vcpu.set_reg(reg::CPSR, cpsr)?;
        }
        self.vcpu.set_reg(reg::PC, pc)
    }

    /// Points the block's chain sites at the blocks they jump to, or queues
    /// them until those exist, and points waiting sites at the block.
    fn link_chains(&mut self, key: u64, block_va: u64, page: u32, user: bool, chains: &[(u32, u32)]) {
        let code_off = (block_va - self.space.runtime_va()) as usize;
        // Chains stay within a block's context, whose bits its key carries.
        let (ctx_bits, cs_low) = if key >> 63 == 0 {
            (0, 0)
        } else if key >> 55 & 1 != 0 {
            (key & (1 << 63 | 0xf << 53 | 0xfff << 37), (key >> 37) as u32 & 0xfff)
        } else {
            (key & (1 << 63 | 0xf << 53), 0)
        };
        for &(word, target) in chains {
            let target = if self.long {
                key & !0xfff | (target & 0xfff) as u64
            } else {
                self.block_key(page | (target.wrapping_add(cs_low) & 0xfff), target, user, ctx_bits)
            };
            let at = code_off + word as usize * 4;
            let site = self.cache.site(at);
            match self.blocks.get(&target).map(|b| b.va) {
                Some(va) if target != key => {
                    self.patch_chain(at, Some(va));
                    self.chain_in.entry(target).or_default().push(site);
                }
                _ if target == key => {
                    self.patch_chain(at, Some(block_va));
                    self.chain_in.entry(key).or_default().push(site);
                }
                _ => {
                    self.patch_chain(at, None);
                    self.chain_wanted.entry(target).or_default().push(site);
                }
            }
        }
        for site in self.chain_wanted.remove(&key).unwrap_or_default() {
            if self.cache.holds(site) {
                self.patch_chain(site.at(), Some(block_va));
                self.chain_in.entry(key).or_default().push(site);
            }
        }
    }

    /// Moves the blocks of a dead page whose code bytes match the RAM page
    /// `page` onto it, if one of them starts at `eip`. True when it did.
    fn revive(&mut self, bus: &mut impl Bus, eip: u32, page: u32, user: bool) -> bool {
        let slot = (eip & !0xfff, user);
        let (ram, ram_len) = self.shared.ram();
        if page as usize + 0x1000 > ram_len {
            return false;
        }
        // SAFETY: the page lies inside guest RAM, which outlives the Jit.
        let ram = unsafe { &*((ram + page as usize) as *const [u8; 0x1000]) };
        let matches = |cache: &CodeCache, b: &BlockInfo| cache.holds(b.site) && b.source.as_ref().is_some_and(|src| src.matches(ram));
        let find = |dead: &HashMap<(u32, bool), Vec<DeadPage>>, cache: &CodeCache| {
            dead.get(&slot)?.iter().rposition(|d| d.blocks.iter().any(|(e, b)| *e == eip && matches(cache, b)))
        };
        let mut found = find(&self.dead, &self.cache);
        if found.is_none() && self.moves.get(&slot).is_none_or(|m| m.back < MOVES_BACK) {
            // A copy of the page that is still live, likely left by an exited
            // process: its blocks move here and come back if it runs again.
            let live = self
                .code_by_lin
                .get(&slot)
                .into_iter()
                .flatten()
                .copied()
                .find(|&q| q != page && self.blocks.get(&self.block_key(q | (eip & 0xfff), eip, user, 0)).is_some_and(|b| b.eip == eip && matches(&self.cache, b)));
            if let Some(q) = live {
                let moves = self.moves.entry(slot).or_default();
                moves.back += moves.from.contains(&page) as u8;
                if !moves.from.contains(&q) {
                    moves.from.push(q);
                }
                self.drop_code_page(q);
                found = find(&self.dead, &self.cache);
            }
        }
        let Some(i) = found else { return false };
        let list = self.dead.get_mut(&slot).expect("found in this list");
        let dead = list.remove(i);
        if list.is_empty() {
            self.dead.remove(&slot);
        }
        if let Some(j) = self.dead_order.iter().rposition(|s| *s == slot) {
            self.dead_order.remove(j);
        }
        let mut revived = Vec::new();
        for (start, b) in dead.blocks {
            let key = self.block_key(page | (start & 0xfff), start, user, 0);
            if !matches(&self.cache, &b) || self.blocks.contains_key(&key) {
                continue;
            }
            let site_base = b.site.at();
            for (word, target) in b.chains() {
                let site = site_base + word as usize * 4;
                let target = self.block_key(dead.page | (target & 0xfff), target, user, 0);
                if let Some(v) = self.chain_wanted.get_mut(&target) {
                    v.retain(|s| s.at() != site);
                }
            }
            let old = self.block_key(dead.page | (start & 0xfff), start, user, 0);
            self.chain_wanted.remove(&old);
            for (word, branch) in b.returns() {
                let site = site_base + word as usize * 4;
                self.mem.write_words(site, &[branch]);
                self.code_changed(site, 4);
            }
            self.cache.rename(site_base, key);
            self.insert_lookup(key, b.va);
            revived.push((key, b.va, start, b.chains().collect::<Vec<_>>()));
            self.blocks.insert(key, b);
        }
        for (key, va, start, chains) in &revived {
            self.link_chains(*key, *va, page, user, chains);
            self.add_code_page(bus, *key, page, *start);
        }
        self.stats.revived_blocks += revived.len() as u64;
        true
    }

    /// Puts `key` first in its bucket; the entry it displaces moves to the second slot.
    fn insert_lookup(&mut self, key: u64, va: u64) {
        if self.long {
            return self.insert_long(key, va);
        }
        let b = bucket(key);
        let m = self.mem.as_mut_slice();
        let first = u64::from_le_bytes(m[b..b + 8].try_into().unwrap());
        if first != key {
            let second = u64::from_le_bytes(m[b + 16..b + 24].try_into().unwrap());
            if second != key {
                m.copy_within(b..b + 16, b + 16);
            }
        }
        m[b..b + 8].copy_from_slice(&key.to_le_bytes());
        m[b + 8..b + 16].copy_from_slice(&va.to_le_bytes());
    }

    /// The block whose code `va` is in, with its key.
    fn block_at(&self, va: u64) -> Option<(u64, &BlockInfo)> {
        let (at, key) = self.cache.block_at(va.checked_sub(self.space.runtime_va())? as usize)?;
        let b = self.blocks.get(&key).filter(|b| b.site.at() == at)?;
        Some((key, b))
    }

    fn eip_at(&self, elr: u64) -> Option<u32> {
        let (key, b) = self.block_at(elr)?;
        let word = ((elr - b.va) / 4) as u32;
        let (_, eip) = b.boundaries().rev().find(|(w, _)| *w <= word).or(b.boundaries().next())?;
        Some(self.where_run(key, eip))
    }

    /// Where the running block for `key` has the instruction it was translated for at `eip`.
    fn where_run(&self, key: u64, eip: u32) -> u32 {
        if !self.moves(key) {
            return eip;
        }
        let page = self.vcpu.reg(reg::X0 + u32::from(runtime::CODE_PAGE.0)).expect("vCPU register read");
        page as u32 | eip & 0xfff
    }

    /// `eip_at` with all of RIP.
    fn rip_at(&self, elr: u64) -> Option<u64> {
        let low = self.eip_at(elr)? as u64;
        if !self.long {
            return Some(low);
        }
        let (key, _) = self.block_at(elr)?;
        Some(self.long_key_rip(key) >> 32 << 32 | low)
    }

    /// Runs translated code until the CPU needs the interpreter for more than
    /// single instructions, or until the vCPU is kicked.
    pub fn run<B: Bus>(&mut self, cpu: &mut Cpu, bus: &mut B) -> hvf::Result<RunExit> {
        self.settle_port_data(bus);
        if bus.take_remapped() {
            self.drop_legacy_code();
        }
        if !bus.a20() || !bus.ram_in_place() {
            // The shadow tables map physical addresses without the A20 wrap.
            for _ in 0..INTERP_RUN_MAX {
                let e = self.step_interp(cpu, bus);
                if e != interp::Exit::Continue || cpu.halted || !supported(cpu) {
                    return Ok(RunExit::Interp(e));
                }
                if (bus.a20() && bus.ram_in_place()) || (cpu.flag(x86::cpu::flags::IF) && bus.intr()) {
                    break;
                }
            }
            return Ok(RunExit::Kicked);
        }
        if cpu.interrupt_shadow {
            let e = self.step_interp(cpu, bus);
            if e != interp::Exit::Continue || cpu.halted || !supported(cpu) {
                return Ok(RunExit::Interp(e));
            }
        }
        self.take_written_code(bus);
        self.check_shadow(cpu, bus);
        if self.audit {
            self.audit(cpu, bus);
        }
        self.load_state(cpu);
        self.set_root(cpu);
        self.state().irq = bus.intr() as u32;
        let smp = self.shared.smp();
        let mut at_dispatch = true;
        let mut mid_block = false;
        let mut canceled = 0u32;
        loop {
            if smp {
                self.take_requests(false);
                if mid_block && self.state().ctl != 0 {
                    self.flush_tlb_now()?;
                }
            }
            let expected = if self.verify && at_dispatch { self.expect_block(cpu, bus) } else { None };
            if self.verify && expected.is_none() {
                self.state().budget = 0;
            }
            if self.apic.is_some_and(|(page, _)| bus.apic_page() != Some(page)) {
                self.disarm_apic();
            }
            let (tpr, threshold, quiet) = (bus.apic_tpr(), bus.tpr_threshold(), bus.apic_quiet());
            {
                let s = self.state();
                s.apic_quiet = quiet.into();
                s.tpr = tpr.into();
                s.tpr_threshold = threshold.into();
            }
            let t0 = self.timing.then(std::time::Instant::now);
            if smp {
                self.shared.enter(self.cpu);
                bus.release();
            }
            let exit = self.vcpu.run();
            if smp {
                self.shared.leave(self.cpu);
                bus.acquire();
            }
            let exit = exit?;
            mid_block = exit.ec() != Some(0x16);
            if !matches!(exit, Exit::Canceled) {
                canceled = 0;
            }
            if !mid_block {
                self.settle_port_data(bus);
            }
            bus.set_apic_tpr(self.state().tpr as u8);
            self.stats.tpr_fast = self.state().tpr_fast;
            self.stats.syscalls = self.state().syscalls;
            self.stats.leaves_kept = self.state().leaves_kept;
            self.take_fill_log();
            if smp {
                let dispatching = !mid_block && self.state().reason != reason::FAULT;
                self.take_requests(dispatching);
            }
            self.sync_mode(cpu);
            let t1 = self.timing.then(std::time::Instant::now);
            if let (Some(a), Some(b)) = (t0, t1) {
                self.stats.vm_ns += (b - a).as_nanos() as u64;
            }
            at_dispatch = true;
            let kind = match exit {
                Exit::Exception { .. } if exit.ec() == Some(0x24) => 3,
                Exit::Exception { .. } if exit.ec() == Some(0x16) => match self.state().reason {
                    reason::MISS => 0,
                    reason::INTERP => 1,
                    reason::FAULT => 2,
                    _ => 4,
                },
                _ => 4,
            };
            let _timer = t1.map(|start| ExitTimer { start, slot: kind, stats: &mut self.stats as *mut Stats });
            if let Some(exp) = expected {
                let why = self.state().reason;
                let budget_spent = self.state().budget == 0;
                let left_early = self.eip() != exp.cpu.eip;
                if exit.ec() == Some(0x16) && ((why == reason::PENDING && budget_spent) || why == reason::INTERP) && !left_early {
                    self.check_block(cpu, bus, exp);
                    if why == reason::PENDING {
                        continue;
                    }
                }
            }
            match exit {
                Exit::Canceled => {
                    if self.interp_profile.is_some() {
                        self.sample_pc()?;
                    }
                    if self.tier2_auto {
                        self.tier2_sample()?;
                    }
                    canceled += 1;
                    if canceled == 4000 {
                        self.report_stuck()?;
                    }
                    // The vCPU may have stopped mid-block with guest state still in
                    // registers; let it run to the next dispatch, which saves it.
                    self.state().pending = 1;
                    at_dispatch = false;
                }
                Exit::Exception { ipa, .. } if exit.ec() == Some(0x24) && self.shared.framebuffer_fault(ipa)? => {
                    at_dispatch = false;
                }
                Exit::Exception { syndrome, ipa, .. } if exit.ec() == Some(0x24) => {
                    if smp {
                        bus.wait_for_device(ipa as u32, syndrome & 1 << 6 != 0);
                    }
                    let no_syndrome = syndrome & 1 << 24 == 0;
                    if let Some(done) = self.finish_in_interp(cpu, bus, no_syndrome)? {
                        if let Some(e) = done {
                            return Ok(RunExit::Interp(e));
                        }
                        continue;
                    }
                    self.mmio(bus, syndrome, ipa as u32)?;
                    self.note_requests(bus);
                    at_dispatch = false;
                }
                Exit::Exception { .. } if exit.ec() == Some(0x16) => {
                    let why = self.state().reason;
                    match why {
                        reason::MISS => {
                            // Bounded, since only the VM notices a kick.
                            for _ in 0..2 {
                                if !self.on_miss(cpu, bus) {
                                    break;
                                }
                                self.store_state(cpu);
                                if let Some(e) = self.interp_cold(cpu, bus) {
                                    return Ok(RunExit::Interp(e));
                                }
                                if interrupt_due(cpu, bus) || !self.back_from_interp(cpu, bus) {
                                    return Ok(RunExit::Kicked);
                                }
                                // A block that just became worth it is translated without a trip through the VM.
                                let untranslated = |j: &mut Self, (key, ..): (u64, u32, _)| !j.blocks.contains_key(&key);
                                if !self.key_at(cpu, bus).is_some_and(|k| untranslated(self, k)) {
                                    break;
                                }
                            }
                        }
                        reason::INTERP => {
                            self.stats.interp_exits += 1;
                            self.store_state(cpu);
                            self.drop_retry_block(cpu, bus);
                            if !self.lends_port_data(cpu, bus) {
                                let site = self.profile_interp(cpu, bus, false);
                                let t = site.map(|_| std::time::Instant::now());
                                let e = self.step_interp(cpu, bus);
                                if let (Some(site), Some(t)) = (site, t) {
                                    self.interp_sites.entry(site).or_default().1 += t.elapsed().as_nanos() as u64;
                                }
                                if e != interp::Exit::Continue || cpu.halted || !supported(cpu) {
                                    return Ok(RunExit::Interp(e));
                                }
                                if let Some(e) = self.interp_run(cpu, bus) {
                                    return Ok(RunExit::Interp(e));
                                }
                            }
                            if !self.back_from_interp(cpu, bus) {
                                return Ok(RunExit::Kicked);
                            }
                        }
                        reason::PENDING => {
                            self.tier_up(cpu, bus);
                            self.store_state(cpu);
                            return Ok(RunExit::Kicked);
                        }
                        reason::STALE => {
                            self.stats.stale_blocks += 1;
                            let eip = self.eip();
                            if let Ok(phys) = interp::translate_code(cpu, bus, self.lin(eip)) {
                                let key = self.key(phys, eip, cpu.cpl() == 3);
                                self.remove_block(key);
                            }
                        }
                        reason::FAULT => {
                            if let Some(e) = self.on_fault(cpu, bus) {
                                return Ok(RunExit::Interp(e));
                            }
                            at_dispatch = self.state().resume == resume::DISPATCH;
                        }
                        _ => {
                            let s = self.state();
                            panic!("unexpected exception in the VM: ESR {:#x} FAR {:#x} ELR {:#x}", s.info[0], s.info[1], s.info[2]);
                        }
                    }
                }
                other => panic!("unexpected VM exit {other:?}"),
            }
        }
    }

    /// Gets ready to run translated code again. False if the caller of `run` has to act first.
    fn back_from_interp<B: Bus>(&mut self, cpu: &mut Cpu, bus: &mut B) -> bool {
        if bus.take_remapped() || !bus.ram_in_place() {
            self.drop_legacy_code();
            return false;
        }
        if !bus.a20() {
            return false;
        }
        self.check_shadow(cpu, bus);
        self.load_state(cpu);
        self.set_root(cpu);
        self.state().irq = bus.intr() as u32;
        true
    }

    /// Runs the block at the current EIP in the interpreter on an overlay and
    /// arms the runtime to stop after that block.
    fn expect_block<B: Bus>(&mut self, cpu: &mut Cpu, bus: &mut B) -> Option<Expected> {
        let s = self.state();
        if s.pending != 0 || (s.irq != 0 && s.if_flag != 0) {
            return None;
        }
        let mut c = cpu.clone();
        self.store_state(&mut c);
        let phys = interp::translate_code(&mut c.clone(), bus, self.lin(c.eip)).ok()?;
        let key = self.key(phys, c.eip, cpu.cpl() == 3);
        let block = self.blocks.get(&key)?;
        if block.verified >= VERIFY_RUNS {
            return None;
        }
        let (n, va) = (block.insns, block.va);
        let eip = c.eip;
        let mut ov = Overlay { inner: bus, writes: HashMap::default() };
        for _ in 0..n {
            if interp::step(&mut c, &mut ov) != interp::Exit::Continue {
                return None;
            }
        }
        let writes = ov.writes;
        self.insert_lookup(key, va);
        self.state().budget = 2;
        Some(Expected { cpu: c, writes, eip, key })
    }

    fn check_block<B: Bus>(&mut self, cpu: &mut Cpu, bus: &mut B, exp: Expected) {
        self.state().budget = 0;
        if let Some(b) = self.blocks.get_mut(&exp.key) {
            b.verified += 1;
            if b.verified < VERIFY_RUNS {
                self.bump_vcache();
                self.clear_lookup(exp.key);
            }
        }
        let mut got = cpu.clone();
        self.store_state(&mut got);
        let mask = x86::cpu::flags::ARITH | x86::cpu::flags::IF;
        let mut diffs = Vec::new();
        if got.regs != exp.cpu.regs {
            diffs.push(format!("regs jit {:08x?}\n     interp {:08x?}", got.regs, exp.cpu.regs));
        }
        let de = x86::fpu::exc::DE as u32;
        if got.xmm != exp.cpu.xmm || (got.mxcsr | de) != (exp.cpu.mxcsr | de) {
            diffs.push(format!("sse jit {:x?} {:#x}\n     interp {:x?} {:#x}", got.xmm, got.mxcsr, exp.cpu.xmm, exp.cpu.mxcsr));
        }
        if got.fpu != exp.cpu.fpu {
            diffs.push(format!("fpu jit {:x?}\n     interp {:x?}", got.fpu, exp.cpu.fpu));
        }
        if got.eip != exp.cpu.eip {
            diffs.push(format!("eip jit {:#x} interp {:#x}", got.eip, exp.cpu.eip));
        }
        if got.eflags & mask != exp.cpu.eflags & mask {
            diffs.push(format!("flags jit {:#x} interp {:#x}", got.eflags & mask, exp.cpu.eflags & mask));
        }
        for (&a, &v) in &exp.writes {
            let real = bus.read8(a);
            // The interpreter's page walks set Accessed and Dirty bits that
            // translated code, with the page already in the shadow tree, does not.
            let ad_only = (real ^ v) & !0x60 == 0 && v & 1 != 0;
            if real != v && !ad_only {
                diffs.push(format!("mem[{a:#x}] jit {real:#04x} interp {v:#04x}"));
            }
        }
        if diffs.is_empty() {
            return;
        }
        let mut c = cpu.clone();
        let bytes = match interp::translate_code(&mut c, bus, self.lin(exp.eip)) {
            Ok(p) => (0..48).map(|i| format!("{:02x}", bus.read8(p + i))).collect::<Vec<_>>().join(" "),
            Err(_) => String::from("?"),
        };
        let segs: Vec<String> = cpu.segs.iter().map(|g| format!("{:04x} {:08x}/{:x}/{:x}", g.selector, g.base, g.limit, g.attr)).collect();
        panic!("JIT block at {:#x} differs from the interpreter:\n{}\ncode: {}\nsegments: {}", exp.eip, diffs.join("\n"), bytes, segs.join(", "));
    }

    /// Counts the instruction at EIP as an interpreter exit, or with `after` as
    /// one interpreted on the way.
    fn profile_interp<B: Bus>(&mut self, cpu: &mut Cpu, bus: &mut B, after: bool) -> Option<(OpKey, u32)> {
        let p = self.interp_profile.as_mut()?;
        let (eip, big) = (cpu.eip, cpu.segs[CS].big());
        let at = cpu.segs[CS].base.wrapping_add(eip);
        self.interp_modes[mode(cpu) as usize] += !after as u64;
        let phys = interp::translate_code(cpu, bus, at).ok()?;
        let i = x86::decode::decode_as::<()>(code_size(cpu), |i| Ok(bus.read8(phys.wrapping_add(i)))).ok()?;
        let key = OpKey::new(&i, big);
        let n = p.entry(key).or_default();
        if after {
            n.1 += 1;
            return None;
        }
        n.0 += 1;
        // Port I/O through DX: the port matters more than the HAL helper's EIP.
        let site = if matches!(i.op, 0xec..=0xef) { 0xffff_0000 | (cpu.regs[2] as u32 & 0xffff) } else { at as u32 };
        self.interp_sites.entry((key, site)).or_default().0 += 1;
        Some((key, site))
    }

    /// Whether tree `r`'s list of non-global leaves has all of them, with what
    /// `protect_listed` needs.
    fn listed(&mut self, r: usize) -> bool {
        !self.long && self.state().ng_count[r] as usize <= layout::NONGLOBAL_ENTRIES
    }

    /// Remembers that shadow table `r` maps `lin` writable to `phys`. A list
    /// about to grow first loses what it has twice and the pages that have
    /// moved elsewhere.
    fn note_writable(&mut self, r: usize, phys: u32, lin: u64) {
        // Most pages have one address.
        let list = self.writable[r].entry(phys).or_insert_with(|| Vec::with_capacity(1));
        if list.last() == Some(&lin) {
            return;
        }
        if list.len() == list.capacity() && list.len() >= WRITERS_PRUNE_MIN {
            let (shadow, mem) = (&self.shadow[r], self.mem.as_slice());
            list.sort_unstable();
            list.dedup();
            list.retain(|&l| shadow.phys(mem, l) == Some(phys));
            // Room for as many again, so that this stays rare.
            list.reserve(list.len());
        }
        list.push(lin);
    }

    /// Takes in the shadow fills the runtime did inside the VM since the last exit.
    fn take_fill_log(&mut self) {
        let n = std::mem::take(&mut self.state().fill_count) as usize;
        let listed = [0, 1].map(|r| self.listed(r));
        for i in 0..n {
            let off = layout::FILL_LOG + i * 32;
            let word = |j: usize| u32::from_le_bytes(self.mem.as_slice()[off + 4 * j..off + 4 * j + 4].try_into().unwrap());
            let (mut lin, phys_flags) = (word(1) as u64, word(2));
            if self.long {
                lin |= (word(3) as u64) << 32;
            }
            let phys = phys_flags & !0xfff;
            let r = (phys_flags & state::fill::USER != 0) as usize;
            if phys_flags & state::fill::WRITABLE != 0 && (phys_flags & state::fill::GLOBAL != 0 || !listed[r]) {
                self.note_writable(r, phys, lin & !0xfff);
            }
            self.stats.vm_fills += 1;
        }
    }

    fn set_code_bit(&mut self, page: u32, on: bool) {
        let i = layout::CODE_BITMAP + (page >> 15) as usize;
        let bit = 1u8 << ((page >> 12) & 7);
        let b = &mut self.mem.as_mut_slice()[i];
        if on {
            *b |= bit;
        } else {
            *b &= !bit;
        }
    }

    /// Interprets on while the blocks ahead would soon exit to the interpreter
    /// again, since a VM round trip costs more than a dozen interpreted steps.
    fn interp_run<B: Bus>(&mut self, cpu: &mut Cpu, bus: &mut B) -> Option<interp::Exit> {
        if !self.interp_runs {
            return None;
        }
        let mut since_interp = 0;
        for _ in 0..INTERP_RUN_MAX {
            if since_interp >= INTERP_RUN_TAIL || (cpu.flag(x86::cpu::flags::IF) && bus.intr()) {
                break;
            }
            since_interp = match self.ahead(cpu, bus) {
                Ahead::In(size) if self.lend_port_data(bus, cpu.regs[EDX] as u16, size) => break,
                Ahead::Exits | Ahead::In(_) => {
                    self.profile_interp(cpu, bus, true);
                    0
                }
                Ahead::Runs => since_interp + 1,
                Ahead::Stop => break,
            };
            let e = self.step_interp(cpu, bus);
            if e != interp::Exit::Continue || cpu.halted || !supported(cpu) {
                return Some(e);
            }
        }
        None
    }

    /// Interprets from the start of a block that is not worth translating yet
    /// up to one that is, or that has a translation.
    fn interp_cold<B: Bus>(&mut self, cpu: &mut Cpu, bus: &mut B) -> Option<interp::Exit> {
        let leave = if self.shared.smp() { interp::Leave::Locked } else { interp::Leave::Strings };
        for _ in 0..INTERP_RUN_MAX {
            loop {
                if interrupt_due(cpu, bus) {
                    return None;
                }
                let (eip, cs) = (cpu.eip, cpu.segs[CS].base);
                let e = self.step_cold(cpu, bus, leave)?;
                if e != interp::Exit::Continue || cpu.halted || !supported(cpu) {
                    return Some(e);
                }
                // A jump to itself waits for an interrupt, so it must get out, too.
                if !(1..=x86::decode::MAX_LEN as u64).contains(&cpu.eip.wrapping_sub(eip)) || (cpu.eip ^ eip) >> 12 != 0 || cpu.segs[CS].base != cs {
                    break;
                }
            }
            if !self.is_cold(cpu, bus) {
                break;
            }
        }
        None
    }

    /// The visit at which a block gets translated.
    fn warmup(&self) -> u8 {
        self.warmup.unwrap_or(if self.cache.was_full() { WARMUP_FULL } else { 1 })
    }

    /// Counts a visit to the block at EIP and says whether the interpreter
    /// should run it.
    fn is_cold<B: Bus>(&mut self, cpu: &mut Cpu, bus: &mut B) -> bool {
        let Some((key, _, _)) = self.key_at(cpu, bus) else { return false };
        let cold = !self.blocks.contains_key(&key) && self.heat.visit(key) < self.warmup();
        self.stats.cold_blocks += cold as u64;
        cold
    }

    /// Drops the block at EIP if it was translated while its first instruction
    /// could not be read, so the next visit translates it properly.
    fn drop_retry_block<B: Bus>(&mut self, cpu: &mut Cpu, bus: &mut B) {
        if self.retry.is_empty() {
            return;
        }
        let Ok(phys) = interp::translate_code(&mut cpu.clone(), bus, self.lin(cpu.eip)) else { return };
        let key = self.key(phys, cpu.eip, cpu.cpl() == 3);
        if self.retry.contains(&key) {
            self.remove_block(key);
        }
    }

    /// The key of a block at EIP, its physical address and segmented context.
    /// None if translated code cannot go on there without `load_state` changing everything.
    fn key_at<B: Bus>(&mut self, cpu: &mut Cpu, bus: &mut B) -> Option<(u64, u32, Option<translate::Seg>)> {
        let seg = match ctx(cpu) {
            // The next `load_state` changes everything about blocks.
            c if matches!(c, Ctx::Long { .. }) != self.long => return None,
            Ctx::Flat => None,
            Ctx::Seg(g) => Some(g),
            Ctx::Long { code64 } => {
                self.key_ctx = if code64 { 0 } else { runtime::long::KEY_CODE32 };
                None
            }
            Ctx::Unsupported => return None,
        };
        let eip = cpu.eip as u32;
        let lin = if self.long { cpu.eip } else { eip.wrapping_add(seg.map_or(0, |g| g.cs_base)).into() };
        let phys = probe_code(cpu, bus, lin)?;
        let user = cpu.cpl() == 3;
        let key = if self.long { self.long_key(phys, lin, user) } else { self.block_key(phys, eip, user, seg.map_or(0, |g| seg_key(&g))) };
        Some((key, phys, seg))
    }

    /// What the code at EIP would do in the translator.
    fn ahead<B: Bus>(&mut self, cpu: &mut Cpu, bus: &mut B) -> Ahead {
        let Some((key, phys, seg)) = self.key_at(cpu, bus) else { return Ahead::Stop };
        let (eip, user) = (cpu.eip as u32, cpu.cpl() == 3);
        let lin = if self.long { cpu.eip } else { eip.wrapping_add(seg.map_or(0, |g| g.cs_base)).into() };
        let insn = match self.ahead_cache.get(&key) {
            Some(&a) => a,
            None => {
                let Ok(insn) = x86::decode::decode_as::<()>(code_size(cpu), |i| Ok(bus.read8(phys.wrapping_add(i)))) else { return Ahead::Stop };
                let locked = self.shared.smp() && (insn.lock || translate::is_mem_xchg(&insn));
                let a = if locked || insn.rep != x86::decode::Rep::None && matches!(insn.op, 0xa4..=0xa7 | 0xaa..=0xaf) {
                    Ahead::Stop
                } else if insn.op == 0xed && !user && !self.long {
                    Ahead::In(if insn.op32 { 4 } else { 2 })
                } else if cpu.model.isa().runs(x86::isa::needs(&insn)) && self.translates(&insn, lin, user, seg) {
                    Ahead::Runs
                } else {
                    Ahead::Exits
                };
                if self.ahead_cache.len() >= 1 << 16 {
                    self.ahead_cache.clear();
                }
                self.ahead_cache.insert(key, a);
                a
            }
        };
        let block_exits = self.blocks.get(&key).and_then(|b| b.interp_after).is_some_and(|n| n as usize <= INTERP_RUN_SHORT);
        match insn {
            Ahead::Runs if block_exits => Ahead::Exits,
            Ahead::In(4) if self.pm_timer.is_some_and(|(port, ..)| port == cpu.regs[EDX] as u16) => Ahead::Runs,
            _ => insn,
        }
    }

    fn translates(&self, insn: &x86::decode::Insn, eip: u64, user: bool, seg: Option<translate::Seg>) -> bool {
        if self.long { translate::long::translatable(insn, eip, user, &self.entries) } else { translate::translatable(insn, eip as u32, user, false, seg) }
    }

    /// `lend_port_data` for the instruction at EIP, if it reads a port.
    fn lends_port_data<B: Bus>(&mut self, cpu: &mut Cpu, bus: &mut B) -> bool {
        matches!(self.ahead(cpu, bus), Ahead::In(size) if self.lend_port_data(bus, cpu.regs[EDX] as u16, size))
    }

    /// Gives translated code the data that `port` has ready, so it can read
    /// it without exits. False if there is none or it was no use before.
    fn lend_port_data<B: Bus>(&mut self, bus: &mut B, port: u16, size: u8) -> bool {
        if self.verify {
            return false;
        }
        if self.port_loan_pause > 0 {
            self.port_loan_pause -= 1;
            return false;
        }
        let s = self.state();
        let len = bus.port_data(port, size, &mut s.port_data);
        if len == 0 {
            return false;
        }
        (s.port_key, s.port_at, s.port_end) = (state::port_key(port, size), 0, len as u32);
        true
    }

    /// Tells the bus how much translated code read of what `lend_port_data`
    /// gave it. The VM must not have stopped in the middle of a read.
    fn settle_port_data<B: Bus>(&mut self, bus: &mut B) {
        let s = self.state();
        let key = std::mem::take(&mut s.port_key);
        if key == 0 {
            return;
        }
        let (taken, left) = (s.port_at, s.port_end - s.port_at);
        let size = (key >> 16) as u8;
        bus.port_data_taken(key as u16, size, taken as usize);
        let short = left != 0 && taken < PORT_LOAN_WORTH * u32::from(size);
        self.port_loans_short = if short { self.port_loans_short + 1 } else { 0 };
        if self.port_loans_short == PORT_LOAN_TRIES {
            (self.port_loans_short, self.port_loan_pause) = (0, PORT_LOAN_PAUSE);
        }
    }

    /// Steps the interpreter, and once more while an STI, MOV SS or POP SS
    /// holds off interrupts, since the dispatcher does not know about that.
    fn step_interp<B: Bus>(&mut self, cpu: &mut Cpu, bus: &mut B) -> interp::Exit {
        self.stepped(cpu, bus, |j, cpu, bus| Some(if j.long { j.watch_iret(cpu, bus, interp::step) } else { interp::step(cpu, bus) })).expect("nothing is left alone")
    }

    /// `step_interp`, or None where `interp::step_cold` leaves the instruction alone.
    fn step_cold<B: Bus>(&mut self, cpu: &mut Cpu, bus: &mut B, leave: interp::Leave) -> Option<interp::Exit> {
        self.stepped(cpu, bus, |j, cpu, bus| {
            let step = |cpu: &mut Cpu, bus: &mut B| interp::step_cold(cpu, bus, leave);
            if j.long { j.watch_iret(cpu, bus, step) } else { step(cpu, bus) }
        })
    }

    fn stepped<B: Bus>(
        &mut self,
        cpu: &mut Cpu,
        bus: &mut B,
        step: impl FnOnce(&mut Jit, &mut Cpu, &mut B) -> Option<interp::Exit>,
    ) -> Option<interp::Exit> {
        let cs = cpu.segs[CS].base;
        let mut e = step(self, cpu, bus)?;
        while e == interp::Exit::Continue && cpu.interrupt_shadow && !cpu.halted {
            e = interp::step(cpu, bus);
        }
        if cpu.segs[CS].base != cs {
            self.register_ctx(cpu);
        }
        self.take_written_code(bus);
        Some(e)
    }

    /// Finds or makes the block at EIP. True if the interpreter should run it instead.
    fn on_miss<B: Bus>(&mut self, cpu: &mut Cpu, bus: &mut B) -> bool {
        self.stats.miss_exits += 1;
        if self.audit && self.root != (cpu.cpl() == 3) as usize {
            let (root, eip) = (self.root, self.state().eip);
            eprintln!("AUDIT miss with root {root} at cpl {} eip {eip:#x}", cpu.cpl());
        }
        let eip = self.eip();
        let lin = self.lin(eip);
        // Only this tells whether the page may be executed.
        let fetched = if self.long { interp::translate_code(cpu, bus, lin).map(|_| ()) } else { Ok(()) };
        match fetched.and_then(|()| interp::translate_global(cpu, bus, lin, false)) {
            Ok((phys, global)) => {
                // In long mode the entry also says whether the page may be executed.
                if self.long || self.shadow[self.root].phys(self.mem.as_slice(), lin) != Some(phys & !0xfff) {
                    self.map_shadow(lin, phys, false, global);
                }
                let user = cpu.cpl() == 3;
                let key = self.key(phys, eip, user);
                match self.blocks.get(&key) {
                    Some(b) => {
                        self.stats.lookup_misses += 1;
                        if !self.verify || b.verified >= VERIFY_RUNS {
                            let va = b.va;
                            self.insert_lookup(key, va);
                        }
                    }
                    None if self.warmup() > 1 && !self.verify && self.heat.visit(key) < self.warmup() => {
                        self.stats.cold_blocks += 1;
                        return true;
                    }
                    None if self.long => self.translate_long(cpu, bus, eip, phys, user),
                    None => self.translate_block(cpu, bus, eip as u32, phys, user),
                }
            }
            Err(e) => {
                self.stats.page_faults += 1;
                self.store_state(cpu);
                let e = interp::translate_code(cpu, bus, lin).err().unwrap_or(e);
                let _ = interp::deliver_fault(cpu, bus, e);
                self.load_state(cpu);
                self.set_root(cpu);
            }
        }
        false
    }

    /// Handles a fault in translated code. Some(exit) means the CPU must leave
    /// translated code.
    fn on_fault<B: Bus>(&mut self, cpu: &mut Cpu, bus: &mut B) -> Option<interp::Exit> {
        let [esr, far, elr, _] = self.state().info;
        if self.audit && self.root != (cpu.cpl() == 3) as usize {
            eprintln!("AUDIT fault with root {} at cpl {} far {far:#x} elr {elr:#x}", self.root, cpu.cpl());
        }
        let ec = esr >> 26;
        assert!(ec == 0x25, "unhandled fault in translated code: ESR {esr:#x} FAR {far:#x} ELR {elr:#x}");
        let outside = if self.long && self.key_ctx == 0 { !translate::long::canonical(far) } else { far >> 32 != 0 };
        if outside {
            // An address that is not canonical, or that went past 4 GiB, where x86 wraps around.
            let eip = self
                .rip_at(elr)
                .unwrap_or_else(|| panic!("translated code faulted outside the x86 address space: FAR {far:#x} ELR {elr:#x} ESR {esr:#x}"));
            self.stats.wrapped_accesses += 1;
            if self.leave_window(elr) {
                return None;
            }
            self.deopt_at_fault(elr);
            return self.interpret_at_fault(cpu, bus, eip);
        }
        if esr & 0x3f == ALIGNMENT_FAULT {
            let eip = self.rip_at(elr).expect("fault outside any translated block");
            self.stats.split_locks += 1;
            self.deopt_at_fault(elr);
            return self.interpret_at_fault(cpu, bus, eip);
        }
        let write = esr & (1 << 6) != 0;
        let mut lin = far;
        if self.shadow[self.root].maps(self.mem.as_slice(), lin, write) {
            // FAR can name the start of an access that faulted on the following page.
            lin = (lin | 0xfff).wrapping_add(1);
            if !self.long {
                lin &= 0xffff_ffff;
            }
        }
        let cr2 = cpu.cr2;
        match interp::translate_global(cpu, bus, lin, write) {
            Ok((x86_phys, global)) => {
                let above_ram = x86_phys >= self.state().ram_size;
                let gart = if above_ram { bus.aperture_page(x86_phys) } else { None };
                let phys = gart.map_or(x86_phys, |p| p | (x86_phys & 0xfff));
                let page = phys & !0xfff;
                if bus.apic_page() == Some(page) && cpu.cpl() == 0 && lin == far {
                    let at = elr.wrapping_sub(self.space.va(0)) as usize;
                    let insn = u32::from_le_bytes(self.mem.as_slice()[at..at + 4].try_into().unwrap());
                    if let Some(access) = decode_access(insn) {
                        self.apic_access(bus, access, phys, global);
                        return None;
                    }
                    self.disarm_apic();
                }
                if write && self.is_code_page(page) {
                    if self.leave_window(elr) {
                        return None;
                    }
                    // The store may rewrite the running block, so finish it in the
                    // interpreter and continue from fresh translations.
                    let eip = self.rip_at(elr).expect("fault outside any translated block");
                    self.deopt_at_fault(elr);
                    if self.shared.smp() {
                        self.shared.code_written(page >> 12);
                        self.take_requests(true);
                    } else {
                        self.invalidate_code_page(page);
                    }
                    let leaf = self.map_shadow(lin, phys, write, global);
                    if self.long {
                        self.shadow[self.root].set_nx(self.mem.as_mut_slice(), leaf);
                    }
                    self.note_aperture_leaf(leaf, above_ram, gart.is_some());
                    self.tlbi_page(lin);
                    return self.interpret_at_fault(cpu, bus, eip);
                }
                let leaf = self.map_shadow(lin, phys, write, global);
                if self.long && probe_code(cpu, bus, lin).is_none() {
                    self.shadow[self.root].set_nx(self.mem.as_mut_slice(), leaf);
                }
                self.note_aperture_leaf(leaf, above_ram, gart.is_some());
                self.tlbi_page(lin);
                self.state().resume = resume::RETRY;
            }
            Err(_) => {
                // The first byte that faults and the kind of access are the instruction's to tell.
                cpu.cr2 = cr2;
                if self.leave_window(elr) {
                    return None;
                }
                self.stats.page_faults += 1;
                let eip = self.rip_at(elr).expect("fault outside any translated block");
                self.deopt_at_fault(elr);
                self.set_eip(eip);
                self.store_state(cpu);
                if self.long {
                    cpu.eflags &= !x86::cpu::flags::RF;
                }
                let Some(e) = interp::raised_by(cpu, bus) else {
                    // Another CPU mapped the page in the meantime.
                    self.take_written_code(bus);
                    return self.resume_after_interp(cpu, bus, interp::Exit::Continue);
                };
                if cpu.cr2 == far {
                    self.note_fault_site(elr, eip, write, e);
                }
                cpu.eip = eip;
                let exit = interp::deliver_fault(cpu, bus, e);
                return self.resume_after_interp(cpu, bus, exit);
            }
        }
        None
    }

    /// Runs the instruction at `eip` in the interpreter after a fault, once
    /// `deopt_at_fault` wrote back the block's x87 state, and resumes at the dispatcher.
    fn interpret_at_fault<B: Bus>(&mut self, cpu: &mut Cpu, bus: &mut B, eip: u64) -> Option<interp::Exit> {
        self.set_eip(eip);
        self.store_state(cpu);
        let e = self.step_interp(cpu, bus);
        self.resume_after_interp(cpu, bus, e)
    }

    fn resume_after_interp<B: Bus>(&mut self, cpu: &mut Cpu, bus: &mut B, e: interp::Exit) -> Option<interp::Exit> {
        if e != interp::Exit::Continue || cpu.halted || !supported(cpu) {
            return Some(e);
        }
        self.check_shadow(cpu, bus);
        self.load_state(cpu);
        self.set_root(cpu);
        self.state().irq = bus.intr() as u32;
        self.state().resume = resume::DISPATCH;
        None
    }

    /// Lets the runtime deliver the next page faults of the ARM access at `elr`,
    /// which raised `e` for the instruction at `eip`, unless x87, MMX or SSE
    /// state is newer in registers there, which only the host writes back.
    fn note_fault_site(&mut self, elr: u64, eip: u64, write: bool, e: interp::Exception) {
        use state::site;
        let extra = e.error.unwrap_or(0) & 2 & !((write as u32) << 1);
        let write_only_by_arm = write && e.error.unwrap_or(0) & 2 == 0;
        if e.vector != interp::vector::PF || write_only_by_arm || self.snap_at(elr).is_some() {
            return;
        }
        let eip = if self.block_at(elr).is_some_and(|(key, _)| self.moves(key)) { eip & 0xfff | site::ON_PAGE } else { eip };
        let word = ((elr - self.space.runtime_va()) / 4) as u32;
        let at = layout::FAULT_SITES + (word as usize & (layout::FAULT_SITE_ENTRIES - 1)) * site::BYTES;
        let entry = &mut self.mem.as_mut_slice()[at..at + site::BYTES];
        entry[site::WORD as usize..][..4].copy_from_slice(&word.to_le_bytes());
        entry[site::ERROR as usize..][..4].copy_from_slice(&extra.to_le_bytes());
        entry[site::EIP as usize..][..8].copy_from_slice(&eip.to_le_bytes());
    }

    fn note_aperture_leaf(&mut self, leaf: usize, above_ram: bool, direct: bool) {
        if above_ram {
            self.aperture_leaves[self.root].insert(leaf);
        }
        if direct {
            self.stats.aperture_fills += 1;
        }
    }

    /// Performs a faulting access to the APIC page from the syndrome and arms
    /// the in-VM TPR path for its linear page, which stays unmapped.
    fn apic_access<B: Bus>(&mut self, bus: &mut B, access: Access, phys: u32, global: bool) {
        let [_, far, elr, _] = self.state().info;
        let lin = far;
        for t in &mut self.shadow {
            t.unmap(self.mem.as_mut_slice(), lin);
        }
        self.tlbi_page(lin);
        self.apic = Some((phys & !0xfff, global));
        self.state().apic_global = global as u32;
        self.state().apic_va = lin & !0xfff | 1;

        self.stats.mmio_exits += 1;
        let Access { load, size, sign, rt: srt } = access;
        let reg_value = |j: &mut Self| match srt {
            0..18 => j.state().scratch[srt],
            31 => 0,
            _ => j.vcpu.reg(reg::X0 + srt as u32).expect("vCPU register read"),
        };
        if !load {
            let v = reg_value(self);
            match size {
                1 => bus.write8(phys, v as u8),
                2 => bus.write16(phys, v as u16),
                _ => bus.write32(phys, v as u32),
            }
        } else {
            let mut v = match size {
                1 => bus.read8(phys) as u64,
                2 => bus.read16(phys) as u64,
                _ => bus.read32(phys) as u64,
            };
            if sign {
                let shift = 64 - 8 * size;
                v = (((v << shift) as i64) >> shift) as u64;
            }
            match srt {
                0..18 => self.state().scratch[srt] = v,
                31 => {}
                _ => self.vcpu.set_reg(reg::X0 + srt as u32, v).expect("vCPU register write"),
            }
        }
        self.vcpu.set_sys_reg(sysreg::ELR_EL1, elr + 4).expect("ELR write");
        self.note_requests(bus);
        self.state().resume = resume::RETRY;
    }

    /// Interprets a REP string op that hit MMIO, or with `any` any instruction
    /// (SIMD accesses carry no syndrome). Some(Some(exit)): leave translated code.
    fn finish_in_interp<B: Bus>(&mut self, cpu: &mut Cpu, bus: &mut B, any: bool) -> hvf::Result<Option<Option<interp::Exit>>> {
        let pc = self.vcpu.reg(reg::PC)?;
        let Some(eip) = self.rip_at(pc) else { return Ok(None) };
        let Ok(phys) = interp::translate_code(&mut cpu.clone(), bus, eip) else { return Ok(None) };
        let size = if self.long { code_size(cpu) } else { CodeSize::Bits32 };
        let insn = x86::decode::decode_as::<()>(size, |i| Ok(bus.read8(phys.wrapping_add(i))));
        let Ok(insn) = insn else { return Ok(None) };
        let string = insn.rep != x86::decode::Rep::None && matches!(insn.op, 0xa4..=0xa7 | 0xaa..=0xaf);
        if !string && !any {
            return Ok(None);
        }
        if let Some(stub) = self.window_stub(pc) {
            self.vcpu.set_reg(reg::PC, stub)?;
            return Ok(Some(None));
        }
        if self.long {
            self.take_long_regs(eip)?;
        } else {
            self.take_regs(pc, eip as u32)?;
        }
        self.store_state(cpu);
        self.settle_port_data(bus);
        self.stats.interp_exits += 1;
        let e = self.step_interp(cpu, bus);
        if e != interp::Exit::Continue || cpu.halted || !supported(cpu) {
            return Ok(Some(Some(e)));
        }
        self.check_shadow(cpu, bus);
        self.load_state(cpu);
        self.set_root(cpu);
        self.state().irq = bus.intr() as u32;
        self.vcpu.set_reg(reg::CPSR, 0x3c5)?;
        self.vcpu.set_reg(reg::PC, self.space.va(self.entries.resume))?;
        Ok(Some(None))
    }

    /// Reads the guest state out of the vCPU's registers, which stopped at
    /// `pc` in the middle of a block.
    fn take_regs(&mut self, pc: u64, eip: u32) -> hvf::Result<()> {
        let mut regs = [0u32; 8];
        for (i, r) in regs.iter_mut().enumerate() {
            *r = self.vcpu.reg(reg::X0 + 19 + i as u32)? as u32;
        }
        let nzcv = (self.vcpu.reg(reg::CPSR)? & 0xf000_0000) as u32;
        let pf = self.vcpu.reg(reg::X0 + 27)? as u32;
        let af = self.vcpu.reg(reg::X0 + 18)? as u32;
        let icount = self.vcpu.reg(reg::X0 + 17)?;
        let fpsr = self.vcpu.reg(reg::FPSR)? as u32;
        self.vcpu.set_reg(reg::FPSR, 0)?;
        {
            let s = self.state();
            // As `store_guest`: x87 and 3DNow! code leaves flags in FPSR that MXCSR never shows.
            s.fpsr |= if s.x87_taint != 0 { s.fpsr_saved } else { fpsr };
            s.regs = regs;
            s.eip = eip;
            s.nzcv = nzcv;
            s.pf_result = pf;
            s.af_aux = af;
            s.icount = icount;
        }
        let xregs = [self.vcpu.reg(reg::X0 + 2)?, self.vcpu.reg(reg::X0 + 3)?, self.vcpu.reg(reg::X0 + 4)?];
        self.x87_deopt(pc, xregs)
    }

    /// Notes what a device access in the middle of a block raised. Firmware expects an SMI that it sends
    /// itself through the local APIC to come at once, so the block may not chain to the next one.
    fn note_requests<B: Bus>(&mut self, bus: &mut B) {
        self.state().irq = bus.intr() as u32;
        if bus.smi_due() {
            self.state().pending = 1;
        }
    }

    fn mmio<B: Bus>(&mut self, bus: &mut B, syndrome: u64, addr: u32) -> hvf::Result<()> {
        self.stats.mmio_exits += 1;
        let iss = syndrome & 0x1ff_ffff;
        assert!(iss & (1 << 24) != 0, "MMIO access without a valid syndrome at {addr:#x}");
        let size = 1u32 << ((iss >> 22) & 3);
        let sign = iss & (1 << 21) != 0;
        let srt = ((iss >> 16) & 31) as u32;
        let write = iss & (1 << 6) != 0;
        if write {
            let v = if srt == 31 { 0 } else { self.vcpu.reg(reg::X0 + srt)? };
            match size {
                1 => bus.write8(addr, v as u8),
                2 => bus.write16(addr, v as u16),
                4 => bus.write32(addr, v as u32),
                _ => {
                    bus.write32(addr, v as u32);
                    bus.write32(addr.wrapping_add(4), (v >> 32) as u32);
                }
            }
        } else {
            let mut v = match size {
                1 => bus.read8(addr) as u64,
                2 => bus.read16(addr) as u64,
                4 => bus.read32(addr) as u64,
                _ => bus.read32(addr) as u64 | (bus.read32(addr.wrapping_add(4)) as u64) << 32,
            };
            if sign && size < 8 {
                let shift = 64 - 8 * size;
                v = (((v << shift) as i64) >> shift) as u64;
            }
            if srt != 31 {
                self.vcpu.set_reg(reg::X0 + srt, v)?;
            }
        }
        let pc = self.vcpu.reg(reg::PC)?;
        self.vcpu.set_reg(reg::PC, pc + 4)
    }
}

impl Drop for Jit {
    fn drop(&mut self) {
        self.shared.unplug(self.cpu);
    }
}

/// Loads the x87 and MMX state.
fn load_fpu(s: &mut State, cpu: &Cpu, afp: bool) {
    let f = &cpu.fpu;
    let base = cpu.cr0 & (x86::cpu::cr0::TS | x86::cpu::cr0::EM) == 0 && f.sw & x86::fpu::sw::ES == 0;
    s.mm = std::array::from_fn(|i| f.mm(i));
    s.mmx_ok = base as u32;
    s.afp = afp as u32;
    s.mm_used = 0;
    s.fp64_valid = 0;
    s.fp80_stale = 0;
    s.fse = std::array::from_fn(|i| f.regs[i].se);
    s.fcw = f.cw as u32;
    s.fsw = f.sw as u32;
    s.ftags = f.tags as u32;
    s.x87_base = base as u32;
    s.x87_ok = state::x87_ok(base, f.cw) as u32;
    (s.fip, s.fdp) = (f.fip, f.fdp);
    (s.fop, s.fcs, s.fds) = (f.fop as u32, f.fcs as u32, f.fds as u32);
    s.fnote = 0;
    s.finit = 0;
    s.fdseg = 0;
}

fn store_fpu(s: &mut State, cpu: &mut Cpu) {
    let f = &mut cpu.fpu;
    for i in 0..8 {
        f.regs[i] = if s.fp80_stale & 1 << i != 0 {
            x86::fpu::F80::from_f64(f64::from_bits(s.fp64[i]))
        } else {
            x86::fpu::F80 { mant: s.mm[i], se: s.fse[i] }
        };
    }
    f.cw = s.fcw as u16;
    f.sw = s.fsw as u16;
    (f.fip, f.fcs, f.fop, f.fdp, f.fds) = (s.fip, s.fcs as u16, s.fop as u16, s.fdp, s.fds as u16);
    if std::mem::take(&mut s.finit) != 0 {
        (f.fip, f.fcs, f.fop, f.fdp, f.fds) = (0, 0, 0, 0, 0);
    }
    f.tags = s.ftags as u8;
    if s.fnote != 0 {
        f.fop = s.fnote as u16 & 0x7ff;
        f.fip = s.fip;
        f.fcs = cpu.segs[CS].selector;
    }
    if s.fdseg != 0 {
        f.fdp = s.fdp;
        f.fds = cpu.segs[(s.fdseg & 7) as usize].selector;
    }
    (s.fip, s.fcs, s.fop, s.fdp, s.fds) = (f.fip, f.fcs as u32, f.fop as u32, f.fdp, f.fds as u32);
    (s.fnote, s.fdseg) = (0, 0);
    let used = s.mm_used;
    for i in 0..8 {
        if used & 1 << i != 0 {
            cpu.fpu.set_mm(i, s.mm[i]);
        }
    }
    if used & 0x100 != 0 {
        cpu.fpu.enter_mmx();
    }
}

/// A load or store decoded from the ARM instruction that faulted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Access {
    load: bool,
    /// Bytes: 1, 2 or 4.
    size: u32,
    sign: bool,
    rt: usize,
}

/// Decodes the single-register, non-writeback integer loads and stores of up
/// to 32 bits that translated code makes to guest memory.
fn decode_access(insn: u32) -> Option<Access> {
    let size = 1u32 << (insn >> 30);
    let opc = (insn >> 22) & 3;
    let unsigned_imm = insn & 0x3f00_0000 == 0x3900_0000;
    let unscaled_or_reg = insn & 0x3f00_0000 == 0x3800_0000 && matches!(insn >> 10 & 3 | (insn >> 19 & 4), 0b000 | 0b110);
    if size > 4 || !(unsigned_imm || unscaled_or_reg) {
        return None;
    }
    Some(Access { load: opc != 0, size, sign: opc >= 2, rt: (insn & 31) as usize })
}

#[cfg(test)]
mod tests;
