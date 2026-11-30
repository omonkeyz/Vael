#define RS "RootConstants(num32BitConstants=16, b0), CBV(b1), SRV(t0), DescriptorTable(SRV(t1))"
cbuffer Draw : register(b0) { uint verts; uint prims; uint spot; uint c3; uint4 pad[3]; };
cbuffer More : register(b1) { float4 tint; };
ByteAddressBuffer raw : register(t0);
Texture2D<float4> image : register(t1);
struct V { float4 pos : SV_Position; float4 a0 : A0; float4 a1 : A1; float4 a2 : A2; float4 a3 : A3; float4 a4 : A4; float4 a5 : A5; float4 a6 : A6; float4 a7 : A7; };
V vertex_of(uint t, uint g) {
    V o;
    uint h = (g * 2654435761u + spot * 40503u) & 0xffffu;
    float2 c = float2(h & 0xff, h >> 8) / 128.0 - 1.0;
    float ang = t * 0.37;
    o.pos = float4(c + float2(cos(ang), sin(ang)) * 0.004, 0.5, 1.0);
    float4 a = float4(t, g, spot, 1) * tint + asfloat(raw.Load(0));
    o.a0 = a; o.a1 = a + 1; o.a2 = a + 2; o.a3 = a + 3; o.a4 = a + 4; o.a5 = a + 5; o.a6 = a + 6; o.a7 = a + 7;
    return o;
}
[RootSignature(RS)]
[numthreads(128, 1, 1)]
[outputtopology("triangle")]
void fixed_counts(uint t : SV_GroupIndex, uint g : SV_GroupID, out vertices V vs[128], out indices uint3 tri[128]) {
    SetMeshOutputCounts(128, 128);
    tri[t] = uint3(0, 0, 0);
    if (t < prims) tri[t] = uint3(t % verts, (t + 1) % verts, (t + 2) % verts);
    if (t < verts) vs[t] = vertex_of(t, g);
}
[RootSignature(RS)]
[numthreads(128, 1, 1)]
[outputtopology("triangle")]
void own_counts(uint t : SV_GroupIndex, uint g : SV_GroupID, out vertices V vs[128], out indices uint3 tri[128]) {
    SetMeshOutputCounts(verts, prims);
    if (t < prims) tri[t] = uint3(t % verts, (t + 1) % verts, (t + 2) % verts);
    if (t < verts) vs[t] = vertex_of(t, g);
}
[RootSignature(RS)]
V vertex(uint i : SV_VertexID) {
    return vertex_of(i % verts, i / verts);
}
[RootSignature(RS)]
float4 pixel(V v) : SV_Target {
    return (v.a0 + v.a1 + v.a2 + v.a3 + v.a4 + v.a5 + v.a6 + v.a7) * 0.01 + image.Load(int3(0, 0, 0));
}
[RootSignature(RS)]
float4 pixel2(V v) : SV_Target {
    return (v.a0 - v.a7) * 0.01 + image.Load(int3(0, 0, 0));
}
#define CRS "UAV(u0), RootConstants(num32BitConstants=4, b2)"
RWByteAddressBuffer sink : register(u0);
cbuffer Step : register(b2) { uint at; uint s1; uint s2; uint s3; };
[RootSignature(CRS)]
[numthreads(64, 1, 1)]
void step(uint t : SV_DispatchThreadID) {
    sink.Store((at * 64 + t) * 4 & 0xfffc, t + at);
}
