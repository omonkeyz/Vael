use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::core::{Interface, PCSTR};

const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=6, b0), DescriptorTable(SRV(t0)), UAV(u0), StaticSampler(s0, filter=FILTER_MIN_MAG_MIP_POINT, addressU=TEXTURE_ADDRESS_WRAP, addressV=TEXTURE_ADDRESS_WRAP)"
cbuffer Args : register(b0) { uint width; uint height; uint repeats; uint stride; uint threads; uint across; };
Texture2D<float4> tex : register(t0);
RWByteAddressBuffer sums : register(u0);
SamplerState pick : register(s0);
groupshared uint part[256];
[RootSignature(RS)]
[numthreads(16, 16, 1)]
void main(uint3 id : SV_DispatchThreadID, uint at : SV_GroupIndex) {
    float4 acc = 0;
    for (uint r = 0; r < repeats; r++) {
        uint round = r / (across * across);
        uint x = (id.x * stride + (r % across) * threads * stride + round * 7) % width;
        uint y = (id.y * stride + ((r / across) % across) * threads * stride + round * 13) % height;
        acc += tex.SampleLevel(pick, (float2(x, y) + 0.5) / float2(width, height), 0);
    }
    part[at] = (uint)(acc.x * 255.0 + 0.5) + (uint)(acc.y * 255.0 + 0.5) + (uint)(acc.z * 255.0 + 0.5) + (uint)(acc.w * 255.0 + 0.5);
    GroupMemoryBarrierWithGroupSync();
    for (uint s = 128; s > 0; s >>= 1) {
        if (at < s) part[at] += part[at + s];
        GroupMemoryBarrierWithGroupSync();
    }
    if (at == 0) sums.InterlockedAdd(0, part[0]);
}
"#;

fn compile() -> Vec<u8> {
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    unsafe {
        let made = D3DCompile(
            SOURCE.as_ptr().cast(),
            SOURCE.len(),
            PCSTR(c"ram".as_ptr().cast()),
            None,
            None,
            PCSTR(c"main".as_ptr().cast()),
            PCSTR(c"cs_5_1".as_ptr().cast()),
            0,
            0,
            &mut code,
            Some(&mut errors),
        );
        if made.is_err() {
            let text = errors
                .map(|e| String::from_utf8_lossy(std::slice::from_raw_parts(e.GetBufferPointer().cast::<u8>(), e.GetBufferSize())).into_owned())
                .unwrap_or_default();
            panic!("compile: {text}");
        }
        let code = code.unwrap();
        std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize()).to_vec()
    }
}

fn buffer(device: &ID3D12Device, kind: D3D12_HEAP_TYPE, bytes: u64, flags: D3D12_RESOURCE_FLAGS, state: D3D12_RESOURCE_STATES) -> ID3D12Resource {
    let mut out: Option<ID3D12Resource> = None;
    unsafe {
        device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: bytes,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: DXGI_FORMAT_UNKNOWN,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    Flags: flags,
                    ..Default::default()
                },
                state,
                None,
                &mut out,
            )
            .unwrap();
    }
    out.unwrap()
}

fn texture_desc(side: u32) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(side),
        Height: side,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: D3D12_RESOURCE_FLAG_NONE,
        ..Default::default()
    }
}

fn placed(device: &ID3D12Device, properties: D3D12_HEAP_PROPERTIES, side: u32) -> Result<(ID3D12Heap, ID3D12Resource), String> {
    let desc = texture_desc(side);
    let info = unsafe { device.GetResourceAllocationInfo(0, &[desc]) };
    let mut heap: Option<ID3D12Heap> = None;
    unsafe {
        device
            .CreateHeap(
                &D3D12_HEAP_DESC {
                    SizeInBytes: info.SizeInBytes.next_multiple_of(64 << 10),
                    Properties: properties,
                    Alignment: 0,
                    Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES,
                },
                &mut heap,
            )
            .map_err(|e| format!("heap: {e}"))?;
    }
    let heap = heap.ok_or("no heap")?;
    let mut texture: Option<ID3D12Resource> = None;
    unsafe {
        device
            .CreatePlacedResource(&heap, 0, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut texture)
            .map_err(|e| format!("texture: {e}"))?;
    }
    Ok((heap, texture.ok_or("no texture")?))
}

struct Gpu {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    event: windows::Win32::Foundation::HANDLE,
    done: u64,
}

