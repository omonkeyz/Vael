const SOURCE: &str = include_str!("drainbench.hlsl");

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
const LINKS: u32 = 22;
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
    let dir = std::env::current_exe().ok()?.parent()?.join("drainbench");
    std::fs::create_dir_all(&dir).ok()?;
    let source = dir.join("drainbench.hlsl");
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
    OneDraw,
    RootConstants,
    UavAll,
    Transition,
    EnhancedAllShading,
    EnhancedComputeOnly,
    ClampDispatch,
    DispatchScoped,
    DispatchOnly,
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

unsafe fn buffer(device: &ID3D12Device2, size: u64, kind: D3D12_HEAP_TYPE, flags: D3D12_RESOURCE_FLAGS, state: D3D12_RESOURCE_STATES) -> ID3D12Resource {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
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
    let b = unsafe { buffer(device, size, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ) };
    let mut data = std::ptr::null_mut();
    unsafe {
        b.Map(0, None, Some(&mut data)).unwrap();
        std::ptr::write_bytes(data.cast::<u8>(), 0, size as usize);
        std::ptr::copy_nonoverlapping(words.as_ptr(), data.cast::<u32>(), words.len());
        b.Unmap(0, None);
    }
    b
}

unsafe fn texture(device: &ID3D12Device2, size: u32, flags: D3D12_RESOURCE_FLAGS, state: D3D12_RESOURCE_STATES) -> ID3D12Resource {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(size),
        Height: size,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Flags: flags,
        ..Default::default()
    };
    let mut out: Option<ID3D12Resource> = None;
    unsafe {
        device
            .CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() }, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut out)
            .unwrap();
    }
    out.unwrap()
}

