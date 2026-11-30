//! List calls that only write down their arguments (`VAEL_THIN=1`); what
//! they mean is worked out by threads of ours, beside the title's.
//!
//! Why: the title makes 45,000 to 60,000 list calls a frame. Each was
//! translated inside the call, 3.5 us of it, 160 to 190 ms of processor time a
//! frame on the title's five recording threads; its own code between the calls
//! is a tenth of that. Nothing else of the title's frame could go on
//! meanwhile: recording took 55 of 65 ms, and behind it the card stood idle
//! for half the frame (timeline waits-3). On the console such a call writes a
//! few words into the list's memory and the card reads them when the list
//! runs. So it is here now: a call appends its arguments (and copies of what
//! they point at) to a stream of words; threads of ours run the stream, call
//! by call and in order, through the list methods there were before, on a list
//! of ours ([`Recording::back`]) that the title never sees. They begin while
//! the title still records (every [`CHUNK`] words are handed over), several
//! lists at a time. A submission goes into the line of submissions
//! (`crate::queue::behind`) as it was made, by the recordings' names; the
//! thread that serves the line goes on with it when they are translated.
//!
//! What may be looked at later than before, and why that is all right: all
//! that the card of the console looks at when the list runs (descriptor heaps,
//! constants, upload memory, indirect arguments): it must stay as it is until
//! the list has run, and no fence behind the list is set before. What D3D12
//! reads at the call is copied at the call: the arrays and structures passed,
//! and the render target and depth views, whose slots may be written again
//! right after. Objects named (pipelines, resources) must live until the list
//! has run; a recording the title resets or releases without submitting it is
//! not run any further.

use super::*;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use crate::descriptor::RtvRecord;
use crate::draw::{IndexView, VertexView};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT;

/// Words after which a stream is handed to the translating threads.
const CHUNK: usize = 1024;

/// Whether list calls are only written down (`VAEL_THIN=1`; needs the line
/// of submissions, which it turns on).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        wanted() && crate::host::host().is_some() && crate::queue::line_on() && {
            start();
            true
        }
    })
}

/// Whether it is asked for.
pub(crate) fn wanted() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VAEL_THIN").is_some_and(|v| v == "1"))
}

/// What a title list keeps: the recording being written and the words of it
/// not handed over yet.
#[derive(Default)]
pub(super) struct Front {
    recording: Option<Arc<Recording>>,
    words: Vec<u64>,
    closed: bool,
    submitted: bool,
    tables: Tables,
}

const TABLE_SLOTS: usize = 32;

#[derive(Default)]
struct Tables {
    handles: [[u64; TABLE_SLOTS]; 2],
    known: [u32; 2],
    fresh: bool,
    skipped: u64,
    done: u64,
}

fn table_same_skip() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VAEL_TABLE_SAME_SKIP").is_some_and(|v| v == "1");
        if on {
            tracing::info!("a descriptor table bound again with the handle its slot holds, with only binds and draws since a bind, is not written down (VAEL_TABLE_SAME_SKIP=1)");
        }
        on
    })
}

static TABLE_SKIPS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

impl Tables {
    fn forget(&mut self, compute: usize, slot: u64) {
        if let Some(bit) = 1u32.checked_shl(slot.min(u64::from(u32::MAX)) as u32) {
            self.known[compute] &= !bit;
        }
    }

    fn skips(&mut self, op: u64, args: &[u64]) -> bool {
        let slot = args.first().map_or(u64::MAX, |&w| w & 0xffff_ffff);
        let table = match op {
            n if n == Plain::GRAPHICS_TABLE as u64 => Some(0),
            n if n == Plain::COMPUTE_TABLE as u64 => Some(1),
            _ => None,
        };
        if let Some(c) = table {
            let handle = args.get(1).copied().unwrap_or(0);
            let s = slot as usize;
            if s < TABLE_SLOTS {
                if self.fresh && self.known[c] >> s & 1 != 0 && self.handles[c][s] == handle {
                    self.skipped += 1;
                    return true;
                }
                self.handles[c][s] = handle;
                self.known[c] |= 1 << s;
            }
            self.done += 1;
            self.fresh = true;
            return false;
        }
        match op {
            n if n == Plain::GRAPHICS_VIEW as u64 || n == Plain::GRAPHICS_CONSTANT as u64 || n == GRAPHICS_CONSTANTS => {
                self.forget(0, slot);
                self.fresh = true;
            }
            n if n == Plain::COMPUTE_VIEW as u64 || n == Plain::COMPUTE_CONSTANT as u64 || n == COMPUTE_CONSTANTS => {
                self.forget(1, slot);
                self.fresh = true;
            }
            n if n == Plain::SET_PIPELINE as u64
                || n == Plain::DRAW as u64
                || n == Plain::DRAW_INDEXED as u64
                || n == Plain::DISPATCH as u64
                || n == HEAPS
                || n == INDEX_BUFFER
                || n == VERTEX_BUFFERS =>
            {
                self.fresh = true;
            }
            UPLOAD => {}
            RESET | EXTERNAL => {
                self.known = [0; 2];
                self.fresh = false;
            }
            _ => self.fresh = false,
        }
        false
    }

    fn told(&mut self) {
        if self.skipped + self.done > 0 {
            TABLE_SKIPS[0].fetch_add(std::mem::take(&mut self.skipped), Relaxed);
            TABLE_SKIPS[1].fetch_add(std::mem::take(&mut self.done), Relaxed);
        }
    }
}

impl Drop for Front {
    fn drop(&mut self) {
        self.leave();
    }
}

impl Front {
    /// Lets go of the recording there is: one never submitted is not run any
    /// further.
    fn leave(&mut self) {
        if let Some(recording) = self.recording.take()
            && !self.submitted
        {
            recording.abandoned.store(true, Release);
        }
        self.words.clear();
    }

    /// Begins a recording, with `pipeline` bound.
    pub(super) fn begin(&mut self, kind: u32, pipeline: This) {
        self.leave();
        self.recording = Some(Arc::new(Recording::new(kind)));
        self.closed = false;
        self.submitted = false;
        self.put(RESET, &[pipeline as u64]);
    }

    #[inline]
    fn put(&mut self, op: u64, args: &[u64]) {
        if self.closed || self.recording.is_none() {
            return;
        }
        if table_same_skip() && self.tables.skips(op, args) {
            return;
        }
        self.words.push(op | (args.len() as u64) << 16);
        self.words.extend_from_slice(args);
        if self.words.len() >= CHUNK {
            self.hand_over();
        }
    }

    /// [`Self::put`] of some words and then the bytes of some things.
    fn put_with(&mut self, op: u64, args: &[u64], blobs: &[&[u8]]) {
        if self.closed || self.recording.is_none() {
            return;
        }
        if table_same_skip() {
            self.tables.skips(op, args);
        }
        let at = self.words.len();
        self.words.push(0);
        self.words.extend_from_slice(args);
        for blob in blobs {
            let from = self.words.len();
            self.words.resize(from + blob.len().div_ceil(8), 0);
            // SAFETY: the words just made hold the bytes; plain data.
            unsafe {
                std::ptr::copy_nonoverlapping(blob.as_ptr(), self.words.as_mut_ptr().add(from).cast(), blob.len())
            };
        }
        let len = (self.words.len() - at - 1) as u64;
        self.words[at] = op | len << 16;
        if self.words.len() >= CHUNK {
            self.hand_over();
        }
    }

    fn hand_over(&mut self) {
        let Some(recording) = &self.recording else { return };
        if self.words.is_empty() {
            return;
        }
        let fresh = held(&WORDS).pop().unwrap_or_else(|| Vec::with_capacity(CHUNK + 256));
        let words = std::mem::replace(&mut self.words, fresh);
        CHUNKS.fetch_add(1, Relaxed);
        let schedule = {
            let mut inner = held(&recording.inner);
            inner.chunks.push_back(words);
            !std::mem::replace(&mut inner.scheduled, true)
        };
        if schedule {
            held(&READY).push_back(recording.clone());
            WORK.notify_one();
        }
    }

    fn close(&mut self) {
        if self.closed {
            return;
        }
        self.put(CLOSE, &[]);
        self.closed = true;
        self.tables.told();
        self.hand_over();
    }
}

/// Streams' memory to use again.
static WORDS: Mutex<Vec<Vec<u64>>> = Mutex::new(Vec::new());
/// Recordings with words to translate.
static READY: Mutex<VecDeque<Arc<Recording>>> = Mutex::new(VecDeque::new());
static WORK: Condvar = Condvar::new();
/// Lists of ours nobody uses, closed.
static BACKS: Mutex<Vec<usize>> = Mutex::new(Vec::new());
/// Since the last line of the log: streams handed over; calls translated and
/// the microseconds that took (all threads), recordings translated, and
/// recordings let go of in the middle.
static CHUNKS: AtomicU64 = AtomicU64::new(0);
static STATS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static PARKED: Mutex<Vec<Arc<Recording>>> = Mutex::new(Vec::new());
static PARKED_N: AtomicU64 = AtomicU64::new(0);
static PENDING: AtomicU64 = AtomicU64::new(0);
static HELD_BACK: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static HELD_WHY: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
const HELD_BACK_MOST_US: u64 = 250_000;
const STAMPS: usize = 64;
static PENDING_AT: [AtomicU64; STAMPS] = [const { AtomicU64::new(0) }; STAMPS];
static SUBMIT_SEQ: AtomicU64 = AtomicU64::new(0);
const SHORT: u8 = 1;
const FIRST_PENDING: u8 = 2;

