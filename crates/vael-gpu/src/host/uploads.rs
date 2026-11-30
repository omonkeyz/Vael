use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

const FEWEST: u64 = 64 << 10;
const LARGEST: u64 = 32 << 20;
const KEPT: u64 = 128 << 20;
const KEPT_LIMITED: u64 = 64 << 20;
const KEPT_PRESSURED: u64 = 32 << 20;

pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VAEL_UPLOAD_POOL").is_none_or(|v| v != "0"))
}

pub(crate) fn class_of(size: u64) -> Option<u64> {
    let class = size.max(1).next_power_of_two().max(FEWEST);
    (class <= LARGEST).then_some(class)
}

fn most() -> u64 {
    most_for(crate::residency::limited_host_ram(), crate::residency::pressured())
}

fn most_for(limited: bool, pressured: bool) -> u64 {
    match (limited, pressured) {
        (_, true) => KEPT_PRESSURED,
        (true, false) => KEPT_LIMITED,
        (false, false) => KEPT,
    }
}

pub(crate) struct Pooled {
    pub(crate) buffer: ID3D12Resource,
    pub(crate) data: usize,
    pub(crate) shared: bool,
    pub(crate) class: u64,
    pub(crate) used: u64,
}

unsafe impl Send for Pooled {}

pub(crate) struct Kept<T> {
    kept: Vec<(T, bool, u64)>,
    bytes: u64,
}

impl<T> Kept<T> {
    pub(crate) const fn new() -> Self {
        Kept { kept: Vec::new(), bytes: 0 }
    }

    pub(crate) fn take(&mut self, shared: bool, class: u64) -> Option<T> {
        let at = self.kept.iter().rposition(|(_, s, c)| *s == shared && *c == class)?;
        self.bytes -= class;
        Some(self.kept.swap_remove(at).0)
    }

    pub(crate) fn give(&mut self, thing: T, shared: bool, class: u64, most: u64) -> Option<T> {
        if self.bytes + class > most {
            return Some(thing);
        }
        self.bytes += class;
        self.kept.push((thing, shared, class));
        None
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.bytes
    }
}

static SPARE: Mutex<Kept<Pooled>> = Mutex::new(Kept::new());

pub(crate) static STATS: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

pub(crate) fn take(shared: bool, class: u64) -> Option<Pooled> {
    let found = SPARE.lock().unwrap_or_else(|e| e.into_inner()).take(shared, class);
    let i = if found.is_some() { 0 } else { 1 };
    STATS[i].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    found
}

fn keep(pooled: Vec<Pooled>) {
    let most = most();
    let mut freed = Vec::new();
    {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        for p in pooled {
            let (shared, class) = (p.shared, p.class);
            if let Some(back) = spare.give(p, shared, class, most) {
                freed.push(back);
            }
        }
        STATS[2].store(spare.bytes(), std::sync::atomic::Ordering::Relaxed);
    }
    drop(freed);
}

fn clear(p: &Pooled) {
    clear_bytes(p.data, p.used, p.class);
}

fn clear_bytes(data: usize, used: u64, class: u64) {
    unsafe { std::ptr::write_bytes(data as *mut u8, 0, used.min(class) as usize) };
}

fn cleaner() -> Option<&'static Mutex<std::sync::mpsc::Sender<Vec<Pooled>>>> {
    static TO: OnceLock<Option<Mutex<std::sync::mpsc::Sender<Vec<Pooled>>>>> = OnceLock::new();
    TO.get_or_init(|| {
        let (to, from) = std::sync::mpsc::channel::<Vec<Pooled>>();
        std::thread::Builder::new()
            .name("vael-upload-pool".into())
            .spawn(move || {
                for pooled in from {
                    for p in &pooled {
                        clear(p);
                    }
                    keep(pooled);
                }
            })
            .ok()?;
        Some(Mutex::new(to))
    })
    .as_ref()
}

pub(crate) fn give(pooled: Vec<Pooled>) {
    if pooled.is_empty() {
        return;
    }
    let Some(to) = cleaner() else {
        drop(pooled);
        return;
    };
    if let Err(back) = to.lock().unwrap_or_else(|e| e.into_inner()).send(pooled) {
        drop(back.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_go_to_powers_of_two_and_large_ones_are_not_pooled() {
        assert_eq!(class_of(0), Some(FEWEST));
        assert_eq!(class_of(1), Some(FEWEST));
        assert_eq!(class_of(FEWEST + 1), Some(2 * FEWEST));
        assert_eq!(class_of(3 << 20), Some(4 << 20));
        assert_eq!(class_of(LARGEST), Some(LARGEST));
        assert_eq!(class_of(LARGEST + 1), None);
    }

    #[test]
    fn a_kept_buffer_goes_only_to_its_own_kind_and_size() {
        let mut k: Kept<u32> = Kept::new();
        assert_eq!(k.give(1, true, 1 << 20, 4 << 20), None);
        assert_eq!(k.give(2, false, 1 << 20, 4 << 20), None);
        assert_eq!(k.take(true, 2 << 20), None);
        assert_eq!(k.take(false, 1 << 20), Some(2));
        assert_eq!(k.take(false, 1 << 20), None);
        assert_eq!(k.take(true, 1 << 20), Some(1));
        assert_eq!(k.bytes(), 0);
    }

    #[test]
    fn a_buffer_given_back_is_zero_where_it_was_used() {
        let mut bytes = vec![7u8; 256];
        clear_bytes(bytes.as_mut_ptr() as usize, 100, 128);
        assert!(bytes[..100].iter().all(|b| *b == 0));
        assert!(bytes[100..].iter().all(|b| *b == 7));
        clear_bytes(bytes.as_mut_ptr() as usize, 1000, 128);
        assert!(bytes[..128].iter().all(|b| *b == 0));
        assert!(bytes[128..].iter().all(|b| *b == 7));
    }

    #[test]
    fn no_more_is_kept_than_the_most() {
        let mut k: Kept<u32> = Kept::new();
        assert_eq!(k.give(1, true, 2 << 20, 3 << 20), None);
        assert_eq!(k.give(2, true, 2 << 20, 3 << 20), Some(2));
        assert_eq!(k.give(3, true, 1 << 20, 3 << 20), None);
        assert_eq!(k.bytes(), 3 << 20);
        assert_eq!(k.give(4, true, 1 << 20, 0), Some(4));
        assert_eq!(most_for(false, false), KEPT);
        assert_eq!(most_for(true, false), KEPT_LIMITED);
        assert_eq!(most_for(false, true), KEPT_PRESSURED);
        assert_eq!(most_for(true, true), KEPT_PRESSURED);
    }
}
