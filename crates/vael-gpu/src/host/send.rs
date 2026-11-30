//! What goes up to copies in the card's memory goes up as it was when its
//! submission was prepared (`VAEL_SEND_OWN`, on by default; `0`: as
//! before).
//!
//! The sends were copies out of the copies' CPU sides, which the card makes
//! when it comes to the submission. By then later submissions are prepared
//! (two frames of them with `VAEL_RELAY`), and their refreshes have
//! written the same CPU sides: the earlier submission's shaders then read a
//! later one's bytes. For what the title's CPU writes that is as on the
//! console (it does not write what the card still reads). But the title's
//! own buffer copies are commands in its lists, and those are done by us
//! when a submission is prepared: "a value to a buffer, a draw that reads
//! it" in one submission and the same with another value in the next is
//! ordinary, and both draws read the second value.
//!
//! So each submission's bytes are taken out of the CPU sides into memory of
//! the submission's own when they are taken from the dirty lists, and the
//! card copies them from there. Runs of a few words, which a refresh that
//! sends only what changed makes many of, go as pairs of offset and value,
//! stored by one dispatch per copy; the others as a copy each.

use super::*;
use crate::shadow::Shadow;

pub(super) fn own() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VAEL_SEND_OWN").is_none_or(|v| v != "0"))
}

/// Runs up to this many bytes go as pairs.
const SHORT: usize = 256;

/// Whether a run of `len` bytes at offset `at` of a copy goes as pairs.
fn short(at: usize, len: usize) -> bool {
    len <= SHORT && at % 4 == 0 && len % 4 == 0
}

/// Whether a run of `len` bytes at offset `at` of a copy in the card's memory
/// is no copy command of its own, but pairs of one dispatch.
pub(crate) fn goes_as_words(at: usize, len: usize) -> bool {
    own() && short(at, len)
}

/// Whether the title's bytes that go in under flights' writes
/// (`Shadow::merge_under_writes`) go in by whole words
/// (`VAEL_UNDER_WORDS=0`: by the bytes that changed, as before).
///
/// By bytes nearly every run (a float's three low bytes) was a copy command
/// of its own, and a submission with more than 4,096 of them stood until the
/// flights had landed: 4 to 14 ms of a steady frame (session play-1125-0203:
/// "more changed runs than a submission sends up"), for some 20 KB. Whole
/// words are pairs of one dispatch, and are not counted.
///
/// A word is taken to be the title's or the shaders', not shared: where the
/// title changed a byte of a word of which a flight's shader writes another
/// byte, that byte is as it was before the flight. The landing rests on the
/// same ([`crate::shadow::exact_back`]).
pub(crate) fn words_under() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| own() && std::env::var_os("VAEL_UNDER_WORDS").is_none_or(|v| v != "0"))
}

const SCATTER: &str = r#"
#define RS "RootConstants(num32BitConstants=2, b0), SRV(t0), UAV(u0)"
cbuffer Part : register(b0) { uint at; uint count; };
ByteAddressBuffer pairs : register(t0);
RWByteAddressBuffer card : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x >= count) return;
    uint2 p = pairs.Load2(at + id.x * 8u);
    card.Store(p.x, p.y);
}
"#;

struct Pass {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

fn pass(host: &Host) -> Option<&'static Pass> {
    static PASS: OnceLock<Option<Pass>> = OnceLock::new();
    PASS.get_or_init(|| {
        let code = compile(SCATTER, windows::core::s!("main"), windows::core::s!("cs_5_1")).ok()?;
        // SAFETY: the code lives through the calls; the root signature is
        // inside it.
        unsafe {
            let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &code).ok()?;
            let pso: ID3D12PipelineState = host
                .device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: code.as_ptr().cast(),
                        BytecodeLength: code.len(),
                    },
                    ..Default::default()
                })
                .ok()?;
            name(&pso, || "vael: changed words sent to the card".into());
            Some(Pass { root, pso })
        }
    })
    .as_ref()
}

/// Memory a submission's sends come from, mapped.
pub(super) struct Memory {
    buffer: ID3D12Resource,
    data: usize,
    size: u64,
}

