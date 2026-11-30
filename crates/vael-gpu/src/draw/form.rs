use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_UINT;

use super::{DRAWN, Root, State, TargetKey, argument_copies, batches, host_signature, mesh_kept, mesh_test};
use vael_shader::RootType;
use windows::core::Interface;
use crate::host::HostList;
use crate::indirect::form::{self as pass, Buffers, Prep};
use crate::object::This;
use crate::pipeline::host::{FormPipelines, HostPipeline};
use vael_shader::emit::{SLOT_FORM_INDEX, SLOT_FORM_JOB, SLOT_FORM_SIDE};

pub(crate) static COUNTS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
pub(crate) const REGIONS: usize = 0;
pub(crate) const JOBS: usize = 1;
pub(crate) const FULL: usize = 2;
pub(crate) const REFUSED: usize = 3;
pub(crate) const UNBOUND: usize = 4;
pub(crate) const ROOTS: usize = 5;

const MESH: u32 = 10;
const DISPATCH: u32 = 2;
const INDEXED: u32 = 1;

#[derive(Default)]
struct Cache {
    host_pipeline: usize,
    host_roots: [usize; 2],
    host_heaps: [usize; 2],
    host_heaps_set: bool,
    host_targets: Option<(Vec<TargetKey>, Option<TargetKey>)>,
}

pub(crate) struct Region {
    pub(crate) pre: HostList,
    pub(crate) after: HostList,
    caches: [Cache; 2],
    batch: crate::indirect::batch::Table,
    prep: Prep,
    buffers: Buffers,
    groups: [Option<Run>; 2],
    shapes: [Option<Shape>; 2],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Key {
    pub(crate) pipeline: usize,
    pub(crate) pso: usize,
    pub(crate) values: [u64; 2],
    pub(crate) looks: Option<u64>,
}

pub(crate) struct Run {
    pub(crate) first: u32,
    pub(crate) n: u32,
    pub(crate) key: Key,
    pub(crate) epoch: u64,
    pub(crate) settled: bool,
}

impl Run {
    pub(crate) fn joins(&self, key: &Key, epoch: u64, j: u32) -> bool {
        self.settled && self.key.looks.is_some() && self.key == *key && self.epoch == epoch && self.first + self.n == j
    }
}

pub(crate) fn advance(
    run: &mut Option<Run>,
    key: Key,
    epoch: u64,
    j: u32,
    flush: impl FnOnce(&Run),
    bind: impl FnOnce() -> Option<(u64, u64)>,
) -> (bool, bool) {
    if let Some(r) = run.as_mut()
        && r.joins(&key, epoch, j)
    {
        r.n += 1;
        return (true, true);
    }
    if let Some(r) = run.take() {
        flush(&r);
    }
    match bind() {
        Some((before, after)) => {
            *run = Some(Run { first: j, n: 1, key, epoch: after, settled: before == after });
            (true, false)
        }
        None => (false, false),
    }
}

struct Shape {
    signature: ID3D12CommandSignature,
    at: u64,
    step: u64,
}

static GROUP_COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

fn index_signature(root: &ID3D12RootSignature, param: Option<u32>) -> Option<ID3D12CommandSignature> {
    let Some(param) = param else {
        return host_signature(DISPATCH, pass::GROUP_STEP as u32);
    };
    static MADE: std::sync::Mutex<Vec<(usize, u32, ID3D12RootSignature, ID3D12CommandSignature)>> =
        std::sync::Mutex::new(Vec::new());
    let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
    let at = root.as_raw() as usize;
    if let Some((.., s)) = made.iter().find(|m| m.0 == at && m.1 == param) {
        return Some(s.clone());
    }
    let arguments = [
        D3D12_INDIRECT_ARGUMENT_DESC {
            Type: D3D12_INDIRECT_ARGUMENT_TYPE_SHADER_RESOURCE_VIEW,
            Anonymous: D3D12_INDIRECT_ARGUMENT_DESC_0 {
                ShaderResourceView: D3D12_INDIRECT_ARGUMENT_DESC_0_3 { RootParameterIndex: param },
            },
        },
        D3D12_INDIRECT_ARGUMENT_DESC { Type: D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH, ..Default::default() },
    ];
    let desc = D3D12_COMMAND_SIGNATURE_DESC {
        ByteStride: pass::GROUP_STEP as u32,
        NumArgumentDescs: 2,
        pArgumentDescs: arguments.as_ptr(),
        NodeMask: 0,
    };
    let mut signature: Option<ID3D12CommandSignature> = None;
    let result = unsafe { crate::host::host()?.device.CreateCommandSignature(&desc, root, &mut signature) };
    if let Err(e) = result {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!(error = %e, param, "form index command signature refused"));
        return None;
    }
    let signature = signature?;
    made.push((at, param, root.clone(), signature.clone()));
    Some(signature)
}