impl Gpu {
    fn run(&mut self, record: impl FnOnce(&ID3D12GraphicsCommandList)) {
        unsafe {
            self.allocator.Reset().unwrap();
            self.list.Reset(&self.allocator, None).unwrap();
            record(&self.list);
            self.list.Close().unwrap();
            self.queue.ExecuteCommandLists(&[Some(self.list.cast::<ID3D12CommandList>().unwrap())]);
            self.done += 1;
            self.queue.Signal(&self.fence, self.done).unwrap();
            self.fence.SetEventOnCompletion(self.done, self.event).unwrap();
            WaitForSingleObject(self.event, INFINITE);
        }
        if let Err(e) = unsafe { self.device.GetDeviceRemovedReason() } {
            panic!("device removed: {e}");
        }
    }
}

fn barrier(resource: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: unsafe { std::mem::transmute_copy(resource) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

#[test]
#[ignore = "benchmark: cargo test -p vael-gpu --release --lib ramtex::bench -- --ignored --nocapture"]
fn sampling_from_system_memory_against_card_memory() {
    let Some(host) = crate::host::host() else {
        eprintln!("no host GPU");
        return;
    };
    let device = host.device.clone();
    let mut architecture = D3D12_FEATURE_DATA_ARCHITECTURE::default();
    let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
    unsafe {
        device
            .CheckFeatureSupport(D3D12_FEATURE_ARCHITECTURE, (&raw mut architecture).cast(), size_of_val(&architecture) as u32)
            .unwrap();
        device
            .CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS, (&raw mut options).cast(), size_of_val(&options) as u32)
            .unwrap();
    }
    let default_pool = unsafe { device.GetCustomHeapProperties(0, D3D12_HEAP_TYPE_DEFAULT) };
    let upload_pool = unsafe { device.GetCustomHeapProperties(0, D3D12_HEAP_TYPE_UPLOAD) };
    eprintln!(
        "architecture: UMA {}, cache-coherent UMA {}, tile-based renderer {}; resource heap tier {}; DEFAULT is page property {} pool {}; UPLOAD is page property {} pool {}",
        architecture.UMA.as_bool(),
        architecture.CacheCoherentUMA.as_bool(),
        architecture.TileBasedRenderer.as_bool(),
        options.ResourceHeapTier.0,
        default_pool.CPUPageProperty.0,
        default_pool.MemoryPoolPreference.0,
        upload_pool.CPUPageProperty.0,
        upload_pool.MemoryPoolPreference.0
    );
    let queue: ID3D12CommandQueue =
        unsafe { device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() }) }.unwrap();
    let allocator: ID3D12CommandAllocator = unsafe { device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.unwrap();
    let list: ID3D12GraphicsCommandList = unsafe { device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None) }.unwrap();
    unsafe { list.Close() }.unwrap();
    let fence: ID3D12Fence = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.unwrap();
    let event = unsafe { CreateEventW(None, false, false, None) }.unwrap();
    let frequency = unsafe { queue.GetTimestampFrequency() }.unwrap() as f64;
    let mut gpu = Gpu { device: device.clone(), queue, allocator, list, fence, event, done: 0 };
    let code = compile();
    let root: ID3D12RootSignature = unsafe { device.CreateRootSignature(0, &code) }.unwrap();
    let pso: ID3D12PipelineState = unsafe {
        device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&root),
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
            ..Default::default()
        })
    }
    .unwrap();
    let views: ID3D12DescriptorHeap = unsafe {
        device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
            NumDescriptors: 1,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
            NodeMask: 0,
        })
    }
    .unwrap();
    let sums = buffer(&device, D3D12_HEAP_TYPE_DEFAULT, 256, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON);
    let back = buffer(&device, D3D12_HEAP_TYPE_READBACK, 4096, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
    let zero = buffer(&device, D3D12_HEAP_TYPE_UPLOAD, 256, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ);
    unsafe {
        let mut data = std::ptr::null_mut();
        zero.Map(0, None, Some(&mut data)).unwrap();
        std::ptr::write_bytes(data.cast::<u8>(), 0, 256);
    }
    let stamps: ID3D12QueryHeap = {
        let mut heap: Option<ID3D12QueryHeap> = None;
        unsafe { device.CreateQueryHeap(&D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 2, NodeMask: 0 }, &mut heap) }
            .unwrap();
        heap.unwrap()
    };
    let kinds: [(&str, D3D12_HEAP_PROPERTIES); 4] = [
        ("card memory (DEFAULT)", D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() }),
        (
            "system memory, CUSTOM L0 NOT_AVAILABLE",
            D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_CUSTOM,
                CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE,
                MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                ..Default::default()
            },
        ),
        (
            "system memory, CUSTOM L0 WRITE_COMBINE",
            D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_CUSTOM,
                CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE,
                MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                ..Default::default()
            },
        ),
        (
            "system memory, CUSTOM L0 WRITE_BACK",
            D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_CUSTOM,
                CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
                MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                ..Default::default()
            },
        ),
    ];
    let cases: [(&str, u32, u32, u32, u32, u32); 3] = [
        ("streaming 64 MiB once (each texel read once, larger than the card's L2)", 4096, 1024, 16, 1, 4),
        ("a 4 MiB texture read 64 times (fits the card's L2)", 1024, 1024, 64, 1, 1),
        ("64 MiB, one texel in 16 (every 4th of every 4th row), 16 reads a thread", 4096, 1024, 16, 4, 1),
    ];
    let mut results: Vec<(String, String, Option<f64>, Option<u64>)> = Vec::new();
    for (case, side, threads, repeats, stride, across) in cases {
        let bytes = u64::from(side) * u64::from(side) * 4;
        let staging = buffer(&device, D3D12_HEAP_TYPE_UPLOAD, bytes, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ);
        unsafe {
            let mut data = std::ptr::null_mut();
            staging.Map(0, None, Some(&mut data)).unwrap();
            let words = std::slice::from_raw_parts_mut(data.cast::<u32>(), (bytes / 4) as usize);
            for (i, w) in words.iter_mut().enumerate() {
                *w = (i as u32).wrapping_mul(2_654_435_761) & 0x0f0f_0f0f;
            }
        }
        let mut card = None;
        for (kind, properties) in kinds {
            let made = placed(&device, properties, side);
            let (_heap, texture) = match made {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("{case}: {kind}: refused ({e})");
                    results.push((case.into(), kind.into(), None, None));
                    continue;
                }
            };
            gpu.run(|list| unsafe {
                let to = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&texture),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                let from = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&staging),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                                Width: side,
                                Height: side,
                                Depth: 1,
                                RowPitch: side * 4,
                            },
                        },
                    },
                };
                list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
                list.ResourceBarrier(&[barrier(&texture, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)]);
            });
            unsafe {
                device.CreateShaderResourceView(&texture, None, views.GetCPUDescriptorHandleForHeapStart());
            }
            if let Some([budget, used, shared_budget, shared_used]) = host.video_memory() {
                eprintln!(
                    "{case}: {kind}: this process's card memory {} MB of a budget of {} MB, shared {} MB of {} MB",
                    used >> 20,
                    budget >> 20,
                    shared_used >> 20,
                    shared_budget >> 20
                );
            }
            let mut best = f64::MAX;
            let mut sum = 0u64;
            for _ in 0..9 {
                gpu.run(|list| unsafe {
                    list.ResourceBarrier(&[barrier(&sums, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST)]);
                    list.CopyBufferRegion(&sums, 0, &zero, 0, 256);
                    list.ResourceBarrier(&[barrier(&sums, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
                    list.SetComputeRootSignature(&root);
                    list.SetPipelineState(&pso);
                    list.SetDescriptorHeaps(&[Some(views.clone())]);
                    list.SetComputeRoot32BitConstants(0, 6, [side, side, repeats, stride, threads, across].as_ptr().cast(), 0);
                    list.SetComputeRootDescriptorTable(1, views.GetGPUDescriptorHandleForHeapStart());
                    list.SetComputeRootUnorderedAccessView(2, sums.GetGPUVirtualAddress());
                    list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                    list.Dispatch(threads / 16, threads / 16, 1);
                    list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                    list.ResourceBarrier(&[barrier(&sums, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                    list.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &back, 0);
                    list.CopyBufferRegion(&back, 256, &sums, 0, 8);
                    list.ResourceBarrier(&[barrier(&sums, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON)]);
                });
                unsafe {
                    let mut data = std::ptr::null_mut();
                    back.Map(0, None, Some(&mut data)).unwrap();
                    let words = data.cast::<u64>();
                    let ms = (words.add(1).read() - words.read()) as f64 * 1e3 / frequency;
                    sum = words.add(32).read() & 0xffff_ffff;
                    back.Unmap(0, None);
                    best = best.min(ms);
                }
            }
            let read = u64::from(threads) * u64::from(threads) * u64::from(repeats) * 4;
            eprintln!(
                "{case}: {kind}: {best:.3} ms, {:.1} GB/s of texels sampled, checksum {sum:#x}",
                read as f64 / best / 1e6
            );
            if card.is_none() {
                card = Some(sum);
            }
            assert_eq!(Some(sum), card, "{case}: {kind} sampled other texels than card memory");
            results.push((case.into(), kind.into(), Some(best), Some(sum)));
        }
    }
    eprintln!("summary (best of 9, timestamps around the dispatch):");
    for (case, kind, ms, _) in &results {
        let base = results.iter().find(|r| &r.0 == case).and_then(|r| r.2);
        match (ms, base) {
            (Some(ms), Some(base)) => eprintln!("  {case} | {kind}: {ms:.3} ms ({:.1}x card memory)", ms / base),
            _ => eprintln!("  {case} | {kind}: refused"),
        }
    }
}
