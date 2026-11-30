use std::collections::{HashMap, VecDeque};
use std::sync::atomic::Ordering::{AcqRel, Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicU32, AtomicU64, fence};

pub(super) const NONE: u32 = u32::MAX;

pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| parse_on(std::env::var("VAEL_HEAP_REMAP").ok().as_deref()))
}

fn parse_on(value: Option<&str>) -> bool {
    value.is_none_or(|v| v.trim() != "0")
}

pub(crate) fn batch() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| parse_on(std::env::var("VAEL_REMAP_BATCH").ok().as_deref()))
}

pub(crate) static STATS: [std::sync::atomic::AtomicU64; 10] = [const { std::sync::atomic::AtomicU64::new(0) }; 10];
pub(crate) const CONTENDED: usize = 0;
pub(crate) const BATCHES: usize = 2;
pub(crate) const BELOW: usize = 3;
pub(crate) const PAST: usize = 4;
pub(crate) const MADE: usize = 5;
pub(crate) const KEYS_NS: usize = 6;
pub(crate) const ASSIGN_NS: usize = 7;
pub(crate) const MAKE_NS: usize = 8;
pub(crate) const PUBLISH_NS: usize = 9;

pub(crate) const SITES: [&str; 9] = [
    "elsewhere",
    "views the title makes",
    "descriptors the title copies",
    "draws' table entries",
    "table entries shown after a draw",
    "textures ready again",
    "writes before the host heap was made",
    "batches of the heaps' records",
    "the census",
];
pub(crate) const AT_ELSEWHERE: u8 = 0;
pub(crate) const AT_RECORD: u8 = 1;
pub(crate) const AT_COPY: u8 = 2;
pub(crate) const AT_TABLE: u8 = 3;
pub(crate) const AT_AFTER: u8 = 4;
pub(crate) const AT_TEXTURE: u8 = 5;
pub(crate) const AT_PENDING: u8 = 6;
pub(crate) const AT_BATCH: u8 = 7;
pub(crate) const AT_CENSUS: u8 = 8;
pub(crate) static SITE_WAITED: [std::sync::atomic::AtomicU64; 9] = [const { std::sync::atomic::AtomicU64::new(0) }; 9];
pub(crate) static SITE_TAKEN: [std::sync::atomic::AtomicU64; 9] = [const { std::sync::atomic::AtomicU64::new(0) }; 9];
pub(crate) static QUICK: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];
pub(crate) static CHURN: [std::sync::atomic::AtomicU64; 7] = [const { std::sync::atomic::AtomicU64::new(0) }; 7];
pub(crate) const APPEARED: usize = 0;
pub(crate) const CLEARED: usize = 1;
pub(crate) const REPLACED: usize = 2;
pub(crate) const OF_OBJECTS: usize = 3;
pub(crate) const OF_CONSTANTS: usize = 4;
pub(crate) const OF_PLACED: usize = 5;
pub(crate) const BACK_AGAIN: usize = 6;

pub(crate) fn churn(old: u64, new: u64, back: bool) {
    use std::sync::atomic::Ordering::Relaxed;
    let what = match (old, new) {
        (0, 0) => return,
        (0, _) => APPEARED,
        (_, 0) => CLEARED,
        _ => REPLACED,
    };
    CHURN[what].fetch_add(1, Relaxed);
    if new != 0 {
        let kind = match (new >> 32) as u32 >> super::KIND_SHIFT {
            0 => OF_OBJECTS,
            super::CONSTANT => OF_CONSTANTS,
            _ => OF_PLACED,
        };
        CHURN[kind].fetch_add(1, Relaxed);
        if back {
            CHURN[BACK_AGAIN].fetch_add(1, Relaxed);
        }
    }
}

