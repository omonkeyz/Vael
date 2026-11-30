const SOURCE: &str = include_str!("stagebench.hlsl");

use super::waits::{self, Access, COMPUTED, DRAWN, Done, READ, Region, WRITE};
use std::path::PathBuf;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::{
    D3D_FEATURE_LEVEL_12_0, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

const SYNC_PIXEL: u32 = 0x10;
const SYNC_COMPUTE: u32 = 0x80;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Call {
    Dispatch { which: u32, k: u32 },
    Draw { which: u32 },
    Wait { before: u32 },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Translation {
    EveryWait,
    Stages,
    Broken,
}

const SHAPES: [&str; 2] = [
    "dispatch, wait for compute, draw, wait for compute (left out), dispatch, wait for pixel and compute, draw, wait for pixel",
    "dispatch, wait for compute, draw, wait for pixel, dispatch, wait for pixel (left out), draw, wait for pixel and compute, draw, wait for pixel",
];

fn script(rounds: u32, shape: usize) -> Vec<Call> {
    let mut calls = Vec::new();
    for r in 0..rounds {
        let mut put = |c: Call| calls.push(c);
        put(Call::Dispatch { which: 0, k: r });
        put(Call::Wait {
            before: SYNC_COMPUTE,
        });
        put(Call::Draw { which: 0 });
        if shape == 0 {
            put(Call::Wait {
                before: SYNC_COMPUTE,
            });
            put(Call::Dispatch {
                which: 1,
                k: r ^ 0x55,
            });
        } else {
            put(Call::Wait { before: SYNC_PIXEL });
            put(Call::Dispatch {
                which: 1,
                k: r ^ 0x55,
            });
            put(Call::Wait { before: SYNC_PIXEL });
            put(Call::Draw { which: 0 });
        }
        put(Call::Wait {
            before: SYNC_PIXEL | SYNC_COMPUTE,
        });
        put(Call::Draw { which: 1 });
        put(Call::Wait { before: SYNC_PIXEL });
    }
    calls
}

fn translate(calls: &[Call], how: Translation) -> (Vec<Option<Call>>, usize) {
    let region = Region::default();
    let mut kept = 0;
    let out = calls
        .iter()
        .map(|&c| match c {
            Call::Dispatch { .. } => {
                region.call(COMPUTED);
                Some(c)
            }
            Call::Draw { .. } => {
                region.call(DRAWN);
                region.op(None);
                Some(c)
            }
            Call::Wait { before } => {
                let wait = Some(waits::Wait {
                    before,
                    ..waits::Wait::default()
                });
                let keep = match how {
                    Translation::EveryWait => true,
                    Translation::Stages => region.wait(false, wait) == Done::Kept,
                    Translation::Broken => false,
                };
                kept += usize::from(keep);
                keep.then_some(c)
            }
        })
        .collect();
    (out, kept)
}

fn slow(mut v: u32, spin: u32) -> u32 {
    for _ in 0..spin {
        v = v.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
    }
    v
}

fn expected(calls: &[Call], start: &[Vec<u32>; 3], spin: u32) -> [Vec<u32>; 3] {
    let [mut a, mut b, mut c] = start.clone();
    let pads: Vec<u32> = (0..a.len() as u32)
        .map(|i| slow(i, spin) & 0x8000_0000)
        .collect();
    for call in calls {
        match *call {
            Call::Dispatch { which: 0, k } => a
                .iter_mut()
                .zip(&pads)
                .for_each(|(v, p)| *v = v.wrapping_mul(3).wrapping_add(k).wrapping_add(*p)),
            Call::Dispatch { k, .. } => c
                .iter_mut()
                .zip(&pads)
                .for_each(|(v, p)| *v = v.wrapping_mul(7).wrapping_add(k).wrapping_add(*p)),
            Call::Draw { which } => {
                let add = if which == 0 { &a } else { &c };
                for (i, v) in b.iter_mut().enumerate() {
                    *v = v.wrapping_mul(5).wrapping_add(add[i]).wrapping_add(pads[i]);
                }
            }
            Call::Wait { .. } => {}
        }
    }
    [a, b, c]
}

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
    let thread = format!("{:?}", std::thread::current().id())
        .chars()
        .filter(char::is_ascii_digit)
        .collect::<String>();
    let dir = std::env::current_exe()
        .ok()?
        .parent()?
        .join(format!("stagebench-{thread}"));
    std::fs::create_dir_all(&dir).ok()?;
    let source = dir.join("stagebench.hlsl");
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

fn code(b: &[u8]) -> D3D12_SHADER_BYTECODE {
    D3D12_SHADER_BYTECODE {
        pShaderBytecode: b.as_ptr().cast(),
        BytecodeLength: b.len(),
    }
}

fn buffer_desc(size: u64, flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
        ..Default::default()
    }
}

unsafe fn buffer(
    device: &ID3D12Device,
    size: u64,
    kind: D3D12_HEAP_TYPE,
    state: D3D12_RESOURCE_STATES,
    flags: D3D12_RESOURCE_FLAGS,
) -> ID3D12Resource {
    let mut out: Option<ID3D12Resource> = None;
    unsafe {
        device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES {
                    Type: kind,
                    ..Default::default()
                },
                D3D12_HEAP_FLAG_NONE,
                &buffer_desc(size, flags),
                state,
                None,
                &mut out,
            )
            .unwrap();
    }
    out.unwrap()
}

fn uav_all() -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                pResource: std::mem::ManuallyDrop::new(None),
            }),
        },
    }
}