fn transition(r: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
    crate::host::transition(r, before, after)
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

#[test]
#[ignore = "benchmark; run by name with --ignored --nocapture"]
fn mesh_drain_cost() {
    let shaders = [("ms", "ms_6_6"), ("ps", "ps_6_6"), ("clamp", "cs_6_6")].map(|(e, t)| compile(e, t));
    if shaders.iter().any(Option::is_none) {
        eprintln!("no dxc.exe, or the bench shaders did not compile; skipped");
        return;
    }
    let [ms, ps, cs] = shaders.map(Option::unwrap);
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
        let croot: ID3D12RootSignature = device.CreateRootSignature(0, &cs).unwrap();
        let mut targets = D3D12_RT_FORMAT_ARRAY::default();
        targets.RTFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
        targets.NumRenderTargets = 1;
        let mut blend = D3D12_BLEND_DESC::default();
        blend.RenderTarget[0].RenderTargetWriteMask = 0xf;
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
            targets: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, targets),
            samples: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC, DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }),
        };
        let pso: ID3D12PipelineState = device
            .CreatePipelineState(&D3D12_PIPELINE_STATE_STREAM_DESC { SizeInBytes: size_of::<Stream>(), pPipelineStateSubobjectStream: (&raw mut stream).cast() })
            .unwrap();
        let cpso: ID3D12PipelineState = device
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::ManuallyDrop::new(Some(croot.clone())),
                CS: code(&cs),
                ..Default::default()
            })
            .unwrap();
        let rt = texture(&device, SIZE, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, D3D12_RESOURCE_STATE_RENDER_TARGET);
        let other = texture(&device, 256, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, D3D12_RESOURCE_STATE_RENDER_TARGET);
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
        let at = |i: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start.ptr + i as usize * step };
        let images: Vec<ID3D12Resource> =
            (0..TEXTURES).map(|_| texture(&device, 256, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST)).collect();
        let srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() } },
        };
        for (i, image) in images.iter().enumerate() {
            device.CreateShaderResourceView(image, Some(&srv), at(BASE + i as u32));
        }
        let table_words: Vec<u32> = (0..1024u32).map(|i| 100 + i).collect();
        let mut map_words: Vec<u32> = vec![0; 4096];
        for (i, w) in table_words.iter().enumerate() {
            let k = (i as u32 % 24) % 3;
            let link = i as u32 / 24;
            map_words[*w as usize] = BASE + ((link + k) & 3);
        }
        let table = upload(&device, &table_words);
        let map = upload(&device, &map_words);
        let card_table = buffer(&device, 4096, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COMMON);
        let card_map = buffer(&device, 4096 * 4, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COMMON);
        let sink = buffer(&device, 4096, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON);
        let texels: Vec<u32> = (0..256 * 256u32).map(|i| ((i * 2654435761) >> 8) | 0xff00_0000).collect();
        let staged = upload(&device, &texels);
        allocator.Reset().unwrap();
        list.Reset(&allocator, None).unwrap();
        list.CopyBufferRegion(&card_table, 0, &table, 0, 4096);
        list.CopyBufferRegion(&card_map, 0, &map, 0, 4096 * 4);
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
            list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
        }
        let mut moves = vec![
            transition(&card_table, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE),
            transition(&card_map, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE),
        ];
        for image in &images {
            moves.push(transition(image, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE));
        }
        list.ResourceBarrier(&moves);
        list.Close().unwrap();
        queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
        let mut submitted = 1u64;
        queue.Signal(&fence, submitted).unwrap();
        while fence.GetCompletedValue() < submitted {
            std::thread::yield_now();
        }
        let mut stamps: Option<ID3D12QueryHeap> = None;
        device
            .CreateQueryHeap(&D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 2, NodeMask: 0 }, &mut stamps)
            .unwrap();
        let stamps = stamps.unwrap();
        let back = buffer(&device, 16, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
        let mut flipped = false;
        let direct_words: Vec<u32> = (0..1024u32).map(|i| map_words[table_words[i as usize] as usize]).collect();
        let direct = upload(&device, &direct_words);
        let mut frame = |between: Between, mapped: u32, every: u32, links: u32| -> f64 {
            allocator.Reset().unwrap();
            list.Reset(&allocator, None).unwrap();
            list.SetDescriptorHeaps(&[Some(views.clone())]);
            list.OMSetRenderTargets(1, Some(&rtv), false, None);
            list.RSSetViewports(&[D3D12_VIEWPORT { Width: SIZE as f32, Height: SIZE as f32, MaxDepth: 1.0, ..Default::default() }]);
            list.RSSetScissorRects(&[RECT { left: 0, top: 0, right: SIZE as i32, bottom: SIZE as i32 }]);
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            let graphics = |l: &ID3D12GraphicsCommandList7| {
                l.SetGraphicsRootSignature(&root);
                l.SetPipelineState(&pso);
                l.SetGraphicsRootShaderResourceView(1, card_table.GetGPUVirtualAddress());
                let second = match mapped {
                    2 => direct.GetGPUVirtualAddress(),
                    3 => map.GetGPUVirtualAddress(),
                    _ => card_map.GetGPUVirtualAddress(),
                };
                l.SetGraphicsRootShaderResourceView(2, second);
            };
            graphics(&list);
            list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
            let constants = |l: &ID3D12GraphicsCommandList7, spot: u32| {
                l.SetGraphicsRoot32BitConstants(0, 4, [links, if mapped == 3 { 1 } else { mapped }, spot, BASE].as_ptr().cast(), 0);
            };
            if between == Between::OneDraw {
                constants(&list, 0);
                list.DispatchMesh(DRAWS * GROUPS, 1, 1);
            } else {
                for d in 0..DRAWS {
                    if d == 0 || between != Between::Nothing {
                        constants(&list, d);
                    }
                    list.DispatchMesh(GROUPS, 1, 1);
                    if (d + 1) % every != 0 {
                        continue;
                    }
                    match between {
                        Between::Nothing | Between::OneDraw | Between::RootConstants => {}
                        Between::UavAll => list.ResourceBarrier(&[uav_all()]),
                        Between::Transition => {
                            let (a, b) = if flipped {
                                (D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET)
                            } else {
                                (D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE)
                            };
                            flipped = !flipped;
                            list.ResourceBarrier(&[transition(&other, a, b)]);
                        }
                        Between::EnhancedAllShading | Between::EnhancedComputeOnly => {
                            let sync = if between == Between::EnhancedAllShading {
                                D3D12_BARRIER_SYNC_ALL_SHADING
                            } else {
                                D3D12_BARRIER_SYNC_COMPUTE_SHADING
                            };
                            let g = [D3D12_GLOBAL_BARRIER {
                                SyncBefore: sync,
                                SyncAfter: sync,
                                AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                                AccessAfter: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                            }];
                            list.Barrier(&[D3D12_BARRIER_GROUP {
                                Type: D3D12_BARRIER_TYPE_GLOBAL,
                                NumBarriers: 1,
                                Anonymous: D3D12_BARRIER_GROUP_0 { pGlobalBarriers: g.as_ptr() },
                            }]);
                        }
                        Between::ClampDispatch | Between::DispatchScoped | Between::DispatchOnly => {
                            list.SetComputeRootSignature(&croot);
                            list.SetPipelineState(&cpso);
                            list.SetComputeRoot32BitConstants(0, 4, [d, 0, 0, 0].as_ptr().cast(), 0);
                            list.SetComputeRootUnorderedAccessView(1, sink.GetGPUVirtualAddress());
                            list.Dispatch(1, 1, 1);
                            if between == Between::ClampDispatch {
                                list.ResourceBarrier(&[uav_all()]);
                            } else if between == Between::DispatchScoped {
                                let g = [D3D12_GLOBAL_BARRIER {
                                    SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                                    SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                                    AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                                    AccessAfter: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                                }];
                                list.Barrier(&[D3D12_BARRIER_GROUP {
                                    Type: D3D12_BARRIER_TYPE_GLOBAL,
                                    NumBarriers: 1,
                                    Anonymous: D3D12_BARRIER_GROUP_0 { pGlobalBarriers: g.as_ptr() },
                                }]);
                            }
                            graphics(&list);
                        }
                    }
                }
            }
            list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
            list.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &back, 0);
            if flipped {
                list.ResourceBarrier(&[transition(&other, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
                flipped = false;
            }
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
        eprintln!(
            "mesh draws and what stands between them on {card}: {DRAWS} draws of {GROUPS} groups of 128 threads, 40 output dwords a vertex, {LINKS} links of 3 dependent texture samples a thread, medians of {RUNS}"
        );
        let cases = [
            ("one draw of every group", Between::OneDraw, 1),
            ("draws back to back", Between::Nothing, 1),
            ("root constants re-set each", Between::RootConstants, 1),
            ("UAV barrier on every resource each", Between::UavAll, 1),
            ("UAV barrier on every resource every 4", Between::UavAll, 4),
            ("transition of another texture each", Between::Transition, 1),
            ("transition of another texture every 4", Between::Transition, 4),
            ("enhanced all shading each", Between::EnhancedAllShading, 1),
            ("enhanced compute to compute each", Between::EnhancedComputeOnly, 1),
            ("clamp-like dispatch and UAV barrier each", Between::ClampDispatch, 1),
            ("clamp-like dispatch and UAV barrier every 4", Between::ClampDispatch, 4),
            ("dispatch, no barrier, each", Between::DispatchOnly, 1),
            ("dispatch and compute-to-compute barrier each", Between::DispatchScoped, 1),
            ("dispatch and compute-to-compute barrier every 4", Between::DispatchScoped, 4),
        ];
        for links in [LINKS, 4] {
            for mapped in [1u32, 3, 2, 0] {
                eprintln!(
                    "  {} links, handles {}",
                    links,
                    match mapped {
                        1 => "through a table load and a map load in the card's memory, non-uniform",
                        3 => "through a table load and a map load in upload memory, non-uniform",
                        2 => "through a table load only, non-uniform",
                        _ => "from a root constant, non-uniform",
                    }
                );
                for (name, between, every) in cases {
                    frame(between, mapped, every, links);
                    let mut t: Vec<f64> = (0..RUNS).map(|_| frame(between, mapped, every, links)).collect();
                    t.sort_by(f64::total_cmp);
                    let m = t[t.len() / 2];
                    eprintln!("    {name:<46} {m:7.3} ms ({:6.2} us a draw)", m * 1e3 / f64::from(DRAWS));
                }
            }
        }
    }
}
