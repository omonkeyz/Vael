const SOURCE: &str = include_str!("chainbench.hlsl");

use std::path::PathBuf;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::{D3D_FEATURE_LEVEL_12_0, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

const DRAWS: u32 = 156;
const GROUPS: u32 = 9;
const RUNS: usize = 9;
const BASE: u32 = 40;
const SIZE: u32 = 1024;

const VARIANTS: [(u32, &str, u32); 14] = [
    (0, "nothing in the loop", 1),
    (1, "multiply", 1),
    (2, "legacy multiply, both tested (the lowering)", 1),
    (3, "legacy multiply, a uniform factor", 1),
    (4, "legacy multiply, a constant factor", 1),
    (12, "legacy multiply, min of magnitudes tested", 1),
    (5, "multiply-add", 1),
    (13, "integer multiply-add", 1),
    (6, "mul_hi through a 64-bit multiply", 1),
    (7, "dependent dword load", 1),
    (8, "dependent 4 dword loads", 1),
    (9, "dependent 4-dword load", 1),
    (10, "heap pick through table and map", 1),
    (11, "heap pick through table only", 1),
];

fn dxc() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("VAEL_DXC") {
        return Some(p.into());
    }
    let kits = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut found: Vec<PathBuf> = std::fs::read_dir(&kits)
        .ok()?
        .filter_map(Result::ok)
        .map(|e| e.path().join(r"x64\dxc.exe"))
        .filter(|p| p.exists())
        .collect();
    found.sort();
    found.pop()
}

fn compile(entry: &str, target: &str, variant: u32) -> Option<Vec<u8>> {
    let dir = std::env::current_exe().ok()?.parent()?.join("chainbench");
    std::fs::create_dir_all(&dir).ok()?;
    let source = dir.join("chainbench.hlsl");
    std::fs::write(&source, SOURCE).ok()?;
    let out = dir.join(format!("{entry}{variant}.cso"));
    let ran = std::process::Command::new(dxc()?)
        .args(["-nologo", "-O3", "-HV", "2021", "-T", target, "-E", entry])
        .arg(format!("-DVARIANT={variant}"))
        .arg("-Fo")
        .arg(&out)
        .arg(&source)
        .output()
        .ok()?;
    if !ran.status.success() {
        eprintln!("{}", String::from_utf8_lossy(&ran.stderr));
        return None;
    }
    std::fs::read(out).ok()
}

#[repr(C, align(8))]
struct Sub<T>(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE, T);

#[repr(C)]
struct Stream {
    root: Sub<*mut std::ffi::c_void>,
    ms: Sub<D3D12_SHADER_BYTECODE>,
    ps: Sub<D3D12_SHADER_BYTECODE>,
    blend: Sub<D3D12_BLEND_DESC>,
    mask: Sub<u32>,
    raster: Sub<D3D12_RASTERIZER_DESC>,
    targets: Sub<D3D12_RT_FORMAT_ARRAY>,
    samples: Sub<DXGI_SAMPLE_DESC>,
}

fn code(b: &[u8]) -> D3D12_SHADER_BYTECODE {
    D3D12_SHADER_BYTECODE { pShaderBytecode: b.as_ptr().cast(), BytecodeLength: b.len() }
}

unsafe fn buffer(device: &ID3D12Device2, size: u64, kind: D3D12_HEAP_TYPE, state: D3D12_RESOURCE_STATES) -> ID3D12Resource {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut out: Option<ID3D12Resource> = None;
    unsafe {
        device
            .CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() }, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut out)
            .unwrap();
    }
    out.unwrap()
}

unsafe fn upload(device: &ID3D12Device2, words: &[u32]) -> ID3D12Resource {
    let size = (words.len() as u64 * 4).max(256);
    let b = unsafe { buffer(device, size, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ) };
    let mut data = std::ptr::null_mut();
    unsafe {
        b.Map(0, None, Some(&mut data)).unwrap();
        std::ptr::write_bytes(data.cast::<u8>(), 0, size as usize);
        std::ptr::copy_nonoverlapping(words.as_ptr(), data.cast::<u32>(), words.len());
        b.Unmap(0, None);
    }
    b
}

