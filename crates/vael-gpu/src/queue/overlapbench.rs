const SOURCE: &str = include_str!("overlapbench.hlsl");

use std::path::PathBuf;
use std::time::Instant;
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

const NONE: u32 = u32::MAX;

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

fn compile() -> Option<Vec<u8>> {
    let dir = std::env::current_exe().ok()?.parent()?.join("overlapbench");
    std::fs::create_dir_all(&dir).ok()?;
    let source = dir.join("overlapbench.hlsl");
    std::fs::write(&source, SOURCE).ok()?;
    let out = dir.join("cs.cso");
    let ran = std::process::Command::new(dxc()?)
        .args(["-nologo", "-O3", "-T", "cs_6_0", "-E", "cs", "-Fo"])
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

#[derive(Clone, Copy, Debug)]
pub(super) struct Shape {
    pub(super) segments: u32,
    pub(super) a_dispatches: u32,
    pub(super) a_groups: u32,
    pub(super) a_work: u32,
    pub(super) b_dispatches: u32,
    pub(super) b_groups: u32,
    pub(super) b_work: u32,
    pub(super) lag: u32,
}

impl Shape {
    fn a_words(&self) -> u32 {
        self.a_groups * 64
    }
    fn b_words(&self) -> u32 {
        self.b_groups * 64
    }
    fn a_state(&self) -> u32 {
        0
    }
    fn b_state(&self) -> u32 {
        self.a_words()
    }
    fn a_slot(&self, s: u32) -> u32 {
        self.a_words() + self.b_words() + s * self.a_words()
    }
    fn b_slot(&self, s: u32) -> u32 {
        self.a_slot(self.segments) + s * self.b_words()
    }
    fn words(&self) -> u32 {
        self.b_slot(self.segments)
    }

    fn a_steps(&self, s: u32) -> Vec<[u32; 6]> {
        (0..self.a_dispatches)
            .map(|d| {
                let read = if d == 0 && s >= self.lag { self.b_slot(s - self.lag) } else { NONE };
                let write = if d + 1 == self.a_dispatches { self.a_slot(s) } else { NONE };
                [self.a_state(), read, write, s * 1000 + d, self.a_work, self.b_words() - 1]
            })
            .collect()
    }

    fn b_steps(&self, s: u32) -> Vec<[u32; 6]> {
        (0..self.b_dispatches)
            .map(|d| {
                let read = if d == 0 { self.a_slot(s) } else { NONE };
                let write = if d + 1 == self.b_dispatches { self.b_slot(s) } else { NONE };
                [self.b_state(), read, write, 7_000_000 + s * 1000 + d, self.b_work, self.a_words() - 1]
            })
            .collect()
    }

    pub(super) fn reference(&self) -> Vec<u32> {
        let mut mem = vec![0u32; self.words() as usize];
        let mut run = |mem: &mut Vec<u32>, steps: Vec<[u32; 6]>, threads: u32| {
            for [own, read, write, step, work, mask] in steps {
                for t in 0..threads {
                    let mut v = mem[(own + t) as usize];
                    if read != NONE {
                        v ^= mem[(read + (t & mask)) as usize].wrapping_mul(2654435761);
                    }
                    for _ in 0..work {
                        v = v.wrapping_mul(1664525).wrapping_add(1013904223).wrapping_add(step);
                    }
                    mem[(own + t) as usize] = v;
                    if write != NONE {
                        mem[(write + t) as usize] = v;
                    }
                }
            }
        };
        for s in 0..self.segments {
            run(&mut mem, self.a_steps(s), self.a_words());
            run(&mut mem, self.b_steps(s), self.b_words());
        }
        mem
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Mode {
    OneQueue,
    TwoQueues,
    TwoDirect,
}

pub(super) struct Bench {
    device: ID3D12Device2,
    direct: ID3D12CommandQueue,
    compute: ID3D12CommandQueue,
    second: ID3D12CommandQueue,
    fence: ID3D12Fence,
    fa: ID3D12Fence,
    fb: ID3D12Fence,
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
    value: u64,
    pub(super) card: String,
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

impl Bench {
    pub(super) fn new() -> Option<Bench> {
        let cs = compile()?;
        unsafe {
            let mut device: Option<ID3D12Device2> = None;
            D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device).ok()?;
            let device = device?;
            let desc = CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
                .and_then(|f| f.EnumAdapterByLuid::<IDXGIAdapter1>(device.GetAdapterLuid()))
                .and_then(|a| a.GetDesc1())
                .ok()?;
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                return None;
            }
            let card = String::from_utf16_lossy(&desc.Description).trim_end_matches('\0').to_owned();
            let queue = |kind| device.CreateCommandQueue::<ID3D12CommandQueue>(&D3D12_COMMAND_QUEUE_DESC { Type: kind, ..Default::default() });
            let direct = queue(D3D12_COMMAND_LIST_TYPE_DIRECT).ok()?;
            let compute = queue(D3D12_COMMAND_LIST_TYPE_COMPUTE).ok()?;
            let second = queue(D3D12_COMMAND_LIST_TYPE_DIRECT).ok()?;
            let fence = || device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE);
            let root: ID3D12RootSignature = device.CreateRootSignature(0, &cs).ok()?;
            let pso: ID3D12PipelineState = device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::ManuallyDrop::new(Some(root.clone())),
                    CS: D3D12_SHADER_BYTECODE { pShaderBytecode: cs.as_ptr().cast(), BytecodeLength: cs.len() },
                    ..Default::default()
                })
                .ok()?;
            Some(Bench { fence: fence().ok()?, fa: fence().ok()?, fb: fence().ok()?, device, direct, compute, second, root, pso, value: 0, card })
        }
    }

    fn record(&self, kind: D3D12_COMMAND_LIST_TYPE, mem: &ID3D12Resource, steps: &[[u32; 6]], groups: u32) -> (ID3D12CommandAllocator, ID3D12CommandList) {
        unsafe {
            let allocator: ID3D12CommandAllocator = self.device.CreateCommandAllocator(kind).unwrap();
            let list: ID3D12GraphicsCommandList = self.device.CreateCommandList(0, kind, &allocator, &self.pso).unwrap();
            list.SetComputeRootSignature(&self.root);
            list.SetComputeRootUnorderedAccessView(1, mem.GetGPUVirtualAddress());
            for step in steps {
                list.SetComputeRoot32BitConstants(0, 6, step.as_ptr().cast(), 0);
                list.Dispatch(groups, 1, 1);
                crate::list::shader_writes_seen(&list);
            }
            list.Close().unwrap();
            (allocator, list.cast().unwrap())
        }
    }

    fn wait_all(&mut self) {
        unsafe {
            self.value += 1;
            self.direct.Signal(&self.fence, self.value).unwrap();
            self.compute.Wait(&self.fence, self.value).unwrap();
            self.value += 1;
            self.compute.Signal(&self.fence, self.value).unwrap();
            self.second.Wait(&self.fence, self.value).unwrap();
            self.value += 1;
            self.second.Signal(&self.fence, self.value).unwrap();
            while self.fence.GetCompletedValue() < self.value {
                std::thread::yield_now();
            }
            assert!(self.device.GetDeviceRemovedReason().is_ok(), "the card was lost");
        }
    }

    pub(super) fn run(&mut self, shape: &Shape, mode: Mode, runs: usize) -> (Vec<u32>, f64) {
        let bytes = u64::from(shape.words()) * 4;
        unsafe {
            let mem = buffer(&self.device, bytes, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON);
            let zero = buffer(&self.device, bytes, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ);
            let back = buffer(&self.device, bytes, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
            let mut data = std::ptr::null_mut();
            zero.Map(0, None, Some(&mut data)).unwrap();
            std::ptr::write_bytes(data.cast::<u8>(), 0, bytes as usize);
            zero.Unmap(0, None);
            let b_kind = if mode == Mode::TwoQueues { D3D12_COMMAND_LIST_TYPE_COMPUTE } else { D3D12_COMMAND_LIST_TYPE_DIRECT };
            let mut kept = Vec::new();
            let mut a_lists = Vec::new();
            let mut b_lists = Vec::new();
            for s in 0..shape.segments {
                let (al, a) = self.record(D3D12_COMMAND_LIST_TYPE_DIRECT, &mem, &shape.a_steps(s), shape.a_groups);
                let (bl, b) = self.record(b_kind, &mem, &shape.b_steps(s), shape.b_groups);
                kept.push(al);
                kept.push(bl);
                a_lists.push(a);
                b_lists.push(b);
            }
            let simple = |f: &dyn Fn(&ID3D12GraphicsCommandList)| -> (ID3D12CommandAllocator, ID3D12CommandList) {
                let allocator: ID3D12CommandAllocator = self.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
                let list: ID3D12GraphicsCommandList = self.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
                f(&list);
                list.Close().unwrap();
                (allocator, list.cast().unwrap())
            };
            let (_c, clear) = simple(&|l| l.CopyBufferRegion(&mem, 0, &zero, 0, bytes));
            let (_r, read) = simple(&|l| l.CopyBufferRegion(&back, 0, &mem, 0, bytes));
            let mut times = Vec::with_capacity(runs);
            for _ in 0..runs {
                self.direct.ExecuteCommandLists(&[Some(clear.clone())]);
                self.wait_all();
                let base = self.value;
                let began = Instant::now();
                for s in 0..shape.segments {
                    let at = base + u64::from(s) + 1;
                    match mode {
                        Mode::OneQueue => {
                            self.direct.ExecuteCommandLists(&[Some(a_lists[s as usize].clone())]);
                            self.direct.ExecuteCommandLists(&[Some(b_lists[s as usize].clone())]);
                        }
                        Mode::TwoQueues | Mode::TwoDirect => {
                            let other = if mode == Mode::TwoQueues { &self.compute } else { &self.second };
                            if s >= shape.lag {
                                self.direct.Wait(&self.fb, at - u64::from(shape.lag)).unwrap();
                            }
                            self.direct.ExecuteCommandLists(&[Some(a_lists[s as usize].clone())]);
                            self.direct.Signal(&self.fa, at).unwrap();
                            other.Wait(&self.fa, at).unwrap();
                            other.ExecuteCommandLists(&[Some(b_lists[s as usize].clone())]);
                            other.Signal(&self.fb, at).unwrap();
                        }
                    }
                }
                self.wait_all();
                times.push(began.elapsed().as_secs_f64() * 1e3);
                self.value = self.value.max(base + u64::from(shape.segments) + 1);
            }
            self.direct.ExecuteCommandLists(&[Some(read.clone())]);
            self.wait_all();
            let mut out = std::ptr::null_mut();
            back.Map(0, None, Some(&mut out)).unwrap();
            let words = std::slice::from_raw_parts(out.cast::<u32>(), shape.words() as usize).to_vec();
            back.Unmap(0, None);
            times.sort_by(f64::total_cmp);
            (words, times[times.len() / 2])
        }
    }
}

