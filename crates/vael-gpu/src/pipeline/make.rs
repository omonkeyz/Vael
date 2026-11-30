//! Host pipelines are made by workers, not by the title thread that first
//! records a draw with them. Translating a shader and the host driver's
//! compile take from milliseconds to seconds each (structurisation of the
//! biggest compute programs ~0.4 s, some driver compiles 3.4 s), and
//! the title's first world frame wants over 1,200 new pipelines: made
//! on its recording threads, that frame took more than 30 s and the
//! title's GPU watchdog ended the run (decision 0007, "Pipelines made off
//! the title's threads").
//!
//! A first use queues the pipeline and waits for it within a budget per
//! frame, so the cheap ones (menus, one-off passes such as a colour-grading
//! bake) are there at once as before; past the budget a draw or dispatch
//! whose pipeline is not ready is dropped, as an untranslated one is.
//!
//! The default budget is half a second per title frame. A pass the title
//! runs only once and whose pipeline takes longer is lost. Passes over the
//! screen (no vertex input, no depth) have workers and a longer budget of
//! their own ([`wait_budget`]): the title fills its lighting tables with
//! such draws once, at the world's first frame, and behind a world's worth of
//! pipelines they were dropped; that run had no lamps and no diffuse light to
//! its end (run textures-d2, the first after a new translation).

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::Shader;
use super::host::{GraphicsState, HostPipeline};

/// What a host pipeline is made from, and the host pipeline once made.
pub(crate) struct Pending {
    shaders: Vec<Arc<Shader>>,
    pub(crate) graphics: Option<Box<GraphicsState>>,
    queue_state: AtomicU8,
    /// Taken by a worker from [`Queue::slow`].
    was_slow: AtomicBool,
    as_resolve: AtomicBool,
    as_idle: AtomicBool,
    made: OnceLock<Option<HostPipeline>>,
    /// What identifies it across runs (shader containers and state), and
    /// whether a draw or dispatch has requested it yet.
    key: String,
    used: AtomicBool,
    /// A pass over the screen ([`GraphicsState::screen_pass`]) or a confirmed
    /// opening-scene / bake producer that must never sit behind cold RT shaders.
    screen: bool,
    /// Confirmed first-scene / bake producer prepared early even on a cold cache.
    scene_input: bool,
    /// Why this pipeline is intentionally skipped (e.g. RT resolve without BVH).
    left_out: Option<&'static str>,
    no_wait: bool,
    resolve: bool,
    retry: Mutex<(u8, Option<Instant>)>,
    making: Mutex<()>,
    asked: AtomicBool,
    asked_us: AtomicU64,
    created_us: AtomicU64,
    worker: AtomicU32,
    rank: u32,
}

static NOT_WAITED: AtomicU64 = AtomicU64::new(0);

const REFUSED_PATH: u8 = 4;
const PATHS: [&str; 5] = ["made, not kept", "loaded", "made and stored", "made, store refused", "refused"];
static BY_PATH: [[AtomicU64; 3]; 5] = [const { [const { AtomicU64::new(0) }; 3] }; 5];

fn thread_cpu_us() -> u64 {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};
    let (mut a, mut b, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    match unsafe { GetThreadTimes(GetCurrentThread(), &mut a, &mut b, &mut kernel, &mut user) } {
        Ok(()) => (ticks(kernel) + ticks(user)) / 10,
        Err(_) => 0,
    }
}

fn compiled(path: u8) -> bool {
    matches!(path, super::library::NOT_KEPT | super::library::STORED | super::library::STORE_REFUSED)
}

fn note_path(path: u8, wall_us: u64, cpu_us: u64) {
    let at = &BY_PATH[usize::from(path).min(PATHS.len() - 1)];
    at[0].fetch_add(1, Ordering::Relaxed);
    at[1].fetch_add(wall_us, Ordering::Relaxed);
    at[2].fetch_add(cpu_us, Ordering::Relaxed);
}

fn path_line(counts: &[[u64; 3]; 5]) -> String {
    counts
        .iter()
        .zip(PATHS)
        .filter(|(c, _)| c[0] > 0)
        .map(|(c, name)| format!("{name}: {} in {} ms, {} ms of CPU, {:.1} ms each", c[0], c[1] / 1000, c[2] / 1000, c[1] as f64 / 1000.0 / c[0] as f64))
        .collect::<Vec<_>>()
        .join("; ")
}

pub(crate) fn make_times() -> String {
    let counts: [[u64; 3]; 5] = std::array::from_fn(|i| std::array::from_fn(|j| BY_PATH[i][j].load(Ordering::Relaxed)));
    path_line(&counts)
}

fn resolve_line() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VAEL_RESOLVE_LINE").is_none_or(|v| v != "0"))
}

fn resolve_no_wait() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VAEL_RESOLVE_NO_WAIT").is_some_and(|v| v == "1"))
}

fn named(shaders: &[Arc<Shader>], name: &[u8]) -> bool {
    shaders
        .iter()
        .any(|s| s.stage == "compute" && s.container.windows(name.len()).any(|w| w == name))
}

/// Shader hashes whose pipelines are left out in every build
/// (`VAEL_LEAVE_OUT=<16 hex digits>[,..]`; `VAEL_SKIP_PIPELINES` does
/// the same in diagnostics builds only). The decal heap's
/// `CS_DefragHeap_ComputeRelocations` (02384a60fda6f2d0), translatable for
/// 32-lane hosts through host waves that meet by spinning, took 11.85 ms of
/// the card a frame in the first gameplay area (timing run, 2026-11-26).
fn leave_out() -> &'static [String] {
    static HASHES: OnceLock<Vec<String>> = OnceLock::new();
    HASHES.get_or_init(|| {
        std::env::var("VAEL_LEAVE_OUT")
            .unwrap_or_default()
            .split(',')
            .map(|h| h.trim().to_ascii_lowercase())
            .filter(|h| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit()))
            .collect()
    })
}

/// The light in the water's volume, in tiles (`water_shading:CS_TransmissionVolumetrics_Tiled`
/// host of 32-lane waves gets in the wave-wide form only (`vael_shader::emit`, 4 and 7
/// branches taken wave-wide). In that form they leave whole tiles of open water dark, around
/// boats, along shores and under bridges, and take about 15 ms of the card a frame (RTX 5070,
/// runs r_water1 and r_water3 of 2026-11-26: 25 fps with them, 30 without, the blocks gone). Left
/// out there, the water has no light of its own depth (darker, bluer) and no blocks;
/// `VAEL_WATER_LIGHT=1` runs them as before.
const WATER_LIGHT: [&str; 2] = ["5dc3b25986622949", "6f225b641c5b0708"];

