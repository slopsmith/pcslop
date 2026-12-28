//! The block of memory shared between the host and the runtime in the VM.

use std::mem::offset_of;

use x86::bus::ApicImage;

use crate::layout::SPACES;

/// Two sectors of a CD.
pub const PORT_DATA_LEN: usize = 4096;

/// The smallest instruction cache line of an ARM64 Mac.
pub const IC_LINE: usize = 64;
/// More lines than this make the runtime invalidate the whole instruction cache.
pub const IC_LINES_MAX: usize = 64;

/// `State::port_key` for accesses of `size` bytes to `port`.
pub fn port_key(port: u16, size: u8) -> u32 {
    u32::from(port) | u32::from(size) << 16
}

/// Exit reasons the runtime stores in `State::reason`.
pub mod reason {
    /// Exit to translate the block at `State::eip`.
    pub const MISS: u32 = 1;
    /// Exit to run the instruction at `State::eip` in the interpreter.
    pub const INTERP: u32 = 2;
    /// Exit requested by the host through `State::pending`.
    pub const PENDING: u32 = 3;
    /// Exit for a synchronous exception in the VM; `State::info` holds ESR, FAR, ELR, SPSR.
    pub const FAULT: u32 = 4;
    /// Exit for an exception the runtime cannot handle; `State::info` as for `FAULT`.
    pub const UNEXPECTED: u32 = 5;
    /// The code bytes of the block at `State::eip` changed; drop it and dispatch again.
    pub const STALE: u32 = 6;
}

/// Maintenance the runtime performs before continuing (`State::ctl`).
pub mod ctl {
    pub const TLBI_ALL: u32 = 1;
    pub const IC_IALLU: u32 = 2;
    pub const TLBI_PAGE: u32 = 4;
    /// Invalidate the I-cache lines in `State::ic_lines`.
    pub const IC_LINES: u32 = 8;
}

/// Bits of `State::walk_flags`.
pub mod walk {
    pub const PSE: u32 = 1;
    pub const PGE: u32 = 2;
    pub const WP: u32 = 4;
    /// Paging is on, so the in-VM fill may run.
    pub const ON: u32 = 8;
    /// The x86 page tables have the three PAE levels.
    pub const PAE: u32 = 16;
    /// Bit 63 of a PAE entry forbids execution, and is not reserved.
    pub const NX: u32 = 32;
}

/// Bits in the third word of a fill log entry, next to the physical page.
pub mod fill {
    pub const WRITABLE: u32 = 1;
    pub const GLOBAL: u32 = 2;
    pub const BIG: u32 = 4;
    /// Filled in the CPL 3 tree.
    pub const USER: u32 = 8;
}

/// Offsets in an entry of `layout::FAULT_SITES`.
pub mod site {
    /// The faulting ARM instruction's offset in the runtime region, in words.
    pub const WORD: i32 = 0;
    /// Bits to add to the error code: a read-modify-write is a write to x86,
    /// also when its load faults.
    pub const ERROR: i32 = 4;
    /// The x86 instruction's address, or with `ON_PAGE` its offset from `runtime::CODE_PAGE`.
    pub const EIP: i32 = 8;
    pub const ON_PAGE: u64 = 1 << 32;
    pub const BYTES: usize = 16;
}

/// `State::key_ctx` of code whose data segments are not flat: 32-bit protected
/// mode with a stack that uses ESP and a CS base of 0. Its EIPs are linear
/// addresses, so its epochs are flat code's with `WINDOW_EPOCH` set and it can
/// follow flat code inside the VM.
pub const WINDOW: u64 = 1 << 63 | 2 << 53;
pub const WINDOW_EPOCH: u32 = 1 << 28;

pub const NO_CR3: u32 = u32::MAX;
pub const NO_EPOCH: u32 = u32::MAX;

/// The head of a region: one address space's shadow leaves in 2 MiB, with the
/// x86 entries they came from. All u32 up to the bitmap.
pub mod region {
    pub const BYTES: usize = 128;
    /// Where the table goes into the shadow tree, as a runtime-region offset.
    pub const SLOT: i32 = 0;
    pub const COUNT: i32 = 4;
    /// The physical address of the PDE and its low half, or 0 as long as only
    /// the host has made leaves here.
    pub const PDE_AT: i32 = 8;
    pub const PDE: i32 = 12;
    /// The physical address of the first PTE, or 0 for a large page.
    pub const PTES: i32 = 16;
    /// Whether the host has made a leaf, whose value is `HOST_VALUE`.
    pub const HOST: i32 = 20;
    /// The first linear page.
    pub const PAGE: i32 = 24;
    /// The leaves in use, a bit for each.
    pub const BITMAP: i32 = 64;

