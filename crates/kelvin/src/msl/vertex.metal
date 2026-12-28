// Vertex processing as vs.rs and vertex.rs do it. The generated source defines
// the constants in capitals before this and `shade_vertex` after it.

struct Fetch {
    uint base;
    uint stride;
    // Vertex numbers from here on are outside the array's memory.
    uint count;
    uint pad;
};

struct VsUniforms {
    Fetch arrays[16];
    float2 samples;
    // What makes the largest depth less than 1.
    float depth_scale;
    float clip_min;
    float point_size;
    float line_width;
    // Which facings a line or point of a polygon is drawn for.
    uint keep_front;
    uint keep_back;
    uint front_clockwise;
    uint pad[3];
};

struct Light {
    float4 ambient, diffuse, specular;
    float4 back_ambient, back_diffuse, back_specular;
    float4 half_vector, direction, falloff, spot, position, attenuation;
};

struct Lights {
    Light lights[8];
    float4 scene_ambient, emission, back_scene_ambient, back_emission;
    float4 specular, back_specular;
    float4 fog;
    float4 point[2];
};

struct Vertices {
    const device uchar *vram;
    const device uchar *arena;
    constant VsUniforms &u;
    constant float4 *c;
    constant Lights &l;
    constant float4 *attrs;
};

// The outputs of vertex processing.
struct Raw {
    float4 pos, d0, d1, b0, b1;
    float fog, point;
    float4 t[4];
};

template <uint KIND, uint SIZE, bool ALIGNED>
static float4 fetch(const device uchar *memory, constant Fetch &f, uint i) {
    constexpr uint n = SIZE == 7 ? 3 : SIZE;
    constexpr uint words = KIND == 2 ? n : (KIND == 1 || KIND == 5) ? (n + 1) / 2 : 1;
    uint4 w = 0;
    if (i < f.count) {
        const device uchar *p = memory + (f.base + i * f.stride);
        for (uint k = 0; k < words; k++) {
            if (ALIGNED) {
                w[k] = ((const device uint *)p)[k];
            } else {
                w[k] = uint(p[4 * k]) | uint(p[4 * k + 1]) << 8 | uint(p[4 * k + 2]) << 16 | uint(p[4 * k + 3]) << 24;
            }
        }
    }
    float4 raw;
    if (KIND == 2) {
        raw = as_type<float4>(w);
    } else if (KIND == 1 || KIND == 5) {
        raw = float4(int4(int(w.x) << 16 >> 16, int(w.x) >> 16, int(w.y) << 16 >> 16, int(w.y) >> 16));
        if (KIND == 1) raw = max(raw / 32767.0, -1.0);
    } else if (KIND == 6) {
        int v = int(w.x);
        return float4(float(v << 21 >> 21) / 1023.0, float(v << 10 >> 21) / 1023.0, float(v >> 22) / 511.0, 1.0);
    } else {
        raw = float4(uint4(w.x, w.x >> 8, w.x >> 16, w.x >> 24) & 255) / 255.0;
    }
    float4 v = float4(0.0, 0.0, 0.0, 1.0);
    for (uint k = 0; k < n; k++) v[k] = raw[k];
    if (KIND == 0) v = v.zyxw;
    if (SIZE == 7) v = float4(v.xy, 0.0, v.z);
    return v;
}

static float away_from_zero(float v) {
    float lo = as_type<float>(0x1f800000u), hi = as_type<float>(0x5f800000u);
    return signbit(v) ? min(max(v, -hi), -lo) : max(min(v, hi), lo);
}

static float4 constant_at(constant float4 *c, int row) {
    return row >= 0 && row < 192 ? c[row] : float4(0.0);
}

