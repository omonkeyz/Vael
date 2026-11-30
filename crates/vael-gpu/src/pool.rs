//! Host memory for the textures the title fills, and for their staging
//! buffers, cut from blocks made once.
//!
//! Each such texture had an allocation of its own and its staging buffer
//! another. On an RX 7900 XTX an allocation takes about 310 microseconds
//! whatever its size, on one thread (`texture::allocation_costs`), and a
//! texture cut from a block 6: the pass that makes the textures shaders
//! pick by index (`draw.rs` `heap_textures`) got through 350-500 of the
//! 24,000 queued when the world loads in each of its 250 ms turns, some
//! forty seconds of a world without its textures.
//! `VAEL_TEXTURE_POOL=0` makes every one an allocation of its own again.
//!
//! A piece given back is used again only two seconds later (nothing the card
//! was told before that is still running: Windows resets a card that takes
//! that long over one submission), and by then no list names it (the owners' rule, as for allocations of their own): a
//! texture's piece comes back when the last reference to the host texture
//! goes (an object of ours the texture holds says so), a staging buffer's
//! when the last list that recorded its copy is reset.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// Bytes of a block; pieces of more than half of one are not pooled (with
/// blocks made ahead, [`ahead`]: of more than one).
const BLOCK: u64 = 64 << 20;
/// Blocks with nothing in them that are kept.
const SPARE: usize = 2;
/// The same while the card has room ([`room`]): 4 GiB of them.
const SPARE_KEPT: usize = 64;
/// The same of blocks of staging buffers, which are the PC's memory: run
/// crash-1 held 5.2 GB of them.
const STAGING_KEPT: usize = 8;
/// How many are kept now.
static SPARES: AtomicUsize = AtomicUsize::new(SPARE);

/// Sets how many empty blocks stay, by the card's memory (budget and use):
/// [`SPARE_KEPT`] below 85 % ([`crate::host::keep_freed`]), else [`SPARE`].
/// Asked once a second.
pub(crate) fn room(memory: Option<[u64; 4]>) {
    let pressure = crate::residency::pressured();
    let limit = spares(memory, crate::host::keep_freed() && !pressure);
    SPARES.store(limit, Ordering::Relaxed);
    let tick = now();
    // A full pool can become idle while another subsystem needs the VRAM.
    // A busy allocator observes the new limit on its next allocation or tick.
    let texture_limit = texture_spares(limit, memory, crate::residency::critical_commit());
    if let Ok(mut pool) = TEXTURES.try_lock() {
        pool.reclaim(tick, texture_limit, true);
    }
    if crate::ramtex::on() {
        let ram_limit = if crate::ramtex::excess() > 0 { 0 } else { RAM_SPARE };
        if let Ok(mut pool) = RAM.try_lock() {
            pool.reclaim(tick, ram_limit, true);
        }
    }
    if let Ok(mut pool) = STAGING.try_lock() {
        let staging_limit = if crate::residency::critical_commit() {
            0
        } else if pressure {
            1
        } else {
            limit
        };
        pool.reclaim(tick, staging_limit, true);
    }
}

fn fullest_first() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VAEL_BLOCKS_FULLEST").is_none_or(|v| v != "0"))
}

fn spare_critical() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VAEL_TEXTURE_SPARE_CRITICAL").is_some_and(|v| v == "1");
        if on {
            tracing::info!("texture blocks with nothing in them are let go at once while commit is critical or the card is over its budget, as staging blocks are (VAEL_TEXTURE_SPARE_CRITICAL=1)");
        }
        on
    })
}

fn texture_spares(limit: usize, memory: Option<[u64; 4]>, critical: bool) -> usize {
    if !spare_critical() {
        return limit;
    }
    texture_spares_when(limit, memory, critical)
}

fn texture_spares_when(limit: usize, memory: Option<[u64; 4]>, critical: bool) -> usize {
    let over = matches!(memory, Some([budget, used, ..]) if used > budget);
    if critical || over { 0 } else { limit }
}

fn spares(memory: Option<[u64; 4]>, keep: bool) -> usize {
    match memory {
        Some([budget, used, ..]) if keep && u128::from(used) * 100 < u128::from(budget) * 85 => SPARE_KEPT,
        _ => SPARE,
    }
}

/// Milliseconds until a piece given back is used again. (It was three
/// frames, a tenth of a second while the title shows a loading screen at 30
/// a second, with up to 18 submissions in the air.)
const REST: u64 = 2500;

fn now() -> u64 {
    crate::host::now_ms()
}

pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VAEL_TEXTURE_POOL").is_none_or(|v| v != "0"))
}