    /// What the shadow tree has while the table is away. Not a valid descriptor.
    pub const AWAY: u64 = 2;
    /// A recorded entry has bit 0 set.
    pub const HOST_VALUE: u64 = 0;
}

/// How the runtime continues after a FAULT exit (`State::resume`).
pub mod resume {
    /// Re-execute the faulting ARM instruction.
    pub const RETRY: u32 = 0;
    /// Abandon the block and dispatch at `State::eip`.
    pub const DISPATCH: u32 = 1;
}

#[repr(C)]
#[derive(Debug)]
pub struct State {
    /// EAX..EDI, in x86 encoding order.
    pub regs: [u32; 8],
    pub eip: u32,
    /// ARM NZCV as read by MRS: N, Z and V are x86 SF, ZF and OF; C is the inverse of CF.
    pub nzcv: u32,
    /// Value whose low byte decides PF.
    pub pf_result: u32,
    /// Value whose bit 4 is AF.
    pub af_aux: u32,
    pub reason: u32,
    pub ctl: u32,
    pub resume: u32,
    pub pending: u32,
    /// Set by the host while the interrupt controller has a request; the
    /// dispatcher exits on it once IF is set.
    pub irq: u32,
    /// x86 IF (0 or 1), so CLI and STI need no exit.
    pub if_flag: u32,
    /// x86 DF (0 or 1).
    pub df: u32,
    /// 1 while running CPL 3 code; part of the block lookup key.
    pub user: u32,
    pub fs_base: u32,
    /// Current CS selector, so a RETF to the same segment needs no exit.
    pub cs_sel: u32,
    pub gs_base: u32,
    /// EFLAGS without the arithmetic flags, IF and DF; POPF exits if it would change them.
    pub eflags_rest: u32,
    pub tlbi_page: u64,
    pub lookup: u64,
    /// `layout::VLOOKUP` and the epoch its entries must carry to be valid; the
    /// host bumps it whenever a mapping or a block they could name goes away.
    pub vlookup: u64,
    pub vepoch: u32,
    /// Byte offset of the newest entry in `layout::RSTACK`.
    pub rs_top: u32,
    /// Like `vepoch`, for entries naming code on x86-global pages.
    pub gepoch: u32,
    /// In long mode, entries used in each tree's list in `layout::NONGLOBAL`;
    /// past `NONGLOBAL_ENTRIES` some went untracked and only a full flush
    /// clears them.
    pub ng_count: [u32; 2],
    /// MOV CR3s translated code did since the host last looked.
    pub cr3_switched: u32,
    /// INVLPGs translated code did since the host last looked.
    pub invlpgs: u32,
    /// x86 instructions retired by translated code.
    pub icount: u64,
    /// When non-zero, counts dispatches down and exits with PENDING at zero.
    pub budget: u32,
    /// ESR, FAR, ELR, SPSR for FAULT exits.
    pub info: [u64; 4],
    /// x0..x17 saved across FAULT exits.
    pub scratch: [u64; 18],
    /// x0..x2 saved by `Entries::flush`.
    pub flush_saved: [u64; 3],
    pub ic_count: u32,
    /// Virtual address of the root of the shadow tree TTBR0 points at.
    pub shadow_root: u64,
    /// CR3 page-directory address, for the in-VM fill.
    pub walk_cr3: u32,
    /// `walk` bits: what the in-VM fill may assume about x86 paging.
    pub walk_flags: u32,
    pub ram_size: u32,
    /// Entries in `layout::FILL_LOG` the host has not taken in yet.
    pub fill_count: u32,
    /// MMX registers (the x87 significands), and whether MMX instructions may
    /// run here: CR0.EM and CR0.TS clear, no x87 exception pending.
    pub mm: [u64; 8],
    /// Each physical x87 register as an f64, valid where `fp64_valid` has its
    /// bit: translated code keeps these beside the 80-bit values so a block
    /// can take up its predecessor's registers without converting them.
    pub fp64: [u64; 8],
    pub fp64_valid: u32,
    /// Bit p: register p's value is only in `fp64`; its 80-bit copy is stale.
    pub fp80_stale: u32,
    /// Set once x87 code ran since SSE code or the last entry: FPSR then holds
    /// x87 flags, and `fpsr_saved` the MXCSR flags gathered before them.
    pub x87_taint: u32,
    pub fpsr_saved: u32,
    /// How FPCR is set up: 0 for SSE code (MXCSR), 1 for x87 code under the
    /// current FCW, 2 for x87 code under an FCW that FLDCW has since replaced,
    /// 3 for 3DNow! code.
    pub fpcr_x87: u32,
    /// FPCR's RMode, FZ and FIZ bits as last written, so code that wants
    /// them need not read FPCR.
    pub fpcr_mode: u32,
    pub mmx_ok: u32,
    /// 1 when FPCR.AH took, which gives NaNs and MIN/MAX their x86 meaning.
    pub afp: u32,
    /// Bit n: MM n was written; bit 8: an MMX instruction ran.
    pub mm_used: u32,
    /// Sign and exponent of each physical x87 register; `mm` holds the significands.
    pub fse: [u16; 8],
    pub fcw: u32,
    pub fsw: u32,
    /// Bit n: physical x87 register n is not empty.
    pub ftags: u32,
    /// CR0.EM and CR0.TS clear and no x87 exception pending.
    pub x87_base: u32,
    /// `x87_base`, all x87 exceptions masked and precision 53 or 64 bits:
    /// translated x87 code may run.
    pub x87_ok: u32,
    pub fip: u64,
    pub fdp: u64,
    pub fop: u32,
    pub fcs: u32,
    pub fds: u32,
    /// FOP of the last x87 instruction translated code ran, with bit 31 set; 0 if none.
    pub fnote: u32,
    /// 0x100 plus the segment register index of FDS once translated code set FDP; 0 if not.
    pub fdseg: u32,
    /// Set by a translated FNINIT: FIP, FCS, FOP, FDP and FDS are zero unless
    /// `fnote` or `fdseg` name newer ones.
    pub finit: u32,
    /// 1 when SSE instructions may run: CR0.TS and CR0.EM clear, CR4.OSFXSR set.
    pub sse_ok: u32,
    pub xmm: [u128; 8],
    pub mxcsr: u32,
    /// `sse_ok`, all SIMD exceptions masked and FPCR set up for MXCSR: SSE
    /// arithmetic may run on the A64 FPU.
    pub sse_fp_ok: u32,
    /// FPSR exception flags gathered at each exit from the VM.
    pub fpsr: u32,
    pub ds_sel: u32,
    /// SS; translated SYSENTER and SYSEXIT keep it at CS + 8.
    pub ss_sel: u32,
    pub es_sel: u32,
    pub fs_sel: u32,
    pub gs_sel: u32,
    pub gdt_base: u32,
    pub gdt_limit: u32,
    pub sysenter_cs: u32,
    pub sysenter_esp: u32,
    pub sysenter_eip: u32,
    pub cr0: u32,
    pub cr2: u32,
    pub cr3: u32,
    pub cr4: u32,
    /// TTBR0 value and root VA of the CPL 0 and CPL 3 shadow trees, so
    /// SYSENTER and SYSEXIT switch trees without an exit.
    pub ttbr0: [u64; 2],
    pub roots: [u64; 2],
    /// The TSC is (CNTVCT_EL0 - tsc_origin) * tsc_mul, but at least
    /// tsc_last + 1, as in `Cpu::read_tsc`, or tsc_last with several CPUs.
    pub tsc_origin: u64,
    pub tsc_mul: u64,
    pub tsc_last: u64,
    /// The ACPI PM timer, as `Board::pm_timer`: the count is
    /// umulh(CNTVCT_EL0, pm_mul) + pm_add, read at port `pm_port`
    /// (u32::MAX when there is none).
    pub pm_mul: u64,
    pub pm_add: u64,
    pub pm_port: u32,
    /// The bits that the count has.
    pub pm_mask: u32,
    pub dr: [u32; 8],
    /// Set by translated code after LLDT loaded the null selector in `ldtr_sel`.
    pub ldtr_nulled: u32,
    pub ldtr_sel: u32,
    pub tr_sel: u32,
    /// The linear page that maps the local APIC, plus 1, or 0. The fault
    /// handler serves 32-bit TPR accesses on it from `tpr` at CPL 0.
    pub apic_va: u64,
    /// Whether the x86 mapping of `apic_va` is global.
    pub apic_global: u32,
    /// An EOI the fault handler took, which the local APIC has not seen yet.
    pub apic_eoi: u32,
    pub tpr: u32,
    /// A TPR write below this priority class lets a held-back interrupt
    /// through, so it sets `pending`.
    pub tpr_threshold: u32,
    pub tpr_fast: u64,
    /// SYSENTERs translated code ran.
    pub syscalls: u64,
    /// CS base, which the dispatcher adds to EIP to find the code's linear address.
    pub cs_base: u32,
    /// ORed into block lookup keys: zero for flat code, or what else segmented
    /// code was translated for (see `seg_key`).
    pub key_ctx: u64,
    /// Bases of ES, CS, SS and DS for segmented code; FS and GS use `fs_base` and `gs_base`.
    pub seg_base: [u32; 4],
    /// Per segment register, the lowest offset an access may start at, and
    /// the end its last byte must stay below for reads and for writes (0 when
    /// such accesses always fault).
    pub seg_lo: [u64; 6],
    pub seg_rlim: [u64; 6],
    pub seg_wlim: [u64; 6],
    /// The descriptor each segment register was loaded from in the VM, 0 for null.
    pub seg_desc: [u64; 6],
    /// Bit n: translated code loaded segment register n since the host last looked.
    pub seg_loaded: u32,
    pub ldt_base: u32,
    /// LDT limit, or 0 with no usable LDT, so every LDT selector goes to the interpreter.
    pub ldt_limit: u32,
    /// The current segmented context's epoch key without its CS base.
    pub ekey_mode: u64,
    /// IDTR, for interrupts in real mode.
    pub idt_base: u32,
    pub idt_limit: u32,
    /// Added to a `layout::CTX_TABLE` index to give the context's epoch.
    pub seg_gen: u32,
    /// Whether the runtime may deliver page faults itself: with a TSS and an
    /// IDT that have what it reads, and nobody who wants to see each fault.
    pub pf_in_vm: u32,
    pub tss_base: u32,
    /// Page faults the runtime delivered.
    pub pf_delivered: u64,
    /// The port whose data `port_data` holds, with the size of an access from
    /// bit 16 up, or 0. The next access takes the bytes at `port_at`.
    pub port_key: u32,
    pub port_at: u32,
    pub port_end: u32,
    pub port_data: [u8; PORT_DATA_LEN],
    pub long: Long,
    pub ic_lines: [u64; IC_LINES_MAX],
    /// The last epoch flat code got; `vepoch` may be an older one, of an
    /// address space that came back.
    pub epoch_next: u32,
    /// The address space the CPU is in, of `layout::SPACES`, and the next to give up.
    pub space: u32,
    pub space_next: u32,
    /// `walk_cr3` of each address space, or `NO_CR3`.
    pub space_cr3: [u32; SPACES],
    /// For those the CPU is not in, `vepoch` when it left, or `NO_EPOCH`, and `code_gen`.
    pub space_epoch: [u32; SPACES],
    pub space_code_gen: [u32; SPACES],
    /// Leaves that CR3 loads have checked, see `layout::MAX_CHECKED`.
    pub space_checked: [u32; SPACES],
    /// How many regions each has in each tree.
    pub space_count: [[u32; 2]; SPACES],
    /// Leaves that were still good when the CPU came back to their address space.
    pub leaves_kept: u64,
    /// Goes up whenever a page becomes code.
    pub code_gen: u32,
    pub regions_free: u32,
    /// A fill found that the directory entry of its region has changed.
    pub region_stale: u32,
    /// Whether a CR3 load has dropped a leaf.
    pub regions_gone: u32,
    /// The table descriptor of region 0.
    pub region_desc: u64,
    /// Registers saved in a CR3 load or a fill.
    pub cr3_saved: [u64; 3],
    pub apic: ApicImage,
}

