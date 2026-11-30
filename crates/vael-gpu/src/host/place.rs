//! The title's buffer copies, done on the card at their place in the list
//! (`VAEL_COPIES_IN_PLACE`, on by default; `0`: all at submission, on the
//! CPU, as before).
//!
//! A buffer copy was done in title memory when its list was submitted, before
//! any draw of the submission ran, and the host copies refreshed after it.
//! That is another order than the list's: draws ahead of the copy read what
//! it put; of two copies to the same bytes with a draw behind each, both
//! draws read the second; a source that a dispatch of the same submission
//! writes first was read as it was before it; and a destination the
//! submissions in the air still read changed under them (where its host copy
//! has one side only, `crate::shadow::card_all`).
//!
//! Now the list copies, in the destination's host copy: out of the source's
//! host copy where shaders write that one, else out of upload memory of the
//! list that takes the source's bytes when the list is submitted (a source
//! shaders never wrote is the title's CPU's, or a copy's put there earlier in
//! the submission). What is written there is a shader's write from then on:
//! the bytes are declared, and what the card made of them is put into title
//! memory before the title is told of the submission.
//!
//! Title memory takes the copy at submission as well, as it did: fills of
//! upload memory, textures and host copies that lie over the same bytes read
//! it there. The reference of the destination's host copy takes the same
//! bytes ([`Shadow::placed_copy`]), so what the landing finds is what the card
//! made of them afterwards (a counter copied to zero and counted up; a source
//! that a shader wrote in between), and nothing is sent up over it. Where
//! flights in the air may write the source or the destination this is left to
//! the landing: what they wrote is not in title memory yet, and what they
//! will put there must not stand over this copy's bytes. If a step of the
//! submission reads the destination on the CPU, it waits for them instead
//! ([`Placed::waits`]).
//!
//! Copies to memory that has no host copy yet are done as before: nothing on
//! the card has read or written it. So are those of more than 8 MiB out of
//! memory shaders do not write (streaming).

use super::*;
use crate::shadow::Shadow;

pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VAEL_COPIES_IN_PLACE").is_none_or(|v| v != "0"))
}

/// The most bytes copied out of memory shaders do not write.
const MOST: usize = 8 << 20;

/// Since the last frame-rate line: copies at their place, their bytes, those
/// out of a host copy, and texture copies out of one.
pub(super) static STATS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// What the CPU does at submission for a copy at its place in a list.
pub(super) struct Placed {
    pub(super) dst: usize,
    pub(super) src: usize,
    pub(super) len: usize,
    /// The destination's host copy.
    pub(super) shadow: std::sync::Arc<Shadow>,
    /// Upload memory the list copies from, to be given the source's bytes.
    from: Option<usize>,
}

impl Placed {
    /// Whether flights that write `written` are waited for.
    pub(super) fn waits(&self, written: &[(usize, usize)]) -> Waits {
        let source = touches(written, self.src, self.src + self.len);
        if source && self.from.is_some() {
            return Waits::Yes;
        }
        match source || touches(written, self.dst, self.dst + self.len) {
            true => Waits::ForReaders,
            false => Waits::No,
        }
    }

    /// At submission, in the order of the steps: the list's upload memory
    /// takes the source's bytes and, if `free` (no flight in the air may write
    /// source or destination), title memory at the destination does. Gives
    /// the bytes if it took them.
    pub(super) fn prepare(&self, free: bool) -> Option<Vec<u8>> {
        if !free && self.from.is_none() {
            return None;
        }
        let mut bytes = vec![0u8; self.len];
        // (What is not there reads as zeros, as any copy's source.)
        copy_mapped(bytes.as_mut_ptr(), self.src as *const u8, self.len, false);
        if let Some(to) = self.from {
            // SAFETY: the list's own upload memory of that many bytes.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), to as *mut u8, self.len) };
        }
        if !free {
            return None;
        }
        copy_mapped(self.dst as *mut u8, bytes.as_ptr(), self.len, true);
        crate::watch::wrote(self.dst, self.len);
        // Title memory that is not all there was left alone.
        let mut there = vec![0u8; self.len];
        (read_into(self.dst as *const u8, &mut there) && there == bytes).then_some(bytes)
    }
}

