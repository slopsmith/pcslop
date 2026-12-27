//! Random 2D operations between 3D draws, run from the ring by each of the
//! 2D engine's ways to draw, which must leave the same bytes everywhere.

use super::*;
use crate::engine::Blitter;

/// Where system memory starts in the card's address space, on the bus at 0.
const SYSTEM: u32 = 0xe000_0000;
const RING: u32 = 0x8_0000;
/// The surfaces lie below this in VRAM and, with the ring after them, in system memory.
const AREA: usize = 0x8_0000;
const TAIL: usize = 0x2000;

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u32 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) as u32
    }

    fn below(&mut self, n: u32) -> u32 {
        self.next() % n
    }

    fn one_in(&mut self, n: u32) -> bool {
        self.below(n) == 0
    }

    fn pick(&mut self, from: &[u32]) -> u32 {
        from[self.below(from.len() as u32) as usize]
    }

    fn word(&mut self) -> u32 {
        self.next() << 16 ^ self.next()
    }
}

/// A card whose ring is in system memory, set up to draw textured quads
/// that blend into `COLOUR` from `TEXTURE`.
fn card(chip: Chip, blitter: Blitter, seed: u64) -> Option<Gpu> {
    let mut g = if chip == Chip::R300 { Gpu::new() } else { Gpu::r500() };
    if !g.r.use_metal() {
        return None;
    }
    g.r.engine.blitter = blitter;
    let mut rng = Lcg(seed);
    let size = g.r.vram_size();
    for i in (0..AREA).chain(size - TAIL..size).step_by(4) {
        g.put(i, rng.word());
    }
    (0..AREA).for_each(|i| g.ram.0[i] = rng.next() as u8);
    if chip == Chip::R300 {
        g.w(MC_AGP_LOCATION, 0xe00f_e000);
        g.w(AGP_BASE, 0);
        against_metal::texture(&mut g, 12, 32, 0, 0, &[]);
    } else {
        for (index, v) in [(5, 0xe00f_e000), (6, 0)] {
            g.w(0x70, index | 1 << 23);
            g.w(0x74, v);
        }
        g.w(RB3D_COLORPITCH0, PITCH as u32 | 6 << 21);
        g.w(US_OUT_FMT_0, 0x1b00);
        r500::texture(&mut g);
        g.w(TX_FORMAT0_0, 31 | 31 << 11);
        g.program(&[r500::sample(1, false), r500::emit(1)]);
    }
    g.w(RB3D_BLENDCNTL, 1 | 33 << 16 | 33 << 24);
    g.w(CP_RB_BASE, SYSTEM + RING);
    g.w(CP_RB_CNTL, 15);
    g.w(CP_RB_RPTR_ADDR, SYSTEM + RING - 4);
    g.w(CP_CSQ_CNTL, 0x4000_0000);
    Some(g)
}

/// Runs type-0 packets for `writes` from the ring.
fn run(g: &mut Gpu, writes: &[(u32, u32)]) {
    let start = g.r.reg(CP_RB_WPTR);
    let mut at = start;
    for d in writes.iter().flat_map(|&(reg, v)| [reg >> 2, v]) {
        let a = (RING + 4 * at) as usize;
        g.ram.0[a..a + 4].copy_from_slice(&d.to_le_bytes());
        at = (at + 1) % (1 << 16);
    }
    g.w(CP_RB_WPTR, at);
}

fn surface(rng: &mut Lcg, vram: u32) -> u32 {
    let base = match rng.below(8) {
        0 => SYSTEM + 0x400 * rng.below(0x80),
        1 => VRAM + (vram - TAIL as u32),
        2 | 3 => VRAM + TEXTURE,
        4 => VRAM + 0x400 * rng.below(0x100),
        _ => VRAM + COLOUR,
    };
    rng.pick(&[2, 4, 4, 4, 8]) << 22 | base >> 10
}

