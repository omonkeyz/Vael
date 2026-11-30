use super::host::Host;
use super::testkit::{probe_ps, program, synth};
use super::{HostShader, MeshForm, translate, translate_form};
use crate::dxbc::{Container, FourCC};
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

const SIZE: u32 = 64;

fn buffer(host: &Host, size: u64, heap: D3D12_HEAP_TYPE, state: D3D12_RESOURCE_STATES, uav: bool) -> ID3D12Resource {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(256),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: if uav { D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS } else { D3D12_RESOURCE_FLAG_NONE },
        ..Default::default()
    };
    let mut out: Option<ID3D12Resource> = None;
    unsafe {
        host.device
            .CreateCommittedResource(&D3D12_HEAP_PROPERTIES { Type: heap, ..Default::default() }, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut out)
            .unwrap();
    }
    out.unwrap()
}

fn transition(list: &ID3D12GraphicsCommandList, r: &ID3D12Resource, from: D3D12_RESOURCE_STATES, to: D3D12_RESOURCE_STATES) {
    let b = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: unsafe { std::mem::transmute_copy(r) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: from,
                StateAfter: to,
            }),
        },
    };
    unsafe { list.ResourceBarrier(&[b]) };
}

struct Run<'a> {
    host: &'a Host,
    queue: ID3D12CommandQueue,
    alloc: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    done: u64,
}

impl Run<'_> {
    fn new(host: &Host) -> Run<'_> {
        unsafe {
            let queue: ID3D12CommandQueue = host
                .device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
                .unwrap();
            let alloc: ID3D12CommandAllocator = host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let list: ID3D12GraphicsCommandList = host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap();
            list.Close().unwrap();
            let fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            Run { host, queue, alloc, list, fence, done: 0 }
        }
    }

    fn submit(&mut self, record: impl FnOnce(&ID3D12GraphicsCommandList)) {
        unsafe {
            self.alloc.Reset().unwrap();
            self.list.Reset(&self.alloc, None).unwrap();
            record(&self.list);
            self.list.Close().unwrap();
            self.queue.ExecuteCommandLists(&[Some(self.list.cast::<ID3D12CommandList>().unwrap())]);
            self.done += 1;
            self.queue.Signal(&self.fence, self.done).unwrap();
            while self.fence.GetCompletedValue() < self.done {
                if let Err(e) = self.host.device.GetDeviceRemovedReason() {
                    panic!("device removed: {e}");
                }
                std::thread::yield_now();
            }
        }
    }

    fn picture(&mut self, draw: impl FnOnce(&ID3D12GraphicsCommandList)) -> Vec<u32> {
        let host = self.host;
        unsafe {
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: u64::from(SIZE),
                Height: SIZE,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: DXGI_FORMAT_R32G32B32A32_UINT,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                ..Default::default()
            };
            let mut target: Option<ID3D12Resource> = None;
            host.device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    &desc,
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                    None,
                    &mut target,
                )
                .unwrap();
            let target = target.unwrap();
            let rtvs: ID3D12DescriptorHeap = host
                .device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV, NumDescriptors: 1, ..Default::default() })
                .unwrap();
            let rtv = rtvs.GetCPUDescriptorHandleForHeapStart();
            host.device.CreateRenderTargetView(&target, None, rtv);
            let pitch = SIZE * 16;
            let back = buffer(host, u64::from(pitch * SIZE), D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST, false);
            self.submit(|list| {
                list.OMSetRenderTargets(1, Some(&rtv), false, None);
                list.ClearRenderTargetView(rtv, &[0.0; 4], None);
                list.RSSetViewports(&[D3D12_VIEWPORT { Width: SIZE as f32, Height: SIZE as f32, MaxDepth: 1.0, ..Default::default() }]);
                list.RSSetScissorRects(&[windows::Win32::Foundation::RECT { right: SIZE as i32, bottom: SIZE as i32, ..Default::default() }]);
                draw(list);
                transition(list, &target, D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE);
                let dst = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&back),
                    Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                        PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                            Offset: 0,
                            Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: DXGI_FORMAT_R32G32B32A32_UINT, Width: SIZE, Height: SIZE, Depth: 1, RowPitch: pitch },
                        },
                    },
                };
                let src = D3D12_TEXTURE_COPY_LOCATION {
                    pResource: std::mem::transmute_copy(&target),
                    Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                    Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                };
                list.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
            });
            let mut p = std::ptr::null_mut();
            back.Map(0, None, Some(&mut p)).unwrap();
            let out = std::slice::from_raw_parts(p.cast::<u32>(), (SIZE * SIZE * 4) as usize).to_vec();
            back.Unmap(0, None);
            out
        }
    }
}

