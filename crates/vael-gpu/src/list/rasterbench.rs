const SOURCE: &str = include_str!("rasterbench.hlsl");

use std::path::PathBuf;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::{D3D_FEATURE_LEVEL_12_0, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

const DRAWS: u32 = 156;
const GROUPS: u32 = 9;
const RUNS: usize = 7;
const TEXTURES: u32 = 4;
const BASE: u32 = 40;
const SIZE: u32 = 1024;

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

fn compile(entry: &str, target: &str) -> Option<Vec<u8>> {
    let dir = std::env::current_exe().ok()?.parent()?.join("rasterbench");
    std::fs::create_dir_all(&dir).ok()?;
    let source = dir.join("rasterbench.hlsl");
    std::fs::write(&source, SOURCE).ok()?;
    let out = dir.join(format!("{entry}.cso"));
    let ran = std::process::Command::new(dxc()?)
        .args(["-nologo", "-O3", "-T", target, "-E", entry, "-Fo"])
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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Between {
    Nothing,
    UavAll,
    TargetToTarget,
    DepthToDepth,
    Both,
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
    depth: Sub<D3D12_DEPTH_STENCIL_DESC>,
    depth_format: Sub<DXGI_FORMAT>,
    targets: Sub<D3D12_RT_FORMAT_ARRAY>,
    samples: Sub<DXGI_SAMPLE_DESC>,
}

fn code(b: &[u8]) -> D3D12_SHADER_BYTECODE {
    D3D12_SHADER_BYTECODE { pShaderBytecode: b.as_ptr().cast(), BytecodeLength: b.len() }
}

unsafe fn resource(device: &ID3D12Device2, desc: &D3D12_RESOURCE_DESC, kind: D3D12_HEAP_TYPE, state: D3D12_RESOURCE_STATES, clear: Option<&D3D12_CLEAR_VALUE>) -> ID3D12Resource {
    let mut out: Option<ID3D12Resource> = None;
    unsafe {
        device
            .CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() }, D3D12_HEAP_FLAG_NONE, desc, state, clear.map(std::ptr::from_ref), &mut out)
            .unwrap();
    }
    out.unwrap()
}

fn buffer_desc(size: u64) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    }
}

fn texture_desc(size: u32, format: DXGI_FORMAT, flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(size),
        Height: size,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Flags: flags,
        ..Default::default()
    }
}

fn uav_all() -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: std::mem::ManuallyDrop::new(None) }),
        },
    }
}

unsafe fn same_layout(on: &ID3D12Resource, sync: D3D12_BARRIER_SYNC, access: D3D12_BARRIER_ACCESS, layout: D3D12_BARRIER_LAYOUT) -> D3D12_TEXTURE_BARRIER {
    D3D12_TEXTURE_BARRIER {
        SyncBefore: sync,
        SyncAfter: sync,
        AccessBefore: access,
        AccessAfter: access,
        LayoutBefore: layout,
        LayoutAfter: layout,
        pResource: unsafe { std::mem::transmute_copy(on) },
        Subresources: D3D12_BARRIER_SUBRESOURCE_RANGE { IndexOrFirstMipLevel: 0xffff_ffff, ..Default::default() },
        Flags: D3D12_TEXTURE_BARRIER_FLAG_NONE,
    }
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3))
}