fn operation(rng: &mut Lcg, vram: u32, out: &mut Vec<(u32, u32)>) {
    let datatype = rng.pick(&[2, 4, 6, 6, 6]);
    let brush = rng.pick(&[0, 1, 10, 13, 13, 13, 15]);
    let rop = match rng.below(8) {
        0..=3 => 0xcc,
        4 => 0xf0,
        _ => rng.below(256),
    };
    let (source_type, source) = match rng.below(8) {
        0 => (3, 3),
        1 => (rng.below(2), rng.pick(&[3, 4])),
        _ => (3, 2),
    };
    let clip = rng.one_in(4);
    let gmc = 3 | (clip as u32) << 3 | brush << 4 | datatype << 8 | source_type << 12 | rng.below(2) << 14 | rop << 16 | source << 24;
    out.push((DP_GUI_MASTER_CNTL, gmc | GMC_WR_MSK_DIS | GMC_CLR_CMP_CNTL_DIS));
    out.push((SRC_PITCH_OFFSET, surface(rng, vram)));
    out.push((DST_PITCH_OFFSET, surface(rng, vram)));
    if rng.one_in(12) {
        out.push((DST_OFFSET, VRAM + COLOUR + rng.below(64)));
    }
    if clip {
        out.push((SC_TOP_LEFT, rng.below(32) << 16 | rng.below(32)));
        out.push((SC_BOTTOM_RIGHT, (16 + rng.below(48)) << 16 | (16 + rng.below(48))));
    }
    if rng.one_in(4) {
        out.push((DP_WRITE_MASK, rng.word()));
    }
    if rng.one_in(4) {
        out.push((CLR_CMP_CNTL, rng.below(3) << 24 | rng.pick(&[0, 1, 4, 5]) << 8 | rng.pick(&[0, 1, 4, 4, 5])));
        out.push((CLR_CMP_MASK, rng.pick(&[u32::MAX, 1, 0x0101_0101])));
        out.push((CLR_CMP_CLR_SRC, rng.word()));
        out.push((CLR_CMP_CLR_DST, rng.word()));
    }
    out.push((DP_SRC_ENDIAN, if rng.one_in(4) { rng.below(4) } else { 0 }));
    for reg in [DP_BRUSH_FRGD_CLR, DP_BRUSH_BKGD_CLR, DP_SRC_FRGD_CLR, DP_SRC_BKGD_CLR, BRUSH_Y_X] {
        out.push((reg, rng.word()));
    }
    if brush < 13 {
        out.extend((0..64).map(|i| (BRUSH_DATA0 + 4 * i, rng.word())));
    }
    out.push((DP_CNTL, rng.pick(&[3, 3, 3, 0, 1, 2])));
    let at = |rng: &mut Lcg| ((rng.below(70) as i32 - 6) as u32 & 0xffff) << 16 | (rng.below(70) as i32 - 6) as u32 & 0xffff;
    out.push((SRC_Y_X, at(rng)));
    out.push((DST_Y_X, at(rng)));
    let most = if source == 2 { 64 } else { 20 };
    out.push((DST_HEIGHT_WIDTH, (1 + rng.below(most)) << 16 | (1 + rng.below(most))));
    if source != 2 {
        out.extend((0..rng.below(120)).map(|_| (HOST_DATA0, rng.word())));
        out.push((HOST_DATA_LAST, rng.word()));
    }
}

fn draw(g: &mut Gpu, chip: Chip, rng: &mut Lcg) {
    let (x, y) = (rng.below(48) as f32, rng.below(48) as f32);
    let (w, h) = (1.0 + rng.below(40) as f32, 1.0 + rng.below(40) as f32);
    if chip == Chip::R300 {
        against_metal::draw_uv(g, [(x, y, 0.0, 0.0), (x + w, y, 1.0, 0.0), (x + w, y + h, 1.0, 1.0), (x, y + h, 0.0, 1.0)]);
    } else {
        let c = |i: f32, j: f32| v(x + i * w, y + j * h, [i, j, 0.0, 1.0]);
        g.draw(13, &[c(0.0, 0.0), c(1.0, 0.0), c(1.0, 1.0), c(0.0, 1.0)]);
    }
}

