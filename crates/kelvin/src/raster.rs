//! The reference renderer: draws and clears on the CPU, one pixel at a time.

use crate::context::Context;
use crate::methods::*;
use crate::prims::{self, Fill};
use crate::ps::{Fragment, PsState, PsValues, Shader, compare};
use crate::target::*;
use crate::texture::{Texture, Unit};
use crate::vertex;
use crate::vp::V4;
use crate::vs::{Processor, Vertex};
use crate::{Memory, Stats};

/// Clip space vertices nearer than this are cut off.
const NEAR: f32 = 1.0 / (1 << 20) as f32;

/// A corner while clipping: x, y and z times w, then w, then the varyings.
const VARYINGS: usize = 25;

#[derive(Clone, Copy)]
struct Corner {
    pos: V4,
    v: [f32; VARYINGS],
}

/// The whole state of a draw, for its triangles.
struct Draw<'a> {
    surface: Surface,
    rop: RopState,
    values: RopValues,
    shader: Shader<'a>,
    flat: bool,
    perspective: bool,
    two_side: bool,
    /// Which facings are dropped: front, back.
    cull: [bool; 2],
    front_clockwise: bool,
    /// Drawing filled polygons.
    solid: bool,
    passed: u32,
}

/// Facings that culling drops, front and back.
pub(crate) fn culled(ctx: &Context) -> [bool; 2] {
    if !ctx.flag(SET_CULL_FACE_ENABLE) {
        return [false; 2];
    }
    match ctx.reg(SET_CULL_FACE) {
        0x404 => [true, false],
        0x405 => [false, true],
        0x408 => [true; 2],
        _ => [false; 2],
    }
}

/// Clockwise on the screen is the front.
pub(crate) fn front_clockwise(ctx: &Context) -> bool {
    ctx.reg(SET_FRONT_FACE) == 0x900
}

/// Whether colors, fog and coordinates follow perspective.
pub(crate) fn perspective(ctx: &Context) -> bool {
    ctx.reg(SET_CONTROL0) & 1 << 20 != 0
}

pub(crate) fn line_width(ctx: &Context) -> f32 {
    ctx.reg(SET_LINE_WIDTH) as f32 / 8.0
}

pub(crate) fn is_polygon(kind: u32) -> bool {
    kind >= prim::TRIANGLES
}

