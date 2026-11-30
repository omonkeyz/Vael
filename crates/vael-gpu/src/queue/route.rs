use std::collections::{HashMap, VecDeque};

pub(crate) const DIRECT: usize = 0;
pub(crate) const COMPUTE: usize = 1;
pub(crate) const ENGINES: usize = 2;

pub(crate) const TITLE_COMPUTE: u32 = 2;

pub(crate) fn many() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        if std::env::var_os("VAEL_QUEUES_ONE").is_some_and(|v| v == "1") {
            tracing::info!("host queues: one direct queue for every title queue (VAEL_QUEUES_ONE=1)");
            return false;
        }
        #[cfg(windows)]
        {
            let lane = crate::queue::line_on();
            let relay = crate::host::relay();
            if !lane || !relay {
                tracing::warn!(
                    lane,
                    relay,
                    "host queues: the title's compute queues need the line of submissions and the relay to run on a host compute queue; one direct queue for every title queue"
                );
                return false;
            }
            tracing::info!(
                "host queues: each title compute queue's work runs on a host compute queue beside the direct queue, ordered by host fences where the title waits (VAEL_QUEUES_ONE=1: one direct queue)"
            );
            true
        }
        #[cfg(not(windows))]
        false
    })
}

pub(crate) fn engine_of_kind(kind: u32) -> usize {
    if kind == TITLE_COMPUTE && many() { COMPUTE } else { DIRECT }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Why {
    Title = 0,
    Card,
    Steps,
    Texture,
    Tiles,
    Handoff,
    Tail,
}
pub(crate) const WHYS: usize = 7;
pub(crate) const WHY_NAMES: [&str; WHYS] = [
    "the title's waits met by the other queue's flights",
    "copies in the card's memory sharing a piece",
    "steps done on the card",
    "a texture's state",
    "tile mappings",
    "a list's state moves on the direct queue first",
    "a compute list's depth twins given back on the direct queue",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Tex {
    pub(crate) key: usize,
    pub(crate) first: u32,
    pub(crate) last: u32,
    pub(crate) moved: bool,
}

pub(crate) const WRITE_STATES: u32 = 0x4 | 0x8 | 0x10 | 0x400 | 0x1000 | 0x40_0000;

impl Tex {
    fn steady_read(&self) -> bool {
        !self.moved && self.first == self.last && self.first & WRITE_STATES == 0
    }
}

pub(crate) type Pieces = Vec<(usize, u64, u64)>;

pub(crate) struct Ask<'a> {
    pub(crate) number: u64,
    pub(crate) engine: usize,
    pub(crate) card: &'a [(usize, u64, u64)],
    pub(crate) steps: bool,
    pub(crate) tiles: bool,
    pub(crate) textures: &'a [Tex],
    pub(crate) after: &'a [u64],
}

#[derive(Clone, Copy, Debug)]
struct Sent {
    number: u64,
    values: [u64; ENGINES],
}

struct Carded {
    sent: Sent,
    pieces: Pieces,
}

#[derive(Default)]
pub(crate) struct Router {
    sent: [u64; ENGINES],
    waited: [[u64; ENGINES]; ENGINES],
    last: [Option<Sent>; ENGINES],
    textures: HashMap<usize, (Sent, Tex)>,
    card: VecDeque<Carded>,
    recent: VecDeque<Sent>,
    tiles: u64,
    tiles_seen: u64,
    pub(crate) waits: [u64; WHYS],
}

static ROUTER: std::sync::LazyLock<std::sync::Mutex<Router>> = std::sync::LazyLock::new(Default::default);

pub(crate) fn router() -> std::sync::MutexGuard<'static, Router> {
    ROUTER.lock().unwrap_or_else(|e| e.into_inner())
}

const REMEMBERED: usize = 4096;

