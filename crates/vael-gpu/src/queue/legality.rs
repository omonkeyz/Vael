use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

pub(super) struct Probe {
    pub(super) device: ID3D12Device,
    pub(super) info: ID3D12InfoQueue,
    pub(super) compute: ID3D12CommandQueue,
    pub(super) direct: ID3D12CommandQueue,
    pub(super) fence: ID3D12Fence,
    pub(super) value: u64,
}

impl Probe {
    pub(super) fn new() -> Option<Probe> {
        unsafe {
            let mut debug: Option<ID3D12Debug> = None;
            D3D12GetDebugInterface(&mut debug).ok()?;
            debug?.EnableDebugLayer();
            let mut device: Option<ID3D12Device> = None;
            D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device).ok()?;
            let device = device?;
            let info = device.cast::<ID3D12InfoQueue>().ok()?;
            let queue = |kind| device.CreateCommandQueue::<ID3D12CommandQueue>(&D3D12_COMMAND_QUEUE_DESC { Type: kind, ..Default::default() });
            let compute = queue(D3D12_COMMAND_LIST_TYPE_COMPUTE).ok()?;
            let direct = queue(D3D12_COMMAND_LIST_TYPE_DIRECT).ok()?;
            let fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
            Some(Probe { device, info, compute, direct, fence, value: 0 })
        }
    }

    pub(super) fn messages(&self) -> Vec<String> {
        let mut out = Vec::new();
        unsafe {
            for i in 0..self.info.GetNumStoredMessages() {
                let mut len = 0;
                let _ = self.info.GetMessage(i, None, &mut len);
                let mut bytes = vec![0u8; len];
                let message = bytes.as_mut_ptr().cast::<D3D12_MESSAGE>();
                if self.info.GetMessage(i, Some(message), &mut len).is_ok() {
                    let m = &*message;
                    if m.Severity.0 <= D3D12_MESSAGE_SEVERITY_ERROR.0 {
                        let text = std::slice::from_raw_parts(m.pDescription, m.DescriptionByteLength);
                        out.push(String::from_utf8_lossy(text).trim_end_matches('\0').to_owned());
                    }
                }
            }
            self.info.ClearStoredMessages();
        }
        out
    }

    pub(super) fn texture(&self, format: DXGI_FORMAT, flags: D3D12_RESOURCE_FLAGS, state: D3D12_RESOURCE_STATES) -> ID3D12Resource {
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 64,
            Height: 64,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Flags: flags,
            ..Default::default()
        };
        let mut out: Option<ID3D12Resource> = None;
        unsafe {
            self.device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    state,
                    None,
                    &mut out,
                )
                .unwrap();
        }
        out.unwrap()
    }

    pub(super) fn run(&mut self, kind: D3D12_COMMAND_LIST_TYPE, record: impl FnOnce(&ID3D12GraphicsCommandList)) -> Vec<String> {
        unsafe {
            self.info.ClearStoredMessages();
            let allocator: ID3D12CommandAllocator = self.device.CreateCommandAllocator(kind).unwrap();
            let list: ID3D12GraphicsCommandList = self.device.CreateCommandList(0, kind, &allocator, None).unwrap();
            record(&list);
            let closed = list.Close();
            let queue = if kind == D3D12_COMMAND_LIST_TYPE_COMPUTE { &self.compute } else { &self.direct };
            if closed.is_ok() {
                queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
            }
            self.value += 1;
            queue.Signal(&self.fence, self.value).unwrap();
            while self.fence.GetCompletedValue() < self.value && self.device.GetDeviceRemovedReason().is_ok() {
                std::thread::yield_now();
            }
            let mut found = self.messages();
            if let Err(e) = closed {
                found.push(format!("close: {e}"));
            }
            found
        }
    }
}

pub(super) fn barrier(resource: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
    crate::host::transition(resource, before, after)
}

