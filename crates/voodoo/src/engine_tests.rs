use super::*;
use crate::raster::Counters;

const ALL: u32 = 0xf;
/// Colour and depth writes to the back buffer, clipped.
const DRAW: u32 = 1 | 1 << 9 | 1 << 14;
const PASS_COLOR1: u32 = 2;
const PASS_ITERATED: u32 = 0;
const PASS_TEXTURE: u32 = 1 | 1 << 27;
/// Texture mode bits that replace the colour with the unit's own texel.
const REPLACE: u32 = 1 << 12 | 1 << 18 | 1 << 21 | 1 << 27;

/// A card in 640x480 with two colour buffers and a depth buffer.
fn engine() -> Engine {
    let mut e = Engine::new();
    e.write_direct(FBI_INIT1, 10 << 4);
    e.write_direct(FBI_INIT2, 150 << 11);
    e.write_direct(VIDEO_DIMENSIONS, 639 | 480 << 16);
    for (reg, v) in [(CLIP_LEFT_RIGHT, 640), (CLIP_LOW_Y_HIGH_Y, 480), (FBZ_MODE, DRAW), (FBZ_COLOR_PATH, PASS_COLOR1)] {
        e.write(ALL, reg, v);
    }
    e
}

fn triangle(e: &mut Engine, v: [(i32, i32); 3]) {
    for (n, (x, y)) in v.into_iter().enumerate() {
        e.write(ALL, VERTEX_AX + 2 * n, (x * 16) as u32);
        e.write(ALL, VERTEX_AY + 2 * n, (y * 16) as u32);
    }
    e.write(ALL, TRIANGLE_CMD, 0);
}

fn square(e: &mut Engine, x: i32, y: i32, size: i32) {
    let (r, b) = (x + size, y + size);
    triangle(e, [(x, y), (r, y), (x, b)]);
    triangle(e, [(r, b), (r, y), (x, b)]);
}

fn pixel(e: &mut Engine, x: i32, y: i32) -> u16 {
    e.flush();
    e.fb.get((e.buffer(1).unwrap() as i32 + y * e.row_pixels() + x) as usize)
}

/// Sends a texture of 16-bit texels for the largest level.
fn texels(e: &mut Engine, tmu: u32, v: [u16; 2]) {
    for t in 0..256 {
        for s in 0..128 {
            e.texture_write(tmu << 19 | t << 7 | s, v[0] as u32 | (v[1] as u32) << 16);
        }
    }
}

#[test]
fn triangles_that_share_an_edge_cover_each_pixel_once() {
    let mut e = engine();
    square(&mut e, 3, 5, 37);
    assert_eq!(e.read(FBI_PIXELS_OUT), 37 * 37);
}

#[test]
fn a_pixel_belongs_to_the_triangle_if_its_centre_does() {
    let mut e = engine();
    e.write(ALL, COLOR1, 0xff_ffff);
    triangle(&mut e, [(0, 0), (4, 0), (0, 4)]);
    let rows = [0, 1, 2, 3].map(|y| (0..5).filter(|&x| pixel(&mut e, x, y) != 0).count());
    // The centres on the long edge belong to the triangle to the right.
    assert_eq!(rows, [3, 2, 1, 0]);
}

#[test]
fn drawing_stays_inside_the_clip_rectangle() {
    let mut e = engine();
    e.write(ALL, CLIP_LEFT_RIGHT, 10 << 16 | 20);
    e.write(ALL, CLIP_LOW_Y_HIGH_Y, 30 << 16 | 35);
    square(&mut e, 0, 0, 100);
    assert_eq!(e.read(FBI_PIXELS_OUT), 50);
    e.write(ALL, FASTFILL_CMD, 0);
    assert_eq!(e.read(FBI_PIXELS_OUT), 100);
}

#[test]
fn colours_change_by_their_gradients() {
    let mut e = engine();
    e.write(ALL, FBZ_COLOR_PATH, PASS_ITERATED);
    e.write(ALL, START_R, 8 << 12);
    e.write(ALL, DR_DX, 8 << 12);
    e.write(ALL, DB_DY, 16 << 12);
    square(&mut e, 0, 0, 8);
    assert_eq!([(0, 0), (3, 0), (0, 2)].map(|(x, y)| pixel(&mut e, x, y)), [1 << 11, 4 << 11, 1 << 11 | 4]);
}

