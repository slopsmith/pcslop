//! Fills the parts of the Z buffer that a driver cleared only in ZMASK, the
//! on-chip RAM where 0 makes a tile read as `ZB_DEPTHCLEARVALUE`.
//!
//! The mask does not know the Z buffer's height, so only blocks inside the
//! scissor may be filled: others can lie past the end of a small Z buffer.
//! Block sizes as in Mesa's r300_texture_desc.c (Marek Olšák and the Mesa authors).

use super::regs::*;
use crate::{Chip, Radeon};

/// Dwords of ZMASK RAM a fresh mask holds: 4096 for each of R300's two Z pipes.
const DWORDS: usize = 2 * 4096;
/// How far a clear may grow the mask. The RAM's real size is undocumented;
/// Catalyst puts a 512x512 Z buffer's mask at 0x5b00.
const MAX_DWORDS: usize = 1 << 17;
/// Width and height in pixels that a dword covers on the R300.
const R300_BLOCK: (usize, usize) = (32, 16);

#[derive(snapshot::Snap)]
pub(crate) struct ZMask {
    words: Vec<u32>,
    /// Some dword is 0 and waits for its clear value.
    cleared: bool,
}

impl Default for ZMask {
    fn default() -> Self {
        ZMask { words: vec![u32::MAX; DWORDS], cleared: false }
    }
}

impl ZMask {
    /// 3D_CLEAR_ZMASK: sets `count` dwords from `start` to `value`.
    pub fn clear(&mut self, start: u32, count: u32, value: u32) {
        let start = (start as usize).min(MAX_DWORDS);
        let end = start.saturating_add(count as usize).min(MAX_DWORDS);
        if end > self.words.len() {
            self.words.resize(end, u32::MAX);
        }
        self.words[start..end].fill(value);
        self.cleared |= value == 0 && start < end;
    }
}

/// A run of Z buffer blocks to fill: byte offset in VRAM, bytes per row,
/// bytes to write in each row, rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Fill {
    pub offset: usize,
    pub stride: usize,
    pub width: usize,
    pub rows: usize,
}

impl Radeon {
    fn zmask_block(&self) -> (usize, usize) {
        match self.chip {
            Chip::Rv370 if self.reg(GB_Z_PEQ_CONFIG) & Z_PEQ_SIZE_8_8 != 0 => (32, 32),
            Chip::Rv370 => (16, 16),
            Chip::R300 | Chip::Rv530 => R300_BLOCK,
        }
    }

    /// Writes the clear value into the Z buffer blocks the mask says are
    /// cleared, if the next draw reads them.
    pub(crate) fn resolve_zmask(&mut self) {
        if !self.r3d.zmask.cleared || self.reg(ZB_BW_CNTL) & FAST_FILL == 0 || self.reg(ZB_CNTL) & 3 == 0 {
            return;
        }
        let Some(base) = self.surface_vram(self.reg(ZB_DEPTHOFFSET) & !31) else { return };
        let pitch = (self.reg(ZB_DEPTHPITCH) & 0x3ffc) as usize;
        let mask_pitch = (self.reg(ZB_ZMASK_PITCH) & 0x3ffe) as usize;
        let mask_offset = self.reg(ZB_ZMASK_OFFSET) as usize;
        let bpp = if self.reg(ZB_FORMAT) & 15 < 2 { 2 } else { 4 };
        let value = self.reg(ZB_DEPTHCLEARVALUE);
        let scissor = self.rect(SC_SCISSOR0, SC_SCISSOR1, self.scissor_offset());
        let block = self.zmask_block();
        let fills = take_cleared(&mut self.r3d.zmask, base, pitch, mask_offset, mask_pitch, block, bpp, scissor);
        let vram_len = self.guest_vram().len();
        let fills: Vec<Fill> = fills.into_iter().filter_map(|f| clip(f, vram_len)).collect();
        if fills.is_empty() {
            return;
        }
        if let Some(m) = self.metal.as_mut()
            && fills.iter().all(|f| m.fill(*f, bpp, value))
        {
            self.vga.touch();
            return;
        }
        self.gpu_sync();
        let vram = self.guest_vram();
        for f in fills {
            fill_cpu(vram, f, bpp, value);
        }
        self.vga.touch();
    }
}

/// Marks every cleared dword from `mask_offset` on whose block meets `scissor`
/// (inclusive x0, y0, x1, y1 in pixels) uncompressed and returns the Z buffer rows it covered
/// inside the scissor, with blocks next to each other in a row merged.
#[allow(clippy::too_many_arguments)]
pub(crate) fn take_cleared(
    z: &mut ZMask,
    base: usize,
    pitch: usize,
    mask_offset: usize,
    mask_pitch: usize,
    (block_w, block_h): (usize, usize),
    bpp: usize,
    scissor: [i32; 4],
) -> Vec<Fill> {
    let per_row = mask_pitch / block_w;
    if per_row == 0 || pitch == 0 {
        return Vec::new();
    }
    let [sx0, sy0, sx1, sy1] = scissor.map(|v| v.max(0) as usize);
    let (sx1, sy1) = ((sx1 + 1).min(pitch), sy1 + 1);
    let mut fills: Vec<Fill> = Vec::new();
    let mut left = false;
    for (i, w) in z.words.iter_mut().enumerate() {
        if *w != 0 {
            continue;
        }
        let Some(d) = i.checked_sub(mask_offset) else {
            left = true;
            continue;
        };
        let (bx, by) = (d % per_row * block_w, d / per_row * block_h);
        let (x0, x1) = (bx.max(sx0), (bx + block_w).min(sx1));
        let (y0, y1) = (by.max(sy0), (by + block_h).min(sy1));
        if x0 >= x1 || y0 >= y1 {
            left = true;
            continue;
        }
        *w = u32::MAX;
        let width = (x1 - x0) * bpp;
        let offset = base + (y0 * pitch + x0) * bpp;
        let rows = y1 - y0;
        match fills.last_mut() {
            Some(f) if f.offset + f.width == offset && f.rows == rows => f.width += width,
            _ => fills.push(Fill { offset, stride: pitch * bpp, width, rows }),
        }
    }
    z.cleared = left;
    fills
}

