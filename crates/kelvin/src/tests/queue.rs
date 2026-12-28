//! Drawing that is still queued, and everything else that touches the same
//! memory.

use super::*;

/// What a card does with a copy.
fn copy(rig: &mut Rig, c: Copy2d) {
    if rig.engine.copy(&c) {
        return;
    }
    let span = |at: usize, pitch: usize| (at, at + (c.rows - 1) * pitch + c.width);
    let to = span(c.dst, c.dst_pitch);
    rig.engine.settle(&[span(c.src, c.src_pitch)], &[to]);
    let vram = rig.mem.vram();
    let rows: Vec<Vec<u8>> = (0..c.rows).map(|y| vram[c.src + y * c.src_pitch..][..c.width].to_vec()).collect();
    for (y, row) in rows.iter().enumerate() {
        vram[c.dst + y * c.dst_pitch..][..c.width].copy_from_slice(row);
    }
    rig.engine.vram_written(to.0, to.1);
}

fn at(x: usize, y: usize) -> usize {
    COLOR + y * PITCH + 4 * x
}

fn square(rig: &mut Rig, c: f32, x: f32) {
    rig.color([c; 4]);
    rig.rect([x, 0.0, x + 8.0, 8.0], 0.0, 1.0);
}

#[test]
fn copies_run_in_order_with_the_drawing() {
    on_both(0, |rig| {
        square(rig, 1.0, 0.0);
        copy(rig, Copy2d { src: at(0, 0), dst: at(16, 0), src_pitch: PITCH, dst_pitch: PITCH, width: 32, rows: 8 });
        square(rig, 0.0, 0.0);
        rig.color([0.0; 4]);
        rig.rect([16.0, 0.0, 20.0, 8.0], 0.0, 1.0);
        assert_eq!([rig.pixel(0, 0), rig.pixel(16, 0), rig.pixel(20, 7), rig.pixel(24, 0)], [0, 0, !0, 0]);
    });
}

#[test]
fn copies_onto_themselves_move_every_row() {
    for (src, dst) in [((0, 0), (3, 2)), ((3, 2), (0, 0)), ((4, 0), (0, 0)), ((0, 0), (0, 5))] {
        on_both(0, |rig| {
            rig.begin(prim::QUADS);
            for (x, y, c) in [(0.0, 0.0, 0.1), (16.0, 0.0, 0.9), (16.0, 16.0, 0.4), (0.0, 16.0, 0.7)] {
                rig.color([c, 1.0 - c, c * c, 1.0]);
                rig.vertex(x, y, 0.0);
            }
            rig.end();
            // The two renderers may round a gradient apart, a copy must not.
            let before: Vec<u32> = (0..12).flat_map(|y| (0..12).map(move |x| (x, y))).map(|(x, y)| rig.pixel(src.0 + x, src.1 + y)).collect();
            square(rig, 0.0, 40.0);
            copy(rig, Copy2d { src: at(src.0 as usize, src.1 as usize), dst: at(dst.0, dst.1), src_pitch: PITCH, dst_pitch: PITCH, width: 48, rows: 12 });
            let after: Vec<u32> = (0..12).flat_map(|y| (0..12).map(move |x| (x, y))).map(|(x, y)| rig.pixel(dst.0 as u32 + x, dst.1 as u32 + y)).collect();
            assert_eq!(before, after);
            rig.clear(0, 0);
        });
    }
}

#[test]
fn fills_run_in_order_with_the_drawing() {
    for (bpp, value, expected) in [(4, 0x1234_5678, 0x1234_5678), (2, 0xabcd, 0xabcd_abcd), (1, 0x42, 0x4242_4242)] {
        on_both(0, |rig| {
            square(rig, 1.0, 0.0);
            let fill = Fill2d { dst: at(4, 0), pitch: PITCH, width: 32 / bpp, rows: 4, bpp, value };
            if !rig.engine.fill(&fill) {
                rig.engine.settle(&[], &[(fill.dst, fill.dst + 3 * PITCH + 32)]);
                for y in 0..4 {
                    for x in 0..8 {
                        rig.mem.vram()[at(4 + x, y)..][..4].copy_from_slice(&u32::to_le_bytes(expected));
                    }
                }
            }
            rig.color([0.0; 4]);
            rig.rect([8.0, 0.0, 12.0, 8.0], 0.0, 1.0);
            assert_eq!([rig.pixel(0, 0), rig.pixel(4, 3), rig.pixel(4, 4), rig.pixel(8, 0)], [!0, expected, !0, 0]);
        });
    }
}

#[test]
fn a_surface_is_a_texture_and_a_surface_again_without_a_wait() {
    on_both(0, |rig| {
        let other = TEXTURES as u32;
        for round in 0..4 {
            // Each gets the other's pixels plus one.
            for (surface, texture) in [(other, COLOR as u32), (COLOR as u32, other)] {
                rig.m(SET_SURFACE_COLOR_OFFSET, surface);
                rig.many(SET_TEXTURE_OFFSET, &[texture, 0x0001_1229, 0x0003_0303, 1 << 30, (PITCH as u32) << 16, 0x0101_0000]);
                rig.m(SET_TEXTURE_IMAGE_RECT, SIZE << 16 | SIZE);
                rig.m(SET_SHADER_STAGE_PROGRAM, 1);
                rig.final_combiner((0x0420_0008, 0x0000_1800));
                rig.color([1.0 / 255.0; 4]);
                rig.rect([0.0, 0.0, 64.0, 64.0], 0.0, 64.0);
            }
            if rig.engine.stats().submits > 0 {
                assert_eq!(rig.engine.stats().waits, 0, "round {round}");
            }
        }
        assert_eq!(rig.pixel(5, 5) & 0xff_ffff, 0x08_0808);
    });
}

