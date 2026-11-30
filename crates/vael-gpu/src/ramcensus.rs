use std::sync::OnceLock;

pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VAEL_RAM_CENSUS").is_none_or(|v| v != "0"))
}

pub(crate) fn process_memory() -> (u64, u64) {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    (c.WorkingSetSize as u64, c.PagefileUsage as u64)
}

pub(crate) fn text(process: (u64, u64), holders: &[(&str, u64, u64)]) -> String {
    let mut by_size: Vec<&(&str, u64, u64)> = holders.iter().collect();
    by_size.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(b.0)));
    let named: Vec<String> = by_size.iter().map(|(name, n, bytes)| format!("{name} {n} {} MB", bytes >> 20)).collect();
    let ours: u64 = holders.iter().map(|h| h.2).sum();
    format!(
        "the PC's memory our layer holds (VAEL_RAM_CENSUS): process {} MB in physical memory, {} MB committed; of it ours, largest first: {} ({} MB in all, the rest is the title's memory, its code and the drivers')",
        process.0 >> 20,
        process.1 >> 20,
        named.join(", "),
        ours >> 20
    )
}

pub(crate) fn line() -> Option<String> {
    use std::sync::atomic::Ordering::Relaxed;
    if !on() {
        return None;
    }
    let copies = crate::shadow::memory();
    let staged = crate::texture::memory();
    let kept = crate::pipeline::kept();
    let [ram_n, ram_bytes] = crate::ramtex::ALIVE.each_ref().map(|a| a.load(Relaxed));
    let holders = [
        ("host copies of title buffers", copies[0].saturating_sub(copies[2]), copies[1].saturating_sub(copies[3])),
        ("windows of title memory outside buffers", copies[2], copies[3]),
        ("snapshot buffers kept", copies[4], copies[5]),
        ("RAM texture blocks", ram_n, crate::pool::ram_blocks_bytes().max(ram_bytes)),
        ("texture staging buffers", staged[0], staged[1]),
        ("shader containers", kept[0], kept[1]),
        ("translations", kept[2], kept[3]),
        ("pipeline library file", 1, kept[4]),
    ];
    Some(text(process_memory(), &holders))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_census_puts_the_largest_holder_first_and_sums_them() {
        let mib = 1u64 << 20;
        let line = text((9000 * mib, 12000 * mib), &[("small", 2, 10 * mib), ("big", 5, 300 * mib), ("none", 0, 0)]);
        assert!(line.contains("process 9000 MB in physical memory, 12000 MB committed"), "{line}");
        assert!(line.contains("largest first: big 5 300 MB, small 2 10 MB, none 0 0 MB (310 MB in all"), "{line}");
    }

    #[test]
    fn the_process_has_memory() {
        let (working, committed) = process_memory();
        assert!(working > 0 && committed > 0);
    }
}
