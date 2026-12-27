//! A texture unit: its memory, palettes, level of detail, filtering and
//! texture combine unit.
//!
//! Ported from MAME's `voodoo_render.cpp` and `voodoo.cpp`, by Aaron Giles
//! (BSD-3-Clause). Mirrored coordinates and the trilinear blend factor follow
//! 86Box's `vid_voodoo_render.c`, by Sarah Walker (GPL-2.0-or-later).

use std::sync::Arc;

use snapshot::Snap;

use crate::raster::{Gradient, Lane, N, Pixels, Unit, lane};
use crate::regs::*;

pub const TEX_SIZE: usize = 4 << 20;
const TEX_MASK: usize = TEX_SIZE - 1;
pub type TextureRam = [u8; TEX_SIZE];
type Palette = [u32; 256];

/// S, T and 1/W over a triangle, with 32 fraction bits.
#[derive(Clone, Copy, Default)]
pub struct Coords {
    pub s: Gradient<i64>,
    pub t: Gradient<i64>,
    pub w: Gradient<i64>,
}

impl Coords {
    /// The level of detail before perspective, with 8 fraction bits.
    pub fn lod_base(&self) -> i32 {
        let len = |a: i64, b: i64| a as f64 * a as f64 + b as f64 * b as f64;
        log2(len(self.s.dx, self.t.dx).max(len(self.s.dy, self.t.dy)), 64) / 2
    }
}

static LOG2: [u8; 128] = [
    0, 2, 5, 8, 11, 14, 16, 19, 22, 25, 27, 30, 33, 35, 38, 40, 43, 46, 48, 51, 53, 56, 58, 61, 63, 65, 68, 70, 73, 75, 77, 80, 82, 84,
    87, 89, 91, 93, 96, 98, 100, 102, 104, 106, 109, 111, 113, 115, 117, 119, 121, 123, 125, 127, 129, 132, 134, 136, 138, 140, 141, 143,
    145, 147, 149, 151, 153, 155, 157, 159, 161, 162, 164, 166, 168, 170, 172, 173, 175, 177, 179, 181, 182, 184, 186, 188, 189, 191, 193,
    194, 196, 198, 200, 201, 203, 205, 206, 208, 209, 211, 213, 214, 216, 218, 219, 221, 222, 224, 225, 227, 229, 230, 232, 233, 235, 236,
    238, 239, 241, 242, 244, 245, 247, 248, 250, 251, 253, 254,
];

/// log2 of a number with `frac` fraction bits, with 8 fraction bits itself.
#[inline(always)]
fn log2(v: f64, frac: i32) -> i32 {
    if v < 0.0 {
        return 0;
    }
    let top = (v.to_bits() >> 45) as i32;
    ((top >> 7) - 1023 - frac) << 8 | LOG2[(top & 127) as usize] as i32
}

/// The registers and palettes of one texture unit.
#[derive(Snap)]
pub struct Tmu {
    pub regs: [u32; 256],
    /// Start, change per pixel and change per row of S, T and W.
    pub coords: [[i64; 3]; 3],
    /// Palettes with 24-bit colour, and with 6 bits for each of ARGB.
    palettes: [[u32; 256]; 2],
    #[snap(skip)]
    ready: [Option<Arc<Palette>>; 4],
    #[snap(skip)]
    texture: Option<Arc<Texture>>,
}

impl Default for Tmu {
    fn default() -> Self {
        Tmu { regs: [0; 256], coords: [[0; 3]; 3], palettes: [[0; 256]; 2], ready: Default::default(), texture: None }
    }
}

impl Tmu {
    /// Writes a register that describes the texture. `true` if it changed.
    pub fn write(&mut self, reg: usize, v: u32) -> bool {
        if self.regs[reg] == v {
            return false;
        }
        self.regs[reg] = v;
        self.texture = None;
        true
    }

