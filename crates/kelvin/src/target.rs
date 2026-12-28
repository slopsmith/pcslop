//! The framebuffer: where the surfaces are, and what happens to a fragment
//! after it has its color.

use crate::context::Context;
use crate::methods::*;
use crate::prims::Fill;
use crate::ps::func;
use crate::texture::{deposit, swizzle_masks};
#[cfg(test)]
use crate::texture::{float_depth16, float_depth24};
use crate::vp::V4;
use crate::{Memory, Target};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
#[repr(u32)]
pub(crate) enum Color {
    /// Zeros or ones in the bits without a component.
    X1r5g5b5Zero = 1,
    X1r5g5b5One = 2,
    R5g6b5 = 3,
    X8r8g8b8Zero = 4,
    X8r8g8b8One = 5,
    /// Seven bits of alpha.
    A7r8g8b8Zero = 6,
    A7r8g8b8One = 7,
    #[default]
    A8r8g8b8 = 8,
    B8 = 9,
    G8b8 = 10,
}

/// Which pixels of a 16x16 block on the surface get the next higher value when
/// the bits that do not fit are 1 to 7: rows of pixels, the leftmost in bit 0,
/// for red and blue, then for green. Read from the surface format pictures of
/// nxdk_pgraph_tests_golden_results by abaire.
pub(crate) const DITHER: [[[u16; 16]; 7]; 2] = [
    [
        [0x0000, 0x1441, 0x0000, 0x4114, 0x0000, 0x1411, 0x0000, 0x4144, 0x0000, 0x4411, 0x0000, 0x1144, 0x0000, 0x4444, 0x0000, 0x1111],
        [0xa00a, 0x0550, 0xa00a, 0x0550, 0xa0aa, 0x0500, 0xa0aa, 0x0500, 0x00aa, 0x5500, 0x00aa, 0x5500, 0x0000, 0x5555, 0x0000, 0x5555],
        [0x2882, 0x5555, 0x8228, 0x5555, 0x2822, 0x5555, 0x8288, 0x5555, 0x8822, 0x5555, 0x2288, 0x5555, 0x8888, 0x5555, 0x2222, 0x5555],
        [0xaaaa, 0x5555, 0xaaaa, 0x5555, 0xaaaa, 0x5555, 0xaaaa, 0x5555, 0xaaaa, 0x5555, 0xaaaa, 0x5555, 0xaaaa, 0x5555, 0xaaaa, 0x5555],
        [0xaaaa, 0x7dd7, 0xaaaa, 0xd77d, 0xaaaa, 0x7d77, 0xaaaa, 0xd7dd, 0xaaaa, 0xdd77, 0xaaaa, 0x77dd, 0xaaaa, 0xdddd, 0xaaaa, 0x7777],
        [0xfaaf, 0x5ff5, 0xfaaf, 0x5ff5, 0xfaff, 0x5f55, 0xfaff, 0x5f55, 0xaaff, 0xff55, 0xaaff, 0xff55, 0xaaaa, 0xffff, 0xaaaa, 0xffff],
        [0xbeeb, 0xffff, 0xebbe, 0xffff, 0xbebb, 0xffff, 0xebee, 0xffff, 0xeebb, 0xffff, 0xbbee, 0xffff, 0xeeee, 0xffff, 0xbbbb, 0xffff],
    ],
    [
        [0x0000, 0x4114, 0x0000, 0x1441, 0x0000, 0x4144, 0x0000, 0x1411, 0x0000, 0x1144, 0x0000, 0x4411, 0x0000, 0x1111, 0x0000, 0x4444],
        [0x0aa0, 0x5005, 0x0aa0, 0x5005, 0x0a00, 0x5055, 0x0a00, 0x5055, 0xaa00, 0x0055, 0xaa00, 0x0055, 0xaaaa, 0x0000, 0xaaaa, 0x0000],
        [0x8228, 0x5555, 0x2882, 0x5555, 0x8288, 0x5555, 0x2822, 0x5555, 0x2288, 0x5555, 0x8822, 0x5555, 0x2222, 0x5555, 0x8888, 0x5555],
        [0xaaaa, 0x5555, 0xaaaa, 0x5555, 0xaaaa, 0x5555, 0xaaaa, 0x5555, 0xaaaa, 0x5555, 0xaaaa, 0x5555, 0xaaaa, 0x5555, 0xaaaa, 0x5555],
        [0xaaaa, 0xd77d, 0xaaaa, 0x7dd7, 0xaaaa, 0xd7dd, 0xaaaa, 0x7d77, 0xaaaa, 0x77dd, 0xaaaa, 0xdd77, 0xaaaa, 0x7777, 0xaaaa, 0xdddd],
        [0xaffa, 0xf55f, 0xaffa, 0xf55f, 0xafaa, 0xf5ff, 0xafaa, 0xf5ff, 0xffaa, 0x55ff, 0xffaa, 0x55ff, 0xffff, 0x5555, 0xffff, 0x5555],
        [0xebbe, 0xffff, 0xbeeb, 0xffff, 0xebee, 0xffff, 0xbebb, 0xffff, 0xbbee, 0xffff, 0xeebb, 0xffff, 0xbbbb, 0xffff, 0xeeee, 0xffff],
    ],
];