const OP_SLOTS: usize = 64;
static OPS: [AtomicU64; OP_SLOTS] = [const { AtomicU64::new(0) }; OP_SLOTS];
static BUSY: Mutex<Busy> = Mutex::new(Busy { active: 0, since_us: 0, wall_us: 0, most: 0 });
static READY_PICKS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

pub(crate) struct Busy {
    active: u32,
    since_us: u64,
    wall_us: u64,
    most: u32,
}

impl Busy {
    pub(crate) fn begin(&mut self, now_us: u64) {
        if self.active == 0 {
            self.since_us = now_us;
        }
        self.active += 1;
        self.most = self.most.max(self.active);
    }

    pub(crate) fn end(&mut self, now_us: u64) {
        self.active = self.active.saturating_sub(1);
        if self.active == 0 {
            self.wall_us += now_us.saturating_sub(self.since_us);
        }
    }

    pub(crate) fn take(&mut self, now_us: u64) -> (u64, u32) {
        if self.active > 0 {
            self.wall_us += now_us.saturating_sub(self.since_us);
            self.since_us = now_us;
        }
        let taken = (self.wall_us, self.most);
        self.wall_us = 0;
        self.most = self.active;
        taken
    }
}

const OTHER_NAMES: [&str; 18] = [
    "RESET",
    "CLOSE",
    "UPLOAD",
    "BARRIER",
    "BARRIER_GROUPS",
    "VIEWPORTS",
    "SCISSORS",
    "BLEND_FACTOR",
    "HEAPS",
    "COMPUTE_CONSTANTS",
    "GRAPHICS_CONSTANTS",
    "INDEX_BUFFER",
    "VERTEX_BUFFERS",
    "TARGETS",
    "CLEAR_RTV",
    "CLEAR_DSV",
    "COPY_TEXTURE",
    "EXTERNAL",
];

fn op_name(op: u64) -> &'static str {
    let op = op as usize;
    PLAIN_NAMES.get(op).or_else(|| OTHER_NAMES.get(op.wrapping_sub(Plain::END as usize))).copied().unwrap_or("OTHER")
}

fn tally(counts: &mut [u32; OP_SLOTS], op: u64) {
    counts[(op as usize).min(OP_SLOTS - 1)] += 1;
}

fn tallied(counts: &[u32; OP_SLOTS]) {
    for (slot, &n) in OPS.iter().zip(counts) {
        if n != 0 {
            slot.fetch_add(u64::from(n), Relaxed);
        }
    }
}

fn ops_text(per_frame: &[f64]) -> String {
    let mut by: Vec<(usize, f64)> = per_frame.iter().copied().enumerate().filter(|&(_, n)| n > 0.0).collect();
    by.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    by.iter().map(|&(op, n)| format!("{} {n:.0}", op_name(op as u64))).collect::<Vec<_>>().join(", ")
}

fn submit_order() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VAEL_THIN_SUBMIT_ORDER").is_some_and(|v| v == "1");
        if on {
            tracing::info!("lists to translate are taken oldest submitted first, those not submitted after them as they came (VAEL_THIN_SUBMIT_ORDER=1)");
        }
        on
    })
}

fn next_ready(orders: impl Iterator<Item = u64>) -> Option<usize> {
    let mut best: Option<(usize, u64)> = None;
    for (at, order) in orders.enumerate() {
        if best.is_none_or(|(_, least)| order < least) {
            best = Some((at, order));
        }
    }
    best.map(|(at, _)| at)
}

fn take_ready(ready: &mut VecDeque<Arc<Recording>>, by_order: bool) -> Option<Arc<Recording>> {
    if !by_order || ready.len() < 2 {
        return ready.pop_front();
    }
    let at = next_ready(ready.iter().map(|r| r.order()))?;
    READY_PICKS[usize::from(at != 0)].fetch_add(1, Relaxed);
    ready.remove(at)
}

fn gate() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VAEL_THIN_GATE").is_none_or(|v| v != "0"))
}

fn gated(first: bool, free: u32, all: u32, pending: bool) -> u8 {
    if first || all == 0 {
        return 0;
    }
    let scale = all.min(crate::descriptor::host::DYNAMIC);
    if free < scale / 4 {
        SHORT
    } else if pending && free < scale / 8 * 5 {
        FIRST_PENDING
    } else {
        0
    }
}

fn first_pending(total: u64, gone: u64, put: u64, at: impl Fn(u64) -> u64) -> u64 {
    let last = put.min(gone.saturating_add(STAMPS as u64 - 1));
    let later: u64 = (gone.saturating_add(1)..=last).map(at).sum();
    total.saturating_sub(later)
}

fn pending_at(frame: u64) -> u64 {
    PENDING_AT[frame as usize % STAMPS].load(Relaxed)
}

struct Gate {
    on: bool,
    gone: u64,
    free: u32,
    all: u32,
    pending: bool,
    now: u64,
}

impl Gate {
    fn now() -> Gate {
        if !gate() {
            return Gate { on: false, gone: 0, free: 0, all: 0, pending: false, now: 0 };
        }
        let (put, gone) = crate::queue::presents();
        let (free, all) = crate::descriptor::host::dynamic_room();
        let pending = first_pending(PENDING.load(Relaxed), gone, put, pending_at) > 0;
        Gate { on: true, gone, free, all, pending, now: crate::host::now_us() }
    }
}

fn held<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One recording of a title list: what was written of it and not translated
/// yet, and the list of ours it goes to.
pub(crate) struct Recording {
    kind: u32,
    inner: Mutex<Inner>,
    /// Translated to its end.
    done: AtomicBool,
    moved: Condvar,
    abandoned: AtomicBool,
    submitted: AtomicBool,
    frame: AtomicU64,
    wanted: AtomicBool,
    parked: AtomicU64,
    seq: AtomicU64,
}

#[derive(Default)]
struct Inner {
    chunks: VecDeque<Vec<u64>>,
    /// Streams translated (commands may name places in them until the end).
    kept: Vec<Vec<u64>>,
    /// It is among [`READY`] or being translated.
    scheduled: bool,
    /// The list of ours (0: none yet).
    back: usize,
    /// That list was closed by the stream.
    closed: bool,
    pending: bool,
    pending_frame: u64,
}

impl Inner {
    fn unpend(&mut self) {
        if std::mem::take(&mut self.pending) {
            PENDING_AT[self.pending_frame as usize % STAMPS].fetch_sub(1, Relaxed);
            PENDING.fetch_sub(1, Relaxed);
        }
    }
}

impl Recording {
    fn new(kind: u32) -> Self {
        Recording {
            kind,
            inner: Mutex::default(),
            done: AtomicBool::new(false),
            moved: Condvar::new(),
            abandoned: AtomicBool::new(false),
            submitted: AtomicBool::new(false),
            frame: AtomicU64::new(0),
            wanted: AtomicBool::new(false),
            parked: AtomicU64::new(0),
            seq: AtomicU64::new(0),
        }
    }

    fn submit(&self) {
        let mut inner = held(&self.inner);
        let frame = crate::queue::presents().0;
        self.frame.store(frame, Release);
        if self.seq.load(Relaxed) == 0 {
            self.seq.store(SUBMIT_SEQ.fetch_add(1, Relaxed) + 1, Release);
        }
        self.submitted.store(true, Release);
        if !self.done() && !inner.pending {
            inner.pending = true;
            inner.pending_frame = frame;
            PENDING_AT[frame as usize % STAMPS].fetch_add(1, Relaxed);
            PENDING.fetch_add(1, Relaxed);
        }
    }

    fn order(&self) -> u64 {
        match self.seq.load(Acquire) {
            0 => u64::MAX,
            n => n,
        }
    }

    fn hold(&self, g: &Gate) -> u8 {
        if !g.on || self.abandoned.load(Acquire) || self.wanted.load(Acquire) {
            return 0;
        }
        let submitted = self.submitted.load(Acquire);
        let first = submitted && g.gone >= self.frame.load(Acquire);
        let why = gated(first, g.free, g.all, g.pending);
        if why == 0 {
            return 0;
        }
        let since = self.parked.load(Relaxed);
        if submitted && since != 0 && g.now.saturating_sub(since) > HELD_BACK_MOST_US { 0 } else { why }
    }

    fn park(self: &Arc<Self>, why: u8) {
        if self.parked.load(Relaxed) == 0 {
            self.parked.store(crate::host::now_us().max(1), Relaxed);
            HELD_BACK[0].fetch_add(1, Relaxed);
            if let Some(n) = HELD_WHY.get(usize::from(why).wrapping_sub(1)) {
                n.fetch_add(1, Relaxed);
            }
        }
        let mut parked = held(&PARKED);
        parked.push(self.clone());
        PARKED_N.store(parked.len() as u64, Relaxed);
    }

    pub(crate) fn done(&self) -> bool {
        self.done.load(Acquire)
    }

