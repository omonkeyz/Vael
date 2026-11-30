#[cfg(windows)]
pub(crate) mod plan;

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub(crate) const DRAWN: u32 = 1;
pub(crate) const COMPUTED: u32 = 1 << 1;
pub(crate) const ELSE: u32 = 1 << 2;
pub(crate) const EVERY: u32 = DRAWN | COMPUTED | ELSE;

const DRAW_STAGES: u32 = 0x2 | 0x4 | 0x8 | 0x10 | 0x20 | 0x40;
const COMPUTE_STAGE: u32 = 0x80;

pub(crate) fn waited_for(sync_before: u32) -> u32 {
    if sync_before & !(DRAW_STAGES | COMPUTE_STAGE) != 0 {
        return EVERY;
    }
    let draws = if sync_before & DRAW_STAGES != 0 { DRAWN } else { 0 };
    let dispatches = if sync_before & COMPUTE_STAGE != 0 { COMPUTED } else { 0 };
    draws | dispatches
}

pub(crate) fn old() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VAEL_WAIT_OLD").ok().as_deref().map(str::trim) == Some("1"))
}

const SYNC_ALL: u32 = 0x1;
const SYNC_DRAW: u32 = 0x2;
const SYNC_DEPTH: u32 = 0x20;
const SYNC_TARGET: u32 = 0x40;
const SYNC_GRAPHICS: u32 = SYNC_ALL | SYNC_DRAW | 0x4 | 0x8 | 0x10 | SYNC_DEPTH | SYNC_TARGET | 0x1000 | 0x2000;

const ACCESS_TARGET: u32 = 0x8;
const ACCESS_UNORDERED: u32 = 0x10;
const ACCESS_DEPTH_WRITE: u32 = 0x20;
const ACCESS_DEPTH_READ: u32 = 0x40;
const ACCESS_SHADER_READ: u32 = 0x80;
const ACCESS_NONE: u32 = 0x8000_0000;

const LAYOUT_TARGET: u32 = 2;
const LAYOUT_DEPTH_WRITE: u32 = 4;
const LAYOUT_DEPTH_READ: u32 = 5;

const GLOBAL: u32 = 0;
const TEXTURE: u32 = 1;

pub(crate) const TARGET: u32 = 1;
pub(crate) const DEPTH: u32 = 1 << 1;
pub(crate) const WIDE: u32 = 1 << 2;
pub(crate) const TARGET_READ: u32 = 1 << 3;
pub(crate) const UAV: u32 = 1 << 4;
pub(crate) const OTHER: u32 = 1 << 5;
pub(crate) const DRAWS: u32 = 1 << 6;
pub(crate) const TEXTURES_ONLY: u32 = 1 << 7;
pub(crate) const MANY: u32 = 1 << 8;

