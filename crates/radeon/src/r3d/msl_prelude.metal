// The alpha test, depth and stencil, blending, the ROP and colour packing,
// ported from raster.rs so both backends draw the same pixels, reading and
// writing the VRAM buffer. The S_ macros are the draw's back end state,
// which msl.rs bakes in. msl_tex.metal samples textures.

struct ColourDesc {
    uint offset, pitch;
    uint pad[2];
};

struct Uniforms {
    float4 consts[32];
    TexDesc tex[16];
    ColourDesc cb[4];
    float4 constant_colour;
    uint ncb, has_depth, depth_base, depth_pitch, z16;
    uint zb_cntl, cb_clear, cb_clear_value, zs_cntl;
    uint stencil_ref[2];
    float depth_scale, depth_bias;
    int clips[16];
    uint clip_rule, alpha_func;
    float alpha_ref;
    uint vram_size;
    uint fog;
    float fog_factor;
    float fog_colour[3];
    float poly[4];
};

[[visible]] extern float4 sample_tex(constant TexDesc &t, const device uchar *images, const device uchar *samplers, float4 coords, uint op);
[[visible]] extern float4 sample_tex_grad(constant TexDesc &t, const device uchar *images, const device uchar *samplers, float4 coords, float2 dx, float2 dy, uint op);

// Zero times anything is zero, tested on the bits so fast math keeps it.
static float mulz(float a, float b) {
    return (as_type<uint>(a) << 1) == 0 || (as_type<uint>(b) << 1) == 0 ? 0.0 : a * b;
}

static float presub(uint op, float a, float b) {
    return op == 0 ? 1.0 - 2.0 * a : op == 1 ? b - a : op == 2 ? b + a : 1.0 - a;
}

static float3 presub3(uint op, float3 a, float3 b) {
    return float3(presub(op, a.x, b.x), presub(op, a.y, b.y), presub(op, a.z, b.z));
}

static float omod(float v, uint m) {
    switch (m) {
    case 1: return v * 2.0;
    case 2: return v * 4.0;
    case 3: return v * 8.0;
    case 4: return v / 2.0;
    case 5: return v / 4.0;
    case 6: return v / 8.0;
    default: return v;
    }
}

static float3 omod(float3 v, uint m) {
    return float3(omod(v.x, m), omod(v.y, m), omod(v.z, m));
}

static bool inside_clip(constant Uniforms &u, int x, int y) {
    if (S_CLIP_ALL) return true;
    uint n = 0;
    for (uint k = 0; k < 4; k++) {
        if (x >= u.clips[4 * k] && x <= u.clips[4 * k + 2] && y >= u.clips[4 * k + 1] && y <= u.clips[4 * k + 3]) n |= 1u << k;
    }
    return (u.clip_rule >> n) & 1;
}

static bool test(uint func, uint v, uint r) {
    switch (func) {
    case 0: return false;
    case 1: return v < r;
    case 2: return v <= r;
    case 3: return v == r;
    case 4: return v >= r;
    case 5: return v > r;
    case 6: return v != r;
    default: return true;
    }
}

static uint stencil_op(uint op, uint s, uint r) {
    switch (op) {
    case 1: return 0;
    case 2: return r;
    case 3: return min(s + 1, 255u);
    case 4: return s == 0 ? 0 : s - 1;
    case 5: return ~s & 0xff;
    case 6: return (s + 1) & 0xff;
    case 7: return (s - 1) & 0xff;
    default: return s;
    }
}

static uint read_px(device uchar *v, uint a, uint bpp) {
    if (bpp == 4) return *(device uint *)(v + a);
    if (bpp == 2) return *(device ushort *)(v + a);
    return v[a];
}

static void write_px(device uchar *v, uint a, uint bpp, uint x) {
    if (bpp == 4) *(device uint *)(v + a) = x;
    else if (bpp == 2) *(device ushort *)(v + a) = ushort(x);
    else v[a] = uchar(x);
}