    /// Waits until it is translated.
    pub(crate) fn wait(&self) {
        self.wanted.store(true, Release);
        moved();
        let mut inner = held(&self.inner);
        while !self.done() {
            inner = self.moved.wait(inner).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// The list of ours it went to (null: it was never begun).
    pub(crate) fn back(&self) -> This {
        held(&self.inner).back as This
    }

    fn run(self: &Arc<Self>) {
        self.run_with(translate_of);
    }

    fn run_with(self: &Arc<Self>, mut step: impl FnMut(&Recording, This, &[u64]) -> (u64, bool)) -> u64 {
        let mut ran = 0u64;
        loop {
            let (chunk, back) = {
                let mut inner = held(&self.inner);
                if !inner.chunks.is_empty() {
                    let why = self.hold(&Gate::now());
                    if why != 0 {
                        drop(inner);
                        self.park(why);
                        return ran;
                    }
                }
                let Some(chunk) = inner.chunks.pop_front() else {
                    inner.scheduled = false;
                    return ran;
                };
                let since = self.parked.swap(0, Relaxed);
                if since != 0 {
                    HELD_BACK[1].fetch_add(crate::host::now_us().saturating_sub(since), Relaxed);
                }
                if inner.back == 0 {
                    inner.back = back_list(self.kind) as usize;
                }
                ran += 1;
                (chunk, inner.back as This)
            };
            let began = std::time::Instant::now();
            held(&BUSY).begin(crate::host::now_us());
            crate::list::slowest::begin();
            let (calls, closed) = step(self, back, &chunk);
            crate::host::retire_flush();
            crate::list::slowest::end(began.elapsed().as_micros() as u64, calls, self.kind);
            held(&BUSY).end(crate::host::now_us());
            STATS[0].fetch_add(calls, Relaxed);
            STATS[1].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
            let mut inner = held(&self.inner);
            inner.kept.push(chunk);
            if closed {
                inner.closed = true;
                inner.unpend();
                let kept = std::mem::take(&mut inner.kept);
                self.done.store(true, Release);
                self.moved.notify_all();
                drop(inner);
                give_back(kept);
                STATS[2].fetch_add(1, Relaxed);
                crate::queue::line_moved();
            }
        }
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        let inner = self.inner.get_mut().unwrap_or_else(|e| e.into_inner());
        inner.unpend();
        give_back(inner.chunks.drain(..).chain(std::mem::take(&mut inner.kept)).collect());
        if inner.back != 0 {
            if !inner.closed {
                // Left in the middle.
                STATS[3].fetch_add(1, Relaxed);
                super::close(inner.back as This);
            }
            held(&BACKS).push(inner.back);
        }
    }
}

fn give_back(streams: Vec<Vec<u64>>) {
    let mut words = held(&WORDS);
    for mut s in streams {
        if words.len() < 1024 && s.capacity() <= 16 * CHUNK {
            s.clear();
            words.push(s);
        }
    }
}

/// A list of ours, closed.
fn back_list(kind: u32) -> This {
    let compute = super::host_compute(kind);
    let found = {
        let mut backs = held(&BACKS);
        backs
            .iter()
            .rposition(|&b| unsafe { (*(b as *const List)).host.as_ref().is_none_or(|h| h.compute == compute) })
            .map(|at| backs.swap_remove(at))
    };
    if let Some(back) = found {
        // SAFETY: a list of ours nobody uses.
        unsafe { (*(back as *mut List)).kind = kind };
        return back as This;
    }
    let list: This = Box::into_raw(super::boxed(kind, std::ptr::null(), false)).cast_const().cast();
    super::close(list);
    list
}

fn start() {
    let threads = std::env::var("VAEL_THIN_THREADS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(8usize).clamp(1, 32);
    for i in 0..threads {
        let worker = move || {
            crate::cores::keep_many_on_fast_cores("vael-list");
            crate::queue::no_drain_here();
            crate::host::memwait::translates_lists();
            loop {
                let recording = loop {
                    if let Some(r) = unparked() {
                        break r;
                    }
                    let mut ready = held(&READY);
                    if let Some(r) = take_ready(&mut ready, submit_order()) {
                        break r;
                    }
                    if PARKED_N.load(Relaxed) > 0 {
                        drop(WORK.wait_timeout(ready, std::time::Duration::from_millis(1)).unwrap_or_else(|e| e.into_inner()));
                    } else {
                        drop(WORK.wait(ready).unwrap_or_else(|e| e.into_inner()));
                    }
                };
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| recording.run())).is_err() {
                    crate::host::fail(format_args!("a thread that translates lists panicked"));
                }
            }
        };
        if let Err(e) = std::thread::Builder::new().name(format!("vael-list-{i}")).spawn(worker) {
            tracing::warn!(error = %e, "a thread less to translate lists");
        }
    }
    tracing::info!(threads, "list calls are written down and translated by threads of ours (VAEL_THIN=1)");
}

fn help_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = wanted() && std::env::var_os("VAEL_THIN_HELP").is_some_and(|v| v == "1");
        if on {
            tracing::info!("the thread that prepares submissions translates the lists it would stand for itself, or ones submitted before them, when no thread of ours has begun them (VAEL_THIN_HELP=1)");
        }
        on
    })
}

pub(crate) fn helps() -> bool {
    help_on()
}

static HELPED: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
const HELPED_US: usize = 0;
const HELPED_WAITED: usize = 1;
const HELPED_EARLIER: usize = 2;
const HELPED_NONE: usize = 3;
const HELPED_PIECES: usize = 4;

fn claim(ready: &mut VecDeque<Arc<Recording>>, waited: &[Arc<Recording>]) -> Option<(Arc<Recording>, bool)> {
    let open: Vec<&Arc<Recording>> = waited.iter().filter(|r| !r.done()).collect();
    for r in &open {
        if let Some(at) = ready.iter().position(|q| Arc::ptr_eq(q, r)) {
            return ready.remove(at).map(|r| (r, true));
        }
    }
    let limit = open.iter().map(|r| r.order()).filter(|&o| o != u64::MAX).max()?;
    let at = next_ready(ready.iter().map(|r| match r.order() {
        o if o <= limit => o,
        _ => u64::MAX,
    }))?;
    if ready[at].order() > limit {
        return None;
    }
    ready.remove(at).map(|r| (r, false))
}

fn help_with(
    ready: &Mutex<VecDeque<Arc<Recording>>>,
    waited: &[Arc<Recording>],
    step: impl FnMut(&Recording, This, &[u64]) -> (u64, bool),
) -> bool {
    let began = std::time::Instant::now();
    let claimed = claim(&mut held(ready), waited);
    let Some((recording, theirs)) = claimed else {
        HELPED[HELPED_NONE].fetch_add(1, Relaxed);
        return false;
    };
    let was = crate::host::memwait::translating(true);
    let ran = recording.run_with(step);
    crate::host::memwait::translating(was);
    HELPED[if theirs { HELPED_WAITED } else { HELPED_EARLIER }].fetch_add(1, Relaxed);
    HELPED[HELPED_PIECES].fetch_add(ran, Relaxed);
    HELPED[HELPED_US].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
    ran > 0
}

pub(crate) fn help(waited: &[Arc<Recording>]) -> bool {
    if !help_on() || !on() || waited.is_empty() {
        return false;
    }
    help_with(&READY, waited, translate_of)
}

fn translate_of(r: &Recording, back: This, chunk: &[u64]) -> (u64, bool) {
    translate(back, chunk, || r.abandoned.load(Acquire))
}

fn unparked() -> Option<Arc<Recording>> {
    if PARKED_N.load(Relaxed) == 0 {
        return None;
    }
    let g = Gate::now();
    let mut parked = held(&PARKED);
    let at = parked.iter().enumerate().filter(|(_, r)| r.hold(&g) == 0).min_by_key(|(_, r)| r.order())?.0;
    let recording = parked.remove(at);
    PARKED_N.store(parked.len() as u64, Relaxed);
    Some(recording)
}

pub(crate) fn moved() {
    if PARKED_N.load(Relaxed) > 0 {
        WORK.notify_all();
    }
}

/// The recordings of submitted lists, in order (one that was not begun is left
/// out).
pub(crate) fn submitted(lists: &[This]) -> Arc<[Arc<Recording>]> {
    let recordings: Arc<[Arc<Recording>]> = lists
        .iter()
        .filter(|l| !l.is_null())
        .filter_map(|&l| {
            // SAFETY: the title passes its lists, which nobody records into now.
            let front = unsafe { &mut (*l.cast_mut().cast::<List>()).thin };
            front.close();
            front.submitted = true;
            let recording = front.recording.clone()?;
            recording.submit();
            Some(recording)
        })
        .collect();
    moved();
    recordings
}