fn upload(host: &Host, words: &[u32]) -> ID3D12Resource {
    let r = buffer(host, (words.len() * 4) as u64, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_STATE_GENERIC_READ, false);
    unsafe {
        let mut p = std::ptr::null_mut();
        r.Map(0, None, Some(&mut p)).unwrap();
        std::ptr::copy_nonoverlapping(words.as_ptr(), p.cast::<u32>(), words.len());
        r.Unmap(0, None);
    }
    r
}

fn compare(host: &Host, words: &[u32], threads: u32, max_vertices: u32, max_primitives: u32, groups: [u32; 3]) -> (usize, usize) {
    let ps = probe_ps();
    let (ms, _) = synth(words, threads, max_vertices, max_primitives, MeshForm::Mesh).expect("mesh form");
    let (vs, vinfo) = synth(words, threads, max_vertices, max_primitives, MeshForm::Vertex).expect("vertex form");
    let (cs, info) = synth(words, threads, max_vertices, max_primitives, MeshForm::Index).expect("index form");
    let (info, vinfo) = (info.expect("index info"), vinfo.expect("vertex info"));
    assert_eq!(info, vinfo);
    assert_eq!(info.counts, 1);
    let mesh_root = host.root_signature_for(&[(&ms, D3D12_SHADER_VISIBILITY_MESH), (&ps, D3D12_SHADER_VISIBILITY_PIXEL)]).unwrap();
    let mesh_pso = host.mesh_pipeline_with(&mesh_root, &ms.dxil, &ps.dxil).unwrap();
    let vs_root = host.root_signature_for(&[(&vs, D3D12_SHADER_VISIBILITY_VERTEX), (&ps, D3D12_SHADER_VISIBILITY_PIXEL)]).unwrap();
    let vs_pso = host.pipeline_with(&vs_root, &vs.dxil, &ps.dxil).unwrap();
    let cs_root = host.root_signature_for(&[(&cs, D3D12_SHADER_VISIBILITY_ALL)]).unwrap();
    let cs_pso = host.compute_pipeline_with(&cs_root, &cs.dxil).unwrap();
    let mut run = Run::new(host);
    let [x, y, z] = groups;
    let all = x * y * z;
    let indices = 3 + all * info.prims * 3;
    let waves = threads.div_ceil(32);
    let side_words = (x * waves * info.counts.max(1)).max(4);
    let job = upload(host, &[3, 0, x, y]);
    let index = buffer(host, u64::from(indices * 4), D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, true);
    let side = buffer(host, u64::from(side_words * 4), D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, true);
    let a = run.picture(|list| unsafe {
        let list6: ID3D12GraphicsCommandList6 = list.cast().unwrap();
        list.SetGraphicsRootSignature(&mesh_root);
        list.SetPipelineState(&mesh_pso);
        list.SetGraphicsRoot32BitConstant(0, 0, 0);
        list.SetGraphicsRoot32BitConstant(1, 0, 0);
        list6.DispatchMesh(x, y, z);
    });
    let mut views: Vec<(u8, u8)> = cs.root_srvs.iter().map(|&s| (s, 1)).chain(cs.root_uavs.iter().map(|&s| (s, 2))).collect();
    views.sort_unstable();
    let mut vviews: Vec<u8> = vs.root_srvs.clone();
    vviews.sort_unstable();
    let stale: Vec<u32> = (0..indices).map(|w| (w * 7 + 1) % (all * threads)).collect();
    let stale = upload(host, &stale);
    run.submit(|list| unsafe {
        transition(list, &index, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_DEST);
        list.CopyBufferRegion(&index, 0, &stale, 0, u64::from(indices * 4));
        transition(list, &index, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        list.SetComputeRootSignature(&cs_root);
        list.SetPipelineState(&cs_pso);
        list.SetComputeRoot32BitConstant(0, 0, 0);
        for (n, &(slot, _)) in views.iter().enumerate() {
            let p = 1 + n as u32;
            match slot {
                super::SLOT_FORM_JOB => list.SetComputeRootShaderResourceView(p, job.GetGPUVirtualAddress()),
                super::SLOT_FORM_INDEX => list.SetComputeRootUnorderedAccessView(p, index.GetGPUVirtualAddress()),
                super::SLOT_FORM_SIDE => list.SetComputeRootUnorderedAccessView(p, side.GetGPUVirtualAddress()),
                _ => panic!("slot {slot}"),
            }
        }
        list.Dispatch(x, y, z);
        transition(list, &index, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_INDEX_BUFFER);
        transition(list, &side, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
    });
    let b = run.picture(|list| unsafe {
        list.SetGraphicsRootSignature(&vs_root);
        list.SetPipelineState(&vs_pso);
        list.SetGraphicsRoot32BitConstant(0, 0, 0);
        list.SetGraphicsRoot32BitConstant(1, 0, 0);
        for (n, &slot) in vviews.iter().enumerate() {
            let p = 2 + n as u32;
            match slot {
                super::SLOT_FORM_JOB => list.SetGraphicsRootShaderResourceView(p, job.GetGPUVirtualAddress()),
                super::SLOT_FORM_SIDE => list.SetGraphicsRootShaderResourceView(p, side.GetGPUVirtualAddress()),
                _ => panic!("slot {slot}"),
            }
        }
        list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        list.IASetIndexBuffer(Some(&D3D12_INDEX_BUFFER_VIEW {
            BufferLocation: index.GetGPUVirtualAddress(),
            SizeInBytes: indices * 4,
            Format: DXGI_FORMAT_R32_UINT,
        }));
        list.DrawIndexedInstanced(all * info.prims * 3, 1, 3, 0, 0);
    });
    let lit = a.chunks(4).filter(|p| p[3] != 0).count();
    let differ = a.chunks(4).zip(b.chunks(4)).filter(|(p, q)| p != q).count();
    if differ > 0 {
        let at = a.chunks(4).zip(b.chunks(4)).position(|(p, q)| p != q).unwrap();
        eprintln!("first difference at pixel {at}: mesh {:?} vertex {:?}", &a[at * 4..at * 4 + 4], &b[at * 4..at * 4 + 4]);
    }
    (lit, differ)
}

#[test]
fn vertex_and_index_forms_draw_the_mesh_forms_picture() {
    let Ok(host) = Host::new(false) else {
        eprintln!("no host GPU; skipped");
        return;
    };
    let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS7::default();
    let ok = unsafe { host.device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS7, (&raw mut options).cast(), size_of_val(&options) as u32) }.is_ok();
    if !ok || options.MeshShaderTier == D3D12_MESH_SHADER_TIER_NOT_SUPPORTED {
        eprintln!("no mesh shaders; skipped");
        return;
    }
    let cases: [(&str, Vec<u32>, u32, u32, u32, [u32; 3]); 6] = [
        ("counts below the lanes", program(8, false), 32, 32, 32, [6, 1, 1]),
        ("counts and culled odd lanes", program(8, true), 32, 32, 32, [6, 1, 1]),
        ("every lane", program(40, false), 32, 32, 32, [4, 1, 1]),
        ("primitives past the lanes", program(8, false), 32, 32, 64, [5, 1, 1]),
        ("vertices past the lanes", program(12, true), 32, 64, 64, [3, 1, 1]),
        ("groups in y and z", program(8, true), 32, 32, 32, [3, 2, 2]),
    ];
    for (name, words, threads, verts, prims, groups) in cases {
        let (lit, differ) = compare(&host, &words, threads, verts, prims, groups);
        eprintln!("{name}: {lit} pixels lit, {differ} differ");
        assert!(lit > 40, "{name}: only {lit} pixels lit");
        assert_eq!(differ, 0, "{name}: {differ} pixels differ");
    }
}

fn real_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("VAEL_FORM_DIR").map(std::path::PathBuf::from)
}