/// How many blocks of textures are made ahead, so that one has been there
/// for a while when its first piece is taken (`VAEL_RIPE_BLOCKS`, 12;
/// 0: none, and new blocks are used at once, as before).
///
/// A page fault of lists already on the card, in a texture made the same
/// tenth of a second as the first piece of a block made for it, lost the
/// device in runs n08 and n11 (2026-11-25): the title gives a slot that
/// those lists read by index a new texture. Why the card does not have the
/// new block's addresses yet is not known (n11 waited for `MakeResident`;
/// `indirect::tests::new_blocks_under_readers` never loses it). A block that
/// every submission begun before its making has left behind ([`Ripe`]) has
/// no such lists: pieces are cut from those first.
fn ahead() -> usize {
    static AHEAD: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *AHEAD.get_or_init(|| std::env::var("VAEL_RIPE_BLOCKS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(12))
}

/// Submissions begun and finished ([`crate::host::submissions`]), and how
/// many blocks to make ahead (0: every block is ripe at once).
#[derive(Clone, Copy)]
struct Ripe {
    started: u64,
    finished: u64,
    ahead: usize,
}

impl Ripe {
    const ALL: Ripe = Ripe { started: 0, finished: 0, ahead: 0 };

    fn now() -> Ripe {
        let (started, finished) = crate::host::submissions();
        // Not more than are kept ([`room`]): they would go and be made again.
        Ripe { started, finished, ahead: ahead().min(SPARES.load(Ordering::Relaxed)) }
    }

    fn is<B>(self, block: &Block<B>) -> bool {
        self.ahead == 0 || block.made <= self.finished
    }
}

/// Pieces cut from blocks that were not ripe, for want of a ripe one.
static UNRIPE: AtomicU64 = AtomicU64::new(0);

/// The free ranges of a block: start and length, never two that touch.
struct Ranges(BTreeMap<u64, u64>, u64);

impl Ranges {
    fn new(size: u64) -> Ranges {
        Ranges(BTreeMap::from([(0, size)]), size)
    }

    /// The lowest place for `len` bytes at a multiple of `align`.
    fn take(&mut self, len: u64, align: u64) -> Option<u64> {
        let (start, size, at) = self.0.iter().find_map(|(&start, &size)| {
            let at = start.next_multiple_of(align);
            (at + len <= start + size).then_some((start, size, at))
        })?;
        self.0.remove(&start);
        if at > start {
            self.0.insert(start, at - start);
        }
        if at + len < start + size {
            self.0.insert(at + len, start + size - at - len);
        }
        self.1 -= len;
        Some(at)
    }

    fn give(&mut self, mut start: u64, mut len: u64) {
        self.1 += len;
        if let Some((&before, &size)) = self.0.range(..start).next_back()
            && before + size == start
        {
            self.0.remove(&before);
            (start, len) = (before, len + size);
        }
        if let Some(size) = self.0.remove(&(start + len)) {
            len += size;
        }
        self.0.insert(start, len);
    }

    fn whole(&self, size: u64) -> bool {
        self.0.get(&0) == Some(&size)
    }

    fn total(&self) -> u64 {
        self.1
    }

    fn fits(&self, len: u64, align: u64) -> bool {
        self.0.iter().any(|(&start, &size)| start.next_multiple_of(align) + len <= start + size)
    }
}

/// A part of a block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Piece {
    block: usize,
    start: u64,
    len: u64,
}

struct Block<B> {
    memory: B,
    free: Ranges,
    /// The end of the highest piece ever taken: above it the memory is as
    /// it was made (zeros).
    used_to: u64,
    /// The newest submission begun when it was made ([`Ripe`]).
    made: u64,
    /// When that was (ms).
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    since: u64,
}

enum Found<B> {
    Taken((Piece, B, bool)),
    Grow,
    Refused,
}

struct Pool<B> {
    /// `None`: a block let go, its place to be used again.
    blocks: Vec<Option<Block<B>>>,
    /// Pieces given back, and when each may be used again.
    resting: VecDeque<(u64, Piece)>,
    /// The empty blocks it was last told to keep, and the most it keeps.
    spare: usize,
    most: usize,
    retry_growth_at: u64,
}

impl<B: Clone> Pool<B> {
    const fn new(most: usize) -> Pool<B> {
        Pool { blocks: Vec::new(), resting: VecDeque::new(), spare: 0, most, retry_growth_at: 0 }
    }

    /// A piece of `len` bytes and the memory it lies in, and whether that
    /// part was ever used before; `make` makes a block when none has room.
    fn take(&mut self, len: u64, align: u64, now: u64, make: impl FnMut() -> Option<B>) -> Option<(Piece, B, bool)> {
        self.take_ripe(len, align, now, Ripe::ALL, make)
    }

    /// The same from a block that is ripe, if one has room; `make` makes one
    /// ahead too, when few are empty.
    fn take_ripe(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        mut make: impl FnMut() -> Option<B>,
    ) -> Option<(Piece, B, bool)> {
        // With blocks made ahead, what would be an allocation of its own (and
        // new when the card first reads it) lies in one of those too.
        if len == 0 || len > if ripe.ahead > 0 { BLOCK } else { BLOCK / 2 } {
            return None;
        }
        self.rested(now);
        let found = self.find(len, align, ripe);
        // A failed 64 MiB block must not trigger another driver call for each
        // small texture. Existing free ranges remain usable during backoff.
        let (i, start) = match found {
            Some(found) => found,
            None => {
                let memory = self.grow(now, &mut make)?;
                let i = self.add(memory, ripe.started);
                (i, self.blocks[i].as_mut()?.free.take(len, align)?)
            }
        };
        if ripe.ahead > 0 {
            if !ripe.is(self.blocks[i].as_ref()?) {
                let n = UNRIPE.fetch_add(1, Ordering::Relaxed) + 1;
                if n.is_power_of_two() {
                    tracing::info!("textures cut from blocks made while lists ran that still run: {n}");
                }
            }
            let empty = self.blocks.iter().flatten().filter(|b| b.free.whole(BLOCK)).count();
            if empty < ripe.ahead
                && let Some(memory) = self.grow(now, &mut make)
            {
                self.add(memory, ripe.started);
            }
        }
        let block = self.blocks[i].as_mut()?;
        let again = start < block.used_to;
        block.used_to = block.used_to.max(start + len);
        Some((Piece { block: i, start, len }, block.memory.clone(), again))
    }

    fn take_found(&mut self, len: u64, align: u64, now: u64, ripe: Ripe) -> Found<B> {
        if len == 0 || len > if ripe.ahead > 0 { BLOCK } else { BLOCK / 2 } {
            return Found::Refused;
        }
        self.rested(now);
        match self.find(len, align, ripe) {
            Some((i, start)) => self.cut(i, start, len, ripe).map_or(Found::Refused, Found::Taken),
            None => Found::Grow,
        }
    }

    fn cut(&mut self, i: usize, start: u64, len: u64, ripe: Ripe) -> Option<(Piece, B, bool)> {
        let block = self.blocks[i].as_mut()?;
        if ripe.ahead > 0 && !ripe.is(block) {
            let n = UNRIPE.fetch_add(1, Ordering::Relaxed) + 1;
            if n.is_power_of_two() {
                tracing::info!("textures cut from blocks made while lists ran that still run: {n}");
            }
        }
        let again = start < block.used_to;
        block.used_to = block.used_to.max(start + len);
        Some((Piece { block: i, start, len }, block.memory.clone(), again))
    }

    fn may_grow(&self, now: u64) -> bool {
        now >= self.retry_growth_at
    }

    fn take_from_new(&mut self, block: Option<B>, made: u64, len: u64, align: u64, now: u64, ripe: Ripe) -> Option<(Piece, B, bool)> {
        let Some(memory) = block else {
            self.retry_growth_at = now.saturating_add(500);
            return None;
        };
        let i = self.add(memory, made);
        let start = self.blocks[i].as_mut()?.free.take(len, align)?;
        self.cut(i, start, len, ripe)
    }

    fn wants_ahead(&self, ripe: Ripe, now: u64) -> bool {
        ripe.ahead > 0
            && self.may_grow(now)
            && self.blocks.iter().flatten().filter(|b| b.free.whole(BLOCK)).count() < ripe.ahead
    }

    fn add_ahead(&mut self, block: Option<B>, made: u64, now: u64) -> bool {
        match block {
            Some(memory) => {
                self.add(memory, made);
                true
            }
            None => {
                self.retry_growth_at = now.saturating_add(500);
                false
            }
        }
    }

    fn find(&mut self, len: u64, align: u64, ripe: Ripe) -> Option<(usize, u64)> {
        if self.spare <= SPARE && fullest_first() {
            let fullest = self
                .blocks
                .iter()
                .enumerate()
                .filter_map(|(i, b)| b.as_ref().map(|b| (i, b)))
                .filter(|(_, b)| ripe.is(b) && b.free.fits(len, align))
                .min_by_key(|(i, b)| (b.free.total(), *i))
                .map(|(i, _)| i);
            if let Some(i) = fullest
                && let Some(start) = self.blocks[i].as_mut().and_then(|b| b.free.take(len, align))
            {
                return Some((i, start));
            }
        }
        for (i, block) in self.blocks.iter_mut().enumerate() {
            if let Some(block) = block
                && ripe.is(block)
                && let Some(start) = block.free.take(len, align)
            {
                return Some((i, start));
            }
        }
        if ripe.ahead == 0 {
            return None;
        }
        let mut unripe: Vec<(u64, usize)> =
            self.blocks.iter().enumerate().filter_map(|(i, b)| Some((b.as_ref()?.made, i))).collect();
        unripe.sort_unstable();
        unripe.into_iter().find_map(|(_, i)| Some((i, self.blocks[i].as_mut()?.free.take(len, align)?)))
    }

    fn take_existing(&mut self, len: u64, align: u64, now: u64, ripe: Ripe) -> Option<(Piece, B, bool)> {
        if len == 0 || len > BLOCK {
            return None;
        }
        self.rested(now);
        let (i, start) = self.find(len, align, ripe)?;
        let block = self.blocks[i].as_mut()?;
        let again = start < block.used_to;
        block.used_to = block.used_to.max(start + len);
        Some((Piece { block: i, start, len }, block.memory.clone(), again))
    }

    fn fits_existing(&self, len: u64, align: u64) -> bool {
        len > 0 && len <= BLOCK && self.blocks.iter().flatten().any(|b| b.free.fits(len, align))
    }

    fn grow(&mut self, now: u64, make: &mut impl FnMut() -> Option<B>) -> Option<B> {
        if now < self.retry_growth_at {
            return None;
        }
        let block = make();
        if block.is_none() {
            self.retry_growth_at = now.saturating_add(500);
        }
        block
    }

    fn add(&mut self, memory: B, made: u64) -> usize {
        let i = match self.blocks.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                self.blocks.push(None);
                self.blocks.len() - 1
            }
        };
        self.blocks[i] = Some(Block { memory, free: Ranges::new(BLOCK), used_to: 0, made, since: crate::host::now_ms() });
        i
    }

    fn give(&mut self, piece: Piece, now: u64) {
        self.resting.push_back((now + REST, piece));
    }

    /// Makes the pieces that rested long enough free, and lets go of empty
    /// blocks past [`SPARE`].
    fn rested(&mut self, now: u64) {
        self.reclaim(now, SPARES.load(Ordering::Relaxed), false);
    }

    fn reclaim(&mut self, now: u64, limit: usize, sweep: bool) {
        let mut any = false;
        while let Some(&(ready, piece)) = self.resting.front()
            && ready <= now
        {
            self.resting.pop_front();
            if let Some(block) = self.blocks[piece.block].as_mut() {
                block.free.give(piece.start, piece.len);
                any |= block.free.whole(BLOCK);
            }
        }
        // (Without a piece given back too, once there is less room.)
        let most = limit.min(self.most);
        let previous = std::mem::replace(&mut self.spare, most);
        if sweep || any || most < previous {
            let mut spare = 0;
            for block in &mut self.blocks {
                if block.as_ref().is_some_and(|b| b.free.whole(BLOCK)) {
                    spare += 1;
                    if spare > most {
                        *block = None;
                    }
                }
            }
        }
    }

    fn blocks(&self) -> usize {
        self.blocks.iter().flatten().count()
    }

    fn empty_blocks(&self) -> usize {
        self.blocks.iter().flatten().filter(|b| b.free.whole(BLOCK)).count()
    }

    fn resting_in(&self) -> Vec<u64> {
        let mut resting = vec![0u64; self.blocks.len()];
        for (_, piece) in &self.resting {
            if let Some(r) = resting.get_mut(piece.block) {
                *r += piece.len;
            }
        }
        resting
    }

    fn fill(&self) -> ([usize; 4], u64) {
        let resting = self.resting_in();
        let mut fill = [0usize; 4];
        for (i, block) in self.blocks.iter().enumerate() {
            let Some(block) = block else { continue };
            let held = BLOCK.saturating_sub(block.free.total() + resting[i]);
            fill[((held * 4 / BLOCK) as usize).min(3)] += 1;
        }
        (fill, resting.iter().sum())
    }
}

