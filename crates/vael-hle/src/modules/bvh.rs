#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

use vael_loader::{ImportResolver, Provenance, Resolution};
use vael_pe::ImportSymbol;

pub const BUILDER_DLL: &str = "XboxBvhBuilder.dll";

const NAMES: [&str; 3] = [
    "?BuildRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList6@@IPEBUD3D12XBOX_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_BATCHED_DESC2@@@Z",
    "?GetRaytracingAccelerationStructurePrebuildInfo@XboxBvhBuilder@@QEAAXPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS@@PEBUD3D12XBOX_XDXR_STREAM_DESC@@PEAUD3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO@@@Z",
    "?CopyRaytracingAccelerationStructure@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList4@@_K1W4D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE@@@Z",
];
const BATCHED: usize = 0;
const PREBUILD: usize = 1;
const COPY: usize = 2;

static ORIGINALS: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];

pub const COMPACTED_SIZE: u32 = 0;
pub const CURRENT_SIZE: u32 = 3;
const PERFORM_UPDATE: u32 = 0x20;
const ALLOW_COMPACTION: u32 = 0x2;
const TOP_LEVEL: u32 = 0;
const COPY_COMPACT: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Inputs {
    pub kind: u32,
    pub flags: u32,
    pub count: u32,
    pub layout: u32,
    pub descs: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Postbuild {
    pub dest: u64,
    pub info: u32,
    pub pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Desc2 {
    pub dest: u64,
    pub inputs: Inputs,
    pub source: u64,
    pub scratch: u64,
    pub postbuilds: u32,
    pub pad: u32,
    pub postbuild: *const Postbuild,
    pub stream: [u64; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Prebuild {
    pub result_max: u64,
    pub scratch: u64,
    pub update_scratch: u64,
}

const _: () = assert!(size_of::<Inputs>() == 0x18);
const _: () = assert!(size_of::<Postbuild>() == 0x10);
const _: () = assert!(size_of::<Desc2>() == 0x50);
const _: () = assert!(std::mem::offset_of!(Desc2, inputs) == 0x08);
const _: () = assert!(std::mem::offset_of!(Desc2, source) == 0x20);
const _: () = assert!(std::mem::offset_of!(Desc2, postbuilds) == 0x30);
const _: () = assert!(std::mem::offset_of!(Desc2, postbuild) == 0x38);
const _: () = assert!(std::mem::offset_of!(Desc2, stream) == 0x40);
const _: () = assert!(size_of::<Prebuild>() == 0x18);

type Batched = unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *const Desc2);
type PrebuildInfo = unsafe extern "system" fn(*mut c_void, *const Inputs, *const [u64; 2], *mut Prebuild);
type Copy = unsafe extern "system" fn(*mut c_void, *mut c_void, u64, u64, u32);

fn builder_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("VAEL_BVH_BUILDER").is_some_and(|v| v == "1")
            && std::env::var_os("VAEL_BVH_SIZES_AT_BUILD").is_none_or(|v| v != "0")
    })
}

pub struct Interpose<'a> {
    pub inner: &'a dyn ImportResolver,
}

impl ImportResolver for Interpose<'_> {
    fn resolve(&self, dll: &str, symbol: &ImportSymbol) -> Resolution {
        let found = self.inner.resolve(dll, symbol);
        if !dll.eq_ignore_ascii_case(BUILDER_DLL) || !builder_on() {
            return found;
        }
        match (&found, symbol) {
            (&Resolution::Found { address, .. }, ImportSymbol::Name { name, .. }) => match interpose(name, address) {
                Some(ours) => Resolution::Found { address: ours, provenance: Provenance::Hle },
                None => found,
            },
            _ => found,
        }
    }
}

fn interpose(name: &str, original: usize) -> Option<usize> {
    let i = NAMES.iter().position(|n| *n == name)?;
    ORIGINALS[i].store(original, Relaxed);
    let ours = match i {
        BATCHED => batched as *const () as usize,
        COPY => copy as *const () as usize,
        _ => return None,
    };
    tracing::info!(
        name,
        original = format_args!("{original:#x}"),
        "ray-tracing structures: the title's import goes through ours (sizes for compaction are answered at the build)"
    );
    Some(ours)
}

