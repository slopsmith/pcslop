//! The R500's fragment shader: single features by hand, and random programs
//! drawn on the CPU and through Metal into a 128-bit float target.

use super::*;

/// RGBA in C0 to C3, for US_OUT_FMT and the texture formats alike.
const RGBA: u32 = (1 | 2 << 2 | 3 << 4) << 8;
const C4_32_FP: u32 = 21;
const ARGB32323232: u32 = 7;
const END: u32 = 1 << 8;
const OUT: u32 = 1;
const FC: u32 = 2;
const TEX: u32 = 3;
const WMASK: u32 = 15 << 11;
const OMASK: u32 = 15 << 15;
const NO_OMOD: u32 = 7 << 26;
const XYZ: u32 = 1 << 5 | 2 << 8;
const ONE: u32 = 6 << 2 | 6 << 5 | 6 << 8;
const ZEROS: u32 = 4 << 2 | 4 << 5 | 4 << 8;
const A_W: u32 = 3 << 2;
const A_ONE: u32 = 6 << 2;
const A_ZERO: u32 = 4 << 2;
const CONST: u32 = 1 << 8;
const REL: u32 = 1 << 9;

/// An ALU instruction, `kind` with its masks: `op` on RGB and `aop` on
/// alpha with the three sources in `s`, into `dst`.
fn alu(kind: u32, op: u32, aop: u32, s: [u32; 3], a: [u32; 3], b: [u32; 3], dst: u32) -> [u32; 6] {
    let addr = s[0] | s[1] << 10 | s[2] << 20;
    [
        kind,
        addr,
        addr,
        a[0] | a[1] << 13 | NO_OMOD,
        aop | dst << 4 | b[0] << 12 | b[1] << 19 | NO_OMOD,
        op | dst << 4 | a[2] << 12 | b[2] << 25,
    ]
}

/// A move of `s` that writes what `kind` says.
fn mov(kind: u32, s: u32, dst: u32) -> [u32; 6] {
    alu(kind, 0, 0, [s, 0, 0], [XYZ, ONE, ZEROS], [A_W, A_ONE, A_ZERO], dst)
}

pub(super) fn emit(s: u32) -> [u32; 6] {
    mov(OUT | OMASK | END, s, 0)
}

fn flow(inst2: u32, inst3: u32) -> [u32; 6] {
    [FC, 0, inst2, inst3, 0, 0]
}

impl Gpu {
    pub(super) fn r500() -> Self {
        let mut g = Gpu::of(Chip::Rv530);
        g.w(0x70, 0x04 | 1 << 23);
        g.w(0x74, 0xf7ff_f000);
        g.w(SC_SCISSOR0, 0);
        g.w(SC_SCISSOR1, 63 | 63 << 13);
        g.w(R500_RS_IP_0, 0);
        g.w(R500_RS_INST_0, 1 << 16);
        g.w(RB3D_COLORPITCH0, PITCH as u32 | ARGB32323232 << 21);
        g.w(US_OUT_FMT_0, C4_32_FP | RGBA);
        g.w(US_CONFIG, ZERO_TIMES_ANYTHING_EQUALS_ZERO);
        g.w(FG_ALPHA_FUNC, 0);
        g.program(&[emit(0)]);
        g
    }

    pub(super) fn program(&mut self, code: &[[u32; 6]]) {
        self.w(GA_US_VECTOR_INDEX, 0);
        for w in code.iter().flatten() {
            self.w(GA_US_VECTOR_DATA, *w);
        }
        self.w(R500_US_CODE_ADDR, (code.len() as u32 - 1) << 16);
    }

    fn us_constant(&mut self, index: u32, v: [f32; 4]) {
        self.w(GA_US_VECTOR_INDEX, index | US_VECTOR_CONST);
        for c in v {
            self.w(GA_US_VECTOR_DATA, f(c));
        }
    }

    fn rgba(&self, x: usize, y: usize) -> [f32; 4] {
        let a = COLOUR as usize + (y * PITCH + x) * 16;
        std::array::from_fn(|c| f32::from_le_bytes(self.r.vram()[a + 4 * c..a + 4 * c + 4].try_into().unwrap()))
    }
}

