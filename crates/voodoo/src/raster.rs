//! The pixel pipeline: triangle coverage, iterators, colour combine, tests,
//! fog, blending and dithering, on the CPU. This is the reference for how the
//! chip draws.
//!
//! Ported from MAME's `voodoo_render.cpp`, by Aaron Giles (BSD-3-Clause), and
//! rearranged to run each stage over [`N`] pixels at a time.

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering::Relaxed};

use crate::regs::{bit, bits};
use crate::texture::{Coords, Texture, TextureRam};

/// Pixels a stage handles at once.
pub const N: usize = 16;
pub type Lane = [i32; N];

pub const FB_SIZE: usize = 4 << 20;
const FB_MASK: usize = FB_SIZE / 2 - 1;
/// The chip has 10-bit pixel coordinates.
const COORDS: i32 = 1024;

const DITHER_4X4: [[i32; 4]; 4] = [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];
const DITHER_2X2: [[i32; 4]; 4] = [[8, 10, 8, 10], [11, 9, 11, 9], [8, 10, 8, 10], [11, 9, 11, 9]];

/// Frame buffer memory as 16-bit pixels. Several threads draw into it, each
/// into its own rows.
pub struct FrameBuffer(Box<[AtomicU16]>);

impl Default for FrameBuffer {
    fn default() -> Self {
        FrameBuffer((0..FB_SIZE / 2).map(|_| AtomicU16::new(0)).collect())
    }
}

impl FrameBuffer {
    #[inline(always)]
    pub fn get(&self, i: usize) -> u16 {
        self.0[i & FB_MASK].load(Relaxed)
    }

    #[inline(always)]
    pub fn set(&self, i: usize, v: u16) {
        self.0[i & FB_MASK].store(v, Relaxed);
    }

    pub fn get32(&self, word: usize) -> u32 {
        self.get(word * 2) as u32 | (self.get(word * 2 + 1) as u32) << 16
    }

    pub fn set32(&self, word: usize, v: u32) {
        self.set(word * 2, v as u16);
        self.set(word * 2 + 1, (v >> 16) as u16);
    }

    pub fn row(&self, start: usize, len: usize) -> impl Iterator<Item = u16> + '_ {
        (start..start + len).map(|i| self.get(i))
    }
}

#[derive(Clone, Copy)]
pub struct Pixels {
    pub r: Lane,
    pub g: Lane,
    pub b: Lane,
    pub a: Lane,
}

impl Pixels {
    pub const ZERO: Pixels = Pixels { r: [0; N], g: [0; N], b: [0; N], a: [0; N] };

    #[inline(always)]
    pub fn splat(argb: u32) -> Pixels {
        let c = |lo| [bits(argb, lo, 8) as i32; N];
        Pixels { r: c(16), g: c(8), b: c(0), a: c(24) }
    }

    #[inline(always)]
    pub fn from_argb(v: &[u32; N]) -> Pixels {
        let c = |lo: u32| lane(|i| (v[i] >> lo & 0xff) as i32);
        Pixels { r: c(16), g: c(8), b: c(0), a: c(24) }
    }

    #[inline(always)]
    fn rgb(self, f: impl Fn(&Lane, usize) -> Lane) -> Pixels {
        Pixels { r: f(&self.r, 0), g: f(&self.g, 1), b: f(&self.b, 2), a: self.a }
    }

    #[inline(always)]
    fn channel(&self, c: usize) -> &Lane {
        match c {
            0 => &self.r,
            1 => &self.g,
            2 => &self.b,
            _ => &self.a,
        }
    }
}

#[inline(always)]
pub fn lane(f: impl Fn(usize) -> i32) -> Lane {
    let mut l = [0; N];
    for (i, v) in l.iter_mut().enumerate() {
        *v = f(i);
    }
    l
}

/// Which pixels are still being drawn: all ones or zero for each.
#[derive(Clone, Copy)]
struct Live(Lane);

impl Live {
    #[inline(always)]
    fn first(n: usize) -> Live {
        Live(lane(|i| -((i < n) as i32)))
    }

    #[inline(always)]
    fn count(&self) -> u32 {
        self.0.iter().map(|v| (v & 1) as u32).sum()
    }

    /// Drops the pixels for which `pass` is zero, and returns how many.
    #[inline(always)]
    fn keep(&mut self, pass: Lane) -> u32 {
        let before = self.count();
        for (l, p) in self.0.iter_mut().zip(pass) {
            *l &= p;
        }
        before - self.count()
    }

