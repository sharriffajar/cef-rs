#include <metal_stdlib>
using namespace metal;

static float luma(float3 c) {
    return clamp(16.0 + (0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b) * 219.0, 0.0, 255.0);
}
static float2 chroma(float3 c) {
    float u = 128.0 + (-0.114572 * c.r - 0.385428 * c.g + 0.5 * c.b) * 224.0;
    float v = 128.0 + (0.5 * c.r - 0.454153 * c.g - 0.045847 * c.b) * 224.0;
    return clamp(float2(u, v), 0.0, 255.0);
}
static uint pack4(float a, float b, float c, float d) {
    uint ua = uint(a + 0.5) & 0xFFu;
    uint ub = uint(b + 0.5) & 0xFFu;
    uint uc = uint(c + 0.5) & 0xFFu;
    uint ud = uint(d + 0.5) & 0xFFu;
    return ua | (ub << 8) | (uc << 16) | (ud << 24);
}

// Each thread converts one 4x2 texel tile into 2 Y words + 1 UV word (BT.709).
kernel void nv12_convert(texture2d<float, access::read> src [[texture(0)]],
                         device uint *out [[buffer(0)]],
                         constant uint2 &size [[buffer(1)]],
                         uint2 gid [[thread_position_in_grid]]) {
    uint2 tile = gid * uint2(4, 2);
    if (tile.x + 4 > size.x || tile.y + 2 > size.y) return;
    float3 r0c0 = src.read(tile + uint2(0, 0)).rgb;
    float3 r0c1 = src.read(tile + uint2(1, 0)).rgb;
    float3 r0c2 = src.read(tile + uint2(2, 0)).rgb;
    float3 r0c3 = src.read(tile + uint2(3, 0)).rgb;
    float3 r1c0 = src.read(tile + uint2(0, 1)).rgb;
    float3 r1c1 = src.read(tile + uint2(1, 1)).rgb;
    float3 r1c2 = src.read(tile + uint2(2, 1)).rgb;
    float3 r1c3 = src.read(tile + uint2(3, 1)).rgb;
    out[(tile.y * size.x + tile.x) / 4] = pack4(luma(r0c0), luma(r0c1), luma(r0c2), luma(r0c3));
    out[((tile.y + 1) * size.x + tile.x) / 4] = pack4(luma(r1c0), luma(r1c1), luma(r1c2), luma(r1c3));
    float2 uv0 = chroma((r0c0 + r0c1 + r1c0 + r1c1) * 0.25);
    float2 uv1 = chroma((r0c2 + r0c3 + r1c2 + r1c3) * 0.25);
    out[(size.x * size.y + (tile.y / 2) * size.x + tile.x) / 4] =
        pack4(uv0.x, uv0.y, uv1.x, uv1.y);
}
