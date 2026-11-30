use std::collections::VecDeque;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::core::Interface;

use super::*;

pub(crate) const TITLE: u8 = 0;
pub(crate) const PRELUDE: u8 = 1;
pub(crate) const CHECK: u8 = 2;
pub(crate) const OWN: u8 = 3;
pub(crate) const SYNC: u8 = 4;
pub(crate) const FETCH: u8 = 5;
pub(crate) const OTHER: u8 = 6;
const KINDS: usize = 7;
const KIND_NAMES: [&str; KINDS] = [
    "the title's lists",
    "preludes",
    "compares of copies in the card's memory",
    "lists of steps on the card",
    "copies in the card's memory brought up to date",
    "fetches of pieces",
    "others",
];

const STAMPS: usize = 4096;
const LONG_MS: f64 = 0.5;

const UNTIMED: usize = 0;
const TIMED: usize = 1;
const COUNTED: usize = 2;
const CLASS_NAMES: [&str; 3] = ["frames without the card rank", "frames the card rank stamps", "frames the card rank counts work in"];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Setting {
    pub(crate) lists: bool,
    pub(crate) all: bool,
}

pub(crate) fn setting_for(value: Option<&str>, rank: bool) -> Option<Setting> {
    match value.map(str::trim) {
        Some("0") => None,
        Some("lists") => Some(Setting { lists: true, all: true }),
        Some("rank-lists") => Some(Setting { lists: true, all: false }),
        Some("") | None if rank => Some(Setting { lists: false, all: false }),
        Some("") | None => None,
        Some(_) => Some(Setting { lists: false, all: true }),
    }
}

fn setting() -> Option<Setting> {
    static S: OnceLock<Option<Setting>> = OnceLock::new();
    *S.get_or_init(|| {
        let s = setting_for(std::env::var("VAEL_CARD_GAPS").ok().as_deref(), crate::cardrank::on());
        if let Some(s) = s {
            tracing::info!(
                lists = s.lists,
                every_frame = s.all,
                "the card's frame is stamped at the edges of every send to the queue (VAEL_CARD_GAPS)"
            );
        }
        s
    })
}

pub(crate) fn class_for(rank_mode: u8, all: bool) -> Option<usize> {
    match rank_mode {
        crate::cardrank::TIMED => Some(TIMED),
        crate::cardrank::COUNTED => Some(COUNTED),
        _ if all => Some(UNTIMED),
        _ => None,
    }
}

static CLASS: AtomicU8 = AtomicU8::new(u8::MAX);

fn class_now() -> Option<usize> {
    match CLASS.load(Ordering::Relaxed) {
        u8::MAX => None,
        c => Some(usize::from(c)),
    }
}

pub(crate) fn qpc() -> u64 {
    let mut ticks = 0;
    unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut ticks) };
    ticks as u64
}

fn qpc_frequency() -> u64 {
    static F: OnceLock<u64> = OnceLock::new();
    *F.get_or_init(|| {
        let mut f = 0;
        unsafe { windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut f) };
        (f as u64).max(1)
    })
}

struct Kit {
    lists: Vec<ID3D12CommandList>,
    back: *mut u64,
    frequency: u64,
    _kept: (ID3D12CommandAllocator, ID3D12QueryHeap, ID3D12Resource),
}

unsafe impl Send for Kit {}
unsafe impl Sync for Kit {}

fn kit() -> Option<&'static Kit> {
    static KIT: OnceLock<Option<Kit>> = OnceLock::new();
    KIT.get_or_init(|| {
        let host = host()?;
        match make_kit(host) {
            Ok(kit) => Some(kit),
            Err(e) => {
                tracing::warn!(error = %e, "no stamps for the card's frame (VAEL_CARD_GAPS)");
                None
            }
        }
    })
    .as_ref()
}

