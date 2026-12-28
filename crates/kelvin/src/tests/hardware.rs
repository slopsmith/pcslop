//! What pictures from real hardware show and no document says.

use super::*;

#[test]
fn a_quad_is_cut_from_its_first_to_its_third_corner() {
    on_both(1, |rig| {
        rig.begin(prim::QUADS);
        for (x, y, c) in [(0.0, 0.0, 1.0), (32.0, 0.0, 0.0), (32.0, 32.0, 1.0), (0.0, 32.0, 0.0)] {
            rig.color([c; 4]);
            rig.vertex(x, y, 0.0);
        }
        rig.end();
        assert!(near(rig.pixel(16, 16), !0), "{:#x}", rig.pixel(16, 16));
        assert!(rig.pixel(28, 4) & 255 < 70);
    });
}

#[test]
fn a_flat_quad_has_the_color_of_its_last_corner() {
    on_both(0, |rig| {
        rig.m(SET_SHADE_MODE, 0x1d00);
        rig.begin(prim::QUADS);
        for (x, y, c) in [(0.0, 0.0, 0.0), (32.0, 0.0, 0.0), (32.0, 32.0, 0.0), (0.0, 32.0, 1.0)] {
            rig.color([c; 4]);
            rig.vertex(x, y, 0.0);
        }
        rig.end();
        assert_eq!(rig.covered(), 32 * 32);
    });
}

#[test]
fn a_value_that_does_not_exist_leaves_the_last_one() {
    on_both(0, |rig| {
        rig.clear(0, 100 << 8);
        rig.color([1.0; 4]);
        rig.m(SET_DEPTH_TEST_ENABLE, 1);
        rig.m(SET_DEPTH_FUNC, 0x201);
        rig.m(SET_DEPTH_FUNC, 0x7);
        rig.rect([0.0, 0.0, 8.0, 8.0], 200.0, 1.0);
        rig.rect([8.0, 0.0, 16.0, 8.0], 50.0, 1.0);
        assert_eq!([rig.pixel(1, 1), rig.pixel(9, 1)], [0, !0]);
    });
}

#[test]
fn a_stipple_makes_holes_in_polygons_only() {
    on_both(0, |rig| {
        rig.color([1.0; 4]);
        rig.m(SET_STIPPLE_ENABLE, 1);
        rig.m(SET_STIPPLE_PATTERN + 4 * 31, 0x0000_0180);
        rig.all(0.0);
        assert_eq!([rig.pixel(0, 0), rig.pixel(15, 0), rig.pixel(47, 32), rig.pixel(1, 0)], [!0, !0, !0, 0]);
        assert_eq!(rig.covered(), 8);
        rig.begin(prim::LINES);
        rig.vertex(0.0, 10.5, 0.0);
        rig.vertex(32.0, 10.5, 0.0);
        rig.end();
        assert!(rig.covered() > 8 + 30);
    });
}

fn four_samples(rig: &mut Rig) {
    rig.many(SET_SURFACE_CLIP_HORIZONTAL, &[32 << 16, 32 << 16, 0x2128]);
}

#[test]
fn a_mask_names_the_samples_of_each_pixel_in_a_block() {
    on_both(0, |rig| {
        four_samples(rig);
        rig.color([1.0; 4]);
        rig.m(SET_ANTI_ALIASING_CONTROL, 0xfff0_0000);
        rig.rect([0.0, 0.0, 2.0, 2.0], 0.0, 1.0);
        assert_eq!([rig.pixel(0, 0), rig.pixel(1, 1), rig.pixel(2, 0), rig.pixel(0, 2)], [0, 0, !0, !0]);
        assert_eq!(rig.covered(), 12);
    });
}

#[test]
fn alpha_can_choose_how_many_samples_are_written() {
    for (alpha, samples) in [(0.0, 0), (0.5, 128), (1.0, 256)] {
        on_both(0, |rig| {
            four_samples(rig);
            rig.color([1.0, 1.0, 1.0, alpha]);
            rig.m(SET_ANTI_ALIASING_CONTROL, 0xffff_0010);
            rig.rect([0.0, 0.0, 8.0, 8.0], 0.0, 1.0);
            assert_eq!(rig.covered(), samples);
        });
    }
}

#[test]
fn padding_bits_are_written_with_any_channel() {
    on_both(0, |rig| {
        rig.m(SET_SURFACE_FORMAT, 0x122);
        rig.m(SET_COLOR_MASK, 0x0000_0100);
        rig.color([1.0; 4]);
        rig.all(0.0);
        assert_eq!(rig.pixel(3, 3), 0x83e0_83e0);
    });
}

