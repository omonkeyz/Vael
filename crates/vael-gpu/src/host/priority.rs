use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D12::{D3D12_COMMAND_QUEUE_PRIORITY_HIGH, D3D12_COMMAND_QUEUE_PRIORITY_NORMAL, ID3D12CommandQueue};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::core::{s, w};

#[cfg(test)]
pub(crate) const CLASS_NORMAL: i32 = 2;
pub(crate) const CLASS_HIGH: i32 = 4;

pub(crate) fn asked() -> bool {
    crate::asked_for!("VAEL_GPU_PRIORITY")
}

pub(crate) fn level(asked: bool) -> i32 {
    if asked { D3D12_COMMAND_QUEUE_PRIORITY_HIGH.0 } else { D3D12_COMMAND_QUEUE_PRIORITY_NORMAL.0 }
}

pub(crate) fn made(what: &str, result: &windows::core::Result<ID3D12CommandQueue>) {
    if !asked() {
        return;
    }
    match result {
        Ok(_) => tracing::info!("gpu priority: {what} was made with the high queue priority (VAEL_GPU_PRIORITY=1)"),
        Err(e) => tracing::warn!("gpu priority: {what} was not made with the high queue priority ({e})"),
    }
}

pub(crate) fn class_name(class: i32) -> &'static str {
    match class {
        0 => "idle",
        1 => "below normal",
        2 => "normal",
        3 => "above normal",
        4 => "high",
        5 => "realtime",
        _ => "unknown",
    }
}

type Set = unsafe extern "system" fn(HANDLE, i32) -> i32;
type Get = unsafe extern "system" fn(HANDLE, *mut i32) -> i32;

pub(crate) fn read() -> Result<i32, String> {
    unsafe {
        let module = LoadLibraryW(w!("gdi32.dll")).map_err(|e| format!("gdi32.dll did not load ({e})"))?;
        let get = GetProcAddress(module, s!("D3DKMTGetProcessSchedulingPriorityClass"))
            .ok_or_else(|| "gdi32.dll has no D3DKMTGetProcessSchedulingPriorityClass".to_string())?;
        let get: Get = std::mem::transmute(get);
        let mut class = -1i32;
        let status = get(GetCurrentProcess(), &mut class);
        if status < 0 {
            return Err(format!("D3DKMTGetProcessSchedulingPriorityClass gave status {:#010x}", status as u32));
        }
        Ok(class)
    }
}

pub(crate) fn raise_to(class: i32) -> Result<(i32, i32), String> {
    unsafe {
        let before = read()?;
        let module = LoadLibraryW(w!("gdi32.dll")).map_err(|e| format!("gdi32.dll did not load ({e})"))?;
        let set = GetProcAddress(module, s!("D3DKMTSetProcessSchedulingPriorityClass"))
            .ok_or_else(|| "gdi32.dll has no D3DKMTSetProcessSchedulingPriorityClass".to_string())?;
        let set: Set = std::mem::transmute(set);
        let status = set(GetCurrentProcess(), class);
        if status < 0 {
            return Err(format!(
                "D3DKMTSetProcessSchedulingPriorityClass gave status {:#010x} (the class was {})",
                status as u32,
                class_name(before)
            ));
        }
        Ok((before, read()?))
    }
}

pub(crate) fn process() {
    if !asked() {
        return;
    }
    match raise_to(CLASS_HIGH) {
        Ok((before, after)) if after == CLASS_HIGH => tracing::info!(
            "gpu priority: the GPU scheduling class of this process is now {} (was {}); VAEL_GPU_PRIORITY=1",
            class_name(after),
            class_name(before)
        ),
        Ok((before, after)) => tracing::warn!(
            "gpu priority: the call returned success, but the GPU scheduling class of this process reads {} (was {}, asked high)",
            class_name(after),
            class_name(before)
        ),
        Err(e) => tracing::warn!("gpu priority: the GPU scheduling class of this process was not raised: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_is_the_normal_queue_priority_and_on_is_high() {
        assert_eq!(level(false), 0);
        assert_eq!(level(true), D3D12_COMMAND_QUEUE_PRIORITY_HIGH.0);
        assert_eq!(level(true), 100);
    }

    #[test]
    fn classes_have_their_names() {
        assert_eq!(class_name(CLASS_NORMAL), "normal");
        assert_eq!(class_name(CLASS_HIGH), "high");
        assert_eq!(class_name(5), "realtime");
        assert_eq!(class_name(9), "unknown");
    }

    #[test]
    fn the_class_is_read_raised_and_put_back() {
        let Ok(before) = read() else {
            return;
        };
        match raise_to(CLASS_HIGH) {
            Ok((was, now)) => {
                assert_eq!(was, before);
                assert_eq!(now, CLASS_HIGH);
                let (was, now) = raise_to(before).unwrap();
                assert_eq!(was, CLASS_HIGH);
                assert_eq!(now, before);
            }
            Err(e) => eprintln!("not raised here: {e}"),
        }
    }
}
