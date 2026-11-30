#define RS "RootConstants(num32BitConstants=6, b0), UAV(u0)"
cbuffer Step : register(b0) { uint own; uint readFrom; uint writeTo; uint step; uint work; uint readMask; };
RWByteAddressBuffer mem : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void cs(uint t : SV_DispatchThreadID) {
    uint v = mem.Load((own + t) * 4);
    if (readFrom != 0xffffffffu) {
        v ^= mem.Load((readFrom + (t & readMask)) * 4) * 2654435761u;
    }
    [loop] for (uint i = 0; i < work; i++) {
        v = v * 1664525u + 1013904223u + step;
    }
    mem.Store((own + t) * 4, v);
    if (writeTo != 0xffffffffu) {
        mem.Store((writeTo + t) * 4, v);
    }
}
