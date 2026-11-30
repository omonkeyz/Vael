use windows::Win32::Graphics::Direct3D12::*;

use super::{Clamp, make_from, uav_barrier};
use crate::host::{HostList, host, transition};

pub(crate) const SLOT: u64 = 64;
pub(crate) const DISPATCH_AT: u64 = 0;
pub(crate) const DRAW_AT: u64 = 12;
pub(crate) const MESH_AT: u64 = 32;
pub(crate) const JOB_AT: u64 = 48;
pub(crate) const TABLE: u64 = 16 + 16 * super::batch::JOBS as u64;
pub(crate) const ARGS: u64 = SLOT * super::batch::JOBS as u64;
pub(crate) const GROUP_AT: u64 = ARGS;
pub(crate) const GROUP_STEP: u64 = 32;
pub(crate) const GROUP_DISPATCH: u64 = 8;
pub(crate) const GROUP_ARGS: u64 = ARGS + GROUP_STEP * super::batch::JOBS as u64;

pub(crate) const SOURCE: &str = r#"
#define RS "SRV(t0), SRV(t1), UAV(u0)"
ByteAddressBuffer records : register(t0);
ByteAddressBuffer table : register(t1);
RWByteAddressBuffer args : register(u0);
[RootSignature(RS)]
[numthreads(1, 1, 1)]
void main() {
    uint n = min(table.Load(0), 256u);
    uint ring = table.Load(4);
    uint sides = table.Load(8);
    uint icur = 3;
    uint scur = 0;
    bool fits = true;
    for (uint j = 0; j < n; j++) {
        uint4 e = table.Load4(16 + j * 16);
        uint3 r = records.Load3(e.x);
        uint x = (r.y >= 1 && r.z >= 1) ? r.x : 0;
        uint words = x * e.y;
        uint sb = e.w > 0 ? (scur + e.w - 1) / e.w : 0;
        uint send = e.w > 0 ? (sb + x * e.z) * e.w : scur;
        fits = fits && icur + words <= ring && send <= sides;
        uint ib = icur;
        if (fits) {
            icur += words;
            scur = send;
        }
        uint o = j * 64;
        args.Store3(o, uint3(fits ? x : 0, 1, 1));
        args.Store4(o + 12, uint4(fits ? words : 0, 1, ib, 0));
        args.Store(o + 28, 0);
        args.Store3(o + 32, uint3(fits ? 0 : x, 1, 1));
        args.Store4(o + 48, uint4(ib, sb, x, 1));
    }
}
"#;

pub(crate) const GROUPED_RS: &str = r#"#define RS "SRV(t0), SRV(t1), UAV(u0), RootConstants(num32BitConstants=2, b0)"
cbuffer Base : register(b0) { uint2 base; };"#;

pub(crate) const GROUPED_STORES: &str = r#"
        uint g = 16384 + j * 32;
        uint lo = base.x + o + 48;
        args.Store2(g, uint2(lo, base.y + (lo < base.x ? 1u : 0u)));
        args.Store3(g + 8, uint3(fits ? x : 0, 1, 1));"#;

pub(crate) fn grouped_source() -> String {
    let rs = SOURCE.lines().nth(1).unwrap_or_default();
    let last = "        args.Store4(o + 48, uint4(ib, sb, x, 1));";
    SOURCE.replacen(rs, GROUPED_RS, 1).replacen(last, &format!("{last}{GROUPED_STORES}"), 1)
}

pub(crate) fn grouped_on() -> bool {
    grouped() && prep_as(true).is_some()
}

pub(crate) fn grouped() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VAEL_FORM_EI_GROUP").is_some_and(|v| v == "1");
        if on {
            tracing::info!("form regions: index passes and mesh-after records of jobs bound alike run as one ExecuteIndirect (VAEL_FORM_EI_GROUP=1)");
        }
        on
    })
}

fn prep_as(grouped: bool) -> Option<&'static Clamp> {
    static PREP: std::sync::OnceLock<Option<Clamp>> = std::sync::OnceLock::new();
    static GROUPED: std::sync::OnceLock<Option<Clamp>> = std::sync::OnceLock::new();
    let cell = if grouped { &GROUPED } else { &PREP };
    cell.get_or_init(|| {
        let source = if grouped { grouped_source() } else { SOURCE.to_string() };
        let made = host().ok_or_else(windows::core::Error::empty).and_then(|h| make_from(&h.device, &source));
        match made {
            Ok(c) => Some(c),
            Err(e) => {
                tracing::warn!(error = %e, "no mesh form prep pass: mesh draws keep their mesh form");
                None
            }
        }
    })
    .as_ref()
}

pub(crate) fn available() -> bool {
    prep_as(grouped_on()).is_some()
}