/// Draws `scene` on the CPU and, where there is Metal, on the GPU, checks
/// that both leave the same 16x16 corner and returns the CPU's.
fn both(scene: impl Fn(&mut Gpu)) -> Gpu {
    both_within(2e-3, scene)
}

fn both_within(tolerance: f32, scene: impl Fn(&mut Gpu)) -> Gpu {
    let mut cpu = Gpu::r500();
    scene(&mut cpu);
    let mut gpu = Gpu::r500();
    if gpu.r.use_metal() {
        scene(&mut gpu);
        gpu.r.gpu_sync();
        let (draws, fallbacks, _) = gpu.r.metal_stats().unwrap();
        assert!(draws > 0 && fallbacks == 0, "Metal drew {draws}, left {fallbacks} to the CPU");
        for (x, y) in (0..16).flat_map(|y| (0..16).map(move |x| (x, y))) {
            let (a, b) = (cpu.rgba(x, y), gpu.rgba(x, y));
            let close = |a: f32, b: f32| !a.is_finite() && !b.is_finite() || (a - b).abs() <= tolerance * a.abs().max(b.abs()).max(1.0);
            assert!((0..4).all(|c| close(a[c], b[c])), "({x}, {y}): cpu {a:?} metal {b:?}");
        }
    }
    cpu
}

fn fill(g: &mut Gpu, c: [f32; 4]) {
    g.draw(13, &quad(0.0, 0.0, 16.0, 16.0, c));
}

/// A quad whose red runs from 0 to 1 over 16 pixels and green down them.
fn ramp(g: &mut Gpu) {
    let c = |x: f32, y: f32| v(x, y, [x / 16.0, y / 16.0, 0.0, 1.0]);
    g.draw(13, &[c(0.0, 0.0), c(16.0, 0.0), c(16.0, 16.0), c(0.0, 16.0)]);
}

#[test]
fn a_colour_reaches_a_float_target_unclamped() {
    let g = both(|g| {
        g.us_constant(3, [4.5, -2.0, 0.25, 1.0]);
        g.program(&[emit(3 | CONST)]);
        fill(g, RED);
    });
    assert_eq!(g.rgba(5, 5), [4.5, -2.0, 0.25, 1.0]);
}

#[test]
fn inline_constants_have_a_four_bit_exponent() {
    let g = both(|g| {
        g.program(&[emit(1 << 7 | 8 << 3 | 4)]);
        fill(g, RED);
    });
    assert_eq!(g.rgba(0, 0), [3.0; 4]);
}

#[test]
fn if_and_else_pick_per_pixel_as_mesa_encodes_them() {
    const HALF: u32 = 1 << 7 | 6 << 3;
    let g = both(|g| {
        let mut red_below_half = alu(1 << 23, 0, 0, [0, HALF, 0], [XYZ, ONE, 1 | XYZ | 1 << 11], [A_W, A_ONE, A_ZERO], 0);
        red_below_half[3] |= 1 << 31;
        g.us_constant(0, [1.0, 0.0, 0.0, 1.0]);
        g.us_constant(1, [0.0, 1.0, 0.0, 1.0]);
        g.program(&[
            red_below_half,
            flow(0x0f << 8 | 2 << 24 | 2 << 26, 4 << 16),
            mov(WMASK, CONST, 1),
            flow(1 << 4 | 0xff << 8 | 1 << 16 | 1 << 26, 6 << 16),
            mov(WMASK, CONST | 1, 1),
            flow(1 << 5 | 1 << 16 | 1 << 24, 6 << 16),
            emit(1),
        ]);
        ramp(g);
    });
    assert_eq!(g.rgba(2, 5), [1.0, 0.0, 0.0, 1.0]);
    assert_eq!(g.rgba(12, 5), [0.0, 1.0, 0.0, 1.0]);
    assert_eq!(g.rgba(7, 5), [1.0, 0.0, 0.0, 1.0]);
}

