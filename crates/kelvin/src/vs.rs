//! Vertex processing on the CPU: the fixed function, and what happens to the
//! outputs of either kind of vertex processing.
//!
//! The formulas of the fixed function follow xemu's vsh-ff.c and vsh.c:
//! Copyright (c) 2015 espes, 2015 Jannik Vogel, 2020-2025 Matt Borgerson;
//! LGPL version 2 or later.

use crate::context::{Context, attr, xfctx};
use crate::methods::*;
use crate::vertex::Attributes;
use crate::vp::{self, V4, away_from_zero, dot, out};

/// Everything that selects vertex code. Part of a pipeline's key.
#[derive(Clone, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) struct VsState {
    pub program: bool,
    pub specular: bool,
    pub separate_specular: bool,
    /// Specular alpha comes from the vertex instead of being 1.
    pub specular_alpha: bool,
    pub fog: bool,
    pub fog_mode: FogMode,
    pub fog_abs: bool,
    pub point_params: bool,
    pub two_side: bool,
    /// Zero for programs.
    pub ff: Ff,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) enum FogMode {
    #[default]
    Linear,
    Exp,
    Exp2,
}

/// Where a material color comes from.
pub(crate) mod material {
    pub const MATERIAL: u8 = 0;
    pub const DIFFUSE: u8 = 1;
}

pub(crate) mod texgen {
    pub const OFF: u8 = 0;
    pub const EYE: u8 = 1;
    pub const OBJECT: u8 = 2;
    pub const SPHERE: u8 = 3;
    pub const REFLECTION: u8 = 4;
    pub const NORMAL: u8 = 5;
}

pub(crate) mod foggen {
    pub const SPEC_ALPHA: u8 = 0;
    pub const RADIAL: u8 = 1;
    pub const PLANAR: u8 = 2;
    pub const ABS_PLANAR: u8 = 3;
}

pub(crate) mod light {
    pub const OFF: u8 = 0;
    pub const INFINITE: u8 = 1;
    // 2 is a local light, the case without special treatment.
    pub const SPOT: u8 = 3;
}

#[derive(Clone, PartialEq, Eq, Hash, Debug, Default)]
pub(crate) struct Ff {
    /// Modelview matrices, 0 for no skinning.
    pub matrices: u8,
    /// The last weight is what the others leave of 1.
    pub last_weight: bool,
    pub normalize: bool,
    pub local_eye: bool,
    pub lighting: bool,
    /// Sources of emission, ambient, diffuse and specular, then for the back.
    pub materials: [u8; 8],
    pub lights: [u8; 8],
    pub texgen: [[u8; 4]; 4],
    pub texture_matrix: [bool; 4],
    pub infinite_viewer: bool,
    pub foggen: u8,
}

impl VsState {
    pub fn new(ctx: &Context) -> Self {
        let program = ctx.reg(SET_TRANSFORM_EXECUTION_MODE) & 3 == 2;
        let control = ctx.reg(SET_LIGHT_CONTROL);
        let fog = ctx.flag(SET_FOG_ENABLE);
        let (fog_mode, fog_abs) = match ctx.reg(SET_FOG_MODE) {
            0x800 => (FogMode::Exp, false),
            0x801 => (FogMode::Exp2, false),
            0x802 => (FogMode::Exp, true),
            0x803 => (FogMode::Exp2, true),
            0x804 => (FogMode::Linear, true),
            _ => (FogMode::Linear, false),
        };
        let lighting = ctx.flag(SET_LIGHTING_ENABLE);
        let ff = if program { Ff::default() } else { Ff::new(ctx, control, lighting, fog) };
        VsState {
            program,
            specular: ctx.flag(SET_SPECULAR_ENABLE),
            separate_specular: control & 1 != 0,
            specular_alpha: control & 1 << 17 != 0,
            fog,
            fog_mode: if fog { fog_mode } else { FogMode::Linear },
            fog_abs: fog && fog_abs,
            point_params: ctx.flag(SET_POINT_PARAMS_ENABLE),
            two_side: ctx.flag(SET_TWO_SIDED_LIGHT_EN),
            ff,
        }
    }
}

