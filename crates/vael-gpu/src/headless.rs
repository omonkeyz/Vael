use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub const OFF: u8 = 0;
pub const HIDDEN: u8 = 1;
pub const AWAY: u8 = 2;

const WM_MOUSEACTIVATE: u32 = 0x0021;
const WM_WINDOWPOSCHANGING: u32 = 0x0046;
const MA_NOACTIVATE: isize = 3;
const SWP_NOMOVE: u32 = 0x0002;
const SWP_NOACTIVATE: u32 = 0x0010;
const SWP_SHOWWINDOW: u32 = 0x0040;
const WS_VISIBLE: u32 = 0x1000_0000;
const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
const WS_EX_NOACTIVATE: u32 = 0x0800_0000;
const FAR: i32 = -32000;

pub fn mode_of(value: Option<&str>) -> u8 {
    match value.map(str::trim) {
        Some("1") => HIDDEN,
        Some("2") => AWAY,
        _ => OFF,
    }
}

pub fn mode() -> u8 {
    static MODE: OnceLock<u8> = OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = mode_of(std::env::var("VAEL_HEADLESS").ok().as_deref());
        if mode != OFF {
            tracing::info!(
                "headless (VAEL_HEADLESS={mode}): the window is {}, never takes the focus, the mouse is left alone and the sound is muted",
                if mode == HIDDEN { "never shown" } else { "shown far off every screen" }
            );
        }
        mode
    })
}

pub fn on() -> bool {
    mode() != OFF
}

pub fn styles(mode: u8, style: u32, ex_style: u32) -> (u32, u32) {
    match mode {
        HIDDEN => (style & !WS_VISIBLE, ex_style | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW),
        AWAY => (style, ex_style | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW),
        _ => (style, ex_style),
    }
}

pub fn place(mode: u8, x: i32, y: i32) -> (i32, i32) {
    if mode == AWAY { (FAR, FAR) } else { (x, y) }
}

pub fn placed(mode: u8, flags: u32, x: i32, y: i32) -> (u32, i32, i32) {
    match mode {
        HIDDEN => ((flags & !SWP_SHOWWINDOW) | SWP_NOACTIVATE, x, y),
        AWAY => ((flags & !SWP_NOMOVE) | SWP_NOACTIVATE, FAR, FAR),
        _ => (flags, x, y),
    }
}

#[repr(C)]
struct WindowPos {
    hwnd: isize,
    after: isize,
    x: i32,
    y: i32,
    cx: i32,
    cy: i32,
    flags: u32,
}

pub unsafe fn window_message(message: u32, lparam: isize) -> Option<isize> {
    let mode = mode();
    if mode == OFF {
        return None;
    }
    match message {
        WM_MOUSEACTIVATE => Some(MA_NOACTIVATE),
        WM_WINDOWPOSCHANGING if lparam != 0 => {
            let pos = lparam as *mut WindowPos;
            unsafe {
                let (flags, x, y) = placed(mode, (*pos).flags, (*pos).x, (*pos).y);
                ((*pos).flags, (*pos).x, (*pos).y) = (flags, x, y);
            }
            None
        }
        _ => None,
    }
}

pub fn run_seconds_of(value: Option<&str>) -> Option<u64> {
    value.and_then(|v| v.trim().parse::<u64>().ok()).filter(|&n| n > 0)
}

