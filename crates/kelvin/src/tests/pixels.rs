//! Textures, combiners, depth, stencil, blending, clears and surfaces.

use super::*;

#[test]
fn clears_respect_the_rectangle_and_the_channels() {
    on_both(0, |rig| {
        rig.clear(0x1122_3344, 0x5566_7788);
        rig.many(SET_CLEAR_RECT_HORIZONTAL, &[7 << 16 | 4, 9 << 16 | 8]);
        rig.m(SET_COLOR_CLEAR_VALUE, !0);
        rig.m(SET_ZSTENCIL_CLEAR_VALUE, 0);
        rig.m(CLEAR_SURFACE, 0x20 | 2);
        assert_eq!([rig.pixel(4, 8), rig.pixel(7, 9), rig.pixel(8, 8), rig.pixel(4, 10)], [0x1122_ff44, 0x1122_ff44, 0x1122_3344, 0x1122_3344]);
        assert_eq!([rig.depth(4, 8), rig.depth(3, 8)], [0x5566_7700, 0x5566_7788]);
    });
}

#[test]
fn depth_decides_between_two_polygons() {
    on_both(0, |rig| {
        rig.clear(0, 0xffff_ff00);
        rig.m(SET_DEPTH_TEST_ENABLE, 1);
        rig.m(SET_DEPTH_FUNC, 0x201);
        rig.color([1.0, 0.0, 0.0, 1.0]);
        rig.all(1000.75);
        rig.color([0.0, 1.0, 0.0, 1.0]);
        rig.rect([0.0, 0.0, 32.0, 64.0], 1000.0, 1.0);
        rig.rect([32.0, 0.0, 64.0, 64.0], 999.0, 1.0);
        assert_eq!([rig.pixel(3, 3), rig.pixel(40, 3)], [0xffff_0000, 0xff00_ff00]);
        assert_eq!([rig.depth(3, 3), rig.depth(40, 3)], [1000 << 8, 999 << 8]);
    });
}

#[test]
fn stencil_operations_count_and_wrap() {
    on_both(0, |rig| {
        rig.clear(0, 0xffff_ffff);
        rig.m(SET_DEPTH_TEST_ENABLE, 1);
        rig.m(SET_STENCIL_TEST_ENABLE, 1);
        rig.many(SET_STENCIL_FUNC, &[0x207, 5, 0xff, 0x1e00, 0x1e01, 0x8507]);
        rig.rect([0.0, 0.0, 8.0, 8.0], 10.0, 1.0);
        assert_eq!(rig.depth(1, 1), 10 << 8);
        rig.rect([0.0, 0.0, 8.0, 8.0], 20.0, 1.0);
        assert_eq!(rig.depth(1, 1), 10 << 8 | 5);
        // Less: reference & mask < stencil & mask.
        rig.many(SET_STENCIL_FUNC, &[0x201, 5, 0xff, 0, 0x1e00, 0x1e00]);
        rig.rect([0.0, 0.0, 8.0, 8.0], 5.0, 1.0);
        assert_eq!(rig.depth(1, 1), 10 << 8);
    });
}

#[test]
fn blending_uses_the_factors_and_the_equation() {
    on_both(1, |rig| {
        rig.clear(0x8040_4040, 0);
        rig.m(SET_BLEND_ENABLE, 1);
        rig.many(SET_BLEND_FUNC_SFACTOR, &[0x302, 0x303]);
        rig.color([1.0, 0.0, 128.0 / 255.0, 128.0 / 255.0]);
        rig.rect([0.0, 0.0, 8.0, 8.0], 0.0, 1.0);
        assert!(near(rig.pixel(1, 1), 0x80a0_2060), "{:#x}", rig.pixel(1, 1));
        rig.m(SET_BLEND_EQUATION, 0xf005);
        rig.rect([8.0, 0.0, 16.0, 8.0], 0.0, 1.0);
        assert_eq!(rig.pixel(9, 1), 0xff41_40c0);
    });
}

#[test]
fn logic_operations_work_on_bits() {
    on_both(0, |rig| {
        rig.clear(0x0f0f_0f0f, 0);
        rig.many(SET_LOGIC_OP_ENABLE, &[1, 0x1506]);
        rig.color([1.0, 0.0, 1.0, 1.0]);
        rig.all(0.0);
        assert_eq!(rig.pixel(1, 1), 0xf0f0_0ff0);
    });
}

