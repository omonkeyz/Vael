use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

const LOW_DRAWS: u64 = 100;
const HIGH_DRAWS: u64 = 500;
const ARM_MS: u64 = 2_000;
const MIN_WORK: u64 = 64;
const STALL_MS: u64 = 2_000;
const FULL_STALL_MS: u64 = 300;
const CAP_MS: u64 = 25_000;
const MOST_MS: u64 = 60_000;
const STEP_MS: u64 = 33;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Counts {
    pub(crate) textures: u64,
    pub(crate) back: u64,
    pub(crate) pipelines: u64,
}

impl Counts {
    fn total(self) -> u64 {
        self.textures + self.back + self.pipelines
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Why {
    Drained,
    Stall,
    Full,
    Cap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Wait,
    Release(Why),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Hold {
    began: u64,
    changed: u64,
    last: Counts,
    cap: u64,
}

impl Hold {
    pub(crate) fn new(now_ms: u64, counts: Counts, cap_ms: u64) -> Hold {
        Hold { began: now_ms, changed: now_ms, last: counts, cap: cap_ms.min(MOST_MS) }
    }

    #[cfg(test)]
    pub(crate) fn step(&mut self, now_ms: u64, counts: Counts) -> Step {
        self.step_with_room(now_ms, counts, true, FULL_STALL_MS)
    }

    pub(crate) fn step_with_room(&mut self, now_ms: u64, counts: Counts, room: bool, full_stall_ms: u64) -> Step {
        if counts.total() == 0 {
            return Step::Release(Why::Drained);
        }
        if now_ms.saturating_sub(self.began) >= self.cap {
            return Step::Release(Why::Cap);
        }
        if counts != self.last {
            self.last = counts;
            self.changed = now_ms;
            return Step::Wait;
        }
        let stall = if !room && counts.pipelines == 0 { full_stall_ms.min(STALL_MS) } else { STALL_MS };
        if now_ms.saturating_sub(self.changed) >= stall {
            return Step::Release(if stall < STALL_MS { Why::Full } else { Why::Stall });
        }
        Step::Wait
    }

    pub(crate) fn held_ms(&self, now_ms: u64) -> u64 {
        now_ms.saturating_sub(self.began)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Trigger {
    low_since: Option<u64>,
    armed: bool,
}

impl Trigger {
    pub(crate) const fn new() -> Trigger {
        Trigger { low_since: None, armed: true }
    }

    pub(crate) fn frame(&mut self, now_ms: u64, draws: u64) -> bool {
        if draws < LOW_DRAWS {
            let since = *self.low_since.get_or_insert(now_ms);
            if now_ms.saturating_sub(since) >= ARM_MS {
                self.armed = true;
            }
            return false;
        }
        if draws < HIGH_DRAWS {
            return false;
        }
        self.low_since = None;
        std::mem::replace(&mut self.armed, false)
    }

    pub(crate) fn loading(&self) -> bool {
        self.armed
    }
}

pub(crate) fn worth_holding(counts: Counts) -> bool {
    counts.total() >= MIN_WORK
}

pub(crate) fn line(counts: Counts) -> String {
    format!("Loading textures {} / pipelines {}", counts.textures + counts.back, counts.pipelines)
}

fn cap_from(value: Option<&str>) -> u64 {
    value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(CAP_MS, |s| s.clamp(1, MOST_MS / 1000) * 1000)
}

fn on_from(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_none_or(|v| v != "0")
}

static LOADING: AtomicBool = AtomicBool::new(true);
static HOLDING: AtomicBool = AtomicBool::new(false);
static HOLDS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn loading() -> bool {
    LOADING.load(Relaxed) || HOLDING.load(Relaxed)
}

pub(crate) fn holding() -> bool {
    HOLDING.load(Relaxed)
}

#[cfg(windows)]
fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| on_from(std::env::var_os("VAEL_LOAD_HOLD").as_deref()))
}

#[cfg(windows)]
fn cap_ms() -> u64 {
    static CAP: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| cap_from(std::env::var("VAEL_LOAD_HOLD_S").ok().as_deref()))
}

fn full_stall_from(value: Option<&str>) -> u64 {
    value.and_then(|v| v.trim().parse::<u64>().ok()).map_or(FULL_STALL_MS, |ms| ms.min(STALL_MS))
}

#[cfg(windows)]
fn full_stall_ms() -> u64 {
    static MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MS.get_or_init(|| full_stall_from(std::env::var("VAEL_LOAD_HOLD_FULL_MS").ok().as_deref()))
}

#[cfg(windows)]
fn card_room() -> bool {
    crate::resource::room(crate::host::host().and_then(|h| h.video_memory()))
}

#[cfg(windows)]
fn counts() -> Counts {
    Counts {
        textures: crate::draw::HEAP_TEXTURES_QUEUE[1].load(Relaxed)
            + crate::descriptor::with_view_heap(|h| h.texture_slots_held_for_room()).unwrap_or(0) as u64,
        back: crate::descriptor::with_view_heap(|h| h.texture_slots_evicted()).unwrap_or(0) as u64,
        pipelines: crate::pipeline::making(),
    }
}

#[cfg(windows)]
pub(crate) fn at_present(frame: u64, wait_sent: impl Fn()) {
    static TRIGGER: std::sync::Mutex<Trigger> = std::sync::Mutex::new(Trigger::new());
    static DRAWN: AtomicU64 = AtomicU64::new(0);
    let drawn = crate::draw::drawn();
    let draws = drawn.saturating_sub(DRAWN.swap(drawn, Relaxed));
    let fire = {
        let mut trigger = TRIGGER.lock().unwrap_or_else(|e| e.into_inner());
        let fire = trigger.frame(crate::host::now_ms(), draws);
        LOADING.store(trigger.loading(), Relaxed);
        fire
    };
    if !fire || !on() {
        return;
    }
    wait_sent();
    crate::draw::texture_pass_while_held();
    let first = counts();
    if !worth_holding(first) {
        tracing::info!(
            frame,
            draws,
            textures = first.textures,
            let_go = first.back,
            pipelines = first.pipelines,
            "the world follows a loading screen: too little waits to hold the title (VAEL_LOAD_HOLD)"
        );
        return;
    }
    HOLDING.store(true, Relaxed);
    let n = HOLDS.fetch_add(1, Relaxed) + 1;
    tracing::info!(
        frame,
        draws,
        hold = n,
        textures = first.textures,
        let_go = first.back,
        pipelines = first.pipelines,
        cap_s = cap_ms() / 1000,
        "the world follows a loading screen: the title waits at its present until textures and pipelines are ready (VAEL_LOAD_HOLD=0: not)"
    );
    let began = crate::host::now_ms();
    let mut hold = Hold::new(began, first, cap_ms());
    let mut now_counts = first;
    let why = loop {
        let now = crate::host::now_ms();
        match hold.step_with_room(now, now_counts, card_room(), full_stall_ms()) {
            Step::Release(why) => break why,
            Step::Wait => {}
        }
        crate::host::sender_watch();
        if let Some(host) = crate::host::host() {
            host.present_held(&line(now_counts));
        }
        let spent = crate::host::now_ms().saturating_sub(now);
        if spent < STEP_MS {
            std::thread::sleep(std::time::Duration::from_millis(STEP_MS - spent));
        }
        crate::draw::texture_pass_while_held();
        now_counts = counts();
    };
    HOLDING.store(false, Relaxed);
    let held = hold.held_ms(crate::host::now_ms());
    let room = card_room();
    let [asked, early, slow, slow_now, slow_most] = crate::pipeline::making_asked();
    tracing::info!(
        hold = n,
        held_ms = held,
        pipelines_made = first.pipelines.saturating_sub(now_counts.pipelines),
        pipelines_left = now_counts.pipelines,
        asked_by_draws_not_begun = asked,
        early_not_begun = early,
        slow_not_begun = slow,
        slow_being_made = slow_now,
        slow_at_once = slow_most,
        by_path = %crate::pipeline::make_times(),
        "the load hold's pipelines: made while held; of those left, the ones no worker had begun by queue, and the slow ones being made against how many may be at once (VAEL_PIPELINE_HOLD_NORMAL=0: workers stay below the title's threads while held)"
    );
    match why {
        Why::Drained => tracing::info!(hold = n, held_ms = held, card_has_room = room, "the load hold ends: textures and pipelines are ready"),
        Why::Stall => tracing::warn!(
            hold = n,
            held_ms = held,
            textures = now_counts.textures,
            let_go = now_counts.back,
            pipelines = now_counts.pipelines,
            card_has_room = room,
            "the load hold ends: nothing changed for 2 s (with no room on the card, textures cannot be made; the rest waits for the title's frames)"
        ),
        Why::Full => tracing::warn!(
            hold = n,
            held_ms = held,
            textures = now_counts.textures,
            let_go = now_counts.back,
            pipelines = now_counts.pipelines,
            card_has_room = room,
            stall_ms = full_stall_ms(),
            "the load hold ends: the card has no room, no pipeline is being made and nothing changed (VAEL_LOAD_HOLD_FULL_MS; 2000: as before); the textures left are made while the title runs"
        ),
        Why::Cap => tracing::warn!(
            hold = n,
            held_ms = held,
            textures = now_counts.textures,
            let_go = now_counts.back,
            pipelines = now_counts.pipelines,
            card_has_room = room,
            "the load hold ends at its cap (VAEL_LOAD_HOLD_S); the rest is made while the title runs"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(textures: u64, back: u64, pipelines: u64) -> Counts {
        Counts { textures, back, pipelines }
    }

    #[test]
    fn the_hold_lets_go_once_everything_is_ready() {
        let mut h = Hold::new(0, c(500, 10, 300), CAP_MS);
        assert_eq!(h.step(33, c(400, 10, 280)), Step::Wait);
        assert_eq!(h.step(66, c(10, 0, 3)), Step::Wait);
        assert_eq!(h.step(99, c(0, 0, 0)), Step::Release(Why::Drained));
    }

    #[test]
    fn the_hold_lets_go_when_nothing_changes_for_two_seconds() {
        let mut h = Hold::new(0, c(500, 0, 0), CAP_MS);
        assert_eq!(h.step(1_000, c(200, 0, 0)), Step::Wait);
        assert_eq!(h.step(2_500, c(200, 0, 0)), Step::Wait);
        assert_eq!(h.step(2_999, c(200, 0, 0)), Step::Wait);
        assert_eq!(h.step(3_000, c(200, 0, 0)), Step::Release(Why::Stall));
    }

    #[test]
    fn the_hold_lets_go_at_its_cap_while_things_still_change() {
        let mut h = Hold::new(0, c(100_000, 0, 1_000), CAP_MS);
        let mut t = 0;
        let mut left = 100_000;
        while t < CAP_MS {
            assert_eq!(h.step(t, c(left, 0, 1_000)), Step::Wait);
            t += 500;
            left -= 1;
        }
        assert_eq!(h.step(CAP_MS, c(left, 0, 1_000)), Step::Release(Why::Cap));
        let mut h = Hold::new(0, c(5, 0, 5), 3_600_000);
        assert_eq!(h.step(MOST_MS, c(4, 0, 5)), Step::Release(Why::Cap));
    }

    #[test]
    fn the_cap_is_at_most_sixty_seconds_and_the_hold_can_be_switched_off() {
        assert_eq!(cap_from(None), CAP_MS);
        assert_eq!(cap_from(Some("10")), 10_000);
        assert_eq!(cap_from(Some("600")), MOST_MS);
        assert_eq!(cap_from(Some("0")), 1_000);
        assert_eq!(cap_from(Some("x")), CAP_MS);
        assert!(on_from(None));
        assert!(on_from(Some(std::ffi::OsStr::new("1"))));
        assert!(!on_from(Some(std::ffi::OsStr::new("0"))));
    }

    #[test]
    fn the_hold_begins_when_a_loading_screen_gives_way_to_the_world() {
        let mut t = Trigger::new();
        assert!(t.loading());
        let mut now = 0;
        for _ in 0..300 {
            now += 7;
            assert!(!t.frame(now, 14));
        }
        assert!(!t.frame(now, 316));
        assert!(t.loading());
        assert!(t.frame(now, 4_415));
        assert!(!t.loading());
        assert!(!t.frame(now + 33, 5_000));
        now += 1_000;
        for _ in 0..200 {
            now += 7;
            assert!(!t.frame(now, 1));
        }
        assert!(!t.loading());
        assert!(!t.frame(now, 1_323));
        for _ in 0..400 {
            now += 7;
            assert!(!t.frame(now, 1));
        }
        assert!(t.loading());
        assert!(t.frame(now, 1_323));
        assert!(!t.frame(now + 100, 1_400));
    }

    #[test]
    fn a_full_card_with_no_pipelines_left_lets_the_hold_go_soon() {
        let mut h = Hold::new(0, c(18_588, 0, 16), CAP_MS);
        assert_eq!(h.step_with_room(100, c(18_588, 0, 16), false, FULL_STALL_MS), Step::Wait);
        assert_eq!(h.step_with_room(1_500, c(18_588, 0, 16), false, FULL_STALL_MS), Step::Wait);
        assert_eq!(h.step_with_room(2_600, c(18_588, 0, 0), false, FULL_STALL_MS), Step::Wait);
        assert_eq!(h.step_with_room(2_899, c(18_588, 0, 0), false, FULL_STALL_MS), Step::Wait);
        assert_eq!(h.step_with_room(2_900, c(18_588, 0, 0), false, FULL_STALL_MS), Step::Release(Why::Full));
        let mut h = Hold::new(0, c(500, 0, 0), CAP_MS);
        assert_eq!(h.step_with_room(1_000, c(500, 0, 0), true, FULL_STALL_MS), Step::Wait);
        assert_eq!(h.step_with_room(2_000, c(500, 0, 0), true, FULL_STALL_MS), Step::Release(Why::Stall));
        let mut h = Hold::new(0, c(500, 0, 0), CAP_MS);
        assert_eq!(h.step_with_room(1_999, c(500, 0, 0), false, 2_000), Step::Wait);
        assert_eq!(h.step_with_room(2_000, c(500, 0, 0), false, 2_000), Step::Release(Why::Stall));
        assert_eq!(full_stall_from(None), FULL_STALL_MS);
        assert_eq!(full_stall_from(Some("5000")), STALL_MS);
        assert_eq!(full_stall_from(Some("0")), 0);
    }

    #[test]
    fn little_work_is_not_held_for() {
        assert!(!worth_holding(c(10, 0, 20)));
        assert!(worth_holding(c(10, 4, 50)));
        assert_eq!(line(c(120, 30, 7)), "Loading textures 150 / pipelines 7");
    }
}
