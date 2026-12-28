//! Reads the x86 code of a block for the translators, decodes each instruction
//! once and keeps note of the bytes a translation depends on.

use x86::decode::{CodeSize, Insn, MAX_LEN, decode_as, decode_window};

/// Where code bytes come from, by linear address.
pub trait Fetch {
    /// None where there is no code to read.
    fn byte(&mut self, at: u64) -> Option<u8>;

    /// The 16 bytes at `at`, which are all on one page, if there is a faster way than `byte`.
    fn window(&mut self, _at: u64) -> Option<u128> {
        None
    }
}

impl<F: FnMut(u64) -> Option<u8>> Fetch for F {
    fn byte(&mut self, at: u64) -> Option<u8> {
        self(at)
    }
}

const SLOTS: usize = 128;

/// The bytes of a page that a translation read, and the instructions it decoded.
pub struct Reads {
    /// A bit for each offset, and a spare word for runs past the end.
    seen: [u64; 65],
    /// The first and last word of `seen` with a bit set.
    first: usize,
    last: usize,
    bytes: [u8; 0x1010],
    /// Whether all of the code is on the page and stayed the same while it was read.
    whole: bool,
    /// Counts the translations.
    round: u64,
    /// Each instruction's offset on the page, with the round in the bits above it.
    at: [u64; SLOTS],
    insns: [Insn; SLOTS],
}

impl Default for Reads {
    fn default() -> Self {
        Reads { seen: [0; 65], first: 0, last: 0, bytes: [0; 0x1010], whole: true, round: 0, at: [0; SLOTS], insns: [Insn::default(); SLOTS] }
    }
}

impl Reads {
    /// Notes the first `len` bytes of `window`, at offset `at`.
    fn note(&mut self, at: usize, len: usize, window: u128) {
        let (word, bit) = (at >> 6, at & 63);
        let bits = ((1u128 << len) - 1) << bit;
        let (low, high) = (bits as u64, (bits >> 64) as u64);
        let dst: &mut [u8; 16] = (&mut self.bytes[at..at + 16]).try_into().expect("16 bytes");
        let old = u128::from_le_bytes(*dst);
        if self.seen[word] & low != 0 || self.seen[word + 1] & high != 0 {
            let changed = |i: usize| self.seen[(at + i) >> 6] >> ((at + i) & 63) & 1 != 0 && (old ^ window) >> (8 * i) & 0xff != 0;
            self.whole &= !(0..len).any(changed);
        }
        self.first = self.first.min(word);
        self.last = self.last.max(word + (high != 0) as usize);
        self.seen[word] |= low;
        self.seen[word + 1] |= high;
        let mask = (1u128 << (8 * len)) - 1;
        *dst = (old & !mask | window & mask).to_le_bytes();
    }

    /// The first offset from `at` on that was read, or was not, or `end`.
    fn next(&self, mut at: usize, read: bool) -> usize {
        let end = self.end();
        while at < end {
            let word = if read { self.seen[at >> 6] } else { !self.seen[at >> 6] } >> (at & 63);
            if word != 0 {
                return at + word.trailing_zeros() as usize;
            }
            at = (at | 63) + 1;
        }
        end
    }

    /// An offset after which nothing was read.
    fn end(&self) -> usize {
        ((self.last + 1) << 6).min(0x1000)
    }

    /// The bytes that were read, unless they were not all on the page.
    pub fn source(&self) -> Option<Source> {
        if !self.whole {
            return None;
        }
        let (mut runs, mut bytes) = (Vec::with_capacity(4), 0);
        let mut start = self.next(self.first << 6, true);
        while start < self.end() {
            let end = self.next(start, false);
            runs.push((start, end - start));
            bytes += end - start;
            start = self.next(end, true);
        }
        let mut data = Vec::with_capacity(4 * runs.len() + bytes);
        data.extend(runs.iter().flat_map(|&(at, len)| [at as u16, len as u16]).flat_map(u16::to_le_bytes));
        for &(at, len) in &runs {
            data.extend_from_slice(&self.bytes[at..][..len]);
        }
        Some(Source { data: data.into(), runs: runs.len() as u16 })
    }
}

/// Bytes of one page: `runs` pairs of (offset, length), each two bytes, and then the bytes of all runs.
pub struct Source {
    data: Box<[u8]>,
    runs: u16,
}

impl Source {
    pub fn matches(&self, page: &[u8; 0x1000]) -> bool {
        let (runs, mut left) = self.data.split_at(4 * self.runs as usize);
        runs.as_chunks().0.iter().all(|&[a, b, c, d]| {
            let [at, len] = [[a, b], [c, d]].map(|b| u16::from_le_bytes(b) as usize);
            let (run, after) = left.split_at(len);
            left = after;
            page[at..][..len] == *run
        })
    }
}

/// The code around a block.
pub struct Code<'a, F> {
    fetch: F,
    page: u64,
    reads: &'a mut Reads,
}

impl<'a, F: Fetch> Code<'a, F> {
    /// The code on the linear page of `start`, and the page after it for
    /// instructions that end there. `reads` starts over.
    pub fn new(reads: &'a mut Reads, start: u64, fetch: F) -> Self {
        reads.seen = [0; 65];
        (reads.first, reads.last) = (64, 0);
        reads.whole = true;
        reads.round += 1;
        Code { fetch, page: start & !0xfff, reads }
    }