/// For the frame-rate line.
pub(crate) fn line(frames: f64) {
    if !wanted() || !on() {
        return;
    }
    let s: Vec<f64> = STATS.iter().map(|s| s.swap(0, Relaxed) as f64 / frames).collect();
    tracing::info!(
        "list calls translated by threads of ours per frame (VAEL_THIN): {:.0} in {:.1} ms (all threads), {:.1} lists, {:.1} pieces; left in the middle {:.2}",
        s[0],
        s[1] / 1000.0,
        s[2],
        CHUNKS.swap(0, Relaxed) as f64 / frames,
        s[3]
    );
    if table_same_skip() {
        let t = TABLE_SKIPS.each_ref().map(|n| n.swap(0, Relaxed) as f64 / frames);
        tracing::info!(
            "descriptor table binds per frame (VAEL_TABLE_SAME_SKIP): {:.0} not written down as their slot held the handle, {:.0} written down",
            t[0],
            t[1]
        );
    }
    let ops: Vec<f64> = OPS.iter().map(|n| n.swap(0, Relaxed) as f64 / frames).collect();
    let (wall_us, most) = held(&BUSY).take(crate::host::now_us());
    let picks: Vec<f64> = READY_PICKS.iter().map(|n| n.swap(0, Relaxed) as f64 / frames).collect();
    tracing::info!(
        "list translation per frame: {:.1} ms of the frame with at least one thread translating, {} threads at once at most, {:.1} threads on average while any is; lists taken oldest submitted first {:.1}, of them ahead of one that came earlier {:.1} (VAEL_THIN_SUBMIT_ORDER is {}); calls by kind: {}",
        wall_us as f64 / 1000.0 / frames,
        most,
        if wall_us > 0 { s[1] * frames / wall_us as f64 } else { 0.0 },
        picks[0] + picks[1],
        picks[1],
        if submit_order() { "on" } else { "off" },
        ops_text(&ops)
    );
    if help_on() {
        let hp: Vec<f64> = HELPED.iter().map(|n| n.swap(0, Relaxed) as f64 / frames).collect();
        tracing::info!(
            "lists translated by the thread that prepares submissions instead of standing for them, per frame (VAEL_THIN_HELP): {:.1} it stood for, {:.1} submitted before them, {:.1} pieces in {:.1} ms; {:.1} times none was free to take",
            hp[HELPED_WAITED],
            hp[HELPED_EARLIER],
            hp[HELPED_PIECES],
            hp[HELPED_US] / 1000.0,
            hp[HELPED_NONE]
        );
    }
    let h: Vec<f64> = HELD_BACK.iter().map(|h| h.swap(0, Relaxed) as f64 / frames).collect();
    let why: Vec<f64> = HELD_WHY.iter().map(|h| h.swap(0, Relaxed) as f64 / frames).collect();
    let (put, gone) = crate::queue::presents();
    let total = PENDING.load(Relaxed);
    tracing::info!(
        "lists whose translation was held back for dynamic descriptor slots, per frame (VAEL_THIN_GATE=0: none are): \
         {:.1}, {:.1} ms in all ({:.1} with under a quarter free, {:.1} with under five eighths free while lists sent next were not translated); \
         held back now {}, submitted lists not translated yet {}, {} of them sent next; taken up again oldest submitted first",
        h[0],
        h[1] / 1000.0,
        why[0],
        why[1],
        PARKED_N.load(Relaxed),
        total,
        first_pending(total, gone, put, pending_at),
    );
}

#[inline]
fn front<'a>(this: This) -> &'a mut Front {
    // SAFETY: the title passes one of our lists; a list is recorded by one
    // thread at a time.
    unsafe { &mut (*this.cast_mut().cast::<List>()).thin }
}

/// An argument as a word.
trait Word: Copy {
    fn word(self) -> u64;
    fn unword(w: u64) -> Self;
}
macro_rules! words {
    ($($t:ty),*) => { $(impl Word for $t {
        #[inline]
        fn word(self) -> u64 { self as u64 }
        #[inline]
        fn unword(w: u64) -> Self { w as $t }
    })* };
}
words!(u8, u32, i32, u64, This);
impl Word for f32 {
    #[inline]
    fn word(self) -> u64 {
        u64::from(self.to_bits())
    }
    #[inline]
    fn unword(w: u64) -> Self {
        f32::from_bits(w as u32)
    }
}

/// The methods whose arguments are all plain values: the one the title calls,
/// and the call made of it later.
macro_rules! plain {
    ($($op:ident $name:ident = $was:path, ($($a:ident: $t:ty),*);)*) => {
        #[allow(clippy::upper_case_acronyms, non_camel_case_types)]
        #[repr(u64)]
        enum Plain { $($op),* , END }
        const PLAIN_NAMES: &[&str] = &[$(stringify!($op)),*];
        $(extern "system" fn $name(this: This $(, $a: $t)*) {
            front(this).put(Plain::$op as u64, &[$(Word::word($a)),*]);
        })*
        /// Whether `op` was one of them; done on `list`.
        #[inline]
        fn run_plain(op: u64, list: This, w: &[u64]) -> bool {
            match op {
                $(n if n == Plain::$op as u64 => {
                    let mut words = w.iter();
                    $(let $a: $t = Word::unword(words.next().copied().unwrap_or(0));)*
                    let _ = words;
                    $was(list $(, $a)*);
                })*
                _ => return false,
            }
            true
        }
    };
}

plain! {
    TOPOLOGY topology = state::topology, (v: u32);
    STENCIL_REF stencil_ref = state::stencil_ref, (v: u32);
    DEPTH_BOUNDS depth_bounds = state::depth_bounds, (min: f32, max: f32);
    COMPUTE_TABLE compute_table = state::compute_table, (slot: u32, handle: u64);
    GRAPHICS_TABLE graphics_table = state::graphics_table, (slot: u32, handle: u64);
    COMPUTE_CONSTANT compute_constant = state::compute_constant, (slot: u32, value: u32, offset: u32);
    GRAPHICS_CONSTANT graphics_constant = state::graphics_constant, (slot: u32, value: u32, offset: u32);
    COMPUTE_VIEW compute_view = state::compute_view, (slot: u32, address: u64);
    GRAPHICS_VIEW graphics_view = state::graphics_view, (slot: u32, address: u64);
    SET_PIPELINE set_pipeline = super::set_pipeline, (pipeline: This);
    DRAW draw = state::draw, (vertices: u32, instances: u32, first: u32, first_instance: u32);
    DRAW_INDEXED draw_indexed = state::draw_indexed, (indices: u32, instances: u32, first: u32, base: i32, first_instance: u32);
    DISPATCH dispatch = state::dispatch, (x: u32, y: u32, z: u32);
    DISPATCH_X dispatch_x = super::dispatch_x, (x: u32, y: u32, z: u32, flags: u32);
    DISPATCH_MESH dispatch_mesh = state::dispatch_mesh, (x: u32, y: u32, z: u32);
    DISPATCH_MESH_X dispatch_mesh_x = state::dispatch_mesh_x, (x: u32, flags: u64, indirect: u64, payload: u64);
    COPY_BUFFER copy_buffer_region = super::copy_buffer_region, (dst: This, dst_offset: u64, src: This, src_offset: u64, len: u64);
    COPY_RESOURCE copy_resource = super::copy_resource, (dst: This, src: This);
    COPY_RESOURCE_X copy_resource_x = super::copy_resource_x, (dst: This, src: This, flags: u32);
    COPY_MEMORY copy_memory = super::copy_memory, (dst: u64, src: u64, len: u64, flags: u32);
    RESOLVE resolve = super::resolve, (dst: This, dst_sub: u32, src: This, src_sub: u32, format: u32);
    RESOLVE_QUERIES resolve_queries = super::resolve_queries, (heap: This, kind: u32, first: u32, count: u32, buffer: This, offset: u64);
    EXECUTE_INDIRECT execute_indirect = super::execute_indirect, (signature: This, max: u32, arguments: This, offset: u64, count: This, count_offset: u64);
    WRITE32 write32 = super::write32, (address: u64, value: u32, flush: u32, flags: u32);
    WRITE64 write64 = super::write64, (address: u64, value: u64, flush: u32, flags: u32);
    WAIT_VALUE wait_value = super::wait_value, (address: u64, comparison: u32, reference: u64);
    WAIT_VALUE64 wait_value64 = super::wait_value64, (address: u64, comparison: u32, reference: u64);
    SYNC sync = super::sync, (flags: u32, control: u32, address: u64, size: u64);
}

const fn after(n: u64) -> u64 {
    Plain::END as u64 + n
}
const RESET: u64 = after(0);
const CLOSE: u64 = after(1);
const UPLOAD: u64 = after(2);
const BARRIER: u64 = after(3);
const BARRIER_GROUPS: u64 = after(4);
const VIEWPORTS: u64 = after(5);
const SCISSORS: u64 = after(6);
const BLEND_FACTOR: u64 = after(7);
const HEAPS: u64 = after(8);
const COMPUTE_CONSTANTS: u64 = after(9);
const GRAPHICS_CONSTANTS: u64 = after(10);
const INDEX_BUFFER: u64 = after(11);
const VERTEX_BUFFERS: u64 = after(12);
const TARGETS: u64 = after(13);
const CLEAR_RTV: u64 = after(14);
const CLEAR_DSV: u64 = after(15);
const COPY_TEXTURE: u64 = after(16);
/// Work of ours (`super::external`), boxed.
const EXTERNAL: u64 = after(17);

/// Writes down work of ours at this place of a title list's stream
/// ([`super::external`]); gives it back if the list is not written down.
pub(super) fn put_external(this: This, work: super::External) -> Result<(), super::External> {
    if !wanted() || !on() {
        return Err(work);
    }
    let front = front(this);
    if front.closed || front.recording.is_none() {
        return Err(work);
    }
    front.put(EXTERNAL, &[Box::into_raw(Box::new(work)) as u64]);
    Ok(())
}

