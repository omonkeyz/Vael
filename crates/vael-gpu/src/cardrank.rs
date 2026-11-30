use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;

pub(crate) const COPY: usize = 1;
pub(crate) const RESOLVE: usize = 2;
pub(crate) const BARRIER: usize = 3;
pub(crate) const CLAMP: usize = 4;
pub(crate) const CARD_STEPS: usize = 5;
pub(crate) const CLEAR: usize = 6;
pub(crate) const UPLOAD: usize = 7;
pub(crate) const COPY_REGION: usize = 8;
pub(crate) const READ_BACK: usize = 9;
pub(crate) const ALIAS_COPY: usize = 10;
pub(crate) const BUFFER_COPY: usize = 11;
pub(crate) const TWIN_COPY: usize = 12;
const OURS: [&str; 13] = [
    "",
    "the title's copies of whole textures (CopyResource)",
    "resolves",
    "barriers",
    "the layer's indirect argument clamps",
    "the layer's steps on the card",
    "clears",
    "the layer's texture uploads",
    "the title's copies into and between textures (CopyTextureRegion)",
    "the title's read backs of textures into buffers",
    "the layer's copies of textures the host writes into views of another format",
    "the title's buffer copies at their place in the list, with what the title wrote under them",
    "the layer's copies between depth textures and their colour twins",
];

pub(crate) const COMPUTE: u8 = 0;
pub(crate) const GRAPHICS: u8 = 1;
pub(crate) const MESH: u8 = 2;
pub(crate) const OWN: u8 = 3;

const MOST: usize = 4096;
const FEWEST: usize = 128;
const PERIOD: Duration = Duration::from_secs(5);
const SHOWN: usize = 20;

fn shown() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| std::env::var("VAEL_CARD_RANK_SHOWN").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(SHOWN).clamp(1, MOST))
}

pub(crate) fn texture_size(texture: &ID3D12Resource) -> [u32; 3] {
    let d = unsafe { texture.GetDesc() };
    [d.Width.min(u64::from(u32::MAX)) as u32, d.Height, u32::from(d.DepthOrArraySize)]
}

pub(crate) fn frames_for(value: Option<&str>) -> u32 {
    match value.map(str::trim) {
        None | Some("") | Some("0") => 0,
        Some("1") => 16,
        Some(v) => v.parse::<u32>().map_or(16, |n| n.clamp(1, 600)),
    }
}

fn frames_asked() -> u32 {
    static N: OnceLock<u32> = OnceLock::new();
    *N.get_or_init(|| frames_for(std::env::var("VAEL_CARD_RANK").ok().as_deref()))
}

pub(crate) fn on() -> bool {
    frames_asked() > 0
}

pub(crate) const UNSAMPLED: u8 = 0;
pub(crate) const TIMED: u8 = 1;
pub(crate) const COUNTED: u8 = 2;

static MODE: AtomicU8 = AtomicU8::new(UNSAMPLED);
static SAMPLED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static STRETCHES: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static POOL: Mutex<Vec<Kit>> = Mutex::new(Vec::new());
static KITS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static SAMPLER: Mutex<(u32, Option<Instant>)> = Mutex::new((0, None));
static TICKS_PER_SECOND: AtomicU64 = AtomicU64::new(0);
static LISTS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static CAPPED_TICKS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn span_of(ticks: &[u64]) -> u64 {
    match (ticks.first(), ticks.last()) {
        (Some(&first), Some(&last)) if first != 0 && last != 0 => last.saturating_sub(first),
        _ => 0,
    }
}

pub(crate) fn step(left: &mut u32, armed: &mut Option<Instant>, now: Instant, frames: u32, period: Duration) -> (bool, bool) {
    if *left > 0 {
        *left -= 1;
        return (*left > 0, true);
    }
    if frames > 0 && armed.is_none_or(|at| now.duration_since(at) >= period) {
        *armed = Some(now);
        *left = frames;
        return (true, false);
    }
    (false, false)
}

pub(crate) fn mode_for(sampling: bool, left: u32, work: bool) -> u8 {
    match (sampling, work && left % 2 == 1) {
        (false, _) => UNSAMPLED,
        (true, true) => COUNTED,
        (true, false) => TIMED,
    }
}

pub(crate) fn mode_now() -> u8 {
    MODE.load(Ordering::Relaxed)
}