/// Glide finds out 8-bit values from the sum of a dithered 4x4 square, so
/// each value needs a sum of its own.
#[test]
fn dithered_squares_tell_all_colour_values_apart() {
    let mut e = engine();
    e.write(ALL, FBZ_MODE, DRAW | 1 << 8);
    let mut sums = std::collections::HashSet::new();
    for v in 0..256 {
        e.write(ALL, COLOR1, v * 0x01_0101);
        square(&mut e, 0, 0, 4);
        let px: Vec<u16> = (0..16).map(|i| pixel(&mut e, i % 4, i / 4)).collect();
        let sum = |lo: u32, n: u32| px.iter().map(|&p| bits(p as u32, lo, n)).sum::<u32>();
        assert_eq!(sum(11, 5), sum(0, 5));
        assert!(sums.insert((0, sum(0, 5))) && sums.insert((1, sum(5, 6))), "{v:#x}");
    }
}

#[test]
fn the_depth_test_keeps_the_nearer_pixel() {
    let mut e = engine();
    let less = 1 << 5;
    e.write(ALL, ZA_COLOR, 0xffff);
    e.write(ALL, FBZ_MODE, DRAW | 1 << 10);
    e.write(ALL, FASTFILL_CMD, 0);
    e.write(ALL, FBZ_MODE, DRAW | 1 << 10 | 1 << 4 | less);
    for (z, color) in [(0x800, 0xff_0000), (0x900, 0x00ff00), (0x700, 0x0000ff)] {
        e.write(ALL, START_Z, z << 12);
        e.write(ALL, COLOR1, color);
        square(&mut e, 0, 0, 4);
    }
    assert_eq!(pixel(&mut e, 1, 1), 0x1f);
    assert_eq!(e.read(FBI_ZFUNC_FAIL), 16);
}

#[test]
fn w_makes_a_floating_point_depth() {
    let mut e = engine();
    e.write(ALL, FBZ_MODE, DRAW | 1 << 10 | 1 << 3 | 1 << 4 | 7 << 5);
    let mut depth_of = |w: f32| {
        e.write(ALL, FSTART_W, w.to_bits());
        square(&mut e, 0, 0, 2);
        e.flush();
        e.fb.get(e.buffer(2).unwrap() as usize)
    };
    assert_eq!([1.0, 0.5, 0.25, 0.375, 0.0].map(&mut depth_of), [0, 0x1000, 0x2000, 0x1800, 0xffff]);
}

#[test]
fn blending_mixes_with_what_is_there() {
    let mut e = engine();
    e.write(ALL, COLOR1, 0xffff_0000);
    square(&mut e, 0, 0, 4);
    let (src_alpha, one_minus) = (1 << 8, 5 << 12);
    e.write(ALL, ALPHA_MODE, 1 << 4 | src_alpha | one_minus);
    e.write(ALL, FBZ_COLOR_PATH, PASS_COLOR1 | 2 << 2);
    e.write(ALL, COLOR1, 0x8000_00ff);
    square(&mut e, 0, 0, 4);
    let p = pixel(&mut e, 0, 0) as u32;
    assert_eq!([bits(p, 11, 5), bits(p, 5, 6), bits(p, 0, 5)], [15, 0, 16]);
}

#[test]
fn the_chroma_key_drops_its_colour() {
    let mut e = engine();
    e.write(ALL, FBZ_MODE, DRAW | 1 << 1);
    e.write(ALL, CHROMA_KEY, 0x123456);
    for color in [0x123456, 0x123457] {
        e.write(ALL, COLOR1, color);
        square(&mut e, 0, 0, 4);
    }
    assert_eq!((e.read(FBI_CHROMA_FAIL), e.read(FBI_PIXELS_OUT)), (16, 16));
}

#[test]
fn fog_moves_the_colour_towards_the_fog_colour() {
    let mut e = engine();
    e.write(ALL, FOG_COLOR, 0xff_ffff);
    e.write(ALL, FOG_MODE, 1);
    for n in 0..32 {
        e.write(ALL, FOG_TABLE + n, 0x7f00_7f00);
    }
    square(&mut e, 0, 0, 2);
    assert_eq!(pixel(&mut e, 0, 0), 0x7bef);
}