/// The state of a CPU in long mode, beside the fields of `State` that both
/// share: flags, `user`, `icount`, `if_flag`, `df`, `eflags_rest`, `mxcsr`,
/// the TSC, the TPR and what the dispatcher and the fill handler use.
#[repr(C, align(16))]
#[derive(Debug)]
pub struct Long {
    pub regs: [u64; 16],
    pub rip: u64,
    /// What the dispatcher XORs a RIP with to get its tag, for code on pages
    /// that are not global and on those that are (see `runtime::long`).
    pub tag_v: u64,
    pub tag_g: u64,
    /// The bits of a block's key that say how it was translated.
    pub key_mode: u64,
    pub fs_base: u64,
    pub gs_base: u64,
    pub kernel_gs: u64,
    pub lstar: u64,
    pub sfmask: u64,
    /// Virtual address of the current tree's `layout::LONG_TOP`, and of both.
    pub top: u64,
    pub tops: [u64; 2],
    pub ttbr0: [u64; 2],
    pub ttbr1: [u64; 2],
    pub cr: [u64; 5],
    /// Whether SYSCALL and SYSRET may run here: EFER.SCE is set and LSTAR is canonical.
    pub syscall_ok: u32,
    pub sse_ok: u32,
    pub sse_fp_ok: u32,
    /// One of `switched` below, when CS and SS are for the host to load.
    pub switched: u32,
    /// The selectors SYSCALL and SYSRET put into CS and SS.
    pub sys_sels: [[u32; 2]; 2],
    /// CS and SS << 16 of the user code that IRETQ may go to, or 0, and their
    /// descriptors when the interpreter last did so.
    pub iret_sels: u32,
    pub iret_descs: [u64; 2],
    pub gdt: u64,
    /// R8..R15 and, below, XMM12..15 while x87 code has their registers.
    pub kept: [u64; 8],
    pub xmm: [u128; 16],
    pub kept_v: [u128; 4],
    pub idt: u64,
    pub tss: u64,
}