/// Whether a copy waits for flights before its submission is prepared: not;
/// yes, as it takes a source on the CPU that they may write; or only if
/// another step of the submission reads its destination on the CPU.
pub(super) enum Waits {
    No,
    ForReaders,
    Yes,
}

/// Whether a step of `runs` reads one of `ranges` on the CPU.
pub(super) fn read_by(runs: &[&HostList], mut ranges: Vec<(usize, usize)>) -> bool {
    join_ranges(&mut ranges, []);
    runs.iter().any(|list| {
        list.deferred().copies.iter().any(|step| match step {
            &Step::Copy(_, src, len) | &Step::Fill(_, src, len, _) => touches(&ranges, src, src + len),
            Step::Texture(staging) => {
                let (at, len) = staging.memory();
                touches(&ranges, at, at + len)
            }
            &Step::Plane((at, len), _) => touches(&ranges, at, at.saturating_add(len)),
            Step::Host(_, (from, to)) => touches(&ranges, *from, *to),
            Step::Placed(p) => p.from.is_some() && touches(&ranges, p.src, p.src + p.len),
            _ => false,
        })
    })
}

pub(super) fn from_source() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VAEL_FILL_FROM_PLACED").is_none_or(|v| v != "0"))
}

pub(super) static ANSWERED: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Wrote {
    Placed { dst: usize, src: usize, len: usize },
    Title { dst: usize, len: usize },
    Anywhere,
    Nothing,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Cover {
    Source(usize, usize),
    Partly,
    No,
}

fn meets(a: (usize, usize), b: (usize, usize)) -> bool {
    a.0 < b.1 && b.0 < a.1
}

pub(super) fn cover(steps: &[Wrote], src: usize, len: usize) -> Cover {
    cover_by(steps.len(), |i| steps[i], src, len)
}

fn writes(w: Wrote) -> Option<(usize, usize)> {
    match w {
        Wrote::Placed { dst, len, .. } | Wrote::Title { dst, len } => Some((dst, dst + len)),
        _ => None,
    }
}

fn cover_by(n: usize, get: impl Fn(usize) -> Wrote, src: usize, len: usize) -> Cover {
    let fill = (src, src + len);
    if len == 0 {
        return Cover::No;
    }
    for at in (0..n).rev() {
        match get(at) {
            Wrote::Anywhere => return Cover::No,
            Wrote::Title { dst, len } => {
                if meets((dst, dst + len), fill) {
                    return Cover::No;
                }
            }
            Wrote::Placed { dst, src: from, len: n_bytes } => {
                let (to, source) = ((dst, dst + n_bytes), (from, from + n_bytes));
                if !meets(to, fill) {
                    continue;
                }
                if fill.0 < to.0 || fill.1 > to.1 {
                    return Cover::Partly;
                }
                let elsewhere = (0..n).any(|i| i != at && writes(get(i)).is_some_and(|r| meets(r, source)));
                if meets(source, to) || elsewhere {
                    return Cover::No;
                }
                return Cover::Source(from + (src - dst), at);
            }
            Wrote::Nothing => {}
        }
    }
    Cover::No
}

fn wrote(step: &Step) -> Wrote {
    match step {
        &Step::Copy(dst, _, len) => Wrote::Title { dst, len },
        Step::Placed(p) => Wrote::Placed { dst: p.dst, src: p.src, len: p.len },
        Step::Run(_) => Wrote::Anywhere,
        _ => Wrote::Nothing,
    }
}

fn all_there(from: usize, len: usize) -> bool {
    const PAGE: usize = 4096;
    len > 0 && (from / PAGE..(from + len).div_ceil(PAGE)).all(|page| read_into((page * PAGE).max(from) as *const u8, &mut [0]))
}

#[derive(Default)]
pub(super) struct Writers {
    seen: usize,
    at: Vec<usize>,
    placed: bool,
}

pub(super) fn answer_fill(steps: &[Step], writers: &mut Writers, src: usize, len: usize) -> usize {
    if !on() || !from_source() {
        return src;
    }
    if writers.seen > steps.len() {
        *writers = Writers::default();
    }
    for (i, step) in steps.iter().enumerate().skip(writers.seen) {
        match step {
            Step::Copy(..) | Step::Run(_) => writers.at.push(i),
            Step::Placed(_) => {
                writers.at.push(i);
                writers.placed = true;
            }
            _ => {}
        }
    }
    writers.seen = steps.len();
    if !writers.placed {
        return src;
    }
    let at = &writers.at;
    match cover_by(at.len(), |i| wrote(&steps[at[i]]), src, len) {
        Cover::Source(from, i) => match &steps[at[i]] {
            Step::Placed(p) if all_there(p.dst, p.len) && all_there(p.src, p.len) => {
                ANSWERED[0].fetch_add(1, Ordering::Relaxed);
                from
            }
            _ => {
                ANSWERED[2].fetch_add(1, Ordering::Relaxed);
                src
            }
        },
        Cover::Partly => {
            ANSWERED[1].fetch_add(1, Ordering::Relaxed);
            src
        }
        Cover::No => src,
    }
}

fn narrow_barriers() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VAEL_BARRIER_NARROW").is_some_and(|v| v == "1");
        if on {
            tracing::info!("a placed copy waits for what was recorded before it only on the buffers it reads and writes (VAEL_BARRIER_NARROW=1)");
        }
        on
    })
}

