use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

pub(crate) const INDIRECT: usize = 0;
pub(crate) const ALIAS: usize = 1;
pub(crate) const STEPS: usize = 2;
pub(crate) const AMBIENT: usize = 3;
pub(crate) const UPSCALE: usize = 4;
pub(crate) const DESCRIPTORS: usize = 5;
pub(crate) const QUERIES: usize = 6;
pub(crate) const OVERLAYS: usize = 7;
pub(crate) const TWINS: usize = 8;
pub(crate) const OTHER: usize = 9;
pub(crate) const BY_ADDRESS: usize = 10;
pub(crate) const SWAP_CHAIN: usize = 11;
pub(crate) const TITLE_COPIES: usize = 12;
pub(crate) const OWNERS: usize = 13;

pub(crate) const NAMES: [&str; OWNERS] = [
    "indirect argument clamps and their scratch",
    "alias copy buffers",
    "the layer's steps on the card and sends",
    "ambient passes",
    "upscaling and frame generation",
    "shader-visible view heaps",
    "query heaps (card rank and timers)",
    "overlays",
    "depth twins' stencil buffers",
    "other buffers of the layer",
    "title memory by address",
    "the swap chain",
    "card copies of title buffers and windows",
];

static LIVE: [AtomicU64; OWNERS] = [const { AtomicU64::new(0) }; OWNERS];
static COUNT: [AtomicU64; OWNERS] = [const { AtomicU64::new(0) }; OWNERS];

const KEY: GUID = GUID::from_u128(0x3c8d_95a1_7e42_4d0b_b1f6_2a90_e4c7_5d18);

#[repr(C)]
struct Tag {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    owner: usize,
    bytes: u64,
}

struct Methods([*const (); 3]);
unsafe impl Sync for Methods {}

static TAG: Methods = Methods([query as *const (), add_ref as *const (), release as *const ()]);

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
    unsafe { (*this.cast::<Tag>()).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    unsafe {
        let left = (*this.cast::<Tag>()).references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            let gone = Box::from_raw(this.cast::<Tag>());
            LIVE[gone.owner].fetch_sub(gone.bytes, Ordering::Relaxed);
            COUNT[gone.owner].fetch_sub(1, Ordering::Relaxed);
        }
        left
    }
}

fn attach(object: &ID3D12Object, owner: usize, bytes: u64) {
    if owner >= OWNERS || bytes == 0 {
        return;
    }
    LIVE[owner].fetch_add(bytes, Ordering::Relaxed);
    COUNT[owner].fetch_add(1, Ordering::Relaxed);
    let made = Box::into_raw(Box::new(Tag { methods: &TAG.0, references: AtomicU32::new(1), owner, bytes }));
    unsafe {
        let tag = IUnknown::from_raw(made.cast());
        if object.SetPrivateDataInterface(&KEY, &tag).is_err() {
            drop(tag);
        }
    }
}

pub(crate) fn local(properties: &D3D12_HEAP_PROPERTIES) -> bool {
    match properties.Type {
        D3D12_HEAP_TYPE_UPLOAD | D3D12_HEAP_TYPE_READBACK => false,
        D3D12_HEAP_TYPE_CUSTOM => properties.MemoryPoolPreference != D3D12_MEMORY_POOL_L0,
        _ => true,
    }
}

pub(crate) fn resource(resource: &ID3D12Resource, owner: usize) {
    let Some(host) = crate::host::host() else { return };
    let mut properties = D3D12_HEAP_PROPERTIES::default();
    let mut flags = D3D12_HEAP_FLAGS::default();
    if unsafe { resource.GetHeapProperties(Some(&mut properties), Some(&mut flags)) }.is_err() || !local(&properties) {
        return;
    }
    let desc = unsafe { resource.GetDesc() };
    let bytes = unsafe { host.device.GetResourceAllocationInfo(0, &[desc]) }.SizeInBytes;
    if bytes == u64::MAX {
        return;
    }
    if let Ok(object) = resource.cast::<ID3D12Object>() {
        attach(&object, owner, bytes);
    }
}

