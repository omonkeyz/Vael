use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

pub(crate) const BLOCK: u64 = 16 << 20;
pub(crate) const PIECE_MOST: u64 = 1 << 20;
const ALIGN: u64 = 1 << 16;
const AHEAD: usize = 6;
const DEAD_MOST: u64 = 256 << 20;
const LINE_HUNDREDTHS: u64 = 80;

const KEY: GUID = GUID::from_u128(0x2b7c_41d9_8e35_4f6a_b0c2_93e1_5d7a_4c18);

pub(crate) fn parse_on(value: Option<&str>) -> bool {
    value.map(str::trim) != Some("0")
}

pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = parse_on(std::env::var("VAEL_CARD_PIECES").ok().as_deref());
        tracing::info!(
            on,
            "title buffers' card copies of up to {} KiB placed in blocks of {} MiB made ahead on a thread of their own (VAEL_CARD_PIECES=0: each made with memory of its own)",
            PIECE_MOST >> 10,
            BLOCK >> 20
        );
        on
    })
}

pub(crate) fn place(next: u64, size: u64, block: u64) -> Option<(u64, u64)> {
    let len = size.max(1).next_multiple_of(ALIGN);
    let end = next.checked_add(len)?;
    (end <= block).then_some((next, end))
}

pub(crate) fn wants_block(ready: usize, budget: u64, used: u64) -> bool {
    ready < AHEAD && used + AHEAD as u64 * BLOCK <= budget / 100 * LINE_HUNDREDTHS
}

pub(crate) fn sheds(budget: u64, used: u64) -> bool {
    used > budget / 100 * LINE_HUNDREDTHS
}

static SHED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

pub(crate) fn look(budget: u64, used: u64) {
    if !sheds(budget, used) {
        return;
    }
    let (ready, current) = {
        let mut pool = lock();
        (std::mem::take(&mut pool.ready), pool.current.take())
    };
    if ready.is_empty() && current.is_none() {
        return;
    }
    let mut freed = ready.len() as u64 * BLOCK;
    if let Some((slab, next)) = current {
        freed += BLOCK - next;
        retire(&slab);
    }
    SHED[0].fetch_add(1, Ordering::Relaxed);
    SHED[1].fetch_add(freed, Ordering::Relaxed);
    drop(ready);
    tracing::info!(
        "blocks for title buffers' card copies let go: the card has {} MB in use of a budget of {} MB, over the copies' line of {} MB; {} MB not yet filled given back now",
        used >> 20,
        budget >> 20,
        (budget / 100 * LINE_HUNDREDTHS) >> 20,
        freed >> 20
    );
}

struct Slab {
    heap: ID3D12Heap,
    state: Mutex<SlabState>,
}

#[derive(Default)]
struct SlabState {
    live: u64,
    retired: bool,
}

impl Drop for Slab {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        if state.retired {
            RETIRED_HELD.fetch_sub(BLOCK, Ordering::Relaxed);
        }
        BLOCKS_ALIVE.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct Pool {
    current: Option<(Arc<Slab>, u64)>,
    ready: VecDeque<Arc<Slab>>,
}

static POOL: Mutex<Pool> = Mutex::new(Pool { current: None, ready: VecDeque::new() });
static FAILED: AtomicBool = AtomicBool::new(false);
static RETIRED_HELD: AtomicU64 = AtomicU64::new(0);
static RETIRED_LIVE: AtomicU64 = AtomicU64::new(0);
static BLOCKS_ALIVE: AtomicU64 = AtomicU64::new(0);
static BLOCKS_MADE: AtomicU64 = AtomicU64::new(0);
static PIECES: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static NONE_READY: AtomicU64 = AtomicU64::new(0);
static DEAD_CAPPED: AtomicU64 = AtomicU64::new(0);

fn lock() -> std::sync::MutexGuard<'static, Pool> {
    POOL.lock().unwrap_or_else(|e| e.into_inner())
}

fn retire(slab: &Arc<Slab>) {
    let mut state = slab.state.lock().unwrap_or_else(|e| e.into_inner());
    if !state.retired {
        state.retired = true;
        RETIRED_HELD.fetch_add(BLOCK, Ordering::Relaxed);
        RETIRED_LIVE.fetch_add(state.live, Ordering::Relaxed);
    }
}

pub(crate) fn dead_bytes() -> u64 {
    RETIRED_HELD.load(Ordering::Relaxed).saturating_sub(RETIRED_LIVE.load(Ordering::Relaxed))
}