#[test]
fn a_texture_replaces_the_colour() {
    let mut e = engine();
    e.write(ALL, FBZ_COLOR_PATH, PASS_TEXTURE);
    e.write(ALL, TEXTURE_MODE, REPLACE | 10 << 8);
    texels(&mut e, 0, [0xf800, 0x07e0]);
    e.write(ALL, DS_DX, 1 << 18);
    square(&mut e, 0, 0, 4);
    assert_eq!([0, 1, 2].map(|x| pixel(&mut e, x, 0)), [0xf800, 0x07e0, 0xf800]);
}

#[test]
fn bilinear_filtering_mixes_neighbours() {
    let mut e = engine();
    e.write(ALL, FBZ_COLOR_PATH, PASS_TEXTURE);
    e.write(ALL, TEXTURE_MODE, REPLACE | 10 << 8 | 6);
    texels(&mut e, 0, [0x0000, 0x001f]);
    // Halfway between the centres of texels 0 and 1.
    e.write(ALL, START_S, 1 << 18);
    square(&mut e, 0, 0, 2);
    assert_eq!(pixel(&mut e, 0, 0), 15);
}

#[test]
fn palette_textures_look_up_their_colours() {
    let mut e = engine();
    e.write(ALL, FBZ_COLOR_PATH, PASS_TEXTURE);
    e.write(ALL, TEXTURE_MODE, REPLACE | 5 << 8);
    e.write(ALL, NCC_TABLE + 5, 1 << 31 | 0x20 << 24 | 0xff_0000);
    texels(&mut e, 0, [0x4141, 0x4141]);
    square(&mut e, 0, 0, 2);
    assert_eq!(pixel(&mut e, 0, 0), 0xf800);
}

#[test]
fn the_second_texture_unit_feeds_the_first() {
    let mut e = engine();
    e.write(ALL, FBZ_COLOR_PATH, PASS_TEXTURE);
    e.write(CHIP_TMU1, TEXTURE_MODE, REPLACE | 10 << 8);
    // Unit 0 multiplies its input by its own texel.
    e.write(CHIP_TMU0, TEXTURE_MODE, 1 << 14 | 1 << 17 | 10 << 8);
    texels(&mut e, 0, [0x7bef; 2]);
    texels(&mut e, 1, [0xffe0; 2]);
    square(&mut e, 0, 0, 2);
    assert_eq!(pixel(&mut e, 0, 0), 0x7be0);
}

#[test]
fn a_texture_change_does_not_touch_triangles_sent_before_it() {
    let mut e = engine();
    e.write(ALL, FBZ_COLOR_PATH, PASS_TEXTURE);
    e.write(ALL, TEXTURE_MODE, REPLACE | 10 << 8);
    texels(&mut e, 0, [0xf800; 2]);
    square(&mut e, 0, 0, 2);
    texels(&mut e, 0, [0x001f; 2]);
    square(&mut e, 8, 0, 2);
    assert_eq!([0, 8].map(|x| pixel(&mut e, x, 0)), [0xf800, 0x1f]);
}

/// How Glide sizes texture memory: it writes at 2 MB, 1 MB and 0 and looks
/// whether the first survived.
#[test]
fn texture_memory_does_not_wrap_below_4_mb() {
    for tmu in 0..2 {
        let mut e = engine();
        e.write(ALL, FBZ_COLOR_PATH, PASS_TEXTURE);
        e.write(ALL, TEXTURE_MODE, REPLACE | 10 << 8);
        if tmu == 1 {
            e.write(CHIP_TMU0, TEXTURE_MODE, 0);
        }
        for (base, v) in [(0x20_0000, 0x92f5_6eb0), (0x10_0000, 0xf2a9_16b5), (0, 0xbadb_eef1u32)] {
            e.write(ALL, TEX_BASE_ADDR, base >> 3);
            e.texture_write(tmu << 19, v);
        }
        e.write(ALL, TEX_BASE_ADDR, 0x20_0000 >> 3);
        e.write(ALL, DS_DX, 1 << 18);
        square(&mut e, 0, 0, 4);
        assert_eq!([0, 1].map(|x| pixel(&mut e, x, 0)), [0x6eb0, 0x92f5]);
    }
}

