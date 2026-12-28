//! Scanout: the extended CRTC registers, PCRTC's start address and vertical
//! blank, the palette and the hardware cursor.
//!
//! How the registers combine into a mode follows nvidiafb's
//! drivers/video/fbdev/nvidia/nv_hw.c (Mark Vojkovich and Antonino Daplas) and
//! nouveau's dispnv04; the cursor formats follow both and envytools' rnndb. The
//! interlaced modes of the NV2A follow xemu's hw/xbox/nv2a/pgraph.

use crate::regs::*;
use crate::GeForce;

pub(crate) const FRAME_NS: u64 = 1_000_000_000 / 60;
/// NTSC's 60000/1001 fields per second, until the board's video encoder says otherwise.
pub(crate) const NV2A_FRAME_NS: u64 = 1_001_000_000 / 60;
const MAX_DIM: u32 = 4096;

/// What the display hardware scans out in its extended modes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    /// 8, 15, 16 or 32.
    pub bits: u32,
    /// Bytes from one line to the next.
    pub pitch: u32,
    /// VRAM offset of the top left pixel.
    pub offset: u32,
    pub double_scan: bool,
}

impl GeForce {
    /// Bits `(cr, bit, place)` of the CRTC registers put together on top of register `low`.
    fn crtc_field(&self, low: u8, high: &[(u8, u32, u32)]) -> u32 {
        high.iter().fold(self.vga.crtc(low) as u32, |v, &(cr, bit, place)| v | (self.vga.crtc(cr) as u32 >> bit & 1) << place)
    }

    fn v_total(&self) -> u32 {
        self.crtc_field(6, &[(7, 0, 8), (7, 5, 9), (cr::EXTRA_VERTICAL, 0, 10), (cr::EXTRA_VERTICAL_11, 0, 11)]) + 2
    }

    fn v_display(&self) -> u32 {
        self.crtc_field(0x12, &[(7, 1, 8), (7, 6, 9), (cr::EXTRA_VERTICAL, 1, 10), (cr::EXTRA_VERTICAL_11, 2, 11)]) + 1
    }

    /// True while pixels come from a packed frame buffer instead of the VGA's planes.
    pub fn extended(&self) -> bool {
        self.vga.crtc(cr::PIXEL) & 3 != 0
    }

    pub fn mode(&self) -> Option<Mode> {
        let bits = match self.vga.crtc(cr::PIXEL) & 3 {
            0 => return None,
            1 => 8,
            2 if self.reg(PRAMDAC_GENERAL_CONTROL) & GENERAL_565 != 0 => 16,
            2 => 15,
            _ => 32,
        };
        let double_scan = self.vga.crtc(9) & 0x80 != 0;
        let width = (self.crtc_field(1, &[(cr::EXTRA_HORIZONTAL, 1, 8)]) + 1) * 8;
        let width = if self.is_nv2a() { self.shown_width(width) } else { width };
        let fields = if self.is_nv2a() && self.vga.crtc(cr::INTERLACE) != cr::NOT_INTERLACED { 2 } else { 1 };
        let height = self.v_display() * fields / if double_scan { 2 } else { 1 };
        let pitch = (self.vga.crtc(0x13) as u32
            | (self.vga.crtc(cr::REPAINT_0) as u32 & 0xe0) << 3
            | (self.vga.crtc(cr::EXTRA_VERTICAL) as u32 & 0x20) << 6)
            * 8;
        let offset = self.reg(PCRTC_START);
        (width <= MAX_DIM && height <= MAX_DIM && height > 0).then_some(Mode { width, height, bits, pitch, offset, double_scan })
    }

    /// How many of `width` pixels are seen when the Xbox stretches them to a
    /// widescreen line, whose ends it cuts off.
    fn shown_width(&self, width: u32) -> u32 {
        let [line, start, end] = [PRAMDAC_FP_HDISPLAY_END, PRAMDAC_FP_HVALID_START, PRAMDAC_FP_HVALID_END].map(|r| self.reg(r) & 0xffff);
        if self.reg(PRAMDAC_FP_DEBUG_0) & FP_XSCALE_ENABLE == 0 || end <= start || end > line {
            return width;
        }
        (width * (end - start + 1)).div_ceil(line + 1)
    }