impl Ff {
    fn new(ctx: &Context, control: u32, lighting: bool, fog: bool) -> Self {
        let (matrices, last_weight) = match ctx.reg(SET_SKIN_MODE) {
            1 => (2, true),
            2 => (2, false),
            3 => (3, true),
            4 => (3, false),
            5 => (4, true),
            6 => (4, false),
            _ => (0, false),
        };
        let sources = ctx.reg(SET_COLOR_MATERIAL);
        let mask = ctx.reg(SET_LIGHT_ENABLE_MASK);
        Ff {
            matrices,
            last_weight,
            normalize: ctx.flag(SET_NORMALIZATION_ENABLE),
            local_eye: lighting && control & 1 << 16 != 0,
            lighting,
            materials: std::array::from_fn(|i| if lighting { (sources >> (2 * i) & 3) as u8 } else { 0 }),
            lights: std::array::from_fn(|i| if lighting { (mask >> (2 * i) & 3) as u8 } else { 0 }),
            texgen: std::array::from_fn(|t| {
                std::array::from_fn(|c| match ctx.reg(SET_TEXGEN_S + 16 * t as u32 + 4 * c as u32) {
                    0x2400 => texgen::EYE,
                    0x2401 => texgen::OBJECT,
                    0x2402 if c < 2 => texgen::SPHERE,
                    0x8512 if c < 3 => texgen::REFLECTION,
                    0x8511 if c < 3 => texgen::NORMAL,
                    _ => texgen::OFF,
                })
            }),
            texture_matrix: std::array::from_fn(|t| ctx.flag(SET_TEXTURE_MATRIX_ENABLE + 4 * t as u32)),
            infinite_viewer: ctx.flag(SET_TEXGEN_VIEW_MODEL),
            foggen: if fog { ctx.reg(SET_FOG_GEN_MODE) as u8 & 7 } else { 0 },
        }
    }
}

/// One light, as the shaders see it.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct Light {
    pub ambient: V4,
    pub diffuse: V4,
    pub specular: V4,
    pub back_ambient: V4,
    pub back_diffuse: V4,
    pub back_specular: V4,
    pub half: V4,
    /// Direction, and the range in w.
    pub direction: V4,
    pub falloff: V4,
    pub spot: V4,
    pub position: V4,
    pub attenuation: V4,
}

/// Vertex state other than the constants, as the shaders see it.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct Lights {
    pub lights: [Light; 8],
    pub scene_ambient: V4,
    /// Alpha is the material's.
    pub emission: V4,
    pub back_scene_ambient: V4,
    pub back_emission: V4,
    pub specular: V4,
    pub back_specular: V4,
    pub fog: V4,
    pub point: [V4; 2],
}

impl Lights {
    pub fn new(ctx: &Context) -> Self {
        let v3 = |method: u32, w: f32| {
            let [x, y, z] = ctx.reg3(method);
            [x, y, z, w]
        };
        let v4 = |method: u32| std::array::from_fn(|i| ctx.regf(method + 4 * i as u32));
        Lights {
            lights: std::array::from_fn(|i| {
                let (at, back) = (SET_LIGHT + 128 * i as u32, SET_BACK_LIGHT + 64 * i as u32);
                Light {
                    ambient: v3(at, 0.0),
                    diffuse: v3(at + 0x0c, 0.0),
                    specular: v3(at + 0x18, 0.0),
                    back_ambient: v3(back, 0.0),
                    back_diffuse: v3(back + 0x0c, 0.0),
                    back_specular: v3(back + 0x18, 0.0),
                    half: v3(at + 0x28, 0.0),
                    direction: v3(at + 0x34, ctx.regf(at + 0x24)),
                    falloff: v3(at + 0x40, 0.0),
                    spot: v4(at + 0x4c),
                    position: v3(at + 0x5c, 0.0),
                    attenuation: v3(at + 0x68, 0.0),
                }
            }),
            scene_ambient: v3(SET_SCENE_AMBIENT_COLOR, 0.0),
            emission: v3(SET_MATERIAL_EMISSION, ctx.regf(SET_MATERIAL_ALPHA)),
            back_scene_ambient: v3(SET_BACK_SCENE_AMBIENT_COLOR, 0.0),
            back_emission: v3(SET_BACK_MATERIAL_EMISSION, ctx.regf(SET_BACK_MATERIAL_ALPHA)),
            specular: v3(SET_SPECULAR_PARAMS, 0.0),
            back_specular: v3(SET_SPECULAR_PARAMS_BACK, 0.0),
            fog: v3(SET_FOG_PARAMS, 0.0),
            point: [v4(SET_POINT_PARAMS), v4(SET_POINT_PARAMS + 16)],
        }
    }
}

/// A vertex ready for the rasterizer.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Vertex {
    /// Pixels, depth units, and the clip space w.
    pub pos: V4,
    pub d0: V4,
    pub d1: V4,
    pub b0: V4,
    pub b1: V4,
    pub fog: f32,
    pub point: f32,
    pub t: [V4; 4],
}

