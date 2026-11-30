use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

static ON: AtomicBool = AtomicBool::new(false);
static LINES: AtomicU64 = AtomicU64::new(0);
const MOST_LINES: u64 = 3_000_000;

type Sink = Mutex<BufWriter<std::fs::File>>;

fn sinks() -> &'static Mutex<HashMap<&'static str, Sink>> {
    static S: OnceLock<Mutex<HashMap<&'static str, Sink>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

fn dir() -> &'static Mutex<Option<PathBuf>> {
    static D: Mutex<Option<PathBuf>> = Mutex::new(None);
    &D
}

pub(crate) fn line(file: &'static str, text: std::fmt::Arguments) {
    if !ON.load(Ordering::Relaxed) || LINES.fetch_add(1, Ordering::Relaxed) >= MOST_LINES {
        return;
    }
    let mut all = sinks().lock().unwrap_or_else(|e| e.into_inner());
    if !all.contains_key(file) {
        let Some(d) = dir().lock().unwrap_or_else(|e| e.into_inner()).clone() else { return };
        let Ok(f) = std::fs::File::create(d.join(file)) else { return };
        all.insert(file, Mutex::new(BufWriter::with_capacity(1 << 20, f)));
    }
    if let Some(s) = all.get(file) {
        let _ = writeln!(s.lock().unwrap_or_else(|e| e.into_inner()), "{text}");
    }
}

pub(crate) fn flush() {
    for s in sinks().lock().unwrap_or_else(|e| e.into_inner()).values() {
        let _ = s.lock().unwrap_or_else(|e| e.into_inner()).flush();
    }
}

fn ms() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis())
}

fn main_range() -> Option<(u64, u64)> {
    let base = crate::runtime::main_image()?;
    Some((base as u64, crate::game_dump::image_size(base) as u64))
}

pub fn attribute(frames: &[u64], main: (u64, u64)) -> Vec<u64> {
    frames.iter().filter(|&&f| f >= main.0 && f < main.0 + main.1).map(|f| f - main.0).collect()
}

fn this_thread() -> u32 {
    unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }
}

fn hex_list(v: &[u64]) -> String {
    v.iter().map(|r| format!("{r:x}")).collect::<Vec<_>>().join(",")
}

pub(crate) fn file_opened(object: usize, path: &str) {
    if ON.load(Ordering::Relaxed) {
        line("files.tsv", format_args!("{}\t{object:x}\t{path}", ms()));
    }
}

pub(crate) fn request(source: usize, offset: u64, size: u32, destination: u32, name: &str) {
    if !ON.load(Ordering::Relaxed) {
        return;
    }
    let Some(main) = main_range() else { return };
    let mut frames = [std::ptr::null_mut(); 24];
    let n = unsafe { windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace(1, frames.len() as u32, frames.as_mut_ptr(), std::ptr::null_mut()) };
    let pcs: Vec<u64> = frames[..usize::from(n)].iter().map(|&p| p as u64).collect();
    let rvas = attribute(&pcs, main);
    line("requests.tsv", format_args!("{}\t{}\t{source:x}\t{offset:x}\t{size}\t{destination}\t{name}\t{}", ms(), this_thread(), hex_list(&rvas)));
}

fn input_threads() -> &'static Mutex<HashMap<u32, u64>> {
    static T: OnceLock<Mutex<HashMap<u32, u64>>> = OnceLock::new();
    T.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn input_read() {
    let me = this_thread();
    vael_gpu::modmenu::drain_calls(me);
    if ON.load(Ordering::Relaxed) || super::safepoint_wanted() {
        *input_threads().lock().unwrap_or_else(|e| e.into_inner()).entry(me).or_insert(0) += 1;
    }
}

