//! The recording engines: each writes 16-bit samples into a ring in guest memory.

use snapshot::Snap;
use sound::DmaMemory;

/// Bytes of a ring for each code of the buffer size registers.
fn ring_bytes(code: u32) -> u32 {
    match code & 0x1f {
        0 => 0,
        n => [384, 448, 512, 640][(n as usize - 1) % 4] << ((n - 1) / 4),
    }
}

/// Which marks of its ring a recording passed.
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub struct Marks {
    pub half: bool,
    pub full: bool,
}

#[derive(Snap, Default)]
pub struct Capture {
    pub base: u32,
    pub size: u32,
    /// Bytes into the ring where the next sample goes.
    pub index: u32,
    pending: Vec<u8>,
}

impl Capture {
    pub fn set_size(&mut self, code: u32) {
        self.size = code & 0x1f;
        self.index = 0;
        self.pending.clear();
    }

    pub fn on(&self) -> bool {
        self.size != 0
    }

    pub fn push(&mut self, sample: i16) {
        self.pending.extend(sample.to_le_bytes());
    }

    /// Writes what was recorded since the last call, up to the next mark. What
    /// comes after a mark waits, so that a driver finds the index right at it.
    pub fn flush(&mut self, mem: &mut dyn DmaMemory) -> Marks {
        let mut marks = Marks::default();
        let half = ring_bytes(self.size) / 2;
        if half == 0 {
            self.pending.clear();
            return marks;
        }
        let mut written = 0;
        while written < self.pending.len() {
            let chunk = (self.pending.len() - written).min((half - self.index % half) as usize);
            mem.write_phys((self.base & !0xfff).wrapping_add(self.index), &self.pending[written..][..chunk]);
            written += chunk;
            self.index += chunk as u32;
            if self.index.is_multiple_of(half) {
                marks.half |= self.index == half;
                marks.full |= self.index != half;
                self.index %= 2 * half;
                if self.pending.len() - written < half as usize {
                    break;
                }
            }
        }
        self.pending.drain(..written);
        marks
    }
}
