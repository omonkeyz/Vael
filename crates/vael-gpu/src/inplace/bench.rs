use std::ffi::c_void;

use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D_FEATURE_LEVEL_12_0, ID3DBlob};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::s;
use windows_sys::Win32::System::Memory as mem;

use super::{From, MEM_WRITE_WATCH, Rig, buffer_desc, open, place};

const READ: &str = "#define RS \"RootConstants(num32BitConstants=2, b0), SRV(t0), UAV(u0)\"\n\
cbuffer C : register(b0) { uint count; uint slot; };\n\
ByteAddressBuffer src : register(t0);\n\
RWByteAddressBuffer dst : register(u0);\n\
[RootSignature(RS)]\n\
[numthreads(256, 1, 1)]\n\
void main(uint3 id : SV_DispatchThreadID) {\n\
    uint4 acc = 0;\n\
    for (uint i = id.x; i < count; i += 256u * 4096u) acc ^= src.Load4(i * 16u);\n\
    dst.InterlockedXor(slot * 4u, acc.x ^ acc.y ^ acc.z ^ acc.w);\n\
}\n";

pub(crate) fn card() -> Option<ID3D12Device> {
    unsafe {
        let factory: IDXGIFactory6 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).ok()?;
        let adapter: IDXGIAdapter1 = factory.EnumAdapterByGpuPreference(0, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE).ok()?;
        let desc = adapter.GetDesc1().ok()?;
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            return None;
        }
        let mut device: Option<ID3D12Device> = None;
        D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).ok()?;
        device
    }
}

pub(crate) fn pattern(at: *mut u8, bytes: usize, seed: u32) -> u32 {
    let words = at.cast::<u32>();
    let mut all = 0u32;
    for i in 0..bytes / 4 {
        let v = (i as u32).wrapping_mul(2_654_435_761).wrapping_add(seed);
        unsafe { words.add(i).write_volatile(v) };
        all ^= v;
    }
    all
}

pub(crate) fn expected(bytes: usize, seed: u32) -> u32 {
    (0..bytes / 4).fold(0u32, |all, i| all ^ (i as u32).wrapping_mul(2_654_435_761).wrapping_add(seed))
}

pub(crate) struct Reader {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    stamps: ID3D12QueryHeap,
    ticks: f64,
}

impl Reader {
    pub(crate) fn new(rig: &Rig) -> windows::core::Result<Reader> {
        let mut code: Option<ID3DBlob> = None;
        unsafe {
            D3DCompile(READ.as_ptr().cast(), READ.len(), s!("zcread"), None, None, s!("main"), s!("cs_5_1"), 0, 0, &mut code, None)?;
            let code = code.ok_or_else(windows::core::Error::empty)?;
            let bytes = std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize());
            let root: ID3D12RootSignature = rig.device.CreateRootSignature(0, bytes)?;
            let pso = rig.device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() },
                ..Default::default()
            })?;
            let mut stamps: Option<ID3D12QueryHeap> = None;
            rig.device.CreateQueryHeap(&D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 2, NodeMask: 0 }, &mut stamps)?;
            let ticks = rig.queue.GetTimestampFrequency()? as f64;
            Ok(Reader { root, pso, stamps: stamps.ok_or_else(windows::core::Error::empty)?, ticks })
        }
    }

    pub(crate) fn read(&self, rig: &mut Rig, gpu: u64, bytes: usize, times: u32) -> windows::core::Result<(f64, Vec<u32>)> {
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let mut out: Option<ID3D12Resource> = None;
        unsafe {
            rig.device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &buffer_desc(256, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS), D3D12_RESOURCE_STATE_UNORDERED_ACCESS, None, &mut out)?
        };
        let out = out.ok_or_else(windows::core::Error::empty)?;
        let back = rig.committed(D3D12_HEAP_TYPE_READBACK, 512, D3D12_RESOURCE_STATE_COPY_DEST)?;
        let (root, pso, stamps) = (self.root.clone(), self.pso.clone(), self.stamps.clone());
        let target = unsafe { out.GetGPUVirtualAddress() };
        rig.run(|list| unsafe {
            list.SetComputeRootSignature(&root);
            list.SetPipelineState(&pso);
            list.SetComputeRootShaderResourceView(1, gpu);
            list.SetComputeRootUnorderedAccessView(2, target);
            list.SetComputeRoot32BitConstant(0, (bytes / 16) as u32, 0);
            list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
            for t in 0..times {
                list.SetComputeRoot32BitConstant(0, t, 1);
                list.Dispatch(4096, 1, 1);
            }
            list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
            list.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &back, 0);
            let barrier = D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                Anonymous: D3D12_RESOURCE_BARRIER_0 { UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: std::mem::transmute_copy(&out) }) },
                ..Default::default()
            };
            let to_copy = D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                Anonymous: D3D12_RESOURCE_BARRIER_0 {
                    Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                        pResource: std::mem::transmute_copy(&out),
                        Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                        StateBefore: D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        StateAfter: D3D12_RESOURCE_STATE_COPY_SOURCE,
                    }),
                },
                ..Default::default()
            };
            list.ResourceBarrier(&[barrier, to_copy]);
            list.CopyBufferRegion(&back, 256, &out, 0, 256);
        })?;
        let mut data = std::ptr::null_mut();
        unsafe {
            back.Map(0, None, Some(&mut data))?;
            let at = data.cast::<u64>();
            let ms = (at.add(1).read() - at.read()) as f64 * 1000.0 / self.ticks;
            let slots = std::slice::from_raw_parts(data.cast::<u8>().add(256).cast::<u32>(), times as usize).to_vec();
            back.Unmap(0, None);
            Ok((ms, slots))
        }
    }
}

