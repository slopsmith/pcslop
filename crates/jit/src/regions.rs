//! The host's side of the leaf tables that 32-bit code keeps for each address
//! space (`layout::regions`, `runtime::cr3`).

use super::*;
use crate::layout::regions as at;
use crate::state::region;

/// A region's number, below `at::COUNT`.
type Id = usize;

impl Jit {
    fn word(&self, off: usize) -> u32 {
        u32::from_le_bytes(self.mem.as_slice()[off..off + 4].try_into().unwrap())
    }

    fn set_word(&mut self, off: usize, v: u32) {
        self.mem.as_mut_slice()[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn half(&self, off: usize) -> usize {
        u16::from_le_bytes(self.mem.as_slice()[off..off + 2].try_into().unwrap()) as usize
    }

    fn set_half(&mut self, off: usize, v: usize) {
        self.mem.as_mut_slice()[off..off + 2].copy_from_slice(&(v as u16).to_le_bytes());
    }

    fn region_head(id: Id, field: i32) -> usize {
        at::BASE + at::HEADS + id * region::BYTES + field as usize
    }

    fn region_list(space: usize, r: usize) -> usize {
        at::BASE + at::LISTS + (2 * space + r) * at::LIST_BYTES
    }

    fn regions(&mut self, space: usize, r: usize) -> Vec<Id> {
        let n = self.state().space_count[space][r] as usize;
        let list = Self::region_list(space, r);
        (0..n).map(|i| self.half(list + 2 * i)).collect()
    }

    /// The offsets of a region's leaves in the runtime region.
    fn region_leaves(&self, id: Id) -> impl Iterator<Item = (usize, usize)> + '_ {
        let n = self.word(Self::region_head(id, region::COUNT)) as usize;
        let index = at::BASE + at::INDEX + id * at::INDEX_BYTES;
        (0..n).map(move |i| self.half(index + 2 * i)).map(move |i| (i, at::BASE + at::TABLES + (id << 12) + 8 * i))
    }

    /// All regions free, with no leaves. The shadow trees must not have any.
    pub(super) fn reset_regions(&mut self) {
        for space in 0..layout::SPACES {
            self.free_space(space);
        }
        let desc = (layout::ipa(self.cpu) + (at::BASE + at::TABLES) as u64) | 3;
        self.state().region_desc = desc;
        if self.state().regions_free as usize != at::COUNT {
            for id in 0..at::COUNT {
                self.set_half(at::BASE + at::FREE + 2 * id, at::COUNT - 1 - id);
            }
            self.state().regions_free = at::COUNT as u32;
        }
    }

    /// Clears and frees the regions of an address space. The caller must
    /// invalidate the TLB.
    pub(super) fn free_space(&mut self, space: usize) {
        for r in 0..2 {
            for id in self.regions(space, r) {
                self.free_region(space, id);
            }
            self.state().space_count[space][r] = 0;
        }
    }

    /// Without the entry in the list.
    fn free_region(&mut self, space: usize, id: Id) {
        let leaves: Vec<usize> = self.region_leaves(id).map(|l| l.1).collect();
        for off in leaves {
            self.mem.as_mut_slice()[off..off + 8].fill(0);
        }
        if space == self.state().space as usize {
            let slot = self.word(Self::region_head(id, region::SLOT)) as usize;
            self.mem.as_mut_slice()[slot..slot + 8].copy_from_slice(&region::AWAY.to_le_bytes());
        }
        let head = Self::region_head(id, 0);
        self.mem.as_mut_slice()[head..head + region::BYTES].fill(0);
        let n = self.state().regions_free as usize;
        self.set_half(at::BASE + at::FREE + 2 * n, id);
        self.state().regions_free = n as u32 + 1;
    }

    /// The offset of the leaf for `lin` in a table of the current address
    /// space, or None if a full flush has to make room first.
    pub(super) fn region_leaf(&mut self, r: usize, lin: u64) -> Option<usize> {
        let slot = self.shadow[r].slot(self.mem.as_mut_slice(), lin)?;
        let space = self.state().space as usize;
        let desc = u64::from_le_bytes(self.mem.as_slice()[slot..slot + 8].try_into().unwrap());
        let table = (desc & layout::TABLE_OFFSET) as usize;
        let ours = desc & 1 != 0 && table >= at::BASE;
        if ours {
            let id = (table - at::BASE - at::TABLES) >> 12;
            if std::mem::take(&mut self.state().region_stale) == 0 {
                return Some(self.host_leaf(id, lin));
            }
            self.free_region(space, id);
            self.forget_region(space, r, id);
            self.bump_vcache_nonglobal();
        } else if desc & 1 != 0 {
            // The table so far has global pages, which from now on every address space has for itself.
            self.mem.as_mut_slice()[table..table + 4096].fill(0);
            self.bump_vcache();
        }
        self.state().region_stale = 0;
        if desc & 1 != 0 {
            self.state().ctl |= ctl::TLBI_ALL;
        }
        if self.state().regions_free == 0 {
            for other in (0..layout::SPACES).filter(|&s| s != space) {
                self.free_space(other);
                let s = self.state();
                (s.space_cr3[other], s.space_epoch[other]) = (state::NO_CR3, state::NO_EPOCH);
            }
            self.state().ctl |= ctl::TLBI_ALL;
        }
        let free = (self.state().regions_free as usize).checked_sub(1)?;
        self.state().regions_free = free as u32;
        let id = self.half(at::BASE + at::FREE + 2 * free);
        self.set_word(Self::region_head(id, region::SLOT), slot as u32);
        self.set_word(Self::region_head(id, region::PAGE), (lin as u32 & !0x1f_ffff) >> 12);
        let n = self.state().space_count[space][r] as usize;
        self.set_half(Self::region_list(space, r) + 2 * n, id);
        self.state().space_count[space][r] = n as u32 + 1;
        let desc = self.state().region_desc + ((id as u64) << 12);
        self.mem.as_mut_slice()[slot..slot + 8].copy_from_slice(&desc.to_le_bytes());
        Some(self.host_leaf(id, lin))
    }

    fn forget_region(&mut self, space: usize, r: usize, id: Id) {
        let mut ids = self.regions(space, r);
        ids.retain(|&i| i != id);
        for (i, &id) in ids.iter().enumerate() {
            self.set_half(Self::region_list(space, r) + 2 * i, id);
        }
        self.state().space_count[space][r] = ids.len() as u32;
    }

    /// Lists the leaf for `lin` as one that goes at the next CR3 load.
    fn host_leaf(&mut self, id: Id, lin: u64) -> usize {
        let i = (lin >> 12) as usize & 511;
        let value = at::BASE + at::VALUES + (id << 12) + 8 * i;
        self.mem.as_mut_slice()[value..value + 8].copy_from_slice(&region::HOST_VALUE.to_le_bytes());
        self.set_word(Self::region_head(id, region::HOST), 1);
        let bits = Self::region_head(id, region::BITMAP) + i / 32 * 4;
        let old = self.word(bits);
        if old & 1 << (i % 32) == 0 {
            self.set_word(bits, old | 1 << (i % 32));
            let count = Self::region_head(id, region::COUNT);
            let n = self.word(count);
            self.set_half(at::BASE + at::INDEX + id * at::INDEX_BYTES + 2 * n as usize, i);
            self.set_word(count, n + 1);
        }
        at::BASE + at::TABLES + (id << 12) + 8 * i
    }

    /// `protect_code_page` for the regions of tree `r` in the current address
    /// space. The runtime may be in the middle of a CR3 load, with some of the
    /// tables not in the tree yet.
    pub(super) fn protect_regions(&mut self, r: usize, page: u32) {
        let space = self.state().space as usize;
        for id in self.regions(space, r) {
            let first = self.word(Self::region_head(id, region::PAGE)) as u64;
            let leaves: Vec<_> = self.region_leaves(id).collect();
            for (i, off) in leaves {
                if self.shadow[r].protect_leaf(self.mem.as_mut_slice(), off, page) {
                    self.tlbi_page((first + i as u64) << 12);
                }
            }
        }
    }

    /// Whether a shadow leaf is in a region, which `protect_regions` covers.
    pub(super) fn in_region(leaf: usize) -> bool {
        leaf >= at::BASE
    }
}