// SAFETY: a D3D12 object (free-threaded) and its mapping, with one owner.
unsafe impl Send for Memory {}

/// What submissions that have run gave back.
static SPARE: Mutex<Vec<Memory>> = Mutex::new(Vec::new());

/// At most this much is kept (of the card's memory, with [`on_card`]).
fn kept() -> u64 {
    if on_card() { 256 << 20 } else { 768 << 20 }
}

/// Whether the memory lies in the card's memory, written by the CPU through
/// the bus (`VAEL_SEND_BAR=1`): the copies on the card's drawing queue, which
/// nothing overlaps, then cross no bus. In a captured frame they took 5.4 ms of
/// the card's 30 (342 copies), and take 0.4 this way; but filling it takes the
/// submitting thread 8-9 ms a frame instead of 3 (73-93 MB, run card-3 against
/// card-1), so it is a loss while the card waits for that thread: off by
/// default.
pub(super) fn on_card() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VAEL_SEND_BAR").is_some_and(|v| v == "1"))
}

fn ahead() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| ahead_from(std::env::var_os("VAEL_SEND_AHEAD").as_deref()))
}

fn ahead_from(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| v == "1")
}

fn fit(spare: &[Memory], size: u64) -> Option<usize> {
    spare.iter().enumerate().filter(|(_, m)| m.size >= size).min_by_key(|(_, m)| m.size).map(|(i, _)| i)
}

fn class(size: u64) -> u64 {
    size.max(8 << 20).next_power_of_two()
}

fn wants_ahead(spare: &[Memory], taken: u64) -> bool {
    !spare.iter().any(|m| m.size >= taken) && spare.iter().map(|m| m.size).sum::<u64>() + taken <= kept()
}

static MAKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn make_ahead(size: u64) {
    if MAKING.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new().name("vael-sends-ahead".into()).spawn(move || {
        memwait::off_the_frame_path();
        if let Some(host) = host()
            && let Some(m) = make(host, size)
        {
            give_back(m);
        }
        MAKING.store(false, Ordering::Release);
    });
    if spawned.is_err() {
        MAKING.store(false, Ordering::Release);
    }
}

static RESERVE: Mutex<Vec<Memory>> = Mutex::new(Vec::new());

const RESERVED: [u64; 2] = [256 << 20, 512 << 20];

fn reserve_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| reserve_from(std::env::var_os("VAEL_SEND_RESERVE").as_deref()))
}

fn reserve_from(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_none_or(|v| v != "0")
}

fn reserve_early() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    if !reserve_on() || on_card() {
        return;
    }
    STARTED.call_once(|| {
        let spawned = std::thread::Builder::new().name("vael-sends-reserve".into()).spawn(|| {
            memwait::off_the_frame_path();
            let mut made = 0u64;
            for size in RESERVED {
                if crate::residency::critical_commit() {
                    break;
                }
                let Some(host) = host() else { break };
                let Some(m) = make(host, size) else { break };
                made += m.size;
                RESERVE.lock().unwrap_or_else(|e| e.into_inner()).push(m);
            }
            tracing::info!(
                "memory for submissions' sends made early on a thread of its own, for the first large ones (VAEL_SEND_RESERVE=0: not): {} MB",
                made >> 20
            );
        });
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "no thread to make the sends' memory early");
        }
    });
}

fn from_reserve(size: u64) -> Option<Memory> {
    let mut reserve = RESERVE.lock().unwrap_or_else(|e| e.into_inner());
    if crate::residency::pressured() {
        reserve.clear();
    }
    let i = fit(&reserve, size)?;
    Some(reserve.swap_remove(i))
}

fn memory(host: &Host, size: u64) -> Option<Memory> {
    reserve_early();
    {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = fit(&spare, size) {
            let m = spare.swap_remove(i);
            let again = ahead() && wants_ahead(&spare, m.size);
            drop(spare);
            if again {
                make_ahead(m.size);
            }
            return Some(m);
        }
    }
    if let Some(m) = from_reserve(size) {
        return Some(m);
    }
    let made = make(host, class(size));
    if ahead()
        && let Some(m) = &made
    {
        let spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        let again = wants_ahead(&spare, m.size);
        drop(spare);
        if again {
            make_ahead(m.size);
        }
    }
    made
}