impl Color {
    fn new(code: u32) -> Option<Color> {
        use Color::*;
        [X1r5g5b5Zero, X1r5g5b5One, R5g6b5, X8r8g8b8Zero, X8r8g8b8One, A7r8g8b8Zero, A7r8g8b8One, A8r8g8b8, B8, G8b8]
            .get((code as usize).wrapping_sub(1))
            .copied()
    }

    pub fn bytes(self) -> usize {
        match self {
            Color::B8 => 1,
            Color::X1r5g5b5Zero | Color::X1r5g5b5One | Color::R5g6b5 | Color::G8b8 => 2,
            _ => 4,
        }
    }

    /// Red, green, blue and alpha: first bit and number of bits.
    pub fn fields(self) -> [(u32, u32); 4] {
        match self {
            Color::X1r5g5b5Zero | Color::X1r5g5b5One => [(10, 5), (5, 5), (0, 5), (0, 0)],
            Color::R5g6b5 => [(11, 5), (5, 6), (0, 5), (0, 0)],
            Color::X8r8g8b8Zero | Color::X8r8g8b8One => [(16, 8), (8, 8), (0, 8), (0, 0)],
            Color::A7r8g8b8Zero | Color::A7r8g8b8One => [(16, 8), (8, 8), (0, 8), (24, 7)],
            Color::A8r8g8b8 => [(16, 8), (8, 8), (0, 8), (24, 8)],
            Color::B8 => [(0, 0), (0, 0), (0, 8), (0, 0)],
            Color::G8b8 => [(0, 0), (8, 8), (0, 8), (0, 0)],
        }
    }

    /// Bits that belong to no component, and their value in a drawn pixel.
    /// Drawing always writes them, clears do with alpha.
    pub fn padding(self) -> (u32, u32) {
        match self {
            Color::X1r5g5b5Zero => (0x8000, 0),
            Color::X1r5g5b5One => (0x8000, 0x8000),
            Color::X8r8g8b8Zero => (0xff00_0000, 0),
            Color::X8r8g8b8One => (0xff00_0000, 0xff00_0000),
            Color::A7r8g8b8Zero => (0x8000_0000, 0),
            Color::A7r8g8b8One => (0x8000_0000, 0x8000_0000),
            _ => (0, 0),
        }
    }

    /// Whether components have fewer bits than the engine calculates with.
    pub fn small(self) -> bool {
        matches!(self, Color::X1r5g5b5Zero | Color::X1r5g5b5One | Color::R5g6b5)
    }

    /// Missing low bits are zeros, except in the largest value.
    pub fn unpack(self, w: u32) -> V4 {
        self.fields().map(|(at, n)| match (w >> at & ((1 << n) - 1), n) {
            (_, 0) => 1.0,
            (v, _) if v == (1 << n) - 1 => 1.0,
            (v, _) => (v << (8 - n)) as f32 / 255.0,
        })
    }