    #[inline(always)]
    fn none(&self) -> bool {
        self.0.iter().fold(0, |a, v| a | v) == 0
    }
}

/// The counters the guest reads through the statistics registers.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Counters {
    pub pixels_in: u32,
    pub chroma_fail: u32,
    pub z_fail: u32,
    pub alpha_fail: u32,
    pub pixels_out: u32,
}

impl Counters {
    pub fn add(&mut self, o: &Counters) {
        self.pixels_in = self.pixels_in.wrapping_add(o.pixels_in);
        self.chroma_fail = self.chroma_fail.wrapping_add(o.chroma_fail);
        self.z_fail = self.z_fail.wrapping_add(o.z_fail);
        self.alpha_fail = self.alpha_fail.wrapping_add(o.alpha_fail);
        self.pixels_out = self.pixels_out.wrapping_add(o.pixels_out);
    }
}

/// Everything but the vertices that decides how pixels come out, as the
/// registers were when the triangle was drawn.
#[derive(Clone)]
pub struct State {
    pub color_path: u32,
    pub fog_mode: u32,
    pub alpha_mode: u32,
    pub fbz_mode: u32,
    /// Left, right, low y and high y; right and high are outside.
    pub clip: [i32; 4],
    pub color0: u32,
    pub color1: u32,
    pub chroma_key: u32,
    pub chroma_range: u32,
    pub fog_color: u32,
    pub za_color: u32,
    pub stipple: u32,
    pub fog_blend: [u8; 64],
    pub fog_delta: [u8; 64],
    pub tex: [Option<Arc<Texture>>; 2],
    pub y_origin: i32,
    pub row_pixels: i32,
    /// First pixel of the buffer drawn to.
    pub dest: i32,
    pub depth: Option<i32>,
}

/// A value over the triangle: at vertex A, and its change per pixel and row.
#[derive(Clone, Copy, Default)]
pub struct Gradient<T> {
    pub start: T,
    pub dx: T,
    pub dy: T,
}

impl Gradient<i32> {
    #[inline(always)]
    fn at(&self, dx: i32, dy: i32) -> i32 {
        self.start.wrapping_add(dy.wrapping_mul(self.dy)).wrapping_add(dx.wrapping_mul(self.dx))
    }
}

impl Gradient<i64> {
    #[inline(always)]
    pub fn at(&self, dx: i32, dy: i32) -> i64 {
        self.start.wrapping_add((dy as i64).wrapping_mul(self.dy)).wrapping_add((dx as i64).wrapping_mul(self.dx))
    }
}

pub struct Triangle {
    pub state: Arc<State>,
    /// Vertices A, B and C with 4 fraction bits.
    pub v: [(i32, i32); 3],
    /// R, G, B, A with 12 fraction bits.
    pub argb: [Gradient<i32>; 4],
    pub z: Gradient<i32>,
    /// 1/W with 32 fraction bits.
    pub w: Gradient<i64>,
    pub tex: [Coords; 2],
}

/// Fills the clip rectangle with `color1` and `za_color`.
pub struct Fill {
    pub state: Arc<State>,
}

#[expect(clippy::large_enum_variant, reason = "nearly every job is a triangle")]
pub enum Job {
    Triangle(Triangle),
    Fill(Fill),
}

impl Job {
    /// The rows of the buffer it may touch.
    pub fn rows(&self) -> Range<i32> {
        match self {
            Job::Triangle(t) => t.rows(),
            Job::Fill(f) => {
                let [_, _, lo, hi] = f.state.clip;
                f.state.to_screen(lo..hi)
            }
        }
    }

    /// Roughly how many pixels it draws, to decide how to share the work.
    pub fn area(&self) -> u32 {
        match self {
            Job::Triangle(t) => {
                let [a, b, c] = t.v;
                let area = (b.0 - a.0) as i64 * (c.1 - a.1) as i64 - (c.0 - a.0) as i64 * (b.1 - a.1) as i64;
                (area.unsigned_abs() / 512).min(1 << 20) as u32 + 16
            }
            Job::Fill(f) => {
                let [l, r, lo, hi] = f.state.clip;
                ((r - l).max(0) * (hi - lo).max(0)) as u32 / 8
            }
        }
    }
}

