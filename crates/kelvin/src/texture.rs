//! Texture units: what a unit's registers mean, how texels are laid out, and
//! sampling on the CPU.
//!
//! The component order of the formats follows xemu's gl/constants.h, and the
//! layout of swizzled images its swizzle.c: Copyright (c) 2015 Jannik Vogel,
//! 2013 espes, 2007-2010 The Nouveau Project; LGPL version 2 or later.

use crate::context::Context;
use crate::methods::*;
use crate::vertex::read;
use crate::vp::V4;
use crate::Memory;

pub(crate) const UNIT: u32 = 0x40;

/// How texels are stored.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) enum Layout {
    /// Bits interleaved, sizes powers of two.
    #[default]
    Swizzled,
    /// Rows a pitch apart, addressed in texels.
    Linear,
    Dxt1,
    Dxt3,
    Dxt5,
}

/// The components of one texel, for formats that are not compressed.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
#[repr(u32)]
pub(crate) enum Texel {
    /// Luminance; alpha 1.
    Y8 = 0,
    Ay8 = 1,
    A1r5g5b5 = 2,
    X1r5g5b5 = 3,
    A4r4g4b4 = 4,
    R5g6b5 = 5,
    #[default]
    A8r8g8b8 = 6,
    X8r8g8b8 = 7,
    /// An index into a palette of A8R8G8B8.
    I8 = 8,
    G8b8 = 9,
    A8 = 10,
    A8y8 = 11,
    R6g5b5 = 12,
    R8b8 = 13,
    /// Cr Y Cb Y and Y Cr Y Cb, one color for two pixels.
    Yuy2 = 14,
    Uyvy = 15,
    Depth16 = 16,
    Depth16Float = 17,
    Depth24 = 18,
    Depth24Float = 19,
    Y16 = 20,
    A8b8g8r8 = 21,
    B8g8r8a8 = 22,
    R8g8b8a8 = 23,
    /// Two numbers of 16 bits: alpha and red, green and blue.
    Hilo = 24,
}

impl Texel {
    /// Filtered as numbers of 16 bits.
    pub fn wide(self) -> bool {
        matches!(self, Texel::Y16 | Texel::Hilo)
    }

    pub fn bytes(self) -> usize {
        use Texel::*;
        match self {
            Y8 | Ay8 | I8 | A8 => 1,
            A8r8g8b8 | X8r8g8b8 | Depth24 | Depth24Float | A8b8g8r8 | B8g8r8a8 | R8g8b8a8 | Hilo => 4,
            _ => 2,
        }
    }

    /// The largest value of a depth format.
    pub fn depth_max(self) -> Option<f32> {
        match self {
            Texel::Depth16 => Some(65535.0),
            Texel::Depth16Float => Some(511.9375),
            Texel::Depth24 => Some(16777215.0),
            Texel::Depth24Float => Some(1e30),
            _ => None,
        }
    }

    fn has_alpha_bits(self) -> bool {
        !matches!(self, Texel::X1r5g5b5 | Texel::X8r8g8b8)
    }
}