pub(crate) fn custom(device: &ID3D12Device, bytes: u64, page: D3D12_CPU_PAGE_PROPERTY, pool: D3D12_MEMORY_POOL) -> windows::core::Result<(ID3D12Resource, *mut u8)> {
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_CUSTOM, CPUPageProperty: page, MemoryPoolPreference: pool, ..Default::default() };
    mapped(device, &heap, bytes)
}

pub(crate) fn upload_heap(device: &ID3D12Device, bytes: u64) -> windows::core::Result<(ID3D12Resource, *mut u8)> {
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_GPU_UPLOAD, ..Default::default() };
    mapped(device, &heap, bytes)
}

fn mapped(device: &ID3D12Device, heap: &D3D12_HEAP_PROPERTIES, bytes: u64) -> windows::core::Result<(ID3D12Resource, *mut u8)> {
    let mut buffer: Option<ID3D12Resource> = None;
    unsafe {
        device.CreateCommittedResource(heap, D3D12_HEAP_FLAG_NONE, &buffer_desc(bytes, D3D12_RESOURCE_FLAG_NONE), D3D12_RESOURCE_STATE_COMMON, None, &mut buffer)?;
        let buffer = buffer.ok_or_else(windows::core::Error::empty)?;
        let mut data = std::ptr::null_mut();
        buffer.Map(0, None, Some(&mut data))?;
        Ok((buffer, data.cast()))
    }
}

pub(crate) fn upload_supported(device: &ID3D12Device) -> bool {
    let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS16::default();
    unsafe { device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS16, (&raw mut options).cast(), size_of_val(&options) as u32) }.is_ok()
        && options.GPUUploadHeapSupported.as_bool()
}

fn best_ms(mut f: impl FnMut()) -> f64 {
    (0..3)
        .map(|_| {
            let t = std::time::Instant::now();
            f();
            t.elapsed().as_secs_f64() * 1000.0
        })
        .fold(f64::MAX, f64::min)
}

fn copy_ms(rig: &mut Rig, to: &ID3D12Resource, from: &ID3D12Resource, bytes: u64) -> f64 {
    let mut best = f64::MAX;
    for _ in 0..3 {
        let t = std::time::Instant::now();
        rig.run(|list| unsafe { list.CopyBufferRegion(to, 0, from, 0, bytes) }).expect("copy");
        best = best.min(t.elapsed().as_secs_f64() * 1000.0);
    }
    best
}

