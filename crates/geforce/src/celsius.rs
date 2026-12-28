//! Class 0x0096, the GeForce 256's 3D engine "Celsius", which the GeForce 3
//! still takes. nouveau's X driver draws its text and images with it. Its
//! methods become those of the GeForce 3's own class, which has the same
//! state in other places.
//!
//! Not translated, because no driver for this card is known to use it: vertex
//! arrays, lights and materials.
//!
//! The methods and their bits come from envytools' rnndb/graph/nv10_3d.xml and
//! from Mesa's nouveau driver (nv10_state_*.c, Copyright (C) 2009-2010
//! Francisco Jerez, MIT license).

use kelvin::Context;
use kelvin::methods::*;

pub(crate) const CLASS_CELSIUS: u32 = 0x96;

/// Distance between the texture units of the GeForce 3's class.
const UNIT: u32 = 0x40;
const STAGE_TEXTURE_2D: u32 = 1;
const STAGE_CUBE_MAP: u32 = 3;
const WRAP_R_CLAMP: u32 = 3 << 16;
const DEPTH_Z24S8: u32 = 0x20;

/// Up to two methods of the other class.
pub(crate) type Methods = [Option<(u32, u32)>; 2];

/// What a method means for the GeForce 3's class; None if it is not known.
pub(crate) fn translate(ctx: &Context, method: u32, data: u32) -> Option<Methods> {
    let one = |method, data| Some([Some((method, data)), None]);
    let same = |to: u32, from: u32| one(to + method - from, data);
    let unit = method >> 2 & 1;
    let texture = |method: u32| method + UNIT * unit;
    match method {
        0x208 if data & 0xf0 == 0 => one(SET_SURFACE_FORMAT, data | DEPTH_Z24S8),
        0x218 | 0x21c => one(SET_TEXTURE_OFFSET + UNIT * ((method - 0x218) >> 2), data),
        0x220 | 0x224 => {
            let format = data & 7 | 8 | 2 << 4 | (data >> 7 & 0x1f) << 8 | (data >> 12 & 0xf) << 16 | (data >> 16 & 0xff) << 20;
            let address = data >> 24 & 0xf | (data >> 28) << 8 | WRAP_R_CLAMP;
            Some([Some((texture(SET_TEXTURE_FORMAT), format)), Some((texture(SET_TEXTURE_ADDRESS), address))])
        }
        0x228 | 0x22c => {
            let mode = match (data >> 30 & 1, ctx.reg(texture(SET_TEXTURE_FORMAT)) >> 2 & 1) {
                (0, _) => 0,
                (_, 0) => STAGE_TEXTURE_2D,
                _ => STAGE_CUBE_MAP,
            };
            let program = ctx.reg(SET_SHADER_STAGE_PROGRAM) & !(31 << (5 * unit)) | mode << (5 * unit);
            Some([Some((texture(SET_TEXTURE_CONTROL0), data)), Some((SET_SHADER_STAGE_PROGRAM, program))])
        }
        0x230 | 0x234 => one(texture(SET_TEXTURE_CONTROL1), data),
        0x240 | 0x244 => one(texture(SET_TEXTURE_IMAGE_RECT), data),
        0x248 | 0x24c => one(texture(SET_TEXTURE_FILTER), data & 0x1fff | (data >> 24 & 0xf) << 16 | (data >> 28) << 24),
        0x250 | 0x254 => one(texture(SET_TEXTURE_PALETTE), data),
        0x268 | 0x26c => same(SET_COMBINER_COLOR_ICW, 0x268),
        0x270 => Some([Some((SET_COMBINER_FACTOR0, data)), Some((SET_SPECULAR_FOG_FACTOR, data))]),
        0x274 => Some([Some((SET_COMBINER_FACTOR1, data)), Some((SET_SPECULAR_FOG_FACTOR + 4, data))]),
        0x278 | 0x27c => same(SET_COMBINER_ALPHA_OCW, 0x278),
        0x280 => one(SET_COMBINER_COLOR_OCW, data),
        // The second combiner's word also says how many there are.
        0x284 => Some([Some((SET_COMBINER_COLOR_OCW + 4, data & 0x07ff_ffff)), Some((SET_COMBINER_CONTROL, data >> 28 & 3))]),
        // The class counts pixels from -2048.
        0x2c0..=0x2fc => one(method, data ^ 0x0800_0800),
        0x6e8 | 0x6ec => one(method - 0x6e8 + SET_VIEWPORT_OFFSET, (f32::from_bits(data) + 2048.0).to_bits()),
        0x6f0 | 0x6f4 => same(SET_VIEWPORT_OFFSET, 0x6e8),
        0x2a0 if data == 0 => one(SET_FOG_GEN_MODE, 6),
        0x3e0 | 0x3e4 => same(SET_TEXTURE_MATRIX_ENABLE, 0x3e0),
        // Which matrices there are: positions only take the projection matrix.
        0x3e8 | 0x3f0 | 0x3f4 => Some([None, None]),
        0x3ec => one(SET_POINT_SIZE, data),
        0x400..=0x47c => same(SET_MODEL_VIEW_MATRIX, 0x400),
        0x480..=0x4fc => same(SET_INVERSE_MODEL_VIEW_MATRIX, 0x480),
        0x500..=0x53c => same(SET_COMPOSITE_MATRIX, 0x500),
        0x540..=0x5bc => same(SET_TEXTURE_MATRIX, 0x540),
        0x600..=0x67c => same(SET_TEXGEN_PLANE, 0x600),
        0x680..=0x688 => same(SET_FOG_PARAMS, 0x680),
        0x6f8..=0x714 => same(SET_POINT_PARAMS, 0x6f8),
        0xc00..=0xcdc => same(SET_VERTEX3F, 0xc00),
        0xdfc => one(SET_BEGIN_END, data),
        0xce0 | 0xce4 => same(SET_FOG_COORD, 0xce0),
        0xcec => one(SET_EDGE_FLAG, data),
        0xcf0 => one(INVALIDATE_VERTEX_CACHE, data),
        0xd40 | 0xd44 => same(SET_LOGIC_OP_ENABLE, 0xd40),
        0x100..=0x130 | 0x180..=0x198 | 0x200..=0x214 | 0x260 | 0x264 | 0x288..=0x2b4 | 0x300..=0x3bc | 0x3c0..=0x3dc => one(method, data),
        _ => None,
    }
}