pub(crate) fn input_thread_counts() -> HashMap<u32, u64> {
    input_threads().lock().unwrap_or_else(|e| e.into_inner()).clone()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Frame {
    pub ret: u64,
    pub func: u64,
}

pub fn frames_text(frames: &[Frame]) -> String {
    frames.iter().map(|f| format!("{:x}:{:x}", f.ret, f.func)).collect::<Vec<_>>().join(",")
}

pub fn parse_frames(text: &str) -> Vec<Frame> {
    text.split(',')
        .filter_map(|p| {
            let (r, f) = p.split_once(':')?;
            Some(Frame { ret: u64::from_str_radix(r, 16).ok()?, func: u64::from_str_radix(f, 16).ok()? })
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Site {
    pub ret: u64,
    pub caller: u64,
    pub callees: usize,
    pub hits: usize,
}

pub fn dispatch_sites(stacks: &[Vec<Frame>]) -> Vec<Site> {
    let mut seen: HashMap<u64, (u64, HashSet<u64>, usize)> = HashMap::new();
    for s in stacks {
        for w in s.windows(2) {
            let e = seen.entry(w[1].ret).or_insert((w[1].func, HashSet::new(), 0));
            e.1.insert(w[0].func);
            e.2 += 1;
        }
    }
    let mut out: Vec<Site> = seen.into_iter().map(|(ret, (caller, c, hits))| Site { ret, caller, callees: c.len(), hits }).collect();
    out.sort_by_key(|s| (std::cmp::Reverse(s.callees), std::cmp::Reverse(s.hits), s.ret));
    out
}

pub fn first_frames(stacks: &[Vec<u64>]) -> Vec<(u64, usize)> {
    let mut count: BTreeMap<u64, usize> = BTreeMap::new();
    for s in stacks {
        if let Some(&f) = s.first() {
            *count.entry(f).or_insert(0) += 1;
        }
    }
    let mut out: Vec<(u64, usize)> = count.into_iter().collect();
    out.sort_by_key(|&(f, n)| (std::cmp::Reverse(n), f));
    out
}

pub(crate) fn sample_once(main: (u64, u64)) -> usize {
    let mut n = 0;
    for id in vael_loader::sample::threads() {
        let pcs = vael_loader::sample::stack_of(id);
        let frames: Vec<Frame> = pcs
            .iter()
            .filter(|&&pc| pc >= main.0 && pc < main.0 + main.1)
            .map(|&pc| Frame { ret: pc - main.0, func: vael_loader::sample::function_start(pc).map_or(0, |s| s.saturating_sub(main.0)) })
            .collect();
        if frames.len() >= 2 {
            line("samples.tsv", format_args!("{}\t{id}\t{}", ms(), frames_text(&frames)));
            n += 1;
        }
    }
    n
}

pub(crate) fn start(at: &Path) {
    *dir().lock().unwrap_or_else(|e| e.into_inner()) = Some(at.to_owned());
    ON.store(true, Ordering::Release);
    let made = std::thread::Builder::new().name("vael-discover-sampler".into()).spawn(|| {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
        let mut last_flush = Instant::now();
        loop {
            std::thread::sleep(Duration::from_millis(250));
            if let Some(main) = main_range() {
                sample_once(main);
            }
            if last_flush.elapsed() > Duration::from_secs(2) {
                flush();
                last_flush = Instant::now();
            }
        }
    });
    if let Err(e) = made {
        tracing::warn!(error = %e, "discover: the stack sampler did not start");
    }
}

const SLOTS: usize = 4096;
static HIT_THREAD: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static HIT_PC: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static HITS: AtomicUsize = AtomicUsize::new(0);
static WATCHING: AtomicBool = AtomicBool::new(false);

const CALLS: usize = 20_000;
pub(crate) const WORDS: usize = 13;
static CALL: [[AtomicU64; WORDS]; CALLS] = [const { [const { AtomicU64::new(0) }; WORDS] }; CALLS];
static CALLED: AtomicUsize = AtomicUsize::new(0);
static TRACING: AtomicBool = AtomicBool::new(false);
static STEPPING: [AtomicU64; 64] = [const { AtomicU64::new(0) }; 64];

fn read_word(at: u64) -> u64 {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    if at < 0x10000 {
        return 0;
    }
    let mut v = 0u64;
    let mut got = 0usize;
    unsafe { ReadProcessMemory(GetCurrentProcess(), at as *const _, (&raw mut v).cast(), 8, &mut got) };
    v
}

unsafe extern "system" fn on_step(info: *mut windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS) -> i32 {
    const SINGLE_STEP: i32 = 0x8000_0004_u32 as i32;
    const TRAP: u32 = 0x100;
    const RESUME: u32 = 0x1_0000;
    let info = unsafe { &*info };
    let record = unsafe { &*info.ExceptionRecord };
    let context = unsafe { &mut *info.ContextRecord };
    if record.ExceptionCode != SINGLE_STEP {
        return 0;
    }
    let me = u64::from(this_thread());
    let mine = STEPPING.iter().position(|s| s.load(Ordering::Relaxed) >> 32 == me);
    if context.Dr6 & 0x4000 != 0
        && let Some(k) = mine
    {
        let slot = (STEPPING[k].load(Ordering::Relaxed) & 0xffff_ffff) as usize;
        STEPPING[k].store(0, Ordering::Relaxed);
        if slot < CALLS {
            CALL[slot][1].store(context.Rip, Ordering::Relaxed);
        }
        context.EFlags &= !TRAP;
        context.Dr6 = 0;
        return -1;
    }
    if context.Dr6 & 0x3 == 0 {
        return 0;
    }
    if context.Dr6 & 1 != 0 && WATCHING.load(Ordering::Relaxed) {
        let i = HITS.fetch_add(1, Ordering::Relaxed);
        if i < SLOTS {
            HIT_THREAD[i].store(me, Ordering::Relaxed);
            HIT_PC[i].store(context.Rip, Ordering::Relaxed);
        }
    }
    if context.Dr6 & 2 != 0 {
        context.EFlags |= RESUME;
        if TRACING.load(Ordering::Relaxed) {
            let i = CALLED.fetch_add(1, Ordering::Relaxed);
            if i < CALLS {
                let regs = [me, 0, context.Rcx, context.Rdx, context.R8, context.R9];
                for (w, v) in regs.iter().enumerate() {
                    CALL[i][w].store(*v, Ordering::Relaxed);
                }
                for k in 0..WORDS - 6 {
                    CALL[i][6 + k].store(read_word(context.Rcx.wrapping_add(8 * k as u64)), Ordering::Relaxed);
                }
                if STEPPING.iter().any(|s| s.compare_exchange(0, (me << 32) | i as u64, Ordering::Relaxed, Ordering::Relaxed).is_ok()) {
                    context.EFlags |= TRAP;
                }
            }
        }
    }
    context.Dr6 = 0;
    -1
}

fn handler() {
    static HANDLER: std::sync::Once = std::sync::Once::new();
    HANDLER.call_once(|| unsafe {
        windows_sys::Win32::System::Diagnostics::Debug::AddVectoredExceptionHandler(1, Some(on_step));
    });
}

pub fn dr7(old: u64, slot: u32, at: u64, kind: u64, len: u64) -> u64 {
    let size = match len {
        1 => 0b00,
        2 => 0b01,
        8 => 0b10,
        _ => 0b11,
    };
    let shift = 16 + 4 * u64::from(slot);
    let cleared = old & !(0b11 << (2 * slot)) & !(0b1111 << shift);
    if at == 0 {
        cleared
    } else {
        cleared | (1 << (2 * slot)) | (kind << shift) | ((if kind == 0 { 0 } else { size }) << (shift + 2))
    }
}

fn arm(id: u32, slot: u32, at: u64, kind: u64, len: u64) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, CONTEXT_DEBUG_REGISTERS_AMD64, GetThreadContext, SetThreadContext};
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, SuspendThread, THREAD_GET_CONTEXT, THREAD_SET_CONTEXT, THREAD_SUSPEND_RESUME};
    #[repr(C, align(16))]
    struct Aligned(CONTEXT);
    let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_SET_CONTEXT, 0, id) };
    if thread.is_null() {
        return false;
    }
    let mut ok = false;
    if unsafe { SuspendThread(thread) } != u32::MAX {
        let mut c = Aligned(unsafe { std::mem::zeroed() });
        c.0.ContextFlags = CONTEXT_DEBUG_REGISTERS_AMD64;
        if unsafe { GetThreadContext(thread, &mut c.0) } != 0 {
            if slot == 0 {
                c.0.Dr0 = at;
            } else {
                c.0.Dr1 = at;
            }
            c.0.Dr7 = dr7(c.0.Dr7, slot, at, kind, len);
            ok = unsafe { SetThreadContext(thread, &c.0) } != 0;
        }
        unsafe { ResumeThread(thread) };
    }
    unsafe { CloseHandle(thread) };
    ok
}