pub(crate) fn presented() {
    if !on() {
        return;
    }
    let mut s = SAMPLER.lock().unwrap_or_else(|e| e.into_inner());
    let (left, armed) = &mut *s;
    let (sampling, counted) = step(left, armed, Instant::now(), frames_asked(), PERIOD);
    let was = MODE.swap(mode_for(sampling, *left, work_on()), Ordering::Relaxed);
    if counted {
        SAMPLED[usize::from(was == COUNTED)].fetch_add(1, Ordering::Relaxed);
    }
}

pub(crate) fn runs(ended: &[u32]) -> Vec<(u32, u32)> {
    let mut sorted = ended.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut out: Vec<(u32, u32)> = Vec::new();
    for at in sorted {
        match out.last_mut() {
            Some((first, count)) if *first + *count == at => *count += 1,
            _ => out.push((at, 1)),
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Seg {
    pub(crate) key: usize,
    pub(crate) kind: u8,
    pub(crate) commands: u32,
    pub(crate) size: [u32; 3],
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Acc {
    pub(crate) ticks: u64,
    pub(crate) commands: u64,
    pub(crate) kind: u8,
    pub(crate) size: [u32; 3],
    pub(crate) work: [u64; 3],
}

pub(crate) fn add(totals: &mut HashMap<usize, Acc>, segs: &[Seg], ticks: &[u64]) -> bool {
    if segs.is_empty() || ticks.len() != segs.len() + 1 || ticks[0] == 0 || ticks[segs.len()] == 0 {
        return false;
    }
    for (i, s) in segs.iter().enumerate() {
        let a = totals.entry(s.key).or_default();
        a.ticks += ticks[i + 1].saturating_sub(ticks[i]);
        a.commands += u64::from(s.commands);
        a.kind = s.kind;
        if s.size != [0; 3] {
            a.size = s.size;
        }
    }
    true
}

pub(crate) fn add_work(totals: &mut HashMap<usize, Acc>, segs: &[Seg], work: &[Option<[u64; 3]>]) {
    for (s, w) in segs.iter().zip(work) {
        if let Some(w) = w {
            let a = totals.entry(s.key).or_default();
            a.kind = s.kind;
            for k in 0..3 {
                a.work[k] += w[k];
            }
        }
    }
}

const STAT_DWORDS: usize = size_of::<D3D12_QUERY_DATA_PIPELINE_STATISTICS1>() / 8;

struct Stats {
    heap: ID3D12QueryHeap,
    back: ID3D12Resource,
    data: *mut u64,
}

struct Kit {
    cap: usize,
    heap: ID3D12QueryHeap,
    back: ID3D12Resource,
    data: *mut u64,
    stats: Option<Stats>,
}

unsafe impl Send for Kit {}

#[derive(Default)]
struct Inner {
    state: u8,
    closed: bool,
    segs: Vec<Seg>,
    kit: Option<Option<Kit>>,
    open: Option<u32>,
    ended: Vec<u32>,
    want: usize,
    capped: bool,
}

#[derive(Default)]
pub(crate) struct ListRank(Mutex<Inner>);

unsafe impl Send for ListRank {}
unsafe impl Sync for ListRank {}

static NAMES: Mutex<Option<HashMap<usize, String>>> = Mutex::new(None);
static TOTALS: Mutex<Option<HashMap<usize, Acc>>> = Mutex::new(None);

pub(crate) fn work_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VAEL_CARD_RANK_WORK").ok().as_deref().map(str::trim) != Some("0"))
}

fn make_stats(host: &crate::host::Host, cap: usize) -> Option<Stats> {
    if !work_on() {
        return None;
    }
    let mut o9 = D3D12_FEATURE_DATA_D3D12_OPTIONS9::default();
    let supported = unsafe {
        host.device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS9, (&raw mut o9).cast(), size_of_val(&o9) as u32)
    }
    .is_ok()
        && o9.MeshShaderPipelineStatsSupported.as_bool();
    if !supported {
        return None;
    }
    let bytes = (8 * STAT_DWORDS * cap) as u64;
    let back = host.read_back_buffer(bytes)?;
    let mut heap: Option<ID3D12QueryHeap> = None;
    let mut data = std::ptr::null_mut();
    let desc = D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_PIPELINE_STATISTICS1, Count: cap as u32, NodeMask: 0 };
    unsafe {
        host.device.CreateQueryHeap(&desc, &mut heap).ok()?;
        if let Some(heap) = &heap {
            crate::cardbytes::queries(heap, &desc);
        }
        back.Map(0, None, Some(&mut data)).ok()?;
        std::ptr::write_bytes(data.cast::<u8>(), 0, bytes as usize);
    }
    KITS[1].fetch_add(1, Ordering::Relaxed);
    KITS[2].fetch_add(bytes, Ordering::Relaxed);
    Some(Stats { heap: heap?, back, data: data.cast() })
}

pub(crate) fn kit_size(want: usize) -> usize {
    want.clamp(FEWEST, MOST).next_power_of_two()
}

fn pooled_kit(want: usize) -> Option<Kit> {
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    let at = pool.iter().enumerate().filter(|(_, k)| k.cap >= want).min_by_key(|(_, k)| k.cap).map(|(at, _)| at)?;
    Some(pool.swap_remove(at))
}

fn make_kit(cap: usize) -> Option<Kit> {
    let host = crate::host::host()?;
    let back = host.read_back_buffer(8 * cap as u64)?;
    let mut heap: Option<ID3D12QueryHeap> = None;
    let mut data = std::ptr::null_mut();
    let desc = D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: cap as u32, NodeMask: 0 };
    unsafe {
        host.device.CreateQueryHeap(&desc, &mut heap).ok()?;
        if let Some(heap) = &heap {
            crate::cardbytes::queries(heap, &desc);
        }
        back.Map(0, None, Some(&mut data)).ok()?;
        std::ptr::write_bytes(data.cast::<u8>(), 0, 8 * cap);
    }
    KITS[0].fetch_add(1, Ordering::Relaxed);
    KITS[2].fetch_add(8 * cap as u64, Ordering::Relaxed);
    if TICKS_PER_SECOND.load(Ordering::Relaxed) == 0 {
        TICKS_PER_SECOND.store(crate::host::timestamp_frequency(), Ordering::Relaxed);
    }
    Some(Kit { cap, heap: heap?, back, data: data.cast(), stats: None })
}

