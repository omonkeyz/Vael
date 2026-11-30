use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

#[cfg(windows)]
use super::*;

pub(crate) fn asked() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VAEL_TEXTURE_PASS_ASIDE").is_some_and(|v| v == "1"))
}

#[cfg(windows)]
pub(crate) fn on() -> bool {
    asked() && late() && relay()
}

pub(crate) fn first_bind(binds: u32) -> bool {
    binds <= 1
}

pub(crate) fn cut(has: impl Iterator<Item = bool>) -> Option<usize> {
    has.enumerate().skip(1).find(|&(_, has)| has).map(|(at, _)| at)
}

#[cfg(test)]
pub(crate) fn sent_order(has: &[bool]) -> Vec<Vec<(bool, usize)>> {
    let mut out = Vec::new();
    let mut from = 0;
    loop {
        let next = cut(has[from..].iter().copied()).map(|at| from + at);
        let to = next.unwrap_or(has.len());
        let mut one = Vec::new();
        for i in from..to {
            if has[i] {
                one.push((true, i));
            }
            one.push((false, i));
        }
        out.push(one);
        match next {
            Some(at) => from = at,
            None => return out,
        }
    }
}

pub(crate) struct Coming<T>(Mutex<Option<Option<T>>>, Condvar);

impl<T> Coming<T> {
    fn new() -> Arc<Self> {
        Arc::new(Coming(Mutex::new(None), Condvar::new()))
    }

    pub(crate) fn wait(&self) -> Option<T> {
        let mut done = self.0.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(what) = done.take() {
                *done = Some(None);
                return what;
            }
            done = self.1.wait(done).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn done(&self, what: Option<T>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(what);
        self.1.notify_all();
    }
}

type Job = Box<dyn FnOnce() + Send>;

pub(crate) fn begin<T: Send + 'static>(work: impl FnOnce() -> Option<T> + Send + 'static) -> Arc<Coming<T>> {
    static THREAD: OnceLock<Option<Mutex<std::sync::mpsc::Sender<Job>>>> = OnceLock::new();
    let coming = Coming::new();
    let told = coming.clone();
    let job: Job = Box::new(move || {
        let began = std::time::Instant::now();
        let made = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or(None);
        count(PASS_US, began.elapsed().as_micros() as u64);
        told.done(made);
    });
    let thread = THREAD.get_or_init(|| {
        let (send, jobs) = std::sync::mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("vael-texture-pass".into())
            .spawn(move || {
                #[cfg(windows)]
                crate::cores::keep_on_fast_cores("vael-texture-pass");
                jobs.into_iter().for_each(|job| job())
            })
            .ok()
            .map(|_| Mutex::new(send))
    });
    match thread {
        Some(send) => {
            if let Err(job) = send.lock().unwrap_or_else(|e| e.into_inner()).send(job) {
                (job.0)();
            }
        }
        None => job(),
    }
    coming
}

pub(crate) const ASIDE: usize = 0;
pub(crate) const INLINE: usize = 1;
pub(crate) const PASS_US: usize = 2;
pub(crate) const JOIN_US: usize = 3;
pub(crate) const SENT: usize = 4;
pub(crate) const EMPTY: usize = 5;
pub(crate) const CUTS: usize = 6;
const STATS: usize = 7;

static STAT: [AtomicU64; STATS] = [const { AtomicU64::new(0) }; STATS];

pub(crate) fn count(what: usize, n: u64) {
    if let Some(stat) = STAT.get(what) {
        stat.fetch_add(n, Ordering::Relaxed);
    }
}

pub(crate) fn format(s: [u64; STATS], frames: f64) -> Option<String> {
    if s[ASIDE] + s[INLINE] == 0 {
        return None;
    }
    let frames = frames.max(1.0);
    Some(format!(
        "the pass over textures picked by index beside the lists (VAEL_TEXTURE_PASS_ASIDE=1): {:.2} passes a frame on their own thread ({:.2} ms a frame there), {:.2} a frame kept in their list (it had drawn or dispatched before), {:.2} lists of uploads a frame sent ahead of their list, {} passes with nothing to upload, {:.2} ms a frame the submitting thread waited for a pass, {} submissions cut in front of such a list",
        s[ASIDE] as f64 / frames,
        s[PASS_US] as f64 / 1e3 / frames,
        s[INLINE] as f64 / frames,
        s[SENT] as f64 / frames,
        s[EMPTY],
        s[JOIN_US] as f64 / 1e3 / frames,
        s[CUTS],
    ))
}

pub(crate) fn stats_line(frames: f64) {
    if !asked() {
        return;
    }
    let taken: [u64; STATS] = std::array::from_fn(|i| STAT[i].swap(0, Ordering::Relaxed));
    if let Some(line) = format(taken, frames) {
        tracing::info!("{line}");
    }
}

static EVER: AtomicBool = AtomicBool::new(false);

#[cfg(windows)]
pub(crate) struct Uploads(pub(crate) HostList);
#[cfg(windows)]
unsafe impl Send for Uploads {}

#[cfg(windows)]
pub(crate) type Pass = Arc<Coming<Uploads>>;

#[cfg(windows)]
static LISTS: Mutex<Vec<(Uploads, u64)>> = Mutex::new(Vec::new());

#[cfg(windows)]
pub(crate) fn list() -> Option<HostList> {
    let finished = submissions().1;
    let free = {
        let mut lists = LISTS.lock().unwrap_or_else(|e| e.into_inner());
        lists.iter().position(|(_, sent)| *sent <= finished).map(|at| lists.swap_remove(at))
    };
    match free {
        Some((Uploads(list), sent)) => {
            if sent != 0 {
                list.reset();
            }
            Some(list)
        }
        None => host()?.new_list().ok(),
    }
}

