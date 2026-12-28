pub mod flags {
    pub const CF: u32 = 1 << 0;
    pub const FIXED1: u32 = 1 << 1;
    pub const PF: u32 = 1 << 2;
    pub const AF: u32 = 1 << 4;
    pub const ZF: u32 = 1 << 6;
    pub const SF: u32 = 1 << 7;
    pub const TF: u32 = 1 << 8;
    pub const IF: u32 = 1 << 9;
    pub const DF: u32 = 1 << 10;
    pub const OF: u32 = 1 << 11;
    pub const IOPL: u32 = 3 << 12;
    pub const NT: u32 = 1 << 14;
    pub const RF: u32 = 1 << 16;
    pub const VM: u32 = 1 << 17;
    pub const AC: u32 = 1 << 18;
    pub const VIF: u32 = 1 << 19;
    pub const VIP: u32 = 1 << 20;
    pub const ID: u32 = 1 << 21;

    pub const ARITH: u32 = CF | PF | AF | ZF | SF | OF;
    pub const WRITABLE: u32 = ARITH | TF | IF | DF | IOPL | NT | RF | VM | AC | VIF | VIP | ID;
}

pub mod cr0 {
    pub const PE: u32 = 1 << 0;
    pub const MP: u32 = 1 << 1;
    pub const EM: u32 = 1 << 2;
    pub const TS: u32 = 1 << 3;
    pub const ET: u32 = 1 << 4;
    pub const NE: u32 = 1 << 5;
    pub const WP: u32 = 1 << 16;
    pub const AM: u32 = 1 << 18;
    pub const NW: u32 = 1 << 29;
    pub const CD: u32 = 1 << 30;
    pub const PG: u32 = 1 << 31;
}

pub mod cr4 {
    pub const VME: u32 = 1 << 0;
    pub const PVI: u32 = 1 << 1;
    pub const TSD: u32 = 1 << 2;
    pub const DE: u32 = 1 << 3;
    pub const PSE: u32 = 1 << 4;
    pub const PAE: u32 = 1 << 5;
    pub const MCE: u32 = 1 << 6;
    pub const PGE: u32 = 1 << 7;
    pub const PCE: u32 = 1 << 8;
    pub const OSFXSR: u32 = 1 << 9;
    pub const OSXMMEXCPT: u32 = 1 << 10;
}

pub mod mxcsr {
    pub const DAZ: u32 = 1 << 6;
    pub const MASK_SHIFT: u32 = 7;
    pub const RC_SHIFT: u32 = 13;
    pub const FZ: u32 = 1 << 15;
    pub const RESET: u32 = 0x1f80;
    /// Writable bits (MXCSR_MASK as reported by FXSAVE).
    pub const WRITABLE: u32 = 0xffff;
}

pub const EAX: usize = 0;
pub const ECX: usize = 1;
pub const EDX: usize = 2;
pub const EBX: usize = 3;
pub const ESP: usize = 4;
pub const EBP: usize = 5;
pub const ESI: usize = 6;
pub const EDI: usize = 7;

pub const ES: usize = 0;
pub const CS: usize = 1;
pub const SS: usize = 2;
pub const DS: usize = 3;
pub const FS: usize = 4;
pub const GS: usize = 5;

/// Hidden descriptor-cache part of a segment register.
///
/// `attr` holds descriptor bits 40..=55: the access byte in bits 0..=7 and the
/// AVL, L, D/B and G bits in bits 12..=15. Only FS and GS have a base above
/// 4 GiB, and TR and LDTR in long mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
#[derive(snapshot::Snap)]
pub struct Segment {
    pub selector: u16,
    pub attr: u16,
    pub limit: u32,
    pub base: u64,
}

pub mod attr {
    pub const ACCESSED: u16 = 1 << 0;
    pub const RW: u16 = 1 << 1;
    pub const DC: u16 = 1 << 2;
    pub const CODE: u16 = 1 << 3;
    pub const S: u16 = 1 << 4;
    pub const P: u16 = 1 << 7;
    /// 64-bit code, in long mode.
    pub const L: u16 = 1 << 13;
    pub const DB: u16 = 1 << 14;
    pub const G: u16 = 1 << 15;
}

impl Segment {
    pub const fn real(selector: u16) -> Self {
        Segment { selector, attr: attr::P | attr::S | attr::RW | attr::ACCESSED, base: (selector as u64) << 4, limit: 0xffff }
    }

