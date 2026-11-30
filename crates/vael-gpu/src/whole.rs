use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub(crate) const UPDATE_FREE: usize = 0;
pub(crate) const UNWATCHED: usize = 1;
pub(crate) const TAKE_PLAIN: usize = 2;
pub(crate) const LANDED: usize = 3;
pub(crate) const STALE_NEVER: usize = 4;
pub(crate) const STALE_WRITTEN: usize = 5;
pub(crate) const REASONS: usize = 6;

const NAMES: [&str; REASONS] = ["update_free", "unwatched", "take_plain", "landed_unnoted", "stale_never", "stale_written"];
const SLOTS: usize = 256;
const FREE: u64 = u64::MAX;

struct Slot {
    base: AtomicU64,
    len: AtomicU64,
    bytes: [AtomicU64; REASONS],
}

pub(crate) struct Tally {
    bytes: [AtomicU64; REASONS],
    counts: [AtomicU64; REASONS],
    slots: [Slot; SLOTS],
    unplaced: AtomicU64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Window {
    pub bytes: [u64; REASONS],
    pub counts: [u64; REASONS],
    pub top: Option<(u64, u64, [u64; REASONS])>,
    pub heaps: u64,
    pub unplaced: u64,
}

impl Tally {
    pub(crate) const fn new() -> Tally {
        Tally {
            bytes: [const { AtomicU64::new(0) }; REASONS],
            counts: [const { AtomicU64::new(0) }; REASONS],
            slots: [const { Slot { base: AtomicU64::new(FREE), len: AtomicU64::new(0), bytes: [const { AtomicU64::new(0) }; REASONS] } }; SLOTS],
            unplaced: AtomicU64::new(0),
        }
    }

    pub(crate) fn add(&self, reason: usize, base: u64, len: u64, bytes: u64) {
        if bytes == 0 || reason >= REASONS {
            return;
        }
        self.bytes[reason].fetch_add(bytes, Relaxed);
        self.counts[reason].fetch_add(1, Relaxed);
        let first = (base >> 16).wrapping_mul(0x9E37_79B9_7F4A_7C15) as usize % SLOTS;
        for step in 0..8 {
            let slot = &self.slots[(first + step) % SLOTS];
            let held = slot.base.load(Relaxed);
            let ours = held == base || (held == FREE && slot.base.compare_exchange(FREE, base, Relaxed, Relaxed).map_or_else(|now| now == base, |_| true));
            if ours {
                slot.len.store(len, Relaxed);
                slot.bytes[reason].fetch_add(bytes, Relaxed);
                return;
            }
        }
        self.unplaced.fetch_add(bytes, Relaxed);
    }