    /// Writes an NCC table entry, or a palette entry if bit 31 says so.
    pub fn write_table(&mut self, reg: usize, v: u32) -> bool {
        let n = reg - NCC_TABLE;
        if bit(v, 31) && (4..12).contains(&n) {
            let i = (bits(v, 24, 7) << 1) as usize | n & 1;
            let six = |lo| {
                let c = bits(v, lo, 6);
                c << 2 | c >> 4
            };
            let new = [0xff00_0000 | v, six(18) << 24 | six(12) << 16 | six(6) << 8 | six(0)];
            if [self.palettes[0][i], self.palettes[1][i]] == new {
                return false;
            }
            for (p, v) in self.palettes.iter_mut().zip(new) {
                p[i] = v;
            }
            self.ready[0] = None;
            self.ready[1] = None;
        } else {
            if self.regs[reg] == v {
                return false;
            }
            self.regs[reg] = v;
            self.ready[2 + n / 12] = None;
        }
        self.texture = None;
        true
    }

    /// Forgets what was derived from the registers, after a load.
    pub fn refresh(&mut self) {
        self.ready = Default::default();
        self.texture = None;
    }

    pub fn coords(&self) -> Coords {
        let [start, dx, dy] = self.coords;
        let g = |n: usize| Gradient { start: start[n], dx: dx[n], dy: dy[n] };
        Coords { s: g(0), t: g(1), w: g(2) }
    }

    /// Whether the unit takes part in drawing at all.
    pub fn enabled(&self) -> bool {
        bits(self.regs[T_LOD], 0, 6) <= 32
    }

    fn palette(&mut self, n: usize) -> Arc<Palette> {
        let (regs, palettes) = (&self.regs, &self.palettes);
        self.ready[n]
            .get_or_insert_with(|| {
                Arc::new(if n < 2 { palettes[n] } else { ncc_colours(&regs[NCC_TABLE + 12 * (n - 2)..][..12]) })
            })
            .clone()
    }

    /// The texture the registers describe.
    pub fn texture(&mut self) -> Arc<Texture> {
        if let Some(t) = &self.texture {
            return t.clone();
        }
        let mode = self.regs[TEXTURE_MODE];
        let palette = match bits(mode, 8, 4) {
            1 | 9 => Some(self.palette(2 + bits(mode, 5, 1) as usize)),
            5 | 7 | 14 | 15 => Some(self.palette(0)),
            6 => Some(self.palette(1)),
            _ => None,
        };
        let t = Arc::new(Texture::new(&self.regs, palette));
        self.texture = Some(t.clone());
        t
    }
}

/// The 256 colours of an NCC table: 16 luminances and two chroma vectors of 4.
fn ncc_colours(t: &[u32]) -> Palette {
    std::array::from_fn(|n| {
        let y = bits(t[n >> 6], (n as u32 >> 4 & 3) * 8, 8) as i32;
        let (i, q) = (t[4 + (n >> 2 & 3)], t[8 + (n & 3)]);
        let c = |lo| (y + sext(bits(i, lo, 9), 9) + sext(bits(q, lo, 9), 9)).clamp(0, 255) as u32;
        0xff00_0000 | c(18) << 16 | c(9) << 8 | c(0)
    })
}

/// What a drawing thread needs to know about a texture unit.
pub struct Texture {
    mode: u32,
    lod_min: i32,
    lod_max: i32,
    lod_bias: i32,
    /// The levels present in this unit's memory, one bit each.
    levels: u32,
    masks: [i32; 2],
    mirror: [bool; 2],
    offsets: [usize; 9],
    detail: [i32; 3],
    palette: Option<Arc<Palette>>,
    /// Sent to the pixel chip instead of texels, for drivers that ask which
    /// texture chips the board has.
    config: Option<u32>,
}

/// Unit 0 in revision 1, and a unit 1 next to it.
const CONFIG: u32 = 0x8d1;
const REVISIONS: u32 = 0x0101;