#[test]
fn the_alpha_test_compares_bytes() {
    on_both(0, |rig| {
        rig.m(SET_ALPHA_TEST_ENABLE, 1);
        rig.many(SET_ALPHA_FUNC, &[0x204, 128]);
        rig.color([1.0, 1.0, 1.0, 128.0 / 255.0]);
        rig.rect([0.0, 0.0, 8.0, 8.0], 0.0, 1.0);
        rig.color([1.0, 1.0, 1.0, 129.0 / 255.0]);
        rig.rect([8.0, 0.0, 16.0, 8.0], 0.0, 1.0);
        assert_eq!([rig.pixel(1, 1), rig.pixel(9, 1)], [0, 0x81ff_ffff]);
    });
}

#[test]
fn window_clips_keep_or_remove_their_rectangles() {
    for (kind, inside, outside) in [(0, !0, 0), (1, 0, !0)] {
        on_both(0, |rig| {
            rig.color([1.0; 4]);
            rig.m(SET_WINDOW_CLIP_TYPE, kind);
            rig.m(SET_WINDOW_CLIP_HORIZONTAL, 15 << 16 | 8);
            rig.m(SET_WINDOW_CLIP_VERTICAL, 15 << 16 | 8);
            rig.all(0.0);
            assert_eq!([rig.pixel(8, 8), rig.pixel(15, 15), rig.pixel(16, 8), rig.pixel(7, 8)], [inside, inside, outside, outside]);
        });
    }
}

#[test]
fn small_surface_formats_store_their_bits() {
    for (format, stored) in [(3, 0x07e0), (1, 0x03e0), (2, 0x83e0), (10, 0xff00)] {
        on_both(0, |rig| {
            rig.m(SET_SURFACE_FORMAT, 0x120 | format);
            rig.color([0.0, 1.0, 0.0, 0.0]);
            rig.all(0.0);
            assert_eq!(rig.pixel(3, 3), stored << 16 | stored);
        });
    }
}

#[test]
fn sixteen_bit_depth_works_with_color_of_the_same_size() {
    on_both(0, |rig| {
        rig.m(SET_SURFACE_FORMAT, 0x113);
        rig.f(SET_CLIP_MAX, &[65535.0]);
        rig.clear(0, 0x8000);
        rig.m(SET_DEPTH_TEST_ENABLE, 1);
        rig.color([1.0; 4]);
        rig.all(32769.0);
        assert_eq!(rig.pixel(1, 1), 0);
        rig.all(32767.5);
        assert_eq!([rig.pixel(1, 1), rig.depth(1, 1)], [!0, 0x7fff_7fff]);
    });
}

#[test]
fn a_swizzled_surface_can_be_a_texture_next() {
    on_both(0, |rig| {
        rig.many(SET_SURFACE_CLIP_HORIZONTAL, &[8 << 16, 8 << 16, 0x0303_0228, 0x0100_0100, TEXTURES as u32]);
        rig.color([0.0, 0.0, 1.0, 1.0]);
        rig.rect([0.0, 0.0, 8.0, 8.0], 0.0, 1.0);
        rig.color([1.0, 0.0, 0.0, 1.0]);
        rig.rect([5.0, 2.0, 6.0, 3.0], 0.0, 1.0);
        assert_eq!(rig.word(TEXTURES + 4 * 0b011001), 0xffff_0000);
        rig.many(SET_SURFACE_CLIP_HORIZONTAL, &[SIZE << 16, SIZE << 16, 0x128, 0x0100_0100, COLOR as u32]);
        let at = SET_TEXTURE_OFFSET;
        rig.many(at, &[TEXTURES as u32, 0x0331_0629, 0x0001_0101, 1 << 30, 0, 0x0101_0000]);
        rig.show_texture(1);
        rig.rect([0.0, 0.0, 8.0, 8.0], 0.0, 1.0);
        assert_eq!([rig.pixel(5, 2), rig.pixel(4, 2)], [0xffff_0000, 0xff00_00ff]);
    });
}

