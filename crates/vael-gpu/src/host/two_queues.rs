use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub(crate) const COMPUTE: u32 = 2;

pub(crate) const COMPUTE_STATES: u32 = 0x1 | 0x8 | 0x40 | 0x200 | 0x400 | 0x800 | 0x40_0000;

const REMEMBERED: usize = 4096;

thread_local! {
    static TITLE: std::cell::RefCell<Option<(usize, u32, Vec<u64>)>> = const { std::cell::RefCell::new(None) };
}

pub(crate) fn for_title<R>(queue: usize, kind: Option<u32>, after: Vec<u64>, send: impl FnOnce() -> R) -> R {
    let was = TITLE.replace(kind.map(|k| (queue, k, after)));
    let sent = send();
    TITLE.set(was);
    sent
}

pub(crate) fn title_kind() -> Option<u32> {
    TITLE.with_borrow(|t| t.as_ref().map(|t| t.1))
}

pub(crate) fn title_after() -> Vec<u64> {
    TITLE.with_borrow_mut(|t| t.as_mut().map(|t| std::mem::take(&mut t.2)).unwrap_or_default())
}

static LAST: Mutex<Vec<(usize, u64)>> = Mutex::new(Vec::new());

pub(crate) fn sent_for_title(number: u64) {
    let Some(queue) = TITLE.with_borrow(|t| t.as_ref().map(|t| t.0)) else {
        return;
    };
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    match last.iter_mut().find(|l| l.0 == queue) {
        Some(l) => l.1 = l.1.max(number),
        None => last.push((queue, number)),
    }
}

fn last_of(queue: usize) -> u64 {
    LAST.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|l| l.0 == queue).map_or(0, |l| l.1)
}

static SIGNALS: Mutex<Vec<(usize, u64, u64)>> = Mutex::new(Vec::new());

pub(crate) fn signal_placed(queue: usize, fence: usize, value: u64) {
    if !crate::queue::route::many() {
        return;
    }
    let number = last_of(queue);
    let mut signals = SIGNALS.lock().unwrap_or_else(|e| e.into_inner());
    signals.retain(|&(f, v, _)| crate::fence::completed(f as crate::object::This) < v);
    signals.push((fence, value, number));
}

pub(crate) fn signal_ahead(fence: usize, value: u64) -> Option<u64> {
    if !crate::queue::route::many() {
        return None;
    }
    let signals = SIGNALS.lock().unwrap_or_else(|e| e.into_inner());
    signals.iter().filter(|&&(f, v, _)| f == fence && v >= value).map(|s| s.2).min()
}

static AFTER: Mutex<Vec<(usize, Vec<u64>)>> = Mutex::new(Vec::new());

pub(crate) fn passed(queue: usize, number: u64) {
    if number == 0 {
        return;
    }
    let mut after = AFTER.lock().unwrap_or_else(|e| e.into_inner());
    match after.iter_mut().find(|a| a.0 == queue) {
        Some(a) if !a.1.contains(&number) => a.1.push(number),
        Some(_) => {}
        None => after.push((queue, vec![number])),
    }
}

pub(crate) fn value_passed(queue: usize, wait: &crate::list::ValueWait) {
    if !crate::queue::route::many() {
        return;
    }
    if let Some(by) = super::late_met_by(wait) {
        passed(queue, by);
    }
}

pub(crate) fn take_after(queue: usize) -> Vec<u64> {
    let mut after = AFTER.lock().unwrap_or_else(|e| e.into_inner());
    match after.iter().position(|a| a.0 == queue) {
        Some(i) => after.swap_remove(i).1,
        None => Vec::new(),
    }
}

pub(crate) const BY_KIND: usize = 4;
pub(crate) const KIND_NAMES: [&str; BY_KIND] = ["direct", "compute", "copy", "ours or not known"];

pub(crate) fn index_of(kind: Option<u32>) -> usize {
    match kind {
        Some(0) => 0,
        Some(COMPUTE) => 1,
        Some(3) => 2,
        _ => 3,
    }
}

pub(crate) fn title_index() -> usize {
    index_of(title_kind())
}

static CENSUS: [[AtomicU64; 2]; BY_KIND] = [const { [const { AtomicU64::new(0) }; 2] }; BY_KIND];

static SENT_BY: Mutex<VecDeque<(u64, usize)>> = Mutex::new(VecDeque::new());

pub(crate) fn counted(number: u64, lists: usize) {
    let at = title_index();
    CENSUS[at][0].fetch_add(1, Relaxed);
    CENSUS[at][1].fetch_add(lists as u64, Relaxed);
    let mut sent = SENT_BY.lock().unwrap_or_else(|e| e.into_inner());
    sent.push_back((number, at));
    if sent.len() > REMEMBERED {
        sent.pop_front();
    }
}

fn kind_that_sent(number: u64) -> Option<usize> {
    let sent = SENT_BY.lock().unwrap_or_else(|e| e.into_inner());
    sent.iter().rev().find(|s| s.0 == number).map(|s| s.1)
}

