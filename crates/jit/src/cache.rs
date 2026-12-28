//! Where translated code goes: a ring of chunks, of which the oldest makes
//! room when the cache is full.

use crate::layout::CODE_CACHE;

const CHUNK_MAX: usize = 4 << 20;
const CHUNKS: usize = 16;

/// A word of translated code that can outlive the chunk it was written to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Site {
    at: u32,
    written: u32,
}

impl Site {
    /// The runtime-region offset.
    pub fn at(self) -> usize {
        self.at as usize
    }
}

/// A list of sites, mostly of one.
#[derive(Default)]
pub struct Sites {
    first: Option<Site>,
    /// Boxed, as millions of lists have none.
    #[allow(clippy::box_collection)]
    rest: Option<Box<Vec<Site>>>,
}

impl Sites {
    pub fn push(&mut self, site: Site) {
        if self.first.is_none() { self.first = Some(site) } else { self.rest.get_or_insert_default().push(site) }
    }

    pub fn retain(&mut self, keep: impl Fn(Site) -> bool) {
        if let Some(rest) = &mut self.rest {
            rest.retain(|&s| keep(s));
        }
        self.first = self.first.filter(|&s| keep(s)).or_else(|| self.rest.as_mut()?.pop());
    }

    pub fn is_empty(&self) -> bool {
        self.first.is_none()
    }
}

impl IntoIterator for Sites {
    type Item = Site;
    type IntoIter = std::iter::Chain<std::option::IntoIter<Site>, std::vec::IntoIter<Site>>;

    fn into_iter(self) -> Self::IntoIter {
        self.first.into_iter().chain(self.rest.map_or_else(Vec::new, |rest| *rest))
    }
}

#[derive(Default)]
struct Chunk {
    /// Times it was emptied.
    emptied: u32,
    /// Offsets and keys of the blocks put here, in order.
    blocks: Vec<(u32, u64)>,
}

pub struct CodeCache {
    chunk: usize,
    chunks: Vec<Chunk>,
    /// Whether every chunk was used since the last reset.
    full: bool,
    current: usize,
    next: usize,
}

impl CodeCache {
    pub fn new(bytes: usize) -> Self {
        let chunk = (bytes / CHUNKS).clamp(64 << 10, CHUNK_MAX) & !0xffff;
        let chunks = (0..(bytes / chunk).max(2)).map(|_| Chunk::default()).collect();
        CodeCache { chunk, chunks, full: false, current: 0, next: CODE_CACHE }
    }

    pub fn end(&self) -> usize {
        CODE_CACHE + self.chunk * self.chunks.len()
    }

    pub fn next(&self) -> usize {
        self.next
    }

    /// Whether every chunk was used since the last reset.
    pub fn was_full(&self) -> bool {
        self.full
    }

    pub fn used(&self) -> usize {
        if self.full { self.end() - CODE_CACHE } else { self.next - CODE_CACHE }
    }

    /// The offsets of the chunk being filled.
    pub fn current(&self) -> std::ops::Range<usize> {
        let start = CODE_CACHE + self.current * self.chunk;
        start..start + self.chunk
    }

    pub fn fits(&self, bytes: usize) -> bool {
        self.next + bytes <= self.current().end
    }

    /// Sets aside `bytes` at `next`.
    pub fn take(&mut self, bytes: usize) {
        self.next += bytes.next_multiple_of(16);
    }

    /// `take` for the block with lookup key `key`.
    pub fn put(&mut self, bytes: usize, key: u64) {
        self.chunks[self.current].blocks.push((self.next as u32, key));
        self.take(bytes);
    }

    fn index(at: usize, chunk: usize) -> usize {
        (at - CODE_CACHE) / chunk
    }

    pub fn site(&self, at: usize) -> Site {
        Site { at: at as u32, written: self.chunks[Self::index(at, self.chunk)].emptied }
    }

    /// Whether the code around `site` is still what it was.
    pub fn holds(&self, site: Site) -> bool {
        self.site(site.at()) == site
    }

    /// The last block that was put at or before `at`, which may be gone since.
    pub fn block_at(&self, at: usize) -> Option<(usize, u64)> {
        if !(CODE_CACHE..self.end()).contains(&at) {
            return None;
        }
        let blocks = &self.chunks[Self::index(at, self.chunk)].blocks;
        let n = blocks.partition_point(|&(start, _)| start as usize <= at);
        blocks[..n].last().map(|&(start, key)| (start as usize, key))
    }

    /// Where the code of the block at `at` ends.
    pub fn block_end(&self, at: usize) -> usize {
        let i = Self::index(at, self.chunk);
        let blocks = &self.chunks[i].blocks;
        let after = blocks.partition_point(|&(start, _)| start as usize <= at);
        match blocks.get(after) {
            Some(&(start, _)) => start as usize,
            None if i == self.current => self.next,
            None => CODE_CACHE + (i + 1) * self.chunk,
        }
    }

    /// Gives the block at `at` another key.
    pub fn rename(&mut self, at: usize, key: u64) {
        let blocks = &mut self.chunks[Self::index(at, self.chunk)].blocks;
        let i = blocks.binary_search_by_key(&(at as u32), |b| b.0).expect("a block starts here");
        blocks[i].1 = key;
    }

    /// Goes on with the next chunk and returns the blocks that were in it.
    pub fn advance(&mut self) -> Vec<(u32, u64)> {
        self.current = (self.current + 1) % self.chunks.len();
        self.next = self.current().start;
        self.full |= self.current == 0;
        let c = &mut self.chunks[self.current];
        c.emptied += 1;
        std::mem::take(&mut c.blocks)
    }

    /// Whether the ring starts over at the current chunk.
    pub fn at_start(&self) -> bool {
        self.current == 0
    }

    /// Empties every chunk.
    pub fn reset(&mut self) {
        for c in &mut self.chunks {
            c.emptied += 1;
            c.blocks.clear();
        }
        self.full = false;
        self.current = 0;
        self.next = CODE_CACHE;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_of_sites_keeps_what_it_is_told_to() {
        let sites = |at: &[u32]| {
            let mut list = Sites::default();
            at.iter().for_each(|&at| list.push(Site { at, written: 0 }));
            list
        };
        let kept = |at: &[u32]| {
            let mut list = sites(at);
            list.retain(|s| s.at() % 2 == 0);
            let empty = list.is_empty();
            let mut left: Vec<usize> = list.into_iter().map(Site::at).collect();
            left.sort();
            assert_eq!(empty, left.is_empty());
            left
        };
        assert_eq!(kept(&[1]), []);
        assert_eq!(kept(&[1, 3, 5]), []);
        assert_eq!(kept(&[1, 2, 3, 4]), [2, 4]);
        assert_eq!(kept(&[2, 3, 4]), [2, 4]);
    }

    #[test]
    fn sites_and_blocks_go_with_their_chunk() {
        let mut c = CodeCache::new(1 << 20);
        let first = c.next();
        c.put(100, 1);
        c.put(40, 2);
        let site = c.site(first + 4);
        assert_eq!(c.block_at(first + 99), Some((first, 1)));
        assert_eq!((c.block_at(first + 112), c.block_end(first)), (Some((first + 112, 2)), first + 112));
        while !c.advance().contains(&(first as u32, 1)) {
            assert!(c.holds(site));
        }
        assert!(!c.holds(site), "code written later must not be patched for a block that is gone");
        assert_eq!(c.block_at(first + 99), None);
    }
}
