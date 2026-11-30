use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

use super::super::host_signature;
use crate::host::{Host, host, transition};
use crate::indirect::form::{self as pass, Buffers, Prep};
use vael_shader::emit::host::Host as Maker;
use vael_shader::emit::testkit::{probe_ps_with, program, program_with, synth_with};
use vael_shader::emit::{HostShader, MeshForm, SLOT_FORM_INDEX, SLOT_FORM_JOB, SLOT_FORM_SIDE};

const SIZE: u32 = 64;
const SOURCE_ID: u64 = 0x5151;

struct Programs {
    mesh: (ID3D12RootSignature, ID3D12PipelineState),
    vertex: (ID3D12RootSignature, ID3D12PipelineState, Vec<u8>),
    index: (ID3D12RootSignature, ID3D12PipelineState, Vec<u8>),
    info: vael_shader::emit::FormInfo,
}

fn programs(gpu: &Host, words: &[u32], t: u32, params: u8) -> Option<Programs> {
    let maker = Maker { device: gpu.device.clone() };
    let ps = probe_ps_with(params);
    let (ms, _) = synth_with(words, t, t, t, MeshForm::Mesh, params).ok()?;
    let (vs, _) = synth_with(words, t, t, t, MeshForm::Vertex, params).ok()?;
    let (cs, info) = synth_with(words, t, t, t, MeshForm::Index, params).ok()?;
    let mesh_root = maker.root_signature_for(&[(&ms, D3D12_SHADER_VISIBILITY_MESH), (&ps, D3D12_SHADER_VISIBILITY_PIXEL)]).ok()?;
    let mesh_pso = maker.mesh_pipeline_with(&mesh_root, &ms.dxil, &ps.dxil).ok()?;
    let vs_root = maker.root_signature_for(&[(&vs, D3D12_SHADER_VISIBILITY_VERTEX), (&ps, D3D12_SHADER_VISIBILITY_PIXEL)]).ok()?;
    let vs_pso = maker.pipeline_with(&vs_root, &vs.dxil, &ps.dxil).ok()?;
    let cs_root = maker.root_signature_for(&[(&cs, D3D12_SHADER_VISIBILITY_ALL)]).ok()?;
    let cs_pso = maker.compute_pipeline_with(&cs_root, &cs.dxil).ok()?;
    Some(Programs {
        mesh: (mesh_root, mesh_pso),
        vertex: (vs_root, vs_pso, sorted(&vs, false)),
        index: (cs_root, cs_pso, sorted(&cs, true)),
        info: info?,
    })
}

fn sorted(s: &HostShader, uavs: bool) -> Vec<u8> {
    let mut v: Vec<(u8, u8)> = s.root_srvs.iter().map(|&x| (x, 1)).collect();
    if uavs {
        v.extend(s.root_uavs.iter().map(|&x| (x, 2)));
    }
    v.sort_unstable();
    v.into_iter().map(|(x, _)| x).collect()
}

struct Target {
    texture: ID3D12Resource,
    _heap: ID3D12DescriptorHeap,
    rtv: D3D12_CPU_DESCRIPTOR_HANDLE,
    back: ID3D12Resource,
    dot: bool,
}

fn target(gpu: &Host, dot: bool) -> Target {
    unsafe {
        let mut texture: Option<ID3D12Resource> = None;
        gpu.device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: u64::from(SIZE),
                    Height: SIZE,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: DXGI_FORMAT_R32G32B32A32_UINT,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                    ..Default::default()
                },
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                None,
                &mut texture,
            )
            .unwrap();
        let texture = texture.unwrap();
        let heap: ID3D12DescriptorHeap = gpu
            .device
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV, NumDescriptors: 1, ..Default::default() })
            .unwrap();
        let rtv = heap.GetCPUDescriptorHandleForHeapStart();
        gpu.device.CreateRenderTargetView(&texture, None, rtv);
        let back = plain(gpu, u64::from(SIZE * SIZE * 16), D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST);
        Target { texture, _heap: heap, rtv, back, dot }
    }
}

