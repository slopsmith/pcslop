//! Drawing into system memory. The backends only draw into VRAM, so a colour
//! buffer behind the GART is copied to a staging area after the guest's VRAM
//! for the draw, and the pixels that changed are copied back.

use super::*;

/// Bytes of staging area that follow the guest's VRAM.
pub(crate) const STAGING: usize = 32 << 20;

/// A colour buffer in system memory with the rows a draw may touch.
#[derive(Default)]
pub(super) struct Staged {
    index: usize,
    /// Where row 0 would be in the staging area.
    offset: usize,
    addr: u32,
    rows: std::ops::Range<usize>,
    before: Vec<u8>,
}

impl Radeon {
    pub(super) fn staged_target(&self, index: usize) -> Option<usize> {
        self.r3d.staged.iter().find(|s| s.index == index).map(|s| s.offset)
    }

    /// Copies the colour buffers that lie in system memory to the staging
    /// area. One that does not fit is left out, and the draw skips it.
    pub(super) fn stage_targets(&mut self, mem: &mut dyn BusMemory) {
        let mut at = self.vram_size();
        for index in 0..4 {
            let r = 4 * index as u32;
            let addr = self.reg(RB3D_COLOROFFSET0 + r) & !31;
            let (pitch, out_fmt) = (self.reg(RB3D_COLORPITCH0 + r), self.reg(US_OUT_FMT_0 + r));
            let unused = index > 0 && out_fmt & 31 == OUT_FMT_UNUSED;
            if unused || pitch & 0x3ffe == 0 || self.surface_vram(addr).is_some() {
                continue;
            }
            let stride = (pitch & 0x3ffe) as usize * Layout::new(bits(pitch, 21, 4), out_fmt).bytes();
            let rows = self.target_rows();
            let end = at + rows.end * stride;
            if rows.is_empty() || end > self.vram_size() + STAGING {
                continue;
            }
            let bytes = rows.start * stride..rows.end * stride;
            let mut before = vec![0; bytes.len()];
            self.mc_read(mem, addr.wrapping_add(bytes.start as u32), &mut before);
            self.vga.vram_mut()[at + bytes.start..at + bytes.end].copy_from_slice(&before);
            self.r3d.staged.push(Staged { index, offset: at, addr: addr.wrapping_add(bytes.start as u32), rows: bytes, before });
            at = end.next_multiple_of(4096);
        }
    }

    /// Waits for the draw and copies the pixels it changed back.
    pub(super) fn land_targets(&mut self, mem: &mut dyn BusMemory) {
        if self.r3d.staged.is_empty() {
            return;
        }
        self.gpu_sync();
        for s in std::mem::take(&mut self.r3d.staged) {
            let after = self.vga.vram()[s.offset + s.rows.start..s.offset + s.rows.end].to_vec();
            let words = s.before.as_chunks::<4>().0.iter().zip(after.as_chunks::<4>().0);
            let mut run: Option<usize> = None;
            for (i, (old, new)) in words.enumerate() {
                match (old == new, run) {
                    (false, None) => run = Some(i),
                    (true, Some(start)) => {
                        self.mc_write(mem, s.addr.wrapping_add(4 * start as u32), &after[4 * start..4 * i]);
                        run = None;
                    }
                    _ => {}
                }
            }
            if let Some(start) = run {
                self.mc_write(mem, s.addr.wrapping_add(4 * start as u32), &after[4 * start..]);
            }
        }
    }

    /// The rows inside the scissor and, when nothing outside it is drawn,
    /// the first clip rectangle.
    fn target_rows(&self) -> std::ops::Range<usize> {
        let offset = self.scissor_offset();
        let [_, top, _, bottom] = self.rect(SC_SCISSOR0, SC_SCISSOR1, offset);
        let [_, clip_top, _, clip_bottom] = self.rect(SC_CLIP_0_A, SC_CLIP_0_A + 4, offset);
        let (top, bottom) = if self.reg(SC_CLIP_RULE) & 0x5555 == 0 { (top.max(clip_top), bottom.min(clip_bottom)) } else { (top, bottom) };
        top.max(0) as usize..(bottom.min(4095) + 1).max(0) as usize
    }
}