    pub fn dpl(&self) -> u8 {
        ((self.attr >> 5) & 3) as u8
    }

    pub fn present(&self) -> bool {
        self.attr & attr::P != 0
    }

    pub fn big(&self) -> bool {
        self.attr & attr::DB != 0
    }

    pub fn is_code(&self) -> bool {
        self.attr & (attr::S | attr::CODE) == (attr::S | attr::CODE)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
#[derive(snapshot::Snap)]
pub struct DescriptorTable {
    pub base: u64,
    pub limit: u16,
}

/// Cached x86 page translation. `tag` is the linear page number plus one, so 0 is empty.
#[derive(Clone, Copy, Debug, Default, snapshot::Snap)]
pub struct TlbEntry {
    pub tag: u64,
    pub phys: u32,
    pub perms: u8,
}

pub mod tlb_perm {
    pub const USER_READ: u8 = 1;
    pub const USER_WRITE: u8 = 2;
    pub const SUPER_WRITE: u8 = 4;
    /// The mapping is global (PTE.G with CR4.PGE) and survives CR3 loads.
    pub const GLOBAL: u8 = 8;
    pub const NO_EXECUTE: u8 = 16;
}

/// What the most recent TLB flush covered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, snapshot::Snap)]
pub enum FlushKind {
    All,
    /// A CR3 load with CR4.PGE set: global mappings stay.
    NonGlobal,
    Page(u64),
}

pub const TLB_SIZE: usize = 1024;

/// How many 4 KiB pages from `lin` on an INVLPG of it drops. TLB entries do
/// not tell which of them came from a large page, so the start of one counts
/// as all of it.
pub fn invlpg_pages(lin: u64) -> u64 {
    match lin >> 12 {
        page if page.is_multiple_of(1024) => 1024,
        page if page.is_multiple_of(512) => 512,
        _ => 1,
    }
}

/// Software TLB for the interpreter. Like a hardware TLB it may hold stale
/// entries until CR3 is reloaded or INVLPG runs; write permission is only
/// cached once the Dirty bit is set.
#[derive(Clone, Debug, snapshot::Snap)]
pub struct Tlb {
    pub entries: Box<[TlbEntry; TLB_SIZE]>,
    /// Incremented by every flush, so other translation caches can follow.
    pub generation: u64,
    pub last_flush: FlushKind,
    #[snap(skip)]
    ops: TlbOps,
}

/// The flushes since the last `take_ops`, so a cache that follows the TLB
/// can skip a full flush after several INVLPGs or CR3 loads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TlbOps {
    pub count: u64,
    pub all: bool,
    pub nonglobal: bool,
    pub pages: Vec<u64>,
}

const TLB_OPS_PAGES: usize = 32;

impl Default for Tlb {
    fn default() -> Self {
        Tlb { entries: Box::new([TlbEntry::default(); TLB_SIZE]), generation: 0, last_flush: FlushKind::All, ops: TlbOps::default() }
    }
}

impl Tlb {
    pub fn take_ops(&mut self) -> TlbOps {
        std::mem::take(&mut self.ops)
    }

    fn record(&mut self, kind: FlushKind) {
        self.generation += 1;
        self.last_flush = kind;
        self.ops.count += 1;
        match kind {
            FlushKind::All => self.ops.all = true,
            FlushKind::NonGlobal => self.ops.nonglobal = true,
            FlushKind::Page(_) if self.ops.pages.len() == TLB_OPS_PAGES => self.ops.all = true,
            FlushKind::Page(lin) => self.ops.pages.push(lin),
        }
    }

    pub fn flush(&mut self) {
        self.entries.fill(TlbEntry::default());
        self.record(FlushKind::All);
    }

    pub fn flush_nonglobal(&mut self) {
        for e in self.entries.iter_mut() {
            if e.perms & tlb_perm::GLOBAL == 0 {
                *e = TlbEntry::default();
            }
        }
        self.record(FlushKind::NonGlobal);
    }