fn record_run(shape: Option<&Shape>, run: &Run, list: &HostList, args: &ID3D12Resource) {
    let Some(shape) = shape else {
        return;
    };
    let at = shape.at + u64::from(run.first) * shape.step;
    unsafe { list.list.ExecuteIndirect(&shape.signature, run.n, args, at, None, 0) };
    GROUP_COUNTS[0].fetch_add(1, Ordering::Relaxed);
    GROUP_COUNTS[1].fetch_add(u64::from(run.n), Ordering::Relaxed);
}

pub(crate) struct Ready<'a> {
    p: &'a HostPipeline,
    forms: &'a FormPipelines,
    args: std::sync::Arc<crate::shadow::Shadow>,
    arguments: u64,
}

impl State {
    fn swap_cache(&mut self, c: &mut Cache) {
        std::mem::swap(&mut self.host_pipeline, &mut c.host_pipeline);
        std::mem::swap(&mut self.host_roots, &mut c.host_roots);
        std::mem::swap(&mut self.host_heaps, &mut c.host_heaps);
        std::mem::swap(&mut self.host_heaps_set, &mut c.host_heaps_set);
        std::mem::swap(&mut self.host_targets, &mut c.host_targets);
    }

    pub(crate) fn form_ready<'a>(&self, (kind, max): (u32, u32), counted: bool, arguments: u64) -> Option<Ready<'a>> {
        if kind != MESH || max != 1 || counted || mesh_test() != 0 || batches() == 0 || !pass::available() {
            return None;
        }
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_skipped(self.pipeline as This) {
            return None;
        }
        if crate::pipeline::is_builder(self.pipeline as This) || !mesh_kept(self.pipeline) {
            return None;
        }
        let p = crate::pipeline::host_pipeline(self.pipeline as This)?;
        if p.compute || !p.mesh || p.stages.iter().any(|s| s.translated().stores) {
            return None;
        }
        let forms = p.forms.as_ref()?.get()?.as_ref()?;
        let args = crate::shadow::find_any(arguments, 12)?;
        Some(Ready { p, forms, args, arguments })
    }

    pub(crate) fn form_open(&mut self, draws: &HostList, pre: HostList, after: HostList, ready: &Ready) -> Option<Region> {
        self.batch = None;
        self.window = None;
        if self.form.is_none() {
            self.form = Buffers::take();
        }
        let b = self.form.clone()?;
        let b = &b;
        let merged = pass::merge();
        let (batch, dst) = crate::indirect::open_batch_tail(
            &pre,
            (ready.args.id(), &ready.args.buffer),
            &argument_copies(&ready.args),
            !merged,
        )?;
        let prep = Prep::record(&pre, b, &dst, merged)?;
        let ring = D3D12_INDEX_BUFFER_VIEW {
            BufferLocation: unsafe { b.ring.GetGPUVirtualAddress() },
            SizeInBytes: b.ring_words.saturating_mul(4),
            Format: DXGI_FORMAT_R32_UINT,
        };
        pass::meshes_open(&after, b);
        pass::draws_open(draws, b);
        unsafe {
            draws.list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            draws.list.IASetIndexBuffer(Some(&ring));
        }
        let mut caches: [Cache; 2] = Default::default();
        self.swap_cache(&mut caches[1]);
        self.replay(&after);
        self.swap_cache(&mut caches[1]);
        COUNTS[REGIONS].fetch_add(1, Ordering::Relaxed);
        Some(Region { pre, after, caches, batch, prep, buffers: b.clone(), groups: [None, None], shapes: [None, None] })
    }