pub mod long {
    use super::{Long, State};
    use std::mem::offset_of;

    pub const AT: usize = offset_of!(State, long);
    pub const REGS: usize = AT + offset_of!(Long, regs);
    pub const RIP: usize = AT + offset_of!(Long, rip);
    pub const TAG_V: usize = AT + offset_of!(Long, tag_v);
    pub const TAG_G: usize = AT + offset_of!(Long, tag_g);
    pub const KEY_MODE: usize = AT + offset_of!(Long, key_mode);
    pub const FS_BASE: usize = AT + offset_of!(Long, fs_base);
    pub const GS_BASE: usize = AT + offset_of!(Long, gs_base);
    pub const KERNEL_GS: usize = AT + offset_of!(Long, kernel_gs);
    pub const LSTAR: usize = AT + offset_of!(Long, lstar);
    pub const SFMASK: usize = AT + offset_of!(Long, sfmask);
    pub const TOP: usize = AT + offset_of!(Long, top);
    pub const TOPS: usize = AT + offset_of!(Long, tops);
    pub const TTBR0: usize = AT + offset_of!(Long, ttbr0);
    pub const TTBR1: usize = AT + offset_of!(Long, ttbr1);
    pub const CR: usize = AT + offset_of!(Long, cr);
    pub const SYSCALL_OK: usize = AT + offset_of!(Long, syscall_ok);
    pub const SSE_OK: usize = AT + offset_of!(Long, sse_ok);
    pub const SSE_FP_OK: usize = AT + offset_of!(Long, sse_fp_ok);
    pub const SWITCHED: usize = AT + offset_of!(Long, switched);
    pub const SYS_SELS: usize = AT + offset_of!(Long, sys_sels);
    pub const IRET_SELS: usize = AT + offset_of!(Long, iret_sels);
    pub const IRET_DESCS: usize = AT + offset_of!(Long, iret_descs);
    pub const GDT: usize = AT + offset_of!(Long, gdt);
    pub const XMM: usize = AT + offset_of!(Long, xmm);
    pub const KEPT: usize = AT + offset_of!(Long, kept);
    pub const KEPT_V: usize = AT + offset_of!(Long, kept_v);
    pub const IDT: usize = AT + offset_of!(Long, idt);
    pub const TSS: usize = AT + offset_of!(Long, tss);
}

