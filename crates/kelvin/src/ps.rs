//! Fragment processing: texture shader stages, register combiners and the
//! final combiner, decoded for both renderers and run here on the CPU.
//!
//! The behaviour follows xemu's psh.c, which is based on Cxbx's
//! PixelShader.cpp: Copyright (c) 2013 espes, 2015 Jannik Vogel, 2020-2025
//! Matt Borgerson; LGPL version 2 or later.

use crate::context::Context;
use crate::methods::*;
use crate::texture::{Shape, Texel, Texture, Unit, Wrap, cube_face, texel};
use crate::vp::{V4, dot};

/// Texture shader modes.
pub(crate) mod mode {
    pub const NONE: u8 = 0;
    pub const PROJECT_2D: u8 = 1;
    pub const PROJECT_3D: u8 = 2;
    pub const CUBE: u8 = 3;
    pub const PASS_THROUGH: u8 = 4;
    pub const CLIP_PLANE: u8 = 5;
    pub const BUMP: u8 = 6;
    pub const BUMP_LUMINANCE: u8 = 7;
    pub const DOT_ST: u8 = 9;
    pub const DOT_ZW: u8 = 0xa;
    pub const DOT_REFLECT_DIFFUSE: u8 = 0xb;
    pub const DOT_REFLECT_SPECULAR: u8 = 0xc;
    pub const DOT_STR_3D: u8 = 0xd;
    pub const DOT_STR_CUBE: u8 = 0xe;
    pub const DEPENDENT_AR: u8 = 0xf;
    pub const DEPENDENT_GB: u8 = 0x10;
    pub const DOT_PRODUCT: u8 = 0x11;
    pub const DOT_REFLECT_CONST: u8 = 0x12;

    pub fn samples(mode: u8) -> bool {
        matches!(mode, PROJECT_2D..=CUBE | BUMP | BUMP_LUMINANCE | DOT_ST | DOT_REFLECT_DIFFUSE..=DEPENDENT_GB | DOT_REFLECT_CONST)
    }
}

/// Combiner registers.
pub(crate) mod reg {
    pub const C0: u8 = 1;
    pub const C1: u8 = 2;
    pub const FOG: u8 = 3;
    pub const V0: u8 = 4;
    pub const V1: u8 = 5;
    pub const T0: u8 = 8;
    pub const R0: u8 = 0xc;
    pub const R1: u8 = 0xd;
    pub const SUM: u8 = 0xe;
    pub const PRODUCT: u8 = 0xf;
}

/// What a stage needs to know about its texture unit.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) struct Sampled {
    pub shape: Shape,
    /// Coordinates count texels.
    pub rect: bool,
    pub depth: bool,
    /// A depth texture whose comparisons are blended.
    pub smooth_depth: bool,
    pub bordered: bool,
    /// Texels beyond the edge have a color that is not black.
    pub border: bool,
    /// As in [`crate::texture::Sampler`].
    pub kernel: u8,
    pub alpha_kill: bool,
    pub color_key: u8,
    pub signed: u8,
    /// Two numbers of 16 bits, or one.
    pub wide: Option<Texel>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) struct Stage {
    pub mode: u8,
    /// Input mapping of dot products.
    pub mapping: u8,
    /// The earlier stage whose texel this one uses.
    pub input: u8,
    /// Signs of a clip plane stage, 1 for "less than zero passes".
    pub compare: u8,
    pub unit: Option<Sampled>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) struct Combiner {
    pub rgb_in: u32,
    pub rgb_out: u32,
    pub alpha_in: u32,
    pub alpha_out: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) enum Fog {
    #[default]
    Off,
    Linear,
    LinearAbs,
    Exp,
    ExpAbs,
    Exp2,
}