#[test]
fn a_loop_walks_the_constants_with_its_address() {
    let g = both(|g| {
        for i in 0..5 {
            g.us_constant(10 + i, [1.0, i as f32, (i * i) as f32, 0.5]);
        }
        g.w(US_FC_INT_CONST_0 + 8, 4 | 1 << 8 | 1 << 16);
        g.program(&[
            mov(WMASK, 1 << 7, 1),
            flow(1, 2 << 8 | 4 << 16),
            alu(WMASK, 0, 0, [10 | CONST | REL, 0, 1], [XYZ, ONE, 2 | XYZ], [A_W, A_ONE, 2 | A_W], 1),
            flow(2, 2 << 8 | 2 << 16),
            emit(1),
        ]);
        fill(g, RED);
    });
    let [r, gr, b, a] = g.rgba(3, 3);
    assert!((r - 4.0).abs() < 0.01 && (gr - 10.0).abs() < 0.01 && (b - 30.0).abs() < 0.01 && (a - 2.0).abs() < 0.01, "the loop summed {:?}", [r, gr, b, a]);
}

#[test]
fn predicates_gate_writes_by_channel() {
    let g = both(|g| {
        g.us_constant(0, [-1.0, 1.0, -1.0, 1.0]);
        g.us_constant(1, [7.0; 4]);
        let mut set = mov(OMASK, CONST, 0);
        set[3] |= 1 << 29;
        set[4] |= 1 << 29;
        g.program(&[set, mov(WMASK, 1 << 7, 1), mov(WMASK | 1 << 3 | 1 << 25, CONST | 1, 1), emit(1)]);
        fill(g, RED);
    });
    let p = g.rgba(1, 1);
    assert!(p[0] == 7.0 && p[1] < 0.01 && p[2] == 7.0 && p[3] < 0.01, "a predicate leaked into another channel: {p:?}");
}

#[test]
fn mdh_and_mdv_give_the_quads_differences() {
    let minus = |op: u32| {
        let b = 1 | ONE | 1 << 11;
        alu(OUT | OMASK | END, op, op + 3, [0, 0, 0], [XYZ, b, XYZ], [A_W, 1 | A_ONE | 1 << 5, A_W], 0)
    };
    for (op, expect) in [(11, [1.0 / 16.0, 0.0]), (12, [0.0, 1.0 / 16.0])] {
        let g = both(|g| {
            g.program(&[minus(op)]);
            ramp(g);
        });
        let p = g.rgba(6, 9);
        assert!((p[0] - expect[0]).abs() < 1e-3 && (p[1] - expect[1]).abs() < 1e-3, "op {op}: {p:?}");
    }
}

#[test]
fn the_rasterizer_hands_over_the_position_and_the_back_face() {
    let g = both(|g| {
        g.w(RS_INST_COUNT, 1);
        g.w(R500_RS_INST_0, 2 << 16);
        g.w(R500_RS_INST_0 + 4, 3 << 16 | 1 << 18);
        g.program(&[alu(OUT | OMASK | END, 0, 0, [0, 1, 0], [XYZ, ONE, 1 | 4 << 2 | 4 << 5], [A_ONE, A_ONE, A_ZERO], 0)]);
        fill(g, RED);
    });
    let (p, q) = (g.rgba(6, 9), g.rgba(7, 2));
    assert_eq!((p[0], p[1], q[0], q[1]), (6.0, 9.0, 7.0, 2.0));
}

pub(super) fn texture(g: &mut Gpu) {
    for i in 0..16 {
        g.put(TEXTURE as usize + (i / 4) * 32 + (i % 4) * 4, 0xff00_0000 | (i as u32 * 16) << 16);
    }
    g.w(TX_FILTER0_0, 2 | 2 << 3 | 1 << 9 | 1 << 11);
    g.w(TX_FORMAT0_0, 3 | 3 << 11);
    g.w(TX_FORMAT1_0, 0xa60c);
    g.w(TX_OFFSET_0, VRAM + TEXTURE);
    g.w(TX_ENABLE, 1);
}

pub(super) fn sample(op: u32, unscaled: bool) -> [u32; 6] {
    let swizzle = 1 << 2 | 2 << 4 | 3 << 6;
    let addr = swizzle << 8 | (1 | swizzle << 8) << 16;
    [TEX | WMASK, op << 22 | (unscaled as u32) << 27, addr, addr & 0xffff | (addr & 0xffff) << 16, 0, 0]
}

