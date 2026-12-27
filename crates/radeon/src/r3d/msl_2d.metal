#include <metal_stdlib>
using namespace metal;

struct Args {
    uint dst_base, dst_pitch, dst_end;
    uint x0, y0, bpp;
    // 0 no source, 1 pixels, 2 one bit per pixel.
    uint kind;
    uint src_base, src_pitch, src_end;
    int sx, sy;
    uint swap;
    uint row_bits, lsb_first, transparent, fg, bg;
    uint fill;
    uint rop, mask;
    // As CLR_CMP_CNTL encodes them: 0 none, 1 always, 4 equal, 5 not equal.
    uint cmp_src, cmp_src_ref, cmp_dst, cmp_dst_ref, cmp_mask;
    uint pat_on[2];
    uint pat[64];
};

static uint load(const device uchar *p, uint at, uint bpp) {
    switch (bpp) {
    case 1: return p[at];
    case 2: return *(const device ushort *)(p + at);
    default: return *(const device uint *)(p + at);
    }
}

static void store(device uchar *p, uint at, uint bpp, uint v) {
    switch (bpp) {
    case 1: p[at] = uchar(v); break;
    case 2: *(device ushort *)(p + at) = ushort(v); break;
    default: *(device uint *)(p + at) = v; break;
    }
}

static uint fetch(const device uchar *src, constant Args &a, uint2 id) {
    int col = a.sx + int(id.x), row = a.sy + int(id.y);
    if (col < 0 || row < 0) return 0;
    uint at = a.src_base + uint(row) * a.src_pitch + uint(col) * a.bpp;
    if (a.swap == 0 && at % a.bpp == 0 && at + a.bpp <= a.src_end) return load(src, at, a.bpp);
    uint v = 0;
    for (uint b = 0; b < a.bpp; b++) {
        uint i = (at + b) ^ a.swap;
        if (i < a.src_end) v |= uint(src[i]) << (8 * b);
    }
    return v;
}

kernel void plain(device uchar *dst [[buffer(0)]], constant Args &a [[buffer(1)]],
                  const device uchar *src [[buffer(2)]], uint2 id [[thread_position_in_grid]]) {
    uint at = a.dst_base + (a.y0 + id.y) * a.dst_pitch + (a.x0 + id.x) * a.bpp;
    if (at + a.bpp > a.dst_end) return;
    store(dst, at, a.bpp, a.kind == 1 ? fetch(src, a, id) : a.fill);
}

static bool holds(uint f, uint v, uint r) {
    return f == 1 || (f == 4 && v == r) || (f == 5 && v != r);
}

kernel void mix(device uchar *dst [[buffer(0)]], constant Args &a [[buffer(1)]],
                const device uchar *src [[buffer(2)]], uint2 id [[thread_position_in_grid]]) {
    uint k = (id.y & 7) * 8 + (id.x & 7);
    if ((a.pat_on[k / 32] >> (k % 32) & 1) == 0) return;
    uint p = a.pat[k], s = 0;
    if (a.kind == 1) {
        s = fetch(src, a, id);
    } else if (a.kind == 2) {
        uint bit = uint(a.sy + int(id.y)) * a.row_bits + uint(a.sx + int(id.x));
        uint word = bit / 32 < a.src_end ? ((const device uint *)src)[bit / 32] : 0;
        uint i = bit % 32;
        uint shift = a.lsb_first ? i : (i & ~7u) | (7 - (i & 7));
        if (word >> shift & 1) s = a.fg;
        else if (a.transparent) return;
        else s = a.bg;
    }
    uint at = a.dst_base + (a.y0 + id.y) * a.dst_pitch + (a.x0 + id.x) * a.bpp;
    if (at + a.bpp > a.dst_end) return;
    uint d = load(dst, at, a.bpp);
    if (holds(a.cmp_src, s & a.cmp_mask, a.cmp_src_ref) || holds(a.cmp_dst, d & a.cmp_mask, a.cmp_dst_ref)) return;
    uint r = 0;
    for (uint i = 0; i < 8; i++) {
        if (a.rop >> i & 1) r |= (i & 4 ? p : ~p) & (i & 2 ? s : ~s) & (i & 1 ? d : ~d);
    }
    store(dst, at, a.bpp, (r & a.mask) | (d & ~a.mask));
}