fn water_light_left_out(shaders: &[Arc<Shader>]) -> bool {
    static ASKED: OnceLock<bool> = OnceLock::new();
    !*ASKED.get_or_init(|| std::env::var_os("VAEL_WATER_LIGHT").is_none_or(|v| v != "0"))
        && vael_shader::emit::host_settings()[0] == 32
        && shaders.iter().any(|s| WATER_LIGHT.contains(&s.hash.as_str()))
}

fn left_out(shaders: &[Arc<Shader>]) -> Option<&'static str> {
    if !leave_out().is_empty() && shaders.iter().any(|s| leave_out().contains(&s.hash)) {
        return Some("named in VAEL_LEAVE_OUT, left out");
    }
    if water_light_left_out(shaders) {
        return Some("the water's tiled light on a host of 32-lane waves (VAEL_WATER_LIGHT=0), left out");
    }
    static SKIP_RT_RESOLVE: OnceLock<bool> = OnceLock::new();
    let skip_rt = *SKIP_RT_RESOLVE.get_or_init(|| {
        let builder = std::env::var_os("VAEL_BVH_BUILDER").is_some_and(|v| v == "1");
        if builder {
            return false;
        }
        // Without BVH, ~1,000 CS_RaytracingResolve shaders shade no hits while
        // clogging the cold compiler queue; skip unless VAEL_RT_RESOLVE=1.
        std::env::var_os("VAEL_RT_RESOLVE").is_none_or(|v| v == "0")
    });
    if skip_rt && named(shaders, b"CS_RaytracingResolve") {
        return Some("shades ray-tracing hits without BVH, left out");
    }
    static SKIP_ACTIVATE_RAYS: OnceLock<bool> = OnceLock::new();
    let skip_activate = *SKIP_ACTIVATE_RAYS.get_or_init(|| {
        let builder = std::env::var_os("VAEL_BVH_BUILDER").is_some_and(|v| v == "1");
        if builder {
            return std::env::var_os("VAEL_ACTIVATE_RAYS").is_some_and(|v| v == "0");
        }
        std::env::var_os("VAEL_ACTIVATE_RAYS").is_none_or(|v| v == "0")
    });
    if skip_activate && named(shaders, b"CS_ScreenProbes_ActivateRays") {
        return Some("ray activation shader without BVH, left out");
    }
    None
}

/// Confirmed first-scene producers. Prepare these at creation even on a cold
/// launch so cutscene lighting, tiling, and bakes never miss their first frame.
fn scene_input(shaders: &[Arc<Shader>]) -> bool {
    shaders.iter().any(|s| {
        matches!(
            s.hash.as_str(),
            "970c4fbb3b017c0e"
                | "068c90badc86f1fd"
                | "e4a7e088c7780ce8"
                | "ebe4e53f031f5249"
                | "2cc4c197ee29e291"
                | "369cbe906ea72764"
        ) || crate::draw::BAKE_PIXEL_SHADERS.contains(&s.hash.as_str())
    })
}

// SAFETY: D3D12 objects are free-threaded; the graphics state (whose input
// elements point into its own names) is only read after creation.
unsafe impl Send for Pending {}
// SAFETY: as above.
unsafe impl Sync for Pending {}

impl Pending {
    pub(crate) fn new(shaders: Vec<Arc<Shader>>, graphics: Option<Box<GraphicsState>>) -> Pending {
        let mut key = blake3::Hasher::new();
        for s in &shaders {
            key.update(s.stage.as_bytes());
            key.update(s.hash.as_bytes());
        }
        key.update(graphics.as_ref().map(|g| g.describe()).unwrap_or_default().as_bytes());
        let scene_input = scene_input(&shaders);
        let screen = (graphics.as_ref().is_some_and(|g| g.screen_pass())
            && shaders.iter().all(|s| s.stage != "mesh"))
            || scene_input;
        let left_out = left_out(&shaders);
        let resolve = named(&shaders, b"CS_RaytracingResolve");
        let no_wait = resolve && resolve_no_wait();
        let key = key.finalize().to_hex()[..32].to_owned();
        Pending {
            rank: super::library::rank(&key),
            screen,
            scene_input,
            left_out,
            no_wait,
            resolve,
            shaders,
            graphics,
            queue_state: AtomicU8::new(NOT_QUEUED),
            was_slow: AtomicBool::new(false),
            as_resolve: AtomicBool::new(false),
            as_idle: AtomicBool::new(false),
            made: OnceLock::new(),
            key,
            used: AtomicBool::new(false),
            retry: Mutex::new((0, None)),
            making: Mutex::new(()),
            asked: AtomicBool::new(false),
            asked_us: AtomicU64::new(0),
            created_us: AtomicU64::new(crate::host::now_us()),
            worker: AtomicU32::new(0),
        }
    }

    pub(super) fn key(&self) -> &str {
        &self.key
    }

    fn make(&self) {
        if self.made.get().is_none() {
            let _making = self.making.lock().unwrap_or_else(|e| e.into_inner());
            if self.made.get().is_none() {
                let _ = super::host::took_out_of_memory();
                let _ = super::library::take_path();
                let began = Instant::now();
                let cpu = thread_cpu_us();
                let made = HostPipeline::new(&self.shaders, self.graphics.as_deref());
                let wall_us = began.elapsed().as_micros() as u64;
                let path = if made.is_some() { super::library::take_path() } else { REFUSED_PATH };
                note_path(path, wall_us, thread_cpu_us().saturating_sub(cpu));
                if compiled(path) {
                    super::library::note_time(&self.key, wall_us / 1000);
                }
                let oom = made.is_none() && super::host::took_out_of_memory();
                let translated = self.shaders.iter().all(|s| !matches!(s.translated.get(), Some(None)));
                let mut retry = self.retry.lock().unwrap_or_else(|e| e.into_inner());
                if again(made.is_none() && translated, retry_on()) {
                    retry.0 = retry.0.saturating_add(1);
                    let after = retry_after(retry.0);
                    retry.1 = Some(Instant::now() + after);
                    self.queue_state.store(NOT_QUEUED, Ordering::Relaxed);
                    RETRIED.fetch_add(1, Ordering::Relaxed);
                    if retry.0.is_power_of_two() {
                        tracing::warn!(
                            shaders = ?self.shaders,
                            tries = retry.0,
                            out_of_memory = oom,
                            after_s = after.as_secs(),
                            "host pipeline refused: made again in a while, for as long as it is refused (VAEL_PIPELINE_RETRY=0: never)"
                        );
                    }
                } else {
                    retry.1 = None;
                    let _ = self.made.set(made);
                }
            }
        }
        let (lock, done) = &DONE;
        let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
        done.notify_all();
    }
}