pub(crate) fn take(device: &ID3D12Device, size: u64) -> Option<ID3D12Resource> {
    if size > PIECE_MOST || !on() || FAILED.load(Ordering::Relaxed) {
        return None;
    }
    if dead_bytes() > DEAD_MOST {
        DEAD_CAPPED.fetch_add(1, Ordering::Relaxed);
        return None;
    }
    let (slab, offset, len, wake) = {
        let mut pool = lock();
        let found = loop {
            if let Some((slab, next)) = pool.current.as_mut()
                && let Some((offset, end)) = place(*next, size, BLOCK)
            {
                *next = end;
                break Some((slab.clone(), offset, end - offset));
            }
            if let Some((old, _)) = pool.current.take() {
                retire(&old);
            }
            match pool.ready.pop_front() {
                Some(slab) => pool.current = Some((slab, 0)),
                None => break None,
            }
        };
        let wake = pool.ready.len() < AHEAD;
        match found {
            Some((slab, offset, len)) => (slab, offset, len, wake),
            None => {
                drop(pool);
                NONE_READY.fetch_add(1, Ordering::Relaxed);
                maker::wake();
                return None;
            }
        }
    };
    if wake {
        maker::wake();
    }
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut made: Option<ID3D12Resource> = None;
    let result = unsafe { device.CreatePlacedResource(&slab.heap, offset, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut made) };
    let made = match (result, made) {
        (Ok(()), Some(made)) => made,
        (Err(e), _) => {
            tracing::warn!(error = %e, size, offset, "no card copy placed in a block; made with memory of its own");
            return None;
        }
        (Ok(()), None) => return None,
    };
    if !hold(&made, slab, len) {
        return None;
    }
    let n = PIECES[0].fetch_add(1, Ordering::Relaxed) + 1;
    PIECES[1].fetch_add(len, Ordering::Relaxed);
    if n.is_power_of_two() && n >= 64 {
        tracing::info!("{}", line());
    }
    Some(made)
}

pub(crate) fn line() -> String {
    format!(
        "title buffers' card copies placed in blocks of {} MiB made ahead (VAEL_CARD_PIECES=0: each with memory of its own), since the start: {} copies, {} MB; {} blocks made, {} alive; let go {} times over the copies' line, {} MB not yet filled; {} made with memory of their own for want of a block ready, {} for {} MB or more of blocks no longer filled held by a few live copies (now {} MB)",
        BLOCK >> 20,
        PIECES[0].load(Ordering::Relaxed),
        PIECES[1].load(Ordering::Relaxed) >> 20,
        BLOCKS_MADE.load(Ordering::Relaxed),
        BLOCKS_ALIVE.load(Ordering::Relaxed),
        SHED[0].load(Ordering::Relaxed),
        SHED[1].load(Ordering::Relaxed) >> 20,
        NONE_READY.load(Ordering::Relaxed),
        DEAD_CAPPED.load(Ordering::Relaxed),
        DEAD_MOST >> 20,
        dead_bytes() >> 20
    )
}

pub(crate) fn is_piece(buffer: &ID3D12Resource) -> bool {
    let mut size = 0u32;
    unsafe { buffer.GetPrivateData(&KEY, &mut size, None) }.is_ok() && size != 0
}

#[repr(C)]
struct Held {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    slab: Arc<Slab>,
    len: u64,
}

struct Methods([*const (); 3]);
unsafe impl Sync for Methods {}

static HELD: Methods = Methods([query as *const (), add_ref as *const (), release as *const ()]);

unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    unsafe {
        if out.is_null() {
            return HRESULT(0x8000_4003_u32 as i32);
        }
        if iid.as_ref().is_some_and(|iid| *iid == IUnknown::IID) {
            add_ref(this);
            *out = this;
            return HRESULT(0);
        }
        *out = std::ptr::null_mut();
    }
    HRESULT(0x8000_4002_u32 as i32)
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    unsafe { (*this.cast::<Held>()).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    unsafe {
        let left = (*this.cast::<Held>()).references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            let gone = Box::from_raw(this.cast::<Held>());
            let mut state = gone.slab.state.lock().unwrap_or_else(|e| e.into_inner());
            state.live -= gone.len;
            if state.retired {
                RETIRED_LIVE.fetch_sub(gone.len, Ordering::Relaxed);
            }
            drop(state);
            drop(gone);
        }
        left
    }
}