/// Everything that selects fragment code before the framebuffer. Part of a
/// pipeline's key.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) struct PsState {
    pub stages: [Stage; 4],
    pub combiners: Vec<Combiner>,
    pub final0: u32,
    pub final1: u32,
    pub mux_msb: bool,
    pub unique: [bool; 2],
    /// 0 to 7 as in GL; 7 without a test.
    pub alpha_func: u8,
    pub shadow_func: u8,
    pub fog: Fog,
    pub two_side: bool,
    pub point_sprite: bool,
    /// The color is Y, Cb and Cr: 1 as in video, 2 with the full range.
    pub yuv: u8,
}

pub(crate) fn func(gl: u32) -> u8 {
    (gl & 7) as u8
}

impl PsState {
    /// The stage that makes the fragment's depth.
    pub fn depth_stage(&self) -> Option<usize> {
        (1..4).find(|&i| self.stages[i].mode == mode::DOT_ZW)
    }

    pub fn new(ctx: &Context, units: &[Option<Unit>; 4], points: bool) -> Self {
        let control = ctx.reg(SET_COMBINER_CONTROL);
        let program = ctx.reg(SET_SHADER_STAGE_PROGRAM);
        let inputs = ctx.reg(SET_SHADER_OTHER_STAGE_INPUT);
        let mappings = ctx.reg(SET_DOT_RGBMAPPING);
        let clip = ctx.reg(SET_SHADER_CLIP_PLANE_MODE);
        let stages: [Stage; 4] = std::array::from_fn(|i| {
            let mode = (program >> (5 * i) & 31) as u8;
            let dots = matches!(mode, mode::DOT_ST..=mode::DOT_STR_CUBE | mode::DOT_PRODUCT | mode::DOT_REFLECT_CONST);
            Stage {
                mode,
                mapping: if i > 0 && dots { (mappings >> (4 * (i - 1)) & 7) as u8 } else { 0 },
                input: match i {
                    2 => (inputs >> 16 & 15).min(1) as u8,
                    3 => (inputs >> 20 & 15).min(2) as u8,
                    _ => 0,
                },
                compare: if mode == mode::CLIP_PLANE { (clip >> (4 * i) & 15) as u8 } else { 0 },
                unit: units[i].as_ref().filter(|_| mode::samples(mode)).map(|u| Sampled {
                    shape: u.shape,
                    rect: u.image.layout == crate::texture::Layout::Linear,
                    depth: u.image.depth_format(),
                    smooth_depth: u.image.depth_format() && u.sampler.mag_linear,
                    bordered: u.bordered.is_some(),
                    border: u.sampler.wrap.contains(&Wrap::Border) && u.sampler.border != 0,
                    kernel: u.sampler.kernel,
                    alpha_kill: u.alpha_kill,
                    color_key: u.color_key,
                    signed: u.image.signed,
                    wide: Some(u.image.texel).filter(|t| t.wide()),
                }),
            }
        });
        let shadows = stages.iter().any(|s| s.unit.is_some_and(|u| u.depth));
        PsState {
            stages,
            combiners: (0..(control & 0xff).min(8))
                .map(|i| Combiner {
                    rgb_in: ctx.reg(SET_COMBINER_COLOR_ICW + 4 * i),
                    rgb_out: ctx.reg(SET_COMBINER_COLOR_OCW + 4 * i),
                    alpha_in: ctx.reg(SET_COMBINER_ALPHA_ICW + 4 * i),
                    alpha_out: ctx.reg(SET_COMBINER_ALPHA_OCW + 4 * i),
                })
                .collect(),
            final0: ctx.reg(SET_COMBINER_SPECULAR_FOG_CW0),
            final1: ctx.reg(SET_COMBINER_SPECULAR_FOG_CW1),
            mux_msb: control >> 8 & 1 != 0,
            unique: [control >> 12 & 1 != 0, control >> 16 & 1 != 0],
            alpha_func: if ctx.flag(SET_ALPHA_TEST_ENABLE) { func(ctx.reg(SET_ALPHA_FUNC)) } else { 7 },
            shadow_func: if shadows { func(ctx.reg(SET_SHADOW_COMPARE_FUNC)) } else { 0 },
            fog: match ctx.reg(SET_FOG_MODE) {
                _ if !ctx.flag(SET_FOG_ENABLE) => Fog::Off,
                0x800 => Fog::Exp,
                0x801 | 0x803 => Fog::Exp2,
                0x802 => Fog::ExpAbs,
                0x804 => Fog::LinearAbs,
                _ => Fog::Linear,
            },
            two_side: ctx.flag(SET_TWO_SIDED_LIGHT_EN),
            point_sprite: points && ctx.flag(SET_POINT_SMOOTH_ENABLE),
            yuv: (ctx.reg(SET_CONTROL0) >> 28 & 3) as u8 % 3,
        }
    }
}