fn make(host: &Host, size: u64) -> Option<Memory> {
    let _at = memwait::at(memwait::SITE_SENDS);
    let mapped = if on_card() { host.mapped_card_buffer(size, false) } else { None };
    if let Some((b, _)) = &mapped {
        crate::cardbytes::resource(b, crate::cardbytes::STEPS);
    }
    let (buffer, data) = match mapped {
        Some(made) => made,
        None => host.upload_buffer(size)?,
    };
    crate::keepcard::keep(&host.device, &buffer, size);
    name(&buffer, || "bytes a submission sends up".into());
    Some(Memory {
        buffer,
        data: data as usize,
        size,
    })
}

/// The submission has run.
pub(super) fn give_back(memory: Memory) {
    let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
    spare.push(memory);
    trim(&mut spare, kept());
}

fn trim(spare: &mut Vec<Memory>, most: u64) {
    if !ahead() {
        spare.sort_by_key(|m| std::cmp::Reverse(m.size));
        while spare.iter().map(|m| m.size).sum::<u64>() > most {
            spare.remove(0);
        }
        return;
    }
    for at in trimmed(&spare.iter().map(|m| m.size).collect::<Vec<_>>(), most) {
        spare.remove(at);
    }
}

fn trimmed(sizes: &[u64], most: u64) -> Vec<usize> {
    let largest = (0..sizes.len()).max_by_key(|&i| sizes[i]);
    let mut by_size: Vec<usize> = (0..sizes.len()).filter(|&i| Some(i) != largest).collect();
    by_size.sort_by_key(|&i| sizes[i]);
    let mut sum: u64 = sizes.iter().sum();
    let mut gone = Vec::new();
    for i in by_size {
        if sum <= most {
            break;
        }
        sum -= sizes[i];
        gone.push(i);
    }
    if sum > most
        && let Some(i) = largest
    {
        gone.push(i);
    }
    gone.sort_unstable_by(|a, b| b.cmp(a));
    gone
}

/// Since the last frame-rate line: bytes copied, runs copied, words stored,
/// microseconds of taking them out of the CPU sides.
pub(super) static STATS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// One copy's sends: ranges copied (offset in the copy, in the memory,
/// bytes), and its pairs (where in the memory, how many).
struct Copy {
    runs: Vec<(usize, u64, usize)>,
    pairs: (u64, u32),
}

/// Where a submission's bytes are taken to.
pub(super) struct Own {
    memory: Memory,
    copies: Vec<Copy>,
    used: u64,
    copying: std::sync::Mutex<Option<crate::shadow::Beside>>,
}

/// Runs whose pairs are one piece of work.
const RUNS_AT_A_TIME: usize = 4096;