#[test]
fn reports_add_up_over_many_command_buffers() {
    on_both(0, |rig| {
        rig.clear(0, 0xffff_ff00);
        rig.m(SET_DEPTH_TEST_ENABLE, 1);
        rig.m(SET_ZPASS_PIXEL_COUNT_ENABLE, 1);
        rig.m(CLEAR_REPORT_VALUE, 1);
        for i in 0..6 {
            rig.rect([0.0, 0.0, 8.0, 8.0], 100.0, 1.0);
            rig.engine.flush();
            rig.m(GET_REPORT, 0x0100_0000 + 16 * i);
        }
        rig.engine.sync(&mut rig.mem);
        let counts: Vec<u32> = (0..6).map(|i| rig.system(16 * i + 8)).collect();
        assert_eq!(counts, [64, 128, 192, 256, 320, 384]);
    });
}

#[test]
fn only_memory_that_is_drawn_to_is_pending() {
    let mut rig = Rig::new();
    let vram = unsafe { &mut *rig.mem.vram };
    if !unsafe { rig.engine.start_metal(vram) } {
        return;
    }
    square(&mut rig, 1.0, 0.0);
    assert!(rig.engine.writes_pending(COLOR, COLOR + 16));
    assert!(!rig.engine.writes_pending(TEXTURES, TEXTURES + 0x1000));
    rig.engine.settle(&[(TEXTURES, TEXTURES + 0x1000)], &[]);
    assert_eq!(rig.engine.stats().waits, 0);
    rig.engine.settle(&[(COLOR, COLOR + 16)], &[]);
    assert!(!rig.engine.writes_pending(COLOR, COLOR + 16));
    assert_eq!(rig.mem.vram()[COLOR], 255);
}

#[test]
fn an_xbox_may_change_vertices_once_a_draw_is_queued_and_its_gpu_may_write_them() {
    let mut rig = Rig::new();
    rig.engine = Engine::new(Chip::Nv2a);
    let vram = unsafe { &mut *rig.mem.vram };
    if !unsafe { rig.engine.start_metal(vram) } {
        return;
    }
    let triangle = |x: f32| [[x, 0.0], [x + 8.0, 0.0], [x, 8.0]].map(|p: [f32; 2]| p.map(f32::to_le_bytes)).as_flattened().as_flattened().to_vec();
    let put = |rig: &mut Rig, at: usize, bytes: &[u8]| rig.mem.vram()[at..at + bytes.len()].copy_from_slice(bytes);
    let draw = |rig: &mut Rig| {
        rig.begin(prim::TRIANGLES);
        rig.m(DRAW_ARRAYS, 2 << 24);
        rig.end();
    };
    put(&mut rig, VERTICES, &triangle(0.0));
    put(&mut rig, at(0, 60), &triangle(16.0));
    rig.color([1.0; 4]);
    rig.m(SET_VERTEX_DATA_ARRAY_FORMAT, 8 << 8 | 0x22);
    rig.m(SET_VERTEX_DATA_ARRAY_OFFSET, VERTICES as u32);
    draw(&mut rig);
    put(&mut rig, VERTICES, &[0; 24]);
    assert!(rig.engine.copy(&Copy2d { src: at(0, 60), dst: VERTICES, src_pitch: 24, dst_pitch: 24, width: 24, rows: 1 }));
    draw(&mut rig);
    rig.engine.sync(&mut rig.mem);
    assert_eq!([rig.pixel(1, 1), rig.pixel(17, 1), rig.pixel(33, 1)], [!0, !0, 0]);
}

#[test]
fn arrays_and_textures_can_be_in_system_memory() {
    on_both(0, |rig| {
        let vertices = [[0.0f32, 0.0], [8.0, 0.0], [0.0, 8.0]].map(|p| p.map(f32::to_le_bytes));
        rig.mem.system[0x100..0x118].copy_from_slice(vertices.as_flattened().as_flattened());
        rig.mem.system[0x1000..0x1004].copy_from_slice(&0x8040_2010u32.to_le_bytes());
        rig.many(SET_TEXTURE_OFFSET, &[0x1000, 0x0001_122a, 0x0003_0303, 1 << 30, 4 << 16, 0x0101_0000]);
        rig.m(SET_TEXTURE_IMAGE_RECT, 1 << 16 | 1);
        rig.show_texture(1);
        rig.m(SET_VERTEX_DATA_ARRAY_FORMAT, 8 << 8 | 0x22);
        rig.m(SET_VERTEX_DATA_ARRAY_OFFSET, 1 << 31 | 0x100);
        rig.begin(prim::TRIANGLES);
        rig.m(DRAW_ARRAYS, 2 << 24);
        rig.end();
        assert_eq!(rig.pixel(1, 1), 0x8040_2010);
    });
}

#[test]
fn drawing_in_shared_memory_leaves_a_surface_that_it_does_not_use_alone() {
    let mut rig = Rig::new();
    rig.engine.note_written(std::sync::Arc::new(WrittenPages::new(VRAM)));
    let vram = unsafe { &mut *rig.mem.vram };
    if !unsafe { rig.engine.start_metal(vram) } {
        return;
    }
    let zeta = unsafe { (rig.mem.vram as *mut u32).byte_add(ZETA) };
    let words = SIZE as usize * PITCH / 4;
    rig.color([1.0; 4]);
    for round in 1..=300 {
        rig.all(0.0);
        rig.engine.flush();
        for i in 0..words {
            unsafe { zeta.add(i).write_volatile(round) };
        }
        let old = (0..words).find(|&i| unsafe { zeta.add(i).read_volatile() } != round);
        assert_eq!(old, None, "an older value came back in round {round}");
    }
    assert_eq!(rig.pixel(3, 3), u32::MAX);
}
