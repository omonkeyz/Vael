use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

pub(crate) const REFRESHED: usize = 0;
pub(crate) const LANDED: usize = 1;
pub(crate) const TAKEN: usize = 2;
const SHARDS: usize = 16;
const SHOWN: usize = 8;
const EVERY_MS: u64 = 5_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Row {
    pub(crate) start: u64,
    pub(crate) len: u64,
    pub(crate) card: bool,
    pub(crate) window: bool,
    pub(crate) watch: u8,
    pub(crate) times: [u64; 3],
    pub(crate) bytes: [u64; 3],
}

static ROWS: [Mutex<Option<HashMap<u64, Row>>>; SHARDS] = [const { Mutex::new(None) }; SHARDS];
static LAST: AtomicU64 = AtomicU64::new(0);
static FRAME: AtomicU64 = AtomicU64::new(0);
static SEEN: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VAEL_COPY_TALLY").is_none_or(|v| v != "0"))
}

pub(crate) fn note(which: usize, id: u64, start: u64, len: u64, card: bool, window: bool, watch: u8, bytes: u64) {
    if bytes == 0 || !on() {
        return;
    }
    let mut shard = ROWS[(id as usize) % SHARDS].lock().unwrap_or_else(|e| e.into_inner());
    let row = shard.get_or_insert_with(HashMap::new).entry(id).or_insert(Row { start, len, card, window, ..Row::default() });
    row.watch = watch;
    row.times[which] += 1;
    row.bytes[which] += bytes;
}

fn take() -> Vec<Row> {
    let mut all = Vec::new();
    for shard in &ROWS {
        if let Some(map) = shard.lock().unwrap_or_else(|e| e.into_inner()).take() {
            all.extend(map.into_values());
        }
    }
    all
}

pub(crate) fn top(rows: &[Row], which: usize, n: usize) -> Vec<Row> {
    let mut picked: Vec<Row> = rows.iter().copied().filter(|r| r.bytes[which] > 0).collect();
    picked.sort_by(|a, b| b.bytes[which].cmp(&a.bytes[which]).then(a.start.cmp(&b.start)));
    picked.truncate(n);
    picked
}

pub(crate) fn text(rows: &[Row], which: usize, frames: f64) -> String {
    let frames = frames.max(1.0);
    let all: u64 = rows.iter().map(|r| r.bytes[which]).sum();
    let shown = top(rows, which, SHOWN);
    let parts: Vec<String> = shown
        .iter()
        .map(|r| {
            format!(
                "{:#x}+{:.1} MB{}{}{}: {:.1} MB in {:.1}{}",
                r.start,
                r.len as f64 / 1048576.0,
                if r.card { " on the card" } else { "" },
                if r.window { " (a window)" } else { "" },
                match r.watch {
                    1 => ", kernel-watched",
                    2 => ", not watched",
                    3 => ", guarded",
                    _ => "",
                },
                r.bytes[which] as f64 / 1048576.0 / frames,
                r.times[which] as f64 / frames,
                if which == REFRESHED { format!(" ({:.1} MB taken)", r.bytes[TAKEN] as f64 / 1048576.0 / frames) } else { String::new() }
            )
        })
        .collect();
    format!(
        "{:.1} MB per frame in {} copies; the most: {}",
        all as f64 / 1048576.0 / frames,
        rows.iter().filter(|r| r.bytes[which] > 0).count(),
        parts.join(", ")
    )
}

pub(crate) fn line(now_ms: u64) {
    if !on() {
        return;
    }
    let last = LAST.load(Relaxed);
    if now_ms.saturating_sub(last) < EVERY_MS || LAST.compare_exchange(last, now_ms, Relaxed, Relaxed).is_err() {
        return;
    }
    let frame = crate::frame::current();
    let frames = frame.saturating_sub(FRAME.swap(frame, Relaxed)) as f64;
    let rows = take();
    if rows.is_empty() || last == 0 {
        return;
    }
    let [found, made, kept] = [0, 1, 2].map(|i| super::uploads::STATS[i].load(Relaxed));
    let found = found.saturating_sub(SEEN[0].swap(found, Relaxed));
    let made = made.saturating_sub(SEEN[1].swap(made, Relaxed));
    tracing::info!(
        "host copies by what they cost per frame (VAEL_COPY_TALLY=0: not counted): refreshed from title memory (looked at; taken: \
         what differed from the copy, or was copied without a look) {}; landed into title memory from what shaders wrote {}; lists' uploads since the line before {} from the pool, {} made (VAEL_UPLOAD_POOL), {} MB kept",
        text(&rows, REFRESHED, frames),
        text(&rows, LANDED, frames),
        found,
        made,
        kept >> 20
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(start: u64, refreshed: u64, landed: u64) -> Row {
        Row { start, len: 1 << 20, card: false, window: false, watch: 0, times: [1, 1, 0], bytes: [refreshed, landed, 0] }
    }

    #[test]
    fn the_costliest_copies_come_first_for_each_side() {
        let rows = [row(0x1000, 5, 0), row(0x2000, 9, 1), row(0x3000, 1, 7), row(0x4000, 0, 0)];
        let r = top(&rows, REFRESHED, 2);
        assert_eq!(r.iter().map(|r| r.start).collect::<Vec<_>>(), vec![0x2000, 0x1000]);
        let l = top(&rows, LANDED, 8);
        assert_eq!(l.iter().map(|r| r.start).collect::<Vec<_>>(), vec![0x3000, 0x2000]);
    }

    #[test]
    fn notes_add_up_by_copy() {
        note(REFRESHED, 0xfeed_0001, 0x10_0000, 4 << 20, true, false, 0, 3 << 20);
        note(REFRESHED, 0xfeed_0001, 0x10_0000, 4 << 20, true, false, 0, 1 << 20);
        note(LANDED, 0xfeed_0001, 0x10_0000, 4 << 20, true, false, 0, 2 << 20);
        note(LANDED, 0xfeed_0001, 0x10_0000, 4 << 20, true, false, 0, 0);
        note(TAKEN, 0xfeed_0001, 0x10_0000, 4 << 20, true, false, 1, 1 << 20);
        let rows = take();
        let r = rows.iter().find(|r| r.start == 0x10_0000).copied().unwrap();
        assert_eq!(r.times, [2, 1, 1]);
        assert_eq!(r.bytes, [4 << 20, 2 << 20, 1 << 20]);
        let t = text(&[r], REFRESHED, 2.0);
        assert!(t.starts_with("2.0 MB per frame in 1 copies; the most: 0x100000+4.0 MB on the card, kernel-watched: 2.0 MB in 1.0 (0.5 MB taken)"), "{t}");
        let l = text(&[r], LANDED, 2.0);
        assert!(l.ends_with("0x100000+4.0 MB on the card, kernel-watched: 1.0 MB in 0.5"), "{l}");
    }
}