pub(crate) const IN_MEMORY: usize = 0;
pub(crate) const OWN_SUBMISSION: usize = 1;
pub(crate) const AIR_SAME: usize = 2;
pub(crate) const AIR_OTHER: usize = 3;
pub(crate) const AIR_UNKNOWN: usize = 4;
pub(crate) const FORCED: usize = 5;
const GIVEN: usize = 6;
const FENCES: usize = 7;
const FENCES_AHEAD: usize = 8;
const WAIT_COUNTS: usize = 9;

static WAITS_BY: [[AtomicU64; WAIT_COUNTS]; BY_KIND] = [const { [const { AtomicU64::new(0) }; WAIT_COUNTS] }; BY_KIND];

pub(crate) fn value_given(queue: usize) {
    WAITS_BY[index_of(crate::queue::kind_of(queue))][GIVEN].fetch_add(1, Relaxed);
}

pub(crate) fn fence_given(queue: usize) {
    WAITS_BY[index_of(crate::queue::kind_of(queue))][FENCES].fetch_add(1, Relaxed);
}

pub(crate) fn fence_ahead(queue: usize) {
    WAITS_BY[index_of(crate::queue::kind_of(queue))][FENCES_AHEAD].fetch_add(1, Relaxed);
}

pub(crate) fn how_met(waiter: usize, met: bool, own: bool, forced: bool, by: impl FnOnce() -> Option<u64>) -> usize {
    if forced {
        FORCED
    } else if met {
        IN_MEMORY
    } else if own {
        OWN_SUBMISSION
    } else {
        match by().and_then(kind_that_sent) {
            Some(k) if k == waiter => AIR_SAME,
            Some(_) => AIR_OTHER,
            None => AIR_UNKNOWN,
        }
    }
}

pub(crate) fn value_went(queue: usize, wait: &crate::list::ValueWait, own: bool, forced: bool) {
    let waiter = index_of(crate::queue::kind_of(queue));
    let how = how_met(waiter, wait.met(), own, forced, || super::late_met_by(wait));
    WAITS_BY[waiter][how].fetch_add(1, Relaxed);
}

pub(crate) fn waits_text(w: &[[f64; WAIT_COUNTS]; BY_KIND], many: bool) -> String {
    let per: Vec<String> = w
        .iter()
        .enumerate()
        .filter(|(_, c)| c.iter().any(|&n| n > 0.0))
        .map(|(k, c)| {
            format!(
                "{}: {:.1} value waits given, gone {:.1} met in memory, {:.1} met by its own submission, {:.1} by a flight in the air from a \
                 queue of the same kind, {:.1} by a flight from a queue of another kind, {:.1} in the air with the writer not found, {:.1} \
                 forced at a present; {:.1} fence waits not reached when given, {:.1} of them met by a signal behind a flight in the air",
                KIND_NAMES[k], c[GIVEN], c[IN_MEMORY], c[OWN_SUBMISSION], c[AIR_SAME], c[AIR_OTHER], c[AIR_UNKNOWN], c[FORCED], c[FENCES], c[FENCES_AHEAD]
            )
        })
        .collect();
    let how = if many {
        "a wait met by a flight in the air goes on without the CPU; where the flight ran on the other host queue it is a wait of that queue on the card"
    } else {
        "one host queue: a wait met by a flight in the air goes behind it in that queue; fence waits are held on the CPU until their signal lands"
    };
    format!(
        "the title's waits per frame by the queue that waits ({how}): {}",
        if per.is_empty() { "none".to_owned() } else { per.join("; ") }
    )
}

fn host_queue(kind: u32, many: bool) -> &'static str {
    if many && kind == COMPUTE { "the host compute queue" } else { "the host direct queue" }
}

pub(crate) fn census_text(counts: &[[f64; 2]; BY_KIND], queues: &[(u32, Option<(u32, u32)>)], many: bool) -> String {
    let made: Vec<String> = queues
        .iter()
        .map(|(kind, x)| match x {
            Some((engine, queue)) => {
                format!("type {kind} {} (engine or pipe {engine}, queue {queue}) on {}", KIND_NAMES[index_of(Some(*kind))], host_queue(*kind, many))
            }
            None => format!("type {kind} {} on {}", KIND_NAMES[index_of(Some(*kind))], host_queue(*kind, many)),
        })
        .collect();
    let per: Vec<String> = counts
        .iter()
        .enumerate()
        .filter(|(_, c)| c[0] > 0.0)
        .map(|(k, c)| format!("{} {:.1} submissions of {:.1} lists", KIND_NAMES[k], c[0], c[1]))
        .collect();
    format!(
        "title queues: {} made ({}); host submissions per frame by the title queue they come from: {}",
        queues.len(),
        made.join(", "),
        if per.is_empty() { "none".to_owned() } else { per.join(", ") }
    )
}

pub(crate) fn joins_text(waits: &[f64; crate::queue::route::WHYS]) -> String {
    let per: Vec<String> = waits
        .iter()
        .zip(crate::queue::route::WHY_NAMES)
        .filter(|(n, _)| **n > 0.0)
        .map(|(n, why)| format!("{n:.1} for {why}"))
        .collect();
    format!(
        "host queue waits on the card per frame: {}",
        if per.is_empty() { "none".to_owned() } else { per.join(", ") }
    )
}