#[test]
fn linear_textures_are_addressed_in_texels() {
    on_both(0, |rig| {
        let texels: Vec<u32> = (0..64).map(|i| 0xff00_0000 | (i * 0x010203)).collect();
        rig.linear_texture(0, 8, 8, &texels);
        rig.show_texture(1);
        rig.rect([0.0, 0.0, 8.0, 8.0], 0.0, 8.0);
        for i in [0, 7, 8, 63] {
            assert_eq!(rig.pixel(i % 8, i / 8), texels[i as usize]);
        }
    });
}

#[test]
fn swizzled_formats_give_their_components() {
    // One texel each: format, stored bits, A8R8G8B8 as sampled.
    let formats = [
        (0x00, 0x40, 0xff40_4040u32),
        (0x01, 0x40, 0x4040_4040),
        (0x02, 0x83e0, 0xff00_ff00),
        (0x03, 0x03e0, 0xff00_ff00),
        (0x04, 0x1234, 0x1122_3344),
        (0x05, 0xf81f, 0xffff_00ff),
        (0x06, 0x1234_5678, 0x1234_5678),
        (0x07, 0x1234_5678, 0xff34_5678),
        (0x19, 0x40, 0x40ff_ffff),
        (0x1a, 0x4020, 0x4020_2020),
        (0x27, 0xfc1f, 0xffff_00ff),
        (0x28, 0x4020, 0x4020_4020),
        (0x29, 0x4020, 0x4040_2020),
        (0x3a, 0x1234_5678, 0x1278_5634),
        (0x3b, 0x1234_5678, 0x7856_3412),
        (0x3c, 0x1234_5678, 0x7812_3456),
    ];
    on_both(0, |rig| {
        rig.show_texture(1);
        for (code, stored, seen) in formats {
            let double = if code == 0 || code == 1 || code == 0x19 { stored * 0x0101_0101 } else { stored };
            rig.swizzled_texture(0, code, [1, 1], &[double; 4]);
            rig.rect([0.0, 0.0, 2.0, 2.0], 0.0, 0.2);
            assert_eq!(rig.pixel(0, 0), seen, "format {code:#x}");
        }
    });
}

#[test]
fn a_palette_change_shows_without_new_texels() {
    on_both(0, |rig| {
        rig.show_texture(1);
        rig.swizzled_texture(0, 0x0b, [1, 1], &[0x0302_0100]);
        rig.m(SET_TEXTURE_PALETTE, (TEXTURES + 0x8000) as u32 | 3 << 2);
        for colors in [[1, 2, 3, 4u32], [5, 6, 7, 8]] {
            rig.put(TEXTURES + 0x8000, &colors);
            rig.rect([0.0, 0.0, 2.0, 2.0], 0.0, 1.0);
            assert_eq!([rig.pixel(0, 0), rig.pixel(1, 0), rig.pixel(0, 1), rig.pixel(1, 1)], colors);
        }
    });
}

#[test]
fn texels_the_guest_wrote_show_after_a_doorbell() {
    on_both(0, |rig| {
        rig.show_texture(1);
        rig.swizzled_texture(0, 6, [2, 2], &[0xff11_1111; 16]);
        rig.rect([0.0, 0.0, 8.0, 8.0], 0.0, 1.0);
        assert_eq!(rig.pixel(3, 3), 0xff11_1111);
        rig.mem.vram()[TEXTURES..TEXTURES + 64].fill(0x22);
        rig.engine.doorbell();
        rig.rect([0.0, 0.0, 8.0, 8.0], 0.0, 1.0);
        assert_eq!(rig.pixel(3, 3), 0x2222_2222);
    });
}

#[test]
fn mipmaps_are_chosen_by_the_size_on_the_screen() {
    on_both(1, |rig| {
        rig.show_texture(1);
        let mut texels = vec![0xffff_0000u32; 256];
        texels.extend([0xff00_ff00; 64]);
        texels.extend([0xff00_00ff; 16]);
        rig.swizzled_texture(0, 6, [4, 4], &texels);
        rig.m(SET_TEXTURE_FORMAT, 0x0443_0629);
        rig.m(SET_TEXTURE_CONTROL0, 1 << 30 | 0xfff << 6);
        rig.m(SET_TEXTURE_FILTER, 0x0103_0000);
        rig.rect([0.0, 0.0, 16.0, 16.0], 0.0, 1.0);
        rig.rect([16.0, 0.0, 24.0, 8.0], 0.0, 1.0);
        rig.rect([32.0, 0.0, 34.0, 2.0], 0.0, 1.0);
        assert_eq!([rig.pixel(3, 3), rig.pixel(19, 3), rig.pixel(33, 1)], [0xffff_0000, 0xff00_ff00, 0xff00_00ff]);
        // Halfway between two levels, blended.
        rig.m(SET_TEXTURE_FILTER, 0x0105_0080);
        rig.rect([0.0, 0.0, 16.0, 16.0], 0.0, 1.0);
        assert!(near(rig.pixel(3, 3), 0xff80_8000), "{:#x}", rig.pixel(3, 3));
    });
}

