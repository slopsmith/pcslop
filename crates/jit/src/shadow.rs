//! Stage-1 page tables for the VM: static TTBR1 tables for the runtime and a
//! lazily filled TTBR0 shadow of the x86 page tables.

use crate::layout::{self, Space};
use crate::state::region::AWAY;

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
/// Software bit, in long mode only: the dispatcher must not run code of the page
/// before the host has looked at it, since the x86 entry may forbid that.
pub const LEAF_NX: u64 = 1 << 56;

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
    for i in 0..mem.len() >> 21 {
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
    let is_code = |at: usize| (layout::VECTORS..layout::STATE).contains(&at) || at >= layout::CODE_CACHE;
    let desc = |at: usize| {
        let access = if is_code(at) { AP_RO } else { PXN };
        (ipa + at as u64) | access | ng | AF | SH_INNER | UXN | AP_EL0 | VALID
    };
    let mut l3 = layout::TTBR1_L3.into_iter();
    for start in (0..mem.len()).step_by(BLOCK) {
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

/// One shadow tree, allocated from its own slice of the runtime region.
pub struct Shadow {
    /// Guest physical address of the runtime region.
    ipa: u64,
    root: usize,
    end: usize,
    next: usize,
    /// In long mode, the offset of the tree's `layout::LONG_TOP`; without it,
    /// `root` is the first table and maps 4 GiB.
    top: Option<usize>,
}

impl Shadow {
    /// A tree whose root and tables live in `start..end` (runtime-region offsets).
    pub fn new(ipa: u64, start: usize, end: usize) -> Self {
        Shadow { ipa, root: start, end, next: start + PAGE_SIZE, top: None }
    }

    pub fn root_va(&self, space: Space) -> u64 {
        space.va(self.root)
    }

    /// Makes `top` a table whose first 512 GiB are this tree.
    pub fn link_top(&self, mem: &mut [u8], top: usize) {
        mem[top..top + PAGE_SIZE].fill(0);
        write_desc(mem, top, self.root_ipa() | TABLE | VALID);
    }

    /// Gives the tree four levels with its top tables at `top`, or three
    /// again, and drops every mapping. The caller must invalidate the TLB.
    pub fn set_top(&mut self, mem: &mut [u8], top: Option<usize>) {
        self.top = top;
        if let Some(top) = top {
            mem[top..top + 2 * PAGE_SIZE].fill(0);
            write_desc(mem, top + PAGE_SIZE, (self.ipa + layout::TTBR1_L1 as u64) | TABLE | VALID);
        }
        self.flush(mem);
    }

    pub fn root_ipa(&self) -> u64 {
        self.ipa + self.root as u64
    }

    /// Drops every mapping. The caller must invalidate the TLB.
    pub fn flush(&mut self, mem: &mut [u8]) {
        if let Some(top) = self.top {
            mem[top..top + PAGE_SIZE].fill(0);
            mem[top + PAGE_SIZE * 3 / 2..top + 2 * PAGE_SIZE].fill(0);
            self.next = self.root;
            return;
        }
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

    /// The offset of the top table's entry for `lin`.
    fn top_entry(top: usize, lin: u64) -> usize {
        top + (lin >> 47 & 1) as usize * PAGE_SIZE + (lin >> 39 & 511) as usize * 8
    }

    /// The offset of the entry for the 2 MiB around `lin` in a three-level tree.
    pub fn slot(&mut self, mem: &mut [u8], lin: u64) -> Option<usize> {
        let l2 = self.table(mem, self.root + ((lin >> 30) & 511) as usize * 8)?;
        Some(l2 + ((lin >> 21) & 511) as usize * 8)
    }

    /// Whether the 2 MiB around `lin` in a three-level tree are for `layout::regions`.
    pub fn in_regions(&self, mem: &[u8], lin: u64) -> bool {
        let l2 = read_desc(mem, self.root + ((lin >> 30) & 511) as usize * 8);
        let d = if l2 & VALID == 0 { 0 } else { read_desc(mem, (l2 & layout::TABLE_OFFSET) as usize + ((lin >> 21) & 511) as usize * 8) };
        d == AWAY || d & VALID != 0 && (d & layout::TABLE_OFFSET) as usize >= layout::regions::BASE
    }

    fn leaf(&self, mem: &[u8], lin: u64) -> Option<usize> {
        let below = |entry: usize| {
            let d = read_desc(mem, entry);
            (d & VALID != 0).then_some((d & layout::TABLE_OFFSET) as usize)
        };
        let mut table = match self.top {
            None => self.root,
            Some(top) => below(Self::top_entry(top, lin))?,
        };
        for shift in [30, 21] {
            table = below(table + ((lin >> shift) & 511) as usize * 8)?;
        }
        Some(table + ((lin >> 12) & 511) as usize * 8)
    }

    /// The physical page `lin` maps to, if mapped.
    pub fn phys(&self, mem: &[u8], lin: u64) -> Option<u32> {
        let off = self.leaf(mem, lin)?;
        let d = read_desc(mem, off);
        (d & VALID != 0).then_some((d & 0xffff_f000) as u32)
    }

    /// True if `lin` is mapped, and writable when `write` is set.
    pub fn maps(&self, mem: &[u8], lin: u64, write: bool) -> bool {
        let Some(off) = self.leaf(mem, lin) else { return false };
        let d = read_desc(mem, off);
        d & VALID != 0 && (!write || d & AP_RO == 0)
    }

    /// Removes the mapping of one linear page. The caller must invalidate the TLB.
    pub fn unmap(&mut self, mem: &mut [u8], lin: u64) {
        if let Some(off) = self.leaf(mem, lin) {
            write_desc(mem, off, 0);
        }
    }

    /// Makes the mapping of `lin` read-only if it points at `phys_page`.
    /// Returns true when it changed; the caller must invalidate the TLB.
    pub fn write_protect(&mut self, mem: &mut [u8], lin: u64, phys_page: u32) -> bool {
        let Some(off) = self.leaf(mem, lin) else { return false };
        self.protect_leaf(mem, off, phys_page)
    }

    /// `write_protect` for the leaf at `off`.
    pub fn protect_leaf(&mut self, mem: &mut [u8], off: usize, phys_page: u32) -> bool {
        let d = read_desc(mem, off);
        if d & VALID == 0 || d & AP_RO != 0 || (d & 0xffff_f000) as u32 != phys_page {
            return false;
        }
        write_desc(mem, off, d | AP_RO);
        true
    }

    /// Every valid leaf as (linear page, physical page, writable, leaf offset).
    pub fn leaves(&self, mem: &[u8]) -> Vec<(u64, u32, bool, usize)> {
        let mut out = Vec::new();
        self.for_each_leaf(mem, |lin, d, off| out.push((lin, (d & 0xffff_f000) as u32, d & AP_RO == 0, off)));
        out
    }

    /// Calls `f(linear page, descriptor, leaf offset)` for every valid leaf.
    pub fn for_each_leaf(&self, mem: &[u8], mut f: impl FnMut(u64, u64, usize)) {
        let entries = |at: usize, n: usize| {
            mem[at..at + n * 8].as_chunks::<8>().0.iter().enumerate().filter_map(|(i, d)| {
                let d = u64::from_le_bytes(*d);
                (d & VALID != 0).then_some((i, d, (d & layout::TABLE_OFFSET) as usize))
            })
        };
        let firsts: Vec<(u64, usize)> = match self.top {
            None => vec![(0, self.root)],
            Some(top) => {
                let low = entries(top, 256).map(|(i, _, t)| ((i as u64) << 39, t));
                let high = entries(top + PAGE_SIZE * 3 / 2, 256).map(|(i, _, t)| (0xffff_8000_0000_0000 | (i as u64) << 39, t));
                low.chain(high).collect()
            }
        };
        for (base, l1) in firsts {
            for (i1, _, l2) in entries(l1, 512) {
                for (i2, _, l3) in entries(l2, 512) {
                    for (i3, d, _) in entries(l3, 512) {
                        f(base | (i1 << 30 | i2 << 21 | i3 << 12) as u64, d, l3 + i3 * 8);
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
    pub fn map(&mut self, mem: &mut [u8], lin: u64, phys: u32, writable: bool, global: bool) -> Option<usize> {
        let l1 = match self.top {
            None => self.root,
            Some(top) => self.table(mem, Self::top_entry(top, lin))?,
        };
        let l2 = self.table(mem, l1 + ((lin >> 30) & 511) as usize * 8)?;
        let l3 = self.table(mem, l2 + ((lin >> 21) & 511) as usize * 8)?;
        let off = l3 + ((lin >> 12) & 511) as usize * 8;
        Self::map_at(mem, off, phys, writable, global);
        Some(off)
    }

    /// Maps the page of the leaf at `off`.
    pub fn map_at(mem: &mut [u8], off: usize, phys: u32, writable: bool, global: bool) {
        let mut d = (phys as u64 & !0xfff) | LEAF_ATTRS;
        if !writable {
            d |= AP_RO;
        }
        if global {
            d |= LEAF_GLOBAL;
        }
        write_desc(mem, off, d);
    }

    /// Notes that the page of the leaf at `off` may not be executable.
    pub fn set_nx(&mut self, mem: &mut [u8], off: usize) {
        let d = read_desc(mem, off);
        write_desc(mem, off, d | LEAF_NX);
    }
}
