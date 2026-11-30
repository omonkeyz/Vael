use core::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW, LoadLibraryW};
use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
use windows_sys::Win32::System::SystemInformation::GetTickCount64;
use windows_sys::Win32::System::Threading::GetSystemTimes;

#[derive(Clone, Default)]
pub(super) struct Snapshot {
    pub(super) cpu_name: Option<String>,
    pub(super) cpu_usage: Option<f32>,
    pub(super) cpu_temp: Option<f32>,
    pub(super) cpu_mhz: Option<f32>,
    pub(super) gpu_name: Option<String>,
    pub(super) gpu_usage: Option<f32>,
    pub(super) gpu_temp: Option<f32>,
    pub(super) gpu_mhz: Option<f32>,
    pub(super) vram_mb: Option<f32>,
}

static SNAP: Mutex<Option<Snapshot>> = Mutex::new(None);
static STARTED: AtomicBool = AtomicBool::new(false);
static LAST_WANTED: AtomicI64 = AtomicI64::new(0);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn system_library(name: &str) -> *mut c_void {
    unsafe { LoadLibraryExW(wide(name).as_ptr(), core::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) }
}

fn export(h: *mut c_void, name: &[u8]) -> Option<usize> {
    unsafe { GetProcAddress(h, name.as_ptr()) }.map(|f| f as usize)
}

pub(super) fn latest() -> Option<Snapshot> {
    LAST_WANTED.store(unsafe { GetTickCount64() } as i64, Ordering::Relaxed);
    if !STARTED.swap(true, Ordering::Relaxed) {
        let _ = std::thread::Builder::new().name("panel sensors".into()).spawn(run);
    }
    SNAP.try_lock().ok().and_then(|g| g.clone())
}

fn short_cpu(s: &str) -> String {
    let s = s.replace("(R)", "").replace("(TM)", "").replace("(tm)", "");
    let mut out: Vec<&str> = Vec::new();
    for t in s.split_whitespace() {
        if t.starts_with('@') {
            break;
        }
        let lower = t.to_ascii_lowercase();
        let ordinal = lower.len() > 2 && lower[..lower.len() - 2].chars().all(|c| c.is_ascii_digit()) && ["st", "nd", "rd", "th"].contains(&&lower[lower.len() - 2..]);
        if ordinal || ["processor", "cpu", "core", "gen"].contains(&lower.as_str()) || lower.ends_with("-core") {
            continue;
        }
        out.push(t);
    }
    out.join(" ")
}

pub(super) fn short_gpu(s: &str) -> String {
    s.split_whitespace().filter(|t| !["NVIDIA", "GeForce", "AMD", "(R)", "Intel(R)"].contains(t)).collect::<Vec<_>>().join(" ")
}

fn cpu_name() -> Option<String> {
    let sub = wide("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0");
    let val = wide("ProcessorNameString");
    let mut buf = [0u16; 256];
    let mut size = (buf.len() * 2) as u32;
    let rc = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, sub.as_ptr(), val.as_ptr(), RRF_RT_REG_SZ, core::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut size) };
    if rc != 0 {
        return None;
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let s = short_cpu(String::from_utf16_lossy(&buf[..n]).trim());
    (!s.is_empty()).then_some(s)
}

type PdhOpen = unsafe extern "system" fn(*const u16, usize, *mut isize) -> i32;
type PdhAdd = unsafe extern "system" fn(isize, *const u16, usize, *mut isize) -> i32;
type PdhCollect = unsafe extern "system" fn(isize) -> i32;
type PdhValue = unsafe extern "system" fn(isize, u32, *mut u32, *mut [u64; 2]) -> i32;
type PdhArray = unsafe extern "system" fn(isize, u32, *mut u32, *mut u32, *mut u8) -> i32;

struct Pdh {
    collect: PdhCollect,
    value: PdhValue,
    array: PdhArray,
    query: isize,
    perf: isize,
    freq: isize,
    thermal: isize,
}

const PDH_FMT_DOUBLE: u32 = 0x200;