#[test]
fn every_texture_instruction_samples_alike() {
    for op in [1, 3, 4, 5, 6] {
        let g = both(|g| {
            texture(g);
            g.program(&[sample(op, false), emit(1)]);
            ramp(g);
        });
        assert!((g.rgba(9, 5)[0] - 96.0 / 255.0).abs() < 1e-3, "op {op}: {:?}", g.rgba(9, 5));
    }
    let g = both(|g| {
        texture(g);
        g.us_constant(0, [2.5, 1.5, 0.0, 1.0]);
        g.program(&[mov(WMASK, CONST, 0), sample(1, true), emit(1)]);
        fill(g, RED);
    });
    assert!((g.rgba(9, 5)[0] - 96.0 / 255.0).abs() < 1e-3, "unscaled: {:?}", g.rgba(9, 5));
}

#[test]
fn the_block_formats_and_depth_textures_of_the_r500_decode() {
    let descending = [0xff, 0x00, 0x88, 0xc6, 0xfa, 0x88, 0xc6, 0xfa];
    let ascending = [0x00, 0xff, 0x88, 0xc6, 0xfa, 0x88, 0xc6, 0xfa];
    let ati2n = [descending, ascending].concat();
    let depth: Vec<u8> = (0..4).flat_map(|_| [0x8000_0040u32; 8]).flat_map(u32::to_le_bytes).collect();
    let cases = [
        (0x25, &descending[..], [6.0 / 7.0, 0.0], [2.0 / 7.0, 0.0]),
        (0x1f, &ati2n, [6.0 / 7.0, 0.2], [2.0 / 7.0, 0.0]),
        (0x26, &depth, [0.5, 64.0 / 255.0], [0.5, 64.0 / 255.0]),
    ];
    for (format, data, first_row, second_row) in cases {
        // Apple's GPUs round a block's steps to 1/64.
        let g = both_within(1.0 / 64.0, |g| {
            texture(g);
            g.r.vram_mut()[TEXTURE as usize..][..data.len()].copy_from_slice(data);
            g.w(TX_FORMAT1_0, format & 31 | (3 | 1 << 6 | 2 << 9) << 9);
            g.w(TX_FORMAT2_0, (format >> 5) << 14);
            g.program(&[sample(1, false), emit(1)]);
            ramp(g);
        });
        for (y, expect) in [(1, first_row), (5, second_row)] {
            let got = g.rgba(9, y);
            assert!((0..2).all(|c| (got[c] - expect[c]).abs() < 2e-3), "format {format:#x} row {y}: {got:?}, not {expect:?}");
        }
    }
}

#[test]
fn a_flat_texture_coordinate_keeps_its_first_vertexs_value_in_ps3_mode() {
    for (ps3, shading, red) in [(1, 0, 0.59375), (1, 1, 0.0), (1, 2, 0.59375), (0, 1, 0.59375)] {
        let g = both(|g| {
            g.w(VAP_OUT_VTX_FMT_0, 1);
            g.w(VAP_OUT_VTX_FMT_1, 4);
            g.w(R500_RS_IP_0, 1 << 6 | 2 << 12 | 3 << 18);
            g.w(R500_RS_INST_0, 1 << 4);
            g.w(GB_PS3_ENABLE, ps3);
            g.w(GA_COLOR_CONTROL_PS3, shading);
            ramp(g);
        });
        assert!((g.rgba(9, 5)[0] - red).abs() < 1e-3, "PS3 mode {ps3}, shading {shading}: {:?}", g.rgba(9, 5));
    }
}