#[test]
fn bilinear_filtering_blends_and_borders_have_their_color() {
    on_both(2, |rig| {
        rig.show_texture(1);
        rig.swizzled_texture(0, 6, [1, 1], &[0xff00_0000, 0xffff_ffff, 0xff00_0000, 0xffff_ffff]);
        rig.m(SET_TEXTURE_FILTER, 0x0202_0000);
        rig.m(SET_TEXTURE_ADDRESS, 0x0004_0404);
        rig.m(SET_TEXTURE_BORDER_COLOR, 0xff00_00ff);
        rig.rect([0.0, 0.0, 64.0, 64.0], 0.0, 4.0);
        let half = rig.pixel(8, 8) & 0xff;
        assert!((0x78..=0x90).contains(&half), "{half:#x}");
        assert_eq!(rig.pixel(60, 60), 0xff00_00ff);
    });
}

#[test]
fn compressed_textures_decode() {
    on_both(1, |rig| {
        rig.show_texture(1);
        // White and black in turn, DXT1.
        rig.swizzled_texture(0, 0x0c, [2, 2], &[0x0000_ffff, 0x4444_4444]);
        rig.rect([0.0, 0.0, 4.0, 4.0], 0.0, 1.0);
        assert_eq!([rig.pixel(0, 0), rig.pixel(1, 0)], [0xffff_ffff, 0xff00_0000]);
        // The same colors with alpha from DXT3 and DXT5.
        rig.swizzled_texture(0, 0x0e, [2, 2], &[0x8888_8888, 0x8888_8888, 0x0000_ffff, 0x4444_4444]);
        rig.rect([0.0, 0.0, 4.0, 4.0], 0.0, 1.0);
        assert!(near(rig.pixel(0, 0), 0x88ff_ffff), "{:#x}", rig.pixel(0, 0));
        rig.swizzled_texture(0, 0x0f, [2, 2], &[0x0000_0080, 0, 0x0000_ffff, 0x4444_4444]);
        rig.rect([0.0, 0.0, 4.0, 4.0], 0.0, 1.0);
        assert_eq!(rig.pixel(0, 0), 0x80ff_ffff);
    });
}

#[test]
fn a_cube_map_shows_the_face_of_the_direction() {
    on_both(0, |rig| {
        rig.show_texture(3);
        let mut texels = Vec::new();
        for face in 0..6u32 {
            texels.extend([0xff00_0000 | ((face + 1) * 0x11); 32]);
        }
        rig.swizzled_texture(0, 6, [2, 2], &texels);
        rig.m(SET_TEXTURE_FORMAT, 0x0221_062d);
        for (i, d) in [[1.0f32, 0.0, 0.0], [-1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, -1.0, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0, -1.0]].iter().enumerate() {
            rig.begin(prim::POINTS);
            rig.f(SET_TEXCOORD0_4F, &[d[0], d[1], d[2], 1.0]);
            rig.vertex(i as f32 + 0.5, 0.5, 0.0);
            rig.end();
            assert_eq!(rig.pixel(i as u32, 0), 0xff00_0000 | ((i as u32 + 1) * 0x11));
        }
    });
}

#[test]
fn a_volume_texture_has_slices() {
    on_both(0, |rig| {
        rig.show_texture(2);
        // 2x2x2: the third bit of a swizzled address is z.
        rig.swizzled_texture(0, 6, [1, 1], &[1, 1, 1, 1, 2, 2, 2, 2]);
        rig.m(SET_TEXTURE_FORMAT, 0x1111_0639);
        for (i, r) in [0.25f32, 0.75].iter().enumerate() {
            rig.begin(prim::POINTS);
            rig.f(SET_TEXCOORD0_4F, &[0.25, 0.25, *r, 1.0]);
            rig.vertex(i as f32 + 0.5, 0.5, 0.0);
            rig.end();
        }
        assert_eq!([rig.pixel(0, 0), rig.pixel(1, 0)], [1, 2]);
    });
}

