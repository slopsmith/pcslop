// What fragment shaders share: the numbers of ps.rs and target.rs, the
// mappings of texture shaders, and access to the framebuffer in memory.

struct PsValues {
    float4 c0[9], c1[9];
    float4 fog_color;
    float4 bump[4];
    float4 luminance[4];
    float4 inside[4], texel[4];
    uint4 key, key_mask;
    float4 eye;
    float alpha_ref;
    float fog[2];
    float pad;
};

struct RopValues {
    float4 blend_color;
    uint4 windows[8];
    float clip_min, clip_max;
    float offset_scale, offset_bias;
    uint reference, stencil_mask, stencil_write;
    uint sample_mask;
    packed_uint4 stipple[8];
};

// A surface in VRAM, for the pipelines that address it themselves.
struct Plane {
    uint base, end, pitch;
    // Bits of x and y in the offset of a swizzled surface.
    uint mask_x, mask_y;
    uint pad[3];
};

struct PixelUniforms {
    // From the rasterizer's depth to depth units.
    float depth_scale;
    uint pad[3];
    Plane color, zeta;
};

static uint deposit(uint v, uint mask) {
    uint out = 0;
    for (; mask != 0; mask &= mask - 1, v >>= 1) {
        if (v & 1) out |= mask & -mask;
    }
    return out;
}

template <uint BYTES, bool SWIZZLED>
static uint place(constant Plane &p, uint2 xy) {
    uint at = SWIZZLED ? (deposit(xy.x, p.mask_x) | deposit(xy.y, p.mask_y)) * BYTES : xy.y * p.pitch + xy.x * BYTES;
    at += p.base;
    return at + BYTES <= p.end ? at : ~0u;
}

template <uint BYTES>
static uint load(device uchar *vram, uint at) {
    return BYTES == 1 ? uint(vram[at]) : BYTES == 2 ? uint(*(device ushort *)(vram + at)) : *(device uint *)(vram + at);
}

template <uint BYTES>
static void store(device uchar *vram, uint at, uint v) {
    if (BYTES == 1) vram[at] = uchar(v);
    else if (BYTES == 2) *(device ushort *)(vram + at) = ushort(v);
    else *(device uint *)(vram + at) = v;
}

// Texture functions of the linked library: the argument table's entry of a
// unit, coordinates from 0 to 1, and the level of detail's bias.
[[visible]] extern float4 tex_flat(const device uchar *unit, float3 at);
[[visible]] extern float4 tex_flat_border(const device uchar *unit, float3 at);
[[visible]] extern float4 tex_convolve(const device uchar *unit, float3 at, bool quincunx);
[[visible]] extern float4 tex_cube(const device uchar *unit, float3 at);
[[visible]] extern float4 tex_volume(const device uchar *unit, float3 at);
[[visible]] extern float4 tex_volume_border(const device uchar *unit, float3 at);
[[visible]] extern float4 tex_shadow(const device uchar *unit, float3 at, float z, uint func, bool smooth);

constant uint UNIT_BYTES = 64;

static float3 sign3(float3 x) {
    x *= 255.0;
    return select(x, x - 256.0, x >= 127.5) / 127.0;
}

// `texel` in texture.rs: a filtered texel as bytes, over 255.
static float4 raw_bytes(float4 c, bool4 signs) {
    float4 b = rint(c * 255.0);
    return select(b, select(b - 128.0, b + 128.0, b < 127.5), signs) / 255.0;
}

static float4 raw_words(float4 c, bool4 signs, bool one) {
    uint2 n = uint2(rint(c.xy * 65535.0)) ^ select(uint2(0), uint2(0x8000), signs.wy);
    float4 b = float4(uint4(n.x & 255, n.y >> 8, n.y & 255, n.x >> 8)) / 255.0;
    return one ? float4(1.0, b.yz, 1.0) : b;
}

static float4 with_signs(float4 raw, bool4 signs) {
    float4 b = raw * 255.0;
    return select(raw, select(b, b - 256.0, b >= 127.5) / 127.0, signs);
}

// A direction to the same place on the inner part of a cube's faces.
static float3 inside_border(float3 d, float2 inside, float2 texel) {
    float3 a = abs(d);
    uint axis = a.x >= a.y && a.x >= a.z ? 0 : a.y >= a.z ? 1 : 2;
    float m = a[axis], side = d[axis] >= 0.0 ? 1.0 : -1.0;
    float2 on = axis == 0 ? float2(-d.z * side, -d.y) : axis == 1 ? float2(d.x, d.z * side) : float2(d.x * side, -d.y);
    on = (((on / m + 1.0) / 2.0) * inside + 4.0) * texel * 2.0 - 1.0;
    return axis == 0 ? float3(side, -on.y, -on.x * side) : axis == 1 ? float3(on.x, side, on.y * side) : float3(on.x * side, -on.y, side);
}

// See `from_yuv` in ps.rs.
static float3 from_yuv(float3 c, bool studio) {
    c = floor(clamp(c, 0.0, 1.0) * 255.0 + 0.5) - float3(studio ? 16.0 : 0.0, 128.0, 128.0);
    float3 rgb = studio ? float3(1.164 * c.x + 1.596 * c.z, 1.164 * c.x - 0.391 * c.y - 0.813 * c.z, 1.164 * c.x + 2.018 * c.y)
        : float3(c.x + 1.402 * c.z, c.x - 0.344 * c.y - 0.714 * c.z, c.x + 1.772 * c.y);
    return clamp(floor(rgb), 0.0, 255.0) / 255.0;
}