fn clip(mut f: Fill, len: usize) -> Option<Fill> {
    if f.offset + f.width > len {
        return None;
    }
    f.rows = f.rows.min((len - f.offset - f.width) / f.stride + 1);
    Some(f)
}

pub(crate) fn fill_cpu(vram: &mut [u8], f: Fill, bpp: usize, value: u32) {
    for r in 0..f.rows {
        let row = &mut vram[f.offset + r * f.stride..][..f.width];
        for px in row.chunks_exact_mut(bpp) {
            px.copy_from_slice(&value.to_le_bytes()[..bpp]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVERYWHERE: [i32; 4] = [0, 0, 8191, 8191];

    #[test]
    fn each_dword_covers_32x16_pixels_row_by_row_and_neighbours_merge() {
        let mut z = ZMask::default();
        z.clear(1, 2, 0);
        z.clear(45, 1, 0);
        let fills = take_cleared(&mut z, 0x1000, 1440, 0, 1440, R300_BLOCK, 4, EVERYWHERE);
        assert_eq!(
            fills,
            [
                Fill { offset: 0x1000 + 32 * 4, stride: 1440 * 4, width: 64 * 4, rows: 16 },
                Fill { offset: 0x1000 + 16 * 1440 * 4, stride: 1440 * 4, width: 32 * 4, rows: 16 },
            ]
        );
        assert!(take_cleared(&mut z, 0x1000, 1440, 0, 1440, R300_BLOCK, 4, EVERYWHERE).is_empty());
    }

    #[test]
    fn the_rv370s_dwords_follow_its_one_pipe_and_its_tile_size() {
        let mut r = Radeon::new(Chip::Rv370, vec![0x55, 0xaa]);
        assert_eq!(r.zmask_block(), (16, 16));
        r.regs[GB_Z_PEQ_CONFIG as usize / 4] = Z_PEQ_SIZE_8_8;
        assert_eq!(r.zmask_block(), (32, 32));
        let mut z = ZMask::default();
        z.clear(0, 32 * 24, 0);
        let fills = take_cleared(&mut z, 0, 1024, 0, 1024, r.zmask_block(), 4, [0, 0, 1023, 767]);
        assert_eq!(fills.iter().map(|f| f.width / 4 * f.rows).sum::<usize>(), 1024 * 768);
    }

    #[test]
    fn a_nonzero_clear_leaves_tiles_reading_from_memory() {
        let mut z = ZMask::default();
        z.clear(0, 0xa05, u32::MAX);
        assert!(!z.cleared);
        z.clear(0, 0xa05, 0);
        z.clear(0, 0xa05, u32::MAX);
        assert!(take_cleared(&mut z, 0, 1440, 0, 1440, R300_BLOCK, 4, EVERYWHERE).is_empty());
    }

    #[test]
    fn only_blocks_inside_the_scissor_are_filled_and_the_rest_stay_cleared() {
        let mut z = ZMask::default();
        z.clear(0, 4096, 0);
        let fills = take_cleared(&mut z, 0x1000, 288, 0, 256, R300_BLOCK, 4, [0, 0, 255, 255]);
        let end = fills.iter().map(|f| f.offset + (f.rows - 1) * f.stride + f.width).max().unwrap();
        assert_eq!(end, 0x1000 + (255 * 288 + 256) * 4, "nothing past the 256x256 scissor");
        assert!(z.cleared);
        let rest = take_cleared(&mut z, 0x1000, 640, 0, 640, R300_BLOCK, 4, [0, 0, 639, 479]);
        assert!(!rest.is_empty());
    }

    #[test]
    fn a_z_buffer_reads_its_own_part_of_the_mask_from_zb_zmask_offset() {
        let mut z = ZMask::default();
        z.clear(0x5b00, 0x200, 0);
        let fills = take_cleared(&mut z, 0x1000, 544, 0x5b00, 512, R300_BLOCK, 4, [0, 0, 511, 511]);
        let covered: usize = fills.iter().map(|f| f.width / 4 * f.rows).sum();
        assert_eq!(covered, 512 * 512, "a 512x512 Z buffer at mask offset 0x5b00 is not fully cleared");
        assert_eq!(fills[0].offset, 0x1000, "the dword at the mask offset is not the top left block");
        assert!(!z.cleared);
    }
}