    fn looks(&self, p: &HostPipeline, compute: bool) -> Option<u64> {
        let mut h = super::RecordHash::default();
        let mut reach: Vec<(u8, u32)> = Vec::new();
        if p.stages.len() > 1 {
            for stage in &p.stages {
                for group in stage.translated().tables.groups.iter().filter(|g| g.has_cbv) {
                    match reach.iter_mut().find(|r| r.0 == group.slot) {
                        Some(r) => r.1 = r.1.max(group.max_dword),
                        None => reach.push((group.slot, group.max_dword)),
                    }
                }
            }
        }
        for stage in &p.stages {
            for group in &stage.translated().tables.groups {
                let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(group.slot)) else {
                    h.add([u32::from(group.slot), 0, 0]);
                    continue;
                };
                let heap = self.heap_of(table)?;
                if heap.samplers() || (table - heap.start) % 32 != 0 {
                    return None;
                }
                let host = heap.host()?;
                let snapshot = group.needs_snapshot(heap, host.count(), table);
                let mut most = group.max_dword / 8;
                for index in &group.indexed {
                    let constant = self.user_value(compute, index.constant_slot, RootType::Constants, index.constant_dword);
                    most = most.max(index.byte_offset.wrapping_add(constant << index.shift) / 32);
                }
                let own = most.saturating_add(1);
                let wide = reach.iter().find(|r| r.0 == group.slot).map_or(own, |r| own.max(r.1 / 8 + 1));
                let inside = |n: u32| {
                    n >= 1
                        && n <= crate::descriptor::host::DYNAMIC
                        && table.checked_add(u64::from(n - 1) * 32).and_then(|handle| heap.index(handle)).is_some()
                };
                let n = [wide, own].into_iter().find(|&n| inside(n))?;
                h.add([u32::from(group.slot) | u32::from(snapshot) << 8, table as u32, (table >> 32) as u32]);
                h.add([n, host.count(), super::records_hash(table, n) as u32]);
                h.add([(super::records_hash(table, n) >> 32) as u32, 0, 1]);
            }
        }
        Some(h.0)
    }

    fn form_key(&self, p: &HostPipeline, compute: bool, targets: bool) -> Key {
        use std::hash::{Hash, Hasher};
        let looks = self.looks(p, compute).map(|looks| {
            if !targets {
                return looks;
            }
            let mut h = std::collections::hash_map::DefaultHasher::new();
            looks.hash(&mut h);
            self.targets.hash(&mut h);
            self.depth.hash(&mut h);
            self.depth_state.hash(&mut h);
            self.topology.hash(&mut h);
            h.finish()
        });
        Key { pipeline: self.pipeline, pso: p.pso.as_raw() as usize, values: self.bound_values(compute), looks }
    }

    pub(crate) fn form_draw(&mut self, draws: &HostList, r: &mut Region, ready: &Ready) -> Option<()> {
        if pass::grouped_on() {
            let job_param = ready.forms.index_slots.iter().find(|(s, _)| *s == SLOT_FORM_JOB).map(|&(_, param)| param);
            if index_signature(&ready.forms.index.root, job_param).is_some() {
                return self.form_draw_grouped(draws, r, ready);
            }
            r.flush();
        }
        if r.prep.jobs() >= crate::indirect::batch::JOBS {
            COUNTS[FULL].fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let args = &ready.args;
        args.refresh(&r.pre, ready.arguments, 12);
        let Some(place) = r.batch.place(args.id(), args.offset(ready.arguments), MESH) else {
            COUNTS[FULL].fetch_add(1, Ordering::Relaxed);
            return None;
        };
        let j = r.prep.add(place, ready.forms.info)?;
        let (Some(dispatch), Some(indexed), Some(mesh)) =
            (host_signature(DISPATCH, 12), host_signature(INDEXED, 20), host_signature(MESH, 12))
        else {
            return Some(());
        };
        let b = self.form.as_ref()?;
        let (argbuf, side, ring) = (b.args.clone(), unsafe { b.side.GetGPUVirtualAddress() }, unsafe {
            b.ring.GetGPUVirtualAddress()
        });
        let slot = u64::from(j) * pass::SLOT;
        let job = b.args_gpu() + slot + pass::JOB_AT;
        std::mem::swap(&mut self.graphics, &mut self.compute);
        self.swap_cache(&mut r.caches[0]);
        let bound = self.bind(&r.pre, &ready.forms.index, true);
        self.swap_cache(&mut r.caches[0]);
        std::mem::swap(&mut self.graphics, &mut self.compute);
        if bound {
            unsafe {
                let l = &r.pre.list;
                for &(s, param) in &ready.forms.index_slots {
                    match s {
                        SLOT_FORM_JOB => l.SetComputeRootShaderResourceView(param, job),
                        SLOT_FORM_INDEX => l.SetComputeRootUnorderedAccessView(param, ring),
                        SLOT_FORM_SIDE => l.SetComputeRootUnorderedAccessView(param, side),
                        _ => {}
                    }
                }
                l.ExecuteIndirect(&dispatch, 1, &argbuf, slot + pass::DISPATCH_AT, None, 0);
            }
        } else {
            COUNTS[UNBOUND].fetch_add(1, Ordering::Relaxed);
        }
        let root = self.host_roots[0];
        if bound && self.bind(draws, &ready.forms.vertex, false) {
            if self.host_roots[0] != root {
                COUNTS[ROOTS].fetch_add(1, Ordering::Relaxed);
            }
            self.target_states(draws);
            unsafe {
                let l = &draws.list;
                for &(s, param) in &ready.forms.vertex_slots {
                    match s {
                        SLOT_FORM_JOB => l.SetGraphicsRootShaderResourceView(param, job),
                        SLOT_FORM_SIDE => l.SetGraphicsRootShaderResourceView(param, side),
                        _ => {}
                    }
                }
                l.ExecuteIndirect(&indexed, 1, &argbuf, slot + pass::DRAW_AT, None, 0);
            }
        }
        self.swap_cache(&mut r.caches[1]);
        if self.prepare_for(&r.after, false, true) {
            unsafe { r.after.list.ExecuteIndirect(&mesh, 1, &argbuf, slot + pass::MESH_AT, None, 0) };
        }
        self.swap_cache(&mut r.caches[1]);
        self.drew(Some(ready.p));
        DRAWN.fetch_add(1, Ordering::Relaxed);
        COUNTS[JOBS].fetch_add(1, Ordering::Relaxed);
        Some(())
    }
}

