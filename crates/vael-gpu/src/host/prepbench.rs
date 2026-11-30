use super::*;
use crate::shadow::Shadow;
use std::sync::Arc;

const SUBMISSIONS: usize = 17;
const COPIES: usize = 12;
const COPY_LEN: usize = 32 << 20;
const LONG_RUNS: usize = 363;
const LONG_RUN: usize = 88 << 10;
const SENDING: usize = 12;
const SHORT_RUNS: usize = 8_288;
const DECLARED: usize = 419;
const DECLARED_LEN: usize = 1 << 20;

fn title_memory(len: usize) -> usize {
    use windows_sys::Win32::System::Memory as mem;
    unsafe { mem::VirtualAlloc(std::ptr::null(), len, mem::MEM_RESERVE | mem::MEM_COMMIT, mem::PAGE_READWRITE) as usize }
}

fn copies() -> Vec<Arc<Shadow>> {
    (0..COPIES)
        .map(|_| {
            let title = title_memory(COPY_LEN);
            assert_ne!(title, 0);
            crate::shadow::by_address(title as u64, COPY_LEN as u64).expect("a copy in the card's memory")
        })
        .collect()
}

fn fence_wait(host: &Host) {
    unsafe {
        let fence: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).expect("fence");
        host.queue.Signal(&fence, 1).expect("signal");
        fence.SetEventOnCompletion(1, HANDLE::default()).expect("wait");
    }
}

fn written(shadow: &Shadow, at: usize, len: usize, frame: usize) {
    let data = shadow.card_data() as *mut u32;
    for w in at / 4..(at + len) / 4 {
        unsafe { data.add(w).write((w as u32).wrapping_mul(2_654_435_761) ^ frame as u32) };
    }
    shadow.resend(at, at + len);
}

fn submission_shape(copies: &[Arc<Shadow>], frame: usize, s: usize) -> Vec<Declared> {
    let sends = s * SENDING / SUBMISSIONS != (s + 1) * SENDING / SUBMISSIONS;
    let per = if sends { LONG_RUNS / SENDING } else { 0 };
    for k in 0..per {
        let i = frame * 7 + s * per + k;
        let shadow = &copies[i % COPIES];
        let at = (i * 1_048_573) % (COPY_LEN - LONG_RUN) & !15;
        written(shadow, at, LONG_RUN, frame);
    }
    let shorts = if sends { SHORT_RUNS / SENDING } else { 0 };
    for k in 0..shorts {
        let i = frame * 13 + s * shorts + k;
        let shadow = &copies[(i / 97) % COPIES];
        let at = (i * 4_099 * 16) % (COPY_LEN - 64);
        written(shadow, at, 16, frame);
    }
    let mut declared: Vec<Declared> = Vec::new();
    let per = DECLARED / SUBMISSIONS;
    for k in 0..per {
        let i = s * per + k;
        let shadow = &copies[(i * 5) % COPIES];
        let (start, _) = shadow.span();
        let at = start as usize + (i * 3_145_721) % (COPY_LEN - DECLARED_LEN) / 16 * 16;
        let range = (at, at + DECLARED_LEN);
        match declared.iter_mut().find(|d| Arc::ptr_eq(&d.0, shadow)) {
            Some(d) => d.1.push(range),
            None => declared.push((shadow.clone(), vec![range])),
        }
    }
    declared
}

fn card_frame(host: &Host, copies: &[Arc<Shadow>], frame: usize) -> (f64, u64) {
    let made = MADE[4].load(Ordering::Relaxed);
    let mut spent = std::time::Duration::ZERO;
    let mut plans = Vec::new();
    for s in 0..SUBMISSIONS {
        let declared = submission_shape(copies, frame, s);
        let began = std::time::Instant::now();
        let plan = host.card_before(&declared, &crate::picked::Ranges::default(), relay(), 0, &mut |_| {});
        spent += began.elapsed();
        if let Some(plan) = plan {
            if let Some(check) = &plan.check {
                unsafe { host.queue.ExecuteCommandLists(&[Some(check.clone())]) };
            }
            plans.push(plan);
        }
    }
    fence_wait(host);
    for plan in plans {
        host.card_done(plan);
    }
    assert!(super::upq::ring_idle(), "every place in the up ring is given back with its plan");
    (spent.as_secs_f64() * 1000.0, MADE[4].load(Ordering::Relaxed) - made)
}