/// The memory a drawing thread works with.
#[derive(Clone, Copy)]
pub struct Raster<'a> {
    pub fb: &'a FrameBuffer,
    pub tex: [&'a TextureRam; 2],
}

impl Raster<'_> {
    /// Draws the part of `job` that lies in the buffer rows `rows`.
    pub fn draw(&self, job: &Job, rows: Range<i32>, count: &mut Counters) {
        match job {
            Job::Triangle(t) => self.triangle(t, rows, count),
            Job::Fill(f) => self.fill(f, rows, count),
        }
    }

    fn fill(&self, f: &Fill, rows: Range<i32>, count: &mut Counters) {
        let st = &*f.state;
        let own = f.state.to_screen(st.clip[2]..st.clip[3]);
        let (left, right) = (st.clip[0], st.clip[1]);
        for y in own.start.max(rows.start)..own.end.min(rows.end) {
            let row = y * st.row_pixels;
            if bit(st.fbz_mode, 9) {
                let c = Pixels::splat(st.color1);
                let row16 = Dither::new(st, y).pack(&c, left);
                for x in left..right {
                    self.fb.set((st.dest + row + x) as usize, row16[(x - left) as usize & 3] as u16);
                }
                count.pixels_out = count.pixels_out.wrapping_add((right - left).max(0) as u32);
            }
            if let Some(depth) = st.depth.filter(|_| bit(st.fbz_mode, 10)) {
                for x in left..right {
                    self.fb.set((depth + row + x) as usize, st.za_color as u16);
                }
            }
        }
    }

    fn triangle(&self, t: &Triangle, rows: Range<i32>, count: &mut Counters) {
        let own = t.rows();
        let rows = own.start.max(rows.start)..own.end.min(rows.end);
        if rows.is_empty() {
            return;
        }
        let st = &*t.state;
        let [mut lo, mut mid, mut hi] = t.v;
        if mid.1 < lo.1 {
            std::mem::swap(&mut lo, &mut mid);
        }
        if hi.1 < lo.1 {
            std::mem::swap(&mut lo, &mut hi);
        }
        if hi.1 < mid.1 {
            std::mem::swap(&mut mid, &mut hi);
        }
        let span = Span::new(self, t);
        for y in st.to_screen(rows) {
            let centre = 16 * y + 8;
            let long = cross(lo, hi, centre);
            let short = if centre < mid.1 { cross(lo, mid, centre) } else { cross(mid, hi, centre) };
            let (mut from, mut to) = (long.min(short).max(0), long.max(short).min(COORDS));
            if from >= to {
                continue;
            }
            count.pixels_in = count.pixels_in.wrapping_add((to - from) as u32);
            if bit(st.fbz_mode, 0) {
                (from, to) = (from.max(st.clip[0]), to.min(st.clip[1]));
            }
            span.row(from, to, y, count);
        }
    }
}

/// The first pixel whose centre is at or right of the edge from `a` to `b`
/// where it crosses the height `y`.
fn cross(a: (i32, i32), b: (i32, i32), y: i32) -> i32 {
    let dy = (b.1 - a.1) as i64;
    if dy == 0 {
        return (a.0 + 7) >> 4;
    }
    let n = (a.0 as i64 - 8) * dy + (y - a.1) as i64 * (b.0 - a.0) as i64;
    -((-n).div_euclid(16 * dy)) as i32
}

impl State {
    /// Turns rows of the picture into rows of the buffer and back.
    fn to_screen(&self, r: Range<i32>) -> Range<i32> {
        if bit(self.fbz_mode, 17) { self.y_origin - r.end + 1..self.y_origin - r.start + 1 } else { r }
    }

    /// Whether the colour combine unit reads the texture units' output.
    pub fn textured(color_path: u32) -> bool {
        bit(color_path, 27)
            && (bits(color_path, 0, 2) == 1
                || bits(color_path, 2, 2) == 1
                || bit(color_path, 7)
                || matches!(bits(color_path, 10, 3), 4 | 5)
                || bits(color_path, 19, 3) == 4)
    }
}

impl Triangle {
    fn rows(&self) -> Range<i32> {
        let ys = self.v.map(|v| v.1);
        let row = |y: i32| (y + 7) >> 4;
        let (mut top, mut bottom) = (row(*ys.iter().min().unwrap()).max(0), row(*ys.iter().max().unwrap()).min(COORDS));
        if bit(self.state.fbz_mode, 0) {
            (top, bottom) = (top.max(self.state.clip[2]), bottom.min(self.state.clip[3]));
        }
        self.state.to_screen(top..bottom.max(top))
    }
}

