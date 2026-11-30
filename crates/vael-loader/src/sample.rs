use windows_sys::Wdk::System::Threading::{NtQueryInformationThread, ThreadBasicInformation};
use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, CONTEXT_FULL_AMD64, GetThreadContext, RtlLookupFunctionEntry, RtlVirtualUnwind, UNW_FLAG_NHANDLER};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, GetCurrentThreadId, OpenThread, ResumeThread, SuspendThread, THREAD_GET_CONTEXT, THREAD_QUERY_INFORMATION,
    THREAD_SUSPEND_RESUME,
};

use crate::crash::MAX_FRAMES;

const WINDOW: usize = 512 * 1024;
const PAD: usize = 64 * 1024;

#[repr(C)]
struct BasicInfo {
    exit_status: i32,
    teb: *const usize,
    client_id: [usize; 2],
    affinity: usize,
    priority: i32,
    base_priority: i32,
}

#[repr(C, align(16))]
struct Aligned(CONTEXT);

pub fn threads() -> Vec<u32> {
    let (me, process, snapshot) = unsafe { (GetCurrentThreadId(), GetCurrentProcessId(), CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0)) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Vec::new();
    }
    let mut ids = Vec::new();
    let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
    entry.dwSize = size_of::<THREADENTRY32>() as u32;
    let mut more = unsafe { Thread32First(snapshot, &mut entry) } != 0;
    while more {
        if entry.th32OwnerProcessID == process && entry.th32ThreadID != me {
            ids.push(entry.th32ThreadID);
        }
        more = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
    }
    unsafe { CloseHandle(snapshot) };
    ids
}

pub fn stack_of(id: u32) -> Vec<u64> {
    let mut frames = Vec::with_capacity(MAX_FRAMES);
    let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_QUERY_INFORMATION, 0, id) };
    if thread.is_null() {
        return frames;
    }
    let mut info = BasicInfo { exit_status: 0, teb: std::ptr::null(), client_id: [0; 2], affinity: 0, priority: 0, base_priority: 0 };
    if unsafe { SuspendThread(thread) } == u32::MAX {
        unsafe { CloseHandle(thread) };
        return frames;
    }
    let status = unsafe { NtQueryInformationThread(thread, ThreadBasicInformation, (&raw mut info).cast(), size_of::<BasicInfo>() as u32, std::ptr::null_mut()) };
    if status == 0 && !info.teb.is_null() {
        let (high, low) = unsafe { (info.teb.add(1).read(), info.teb.add(2).read()) };
        let mut context = Aligned(unsafe { std::mem::zeroed() });
        context.0.ContextFlags = CONTEXT_FULL_AMD64;
        let got = unsafe { GetThreadContext(thread, &mut context.0) } != 0;
        let copy = if got { copy_stack(context.0.Rsp as usize, low, high) } else { None };
        unsafe { ResumeThread(thread) };
        if let Some((start, words)) = copy {
            unwind_copy(context.0, start, &words, &mut frames);
        }
    } else {
        unsafe { ResumeThread(thread) };
    }
    unsafe { CloseHandle(thread) };
    frames
}

fn copy_stack(rsp: usize, low: usize, high: usize) -> Option<(usize, Vec<u64>)> {
    if rsp < low || rsp >= high || rsp % 8 != 0 {
        return None;
    }
    let len = (high - rsp).min(WINDOW);
    let mut words = vec![0u64; (len + PAD) / 8];
    unsafe { std::ptr::copy_nonoverlapping(rsp as *const u8, words.as_mut_ptr().cast::<u8>(), len) };
    Some((rsp, words))
}

fn register(context: &mut CONTEXT, index: u8) -> Option<&mut u64> {
    Some(match index {
        0 => &mut context.Rax,
        1 => &mut context.Rcx,
        2 => &mut context.Rdx,
        3 => &mut context.Rbx,
        4 => &mut context.Rsp,
        5 => &mut context.Rbp,
        6 => &mut context.Rsi,
        7 => &mut context.Rdi,
        8 => &mut context.R8,
        9 => &mut context.R9,
        10 => &mut context.R10,
        11 => &mut context.R11,
        12 => &mut context.R12,
        13 => &mut context.R13,
        14 => &mut context.R14,
        15 => &mut context.R15,
        _ => return None,
    })
}