pub(crate) const NAMED: usize = 8;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Wait {
    pub(crate) kinds: u32,
    pub(crate) before: u32,
    pub(crate) named: [u64; NAMED],
    pub(crate) count: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Barrier {
    pub(crate) kind: u32,
    pub(crate) sync: [u32; 2],
    pub(crate) access: [u32; 2],
    pub(crate) layout: [u32; 2],
    pub(crate) flags: u32,
}

fn only(x: u32, allowed: u32) -> bool {
    x != 0 && x & !allowed == 0
}

pub(crate) fn class(b: &Barrier) -> u32 {
    let [sync_before, sync_after] = b.sync;
    let [before, after] = b.access;
    let [layout_before, layout_after] = b.layout;
    if sync_before == 0 || before == ACCESS_NONE || after == ACCESS_NONE || before == 0 || after == 0 {
        return OTHER;
    }
    let same_layout = b.kind == TEXTURE && b.flags == 0 && layout_before == layout_after;
    let targets = only(before, ACCESS_TARGET) && only(after, ACCESS_TARGET);
    let depths = only(before, ACCESS_DEPTH_WRITE | ACCESS_DEPTH_READ) && only(after, ACCESS_DEPTH_WRITE | ACCESS_DEPTH_READ);
    if targets && (b.kind == GLOBAL || (same_layout && layout_before == LAYOUT_TARGET)) {
        return if only(sync_before, SYNC_TARGET) && only(sync_after, SYNC_TARGET) { TARGET } else { WIDE };
    }
    if depths && same_layout && matches!(layout_before, LAYOUT_DEPTH_WRITE | LAYOUT_DEPTH_READ) {
        return if only(sync_before, SYNC_DEPTH) && only(sync_after, SYNC_DEPTH) { DEPTH } else { WIDE };
    }
    if before & (ACCESS_TARGET | ACCESS_DEPTH_WRITE) != 0 && after & ACCESS_SHADER_READ != 0 {
        return TARGET_READ;
    }
    if before & ACCESS_UNORDERED != 0 {
        return UAV;
    }
    OTHER
}

pub(crate) fn wait_of(barriers: impl IntoIterator<Item = (Barrier, u64)>) -> Wait {
    let mut w = Wait { kinds: TEXTURES_ONLY, ..Wait::default() };
    let (mut before, mut after, mut any) = (0, 0, false);
    for (b, resource) in barriers {
        any = true;
        w.kinds |= class(&b);
        before |= b.sync[0];
        after |= b.sync[1];
        if b.kind != TEXTURE {
            w.kinds &= !TEXTURES_ONLY;
        } else if w.count < NAMED {
            w.named[w.count] = resource;
            w.count += 1;
        } else {
            w.kinds |= MANY;
        }
    }
    if !any {
        return Wait { kinds: OTHER, before: SYNC_ALL, ..Wait::default() };
    }
    w.before = before;
    if before & SYNC_GRAPHICS != 0 && after & SYNC_GRAPHICS != 0 {
        w.kinds |= DRAWS;
    }
    w
}

pub(crate) fn classes(wait: Option<Wait>) -> u32 {
    wait.map_or(EVERY, |w| waited_for(w.before))
}

pub(crate) fn ordered_by_raster(kinds: u32) -> bool {
    kinds & (WIDE | TARGET_READ | UAV | OTHER) == 0 && kinds & (TARGET | DEPTH) != 0
}

fn plausible(at: u64) -> bool {
    at >= 0x1_0000 && at < 0x8000_0000_0000 && at % 8 == 0
}

pub(crate) unsafe fn read(count: u32, groups: *const u8) -> Option<Wait> {
    const MOST_GROUPS: u32 = 64;
    const MOST_BARRIERS: u32 = 1024;
    const GROUP: usize = 16;
    const STRIDES: [usize; 3] = [16, 64, 40];
    if groups.is_null() || !plausible(groups as u64) || count == 0 || count > MOST_GROUPS {
        return None;
    }
    let mut parts = Vec::new();
    for g in 0..count as usize {
        let at = unsafe { groups.add(g * GROUP) };
        let kind = unsafe { at.cast::<u32>().read_unaligned() };
        let n = unsafe { at.add(4).cast::<u32>().read_unaligned() };
        let items = unsafe { at.add(8).cast::<u64>().read_unaligned() };
        if kind > 2 || n > MOST_BARRIERS || (n > 0 && !plausible(items)) {
            return None;
        }
        for i in 0..n as usize {
            let b = (items as usize + i * STRIDES[kind as usize]) as *const u8;
            let word = |k: usize| unsafe { b.add(4 * k).cast::<u32>().read_unaligned() };
            let (layout, resource, flags) = if kind == TEXTURE {
                ([word(4), word(5)], unsafe { b.add(24).cast::<u64>().read_unaligned() }, word(14))
            } else {
                ([0, 0], 0, 0)
            };
            parts.push((Barrier { kind, sync: [word(0), word(1)], access: [word(2), word(3)], layout, flags }, resource));
        }
    }
    Some(wait_of(parts))
}

pub(crate) fn pack(wait: Option<Wait>) -> Vec<u64> {
    match wait {
        None => vec![0],
        Some(w) => {
            let mut words = vec![u64::from(w.kinds) | (w.count as u64) << 32 | 1 << 63, u64::from(w.before)];
            words.extend_from_slice(&w.named[..w.count]);
            words
        }
    }
}

pub(crate) fn unpack(words: &[u64]) -> Option<Wait> {
    let head = *words.first()?;
    if head >> 63 == 0 {
        return None;
    }
    let before = *words.get(1)? as u32;
    let count = ((head >> 32) as usize & 0xff).min(NAMED).min(words.len() - 2);
    let mut w = Wait { kinds: head as u32, before, count, ..Wait::default() };
    w.named[..count].copy_from_slice(&words[2..2 + count]);
    Some(w)
}


pub(crate) const READ: u8 = 1;
pub(crate) const WRITE: u8 = 2;
pub(crate) const RASTER: u8 = 4;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Access {
    pub(crate) ranges: Vec<(u64, u64, u8)>,
    pub(crate) unknown_read: bool,
    pub(crate) unknown_write: bool,
    pub(crate) atomics: bool,
    pub(crate) unplanned: bool,
}

impl Access {
    pub(crate) fn add(&mut self, start: u64, len: u64, kind: u8) {
        if len == 0 {
            return;
        }
        let end = start.saturating_add(len);
        if !self.ranges.contains(&(start, end, kind)) {
            self.ranges.push((start, end, kind));
        }
    }

    fn touches(&self) -> bool {
        !self.ranges.is_empty() || self.unknown_read || self.unknown_write
    }

    fn writes(&self) -> bool {
        self.unknown_write || self.ranges.iter().any(|r| r.2 != READ)
    }
}

#[derive(Default)]
struct Spans(BTreeMap<u64, u64>);

impl Spans {
    fn add(&mut self, start: u64, end: u64) {
        let (mut start, mut end) = (start, end);
        let joined: Vec<(u64, u64)> = self.0.range(..=end).rev().take_while(|&(_, &e)| e >= start).map(|(&s, &e)| (s, e)).collect();
        for (s, e) in joined {
            self.0.remove(&s);
            start = start.min(s);
            end = end.max(e);
        }
        self.0.insert(start, end);
    }

    fn hits(&self, start: u64, end: u64) -> bool {
        self.0.range(..end).next_back().is_some_and(|(_, &e)| e > start)
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn len(&self) -> usize {
        self.0.len()
    }
}

const MOST_SPANS: usize = 4096;

const WILD_START: u8 = 1;
const WILD_CALL: u8 = 2;
const WILD_UNRESOLVED: u8 = 3;
const WILD_OVERFLOW: u8 = 4;

struct Inner {
    ran: u32,
    wild: u8,
    owed: u32,
    reads: Spans,
    writes: Spans,
    raster: Vec<(u64, u64)>,
    unknown_read: bool,
    unknown_write: bool,
    atomics: bool,
}

impl Default for Inner {
    fn default() -> Self {
        Inner {
            ran: EVERY,
            wild: WILD_START,
            owed: 0,
            reads: Spans::default(),
            writes: Spans::default(),
            raster: Vec::new(),
            unknown_read: false,
            unknown_write: false,
            atomics: false,
        }
    }
}

impl Inner {
    fn known_empty(ran: u32) -> Inner {
        Inner { ran, wild: 0, ..Inner::default() }
    }

    fn touched(&self) -> bool {
        !self.reads.is_empty() || !self.writes.is_empty() || !self.raster.is_empty() || self.unknown_read || self.unknown_write
    }

    fn written(&self) -> bool {
        !self.writes.is_empty() || !self.raster.is_empty() || self.unknown_write
    }

    fn take(&mut self, a: Option<&Access>) {
        let Some(a) = a.filter(|a| !a.unplanned) else {
            self.wild = WILD_UNRESOLVED;
            return;
        };
        if self.wild != 0 {
            return;
        }
        self.unknown_read |= a.unknown_read;
        self.unknown_write |= a.unknown_write;
        self.atomics |= a.atomics;
        for &(s, e, k) in &a.ranges {
            match k {
                READ => self.reads.add(s, e),
                WRITE => self.writes.add(s, e),
                _ => {
                    if !self.raster.contains(&(s, e)) {
                        self.raster.push((s, e));
                    }
                }
            }
        }
        if self.reads.len() + self.writes.len() + self.raster.len() > MOST_SPANS {
            let ran = self.ran;
            *self = Inner { ran, wild: WILD_OVERFLOW, ..Inner::default() };
        }
    }

    fn ranges_hit(&self, a: &Access) -> Option<usize> {
        let raster_hit = |s: u64, e: u64, exact_ok: bool| self.raster.iter().any(|&(rs, re)| rs < e && s < re && !(exact_ok && rs == s && re == e));
        for &(s, e, k) in &a.ranges {
            match k {
                READ => {
                    if self.writes.hits(s, e) {
                        return Some(R_OVERLAP);
                    }
                    if raster_hit(s, e, false) {
                        return Some(R_FEEDBACK);
                    }
                }
                WRITE => {
                    if self.writes.hits(s, e) || self.reads.hits(s, e) {
                        return Some(R_OVERLAP);
                    }
                    if raster_hit(s, e, false) {
                        return Some(R_FEEDBACK);
                    }
                }
                _ => {
                    if self.writes.hits(s, e) || self.reads.hits(s, e) || raster_hit(s, e, true) {
                        return Some(R_FEEDBACK);
                    }
                }
            }
        }
        None
    }

    fn conflict(&self, a: &Access, atomics_count: bool) -> Option<usize> {
        if a.unplanned {
            return Some(R_UNPLANNED);
        }
        if !self.touched() || !a.touches() {
            return None;
        }
        if a.unknown_write || self.unknown_write {
            return Some(R_UNKNOWN_WRITE);
        }
        if atomics_count && (a.atomics || self.atomics) {
            return Some(if self.conflict(a, false).is_none() { R_ATOMICS_ONLY } else { R_ATOMICS });
        }
        if a.unknown_read && self.written() {
            return Some(if self.writes.is_empty() { R_UNKNOWN_READ_RASTER_ONLY } else { R_UNKNOWN_READ });
        }
        if self.unknown_read && a.writes() {
            return Some(R_UNKNOWN_READ);
        }
        self.ranges_hit(a)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Done {
    Omitted,
    Idle { ran: u32, classes: u32 },
    Deferred,
    Kept,
}

pub(crate) struct Region(Mutex<Inner>, std::sync::atomic::AtomicU32);

impl Default for Region {
    fn default() -> Self {
        Region(Mutex::new(Inner::default()), std::sync::atomic::AtomicU32::new(EVERY))
    }
}

pub(crate) fn groups_narrow() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VAEL_BARRIER_GROUPS_NARROW").ok().as_deref().map(str::trim) == Some("1");
        if on {
            tracing::info!("a title wait kept waits for the stages that ran since the last wait (draws, dispatches), not for every stage, when nothing else ran (VAEL_BARRIER_GROUPS_NARROW=1)");
        }
        on
    })
}

pub(crate) const STAGE_ALL: u32 = 0x1;
pub(crate) const STAGE_DRAW: u32 = 0x2;
pub(crate) const STAGE_COMPUTE: u32 = 0x80;

pub(crate) fn drain_stages(ran: u32, compute_list: bool) -> u32 {
    if ran == 0 || ran & !(DRAWN | COMPUTED) != 0 || (compute_list && ran & DRAWN != 0) {
        return STAGE_ALL;
    }
    (if ran & DRAWN != 0 { STAGE_DRAW } else { 0 }) | (if ran & COMPUTED != 0 { STAGE_COMPUTE } else { 0 })
}

fn add(at: usize, n: u64) {
    COUNTS[at].fetch_add(n, Relaxed);
}

impl Region {
    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn fresh(&self) {
        *self.inner() = Inner::default();
        self.1.store(EVERY, Relaxed);
    }

    fn note(&self, ran: u32) {
        self.1.store(ran, Relaxed);
    }

    pub(crate) fn drained(&self) -> u32 {
        self.1.swap(EVERY, Relaxed)
    }

    fn settle(r: &mut Inner, reason: usize) -> bool {
        if r.owed == 0 {
            return false;
        }
        add(NO_HAZARD, u64::from(r.owed - 1));
        add(MOVED, 1);
        add(reason, 1);
        r.owed = 0;
        true
    }

    pub(crate) fn call(&self, classes: u32) -> bool {
        if classes & !DRAWN == 0 {
            self.inner().ran |= classes;
            return false;
        }
        let mut r = self.inner();
        let owe = Self::settle(&mut r, R_CALL);
        if owe {
            self.note(r.ran);
        }
        let ran = if owe { classes & EVERY } else { r.ran | (classes & EVERY) };
        *r = Inner { ran, wild: WILD_CALL, ..Inner::default() };
        owe
    }

    pub(crate) fn op(&self, access: Option<&Access>) -> bool {
        let mut r = self.inner();
        r.ran |= DRAWN;
        if r.owed > 0 {
            let reason = match access {
                None => Some(R_UNRESOLVED),
                Some(a) => r.conflict(a, true),
            };
            if let Some(reason) = reason {
                Self::settle(&mut r, reason);
                self.note(r.ran);
                *r = Inner::known_empty(DRAWN);
                r.take(access);
                return true;
            }
        }
        r.take(access);
        false
    }

    pub(crate) fn close(&self) -> bool {
        let mut r = self.inner();
        let owe = Self::settle(&mut r, R_END);
        if owe {
            self.note(r.ran);
        }
        owe
    }

    pub(crate) fn wait(&self, old: bool, wait: Option<Wait>) -> Done {
        add(TOTAL, 1);
        let mut r = self.inner();
        if old {
            add(KEPT_NOW, 1);
            self.note(EVERY);
            *r = Inner::known_empty(0);
            return Done::Kept;
        }
        if wait.is_some_and(|w| ordered_by_raster(w.kinds)) {
            add(OMITTED, 1);
            return Done::Omitted;
        }
        let classes = classes(wait);
        if r.ran & classes == 0 {
            add(if r.ran == 0 { IDLE_NOTHING } else if classes == 0 { IDLE_NO_STAGE } else { IDLE_OTHER }, 1);
            return Done::Idle { ran: r.ran, classes };
        }
        if wait.is_some() && r.wild == 0 && r.ran == DRAWN {
            r.owed += 1;
            add(DEFERRED, 1);
            return Done::Deferred;
        }
        add(NO_HAZARD, u64::from(r.owed));
        add(KEPT_NOW, 1);
        add(
            if wait.is_none() {
                K_UNREAD
            } else {
                match r.wild {
                    WILD_START => K_START,
                    WILD_CALL => K_CALL,
                    WILD_UNRESOLVED => K_UNRESOLVED,
                    WILD_OVERFLOW => K_OVERFLOW,
                    _ => K_OTHER_STAGES,
                }
            },
            1,
        );
        self.note(r.ran);
        *r = Inner::known_empty(0);
        Done::Kept
    }

    #[cfg(test)]
    fn owed(&self) -> u32 {
        self.inner().owed
    }
}

const TOTAL: usize = 0;
const OMITTED: usize = 1;
const IDLE_NOTHING: usize = 2;
const IDLE_NO_STAGE: usize = 3;
const IDLE_OTHER: usize = 4;
const DEFERRED: usize = 5;
const NO_HAZARD: usize = 6;
const KEPT_NOW: usize = 7;
const K_START: usize = 8;
const K_CALL: usize = 9;
const K_UNRESOLVED: usize = 10;
const K_OVERFLOW: usize = 11;
const K_OTHER_STAGES: usize = 12;
const K_UNREAD: usize = 13;
const MOVED: usize = 14;
const R_UNRESOLVED: usize = 15;
const R_UNPLANNED: usize = 16;
const R_UNKNOWN_WRITE: usize = 17;
const R_ATOMICS: usize = 18;
const R_ATOMICS_ONLY: usize = 19;
const R_UNKNOWN_READ: usize = 20;
const R_UNKNOWN_READ_RASTER_ONLY: usize = 21;
const R_OVERLAP: usize = 22;
const R_FEEDBACK: usize = 23;
const R_CALL: usize = 24;
const R_END: usize = 25;
const COUNTED: usize = 26;
static COUNTS: [AtomicU64; COUNTED] = [const { AtomicU64::new(0) }; COUNTED];

pub(crate) fn line(frames: f64) -> Option<String> {
    let n = COUNTS.each_ref().map(|c| c.swap(0, Relaxed) as f64 / frames.max(1.0));
    (n[TOTAL] > 0.0).then(|| text(n))
}

fn text(n: [f64; COUNTED]) -> String {
    format!(
        "title waits per frame (VAEL_WAIT_OLD=1: each a wait on every shader write, as before): {:.1}; left out: {:.1} ordered by the raster, {:.1} for no hazard (no later draw up to the next drain reads or writes what the draws since the last drain wrote, nor writes what they read), idle stages {:.1} nothing recorded, {:.1} waiting for no stage, {:.1} only other stages run; {:.1} kept where the title waits: {:.1} first in their host list, {:.1} after a call of another kind, {:.1} after a draw whose accesses are not resolved, {:.1} after too many ranges, {:.1} after other stages than draws, {:.1} not read; {:.1} held to the next draw, {:.1} kept later: {:.1} before a draw not resolved, {:.1} its programs not looked at yet, {:.1} an unknown write (an address, counter or heap store) on either side, {:.1} atomics on either side (of which {:.1} with no other hazard), {:.1} a read from the heap by an index or by address after writes (of which {:.1} after target and depth writes only), {:.1} a resolved range read or written on both sides, {:.1} a target or depth feedback, {:.1} before a call of another kind (copies, dispatches, indirect executions), {:.1} at the list's end",
        n[TOTAL],
        n[OMITTED],
        n[NO_HAZARD],
        n[IDLE_NOTHING],
        n[IDLE_NO_STAGE],
        n[IDLE_OTHER],
        n[KEPT_NOW],
        n[K_START],
        n[K_CALL],
        n[K_UNRESOLVED],
        n[K_OVERFLOW],
        n[K_OTHER_STAGES],
        n[K_UNREAD],
        n[DEFERRED],
        n[MOVED],
        n[R_UNRESOLVED],
        n[R_UNPLANNED],
        n[R_UNKNOWN_WRITE],
        n[R_ATOMICS] + n[R_ATOMICS_ONLY],
        n[R_ATOMICS_ONLY],
        n[R_UNKNOWN_READ] + n[R_UNKNOWN_READ_RASTER_ONLY],
        n[R_UNKNOWN_READ_RASTER_ONLY],
        n[R_OVERLAP],
        n[R_FEEDBACK],
        n[R_CALL],
        n[R_END]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texture(sync: [u32; 2], access: [u32; 2], layout: [u32; 2]) -> Barrier {
        Barrier { kind: TEXTURE, sync, access, layout, flags: 0 }
    }

    #[test]
    fn each_stage_the_header_names_is_waited_for_with_the_work_that_runs_on_it() {
        for bit in [0x2, 0x4, 0x8, 0x10, 0x20, 0x40] {
            assert_eq!(waited_for(bit), DRAWN, "{bit:#x}");
        }
        assert_eq!(waited_for(0x80), COMPUTED);
        for bit in [0x1, 0x100, 0x200, 0x400, 0x800, 0x1000, 0x2000, 0x4000, 0x8000, 0x10_0000, 0x20_0000, 0x40_0000, 0x80_0000, 0x100_0000, 0x8000_0000, 0x1_0000, 0x2_0000, 0x200_0000] {
            assert_eq!(waited_for(bit), EVERY, "{bit:#x}");
        }
        assert_eq!(waited_for(0), 0);
        assert_eq!(waited_for(0x10 | 0x80), DRAWN | COMPUTED);
        assert_eq!(classes(None), EVERY);
    }


    #[test]
    fn target_before_target_in_one_layout_on_the_target_stage_is_ordered_by_the_raster() {
        let b = texture([SYNC_TARGET, SYNC_TARGET], [ACCESS_TARGET, ACCESS_TARGET], [LAYOUT_TARGET, LAYOUT_TARGET]);
        assert_eq!(class(&b), TARGET);
        let w = wait_of([(b, 0x1000)]);
        assert!(ordered_by_raster(w.kinds));
        assert_eq!(w.kinds & DRAWS, DRAWS);
        let g = Barrier { kind: GLOBAL, ..b };
        assert_eq!(class(&g), TARGET);
    }

    #[test]
    fn depth_before_depth_in_one_layout_is_ordered_by_the_raster() {
        let b = texture([SYNC_DEPTH, SYNC_DEPTH], [ACCESS_DEPTH_WRITE, ACCESS_DEPTH_WRITE | ACCESS_DEPTH_READ], [LAYOUT_DEPTH_WRITE; 2]);
        assert_eq!(class(&b), DEPTH);
        let t = texture([SYNC_TARGET, SYNC_TARGET], [ACCESS_TARGET, ACCESS_TARGET], [LAYOUT_TARGET, LAYOUT_TARGET]);
        assert!(ordered_by_raster(wait_of([(b, 1), (t, 2)]).kinds));
    }

    #[test]
    fn wider_stages_a_layout_change_a_discard_or_a_shader_read_keep_the_wait() {
        let wide = texture([SYNC_TARGET | 0x10, SYNC_TARGET], [ACCESS_TARGET, ACCESS_TARGET], [LAYOUT_TARGET; 2]);
        assert_eq!(class(&wide), WIDE);
        let all = texture([SYNC_ALL, SYNC_ALL], [ACCESS_TARGET, ACCESS_TARGET], [LAYOUT_TARGET; 2]);
        assert_eq!(class(&all), WIDE);
        let read = texture([SYNC_TARGET, 0x10], [ACCESS_TARGET, ACCESS_SHADER_READ], [LAYOUT_TARGET, 6]);
        assert_eq!(class(&read), TARGET_READ);
        let both = texture([SYNC_TARGET, SYNC_TARGET | 0x10], [ACCESS_TARGET, ACCESS_TARGET | ACCESS_SHADER_READ], [LAYOUT_TARGET; 2]);
        assert_eq!(class(&both), TARGET_READ);
        let discard = Barrier { flags: 1, ..texture([SYNC_TARGET; 2], [ACCESS_TARGET; 2], [LAYOUT_TARGET; 2]) };
        assert_eq!(class(&discard), OTHER);
        let moved = texture([SYNC_TARGET; 2], [ACCESS_TARGET; 2], [3, LAYOUT_TARGET]);
        assert_eq!(class(&moved), OTHER);
        let shader = texture([0x10, 0x10], [ACCESS_UNORDERED, ACCESS_UNORDERED], [3, 3]);
        assert_eq!(class(&shader), UAV);
        let nothing = texture([0, SYNC_TARGET], [ACCESS_NONE, ACCESS_TARGET], [0xffff_ffff, LAYOUT_TARGET]);
        assert_eq!(class(&nothing), OTHER);
        let common = texture([SYNC_TARGET; 2], [0, ACCESS_TARGET], [LAYOUT_TARGET; 2]);
        assert_eq!(class(&common), OTHER);
        let buffer = Barrier { kind: 2, ..texture([SYNC_TARGET; 2], [ACCESS_TARGET; 2], [0, 0]) };
        assert_eq!(class(&buffer), OTHER);
        let ordered = texture([SYNC_TARGET; 2], [ACCESS_TARGET; 2], [LAYOUT_TARGET; 2]);
        for kept in [wide, read, discard, moved, shader, nothing, buffer] {
            assert!(!ordered_by_raster(wait_of([(ordered, 1), (kept, 2)]).kinds), "{kept:?}");
        }
        assert!(!ordered_by_raster(wait_of(std::iter::empty()).kinds));
    }

    #[cfg(windows)]
    #[test]
    fn the_numbers_are_the_host_headers() {
        use windows::Win32::Graphics::Direct3D12::*;
        assert_eq!(size_of::<D3D12_BARRIER_GROUP>(), 16);
        assert_eq!(size_of::<D3D12_GLOBAL_BARRIER>(), 16);
        assert_eq!(size_of::<D3D12_TEXTURE_BARRIER>(), 64);
        assert_eq!(size_of::<D3D12_BUFFER_BARRIER>(), 40);
        assert_eq!(std::mem::offset_of!(D3D12_TEXTURE_BARRIER, pResource), 24);
        assert_eq!(std::mem::offset_of!(D3D12_TEXTURE_BARRIER, Flags), 56);
        assert_eq!(D3D12_BARRIER_SYNC_ALL.0 as u32, SYNC_ALL);
        assert_eq!(D3D12_BARRIER_SYNC_DRAW.0 as u32, SYNC_DRAW);
        assert_eq!(D3D12_BARRIER_SYNC_DEPTH_STENCIL.0 as u32, SYNC_DEPTH);
        assert_eq!(D3D12_BARRIER_SYNC_RENDER_TARGET.0 as u32, SYNC_TARGET);
        assert_eq!(D3D12_BARRIER_SYNC_PIXEL_SHADING.0 as u32, 0x10);
        assert_eq!(D3D12_BARRIER_SYNC_ALL_SHADING.0 as u32, 0x1000);
        assert_eq!(D3D12_BARRIER_ACCESS_RENDER_TARGET.0 as u32, ACCESS_TARGET);
        assert_eq!(D3D12_BARRIER_ACCESS_UNORDERED_ACCESS.0 as u32, ACCESS_UNORDERED);
        assert_eq!(D3D12_BARRIER_ACCESS_DEPTH_STENCIL_WRITE.0 as u32, ACCESS_DEPTH_WRITE);
        assert_eq!(D3D12_BARRIER_ACCESS_DEPTH_STENCIL_READ.0 as u32, ACCESS_DEPTH_READ);
        assert_eq!(D3D12_BARRIER_ACCESS_SHADER_RESOURCE.0 as u32, ACCESS_SHADER_READ);
        assert_eq!(D3D12_BARRIER_ACCESS_NO_ACCESS.0 as u32, ACCESS_NONE);
        assert_eq!(D3D12_BARRIER_LAYOUT_RENDER_TARGET.0 as u32, LAYOUT_TARGET);
        assert_eq!(D3D12_BARRIER_LAYOUT_DEPTH_STENCIL_WRITE.0 as u32, LAYOUT_DEPTH_WRITE);
        assert_eq!(D3D12_BARRIER_LAYOUT_DEPTH_STENCIL_READ.0 as u32, LAYOUT_DEPTH_READ);
    }

    #[repr(C, align(8))]
    struct Aligned<T>(T);

    #[test]
    fn groups_are_read_from_memory_and_carried_in_words() {
        let mut target = Aligned([0u32; 16]);
        target.0[..6].copy_from_slice(&[SYNC_TARGET, SYNC_TARGET, ACCESS_TARGET, ACCESS_TARGET, LAYOUT_TARGET, LAYOUT_TARGET]);
        target.0[6] = 0x5000;
        let global = Aligned([0x80u32, 0x80, ACCESS_UNORDERED, ACCESS_UNORDERED]);
        let mut groups = [0u64; 4];
        groups[0] = 1 | 1 << 32;
        groups[1] = target.0.as_ptr() as u64;
        let w = unsafe { read(1, groups.as_ptr().cast()) }.unwrap();
        assert_eq!(w.kinds, TARGET | DRAWS | TEXTURES_ONLY);
        assert_eq!(&w.named[..w.count], &[0x5000]);
        assert_eq!(unpack(&pack(Some(w))), Some(w));
        assert_eq!(unpack(&pack(None)), None);
        groups[2] = 1 << 32;
        groups[3] = global.0.as_ptr() as u64;
        let both = unsafe { read(2, groups.as_ptr().cast()) }.unwrap();
        assert!(!ordered_by_raster(both.kinds));
        assert_eq!(both.kinds & TEXTURES_ONLY, 0);
        groups[0] = 7 | 1 << 32;
        assert_eq!(unsafe { read(2, groups.as_ptr().cast()) }, None);
        assert_eq!(unsafe { read(0, groups.as_ptr().cast()) }, None);
    }


    fn draw(ranges: &[(u64, u64, u8)]) -> Access {
        Access { ranges: ranges.iter().map(|&(s, n, k)| (s, s + n, k)).collect(), ..Access::default() }
    }

    fn pixel() -> Option<Wait> {
        Some(Wait { before: 0x10, ..Wait::default() })
    }

    fn after_draws(region: &Region) {
        assert_eq!(region.wait(false, pixel()), Done::Kept);
        region.call(DRAWN);
        assert!(!region.op(Some(&draw(&[]))));
    }

    #[test]
    fn a_kept_wait_is_narrowed_only_to_the_stages_that_ran_since_the_last() {
        assert_eq!(drain_stages(DRAWN, false), STAGE_DRAW);
        assert_eq!(drain_stages(COMPUTED, false), STAGE_COMPUTE);
        assert_eq!(drain_stages(COMPUTED, true), STAGE_COMPUTE);
        assert_eq!(drain_stages(DRAWN | COMPUTED, false), STAGE_DRAW | STAGE_COMPUTE);
        assert_eq!(drain_stages(DRAWN, true), STAGE_ALL);
        assert_eq!(drain_stages(EVERY, false), STAGE_ALL);
        assert_eq!(drain_stages(ELSE, false), STAGE_ALL);
        assert_eq!(drain_stages(DRAWN | ELSE, false), STAGE_ALL);
        assert_eq!(drain_stages(0, false), STAGE_ALL);
        let r = Region::default();
        assert_eq!(r.drained(), EVERY);
        assert_eq!(r.wait(false, pixel()), Done::Kept);
        assert_eq!(r.drained(), EVERY);
        r.call(DRAWN);
        r.op(Some(&draw(&[(0, 64, WRITE)])));
        assert_eq!(r.wait(false, None), Done::Kept);
        assert_eq!(r.drained(), DRAWN);
        assert_eq!(r.drained(), EVERY);
        r.call(COMPUTED);
        assert_eq!(r.wait(false, Some(Wait { before: 0x80, ..Wait::default() })), Done::Kept);
        assert_eq!(r.drained(), COMPUTED);
        r.call(COMPUTED);
        r.call(DRAWN);
        r.op(None);
        assert_eq!(r.wait(false, None), Done::Kept);
        assert_eq!(r.drained(), DRAWN | COMPUTED);
        r.call(EVERY);
        assert_eq!(r.wait(false, pixel()), Done::Kept);
        assert_eq!(r.drained(), EVERY);
        r.call(DRAWN);
        r.op(Some(&draw(&[(0, 64, WRITE)])));
        assert_eq!(r.wait(true, pixel()), Done::Kept);
        assert_eq!(r.drained(), EVERY);
        r.drained();
        r.op(Some(&draw(&[(0, 64, WRITE)])));
        assert_eq!(r.wait(false, pixel()), Done::Deferred);
        assert!(r.op(Some(&draw(&[(0, 8, READ)]))));
        assert_eq!(r.drained(), DRAWN);
        r.op(Some(&draw(&[(0, 64, WRITE)])));
        assert_eq!(r.wait(false, pixel()), Done::Deferred);
        assert!(r.call(COMPUTED));
        assert_eq!(r.drained(), DRAWN);
        r.call(DRAWN);
        r.op(Some(&draw(&[(0, 64, WRITE)])));
        assert_eq!(r.wait(false, pixel()), Done::Kept);
        r.drained();
        r.op(Some(&draw(&[(0, 64, WRITE)])));
        assert_eq!(r.wait(false, pixel()), Done::Deferred);
        assert!(r.close());
        assert_eq!(r.drained(), DRAWN);
        r.fresh();
        assert_eq!(r.drained(), EVERY);
    }

    #[test]
    fn a_wait_is_left_out_only_when_the_stages_it_waits_for_ran_nothing() {
        let r = Region::default();
        assert_eq!(r.wait(false, pixel()), Done::Kept);
        assert_eq!(r.wait(false, Some(Wait { before: 0x1, ..Wait::default() })), Done::Idle { ran: 0, classes: EVERY });
        r.call(COMPUTED);
        assert_eq!(r.wait(false, pixel()), Done::Idle { ran: COMPUTED, classes: DRAWN });
        assert_eq!(r.wait(false, Some(Wait { before: 0x80, ..Wait::default() })), Done::Kept);
        r.call(DRAWN);
        r.op(Some(&draw(&[(0, 64, WRITE)])));
        assert_eq!(r.wait(false, Some(Wait { before: 0x80, ..Wait::default() })), Done::Idle { ran: DRAWN, classes: COMPUTED });
        assert_eq!(r.wait(true, Some(Wait { before: 0x80, ..Wait::default() })), Done::Kept);
        r.fresh();
        assert_eq!(r.wait(false, Some(Wait { before: 0x40, ..Wait::default() })), Done::Kept);
    }

    #[test]
    fn a_held_wait_is_kept_before_the_first_draw_that_reads_or_writes_what_was_written() {
        let r = Region::default();
        after_draws(&r);
        r.op(Some(&draw(&[(0, 64, WRITE), (1000, 64, READ), (5000, 100, RASTER)])));
        assert_eq!(r.wait(false, pixel()), Done::Deferred);
        assert!(!r.op(Some(&draw(&[(64, 64, WRITE), (1000, 64, READ), (5000, 100, RASTER)]))));
        assert_eq!(r.wait(false, pixel()), Done::Deferred);
        assert_eq!(r.owed(), 2);
        assert!(r.op(Some(&draw(&[(32, 8, READ)]))));
        assert_eq!(r.owed(), 0);
        r.op(Some(&draw(&[(2000, 8, READ)])));
        assert_eq!(r.wait(false, pixel()), Done::Deferred);
        assert!(r.op(Some(&draw(&[(2000, 8, WRITE)]))), "a write after a read");
        assert_eq!(r.wait(false, pixel()), Done::Deferred);
        assert!(r.op(Some(&draw(&[(2000, 8, RASTER)]))), "a target over what was written");
        assert_eq!(r.wait(false, pixel()), Done::Deferred);
        assert!(!r.op(Some(&draw(&[(2000, 8, RASTER)]))), "the same target again");
        assert_eq!(r.wait(false, pixel()), Done::Deferred);
        assert!(r.op(Some(&draw(&[(2004, 8, RASTER)]))), "another target over the same memory");
    }

    #[test]
    fn every_unknown_keeps_a_held_wait() {
        let unknowns = [
            None,
            Some(Access { unplanned: true, ..Access::default() }),
            Some(Access { unknown_write: true, ..Access::default() }),
            Some(Access { unknown_read: true, ..Access::default() }),
            Some(Access { atomics: true, ranges: vec![(900, 908, WRITE)], ..Access::default() }),
        ];
        for a in &unknowns {
            let r = Region::default();
            after_draws(&r);
            r.op(Some(&draw(&[(0, 64, WRITE)])));
            assert_eq!(r.wait(false, pixel()), Done::Deferred);
            assert!(r.op(a.as_ref()), "{a:?}");
        }
        let r = Region::default();
        after_draws(&r);
        r.op(Some(&Access { unknown_read: true, ..Access::default() }));
        assert_eq!(r.wait(false, pixel()), Done::Deferred);
        assert!(r.op(Some(&draw(&[(0, 4, RASTER)]))), "a target after a read from the heap");
    }

    #[test]
    fn a_held_wait_never_passes_a_call_of_another_kind_or_the_list_end() {
        for end in 0..3 {
            let r = Region::default();
            after_draws(&r);
            r.op(Some(&draw(&[(0, 64, WRITE)])));
            assert_eq!(r.wait(false, pixel()), Done::Deferred);
            assert!(!r.call(DRAWN));
            assert!(!r.call(0));
            let owed = match end {
                0 => r.call(COMPUTED),
                1 => r.call(EVERY),
                _ => r.close(),
            };
            assert!(owed);
            assert_eq!(r.owed(), 0);
            assert!(!r.close());
            if end < 2 {
                assert_eq!(r.wait(false, Some(Wait { before: 0x10 | 0x80, ..Wait::default() })), Done::Kept);
            }
        }
        let r = Region::default();
        after_draws(&r);
        assert_eq!(r.wait(false, None), Done::Kept);
    }

    #[derive(Clone, Debug)]
    enum Step {
        Op(Option<Access>),
        Call(u32),
        Wait(Option<Wait>),
    }

    fn hazard(a: &Option<Access>, b: &Option<Access>) -> bool {
        let (Some(a), Some(b)) = (a, b) else { return true };
        if a.unplanned || b.unplanned {
            return true;
        }
        if !a.touches() || !b.touches() {
            return false;
        }
        if a.unknown_write || b.unknown_write {
            return true;
        }
        if (a.atomics || b.atomics) && a.touches() && b.touches() {
            return true;
        }
        if (a.unknown_read && b.writes()) || (b.unknown_read && a.writes()) {
            return true;
        }
        a.ranges.iter().any(|&(s, e, k)| {
            b.ranges.iter().any(|&(t, f, l)| {
                let meet = s < f && t < e;
                meet && !(k == READ && l == READ) && !(k == RASTER && l == RASTER && s == t && e == f)
            })
        })
    }

    #[test]
    fn every_hazard_a_title_wait_orders_has_a_drain_between() {
        const SYNCS: [u32; 8] = [0x10, 0x10, 0x10, 0x2 | 0x40, 0x80, 0x10 | 0x80, 0x1, 0x200];
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let (mut deferred, mut kept, mut saved) = (0u64, 0u64, 0u64);
        for _ in 0..3000 {
            let r = Region::default();
            let mut steps = Vec::new();
            let mut drains = Vec::new();
            for at in 0..120usize {
                let step = match next() % 10 {
                    0..=5 => {
                        let mut a = Access::default();
                        for _ in 0..(next() % 4) {
                            let slot = next() % 8;
                            let kind = [READ, READ, WRITE, RASTER][(next() % 4) as usize];
                            let start = slot * 64 + (next() % 2) * 32;
                            a.add(start, 16 + next() % 32, kind);
                        }
                        match next() % 40 {
                            0 => a.unknown_read = true,
                            1 => a.unknown_write = true,
                            2 => a.atomics = true,
                            3 => a.unplanned = true,
                            _ => {}
                        }
                        Step::Op((next() % 50 != 0).then_some(a))
                    }
                    6 => Step::Call([COMPUTED, EVERY, DRAWN, 0][(next() % 4) as usize]),
                    _ => Step::Wait((next() % 20 != 0).then(|| Wait { before: SYNCS[(next() % SYNCS.len() as u64) as usize], ..Wait::default() })),
                };
                let drained = match &step {
                    Step::Op(a) => {
                        r.call(DRAWN);
                        r.op(a.as_ref())
                    }
                    Step::Call(c) => r.call(*c),
                    Step::Wait(w) => {
                        let done = r.wait(false, *w);
                        kept += u64::from(done == Done::Kept);
                        deferred += u64::from(done == Done::Deferred);
                        done == Done::Kept
                    }
                };
                if drained {
                    drains.push(at);
                }
                steps.push(step);
            }
            if r.close() {
                drains.push(steps.len());
            }
            let waits = steps.iter().filter(|s| matches!(s, Step::Wait(w) if classes(*w) != 0)).count();
            saved += (waits as u64).saturating_sub(drains.len() as u64);
            let as_op = |s: &Step| -> Option<(u32, Option<Access>)> {
                match s {
                    Step::Op(a) => Some((DRAWN, a.clone())),
                    Step::Call(c) if c & !DRAWN != 0 => Some((*c, None)),
                    _ => None,
                }
            };
            for (i, si) in steps.iter().enumerate() {
                let Some((ci, ai)) = as_op(si) else { continue };
                for (w, sw) in steps.iter().enumerate().skip(i + 1) {
                    let Step::Wait(wait) = sw else { continue };
                    if classes(*wait) & ci == 0 {
                        continue;
                    }
                    for (j, sj) in steps.iter().enumerate().skip(w + 1) {
                        let Some((_, aj)) = as_op(sj) else { continue };
                        if hazard(&ai, &aj) {
                            assert!(drains.iter().any(|&d| d > i && d <= j), "{si:?} at {i}, a wait at {w}, {sj:?} at {j}: no drain between ({drains:?})");
                        }
                    }
                }
            }
        }
        assert!(deferred > 0 && kept > 0 && saved > 0, "{deferred} held, {kept} kept, {saved} drains fewer than waits");
    }

    #[test]
    fn the_line_names_every_count() {
        let mut n = [0.0; COUNTED];
        n[TOTAL] = 10.0;
        n[NO_HAZARD] = 3.0;
        let t = text(n);
        assert!(t.contains("as before): 10.0; left out: 0.0 ordered by the raster, 3.0 for no hazard"), "{t}");
    }
}