#[derive(Clone)]
pub(crate) struct Buffers {
    pub(crate) ring: ID3D12Resource,
    pub(crate) side: ID3D12Resource,
    pub(crate) args: ID3D12Resource,
    pub(crate) ring_words: u32,
    pub(crate) side_words: u32,
}

unsafe impl Send for Buffers {}
unsafe impl Sync for Buffers {}

static POOL: std::sync::Mutex<Vec<Buffers>> = std::sync::Mutex::new(Vec::new());

pub(crate) fn ring_bytes() -> u64 {
    static BYTES: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *BYTES.get_or_init(|| {
        std::env::var("VAEL_FORM_RING_MB")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&m| (1..=256).contains(&m))
            .unwrap_or(16)
            << 20
    })
}

impl Buffers {
    pub(crate) fn take() -> Option<Buffers> {
        if let Some(b) = POOL.lock().unwrap_or_else(|e| e.into_inner()).pop() {
            return Some(b);
        }
        Buffers::made(ring_bytes())
    }

    pub(crate) fn made(ring: u64) -> Option<Buffers> {
        Buffers::made_as(ring, grouped_on())
    }

    pub(crate) fn made_as(ring: u64, grouped: bool) -> Option<Buffers> {
        let h = host()?;
        let side_bytes = (ring / 16).max(64 << 10);
        let ring_buf = h.uav_buffer(ring)?;
        let side = h.uav_buffer(side_bytes)?;
        let args = h.uav_buffer(if grouped { GROUP_ARGS } else { ARGS })?;
        crate::cardbytes::resource(&ring_buf, crate::cardbytes::INDIRECT);
        crate::cardbytes::resource(&side, crate::cardbytes::INDIRECT);
        crate::cardbytes::resource(&args, crate::cardbytes::INDIRECT);
        Some(Buffers {
            ring: ring_buf,
            side,
            args,
            ring_words: (ring / 4) as u32,
            side_words: (side_bytes / 4) as u32,
        })
    }

    pub(crate) fn give_back(self) {
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        if pool.len() < 16 && self.ring_words as u64 * 4 == ring_bytes() {
            pool.push(self);
        }
    }

    pub(crate) fn args_gpu(&self) -> u64 {
        unsafe { self.args.GetGPUVirtualAddress() }
    }

    fn moves(&self, ring: D3D12_RESOURCE_STATES, side: D3D12_RESOURCE_STATES, args: D3D12_RESOURCE_STATES, back: bool) -> [D3D12_RESOURCE_BARRIER; 3] {
        let c = D3D12_RESOURCE_STATE_COMMON;
        let pick = |s| if back { (s, c) } else { (c, s) };
        let (r0, r1) = pick(ring);
        let (s0, s1) = pick(side);
        let (a0, a1) = pick(args);
        [transition(&self.ring, r0, r1), transition(&self.side, s0, s1), transition(&self.args, a0, a1)]
    }
}

const ARGS_READ: D3D12_RESOURCE_STATES =
    D3D12_RESOURCE_STATES(D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT.0 | D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE.0);

const SHADERS: D3D12_RESOURCE_STATES =
    D3D12_RESOURCE_STATES(D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE.0 | D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE.0);

const DRAWS_READ: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATES(ARGS_READ.0 | SHADERS.0);

pub(crate) struct Prep {
    table: *mut u32,
    jobs: u32,
}

unsafe impl Send for Prep {}

pub(crate) fn merge() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VAEL_FORM_BARRIERS_MERGE").is_some_and(|v| v == "1");
        if on {
            tracing::info!("form regions: the batch's last barrier and the prep's first are recorded as one (VAEL_FORM_BARRIERS_MERGE=1)");
        }
        on
    })
}

pub(crate) fn composed(
    first: (D3D12_RESOURCE_STATES, D3D12_RESOURCE_STATES),
    second: (D3D12_RESOURCE_STATES, D3D12_RESOURCE_STATES),
) -> Option<(D3D12_RESOURCE_STATES, D3D12_RESOURCE_STATES)> {
    (first.1 == second.0 && first.0 != second.1).then_some((first.0, second.1))
}

pub(crate) const BATCH_TAIL: (D3D12_RESOURCE_STATES, D3D12_RESOURCE_STATES) =
    (D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT);

impl Prep {
    pub(crate) fn record(pre: &HostList, b: &Buffers, dst: &ID3D12Resource, merged: bool) -> Option<Prep> {
        Prep::record_as(pre, b, dst, merged, grouped_on())
    }

