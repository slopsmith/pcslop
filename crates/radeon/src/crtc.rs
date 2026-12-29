//! The primary CRTC in extended mode: timing, scanout and the vertical blank.

use crate::{Chip, Radeon};
use crate::regs::*;

pub(crate) const FRAME_NS: u64 = 1_000_000_000 / 60;
const MAX_DIM: u32 = 4096;

/// Scanout parameters of the primary CRTC, decoded from its registers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    pub bits: u32,
    /// Bytes from one line to the next.
    pub pitch: u32,
    /// VRAM byte offset of the top-left pixel.
    pub offset: u32,
    pub double_scan: bool,
}

impl Radeon {
    pub(crate) fn reg(&self, r: u32) -> u32 {
        self.regs[r as usize / 4]
    }

    /// True while the CRTC scans out from its own registers instead of the VGA's.
    pub fn extended(&self) -> bool {
        match self.chip {
            Chip::R300 | Chip::Rv370 => self.reg(CRTC_GEN_CNTL) & CRTC_EXT_DISP_EN != 0,
            Chip::Rv530 => self.avivo_extended(),
        }
    }

    /// The register that holds the address of the picture on screen.
    pub(crate) fn flip_reg(&self) -> u32 {
        match self.chip {
            Chip::R300 | Chip::Rv370 => CRTC_OFFSET,
            Chip::Rv530 => self.avivo_flip_reg(),
        }
    }

    pub fn mode(&self) -> Option<Mode> {
        if self.chip == Chip::Rv530 {
            return self.avivo_mode();
        }
        let ctl = self.reg(CRTC_GEN_CNTL);
        let bits: u32 = match (ctl >> 8) & 0xf {
            2 => 8,
            3 => 15,
            4 => 16,
            5 => 24,
            6 => 32,
            _ => return None,
        };
        let double_scan = ctl & CRTC_DBL_SCAN_EN != 0;
        let width = (((self.reg(CRTC_H_TOTAL_DISP) >> 16) & 0x1ff) + 1) * 8;
        let mut height = ((self.reg(CRTC_V_TOTAL_DISP) >> 16) & 0x7ff) + 1;
        if double_scan {
            height /= 2;
        }
        let bytes = bits.div_ceil(8);
        let pitch = (self.reg(CRTC_PITCH) & 0x7ff) * 8 * bytes;
        let mut offset = self.vram_offset(self.shown_offset());
        if self.reg(CRTC_OFFSET_CNTL) & R300_CRTC_X_Y_MODE_EN != 0 {
            let xy = self.reg(R300_CRTC_TILE_X0_Y0);
            let (x, y) = (xy & 0xfff, (xy >> 16) & 0xfff);
            offset = offset.wrapping_add(y * pitch + x * bytes) % self.vram_size() as u32;
        }
        (width <= MAX_DIM && height <= MAX_DIM && height > 0).then_some(Mode { width, height, bits, pitch, offset, double_scan })
    }

    /// VRAM offset of a CRTC or cursor offset, which count from
    /// DISPLAY_BASE_ADDR in the memory controller's address space.
    fn vram_offset(&self, off: u32) -> u32 {
        let fb_start = (self.reg(MC_FB_LOCATION) & 0xffff) << 16;
        let mc = self.reg(DISPLAY_BASE_ADDR).wrapping_add(off & 0x07ff_ffff);
        mc.wrapping_sub(fb_start) % self.vram_size() as u32
    }

    /// Scanline the CRTC is on now, from its vertical total and a 60 Hz frame.
    pub(crate) fn vline(&self) -> u32 {
        let total = match self.chip {
            Chip::R300 | Chip::Rv370 => (self.reg(CRTC_V_TOTAL_DISP) & 0x7ff) + 1,
            Chip::Rv530 => self.avivo_v_total(),
        };
        ((self.now_ns % FRAME_NS) * total as u64 / FRAME_NS) as u32
    }

    pub(crate) fn in_vblank(&self) -> bool {
        if self.chip == Chip::Rv530 {
            return self.avivo_in_vblank();
        }
        let disp = (self.reg(CRTC_V_TOTAL_DISP) >> 16) & 0x7ff;
        disp == 0 || self.vline() > disp
    }