pub(crate) fn overlaps(a: &[(usize, u64, u64)], b: &[(usize, u64, u64)]) -> bool {
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        let (x, y) = (a[i], b[j]);
        if (x.0, x.2) <= (y.0, y.1) {
            i += 1;
        } else if (y.0, y.2) <= (x.0, x.1) {
            j += 1;
        } else {
            return true;
        }
    }
    false
}

pub(crate) fn joined(mut pieces: Pieces) -> Pieces {
    pieces.retain(|p| p.1 < p.2);
    pieces.sort_unstable();
    let mut out: Pieces = Vec::with_capacity(pieces.len());
    for p in pieces {
        match out.last_mut() {
            Some(l) if l.0 == p.0 && p.1 <= l.2 => l.2 = l.2.max(p.2),
            _ => out.push(p),
        }
    }
    out
}

impl Router {
    #[cfg(test)]
    pub(crate) fn sent(&self, engine: usize) -> u64 {
        self.sent[engine]
    }

    pub(crate) fn next(&mut self, engine: usize) -> u64 {
        self.sent[engine] += 1;
        self.sent[engine]
    }

    pub(crate) fn keep(&mut self, engine: usize, room: u64) -> u64 {
        let from = self.sent[engine];
        self.sent[engine] += room;
        from
    }

    pub(crate) fn tiles_mapped(&mut self) {
        self.tiles += 1;
    }

    pub(crate) fn tiles(&self) -> u64 {
        self.tiles
    }

    pub(crate) fn tiles_unseen(&mut self) -> bool {
        let unseen = self.tiles != self.tiles_seen;
        self.tiles_seen = self.tiles;
        unseen
    }

    #[cfg(test)]
    pub(crate) fn of(&self, number: u64) -> Option<[u64; ENGINES]> {
        let at = self.recent.partition_point(|s| s.number < number);
        self.recent.get(at).filter(|s| s.number == number).map(|s| s.values)
    }

    pub(crate) fn behind(&mut self, engine: usize, other: usize, value: u64) -> bool {
        if other == engine || value == 0 || value <= self.waited[engine][other] {
            return false;
        }
        self.waited[engine][other] = value;
        true
    }

    pub(crate) fn count(&mut self, why: Why) {
        self.waits[why as usize] += 1;
    }

    pub(crate) fn place(&mut self, ask: &Ask, finished: u64, tiles_seen: u64) -> Option<(u64, Why)> {
        let engine = ask.engine;
        let other = 1 - engine;
        let mut need: Option<(u64, Why)> = None;
        let mut behind = |dep: Option<Sent>, why: Why| {
            if let Some(s) = dep
                && s.number > finished
                && s.values[other] != 0
                && need.is_none_or(|(v, _)| s.values[other] > v)
            {
                need = Some((s.values[other], why));
            }
        };
        for &n in ask.after {
            let at = self.recent.partition_point(|s| s.number < n);
            behind(self.recent.get(at).copied().filter(|s| s.number == n), Why::Title);
        }
        if ask.steps {
            behind(self.last[other], Why::Steps);
        }
        if ask.tiles && engine == COMPUTE && self.tiles != tiles_seen {
            behind(self.last[DIRECT], Why::Tiles);
        }
        if !ask.card.is_empty() {
            for c in self.card.iter().rev() {
                if c.sent.values[other] != 0 && c.sent.number > finished && overlaps(&c.pieces, ask.card) {
                    behind(Some(c.sent), Why::Card);
                    break;
                }
            }
        }
        for t in ask.textures {
            if let Some(&(s, was)) = self.textures.get(&t.key)
                && !(was.steady_read() && t.steady_read() && was.first == t.first)
            {
                behind(Some(s), Why::Texture);
            }
        }
        let wait = need.filter(|&(value, _)| self.behind(engine, other, value));
        if let Some((_, why)) = wait {
            self.count(why);
        }
        wait
    }