#[test]
#[ignore = "a bench of the submitting thread's preparing, run alone on the card"]
fn prep_bench_copies_in_the_card_memory() {
    let Some(host) = host() else {
        return;
    };
    assert!(crate::shadow::cards() && host.card_ready());
    assert!(relay() && send::own() && rehash_runs(), "the switches of run t23");
    crate::residency::press_for_tests(true);
    STARTED.fetch_add(2, Ordering::AcqRel);
    let copies = copies();
    for frame in 0..3 {
        card_frame(host, &copies, frame);
    }
    let frames = 20;
    let runs: Vec<(f64, u64)> = (3..3 + frames).map(|f| card_frame(host, &copies, f)).collect();
    let ms = runs.iter().map(|r| r.0).sum::<f64>() / frames as f64;
    let made = runs.iter().map(|r| r.1).sum::<u64>() as f64 / frames as f64;
    let ups = super::upq::STATS[0].load(Ordering::Relaxed);
    eprintln!(
        "prep bench, copies in the card's memory: {ms:.2} ms a frame of {SUBMISSIONS} submissions ({SENDING} of them sending {LONG_RUNS} runs of {} KiB and {SHORT_RUNS} runs of 16 bytes, {DECLARED} declared ranges over {COPIES} copies); {made:.1} buffers made a frame, {ups} sends on the up queue",
        LONG_RUN >> 10
    );
}

fn card_side(host: &Host, shadow: &Shadow) -> Vec<u8> {
    let (into, data) = host.shared_buffer(COPY_LEN as u64).expect("a buffer the CPU reads");
    let (allocator, list) = host.make_prelude().expect("a list");
    unsafe {
        allocator.Reset().expect("reset");
        list.Reset(&allocator, None).expect("reset");
        list.CopyBufferRegion(&into, 0, &shadow.buffer, 0, COPY_LEN as u64);
        list.Close().expect("close");
        host.queue.ExecuteCommandLists(&[Some(list.cast().expect("a list"))]);
    }
    fence_wait(host);
    unsafe { std::slice::from_raw_parts(data, COPY_LEN) }.to_vec()
}

#[test]
fn copies_in_the_card_memory_get_their_cpu_sides_bytes_through_the_up_ring() {
    let Some(host) = host() else {
        return;
    };
    if !(crate::shadow::cards() && host.card_ready() && send::own()) {
        return;
    }
    crate::residency::press_for_tests(true);
    STARTED.fetch_add(2, Ordering::AcqRel);
    let copies = copies();
    for shadow in &copies {
        unsafe { std::ptr::write_bytes(shadow.card_data().cast_mut(), 0, COPY_LEN) };
        shadow.resend(0, COPY_LEN);
    }
    let sends = super::upq::STATS[0].load(Ordering::Relaxed);
    for frame in 0..4 {
        card_frame(host, &copies, frame);
    }
    assert!(super::upq::STATS[0].load(Ordering::Relaxed) > sends, "the sends went up on the copy queue");
    STARTED.fetch_sub(2, Ordering::AcqRel);
    crate::residency::press_for_tests(false);
    for (i, shadow) in copies.iter().enumerate() {
        let card = card_side(host, shadow);
        let cpu = unsafe { std::slice::from_raw_parts(shadow.card_data(), COPY_LEN) };
        let differ: Vec<usize> = card.iter().zip(cpu).enumerate().filter(|(_, (a, b))| a != b).map(|(k, _)| k).collect();
        assert!(
            differ.is_empty(),
            "copy {i}: the card side differs from the CPU side at {} bytes, the first {:?} (card {:?}, cpu {:?}), the last {:?}; sends on the up queue {}, on the drawing queue {}",
            differ.len(),
            differ.first(),
            differ.first().map(|&k| card[k]),
            differ.first().map(|&k| cpu[k]),
            differ.last(),
            super::upq::STATS[0].load(Ordering::Relaxed),
            super::upq::STATS[3].load(Ordering::Relaxed)
        );
    }
}