impl State {
    fn form_draw_grouped(&mut self, draws: &HostList, r: &mut Region, ready: &Ready) -> Option<()> {
        if r.prep.jobs() >= crate::indirect::batch::JOBS {
            COUNTS[FULL].fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let args = &ready.args;
        args.refresh(&r.pre, ready.arguments, 12);
        let Some(place) = r.batch.place(args.id(), args.offset(ready.arguments), MESH) else {
            COUNTS[FULL].fetch_add(1, Ordering::Relaxed);
            return None;
        };
        let j = r.prep.add(place, ready.forms.info)?;
        let (Some(indexed), Some(mesh)) = (host_signature(INDEXED, 20), host_signature(MESH, pass::SLOT as u32)) else {
            return Some(());
        };
        let job_param = ready.forms.index_slots.iter().find(|(s, _)| *s == SLOT_FORM_JOB).map(|&(_, param)| param);
        let Some(dispatch) = index_signature(&ready.forms.index.root, job_param) else {
            return Some(());
        };
        let b = self.form.as_ref()?;
        let (argbuf, side, ring) = (b.args.clone(), unsafe { b.side.GetGPUVirtualAddress() }, unsafe {
            b.ring.GetGPUVirtualAddress()
        });
        let slot = u64::from(j) * pass::SLOT;
        let job = b.args_gpu() + slot + pass::JOB_AT;
        std::mem::swap(&mut self.graphics, &mut self.compute);
        let key = self.form_key(&ready.forms.index, true, false);
        let mut run = r.groups[0].take();
        let (bound, joined) = {
            let Region { pre, caches, shapes, .. } = &mut *r;
            let shape = shapes[0].take();
            let epoch = pre.epoch();
            let out = advance(
                &mut run,
                key,
                epoch,
                j,
                |old| record_run(shape.as_ref(), old, pre, &argbuf),
                || {
                    self.swap_cache(&mut caches[0]);
                    let before = pre.epoch();
                    let bound = self.bind(pre, &ready.forms.index, true);
                    let after = pre.epoch();
                    self.swap_cache(&mut caches[0]);
                    if !bound {
                        return None;
                    }
                    unsafe {
                        let l = &pre.list;
                        for &(s, param) in &ready.forms.index_slots {
                            match s {
                                SLOT_FORM_INDEX => l.SetComputeRootUnorderedAccessView(param, ring),
                                SLOT_FORM_SIDE => l.SetComputeRootUnorderedAccessView(param, side),
                                _ => {}
                            }
                        }
                    }
                    Some((before, after))
                },
            );
            shapes[0] = match out {
                (true, true) => shape,
                (true, false) => {
                    let at = pass::GROUP_AT + if job_param.is_some() { 0 } else { pass::GROUP_DISPATCH };
                    Some(Shape { signature: dispatch, at, step: pass::GROUP_STEP })
                }
                _ => None,
            };
            out
        };
        r.groups[0] = run;
        if joined {
            GROUP_COUNTS[2].fetch_add(1, Ordering::Relaxed);
        }
        if !bound {
            COUNTS[UNBOUND].fetch_add(1, Ordering::Relaxed);
        }
        std::mem::swap(&mut self.graphics, &mut self.compute);
        let root = self.host_roots[0];
        if bound && self.bind(draws, &ready.forms.vertex, false) {
            if self.host_roots[0] != root {
                COUNTS[ROOTS].fetch_add(1, Ordering::Relaxed);
            }
            self.target_states(draws);
            unsafe {
                let l = &draws.list;
                for &(s, param) in &ready.forms.vertex_slots {
                    match s {
                        SLOT_FORM_JOB => l.SetGraphicsRootShaderResourceView(param, job),
                        SLOT_FORM_SIDE => l.SetGraphicsRootShaderResourceView(param, side),
                        _ => {}
                    }
                }
                l.ExecuteIndirect(&indexed, 1, &argbuf, slot + pass::DRAW_AT, None, 0);
            }
        }
        self.swap_cache(&mut r.caches[1]);
        let key = self.form_key(ready.p, false, true);
        let mut run = r.groups[1].take();
        let (_, joined) = {
            let Region { after, shapes, .. } = &mut *r;
            let shape = shapes[1].take();
            let epoch = after.epoch();
            let out = advance(
                &mut run,
                key,
                epoch,
                j,
                |old| record_run(shape.as_ref(), old, after, &argbuf),
                || {
                    let before = after.epoch();
                    self.prepare_for(after, false, true).then(|| (before, after.epoch()))
                },
            );
            shapes[1] = match out {
                (true, true) => shape,
                (true, false) => Some(Shape { signature: mesh, at: pass::MESH_AT, step: pass::SLOT }),
                _ => None,
            };
            out
        };
        r.groups[1] = run;
        if joined {
            GROUP_COUNTS[3].fetch_add(1, Ordering::Relaxed);
        }
        self.swap_cache(&mut r.caches[1]);
        self.drew(Some(ready.p));
        DRAWN.fetch_add(1, Ordering::Relaxed);
        COUNTS[JOBS].fetch_add(1, Ordering::Relaxed);
        Some(())
    }
}

impl Region {
    fn flush(&mut self) {
        let args = self.buffers.args.clone();
        if let Some(run) = self.groups[0].take() {
            record_run(self.shapes[0].take().as_ref(), &run, &self.pre, &args);
        }
        if let Some(run) = self.groups[1].take() {
            record_run(self.shapes[1].take().as_ref(), &run, &self.after, &args);
        }
    }