impl Texture {
    fn new(regs: &[u32; 256], palette: Option<Arc<Palette>>) -> Texture {
        let (mode, lod, detail) = (regs[TEXTURE_MODE], regs[T_LOD], regs[T_DETAIL]);
        let levels = match (bit(lod, 19), bit(lod, 18)) {
            (false, _) => 0x1ff,
            (true, false) => 0x155,
            (true, true) => 0x0aa,
        };
        let aspect = bits(lod, 21, 2);
        let masks = if bit(lod, 20) { [0xff, 0xff >> aspect] } else { [0xff >> aspect, 0xff] };
        let wide = bits(mode, 11, 1);
        let mut offset = 0;
        let offsets = std::array::from_fn(|n| {
            let base = regs[match n {
                0 => TEX_BASE_ADDR,
                _ if !bit(lod, 24) => TEX_BASE_ADDR,
                1 => TEX_BASE_ADDR_1,
                2 => TEX_BASE_ADDR_2,
                _ => TEX_BASE_ADDR_3_8,
            }];
            let at = (base << 3) as usize + offset;
            if levels >> n & 1 != 0 {
                let size = ((masks[0] >> n) + 1) * ((masks[1] >> n) + 1);
                offset += (if n >= 3 { size.max(4) } else { size } as usize) << wide;
            }
            at & TEX_MASK
        });
        let init1 = regs[TREX_INIT1];
        Texture {
            mode,
            lod_min: (bits(lod, 0, 6) << 6) as i32,
            lod_max: (bits(lod, 6, 6).min(32) << 6) as i32,
            lod_bias: sext(bits(lod, 12, 6), 6) << 6,
            levels,
            masks,
            mirror: [bit(lod, 28), bit(lod, 29)],
            offsets,
            detail: [bits(detail, 0, 8) as i32, sext(bits(detail, 8, 6), 6) << 8, bits(detail, 14, 3) as i32],
            palette,
            config: bit(init1, 18).then(|| if bits(init1, 23, 3) == 5 { REVISIONS } else { CONFIG }),
        }
    }

    /// Bytes for each texel.
    pub fn texel_size(&self) -> usize {
        1 << bits(self.mode, 11, 1)
    }

    /// Where the 32 bits with the texel `s`, `t` of a level are.
    pub fn address(&self, lod: usize, s: usize, t: usize) -> usize {
        let width = (self.masks[0] >> lod) as usize + 1;
        (self.offsets[lod] + (((t * width + s) * self.texel_size()) & !3)) & TEX_MASK & !3
    }

    /// Which 64 KiB pages of the memory the texture may read, one bit each.
    pub fn pages(&self) -> u64 {
        let mut pages = 0;
        for lod in 0..9 {
            if self.levels >> lod & 1 != 0 {
                let size = ((self.masks[0] >> lod) as usize + 1) * ((self.masks[1] >> lod) as usize + 1) * self.texel_size();
                for page in self.offsets[lod] >> 16..=(self.offsets[lod] + size - 1) >> 16 {
                    pages |= 1 << (page & 63);
                }
            }
        }
        pages
    }

    /// Whether the result depends on the unit before this one.
    pub fn uses_other(&self) -> bool {
        self.config.is_none()
            && (!bit(self.mode, 12) || !bit(self.mode, 21) || bits(self.mode, 14, 3) == 2 || bits(self.mode, 23, 3) == 2)
    }

