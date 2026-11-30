#define RS "RootConstants(num32BitConstants=4, b0), UAV(u0), UAV(u1), UAV(u2), DescriptorTable(UAV(u3, numDescriptors=1)), UAV(u4)"
cbuffer K : register(b0) { uint k; uint size; uint which; uint spin; };
RWStructuredBuffer<uint> A : register(u0);
RWStructuredBuffer<uint> B : register(u1);
RWStructuredBuffer<uint> C : register(u2);
RWByteAddressBuffer T : register(u3);
RWByteAddressBuffer R : register(u4);
uint slow(uint v) {
    [loop] for (uint i = 0; i < spin; i++) {
        v = v * 1664525u + 1013904223u;
    }
    return v;
}
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void cs(uint i : SV_DispatchThreadID) {
    if (i >= size * size) {
        return;
    }
    uint pad = slow(i) & 0x80000000u;
    if (which == 0) {
        A[i] = A[i] * 3u + k + pad;
    } else {
        C[i] = C[i] * 7u + k + pad;
    }
}
[RootSignature(RS)]
float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
}
[RootSignature(RS)]
void ps(float4 p : SV_Position) {
    uint i = (uint)p.y * size + (uint)p.x;
    uint pad = slow(i) & 0x80000000u;
    uint add = which == 0 ? A[i] : C[i];
    B[i] = B[i] * 5u + add + pad;
}
[RootSignature(RS)]
void ps_slots(float4 p : SV_Position) {
    uint i = (uint)p.y * size + (uint)p.x;
    uint n = size * size;
    uint r = which & 0xffffu;
    uint w = which >> 16;
    uint pad = slow(i) & 0x80000000u;
    A[w * n + i] = A[w * n + i] * 5u + A[r * n + i] + k + pad;
}
[RootSignature(RS)]
void ps_table(float4 p : SV_Position) {
    uint i = (uint)p.y * size + (uint)p.x;
    uint n = size * size;
    uint r = which & 0xffffu;
    uint w = which >> 16;
    uint pad = slow(i) & 0x80000000u;
    T.Store((w * n + i) * 4, T.Load((w * n + i) * 4) * 5u + T.Load((r * n + i) * 4) + k + pad);
}
[RootSignature(RS)]
void ps_root(float4 p : SV_Position) {
    uint i = (uint)p.y * size + (uint)p.x;
    uint n = size * size;
    uint r = which & 0xffffu;
    uint w = which >> 16;
    uint pad = slow(i) & 0x80000000u;
    R.Store((w * n + i) * 4, R.Load((w * n + i) * 4) * 5u + R.Load((r * n + i) * 4) + k + pad);
}