static JOINS_SEEN: [AtomicU64; crate::queue::route::WHYS] = [const { AtomicU64::new(0) }; crate::queue::route::WHYS];

pub(crate) fn boot_census() {
    tracing::info!("at boot: {}", census_text(&[[0.0; 2]; BY_KIND], &crate::queue::made_queues(), crate::queue::route::many()));
}

pub(crate) fn census_line(frames: f64) {
    let many = crate::queue::route::many();
    let counts: [[f64; 2]; BY_KIND] = std::array::from_fn(|k| std::array::from_fn(|i| CENSUS[k][i].swap(0, Relaxed) as f64 / frames));
    tracing::info!("{}", census_text(&counts, &crate::queue::made_queues(), many));
    let waits: [[f64; WAIT_COUNTS]; BY_KIND] = std::array::from_fn(|k| std::array::from_fn(|i| WAITS_BY[k][i].swap(0, Relaxed) as f64 / frames));
    tracing::info!("{}", waits_text(&waits, many));
    if many {
        let now = crate::queue::route::router().waits;
        let joins: [f64; crate::queue::route::WHYS] =
            std::array::from_fn(|i| now[i].saturating_sub(JOINS_SEEN[i].swap(now[i], Relaxed)) as f64 / frames);
        tracing::info!("{}", joins_text(&joins));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_census_names_each_title_queue_its_host_queue_and_its_submissions() {
        let mut counts = [[0.0; 2]; BY_KIND];
        counts[0] = [24.0, 80.0];
        counts[1] = [12.5, 30.0];
        let queues = [(0, Some((0, 0))), (2, Some((1, 2))), (3, None)];
        let text = census_text(&counts, &queues, true);
        assert!(
            text.contains(
                "3 made (type 0 direct (engine or pipe 0, queue 0) on the host direct queue, type 2 compute (engine or pipe 1, queue 2) on \
                 the host compute queue, type 3 copy on the host direct queue)"
            ),
            "{text}"
        );
        assert!(text.contains("direct 24.0 submissions of 80.0 lists, compute 12.5 submissions of 30.0 lists"), "{text}");
        assert!(census_text(&counts, &queues, false).contains("type 2 compute (engine or pipe 1, queue 2) on the host direct queue"));
        assert_eq!(index_of(Some(2)), 1);
        assert_eq!(index_of(None), 3);
    }

    #[test]
    fn a_wait_is_put_down_to_who_met_it() {
        counted(900_001, 1);
        let other = index_of(Some(0));
        let waiter = index_of(Some(COMPUTE));
        SENT_BY.lock().unwrap().iter_mut().for_each(|s| if s.0 == 900_001 { s.1 = other });
        assert_eq!(how_met(waiter, false, false, false, || Some(900_001)), AIR_OTHER);
        assert_eq!(how_met(other, false, false, false, || Some(900_001)), AIR_SAME);
        assert_eq!(how_met(waiter, false, false, false, || None), AIR_UNKNOWN);
        assert_eq!(how_met(waiter, false, false, false, || Some(u64::MAX - 7)), AIR_UNKNOWN);
        assert_eq!(how_met(waiter, true, true, false, || Some(900_001)), IN_MEMORY);
        assert_eq!(how_met(waiter, false, true, false, || Some(900_001)), OWN_SUBMISSION);
        assert_eq!(how_met(waiter, true, false, true, || None), FORCED);
        let mut w = [[0.0; WAIT_COUNTS]; BY_KIND];
        w[1][GIVEN] = 13.0;
        w[1][AIR_OTHER] = 9.0;
        w[1][FENCES_AHEAD] = 4.0;
        let text = waits_text(&w, true);
        assert!(text.contains("compute: 13.0 value waits given"), "{text}");
        assert!(text.contains("9.0 by a flight from a queue of another kind"), "{text}");
        assert!(text.contains("4.0 of them met by a signal behind a flight in the air"), "{text}");
        assert!(!text.contains("direct:"), "{text}");
    }

    #[test]
    fn joins_are_named_by_why() {
        let mut w = [0.0; crate::queue::route::WHYS];
        w[crate::queue::route::Why::Title as usize] = 3.5;
        w[crate::queue::route::Why::Texture as usize] = 1.0;
        let text = joins_text(&w);
        assert!(text.contains("3.5 for the title's waits met by the other queue's flights"), "{text}");
        assert!(text.contains("1.0 for a texture's state"), "{text}");
        assert!(!text.contains("tile"), "{text}");
    }

    #[test]
    fn waits_passed_are_kept_per_queue_and_taken_once() {
        passed(77, 5);
        passed(77, 5);
        passed(77, 9);
        passed(78, 0);
        assert_eq!(take_after(77), vec![5, 9]);
        assert!(take_after(77).is_empty());
        assert!(take_after(78).is_empty());
    }
}