static NARROWED: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

pub(crate) fn narrow_line(frames: f64) {
    if !narrow_barriers() {
        return;
    }
    let [narrow, all] = NARROWED.each_ref().map(|n| n.swap(0, Ordering::Relaxed) as f64 / frames);
    tracing::info!("placed copies' waits per frame (VAEL_BARRIER_NARROW): {narrow:.1} on their buffers only, {all:.1} on everything");
}

fn buffer_wait(buffer: &ID3D12Resource) -> D3D12_BUFFER_BARRIER {
    D3D12_BUFFER_BARRIER {
        SyncBefore: D3D12_BARRIER_SYNC_ALL,
        SyncAfter: D3D12_BARRIER_SYNC_ALL,
        AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
        AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
        pResource: std::mem::ManuallyDrop::new(Some(buffer.clone())),
        Offset: 0,
        Size: u64::MAX,
    }
}

unsafe fn wait_for(host: &Host, list: &ID3D12GraphicsCommandList, buffers: &[&ID3D12Resource]) {
    if narrow_barriers()
        && enhanced(host)
        && !buffers.is_empty()
        && let Ok(seven) = list.cast::<ID3D12GraphicsCommandList7>()
    {
        let mut waits: Vec<D3D12_BUFFER_BARRIER> = Vec::with_capacity(buffers.len());
        for b in buffers {
            if !waits.iter().any(|w| w.pResource.as_ref().map(Interface::as_raw) == Some(b.as_raw())) {
                waits.push(buffer_wait(b));
            }
        }
        unsafe {
            seven.Barrier(&[D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_BUFFER,
                NumBarriers: waits.len() as u32,
                Anonymous: D3D12_BARRIER_GROUP_0 { pBufferBarriers: waits.as_ptr() },
            }]);
        }
        for w in &mut waits {
            unsafe { std::mem::ManuallyDrop::drop(&mut w.pResource) };
        }
        NARROWED[0].fetch_add(1, Ordering::Relaxed);
        return;
    }
    if narrow_barriers() {
        NARROWED[1].fetch_add(1, Ordering::Relaxed);
    }
    unsafe { wait_for_all(host, list) };
}