fn original(i: usize) -> Option<*const ()> {
    let address = ORIGINALS[i].load(Relaxed);
    (address != 0).then_some(address as *const ())
}

pub struct Answered {
    pub descs: Vec<Desc2>,
    pub kept: Vec<Vec<Postbuild>>,
    pub answers: Vec<(u64, u64)>,
    pub left: usize,
}

pub fn postbuilds(desc: &Desc2) -> &[Postbuild] {
    if desc.postbuilds == 0 || desc.postbuild.is_null() {
        return &[];
    }
    unsafe { std::slice::from_raw_parts(desc.postbuild, desc.postbuilds as usize) }
}

pub fn sized(info: u32) -> bool {
    info == COMPACTED_SIZE || info == CURRENT_SIZE
}

pub fn answer(descs: &[Desc2], bound: &mut dyn FnMut(&Desc2) -> Option<u64>) -> Answered {
    let mut out = Answered { descs: descs.to_vec(), kept: Vec::with_capacity(descs.len()), answers: Vec::new(), left: 0 };
    for desc in descs {
        let all = postbuilds(desc);
        let asked: Vec<&Postbuild> = all.iter().filter(|p| sized(p.info) && p.dest != 0).collect();
        let size = if asked.is_empty() { None } else { bound(desc).filter(|&b| b > 0) };
        match size {
            Some(b) => {
                out.answers.extend(asked.iter().map(|p| (p.dest, b)));
                out.kept.push(all.iter().filter(|p| !(sized(p.info) && p.dest != 0)).copied().collect());
            }
            None => {
                out.left += asked.len();
                out.kept.push(all.to_vec());
            }
        }
    }
    for (desc, kept) in out.descs.iter_mut().zip(&out.kept) {
        desc.postbuilds = kept.len() as u32;
        desc.postbuild = if kept.is_empty() { std::ptr::null() } else { kept.as_ptr() };
    }
    out
}

pub fn store(answers: &[(u64, u64)]) {
    for &(dest, value) in answers {
        unsafe { (dest as *mut u64).write_unaligned(value) };
    }
}

pub fn bound_of(this: *mut c_void, prebuild: PrebuildInfo, desc: &Desc2) -> Option<u64> {
    let mut info = Prebuild::default();
    unsafe { prebuild(this, &desc.inputs, &desc.stream, &mut info) };
    (info.result_max > 0).then_some(info.result_max)
}

#[derive(Default)]
struct Counts {
    builds: AtomicU64,
    updates: AtomicU64,
    tops: AtomicU64,
    compactable: AtomicU64,
    answered: AtomicU64,
    answered_bytes: AtomicU64,
    left: AtomicU64,
    copies: AtomicU64,
    compactions: AtomicU64,
    calls: AtomicU64,
    matched: AtomicU64,
    moved: AtomicU64,
    unknown: AtomicU64,
}

static COUNTS: Counts = Counts {
    builds: AtomicU64::new(0),
    updates: AtomicU64::new(0),
    tops: AtomicU64::new(0),
    compactable: AtomicU64::new(0),
    answered: AtomicU64::new(0),
    answered_bytes: AtomicU64::new(0),
    left: AtomicU64::new(0),
    copies: AtomicU64::new(0),
    compactions: AtomicU64::new(0),
    calls: AtomicU64::new(0),
    matched: AtomicU64::new(0),
    moved: AtomicU64::new(0),
    unknown: AtomicU64::new(0),
};

const KEPT: usize = 8192;