    /// Low bits that do not fit are dropped.
    pub fn pack(self, c: V4) -> u32 {
        let mut w = self.padding().1;
        for (c, (at, n)) in c.iter().zip(self.fields()) {
            w |= ((c.clamp(0.0, 1.0) * 255.0 + 0.5) as u32 >> (8 - n)) << at;
        }
        w
    }

    /// Like [`Color::pack`], but the pixel at `at` on the surface decides
    /// what happens to the low bits. The hardware dithers the source before
    /// it is multiplied by `factor`, and rounds the result.
    pub fn pack_dithered(self, c: V4, factor: Option<V4>, at: [u32; 2]) -> u32 {
        let mut w = self.padding().1;
        for (i, (shift, n)) in self.fields().into_iter().enumerate().take(3) {
            let step = (1 << (8 - n)) as f32;
            let c = c[i].clamp(0.0, 1.0) * 255.0;
            let c = if factor.is_some() { c + 1.0 / 512.0 } else { (c + 0.5).floor() };
            let (field, rest) = ((c / step).floor(), c % step);
            let middle = step / 2.0;
            let level = ((rest - middle) / factor.map_or(1.0, |f| f[i]).max(1.0 / 512.0) + middle).clamp(0.0, step);
            let level = (level * 8.0 / step) as usize & if n == 6 { !1 } else { !0 };
            let up = match level {
                0 => 0,
                8 => 1,
                _ => {
                    let partly = factor.is_some_and(|f| f[i] < 1.0);
                    let level = if partly { 8 - level } else { level };
                    (DITHER[(i == 1) as usize][level - 1][(at[1] & 15) as usize] as u32 >> (at[0] & 15) & 1) ^ partly as u32
                }
            };
            w |= (field as u32 + up).min((1 << n) - 1) << shift;
        }
        w
    }

    /// The bits a mask of components lets through, red in bit 0.
    pub fn write_mask(self, mask: u8) -> u32 {
        let mut w = 0;
        for (i, (at, n)) in self.fields().into_iter().enumerate() {
            if mask & 1 << i != 0 {
                w |= ((1u32 << n) - 1) << at;
            }
        }
        w
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) enum Zeta {
    Z16,
    #[default]
    Z24s8,
}

impl Zeta {
    pub fn bytes(self) -> usize {
        if self == Zeta::Z16 { 2 } else { 4 }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) struct Plane {
    /// VRAM offset, and the end of what may be written.
    pub base: usize,
    pub end: usize,
    pub pitch: usize,
}

/// The surfaces of a draw or clear. Coordinates count samples: with
/// multisampling the image has more of them than the guest's pixels.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) struct Surface {
    pub color: Option<Plane>,
    pub zeta: Option<Plane>,
    pub color_format: Color,
    pub zeta_format: Zeta,
    /// The surface clip: left, top, right and bottom.
    pub clip: [u32; 4],
    pub samples: [u32; 2],
    /// Log2 sizes of swizzled surfaces.
    pub swizzled: Option<[u32; 2]>,
}

impl Surface {
    pub fn new(ctx: &Context, mem: &mut dyn Memory) -> Surface {
        let f = ctx.reg(SET_SURFACE_FORMAT);
        let samples = match f >> 12 & 15 {
            1 => [2, 1],
            2 => [2, 2],
            _ => [1, 1],
        };
        let swizzled = (f >> 8 & 15 == 2).then_some([f >> 16 & 15, f >> 24 & 15]);
        let span = |method: u32, scale: u32| {
            let v = ctx.reg(method);
            let from = (v & 0xffff).min(4096);
            (from * scale, (from + (v >> 16)).min(4096) * scale)
        };
        let (left, mut right) = span(SET_SURFACE_CLIP_HORIZONTAL, samples[0]);
        let (top, mut bottom) = span(SET_SURFACE_CLIP_VERTICAL, samples[1]);
        if let Some([w, h]) = swizzled {
            right = right.min(1 << w);
            bottom = bottom.min(1 << h);
        }
        let color_format = Color::new(f & 15);
        let zeta_format = match f >> 4 & 15 {
            1 => Some(Zeta::Z16),
            2 => Some(Zeta::Z24s8),
            _ => None,
        };
        let pitches = ctx.reg(SET_SURFACE_PITCH);
        let size = mem.vram().len();
        let mut plane = |dma: u32, offset: u32, pitch: u32| {
            let dma = mem.dma(ctx.reg(dma)).filter(|d| d.target == Target::Vram)?;
            let base = dma.base as usize + ctx.reg(offset) as usize;
            let end = (dma.base as usize + dma.limit as usize + 1).min(size);
            (base < end && (pitch != 0 || swizzled.is_some())).then_some(Plane { base, end, pitch: pitch as usize })
        };
        Surface {
            color: color_format.and_then(|_| plane(SET_CONTEXT_DMA_COLOR, SET_SURFACE_COLOR_OFFSET, pitches & 0xffff)),
            zeta: zeta_format.and_then(|_| plane(SET_CONTEXT_DMA_ZETA, SET_SURFACE_ZETA_OFFSET, pitches >> 16)),
            color_format: color_format.unwrap_or_default(),
            zeta_format: zeta_format.unwrap_or_default(),
            clip: [left, top, right.max(left), bottom.max(top)],
            samples,
            swizzled,
        }
    }