#[test]
fn texture_units_report_the_board_configuration() {
    let mut e = engine();
    e.write(ALL, FBZ_COLOR_PATH, PASS_TEXTURE);
    e.write(ALL, TREX_INIT1, 1 << 18);
    square(&mut e, 0, 0, 2);
    let two_units = 1 << 6;
    assert_ne!((pixel(&mut e, 0, 0) as u32 & 0x1f) << 3 & two_units, 0);
}

#[test]
fn the_setup_unit_draws_a_strip() {
    let mut e = engine();
    e.write(ALL, FBZ_COLOR_PATH, PASS_ITERATED);
    e.write(ALL, S_SETUP_MODE, 1);
    e.write(ALL, S_GREEN, 255f32.to_bits());
    for (n, (x, y)) in [(0, 0), (8, 0), (0, 8), (8, 8)].into_iter().enumerate() {
        e.write(ALL, S_VX, (x as f32).to_bits());
        e.write(ALL, S_VY, (y as f32).to_bits());
        e.write(ALL, if n == 0 { S_BEGIN_TRI_CMD } else { S_DRAW_TRI_CMD }, 0);
    }
    assert_eq!((e.read(FBI_PIXELS_OUT), e.read(FBI_TRIANGLES_OUT)), (64, 2));
    assert_eq!(pixel(&mut e, 5, 5), 0x07e0);
}

#[test]
fn culling_follows_the_strip_winding() {
    let mut e = engine();
    let (cull, negative) = (1 << 17, 1 << 18);
    for mode in [cull, cull | negative] {
        e.write(ALL, S_SETUP_MODE, mode);
        for (n, (x, y)) in [(0, 0), (8, 0), (0, 8), (8, 8)].into_iter().enumerate() {
            e.write(ALL, S_VX, (x as f32).to_bits());
            e.write(ALL, S_VY, (y as f32).to_bits());
            e.write(ALL, if n == 0 { S_BEGIN_TRI_CMD } else { S_DRAW_TRI_CMD }, 0);
        }
    }
    assert_eq!(e.read(FBI_TRIANGLES_OUT), 2);
}

/// A command FIFO of one page at 0x300000.
fn with_fifo() -> Engine {
    let mut e = engine();
    e.write_direct(FBI_INIT7, 1 << 8);
    for (reg, v) in [
        (CMDFIFO_BASE_ADDR, 0x300 | 0x300 << 16),
        (CMDFIFO_RD_PTR, 0x30_0000),
        (CMDFIFO_AMIN, 0x30_0000 - 4),
        (CMDFIFO_AMAX, 0x30_0000 - 4),
        (CMDFIFO_DEPTH, 0),
        (CMDFIFO_HOLES, 0),
    ] {
        e.fifo_register(reg, v);
    }
    e
}

#[test]
fn packets_run_once_all_their_words_arrived_in_any_order() {
    let mut e = with_fifo();
    let set_two = 4 | (COLOR0 as u32) << 3 | 3 << 15;
    e.fifo_write(2, 0x22);
    e.fifo_write(1, 0x11);
    assert_eq!(e.read(COLOR0), 0);
    e.fifo_write(0, set_two);
    assert_eq!((e.read(COLOR0), e.read(COLOR1)), (0x11, 0x22));
    assert_eq!((e.fifo.read_pointer(), e.fifo.depth()), (0x30_000c, 0));
}

#[test]
fn a_jump_packet_wraps_the_fifo() {
    let mut e = with_fifo();
    let set = |reg: usize| 1 | (reg as u32) << 3 | 1 << 16;
    e.fifo_write(0, 0);
    e.fifo_write(1, 3 << 3 | (0x30_0000 / 4) << 6);
    e.fifo_write(0, set(COLOR0));
    e.fifo_write(1, 7);
    assert_eq!(e.read(COLOR0), 7);
}