#[derive(Default)]
pub struct Book {
    by: std::collections::HashMap<u64, (u64, u64, u64)>,
    order: std::collections::VecDeque<(u64, u64)>,
    seq: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Check {
    Matched,
    Moved,
    Unknown,
}

impl Book {
    pub fn note(&mut self, structure: u64, slot: u64, bound: u64) {
        self.seq += 1;
        self.by.insert(structure, (slot, bound, self.seq));
        self.order.push_back((structure, self.seq));
        while self.by.len() > KEPT || self.order.len() > 2 * KEPT {
            let Some((old, seq)) = self.order.pop_front() else { break };
            if self.by.get(&old).is_some_and(|e| e.2 == seq) {
                self.by.remove(&old);
            }
        }
    }

    pub fn check(&mut self, source: u64, read: &dyn Fn(u64) -> Option<u64>) -> Check {
        let Some((slot, bound, _)) = self.by.remove(&source) else { return Check::Unknown };
        if read(slot) == Some(bound) { Check::Matched } else { Check::Moved }
    }

    pub fn len(&self) -> usize {
        self.by.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by.is_empty()
    }
}

static BOOK: Mutex<Option<Book>> = Mutex::new(None);

fn book<T>(f: impl FnOnce(&mut Book) -> T) -> T {
    let mut b = BOOK.lock().unwrap_or_else(|e| e.into_inner());
    f(b.get_or_insert_with(Book::default))
}

pub fn noted(descs: &[Desc2], done: &Answered, book: &mut Book) {
    for d in descs {
        for p in postbuilds(d).iter().filter(|p| p.info == COMPACTED_SIZE && p.dest != 0) {
            if let Some(&(_, bound)) = done.answers.iter().find(|a| a.0 == p.dest) {
                book.note(d.dest, p.dest, bound);
            }
        }
    }
}

fn read_slot(at: u64) -> Option<u64> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, VirtualQuery};
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        let n = unsafe { VirtualQuery(at as *const c_void, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
        let end = info.BaseAddress as u64 + info.RegionSize as u64;
        if n == 0 || info.State != MEM_COMMIT || info.Protect & (PAGE_NOACCESS | PAGE_GUARD) != 0 || at + 8 > end {
            return None;
        }
    }
    Some(unsafe { (at as *const u64).read_unaligned() })
}

static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);

fn count(descs: &[Desc2], done: &Answered) {
    COUNTS.calls.fetch_add(1, Relaxed);
    for d in descs {
        COUNTS.builds.fetch_add(1, Relaxed);
        if d.inputs.flags & PERFORM_UPDATE != 0 {
            COUNTS.updates.fetch_add(1, Relaxed);
        }
        if d.inputs.kind == TOP_LEVEL {
            COUNTS.tops.fetch_add(1, Relaxed);
        }
        if d.inputs.flags & ALLOW_COMPACTION != 0 {
            COUNTS.compactable.fetch_add(1, Relaxed);
        }
    }
    COUNTS.answered.fetch_add(done.answers.len() as u64, Relaxed);
    COUNTS.answered_bytes.fetch_add(done.answers.iter().map(|a| a.1).sum::<u64>(), Relaxed);
    COUNTS.left.fetch_add(done.left as u64, Relaxed);
    report();
}

fn report() {
    let now = std::time::Instant::now();
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let since = *last.get_or_insert(now);
    let secs = now.duration_since(since).as_secs_f64();
    if secs < 10.0 {
        return;
    }
    *last = Some(now);
    let take = |a: &AtomicU64| a.swap(0, Relaxed);
    let (calls, builds, updates, tops, compactable) =
        (take(&COUNTS.calls), take(&COUNTS.builds), take(&COUNTS.updates), take(&COUNTS.tops), take(&COUNTS.compactable));
    let (answered, bytes, left) = (take(&COUNTS.answered), take(&COUNTS.answered_bytes), take(&COUNTS.left));
    let (copies, compactions) = (take(&COUNTS.copies), take(&COUNTS.compactions));
    let (matched, moved, unknown) = (take(&COUNTS.matched), take(&COUNTS.moved), take(&COUNTS.unknown));
    let [noted, carried, differed, checked] = list_counts();
    tracing::info!(
        "ray-tracing structure builds: {:.1} a second in {:.1} calls ({:.1} updates in place, {:.1} rebuilt; {:.1} top level; {:.1} that allow compaction); \
         sizes asked for compaction answered at the build {:.1} a second ({:.2} MB a second, the prebuild bound), left to the card {}; \
         copies {:.1} a second, {:.1} of them compactions; at the compactions since the last line: {} slots held the size answered for their source,          {} held a later build's by then, {} sources were never answered here; sizes put in their lists {}, carried by the title's copies out of the slots {},          of {} such slots looked at when their list was submitted {} held another size by then (what those copies took before)",
        builds as f64 / secs,
        calls as f64 / secs,
        updates as f64 / secs,
        builds.saturating_sub(updates) as f64 / secs,
        tops as f64 / secs,
        compactable as f64 / secs,
        answered as f64 / secs,
        bytes as f64 / secs / (1u64 << 20) as f64,
        left,
        copies as f64 / secs,
        compactions as f64 / secs,
        matched,
        moved,
        unknown,
        noted,
        carried,
        checked,
        differed,
    );
}