    /// The VRAM a plane covers down to the clip's last row.
    pub fn range(&self, plane: &Plane, bytes: usize) -> (usize, usize) {
        let end = match self.swizzled {
            Some([w, h]) => plane.base + (bytes << (w + h)),
            None => plane.base + plane.pitch * self.clip[3] as usize,
        };
        (plane.base, end.min(plane.end))
    }

    pub fn color_range(&self) -> Option<(usize, usize)> {
        self.color.map(|p| self.range(&p, self.color_format.bytes()))
    }

    pub fn zeta_range(&self) -> Option<(usize, usize)> {
        self.zeta.map(|p| self.range(&p, self.zeta_format.bytes()))
    }

    /// Where a sample is, None outside the memory of the surface.
    pub fn at(&self, plane: &Plane, bytes: usize, x: u32, y: u32) -> Option<usize> {
        let offset = match self.swizzled {
            Some([w, h]) => {
                let [mx, my, _] = swizzle_masks(1 << w, 1 << h, 1);
                (deposit(x, mx) | deposit(y, my)) as usize * bytes
            }
            None => y as usize * plane.pitch + x as usize * bytes,
        };
        let at = plane.base + offset;
        (at + bytes <= plane.end).then_some(at)
    }
}

pub(crate) fn load(vram: &[u8], at: usize, bytes: usize) -> u32 {
    match bytes {
        1 => vram[at] as u32,
        2 => u16::from_le_bytes([vram[at], vram[at + 1]]) as u32,
        _ => u32::from_le_bytes(vram[at..at + 4].try_into().unwrap()),
    }
}

pub(crate) fn store(vram: &mut [u8], at: usize, bytes: usize, v: u32) {
    vram[at..at + bytes].copy_from_slice(&v.to_le_bytes()[..bytes]);
}

/// Stencil operations as GL numbers them, made small.
pub(crate) fn stencil_op(gl: u32) -> u8 {
    match gl {
        0 => 1,
        0x1e01 => 2,
        0x1e02 => 3,
        0x1e03 => 4,
        0x150a => 5,
        0x8507 => 6,
        0x8508 => 7,
        _ => 0,
    }
}

pub(crate) fn apply_stencil(op: u8, old: u32, reference: u32) -> u32 {
    match op {
        1 => 0,
        2 => reference,
        3 => (old + 1).min(255),
        4 => old.saturating_sub(1),
        5 => !old & 255,
        6 => (old + 1) & 255,
        7 => old.wrapping_sub(1) & 255,
        _ => old,
    }
}

/// Blend factors as GL numbers them, made small.
fn blend_factor(gl: u32) -> u8 {
    match gl {
        0 | 1 => gl as u8,
        0x300..=0x308 => (gl - 0x300) as u8 + 2,
        0x8001..=0x8004 => (gl - 0x8001) as u8 + 11,
        _ => 1,
    }
}

fn blend_equation(gl: u32) -> u8 {
    match gl {
        0x800a => 1,
        0x800b => 2,
        0x8007 => 3,
        0x8008 => 4,
        0xf005 => 5,
        0xf006 => 6,
        _ => 0,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) struct Stencil {
    pub func: u8,
    pub fail: u8,
    pub zfail: u8,
    pub zpass: u8,
}

/// Everything that selects code after the fragment's color. Part of a
/// pipeline's key.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) struct RopState {
    /// Factors and equation.
    pub blend: Option<(u8, u8, u8)>,
    pub logic: Option<u8>,
    /// Red in bit 0; 0 without a color surface.
    pub color_mask: u8,
    pub color_format: Color,
    pub dither: bool,
    pub zeta_format: Zeta,
    /// 0 to 7 as in GL. None without a test.
    pub depth_func: Option<u8>,
    pub depth_write: bool,
    pub depth_float: bool,
    /// Depth is the distance w instead of z.
    pub w_buffer: bool,
    /// Depth beyond the clip range is clamped, not cut off.
    pub depth_clamp: bool,
    pub stencil: Option<Stencil>,
    pub count: bool,
    pub window_clip: WindowClip,
    /// Filled polygons have a pattern of holes.
    pub stipple: bool,
    /// Some samples are never written.
    pub sample_mask: bool,
    /// Alpha decides how many samples are written.
    pub alpha_coverage: bool,
    /// Alpha is 1 from then on.
    pub alpha_opaque: bool,
    /// Samples of a pixel, where the four above need them.
    pub samples: [u8; 2],
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) enum WindowClip {
    /// The rectangles cover the surface.
    #[default]
    Open,
    Inside,
    Outside,
}

impl RopState {
    pub fn new(ctx: &Context, surface: &Surface) -> Self {
        let control = ctx.reg(SET_CONTROL0);
        let mask = ctx.reg(SET_COLOR_MASK);
        let zeta = surface.zeta.is_some();
        let depth_func = (zeta && ctx.flag(SET_DEPTH_TEST_ENABLE)).then(|| func(ctx.reg(SET_DEPTH_FUNC)));
        let stencil = zeta && surface.zeta_format == Zeta::Z24s8 && ctx.flag(SET_STENCIL_TEST_ENABLE);
        let color_mask = if surface.color.is_none() {
            0
        } else {
            (mask >> 16 & 1 | mask >> 7 & 2 | mask << 2 & 4 | mask >> 21 & 8) as u8
        };
        let logic = ctx.flag(SET_LOGIC_OP_ENABLE).then(|| (ctx.reg(SET_LOGIC_OP) & 15) as u8);
        let blend = (logic.is_none() && ctx.flag(SET_BLEND_ENABLE)).then(|| {
            (
                blend_factor(ctx.reg(SET_BLEND_FUNC_SFACTOR)),
                blend_factor(ctx.reg(SET_BLEND_FUNC_DFACTOR)),
                blend_equation(ctx.reg(SET_BLEND_EQUATION)),
            )
        });
        let smoothing = ctx.reg(SET_ANTI_ALIASING_CONTROL);
        let all = (1 << (surface.samples[0] * surface.samples[1])) - 1;
        let sample_mask = (0..4).any(|i| smoothing >> (16 + 4 * i) & all != all);
        let (stipple, alpha_coverage) = (ctx.flag(SET_STIPPLE_ENABLE), smoothing >> 4 & 15 != 0);
        let samples = if stipple || sample_mask || alpha_coverage { surface.samples } else { [1, 1] };
        RopState {
            blend: blend.filter(|_| color_mask != 0),
            logic: logic.filter(|_| color_mask != 0),
            color_mask,
            color_format: if color_mask != 0 { surface.color_format } else { Color::default() },
            dither: color_mask != 0 && surface.color_format.small() && ctx.flag(SET_DITHER_ENABLE),
            zeta_format: if zeta { surface.zeta_format } else { Zeta::default() },
            depth_func,
            depth_write: depth_func.is_some() && ctx.flag(SET_DEPTH_MASK),
            depth_float: depth_func.is_some() && control & 1 << 12 != 0,
            w_buffer: control & 1 << 16 != 0,
            depth_clamp: ctx.reg(SET_ZMIN_MAX_CONTROL) >> 4 & 15 == 1,
            stencil: stencil.then(|| Stencil {
                func: func(ctx.reg(SET_STENCIL_FUNC)),
                fail: stencil_op(ctx.reg(SET_STENCIL_OP_FAIL)),
                zfail: stencil_op(ctx.reg(SET_STENCIL_OP_ZFAIL)),
                zpass: stencil_op(ctx.reg(SET_STENCIL_OP_ZPASS)),
            }),
            count: ctx.flag(SET_ZPASS_PIXEL_COUNT_ENABLE),
            window_clip: window_clip(ctx, surface),
            stipple,
            sample_mask,
            alpha_coverage,
            alpha_opaque: smoothing >> 8 & 15 != 0,
            samples: samples.map(|n| n as u8),
        }
    }