#[test]
fn two_queues_with_the_titles_waits_match_one_queue_and_the_cpu() {
    let Some(mut bench) = Bench::new() else {
        eprintln!("no card or no dxc.exe; skipped");
        return;
    };
    for shape in [
        Shape { segments: 6, a_dispatches: 5, a_groups: 4, a_work: 40, b_dispatches: 7, b_groups: 1, b_work: 30, lag: 2 },
        Shape { segments: 9, a_dispatches: 3, a_groups: 2, a_work: 17, b_dispatches: 4, b_groups: 2, b_work: 11, lag: 1 },
    ] {
        let reference = shape.reference();
        assert!(reference.iter().any(|&w| w != 0));
        let (one, _) = bench.run(&shape, Mode::OneQueue, 1);
        let (two, _) = bench.run(&shape, Mode::TwoQueues, 3);
        assert_eq!(one, reference, "one queue against the CPU: {shape:?}");
        assert_eq!(two, reference, "two queues against the CPU: {shape:?}");
    }
}

#[test]
#[ignore = "benchmark; run by name with --ignored --nocapture"]
fn overlap_of_two_queues_on_drain_heavy_work() {
    let Some(mut bench) = Bench::new() else {
        eprintln!("no card or no dxc.exe; skipped");
        return;
    };
    eprintln!("drain-heavy work on one direct queue and on a direct and a compute queue, joined by fences on the card, {}", bench.card);
    let cases = [
        ("title-like: 1000 drawing-side and 1500 compute-side dispatches, 16 joins", Shape { segments: 16, a_dispatches: 62, a_groups: 9, a_work: 64, b_dispatches: 94, b_groups: 1, b_work: 64, lag: 2 }),
        ("same, compute side 4 groups", Shape { segments: 16, a_dispatches: 62, a_groups: 9, a_work: 64, b_dispatches: 94, b_groups: 4, b_work: 64, lag: 2 }),
        ("same, joins behind the segment before (lag 1)", Shape { segments: 16, a_dispatches: 62, a_groups: 9, a_work: 64, b_dispatches: 94, b_groups: 1, b_work: 64, lag: 1 }),
        ("64 joins", Shape { segments: 64, a_dispatches: 16, a_groups: 9, a_work: 64, b_dispatches: 23, b_groups: 1, b_work: 64, lag: 2 }),
        ("heavier dispatches (work 1024)", Shape { segments: 16, a_dispatches: 62, a_groups: 9, a_work: 1024, b_dispatches: 94, b_groups: 1, b_work: 1024, lag: 2 }),
        ("wide drawing side (120 groups)", Shape { segments: 16, a_dispatches: 62, a_groups: 120, a_work: 256, b_dispatches: 94, b_groups: 2, b_work: 256, lag: 2 }),
        ("compute side only 300 dispatches", Shape { segments: 16, a_dispatches: 62, a_groups: 9, a_work: 64, b_dispatches: 19, b_groups: 1, b_work: 64, lag: 2 }),
    ];
    for (name, shape) in cases {
        bench.run(&shape, Mode::OneQueue, 2);
        let (one, t1) = bench.run(&shape, Mode::OneQueue, 9);
        let (two, t2) = bench.run(&shape, Mode::TwoQueues, 9);
        let (dd, t3) = bench.run(&shape, Mode::TwoDirect, 9);
        assert_eq!(one, two, "{name}");
        assert_eq!(one, dd, "{name}");
        let alone_a = Shape { b_dispatches: 0, ..shape };
        let alone_b = Shape { a_dispatches: 0, ..shape };
        let (_, ta) = bench.run(&alone_a, Mode::OneQueue, 9);
        let (_, tb) = bench.run(&alone_b, Mode::OneQueue, 9);
        eprintln!(
            "  {name:<72} one queue {t1:7.3} ms, two queues {t2:7.3} ms ({:+.1}%), two direct queues {t3:7.3} ms ({:+.1}%), drawing side alone {ta:7.3}, compute side alone {tb:7.3}",
            (t2 - t1) / t1 * 100.0,
            (t3 - t1) / t1 * 100.0
        );
    }
}