struct Dither {
    matrix: Option<[i32; 4]>,
    m4x4: [i32; 4],
}

impl Dither {
    #[inline(always)]
    fn new(st: &State, y: i32) -> Dither {
        let row = (y & 3) as usize;
        let matrix = if bit(st.fbz_mode, 11) { &DITHER_2X2 } else { &DITHER_4X4 };
        Dither { matrix: bit(st.fbz_mode, 8).then_some(matrix[row]), m4x4: DITHER_4X4[row] }
    }

    /// RGB565 values of the pixels from `x`.
    #[inline(always)]
    fn pack(&self, c: &Pixels, x: i32) -> Lane {
        match self.matrix {
            None => lane(|i| (c.r[i] >> 3) << 11 | (c.g[i] >> 2) << 5 | c.b[i] >> 3),
            Some(m) => {
                let d = lane(|i| m[(x as usize + i) & 3]);
                let rb = |v: i32, d: i32| ((v << 1) - (v >> 4) + (v >> 7) + d) >> 4;
                lane(|i| {
                    let g = ((c.g[i] << 2) - (c.g[i] >> 4) + (c.g[i] >> 6) + d[i]) >> 4;
                    rb(c.r[i], d[i]) << 11 | g << 5 | rb(c.b[i], d[i])
                })
            }
        }
    }
}

/// RGB565 for one colour at one place, as the chip's writes make it.
pub fn dither_pixel(st: &State, x: i32, y: i32, argb: u32) -> u16 {
    Dither::new(st, y).pack(&Pixels::splat(argb), x)[0] as u16
}

/// The depth format with a 4-bit exponent, from W with 48 fraction bits.
#[inline(always)]
fn w_float(w: i64) -> i32 {
    let exp = w.leading_zeros() as i32 - 16;
    if exp < 0 {
        0
    } else if exp >= 16 {
        0xffff
    } else {
        (exp << 12 | (w >> (35 - exp)) as i32 ^ 0x1fff) + 1
    }
}

/// [`w_float`] for an iterated Z with 12 fraction bits.
#[inline(always)]
fn z_float(z: i32) -> i32 {
    if z as u32 & 0xf000_0000 != 0 {
        0
    } else if z & 0x0fff_f000 == 0 {
        0xffff
    } else {
        let exp = z.leading_zeros() as i32 - 4;
        (exp << 12 | (z >> (15 - exp)) ^ 0x1fff) + 1
    }
}

/// An iterated value as the pipeline sees it: clamped to `max`, or wrapped
/// with the overshoots by one put right.
#[inline(always)]
fn settle(v: i32, max: i32, clamp: bool) -> i32 {
    if clamp {
        return v.clamp(0, max);
    }
    let wide = v & (max << 4 | 0xf);
    if wide == max << 4 | 0xf {
        0
    } else if wide == max + 1 {
        max
    } else {
        v & max
    }
}

/// What the combine units do to one channel.
#[derive(Clone, Copy)]
pub struct Unit {
    pub zero_other: bool,
    pub sub_local: bool,
    pub reverse: bool,
    pub invert: bool,
}

impl Unit {
    /// `flip` is xored into the blend factor.
    #[inline(always)]
    pub fn run(self, other: &Lane, local: &Lane, factor: &Lane, add: &Lane, flip: &Lane) -> Lane {
        let keep = if self.zero_other { 0 } else { -1 };
        let sub = if self.sub_local { -1 } else { 0 };
        let rev = if self.reverse { 0 } else { 0xff };
        let inv = if self.invert { 0xff } else { 0 };
        lane(|i| {
            let f = (factor[i] ^ rev ^ flip[i]) + 1;
            let v = (other[i] & keep) - (local[i] & sub);
            (((v * f) >> 8) + add[i]).clamp(0, 255) ^ inv
        })
    }
}

/// Compares lanes with a 3-bit function code: less, equal, greater.
#[inline(always)]
fn compare(func: u32, a: &Lane, b: &Lane) -> Lane {
    let f = |n| -(bits(func, n, 1) as i32);
    let (lt, eq, gt) = (f(0), f(1), f(2));
    lane(|i| lt & -((a[i] < b[i]) as i32) | eq & -((a[i] == b[i]) as i32) | gt & -((a[i] > b[i]) as i32))
}