fn format(code: u32) -> Option<(Texel, Layout)> {
    use Layout::*;
    use Texel::*;
    Some(match code {
        0x00 => (Y8, Swizzled),
        0x01 => (Ay8, Swizzled),
        0x02 => (A1r5g5b5, Swizzled),
        0x03 => (X1r5g5b5, Swizzled),
        0x04 => (A4r4g4b4, Swizzled),
        0x05 => (R5g6b5, Swizzled),
        0x06 => (A8r8g8b8, Swizzled),
        0x07 => (X8r8g8b8, Swizzled),
        0x0b => (I8, Swizzled),
        0x0c => (A8r8g8b8, Dxt1),
        0x0e => (A8r8g8b8, Dxt3),
        0x0f => (A8r8g8b8, Dxt5),
        0x10 => (A1r5g5b5, Linear),
        0x11 => (R5g6b5, Linear),
        0x12 => (A8r8g8b8, Linear),
        0x13 => (Y8, Linear),
        0x17 => (G8b8, Linear),
        0x19 => (A8, Swizzled),
        0x1a => (A8y8, Swizzled),
        0x1b => (Ay8, Linear),
        0x1c => (X1r5g5b5, Linear),
        0x1d => (A4r4g4b4, Linear),
        0x1e => (X8r8g8b8, Linear),
        0x1f => (A8, Linear),
        0x20 => (A8y8, Linear),
        0x24 => (Yuy2, Linear),
        0x25 => (Uyvy, Linear),
        0x27 => (R6g5b5, Swizzled),
        0x28 => (G8b8, Swizzled),
        0x29 => (R8b8, Swizzled),
        0x2c => (Depth16, Swizzled),
        0x2e => (Depth24, Linear),
        0x2f => (Depth24Float, Linear),
        0x30 => (Depth16, Linear),
        0x31 => (Depth16Float, Linear),
        0x32 => (Y16, Swizzled),
        0x33 => (Hilo, Swizzled),
        0x35 => (Y16, Linear),
        0x36 => (Hilo, Linear),
        0x3a => (A8b8g8r8, Swizzled),
        0x3b => (B8g8r8a8, Swizzled),
        0x3c => (R8g8b8a8, Swizzled),
        0x3f => (A8b8g8r8, Linear),
        0x40 => (B8g8r8a8, Linear),
        0x41 => (R8g8b8a8, Linear),
        _ => return None,
    })
}

/// The palette of an I8 texture.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) struct Palette {
    pub dma: u32,
    pub offset: u32,
    pub entries: u32,
}

/// The texels a unit reads: what a renderer's copy of a texture depends on.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) struct Image {
    /// Handle of the DMA object.
    pub dma: u32,
    pub offset: u32,
    pub texel: Texel,
    pub layout: Layout,
    /// Size of the first level, with the border if there is one.
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub levels: u32,
    /// Bytes per row of a linear image.
    pub pitch: u32,
    pub cube: bool,
    pub palette: Option<Palette>,
    /// Components that are signed: R, G, B and A from bit 0.
    pub signed: u8,
}

impl Image {
    pub fn level_size(&self, level: u32) -> (u32, u32, u32) {
        ((self.width >> level).max(1), (self.height >> level).max(1), (self.depth >> level).max(1))
    }

    pub fn level_bytes(&self, level: u32) -> usize {
        let (w, h, d) = self.level_size(level);
        let (w, h, d) = (w as usize, h as usize, d as usize);
        match self.layout {
            Layout::Linear => self.pitch as usize * h,
            Layout::Swizzled => w * h * d * self.texel.bytes(),
            Layout::Dxt1 => w.div_ceil(4) * h.div_ceil(4) * d * 8,
            _ => w.div_ceil(4) * h.div_ceil(4) * d * 16,
        }
    }

    pub fn faces(&self) -> u32 {
        if self.cube { 6 } else { 1 }
    }

    /// Bytes from one cube face to the next, or of the only one.
    pub fn face_bytes(&self) -> usize {
        let n = (0..self.levels).map(|l| self.level_bytes(l)).sum::<usize>();
        if self.cube { n.next_multiple_of(128) } else { n }
    }

    /// Bytes from the image's offset to its end.
    pub fn bytes(&self) -> usize {
        self.face_bytes() * self.faces() as usize
    }

    pub fn depth_format(&self) -> bool {
        self.texel.depth_max().is_some()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) enum Wrap {
    Repeat,
    Mirror,
    #[default]
    Edge,
    Border,
}

/// How a unit reads its image.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) struct Sampler {
    pub wrap: [Wrap; 3],
    pub mag_linear: bool,
    pub min_linear: bool,
    /// None without mipmaps, otherwise whether levels are blended.
    pub mip_linear: Option<bool>,
    /// Convolution kernel, used in place of a filter: 1 quincunx, 2 gaussian.
    pub kernel: u8,
    pub anisotropy: u8,
    /// Levels, in 1/256.
    pub min_lod: u16,
    pub max_lod: u16,
    /// Signed, in 1/256.
    pub bias: i16,
    /// A8R8G8B8.
    pub border: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) enum Shape {
    #[default]
    Flat,
    Cube,
    Volume,
}