fn v3(v: V4) -> [f32; 3] {
    [v[0], v[1], v[2]]
}

fn normalize(v: [f32; 3]) -> [f32; 3] {
    let l = dot(&v, &v).sqrt();
    v.map(|x| x / l)
}

fn times(c: &[V4], at: usize, v: V4) -> V4 {
    std::array::from_fn(|row| dot(&v, &c[at + row]))
}

/// The specular term, an approximation of a power of `x`.
fn shine(x: f32, lit: bool, p: V4) -> f32 {
    if !lit || x <= -p[0] {
        return 0.0;
    }
    let d = p[1] * x + p[2];
    if d == 0.0 {
        10000.0
    } else if d > 0.0 {
        ((x + p[0]) / d).clamp(0.0, 10000.0)
    } else {
        0.0
    }
}

/// Runs vertices through one draw's state.
pub(crate) struct Processor {
    pub state: VsState,
    pub program: Vec<vp::Instr>,
    pub constants: Vec<V4>,
    pub lights: Lights,
    pub point_size: f32,
}

impl Processor {
    pub fn new(ctx: &Context) -> Self {
        let state = VsState::new(ctx);
        Processor {
            program: if state.program { vp::program(&ctx.program, ctx.reg(SET_TRANSFORM_PROGRAM_START)) } else { Vec::new() },
            constants: ctx.constants.iter().map(|c| c.map(f32::from_bits)).collect(),
            lights: Lights::new(ctx),
            point_size: point_size(ctx),
            state,
        }
    }

    pub fn run(&mut self, v: &Attributes) -> Vertex {
        let mut fog = 0.0;
        let mut o = if self.state.program {
            let mut o = vp::run(&self.program, v, &mut self.constants);
            fog = o[out::FOG][0];
            o[out::POS][3] = away_from_zero(o[out::POS][3]);
            o
        } else {
            self.fixed(v, &mut fog)
        };
        for c in &mut o[out::POS][..2] {
            *c = (*c * 16.0).trunc() / 16.0;
        }
        if !self.state.point_params {
            o[out::PTS][0] = self.point_size;
        }
        let color = |v: V4| v.map(|x| if x.is_nan() { 1.0 } else { x.clamp(0.0, 1.0) });
        let second = |v: V4| {
            if !self.state.specular {
                return [0.0, 0.0, 0.0, 1.0];
            }
            let mut c = color(v);
            if !self.state.specular_alpha {
                c[3] = 1.0;
            }
            c
        };
        Vertex {
            pos: o[out::POS],
            d0: color(o[out::D0]),
            d1: second(o[out::D1]),
            b0: color(o[out::B0]),
            b1: second(o[out::B1]),
            fog: self.fog_factor(fog),
            point: o[out::PTS][0],
            t: std::array::from_fn(|t| o[out::T0 + t]),
        }
    }

    fn fog_factor(&self, d: f32) -> f32 {
        if !self.state.fog {
            return 1.0;
        }
        let p = self.lights.fog;
        let f = match self.state.fog_mode {
            FogMode::Linear => p[0] + d * p[1] - 1.0,
            FogMode::Exp => p[0] + (d * p[1] * 16.0).exp2() - 1.5,
            FogMode::Exp2 => p[0] + (-d * d * p[1] * p[1] * 32.0).exp2() - 1.5,
        };
        let (infinite, nan) = match self.state.fog_mode {
            FogMode::Linear => (1.0, 1.0),
            FogMode::Exp if !self.state.fog_abs => (1.0, 1.0),
            _ => (0.0, 0.0),
        };
        let f = if self.state.fog_abs { f.abs() } else { f };
        if d.is_infinite() {
            infinite
        } else if f.is_nan() {
            nan
        } else {
            f.clamp(-f32::MAX, f32::MAX)
        }
    }