/// A mapped upload buffer's memory.
#[derive(Clone)]
struct Upload(ID3D12Resource, *mut u8);
// SAFETY: the mapping is written by the owners of its pieces, each its own.
unsafe impl Send for Upload {}

static TEXTURES: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::new(SPARE_KEPT));
static TEXTURES_GROWING: Mutex<()> = Mutex::new(());
static RAM: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::new(RAM_SPARE));
const RAM_SPARE: usize = 1;
static RAM_HELD: AtomicU64 = AtomicU64::new(0);

pub(crate) fn ram_blocks_bytes() -> u64 {
    lock(&RAM).blocks() as u64 * BLOCK
}

pub(crate) fn ram_held() -> u64 {
    RAM_HELD.load(Ordering::Relaxed)
}

pub(crate) fn ram_free() -> u64 {
    ram_blocks_bytes().saturating_sub(ram_held())
}
static STAGING: Mutex<Pool<Upload>> = Mutex::new(Pool::new(STAGING_KEPT));

fn lock<T>(m: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Bytes of the pieces textures hold now.
static HELD: AtomicU64 = AtomicU64::new(0);

/// Bytes of the texture blocks no texture holds: the card's memory in use
/// by us that new textures take first.
pub(crate) fn texture_room() -> u64 {
    (lock(&TEXTURES).blocks() as u64 * BLOCK).saturating_sub(HELD.load(Ordering::Relaxed))
}

pub(crate) fn texture_blocks_bytes() -> u64 {
    lock(&TEXTURES).blocks() as u64 * BLOCK
}

pub(crate) fn texture_held() -> u64 {
    HELD.load(Ordering::Relaxed)
}

pub(crate) fn block_fill() -> ([usize; 4], u64) {
    let pool = lock(&TEXTURES);
    pool.fill()
}

pub(crate) fn holes_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| on() && std::env::var_os("VAEL_CARD_HOLES").is_none_or(|v| v != "0"))
}

const HOLE_ALIGN: u64 = 64 << 10;

thread_local! {
    static HOLE_ONLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) struct HoleOnly(bool);

impl Drop for HoleOnly {
    fn drop(&mut self) {
        HOLE_ONLY.set(self.0);
    }
}

pub(crate) fn hole_only_guard() -> HoleOnly {
    HoleOnly(HOLE_ONLY.replace(true))
}

pub(crate) fn hole_only() -> bool {
    HOLE_ONLY.get()
}

pub(crate) fn hole_for(bytes: u64) -> bool {
    holes_on() && hole_fits(&lock(&TEXTURES), bytes)
}

fn hole_fits<B: Clone>(pool: &Pool<B>, bytes: u64) -> bool {
    pool.fits_existing(bytes.max(1).next_multiple_of(HOLE_ALIGN), HOLE_ALIGN)
}

/// For the memory line: blocks of textures and of staging buffers, in MiB.
#[cfg(feature = "diagnostics")]
pub(crate) fn memory() -> [u64; 2] {
    [lock(&TEXTURES).blocks() as u64 * (BLOCK >> 20), lock(&STAGING).blocks() as u64 * (BLOCK >> 20)]
}

/// Part of a block of mapped upload memory, back in the pool when dropped.
pub(crate) struct StagingPiece(Piece);

impl Drop for StagingPiece {
    fn drop(&mut self) {
        lock(&STAGING).give(self.0, now());
    }
}

/// `bytes` of upload memory, all zeros: the buffer it lies in, where in
/// that buffer, and its mapping. `None`: not pooled.
pub(crate) fn staging(host: &crate::host::Host, bytes: u64) -> Option<(StagingPiece, ID3D12Resource, u64, *mut u8)> {
    if !on() {
        return None;
    }
    // Copies from a buffer begin at multiples of 512.
    let bytes = bytes.next_multiple_of(512);
    let (piece, memory, again) = lock(&STAGING).take(bytes, 512, now(), || {
        // Only gate speculative bindless prefetch on staging-pool growth
        // headroom; table-bound textures and decoration bakes are sampled
        // immediately and would otherwise read uninitialized/reused VRAM.
        let speculative = crate::texture::PICKING.get().is_some() && !crate::texture::BAKING.get();
        if speculative && !crate::residency::allow_staging_growth(false) {
            return None;
        }
        let _at = crate::host::memwait::at(crate::host::memwait::SITE_STAGING);
        let (buffer, data) = host.upload_buffer(BLOCK)?;
        crate::host::name(&buffer, || "staging of textures (a block)".into());
        Some(Upload(buffer, data))
    })?;
    if staging_ahead() && staging_wants_ahead(&lock(&STAGING), now(), true) {
        staging_maker::wake();
    }
    let owned = StagingPiece(piece);
    // SAFETY: the piece lies in the block's mapping.
    let data = unsafe { memory.1.add(piece.start as usize) };
    if again {
        // What is not detiled into it (an unmapped texture) uploads zeros,
        // as from a buffer of its own.
        // SAFETY: the piece is ours alone.
        unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
    }
    Some((owned, memory.0, piece.start, data))
}

/// An object the host texture holds and releases when it goes: its piece
/// is free then.
#[repr(C)]
struct Reclaim {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    piece: Piece,
    ram: bool,
}

struct Methods([*const (); 3]);
// SAFETY: function addresses only.
unsafe impl Sync for Methods {}

static RECLAIM: Methods = Methods([query as *const (), add_ref as *const (), release as *const ()]);

unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    const E_NOINTERFACE: HRESULT = HRESULT(0x8000_4002_u32 as i32);
    // SAFETY: COM's arguments.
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
    E_NOINTERFACE
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: one of ours, alive while a reference to it is.
    unsafe { (*this.cast::<Reclaim>()).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: as above; the last reference frees the box it was made as.
    unsafe {
        let left = (*this.cast::<Reclaim>()).references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            let gone = Box::from_raw(this.cast::<Reclaim>());
            if gone.ram {
                RAM_HELD.fetch_sub(gone.piece.len, Ordering::Relaxed);
                lock(&RAM).give(gone.piece, now());
            } else {
                HELD.fetch_sub(gone.piece.len, Ordering::Relaxed);
                lock(&TEXTURES).give(gone.piece, now());
            }
        }
        left
    }
}

