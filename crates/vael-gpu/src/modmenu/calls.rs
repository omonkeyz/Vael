use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Arg {
    Int(u64),
    Float(f32),
    Pos(usize, f32),
    Value(String),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Recipe {
    pub(crate) key: String,
    pub(crate) rva: usize,
    pub(crate) args: Vec<Arg>,
}

pub(crate) fn arg(text: &str) -> Option<Arg> {
    if let Some(n) = text.strip_prefix("i:") {
        let n = n.trim();
        return match n.strip_prefix("0x") {
            Some(h) => u64::from_str_radix(h, 16).ok(),
            None => n.parse::<i64>().ok().map(|v| v as u64),
        }
        .map(Arg::Int);
    }
    if let Some(x) = text.strip_prefix("f:") {
        return x.parse().ok().map(Arg::Float);
    }
    if let Some(v) = text.strip_prefix("v:") {
        return (!v.is_empty()).then(|| Arg::Value(v.to_owned()));
    }
    for (i, axis) in ["px", "py", "pz"].iter().enumerate() {
        if let Some(rest) = text.strip_prefix(axis) {
            let add = if rest.is_empty() { 0.0 } else { rest.parse().ok()? };
            return Some(Arg::Pos(i, add));
        }
    }
    None
}

pub(crate) fn recipe(words: &[&str]) -> Option<Recipe> {
    let [key, at, rest @ ..] = words else { return None };
    let rva = at.strip_prefix("main+")?;
    let rva = usize::from_str_radix(rva.strip_prefix("0x")?, 16).ok()?;
    if rest.len() > 8 {
        return None;
    }
    let args = rest.iter().map(|w| arg(w)).collect::<Option<Vec<_>>>()?;
    Some(Recipe { key: (*key).to_owned(), rva, args })
}

pub(crate) fn words(args: &[Arg], position: Option<[f32; 3]>, value: &dyn Fn(&str) -> Option<u64>) -> Option<[u64; 8]> {
    let mut out = [0u64; 8];
    for (i, a) in args.iter().enumerate() {
        out[i] = match a {
            Arg::Int(n) => *n,
            Arg::Float(x) => u64::from(x.to_bits()),
            Arg::Pos(axis, add) => u64::from((position?[*axis] + add).to_bits()),
            Arg::Value(name) => value(name)?,
        };
    }
    Some(out)
}

#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) unsafe fn call_raw(f: usize, args: &[u64; 8]) -> u64 {
    let ret: u64;
    unsafe {
        core::arch::asm!(
            "mov r12, rsp",
            "and rsp, -16",
            "sub rsp, 0x40",
            "mov rax, [r10 + 0x20]",
            "mov [rsp + 0x20], rax",
            "mov rax, [r10 + 0x28]",
            "mov [rsp + 0x28], rax",
            "mov rax, [r10 + 0x30]",
            "mov [rsp + 0x30], rax",
            "mov rax, [r10 + 0x38]",
            "mov [rsp + 0x38], rax",
            "mov rcx, [r10]",
            "mov rdx, [r10 + 0x8]",
            "mov r8, [r10 + 0x10]",
            "mov r9, [r10 + 0x18]",
            "movq xmm0, rcx",
            "movq xmm1, rdx",
            "movq xmm2, r8",
            "movq xmm3, r9",
            "call r11",
            "mov rsp, r12",
            in("r10") args.as_ptr(),
            in("r11") f,
            out("rax") ret,
            out("r12") _,
            clobber_abi("win64"),
        );
    }
    ret
}

pub(crate) struct Job {
    pub(crate) label: String,
    pub(crate) f: usize,
    pub(crate) args: [u64; 8],
}

static QUEUE: Mutex<VecDeque<Job>> = Mutex::new(VecDeque::new());
static SAFE_THREAD: AtomicU32 = AtomicU32::new(0);
const MOST: usize = 16;

pub fn set_safe_thread(id: u32) {
    SAFE_THREAD.store(id, Ordering::Release);
}