pub(crate) fn writers(at: u64, len: u64, for_how_long: Duration) -> Vec<(u32, u64)> {
    handler();
    HITS.store(0, Ordering::Release);
    WATCHING.store(true, Ordering::Release);
    let threads = vael_loader::sample::threads();
    let armed = threads.iter().filter(|&&id| arm(id, 0, at, 0b01, len)).count();
    std::thread::sleep(for_how_long);
    for &id in &threads {
        arm(id, 0, 0, 0, len);
    }
    WATCHING.store(false, Ordering::Release);
    let n = HITS.load(Ordering::Acquire).min(SLOTS);
    tracing::info!(armed, hits = n, at = format_args!("{at:#x}"), "discover: who writes this");
    (0..n).map(|i| (HIT_THREAD[i].load(Ordering::Relaxed) as u32, HIT_PC[i].load(Ordering::Relaxed))).collect()
}

pub fn call_len(code: &[u8]) -> Option<usize> {
    let mut i = 0;
    if code.first().is_some_and(|b| (0x40..=0x4f).contains(b)) {
        i = 1;
    }
    if code.get(i) != Some(&0xff) {
        return None;
    }
    let modrm = *code.get(i + 1)?;
    if (modrm >> 3) & 7 != 2 {
        return None;
    }
    let md = modrm >> 6;
    let rm = modrm & 7;
    let mut n = i + 2;
    if md == 3 {
        return Some(n);
    }
    if rm == 4 {
        let sib = *code.get(n)?;
        n += 1;
        if md == 0 && sib & 7 == 5 {
            n += 4;
        }
    } else if md == 0 && rm == 5 {
        n += 4;
    }
    n += match md {
        1 => 1,
        2 => 4,
        _ => 0,
    };
    Some(n)
}