fn enhanced(host: &Host) -> bool {
    static ENHANCED: OnceLock<bool> = OnceLock::new();
    *ENHANCED.get_or_init(|| {
        let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
        let known = unsafe {
            host.device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS12,
                (&raw mut o).cast(),
                size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS12>() as u32,
            )
        };
        known.is_ok() && o.EnhancedBarriersSupported.as_bool()
    })
}

/// Everything recorded so far is done, and seen, before what follows.
///
/// # Safety
/// An open list.
unsafe fn wait_for_all(host: &Host, list: &ID3D12GraphicsCommandList) {
    static ENHANCED: OnceLock<bool> = OnceLock::new();
    let enhanced = *ENHANCED.get_or_init(|| {
        let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
        // SAFETY: a feature structure of its size.
        let known = unsafe {
            host.device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS12,
                (&raw mut o).cast(),
                size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS12>() as u32,
            )
        };
        known.is_ok() && o.EnhancedBarriersSupported.as_bool()
    });
    // SAFETY: the caller's.
    unsafe {
        if enhanced && let Ok(list) = list.cast::<ID3D12GraphicsCommandList7>() {
            let all = [D3D12_GLOBAL_BARRIER {
                SyncBefore: D3D12_BARRIER_SYNC_ALL,
                SyncAfter: D3D12_BARRIER_SYNC_ALL,
                AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
                AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
            }];
            list.Barrier(&[D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_GLOBAL,
                NumBarriers: 1,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pGlobalBarriers: all.as_ptr(),
                },
            }]);
            return;
        }
        let alias = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Aliasing: std::mem::ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                    pResourceBefore: std::mem::ManuallyDrop::new(None),
                    pResourceAfter: std::mem::ManuallyDrop::new(None),
                }),
            },
        };
        let uav = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                    pResource: std::mem::ManuallyDrop::new(None),
                }),
            },
        };
        crate::host::record_barriers(&list, &[alias, uav]);
    }
}

/// The host copy of `[src, src + len)` if shaders write it: what it holds at
/// a place in a list is not what title memory holds at submission.
fn shaders_own(src: usize, len: usize) -> Option<std::sync::Arc<Shadow>> {
    crate::shadow::peek(src as u64, len as u64).filter(|s| s.written() && !s.in_place())
}

