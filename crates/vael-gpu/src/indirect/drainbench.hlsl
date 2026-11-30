#define RS "RootFlags(CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED), RootConstants(num32BitConstants=4, b0), SRV(t0), SRV(t1), StaticSampler(s0, filter=FILTER_MIN_MAG_MIP_LINEAR)"
cbuffer Draw : register(b0) { uint links; uint mapped; uint spot; uint base; };
ByteAddressBuffer table : register(t0);
ByteAddressBuffer map : register(t1);
SamplerState lin : register(s0);
struct V { float4 pos : SV_Position; float4 a0 : A0; float4 a1 : A1; float4 a2 : A2; float4 a3 : A3; float4 a4 : A4; float4 a5 : A5; float4 a6 : A6; float4 a7 : A7; float4 a8 : A8; };
uint slot_of(uint key, uint i, uint k) {
    if (mapped == 2) {
        return min(map.Load(((key * 3 + k + i * 24) & 1023) * 4), 999999u);
    }
    if (mapped != 0) {
        uint w = table.Load(((key * 3 + k + i * 24) & 1023) * 4);
        w = min(w, 2097151u);
        uint s = map.Load((w & 4095) * 4);
        return min(s, 999999u);
    }
    return base + ((i + k) & 3);
}
float4 pick(uint slot, float2 uv) {
    Texture2D<float4> t = ResourceDescriptorHeap[NonUniformResourceIndex(slot)];
    return t.SampleLevel(lin, uv, 0);
}
[RootSignature(RS)]
[numthreads(128, 1, 1)]
[outputtopology("triangle")]
void ms(uint t : SV_GroupIndex, uint g : SV_GroupID, out vertices V vs[128], out indices uint3 tri[128]) {
    SetMeshOutputCounts(128, 128);
    float2 uv = float2(t, g & 255) * (1.0 / 128.0);
    uint key = t & 7;
    float4 acc = 0;
    [loop] for (uint i = 0; i < links; i++) {
        float4 s0 = pick(slot_of(key, i, 0), uv);
        float4 s1 = pick(slot_of(key, i, 1), uv.yx);
        float4 s2 = pick(slot_of(key, i, 2), uv * 0.5);
        float4 s = s0 + s1 + s2;
        uv = frac(uv + s.xy * 0.37 + 0.01);
        key = (uint)(s.z * 7.0) & 7;
        acc += s;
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
#define CRS "RootConstants(num32BitConstants=4, b0), UAV(u0)"
RWByteAddressBuffer sink : register(u0);
[RootSignature(CRS)]
[numthreads(64, 1, 1)]
void clamp(uint t : SV_DispatchThreadID) {
    uint v = sink.Load((t & 63) * 4);
    sink.Store((t & 63) * 4, min(v + links, 65535u));
}
