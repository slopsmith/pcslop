//! Random state on both renderers, which must agree on nearly every pixel.
//! A few may differ: where an exact comparison sits on a rounded number.

use super::*;

/// xorshift64*.
struct Dice(u64);

impl Dice {
    fn word(&mut self) -> u32 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 32) as u32
    }

    fn below(&mut self, n: u32) -> u32 {
        self.word() % n
    }

    fn one_in(&mut self, n: u32) -> bool {
        self.below(n) == 0
    }

    fn unit(&mut self) -> f32 {
        self.below(1025) as f32 / 1024.0
    }

    fn range(&mut self, low: f32, high: f32) -> f32 {
        low + (high - low) * self.unit()
    }

    fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.below(of.len() as u32) as usize]
    }
}

fn combiners(rig: &mut Rig, d: &mut Dice) {
    let stages = d.below(4);
    // Choosing by the lowest bit of a filtered alpha would only compare noise.
    rig.m(SET_COMBINER_CONTROL, stages | 1 << 8 | d.below(2) << 12 | d.below(2) << 16);
    // Sources a combiner can read, and mappings that do not lose everything.
    let input = |d: &mut Dice| d.pick(&[0u32, 1, 2, 3, 4, 5, 8, 9, 0xc, 0xd]) | d.below(2) << 4 | d.below(8) << 5;
    let four = |d: &mut Dice| input(d) << 24 | input(d) << 16 | input(d) << 8 | input(d);
    for i in 0..stages {
        for (inputs, outputs) in [(SET_COMBINER_COLOR_ICW, SET_COMBINER_COLOR_OCW), (SET_COMBINER_ALPHA_ICW, SET_COMBINER_ALPHA_OCW)] {
            let words = (four(d), d.pick(&[0xcu32, 0xd, 4, 0]) << 8 | d.pick(&[0u32, 8]) << 4 | d.pick(&[0u32, 0xd]));
            rig.m(inputs + 4 * i, words.0);
            rig.m(outputs + 4 * i, words.1 | d.pick(&[0u32, 1, 2, 3, 4, 6]) << 15 | d.below(8) << 12);
        }
    }
    for i in 0..8 {
        rig.m(SET_COMBINER_FACTOR0 + 4 * i, d.word());
        rig.m(SET_COMBINER_FACTOR1 + 4 * i, d.word());
    }
    if d.one_in(4) {
        rig.final_combiner((0, 0));
    } else {
        let last = |d: &mut Dice| d.pick(&[0u32, 3, 4, 5, 8, 9, 0xc, 0xd, 0xe, 0xf]) | d.below(2) << 4 | d.below(2) << 5;
        let words = (last(d) << 24 | last(d) << 16 | last(d) << 8 | last(d), last(d) << 24 | last(d) << 16 | last(d) << 8 | d.below(8) << 5);
        rig.final_combiner(words);
    }
}

fn textures(rig: &mut Rig, d: &mut Dice) {
    let mut modes = 0;
    for unit in 0..4 {
        let mode = d.pick(&[0u32, 1, 1, 1, 4]);
        modes |= mode << (5 * unit);
        let texels: Vec<u32> = (0..1024).map(|_| d.word()).collect();
        if d.one_in(3) {
            rig.linear_texture(unit, 32, 16, &texels);
        } else {
            rig.swizzled_texture(unit, d.pick(&[0u32, 2, 4, 5, 6, 7, 0xc, 0xe, 0xf, 0x19, 0x1a, 0x28, 0x3a, 0x3c]), [4, 3], &texels);
        }
        let at = SET_TEXTURE_OFFSET + 0x40 * unit;
        rig.m(at + 8, d.pick(&[1u32, 2, 3, 4]) | d.pick(&[1u32, 2, 3, 4]) << 8 | 0x30000);
        rig.m(at + 0x14, d.pick(&[0x0101_0000u32, 0x0202_0000]));
        rig.m(at + 0x24, d.word());
        if d.one_in(6) {
            rig.m(at + 0xc, 1 << 30 | 4);
        }
    }
    rig.m(SET_SHADER_STAGE_PROGRAM, modes);
}