    fn fixed(&self, v: &Attributes, fog: &mut f32) -> [V4; out::COUNT] {
        let (s, ff, c, l) = (&self.state, &self.state.ff, &self.constants, &self.lights);
        let position = v[attr::POSITION];
        let (diffuse, specular) = (v[attr::DIFFUSE], v[attr::SPECULAR]);
        let normal_in = [v[attr::NORMAL][0], v[attr::NORMAL][1], v[attr::NORMAL][2], 0.0];

        let eye = self.skin(xfctx::MODEL_VIEW, position, v[attr::WEIGHT]);
        let normal = v3(self.skin(xfctx::INVERSE_MODEL_VIEW, normal_in, v[attr::WEIGHT]));
        let normal = if ff.normalize { normalize(normal) } else { normal };

        let mut o = [[0.0, 0.0, 0.0, 1.0]; out::COUNT];
        let u = if ff.infinite_viewer { [0.0, 0.0, 1.0] } else { normalize(v3(eye)) };
        let un = dot(&u, &normal);
        let reflected: [f32; 3] = std::array::from_fn(|i| u[i] - 2.0 * un * normal[i]);
        for t in 0..4 {
            let plane = xfctx::TEXGEN_PLANE + 8 * t;
            let mut coord: V4 = std::array::from_fn(|i| match ff.texgen[t][i] {
                texgen::EYE => dot(&c[plane + i], &eye),
                texgen::OBJECT => dot(&c[plane + i], &position),
                texgen::SPHERE => {
                    let r = [reflected[0], reflected[1], reflected[2] + 1.0];
                    reflected[i] / (2.0 * dot(&r, &r).sqrt()) + 0.5
                }
                texgen::REFLECTION => reflected[i],
                texgen::NORMAL => normal[i],
                _ => v[attr::TEXTURE + t][i],
            });
            if ff.texture_matrix[t] {
                coord = times(c, xfctx::TEXTURE_MATRIX + 8 * t, coord);
            }
            o[out::T0 + t] = coord;
        }

        if ff.lighting {
            self.light(eye, normal, diffuse, specular, &mut o);
        } else {
            o[out::D0] = diffuse;
            o[out::D1] = specular;
            if !s.two_side {
                o[out::B0] = v[attr::BACK_DIFFUSE];
                o[out::B1] = v[attr::BACK_SPECULAR];
            }
        }
        if ff.lighting && !s.two_side {
            o[out::B0] = v[attr::BACK_DIFFUSE];
            o[out::B1] = v[attr::BACK_SPECULAR];
        }
        if s.specular && !s.separate_specular {
            if ff.lighting {
                for (to, from) in [(out::D0, out::D1), (out::B0, out::B1)] {
                    let add = o[from];
                    o[to].iter_mut().zip(add).take(3).for_each(|(to, add)| *to += add);
                }
            }
            o[out::D1] = specular;
            if !s.two_side {
                o[out::B1] = v[attr::BACK_SPECULAR];
            } else if ff.lighting {
                o[out::B1] = specular;
            }
        }

        let plane = c[xfctx::FOG_PLANE];
        *fog = match ff.foggen {
            foggen::SPEC_ALPHA => specular[3].clamp(0.0, 1.0),
            foggen::RADIAL => dot(&eye[..3], &eye[..3]).sqrt(),
            foggen::PLANAR => dot(&plane[..3], &eye[..3]) + plane[3],
            foggen::ABS_PLANAR => (dot(&plane[..3], &eye[..3]) + plane[3]).abs(),
            _ => v[attr::FOG][0],
        };

        // Without skinning the composite matrix includes the modelview one.
        let clip = times(c, xfctx::COMPOSITE, if ff.matrices == 0 { position } else { eye });
        let w = away_from_zero(clip[3]);
        let offset = c[xfctx::VIEWPORT_OFFSET];
        o[out::POS] = [clip[0] / w + offset[0], clip[1] / w + offset[1], clip[2] / w, w];

        if s.point_params {
            let [a, b] = &l.point;
            let e = times(c, xfctx::MODEL_VIEW, position);
            let d = dot(&e[..3], &e[..3]).sqrt();
            let min = b[3].min(63.875);
            let max = (a[3] + min).min(63.875);
            let size = 1.0 / (a[0] + a[1] * d + a[2] * d * d).sqrt() + b[2];
            o[out::PTS][0] = (size * a[3] + b[3]).max(min).min(max);
        }
        o
    }

    fn skin(&self, at: usize, v: V4, weight: V4) -> V4 {
        let (ff, c) = (&self.state.ff, &self.constants);
        if ff.matrices == 0 {
            return times(c, at, v);
        }
        let mut sum = [0.0; 4];
        let mut left = 1.0;
        for (m, w) in weight.into_iter().enumerate().take(ff.matrices as usize) {
            let w = if ff.last_weight && m + 1 == ff.matrices as usize { left } else { w };
            left -= w;
            let moved = times(c, at + 8 * m, v);
            sum = std::array::from_fn(|i| sum[i] + moved[i] * w);
        }
        sum
    }

