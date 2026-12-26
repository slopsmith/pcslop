//! Sample formats of the guest's buffers, and their way to the host output.

use crate::{AudioOut, DmaMemory};

const CHUNK: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Format {
    /// 16-bit signed samples instead of 8-bit unsigned ones.
    pub wide: bool,
    pub stereo: bool,
}

impl Format {
    pub const STEREO_16: Format = Format { wide: true, stereo: true };

    pub fn frame_bytes(self) -> usize {
        (1 + self.wide as usize) * (1 + self.stereo as usize)
    }

    /// The byte that silence consists of.
    pub fn silence(self) -> u8 {
        if self.wide { 0 } else { 0x80 }
    }

    fn decode(self, frame: &[u8]) -> [i16; 2] {
        let sample = |i: usize| if self.wide { i16::from_le_bytes([frame[2 * i], frame[2 * i + 1]]) } else { ((frame[i] ^ 0x80) as i8 as i16) << 8 };
        [sample(0), sample(self.stereo as usize)]
    }
}

/// Plays `len` bytes of guest memory at `addr`. `carry` keeps the start of a
/// frame that continues in the next buffer.
#[allow(clippy::too_many_arguments)]
pub(crate) fn play(out: &mut dyn AudioOut, carry: &mut Vec<u8>, format: Format, rate: u32, gain: [f32; 2], mem: &mut dyn DmaMemory, addr: u32, len: u32) {
    let mut buf = [0u8; CHUNK];
    let size = format.frame_bytes();
    let mut frames = Vec::with_capacity(CHUNK / size + 1);
    for at in (0..len).step_by(CHUNK) {
        let n = (len - at).min(CHUNK as u32) as usize;
        mem.read_phys(addr.wrapping_add(at), &mut buf[..n]);
        carry.extend_from_slice(&buf[..n]);
        let whole = carry.len() - carry.len() % size;
        frames.clear();
        frames.extend(carry[..whole].chunks_exact(size).map(|f| {
            let [l, r] = format.decode(f);
            [(l, gain[0]), (r, gain[1])].map(|(v, g)| (v as f32 * g).clamp(i16::MIN as f32, i16::MAX as f32) as i16)
        }));
        carry.drain(..whole);
        out.push(rate, &frames);
    }
}

/// Fills `len` bytes of guest memory at `addr` with `byte`.
pub(crate) fn fill(mem: &mut dyn DmaMemory, addr: u32, len: u32, byte: u8) {
    let buf = [byte; CHUNK];
    for at in (0..len).step_by(CHUNK) {
        mem.write_phys(addr.wrapping_add(at), &buf[..(len - at).min(CHUNK as u32) as usize]);
    }
}