fn framebuffer(rig: &mut Rig, d: &mut Dice) {
    rig.m(SET_BLEND_ENABLE, d.below(2));
    let factor = |d: &mut Dice| d.pick(&[0u32, 1, 0x300, 0x301, 0x302, 0x303, 0x304, 0x305, 0x306, 0x307, 0x308, 0x8001, 0x8002, 0x8003, 0x8004]);
    let (s, t) = (factor(d), factor(d));
    rig.many(SET_BLEND_FUNC_SFACTOR, &[s, t, d.word(), d.pick(&[0x8006u32, 0x8006, 0x800a, 0x800b, 0x8007, 0x8008, 0xf005, 0xf006])]);
    rig.many(SET_LOGIC_OP_ENABLE, &[d.one_in(8) as u32, 0x1500 + d.below(16)]);
    rig.m(SET_COLOR_MASK, if d.one_in(3) { d.word() & 0x0101_0101 } else { 0x0101_0101 });
    rig.m(SET_ALPHA_TEST_ENABLE, d.one_in(4) as u32);
    rig.many(SET_ALPHA_FUNC, &[0x200 + d.below(8), d.below(256)]);
    rig.m(SET_DEPTH_TEST_ENABLE, d.below(2));
    rig.m(SET_DEPTH_FUNC, 0x200 + d.below(8));
    rig.m(SET_DEPTH_MASK, d.below(2));
    rig.m(SET_STENCIL_TEST_ENABLE, d.below(2));
    let op = |d: &mut Dice| d.pick(&[0u32, 0x1e00, 0x1e01, 0x1e02, 0x1e03, 0x150a, 0x8507, 0x8508]);
    let ops = [op(d), op(d), op(d)];
    rig.many(SET_STENCIL_FUNC, &[0x200 + d.below(8), d.below(256), d.word() & 0xff, ops[0], ops[1], ops[2]]);
    rig.m(SET_STENCIL_MASK, d.word() & 0xff);
    rig.m(SET_ZMIN_MAX_CONTROL, d.below(2) << 4);
    if d.one_in(4) {
        let (x, y) = (d.below(40), d.below(40));
        rig.m(SET_WINDOW_CLIP_TYPE, d.below(2));
        rig.m(SET_WINDOW_CLIP_HORIZONTAL, (x + 20) << 16 | x);
        rig.m(SET_WINDOW_CLIP_VERTICAL, (y + 20) << 16 | y);
    }
}

fn geometry(rig: &mut Rig, d: &mut Dice) {
    rig.m(SET_SHADE_MODE, d.pick(&[0x1d00, 0x1d01, 0x1d01]));
    rig.m(SET_FLAT_SHADE_OP, d.below(2));
    rig.m(SET_CULL_FACE_ENABLE, d.one_in(3) as u32);
    rig.many(SET_CULL_FACE, &[d.pick(&[0x404u32, 0x405]), d.pick(&[0x900u32, 0x901])]);
    rig.m(SET_SPECULAR_ENABLE, d.below(2));
    rig.m(SET_LIGHT_CONTROL, d.below(2) << 17);
    let kind = d.pick(&[prim::TRIANGLES, prim::TRIANGLE_STRIP, prim::TRIANGLE_FAN, prim::QUADS, prim::QUAD_STRIP, prim::POLYGON]);
    let flat_depth = d.one_in(2).then(|| d.range(0.0, 16777215.0).floor());
    rig.begin(kind);
    for _ in 0..3 + d.below(8) {
        let c = [d.unit(), d.unit(), d.unit(), d.unit()];
        rig.color(c);
        rig.f(SET_SPECULAR_COLOR4F, &[d.unit(), d.unit(), d.unit(), d.unit()]);
        for unit in 0..4 {
            let q = if d.one_in(4) { d.range(0.5, 2.0) } else { 1.0 };
            rig.f(SET_VERTEX_DATA4F + 16 * (9 + unit), &[d.range(-2.0, 18.0), d.range(-2.0, 18.0), d.unit(), q]);
        }
        let z = flat_depth.unwrap_or_else(|| d.range(0.0, 16777215.0));
        rig.f(SET_VERTEX4F, &[d.range(-10.0, 74.0), d.range(-10.0, 74.0), z, 1.0]);
    }
    rig.end();
}

/// A matrix that moves the unit cube a little.
fn matrix(d: &mut Dice) -> [f32; 16] {
    std::array::from_fn(|i| if i % 5 == 0 { d.range(0.7, 1.2) } else { d.range(-0.2, 0.2) })
}