/// Draws the context's assembly. Returns how many samples passed.
pub(crate) fn draw(ctx: &Context, mem: &mut dyn Memory, stats: &mut Stats) -> u32 {
    let a = &ctx.assembly;
    let surface = Surface::new(ctx, mem);
    let rop = RopState::new(ctx, &surface);
    if rop.idle() {
        return 0;
    }
    let polygons = is_polygon(a.prim);
    let fills = [SET_FRONT_POLYGON_MODE, SET_BACK_POLYGON_MODE].map(|m| if polygons { Fill::from_gl(ctx.reg(m)) } else { Fill::Solid });
    let mut processor = Processor::new(ctx);
    let vertices: Vec<Vertex> = vertex::assemble(ctx, mem, usize::MAX).iter().map(|v| processor.run(v)).collect();
    stats.vertices += vertices.len() as u64;

    let units: [Option<Unit>; 4] = std::array::from_fn(|i| Unit::new(ctx, i));
    let points = a.prim == prim::POINTS || polygons && fills[0] == Fill::Point;
    let state = PsState::new(ctx, &units, points);
    let ps_values = PsValues::new(ctx, &units);
    let mut textures = [None, None, None, None];
    for (i, unit) in units.iter().enumerate() {
        if state.stages[i].unit.is_some()
            && let Some(unit) = unit
        {
            textures[i] = Texture::decode(&unit.image, mem).map(|t| (*unit, t));
        }
    }
    let first = ctx.reg(SET_FLAT_SHADE_OP) & 1 != 0;
    let mut draw = Draw {
        surface,
        rop,
        values: RopValues::new(ctx, &surface, fills[0], polygons),
        shader: Shader { state: &state, values: &ps_values, units: textures },
        flat: ctx.reg(SET_SHADE_MODE) == 0x1d00,
        perspective: perspective(ctx),
        two_side: state.two_side,
        cull: if polygons { culled(ctx) } else { [false; 2] },
        front_clockwise: front_clockwise(ctx),
        solid: polygons,
        passed: 0,
    };
    let vram = mem.vram();
    let n = vertices.len() as u32;
    let area = |t: &[u32; 3]| {
        let [a, b, c] = t.map(|i| vertices[i as usize].pos);
        let area = (b[0] - a[0]) as f64 * (c[1] - a[1]) as f64 - (c[0] - a[0]) as f64 * (b[1] - a[1]) as f64;
        // The sign of w turns a corner's position around.
        if (a[3] < 0.0) ^ (b[3] < 0.0) ^ (c[3] < 0.0) { -area } else { area }
    };
    let mut thin: Vec<prims::Thin> = Vec::new();
    if polygons {
        prims::triangles(a.prim, n, draw.flat, first, |t| {
            let area = area(&t);
            if area == 0.0 {
                return;
            }
            let front = (area > 0.0) == draw.front_clockwise;
            if draw.cull[!front as usize] || fills[!front as usize] != Fill::Solid {
                return;
            }
            let corners = t.map(|i| draw.corner(&vertices[i as usize], &vertices[t[0] as usize], front));
            draw.polygon(&corners, vram);
        });
    }
    draw.solid = false;
    let modes: &[Fill] = if fills[0] == fills[1] { &fills[..1] } else { &fills };
    for &fill in modes.iter().filter(|&&f| !polygons || f != Fill::Solid) {
        prims::thin(a.prim, n, first, fill, |t| {
            if !polygons {
                thin.push(t);
                return;
            }
            let area = area(&t.polygon);
            let front = (area > 0.0) == draw.front_clockwise;
            if area != 0.0 && !draw.cull[!front as usize] && fills[!front as usize] == fill {
                thin.push(t);
            }
        });
    }
    let width = line_width(ctx);
    for t in thin {
        let front = !polygons || (area(&t.polygon) > 0.0) == draw.front_clockwise;
        let [a, b] = t.ends.map(|i| vertices[i as usize]);
        let flat = vertices[t.flat as usize];
        if t.ends[0] == t.ends[1] {
            let c = draw.corner(&a, &flat, front);
            draw.point(&c, a.point, state.point_sprite, vram);
        } else {
            let ends = [draw.corner(&a, &flat, front), draw.corner(&b, &flat, front)];
            draw.line(ends, width, vram);
        }
    }
    draw.passed
}

fn mix(a: &Corner, b: &Corner, t: f32) -> Corner {
    Corner {
        pos: std::array::from_fn(|i| a.pos[i] + (b.pos[i] - a.pos[i]) * t),
        v: std::array::from_fn(|i| a.v[i] + (b.v[i] - a.v[i]) * t),
    }
}

