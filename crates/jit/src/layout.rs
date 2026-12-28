//! Addresses of the runtime inside the VM. See docs/architecture.md, "VM runtime layout".

/// Guest physical address of CPU 0's runtime region, above any x86 physical address. The other CPUs' follow it.
pub const RUNTIME_IPA: u64 = 0x8_0000_0000;
/// The most a CPU's runtime region takes, and the alignment of all of them.
pub const RUNTIME_SPACE: usize = 1 << 30;
pub const IPA_BITS: u32 = 36;
pub const MAX_CPUS: usize = 32;

/// How the VM's virtual addresses are divided between the guest and the runtime.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Space {
    /// The guest has the first 4 GiB, and no guest address names the runtime.
    Low32,
    /// 48-bit addresses with the runtime where x86 has none that are
    /// canonical, hidden from the guest's accesses by PAN. See docs/amd64.md.
    Full48,
}

impl Space {
    /// Virtual address of the CPU's own runtime region (first 1 GiB of TTBR1's half).
    pub const fn runtime_va(self) -> u64 {
        match self {
            Space::Low32 => 0xffff_ff80_0000_0000,
            Space::Full48 => 0xffff_0000_0000_0000,
        }
    }

    /// Virtual address of the linear view of x86 physical memory (`PHYS_SLOT` GiB further).
    pub const fn phys_va(self) -> u64 {
        self.runtime_va() + ((PHYS_SLOT as u64) << 30)
    }

    pub const fn va(self, offset: usize) -> u64 {
        self.runtime_va() + offset as u64
    }
}

pub const PHYS_SLOT: usize = 256;

pub const VECTORS: usize = 0x0;
pub const RUNTIME_CODE: usize = 0x800;
/// The vectors and runtime for long mode (`runtime::long`), next to the other's.
pub const LONG_VECTORS: usize = 0x8000;
pub const STATE: usize = 0x1_0000;
pub const STACK_TOP: usize = 0x2_0000;
pub const TTBR1_L1: usize = 0x2_0000;
pub const TTBR1_L2: usize = 0x2_1000;
/// Top tables of `Space::Full48`: TTBR1's, then TTBR0's for each shadow tree.
pub const TTBR1_L0: usize = 0x2_2000;
pub const TTBR0_L0: [usize; 2] = [0x2_3000, 0x2_4000];
/// Top tables of each shadow tree in long mode: TTBR0's, then TTBR1's, which
/// has the runtime in its first entry.
pub const LONG_TOP: [usize; 2] = [0x2_8000, 0x2_a000];
/// Page tables for the parts of the region that hold both code and data.
pub const TTBR1_L3: [usize; 2] = [0x2_5000, 0x2_6000];
pub const LOOKUP: usize = 0x100_0000;
pub const LOOKUP_ENTRIES: usize = 1 << 20;
/// Shadow fills done inside the VM, for the host to account for (`FILL_LOG_ENTRIES` of 32 bytes).
pub const FILL_LOG: usize = 0x14_0000;
pub const FILL_LOG_ENTRIES: usize = 256;
/// One bit per 4 KiB physical page that holds translated code, for the in-VM fill.
pub const CODE_BITMAP: usize = 0x16_0000;
pub const CODE_BITMAP_END: usize = 0x18_0000;
/// Ring of predicted returns, 16 bytes each: the tag of the return address
/// (as in `VLOOKUP`) and the host code that continues there.
pub const RSTACK: usize = 0x18_0000;
pub const RSTACK_BYTES: usize = 64 * 16;
/// In long mode, offsets of the shadow leaves of non-global x86 pages,
/// `NONGLOBAL_ENTRIES` u32 per tree (CPL 0, then CPL 3), so a CR3 switch can
/// clear them in the VM.
pub const NONGLOBAL: usize = 0x19_0000;
pub const NONGLOBAL_ENTRIES: usize = 8192;
/// Segmented contexts, for far transfers in the VM: `CTX_ENTRIES` of 16
/// bytes, an epoch key (see `Jit::seg_epoch`) and the context's index.
pub const CTX_TABLE: usize = 0x1a_0000;
pub const CTX_ENTRIES: usize = 4096;
/// Where translated code took guest page faults, for the runtime to deliver the
/// next ones itself: `FAULT_SITE_ENTRIES` of `state::site`, direct-mapped by
/// the instruction's address.
pub const FAULT_SITES: usize = 0x1b_0000;
pub const FAULT_SITE_ENTRIES: usize = 4096;
pub const FAULT_SITES_END: usize = FAULT_SITES + FAULT_SITE_ENTRIES * crate::state::site::BYTES;
pub const SHADOW_POOL: usize = 0x20_0000;
pub const SHADOW_POOL_END: usize = 0x100_0000;
/// The dispatcher's cache from (EIP, CPL 3) to block, ahead of the address translation.
pub const VLOOKUP: usize = 0x200_0000;
pub const VLOOKUP_ENTRIES: usize = 1 << 16;
/// Execution counters of translated code, u32 each: a block's entries and
/// the exits it leaves through.
pub const COUNTERS: usize = 0x240_0000;
pub const COUNTERS_END: usize = 0x2c0_0000;
/// The address spaces (CR3 values) whose shadow leaves 32-bit code keeps.
pub const SPACES: usize = 8;
/// How many leaves CR3 loads may check for an address space until it starts
/// again without any. That sheds the ones it no longer uses, for about a third
/// of the time that the checks took.
pub const MAX_CHECKED: u32 = 1 << 20;
/// The leaf tables of these address spaces, see `crate::regions`.
pub mod regions {
    pub const BASE: usize = super::COUNTERS_END;
    /// A power of two. The areas below are offsets from `BASE`.
    pub const COUNT: usize = 1024;
    /// The tables: 512 descriptors each.
    pub const TABLES: usize = 0;
    /// For each leaf the x86 entry it was made of (u64), without its high half.
    pub const VALUES: usize = 0x40_0000;
    /// The leaves in use, as u16 indices.
    pub const INDEX: usize = 0x80_0000;
    pub const INDEX_BYTES: usize = 512 * 2;
    /// `state::region` for each.
    pub const HEADS: usize = 0x90_0000;
    /// The regions of each address space in each tree, as u16.
    pub const LISTS: usize = 0x92_0000;
    pub const LIST_BYTES: usize = COUNT * 2;
    /// Those nobody has, `State::regions_free` of them.
    pub const FREE: usize = 0x93_0000;
    pub const BYTES: usize = 0xa0_0000;
}
/// Translated code, to the end of the region (see `cache`).
pub const CODE_CACHE: usize = regions::BASE + regions::BYTES;

/// The guest physical address of CPU `cpu`'s runtime region.
pub const fn ipa(cpu: usize) -> u64 {
    RUNTIME_IPA + (cpu * RUNTIME_SPACE) as u64
}

/// The bits of a table descriptor that give the table's offset in the runtime
/// region, which is aligned to its size.
pub const TABLE_OFFSET: u64 = (RUNTIME_SPACE - 1) as u64 & !0xfff;