fn fixed_function(rig: &mut Rig, d: &mut Dice) {
    rig.m(SET_TRANSFORM_EXECUTION_MODE, 0);
    // To the middle of the surface, with a little perspective.
    let half = SIZE as f32 / 2.0;
    let composite = [half, 0.0, 0.0, 0.0, 0.0, half, 0.0, 0.0, 0.0, 0.0, 8e6, 4e6, d.range(-0.3, 0.3), 0.0, d.range(-0.3, 0.3), 1.0];
    rig.f(SET_COMPOSITE_MATRIX, &composite);
    rig.f(SET_VIEWPORT_OFFSET, &[half, half, 0.0, 0.0]);
    rig.m(SET_SKIN_MODE, d.pick(&[0, 0, 1, 2, 4, 6]));
    for i in 0..4 {
        let m = matrix(d);
        rig.f(SET_MODEL_VIEW_MATRIX + 64 * i, &m);
        rig.f(SET_INVERSE_MODEL_VIEW_MATRIX + 64 * i, &m);
        let m = matrix(d);
        rig.f(SET_TEXTURE_MATRIX + 64 * i, &m);
        rig.m(SET_TEXTURE_MATRIX_ENABLE + 4 * i, d.below(2));
        let planes = matrix(d);
        rig.f(SET_TEXGEN_PLANE + 64 * i, &planes);
        for c in 0..4 {
            rig.m(SET_TEXGEN_S + 16 * i + 4 * c, d.pick(&[0u32, 0, 0x2400, 0x2401, 0x2402, 0x8511, 0x8512]));
        }
    }
    rig.m(SET_TEXGEN_VIEW_MODEL, d.below(2));
    rig.m(SET_NORMALIZATION_ENABLE, 1);
    rig.m(SET_LIGHTING_ENABLE, d.below(2));
    rig.m(SET_TWO_SIDED_LIGHT_EN, d.below(2));
    rig.m(SET_SPECULAR_ENABLE, d.below(2));
    rig.m(SET_LIGHT_CONTROL, d.below(2) | d.below(2) << 16 | d.below(2) << 17);
    rig.m(SET_LIGHT_ENABLE_MASK, d.word() & 0xffff);
    rig.m(SET_COLOR_MATERIAL, d.below(3) | d.below(3) << 2 | d.below(3) << 4 | d.below(3) << 6 | d.below(3) << 8 | d.below(3) << 10);
    for i in 0..8 {
        for (at, n) in [(SET_LIGHT + 128 * i, 9), (SET_BACK_LIGHT + 64 * i, 9)] {
            let colors: Vec<f32> = (0..n).map(|_| d.range(0.0, 0.4)).collect();
            rig.f(at, &colors);
        }
        let at = SET_LIGHT + 128 * i;
        let v = |d: &mut Dice| [d.range(-1.0, 1.0), d.range(-1.0, 1.0), d.range(0.2, 1.0)];
        rig.f(at + 0x24, &[d.range(1.0, 5.0)]);
        rig.f(at + 0x28, &v(d));
        rig.f(at + 0x34, &v(d));
        rig.f(at + 0x40, &[-0.3, -0.5, 1.4]);
        rig.f(at + 0x4c, &[d.range(-1.0, 1.0), d.range(-1.0, 1.0), 1.0, d.range(-0.5, 0.5)]);
        let position = v(d).map(|x| 3.0 * x);
        rig.f(at + 0x5c, &position);
        rig.f(at + 0x68, &[1.0, d.unit(), d.unit()]);
    }
    rig.f(SET_SCENE_AMBIENT_COLOR, &[0.1, 0.2, 0.1]);
    rig.f(SET_MATERIAL_EMISSION, &[0.5, 0.4, 0.3, 0.8]);
    rig.f(SET_SPECULAR_PARAMS, &[-0.6, -1.1, 1.6, -0.3, -2.0, 3.0]);
    rig.f(SET_EYE_POSITION, &[0.0, 0.0, -2.0, 1.0]);
    rig.m(SET_FOG_ENABLE, d.below(2));
    rig.m(SET_FOG_MODE, d.pick(&[0x2601u32, 0x800, 0x801, 0x802, 0x803, 0x804]));
    rig.m(SET_FOG_GEN_MODE, d.pick(&[0u32, 1, 2, 3, 6]));
    rig.m(SET_FOG_COLOR, d.word());
    rig.f(SET_FOG_PARAMS, &[1.7, -0.2, 0.0]);
    rig.f(SET_FOG_PLANE, &[0.0, 0.1, 1.0, 0.5]);
}

