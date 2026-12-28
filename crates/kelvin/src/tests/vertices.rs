//! Ways to submit vertices, and what programs and the fixed function do.

use super::*;

fn triangle(rig: &mut Rig, corners: [[f32; 2]; 3]) {
    for [x, y] in corners {
        rig.vertex(x, y, 0.0);
    }
}

#[test]
fn neighbours_share_no_pixel_and_leave_no_gap() {
    on_both(0, |rig| {
        rig.m(SET_BLEND_ENABLE, 1);
        rig.many(SET_BLEND_FUNC_SFACTOR, &[1, 1]);
        rig.color([0.25, 0.0, 0.0, 0.0]);
        rig.begin(prim::TRIANGLE_FAN);
        for (x, y) in [(31.3, 29.6), (0.0, 0.0), (64.0, 0.0), (64.0, 64.0), (0.0, 64.0), (0.0, 0.0)] {
            rig.vertex(x, y, 0.0);
        }
        rig.end();
        for (x, y) in (0..SIZE).flat_map(|y| (0..SIZE).map(move |x| (x, y))) {
            assert_eq!(rig.pixel(x, y), 0x0040_0000, "at {x}, {y}");
        }
    });
}

#[test]
fn every_way_to_submit_gives_the_same_picture() {
    let points = [[2.0f32, 3.0], [60.0, 5.0], [7.0, 58.0], [50.0, 61.0]];
    let colors = [0xffff_0000u32, 0xff00_ff00, 0xff00_00ff, 0xffff_ffff];
    let submit = |rig: &mut Rig, way: u32| {
        rig.clear(0, 0);
        for (i, (p, c)) in points.iter().zip(colors).enumerate() {
            let words = [p[0].to_bits(), p[1].to_bits(), c];
            rig.put(VERTICES + 12 * i, &words);
            for (j, w) in words.iter().enumerate() {
                rig.mem.system[12 * i + 4 * j..][..4].copy_from_slice(&w.to_le_bytes());
            }
        }
        let (second, offset) = if way.is_multiple_of(2) { (0, VERTICES as u32) } else { (1 << 31, 0) };
        rig.many(SET_VERTEX_DATA_ARRAY_OFFSET, &[offset | second]);
        rig.m(SET_VERTEX_DATA_ARRAY_OFFSET + 12, (offset + 8) | second);
        rig.m(SET_VERTEX_DATA_ARRAY_FORMAT, 12 << 8 | 0x22);
        rig.m(SET_VERTEX_DATA_ARRAY_FORMAT + 12, 12 << 8 | 0x40);
        rig.begin(prim::TRIANGLE_STRIP);
        match way {
            0 | 1 => rig.m(DRAW_ARRAYS, 3 << 24),
            2 | 3 => rig.fixed(ARRAY_ELEMENT16, &[0x0001_0000, 0x0003_0002]),
            4 => rig.fixed(ARRAY_ELEMENT32, &[0, 1, 2, 3]),
            5 => rig.fixed(DRAW_ARRAYS, &[0, 0x0200_0001]),
            6 => {
                let words: Vec<u32> = points.iter().zip(colors).flat_map(|(p, c)| [p[0].to_bits(), p[1].to_bits(), c]).collect();
                rig.fixed(INLINE_ARRAY, &words);
            }
            _ => {
                for (p, c) in points.iter().zip(colors) {
                    rig.m(SET_DIFFUSE_COLOR4UB, c.swap_bytes().rotate_right(8));
                    rig.f(SET_VERTEX_DATA2F, p);
                }
            }
        }
        rig.end();
        rig.engine.sync(&mut rig.mem);
        rig.mem.vram()[COLOR..COLOR + 64 * PITCH].to_vec()
    };
    on_both(1, |rig| {
        let first = submit(rig, 0);
        assert!(rig.covered() > 1000);
        for way in 1..8 {
            assert!(submit(rig, way) == first, "way {way}");
        }
    });
}

