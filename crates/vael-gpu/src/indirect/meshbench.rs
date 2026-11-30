const SOURCE: &str = include_str!("meshbench.hlsl");

use std::path::PathBuf;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::{D3D_FEATURE_LEVEL_12_0, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::core::Interface;

const DRAWS: u32 = 7800;
const GROUPS: u32 = 5;
const STEP: u32 = 32;
const SIZE: u32 = 1024;
const RUNS: usize = 7;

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
    compile_from("meshbench", SOURCE, entry, target)
}

fn compile_from(name: &str, text: &str, entry: &str, target: &str) -> Option<Vec<u8>> {
    let dir = std::env::current_exe().ok()?.parent()?.join("meshbench");
    std::fs::create_dir_all(&dir).ok()?;
    let source = dir.join(format!("{name}.hlsl"));
    std::fs::write(&source, text).ok()?;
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
enum How {
    Indirect,
    Rebind,
    RebindPipeline,
    Joined,
    Direct,
}

#[derive(Clone, Copy, Debug)]
struct Case {
    mesh: bool,
    own: bool,
    live: u32,
    how: How,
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
    D3D12_SHADER_BYTECODE {
        pShaderBytecode: b.as_ptr().cast(),
        BytecodeLength: b.len(),
    }
}

fn raster() -> D3D12_RASTERIZER_DESC {
    D3D12_RASTERIZER_DESC {
        FillMode: D3D12_FILL_MODE_SOLID,
        CullMode: D3D12_CULL_MODE_NONE,
        DepthClipEnable: true.into(),
        ..Default::default()
    }
}

fn blend() -> D3D12_BLEND_DESC {
    let mut b = D3D12_BLEND_DESC::default();
    b.RenderTarget[0].RenderTargetWriteMask = 0xf;
    b
}

unsafe fn mesh_pso(device: &ID3D12Device2, root: &ID3D12RootSignature, ms: &[u8], ps: &[u8]) -> ID3D12PipelineState {
    let mut targets = D3D12_RT_FORMAT_ARRAY::default();
    targets.RTFormats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
    targets.NumRenderTargets = 1;
    let mut stream = Stream {
        root: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, root.as_raw()),
        ms: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS, code(ms)),
        ps: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, code(ps)),
        blend: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, blend()),
        mask: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, u32::MAX),
        raster: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER, raster()),
        targets: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, targets),
        samples: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC, DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }),
    };
    let desc = D3D12_PIPELINE_STATE_STREAM_DESC {
        SizeInBytes: size_of::<Stream>(),
        pPipelineStateSubobjectStream: (&raw mut stream).cast(),
    };
    unsafe { device.CreatePipelineState(&desc) }.unwrap()
}

unsafe fn vertex_pso(device: &ID3D12Device2, root: &ID3D12RootSignature, vs: &[u8], ps: &[u8]) -> ID3D12PipelineState {
    let mut formats = [DXGI_FORMAT(0); 8];
    formats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
    let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
        pRootSignature: unsafe { std::mem::transmute_copy(root) },
        VS: code(vs),
        PS: code(ps),
        BlendState: blend(),
        SampleMask: u32::MAX,
        RasterizerState: raster(),
        PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
        NumRenderTargets: 1,
        RTVFormats: formats,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        ..Default::default()
    };
    unsafe { device.CreateGraphicsPipelineState(&desc) }.unwrap()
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
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() },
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

unsafe fn signature(device: &ID3D12Device2, kind: D3D12_INDIRECT_ARGUMENT_TYPE) -> ID3D12CommandSignature {
    let arg = D3D12_INDIRECT_ARGUMENT_DESC { Type: kind, ..Default::default() };
    let mut sig: Option<ID3D12CommandSignature> = None;
    unsafe {
        device
            .CreateCommandSignature(
                &D3D12_COMMAND_SIGNATURE_DESC { ByteStride: STEP, NumArgumentDescs: 1, pArgumentDescs: &arg, NodeMask: 0 },
                None::<&ID3D12RootSignature>,
                &mut sig,
            )
            .unwrap();
    }
    sig.unwrap()
}

fn cases() -> Vec<(&'static str, Case)> {
    let m = |own, live, how| Case { mesh: true, own, live, how };
    let v = |live, how| Case { mesh: false, own: false, live, how };
    vec![
        ("mesh 128/128, 128 live, one record each", m(false, 128, How::Indirect)),
        ("mesh 128/128, 64 live, one record each", m(false, 64, How::Indirect)),
        ("mesh own counts, 64 live, one record each", m(true, 64, How::Indirect)),
        ("mesh 128/128, 32 live, one record each", m(false, 32, How::Indirect)),
        ("mesh own counts, 32 live, one record each", m(true, 32, How::Indirect)),
        ("mesh 128/128, 64 live, root re-set each", m(false, 64, How::Rebind)),
        ("mesh 128/128, 64 live, re-set + pipeline/4", m(false, 64, How::RebindPipeline)),
        ("mesh 128/128, 64 live, one execution", m(false, 64, How::Joined)),
        ("mesh 128/128, 64 live, direct", m(false, 64, How::Direct)),
        ("vertex indexed, 64 live, one record each", v(64, How::Indirect)),
        ("vertex indexed, 64 live, root re-set each", v(64, How::Rebind)),
        ("vertex indexed, 64 live, direct", v(64, How::Direct)),
    ]
}