static float4 ilu_rcp(float x) { return float4(1.0 / x); }
static float4 ilu_rcc(float x) { return float4(away_from_zero(1.0 / x)); }
static float4 ilu_rsq(float x) { return float4(isinf(x) ? 0.0 : 1.0 / sqrt(abs(x))); }
static float4 ilu_exp(float x) { return float4(exp2(floor(x)), x - floor(x), exp2(x), 1.0); }
static float4 ilu_log(float x) {
    if (x == 0.0) return float4(-INFINITY, 1.0, -INFINITY, 1.0);
    float l = log2(abs(x));
    return float4(floor(l), abs(x) / exp2(floor(l)), l, 1.0);
}
static float4 ilu_lit(float4 c) {
    float limit = 128.0 - 1.0 / 256.0;
    float power = clamp(c.w, -limit, limit);
    float specular = c.x > 0.0 ? exp2(mul(power, log2(max(c.y, 0.0)))) : 0.0;
    return float4(1.0, max(c.x, 0.0), specular, 1.0);
}

static float4 times(constant float4 *c, uint at, float4 v) {
    return float4(dot4(v, c[at]), dot4(v, c[at + 1]), dot4(v, c[at + 2]), dot4(v, c[at + 3]));
}

static float length3(float3 v) { return sqrt(dot(v, v)); }
static float3 unit(float3 v) { return v / length3(v); }

static float shine(float x, bool lit, float4 p) {
    if (!lit || x <= -p.x) return 0.0;
    float d = p.y * x + p.z;
    return d == 0.0 ? 10000.0 : d > 0.0 ? clamp((x + p.x) / d, 0.0, 10000.0) : 0.0;
}

static float spot(float s, float4 falloff) {
    if (s <= 0.0 || s <= -falloff.x) return 0.0;
    if (s >= 1.0) return 1.0;
    float d = falloff.y * s + falloff.z;
    return d == 0.0 ? 1.0 : d > 0.0 ? clamp((s + falloff.x) / d, 0.0, 1.0) : 0.0;
}

static float3 pick(uint source, float4 diffuse, float4 specular) {
    return source == 0 ? float3(1.0) : source == 1 ? diffuse.xyz : specular.xyz;
}

static float4 skin(constant float4 *c, uint at, float4 v, float4 weight) {
    if (MATRICES == 0) return times(c, at, v);
    float4 sum = 0.0;
    float left = 1.0;
    for (uint m = 0; m < MATRICES; m++) {
        float w = LAST_WEIGHT && m + 1 == MATRICES ? left : weight[m];
        left -= w;
        sum += times(c, at + 8 * m, v) * w;
    }
    return sum;
}

static void light(thread Raw &o, thread const Vertices &in, float4 eye, float3 normal, float4 diffuse, float4 specular) {
    constant Lights &l = in.l;
    float3 position = eye.xyz / eye.w;
    float4 e = in.c[0x38];
    float3 viewer = LOCAL_EYE ? unit(e.xyz / e.w - position) : float3(0.0);
    for (uint back = 0; back <= uint(TWO_SIDE); back++) {
        uint emission = MATERIALS[4 * back], ambient = MATERIALS[4 * back + 1];
        uint shaded = MATERIALS[4 * back + 2], shiny = MATERIALS[4 * back + 3];
        float4 scene = back ? l.back_scene_ambient : l.scene_ambient;
        float4 glow = back ? l.back_emission : l.emission;
        float4 params = back ? l.back_specular : l.specular;
        float3 n = back ? -normal : normal;
        float3 first;
        if (emission == 0 || ambient == 0) {
            uint from = emission != 0 ? emission : ambient;
            first = scene.xyz + (from == 0 ? float3(0.0) : pick(from, diffuse, specular)) * glow.xyz;
        } else {
            first = pick(emission, diffuse, specular) + pick(ambient, diffuse, specular) * glow.xyz;
        }
        float3 second = 0.0;
        for (uint i = 0; i < 8; i++) {
            uint kind = LIGHTS[i];
            if (kind == 0) continue;
            constant Light &li = l.lights[i];
            float3 to_light, half_vector;
            float fade = 1.0;
            if (kind == 1) {
                to_light = unit(li.direction.xyz);
                half_vector = LOCAL_EYE ? unit(to_light + viewer) : li.half_vector.xyz;
            } else {
                float3 v = li.position.xyz - position;
                float d = length3(v);
                if (d > li.direction.w) continue;
                to_light = unit(v);
                half_vector = unit(to_light + viewer);
                fade = 1.0 / (li.attenuation.x + li.attenuation.y * d + li.attenuation.z * d * d);
            }
            if (kind == 3) fade *= spot(dot(li.spot.xyz, to_light) + li.spot.w, li.falloff);
            float nl = max(dot(n, to_light), 0.0), nh = max(dot(n, half_vector), 0.0);
            float s = shine(nh, nl > 0.0, params);
            float3 a = back ? li.back_ambient.xyz : li.ambient.xyz;
            float3 d = back ? li.back_diffuse.xyz : li.diffuse.xyz;
            float3 h = back ? li.back_specular.xyz : li.specular.xyz;
            first += pick(ambient, diffuse, specular) * (a * fade) + pick(shaded, diffuse, specular) * (d * fade * nl);
            second += pick(shiny, diffuse, specular) * (h * fade * s);
        }
        float alpha = shaded == 0 ? glow.w : shaded == 1 ? diffuse.w : specular.w;
        if (back) {
            o.b0 = float4(first, alpha);
            o.b1 = float4(second, specular.w);
        } else {
            o.d0 = float4(first, alpha);
            o.d1 = float4(second, specular.w);
        }
    }
}

