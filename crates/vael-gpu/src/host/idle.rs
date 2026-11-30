use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub(super) const ASKING: usize = 0;
pub(super) const UNDER_FLIGHTS: usize = 1;
pub(super) const STEPS: usize = 2;
pub(super) const SNAPSHOTS: usize = 3;
pub(super) const CARD_COPIES: usize = 4;
pub(super) const NOTING: usize = 5;
pub(super) const PLANNING: usize = 12;
pub(super) const FLIGHTS: usize = 13;
pub(super) const HEAPS: usize = 14;
pub(super) const HEAPS_WAIT: usize = 15;
pub(super) const SENDING: usize = 16;
pub(super) const REFRESHES: usize = 17;
pub(super) const TEXTURES: usize = 18;
pub(super) const FILLS: usize = 19;
pub(super) const OTHER_SENDER: usize = 20;
const PHASES: usize = 21;

const PLACES: usize = 5;
const SIZES: usize = 3;

static FROM: AtomicU64 = AtomicU64::new(0);
static CURSOR: AtomicU64 = AtomicU64::new(0);
static BY_PHASE: [AtomicU64; PHASES] = [const { AtomicU64::new(0) }; PHASES];
static BY_PLACE: [[AtomicU64; 3]; PLACES] = [const { [const { AtomicU64::new(0) }; 3] }; PLACES];
static BY_SIZE: [[AtomicU64; 3]; SIZES] = [const { [const { AtomicU64::new(0) }; 3] }; SIZES];
static BY_AIR: [[AtomicU64; 3]; 2] = [const { [const { AtomicU64::new(0) }; 3] }; 2];
static SEEN_PRESENTS: AtomicU64 = AtomicU64::new(u64::MAX);
static PLACE: AtomicU64 = AtomicU64::new(0);

pub(super) fn began(worked: u64) {
    FROM.store(worked + 1, Relaxed);
}

fn take(worked: u64) -> u64 {
    let last = CURSOR.swap(worked, Relaxed);
    let from = FROM.load(Relaxed);
    if from == 0 {
        return 0;
    }
    worked.saturating_sub((from - 1).max(last))
}

pub(super) fn mark(phase: usize, worked: u64) {
    let n = take(worked);
    if n > 0 {
        BY_PHASE[phase.min(PHASES - 1)].fetch_add(n, Relaxed);
    }
}

pub(super) fn ended(phase: usize, worked: u64) {
    mark(phase, worked);
    FROM.store(0, Relaxed);
}

pub(super) fn place(presents: u64) -> u64 {
    if SEEN_PRESENTS.swap(presents, Relaxed) != presents {
        PLACE.store(0, Relaxed);
    }
    PLACE.fetch_add(1, Relaxed) + 1
}

fn place_bucket(place: u64) -> usize {
    match place {
        0 | 1 => 0,
        2..=4 => 1,
        5..=8 => 2,
        9..=16 => 3,
        _ => 4,
    }
}

fn size_bucket(parts: usize) -> usize {
    parts.clamp(1, SIZES) - 1
}

pub(super) fn prepared(place: u64, parts: usize, air: bool, behind_us: u64, worked_us: u64) {
    for row in [&BY_PLACE[place_bucket(place)], &BY_SIZE[size_bucket(parts)], &BY_AIR[usize::from(air)]] {
        row[0].fetch_add(1, Relaxed);
        row[1].fetch_add(behind_us, Relaxed);
        row[2].fetch_add(worked_us, Relaxed);
    }
}

fn rows<const N: usize>(rows: &[[AtomicU64; 3]; N], frames: f64) -> [(f64, f64, f64); N] {
    std::array::from_fn(|i| {
        let [n, behind, worked] = [0, 1, 2].map(|k| rows[i][k].swap(0, Relaxed) as f64);
        (n / frames, behind / 1e3 / frames, if n > 0.0 { worked / 1e3 / n } else { 0.0 })
    })
}

fn row_text(name: &str, (n, behind, each): (f64, f64, f64)) -> String {
    format!("{name} {behind:.2} ms in {n:.1} ({each:.2} ms of work each)")
}

pub(super) fn line(frames: f64) {
    if frames <= 0.0 {
        return;
    }
    let p: [f64; PHASES] = std::array::from_fn(|i| BY_PHASE[i].swap(0, Relaxed) as f64 / 1e3 / frames);
    let all: f64 = p.iter().sum();
    let places = rows(&BY_PLACE, frames);
    let sizes = rows(&BY_SIZE, frames);
    let air = rows(&BY_AIR, frames);
    tracing::info!(
        "the card idle behind us per frame, {all:.2} ms, by what the submitting thread was doing: {:.2} planning steps done on the card, \
         {:.2} waiting for flights it reads from, {:.2} the heaps' records begun and the sweep, {:.2} asking the write watch, {:.2} the \
         title's bytes under flights' writes, in the lists' steps {:.2} refreshes of copies, {:.2} textures, {:.2} fills and {:.2} the \
         rest, {:.2} snapshots, {:.2} copies in the card's memory, {:.2} waiting for the heaps' records, {:.2} sending, {:.2} noting the \
         flight, {:.2} until a fetch of the thread that copies back; by the submission's place after the present: \
         {}, {}, {}, {}, {}; by parts joined: {}, {}, {}; {}, {}",
        p[PLANNING],
        p[FLIGHTS],
        p[HEAPS],
        p[ASKING],
        p[UNDER_FLIGHTS],
        p[REFRESHES],
        p[TEXTURES],
        p[FILLS],
        p[STEPS],
        p[SNAPSHOTS],
        p[CARD_COPIES],
        p[HEAPS_WAIT],
        p[SENDING],
        p[NOTING],
        p[OTHER_SENDER],
        row_text("first", places[0]),
        row_text("2nd-4th", places[1]),
        row_text("5th-8th", places[2]),
        row_text("9th-16th", places[3]),
        row_text("later", places[4]),
        row_text("one", sizes[0]),
        row_text("two", sizes[1]),
        row_text("three or more", sizes[2]),
        row_text("begun with nothing in the air", air[0]),
        row_text("behind flights", air[1]),
    );
}

#[cfg(test)]
pub(super) fn reset() {
    FROM.store(0, Relaxed);
    CURSOR.store(0, Relaxed);
    for a in &BY_PHASE {
        a.store(0, Relaxed);
    }
}

#[cfg(test)]
pub(super) fn phase_us(phase: usize) -> u64 {
    BY_PHASE[phase].load(Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_work_is_split_over_the_phases_it_overlapped() {
        reset();
        mark(PLANNING, 100);
        began(150);
        mark(ASKING, 300);
        mark(REFRESHES, 700);
        ended(SENDING, 750);
        mark(NOTING, 900);
        assert_eq!(phase_us(PLANNING), 0);
        assert_eq!(phase_us(ASKING), 150);
        assert_eq!(phase_us(REFRESHES), 400);
        assert_eq!(phase_us(SENDING), 50);
        assert_eq!(phase_us(NOTING), 0);
        reset();
    }

    #[test]
    fn places_count_from_each_present() {
        assert_eq!(place(7), 1);
        assert_eq!(place(7), 2);
        assert_eq!(place(8), 1);
        assert_eq!(place_bucket(1), 0);
        assert_eq!(place_bucket(4), 1);
        assert_eq!(place_bucket(17), 4);
        assert_eq!(size_bucket(0), 0);
        assert_eq!(size_bucket(5), 2);
    }
}