#[test]
#[ignore = "benchmark; run by name with --ignored"]
fn mesh_draw_cost() {
    let target_of = |e: &str| {
        if e.ends_with("counts") {
            "ms_6_5"
        } else if e == "vertex" {
            "vs_6_5"
        } else {
            "ps_6_5"
        }
    };
    let shaders = ["fixed_counts", "own_counts", "vertex", "pixel", "pixel2"].map(|e| compile(e, target_of(e)));
    if shaders.iter().any(Option::is_none) {
        eprintln!("no dxc.exe, or the bench shaders did not compile; skipped");
        return;
    }
    let [fixed, own, vs, ps, ps2] = shaders.map(Option::unwrap);
    let crumbs = std::env::var_os("VAEL_BENCH_DRED").is_some_and(|v| v == "1");
    if crumbs && !crate::host::dred_settings(true) {
        eprintln!("no device-removed data settings; skipped");
        return;
    }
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
        let mut options7 = D3D12_FEATURE_DATA_D3D12_OPTIONS7::default();
        let ok = device
            .CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS7, (&raw mut options7).cast(), size_of_val(&options7) as u32)
            .is_ok();
        if !ok || options7.MeshShaderTier == D3D12_MESH_SHADER_TIER_NOT_SUPPORTED {
            eprintln!("no mesh shaders on {card}; skipped");
            return;
        }
        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
            .unwrap();
        let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList6 =
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
        list.Close().unwrap();
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        let event = CreateEventW(None, false, false, None).unwrap();
        let frequency = queue.GetTimestampFrequency().unwrap() as f64;
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &fixed).unwrap();
        let mesh_psos = [
            [mesh_pso(&device, &root, &fixed, &ps), mesh_pso(&device, &root, &fixed, &ps2)],
            [mesh_pso(&device, &root, &own, &ps), mesh_pso(&device, &root, &own, &ps2)],
        ];
        let vertex_psos = [vertex_pso(&device, &root, &vs, &ps), vertex_pso(&device, &root, &vs, &ps2)];
        let target = {
            let desc = D3D12_RESOURCE_DESC {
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
            let mut out: Option<ID3D12Resource> = None;
            device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                    None,
                    &mut out,
                )
                .unwrap();
            out.unwrap()
        };
        let rtvs: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: 1,
                ..Default::default()
            })
            .unwrap();
        let rtv = rtvs.GetCPUDescriptorHandleForHeapStart();
        device.CreateRenderTargetView(&target, None, rtv);
        let views: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 1,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .unwrap();
        let srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() },
            },
        };
        device.CreateShaderResourceView(None, Some(&srv), views.GetCPUDescriptorHandleForHeapStart());
        let table = views.GetGPUDescriptorHandleForHeapStart();
        let more = upload(&device, &[0x3c23_d70a; 4]);
        let raw = upload(&device, &[0; 64]);
        let mut words = vec![0u32; (DRAWS * STEP / 4) as usize];
        for r in words.chunks_mut((STEP / 4) as usize) {
            r[..3].copy_from_slice(&[GROUPS, 1, 1]);
        }
        let mesh_records = upload(&device, &words);
        let mesh_sig = signature(&device, D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH_MESH);
        let draw_sig = signature(&device, D3D12_INDIRECT_ARGUMENT_TYPE_DRAW_INDEXED);
        let live = 64u32;
        let mut idx = Vec::new();
        for g in 0..GROUPS {
            for t in 0..live {
                idx.extend([0, 1, 2].map(|k| g * live + (t + k) % live));
            }
        }
        let count = idx.len() as u32;
        let indices = upload(&device, &idx);
        let mut words = vec![0u32; (DRAWS * STEP / 4) as usize];
        for r in words.chunks_mut((STEP / 4) as usize) {
            r[..5].copy_from_slice(&[count, 1, 0, 0, 0]);
        }
        let draw_records = upload(&device, &words);
        let stamps: ID3D12QueryHeap = {
            let mut heap: Option<ID3D12QueryHeap> = None;
            device
                .CreateQueryHeap(
                    &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 2, NodeMask: 0 },
                    &mut heap,
                )
                .unwrap();
            heap.unwrap()
        };
        let back = buffer(&device, 16, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
        let mut submitted = 0u64;
        let mut frame = |c: Case| -> (f64, f64) {
            let recording = std::time::Instant::now();
            allocator.Reset().unwrap();
            list.Reset(&allocator, None).unwrap();
            list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
            list.OMSetRenderTargets(1, Some(&rtv), false, None);
            list.RSSetViewports(&[D3D12_VIEWPORT {
                Width: SIZE as f32,
                Height: SIZE as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]);
            list.RSSetScissorRects(&[RECT { left: 0, top: 0, right: SIZE as i32, bottom: SIZE as i32 }]);
            list.SetDescriptorHeaps(&[Some(views.clone())]);
            list.SetGraphicsRootSignature(&root);
            let constants = [c.live, c.live, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            let roots = || {
                list.SetGraphicsRoot32BitConstants(0, 16, constants.as_ptr().cast(), 0);
                list.SetGraphicsRootConstantBufferView(1, more.GetGPUVirtualAddress());
                list.SetGraphicsRootShaderResourceView(2, raw.GetGPUVirtualAddress());
                list.SetGraphicsRootDescriptorTable(3, table);
            };
            roots();
            let psos = if c.mesh { &mesh_psos[usize::from(c.own)] } else { &vertex_psos };
            list.SetPipelineState(&psos[0]);
            if !c.mesh {
                list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                list.IASetIndexBuffer(Some(&D3D12_INDEX_BUFFER_VIEW {
                    BufferLocation: indices.GetGPUVirtualAddress(),
                    SizeInBytes: count * 4,
                    Format: DXGI_FORMAT_R32_UINT,
                }));
            }
            let (sig, records) = if c.mesh { (&mesh_sig, &mesh_records) } else { (&draw_sig, &draw_records) };
            if c.how == How::Joined {
                list.ExecuteIndirect(sig, DRAWS, records, 0, None, 0);
            } else {
                for k in 0..DRAWS {
                    if matches!(c.how, How::Rebind | How::RebindPipeline) {
                        roots();
                    }
                    if c.how == How::RebindPipeline && k % 4 == 0 {
                        list.SetPipelineState(&psos[(k / 4 % 2) as usize]);
                    }
                    match (c.how, c.mesh) {
                        (How::Direct, true) => list.DispatchMesh(GROUPS, 1, 1),
                        (How::Direct, false) => list.DrawIndexedInstanced(count, 1, 0, 0, 0),
                        _ => list.ExecuteIndirect(sig, 1, records, u64::from(k * STEP), None, 0),
                    }
                }
            }
            list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
            list.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &back, 0);
            list.Close().unwrap();
            let cpu = recording.elapsed().as_secs_f64() * 1e3;
            queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
            submitted += 1;
            queue.Signal(&fence, submitted).unwrap();
            fence.SetEventOnCompletion(submitted, event).unwrap();
            WaitForSingleObject(event, INFINITE);
            assert!(device.GetDeviceRemovedReason().is_ok(), "the card was lost");
            let mut data = std::ptr::null_mut();
            back.Map(0, None, Some(&mut data)).unwrap();
            let t = std::slice::from_raw_parts(data.cast::<u64>(), 2);
            let gpu = t[1].saturating_sub(t[0]) as f64 / frequency * 1e3;
            back.Unmap(0, None);
            (gpu, cpu)
        };
        let cases = cases();
        for (_, c) in &cases {
            frame(*c);
        }
        let mut times = vec![Vec::new(); cases.len()];
        let mut records = vec![Vec::new(); cases.len()];
        for _ in 0..RUNS {
            for (i, (_, c)) in cases.iter().enumerate() {
                let (gpu, cpu) = frame(*c);
                times[i].push(gpu);
                records[i].push(cpu);
            }
        }
        eprintln!("mesh draw cost on {card}: {DRAWS} draws of {GROUPS} groups of 128 threads, medians of {RUNS}, breadcrumbs {crumbs}");
        for (((name, _), t), r) in cases.iter().zip(times.iter_mut()).zip(records.iter_mut()) {
            t.sort_by(f64::total_cmp);
            r.sort_by(f64::total_cmp);
            let m = t[t.len() / 2];
            let c = r[r.len() / 2];
            eprintln!("  {name:<46} GPU {m:7.3} ms ({:6.3} us a draw), recording {c:7.3} ms", m * 1e3 / f64::from(DRAWS));
        }
    }
}

const CHANGES: u32 = 3500;
const STEPS: u32 = 1600;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mark {
    Nothing,
    Stamp,
    StampWork,
    StampWorkOneResolve,
    Wait,
    WaitWritten,
}

impl Mark {
    fn stamps(self) -> bool {
        matches!(self, Mark::Stamp | Mark::StampWork | Mark::StampWorkOneResolve)
    }
    fn works(self) -> bool {
        matches!(self, Mark::StampWork | Mark::StampWorkOneResolve)
    }
}

const MARKS: [(&str, Mark); 6] = [
    ("nothing between draws", Mark::Nothing),
    ("a timestamp at every program change", Mark::Stamp),
    ("timestamp + statistics, a resolve each (rank)", Mark::StampWork),
    ("timestamp + statistics, one resolve", Mark::StampWorkOneResolve),
    ("a wait for shader writes, none stored", Mark::Wait),
    ("a wait for shader writes after a store", Mark::WaitWritten),
];

fn query_heap(device: &ID3D12Device2, kind: D3D12_QUERY_HEAP_TYPE, count: u32) -> ID3D12QueryHeap {
    let mut heap: Option<ID3D12QueryHeap> = None;
    unsafe { device.CreateQueryHeap(&D3D12_QUERY_HEAP_DESC { Type: kind, Count: count, NodeMask: 0 }, &mut heap) }.unwrap();
    heap.unwrap()
}

unsafe fn uav_buffer(device: &ID3D12Device2, size: u64) -> ID3D12Resource {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut out: Option<ID3D12Resource> = None;
    unsafe {
        device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                None,
                &mut out,
            )
            .unwrap();
    }
    out.unwrap()
}

unsafe fn render_target(device: &ID3D12Device2) -> ID3D12Resource {
    let desc = D3D12_RESOURCE_DESC {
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
    let mut out: Option<ID3D12Resource> = None;
    unsafe {
        device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                None,
                &mut out,
            )
            .unwrap();
    }
    out.unwrap()
}