extern "system" fn batched(this: *mut c_void, list: *mut c_void, count_: u32, descs: *const Desc2) {
    let Some(build) = original(BATCHED) else { return };
    let build = unsafe { std::mem::transmute::<*const (), Batched>(build) };
    let prebuild = original(PREBUILD).map(|p| unsafe { std::mem::transmute::<*const (), PrebuildInfo>(p) });
    if descs.is_null() || count_ == 0 || prebuild.is_none() {
        unsafe { build(this, list, count_, descs) };
        return;
    }
    let all = unsafe { std::slice::from_raw_parts(descs, count_ as usize) };
    let prebuild = prebuild.unwrap_or_else(|| unreachable!());
    let done = answer(all, &mut |d| bound_of(this, prebuild, d));
    store(&done.answers);
    book(|b| noted(all, &done, b));
    unsafe { build(this, list, count_, done.descs.as_ptr()) };
    in_list(list, &done.answers);
    count(all, &done);
}

fn in_list(list: *mut c_void, answers: &[(u64, u64)]) {
    #[cfg(windows)]
    for &(dest, value) in answers {
        vael_gpu::list::answer_size(list.cast_const().cast(), dest, value);
    }
    #[cfg(not(windows))]
    let _ = (list, answers);
}

fn list_counts() -> [u64; 4] {
    #[cfg(windows)]
    {
        vael_gpu::list::SIZE_ANSWERS.each_ref().map(|a| a.swap(0, Relaxed))
    }
    #[cfg(not(windows))]
    {
        [0; 4]
    }
}