#[test]
#[ignore]
fn real_mesh_programs_have_both_forms() {
    let Some(dir) = real_dir() else {
        eprintln!("VAEL_FORM_DIR not set; skipped");
        return;
    };
    let mut validator = super::validator::Validator::load(super::validator::Validator::default_path().as_deref()).ok();
    let mut names: Vec<_> = std::fs::read_dir(&dir).expect("dir").flatten().map(|e| e.path()).collect();
    names.sort();
    for path in names {
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if !name.starts_with("MS") || !name.ends_with(".cdxil") {
            continue;
        }
        let bytes = std::fs::read(&path).expect("read");
        let mesh = translate(&bytes).expect("mesh form");
        for form in [MeshForm::Vertex, MeshForm::Index] {
            match translate_form(&bytes, form) {
                Ok((s, info)) => {
                    let checked = validator.as_mut().map(|v| v.validate(&mut s.dxil.clone()));
                    let same = s.user_data == mesh.user_data && s.samplers == mesh.samplers && s.root_cbvs == mesh.root_cbvs;
                    eprintln!("{name} {form:?}: {info:?} {} bytes, same bindings {same}, validator {checked:?}", s.dxil.len());
                    eprintln!("  cbvs {:?} srvs {:?} uavs {:?} user {} samplers {} views {:?}", s.root_cbvs, s.root_srvs, s.root_uavs, s.user_data_dwords(), s.static_samplers.len(), s.root_indexed_views);
                }
                Err(e) => eprintln!("{name} {form:?}: {e}"),
            }
        }
    }
}