/// Shows what vertices were given, with textures and combiners simple.
fn vertex_state(rig: &mut Rig, d: &mut Dice) {
    rig.final_combiner(d.pick(&[(0x0000_0004, 0x0000_1400), (0x1304_0300, 0x0000_1400), (0x0000_0005, 0x0000_1500), (0x0000_0008, 0x0000_1800)]));
    rig.m(SET_SHADER_STAGE_PROGRAM, 4);
    let polygons = d.pick(&[(0x1b02, 0x1b02), (0x1b02, 0x1b02), (0x1b01, 0x1b01), (0x1b00, 0x1b02), (0x1b01, 0x1b00)]);
    rig.many(SET_FRONT_POLYGON_MODE, &[polygons.0, polygons.1]);
    rig.m(SET_LINE_WIDTH, d.below(48));
    rig.m(SET_POINT_SIZE, 8 + d.below(100));
    rig.m(SET_POINT_SMOOTH_ENABLE, d.below(2));
    rig.m(SET_SHADE_MODE, d.pick(&[0x1d00, 0x1d01, 0x1d01]));
    rig.m(SET_FLAT_SHADE_OP, d.below(2));
    rig.m(SET_CULL_FACE_ENABLE, d.one_in(3) as u32);
    rig.many(SET_CULL_FACE, &[d.pick(&[0x404u32, 0x405]), d.pick(&[0x900u32, 0x901])]);
}

fn vertex_scene(seed: u64) -> impl Fn(&mut Rig) {
    move |rig| {
        let mut d = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        for _ in 0..3 {
            fixed_function(rig, &mut d);
            vertex_state(rig, &mut d);
            rig.begin(1 + d.below(10));
            for _ in 0..4 + d.below(6) {
                rig.f(SET_NORMAL3F, &[d.range(-1.0, 1.0), d.range(-1.0, 1.0), d.range(0.1, 1.0)]);
                rig.f(SET_WEIGHT4F, &[d.unit(), d.unit(), d.unit(), d.unit()]);
                rig.f(SET_DIFFUSE_COLOR4F, &[d.unit(), d.unit(), d.unit(), d.unit()]);
                rig.f(SET_SPECULAR_COLOR4F, &[d.unit(), d.unit(), d.unit(), d.unit()]);
                rig.f(SET_FOG_COORD, &[d.range(0.0, 3.0)]);
                rig.f(SET_VERTEX_DATA4F + 16 * 9, &[d.unit(), d.unit(), d.unit(), d.unit()]);
                rig.f(SET_VERTEX4F, &[d.range(-1.2, 1.2), d.range(-1.2, 1.2), d.unit(), 1.0]);
            }
            rig.end();
        }
    }
}

/// An instruction of random units, sources and outputs.
fn instruction(d: &mut Dice) -> [u32; 4] {
    let source = |d: &mut Dice| match d.below(3) {
        0 => S::R(d.below(4)),
        1 => S::V(d.pick(&[0, 3, 4, 9])),
        _ => S::C(d.below(16)),
    };
    let unit = if d.one_in(3) { (0, 1 + d.below(7)) } else { (1 + d.below(12), 0) };
    let mut w = op(unit, source(d), source(d), source(d), (d.pick(&[3, 4, 9]), d.below(16)), (d.below(4), 1 + d.below(15)));
    // Swizzles and signs.
    w[1] = w[1] & !0x1ff | d.below(0x200);
    w[2] = w[2] & !(0x1fe_0000 | 0x7fc) | d.below(256) << 17 | d.below(0x200) << 2;
    w
}

fn program_scene(seed: u64) -> impl Fn(&mut Rig) {
    move |rig| {
        let mut d = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        rig.m(SET_TRANSFORM_CONSTANT_LOAD, 0);
        for _ in 0..16 {
            rig.f(SET_TRANSFORM_CONSTANT, &[d.range(-2.0, 2.0), d.range(-2.0, 2.0), d.unit(), d.range(0.5, 2.0)]);
        }
        for _ in 0..3 {
            let position = op((1, 0), S::V(0), S::R(0), S::R(0), (0, XYZW), (0, 0));
            let mut program = vec![position];
            for _ in 0..2 + d.below(10) {
                program.push(instruction(&mut d));
            }
            rig.program(program);
            rig.m(SET_SPECULAR_ENABLE, 1);
            geometry_only(rig, &mut d);
        }
    }
}

