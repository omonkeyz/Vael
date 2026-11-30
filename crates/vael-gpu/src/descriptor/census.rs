use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub(super) const PAGE_SLOTS: u32 = 4096;

pub(super) const FINE_SLOTS: u32 = 64;

pub(super) const SIZES: [u32; 4] = [64, 256, 1024, 4096];

const EVERY: Duration = Duration::from_secs(10);

const CHUNK: usize = 1 << 20;

pub(super) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| parse(std::env::var("VAEL_HEAP_CENSUS").ok().as_deref()))
}

fn parse(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim() == "1")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Class {
    Texture,
    Buffer,
    Other,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Tally {
    pub used: u64,
    pub below: [u64; 3],
    pub past: [u64; 3],
    pub highest: Option<u32>,
    pub lowest_past: Option<u32>,
    pub pages: Vec<u32>,
    pub fine: Vec<u32>,
    pub keys: HashMap<u64, u8>,
    pub unread: u64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Shared {
    pub distinct: u64,
    pub distinct_past: u64,
    pub past_also_below: u64,
}

fn slot(class: Class) -> usize {
    match class {
        Class::Texture => 0,
        Class::Buffer => 1,
        Class::Other => 2,
    }
}

impl Tally {
    pub(super) fn add(&mut self, records: &[u8], step: usize, first: u32, kept: u32, tag: u32, kind: &dyn Fn(u32, u32) -> Class) {
        if step < 12 {
            return;
        }
        for (n, record) in records.chunks_exact(step).enumerate() {
            let word = |w: usize| u32::from_le_bytes([record[4 * w], record[4 * w + 1], record[4 * w + 2], record[4 * w + 3]]);
            if word(0) != tag {
                continue;
            }
            let index = first + n as u32;
            self.used += 1;
            let page = (index / PAGE_SLOTS) as usize;
            if self.pages.len() <= page {
                self.pages.resize(page + 1, 0);
            }
            self.pages[page] += 1;
            let fine = (index / FINE_SLOTS) as usize;
            if self.fine.len() <= fine {
                self.fine.resize(fine + 1, 0);
            }
            self.fine[fine] += 1;
            let key = u64::from(word(2)) << 32 | u64::from(word(1));
            *self.keys.entry(key).or_insert(0) |= if index >= kept { 2 } else { 1 };
            self.highest = Some(self.highest.map_or(index, |h| h.max(index)));
            let class = slot(kind(word(1), word(2)));
            if index >= kept {
                self.past[class] += 1;
                self.lowest_past = Some(self.lowest_past.map_or(index, |l| l.min(index)));
            } else {
                self.below[class] += 1;
            }
        }
    }

    pub(super) fn pages_text(&self, from: u32) -> String {
        let mut text = String::new();
        for (page, &n) in self.pages.iter().enumerate().skip((from / PAGE_SLOTS) as usize) {
            if n == 0 {
                continue;
            }
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(&format!("{}:{n}", page as u32 * PAGE_SLOTS));
        }
        text
    }

    pub(super) fn shared(&self) -> Shared {
        let mut s = Shared { distinct: self.keys.len() as u64, ..Shared::default() };
        for &f in self.keys.values() {
            if f & 2 != 0 {
                s.distinct_past += 1;
                if f & 1 != 0 {
                    s.past_also_below += 1;
                }
            }
        }
        s
    }

    pub(super) fn slots_at(&self, size: u32, from: u32) -> u64 {
        let per = (size / FINE_SLOTS).max(1) as usize;
        let first = (from / FINE_SLOTS) as usize;
        let mut pages = std::collections::HashSet::new();
        for (n, &v) in self.fine.iter().enumerate().skip(first) {
            if v != 0 {
                pages.insert(n / per);
            }
        }
        pages.len() as u64 * u64::from(size)
    }

    pub(super) fn occupied_pages(&self) -> (usize, usize) {
        let all = self.pages.iter().filter(|&&n| n > 0).count();
        let full = self.pages.iter().filter(|&&n| n == PAGE_SLOTS).count();
        (all, full)
    }
}

pub(super) fn due(start: u64, now: Instant) -> bool {
    static LAST: Mutex<Option<HashMap<u64, Instant>>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let last = last.get_or_insert_with(HashMap::new);
    match last.get(&start) {
        Some(&at) if now.duration_since(at) < EVERY => false,
        _ => {
            last.insert(start, now);
            true
        }
    }
}

#[cfg(windows)]
pub(super) fn take(start: u64, count: u32, step: u64, kept: u32, tag: u32, kind: &dyn Fn(u32, u32) -> Class) {
    if step < 12 || !due(start, Instant::now()) {
        return;
    }
    let began = Instant::now();
    let mut t = Tally::default();
    let per = (CHUNK as u64 / step).max(1) as u32;
    let mut bytes = Vec::new();
    let mut first = 0u32;
    while first < count {
        let n = per.min(count - first);
        bytes.resize((u64::from(n) * step) as usize, 0);
        let at = start + u64::from(first) * step;
        let got = crate::host::read_there(at as *const u8, &mut bytes);
        t.unread += (bytes.len() - got) as u64;
        t.add(&bytes, step as usize, first, kept, tag, kind);
        first += n;
    }
    let (pages, full) = t.occupied_pages();
    tracing::info!(
        title_slots = count,
        kept,
        used = t.used,
        below_textures = t.below[0],
        below_buffers = t.below[1],
        below_other = t.below[2],
        past_textures = t.past[0],
        past_buffers = t.past[1],
        past_other = t.past[2],
        lowest_past = t.lowest_past.map_or(-1, i64::from),
        highest = t.highest.map_or(-1, i64::from),
        pages_with_views = pages,
        full_pages = full,
        unread_bytes = t.unread,
        ms = began.elapsed().as_millis() as u64,
        "heap census (VAEL_HEAP_CENSUS): title view slots holding a view, below and past the slots the host heap keeps"
    );
    let shared = t.shared();
    let need = |from: u32| SIZES.map(|size| format!("{size}:{}", t.slots_at(size, from))).join(" ");
    tracing::info!(
        kept,
        distinct = shared.distinct,
        distinct_past = shared.distinct_past,
        past_also_below = shared.past_also_below,
        "heap census (VAEL_HEAP_CENSUS): distinct views (record words 1 and 2) among the slots holding one; host slots pages of each size would take (size:slots), all: {}; past the kept slots: {}",
        need(0),
        need(kept)
    );
    tracing::info!(
        kept,
        "heap census (VAEL_HEAP_CENSUS): views per page of {PAGE_SLOTS} slots from the kept slots' page on (first slot:views): {}",
        t.pages_text(kept)
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAG: u32 = 0x4549_5676;

    fn record(step: usize, tag: u32, i: u32, generation: u32) -> Vec<u8> {
        let mut r = vec![0u8; step];
        r[..4].copy_from_slice(&tag.to_le_bytes());
        r[4..8].copy_from_slice(&i.to_le_bytes());
        r[8..12].copy_from_slice(&generation.to_le_bytes());
        r
    }

    #[test]
    fn the_switch_is_off_unless_one() {
        assert!(!parse(None));
        assert!(!parse(Some("0")));
        assert!(!parse(Some("yes")));
        assert!(parse(Some("1")));
        assert!(parse(Some(" 1 ")));
    }

    #[test]
    fn views_are_counted_below_and_past_the_kept_slots() {
        let step = 32;
        let mut bytes = Vec::new();
        bytes.extend(record(step, TAG, 1, 0));
        bytes.extend(record(step, 0, 0, 0));
        bytes.extend(record(step, TAG, 2, 1 << 30));
        bytes.extend(record(step, TAG, 3, 2 << 30));
        bytes.extend(record(step, TAG, 4, 2 << 30));
        let kind = |_: u32, g: u32| match g >> 30 {
            1 => Class::Buffer,
            2 => Class::Texture,
            _ => Class::Other,
        };
        let mut t = Tally::default();
        t.add(&bytes, step, 4094, 4096, TAG, &kind);
        assert_eq!(t.used, 4);
        assert_eq!(t.below, [0, 0, 1]);
        assert_eq!(t.past, [2, 1, 0]);
        assert_eq!(t.lowest_past, Some(4096));
        assert_eq!(t.highest, Some(4098));
        assert_eq!(t.pages, vec![1, 3]);
        assert_eq!(t.pages_text(4096), "4096:3");
        assert_eq!(t.pages_text(0), "0:1 4096:3");
        assert_eq!(t.occupied_pages(), (2, 0));
    }

    #[test]
    fn records_of_other_tags_and_short_steps_are_left_out() {
        let mut t = Tally::default();
        let bytes = record(32, TAG + 1, 0, 0);
        t.add(&bytes, 32, 0, 0, TAG, &|_, _| Class::Other);
        assert_eq!(t, Tally::default());
        let short = [TAG.to_le_bytes(), [0; 4]].concat();
        t.add(&short, 8, 0, 0, TAG, &|_, _| Class::Other);
        assert_eq!(t, Tally::default());
    }

    #[test]
    fn a_full_page_is_told_apart() {
        let step = 16;
        let mut bytes = Vec::new();
        for i in 0..PAGE_SLOTS {
            bytes.extend(record(step, TAG, i, 0));
        }
        let mut t = Tally::default();
        t.add(&bytes, step, 0, PAGE_SLOTS, TAG, &|_, _| Class::Texture);
        assert_eq!(t.occupied_pages(), (1, 1));
        assert_eq!(t.below, [u64::from(PAGE_SLOTS), 0, 0]);
        assert_eq!(t.pages_text(PAGE_SLOTS), "");
    }

    #[test]
    fn each_heap_is_due_once_per_period() {
        let now = Instant::now();
        let start = 0xdead_0000_u64 + now.elapsed().as_nanos() as u64;
        assert!(due(start, now));
        assert!(!due(start, now + Duration::from_secs(1)));
        assert!(due(start + 1, now));
        assert!(due(start, now + EVERY));
    }

    #[test]
    fn the_same_view_in_slots_below_and_past_counts_once() {
        let step = 32;
        let mut bytes = Vec::new();
        bytes.extend(record(step, TAG, 7, 1));
        bytes.extend(record(step, TAG, 8, 1));
        bytes.extend(record(step, TAG, 7, 1));
        bytes.extend(record(step, TAG, 9, 1));
        bytes.extend(record(step, TAG, 9, 1));
        let mut t = Tally::default();
        t.add(&bytes, step, 0, 2, TAG, &|_, _| Class::Texture);
        assert_eq!(t.shared(), Shared { distinct: 3, distinct_past: 2, past_also_below: 1 });
    }

    #[test]
    fn pages_of_each_size_count_where_views_lie() {
        let step = 16;
        let mut t = Tally::default();
        t.add(&record(step, TAG, 1, 1), step, 0, 0, TAG, &|_, _| Class::Buffer);
        t.add(&record(step, TAG, 2, 1), step, 300, 0, TAG, &|_, _| Class::Buffer);
        t.add(&record(step, TAG, 3, 1), step, 5000, 0, TAG, &|_, _| Class::Buffer);
        assert_eq!(t.slots_at(64, 0), 3 * 64);
        assert_eq!(t.slots_at(256, 0), 3 * 256);
        assert_eq!(t.slots_at(1024, 0), 2 * 1024);
        assert_eq!(t.slots_at(4096, 0), 2 * 4096);
        assert_eq!(t.slots_at(64, 4096), 64);
        assert_eq!(t.slots_at(4096, 4096), 4096);
    }
}
