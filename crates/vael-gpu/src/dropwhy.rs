use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) const LEFT_OUT: u8 = 0;
pub(crate) const BEING_MADE: u8 = 1;
pub(crate) const NOT_TRANSLATED: u8 = 2;
pub(crate) const REFUSED: u8 = 3;
pub(crate) const NO_PIPELINE_SET: u8 = 4;
pub(crate) const BUILDER_OFF: u8 = 5;
pub(crate) const NOT_BOUND: u8 = 6;
pub(crate) const NOT_PREPARED: u8 = 7;
pub(crate) const MESH_LEFT_OUT: u8 = 8;
pub(crate) const LOST: u8 = 9;
const KINDS: usize = 10;
const TEXT: [&str; KINDS] = [
    "left out on purpose",
    "being made",
    "a shader that does not translate",
    "refused by the host",
    "no pipeline set",
    "a stage of the structure builder, which is off",
    "not bound (no free table slots)",
    "has a host pipeline, not prepared (an index buffer with no host copy, or a kind the pipeline is not)",
    "a mesh draw left out (mesh_kept)",
    "an indexed draw whose host copy was lost",
];
const SHOWN: usize = 12;

pub(crate) fn on() -> bool {
    crate::toggled!("VAEL_DROP_WHY")
}

static COUNTS: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
static FRAMES: AtomicU64 = AtomicU64::new(0);

pub(crate) fn presented() {
    if on() {
        FRAMES.fetch_add(1, Ordering::Relaxed);
    }
}
static BY: Mutex<Option<HashMap<(u8, String), u64>>> = Mutex::new(None);

pub(crate) fn note(kind: u8, what: Option<String>) {
    if !on() {
        return;
    }
    let kind = kind.min(KINDS as u8 - 1);
    COUNTS[usize::from(kind)].fetch_add(1, Ordering::Relaxed);
    if let Some(what) = what {
        let mut by = BY.lock().unwrap_or_else(|e| e.into_inner());
        *by.get_or_insert_with(HashMap::new).entry((kind, what)).or_default() += 1;
    }
}

pub(crate) fn note_pipeline(this: crate::object::This) {
    if !on() {
        return;
    }
    let (kind, what) = crate::pipeline::drop_cause(this);
    note(kind, what);
}

pub(crate) fn kinds_text(counts: &[u64; KINDS], frames: f64) -> String {
    let parts: Vec<String> = counts
        .iter()
        .enumerate()
        .filter(|(_, n)| **n > 0)
        .map(|(i, n)| format!("{:.1} {}", *n as f64 / frames, TEXT[i]))
        .collect();
    if parts.is_empty() { "none".to_owned() } else { parts.join(", ") }
}

pub(crate) fn top(by: HashMap<(u8, String), u64>, n: usize) -> Vec<(u8, String, u64)> {
    let mut v: Vec<(u8, String, u64)> = by.into_iter().map(|((k, w), c)| (k, w, c)).collect();
    v.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)).then_with(|| a.1.cmp(&b.1)));
    v.truncate(n);
    v
}

pub(crate) fn line() {
    let frames = FRAMES.swap(0, Ordering::Relaxed) as f64;
    if !on() || frames <= 0.0 {
        return;
    }
    let counts: [u64; KINDS] = std::array::from_fn(|i| COUNTS[i].swap(0, Ordering::Relaxed));
    let by = BY.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
    if counts.iter().all(|&n| n == 0) {
        return;
    }
    tracing::info!(
        "draws and dispatches dropped per frame, by why (VAEL_DROP_WHY=0: not counted): {}",
        kinds_text(&counts, frames)
    );
    for (kind, what, n) in top(by, SHOWN) {
        tracing::info!("dropped {:.1}/frame, {}: {what}", n as f64 / frames, TEXT[usize::from(kind)]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_are_told_per_frame_and_only_when_some() {
        let mut counts = [0u64; KINDS];
        assert_eq!(kinds_text(&counts, 5.0), "none");
        counts[usize::from(LEFT_OUT)] = 1500;
        counts[usize::from(BUILDER_OFF)] = 50;
        assert_eq!(
            kinds_text(&counts, 5.0),
            "300.0 left out on purpose, 10.0 a stage of the structure builder, which is off"
        );
    }

    #[test]
    fn the_most_dropped_come_first() {
        let mut by = HashMap::new();
        by.insert((LEFT_OUT, "a".to_owned()), 5);
        by.insert((REFUSED, "b".to_owned()), 9);
        by.insert((NOT_TRANSLATED, "c".to_owned()), 5);
        by.insert((BEING_MADE, "d".to_owned()), 1);
        let t = top(by, 3);
        assert_eq!(
            t,
            vec![(REFUSED, "b".to_owned(), 9), (LEFT_OUT, "a".to_owned(), 5), (NOT_TRANSLATED, "c".to_owned(), 5)]
        );
    }

    #[test]
    fn every_kind_has_its_text() {
        for k in [LEFT_OUT, BEING_MADE, NOT_TRANSLATED, REFUSED, NO_PIPELINE_SET, BUILDER_OFF, NOT_BOUND, NOT_PREPARED, MESH_LEFT_OUT, LOST] {
            assert!(!TEXT[usize::from(k)].is_empty());
        }
    }
}