    /// The unit's output for the pixels `(dx, dy)` from vertex A onwards.
    /// `lod` is [`Coords::lod_base`], `x` the screen position and its row of
    /// the dither matrix, `other` the output of the unit before.
    #[inline]
    pub fn texel(&self, ram: &TextureRam, c: &Coords, lod: i32, (dx, dy): (i32, i32), x: (i32, &[i32; 4]), other: &Pixels) -> Pixels {
        if let Some(v) = self.config {
            return Pixels::splat(v);
        }
        let mode = self.mode;
        let (s0, t0, w0) = (c.s.at(dx, dy), c.t.at(dx, dy), c.w.at(dx, dy));
        let (mut s, mut t, mut lods) = ([0; N], [0; N], [lod; N]);
        let mut w = [0f64; N];
        for i in 0..N {
            let n = i as i64;
            let fs = s0.wrapping_add(n.wrapping_mul(c.s.dx)) as f64;
            let ft = t0.wrapping_add(n.wrapping_mul(c.t.dx)) as f64;
            w[i] = w0.wrapping_add(n.wrapping_mul(c.w.dx)) as f64;
            let scale = if bit(mode, 0) { 256.0 / w[i] } else { 1.0 / (1 << 24) as f64 };
            s[i] = (fs * scale) as i32;
            t[i] = (ft * scale) as i32;
        }
        if bit(mode, 0) {
            for i in 0..N {
                lods[i] = lod.wrapping_sub(log2(w[i], 32));
            }
        }
        if bit(mode, 3) {
            for i in 0..N {
                if w[i] < 0.0 {
                    (s[i], t[i]) = (0, 0);
                }
            }
        }
        for (i, l) in lods.iter_mut().enumerate() {
            let dither = if bit(mode, 4) { x.1[(x.0 as usize + i) & 3] << 4 } else { 0 };
            *l = (l.saturating_add(self.lod_bias + dither)).max(self.lod_min).min(self.lod_max);
        }
        let local = self.sample(ram, &s, &t, &lods);
        self.combine(&local, other, &lods)
    }

    #[inline(always)]
    fn sample(&self, ram: &TextureRam, s: &Lane, t: &Lane, lods: &Lane) -> Pixels {
        let (min, mag) = (bit(self.mode, 1), bit(self.mode, 2));
        let last = if self.levels & 0x100 != 0 { 8 } else { 7 };
        let mut at = [[0usize; N]; 4];
        let mut frac = [[0u32; N]; 2];
        let mut smooth = false;
        for i in 0..N {
            let lod = lods[i];
            let mut n = lod >> 8;
            n = (n + (!self.levels as i32 >> n & 1)).min(last);
            let (smax, tmax) = (self.masks[0] >> n, self.masks[1] >> n);
            let linear = if lod == self.lod_min { mag } else { min };
            smooth |= linear;
            let axis = |v: i32, max: i32, a: usize| {
                let v = if self.mirror[a] && v & 0x1_0000 != 0 { !v } else { v };
                let v = if linear { (v >> n) - 0x80 } else { v >> n & !0xff };
                let (mut lo, mut hi) = (v >> 8, (v >> 8) + 1);
                if bit(self.mode, 6 + a as u32) {
                    (lo, hi) = if lo < 0 {
                        (0, 0)
                    } else if lo >= max {
                        (max, max)
                    } else {
                        (lo, hi)
                    };
                }
                ((lo & max) as usize, (hi & max) as usize, (v & 0xff) as u32)
            };
            let (s0, s1, sf) = axis(s[i], smax, 0);
            let (t0, t1, tf) = axis(t[i], tmax, 1);
            let width = smax as usize + 1;
            let base = self.offsets[n as usize];
            let addr = |s: usize, t: usize| base + ((t * width + s) << bits(self.mode, 11, 1));
            at[0][i] = addr(s0, t0);
            at[1][i] = addr(s1, t0);
            at[2][i] = addr(s0, t1);
            at[3][i] = addr(s1, t1);
            frac[0][i] = sf;
            frac[1][i] = tf;
        }
        if !smooth {
            return Pixels::from_argb(&self.fetch(ram, &at[0]));
        }
        let q = [0, 1, 2, 3].map(|n| self.fetch(ram, &at[n]));
        let c = |lo: u32| {
            lane(|i| {
                let v = |n: usize| q[n][i] >> lo & 0xff;
                let (s, t) = (frac[0][i], frac[1][i]);
                let (top, bottom) = (v(0) * (256 - s) + v(1) * s, v(2) * (256 - s) + v(3) * s);
                ((top * (256 - t) + bottom * t) >> 16) as i32
            })
        };
        Pixels { r: c(16), g: c(8), b: c(0), a: c(24) }
    }