/// Numbers fragment code uses, as the shaders see them.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PsValues {
    /// Constants 0 and 1 of the eight stages, then the final combiner's.
    pub c0: [V4; 9],
    pub c1: [V4; 9],
    pub fog_color: V4,
    /// Bump environment matrices: 00, 01, 10, 11.
    pub bump: [V4; 4],
    /// Luminance scale and offset, then the largest depth of a shadow map.
    pub luminance: [V4; 4],
    /// To texel coordinates and back, for bordered textures: size of the
    /// inside, and one texel of the whole.
    pub inside: [V4; 4],
    pub texel: [V4; 4],
    pub key: [u32; 4],
    pub key_mask: [u32; 4],
    pub eye: V4,
    pub alpha_ref: f32,
    /// Bias and factor.
    pub fog: [f32; 2],
    pub pad: f32,
}

fn argb(v: u32) -> V4 {
    let [b, g, r, a] = v.to_le_bytes().map(|b| b as f32 / 255.0);
    [r, g, b, a]
}

impl PsValues {
    pub fn new(ctx: &Context, units: &[Option<Unit>; 4]) -> Self {
        let mut v = PsValues::default();
        for i in 0..8 {
            v.c0[i] = argb(ctx.reg(SET_COMBINER_FACTOR0 + 4 * i as u32));
            v.c1[i] = argb(ctx.reg(SET_COMBINER_FACTOR1 + 4 * i as u32));
        }
        v.c0[8] = argb(ctx.reg(SET_SPECULAR_FOG_FACTOR));
        v.c1[8] = argb(ctx.reg(SET_SPECULAR_FOG_FACTOR + 4));
        let fog = ctx.reg(SET_FOG_COLOR).to_le_bytes().map(|b| b as f32 / 255.0);
        v.fog_color = fog;
        for (i, unit) in units.iter().enumerate() {
            let at = crate::texture::UNIT * i as u32;
            let m = |n: u32| ctx.regf(SET_TEXTURE_BUMP_ENV_MAT + at + 4 * n);
            v.bump[i] = [m(0), m(1), m(3), m(2)];
            v.key[i] = ctx.reg(SET_COLOR_KEY_COLOR + 4 * i as u32);
            let (scale, offset) = (ctx.regf(SET_TEXTURE_BUMP_ENV_SCALE + at), ctx.regf(SET_TEXTURE_BUMP_ENV_OFFSET + at));
            v.luminance[i] = [scale, offset, 0.0, 0.0];
            if let Some(u) = unit {
                v.luminance[i][2] = u.image.texel.depth_max().unwrap_or(0.0);
                v.key_mask[i] = u.color_key_mask;
                let size = [u.image.width, u.image.height, u.image.depth].map(|s| 1.0 / s as f32);
                v.texel[i] = [size[0], size[1], size[2], 0.0];
                if let Some(logs) = u.bordered {
                    let [w, h, d] = logs.map(|l| (1u32 << l) as f32);
                    v.inside[i] = [w, h, d, 0.0];
                }
            }
        }
        let eye = ctx.reg3(0x181c);
        v.eye = [eye[0], eye[1], eye[2], 0.0];
        v.fog = [ctx.regf(SET_FOG_PARAMS), ctx.regf(SET_FOG_PARAMS + 4)];
        v.alpha_ref = (ctx.reg(SET_ALPHA_REF) & 0xff) as f32;
        v
    }
}