/// Runs the operations `seed` picks and returns every surface's bytes, and
/// how many operations Metal ran.
fn scene(chip: Chip, blitter: Blitter, seed: u64) -> Option<(Vec<u8>, u64)> {
    let mut g = card(chip, blitter, seed)?;
    let mut rng = Lcg(seed ^ 0x5eed);
    let size = g.r.vram_size();
    for _ in 0..12 {
        for _ in 0..rng.below(4) {
            draw(&mut g, chip, &mut rng);
        }
        let mut writes = Vec::new();
        for _ in 0..1 + rng.below(8) {
            operation(&mut rng, size as u32, &mut writes);
        }
        run(&mut g, &writes);
    }
    g.r.gpu_sync();
    let mut bytes = g.r.vram()[..AREA].to_vec();
    bytes.extend(&g.r.vram()[size - TAIL..]);
    bytes.extend(&g.ram.0[..AREA - 4]);
    Some((bytes, g.r.engine.metal_ops()))
}

fn every_way_agrees(chip: Chip, seeds: std::ops::Range<u64>) {
    let mut on_metal = [0; 3];
    for seed in seeds {
        let Some((want, _)) = scene(chip, Blitter::Pixels, seed) else { return };
        for (i, blitter) in [Blitter::Cpu, Blitter::Metal, Blitter::Auto].into_iter().enumerate() {
            let (got, ops) = scene(chip, blitter, seed).unwrap();
            on_metal[i] += ops;
            let differ = want.iter().zip(&got).filter(|(a, b)| a != b).count();
            let first = want.iter().zip(&got).position(|(a, b)| a != b);
            assert_eq!(differ, 0, "{chip:?} {blitter:?} seed {seed}: first at {first:x?}");
        }
    }
    assert!(on_metal[0] == 0 && on_metal[1] > on_metal[2] && on_metal[2] > 0, "Metal ran {on_metal:?} operations");
}

#[test]
fn random_operations_between_draws_match_on_the_r300() {
    every_way_agrees(Chip::R300, 0..40);
}

#[test]
fn random_operations_between_draws_match_on_the_rv530() {
    every_way_agrees(Chip::Rv530, 100..140);
}

fn copy(g: &mut Gpu, src: u32, dst: u32, size: u32) {
    let surface = |a: u32| 4 << 22 | a >> 10;
    let gmc = 3 | 15 << 4 | 6 << 8 | 3 << 12 | 0xcc << 16 | 2 << 24 | GMC_WR_MSK_DIS | GMC_CLR_CMP_CNTL_DIS;
    run(
        g,
        &[
            (DP_GUI_MASTER_CNTL, gmc),
            (SRC_PITCH_OFFSET, surface(src)),
            (DST_PITCH_OFFSET, surface(dst)),
            (SRC_Y_X, 0),
            (DST_Y_X, 0),
            (DST_HEIGHT_WIDTH, size << 16 | size),
        ],
    );
}

#[test]
fn uploads_into_a_texture_that_queued_draws_sample_do_not_wait() {
    for chip in [Chip::R300, Chip::Rv530] {
        let Some(mut g) = card(chip, Blitter::Auto, 1) else { return };
        for _ in 0..4 {
            draw(&mut g, chip, &mut Lcg(3));
            copy(&mut g, SYSTEM, VRAM + TEXTURE, 32);
        }
        assert_eq!(g.r.metal_stats().unwrap().2, 0, "{chip:?} waited for Metal");
        assert!(g.r.engine.metal_ops() > 0, "{chip:?} never used Metal");
    }
}