#[test]
#[ignore = "a bench: run with and without VAEL_SHADOW_OLD=1"]
fn prep_bench_refreshes_of_a_frame() {
    use crate::watch::PAGE;
    use windows_sys::Win32::System::Memory as mem;
    assert!(crate::safecopy::on());
    let len = 256 << 20;
    let title = unsafe { mem::VirtualAlloc(std::ptr::null(), len, mem::MEM_RESERVE | mem::MEM_COMMIT | 0x20_0000, mem::PAGE_READWRITE) as usize };
    assert_ne!(title, 0);
    let words = title as *mut u32;
    for i in 0..len / 4 {
        unsafe { words.add(i).write((i as u32).wrapping_mul(2_654_435_761)) };
    }
    let mut held = vec![0u8; len];
    let shadow = Shadow::unbacked(title as u64, held.as_mut_ptr(), len as u64, true);
    let views: Vec<(usize, usize)> = (0..9060usize)
        .map(|i| {
            let at = (i * 7919 * 4096 + i * 1000) % (len - 128 * 1024);
            (title + at, 256 + (i * 2731) % (40 * 1024))
        })
        .collect();
    let frame = |n: usize| -> (f64, usize) {
        for k in 0..436usize {
            let page = (n * 31 + k * 97) % (len / PAGE);
            unsafe { words.add(page * PAGE / 4 + (k * 1024) % (PAGE / 4)).write(n as u32 ^ k as u32) };
        }
        let started = std::time::Instant::now();
        let bytes: usize = views.iter().map(|&(at, n)| shadow.update(at, n)).sum();
        (started.elapsed().as_secs_f64() * 1000.0, bytes)
    };
    frame(0);
    let runs: Vec<(f64, usize)> = (1..=10).map(frame).collect();
    let ms = runs.iter().map(|r| r.0).sum::<f64>() / runs.len() as f64;
    let mb = runs.iter().map(|r| r.1).sum::<usize>() as f64 / runs.len() as f64 / (1 << 20) as f64;
    eprintln!(
        "prep bench, refreshes (old {}): {} refreshes a frame, 436 pages written a frame: {ms:.2} ms and {mb:.2} MB copied a frame",
        crate::shadow::shadow_old(),
        views.len()
    );
    for &(at, n) in &views {
        assert!(held[at - title..at - title + n] == unsafe { std::slice::from_raw_parts(at as *const u8, n) }[..], "the copy holds what was asked");
    }
    unsafe { mem::VirtualFree(title as *mut _, 0, mem::MEM_RELEASE) };
}

#[test]
#[ignore = "a bench: run with and without VAEL_SHADOW_OLD=1, here and on da7277e"]
fn prep_bench_refreshes_at_series_s() {
    use windows_sys::Win32::System::Memory as mem;
    assert!(crate::safecopy::on());
    let alloc = |len: usize| unsafe { mem::VirtualAlloc(std::ptr::null(), len, mem::MEM_RESERVE | mem::MEM_COMMIT | 0x20_0000, mem::PAGE_READWRITE) as usize };
    let len = 256 << 20;
    let title = alloc(len);
    let tail_len = 0x141_2000;
    let tail = alloc(tail_len);
    assert!(title != 0 && tail != 0);
    for (at, n) in [(title, len), (tail, tail_len)] {
        let words = at as *mut u32;
        for i in 0..n / 4 {
            unsafe { words.add(i).write((i as u32).wrapping_mul(2_654_435_761)) };
        }
    }
    let mut held = vec![0u8; len];
    let mut tail_held = vec![0u8; tail_len];
    let shadow = Shadow::unbacked(title as u64, held.as_mut_ptr(), len as u64, true);
    let tail_shadow = Shadow::unbacked(tail as u64, tail_held.as_mut_ptr(), tail_len as u64, true);
    let views: Vec<(usize, usize)> = (0..9000usize)
        .map(|i| {
            let at = (i * 7919 * 4096 + i * 1000) % (len - 128 * 1024);
            (title + at, 256 + (i * 2731) % (40 * 1024))
        })
        .collect();
    let frame = |n: usize| -> (f64, usize) {
        let words = title as *mut u32;
        for k in 0..1382usize {
            let (at, _) = views[(n * 31 + k * 7) % views.len()];
            unsafe { words.add((at - title) / 4).write(n as u32 ^ k as u32) };
        }
        let tail_words = tail as *mut u32;
        for i in (0..tail_len / 4).step_by(4096 / 4) {
            unsafe { tail_words.add(i).write(n as u32 ^ i as u32) };
        }
        let started = std::time::Instant::now();
        let mut bytes: usize = views.iter().map(|&(at, n)| shadow.update(at, n)).sum();
        bytes += tail_shadow.update(tail, tail_len);
        bytes += tail_shadow.update(tail, tail_len);
        (started.elapsed().as_secs_f64() * 1000.0, bytes)
    };
    frame(0);
    let runs: Vec<(f64, usize)> = (1..=10).map(frame).collect();
    let ms = runs.iter().map(|r| r.0).sum::<f64>() / runs.len() as f64;
    let mb = runs.iter().map(|r| r.1).sum::<usize>() as f64 / runs.len() as f64 / (1 << 20) as f64;
    eprintln!(
        "prep bench, refreshes at Series S (old {}): 9000 refreshes and 1382 written a frame, a 20.1 MB copy whose reservation ends inside its last 64 KiB refreshed twice after all its pages were written: {ms:.2} ms and {mb:.2} MB copied a frame; the 20.1 MB copy watched: {}",
        crate::shadow::shadow_old(),
        !tail_shadow.unwatched()
    );
    for &(at, n) in &views {
        assert!(held[at - title..at - title + n] == unsafe { std::slice::from_raw_parts(at as *const u8, n) }[..], "the copy holds what was asked");
    }
    assert!(tail_held[..] == unsafe { std::slice::from_raw_parts(tail as *const u8, tail_len) }[..], "the 20.1 MB copy holds its title memory");
    unsafe { mem::VirtualFree(title as *mut _, 0, mem::MEM_RELEASE) };
    unsafe { mem::VirtualFree(tail as *mut _, 0, mem::MEM_RELEASE) };
}