/// Up to [`N`] neighbouring pixels in one row on their way through the tests
/// and the blender.
struct Chunk<'a> {
    st: &'a State,
    fb: &'a FrameBuffer,
    dither: &'a Dither,
    x: i32,
    y: i32,
    live: Live,
}

impl Chunk<'_> {
    #[inline(always)]
    fn index(&self, base: i32, i: usize) -> usize {
        (base + self.y * self.st.row_pixels + self.x + i as i32) as usize
    }

    #[inline(always)]
    fn load(&self, base: i32) -> Lane {
        lane(|i| self.fb.get(self.index(base, i)) as i32)
    }

    /// `nth` is how many pixels of the row came before this chunk.
    #[inline(always)]
    fn stipple(&mut self, nth: i32) {
        if !bit(self.st.fbz_mode, 2) {
            return;
        }
        let s = self.st.stipple as i32;
        let (x, y) = (self.x, self.y);
        self.live.keep(if bit(self.st.fbz_mode, 12) {
            lane(|i| -(s >> ((y & 3) << 3 | !(x + i as i32) & 7) & 1))
        } else {
            lane(|i| -(s >> ((nth + i as i32) & 31) & 1))
        });
    }

    #[inline(always)]
    fn depth_test(&mut self, z: &Lane, count: &mut Counters) {
        let mode = self.st.fbz_mode;
        let Some(depth) = self.st.depth.filter(|_| bit(mode, 4)) else { return };
        let old = self.load(depth);
        let fixed = [(self.st.za_color & 0xffff) as i32; N];
        let src = if bit(mode, 20) { &fixed } else { z };
        count.z_fail = count.z_fail.wrapping_add(self.live.keep(compare(bits(mode, 5, 3), src, &old)));
    }

    #[inline(always)]
    fn chroma_test(&mut self, c: &Pixels, count: &mut Counters) {
        if !bit(self.st.fbz_mode, 1) {
            return;
        }
        let (key, range) = (self.st.chroma_key, self.st.chroma_range);
        let pass = if !bit(range, 28) {
            let k = Pixels::splat(key);
            lane(|i| -((c.r[i] != k.r[i] || c.g[i] != k.g[i] || c.b[i] != k.b[i]) as i32))
        } else {
            let hit = |c: &Lane, lo: u32, excl: u32| {
                let (min, max) = (bits(key, lo, 8) as i32, bits(range, lo, 8) as i32);
                let excl = bit(range, excl);
                lane(|i| -(((c[i] >= min && c[i] <= max) != excl) as i32))
            };
            let (r, g, b) = (hit(&c.r, 16, 26), hit(&c.g, 8, 25), hit(&c.b, 0, 24));
            if bit(range, 27) { lane(|i| !(r[i] | g[i] | b[i])) } else { lane(|i| !(r[i] & g[i] & b[i])) }
        };
        count.chroma_fail = count.chroma_fail.wrapping_add(self.live.keep(pass));
    }

    #[inline(always)]
    fn alpha_mask(&mut self, a: &Lane, count: &mut Counters) {
        if bit(self.st.fbz_mode, 13) {
            count.alpha_fail = count.alpha_fail.wrapping_add(self.live.keep(lane(|i| -(a[i] & 1))));
        }
    }

    #[inline(always)]
    fn alpha_test(&mut self, a: &Lane, count: &mut Counters) {
        let mode = self.st.alpha_mode;
        if bit(mode, 0) {
            let reference = [bits(mode, 24, 8) as i32; N];
            count.alpha_fail = count.alpha_fail.wrapping_add(self.live.keep(compare(bits(mode, 1, 3), a, &reference)));
        }
    }

    /// `w` is the depth fog looks up, `other` the 8-bit value the mode picks
    /// instead: iterated alpha, Z or W.
    #[inline(always)]
    fn fog(&self, c: &Pixels, w: &Lane, other: &Lane) -> Pixels {
        let st = self.st;
        let mode = st.fog_mode;
        if !bit(mode, 0) {
            return *c;
        }
        let fog = Pixels::splat(st.fog_color);
        let mult = bit(mode, 2);
        if bit(mode, 5) {
            return c.rgb(|v, n| lane(|i| if mult { fog.channel(n)[i] } else { (fog.channel(n)[i] + v[i]).min(255) }));
        }
        let blend = if bits(mode, 3, 2) == 0 { self.fog_table(w) } else { *other };
        let base = if bit(mode, 1) { 0 } else { -1 };
        c.rgb(|v, n| {
            let f = fog.channel(n);
            if mult {
                lane(|i| (((f[i] & base) * (blend[i] + 1)) >> 8).clamp(0, 255))
            } else {
                lane(|i| (((((f[i] & base) - v[i]) * (blend[i] + 1)) >> 8) + v[i]).clamp(0, 255))
            }
        })
    }

    #[inline(always)]
    fn fog_table(&self, w: &Lane) -> Lane {
        let st = self.st;
        let bias = if bit(st.fbz_mode, 16) { st.za_color as i16 as i32 } else { 0 };
        lane(|i| {
            let d = (w[i] + bias).clamp(0, 0xffff);
            let e = (d >> 10) as usize;
            let delta = st.fog_delta[e] as i32;
            let mut step = (delta & 0xfc) * (d >> 2 & 0xff);
            if bit(st.fog_mode, 7) && delta & 2 != 0 {
                step = -step;
            }
            step >>= 6;
            if bit(st.fog_mode, 6) {
                step += self.dither.m4x4[(self.x as usize + i) & 3];
            }
            st.fog_blend[e] as i32 + (step >> 4)
        })
    }

    /// `prefog` is the colour before fog, for the destination factor that
    /// asks for it.
    #[inline(always)]
    fn blend(&self, c: &Pixels, prefog: &Pixels) -> Pixels {
        let (st, mode) = (self.st, self.st.alpha_mode);
        if !bit(mode, 4) {
            return *c;
        }
        let old = self.load(st.dest);
        let mut dst = Pixels {
            r: lane(|i| old[i] >> 8 & 0xf8 | old[i] >> 13),
            g: lane(|i| old[i] >> 3 & 0xfc | old[i] >> 9 & 3),
            b: lane(|i| old[i] << 3 & 0xf8 | old[i] >> 2 & 7),
            a: [0xff; N],
        };
        if let Some(depth) = st.depth.filter(|_| bit(st.fbz_mode, 18)) {
            dst.a = self.load(depth).map(|v| v & 0xff);
        }
        if let Some(m) = self.dither.matrix.filter(|_| bit(st.fbz_mode, 19)) {
            let d = lane(|i| (15 - m[(self.x as usize + i) & 3]) >> 1);
            dst = dst.rgb(|v, n| lane(|i| (v[i] + if n == 1 { d[i] >> 1 } else { d[i] }).min(255)));
        }
        let src_factor = factor(bits(mode, 8, 4), &c.a, &dst.a, &dst, |i, _| (c.a[i].min(255 - dst.a[i])) + 1);
        let dst_factor = factor(bits(mode, 12, 4), &c.a, &dst.a, c, |i, n| prefog.channel(n)[i] + 1);
        let mut out = c.rgb(|v, n| {
            let (s, d, old) = (src_factor.channel(n), dst_factor.channel(n), dst.channel(n));
            lane(|i| ((v[i] * s[i] + old[i] * d[i]) >> 8).clamp(0, 255))
        });
        let (sa, da) = (-((bits(mode, 16, 4) == 4) as i32), -((bits(mode, 20, 4) == 4) as i32));
        out.a = lane(|i| ((c.a[i] & sa) + (dst.a[i] & da)).min(255));
        out
    }

    #[inline(always)]
    fn write(&self, c: &Pixels, z: &Lane, count: &mut Counters) {
        let (st, mode) = (self.st, self.st.fbz_mode);
        let put = |base: i32, v: &Lane| {
            for (i, &v) in v.iter().enumerate() {
                if self.live.0[i] != 0 {
                    self.fb.set(self.index(base, i), v as u16);
                }
            }
        };
        if bit(mode, 9) {
            put(st.dest, &self.dither.pack(c, self.x));
        }
        if let Some(depth) = st.depth.filter(|_| bit(mode, 10)) {
            put(depth, if bit(mode, 18) { &c.a } else { z });
        }
        count.pixels_out = count.pixels_out.wrapping_add(self.live.count());
    }
}