pub fn call_before(code: &[u8]) -> Option<usize> {
    let len = (2..=7.min(code.len())).find(|&len| call_len(&code[code.len() - len..]) == Some(len))?;
    let with_rex = len + 1 <= code.len() && call_len(&code[code.len() - len - 1..]) == Some(len + 1);
    Some(code.len() - if with_rex { len + 1 } else { len })
}

pub(crate) fn trace_calls(site: u64, for_how_long: Duration) -> Vec<[u64; WORDS]> {
    handler();
    CALLED.store(0, Ordering::Release);
    for s in &STEPPING {
        s.store(0, Ordering::Relaxed);
    }
    TRACING.store(true, Ordering::Release);
    let threads = vael_loader::sample::threads();
    let armed = threads.iter().filter(|&&id| arm(id, 1, site, 0, 1)).count();
    let t = Instant::now();
    while t.elapsed() < for_how_long && CALLED.load(Ordering::Relaxed) < CALLS {
        std::thread::sleep(Duration::from_millis(20));
    }
    for &id in &threads {
        arm(id, 1, 0, 0, 1);
    }
    TRACING.store(false, Ordering::Release);
    std::thread::sleep(Duration::from_millis(50));
    let n = CALLED.load(Ordering::Acquire).min(CALLS);
    tracing::info!(armed, calls = n, site = format_args!("{site:#x}"), "discover: calls through the busiest dispatch site");
    (0..n).map(|i| std::array::from_fn(|w| CALL[i][w].load(Ordering::Relaxed))).collect()
}

pub fn busiest(hits: &[(u32, u64)], main: (u64, u64)) -> Option<u32> {
    let mut count: HashMap<u32, usize> = HashMap::new();
    for &(t, pc) in hits {
        if pc >= main.0 && pc < main.0 + main.1 {
            *count.entry(t).or_insert(0) += 1;
        }
    }
    count.into_iter().max_by_key(|&(t, n)| (n, std::cmp::Reverse(t))).map(|(t, _)| t)
}

pub fn safe_point(writer: Option<u32>, input: &HashMap<u32, u64>) -> Option<u32> {
    let w = writer?;
    input.get(&w).is_some_and(|&n| n >= 10).then_some(w)
}

pub(crate) fn census(mem: &dyn super::mem::Mem) -> HashMap<u64, u64> {
    let main = mem.main();
    let Some((_, sections)) = crate::game_dump::sections(main.0 as usize) else { return HashMap::new() };
    let exec: Vec<(u64, u64)> = sections.iter().filter(|s| s.flags & 0x2000_0000 != 0).map(|s| (main.0 + s.rva as u64, main.0 + (s.rva + s.size) as u64)).collect();
    let in_exec = |v: u64| exec.iter().any(|&(a, b)| v >= a && v < b);
    let mut known: HashMap<u64, bool> = HashMap::new();
    let mut counts: HashMap<u64, u64> = HashMap::new();
    mem.each(&mut |addr, data| {
        if addr >= main.0 && addr < main.0 + main.1 {
            return;
        }
        let mut off = (addr.next_multiple_of(8) - addr) as usize;
        while off + 8 <= data.len() {
            let v = u64::from_le_bytes(data[off..off + 8].try_into().unwrap_or([0; 8]));
            off += 8;
            if v < main.0 || v >= main.0 + main.1 || v & 7 != 0 {
                continue;
            }
            let is = *known.entry(v).or_insert_with(|| !in_exec(v) && (0..2).all(|k| mem.read_u64(v + 8 * k).is_some_and(in_exec)));
            if is {
                *counts.entry(v - main.0).or_insert(0) += 1;
            }
        }
    });
    counts
}

