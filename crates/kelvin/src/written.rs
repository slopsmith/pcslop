//! The pages of VRAM that the engine wrote, for a card whose VRAM is also the
//! CPU's memory.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const PAGE: usize = 0x1000;

/// A bit for each 4 KiB page, set by the card's thread and taken by the board's.
pub struct WrittenPages {
    bits: Vec<AtomicU64>,
    any: AtomicBool,
}

impl WrittenPages {
    /// For `len` bytes of VRAM.
    pub fn new(len: usize) -> WrittenPages {
        WrittenPages { bits: (0..len.div_ceil(PAGE).div_ceil(64)).map(|_| AtomicU64::new(0)).collect(), any: AtomicBool::new(false) }
    }

    /// Notes the pages from byte `start` up to `end`.
    pub fn mark(&self, start: usize, end: usize) {
        if start >= end {
            return;
        }
        let (first, last) = (start / PAGE, (end - 1) / PAGE);
        for (i, word) in self.bits.iter().enumerate().take(last / 64 + 1).skip(first / 64) {
            let from = first.max(i * 64) % 64;
            let to = last.min(i * 64 + 63) % 64;
            let mask = u64::MAX << from & u64::MAX >> (63 - to);
            if word.load(Ordering::Relaxed) & mask != mask {
                word.fetch_or(mask, Ordering::Relaxed);
            }
        }
        self.any.store(true, Ordering::Release);
    }

    pub fn any(&self) -> bool {
        self.any.load(Ordering::Acquire)
    }

    /// Calls `f` with the offset of each page noted since the last call.
    pub fn drain(&self, mut f: impl FnMut(usize)) {
        if !self.any.swap(false, Ordering::AcqRel) {
            return;
        }
        for (i, word) in self.bits.iter().enumerate() {
            let mut left = if word.load(Ordering::Relaxed) == 0 { 0 } else { word.swap(0, Ordering::Relaxed) };
            while left != 0 {
                f((i * 64 + left.trailing_zeros() as usize) * PAGE);
                left &= left - 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drained(w: &WrittenPages) -> Vec<usize> {
        let mut pages = Vec::new();
        w.drain(|at| pages.push(at / PAGE));
        pages
    }

    #[test]
    fn a_range_notes_every_page_it_touches_once() {
        let w = WrittenPages::new(256 * PAGE);
        w.mark(5 * PAGE + 4095, 6 * PAGE + 1);
        w.mark(5 * PAGE, 5 * PAGE);
        w.mark(62 * PAGE, 130 * PAGE);
        w.mark(255 * PAGE, 256 * PAGE);
        let wanted: Vec<usize> = [5, 6].into_iter().chain(62..130).chain([255]).collect();
        assert_eq!(drained(&w), wanted);
        assert!(!w.any() && drained(&w).is_empty());
    }

    #[test]
    fn a_range_past_the_end_notes_only_pages_that_exist() {
        let w = WrittenPages::new(64 * PAGE);
        w.mark(63 * PAGE, 900 * PAGE);
        assert_eq!(drained(&w), [63]);
    }
}