pub(crate) fn work_of(s: &D3D12_QUERY_DATA_PIPELINE_STATISTICS1) -> [u64; 3] {
    [s.MSInvocations + s.VSInvocations, s.MSPrimitives + s.IAPrimitives, s.PSInvocations]
}

impl Inner {
    fn end_open(&mut self, list: &ID3D12GraphicsCommandList) {
        if let (Some(at), Some(Some(Kit { stats: Some(st), .. }))) = (self.open.take(), &self.kit) {
            unsafe { list.EndQuery(&st.heap, D3D12_QUERY_TYPE_PIPELINE_STATISTICS1, at) };
            self.ended.push(at);
        }
    }
}

impl ListRank {
    pub(crate) fn mark(&self, list: &ID3D12GraphicsCommandList, key: usize, kind: u8, size: [u32; 3], name: impl FnOnce() -> String) {
        let mut i = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if i.state == 0 {
            i.state = match MODE.load(Ordering::Relaxed) {
                TIMED => 1,
                COUNTED => 3,
                _ => 2,
            };
        }
        if !matches!(i.state, 1 | 3) || i.closed {
            return;
        }
        if let Some(last) = i.segs.last_mut()
            && last.key == key
        {
            last.commands += 1;
            if size != [0; 3] {
                last.size = size;
            }
            return;
        }
        let want = kit_size(i.want);
        if i.kit.is_none() {
            i.kit = Some(pooled_kit(want).or_else(|| make_kit(want)));
        }
        let cap = match &i.kit {
            Some(Some(kit)) => kit.cap,
            _ => want,
        };
        if i.segs.len() >= cap - 1 {
            if !i.capped {
                LISTS[2].fetch_add(1, Ordering::Relaxed);
            }
            i.capped = true;
            i.want = i.want.max(2 * cap);
            return;
        }
        let at = i.segs.len() as u32;
        let counting = i.state == 3;
        if counting
            && let Some(Some(kit)) = &mut i.kit
            && kit.stats.is_none()
        {
            let cap = kit.cap;
            kit.stats = crate::host::host().and_then(|h| make_stats(h, cap));
        }
        if !matches!(&i.kit, Some(Some(kit)) if !counting || kit.stats.is_some()) {
            i.state = 2;
            return;
        }
        i.end_open(list);
        let Some(Some(kit)) = &i.kit else {
            return;
        };
        if !counting {
            unsafe { list.EndQuery(&kit.heap, D3D12_QUERY_TYPE_TIMESTAMP, at) };
        } else if matches!(kind, GRAPHICS | MESH)
            && let Some(st) = &kit.stats
        {
            unsafe { list.BeginQuery(&st.heap, D3D12_QUERY_TYPE_PIPELINE_STATISTICS1, at) };
            i.open = Some(at);
        }
        if key >= OURS.len() {
            let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
            names.get_or_insert_with(HashMap::new).entry(key).or_insert_with(name);
        }
        i.segs.push(Seg { key, kind, commands: 1, size });
    }