#[test]
fn a_depth_surface_is_a_shadow_map() {
    on_both(0, |rig| {
        rig.show_texture(2);
        rig.linear_texture(0, 2, 2, &[100 << 8, 300 << 8, 100 << 8, 300 << 8]);
        rig.m(SET_TEXTURE_FORMAT, 0x0001_2e29);
        // Lit where the stored depth is not less than the fragment's.
        rig.m(SET_SHADOW_COMPARE_FUNC, 6);
        rig.begin(prim::QUADS);
        for (x, y) in [(0.0, 0.0), (2.0, 0.0), (2.0, 2.0), (0.0, 2.0)] {
            rig.f(SET_TEXCOORD0_4F, &[x, y, 200.0, 1.0]);
            rig.vertex(x, y, 0.0);
        }
        rig.end();
        assert_eq!([rig.pixel(0, 0), rig.pixel(1, 0)], [0, !0]);
    });
}

#[test]
fn a_bump_map_moves_the_next_lookup() {
    on_both(0, |rig| {
        rig.linear_texture(0, 1, 1, &[0x0000_0040]);
        rig.linear_texture(1, 4, 1, &[1, 2, 3, 4]);
        // du = blue / 127, times the matrix: 64 / 127 * 4 is two texels.
        rig.f(SET_TEXTURE_BUMP_ENV_MAT + 0x40, &[4.0, 0.0, 0.0, 0.0]);
        rig.m(SET_SHADER_STAGE_PROGRAM, 1 | 6 << 5);
        rig.final_combiner((0x0000_0009, 0x0000_1900));
        rig.f(SET_TEXCOORD1_2F, &[0.5, 0.5]);
        rig.rect([0.0, 0.0, 1.0, 1.0], 0.0, 1.0);
        assert_eq!(rig.pixel(0, 0), 3);
    });
}

#[test]
fn dot_products_look_up_a_texture() {
    on_both(0, |rig| {
        // The normal (0, 0, 1) as unsigned bytes picks s = 0.6, t = 0.2.
        rig.linear_texture(0, 1, 1, &[0xff00_00ff]);
        let texels: Vec<u32> = (0..16).collect();
        rig.linear_texture(2, 4, 4, &texels);
        rig.m(SET_SHADER_STAGE_PROGRAM, 1 | 0x11 << 5 | 9 << 10);
        rig.final_combiner((0x0000_000a, 0x0000_1a00));
        rig.f(SET_TEXCOORD1_4F, &[0.0, 0.0, 2.6, 1.0]);
        rig.f(SET_TEXCOORD2_4F, &[0.0, 0.0, 1.2, 1.0]);
        rig.rect([0.0, 0.0, 1.0, 1.0], 0.0, 1.0);
        assert_eq!(rig.pixel(0, 0), 6);
    });
}

#[test]
fn clip_planes_kill_by_sign() {
    on_both(0, |rig| {
        rig.m(SET_SHADER_STAGE_PROGRAM, 5);
        rig.color([1.0; 4]);
        rig.begin(prim::QUADS);
        for (x, y) in [(0.0, 0.0), (64.0, 0.0), (64.0, 64.0), (0.0, 64.0)] {
            rig.f(SET_TEXCOORD0_4F, &[x - 32.0, 1.0, 1.0, 1.0]);
            rig.vertex(x, y, 0.0);
        }
        rig.end();
        assert_eq!([rig.pixel(31, 0), rig.pixel(32, 0)], [0, !0]);
    });
}