    pub(crate) fn take(&self) -> Window {
        let mut window = Window {
            bytes: std::array::from_fn(|i| self.bytes[i].swap(0, Relaxed)),
            counts: std::array::from_fn(|i| self.counts[i].swap(0, Relaxed)),
            unplaced: self.unplaced.swap(0, Relaxed),
            ..Window::default()
        };
        let mut most = (0u64, 0u64);
        for slot in &self.slots {
            let base = slot.base.load(Relaxed);
            if base == FREE {
                continue;
            }
            let bytes: [u64; REASONS] = std::array::from_fn(|i| slot.bytes[i].swap(0, Relaxed));
            let sum: u64 = bytes.iter().sum();
            if sum == 0 {
                continue;
            }
            window.heaps += 1;
            let rank = (copied_of(&bytes), sum);
            if rank > most {
                most = rank;
                window.top = Some((base, slot.len.load(Relaxed), bytes));
            }
        }
        window
    }
}

fn copied_of(bytes: &[u64; REASONS]) -> u64 {
    [UPDATE_FREE, UNWATCHED, TAKE_PLAIN, LANDED].iter().map(|&i| bytes[i]).sum()
}

static TALLY: Tally = Tally::new();

pub(crate) fn add(reason: usize, base: u64, len: u64, bytes: u64) {
    TALLY.add(reason, base, len, bytes);
}

pub(crate) fn format(window: &Window, frames: f64) -> Option<String> {
    let copied = copied_of(&window.bytes);
    let handed: u64 = window.bytes[STALE_NEVER] + window.bytes[STALE_WRITTEN];
    if copied + handed == 0 || frames <= 0.0 {
        return None;
    }
    let mb = |bytes: u64| bytes as f64 / (1 << 20) as f64 / frames;
    let each = |bytes: &[u64; REASONS], counts: Option<&[u64; REASONS]>| {
        (0..REASONS)
            .map(|i| match counts {
                Some(counts) => format!("{} {:.1} MB in {:.0}", NAMES[i], mb(bytes[i]), counts[i] as f64 / frames),
                None => format!("{} {:.1}", NAMES[i], mb(bytes[i])),
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let top = match &window.top {
        Some((base, len, bytes)) => format!(
            "the largest heap {base:#x}+{:.1} MB: {:.1} MB copied whole ({})",
            *len as f64 / (1 << 20) as f64,
            mb(copied_of(bytes)),
            each(bytes, None)
        ),
        None => "no heap named".to_owned(),
    };
    Some(format!(
        "whole-range bytes by reason, per frame: copied whole {:.1} MB, handed on by copy_stale {:.1} MB: {}; {top}; {} heaps, {:.1} MB of heaps not named",
        mb(copied),
        mb(handed),
        each(&window.bytes, Some(&window.counts)),
        window.heaps,
        mb(window.unplaced)
    ))
}

pub(crate) fn line(frames: f64) {
    if let Some(line) = format(&TALLY.take(), frames) {
        tracing::info!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_counters_add_up() {
        let tally = Tally::new();
        let adds = [
            (UPDATE_FREE, 0x2ff0000u64, 174 << 20, 4 << 20),
            (TAKE_PLAIN, 0x2ff0000, 174 << 20, 300 << 20),
            (LANDED, 0x2ff0000, 174 << 20, 100 << 20),
            (UNWATCHED, 0xe_630e_0000, 21 << 20, 39 << 20),
            (UNWATCHED, 0xe_630e_0000, 21 << 20, 1 << 20),
            (STALE_NEVER, 0x2ff0000, 174 << 20, 8 << 20),
            (STALE_WRITTEN, 0x9000_0000, 1 << 20, 2 << 20),
            (TAKE_PLAIN, 0x9000_0000, 1 << 20, 0),
        ];
        for (reason, base, len, bytes) in adds {
            tally.add(reason, base, len, bytes);
        }
        let window = tally.take();
        let given: u64 = adds.iter().map(|a| a.3).sum();
        assert_eq!(window.bytes.iter().sum::<u64>(), given);
        assert_eq!(window.bytes, [4 << 20, 40 << 20, 300 << 20, 100 << 20, 8 << 20, 2 << 20]);
        assert_eq!(window.counts, [1, 2, 1, 1, 1, 1]);
        assert_eq!(window.heaps, 3);
        assert_eq!(window.unplaced, 0);
        let (base, len, bytes) = window.top.unwrap();
        assert_eq!((base, len), (0x2ff0000, 174 << 20));
        assert_eq!(bytes, [4 << 20, 0, 300 << 20, 100 << 20, 8 << 20, 0]);
        assert_eq!(tally.take(), Window::default());
    }

    #[test]
    fn heaps_beyond_the_table_are_still_counted() {
        let tally = Tally::new();
        for heap in 0..2000u64 {
            tally.add(TAKE_PLAIN, heap << 16, 1 << 16, 10);
        }
        let window = tally.take();
        assert_eq!(window.bytes[TAKE_PLAIN], 20_000);
        assert_eq!(window.counts[TAKE_PLAIN], 2000);
        assert!(window.unplaced > 0);
        assert_eq!(window.heaps * 10 + window.unplaced, 20_000);
    }

    #[test]
    fn the_line_is_per_frame() {
        let tally = Tally::new();
        tally.add(TAKE_PLAIN, 0x2ff0000, 174 << 20, 600 << 20);
        tally.add(STALE_NEVER, 0x2ff0000, 174 << 20, 30 << 20);
        let line = format(&tally.take(), 15.0).unwrap();
        for part in ["copied whole 40.0 MB", "handed on by copy_stale 2.0 MB", "take_plain 40.0 MB in 0", "the largest heap 0x2ff0000+174.0 MB: 40.0 MB copied whole (update_free 0.0, unwatched 0.0, take_plain 40.0, landed_unnoted 0.0, stale_never 2.0, stale_written 0.0)", "1 heaps"] {
            assert!(line.contains(part), "{line}");
        }
        assert_eq!(format(&Window::default(), 15.0), None);
    }
}