#[test]
fn colors_ignore_the_distance_without_perspective() {
    for (control, middle) in [(1 << 20, 64), (0, 128)] {
        on_both(1, |rig| {
            rig.m(SET_CONTROL0, control);
            rig.begin(prim::QUADS);
            for (x, y, w, c) in [(0.0, 0.0, 1.0, 0.0), (64.0, 0.0, 3.0, 1.0), (64.0, 64.0, 3.0, 1.0), (0.0, 64.0, 1.0, 0.0)] {
                rig.color([c; 4]);
                rig.f(SET_VERTEX4F, &[x, y, 0.0, w]);
            }
            rig.end();
            let blue = rig.pixel(32, 32) & 255;
            assert!(blue.abs_diff(middle) <= 3, "{blue}");
        });
    }
}

#[test]
fn an_attribute_from_an_array_stays_for_the_next_draw() {
    on_both(0, |rig| {
        rig.m(SET_VERTEX_DATA_ARRAY_FORMAT, 8 << 8 | 0x22);
        rig.m(SET_VERTEX_DATA_ARRAY_FORMAT + 4 * 3, 4 << 8 | 0x40);
        rig.begin(prim::TRIANGLES);
        let words = [(0.0f32, 0.0f32, 0u32), (8.0, 0.0, 0), (0.0, 8.0, 0xff20_4060)].map(|(x, y, c)| [x.to_bits(), y.to_bits(), c]);
        rig.fixed(INLINE_ARRAY, words.as_flattened());
        rig.end();
        rig.m(SET_VERTEX_DATA_ARRAY_FORMAT, 2);
        rig.m(SET_VERTEX_DATA_ARRAY_FORMAT + 4 * 3, 2);
        rig.rect([32.0, 0.0, 40.0, 8.0], 0.0, 1.0);
        assert_eq!(rig.pixel(33, 1), 0xff20_4060);
    });
}

#[test]
fn fog_follows_the_distance_at_each_pixel() {
    // Exponential curves bend between two corners.
    on_both(1, |rig| {
        rig.m(SET_FOG_ENABLE, 1);
        rig.m(SET_FOG_MODE, 0x800);
        rig.m(SET_FOG_GEN_MODE, 6);
        rig.f(SET_FOG_PARAMS, &[1.5, -0.01, 0.0]);
        rig.m(SET_FOG_COLOR, 0);
        rig.final_combiner((0x1320_0300, 0x0000_2000));
        let mov = |from, to| op((1, 0), S::V(from), S::R(0), S::R(0), (to, XYZW), (0, 0));
        rig.program(vec![mov(0, 0), mov(5, 5)]);
        rig.begin(prim::QUADS);
        for (x, y, d) in [(0.0, 0.0, 0.0), (64.0, 0.0, 64.0), (64.0, 64.0, 64.0), (0.0, 64.0, 0.0)] {
            rig.f(SET_VERTEX_DATA4F + 16 * 5, &[d; 4]);
            rig.vertex(x, y, 0.0);
        }
        rig.end();
        let blue = rig.pixel(32, 32) & 255;
        let expected = 255.0 * (-16.0f32 * 0.325).exp2();
        assert!((blue as f32 - expected).abs() <= 2.0, "{blue} instead of {expected}");
    });
}

#[test]
fn a_wide_line_ends_at_right_angles() {
    on_both(0, |rig| {
        rig.color([1.0; 4]);
        rig.m(SET_LINE_WIDTH, 8 * 8);
        rig.begin(prim::LINES);
        rig.vertex(16.0, 16.0, 0.0);
        rig.vertex(48.0, 48.0, 0.0);
        rig.end();
        // The corner above the start belongs to a slanted end only.
        assert_eq!([rig.pixel(18, 14), rig.pixel(19, 14), rig.pixel(16, 11), rig.pixel(11, 16)], [!0, !0, 0, 0]);
    });
}

#[test]
fn a_line_without_width_draws_nothing() {
    on_both(0, |rig| {
        rig.color([1.0; 4]);
        rig.m(SET_LINE_WIDTH, 0);
        rig.begin(prim::LINES);
        rig.vertex(0.0, 10.5, 0.0);
        rig.vertex(32.0, 10.5, 0.0);
        rig.end();
        assert_eq!(rig.covered(), 0);
    });
}

