#define RS "RootFlags(CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED), RootConstants(num32BitConstants=4, b0), SRV(t0), SRV(t1)"
cbuffer Draw : register(b0) { uint steps; uint seed; uint spot; uint base; };
ByteAddressBuffer data : register(t0);
ByteAddressBuffer map : register(t1);
struct V { float4 pos : SV_Position; float4 a0 : A0; float4 a1 : A1; float4 a2 : A2; float4 a3 : A3; float4 a4 : A4; float4 a5 : A5; float4 a6 : A6; float4 a7 : A7; float4 a8 : A8; };
float lmul(float a, float b) { return (a == 0.0f || b == 0.0f) ? 0.0f : a * b; }
float lmulk(float a, float k) { return a == 0.0f ? 0.0f : a * k; }
float lmin(float a, float b) { return min(abs(a), abs(b)) == 0.0f ? 0.0f : a * b; }
[RootSignature(RS)]
[numthreads(128, 1, 1)]
[outputtopology("triangle")]
void ms(uint t : SV_GroupIndex, uint g : SV_GroupID, out vertices V vs[128], out indices uint3 tri[128]) {
    SetMeshOutputCounts(128, 128);
    uint lane = (t + g * 128 + seed) & 1023;
    float f[8];
    uint u[8];
    [unroll] for (uint k = 0; k < 8; k++) {
        u[k] = data.Load(((lane + k * 131) & 1023) * 4) | 1;
        f[k] = asfloat((u[k] & 0x007fffff) | 0x3f800000) * (((u[k] >> 9) & 7) == 0 ? 0.0f : 1.0f);
    }
    float x = f[0] + 0.5f;
    uint y = u[1];
    float4 acc = 0;
    [loop] for (uint i = 0; i < steps; i++) {
        [unroll] for (uint j = 0; j < 16; j++) {
#if VARIANT == 1
            x = x * f[j & 7];
#elif VARIANT == 2
            x = lmul(x, f[j & 7]);
#elif VARIANT == 3
            x = lmul(x, asfloat(base + j));
#elif VARIANT == 4
            x = lmulk(x, 1.0f + j * 0.0625f);
#elif VARIANT == 5
            x = mad(x, f[j & 7], f[(j + 3) & 7]);
#elif VARIANT == 6
            y = (uint)(((uint64_t)y * u[j & 7]) >> 32) + u[(j + 1) & 7];
#elif VARIANT == 7
            y = data.Load((y & 1023) * 4) + j;
#elif VARIANT == 8
            {
                uint a = (y & 255) * 16;
                uint p = data.Load(a) + data.Load(a + 4) + data.Load(a + 8) + data.Load(a + 12);
                y = p + j;
            }
#elif VARIANT == 9
            {
                uint a = (y & 255) * 16;
                uint4 q = data.Load4(a);
                y = q.x + q.y + q.z + q.w + j;
            }
#elif VARIANT == 10
            {
                uint w = min(data.Load((y & 1023) * 4), 2097151u);
                uint s = min(map.Load((w & 1023) * 4), 999999u);
                ByteAddressBuffer b = ResourceDescriptorHeap[NonUniformResourceIndex(s)];
                y = b.Load(((y >> 3) & 1023) * 4) + j;
            }
#elif VARIANT == 11
            {
                uint s = min(base + (data.Load((y & 1023) * 4) & 3), 999999u);
                ByteAddressBuffer b = ResourceDescriptorHeap[NonUniformResourceIndex(s)];
                y = b.Load(((y >> 3) & 1023) * 4) + j;
            }
#elif VARIANT == 12
            x = lmin(x, f[j & 7]);
#elif VARIANT == 13
            y = y * u[j & 7] + u[(j + 1) & 7];
#endif
        }
        acc += float4(x, asfloat(y), x, asfloat(y));
    }
    uint h = (g * 2654435761u + (t >> 2) * 40503u + spot * 977u) & 0xffffu;
    float2 c = float2(h & 0xff, h >> 8) / 128.0 - 1.0;
    float ang = t * 0.37;
    V o;
    o.pos = float4(c + float2(cos(ang), sin(ang)) * 0.002, 0.5, 1.0);
    o.a0 = acc; o.a1 = acc + 1; o.a2 = acc + 2; o.a3 = acc + 3; o.a4 = acc + 4; o.a5 = acc + 5; o.a6 = acc + 6; o.a7 = acc + 7; o.a8 = acc + 8;
    vs[t] = o;
    uint b = t & ~3u;
    tri[t] = uint3(b, b + 1, b + 2);
}
[RootSignature(RS)]
float4 ps(V v) : SV_Target {
    return (v.a0 + v.a1 + v.a2 + v.a3 + v.a4 + v.a5 + v.a6 + v.a7 + v.a8) * 0.01;
}