fn hold(made: &ID3D12Resource, slab: Arc<Slab>, len: u64) -> bool {
    {
        let mut state = slab.state.lock().unwrap_or_else(|e| e.into_inner());
        state.live += len;
        if state.retired {
            RETIRED_LIVE.fetch_add(len, Ordering::Relaxed);
        }
    }
    let raw = Box::into_raw(Box::new(Held { methods: &HELD.0, references: AtomicU32::new(1), slab, len }));
    unsafe {
        let object = IUnknown::from_raw(raw.cast());
        if made.SetPrivateDataInterface(&KEY, &object).is_err() {
            tracing::warn!("a card copy placed in a block could not hold its block; made with memory of its own");
            return false;
        }
    }
    true
}

fn make_block(device: &ID3D12Device) -> Option<Slab> {
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: BLOCK,
        Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS | crate::host::not_resident(),
    };
    let mut heap: Option<ID3D12Heap> = None;
    let making = std::time::Instant::now();
    if let Err(e) = unsafe { device.CreateHeap(&desc, &mut heap) } {
        crate::residency::allocation_error(&e);
        tracing::warn!(error = %e, "no block for title buffers' card copies");
        return None;
    }
    let heap = heap?;
    crate::host::memwait::made(crate::host::memwait::CARD_BUFFER, making);
    if let Err(e) = crate::host::resident(crate::host::memwait::CARD_BUFFER, device, &heap).and_then(|()| crate::host::mapped(crate::host::memwait::CARD_BUFFER, device)) {
        tracing::warn!(error = %e, "a block for title buffers' card copies is not resident");
        return None;
    }
    if crate::keepcard::on() {
        let set = heap.cast::<ID3D12Pageable>().and_then(|pageable| {
            let device1 = device.cast::<ID3D12Device1>()?;
            let objects = [Some(pageable)];
            let priorities = [crate::keepcard::priority()];
            unsafe { device1.SetResidencyPriority(1, objects.as_ptr(), priorities.as_ptr()) }
        });
        if let Err(e) = set {
            FAILED.store(true, Ordering::Relaxed);
            tracing::warn!(error = %e, "a block for title buffers' card copies took no residency priority: copies are made with memory of their own from now on");
            return None;
        }
    }
    crate::host::name(&heap, || "title buffers' card copies (a block made ahead)".into());
    BLOCKS_ALIVE.fetch_add(1, Ordering::Relaxed);
    BLOCKS_MADE.fetch_add(1, Ordering::Relaxed);
    Some(Slab { heap, state: Mutex::new(SlabState::default()) })
}

mod maker {
    use super::*;

    struct Bell {
        rung: Mutex<bool>,
        ring: Condvar,
    }

    static BELL: OnceLock<Bell> = OnceLock::new();

    pub(super) fn wake() {
        let bell = BELL.get_or_init(|| {
            let started = std::thread::Builder::new().name("vael-copy-blocks".into()).spawn(serve);
            if let Err(e) = started {
                FAILED.store(true, Ordering::Relaxed);
                tracing::warn!(error = %e, "no thread to make blocks for title buffers' card copies: each is made with memory of its own");
            }
            Bell { rung: Mutex::new(false), ring: Condvar::new() }
        });
        *bell.rung.lock().unwrap_or_else(|e| e.into_inner()) = true;
        bell.ring.notify_one();
    }