#[test]
fn a_vertex_packet_draws_triangles() {
    let mut e = with_fifo();
    let packed_colour = 1 << 28 | 1 << 10;
    e.write(ALL, FBZ_COLOR_PATH, PASS_ITERATED);
    let mut words = vec![3 | 3 << 6 | packed_colour];
    for (x, y) in [(0f32, 0f32), (8.0, 0.0), (0.0, 8.0)] {
        words.extend([x.to_bits(), y.to_bits(), 0xff]);
    }
    for (n, w) in words.into_iter().enumerate() {
        e.fifo_write(n as u32, w);
    }
    assert_eq!(pixel(&mut e, 1, 1), 0x1f);
}

#[test]
fn a_synced_swap_holds_the_fifo_until_the_vertical_blank() {
    let mut e = with_fifo();
    for (n, w) in [1 | (SWAPBUFFER_CMD as u32) << 3 | 1 << 16, 1, 1 | (COLOR0 as u32) << 3 | 1 << 16, 9].into_iter().enumerate() {
        e.fifo_write(n as u32, w);
    }
    assert!(e.swap_waits());
    assert_eq!((e.front_index(), e.read(COLOR0)), (0, 0));
    e.vblanks += 1;
    e.try_swap(false);
    e.run_fifo();
    assert_eq!((e.front_index(), e.read(COLOR0)), (1, 9));
}

#[test]
fn frame_buffer_writes_read_back() {
    let mut e = engine();
    e.write(ALL, LFB_MODE, 1 << 4 | 1 << 6);
    e.lfb_write(3 << 9 | 5, 0x1234_5678, 0xf);
    e.lfb_write(3 << 9 | 5, 0xffff_0000, 0xc);
    assert_eq!(e.lfb_read(3 << 9 | 5), 0xffff_5678);
    assert_eq!(pixel(&mut e, 10, 3), 0x5678);
}

#[test]
fn y_can_count_from_the_bottom() {
    let mut e = engine();
    e.write_direct(FBI_INIT3, 479 << 22);
    e.write(ALL, FBZ_MODE, DRAW | 1 << 17);
    e.write(ALL, COLOR1, 0xff);
    e.write(ALL, CLIP_LOW_Y_HIGH_Y, 1 << 16 | 480);
    square(&mut e, 0, 0, 3);
    let rows: Vec<_> = (475..480).filter(|&y| pixel(&mut e, 0, y) != 0).collect();
    assert_eq!(rows, [477, 478]);
}

#[test]
fn page_fills_cover_whole_pages() {
    let mut e = engine();
    e.write(ALL, BLT_COLOR, 0xabcd);
    e.write(ALL, BLT_DST_XY, 2 << 16);
    e.write(ALL, BLT_SIZE, 1 << 16 | 511);
    e.write(ALL, BLT_COMMAND, 1 << 31 | 3);
    let at = [4095, 4096, 8191, 8192].map(|i| e.fb.get(i));
    assert_eq!(at, [0, 0xabcd, 0xabcd, 0]);
}

#[test]
fn a_screen_copy_moves_pixels() {
    let mut e = engine();
    for i in 0..4 {
        e.fb.set(i, i as u16 + 1);
    }
    let stride = 64;
    e.write(ALL, BLT_XY_STRIDES, stride | stride << 16);
    e.write(ALL, BLT_ROP, 0xcccc);
    e.write(ALL, BLT_SRC_XY, 0);
    e.write(ALL, BLT_DST_XY, 8 | 2 << 16);
    e.write(ALL, BLT_SIZE, 3);
    e.write(ALL, BLT_COMMAND, 1 << 31);
    assert_eq!([72, 73, 74, 75].map(|i| e.fb.get(i)), [1, 2, 3, 4]);
}

#[test]
fn the_picture_goes_through_the_gamma_table() {
    let mut e = engine();
    e.write(ALL, FBZ_MODE, 1 | 1 << 9);
    e.write(ALL, COLOR1, 0xff_0000);
    square(&mut e, 0, 0, 4);
    e.flush();
    let mut out = Vec::new();
    assert_eq!(e.picture(&mut out), (640, 480));
    assert_eq!(out[..5], [0xff_0000, 0xff_0000, 0xff_0000, 0xff_0000, 0]);
    e.write_clut(31 << 24 | 0x40_0000);
    e.write_clut(32 << 24 | 0x40_0000);
    e.picture(&mut out);
    assert_eq!(out[0], 0x40_0000);
}

