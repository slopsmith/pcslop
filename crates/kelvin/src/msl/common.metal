#include <metal_stdlib>
using namespace metal;

// Anything times zero is zero, also infinity.
static float mul(float a, float b) { return a == 0.0 || b == 0.0 ? 0.0 : a * b; }
static float3 mul(float3 a, float3 b) { return select(a * b, float3(0.0), a == 0.0 || b == 0.0); }
static float4 mul(float4 a, float4 b) { return select(a * b, float4(0.0), a == 0.0 || b == 0.0); }
static float dot3(float4 a, float4 b) { return mul(a.x, b.x) + mul(a.y, b.y) + mul(a.z, b.z); }
static float dot4(float4 a, float4 b) { return dot3(a, b) + mul(a.w, b.w); }

// GL's comparison functions, numbered from 0.
static bool compare(uint func, float a, float b) {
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

static bool compare(uint func, uint a, uint b) {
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