#[test]
fn a_copy_away_from_queued_draws_runs_at_once_on_the_cpu() {
    let Some(mut g) = card(Chip::R300, Blitter::Auto, 1) else { return };
    draw(&mut g, Chip::R300, &mut Lcg(3));
    copy(&mut g, VRAM + 0x6_0000, VRAM + 0x7_0000, 32);
    assert_eq!(g.r.vram()[0x6_0000..0x6_0080], g.r.vram()[0x7_0000..0x7_0080]);
    assert_eq!((g.r.engine.metal_ops(), g.r.metal_stats().unwrap().2), (0, 0));
}

#[test]
fn a_blit_on_metal_shows_as_a_pending_write_until_it_is_done() {
    let Some(mut g) = card(Chip::R300, Blitter::Metal, 1) else { return };
    copy(&mut g, VRAM + 0x6_0000, VRAM + 0x7_0000, 32);
    let m = g.r.metal.as_mut().unwrap();
    assert!(!m.writes_pending(0x6_0000, 0x6_2000), "the source counts as written");
    g.r.gpu_sync();
    assert!(!g.r.metal.as_mut().unwrap().writes_pending(0x7_0000, 0x7_2000));
    assert_eq!(g.r.vram()[0x6_0000..0x6_0080], g.r.vram()[0x7_0000..0x7_0080]);
}

#[test]
fn an_index_buffer_that_a_queued_blit_writes_is_read_after_it() {
    let Some(mut g) = card(Chip::R300, Blitter::Metal, 1) else { return };
    let want = g.r.vram()[0x6_0000..0x6_0010].to_vec();
    copy(&mut g, VRAM + 0x6_0000, VRAM + 0x7_0000, 32);
    let got = g.r.mc_read_dwords(&mut g.ram, VRAM + 0x7_0000, 4);
    assert_eq!(got.iter().flat_map(|d| d.to_le_bytes()).collect::<Vec<_>>(), want);
}

#[test]
fn a_blit_into_the_gart_table_takes_effect_for_the_next_blit() {
    let (table, window) = (0x6_0000, 0x4000_0000u32);
    let Some(mut g) = card(Chip::Rv530, Blitter::Metal, 1) else { return };
    for (index, v) in [(0x13, VRAM + table), (0x14, window), (0x16, window + 0xfff), (0x10, 1)] {
        g.w(0x30, index);
        g.w(0x34, v);
    }
    g.put(table as usize, 0x100);
    g.ram.0[0x2_0000..0x2_0004].copy_from_slice(&0x200u32.to_le_bytes());
    copy(&mut g, SYSTEM + 0x2_0000, VRAM + table, 1);
    copy(&mut g, window, VRAM + 0x7_0000, 1);
    g.r.gpu_sync();
    assert_eq!(g.r.vram()[0x7_0000..0x7_0004], g.ram.0[0x2_0000..0x2_0004]);
}

#[test]
fn fills_in_system_memory_keep_the_pixels_past_the_pitch_in_the_last_row() {
    let Some(mut g) = card(Chip::R300, Blitter::Cpu, 1) else { return };
    let gmc = 3 | 13 << 4 | 6 << 8 | 3 << 12 | 0xf0 << 16 | GMC_WR_MSK_DIS | GMC_CLR_CMP_CNTL_DIS;
    run(
        &mut g,
        &[
            (DP_GUI_MASTER_CNTL, gmc),
            (DST_PITCH_OFFSET, 4 << 22 | (SYSTEM + 0x2_0000) >> 10),
            (DP_BRUSH_FRGD_CLR, 0x1234_5678),
            (DST_Y_X, 56),
            (DST_HEIGHT_WIDTH, 2 << 16 | 16),
        ],
    );
    for row in [0x2_0000 + 224, 0x2_0100 + 224] {
        assert_eq!(g.ram.0[row..row + 64], 0x1234_5678u32.to_le_bytes().repeat(16));
    }
}

#[test]
fn a_reset_keeps_the_way_to_draw() {
    let Some(mut g) = card(Chip::Rv530, Blitter::Metal, 1) else { return };
    g.r.reset();
    assert_eq!(g.r.engine.blitter, Blitter::Metal);
}