impl Pdh {
    fn open() -> Option<Pdh> {
        let h = system_library("pdh.dll");
        if h.is_null() {
            return None;
        }
        unsafe {
            let open = core::mem::transmute::<usize, PdhOpen>(export(h, b"PdhOpenQueryW\0")?);
            let add = core::mem::transmute::<usize, PdhAdd>(export(h, b"PdhAddEnglishCounterW\0")?);
            let collect = core::mem::transmute::<usize, PdhCollect>(export(h, b"PdhCollectQueryData\0")?);
            let value = core::mem::transmute::<usize, PdhValue>(export(h, b"PdhGetFormattedCounterValue\0")?);
            let array = core::mem::transmute::<usize, PdhArray>(export(h, b"PdhGetFormattedCounterArrayW\0")?);
            let mut query = 0isize;
            if open(core::ptr::null(), 0, &mut query) != 0 {
                return None;
            }
            let counter = |path: &str| {
                let mut c = 0isize;
                if add(query, wide(path).as_ptr(), 0, &mut c) == 0 { c } else { 0 }
            };
            let perf = counter("\\Processor Information(_Total)\\% Processor Performance");
            let freq = counter("\\Processor Information(_Total)\\Processor Frequency");
            let thermal = counter("\\Thermal Zone Information(*)\\Temperature");
            let pdh = Pdh { collect, value, array, query, perf, freq, thermal };
            (pdh.collect)(query);
            Some(pdh)
        }
    }

    fn read(&self, c: isize) -> Option<f64> {
        if c == 0 {
            return None;
        }
        let mut v = [0u64; 2];
        let rc = unsafe { (self.value)(c, PDH_FMT_DOUBLE, core::ptr::null_mut(), &mut v) };
        let status = v[0] as u32;
        (rc == 0 && status <= 1).then(|| f64::from_bits(v[1]))
    }

    fn max_of_array(&self, c: isize) -> Option<f64> {
        if c == 0 {
            return None;
        }
        let (mut size, mut count) = (0u32, 0u32);
        unsafe { (self.array)(c, PDH_FMT_DOUBLE, &mut size, &mut count, core::ptr::null_mut()) };
        if size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size as usize + 64];
        if unsafe { (self.array)(c, PDH_FMT_DOUBLE, &mut size, &mut count, buf.as_mut_ptr()) } != 0 {
            return None;
        }
        let mut best: Option<f64> = None;
        for i in 0..count as usize {
            let o = i * 24;
            let status = u32::from_le_bytes(buf.get(o + 8..o + 12)?.try_into().ok()?);
            let v = f64::from_le_bytes(buf.get(o + 16..o + 24)?.try_into().ok()?);
            if status <= 1 && v > 0.0 {
                best = Some(best.map_or(v, |b: f64| b.max(v)));
            }
        }
        best
    }
}

fn power_info_mhz() -> Option<(f32, f32)> {
    type Cnpi = unsafe extern "system" fn(u32, *const c_void, u32, *mut u8, u32) -> i32;
    let h = system_library("powrprof.dll");
    if h.is_null() {
        return None;
    }
    let f = unsafe { core::mem::transmute::<usize, Cnpi>(export(h, b"CallNtPowerInformation\0")?) };
    let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).max(1);
    let mut buf = vec![0u8; n * 24];
    if unsafe { f(11, core::ptr::null(), 0, buf.as_mut_ptr(), buf.len() as u32) } != 0 {
        return None;
    }
    let mut max_mhz = 0u32;
    let mut cur = 0u32;
    for i in 0..n {
        let o = i * 24;
        max_mhz = max_mhz.max(u32::from_le_bytes(buf[o + 4..o + 8].try_into().ok()?));
        cur = cur.max(u32::from_le_bytes(buf[o + 8..o + 12].try_into().ok()?));
    }
    (max_mhz > 0).then_some((max_mhz as f32, cur as f32))
}

type NvmlInit = unsafe extern "C" fn() -> i32;
type NvmlHandle = unsafe extern "C" fn(u32, *mut usize) -> i32;
type NvmlName = unsafe extern "C" fn(usize, *mut u8, u32) -> i32;
type NvmlUtil = unsafe extern "C" fn(usize, *mut [u32; 2]) -> i32;
type NvmlTemp = unsafe extern "C" fn(usize, u32, *mut u32) -> i32;
type NvmlClock = unsafe extern "C" fn(usize, u32, *mut u32) -> i32;
type NvmlMem = unsafe extern "C" fn(usize, *mut [u64; 3]) -> i32;

