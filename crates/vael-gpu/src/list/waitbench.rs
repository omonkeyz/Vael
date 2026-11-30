use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::{Interface, s};

const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=2, b0), UAV(u0)"
cbuffer C : register(b0) { uint seed; uint work; }
RWByteAddressBuffer o : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint x = o.Load(id.x * 4) ^ seed;
    [loop] for (uint i = 0; i < work; i++) { x = x * 1664525u + 1013904223u; }
    o.Store(id.x * 4, x);
}
"#;

const DISPATCHES: u32 = 4000;
const BUFFERS: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Wait {
    None,
    LegacyGlobal,
    LegacyBuffer,
    EnhancedGlobal,
    EnhancedBuffer,
    EnhancedGlobalOtherStage,
    EnhancedGlobalLaterStage,
}

struct Rig {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    list7: ID3D12GraphicsCommandList7,
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    buffers: Vec<ID3D12Resource>,
    stamps: ID3D12QueryHeap,
    back: ID3D12Resource,
    fence: ID3D12Fence,
    done: u64,
    card: String,
}

fn buffer(device: &ID3D12Device, size: u64, heap: D3D12_HEAP_TYPE, flags: D3D12_RESOURCE_FLAGS, state: D3D12_RESOURCE_STATES) -> Option<ID3D12Resource> {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
        ..Default::default()
    };
    let props = D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() };
    let mut r: Option<ID3D12Resource> = None;
    unsafe { device.CreateCommittedResource(&props, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut r) }.ok()?;
    r
}

fn uav(on: Option<&ID3D12Resource>) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                pResource: std::mem::ManuallyDrop::new(on.map(|r| unsafe { std::mem::transmute_copy(r) })),
            }),
        },
    }
}