#[test]
#[ignore = "benchmark; run by name with --ignored --nocapture"]
fn raster_ordered_waits_cost_and_results() {
    let shaders = [("ms", "ms_6_6"), ("ps", "ps_6_6")].map(|(e, t)| compile(e, t));
    if shaders.iter().any(Option::is_none) {
        eprintln!("no dxc.exe, or the bench shaders did not compile; skipped");
        return;
    }
    let [ms, ps] = shaders.map(Option::unwrap);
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
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &ms).unwrap();
        let mut targets = D3D12_RT_FORMAT_ARRAY::default();
        targets.RTFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
        targets.NumRenderTargets = 1;
        let mut blend = D3D12_BLEND_DESC::default();
        blend.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(),
            SrcBlend: D3D12_BLEND_ONE,
            DestBlend: D3D12_BLEND_SRC_ALPHA,
            BlendOp: D3D12_BLEND_OP_ADD,
            SrcBlendAlpha: D3D12_BLEND_ONE,
            DestBlendAlpha: D3D12_BLEND_ZERO,
            BlendOpAlpha: D3D12_BLEND_OP_ADD,
            RenderTargetWriteMask: 0xf,
            ..Default::default()
        };
        let mut stream = Stream {
            root: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, root.as_raw()),
            ms: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS, code(&ms)),
            ps: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, code(&ps)),
            blend: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, blend),
            mask: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, u32::MAX),
            raster: Sub(
                D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER,
                D3D12_RASTERIZER_DESC { FillMode: D3D12_FILL_MODE_SOLID, CullMode: D3D12_CULL_MODE_NONE, DepthClipEnable: true.into(), ..Default::default() },
            ),
            depth: Sub(
                D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL,
                D3D12_DEPTH_STENCIL_DESC { DepthEnable: true.into(), DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ALL, DepthFunc: D3D12_COMPARISON_FUNC_LESS, ..Default::default() },
            ),
            depth_format: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT, DXGI_FORMAT_D32_FLOAT),
            targets: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, targets),
            samples: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC, DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }),
        };
        let pso: ID3D12PipelineState = device
            .CreatePipelineState(&D3D12_PIPELINE_STATE_STREAM_DESC { SizeInBytes: size_of::<Stream>(), pPipelineStateSubobjectStream: (&raw mut stream).cast() })
            .unwrap();
        let rt = resource(&device, &texture_desc(SIZE, DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET), D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_RENDER_TARGET, None);
        let clear = D3D12_CLEAR_VALUE { Format: DXGI_FORMAT_D32_FLOAT, Anonymous: D3D12_CLEAR_VALUE_0 { DepthStencil: D3D12_DEPTH_STENCIL_VALUE { Depth: 1.0, Stencil: 0 } } };
        let depth = resource(&device, &texture_desc(SIZE, DXGI_FORMAT_D32_FLOAT, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL), D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_DEPTH_WRITE, Some(&clear));
        let rtvs: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV, NumDescriptors: 1, ..Default::default() }).unwrap();
        let rtv = rtvs.GetCPUDescriptorHandleForHeapStart();
        device.CreateRenderTargetView(&rt, None, rtv);
        let dsvs: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_DSV, NumDescriptors: 1, ..Default::default() }).unwrap();
        let dsv = dsvs.GetCPUDescriptorHandleForHeapStart();
        device.CreateDepthStencilView(&depth, None, dsv);
        let views: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, NumDescriptors: 64, Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE, NodeMask: 0 })
            .unwrap();
        let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
        let start = views.GetCPUDescriptorHandleForHeapStart();
        let images: Vec<ID3D12Resource> = (0..TEXTURES)
            .map(|_| resource(&device, &texture_desc(256, DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_NONE), D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_COPY_DEST, None))
            .collect();
        for (i, image) in images.iter().enumerate() {
            device.CreateShaderResourceView(image, None, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start.ptr + (BASE as usize + i) * step });
        }
        let texels: Vec<u32> = (0..256 * 256u32).map(|i| ((i.wrapping_mul(2654435761)) >> 8) | 0xff00_0000).collect();
        let staged = resource(&device, &buffer_desc(256 * 256 * 4), D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ, None);
        let mut data = std::ptr::null_mut();
        staged.Map(0, None, Some(&mut data)).unwrap();
        std::ptr::copy_nonoverlapping(texels.as_ptr(), data.cast::<u32>(), texels.len());
        staged.Unmap(0, None);
        let pitch = SIZE * 4;
        let back = resource(&device, &buffer_desc(u64::from(pitch * SIZE) * 2), D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST, None);
        let mut stamps: Option<ID3D12QueryHeap> = None;
        device.CreateQueryHeap(&D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 2, NodeMask: 0 }, &mut stamps).unwrap();
        let stamps = stamps.unwrap();
        let times = resource(&device, &buffer_desc(16), D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST, None);
        let mut submitted = 0u64;
        let mut run = |record: &dyn Fn(&ID3D12GraphicsCommandList7)| {
            allocator.Reset().unwrap();
            list.Reset(&allocator, None).unwrap();
            record(&list);
            list.Close().unwrap();
            queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
            submitted += 1;
            queue.Signal(&fence, submitted).unwrap();
            while fence.GetCompletedValue() < submitted {
                std::thread::yield_now();
            }
            assert!(device.GetDeviceRemovedReason().is_ok(), "the card was lost");
        };
        run(&|l| {
            for image in &images {
                let from = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&staged),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: DXGI_FORMAT_R8G8B8A8_UNORM, Width: 256, Height: 256, Depth: 1, RowPitch: 1024 },
                        },
                    },
                };
                let to = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(image),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                l.CopyTextureRegion(&to, 0, 0, 0, &from, None);
                l.ResourceBarrier(&[crate::host::transition(image, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE)]);
            }
        });
        let mut frame = |between: Between, links: u32, check: bool| -> (f64, u64) {
            let record = |l: &ID3D12GraphicsCommandList7| {
                l.ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 0.0], None);
                l.ClearDepthStencilView(dsv, D3D12_CLEAR_FLAG_DEPTH, 1.0, 0, None);
                l.SetDescriptorHeaps(&[Some(views.clone())]);
                l.OMSetRenderTargets(1, Some(&rtv), false, Some(&dsv));
                l.RSSetViewports(&[D3D12_VIEWPORT { Width: SIZE as f32, Height: SIZE as f32, MaxDepth: 1.0, ..Default::default() }]);
                l.RSSetScissorRects(&[RECT { left: 0, top: 0, right: SIZE as i32, bottom: SIZE as i32 }]);
                l.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                l.SetGraphicsRootSignature(&root);
                l.SetPipelineState(&pso);
                l.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                let target = [same_layout(&rt, D3D12_BARRIER_SYNC_RENDER_TARGET, D3D12_BARRIER_ACCESS_RENDER_TARGET, D3D12_BARRIER_LAYOUT_RENDER_TARGET)];
                let depthed = [same_layout(&depth, D3D12_BARRIER_SYNC_DEPTH_STENCIL, D3D12_BARRIER_ACCESS_DEPTH_STENCIL_WRITE, D3D12_BARRIER_LAYOUT_DEPTH_STENCIL_WRITE)];
                let group = |b: &[D3D12_TEXTURE_BARRIER; 1]| D3D12_BARRIER_GROUP {
                    Type: D3D12_BARRIER_TYPE_TEXTURE,
                    NumBarriers: 1,
                    Anonymous: D3D12_BARRIER_GROUP_0 { pTextureBarriers: b.as_ptr() },
                };
                for d in 0..DRAWS {
                    l.SetGraphicsRoot32BitConstants(0, 4, [links, d, BASE, SIZE].as_ptr().cast(), 0);
                    l.DispatchMesh(GROUPS, 1, 1);
                    if d + 1 == DRAWS {
                        continue;
                    }
                    match between {
                        Between::Nothing => {}
                        Between::UavAll => l.ResourceBarrier(&[uav_all()]),
                        Between::TargetToTarget => l.Barrier(&[group(&target)]),
                        Between::DepthToDepth => l.Barrier(&[group(&depthed)]),
                        Between::Both => l.Barrier(&[group(&target), group(&depthed)]),
                    }
                }
                l.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                l.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &times, 0);
                if check {
                    l.ResourceBarrier(&[
                        crate::host::transition(&rt, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE),
                        crate::host::transition(&depth, D3D12_RESOURCE_STATE_DEPTH_WRITE, D3D12_RESOURCE_STATE_COPY_SOURCE),
                    ]);
                    for (i, (from, format)) in [(&rt, DXGI_FORMAT_R8G8B8A8_UNORM), (&depth, DXGI_FORMAT_R32_TYPELESS)].into_iter().enumerate() {
                        let to = D3D12_TEXTURE_COPY_LOCATION {
                            pResource: std::mem::transmute_copy(&back),
                            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                                    Offset: (i as u64) * u64::from(pitch * SIZE),
                                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: format, Width: SIZE, Height: SIZE, Depth: 1, RowPitch: pitch },
                                },
                            },
                        };
                        let src = D3D12_TEXTURE_COPY_LOCATION {
                            pResource: std::mem::transmute_copy(from),
                            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                        };
                        l.CopyTextureRegion(&to, 0, 0, 0, &src, None);
                    }
                    l.ResourceBarrier(&[
                        crate::host::transition(&rt, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET),
                        crate::host::transition(&depth, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_DEPTH_WRITE),
                    ]);
                }
            };
            run(&record);
            let mut data = std::ptr::null_mut();
            times.Map(0, None, Some(&mut data)).unwrap();
            let t = std::slice::from_raw_parts(data.cast::<u64>(), 2);
            let ms = t[1].saturating_sub(t[0]) as f64 / frequency * 1e3;
            times.Unmap(0, None);
            let hash = if check {
                back.Map(0, None, Some(&mut data)).unwrap();
                let h = fnv(std::slice::from_raw_parts(data.cast::<u8>(), (pitch * SIZE * 2) as usize));
                back.Unmap(0, None);
                h
            } else {
                0
            };
            (ms, hash)
        };
        eprintln!("mesh draws into one target and depth on {card}: {DRAWS} draws of {GROUPS} groups of 128 threads, blending that depends on order, depth test less with writes, medians of {RUNS}");
        let cases = [
            ("draws back to back", Between::Nothing),
            ("UAV barrier on every resource each (today's wait)", Between::UavAll),
            ("target to target barrier each, one layout", Between::TargetToTarget),
            ("depth to depth barrier each, one layout", Between::DepthToDepth),
            ("both each", Between::Both),
        ];
        for links in [22u32, 4] {
            eprintln!("  {links} links of 2 dependent texture samples a thread");
            let mut first = None;
            for (name, between) in cases {
                frame(between, links, false);
                let mut t: Vec<f64> = (0..RUNS).map(|_| frame(between, links, false).0).collect();
                t.sort_by(f64::total_cmp);
                let m = t[t.len() / 2];
                let hashes: Vec<u64> = (0..3).map(|_| frame(between, links, true).1).collect();
                assert!(hashes.iter().all(|&h| h == hashes[0]), "{name}: the target and depth differ from run to run");
                let reference = *first.get_or_insert(hashes[0]);
                eprintln!("    {name:<52} {m:7.3} ms ({:6.2} us a draw), target and depth {:016x}", m * 1e3 / f64::from(DRAWS), hashes[0]);
                assert_eq!(hashes[0], reference, "{name}: the target and depth differ from the draws back to back");
            }
        }
    }
}