#[test]
fn an_inline_vertex_can_be_repeated_by_method_1828() {
    on_both(1, |rig| {
        let vertex = |x: f32, y: f32| [x.to_bits(), y.to_bits(), 0xffff_8040];
        rig.m(SET_VERTEX_DATA_ARRAY_FORMAT, 0x22);
        rig.m(SET_VERTEX_DATA_ARRAY_FORMAT + 12, 0x40);
        rig.begin(prim::TRIANGLES);
        rig.fixed(INLINE_ARRAY, &[vertex(0.0, 0.0), vertex(32.0, 0.0), vertex(32.0, 32.0)].concat());
        rig.m(IDX_UNK1828, 0);
        rig.fixed(INLINE_ARRAY, &[vertex(0.0, 32.0), vertex(0.0, 0.0)].concat());
        rig.end();
        assert_eq!(rig.covered(), 32 * 32);
        assert_eq!(rig.engine.stats().vertices, 6);
        assert_eq!(rig.engine.stats().ignored, 0);
    });
}

#[test]
fn method_1828_counts_back_over_the_vertices_that_were_sent() {
    on_both(1, |rig| {
        let zigzag = |i: u32| [(i / 2 * 32) as f32, (i % 2 * 32) as f32].map(f32::to_bits);
        rig.m(SET_VERTEX_DATA_ARRAY_FORMAT, 0x22);
        rig.begin(prim::TRIANGLES);
        rig.fixed(INLINE_ARRAY, &[zigzag(0), zigzag(1), zigzag(2)].concat());
        for (i, shared) in [(3, [0, 1]), (4, [1, 0]), (5, [0, 1])] {
            for back in shared {
                rig.m(IDX_UNK1828, back);
            }
            rig.fixed(INLINE_ARRAY, &zigzag(i));
        }
        rig.end();
        assert_eq!(rig.covered(), 64 * 32);
        assert_eq!(rig.engine.stats().vertices, 12);
        assert_eq!(rig.engine.stats().ignored, 0);
    });
}

#[test]
fn method_1828_is_counted_where_its_meaning_is_unknown() {
    let mut rig = Rig::new();
    let ignored = |rig: &Rig| (rig.engine.stats().ignored, rig.engine.stats().last_ignored);
    rig.m(SET_VERTEX_DATA_ARRAY_FORMAT, 0x22);
    rig.begin(prim::TRIANGLES);
    rig.m(IDX_UNK1828, 0);
    assert_eq!(ignored(&rig), (1, Some((IDX_UNK1828, 0))));
    rig.fixed(INLINE_ARRAY, &[0; 6]);
    rig.m(IDX_UNK1828, 3);
    assert_eq!(ignored(&rig), (2, Some((IDX_UNK1828, 3))));
    rig.end();
    rig.begin(prim::TRIANGLES);
    rig.fixed(ARRAY_ELEMENT32, &[0, 1, 2]);
    rig.m(IDX_UNK1828, 0);
    assert_eq!(ignored(&rig), (3, Some((IDX_UNK1828, 0))));
    rig.end();
}

#[test]
fn an_attribute_that_starts_late_keeps_its_old_value_before() {
    on_both(1, |rig| {
        rig.color([1.0, 0.0, 0.0, 1.0]);
        rig.m(SET_SHADE_MODE, 0x1d00);
        rig.begin(prim::TRIANGLES);
        triangle(rig, [[0.0, 0.0], [8.0, 0.0], [0.0, 8.0]]);
        rig.color([0.0, 1.0, 0.0, 1.0]);
        triangle(rig, [[32.0, 0.0], [40.0, 0.0], [32.0, 8.0]]);
        rig.end();
        assert_eq!([rig.pixel(1, 1), rig.pixel(33, 1)], [0xffff_0000, 0xff00_ff00]);
    });
}

#[test]
fn flat_shading_takes_the_provoking_vertex() {
    on_both(0, |rig| {
        rig.m(SET_SHADE_MODE, 0x1d00);
        for (first, y) in [(0, 0.0), (1, 32.0)] {
            rig.m(SET_FLAT_SHADE_OP, first);
            rig.begin(prim::TRIANGLES);
            for (c, x, dy) in [(1.0, 0.0, 0.0), (0.0, 16.0, 0.0), (0.2, 0.0, 16.0)] {
                rig.color([c, c, c, c]);
                rig.vertex(x, y + dy, 0.0);
            }
            rig.end();
        }
        assert_eq!([rig.pixel(2, 2), rig.pixel(2, 34)], [0x3333_3333, 0xffff_ffff]);
    });
}

