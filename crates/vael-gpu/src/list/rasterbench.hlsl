#define RS "RootFlags(CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED), RootConstants(num32BitConstants=4, b0), StaticSampler(s0, filter=FILTER_MIN_MAG_MIP_LINEAR)"
cbuffer Draw : register(b0) { uint links; uint spot; uint base; uint size; };
SamplerState lin : register(s0);
struct V { float4 pos : SV_Position; float4 a0 : A0; float4 a1 : A1; float4 a2 : A2; nointerpolation uint who : W; };
float4 pick(uint slot, float2 uv) {
    Texture2D<float4> t = ResourceDescriptorHeap[NonUniformResourceIndex(slot)];
    return t.SampleLevel(lin, uv, 0);
}
[RootSignature(RS)]
[numthreads(128, 1, 1)]
[outputtopology("triangle")]
void ms(uint t : SV_GroupIndex, uint g : SV_GroupID, out vertices V vs[128], out indices uint3 tri[42]) {
    SetMeshOutputCounts(126, 42);
    float2 uv = float2(t, g & 255) * (1.0 / 128.0);
    uint key = t & 7;
    float4 acc = 0;
    [loop] for (uint i = 0; i < links; i++) {
        float4 s0 = pick(base + ((key + i) & 3), uv);
        float4 s1 = pick(base + ((key + i + 1) & 3), uv.yx);
        float4 s = s0 + s1;
        uv = frac(uv + s.xy * 0.37 + 0.01);
        key = (uint)(s.z * 7.0) & 7;
        acc += s;
    }
    uint p = t / 3;
    uint h = (g * 2654435761u + p * 40503u + spot * 977u) & 0xffffffu;
    float2 c = float2(h & 0xfff, (h >> 12) & 0xfff) / 2048.0 - 1.0;
    float ang = (t % 3) * 2.0944 + (h & 63) * 0.1;
    float z = 0.25 + 0.5 * frac((h * 0.00013) + spot * 0.0371);
    V o;
    o.pos = float4(c + float2(cos(ang), sin(ang)) * 0.18, z, 1.0);
    o.a0 = acc * 1e-6; o.a1 = acc * 2e-6; o.a2 = acc * 3e-6;
    o.who = spot;
    if (t < 126) { vs[t] = o; }
    if (t < 42) { tri[t] = uint3(t * 3, t * 3 + 1, t * 3 + 2); }
}
[RootSignature(RS)]
float4 ps(V v) : SV_Target {
    float k = (float)(v.who & 255) / 255.0;
    return float4(k, frac(k * 3.7), frac(k * 9.1), 0.5) + (v.a0.x + v.a1.y + v.a2.z) * 1e-3;
}