    pub(crate) fn close(&mut self, draws: &HostList) {
        self.flush();
        self.prep.close(&self.pre, &self.buffers);
        pass::draws_close(draws, &self.buffers);
        pass::meshes_close(&self.after, &self.buffers);
    }
}

pub(crate) fn line() -> String {
    let n: [u64; 6] = std::array::from_fn(|i| COUNTS[i].swap(0, Ordering::Relaxed));
    let g: [u64; 4] = std::array::from_fn(|i| GROUP_COUNTS[i].swap(0, Ordering::Relaxed));
    let grouped = if pass::grouped_on() {
        format!(
            "; VAEL_FORM_EI_GROUP: {} grouped executions of {} records, {} index passes and {} mesh-after records joined the one before",
            g[0], g[1], g[2], g[3]
        )
    } else {
        String::new()
    };
    format!(
        "mesh draws in vertex form regions: {} regions, {} draws, {} regions closed for a full table or a new argument buffer, {} regions refused, {} index passes not bound, {} vertex root signature changes{grouped}",
        n[REGIONS], n[JOBS], n[FULL], n[REFUSED], n[UNBOUND], n[ROOTS]
    )
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod group_tests {
    use super::{Key, Run, advance};
    use crate::indirect::form as pass;
    use std::cell::RefCell;

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    fn prep_model(table: &[[u32; 4]], records: &[[u32; 3]], ring: u32, sides: u32, base: u64, grouped: bool) -> Vec<u32> {
        let words = if grouped { pass::GROUP_ARGS } else { pass::ARGS } as usize / 4;
        let mut args = vec![0xdead_beefu32; words];
        let (mut icur, mut scur, mut fits) = (3u32, 0u32, true);
        for (j, e) in table.iter().enumerate().take(256) {
            let r = records[e[0] as usize];
            let x = if r[1] >= 1 && r[2] >= 1 { r[0] } else { 0 };
            let w = x.wrapping_mul(e[1]);
            let sb = if e[3] > 0 { (scur + e[3] - 1) / e[3] } else { 0 };
            let send = if e[3] > 0 { (sb + x * e[2]) * e[3] } else { scur };
            fits = fits && icur + w <= ring && send <= sides;
            let ib = icur;
            if fits {
                icur += w;
                scur = send;
            }
            let o = j * 16;
            args[o..o + 3].copy_from_slice(&[if fits { x } else { 0 }, 1, 1]);
            args[o + 3..o + 7].copy_from_slice(&[if fits { w } else { 0 }, 1, ib, 0]);
            args[o + 7] = 0;
            args[o + 8..o + 11].copy_from_slice(&[if fits { 0 } else { x }, 1, 1]);
            args[o + 12..o + 16].copy_from_slice(&[ib, sb, x, 1]);
            if grouped {
                let g = 4096 + j * 8;
                let lo = (base as u32).wrapping_add((j * 64 + 48) as u32);
                let hi = ((base >> 32) as u32).wrapping_add(u32::from(lo < base as u32));
                args[g..g + 2].copy_from_slice(&[lo, hi]);
                args[g + 2..g + 5].copy_from_slice(&[if fits { x } else { 0 }, 1, 1]);
            }
        }
        args
    }

    #[test]
    fn the_grouped_prep_is_the_old_one_with_each_jobs_record_added() {
        let source = pass::grouped_source();
        let rs = pass::SOURCE.lines().nth(1).unwrap();
        assert!(rs.starts_with("#define RS"));
        assert_eq!(source.replacen(pass::GROUPED_RS, rs, 1).replacen(pass::GROUPED_STORES, "", 1), pass::SOURCE);
        assert!(source.contains(&format!("{} + j * {}", pass::GROUP_AT, pass::GROUP_STEP)));
        assert!(source.contains(&format!("o + {}", pass::JOB_AT)));
        assert!(source.contains(&format!("args.Store3(g + {}", pass::GROUP_DISPATCH)));
        assert_eq!(pass::SLOT, 64);
        assert_eq!(pass::GROUP_AT, pass::ARGS);
        assert!(pass::GROUP_DISPATCH + 12 <= pass::GROUP_STEP);
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for round in 0..400 {
            let n = match round {
                0 => 0,
                1 => 256,
                _ => rng.below(257) as usize,
            };
            let records: Vec<[u32; 3]> =
                (0..64).map(|_| [rng.below(40) as u32, rng.below(3) as u32, rng.below(3) as u32]).collect();
            let table: Vec<[u32; 4]> = (0..n)
                .map(|_| [rng.below(64) as u32, 3 * rng.below(20) as u32, rng.below(4) as u32, rng.below(5) as u32])
                .collect();
            let (ring, sides) = (rng.below(4000) as u32 + 3, rng.below(400) as u32);
            let base = (rng.next() & 0xffff_ffff_ff00) | if round % 7 == 0 { 0xffff_ff00 } else { 0 };
            let old = prep_model(&table, &records, ring, sides, base, false);
            let new = prep_model(&table, &records, ring, sides, base, true);
            assert_eq!(&new[..old.len()], &old[..]);
            for j in 0..n {
                let g = (pass::GROUP_AT + j as u64 * pass::GROUP_STEP) as usize / 4;
                let address = u64::from(new[g]) | u64::from(new[g + 1]) << 32;
                assert_eq!(address, base + j as u64 * pass::SLOT + pass::JOB_AT);
                let d = (pass::GROUP_DISPATCH / 4) as usize;
                let slot = (j as u64 * pass::SLOT + pass::DISPATCH_AT) as usize / 4;
                assert_eq!(&new[g + d..g + d + 3], &old[slot..slot + 3]);
            }
        }
    }

    fn key(state: u64) -> Key {
        Key { pipeline: 1, pso: 2, values: [state, 7], looks: Some(state * 31) }
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Cmd {
        Bind(u64, u64),
        Run(u32, u32),
    }

    struct List {
        epoch: u64,
        done: std::collections::HashSet<u64>,
        cmds: Vec<Cmd>,
    }

    impl List {
        fn new() -> List {
            List { epoch: 100, done: Default::default(), cmds: Vec::new() }
        }

        fn bind(&mut self, state: u64) -> Option<(u64, u64)> {
            let before = self.epoch;
            if state == 2 {
                self.epoch += 1;
                self.done.clear();
                return None;
            }
            self.cmds.push(Cmd::Bind(state, before));
            if self.done.insert(state) {
                self.epoch += 1;
            }
            Some((before, self.epoch))
        }

        fn moved(&mut self) {
            self.epoch += 1;
            self.done.clear();
        }

        fn ran(&self) -> Vec<(u64, u64, u32)> {
            let mut bound = None;
            let mut out = Vec::new();
            for &c in &self.cmds {
                match c {
                    Cmd::Bind(s, e) => bound = Some((s, e)),
                    Cmd::Run(first, n) => {
                        let (s, e) = bound.expect("a run after a bind");
                        out.extend((first..first + n).map(|j| (s, e, j)));
                    }
                }
            }
            out
        }
    }

    #[test]
    fn grouped_runs_give_each_job_the_binding_its_own_bind_gives() {
        let mut rng = Rng(0x1234_5678_9abc_def1);
        let mut joined = 0;
        for _ in 0..300 {
            let jobs = rng.below(300) as u32;
            let plan: Vec<(u64, bool, bool)> = (0..jobs)
                .map(|_| (u64::from(rng.below(4) == 0), rng.below(25) == 0, rng.below(30) == 0))
                .collect();
            let mut each = List::new();
            let mut state = 0;
            for (j, &(change, moved, skipped)) in plan.iter().enumerate() {
                state = (state + change) % 3;
                if moved {
                    each.moved();
                }
                if skipped {
                    continue;
                }
                if each.bind(state).is_some() {
                    each.cmds.push(Cmd::Run(j as u32, 1));
                }
            }
            let grouped = RefCell::new(List::new());
            let mut run: Option<Run> = None;
            let mut state = 0;
            for (j, &(change, moved, skipped)) in plan.iter().enumerate() {
                state = (state + change) % 3;
                if moved {
                    grouped.borrow_mut().moved();
                }
                if skipped {
                    continue;
                }
                let epoch = grouped.borrow().epoch;
                let (_, join) = advance(
                    &mut run,
                    key(state),
                    epoch,
                    j as u32,
                    |old| grouped.borrow_mut().cmds.push(Cmd::Run(old.first, old.n)),
                    || grouped.borrow_mut().bind(state),
                );
                joined += usize::from(join);
            }
            let mut grouped = grouped.into_inner();
            if let Some(r) = run.take() {
                grouped.cmds.push(Cmd::Run(r.first, r.n));
            }
            assert_eq!(grouped.ran(), each.ran());
            let runs = |l: &List| l.cmds.iter().filter(|c| matches!(c, Cmd::Run(..))).count();
            assert!(runs(&grouped) <= runs(&each));
        }
        assert!(joined > 1000, "jobs joined: {joined}");
    }
}