#[test]
#[ignore = "turns the debug layer on for the whole process; run by name with --ignored --nocapture"]
fn what_a_compute_list_may_hold_of_the_layers_own_steps() {
    let Some(mut p) = Probe::new() else {
        eprintln!("no debug layer or card; skipped");
        return;
    };
    let depth = p.texture(DXGI_FORMAT_R32_TYPELESS, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, D3D12_RESOURCE_STATE_DEPTH_WRITE);
    let twin = p.texture(DXGI_FORMAT_R32_FLOAT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    let plain = p.texture(DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
    let none = D3D12_RESOURCE_STATES(0);
    let srv = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
    let both = D3D12_RESOURCE_STATES(0x40 | 0x80);
    let (cd, cs) = (D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE);
    let uav = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
    let dw = D3D12_RESOURCE_STATE_DEPTH_WRITE;
    let compute = D3D12_COMMAND_LIST_TYPE_COMPUTE;
    let direct = D3D12_COMMAND_LIST_TYPE_DIRECT;
    let setup = p.run(direct, |l| unsafe { l.ResourceBarrier(&[barrier(&depth, dw, none)]) });
    assert!(setup.is_empty(), "{setup:?}");
    let plain_moves = p.run(compute, |l| unsafe { for (a, b) in [(uav, srv), (srv, cs), (cs, uav)] {
            l.ResourceBarrier(&[barrier(&plain, a, b)]);
        } });
    assert!(plain_moves.is_empty(), "compute states on a compute list: {plain_moves:?}");
    let pixel = p.run(compute, |l| unsafe { l.ResourceBarrier(&[barrier(&plain, uav, both)]);
        l.ResourceBarrier(&[barrier(&plain, both, uav)]); });
    eprintln!("the pixel read state on a compute list: {pixel:?}");
    assert!(!pixel.is_empty(), "the debug layer refuses the pixel read state on a compute list");
    let depth_copy = p.run(compute, |l| unsafe {
        l.ResourceBarrier(&[barrier(&depth, none, cd), barrier(&twin, uav, cs)]);
        l.CopyResource(&depth, &twin);
        l.ResourceBarrier(&[barrier(&depth, cd, srv), barrier(&twin, cs, uav)]);
        l.ResourceBarrier(&[barrier(&depth, srv, cs), barrier(&twin, uav, cd)]);
        l.CopyResource(&twin, &depth);
        l.ResourceBarrier(&[barrier(&depth, cs, none), barrier(&twin, cd, uav)]);
    });
    eprintln!("copies between a depth texture and its twin on a compute list: {depth_copy:?}");
    assert!(depth_copy.is_empty(), "{depth_copy:?}");
    assert!(unsafe { p.device.GetDeviceRemovedReason() }.is_ok(), "the card was lost running depth copies on the compute queue");
    let from_depth_write = p.run(compute, |l| unsafe { l.ResourceBarrier(&[barrier(&depth, none, dw)]);
        l.ResourceBarrier(&[barrier(&depth, dw, none)]); });
    eprintln!("a depth state on a compute list: {from_depth_write:?}");
    assert!(!from_depth_write.is_empty(), "the debug layer refuses a depth state on a compute list");
}

fn global(list: &ID3D12GraphicsCommandList, after: D3D12_BARRIER_ACCESS) {
    let seven: ID3D12GraphicsCommandList7 = list.cast().unwrap();
    let global = [D3D12_GLOBAL_BARRIER {
        SyncBefore: D3D12_BARRIER_SYNC_ALL,
        SyncAfter: D3D12_BARRIER_SYNC_ALL,
        AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
        AccessAfter: after,
    }];
    unsafe {
        seven.Barrier(&[D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_GLOBAL,
            NumBarriers: 1,
            Anonymous: D3D12_BARRIER_GROUP_0 { pGlobalBarriers: global.as_ptr() },
        }])
    };
}

#[test]
#[ignore = "turns the debug layer on for the whole process; run by name with --ignored --nocapture"]
fn the_drain_after_shader_writes_is_legal_on_both_host_queues() {
    let Some(mut p) = Probe::new() else {
        eprintln!("no debug layer or card; skipped");
        return;
    };
    let compute = D3D12_COMMAND_LIST_TYPE_COMPUTE;
    let direct = D3D12_COMMAND_LIST_TYPE_DIRECT;
    let full = crate::list::SHADER_WRITES_SEEN_BY;
    let graphics_only = D3D12_BARRIER_ACCESS(D3D12_BARRIER_ACCESS_VERTEX_BUFFER.0 | D3D12_BARRIER_ACCESS_INDEX_BUFFER.0);
    let masked = D3D12_BARRIER_ACCESS(full.0 & !graphics_only.0);
    let on_direct = p.run(direct, |l| global(l, full));
    eprintln!("the drain's full read access on a direct list: {on_direct:?}");
    assert!(on_direct.is_empty(), "{on_direct:?}");
    let full_on_compute = p.run(compute, |l| global(l, full));
    eprintln!("the drain's full read access on a compute list: {full_on_compute:?}");
    assert!(!full_on_compute.is_empty(), "the debug layer refuses vertex and index reads on a compute list");
    let masked_on_compute = p.run(compute, |l| global(l, masked));
    eprintln!("the drain without vertex and index reads on a compute list: {masked_on_compute:?}");
    assert!(masked_on_compute.is_empty(), "{masked_on_compute:?}");
    let layer_compute = p.run(compute, |l| unsafe { crate::list::shader_writes_seen(l) });
    eprintln!("the layer's drain on a compute list: {layer_compute:?}");
    assert!(layer_compute.is_empty(), "{layer_compute:?}");
    let layer_direct = p.run(direct, |l| unsafe { crate::list::shader_writes_seen(l) });
    assert!(layer_direct.is_empty(), "{layer_direct:?}");
    assert!(unsafe { p.device.GetDeviceRemovedReason() }.is_ok());
}

#[test]
#[ignore = "turns the debug layer on for the whole process; run by name with --ignored --nocapture"]
fn every_state_bit_a_compute_list_may_name() {
    let Some(mut p) = Probe::new() else {
        eprintln!("no debug layer or card; skipped");
        return;
    };
    let compute = D3D12_COMMAND_LIST_TYPE_COMPUTE;
    let none = D3D12_RESOURCE_STATES(0);
    let target = p.texture(DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, none);
    let depth = p.texture(DXGI_FORMAT_D32_FLOAT, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL, D3D12_RESOURCE_STATE_DEPTH_WRITE);
    let setup = p.run(D3D12_COMMAND_LIST_TYPE_DIRECT, |l| unsafe { l.ResourceBarrier(&[barrier(&depth, D3D12_RESOURCE_STATE_DEPTH_WRITE, none)]) });
    assert!(setup.is_empty(), "{setup:?}");
    let plain = p.texture(DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, none);
    let bits: [(u32, &str, &ID3D12Resource); 15] = [
        (0x1, "VERTEX_AND_CONSTANT_BUFFER", &plain),
        (0x2, "INDEX_BUFFER", &plain),
        (0x4, "RENDER_TARGET", &target),
        (0x8, "UNORDERED_ACCESS", &plain),
        (0x10, "DEPTH_WRITE", &depth),
        (0x20, "DEPTH_READ", &depth),
        (0x40, "NON_PIXEL_SHADER_RESOURCE", &plain),
        (0x80, "PIXEL_SHADER_RESOURCE", &plain),
        (0x100, "STREAM_OUT", &plain),
        (0x200, "INDIRECT_ARGUMENT", &plain),
        (0x400, "COPY_DEST", &plain),
        (0x800, "COPY_SOURCE", &plain),
        (0x1000, "RESOLVE_DEST", &target),
        (0x2000, "RESOLVE_SOURCE", &target),
        (0x100_0000, "SHADING_RATE_SOURCE", &plain),
    ];
    let mut refused = 0u32;
    let mut lines = Vec::new();
    for (bit, name, resource) in bits {
        let state = D3D12_RESOURCE_STATES(bit as i32);
        let found = p.run(compute, |l| unsafe {
            l.ResourceBarrier(&[barrier(resource, none, state)]);
            l.ResourceBarrier(&[barrier(resource, state, none)]);
        });
        let flagged = found.iter().any(|m| m.contains("invalid flags") && m.contains("compute command list"));
        if flagged {
            refused |= bit;
        }
        lines.push(format!("{name} {bit:#x}: {}", if flagged { "refused" } else { "allowed" }));
    }
    eprintln!("states a compute list may name, by the debug layer: {}", lines.join(", "));
    let tested: u32 = bits.iter().map(|b| b.0).fold(0, |a, b| a | b);
    assert_eq!(tested & !crate::host::two_queues::COMPUTE_STATES, refused, "the compute states the layer keeps are what the debug layer allows");
    assert!(unsafe { p.device.GetDeviceRemovedReason() }.is_ok());
}