#[test]
#[ignore = "benchmark; run by name with --ignored"]
fn card_stamp_cost() {
    let target_of = |e: &str| match e {
        "fixed_counts" => "ms_6_5",
        "step" => "cs_6_5",
        _ => "ps_6_5",
    };
    let shaders = ["fixed_counts", "pixel", "pixel2", "step"].map(|e| compile(e, target_of(e)));
    if shaders.iter().any(Option::is_none) {
        eprintln!("no dxc.exe, or the bench shaders did not compile; skipped");
        return;
    }
    let [fixed, ps, ps2, step] = shaders.map(Option::unwrap);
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
        let mut o9 = D3D12_FEATURE_DATA_D3D12_OPTIONS9::default();
        let stats_ok = device
            .CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS9, (&raw mut o9).cast(), size_of_val(&o9) as u32)
            .is_ok()
            && o9.MeshShaderPipelineStatsSupported.as_bool();
        if !stats_ok {
            eprintln!("no mesh pipeline statistics on {card}; skipped");
            return;
        }
        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
            .unwrap();
        let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList6 =
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
        list.Close().unwrap();
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        let event = CreateEventW(None, false, false, None).unwrap();
        let frequency = queue.GetTimestampFrequency().unwrap() as f64;
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &fixed).unwrap();
        let step_root: ID3D12RootSignature = device.CreateRootSignature(0, &step).unwrap();
        let psos = [mesh_pso(&device, &root, &fixed, &ps), mesh_pso(&device, &root, &fixed, &ps2)];
        let step_desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(&step_root),
            CS: code(&step),
            ..Default::default()
        };
        let step_pso: ID3D12PipelineState = device.CreateComputePipelineState(&step_desc).unwrap();
        let target = render_target(&device);
        let rtvs: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: 1,
                ..Default::default()
            })
            .unwrap();
        let rtv = rtvs.GetCPUDescriptorHandleForHeapStart();
        device.CreateRenderTargetView(&target, None, rtv);
        let views: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 1,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .unwrap();
        let srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() },
            },
        };
        device.CreateShaderResourceView(None, Some(&srv), views.GetCPUDescriptorHandleForHeapStart());
        let table = views.GetGPUDescriptorHandleForHeapStart();
        let more = upload(&device, &[0x3c23_d70a; 4]);
        let raw = upload(&device, &[0; 64]);
        let sink = uav_buffer(&device, 1 << 16);
        let most = CHANGES.max(STEPS) + 1;
        let stamps = query_heap(&device, D3D12_QUERY_HEAP_TYPE_TIMESTAMP, most + 2);
        let stats = query_heap(&device, D3D12_QUERY_HEAP_TYPE_PIPELINE_STATISTICS1, most);
        let stat_bytes = size_of::<D3D12_QUERY_DATA_PIPELINE_STATISTICS1>() as u64;
        let back = buffer(&device, 8 * u64::from(most + 2), D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
        let stat_back = buffer(&device, stat_bytes * u64::from(most), D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
        let uav = D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE_UAV, ..Default::default() };
        let mut submitted = 0u64;
        let mut frame = |m: Mark, compute: bool| -> (f64, f64, f64) {
            let n = if compute { STEPS } else { CHANGES };
            let outer = most;
            allocator.Reset().unwrap();
            list.Reset(&allocator, None).unwrap();
            list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, outer);
            list.SetDescriptorHeaps(&[Some(views.clone())]);
            if compute {
                list.SetComputeRootSignature(&step_root);
                list.SetComputeRootUnorderedAccessView(0, sink.GetGPUVirtualAddress());
                list.SetPipelineState(&step_pso);
            } else {
                list.OMSetRenderTargets(1, Some(&rtv), false, None);
                list.RSSetViewports(&[D3D12_VIEWPORT {
                    Width: SIZE as f32,
                    Height: SIZE as f32,
                    MaxDepth: 1.0,
                    ..Default::default()
                }]);
                list.RSSetScissorRects(&[RECT { left: 0, top: 0, right: SIZE as i32, bottom: SIZE as i32 }]);
                list.SetGraphicsRootSignature(&root);
                let constants = [64u32, 64, 7, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
                list.SetGraphicsRoot32BitConstants(0, 16, constants.as_ptr().cast(), 0);
                list.SetGraphicsRootConstantBufferView(1, more.GetGPUVirtualAddress());
                list.SetGraphicsRootShaderResourceView(2, raw.GetGPUVirtualAddress());
                list.SetGraphicsRootDescriptorTable(3, table);
            }
            for k in 0..n {
                if m.stamps() {
                    if m.works() && k > 0 {
                        list.EndQuery(&stats, D3D12_QUERY_TYPE_PIPELINE_STATISTICS1, k - 1);
                    }
                    list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, k);
                    if m.works() {
                        list.BeginQuery(&stats, D3D12_QUERY_TYPE_PIPELINE_STATISTICS1, k);
                    }
                }
                if matches!(m, Mark::Wait | Mark::WaitWritten) && k > 0 {
                    list.ResourceBarrier(std::slice::from_ref(&uav));
                }
                if compute {
                    let stores = m != Mark::Wait || k % 2 == 0;
                    let at = if stores { k } else { u32::MAX };
                    list.SetComputeRoot32BitConstants(1, 1, (&raw const at).cast(), 0);
                    list.Dispatch(u32::from(stores), 1, 1);
                } else {
                    list.SetPipelineState(&psos[(k % 2) as usize]);
                    list.DispatchMesh(GROUPS, 1, 1);
                }
            }
            if m.stamps() {
                if m.works() {
                    list.EndQuery(&stats, D3D12_QUERY_TYPE_PIPELINE_STATISTICS1, n - 1);
                }
                list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, n);
                list.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, n + 1, &back, 0);
            }
            match m {
                Mark::StampWork => {
                    for k in 0..n {
                        list.ResolveQueryData(&stats, D3D12_QUERY_TYPE_PIPELINE_STATISTICS1, k, 1, &stat_back, u64::from(k) * stat_bytes);
                    }
                }
                Mark::StampWorkOneResolve => {
                    list.ResolveQueryData(&stats, D3D12_QUERY_TYPE_PIPELINE_STATISTICS1, 0, n, &stat_back, 0);
                }
                _ => {}
            }
            list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, outer + 1);
            list.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, outer, 2, &back, 8 * u64::from(outer));
            list.Close().unwrap();
            let sent = std::time::Instant::now();
            queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
            submitted += 1;
            queue.Signal(&fence, submitted).unwrap();
            fence.SetEventOnCompletion(submitted, event).unwrap();
            WaitForSingleObject(event, INFINITE);
            let wall = sent.elapsed().as_secs_f64() * 1e3;
            assert!(device.GetDeviceRemovedReason().is_ok(), "the card was lost");
            let mut data = std::ptr::null_mut();
            back.Map(0, None, Some(&mut data)).unwrap();
            let t = std::slice::from_raw_parts(data.cast::<u64>(), (most + 2) as usize);
            let ms = |a: u64, b: u64| b.saturating_sub(a) as f64 / frequency * 1e3;
            let gpu = ms(t[outer as usize], t[outer as usize + 1]);
            let stamped = if m.stamps() { ms(t[0], t[n as usize]) } else { 0.0 };
            back.Unmap(0, None);
            (gpu, stamped, wall)
        };
        for compute in [false, true] {
            for (_, m) in MARKS {
                frame(m, compute);
            }
            let mut times = vec![Vec::new(); MARKS.len()];
            for _ in 0..RUNS {
                for (i, (_, m)) in MARKS.iter().enumerate() {
                    times[i].push(frame(*m, compute));
                }
            }
            let (n, what) = if compute {
                (STEPS, "dispatches of one group of 64 threads storing (none on odd ones under 'none stored')")
            } else {
                (CHANGES, "mesh draws of 5 groups, the program changing every draw")
            };
            eprintln!("card stamp cost on {card}: {n} {what}, medians of {RUNS}");
            for ((name, _), t) in MARKS.iter().zip(times.iter_mut()) {
                t.sort_by(|a, b| a.0.total_cmp(&b.0));
                let (g, s, w) = t[t.len() / 2];
                eprintln!(
                    "  {name:<48} GPU {g:7.3} ms ({:6.3} us each), stamped inside {s:7.3} ms, submit to done {w:7.3} ms",
                    g * 1e3 / f64::from(n)
                );
            }
        }
    }
}

const REMAP_SOURCE: &str = include_str!("remapbench.hlsl");
const HEAP_SLOTS: u32 = 1_000_000;
const MAP_SLOT: u32 = 999_996;
const MAP_ENTRIES: u32 = 1 << 21;
const PICKED: u32 = 16;
const SCREEN: [u32; 2] = [1920, 1080];
const PASSES: u32 = 8;