struct Card {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    submitted: u64,
    root: ID3D12RootSignature,
    compute: ID3D12PipelineState,
    graphics: ID3D12PipelineState,
    slots: ID3D12PipelineState,
    table: ID3D12PipelineState,
    root_raw: ID3D12PipelineState,
    name: String,
}

impl Card {
    unsafe fn new() -> Option<Card> {
        let shaders = [("cs", "cs_6_0"), ("vs", "vs_6_0"), ("ps", "ps_6_0"), ("ps_slots", "ps_6_0"), ("ps_table", "ps_6_0"), ("ps_root", "ps_6_0")]
            .map(|(e, t)| compile(e, t));
        if shaders.iter().any(Option::is_none) {
            eprintln!("no dxc.exe, or the bench shaders did not compile; skipped");
            return None;
        }
        let [cs, vs, ps, ps_slots, ps_table, ps_root] = shaders.map(Option::unwrap);
        unsafe {
            let mut device: Option<ID3D12Device> = None;
            if D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device).is_err() {
                eprintln!("no device; skipped");
                return None;
            }
            let device = device.unwrap();
            let desc = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
                .and_then(|f| f.EnumAdapterByLuid::<IDXGIAdapter1>(device.GetAdapterLuid()))
                .and_then(|a| a.GetDesc1())
                .unwrap();
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                eprintln!("a software adapter; skipped");
                return None;
            }
            let name = String::from_utf16_lossy(&desc.Description)
                .trim_end_matches('\0')
                .to_owned();
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .unwrap();
            let allocator: ID3D12CommandAllocator = device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .unwrap();
            let list: ID3D12GraphicsCommandList = device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                .unwrap();
            list.Close().unwrap();
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let root: ID3D12RootSignature = device.CreateRootSignature(0, &cs).unwrap();
            let compute: ID3D12PipelineState = device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: code(&cs),
                    ..Default::default()
                })
                .unwrap();
            let pixel = |ps: &[u8]| -> ID3D12PipelineState { device
                .CreateGraphicsPipelineState(&D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    VS: code(&vs),
                    PS: code(ps),
                    SampleMask: u32::MAX,
                    RasterizerState: D3D12_RASTERIZER_DESC {
                        FillMode: D3D12_FILL_MODE_SOLID,
                        CullMode: D3D12_CULL_MODE_NONE,
                        DepthClipEnable: true.into(),
                        ..Default::default()
                    },
                    PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                    NumRenderTargets: 0,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    ..Default::default()
                })
                .unwrap() };
            let graphics = pixel(&ps);
            let slots = pixel(&ps_slots);
            let table = pixel(&ps_table);
            let root_raw = pixel(&ps_root);
            Some(Card {
                device,
                queue,
                allocator,
                list,
                fence,
                submitted: 0,
                root,
                compute,
                graphics,
                slots,
                table,
                root_raw,
                name,
            })
        }
    }

    unsafe fn run(&mut self, record: &dyn Fn(&ID3D12GraphicsCommandList)) {
        unsafe {
            self.allocator.Reset().unwrap();
            self.list.Reset(&self.allocator, None).unwrap();
            record(&self.list);
            self.list.Close().unwrap();
            self.queue
                .ExecuteCommandLists(&[Some(self.list.cast::<ID3D12CommandList>().unwrap())]);
            self.submitted += 1;
            self.queue.Signal(&self.fence, self.submitted).unwrap();
            while self.fence.GetCompletedValue() < self.submitted {
                std::thread::yield_now();
            }
            assert!(
                self.device.GetDeviceRemovedReason().is_ok(),
                "the card was lost"
            );
        }
    }

    unsafe fn frame(
        &mut self,
        calls: &[Option<Call>],
        size: u32,
        spin: u32,
        start: &[Vec<u32>; 3],
    ) -> (f64, [Vec<u32>; 3]) {
        let n = u64::from(size * size) * 4;
        unsafe {
            let flags = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
            let bufs: Vec<ID3D12Resource> = (0..3)
                .map(|_| {
                    buffer(
                        &self.device,
                        n,
                        D3D12_HEAP_TYPE_DEFAULT,
                        D3D12_RESOURCE_STATE_COMMON,
                        flags,
                    )
                })
                .collect();
            let up = buffer(
                &self.device,
                n * 3,
                D3D12_HEAP_TYPE_UPLOAD,
                D3D12_RESOURCE_STATE_GENERIC_READ,
                D3D12_RESOURCE_FLAG_NONE,
            );
            let back = buffer(
                &self.device,
                n * 3 + 16,
                D3D12_HEAP_TYPE_READBACK,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_FLAG_NONE,
            );
            let mut stamps: Option<ID3D12QueryHeap> = None;
            self.device
                .CreateQueryHeap(
                    &D3D12_QUERY_HEAP_DESC {
                        Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                        Count: 2,
                        NodeMask: 0,
                    },
                    &mut stamps,
                )
                .unwrap();
            let stamps = stamps.unwrap();
            let mut at = std::ptr::null_mut();
            up.Map(0, None, Some(&mut at)).unwrap();
            for (i, v) in start.iter().enumerate() {
                std::ptr::copy_nonoverlapping(
                    v.as_ptr(),
                    at.cast::<u32>().add(i * (size * size) as usize),
                    v.len(),
                );
            }
            up.Unmap(0, None);
            self.run(&|l| {
                for (i, b) in bufs.iter().enumerate() {
                    l.CopyBufferRegion(b, 0, &up, i as u64 * n, n);
                }
            });
            let groups = (size * size).div_ceil(64);
            let (root, compute, graphics) = (
                self.root.clone(),
                self.compute.clone(),
                self.graphics.clone(),
            );
            self.run(&|l| {
                l.ResourceBarrier(
                    &bufs
                        .iter()
                        .map(|b| {
                            crate::host::transition(
                                b,
                                D3D12_RESOURCE_STATE_COMMON,
                                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                            )
                        })
                        .collect::<Vec<_>>(),
                );
                l.SetComputeRootSignature(&root);
                l.SetGraphicsRootSignature(&root);
                for (slot, b) in bufs.iter().enumerate() {
                    l.SetComputeRootUnorderedAccessView(1 + slot as u32, b.GetGPUVirtualAddress());
                    l.SetGraphicsRootUnorderedAccessView(1 + slot as u32, b.GetGPUVirtualAddress());
                }
                l.RSSetViewports(&[D3D12_VIEWPORT {
                    Width: size as f32,
                    Height: size as f32,
                    MaxDepth: 1.0,
                    ..Default::default()
                }]);
                l.RSSetScissorRects(&[RECT {
                    left: 0,
                    top: 0,
                    right: size as i32,
                    bottom: size as i32,
                }]);
                l.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                l.ResourceBarrier(&[uav_all()]);
                l.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                for call in calls.iter().flatten() {
                    match *call {
                        Call::Dispatch { which, k } => {
                            l.SetPipelineState(&compute);
                            l.SetComputeRoot32BitConstants(
                                0,
                                4,
                                [k, size, which, spin].as_ptr().cast(),
                                0,
                            );
                            l.Dispatch(groups, 1, 1);
                        }
                        Call::Draw { which } => {
                            l.SetPipelineState(&graphics);
                            l.SetGraphicsRoot32BitConstants(
                                0,
                                4,
                                [0, size, which, spin].as_ptr().cast(),
                                0,
                            );
                            l.DrawInstanced(3, 1, 0, 0);
                        }
                        Call::Wait { .. } => l.ResourceBarrier(&[uav_all()]),
                    }
                }
                l.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                l.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &back, n * 3);
                l.ResourceBarrier(
                    &bufs
                        .iter()
                        .map(|b| {
                            crate::host::transition(
                                b,
                                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                                D3D12_RESOURCE_STATE_COPY_SOURCE,
                            )
                        })
                        .collect::<Vec<_>>(),
                );
                for (i, b) in bufs.iter().enumerate() {
                    l.CopyBufferRegion(&back, i as u64 * n, b, 0, n);
                }
            });
            let frequency = self.queue.GetTimestampFrequency().unwrap() as f64;
            back.Map(0, None, Some(&mut at)).unwrap();
            let words = std::slice::from_raw_parts(at.cast::<u32>(), (n * 3 / 4) as usize);
            let per = (size * size) as usize;
            let out = [0, 1, 2].map(|i| words[i * per..(i + 1) * per].to_vec());
            let t =
                std::slice::from_raw_parts(at.cast::<u8>().add((n * 3) as usize).cast::<u64>(), 2);
            let ms = t[1].saturating_sub(t[0]) as f64 / frequency * 1e3;
            back.Unmap(0, None);
            (ms, out)
        }
    }
}