impl HostList {
    /// Copies `len` bytes of title memory at `src` to `dst`, at this place of
    /// the list (see the file). `false` if it is to be done at submission.
    pub(crate) fn place_copy(&self, dst: usize, src: usize, len: usize) -> bool {
        if !on() {
            return false;
        }
        let Some(host) = host() else {
            return false;
        };
        let Some(to) = crate::shadow::peek(dst as u64, len as u64).filter(|s| !s.in_place()) else {
            return false;
        };
        let own = shaders_own(src, len);
        let scratch = match &own {
            Some(_) => None,
            None if len <= MOST => match self.scratch_at(len as u64) {
                Some(scratch) => Some(scratch),
                None => return false,
            },
            None => return false,
        };
        let at = to.offset(dst as u64);
        self.rank_own(crate::cardrank::BUFFER_COPY);
        // What the title's CPU wrote around and under it so far goes first.
        to.refresh(self, dst as u64, len as u64);
        // SAFETY (both): an open list; live buffers (the list holds the
        // copies and its scratch memory), ranges inside them.
        let first: Vec<&ID3D12Resource> = std::iter::once(&to.buffer).chain(own.as_ref().map(|f| &f.buffer)).collect();
        unsafe { wait_for(host, &self.list, &first) };
        match (&own, &scratch) {
            (Some(from), _) => {
                from.refresh(self, src as u64, len as u64);
                let offset = from.offset(src as u64);
                if from.buffer.as_raw() == to.buffer.as_raw() {
                    let Some(between) = self.between(host, len as u64) else {
                        return false;
                    };
                    unsafe {
                        self.list.CopyBufferRegion(&between, 0, &from.buffer, offset, len as u64);
                        crate::host::record_barriers(&self.list, &[transition(&between, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                        wait_for(host, &self.list, &[&between, &to.buffer]);
                        self.list.CopyBufferRegion(&to.buffer, at, &between, 0, len as u64);
                    }
                } else {
                    unsafe { self.list.CopyBufferRegion(&to.buffer, at, &from.buffer, offset, len as u64) };
                }
                STATS[2].fetch_add(1, Ordering::Relaxed);
            }
            (None, Some((from, offset, _))) => unsafe {
                self.list.CopyBufferRegion(&to.buffer, at, from, *offset, len as u64);
            },
            (None, None) => return false,
        }
        unsafe { wait_for(host, &self.list, &[&to.buffer]) };
        STATS[0].fetch_add(1, Ordering::Relaxed);
        STATS[1].fetch_add(len as u64, Ordering::Relaxed);
        to.gpu_writes(self, dst as u64, len as u64);
        let mut deferred = self.deferred();
        deferred.copies.push(Step::Placed(Placed {
            dst,
            src,
            len,
            shadow: to,
            from: scratch.map(|s| s.2 as usize),
        }));
        deferred.title_written();
        self.changed_something();
        true
    }

    /// For a copy of `[src, src + len)` into a texture: a buffer (readable by
    /// copies) that holds what shaders wrote there, at this place of the list.
    /// `None` where shaders do not write it.
    pub(crate) fn place_source(&self, src: usize, len: usize) -> Option<ID3D12Resource> {
        if !on() {
            return None;
        }
        let host = host()?;
        let from = shaders_own(src, len)?;
        let between = self.between(host, len as u64)?;
        from.refresh(self, src as u64, len as u64);
        STATS[3].fetch_add(1, Ordering::Relaxed);
        // SAFETY: an open list; live buffers, ranges inside them.
        unsafe {
            wait_for(host, &self.list, &[&from.buffer, &between]);
            self.list.CopyBufferRegion(&between, 0, &from.buffer, from.offset(src as u64), len as u64);
            crate::host::record_barriers(&self.list, &[transition(&between, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            wait_for(host, &self.list, &[&between]);
        }
        Some(between)
    }

    /// A buffer on the card for this recording alone.
    fn between(&self, host: &Host, len: u64) -> Option<ID3D12Resource> {
        let buffer = host.uav_buffer(len.next_multiple_of(1 << 16))?;
        crate::cardbytes::resource(&buffer, crate::cardbytes::STEPS);
        name(&buffer, || "bytes between copies".into());
        self.keep(&buffer);
        Some(buffer)
    }
}

#[cfg(test)]
mod tests {
    /// What copies with two sides cost to make (ignored: a measurement for
    /// `VAEL_CARD_ALL`): buffers of 64 KiB on the card and in the PC's
    /// memory.
    #[test]
    #[ignore]
    fn small_buffers_cost() {
        let Some(host) = super::host() else {
            return;
        };
        const N: usize = 1000;
        let used = || host.video_memory().map_or(0, |m| m[1] >> 20);
        let before = used();
        let t = std::time::Instant::now();
        let card: Vec<_> = (0..N).map(|_| host.uav_buffer(1 << 16)).collect();
        let card_us = t.elapsed().as_micros() as f64 / N as f64;
        let after = used();
        let t = std::time::Instant::now();
        let pc: Vec<_> = (0..N).map(|_| host.shared_buffer(1 << 16)).collect();
        let pc_us = t.elapsed().as_micros() as f64 / N as f64;
        println!(
            "{N} buffers of 64 KiB: on the card {card_us:.0} us each, {} MB of its memory; in the PC's memory {pc_us:.0} us each",
            after.saturating_sub(before)
        );
        drop((card, pc));
    }
}

#[cfg(test)]
mod answer_tests {
    use super::{Cover, Wrote, cover, meets};

    fn placed(dst: usize, src: usize, len: usize) -> Wrote {
        Wrote::Placed { dst, src, len }
    }

    fn title(dst: usize, len: usize) -> Wrote {
        Wrote::Title { dst, len }
    }

    #[test]
    fn a_fill_under_the_copy_reads_its_source() {
        let steps = [Wrote::Nothing, placed(0x1000, 0x8000, 0x200), Wrote::Nothing];
        assert_eq!(cover(&steps, 0x1000, 0x1e0), Cover::Source(0x8000, 1));
        assert_eq!(cover(&steps, 0x1020, 0x20), Cover::Source(0x8020, 1));
        assert_eq!(cover(&steps, 0x1000, 0x200), Cover::Source(0x8000, 1));
    }

    #[test]
    fn a_fill_partly_under_the_copy_is_left_alone() {
        let steps = [placed(0x1000, 0x8000, 0x200)];
        assert_eq!(cover(&steps, 0x0ff0, 0x20), Cover::Partly);
        assert_eq!(cover(&steps, 0x11f0, 0x20), Cover::Partly);
        assert_eq!(cover(&steps, 0x0f00, 0x400), Cover::Partly);
    }

    #[test]
    fn a_fill_away_from_every_copy_is_left_alone() {
        let steps = [placed(0x1000, 0x8000, 0x200), title(0x3000, 0x100)];
        assert_eq!(cover(&steps, 0x2000, 0x100), Cover::No);
        assert_eq!(cover(&[], 0x1000, 0x10), Cover::No);
        assert_eq!(cover(&steps, 0x1000, 0), Cover::No);
    }

    #[test]
    fn what_is_written_between_the_copy_and_the_fill_stops_it() {
        assert_eq!(cover(&[placed(0x1000, 0x8000, 0x200), title(0x1100, 0x10)], 0x1000, 0x1e0), Cover::No);
        assert_eq!(cover(&[placed(0x1000, 0x8000, 0x200), title(0x8100, 0x10)], 0x1000, 0x20), Cover::No);
        assert_eq!(cover(&[placed(0x1000, 0x8000, 0x200), placed(0x8000, 0x9000, 0x10)], 0x1000, 0x20), Cover::No);
        assert_eq!(cover(&[placed(0x1000, 0x8000, 0x200), Wrote::Anywhere], 0x1000, 0x20), Cover::No);
        assert_eq!(cover(&[Wrote::Anywhere, placed(0x1000, 0x8000, 0x200)], 0x1000, 0x20), Cover::Source(0x8000, 1));
    }

    #[test]
    fn a_source_another_copy_wrote_first_stops_it() {
        assert_eq!(cover(&[placed(0x8000, 0x9000, 0x200), placed(0x1000, 0x8000, 0x200)], 0x1000, 0x20), Cover::No);
        assert_eq!(cover(&[title(0x8000, 0x200), placed(0x1000, 0x8000, 0x200)], 0x1000, 0x20), Cover::No);
        assert_eq!(cover(&[title(0x7000, 0x100), placed(0x1000, 0x8000, 0x200)], 0x1000, 0x20), Cover::Source(0x8000, 1));
    }

    #[test]
    fn a_copy_onto_itself_stops_it() {
        assert_eq!(cover(&[placed(0x1000, 0x1100, 0x200)], 0x1000, 0x20), Cover::No);
    }

    #[test]
    fn the_last_copy_over_the_fill_is_the_one_read() {
        let steps = [placed(0x1000, 0x8000, 0x200), placed(0x1000, 0x9000, 0x200)];
        assert_eq!(cover(&steps, 0x1000, 0x20), Cover::Source(0x9000, 1));
        let steps = [placed(0x1000, 0x8000, 0x200), placed(0x1100, 0x9000, 0x200)];
        assert_eq!(cover(&steps, 0x1000, 0x20), Cover::Source(0x8000, 0));
        assert_eq!(cover(&steps, 0x1080, 0x100), Cover::Partly);
    }

    #[derive(Clone, Copy, Debug)]
    enum Op {
        Copy(usize, usize, usize),
        Placed(usize, usize, usize),
        Fill(usize, usize),
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    fn waited(memory: &mut [u8], ops: &[Op]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for &op in ops {
            match op {
                Op::Copy(dst, src, len) | Op::Placed(dst, src, len) => {
                    let bytes = memory[src..src + len].to_vec();
                    memory[dst..dst + len].copy_from_slice(&bytes);
                }
                Op::Fill(src, len) => out.push(memory[src..src + len].to_vec()),
            }
        }
        out
    }

    fn settle(memory: &mut [u8], pending: &mut Vec<(usize, Vec<u8>)>) {
        for (dst, bytes) in pending.drain(..) {
            memory[dst..dst + bytes.len()].copy_from_slice(&bytes);
        }
    }

    fn in_the_air(pending: &[(usize, Vec<u8>)], r: (usize, usize)) -> bool {
        pending.iter().any(|(d, b)| meets((*d, d + b.len()), r))
    }

    fn answered(memory: &mut [u8], ops: &[Op]) -> Vec<Option<Vec<u8>>> {
        let mut out = Vec::new();
        let mut steps: Vec<Wrote> = Vec::new();
        let mut pending: Vec<(usize, Vec<u8>)> = Vec::new();
        for &op in ops {
            match op {
                Op::Copy(dst, src, len) => {
                    if in_the_air(&pending, (src, src + len)) || in_the_air(&pending, (dst, dst + len)) {
                        settle(memory, &mut pending);
                    }
                    let bytes = memory[src..src + len].to_vec();
                    memory[dst..dst + len].copy_from_slice(&bytes);
                    steps.push(Wrote::Title { dst, len });
                }
                Op::Placed(dst, src, len) => {
                    if in_the_air(&pending, (src, src + len)) {
                        settle(memory, &mut pending);
                    }
                    pending.push((dst, memory[src..src + len].to_vec()));
                    steps.push(Wrote::Placed { dst, src, len });
                }
                Op::Fill(src, len) => match cover(&steps, src, len) {
                    Cover::Source(from, _) => {
                        assert!(!in_the_air(&pending, (from, from + len)), "{ops:?}");
                        out.push(Some(memory[from..from + len].to_vec()));
                    }
                    _ => {
                        settle(memory, &mut pending);
                        out.push(None);
                    }
                },
            }
        }
        out
    }

    #[test]
    fn fills_read_from_the_source_get_what_they_got_after_the_wait() {
        const SIZE: usize = 512;
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let mut answered_fills = 0;
        for _ in 0..20_000 {
            let start: Vec<u8> = (0..SIZE).map(|_| rng.next() as u8).collect();
            let n = 1 + rng.below(8);
            let mut ops: Vec<Op> = Vec::new();
            for _ in 0..n {
                let len = 1 + rng.below(64);
                let (dst, src) = (rng.below(SIZE - len), rng.below(SIZE - len));
                ops.push(match rng.below(4) {
                    0 => Op::Copy(dst, src, len),
                    1 | 2 => Op::Placed(dst, src, len),
                    _ => Op::Fill(src, len),
                });
                if let Op::Placed(dst, _, len) = ops[ops.len() - 1]
                    && rng.below(2) == 0
                {
                    let at = rng.below(len);
                    ops.push(Op::Fill(dst + at, 1 + rng.below(len - at)));
                }
            }
            let old = waited(&mut start.clone(), &ops);
            let new = answered(&mut start.clone(), &ops);
            assert_eq!(old.len(), new.len());
            for (o, n) in old.iter().zip(&new) {
                if let Some(n) = n {
                    answered_fills += 1;
                    assert_eq!(o, n, "{ops:?}");
                }
            }
        }
        assert!(answered_fills > 1000, "{answered_fills}");
    }

    #[test]
    fn the_ring_case_reads_the_source_bytes() {
        let memory: Vec<u8> = (0..0x400u32).map(|i| (i * 7) as u8).collect();
        let ops = [Op::Placed(0x100, 0x300, 0xe0), Op::Fill(0x100, 0xe0)];
        let old = waited(&mut memory.clone(), &ops);
        let new = answered(&mut memory.clone(), &ops);
        assert_eq!(new[0].as_deref(), Some(&old[0][..]));
    }
}