/// Why a pipeline has no host pipeline (diagnostics): left out on purpose
/// ([`left_out`]), its shaders that do not translate, else "refused" or
/// "being made"; `None` if it has one. (A pipeline left out is never made:
/// it was counted as "being made" in every frame, some 630 indirect
/// ray-tracing resolves a frame in gameplay, while no pipeline was queued.)
#[cfg(feature = "diagnostics")]
pub(crate) fn missing(p: &Pending) -> Option<String> {
    if let Some(why) = p.left_out {
        return Some(format!("left out on purpose: {why}"));
    }
    match p.made.get() {
        Some(Some(_)) => None,
        None => Some("being made".into()),
        Some(None) => {
            let failed: Vec<String> = p
                .shaders
                .iter()
                .filter(|s| matches!(s.translated.get(), Some(None)))
                .map(|s| format!("{} {}", s.stage, s.hash))
                .collect();
            Some(if failed.is_empty() {
                format!("refused {:?}", p.shaders)
            } else {
                failed.join(" + ")
            })
        }
    }
}

pub(crate) fn cause(p: &Pending) -> (u8, Option<String>) {
    use crate::dropwhy::{BEING_MADE, LEFT_OUT, NOT_PREPARED, NOT_TRANSLATED, REFUSED};
    if let Some(why) = p.left_out {
        return (LEFT_OUT, Some(format!("{why}: {}", hashes(p))));
    }
    match p.made.get() {
        Some(Some(_)) => (NOT_PREPARED, Some(hashes(p))),
        None => (BEING_MADE, Some(hashes(p))),
        Some(None) => {
            let failed: Vec<String> = p
                .shaders
                .iter()
                .filter(|s| matches!(s.translated.get(), Some(None)))
                .map(|s| format!("{} {}", s.stage, s.hash))
                .collect();
            if failed.is_empty() {
                (REFUSED, Some(hashes(p)))
            } else {
                (NOT_TRANSLATED, Some(failed.join(" + ")))
            }
        }
    }
}

const RETRY_AFTER: Duration = Duration::from_secs(2);
const RETRY_LONGEST: Duration = Duration::from_secs(64);
static RETRIED: AtomicU64 = AtomicU64::new(0);

fn retry_on() -> bool {
    crate::toggled!("VAEL_PIPELINE_RETRY")
}

fn again(refused: bool, on: bool) -> bool {
    on && refused
}

fn retry_after(tries: u8) -> Duration {
    RETRY_AFTER.saturating_mul(1 << u32::from(tries.saturating_sub(1)).min(5)).min(RETRY_LONGEST)
}

fn retry_due(at: Option<Instant>, now: Instant) -> Option<bool> {
    at.map(|at| now >= at)
}

impl Pending {
    fn retrying(&self) -> bool {
        self.retry.lock().unwrap_or_else(|e| e.into_inner()).1.is_some()
    }
}

/// The hashes of the shaders `p` is made of.
pub(crate) fn hashes(p: &Pending) -> String {
    let hashes: Vec<&str> = p.shaders.iter().map(|s| s.hash.as_str()).collect();
    hashes.join("+")
}

/// Signalled whenever a worker has made a pipeline.
static DONE: (Mutex<()>, Condvar) = (Mutex::new(()), Condvar::new());

fn wait_budget() -> Duration {
    static BUDGET: OnceLock<Duration> = OnceLock::new();
    *BUDGET.get_or_init(|| {
        let millis = std::env::var("VAEL_SCREEN_WAIT_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(10_000);
        tracing::info!(millis, "host pipeline wait deadline per frame (VAEL_SCREEN_WAIT_MS)");
        Duration::from_millis(millis)
    })
}

fn screens_first() -> bool {
    !wait_budget().is_zero()
}

/// Pipelines queued and not made yet.
static WAITING: AtomicU64 = AtomicU64::new(0);

/// Draws and dispatches (direct and indirect) asked of a pipeline left out on
/// purpose ([`left_out`]), since the last [`take_left_out`].
static LEFT_OUT: AtomicU64 = AtomicU64::new(0);

/// See [`LEFT_OUT`] (for the frame line).
pub(crate) fn take_left_out() -> u64 {
    LEFT_OUT.swap(0, Ordering::Relaxed)
}

/// Pipelines queued and not made yet (for the frame line).
pub(crate) fn waiting() -> u64 {
    WAITING.load(Ordering::Relaxed)
}

pub(crate) fn waiting_asked() -> [u64; 5] {
    let queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    let [asked, early, slow] = queue.unclaimed();
    [asked as u64, early as u64, slow as u64, queue.slow_now as u64, slow_limit() as u64]
}

fn held_priority() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VAEL_PIPELINE_HOLD_NORMAL").is_none_or(|v| v != "0"))
}

fn priority_for(lowest: bool, holding: bool, raise: bool) -> i32 {
    use windows::Win32::System::Threading::*;
    if holding && raise {
        THREAD_PRIORITY_NORMAL.0
    } else if lowest {
        THREAD_PRIORITY_LOWEST.0
    } else {
        THREAD_PRIORITY_BELOW_NORMAL.0
    }
}

/// The host pipeline if it is made (or is made within the frame's budget);
/// queues it on first use.
pub(crate) fn ready(p: &Arc<Pending>) -> Option<&HostPipeline> {
    if p.left_out.is_some() {
        LEFT_OUT.fetch_add(1, Ordering::Relaxed);
        return None;
    }
    // A still-pending pipeline was requested by the title too. Prewarm it
    // on the next launch, even if this run never got to use it.
    if !p.used.load(Ordering::Relaxed) && !p.used.swap(true, Ordering::Relaxed) {
        super::library::note_used(&p.key);
        first_bound(p);
    }
    if p.made.get().is_none() {
        let due = retry_due(p.retry.lock().unwrap_or_else(|e| e.into_inner()).1, Instant::now());
        if due == Some(false) {
            return None;
        }
        start(p, REQUESTED);
        if p.no_wait {
            let n = NOT_WAITED.fetch_add(1, Ordering::Relaxed) + 1;
            if n.is_power_of_two() {
                tracing::info!(
                    n,
                    being_made = WAITING.load(Ordering::Relaxed),
                    "ray-tracing resolves dropped while their pipeline is being made, not waited for"
                );
            }
        } else {
            if !p.asked.swap(true, Ordering::SeqCst) {
                p.asked_us.store(crate::host::now_us(), Ordering::Relaxed);
                raise(p.worker.load(Ordering::SeqCst));
            }
            wait(p, crate::frame::current());
        }
    }
    p.made.get()?.as_ref()
}