/// Takes what `dirty` sends up out of the CPU sides.
pub(super) fn take(host: &Host, dirty: &[(std::sync::Arc<Shadow>, Vec<(usize, usize)>)]) -> Option<Own> {
    let began = std::time::Instant::now();
    pass(host)?;
    // Runs of whole words of the copy: only those are pairs. (A byte beside
    // them in a word may be the card's.)
    let short = |&(a, b): &(usize, usize)| short(a, b - a);
    let mut at = 0u64;
    let mut copies = Vec::with_capacity(dirty.len());
    for (_, ranges) in dirty {
        let mut runs = Vec::new();
        for &(a, b) in ranges.iter().filter(|r| !short(r)) {
            runs.push((a, at, b - a));
            at += ((b - a) as u64).next_multiple_of(16);
        }
        let words: usize = ranges.iter().filter(|r| short(r)).map(|r| (r.1 - r.0) / 4).sum();
        copies.push(Copy { runs, pairs: (at, words as u32) });
        at += (words as u64 * 8).next_multiple_of(16);
    }
    if at == 0 {
        return None;
    }
    let memory = memory(host, at)?;
    let mut moves: Vec<(usize, usize, usize)> = Vec::new();
    let mut work: Vec<(usize, &[(usize, usize)], usize)> = Vec::new();
    for ((shadow, ranges), copy) in dirty.iter().zip(&copies) {
        let from = shadow.card_data() as usize;
        moves.extend(copy.runs.iter().map(|&(a, to, n)| (from + a, memory.data + to as usize, n)));
        // (80,000 runs of some words a frame: in pieces of work.)
        let mut to = memory.data + copy.pairs.0 as usize;
        for ranges in ranges.chunks(RUNS_AT_A_TIME) {
            let words: usize = ranges.iter().filter(|r| short(r)).map(|r| (r.1 - r.0) / 4).sum();
            if words > 0 {
                work.push((from, ranges, to));
                to += words * 8;
            }
        }
    }
    let one = |i: usize| {
        let (from, ranges, to) = work[i];
        let mut to = to as *mut [u32; 2];
        for &(a, b) in ranges.iter().filter(|r| short(r)) {
            for offset in (a..b).step_by(4) {
                // SAFETY: inside the copy's mapping (its CPU side, which
                // the thread that asked, and waits, alone writes in these
                // ranges) and inside the memory, which has room for every
                // pair, a piece of work's behind the last one's.
                unsafe {
                    let word = ((from + offset) as *const u32).read_unaligned();
                    to.write([offset as u32, word]);
                    to = to.add(1);
                }
            }
        }
    };
    crate::land::each_under(work.len(), &one);
    STATS[0].fetch_add(moves.iter().map(|m| m.2 as u64).sum(), Ordering::Relaxed);
    STATS[1].fetch_add(moves.len() as u64, Ordering::Relaxed);
    STATS[2].fetch_add(copies.iter().map(|c| u64::from(c.pairs.1)).sum(), Ordering::Relaxed);
    let copying = if beside() {
        Some(crate::shadow::copy_beside(moves))
    } else {
        crate::shadow::copy_all(moves);
        None
    };
    STATS[3].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
    Some(Own {
        memory,
        copies,
        used: at,
        copying: std::sync::Mutex::new(copying),
    })
}

fn beside() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VAEL_SEND_BESIDE"))
}

impl Own {
    /// Records the sends into `list`; the copies that `looked` says are in
    /// `COPY_DEST`, the others in the common state. Those with a "before" are
    /// left readable by compute shaders.
    ///
    /// # Safety
    /// An open list of ours, whose compute state is set anew behind this.
    pub(super) unsafe fn record(
        &self,
        host: &Host,
        list: &ID3D12GraphicsCommandList,
        dirty: &[(std::sync::Arc<Shadow>, Vec<(usize, usize)>)],
        looked: impl Fn(&Shadow) -> bool,
        windows: &[Option<(&ID3D12Resource, u64)>],
    ) {
        let read = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
        let write = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        let dest = D3D12_RESOURCE_STATE_COPY_DEST;
        let (mut first, mut last) = (Vec::new(), Vec::new());
        for ((shadow, _), copy) in dirty.iter().zip(&self.copies) {
            for &(a, from, n) in &copy.runs {
                for (done, source, at, bytes) in self.split(windows, from, n as u64) {
                    unsafe { list.CopyBufferRegion(&shadow.buffer, a as u64 + done, source, at, bytes) };
                }
            }
            let mut state = (looked(shadow) || !copy.runs.is_empty()).then_some(dest);
            if copy.pairs.1 > 0 {
                if let Some(was) = state {
                    first.push(transition(&shadow.buffer, was, write));
                }
                state = Some(write);
            }
            let hashed = shadow.card_sides().is_some_and(|(_, before, _)| before.is_some());
            if let Some(was) = state
                && hashed
                && (!copy.runs.is_empty() || copy.pairs.1 > 0)
            {
                last.push(transition(&shadow.buffer, was, read));
            }
        }
        unsafe {
            if !first.is_empty() {
                crate::host::record_barriers(&list, &first);
            }
            if let Some(pass) = pass(host)
                && self.copies.iter().any(|c| c.pairs.1 > 0)
            {
                list.SetComputeRootSignature(&pass.root);
                list.SetPipelineState(&pass.pso);
                for ((shadow, _), copy) in dirty.iter().zip(&self.copies).filter(|(_, c)| c.pairs.1 > 0) {
                    list.SetComputeRootUnorderedAccessView(2, shadow.buffer.GetGPUVirtualAddress());
                    const MOST: u32 = 64 * D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION;
                    let (at, words) = copy.pairs;
                    for (done, source, base, bytes) in self.split(windows, at, u64::from(words) * 8) {
                        let start = base - (at + done) % upq::PIECE;
                        list.SetComputeRootShaderResourceView(1, source.GetGPUVirtualAddress() + start);
                        let within = (base - start) as u32;
                        let count = (bytes / 8) as u32;
                        let mut put = 0;
                        while put < count {
                            let n = (count - put).min(MOST);
                            let constants = [within + put * 8, n];
                            list.SetComputeRoot32BitConstants(0, 2, constants.as_ptr().cast(), 0);
                            list.Dispatch(n.div_ceil(64), 1, 1);
                            put += n;
                        }
                    }
                }
            }
            if !last.is_empty() {
                crate::host::record_barriers(&list, &last);
            }
        }
    }

