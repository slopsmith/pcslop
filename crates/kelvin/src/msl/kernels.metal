// Work outside of render passes: texture decoding as texture.rs does it,
// clears of swizzled surfaces, copies and fills.

static uint deposit(uint v, uint mask) {
    uint out = 0;
    for (; mask != 0; mask &= mask - 1, v >>= 1) {
        if (v & 1) out |= mask & -mask;
    }
    return out;
}

struct Decode {
    // Byte offset of the level's data, and of the palette in the arena.
    uint at, palette;
    // Zero for swizzled images.
    uint pitch;
    uint width, height;
    uint mask_x, mask_y, mask_z;
    uint texel, layout, signs;
    uint level, face;
    uint pad[3];
};

static float4 argb(uint v) { return float4((v >> 16) & 255, (v >> 8) & 255, v & 255, v >> 24) / 255.0; }

static float4 yuv(int y, int d, int e) {
    int c = 298 * (y - 16);
    d -= 128;
    e -= 128;
    int3 v = int3(c + 409 * e, c - 100 * d - 208 * e, c + 516 * d);
    return float4(float3(clamp((v + 128) >> 8, 0, 255)) / 255.0, 1.0);
}

static float field(uint w, uint at, uint n) {
    uint most = (1u << n) - 1;
    return float((w >> at) & most) / float(most);
}

static float4 color(uint texel, uint w) {
    float y = field(w, 0, 8), h = field(w, 8, 8);
    switch (texel) {
    case 0: return float4(y, y, y, 1.0);
    case 1: return float4(y);
    case 2: return float4(field(w, 10, 5), field(w, 5, 5), field(w, 0, 5), field(w, 15, 1));
    case 3: return float4(field(w, 10, 5), field(w, 5, 5), field(w, 0, 5), 1.0);
    case 4: return float4(field(w, 8, 4), field(w, 4, 4), field(w, 0, 4), field(w, 12, 4));
    case 5: return float4(field(w, 11, 5), field(w, 5, 6), field(w, 0, 5), 1.0);
    case 7: return argb(w | 0xff000000);
    case 9: return float4(y, h, y, h);
    case 10: return float4(1.0, 1.0, 1.0, y);
    case 11: return float4(y, y, y, h);
    case 12: return float4(field(w, 10, 6), field(w, 5, 5), field(w, 0, 5), 1.0);
    case 13: return float4(h, y, y, h);
    case 16: return float4(float(w));
    case 17: return float4(w == 0 ? 0.0 : as_type<float>((w << 11) + 0x3c000000));
    case 18: return float4(float(w >> 8));
    case 19: return float4(as_type<float>(w >> 8 << 7));
    case 20: return float4(0.0, float(w) / 65535.0, 0.0, 0.0);
    case 21: return argb(w).zyxw;
    case 22: return argb((w >> 24) | ((w >> 8) & 0xff00) | ((w << 8) & 0xff0000) | (w << 24));
    case 23: return argb(w).wxyz;
    case 24: return float4(float(w >> 16) / 65535.0, float(w & 0xffff) / 65535.0, 0.0, 0.0);
    default: return argb(w);
    }
}

static float4 dxt(const device uchar *data, constant Decode &d, uint3 id) {
    uint bytes = d.layout == 2 ? 8 : 16;
    uint wide = (d.width + 3) / 4, high = (d.height + 3) / 4;
    const device uchar *block = data + ((id.z * high + id.y / 4) * wide + id.x / 4) * bytes;
    const device ushort *ends = (const device ushort *)(block + bytes - 8);
    float4 a = color(5, ends[0]), b = color(5, ends[1]);
    uint n = (id.y % 4) * 4 + id.x % 4;
    uint pick = ((uint(ends[2]) | uint(ends[3]) << 16) >> (2 * n)) & 3;
    bool four = ends[0] > ends[1] || d.layout != 2;
    float4 c = a;
    if (pick == 1) c = b;
    if (pick == 2) c = four ? (a * 2.0 + b) / 3.0 : (a + b) / 2.0;
    if (pick == 3) c = four ? (a + b * 2.0) / 3.0 : float4(0.0);
    if (d.layout == 3) c.w = float((block[n / 2] >> (4 * (n % 2))) & 15) / 15.0;
    if (d.layout == 4) {
        float from = float(block[0]) / 255.0, to = float(block[1]) / 255.0;
        uint bit = 16 + 3 * n;
        uint two = uint(block[bit / 8]) | (bit / 8 < 7 ? uint(block[bit / 8 + 1]) << 8 : 0);
        uint k = (two >> (bit % 8)) & 7;
        float f = float(k);
        c.w = k == 0 ? from : k == 1 ? to
            : block[0] > block[1] ? ((8.0 - f) * from + (f - 1.0) * to) / 7.0
            : k == 6 ? 0.0 : k == 7 ? 1.0 : ((6.0 - f) * from + (f - 1.0) * to) / 5.0;
    }
    return c;
}