/// How CS and SS changed inside the VM.
pub mod switched {
    pub const SYSCALL: u32 = 1;
    pub const IRETQ: u32 = 2;
    /// A page fault from CPL 3, which leaves SS null.
    pub const FAULT: u32 = 3;
}

pub const REGS: usize = offset_of!(State, regs);
pub const EIP: usize = offset_of!(State, eip);
pub const NZCV: usize = offset_of!(State, nzcv);
pub const PF_RESULT: usize = offset_of!(State, pf_result);
pub const AF_AUX: usize = offset_of!(State, af_aux);
pub const REASON: usize = offset_of!(State, reason);
pub const CTL: usize = offset_of!(State, ctl);
pub const RESUME: usize = offset_of!(State, resume);
pub const PENDING: usize = offset_of!(State, pending);
pub const IRQ: usize = offset_of!(State, irq);
pub const IF_FLAG: usize = offset_of!(State, if_flag);
pub const DF: usize = offset_of!(State, df);
pub const USER: usize = offset_of!(State, user);
pub const CS_SEL: usize = offset_of!(State, cs_sel);
pub const FS_BASE: usize = offset_of!(State, fs_base);
pub const GS_BASE: usize = offset_of!(State, gs_base);
pub const EFLAGS_REST: usize = offset_of!(State, eflags_rest);
pub const TLBI_PAGE: usize = offset_of!(State, tlbi_page);
pub const LOOKUP: usize = offset_of!(State, lookup);
pub const VLOOKUP: usize = offset_of!(State, vlookup);
pub const VEPOCH: usize = offset_of!(State, vepoch);
pub const RS_TOP: usize = offset_of!(State, rs_top);
pub const GEPOCH: usize = offset_of!(State, gepoch);
pub const EPOCH_NEXT: usize = offset_of!(State, epoch_next);
pub const NG_COUNT: usize = offset_of!(State, ng_count);
pub const SPACE: usize = offset_of!(State, space);
pub const SPACE_NEXT: usize = offset_of!(State, space_next);
pub const SPACE_CR3: usize = offset_of!(State, space_cr3);
pub const SPACE_EPOCH: usize = offset_of!(State, space_epoch);
pub const SPACE_COUNT: usize = offset_of!(State, space_count);
pub const SPACE_CHECKED: usize = offset_of!(State, space_checked);
pub const SPACE_CODE_GEN: usize = offset_of!(State, space_code_gen);
pub const LEAVES_KEPT: usize = offset_of!(State, leaves_kept);
pub const CODE_GEN: usize = offset_of!(State, code_gen);
pub const REGIONS_FREE: usize = offset_of!(State, regions_free);
pub const REGION_STALE: usize = offset_of!(State, region_stale);
pub const REGIONS_GONE: usize = offset_of!(State, regions_gone);
pub const REGION_DESC: usize = offset_of!(State, region_desc);
pub const CR3_SAVED: usize = offset_of!(State, cr3_saved);
pub const CR3_SWITCHED: usize = offset_of!(State, cr3_switched);
pub const INVLPGS: usize = offset_of!(State, invlpgs);
pub const APIC_GLOBAL: usize = offset_of!(State, apic_global);
pub const APIC_EOI: usize = offset_of!(State, apic_eoi);
pub const APIC: usize = offset_of!(State, apic);
pub const ICOUNT: usize = offset_of!(State, icount);
pub const BUDGET: usize = offset_of!(State, budget);
pub const INFO: usize = offset_of!(State, info);
pub const SCRATCH: usize = offset_of!(State, scratch);
pub const IC_COUNT: usize = offset_of!(State, ic_count);
pub const IC_LINES: usize = offset_of!(State, ic_lines);
pub const FLUSH_SAVED: usize = offset_of!(State, flush_saved);
pub const SSE_OK: usize = offset_of!(State, sse_ok);
pub const MM: usize = offset_of!(State, mm);
pub const FP64: usize = offset_of!(State, fp64);
pub const FP64_VALID: usize = offset_of!(State, fp64_valid);
pub const FP80_STALE: usize = offset_of!(State, fp80_stale);
pub const X87_TAINT: usize = offset_of!(State, x87_taint);
pub const FPSR_SAVED: usize = offset_of!(State, fpsr_saved);
pub const FPCR_X87: usize = offset_of!(State, fpcr_x87);
pub const FPCR_MODE: usize = offset_of!(State, fpcr_mode);
/// The FPCR bits `fpcr_mode` tracks.
pub const FPCR_MODE_MASK: u64 = 7 << 22 | 1;
pub const AFP: usize = offset_of!(State, afp);
pub const MMX_OK: usize = offset_of!(State, mmx_ok);
pub const MM_USED: usize = offset_of!(State, mm_used);
pub const SHADOW_ROOT: usize = offset_of!(State, shadow_root);
pub const WALK_CR3: usize = offset_of!(State, walk_cr3);
pub const WALK_FLAGS: usize = offset_of!(State, walk_flags);
pub const RAM_SIZE: usize = offset_of!(State, ram_size);
pub const FILL_COUNT: usize = offset_of!(State, fill_count);
pub const XMM: usize = offset_of!(State, xmm);
pub const MXCSR: usize = offset_of!(State, mxcsr);
pub const SSE_FP_OK: usize = offset_of!(State, sse_fp_ok);
pub const FPSR: usize = offset_of!(State, fpsr);
pub const DS_SEL: usize = offset_of!(State, ds_sel);
pub const SS_SEL: usize = offset_of!(State, ss_sel);
pub const ES_SEL: usize = offset_of!(State, es_sel);
pub const FS_SEL: usize = offset_of!(State, fs_sel);
pub const GS_SEL: usize = offset_of!(State, gs_sel);
pub const GDT_BASE: usize = offset_of!(State, gdt_base);
pub const GDT_LIMIT: usize = offset_of!(State, gdt_limit);
pub const SYSENTER_CS: usize = offset_of!(State, sysenter_cs);
pub const SYSENTER_ESP: usize = offset_of!(State, sysenter_esp);
pub const SYSENTER_EIP: usize = offset_of!(State, sysenter_eip);
pub const CR0: usize = offset_of!(State, cr0);
pub const CR2: usize = offset_of!(State, cr2);
pub const CR4: usize = offset_of!(State, cr4);
pub const TTBR0: usize = offset_of!(State, ttbr0);
pub const ROOTS: usize = offset_of!(State, roots);
pub const TSC_ORIGIN: usize = offset_of!(State, tsc_origin);
pub const TSC_MUL: usize = offset_of!(State, tsc_mul);
pub const TSC_LAST: usize = offset_of!(State, tsc_last);
pub const PM_MUL: usize = offset_of!(State, pm_mul);
pub const PM_ADD: usize = offset_of!(State, pm_add);
pub const PM_PORT: usize = offset_of!(State, pm_port);
pub const PM_MASK: usize = offset_of!(State, pm_mask);
pub const PORT_KEY: usize = offset_of!(State, port_key);
pub const PORT_AT: usize = offset_of!(State, port_at);
pub const PORT_END: usize = offset_of!(State, port_end);
pub const PORT_DATA: usize = offset_of!(State, port_data);
pub const DR: usize = offset_of!(State, dr);
pub const LDTR_NULLED: usize = offset_of!(State, ldtr_nulled);
pub const LDTR_SEL: usize = offset_of!(State, ldtr_sel);
pub const TR_SEL: usize = offset_of!(State, tr_sel);
pub const APIC_VA: usize = offset_of!(State, apic_va);
pub const TPR: usize = offset_of!(State, tpr);
pub const TPR_THRESHOLD: usize = offset_of!(State, tpr_threshold);
pub const TPR_FAST: usize = offset_of!(State, tpr_fast);
pub const SYSCALLS: usize = offset_of!(State, syscalls);
pub const CS_BASE: usize = offset_of!(State, cs_base);
pub const KEY_CTX: usize = offset_of!(State, key_ctx);
pub const SEG_BASE: usize = offset_of!(State, seg_base);
pub const SEG_LO: usize = offset_of!(State, seg_lo);
pub const SEG_RLIM: usize = offset_of!(State, seg_rlim);
pub const SEG_WLIM: usize = offset_of!(State, seg_wlim);
pub const SEG_DESC: usize = offset_of!(State, seg_desc);
pub const SEG_LOADED: usize = offset_of!(State, seg_loaded);
pub const LDT_BASE: usize = offset_of!(State, ldt_base);
pub const LDT_LIMIT: usize = offset_of!(State, ldt_limit);
pub const EKEY_MODE: usize = offset_of!(State, ekey_mode);
pub const IDT_BASE: usize = offset_of!(State, idt_base);
pub const IDT_LIMIT: usize = offset_of!(State, idt_limit);
pub const SEG_GEN: usize = offset_of!(State, seg_gen);
pub const PF_IN_VM: usize = offset_of!(State, pf_in_vm);
pub const TSS_BASE: usize = offset_of!(State, tss_base);
pub const PF_DELIVERED: usize = offset_of!(State, pf_delivered);
pub const FSE: usize = offset_of!(State, fse);
pub const FCW: usize = offset_of!(State, fcw);
pub const FSW: usize = offset_of!(State, fsw);
pub const FTAGS: usize = offset_of!(State, ftags);
pub const X87_BASE: usize = offset_of!(State, x87_base);
pub const X87_OK: usize = offset_of!(State, x87_ok);
pub const FIP: usize = offset_of!(State, fip);
pub const FDP: usize = offset_of!(State, fdp);
pub const FNOTE: usize = offset_of!(State, fnote);
pub const FDSEG: usize = offset_of!(State, fdseg);
pub const FINIT: usize = offset_of!(State, finit);
pub const FOP: usize = offset_of!(State, fop);
pub const FCS: usize = offset_of!(State, fcs);
pub const FDS: usize = offset_of!(State, fds);