/// Makes `p` on this thread if it is not made yet (waiting for a worker
/// that is making it); whether it has a host pipeline.
pub(crate) fn now(p: &Arc<Pending>) -> bool {
    if p.left_out.is_some() {
        return false;
    }
    p.make();
    p.made.get().is_some_and(|made| made.is_some())
}

/// At the title's creation of a pipeline: starts it at once if an earlier
/// run drew with it (during loading, so the world's first frames find it),
/// or if it is a confirmed opening-scene / bake producer.
pub(crate) fn early(p: &Arc<Pending>) {
    if p.left_out.is_some() {
        return;
    }
    if !p.shaders.is_empty() && (p.scene_input || super::library::wanted_early(&p.key)) {
        super::library::EARLY.fetch_add(1, Ordering::Relaxed);
        start(p, if p.scene_input { REQUESTED } else { EARLY });
    } else if !p.shaders.is_empty() && !p.no_wait && early_make() && workers() {
        let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        if queue.push_idle(p) {
            PEAK.fetch_max(WAITING.fetch_add(1, Ordering::Relaxed) + 1, Ordering::Relaxed);
            AVAILABLE.notify_one();
        }
    }
}

fn idle_limit() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| std::env::var("VAEL_PIPE_EARLY_MOST").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(1usize))
}

pub(crate) fn early_make() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VAEL_PIPE_EARLY_MAKE").is_some_and(|v| v == "1");
        if on {
            tracing::info!("every host pipeline is begun when the title creates the pipeline, behind those asked for (VAEL_PIPE_EARLY_MAKE=1)");
        }
        on
    })
}

static GAPS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
const GAP_BOUNDS_US: [u64; 4] = [1_000, 100_000, 1_000_000, u64::MAX];

fn gap_bucket(gap_us: u64) -> usize {
    GAP_BOUNDS_US.iter().position(|&b| gap_us < b).unwrap_or(GAP_BOUNDS_US.len() - 1)
}

fn first_bound(p: &Pending) {
    let gap = crate::host::now_us().saturating_sub(p.created_us.load(Ordering::Relaxed));
    GAPS[gap_bucket(gap)].fetch_add(1, Ordering::Relaxed);
    GAPS[4].fetch_add(gap, Ordering::Relaxed);
    GAPS[5].fetch_add(u64::from(p.made.get().is_none()), Ordering::Relaxed);
}

pub(crate) fn gap_line(frames: f64) {
    let g: Vec<u64> = GAPS.iter().map(|n| n.swap(0, Ordering::Relaxed)).collect();
    let n = g[..4].iter().sum::<u64>();
    if n == 0 {
        return;
    }
    tracing::info!(
        "pipelines bound for the first time, per frame: {:.2}; from the title's creation to that bind {:.1} ms on average ({} under 1 ms, {} under 100 ms, {} under 1 s, {} later); {:.2} per frame not made yet at that bind (VAEL_PIPE_EARLY_MAKE is {})",
        n as f64 / frames,
        g[4] as f64 / n as f64 / 1000.0,
        g[0],
        g[1],
        g[2],
        g[3],
        g[5] as f64 / frames,
        if early_make() { "on" } else { "off" }
    );
}

fn wait(p: &Pending, frame: u64) {
    let budget = wait_budget();
    if budget.is_zero() {
        return;
    }
    static DEADLINE: Mutex<Option<(u64, Instant)>> = Mutex::new(None);
    let started = Instant::now();
    let deadline = {
        let mut deadline = DEADLINE.lock().unwrap_or_else(|e| e.into_inner());
        match *deadline {
            Some((of, at)) if of == frame => at,
            _ => {
                let at = started + budget;
                *deadline = Some((frame, at));
                at
            }
        }
    };
    if deadline <= started {
        PAST_DEADLINE.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let (lock, done) = &DONE;
    let mut held = lock.lock().unwrap_or_else(|e| e.into_inner());
    while p.made.get().is_none() && !p.retrying() {
        let rest = deadline.saturating_duration_since(Instant::now());
        if rest.is_zero() {
            break;
        }
        held = done.wait_timeout(held, rest).unwrap_or_else(|e| e.into_inner()).0;
    }
    drop(held);
    let waited = started.elapsed();
    crate::list::slowest::add(crate::list::slowest::PIPELINE, waited.as_micros() as u64);
    if p.made.get().is_none() {
        PAST_DEADLINE.fetch_add(1, Ordering::Relaxed);
    }
    if waited >= Duration::from_millis(50) {
        static LONG: AtomicU64 = AtomicU64::new(0);
        static LONG_MS: AtomicU64 = AtomicU64::new(0);
        let ms = waited.as_millis() as u64;
        let all_ms = LONG_MS.fetch_add(ms, Ordering::Relaxed) + ms;
        let n = LONG.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 256 || n.is_power_of_two() {
            tracing::info!(
                n,
                all_ms,
                ms,
                made = p.made.get().is_some(),
                being_made = WAITING.load(Ordering::Relaxed),
                past_the_frame_deadline_so_far = PAST_DEADLINE.load(Ordering::Relaxed),
                screen = p.screen,
                shaders = ?p.shaders,
                "a host pipeline was waited for 50 ms or more (a draw waits for its pipeline until it is made, up to a deadline 10 s after the frame's first wait, below the title's 30 s watchdog)"
            );
        }
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(
        crate::copystat::C::PipelineWaitUs,
        started.elapsed().as_micros() as u64,
    );
}

static PAST_DEADLINE: AtomicU64 = AtomicU64::new(0);

const NOT_QUEUED: u8 = 0;
const EARLY: u8 = 1;
const REQUESTED: u8 = 2;
const MAKING: u8 = 3;

/// How many workers may make pipelines at once that are known to take long
/// and that no draw has asked for: a quarter of them. On a fresh cache (a
/// change of the translator or the driver) the early list begins with
/// programs that take tens of seconds each: all 16 workers were in them
/// through the whole of the title's loading, 97 pipelines made in 20 s, and
/// the first minute and a half of the world ran at 0.5 to 1.6 s a frame,
/// dropping up to 2,900 draws a frame (run shaders-1).
/// `VAEL_PIPELINE_SLOW=0`: in the order the title creates them, as before.
fn slow_limit() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        if std::env::var_os("VAEL_PIPELINE_SLOW").is_some_and(|v| v == "0") {
            usize::MAX
        } else {
            (worker_total() / 4).max(1)
        }
    })
}