fn start(size: u32) -> [Vec<u32>; 3] {
    [1u32, 2, 3].map(|s| {
        (0..size * size)
            .map(|i| i.wrapping_mul(2_654_435_761).wrapping_add(s))
            .collect()
    })
}

#[test]
fn waits_left_out_by_stage_give_what_every_wait_gives() {
    let Some(mut card) = (unsafe { Card::new() }) else {
        return;
    };
    let (size, spin, rounds) = (128, 64, 24);
    let start = start(size);
    for shape in 0..SHAPES.len() {
        let calls = script(rounds, shape);
        let want = expected(&calls, &start, spin);
        for how in [Translation::EveryWait, Translation::Stages] {
            let (translated, kept) = translate(&calls, how);
            for _ in 0..3 {
                let (_, got) = unsafe { card.frame(&translated, size, spin, &start) };
                assert!(
                    got == want,
                    "{how:?} ({kept} waits kept), {}: the buffers are not what the calls in order give",
                    SHAPES[shape]
                );
            }
        }
        let titles = calls
            .iter()
            .filter(|c| matches!(c, Call::Wait { .. }))
            .count();
        let (_, kept) = translate(&calls, Translation::Stages);
        assert_eq!(
            titles - kept,
            rounds as usize,
            "one wait a round is left out: {}",
            SHAPES[shape]
        );
    }
}

#[test]
#[ignore = "benchmark; run by name with --ignored --nocapture"]
fn waits_left_out_by_stage_cost_and_results() {
    let Some(mut card) = (unsafe { Card::new() }) else {
        return;
    };
    let rounds = 160u32;
    for shape in 0..SHAPES.len() {
        let calls = script(rounds, shape);
        let titles = calls
            .iter()
            .filter(|c| matches!(c, Call::Wait { .. }))
            .count();
        eprintln!(
            "{}; {rounds} rounds, {titles} title waits, on {}",
            SHAPES[shape], card.name
        );
        for (size, spin) in [(64u32, 4u32), (128, 16), (256, 64), (1024, 64), (1024, 512)] {
            let start = start(size);
            let want = expected(&calls, &start, spin);
            eprintln!("  {size}x{size} threads and pixels a call, {spin} steps each");
            let mut base = None;
            for how in [
                Translation::EveryWait,
                Translation::Stages,
                Translation::Broken,
            ] {
                let (translated, kept) = translate(&calls, how);
                unsafe { card.frame(&translated, size, spin, &start) };
                let mut times = Vec::new();
                let mut right = 0;
                for _ in 0..9 {
                    let (ms, got) = unsafe { card.frame(&translated, size, spin, &start) };
                    times.push(ms);
                    right += usize::from(got == want);
                }
                times.sort_by(f64::total_cmp);
                let m = times[times.len() / 2];
                let all = *base.get_or_insert(m);
                let saved = (all - m) * 1e3 / (titles - kept).max(1) as f64;
                eprintln!(
                    "    {how:<10?} {kept:4} waits kept  {m:8.3} ms  {saved:6.2} us saved a wait left out  right {right}/9"
                );
                if how != Translation::Broken {
                    assert_eq!(
                        right, 9,
                        "{how:?}: the buffers are not what the calls in order give"
                    );
                }
            }
        }
    }
}