fn geometry_only(rig: &mut Rig, d: &mut Dice) {
    rig.final_combiner(d.pick(&[(0x0000_0004, 0x0000_1400), (0x0000_0005, 0x0000_1500), (0x0000_0008, 0x0000_1800)]));
    rig.m(SET_SHADER_STAGE_PROGRAM, 4);
    geometry(rig, d);
}

fn scene(seed: u64) -> impl Fn(&mut Rig) {
    move |rig| {
        let mut d = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        rig.clear(d.word(), d.word());
        rig.m(SET_SURFACE_FORMAT, 0x120 | d.pick(&[8u32, 8, 8, 3, 5, 4, 2]));
        for _ in 0..3 {
            combiners(rig, &mut d);
            textures(rig, &mut d);
            framebuffer(rig, &mut d);
            geometry(rig, &mut d);
        }
    }
}

/// Pixels whose color differs by more than the rounding of a few steps, and
/// whose depth and stencil do.
fn differing(a: &mut Rig, b: &mut Rig, small: bool) -> (usize, usize) {
    let (a, b) = (a.mem.vram(), b.mem.vram());
    let color = |v: &[u8], i: usize| -> [i32; 4] {
        if small {
            let w = u16::from_le_bytes([v[2 * i], v[2 * i + 1]]) as i32;
            [w & 31, w >> 5 & 31, w >> 10, 0]
        } else {
            std::array::from_fn(|c| v[4 * i + c] as i32)
        }
    };
    let pixels = (SIZE * SIZE) as usize;
    let far = |i: &usize| (0..4).any(|c| (color(a, *i)[c] - color(b, *i)[c]).abs() > 6);
    let word = |v: &[u8], i: usize| u32::from_le_bytes(v[ZETA + 4 * i..ZETA + 4 * i + 4].try_into().unwrap());
    let deep = |i: &usize| {
        let (a, b) = (word(a, *i), word(b, *i));
        (a >> 8).abs_diff(b >> 8) > 8 || a & 255 != b & 255
    };
    ((0..pixels).filter(far).count(), (0..pixels).filter(deep).count())
}

fn compare_seeds<S: Fn(&mut Rig)>(scene: impl Fn(u64) -> S, seeds: std::ops::Range<u64>) {
    if !has_metal() {
        eprintln!("no GPU for the Metal renderer; skipping");
        return;
    }
    let mut bad = Vec::new();
    for seed in seeds {
        let run = |metal: bool| {
            let mut rig = Rig::new();
            if metal {
                let vram = unsafe { &mut *rig.mem.vram };
                assert!(unsafe { rig.engine.start_metal(vram) });
            }
            scene(seed)(&mut rig);
            rig.engine.sync(&mut rig.mem);
            rig
        };
        let (mut cpu, mut gpu) = (run(false), run(true));
        assert_eq!(gpu.engine.stats().cpu_draws, 0);
        let small = cpu.ctx.reg(SET_SURFACE_FORMAT) & 15 < 4;
        let (color, zeta) = differing(&mut cpu, &mut gpu, small);
        if color + zeta > 40 {
            bad.push((seed, color, zeta));
        }
    }
    assert!(bad.is_empty(), "{} scenes differ (seed, colors, depths): {bad:?}", bad.len());
}

#[test]
#[cfg(target_os = "macos")]
fn random_scenes_look_the_same() {
    compare_seeds(scene, 0..12);
}

#[test]
#[cfg(target_os = "macos")]
fn random_vertex_state_looks_the_same() {
    compare_seeds(vertex_scene, 0..12);
}

#[test]
#[cfg(target_os = "macos")]
fn random_vertex_programs_look_the_same() {
    compare_seeds(program_scene, 0..12);
}

/// `cargo test -p kelvin many_random -- --ignored`, in parts that run side by
/// side.
#[cfg(target_os = "macos")]
mod many_random_scenes {
    macro_rules! parts {
        ($($name:ident $scene:ident $seeds:expr;)*) => { $(
            #[test]
            #[ignore = "slow, as each scene compiles its shaders"]
            fn $name() {
                super::compare_seeds(super::$scene, $seeds);
            }
        )* };
    }

    parts! {
        pixels_1 scene 100..200;
        pixels_2 scene 200..300;
        vertices_1 vertex_scene 100..150;
        vertices_2 vertex_scene 150..200;
        programs_1 program_scene 100..150;
        programs_2 program_scene 150..200;
    }
}