struct Nvml {
    dev: usize,
    name: String,
    util: Option<NvmlUtil>,
    temp: Option<NvmlTemp>,
    clock: Option<NvmlClock>,
    mem: Option<NvmlMem>,
}

impl Nvml {
    fn open() -> Option<Nvml> {
        unsafe {
            let mut h = system_library("nvml.dll");
            if h.is_null() {
                h = LoadLibraryW(wide("C:\\Program Files\\NVIDIA Corporation\\NVSMI\\nvml.dll").as_ptr());
            }
            if h.is_null() {
                return None;
            }
            let init = core::mem::transmute::<usize, NvmlInit>(export(h, b"nvmlInit_v2\0")?);
            if init() != 0 {
                return None;
            }
            let get = core::mem::transmute::<usize, NvmlHandle>(export(h, b"nvmlDeviceGetHandleByIndex_v2\0")?);
            let mut dev = 0usize;
            if get(0, &mut dev) != 0 || dev == 0 {
                return None;
            }
            let mut name = String::new();
            if let Some(f) = export(h, b"nvmlDeviceGetName\0") {
                let f = core::mem::transmute::<usize, NvmlName>(f);
                let mut b = [0u8; 96];
                if f(dev, b.as_mut_ptr(), b.len() as u32) == 0 {
                    let n = b.iter().position(|&c| c == 0).unwrap_or(b.len());
                    name = short_gpu(&String::from_utf8_lossy(&b[..n]));
                }
            }
            Some(Nvml {
                dev,
                name,
                util: export(h, b"nvmlDeviceGetUtilizationRates\0").map(|f| core::mem::transmute::<usize, NvmlUtil>(f)),
                temp: export(h, b"nvmlDeviceGetTemperature\0").map(|f| core::mem::transmute::<usize, NvmlTemp>(f)),
                clock: export(h, b"nvmlDeviceGetClockInfo\0").map(|f| core::mem::transmute::<usize, NvmlClock>(f)),
                mem: export(h, b"nvmlDeviceGetMemoryInfo\0").map(|f| core::mem::transmute::<usize, NvmlMem>(f)),
            })
        }
    }

    fn poll(&self, s: &mut Snapshot) {
        unsafe {
            s.gpu_name = (!self.name.is_empty()).then(|| self.name.clone());
            s.gpu_usage = self.util.and_then(|f| {
                let mut u = [0u32; 2];
                (f(self.dev, &mut u) == 0).then_some(u[0] as f32)
            });
            s.gpu_temp = self.temp.and_then(|f| {
                let mut t = 0u32;
                (f(self.dev, 0, &mut t) == 0).then_some(t as f32)
            });
            s.gpu_mhz = self.clock.and_then(|f| {
                let mut c = 0u32;
                (f(self.dev, 0, &mut c) == 0).then_some(c as f32)
            });
            s.vram_mb = self.mem.and_then(|f| {
                let mut m = [0u64; 3];
                (f(self.dev, &mut m) == 0).then_some(m[2] as f32 / (1024.0 * 1024.0))
            });
        }
    }
}

fn timed<T>(what: &str, f: impl FnOnce() -> Option<T>) -> Option<T> {
    let t0 = std::time::Instant::now();
    let r = f();
    tracing::info!("panel sensor init {what}: {} in {:.1} ms", if r.is_some() { "ok" } else { "unavailable" }, t0.elapsed().as_secs_f64() * 1e3);
    r
}

fn ticks(t: &FILETIME) -> u64 {
    u64::from(t.dwHighDateTime) << 32 | u64::from(t.dwLowDateTime)
}