const MB: usize = 1 << 20;

fn patterned(shadow: &Shadow, at: usize, len: usize, seed: u32) {
    let pattern: Vec<u8> = (0..MB).map(|i| ((i as u32).wrapping_mul(2_654_435_761) >> 13 ^ seed) as u8).collect();
    let data = shadow.card_data().cast_mut();
    let mut done = 0;
    while done < len {
        let n = (len - done).min(MB);
        unsafe { std::ptr::copy_nonoverlapping(pattern.as_ptr(), data.add(at + done), n) };
        done += n;
    }
    shadow.resend(at, at + len);
}

fn card_bytes(host: &Host, shadow: &Shadow, len: usize) -> Vec<u8> {
    let (into, data) = host.shared_buffer(len as u64).expect("a buffer the CPU reads");
    let (allocator, list) = host.make_prelude().expect("a list");
    unsafe {
        allocator.Reset().expect("reset");
        list.Reset(&allocator, None).expect("reset");
        list.CopyBufferRegion(&into, 0, &shadow.buffer, 0, len as u64);
        list.Close().expect("close");
        host.queue.ExecuteCommandLists(&[Some(list.cast().expect("a list"))]);
    }
    fence_wait(host);
    unsafe { std::slice::from_raw_parts(data, len) }.to_vec()
}

fn one_submission(host: &Host) -> f64 {
    let began = std::time::Instant::now();
    let plan = host.card_before(&[], &crate::picked::Ranges::default(), relay(), 0, &mut |_| {});
    let ms = began.elapsed().as_secs_f64() * 1000.0;
    if let Some(plan) = plan {
        if let Some(check) = &plan.check {
            unsafe { host.queue.ExecuteCommandLists(&[Some(check.clone())]) };
        }
        fence_wait(host);
        host.card_done(plan);
    }
    ms
}

#[test]
#[ignore = "a bench of one 380 MB send on the submitting thread, run alone on the card"]
fn hitch_bench_a_380_mb_send_up() {
    let Some(host) = host() else {
        return;
    };
    assert!(crate::shadow::cards() && host.card_ready() && send::own());
    let (a_len, b_len) = (160 * MB, 256 * MB);
    let a = {
        let title = title_memory(a_len);
        crate::shadow::by_address(title as u64, a_len as u64).expect("a copy in the card's memory")
    };
    let b = {
        let title = title_memory(b_len);
        crate::shadow::by_address(title as u64, b_len as u64).expect("a copy in the card's memory")
    };
    patterned(&a, 0, MB, 1);
    let warm = one_submission(host);
    std::thread::sleep(std::time::Duration::from_secs(3));
    STARTED.fetch_add(2, Ordering::AcqRel);
    let words = send::STATS[2].load(Ordering::Relaxed);
    let ups = [0, 1, 3].map(|i| super::upq::STATS[i].load(Ordering::Relaxed));
    let made = MADE[4].load(Ordering::Relaxed);
    let run = 128 * MB - 4096;
    patterned(&a, 0, run, 7);
    for k in 0..2000usize {
        patterned(&a, 130 * MB + k * 64, 16, k as u32);
    }
    patterned(&b, 0, 250 * MB, 9);
    let ms = one_submission(host);
    let ups = [0, 1, 3].map(|i| super::upq::STATS[i].load(Ordering::Relaxed)).iter().zip(ups).map(|(n, b)| n - b).collect::<Vec<_>>();
    let words = send::STATS[2].load(Ordering::Relaxed) - words;
    let made = MADE[4].load(Ordering::Relaxed) - made;
    STARTED.fetch_sub(2, Ordering::AcqRel);
    eprintln!(
        "hitch bench: one submission sending {:.1} MB: {ms:.2} ms on the submitting thread (warm-up {warm:.2}); {made} card buffers made in it; up queue {} sends, {:.1} MB, {} on the drawing queue; {words} words as pairs",
        (run + 2000 * 16 + 250 * MB) as f64 / MB as f64,
        ups[0],
        ups[1] as f64 / MB as f64,
        ups[2]
    );
    for (name, shadow, len) in [("a", &a, a_len), ("b", &b, b_len)] {
        let card = card_bytes(host, shadow, len);
        let cpu = unsafe { std::slice::from_raw_parts(shadow.card_data(), len) };
        if card != cpu {
            let first = card.iter().zip(cpu).position(|(x, y)| x != y);
            let last = card.iter().zip(cpu).rposition(|(x, y)| x != y);
            panic!("copy {name}: the card side differs from the CPU side, first at {first:?}, last at {last:?}");
        }
    }
    assert_eq!(words, 8000, "the short runs went as pairs");
}