/// Blend factors 0 to 256. `other` is the opposite colour, `special` what
/// factor 15 means on this side.
#[inline(always)]
fn factor(kind: u32, sa: &Lane, da: &Lane, other: &Pixels, special: impl Fn(usize, usize) -> i32) -> Pixels {
    let all = |l: Lane| Pixels { r: l, g: l, b: l, a: l };
    match kind {
        1 => all(lane(|i| sa[i] + 1)),
        2 => other.rgb(|v, _| lane(|i| v[i] + 1)),
        3 => all(lane(|i| da[i] + 1)),
        4 => all([256; N]),
        5 => all(lane(|i| 256 - sa[i])),
        6 => other.rgb(|v, _| lane(|i| 256 - v[i])),
        7 => all(lane(|i| 256 - da[i])),
        15 => other.rgb(|_, n| lane(|i| special(i, n))),
        _ => Pixels::ZERO,
    }
}

/// A triangle with what does not change from row to row worked out.
struct Span<'a> {
    raster: &'a Raster<'a>,
    t: &'a Triangle,
    textures: [Option<(&'a Texture, i32)>; 2],
}

impl<'a> Span<'a> {
    fn new(raster: &'a Raster<'a>, t: &'a Triangle) -> Span<'a> {
        let used = State::textured(t.state.color_path);
        let tex = |n: usize| t.state.tex[n].as_deref().filter(|_| used).map(|x| (x, t.tex[n].lod_base()));
        let mut textures = [tex(0), tex(1)];
        if textures[0].is_some_and(|(x, _)| !x.uses_other()) {
            textures[1] = None;
        }
        Span { raster, t, textures }
    }

    fn texel(&self, x: i32, dx: i32, dy: i32, dither: &Dither) -> Pixels {
        let mut out = Pixels::ZERO;
        for n in [1, 0] {
            if let Some((tex, lod)) = self.textures[n] {
                out = tex.texel(self.raster.tex[n], &self.t.tex[n], lod, (dx, dy), (x, &dither.m4x4), &out);
            }
        }
        out
    }

    fn row(&self, from: i32, to: i32, y: i32, count: &mut Counters) {
        let t = self.t;
        let st = &*t.state;
        let (fbz, path) = (st.fbz_mode, st.color_path);
        let clamp = bit(path, 28);
        let scry = if bit(fbz, 17) { st.y_origin - y } else { y };
        let dither = Dither::new(st, scry);
        let dy = y - (t.v[0].1 >> 4);
        let mut x = from;
        while x < to {
            let n = (to - x).min(N as i32);
            let mut c = Chunk { st, fb: self.raster.fb, dither: &dither, x, y: scry, live: Live::first(n as usize) };
            c.stipple(x - from);
            let dx = x - (t.v[0].0 >> 4);
            x += n;

            let z0 = t.z.at(dx, dy);
            let z = lane(|i| z0.wrapping_add((i as i32).wrapping_mul(t.z.dx)));
            let w0 = t.w.at(dx, dy);
            let mut w = [0i64; N];
            for (i, v) in w.iter_mut().enumerate() {
                *v = w0.wrapping_add((i as i64).wrapping_mul(t.w.dx)) << 16;
            }
            let wf = lane(|i| w_float(w[i]));
            let zc = lane(|i| settle(z[i] >> 12, 0xffff, clamp));
            let mut depth = match (bit(fbz, 3), bit(fbz, 21)) {
                (false, _) => zc,
                (true, false) => wf,
                (true, true) => lane(|i| z_float(z[i])),
            };
            if bit(fbz, 16) {
                let bias = st.za_color as i16 as i32;
                depth = lane(|i| (depth[i] + bias).clamp(0, 0xffff));
            }
            c.depth_test(&depth, count);
            if c.live.none() {
                continue;
            }

            let texel = self.texel(c.x, dx, dy, &dither);
            let iter = |g: &Gradient<i32>| {
                let v = g.at(dx, dy);
                lane(|i| settle(v.wrapping_add((i as i32).wrapping_mul(g.dx)) << 8 >> 20, 0xff, clamp))
            };
            let [r, g, b, a] = &t.argb;
            let iterated = Pixels { r: iter(r), g: iter(g), b: iter(b), a: iter(a) };
            let wc = lane(|i| settle((w[i] >> 48) as i32, 0xff, clamp));

            let Some(color) = combine(&mut c, &iterated, &texel, &zc, &wc, count) else { continue };
            c.alpha_test(&color.a, count);
            if c.live.none() {
                continue;
            }
            let other = match bits(st.fog_mode, 3, 2) {
                1 => iterated.a,
                2 => zc.map(|z| z >> 8),
                _ => wc,
            };
            let fogged = c.fog(&color, &wf, &other);
            let out = c.blend(&fogged, &color);
            c.write(&out, &depth, count);
        }
    }
}

/// The colour combine unit, with the chroma key and alpha mask tests that sit
/// on its inputs. `None` once no pixel is left.
#[inline(always)]
fn combine(c: &mut Chunk, iterated: &Pixels, texel: &Pixels, z: &Lane, w: &Lane, count: &mut Counters) -> Option<Pixels> {
    let st = c.st;
    let path = st.color_path;
    let color0 = Pixels::splat(st.color0);
    let color1 = Pixels::splat(st.color1);
    let pick = |n| match n {
        0 => *iterated,
        1 => *texel,
        2 => color1,
        _ => Pixels::ZERO,
    };
    let mut other = pick(bits(path, 0, 2));
    c.chroma_test(&other, count);
    other.a = pick(bits(path, 2, 2)).a;
    c.alpha_mask(&other.a, count);
    if c.live.none() {
        return None;
    }

    let mut local = if bit(path, 7) {
        iterated.rgb(|v, n| lane(|i| if texel.a[i] & 0x80 != 0 { color0.channel(n)[i] } else { v[i] }))
    } else if bit(path, 4) {
        color0
    } else {
        *iterated
    };
    local.a = match bits(path, 5, 2) {
        0 => iterated.a,
        1 => color0.a,
        2 => z.map(|z| z >> 8),
        _ => *w,
    };

    let zero = [0; N];
    let rgb = Unit { zero_other: bit(path, 8), sub_local: bit(path, 9), reverse: bit(path, 13), invert: bit(path, 16) };
    let alpha = Unit { zero_other: bit(path, 17), sub_local: bit(path, 18), reverse: bit(path, 22), invert: bit(path, 25) };
    let mut out = other.rgb(|v, n| {
        let local_c = local.channel(n);
        let factor = match bits(path, 10, 3) {
            1 => local_c,
            2 => &other.a,
            3 => &local.a,
            4 => &texel.a,
            5 => texel.channel(n),
            _ => &zero,
        };
        let add = match bits(path, 14, 2) {
            1 => local_c,
            2 => &local.a,
            _ => &zero,
        };
        rgb.run(v, local_c, factor, add, &zero)
    });
    let factor = match bits(path, 19, 3) {
        1 | 3 => &local.a,
        2 => &other.a,
        4 => &texel.a,
        _ => &zero,
    };
    let add = if bits(path, 23, 2) != 0 { &local.a } else { &zero };
    out.a = alpha.run(&other.a, &local.a, factor, add, &zero);
    Some(out)
}

/// A pixel written through the linear frame buffer with the pipeline on.
pub struct LfbPixel {
    pub x: i32,
    pub y: i32,
    pub argb: u32,
    pub z: u16,
    /// Take W from `za_color` instead of from `z`.
    pub const_w: bool,
}

/// Runs one frame buffer write through the tests, fog and the blender.
pub fn lfb_pixel(st: &State, fb: &FrameBuffer, p: &LfbPixel, count: &mut Counters) {
    count.pixels_in = count.pixels_in.wrapping_add(1);
    let y = if bit(st.fbz_mode, 17) { st.y_origin - p.y } else { p.y };
    let [left, right, low, high] = st.clip;
    if bit(st.fbz_mode, 0) && !((left..right).contains(&p.x) && (low..high).contains(&p.y)) {
        return;
    }
    let dither = Dither::new(st, y);
    let mut c = Chunk { st, fb, dither: &dither, x: p.x, y, live: Live::first(1) };
    c.stipple(p.x);
    let z = [p.z as i32; N];
    c.depth_test(&z, count);
    let color = Pixels::splat(p.argb);
    c.chroma_test(&color, count);
    c.alpha_mask(&color.a, count);
    c.alpha_test(&color.a, count);
    if c.live.none() {
        return;
    }
    let w = if p.const_w { st.za_color & 0xffff } else { p.z as u32 };
    let other = match bits(st.fog_mode, 3, 2) {
        1 => 0,
        2 => p.z as i32 >> 8,
        _ => w as i32 >> 8,
    };
    let fogged = c.fog(&color, &z, &[other; N]);
    let out = c.blend(&fogged, &color);
    c.write(&out, &z, count);
}