/// An enabled texture unit.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) struct Unit {
    pub image: Image,
    pub sampler: Sampler,
    pub shape: Shape,
    /// With a border in the image, the log2 sizes the coordinates count in.
    pub bordered: Option<[u8; 3]>,
    pub alpha_kill: bool,
    pub color_key: u8,
    /// The bits of the color key that count.
    pub color_key_mask: u32,
}

impl Unit {
    pub fn nudge(&self) -> [f32; 3] {
        nudge(&self.sampler, [self.image.width, self.image.height, self.image.depth].map(|n| n as f32))
    }

    pub fn new(ctx: &Context, unit: usize) -> Option<Unit> {
        let reg = |method: u32| ctx.reg(method + UNIT * unit as u32);
        let control = reg(SET_TEXTURE_CONTROL0);
        if control & 1 << 30 == 0 {
            return None;
        }
        let f = reg(SET_TEXTURE_FORMAT);
        let (texel, layout) = format(f >> 8 & 0xff)?;
        let dma = match f & 3 {
            1 => ctx.reg(SET_CONTEXT_DMA_A),
            2 => ctx.reg(SET_CONTEXT_DMA_B),
            _ => return None,
        };
        let shape = match (f >> 2 & 1, f >> 4 & 15) {
            (1, _) => Shape::Cube,
            (_, 3) => Shape::Volume,
            _ => Shape::Flat,
        };
        let logs = [f >> 20 & 15, f >> 24 & 15, f >> 28 & 15].map(|l| l.min(12));
        let filter = reg(SET_TEXTURE_FILTER);
        let (min_lod, max_lod) = ((control >> 18 & 0xfff) as u16, (control >> 6 & 0xfff) as u16);

        let mut image = Image { dma, offset: reg(SET_TEXTURE_OFFSET), texel, layout, depth: 1, levels: 1, ..Image::default() };
        let mut bordered = None;
        if layout == Layout::Linear {
            let rect = reg(SET_TEXTURE_IMAGE_RECT);
            image.width = rect >> 16;
            image.height = rect & 0xffff;
            image.pitch = reg(SET_TEXTURE_CONTROL1) >> 16;
        } else {
            let [w, h, d] = logs.map(|l| 1u32 << l);
            (image.width, image.height) = (w, h);
            if shape == Shape::Volume {
                image.depth = d;
            }
            if f & 8 == 0 && shape != Shape::Cube {
                bordered = Some(logs.map(|l| l as u8));
                image.width = (w * 2).max(16);
                image.height = (h * 2).max(16);
                if shape == Shape::Volume {
                    image.depth = (d * 2).max(16);
                }
            }
            let largest = image.width.max(image.height).max(image.depth);
            image.levels = (f >> 16 & 15).clamp(1, largest.ilog2() + 1).min((max_lod as u32).div_ceil(256) + 1);
        }
        if image.width == 0 || image.height == 0 {
            return None;
        }
        image.cube = shape == Shape::Cube;
        if texel == Texel::I8 {
            let p = reg(SET_TEXTURE_PALETTE);
            image.palette = Some(Palette {
                dma: ctx.reg(if p & 1 == 0 { SET_CONTEXT_DMA_A } else { SET_CONTEXT_DMA_B }),
                offset: p & !0x3f,
                entries: 256 >> (p >> 2 & 3),
            });
        }
        let sign = |bit: u32, to: u8| if filter & 1 << bit != 0 { 1u8 << to } else { 0 };
        if !image.depth_format() {
            image.signed = sign(29, 0) | sign(30, 1) | sign(31, 2) | sign(28, 3);
        }

        let address = reg(SET_TEXTURE_ADDRESS);
        let wrap = |bits: u32| match bits & 15 {
            1 => Wrap::Repeat,
            2 => Wrap::Mirror,
            4 => Wrap::Border,
            _ => Wrap::Edge,
        };
        let (min_linear, mip_linear) = match filter >> 16 & 0xff {
            1 => (false, None),
            2 => (true, None),
            3 => (false, Some(false)),
            4 => (true, Some(false)),
            5 => (false, Some(true)),
            6 => (true, Some(true)),
            _ => (true, None),
        };
        let mip_linear = mip_linear.filter(|_| image.levels > 1);
        let convolves = filter >> 16 & 0xff == 7;
        let last = (image.levels as u16 - 1) * 256;
        let sampler = Sampler {
            wrap: [wrap(address), wrap(address >> 8), wrap(address >> 16)],
            mag_linear: filter >> 24 & 15 != 1,
            min_linear,
            mip_linear,
            kernel: if convolves && shape == Shape::Flat { (filter >> 13 & 7) as u8 } else { 0 },
            anisotropy: 1 << (control >> 4 & 3),
            min_lod: min_lod.min(last),
            max_lod: if mip_linear.is_some() { max_lod.min(last) } else { min_lod.min(last) },
            bias: ((filter & 0x1fff) << 3) as i16 >> 3,
            border: reg(SET_TEXTURE_BORDER_COLOR),
        };
        Some(Unit {
            image,
            sampler,
            shape,
            bordered,
            alpha_kill: control & 4 != 0,
            color_key: (control & 3) as u8,
            color_key_mask: if texel.has_alpha_bits() { !0 } else { 0x00ff_ffff },
        })
    }
}