static Raw fixed_function(thread const Vertices &in, thread const float4 *v) {
    constant float4 *c = in.c;
    float4 position = v[0], diffuse = v[3], specular = v[4];
    float4 eye = skin(c, 0x08, position, v[1]);
    float3 normal = skin(c, 0x0c, float4(v[2].xyz, 0.0), v[1]).xyz;
    if (NORMALIZE) normal = unit(normal);

    Raw o;
    o.pos = o.d0 = o.d1 = o.b0 = o.b1 = float4(0.0, 0.0, 0.0, 1.0);
    o.point = 0.0;
    float3 u = INFINITE_VIEWER ? float3(0.0, 0.0, 1.0) : unit(eye.xyz);
    float3 reflected = u - 2.0 * dot(u, normal) * normal;
    for (uint t = 0; t < 4; t++) {
        float4 coord = v[9 + t];
        for (uint i = 0; i < 4; i++) {
            switch (TEXGEN[4 * t + i]) {
            case 1: coord[i] = dot4(c[0x40 + 8 * t + i], eye); break;
            case 2: coord[i] = dot4(c[0x40 + 8 * t + i], position); break;
            case 3: coord[i] = reflected[i % 3] / (2.0 * length3(reflected + float3(0.0, 0.0, 1.0))) + 0.5; break;
            case 4: coord[i] = reflected[i % 3]; break;
            case 5: coord[i] = normal[i % 3]; break;
            default: break;
            }
        }
        if (TEXTURE_MATRIX[t]) coord = times(c, 0x44 + 8 * t, coord);
        o.t[t] = coord;
    }

    if (LIGHTING) {
        light(o, in, eye, normal, diffuse, specular);
    } else {
        o.d0 = diffuse;
        o.d1 = specular;
    }
    if (!TWO_SIDE) {
        o.b0 = v[7];
        o.b1 = v[8];
    }
    if (SPECULAR && !SEPARATE_SPECULAR) {
        if (LIGHTING) {
            o.d0.xyz += o.d1.xyz;
            o.b0.xyz += o.b1.xyz;
        }
        o.d1 = specular;
        if (!TWO_SIDE) {
            o.b1 = v[8];
        } else if (LIGHTING) {
            o.b1 = specular;
        }
    }

    float4 plane = c[0x39];
    switch (FOGGEN) {
    case 0: o.fog = clamp(specular.w, 0.0, 1.0); break;
    case 1: o.fog = length3(eye.xyz); break;
    case 2: o.fog = dot(plane.xyz, eye.xyz) + plane.w; break;
    case 3: o.fog = abs(dot(plane.xyz, eye.xyz) + plane.w); break;
    default: o.fog = v[5].x;
    }

    float4 clip = times(c, 0x00, MATRICES == 0 ? position : eye);
    float w = away_from_zero(clip.w);
    float4 offset = c[0x3b];
    o.pos = float4(clip.x / w + offset.x, clip.y / w + offset.y, clip.z / w, w);
    if (POINT_PARAMS) {
        float4 a = in.l.point[0], b = in.l.point[1];
        float d = length3(times(c, 0x08, position).xyz);
        float low = min(b.w, 63.875), high = min(a.w + low, 63.875);
        float size = 1.0 / sqrt(a.x + a.y * d + a.z * d * d) + b.z;
        o.point = min(max(size * a.w + b.w, low), high);
    }
    return o;
}

