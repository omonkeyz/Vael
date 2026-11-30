#define RS "RootConstants(num32BitConstants=8, b0), SRV(t0), DescriptorTable(SRV(t1)), UAV(u0), StaticSampler(s0, filter=FILTER_MIN_MAG_MIP_LINEAR, addressU=TEXTURE_ADDRESS_WRAP, addressV=TEXTURE_ADDRESS_WRAP)"
cbuffer Draw : register(b0) { uint verts; uint prims; uint links; uint loads; uint spot; uint regs; uint shuffle; uint c7; };
ByteAddressBuffer raw : register(t0);
Texture2D<float4> image : register(t1);
SamplerState smooth : register(s0);
RWByteAddressBuffer made : register(u0);
struct Fat { float4 pos : SV_Position; float4 a[10] : A; };
struct Thin { float4 pos : SV_Position; float4 a[3] : A; };
float4 work(uint v, uint m) {
    uint h = m * 2654435761u + spot * 40503u;
    float2 uv = float2(v & 15, v >> 4) / 16.0 + float2(h & 0xff, (h >> 8) & 0xff) / 256.0;
    float4 acc = float4(v, m, 0, 1) * 0.001;
    for (uint k = 0; k < links; k++) {
        acc += image.SampleLevel(smooth, uv + float2(k * 0.013, k * 0.029), 0);
    }
    float4 r[24];
    [unroll] for (uint i = 0; i < 24; i++) r[i] = acc;
    if (regs) { [unroll] for (uint i = 0; i < 24; i++) r[i] = image.SampleLevel(smooth, uv * 1.7 + float2(i * 0.031, i * 0.017), 0); }
    for (uint j = 0; j < loads; j++) {
        float w = asfloat(raw.Load(((v * 7 + j * 13 + h) & 1023) * 4));
        acc.x += w;
        if (regs) { [unroll] for (uint i = 0; i < 24; i++) r[i] = r[i] * 0.999 + w; }
    }
    if (regs) { [unroll] for (uint i = 0; i < 24; i++) acc += r[i]; }
    return acc;
}
float4 place(uint v, uint m, float4 acc) {
    uint h = (m * 2654435761u + spot * 40503u) & 0xffffu;
    float2 c = float2(h & 0xff, h >> 8) / 128.0 - 1.0;
    float ang = v * 0.37;
    return float4(c + float2(cos(ang), sin(ang)) * 0.004 + acc.zw * 1e-7, 0.5, 1.0);
}
Fat fat_of(uint v, uint m) {
    Fat o;
    float4 acc = work(v, m);
    o.pos = place(v, m, acc);
    [unroll] for (uint i = 0; i < 10; i++) o.a[i] = acc + i;
    return o;
}
Thin thin_of(uint v, uint m) {
    Thin o;
    float4 acc = work(v, m);
    o.pos = place(v, m, acc);
    [unroll] for (uint i = 0; i < 3; i++) o.a[i] = acc + i;
    return o;
}
uint3 corners(uint t, uint nv) {
    if (shuffle == 0) return uint3(t % nv, (t + 1) % nv, (t + 2) % nv);
    if (shuffle == 2) {
        uint i = t / 2 % 15 + t / 30 * 16;
        uint3 c = t % 2 == 0 ? uint3(i, i + 1, i + 16) : uint3(i + 1, i + 17, i + 16);
        return c % nv;
    }
    uint3 k = uint3(t * 3, t * 3 + 1, t * 3 + 2) * 2654435761u;
    return (k >> 9) % nv;
}
#define MESH(NAME, N, T, F, OWN) \
[RootSignature(RS)] \
[numthreads(N, 1, 1)] \
[outputtopology("triangle")] \
void NAME(uint t : SV_GroupIndex, uint g : SV_GroupID, out vertices T vs[N], out indices uint3 tri[N]) { \
    uint nv = min(verts, N); \
    uint np = min(prims, N); \
    if (OWN) { SetMeshOutputCounts(nv, np); } else { SetMeshOutputCounts(N, N); tri[t] = uint3(0, 0, 0); } \
    if (t < np) tri[t] = corners(t, nv); \
    if (t < nv) vs[t] = F##_of(t, g); \
}
MESH(fat128_fixed, 128, Fat, fat, false)
MESH(fat128_own, 128, Fat, fat, true)
MESH(fat64_fixed, 64, Fat, fat, false)
MESH(fat32_fixed, 32, Fat, fat, false)
MESH(fat32_own, 32, Fat, fat, true)
MESH(thin128_fixed, 128, Thin, thin, false)
MESH(thin128_own, 128, Thin, thin, true)
MESH(thin32_fixed, 32, Thin, thin, false)
[RootSignature(RS)]
Fat fat_vertex(uint i : SV_VertexID) {
    return fat_of(i % 128, i / 128);
}
[RootSignature(RS)]
Thin thin_vertex(uint i : SV_VertexID) {
    return thin_of(i % 128, i / 128);
}
[RootSignature(RS)]
float4 fat_pixel(Fat v) : SV_Target {
    float4 s = 0;
    [unroll] for (uint i = 0; i < 10; i++) s += v.a[i];
    return frac(s * 0.01);
}
[RootSignature(RS)]
float4 thin_pixel(Thin v) : SV_Target {
    return frac((v.a[0] + v.a[1] + v.a[2]) * 0.01);
}
[RootSignature(RS)]
[numthreads(128, 1, 1)]
void index_pass(uint t : SV_GroupIndex, uint g : SV_GroupID) {
    uint nv = min(verts, 128);
    uint np = min(prims, 128);
    uint3 c = t < np ? corners(t, nv) + g * 128 : uint3(0, 0, 0);
    made.Store3((c7 + (g * 128 + t) * 3) * 4, c);
}
struct Nothing { float4 pos : SV_Position; };
[RootSignature(RS)]
Nothing index_writer(uint i : SV_VertexID) {
    uint t = i % 128;
    uint g = i / 128;
    uint nv = min(verts, 128);
    uint np = min(prims, 128);
    uint3 c = t < np ? corners(t, nv) + g * 128 : uint3(0, 0, 0);
    made.Store3((c7 + (g * 128 + t) * 3) * 4, c);
    Nothing o;
    o.pos = float4(0, 0, 0.5, 1);
    return o;
}