/// Mac OS X copies its frame to the screen with one screen-sized point.
#[test]
fn stuffed_coordinates_vary_over_a_flat_shaded_point() {
    let g = both(|g| {
        g.w(GB_ENABLE, 1 | 1 << 16);
        g.w(GA_POINT_SIZE, 128 << 16 | 128);
        for (reg, val) in [(GA_POINT_S0, 0.0), (GA_POINT_T0, 1.0), (GA_POINT_S1, 1.0), (GA_POINT_T1, 0.0)] {
            g.w(reg, f(val));
        }
        g.w(VAP_OUT_VTX_FMT_0, 1);
        g.w(R500_RS_IP_0, 1 << 6 | 62 << 12 | 63 << 18);
        g.w(R500_RS_INST_0, 1 << 4);
        g.w(GB_PS3_ENABLE, 1);
        g.w(GA_COLOR_CONTROL_PS3, 5);
        g.draw(1, &[v(8.0, 8.0, RED)]);
    });
    let [s, t, ..] = g.rgba(9, 5);
    assert!((s - 9.5 / 16.0).abs() < 1e-3 && (t - 5.5 / 16.0).abs() < 1e-3, "the whole screen would show texel ({s}, {t})");
}

#[test]
fn draws_add_the_index_offset_and_may_take_their_count_from_a_register() {
    let scene = |offset: i32, vf: u32, index: Option<u32>| {
        both(|g| {
            let verts = [RED, BLUE].map(|c| quad(0.0, 0.0, 16.0, 16.0, c)).concat();
            for (i, d) in verts.iter().flatten().enumerate() {
                g.ram.0[0x8000 + 4 * i..][..4].copy_from_slice(&f(*d).to_le_bytes());
            }
            g.w(VAP_INDEX_OFFSET, offset as u32 & 0x1ff_ffff);
            g.w(VAP_ALT_NUM_VERTICES, 4);
            g.r.execute(&mut g.ram, &[pkt3(0x2f, 3), 1, 8 | 8 << 8, 0x8000]);
            let words: Vec<u32> = index.iter().flat_map(|i| [i | (i + 1) << 16, (i + 2) | (i + 3) << 16]).collect();
            let head = if index.is_some() { [pkt3(0x36, 1 + words.len()), 13 | 1 << 4 | vf] } else { [pkt3(0x34, 1), 13 | 2 << 4 | vf] };
            g.r.execute(&mut g.ram, &[&head[..], &words].concat());
        })
        .rgba(8, 8)
    };
    assert_eq!(scene(4, 4 << 16, Some(0)), BLUE);
    assert_eq!(scene(-4, 4 << 16, Some(4)), RED);
    assert_eq!(scene(4, VF_USE_ALT_NUM_VERTS, None), BLUE);
}

#[test]
fn su_perf_puts_the_face_in_the_sign_of_the_colours() {
    for (cull, sign) in [(4, 1.0), (0, -1.0)] {
        let g = both(|g| {
            g.w(SU_PERF, SU_PERF3_SEL);
            g.w(SU_CULL_MODE, cull);
            g.program(&[emit(0)]);
            fill(g, [0.5, 0.25, 0.0, 1.0]);
        });
        assert_eq!(g.rgba(5, 5), [0.5 * sign, 0.25 * sign, 0.0, sign], "cull mode {cull}");
    }
}

#[test]
fn the_packed_flow_control_addresses_reach_the_wide_registers() {
    let mut g = Gpu::r500();
    g.w(VAP_PVS_FLOW_CNTL_ADDRS_0 + 4, 0x0205_0601);
    let at = VAP_PVS_FLOW_CNTL_ADDRS_LW_0 as usize / 4 + 2;
    assert_eq!(g.r.regs[at..at + 2], [0x6_0001, 0x2_0005]);
}

#[test]
fn a_cleared_zmask_fills_blocks_inside_the_r500s_unbiased_scissor() {
    let mut g = Gpu::r500();
    g.w(RB3D_COLORPITCH0, PITCH as u32 | 6 << 21);
    g.w(US_OUT_FMT_0, 0x1b00);
    stale_depth_with_a_cleared_zmask(&mut g, true);
    g.draw(13, &at_depth(0.5, RED));
    assert_eq!(g.count(0xffff_0000), 256);
}