    pub fn reads_zeta(&self) -> bool {
        self.depth_func.is_some() || self.stencil.is_some()
    }

    pub fn writes_zeta(&self) -> bool {
        self.depth_write || self.stencil.is_some()
    }

    /// Nothing in memory or in the counters would change.
    pub fn idle(&self) -> bool {
        self.color_mask == 0 && !self.writes_zeta() && !self.count
    }
}

/// The clip rectangles in samples: left, top, right, bottom.
fn window_rects(ctx: &Context, samples: [u32; 2]) -> [[u32; 4]; 8] {
    std::array::from_fn(|i| {
        let h = ctx.reg(SET_WINDOW_CLIP_HORIZONTAL + 4 * i as u32);
        let v = ctx.reg(SET_WINDOW_CLIP_VERTICAL + 4 * i as u32);
        let end = |v: u32| (v >> 16 & 0xfff) + 1;
        [(h & 0xfff) * samples[0], (v & 0xfff) * samples[1], end(h) * samples[0], end(v) * samples[1]]
    })
}

fn window_clip(ctx: &Context, s: &Surface) -> WindowClip {
    if ctx.flag(SET_WINDOW_CLIP_TYPE) {
        return WindowClip::Outside;
    }
    let covers = |r: &[u32; 4]| r[0] <= s.clip[0] && r[1] <= s.clip[1] && r[2] >= s.clip[2] && r[3] >= s.clip[3];
    if window_rects(ctx, s.samples).iter().any(covers) { WindowClip::Open } else { WindowClip::Inside }
}

/// Numbers the framebuffer code uses, as the shaders see them.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RopValues {
    pub blend_color: V4,
    pub windows: [[u32; 4]; 8],
    pub clip_min: f32,
    pub clip_max: f32,
    pub offset_scale: f32,
    pub offset_bias: f32,
    pub reference: u32,
    pub stencil_mask: u32,
    pub stencil_write: u32,
    /// Samples to write: four bits for each pixel of a block of 2x2.
    pub sample_mask: u32,
    /// Rows from the bottom up, eight pixels in a byte from its top bit.
    pub stipple: [u32; 32],
}