fn plain(gpu: &Host, size: u64, heap: D3D12_HEAP_TYPE, state: D3D12_RESOURCE_STATES) -> ID3D12Resource {
    unsafe {
        let mut r: Option<ID3D12Resource> = None;
        gpu.device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                    Width: size,
                    Height: 1,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                    ..Default::default()
                },
                state,
                None,
                &mut r,
            )
            .unwrap();
        r.unwrap()
    }
}

fn heaps(l: &ID3D12GraphicsCommandList) {
    let Some(gpu) = host() else {
        return;
    };
    let both = [gpu.fallback_view_heap().cloned(), gpu.fallback_sampler_heap().cloned()];
    unsafe { l.SetDescriptorHeaps(&both) };
}

fn aim(l: &ID3D12GraphicsCommandList, t: &Target, clear: bool) {
    heaps(l);
    let edge = if t.dot { 1 } else { SIZE as i32 };
    unsafe {
        if clear {
            l.ClearRenderTargetView(t.rtv, &[0.0; 4], None);
        }
        l.OMSetRenderTargets(1, Some(&t.rtv), false, None);
        l.RSSetViewports(&[D3D12_VIEWPORT { Width: SIZE as f32, Height: SIZE as f32, MaxDepth: 1.0, ..Default::default() }]);
        l.RSSetScissorRects(&[windows::Win32::Foundation::RECT { right: edge, bottom: edge, ..Default::default() }]);
    }
}