pub fn census_change(before: &HashMap<u64, u64>, after: &HashMap<u64, u64>) -> Vec<(u64, i64, u64)> {
    let mut keys: HashSet<u64> = before.keys().copied().collect();
    keys.extend(after.keys().copied());
    let mut out: Vec<(u64, i64, u64)> = keys
        .into_iter()
        .map(|k| {
            let a = before.get(&k).copied().unwrap_or(0);
            let b = after.get(&k).copied().unwrap_or(0);
            (k, b as i64 - a as i64, b)
        })
        .filter(|c| c.1 != 0)
        .collect();
    out.sort_by_key(|c| (std::cmp::Reverse(c.1.abs()), c.0));
    out
}

pub(crate) fn write_census(phase: &str, counts: &HashMap<u64, u64>) {
    let mut rows: Vec<(&u64, &u64)> = counts.iter().collect();
    rows.sort();
    for (v, n) in rows {
        line("vtables.tsv", format_args!("{phase}\t{v:x}\t{n}"));
    }
    flush();
}

pub fn summary(dir: &Path, out: &mut dyn Write) -> std::io::Result<()> {
    let text = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap_or_default();
    let samples: Vec<Vec<Frame>> = text("samples.tsv").lines().filter_map(|l| l.split('\t').nth(2).map(parse_frames)).collect();
    writeln!(out, "{} stack samples", samples.len())?;
    writeln!(out, "indirect call sites with the most different callees (a script VM's native call is the top one when scripts ran):")?;
    for s in dispatch_sites(&samples).into_iter().take(15) {
        writeln!(out, "  ret main+{:#x} in main+{:#x}: {} callees, {} hits", s.ret, s.caller, s.callees, s.hits)?;
    }
    let reqs = text("requests.tsv");
    let mut stacks: Vec<Vec<u64>> = Vec::new();
    let mut names: BTreeMap<String, usize> = BTreeMap::new();
    for l in reqs.lines() {
        let c: Vec<&str> = l.split('\t').collect();
        if c.len() >= 8 {
            *names.entry(c[6].to_owned()).or_insert(0) += 1;
            stacks.push(c[7].split(',').filter_map(|x| u64::from_str_radix(x, 16).ok()).collect());
        }
    }
    writeln!(out, "{} streaming requests; names given: {}", stacks.len(), names.len())?;
    for (n, k) in names.iter().take(20) {
        writeln!(out, "  {k:8} {n}")?;
    }
    writeln!(out, "first game frame of the requests:")?;
    for (f, n) in first_frames(&stacks).into_iter().take(10) {
        writeln!(out, "  main+{f:#x}: {n}")?;
    }
    for f in ["writers.tsv", "census-change.tsv"] {
        let t = text(f);
        writeln!(out, "{f}: {} lines", t.lines().count())?;
        for l in t.lines().take(20) {
            writeln!(out, "  {l}")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stacks_are_attributed_to_the_game_image() {
        let main = (0x1_4000_0000u64, 0x1000_0000u64);
        assert_eq!(attribute(&[0x7ff0_0000_0000, 0x1_4000_1234, 0x1_5000_0000, 0x1_4fff_fff0], main), vec![0x1234, 0xfff_fff0]);
        let f = vec![Frame { ret: 0x10, func: 0x5 }, Frame { ret: 0x200, func: 0x1f0 }];
        assert_eq!(parse_frames(&frames_text(&f)), f);
        assert_eq!(first_frames(&[vec![5, 6], vec![5], vec![7]]), vec![(5, 2), (7, 1)]);
    }

    #[test]
    fn the_call_site_with_most_callees_is_the_dispatcher() {
        let vm = |native: u64| vec![Frame { ret: native + 3, func: native }, Frame { ret: 0x9000, func: 0x8000 }, Frame { ret: 0x100, func: 0x50 }];
        let mut stacks: Vec<Vec<Frame>> = (0..6).map(|i| vm(0x2000 + i * 0x100)).collect();
        stacks.push(vec![Frame { ret: 0x3333, func: 0x3300 }, Frame { ret: 0x4444, func: 0x4400 }]);
        stacks.push(vec![Frame { ret: 0x3333, func: 0x3300 }, Frame { ret: 0x4444, func: 0x4400 }]);
        let sites = dispatch_sites(&stacks);
        assert_eq!(sites[0], Site { ret: 0x9000, caller: 0x8000, callees: 6, hits: 6 });
    }

    #[test]
    fn indirect_calls_are_found_from_their_return_address() {
        assert_eq!(call_len(&[0xff, 0xd0]), Some(2));
        assert_eq!(call_len(&[0x41, 0xff, 0xd3]), Some(3));
        assert_eq!(call_len(&[0xff, 0x15, 1, 2, 3, 4]), Some(6));
        assert_eq!(call_len(&[0xff, 0x14, 0xc1]), Some(3));
        assert_eq!(call_len(&[0xff, 0x50, 0x18]), Some(3));
        assert_eq!(call_len(&[0xff, 0x90, 1, 2, 3, 4]), Some(6));
        assert_eq!(call_len(&[0xff, 0xe0]), None);
        assert_eq!(call_before(&[0x90, 0x48, 0x8b, 0xcb, 0xff, 0x14, 0xc1]), Some(4));
        assert_eq!(call_before(&[0x90, 0x90, 0x41, 0xff, 0xd3]), Some(2));
        assert_eq!(call_before(&[0x90, 0x90, 0x90]), None);
        assert_eq!(dr7(0, 1, 0x1000, 0, 1), 0b100);
        assert_eq!(dr7(0, 0, 0x1000, 0b01, 4), 1 | (0b01 << 16) | (0b11 << 18));
        assert_eq!(dr7(dr7(0, 0, 0x1000, 0b01, 4), 0, 0, 0, 4), 0);
    }

    #[inline(never)]
    extern "win64" fn traced(a: u64, b: u64) -> u64 {
        std::hint::black_box(a ^ b)
    }

    #[test]
    fn a_traced_call_site_gives_the_arguments_and_where_it_went() {
        let entry = traced as usize as u64;
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let t = std::thread::spawn(move || {
            let f: extern "win64" fn(u64, u64) -> u64 = std::hint::black_box(traced);
            let _ = go_rx.recv();
            for i in 0..20 {
                std::hint::black_box(f(0x1234_5678, i));
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        std::thread::sleep(Duration::from_millis(20));
        let tracer = std::thread::spawn(move || trace_calls(entry, Duration::from_millis(400)));
        std::thread::sleep(Duration::from_millis(100));
        go_tx.send(()).unwrap();
        let calls = tracer.join().unwrap();
        t.join().unwrap();
        assert!(calls.len() >= 5, "{}", calls.len());
        assert!(calls.iter().all(|c| c[2] == 0x1234_5678 && c[1] != 0));
    }

    #[test]
    fn the_safe_point_is_the_writer_that_also_reads_the_pad() {
        let main = (0x1000u64, 0x1000u64);
        let hits = vec![(7, 0x1100), (7, 0x1100), (9, 0x1200), (9, 0x9_9999)];
        assert_eq!(busiest(&hits, main), Some(7));
        let mut input = HashMap::new();
        input.insert(9u32, 500u64);
        assert_eq!(safe_point(Some(7), &input), None);
        input.insert(7, 600);
        assert_eq!(safe_point(Some(7), &input), Some(7));
        assert_eq!(safe_point(None, &input), None);
    }

    #[test]
    fn a_write_watch_sees_the_writing_thread() {
        static CELL: AtomicU64 = AtomicU64::new(0);
        let at = CELL.as_ptr() as u64;
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let (id_tx, id_rx) = std::sync::mpsc::channel();
        let t = std::thread::spawn(move || {
            id_tx.send(this_thread()).unwrap();
            let _ = go_rx.recv();
            for i in 0..50 {
                CELL.store(i, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        let writer = id_rx.recv().unwrap();
        let watcher = std::thread::spawn(move || writers(at, 8, Duration::from_millis(400)));
        std::thread::sleep(Duration::from_millis(100));
        go_tx.send(()).unwrap();
        let hits = watcher.join().unwrap();
        t.join().unwrap();
        assert!(hits.iter().any(|&(th, _)| th == writer), "{hits:?}");
        let census = census_change(&HashMap::from([(1, 5), (2, 3)]), &HashMap::from([(1, 9), (3, 1)]));
        assert_eq!(census, vec![(1, 4, 9), (2, -3, 0), (3, 1, 1)]);
    }
}