/// Whether textures of 64 KiB and less are placed at multiples of 4 KiB in
/// their block, where the host allows it (as before; `VAEL_POOL_SMALL=0`:
/// at multiples of 64 KiB, as every other texture).
///
/// From an earlier version, where 64 KiB multiples
/// are the default: the two device losses of the night of 2026-11-25 with
/// the pool in that version's report (runs steps-ab2 and start-3) faulted in
/// the same kind of texture: 256x256, block-compressed, 7 levels, placed at
/// a 4 KiB multiple that is no 64 KiB one (offsets 0x406000 and 0x3fe6000 of
/// their blocks), never used before, read by the card the moment its slot
/// was made; the descriptor's base of both lies 0xa000 into the piece, on a
/// 64 KiB multiple, and its first level of 32 KiB from there ends 0x2000
/// past the piece. Why the card faulted there is not proven; textures at
/// 64 KiB multiples have none of that, for some memory (at most 60 KiB a
/// small texture).
fn small_placement() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VAEL_POOL_SMALL") {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VAEL_POOL_SMALL").is_none_or(|v| v != "0"))
}

/// Diagnostics: whether the card reads a pooled texture inside the piece it
/// was placed in. A block's address is taken as the lowest of its textures'
/// descriptor bases less their pieces' starts (a texture's first level may
/// lie past its piece's start, never before it); a texture whose first level
/// the card would read from past its piece's end is said loudly.
#[cfg(feature = "diagnostics")]
fn where_the_card_reads(heap: &ID3D12Heap, texture: &ID3D12Resource, piece: Piece) {
    static BLOCKS: Mutex<Vec<(usize, u64)>> = Mutex::new(Vec::new());
    static SAID: AtomicU64 = AtomicU64::new(0);
    let Some(base) = crate::book::address(texture) else { return };
    let Some(seen) = base.checked_sub(piece.start) else { return };
    let raw = heap.as_raw() as usize;
    let block = {
        let mut blocks = BLOCKS.lock().unwrap_or_else(|e| e.into_inner());
        match blocks.iter_mut().find(|b| b.0 == raw) {
            Some(b) => {
                b.1 = b.1.min(seen);
                b.1
            }
            None => {
                if blocks.len() >= 4096 {
                    blocks.remove(0);
                }
                blocks.push((raw, seen));
                seen
            }
        }
    };
    let into = base - block - piece.start;
    // SAFETY: a live texture.
    let desc = unsafe { texture.GetDesc() };
    // The first level's bytes, as a copy would have them.
    let mut level = 0u64;
    if let Some(host) = crate::host::made_host() {
        // SAFETY: plain query of a valid description.
        unsafe { host.device.GetCopyableFootprints(&desc, 0, 1, 0, None, None, None, Some(&raw mut level)) };
    }
    if into + level > piece.len {
        let n = SAID.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 50 || n.is_power_of_two() {
            tracing::error!(
                times = n,
                base = format_args!("{base:#x}"),
                piece_start = format_args!("{:#x}", piece.start),
                piece_len = format_args!("{:#x}", piece.len),
                into = format_args!("{into:#x}"),
                first_level_bytes = format_args!("{level:#x}"),
                width = desc.Width,
                height = desc.Height,
                levels = desc.MipLevels,
                format = desc.Format.0,
                "POOL: the card reads a pooled texture's first level past the end of the piece it was placed in"
            );
        }
    }
    // Every placement offset and where the first level lies, a few of them.
    static SHOWN: AtomicU64 = AtomicU64::new(0);
    if into > 0 && SHOWN.fetch_add(1, Ordering::Relaxed) < 40 {
        tracing::info!(
            into = format_args!("{into:#x}"),
            piece_start = format_args!("{:#x}", piece.start),
            piece_len = format_args!("{:#x}", piece.len),
            width = desc.Width,
            height = desc.Height,
            levels = desc.MipLevels,
            format = desc.Format.0,
            alignment = desc.Alignment,
            "pool: a texture's first level lies past its piece's start"
        );
    }
}

/// Textures made in the last second ([`fresh`]), and when.
static RECENT: Mutex<VecDeque<(usize, u64)>> = Mutex::new(VecDeque::new());

/// Whether `texture` was made in a block in the last second.
pub(crate) fn fresh(texture: &ID3D12Resource) -> bool {
    let raw = texture.as_raw() as usize;
    let since = now().saturating_sub(1000);
    RECENT.lock().unwrap_or_else(|e| e.into_inner()).iter().rev().take_while(|r| r.1 >= since).any(|r| r.0 == raw)
}

fn made_now(texture: &ID3D12Resource) {
    let now = now();
    let raw = texture.as_raw() as usize;
    {
        let mut recent = RECENT.lock().unwrap_or_else(|e| e.into_inner());
        while recent.front().is_some_and(|r| r.1 + 1000 < now) {
            recent.pop_front();
        }
        recent.push_back((raw, now));
    }
    if !crate::descriptor::host::show_new_later() {
        return;
    }
    let begun = crate::host::submissions().0;
    NEWEST_BEGUN.fetch_max(begun, Ordering::Relaxed);
    let mut unseen = UNSEEN.lock().unwrap_or_else(|e| e.into_inner());
    let finished = crate::host::submissions().1;
    // Those every submission begun before them has left behind are no
    // one's concern any more (and a raw pointer may come again).
    unseen.retain(|_, b| *b > finished);
    unseen.insert(raw, begun);
}

/// Pooled textures made while submissions begun before them may still run:
/// the submissions begun when each was made (with
/// `crate::descriptor::host::show_new_later` only).
static UNSEEN: std::sync::LazyLock<Mutex<std::collections::HashMap<usize, u64>>> = std::sync::LazyLock::new(Default::default);
/// The newest of those numbers (nothing to look up once it has finished).
static NEWEST_BEGUN: AtomicU64 = AtomicU64::new(0);

/// Whether a texture was made in a block while a submission begun before
/// it may still run ([`begun_before`]).
fn any_unseen() -> bool {
    NEWEST_BEGUN.load(Ordering::Relaxed) > crate::host::submissions().1
}

/// The submissions begun when `texture` was made in a block, if one of
/// those may still be on the card: lists already sent then must not find it
/// in a slot they read by index (`crate::descriptor::host::show_new_later`).
/// Every device loss with the pool in the report of
/// an earlier version (runs n08, n11, n15, steps-ab2, start-3 and a
/// user's play-1125-2107) was a page fault at the first byte of a texture
/// made that very millisecond, its title slot changed "at once" while lists
/// sent before it read that slot by index.
pub(crate) fn begun_before(texture: &ID3D12Resource) -> Option<u64> {
    if !any_unseen() {
        return None;
    }
    let finished = crate::host::submissions().1;
    let raw = texture.as_raw() as usize;
    let unseen = UNSEEN.lock().unwrap_or_else(|e| e.into_inner());
    unseen.get(&raw).copied().filter(|&begun| begun > finished)
}

/// Makes `texture` give `piece` back when the last reference to it goes.
const BLOCK_KEY: GUID = GUID::from_u128(0x6f0e2f0c_5a59_4b1e_9a3f_7f4d2c9be713);

pub(crate) fn in_block(texture: &ID3D12Resource) -> bool {
    let mut size = 0u32;
    unsafe { texture.GetPrivateData(&BLOCK_KEY, &mut size, None) }.is_ok() && size != 0
}

fn give_back_with(texture: &ID3D12Resource, piece: Piece, ram: bool) {
    const KEY: GUID = BLOCK_KEY;
    let made = Box::into_raw(Box::new(Reclaim { methods: &RECLAIM.0, references: AtomicU32::new(1), piece, ram }));
    // SAFETY: a COM object of ours with one reference, which this takes and
    // drops at the end; the texture takes its own.
    unsafe {
        let object = IUnknown::from_raw(made.cast());
        if texture.SetPrivateDataInterface(&KEY, &object).is_err() {
            // Never given back: the piece stays taken, nothing is reused
            // under a texture that may be alive.
            std::mem::forget(object);
        }
    }
}