impl RopValues {
    pub fn new(ctx: &Context, surface: &Surface, fill: Fill, polygons: bool) -> Self {
        let offset = polygons
            && ctx.flag(match fill {
                Fill::Point => SET_POLY_OFFSET_POINT_ENABLE,
                Fill::Line => SET_POLY_OFFSET_LINE_ENABLE,
                Fill::Solid => SET_POLY_OFFSET_FILL_ENABLE,
            });
        let [b, g, r, a] = ctx.reg(SET_BLEND_COLOR).to_le_bytes().map(|b| b as f32 / 255.0);
        RopValues {
            blend_color: [r, g, b, a],
            windows: window_rects(ctx, surface.samples),
            clip_min: ctx.regf(SET_CLIP_MIN),
            clip_max: ctx.regf(SET_CLIP_MAX),
            offset_scale: if offset { ctx.regf(SET_POLYGON_OFFSET_SCALE_FACTOR) } else { 0.0 },
            offset_bias: if offset { ctx.regf(SET_POLYGON_OFFSET_BIAS) } else { 0.0 },
            reference: ctx.reg(SET_STENCIL_FUNC_REF) & 255,
            stencil_mask: ctx.reg(SET_STENCIL_FUNC_MASK) & 255,
            stencil_write: ctx.reg(SET_STENCIL_MASK) & 255,
            sample_mask: ctx.reg(SET_ANTI_ALIASING_CONTROL) >> 16,
            stipple: std::array::from_fn(|i| ctx.reg(SET_STIPPLE_PATTERN + 4 * i as u32)),
        }
    }
}

