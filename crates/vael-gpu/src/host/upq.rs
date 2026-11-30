use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;

const RING: u64 = 128 << 20;

pub(super) const PIECE: u64 = RING;

#[derive(Default)]
struct Places {
    size: u64,
    head: u64,
    tail: u64,
    held: std::collections::VecDeque<(u64, u64, bool)>,
    next: u64,
}

impl Places {
    fn take(&mut self, need: u64) -> Option<(u64, u64)> {
        if need == 0 || need > self.size {
            return None;
        }
        let mut start = self.head;
        if start % self.size + need > self.size {
            start = start.next_multiple_of(self.size);
        }
        if start + need - self.tail > self.size {
            return None;
        }
        self.next += 1;
        self.held.push_back((self.next, start + need, false));
        self.head = start + need;
        Some((self.next, start % self.size))
    }

    fn give_back(&mut self, id: u64) {
        if let Some(place) = self.held.iter_mut().find(|p| p.0 == id) {
            place.2 = true;
        }
        while let Some(&(_, end, true)) = self.held.front() {
            self.tail = end;
            self.held.pop_front();
        }
        if self.held.is_empty() {
            self.tail = self.head;
        }
    }

    #[cfg(test)]
    fn idle(&self) -> bool {
        self.held.is_empty()
    }
}

pub(super) struct Slot {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    bounce: ID3D12Resource,
    at: u64,
    place: u64,
}

unsafe impl Send for Slot {}

impl Slot {
    pub(super) fn bounce(&self) -> (&ID3D12Resource, u64) {
        (&self.bounce, self.at)
    }
}

struct Queue {
    queue: ID3D12CommandQueue,
    fence: ID3D12Fence,
    sent: u64,
    lists: Vec<(ID3D12CommandAllocator, ID3D12GraphicsCommandList)>,
    ring: Option<ID3D12Resource>,
    places: Places,
}

unsafe impl Send for Queue {}

static QUEUE: Mutex<Option<Option<Queue>>> = Mutex::new(None);

pub(super) static STATS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

fn make_queue(device: &ID3D12Device) -> Option<Queue> {
    let made = unsafe {
        (|| -> windows::core::Result<Queue> {
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_COPY,
                Priority: D3D12_COMMAND_QUEUE_PRIORITY_HIGH.0,
                ..Default::default()
            })?;
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            Ok(Queue { queue, fence, sent: 0, lists: Vec::new(), ring: None, places: Places::default() })
        })()
    };
    match made {
        Ok(q) => {
            super::name(&q.queue, || "copies in the card's memory: up queue".into());
            Some(q)
        }
        Err(e) => {
            tracing::warn!(error = %e, "no copy queue for what goes up to copies in the card's memory: it goes on the drawing queue");
            None
        }
    }
}

fn make_list(device: &ID3D12Device) -> Option<(ID3D12CommandAllocator, ID3D12GraphicsCommandList)> {
    unsafe {
        (|| -> windows::core::Result<(ID3D12CommandAllocator, ID3D12GraphicsCommandList)> {
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)?;
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None)?;
            list.Close()?;
            Ok((allocator, list))
        })()
        .ok()
    }
}

static MAKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

static TRIED: AtomicU64 = AtomicU64::new(0);

const TRY_EVERY: u64 = 120;

fn make_ring_ahead() {
    let frame = crate::frame::current();
    let tried = TRIED.load(Relaxed);
    if tried != 0 && frame < tried + TRY_EVERY || MAKING.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    TRIED.store(frame.max(1), Relaxed);
    let spawned = std::thread::Builder::new().name("vael-up-ring".into()).spawn(|| {
        super::memwait::off_the_frame_path();
        let made = if crate::residency::critical_commit() { None } else { super::host().and_then(make_ring) };
        let placed = made.is_some_and(|ring| {
            let mut guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            match guard.as_mut().and_then(Option::as_mut) {
                Some(q) if q.ring.is_none() => {
                    q.ring = Some(ring);
                    q.places = Places { size: RING, ..Places::default() };
                    true
                }
                _ => {
                    drop(guard);
                    super::retire_resource(ring);
                    false
                }
            }
        });
        if !placed {
            MAKING.store(false, std::sync::atomic::Ordering::Release);
        }
    });
    if spawned.is_err() {
        MAKING.store(false, std::sync::atomic::Ordering::Release);
    }
}