#[test]
#[ignore = "benchmark; run by name with --ignored --nocapture"]
fn mesh_chain_cost() {
    let ps = compile("ps", "ps_6_6", 0);
    let mut mss = Vec::new();
    for (v, name, _) in VARIANTS {
        match compile("ms", "ms_6_6", v) {
            Some(b) => mss.push((v, name, b)),
            None => {
                eprintln!("variant {v} did not compile; skipped");
                return;
            }
        }
    }
    let Some(ps) = ps else {
        eprintln!("no dxc.exe; skipped");
        return;
    };
    unsafe {
        let mut device: Option<ID3D12Device2> = None;
        if D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device).is_err() {
            eprintln!("no device; skipped");
            return;
        }
        let device = device.unwrap();
        let desc = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
            .and_then(|f| f.EnumAdapterByLuid::<IDXGIAdapter1>(device.GetAdapterLuid()))
            .and_then(|a| a.GetDesc1())
            .unwrap();
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            eprintln!("a software adapter; skipped");
            return;
        }
        let card = String::from_utf16_lossy(&desc.Description).trim_end_matches('\0').to_owned();
        let queue: ID3D12CommandQueue =
            device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() }).unwrap();
        let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList7 = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
        list.Close().unwrap();
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        let frequency = queue.GetTimestampFrequency().unwrap() as f64;
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &ps).unwrap();
        let mut targets = D3D12_RT_FORMAT_ARRAY::default();
        targets.RTFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
        targets.NumRenderTargets = 1;
        let mut blend = D3D12_BLEND_DESC::default();
        blend.RenderTarget[0].RenderTargetWriteMask = 0xf;
        let psos: Vec<(u32, &str, ID3D12PipelineState)> = mss
            .iter()
            .map(|(v, name, ms)| {
                let mut stream = Stream {
                    root: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, root.as_raw()),
                    ms: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS, code(ms)),
                    ps: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, code(&ps)),
                    blend: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, blend),
                    mask: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, u32::MAX),
                    raster: Sub(
                        D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER,
                        D3D12_RASTERIZER_DESC { FillMode: D3D12_FILL_MODE_SOLID, CullMode: D3D12_CULL_MODE_NONE, DepthClipEnable: true.into(), ..Default::default() },
                    ),
                    targets: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, targets),
                    samples: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC, DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }),
                };
                let pso: ID3D12PipelineState = device
                    .CreatePipelineState(&D3D12_PIPELINE_STATE_STREAM_DESC { SizeInBytes: size_of::<Stream>(), pPipelineStateSubobjectStream: (&raw mut stream).cast() })
                    .unwrap();
                (*v, *name, pso)
            })
            .collect();
        let rt_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: u64::from(SIZE),
            Height: SIZE,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
            ..Default::default()
        };
        let mut rt: Option<ID3D12Resource> = None;
        device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &rt_desc,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                None,
                &mut rt,
            )
            .unwrap();
        let rt = rt.unwrap();
        let rtvs: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV, NumDescriptors: 1, ..Default::default() })
            .unwrap();
        let rtv = rtvs.GetCPUDescriptorHandleForHeapStart();
        device.CreateRenderTargetView(&rt, None, rtv);
        let views: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 4096,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .unwrap();
        let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
        let start = views.GetCPUDescriptorHandleForHeapStart();
        let mut x = 0x2545_f491u32;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        let data_words: Vec<u32> = (0..1024).map(|_| next()).collect();
        let map_words: Vec<u32> = (0..1024u32).map(|i| BASE + (i & 3)).collect();
        let picked: Vec<Vec<u32>> = (0..4).map(|_| (0..1024).map(|_| next()).collect()).collect();
        let data = upload(&device, &data_words);
        let map = upload(&device, &map_words);
        let mut held = Vec::new();
        let raw = |r: &ID3D12Resource, i: u32| {
            let srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_SRV { FirstElement: 0, NumElements: 1024, StructureByteStride: 0, Flags: D3D12_BUFFER_SRV_FLAG_RAW },
                },
            };
            device.CreateShaderResourceView(r, Some(&srv), D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start.ptr + i as usize * step });
        };
        let copies: Vec<(ID3D12Resource, ID3D12Resource)> = [&data_words, &map_words]
            .into_iter()
            .chain(picked.iter())
            .map(|w| (upload(&device, w), buffer(&device, 4096, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_COMMON)))
            .collect();
        drop((data, map));
        allocator.Reset().unwrap();
        list.Reset(&allocator, None).unwrap();
        for (from, to) in &copies {
            list.CopyBufferRegion(to, 0, from, 0, 4096);
        }
        let moves: Vec<D3D12_RESOURCE_BARRIER> = copies
            .iter()
            .map(|(_, to)| crate::host::transition(to, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE))
            .collect();
        list.ResourceBarrier(&moves);
        list.Close().unwrap();
        queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
        let mut submitted = 1u64;
        queue.Signal(&fence, submitted).unwrap();
        while fence.GetCompletedValue() < submitted {
            std::thread::yield_now();
        }
        for (i, (_, to)) in copies.iter().enumerate().skip(2) {
            raw(to, BASE + i as u32 - 2);
        }
        held.extend(copies.iter().map(|(_, to)| to.clone()));
        let mut stamps: Option<ID3D12QueryHeap> = None;
        device
            .CreateQueryHeap(&D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 2, NodeMask: 0 }, &mut stamps)
            .unwrap();
        let stamps = stamps.unwrap();
        let back = buffer(&device, 16, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
        let mut frame = |pso: &ID3D12PipelineState, steps: u32, drained: bool| -> f64 {
            allocator.Reset().unwrap();
            list.Reset(&allocator, None).unwrap();
            list.SetDescriptorHeaps(&[Some(views.clone())]);
            list.OMSetRenderTargets(1, Some(&rtv), false, None);
            list.RSSetViewports(&[D3D12_VIEWPORT { Width: SIZE as f32, Height: SIZE as f32, MaxDepth: 1.0, ..Default::default() }]);
            list.RSSetScissorRects(&[RECT { left: 0, top: 0, right: SIZE as i32, bottom: SIZE as i32 }]);
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            list.SetGraphicsRootSignature(&root);
            list.SetPipelineState(pso);
            list.SetGraphicsRootShaderResourceView(1, held[0].GetGPUVirtualAddress());
            list.SetGraphicsRootShaderResourceView(2, held[1].GetGPUVirtualAddress());
            list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
            for d in 0..DRAWS {
                list.SetGraphicsRoot32BitConstants(0, 4, [steps, d * 7, d, BASE].as_ptr().cast(), 0);
                list.DispatchMesh(GROUPS, 1, 1);
                if drained {
                    list.ResourceBarrier(&[D3D12_RESOURCE_BARRIER {
                        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                        Anonymous: D3D12_RESOURCE_BARRIER_0 {
                            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: std::mem::ManuallyDrop::new(None) }),
                        },
                    }]);
                }
            }
            list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
            list.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &back, 0);
            list.Close().unwrap();
            queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
            submitted += 1;
            queue.Signal(&fence, submitted).unwrap();
            while fence.GetCompletedValue() < submitted {
                std::thread::yield_now();
            }
            assert!(device.GetDeviceRemovedReason().is_ok(), "the card was lost");
            let mut data = std::ptr::null_mut();
            back.Map(0, None, Some(&mut data)).unwrap();
            let t = std::slice::from_raw_parts(data.cast::<u64>(), 2);
            let ms = t[1].saturating_sub(t[0]) as f64 / frequency * 1e3;
            back.Unmap(0, None);
            ms
        };
        let mut median = |pso: &ID3D12PipelineState, steps: u32, drained: bool| {
            frame(pso, steps, drained);
            let mut t: Vec<f64> = (0..RUNS).map(|_| frame(pso, steps, drained)).collect();
            t.sort_by(f64::total_cmp);
            t[t.len() / 2]
        };
        let (lo, hi) = (2u32, 10u32);
        for drained in [false, true] {
            eprintln!(
                "dependent chains in mesh draws on {card}: {DRAWS} draws of {GROUPS} groups of 128 threads, 16 links a step, medians of {RUNS}, {}",
                if drained { "a UAV barrier on every resource after each draw (the title's waits)" } else { "draws back to back" }
            );
            for (_, name, pso) in &psos {
                let a = median(pso, lo, drained);
                let b = median(pso, hi, drained);
                let per = (b - a) * 1e6 / f64::from(DRAWS) / f64::from((hi - lo) * 16);
                eprintln!(
                    "  {name:<46} {lo} steps {a:7.3} ms, {hi} steps {b:7.3} ms: {per:7.2} ns a link a draw ({:6.2} us a draw at {hi})",
                    b * 1e3 / f64::from(DRAWS)
                );
            }
        }
    }
}