static float fog_factor(float d, float4 p) {
    if (!FOG) return 1.0;
    float f, infinite = 1.0;
    if (FOG_MODE == 0) {
        f = p.x + d * p.y - 1.0;
    } else if (FOG_MODE == 1) {
        f = p.x + exp2(d * p.y * 16.0) - 1.5;
        if (FOG_ABS) infinite = 0.0;
    } else {
        f = p.x + exp2(-d * d * p.y * p.y * 32.0) - 1.5;
        infinite = 0.0;
    }
    if (FOG_ABS) f = abs(f);
    if (isinf(d) || isnan(f)) return infinite;
    return clamp(f, -FLT_MAX, FLT_MAX);
}

static float4 first_color(float4 v) { return select(clamp(v, 0.0, 1.0), float4(1.0), isnan(v)); }

static float4 second_color(float4 v) {
    if (!SPECULAR) return float4(0.0, 0.0, 0.0, 1.0);
    v = first_color(v);
    return SPECULAR_ALPHA ? v : float4(v.xyz, 1.0);
}

static Raw shade_vertex(thread const Vertices &in, uint index);

static Raw shade(thread const Vertices &in, uint index) {
    Raw o = shade_vertex(in, index);
    o.pos.xy = trunc(o.pos.xy * 16.0) / 16.0;
    if (!POINT_PARAMS) o.point = in.u.point_size;
    o.d0 = first_color(o.d0);
    o.d1 = second_color(o.d1);
    o.b0 = first_color(o.b0);
    o.b1 = second_color(o.b1);
    o.fog = fog_factor(o.fog, in.l.fog);
    // Samples, times w as the rasterizer wants it.
    o.pos.xy *= in.u.samples;
    o.pos.xyz *= o.pos.w;
    return o;
}

struct Varyings {
    float4 pos [[position]];
#if DEPTH_CLIP
    float clip [[clip_distance]] [1];
#endif
    float4 d0 [[user(d0)]];
    float4 d1 [[user(d1)]];
    float4 b0 [[user(b0)]];
    float4 b1 [[user(b1)]];
    float fog [[user(fog)]];
    float4 t0 [[user(t0)]];
    float4 t1 [[user(t1)]];
    float4 t2 [[user(t2)]];
    float4 t3 [[user(t3)]];
    float face [[user(face)]];
};

static Varyings varyings(thread const Raw &v, constant VsUniforms &u, float face) {
    Varyings o;
    float w = v.pos.w;
    o.pos = float4(v.pos.x / 2048.0 - w, w - v.pos.y / 2048.0, v.pos.z * u.depth_scale, w);
#if DEPTH_CLIP
    o.clip[0] = v.pos.z - min(u.clip_min, 0.0) * w;
#endif
    o.d0 = v.d0;
    o.d1 = v.d1;
    o.b0 = v.b0;
    o.b1 = v.b1;
    o.fog = v.fog;
    o.t0 = v.t[0];
    o.t1 = v.t[1];
    o.t2 = v.t[2];
    o.t3 = v.t[3];
    o.face = face;
    return o;
}

#define VERTEX_ARGS                                                                                                    \
    const device uchar *vram [[buffer(0)]], const device uchar *arena [[buffer(1)]], constant VsUniforms &u [[buffer(2)]], \
        constant float4 *c [[buffer(3)]], constant Lights &l [[buffer(4)]], constant float4 *attrs [[buffer(5)]]