fn resolve_limit() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        let workers = worker_total();
        (workers - workers / 4).max(1)
    })
}

type Ranked = BTreeMap<(u32, u64), Arc<Pending>>;

struct Queue {
    /// Requested passes over the screen: before all others, and the only ones
    /// [`SCREEN_WORKERS`] take.
    screen: VecDeque<Arc<Pending>>,
    early: Ranked,
    /// Those of the early ones known to take long, and how many of them are
    /// being made ([`slow_limit`]).
    slow: Ranked,
    seq: u64,
    slow_now: usize,
    requested: VecDeque<Arc<Pending>>,
    resolves: VecDeque<Arc<Pending>>,
    resolves_now: usize,
    idle: VecDeque<Arc<Pending>>,
    idle_now: usize,
}

impl Queue {
    const fn new() -> Self {
        Self {
            screen: VecDeque::new(),
            early: BTreeMap::new(),
            slow: BTreeMap::new(),
            seq: 0,
            slow_now: 0,
            requested: VecDeque::new(),
            resolves: VecDeque::new(),
            resolves_now: 0,
            idle: VecDeque::new(),
            idle_now: 0,
        }
    }

    fn push_idle(&mut self, p: &Arc<Pending>) -> bool {
        if p.queue_state.load(Ordering::Relaxed) != NOT_QUEUED {
            return false;
        }
        p.queue_state.store(EARLY, Ordering::Relaxed);
        self.idle.push_back(p.clone());
        true
    }

    /// Queues an unrequested pipeline or promotes one queued at creation.
    /// Returns whether it is new to the queue, or `None` if nothing changed.
    fn push(&mut self, p: &Arc<Pending>, priority: u8) -> Option<bool> {
        self.push_as(p, priority, slow_limit() != usize::MAX && super::library::slow(&p.key))
    }

    fn push_as(&mut self, p: &Arc<Pending>, priority: u8, slow: bool) -> Option<bool> {
        let prev = p.queue_state.load(Ordering::Relaxed);
        if prev >= priority {
            return None;
        }
        p.queue_state.store(priority, Ordering::Relaxed);
        if priority == REQUESTED && p.screen && screens_first() {
            self.screen.push_back(p.clone());
        } else if priority == REQUESTED && p.resolve && resolve_line() {
            self.resolves.push_back(p.clone());
        } else if priority == REQUESTED {
            self.requested.push_back(p.clone());
        } else {
            self.seq += 1;
            let list = if slow { &mut self.slow } else { &mut self.early };
            list.insert((p.rank, self.seq), p.clone());
        }
        Some(prev == NOT_QUEUED)
    }

    fn finished(&mut self, slow: bool, resolve: bool) {
        self.finished_idle(false);
        if slow {
            self.slow_now = self.slow_now.saturating_sub(1);
        }
        if resolve {
            self.resolves_now = self.resolves_now.saturating_sub(1);
        }
    }

    fn finished_idle(&mut self, idle: bool) {
        if idle {
            self.idle_now = self.idle_now.saturating_sub(1);
        }
    }

    fn unclaimed(&self) -> [usize; 3] {
        let early = |list: &Ranked| list.values().filter(|p| p.queue_state.load(Ordering::Relaxed) == EARLY).count();
        [self.screen.len() + self.requested.len() + self.resolves.len(), early(&self.early), early(&self.slow)]
    }

    fn pop(&mut self, screens_only: bool, slow_limit: usize) -> Option<Arc<Pending>> {
        // An early entry can have been promoted and claimed already.
        let unclaimed = |list: &mut Ranked| {
            std::iter::from_fn(|| list.pop_first().map(|(_, p)| p)).find(|p| p.queue_state.load(Ordering::Relaxed) == EARLY)
        };
        let mut p = self.screen.pop_front();
        if p.is_none() && !screens_only {
            p = self.requested.pop_front();
            if p.is_none() && self.resolves_now < resolve_limit() {
                p = self.resolves.pop_front();
                if let Some(p) = &p {
                    p.as_resolve.store(true, Ordering::Relaxed);
                    self.resolves_now += 1;
                }
            }
            if p.is_none() {
                p = unclaimed(&mut self.early);
            }
            if p.is_none() && self.slow_now < slow_limit {
                p = unclaimed(&mut self.slow);
                if let Some(p) = &p {
                    p.was_slow.store(true, Ordering::Relaxed);
                    self.slow_now += 1;
                }
            }
            if p.is_none() && self.idle_now < idle_limit() {
                p = std::iter::from_fn(|| self.idle.pop_front()).find(|p| p.queue_state.load(Ordering::Relaxed) == EARLY);
                if let Some(p) = &p {
                    p.as_idle.store(true, Ordering::Relaxed);
                    self.idle_now += 1;
                }
            }
        }
        let p = p?;
        p.queue_state.store(MAKING, Ordering::Relaxed);
        Some(p)
    }
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue::new());

fn finished(p: &Pending) {
    let slow = p.was_slow.swap(false, Ordering::Relaxed);
    let resolve = p.as_resolve.swap(false, Ordering::Relaxed);
    let idle = p.as_idle.swap(false, Ordering::Relaxed);
    if idle {
        let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        queue.finished_idle(true);
        AVAILABLE.notify_all();
    }
    if slow || resolve {
        let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        queue.finished(slow, resolve);
        AVAILABLE.notify_all();
    }
}
static AVAILABLE: Condvar = Condvar::new();