pub(crate) fn safe_thread() -> Option<u32> {
    match SAFE_THREAD.load(Ordering::Acquire) {
        0 => None,
        id => Some(id),
    }
}

#[cfg(test)]
pub(crate) fn alone() -> std::sync::MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn submit(job: Job) -> bool {
    if safe_thread().is_none() || job.f == 0 {
        return false;
    }
    let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if q.len() >= MOST {
        return false;
    }
    q.push_back(job);
    true
}

pub(crate) fn drain_with(thread: u32, run: &mut dyn FnMut(&Job) -> u64) -> usize {
    if safe_thread() != Some(thread) {
        return 0;
    }
    let jobs: Vec<Job> = QUEUE.lock().unwrap_or_else(|e| e.into_inner()).drain(..).collect();
    for job in &jobs {
        let ret = run(job);
        tracing::info!(label = job.label, at = format_args!("{:#x}", job.f), ret = format_args!("{ret:#x}"), "mod menu: game call ran on the game's thread");
    }
    jobs.len()
}

pub fn drain_calls(thread: u32) -> usize {
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        let jobs = drain_with(thread, &mut |job| unsafe { call_raw(job.f, &job.args) });
        jobs + super::steps::advance(thread, &mut |at, args| unsafe { call_raw(at, args) })
    }
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    {
        let _ = thread;
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    extern "win64" fn mixed(a: u64, b: f32, c: u64, d: f32, e: u64, f: f32, g: u64, h: u64) -> u64 {
        a + (b * 10.0) as u64 + c * 100 + (d * 1000.0) as u64 + e * 10_000 + (f * 100_000.0) as u64 + g * 1_000_000 + h * 10_000_000
    }

    #[test]
    fn a_raw_call_passes_ints_and_floats_where_the_callee_reads_them() {
        let args = [1u64, u64::from(2.0f32.to_bits()), 3, u64::from(4.0f32.to_bits()), 5, u64::from(6.0f32.to_bits()), 7, 8];
        let got = unsafe { call_raw(mixed as *const () as usize, &args) };
        assert_eq!(got, 87_654_321);
    }

    #[test]
    fn recipes_read_their_arguments() {
        let r = recipe(&["spawn.0", "main+0x1a2b", "v:model.spawn.0", "px+4", "py", "pz", "f:90", "i:0", "i:1"]).unwrap();
        assert_eq!(r.rva, 0x1a2b);
        assert_eq!(r.args[1], Arg::Pos(0, 4.0));
        let w = words(&r.args, Some([10.0, 20.0, 30.0]), &|n| (n == "model.spawn.0").then_some(0xB779_A091)).unwrap();
        assert_eq!(w[0], 0xB779_A091);
        assert_eq!(f32::from_bits(w[1] as u32), 14.0);
        assert_eq!(f32::from_bits(w[4] as u32), 90.0);
        assert_eq!(w[6], 1);
        assert!(words(&r.args, None, &|_| Some(1)).is_none());
        assert!(recipe(&["x", "0x10"]).is_none());
        assert!(arg("i:-1") == Some(Arg::Int(u64::MAX)));
    }

    #[test]
    fn calls_wait_for_the_games_thread_and_run_in_order() {
        let _alone = alone();
        set_safe_thread(0);
        assert!(!submit(Job { label: "a".into(), f: 1, args: [0; 8] }));
        set_safe_thread(77);
        assert!(submit(Job { label: "a".into(), f: 1, args: [1; 8] }));
        assert!(submit(Job { label: "b".into(), f: 2, args: [2; 8] }));
        let mut seen = Vec::new();
        assert_eq!(drain_with(5, &mut |j| { seen.push(j.f); 0 }), 0);
        assert!(seen.is_empty());
        assert_eq!(drain_with(77, &mut |j| { seen.push(j.f); 0 }), 2);
        assert_eq!(seen, vec![1, 2]);
        assert_eq!(drain_with(77, &mut |_| 0), 0);
        set_safe_thread(0);
    }
}