/// Offset of segment register `seg`'s base.
pub fn seg_base(seg: usize) -> usize {
    match seg {
        4 => FS_BASE,
        5 => GS_BASE,
        _ => SEG_BASE + 4 * seg,
    }
}

/// FPCR for SSE arithmetic under `mxcsr` (with FEAT_AFP): AH for x86 NaN and
/// MIN/MAX rules, FIZ for DAZ, FZ for FTZ with underflow masked, RMode from RC.
/// FIZ flushes without raising IDC, so translated code never sets MXCSR.DE.
pub fn fpcr_for(mxcsr: u32) -> u64 {
    let rc = (mxcsr >> 13) & 3;
    let rmode = (rc & 1) << 1 | rc >> 1;
    let daz = mxcsr & 0x40 != 0;
    let fz = mxcsr & 0x8000 != 0 && mxcsr & 0x800 != 0;
    daz as u64 | 2 | (rmode as u64) << 22 | (fz as u64) << 24
}

/// MXCSR exception flags for the FPSR bits in `fpsr`.
pub fn mxcsr_flags(fpsr: u32) -> u32 {
    let bit = |b: u32, to: u32| (fpsr >> b & 1) << to;
    bit(0, 0) | bit(1, 2) | bit(2, 3) | bit(3, 4) | bit(4, 5)
}