#[test]
#[ignore = "the card: run through gpurun.ps1"]
fn card_zero_copy_bench() {
    const MB: usize = 64;
    let bytes = MB << 20;
    let Some(device) = card() else {
        eprintln!("no card");
        return;
    };
    let mut rig = Rig::new(&device).expect("rig");
    let reader = Reader::new(&rig).expect("reader");
    let seed = 0x5eed_0001;
    let want = expected(bytes, seed);
    let mut lines = Vec::new();
    let check = |name: &str, rig: &mut Rig, gpu: u64, lines: &mut Vec<String>| {
        let (one, s1) = reader.read(rig, gpu, bytes, 1).expect("read");
        let (one_b, _) = reader.read(rig, gpu, bytes, 1).expect("read");
        let (four, s4) = reader.read(rig, gpu, bytes, 4).expect("read");
        assert_eq!(s1[0], want, "{name}: the GPU read other bytes than the CPU wrote");
        assert!(s4.iter().all(|&v| v == want), "{name}: a later read differs");
        lines.push(format!("{name}: GPU reads {MB} MB in {:.2} ms once, {:.2} ms per read of 4 in a row", one.min(one_b), four / 4.0));
    };

    let source = unsafe { mem::VirtualAlloc(std::ptr::null(), bytes, mem::MEM_RESERVE | mem::MEM_COMMIT, mem::PAGE_READWRITE) }.cast::<u8>();
    assert!(!source.is_null());
    pattern(source, bytes, seed);

    let (vram_up, vram_up_at) = custom(&device, bytes as u64, D3D12_CPU_PAGE_PROPERTY_WRITE_BACK, D3D12_MEMORY_POOL_L0).expect("staging");
    let staging_write = best_ms(|| unsafe { std::ptr::copy_nonoverlapping(source, vram_up_at, bytes) });
    let vram = {
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let mut b: Option<ID3D12Resource> = None;
        unsafe { device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &buffer_desc(bytes as u64, D3D12_RESOURCE_FLAG_NONE), D3D12_RESOURCE_STATE_COMMON, None, &mut b) }.expect("vram");
        b.expect("vram")
    };
    let up_copy = copy_ms(&mut rig, &vram, &vram_up, bytes as u64);
    check("VRAM (today's card side)", &mut rig, unsafe { vram.GetGPUVirtualAddress() }, &mut lines);
    lines.push(format!(
        "old path for {MB} MB: CPU copies title memory into the PC-side copy {staging_write:.2} ms, the card copies it to VRAM {up_copy:.2} ms (wall, with submit and wait)"
    ));
    check("PC-side copy, write-back L0 (today's PC copy)", &mut rig, unsafe { vram_up.GetGPUVirtualAddress() }, &mut lines);

    let title = unsafe { mem::VirtualAlloc(std::ptr::null(), bytes, mem::MEM_RESERVE | mem::MEM_COMMIT | MEM_WRITE_WATCH, mem::PAGE_READWRITE) }.cast::<u8>();
    assert!(!title.is_null());
    pattern(title, bytes, seed);
    let started = std::time::Instant::now();
    let heap = open(&device, From::Part(title as usize, bytes)).expect("open title memory");
    let open_ms = started.elapsed().as_secs_f64() * 1000.0;
    let placed = place(&device, &heap, 0, bytes as u64).expect("place");
    check("title memory in place (opened private memory)", &mut rig, unsafe { placed.GetGPUVirtualAddress() }, &mut lines);
    let title_write = best_ms(|| unsafe { std::ptr::copy_nonoverlapping(source, title, bytes) });
    lines.push(format!("title memory in place: opened in {open_ms:.1} ms; the title's CPU writes {MB} MB into it in {title_write:.2} ms"));
    let fresh = 0x5eed_0077;
    let fresh_want = pattern(title, bytes, fresh);
    let (_, got) = reader.read(&mut rig, unsafe { placed.GetGPUVirtualAddress() }, bytes, 1).expect("read");
    assert_eq!(got[0], fresh_want, "bytes written right before the submission");
    lines.push("title memory in place: bytes the CPU wrote right before the submission are what the GPU read".to_owned());
    drop((placed, heap));

    let (wc, wc_at) = custom(&device, bytes as u64, D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE, D3D12_MEMORY_POOL_L0).expect("wc");
    let wc_write = best_ms(|| unsafe { std::ptr::copy_nonoverlapping(source, wc_at, bytes) });
    check("write-combined L0", &mut rig, unsafe { wc.GetGPUVirtualAddress() }, &mut lines);
    lines.push(format!("write-combined L0: CPU writes {MB} MB in {wc_write:.2} ms"));

    if upload_supported(&device) {
        let (bar, bar_at) = upload_heap(&device, bytes as u64).expect("gpu upload heap");
        let bar_write = best_ms(|| unsafe { std::ptr::copy_nonoverlapping(source, bar_at, bytes) });
        check("VRAM the CPU maps (GPU upload heap)", &mut rig, unsafe { bar.GetGPUVirtualAddress() }, &mut lines);
        lines.push(format!("VRAM the CPU maps: CPU writes {MB} MB in {bar_write:.2} ms; address {:p}", bar_at));
        let small = 4 << 10;
        let read_back = best_ms(|| {
            let mut sink = vec![0u8; small];
            unsafe { std::ptr::copy_nonoverlapping(bar_at, sink.as_mut_ptr(), small) };
            std::hint::black_box(&sink);
        });
        lines.push(format!("VRAM the CPU maps: CPU reads 4 KiB of it back in {read_back:.3} ms"));
    } else {
        lines.push("VRAM the CPU maps: not offered here".to_owned());
    }
    unsafe {
        mem::VirtualFree(source.cast::<c_void>(), 0, mem::MEM_RELEASE);
        mem::VirtualFree(title.cast::<c_void>(), 0, mem::MEM_RELEASE);
    }
    for l in &lines {
        eprintln!("zc bench: {l}");
    }
}