/// Start or promote work for a draw without waiting behind the entire early
/// list. Queue changes and worker claims happen under the same lock.
fn start(p: &Arc<Pending>, priority: u8) {
    if p.queue_state.load(Ordering::Relaxed) >= priority {
        return;
    }
    if !workers() {
        if p.queue_state.swap(MAKING, Ordering::Relaxed) == NOT_QUEUED {
            p.make();
        }
        return;
    }
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(new) = queue.push(p, priority) {
        if new {
            PEAK.fetch_max(WAITING.fetch_add(1, Ordering::Relaxed) + 1, Ordering::Relaxed);
        }
        // (One woken could be a worker that takes passes over the screen
        // alone: it would leave the pipeline to nobody.)
        AVAILABLE.notify_all();
    }
}

fn asked_priority() -> i32 {
    windows::Win32::System::Threading::THREAD_PRIORITY_HIGHEST.0
}

fn raise(worker: u32) {
    use windows::Win32::System::Threading::*;
    if worker == 0 {
        return;
    }
    let Ok(handle) = (unsafe { OpenThread(THREAD_SET_LIMITED_INFORMATION | THREAD_QUERY_LIMITED_INFORMATION, false, worker) }) else {
        return;
    };
    unsafe {
        if GetThreadPriority(handle) < asked_priority() {
            let _ = SetThreadPriority(handle, THREAD_PRIORITY(asked_priority()));
            crate::cores::pin_to_fast(handle.0 as _, true);
            RAISED_WHILE_MAKING.fetch_add(1, Ordering::Relaxed);
        }
        let _ = windows::Win32::Foundation::CloseHandle(handle);
    }
}

static RAISED_WHILE_MAKING: AtomicU64 = AtomicU64::new(0);
static ASKED_MADE: AtomicU64 = AtomicU64::new(0);

fn note_asked_make(p: &Pending, began_us: u64, wall_us: u64, cpu_us: u64, raised_at_start: bool) {
    let n = ASKED_MADE.fetch_add(1, Ordering::Relaxed) + 1;
    if (wall_us < 50_000 || n > 256) && !n.is_power_of_two() {
        return;
    }
    let queued_us = began_us.saturating_sub(p.asked_us.load(Ordering::Relaxed));
    tracing::info!(
        n,
        wall_ms = wall_us / 1000,
        cpu_ms = cpu_us / 1000,
        waited_in_the_queue_ms = queued_us / 1000,
        at_normal_priority_from_the_start = raised_at_start,
        raised_while_made_so_far = RAISED_WHILE_MAKING.load(Ordering::Relaxed),
        shaders = ?p.shaders,
        "a host pipeline a draw asked for was made (made at normal priority while asked for; the workers' own is lowest)"
    );
}

/// Workers that make passes over the screen alone, besides the others.
const SCREEN_WORKERS: usize = 2;

fn next(screens_only: bool) -> Arc<Pending> {
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if let Some(p) = queue.pop(screens_only, slow_limit()) {
            return p;
        }
        queue = AVAILABLE.wait(queue).unwrap_or_else(|e| e.into_inner());
    }
}

/// How many workers make pipelines: `asked` (`VAEL_PIPELINE_WORKERS`, 1 to
/// 64), else two thirds of the logical processors, 2 to 16. They run below the
/// title's own threads, and a cold cache queues hundreds at once.
#[cfg(test)]
fn worker_count(asked: Option<usize>, processors: usize) -> usize {
    worker_count_for(asked, processors, false)
}

fn worker_count_for(asked: Option<usize>, processors: usize, limited_ram: bool) -> usize {
    match asked {
        Some(n) => n.clamp(1, 64),
        None if limited_ram => (processors * 3 / 4).clamp(2, 8),
        None => (processors * 2 / 3).clamp(2, 16),
    }
}

fn worker_total() -> usize {
    static TOTAL: OnceLock<usize> = OnceLock::new();
    *TOTAL.get_or_init(|| {
        worker_count_for(
            std::env::var("VAEL_PIPELINE_WORKERS").ok().and_then(|v| v.trim().parse().ok()),
            std::thread::available_parallelism().map_or(2, |n| n.get()),
            crate::residency::limited_host_ram(),
        )
    })
}

/// Starts the workers ([`worker_count`]) on first use.
fn workers() -> bool {
    static RUNNING: OnceLock<bool> = OnceLock::new();
    *RUNNING.get_or_init(|| {
        let mut running = false;
        let workers = worker_total();
        tracing::info!(workers, slow_at_once = slow_limit(), "pipeline workers");
        let screens = if screens_first() { SCREEN_WORKERS } else { 0 };
        for i in 0..workers + screens {
            let screens_only = i >= workers;
            let spawned = std::thread::Builder::new()
                .name(format!("vael-pipelines-{i}"))
                .spawn(move || {
                    // Below the title's own threads (loading, recording),
                    // and the streaming one, which is below normal itself
                    // (`VAEL_PIPELINE_LOWEST=0`: level with it, as before).
                    let lowest = !screens_only && std::env::var_os("VAEL_PIPELINE_LOWEST").is_none_or(|v| v != "0");
                    let set = |priority: i32| {
                        // SAFETY: a plain call on our own thread.
                        unsafe {
                            use windows::Win32::System::Threading::*;
                            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY(priority));
                        }
                    };
                    set(priority_for(lowest, false, false));
                    loop {
                        let p = next(screens_only);
                        let own = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
                        p.worker.store(own, Ordering::SeqCst);
                        let asked = p.asked.load(Ordering::SeqCst);
                        let base = priority_for(lowest, crate::loadhold::holding(), held_priority());
                        let wanted = if asked { base.max(asked_priority()) } else { base };
                        set(wanted);
                        if asked {
                            crate::cores::pin_to_fast(unsafe { windows_sys::Win32::System::Threading::GetCurrentThread() }, true);
                        }
                        let began_us = crate::host::now_us();
                        let began = Instant::now();
                        let cpu = thread_cpu_us();
                        p.make();
                        let wall_us = began.elapsed().as_micros() as u64;
                        let cpu_us = thread_cpu_us().saturating_sub(cpu);
                        p.worker.store(0, Ordering::SeqCst);
                        if p.asked.load(Ordering::SeqCst) {
                            crate::cores::pin_to_fast(unsafe { windows_sys::Win32::System::Threading::GetCurrentThread() }, false);
                            note_asked_make(&p, began_us, wall_us, cpu_us, asked);
                        }
                        set(priority_for(lowest, crate::loadhold::holding(), held_priority()));
                        finished(&p);
                        if WAITING.fetch_sub(1, Ordering::Relaxed) == 1 {
                            drained();
                        } else {
                            super::library::save(false);
                        }
                    }
                });
            if let Err(e) = spawned {
                tracing::warn!(error = %e, "no pipeline worker");
            } else {
                running = true;
            }
        }
        running
    })
}