fn make_kit(host: &Host) -> windows::core::Result<Kit> {
    let empty = || windows::core::Error::from(windows::Win32::Foundation::E_OUTOFMEMORY);
    let back = host.read_back_buffer(8 * STAMPS as u64).ok_or_else(empty)?;
    let desc = D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: STAMPS as u32, NodeMask: 0 };
    unsafe {
        let mut data = std::ptr::null_mut();
        back.Map(0, None, Some(&mut data))?;
        std::ptr::write_bytes(data.cast::<u8>(), 0, 8 * STAMPS);
        let mut heap: Option<ID3D12QueryHeap> = None;
        host.device.CreateQueryHeap(&desc, &mut heap)?;
        let heap = heap.ok_or_else(windows::core::Error::empty)?;
        crate::cardbytes::queries(&heap, &desc);
        let allocator: ID3D12CommandAllocator = host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
        let mut lists = Vec::with_capacity(STAMPS);
        for at in 0..STAMPS as u32 {
            let list: ID3D12GraphicsCommandList = host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
            list.EndQuery(&heap, D3D12_QUERY_TYPE_TIMESTAMP, at);
            list.ResolveQueryData(&heap, D3D12_QUERY_TYPE_TIMESTAMP, at, 1, &back, u64::from(at) * 8);
            list.Close()?;
            lists.push(list.cast()?);
        }
        let frequency = host.queue.GetTimestampFrequency()?;
        Ok(Kit { lists, back: data.cast(), frequency, _kept: (allocator, heap, back) })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Ecl {
    pub(crate) submission: u64,
    pub(crate) sent: f64,
    pub(crate) returned: f64,
    pub(crate) stamps: Vec<f64>,
    pub(crate) kinds: Vec<u8>,
    pub(crate) class: usize,
    pub(crate) after_unstamped: bool,
    pub(crate) title: usize,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Acc {
    pub(crate) busy: [f64; KINDS],
    pub(crate) titles: [f64; super::two_queues::BY_KIND],
    pub(crate) idle: f64,
    pub(crate) calling: f64,
    pub(crate) present: f64,
    pub(crate) parts: f64,
    pub(crate) waiting: f64,
    pub(crate) overlap: f64,
    pub(crate) unknown_gaps: u64,
    pub(crate) long_gaps: u64,
    pub(crate) longest: f64,
    pub(crate) sends: u64,
    pub(crate) lists: u64,
    pub(crate) frames: u64,
    pub(crate) wall: f64,
}

pub(crate) fn ecl_kind(kinds: &[u8]) -> u8 {
    if kinds.contains(&TITLE) {
        TITLE
    } else if kinds.contains(&OWN) {
        OWN
    } else {
        kinds.first().copied().unwrap_or(OTHER)
    }
}

pub(crate) fn segments(kinds: &[u8], n: usize, per_list: bool) -> (Vec<usize>, Vec<u8>) {
    if kinds.len() != n || n == 0 {
        return (vec![0, n], vec![kinds.first().copied().unwrap_or(OTHER)]);
    }
    if per_list {
        return ((0..=n).collect(), kinds.to_vec());
    }
    let mut bounds = vec![0];
    let mut out = Vec::new();
    let mut from = 0;
    for i in 1..=n {
        if i == n || (kinds[i] == CHECK) != (kinds[i - 1] == CHECK) {
            out.push(if kinds[from] == CHECK { CHECK } else { ecl_kind(&kinds[from..i]) });
            bounds.push(i);
            from = i;
        }
    }
    (bounds, out)
}

pub(crate) fn add(acc: &mut Acc, prev: Option<&Ecl>, e: &Ecl, presents: &[f64], long: f64) {
    let (Some(&first), Some(&last)) = (e.stamps.first(), e.stamps.last()) else {
        return;
    };
    acc.sends += 1;
    acc.lists += e.kinds.len() as u64;
    if e.stamps.len() == e.kinds.len() + 1 {
        for (i, k) in e.kinds.iter().enumerate() {
            let t = (e.stamps[i + 1] - e.stamps[i]).max(0.0);
            acc.busy[usize::from(*k).min(KINDS - 1)] += t;
            if *k == TITLE {
                acc.titles[e.title.min(super::two_queues::BY_KIND - 1)] += t;
            }
        }
    } else {
        let k = ecl_kind(&e.kinds);
        acc.busy[usize::from(k).min(KINDS - 1)] += (last - first).max(0.0);
        if k == TITLE {
            acc.titles[e.title.min(super::two_queues::BY_KIND - 1)] += (last - first).max(0.0);
        }
    }
    let Some(prev) = prev.filter(|_| !e.after_unstamped) else {
        acc.unknown_gaps += 1;
        return;
    };
    let Some(&end) = prev.stamps.last() else {
        acc.unknown_gaps += 1;
        return;
    };
    let gap = first - end;
    if gap < 0.0 {
        acc.overlap += -gap;
        return;
    }
    let idle = (e.sent - end).clamp(0.0, gap);
    let calling = (e.returned - end.max(e.sent)).clamp(0.0, gap - idle);
    let rest = gap - idle - calling;
    acc.idle += idle;
    acc.calling += calling;
    if presents.iter().any(|&p| p > prev.sent && p <= e.sent) {
        acc.present += rest;
    } else if e.submission != 0 && e.submission == prev.submission {
        acc.parts += rest;
    } else {
        acc.waiting += rest;
    }
    if gap > long {
        acc.long_gaps += 1;
    }
    acc.longest = acc.longest.max(gap);
}

pub(crate) fn text(class: usize, a: &Acc, ticks_per_ms: f64, unstamped: u64, lists: bool) -> String {
    let f = a.frames.max(1) as f64;
    let ms = |t: f64| t / ticks_per_ms / f;
    let busy: f64 = a.busy.iter().sum();
    let kinds: Vec<String> = a
        .busy
        .iter()
        .enumerate()
        .filter(|(_, t)| **t > 0.0)
        .map(|(k, t)| format!("{} {:.2}", KIND_NAMES[k], ms(*t)))
        .collect();
    let titles: Vec<String> = a
        .titles
        .iter()
        .enumerate()
        .filter(|(_, t)| **t > 0.0)
        .map(|(k, t)| format!("{} {:.2}", super::two_queues::KIND_NAMES[k], ms(*t)))
        .collect();
    let waiting = a.calling + a.present + a.parts + a.waiting;
    let wall = a.wall / f;
    let counted = ms(busy) + ms(a.idle) + ms(waiting) - ms(a.overlap);
    format!(
        "the card's frame by its own clock (VAEL_CARD_GAPS, stamps at the edges of every send to the queue and before the \
         compares{}), {}: {} frames, {wall:.1} ms a frame from present to present; on the card a frame: {:.1} ms running \
         what we sent ({}; the title's lists by the title queue they came from: {}), {:.1} ms with nothing of ours sent yet (the card idle, the CPU late), {:.1} ms sent and not begun \
         yet ({:.1} of it before the send call returned; after it {:.1} with a present between, {:.1} between the sends of \
         one submission, {:.1} else: the system's scheduling, other processes or paging), {:.1} ms where a send began before \
         the one before it ended (taken off); {:.1} ms of the frame not in these (sends not stamped, the sampled frames' \
         edges); {:.1} sends and {:.1} parts a frame, {:.1} gaps a frame over {LONG_MS} ms, the longest {:.2} ms, {} gaps not \
         known (after a send not stamped), {unstamped} sends not stamped for want of free stamps; the title's waits on its \
         queues are held on the CPU, none waits on the card",
        if lists { "; =lists: between every list too, which adds that many boundaries" } else { "" },
        CLASS_NAMES[class.min(2)],
        a.frames,
        ms(busy),
        if kinds.is_empty() { "nothing".to_owned() } else { kinds.join(", ") },
        if titles.is_empty() { "none".to_owned() } else { titles.join(", ") },
        ms(a.idle),
        ms(waiting),
        ms(a.calling),
        ms(a.present),
        ms(a.parts),
        ms(a.waiting),
        ms(a.overlap),
        wall - counted,
        a.sends as f64 / f,
        a.lists as f64 / f,
        a.long_gaps as f64 / f,
        a.longest / ticks_per_ms,
        a.unknown_gaps,
    )
}

struct Pending {
    submission: u64,
    sent: u64,
    returned: u64,
    slots: Vec<usize>,
    kinds: Vec<u8>,
    class: usize,
    after_unstamped: bool,
    title: usize,
}

#[derive(Default)]
struct State {
    next: usize,
    used: Vec<bool>,
    pending: VecDeque<Pending>,
    broken: bool,
    unstamped: u64,
    presents: VecDeque<u64>,
    prev: Option<Ecl>,
    acc: [Acc; 3],
    last_present: Option<(u64, Option<usize>)>,
}

impl State {
    fn take(&mut self, n: usize) -> Option<Vec<usize>> {
        if self.used.len() != STAMPS {
            self.used = vec![false; STAMPS];
        }
        let slots: Vec<usize> = (0..n).map(|i| (self.next + i) % STAMPS).collect();
        if n > STAMPS || slots.iter().any(|&s| self.used[s]) {
            return None;
        }
        for &s in &slots {
            self.used[s] = true;
        }
        self.next = (self.next + n) % STAMPS;
        Some(slots)
    }

    #[cfg(test)]
    fn free(&self) -> bool {
        self.used.iter().all(|u| !u)
    }
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn state() -> std::sync::MutexGuard<'static, Option<State>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

fn plain(queue: &ID3D12CommandQueue, lists: &[Option<ID3D12CommandList>]) {
    unsafe { queue.ExecuteCommandLists(lists) }
}

pub(crate) fn send_on(compute: bool, queue: &ID3D12CommandQueue, lists: &[Option<ID3D12CommandList>], kinds: &[u8], submission: u64) {
    if compute {
        return plain(queue, lists);
    }
    send(queue, lists, kinds, submission)
}

pub(crate) fn send(queue: &ID3D12CommandQueue, lists: &[Option<ID3D12CommandList>], kinds: &[u8], submission: u64) {
    let Some(s) = setting() else {
        return plain(queue, lists);
    };
    let Some(class) = class_now() else {
        if let Some(st) = state().as_mut() {
            st.broken = true;
        }
        return plain(queue, lists);
    };
    let Some(kit) = kit() else {
        return plain(queue, lists);
    };
    let mut guard = state();
    send_with(kit, guard.get_or_insert_with(State::default), s.lists, class, queue, lists, kinds, submission);
}

#[allow(clippy::too_many_arguments)]
fn send_with(
    kit: &Kit,
    st: &mut State,
    per_list: bool,
    class: usize,
    queue: &ID3D12CommandQueue,
    lists: &[Option<ID3D12CommandList>],
    kinds: &[u8],
    submission: u64,
) {
    let (bounds, kinds) = segments(kinds, lists.len(), per_list);
    let Some(slots) = st.take(bounds.len()) else {
        st.broken = true;
        st.unstamped += 1;
        return plain(queue, lists);
    };
    let mut all = Vec::with_capacity(lists.len() + slots.len());
    let mut at = 0;
    for (i, &bound) in bounds.iter().enumerate() {
        all.extend(lists[at..bound].iter().cloned());
        all.push(Some(kit.lists[slots[i]].clone()));
        at = bound;
    }
    let after_unstamped = std::mem::take(&mut st.broken);
    let sent = qpc();
    plain(queue, &all);
    let returned = qpc();
    let title = super::two_queues::title_index();
    st.pending.push_back(Pending { submission, sent, returned, slots, kinds, class, after_unstamped, title });
}

pub(crate) fn present_called(at: u64) {
    if setting().is_none() || class_now().is_none() {
        return;
    }
    if let Some(st) = state().as_mut() {
        st.presents.push_back(at);
    }
}

pub(crate) fn presented() {
    let Some(s) = setting() else {
        return;
    };
    let class = class_for(crate::cardrank::mode_now(), s.all);
    let now = qpc();
    {
        let mut guard = state();
        let st = guard.get_or_insert_with(State::default);
        if let Some((last, Some(was))) = st.last_present {
            st.acc[was].frames += 1;
            st.acc[was].wall += (now - last) as f64 * 1000.0 / qpc_frequency() as f64;
        }
        st.last_present = Some((now, class));
    }
    CLASS.store(class.map_or(u8::MAX, |c| c as u8), Ordering::Relaxed);
    harvest();
}

fn harvest() {
    let (Some(kit), Some(host)) = (kit(), host()) else {
        return;
    };
    let mut guard = state();
    if let Some(st) = guard.as_mut() {
        harvest_with(kit, &host.queue, st);
    }
}

fn harvest_with(kit: &Kit, queue: &ID3D12CommandQueue, st: &mut State) {
    if st.pending.is_empty() {
        return;
    }
    let (mut card0, mut qpc0) = (0, 0);
    if unsafe { queue.GetClockCalibration(&mut card0, &mut qpc0) }.is_err() {
        return;
    }
    let rate = kit.frequency as f64 / qpc_frequency() as f64;
    let on_card = |q: u64| card0 as f64 + (q as f64 - qpc0 as f64) * rate;
    let read = |slot: usize| unsafe { std::ptr::read_volatile(kit.back.add(slot)) };
    while let Some(p) = st.pending.front() {
        if p.slots.iter().any(|&s| read(s) == 0) {
            break;
        }
        let Some(p) = st.pending.pop_front() else {
            break;
        };
        let stamps: Vec<f64> = p.slots.iter().map(|&s| read(s) as f64).collect();
        for &s in &p.slots {
            unsafe { std::ptr::write_volatile(kit.back.add(s), 0) };
            st.used[s] = false;
        }
        let e = Ecl {
            submission: p.submission,
            sent: on_card(p.sent),
            returned: on_card(p.returned),
            stamps,
            kinds: p.kinds,
            class: p.class,
            after_unstamped: p.after_unstamped,
            title: p.title,
        };
        let oldest = st.prev.as_ref().map_or(e.sent, |prev| prev.sent.min(e.sent));
        while st.presents.front().is_some_and(|&q| on_card(q) < oldest) {
            st.presents.pop_front();
        }
        let presents: Vec<f64> = st.presents.iter().map(|&q| on_card(q)).collect();
        add(&mut st.acc[e.class], st.prev.as_ref(), &e, &presents, LONG_MS * kit.frequency as f64 / 1000.0);
        st.prev = Some(e);
    }
}

pub(crate) fn line() {
    if setting().is_none() {
        return;
    }
    harvest();
    let Some(kit) = kit() else {
        return;
    };
    let (acc, unstamped) = {
        let mut guard = state();
        let Some(st) = guard.as_mut() else {
            return;
        };
        (std::mem::take(&mut st.acc), std::mem::take(&mut st.unstamped))
    };
    let ticks_per_ms = kit.frequency as f64 / 1000.0;
    for (class, a) in acc.iter().enumerate() {
        if a.frames > 0 && a.sends > 0 {
            tracing::info!("{}", text(class, a, ticks_per_ms, unstamped, setting().is_some_and(|s| s.lists)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ecl(submission: u64, sent: f64, stamps: &[f64], kinds: &[u8]) -> Ecl {
        Ecl { submission, sent, returned: sent, stamps: stamps.to_vec(), kinds: kinds.to_vec(), class: TIMED, after_unstamped: false, title: 0 }
    }

    #[test]
    fn the_switch_reads_its_value_and_follows_the_rank() {
        assert_eq!(setting_for(None, false), None);
        assert_eq!(setting_for(None, true), Some(Setting { lists: false, all: false }));
        assert_eq!(setting_for(Some("0"), true), None);
        assert_eq!(setting_for(Some("1"), false), Some(Setting { lists: false, all: true }));
        assert_eq!(setting_for(Some("lists"), false), Some(Setting { lists: true, all: true }));
        assert_eq!(setting_for(Some("rank-lists"), true), Some(Setting { lists: true, all: false }));
        assert_eq!(class_for(crate::cardrank::TIMED, false), Some(TIMED));
        assert_eq!(class_for(crate::cardrank::COUNTED, false), Some(COUNTED));
        assert_eq!(class_for(crate::cardrank::UNSAMPLED, false), None);
        assert_eq!(class_for(crate::cardrank::UNSAMPLED, true), Some(UNTIMED));
    }

    #[test]
    fn a_gap_is_idle_until_the_send_and_waiting_after_it() {
        let mut acc = Acc::default();
        let a = ecl(1, 0.0, &[10.0, 50.0], &[TITLE]);
        let b = ecl(2, 60.0, &[75.0, 100.0], &[SYNC]);
        add(&mut acc, None, &a, &[], 5.0);
        add(&mut acc, Some(&a), &b, &[], 5.0);
        assert_eq!(acc.busy[usize::from(TITLE)], 40.0);
        assert_eq!(acc.busy[usize::from(SYNC)], 25.0);
        assert_eq!(acc.idle, 10.0);
        assert_eq!(acc.waiting, 15.0);
        assert_eq!(acc.unknown_gaps, 1);
        assert_eq!(acc.long_gaps, 1);
        assert_eq!(acc.longest, 25.0);
        assert_eq!(acc.sends, 2);
    }

    #[test]
    fn a_gap_sent_before_the_card_got_there_is_all_waiting_and_named_by_what_lies_between() {
        let a = ecl(4, 0.0, &[10.0, 50.0], &[TITLE]);
        let mut acc = Acc::default();
        add(&mut acc, Some(&a), &ecl(4, 20.0, &[53.0, 60.0], &[TITLE]), &[], 5.0);
        assert_eq!((acc.idle, acc.parts, acc.waiting, acc.present), (0.0, 3.0, 0.0, 0.0));
        let mut acc = Acc::default();
        add(&mut acc, Some(&a), &ecl(5, 30.0, &[58.0, 60.0], &[TITLE]), &[25.0], 5.0);
        assert_eq!((acc.idle, acc.parts, acc.waiting, acc.present), (0.0, 0.0, 0.0, 8.0));
        let mut acc = Acc::default();
        add(&mut acc, Some(&a), &ecl(5, 30.0, &[58.0, 60.0], &[TITLE]), &[-1.0, 31.0], 5.0);
        assert_eq!((acc.idle, acc.parts, acc.waiting, acc.present), (0.0, 0.0, 8.0, 0.0));
        let mut acc = Acc::default();
        add(&mut acc, Some(&a), &ecl(5, 30.0, &[45.0, 60.0], &[TITLE]), &[], 5.0);
        assert_eq!((acc.overlap, acc.idle, acc.waiting), (5.0, 0.0, 0.0));
        let mut acc = Acc::default();
        let mut b = ecl(5, 30.0, &[58.0, 60.0], &[TITLE]);
        b.after_unstamped = true;
        add(&mut acc, Some(&a), &b, &[], 5.0);
        assert_eq!((acc.unknown_gaps, acc.waiting), (1, 0.0));
    }

    #[test]
    fn stamps_between_lists_give_each_kind_its_time() {
        let mut acc = Acc::default();
        add(&mut acc, None, &ecl(1, 0.0, &[0.0, 2.0, 12.0, 13.0], &[PRELUDE, TITLE, CHECK]), &[], 5.0);
        assert_eq!(acc.busy[usize::from(PRELUDE)], 2.0);
        assert_eq!(acc.busy[usize::from(TITLE)], 10.0);
        assert_eq!(acc.busy[usize::from(CHECK)], 1.0);
        assert_eq!(acc.lists, 3);
        let mut acc = Acc::default();
        add(&mut acc, None, &ecl(1, 0.0, &[0.0, 13.0], &[TITLE]), &[], 5.0);
        assert_eq!(acc.busy[usize::from(TITLE)], 13.0);
        let mut compute = ecl(2, 0.0, &[0.0, 2.0, 9.0], &[PRELUDE, TITLE]);
        compute.title = 1;
        add(&mut acc, None, &compute, &[], 5.0);
        assert_eq!(acc.titles, [13.0, 7.0, 0.0, 0.0]);
        assert_eq!(ecl_kind(&[PRELUDE, TITLE, CHECK]), TITLE);
        assert_eq!(ecl_kind(&[PRELUDE, OWN]), OWN);
        assert_eq!(ecl_kind(&[SYNC]), SYNC);
        assert_eq!(ecl_kind(&[]), OTHER);
    }

    #[test]
    fn the_time_inside_the_send_call_is_its_own() {
        let a = ecl(1, 0.0, &[10.0, 50.0], &[TITLE]);
        let mut b = ecl(2, 45.0, &[70.0, 80.0], &[TITLE]);
        b.returned = 62.0;
        let mut acc = Acc::default();
        add(&mut acc, Some(&a), &b, &[], 5.0);
        assert_eq!((acc.idle, acc.calling, acc.waiting), (0.0, 12.0, 8.0));
        let mut b = ecl(2, 55.0, &[70.0, 80.0], &[TITLE]);
        b.returned = 90.0;
        let mut acc = Acc::default();
        add(&mut acc, Some(&a), &b, &[], 5.0);
        assert_eq!((acc.idle, acc.calling, acc.waiting), (5.0, 15.0, 0.0));
    }

    #[test]
    fn edges_go_around_each_send_and_before_its_compares() {
        assert_eq!(segments(&[PRELUDE, TITLE, PRELUDE, TITLE, CHECK], 5, false), (vec![0, 4, 5], vec![TITLE, CHECK]));
        assert_eq!(segments(&[TITLE, TITLE], 2, false), (vec![0, 2], vec![TITLE]));
        assert_eq!(segments(&[SYNC], 1, false), (vec![0, 1], vec![SYNC]));
        assert_eq!(segments(&[CHECK], 1, false), (vec![0, 1], vec![CHECK]));
        assert_eq!(segments(&[PRELUDE, TITLE, CHECK], 3, true), (vec![0, 1, 2, 3], vec![PRELUDE, TITLE, CHECK]));
        assert_eq!(segments(&[], 3, false), (vec![0, 3], vec![OTHER]));
        assert_eq!(segments(&[FETCH, FETCH], 3, true), (vec![0, 3], vec![FETCH]));
    }

    #[test]
    fn on_the_card_a_pause_between_two_sends_is_idle() {
        let Some(host) = host() else {
            return;
        };
        let Some(kit) = kit() else {
            return;
        };
        let list = || -> Option<ID3D12CommandList> {
            let allocator: ID3D12CommandAllocator = unsafe { host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.ok()?;
            let list: ID3D12GraphicsCommandList =
                unsafe { host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None) }.ok()?;
            unsafe { list.Close() }.ok()?;
            std::mem::forget(allocator);
            list.cast().ok()
        };
        let (Some(a), Some(b)) = (list(), list()) else {
            return;
        };
        let queue: ID3D12CommandQueue =
            unsafe { host.device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() }) }
                .unwrap();
        let fence: ID3D12Fence = unsafe { host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.unwrap();
        let wait = |value: u64| unsafe {
            queue.Signal(&fence, value).unwrap();
            fence.SetEventOnCompletion(value, windows::Win32::Foundation::HANDLE::default()).unwrap();
        };
        let mut st = State::default();
        send_with(kit, &mut st, false, TIMED, &queue, &[Some(a.clone())], &[TITLE], 1);
        wait(1);
        let paused = std::time::Instant::now();
        while paused.elapsed() < std::time::Duration::from_millis(5) {
            std::hint::spin_loop();
        }
        send_with(kit, &mut st, false, TIMED, &queue, &[Some(b.clone()), Some(a)], &[TITLE, CHECK], 2);
        wait(2);
        harvest_with(kit, &queue, &mut st);
        assert!(st.pending.is_empty());
        assert!(st.free(), "every stamp is free again");
        let acc = &st.acc[TIMED];
        let ms = |t: f64| t * 1000.0 / kit.frequency as f64;
        assert_eq!((acc.sends, acc.lists, acc.unknown_gaps, acc.overlap), (2, 3, 1, 0.0), "{acc:?}");
        assert!((4.5..30.0).contains(&ms(acc.idle)), "idle {} ms: {acc:?}", ms(acc.idle));
        assert!(ms(acc.calling + acc.waiting + acc.present + acc.parts) < 5.0, "{acc:?}");
        assert!(ms(acc.busy.iter().sum()) < 5.0, "{acc:?}");
    }

    #[test]
    fn the_line_adds_up_to_the_frame() {
        let mut acc = Acc::default();
        let a = ecl(1, 0.0, &[0.0, 40.0], &[TITLE]);
        let b = ecl(2, 45.0, &[50.0, 90.0], &[TITLE]);
        add(&mut acc, None, &a, &[], 5.0);
        add(&mut acc, Some(&a), &b, &[], 5.0);
        acc.frames = 1;
        acc.wall = 0.1;
        let t = text(TIMED, &acc, 1000.0, 0, false);
        assert!(t.contains("frames the card rank stamps: 1 frames, 0.1 ms a frame"), "{t}");
        assert!(t.contains("0.1 ms running what we sent (the title's lists 0.08; the title's lists by the title queue they came from: direct 0.08)"), "{t}");
        assert!(t.contains("0.0 ms of the frame not in these"), "{t}");
        assert!(t.contains("2.0 sends and 2.0 parts a frame"), "{t}");
    }
}