/// Whether the polygon stipple lets a pixel through.
pub(crate) fn stippled(pattern: &[u32; 32], [x, y]: [u32; 2]) -> bool {
    pattern[31 - (y & 31) as usize].to_be_bytes()[3 - (x >> 3 & 3) as usize] >> (7 - (x & 7)) & 1 != 0
}

/// A sample's place in its pixel, and the pixel's in its block of 2x2.
pub(crate) fn sample_of(samples: [u8; 2], x: u32, y: u32) -> (u32, u32) {
    let [w, h] = samples.map(u32::from);
    (x % w + y % h * w, (x / w) % 2 + (y / h) % 2 * 2)
}

/// How much alpha, in parts of all samples of a block, a sample needs.
pub(crate) fn coverage_rank(samples: [u8; 2], sample: u32, pixel: u32) -> u32 {
    ((samples[0] * samples[1]) as u32 - 1 - sample) * 4 + [0, 2, 3, 1][pixel as usize]
}

/// Depth units as they are stored.
pub(crate) fn encode_depth(z: f32, zeta: Zeta, float: bool) -> u32 {
    match (zeta, float) {
        (Zeta::Z16, false) => z.clamp(0.0, 65535.0) as u32,
        (Zeta::Z24s8, false) => z.clamp(0.0, 16777215.0) as u32,
        (Zeta::Z16, true) => {
            let z = z.min(511.9375);
            if z < f32::from_bits(0x3c00_0800) { 0 } else { (z.to_bits() - 0x3c00_0000) >> 11 }
        }
        (Zeta::Z24s8, true) => z.clamp(0.0, 1e30).to_bits() >> 7,
    }
}

#[cfg(test)]
fn decode_depth(z: u32, zeta: Zeta, float: bool) -> f32 {
    match (zeta, float) {
        (_, false) => z as f32,
        (Zeta::Z16, true) => float_depth16(z),
        (Zeta::Z24s8, true) => float_depth24(z),
    }
}

