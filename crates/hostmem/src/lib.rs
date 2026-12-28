//! Page-aligned host memory that a Hypervisor.framework VM can map.

use std::ffi::{c_int, c_uint};
use std::io::{Error, ErrorKind, Result};
use std::ops::{Deref, DerefMut};

const PAGE: usize = 16 << 10;

const VM_FLAGS_ANYWHERE: c_int = 1;
const VM_INHERIT_NONE: c_uint = 2;
const READ_WRITE: c_int = 3;
const MAP_MEM_NAMED_CREATE: c_int = 0x2_0000;
const MAP_MEM_LEDGER_TAGGED: c_int = 0x2000;

unsafe extern "C" {
    static mach_task_self_: c_uint;
    fn mach_make_memory_entry_64(task: c_uint, size: *mut u64, offset: u64, permission: c_int, entry: *mut c_uint, parent: c_uint) -> c_int;
    #[rustfmt::skip]
    fn mach_vm_map(task: c_uint, address: *mut u64, size: u64, mask: u64, flags: c_int, entry: c_uint, offset: u64, copy: c_int, protection: c_int, max_protection: c_int, inheritance: c_uint) -> c_int;
    fn mach_vm_deallocate(task: c_uint, address: u64, size: u64) -> c_int;
    fn mach_port_deallocate(task: c_uint, name: c_uint) -> c_int;
}

/// Zeroed memory that macOS counts once for this process. It counts ordinary
/// memory again for each VM that maps it.
pub struct HostMemory {
    ptr: *mut u8,
    len: usize,
    borrowed: bool,
}

// SAFETY: it owns the memory, or whoever made it vouched for that.
unsafe impl Send for HostMemory {}

impl HostMemory {
    /// At least `len` bytes, in whole host pages.
    pub fn new(len: usize) -> Result<HostMemory> {
        let len = len.max(1).next_multiple_of(PAGE);
        let check = |code: c_int| if code == 0 { Ok(()) } else { Err(Error::new(ErrorKind::OutOfMemory, format!("Mach error {code}"))) };
        let (mut size, mut entry, mut at) = (len as u64, 0, 0);
        // SAFETY: the kernel picks the address, so no other mapping is replaced.
        unsafe {
            let task = mach_task_self_;
            check(mach_make_memory_entry_64(task, &mut size, 0, READ_WRITE | MAP_MEM_NAMED_CREATE | MAP_MEM_LEDGER_TAGGED, &mut entry, 0))?;
            let mapped = mach_vm_map(task, &mut at, len as u64, 0, VM_FLAGS_ANYWHERE, entry, 0, 0, READ_WRITE, READ_WRITE, VM_INHERIT_NONE);
            mach_port_deallocate(task, entry);
            check(mapped)?;
        }
        Ok(HostMemory { ptr: at as *mut u8, len, borrowed: false })
    }

    /// The `len` bytes at `ptr`, which belong to someone else.
    ///
    /// # Safety
    /// They must stay valid and in place for as long as the result lives, and
    /// its owner must expect others to change them.
    pub unsafe fn borrowed(ptr: *mut u8, len: usize) -> HostMemory {
        HostMemory { ptr, len, borrowed: true }
    }

    pub fn as_ptr(&self) -> *mut u8 {
        self.ptr
    }
}

impl Deref for HostMemory {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: the mapping is `len` bytes long and lives as long as `self`.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl DerefMut for HostMemory {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as in `deref`.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for HostMemory {
    fn drop(&mut self) {
        if self.borrowed {
            return;
        }
        // SAFETY: nothing else uses the mapping.
        unsafe { mach_vm_deallocate(mach_task_self_, self.ptr as u64, self.len as u64) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_is_zeroed_writable_and_in_whole_pages() {
        let mut m = HostMemory::new(PAGE + 1).unwrap();
        assert_eq!((m.len(), m.as_ptr() as usize % PAGE), (2 * PAGE, 0));
        assert!(m.iter().all(|&b| b == 0));
        m[2 * PAGE - 1] = 7;
        assert_eq!(m[2 * PAGE - 1], 7);
    }

    #[test]
    fn borrowed_memory_outlives_the_borrower() {
        let mut m = HostMemory::new(PAGE).unwrap();
        // SAFETY: `m` lives longer.
        let mut b = unsafe { HostMemory::borrowed(m.as_ptr(), m.len()) };
        b[3] = 9;
        drop(b);
        assert_eq!(m[3], 9);
        m[3] = 1;
    }
}