    pub(crate) fn record_as(pre: &HostList, b: &Buffers, dst: &ID3D12Resource, merged: bool, grouped: bool) -> Option<Prep> {
        let ready = prep_as(grouped).and_then(|c| Some((c, pre.scratch(TABLE)?)));
        let Some((c, (table_gpu, table))) = ready else {
            if merged {
                unsafe { crate::host::record_barriers(&pre.list, &[transition(dst, BATCH_TAIL.0, BATCH_TAIL.1)]) };
            }
            return None;
        };
        let table = table.cast::<u32>();
        unsafe {
            std::ptr::write_bytes(table, 0, 4);
            *table.add(1) = b.ring_words;
            *table.add(2) = b.side_words;
        }
        let records = unsafe { dst.GetGPUVirtualAddress() };
        let l = &pre.list;
        let u = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        let read = ARGS_READ;
        unsafe {
            let mut first = b.moves(u, u, u, false).to_vec();
            let own = (D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT, read);
            let (from, to) = if merged { composed(BATCH_TAIL, own).unwrap_or(own) } else { own };
            first.push(transition(dst, from, to));
            crate::host::record_barriers(&l, &first);
            l.SetComputeRootSignature(&c.root);
            l.SetPipelineState(&c.pso);
            l.SetComputeRootShaderResourceView(0, records);
            l.SetComputeRootShaderResourceView(1, table_gpu);
            l.SetComputeRootUnorderedAccessView(2, b.args_gpu());
            if grouped {
                let base = b.args_gpu();
                let words = [base as u32, (base >> 32) as u32];
                l.SetComputeRoot32BitConstants(3, 2, words.as_ptr().cast(), 0);
            }
            l.Dispatch(1, 1, 1);
            crate::host::record_barriers(&l, &[
                uav_barrier(),
                transition(&b.args, u, ARGS_READ),
                transition(dst, read, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT),
            ]);
        }
        Some(Prep { table, jobs: 0 })
    }

    pub(crate) fn add(&mut self, place: u64, info: vael_shader::emit::FormInfo) -> Option<u32> {
        if self.jobs >= super::batch::JOBS {
            return None;
        }
        let j = self.jobs;
        let w = info.threads.div_ceil(32);
        let entry = [place as u32, info.prims * 3, w, info.counts];
        unsafe {
            std::ptr::copy_nonoverlapping(entry.as_ptr(), self.table.add(4 + 4 * j as usize), 4);
        }
        self.jobs += 1;
        Some(j)
    }

    pub(crate) fn jobs(&self) -> u32 {
        self.jobs
    }

    pub(crate) fn close(&self, pre: &HostList, b: &Buffers) {
        unsafe {
            *self.table = self.jobs;
            let u = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
            crate::host::record_barriers(&pre.list, &b.moves(u, u, ARGS_READ, true));
        }
    }
}

pub(crate) fn draws_open(list: &HostList, b: &Buffers) {
    unsafe {
        crate::host::record_barriers(&list.list, &b.moves(D3D12_RESOURCE_STATE_INDEX_BUFFER, SHADERS, DRAWS_READ, false));
    }
}

pub(crate) fn draws_close(list: &HostList, b: &Buffers) {
    unsafe {
        crate::host::record_barriers(&list.list, &b.moves(D3D12_RESOURCE_STATE_INDEX_BUFFER, SHADERS, DRAWS_READ, true));
    }
}

pub(crate) fn meshes_open(list: &HostList, b: &Buffers) {
    unsafe {
        crate::host::record_barriers(&list.list, &[transition(&b.args, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT)]);
    }
}

pub(crate) fn meshes_close(list: &HostList, b: &Buffers) {
    unsafe {
        crate::host::record_barriers(&list.list, &[transition(&b.args, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT, D3D12_RESOURCE_STATE_COMMON)]);
    }
}

#[cfg(test)]
mod compile_tests {
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::ID3DBlob;
    use windows::core::s;

    fn compiles(source: &str) -> Result<usize, String> {
        let source = format!("#define WIDEST {}u\n#define REST {}\n{source}", super::super::widest(false), super::super::rest());
        let mut code: Option<ID3DBlob> = None;
        let mut errors: Option<ID3DBlob> = None;
        let done = unsafe {
            D3DCompile(source.as_ptr().cast(), source.len(), s!("prep"), None, None, s!("main"), s!("cs_5_1"), 0, 0, &mut code, Some(&mut errors))
        };
        match done {
            Ok(()) => Ok(code.map_or(0, |c| unsafe { c.GetBufferSize() })),
            Err(e) => Err(errors.map_or_else(
                || e.to_string(),
                |b| unsafe { String::from_utf8_lossy(std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize())).into_owned() },
            )),
        }
    }

    #[test]
    fn both_prep_passes_compile_on_the_cpu() {
        let old = compiles(super::SOURCE).expect("the per-job prep");
        let grouped = compiles(&super::grouped_source()).expect("the grouped prep");
        assert!(old > 0 && grouped > old);
    }
}