/// Where the bits of x, y and z go in the offset of a swizzled texel.
pub(crate) fn swizzle_masks(w: u32, h: u32, d: u32) -> [u32; 3] {
    let mut masks = [0; 3];
    let mut to = 1u32;
    for bit in 0..16 {
        for (mask, size) in masks.iter_mut().zip([w, h, d]) {
            if 1 << bit < size {
                *mask |= to;
                to <<= 1;
            }
        }
    }
    masks
}

/// Spreads the low bits of `v` over the bits set in `mask`.
pub(crate) fn deposit(v: u32, mut mask: u32) -> u32 {
    let mut out = 0;
    let mut v = v;
    while mask != 0 {
        if v & 1 != 0 {
            out |= mask.isolate_lowest_one();
        }
        v >>= 1;
        mask &= mask - 1;
    }
    out
}

pub(crate) fn float_depth16(v: u32) -> f32 {
    if v == 0 { 0.0 } else { f32::from_bits((v << 11) + 0x3c00_0000) }
}

pub(crate) fn float_depth24(v: u32) -> f32 {
    f32::from_bits(v << 7)
}

fn yuv(y: u8, d: u8, e: u8) -> V4 {
    let (c, d, e) = (298 * (y as i32 - 16), d as i32 - 128, e as i32 - 128);
    let to = |v: i32| ((v + 128) >> 8).clamp(0, 255) as f32 / 255.0;
    [to(c + 409 * e), to(c - 100 * d - 208 * e), to(c + 516 * d), 1.0]
}

fn argb(v: u32) -> V4 {
    let [b, g, r, a] = v.to_le_bytes().map(|b| b as f32 / 255.0);
    [r, g, b, a]
}