unsafe fn texture(device: &ID3D12Device2, size: u32, format: DXGI_FORMAT, flags: D3D12_RESOURCE_FLAGS, state: D3D12_RESOURCE_STATES) -> ID3D12Resource {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(size),
        Height: size,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Flags: flags,
        ..Default::default()
    };
    let mut out: Option<ID3D12Resource> = None;
    unsafe {
        device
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

#[test]
#[ignore = "benchmark; run by name with --ignored"]
fn remap_pick_cost() {
    let entries = ["screen", "picks4", "picks4_mapped", "picks15", "picks15_mapped"];
    let shaders = entries.map(|e| compile_from("remapbench", REMAP_SOURCE, e, if e == "screen" { "vs_6_6" } else { "ps_6_6" }));
    if shaders.iter().any(Option::is_none) {
        eprintln!("no dxc.exe, or the bench shaders did not compile; skipped");
        return;
    }
    let [vs, p4, p4m, p15, p15m] = shaders.map(Option::unwrap);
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
        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
            .unwrap();
        let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList6 =
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
        list.Close().unwrap();
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        let event = CreateEventW(None, false, false, None).unwrap();
        let frequency = queue.GetTimestampFrequency().unwrap() as f64;
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &vs).unwrap();
        let pso = |ps: &[u8]| {
            let mut formats = [DXGI_FORMAT(0); 8];
            formats[0] = DXGI_FORMAT_R8G8B8A8_UNORM;
            let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                VS: code(&vs),
                PS: code(ps),
                BlendState: blend(),
                SampleMask: u32::MAX,
                RasterizerState: raster(),
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 1,
                RTVFormats: formats,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            };
            device.CreateGraphicsPipelineState::<ID3D12PipelineState>(&desc).unwrap()
        };
        let psos = [pso(&p4), pso(&p4m), pso(&p15), pso(&p15m)];
        let target = {
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: u64::from(SCREEN[0]),
                Height: SCREEN[1],
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                ..Default::default()
            };
            let mut out: Option<ID3D12Resource> = None;
            device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                    None,
                    &mut out,
                )
                .unwrap();
            out.unwrap()
        };
        let rtvs: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: 1,
                ..Default::default()
            })
            .unwrap();
        let rtv = rtvs.GetCPUDescriptorHandleForHeapStart();
        device.CreateRenderTargetView(&target, None, rtv);
        let views: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: HEAP_SLOTS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .unwrap();
        let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
        let start = views.GetCPUDescriptorHandleForHeapStart();
        let at = |i: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start.ptr + i as usize * step };
        let images: Vec<ID3D12Resource> = (0..PICKED)
            .map(|_| texture(&device, 512, DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE))
            .collect();
        let srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() },
            },
        };
        let slots: Vec<u32> = (0..PICKED).map(|k| 1000 + k * 30_011).collect();
        for (k, image) in images.iter().enumerate() {
            device.CreateShaderResourceView(image, Some(&srv), at(slots[k]));
        }
        let map_words: Vec<u32> = (0..MAP_ENTRIES).collect();
        let upload_map = upload(&device, &map_words);
        let card_map = buffer(&device, u64::from(MAP_ENTRIES) * 4, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_COMMON);
        let raw_view = |b: &ID3D12Resource| {
            let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_SRV { FirstElement: 0, NumElements: MAP_ENTRIES, StructureByteStride: 0, Flags: D3D12_BUFFER_SRV_FLAG_RAW },
                },
            };
            device.CreateShaderResourceView(b, Some(&desc), at(MAP_SLOT));
        };
        allocator.Reset().unwrap();
        list.Reset(&allocator, None).unwrap();
        list.CopyBufferRegion(&card_map, 0, &upload_map, 0, u64::from(MAP_ENTRIES) * 4);
        list.ResourceBarrier(&[crate::host::transition(&card_map, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE)]);
        list.Close().unwrap();
        queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
        let mut submitted = 1u64;
        queue.Signal(&fence, submitted).unwrap();
        fence.SetEventOnCompletion(submitted, event).unwrap();
        WaitForSingleObject(event, INFINITE);
        let stamps = query_heap(&device, D3D12_QUERY_HEAP_TYPE_TIMESTAMP, 2);
        let back = buffer(&device, 16, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
        let mut constants = [0u32; 16];
        constants.copy_from_slice(&slots);
        let mut frame = |pso: &ID3D12PipelineState| -> f64 {
            allocator.Reset().unwrap();
            list.Reset(&allocator, None).unwrap();
            list.SetDescriptorHeaps(&[Some(views.clone())]);
            list.SetGraphicsRootSignature(&root);
            list.SetGraphicsRoot32BitConstants(0, 16, constants.as_ptr().cast(), 0);
            list.OMSetRenderTargets(1, Some(&rtv), false, None);
            list.RSSetViewports(&[D3D12_VIEWPORT {
                Width: SCREEN[0] as f32,
                Height: SCREEN[1] as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]);
            list.RSSetScissorRects(&[RECT { left: 0, top: 0, right: SCREEN[0] as i32, bottom: SCREEN[1] as i32 }]);
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            list.SetPipelineState(pso);
            list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
            for _ in 0..PASSES {
                list.DrawInstanced(3, 1, 0, 0);
            }
            list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
            list.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &back, 0);
            list.Close().unwrap();
            queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
            submitted += 1;
            queue.Signal(&fence, submitted).unwrap();
            fence.SetEventOnCompletion(submitted, event).unwrap();
            WaitForSingleObject(event, INFINITE);
            assert!(device.GetDeviceRemovedReason().is_ok(), "the card was lost");
            let mut data = std::ptr::null_mut();
            back.Map(0, None, Some(&mut data)).unwrap();
            let t = std::slice::from_raw_parts(data.cast::<u64>(), 2);
            let ms = t[1].saturating_sub(t[0]) as f64 / frequency * 1e3 / f64::from(PASSES);
            back.Unmap(0, None);
            ms
        };
        let cases: [(&str, usize, Option<&ID3D12Resource>, u32); 6] = [
            ("4 picks, no map", 0, None, 4),
            ("4 picks, map in upload memory", 1, Some(&upload_map), 4),
            ("4 picks, map in the card's memory", 1, Some(&card_map), 4),
            ("15 picks, no map", 2, None, 15),
            ("15 picks, map in upload memory", 3, Some(&upload_map), 15),
            ("15 picks, map in the card's memory", 3, Some(&card_map), 15),
        ];
        let pixels = f64::from(SCREEN[0] * SCREEN[1]);
        eprintln!("heap pick cost on {card}: a {}x{} screen, picks of 16 textures of 512x512 through the heap, medians of {RUNS} frames of {PASSES} passes", SCREEN[0], SCREEN[1]);
        let mut base = [0.0f64; 2];
        for (name, p, map, n) in cases {
            if let Some(m) = map {
                raw_view(m);
            }
            frame(&psos[p]);
            let mut t: Vec<f64> = (0..RUNS).map(|_| frame(&psos[p])).collect();
            t.sort_by(f64::total_cmp);
            let m = t[t.len() / 2];
            let which = usize::from(n == 15);
            if map.is_none() {
                base[which] = m;
            }
            let extra = (m - base[which]) * 1e6 / (pixels * f64::from(n));
            eprintln!("  {name:<36} GPU {m:7.3} ms a pass, {extra:+.4} ns a pick a pixel over no map");
        }
    }
}

const CUT_TEXTURE: u32 = 1024;
const PICKED_SLOT: u32 = 600_000;
const HOST_SLOT: u32 = 700;

