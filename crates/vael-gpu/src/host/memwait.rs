use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub(crate) const UPLOAD: usize = 0;
pub(crate) const SHARED: usize = 1;
pub(crate) const CARD_MAPPED: usize = 2;
pub(crate) const CARD_BUFFER: usize = 3;
pub(crate) const CARD_BLOCK: usize = 4;
pub(crate) const RAM_BLOCK: usize = 5;
pub(crate) const TEXTURE: usize = 6;
pub(crate) const TWIN: usize = 7;
pub(crate) const BLOCK_LOCK: usize = 8;
pub(crate) const KINDS: usize = 9;

const NAMES: [&str; KINDS] = [
    "upload buffers",
    "buffers in the PC's memory shaders write",
    "card buffers the CPU maps",
    "card buffers",
    "texture blocks of 64 MiB on the card",
    "texture blocks of 64 MiB in the PC's memory",
    "textures of their own",
    "depth twins",
    "texture blocks another thread was making, waited for under their lock",
];

pub(crate) const LINE_THREAD: usize = 0;
pub(crate) const PASS_THREAD: usize = 1;
pub(crate) const OTHER_THREAD: usize = 2;
pub(crate) const LIST_THREAD: usize = 3;
const THREADS: usize = 4;

pub(crate) const SITE_OTHER: u8 = 0;
pub(crate) const SITE_SENDS: u8 = 1;
pub(crate) const SITE_LIST_UPLOAD: u8 = 2;
pub(crate) const SITE_SCRATCH: u8 = 3;
pub(crate) const SITE_FETCH: u8 = 4;
pub(crate) const SITE_STAGING: u8 = 5;
pub(crate) const SITE_TEXTURE_STAGING: u8 = 6;
pub(crate) const SITE_COPY_BLOCKS: u8 = 7;
const SITES: [&str; 8] = [
    "elsewhere",
    "a submission's own sends",
    "a list's upload",
    "a list's scratch",
    "fetches of what shaders wrote",
    "texture staging",
    "a texture's own staging",
    "blocks for card copies made ahead",
];

thread_local! {
    static SITE: std::cell::Cell<(u8, u64)> = const { std::cell::Cell::new((SITE_OTHER, 0)) };
    static OFF_FRAME: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static TRANSLATES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn translates_lists() {
    TRANSLATES.set(true);
}

pub(crate) fn translating(on: bool) -> bool {
    TRANSLATES.replace(on)
}

pub(crate) fn off_the_frame_path() {
    OFF_FRAME.set(true);
}

pub(crate) struct At {
    was: (u8, u64),
}

impl Drop for At {
    fn drop(&mut self) {
        SITE.with(|s| s.set(self.was));
    }
}

pub(crate) fn at(site: u8) -> At {
    At { was: SITE.with(|s| s.replace((site, 0))) }
}

pub(crate) fn sized(bytes: u64) {
    SITE.with(|s| s.set((s.get().0, bytes)));
}

fn size_text(bytes: u64) -> String {
    if bytes == 0 { "a size not known".to_owned() } else { format!("{:.1} MB", bytes as f64 / 1048576.0) }
}

pub(crate) fn done() {
    SITE.with(|s| s.set((s.get().0, 0)));
}

fn site_name(site: u64) -> &'static str {
    SITES.get(site as usize).copied().unwrap_or(SITES[0])
}

const LONG_US: u64 = 16_000;
const EVERY_MS: u64 = 5_000;

const COUNT: usize = 0;
const WAIT_US: usize = 1;
const LONGEST_US: usize = 2;
const LONG: usize = 3;
const MADE_US: usize = 4;
const MADE_LONGEST_US: usize = 5;
const LONGEST_BYTES: usize = 6 + THREADS;
const LONGEST_SITE: usize = 7 + THREADS;
const FIELDS: usize = 8 + THREADS;