/// A texture of `desc` (no target, depth or unordered access) in a block;
/// `None`: not pooled, or the host refused.
///
/// # Safety
/// `desc` is a valid description.
pub(crate) unsafe fn texture(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> Option<ID3D12Resource> {
    unsafe { card_texture(device, desc, state, true) }
}

pub(crate) unsafe fn texture_in_hole(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> Option<ID3D12Resource> {
    if !holes_on() {
        return None;
    }
    unsafe { card_texture(device, desc, state, false) }
}

unsafe fn card_texture(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
    grow: bool,
) -> Option<ID3D12Resource> {
    if !on() {
        return None;
    }
    // Small textures lie at multiples of 4 KiB where the host allows it
    // (the top mip is 64 KiB at most) and [`small_placement`] says so: 64 KiB
    // each otherwise.
    // SAFETY: the caller's description.
    let mut d = unsafe { *desc };
    d.Alignment = if small_placement() { u64::from(D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT) } else { 0 };
    // SAFETY: plain queries.
    let mut info = unsafe { device.GetResourceAllocationInfo(0, &[d]) };
    if info.SizeInBytes == u64::MAX || info.Alignment != d.Alignment {
        d.Alignment = 0;
        info = unsafe { device.GetResourceAllocationInfo(0, &[d]) };
    }
    if info.SizeInBytes == u64::MAX {
        return None;
    }
    #[cfg_attr(not(feature = "diagnostics"), allow(unused_variables))]
    let (piece, heap, again) = if grow {
        take_card(info.SizeInBytes, info.Alignment.max(1), || card_block(device))?
    } else {
        lock(&TEXTURES).take_existing(info.SizeInBytes, info.Alignment.max(1), now(), Ripe::now())?
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: the piece is no one else's; the heap lives while a piece of
    // it is taken.
    let result = unsafe { device.CreatePlacedResource(&heap, piece.start, &d, state, None, &mut made) };
    match (result, made) {
        (Ok(()), Some(made)) => {
            HELD.fetch_add(piece.len, Ordering::Relaxed);
            give_back_with(&made, piece, false);
            made_now(&made);
            #[cfg(feature = "diagnostics")]
            {
                crate::book::made(&made, || "a texture in a block".into());
                where_the_card_reads(&heap, &made, piece);
                crate::book::block(&heap, &made, piece.start, BLOCK);
                crate::book::note(made.as_raw() as usize, || {
                    let block = lock(&TEXTURES).blocks.get(piece.block).and_then(Option::as_ref).map(|b| (b.made, b.since));
                    let (submission, since) = block.unwrap_or_default();
                    format!(
                        "; piece {:#x}+{:#x} of block {} {:#x} made {:.1} s before it at submission {submission}, used before: {again}, made at submissions {:?}",
                        piece.start,
                        piece.len,
                        piece.block,
                        heap.as_raw() as usize,
                        now().saturating_sub(since) as f64 / 1e3,
                        crate::host::submissions()
                    )
                });
            }
            Some(made)
        }
        _ => {
            lock(&TEXTURES).give(piece, now());
            None
        }
    }
}

fn card_block(device: &ID3D12Device) -> Option<ID3D12Heap> {
    crate::host::memwait::sized(BLOCK);
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: BLOCK,
        Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES | crate::host::not_resident(),
    };
    let mut heap: Option<ID3D12Heap> = None;
    let making = std::time::Instant::now();
    if let Err(e) = unsafe { device.CreateHeap(&desc, &mut heap) } {
        crate::residency::allocation_error(&e);
        tracing::warn!(error = %e, "no block of texture memory");
    }
    crate::host::memwait::made(crate::host::memwait::CARD_BLOCK, making);
    if let Some(h) = &heap
        && let Err(e) = crate::host::resident(crate::host::memwait::CARD_BLOCK, device, h).and_then(|()| crate::host::mapped(crate::host::memwait::CARD_BLOCK, device))
    {
        tracing::warn!(error = %e, "a block of texture memory is not resident");
        return None;
    }
    heap
}

fn ahead_off_thread() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VAEL_BLOCKS_AHEAD_THREAD").is_none_or(|v| v != "0"))
}

fn take_card(len: u64, align: u64, make: impl FnMut() -> Option<ID3D12Heap>) -> Option<(Piece, ID3D12Heap, bool)> {
    if !ahead_off_thread() {
        return lock(&TEXTURES).take_ripe(len, align, now(), Ripe::now(), make);
    }
    let taken = take_unlocked(&TEXTURES, &TEXTURES_GROWING, len, align, now, Ripe::now, crate::host::submissions, make);
    if lock(&TEXTURES).wants_ahead(Ripe::now(), now()) {
        maker::wake();
    }
    taken
}

fn take_unlocked<B: Clone>(
    pool: &Mutex<Pool<B>>,
    growing: &Mutex<()>,
    len: u64,
    align: u64,
    now: impl Fn() -> u64,
    ripe: impl Fn() -> Ripe,
    submissions: impl Fn() -> (u64, u64),
    mut make: impl FnMut() -> Option<B>,
) -> Option<(Piece, B, bool)> {
    let found = |pool: &Mutex<Pool<B>>| {
        let mut p = pool.lock().unwrap_or_else(|e| e.into_inner());
        match p.take_found(len, align, now(), ripe()) {
            Found::Taken(taken) => Err(Some(taken)),
            Found::Refused => Err(None),
            Found::Grow if p.may_grow(now()) => Ok(()),
            Found::Grow => Err(None),
        }
    };
    if let Err(taken) = found(pool) {
        return taken;
    }
    let _one = match growing.try_lock() {
        Ok(one) => one,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            let began = std::time::Instant::now();
            let one = growing.lock().unwrap_or_else(|e| e.into_inner());
            crate::host::memwait::waited(crate::host::memwait::BLOCK_LOCK, began.elapsed().as_micros() as u64);
            one
        }
    };
    if let Err(taken) = found(pool) {
        return taken;
    }
    let block = make();
    let made = submissions().0;
    pool.lock().unwrap_or_else(|e| e.into_inner()).take_from_new(block, made, len, align, now(), ripe())
}

fn top_up<B: Clone>(
    pool: &Mutex<Pool<B>>,
    growing: &Mutex<()>,
    now: impl Fn() -> u64,
    ripe: impl Fn() -> Ripe,
    submissions: impl Fn() -> (u64, u64),
    mut make: impl FnMut() -> Option<B>,
) -> usize {
    let mut added = 0;
    loop {
        let _one = growing.lock().unwrap_or_else(|e| e.into_inner());
        let want = pool.lock().unwrap_or_else(|e| e.into_inner()).wants_ahead(ripe(), now());
        if !want {
            return added;
        }
        let block = make();
        let made = submissions().0;
        if !pool.lock().unwrap_or_else(|e| e.into_inner()).add_ahead(block, made, now()) {
            return added;
        }
        added += 1;
    }
}

mod maker {
    use std::sync::{Condvar, Mutex, OnceLock};

    struct Bell {
        rung: Mutex<bool>,
        ring: Condvar,
    }

    static BELL: OnceLock<Bell> = OnceLock::new();
    pub(super) static MADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    pub(super) fn wake() {
        let bell = BELL.get_or_init(|| {
            let started = std::thread::Builder::new().name("vael-blocks".into()).spawn(serve);
            if let Err(e) = started {
                tracing::warn!(error = %e, "no thread to make texture blocks ahead: they are made where a texture needs one");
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
            let added = super::top_up(&super::TEXTURES, &super::TEXTURES_GROWING, super::now, super::Ripe::now, crate::host::submissions, || super::card_block(&host.device));
            let n = MADE.fetch_add(added as u64, std::sync::atomic::Ordering::Relaxed) + added as u64;
            if added > 0 && (n - added as u64) / 64 != n / 64 {
                tracing::info!("texture blocks made ahead on a thread of their own (VAEL_BLOCKS_AHEAD_THREAD=0: where a texture needs one), since the start: {n}");
            }
        }
    }
}

fn staging_ahead() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VAEL_STAGING_AHEAD").is_none_or(|v| v != "0"))
}

fn staging_wants_ahead<B: Clone>(pool: &Pool<B>, now: u64, allowed: bool) -> bool {
    allowed && pool.may_grow(now) && pool.spare >= 1 && pool.empty_blocks() == 0
}

fn staging_allowed() -> bool {
    !crate::residency::critical_commit() && crate::residency::allow_staging_growth(false)
}

mod staging_maker {
    use std::sync::{Condvar, Mutex, OnceLock};