#[test]
fn sizes_of_points_that_do_not_fit_are_ignored() {
    on_both(0, |rig| {
        rig.color([1.0; 4]);
        rig.m(SET_POINT_SIZE, 4 * 8);
        rig.m(SET_POINT_SIZE, 0x200);
        rig.begin(prim::POINTS);
        rig.m(SET_POINT_SIZE, 8);
        rig.vertex(20.0, 20.0, 0.0);
        rig.end();
        assert_eq!(rig.covered(), 16);
    });
}

#[test]
fn a_depth_from_dot_products_replaces_the_polygons() {
    on_both(0, |rig| {
        rig.linear_texture(0, 1, 1, &[0xff00_00ff]);
        rig.m(SET_SHADER_STAGE_PROGRAM, 1 | 0x11 << 5 | 0xa << 10);
        rig.m(SET_DEPTH_TEST_ENABLE, 1);
        rig.m(SET_DEPTH_FUNC, 0x207);
        for (x, z, w, depth) in [(0.0, 3000.0, 2.0, 1500), (8.0, 3000.0, -2.0, 0xff_ffff)] {
            rig.f(SET_TEXCOORD1_4F, &[0.0, 0.0, z, 1.0]);
            rig.f(SET_TEXCOORD2_4F, &[0.0, 0.0, w, 1.0]);
            rig.rect([x, 0.0, x + 8.0, 8.0], 77.0, 0.0);
            assert_eq!(rig.depth(x as u32 + 1, 1) >> 8, depth);
        }
    });
}

#[test]
fn a_quincunx_weighs_the_center_most() {
    on_both(1, |rig| {
        rig.linear_texture(0, 3, 2, &[0, 0xff, 0, 0, 0, 0xff]);
        rig.m(SET_TEXTURE_OFFSET + 0x14, 0x0407_0000 | 1 << 13);
        rig.show_texture(1);
        rig.f(SET_TEXCOORD0_2F, &[1.5, 0.5]);
        rig.begin(prim::QUADS);
        for (x, y) in [(0.0, 0.0), (8.0, 0.0), (8.0, 8.0), (0.0, 8.0)] {
            rig.vertex(x, y, 0.0);
        }
        rig.end();
        assert!(near(rig.pixel(2, 2), 0x9f), "{:#x}", rig.pixel(2, 2));
    });
}

#[test]
fn sixteen_bit_colors_drop_their_low_bits() {
    on_both(0, |rig| {
        rig.m(SET_SURFACE_FORMAT, 0x123);
        rig.color([71.0 / 255.0; 4]);
        rig.all(0.0);
        assert_eq!(rig.pixel(3, 3), 0x4228_4228);
        rig.m(SET_BLEND_ENABLE, 1);
        rig.many(SET_BLEND_FUNC_SFACTOR, &[1, 1]);
        rig.color([4.0 / 255.0; 4]);
        rig.all(0.0);
        assert_eq!(rig.pixel(3, 3), 0x4248_4248);
    });
}

#[test]
fn dithering_raises_as_many_pixels_as_the_low_bits_say() {
    for (grey, blended, red, green) in [(0x43, false, 3 * 8, 6 * 8), (0x87, true, 3 * 8, 0), (0x85, true, 8, 6 * 8)] {
        on_both(0, |rig| {
            rig.m(SET_SURFACE_FORMAT, 0x123);
            rig.m(SET_DITHER_ENABLE, 1);
            rig.m(SET_BLEND_ENABLE, blended as u32);
            rig.many(SET_BLEND_FUNC_SFACTOR, &[0x302, 0x303]);
            let c = grey as f32 / 255.0;
            rig.color([c, c, c, 128.0 / 255.0]);
            rig.rect([0.0, 0.0, 8.0, 8.0], 0.0, 1.0);
            let pixels: Vec<u32> = (0..8).flat_map(|y| (0..4).map(move |x| (x, y))).flat_map(|(x, y)| [rig.pixel(x, y) & 0xffff, rig.pixel(x, y) >> 16]).collect();
            let least = pixels.iter().map(|p| p >> 5 & 63).min().unwrap();
            let raised = [pixels.iter().filter(|p| *p >> 11 != 8).count(), pixels.iter().filter(|p| *p >> 5 & 63 != least).count()];
            assert_eq!(raised, [red, green]);
        });
    }
}

#[test]
fn the_last_step_turns_video_colors_into_rgb() {
    on_both(0, |rig| {
        rig.m(SET_CONTROL0, 1 << 28 | 1 << 20);
        rig.color([81.0 / 255.0, 90.0 / 255.0, 240.0 / 255.0, 1.0]);
        rig.all(0.0);
        assert_eq!(rig.pixel(3, 3), 0xfffe_0000);
    });
}