static STATS: [[AtomicU64; FIELDS]; KINDS] = [const { [const { AtomicU64::new(0) }; FIELDS] }; KINDS];
static LAST: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Row {
    pub(crate) count: u64,
    pub(crate) wait_us: u64,
    pub(crate) longest_us: u64,
    pub(crate) long: u64,
    pub(crate) made_us: u64,
    pub(crate) made_longest_us: u64,
    pub(crate) by_thread_us: [u64; THREADS],
    pub(crate) longest_bytes: u64,
    pub(crate) longest_site: u64,
}

#[cfg(windows)]
pub(crate) fn thread() -> usize {
    if TRANSLATES.get() {
        LIST_THREAD
    } else if crate::descriptor::IN_TEXTURE_PASS.get() {
        PASS_THREAD
    } else if crate::queue::line_thread() {
        LINE_THREAD
    } else {
        OTHER_THREAD
    }
}

#[cfg(windows)]
pub(crate) fn waited(kind: usize, us: u64) {
    crate::list::slowest::add(crate::list::slowest::MEMORY, us);
    let (site, bytes) = SITE.with(|s| s.get());
    waited_at(kind, us, thread(), site, bytes);
}

#[cfg(test)]
pub(crate) fn waited_on(kind: usize, us: u64, thread: usize) {
    waited_at(kind, us, thread, SITE_OTHER, 0);
}

pub(crate) fn waited_at(kind: usize, us: u64, thread: usize, site: u8, bytes: u64) {
    let Some(s) = STATS.get(kind) else { return };
    s[COUNT].fetch_add(1, Relaxed);
    s[WAIT_US].fetch_add(us, Relaxed);
    if s[LONGEST_US].fetch_max(us, Relaxed) < us {
        s[LONGEST_BYTES].store(bytes, Relaxed);
        s[LONGEST_SITE].store(u64::from(site), Relaxed);
    }
    if us >= LONG_US {
        s[LONG].fetch_add(1, Relaxed);
    }
    s[6 + thread.min(THREADS - 1)].fetch_add(us, Relaxed);
    if OFF_FRAME.get() {
        return;
    }
    FRAME[0].fetch_add(us, Relaxed);
    if FRAME[1].fetch_max(us, Relaxed) < us {
        FRAME[2].store(((kind as u64) << 8) | thread.min(THREADS - 1) as u64, Relaxed);
    }
}

static FRAME: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct FrameWaits {
    pub(crate) wait_us: u64,
    pub(crate) longest_us: u64,
    pub(crate) kind: usize,
    pub(crate) thread: usize,
}

pub(crate) fn frame_take() -> FrameWaits {
    let longest_us = FRAME[1].swap(0, Relaxed);
    let at = FRAME[2].swap(0, Relaxed);
    FrameWaits { wait_us: FRAME[0].swap(0, Relaxed), longest_us, kind: (at >> 8) as usize, thread: (at & 0xff) as usize }
}

const THREAD_NAMES: [&str; THREADS] =
    ["the thread that prepares submissions", "the texture pass", "elsewhere", "the threads that translate lists"];

pub(crate) fn frame_text(w: &FrameWaits) -> String {
    if w.wait_us == 0 {
        return "no new memory waited for".to_owned();
    }
    format!(
        "{:.1} ms waiting for new memory, the longest {:.1} ms for {} ({})",
        w.wait_us as f64 / 1000.0,
        w.longest_us as f64 / 1000.0,
        NAMES.get(w.kind).copied().unwrap_or(NAMES[0]),
        THREAD_NAMES.get(w.thread).copied().unwrap_or(THREAD_NAMES[OTHER_THREAD])
    )
}

pub(crate) fn made(kind: usize, since: std::time::Instant) {
    let Some(s) = STATS.get(kind) else { return };
    let us = since.elapsed().as_micros() as u64;
    s[MADE_US].fetch_add(us, Relaxed);
    s[MADE_LONGEST_US].fetch_max(us, Relaxed);
}