fn random(seed: &mut u64) -> u32 {
    *seed = seed.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(0x1405_7b7e_f767_814f);
    (*seed >> 33) as u32
}

/// Sends a random texture, random modes and a random triangle.
fn random_draw(e: &mut Engine, r: &mut u64) {
    for reg in [FOG_MODE, ALPHA_MODE, CHROMA_KEY, CHROMA_RANGE, FOG_COLOR, ZA_COLOR, STIPPLE, COLOR0, COLOR1] {
        e.write(ALL, reg, random(r) << 1);
    }
    e.write(ALL, FBZ_MODE, random(r) & 0x3f_ffff & !(3 << 14 | 1 << 17) | 1 << 14 | 1);
    e.write(ALL, FBZ_COLOR_PATH, random(r) | 1 << 27);
    for tmu in [CHIP_TMU0, CHIP_TMU1] {
        e.write(tmu, TEXTURE_MODE, random(r) << 1 | 1);
        e.write(tmu, T_LOD, random(r) & 0x1f_ffff | 8 << 8);
        e.write(tmu, T_DETAIL, random(r));
    }
    for reg in START_R..=DW_DY {
        e.write(ALL, reg, random(r) >> 8);
    }
    let mut p = || (random(r) % 640, random(r) % 480);
    let v = [p(), p(), p()].map(|(x, y)| (x as i32, y as i32));
    triangle(e, v);
}

#[test]
fn sharing_rows_between_threads_draws_the_same() {
    let mut seed = 1;
    let mut e = engine();
    for i in 0..1 << 20 {
        e.tex[0].0[i] = ((i * 7) >> 3) as u8;
        e.tex[1].0[i] = ((i * 5) >> 4) as u8;
    }
    let mut one = engine();
    for t in 0..2 {
        one.tex[t].0.copy_from_slice(&e.tex[t].0[..]);
    }
    for _ in 0..200 {
        let mut again = seed;
        random_draw(&mut e, &mut seed);
        random_draw(&mut one, &mut again);
        let jobs = std::mem::take(&mut one.batch.jobs);
        let raster = Raster { fb: &one.fb, tex: [&one.tex[0].0, &one.tex[1].0] };
        jobs.iter().for_each(|j| raster.draw(j, 0..1024, &mut Counters::default()));
    }
    e.flush();
    let differ = (0..FB_SIZE / 2).filter(|&i| e.fb.get(i) != one.fb.get(i)).count();
    assert_eq!(differ, 0);
}

#[test]
fn saved_state_comes_back() {
    let mut e = engine();
    e.write(ALL, COLOR1, 0x00_ff00);
    square(&mut e, 0, 0, 4);
    e.flush();
    let mut back = snapshot::round_trip(&e);
    back.loaded();
    assert_eq!(pixel(&mut back, 1, 1), 0x07e0);
    square(&mut back, 8, 8, 4);
    assert_eq!(pixel(&mut back, 9, 9), 0x07e0);
}

/// `cargo test --release -p voodoo -- --ignored --nocapture speed` prints how
/// fast typical drawing is.
#[test]
#[ignore = "a measurement, not a check"]
fn speed() {
    for (name, texture, blend) in [("flat", false, 0), ("bilinear", true, 0), ("bilinear, blended", true, 1 << 4 | 1 << 8 | 5 << 12)] {
        let mut e = engine();
        e.write(ALL, FBZ_COLOR_PATH, if texture { PASS_TEXTURE } else { PASS_ITERATED });
        e.write(ALL, FBZ_MODE, DRAW | 1 << 8 | 1 << 10 | 1 << 3 | 1 << 4 | 7 << 5);
        e.write(ALL, TEXTURE_MODE, REPLACE | 10 << 8 | 7);
        e.write(ALL, FSTART_W, 0.5f32.to_bits());
        e.write(ALL, DS_DX, 1 << 17);
        e.write(ALL, DT_DY, 1 << 17);
        e.write(ALL, ALPHA_MODE, blend);
        let start = std::time::Instant::now();
        for _ in 0..200 {
            square(&mut e, 0, 0, 480);
        }
        e.flush();
        let pixels = 200.0 * 480.0 * 480.0;
        println!("{name}: {:.0} Mpixel/s", pixels / start.elapsed().as_secs_f64() / 1e6);
    }
}
