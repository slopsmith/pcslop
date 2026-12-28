// Texture sampling for the fragment shaders, compiled once and linked into
// them: naming a texture type in each pipeline's source would cost its
// compile about 0.1 s.

template <typename T>
struct Unit {
    T image;
    sampler s;
    // The same with a white border.
    sampler white;
    // A8R8G8B8.
    uint border;
    float bias;
    // Wrap modes for the lookups that apply them here, a byte for each axis.
    uint wrap;
    float nudge[3];
    uint pad[4];
};

static float4 edge_color(uint c) {
    return float4((c >> 16) & 255, (c >> 8) & 255, c & 255, c >> 24) / 255.0;
}

static float3 finite(float3 at) { return select(float3(0.0), at, isfinite(at)); }

template <typename T>
static float3 place(const device Unit<T> &u, float3 at) { return finite(at) + float3(u.nudge[0], u.nudge[1], u.nudge[2]); }

[[visible]] float4 tex_flat(const device uchar *unit, float3 at) {
    const device auto &u = *(const device Unit<texture2d<float>> *)unit;
    return u.image.sample(u.s, place(u, at).xy, bias(u.bias));
}

// The border is black in one sampler and white in the other, so their
// difference is how much of it is in the result.
template <typename T, typename C>
static float4 with_border(const device Unit<T> &u, C at) {
    float4 black = u.image.sample(u.s, at, bias(u.bias)), white = u.image.sample(u.white, at, bias(u.bias));
    return black + (white - black) * edge_color(u.border);
}

[[visible]] float4 tex_flat_border(const device uchar *unit, float3 at) {
    const device auto &u = *(const device Unit<texture2d<float>> *)unit;
    return with_border(u, place(u, at).xy);
}

[[visible]] float4 tex_volume(const device uchar *unit, float3 at) {
    const device auto &u = *(const device Unit<texture3d<float>> *)unit;
    return u.image.sample(u.s, place(u, at), bias(u.bias));
}

[[visible]] float4 tex_volume_border(const device uchar *unit, float3 at) {
    const device auto &u = *(const device Unit<texture3d<float>> *)unit;
    return with_border(u, place(u, at));
}

[[visible]] float4 tex_cube(const device uchar *unit, float3 at) {
    const device auto &u = *(const device Unit<texturecube<float>> *)unit;
    return u.image.sample(u.s, at, bias(u.bias));
}

// Kernels lie on the texel that has the point: `convolve` in texture.rs.
[[visible]] float4 tex_convolve(const device uchar *unit, float3 at, bool quincunx) {
    constexpr float3 five[5] = {{0.0, 0.0, 0.5}, {-1.0, 0.0, 0.125}, {1.0, 0.0, 0.125}, {-1.0, 1.0, 0.125}, {1.0, 1.0, 0.125}};
    constexpr float3 four[4] = {{-0.5, -0.5, 0.25}, {0.5, -0.5, 0.25}, {-0.5, 0.5, 0.25}, {0.5, 0.5, 0.25}};
    const device auto &u = *(const device Unit<texture2d<float>> *)unit;
    float2 size = float2(u.image.get_width(), u.image.get_height());
    float2 on = floor(place(u, at).xy * size) + 0.5;
    float4 sum = 0.0;
    for (int i = 0; i < (quincunx ? 5 : 4); i++) {
        float3 tap = quincunx ? five[i] : four[i];
        float2 p = (on + tap.xy) / size;
        float4 t = u.image.sample(u.s, p, level(0));
        if (u.wrap >> 24) {
            t += (u.image.sample(u.white, p, level(0)) - t) * edge_color(u.border);
        }
        sum += t * tap.z;
    }
    return sum;
}

static bool wrap(uint mode, int size, thread int &i) {
    switch (mode & 255) {
    case 0: i = ((i % size) + size) % size; return true;
    case 1: {
        int m = ((i % (2 * size)) + 2 * size) % (2 * size);
        i = m < size ? m : 2 * size - 1 - m;
        return true;
    }
    case 3:
        if (i < 0 || i >= size) return false;
    default: i = clamp(i, 0, size - 1); return true;
    }
}

static bool passes(uint func, float a, float b) {
    switch (func) {
    case 0: return false;
    case 1: return a < b;
    case 2: return a == b;
    case 3: return a <= b;
    case 4: return a > b;
    case 5: return a != b;
    case 6: return a >= b;
    default: return true;
    }
}

[[visible]] float4 tex_shadow(const device uchar *unit, float3 at, float z, uint func, bool smooth) {
    const device auto &u = *(const device Unit<texture2d<float>> *)unit;
    int2 size = int2(u.image.get_width(), u.image.get_height());
    float2 p = place(u, at).xy * float2(size) - (smooth ? 0.5 : 0.0);
    float2 base = floor(p), part = smooth ? p - base : float2(0.0);
    float sum = 0.0;
    for (int i = 0; i < (smooth ? 4 : 1); i++) {
        int x = int(base.x) + (i & 1), y = int(base.y) + (i >> 1);
        float2 w = select(1.0 - part, part, bool2(i & 1, i >> 1));
        float v = edge_color(u.border).x;
        if (wrap(u.wrap, size.x, x) & wrap(u.wrap >> 8, size.y, y)) v = u.image.read(uint2(x, y)).x;
        sum += passes(func, v, z) ? w.x * w.y : 0.0;
    }
    return float4(sum);
}