fn take() -> [Row; KINDS] {
    std::array::from_fn(|k| {
        let s = &STATS[k];
        Row {
            count: s[COUNT].swap(0, Relaxed),
            wait_us: s[WAIT_US].swap(0, Relaxed),
            longest_us: s[LONGEST_US].swap(0, Relaxed),
            long: s[LONG].swap(0, Relaxed),
            made_us: s[MADE_US].swap(0, Relaxed),
            made_longest_us: s[MADE_LONGEST_US].swap(0, Relaxed),
            by_thread_us: std::array::from_fn(|t| s[6 + t].swap(0, Relaxed)),
            longest_bytes: s[LONGEST_BYTES].swap(0, Relaxed),
            longest_site: s[LONGEST_SITE].swap(0, Relaxed),
        }
    })
}

pub(crate) fn text(rows: &[Row; KINDS]) -> Option<String> {
    let ms = |us: u64| us as f64 / 1000.0;
    let parts: Vec<String> = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| r.count > 0 || r.made_us > 0)
        .map(|(k, r)| {
            format!(
                "{}: {} waited {:.1} ms (the longest {:.1}, for {}, by {}, {} of 16 ms or more; {:.1} on the thread that prepares submissions, {:.1} in the texture pass, {:.1} elsewhere, {:.1} on the threads that translate lists), made in {:.1} ms (the longest {:.1})",
                NAMES[k],
                r.count,
                ms(r.wait_us),
                ms(r.longest_us),
                size_text(r.longest_bytes),
                site_name(r.longest_site),
                r.long,
                ms(r.by_thread_us[LINE_THREAD]),
                ms(r.by_thread_us[PASS_THREAD]),
                ms(r.by_thread_us[OTHER_THREAD]),
                ms(r.by_thread_us[LIST_THREAD]),
                ms(r.made_us),
                ms(r.made_longest_us)
            )
        })
        .collect();
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("; "))
}

pub(crate) fn due(now_ms: u64) -> bool {
    let last = LAST.load(Relaxed);
    now_ms.saturating_sub(last) >= EVERY_MS && LAST.compare_exchange(last, now_ms, Relaxed, Relaxed).is_ok()
}