/// Depth formats give the stored value in depth units in all components.
fn color(texel: Texel, b: &[u8]) -> V4 {
    use Texel::*;
    let w = match b.len() {
        1 => b[0] as u32,
        2 => u16::from_le_bytes([b[0], b[1]]) as u32,
        _ => u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
    };
    let f = |at: u32, n: u32| (w >> at & ((1 << n) - 1)) as f32 / ((1 << n) - 1) as f32;
    match texel {
        Y8 => [f(0, 8), f(0, 8), f(0, 8), 1.0],
        Ay8 => [f(0, 8); 4],
        A1r5g5b5 => [f(10, 5), f(5, 5), f(0, 5), f(15, 1)],
        X1r5g5b5 => [f(10, 5), f(5, 5), f(0, 5), 1.0],
        A4r4g4b4 => [f(8, 4), f(4, 4), f(0, 4), f(12, 4)],
        R5g6b5 => [f(11, 5), f(5, 6), f(0, 5), 1.0],
        X8r8g8b8 => argb(w | 0xff00_0000),
        G8b8 => [f(0, 8), f(8, 8), f(0, 8), f(8, 8)],
        A8 => [1.0, 1.0, 1.0, f(0, 8)],
        A8y8 => [f(0, 8), f(0, 8), f(0, 8), f(8, 8)],
        R6g5b5 => [f(10, 6), f(5, 5), f(0, 5), 1.0],
        R8b8 => [f(8, 8), f(0, 8), f(0, 8), f(8, 8)],
        Y16 => [0.0, f(0, 16), 0.0, 0.0],
        Hilo => [f(16, 16), f(0, 16), 0.0, 0.0],
        Depth16 => [w as f32; 4],
        Depth16Float => [float_depth16(w); 4],
        Depth24 => [(w >> 8) as f32; 4],
        Depth24Float => [float_depth24(w >> 8); 4],
        A8b8g8r8 => [f(0, 8), f(8, 8), f(16, 8), f(24, 8)],
        B8g8r8a8 => argb(w.swap_bytes()),
        R8g8b8a8 => [f(24, 8), f(16, 8), f(8, 8), f(0, 8)],
        A8r8g8b8 | I8 | Yuy2 | Uyvy => argb(w),
    }
}

/// One block of 4x4 texels, row by row.
fn dxt(layout: Layout, block: &[u8]) -> [V4; 16] {
    let color = &block[block.len() - 8..];
    let ends = [u16::from_le_bytes([color[0], color[1]]), u16::from_le_bytes([color[2], color[3]])];
    let [a, b] = ends.map(|e| self::color(Texel::R5g6b5, &e.to_le_bytes()));
    let mix = |n: f32, m: f32| -> V4 {
        let [r, g, b, _] = std::array::from_fn(|i| (a[i] * n + b[i] * m) / (n + m));
        [r, g, b, 1.0]
    };
    let palette = if ends[0] > ends[1] || layout != Layout::Dxt1 {
        [a, b, mix(2.0, 1.0), mix(1.0, 2.0)]
    } else {
        [a, b, mix(1.0, 1.0), [0.0; 4]]
    };
    let picks = u32::from_le_bytes(color[4..8].try_into().unwrap());
    let mut out = std::array::from_fn(|i| palette[(picks >> (2 * i) & 3) as usize]);
    match layout {
        Layout::Dxt3 => {
            for (i, t) in out.iter_mut().enumerate() {
                t[3] = (block[i / 2] >> (4 * (i % 2)) & 15) as f32 / 15.0;
            }
        }
        Layout::Dxt5 => {
            let (a, b) = (block[0] as f32 / 255.0, block[1] as f32 / 255.0);
            let picks = u64::from_le_bytes(block[..8].try_into().unwrap()) >> 16;
            for (i, t) in out.iter_mut().enumerate() {
                let n = (picks >> (3 * i) & 7) as f32;
                t[3] = match n as u32 {
                    0 => a,
                    1 => b,
                    _ if block[0] > block[1] => ((8.0 - n) * a + (n - 1.0) * b) / 7.0,
                    6 => 0.0,
                    7 => 1.0,
                    _ => ((6.0 - n) * a + (n - 1.0) * b) / 5.0,
                };
            }
        }
        _ => {}
    }
    out
}

struct Level {
    size: [i32; 3],
    texels: Vec<V4>,
}

/// An image decoded for the CPU, all levels of each face in turn.
pub(crate) struct Texture {
    levels: Vec<Level>,
    per_face: usize,
}

