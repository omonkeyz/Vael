use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub(crate) const TEXTURE_ASKS: usize = 0;
pub(crate) const RUN_DEFERRED: usize = 1;
pub(crate) const PRELUDE_UPLOADS: usize = 2;
pub(crate) const PRELUDES: usize = 3;
pub(crate) const FILL: usize = 4;
pub(crate) const TAKE_DECLARED: usize = 5;
pub(crate) const TAKE_DIRTY: usize = 6;
pub(crate) const TAKE_BEFORE: usize = 7;
pub(crate) const TAKE_RING: usize = 8;
pub(crate) const TAKE_SEND: usize = 9;
pub(crate) const RECORD_LOCK: usize = 10;
pub(crate) const RECORD_SYNC: usize = 11;
pub(crate) const RECORD_PLAN: usize = 12;
pub(crate) const RECORD_CHECK: usize = 13;
pub(crate) const VIEW_HITS: usize = 14;
pub(crate) const VIEW_MISSES: usize = 15;
pub(crate) const VIEW_FULL: usize = 16;
pub(crate) const VIEW_KEPT: usize = 17;
pub(crate) const VIEW_STALE: usize = 18;
pub(crate) const COPY_CALLS: usize = 19;
pub(crate) const COPY_SLOTS: usize = 20;
pub(crate) const VB_SET: usize = 21;
pub(crate) const VB_SAME: usize = 22;
pub(crate) const N: usize = 23;

static SLOTS: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];

#[inline]
pub(crate) fn add(i: usize, n: u64) {
    if n != 0 {
        SLOTS[i].fetch_add(n, Relaxed);
    }
}

thread_local! {
    static LOCAL: std::cell::Cell<([u32; N], u32)> = const { std::cell::Cell::new(([0; N], 0)) };
}

const LOCAL_MOST: u32 = 512;

#[inline]
pub(crate) fn count(i: usize, n: u32) {
    LOCAL.with(|local| {
        let (mut counts, mut held) = local.get();
        counts[i] += n;
        held += n;
        if held >= LOCAL_MOST {
            for (slot, c) in SLOTS.iter().zip(counts.iter_mut()) {
                if *c != 0 {
                    slot.fetch_add(u64::from(std::mem::take(c)), Relaxed);
                }
            }
            held = 0;
        }
        local.set((counts, held));
    });
}

pub(crate) struct Lap(std::time::Instant);

impl Lap {
    pub(crate) fn begin() -> Lap {
        Lap(std::time::Instant::now())
    }

    pub(crate) fn lap(&mut self, i: usize) {
        let now = std::time::Instant::now();
        add(i, (now - self.0).as_nanos() as u64);
        self.0 = now;
    }

    pub(crate) fn skip(&mut self) {
        self.0 = std::time::Instant::now();
    }
}