#[test]
#[ignore]
fn real_foliage_bindings() {
    let Some(dir) = real_dir() else {
        return;
    };
    for path in std::fs::read_dir(&dir).expect("dir").flatten().map(|e| e.path()) {
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if !name.starts_with("MS") || !name.ends_with(".cdxil") {
            continue;
        }
        let bytes = std::fs::read(&path).expect("read");
        let c = Container::parse(&bytes).expect("container");
        let part = c.part(FourCC::DXIL).or(c.part(FourCC::ACCC)).expect("part");
        let native = crate::native_programs(part.data).expect("programs");
        let mesh = translate(&bytes).expect("mesh");
        eprintln!("{name}");
        for p in &native {
            eprintln!("  {:?} used {:?}", p.stage, p.used);
        }
        eprintln!("  user {:?}", mesh.user_data);
        if let Some(out) = std::env::var_os("VAEL_FORM_OUT") {
            let out = std::path::PathBuf::from(out);
            std::fs::create_dir_all(&out).expect("out");
            std::fs::write(out.join(format!("{name}.mesh.dxil")), &mesh.dxil).expect("write");
            for form in [MeshForm::Vertex, MeshForm::Index] {
                if let Ok((s, _)) = translate_form(&bytes, form) {
                    std::fs::write(out.join(format!("{name}.{form:?}.dxil")), &s.dxil).expect("write");
                }
            }
        }
    }
}

fn default_buffer(host: &Host, run: &mut Run<'_>, words: &[u32]) -> ID3D12Resource {
    let up = upload(host, words);
    let r = buffer(host, (words.len() * 4) as u64, D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_COPY_DEST, false);
    run.submit(|list| unsafe {
        list.CopyBufferRegion(&r, 0, &up, 0, (words.len() * 4) as u64);
        transition(list, &r, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE);
    });
    r
}

fn texture(host: &Host, dimension: D3D12_RESOURCE_DIMENSION) -> ID3D12Resource {
    let (h, d) = match dimension {
        D3D12_RESOURCE_DIMENSION_TEXTURE1D => (1, 1),
        D3D12_RESOURCE_DIMENSION_TEXTURE2D => (8, 1),
        _ => (8, 8),
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: dimension,
        Width: 8,
        Height: h,
        DepthOrArraySize: d,
        MipLevels: 1,
        Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        ..Default::default()
    };
    let mut out: Option<ID3D12Resource> = None;
    unsafe {
        host.device
            .CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE,
                None,
                &mut out,
            )
            .unwrap();
    }
    out.unwrap()
}

struct Heaps {
    views: ID3D12DescriptorHeap,
    samplers: ID3D12DescriptorHeap,
    _keep: Vec<ID3D12Resource>,
}