fn run_seconds() -> Option<u64> {
    static SECONDS: OnceLock<Option<u64>> = OnceLock::new();
    *SECONDS.get_or_init(|| {
        let seconds = run_seconds_of(std::env::var("VAEL_RUN_SECONDS").ok().as_deref());
        if let Some(seconds) = seconds {
            tracing::info!("the run ends {seconds} s after the world is first seen (VAEL_RUN_SECONDS)");
        }
        seconds
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Waiting,
    Began,
    Measuring,
    Done,
}

pub(crate) fn step(began_ms: Option<u64>, world: bool, now_ms: u64, seconds: u64) -> Step {
    match began_ms {
        None if world => Step::Began,
        None => Step::Waiting,
        Some(began) if now_ms.saturating_sub(began) >= seconds.saturating_mul(1000) => Step::Done,
        Some(_) => Step::Measuring,
    }
}

pub(crate) fn summary(seconds: u64, frames: u64, ms: u64) -> String {
    let each = if frames > 0 { ms as f64 / frames as f64 } else { 0.0 };
    let rate = if ms > 0 { frames as f64 * 1000.0 / ms as f64 } else { 0.0 };
    format!(
        "run seconds (VAEL_RUN_SECONDS={seconds}): measured {:.1} s from the first frame of the world: {frames} frames, {each:.2} ms \
         a frame, {rate:.1} frames a second; the run ends here",
        ms as f64 / 1000.0
    )
}

static BEGAN: AtomicU64 = AtomicU64::new(0);
static FRAMES: AtomicU64 = AtomicU64::new(0);

pub(crate) fn frame() {
    let Some(seconds) = run_seconds() else {
        return;
    };
    let now = crate::host::now_ms().max(1);
    let began = BEGAN.load(Relaxed);
    match step((began != 0).then_some(began), crate::world_seen(), now, seconds) {
        Step::Waiting => {}
        Step::Began => {
            BEGAN.store(now, Relaxed);
            FRAMES.store(0, Relaxed);
            tracing::info!("run seconds: the world is seen, measuring {seconds} s from here (VAEL_RUN_SECONDS)");
        }
        Step::Measuring => {
            FRAMES.fetch_add(1, Relaxed);
        }
        Step::Done => {
            let frames = FRAMES.fetch_add(1, Relaxed) + 1;
            tracing::info!("{}", summary(seconds, frames, now - began));
            end();
        }
    }
}

#[cfg(windows)]
fn end() -> ! {
    sound::restore();
    let _ = std::io::Write::flush(&mut std::io::stderr());
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        TerminateProcess(GetCurrentProcess(), 0);
    }
    std::process::exit(0)
}

#[cfg(not(windows))]
fn end() -> ! {
    std::process::exit(0)
}

pub fn begin() {
    #[cfg(windows)]
    sound::begin(on());
    let _ = run_seconds();
}

#[cfg(windows)]
mod sound {
    use windows::Win32::Media::Audio::{
        DEVICE_STATE_ACTIVE, IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator, eRender,
    };
    use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};
    use windows::core::Interface;

    fn marker() -> Option<std::path::PathBuf> {
        Some(std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("Vael").join("headless-muted"))
    }

    fn set(mute: bool) -> windows::core::Result<u32> {
        let pid = std::process::id();
        let mut done = 0;
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let devices = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
            for d in 0..devices.GetCount()? {
                let Ok(manager) = devices.Item(d).and_then(|device| device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None)) else {
                    continue;
                };
                let Ok(sessions) = manager.GetSessionEnumerator() else {
                    continue;
                };
                for s in 0..sessions.GetCount().unwrap_or(0) {
                    let Ok(session) = sessions.GetSession(s) else {
                        continue;
                    };
                    let ours = session.cast::<IAudioSessionControl2>().and_then(|c| c.GetProcessId()).is_ok_and(|p| p == pid);
                    if ours
                        && let Ok(volume) = session.cast::<ISimpleAudioVolume>()
                        && volume.GetMute().is_ok_and(|m| m.as_bool() != mute)
                        && volume.SetMute(mute, std::ptr::null()).is_ok()
                    {
                        done += 1;
                    }
                }
            }
        }
        Ok(done)
    }

    pub(super) fn begin(headless: bool) {
        let Some(marker) = marker() else {
            return;
        };
        let left = marker.exists();
        if !headless && !left {
            return;
        }
        if headless {
            let _ = marker.parent().map(std::fs::create_dir_all);
            let _ = std::fs::write(&marker, b"1");
        }
        let _ = std::thread::Builder::new().name("vael-headless-sound".into()).spawn(move || {
            let mut rounds = 0u32;
            loop {
                match set(headless) {
                    Ok(n) if n > 0 => tracing::info!(
                        "headless sound: {n} of this process's sound sessions {}",
                        if headless { "muted" } else { "given their sound back after a headless run that did not end by itself" }
                    ),
                    Ok(_) => {}
                    Err(e) if rounds == 0 => tracing::warn!(error = %e, "headless sound: the sound sessions could not be asked for"),
                    Err(_) => {}
                }
                rounds += 1;
                if !headless && rounds >= 120 {
                    let _ = std::fs::remove_file(&marker);
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        });
    }

    pub(super) fn restore() {
        if !super::on() {
            return;
        }
        if set(false).is_ok()
            && let Some(marker) = marker()
        {
            let _ = std::fs::remove_file(marker);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_is_on_only_for_1_and_2() {
        assert_eq!(mode_of(None), OFF);
        assert_eq!(mode_of(Some("0")), OFF);
        assert_eq!(mode_of(Some("")), OFF);
        assert_eq!(mode_of(Some("yes")), OFF);
        assert_eq!(mode_of(Some("1")), HIDDEN);
        assert_eq!(mode_of(Some(" 2 ")), AWAY);
    }

    #[test]
    fn a_headless_window_is_made_unseen_and_cannot_take_the_focus() {
        const OVERLAPPED: u32 = 0x00CF_0000;
        assert_eq!(styles(OFF, OVERLAPPED | WS_VISIBLE, 0), (OVERLAPPED | WS_VISIBLE, 0));
        assert_eq!(styles(HIDDEN, OVERLAPPED | WS_VISIBLE, 0x100), (OVERLAPPED, 0x100 | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW));
        assert_eq!(styles(AWAY, OVERLAPPED | WS_VISIBLE, 0), (OVERLAPPED | WS_VISIBLE, WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW));
        assert_eq!(place(OFF, 10, 20), (10, 20));
        assert_eq!(place(HIDDEN, 10, 20), (10, 20));
        assert_eq!(place(AWAY, 10, 20), (FAR, FAR));
    }

    #[test]
    fn nothing_shows_or_activates_a_headless_window_later() {
        for flags in 0..0x8000u32 {
            assert_eq!(placed(OFF, flags, 5, 6), (flags, 5, 6));
            let (hidden, x, y) = placed(HIDDEN, flags, 5, 6);
            assert!(hidden & SWP_SHOWWINDOW == 0 && hidden & SWP_NOACTIVATE != 0 && (x, y) == (5, 6));
            assert_eq!(hidden | SWP_SHOWWINDOW | SWP_NOACTIVATE, flags | SWP_SHOWWINDOW | SWP_NOACTIVATE, "nothing else changes");
            let (away, x, y) = placed(AWAY, flags, 5, 6);
            assert!(away & SWP_NOMOVE == 0 && away & SWP_NOACTIVATE != 0 && (x, y) == (FAR, FAR));
        }
    }

    #[test]
    fn the_window_position_message_is_laid_out_as_the_system_has_it() {
        assert_eq!(std::mem::offset_of!(WindowPos, x), 2 * size_of::<isize>());
        assert_eq!(std::mem::offset_of!(WindowPos, flags), 2 * size_of::<isize>() + 16);
    }

    #[test]
    fn run_seconds_wants_a_whole_number_above_nought() {
        assert_eq!(run_seconds_of(None), None);
        assert_eq!(run_seconds_of(Some("0")), None);
        assert_eq!(run_seconds_of(Some("soon")), None);
        assert_eq!(run_seconds_of(Some("-5")), None);
        assert_eq!(run_seconds_of(Some(" 60 ")), Some(60));
    }

    #[test]
    fn the_run_is_measured_from_the_first_world_frame_and_ends_after_its_seconds() {
        assert_eq!(step(None, false, 5_000, 30), Step::Waiting);
        assert_eq!(step(None, false, 500_000, 30), Step::Waiting, "a long load does not count");
        assert_eq!(step(None, true, 500_000, 30), Step::Began);
        assert_eq!(step(Some(500_000), true, 500_016, 30), Step::Measuring);
        assert_eq!(step(Some(500_000), true, 529_999, 30), Step::Measuring);
        assert_eq!(step(Some(500_000), true, 530_000, 30), Step::Done);
        assert_eq!(step(Some(500_000), false, 530_000, 30), Step::Done);
        assert_eq!(step(Some(500_000), true, 400_000, 30), Step::Measuring);
    }

    #[test]
    fn the_last_line_gives_frames_and_their_time() {
        let t = summary(30, 600, 30_010);
        for part in ["VAEL_RUN_SECONDS=30", "measured 30.0 s", "600 frames, 50.02 ms a frame, 20.0 frames a second", "the run ends here"] {
            assert!(t.contains(part), "{part}: {t}");
        }
        assert!(summary(30, 0, 0).contains("0 frames, 0.00 ms a frame, 0.0 frames a second"));
    }
}