#[test]
fn culling_follows_the_winding() {
    on_both(0, |rig| {
        rig.color([1.0; 4]);
        rig.m(SET_CULL_FACE_ENABLE, 1);
        rig.many(SET_CULL_FACE, &[0x405, 0x900]);
        rig.begin(prim::TRIANGLES);
        // Clockwise as seen on the screen, then the other way.
        triangle(rig, [[0.0, 0.0], [8.0, 0.0], [0.0, 8.0]]);
        triangle(rig, [[32.0, 0.0], [32.0, 8.0], [40.0, 0.0]]);
        rig.end();
        assert_eq!([rig.pixel(1, 1), rig.pixel(33, 1)], [!0, 0]);
    });
}

#[test]
fn lines_and_points_have_their_width() {
    on_both(0, |rig| {
        rig.color([1.0; 4]);
        rig.begin(prim::LINES);
        triangle(rig, [[4.5, 10.5], [20.5, 10.5], [40.5, 4.5]]);
        rig.vertex(40.5, 24.5, 0.0);
        rig.end();
        assert_eq!(rig.covered(), 36);
        rig.m(SET_POINT_SIZE, 5 * 8);
        rig.begin(prim::POINTS);
        rig.vertex(50.5, 50.5, 0.0);
        rig.end();
        assert_eq!(rig.covered(), 36 + 25);
        assert_eq!([rig.pixel(48, 48), rig.pixel(47, 48)], [!0, 0]);
    });
}

#[test]
fn a_polygon_drawn_as_lines_shows_only_its_outline() {
    on_both(0, |rig| {
        rig.color([1.0; 4]);
        rig.many(SET_FRONT_POLYGON_MODE, &[0x1b01, 0x1b01]);
        rig.rect([8.5, 8.5, 40.5, 40.5], 0.0, 1.0);
        assert_eq!([rig.pixel(20, 8), rig.pixel(20, 20), rig.pixel(8, 30)], [!0, 0, !0]);
    });
}

#[test]
fn a_triangle_that_reaches_behind_the_eye_is_cut() {
    on_both(1, |rig| {
        // The third corner is behind the eye: the visible part goes to
        // infinity on the other side of the first two.
        rig.color([1.0; 4]);
        rig.begin(prim::TRIANGLES);
        for [x, y, w] in [[0.0f32, 32.0, 1.0], [64.0, 32.0, 1.0], [32.0, 48.0, -1.0]] {
            rig.f(SET_VERTEX4F, &[x, y, 0.0, w]);
        }
        rig.end();
        assert_eq!([rig.pixel(32, 20), rig.pixel(32, 40)], [!0, 0]);
    });
}

#[test]
fn programs_read_constants_through_the_address_register() {
    on_both(0, |rig| {
        let mut relative = op((1, 0), S::C(10), S::R(0), S::R(0), (3, XYZW), (0, 0));
        relative[3] |= 2;
        rig.program(vec![
            op((13, 0), S::V(3), S::R(0), S::R(0), (0, 0), (0, 0)),
            op((1, 0), S::V(0), S::R(0), S::R(0), (0, XYZW), (0, 0)),
            relative,
        ]);
        rig.m(SET_TRANSFORM_CONSTANT_LOAD, 12);
        rig.f(SET_TRANSFORM_CONSTANT, &[1.0, 0.0, 1.0, 0.0]);
        rig.color([2.0, 0.0, 0.0, 0.0]);
        rig.all(0.0);
        assert_eq!(rig.pixel(5, 5), 0x00ff_00ff);
    });
}

#[test]
fn an_unwritten_component_of_a_color_stays_at_its_default() {
    on_both(0, |rig| {
        rig.program(vec![
            op((1, 0), S::V(0), S::R(0), S::R(0), (0, XYZW), (0, 0)),
            op((1, 0), S::V(3), S::R(0), S::R(0), (3, X | Z), (0, 0)),
        ]);
        rig.color([1.0, 1.0, 1.0, 0.5]);
        rig.all(0.0);
        assert_eq!(rig.pixel(5, 5), 0xffff_00ff);
        let _ = (Y, W);
    });
}

const IDENTITY: [f32; 16] = [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0];

fn fixed_function(rig: &mut Rig) {
    rig.m(SET_TRANSFORM_EXECUTION_MODE, 0);
    for at in [SET_COMPOSITE_MATRIX, SET_MODEL_VIEW_MATRIX, SET_INVERSE_MODEL_VIEW_MATRIX, SET_TEXTURE_MATRIX] {
        rig.f(at, &IDENTITY);
    }
}