    pub fn byte(&mut self, at: u64) -> Option<u8> {
        if at & !0xfff != self.page {
            self.reads.whole = false;
            return self.fetch.byte(at);
        }
        let b = self.fetch.byte(at)?;
        self.reads.note(at as usize & 0xfff, 1, b as u128);
        Some(b)
    }

    /// Decodes the instruction at `at`, on the block's page. Its bytes are
    /// at `next(i)`, or missing where that is None. `check` may turn it down.
    /// The error says whether a byte was missing.
    #[inline]
    pub fn insn(&mut self, at: u64, size: CodeSize, next: impl Fn(u32) -> Option<u64>, check: impl FnOnce(Insn) -> Option<Insn>) -> Result<Insn, bool> {
        let off = at as usize & 0xfff;
        let (tag, slot) = (self.reads.round << 12 | off as u64, off % SLOTS);
        if self.reads.at[slot] != tag {
            let window = if off <= 0xff0 && next(MAX_LEN as u32 - 1).is_some() { self.fetch.window(at) } else { None };
            let insn = match window {
                Some(w) => {
                    let insn = decode_window(size, w);
                    self.reads.note(off, insn.map_or(MAX_LEN, |i| i.len as usize), w);
                    insn
                }
                None => {
                    let mut missing = false;
                    let insn = decode_as::<()>(size, |i| {
                        let b = next(i).and_then(|a| self.byte(a));
                        missing |= b.is_none();
                        b.ok_or(())
                    });
                    if missing {
                        return Err(true);
                    }
                    insn.ok()
                }
            };
            self.reads.insns[slot] = insn.and_then(check).ok_or(false)?;
            self.reads.at[slot] = tag;
        }
        Ok(self.reads.insns[slot])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Page<'a>(&'a [u8; 0x1000], bool);

    impl Fetch for Page<'_> {
        fn byte(&mut self, at: u64) -> Option<u8> {
            self.0.get(at as usize).copied()
        }

        fn window(&mut self, at: u64) -> Option<u128> {
            self.1.then(|| u128::from_le_bytes(self.0[at as usize..][..16].try_into().unwrap()))
        }
    }

    fn read(reads: &mut Reads, page: &[u8; 0x1000], at: &[u64], windows: bool) -> Vec<Result<Insn, bool>> {
        let mut code = Code::new(reads, 0, Page(page, windows));
        at.iter().map(|&a| code.insn(a, CodeSize::Bits32, |i| Some(a + i as u64), Some)).collect()
    }

    #[test]
    fn code_is_the_same_by_byte_and_by_window() {
        let mut page = [0x90; 0x1000];
        for (i, b) in page.iter_mut().enumerate() {
            *b = (i as u32).wrapping_mul(0x9e37_79b1).to_be_bytes()[0];
        }
        for start in (0..0xff0).step_by(3) {
            let at = [start, start + 1, start + 5, start];
            let (mut a, mut b) = (Reads::default(), Reads::default());
            let (x, y) = (read(&mut a, &page, &at, true), read(&mut b, &page, &at, false));
            assert_eq!(x, y, "at {start:#x}");
            if x.iter().all(|i| i.is_ok()) {
                assert_eq!((a.seen, a.source().unwrap().data), (b.seen, b.source().unwrap().data), "at {start:#x}");
            }
        }
    }

    #[test]
    fn a_source_has_all_that_was_read_up_to_the_end_of_the_page() {
        let mut page = [0x90; 0x1000];
        page[0xfc0] = 0x91;
        let mut reads = Reads::default();
        let all: Vec<u64> = (0xfc0..0x1000).collect();
        read(&mut reads, &page, &all, true);
        let source = reads.source().unwrap();
        assert_eq!((source.runs, &source.data[..4], &source.data[4..]), (1, &[0xc0, 0x0f, 64, 0][..], &page[0xfc0..]));
        read(&mut reads, &page, &[0x7f, 0x100], true);
        let source = reads.source().unwrap();
        assert_eq!((source.runs, &source.data[..8]), (2, &[0x7f, 0, 1, 0, 0, 1, 1, 0][..]));
    }

    #[test]
    fn a_source_matches_only_pages_with_the_bytes_that_were_read() {
        let mut page = [0x90; 0x1000];
        page[0x3c..0x41].copy_from_slice(&[0xb8, 1, 2, 3, 4]);
        let mut reads = Reads::default();
        read(&mut reads, &page, &[0x3c, 0x800], true);
        let source = reads.source().unwrap();
        for (at, matches) in [(0x3b, true), (0x3c, false), (0x40, false), (0x41, true), (0x800, false), (0x801, true)] {
            let mut other = page;
            other[at] ^= 0xff;
            assert_eq!(source.matches(&other), matches, "{at:#x}");
        }
    }

    #[test]
    fn code_that_changed_while_it_was_read_has_no_source() {
        let mut n = 0;
        let mut reads = Reads::default();
        let mut code = Code::new(&mut reads, 0, |_| {
            n += 1;
            Some(n)
        });
        code.byte(5);
        code.byte(5);
        assert!(reads.source().is_none());
    }

    #[test]
    fn code_on_two_pages_has_no_source() {
        let page = [0xb8; 0x1000];
        let mut reads = Reads::default();
        assert_eq!(read(&mut reads, &page, &[0xffe], true), [Err(true)]);
        assert!(reads.source().is_none());
    }
}