    struct Bell {
        rung: Mutex<bool>,
        ring: Condvar,
    }

    static BELL: OnceLock<Bell> = OnceLock::new();
    pub(super) static MADE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    pub(super) fn wake() {
        let bell = BELL.get_or_init(|| {
            let started = std::thread::Builder::new().name("vael-staging-blocks".into()).spawn(serve);
            if let Err(e) = started {
                tracing::warn!(error = %e, "no thread to make staging blocks ahead: they are made where a texture needs one");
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
            if !super::staging_wants_ahead(&super::lock(&super::STAGING), super::now(), super::staging_allowed()) {
                continue;
            }
            let made = {
                let _at = crate::host::memwait::at(crate::host::memwait::SITE_STAGING);
                host.upload_buffer(super::BLOCK)
            };
            let block = made.map(|(buffer, data)| {
                crate::host::name(&buffer, || "staging of textures (a block made ahead)".into());
                super::Upload(buffer, data)
            });
            if super::lock(&super::STAGING).add_ahead(block, 0, super::now()) {
                let n = MADE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if n.is_power_of_two() {
                    tracing::info!("staging blocks made ahead on a thread of their own (VAEL_STAGING_AHEAD=0: where a texture needs one), since the start: {n}");
                }
            }
        }
    }
}

fn ram_ripe() -> Ripe {
    let (started, finished) = crate::host::submissions();
    Ripe { started, finished, ahead: ahead().min(RAM_SPARE) }
}

fn ram_block(device: &ID3D12Device, allowed: &std::cell::Cell<u64>) -> Option<ID3D12Heap> {
    if allowed.get() == 0 {
        crate::ramtex::count(crate::ramtex::BLOCKS_REFUSED, 1);
        return None;
    }
    allowed.set(allowed.get() - 1);
    let make = || {
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: BLOCK,
            Properties: crate::ramtex::heap_properties(),
            Alignment: 0,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES | crate::host::not_resident(),
        };
        let mut heap: Option<ID3D12Heap> = None;
        unsafe { device.CreateHeap(&desc, &mut heap) }.map(|()| heap)
    };
    let heap = match make() {
        Ok(heap) => heap,
        Err(e) if crate::ramtex::refused_not_available(&e) => match make() {
            Ok(heap) => heap,
            Err(e) => {
                crate::residency::allocation_error(&e);
                tracing::warn!(error = %e, "no block of system memory for textures");
                return None;
            }
        },
        Err(e) => {
            crate::residency::allocation_error(&e);
            tracing::warn!(error = %e, "no block of system memory for textures");
            return None;
        }
    }?;
    if let Err(e) = crate::host::resident(crate::host::memwait::RAM_BLOCK, device, &heap).and_then(|()| crate::host::mapped(crate::host::memwait::RAM_BLOCK, device)) {
        tracing::warn!(error = %e, "a block of system memory for textures is not resident");
        return None;
    }
    crate::host::name(&heap, || "textures in system memory (a block)".into());
    Some(heap)
}

pub(crate) unsafe fn ram_texture(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> Option<ID3D12Resource> {
    if !on() {
        return None;
    }
    let mut d = unsafe { *desc };
    d.Alignment = if small_placement() { u64::from(D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT) } else { 0 };
    let mut info = unsafe { device.GetResourceAllocationInfo(0, &[d]) };
    if info.SizeInBytes == u64::MAX || info.Alignment != d.Alignment {
        d.Alignment = 0;
        info = unsafe { device.GetResourceAllocationInfo(0, &[d]) };
    }
    if info.SizeInBytes == u64::MAX {
        return None;
    }
    let budget = crate::ramtex::budget();
    let allowed = std::cell::Cell::new(budget.saturating_sub(crate::ramtex::charged()) / BLOCK);
    let (piece, heap, _) = lock(&RAM).take_ripe(info.SizeInBytes, info.Alignment.max(1), now(), ram_ripe(), || ram_block(device, &allowed))?;
    let mut made: Option<ID3D12Resource> = None;
    let result = unsafe { device.CreatePlacedResource(&heap, piece.start, &d, state, None, &mut made) };
    match (result, made) {
        (Ok(()), Some(made)) => {
            RAM_HELD.fetch_add(piece.len, Ordering::Relaxed);
            give_back_with(&made, piece, true);
            made_now(&made);
            #[cfg(feature = "diagnostics")]
            crate::book::made(&made, || "a texture in a block of system memory".into());
            Some(made)
        }
        _ => {
            lock(&RAM).give(piece, now());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texture_blocks_keep_no_spare_when_critical_or_over_budget() {
        let mb = |n: u64| n << 20;
        assert_eq!(texture_spares_when(64, Some([mb(6950), mb(6000), 0, 0]), false), 64);
        assert_eq!(texture_spares_when(2, Some([mb(6950), mb(6951), 0, 0]), false), 0);
        assert_eq!(texture_spares_when(64, Some([mb(6950), mb(6000), 0, 0]), true), 0);
        assert_eq!(texture_spares_when(2, None, false), 2);
        assert_eq!(texture_spares_when(2, None, true), 0);
    }

    #[test]
    fn ranges_are_cut_aligned_and_join_again() {
        let mut r = Ranges::new(1024);
        assert_eq!(r.take(100, 64), Some(0));
        assert_eq!(r.take(100, 64), Some(128));
        assert_eq!(r.take(28, 4), Some(100));
        assert_eq!(r.take(2000, 4), None);
        r.give(128, 100);
        r.give(0, 100);
        assert!(!r.whole(1024));
        r.give(100, 28);
        assert!(r.whole(1024));
    }

    #[test]
    fn holes_in_blocks_are_found_and_taken_without_a_new_block() {
        let mut pool2: Pool<u32> = Pool::new(SPARE);
        let (a, _, _) = pool2.take(BLOCK / 2, HOLE_ALIGN, 0, || Some(7)).unwrap();
        let (_b, _, _) = pool2.take(BLOCK / 2, HOLE_ALIGN, 0, || Some(8)).unwrap();
        assert_eq!(pool2.blocks(), 1);
        assert!(!hole_fits(&pool2, 1));
        assert!(pool2.take_existing(HOLE_ALIGN, HOLE_ALIGN, 0, Ripe::ALL).is_none());
        pool2.give(a, 0);
        pool2.rested(REST);
        assert!(hole_fits(&pool2, 3 << 20));
        assert!(hole_fits(&pool2, BLOCK / 2));
        assert!(!hole_fits(&pool2, BLOCK / 2 + 1));
        let (p, memory, again) = pool2.take_existing(3 << 20, HOLE_ALIGN, REST, Ripe::ALL).unwrap();
        assert_eq!((p.block, p.start, memory, again), (a.block, a.start, 7, true));
        assert_eq!(pool2.blocks(), 1);
        assert!(pool2.take_existing(BLOCK / 2, HOLE_ALIGN, REST, Ripe::ALL).is_none());
        assert_eq!(pool2.blocks(), 1);
        assert!(pool2.take(BLOCK / 4, HOLE_ALIGN, REST, || Some(9)).is_some());
    }

    #[test]
    fn under_pressure_pieces_go_to_the_fullest_block_so_sparse_ones_empty() {
        let mut pool: Pool<u32> = Pool::new(SPARE);
        let mut next = 0;
        let mut make = || {
            next += 1;
            Some(next)
        };
        let quarter = BLOCK / 4;
        let pieces: Vec<Piece> = (0..8).map(|_| pool.take(quarter, HOLE_ALIGN, 0, &mut make).unwrap().0).collect();
        assert_eq!(pool.blocks(), 2);
        for p in &pieces[..3] {
            pool.give(*p, 0);
        }
        pool.give(pieces[4], 0);
        pool.rested(REST);
        assert_eq!(pool.fill().0, [0, 1, 0, 1]);
        let (p, _, _) = pool.take_existing(quarter, HOLE_ALIGN, REST, Ripe::ALL).unwrap();
        assert_eq!(p.block, pieces[4].block);
        pool.give(pieces[3], REST);
        pool.reclaim(2 * REST, 0, true);
        assert_eq!(pool.blocks(), 1);
        assert_eq!(pool.fill(), ([0, 0, 0, 1], 0));
    }

    #[test]
    fn with_room_pieces_go_to_the_lowest_block_that_fits() {
        let mut pool: Pool<u32> = Pool::new(SPARE_KEPT);
        let mut next = 0;
        let mut make = || {
            next += 1;
            Some(next)
        };
        let quarter = BLOCK / 4;
        let pieces: Vec<Piece> = (0..8).map(|_| pool.take(quarter, HOLE_ALIGN, 0, &mut make).unwrap().0).collect();
        for p in &pieces[..3] {
            pool.give(*p, 0);
        }
        pool.give(pieces[4], 0);
        pool.reclaim(REST, SPARE_KEPT, false);
        assert_eq!(pool.find(quarter, HOLE_ALIGN, Ripe::ALL).map(|(i, _)| i), Some(pieces[0].block));
        pool.reclaim(REST, SPARE, false);
        assert_eq!(pool.find(quarter, HOLE_ALIGN, Ripe::ALL).map(|(i, _)| i), Some(pieces[4].block));
    }

    #[test]
    fn a_blocks_free_bytes_follow_takes_and_gives() {
        let mut free = Ranges::new(BLOCK);
        let a = free.take(1000, 256).unwrap();
        let b = free.take(5000, 4096).unwrap();
        assert_eq!(free.total(), free.0.values().sum::<u64>());
        free.give(a, 1000);
        assert_eq!(free.total(), BLOCK - 5000);
        free.give(b, 5000);
        assert_eq!(free.total(), BLOCK);
        assert!(free.whole(BLOCK));
    }

    #[test]
    fn empty_blocks_stay_while_the_card_has_room() {
        assert_eq!(spares(Some([100, 84, 0, 0]), true), SPARE_KEPT);
        assert_eq!(spares(Some([100, 85, 0, 0]), true), SPARE);
        assert_eq!(spares(Some([100, 10, 0, 0]), false), SPARE);
        assert_eq!(spares(None, true), SPARE);
    }

    #[test]
    fn the_system_memory_pool_keeps_one_spare_block_and_one_ahead() {
        let mut pool: Pool<u32> = Pool::new(RAM_SPARE);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let ripe = Ripe { started: 1, finished: 0, ahead: 12usize.min(RAM_SPARE) };
        let (piece, _, _) = pool.take_ripe(BLOCK / 4, 65536, 0, ripe, make).unwrap();
        assert_eq!(pool.blocks(), 2);
        for i in 0..6 {
            pool.add(100 + i, 0);
        }
        pool.reclaim(0, SPARE_KEPT, true);
        assert_eq!(pool.blocks(), 1 + RAM_SPARE);
        pool.give(piece, 0);
        pool.reclaim(REST, 0, true);
        assert_eq!(pool.blocks(), 0);
    }

    #[test]
    fn a_failed_block_is_not_retried_for_each_small_upload() {
        let mut pool: Pool<u32> = Pool::new(2);
        let calls = std::cell::Cell::new(0);
        let refuse = || { calls.set(calls.get() + 1); None };
        for size in [704008, 179720, 179720, 24080, 48648, 524288, 89616, 351760] {
            assert!(pool.take(size, 512, 12, refuse).is_none());
        }
        assert_eq!(calls.get(), 1);
        assert!(pool.take(24080, 512, 1012, || Some(1)).is_some());
    }

    #[test]
    fn budget_tick_reclaims_idle_blocks_without_reusing_live_or_resting_pieces() {
        let mut pool = Pool::new(STAGING_KEPT);
        let (held, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(1)).unwrap();
        let (resting, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(2)).unwrap();
        pool.give(resting, 0);
        for i in 0..12 {
            pool.add(i, 0);
        }
        pool.reclaim(0, SPARE_KEPT, true);
        assert_eq!(pool.blocks(), STAGING_KEPT + 1);
        pool.reclaim(REST - 1, SPARE, true);
        assert_eq!(pool.blocks(), SPARE + 1);
        assert_eq!(pool.resting.len(), 1);
        pool.reclaim(REST, 0, true);
        assert_eq!(pool.blocks(), 1);
        assert!(pool.resting.is_empty());
        pool.give(held, REST);
        pool.reclaim(2 * REST, 0, true);
        assert_eq!(pool.blocks(), 0);
    }

    #[test]
    fn pieces_never_overlap_and_rest_before_they_are_used_again() {
        let mut pool: Pool<u32> = Pool::new(SPARE);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let mut taken: Vec<Piece> = Vec::new();
        for i in 0..500u64 {
            let (p, _, again) = pool.take(65536 * (1 + i % 7), 65536, 0, make).unwrap();
            assert!(!again);
            assert!(taken.iter().all(|q| q.block != p.block || p.start + p.len <= q.start || q.start + q.len <= p.start));
            taken.push(p);
        }
        let blocks = pool.blocks();
        assert!(blocks >= 2);
        // Given back at 10: not used again before 10 + REST.
        let first = taken[0];
        pool.give(first, 10);
        let (p, _, _) = pool.take(first.len, 65536, 10 + REST - 1, make).unwrap();
        assert_ne!((p.block, p.start), (first.block, first.start));
        let (q, _, again) = pool.take(first.len, 65536, 10 + REST, make).unwrap();
        assert_eq!((q.block, q.start, again), (first.block, first.start, true));
        // Everything back: the empty blocks past the spare ones go.
        for p in taken.drain(1..).chain([p, q]) {
            pool.give(p, 20);
        }
        pool.rested(20 + REST);
        assert_eq!(pool.blocks(), blocks.min(SPARE));
        // Too big for a block, and a block that cannot be made.
        assert!(pool.take(BLOCK, 65536, 30, make).is_none());
        let mut none: Pool<u32> = Pool::new(SPARE);
        assert!(none.take(65536, 65536, 0, || None).is_none());
    }

    #[test]
    fn pieces_come_from_blocks_older_than_the_lists_that_run() {
        let mut pool: Pool<u64> = Pool::new(SPARE_KEPT);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let at = |started, finished| Ripe { started, finished, ahead: 2 };
        let take = |pool: &mut Pool<u64>, ripe| pool.take_ripe(BLOCK / 2, 65536, 0, ripe, make).unwrap().1;
        // Nothing runs: at once, and two are made ahead, one a time.
        assert_eq!(take(&mut pool, at(0, 0)), 1);
        assert_eq!(made.get(), 2);
        assert_eq!(take(&mut pool, at(0, 0)), 1);
        assert_eq!(made.get(), 3);
        // 4 is made while submission 5 runs.
        assert_eq!(take(&mut pool, at(5, 4)), 2);
        assert_eq!(made.get(), 4);
        assert_eq!(take(&mut pool, at(5, 4)), 2);
        assert_eq!(take(&mut pool, at(6, 4)), 3);
        assert_eq!(take(&mut pool, at(6, 4)), 3);
        // None is ripe: the oldest; it is ripe once 5 has finished.
        assert_eq!(take(&mut pool, at(7, 4)), 4);
        assert_eq!(take(&mut pool, at(7, 5)), 4);
        // A whole block's worth too.
        assert_eq!(pool.take_ripe(BLOCK, 65536, 0, at(8, 7), make).unwrap().1, 5);
        // Off: the first with room, whatever its age, none ahead.
        let n = made.get();
        assert_eq!(pool.take(BLOCK / 2, 65536, 0, make).unwrap().1, 6);
        assert_eq!(made.get(), n);
        assert!(pool.take(BLOCK, 65536, 0, make).is_none());
    }

    /// A pooled texture's piece comes back when its last reference goes, not
    /// before; its staging piece begins as zeros.
    #[test]
    fn a_texture_gives_its_piece_back_when_it_goes() {
        let Some(host) = crate::host::host() else { return };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 256,
            Height: 256,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        // SAFETY: a valid description.
        let Some(t) = (unsafe { texture(&host.device, &desc, D3D12_RESOURCE_STATE_COMMON) }) else { return };
        assert_eq!(crate::host::references(&t), 1, "what the texture holds is no reference to it");
        let resting = || lock(&TEXTURES).resting.len();
        let before = resting();
        let other = t.clone();
        drop(t);
        assert_eq!(resting(), before);
        drop(other);
        assert_eq!(resting(), before + 1);
        // SAFETY: the piece's mapping, 4096 bytes of it ours.
        unsafe {
            let (piece, _, at, data) = staging(host, 4096).unwrap();
            assert!(at.is_multiple_of(512));
            std::ptr::write_bytes(data, 0xAB, 4096);
            drop(piece);
            lock(&STAGING).rested(u64::MAX);
            let (_piece, _, _, data) = staging(host, 4096).unwrap();
            assert!((0..4096).all(|i| *data.add(i) == 0));
            // SAFETY: plain query.
            assert!(host.device.GetDeviceRemovedReason().is_ok());
        }
    }

    #[test]
    fn only_textures_cut_from_a_block_take_an_aliasing_barrier() {
        let Some(host) = crate::host::host() else { return };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 256,
            Height: 256,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_BC1_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let mut committed: Option<ID3D12Resource> = None;
        unsafe {
            host.device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut committed)
        }
        .expect("a committed texture");
        assert!(!in_block(&committed.expect("made")));
        if let Some(t) = unsafe { texture(&host.device, &desc, D3D12_RESOURCE_STATE_COMMON) } {
            assert!(in_block(&t));
        }
    }

    #[test]
    fn a_texture_placed_in_system_memory_lies_there_and_gives_its_piece_back_to_that_pool() {
        let Some(host) = crate::host::host() else { return };
        if !crate::ramtex::on() || crate::ramtex::budget() < 2 * BLOCK {
            eprintln!("no RAM budget for the test: {} MB", crate::ramtex::budget() >> 20);
            return;
        }
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 512,
            Height: 512,
            DepthOrArraySize: 1,
            MipLevels: 10,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_BC1_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let card_held = HELD.load(Ordering::Relaxed);
        let before = ram_held();
        let t = unsafe { ram_texture(&host.device, &desc, D3D12_RESOURCE_STATE_COMMON) }.expect("a texture in system memory");
        assert!(crate::ramtex::in_system_memory(&t));
        assert!(ram_held() > before);
        assert_eq!(HELD.load(Ordering::Relaxed), card_held);
        assert!(ram_blocks_bytes() >= BLOCK);
        let resting = || lock(&RAM).resting.len();
        let was = resting();
        drop(t);
        assert_eq!(resting(), was + 1);
        assert_eq!(ram_held(), before);
        let card = unsafe { texture(&host.device, &desc, D3D12_RESOURCE_STATE_COMMON) };
        if let Some(card) = card {
            assert!(!crate::ramtex::in_system_memory(&card));
        }
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
    }

    #[test]
    fn a_take_that_finds_room_makes_no_block_and_ahead_blocks_come_from_the_top_up() {
        let pool: Mutex<Pool<u32>> = Mutex::new(Pool::new(SPARE_KEPT));
        let growing = Mutex::new(());
        let ripe = || Ripe { started: 3, finished: 2, ahead: 2 };
        let made = std::cell::Cell::new(0u32);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let (_, memory, _) = take_unlocked(&pool, &growing, BLOCK / 4, 65536, || 0, ripe, || (3, 2), make).unwrap();
        assert_eq!((memory, made.get()), (1, 1));
        assert_eq!(pool.lock().unwrap().blocks(), 1);
        let (_, memory, _) = take_unlocked(&pool, &growing, BLOCK / 4, 65536, || 0, ripe, || (3, 2), make).unwrap();
        assert_eq!((memory, made.get()), (1, 1));
        assert!(pool.lock().unwrap().wants_ahead(ripe(), 0));
        assert_eq!(top_up(&pool, &growing, || 0, ripe, || (4, 2), make), 2);
        assert_eq!(made.get(), 3);
        assert!(!pool.lock().unwrap().wants_ahead(ripe(), 0));
        assert_eq!(top_up(&pool, &growing, || 0, ripe, || (4, 2), make), 0);
        let p = pool.lock().unwrap();
        let ahead: Vec<u64> = p.blocks.iter().flatten().filter(|b| b.free.whole(BLOCK)).map(|b| b.made).collect();
        assert_eq!(ahead, vec![4, 4]);
        assert!(p.blocks.iter().flatten().filter(|b| b.free.whole(BLOCK)).all(|b| !ripe().is(b)));
        assert!(p.blocks.iter().flatten().filter(|b| b.free.whole(BLOCK)).all(|b| Ripe { started: 9, finished: 4, ahead: 2 }.is(b)));
    }

    #[test]
    fn a_refused_block_backs_off_both_the_take_and_the_top_up() {
        let pool: Mutex<Pool<u32>> = Mutex::new(Pool::new(SPARE_KEPT));
        let growing = Mutex::new(());
        let ripe = || Ripe { started: 1, finished: 0, ahead: 2 };
        let tries = std::cell::Cell::new(0);
        let refuse = || {
            tries.set(tries.get() + 1);
            None
        };
        assert!(take_unlocked(&pool, &growing, 65536, 65536, || 10, ripe, || (1, 0), refuse).is_none());
        assert!(take_unlocked(&pool, &growing, 65536, 65536, || 20, ripe, || (1, 0), refuse).is_none());
        assert_eq!(top_up(&pool, &growing, || 30, ripe, || (1, 0), refuse), 0);
        assert_eq!(tries.get(), 1);
        assert_eq!(top_up(&pool, &growing, || 600, ripe, || (1, 0), || Some(5)), 2);
        assert!(take_unlocked(&pool, &growing, BLOCK + 1, 65536, || 600, ripe, || (1, 0), || Some(6)).is_none());
    }

    #[test]
    fn a_take_without_ahead_blocks_cuts_from_what_it_made_as_before() {
        let pool: Mutex<Pool<u32>> = Mutex::new(Pool::new(SPARE));
        let growing = Mutex::new(());
        let (p, memory, again) = take_unlocked(&pool, &growing, BLOCK / 2, 65536, || 0, || Ripe::ALL, || (0, 0), || Some(7)).unwrap();
        assert_eq!((p.block, p.start, memory, again), (0, 0, 7, false));
        assert!(!pool.lock().unwrap().wants_ahead(Ripe::ALL, 0));
        assert!(take_unlocked(&pool, &growing, BLOCK / 2 + 1, 65536, || 0, || Ripe::ALL, || (0, 0), || Some(8)).is_none());
    }

    #[test]
    fn threads_short_of_room_at_once_make_one_block_between_them() {
        let pool: std::sync::Arc<Mutex<Pool<u32>>> = std::sync::Arc::new(Mutex::new(Pool::new(SPARE_KEPT)));
        let growing = std::sync::Arc::new(Mutex::new(()));
        let made = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (pool, growing, made) = (pool.clone(), growing.clone(), made.clone());
                std::thread::spawn(move || {
                    let make = || {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        Some(made.fetch_add(1, Ordering::SeqCst) + 1)
                    };
                    take_unlocked(&pool, &growing, BLOCK / 16, 65536, || 0, || Ripe::ALL, || (0, 0), make).map(|t| t.1)
                })
            })
            .collect();
        let memories: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(made.load(Ordering::SeqCst), 1);
        assert!(memories.iter().all(|m| *m == Some(1)));
        assert_eq!(pool.lock().unwrap().blocks(), 1);
    }
}