#[test]
#[ignore = "benchmark; run by name with --ignored, VAEL_BENCH_PS=name=file.dxil;... adds translated programs"]
fn cutout_pixel_cost() {
    let hand = ["cover", "cutout_mapped", "cutout_plain", "cutout_ideal"];
    let shaders = hand.map(|e| compile_from("remapbench", REMAP_SOURCE, e, if e == "cover" { "vs_6_6" } else { "ps_6_6" }));
    if shaders.iter().any(Option::is_none) {
        eprintln!("no dxc.exe, or the bench shaders did not compile; skipped");
        return;
    }
    let [vs, mapped_ps, plain_ps, ideal_ps] = shaders.map(Option::unwrap);
    let mut programs: Vec<(String, Vec<u8>)> = vec![
        ("by hand, through the map".to_owned(), mapped_ps),
        ("by hand, no map".to_owned(), plain_ps),
        ("by hand, no map, plain multiplies".to_owned(), ideal_ps),
    ];
    for part in std::env::var("VAEL_BENCH_PS").unwrap_or_default().split(';').filter(|p| !p.is_empty()) {
        let Some((name, path)) = part.split_once('=') else {
            continue;
        };
        match std::fs::read(path) {
            Ok(bytes) => programs.push((name.to_owned(), bytes)),
            Err(e) => eprintln!("{path}: {e}"),
        }
    }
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
        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
            .unwrap();
        let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList6 =
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
        list.Close().unwrap();
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        let event = CreateEventW(None, false, false, None).unwrap();
        let frequency = queue.GetTimestampFrequency().unwrap() as f64;
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &vs).unwrap();
        let depth_desc = D3D12_DEPTH_STENCIL_DESC {
            DepthEnable: true.into(),
            DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ALL,
            DepthFunc: D3D12_COMPARISON_FUNC_ALWAYS,
            ..Default::default()
        };
        let mut psos = Vec::new();
        for (name, ps) in &programs {
            let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                VS: code(&vs),
                PS: code(ps),
                BlendState: blend(),
                SampleMask: u32::MAX,
                RasterizerState: raster(),
                DepthStencilState: depth_desc,
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                NumRenderTargets: 0,
                DSVFormat: DXGI_FORMAT_D32_FLOAT,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            };
            match device.CreateGraphicsPipelineState::<ID3D12PipelineState>(&desc) {
                Ok(p) => psos.push((name.clone(), p)),
                Err(e) => eprintln!("{name}: no pipeline ({e})"),
            }
        }
        let depth = {
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: u64::from(SCREEN[0]),
                Height: SCREEN[1],
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_D32_FLOAT,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
                ..Default::default()
            };
            let mut out: Option<ID3D12Resource> = None;
            device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_DEPTH_WRITE,
                    None,
                    &mut out,
                )
                .unwrap();
            out.unwrap()
        };
        let dsvs: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_DSV,
                NumDescriptors: 1,
                ..Default::default()
            })
            .unwrap();
        let dsv = dsvs.GetCPUDescriptorHandleForHeapStart();
        device.CreateDepthStencilView(&depth, None, dsv);
        let views: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: HEAP_SLOTS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .unwrap();
        let samplers: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
                NumDescriptors: 2048,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .unwrap();
        let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
        let start = views.GetCPUDescriptorHandleForHeapStart();
        let at = |i: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start.ptr + i as usize * step };
        let sampler_step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER) as usize;
        let sampler_at = D3D12_CPU_DESCRIPTOR_HANDLE {
            ptr: samplers.GetCPUDescriptorHandleForHeapStart().ptr + 67 * sampler_step,
        };
        device.CreateSampler(
            &D3D12_SAMPLER_DESC {
                Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D12_TEXTURE_ADDRESS_MODE_WRAP,
                AddressV: D3D12_TEXTURE_ADDRESS_MODE_WRAP,
                AddressW: D3D12_TEXTURE_ADDRESS_MODE_WRAP,
                MaxLOD: f32::MAX,
                ..Default::default()
            },
            sampler_at,
        );
        let image = texture(&device, CUT_TEXTURE, DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_COPY_DEST);
        let texels: Vec<u32> = (0..CUT_TEXTURE * CUT_TEXTURE)
            .map(|i| {
                let (x, y) = (i % CUT_TEXTURE, i / CUT_TEXTURE);
                (((x ^ y) & 255) << 24) | 0x0080_8080
            })
            .collect();
        let staged = upload(&device, &texels);
        let srv = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() },
            },
        };
        device.CreateShaderResourceView(&image, Some(&srv), at(HOST_SLOT));
        device.CreateShaderResourceView(&image, Some(&srv), at(PICKED_SLOT));
        let mut map_words: Vec<u32> = (0..MAP_ENTRIES).collect();
        map_words[PICKED_SLOT as usize] = HOST_SLOT;
        let staged_map = upload(&device, &map_words);
        let card_map = buffer(&device, u64::from(MAP_ENTRIES) * 4, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_COMMON);
        let raw_view = |b: &ID3D12Resource, words: u32, slot: u32| {
            let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_SRV { FirstElement: 0, NumElements: words, StructureByteStride: 0, Flags: D3D12_BUFFER_SRV_FLAG_RAW },
                },
            };
            device.CreateShaderResourceView(b, Some(&desc), at(slot));
        };
        raw_view(&card_map, MAP_ENTRIES, MAP_SLOT);
        let scale = upload(&device, &[1.0f32.to_bits()]);
        let slots = upload(&device, &[PICKED_SLOT]);
        let limit = upload(&device, &[0, 0, 0, 0, 0.75f32.to_bits()]);
        raw_view(&scale, 64, 1);
        raw_view(&limit, 64, 32);
        raw_view(&slots, 64, 58);
        allocator.Reset().unwrap();
        list.Reset(&allocator, None).unwrap();
        list.CopyBufferRegion(&card_map, 0, &staged_map, 0, u64::from(MAP_ENTRIES) * 4);
        let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
            Offset: 0,
            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                Width: CUT_TEXTURE,
                Height: CUT_TEXTURE,
                Depth: 1,
                RowPitch: CUT_TEXTURE * 4,
            },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&staged),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
        };
        let to = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&image),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
        list.ResourceBarrier(&[
            crate::host::transition(&card_map, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE),
            crate::host::transition(&image, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE),
        ]);
        list.Close().unwrap();
        queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
        let mut submitted = 1u64;
        queue.Signal(&fence, submitted).unwrap();
        fence.SetEventOnCompletion(submitted, event).unwrap();
        WaitForSingleObject(event, INFINITE);
        let stamps = query_heap(&device, D3D12_QUERY_HEAP_TYPE_TIMESTAMP, 2);
        let occlusion = query_heap(&device, D3D12_QUERY_HEAP_TYPE_OCCLUSION, 1);
        let back = buffer(&device, 24, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
        let user = [0u32; 16];
        let mut frame = |pso: &ID3D12PipelineState| -> (f64, u64) {
            allocator.Reset().unwrap();
            list.Reset(&allocator, None).unwrap();
            list.SetDescriptorHeaps(&[Some(views.clone()), Some(samplers.clone())]);
            list.SetGraphicsRootSignature(&root);
            list.SetGraphicsRoot32BitConstants(0, 16, user.as_ptr().cast(), 0);
            list.OMSetRenderTargets(0, None, false, Some(&dsv));
            list.RSSetViewports(&[D3D12_VIEWPORT {
                Width: SCREEN[0] as f32,
                Height: SCREEN[1] as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]);
            list.RSSetScissorRects(&[RECT { left: 0, top: 0, right: SCREEN[0] as i32, bottom: SCREEN[1] as i32 }]);
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            list.SetPipelineState(pso);
            list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
            list.BeginQuery(&occlusion, D3D12_QUERY_TYPE_OCCLUSION, 0);
            for _ in 0..PASSES {
                list.DrawInstanced(3, 1, 0, 0);
            }
            list.EndQuery(&occlusion, D3D12_QUERY_TYPE_OCCLUSION, 0);
            list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
            list.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &back, 0);
            list.ResolveQueryData(&occlusion, D3D12_QUERY_TYPE_OCCLUSION, 0, 1, &back, 16);
            list.Close().unwrap();
            queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
            submitted += 1;
            queue.Signal(&fence, submitted).unwrap();
            fence.SetEventOnCompletion(submitted, event).unwrap();
            WaitForSingleObject(event, INFINITE);
            assert!(device.GetDeviceRemovedReason().is_ok(), "the card was lost");
            let mut data = std::ptr::null_mut();
            back.Map(0, None, Some(&mut data)).unwrap();
            let t = std::slice::from_raw_parts(data.cast::<u64>(), 3);
            let ms = t[1].saturating_sub(t[0]) as f64 / frequency * 1e3 / f64::from(PASSES);
            let kept = t[2] / u64::from(PASSES);
            back.Unmap(0, None);
            (ms, kept)
        };
        let pixels = f64::from(SCREEN[0] * SCREEN[1]);
        eprintln!(
            "alpha-tested shadow pixels on {card}: a {}x{} depth target, one {CUT_TEXTURE}x{CUT_TEXTURE} texture picked through the heap, medians of {RUNS} frames of {PASSES} passes",
            SCREEN[0], SCREEN[1]
        );
        for (name, pso) in &psos {
            frame(pso);
            let mut t: Vec<(f64, u64)> = (0..RUNS).map(|_| frame(pso)).collect();
            t.sort_by(|a, b| a.0.total_cmp(&b.0));
            let (m, kept) = t[t.len() / 2];
            eprintln!(
                "  {name:<44} GPU {m:7.4} ms a pass, {:.3} ns a pixel, {kept} of {} pixels kept",
                m * 1e6 / pixels,
                SCREEN[0] * SCREEN[1]
            );
        }
    }
}

const WRAP_SOURCE: &str = include_str!("wrapbench.hlsl");
const WRAP_DRAWS: u32 = 600;
const MESHLETS: u32 = 9;
const IMAGE: u32 = 256;
const WRAP_RUNS: usize = 5;


unsafe fn committed(device: &ID3D12Device2, desc: &D3D12_RESOURCE_DESC, kind: D3D12_HEAP_TYPE, state: D3D12_RESOURCE_STATES) -> ID3D12Resource {
    let mut out: Option<ID3D12Resource> = None;
    unsafe {
        device
            .CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() }, D3D12_HEAP_FLAG_NONE, desc, state, None, &mut out)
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

fn texture_desc(size: u32, flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(size),
        Height: size,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Flags: flags,
        ..Default::default()
    }
}