/// The result, and what the source was multiplied by.
pub(crate) fn blend(state: (u8, u8, u8), s: V4, d: V4, constant: V4) -> (V4, V4) {
    let s = s.map(|c| c.clamp(0.0, 1.0));
    let factor = |f: u8| -> V4 {
        let one = |v: V4| v.map(|x| 1.0 - x);
        match f {
            0 => [0.0; 4],
            2 => s,
            3 => one(s),
            4 => [s[3]; 4],
            5 => [1.0 - s[3]; 4],
            6 => [d[3]; 4],
            7 => [1.0 - d[3]; 4],
            8 => d,
            9 => one(d),
            10 => {
                let f = s[3].min(1.0 - d[3]);
                [f, f, f, 1.0]
            }
            11 => constant,
            12 => one(constant),
            13 => [constant[3]; 4],
            14 => [1.0 - constant[3]; 4],
            _ => [1.0; 4],
        }
    };
    let (sf, df) = (factor(state.0), factor(state.1));
    let result = std::array::from_fn(|i| {
        let (a, b) = (s[i] * sf[i], d[i] * df[i]);
        match state.2 {
            1 => a - b,
            2 => b - a,
            3 => s[i].min(d[i]),
            4 => s[i].max(d[i]),
            // The source is a signed byte, and the factors do not count.
            5 => d[i] - signed(s[i]),
            6 => d[i] + signed(s[i]),
            _ => a + b,
        }
    });
    (result, if state.2 < 3 { sf } else { [1.0; 4] })
}

fn signed(x: f32) -> f32 {
    let x = (x * 255.0 + 0.5).floor();
    (if x >= 128.0 { x - 256.0 } else { x }) / 255.0
}

pub(crate) fn logic(op: u8, s: u32, d: u32) -> u32 {
    match op {
        0 => 0,
        1 => s & d,
        2 => s & !d,
        3 => s,
        4 => !s & d,
        5 => d,
        6 => s ^ d,
        7 => s | d,
        8 => !(s | d),
        9 => !(s ^ d),
        10 => !d,
        11 => s | !d,
        12 => !s,
        13 => !s | d,
        14 => !(s & d),
        _ => !0,
    }
}

/// What CLEAR_SURFACE changes: rectangle, bits and values.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Clear {
    pub rect: [u32; 4],
    pub color: u32,
    pub color_mask: u32,
    pub zeta: u32,
    pub zeta_mask: u32,
}

impl Clear {
    pub fn new(ctx: &Context, s: &Surface, what: u32) -> Option<Clear> {
        let (h, v) = (ctx.reg(SET_CLEAR_RECT_HORIZONTAL), ctx.reg(SET_CLEAR_RECT_VERTICAL));
        let rect = [
            ((h & 0xffff) * s.samples[0]).max(s.clip[0]),
            ((v & 0xffff) * s.samples[1]).max(s.clip[1]),
            (((h >> 16) + 1) * s.samples[0]).min(s.clip[2]),
            (((v >> 16) + 1) * s.samples[1]).min(s.clip[3]),
        ];
        let (padding, filling) = s.color_format.padding();
        let color_mask = match (what >> 4 & 15) as u8 {
            _ if s.color.is_none() => 0,
            m => s.color_format.write_mask(m) | if m & 8 != 0 { padding } else { 0 },
        };
        let zeta_mask = match (s.zeta, s.zeta_format) {
            (None, _) => 0,
            (_, Zeta::Z16) => (what & 1) * 0xffff,
            (_, Zeta::Z24s8) => ((what & 1) * 0xffff_ff00) | ((what >> 1 & 1) * 0xff),
        };
        let clear = Clear {
            rect,
            color: ctx.reg(SET_COLOR_CLEAR_VALUE) & !padding | filling,
            color_mask,
            zeta: ctx.reg(SET_ZSTENCIL_CLEAR_VALUE),
            zeta_mask,
        };
        (rect[0] < rect[2] && rect[1] < rect[3] && color_mask | zeta_mask != 0).then_some(clear)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_survive_packing() {
        for (format, w) in [(Color::R5g6b5, 0xf81f), (Color::A8r8g8b8, 0x1234_5678), (Color::X1r5g5b5One, 0xfc1f)] {
            assert_eq!(format.pack(format.unpack(w)), w);
        }
    }

    #[test]
    fn float_depth_survives_encoding() {
        for (zeta, v) in [(Zeta::Z16, 0x1234), (Zeta::Z16, 0xffff), (Zeta::Z24s8, 0x7f_0000), (Zeta::Z24s8, 0)] {
            assert_eq!(encode_depth(decode_depth(v, zeta, true), zeta, true), v);
        }
    }
}