/// The bytes of `count` things at `items` (none if null).
fn bytes_of<'a, T>(items: *const T, count: usize) -> &'a [u8] {
    if items.is_null() || count == 0 {
        return &[];
    }
    // SAFETY: the title passes `count` items.
    unsafe { std::slice::from_raw_parts(items.cast(), count * size_of::<T>()) }
}

/// Where the things are in a stream (null for none).
fn at<T>(w: &[u64], from: usize, count: usize) -> *const T {
    if count == 0 || from >= w.len() { std::ptr::null() } else { w[from..].as_ptr().cast() }
}

/// [`at`] where an empty array is not null.
fn at_or<T>(w: &[u64], from: usize) -> *const T {
    // SAFETY: at most one past the end.
    unsafe { w.as_ptr().add(from.min(w.len())).cast() }
}

/// A view's record as it is now (zeros for no view), so that its slot may be
/// written again: the copy stands for the handle.
fn record(handle: u64) -> [u64; RECORD] {
    let mut words = [0u64; RECORD];
    if handle != 0 {
        // SAFETY: a descriptor slot the title passes (they are larger).
        unsafe {
            std::ptr::copy_nonoverlapping(handle as *const u8, words.as_mut_ptr().cast(), size_of::<RtvRecord>())
        };
    }
    words
}
const RECORD: usize = size_of::<RtvRecord>().div_ceil(8);

extern "system" fn list_close(this: This) -> HRESULT {
    front(this).close();
    S_OK
}
extern "system" fn list_reset(this: This, allocator: This, pipeline: This) -> HRESULT {
    if allocator.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: the title passes one of our lists.
    let kind = unsafe { (*this.cast::<List>()).kind };
    front(this).begin(kind, pipeline);
    S_OK
}
extern "system" fn list_reset_x(this: This, allocator: This, pipeline: This, _flags: u32) -> HRESULT {
    list_reset(this, allocator, pipeline)
}
extern "system" fn allocate_upload(this: This, size: u64, alignment: u64) -> *mut u8 {
    let align = usize::try_from(alignment).unwrap_or(0).max(16);
    let Some(len) = usize::try_from(size).ok().and_then(|s| s.checked_add(align)) else {
        return std::ptr::null_mut();
    };
    if this.is_null() || !align.is_power_of_two() {
        return std::ptr::null_mut();
    }
    let front = front(this);
    if front.closed || front.recording.is_none() {
        return std::ptr::null_mut();
    }
    let Some(mut block) = Upload::new(len) else {
        return std::ptr::null_mut();
    };
    let start = block.start();
    // SAFETY: the offset is below `align`, so `size` bytes fit after it.
    let place = unsafe { start.add(start.align_offset(align)) };
    front.put(UPLOAD, &[Box::into_raw(Box::new(block)) as u64]);
    place
}
extern "system" fn barrier(this: This, count: u32, barriers: *const Barrier) -> u32 {
    if !barriers.is_null() {
        front(this).put_with(BARRIER, &[u64::from(count)], &[bytes_of(barriers, count as usize)]);
    }
    0
}
extern "system" fn barrier_groups(this: This, count: u32, groups: *const u8) {
    let wait = if count > 0 { unsafe { super::waits::read(count, groups) } } else { None };
    let mut words = vec![u64::from(count)];
    words.extend(super::waits::pack(wait));
    front(this).put(BARRIER_GROUPS, &words);
}
extern "system" fn viewports(this: This, count: u32, items: *const D3D12_VIEWPORT) {
    let count = if items.is_null() { 0 } else { count };
    front(this).put_with(VIEWPORTS, &[u64::from(count)], &[bytes_of(items, count as usize)]);
}
extern "system" fn scissors(this: This, count: u32, items: *const RECT) {
    let count = if items.is_null() { 0 } else { count };
    front(this).put_with(SCISSORS, &[u64::from(count)], &[bytes_of(items, count as usize)]);
}
extern "system" fn blend_factor(this: This, factor: *const [f32; 4]) {
    let given = !factor.is_null();
    front(this).put_with(BLEND_FACTOR, &[u64::from(given)], &[bytes_of(factor, usize::from(given))]);
}
extern "system" fn heaps(this: This, count: u32, items: *const This) {
    let count = if items.is_null() { 0 } else { count };
    front(this).put_with(HEAPS, &[u64::from(count)], &[bytes_of(items, count as usize)]);
}
fn constants(this: This, op: u64, slot: u32, count: u32, values: *const u32, offset: u32) {
    let count = if values.is_null() { 0 } else { count };
    front(this).put_with(
        op,
        &[u64::from(slot) | u64::from(offset) << 32, u64::from(count)],
        &[bytes_of(values, count as usize)],
    );
}
extern "system" fn compute_constants(this: This, slot: u32, count: u32, values: *const u32, offset: u32) {
    constants(this, COMPUTE_CONSTANTS, slot, count, values, offset);
}
extern "system" fn graphics_constants(this: This, slot: u32, count: u32, values: *const u32, offset: u32) {
    constants(this, GRAPHICS_CONSTANTS, slot, count, values, offset);
}
extern "system" fn index_buffer(this: This, view: *const IndexView) {
    let given = !view.is_null();
    front(this).put_with(INDEX_BUFFER, &[u64::from(given)], &[bytes_of(view, usize::from(given))]);
}
extern "system" fn vertex_buffers(this: This, start: u32, count: u32, views: *const VertexView) {
    let given = !views.is_null();
    front(this).put_with(
        VERTEX_BUFFERS,
        &[u64::from(start) | u64::from(count) << 32, u64::from(given)],
        &[bytes_of(views, count as usize)],
    );
}
extern "system" fn targets(this: This, count: u32, handles: *const u64, one_range: i32, depth: *const u64) {
    let count = if handles.is_null() { 0 } else { (count as usize).min(8) };
    // SAFETY: the title passes a handle or null.
    let depth = unsafe { depth.as_ref() }.copied().unwrap_or(0);
    let mut records = [0u64; RECORD * 9];
    let mut present = 0u64;
    for i in 0..count {
        // SAFETY: the title passes `count` handles, or the first of a range
        // of views of 128 bytes.
        let handle = unsafe { if one_range != 0 { *handles + 128 * i as u64 } else { *handles.add(i) } };
        present |= u64::from(handle != 0) << i;
        records[i * RECORD..(i + 1) * RECORD].copy_from_slice(&record(handle));
    }
    records[count * RECORD..(count + 1) * RECORD].copy_from_slice(&record(depth));
    let records = &records[..(count + 1) * RECORD];
    front(this).put_with(
        TARGETS,
        &[count as u64, present, u64::from(depth != 0)],
        &[bytes_of(records.as_ptr(), records.len())],
    );
}
extern "system" fn clear_rtv(this: This, handle: u64, color: *const [f32; 4], count: u32, rects: *const Rect) {
    if handle == 0 || color.is_null() {
        return;
    }
    let count = if rects.is_null() { 0 } else { count };
    let view = record(handle);
    front(this).put_with(
        CLEAR_RTV,
        &[u64::from(count)],
        &[bytes_of(view.as_ptr(), RECORD), bytes_of(color, 1), bytes_of(rects, count as usize)],
    );
}
extern "system" fn clear_dsv(
    this: This,
    handle: u64,
    flags: u32,
    depth: f32,
    stencil: u8,
    count: u32,
    rects: *const Rect,
) {
    if handle == 0 {
        return;
    }
    let count = if rects.is_null() { 0 } else { count };
    let view = record(handle);
    front(this).put_with(
        CLEAR_DSV,
        &[u64::from(count), u64::from(flags) | u64::from(stencil) << 32, Word::word(depth)],
        &[bytes_of(view.as_ptr(), RECORD), bytes_of(rects, count as usize)],
    );
}
extern "system" fn copy_texture_region(
    this: This,
    dst: *const CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: *const CopyLocation,
    source_box: *const [u32; 6],
) {
    if dst.is_null() || src.is_null() {
        return;
    }
    let boxed = !source_box.is_null();
    front(this).put_with(
        COPY_TEXTURE,
        &[u64::from(x) | u64::from(y) << 32, u64::from(z) | u64::from(boxed) << 32],
        &[bytes_of(dst, 1), bytes_of(src, 1), bytes_of(source_box, usize::from(boxed))],
    );
}
#[allow(clippy::too_many_arguments)] // the method's own arguments
extern "system" fn copy_texture_region_x(
    this: This,
    dst: *const CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: *const CopyLocation,
    source_box: *const [u32; 6],
    _flags: u32,
) {
    copy_texture_region(this, dst, x, y, z, src, source_box);
}