    /// The registers of the CRTC hold the start address in units of four bytes, too.
    pub(crate) fn start_from_crtc(&mut self) {
        let dwords = (self.vga.crtc(cr::START_LOW) as u32)
            | (self.vga.crtc(cr::START_HIGH) as u32) << 8
            | (self.vga.crtc(cr::REPAINT_0) as u32 & 0x1f) << 16;
        self.set_reg(PCRTC_START, dwords * 4);
    }

    /// So do they hold the cursor's address and switches.
    pub(crate) fn cursor_from_crtc(&mut self) {
        let cr = |i| self.vga.crtc(i) as u32;
        let (c0, c1) = (cr(cr::CURSOR_0), cr(cr::CURSOR_1));
        let at = (c0 & 0x7f) << 17 | (c1 & 0xfc) << 9 | cr(cr::CURSOR_2) << 24;
        let switches = [(c1 & 1, CURSOR_ENABLE), (c1 & 2, CURSOR_DOUBLE_SCAN), (c0 & 0x80, CURSOR_IN_VRAM)];
        let config = switches.iter().fold(self.reg(PCRTC_CURSOR_CONFIG), |v, &(on, bit)| if on != 0 { v | bit } else { v & !bit });
        self.set_reg(PCRTC_CURSOR, at);
        self.set_reg(PCRTC_CURSOR_CONFIG, config);
    }

    /// Changes how long a frame takes.
    pub(crate) fn set_frame_ns(&mut self, ns: u64) {
        let waiting = self.frame() > self.vblank_acked;
        self.frame_ns = ns.max(1);
        self.vblank_acked = self.frame() - (waiting && self.frame() > 0) as u64;
        self.overlay.since = self.frame();
        self.graph.restart_frame(self.frame());
    }

    pub(crate) fn frame(&self) -> u64 {
        self.now_ns / self.frame_ns
    }

    /// The scanline being shown. A frame begins with the vertical blank, which
    /// is also when the interrupt comes.
    pub(crate) fn raster(&self) -> u32 {
        let total = self.v_total().max(self.v_display() + 1);
        let into = ((self.now_ns % self.frame_ns) * total as u64 / self.frame_ns) as u32;
        (self.v_display() + into) % total
    }

    pub(crate) fn in_vblank(&self) -> bool {
        self.raster() >= self.v_display()
    }

    /// Input status 1 in extended modes, whose timing the VGA does not know.
    pub(crate) fn input_status1(&self) -> u8 {
        if self.in_vblank() { 0x09 } else { 0 }
    }

    /// The picture on screen as 0x00RRGGBB pixels.
    pub fn render(&mut self, out: &mut Vec<u32>) -> Option<(u32, u32)> {
        if !self.extended() {
            // The NV2A has no memory of its own for a VGA picture.
            return if self.is_nv2a() { None } else { self.vga.render(out) };
        }
        self.catch_up();
        let m = self.mode()?;
        if self.blanked() {
            return None;
        }
        let direct = self.reg(PRAMDAC_GENERAL_CONTROL) & GENERAL_DIRECT_COLOR == GENERAL_DIRECT_COLOR;
        let palette = self.vga.palette256();
        let lut = direct.then_some(&palette).filter(|p| !p.iter().enumerate().all(|(i, &c)| c == i as u32 * 0x01_0101));
        let (w, h) = (m.width as usize, m.height as usize);
        out.clear();
        out.resize(w * h, 0);
        let row_bytes = w * m.bits.div_ceil(8) as usize;
        let mut wrapped = Vec::new();
        let mut overlay = self.overlay_picture();
        for (y, row) in out.chunks_exact_mut(w).enumerate() {
            let base = (m.offset as usize + y * m.pitch as usize) % self.vram_size();
            let src = match self.vram().get(base..base + row_bytes) {
                Some(s) => s,
                None => {
                    wrapped.clear();
                    wrapped.extend((base..base + row_bytes).map(|i| self.vram()[i % self.vram_size()]));
                    &wrapped
                }
            };
            convert_row(m.bits, src, row, &palette);
            if let Some(lut) = lut.filter(|_| m.bits != 8) {
                for p in row.iter_mut() {
                    let [b, g, r, _] = p.to_le_bytes();
                    *p = lut[r as usize] & 0xff_0000 | lut[g as usize] & 0xff00 | lut[b as usize] & 0xff;
                }
            }
            if let Some(overlay) = &mut overlay {
                overlay.draw(y, row, |x| raw_pixel(m.bits, src, x), self.vram());
            }
        }
        self.draw_cursor(out, &m);
        Some((m.width, m.height))
    }