fn make_ring(host: &'static super::Host) -> Option<ID3D12Resource> {
    let _at = super::memwait::at(super::memwait::SITE_SENDS);
    let made = host.uav_buffer(RING)?;
    crate::cardbytes::resource(&made, crate::cardbytes::STEPS);
    crate::keepcard::keep(&host.device, &made, RING);
    super::name(&made, || format!("copies in the card's memory: what goes up, {} MB", RING >> 20));
    Some(made)
}

fn room(q: &mut Queue, total: u64) -> Option<(ID3D12Resource, u64, u64)> {
    let Some(ring) = q.ring.clone() else {
        make_ring_ahead();
        return None;
    };
    match q.places.take(total) {
        Some((place, at)) => Some((ring, at, place)),
        None => {
            STATS[5].fetch_add(1, Relaxed);
            None
        }
    }
}

pub(super) type Range<'a> = (&'a ID3D12Resource, u64, &'a ID3D12Resource, u64);

pub(super) unsafe fn send(
    host: &super::Host,
    drawing: &ID3D12CommandQueue,
    ranges: &[Range<'_>],
    mut record: impl FnMut(usize, &ID3D12Resource, u64),
) -> Option<Slot> {
    let total: u64 = ranges.iter().map(|r| r.3.next_multiple_of(256)).sum();
    if total == 0 || total > PIECE || super::send::on_card() || !behind_others(super::submissions()) {
        STATS[3].fetch_add(1, Relaxed);
        return None;
    }
    let mut guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(q) = guard.get_or_insert_with(|| make_queue(&host.device)).as_mut() else {
        STATS[3].fetch_add(1, Relaxed);
        return None;
    };
    let Some((bounce, base, place)) = room(q, total) else {
        STATS[3].fetch_add(1, Relaxed);
        return None;
    };
    let Some((allocator, list)) = q.lists.pop().or_else(|| make_list(&host.device)) else {
        q.places.give_back(place);
        STATS[3].fetch_add(1, Relaxed);
        return None;
    };
    let slot = Slot { allocator, list, bounce, at: base, place };
    let recorded = unsafe {
        (|| -> windows::core::Result<()> {
            slot.allocator.Reset()?;
            slot.list.Reset(&slot.allocator, None)?;
            let mut at = slot.at;
            let mut i = 0;
            while i < ranges.len() {
                let (_, offset, cpu, mut bytes) = ranges[i];
                let start_at = at;
                at += bytes.next_multiple_of(256);
                let cpu_raw = windows::core::Interface::as_raw(cpu);
                while i + 1 < ranges.len()
                    && bytes.is_multiple_of(256)
                    && windows::core::Interface::as_raw(ranges[i + 1].2) == cpu_raw
                    && ranges[i + 1].1 == offset + bytes
                {
                    i += 1;
                    let next_bytes = ranges[i].3;
                    bytes += next_bytes;
                    at += next_bytes.next_multiple_of(256);
                }
                slot.list.CopyBufferRegion(&slot.bounce, start_at, cpu, offset, bytes);
                i += 1;
            }
            slot.list.Close()?;
            q.queue.ExecuteCommandLists(&[Some(windows::core::Interface::cast(&slot.list)?)]);
            q.sent += 1;
            q.queue.Signal(&q.fence, q.sent)?;
            Ok(())
        })()
    };
    if let Err(e) = recorded {
        tracing::warn!(error = %e, "what goes up to copies in the card's memory could not go on the copy queue: as before");
        q.places.give_back(slot.place);
        q.lists.push((slot.allocator, slot.list));
        STATS[3].fetch_add(1, Relaxed);
        return None;
    }
    let fence = q.fence.clone();
    let sent = q.sent;
    drop(guard);
    if let Err(e) = unsafe { drawing.Wait(&fence, sent) } {
        tracing::warn!(error = %e, "the drawing queue could not wait for the up queue: waited on the CPU");
        STATS[4].fetch_add(1, Relaxed);
        let _ = unsafe { fence.SetEventOnCompletion(sent, windows::Win32::Foundation::HANDLE::default()) };
    }
    let mut at = slot.at;
    let mut total_bytes = 0u64;
    for (i, r) in ranges.iter().enumerate() {
        record(i, &slot.bounce, at);
        total_bytes += r.3;
        at += r.3.next_multiple_of(256);
    }
    STATS[0].fetch_add(1, Relaxed);
    STATS[1].fetch_add(total_bytes, Relaxed);
    STATS[2].fetch_add(ranges.len() as u64, Relaxed);
    Some(slot)
}

pub(super) fn ring_ahead(host: &super::Host) {
    static ASKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if super::send::on_card() || ASKED.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    let mut guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if guard.get_or_insert_with(|| make_queue(&host.device)).as_ref().is_some_and(|q| q.ring.is_none()) {
        drop(guard);
        make_ring_ahead();
    }
}

pub(super) unsafe fn send_windows(host: &super::Host, drawing: &ID3D12CommandQueue, memory: &ID3D12Resource, used: u64) -> Vec<Option<Slot>> {
    (0..used.div_ceil(PIECE))
        .map(|k| {
            let from = k * PIECE;
            let bytes = (used - from).min(PIECE);
            unsafe { send(host, drawing, &[(memory, from, memory, bytes)], |_, _, _| {}) }
        })
        .collect()
}

fn pieces<C: Copy, P: Copy>(ranges: &[(C, u64, P, u64)]) -> Vec<Vec<(C, u64, P, u64)>> {
    let mut pieces: Vec<Vec<(C, u64, P, u64)>> = Vec::new();
    let mut held = PIECE;
    for &(card, offset, cpu, bytes) in ranges {
        let mut done = 0;
        while done < bytes {
            if held == PIECE {
                pieces.push(Vec::new());
                held = 0;
            }
            let n = (bytes - done).min(PIECE - held);
            if let Some(piece) = pieces.last_mut() {
                piece.push((card, offset + done, cpu, n));
            }
            held = (held + n.next_multiple_of(256)).min(PIECE);
            done += n;
        }
    }
    pieces
}

pub(super) unsafe fn send_ranges(
    host: &super::Host,
    drawing: &ID3D12CommandQueue,
    ranges: &[Range<'_>],
    mut copy: impl FnMut(&ID3D12Resource, u64, &ID3D12Resource, u64, u64),
) -> Vec<Slot> {
    let mut slots = Vec::new();
    for piece in pieces(ranges) {
        let sent = unsafe {
            send(host, drawing, &piece, |i, bounce, at| {
                let (card, offset, _, bytes) = piece[i];
                copy(card, offset, bounce, at, bytes);
            })
        };
        match sent {
            Some(slot) => slots.push(slot),
            None => {
                for &(card, offset, cpu, bytes) in &piece {
                    copy(card, offset, cpu, offset, bytes);
                }
            }
        }
    }
    slots
}

fn behind_others((started, finished): (u64, u64)) -> bool {
    started > finished + 1
}

pub(super) fn give_back(slot: Slot) {
    let mut guard = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(Some(q)) = guard.as_mut() {
        q.places.give_back(slot.place);
        q.lists.push((slot.allocator, slot.list));
    }
}

#[cfg(test)]
pub(super) fn ring_idle() -> bool {
    QUEUE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(Option::as_ref).is_none_or(|q| q.places.idle())
}

pub(super) fn line(frames: f64) {
    let [subs, bytes, copies, before, waited, full] = [0, 1, 2, 3, 4, 5].map(|i| STATS[i].swap(0, Relaxed) as f64 / frames);
    let held: u64 = QUEUE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(Option::as_ref).map_or(0, |q| q.places.size);
    if subs + before > 0.0 {
        tracing::info!(
            "copies in the card's memory brought up on a copy queue per frame: {subs:.1} submissions, {copies:.0} ranges, {:.1} MB; \
             {before:.1} submissions sent up on the drawing queue (too big, nothing to send with, or {full:.1} with the up ring full), \
             {waited:.1} waited for on the CPU; the up ring {} MB of the card's memory, made once and used again",
            bytes / 1048576.0,
            held >> 20
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pieces_hold_at_most_a_piece_each_and_every_byte_once_in_order() {
        let mb = 1u64 << 20;
        let sizes = [380 * mb, 5, 256, 127 * mb + 7, PIECE, 1, 300, 3 * PIECE];
        let mut at = 0u64;
        let ranges: Vec<(u8, u64, u16, u64)> = sizes
            .iter()
            .enumerate()
            .map(|(i, &n)| {
                let r = (i as u8, at, i as u16, n);
                at += n + 4096;
                r
            })
            .collect();
        let split = pieces(&ranges);
        for piece in &split {
            let held: u64 = piece.iter().map(|r| r.3.next_multiple_of(256)).sum();
            assert!(held <= PIECE, "a piece of {held} bytes");
            assert!(!piece.is_empty());
        }
        let mut want = ranges.iter().copied();
        let mut cur = want.next();
        for (card, offset, cpu, n) in split.into_iter().flatten() {
            let (c, o, p, left) = cur.expect("no more bytes than were asked for");
            assert_eq!((card, offset, cpu), (c, o, p));
            assert!(n > 0 && n <= left);
            cur = if n == left { want.next() } else { Some((c, o + n, p, left - n)) };
        }
        assert!(cur.is_none(), "every byte sent");
        assert!(pieces::<u8, u8>(&[]).is_empty());
    }

    #[test]
    fn it_goes_this_way_only_behind_earlier_submissions_still_on_the_card() {
        assert!(!behind_others((5, 4)));
        assert!(!behind_others((5, 5)));
        assert!(behind_others((6, 4)));
    }

    #[test]
    fn places_in_the_ring_never_overlap_one_still_held() {
        let mut places = Places { size: 1000, ..Places::default() };
        let (a, at) = places.take(400).unwrap();
        assert_eq!(at, 0);
        let (b, at) = places.take(400).unwrap();
        assert_eq!(at, 400);
        assert_eq!(places.take(300), None, "past the end it wraps to the start, which is held");
        places.give_back(b);
        assert_eq!(places.take(300), None, "the first is held still");
        places.give_back(a);
        assert!(places.idle());
        let (c, at) = places.take(300).unwrap();
        assert_eq!(at, 0, "it does not fit before the end: wrapped");
        let (d, at) = places.take(300).unwrap();
        assert_eq!(at, 300);
        let (e, at) = places.take(200).unwrap();
        assert_eq!(at, 600);
        assert_eq!(places.take(1), None);
        places.give_back(d);
        assert_eq!(places.take(1), None, "given back out of order: held until those before it are");
        places.give_back(c);
        let (_, at) = places.take(300).unwrap();
        assert_eq!(at, 0);
        places.give_back(e);
        assert_eq!(places.take(1001), None);
        assert_eq!(places.take(0), None);
    }

    #[test]
    fn every_held_byte_of_the_ring_is_held_once() {
        let mut places = Places { size: 4096, ..Places::default() };
        let mut held: std::collections::VecDeque<(u64, u64, u64)> = Default::default();
        for i in 0..5000u64 {
            let need = 256 * (1 + (i * 7) % 9);
            if let Some((id, at)) = places.take(need) {
                assert!(at + need <= 4096);
                for &(_, a, n) in &held {
                    assert!(at + need <= a || a + n <= at, "send {i} at {at}+{need} over {a}+{n}");
                }
                held.push_back((id, at, need));
            }
            if i % 3 == 0 || held.len() > 6 {
                let k = if i % 5 == 0 { held.len() - 1 } else { 0 };
                if let Some((id, ..)) = held.remove(k) {
                    places.give_back(id);
                }
            }
        }
    }

    #[test]
    fn what_goes_up_on_the_copy_queue_is_what_the_card_side_gets() {
        let Some(host) = super::super::host() else {
            return;
        };
        let size = 1u64 << 20;
        let (cpu, bytes) = host.shared_buffer(size).unwrap();
        let (card, seen) = host.shared_buffer(size).unwrap();
        let ranges: Vec<Range<'_>> = vec![(&card, 0, &cpu, 256), (&card, 256, &cpu, 512), (&card, 4096, &cpu, 100), (&card, 65536, &cpu, 300_000)];
        let (allocator, list) = host.make_prelude().unwrap();
        super::super::STARTED.fetch_add(2, Relaxed);
        for round in 0..3usize {
            let pattern = |i: usize| (i * 13 + 5 + round) as u8;
            for i in 0..size as usize {
                unsafe {
                    bytes.add(i).write(pattern(i));
                    seen.add(i).write(0);
                }
            }
            unsafe {
                allocator.Reset().unwrap();
                list.Reset(&allocator, None).unwrap();
                let slot = send(host, &host.queue, &ranges, |i, bounce, at| {
                    let (to, offset, _, n) = ranges[i];
                    list.CopyBufferRegion(to, offset, bounce, at, n);
                })
                .expect("sent on the copy queue");
                list.Close().unwrap();
                let fence: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
                host.queue.ExecuteCommandLists(&[Some(windows::core::Interface::cast(&list).unwrap())]);
                host.queue.Signal(&fence, 1).unwrap();
                while fence.GetCompletedValue() < 1 {
                    std::thread::yield_now();
                }
                give_back(slot);
            }
            for &(_, offset, _, n) in &ranges {
                for i in offset as usize..(offset + n) as usize {
                    assert_eq!(unsafe { seen.add(i).read() }, pattern(i), "byte {i} in round {round}");
                }
            }
            assert_eq!(unsafe { seen.add(1000).read() }, 0, "a byte no range names");
        }
        super::super::STARTED.fetch_sub(2, Relaxed);
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
    }
}