impl Texture {
    /// None if the DMA object is missing.
    pub fn decode(image: &Image, mem: &mut dyn Memory) -> Option<Texture> {
        let dma = mem.dma(image.dma)?;
        let mut palette = [[0.0; 4]; 256];
        if let Some(p) = &image.palette
            && let Some(dma) = mem.dma(p.dma)
        {
            let mut bytes = [0; 1024];
            read(mem, &dma, p.offset, &mut bytes[..p.entries as usize * 4]);
            for (to, from) in palette.iter_mut().zip(bytes.as_chunks::<4>().0) {
                *to = color(Texel::A8r8g8b8, from);
            }
        }
        let mut levels = Vec::new();
        for face in 0..image.faces() {
            let mut at = image.offset as usize + face as usize * image.face_bytes();
            for l in 0..image.levels {
                let mut bytes = vec![0; image.level_bytes(l)];
                read(mem, &dma, at as u32, &mut bytes);
                at += bytes.len();
                levels.push(level(image, l, &bytes, &palette));
            }
        }
        Some(Texture { levels, per_face: image.levels as usize })
    }

    fn fetch(&self, face: usize, level: usize, at: [i32; 3], s: &Sampler) -> V4 {
        let l = &self.levels[face * self.per_face + level];
        let mut c = [0i32; 3];
        for i in 0..3 {
            let n = l.size[i];
            c[i] = match s.wrap[i] {
                Wrap::Repeat => at[i].rem_euclid(n),
                Wrap::Mirror => {
                    let m = at[i].rem_euclid(2 * n);
                    if m < n { m } else { 2 * n - 1 - m }
                }
                Wrap::Border if at[i] < 0 || at[i] >= n => return argb(s.border),
                _ => at[i].clamp(0, n - 1),
            };
        }
        l.texels[((c[2] * l.size[1] + c[1]) * l.size[0] + c[0]) as usize]
    }

    /// Reads one level. `pick` maps each texel before they are blended.
    fn level(&self, face: usize, level: usize, coord: [f32; 3], linear: bool, s: &Sampler, pick: &dyn Fn(V4) -> V4) -> V4 {
        let size = self.levels[face * self.per_face + level].size;
        let at: [f32; 3] = std::array::from_fn(|i| coord[i] * size[i] as f32);
        if !linear {
            return pick(self.fetch(face, level, at.map(|c| c.floor() as i32), s));
        }
        let from = at.map(|c| c - 0.5);
        let base = from.map(|c| c.floor() as i32);
        let part: [f32; 3] = std::array::from_fn(|i| from[i] - from[i].floor());
        let mut sum = [0.0; 4];
        for corner in 0..if size[2] > 1 { 8 } else { 4 } {
            let bit = |i: usize| corner >> i & 1;
            let mut weight = 1.0;
            for (i, part) in part.iter().enumerate().take(if size[2] > 1 { 3 } else { 2 }) {
                weight *= if bit(i) == 1 { *part } else { 1.0 - part };
            }
            if weight == 0.0 {
                continue;
            }
            let z = if size[2] > 1 { base[2] + bit(2) } else { 0 };
            let t = pick(self.fetch(face, level, [base[0] + bit(0), base[1] + bit(1), z], s));
            sum = std::array::from_fn(|i| sum[i] + t[i] * weight);
        }
        sum
    }

    /// Reads at `coord`, normalized to the first level's size. `lod` is log2
    /// of the texels per pixel.
    pub fn sample(&self, face: usize, coord: [f32; 3], lod: f32, s: &Sampler, pick: &dyn Fn(V4) -> V4) -> V4 {
        let mut coord = coord.map(|c| if c.is_finite() { c } else { 0.0 });
        if self.levels.len() == self.per_face {
            let nudge = nudge(s, self.levels[0].size.map(|n| n as f32));
            coord = std::array::from_fn(|i| coord[i] + nudge[i]);
        }
        if s.kernel != 0 {
            return self.convolve(coord, s, pick);
        }
        let unclamped = lod + s.bias as f32 / 256.0;
        let lod = unclamped.clamp(s.min_lod as f32 / 256.0, s.max_lod as f32 / 256.0);
        let linear = if lod > 0.0 || s.mip_linear.is_none() && unclamped > 0.0 { s.min_linear } else { s.mag_linear };
        let last = self.per_face - 1;
        match s.mip_linear {
            Some(true) => {
                let base = lod.floor();
                let a = self.level(face, (base as usize).min(last), coord, linear, s, pick);
                if lod == base {
                    return a;
                }
                let b = self.level(face, (base as usize + 1).min(last), coord, linear, s, pick);
                std::array::from_fn(|i| a[i] + (b[i] - a[i]) * (lod - base))
            }
            _ => self.level(face, ((lod + 0.5).ceil() as usize).saturating_sub(1).min(last), coord, linear, s, pick),
        }
    }