    pub(crate) fn record(&mut self, ask: &Ask, values: [u64; ENGINES], finished: u64) {
        let sent = Sent { number: ask.number, values };
        for (engine, &value) in values.iter().enumerate() {
            if value != 0 {
                self.last[engine] = Some(sent);
            }
        }
        for &t in ask.textures {
            self.textures.insert(t.key, (sent, t));
        }
        if self.textures.len() > 4 * REMEMBERED {
            self.textures.retain(|_, s| s.0.number > finished);
        }
        if !ask.card.is_empty() {
            self.card.push_back(Carded { sent, pieces: ask.card.to_vec() });
        }
        while self.card.front().is_some_and(|c| c.sent.number <= finished) || self.card.len() > 64 {
            self.card.pop_front();
        }
        self.recent.push_back(sent);
        if self.recent.len() > REMEMBERED {
            self.recent.pop_front();
        }
    }

    pub(crate) fn handoff(&mut self, from: usize, to: usize, value: u64, why: Why) -> bool {
        let fresh = self.behind(to, from, value);
        if fresh {
            self.count(why);
        }
        fresh
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(number: u64, engine: usize) -> Ask<'static> {
        Ask { number, engine, card: &[], steps: false, tiles: false, textures: &[], after: &[] }
    }

    fn go(r: &mut Router, a: &Ask, finished: u64, tiles_seen: u64) -> Option<(u64, Why)> {
        let wait = r.place(a, finished, tiles_seen);
        let mut values = [0; ENGINES];
        values[a.engine] = r.next(a.engine);
        r.record(a, values, finished);
        wait
    }

    #[test]
    fn queues_count_their_own_values_and_put_no_join_the_title_did_not_ask_for() {
        let mut r = Router::default();
        for n in 1..=6 {
            let e = (n % 2) as usize;
            assert_eq!(go(&mut r, &ask(n, e), 0, 0), None);
        }
        assert_eq!((r.sent(DIRECT), r.sent(COMPUTE)), (3, 3));
        assert_eq!(r.of(5), Some([0, 3]));
        assert_eq!(r.of(4), Some([2, 0]));
    }

    #[test]
    fn a_title_wait_met_by_the_other_queue_is_a_wait_on_its_fence_once() {
        let mut r = Router::default();
        go(&mut r, &ask(1, DIRECT), 0, 0);
        go(&mut r, &ask(2, DIRECT), 0, 0);
        assert_eq!(go(&mut r, &Ask { after: &[2], ..ask(3, COMPUTE) }, 0, 0), Some((2, Why::Title)));
        assert_eq!(go(&mut r, &Ask { after: &[1], ..ask(4, COMPUTE) }, 0, 0), None, "behind direct 2 already");
        assert_eq!(go(&mut r, &Ask { after: &[3], ..ask(5, COMPUTE) }, 0, 0), None, "its own queue's flight is in order");
        assert_eq!(go(&mut r, &Ask { after: &[3, 2], ..ask(6, DIRECT) }, 0, 0), Some((1, Why::Title)));
        assert_eq!(go(&mut r, &Ask { after: &[6], ..ask(7, COMPUTE) }, 6, 0), None, "a flight that has finished needs nothing");
    }

    #[test]
    fn a_submission_on_both_queues_is_waited_for_on_the_queue_it_ended_on() {
        let mut r = Router::default();
        let depth = Tex { key: 9, first: 0x8, last: 0xc0, moved: true };
        let a = Ask { textures: &[depth], ..ask(1, COMPUTE) };
        assert_eq!(r.place(&a, 0, 0), None);
        let c = r.next(COMPUTE);
        assert!(r.handoff(COMPUTE, DIRECT, c, Why::Tail));
        let d = r.next(DIRECT);
        r.record(&a, [d, c], 0);
        let reader = Tex { key: 9, first: 0x40, last: 0x40, moved: false };
        assert_eq!(go(&mut r, &Ask { textures: &[reader], ..ask(2, COMPUTE) }, 0, 0), Some((1, Why::Texture)));
        assert_eq!(r.waits[Why::Tail as usize], 1);
        assert_eq!(go(&mut r, &Ask { after: &[1], ..ask(3, DIRECT) }, 0, 0), None, "the direct queue is behind its handoff already");
    }