    pub(crate) fn frame(&self) -> u64 {
        self.now_ns / FRAME_NS
    }

    pub(crate) fn next_frame_ns(&self) -> u64 {
        (self.frame() + 1) * FRAME_NS
    }

    /// The picture in extended modes, or None without waiting if `wait` is
    /// false and queued Metal work still draws into it.
    pub(crate) fn render_extended(&mut self, out: &mut Vec<u32>, wait: bool) -> Option<Option<(u32, u32)>> {
        let blanked = match self.chip {
            Chip::R300 | Chip::Rv370 => self.reg(CRTC_GEN_CNTL) & CRTC_EN == 0 || self.reg(CRTC_EXT_CNTL) & CRTC_DISPLAY_DIS != 0,
            Chip::Rv530 => self.avivo_blanked(),
        };
        if blanked {
            return Some(None);
        }
        let Some(m) = self.mode() else { return Some(None) };
        let shown = m.offset as usize..m.offset as usize + m.pitch as usize * m.height as usize;
        if self.metal.as_mut().is_some_and(|g| g.writes_pending(shown.start, shown.end)) {
            if !wait {
                return None;
            }
            self.gpu_sync();
        }
        let pal = match (m.bits, self.chip) {
            (8, Chip::R300 | Chip::Rv370) => self.vga.palette256(),
            (8, Chip::Rv530) => self.avivo_palette(),
            _ => [0; 256],
        };
        let vram = self.vram();
        let (w, h) = (m.width as usize, m.height as usize);
        out.clear();
        out.resize(w * h, 0);
        let bytes_pp = match m.bits {
            8 => 1,
            15 | 16 => 2,
            24 => 3,
            _ => 4,
        };
        let row_bytes = w * bytes_pp;
        let mut wrapped = Vec::new();
        for (y, row) in out.chunks_exact_mut(w).enumerate() {
            let base = m.offset as usize + y * m.pitch as usize;
            let src = match vram.get(base..base + row_bytes) {
                Some(s) => s,
                None => {
                    wrapped.clear();
                    wrapped.extend((base..base + row_bytes).map(|i| vram[i % vram.len()]));
                    &wrapped
                }
            };
            convert_row(m.bits, src, row, &pal);
        }
        let cursor = match self.chip {
            Chip::R300 | Chip::Rv370 => self.crtc_cursor(),
            Chip::Rv530 => self.avivo_cursor(),
        };
        if let Some(c) = cursor {
            self.draw_cursor(out, &m, &c);
        }
        Some(Some((m.width, m.height)))
    }
}

fn convert_row(bits: u32, src: &[u8], out: &mut [u32], pal: &[u32; 256]) {
    match bits {
        8 => out.iter_mut().zip(src).for_each(|(o, &i)| *o = pal[i as usize]),
        15 => out.iter_mut().zip(src.as_chunks::<2>().0).for_each(|(o, b)| {
            let v = u16::from_le_bytes([b[0], b[1]]) as u32;
            *o = expand5(v >> 10) << 16 | expand5(v >> 5) << 8 | expand5(v);
        }),
        16 => out.iter_mut().zip(src.as_chunks::<2>().0).for_each(|(o, b)| {
            let v = u16::from_le_bytes([b[0], b[1]]) as u32;
            *o = expand5(v >> 11) << 16 | expand6(v >> 5) << 8 | expand5(v);
        }),
        30 => out.iter_mut().zip(src.as_chunks::<4>().0).for_each(|(o, b)| {
            let v = u32::from_le_bytes(*b);
            *o = (v >> 22 & 0xff) << 16 | (v >> 12 & 0xff) << 8 | v >> 2 & 0xff;
        }),
        24 => out.iter_mut().zip(src.as_chunks::<3>().0).for_each(|(o, b)| *o = (b[2] as u32) << 16 | (b[1] as u32) << 8 | b[0] as u32),
        _ => out.iter_mut().zip(src.as_chunks::<4>().0).for_each(|(o, b)| *o = u32::from_le_bytes([b[0], b[1], b[2], 0])),
    }
}