/// How much of a color fog leaves, from the interpolated distance.
fn fog_factor(mode: Fog, d: f32, [bias, factor]: [f32; 2]) -> f32 {
    let (endless, nan) = (d.abs() > 1e20, d.abs() > 1e33);
    let d = if endless && factor == 0.0 { 0.0 } else { d };
    let x = bias - 1.5 + d * factor;
    let (f, unknown) = match mode {
        Fog::Off => return 1.0,
        Fog::Linear => (bias - 1.0 + d * factor, 1.0),
        Fog::LinearAbs => (bias - 1.0 + d.abs() * factor, 1.0),
        Fog::Exp => ((16.0 * x).exp2(), 1.0),
        Fog::ExpAbs => ((-16.0 * x.abs()).exp2(), 0.0),
        Fog::Exp2 => ((-32.0 * x * x).exp2(), 0.0),
    };
    let linear = matches!(mode, Fog::Linear | Fog::LinearAbs);
    if nan || endless && (linear || factor != 0.0) { unknown } else { f.clamp(0.0, 1.0) }
}

/// What the rasterizer gives for one pixel.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Fragment {
    pub v0: V4,
    pub v1: V4,
    pub fog: f32,
    pub t: [V4; 4],
}

pub(crate) fn compare(func: u8, a: f32, b: f32) -> bool {
    match func {
        0 => false,
        1 => a < b,
        2 => a == b,
        3 => a <= b,
        4 => a > b,
        5 => a != b,
        6 => a >= b,
        _ => true,
    }
}

/// Bytes as two's complement.
fn sign3(x: f32) -> f32 {
    let x = x * 255.0;
    if x >= 127.5 { (x - 256.0) / 127.0 } else { x / 127.0 }
}

/// Red is Y, green Cb and blue Cr, with the numbers of BT.601. The hardware's
/// green is up to 3 of 255 off from this.
fn from_yuv(c: V4, studio: bool) -> V4 {
    let [y, cb, cr] = std::array::from_fn(|i| (c[i].clamp(0.0, 1.0) * 255.0 + 0.5).floor() - if i > 0 { 128.0 } else { 0.0 });
    let rgb = if studio {
        let y = 1.164 * (y - 16.0);
        [y + 1.596 * cr, y - 0.391 * cb - 0.813 * cr, y + 2.018 * cb]
    } else {
        [y + 1.402 * cr, y - 0.344 * cb - 0.714 * cr, y + 1.772 * cb]
    };
    let [r, g, b] = rgb.map(|x: f32| x.floor().clamp(0.0, 255.0) / 255.0);
    [r, g, b, c[3]]
}

/// The depth of a quotient, in depth units.
fn divided_depth(q: f32) -> f32 {
    if q < 0.0 { 16777215.0 } else { q.min(16777215.0) }
}

fn map_dot(mapping: u8, t: V4) -> [f32; 3] {
    let rgb = |f: &dyn Fn(f32) -> f32| [f(t[0]), f(t[1]), f(t[2])];
    match mapping {
        1 => rgb(&|x| (x * 255.0 - 128.0) / 127.0),
        2 => rgb(&|x| {
            let x = x * 255.0;
            if x >= 128.0 { (x - 255.5) / 127.5 } else { (x + 0.5) / 127.5 }
        }),
        3 => rgb(&sign3),
        4..=7 => {
            let byte = |x: f32| (x * 255.0 + 0.5).floor();
            let (hi, lo) = (byte(t[3]) * 256.0 + byte(t[0]), byte(t[1]) * 256.0 + byte(t[2]));
            if mapping == 4 {
                return [hi / 65535.0, lo / 65535.0, 1.0];
            }
            let signed = |v: f32| match mapping {
                5 => (v - 32768.0) / 32767.0,
                6 => (if v >= 32768.0 { v - 65535.5 } else { v + 0.5 }) / 32767.5,
                _ => (if v >= 32768.0 { v - 65536.0 } else { v }) / 32767.0,
            };
            let (h, l) = (signed(hi), signed(lo));
            [h, l, (1.0 - h * h - l * l).max(0.0).sqrt()]
        }
        _ => [t[0], t[1], t[2]],
    }
}

