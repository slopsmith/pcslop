//! One 2D operation, clipped and with every register it depends on read out,
//! and how the CPU runs it. `r3d/metal_2d.rs` runs the same thing on Metal.

use super::Rect;

/// The Windows ROP3 of pattern, source and destination, bit by bit.
pub(crate) fn rop3(rop: u8, p: u32, s: u32, d: u32) -> u32 {
    let mut r = 0;
    for i in 0..8 {
        if rop >> i & 1 != 0 {
            let pm = if i & 4 != 0 { p } else { !p };
            let sm = if i & 2 != 0 { s } else { !s };
            let dm = if i & 1 != 0 { d } else { !d };
            r |= pm & sm & dm;
        }
    }
    r
}

pub(crate) fn uses_src(rop: u8) -> bool {
    (rop >> 2 ^ rop) & 0x33 != 0
}

pub(crate) fn uses_pat(rop: u8) -> bool {
    (rop >> 4 ^ rop) & 0x0f != 0
}

fn uses_dst(rop: u8) -> bool {
    (rop >> 1 ^ rop) & 0x55 != 0
}

pub(crate) fn pixel_mask(bpp: usize) -> u32 {
    if bpp >= 4 { u32::MAX } else { (1 << (8 * bpp)) - 1 }
}

fn mono_bit(data: &[u32], bit: usize, lsb_first: bool) -> bool {
    let word = data.get(bit / 32).copied().unwrap_or(0);
    let i = bit % 32;
    let shift = if lsb_first { i } else { (i & !7) | (7 - (i & 7)) };
    word >> shift & 1 != 0
}

fn pixel(b: &[u8]) -> u32 {
    b.iter().rev().fold(0, |v, &b| v << 8 | b as u32)
}

/// CLR_CMP_CNTL's compares as (function, reference): 1 always holds, 4 is
/// equal, 5 not equal, and 0 stands for none.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Compare {
    pub src: (u32, u32),
    pub dst: (u32, u32),
    pub mask: u32,
}

impl Compare {
    pub fn is_none(&self) -> bool {
        self.src.0 == 0 && self.dst.0 == 0
    }

    fn skips(&self, s: u32, d: u32) -> bool {
        let holds = |(f, r): (u32, u32), v: u32| match f {
            1 => true,
            4 => v & self.mask == r,
            5 => v & self.mask != r,
            _ => false,
        };
        holds(self.src, s) || holds(self.dst, d)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Data<'a> {
    None,
    /// Pixels in VRAM from this offset on.
    Vram(usize),
    Bytes(&'a [u8]),
    /// One bit per pixel.
    Bits(&'a [u32]),
}

/// Source pixels; anything outside `data` or left of or above it reads as 0.
#[derive(Clone, Copy)]
pub(crate) struct Source<'a> {
    pub data: Data<'a>,
    /// Bytes per row, or bits for `Data::Bits`.
    pub pitch: usize,
    /// The source pixel of the clip's top left corner.
    pub x: i32,
    pub y: i32,
    /// The address bits in which a byte and the one it swaps with differ.
    pub swap: usize,
    pub lsb_first: bool,
    /// Zero bits leave the destination alone instead of drawing `bg`.
    pub transparent: bool,
    pub fg: u32,
    pub bg: u32,
}

impl Default for Source<'_> {
    fn default() -> Self {
        Source { data: Data::None, pitch: 0, x: 0, y: 0, swap: 0, lsb_first: false, transparent: false, fg: 0, bg: 0 }
    }
}

pub(crate) struct Blit<'a> {
    pub clip: Rect,
    /// Where pixel (0, 0) of the destination is in VRAM. Unused for one in system memory.
    pub dst_base: usize,
    pub dst_pitch: usize,
    pub vram_len: usize,
    pub bpp: usize,
    pub src: Source<'a>,
    pub rop: u8,
    pub mask: u32,
    pub compare: Compare,
    /// The brush by row and column modulo 8 from the clip's corner, and which
    /// of its pixels draw.
    pub pattern: &'a [u32; 64],
    pub pattern_on: u64,
}

