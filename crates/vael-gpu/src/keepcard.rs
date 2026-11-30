use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_RESIDENCY_PRIORITY, D3D12_RESIDENCY_PRIORITY_HIGH, ID3D12Device, ID3D12Device1, ID3D12Pageable,
    ID3D12Resource,
};
use windows::core::Interface;

static KEPT: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

static OVER: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

pub(crate) fn parse_on(value: Option<&str>) -> bool {
    value.map(str::trim) != Some("0")
}

pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = parse_on(std::env::var("VAEL_RESIDENCY_PRIORITY").ok().as_deref());
        tracing::info!(
            on,
            "title buffers' card copies kept on the card before other memory when the system's budget is short (VAEL_RESIDENCY_PRIORITY=0: not)"
        );
        on
    })
}

pub(crate) fn priority() -> D3D12_RESIDENCY_PRIORITY {
    D3D12_RESIDENCY_PRIORITY_HIGH
}

pub(crate) fn keep(device: &ID3D12Device, buffer: &ID3D12Resource, size: u64) -> bool {
    if !on() {
        return false;
    }
    if crate::host::pieces::is_piece(buffer) {
        KEPT[0].fetch_add(1, Ordering::Relaxed);
        KEPT[1].fetch_add(size, Ordering::Relaxed);
        return true;
    }
    let (Ok(device1), Ok(pageable)) = (device.cast::<ID3D12Device1>(), buffer.cast::<ID3D12Pageable>()) else {
        KEPT[2].fetch_add(1, Ordering::Relaxed);
        return false;
    };
    let objects = [Some(pageable)];
    let priorities = [priority()];
    let set = unsafe { device1.SetResidencyPriority(1, objects.as_ptr(), priorities.as_ptr()) };
    if set.is_ok() {
        KEPT[0].fetch_add(1, Ordering::Relaxed);
        KEPT[1].fetch_add(size, Ordering::Relaxed);
        true
    } else {
        KEPT[2].fetch_add(1, Ordering::Relaxed);
        false
    }
}

pub(crate) fn look(budget: u64, used: u64) {
    OVER[0].fetch_add(1, Ordering::Relaxed);
    if used > budget {
        OVER[1].fetch_add(1, Ordering::Relaxed);
        OVER[2].fetch_max(used - budget, Ordering::Relaxed);
    }
}

pub(crate) fn line(budget: u64, used: u64) -> String {
    look(budget, used);
    let looks = OVER[0].swap(0, Ordering::Relaxed);
    let over = OVER[1].swap(0, Ordering::Relaxed);
    let most = OVER[2].swap(0, Ordering::Relaxed);
    line_text(budget, used, [looks, over, most])
}

pub(crate) fn line_text(budget: u64, used: u64, [looks, over, most]: [u64; 3]) -> String {
    format!(
        "the card's memory against the system's budget: {} MB in use of {} MB now; over it at {} of {} looks in the last 5 seconds, by at most {} MB (inferred, not reported by the system: that much of ours may have been moved to the PC's memory); title buffers' card copies and drawn-into textures kept first (VAEL_RESIDENCY_PRIORITY): {}, {} of them, {} MB of the copies, {} refused",
        used >> 20,
        budget >> 20,
        over,
        looks,
        most >> 20,
        if on() { "on" } else { "off" },
        KEPT[0].load(Ordering::Relaxed),
        KEPT[1].load(Ordering::Relaxed) >> 20,
        KEPT[2].load(Ordering::Relaxed)
    )
}

pub(crate) fn drawn_into(flags: u32) -> bool {
    flags & 0x7 != 0
}

pub(crate) fn ours_in_front() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    let mut process = 0;
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
    process == std::process::id()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_depth_and_unordered_textures_are_kept_and_sampled_ones_are_not() {
        assert!(drawn_into(0x1));
        assert!(drawn_into(0x2));
        assert!(drawn_into(0x4));
        assert!(!drawn_into(0x0));
        assert!(!drawn_into(0x8));
    }

    #[test]
    fn the_switch_is_on_unless_it_says_0() {
        assert!(parse_on(None));
        assert!(parse_on(Some("1")));
        assert!(parse_on(Some("")));
        assert!(!parse_on(Some("0")));
        assert!(!parse_on(Some(" 0 ")));
    }

    #[test]
    fn copies_are_kept_above_what_has_no_priority() {
        assert!(priority().0 as u32 > windows::Win32::Graphics::Direct3D12::D3D12_RESIDENCY_PRIORITY_NORMAL.0 as u32);
    }

    #[test]
    fn the_line_says_by_how_much_use_went_over_the_budget() {
        let text = line_text(100 << 20, 120 << 20, [3, 2, 30 << 20]);
        assert!(text.contains("120 MB in use of 100 MB now"), "{text}");
        assert!(text.contains("over it at 2 of 3 looks"), "{text}");
        assert!(text.contains("by at most 30 MB"), "{text}");
    }
}

#[cfg(test)]
mod card_tests {
    #[test]
    fn a_card_copy_is_given_the_high_priority_on_the_card() {
        let Some(host) = crate::host::host() else {
            return;
        };
        let Some(buffer) = host.uav_buffer(1 << 16) else {
            return;
        };
        crate::cardbytes::resource(&buffer, crate::cardbytes::STEPS);
        let before = super::KEPT[0].load(std::sync::atomic::Ordering::Relaxed);
        assert!(super::keep(&host.device, &buffer, 1 << 16));
        assert!(super::KEPT[0].load(std::sync::atomic::Ordering::Relaxed) > before);
    }
}