/// Where cube coordinates fall in a flat texture.
fn cube_to_flat(c: [f32; 3]) -> [f32; 3] {
    let [x, y, z] = c;
    let (ax, ay, az) = (x.abs(), y.abs(), z.abs());
    let (s, t, m) = if ax > ay && ax > az {
        (if x > 0.0 { -z } else { z }, y, ax)
    } else if ay > ax && ay > az {
        (x, if y > 0.0 { -z } else { z }, ay)
    } else {
        (if z > 0.0 { x } else { -x }, y, az)
    };
    [s / m, t / m, 0.0]
}

/// The fragment part of one draw.
pub(crate) struct Shader<'a> {
    pub state: &'a PsState,
    pub values: &'a PsValues,
    pub units: [Option<(Unit, Texture)>; 4],
}

type Quad<T> = [T; 4];

impl Shader<'_> {
    /// Colors of a 2x2 block of pixels; None where one was killed. The
    /// block's pixels must all have valid inputs, covered or not, because
    /// mipmap levels come from their differences.
    /// Depths too, if a texture shader makes them.
    pub fn run(&self, f: &Quad<Fragment>, depth: &mut Quad<f32>) -> Quad<Option<V4>> {
        let mut t = [[[0.0, 0.0, 0.0, 1.0f32]; 4]; 4];
        // The same as bytes, which later stages read whatever their signs.
        let mut raw = t;
        let mut dots = [[0.0f32; 4]; 4];
        let mut dead = [false; 4];
        for (i, stage) in self.state.stages.iter().enumerate() {
            self.stage(i, stage, f, [&mut t, &mut raw], &mut dots, &mut dead);
            if stage.mode == mode::DOT_ZW && i > 0 {
                *depth = std::array::from_fn(|p| divided_depth(dots[i - 1][p] / dots[i][p]));
            }
        }
        std::array::from_fn(|p| {
            if dead[p] {
                return None;
            }
            let mut c = self.combine(&f[p], &std::array::from_fn(|i| t[i][p]));
            if self.state.yuv != 0 {
                c = from_yuv(c, self.state.yuv == 1);
            }
            let alpha = (c[3].clamp(0.0, 1.0) * 255.0).round_ties_even();
            compare(self.state.alpha_func, alpha, self.values.alpha_ref).then_some(c)
        })
    }

    fn stage(&self, i: usize, s: &Stage, f: &Quad<Fragment>, [t, raw]: [&mut [Quad<V4>; 4]; 2], dots: &mut [[f32; 4]; 4], dead: &mut [bool; 4]) {
        let from = s.input as usize;
        let mut coords = [[0.0f32; 4]; 4];
        let mut luminance = [1.0f32; 4];
        for p in 0..4 {
            let c = f[p].t[i];
            let xyz = [c[0], c[1], c[2]];
            let texel = raw[from][p];
            if matches!(s.mode, mode::DOT_ST..=mode::DOT_STR_CUBE | mode::DOT_PRODUCT | mode::DOT_REFLECT_CONST) {
                dots[i][p] = dot(&xyz, &map_dot(s.mapping, texel));
            }
            let d = |n: usize| dots[n][p];
            coords[p] = match s.mode {
                mode::NONE => {
                    t[i][p] = [0.0, 0.0, 0.0, 1.0];
                    continue;
                }
                mode::PASS_THROUGH => {
                    t[i][p] = c.map(|x| x.clamp(0.0, 1.0));
                    raw[i][p] = t[i][p];
                    continue;
                }
                mode::CLIP_PLANE => {
                    dead[p] |= (0..4).any(|n| if s.compare & 1 << n != 0 { c[n] >= 0.0 } else { c[n] < 0.0 });
                    (t[i][p], raw[i][p]) = ([0.0; 4], [0.0; 4]);
                    continue;
                }
                mode::PROJECT_2D => [c[0] / c[3], c[1] / c[3], 0.0, 0.0],
                mode::PROJECT_3D => [c[0] / c[3], c[1] / c[3], c[2] / c[3], c[2] / c[3]],
                mode::CUBE => c,
                mode::BUMP | mode::BUMP_LUMINANCE => {
                    let (ds, dt) = (sign3(texel[2]), sign3(texel[1]));
                    let m = self.values.bump[i];
                    luminance[p] = texel[0];
                    [c[0] + m[0] * ds + m[2] * dt, c[1] + m[1] * ds + m[3] * dt, c[2], 0.0]
                }
                mode::DOT_ST if i > 0 => [d(i - 1), d(i), 0.0, 0.0],
                mode::DOT_REFLECT_DIFFUSE if i == 2 => {
                    let next = &self.state.stages[3];
                    let c3 = f[p].t[3];
                    let last = dot(&c3[..3], &map_dot(next.mapping, raw[next.input as usize][p]));
                    [d(1), d(2), last, 0.0]
                }
                mode::DOT_STR_3D | mode::DOT_STR_CUBE if i == 3 => [d(1), d(2), d(3), 0.0],
                mode::DOT_REFLECT_SPECULAR | mode::DOT_REFLECT_CONST if i == 3 => {
                    let n = [d(1), d(2), d(3)];
                    let e = if s.mode == mode::DOT_REFLECT_CONST {
                        [self.values.eye[0], self.values.eye[1], self.values.eye[2]]
                    } else {
                        [f[p].t[1][3], f[p].t[2][3], f[p].t[3][3]]
                    };
                    let k = 2.0 * dot(&n, &e) / dot(&n, &n);
                    [k * n[0] - e[0], k * n[1] - e[1], k * n[2] - e[2], 0.0]
                }
                mode::DEPENDENT_AR => [texel[3], texel[0], 0.0, 0.0],
                mode::DEPENDENT_GB => [texel[1], texel[2], 0.0, 0.0],
                _ => {
                    (t[i][p], raw[i][p]) = ([0.0; 4], [0.0; 4]);
                    continue;
                }
            };
        }
        if !mode::samples(s.mode) {
            return;
        }
        let Some((unit, texture)) = &self.units[i] else {
            t[i] = [[0.0, 0.0, 0.0, 1.0]; 4];
            return;
        };
        let sampled = s.unit.unwrap_or_default();
        let wants_cube = matches!(
            s.mode,
            mode::CUBE | mode::DOT_REFLECT_DIFFUSE | mode::DOT_REFLECT_SPECULAR | mode::DOT_REFLECT_CONST | mode::DOT_STR_CUBE
        );
        let size = texture.size();
        let mut at = [[0.0f32; 3]; 4];
        let mut faces = [0; 4];
        for p in 0..4 {
            let mut c = [coords[p][0], coords[p][1], coords[p][2]];
            if sampled.shape == Shape::Cube {
                if !wants_cube {
                    c = [1.0, c[1], -c[0]];
                }
                (faces[p], at[p]) = cube_face(c);
                if sampled.bordered {
                    let (inside, texel) = (self.values.inside[i], self.values.texel[i]);
                    at[p] = std::array::from_fn(|n| if n < 2 { (at[p][n] * inside[n] + 4.0) * texel[n] } else { 0.0 });
                }
                continue;
            }
            if wants_cube {
                c = cube_to_flat(c);
            }
            if sampled.shape != Shape::Volume || s.mode == mode::PROJECT_2D {
                c[2] = 0.0;
            }
            at[p] = std::array::from_fn(|n| {
                if sampled.rect {
                    c[n] / size[n]
                } else if sampled.bordered {
                    (c[n] * self.values.inside[i][n] + 4.0) * self.values.texel[i][n]
                } else {
                    c[n]
                }
            });
        }
        let length = |a: [f32; 3], b: [f32; 3]| (0..3).map(|n| ((a[n] - b[n]) * size[n]).powi(2)).sum::<f32>().sqrt();
        let rho = length(at[1], at[0]).max(length(at[2], at[0]));
        let lod = if rho > 0.0 { rho.log2() } else { -1000.0 };
        for p in 0..4 {
            let mut sampler = unit.sampler;
            if sampled.shape == Shape::Cube {
                sampler.wrap = [Wrap::Edge; 3];
            }
            [raw[i][p], t[i][p]] = if sampled.depth {
                let max = self.values.luminance[i][2];
                let z = if s.mode == mode::PROJECT_3D { coords[p][3].clamp(0.0, max) } else { 0.0 };
                let func = self.state.shadow_func;
                sampler.min_linear = sampler.mag_linear;
                [texture.sample(faces[p], at[p], 0.0, &sampler, &|v| [compare(func, v[0], z) as u32 as f32; 4]); 2]
            } else {
                texel(texture.sample(faces[p], at[p], lod, &sampler, &|v| v), unit.image.texel, unit.image.signed)
            };
            if s.mode == mode::BUMP_LUMINANCE {
                let [scale, offset, ..] = self.values.luminance[i];
                for c in t[i][p][..3].iter_mut().chain(&mut raw[i][p][..3]) {
                    *c *= scale * luminance[p] + offset;
                }
            }
            let c = &mut t[i][p];
            dead[p] |= sampled.alpha_kill && c[3] == 0.0;
            if sampled.color_key != 0 {
                let b = raw[i][p].map(|x| (x * 255.0 + 0.5) as u32);
                let color = b[3] << 24 | b[0] << 16 | b[1] << 8 | b[2];
                if (color ^ self.values.key[i]) & self.values.key_mask[i] == 0 {
                    match sampled.color_key {
                        1 => c[3] = 0.0,
                        2 => *c = [0.0; 4],
                        _ => dead[p] = true,
                    }
                }
            }
        }
    }

    fn combine(&self, f: &Fragment, t: &[V4; 4]) -> V4 {
        let (state, values) = (self.state, self.values);
        let mut r = [[0.0f32; 4]; 16];
        let fog = values.fog_color;
        r[reg::FOG as usize] = [fog[0], fog[1], fog[2], fog_factor(self.state.fog, f.fog, values.fog)];
        r[reg::V0 as usize] = f.v0;
        r[reg::V1 as usize] = f.v1;
        r[reg::T0 as usize..reg::T0 as usize + 4].copy_from_slice(t);
        r[reg::R0 as usize][3] = t[0][3];
        for (n, c) in state.combiners.iter().enumerate() {
            r[reg::C0 as usize] = values.c0[if state.unique[0] { n } else { 0 }];
            r[reg::C1 as usize] = values.c1[if state.unique[1] { n } else { 0 }];
            let before = r;
            let a = before[reg::R0 as usize][3];
            let second = if state.mux_msb { a >= 0.5 } else { (a.max(0.0) * 255.0 + 0.5) as u32 & 1 != 0 };
            portion(&mut r, &before, c.rgb_in, c.rgb_out, second, false);
            portion(&mut r, &before, c.alpha_in, c.alpha_out, second, true);
        }

        r[reg::C0 as usize] = values.c0[8];
        r[reg::C1 as usize] = values.c1[8];
        let (w0, w1) = (state.final0, state.final1);
        if w0 | w1 == 0 {
            return r[reg::R0 as usize];
        }
        let flip = |v: V4, on: bool| v.map(|x| if on { 1.0 - x.max(0.0) } else { x.max(0.0) });
        let (v1, r0) = (flip(r[reg::V1 as usize], w1 & 0x40 != 0), flip(r[reg::R0 as usize], w1 & 0x20 != 0));
        for i in 0..3 {
            let sum = v1[i] + r0[i];
            r[reg::SUM as usize][i] = if w1 & 0x80 != 0 { sum.clamp(0.0, 1.0) } else { sum };
        }
        r[reg::SUM as usize][3] = 0.0;
        let (e, g) = (input(&r, w1 >> 24, false), input(&r, w1 >> 16, false));
        r[reg::PRODUCT as usize] = [e[0] * g[0], e[1] * g[1], e[2] * g[2], 0.0];
        let [a, b, c, d] = [24, 16, 8, 0].map(|s| input(&r, w0 >> s, false));
        let alpha = input(&r, w1 >> 8, true)[3];
        let [red, green, blue] = std::array::from_fn(|i| d[i] + c[i] * (1.0 - a[i]) + b[i] * a[i]);
        [red, green, blue, alpha]
    }
}