    fn split<'a>(&'a self, windows: &[Option<(&'a ID3D12Resource, u64)>], from: u64, bytes: u64) -> Vec<(u64, &'a ID3D12Resource, u64, u64)> {
        let mut parts = Vec::new();
        let mut done = 0;
        while done < bytes {
            let x = from + done;
            let k = (x / upq::PIECE) as usize;
            let within = x % upq::PIECE;
            let n = (bytes - done).min(upq::PIECE - within);
            match windows.get(k).copied().flatten() {
                Some((bounce, at)) => parts.push((done, bounce, at + within, n)),
                None => parts.push((done, &self.memory.buffer, x, n)),
            }
            done += n;
        }
        parts
    }

    /// The memory, to be kept until the submission has run.
    pub(super) fn source(&self) -> (&ID3D12Resource, u64) {
        self.copied();
        (&self.memory.buffer, self.used)
    }

    pub(super) fn copied(&self) {
        let copying = self.copying.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(copying) = copying {
            let began = std::time::Instant::now();
            copying.join();
            STATS[3].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
    }

    pub(super) fn memory(self) -> Memory {
        self.copied();
        self.memory
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_largest_is_kept_and_the_smallest_go_first() {
        let mb = 1u64 << 20;
        assert_eq!(trimmed(&[256 * mb, 8 * mb, 512 * mb, 16 * mb], 768 * mb), vec![3, 1]);
        assert_eq!(trimmed(&[256 * mb, 8 * mb, 512 * mb], 768 * mb), vec![1]);
        assert_eq!(trimmed(&[256 * mb, 8 * mb, 512 * mb, 16 * mb], 512 * mb), vec![3, 1, 0]);
        assert_eq!(trimmed(&[1024 * mb, 8 * mb], 768 * mb), vec![1, 0]);
        assert!(trimmed(&[8 * mb, 8 * mb], 768 * mb).is_empty());
        assert!(trimmed(&[], 768 * mb).is_empty());
    }

    #[test]
    fn the_early_reserve_is_on_unless_turned_off_and_covers_the_first_large_sends() {
        assert!(reserve_from(None));
        assert!(!reserve_from(Some(std::ffi::OsStr::new("0"))));
        assert!(reserve_from(Some(std::ffi::OsStr::new("1"))));
        assert!(RESERVED.iter().all(|&r| class(r) == r));
        assert_eq!(RESERVED.iter().sum::<u64>(), 768 << 20);
    }

    #[test]
    fn making_ahead_is_off_unless_asked_for() {
        assert!(!ahead_from(None));
        assert!(!ahead_from(Some(std::ffi::OsStr::new("0"))));
        assert!(ahead_from(Some(std::ffi::OsStr::new("1"))));
    }

    #[test]
    fn sizes_go_by_doubles_from_eight_megabytes() {
        assert_eq!(class(1), 8 << 20);
        assert_eq!(class((8 << 20) + 1), 16 << 20);
        assert_eq!(class(92 << 20), 128 << 20);
        assert_eq!(class(200 << 20), 256 << 20);
    }
}