    /// Reads texels as ARGB.
    #[inline(always)]
    fn fetch(&self, ram: &TextureRam, at: &[usize; N]) -> [u32; N] {
        let format = bits(self.mode, 8, 4);
        let raw: [u32; N] = if format < 8 {
            at.map(|a| ram[a & TEX_MASK] as u32)
        } else {
            at.map(|a| ram[a & TEX_MASK & !1] as u32 | (ram[a & TEX_MASK | 1] as u32) << 8)
        };
        let x5 = |v: u32| (v & 0x1f) << 3 | v >> 2 & 7;
        let x4 = |v: u32| (v & 0xf) * 0x11;
        let rgb332 = |v: u32| {
            let (r, g, b) = (v >> 5 & 7, v >> 2 & 7, v & 3);
            (r << 5 | r << 2 | r >> 1) << 16 | (g << 5 | g << 2 | g >> 1) << 8 | (b * 0x55)
        };
        let grey = |v: u32| v * 0x01_0101;
        let look = |v: u32| self.palette.as_deref().map_or(0, |p| p[(v & 0xff) as usize]);
        match format {
            0 => raw.map(|v| 0xff00_0000 | rgb332(v)),
            2 => raw.map(|v| v * 0x0101_0101),
            3 => raw.map(|v| 0xff00_0000 | grey(v)),
            4 => raw.map(|v| x4(v >> 4) << 24 | grey(x4(v))),
            8 => raw.map(|v| v >> 8 << 24 | rgb332(v & 0xff)),
            10 => raw.map(|v| {
                let g = v >> 5 & 0x3f;
                0xff00_0000 | x5(v >> 11) << 16 | (g << 2 | g >> 4) << 8 | x5(v)
            }),
            11 => raw.map(|v| ((v >> 15) * 0xff00_0000) | (x5(v >> 10) << 16) | x5(v >> 5) << 8 | x5(v)),
            12 => raw.map(|v| x4(v >> 12) << 24 | x4(v >> 8) << 16 | x4(v >> 4) << 8 | x4(v)),
            13 => raw.map(|v| v >> 8 << 24 | grey(v & 0xff)),
            9 | 14 | 15 => raw.map(|v| v >> 8 << 24 | look(v) & 0xff_ffff),
            _ => raw.map(look),
        }
    }

    #[inline(always)]
    fn combine(&self, local: &Pixels, other: &Pixels, lods: &Lane) -> Pixels {
        let mode = self.mode;
        let zero = [0; N];
        // The two halves of a trilinear blend swap roles at every other level.
        let flip = if bit(mode, 30) { lane(|i| -(lods[i] >> 8 & 1) & 0xff) } else { zero };
        let [max, bias, scale] = self.detail;
        let detail = lane(|i| (((bias - lods[i]).max(0) << scale) >> 8).min(max));
        let fraction = lane(|i| lods[i] & 0xff);

        let rgb = Unit { zero_other: bit(mode, 12), sub_local: bit(mode, 13), reverse: bit(mode, 17), invert: bit(mode, 20) };
        let alpha = Unit { zero_other: bit(mode, 21), sub_local: bit(mode, 22), reverse: bit(mode, 26), invert: bit(mode, 29) };
        let channel = |other_c: &Lane, local_c: &Lane| {
            let factor = match bits(mode, 14, 3) {
                1 => local_c,
                2 => &other.a,
                3 => &local.a,
                4 => &detail,
                5 => &fraction,
                _ => &zero,
            };
            let add = match bits(mode, 18, 2) {
                1 => local_c,
                2 => &local.a,
                _ => &zero,
            };
            rgb.run(other_c, local_c, factor, add, &flip)
        };
        let factor = match bits(mode, 23, 3) {
            1 | 3 => &local.a,
            2 => &other.a,
            4 => &detail,
            5 => &fraction,
            _ => &zero,
        };
        let add = if bits(mode, 27, 2) != 0 { &local.a } else { &zero };
        Pixels {
            r: channel(&other.r, &local.r),
            g: channel(&other.g, &local.g),
            b: channel(&other.b, &local.b),
            a: alpha.run(&other.a, &local.a, factor, add, &flip),
        }
    }
}
