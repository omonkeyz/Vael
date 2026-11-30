use std::cell::Cell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

#[cfg(test)]
mod bench;

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

pub(crate) const BLOCK: u64 = 64 << 20;

pub(crate) const PROMOTE_MB_A_PASS: u64 = 64;

pub(crate) const PROMOTE_A_PASS: usize = 128;

pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VAEL_TEXTURE_RAM").is_none_or(|v| v != "0");
        tracing::info!(
            on,
            "textures picked by index go to system memory the card reads over PCIe when the card has no room, and back to the card when it has (VAEL_TEXTURE_RAM=0: they wait for room, as before)"
        );
        on
    })
}

thread_local! {
    static PLACING: Cell<bool> = const { Cell::new(false) };
}

pub(crate) struct Placing(bool);

impl Drop for Placing {
    fn drop(&mut self) {
        PLACING.set(self.0);
    }
}

pub(crate) fn place_in_ram() -> Placing {
    Placing(PLACING.replace(true))
}

pub(crate) fn placing() -> bool {
    PLACING.get()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Place {
    Card,
    Ram,
    Wait,
}

pub(crate) fn place(card_room: bool, on: bool, ram_room: bool, has_copy: bool, needed_back: bool) -> Place {
    if card_room {
        Place::Card
    } else if on && ram_room {
        Place::Ram
    } else if has_copy || needed_back {
        Place::Card
    } else {
        Place::Wait
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Terms {
    pub(crate) physical: u64,
    pub(crate) commit: u64,
    pub(crate) shared_free: u64,
    pub(crate) charged: u64,
    pub(crate) margin: u64,
    pub(crate) commit_margin: u64,
    pub(crate) fixed: Option<u64>,
}

pub(crate) fn budget_from(t: &Terms) -> u64 {
    if let Some(fixed) = t.fixed {
        return fixed;
    }
    let free = t
        .physical
        .saturating_sub(t.margin)
        .min(t.commit.saturating_sub(t.commit_margin))
        .min(t.shared_free);
    t.charged.saturating_add(free)
}

pub(crate) fn fits(charged: u64, budget: u64, free_in_blocks: u64, bytes: u64) -> bool {
    if bytes <= BLOCK && free_in_blocks >= bytes.max(1) {
        return true;
    }
    let need = if bytes <= BLOCK { BLOCK } else { bytes };
    charged.saturating_add(need) <= budget
}

pub(crate) fn promote_space(on: bool, card_room: bool, loading: bool, in_ram: u64, aim: u64, used: u64, holes: u64) -> u64 {
    if !on || loading || in_ram == 0 {
        return 0;
    }
    let room = if card_room { aim.saturating_sub(used) } else { 0 };
    room.max(holes / 2).min(PROMOTE_MB_A_PASS * MIB)
}

pub(crate) fn promotion_order(found: &[(u64, u64, usize)], most_bytes: u64, most_count: usize) -> Vec<usize> {
    let mut by_use: Vec<(u64, u64, usize)> = found.iter().copied().filter(|&(used, bytes, _)| used != 0 && bytes > 0).collect();
    by_use.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let mut sum = 0u64;
    let mut order = Vec::new();
    for (_, bytes, at) in by_use {
        if order.len() >= most_count {
            break;
        }
        if sum.saturating_add(bytes) > most_bytes {
            continue;
        }
        sum += bytes;
        order.push(at);
    }
    order
}

fn margin() -> u64 {
    static MB: OnceLock<u64> = OnceLock::new();
    *MB.get_or_init(|| {
        std::env::var("VAEL_TEXTURE_RAM_MARGIN_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).map_or(1536 * MIB, |mb| mb * MIB)
    })
}

fn fixed() -> Option<u64> {
    static MB: OnceLock<Option<u64>> = OnceLock::new();
    *MB.get_or_init(|| std::env::var("VAEL_TEXTURE_RAM_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).map(|mb| mb * MIB))
}

pub(crate) static ALIVE: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

pub(crate) static STATS: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];

pub(crate) const PLACED: usize = 0;
pub(crate) const PLACED_BYTES: usize = 1;
pub(crate) const PROMOTED: usize = 2;
pub(crate) const PROMOTED_BYTES: usize = 3;
pub(crate) const DEMOTED: usize = 4;
pub(crate) const NO_RAM: usize = 5;
pub(crate) const LET_GO: usize = 6;
pub(crate) const LET_GO_BYTES: usize = 7;
pub(crate) const FELL_BACK: usize = 8;
pub(crate) const BLOCKS_REFUSED: usize = 9;
pub(crate) const HOLED: usize = 10;
pub(crate) const HOLED_BYTES: usize = 11;

pub(crate) fn count(i: usize, n: u64) {
    STATS[i].fetch_add(n, Relaxed);
}

pub(crate) fn charged() -> u64 {
    let pooled = crate::pool::ram_held();
    crate::pool::ram_blocks_bytes() + ALIVE[1].load(Relaxed).saturating_sub(pooled)
}

static BUDGET: AtomicU64 = AtomicU64::new(0);
static ASKED: AtomicU64 = AtomicU64::new(0);
static LAST: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

fn terms() -> Terms {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    let ok = unsafe { GlobalMemoryStatusEx(&mut status) } != 0;
    let shared_free = crate::host::host()
        .and_then(|h| h.video_memory())
        .map_or(u64::MAX, |[_, _, shared, shared_used]| shared.saturating_sub(shared_used));
    Terms {
        physical: if ok { status.ullAvailPhys } else { 0 },
        commit: if ok { status.ullAvailPageFile } else { 0 },
        shared_free,
        charged: charged(),
        margin: margin(),
        commit_margin: margin() + GIB,
        fixed: fixed(),
    }
}

pub(crate) fn budget() -> u64 {
    let now = crate::host::coarse_ms() / 500 + 1;
    let asked = ASKED.load(Relaxed);
    if asked != now && ASKED.compare_exchange(asked, now, Relaxed, Relaxed).is_ok() {
        let t = terms();
        LAST[0].store(t.physical, Relaxed);
        LAST[1].store(t.commit, Relaxed);
        LAST[2].store(t.shared_free, Relaxed);
        BUDGET.store(budget_from(&t), Relaxed);
    }
    BUDGET.load(Relaxed)
}

pub(crate) fn room_for(bytes: u64) -> bool {
    fits(charged(), budget(), crate::pool::ram_free(), bytes)
}

pub(crate) fn excess() -> u64 {
    charged().saturating_sub(budget())
}

pub(crate) fn heap_properties() -> windows::Win32::Graphics::Direct3D12::D3D12_HEAP_PROPERTIES {
    use windows::Win32::Graphics::Direct3D12::*;
    D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_CUSTOM,
        CPUPageProperty: if COMBINED.load(Relaxed) { D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE } else { D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE },
        MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
        ..Default::default()
    }
}

static COMBINED: AtomicBool = AtomicBool::new(false);

pub(crate) fn refused_not_available(error: &windows::core::Error) -> bool {
    if COMBINED.swap(true, Relaxed) {
        return false;
    }
    tracing::warn!(
        error = %error,
        "the card refused system memory it reads alone (L0, no CPU access) for textures: write-combined system memory (L0) from here on"
    );
    true
}

pub(crate) fn in_system_memory(texture: &windows::Win32::Graphics::Direct3D12::ID3D12Resource) -> bool {
    use windows::Win32::Graphics::Direct3D12::*;
    if !on() {
        return false;
    }
    let mut properties = D3D12_HEAP_PROPERTIES::default();
    let asked = unsafe { texture.GetHeapProperties(Some(&mut properties), None) };
    asked.is_ok() && properties.Type == D3D12_HEAP_TYPE_CUSTOM && properties.MemoryPoolPreference == D3D12_MEMORY_POOL_L0
}

pub(crate) fn readers_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VAEL_RAM_READERS").is_none_or(|v| v != "0"))
}

thread_local! {
    static SEEN: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn seen_in_ram() {
    SEEN.set(true);
}

pub(crate) fn bind_begins() {
    SEEN.set(false);
}

pub(crate) static READERS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

static BY_PIPELINE: std::sync::Mutex<Option<std::collections::HashMap<usize, (String, u64)>>> = std::sync::Mutex::new(None);

pub(crate) fn bind_ends(compute: bool, key: usize, name: impl FnOnce() -> String) {
    READERS[2].fetch_add(1, Relaxed);
    if !SEEN.replace(false) {
        return;
    }
    READERS[usize::from(compute)].fetch_add(1, Relaxed);
    let mut map = BY_PIPELINE.lock().unwrap_or_else(|e| e.into_inner());
    let e = map.get_or_insert_with(Default::default).entry(key).or_insert_with(|| (name(), 0));
    e.1 += 1;
}

pub(crate) fn readers_text(counts: [u64; 3], top: &[(String, u64)]) -> String {
    let named: Vec<String> = top.iter().map(|(n, c)| format!("{n} {c}")).collect();
    format!(
        "draws and dispatches that read a texture living in system memory through their tables (VAEL_RAM_READERS): {} draws and {} dispatches of {} bound since the line before; most: {}",
        counts[0],
        counts[1],
        counts[2],
        if named.is_empty() { "none".to_string() } else { named.join(", ") }
    )
}

pub(crate) fn readers_line() -> String {
    let counts = READERS.each_ref().map(|a| a.swap(0, Relaxed));
    let mut top: Vec<(String, u64)> = BY_PIPELINE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .map(|m| m.into_values().collect())
        .unwrap_or_default();
    top.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    top.truncate(5);
    readers_text(counts, &top)
}

pub(crate) fn log_line() {
    if !on() {
        return;
    }
    let s: Vec<u64> = STATS.iter().map(|c| c.swap(0, Relaxed)).collect();
    let budget = budget();
    let [physical, commit, shared_free] = LAST.each_ref().map(|a| a.load(Relaxed) >> 20);
    let [ram_n, ram_bytes] = ALIVE.each_ref().map(|a| a.load(Relaxed));
    let card_n = crate::resource::KINDS[0].load(Relaxed);
    let card_mb = crate::resource::KINDS[1].load(Relaxed) >> 20;
    let blocks_mb = crate::pool::ram_blocks_bytes() >> 20;
    let charged_mb = charged() >> 20;
    let shared = if shared_free >= u64::MAX >> 20 { "not known".to_string() } else { format!("{shared_free} MB") };
    tracing::info!(
        "textures in system memory (VAEL_TEXTURE_RAM): {ram_n} textures {} MB in RAM ({blocks_mb} MB of RAM blocks, {charged_mb} MB charged), \
         {card_n} textures {card_mb} MB on the card; since the line before: {} placed in RAM ({} MB) for want of room on the card, {} of them \
         had been on the card before (demoted), {} put in free room of the card's texture blocks instead ({} MB; VAEL_CARD_HOLES=0: not), {} promoted to the card ({} MB), {} idle ones let go from RAM ({} MB) for want of RAM, \
         {} waited for want of RAM too, {} made on the card as RAM could not be had, {} RAM blocks refused by the budget; RAM budget {} MB \
         (available physical {physical} MB less a margin of {} MB, available commit {commit} MB less {} MB, the card's share of system \
         memory free {shared}{})",
        ram_bytes >> 20,
        s[PLACED],
        s[PLACED_BYTES] >> 20,
        s[DEMOTED],
        s[HOLED],
        s[HOLED_BYTES] >> 20,
        s[PROMOTED],
        s[PROMOTED_BYTES] >> 20,
        s[LET_GO],
        s[LET_GO_BYTES] >> 20,
        s[NO_RAM],
        s[FELL_BACK],
        s[BLOCKS_REFUSED],
        budget >> 20,
        margin() >> 20,
        (margin() + GIB) >> 20,
        if fixed().is_some() { "; fixed by VAEL_TEXTURE_RAM_MB" } else { "" }
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_readers_line_names_the_counts_and_the_most() {
        let line = readers_text([3, 1, 10], &[("foliage".to_string(), 2), ("terrain".to_string(), 1)]);
        assert!(line.contains("3 draws and 1 dispatches of 10 bound"), "{line}");
        assert!(line.ends_with("most: foliage 2, terrain 1"), "{line}");
        assert!(readers_text([0, 0, 0], &[]).ends_with("most: none"));
    }

    #[test]
    fn a_bind_counts_as_a_reader_only_once_it_saw_a_texture_in_ram() {
        let before = READERS[0].load(Relaxed);
        bind_begins();
        bind_ends(false, 0x5eed_0001, || "a".to_string());
        bind_begins();
        seen_in_ram();
        bind_ends(false, 0x5eed_0001, || "a".to_string());
        assert!(READERS[0].load(Relaxed) > before);
        assert!(!SEEN.get());
    }

    fn t(physical: u64, commit: u64, charged: u64) -> Terms {
        Terms { physical, commit, shared_free: 15 * GIB, charged, margin: 3 * GIB + 256 * MIB, commit_margin: 4 * GIB + 256 * MIB, fixed: None }
    }

    #[test]
    fn overflow_goes_to_ram_instead_of_waiting() {
        assert_eq!(place(false, true, true, false, false), Place::Ram);
        assert_eq!(place(false, false, true, false, false), Place::Wait);
        assert_eq!(place(false, true, false, false, false), Place::Wait);
        assert_eq!(place(false, true, false, true, false), Place::Card);
        assert_eq!(place(false, true, false, false, true), Place::Card);
        assert_eq!(place(true, true, true, false, false), Place::Card);
        assert_eq!(place(false, true, true, true, true), Place::Ram);
    }

    #[test]
    fn the_placing_switch_is_per_thread_and_undone() {
        assert!(!placing());
        {
            let _outer = place_in_ram();
            assert!(placing());
            {
                let _inner = place_in_ram();
                assert!(placing());
            }
            assert!(placing());
            assert!(!std::thread::spawn(placing).join().unwrap());
        }
        assert!(!placing());
    }

    #[test]
    fn the_ram_budget_leaves_its_margins_free() {
        assert_eq!(budget_from(&t(12 * GIB, 20 * GIB, 0)), 12 * GIB - (3 * GIB + 256 * MIB));
        assert_eq!(budget_from(&t(12 * GIB, 6 * GIB, 0)), 6 * GIB - (4 * GIB + 256 * MIB));
        assert_eq!(budget_from(&t(3 * GIB, 20 * GIB, 0)), 0);
        assert_eq!(budget_from(&t(3 * GIB + 768 * MIB, 20 * GIB, 512 * MIB)), 1024 * MIB);
        let mut shared = t(20 * GIB, 30 * GIB, 0);
        shared.shared_free = 2 * GIB;
        assert_eq!(budget_from(&shared), 2 * GIB);
        let mut set = t(0, 0, 9 * GIB);
        set.fixed = Some(GIB);
        assert_eq!(budget_from(&set), GIB);
    }

    #[test]
    fn the_ram_budget_is_respected() {
        let budget = budget_from(&t(3 * GIB + 256 * MIB + 50 * MIB, 20 * GIB, 0));
        assert_eq!(budget, 50 * MIB);
        assert!(!fits(0, budget, 0, MIB));
        let budget = budget_from(&t(3 * GIB + 256 * MIB + 100 * MIB, 20 * GIB, 0));
        assert_eq!(budget, 100 * MIB);
        assert!(fits(0, budget, 0, MIB));
        assert!(!fits(BLOCK, budget, 0, MIB));
        assert!(fits(BLOCK, budget, 4 * MIB, MIB));
        assert!(!fits(BLOCK, budget, 4 * MIB, 8 * MIB));
        assert!(!fits(0, budget, 0, 200 * MIB));
        assert!(fits(0, 300 * MIB, 0, 200 * MIB));
        assert!(fits(10 * GIB, 10 * GIB + BLOCK, 0, BLOCK));
        assert!(!fits(10 * GIB, 10 * GIB + BLOCK - 1, 0, BLOCK));
    }

    #[test]
    fn promotion_when_room_appears() {
        let aim = 5000 * MIB;
        assert_eq!(promote_space(true, false, false, 300, aim, 4000 * MIB, 0), 0);
        assert_eq!(promote_space(true, true, false, 300, aim, 4000 * MIB, 0), PROMOTE_MB_A_PASS * MIB);
        assert_eq!(promote_space(true, true, false, 300, aim, aim - 10 * MIB, 0), 10 * MIB);
        assert_eq!(promote_space(true, true, false, 300, aim, aim + MIB, 0), 0);
        assert_eq!(promote_space(true, true, true, 300, aim, 4000 * MIB, 0), 0);
        assert_eq!(promote_space(true, true, false, 0, aim, 4000 * MIB, 0), 0);
        assert_eq!(promote_space(false, true, false, 300, aim, 4000 * MIB, 0), 0);
        let found = [((7u64 << 32) | 3, 8 * MIB, 11usize), ((9 << 32) | 1, 4 * MIB, 12)];
        let space = promote_space(true, true, false, 2, aim, aim - 10 * MIB, 0);
        assert_eq!(promotion_order(&found, space, PROMOTE_A_PASS), vec![12]);
        let space = promote_space(true, true, false, 2, aim, 4000 * MIB, 0);
        assert_eq!(promotion_order(&found, space, PROMOTE_A_PASS), vec![12, 11]);
    }

    #[test]
    fn promotion_fills_free_room_in_card_blocks_while_the_card_has_none() {
        let aim = 5000 * MIB;
        assert_eq!(promote_space(true, false, false, 300, aim, 9000 * MIB, 1489 * MIB), PROMOTE_MB_A_PASS * MIB);
        assert_eq!(promote_space(true, false, false, 300, aim, 9000 * MIB, 40 * MIB), 20 * MIB);
        assert_eq!(promote_space(true, false, false, 300, aim, 9000 * MIB, 0), 0);
        assert_eq!(promote_space(true, false, true, 300, aim, 9000 * MIB, 1489 * MIB), 0);
        assert_eq!(promote_space(true, false, false, 0, aim, 9000 * MIB, 1489 * MIB), 0);
        assert_eq!(promote_space(false, false, false, 300, aim, 9000 * MIB, 1489 * MIB), 0);
        assert_eq!(promote_space(true, true, false, 300, aim, aim - 10 * MIB, 40 * MIB), 20 * MIB);
    }

    #[test]
    fn promotion_takes_the_latest_used_first_within_its_caps() {
        let frame = |f: u64, tenth: u64| (f << 32) | tenth;
        let found = [
            (frame(10, 5), 8 * MIB, 1),
            (frame(30, 9), 16 * MIB, 2),
            (frame(20, 7), 48 * MIB, 3),
            (0, MIB, 4),
            (frame(31, 9), 0, 5),
            (frame(29, 1), 40 * MIB, 6),
        ];
        assert_eq!(promotion_order(&found, 64 * MIB, 16), vec![2, 6, 1]);
        assert_eq!(promotion_order(&found, 128 * MIB, 2), vec![2, 6]);
        assert_eq!(promotion_order(&found, 0, 16), Vec::<usize>::new());
        assert_eq!(promotion_order(&found, 48 * MIB, 16), vec![2, 1]);
    }
}