#[cfg(windows)]
pub(crate) fn give(list: HostList, sent: u64) {
    LISTS.lock().unwrap_or_else(|e| e.into_inner()).push((Uploads(list), sent));
}

#[cfg(windows)]
impl HostList {
    pub(crate) fn bound_again(&self) -> u32 {
        let mut deferred = self.deferred();
        deferred.binds = deferred.binds.saturating_add(1);
        deferred.binds
    }

    pub(crate) fn pass_coming(&self, pass: Pass) {
        self.deferred().passes.push(pass);
        EVER.store(true, Ordering::Release);
    }

    fn has_passes(&self) -> bool {
        EVER.load(Ordering::Acquire) && !self.deferred().passes.is_empty()
    }

    fn take_passes(&self) -> Vec<Pass> {
        if !EVER.load(Ordering::Acquire) {
            return Vec::new();
        }
        std::mem::take(&mut self.deferred().passes)
    }
}

#[cfg(windows)]
pub(super) fn cut_for(runs: &[&HostList]) -> Option<usize> {
    if !EVER.load(Ordering::Acquire) {
        return None;
    }
    let at = cut(runs.iter().map(|l| l.has_passes()));
    if at.is_some() {
        count(CUTS, 1);
    }
    at
}

#[cfg(windows)]
pub(super) fn join(host: &Host, runs: &[&HostList]) {
    if !EVER.load(Ordering::Acquire) {
        return;
    }
    for run in runs {
        let passes = run.take_passes();
        if passes.is_empty() {
            continue;
        }
        for pass in passes {
            let waiting = std::time::Instant::now();
            let made = {
                let _waiting = crate::timeline::span("waiting for the pass over textures picked by index, beside its list");
                pass.wait()
            };
            count(JOIN_US, waiting.elapsed().as_micros() as u64);
            match made {
                Some(Uploads(list)) => {
                    let (number, _) = host.execute_ordered(&list);
                    give(list, number.max(1));
                    count(SENT, 1);
                }
                None => count(EMPTY, 1),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_submission_is_cut_in_front_of_every_list_with_a_pass_but_its_first() {
        assert_eq!(cut([false, false].into_iter()), None);
        assert_eq!(cut([true, false].into_iter()), None);
        assert_eq!(cut([false, true, true].into_iter()), Some(1));
        assert_eq!(cut([true, false, true].into_iter()), Some(2));
        assert_eq!(cut(std::iter::empty()), None);
    }

    #[test]
    fn a_pass_beside_its_list_runs_where_the_pass_in_the_list_ran() {
        let mut rng = 0x2545_F491_4F6C_DD1Du64;
        for _ in 0..5000 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let n = 1 + (rng % 9) as usize;
            let has: Vec<bool> = (0..n).map(|i| rng >> (8 + i) & 3 == 0).collect();
            let sent = sent_order(&has);
            let flat: Vec<(bool, usize)> = sent.iter().flatten().copied().collect();
            let inline: Vec<(bool, usize)> = (0..n).flat_map(|i| has[i].then_some((true, i)).into_iter().chain([(false, i)])).collect();
            assert_eq!(flat, inline, "{has:?}");
            for one in &sent {
                for (at, &(pass, list)) in one.iter().enumerate() {
                    if pass {
                        assert_eq!(at, 0, "{has:?}");
                        assert_eq!(one[1], (false, list), "{has:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn what_a_pass_made_is_waited_for_and_given_once() {
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let coming = begin(move || {
            let _ = wait.recv();
            Some(7u32)
        });
        assert!(coming.0.lock().unwrap().is_none());
        go.send(()).unwrap();
        assert_eq!(coming.wait(), Some(7));
        assert_eq!(coming.wait(), None);
        assert_eq!(begin(|| -> Option<u32> { panic!("a panic of the pass") }).wait(), None);
        assert_eq!(begin(|| None::<u32>).wait(), None);
    }

    #[test]
    fn passes_run_one_after_the_other_in_the_order_they_were_begun() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let comings: Vec<_> = (0..16u32)
            .map(|i| {
                let seen = seen.clone();
                begin(move || {
                    seen.lock().unwrap().push(i);
                    Some(i)
                })
            })
            .collect();
        for (i, coming) in comings.iter().enumerate() {
            assert_eq!(coming.wait(), Some(i as u32));
        }
        let seen = seen.lock().unwrap();
        let mine: Vec<u32> = seen.iter().copied().collect();
        assert!(mine.windows(2).all(|w| w[0] < w[1]), "{mine:?}");
    }

    #[test]
    fn only_a_list_that_has_not_drawn_or_dispatched_gets_its_pass_beside_it() {
        assert!(first_bind(0));
        assert!(first_bind(1));
        assert!(!first_bind(2));
    }

    #[test]
    fn the_line_says_where_the_passes_ran() {
        let mut s = [0u64; STATS];
        assert_eq!(format(s, 10.0), None);
        s[ASIDE] = 20;
        s[INLINE] = 5;
        s[PASS_US] = 130_000;
        s[JOIN_US] = 10_000;
        s[SENT] = 18;
        let line = format(s, 10.0).unwrap();
        assert!(line.contains("2.00 passes a frame on their own thread (13.00 ms a frame there)"), "{line}");
        assert!(line.contains("0.50 a frame kept in their list"), "{line}");
        assert!(line.contains("1.00 ms a frame the submitting thread waited"), "{line}");
    }
}