    fn serve() {
        crate::host::memwait::off_the_frame_path();
        let bell = loop {
            if let Some(bell) = BELL.get() {
                break bell;
            }
            std::thread::yield_now();
        };
        loop {
            {
                let mut rung = bell.rung.lock().unwrap_or_else(|e| e.into_inner());
                while !*rung {
                    rung = bell.ring.wait(rung).unwrap_or_else(|e| e.into_inner());
                }
                *rung = false;
            }
            let Some(host) = crate::host::host() else { continue };
            loop {
                if FAILED.load(Ordering::Relaxed) {
                    break;
                }
                let ready = lock().ready.len();
                let Some([budget, used, ..]) = host.video_memory() else { break };
                if !wants_block(ready, budget, used) {
                    break;
                }
                let made = {
                    let _at = crate::host::memwait::at(crate::host::memwait::SITE_COPY_BLOCKS);
                    make_block(&host.device)
                };
                let Some(slab) = made else { break };
                lock().ready.push_back(Arc::new(slab));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pieces_are_placed_one_after_another_on_64_kib_bounds_and_never_twice() {
        assert_eq!(place(0, 100 << 10, BLOCK), Some((0, 128 << 10)));
        assert_eq!(place(128 << 10, 1, BLOCK), Some((128 << 10, 192 << 10)));
        assert_eq!(place(192 << 10, 0, BLOCK), Some((192 << 10, 256 << 10)));
        assert_eq!(place(BLOCK - (64 << 10), 64 << 10, BLOCK), Some((BLOCK - (64 << 10), BLOCK)));
        assert_eq!(place(BLOCK - (64 << 10), (64 << 10) + 1, BLOCK), None);
        assert_eq!(place(BLOCK, 1, BLOCK), None);
        let mut next = 0;
        let mut seen = Vec::new();
        while let Some((at, end)) = place(next, 200 << 10, BLOCK) {
            assert!(seen.last().is_none_or(|&last| at >= last));
            assert_eq!(at % ALIGN, 0);
            seen.push(end);
            next = end;
        }
        assert_eq!(seen.len() as u64, BLOCK / (256 << 10));
    }

    #[test]
    fn blocks_are_made_ahead_only_under_the_copies_line_whatever_the_pc_memory() {
        let budget = 7127u64 << 20;
        assert!(wants_block(0, budget, 3000 << 20));
        assert!(!wants_block(AHEAD, budget, 3000 << 20));
        assert!(!wants_block(0, budget, budget / 100 * LINE_HUNDREDTHS - AHEAD as u64 * BLOCK + 1));
        assert!(wants_block(0, budget, budget / 100 * LINE_HUNDREDTHS - AHEAD as u64 * BLOCK));
        assert!(!sheds(budget, budget / 100 * LINE_HUNDREDTHS));
        assert!(sheds(budget, budget / 100 * LINE_HUNDREDTHS + 1));
    }

    #[test]
    fn a_copy_is_placed_in_a_block_made_ahead_keeps_its_size_and_lets_its_block_go() {
        let Some(host) = crate::host::host() else { return };
        let mut got = None;
        for _ in 0..300 {
            if let Some(b) = take(&host.device, 100 << 10) {
                got = Some(b);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let first = got.expect("a copy placed in a block");
        let second = take(&host.device, 300 << 10).expect("a second copy in the same block");
        assert!(is_piece(&first) && is_piece(&second));
        assert_eq!(unsafe { first.GetDesc() }.Width, 100 << 10);
        assert_eq!(unsafe { second.GetDesc() }.Width, 300 << 10);
        assert_eq!(unsafe { second.GetGPUVirtualAddress() } - unsafe { first.GetGPUVirtualAddress() }, 128 << 10);
        let live = lock().current.as_ref().map(|(slab, _)| slab.state.lock().unwrap().live);
        assert_eq!(live, Some((128 << 10) + (320 << 10)));
        drop(first);
        drop(second);
        let live = lock().current.as_ref().map(|(slab, _)| slab.state.lock().unwrap().live);
        assert_eq!(live, Some(0));
        let own = host.uav_buffer(100 << 10).expect("a buffer of its own");
        assert!(!is_piece(&own));
    }

    #[test]
    #[ignore]
    fn placed_copies_against_copies_of_their_own_timed() {
        let Some(host) = crate::host::host() else { return };
        let mut warm = None;
        for _ in 0..300 {
            if let Some(b) = take(&host.device, 100 << 10) {
                warm = Some(b);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        drop(warm.expect("a block ready"));
        let started = std::time::Instant::now();
        let own: Vec<_> = (0..500).map(|_| host.uav_buffer(100 << 10)).collect();
        let own_us = started.elapsed().as_micros();
        let mut placed = Vec::new();
        let mut fell = 0;
        let mut placed_us = 0;
        for _ in 0..500 {
            let started = std::time::Instant::now();
            let got = take(&host.device, 100 << 10);
            if got.is_some() {
                placed_us += started.elapsed().as_micros();
            } else {
                fell += 1;
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            placed.push(got);
        }
        println!(
            "500 buffers of 100 KiB with memory of their own: {:.1} us each; placed in blocks made ahead: {:.1} us each over {} placed, {} found no block ready",
            own_us as f64 / 500.0,
            placed_us as f64 / (500 - fell).max(1) as f64,
            500 - fell,
            fell
        );
        assert!(own.iter().all(Option::is_some));
    }

    #[test]
    fn the_switch_is_on_unless_zero() {
        assert!(parse_on(None));
        assert!(parse_on(Some("1")));
        assert!(!parse_on(Some(" 0 ")));
    }
}