fn heaps(host: &Host, map: &[(u32, u32)], data: &ID3D12Resource, data_bytes: u64) -> Heaps {
    const VIEWS: u32 = 8192;
    const SAMPLERS: u32 = 2048;
    unsafe {
        let dev = &host.device;
        let views: ID3D12DescriptorHeap = dev
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: VIEWS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .unwrap();
        let samplers: ID3D12DescriptorHeap = dev
            .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER,
                NumDescriptors: SAMPLERS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
            .unwrap();
        let step = dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
        let sstep = dev.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER) as usize;
        let base = views.GetCPUDescriptorHandleForHeapStart();
        let sbase = samplers.GetCPUDescriptorHandleForHeapStart();
        let t1 = texture(host, D3D12_RESOURCE_DIMENSION_TEXTURE1D);
        let t2 = texture(host, D3D12_RESOURCE_DIMENSION_TEXTURE2D);
        let t3 = texture(host, D3D12_RESOURCE_DIMENSION_TEXTURE3D);
        let at = |n: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: base.ptr + n as usize * step };
        let tex = |n: u32, r: &ID3D12Resource, dim: D3D12_SRV_DIMENSION| {
            let mut d = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                ViewDimension: dim,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                ..Default::default()
            };
            match dim {
                D3D12_SRV_DIMENSION_TEXTURE1D => d.Anonymous.Texture1D.MipLevels = 1,
                D3D12_SRV_DIMENSION_TEXTURE2D => d.Anonymous.Texture2D.MipLevels = 1,
                _ => d.Anonymous.Texture3D.MipLevels = 1,
            }
            dev.CreateShaderResourceView(r, Some(&d), at(n));
        };
        for n in 0..VIEWS {
            tex(n, &t2, D3D12_SRV_DIMENSION_TEXTURE2D);
        }
        for &(n, kind) in map {
            match kind {
                1 => tex(n, &t1, D3D12_SRV_DIMENSION_TEXTURE1D),
                2 => tex(n, &t2, D3D12_SRV_DIMENSION_TEXTURE2D),
                4 => tex(n, &t3, D3D12_SRV_DIMENSION_TEXTURE3D),
                10 => {
                    let mut d = D3D12_SHADER_RESOURCE_VIEW_DESC {
                        Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                        ..Default::default()
                    };
                    d.Anonymous.Buffer.NumElements = (data_bytes / 16) as u32;
                    dev.CreateShaderResourceView(data, Some(&d), at(n));
                }
                11 => {
                    let mut d = D3D12_SHADER_RESOURCE_VIEW_DESC {
                        Format: DXGI_FORMAT_R32_TYPELESS,
                        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                        ..Default::default()
                    };
                    d.Anonymous.Buffer.NumElements = (data_bytes / 4) as u32;
                    d.Anonymous.Buffer.Flags = D3D12_BUFFER_SRV_FLAG_RAW;
                    dev.CreateShaderResourceView(data, Some(&d), at(n));
                }
                13 => {
                    let d = D3D12_CONSTANT_BUFFER_VIEW_DESC { BufferLocation: data.GetGPUVirtualAddress(), SizeInBytes: 65536 };
                    dev.CreateConstantBufferView(Some(&d), at(n));
                }
                k => panic!("kind {k}"),
            }
        }
        let s = D3D12_SAMPLER_DESC {
            Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D12_TEXTURE_ADDRESS_MODE_WRAP,
            AddressV: D3D12_TEXTURE_ADDRESS_MODE_WRAP,
            AddressW: D3D12_TEXTURE_ADDRESS_MODE_WRAP,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        for n in 0..SAMPLERS {
            dev.CreateSampler(&s, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: sbase.ptr + n as usize * sstep });
        }
        Heaps { views, samplers, _keep: vec![t1, t2, t3] }
    }
}

fn root_views(list: &ID3D12GraphicsCommandList, compute: bool, first: u32, slots: &[(u8, u8)], bind: &dyn Fn(u8) -> u64) {
    for (n, &(slot, kind)) in slots.iter().enumerate() {
        let p = first + n as u32;
        let at = bind(slot);
        unsafe {
            match (compute, kind) {
                (false, 1) => list.SetGraphicsRootShaderResourceView(p, at),
                (false, _) => list.SetGraphicsRootUnorderedAccessView(p, at),
                (true, 1) => list.SetComputeRootShaderResourceView(p, at),
                (true, _) => list.SetComputeRootUnorderedAccessView(p, at),
            }
        }
    }
}

fn view_slots(s: &HostShader) -> Vec<(u8, u8)> {
    let mut v: Vec<(u8, u8)> = s.root_srvs.iter().map(|&r| (r, 1)).chain(s.root_uavs.iter().map(|&r| (r, 2))).collect();
    v.sort_unstable();
    v
}