impl Blit<'_> {
    fn writes_all_planes(&self) -> bool {
        self.mask == pixel_mask(self.bpp) && self.compare.is_none()
    }

    /// The value every pixel gets, if they all get the same.
    pub fn fill(&self) -> Option<u32> {
        let flat = !uses_pat(self.rop) || (self.pattern_on == u64::MAX && self.pattern.iter().all(|&p| p == self.pattern[0]));
        (flat && !uses_src(self.rop) && !uses_dst(self.rop) && self.writes_all_planes()).then(|| rop3(self.rop, self.pattern[0], 0, 0))
    }

    fn copies(&self) -> bool {
        self.rop == 0xcc && self.writes_all_planes() && matches!(self.src.data, Data::Vram(_) | Data::Bytes(_))
    }

    /// True if the result depends on neither the destination nor a brush.
    pub fn plain(&self) -> bool {
        self.copies() || self.fill().is_some()
    }

    fn row_bytes(&self) -> usize {
        self.clip.w as usize * self.bpp
    }

    fn dst_row(&self, j: usize) -> usize {
        self.dst_base + (self.clip.y as usize + j) * self.dst_pitch + self.clip.x as usize * self.bpp
    }

    /// Two pixels of the destination never share memory.
    pub fn rows_apart(&self) -> bool {
        self.clip.h == 1 || self.row_bytes() <= self.dst_pitch
    }

    /// The span of VRAM the operation writes.
    pub fn dst_range(&self) -> (usize, usize) {
        let end = self.dst_row(self.clip.h as usize - 1) + self.row_bytes();
        (self.dst_row(0).min(self.vram_len), end.min(self.vram_len))
    }

    /// The span of VRAM it reads its source from.
    pub fn src_range(&self) -> Option<(usize, usize)> {
        let Data::Vram(base) = self.src.data else { return None };
        let (x0, y0) = (self.src.x.max(0) as usize, self.src.y.max(0) as usize);
        let (x1, y1) = ((self.src.x + self.clip.w).max(0) as usize, (self.src.y + self.clip.h).max(1) as usize);
        let start = base + y0 * self.src.pitch + x0 * self.bpp;
        let end = base + (y1 - 1) * self.src.pitch + x1 * self.bpp;
        Some((start.min(self.vram_len) & !3, end.next_multiple_of(4).min(self.vram_len)))
    }

    /// Roughly how long the CPU takes, in nanoseconds.
    pub fn cpu_ns(&self) -> u64 {
        let pixels = self.clip.w as u64 * self.clip.h as u64;
        if self.plain() && self.src.swap == 0 { pixels * self.bpp as u64 / 32 } else { pixels * 4 }
    }

    /// Where each row of a plain copy starts in its source, if all of it is there.
    fn copy_rows(&self, len: usize, base: usize) -> Option<impl Fn(usize) -> usize + use<>> {
        let (x, y) = (usize::try_from(self.src.x).ok()?, usize::try_from(self.src.y).ok()?);
        let first = base + y * self.src.pitch + x * self.bpp;
        let pitch = self.src.pitch;
        let end = first + (self.clip.h as usize - 1) * pitch + self.row_bytes();
        (self.copies() && self.src.swap == 0 && end <= len).then_some(move |j| first + j * pitch)
    }

    /// The source's pixels under the clip, packed.
    fn gather(&self, vram: &[u8]) -> Vec<u8> {
        let (data, base) = match self.src.data {
            Data::Vram(base) => (vram, base),
            Data::Bytes(d) => (d, 0),
            Data::None | Data::Bits(_) => return Vec::new(),
        };
        let (w, h, bpp) = (self.clip.w as usize, self.clip.h as usize, self.bpp);
        let mut pixels = vec![0u8; w * h * bpp];
        for j in 0..h {
            let Ok(row) = usize::try_from(self.src.y + j as i32) else { continue };
            for i in 0..w {
                let Ok(col) = usize::try_from(self.src.x + i as i32) else { continue };
                let a = base + row * self.src.pitch + col * bpp;
                for (b, p) in pixels[(j * w + i) * bpp..][..bpp].iter_mut().enumerate() {
                    *p = data.get((a + b) ^ self.src.swap).copied().unwrap_or(0);
                }
            }
        }
        pixels
    }

    /// Draws row `j` into `dst`, whose first byte is the row's first pixel.
    fn mix_row(&self, j: usize, pixels: &[u8], dst: &mut [u8]) {
        let (w, bpp) = (self.clip.w as usize, self.bpp);
        for (i, px) in dst.chunks_exact_mut(bpp).take(w).enumerate() {
            let k = (j & 7) * 8 + (i & 7);
            if self.pattern_on >> k & 1 == 0 {
                continue;
            }
            let s = match self.src.data {
                Data::None => 0,
                Data::Bits(bits) => {
                    let bit = (self.src.y as usize + j) * self.src.pitch + self.src.x as usize + i;
                    if mono_bit(bits, bit, self.src.lsb_first) {
                        self.src.fg
                    } else if self.src.transparent {
                        continue;
                    } else {
                        self.src.bg
                    }
                }
                Data::Vram(_) | Data::Bytes(_) => pixel(&pixels[(j * w + i) * bpp..][..bpp]),
            };
            let d = pixel(px);
            if self.compare.skips(s, d) {
                continue;
            }
            let r = (rop3(self.rop, self.pattern[k], s, d) & self.mask) | (d & !self.mask);
            px.copy_from_slice(&r.to_le_bytes()[..bpp]);
        }
    }

    /// Runs the operation pixel by pixel in VRAM, for reference.
    pub fn mix(&self, vram: &mut [u8]) {
        let pixels = self.gather(vram);
        for j in 0..self.clip.h as usize {
            let start = self.dst_row(j);
            let end = (start + self.row_bytes()).min(vram.len());
            if start < end {
                self.mix_row(j, &pixels, &mut vram[start..end]);
            }
        }
    }

    /// Runs the operation in VRAM.
    pub fn run(&self, vram: &mut [u8]) {
        let (first, last) = (self.dst_row(0), self.dst_row(self.clip.h as usize - 1) + self.row_bytes());
        if last > vram.len() || !self.rows_apart() || !(self.copy_whole_rows(vram) || self.fill_rows(vram, first)) {
            self.mix(vram);
        }
    }

    fn copy_whole_rows(&self, vram: &mut [u8]) -> bool {
        let n = self.row_bytes();
        let rows = 0..self.clip.h as usize;
        match self.src.data {
            Data::Bytes(d) => {
                let Some(src) = self.copy_rows(d.len(), 0) else { return false };
                for j in rows {
                    vram[self.dst_row(j)..][..n].copy_from_slice(&d[src(j)..][..n]);
                }
            }
            Data::Vram(base) => {
                let Some(src) = self.copy_rows(vram.len(), base) else { return false };
                let ((ds, de), (ss, se)) = (self.dst_range(), (src(0), src(rows.end - 1) + n));
                if ds < se && ss < de && self.src.pitch != self.dst_pitch {
                    return false;
                }
                let mut copy = |j| vram.copy_within(src(j)..src(j) + n, self.dst_row(j));
                if ds > ss { rows.rev().for_each(&mut copy) } else { rows.for_each(&mut copy) }
            }
            Data::None | Data::Bits(_) => return false,
        }
        true
    }

    fn fill_rows(&self, vram: &mut [u8], first: usize) -> bool {
        let Some(v) = self.fill() else { return false };
        let n = self.row_bytes();
        for px in vram[first..][..n].chunks_exact_mut(self.bpp) {
            px.copy_from_slice(&v.to_le_bytes()[..self.bpp]);
        }
        for j in 1..self.clip.h as usize {
            vram.copy_within(first..first + n, self.dst_row(j));
        }
        true
    }

    /// Where the destination's first pixel is in its surface.
    pub fn bus_start(&self) -> usize {
        self.dst_row(0) - self.dst_base
    }

    /// Bytes from the destination's first pixel to the end of its last.
    pub fn bus_len(&self) -> usize {
        (self.clip.h as usize - 1) * self.dst_pitch + self.row_bytes()
    }

    /// Where the destination's rows are in those bytes.
    pub fn bus_rows(&self) -> impl Iterator<Item = std::ops::Range<usize>> + use<> {
        let (pitch, n) = (self.dst_pitch, self.row_bytes());
        (0..self.clip.h as usize).map(move |j| j * pitch..j * pitch + n)
    }

    /// Runs the operation on a copy of a destination in system memory,
    /// which `read` fetches if the result depends on it.
    pub fn run_on_bus(&self, vram: &[u8], read: impl FnOnce(&mut [u8])) -> Vec<u8> {
        let mut dst = vec![0; self.bus_len()];
        let whole = match self.src.data {
            Data::Bytes(d) => self.copy_rows(d.len(), 0).map(|src| (d, src)),
            Data::Vram(base) => self.copy_rows(vram.len(), base).map(|src| (vram, src)),
            Data::None | Data::Bits(_) => None,
        };
        if let Some((data, src)) = whole {
            for (j, row) in self.bus_rows().enumerate() {
                let n = row.len();
                dst[row].copy_from_slice(&data[src(j)..][..n]);
            }
        } else {
            read(&mut dst);
            let pixels = self.gather(vram);
            for (j, row) in self.bus_rows().enumerate() {
                self.mix_row(j, &pixels, &mut dst[row]);
            }
        }
        dst
    }
}