#[derive(Clone, Debug)]
pub(super) struct Sub {
    pub(super) engine: usize,
    pub(super) reads: Vec<usize>,
    pub(super) dispatches: u32,
    pub(super) work: u32,
}

pub(super) struct Script {
    pub(super) subs: Vec<Sub>,
    pub(super) groups: u32,
}

impl Script {
    fn width(&self) -> u32 {
        self.groups * 64
    }

    fn words(&self) -> u32 {
        2 * self.subs.len() as u32 * self.width()
    }

    fn out(&self, i: usize) -> u32 {
        (self.subs.len() + i) as u32 * self.width()
    }

    fn steps(&self, i: usize) -> Vec<[u32; 6]> {
        let w = self.width();
        let sub = &self.subs[i];
        (0..sub.dispatches)
            .map(|d| {
                let read = sub.reads.get(d as usize).map_or(NONE, |&j| self.out(j));
                let write = if d + 1 == sub.dispatches { self.out(i) } else { NONE };
                [i as u32 * w, read, write, i as u32 * 1000 + d, sub.work, w - 1]
            })
            .collect()
    }

    pub(super) fn reference(&self) -> Vec<u32> {
        let mut mem = vec![0u32; self.words() as usize];
        for i in 0..self.subs.len() {
            for [own, read, write, step, work, mask] in self.steps(i) {
                for t in 0..self.width() {
                    let mut v = mem[(own + t) as usize];
                    if read != NONE {
                        v ^= mem[(read + (t & mask)) as usize].wrapping_mul(2654435761);
                    }
                    for _ in 0..work {
                        v = v.wrapping_mul(1664525).wrapping_add(1013904223).wrapping_add(step);
                    }
                    mem[(own + t) as usize] = v;
                    if write != NONE {
                        mem[(write + t) as usize] = v;
                    }
                }
            }
        }
        mem
    }