    pub fn flush_page(&mut self, lin: u64) {
        self.record(FlushKind::Page(lin & !0xfff));
        let page = lin >> 12;
        for page in page..page + invlpg_pages(lin) {
            let e = &mut self.entries[page as usize % TLB_SIZE];
            if e.tag == page + 1 {
                *e = TlbEntry::default();
            }
        }
    }
}

/// The memory line that MONITOR told the CPU to watch.
#[derive(Clone, Copy, Debug, Default, snapshot::Snap)]
pub struct Monitor {
    pub(crate) line: u32,
    /// What the line held at MONITOR. A write that leaves it as it was goes unnoticed.
    pub(crate) seen: [u32; 16],
    /// MWAIT asked that an interrupt end the wait even with IF clear.
    pub(crate) masked_interrupts: bool,
    polls: u32,
}

impl Monitor {
    pub(crate) fn new(line: u32, seen: [u32; 16]) -> Monitor {
        Monitor { line, seen, masked_interrupts: false, polls: 0 }
    }
}

#[derive(Clone, Debug)]
#[repr(C)]
#[derive(snapshot::Snap)]
pub struct Cpu {
    /// RAX to R15. Only the lower halves of the first eight exist outside long mode.
    pub regs: [u64; 16],
    /// RIP in 64-bit mode.
    pub eip: u64,
    pub eflags: u32,
    pub segs: [Segment; 6],
    pub ldtr: Segment,
    pub tr: Segment,
    pub gdtr: DescriptorTable,
    pub idtr: DescriptorTable,
    pub cr0: u32,
    pub cr2: u64,
    pub cr3: u64,
    pub cr4: u32,
    pub dr: [u64; 8],
    pub tsc: u64,
    /// With `tsc_mul` set, the TSC counts host clock ticks since `tsc_origin`,
    /// times `tsc_mul`, and `tsc` is the last value read: each read returns at
    /// least one more, since the host clock ticks only every ~117 guest cycles.
    pub tsc_origin: u64,
    pub tsc_mul: u64,
    pub sysenter_cs: u32,
    pub sysenter_esp: u32,
    pub sysenter_eip: u32,
    /// IA32_DEBUGCTL. Stored only: we record no branches and never trap on them.
    pub debugctl: u32,
    /// IA32_PAT. Stored only: we give every page the same memory type.
    pub pat: u64,
    pub msrs: crate::msr::Msrs,
    /// Revision of the microcode update firmware or the OS loaded, 0 for none.
    pub microcode: u32,
    pub halted: bool,
    /// Set from MONITOR until the CPU wakes up from MWAIT or executes HLT.
    pub monitor: Option<Monitor>,
    pub interrupt_shadow: bool,
    pub fpu: crate::fpu::Fpu,
    pub xmm: [u128; 16],
    pub mxcsr: u32,
    /// Level of the FERR# output. A waiting x87 instruction sets it, instead
    /// of raising #MF, when an unmasked x87 exception is pending and CR0.NE is
    /// clear. The board should assert IRQ13 while it is set (the PC/AT wiring
    /// of FERR#); FNCLEX, FNINIT, FLDENV, FRSTOR and FXRSTOR clear it once
    /// they leave no exception pending. The board may also clear it on a write
    /// to port 0xF0 (IGNNE#).
    pub ferr_pending: bool,
    pub tlb: Tlb,
    /// The CPU model CPUID and the model-specific registers describe. Not
    /// saved: it is part of the machine's configuration.
    #[snap(skip)]
    pub model: crate::cpuid::Model,
    /// The number CPUID gives this CPU.
    #[snap(skip)]
    pub apic_id: u8,
    /// Whether the TSC may repeat a value: CPUs that ran ahead of the host
    /// clock to avoid it would disagree with each other.
    #[snap(skip)]
    pub tsc_repeats: bool,
    /// Whether to sleep in the loop in which the Xbox's kernel waits for work, since it has no HLT.
    #[snap(skip)]
    pub halts_in_xbox_idle: bool,
    /// IA32_EFER.NXE: page table entries can forbid execution.
    pub no_execute: bool,
    /// IA32_EFER.LMA: long mode, whose code is 64-bit or compatible by CS.L.
    pub long_mode: bool,
    /// What SWAPGS exchanges GS's base with.
    pub kernel_gs_base: u64,
    /// In system management mode.
    pub smm: bool,
    /// SMRAM base; a hardware reset sets it, firmware may relocate it.
    pub smbase: u32,
}

impl Default for Cpu {
    fn default() -> Self {
        Self::new()
    }
}

impl Cpu {
    pub fn new() -> Self {
        let mut cpu = Cpu {
            regs: [0; 16],
            eip: 0,
            eflags: 0,
            segs: [Segment::default(); 6],
            ldtr: Segment::default(),
            tr: Segment::default(),
            gdtr: DescriptorTable::default(),
            idtr: DescriptorTable::default(),
            cr0: 0,
            cr2: 0,
            cr3: 0,
            cr4: 0,
            dr: [0; 8],
            tsc: 0,
            tsc_origin: 0,
            tsc_mul: 0,
            sysenter_cs: 0,
            sysenter_esp: 0,
            sysenter_eip: 0,
            debugctl: 0,
            microcode: 0,
            pat: crate::cpuid::PAT_RESET,
            msrs: crate::msr::Msrs::default(),
            halted: false,
            monitor: None,
            interrupt_shadow: false,
            fpu: crate::fpu::Fpu::default(),
            xmm: [0; 16],
            mxcsr: 0,
            ferr_pending: false,
            tlb: Tlb::default(),
            model: crate::cpuid::Model::default(),
            apic_id: 0,
            tsc_repeats: false,
            halts_in_xbox_idle: false,
            no_execute: false,
            long_mode: false,
            kernel_gs_base: 0,
            smm: false,
            smbase: crate::smm::SMBASE_RESET,
        };
        cpu.reset();
        cpu
    }

