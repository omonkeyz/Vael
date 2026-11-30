use std::ffi::c_void;
use std::sync::Mutex;

use windows_sys::Win32::System::Memory::{
    MEM_ADDRESS_REQUIREMENTS, MEM_EXTENDED_PARAMETER, MEM_PRESERVE_PLACEHOLDER, MEM_RELEASE,
    MEM_REPLACE_PLACEHOLDER, MEM_RESERVE, MEM_RESERVE_PLACEHOLDER, MemExtendedParameterAddressRequirements,
    PAGE_NOACCESS, VirtualAlloc2, VirtualFree,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

const GRANULE: usize = 64 << 10;
const MEM_COALESCE_PLACEHOLDERS: u32 = 1;
const DEFAULT_MB: usize = 256;
const HIGHEST: usize = 0x7ffe_ffff;

#[derive(Default)]
pub(super) struct Pool {
    start: usize,
    end: usize,
    free: Vec<(usize, usize)>,
}

pub(super) static POOL: Mutex<Pool> = Mutex::new(Pool { start: 0, end: 0, free: Vec::new() });

fn asked_bytes() -> usize {
    std::env::var("VAEL_LOW_POOL_MB")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_MB)
        .saturating_mul(1 << 20)
        .next_multiple_of(GRANULE)
}

fn placeholder_below(bytes: usize, highest: usize) -> usize {
    let mut requirements = MEM_ADDRESS_REQUIREMENTS {
        LowestStartingAddress: std::ptr::null_mut(),
        HighestEndingAddress: highest as *mut c_void,
        Alignment: 0,
    };
    let mut parameter = MEM_EXTENDED_PARAMETER::default();
    parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
    parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
    unsafe {
        VirtualAlloc2(
            GetCurrentProcess(),
            std::ptr::null_mut(),
            bytes,
            MEM_RESERVE | MEM_RESERVE_PLACEHOLDER,
            PAGE_NOACCESS,
            &mut parameter,
            1,
        ) as usize
    }
}

pub fn reserve() -> Option<(usize, usize)> {
    reserve_bytes(asked_bytes())
}

pub(super) fn reserve_bytes(bytes: usize) -> Option<(usize, usize)> {
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    if pool.end != 0 {
        return Some((pool.start, pool.end - pool.start));
    }
    if bytes == 0 {
        return None;
    }
    let at = placeholder_below(bytes, HIGHEST);
    if at == 0 {
        return None;
    }
    *pool = Pool { start: at, end: at + bytes, free: vec![(at, at + bytes)] };
    Some((at, bytes))
}

pub(super) fn held() -> Option<(usize, usize)> {
    let pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    (pool.end != 0).then(|| (pool.start, pool.end - pool.start))
}

fn split(at: usize, len: usize) -> bool {
    unsafe { VirtualFree(at as *mut c_void, len, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER) != 0 }
}

impl Pool {
    fn take(&mut self, size: usize, alignment: usize) -> Option<usize> {
        let size = size.next_multiple_of(GRANULE);
        let alignment = alignment.max(GRANULE);
        let (index, at) = self.free.iter().enumerate().find_map(|(i, &(s, e))| {
            let at = s.next_multiple_of(alignment);
            (at + size <= e).then_some((i, at))
        })?;
        let (s, e) = self.free[index];
        if at > s && !split(s, at - s) {
            return None;
        }
        if at + size < e && !split(at, size) {
            return None;
        }
        self.free.remove(index);
        if at + size < e {
            self.free.insert(index, (at + size, e));
        }
        if at > s {
            self.free.insert(index, (s, at));
        }
        Some(at)
    }

    fn put(&mut self, at: usize, len: usize) {
        let mut s = at;
        let mut e = at + len;
        let mut joined = false;
        self.free.retain(|&(fs, fe)| {
            if fe == s {
                s = fs;
                joined = true;
                false
            } else if fs == e {
                e = fe;
                joined = true;
                false
            } else {
                true
            }
        });
        if joined {
            unsafe { VirtualFree(s as *mut c_void, e - s, MEM_RELEASE | MEM_COALESCE_PLACEHOLDERS) };
        }
        let index = self.free.partition_point(|&(fs, _)| fs < s);
        self.free.insert(index, (s, e));
    }
}

pub(super) fn take(size: usize, alignment: usize) -> Option<usize> {
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    if pool.end == 0 || size == 0 {
        return None;
    }
    pool.take(size, alignment)
}

pub(super) fn put_placeholder(at: usize, size: usize) {
    POOL.lock().unwrap_or_else(|e| e.into_inner()).put(at, size.next_multiple_of(GRANULE));
}

pub(super) fn replace(at: usize, size: usize, kind: u32, protect: u32) -> usize {
    let kind = (kind & !MEM_RESERVE_PLACEHOLDER) | MEM_RESERVE | MEM_REPLACE_PLACEHOLDER;
    let got = unsafe {
        VirtualAlloc2(
            GetCurrentProcess(),
            at as *mut c_void,
            size.next_multiple_of(GRANULE),
            kind,
            protect,
            std::ptr::null_mut(),
            0,
        )
    } as usize;
    if got == 0 {
        put_placeholder(at, size);
    }
    got
}

pub(super) fn contains(at: usize) -> bool {
    let pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    pool.end != 0 && (pool.start..pool.end).contains(&at)
}

pub(super) fn give_back(at: usize) -> bool {
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
    if !contains(at) {
        return false;
    }
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { VirtualQuery(at as *const c_void, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) } == 0
        || info.AllocationBase as usize != at
    {
        return false;
    }
    let mut len = 0usize;
    let mut probe = at;
    loop {
        let mut part: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { VirtualQuery(probe as *const c_void, &mut part, size_of::<MEMORY_BASIC_INFORMATION>()) } == 0
            || part.AllocationBase as usize != at
        {
            break;
        }
        len += part.RegionSize;
        probe += part.RegionSize;
    }
    if unsafe { VirtualFree(at as *mut c_void, 0, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER) } == 0 {
        return false;
    }
    put_placeholder(at, len);
    true
}

pub(super) fn free_bytes() -> usize {
    POOL.lock().unwrap_or_else(|e| e.into_inner()).free.iter().map(|&(s, e)| e - s).sum()
}