    /// The kernels do not move between texels: they lie on the one that has
    /// the point.
    fn convolve(&self, coord: [f32; 3], s: &Sampler, pick: &dyn Fn(V4) -> V4) -> V4 {
        const QUINCUNX: [([f32; 2], f32); 5] = [([0.0, 0.0], 0.5), ([-1.0, 0.0], 0.125), ([1.0, 0.0], 0.125), ([-1.0, 1.0], 0.125), ([1.0, 1.0], 0.125)];
        const GAUSSIAN: [([f32; 2], f32); 4] = [([-0.5, -0.5], 0.25), ([0.5, -0.5], 0.25), ([-0.5, 0.5], 0.25), ([0.5, 0.5], 0.25)];
        let size = self.size();
        let mut sum = [0.0; 4];
        for (off, weight) in if s.kernel == 1 { &QUINCUNX[..] } else { &GAUSSIAN[..] } {
            let on = |i: usize| ((coord[i] * size[i]).floor() + 0.5 + off[i]) / size[i];
            let t = self.level(0, 0, [on(0), on(1), coord[2]], true, s, pick);
            sum = std::array::from_fn(|c| sum[c] + t[c] * weight);
        }
        sum
    }

    pub fn size(&self) -> [f32; 3] {
        self.levels[0].size.map(|s| s as f32)
    }
}

fn level(image: &Image, level: u32, bytes: &[u8], palette: &[V4; 256]) -> Level {
    let (w, h, d) = image.level_size(level);
    let mut texels = Vec::with_capacity((w * h * d) as usize);
    let masks = swizzle_masks(w, h, d);
    let size = image.texel.bytes();
    for z in 0..d {
        for y in 0..h {
            for x in 0..w {
                let c = match image.layout {
                    Layout::Dxt1 | Layout::Dxt3 | Layout::Dxt5 => {
                        let n = if image.layout == Layout::Dxt1 { 8 } else { 16 };
                        let at = ((z * h.div_ceil(4) + y / 4) * w.div_ceil(4) + x / 4) as usize * n;
                        dxt(image.layout, &bytes[at..at + n])[(y % 4 * 4 + x % 4) as usize]
                    }
                    Layout::Linear => {
                        let row = (y * image.pitch) as usize;
                        let at = |x: usize| bytes.get(row + x).copied().unwrap_or(0);
                        let x = x as usize;
                        let pair = (x & !1) * 2;
                        match image.texel {
                            Texel::Yuy2 => yuv(at(2 * x), at(pair + 1), at(pair + 3)),
                            Texel::Uyvy => yuv(at(2 * x + 1), at(pair), at(pair + 2)),
                            _ => {
                                let b: [u8; 4] = std::array::from_fn(|i| at(x * size + i));
                                color(image.texel, &b[..size])
                            }
                        }
                    }
                    Layout::Swizzled => {
                        let at = (deposit(x, masks[0]) | deposit(y, masks[1]) | deposit(z, masks[2])) as usize * size;
                        match image.texel {
                            Texel::I8 => palette[bytes[at] as usize],
                            texel => color(texel, &bytes[at..at + size]),
                        }
                    }
                };
                texels.push(biased(c, image));
            }
        }
    }
    Level { size: [w as i32, h as i32, d as i32], texels }
}