pub(crate) fn resource_once(resource: &ID3D12Resource, owner: usize) {
    let mut size = 0u32;
    if unsafe { resource.GetPrivateData(&KEY, &mut size, None) }.is_ok() && size != 0 {
        return;
    }
    self::resource(resource, owner);
}

pub(crate) fn descriptors(heap: &ID3D12DescriptorHeap) {
    let Some(host) = crate::host::host() else { return };
    let desc = unsafe { heap.GetDesc() };
    if desc.Flags.0 & D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE.0 == 0 {
        return;
    }
    let size = unsafe { host.device.GetDescriptorHandleIncrementSize(desc.Type) };
    if let Ok(object) = heap.cast::<ID3D12Object>() {
        attach(&object, DESCRIPTORS, u64::from(desc.NumDescriptors) * u64::from(size));
    }
}

pub(crate) fn queries(heap: &ID3D12QueryHeap, desc: &D3D12_QUERY_HEAP_DESC) {
    let each: u64 = match desc.Type {
        D3D12_QUERY_HEAP_TYPE_PIPELINE_STATISTICS => size_of::<D3D12_QUERY_DATA_PIPELINE_STATISTICS>() as u64,
        D3D12_QUERY_HEAP_TYPE_PIPELINE_STATISTICS1 => size_of::<D3D12_QUERY_DATA_PIPELINE_STATISTICS1>() as u64,
        D3D12_QUERY_HEAP_TYPE_SO_STATISTICS => size_of::<D3D12_QUERY_DATA_SO_STATISTICS>() as u64,
        _ => 8,
    };
    if let Ok(object) = heap.cast::<ID3D12Object>() {
        attach(&object, QUERIES, each * u64::from(desc.Count));
    }
}

pub(crate) fn live() -> [(u64, u64); OWNERS] {
    std::array::from_fn(|i| (LIVE[i].load(Ordering::Relaxed), COUNT[i].load(Ordering::Relaxed)))
}

pub(crate) fn owners_text(live: &[(u64, u64); OWNERS]) -> (String, u64) {
    let mut order: Vec<usize> = (0..OWNERS).filter(|&i| i != TITLE_COPIES && live[i].0 > 0).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(live[i].0));
    let all = order.iter().map(|&i| live[i].0).sum();
    let text = order
        .iter()
        .map(|&i| format!("{} {} MB in {}", NAMES[i], live[i].0 >> 20, live[i].1))
        .collect::<Vec<_>>()
        .join(", ");
    (text, all)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owners_are_named_largest_first_and_summed() {
        let mut live = [(0u64, 0u64); OWNERS];
        live[INDIRECT] = (900 << 20, 300);
        live[QUERIES] = (100 << 20, 600);
        live[ALIAS] = (80 << 20, 59);
        live[TITLE_COPIES] = (992 << 20, 3417);
        let (text, all) = owners_text(&live);
        assert_eq!(all, 1080 << 20);
        assert_eq!(
            text,
            "indirect argument clamps and their scratch 900 MB in 300, query heaps (card rank and timers) 100 MB in 600, alias copy buffers 80 MB in 59"
        );
    }

    #[test]
    fn only_the_cards_own_heaps_count() {
        let props = |t, pool| D3D12_HEAP_PROPERTIES { Type: t, MemoryPoolPreference: pool, ..Default::default() };
        assert!(local(&props(D3D12_HEAP_TYPE_DEFAULT, D3D12_MEMORY_POOL_UNKNOWN)));
        assert!(!local(&props(D3D12_HEAP_TYPE_UPLOAD, D3D12_MEMORY_POOL_UNKNOWN)));
        assert!(!local(&props(D3D12_HEAP_TYPE_READBACK, D3D12_MEMORY_POOL_UNKNOWN)));
        assert!(local(&props(D3D12_HEAP_TYPE_CUSTOM, D3D12_MEMORY_POOL_L1)));
        assert!(!local(&props(D3D12_HEAP_TYPE_CUSTOM, D3D12_MEMORY_POOL_L0)));
    }
}