/// Makes the calls of a stream on `list`: how many, and whether the last one
/// closed it. Once `left` says so only what must not be lost is done.
fn translate(list: This, stream: &[u64], left: impl Fn() -> bool) -> (u64, bool) {
    let (mut i, mut calls, mut closed) = (0, 0, false);
    let mut skip = left();
    let mut counts = [0u32; OP_SLOTS];
    while i < stream.len() {
        let (op, len) = (stream[i] & 0xffff, (stream[i] >> 16) as usize);
        let w = &stream[i + 1..i + 1 + len];
        i += 1 + len;
        calls += 1;
        tally(&mut counts, op);
        if calls % 64 == 0 {
            skip = left();
        }
        if op == UPLOAD {
            // SAFETY: made by `allocate_upload`, named once.
            let block = *unsafe { Box::from_raw(w[0] as *mut Upload) };
            // SAFETY: a list of ours.
            let uploads = unsafe { &(*list.cast::<List>()).uploads };
            held(uploads).push(block);
            continue;
        }
        if op == EXTERNAL {
            // SAFETY: made by `put_external`, named once.
            let work = *unsafe { Box::from_raw(w[0] as *mut super::External) };
            // (A recording let go of drops it unrun.)
            if !skip {
                super::run_external(list, work);
            }
            continue;
        }
        if skip && op != CLOSE && op != RESET {
            continue;
        }
        if run_plain(op, list, w) {
            continue;
        }
        let n = w.first().map_or(0, |&n| n as usize);
        match op {
            RESET => {
                // (Only whether there is an allocator is looked at.)
                let allocator: This = std::ptr::NonNull::<u64>::dangling().as_ptr().cast_const().cast();
                super::reset(list, allocator, w[0] as This);
            }
            CLOSE => {
                super::close(list);
                closed = true;
            }
            BARRIER => {
                super::barrier(list, n as u32, at_or(w, 1));
            }
            BARRIER_GROUPS => super::wait_groups(list, n as u32, super::waits::unpack(w.get(1..).unwrap_or(&[]))),
            VIEWPORTS => state::viewports(list, n as u32, at(w, 1, n)),
            SCISSORS => state::scissors(list, n as u32, at(w, 1, n)),
            BLEND_FACTOR => state::blend_factor(list, at(w, 1, n)),
            HEAPS => state::heaps(list, n as u32, at(w, 1, n)),
            COMPUTE_CONSTANTS => {
                state::compute_constants(list, w[0] as u32, w[1] as u32, at(w, 2, w[1] as usize), (w[0] >> 32) as u32)
            }
            GRAPHICS_CONSTANTS => {
                state::graphics_constants(list, w[0] as u32, w[1] as u32, at(w, 2, w[1] as usize), (w[0] >> 32) as u32)
            }
            INDEX_BUFFER => state::index_buffer(list, at(w, 1, n)),
            VERTEX_BUFFERS => {
                let views = if w[1] != 0 { at_or(w, 2) } else { std::ptr::null() };
                state::vertex_buffers(list, w[0] as u32, (w[0] >> 32) as u32, views);
            }
            TARGETS => {
                let mut handles = [0u64; 8];
                let place = |k: usize| w[3 + k * RECORD..].as_ptr() as u64;
                for (k, h) in handles.iter_mut().enumerate().take(n) {
                    if w[1] >> k & 1 != 0 {
                        *h = place(k);
                    }
                }
                let depth = if w[2] != 0 { place(n) } else { 0 };
                state::targets(list, n as u32, handles.as_ptr(), 0, &depth);
            }
            CLEAR_RTV => {
                super::clear_rtv(
                    list,
                    w[1..].as_ptr() as u64,
                    at_or(w, 1 + RECORD),
                    n as u32,
                    at(w, 1 + RECORD + 2, n),
                );
            }
            CLEAR_DSV => {
                super::clear_dsv(
                    list,
                    w[3..].as_ptr() as u64,
                    w[1] as u32,
                    Word::unword(w[2]),
                    (w[1] >> 32) as u8,
                    n as u32,
                    at(w, 3 + RECORD, n),
                );
            }
            COPY_TEXTURE => {
                let step = size_of::<CopyLocation>().div_ceil(8);
                let boxed = (w[1] >> 32) as usize;
                super::copy_texture_region(
                    list,
                    at_or(w, 2),
                    w[0] as u32,
                    (w[0] >> 32) as u32,
                    w[1] as u32,
                    at_or(w, 2 + step),
                    at(w, 2 + 2 * step, boxed),
                );
            }
            _ => {}
        }
    }
    tallied(&counts);
    (calls, closed)
}

/// The table of a list whose calls are written down: that of the others with
/// the methods that record replaced (slots as in [`super::METHODS`]).
pub(super) const fn table(newer: bool) -> [*const (); 160] {
    let mut f = super::list_table(newer);
    let mut i = 0;
    while i < MINE.len() {
        let (slot, method) = MINE[i];
        f[if newer { newer_slot(slot) } else { slot }] = method;
        i += 1;
    }
    if newer {
        f[146] = barrier_groups as *const ();
        f[148] = allocate_upload as *const ();
    }
    f
}

const MINE: [(usize, *const ()); 50] = [
    (9, list_close as *const ()),
    (10, list_reset as *const ()),
    (12, draw as *const ()),
    (13, draw_indexed as *const ()),
    (14, dispatch as *const ()),
    (15, copy_buffer_region as *const ()),
    (16, copy_texture_region as *const ()),
    (17, copy_resource as *const ()),
    (19, resolve as *const ()),
    (20, topology as *const ()),
    (21, viewports as *const ()),
    (22, scissors as *const ()),
    (23, blend_factor as *const ()),
    (24, stencil_ref as *const ()),
    (25, set_pipeline as *const ()),
    (26, barrier as *const ()),
    (30, resolve_queries as *const ()),
    (32, heaps as *const ()),
    (35, compute_table as *const ()),
    (36, graphics_table as *const ()),
    (37, compute_constant as *const ()),
    (38, graphics_constant as *const ()),
    (39, compute_constants as *const ()),
    (40, graphics_constants as *const ()),
    (41, compute_view as *const ()),
    (42, graphics_view as *const ()),
    (43, compute_view as *const ()),
    (44, graphics_view as *const ()),
    (45, compute_view as *const ()),
    (46, graphics_view as *const ()),
    (47, index_buffer as *const ()),
    (48, vertex_buffers as *const ()),
    (50, targets as *const ()),
    (51, clear_dsv as *const ()),
    (52, clear_rtv as *const ()),
    (59, execute_indirect as *const ()),
    (60, copy_memory as *const ()),
    (68, depth_bounds as *const ()),
    (69, write32 as *const ()),
    (70, write64 as *const ()),
    (71, wait_value as *const ()),
    (72, wait_value64 as *const ()),
    (78, dispatch_x as *const ()),
    (83, copy_texture_region_x as *const ()),
    (84, copy_resource_x as *const ()),
    (98, dispatch_mesh_x as *const ()),
    (127, dispatch_mesh as *const ()),
    (129, sync as *const ()),
    (130, sync as *const ()),
    (137, list_reset_x as *const ()),
];

#[cfg(test)]
mod tests {
    use super::*;

    /// Every method of the tables that records is written down too: what is
    /// left in both tables alike records nothing.
    #[test]
    fn every_recording_method_is_written_down() {
        const NOTHING: [usize; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 28, 29, 33, 34, 73, 99, 124];
        let mine: Vec<usize> = MINE.iter().map(|m| m.0).collect();
        for (slot, _) in METHODS.iter().chain(MORE_METHODS.iter()) {
            assert!(mine.contains(slot) != NOTHING.contains(slot), "slot {slot}");
        }
        for &slot in &mine {
            assert!(
                METHODS.iter().chain(MORE_METHODS.iter()).any(|m| m.0 == slot),
                "slot {slot} is written down and not there"
            );
        }
    }

    #[test]
    fn the_gate_holds_back_all_but_the_lists_sent_next() {
        let all = 262_144;
        assert_eq!(gated(true, 0, all, true), 0);
        assert_eq!(gated(false, u32::MAX, 0, true), 0);
        assert_eq!(gated(false, all / 4 - 1, all, false), SHORT);
        assert_eq!(gated(false, all / 4 - 1, all, true), SHORT);
        assert_eq!(gated(false, all / 4, all, false), 0);
        assert_eq!(gated(false, all / 8 * 5 - 1, all, true), FIRST_PENDING);
        assert_eq!(gated(false, all / 8 * 5 - 1, all, false), 0);
        assert_eq!(gated(false, all / 8 * 5, all, true), 0);
        assert!(all / 8 * 5 >= 140_000);
        let more = all + (all - (1 << 16));
        assert_eq!(gated(false, all / 4 - 1, more, true), SHORT);
        assert_eq!(gated(false, all / 4, more, false), 0);
        assert_eq!(gated(false, all / 8 * 5 - 1, more, true), FIRST_PENDING);
        assert_eq!(gated(false, all / 8 * 5, more, true), 0);
        assert_eq!(gated(false, 258_000, more, true), 0);
    }

    #[test]
    fn lists_held_back_behind_a_present_do_not_count_as_sent_next() {
        let at = |pending: [u64; 4]| move |f: u64| pending.get(f as usize).copied().unwrap_or(0);
        assert_eq!(first_pending(194, 2, 3, at([0, 0, 0, 194])), 0);
        assert_eq!(first_pending(195, 2, 3, at([0, 0, 1, 194])), 1);
        assert_eq!(first_pending(3, 1, 3, at([0, 1, 1, 1])), 1);
        assert_eq!(first_pending(1, 3, 3, at([0, 0, 0, 1])), 1);
        assert_eq!(first_pending(0, 3, 3, at([0, 0, 0, 0])), 0);
        assert_eq!(first_pending(5, 0, u64::MAX, |_| 1), 0);
    }