#[test]
fn a_program_writes_two_render_targets() {
    const SECOND: u32 = 0x8_0000;
    let mut g = Gpu::r500();
    let second = |g: &mut Gpu| {
        g.w(RB3D_COLOROFFSET0 + 4, VRAM + SECOND);
        g.w(RB3D_COLORPITCH0 + 4, PITCH as u32 | 10 << 21);
        g.w(US_OUT_FMT_0 + 4, 18 | RGBA);
        g.us_constant(0, [1.5, -0.5, 0.0, 2.0]);
        let mut other = mov(OUT | OMASK | END, CONST, 0);
        other[3] |= 1 << 29;
        other[4] |= 1 << 29;
        g.program(&[mov(OUT | OMASK, 0, 0), other]);
        fill(g, RED);
    };
    second(&mut g);
    assert_eq!(g.rgba(4, 4), RED);
    let at = SECOND as usize + (4 * PITCH + 4) * 8;
    let expect = [0x00, 0x3e, 0x00, 0xb8, 0x00, 0x00, 0x00, 0x40];
    assert_eq!(g.r.vram()[at..at + 8], expect);
    let mut m = Gpu::r500();
    if m.r.use_metal() {
        second(&mut m);
        m.r.gpu_sync();
        assert_eq!((m.rgba(4, 4), &m.r.vram()[at..at + 8]), (RED, &expect[..]));
    }
}

#[test]
fn random_programs_match_the_interpreter_on_metal() {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut below = |n: u32| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 16) as u32 % n
    };
    const OPS: [u32; 11] = [0, 0, 1, 2, 3, 4, 5, 7, 8, 9, 10];
    const ALPHA_OPS: [u32; 15] = [0, 0, 0, 1, 2, 3, 5, 6, 7, 8, 9, 10, 11, 12, 13];
    for round in 0..60 {
        let mut code = Vec::new();
        for i in 0..8 {
            code.push(mov(WMASK, i | CONST, i + 1));
        }
        for _ in 0..1 + below(10) {
            let (op, aop) = (OPS[below(11) as usize], ALPHA_OPS[below(15) as usize]);
            let mut source = || match below(4) {
                0 => below(8) | CONST,
                1 => 1 << 7 | below(12) << 3 | below(8),
                _ => below(9),
            };
            let (rgb, alpha) = ([source(), source(), source()], [source(), source(), source()]);
            let predicated = below(4) == 0;
            let mut w = [0; 6];
            w[0] = below(16) << 11;
            if predicated {
                w[0] |= below(6) << 3 | below(2) << 6 | below(2) << 22 | below(6) << 25;
            } else if below(3) == 0 {
                w[0] |= below(16) << 15;
            }
            let transcendental = aop >= 8;
            w[0] |= below(2) << 19 | (transcendental as u32) << 20 | ((op == 10) as u32) << 19;
            let pack = |s: [u32; 3]| s[0] | s[1] << 10 | s[2] << 20;
            w[1] = pack(rgb) | below(4) << 30;
            w[2] = pack(alpha) | below(4) << 30;
            let mut arg = |clean: bool| below(4) | below(7) << 2 | below(7) << 5 | below(7) << 8 | if clean { 0 } else { below(4) << 11 };
            w[3] = arg(false) | arg(false) << 13;
            w[5] = op | arg(false) << 12;
            let mut arg = || below(4) | below(7) << 2;
            let a = arg() | if transcendental { 2 << 5 } else { 0 };
            w[4] = aop | a << 12 | arg() << 19;
            w[5] |= arg() << 25;
            w[3] |= if op == 10 { 0 } else { below(8) << 26 } | below(4) << 29;
            w[4] |= if transcendental { 0 } else { below(8) << 26 } | below(4) << 29 | (1 + below(8)) << 4;
            w[5] |= (1 + below(8)) << 4;
            code.push(w);
        }
        code.push(emit(1 + below(8)));
        let consts: Vec<[f32; 4]> = (0..8).map(|_| std::array::from_fn(|_| (below(4001) as f32 - 2000.0) / 1000.0)).collect();
        eprintln!("round {round}: {:08x?}", &code[8..]);
        both(|g| {
            for (i, c) in consts.iter().enumerate() {
                g.us_constant(i as u32, *c);
            }
            g.program(&code);
            ramp(g);
        });
    }
}