impl Rig {
    fn new() -> Option<Self> {
        unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).ok()?;
            let adapter: IDXGIAdapter1 = factory.EnumAdapters1(0).ok()?;
            let desc = adapter.GetDesc1().ok()?;
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                return None;
            }
            let card = String::from_utf16_lossy(&desc.Description).trim_end_matches('\0').to_owned();
            let mut device: Option<ID3D12Device> = None;
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).ok()?;
            let device = device?;
            let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
            device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS12, (&raw mut o).cast(), size_of_val(&o) as u32).ok()?;
            if !o.EnhancedBarriersSupported.as_bool() {
                return None;
            }
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
                .ok()?;
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).ok()?;
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).ok()?;
            let list7: ID3D12GraphicsCommandList7 = list.cast().ok()?;
            let code = crate::host::compile(SOURCE, s!("main"), s!("cs_5_1")).ok()?;
            let root: ID3D12RootSignature = device.CreateRootSignature(0, &code).ok()?;
            let pso: ID3D12PipelineState = device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::ManuallyDrop::new(Some(root.clone())),
                    CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                    ..Default::default()
                })
                .ok()?;
            let buffers = (0..BUFFERS)
                .map(|_| buffer(&device, 1 << 20, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON))
                .collect::<Option<Vec<_>>>()?;
            let mut stamps: Option<ID3D12QueryHeap> = None;
            device
                .CreateQueryHeap(&D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 2, NodeMask: 0 }, &mut stamps)
                .ok()?;
            let back = buffer(&device, 16, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST)?;
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
            Some(Self { device, queue, allocator, list, list7, root, pso, buffers, stamps: stamps?, back, fence, done: 0, card })
        }
    }

    fn wait(&self, kind: Wait, written: &ID3D12Resource) {
        let global = |before: D3D12_BARRIER_SYNC, after: D3D12_BARRIER_SYNC| D3D12_GLOBAL_BARRIER {
            SyncBefore: before,
            SyncAfter: after,
            AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
            AccessAfter: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
        };
        unsafe {
            match kind {
                Wait::None => {}
                Wait::LegacyGlobal => self.list.ResourceBarrier(&[uav(None)]),
                Wait::LegacyBuffer => self.list.ResourceBarrier(&[uav(Some(written))]),
                Wait::EnhancedGlobal | Wait::EnhancedGlobalOtherStage | Wait::EnhancedGlobalLaterStage => {
                    let (compute, pixel) = (D3D12_BARRIER_SYNC_COMPUTE_SHADING, D3D12_BARRIER_SYNC_PIXEL_SHADING);
                    let g = [match kind {
                        Wait::EnhancedGlobal => global(compute, compute),
                        Wait::EnhancedGlobalOtherStage => global(pixel, compute),
                        _ => global(compute, pixel),
                    }];
                    self.list7.Barrier(&[D3D12_BARRIER_GROUP {
                        Type: D3D12_BARRIER_TYPE_GLOBAL,
                        NumBarriers: 1,
                        Anonymous: D3D12_BARRIER_GROUP_0 { pGlobalBarriers: g.as_ptr() },
                    }]);
                }
                Wait::EnhancedBuffer => {
                    let b = [D3D12_BUFFER_BARRIER {
                        SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                        SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                        AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                        AccessAfter: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                        pResource: std::mem::transmute_copy(written),
                        Offset: 0,
                        Size: u64::MAX,
                    }];
                    self.list7.Barrier(&[D3D12_BARRIER_GROUP {
                        Type: D3D12_BARRIER_TYPE_BUFFER,
                        NumBarriers: 1,
                        Anonymous: D3D12_BARRIER_GROUP_0 { pBufferBarriers: b.as_ptr() },
                    }]);
                }
            }
        }
    }

    fn run(&mut self, kind: Wait, groups: u32, work: u32, chained: bool) -> f64 {
        unsafe {
            let l = &self.list;
            l.EndQuery(&self.stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
            l.SetComputeRootSignature(&self.root);
            l.SetPipelineState(&self.pso);
            for i in 0..DISPATCHES {
                let at = if chained { 0 } else { i as usize % BUFFERS };
                let b = &self.buffers[at];
                l.SetComputeRoot32BitConstants(0, 2, [i, work].as_ptr().cast(), 0);
                l.SetComputeRootUnorderedAccessView(1, b.GetGPUVirtualAddress());
                l.Dispatch(groups, 1, 1);
                self.wait(kind, b);
            }
            l.EndQuery(&self.stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
            l.ResolveQueryData(&self.stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &self.back, 0);
            l.Close().unwrap();
            let run: ID3D12CommandList = l.cast().unwrap();
            self.queue.ExecuteCommandLists(&[Some(run)]);
            self.done += 1;
            self.queue.Signal(&self.fence, self.done).unwrap();
            while self.fence.GetCompletedValue() < self.done {
                std::thread::yield_now();
            }
            self.allocator.Reset().unwrap();
            l.Reset(&self.allocator, None).unwrap();
            let mut data = std::ptr::null_mut();
            self.back.Map(0, Some(&D3D12_RANGE { Begin: 0, End: 16 }), Some(&mut data)).unwrap();
            let t = std::slice::from_raw_parts(data.cast::<u64>(), 2).to_vec();
            self.back.Unmap(0, None);
            let f = self.queue.GetTimestampFrequency().unwrap_or(1).max(1);
            t[1].saturating_sub(t[0]) as f64 * 1e6 / f as f64 / f64::from(DISPATCHES)
        }
    }
}

#[test]
#[ignore = "a measurement on the card: run it by name with --ignored --nocapture"]
fn narrow_waits_against_a_global_one() {
    let Some(mut rig) = Rig::new() else {
        eprintln!("no hardware adapter with enhanced barriers; skipped");
        return;
    };
    let _ = &rig.device;
    eprintln!("waits between {DISPATCHES} small dispatches on {}, microseconds a dispatch, best of 5", rig.card);
    let kinds = [
        Wait::None,
        Wait::LegacyGlobal,
        Wait::LegacyBuffer,
        Wait::EnhancedGlobal,
        Wait::EnhancedBuffer,
        Wait::EnhancedGlobalOtherStage,
        Wait::EnhancedGlobalLaterStage,
    ];
    for (groups, work) in [(1u32, 64u32), (8, 256), (64, 256), (256, 64)] {
        for chained in [false, true] {
            rig.run(Wait::None, groups, work, chained);
            let row: Vec<String> = kinds
                .iter()
                .map(|&k| {
                    let best = (0..5).map(|_| rig.run(k, groups, work, chained)).fold(f64::MAX, f64::min);
                    format!("{k:?} {best:.2}")
                })
                .collect();
            eprintln!(
                "{groups} groups of 64, {work} steps, {}: {}",
                if chained { "every dispatch on one buffer" } else { "eight buffers in turn" },
                row.join(", ")
            );
        }
    }
}
