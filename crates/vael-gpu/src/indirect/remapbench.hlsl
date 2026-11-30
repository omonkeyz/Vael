#define PRS "RootFlags(CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED), RootConstants(num32BitConstants=16, b3), StaticSampler(s0, filter=FILTER_MIN_MAG_MIP_LINEAR)"
cbuffer Picks : register(b3) { uint4 picked[4]; };
SamplerState linear_sampler : register(s0);
struct Q { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
[RootSignature(PRS)]
Q screen(uint i : SV_VertexID) {
    Q o;
    float2 p = float2((i << 1) & 2, i & 2);
    o.pos = float4(p * float2(2, -2) + float2(-1, 1), 0.5, 1);
    o.uv = p;
    return o;
}
uint slot_of(uint k) {
    uint4 v = picked[k >> 2];
    uint s = (k & 3) == 0 ? v.x : (k & 3) == 1 ? v.y : (k & 3) == 2 ? v.z : v.w;
    return min(s, 999999u);
}
uint mapped(uint s) {
    ByteAddressBuffer map = ResourceDescriptorHeap[min(999996u, 999999u)];
    return min(map.Load(min(s, 2097151u) << 2), 999999u);
}
float4 picks(float2 uv, uint n, bool remap) {
    float4 acc = 0;
    [loop] for (uint k = 0; k < n; k++) {
        uint s = slot_of(k);
        if (remap) s = mapped(s);
        Texture2D<float4> t = ResourceDescriptorHeap[s];
        acc += t.SampleLevel(linear_sampler, uv + k * 0.013, 0);
    }
    return acc;
}
[RootSignature(PRS)]
float4 picks4(Q q) : SV_Target { return picks(q.uv, 4, false); }
[RootSignature(PRS)]
float4 picks4_mapped(Q q) : SV_Target { return picks(q.uv, 4, true); }
[RootSignature(PRS)]
float4 picks15(Q q) : SV_Target { return picks(q.uv, 15, false); }
[RootSignature(PRS)]
float4 picks15_mapped(Q q) : SV_Target { return picks(q.uv, 15, true); }
#define HRS "RootFlags(CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED | SAMPLER_HEAP_DIRECTLY_INDEXED), RootConstants(num32BitConstants=16, b0)"
cbuffer User : register(b0) { uint4 user[4]; };
struct C { float4 pos : SV_Position; float2 uv : TEXCOORD0; float4 tint : COLOR0; };
[RootSignature(HRS)]
C cover(uint i : SV_VertexID) {
    C o;
    float2 p = float2((i << 1) & 2, i & 2);
    o.pos = float4(p * float2(2, -2) + float2(-1, 1), 0.5, 1);
    o.uv = p * 4;
    o.tint = float4(1, 1, 1, 0.75);
    return o;
}
float legacy(float a, float b) { return (a == 0 || b == 0) ? 0 : a * b; }
void cutout(C c, bool remap, bool exact) {
    uint base = user[2].x;
    ByteAddressBuffer scale = ResourceDescriptorHeap[min((user[2].y + 32) >> 5, 999999u)];
    ByteAddressBuffer slots = ResourceDescriptorHeap[min((base + 1856) >> 5, 999999u)];
    ByteAddressBuffer limit = ResourceDescriptorHeap[min((base + 1024) >> 5, 999999u)];
    uint picked = slots.Load(user[3].z) & 0x7ffffffu;
    uint slot = remap ? mapped(picked) : min(picked, 999999u);
    Texture2D<float4> t = ResourceDescriptorHeap[slot];
    SamplerState s = SamplerDescriptorHeap[67];
    float alpha = t.Sample(s, c.uv).w;
    float a = asfloat(scale.Load(0));
    float m = exact ? legacy(legacy(c.tint.w, a) * 2, alpha) : c.tint.w * a * 2 * alpha;
    if (asfloat(limit.Load(16)) > m) discard;
}
[RootSignature(HRS)]
void cutout_mapped(C c) { cutout(c, true, true); }
[RootSignature(HRS)]
void cutout_plain(C c) { cutout(c, false, true); }
[RootSignature(HRS)]
void cutout_ideal(C c) { cutout(c, false, false); }