    fn light(&self, eye: V4, normal: [f32; 3], diffuse: V4, specular: V4, o: &mut [V4; out::COUNT]) {
        let (ff, l) = (&self.state.ff, &self.lights);
        let pick = |source: u8| -> [f32; 3] {
            match source {
                material::MATERIAL => [1.0; 3],
                material::DIFFUSE => v3(diffuse),
                _ => v3(specular),
            }
        };
        let position = [eye[0] / eye[3], eye[1] / eye[3], eye[2] / eye[3]];
        let e = self.constants[xfctx::EYE_POSITION];
        let viewer = normalize(std::array::from_fn(|i| e[i] / e[3] - position[i]));
        let viewer = if ff.local_eye { viewer } else { [0.0; 3] };

        for back in 0..=self.state.two_side as usize {
            let [emission, ambient, shade, shine_source] = std::array::from_fn(|i| ff.materials[4 * back + i]);
            let (scene, glow, params) = if back == 0 {
                (l.scene_ambient, l.emission, l.specular)
            } else {
                (l.back_scene_ambient, l.back_emission, l.back_specular)
            };
            let normal = if back == 0 { normal } else { normal.map(|x| -x) };
            // The material emission factor scales the one color that comes
            // from the vertex; the driver folded the rest into the ambient.
            let mut first: [f32; 3] = if emission == material::MATERIAL || ambient == material::MATERIAL {
                let from_vertex = if emission != material::MATERIAL { emission } else { ambient };
                let f = if from_vertex == material::MATERIAL { [0.0; 3] } else { pick(from_vertex) };
                std::array::from_fn(|i| scene[i] + f[i] * glow[i])
            } else {
                let (e, a) = (pick(emission), pick(ambient));
                std::array::from_fn(|i| e[i] + a[i] * glow[i])
            };
            let mut second = [0.0; 3];
            for (n, light) in l.lights.iter().enumerate() {
                let kind = ff.lights[n];
                if kind == light::OFF {
                    continue;
                }
                let (to_light, half, mut fade);
                if kind == light::INFINITE {
                    to_light = normalize(v3(light.direction));
                    half = if ff.local_eye { normalize(std::array::from_fn(|i| to_light[i] + viewer[i])) } else { v3(light.half) };
                    fade = 1.0;
                } else {
                    let v: [f32; 3] = std::array::from_fn(|i| light.position[i] - position[i]);
                    let d = dot(&v, &v).sqrt();
                    if d > light.direction[3] {
                        continue;
                    }
                    to_light = normalize(v);
                    half = normalize(std::array::from_fn(|i| to_light[i] + viewer[i]));
                    fade = 1.0 / (light.attenuation[0] + light.attenuation[1] * d + light.attenuation[2] * d * d);
                }
                if kind == light::SPOT {
                    fade *= spot(dot(&light.spot[..3], &to_light) + light.spot[3], light.falloff);
                }
                let (nl, nh) = (dot(&normal, &to_light).max(0.0), dot(&normal, &half).max(0.0));
                let shine = shine(nh, nl > 0.0, params);
                let colors = if back == 0 {
                    [light.ambient, light.diffuse, light.specular]
                } else {
                    [light.back_ambient, light.back_diffuse, light.back_specular]
                };
                let (a, d, s) = (pick(ambient), pick(shade), pick(shine_source));
                for i in 0..3 {
                    first[i] += a[i] * (colors[0][i] * fade) + d[i] * (colors[1][i] * fade * nl);
                    second[i] += s[i] * (colors[2][i] * fade * shine);
                }
            }
            let alpha = match shade {
                material::MATERIAL => glow[3],
                material::DIFFUSE => diffuse[3],
                _ => specular[3],
            };
            let at = if back == 0 { [out::D0, out::D1] } else { [out::B0, out::B1] };
            o[at[0]] = [first[0], first[1], first[2], alpha];
            o[at[1]] = [second[0], second[1], second[2], specular[3]];
        }
    }
}

fn spot(s: f32, falloff: V4) -> f32 {
    if s <= 0.0 || s <= -falloff[0] {
        return 0.0;
    }
    if s >= 1.0 {
        return 1.0;
    }
    let d = falloff[1] * s + falloff[2];
    if d == 0.0 {
        1.0
    } else if d > 0.0 {
        ((s + falloff[0]) / d).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Pixels, from the register's eighths.
pub(crate) fn point_size(ctx: &Context) -> f32 {
    match ctx.reg(SET_POINT_SIZE) & 0x1ff {
        0 => 1.0,
        n => n as f32 / 8.0,
    }
}