    /// How long a halted CPU may sleep before `step` has to see whether
    /// another CPU wrote the line that it monitors. Longer and longer, so that
    /// a quick answer is noticed quickly and an idle CPU costs little.
    pub fn monitor_wait(&mut self) -> std::time::Duration {
        const STEPS: u32 = 8;
        let Some(m) = &mut self.monitor else { return std::time::Duration::MAX };
        m.polls += 1;
        std::time::Duration::from_micros(10 << (m.polls / STEPS).min(5))
    }

    /// Puts the CPU in its power-on state (Intel SDM vol. 3, table 10-1).
    pub fn reset(&mut self) {
        self.regs = [0; 16];
        self.regs[EDX] = self.model.signature() as u64;
        self.eip = 0xfff0;
        self.eflags = flags::FIXED1;
        for seg in &mut self.segs {
            *seg = Segment::real(0);
        }
        self.segs[CS] =
            Segment { selector: 0xf000, attr: attr::P | attr::S | attr::CODE | attr::RW | attr::ACCESSED, base: 0xffff_0000, limit: 0xffff };
        self.ldtr = Segment { attr: attr::P | 2, limit: 0xffff, ..Default::default() };
        self.tr = Segment { attr: attr::P | 11, limit: 0xffff, ..Default::default() };
        self.gdtr = DescriptorTable { base: 0, limit: 0xffff };
        self.idtr = DescriptorTable { base: 0, limit: 0xffff };
        self.cr0 = cr0::ET | cr0::NW | cr0::CD;
        self.cr2 = 0;
        self.cr3 = 0;
        self.cr4 = 0;
        self.dr = [0, 0, 0, 0, 0, 0, 0xffff_0ff0, 0x400];
        self.pat = crate::cpuid::PAT_RESET;
        self.msrs = crate::msr::Msrs::default();
        self.microcode = 0;
        self.write_tsc(0);
        self.halted = false;
        self.monitor = None;
        self.interrupt_shadow = false;
        self.tlb.flush();
        self.fpu = crate::fpu::Fpu::default();
        self.xmm = [0; 16];
        self.mxcsr = mxcsr::RESET;
        self.ferr_pending = false;
        self.no_execute = false;
        self.long_mode = false;
        self.kernel_gs_base = 0;
        self.smm = false;
        self.smbase = crate::smm::SMBASE_RESET;
    }

    /// Does what an INIT message does: a reset that leaves the FPU, the
    /// time-stamp counter and the model-specific registers alone.
    pub fn init(&mut self) {
        let old = self.clone();
        self.reset();
        self.cr0 |= old.cr0 & (cr0::CD | cr0::NW);
        self.cr0 &= old.cr0 | !(cr0::CD | cr0::NW);
        self.pat = old.pat;
        self.msrs = old.msrs;
        self.microcode = old.microcode;
        (self.tsc, self.tsc_origin) = (old.tsc, old.tsc_origin);
        self.fpu = old.fpu;
        self.xmm = old.xmm;
        self.mxcsr = old.mxcsr;
        self.smbase = old.smbase;
    }