fn query_heap(host: &Host, kind: D3D12_QUERY_HEAP_TYPE, count: u32) -> ID3D12QueryHeap {
    let mut q: Option<ID3D12QueryHeap> = None;
    unsafe { host.device.CreateQueryHeap(&D3D12_QUERY_HEAP_DESC { Type: kind, Count: count, NodeMask: 0 }, &mut q).unwrap() };
    q.unwrap()
}

fn read_back(r: &ID3D12Resource, n: usize) -> Vec<u64> {
    unsafe {
        let mut p = std::ptr::null_mut();
        r.Map(0, None, Some(&mut p)).unwrap();
        let v = std::slice::from_raw_parts(p.cast::<u64>(), n).to_vec();
        r.Unmap(0, None);
        v
    }
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

#[test]
#[ignore]
fn real_mesh_programs_time_and_draw_alike() {
    let (Some(dir), Some(maps)) = (real_dir(), std::env::var_os("VAEL_FORM_MAPS")) else {
        eprintln!("VAEL_FORM_DIR or VAEL_FORM_MAPS not set; skipped");
        return;
    };
    let maps = std::path::PathBuf::from(maps);
    let host = Host::new(false).expect("host");
    let groups: u32 = std::env::var("VAEL_FORM_GROUPS").ok().and_then(|v| v.parse().ok()).unwrap_or(2048);
    let only = std::env::var("VAEL_FORM_ONLY").unwrap_or_default();
    let repeats: u32 = 8;
    let mut names: Vec<_> = std::fs::read_dir(&dir).expect("dir").flatten().map(|e| e.path()).collect();
    names.sort();
    let fills: [(&str, fn(usize) -> u32); 6] = [
        ("half", |_| 0x3F00_0000),
        ("ramp", |i| i as u32),
        ("small", |i| (i as u32 % 97) * 4),
        ("ramp-float", |i| ((i % 4096) as f32 / 4096.0).to_bits()),
        ("ones", |_| 1),
        ("full", |_| 128),
    ];
    let fills: Vec<_> = match std::env::var("VAEL_FORM_FILL") {
        Ok(f) => fills.into_iter().filter(|(n, _)| *n == f).collect(),
        Err(_) => fills.to_vec(),
    };
    for path in names {
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let stem = name.trim_end_matches(".cdxil").to_string();
        let map_path = maps.join(format!("{stem}.heap"));
        if !name.starts_with("MS") || !map_path.exists() || !stem.contains(&only) {
            continue;
        }
        let map: Vec<(u32, u32)> = std::fs::read_to_string(&map_path)
            .expect("map")
            .lines()
            .filter_map(|l| {
                let mut w = l.split_whitespace();
                (w.next()? == "v").then_some(())?;
                Some((w.next()?.parse().ok()?, w.next()?.parse().ok()?))
            })
            .collect();
        let bytes = std::fs::read(&path).expect("read");
        let ms = translate(&bytes).expect("mesh form");
        let (vs, vinfo) = translate_form(&bytes, MeshForm::Vertex).expect("vertex form");
        let (cs, info) = translate_form(&bytes, MeshForm::Index).expect("index form");
        assert_eq!(info, vinfo);
        let ps = super::host::stub_ps();
        let mesh_root = host.root_signature_for(&[(&ms, D3D12_SHADER_VISIBILITY_MESH), (&ps, D3D12_SHADER_VISIBILITY_PIXEL)]).unwrap();
        let mesh_pso = host.mesh_pipeline_with(&mesh_root, &ms.dxil, &ps.dxil).unwrap();
        let vs_root = host.root_signature_for(&[(&vs, D3D12_SHADER_VISIBILITY_VERTEX), (&ps, D3D12_SHADER_VISIBILITY_PIXEL)]).unwrap();
        let vs_pso = host.pipeline_with(&vs_root, &vs.dxil, &ps.dxil).unwrap();
        let cs_root = host.root_signature_for(&[(&cs, D3D12_SHADER_VISIBILITY_ALL)]).unwrap();
        let cs_pso = host.compute_pipeline_with(&cs_root, &cs.dxil).unwrap();
        let mut user = vec![0u32; ms.user_data_dwords() as usize];
        for (i, v) in [(8usize, 0u32), (9, 65536), (10, 131072), (13, 196608)] {
            if let Some(u) = user.get_mut(i) {
                *u = v;
            }
        }
        let mut run = Run::new(&host);
        let data_bytes: u64 = 16 << 20;
        let x = groups;
        let indices = 3 + x * info.prims * 3;
        let waves = info.threads.div_ceil(32);
        let side_words = (x * waves * info.counts.max(1)).max(4);
        let job = upload(&host, &[3, 0, x, 1]);
        let index = buffer(&host, u64::from(indices * 4), D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, true);
        let side = buffer(&host, u64::from(side_words * 4), D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, true);
        let freq = unsafe { run.queue.GetTimestampFrequency().unwrap() } as f64;
        let times = buffer(&host, 64 * 8, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST, false);
        let one = size_of::<D3D12_QUERY_DATA_PIPELINE_STATISTICS1>();
        let stats = buffer(&host, (one * 4) as u64, D3D12_HEAP_TYPE_READBACK, D3D12_RESOURCE_STATE_COPY_DEST, false);
        let tq = query_heap(&host, D3D12_QUERY_HEAP_TYPE_TIMESTAMP, 64);
        let sq = query_heap(&host, D3D12_QUERY_HEAP_TYPE_PIPELINE_STATISTICS1, 4);
        for &(fill_name, fill) in &fills {
            let words: Vec<u32> = (0..(data_bytes / 4) as usize).map(fill).collect();
            let data = default_buffer(&host, &mut run, &words);
            let h = heaps(&host, &map, &data, data_bytes);
            let bind = |slot: u8| match slot {
                super::SLOT_FORM_JOB => unsafe { job.GetGPUVirtualAddress() },
                super::SLOT_FORM_INDEX => unsafe { index.GetGPUVirtualAddress() },
                super::SLOT_FORM_SIDE => unsafe { side.GetGPUVirtualAddress() },
                _ => unsafe { data.GetGPUVirtualAddress() },
            };
            let set_heaps = |list: &ID3D12GraphicsCommandList| unsafe {
                list.SetDescriptorHeaps(&[Some(h.views.clone()), Some(h.samplers.clone())]);
            };
            let mesh_draw = |list: &ID3D12GraphicsCommandList| unsafe {
                let list6: ID3D12GraphicsCommandList6 = list.cast().unwrap();
                list.SetGraphicsRootSignature(&mesh_root);
                list.SetPipelineState(&mesh_pso);
                list.SetGraphicsRoot32BitConstants(0, user.len() as u32, user.as_ptr().cast(), 0);
                list.SetGraphicsRoot32BitConstant(1, 0, 0);
                root_views(list, false, 2, &view_slots(&ms), &bind);
                list6.DispatchMesh(x, 1, 1);
            };
            let index_pass = |list: &ID3D12GraphicsCommandList| unsafe {
                list.SetComputeRootSignature(&cs_root);
                list.SetPipelineState(&cs_pso);
                list.SetComputeRoot32BitConstants(0, user.len() as u32, user.as_ptr().cast(), 0);
                root_views(list, true, 1, &view_slots(&cs), &bind);
                list.Dispatch(x, 1, 1);
            };
            let vertex_draw = |list: &ID3D12GraphicsCommandList| unsafe {
                list.SetGraphicsRootSignature(&vs_root);
                list.SetPipelineState(&vs_pso);
                list.SetGraphicsRoot32BitConstants(0, user.len() as u32, user.as_ptr().cast(), 0);
                list.SetGraphicsRoot32BitConstant(1, 0, 0);
                root_views(list, false, 2, &view_slots(&vs), &bind);
                list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                list.IASetIndexBuffer(Some(&D3D12_INDEX_BUFFER_VIEW {
                    BufferLocation: index.GetGPUVirtualAddress(),
                    SizeInBytes: indices * 4,
                    Format: DXGI_FORMAT_R32_UINT,
                }));
                list.DrawIndexedInstanced(x * info.prims * 3, 1, 3, 0, 0);
            };
            let to_draw = |list: &ID3D12GraphicsCommandList| {
                transition(list, &index, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_INDEX_BUFFER);
                transition(list, &side, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE);
            };
            let to_write = |list: &ID3D12GraphicsCommandList| {
                transition(list, &index, D3D12_RESOURCE_STATE_INDEX_BUFFER, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
                transition(list, &side, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
            };
            let a = run.picture(|list| unsafe {
                set_heaps(list);
                list.BeginQuery(&sq, D3D12_QUERY_TYPE_PIPELINE_STATISTICS1, 0);
                mesh_draw(list);
                list.EndQuery(&sq, D3D12_QUERY_TYPE_PIPELINE_STATISTICS1, 0);
            });
            let b = run.picture(|list| unsafe {
                set_heaps(list);
                list.BeginQuery(&sq, D3D12_QUERY_TYPE_PIPELINE_STATISTICS1, 1);
                index_pass(list);
                list.EndQuery(&sq, D3D12_QUERY_TYPE_PIPELINE_STATISTICS1, 1);
                to_draw(list);
                list.BeginQuery(&sq, D3D12_QUERY_TYPE_PIPELINE_STATISTICS1, 2);
                vertex_draw(list);
                list.EndQuery(&sq, D3D12_QUERY_TYPE_PIPELINE_STATISTICS1, 2);
                to_write(list);
                list.ResolveQueryData(&sq, D3D12_QUERY_TYPE_PIPELINE_STATISTICS1, 0, 3, &stats, 0);
            });
            let _ = run.picture(|list| unsafe {
                set_heaps(list);
                let mut q = 0;
                for _ in 0..repeats {
                    list.EndQuery(&tq, D3D12_QUERY_TYPE_TIMESTAMP, q);
                    mesh_draw(list);
                    list.EndQuery(&tq, D3D12_QUERY_TYPE_TIMESTAMP, q + 1);
                    index_pass(list);
                    to_draw(list);
                    list.EndQuery(&tq, D3D12_QUERY_TYPE_TIMESTAMP, q + 2);
                    vertex_draw(list);
                    list.EndQuery(&tq, D3D12_QUERY_TYPE_TIMESTAMP, q + 3);
                    to_write(list);
                    q += 4;
                }
                list.ResolveQueryData(&tq, D3D12_QUERY_TYPE_TIMESTAMP, 0, q, &times, 0);
            });
            let t = read_back(&times, (repeats * 4) as usize);
            let mut parts = [Vec::new(), Vec::new(), Vec::new()];
            for r in t.chunks(4) {
                for (k, part) in parts.iter_mut().enumerate() {
                    part.push((r[k + 1] - r[k]) as f64 / freq * 1e3);
                }
            }
            let [m, ix, vx] = parts.map(median);
            let st = read_back(&stats, one / 8 * 3);
            let get = |q: usize| unsafe { std::ptr::read_unaligned(st.as_ptr().add(q * one / 8).cast::<D3D12_QUERY_DATA_PIPELINE_STATISTICS1>()) };
            let (s0, s1, s2) = (get(0), get(1), get(2));
            let lit = a.chunks(4).filter(|p| p.iter().any(|&w| w != 0)).count();
            let differ = a.chunks(4).zip(b.chunks(4)).filter(|(p, q)| p != q).count();
            eprintln!(
                "{stem} fill {fill_name}: {x} groups; mesh {m:.3} ms, index pass {ix:.3} ms + vertex draw {vx:.3} ms = {:.3} ms ({:.2}x); mesh invocations {} prims {} clipped-in {}; index threads {}; vertex invocations {} prims {} clipped-in {}; lit {lit} differ {differ}",
                ix + vx,
                (ix + vx) / m,
                s0.MSInvocations,
                s0.MSPrimitives,
                s0.CPrimitives,
                s1.CSInvocations,
                s2.VSInvocations,
                s2.IAPrimitives,
                s2.CPrimitives,
            );
            assert_eq!(differ, 0, "{stem} fill {fill_name}");
        }
    }
}

#[test]
#[ignore]
fn grid_forms_out() {
    let Some(out) = std::env::var_os("VAEL_FORM_OUT") else {
        return;
    };
    let out = std::path::PathBuf::from(out);
    std::fs::create_dir_all(&out).expect("out");
    let words = super::testkit::program_with(200, false, 9, 64);
    for form in [MeshForm::Mesh, MeshForm::Vertex, MeshForm::Index] {
        let (s, _) = super::testkit::synth_with(&words, 128, 128, 128, form, 9).expect("form");
        std::fs::write(out.join(format!("grid.{form:?}.dxil")), &s.dxil).expect("write");
    }
}