/// Whether translated x87 code may run with this control word.
pub fn x87_ok(base: bool, cw: u16) -> bool {
    base && cw & 0x3f == 0x3f
}

const NZCV_N: u32 = 1 << 31;
const NZCV_Z: u32 = 1 << 30;
const NZCV_C: u32 = 1 << 29;
const NZCV_V: u32 = 1 << 28;

impl State {
    /// Has the address space the CPU is in go by `walk_cr3`.
    pub fn enter_space(&mut self) {
        let i = self.space as usize;
        if self.space_cr3[i] != self.walk_cr3 {
            for c in self.space_cr3.iter_mut().filter(|c| **c == self.walk_cr3) {
                *c = NO_CR3;
            }
            self.space_cr3[i] = self.walk_cr3;
        }
    }

    /// Forgets every address space.
    pub fn forget_spaces(&mut self) {
        self.ng_count = [0; 2];
        self.space_cr3 = [NO_CR3; SPACES];
        self.space_epoch = [NO_EPOCH; SPACES];
        self.space_count = [[0; 2]; SPACES];
    }

    /// Loads the x86 arithmetic flags into the runtime's representation.
    pub fn set_eflags(&mut self, eflags: u32) {
        use x86::cpu::flags::*;
        let mut n = 0;
        if eflags & SF != 0 {
            n |= NZCV_N;
        }
        if eflags & ZF != 0 {
            n |= NZCV_Z;
        }
        if eflags & CF == 0 {
            n |= NZCV_C;
        }
        if eflags & OF != 0 {
            n |= NZCV_V;
        }
        self.nzcv = n;
        self.pf_result = if eflags & PF != 0 { 0 } else { 1 };
        self.af_aux = eflags & AF;
    }

    /// Returns `eflags` with its arithmetic flags replaced by the runtime's.
    pub fn merge_eflags(&self, eflags: u32) -> u32 {
        use x86::cpu::flags::*;
        let mut f = eflags & !ARITH;
        if self.nzcv & NZCV_N != 0 {
            f |= SF;
        }
        if self.nzcv & NZCV_Z != 0 {
            f |= ZF;
        }
        if self.nzcv & NZCV_C == 0 {
            f |= CF;
        }
        if self.nzcv & NZCV_V != 0 {
            f |= OF;
        }
        if (self.pf_result as u8).count_ones().is_multiple_of(2) {
            f |= PF;
        }
        f | (self.af_aux & AF)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eflags_round_trip() {
        let s = std::mem::MaybeUninit::<State>::zeroed();
        let mut s = unsafe { s.assume_init() };
        for f in 0..64u32 {
            let bits = [1, 4, 0x10, 0x40, 0x80, 0x800];
            let eflags = bits.iter().enumerate().filter(|(i, _)| f & (1 << i) != 0).fold(0x202, |a, (_, b)| a | b);
            s.set_eflags(eflags);
            assert_eq!(s.merge_eflags(0x202), eflags);
        }
    }
}