/// The most pipelines waiting at once since the workers last ran out.
static PEAK: AtomicU64 = AtomicU64::new(0);

/// The workers ran out of work: logged after a batch of 10 or more, and
/// the cache saved (at most every 20 s).
fn drained() {
    use super::library::{EARLY, LOADED, MADE};
    if PEAK.swap(0, Ordering::Relaxed) >= 10 {
        tracing::info!(
            made = MADE.load(Ordering::Relaxed),
            loaded = LOADED.load(Ordering::Relaxed),
            started_early = EARLY.load(Ordering::Relaxed),
            by_path = %make_times(),
            "host pipelines all made"
        );
    }
    super::library::save(false);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creation_to_bind_gaps_fall_in_their_buckets() {
        assert_eq!(gap_bucket(0), 0);
        assert_eq!(gap_bucket(999), 0);
        assert_eq!(gap_bucket(1_000), 1);
        assert_eq!(gap_bucket(99_999), 1);
        assert_eq!(gap_bucket(100_000), 2);
        assert_eq!(gap_bucket(1_000_000), 3);
        assert_eq!(gap_bucket(u64::MAX), 3);
    }

    #[test]
    fn a_refused_pipeline_is_made_again_for_as_long_as_it_is_refused() {
        assert!(again(true, true));
        assert!(!again(false, true));
        assert!(!again(true, false));
        assert_eq!(retry_after(1), RETRY_AFTER);
        assert_eq!(retry_after(2), RETRY_AFTER * 2);
        assert_eq!(retry_after(6), RETRY_LONGEST);
        assert_eq!(retry_after(u8::MAX), RETRY_LONGEST);
        let now = Instant::now();
        assert_eq!(retry_due(None, now), None);
        assert_eq!(retry_due(Some(now + RETRY_AFTER), now), Some(false));
        assert_eq!(retry_due(Some(now), now + Duration::from_millis(1)), Some(true));
    }

    #[test]
    fn workers_run_at_normal_priority_only_while_the_title_is_held() {
        use windows::Win32::System::Threading::*;
        assert_eq!(priority_for(true, false, true), THREAD_PRIORITY_LOWEST.0);
        assert_eq!(priority_for(false, false, true), THREAD_PRIORITY_BELOW_NORMAL.0);
        assert_eq!(priority_for(true, true, true), THREAD_PRIORITY_NORMAL.0);
        assert_eq!(priority_for(false, true, true), THREAD_PRIORITY_NORMAL.0);
        assert_eq!(priority_for(true, true, false), THREAD_PRIORITY_LOWEST.0);
    }

    #[test]
    fn worker_count_follows_the_processors_and_the_switch() {
        assert_eq!(worker_count(None, 1), 2);
        assert_eq!(worker_count(None, 24), 16);
        assert_eq!(worker_count(None, 64), 16);
        assert_eq!(worker_count(Some(0), 24), 1);
        assert_eq!(worker_count(Some(20), 24), 20);
        assert_eq!(worker_count_for(None, 8, true), 6);
        assert_eq!(worker_count_for(None, 16, true), 8);
        assert_eq!(worker_count_for(None, 24, true), 8);
        assert_eq!(worker_count_for(Some(12), 8, true), 12);
    }

    /// A first use queues the pipeline and, within the budget, gets the
    /// worker's answer (here: no host pipeline for no shaders).
    #[test]
    fn first_use_is_made_by_a_worker() {
        let p = Arc::new(Pending::new(Vec::new(), None));
        assert!(ready(&p).is_none());
        assert_ne!(p.queue_state.load(Ordering::Relaxed), NOT_QUEUED);
        let started = Instant::now();
        while p.made.get().is_none() && started.elapsed() < Duration::from_secs(10) {
            std::thread::yield_now();
        }
        assert!(matches!(p.made.get(), Some(None)));
    }

    /// A pipeline left out on purpose (a ray-tracing resolve without the structure builder)
    /// is never queued, so never made: it is counted as left out, and named so, not as
    /// "being made" (some 630 indirect dispatches a frame were, in every gameplay frame).
    #[test]
    fn pipelines_left_out_are_counted_and_never_queued() {
        let mut p = Pending::new(Vec::new(), None);
        p.left_out = Some("shades ray-tracing hits without BVH, left out");
        let p = Arc::new(p);
        let before = LEFT_OUT.load(Ordering::Relaxed);
        assert!(ready(&p).is_none());
        assert!(ready(&p).is_none());
        assert!(!now(&p));
        assert_eq!(p.queue_state.load(Ordering::Relaxed), NOT_QUEUED);
        assert!(p.made.get().is_none());
        assert!(LEFT_OUT.load(Ordering::Relaxed) >= before + 2);
        #[cfg(feature = "diagnostics")]
        assert_eq!(
            missing(&p).as_deref(),
            Some("left out on purpose: shades ray-tracing hits without BVH, left out")
        );
    }

    #[test]
    fn pending_pipeline_is_recorded_for_the_next_launch() {
        let mut p = Pending::new(Vec::new(), None);
        p.key = "pending-pipeline-test".to_owned();
        // Simulate a worker that has taken the job but cannot finish it yet.
        p.queue_state.store(MAKING, Ordering::Relaxed);
        let p = Arc::new(p);

        assert!(!super::super::library::wanted_early(&p.key));
        assert!(ready(&p).is_none());
        assert!(p.made.get().is_none());
        assert!(super::super::library::wanted_early(&p.key));
    }

    #[test]
    fn draws_promote_early_pipelines_without_claiming_them_twice() {
        let earlier = Arc::new(Pending::new(Vec::new(), None));
        let promoted = Arc::new(Pending::new(Vec::new(), None));
        let requested = Arc::new(Pending::new(Vec::new(), None));
        let mut queue = Queue::new();

        assert_eq!(queue.push(&earlier, EARLY), Some(true));
        assert_eq!(queue.push(&promoted, EARLY), Some(true));
        assert_eq!(queue.push(&requested, REQUESTED), Some(true));
        assert_eq!(queue.push(&promoted, REQUESTED), Some(false));
        assert_eq!(queue.push(&promoted, REQUESTED), None);

        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &requested));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &promoted));
        assert_eq!(queue.push(&promoted, REQUESTED), None);
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &earlier));
        assert!(queue.pop(false, 1).is_none());
    }

    #[test]
    fn pipelines_begun_at_creation_wait_behind_every_other_and_take_one_worker() {
        let new = || Arc::new(Pending::new(Vec::new(), None));
        let (made_early, also, asked, known) = (new(), new(), new(), new());
        let mut queue = Queue::new();
        assert!(queue.push_idle(&made_early));
        assert!(queue.push_idle(&also));
        assert!(!queue.push_idle(&also));
        assert_eq!(queue.push(&known, EARLY), Some(true));
        assert_eq!(queue.push(&asked, REQUESTED), Some(true));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &asked));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &known));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &made_early));
        assert!(queue.pop(false, 1).is_none());
        assert_eq!(queue.push(&also, REQUESTED), Some(false));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &also));
        queue.finished_idle(true);
        assert_eq!(queue.idle_now, 0);
        assert!(queue.pop(false, 1).is_none());
        assert!(queue.pop(true, 1).is_none());
    }

    #[test]
    fn pipelines_known_to_take_long_leave_workers_for_the_others() {
        let new = || Arc::new(Pending::new(Vec::new(), None));
        let (long, longer, asked, quick) = (new(), new(), new(), new());
        let mut queue = Queue::new();
        for p in [&long, &longer, &asked] {
            assert_eq!(queue.push_as(p, EARLY, true), Some(true));
        }
        assert_eq!(queue.push_as(&quick, EARLY, false), Some(true));
        // The quick one first, then one long one at a time; one a draw asks
        // for waits for nobody.
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &quick));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &long));
        assert!(queue.pop(false, 1).is_none());
        assert_eq!(queue.push_as(&asked, REQUESTED, true), Some(false));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &asked));
        assert!(!asked.was_slow.load(Ordering::Relaxed));
        assert!(queue.pop(false, 1).is_none());
        queue.slow_now -= 1;
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &longer));
        assert!(queue.pop(false, 1).is_none());
    }

    #[test]
    fn early_pipelines_are_made_in_the_order_the_last_run_first_asked_for_them() {
        let of = |rank| {
            let mut p = Pending::new(Vec::new(), None);
            p.rank = rank;
            Arc::new(p)
        };
        let (late, first, unknown, second, slow_first, slow_late) = (of(90), of(0), of(u32::MAX), of(1), of(2), of(50));
        let mut queue = Queue::new();
        for p in [&late, &unknown, &first, &second] {
            assert_eq!(queue.push_as(p, EARLY, false), Some(true));
        }
        assert_eq!(queue.push_as(&slow_late, EARLY, true), Some(true));
        assert_eq!(queue.push_as(&slow_first, EARLY, true), Some(true));
        assert_eq!(queue.unclaimed(), [0, 4, 2]);
        assert_eq!(queue.push_as(&late, REQUESTED, false), Some(false));
        assert_eq!(queue.unclaimed(), [1, 3, 2], "a promoted one is counted once, as asked");
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &late));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &first));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &second));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &unknown));
        assert!(Arc::ptr_eq(&queue.pop(false, 2).unwrap(), &slow_first));
        assert!(Arc::ptr_eq(&queue.pop(false, 2).unwrap(), &slow_late));
        assert_eq!(queue.unclaimed(), [0, 0, 0]);
        assert!(queue.pop(false, 2).is_none());
    }

    #[test]
    fn a_slow_pipeline_made_twice_gives_its_place_back_once() {
        let p = Arc::new(Pending::new(Vec::new(), None));
        let mut queue = Queue::new();
        assert_eq!(queue.push_as(&p, EARLY, true), Some(true));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &p));
        assert_eq!(queue.slow_now, 1);
        let slow = p.was_slow.swap(false, Ordering::Relaxed);
        queue.finished(slow, false);
        assert_eq!(queue.slow_now, 0);
        p.queue_state.store(NOT_QUEUED, Ordering::Relaxed);
        assert_eq!(queue.push_as(&p, REQUESTED, true), Some(true));
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &p));
        let slow = p.was_slow.swap(false, Ordering::Relaxed);
        assert!(!slow);
        queue.finished(slow, false);
        assert_eq!(queue.slow_now, 0);
        queue.finished(true, true);
        assert_eq!((queue.slow_now, queue.resolves_now), (0, 0));
    }

    #[test]
    fn only_compiles_say_how_long_a_pipeline_takes_to_make() {
        assert!(compiled(super::super::library::NOT_KEPT));
        assert!(compiled(super::super::library::STORED));
        assert!(compiled(super::super::library::STORE_REFUSED));
        assert!(!compiled(super::super::library::LOADED_PATH));
        assert!(!compiled(REFUSED_PATH));
    }

    #[test]
    fn the_time_of_each_way_a_pipeline_is_made_is_summed() {
        let mut counts = [[0u64; 3]; 5];
        assert_eq!(path_line(&counts), "");
        counts[1] = [4, 8_000, 6_000];
        counts[0] = [2, 1_500_000, 1_400_000];
        assert_eq!(
            path_line(&counts),
            "made, not kept: 2 in 1500 ms, 1400 ms of CPU, 750.0 ms each; loaded: 4 in 8 ms, 6 ms of CPU, 2.0 ms each"
        );
        let before = thread_cpu_us();
        let mut x = 0u64;
        let began = Instant::now();
        while began.elapsed() < Duration::from_millis(30) {
            x = x.wrapping_mul(31).wrapping_add(1);
        }
        std::hint::black_box(x);
        assert!(thread_cpu_us() > before, "the thread's CPU time is read");
    }

    /// Passes over the screen go before all others, and workers of their own
    /// take nothing else.
    #[test]
    fn passes_over_the_screen_go_first() {
        let of = |screen| {
            let mut p = Pending::new(Vec::new(), None);
            p.screen = screen;
            Arc::new(p)
        };
        let (world, screen) = (of(false), of(true));
        let mut queue = Queue::new();
        assert_eq!(queue.push(&world, REQUESTED), Some(true));
        assert_eq!(queue.push(&screen, REQUESTED), Some(true));
        assert!(Arc::ptr_eq(&queue.pop(true, 1).unwrap(), &screen));
        assert!(queue.pop(true, 1).is_none());
        assert!(Arc::ptr_eq(&queue.pop(false, 1).unwrap(), &world));
    }
}
