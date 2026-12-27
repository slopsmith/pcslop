//! Stage-1 page tables for the VM: static TTBR1 tables for the runtime and a
//! lazily filled TTBR0 shadow of the x86 page tables.

use crate::layout::{self, Space};

const VALID: u64 = 1;
const TABLE: u64 = 1 << 1;
const PAGE: u64 = 1 << 1;
const AF: u64 = 1 << 10;
const SH_INNER: u64 = 3 << 8;
const AP_EL0: u64 = 1 << 6;
const AP_RO: u64 = 1 << 7;
const PXN: u64 = 1 << 53;
const UXN: u64 = 1 << 54;
/// Not global: TLB entries are tagged with the ASID of the root.
const NG: u64 = 1 << 11;

const PAGE_SIZE: usize = 4096;

/// Attributes of a writable shadow leaf, without the output address.
pub const LEAF_ATTRS: u64 = AF | SH_INNER | PXN | UXN | NG | PAGE | VALID;
pub const LEAF_RO: u64 = AP_RO;
/// Software bit: the x86 entry is global, so the mapping outlives CR3 switches.
pub const LEAF_GLOBAL: u64 = 1 << 55;

fn write_desc(mem: &mut [u8], off: usize, desc: u64) {
    mem[off..off + 8].copy_from_slice(&desc.to_le_bytes());
}

fn read_desc(mem: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(mem[off..off + 8].try_into().unwrap())
}

/// Builds the TTBR1 tables: the runtime region at `ipa` (executable at EL1)
/// and a linear view of the first 4 GiB of guest physical memory. `shared`
/// says other CPUs have their own region at the same virtual address, whose
/// TLB entries must not be taken for this one's.
pub fn build_ttbr1(mem: &mut [u8], ipa: u64, shared: bool, space: Space) {
    let ng = if shared { NG } else { 0 };
    if space == Space::Full48 {
        return build_hidden_ttbr1(mem, ipa, ng);
    }
    let l1 = layout::TTBR1_L1;
    let l2 = layout::TTBR1_L2;
    mem[l1..l1 + PAGE_SIZE].fill(0);
    mem[l2..l2 + PAGE_SIZE].fill(0);
    write_desc(mem, l1, (ipa + l2 as u64) | TABLE | VALID);
    for i in 0..layout::RUNTIME_SIZE >> 21 {
        let block = (ipa + (i << 21) as u64) | ng | AF | SH_INNER | UXN | VALID;
        write_desc(mem, l2 + i * 8, block);
    }
    for gib in 0..4u64 {
        let block = (gib << 30) | AF | SH_INNER | PXN | UXN | VALID;
        write_desc(mem, l1 + (layout::PHYS_SLOT + gib as usize) * 8, block);
    }
}

/// The TTBR1 tables of `Space::Full48`. Every page is open to EL0, where
/// nothing runs, so that PAN keeps EL1's ordinary accesses out. EL1 does not
/// execute what EL0 may write, so code is read-only.
fn build_hidden_ttbr1(mem: &mut [u8], ipa: u64, ng: u64) {
    const BLOCK: usize = 2 << 20;
    let (l0, l1, l2) = (layout::TTBR1_L0, layout::TTBR1_L1, layout::TTBR1_L2);
    for t in [l0, l1, l2].into_iter().chain(layout::TTBR1_L3) {
        mem[t..t + PAGE_SIZE].fill(0);
    }
    write_desc(mem, l0, (ipa + l1 as u64) | TABLE | VALID);
    write_desc(mem, l1, (ipa + l2 as u64) | TABLE | VALID);
    let is_code = |at: usize| (layout::VECTORS..layout::STATE).contains(&at) || (layout::CODE_CACHE..layout::CODE_CACHE_END).contains(&at);
    let desc = |at: usize| {
        let access = if is_code(at) { AP_RO } else { PXN };
        (ipa + at as u64) | access | ng | AF | SH_INNER | UXN | AP_EL0 | VALID
    };
    let mut l3 = layout::TTBR1_L3.into_iter();
    for start in (0..layout::RUNTIME_SIZE).step_by(BLOCK) {
        let entry = l2 + start / BLOCK * 8;
        if (start..start + BLOCK).step_by(PAGE_SIZE).all(|at| is_code(at) == is_code(start)) {
            write_desc(mem, entry, desc(start));
            continue;
        }
        let table = l3.next().expect("a table for each block of code and data");
        write_desc(mem, entry, (ipa + table as u64) | TABLE | VALID);
        for i in 0..512 {
            write_desc(mem, table + i * 8, desc(start + i * PAGE_SIZE) | PAGE);
        }
    }
    for gib in 0..4usize {
        let block = (gib as u64) << 30 | AF | SH_INNER | PXN | UXN | AP_EL0 | VALID;
        write_desc(mem, l1 + (layout::PHYS_SLOT + gib) * 8, block);
    }
}