/// Signed components move up by half their range, which is how the chip
/// filters them. [`texel`] undoes it.
fn biased(c: V4, image: &Image) -> V4 {
    let (signs, half) = if image.texel.wide() { ([image.signed >> 3 & 1, image.signed >> 1 & 1, 0, 0], 32768.0) } else { (std::array::from_fn(|i| image.signed >> i & 1), 128.0) };
    std::array::from_fn(|i| {
        if signs[i] == 0 {
            return c[i];
        }
        let max = 2.0 * half - 1.0;
        ((c[i] * max).round() + half) % (max + 1.0) / max
    })
}

/// The bytes a filtered texel has for the chip, over 255, and the numbers
/// they stand for.
pub(crate) fn texel(c: V4, texel: Texel, signed: u8) -> [V4; 2] {
    let raw: V4 = if texel.wide() {
        let n = |x: f32, sign: u8| (x * 65535.0).round_ties_even() as u16 ^ (sign as u16 & 1) << 15;
        let [rh, rl] = n(c[0], signed >> 3).to_be_bytes();
        let [gh, gl] = n(c[1], signed >> 1).to_be_bytes();
        let ends = if texel == Texel::Y16 { [255; 2] } else { [rl, rh] };
        [ends[0], gh, gl, ends[1]].map(|b| b as f32 / 255.0)
    } else {
        std::array::from_fn(|i| ((c[i] * 255.0).round_ties_even() as u8 ^ (signed >> i & 1) << 7) as f32 / 255.0)
    };
    let value = std::array::from_fn(|i| if signed >> i & 1 != 0 { (raw[i] * 255.0).round() as u8 as i8 as f32 / 127.0 } else { raw[i] });
    [raw, value]
}

/// The chip rounds coordinates to 1/256 of a texel. Without filtering that
/// decides which texel a coordinate on an edge gets.
fn nudge(s: &Sampler, size: [f32; 3]) -> [f32; 3] {
    if s.mag_linear && s.kernel == 0 { [0.0; 3] } else { size.map(|n| 1.0 / 512.0 / n) }
}

/// The face a direction points to, and where on it, both 0 to 1.
pub(crate) fn cube_face(d: [f32; 3]) -> (usize, [f32; 3]) {
    let [x, y, z] = d;
    let (ax, ay, az) = (x.abs(), y.abs(), z.abs());
    let (face, s, t, m) = if ax >= ay && ax >= az {
        if x >= 0.0 { (0, -z, -y, ax) } else { (1, z, -y, ax) }
    } else if ay >= az {
        if y >= 0.0 { (2, x, z, ay) } else { (3, x, -z, ay) }
    } else if z >= 0.0 {
        (4, x, -y, az)
    } else {
        (5, -x, -y, az)
    };
    (face, [(s / m + 1.0) / 2.0, (t / m + 1.0) / 2.0, 0.0])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swizzled_rectangles_interleave_until_the_short_side_ends() {
        assert_eq!(swizzle_masks(8, 32, 1), [0b0001_0101, 0b1110_1010, 0]);
        assert_eq!(deposit(0b101, 0b0001_0101), 0b0001_0001);
    }

    #[test]
    fn dxt1_with_ascending_colors_has_a_transparent_fourth_color() {
        let block = [0x00, 0x00, 0xff, 0xff, 0b11_10_01_00, 0, 0, 0];
        let t = dxt(Layout::Dxt1, &block);
        assert_eq!(&t[..4], &[[0.0, 0.0, 0.0, 1.0], [1.0; 4], [0.5, 0.5, 0.5, 1.0], [0.0; 4]]);
    }

    #[test]
    fn cube_faces_follow_the_major_axis() {
        assert_eq!(cube_face([1.0, 0.0, 0.0]), (0, [0.5, 0.5, 0.0]));
        assert_eq!(cube_face([0.0, -2.0, 0.0]).0, 3);
        assert_eq!(cube_face([1.0, 1.0, -4.0]), (5, [0.375, 0.375, 0.0]));
    }
}