    /// Starts at the first byte of the page `base`, as a STARTUP message says.
    pub fn start_at(&mut self, base: u32) {
        self.segs[CS].selector = (base >> 4) as u16;
        self.segs[CS].base = base as u64;
        self.eip = 0;
    }

    /// Runs the TSC from the host clock at about the model's clock rate.
    pub fn start_host_tsc(&mut self) {
        let ticks_per_sec = 1e9 * TIMEBASE.denom as f64 / TIMEBASE.numer as f64;
        self.tsc_mul = (self.model.tsc_hz() / ticks_per_sec).round().max(1.0) as u64;
        self.write_tsc(0);
    }

    pub fn read_tsc(&mut self) -> u64 {
        if self.tsc_mul != 0 {
            self.tsc = self.peek_tsc().max(self.tsc + !self.tsc_repeats as u64);
        }
        self.tsc
    }

    /// The TSC without advancing it, for snapshots.
    pub fn peek_tsc(&self) -> u64 {
        if self.tsc_mul == 0 {
            return self.tsc;
        }
        host_ticks().wrapping_sub(self.tsc_origin).wrapping_mul(self.tsc_mul).max(self.tsc)
    }

    pub fn write_tsc(&mut self, v: u64) {
        self.tsc = v;
        if let Some(ticks) = v.checked_div(self.tsc_mul) {
            self.tsc_origin = host_ticks().wrapping_sub(ticks);
        }
    }

    pub fn protected_mode(&self) -> bool {
        self.cr0 & cr0::PE != 0
    }

    pub fn v86_mode(&self) -> bool {
        self.eflags & flags::VM != 0
    }

    /// Whether the CPU runs 64-bit code.
    pub fn code64(&self) -> bool {
        self.long_mode && self.segs[CS].attr & attr::L != 0
    }

    pub fn cpl(&self) -> u8 {
        if !self.protected_mode() {
            0
        } else if self.v86_mode() {
            3
        } else {
            // The hidden SS.DPL, not CS.RPL: right after CR0.PE is set, CS still holds
            // a real-mode selector whose low bits mean nothing.
            self.segs[SS].dpl()
        }
    }

    pub fn iopl(&self) -> u8 {
        ((self.eflags >> 12) & 3) as u8
    }

    pub fn flag(&self, f: u32) -> bool {
        self.eflags & f != 0
    }

    pub fn set_flag(&mut self, f: u32, on: bool) {
        if on {
            self.eflags |= f;
        } else {
            self.eflags &= !f;
        }
    }

    pub fn reg8(&self, r: usize) -> u8 {
        let v = self.regs[r & 3];
        if r < 4 { v as u8 } else { (v >> 8) as u8 }
    }

    pub fn set_reg8(&mut self, r: usize, v: u8) {
        let slot = &mut self.regs[r & 3];
        if r < 4 {
            *slot = (*slot & !0xff) | v as u64;
        } else {
            *slot = (*slot & !0xff00) | (v as u64) << 8;
        }
    }

    /// EAX to EDI.
    pub fn regs32(&self) -> [u32; 8] {
        std::array::from_fn(|i| self.regs[i] as u32)
    }

    pub fn set_regs32(&mut self, regs: [u32; 8]) {
        for (slot, v) in self.regs.iter_mut().zip(regs) {
            *slot = v as u64;
        }
    }

    pub fn reg16(&self, r: usize) -> u16 {
        self.regs[r] as u16
    }

    pub fn set_reg16(&mut self, r: usize, v: u16) {
        self.regs[r] = (self.regs[r] & !0xffff) | v as u64;
    }
}

#[repr(C)]
struct Timebase {
    numer: u32,
    denom: u32,
}

unsafe extern "C" {
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut Timebase) -> i32;
}

static TIMEBASE: std::sync::LazyLock<Timebase> = std::sync::LazyLock::new(|| {
    let mut t = Timebase { numer: 0, denom: 0 };
    unsafe { mach_timebase_info(&mut t) };
    t
});

/// Nanoseconds per host tick, as the fraction (numer, denom).
pub fn host_timebase() -> (u32, u32) {
    (TIMEBASE.numer, TIMEBASE.denom)
}

/// The host's monotonic tick counter, which a Hypervisor.framework guest
/// reads as CNTVCT_EL0 when the vCPU's virtual timer offset is 0.
pub fn host_ticks() -> u64 {
    unsafe { mach_absolute_time() }
}