static bool depth_stencil(constant Uniforms &u, device uchar *vram, uint x, uint y, float z, bool front) {
    if (!S_HAS_DEPTH || (S_ZB & 3) == 0) return true;
    uint bpp = S_Z16 ? 2 : 4;
    uint a = u.depth_base + (y * u.depth_pitch + x) * bpp;
    if (a + bpp > u.vram_size) return true;
    if (S_CB_CLEAR) {
        write_px(vram, a, bpp, u.cb_clear_value);
        return true;
    }
    uint old = read_px(vram, a, bpp);
    float ds = u.depth_scale != 0.0 ? u.depth_scale : 16777215.0;
    uint z24 = uint(clamp(round(z * ds + u.depth_bias), 0.0, 16777215.0));
    uint zval = S_Z16 ? z24 >> 8 : z24;
    uint zold = S_Z16 ? old & 0xffff : old >> 8;
    bool z_on = (S_ZB & 2) != 0;
    bool z_pass = !z_on || test(S_ZS & 7, zval, zold);
    bool stencil_on = (S_ZB & 1) != 0 && !S_Z16;
    uint nv = old;
    bool pass = z_pass;
    if (stencil_on) {
        bool back = (S_ZB & (1 << 4)) != 0 && !front;
        uint func = (S_ZS >> (back ? 15 : 3)) & 7;
        uint fail_op = (S_ZS >> (back ? 18 : 6)) & 7;
        uint zpass_op = (S_ZS >> (back ? 21 : 9)) & 7;
        uint zfail_op = (S_ZS >> (back ? 24 : 12)) & 7;
        uint refmask = u.stencil_ref[back ? 1 : 0];
        uint ref = refmask & 0xff, mask = (refmask >> 8) & 0xff, wmask = (refmask >> 16) & 0xff;
        uint s = old & 0xff;
        bool s_pass = test(func, ref & mask, s & mask);
        uint op = !s_pass ? fail_op : !z_pass ? zfail_op : zpass_op;
        uint ns = stencil_op(op, s, ref);
        nv = (nv & ~wmask) | (ns & wmask);
        pass = s_pass && z_pass;
    }
    if (pass && z_on && (S_ZB & 4) != 0) nv = S_Z16 ? zval : (zval << 8) | (nv & 0xff);
    if (nv != old) write_px(vram, a, bpp, nv);
    return pass;
}

static float factor(uint f, uint k, float4 s, float4 d, float4 cc, bool alpha) {
    float sa = s.w, da = d.w;
    switch (f) {
    case 1: case 32: return 0.0;
    case 2: case 33: return 1.0;
    case 3: case 34: return s[k];
    case 4: case 35: return 1.0 - s[k];
    case 5: case 38: case 12: return sa;
    case 6: case 39: case 13: return 1.0 - sa;
    case 7: case 40: return da;
    case 8: case 41: return 1.0 - da;
    case 9: case 36: return d[k];
    case 10: case 37: return 1.0 - d[k];
    case 11: case 42: return alpha ? 1.0 : min(sa, 1.0 - da);
    case 43: return cc[k];
    case 44: return 1.0 - cc[k];
    case 45: return cc.w;
    case 46: return 1.0 - cc.w;
    default: return 1.0;
    }
}

static float combine(uint cntl, uint k, float4 s, float4 d, float4 cc, bool clamps) {
    uint comb = (cntl >> 12) & 7, fs = (cntl >> 16) & 63, fd = (cntl >> 24) & 63;
    if (comb == 4) return min(s[k], d[k]);
    if (comb == 5) return max(s[k], d[k]);
    bool alpha = k == 3;
    float a = s[k] * factor(fs, k, s, d, cc, alpha);
    float dfac = fs == 12 ? 1.0 - s.w : fs == 13 ? s.w : factor(fd, k, s, d, cc, alpha);
    float b = d[k] * dfac;
    float v = (comb == 0 || comb == 1) ? a + b : (comb == 2 || comb == 3) ? a - b : b - a;
    return clamps && comb % 2 == 0 ? clamp(v, 0.0, 1.0) : v;
}

static uint rop2(uint r, uint s, uint d) {
    uint out = 0;
    if (r & 1) out |= ~s & ~d;
    if (r & 2) out |= ~s & d;
    if (r & 4) out |= s & ~d;
    if (r & 8) out |= s & d;
    return out;
}

static float4 blend_fog(constant Uniforms &u, float4 c, float value) {
    if (!(S_FOG & 1)) return c;
    float amount;
    switch ((S_FOG >> 1) & 3) {
    case 0: amount = value; break;
    case 1: amount = 1.0 - exp2(-16.0 * value); break;
    case 2: amount = 1.0 - exp2(-16.0 * value * value); break;
    default: amount = u.fog_factor; break;
    }
    amount = clamp(amount, 0.0, 1.0);
    return float4(mix(c.xyz, float3(u.fog_colour[0], u.fog_colour[1], u.fog_colour[2]), amount), c.w);
}