fn run() {
    let cpu = timed("registry cpu name", cpu_name);
    let power = timed("CallNtPowerInformation", power_info_mhz);
    let mut pdh: Option<Option<Pdh>> = None;
    let mut nvml: Option<Option<Nvml>> = None;
    let mut prev: Option<(u64, u64, u64)> = None;
    let mut reported = false;
    loop {
        let now = unsafe { GetTickCount64() } as i64;
        if now - LAST_WANTED.load(Ordering::Relaxed) > 3000 {
            std::thread::sleep(std::time::Duration::from_millis(500));
            continue;
        }
        if pdh.is_none() {
            pdh = Some(timed("pdh", Pdh::open));
        }
        if nvml.is_none() {
            nvml = Some(timed("nvml", Nvml::open));
        }
        let pdh_now = pdh.as_ref().and_then(|p| p.as_ref());
        let nvml_now = nvml.as_ref().and_then(|n| n.as_ref());
        let mut s = Snapshot { cpu_name: cpu.clone(), ..Default::default() };
        let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut idle, mut kernel, mut user) = (zero, zero, zero);
        if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } != 0 {
            let (idle, kernel, user) = (ticks(&idle), ticks(&kernel), ticks(&user));
            if let Some((pi, pk, pu)) = prev {
                let total = kernel.wrapping_sub(pk) + user.wrapping_sub(pu);
                if total > 0 {
                    s.cpu_usage = Some((1.0 - idle.wrapping_sub(pi) as f64 / total as f64).clamp(0.0, 1.0) as f32 * 100.0);
                }
            }
            prev = Some((idle, kernel, user));
        }
        let mut clock_src = "--";
        let mut temp_src = "--";
        if let Some(p) = pdh_now {
            unsafe { (p.collect)(p.query) };
            let base = p.read(p.freq).filter(|&f| f > 0.0).or(power.map(|(m, _)| m as f64));
            if let (Some(pct), Some(base)) = (p.read(p.perf), base) {
                s.cpu_mhz = Some((pct * base / 100.0) as f32);
                clock_src = "pdh % Processor Performance x base";
            }
            if let Some(k) = p.max_of_array(p.thermal) {
                s.cpu_temp = Some((k - 273.15) as f32);
                temp_src = "pdh Thermal Zone Information (ACPI)";
            }
        }
        if s.cpu_mhz.is_none()
            && let Some((_, cur)) = power.filter(|&(_, c)| c > 0.0).and_then(|_| power_info_mhz())
        {
            s.cpu_mhz = Some(cur);
            clock_src = "CallNtPowerInformation CurrentMhz";
        }
        let gpu_src = if let Some(n) = nvml_now {
            n.poll(&mut s);
            "nvml"
        } else {
            "the adapter (name and process VRAM only)"
        };
        if !reported && s.cpu_usage.is_some() {
            reported = true;
            let f = |v: Option<f32>| v.map_or("--".to_string(), |v| format!("{v:.0}"));
            tracing::info!(
                "panel sensors: cpu='{}' usage={}% clock={}MHz ({clock_src}) temp={}C ({temp_src}) gpu='{}' via {gpu_src}: usage={}% temp={}C clock={}MHz vram={}MB",
                s.cpu_name.as_deref().unwrap_or("--"),
                f(s.cpu_usage),
                f(s.cpu_mhz),
                f(s.cpu_temp),
                s.gpu_name.as_deref().unwrap_or("--"),
                f(s.gpu_usage),
                f(s.gpu_temp),
                f(s.gpu_mhz),
                f(s.vram_mb)
            );
        }
        *SNAP.lock().unwrap_or_else(|e| e.into_inner()) = Some(s);
        std::thread::sleep(std::time::Duration::from_millis(1000));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_names_shorten() {
        assert_eq!(short_cpu("12th Gen Intel(R) Core(TM) i7-12700KF"), "Intel i7-12700KF");
        assert_eq!(short_cpu("AMD Ryzen 7 9800X3D 8-Core Processor"), "AMD Ryzen 7 9800X3D");
        assert_eq!(short_gpu("NVIDIA GeForce RTX 5080"), "RTX 5080");
    }

    #[test]
    fn panel_sensors_answer_or_stay_empty() {
        let _ = latest();
        let began = std::time::Instant::now();
        let s = loop {
            std::thread::sleep(std::time::Duration::from_millis(250));
            if let Some(s) = latest().filter(|s| s.cpu_usage.is_some()) {
                break s;
            }
            assert!(began.elapsed().as_secs() < 20, "the sensor thread published no CPU usage in 20 s");
        };
        assert!((0.0..=100.0).contains(&s.cpu_usage.unwrap()));
        if let Some(m) = s.cpu_mhz {
            assert!(m > 100.0);
        }
    }
}