#[test]
fn an_infinite_light_shades_by_the_angle() {
    on_both(1, |rig| {
        fixed_function(rig);
        rig.m(SET_LIGHTING_ENABLE, 1);
        rig.m(SET_LIGHT_ENABLE_MASK, 1);
        rig.m(SET_LIGHT_CONTROL, 1);
        rig.f(SET_LIGHT + 0x0c, &[1.0, 0.5, 0.0]);
        rig.f(SET_LIGHT + 0x34, &[0.0, 0.0, 2.0]);
        rig.f(SET_SCENE_AMBIENT_COLOR, &[0.0, 0.0, 0.25]);
        rig.f(SET_MATERIAL_ALPHA, &[1.0]);
        rig.f(SET_NORMAL3F, &[0.6, 0.0, 0.8]);
        rig.all(0.0);
        assert!(near(rig.pixel(9, 9), 0xffcc_6640), "{:#x}", rig.pixel(9, 9));
    });
}

#[test]
fn the_back_of_a_polygon_has_its_own_light() {
    on_both(1, |rig| {
        fixed_function(rig);
        rig.m(SET_LIGHTING_ENABLE, 1);
        rig.m(SET_TWO_SIDED_LIGHT_EN, 1);
        rig.m(SET_FRONT_FACE, 0x900);
        rig.f(SET_SCENE_AMBIENT_COLOR, &[1.0, 0.0, 0.0]);
        rig.f(SET_BACK_SCENE_AMBIENT_COLOR, &[0.0, 1.0, 0.0]);
        rig.begin(prim::TRIANGLES);
        triangle(rig, [[0.0, 0.0], [8.0, 0.0], [0.0, 8.0]]);
        triangle(rig, [[32.0, 0.0], [32.0, 8.0], [40.0, 0.0]]);
        rig.end();
        assert_eq!([rig.pixel(1, 1), rig.pixel(33, 1)], [0x00ff_0000, 0x0000_ff00]);
    });
}

#[test]
fn skinning_blends_the_matrices_by_weight() {
    on_both(0, |rig| {
        fixed_function(rig);
        rig.m(SET_SKIN_MODE, 1);
        let mut moved = IDENTITY;
        moved[3] = 32.0;
        rig.f(SET_MODEL_VIEW_MATRIX + 64, &moved);
        rig.f(SET_WEIGHT1F, &[0.5]);
        rig.color([1.0; 4]);
        rig.rect([0.0, 0.0, 8.0, 8.0], 0.0, 1.0);
        assert_eq!([rig.pixel(15, 4), rig.pixel(16, 4), rig.pixel(23, 4), rig.pixel(24, 4)], [0, !0, !0, 0]);
    });
}

#[test]
fn linear_fog_mixes_by_distance() {
    on_both(1, |rig| {
        fixed_function(rig);
        rig.m(SET_FOG_ENABLE, 1);
        rig.m(SET_FOG_MODE, 0x2601);
        rig.m(SET_FOG_GEN_MODE, 6);
        rig.f(SET_FOG_PARAMS, &[2.0, -0.01, 0.0]);
        rig.m(SET_FOG_COLOR, 0x0000_00ff);
        // Fog color where the fog factor is zero, white elsewhere.
        rig.final_combiner((0x1320_0300, 0x0000_2000));
        rig.f(SET_FOG_COORD, &[25.0]);
        rig.all(0.0);
        assert!(near(rig.pixel(3, 3), 0xffff_bfbf), "{:#x}", rig.pixel(3, 3));
    });
}

#[test]
fn point_parameters_shrink_points_with_distance() {
    on_both(0, |rig| {
        fixed_function(rig);
        rig.color([1.0; 4]);
        rig.m(SET_POINT_PARAMS_ENABLE, 1);
        rig.f(SET_POINT_PARAMS, &[0.0, 0.0, 1.0 / 1024.0, 8.0, 8.0, 8.0, 0.0, 0.0]);
        rig.begin(prim::POINTS);
        rig.f(SET_VERTEX4F, &[32.0, 0.0, 0.0, 1.0]);
        rig.end();
        assert_eq!(rig.covered(), 8 * 4);
    });
}