pub(crate) fn text(v: &[f64; N]) -> String {
    let ms = |i: usize| v[i] / 1e6;
    let steps = ms(TEXTURE_ASKS) + ms(RUN_DEFERRED) + ms(PRELUDE_UPLOADS) + ms(PRELUDES) + ms(FILL);
    let take = ms(TAKE_DECLARED) + ms(TAKE_DIRTY) + ms(TAKE_BEFORE) + ms(TAKE_RING) + ms(TAKE_SEND);
    let record = ms(RECORD_LOCK) + ms(RECORD_SYNC) + ms(RECORD_PLAN) + ms(RECORD_CHECK);
    format!(
        "timers of parts no other line has, per frame: the lists' steps {steps:.2} ms: {:.2} the texture asks, {:.2} the walk of the steps \
         (its refreshes, copies and fills inside), {:.2} prelude uploads, {:.2} preludes and tails, {:.2} the fills; copies in the card's \
         memory, taken {take:.2} ms: {:.2} the declared ranges, {:.2} what changed, {:.2} the hashes' buffers, {:.2} the upload ring, \
         {:.2} the bytes taken; recorded {record:.2} ms: {:.2} waiting for the card work, {:.2} the list that brings copies up to date \
         and its send, {:.2} the ranges of the compare, {:.2} the compare's list; list views: {:.0} found made, {:.0} made, {:.0} not \
         kept for want of room, {:.0} found made by an earlier list, {:.0} dropped as stale; descriptor copies: {:.0} calls for {:.0} \
         slots; vertex buffers: {:.0} set, {:.0} the same as set",
        ms(TEXTURE_ASKS),
        ms(RUN_DEFERRED),
        ms(PRELUDE_UPLOADS),
        ms(PRELUDES),
        ms(FILL),
        ms(TAKE_DECLARED),
        ms(TAKE_DIRTY),
        ms(TAKE_BEFORE),
        ms(TAKE_RING),
        ms(TAKE_SEND),
        ms(RECORD_LOCK),
        ms(RECORD_SYNC),
        ms(RECORD_PLAN),
        ms(RECORD_CHECK),
        v[VIEW_HITS],
        v[VIEW_MISSES],
        v[VIEW_FULL],
        v[VIEW_KEPT],
        v[VIEW_STALE],
        v[COPY_CALLS],
        v[COPY_SLOTS],
        v[VB_SET],
        v[VB_SAME],
    )
}

pub(crate) fn line(frames: f64) {
    let v: [f64; N] = std::array::from_fn(|i| SLOTS[i].swap(0, Relaxed) as f64 / frames);
    if v.iter().any(|&x| x > 0.0) {
        tracing::info!("{}", text(&v));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn laps_add_up_to_the_time_between_them() {
        let before: Vec<u64> = [N - 1, N - 2].iter().map(|&i| SLOTS[i].load(Relaxed)).collect();
        let began = std::time::Instant::now();
        let mut lap = Lap::begin();
        std::thread::sleep(std::time::Duration::from_millis(3));
        lap.lap(N - 1);
        std::thread::sleep(std::time::Duration::from_millis(2));
        lap.skip();
        std::thread::sleep(std::time::Duration::from_millis(2));
        lap.lap(N - 2);
        let all = began.elapsed().as_nanos() as u64;
        let first = SLOTS[N - 1].load(Relaxed) - before[0];
        let second = SLOTS[N - 2].load(Relaxed) - before[1];
        assert!(first >= 3_000_000 && second >= 2_000_000);
        assert!(first + second + 2_000_000 <= all);
    }

    #[test]
    fn counts_of_a_thread_reach_the_line_in_batches() {
        std::thread::spawn(|| {
            let before = SLOTS[VIEW_STALE].load(Relaxed);
            for _ in 0..LOCAL_MOST - 1 {
                count(VIEW_STALE, 1);
            }
            assert_eq!(SLOTS[VIEW_STALE].load(Relaxed), before);
            count(VIEW_STALE, 1);
            assert_eq!(SLOTS[VIEW_STALE].load(Relaxed), before + u64::from(LOCAL_MOST));
        })
        .join()
        .unwrap();
    }

    #[test]
    fn the_line_names_every_part_and_sums_the_groups() {
        let mut v = [0.0; N];
        v[TEXTURE_ASKS] = 1e6;
        v[RUN_DEFERRED] = 2e6;
        v[TAKE_DIRTY] = 3e6;
        v[RECORD_CHECK] = 4e6;
        v[VIEW_HITS] = 70.0;
        v[COPY_CALLS] = 5.0;
        v[COPY_SLOTS] = 80.0;
        let text = text(&v);
        assert!(text.contains("the lists' steps 3.00 ms: 1.00 the texture asks, 2.00 the walk"), "{text}");
        assert!(text.contains("taken 3.00 ms"), "{text}");
        assert!(text.contains("recorded 4.00 ms"), "{text}");
        assert!(text.contains("70 found made"), "{text}");
        assert!(text.contains("5 calls for 80 slots"), "{text}");
    }
}