impl Draw<'_> {
    fn corner(&self, v: &Vertex, flat: &Vertex, front: bool) -> Corner {
        let colors = if self.flat { flat } else { v };
        let (c0, c1) = if front || !self.two_side { (colors.d0, colors.d1) } else { (colors.b0, colors.b1) };
        let mut out = [0.0; VARYINGS];
        out[..4].copy_from_slice(&c0);
        out[4..8].copy_from_slice(&c1);
        out[8] = v.fog;
        for (i, t) in v.t.iter().enumerate() {
            out[9 + 4 * i..13 + 4 * i].copy_from_slice(t);
        }
        let [x, y, z, w] = v.pos;
        let [sx, sy] = self.surface.samples.map(|s| s as f32);
        Corner { pos: [x * sx * w, y * sy * w, z * w, w], v: out }
    }

    fn polygon(&mut self, corners: &[Corner; 3], vram: &mut [u8]) {
        let mut kept: Vec<Corner> = Vec::with_capacity(4);
        for (i, a) in corners.iter().enumerate() {
            let b = &corners[(i + 1) % 3];
            let (wa, wb) = (a.pos[3], b.pos[3]);
            if wa >= NEAR {
                kept.push(*a);
            }
            if (wa >= NEAR) != (wb >= NEAR) {
                kept.push(mix(a, b, (NEAR - wa) / (wb - wa)));
            }
        }
        for i in 2..kept.len() {
            self.triangle([&kept[0], &kept[i - 1], &kept[i]], vram);
        }
    }

    fn point(&mut self, c: &Corner, size: f32, sprite: bool, vram: &mut [u8]) {
        if c.pos[3] < NEAR || size.is_nan() || size <= 0.0 {
            return;
        }
        let [sx, sy] = self.surface.samples.map(|s| s as f32);
        let corner = |x: f32, y: f32| {
            let mut c = *c;
            c.pos[0] += (x - 0.5) * size * sx * c.pos[3];
            c.pos[1] += (y - 0.5) * size * sy * c.pos[3];
            if sprite {
                c.v[21..25].copy_from_slice(&[x, y, 1.0, 1.0]);
            }
            c
        };
        let c = [corner(0.0, 0.0), corner(1.0, 0.0), corner(0.0, 1.0), corner(1.0, 1.0)];
        self.triangle([&c[0], &c[1], &c[2]], vram);
        self.triangle([&c[2], &c[1], &c[3]], vram);
    }

    fn line(&mut self, [a, b]: [Corner; 2], width: f32, vram: &mut [u8]) {
        let (wa, wb) = (a.pos[3], b.pos[3]);
        if wa < NEAR && wb < NEAR || width == 0.0 {
            return;
        }
        let cut = |a: &Corner, b: &Corner| if a.pos[3] < NEAR { mix(a, b, (NEAR - a.pos[3]) / (b.pos[3] - a.pos[3])) } else { *a };
        let (a, b) = (cut(&a, &b), cut(&b, &a));
        let screen = |c: &Corner| [c.pos[0] / c.pos[3], c.pos[1] / c.pos[3]];
        let (pa, pb) = (screen(&a), screen(&b));
        // Pixels are square, samples may not be.
        let [sx, sy] = self.surface.samples.map(|s| s as f32);
        let (dx, dy) = ((pb[0] - pa[0]) / sx, (pb[1] - pa[1]) / sy);
        if dx == 0.0 && dy == 0.0 {
            return;
        }
        // Thin lines have one pixel on each step along the major axis.
        let side = if width > 1.0 {
            let half = width / 2.0 / (dx * dx + dy * dy).sqrt();
            [-dy * half * sx, dx * half * sy]
        } else if dx.abs() >= dy.abs() {
            [0.0, width * sy / 2.0]
        } else {
            [width * sx / 2.0, 0.0]
        };
        let moved = |c: &Corner, s: f32| {
            let mut c = *c;
            c.pos[0] += side[0] * s * c.pos[3];
            c.pos[1] += side[1] * s * c.pos[3];
            c
        };
        let c = [moved(&a, -1.0), moved(&b, -1.0), moved(&a, 1.0), moved(&b, 1.0)];
        self.triangle([&c[0], &c[1], &c[2]], vram);
        self.triangle([&c[2], &c[1], &c[3]], vram);
    }

    fn triangle(&mut self, corners: [&Corner; 3], vram: &mut [u8]) {
        const ONE: i64 = 256;
        let p = corners.map(|c| {
            let at = |v: f32| ((v / c.pos[3]) as f64 * ONE as f64).round().clamp(-1e12, 1e12) as i64;
            [at(c.pos[0]).clamp(-1 << 29, 1 << 29), at(c.pos[1]).clamp(-1 << 29, 1 << 29)]
        });
        let area = (p[1][0] - p[0][0]) * (p[2][1] - p[0][1]) - (p[2][0] - p[0][0]) * (p[1][1] - p[0][1]);
        if area == 0 {
            return;
        }
        let sign = area.signum();
        let [left, top, right, bottom] = self.surface.clip;
        let low = |i: usize, clip: u32| p.iter().map(|p| p[i].div_euclid(ONE)).min().unwrap().max(clip as i64) as u32;
        let high = |i: usize, clip: u32| p.iter().map(|p| p[i].div_euclid(ONE) + 1).max().unwrap().clamp(0, clip as i64) as u32;
        let (x0, y0, x1, y1) = (low(0, left), low(1, top), high(0, right), high(1, bottom));

        let edge = |i: usize, x: i64, y: i64| {
            let (a, b) = (p[(i + 1) % 3], p[(i + 2) % 3]);
            ((b[0] - a[0]) * (y - a[1]) - (b[1] - a[1]) * (x - a[0])) * sign
        };
        // Pixels exactly on an edge belong to the triangle to its right or
        // below it.
        let bias: [i64; 3] = std::array::from_fn(|i| {
            let (a, b) = (p[(i + 1) % 3], p[(i + 2) % 3]);
            let (dx, dy) = ((b[0] - a[0]) * sign, (b[1] - a[1]) * sign);
            if dy < 0 || dy == 0 && dx > 0 { 0 } else { -1 }
        });
        let one_over_w = corners.map(|c| 1.0 / c.pos[3] as f64);
        let z = corners.map(|c| c.pos[2] as f64 / c.pos[3] as f64);
        let slope = {
            let at = |v: &[f64; 3], x: i64, y: i64| (0..3).map(|i| edge(i, x, y) as f64 * v[i]).sum::<f64>() / area.abs() as f64;
            let v = if self.rop.w_buffer { &one_over_w } else { &z };
            let here = at(v, p[0][0], p[0][1]);
            let (dx, dy) = (at(v, p[0][0] + ONE, p[0][1]) - here, at(v, p[0][0], p[0][1] + ONE) - here);
            dx.abs().max(dy.abs())
        };

        let mut y = y0 & !1;
        while y < y1 {
            let mut x = x0 & !1;
            while x < x1 {
                let mut inside = [false; 4];
                let mut fragments = [Fragment::default(); 4];
                let mut depth = [0.0f32; 4];
                for i in 0..4u32 {
                    let (px, py) = (x + (i & 1), y + (i >> 1));
                    let (cx, cy) = (px as i64 * ONE + ONE / 2, py as i64 * ONE + ONE / 2);
                    let e: [i64; 3] = std::array::from_fn(|n| edge(n, cx, cy));
                    inside[i as usize] =
                        (x0..x1).contains(&px) && (y0..y1).contains(&py) && (0..3).all(|n| e[n] + bias[n] >= 0);
                    let b = e.map(|e| e as f64 / area.abs() as f64);
                    let over_w: f64 = (0..3).map(|n| b[n] * one_over_w[n]).sum();
                    let part: [f64; 3] = std::array::from_fn(|n| if self.perspective { b[n] * one_over_w[n] / over_w } else { b[n] });
                    let v: [f32; VARYINGS] =
                        std::array::from_fn(|k| (0..3).map(|n| part[n] * corners[n].v[k] as f64).sum::<f64>() as f32);
                    let four = |at: usize| [v[at], v[at + 1], v[at + 2], v[at + 3]];
                    fragments[i as usize] = Fragment { v0: four(0), v1: four(4), fog: v[8], t: std::array::from_fn(|t| four(9 + 4 * t)) };
                    let (scale, bias) = (self.values.offset_scale as f64, self.values.offset_bias as f64);
                    depth[i as usize] = if self.rop.w_buffer {
                        let w = 1.0 / over_w;
                        (w + bias + scale * slope * w * w) as f32
                    } else {
                        ((0..3).map(|n| b[n] * z[n]).sum::<f64>() + bias + scale * slope) as f32
                    };
                }
                if inside.contains(&true) {
                    self.quad(x, y, inside, &fragments, &depth, vram);
                }
                x += 2;
            }
            y += 2;
        }
    }

    fn quad(&mut self, x: u32, y: u32, inside: [bool; 4], f: &[Fragment; 4], depth: &[f32; 4], vram: &mut [u8]) {
        let mut depth = *depth;
        let colors = self.shader.run(f, &mut depth);
        for i in 0..4 {
            if let (true, Some(color)) = (inside[i], colors[i]) {
                self.pixel(x + (i as u32 & 1), y + (i as u32 >> 1), depth[i], color, vram);
            }
        }
    }

    fn pixel(&mut self, x: u32, y: u32, z: f32, mut color: V4, vram: &mut [u8]) {
        let (r, v, s) = (&self.rop, &self.values, &self.surface);
        if r.window_clip != WindowClip::Open {
            let hit = v.windows.iter().any(|w| x >= w[0] && y >= w[1] && x < w[2] && y < w[3]);
            if hit != (r.window_clip == WindowClip::Inside) {
                return;
            }
        }
        let (sample, block) = sample_of(r.samples, x, y);
        if r.stipple && self.solid && !stippled(&v.stipple, [x / r.samples[0] as u32, y / r.samples[1] as u32])
            || r.sample_mask && v.sample_mask >> (4 * block + sample) & 1 == 0
            || r.alpha_coverage
                && (color[3].clamp(0.0, 1.0) * 4.0 * r.samples.map(f32::from).iter().product::<f32>()).round() as u32 <= coverage_rank(r.samples, sample, block)
        {
            return;
        }
        if r.alpha_opaque {
            color[3] = 1.0;
        }
        if !r.depth_clamp && (z < v.clip_min || z > v.clip_max) {
            return;
        }
        let z = z.min(v.clip_max).max(v.clip_min);
        if r.reads_zeta()
            && let Some(plane) = &s.zeta
        {
            let bytes = s.zeta_format.bytes();
            let Some(at) = s.at(plane, bytes, x, y) else { return };
            let old = load(vram, at, bytes);
            let (old_z, old_s) = if s.zeta_format == Zeta::Z16 { (old, 0) } else { (old >> 8, old & 255) };
            let new_z = encode_depth(z, s.zeta_format, r.depth_float);
            let passes = r.depth_func.is_none_or(|f| compare(f, new_z as f32, old_z as f32));
            let mut out = (old_z, old_s);
            let mut goes_on = passes;
            if let Some(st) = &r.stencil {
                let lets = compare(st.func, (v.reference & v.stencil_mask) as f32, (old_s & v.stencil_mask) as f32);
                goes_on &= lets;
                let op = if !lets { st.fail } else if !passes { st.zfail } else { st.zpass };
                out.1 = old_s & !v.stencil_write | apply_stencil(op, old_s, v.reference) & v.stencil_write;
            }
            if goes_on && r.depth_write {
                out.0 = new_z;
            }
            if r.writes_zeta() {
                store(vram, at, bytes, if s.zeta_format == Zeta::Z16 { out.0 } else { out.0 << 8 | out.1 });
            }
            if !goes_on {
                return;
            }
        }
        self.passed += r.count as u32;
        if r.color_mask != 0
            && let Some(plane) = &s.color
        {
            let format = s.color_format;
            let Some(at) = s.at(plane, format.bytes(), x, y) else { return };
            let old = load(vram, at, format.bytes());
            let (padding, filling) = format.padding();
            let pack = |c, factor| if r.dither { format.pack_dithered(c, factor, [x, y]) } else { format.pack(c) };
            let new = match (r.blend, r.logic) {
                (Some(b), _) => {
                    let (c, factor) = blend(b, color, format.unpack(old), v.blend_color);
                    pack(c, Some(factor))
                }
                (_, Some(op)) => logic(op, pack(color, None), old) & !padding | filling,
                _ => pack(color, None),
            };
            let mask = format.write_mask(r.color_mask) | padding;
            store(vram, at, format.bytes(), old & !mask | new & mask);
        }
    }
}

pub(crate) fn clear(s: &Surface, c: &Clear, vram: &mut [u8]) {
    let planes = [(s.color, s.color_format.bytes(), c.color, c.color_mask), (s.zeta, s.zeta_format.bytes(), c.zeta, c.zeta_mask)];
    for (plane, bytes, value, mask) in planes {
        let Some(plane) = plane.filter(|_| mask != 0) else { continue };
        for y in c.rect[1]..c.rect[3] {
            for x in c.rect[0]..c.rect[2] {
                if let Some(at) = s.at(&plane, bytes, x, y) {
                    let old = load(vram, at, bytes);
                    store(vram, at, bytes, old & !mask | value & mask);
                }
            }
        }
    }
}