/// One TTBR0 shadow tree, allocated from its own slice of the runtime region.
pub struct Shadow {
    /// Guest physical address of the runtime region.
    ipa: u64,
    root: usize,
    end: usize,
    next: usize,
}

impl Shadow {
    /// A tree whose root and tables live in `start..end` (runtime-region offsets).
    pub fn new(ipa: u64, start: usize, end: usize) -> Self {
        Shadow { ipa, root: start, end, next: start + PAGE_SIZE }
    }

    pub fn root_va(&self, space: Space) -> u64 {
        space.va(self.root)
    }

    /// Makes `top` a table whose first 512 GiB are this tree.
    pub fn link_top(&self, mem: &mut [u8], top: usize) {
        mem[top..top + PAGE_SIZE].fill(0);
        write_desc(mem, top, self.root_ipa() | TABLE | VALID);
    }

    pub fn root_ipa(&self) -> u64 {
        self.ipa + self.root as u64
    }

    /// Drops every mapping. The caller must invalidate the TLB.
    pub fn flush(&mut self, mem: &mut [u8]) {
        mem[self.root..self.root + PAGE_SIZE].fill(0);
        self.next = self.root + PAGE_SIZE;
    }

    fn table(&mut self, mem: &mut [u8], entry_off: usize) -> Option<usize> {
        let d = read_desc(mem, entry_off);
        if d & VALID != 0 {
            return Some((d & layout::TABLE_OFFSET) as usize);
        }
        if self.next + PAGE_SIZE > self.end {
            return None;
        }
        let t = self.next;
        self.next += PAGE_SIZE;
        mem[t..t + PAGE_SIZE].fill(0);
        write_desc(mem, entry_off, (self.ipa + t as u64) | TABLE | VALID);
        Some(t)
    }

    fn leaf(&self, mem: &[u8], lin: u32) -> Option<usize> {
        let mut table = self.root;
        for shift in [30, 21] {
            let d = read_desc(mem, table + (((lin >> shift) & 511) as usize) * 8);
            if d & VALID == 0 {
                return None;
            }
            table = (d & layout::TABLE_OFFSET) as usize;
        }
        Some(table + (((lin >> 12) & 511) as usize) * 8)
    }

    /// The physical page `lin` maps to, if mapped.
    pub fn phys(&self, mem: &[u8], lin: u32) -> Option<u32> {
        let off = self.leaf(mem, lin)?;
        let d = read_desc(mem, off);
        (d & VALID != 0).then_some((d & 0xffff_f000) as u32)
    }

    /// True if `lin` is mapped, and writable when `write` is set.
    pub fn maps(&self, mem: &[u8], lin: u32, write: bool) -> bool {
        let Some(off) = self.leaf(mem, lin) else { return false };
        let d = read_desc(mem, off);
        d & VALID != 0 && (!write || d & AP_RO == 0)
    }

