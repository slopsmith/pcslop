//! Guest RAM, which the JIT maps into its VM.

use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU32, Ordering};

use hostmem::HostMemory;

pub struct Ram(HostMemory);

impl Ram {
    pub fn new(len: usize) -> Ram {
        Ram(HostMemory::new(len).expect("out of memory allocating guest RAM"))
    }

    /// Writes `new` at the aligned offset `at` where that still holds `old`,
    /// as one access that other CPUs cannot get between.
    pub fn replace32(&mut self, at: usize, old: u32, new: u32) -> bool {
        assert!(at.is_multiple_of(4) && at + 4 <= self.len());
        // SAFETY: the offset is inside the allocation and aligned.
        let word = unsafe { AtomicU32::from_ptr(self.as_mut_ptr().add(at) as *mut u32) };
        word.compare_exchange(old.to_le(), new.to_le(), Ordering::SeqCst, Ordering::Relaxed).is_ok()
    }

    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        self.0.as_ptr()
    }
}

impl Deref for Ram {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl DerefMut for Ram {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.0
    }
}