fn hashed(n: usize, seed: u32) -> Vec<u32> {
    (0..n as u32)
        .map(|i| {
            let mut x = i.wrapping_mul(0x9e37_79b9) ^ seed;
            x ^= x >> 15;
            x = x.wrapping_mul(0x2c1b_3c6d);
            x ^ x >> 12
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum WrapForm {
    Mesh(u32),
    Vertex,
    Passed(bool),
    Probe(u8),
}

#[derive(Clone, Copy, Debug)]
struct WrapCase {
    form: WrapForm,
    entry: &'static str,
    pixel: &'static str,
    verts: u32,
    prims: u32,
    links: u32,
    loads: u32,
    regs: u32,
    shuffle: u32,
}

fn wrap_cases() -> Vec<WrapCase> {
    let mut out = Vec::new();
    let mut add = |form, entry, pixel, verts, prims, links, loads| {
        out.push(WrapCase { form, entry, pixel, verts, prims, links, loads, regs: 0, shuffle: 0 })
    };
    for (links, loads) in [(0, 0), (16, 64), (60, 300)] {
        add(WrapForm::Mesh(128), "fat128_fixed", "fat_pixel", 128, 128, links, loads);
        add(WrapForm::Mesh(128), "fat128_own", "fat_pixel", 128, 128, links, loads);
        add(WrapForm::Mesh(64), "fat64_fixed", "fat_pixel", 128, 128, links, loads);
        add(WrapForm::Mesh(32), "fat32_fixed", "fat_pixel", 128, 128, links, loads);
        add(WrapForm::Vertex, "fat_vertex", "fat_pixel", 128, 128, links, loads);
        add(WrapForm::Mesh(128), "thin128_fixed", "thin_pixel", 128, 128, links, loads);
        add(WrapForm::Mesh(32), "thin32_fixed", "thin_pixel", 128, 128, links, loads);
        add(WrapForm::Vertex, "thin_vertex", "thin_pixel", 128, 128, links, loads);
        add(WrapForm::Mesh(128), "fat128_fixed", "fat_pixel", 64, 84, links, loads);
        add(WrapForm::Mesh(128), "fat128_own", "fat_pixel", 64, 84, links, loads);
        add(WrapForm::Vertex, "fat_vertex", "fat_pixel", 64, 84, links, loads);
    }
    add(WrapForm::Mesh(128), "fat128_fixed", "thin_pixel", 128, 128, 60, 300);
    for (regs, shuffle) in [(0, 1), (0, 2), (1, 0), (1, 1), (1, 2)] {
        for (form, entry) in [(WrapForm::Mesh(128), "fat128_fixed"), (WrapForm::Mesh(32), "fat32_fixed"), (WrapForm::Vertex, "fat_vertex")] {
            out.push(WrapCase { form, entry, pixel: "fat_pixel", verts: 128, prims: 128, links: 60, loads: 300, regs, shuffle });
        }
    }
    for (links, loads) in [(0, 0), (60, 300)] {
        for form in [WrapForm::Mesh(128), WrapForm::Vertex, WrapForm::Passed(true), WrapForm::Passed(false)] {
            let entry = if form == WrapForm::Mesh(128) { "fat128_fixed" } else { "fat_vertex" };
            out.push(WrapCase { form, entry, pixel: "fat_pixel", verts: 128, prims: 128, links, loads, regs: 0, shuffle: 0 });
        }
    }
    for probe in 1..=7 {
        out.push(WrapCase { form: WrapForm::Probe(probe), entry: "fat_vertex", pixel: "fat_pixel", verts: 128, prims: 128, links: 60, loads: 300, regs: 0, shuffle: 0 });
    }
    out
}

fn wrap_indices(verts: u32, prims: u32, shuffle: u32) -> Vec<u32> {
    let nv = verts.min(128);
    let mut idx = Vec::new();
    for m in 0..MESHLETS {
        for t in 0..prims.min(128) {
            if shuffle == 0 {
                idx.extend([0, 1, 2].map(|k| m * 128 + (t + k) % nv));
            } else if shuffle == 2 {
                let i = t / 2 % 15 + t / 30 * 16;
                let c = if t % 2 == 0 { [i, i + 1, i + 16] } else { [i + 1, i + 17, i + 16] };
                idx.extend(c.map(|v| m * 128 + v % nv));
            } else {
                idx.extend([0, 1, 2].map(|k| m * 128 + ((t * 3 + k).wrapping_mul(2_654_435_761) >> 9) % nv));
            }
        }
    }
    idx
}

#[test]
#[ignore = "benchmark; run by name with --ignored"]
fn mesh_wrap_cost() {
    let mut entries: Vec<(&str, &str)> = Vec::new();
    for c in wrap_cases() {
        let stage = if matches!(c.form, WrapForm::Mesh(_)) { "ms_6_6" } else { "vs_6_6" };
        for e in [(c.entry, stage), (c.pixel, "ps_6_6")] {
            if !entries.contains(&e) {
                entries.push(e);
            }
        }
    }
    entries.push(("index_pass", "cs_6_6"));
    entries.push(("index_writer", "vs_6_6"));
    let mut compiled = std::collections::HashMap::new();
    for (e, t) in &entries {
        let Some(b) = compile_from("wrapbench", WRAP_SOURCE, e, t) else {
            eprintln!("no dxc.exe, or {e} did not compile; skipped");
            return;
        };
        compiled.insert(*e, b);
    }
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
        let mut options7 = D3D12_FEATURE_DATA_D3D12_OPTIONS7::default();
        let ok = device
            .CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS7, (&raw mut options7).cast(), size_of_val(&options7) as u32)
            .is_ok();
        if !ok || options7.MeshShaderTier == D3D12_MESH_SHADER_TIER_NOT_SUPPORTED {
            eprintln!("no mesh shaders on {card}; skipped");
            return;
        }
        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
            .unwrap();
        let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
        let list: ID3D12GraphicsCommandList6 =
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
        list.Close().unwrap();
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
        let event = CreateEventW(None, false, false, None).unwrap();
        let frequency = queue.GetTimestampFrequency().unwrap() as f64;
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &compiled["fat_pixel"]).unwrap();
        let mut psos = std::collections::HashMap::new();
        for c in wrap_cases() {
            let key = (c.entry, c.pixel);
            if psos.contains_key(&key) {
                continue;
            }
            let p = match c.form {
                WrapForm::Vertex | WrapForm::Passed(_) | WrapForm::Probe(_) => vertex_pso(&device, &root, &compiled[c.entry], &compiled[c.pixel]),
                WrapForm::Mesh(_) => mesh_pso(&device, &root, &compiled[c.entry], &compiled[c.pixel]),
            };
            psos.insert(key, p);
        }
        let index_pso: ID3D12PipelineState = device
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: code(&compiled["index_pass"]),
                ..Default::default()
            })
            .unwrap();
        let writer_pso: ID3D12PipelineState = device
            .CreateGraphicsPipelineState(&D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                VS: code(&compiled["index_writer"]),
                BlendState: blend(),
                SampleMask: u32::MAX,
                RasterizerState: raster(),
                PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                ..Default::default()
            })
            .unwrap();
        let enhanced = {
            let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
            device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS12, (&raw mut o).cast(), size_of_val(&o) as u32).is_ok() && o.EnhancedBarriersSupported.as_bool()
        };
        let list7 = list.cast::<ID3D12GraphicsCommandList7>().ok().filter(|_| enhanced);
        let slot = MESHLETS * 128 * 3;
        let made = committed(
            &device,
            &D3D12_RESOURCE_DESC { Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, ..buffer_desc(u64::from(WRAP_DRAWS * slot * 4)) },
            D3D12_HEAP_TYPE_DEFAULT,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        );
        let target = committed(&device, &texture_desc(SIZE, D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET), D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_RENDER_TARGET);
        let rtvs: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV, NumDescriptors: 1, ..Default::default() })
            .unwrap();
        let rtv = rtvs.GetCPUDescriptorHandleForHeapStart();
        device.CreateRenderTargetView(&target, None, rtv);
        let image = committed(&device, &texture_desc(IMAGE, D3D12_RESOURCE_FLAG_NONE), D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_COPY_DEST);
        let staged = upload(&device, &hashed((IMAGE * IMAGE) as usize, 7));
        let views: ID3D12DescriptorHeap = device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: 1,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .unwrap();
        device.CreateShaderResourceView(&image, None, views.GetCPUDescriptorHandleForHeapStart());
        let table = views.GetGPUDescriptorHandleForHeapStart();
        let raw = upload(&device, &hashed(1024, 3).iter().map(|w| (*w as f32 / u32::MAX as f32).to_bits()).collect::<Vec<_>>());
        let pitch = SIZE * 4;
        let back = committed(&device, &buffer_desc(u64::from(pitch * SIZE)), D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
        let stamps_back = committed(&device, &buffer_desc(16), D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
        let stamps: ID3D12QueryHeap = {
            let mut heap: Option<ID3D12QueryHeap> = None;
            device
                .CreateQueryHeap(&D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 2, NodeMask: 0 }, &mut heap)
                .unwrap();
            heap.unwrap()
        };
        let mut submitted = 0u64;
        let mut run = |record: &dyn Fn()| {
            allocator.Reset().unwrap();
            list.Reset(&allocator, None).unwrap();
            record();
            list.Close().unwrap();
            queue.ExecuteCommandLists(&[Some(list.cast::<ID3D12CommandList>().unwrap())]);
            submitted += 1;
            queue.Signal(&fence, submitted).unwrap();
            fence.SetEventOnCompletion(submitted, event).unwrap();
            WaitForSingleObject(event, INFINITE);
            assert!(device.GetDeviceRemovedReason().is_ok(), "the card was lost");
        };
        run(&|| {
            let from = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&staged),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: DXGI_FORMAT_R8G8B8A8_UNORM, Width: IMAGE, Height: IMAGE, Depth: 1, RowPitch: IMAGE * 4 },
                    },
                },
            };
            let to = D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::transmute_copy(&image),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            };
            list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
            list.ResourceBarrier(&[crate::host::transition(&image, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE)]);
        });
        let index_sets: Vec<((u32, u32, u32), ID3D12Resource, u32)> = [(128, 128, 0), (64, 84, 0), (128, 128, 1), (128, 128, 2)]
            .iter()
            .map(|&(v, p, s)| {
                let idx = wrap_indices(v, p, s);
                ((v, p, s), upload(&device, &idx), idx.len() as u32)
            })
            .collect();
        let twins: Vec<ID3D12Resource> = index_sets.iter().map(|s| upload(&device, &wrap_indices(s.0.0, s.0.1, s.0.2))).collect();
        let mut on_card = |from: &ID3D12Resource, words: u32| {
            let to = committed(&device, &buffer_desc(u64::from(words) * 4), D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_COMMON);
            run(&|| {
                list.CopyBufferRegion(&to, 0, from, 0, u64::from(words) * 4);
                list.ResourceBarrier(&[crate::host::transition(&to, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_INDEX_BUFFER)]);
            });
            to
        };
        let twins: Vec<ID3D12Resource> = twins.iter().zip(&index_sets).map(|(t, s)| on_card(t, s.2)).collect();
        let index_sets: Vec<((u32, u32, u32), ID3D12Resource, u32)> = index_sets.iter().map(|s| (s.0, on_card(&s.1, s.2), s.2)).collect();
        let mesh_args = on_card(&upload(&device, &[MESHLETS, 1, 1, 0]), 4);
        let zero_count = on_card(&upload(&device, &[0, 0, 0, 0]), 4);
        run(&|| {
            list.ResourceBarrier(&[
                crate::host::transition(&mesh_args, D3D12_RESOURCE_STATE_INDEX_BUFFER, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT),
                crate::host::transition(&zero_count, D3D12_RESOURCE_STATE_INDEX_BUFFER, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT),
            ]);
        });
        let mesh_signature: ID3D12CommandSignature = {
            let arg = D3D12_INDIRECT_ARGUMENT_DESC { Type: D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH_MESH, ..Default::default() };
            let mut sig: Option<ID3D12CommandSignature> = None;
            device
                .CreateCommandSignature(&D3D12_COMMAND_SIGNATURE_DESC { ByteStride: 12, NumArgumentDescs: 1, pArgumentDescs: &arg, NodeMask: 0 }, None, &mut sig)
                .unwrap();
            sig.unwrap()
        };
        let statistics: ID3D12QueryHeap = {
            let mut heap: Option<ID3D12QueryHeap> = None;
            device
                .CreateQueryHeap(&D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_PIPELINE_STATISTICS1, Count: 1, NodeMask: 0 }, &mut heap)
                .unwrap();
            heap.unwrap()
        };
        let statistics_back = committed(&device, &buffer_desc(256), D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
        let mut frame = |c: WrapCase, picture: bool| -> (f64, u64, u64) {
            let pso = &psos[&(c.entry, c.pixel)];
            let ib2 = &twins[index_sets.iter().position(|s| s.0 == (c.verts, c.prims, c.shuffle)).unwrap()];
            let (ib, count) = index_sets.iter().find(|s| s.0 == (c.verts, c.prims, c.shuffle)).map(|s| (&s.1, s.2)).unwrap();
            run(&|| {
                list.OMSetRenderTargets(1, Some(&rtv), false, None);
                list.ClearRenderTargetView(rtv, &[0.0; 4], None);
                list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                list.RSSetViewports(&[D3D12_VIEWPORT { Width: SIZE as f32, Height: SIZE as f32, MaxDepth: 1.0, ..Default::default() }]);
                list.RSSetScissorRects(&[RECT { left: 0, top: 0, right: SIZE as i32, bottom: SIZE as i32 }]);
                list.SetDescriptorHeaps(&[Some(views.clone())]);
                list.SetGraphicsRootSignature(&root);
                let constants = [c.verts, c.prims, c.links, c.loads, 7, c.regs, c.shuffle, 0];
                list.SetGraphicsRoot32BitConstants(0, 8, constants.as_ptr().cast(), 0);
                list.SetGraphicsRootShaderResourceView(1, raw.GetGPUVirtualAddress());
                list.SetGraphicsRootDescriptorTable(2, table);
                list.SetGraphicsRootUnorderedAccessView(3, made.GetGPUVirtualAddress());
                list.SetComputeRootSignature(&root);
                list.SetComputeRoot32BitConstants(0, 8, constants.as_ptr().cast(), 0);
                list.SetComputeRootShaderResourceView(1, raw.GetGPUVirtualAddress());
                list.SetComputeRootDescriptorTable(2, table);
                list.SetComputeRootUnorderedAccessView(3, made.GetGPUVirtualAddress());
                list.SetPipelineState(pso);
                list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                if c.form == WrapForm::Vertex {
                    list.IASetIndexBuffer(Some(&D3D12_INDEX_BUFFER_VIEW { BufferLocation: ib.GetGPUVirtualAddress(), SizeInBytes: count * 4, Format: DXGI_FORMAT_R32_UINT }));
                }
                if picture {
                    list.BeginQuery(&statistics, D3D12_QUERY_TYPE_PIPELINE_STATISTICS1, 0);
                }
                let view = |k: u32| D3D12_INDEX_BUFFER_VIEW {
                    BufferLocation: made.GetGPUVirtualAddress() + u64::from(k * slot * 4),
                    SizeInBytes: slot * 4,
                    Format: DXGI_FORMAT_R32_UINT,
                };
                let to_index = crate::host::transition(&made, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_INDEX_BUFFER);
                let to_written = crate::host::transition(&made, D3D12_RESOURCE_STATE_INDEX_BUFFER, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
                let pass = |k: u32| {
                    list.SetPipelineState(&index_pso);
                    list.SetComputeRoot32BitConstant(0, k * slot, 7);
                    list.Dispatch(MESHLETS, 1, 1);
                };
                match c.form {
                    WrapForm::Passed(false) => {
                        for k in 0..WRAP_DRAWS {
                            pass(k);
                        }
                        list.ResourceBarrier(&[to_index.clone()]);
                        list.SetPipelineState(pso);
                        list.IASetIndexBuffer(Some(&D3D12_INDEX_BUFFER_VIEW { SizeInBytes: WRAP_DRAWS * slot * 4, ..view(0) }));
                        for k in 0..WRAP_DRAWS {
                            list.DrawIndexedInstanced(slot, 1, k * slot, 0, 0);
                        }
                        list.ResourceBarrier(&[to_written.clone()]);
                    }
                    WrapForm::Passed(true) => {
                        for k in 0..WRAP_DRAWS {
                            pass(k);
                            list.ResourceBarrier(&[to_index.clone()]);
                            list.SetPipelineState(pso);
                            list.IASetIndexBuffer(Some(&view(k)));
                            list.DrawIndexedInstanced(slot, 1, 0, 0, 0);
                            list.ResourceBarrier(&[to_written.clone()]);
                        }
                    }
                    WrapForm::Probe(probe) => {
                        let fixed = D3D12_INDEX_BUFFER_VIEW { BufferLocation: ib.GetGPUVirtualAddress(), SizeInBytes: count * 4, Format: DXGI_FORMAT_R32_UINT };
                        let twin = D3D12_INDEX_BUFFER_VIEW { BufferLocation: ib2.GetGPUVirtualAddress(), ..fixed };
                        list.IASetIndexBuffer(Some(&fixed));
                        for k in 0..WRAP_DRAWS {
                            match probe {
                                1 => {
                                    list.ResourceBarrier(&[to_index.clone()]);
                                    list.ResourceBarrier(&[to_written.clone()]);
                                    list.DrawIndexedInstanced(count, 1, 0, 0, 0);
                                }
                                2 => {
                                    pass(k);
                                    list.SetPipelineState(pso);
                                    list.DrawIndexedInstanced(count, 1, 0, 0, 0);
                                }
                                3 => {
                                    list.SetPipelineState(&writer_pso);
                                    list.SetGraphicsRoot32BitConstant(0, k * slot, 7);
                                    list.DrawInstanced(MESHLETS * 128, 1, 0, 0);
                                    list.ResourceBarrier(&[to_index.clone()]);
                                    list.SetPipelineState(pso);
                                    list.IASetIndexBuffer(Some(&view(k)));
                                    list.DrawIndexedInstanced(slot, 1, 0, 0, 0);
                                    list.ResourceBarrier(&[to_written.clone()]);
                                }
                                4 => {
                                    let Some(l7) = &list7 else { continue };
                                    pass(k);
                                    let barrier = |before, after, access_before, access_after| D3D12_BUFFER_BARRIER {
                                        SyncBefore: before,
                                        SyncAfter: after,
                                        AccessBefore: access_before,
                                        AccessAfter: access_after,
                                        pResource: std::mem::ManuallyDrop::new(Some(made.clone())),
                                        Offset: 0,
                                        Size: u64::MAX,
                                    };
                                    let group = |b: &[D3D12_BUFFER_BARRIER]| D3D12_BARRIER_GROUP {
                                        Type: D3D12_BARRIER_TYPE_BUFFER,
                                        NumBarriers: b.len() as u32,
                                        Anonymous: D3D12_BARRIER_GROUP_0 { pBufferBarriers: b.as_ptr() },
                                    };
                                    let up = [barrier(D3D12_BARRIER_SYNC_COMPUTE_SHADING, D3D12_BARRIER_SYNC_INDEX_INPUT, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS, D3D12_BARRIER_ACCESS_INDEX_BUFFER)];
                                    l7.Barrier(&[group(&up)]);
                                    list.SetPipelineState(pso);
                                    list.IASetIndexBuffer(Some(&view(k)));
                                    list.DrawIndexedInstanced(slot, 1, 0, 0, 0);
                                    let down = [barrier(D3D12_BARRIER_SYNC_INDEX_INPUT, D3D12_BARRIER_SYNC_COMPUTE_SHADING, D3D12_BARRIER_ACCESS_INDEX_BUFFER, D3D12_BARRIER_ACCESS_UNORDERED_ACCESS)];
                                    l7.Barrier(&[group(&down)]);
                                    for b in up.into_iter().chain(down) {
                                        std::mem::ManuallyDrop::into_inner(b.pResource);
                                    }
                                }
                                7 => {
                                    list.DrawIndexedInstanced(count, 1, 0, 0, 0);
                                    list.SetPipelineState(&psos[&("fat128_fixed", "fat_pixel")]);
                                    list.ExecuteIndirect(&mesh_signature, 1, &mesh_args, 0, &zero_count, 0);
                                    list.SetPipelineState(pso);
                                }
                                5 => {
                                    list.IASetIndexBuffer(Some(if k % 2 == 0 { &fixed } else { &twin }));
                                    list.DrawIndexedInstanced(count, 1, 0, 0, 0);
                                }
                                _ => {
                                    list.IASetIndexBuffer(Some(&fixed));
                                    list.DrawIndexedInstanced(count, 1, 0, 0, 0);
                                }
                            }
                        }
                    }
                    _ => {
                        for _ in 0..WRAP_DRAWS {
                            match c.form {
                                WrapForm::Mesh(n) => list.DispatchMesh(MESHLETS * 128 / n, 1, 1),
                                _ => list.DrawIndexedInstanced(count, 1, 0, 0, 0),
                            }
                        }
                    }
                }
                list.EndQuery(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 1);
                list.ResolveQueryData(&stamps, D3D12_QUERY_TYPE_TIMESTAMP, 0, 2, &stamps_back, 0);
                if picture {
                    list.EndQuery(&statistics, D3D12_QUERY_TYPE_PIPELINE_STATISTICS1, 0);
                    list.ResolveQueryData(&statistics, D3D12_QUERY_TYPE_PIPELINE_STATISTICS1, 0, 1, &statistics_back, 0);
                }
                if picture {
                    list.ResourceBarrier(&[crate::host::transition(&target, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                    let from = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(&target),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                    };
                    let to = D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(&back),
                        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                            PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                                Offset: 0,
                                Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: DXGI_FORMAT_R8G8B8A8_UNORM, Width: SIZE, Height: SIZE, Depth: 1, RowPitch: pitch },
                            },
                        },
                    };
                    list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
                    list.ResourceBarrier(&[crate::host::transition(&target, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
                }
            });
            let mut data = std::ptr::null_mut();
            stamps_back.Map(0, None, Some(&mut data)).unwrap();
            let t = std::slice::from_raw_parts(data.cast::<u64>(), 2);
            let gpu = t[1].saturating_sub(t[0]) as f64 / frequency * 1e3;
            stamps_back.Unmap(0, None);
            let mut digest = 0u64;
            let mut shaded = 0u64;
            if picture {
                statistics_back.Map(0, None, Some(&mut data)).unwrap();
                let s = &*data.cast::<D3D12_QUERY_DATA_PIPELINE_STATISTICS1>();
                shaded = if matches!(c.form, WrapForm::Mesh(_)) { s.MSInvocations } else { s.VSInvocations };
                statistics_back.Unmap(0, None);
                back.Map(0, None, Some(&mut data)).unwrap();
                let px = std::slice::from_raw_parts(data.cast::<u32>(), (pitch * SIZE / 4) as usize);
                for (i, p) in px.iter().enumerate() {
                    digest = digest.wrapping_mul(0x100_0000_01b3).wrapping_add(u64::from(*p) ^ i as u64);
                }
                back.Unmap(0, None);
            }
            (gpu, digest, shaded)
        };
        let cases = wrap_cases();
        let mut digests = Vec::new();
        for c in &cases {
            let (_, d, n) = frame(*c, true);
            digests.push((d, n));
        }
        let mut times = vec![Vec::new(); cases.len()];
        for _ in 0..WRAP_RUNS {
            for (i, c) in cases.iter().enumerate() {
                times[i].push(frame(*c, false).0);
            }
        }
        eprintln!("mesh wrapping against a vertex shader on {card}: {WRAP_DRAWS} draws of {MESHLETS} meshlets of 128 lanes, medians of {WRAP_RUNS}");
        for ((c, t), (d, shaded)) in cases.iter().zip(times.iter_mut()).zip(&digests) {
            t.sort_by(f64::total_cmp);
            let m = t[t.len() / 2];
            let live = f64::from(WRAP_DRAWS * MESHLETS * c.verts.min(128));
            eprintln!(
                "  {:>3} samples {:>3} loads {} regs {} shuffled  {:<14} {:<10} {:>3} verts {:>3} prims  GPU {m:8.3} ms  {:6.2} ns a live vertex  {:5.2} shaded a live vertex  picture {d:016x}",
                c.links,
                c.loads,
                c.regs,
                c.shuffle,
                match c.form {
                    WrapForm::Passed(true) => "pass+draw each",
                    WrapForm::Passed(false) => "passes, draws",
                    WrapForm::Probe(1) => "transitions",
                    WrapForm::Probe(2) => "dispatch only",
                    WrapForm::Probe(3) => "writer draw",
                    WrapForm::Probe(4) => "enhanced",
                    WrapForm::Probe(5) => "two buffers",
                    WrapForm::Probe(7) => "+empty mesh",
                    WrapForm::Probe(_) => "rebind same",
                    _ => c.entry,
                },
                c.pixel,
                c.verts,
                c.prims,
                m * 1e6 / live,
                *shaded as f64 / live
            );
        }
    }
}