#[test]
fn combiners_add_multiply_and_choose() {
    on_both(1, |rig| {
        rig.color([0.5, 0.25, 1.0, 1.0]);
        rig.f(SET_SPECULAR_COLOR4F, &[0.0, 0.25, 0.5, 0.0]);
        rig.m(SET_COMBINER_FACTOR0, 0x80ff_8000);
        rig.m(SET_COMBINER_CONTROL, 1 | 1 << 8);
        // r0 = c0 * v0 + zero inverted * v0.
        rig.m(SET_COMBINER_COLOR_ICW, 0x0104_2004);
        rig.m(SET_COMBINER_COLOR_OCW, reg_out(0xc));
        rig.m(SET_COMBINER_ALPHA_ICW, 0x1020_0000 | 0x0100_0000);
        rig.m(SET_COMBINER_ALPHA_OCW, reg_out(0xc));
        rig.final_combiner((0x0000_000c, 0x0000_1c00));
        rig.rect([0.0, 0.0, 8.0, 8.0], 0.0, 1.0);
        assert!(near(rig.pixel(1, 1), 0x80ff_60ff), "{:#x}", rig.pixel(1, 1));

        // The multiplexer takes the second product where r0's alpha is high:
        // it starts as 1 without a texture.
        rig.m(SET_COMBINER_COLOR_ICW, 0x0420_0120);
        rig.m(SET_COMBINER_COLOR_OCW, reg_out(0xc) | 4 << 12);
        rig.rect([8.0, 0.0, 16.0, 8.0], 0.0, 1.0);
        assert!(near(rig.pixel(9, 1), 0x80ff_8000), "{:#x}", rig.pixel(9, 1));
    });
}

fn reg_out(register: u32) -> u32 {
    register << 8
}

#[test]
fn the_final_combiner_mixes_and_multiplies() {
    on_both(1, |rig| {
        rig.color([1.0, 0.5, 0.0, 0.25]);
        rig.many(SET_SPECULAR_FOG_FACTOR, &[0xff80_4020, 0xff10_2040]);
        // Mix of the constants by v0's alpha, plus E * F = c0 * c0.
        rig.final_combiner((0x1401_020f, 0x0101_1100));
        rig.all(0.0);
        let want = |a: f32, b: f32| b + (a - b) * 0.25 + a * a / 255.0;
        let expected = (want(128.0, 16.0) as u32) << 16 | (want(64.0, 32.0) as u32) << 8 | want(32.0, 64.0) as u32;
        assert!(near(rig.pixel(1, 1), 0xff00_0000 | expected), "{:#x} {expected:#x}", rig.pixel(1, 1));
        let _ = ONE;
    });
}

#[test]
fn a_multisampled_surface_has_more_samples_than_pixels() {
    on_both(0, |rig| {
        rig.many(SET_SURFACE_CLIP_HORIZONTAL, &[32 << 16, 32 << 16, 0x2128]);
        rig.color([1.0; 4]);
        rig.rect([0.0, 0.0, 8.25, 8.0], 0.0, 1.0);
        assert_eq!([rig.pixel(15, 15), rig.pixel(16, 0), rig.pixel(0, 16), rig.pixel(17, 0)], [!0, 0, 0, 0]);
        assert_eq!(rig.covered(), 256);
    });
}

#[test]
fn depth_offsets_follow_the_slope() {
    on_both(0, |rig| {
        rig.clear(0, 0xffff_ff00);
        rig.m(SET_DEPTH_TEST_ENABLE, 1);
        rig.m(SET_POLY_OFFSET_FILL_ENABLE, 1);
        rig.f(SET_POLYGON_OFFSET_SCALE_FACTOR, &[2.0, 10.0]);
        rig.begin(prim::QUADS);
        for (x, y) in [(0.0, 0.0), (64.0, 0.0), (64.0, 64.0), (0.0, 64.0)] {
            rig.vertex(x, y, 1024.0 + 4.0 * x);
        }
        rig.end();
        assert_eq!(rig.depth(8, 5) >> 8, 1024 + 34 + 10 + 8);
    });
}

#[test]
fn a_w_buffer_stores_distance() {
    on_both(0, |rig| {
        rig.clear(0, 0xffff_ff00);
        rig.m(SET_DEPTH_TEST_ENABLE, 1);
        rig.m(SET_CONTROL0, 1 << 20 | 1 << 16);
        rig.begin(prim::QUADS);
        for (x, y) in [(0.0, 0.0), (64.0, 0.0), (64.0, 64.0), (0.0, 64.0)] {
            rig.f(SET_VERTEX4F, &[x, y, 7.0, 1000.5]);
        }
        rig.end();
        assert_eq!(rig.depth(8, 5) >> 8, 1000);
    });
}