    #[test]
    fn card_pieces_join_only_where_they_overlap() {
        let mut r = Router::default();
        let a = [(1, 0, 4), (2, 10, 12)];
        let b = [(1, 4, 8)];
        let c = [(2, 11, 20)];
        go(&mut r, &Ask { card: &a, ..ask(1, DIRECT) }, 0, 0);
        assert_eq!(go(&mut r, &Ask { card: &b, ..ask(2, COMPUTE) }, 0, 0), None);
        assert_eq!(go(&mut r, &Ask { card: &c, ..ask(3, COMPUTE) }, 0, 0), Some((1, Why::Card)));
        assert_eq!(go(&mut r, &Ask { card: &a, ..ask(4, DIRECT) }, 0, 0), Some((2, Why::Card)));
        assert_eq!(go(&mut r, &Ask { card: &a, ..ask(5, COMPUTE) }, 4, 0), None);
    }

    #[test]
    fn textures_read_in_one_state_on_both_queues_need_no_join() {
        let mut r = Router::default();
        let read = Tex { key: 7, first: 0x40, last: 0x40, moved: false };
        let read_other = Tex { key: 7, first: 0x800, last: 0x800, moved: false };
        let write = Tex { key: 7, first: 0x8, last: 0x8, moved: false };
        let moved = Tex { key: 7, first: 0x40, last: 0x40, moved: true };
        go(&mut r, &Ask { textures: &[read], ..ask(1, DIRECT) }, 0, 0);
        assert_eq!(go(&mut r, &Ask { textures: &[read], ..ask(2, COMPUTE) }, 0, 0), None);
        assert_eq!(go(&mut r, &Ask { textures: &[read_other], ..ask(3, DIRECT) }, 0, 0), Some((1, Why::Texture)));
        assert_eq!(go(&mut r, &Ask { textures: &[write], ..ask(4, COMPUTE) }, 0, 0), Some((2, Why::Texture)));
        assert_eq!(go(&mut r, &Ask { textures: &[read], ..ask(5, DIRECT) }, 0, 0), Some((2, Why::Texture)));
        assert_eq!(go(&mut r, &Ask { textures: &[moved], ..ask(6, COMPUTE) }, 0, 0), Some((3, Why::Texture)));
    }

    #[test]
    fn steps_and_tiles_wait_for_the_other_queue() {
        let mut r = Router::default();
        go(&mut r, &ask(1, COMPUTE), 0, 0);
        assert_eq!(go(&mut r, &Ask { steps: true, ..ask(2, DIRECT) }, 0, 0), Some((1, Why::Steps)));
        go(&mut r, &ask(3, DIRECT), 0, 0);
        let seen = r.tiles();
        r.tiles_mapped();
        assert_eq!(go(&mut r, &Ask { tiles: true, ..ask(4, COMPUTE) }, 0, seen), Some((2, Why::Tiles)));
        let now = r.tiles();
        assert_eq!(go(&mut r, &Ask { tiles: true, ..ask(5, COMPUTE) }, 0, now), None);
    }

    #[test]
    fn pieces_overlap_by_copy_and_range() {
        assert!(overlaps(&[(1, 0, 5)], &[(1, 4, 9)]));
        assert!(!overlaps(&[(1, 0, 5)], &[(1, 5, 9)]));
        assert!(!overlaps(&[(1, 0, 5)], &[(2, 0, 9)]));
        assert!(overlaps(&[(1, 0, 1), (3, 2, 4)], &[(2, 0, 9), (3, 0, 3)]));
        assert_eq!(joined(vec![(1, 4, 6), (1, 0, 4), (2, 1, 1), (1, 8, 9)]), vec![(1, 0, 6), (1, 8, 9)]);
    }
}