/// One combiner input. Alpha portions read a single value, given in all four.
fn input(r: &[V4; 16], byte: u32, alpha: bool) -> V4 {
    let v = r[(byte & 15) as usize];
    let from_alpha = byte & 0x10 != 0;
    let v = match (alpha, from_alpha) {
        (_, true) => [v[3]; 4],
        (true, false) => [v[2]; 4],
        _ => v,
    };
    v.map(|x| match byte >> 5 & 7 {
        0 => x.max(0.0),
        1 => 1.0 - x.clamp(0.0, 1.0),
        2 => 2.0 * x.max(0.0) - 1.0,
        3 => -2.0 * x.max(0.0) + 1.0,
        4 => x.max(0.0) - 0.5,
        5 => -x.max(0.0) + 0.5,
        6 => x,
        _ => -x,
    })
}

/// When the sum goes to a register that a product also goes to, the register
/// gets the second product, even if that one goes nowhere itself.
pub(crate) fn shares_target(word: u32) -> bool {
    let to = word >> 8 & 15;
    to == word >> 4 & 15 || to == word & 15
}

fn portion(r: &mut [V4; 16], before: &[V4; 16], inputs: u32, word: u32, second: bool, alpha: bool) {
    let [a, b, c, d] = [24, 16, 8, 0].map(|s| input(before, inputs >> s, alpha));
    let flags = word >> 12;
    let product = |x: V4, y: V4, dots: bool| -> V4 {
        if dots && !alpha {
            [x[0] * y[0] + x[1] * y[1] + x[2] * y[2]; 4]
        } else {
            std::array::from_fn(|i| x[i] * y[i])
        }
    };
    let (ab, cd) = (product(a, b, flags & 2 != 0), product(c, d, flags & 1 != 0));
    let sum = if flags & 4 != 0 { if second { cd } else { ab } } else { std::array::from_fn(|i| ab[i] + cd[i]) };
    let out = |v: V4| {
        v.map(|x| {
            let x = match flags >> 3 & 7 {
                1 => x - 0.5,
                2 => x * 2.0,
                3 => (x - 0.5) * 2.0,
                4 => x * 4.0,
                6 => x / 2.0,
                _ => x,
            };
            x.clamp(-1.0, 1.0)
        })
    };
    let sum = if shares_target(word) { cd } else { sum };
    for (to, v, blue_to_alpha) in [(word >> 4, ab, flags & 0x80 != 0), (word, cd, flags & 0x40 != 0), (word >> 8, sum, false)] {
        let to = (to & 15) as u8;
        if !matches!(to, reg::V0 | reg::V1 | reg::T0..=reg::R1) {
            continue;
        }
        let v = out(v);
        let to = &mut r[to as usize];
        if alpha {
            to[3] = v[3];
        } else {
            to[..3].copy_from_slice(&v[..3]);
            if blue_to_alpha {
                to[3] = v[2];
            }
        }
    }
}
