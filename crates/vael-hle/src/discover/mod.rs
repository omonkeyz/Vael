pub(crate) mod evidence;
pub(crate) mod mem;
pub mod out;
pub mod pad;
pub(crate) mod rules;
mod values;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

static ON: AtomicBool = AtomicBool::new(false);
static SAFEPOINT: AtomicBool = AtomicBool::new(false);
pub(crate) static WIDE: AtomicBool = AtomicBool::new(false);

pub(crate) fn safepoint_wanted() -> bool {
    SAFEPOINT.load(Ordering::Relaxed)
}

pub(crate) struct Live;

impl mem::Mem for Live {
    fn read(&self, at: u64, out: &mut [u8]) -> bool {
        use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        if at < 0x10000 || out.is_empty() {
            return false;
        }
        let mut got = 0usize;
        let ok = unsafe { ReadProcessMemory(GetCurrentProcess(), at as *const _, out.as_mut_ptr().cast(), out.len(), &mut got) };
        ok != 0 && got == out.len()
    }

    fn write(&self, at: u64, bytes: &[u8]) -> bool {
        vael_gpu::modmenu::write_title(at as usize, bytes)
    }

    fn blocks(&self) -> Vec<(u64, u64)> {
        crate::game_dump::pieces(WIDE.load(Ordering::Relaxed)).into_iter().map(|p| (p.at as u64, p.len as u64)).collect()
    }

    fn main(&self) -> (u64, u64) {
        crate::runtime::main_image().map_or((0, 0), |b| (b as u64, crate::game_dump::image_size(b) as u64))
    }
}

pub(crate) struct Log {
    file: std::sync::Mutex<std::io::BufWriter<std::fs::File>>,
    started: Instant,
}

impl Log {
    fn new(path: &Path) -> Option<Log> {
        let f = std::fs::OpenOptions::new().create(true).append(true).open(path).ok()?;
        Some(Log { file: std::sync::Mutex::new(std::io::BufWriter::new(f)), started: Instant::now() })
    }

    pub(crate) fn say(&self, text: &str) {
        use std::io::Write;
        tracing::info!("discover: {text}");
        let mut f = self.file.lock().unwrap_or_else(|e| e.into_inner());
        let _ = writeln!(f, "[{:7.1}s] {text}", self.started.elapsed().as_secs_f64());
        let _ = f.flush();
    }
}

pub(crate) fn f9_pressed(down: &mut bool) -> bool {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F9};
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    let now = unsafe { GetAsyncKeyState(i32::from(VK_F9)) } < 0;
    let was = std::mem::replace(down, now);
    if was || !now {
        return false;
    }
    let mut process = 0;
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), &mut process) };
    process == std::process::id()
}

pub(crate) fn start_delay(text: Option<&str>) -> Option<Duration> {
    let s: f64 = text?.trim().parse().ok()?;
    (s.is_finite() && s >= 0.0).then(|| Duration::from_secs_f64(s))
}

fn wait_for_go(log: &Log, what: &str) {
    let delay = start_delay(std::env::var("VAEL_DISCOVER_START").ok().as_deref());
    let since = Instant::now();
    let mut down = false;
    let text = match delay {
        Some(d) => format!("{what}: starts in {:.0} s, or press F9 once you are on foot in free roam", d.as_secs_f64()),
        None => format!("{what}: press F9 once you are on foot in free roam, then follow the messages here; discovery never presses anything for you"),
    };
    log.say(&text);
    let mut shown = Instant::now() - Duration::from_secs(60);
    loop {
        std::thread::sleep(Duration::from_millis(50));
        if f9_pressed(&mut down) || delay.is_some_and(|d| since.elapsed() >= d) {
            break;
        }
        if shown.elapsed() > Duration::from_secs(20) {
            vael_gpu::modmenu::prompt(Some(&text));
            shown = Instant::now();
        }
    }
    vael_gpu::modmenu::prompt(None);
    log.say("started");
}

pub(crate) fn start() {
    pad::start_plan();
    let Ok(text) = std::env::var("VAEL_DISCOVER") else {
        safepoint_for_recipes();
        return;
    };
    if ON.swap(true, Ordering::AcqRel) {
        return;
    }
    let dir = match crate::game_dump::folder(&text) {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(folder = text, "discover: off: {e}");
            return;
        }
    };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::warn!(folder = %dir.display(), error = %e, "discover: off: folder not made");
        return;
    }
    SAFEPOINT.store(true, Ordering::Release);
    evidence::start(&dir);
    let found = dir.join("fields.txt");
    if std::env::var_os("VAEL_GAME_FIELDS").is_none() && found.is_file() {
        vael_gpu::modmenu::use_fields(&found);
    }
    let made = std::thread::Builder::new().name("vael-discover".into()).spawn(move || run(dir));
    if let Err(e) = made {
        tracing::warn!(error = %e, "discover: off: thread not started");
    }
}

fn run(dir: PathBuf) {
    let Some(log) = Log::new(&dir.join("discover.log")) else {
        tracing::warn!(folder = %dir.display(), "discover: off: log not made");
        return;
    };
    while crate::runtime::main_image().is_none() {
        std::thread::sleep(Duration::from_millis(200));
    }
    let fields = dir.join("fields.txt");
    let confirm = fields.is_file();
    wait_for_go(&log, if confirm { "Confirm run" } else { "Discovery run" });
    let outcome = if confirm { values::confirm(&Live, &dir, &log) } else { values::discover(&Live, &dir, &log) };
    match outcome {
        Ok(()) => log.say("finished"),
        Err(e) => log.say(&format!("stopped: {e}")),
    }
    vael_gpu::modmenu::prompt(None);
    evidence::flush();
}

pub(crate) fn calls_wanted(fields: &str) -> bool {
    fields.lines().any(|l| l.trim_start().starts_with("call ")) || std::env::var_os("VAEL_GAME_NATIVES").is_some_and(|p| std::path::Path::new(&p).is_file())
}

fn safepoint_for_recipes() {
    let Some(path) = std::env::var_os("VAEL_GAME_FIELDS") else { return };
    let Ok(text) = std::fs::read_to_string(&path) else { return };
    if !calls_wanted(&text) {
        return;
    }
    SAFEPOINT.store(true, Ordering::Release);
    let _ = std::thread::Builder::new().name("vael-safepoint".into()).spawn(move || {
        let Some(chain) = text.lines().find_map(|l| {
            let w: Vec<&str> = l.split_whitespace().collect();
            (w.len() >= 4 && w[0] == "field" && w[1] == "player_position").then(|| crate::scan::Chain::parse(w[3])).flatten()
        }) else {
            return;
        };
        for _ in 0..120 {
            std::thread::sleep(Duration::from_secs(5));
            if let Some(t) = values::find_safe_thread(&Live, &chain) {
                vael_gpu::modmenu::set_safe_thread(t);
                tracing::info!(thread = t, "discover: game calls run on the thread that moves the player");
                return;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_start_delay_is_seconds_or_nothing() {
        assert_eq!(start_delay(Some("90")), Some(Duration::from_secs(90)));
        assert_eq!(start_delay(Some(" 2.5 ")), Some(Duration::from_millis(2500)));
        assert_eq!(start_delay(Some("-1")), None);
        assert_eq!(start_delay(Some("soon")), None);
        assert_eq!(start_delay(None), None);
    }
}