template <uint N> static float unpack_small(uint v) {
    constexpr uint most = (1 << N) - 1;
    v &= most;
    return v == most ? 1.0 : float(v << (8 - N)) / 255.0;
}

// See `Color::pack_dithered`.
template <uint N, bool blended> static uint dither(float c, float factor, uint2 at, constant ushort (&patterns)[7][16]) {
    constexpr float step = 1 << (8 - N), middle = step / 2.0;
    c = clamp(c, 0.0, 1.0) * 255.0;
    c = blended ? c + 1.0 / 512.0 : floor(c + 0.5);
    float field = floor(c / step), rest = c - field * step;
    uint level = uint(clamp((rest - middle) / max(factor, 1.0 / 512.0) + middle, 0.0, step) * (8.0 / step)) & (N == 6 ? ~1u : ~0u);
    bool partly = blended && factor < 1.0;
    uint row = level % 8 == 0 ? 0 : uint(patterns[(partly ? 8 - level : level) - 1][at.y & 15]) >> (at.x & 15) & 1;
    uint up = level == 0 ? 0 : level == 8 ? 1 : row ^ uint(partly);
    return min(uint(field) + up, (1u << N) - 1);
}

static float divided_depth(float q) { return q < 0.0 ? 16777215.0 : min(q, 16777215.0); }

static float3 map_dot(uint mapping, float4 t) {
    float3 x = t.xyz * 255.0;
    switch (mapping) {
    case 0: return t.xyz;
    case 1: return (x - 128.0) / 127.0;
    case 2: return select(x + 0.5, x - 255.5, x >= 128.0) / 127.5;
    case 3: return sign3(t.xyz);
    default: break;
    }
    float4 b = floor(t * 255.0 + 0.5);
    float2 v = float2(b.w * 256.0 + b.x, b.y * 256.0 + b.z);
    if (mapping == 4) return float3(v / 65535.0, 1.0);
    if (mapping == 5) v = (v - 32768.0) / 32767.0;
    else if (mapping == 6) v = select(v + 0.5, v - 65535.5, v >= 32768.0) / 32767.5;
    else v = select(v, v - 65536.0, v >= 32768.0) / 32767.0;
    return float3(v, sqrt(max(1.0 - v.x * v.x - v.y * v.y, 0.0)));
}

// Where cube coordinates fall in a flat texture.
static float3 cube_to_flat(float3 c) {
    float3 a = abs(c);
    if (a.x > a.y && a.x > a.z) return float3((c.x > 0.0 ? -c.z : c.z) / a.x, c.y / a.x, 0.0);
    if (a.y > a.x && a.y > a.z) return float3(c.x / a.y, (c.y > 0.0 ? -c.z : c.z) / a.y, 0.0);
    return float3((c.z > 0.0 ? c.x : -c.x) / a.z, c.y / a.z, 0.0);
}

static uint color_bytes(float4 c) {
    uint4 b = uint4(c * 255.0 + 0.5);
    return b.w << 24 | b.x << 16 | b.y << 8 | b.z;
}

static uint apply_stencil(uint op, uint old, uint reference) {
    switch (op) {
    case 1: return 0;
    case 2: return reference;
    case 3: return min(old + 1, 255u);
    case 4: return old == 0 ? 0 : old - 1;
    case 5: return ~old & 255;
    case 6: return (old + 1) & 255;
    case 7: return (old - 1) & 255;
    default: return old;
    }
}

static float4 signed_bytes(float4 x) {
    x = floor(x * 255.0 + 0.5);
    return select(x, x - 256.0, x >= 127.5) / 255.0;
}

static uint encode_z16_float(float z) {
    z = min(z, 511.9375);
    return z < as_type<float>(0x3c000800u) ? 0 : (as_type<uint>(z) - 0x3c000000) >> 11;
}
static uint encode_z24_float(float z) { return as_type<uint>(clamp(z, 0.0, 1e30)) >> 7; }

static float fog_factor(float d, constant float *fog) {
    // Larger values stand for infinity and NaN.
    bool endless = abs(d) > 1e20 && (FOG < 3 || fog[1] != 0.0), nan = abs(d) > 1e33;
    if (abs(d) > 1e20) d = 0.0;
    float x = fog[0] - 1.5 + d * fog[1];
    float f = 1.0, unknown = FOG < 4 ? 1.0 : 0.0;
    switch (FOG) {
    case 0: return 1.0;
    case 1: f = fog[0] - 1.0 + d * fog[1]; break;
    case 2: f = fog[0] - 1.0 + abs(d) * fog[1]; break;
    case 3: f = exp2(16.0 * x); break;
    case 4: f = exp2(-16.0 * abs(x)); break;
    default: f = exp2(-32.0 * x * x); break;
    }
    return endless || nan ? unknown : clamp(f, 0.0, 1.0);
}

static bool stippled(constant RopValues &rop, uint2 xy) {
    uint row = 31 - (xy.y & 31);
    return rop.stipple[row / 4][row % 4] >> (xy.x & 24) >> (7 - (xy.x & 7)) & 1;
}

struct Fragment {
    float4 pos [[position]];
    float4 d0 [[user(d0), COLOR_LOOK]];
    float4 d1 [[user(d1), COLOR_LOOK]];
    float4 b0 [[user(b0), COLOR_LOOK]];
    float4 b1 [[user(b1), COLOR_LOOK]];
    float fog [[user(fog), LOOK]];
    float4 t0 [[user(t0), LOOK]];
    float4 t1 [[user(t1), LOOK]];
    float4 t2 [[user(t2), LOOK]];
    float4 t3 [[user(t3), LOOK]];
    float face [[user(face), flat]];
};