fn expand5(v: u32) -> u32 {
    let v = v & 31;
    (v << 3) | (v >> 2)
}

fn expand6(v: u32) -> u32 {
    let v = v & 63;
    (v << 2) | (v >> 4)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum CursorKind {
    /// Two bits a pixel, lowest first: one of these colors, the screen or its
    /// inverse. The manual's 16 AND bits, then 16 XOR bits, is not what drivers write.
    Mono([u32; 2]),
    /// Bit 31 keeps the screen pixel, then the low 24 bits are XORed on.
    AndXor,
    Premultiplied,
    Alpha,
}

/// A hardware cursor, whose lines are 64 pixels apart in VRAM.
pub(crate) struct Cursor {
    pub kind: CursorKind,
    pub left: i32,
    pub top: i32,
    /// Columns and lines not shown.
    pub skip: (u32, u32),
    pub size: (u32, u32),
    /// VRAM offset of the image.
    pub base: usize,
}

impl Radeon {
    fn crtc_cursor(&self) -> Option<Cursor> {
        let ctl = self.reg(CRTC_GEN_CNTL);
        let kind = match (ctl >> 20) & 7 {
            1 => CursorKind::AndXor,
            2 => CursorKind::Premultiplied,
            _ => return None,
        };
        let posn = self.reg(CUR_HORZ_VERT_POSN);
        let hot = self.reg(CUR_HORZ_VERT_OFF);
        let skip = ((hot >> 16) & 0x3f, hot & 0x3f);
        (ctl & CRTC_CUR_EN != 0).then(|| Cursor {
            kind,
            left: ((posn >> 16) & 0x3fff) as i32 - skip.0 as i32,
            top: (posn & 0xfff) as i32 - skip.1 as i32,
            skip,
            size: (64, 64),
            // CUR_OFFSET is already past the lines skipped.
            base: (self.vram_offset(self.reg(CUR_OFFSET)) as usize).wrapping_sub(skip.1 as usize * 256),
        })
    }

    fn draw_cursor(&self, out: &mut [u32], m: &Mode, c: &Cursor) {
        let vram = self.vram();
        let byte = |off: usize| vram[c.base.wrapping_add(off) % vram.len()];
        for j in c.skip.1..c.size.1 {
            let y = c.top + j as i32;
            for i in c.skip.0..c.size.0 {
                let x = c.left + i as i32;
                if !(0..m.width as i32).contains(&x) || !(0..m.height as i32).contains(&y) {
                    continue;
                }
                let dst = &mut out[y as usize * m.width as usize + x as usize];
                let (i, j) = (i as usize, j as usize);
                if let CursorKind::Mono(colors) = c.kind {
                    *dst = match byte(j * 16 + i / 4) >> (i % 4 * 2) & 3 {
                        2 => *dst,
                        3 => *dst ^ 0xff_ffff,
                        solid => colors[solid as usize],
                    };
                    continue;
                }
                let at = j * 256 + i * 4;
                let src = u32::from_le_bytes([byte(at), byte(at + 1), byte(at + 2), byte(at + 3)]);
                let alpha = src >> 24;
                *dst = match c.kind {
                    CursorKind::AndXor => {
                        let keep = if src >> 31 != 0 { 0xff_ffff } else { 0 };
                        (*dst & keep) ^ (src & 0xff_ffff)
                    }
                    CursorKind::Alpha => {
                        let scale = |shift: u32| ((src >> shift & 0xff) * alpha / 255) << shift;
                        blend(scale(16) | scale(8) | scale(0), *dst, alpha)
                    }
                    _ => blend(src, *dst, alpha),
                };
            }
        }
    }
}

fn blend(src: u32, dst: u32, alpha: u32) -> u32 {
    let mut v = 0;
    for shift in [0, 8, 16] {
        let s = (src >> shift) & 0xff;
        let d = (dst >> shift) & 0xff;
        v |= (s + d * (255 - alpha) / 255).min(255) << shift;
    }
    v
}