fn read_out(l: &ID3D12GraphicsCommandList, t: &Target) {
    unsafe {
        l.ResourceBarrier(&[transition(&t.texture, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
        l.CopyTextureRegion(
            &D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(t.back.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                        Offset: 0,
                        Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: DXGI_FORMAT_R32G32B32A32_UINT, Width: SIZE, Height: SIZE, Depth: 1, RowPitch: SIZE * 16 },
                    },
                },
            },
            0,
            0,
            0,
            &D3D12_TEXTURE_COPY_LOCATION {
                pResource: std::mem::ManuallyDrop::new(Some(t.texture.clone())),
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
            },
            None,
        );
        l.ResourceBarrier(&[transition(&t.texture, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
    }
}

fn picture(t: &Target) -> Vec<u32> {
    unsafe {
        let mut p = std::ptr::null_mut();
        t.back.Map(0, None, Some(&mut p)).unwrap();
        let out = std::slice::from_raw_parts(p.cast::<u32>(), (SIZE * SIZE * 4) as usize).to_vec();
        t.back.Unmap(0, None);
        out
    }
}

struct Clock {
    heap: ID3D12QueryHeap,
    back: ID3D12Resource,
}

fn clock(gpu: &Host) -> Clock {
    let heap: ID3D12QueryHeap = unsafe {
        let mut h: Option<ID3D12QueryHeap> = None;
        gpu.device
            .CreateQueryHeap(&D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 4, NodeMask: 0 }, &mut h)
            .unwrap();
        h.unwrap()
    };
    Clock { heap, back: plain(gpu, 32, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST) }
}

impl Clock {
    fn mark(&self, l: &ID3D12GraphicsCommandList, i: u32) {
        unsafe { l.EndQuery(&self.heap, D3D12_QUERY_TYPE_TIMESTAMP, i) };
        if i == 1 {
            unsafe { l.ResolveQueryData(&self.heap, D3D12_QUERY_TYPE_TIMESTAMP, 0, 4, &self.back, 0) };
        }
    }

    fn parts(&self, gpu: &Host) -> [f64; 3] {
        let t = self.ticks();
        let f = unsafe { gpu.queue().GetTimestampFrequency() }.unwrap_or(1) as f64;
        let d = |a: u64, b: u64| b.saturating_sub(a) as f64 * 1000.0 / f;
        [d(t[0], t[2]), d(t[2], t[3]), d(t[3], t[1])]
    }

    fn ticks(&self) -> Vec<u64> {
        unsafe {
            let mut p = std::ptr::null_mut();
            self.back.Map(0, None, Some(&mut p)).unwrap();
            let t = std::slice::from_raw_parts(p.cast::<u64>(), 4).to_vec();
            self.back.Unmap(0, None);
            t
        }
    }

    fn ms(&self, gpu: &Host) -> f64 {
        let ticks = unsafe {
            let mut p = std::ptr::null_mut();
            self.back.Map(0, None, Some(&mut p)).unwrap();
            let t = std::slice::from_raw_parts(p.cast::<u64>(), 2).to_vec();
            self.back.Unmap(0, None);
            t
        };
        let f = unsafe { gpu.queue().GetTimestampFrequency() }.unwrap_or(1) as f64;
        ticks[1].saturating_sub(ticks[0]) as f64 * 1000.0 / f
    }
}

fn records(gpu: &Host, draws: &[[u32; 3]]) -> (ID3D12Resource, Vec<u64>) {
    let (buffer, at) = gpu.shared_buffer(4096 * 16).unwrap();
    let mut offsets = Vec::new();
    for (i, r) in draws.iter().enumerate() {
        let o = (i * 16 + 4 * (i % 3)) as u64;
        unsafe { std::ptr::copy_nonoverlapping(r.as_ptr(), at.add(o as usize).cast::<u32>(), 3) };
        offsets.push(o);
    }
    (buffer, offsets)
}

fn mesh_picture(gpu: &Host, p: &Programs, draws: &[[u32; 3]], t: &Target, c: &Clock) -> Vec<u32> {
    let list = gpu.new_list().unwrap();
    let l = &list.list;
    let l6: ID3D12GraphicsCommandList6 = l.cast().unwrap();
    aim(l, t, true);
    c.mark(l, 0);
    unsafe {
        l.SetGraphicsRootSignature(&p.mesh.0);
        l.SetPipelineState(&p.mesh.1);
        l.SetGraphicsRoot32BitConstant(0, 0, 0);
        l.SetGraphicsRoot32BitConstant(1, 0, 0);
        for &[x, y, z] in draws {
            if y >= 1 && z >= 1 {
                l6.DispatchMesh(x, 1, 1);
            }
        }
    }
    c.mark(l, 1);
    read_out(l, t);
    list.close();
    assert_eq!(gpu.log_messages(), None, "the debug layer found an error");
    gpu.execute(&[&list]);
    picture(t)
}

fn region_picture(gpu: &Host, p: &Programs, draws: &[[u32; 3]], b: &Buffers, t: &Target, c: &Clock) -> Vec<u32> {
    region_picture_as(gpu, p, draws, b, t, c, false)
}

#[test]
fn composed_moves_are_the_two_in_one() {
    let (u, ia) = (D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT);
    let read = D3D12_RESOURCE_STATES(ia.0 | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE.0);
    assert_eq!(pass::composed(pass::BATCH_TAIL, (ia, read)), Some((u, read)));
    assert_eq!(pass::composed((u, ia), (read, ia)), None);
    assert_eq!(pass::composed((u, ia), (ia, u)), None);
}

#[test]
fn a_region_with_merged_barriers_draws_the_same_picture() {
    let Some(gpu) = host() else {
        return;
    };
    if !mesh_shaders(gpu) {
        eprintln!("no mesh shaders; skipped");
        return;
    }
    let _ = gpu.log_messages();
    let p = programs(gpu, &program(8, true), 32, 0).expect("the grid program's forms");
    let b = Buffers::made(pass::ring_bytes()).unwrap();
    let small = Buffers::made(32 * 96 * 4).unwrap();
    let mut few: Vec<[u32; 3]> = (0..24).map(|i| [1 + i % 6, 1, 1]).collect();
    few[5] = [4, 0, 1];
    let mut spill: Vec<[u32; 3]> = (0..40).map(|i| [1 + i % 3, 1, 1]).collect();
    spill.push([6, 1, 1]);
    for (buffers, draws) in [(&b, &few), (&small, &spill)] {
        let t = target(gpu, false);
        let c = clock(gpu);
        let plain = region_picture_as(gpu, &p, draws, buffers, &t, &c, false);
        let merged = region_picture_as(gpu, &p, draws, buffers, &t, &c, true);
        let again = region_picture_as(gpu, &p, draws, buffers, &t, &c, false);
        assert!(plain.iter().any(|&x| x != plain[0]), "the picture has something in it");
        assert_eq!(merged, plain);
        assert_eq!(again, plain);
    }
}

fn region_picture_as(gpu: &Host, p: &Programs, draws: &[[u32; 3]], b: &Buffers, t: &Target, c: &Clock, merged: bool) -> Vec<u32> {
    let (source, offsets) = records(gpu, draws);
    let pre = gpu.new_list().unwrap();
    let mid = gpu.new_list().unwrap();
    let after = gpu.new_list().unwrap();
    let last = gpu.new_list().unwrap();
    let (dispatch, indexed, mesh) =
        (host_signature(2, 12).unwrap(), host_signature(1, 20).unwrap(), host_signature(10, 12).unwrap());
    c.mark(&pre.list, 0);
    heaps(&pre.list);
    let (mut table, dst) = crate::indirect::open_batch_tail(&pre, (SOURCE_ID, &source), &[], !merged).unwrap();
    let mut prep = Prep::record(&pre, b, &dst, merged).unwrap();
    heaps(&pre.list);
    let (ring, side, args) = unsafe { (b.ring.GetGPUVirtualAddress(), b.side.GetGPUVirtualAddress(), b.args_gpu()) };
    aim(&mid.list, t, true);
    pass::draws_open(&mid, b);
    aim(&after.list, t, false);
    pass::meshes_open(&after, b);
    unsafe {
        mid.list.SetGraphicsRootSignature(&p.vertex.0);
        mid.list.SetPipelineState(&p.vertex.1);
        mid.list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        mid.list.IASetIndexBuffer(Some(&D3D12_INDEX_BUFFER_VIEW {
            BufferLocation: ring,
            SizeInBytes: b.ring_words * 4,
            Format: DXGI_FORMAT_R32_UINT,
        }));
        after.list.SetGraphicsRootSignature(&p.mesh.0);
        after.list.SetPipelineState(&p.mesh.1);
        after.list.SetGraphicsRoot32BitConstant(0, 0, 0);
        after.list.SetGraphicsRoot32BitConstant(1, 0, 0);
    }
    for &o in &offsets {
        let place = table.place(SOURCE_ID, o, 10).unwrap();
        let j = prep.add(place, p.info).unwrap();
        let slot = u64::from(j) * pass::SLOT;
        let job = args + slot + pass::JOB_AT;
        unsafe {
            let l = &pre.list;
            l.SetComputeRootSignature(&p.index.0);
            l.SetPipelineState(&p.index.1);
            l.SetComputeRoot32BitConstant(0, 0, 0);
            for (n, &s) in p.index.2.iter().enumerate() {
                let param = 1 + n as u32;
                match s {
                    SLOT_FORM_JOB => l.SetComputeRootShaderResourceView(param, job),
                    SLOT_FORM_INDEX => l.SetComputeRootUnorderedAccessView(param, ring),
                    SLOT_FORM_SIDE => l.SetComputeRootUnorderedAccessView(param, side),
                    _ => panic!("slot {s}"),
                }
            }
            l.ExecuteIndirect(&dispatch, 1, &b.args, slot + pass::DISPATCH_AT, None, 0);
            let l = &mid.list;
            l.SetGraphicsRoot32BitConstant(0, 0, 0);
            l.SetGraphicsRoot32BitConstant(1, 0, 0);
            for (n, &s) in p.vertex.2.iter().enumerate() {
                let param = 2 + n as u32;
                match s {
                    SLOT_FORM_JOB => l.SetGraphicsRootShaderResourceView(param, job),
                    SLOT_FORM_SIDE => l.SetGraphicsRootShaderResourceView(param, side),
                    _ => panic!("slot {s}"),
                }
            }
            l.ExecuteIndirect(&indexed, 1, &b.args, slot + pass::DRAW_AT, None, 0);
            after.list.ExecuteIndirect(&mesh, 1, &b.args, slot + pass::MESH_AT, None, 0);
        }
    }
    prep.close(&pre, b);
    unsafe { pre.list.EndQuery(&c.heap, D3D12_QUERY_TYPE_TIMESTAMP, 2) };
    unsafe { mid.list.EndQuery(&c.heap, D3D12_QUERY_TYPE_TIMESTAMP, 3) };
    pass::draws_close(&mid, b);
    pass::meshes_close(&after, b);
    c.mark(&after.list, 1);
    read_out(&last.list, t);
    for l in [&pre, &mid, &after, &last] {
        l.close();
    }
    assert_eq!(gpu.log_messages(), None, "the debug layer found an error");
    gpu.execute(&[&pre, &mid, &after, &last]);
    picture(t)
}

fn mesh_shaders(gpu: &Host) -> bool {
    let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS7::default();
    let ok = unsafe {
        gpu.device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS7, (&raw mut options).cast(), size_of_val(&options) as u32)
    }
    .is_ok();
    ok && options.MeshShaderTier != D3D12_MESH_SHADER_TIER_NOT_SUPPORTED
}

fn compare(gpu: &Host, p: &Programs, b: &Buffers, draws: &[[u32; 3]], name: &str) -> (f64, f64) {
    let t = target(gpu, false);
    let c = clock(gpu);
    let a = mesh_picture(gpu, p, draws, &t, &c);
    let r = region_picture(gpu, p, draws, b, &t, &c);
    let dot = target(gpu, true);
    mesh_picture(gpu, p, draws, &dot, &c);
    let old = c.ms(gpu);
    region_picture(gpu, p, draws, b, &dot, &c);
    let new = c.ms(gpu);
    let [ip, vd, md] = c.parts(gpu);
    eprintln!("  region parts: index passes {ip:.3} ms, vertex draws {vd:.3} ms, mesh fallbacks {md:.3} ms");
    let lit = a.chunks(4).filter(|q| q[3] != 0).count();
    let differ = a.chunks(4).zip(r.chunks(4)).filter(|(q, s)| q != s).count();
    eprintln!("{name}: {} draws, {lit} pixels lit, {differ} differ; one-pixel scissor: mesh form {old:.3} ms > region {new:.3} ms", draws.len());
    assert!(lit > 40, "{name}: only {lit} pixels lit");
    assert_eq!(differ, 0, "{name}: {differ} pixels differ");
    (old, new)
}

#[test]
fn regions_draw_the_mesh_forms_picture() {
    let Some(gpu) = host() else {
        return;
    };
    if !mesh_shaders(gpu) {
        eprintln!("no mesh shaders; skipped");
        return;
    }
    let _ = gpu.log_messages();
    let p = programs(gpu, &program(8, true), 32, 0).expect("the grid program's forms");
    let wide = programs(gpu, &program(40, false), 32, 0).expect("the full grid program's forms");
    let b = Buffers::made(pass::ring_bytes()).unwrap();
    let mut few: Vec<[u32; 3]> = (0..24).map(|i| [1 + i % 6, 1, 1]).collect();
    few[5] = [4, 0, 1];
    few[9] = [0, 1, 1];
    few[13] = [3, 1, 0];
    compare(gpu, &p, &b, &few, "grid with empty records");
    compare(gpu, &wide, &b, &few, "full grid on the same ring");
    let mut spill: Vec<[u32; 3]> = (0..40).map(|i| [1 + i % 3, 1, 1]).collect();
    spill.push([6, 1, 1]);
    let small = Buffers::made(32 * 96 * 4).unwrap();
    compare(gpu, &p, &small, &spill, "ring overflow falls back to the mesh form");
    let tiny = Buffers::made(4 * 96 * 4 + 12).unwrap();
    compare(gpu, &wide, &tiny, &spill, "most jobs fall back");
    let heavy: Vec<[u32; 3]> = (0..256).map(|i| [32 + i % 32, 1, 1]).collect();
    let heavy_draws = heavy.clone();
    let mut runs = Vec::new();
    for _ in 0..5 {
        runs.push(compare(gpu, &wide, &b, &heavy, "256 draws of 32 to 63 groups"));
    }
    runs.sort_by(|x, y| x.1.total_cmp(&y.1));
    eprintln!("median of 5: mesh form {:.3} ms > region {:.3} ms", runs[2].0, runs[2].1);
    let lanes = programs(gpu, &program(200, false), 128, 0).expect("the 128-lane grid program's forms");
    let mut runs = Vec::new();
    for _ in 0..5 {
        runs.push(compare(gpu, &lanes, &b, &heavy, "256 draws of 128-lane groups"));
    }
    runs.sort_by(|x, y| x.1.total_cmp(&y.1));
    eprintln!("128 lanes, median of 5: mesh form {:.3} ms > region {:.3} ms", runs[2].0, runs[2].1);
    let fat = programs(gpu, &program_with(200, false, 9, 0), 128, 9).expect("the 128-lane grid program with a 40-dword export");
    let mut runs = Vec::new();
    for _ in 0..5 {
        runs.push(compare(gpu, &fat, &b, &heavy, "256 draws of 128-lane groups exporting 40 dwords"));
    }
    runs.sort_by(|x, y| x.1.total_cmp(&y.1));
    eprintln!("128 lanes, 40 dwords, median of 5: mesh form {:.3} ms > region {:.3} ms", runs[2].0, runs[2].1);
    for heavy in [32, 512, 2048] {
        let body = programs(gpu, &program_with(200, false, 9, heavy), 128, 9).expect("the 128-lane grid program with a heavy body");
        let mut runs = Vec::new();
        for _ in 0..5 {
            runs.push(compare(gpu, &body, &b, &heavy_draws, &format!("256 draws, 40 dwords, {heavy} position and {heavy} attribute multiplies")));
        }
        runs.sort_by(|x, y| x.1.total_cmp(&y.1));
        eprintln!("{heavy} multiplies each, median of 5: mesh form {:.3} ms > region {:.3} ms", runs[2].0, runs[2].1);
    }
}

#[test]
#[ignore]
fn gpurun_only_grouped_form_executions_draw_the_same_picture() {
    let Some(gpu) = host() else {
        return;
    };
    if !mesh_shaders(gpu) {
        eprintln!("no mesh shaders; skipped");
        return;
    }
    let _ = gpu.log_messages();
    let p = programs(gpu, &program(8, true), 32, 0).expect("the grid program's forms");
    let b = Buffers::made_as(pass::ring_bytes(), true).unwrap();
    let small = Buffers::made_as(32 * 96 * 4, true).unwrap();
    let mut few: Vec<[u32; 3]> = (0..24).map(|i| [1 + i % 6, 1, 1]).collect();
    few[5] = [4, 0, 1];
    let mut spill: Vec<[u32; 3]> = (0..40).map(|i| [1 + i % 3, 1, 1]).collect();
    spill.push([6, 1, 1]);
    for (buffers, draws) in [(&b, &few), (&small, &spill)] {
        let t = target(gpu, false);
        let c = clock(gpu);
        let plain = region_picture_as(gpu, &p, draws, buffers, &t, &c, false);
        let grouped = region_picture_grouped(gpu, &p, draws, buffers, &t, &c);
        assert!(plain.iter().any(|&x| x != plain[0]), "the picture has something in it");
        assert_eq!(grouped, plain);
    }
}

fn region_picture_grouped(gpu: &Host, p: &Programs, draws: &[[u32; 3]], b: &Buffers, t: &Target, c: &Clock) -> Vec<u32> {
    let (source, offsets) = records(gpu, draws);
    let pre = gpu.new_list().unwrap();
    let mid = gpu.new_list().unwrap();
    let after = gpu.new_list().unwrap();
    let last = gpu.new_list().unwrap();
    let job_param = p.index.2.iter().position(|&s| s == SLOT_FORM_JOB).map(|n| 1 + n as u32);
    let (dispatch, indexed, mesh) = (
        super::index_signature(&p.index.0, job_param).unwrap(),
        host_signature(1, 20).unwrap(),
        host_signature(10, pass::SLOT as u32).unwrap(),
    );
    c.mark(&pre.list, 0);
    heaps(&pre.list);
    let (mut table, dst) = crate::indirect::open_batch_tail(&pre, (SOURCE_ID, &source), &[], true).unwrap();
    let mut prep = Prep::record_as(&pre, b, &dst, false, true).unwrap();
    heaps(&pre.list);
    let (ring, side, args) = unsafe { (b.ring.GetGPUVirtualAddress(), b.side.GetGPUVirtualAddress(), b.args_gpu()) };
    aim(&mid.list, t, true);
    pass::draws_open(&mid, b);
    aim(&after.list, t, false);
    pass::meshes_open(&after, b);
    unsafe {
        mid.list.SetGraphicsRootSignature(&p.vertex.0);
        mid.list.SetPipelineState(&p.vertex.1);
        mid.list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        mid.list.IASetIndexBuffer(Some(&D3D12_INDEX_BUFFER_VIEW {
            BufferLocation: ring,
            SizeInBytes: b.ring_words * 4,
            Format: DXGI_FORMAT_R32_UINT,
        }));
        after.list.SetGraphicsRootSignature(&p.mesh.0);
        after.list.SetPipelineState(&p.mesh.1);
        after.list.SetGraphicsRoot32BitConstant(0, 0, 0);
        after.list.SetGraphicsRoot32BitConstant(1, 0, 0);
        let l = &pre.list;
        l.SetComputeRootSignature(&p.index.0);
        l.SetPipelineState(&p.index.1);
        l.SetComputeRoot32BitConstant(0, 0, 0);
        for (n, &s) in p.index.2.iter().enumerate() {
            let param = 1 + n as u32;
            match s {
                SLOT_FORM_JOB => {}
                SLOT_FORM_INDEX => l.SetComputeRootUnorderedAccessView(param, ring),
                SLOT_FORM_SIDE => l.SetComputeRootUnorderedAccessView(param, side),
                _ => panic!("slot {s}"),
            }
        }
    }
    let mut n = 0;
    for &o in &offsets {
        let place = table.place(SOURCE_ID, o, 10).unwrap();
        let j = prep.add(place, p.info).unwrap();
        n += 1;
        let slot = u64::from(j) * pass::SLOT;
        let job = args + slot + pass::JOB_AT;
        unsafe {
            let l = &mid.list;
            l.SetGraphicsRoot32BitConstant(0, 0, 0);
            l.SetGraphicsRoot32BitConstant(1, 0, 0);
            for (k, &s) in p.vertex.2.iter().enumerate() {
                let param = 2 + k as u32;
                match s {
                    SLOT_FORM_JOB => l.SetGraphicsRootShaderResourceView(param, job),
                    SLOT_FORM_SIDE => l.SetGraphicsRootShaderResourceView(param, side),
                    _ => panic!("slot {s}"),
                }
            }
            l.ExecuteIndirect(&indexed, 1, &b.args, slot + pass::DRAW_AT, None, 0);
        }
    }
    let at = pass::GROUP_AT + if job_param.is_some() { 0 } else { pass::GROUP_DISPATCH };
    unsafe {
        pre.list.ExecuteIndirect(&dispatch, n, &b.args, at, None, 0);
        after.list.ExecuteIndirect(&mesh, n, &b.args, pass::MESH_AT, None, 0);
    }
    prep.close(&pre, b);
    unsafe { pre.list.EndQuery(&c.heap, D3D12_QUERY_TYPE_TIMESTAMP, 2) };
    unsafe { mid.list.EndQuery(&c.heap, D3D12_QUERY_TYPE_TIMESTAMP, 3) };
    pass::draws_close(&mid, b);
    pass::meshes_close(&after, b);
    c.mark(&after.list, 1);
    read_out(&last.list, t);
    for l in [&pre, &mid, &after, &last] {
        l.close();
    }
    assert_eq!(gpu.log_messages(), None, "the debug layer found an error");
    gpu.execute(&[&pre, &mid, &after, &last]);
    picture(t)
}