#if !THIN
vertex Varyings vs(uint id [[vertex_id]], VERTEX_ARGS) {
    Vertices in = {vram, arena, u, c, l, attrs};
    return varyings(shade(in, id), u, 1.0);
}
#else
constant float NEAR = 1.0 / 1048576.0;

// A line's ends, or a point twice; see prims.rs.
struct Thin {
    packed_uint2 ends;
    uint flat_vertex;
    packed_uint3 polygon;
};

static Raw mix_raw(thread const Raw &a, thread const Raw &b, float t) {
    Raw o = a;
    o.pos = a.pos + (b.pos - a.pos) * t;
    o.d0 = a.d0 + (b.d0 - a.d0) * t;
    o.d1 = a.d1 + (b.d1 - a.d1) * t;
    o.b0 = a.b0 + (b.b0 - a.b0) * t;
    o.b1 = a.b1 + (b.b1 - a.b1) * t;
    o.fog = a.fog + (b.fog - a.fog) * t;
    for (uint i = 0; i < 4; i++) o.t[i] = a.t[i] + (b.t[i] - a.t[i]) * t;
    return o;
}

vertex Varyings vs(uint id [[vertex_id]], const device Thin *list [[buffer(6)]], VERTEX_ARGS) {
    Vertices in = {vram, arena, u, c, l, attrs};
    Thin thin = list[id / 6];
    constexpr uchar2 corners[6] = {uchar2(0, 0), uchar2(1, 0), uchar2(0, 1), uchar2(0, 1), uchar2(1, 0), uchar2(1, 1)};
    uchar2 corner = corners[id % 6];
    Varyings nothing = {};
    nothing.pos = float4(-2.0, -2.0, 0.0, 1.0);

    float face = 1.0;
    if (POLYGONS) {
        float4 p[3];
        for (uint i = 0; i < 3; i++) {
            p[i] = shade(in, thin.polygon[i]).pos;
            p[i].xy /= p[i].w;
        }
        float area = (p[1].x - p[0].x) * (p[2].y - p[0].y) - (p[2].x - p[0].x) * (p[1].y - p[0].y);
        if ((p[0].w < 0.0) != ((p[1].w < 0.0) != (p[2].w < 0.0))) area = -area;
        bool front = (area > 0.0) == (u.front_clockwise != 0);
        if (area == 0.0 || (front ? u.keep_front : u.keep_back) == 0) return nothing;
        face = front ? 1.0 : 0.0;
    }

    Raw a = shade(in, thin.ends.x);
    if (thin.ends.x == thin.ends.y) {
        if (a.pos.w < NEAR || !(a.point > 0.0)) return nothing;
        float2 at = float2(corner);
        a.pos.xy += (at - 0.5) * a.point * u.samples * a.pos.w;
        if (POINT_SPRITE) a.t[3] = float4(at, 1.0, 1.0);
    } else {
        Raw b = shade(in, thin.ends.y);
        float wa = a.pos.w, wb = b.pos.w;
        if (wa < NEAR && wb < NEAR) return nothing;
        if (wa < NEAR) a = mix_raw(a, b, (NEAR - wa) / (wb - wa));
        else if (wb < NEAR) b = mix_raw(b, a, (NEAR - wb) / (wa - wb));
        float2 d = abs(b.pos.xy / b.pos.w - a.pos.xy / a.pos.w);
        if (d.x == 0.0 && d.y == 0.0) return nothing;
        float2 side = u.line_width * u.samples / 2.0 * (d.x >= d.y ? float2(0.0, 1.0) : float2(1.0, 0.0));
        if (corner.x) a = b;
        a.pos.xy += side * (corner.y ? 1.0 : -1.0) * a.pos.w;
    }
    if (FLAT) {
        Raw f = shade(in, thin.flat_vertex);
        a.d0 = f.d0;
        a.d1 = f.d1;
        a.b0 = f.b0;
        a.b1 = f.b1;
    }
    return varyings(a, u, face);
}
#endif