extern "system" fn copy(this: *mut c_void, list: *mut c_void, dest: u64, source: u64, mode: u32) {
    COUNTS.copies.fetch_add(1, Relaxed);
    if mode == COPY_COMPACT {
        COUNTS.compactions.fetch_add(1, Relaxed);
        let which = match book(|b| b.check(source, &read_slot)) {
            Check::Matched => &COUNTS.matched,
            Check::Moved => &COUNTS.moved,
            Check::Unknown => &COUNTS.unknown,
        };
        which.fetch_add(1, Relaxed);
    }
    let Some(original) = original(COPY) else { return };
    unsafe { std::mem::transmute::<*const (), Copy>(original)(this, list, dest, source, mode) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn desc(dest: u64, flags: u32, postbuild: &[Postbuild]) -> Desc2 {
        Desc2 {
            dest,
            inputs: Inputs { kind: 1, flags, count: 3, layout: 0, descs: 0x1234_0000 },
            source: 0,
            scratch: 0x9900_0000,
            postbuilds: postbuild.len() as u32,
            pad: 0,
            postbuild: if postbuild.is_empty() { std::ptr::null() } else { postbuild.as_ptr() },
            stream: [0, 0],
        }
    }

    thread_local! {
        static SEEN: RefCell<Vec<(u64, Vec<Postbuild>)>> = const { RefCell::new(Vec::new()) };
        static ASKED: RefCell<Vec<Inputs>> = const { RefCell::new(Vec::new()) };
    }

    unsafe extern "system" fn fake_build(_: *mut c_void, _: *mut c_void, n: u32, descs: *const Desc2) {
        let all = unsafe { std::slice::from_raw_parts(descs, n as usize) };
        SEEN.with(|s| s.borrow_mut().extend(all.iter().map(|d| (d.dest, postbuilds(d).to_vec()))));
    }

    unsafe extern "system" fn fake_prebuild(_: *mut c_void, inputs: *const Inputs, stream: *const [u64; 2], out: *mut Prebuild) {
        let inputs = unsafe { *inputs };
        assert_eq!(unsafe { *stream }, [0x51, 0x52]);
        ASKED.with(|a| a.borrow_mut().push(inputs));
        unsafe { (*out).result_max = 0x1000 * u64::from(inputs.count) };
    }

    #[test]
    fn the_layout_is_the_builders() {
        assert_eq!(size_of::<Desc2>(), 0x50);
        assert_eq!(std::mem::offset_of!(Desc2, postbuild), 0x38);
        assert_eq!(std::mem::offset_of!(Desc2, stream), 0x40);
    }

    #[test]
    fn a_compacted_size_is_there_when_the_build_returns() {
        let mut slot = 0xDEAD_BEEFu64;
        let pb = [Postbuild { dest: &raw mut slot as u64, info: COMPACTED_SIZE, pad: 0 }];
        let mut d = desc(0x7000_0000, ALLOW_COMPACTION, &pb);
        d.stream = [0x51, 0x52];
        let done = answer(&[d], &mut |d| bound_of(std::ptr::null_mut(), fake_prebuild, d));
        store(&done.answers);
        assert_eq!(slot, 0x3000);
        assert_eq!(done.descs[0].postbuilds, 0);
        assert!(done.descs[0].postbuild.is_null());
        assert_eq!(done.left, 0);
        ASKED.with(|a| assert_eq!(a.borrow().as_slice(), [d.inputs]));
    }

    #[test]
    fn a_slot_reused_by_the_next_structure_holds_the_next_ones_size() {
        let mut slot = 0u64;
        let at = &raw mut slot as u64;
        let first = [Postbuild { dest: at, info: COMPACTED_SIZE, pad: 0 }];
        let mut a = desc(0x7000_0000, ALLOW_COMPACTION, &first);
        a.inputs.count = 2;
        let done_a = answer(&[a], &mut |d| Some(0x1000 * u64::from(d.inputs.count)));
        store(&done_a.answers);
        assert_eq!(slot, 0x2000);
        let second = [Postbuild { dest: at, info: COMPACTED_SIZE, pad: 0 }];
        let mut b = desc(0x7100_0000, ALLOW_COMPACTION, &second);
        b.inputs.count = 7;
        let done_b = answer(&[b], &mut |d| Some(0x1000 * u64::from(d.inputs.count)));
        store(&done_b.answers);
        assert_eq!(slot, 0x7000);
        for done in [&done_a, &done_b] {
            assert!(done.descs.iter().all(|d| postbuilds(d).iter().all(|p| p.dest != at)), "nothing on the card writes the slot afterwards");
        }
        assert_eq!(slot, 0x7000);
    }

    #[test]
    fn other_postbuild_info_stays_with_the_card() {
        let (mut c, mut s, mut cur) = (0u64, 0u64, 0u64);
        let pb = [
            Postbuild { dest: &raw mut s as u64, info: 2, pad: 0 },
            Postbuild { dest: &raw mut c as u64, info: COMPACTED_SIZE, pad: 0 },
            Postbuild { dest: &raw mut cur as u64, info: CURRENT_SIZE, pad: 0 },
            Postbuild { dest: 0x40, info: 0x10, pad: 0 },
        ];
        let d = desc(0x7000_0000, 0, &pb);
        let done = answer(&[d], &mut |_| Some(0x4000));
        store(&done.answers);
        assert_eq!((c, cur, s), (0x4000, 0x4000, 0));
        assert_eq!(postbuilds(&done.descs[0]), [pb[0], pb[3]]);
        assert_eq!(postbuilds(&d).len(), 4, "the title's own descriptions are left as they are");
    }

    #[test]
    fn a_compaction_copy_is_checked_against_the_answer() {
        let (mut sa, mut sb) = (0u64, 0u64);
        let pa = [Postbuild { dest: &raw mut sa as u64, info: COMPACTED_SIZE, pad: 0 }];
        let pb = [Postbuild { dest: &raw mut sb as u64, info: COMPACTED_SIZE, pad: 0 }];
        let mut a = desc(0x7000_0000, ALLOW_COMPACTION, &pa);
        a.inputs.count = 2;
        let b = desc(0x7100_0000, ALLOW_COMPACTION, &pb);
        let mut book = Book::default();
        let descs = [a, b];
        let done = answer(&descs, &mut |d| Some(0x1000 * u64::from(d.inputs.count)));
        store(&done.answers);
        noted(&descs, &done, &mut book);
        assert_eq!(book.len(), 2);
        let read = |at: u64| read_slot(at);
        assert_eq!(book.check(0x7000_0000, &read), Check::Matched);
        sb = 0x9999;
        assert_eq!(book.check(0x7100_0000, &read), Check::Moved);
        assert_eq!(book.check(0x7000_0000, &read), Check::Unknown);
        assert_eq!(book.check(0x7200_0000, &read), Check::Unknown);
        assert!(book.is_empty());
        let _ = (sa, sb);
    }

    #[test]
    fn the_book_keeps_a_bounded_number() {
        let mut book = Book::default();
        for i in 0..(KEPT as u64 + 100) {
            book.note(0x1_0000_0000 + i * 256, 0x5000, i);
        }
        assert_eq!(book.len(), KEPT);
        assert_eq!(book.check(0x1_0000_0000, &|_| Some(0)), Check::Unknown);
    }

    #[test]
    fn without_a_bound_the_card_answers_as_before() {
        let mut slot = 5u64;
        let pb = [Postbuild { dest: &raw mut slot as u64, info: COMPACTED_SIZE, pad: 0 }];
        let d = desc(0x7000_0000, ALLOW_COMPACTION, &pb);
        let done = answer(&[d], &mut |_| None);
        store(&done.answers);
        assert_eq!(slot, 5);
        assert_eq!(done.left, 1);
        assert_eq!(postbuilds(&done.descs[0]), pb);
    }

    #[test]
    fn the_hook_passes_every_build_on_in_order() {
        let (mut x, mut y) = (0u64, 0u64);
        let pa = [Postbuild { dest: &raw mut x as u64, info: COMPACTED_SIZE, pad: 0 }];
        let pb = [Postbuild { dest: &raw mut y as u64, info: COMPACTED_SIZE, pad: 0 }];
        let mut a = desc(0x7000_0000, ALLOW_COMPACTION, &pa);
        let mut b = desc(0x7200_0000, ALLOW_COMPACTION | PERFORM_UPDATE, &pb);
        a.stream = [0x51, 0x52];
        b.stream = [0x51, 0x52];
        b.inputs.count = 9;
        ORIGINALS[BATCHED].store(fake_build as *const () as usize, Relaxed);
        ORIGINALS[PREBUILD].store(fake_prebuild as *const () as usize, Relaxed);
        let descs = [a, b];
        batched(std::ptr::null_mut(), std::ptr::null_mut(), 2, descs.as_ptr());
        assert_eq!((x, y), (0x3000, 0x9000));
        SEEN.with(|s| {
            let s = s.borrow();
            assert_eq!(s.iter().map(|e| e.0).collect::<Vec<_>>(), [0x7000_0000, 0x7200_0000]);
            assert!(s.iter().all(|e| e.1.is_empty()));
        });
        ORIGINALS[BATCHED].store(0, Relaxed);
        ORIGINALS[PREBUILD].store(0, Relaxed);
    }
}
