//! Buffers that lie scattered over pages of guest memory. A list in memory has
//! eight bytes for each 4 KB page: its address, then control bits.

use sound::DmaMemory;

pub const PAGE: u32 = 0x1000;

pub fn read_u32(mem: &mut dyn DmaMemory, address: u32) -> u32 {
    let mut word = [0; 4];
    mem.read_phys(address, &mut word);
    u32::from_le_bytes(word)
}

/// Where a list of pages is, and the last entry that counts.
#[derive(Clone, Copy)]
pub struct Pages {
    pub list: u32,
    pub last: u32,
}

impl Pages {
    fn chunks(self, mem: &mut dyn DmaMemory, at: u32, len: usize, mut each: impl FnMut(&mut dyn DmaMemory, u32, std::ops::Range<usize>)) {
        let mut done = 0;
        while done < len {
            let at = at.wrapping_add(done as u32);
            let (page, offset) = (at / PAGE, at % PAGE);
            if page > self.last {
                return;
            }
            let address = read_u32(mem, self.list.wrapping_add(page * 8));
            let end = len.min(done + (PAGE - offset) as usize);
            each(mem, address.wrapping_add(offset), done..end);
            done = end;
        }
    }

    /// Reads from byte `at` of the buffer. What lies behind its end stays as it is in `buf`.
    pub fn read(self, mem: &mut dyn DmaMemory, at: u32, buf: &mut [u8]) {
        let len = buf.len();
        self.chunks(mem, at, len, |mem, address, range| mem.read_phys(address, &mut buf[range]));
    }

    pub fn write(self, mem: &mut dyn DmaMemory, at: u32, buf: &[u8]) {
        self.chunks(mem, at, buf.len(), |mem, address, range| mem.write_phys(address, &buf[range]));
    }
}