    #[test]
    fn a_submitted_list_counts_where_it_was_stamped_until_translated() {
        let before: Vec<u64> = PENDING_AT.iter().map(|a| a.load(Relaxed)).collect();
        let total = PENDING.load(Relaxed);
        let r = Recording::new(0);
        r.submit();
        r.submit();
        let frame = r.frame.load(Relaxed) as usize % STAMPS;
        assert_eq!(PENDING.load(Relaxed), total + 1);
        assert_eq!(PENDING_AT[frame].load(Relaxed), before[frame] + 1);
        held(&r.inner).unpend();
        held(&r.inner).unpend();
        assert_eq!(PENDING.load(Relaxed), total);
        assert_eq!(PENDING_AT[frame].load(Relaxed), before[frame]);
        let s = Recording::new(0);
        s.submit();
        drop(s);
        assert_eq!(PENDING.load(Relaxed), total);
        assert_eq!(PENDING_AT[frame].load(Relaxed), before[frame]);
    }

    #[test]
    fn a_list_behind_a_present_waits_only_for_the_pending_rule_or_a_short_heap() {
        let r = Recording::new(0);
        r.submitted.store(true, Release);
        r.frame.store(5, Release);
        let g = |gone, free, pending| Gate { on: true, gone, free, all: 262_144, pending, now: 1 };
        assert_eq!(r.hold(&g(5, 0, true)), 0);
        assert_eq!(r.hold(&g(4, 100_000, false)), 0);
        assert_eq!(r.hold(&g(4, 100_000, true)), FIRST_PENDING);
        assert_eq!(r.hold(&g(4, 60_000, false)), SHORT);
        r.parked.store(1, Relaxed);
        assert_eq!(r.hold(&Gate { now: 2 + HELD_BACK_MOST_US, ..g(4, 0, true) }), 0);
        assert_eq!(r.hold(&Gate { on: false, ..g(4, 0, true) }), 0);
    }

    #[test]
    fn ready_lists_are_taken_oldest_submitted_first_when_asked() {
        let made = |seq: u64| {
            let r = Arc::new(Recording::new(0));
            r.seq.store(seq, Release);
            r
        };
        let (unsent_a, third, first, unsent_b, second) = (made(0), made(9), made(4), made(0), made(6));
        let all = [&unsent_a, &third, &first, &unsent_b, &second];
        let mut ready: VecDeque<Arc<Recording>> = all.iter().map(|r| (*r).clone()).collect();
        let mut taken = Vec::new();
        while let Some(r) = take_ready(&mut ready, true) {
            taken.push(all.iter().position(|a| Arc::ptr_eq(a, &r)).unwrap());
        }
        assert_eq!(taken, vec![2, 4, 1, 0, 3]);
        let mut ready: VecDeque<Arc<Recording>> = all.iter().map(|r| (*r).clone()).collect();
        let mut taken = Vec::new();
        while let Some(r) = take_ready(&mut ready, false) {
            taken.push(all.iter().position(|a| Arc::ptr_eq(a, &r)).unwrap());
        }
        assert_eq!(taken, vec![0, 1, 2, 3, 4]);
        let mut ready: VecDeque<Arc<Recording>> = [unsent_a.clone(), third.clone()].into_iter().collect();
        third.seq.store(0, Release);
        assert!(Arc::ptr_eq(&take_ready(&mut ready, true).unwrap(), &unsent_a));
        assert_eq!(next_ready(std::iter::empty()), None);
        assert_eq!(next_ready([5, 5, 3, 3].into_iter()), Some(2));
    }

    #[test]
    fn every_call_is_counted_under_its_kind() {
        let mut counts = [0u32; OP_SLOTS];
        let ops = [Plain::DRAW as u64, Plain::DRAW as u64, CLOSE, EXTERNAL, Plain::SYNC as u64, 9999];
        for op in ops {
            tally(&mut counts, op);
        }
        assert_eq!(counts.iter().sum::<u32>() as usize, ops.len());
        assert_eq!(counts[Plain::DRAW as usize], 2);
        assert_eq!(counts[OP_SLOTS - 1], 1);
        assert!((EXTERNAL as usize) < OP_SLOTS - 1);
        assert_eq!(op_name(Plain::DRAW as u64), "DRAW");
        assert_eq!(op_name(Plain::SYNC as u64), "SYNC");
        assert_eq!(op_name(RESET), "RESET");
        assert_eq!(op_name(TARGETS), "TARGETS");
        assert_eq!(op_name(EXTERNAL), "EXTERNAL");
        assert_eq!(op_name(EXTERNAL + 1), "OTHER");
        let mut per_frame = vec![0.0; OP_SLOTS];
        per_frame[Plain::DRAW as usize] = 20.0;
        per_frame[CLOSE as usize] = 300.0;
        assert_eq!(ops_text(&per_frame), "CLOSE 300, DRAW 20");
    }

    #[test]
    fn the_busy_clock_counts_the_time_any_thread_translates() {
        let mut busy = Busy { active: 0, since_us: 0, wall_us: 0, most: 0 };
        busy.begin(100);
        busy.begin(150);
        busy.end(180);
        busy.end(300);
        busy.begin(1000);
        assert_eq!(busy.take(1100), (300, 2));
        busy.end(1250);
        assert_eq!(busy.take(2000), (150, 1));
        assert_eq!(busy.take(3000), (0, 0));
    }

    #[test]
    fn parked_lists_are_taken_up_oldest_submitted_first() {
        while unparked().is_some() {}
        let unsent = Arc::new(Recording::new(0));
        let later = Arc::new(Recording::new(0));
        let older = Arc::new(Recording::new(0));
        older.submit();
        later.submit();
        for r in [&unsent, &later, &older] {
            r.park(0);
        }
        let mut order = Vec::new();
        while let Some(taken) = unparked() {
            order.push(if Arc::ptr_eq(&taken, &older) { 0 } else if Arc::ptr_eq(&taken, &later) { 1 } else { 2 });
        }
        assert_eq!(order, [0, 1, 2]);
        for r in [&older, &later] {
            held(&r.inner).unpend();
        }
    }

    #[test]
    fn a_recording_put_aside_is_taken_up_again() {
        let r = Arc::new(Recording::new(0));
        held(&r.inner).scheduled = true;
        r.park(SHORT);
        assert!(r.parked.load(Relaxed) != 0);
        r.wanted.store(true, Release);
        assert_eq!(r.hold(&Gate::now()), 0);
        let mut mine = 0;
        while let Some(taken) = unparked() {
            mine += usize::from(Arc::ptr_eq(&taken, &r));
        }
        assert_eq!(mine, 1);
        assert!(held(&r.inner).scheduled);
    }

    /// Arguments come out of a stream as they went in.
    #[test]
    fn a_stream_gives_back_what_was_written() {
        let mut f = Front::default();
        f.recording = Some(Arc::new(Recording::new(0)));
        f.put(Plain::DRAW_INDEXED as u64, &[3, 1, 0, Word::word(-7i32), 5]);
        let viewport = [1.0f32, 2.0, 3.0, 4.0, 0.0, 1.0];
        f.put_with(VIEWPORTS, &[1], &[bytes_of(viewport.as_ptr(), 6)]);
        f.put_with(COMPUTE_CONSTANTS, &[4 | 2 << 32, 3], &[bytes_of([7u32, 8, 9].as_ptr(), 3)]);
        let s = std::mem::take(&mut f.words);
        assert_eq!((s[0] & 0xffff, s[0] >> 16), (Plain::DRAW_INDEXED as u64, 5));
        assert_eq!(<i32 as Word>::unword(s[4]), -7);
        let w = &s[6..];
        assert_eq!((w[0] & 0xffff, w[0] >> 16, w[1]), (VIEWPORTS, 4, 1));
        // SAFETY: what was written just now.
        assert_eq!(unsafe { *at::<[f32; 6]>(&w[1..], 1, 1) }, viewport);
        let w = &w[5..];
        assert_eq!((w[0] & 0xffff, w[0] >> 16), (COMPUTE_CONSTANTS, 4));
        // SAFETY: as above.
        assert_eq!(unsafe { *at::<[u32; 3]>(&w[1..], 2, 3) }, [7, 8, 9]);
        assert!(at::<u32>(&w[1..], 2, 0).is_null());
    }

