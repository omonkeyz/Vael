use std::collections::BTreeMap;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_MAPPED, MEM_PRIVATE, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
    PAGE_EXECUTE_WRITECOPY, PAGE_GUARD, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOPY, VirtualQuery,
};

const PAGE: usize = 4096;
const CHUNK: usize = 1 << 20;

static REGIONS: Mutex<BTreeMap<usize, (usize, bool)>> = Mutex::new(BTreeMap::new());
static ON: AtomicBool = AtomicBool::new(false);

pub(crate) fn note_region(at: usize, size: usize, write_combined: bool) {
    if at == 0 || size == 0 {
        return;
    }
    let mut all = REGIONS.lock().unwrap_or_else(|e| e.into_inner());
    all.insert(at, (size, write_combined));
}

fn read(at: usize, out: &mut [u8]) -> usize {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut got = 0usize;
    let ok = unsafe { ReadProcessMemory(GetCurrentProcess(), at as *const _, out.as_mut_ptr().cast(), out.len(), &mut got) };
    if ok != 0 { out.len() } else { got }
}

fn read_u32(at: usize) -> Option<u32> {
    let mut b = [0u8; 4];
    (read(at, &mut b) == 4).then(|| u32::from_le_bytes(b))
}

fn read_u16(at: usize) -> Option<u16> {
    let mut b = [0u8; 2];
    (read(at, &mut b) == 2).then(|| u16::from_le_bytes(b))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Section {
    pub(crate) name: String,
    pub(crate) rva: usize,
    pub(crate) size: usize,
    pub(crate) flags: u32,
}

pub(crate) fn sections(base: usize) -> Option<(usize, Vec<Section>)> {
    let nt = base + read_u32(base + 0x3c)? as usize;
    if read_u32(nt)? != 0x4550 {
        return None;
    }
    let count = read_u16(nt + 6)? as usize;
    let optional = nt + 24;
    let optional_size = read_u16(nt + 20)? as usize;
    let image_size = read_u32(optional + 56)? as usize;
    let mut out = Vec::new();
    for i in 0..count {
        let at = optional + optional_size + i * 40;
        let mut name = [0u8; 8];
        if read(at, &mut name) != 8 {
            return None;
        }
        let name = String::from_utf8_lossy(&name).trim_end_matches('\0').to_owned();
        out.push(Section { name, size: read_u32(at + 8)? as usize, rva: read_u32(at + 12)? as usize, flags: read_u32(at + 36)? });
    }
    Some((image_size, out))
}

pub(crate) fn image_size(base: usize) -> usize {
    sections(base).map_or(0, |(size, _)| size)
}

fn query(at: usize) -> Option<MEMORY_BASIC_INFORMATION> {
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    let got = unsafe { VirtualQuery(at as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
    (got != 0).then_some(info)
}

fn writable(protect: u32) -> bool {
    matches!(protect & 0xff, PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY)
}

fn readable(protect: u32) -> bool {
    protect & PAGE_GUARD == 0 && protect & 0xff != PAGE_NOACCESS && protect != 0
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Piece {
    pub(crate) at: usize,
    pub(crate) len: usize,
    pub(crate) protect: u32,
    pub(crate) owner: String,
}

fn committed(start: usize, end: usize, owner: &str, keep: &dyn Fn(u32) -> bool, out: &mut Vec<Piece>) {
    let mut at = start;
    while at < end {
        let Some(info) = query(at) else { break };
        let region_end = (info.BaseAddress as usize).saturating_add(info.RegionSize).min(end);
        if region_end <= at {
            break;
        }
        if info.State == MEM_COMMIT && readable(info.Protect) && keep(info.Protect) {
            out.push(Piece { at, len: region_end - at, protect: info.Protect, owner: owner.to_owned() });
        }
        at = region_end;
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(|| "image".to_owned(), |n| n.to_string_lossy().into_owned())
}

pub(crate) fn pieces(all: bool) -> Vec<Piece> {
    let mut out = Vec::new();
    let mut taken: Vec<(usize, usize)> = Vec::new();
    for (base, path) in crate::runtime::images() {
        let size = image_size(base);
        if size == 0 {
            continue;
        }
        committed(base, base + size, &format!("image:{}", file_name(&path)), &writable, &mut out);
        taken.push((base, base + size));
    }
    let regions: Vec<(usize, (usize, bool))> = REGIONS.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(a, b)| (*a, *b)).collect();
    for (at, (size, write_combined)) in regions {
        if write_combined {
            taken.push((at, at + size));
            continue;
        }
        committed(at, at + size, "title", &|p| writable(p) || p & 0xff == PAGE_READONLY, &mut out);
        taken.push((at, at + size));
    }
    if all {
        let mut at = 0x10000usize;
        while let Some(info) = query(at) {
            let start = info.BaseAddress as usize;
            let end = start.saturating_add(info.RegionSize);
            if end <= at {
                break;
            }
            let inside = taken.iter().any(|&(a, b)| start < b && end > a);
            if !inside && info.State == MEM_COMMIT && matches!(info.Type, MEM_PRIVATE | MEM_MAPPED) && readable(info.Protect) && writable(info.Protect) {
                out.push(Piece { at: start, len: end - start, protect: info.Protect, owner: "other".to_owned() });
            }
            at = end;
        }
    }
    out.sort_by_key(|p| p.at);
    out
}

pub(crate) struct Written {
    pub(crate) bytes: u64,
    pub(crate) runs: u64,
}

pub(crate) fn write_pages(pieces: &[Piece], out: &mut dyn Write) -> std::io::Result<Written> {
    let mut buf = vec![0u8; CHUNK];
    let mut done = Written { bytes: 0, runs: 0 };
    for piece in pieces {
        let mut at = piece.at;
        let end = piece.at + piece.len;
        while at < end {
            let len = (end - at).min(CHUNK);
            let got = read(at, &mut buf[..len]);
            let got = if got == len {
                len
            } else {
                let mut ok = 0;
                for page in (0..len).step_by(PAGE) {
                    let n = PAGE.min(len - page);
                    if read(at + page, &mut buf[page..page + n]) != n {
                        buf[page..page + n].fill(0);
                    }
                    ok = page + n;
                }
                ok
            };
            let mut page = 0;
            while page < got {
                let n = PAGE.min(got - page);
                if buf[page..page + n].iter().all(|&b| b == 0) {
                    page += n;
                    continue;
                }
                let first = page;
                while page < got {
                    let n = PAGE.min(got - page);
                    if buf[page..page + n].iter().all(|&b| b == 0) {
                        break;
                    }
                    page += n;
                }
                out.write_all(&((at + first) as u64).to_le_bytes())?;
                out.write_all(&((page - first) as u32).to_le_bytes())?;
                out.write_all(&0u32.to_le_bytes())?;
                out.write_all(&buf[first..page])?;
                done.bytes += (page - first) as u64;
                done.runs += 1;
            }
            at += len;
        }
    }
    Ok(done)
}

fn protect_name(p: u32) -> String {
    let base = match p & 0xff {
        PAGE_READONLY => "r",
        PAGE_READWRITE => "rw",
        PAGE_WRITECOPY => "wc",
        PAGE_EXECUTE_READ => "rx",
        PAGE_EXECUTE_READWRITE => "rwx",
        PAGE_EXECUTE_WRITECOPY => "rwxc",
        _ => "?",
    };
    format!("{base}:{p:#x}")
}

fn snapshot(dir: &Path, n: u32, started: Instant, all: bool) -> std::io::Result<(u64, usize, Duration)> {
    let begun = Instant::now();
    let folder = dir.join(format!("snap-{n:03}"));
    std::fs::create_dir_all(&folder)?;
    let pieces = pieces(all);
    let mut regions = BufWriter::new(std::fs::File::create(folder.join("regions.tsv"))?);
    writeln!(regions, "start\tlength\tprotect\towner")?;
    for p in &pieces {
        writeln!(regions, "{:#x}\t{:#x}\t{}\t{}", p.at, p.len, protect_name(p.protect), p.owner)?;
    }
    regions.flush()?;
    let mut pages = BufWriter::with_capacity(8 << 20, std::fs::File::create(folder.join("pages.bin"))?);
    let written = write_pages(&pieces, &mut pages)?;
    pages.flush()?;
    let took = begun.elapsed();
    let mut info = BufWriter::new(std::fs::File::create(folder.join("info.txt"))?);
    writeln!(info, "snapshot {n}")?;
    writeln!(info, "seconds_since_dump_start {:.3}", begun.duration_since(started).as_secs_f64())?;
    writeln!(info, "seconds_taken {:.3}", took.as_secs_f64())?;
    writeln!(info, "unix_ms {}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis()))?;
    writeln!(info, "scope {}", if all { "all" } else { "title" })?;
    writeln!(info, "pieces {}", pieces.len())?;
    writeln!(info, "nonzero_bytes {}", written.bytes)?;
    writeln!(info, "runs {}", written.runs)?;
    writeln!(info, "frame {}", vael_gpu::frame::presented())?;
    info.flush()?;
    Ok((written.bytes, pieces.len(), took))
}

fn image_dump(dir: &Path) -> std::io::Result<()> {
    let mut list = BufWriter::new(std::fs::File::create(dir.join("images.tsv"))?);
    writeln!(list, "base\tsize\tfile")?;
    let mut sections_out = BufWriter::new(std::fs::File::create(dir.join("sections.tsv"))?);
    writeln!(sections_out, "image\tname\trva\tsize\tflags")?;
    let main = crate::runtime::main_image().unwrap_or(0);
    for (base, path) in crate::runtime::images() {
        let Some((size, sections)) = sections(base) else { continue };
        let name = file_name(&path);
        writeln!(list, "{base:#x}\t{size:#x}\t{name}{}", if base == main { "\tmain" } else { "" })?;
        for s in &sections {
            writeln!(sections_out, "{name}\t{}\t{:#x}\t{:#x}\t{:#x}", s.name, s.rva, s.size, s.flags)?;
        }
        if base == main {
            let mut whole = Vec::new();
            committed(base, base + size, "image", &|_| true, &mut whole);
            let mut out = BufWriter::with_capacity(8 << 20, std::fs::File::create(dir.join("main-image.bin"))?);
            write_pages(&whole, &mut out)?;
            out.flush()?;
        }
    }
    list.flush()?;
    sections_out.flush()
}

pub(crate) fn folder(text: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(text.trim());
    if !path.is_absolute() {
        return Err("the dump folder must be a full path".into());
    }
    let system = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    let drive: String = path.to_string_lossy().chars().take(2).collect();
    if drive.eq_ignore_ascii_case(&system) {
        return Err(format!("the dump folder must not be on the system drive {system}"));
    }
    if let Some(repo) = path.ancestors().find(|a| a.join(".git").exists()) {
        return Err(format!("the dump folder must be outside the repository at {}", repo.display()));
    }
    Ok(path)
}

pub(crate) fn free_bytes(dir: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free = 0u64;
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) };
    (ok != 0).then_some(free)
}

pub(crate) fn room_for_next(free: u64, last: u64) -> bool {
    const FLOOR: u64 = 40 << 30;
    free >= FLOOR.max(last.saturating_mul(2))
}

fn f8_pressed(down: &mut bool) -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F8};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    let now = unsafe { GetAsyncKeyState(i32::from(VK_F8)) } < 0;
    let was = std::mem::replace(down, now);
    if was || !now {
        return false;
    }
    let mut process = 0;
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
    process == std::process::id()
}

pub(crate) fn start() {
    let Ok(text) = std::env::var("VAEL_DUMP_GAME") else { return };
    if ON.swap(true, Ordering::AcqRel) {
        return;
    }
    let dir = match folder(&text) {
        Ok(dir) => dir,
        Err(e) => {
            tracing::warn!(folder = text, "game dump: off: {e}");
            return;
        }
    };
    let all = std::env::var("VAEL_DUMP_GAME_SCOPE").is_ok_and(|v| v.eq_ignore_ascii_case("all"));
    let made = std::thread::Builder::new().name("vael-game-dump".into()).spawn(move || {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
        if let Err(e) = std::fs::create_dir_all(&dir) {
            tracing::warn!(folder = %dir.display(), error = %e, "game dump: off: folder not made");
            return;
        }
        vael_gpu::modmenu::enable_snapshots();
        tracing::info!(folder = %dir.display(), scope = if all { "all" } else { "title" }, "game dump: ready; F8 or Mod Menu > Settings > Memory Snapshot takes a snapshot");
        let started = Instant::now();
        let mut down = false;
        let mut n = 0u32;
        let mut images_done = false;
        let mut failed = false;
        let mut last = 0u64;
        loop {
            std::thread::sleep(Duration::from_millis(30));
            let asked = vael_gpu::modmenu::take_snapshot_request();
            if !(f8_pressed(&mut down) || asked) {
                continue;
            }
            let free = free_bytes(&dir).unwrap_or(0);
            if !room_for_next(free, last) {
                tracing::warn!(free_gb = free >> 30, last_mb = last >> 20, "game dump: snapshot refused: not enough free disk space");
                vael_gpu::modmenu::tell(&format!("Snapshot refused: {} GB free", free >> 30));
                continue;
            }
            if !images_done {
                images_done = true;
                if let Err(e) = image_dump(&dir) {
                    tracing::warn!(error = %e, "game dump: the title's image list was not written");
                }
            }
            n += 1;
            tracing::info!(snapshot = n, "game dump: snapshot started; keep still");
            vael_gpu::modmenu::tell(&format!("Snapshot {n}: writing, keep still"));
            match snapshot(&dir, n, started, all) {
                Ok((bytes, pieces, took)) => {
                    last = bytes;
                    tracing::info!(snapshot = n, mb = bytes >> 20, pieces, seconds = took.as_secs_f64(), folder = %dir.join(format!("snap-{n:03}")).display(), "game dump: snapshot written");
                    vael_gpu::modmenu::tell(&format!("Snapshot {n} written ({} MB, {:.0} s)", bytes >> 20, took.as_secs_f64()));
                }
                Err(e) => {
                    if !std::mem::replace(&mut failed, true) {
                        tracing::warn!(snapshot = n, error = %e, "game dump: snapshot not written");
                    }
                    vael_gpu::modmenu::tell(&format!("Snapshot {n} failed"));
                }
            }
        }
    });
    if let Err(e) = made {
        tracing::warn!(error = %e, "game dump: off: thread not started");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_are_written_as_non_zero_runs_with_their_address() {
        let mut block = vec![0u8; PAGE * 5];
        block[PAGE + 7] = 1;
        block[2 * PAGE] = 2;
        block[4 * PAGE + 100] = 3;
        let at = block.as_ptr() as usize;
        let start = at.next_multiple_of(PAGE);
        let shift = start - at;
        let pieces = vec![Piece { at, len: block.len() - shift.min(block.len()), protect: PAGE_READWRITE, owner: "t".into() }];
        let mut out = Vec::new();
        let w = write_pages(&pieces, &mut out).unwrap();
        let mut seen = Vec::new();
        let mut i = 0;
        while i < out.len() {
            let addr = u64::from_le_bytes(out[i..i + 8].try_into().unwrap()) as usize;
            let len = u32::from_le_bytes(out[i + 8..i + 12].try_into().unwrap()) as usize;
            seen.push((addr - at, len));
            i += 16 + len;
        }
        assert_eq!(w.runs as usize, seen.len());
        assert!(seen.iter().all(|&(off, len)| len > 0 && off + len <= block.len()));
        let total: usize = seen.iter().map(|s| s.1).sum();
        assert_eq!(w.bytes as usize, total);
        for (off, len) in &seen {
            assert!(block[*off..off + len].iter().any(|&b| b != 0));
        }
        for marker in [PAGE + 7, 2 * PAGE, 4 * PAGE + 100] {
            assert!(seen.iter().any(|&(off, len)| (off..off + len).contains(&marker)));
        }
    }

    #[test]
    fn the_folder_must_be_a_full_path_off_the_system_drive() {
        assert!(folder("relative\\dir").is_err());
        let system = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        assert!(folder(&format!("{system}\\dumps")).is_err());
    }

    #[test]
    fn a_snapshot_needs_room_for_twice_the_last_and_a_floor() {
        assert!(!room_for_next(10 << 30, 0));
        assert!(room_for_next(50 << 30, 10 << 30));
        assert!(!room_for_next(50 << 30, 30 << 30));
        assert!(free_bytes(Path::new(env!("CARGO_MANIFEST_DIR"))).is_some_and(|f| f > 0));
    }

    #[test]
    fn our_own_image_has_sections() {
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
        let base = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
        let (size, s) = sections(base).unwrap();
        assert!(size > 0);
        assert!(s.iter().any(|s| s.name == ".text"));
    }
}