    fn random(seed: u64, count: usize) -> Script {
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut next = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let subs = (0..count)
            .map(|i| {
                let reads = (0..next(3)).filter(|_| i > 0).map(|_| next(i as u64) as usize).collect();
                Sub { engine: next(2) as usize, reads, dispatches: 3 + next(4) as u32, work: 8 + next(40) as u32 }
            })
            .collect();
        Script { subs, groups: 1 + next(3) as u32 }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Routing {
    OneQueue,
    Routed,
    MissingFence,
}

impl Bench {
    pub(super) fn routed(&mut self, script: &Script, routing: Routing, gate: Option<usize>, runs: usize) -> (Vec<u32>, f64, [u64; super::route::WHYS]) {
        use super::route::{Ask, COMPUTE, DIRECT, Router};
        let bytes = u64::from(script.words()) * 4;
        unsafe {
            let mem = buffer(&self.device, bytes, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON);
            let zero = buffer(&self.device, bytes, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ);
            let back = buffer(&self.device, bytes, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
            let mut data = std::ptr::null_mut();
            zero.Map(0, None, Some(&mut data)).unwrap();
            std::ptr::write_bytes(data.cast::<u8>(), 0, bytes as usize);
            zero.Unmap(0, None);
            let engine_of = |i: usize| if routing == Routing::OneQueue { DIRECT } else { script.subs[i].engine };
            let mut kept = Vec::new();
            let mut lists = Vec::new();
            for i in 0..script.subs.len() {
                let kind = if engine_of(i) == COMPUTE { D3D12_COMMAND_LIST_TYPE_COMPUTE } else { D3D12_COMMAND_LIST_TYPE_DIRECT };
                let (allocator, list) = self.record(kind, &mem, &script.steps(i), script.groups);
                kept.push(allocator);
                lists.push(list);
            }
            let copy = |f: &dyn Fn(&ID3D12GraphicsCommandList)| -> (ID3D12CommandAllocator, ID3D12CommandList) {
                let allocator: ID3D12CommandAllocator = self.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
                let list: ID3D12GraphicsCommandList = self.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
                f(&list);
                list.Close().unwrap();
                (allocator, list.cast().unwrap())
            };
            let (_c, clear) = copy(&|l| l.CopyBufferRegion(&mem, 0, &zero, 0, bytes));
            let (_r, read) = copy(&|l| l.CopyBufferRegion(&back, 0, &mem, 0, bytes));
            let fences: [ID3D12Fence; 2] = [self.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap(), self.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap()];
            let gate_fence: ID3D12Fence = self.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let mut values = [0u64; 2];
            let mut times = Vec::with_capacity(runs);
            let mut waits = [0u64; super::route::WHYS];
            for run in 0..runs {
                self.direct.ExecuteCommandLists(&[Some(clear.clone())]);
                self.wait_all();
                let mut router = Router::default();
                let queues = [&self.direct, &self.compute];
                let began = Instant::now();
                for i in 0..script.subs.len() {
                    let engine = engine_of(i);
                    let after: Vec<u64> = script.subs[i].reads.iter().map(|&j| j as u64 + 1).collect();
                    let ask = Ask { number: i as u64 + 1, engine, card: &[], steps: false, tiles: false, textures: &[], after: &after };
                    if let Some((value, _)) = router.place(&ask, 0, 0)
                        && routing == Routing::Routed
                    {
                        queues[engine].Wait(&fences[1 - engine], value).unwrap();
                    }
                    if gate == Some(i) {
                        queues[engine].Wait(&gate_fence, run as u64 + 1).unwrap();
                    }
                    queues[engine].ExecuteCommandLists(&[Some(lists[i].clone())]);
                    values[engine] += 1;
                    queues[engine].Signal(&fences[engine], values[engine]).unwrap();
                    let mut sent = [0; 2];
                    sent[engine] = values[engine];
                    router.record(&ask, sent, 0);
                }
                if gate.is_some() {
                    if routing == Routing::MissingFence {
                        let other = 1 - engine_of(gate.unwrap());
                        while fences[other].GetCompletedValue() < values[other] && self.device.GetDeviceRemovedReason().is_ok() {
                            std::thread::yield_now();
                        }
                    }
                    gate_fence.Signal(run as u64 + 1).unwrap();
                }
                for e in [DIRECT, COMPUTE] {
                    while fences[e].GetCompletedValue() < values[e] && self.device.GetDeviceRemovedReason().is_ok() {
                        std::thread::yield_now();
                    }
                }
                times.push(began.elapsed().as_secs_f64() * 1e3);
                waits = router.waits;
                assert!(self.device.GetDeviceRemovedReason().is_ok(), "the card was lost");
            }
            self.direct.ExecuteCommandLists(&[Some(read.clone())]);
            self.wait_all();
            let mut out = std::ptr::null_mut();
            back.Map(0, None, Some(&mut out)).unwrap();
            let words = std::slice::from_raw_parts(out.cast::<u32>(), script.words() as usize).to_vec();
            back.Unmap(0, None);
            times.sort_by(f64::total_cmp);
            (words, times[times.len() / 2], waits)
        }
    }
}

fn producer_consumer(producer: usize) -> Script {
    let consumer = 1 - producer;
    Script {
        subs: vec![
            Sub { engine: producer, reads: vec![], dispatches: 6, work: 400 },
            Sub { engine: consumer, reads: vec![0], dispatches: 2, work: 5 },
        ],
        groups: 4,
    }
}

#[test]
fn routed_queues_match_the_cpu_over_many_random_scripts() {
    let Some(mut bench) = Bench::new() else {
        eprintln!("no card or no dxc.exe; skipped");
        return;
    };
    let mut joins = 0;
    for seed in 1..=64u64 {
        let script = Script::random(seed, 6 + (seed % 19) as usize);
        let reference = script.reference();
        let (got, _, waits) = bench.routed(&script, Routing::Routed, None, 2);
        joins += waits[super::route::Why::Title as usize];
        assert_eq!(got, reference, "seed {seed}: {:?}", script.subs);
    }
    assert!(joins > 0, "the scripts never needed a join");
}

#[test]
fn a_compute_producer_and_a_direct_consumer_meet_through_the_router() {
    use super::route::{COMPUTE, DIRECT};
    let Some(mut bench) = Bench::new() else {
        eprintln!("no card or no dxc.exe; skipped");
        return;
    };
    for producer in [COMPUTE, DIRECT] {
        let script = producer_consumer(producer);
        let reference = script.reference();
        let (got, _, waits) = bench.routed(&script, Routing::Routed, Some(0), 3);
        assert_eq!(waits[super::route::Why::Title as usize], 1, "producer on {producer}");
        assert_eq!(got, reference, "producer on {producer}: the consumer read what the producer wrote");
    }
}

#[test]
fn without_the_fence_the_consumer_reads_too_early() {
    use super::route::{COMPUTE, DIRECT};
    let Some(mut bench) = Bench::new() else {
        eprintln!("no card or no dxc.exe; skipped");
        return;
    };
    for producer in [COMPUTE, DIRECT] {
        let script = producer_consumer(producer);
        let reference = script.reference();
        let (got, _, _) = bench.routed(&script, Routing::MissingFence, Some(0), 1);
        let at = script.out(1) as usize..(script.out(1) + script.width()) as usize;
        assert_ne!(got[at.clone()], reference[at], "producer on {producer}: with no fence the consumer must have read the old bytes");
    }
}

fn frame_like() -> Script {
    use super::route::{COMPUTE, DIRECT};
    let mut subs = Vec::new();
    for i in 0..17usize {
        let compute = matches!(i % 7, 2 | 4 | 6) && i > 1;
        let reads = if compute { vec![i - 2] } else if i >= 4 && i % 7 == 0 { vec![i - 1] } else { vec![] };
        subs.push(Sub { engine: if compute { COMPUTE } else { DIRECT }, reads, dispatches: if compute { 40 } else { 60 }, work: 96 });
    }
    Script { subs, groups: 6 }
}

#[test]
#[ignore = "benchmark; run by name with --ignored --nocapture"]
fn frame_like_script_on_one_queue_and_routed() {
    let Some(mut bench) = Bench::new() else {
        eprintln!("no card or no dxc.exe; skipped");
        return;
    };
    let script = frame_like();
    let reference = script.reference();
    bench.routed(&script, Routing::OneQueue, None, 3);
    let (one, t1, _) = bench.routed(&script, Routing::OneQueue, None, 15);
    let (two, t2, waits) = bench.routed(&script, Routing::Routed, None, 15);
    assert_eq!(one, reference);
    assert_eq!(two, reference);
    let computes = script.subs.iter().filter(|s| s.engine == super::route::COMPUTE).count();
    eprintln!(
        "frame-like script on {}: {} submissions ({computes} from compute queues), {} title waits across queues; one direct queue {t1:.3} ms, routed {t2:.3} ms ({:+.1}%)",
        bench.card,
        script.subs.len(),
        waits[super::route::Why::Title as usize],
        (t2 - t1) / t1 * 100.0
    );
}
