use std::cell::Cell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) const PIPELINE: usize = 0;
pub(crate) const MEMORY: usize = 1;
pub(crate) const BAKE_LOCK: usize = 2;
pub(crate) const BAKE_SUBMIT: usize = 3;
pub(crate) const BAKE: usize = 4;
pub(crate) const KINDS: usize = 5;

const NAMES: [&str; KINDS] = [
    "waiting for host pipelines being made",
    "waiting for new memory",
    "waiting for another list's decoration bake (its lock)",
    "a bake's own submission, run and waited for",
    "the rest of decoration bakes (textures picked by index uploaded, their sources brought up to date)",
];

thread_local! {
    static ON: Cell<bool> = const { Cell::new(false) };
    static SPENT: Cell<[u64; KINDS]> = const { Cell::new([0; KINDS]) };
}

pub(crate) fn add(kind: usize, us: u64) {
    if ON.get() && kind < KINDS {
        let mut spent = SPENT.get();
        spent[kind] += us;
        SPENT.set(spent);
    }
}

pub(crate) fn spent_now() -> [u64; KINDS] {
    SPENT.get()
}

pub(crate) fn bake_rest(before: [u64; KINDS], total_us: u64) {
    let after = SPENT.get();
    let inside: u64 = after.iter().zip(before).map(|(a, b)| a - b).sum();
    add(BAKE, total_us.saturating_sub(inside));
}

pub(crate) fn begin() {
    SPENT.set([0; KINDS]);
    ON.set(true);
}

#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub(crate) struct Piece {
    pub(crate) us: u64,
    pub(crate) calls: u64,
    pub(crate) frame: u64,
    pub(crate) kind: u32,
    pub(crate) spent: [u64; KINDS],
}

static SLOWEST: Mutex<Piece> = Mutex::new(Piece { us: 0, calls: 0, frame: 0, kind: 0, spent: [0; KINDS] });
static PIECES: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

pub(crate) fn end(us: u64, calls: u64, kind: u32) {
    ON.set(false);
    let piece = Piece { us, calls, frame: crate::frame::current(), kind, spent: SPENT.get() };
    PIECES[0].fetch_add(1, Ordering::Relaxed);
    PIECES[1].fetch_add(us, Ordering::Relaxed);
    let mut slowest = SLOWEST.lock().unwrap_or_else(|e| e.into_inner());
    if us > slowest.us {
        *slowest = piece;
    }
}

pub(crate) fn line() -> Option<String> {
    let piece = std::mem::take(&mut *SLOWEST.lock().unwrap_or_else(|e| e.into_inner()));
    let pieces = PIECES[0].swap(0, Ordering::Relaxed);
    let all_us = PIECES[1].swap(0, Ordering::Relaxed);
    (pieces > 0).then(|| text(&piece, pieces, all_us))
}

pub(crate) fn text(piece: &Piece, pieces: u64, all_us: u64) -> String {
    let ms = |us: u64| us as f64 / 1000.0;
    let parts: Vec<String> = NAMES
        .iter()
        .zip(piece.spent)
        .filter(|&(_, us)| us > 0)
        .map(|(name, us)| format!("{:.1} ms {name}", ms(us)))
        .collect();
    let rest = piece.us.saturating_sub(piece.spent.iter().sum());
    format!(
        "the slowest piece of a list translated by threads of ours in the last second: {:.1} ms, {} calls of a list of kind {}, frame {}; in it {}{:.1} ms translating calls; {} pieces in {:.1} ms on all threads",
        ms(piece.us),
        piece.calls,
        piece.kind,
        piece.frame,
        if parts.is_empty() { String::new() } else { format!("{}, ", parts.join(", ")) },
        ms(rest),
        pieces,
        ms(all_us)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bake_counts_only_what_its_waits_inside_did_not() {
        begin();
        add(PIPELINE, 100);
        let before = spent_now();
        add(MEMORY, 300);
        add(BAKE_LOCK, 50);
        bake_rest(before, 1000);
        assert_eq!(spent_now(), [100, 300, 50, 0, 650]);
        end(5000, 12, 0);
        add(PIPELINE, 7);
        assert_eq!(spent_now(), [100, 300, 50, 0, 650]);
        begin();
        assert_eq!(spent_now(), [0; KINDS]);
        end(10, 1, 0);
    }

    #[test]
    fn the_text_names_each_part_and_the_rest() {
        let piece = Piece { us: 450_000, calls: 900, frame: 6038, kind: 0, spent: [440_000, 2_000, 0, 0, 0] };
        let text = text(&piece, 300, 600_000);
        assert!(text.contains("450.0 ms, 900 calls"));
        assert!(text.contains("440.0 ms waiting for host pipelines being made, 2.0 ms waiting for new memory, 8.0 ms translating calls"));
        assert!(!text.contains("bake"));
    }
}