thread_local! {
    static SITE: std::cell::Cell<u8> = const { std::cell::Cell::new(AT_ELSEWHERE) };
    static QUICK_HERE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

pub(crate) struct Site(u8);

impl Drop for Site {
    fn drop(&mut self) {
        SITE.set(self.0);
    }
}

pub(crate) fn at(site: u8) -> Site {
    Site(SITE.replace(site))
}

pub(crate) fn site() -> u8 {
    SITE.get()
}

pub(crate) fn quick_alone() {
    let n = QUICK_HERE.get() + 1;
    if n >= 256 {
        QUICK[0].fetch_add(u64::from(n), std::sync::atomic::Ordering::Relaxed);
        QUICK_HERE.set(0);
    } else {
        QUICK_HERE.set(n);
    }
}

pub(crate) const WAITERS: [&str; 4] = ["vael-list", "vael-submit", "vael-heap-sync", "vael-records"];
pub(crate) static WAITED: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

pub(crate) fn waiter(name: Option<&str>) -> usize {
    name.and_then(|n| WAITERS.iter().position(|w| n.starts_with(w))).unwrap_or(WAITERS.len())
}

pub(crate) fn waited(site: u8, ns: u64) {
    let site = usize::from(site).min(SITES.len() - 1);
    SITE_WAITED[site].fetch_add(ns, std::sync::atomic::Ordering::Relaxed);
    SITE_TAKEN[site].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    WAITED[waiter(std::thread::current().name())].fetch_add(ns, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn line(frames: f64) {
    let s: [f64; 10] = std::array::from_fn(|i| STATS[i].swap(0, std::sync::atomic::Ordering::Relaxed) as f64);
    let w: [f64; 5] = std::array::from_fn(|i| WAITED[i].swap(0, std::sync::atomic::Ordering::Relaxed) as f64 / 1e6 / frames.max(1.0));
    if s[CONTENDED] == 0.0 && s[BATCHES] == 0.0 {
        return;
    }
    let f = frames.max(1.0);
    tracing::info!(
        "heap remap (VAEL_HEAP_REMAP): the pool's lock waited for, per frame, by thread: {:.2} ms the threads that translate lists (VAEL_THIN), {:.2} ms the thread that prepares submissions, {:.2} ms the heaps' records thread, {:.2} ms its helpers, {:.2} ms others (the title's)",
        w[0],
        w[1],
        w[2],
        w[3],
        w[4],
    );
    let mut by_site = String::new();
    for (k, name) in SITES.iter().enumerate() {
        let ms = SITE_WAITED[k].swap(0, std::sync::atomic::Ordering::Relaxed) as f64 / 1e6 / f;
        let n = SITE_TAKEN[k].swap(0, std::sync::atomic::Ordering::Relaxed) as f64 / f;
        if n > 0.0 {
            by_site.push_str(&format!("; {ms:.2} ms in {n:.0} waits, {name}"));
        }
    }
    let quick: [f64; 2] = std::array::from_fn(|i| QUICK[i].swap(0, std::sync::atomic::Ordering::Relaxed) as f64 / f);
    let c: [f64; 7] = std::array::from_fn(|i| CHURN[i].swap(0, std::sync::atomic::Ordering::Relaxed) as f64 / f);
    tracing::info!(
        "heap remap (VAEL_HEAP_REMAP) per frame, the batches' records past the line whose key changed: {:.0} a view where there was none, {:.0} no view where there was one, {:.0} another view; of the new views {:.0} of objects, {:.0} constant buffers, {:.0} placed; {:.0} of them a view the pool still held for another title slot",
        c[APPEARED],
        c[CLEARED],
        c[REPLACED],
        c[OF_OBJECTS],
        c[OF_CONSTANTS],
        c[OF_PLACED],
        c[BACK_AGAIN],
    );
    tracing::info!(
        "heap remap (VAEL_HEAP_REMAP): the pool's lock waited for, per frame, by call{by_site}; records whose slot was read without the lock (unchanged): about {:.0} alone, {:.0} in batches",
        quick[0],
        quick[1],
    );
    tracing::info!(
        "heap remap (VAEL_HEAP_REMAP) per frame: the pool's lock waited for {:.0} times; the heaps' records made in {:.1} batches (VAEL_REMAP_BATCH=0: one at a time): {:.0} below the line, {:.0} past it, {:.0} pool slots made; {:.2} ms reading their keys, {:.2} ms giving them slots, {:.2} ms making, {:.2} ms writing the map",
        s[CONTENDED] / f,
        s[BATCHES] / f,
        s[BELOW] / f,
        s[PAST] / f,
        s[MADE] / f,
        s[KEYS_NS] / 1e6 / f,
        s[ASSIGN_NS] / 1e6 / f,
        s[MAKE_NS] / 1e6 / f,
        s[PUBLISH_NS] / 1e6 / f,
    );
}

pub(crate) fn pool_slots() -> u32 {
    static POOL: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *POOL.get_or_init(|| parse_pool(std::env::var("VAEL_HEAP_POOL").ok().as_deref()))
}

fn parse_pool(value: Option<&str>) -> u32 {
    value.and_then(|v| v.trim().parse().ok()).filter(|&n| n > 0).unwrap_or(1 << 16)
}

struct Entry {
    slot: u32,
    holders: Vec<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Assigned {
    pub slot: u32,
    pub fresh: bool,
    pub moved: bool,
}

pub(super) const PENDING: u64 = u64::MAX;

pub(super) struct Atoms {
    first: u32,
    line: u32,
    slot_of: Vec<AtomicU32>,
    key_of: Vec<AtomicU64>,
    seq: Vec<AtomicU32>,
    key_at: Vec<AtomicU64>,
    rep_of: Vec<AtomicU32>,
    retire_at: Vec<AtomicU64>,
    pend: Vec<AtomicU32>,
}

impl Atoms {
    fn own(&self, slot: u32) -> Option<usize> {
        slot.checked_sub(self.first).map(|k| k as usize).filter(|&k| k < self.key_at.len())
    }

    fn past(&self, title: u32) -> Option<usize> {
        title.checked_sub(self.line).map(|k| k as usize).filter(|&k| k < self.slot_of.len())
    }

    pub(super) fn is_pool(&self, slot: u32) -> bool {
        self.own(slot).is_some()
    }

    pub(super) fn rep(&self, slot: u32) -> Option<u32> {
        self.own(slot).map(|k| self.rep_of[k].load(Acquire)).filter(|&r| r != NONE)
    }

    pub(super) fn holds(&self, slot: u32, key: u64) -> bool {
        self.own(slot).is_none_or(|k| self.key_at[k].load(Acquire) == key)
    }

    pub(super) fn slot_of(&self, title: u32) -> Option<u32> {
        self.past(title).map(|k| self.slot_of[k].load(Acquire)).filter(|&s| s != NONE)
    }

    pub(super) fn key_of(&self, title: u32) -> u64 {
        self.past(title).map_or(0, |k| self.key_of[k].load(Acquire))
    }

    pub(super) fn stable(&self, title: u32) -> Option<(u64, u32)> {
        let k = self.past(title)?;
        let before = self.seq[k].load(Acquire);
        if before & 1 != 0 {
            return None;
        }
        let key = self.key_of[k].load(Relaxed);
        let slot = self.slot_of[k].load(Relaxed);
        fence(Acquire);
        (self.seq[k].load(Relaxed) == before).then_some((key, slot))
    }

    pub(super) fn settle(&self, slot: u32, stamp: u64) {
        if let Some(k) = self.own(slot) {
            self.retire_at[k].fetch_max(stamp, AcqRel);
            self.pend[k].fetch_sub(1, AcqRel);
        }
    }

    fn set(&self, k: usize, key: u64, slot: u32) {
        let s = self.seq[k].load(Relaxed);
        self.seq[k].store(s.wrapping_add(1), Relaxed);
        fence(Release);
        self.key_of[k].store(key, Relaxed);
        self.slot_of[k].store(slot, Relaxed);
        self.seq[k].store(s.wrapping_add(2), Release);
    }
}

pub(super) struct Pool {
    atoms: std::sync::Arc<Atoms>,
    keys: HashMap<u64, Entry, std::hash::BuildHasherDefault<crate::host::AddressHash>>,
    pos_of: Vec<u32>,
    free: Vec<u32>,
    retired: VecDeque<u32>,
    left: Vec<u32>,
    held: u32,
    pub used: u32,
    pub peak: u32,
    pub refused: u64,
    pub shared: u64,
}

impl Pool {
    pub(super) fn new(line: u32, first: u32, slots: u32, title: u32) -> Self {
        let past = title.saturating_sub(line) as usize;
        let n = slots as usize;
        let atoms = Atoms {
            first,
            line,
            slot_of: (0..past).map(|_| AtomicU32::new(NONE)).collect(),
            key_of: (0..past).map(|_| AtomicU64::new(0)).collect(),
            seq: (0..past).map(|_| AtomicU32::new(0)).collect(),
            key_at: (0..n).map(|_| AtomicU64::new(0)).collect(),
            rep_of: (0..n).map(|_| AtomicU32::new(NONE)).collect(),
            retire_at: (0..n).map(|_| AtomicU64::new(0)).collect(),
            pend: (0..n).map(|_| AtomicU32::new(0)).collect(),
        };
        Pool {
            atoms: std::sync::Arc::new(atoms),
            keys: HashMap::default(),
            pos_of: vec![0; past],
            free: (first..first + slots).rev().collect(),
            retired: VecDeque::new(),
            left: Vec::new(),
            held: 0,
            used: 0,
            peak: 0,
            refused: 0,
            shared: 0,
        }
    }

    pub(super) fn atoms(&self) -> std::sync::Arc<Atoms> {
        self.atoms.clone()
    }

    pub(super) fn slots(&self) -> u32 {
        self.atoms.key_at.len() as u32
    }

    pub(super) fn is_pool(&self, slot: u32) -> bool {
        self.atoms.is_pool(slot)
    }

    pub(super) fn rep(&self, slot: u32) -> Option<u32> {
        self.atoms.rep(slot)
    }

    pub(super) fn holds(&self, slot: u32, key: u64) -> bool {
        self.atoms.holds(slot, key)
    }

    pub(super) fn slot_of(&self, title: u32) -> Option<u32> {
        self.atoms.slot_of(title)
    }

    pub(super) fn key_of(&self, title: u32) -> u64 {
        self.atoms.key_of(title)
    }

    pub(super) fn hold(&mut self) {
        self.held += 1;
    }

    pub(super) fn unhold(&mut self) {
        self.held = self.held.saturating_sub(1);
    }

    pub(super) fn has(&self, key: u64) -> bool {
        self.keys.contains_key(&key)
    }

    pub(super) fn take_left(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.left)
    }

    fn release(&mut self, title: u32, key: u64, stamp: u64) {
        let Some(entry) = self.keys.get_mut(&key) else {
            return;
        };
        let line = self.atoms.line;
        let held = title.checked_sub(line).and_then(|k| self.pos_of.get(k as usize)).map(|&at| at as usize);
        let at = held.filter(|&at| entry.holders.get(at) == Some(&title)).or_else(|| entry.holders.iter().position(|&h| h == title));
        if let Some(at) = at {
            entry.holders.swap_remove(at);
            if let Some(&moved) = entry.holders.get(at)
                && let Some(p) = moved.checked_sub(line).and_then(|k| self.pos_of.get_mut(k as usize))
            {
                *p = at as u32;
            }
        }
        let slot = entry.slot;
        let Some(k) = self.atoms.own(slot) else {
            return;
        };
        if stamp == PENDING {
            self.atoms.pend[k].fetch_add(1, AcqRel);
            self.left.push(slot);
        } else {
            self.atoms.retire_at[k].fetch_max(stamp, AcqRel);
        }
        if let Some(&next) = entry.holders.first() {
            self.atoms.rep_of[k].store(next, Release);
            return;
        }
        self.keys.remove(&key);
        self.atoms.rep_of[k].store(NONE, Release);
        self.atoms.key_at[k].store(0, Release);
        self.used -= 1;
        self.retired.push_back(slot);
    }

    fn due(&self, slot: u32, finished: u64) -> bool {
        self.atoms.own(slot).is_some_and(|k| {
            self.atoms.pend[k].load(Acquire) == 0 && self.atoms.retire_at[k].load(Acquire) <= finished
        })
    }

    pub(super) fn assign(&mut self, title: u32, key: u64, stamp: u64, finished: u64) -> Option<Assigned> {
        let k = self.atoms.past(title)?;
        let (old, had) = (self.atoms.key_of[k].load(Relaxed), self.atoms.slot_of[k].load(Relaxed));
        if old == key && (key == 0 || had != NONE) {
            return (had != NONE).then_some(Assigned { slot: had, fresh: false, moved: false });
        }
        if old != 0 && had != NONE {
            self.release(title, old, stamp);
        }
        if key == 0 {
            self.atoms.set(k, 0, NONE);
            return None;
        }
        if let Some(entry) = self.keys.get_mut(&key) {
            self.pos_of[k] = entry.holders.len() as u32;
            entry.holders.push(title);
            let slot = entry.slot;
            self.atoms.set(k, key, slot);
            self.shared += 1;
            return Some(Assigned { slot, fresh: false, moved: had != NONE });
        }
        while self.held == 0 && self.retired.front().is_some_and(|&slot| self.due(slot, finished)) {
            if let Some(slot) = self.retired.pop_front() {
                self.free.push(slot);
            }
        }
        let Some(slot) = self.free.pop() else {
            self.atoms.set(k, key, NONE);
            self.refused += 1;
            return None;
        };
        let at = self.atoms.own(slot)?;
        self.atoms.retire_at[at].store(0, Release);
        self.atoms.key_at[at].store(key, Release);
        self.atoms.rep_of[at].store(title, Release);
        self.pos_of[k] = 0;
        self.keys.insert(key, Entry { slot, holders: vec![title] });
        self.atoms.set(k, key, slot);
        self.used += 1;
        self.peak = self.peak.max(self.used);
        Some(Assigned { slot, fresh: true, moved: had != NONE })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool() -> Pool {
        Pool::new(100, 60, 4, 200)
    }

    #[test]
    fn a_slot_given_up_while_its_title_is_not_yet_shown_another_is_not_used_again() {
        let mut p = Pool::new(100, 60, 1, 200);
        let atoms = p.atoms();
        let a = p.assign(150, 7, 1, 0).unwrap();
        assert_eq!(p.assign(150, 0, PENDING, 9), None);
        assert_eq!(p.take_left(), vec![a.slot]);
        assert_eq!(p.assign(151, 8, 1, 9), None);
        assert_eq!(p.refused, 1);
        atoms.settle(a.slot, 5);
        assert_eq!(p.assign(151, 8, 1, 4), None);
        assert_eq!(p.assign(151, 8, 1, 5).map(|a| a.slot), Some(a.slot));
        assert!(p.take_left().is_empty());
    }

    #[test]
    fn a_shared_slot_waits_for_every_title_that_left_it_to_be_shown_elsewhere() {
        let mut p = Pool::new(100, 60, 1, 200);
        let atoms = p.atoms();
        let a = p.assign(150, 7, 1, 0).unwrap();
        assert_eq!(p.assign(160, 7, 1, 0).map(|b| b.slot), Some(a.slot));
        assert_eq!(p.assign(160, 0, PENDING, 0), None);
        let first = p.take_left();
        assert_eq!(p.assign(150, 0, PENDING, 0), None);
        let second = p.take_left();
        assert_eq!((first.as_slice(), second.as_slice()), ([a.slot].as_slice(), [a.slot].as_slice()));
        atoms.settle(a.slot, 3);
        assert_eq!(p.assign(151, 8, 1, 50), None);
        atoms.settle(a.slot, 9);
        assert_eq!(p.assign(151, 8, 1, 8), None);
        assert_eq!(p.assign(151, 8, 1, 9).map(|b| b.slot), Some(a.slot));
    }

    #[test]
    fn what_is_read_without_the_lock_is_what_the_pool_gave() {
        let mut p = pool();
        let atoms = p.atoms();
        let a = p.assign(150, 7, 1, 0).unwrap();
        let b = p.assign(170, 7, 1, 0).unwrap();
        assert_eq!(atoms.stable(150), Some((7, a.slot)));
        assert_eq!(atoms.stable(170), Some((7, b.slot)));
        assert_eq!(atoms.slot_of(170), Some(a.slot));
        assert_eq!(atoms.rep(a.slot), Some(150));
        assert!(atoms.holds(a.slot, 7));
        assert_eq!(p.assign(150, 0, 2, 0), None);
        assert_eq!(atoms.stable(150), Some((0, NONE)));
        assert_eq!(atoms.rep(a.slot), Some(170));
        assert_eq!(atoms.key_of(150), 0);
        assert_eq!(atoms.stable(99), None);
        assert_eq!(atoms.stable(200), None);
    }

    #[test]
    fn holders_leave_in_any_order_as_the_list_search_had_them() {
        let mut p = Pool::new(100, 60, 4, 200);
        let mut model: Vec<u32> = Vec::new();
        let titles = [150u32, 151, 152, 153, 154, 155, 156];
        let slot = p.assign(150, 7, 1, 0).unwrap().slot;
        model.push(150);
        for &t in &titles[1..] {
            assert_eq!(p.assign(t, 7, 1, 0).map(|a| a.slot), Some(slot));
            model.push(t);
        }
        for &t in &[152u32, 156, 150, 154, 151, 155] {
            let at = model.iter().position(|&h| h == t).unwrap();
            model.swap_remove(at);
            assert_eq!(p.assign(t, 0, 2, 0), None);
            assert_eq!(p.keys[&7].holders, model);
            assert_eq!(p.rep(slot), model.first().copied());
            for &h in &model {
                assert_eq!(p.slot_of(h), Some(slot));
            }
        }
        assert_eq!(p.assign(153, 0, 2, 0), None);
        assert!(!p.has(7));
        assert_eq!(p.used, 0);
    }

    #[test]
    #[ignore]
    fn bench_a_round_of_assigns() {
        let titles = 600_000u32;
        let mut p = Pool::new(0, 1_000_000, 1 << 18, titles);
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let key = |r: u64| {
            let k = r % 1000;
            1 + if k < 500 { k % 8 } else { k }
        };
        for t in 0..titles {
            let r = next();
            let _ = p.assign(t, if r & 1 == 0 { 0 } else { key(r >> 1) }, 0, 0);
        }
        let started = std::time::Instant::now();
        let rounds = 20u32;
        let per = 24_000u32;
        for round in 0..rounds {
            for _ in 0..per {
                let r = next();
                let t = (r % u64::from(titles)) as u32;
                let k = if (r >> 40) & 1 == 0 { 0 } else { key(r >> 41) };
                let _ = p.assign(t, k, u64::from(round), u64::from(round));
            }
        }
        let ns = started.elapsed().as_nanos() as f64 / f64::from(rounds * per);
        let most = p.keys.values().map(|e| e.holders.len()).max().unwrap_or(0);
        eprintln!("{ns:.0} ns an assign; {} keys, the most holders {most}", p.keys.len());
    }

    #[test]
    fn readers_without_the_lock_never_see_a_key_with_another_keys_slot() {
        let pool = std::sync::Arc::new(std::sync::Mutex::new(Pool::new(100, 1000, 6, 140)));
        let atoms = pool.lock().unwrap().atoms();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let readers: Vec<_> = (0..3)
            .map(|_| {
                let (atoms, done) = (atoms.clone(), done.clone());
                std::thread::spawn(move || {
                    let mut seen = std::collections::HashSet::new();
                    while !done.load(Relaxed) {
                        for title in 100..140 {
                            if let Some(pair) = atoms.stable(title) {
                                seen.insert((title, pair));
                            }
                        }
                    }
                    seen
                })
            })
            .collect();
        let mut given = std::collections::HashSet::new();
        for title in 100..140 {
            given.insert((title, (0u64, NONE)));
        }
        for round in 0..20_000u64 {
            let title = 100 + (round * 7 % 40) as u32;
            let key = 1 + round % 9;
            let mut p = pool.lock().unwrap();
            let a = p.assign(title, key, round, round);
            given.insert((title, (key, a.map_or(NONE, |a| a.slot))));
        }
        done.store(true, Relaxed);
        let mut read = 0usize;
        for r in readers {
            for pair in r.join().unwrap() {
                assert!(given.contains(&pair), "{pair:?} was never given");
                read += 1;
            }
        }
        assert!(read > 40);
    }

    #[test]
    fn a_held_pool_uses_no_retired_slot_until_let_go() {
        let mut p = Pool::new(100, 60, 2, 200);
        let a = p.assign(150, 7, 1, 0).unwrap();
        assert_eq!(p.assign(150, 0, 1, 0), None);
        p.hold();
        let b = p.assign(151, 8, 2, 5).unwrap();
        assert_ne!(b.slot, a.slot);
        assert_eq!(p.assign(152, 9, 2, 5), None);
        assert_eq!(p.refused, 1);
        p.unhold();
        let c = p.assign(152, 9, 2, 5).unwrap();
        assert_eq!(c.slot, a.slot);
    }

    #[test]
    fn a_wait_for_the_pool_is_put_to_the_thread_that_waited() {
        assert_eq!(waiter(Some("vael-list-3")), 0);
        assert_eq!(waiter(Some("vael-submit")), 1);
        assert_eq!(waiter(Some("vael-heap-sync")), 2);
        assert_eq!(waiter(Some("vael-records-5")), 3);
        assert_eq!(waiter(Some("vael-relay")), 4);
        assert_eq!(waiter(None), 4);
    }

    #[test]
    fn the_switch_is_on_unless_zero_and_the_pool_has_a_default() {
        assert!(parse_on(None));
        assert!(parse_on(Some("1")));
        assert!(!parse_on(Some("0")));
        assert!(!parse_on(Some(" 0 ")));
        assert_eq!(parse_pool(None), 1 << 16);
        assert_eq!(parse_pool(Some("4096")), 4096);
        assert_eq!(parse_pool(Some("0")), 1 << 16);
    }

    #[test]
    fn identical_records_share_one_slot_and_its_holders_keep_it() {
        let mut p = pool();
        let a = p.assign(150, 7, 1, 0).unwrap();
        assert!(a.fresh);
        let b = p.assign(170, 7, 1, 0).unwrap();
        assert_eq!(b.slot, a.slot);
        assert!(!b.fresh);
        assert_eq!(p.used, 1);
        assert_eq!(p.rep(a.slot), Some(150));
        assert_eq!(p.assign(150, 0, 2, 0), None);
        assert_eq!(p.rep(a.slot), Some(170));
        assert_eq!(p.used, 1);
        assert_eq!(p.slot_of(170), Some(a.slot));
        assert_eq!(p.slot_of(150), None);
    }

    #[test]
    fn a_slot_given_up_is_used_again_only_after_the_work_that_may_read_it() {
        let mut p = pool();
        let a = p.assign(150, 7, 5, 0).unwrap();
        for (title, key) in [(151, 8), (152, 9), (153, 10)] {
            p.assign(title, key, 5, 0).unwrap();
        }
        assert_eq!(p.assign(150, 11, 5, 4), None);
        assert_eq!(p.refused, 1);
        assert_eq!(p.used, 3);
        assert!(!p.holds(a.slot, 7));
        let again = p.assign(150, 11, 6, 5).unwrap();
        assert_eq!(again.slot, a.slot);
        assert!(p.holds(a.slot, 11));
        assert_eq!(p.peak, 4);
    }

    #[test]
    fn a_record_rewritten_in_place_keeps_its_slot() {
        let mut p = pool();
        let a = p.assign(120, 3, 1, 0).unwrap();
        let same = p.assign(120, 3, 2, 0).unwrap();
        assert_eq!(same, Assigned { slot: a.slot, fresh: false, moved: false });
        let moved = p.assign(120, 4, 3, 0).unwrap();
        assert!(moved.moved && moved.fresh);
        assert_ne!(moved.slot, a.slot);
        assert_eq!(p.key_of(120), 4);
    }

    #[test]
    fn slots_below_the_line_and_outside_the_pool_are_not_its() {
        let mut p = pool();
        assert_eq!(p.assign(99, 3, 1, 0), None);
        assert_eq!(p.assign(200, 3, 1, 0), None);
        assert!(!p.is_pool(59));
        assert!(p.is_pool(60) && p.is_pool(63));
        assert!(!p.is_pool(64));
        assert!(p.holds(10, 99));
        assert_eq!(p.slots(), 4);
    }
}