    /// The parts of VRAM that are on screen.
    fn shown_ranges(&self) -> [Option<(usize, usize)>; 2] {
        let shown = self.mode().map(|m| {
            let end = (m.offset as usize + m.pitch as usize * m.height as usize).min(self.vram_size());
            ((m.offset as usize).min(end), end)
        });
        [shown, shown.and(self.overlay_range())]
    }

    /// The picture on screen, or None without waiting if `wait` is false and
    /// unfinished 3D work still draws into it.
    pub(crate) fn render_unless_drawing(&mut self, out: &mut Vec<u32>, wait: bool) -> Option<Option<(u32, u32)>> {
        for (start, end) in self.shown_ranges().into_iter().flatten() {
            if self.graph.writes_pending(start, end) {
                if !wait {
                    return None;
                }
                self.graph.settle(&[(start, end)], &[]);
            }
        }
        Some(self.render(out))
    }

    /// Whether the picture is another than at the last call, or `known` to be.
    /// The CPU can write the NV2A's memory without the card noticing, so this
    /// looks at the bytes on screen. Unfinished drawing counts as a change.
    pub(crate) fn picture_changed(&mut self, known: bool) -> bool {
        // Take in new buffers of the overlay, which change what is shown.
        self.catch_up();
        if self.shown_ranges().into_iter().flatten().any(|(start, end)| self.graph.writes_pending(start, end)) {
            return true;
        }
        let sum = self.shown_ranges().into_iter().flatten().fold(0, |sum: u64, (start, end)| sum.rotate_left(1) ^ checksum(&self.vram()[start..end]));
        std::mem::replace(&mut self.shown_sum, sum) != sum || known
    }

    /// The sequencer has turned the screen off.
    fn blanked(&mut self) -> bool {
        self.vga.seq(1) & 0x20 != 0
    }

    fn draw_cursor(&self, out: &mut [u32], m: &Mode) {
        let config = self.reg(PCRTC_CURSOR_CONFIG);
        if config & CURSOR_ENABLE == 0 {
            return;
        }
        let at = self.reg(PCRTC_CURSOR);
        let in_vram = config & CURSOR_IN_VRAM != 0;
        let width = if config & CURSOR_64_PIXELS != 0 { 64 } else { 32 };
        let height = if config & CURSOR_64_LINES != 0 { 64 } else { 32 };
        let bytes = if config & CURSOR_32BPP != 0 { 4 } else { 2 };
        let pos = self.reg(PRAMDAC_CURSOR_POS);
        let (left, top) = (sign12(pos), sign12(pos >> 16));
        let double = config & CURSOR_DOUBLE_SCAN != 0;
        let vram = self.vram();
        let read = |off: u32| -> u32 {
            let i = if in_vram { (at + off) as usize % vram.len() } else { crate::mem::ramin_to_vram(vram.len(), at + off) };
            match bytes {
                4 => u32::from_le_bytes([vram[i], vram[i + 1], vram[i + 2], vram[i + 3]]),
                _ => u16::from_le_bytes([vram[i], vram[i + 1]]) as u32,
            }
        };
        for j in 0..height * if double { 2 } else { 1 } {
            let y = top + j as i32;
            if !(0..m.height as i32).contains(&y) {
                continue;
            }
            let line = if double { j / 2 } else { j };
            for i in 0..width {
                let x = left + i as i32;
                if !(0..m.width as i32).contains(&x) {
                    continue;
                }
                let dst = &mut out[y as usize * m.width as usize + x as usize];
                let src = read((line * width + i) * bytes);
                *dst = match bytes {
                    2 if src & 0x8000 != 0 => expand555(src),
                    2 => *dst ^ expand555(src),
                    _ => blend(*dst, src, config & CURSOR_ALPHA_BLEND == 0),
                };
            }
        }
    }
}

