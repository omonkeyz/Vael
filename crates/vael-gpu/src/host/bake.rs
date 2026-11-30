use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};

#[cfg(windows)]
use super::*;

pub(crate) fn asked() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VAEL_BAKE_ASYNC").is_some_and(|v| v == "1"))
}

#[cfg(windows)]
pub(crate) fn on() -> bool {
    asked() && late() && relay()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Stage {
    Recording,
    InLine(u64, [u64; 2]),
}

pub(crate) struct Order {
    first: u64,
    stages: VecDeque<Stage>,
}

impl Order {
    pub(crate) const fn new() -> Order {
        Order { first: 1, stages: VecDeque::new() }
    }

    pub(crate) fn issue(&mut self) -> u64 {
        self.stages.push_back(Stage::Recording);
        self.first + self.stages.len() as u64 - 1
    }

    pub(crate) fn issued(&self) -> u64 {
        self.first + self.stages.len() as u64 - 1
    }

    pub(crate) fn published(&self) -> u64 {
        self.first - 1
    }

    pub(crate) fn in_line(&mut self, ticket: u64, number: u64, target: [u64; 2]) -> bool {
        if ticket < self.first {
            return false;
        }
        match self.stages.get_mut((ticket - self.first) as usize) {
            Some(stage @ Stage::Recording) => {
                *stage = Stage::InLine(number, target);
                true
            }
            _ => false,
        }
    }

    pub(crate) fn in_line_to(&self) -> u64 {
        let n = self.stages.iter().take_while(|s| matches!(s, Stage::InLine(..))).count() as u64;
        self.first + n - 1
    }

    pub(crate) fn all_in_line(&self, gate: u64) -> bool {
        gate.min(self.issued()) <= self.in_line_to()
    }

    pub(crate) fn next(&self) -> Option<(u64, u64, [u64; 2])> {
        match self.stages.front() {
            Some(&Stage::InLine(number, target)) => Some((self.first, number, target)),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn ready(&self, completed: [u64; 2]) -> Option<u64> {
        let (ticket, _, target) = self.next()?;
        ran_to(target, completed).then_some(ticket)
    }

    pub(crate) fn publish(&mut self, ticket: u64) -> bool {
        if ticket != self.first || !matches!(self.stages.front(), Some(Stage::InLine(..))) {
            return false;
        }
        self.stages.pop_front();
        self.first += 1;
        true
    }
}

pub(crate) fn ran_to(target: [u64; 2], completed: [u64; 2]) -> bool {
    target.iter().zip(completed).all(|(&t, c)| t == 0 || t <= c)
}

pub(crate) fn card_waits(gate: u64, published: u64) -> bool {
    gate != 0 && gate > published
}

#[derive(Clone, Copy, Debug)]
struct Slot {
    live_from: u64,
    foreign: bool,
    last: Option<u64>,
    count: u32,
}

#[derive(Default)]
pub(crate) struct Slots {
    slots: HashMap<(usize, u32), Slot>,
    seq: u64,
}

impl Slots {
    pub(crate) fn prepare(&mut self, slot: (usize, u32), key: u64, made: Option<u64>) -> Option<u64> {
        self.seq += 1;
        let seq = self.seq;
        let fresh = !self.slots.contains_key(&slot);
        let state = self.slots.entry(slot).or_insert(Slot { live_from: seq, foreign: false, last: None, count: 0 });
        if state.foreign {
            state.live_from = state.live_from.max(seq);
            state.foreign = false;
            state.last = None;
        }
        let shown = state.last.or(made);
        if shown == Some(key) {
            if fresh || state.count == 0 {
                self.slots.remove(&slot);
            }
            return None;
        }
        state.last = Some(key);
        state.count += 1;
        Some(seq)
    }

    pub(crate) fn touched(&mut self, slot: (usize, u32), by_gate: Option<u64>) {
        if by_gate.is_none()
            && let Some(state) = self.slots.get_mut(&slot)
        {
            state.foreign = true;
        }
    }

    pub(crate) fn gate(&mut self, slot: (usize, u32), seq: u64) -> bool {
        let Some(state) = self.slots.get_mut(&slot) else {
            return false;
        };
        let publish = !state.foreign && seq >= state.live_from;
        state.count = state.count.saturating_sub(1);
        if state.count == 0 {
            self.slots.remove(&slot);
        }
        publish
    }

    pub(crate) fn shows(&self, slot: (usize, u32), key: u64) -> bool {
        self.slots.get(&slot).is_some_and(|s| !s.foreign && s.last == Some(key))
    }

    pub(crate) fn len(&self) -> usize {
        self.slots.len()
    }
}

static SLOTS: Mutex<Option<Slots>> = Mutex::new(None);
static TRACKED: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static GATE_SEQ: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

fn slots<T>(f: impl FnOnce(&mut Slots) -> T) -> T {
    let mut slots = SLOTS.lock().unwrap_or_else(|e| e.into_inner());
    let slots = slots.get_or_insert_with(Slots::default);
    let out = f(slots);
    TRACKED.store(slots.len(), Ordering::Release);
    out
}

pub(crate) fn slot_prepare(slot: (usize, u32), key: u64, made: Option<u64>) -> Option<u64> {
    slots(|s| s.prepare(slot, key, made))
}

#[inline]
pub(crate) fn slot_set(table: usize, index: u32) {
    if TRACKED.load(Ordering::Acquire) != 0 {
        slots(|s| s.touched((table, index), GATE_SEQ.get()));
    }
}

pub(crate) fn slot_gate(slot: (usize, u32), seq: u64) -> bool {
    slots(|s| s.gate(slot, seq))
}

pub(crate) fn slot_shows(slot: (usize, u32), key: u64) -> bool {
    TRACKED.load(Ordering::Acquire) != 0 && slots(|s| s.shows(slot, key))
}

pub(crate) fn publishing<T>(seq: u64, f: impl FnOnce() -> T) -> T {
    let was = GATE_SEQ.replace(Some(seq));
    let out = f();
    GATE_SEQ.set(was);
    out
}

pub(crate) const BAKES: usize = 0;
pub(crate) const LOCK_US: usize = 1;
pub(crate) const CARD_US: usize = 2;
pub(crate) const HELD_US: usize = 3;
pub(crate) const TICKETS: usize = 4;
pub(crate) const CARD_WAITS: usize = 5;
pub(crate) const GATE_US: usize = 6;
pub(crate) const LINE_US: usize = 7;
pub(crate) const PUBLISHED: usize = 8;
pub(crate) const SKIPPED: usize = 9;
pub(crate) const BLOCKED: usize = 10;
const STATS: usize = 11;

static STAT: [AtomicU64; STATS] = [const { AtomicU64::new(0) }; STATS];

pub(crate) fn count(what: usize, n: u64) {
    if let Some(stat) = STAT.get(what) {
        stat.fetch_add(n, Ordering::Relaxed);
    }
}

pub(crate) fn bake_counted(lock_us: u64, card_us: u64, held_us: u64) {
    count(BAKES, 1);
    count(LOCK_US, lock_us);
    count(CARD_US, card_us);
    count(HELD_US, held_us);
}

pub(crate) fn format(s: [u64; STATS], frames: f64, ordered: bool) -> Option<String> {
    if s[BAKES] == 0 && s[TICKETS] == 0 {
        return None;
    }
    let frames = frames.max(1.0);
    let ms = |us: u64| us as f64 / 1e3 / frames;
    let bakes = s[BAKES].max(1) as f64;
    let mut line = format!(
        "decoration bakes: {:.2} a frame ({} in all), {:.2} ms a frame waited on the CPU ({:.2} for the bakes' mutex, {:.2} for the submission lock, the card or the sender; {:.2} ms a bake), {:.2} ms a frame holding the mutex ({:.2} ms a bake)",
        s[BAKES] as f64 / frames,
        s[BAKES],
        ms(s[LOCK_US] + s[CARD_US] + s[LINE_US]),
        ms(s[LOCK_US]),
        ms(s[CARD_US]),
        (s[LOCK_US] + s[CARD_US]) as f64 / 1e3 / bakes,
        ms(s[HELD_US]),
        s[HELD_US] as f64 / 1e3 / bakes,
    );
    if ordered {
        line.push_str(&format!(
            "; ordered on the card (VAEL_BAKE_ASYNC=1): {} tickets, {} slots shown at their gate, {} left to a later write, {} waits put in the card's queue, the gate opened {:.2} ms after the card ran the uploads on average, the line stood {:.2} ms a frame for a bake not in the line yet, {} bakes waited for flights that write what they read",
            s[TICKETS],
            s[PUBLISHED],
            s[SKIPPED],
            s[CARD_WAITS],
            s[GATE_US] as f64 / 1e3 / s[TICKETS].max(1) as f64,
            ms(s[LINE_US]),
            s[BLOCKED],
        ));
    }
    Some(line)
}

pub(crate) fn stats_line(frames: f64) {
    let taken: [u64; STATS] = std::array::from_fn(|i| STAT[i].swap(0, Ordering::Relaxed));
    if let Some(line) = format(taken, frames, asked()) {
        tracing::info!("{line}");
    }
}

#[cfg(windows)]
pub(crate) struct Pending {
    pub(crate) heap: usize,
    pub(crate) slots: Vec<crate::descriptor::host::Prepared>,
    pub(crate) keep: Vec<std::sync::Arc<crate::resource::HostTexture>>,
    pub(crate) ahead: Vec<u64>,
}

#[cfg(windows)]
unsafe impl Send for Pending {}

#[cfg(windows)]
struct Gate {
    order: Order,
    pending: VecDeque<Option<Pending>>,
}

#[cfg(windows)]
static GATE: Mutex<Gate> = Mutex::new(Gate { order: Order::new(), pending: VecDeque::new() });
#[cfg(windows)]
static GATE_MOVED: Condvar = Condvar::new();
static ISSUED: AtomicU64 = AtomicU64::new(0);
static IN_LINE: AtomicU64 = AtomicU64::new(0);
static SHOWN: AtomicU64 = AtomicU64::new(0);

#[cfg(windows)]
fn gate() -> std::sync::MutexGuard<'static, Gate> {
    GATE.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn latest() -> u64 {
    ISSUED.load(Ordering::Acquire)
}

#[cfg(windows)]
pub(crate) fn issue() -> u64 {
    let mut gate = gate();
    let ticket = gate.order.issue();
    gate.pending.push_back(None);
    ISSUED.store(ticket, Ordering::Release);
    count(TICKETS, 1);
    ticket
}

#[cfg(windows)]
pub(crate) fn attach(ticket: u64, pending: Pending) {
    let mut gate = gate();
    let first = gate.order.published() + 1;
    if ticket >= first
        && let Some(place) = gate.pending.get_mut((ticket - first) as usize)
    {
        *place = Some(pending);
    }
}

#[cfg(windows)]
pub(crate) fn in_line(ticket: u64, number: u64, target: [u64; 2]) {
    static THREAD: std::sync::Once = std::sync::Once::new();
    THREAD.call_once(|| {
        if let Err(e) = std::thread::Builder::new().name("vael-bake-gate".into()).spawn(gate_thread) {
            fail(format_args!("no thread to show decoration bakes' sources once the card has run their uploads (VAEL_BAKE_ASYNC=1): {e}"));
        }
        tracing::info!("decoration bakes' uploads are ordered on the card: sent as flights, their slots shown when the card has run them, the lists that bake behind a wait of the card's queue (VAEL_BAKE_ASYNC=1)");
    });
    let mut gate = gate();
    gate.order.in_line(ticket, number, target);
    IN_LINE.store(gate.order.in_line_to(), Ordering::Release);
    drop(gate);
    GATE_MOVED.notify_all();
}

#[cfg(windows)]
pub(crate) fn wait_in_line(wanted: u64) {
    if wanted == 0 || wanted.min(latest()) <= IN_LINE.load(Ordering::Acquire) {
        return;
    }
    let waiting = std::time::Instant::now();
    let _waiting = crate::timeline::span("waiting for a decoration bake's uploads to be in the line");
    let mut gate = gate();
    while !gate.order.all_in_line(wanted) {
        gate = GATE_MOVED.wait(gate).unwrap_or_else(|e| e.into_inner());
    }
    drop(gate);
    count(LINE_US, waiting.elapsed().as_micros() as u64);
}

#[cfg(windows)]
struct GateFence(ID3D12Fence);
#[cfg(windows)]
unsafe impl Send for GateFence {}
#[cfg(windows)]
unsafe impl Sync for GateFence {}

#[cfg(windows)]
fn gate_fence(host: &Host) -> Option<&'static ID3D12Fence> {
    static FENCE: OnceLock<Option<GateFence>> = OnceLock::new();
    FENCE
        .get_or_init(|| match unsafe { host.device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) } {
            Ok(fence) => Some(GateFence(fence)),
            Err(e) => {
                tracing::warn!(error = %e, "no fence for the gate of decoration bakes: lists that bake wait on the CPU for their sources");
                None
            }
        })
        .as_ref()
        .map(|f| &f.0)
}

#[cfg(windows)]
fn wait_shown(wanted: u64) {
    let mut gate = gate();
    while gate.order.published() < wanted.min(gate.order.issued()) {
        gate = GATE_MOVED.wait(gate).unwrap_or_else(|e| e.into_inner());
    }
}

#[cfg(windows)]
impl Host {
    pub(crate) fn execute_bake_ordered(&self, list: &HostList) -> (u64, [u64; 2]) {
        let written = super::line().written.clone();
        if blocked_by(&written, &[list], false).is_some() {
            count(BLOCKED, 1);
        }
        self.execute_ordered(list)
    }

    pub(crate) fn execute_ordered(&self, list: &HostList) -> (u64, [u64; 2]) {
        late_threads();
        let Some((submitted, mut sent)) = self.submit(&[list], &[], true, split_send()) else {
            return (submissions().0, [0; 2]);
        };
        let number = sent.number;
        let handoff = sent.handoff.take();
        let target = {
            let mut line = super::line();
            let Line { line: items, written, lists: flying, target, .. } = &mut *line;
            join_ranges(
                written,
                sent.back
                    .iter()
                    .flat_map(|(_, ranges)| ranges.iter().copied())
                    .chain(sent.texture_back_ranges.iter().copied()),
            );
            *flying += 1;
            for (t, &f) in target.iter_mut().zip(&sent.fences) {
                *t = (*t).max(f);
            }
            items.push(Late::Run(Flight {
                number,
                fences: sent.fences,
                lists: Vec::new(),
                order: Vec::new(),
                card: sent.card,
                back: sent.back,
                own: sent.own,
                texture_back_ranges: sent.texture_back_ranges,
            }));
            items.extend(sent.writes.into_iter().map(|(at, what, bytes)| Late::Write(at, what, bytes)));
            *target
        };
        if let Some(handoff) = handoff {
            publish(handoff);
        }
        LATE_STATS[0].fetch_add(1, Ordering::Relaxed);
        LINE_MOVED.notify_one();
        RELAY_MOVED.notify_one();
        drop(submitted);
        (number, target)
    }

    pub(crate) fn bake_mark(&self) -> (u64, [u64; 2]) {
        let _submitted = self.submitted.lock().unwrap_or_else(|e| e.into_inner());
        (submissions().0, super::line().target)
    }

    pub(super) fn bake_gate_wait(&self, wanted: u64) {
        if !card_waits(wanted, SHOWN.load(Ordering::Acquire)) {
            return;
        }
        let queued = gate_fence(self).is_some_and(|fence| unsafe { self.queue.Wait(fence, wanted) }.is_ok());
        if queued {
            count(CARD_WAITS, 1);
        } else {
            wait_shown(wanted);
        }
    }
}

#[cfg(windows)]
pub(super) fn gate_of(runs: &[&HostList]) -> u64 {
    if latest() == 0 {
        return 0;
    }
    runs.iter().map(|l| l.deferred().bake_gate).max().unwrap_or(0)
}

#[cfg(windows)]
impl HostList {
    pub(crate) fn bake_after(&self, ticket: u64) {
        if ticket != 0 {
            let mut deferred = self.deferred();
            deferred.bake_gate = deferred.bake_gate.max(ticket);
        }
    }

    #[cfg(test)]
    pub(crate) fn bake_gate(&self) -> u64 {
        self.deferred().bake_gate
    }
}

#[cfg(windows)]
fn gate_thread() {
    crate::cores::keep_on_fast_cores("vael-bake-gate");
    crate::queue::no_drain_here();
    let Some(host) = host() else {
        return;
    };
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        fail(format_args!("no event for the thread that shows decoration bakes' sources (VAEL_BAKE_ASYNC=1)"));
    };
    loop {
        let (ticket, number, target) = {
            let mut gate = gate();
            loop {
                if let Some(next) = gate.order.next() {
                    break next;
                }
                gate = GATE_MOVED.wait(gate).unwrap_or_else(|e| e.into_inner());
            }
        };
        loop {
            let completed = host.engines_completed();
            if ran_to(target, completed) {
                break;
            }
            let engine = usize::from(target[0] == 0 || target[0] <= completed[0]);
            let waited = unsafe {
                host.engine_fence(engine).SetEventOnCompletion(target[engine], event).map(|()| {
                    WaitForSingleObject(event, INFINITE);
                })
            };
            if waited.is_err() {
                std::thread::sleep(std::time::Duration::from_millis(1));
                if unsafe { host.device.GetDeviceRemovedReason() }.is_err() {
                    break;
                }
            }
        }
        let ran = std::time::Instant::now();
        let pending = {
            let mut gate = gate();
            gate.pending.front_mut().and_then(Option::take)
        };
        if let Some(pending) = pending {
            crate::texture::ahead::wait_for(&pending.ahead);
            let shown = crate::descriptor::with_host_heap_at(pending.heap, |heap| {
                heap.texture_views_remade_to(number);
                heap.texture_slots_flip_to(number);
                let mut shown = 0u64;
                for slot in &pending.slots {
                    shown += u64::from(heap.bake_publish(slot));
                }
                heap.texture_views_remade_to(number);
                heap.texture_slots_flip_to(number);
                shown
            });
            match shown {
                Some(shown) => {
                    count(PUBLISHED, shown);
                    count(SKIPPED, pending.slots.len() as u64 - shown);
                }
                None => {
                    for slot in &pending.slots {
                        crate::descriptor::host::bake_forget(slot);
                    }
                    count(SKIPPED, pending.slots.len() as u64);
                }
            }
            drop(pending.keep);
        }
        if let Some(fence) = gate_fence(host)
            && let Err(e) = unsafe { fence.Signal(ticket) }
        {
            fail(format_args!("the gate of decoration bakes could not be opened ({e})"));
        }
        {
            let mut gate = gate();
            gate.order.publish(ticket);
            gate.pending.pop_front();
            SHOWN.store(gate.order.published(), Ordering::Release);
        }
        GATE_MOVED.notify_all();
        count(GATE_US, ran.elapsed().as_micros() as u64);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tickets_are_shown_in_the_order_they_were_issued_and_never_before_the_line() {
        let mut order = Order::new();
        let a = order.issue();
        let b = order.issue();
        let c = order.issue();
        assert_eq!([a, b, c], [1, 2, 3]);
        assert_eq!(order.issued(), 3);
        assert_eq!(order.next(), None);
        assert!(order.in_line(b, 12, [40, 0]));
        assert_eq!(order.next(), None);
        assert_eq!(order.in_line_to(), 0);
        assert!(!order.all_in_line(1));
        assert!(!order.publish(b));
        assert!(order.in_line(a, 11, [30, 7]));
        assert_eq!(order.in_line_to(), 2);
        assert!(order.all_in_line(2));
        assert!(!order.all_in_line(3));
        assert_eq!(order.next(), Some((a, 11, [30, 7])));
        assert_eq!(order.ready([29, 7]), None);
        assert_eq!(order.ready([30, 6]), None);
        assert_eq!(order.ready([30, 7]), Some(a));
        assert!(!order.publish(b));
        assert!(order.publish(a));
        assert_eq!(order.published(), 1);
        assert_eq!(order.ready([30, 7]), None);
        assert_eq!(order.ready([40, 0]), Some(b));
        assert!(order.publish(b));
        assert_eq!(order.next(), None);
        assert!(!order.publish(c));
        assert!(order.in_line(c, 13, [0, 0]));
        assert_eq!(order.ready([0, 0]), Some(c));
        assert!(order.publish(c));
        assert_eq!(order.published(), 3);
        assert!(order.all_in_line(3));
        assert!(order.all_in_line(99));
    }

    #[test]
    fn a_ticket_enters_the_line_once() {
        let mut order = Order::new();
        let a = order.issue();
        assert!(order.in_line(a, 5, [9, 0]));
        assert!(!order.in_line(a, 6, [10, 0]));
        assert_eq!(order.next(), Some((a, 5, [9, 0])));
        assert!(!order.in_line(a + 1, 6, [10, 0]));
        assert!(order.publish(a));
        assert!(!order.in_line(a, 6, [10, 0]));
    }

    #[test]
    fn a_list_waits_on_the_card_only_for_tickets_not_shown() {
        assert!(!card_waits(0, 0));
        assert!(!card_waits(3, 3));
        assert!(!card_waits(3, 5));
        assert!(card_waits(4, 3));
        assert!(ran_to([0, 0], [0, 0]));
        assert!(ran_to([5, 0], [5, 0]));
        assert!(!ran_to([5, 3], [5, 2]));
        assert!(ran_to([5, 3], [9, u64::MAX]));
    }

    fn step(rng: &mut u64) -> u64 {
        *rng ^= *rng << 13;
        *rng ^= *rng >> 7;
        *rng ^= *rng << 17;
        *rng
    }

    #[derive(Clone, Copy, Debug)]
    enum Event {
        Bake(u64),
        Other(u64),
        Gate,
    }

    fn run(events: &[Event]) -> (Option<u64>, Option<u64>) {
        let slot = (0x1000usize, 7u32);
        let mut waited_made = Some(0u64);
        let mut ordered_made = Some(0u64);
        let mut slots = Slots::default();
        let mut pending: VecDeque<Option<(u64, u64)>> = VecDeque::new();
        for &event in events {
            match event {
                Event::Bake(key) => {
                    if waited_made != Some(key) {
                        waited_made = Some(key);
                    }
                    pending.push_back(slots.prepare(slot, key, ordered_made).map(|seq| (seq, key)));
                }
                Event::Other(key) => {
                    waited_made = Some(key);
                    ordered_made = Some(key);
                    slots.touched(slot, None);
                }
                Event::Gate => {
                    if let Some(Some((seq, key))) = pending.pop_front()
                        && slots.gate(slot, seq)
                    {
                        ordered_made = Some(key);
                        slots.touched(slot, Some(seq));
                    }
                }
            }
        }
        while let Some(next) = pending.pop_front() {
            if let Some((seq, key)) = next
                && slots.gate(slot, seq)
            {
                ordered_made = Some(key);
                slots.touched(slot, Some(seq));
            }
        }
        assert_eq!(slots.len(), 0, "{events:?}");
        (waited_made, ordered_made)
    }

    #[test]
    fn a_slot_ends_as_it_did_when_bakes_waited_for_the_card() {
        use Event::{Bake, Gate, Other};
        let cases: [&[Event]; 9] = [
            &[Bake(1), Gate],
            &[Bake(1), Bake(1), Other(9), Gate, Gate],
            &[Bake(1), Other(9), Bake(1), Gate, Gate],
            &[Bake(1), Bake(2), Gate, Other(9), Bake(1), Gate, Gate],
            &[Bake(1), Bake(2), Bake(1), Gate, Gate, Gate],
            &[Bake(1), Other(1), Gate, Bake(1), Gate],
            &[Bake(1), Other(0), Gate],
            &[Bake(1), Bake(2), Other(9), Gate, Gate],
            &[Bake(1), Gate, Other(9), Bake(2), Other(2), Gate, Bake(3), Gate],
        ];
        for case in cases {
            let (waited, ordered) = run(case);
            assert_eq!(waited, ordered, "{case:?}");
        }
        let mut rng = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..20_000 {
            let len = 1 + step(&mut rng) % 14;
            let mut events = Vec::new();
            let mut open = 0;
            for _ in 0..len {
                match step(&mut rng) % 5 {
                    0 | 1 => {
                        events.push(Bake(1 + step(&mut rng) % 3));
                        open += 1;
                    }
                    2 => events.push(Other(step(&mut rng) % 4)),
                    _ if open > 0 => {
                        events.push(Gate);
                        open -= 1;
                    }
                    _ => {}
                }
            }
            let (waited, ordered) = run(&events);
            assert_eq!(waited, ordered, "{events:?}");
        }
    }

    #[test]
    fn a_slot_whose_showing_is_on_its_way_counts_as_shown_until_something_else_writes_it() {
        let slot = (0x2000usize, 3u32);
        let mut slots = Slots::default();
        assert!(!slots.shows(slot, 5));
        let seq = slots.prepare(slot, 5, Some(0)).unwrap();
        assert!(slots.shows(slot, 5));
        assert!(!slots.shows(slot, 6));
        assert_eq!(slots.prepare(slot, 5, Some(0)), None);
        assert_eq!(slots.len(), 1);
        slots.touched(slot, None);
        assert!(!slots.shows(slot, 5));
        assert!(!slots.gate(slot, seq));
        assert_eq!(slots.len(), 0);
        assert_eq!(slots.prepare(slot, 5, Some(5)), None);
        assert_eq!(slots.len(), 0);
    }

    #[test]
    fn a_gate_that_unmakes_another_slot_leaves_that_slots_later_showing_alone() {
        let (a, b) = ((0x3000usize, 1u32), (0x3000usize, 2u32));
        let mut slots = Slots::default();
        let first = slots.prepare(a, 5, Some(0)).unwrap();
        let second = slots.prepare(b, 6, Some(0)).unwrap();
        assert!(slots.gate(a, first));
        slots.touched(b, Some(first));
        assert!(slots.shows(b, 6));
        assert!(slots.gate(b, second));
        assert_eq!(slots.len(), 0);
        let third = slots.prepare(b, 7, Some(6)).unwrap();
        slots.touched(b, None);
        assert!(!slots.gate(b, third));
        assert_eq!(slots.len(), 0);
    }

    #[test]
    fn the_line_says_bakes_a_frame_and_the_waits() {
        let mut s = [0u64; STATS];
        assert_eq!(format(s, 30.0, false), None);
        s[BAKES] = 60;
        s[LOCK_US] = 30_000;
        s[CARD_US] = 600_000;
        s[HELD_US] = 90_000;
        let line = format(s, 30.0, false).unwrap();
        assert!(line.starts_with("decoration bakes: 2.00 a frame (60 in all), 21.00 ms a frame waited on the CPU (1.00 for the bakes' mutex, 20.00 for"), "{line}");
        assert!(line.contains("10.50 ms a bake"), "{line}");
        assert!(line.ends_with("3.00 ms a frame holding the mutex (1.50 ms a bake)"), "{line}");
        s[TICKETS] = 50;
        s[GATE_US] = 5_000;
        s[CARD_WAITS] = 40;
        let line = format(s, 30.0, true).unwrap();
        assert!(line.contains("50 tickets"), "{line}");
        assert!(line.contains("40 waits put in the card's queue"), "{line}");
        assert!(line.contains("the gate opened 0.10 ms after"), "{line}");
    }

    #[cfg(windows)]
    #[test]
    fn work_behind_a_wait_of_the_queue_runs_only_once_the_gate_is_opened() {
        let Ok(adapter) = warp_adapter() else { return };
        unsafe {
            let mut device: Option<ID3D12Device5> = None;
            if D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).is_err() {
                return;
            }
            let device = device.unwrap();
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
                .unwrap();
            let gate: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let done: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            queue.Signal(&done, 1).unwrap();
            queue.Wait(&gate, 1).unwrap();
            queue.Signal(&done, 2).unwrap();
            queue.Wait(&gate, 2).unwrap();
            queue.Signal(&done, 3).unwrap();
            let event = CreateEventW(None, false, false, None).unwrap();
            done.SetEventOnCompletion(1, event).unwrap();
            WaitForSingleObject(event, 5000);
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert_eq!(done.GetCompletedValue(), 1);
            gate.Signal(1).unwrap();
            done.SetEventOnCompletion(2, event).unwrap();
            WaitForSingleObject(event, 5000);
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert_eq!(done.GetCompletedValue(), 2);
            gate.Signal(2).unwrap();
            done.SetEventOnCompletion(3, event).unwrap();
            WaitForSingleObject(event, 5000);
            assert_eq!(done.GetCompletedValue(), 3);
            queue.Wait(&gate, 2).unwrap();
            queue.Signal(&done, 4).unwrap();
            done.SetEventOnCompletion(4, event).unwrap();
            WaitForSingleObject(event, 5000);
            assert_eq!(done.GetCompletedValue(), 4);
        }
    }
}