#[test]
#[ignore = "benchmark; run by name with --ignored --nocapture"]
fn which_boundaries_cost_a_drain() {
    let Some(mut card) = (unsafe { Card::new() }) else {
        return;
    };
    let w = Call::Wait { before: 1 };
    let c = Call::Dispatch { which: 1, k: 3 };
    let d = Call::Draw { which: 0 };
    let shapes: [(&str, Vec<Call>); 8] = [
        ("dispatch, wait, draw, wait", vec![c, w, d, w]),
        ("dispatch, draw, wait", vec![c, d, w]),
        ("dispatch, wait, draw", vec![c, w, d]),
        ("dispatch, draw", vec![c, d]),
        ("draw, wait", vec![d, w]),
        ("draw", vec![d]),
        ("dispatch, wait", vec![c, w]),
        ("dispatch", vec![c]),
    ];
    eprintln!(
        "on {}: 320 calls of each shape repeated, medians of 9",
        card.name
    );
    for (size, spin) in [(64u32, 4u32), (256, 64)] {
        let start = start(size);
        eprintln!("  {size}x{size} threads and pixels a call, {spin} steps each");
        for (name, shape) in &shapes {
            let calls: Vec<Option<Call>> = shape
                .iter()
                .cycle()
                .take(
                    320 / shape
                        .iter()
                        .filter(|x| !matches!(x, Call::Wait { .. }))
                        .count()
                        * shape.len(),
                )
                .map(|&x| Some(x))
                .collect();
            let waits = calls
                .iter()
                .flatten()
                .filter(|x| matches!(x, Call::Wait { .. }))
                .count();
            unsafe { card.frame(&calls, size, spin, &start) };
            let mut t: Vec<f64> = (0..9)
                .map(|_| unsafe { card.frame(&calls, size, spin, &start) }.0)
                .collect();
            t.sort_by(f64::total_cmp);
            let m = t[4];
            eprintln!(
                "    {name:<28} {waits:4} waits  {m:8.3} ms  {:6.2} us a call",
                m * 1e3 / 320.0
            );
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Slot {
    Draw { read: u32, write: u32, k: u32 },
    Wait,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Item {
    Draw { read: u32, write: u32, k: u32 },
    Drain,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Drain {
    Layer,
    Barrier,
    BarrierAndDispatch,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Way {
    EveryWait,
    Hazards,
    HazardsBroken,
    NoWaits,
}

fn slot_access(read: u32, write: u32, n: u64) -> Access {
    let mut a = Access::default();
    a.add(u64::from(read) * n, n, READ);
    a.add(u64::from(write) * n, n, READ);
    a.add(u64::from(write) * n, n, WRITE);
    a
}

fn slot_translate(calls: &[Slot], how: Way, n: u64) -> (Vec<Item>, usize) {
    let region = Region::default();
    let pixel = Some(waits::Wait { before: SYNC_PIXEL, ..waits::Wait::default() });
    let mut out = Vec::new();
    region.wait(false, pixel);
    for &c in calls {
        match c {
            Slot::Draw { read, write, k } => {
                region.call(DRAWN);
                if region.op(Some(&slot_access(read, write, n))) && how != Way::HazardsBroken {
                    out.push(Item::Drain);
                }
                out.push(Item::Draw { read, write, k });
            }
            Slot::Wait => {
                let keep = match how {
                    Way::EveryWait => true,
                    Way::NoWaits => false,
                    Way::Hazards | Way::HazardsBroken => region.wait(false, pixel) == Done::Kept,
                };
                if keep {
                    out.push(Item::Drain);
                }
            }
        }
    }
    if region.close() && how != Way::HazardsBroken {
        out.push(Item::Drain);
    }
    let drains = out.iter().filter(|i| matches!(i, Item::Drain)).count();
    (out, drains)
}

fn slot_expected(calls: &[Slot], start: &[u32], n: usize, spin: u32) -> Vec<u32> {
    let mut a = start.to_vec();
    let pads: Vec<u32> = (0..n as u32).map(|i| slow(i, spin) & 0x8000_0000).collect();
    for c in calls {
        if let Slot::Draw { read, write, k } = *c {
            let (r, w) = (read as usize * n, write as usize * n);
            for i in 0..n {
                a[w + i] = a[w + i].wrapping_mul(5).wrapping_add(a[r + i]).wrapping_add(k).wrapping_add(pads[i]);
            }
        }
    }
    a
}

impl Card {
    unsafe fn slot_frame(&mut self, items: &[Item], drain: Drain, size: u32, spin: u32, start: &[u32]) -> (f64, Vec<u32>) {
        let bytes = start.len() as u64 * 4;
        unsafe {
            let buf = buffer(&self.device, bytes, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
            let up = buffer(&self.device, bytes, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_RESOURCE_FLAG_NONE);
            let spare = buffer(&self.device, 4096, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
            let back = buffer(&self.device, bytes + 16, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_FLAG_NONE);
            let mut stamps: Option<ID3D12QueryHeap> = None;
            self.device
                .CreateQueryHeap(&D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 2, NodeMask: 0 }, &mut stamps)
                .unwrap();
            let stamps = stamps.unwrap();
            let mut at = std::ptr::null_mut();
            up.Map(0, None, Some(&mut at)).unwrap();
            std::ptr::copy_nonoverlapping(start.as_ptr(), at.cast::<u32>(), start.len());
            up.Unmap(0, None);
            self.run(&|l| l.CopyBufferRegion(&buf, 0, &up, 0, bytes));
            let (root, slots, compute) = (self.root.clone(), self.slots.clone(), self.compute.clone());
            let heap: ID3D12DescriptorHeap = self
                .device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 1,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .unwrap();
            self.device.CreateUnorderedAccessView(
                &buf,
                None,
                Some(&D3D12_UNORDERED_ACCESS_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                    Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_UAV { FirstElement: 0, NumElements: start.len() as u32, Flags: D3D12_BUFFER_UAV_FLAG_RAW, ..Default::default() },
                    },
                }),
                heap.GetCPUDescriptorHandleForHeapStart(),
            );
            self.run(&|l| {
                l.ResourceBarrier(&[crate::host::transition(&buf, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
                l.SetDescriptorHeaps(&[Some(heap.clone())]);
                l.SetGraphicsRootSignature(&root);
                l.SetGraphicsRootDescriptorTable(4, heap.GetGPUDescriptorHandleForHeapStart());
                l.SetGraphicsRootUnorderedAccessView(5, buf.GetGPUVirtualAddress());
                l.SetComputeRootSignature(&root);
                for slot in 0..3 {
                    l.SetGraphicsRootUnorderedAccessView(1 + slot, buf.GetGPUVirtualAddress());
                    l.SetComputeRootUnorderedAccessView(1 + slot, spare.GetGPUVirtualAddress());
                }
                l.SetComputeRoot32BitConstants(0, 4, [0u32, 0, 0, 0].as_ptr().cast(), 0);
                l.RSSetViewports(&[D3D12_VIEWPORT { Width: size as f32, Height: size as f32, MaxDepth: 1.0, ..Default::default() }]);
                l.RSSetScissorRects(&[RECT { left: 0, top: 0, right: size as i32, bottom: size as i32 }]);
                l.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                l.SetPipelineState(&slots);
                l.ResourceBarrier(&[uav_all()]);
                l.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                for item in items {
                    match *item {
                        Item::Draw { read, write, k } => {
                            l.SetGraphicsRoot32BitConstants(0, 4, [k, size, read | write << 16, spin].as_ptr().cast(), 0);
                            l.DrawInstanced(3, 1, 0, 0);
                        }
                        Item::Drain => match drain {
                            Drain::Layer => crate::list::shader_writes_seen(l),
                            Drain::Barrier => l.ResourceBarrier(&[uav_all()]),
                            Drain::BarrierAndDispatch => {
                                l.ResourceBarrier(&[uav_all()]);
                                l.SetPipelineState(&compute);
                                l.Dispatch(1, 1, 1);
                                l.ResourceBarrier(&[uav_all()]);
                                l.SetPipelineState(&slots);
                            }
                        },
                    }
                }
                l.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                l.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &back, bytes);
                l.ResourceBarrier(&[crate::host::transition(&buf, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                l.CopyBufferRegion(&back, 0, &buf, 0, bytes);
            });
            let frequency = self.queue.GetTimestampFrequency().unwrap() as f64;
            back.Map(0, None, Some(&mut at)).unwrap();
            let out = std::slice::from_raw_parts(at.cast::<u32>(), start.len()).to_vec();
            let t = std::slice::from_raw_parts(at.cast::<u8>().add(bytes as usize).cast::<u64>(), 2);
            let ms = t[1].saturating_sub(t[0]) as f64 / frequency * 1e3;
            back.Unmap(0, None);
            (ms, out)
        }
    }
}

fn slot_start(slots: u32, n: u32) -> Vec<u32> {
    (0..slots * n).map(|i| i + 1).collect()
}

fn random_slots(next: &mut impl FnMut() -> u64, slots: u32, draws: usize) -> Vec<Slot> {
    let mut calls = Vec::new();
    let (mut read_since, mut written_since) = (0u64, 0u64);
    for d in 0..draws {
        let read = (next() % u64::from(slots)) as u32;
        let write = (next() % u64::from(slots)) as u32;
        let (r, w) = (1u64 << read | 1u64 << write, 1u64 << write);
        if written_since & r != 0 || read_since & w != 0 {
            calls.push(Slot::Wait);
            (read_since, written_since) = (0, 0);
        }
        calls.push(Slot::Draw { read, write, k: d as u32 * 3 + 1 });
        (read_since, written_since) = (read_since | r, written_since | w);
        if next() % 5 != 0 {
            calls.push(Slot::Wait);
            (read_since, written_since) = (0, 0);
        }
    }
    calls
}

fn views(card: &Card) -> [(&'static str, ID3D12PipelineState); 3] {
    [("a raw root view", card.root_raw.clone()), ("a raw view in a table", card.table.clone()), ("a structured root view", card.slots.clone())]
}

#[test]
fn shader_writes_are_seen_by_every_view_after_the_layers_drain() {
    let Some(mut card) = (unsafe { Card::new() }) else {
        return;
    };
    let (size, spin, slots) = (96u32, 96u32, 6u32);
    let n = size * size;
    let start = slot_start(slots, n);
    let d = |read: u32, write: u32, k: u32| Item::Draw { read, write, k };
    let b = Item::Drain;
    let items = [d(5, 4, 1), b, d(4, 1, 4), b, d(1, 2, 7), b, d(2, 1, 10), b, d(4, 5, 13), b, d(3, 1, 16), b, d(1, 2, 22)];
    let calls: Vec<Slot> = items.iter().filter_map(|i| if let Item::Draw { read, write, k } = *i { Some(Slot::Draw { read, write, k }) } else { None }).collect();
    let want = slot_expected(&calls, &start, n as usize, spin);
    let plain = card.slots.clone();
    for (view, pipeline) in views(&card) {
        card.slots = pipeline;
        let mut wrong = [0usize; 2];
        for (at, drain) in [Drain::Layer, Drain::Barrier].into_iter().enumerate() {
            for _ in 0..20 {
                wrong[at] += usize::from(unsafe { card.slot_frame(&items, drain, size, spin, &start) }.1 != want);
            }
        }
        eprintln!("on {}: draws reading {view} what earlier draws wrote, a drain between each: the layer's drain {} of 20 wrong, a plain UAV barrier {} of 20 wrong", card.name, wrong[0], wrong[1]);
        assert_eq!(wrong[0], 0, "{view}: the layer's drain left a shader write unseen");
    }
    card.slots = plain;
}

#[test]
fn waits_left_out_for_no_hazard_give_what_every_wait_gives() {
    let Some(mut card) = (unsafe { Card::new() }) else {
        return;
    };
    let (size, spin, slots) = (96u32, 96u32, 6u32);
    let n = size * size;
    let start = slot_start(slots, n);
    let plain = card.slots.clone();
    for (view, pipeline) in views(&card) {
        card.slots = pipeline;
        let mut seed = 0x6a09_e667_f3bc_c909u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let drain = Drain::Layer;
        let (mut runs, mut left_out, mut broken_wrong, mut none_wrong, mut broken_runs, mut barrier_wrong) = (0, 0usize, 0, 0, 0, 0);
        for _ in 0..48 {
            let calls = random_slots(&mut next, slots, 40);
            let want = slot_expected(&calls, &start, n as usize, spin);
            let waits = calls.iter().filter(|c| matches!(c, Slot::Wait)).count();
            let (items, drains) = slot_translate(&calls, Way::Hazards, u64::from(n) * 4);
            left_out += waits.saturating_sub(drains);
            for _ in 0..2 {
                let (_, got) = unsafe { card.slot_frame(&items, drain, size, spin, &start) };
                assert!(got == want, "{view}: waits left out for no hazard ({drains} drains for {waits} waits): the buffer is not what the draws in order give");
                runs += 1;
            }
            let (every, _) = slot_translate(&calls, Way::EveryWait, u64::from(n) * 4);
            assert!(unsafe { card.slot_frame(&every, drain, size, spin, &start) }.1 == want, "{view}: every wait kept: the buffer is not what the draws in order give");
            barrier_wrong += usize::from(unsafe { card.slot_frame(&every, Drain::Barrier, size, spin, &start) }.1 != want);
            let (broken, _) = slot_translate(&calls, Way::HazardsBroken, u64::from(n) * 4);
            if broken != items {
                broken_runs += 1;
                broken_wrong += usize::from(unsafe { card.slot_frame(&broken, drain, size, spin, &start) }.1 != want);
            }
            let (none, _) = slot_translate(&calls, Way::NoWaits, u64::from(n) * 4);
            none_wrong += usize::from(unsafe { card.slot_frame(&none, drain, size, spin, &start) }.1 != want);
        }
        eprintln!("on {}, draws reading {view}, the layer's drain: {runs} runs right with {left_out} waits left out for no hazard; the drains kept for a hazard left out too: {broken_wrong} of {broken_runs} wrong; every wait left out: {none_wrong} of 48 wrong; every wait kept as a plain UAV barrier: {barrier_wrong} of 48 wrong", card.name);
        assert!(left_out > 0, "no wait was left out");
        assert!(broken_wrong > 0, "the negative control never broke: the test cannot tell a needed drain");
    }
    card.slots = plain;
}

#[test]
#[ignore = "benchmark; run by name with --ignored --nocapture"]
fn waits_left_out_for_no_hazard_cost() {
    let Some(mut card) = (unsafe { Card::new() }) else {
        return;
    };
    const DRAWS: u32 = 600;
    eprintln!("on {}: {DRAWS} draws each followed by a title wait between pixel stages, medians of 9", card.name);
    for (size, spin, drain) in [(32u32, 8u32, Drain::Layer), (64, 16, Drain::Layer), (96, 32, Drain::Layer), (128, 32, Drain::Layer), (192, 96, Drain::Layer), (256, 96, Drain::Layer), (64, 16, Drain::Barrier), (192, 96, Drain::Barrier), (256, 96, Drain::Barrier)] {
        let n = size * size;
        let shapes: [(&str, Vec<Slot>); 2] = [
            ("each draw its own slot (no hazard)", (0..DRAWS).flat_map(|d| [Slot::Draw { read: d, write: d, k: d }, Slot::Wait]).collect()),
            ("each draw reads the slot the draw before wrote", (0..DRAWS).flat_map(|d| [Slot::Draw { read: d.saturating_sub(1), write: d, k: d }, Slot::Wait]).collect()),
        ];
        let start = slot_start(DRAWS, n);
        eprintln!("  {size}x{size} pixels a draw, {spin} steps each, drains as {drain:?}");
        for (name, calls) in &shapes {
            let want = slot_expected(calls, &start, n as usize, spin);
            let mut medians = Vec::new();
            for how in [Way::EveryWait, Way::Hazards] {
                let (items, drains) = slot_translate(calls, how, u64::from(n) * 4);
                unsafe { card.slot_frame(&items, drain, size, spin, &start) };
                let mut t = Vec::new();
                for _ in 0..9 {
                    let (ms, got) = unsafe { card.slot_frame(&items, drain, size, spin, &start) };
                    assert!(got == want || drain == Drain::Barrier, "{how:?}, {name}: the buffer is not what the draws in order give");
                    t.push(ms);
                }
                t.sort_by(f64::total_cmp);
                medians.push((t[4], drains));
            }
            let [(old, old_drains), (new, new_drains)] = [medians[0], medians[1]];
            let fewer = old_drains.saturating_sub(new_drains);
            let line = if fewer == 0 {
                format!("no wait left out, {:+.3} ms", new - old)
            } else {
                let saved = (old - new) * 1e3 / fewer as f64;
                format!("{saved:6.2} us a wait left out, {:6.3} ms for 600", saved * 600.0 / 1e3)
            };
            eprintln!("    {name:<48} old {old:8.3} ms ({:6.2} us a draw with its wait, {old_drains} drains)  new {new:8.3} ms ({new_drains} drains)  {line}", old * 1e3 / f64::from(DRAWS));
        }
    }
}


#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Join {
    Fence,
    FenceAndDrain,
    NoFence,
}

struct Across {
    compute_queue: ID3D12CommandQueue,
    lists: [(ID3D12CommandAllocator, ID3D12GraphicsCommandList); 2],
    join: ID3D12Fence,
    gate: ID3D12Fence,
    value: u64,
}

fn cs_expected(a: &mut [u32], k: u32, spin: u32) {
    for (i, v) in a.iter_mut().enumerate() {
        *v = v.wrapping_mul(3).wrapping_add(k).wrapping_add(slow(i as u32, spin) & 0x8000_0000);
    }
}

fn ps_expected(mem: &mut [u32], read: usize, write: usize, n: usize, k: u32, spin: u32) {
    for i in 0..n {
        let r = mem[read * n + i];
        let w = &mut mem[write * n + i];
        *w = w.wrapping_mul(5).wrapping_add(r).wrapping_add(k).wrapping_add(slow(i as u32, spin) & 0x8000_0000);
    }
}

impl Card {
    unsafe fn across(&self) -> Across {
        unsafe {
            let compute_queue: ID3D12CommandQueue =
                self.device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_COMPUTE, ..Default::default() }).unwrap();
            let lists = [D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_LIST_TYPE_COMPUTE].map(|kind| {
                let allocator: ID3D12CommandAllocator = self.device.CreateCommandAllocator(kind).unwrap();
                let list: ID3D12GraphicsCommandList = self.device.CreateCommandList(0, kind, &allocator, None).unwrap();
                list.Close().unwrap();
                (allocator, list)
            });
            Across {
                compute_queue,
                lists,
                join: self.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap(),
                gate: self.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap(),
                value: 0,
            }
        }
    }

    unsafe fn cross_queue_run(&mut self, x: &mut Across, producer_on_compute: bool, join: Join, size: u32, spin: u32, start: &[u32]) -> Vec<u32> {
        let n = (size * size) as usize;
        let bytes = start.len() as u64 * 4;
        unsafe {
            let buf = buffer(&self.device, bytes, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
            let up = buffer(&self.device, bytes, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_RESOURCE_FLAG_NONE);
            let back = buffer(&self.device, bytes, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_FLAG_NONE);
            let mut at = std::ptr::null_mut();
            up.Map(0, None, Some(&mut at)).unwrap();
            std::ptr::copy_nonoverlapping(start.as_ptr(), at.cast::<u32>(), start.len());
            up.Unmap(0, None);
            self.run(&|l| l.CopyBufferRegion(&buf, 0, &up, 0, bytes));
            let heap: ID3D12DescriptorHeap = self
                .device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 1,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .unwrap();
            self.device.CreateUnorderedAccessView(
                &buf,
                None,
                Some(&D3D12_UNORDERED_ACCESS_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                    Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_UAV { FirstElement: 0, NumElements: start.len() as u32, Flags: D3D12_BUFFER_UAV_FLAG_RAW, ..Default::default() },
                    },
                }),
                heap.GetCPUDescriptorHandleForHeapStart(),
            );
            let address = buf.GetGPUVirtualAddress();
            let groups = (n as u32).div_ceil(64);
            let record_cs = |l: &ID3D12GraphicsCommandList, ks: &[u32], lead: bool| {
                l.SetDescriptorHeaps(&[Some(heap.clone())]);
                l.SetComputeRootSignature(&self.root);
                l.SetPipelineState(&self.compute);
                l.SetComputeRootDescriptorTable(4, heap.GetGPUDescriptorHandleForHeapStart());
                for p in [1, 2, 3, 5] {
                    l.SetComputeRootUnorderedAccessView(p, address);
                }
                if lead {
                    crate::list::shader_writes_seen(l);
                }
                for &k in ks {
                    l.SetComputeRoot32BitConstants(0, 4, [k, size, 0, spin].as_ptr().cast(), 0);
                    l.Dispatch(groups, 1, 1);
                    crate::list::shader_writes_seen(l);
                }
            };
            let record_ps = |l: &ID3D12GraphicsCommandList, draws: &[(u32, u32, u32)], lead: bool| {
                l.SetDescriptorHeaps(&[Some(heap.clone())]);
                l.SetGraphicsRootSignature(&self.root);
                l.SetPipelineState(&self.root_raw);
                l.SetGraphicsRootDescriptorTable(4, heap.GetGPUDescriptorHandleForHeapStart());
                for p in [1, 2, 3, 5] {
                    l.SetGraphicsRootUnorderedAccessView(p, address);
                }
                l.RSSetViewports(&[D3D12_VIEWPORT { Width: size as f32, Height: size as f32, MaxDepth: 1.0, ..Default::default() }]);
                l.RSSetScissorRects(&[RECT { left: 0, top: 0, right: size as i32, bottom: size as i32 }]);
                l.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                if lead {
                    crate::list::shader_writes_seen(l);
                }
                for &(read, write, k) in draws {
                    l.SetGraphicsRoot32BitConstants(0, 4, [k, size, read | write << 16, spin].as_ptr().cast(), 0);
                    l.DrawInstanced(3, 1, 0, 0);
                    crate::list::shader_writes_seen(l);
                }
            };
            let lead = join == Join::FenceAndDrain;
            let (producer, consumer) = if producer_on_compute { (1, 0) } else { (0, 1) };
            let queues = [self.queue.clone(), x.compute_queue.clone()];
            for (i, (allocator, list)) in x.lists.iter().enumerate() {
                allocator.Reset().unwrap();
                list.Reset(allocator, None).unwrap();
                match (i == producer, producer_on_compute) {
                    (true, true) => record_cs(list, &[11, 12, 13, 14], false),
                    (false, true) => record_ps(list, &[(0, 1, 21), (1, 2, 22)], lead),
                    (true, false) => record_ps(list, &[(2, 0, 31), (0, 0, 32), (0, 0, 33)], false),
                    (false, false) => record_cs(list, &[41, 42], lead),
                }
                list.Close().unwrap();
            }
            x.value += 1;
            let v = x.value;
            queues[producer].Wait(&x.gate, v).unwrap();
            queues[producer].ExecuteCommandLists(&[Some(x.lists[producer].1.cast().unwrap())]);
            queues[producer].Signal(&x.join, v).unwrap();
            if join != Join::NoFence {
                queues[consumer].Wait(&x.join, v).unwrap();
            }
            queues[consumer].ExecuteCommandLists(&[Some(x.lists[consumer].1.cast().unwrap())]);
            self.submitted += 1;
            queues[consumer].Signal(&self.fence, self.submitted).unwrap();
            if join == Join::NoFence {
                while self.fence.GetCompletedValue() < self.submitted && self.device.GetDeviceRemovedReason().is_ok() {
                    std::thread::yield_now();
                }
            }
            x.gate.Signal(v).unwrap();
            while (x.join.GetCompletedValue() < v || self.fence.GetCompletedValue() < self.submitted) && self.device.GetDeviceRemovedReason().is_ok() {
                std::thread::yield_now();
            }
            assert!(self.device.GetDeviceRemovedReason().is_ok(), "the card was lost");
            self.run(&|l| l.CopyBufferRegion(&back, 0, &buf, 0, bytes));
            back.Map(0, None, Some(&mut at)).unwrap();
            let out = std::slice::from_raw_parts(at.cast::<u32>(), start.len()).to_vec();
            back.Unmap(0, None);
            out
        }
    }
}

fn cross_queue_expected(producer_on_compute: bool, start: &[u32], n: usize, spin: u32) -> Vec<u32> {
    let mut mem = start.to_vec();
    if producer_on_compute {
        for k in [11, 12, 13, 14] {
            cs_expected(&mut mem[..n], k, spin);
        }
        ps_expected(&mut mem, 0, 1, n, 21, spin);
        ps_expected(&mut mem, 1, 2, n, 22, spin);
    } else {
        ps_expected(&mut mem, 2, 0, n, 31, spin);
        ps_expected(&mut mem, 0, 0, n, 32, spin);
        ps_expected(&mut mem, 0, 0, n, 33, spin);
        for k in [41, 42] {
            cs_expected(&mut mem[..n], k, spin);
        }
    }
    mem
}

#[test]
fn a_compute_writer_and_a_pixel_root_view_reader_meet_across_queues_by_fence() {
    let Some(mut card) = (unsafe { Card::new() }) else {
        return;
    };
    let mut x = unsafe { card.across() };
    let (size, spin, runs) = (96u32, 64u32, 48usize);
    let n = (size * size) as usize;
    let start = slot_start(3, n as u32);
    for producer_on_compute in [true, false] {
        let want = cross_queue_expected(producer_on_compute, &start, n, spin);
        assert_ne!(want, start);
        let mut wrong = [0usize; 3];
        for (at, join) in [Join::Fence, Join::FenceAndDrain, Join::NoFence].into_iter().enumerate() {
            for _ in 0..runs {
                wrong[at] += usize::from(unsafe { card.cross_queue_run(&mut x, producer_on_compute, join, size, spin, &start) } != want);
            }
        }
        let (from, to) = if producer_on_compute { ("compute", "direct, a pixel shader through a raw root view") } else { ("direct, a pixel shader through a raw root view", "compute") };
        eprintln!(
            "on {}: writer on {from}, reader on {to}: fence wait only {} of {runs} wrong, fence wait and a leading drain {} of {runs} wrong, no fence {} of {runs} wrong",
            card.name, wrong[0], wrong[1], wrong[2]
        );
        assert_eq!(wrong[0], 0, "writer on {from}: the fence alone left a write unseen");
        assert_eq!(wrong[1], 0, "writer on {from}: the fence and the drain left a write unseen");
        assert_eq!(wrong[2], runs, "writer on {from}: without the fence the reader must read the old bytes every run");
    }
}