/// A quick checksum that no single changed word leaves as it was.
fn checksum(data: &[u8]) -> u64 {
    const PRIME: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut lanes = [1u64, 2, 3, 4, 5, 6, 7, 8];
    let (blocks, rest) = data.as_chunks::<64>();
    for block in blocks {
        for (lane, word) in lanes.iter_mut().zip(block.as_chunks::<8>().0) {
            *lane = (*lane ^ u64::from_le_bytes(*word)).wrapping_mul(PRIME);
        }
    }
    let tail = rest.iter().fold(rest.len() as u64, |t, &b| (t ^ b as u64).wrapping_mul(PRIME));
    lanes.iter().fold(tail, |sum, lane| (sum.rotate_left(23) ^ lane).wrapping_mul(PRIME))
}

fn sign12(v: u32) -> i32 {
    ((v & 0xfff) as i32) << 20 >> 20
}

/// `src` over `dst` by its alpha, which its colors may contain already.
fn blend(dst: u32, src: u32, premultiplied: bool) -> u32 {
    let alpha = src >> 24;
    let channel = |shift: u32| {
        let (s, d) = (src >> shift & 0xff, dst >> shift & 0xff);
        let s = if premultiplied { s } else { (s * alpha + 127) / 255 };
        (s + (d * (255 - alpha) + 127) / 255).min(255) << shift
    };
    channel(0) | channel(8) | channel(16)
}

pub(crate) fn expand5(v: u32) -> u32 {
    let v = v & 31;
    v << 3 | v >> 2
}

pub(crate) fn expand6(v: u32) -> u32 {
    let v = v & 63;
    v << 2 | v >> 4
}

pub(crate) fn expand555(v: u32) -> u32 {
    expand5(v >> 10) << 16 | expand5(v >> 5) << 8 | expand5(v)
}

pub(crate) fn expand565(v: u32) -> u32 {
    expand5(v >> 11) << 16 | expand6(v >> 5) << 8 | expand5(v)
}

/// Pixel `x` of a line as the frame buffer has it.
fn raw_pixel(bits: u32, line: &[u8], x: usize) -> u32 {
    match bits {
        8 => line[x] as u32,
        15 | 16 => u16::from_le_bytes([line[2 * x], line[2 * x + 1]]) as u32 & ((1 << bits) - 1),
        _ => u32::from_le_bytes([line[4 * x], line[4 * x + 1], line[4 * x + 2], 0]),
    }
}

fn convert_row(bits: u32, src: &[u8], out: &mut [u32], palette: &[u32; 256]) {
    match bits {
        8 => out.iter_mut().zip(src).for_each(|(o, &i)| *o = palette[i as usize]),
        15 => out.iter_mut().zip(src.as_chunks::<2>().0).for_each(|(o, b)| *o = expand555(u16::from_le_bytes(*b) as u32)),
        16 => out.iter_mut().zip(src.as_chunks::<2>().0).for_each(|(o, b)| *o = expand565(u16::from_le_bytes(*b) as u32)),
        _ => out.iter_mut().zip(src.as_chunks::<4>().0).for_each(|(o, b)| *o = u32::from_le_bytes(*b) & 0xff_ffff),
    }
}