    /// Work of ours written down in a stream is taken out of it once: run
    /// on the list the stream is translated on, or dropped unrun when the
    /// recording was let go of (or there is no host list).
    #[test]
    fn external_work_is_taken_out_once() {
        use std::sync::atomic::AtomicUsize;
        struct Counted(Arc<AtomicUsize>);
        impl Drop for Counted {
            fn drop(&mut self) {
                self.0.fetch_add(1, Relaxed);
            }
        }
        let dropped = Arc::new(AtomicUsize::new(0));
        let ran = Arc::new(AtomicUsize::new(0));
        let make = || -> super::super::External {
            let guard = Counted(dropped.clone());
            let ran = ran.clone();
            Box::new(move |_| {
                let _kept = &guard;
                ran.fetch_add(1, Relaxed);
                true
            })
        };
        let mut f = Front::default();
        f.recording = Some(Arc::new(Recording::new(0)));
        f.put(EXTERNAL, &[Box::into_raw(Box::new(make())) as u64]);
        f.put(Plain::TOPOLOGY as u64, &[4]);
        f.put(EXTERNAL, &[Box::into_raw(Box::new(make())) as u64]);
        let s = std::mem::take(&mut f.words);
        let (calls, closed) = translate(std::ptr::null(), &s, || true);
        assert_eq!((calls, closed), (3, false));
        assert_eq!((ran.load(Relaxed), dropped.load(Relaxed)), (0, 2));
        // Not let go of, but without a host list behind it: dropped unrun.
        f.put(EXTERNAL, &[Box::into_raw(Box::new(make())) as u64]);
        let s = std::mem::take(&mut f.words);
        assert_eq!(translate(std::ptr::null(), &s, || false), (1, false));
        assert_eq!((ran.load(Relaxed), dropped.load(Relaxed)), (0, 3));
        f.recording = None;
    }

    /// A view's record is the one at the call, also if its slot is written
    /// again right after.
    fn staged(seq: u64, chunks: usize, tag: u64) -> Arc<Recording> {
        let r = Arc::new(Recording::new(0));
        r.seq.store(seq, Release);
        r.wanted.store(true, Release);
        {
            let mut inner = held(&r.inner);
            inner.back = 1;
            inner.scheduled = true;
            for i in 0..chunks {
                inner.chunks.push_back(vec![tag, i as u64, u64::from(i + 1 == chunks)]);
            }
        }
        r
    }

    fn unstage(r: &Arc<Recording>) {
        held(&r.inner).back = 0;
    }

    #[test]
    fn help_claims_the_waited_list_or_one_submitted_before_it() {
        let (a, b, c, unsent) = (staged(3, 1, 0), staged(5, 1, 1), staged(9, 1, 2), staged(0, 1, 3));
        let mut ready: VecDeque<Arc<Recording>> = [&c, &unsent, &b, &a].into_iter().cloned().collect();
        let (got, theirs) = claim(&mut ready, &[b.clone()]).unwrap();
        assert!(Arc::ptr_eq(&got, &b) && theirs);
        assert_eq!(ready.len(), 3);
        let (got, theirs) = claim(&mut ready, &[c.clone(), b.clone()]).unwrap();
        assert!(Arc::ptr_eq(&got, &c) && theirs);
        let mut busy: VecDeque<Arc<Recording>> = [&unsent, &a].into_iter().cloned().collect();
        let (got, theirs) = claim(&mut busy, &[b.clone()]).unwrap();
        assert!(Arc::ptr_eq(&got, &a) && !theirs);
        assert!(claim(&mut busy, &[b.clone()]).is_none());
        assert_eq!(busy.len(), 1);
        let (got, theirs) = claim(&mut busy, &[unsent.clone()]).unwrap();
        assert!(Arc::ptr_eq(&got, &unsent) && theirs);
        b.done.store(true, Release);
        let mut only_a: VecDeque<Arc<Recording>> = [&a].into_iter().cloned().collect();
        assert!(claim(&mut only_a, &[b.clone()]).is_none());
        for r in [&a, &b, &c, &unsent] {
            unstage(r);
        }
    }

    #[test]
    fn help_keeps_each_lists_calls_in_order_on_one_thread_at_a_time() {
        use std::sync::atomic::AtomicUsize;
        const LISTS: usize = 24;
        const PIECES: usize = 40;
        let ready: Arc<Mutex<VecDeque<Arc<Recording>>>> = Arc::new(Mutex::new(VecDeque::new()));
        let all: Vec<Arc<Recording>> = (0..LISTS).map(|k| staged(k as u64 + 1, PIECES, k as u64)).collect();
        held(&ready).extend(all.iter().cloned());
        let seen: Arc<Vec<Mutex<Vec<u64>>>> = Arc::new((0..LISTS).map(|_| Mutex::new(Vec::new())).collect());
        let inside: Arc<Vec<AtomicBool>> = Arc::new((0..LISTS).map(|_| AtomicBool::new(false)).collect());
        let by_helper = Arc::new(AtomicUsize::new(0));
        let step = |seen: Arc<Vec<Mutex<Vec<u64>>>>, inside: Arc<Vec<AtomicBool>>| {
            move |_: &Recording, back: This, chunk: &[u64]| {
                assert_eq!(back as usize, 1);
                let k = chunk[0] as usize;
                assert!(!inside[k].swap(true, AcqRel), "list {k} on two threads");
                held(&seen[k]).push(chunk[1]);
                std::thread::yield_now();
                inside[k].store(false, Release);
                (1, chunk[2] == 1)
            }
        };
        let workers: Vec<_> = (0..3)
            .map(|_| {
                let (ready, seen, inside) = (ready.clone(), seen.clone(), inside.clone());
                std::thread::spawn(move || {
                    loop {
                        let Some(r) = take_ready(&mut held(&ready), true) else { break };
                        r.run_with(step(seen.clone(), inside.clone()));
                    }
                })
            })
            .collect();
        let helper = {
            let (ready, seen, inside, all, by_helper) = (ready.clone(), seen.clone(), inside.clone(), all.clone(), by_helper.clone());
            std::thread::spawn(move || {
                for r in all.iter().rev() {
                    while !r.done() {
                        if help_with(&ready, std::slice::from_ref(r), step(seen.clone(), inside.clone())) {
                            by_helper.fetch_add(1, Relaxed);
                        } else if held(&ready).is_empty() {
                            break;
                        }
                    }
                }
            })
        };
        for w in workers {
            w.join().unwrap();
        }
        helper.join().unwrap();
        let want: Vec<u64> = (0..PIECES as u64).collect();
        for (k, r) in all.iter().enumerate() {
            assert!(r.done(), "list {k}");
            assert_eq!(*held(&seen[k]), want, "list {k}");
            unstage(r);
        }
    }

    #[test]
    fn table_binds_left_out_leave_every_draw_the_same_state_and_replay() {
        let ops = [
            Plain::GRAPHICS_TABLE as u64,
            Plain::COMPUTE_TABLE as u64,
            Plain::GRAPHICS_VIEW as u64,
            Plain::COMPUTE_VIEW as u64,
            Plain::GRAPHICS_CONSTANT as u64,
            Plain::COMPUTE_CONSTANT as u64,
            Plain::SET_PIPELINE as u64,
            Plain::DRAW as u64,
            Plain::DISPATCH as u64,
            BARRIER,
            UPLOAD,
            RESET,
            EXTERNAL,
        ];
        let weights = [30u64, 14, 4, 2, 4, 2, 4, 12, 4, 3, 2, 1, 1];
        let total: u64 = weights.iter().sum();
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut stream = Vec::new();
        for _ in 0..20_000 {
            let mut pick = next() % total;
            let mut at = 0;
            while pick >= weights[at] {
                pick -= weights[at];
                at += 1;
            }
            let slot = next() % 6;
            let value = 0x1000 + next() % 3 * 0x40;
            stream.push((ops[at], [slot, value]));
        }
        let run = |skip: bool| {
            let mut tables = Tables::default();
            let mut state = crate::draw::State::default();
            let mut armed = false;
            let mut seen = Vec::new();
            let mut left_out = 0u64;
            for &(op, args) in &stream {
                if skip && tables.skips(op, &args) {
                    assert!(!armed, "a bind left out where a replay was due");
                    left_out += 1;
                    continue;
                }
                let (slot, value) = (args[0] as u32, args[1]);
                match op {
                    n if n == Plain::GRAPHICS_TABLE as u64 => state.set_table(false, slot, value),
                    n if n == Plain::COMPUTE_TABLE as u64 => state.set_table(true, slot, value),
                    n if n == Plain::GRAPHICS_VIEW as u64 => state.set_view(false, slot, value),
                    n if n == Plain::COMPUTE_VIEW as u64 => state.set_view(true, slot, value),
                    n if n == Plain::GRAPHICS_CONSTANT as u64 => state.set_constants(false, slot, &[value as u32], 0),
                    n if n == Plain::COMPUTE_CONSTANT as u64 => state.set_constants(true, slot, &[value as u32], 0),
                    n if n == Plain::SET_PIPELINE as u64 => state.set_pipeline(value as This),
                    RESET => state.reset(std::ptr::null()),
                    _ => {}
                }
                let replays = op != UPLOAD && op != RESET && op != EXTERNAL && op != BARRIER;
                if replays {
                    armed = false;
                } else if op != UPLOAD {
                    armed = true;
                }
                if op == Plain::DRAW as u64 || op == Plain::DISPATCH as u64 || op == BARRIER {
                    seen.push(state.roots_text());
                }
            }
            seen.push(state.roots_text());
            (seen, left_out, tables.done)
        };
        let (all, none, _) = run(false);
        let (some, left_out, done) = run(true);
        assert_eq!(none, 0);
        assert!(left_out > 1000, "{left_out}");
        assert!(done > 1000, "{done}");
        assert_eq!(all, some);
    }

    #[test]
    fn a_target_is_the_one_at_the_call() {
        let mut slot = [0x5256_5476u64, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let kept = record(slot.as_ptr() as u64);
        slot[1] = 99;
        assert_eq!(kept[1], 2);
        assert_eq!(record(0), [0; RECORD]);
    }
}