static float4 texel_at(const device uchar *memory, const device uchar *arena, constant Decode &d, uint3 id) {
    const device uchar *data = memory + d.at;
    float4 c;
    if (d.layout >= 2) {
        c = dxt(data, d, id);
    } else if (d.texel == 14 || d.texel == 15) {
        const device uchar *row = data + id.y * d.pitch;
        uint pair = (id.x & ~1u) * 2, y = 2 * id.x;
        c = d.texel == 14 ? yuv(row[y], row[pair + 1], row[pair + 3]) : yuv(row[y + 1], row[pair], row[pair + 2]);
    } else {
        bool one = d.texel <= 1 || d.texel == 8 || d.texel == 10;
        bool four = d.texel == 6 || d.texel == 7 || d.texel == 18 || d.texel == 19 || d.texel >= 21;
        uint bytes = one ? 1 : four ? 4 : 2;
        uint at = d.layout == 1 ? id.y * d.pitch + id.x * bytes
                                : (deposit(id.x, d.mask_x) | deposit(id.y, d.mask_y) | deposit(id.z, d.mask_z)) * bytes;
        uint w = one ? uint(data[at]) : four ? *(const device uint *)(data + at) : uint(*(const device ushort *)(data + at));
        c = d.texel == 8 ? argb(((const device uint *)(arena + d.palette))[w]) : color(d.texel, w);
    }
    if (d.signs != 0) {
        // Half the range up, as `biased` in texture.rs.
        bool wide = d.texel == 20 || d.texel == 24;
        float most = wide ? 65535.0 : 255.0;
        float4 b = fmod(rint(c * most) + (wide ? 32768.0 : 128.0), most + 1.0) / most;
        c = select(c, b, wide ? bool4(d.signs & 8, d.signs & 2, 0, 0) : bool4(d.signs & 1, d.signs & 2, d.signs & 4, d.signs & 8));
    }
    return c;
}

#define DECODE_ARGS                                                                               \
    const device uchar *memory [[buffer(0)]], const device uchar *arena [[buffer(1)]],            \
        constant Decode &d [[buffer(2)]], uint3 id [[thread_position_in_grid]]

kernel void decode_flat(texture2d<float, access::write> to [[texture(0)]], DECODE_ARGS) {
    to.write(texel_at(memory, arena, d, id), id.xy, d.level);
}

kernel void decode_cube(texturecube<float, access::write> to [[texture(0)]], DECODE_ARGS) {
    to.write(texel_at(memory, arena, d, id), id.xy, d.face, d.level);
}

kernel void decode_volume(texture3d<float, access::write> to [[texture(0)]], DECODE_ARGS) {
    to.write(texel_at(memory, arena, d, id), id, d.level);
}

struct Rect {
    uint src, dst;
    uint src_pitch, dst_pitch;
    // For fills and clears.
    uint value, mask;
    uint bytes;
    uint mask_x, mask_y;
    uint x, y;
    uint end;
};

static void put(device uchar *to, uint bytes, uint value) {
    if (bytes == 1) *to = uchar(value);
    else if (bytes == 2) *(device ushort *)to = ushort(value);
    else *(device uint *)to = value;
}

static uint get(const device uchar *from, uint bytes) {
    return bytes == 1 ? uint(*from) : bytes == 2 ? uint(*(const device ushort *)from) : *(const device uint *)from;
}

kernel void copy(const device uchar *from [[buffer(0)]], device uchar *to [[buffer(1)]], constant Rect &r [[buffer(2)]],
                 uint2 id [[thread_position_in_grid]]) {
    uint x = id.x * r.bytes;
    put(to + r.dst + id.y * r.dst_pitch + x, r.bytes, get(from + r.src + id.y * r.src_pitch + x, r.bytes));
}

kernel void fill(device uchar *to [[buffer(1)]], constant Rect &r [[buffer(2)]], uint2 id [[thread_position_in_grid]]) {
    put(to + r.dst + id.y * r.dst_pitch + id.x * r.bytes, r.bytes, r.value);
}

// Changes the bits in `mask` of a surface's pixels, swizzled or not.
kernel void clear(device uchar *to [[buffer(1)]], constant Rect &r [[buffer(2)]], uint2 id [[thread_position_in_grid]]) {
    uint x = id.x + r.x, y = id.y + r.y;
    uint at = r.dst + ((r.mask_x | r.mask_y) ? (deposit(x, r.mask_x) | deposit(y, r.mask_y)) * r.bytes : y * r.dst_pitch + x * r.bytes);
    if (at + r.bytes > r.end) return;
    device uchar *p = to + at;
    put(p, r.bytes, (r.mask == ~0u ? 0 : get(p, r.bytes) & ~r.mask) | (r.value & r.mask));
}
