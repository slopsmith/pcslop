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
    float pad[3];
};

struct RopValues {
    float4 blend_color;
    uint4 windows[8];
    float clip_min, clip_max;
    float offset_scale, offset_bias;
    uint reference, stencil_mask, stencil_write;
    uint pad;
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
[[visible]] extern float4 tex_convolve(const device uchar *unit, float3 at);
[[visible]] extern float4 tex_cube(const device uchar *unit, float3 at);
[[visible]] extern float4 tex_volume(const device uchar *unit, float3 at);
[[visible]] extern float4 tex_volume_border(const device uchar *unit, float3 at);
[[visible]] extern float4 tex_shadow(const device uchar *unit, float3 at, float z, uint func, bool smooth);

constant uint UNIT_BYTES = 64;

static float3 sign3(float3 x) {
    x *= 255.0;
    return select(x, x - 256.0, x >= 128.0) / 127.0;
}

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
    return select(x, x - 256.0, x >= 128.0) / 255.0;
}

static uint encode_z16_float(float z) {
    z = min(z, 511.9375);
    return z < as_type<float>(0x3c000800u) ? 0 : (as_type<uint>(z) - 0x3c000000) >> 11;
}
static uint encode_z24_float(float z) { return as_type<uint>(clamp(z, 0.0, 1e30)) >> 7; }

struct Fragment {
    float4 pos [[position]];
    float4 d0 [[user(d0) COLOR_FLAT]];
    float4 d1 [[user(d1) COLOR_FLAT]];
    float4 b0 [[user(b0) COLOR_FLAT]];
    float4 b1 [[user(b1) COLOR_FLAT]];
    float fog [[user(fog)]];
    float4 t0 [[user(t0)]];
    float4 t1 [[user(t1)]];
    float4 t2 [[user(t2)]];
    float4 t3 [[user(t3)]];
    float face [[user(face), flat]];
};