static void backend(constant Uniforms &u, device uchar *vram, device atomic_uint *counter, uint x, uint y, thread const float4 *colours, float z, bool front) {
    if (S_ALPHA & (1 << 11)) {
        const uint alpha_to_z[8] = {0, 1, 3, 2, 5, 6, 4, 7};
        uint func = alpha_to_z[(S_ALPHA >> 8) & 7];
        float alpha = colours[0].w;
        bool pass = S_ALPHA_FLOAT ? test(func, uint(alpha > u.alpha_ref) + uint(alpha >= u.alpha_ref), 1)
                                  : test(func, uint(round(clamp(alpha, 0.0, 1.0) * 255.0)), u.alpha_func & 0xff);
        if (!pass) return;
    }
    if (!depth_stencil(u, vram, x, y, z, front)) return;
    atomic_fetch_add_explicit(counter, 1, memory_order_relaxed);
    for (uint i = 0; i < S_NCB; i++) {
        uint layout = S_LAYOUT(i), sel = S_OUT(i);
        bool fp = (layout >> 24) & 1;
        uint w[4] = {layout & 63, (layout >> 6) & 63, (layout >> 12) & 63, (layout >> 18) & 63};
        uint bytes = (w[0] + w[1] + w[2] + w[3]) / 8, words = (bytes + 3) / 4, bpp = min(bytes, 4u);
        uint a = u.cb[i].offset + (y * u.cb[i].pitch + x) * bytes;
        if (a + bytes > u.vram_size) continue;
        float4 colour = colours[(sel >> 1) & 3];
        if (sel & 1) {
            float3 c = clamp(colour.xyz, 0.0, 1.0);
            colour.xyz = select(1.055 * pow(c, 1.0 / 2.4) - 0.055, c * 12.92, c <= 0.0031308);
        }
        float4 src;
        for (uint k = 0; k < 4; k++) {
            uint s = (sel >> (8 + 2 * k)) & 3;
            src[k] = colour[s == 0 ? 3 : s - 1];
        }
        if (!fp) src = clamp(src, 0.0, 1.0);
        uint old[4] = {0, 0, 0, 0};
        for (uint n = 0; n < words; n++) old[n] = read_px(vram, a + 4 * n, bpp);
        float4 dst = float4(0, 0, 0, 1);
        uint shift = 0;
        for (uint k = 0; k < 4 && w[k] != 0; k++) {
            uint mx = 0xffffffffu >> (32 - w[k]);
            uint v = (old[shift / 32] >> (shift % 32)) & mx;
            dst[k] = !fp ? float(v) / float(mx) : w[k] == 16 ? float(as_type<half>(ushort(v))) : as_type<float>(v);
            shift += w[k];
        }
        float4 out = src;
        if (S_BLEND & 1) {
            for (uint k = 0; k < 4; k++) {
                uint cntl = (k == 3 && (S_BLEND & 2)) ? S_ABLEND : S_BLEND;
                out[k] = combine(cntl, k, src, dst, u.constant_colour, !fp);
            }
        }
        uint packed[4] = {0, 0, 0, 0}, mask[4] = {0, 0, 0, 0};
        shift = 0;
        for (uint k = 0; k < 4 && w[k] != 0; k++) {
            uint mx = 0xffffffffu >> (32 - w[k]);
            uint v = !fp ? uint(round(clamp(out[k], 0.0, 1.0) * float(mx))) : w[k] == 16 ? uint(as_type<ushort>(half(out[k]))) : as_type<uint>(out[k]);
            packed[shift / 32] |= v << (shift % 32);
            if ((S_MASKS >> (4 * i)) & (1u << k)) mask[shift / 32] |= mx << (shift % 32);
            shift += w[k];
        }
        for (uint n = 0; n < words; n++) {
            if (S_ROP & 4) packed[n] = rop2((S_ROP >> 8) & 15, packed[n], old[n]);
            uint nv = (old[n] & ~mask[n]) | (packed[n] & mask[n]);
            if (nv != old[n]) write_px(vram, a + 4 * n, bpp, nv);
        }
    }
}

// As Raster::offset_depth in raster.rs, whose slopes are per 1/16 pixel.
static float poly_offset(constant Uniforms &u, float z, bool front) {
    if ((S_POLY & (front ? 1u : 2u)) == 0) return z;
    float scale = front ? u.poly[0] : u.poly[2], offset = front ? u.poly[1] : u.poly[3];
    float ds = u.depth_scale != 0.0 ? u.depth_scale : 16777215.0;
    float slope = max(abs(dfdx(z)), abs(dfdy(z))) / 16.0;
    return z + (scale * slope * ds + offset) / ds;
}