    /// Removes the mapping of one linear page. The caller must invalidate the TLB.
    pub fn unmap(&mut self, mem: &mut [u8], lin: u32) {
        if let Some(off) = self.leaf(mem, lin) {
            write_desc(mem, off, 0);
        }
    }

    /// Makes the mapping of `lin` read-only if it points at `phys_page`.
    /// Returns true when it changed; the caller must invalidate the TLB.
    pub fn write_protect(&mut self, mem: &mut [u8], lin: u32, phys_page: u32) -> bool {
        let Some(off) = self.leaf(mem, lin) else { return false };
        let d = read_desc(mem, off);
        if d & VALID == 0 || d & AP_RO != 0 || (d & 0xffff_f000) as u32 != phys_page {
            return false;
        }
        write_desc(mem, off, d | AP_RO);
        true
    }

    /// Every valid leaf as (linear page, physical page, writable, leaf offset).
    pub fn leaves(&self, mem: &[u8]) -> Vec<(u32, u32, bool, usize)> {
        let mut out = Vec::new();
        let table_of = |d: u64| (d & layout::TABLE_OFFSET) as usize;
        for i1 in 0..4usize {
            let d1 = read_desc(mem, self.root + i1 * 8);
            if d1 & VALID == 0 {
                continue;
            }
            let l2 = table_of(d1);
            for i2 in 0..512usize {
                let d2 = read_desc(mem, l2 + i2 * 8);
                if d2 & VALID == 0 {
                    continue;
                }
                let l3 = table_of(d2);
                for i3 in 0..512usize {
                    let off = l3 + i3 * 8;
                    let d = read_desc(mem, off);
                    if d & VALID != 0 {
                        let lin = ((i1 << 30) | (i2 << 21) | (i3 << 12)) as u32;
                        out.push((lin, (d & 0xffff_f000) as u32, d & AP_RO == 0, off));
                    }
                }
            }
        }
        out
    }

    /// Calls `f(linear page, descriptor, leaf offset)` for every valid leaf.
    pub fn for_each_leaf(&self, mem: &[u8], mut f: impl FnMut(u32, u64, usize)) {
        let table_of = |d: u64| (d & layout::TABLE_OFFSET) as usize;
        for i1 in 0..4usize {
            let d1 = read_desc(mem, self.root + i1 * 8);
            if d1 & VALID == 0 {
                continue;
            }
            let l2 = table_of(d1);
            for i2 in 0..512usize {
                let d2 = read_desc(mem, l2 + i2 * 8);
                if d2 & VALID == 0 {
                    continue;
                }
                let l3 = table_of(d2);
                for (i3, d) in mem[l3..l3 + PAGE_SIZE].as_chunks::<8>().0.iter().enumerate() {
                    let d = u64::from_le_bytes(*d);
                    if d & VALID != 0 {
                        f(((i1 << 30) | (i2 << 21) | (i3 << 12)) as u32, d, l3 + i3 * 8);
                    }
                }
            }
        }
    }

    /// Clears the leaf entry at `off`, as returned by `map`.
    pub fn clear_leaf(&mut self, mem: &mut [u8], off: usize) {
        write_desc(mem, off, 0);
    }

    /// Maps the x86 linear page of `lin` to physical `phys` and returns the
    /// offset of the leaf entry. Returns None when the pool is exhausted;
    /// flush and retry in that case.
    #[must_use]
    pub fn map(&mut self, mem: &mut [u8], lin: u32, phys: u32, writable: bool, global: bool) -> Option<usize> {
        let l2 = self.table(mem, self.root + ((lin >> 30) as usize) * 8)?;
        let l3 = self.table(mem, l2 + (((lin >> 21) & 511) as usize) * 8)?;
        let mut d = (phys as u64 & !0xfff) | LEAF_ATTRS;
        if !writable {
            d |= AP_RO;
        }
        if global {
            d |= LEAF_GLOBAL;
        }
        let off = l3 + (((lin >> 12) & 511) as usize) * 8;
        write_desc(mem, off, d);
        Some(off)
    }
}