pub(crate) fn line(now_ms: u64) {
    if !due(now_ms) {
        return;
    }
    if let Some(text) = text(&take()) {
        tracing::info!("new memory made and waited for until resident and mapped, since the line before, by what it is for: {text}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_are_split_by_kind_and_thread_and_long_ones_are_counted() {
        let mut rows = [Row::default(); KINDS];
        rows[CARD_BLOCK] = Row { count: 2, wait_us: 420_000, longest_us: 416_000, long: 1, made_us: 3_000, made_longest_us: 2_000, by_thread_us: [416_000, 4_000, 0, 7_000], longest_bytes: 64 << 20, longest_site: u64::from(SITE_STAGING) };
        let text = text(&rows).unwrap();
        assert!(text.starts_with("texture blocks of 64 MiB on the card: 2 waited 420.0 ms (the longest 416.0, for 64.0 MB, by texture staging, 1 of 16 ms or more; 416.0 on the thread that prepares submissions, 4.0 in the texture pass, 0.0 elsewhere, 7.0 on the threads that translate lists)"));
        assert!(!text.contains("upload buffers"));
        assert!(super::text(&[Row::default(); KINDS]).is_none());
    }

    #[test]
    fn recorded_waits_land_in_their_row() {
        waited_on(TWIN, 20_000, OTHER_THREAD);
        waited_on(TWIN, 1_000, LINE_THREAD);
        made(TWIN, std::time::Instant::now());
        let rows = take();
        assert_eq!(rows[TWIN].count, 2);
        assert_eq!(rows[TWIN].wait_us, 21_000);
        assert_eq!(rows[TWIN].longest_us, 20_000);
        assert_eq!(rows[TWIN].long, 1);
        assert_eq!(rows[TWIN].by_thread_us, [1_000, 0, 20_000, 0]);
        assert_eq!(take()[TWIN].count, 0);
    }

    #[test]
    fn a_list_of_the_ring_is_sent_again_only_after_its_last_signal() {
        assert_eq!(crate::host::aside_list(0, 8), (0, 0));
        assert_eq!(crate::host::aside_list(7, 8), (7, 0));
        assert_eq!(crate::host::aside_list(8, 8), (0, 1));
        assert_eq!(crate::host::aside_list(15, 8), (7, 8));
        for v in 0..64u64 {
            let (at, before) = crate::host::aside_list(v, 8);
            let last = (0..v).rev().find(|u| crate::host::aside_list(*u, 8).0 == at);
            assert_eq!(before, last.map_or(0, |u| u + 1));
        }
    }

    #[test]
    fn the_longest_wait_keeps_its_size_and_site() {
        waited_at(CARD_MAPPED, 2_000, LINE_THREAD, SITE_LIST_UPLOAD, 1 << 20);
        waited_at(CARD_MAPPED, 325_000, LINE_THREAD, SITE_SENDS, 256 << 20);
        waited_at(CARD_MAPPED, 9_000, LINE_THREAD, SITE_FETCH, 16 << 20);
        let rows = take();
        assert_eq!(rows[CARD_MAPPED].longest_us, 325_000);
        assert_eq!(rows[CARD_MAPPED].longest_bytes, 256 << 20);
        assert_eq!(rows[CARD_MAPPED].longest_site, u64::from(SITE_SENDS));
        let text = text(&rows).unwrap();
        assert!(text.contains("the longest 325.0, for 256.0 MB, by a submission's own sends"));
        assert_eq!(take()[CARD_MAPPED].longest_bytes, 0);
        waited_at(TEXTURE, 30_000, LINE_THREAD, SITE_OTHER, 0);
        assert!(super::text(&take()).unwrap().contains("the longest 30.0, for a size not known, by elsewhere"));
    }

    #[test]
    fn a_site_holds_while_its_guard_lives() {
        {
            let _sends = at(SITE_SENDS);
            sized(8 << 20);
            assert_eq!(SITE.with(|s| s.get()), (SITE_SENDS, 8 << 20));
            {
                let _fetch = at(SITE_FETCH);
                assert_eq!(SITE.with(|s| s.get()), (SITE_FETCH, 0));
            }
            assert_eq!(SITE.with(|s| s.get()), (SITE_SENDS, 8 << 20));
        }
        assert_eq!(SITE.with(|s| s.get()), (SITE_OTHER, 0));
    }

    #[test]
    fn a_frame_keeps_its_longest_wait_and_its_kind() {
        frame_take();
        waited_at(UPLOAD, 3_000, LINE_THREAD, SITE_SENDS, 0);
        waited_at(CARD_BLOCK, 52_000, PASS_THREAD, SITE_OTHER, 0);
        waited_at(SHARED, 1_000, OTHER_THREAD, SITE_OTHER, 0);
        let w = frame_take();
        assert_eq!(w, FrameWaits { wait_us: 56_000, longest_us: 52_000, kind: CARD_BLOCK, thread: PASS_THREAD });
        assert_eq!(frame_text(&w), "56.0 ms waiting for new memory, the longest 52.0 ms for texture blocks of 64 MiB on the card (the texture pass)");
        assert_eq!(frame_take(), FrameWaits::default());
        assert_eq!(frame_text(&FrameWaits::default()), "no new memory waited for");
        take();
        std::thread::spawn(|| {
            off_the_frame_path();
            waited_at(CARD_BLOCK, 50_000, OTHER_THREAD, SITE_OTHER, 0);
        })
        .join()
        .unwrap();
        assert_eq!(frame_take(), FrameWaits::default());
        assert_eq!(take()[CARD_BLOCK].count, 1);
    }

    #[test]
    fn the_line_is_due_once_per_five_seconds() {
        LAST.store(0, Relaxed);
        assert!(due(10_000));
        assert!(!due(12_000));
        assert!(due(15_000));
    }
}