    pub(crate) fn close(&self, list: &ID3D12GraphicsCommandList) {
        let mut i = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(i.state, 1 | 3) || i.closed || i.segs.is_empty() {
            return;
        }
        i.end_open(list);
        let count = i.segs.len() as u32;
        let Some(Some(kit)) = &i.kit else {
            return;
        };
        unsafe {
            if i.state == 1 {
                list.EndQuery(&kit.heap, D3D12_QUERY_TYPE_TIMESTAMP, count);
                list.ResolveQueryData(&kit.heap, D3D12_QUERY_TYPE_TIMESTAMP, 0, count + 1, &kit.back, 0);
            } else {
                list.EndQuery(&kit.heap, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                list.ResolveQueryData(&kit.heap, D3D12_QUERY_TYPE_TIMESTAMP, 0, 1, &kit.back, 0);
                if let Some(st) = &kit.stats {
                    for (first, n) in runs(&i.ended) {
                        list.ResolveQueryData(
                            &st.heap,
                            D3D12_QUERY_TYPE_PIPELINE_STATISTICS1,
                            first,
                            n,
                            &st.back,
                            u64::from(first) * 8 * STAT_DWORDS as u64,
                        );
                    }
                }
            }
        }
        i.closed = true;
    }

    pub(crate) fn reset(&self) {
        let mut i = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if i.state == 3
            && i.closed
            && let Some(Some(kit)) = &i.kit
        {
            let ran = unsafe {
                let t = std::ptr::read_volatile(kit.data);
                std::ptr::write_bytes(kit.data, 0, 1);
                t
            };
            let mut work: Vec<Option<[u64; 3]>> = vec![None; i.segs.len()];
            if let Some(st) = &kit.stats {
                for &at in &i.ended {
                    let s = unsafe {
                        let p = st.data.add(at as usize * STAT_DWORDS).cast::<D3D12_QUERY_DATA_PIPELINE_STATISTICS1>();
                        let s = std::ptr::read_volatile(p);
                        std::ptr::write_bytes(p.cast::<u8>(), 0, 8 * STAT_DWORDS);
                        s
                    };
                    if let Some(w) = work.get_mut(at as usize) {
                        *w = Some(work_of(&s));
                    }
                }
            }
            if ran != 0 && !i.capped {
                let mut totals = TOTALS.lock().unwrap_or_else(|e| e.into_inner());
                add_work(totals.get_or_insert_with(HashMap::new), &i.segs, &work);
            }
            LISTS[usize::from(ran == 0)].fetch_add(1, Ordering::Relaxed);
        }
        if i.state == 1 && i.closed {
            let n = i.segs.len() + 1;
            if let Some(Some(kit)) = &i.kit {
                let ticks: Vec<u64> = unsafe {
                    let s = std::slice::from_raw_parts(kit.data, n).iter().map(|p| std::ptr::read_volatile(p)).collect();
                    std::ptr::write_bytes(kit.data, 0, n);
                    s
                };
                let mut totals = TOTALS.lock().unwrap_or_else(|e| e.into_inner());
                let read = !i.capped && add(totals.get_or_insert_with(HashMap::new), &i.segs, &ticks);
                if i.capped {
                    CAPPED_TICKS.fetch_add(span_of(&ticks), Ordering::Relaxed);
                }
                if read {
                    for seg in &i.segs {
                        STRETCHES[usize::from(seg.kind.min(OWN))].fetch_add(1, Ordering::Relaxed);
                    }
                }
                LISTS[usize::from(!read)].fetch_add(1, Ordering::Relaxed);
            }
        }
        if matches!(i.state, 1 | 3) {
            i.want = i.want.max(i.segs.len() + 2);
        }
        if let Some(Some(kit)) = i.kit.take() {
            POOL.lock().unwrap_or_else(|e| e.into_inner()).push(kit);
        } else {
            i.kit = None;
        }
        i.segs.clear();
        i.ended.clear();
        i.open = None;
        i.state = 0;
        i.closed = false;
        i.capped = false;
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Row {
    pub(crate) name: String,
    pub(crate) kind: u8,
    pub(crate) ms: f64,
    pub(crate) commands: f64,
    pub(crate) size: [u32; 3],
    pub(crate) work: [f64; 3],
}

pub(crate) fn rank(totals: &HashMap<usize, Acc>, names: &HashMap<usize, String>, frames: f64, counted: f64, ticks_per_ms: f64) -> Vec<Row> {
    let mut by: HashMap<String, Row> = HashMap::new();
    for (key, a) in totals {
        let name = match OURS.get(*key) {
            Some(own) => (*own).to_owned(),
            None => names.get(key).cloned().unwrap_or_else(|| format!("pipeline {key:#x}")),
        };
        let row = by.entry(name.clone()).or_insert(Row { name, kind: a.kind, ms: 0.0, commands: 0.0, size: [0; 3], work: [0.0; 3] });
        row.ms += a.ticks as f64 / ticks_per_ms / frames;
        row.commands += a.commands as f64 / frames;
        if counted > 0.0 {
            for k in 0..3 {
                row.work[k] += a.work[k] as f64 / counted;
            }
        }
        if a.size != [0; 3] {
            row.size = a.size;
        }
    }
    let mut rows: Vec<Row> = by.into_values().collect();
    rows.sort_by(|a, b| b.ms.total_cmp(&a.ms).then_with(|| a.name.cmp(&b.name)));
    rows
}

fn kind_text(kind: u8) -> &'static str {
    match kind {
        COMPUTE => "compute",
        GRAPHICS => "vertex+pixel",
        MESH => "mesh+pixel",
        _ => "ours",
    }
}

pub(crate) fn row_text(at: usize, r: &Row) -> String {
    let size = match (r.kind, r.size) {
        (_, [0, 0, 0]) => "size not known".to_owned(),
        (COMPUTE, [x, y, z]) => format!("last {x}x{y}x{z} groups"),
        (GRAPHICS | MESH, [w, h, _]) => format!("viewport {w}x{h}"),
        (_, [x, y, z]) => format!("{x}x{y}x{z}"),
    };
    format!(
        "card time #{at}: {:.2} ms/frame, {}, {:.1} commands/frame, {size}{}: {}",
        r.ms,
        kind_text(r.kind),
        r.commands,
        work_text(r),
        r.name
    )
}

pub(crate) fn work_text(r: &Row) -> String {
    if !matches!(r.kind, GRAPHICS | MESH) || r.work == [0.0; 3] {
        return String::new();
    }
    let [v, p, px] = r.work;
    format!(", {:.0}k vertex or mesh threads, {:.0}k primitives, {:.0}k pixels per frame", v / 1e3, p / 1e3, px / 1e3)
}

pub(crate) fn tail_text(rows: &[Row], shown: usize) -> String {
    let mut parts = Vec::new();
    for kind in [MESH, GRAPHICS, COMPUTE, OWN] {
        let (ms, n, commands) = rows
            .iter()
            .skip(shown)
            .filter(|r| r.kind == kind)
            .fold((0.0, 0usize, 0.0), |(ms, n, c), r| (ms + r.ms, n + 1, c + r.commands));
        if n > 0 {
            parts.push(format!("{} {ms:.2} ms in {n} programs, {commands:.1} commands/frame", kind_text(kind)));
        }
    }
    let ms = rows.iter().skip(shown).fold(0.0, |s, r| s + r.ms);
    format!(
        "card time past the first {shown}: {ms:.2} ms/frame in {} rows; {}",
        rows.len().saturating_sub(shown),
        if parts.is_empty() { "nothing".to_owned() } else { parts.join("; ") }
    )
}

pub(crate) fn line() {
    if !on() {
        return;
    }
    let [frames, counted] = [0, 1].map(|i| SAMPLED[i].swap(0, Ordering::Relaxed));
    let stretches = [MESH, GRAPHICS, COMPUTE, OWN].map(|k| STRETCHES[usize::from(k)].swap(0, Ordering::Relaxed) as f64 / frames.max(1) as f64);
    let totals = TOTALS.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
    let [read, unread, past] = [0, 1, 2].map(|i| LISTS[i].swap(0, Ordering::Relaxed));
    let capped = CAPPED_TICKS.swap(0, Ordering::Relaxed);
    let frequency = TICKS_PER_SECOND.load(Ordering::Relaxed);
    if frames == 0 || totals.is_empty() || frequency == 0 {
        return;
    }
    let names = NAMES.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default();
    let rows = rank(&totals, &names, frames as f64, counted as f64, frequency as f64 / 1000.0);
    let all: f64 = rows.iter().map(|r| r.ms).sum();
    let ours: f64 = rows.iter().filter(|r| r.kind == OWN).map(|r| r.ms).sum();
    tracing::info!(
        "the card's time by program (VAEL_CARD_RANK, timestamps where the program changes): {all:.1} ms a frame stamped over \
         {frames} timed frames, stretches between stamps a frame: {:.0} mesh+pixel, {:.0} vertex+pixel, {:.0} compute, {:.0} ours; {ours:.1} ms of it the layer's own copies, barriers and passes; threads, \
         primitives and pixels from {counted} other frames with pipeline statistics and no stamps (VAEL_CARD_RANK_WORK=0: \
         none, every sampled frame timed); {read} lists read, {unread} not run or left out before their reset, {past} of them left out for reaching their kit's size \
         (their next sampled frame has one twice as large, up to {MOST}), {:.2} ms a frame from their first stamp to their last; time of programs that overlap goes to the one that ends later",
        stretches[0],
        stretches[1],
        stretches[2],
        stretches[3],
        capped as f64 * 1000.0 / frequency as f64 / frames as f64
    );
    tracing::info!("{}", kits_text(KITS.each_ref().map(|k| k.load(Ordering::Relaxed)), POOL.lock().unwrap_or_else(|e| e.into_inner()).len()));
    for (at, r) in rows.iter().take(shown()).enumerate() {
        tracing::info!("{}", row_text(at + 1, r));
    }
    tracing::info!("{}", tail_text(&rows, shown()));
}

pub(crate) fn kits_text([stamps, stats, bytes]: [u64; 3], pooled: usize) -> String {
    format!(
        "card rank kits made since the start: {stamps} for stamps and {stats} for pipeline statistics, {} KB of query heaps in all, {FEWEST} to {MOST} queries each as their list needs; {pooled} in the pool now (each list gives its kit back at its reset)",
        bytes >> 10
    )
}

#[cfg(test)]
pub(crate) fn sample_for_tests(mode: u8) {
    MODE.store(mode, Ordering::Relaxed);
}

#[cfg(test)]
pub(crate) fn totals_for_tests() -> HashMap<usize, Acc> {
    TOTALS.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default()
}

pub(crate) fn program_name(container: &[u8]) -> Option<String> {
    const STARTS: [&[u8]; 8] = [b"CS_", b"PS_", b"VS_", b"MS_", b"AS_", b"GS_", b"FFX_", b"ffx_"];
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut at = 0;
    while at < container.len() {
        if !word(container[at]) || (at > 0 && word(container[at - 1])) {
            at += 1;
            continue;
        }
        let end = container[at..].iter().position(|&b| !word(b)).map_or(container.len(), |n| at + n);
        let w = &container[at..end];
        if w.len() >= 6 && STARTS.iter().any(|s| w.starts_with(s)) {
            return Some(String::from_utf8_lossy(&w[..w.len().min(80)]).into_owned());
        }
        at = end;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_carry_their_threads_primitives_and_pixels_per_frame() {
        let segs = [
            Seg { key: 0x10, kind: MESH, commands: 1, size: [0; 3] },
            Seg { key: 0x20, kind: COMPUTE, commands: 1, size: [0; 3] },
            Seg { key: 0x10, kind: MESH, commands: 1, size: [0; 3] },
        ];
        let mut totals = HashMap::new();
        assert!(add(&mut totals, &segs, &[10, 20, 30, 40]));
        add_work(&mut totals, &segs, &[Some([3000, 1000, 50_000]), None, Some([1000, 1000, 30_000])]);
        assert_eq!(totals[&0x10].work, [4000, 2000, 80_000]);
        assert_eq!(totals[&0x20].work, [0; 3]);
        let rows = rank(&totals, &HashMap::new(), 2.0, 4.0, 1.0);
        let mesh = rows.iter().find(|r| r.kind == MESH).unwrap();
        assert_eq!(mesh.work, [1000.0, 500.0, 20_000.0]);
        assert!((mesh.ms - 10.0).abs() < 1e-9);
        assert!((mesh.commands - 1.0).abs() < 1e-9);
        assert_eq!(work_text(mesh), ", 1k vertex or mesh threads, 0k primitives, 20k pixels per frame");
        let rows = rank(&totals, &HashMap::new(), 2.0, 0.0, 1.0);
        assert_eq!(rows.iter().find(|r| r.kind == MESH).unwrap().work, [0.0; 3]);
        let compute = rows.iter().find(|r| r.kind == COMPUTE).unwrap();
        assert_eq!(work_text(compute), "");
        let s = D3D12_QUERY_DATA_PIPELINE_STATISTICS1 { MSInvocations: 7, MSPrimitives: 5, PSInvocations: 9, VSInvocations: 1, IAPrimitives: 2, ..Default::default() };
        assert_eq!(work_of(&s), [8, 7, 9]);
    }

    #[test]
    fn the_tail_is_summed_by_kind_past_the_rows_shown() {
        let row = |kind, ms, commands| Row { name: String::new(), kind, ms, commands, size: [0; 3], work: [0.0; 3] };
        let rows = [row(MESH, 9.0, 1.0), row(MESH, 1.0, 2.0), row(COMPUTE, 0.5, 1.0), row(OWN, 0.25, 4.0), row(MESH, 0.5, 3.0)];
        let text = tail_text(&rows, 1);
        assert!(text.contains("past the first 1: 2.25 ms/frame in 4 rows"), "{text}");
        assert!(text.contains("mesh+pixel 1.50 ms in 2 programs, 5.0 commands/frame"), "{text}");
        assert!(text.contains("compute 0.50 ms in 1 programs"), "{text}");
        assert!(text.contains("ours 0.25 ms in 1 programs, 4.0 commands/frame"), "{text}");
        assert!(!text.contains("vertex+pixel"), "{text}");
        assert_eq!(tail_text(&rows, 9), "card time past the first 9: 0.00 ms/frame in 0 rows; nothing");
    }

    #[test]
    fn kits_are_sized_to_their_list_in_powers_of_two() {
        assert_eq!(kit_size(0), FEWEST);
        assert_eq!(kit_size(129), 256);
        assert_eq!(kit_size(1 << 20), MOST);
        let line = kits_text([3, 2, 5 << 10], 4);
        assert!(line.contains("3 for stamps and 2 for pipeline statistics, 5 KB"), "{line}");
    }

    #[test]
    fn the_switch_reads_frames() {
        assert_eq!(frames_for(None), 0);
        assert_eq!(frames_for(Some("0")), 0);
        assert_eq!(frames_for(Some("1")), 16);
        assert_eq!(frames_for(Some("4")), 4);
        assert_eq!(frames_for(Some("9999")), 600);
        assert_eq!(frames_for(Some("x")), 16);
    }

    #[test]
    fn frames_are_sampled_once_a_period() {
        let (mut left, mut armed) = (0, None);
        let t = Instant::now();
        assert_eq!(step(&mut left, &mut armed, t, 2, PERIOD), (true, false));
        assert_eq!(step(&mut left, &mut armed, t, 2, PERIOD), (true, true));
        assert_eq!(step(&mut left, &mut armed, t, 2, PERIOD), (false, true));
        assert_eq!(step(&mut left, &mut armed, t + Duration::from_secs(1), 2, PERIOD), (false, false));
        assert_eq!(step(&mut left, &mut armed, t + PERIOD, 2, PERIOD), (true, false));
        assert_eq!(step(&mut left, &mut armed, t, 0, PERIOD), (true, true));
        let (mut left, mut armed) = (0, None);
        assert_eq!(step(&mut left, &mut armed, t, 0, PERIOD), (false, false));
    }

    #[test]
    fn sampled_frames_take_turns_at_stamps_and_statistics() {
        assert_eq!(mode_for(false, 0, true), UNSAMPLED);
        assert_eq!(mode_for(false, 3, true), UNSAMPLED);
        assert_eq!(mode_for(true, 16, true), TIMED);
        assert_eq!(mode_for(true, 15, true), COUNTED);
        assert_eq!(mode_for(true, 15, false), TIMED);
        assert_eq!(mode_for(true, 0, true), TIMED);
        let (mut left, mut armed) = (0, None);
        let t = Instant::now();
        let mut modes = Vec::new();
        for _ in 0..5 {
            let (sampling, _) = step(&mut left, &mut armed, t, 4, PERIOD);
            modes.push(mode_for(sampling, left, true));
        }
        assert_eq!(modes, [TIMED, COUNTED, TIMED, COUNTED, UNSAMPLED]);
    }

    #[test]
    fn statistics_are_resolved_in_runs_of_neighbours() {
        assert_eq!(runs(&[]), []);
        assert_eq!(runs(&[0, 1, 2, 5, 6, 9]), [(0, 3), (5, 2), (9, 1)]);
        assert_eq!(runs(&[4, 3, 3, 7]), [(3, 2), (7, 1)]);
    }

    fn seg(key: usize, kind: u8, commands: u32) -> Seg {
        Seg { key, kind, commands, size: [0; 3] }
    }

    #[test]
    fn each_stretch_goes_to_the_program_before_the_next_stamp() {
        let mut totals = HashMap::new();
        let segs = [seg(0x1000, GRAPHICS, 3), seg(BARRIER, OWN, 1), seg(0x2000, COMPUTE, 2), seg(0x1000, GRAPHICS, 1)];
        assert!(add(&mut totals, &segs, &[100, 130, 131, 171, 180]));
        assert_eq!(totals[&0x1000].ticks, 39);
        assert_eq!(totals[&0x1000].commands, 4);
        assert_eq!(totals[&BARRIER].ticks, 1);
        assert_eq!(totals[&0x2000].ticks, 40);
        let sum: u64 = totals.values().map(|a| a.ticks).sum();
        assert_eq!(sum, 80);
    }

    #[test]
    fn a_list_left_out_for_its_size_still_spans_its_stamps() {
        assert_eq!(span_of(&[100, 0, 0, 180]), 80);
        assert_eq!(span_of(&[0, 50, 180]), 0);
        assert_eq!(span_of(&[100, 50, 0]), 0);
        assert_eq!(span_of(&[]), 0);
    }

    #[test]
    fn a_list_that_never_ran_adds_nothing() {
        let mut totals = HashMap::new();
        let segs = [seg(0x1000, GRAPHICS, 1)];
        assert!(!add(&mut totals, &segs, &[0, 0]));
        assert!(!add(&mut totals, &segs, &[5, 0]));
        assert!(!add(&mut totals, &segs, &[5]));
        assert!(!add(&mut totals, &[], &[5]));
        assert!(totals.is_empty());
        assert!(add(&mut totals, &segs, &[10, 5]));
        assert_eq!(totals[&0x1000].ticks, 0);
    }

    #[test]
    fn rows_join_pipelines_of_the_same_programs_and_rank_by_time() {
        let mut totals = HashMap::new();
        totals.insert(0x1000, Acc { ticks: 20_000, commands: 4, kind: COMPUTE, size: [10, 5, 1], work: [0; 3] });
        totals.insert(0x2000, Acc { ticks: 10_000, commands: 2, kind: COMPUTE, size: [0; 3], work: [0; 3] });
        totals.insert(0x3000, Acc { ticks: 50_000, commands: 6, kind: GRAPHICS, size: [1280, 720, 0], work: [0; 3] });
        totals.insert(COPY, Acc { ticks: 2_000, commands: 8, kind: OWN, size: [0; 3], work: [0; 3] });
        let names: HashMap<usize, String> =
            [(0x1000, "[compute a]".to_owned()), (0x2000, "[compute a]".to_owned()), (0x3000, "[vertex b, pixel c]".to_owned())]
                .into_iter()
                .collect();
        let rows = rank(&totals, &names, 2.0, 0.0, 1000.0);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].name, "[vertex b, pixel c]");
        assert!((rows[0].ms - 25.0).abs() < 1e-9);
        assert_eq!(rows[1].name, "[compute a]");
        assert!((rows[1].ms - 15.0).abs() < 1e-9);
        assert!((rows[1].commands - 3.0).abs() < 1e-9);
        assert_eq!(rows[1].size, [10, 5, 1]);
        assert_eq!(rows[2].name, OURS[COPY]);
        assert_eq!(
            row_text(1, &rows[0]),
            "card time #1: 25.00 ms/frame, vertex+pixel, 3.0 commands/frame, viewport 1280x720: [vertex b, pixel c]"
        );
        assert_eq!(
            row_text(3, &rows[2]),
            "card time #3: 1.00 ms/frame, ours, 4.0 commands/frame, size not known: the title's copies of whole textures (CopyResource)"
        );
    }

    #[test]
    fn programs_are_named_from_their_container() {
        assert_eq!(program_name(b"\0\x01water_shading:CS_TransmissionVolumetrics_Tiled\0"), Some("CS_TransmissionVolumetrics_Tiled".into()));
        assert_eq!(program_name(b"..FFX_FSR4_PASS_3.."), Some("FFX_FSR4_PASS_3".into()));
        assert_eq!(program_name(b"xCS_RayMiss_de6b91a6 CS_A"), None);
        assert_eq!(program_name(b"\x00PS_Deferred\x00"), Some("PS_Deferred".into()));
        assert_eq!(program_name(b"nothing here"), None);
        assert_eq!(program_name(b""), None);
    }
}