fn unwind_copy(context: CONTEXT, start: usize, words: &[u64], frames: &mut Vec<u64>) {
    let base = words.as_ptr() as u64;
    let copied = (words.len() * 8 - PAD) as u64;
    let end = start as u64 + copied;
    let into = |v: u64| if v >= start as u64 && v < end { v - start as u64 + base } else { v };
    let inside = |v: u64| v >= base && v + 8 <= base + copied;
    let mut aligned = Aligned(context);
    let context = &mut aligned.0;
    context.Rsp = into(context.Rsp);
    context.Rbp = into(context.Rbp);
    frames.push(context.Rip);
    while frames.len() < MAX_FRAMES {
        if !inside(context.Rsp) {
            break;
        }
        let mut image = 0u64;
        let entry = unsafe { RtlLookupFunctionEntry(context.Rip, &mut image, std::ptr::null_mut()) };
        if entry.is_null() {
            context.Rip = unsafe { (context.Rsp as *const u64).read() };
            context.Rsp += 8;
        } else {
            let info = image + u64::from(unsafe { (*entry).Anonymous.UnwindData });
            let frame_register = unsafe { ((info + 3) as *const u8).read() } & 0x0f;
            if frame_register != 0 {
                let Some(r) = register(context, frame_register) else { break };
                *r = into(*r);
                if !inside(*r) {
                    break;
                }
            }
            let (mut data, mut frame) = (std::ptr::null_mut(), 0u64);
            unsafe {
                RtlVirtualUnwind(UNW_FLAG_NHANDLER, image, context.Rip, entry, context, &mut data, &mut frame, std::ptr::null_mut())
            };
            context.Rbp = into(context.Rbp);
        }
        if context.Rip == 0 {
            break;
        }
        frames.push(context.Rip);
    }
}

pub fn function_start(pc: u64) -> Option<u64> {
    let mut image = 0u64;
    let entry = unsafe { RtlLookupFunctionEntry(pc, &mut image, std::ptr::null_mut()) };
    if entry.is_null() {
        return None;
    }
    Some(image + u64::from(unsafe { (*entry).BeginAddress }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_busy_threads_stack_is_read_many_times_without_fault() {
        fn churn(depth: u32, stop: &std::sync::atomic::AtomicBool) -> u64 {
            let mut local = [depth as u64; 32];
            if depth > 0 && !stop.load(std::sync::atomic::Ordering::Relaxed) {
                local[3] = churn(depth - 1, stop);
            }
            std::hint::black_box(&mut local);
            local.iter().sum()
        }
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let flag = stop.clone();
        let t = std::thread::spawn(move || {
            tx.send(unsafe { GetCurrentThreadId() }).unwrap();
            while !flag.load(std::sync::atomic::Ordering::Relaxed) {
                std::hint::black_box(churn(200, &flag));
            }
        });
        let id = rx.recv().unwrap();
        let mut seen = 0;
        for _ in 0..2000 {
            seen += usize::from(stack_of(id).len() >= 2);
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        t.join().unwrap();
        assert!(seen > 1000);
    }

    #[test]
    fn another_threads_stack_is_read_and_functions_are_found() {
        let (tx, rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let t = std::thread::spawn(move || {
            tx.send(unsafe { GetCurrentThreadId() }).unwrap();
            let _ = stop_rx.recv();
        });
        let id = rx.recv().unwrap();
        assert!(threads().contains(&id));
        let frames = stack_of(id);
        stop_tx.send(()).unwrap();
        t.join().unwrap();
        assert!(frames.len() >= 2);
        let here = another_threads_stack_is_read_and_functions_are_found as *const () as u64;
        assert!(function_start(here + 4).is_some_and(|s| s <= here + 4));
    }
}
