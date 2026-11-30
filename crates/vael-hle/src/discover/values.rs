use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::Log;
use super::evidence;
use super::mem::{self, Hit, Mem, Want};
use super::out::{Found, Out};
use super::rules;
use crate::scan::{Chain, Ty, Val, raw};

type R<T> = Result<T, String>;

fn sleep(s: f64) {
    std::thread::sleep(Duration::from_secs_f64(s.max(0.0)));
}

pub(crate) fn sample(m: &dyn Mem, at: &[u64], ty: Ty) -> Vec<Option<Val>> {
    let mut out = Vec::with_capacity(at.len());
    let mut page_at = u64::MAX;
    let mut page = vec![0u8; 4096];
    let mut ok = false;
    let n = ty.bytes();
    for &a in at {
        let p = a & !0xfff;
        if p != page_at {
            page_at = p;
            ok = m.read(p, &mut page);
        }
        let off = (a - p) as usize;
        if ok && off + n <= 4096 {
            out.push(Some(raw(ty, &page[off..off + n])));
        } else {
            out.push(m.value(a, ty));
        }
    }
    out
}

fn v3(v: Option<Val>) -> Option<[f64; 3]> {
    match v {
        Some(Val::V3(p)) if p.iter().all(|c| c.is_finite()) => Some(p),
        _ => None,
    }
}

fn num(v: Option<Val>) -> Option<f64> {
    match v {
        Some(Val::Num(n)) if n.is_finite() => Some(n),
        _ => None,
    }
}

fn snap(m: &dyn Mem, dir: &Path, log: &Log) -> R<PathBuf> {
    let path = dir.join("base.bin");
    let free = crate::game_dump::free_bytes(dir).unwrap_or(0);
    let last = std::fs::metadata(&path).map_or(0, |f| f.len());
    if !crate::game_dump::room_for_next(free + last, last) {
        return Err(format!("not enough free disk space for a baseline ({} GB free)", free >> 30));
    }
    let t = Instant::now();
    let bytes = mem::baseline(m, &path).map_err(|e| format!("baseline not written: {e}"))?;
    log.say(&format!("baseline written: {} MB in {:.1} s", bytes >> 20, t.elapsed().as_secs_f64()));
    Ok(path)
}

fn still_snap(m: &dyn Mem, dir: &Path, log: &Log) -> R<PathBuf> {
    show(log, "Stand still and leave the controller alone: memory is being read");
    let made = snap(m, dir, log);
    hide();
    made
}

fn diff(m: &dyn Mem, base: &Path, log: &Log, what: &str, wants: &[Want]) -> R<Vec<Vec<Hit>>> {
    let t = Instant::now();
    let found = mem::diff(m, base, wants).map_err(|e| format!("compare failed: {e}"))?;
    let counts: Vec<usize> = found.iter().map(Vec::len).collect();
    log.say(&format!("{what}: candidates {counts:?} in {:.1} s", t.elapsed().as_secs_f64()));
    Ok(found)
}

fn show(log: &Log, text: &str) {
    log.say(&format!("asking the player: {text}"));
    vael_gpu::modmenu::prompt(Some(text));
}

fn hide() {
    vael_gpu::modmenu::prompt(None);
}

fn ask(log: &Log, text: &str, secs: u64) {
    log.say(&format!("asking the player: {text}"));
    for left in (1..=secs).rev() {
        vael_gpu::modmenu::prompt(Some(&format!("{text} ({left} s left)")));
        sleep(1.0);
    }
    vael_gpu::modmenu::prompt(None);
}

fn offer(log: &Log, text: &str, secs: u64) -> bool {
    log.say(&format!("asking the player: {text}"));
    let end = Instant::now() + Duration::from_secs(secs);
    let mut down = false;
    let mut shown = u64::MAX;
    let taken = loop {
        let left = end.saturating_duration_since(Instant::now()).as_secs();
        if super::f9_pressed(&mut down) {
            break true;
        }
        if left == 0 {
            break false;
        }
        if left != shown {
            vael_gpu::modmenu::prompt(Some(&format!("{text} (skipped in {left} s)")));
            shown = left;
        }
        sleep(0.05);
    };
    vael_gpu::modmenu::prompt(None);
    log.say(if taken { "the player pressed F9" } else { "no F9 in time: step skipped" });
    taken
}

fn keep<T: Copy>(items: &[T], ok: impl Fn(usize) -> bool) -> Vec<T> {
    items.iter().enumerate().filter(|(i, _)| ok(*i)).map(|(_, x)| *x).collect()
}

fn addrs(h: &[Hit]) -> Vec<u64> {
    h.iter().map(|x| x.0).collect()
}

fn stable(m: &dyn Mem, at: &[u64], ty: Ty, times: usize, gap: f64, slack: f64) -> Vec<u64> {
    let first = sample(m, at, ty);
    let mut ok: Vec<bool> = first.iter().map(Option::is_some).collect();
    for _ in 1..times {
        sleep(gap);
        let now = sample(m, at, ty);
        for i in 0..at.len() {
            ok[i] &= match (first[i], now[i]) {
                (Some(a), Some(b)) => crate::scan::distance(a, b) <= slack,
                _ => false,
            };
        }
    }
    keep(at, |i| ok[i])
}

struct Walk {
    pos: Vec<u64>,
    vel: Vec<u64>,
}

fn nudge_ok(m: &dyn Mem, at: u64) -> bool {
    let Some(p) = v3(m.value(at, Ty::Vec3)) else { return false };
    if !m.put(at, Ty::Vec3, Val::V3([p[0], p[1], p[2] + 1.0])) {
        return false;
    }
    sleep(0.12);
    let ok = v3(m.value(at, Ty::Vec3)).is_some_and(|q| q[2] - p[2] > 0.5 && (q[0] - p[0]).abs() < 0.5 && (q[1] - p[1]).abs() < 0.5);
    sleep(0.9);
    ok
}

fn rises(m: &dyn Mem, all: &[u64], group: &[u64]) -> (usize, usize) {
    let before = sample(m, all, Ty::Vec3);
    for &a in group {
        if let Some(p) = v3(m.value(a, Ty::Vec3)) {
            m.put(a, Ty::Vec3, Val::V3([p[0], p[1], p[2] + 1.0]));
        }
    }
    sleep(0.15);
    let after = sample(m, all, Ty::Vec3);
    let mut others = 0;
    let mut rose = 0;
    for i in 0..all.len() {
        if group.contains(&all[i]) {
            continue;
        }
        others += 1;
        if matches!((v3(before[i]), v3(after[i])), (Some(a), Some(b)) if b[2] - a[2] > 0.5) {
            rose += 1;
        }
    }
    sleep(1.0);
    (rose, others)
}

pub(crate) fn drags(rose: usize, others: usize) -> bool {
    others > 0 && rose * 10 >= others * 3
}

fn authority(m: &dyn Mem, all: &[u64], log: &Log) -> Vec<u64> {
    if all.len() == 1 {
        return keep(all, |_| nudge_ok(m, all[0]));
    }
    let mut set = all.to_vec();
    while set.len() > 1 {
        let (a, b) = set.split_at(set.len() / 2);
        let (rose, others) = rises(m, all, a);
        set = if drags(rose, others) { a.to_vec() } else { b.to_vec() };
    }
    let one = set[0];
    let (rose, others) = rises(m, all, &[one]);
    log.say(&format!("position {one:#x}: writing it moved {rose} of {others} other copies"));
    if drags(rose, others) && nudge_ok(m, one) { vec![one] } else { Vec::new() }
}

fn walk_phase(m: &dyn Mem, dir: &Path, log: &Log) -> R<Walk> {
    for attempt in 1..=5 {
        ask(log, "Stand still on foot in an open street, away from walls", 4);
        let base = still_snap(m, dir, log)?;
        show(log, "Walk forward now and keep walking until this message goes");
        sleep(3.0);
        let found = diff(m, &base, log, "walk", &[Want { ty: Ty::Vec3, test: &rules::walked, cap: 4_000_000 }, Want { ty: Ty::Vec3, test: &rules::moving, cap: 4_000_000 }]);
        hide();
        let found = found?;
        let mut w = Walk { pos: addrs(&found[0]), vel: addrs(&found[1]) };
        for round in 0..2 {
            w = narrow_walk_with_direction(m, log, &w.pos, &w.vel);
            log.say(&format!("walk test {attempt}, round {}: {} positions, {} velocities track the walk", round + 1, w.pos.len(), w.vel.len()));
            if w.pos.is_empty() {
                break;
            }
        }
        ask(log, "Stand still", 3);
        let pos = if w.pos.is_empty() { Vec::new() } else { authority(m, &w.pos, log) };
        log.say(&format!("walk test {attempt}: {} positions move the player when written", pos.len()));
        if !pos.is_empty() {
            return Ok(Walk { pos, vel: w.vel });
        }
        if !super::WIDE.swap(true, std::sync::atomic::Ordering::AcqRel) {
            log.say("the next walk test looks at all of the process's writable memory");
        }
        ask(log, "Discovery needs you on foot in an open street, away from walls", 20);
    }
    Err("the player's position was not found: no place in memory moved as the player walked".into())
}

fn narrow_walk_with_direction(m: &dyn Mem, log: &Log, pos: &[u64], vel: &[u64]) -> Walk {
    ask(log, "Stop and stand still", 4);
    let s0 = sample(m, pos, Ty::Vec3);
    sleep(0.5);
    let s1 = sample(m, pos, Ty::Vec3);
    let vs = sample(m, vel, Ty::Vec3);
    show(log, "Walk forward now and keep walking until this message changes");
    sleep(2.5);
    let vw = sample(m, vel, Ty::Vec3);
    sleep(1.5);
    ask(log, "Stop and stand still", 3);
    let p1 = sample(m, pos, Ty::Vec3);
    show(log, "Now walk back the way you came (pull the stick towards you) until this message changes");
    sleep(4.0);
    ask(log, "Stop and stand still", 3);
    let p2 = sample(m, pos, Ty::Vec3);
    let mut dir = None;
    let kept: Vec<u64> = keep(pos, |i| match (v3(s0[i]), v3(s1[i]), v3(p1[i]), v3(p2[i])) {
        (Some(a), Some(b), Some(c), Some(d)) => rules::is_position_track(&[a, b], rules::sub(c, b), rules::sub(d, c)),
        _ => false,
    });
    if let Some(&a) = kept.first()
        && let Some(j) = pos.iter().position(|&x| x == a)
        && let (Some(b), Some(c)) = (v3(s1[j]), v3(p1[j]))
    {
        dir = Some(rules::sub(c, b));
    }
    let vel = match dir {
        Some(d) => keep(vel, |i| match (v3(vs[i]), v3(vw[i])) {
            (Some(a), Some(b)) => rules::is_velocity_track(a, b, d),
            _ => false,
        }),
        None => Vec::new(),
    };
    Walk { pos: kept, vel }
}

fn rise(m: &dyn Mem, pos: u64, secs: f64, during: &mut dyn FnMut()) -> f64 {
    let Some(z0) = v3(m.value(pos, Ty::Vec3)).map(|p| p[2]) else { return 0.0 };
    let mut peak = z0;
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs_f64(secs) {
        during();
        if let Some(p) = v3(m.value(pos, Ty::Vec3)) {
            peak = peak.max(p[2]);
        }
        sleep(0.01);
    }
    peak - z0
}

fn jump_phase(m: &dyn Mem, pos: u64, vel: &[u64], log: &Log) -> Vec<u64> {
    if vel.is_empty() {
        return Vec::new();
    }
    ask(log, "Stand still on flat ground", 3);
    show(log, "Jump once now");
    let h0 = rise(m, pos, 4.0, &mut || {});
    hide();
    log.say(&format!("jump test: the player rose {h0:.2} m"));
    if h0 < 0.3 {
        return Vec::new();
    }
    let tries = vel.len().min(4);
    let mut good = Vec::new();
    for (k, &v) in vel.iter().take(tries).enumerate() {
        ask(log, "Stand still on flat ground", 3);
        show(log, &format!("Jump once more now (jump {} of {tries})", k + 1));
        let mut done = false;
        let h = rise(m, pos, 4.0, &mut || {
            if done {
                return;
            }
            if let Some(p) = v3(m.value(v, Ty::Vec3))
                && p[2] > 1.0
            {
                done = m.put(v, Ty::Vec3, Val::V3([p[0], p[1], p[2] * 3.0]));
            }
        });
        hide();
        log.say(&format!("super jump test at {v:#x}: {h:.2} m against {h0:.2} m"));
        if done && h >= (h0 * 1.8).max(1.0) {
            good.push(v);
        }
    }
    good
}

struct Clock {
    minute: Vec<u64>,
    hour: Vec<u64>,
}

fn clock_phase(m: &dyn Mem, minutes: &[u64], log: &Log) -> Option<Clock> {
    let mut seen: Vec<Vec<f64>> = vec![Vec::new(); minutes.len()];
    for _ in 0..25 {
        for (i, v) in sample(m, minutes, Ty::I32).into_iter().enumerate() {
            seen[i].push(num(v).unwrap_or(-1.0));
        }
        sleep(1.0);
    }
    let minute: Vec<u64> = keep(minutes, |i| rules::clock_steps(&seen[i]).is_some());
    log.say(&format!("clock: {} minute fields tick like a clock", minute.len()));
    let mut near: BTreeSet<u64> = BTreeSet::new();
    for &a in &minute {
        for k in 1..=16u64 {
            near.insert(a + 4 * k);
            near.insert(a.saturating_sub(4 * k));
        }
    }
    let near: Vec<u64> = near.into_iter().collect();
    let hours: Vec<u64> = keep(&near, |i| num(m.value(near[i], Ty::I32)).is_some_and(|h| (0.0..=23.0).contains(&h)));
    let hours = stable(m, &hours, Ty::I32, 3, 0.5, 0.0);
    let mut ok_min = Vec::new();
    let mut ok_hour = Vec::new();
    for &mi in minute.iter().take(6) {
        for &h in hours.iter().filter(|&&h| h.abs_diff(mi) <= 64) {
            let Some(was) = num(m.value(h, Ty::I32)) else { continue };
            let want = (was + 5.0).rem_euclid(24.0);
            if !(m.put(h, Ty::I32, Val::Num(want)) && m.put(mi, Ty::I32, Val::Num(10.0))) {
                continue;
            }
            sleep(1.0);
            let hh = num(m.value(h, Ty::I32));
            let mm = num(m.value(mi, Ty::I32));
            let held = hh == Some(want) && mm.is_some_and(|x| (10.0..=13.0).contains(&x));
            m.put(h, Ty::I32, Val::Num(was));
            log.say(&format!("clock write test minute {mi:#x} hour {h:#x}: {}", if held { "held" } else { "did not hold" }));
            if held {
                if !ok_min.contains(&mi) {
                    ok_min.push(mi);
                }
                if !ok_hour.contains(&h) {
                    ok_hour.push(h);
                }
            }
        }
    }
    (!ok_min.is_empty() && !ok_hour.is_empty()).then_some(Clock { minute: ok_min, hour: ok_hour })
}

fn world_phase(m: &dyn Mem, dir: &Path, log: &Log) -> R<(Option<Clock>, Vec<u64>)> {
    let base = still_snap(m, dir, log)?;
    ask(log, "Leave the controller alone while the clock is read. If you hold a gun with ammunition, fire two or three shots first", 22);
    let found = diff(m, &base, log, "clock and ammo", &[Want { ty: Ty::I32, test: &rules::minute_moved, cap: 1_000_000 }, Want { ty: Ty::I32, test: &rules::shot, cap: 1_000_000 }])?;
    show(log, "Leave the controller alone: the clock is being watched for about 30 seconds");
    let clock = clock_phase(m, &addrs(&found[0]), log);
    hide();
    Ok((clock, addrs(&found[1])))
}

fn ammo_phase(m: &dyn Mem, shots: &[u64], log: &Log) -> Vec<u64> {
    if shots.is_empty() {
        log.say("ammo: no counter fell in the first test, step skipped");
        return Vec::new();
    }
    let idle = stable(m, shots, Ty::I32, 3, 1.0, 0.0);
    let before = sample(m, &idle, Ty::I32);
    ask(log, "Hold a gun with ammunition and fire one or two shots now, then stop", 8);
    let after = sample(m, &idle, Ty::I32);
    let fell: Vec<u64> = keep(&idle, |i| matches!((num(before[i]), num(after[i])), (Some(a), Some(b)) if b < a && a - b <= 100.0));
    log.say(&format!("ammo: {} counters fell when firing", fell.len()));
    let mut ok = Vec::new();
    for &a in fell.iter().take(4) {
        let Some(v) = num(m.value(a, Ty::I32)) else { continue };
        let set = v + 7.0;
        if !m.put(a, Ty::I32, Val::Num(set)) {
            continue;
        }
        sleep(0.5);
        let held = num(m.value(a, Ty::I32)) == Some(set);
        ask(log, "Fire one or two shots again, then stop", 6);
        let counted = num(m.value(a, Ty::I32)).is_some_and(|w| w < set && w >= set - 100.0);
        if held && counted {
            ok.push(a);
        }
    }
    ok
}

fn hurt_phase(m: &dyn Mem, dir: &Path, pos: &[u64], log: &Log) -> R<Option<(Vec<u64>, f64, Vec<u64>)>> {
    let base = still_snap(m, dir, log)?;
    for &p in pos {
        if let Some(v) = v3(m.value(p, Ty::Vec3)) {
            m.put(p, Ty::Vec3, Val::V3([v[0], v[1], v[2] + 6.0]));
        }
    }
    sleep(4.0);
    let mut found = diff(m, &base, log, "fall damage", &[Want { ty: Ty::F32, test: &rules::hurt, cap: 1_000_000 }])?;
    if found[0].is_empty() {
        ask(log, "Take a little damage now (a short fall or a punch), then stand still", 60);
        found = diff(m, &base, log, "damage", &[Want { ty: Ty::F32, test: &rules::hurt, cap: 1_000_000 }])?;
    }
    let old: HashMap<u64, f64> = found[0].iter().map(|h| (h.0, f64::from(f32::from_le_bytes(h.1[..4].try_into().unwrap_or([0; 4]))))).collect();
    let calm = stable(m, &addrs(&found[0]), Ty::F32, 3, 1.0, 2.0);
    let mut ok = Vec::new();
    let mut full = 0.0;
    for &a in calm.iter().take(32) {
        let o = old[&a];
        if !m.put(a, Ty::F32, Val::Num(o)) {
            continue;
        }
        sleep(1.0);
        if num(m.value(a, Ty::F32)).is_some_and(|v| v >= o - 0.5) {
            ok.push(a);
            full = o;
        }
    }
    if ok.is_empty() {
        return Ok(None);
    }
    let mut maxes = Vec::new();
    for &h in &ok {
        let lo = h.saturating_sub(0x200);
        let around: Vec<u64> = (0..0x100u64).map(|k| lo + 4 * k).filter(|&x| x != h).collect();
        for (i, v) in sample(m, &around, Ty::F32).into_iter().enumerate() {
            if num(v) == Some(full) {
                maxes.push(around[i]);
            }
        }
    }
    let maxes = stable(m, &maxes, Ty::F32, 2, 0.5, 0.0);
    log.say(&format!("health: {} fields heal when written, {} fields hold the full value {full}", ok.len(), maxes.len()));
    Ok(Some((ok, full, maxes)))
}

fn wanted_phase(m: &dyn Mem, dir: &Path, log: &Log) -> R<Vec<u64>> {
    ask(log, "If you have any wanted stars, lose them now, then stand still", 30);
    let base = still_snap(m, dir, log)?;
    ask(log, "Get a 1 or 2 star wanted level now (for example fire a gun near the police), then stand still", 120);
    let found = diff(m, &base, log, "wanted", &[Want { ty: Ty::I32, test: &rules::wanted, cap: 200_000 }])?;
    let calm = stable(m, &addrs(&found[0]), Ty::I32, 3, 1.0, 0.0);
    let mut ok = Vec::new();
    for &a in calm.iter().take(16) {
        if !m.put(a, Ty::I32, Val::Num(0.0)) {
            continue;
        }
        sleep(2.0);
        if num(m.value(a, Ty::I32)) == Some(0.0) {
            ok.push(a);
        }
    }
    log.say(&format!("wanted: {} fields clear the stars when written", ok.len()));
    Ok(ok)
}

fn waypoint_phase(m: &dyn Mem, dir: &Path, pos: &[u64], log: &Log) -> R<(Vec<u64>, bool)> {
    let base = still_snap(m, dir, log)?;
    ask(log, "Open the map, put a waypoint far away, close the map and stand still", 90);
    let found = diff(m, &base, log, "waypoint", &[Want { ty: Ty::Vec3, test: &rules::waypoint, cap: 1_000_000 }])?;
    let here = v3(m.value(pos[0], Ty::Vec3)).unwrap_or([0.0; 3]);
    let far: Vec<u64> = stable(m, &addrs(&found[0]), Ty::Vec3, 3, 1.0, 0.0)
        .into_iter()
        .filter(|&a| v3(m.value(a, Ty::Vec3)).is_some_and(|w| rules::len(rules::sub(w, here)) > 50.0))
        .collect();
    let first = sample(m, &far, Ty::Vec3);
    ask(log, "Open the map again, move the waypoint somewhere else far away, close the map", 60);
    let now = sample(m, &far, Ty::Vec3);
    let moved: Vec<u64> = keep(&far, |i| matches!((v3(first[i]), v3(now[i])), (Some(a), Some(b)) if rules::place(b) && rules::len(rules::sub(b, a)) > 50.0));
    log.say(&format!("waypoint: {} places followed the waypoint both times", moved.len()));
    let Some(&w) = moved.first() else { return Ok((moved, false)) };
    let Some(target) = v3(m.value(w, Ty::Vec3)) else { return Ok((moved, false)) };
    let Some(start) = v3(m.value(pos[0], Ty::Vec3)) else { return Ok((moved, false)) };
    let z = if target[2].abs() > 1.0 { target[2] + 1.0 } else { start[2] };
    for &p in pos {
        m.put(p, Ty::Vec3, Val::V3([target[0], target[1], z]));
    }
    sleep(2.0);
    let went = v3(m.value(pos[0], Ty::Vec3)).is_some_and(|p| ((p[0] - target[0]).powi(2) + (p[1] - target[1]).powi(2)).sqrt() < 10.0);
    log.say(&format!("teleport test: {}", if went { "the player stayed at the waypoint" } else { "the player did not stay" }));
    for &p in pos {
        m.put(p, Ty::Vec3, Val::V3(start));
    }
    sleep(3.0);
    Ok((moved, went))
}

fn vehicle_phase(m: &dyn Mem, dir: &Path, log: &Log) -> R<Vec<(u64, f64)>> {
    ask(log, "Get in a car and stop", 60);
    let base = still_snap(m, dir, log)?;
    ask(log, "Drive into a wall two or three times, then stop and stay in the car", 60);
    let found = diff(m, &base, log, "vehicle damage", &[Want { ty: Ty::F32, test: &rules::damaged, cap: 1_000_000 }])?;
    let calm = stable(m, &addrs(&found[0]), Ty::F32, 3, 1.0, 0.0);
    let old: HashMap<u64, f64> = found[0].iter().map(|h| (h.0, f64::from(f32::from_le_bytes(h.1[..4].try_into().unwrap_or([0; 4]))))).collect();
    let mut ok = Vec::new();
    for &a in calm.iter().take(32) {
        let o = old[&a];
        if !m.put(a, Ty::F32, Val::Num(o)) {
            continue;
        }
        sleep(1.0);
        if num(m.value(a, Ty::F32)).is_some_and(|v| v >= o - 0.5) {
            ok.push((a, o));
        }
    }
    log.say(&format!("vehicle: {} health fields repair when written", ok.len()));
    Ok(ok)
}

fn weather_hashes(m: &dyn Mem, log: &Log) -> Vec<(String, u64)> {
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let words: Vec<&str> = rules::WEATHER_NAMES.iter().flat_map(|(_, a)| a.iter().copied()).collect();
    m.each(&mut |_, data| {
        for (i, &b) in data.iter().enumerate() {
            if !b.is_ascii_alphabetic() || (i > 0 && data[i - 1] != 0) {
                continue;
            }
            for w in &words {
                if !seen.contains(w) && rules::whole_word(data, i, w.as_bytes()) {
                    seen.insert(w);
                }
            }
        }
    });
    let mut out = Vec::new();
    for (menu, aliases) in rules::WEATHER_NAMES {
        if let Some(a) = aliases.iter().find(|a| seen.contains(*a)) {
            out.push((format!("weather.{menu}"), u64::from(rules::joaat(a))));
        }
    }
    log.say(&format!("weather: names found in memory: {seen:?}"));
    out
}

fn weather_now(m: &dyn Mem, hashes: &[(String, u64)]) -> Vec<(u64, u32)> {
    let set: BTreeSet<u32> = hashes.iter().map(|h| h.1 as u32).collect();
    let main = m.main();
    let mut out = Vec::new();
    m.each(&mut |addr, data| {
        if addr >= main.0 && addr < main.0 + main.1 {
            return;
        }
        let mut off = (addr.next_multiple_of(4) - addr) as usize;
        while off + 4 <= data.len() && out.len() < 20_000 {
            let v = u32::from_le_bytes(data[off..off + 4].try_into().unwrap_or([0; 4]));
            if set.contains(&v) {
                out.push((addr + off as u64, v));
            }
            off += 4;
        }
    });
    out
}

pub(crate) fn weather_changed(start: &[(u64, u32)], end: &[(u64, u32)]) -> Vec<u64> {
    let start: HashMap<u64, u32> = start.iter().copied().collect();
    end.iter().filter(|(a, v)| start.get(a).is_some_and(|s| s != v)).map(|(a, _)| *a).collect()
}

fn speed(m: &dyn Mem, pos: u64) -> Option<f64> {
    let a = v3(m.value(pos, Ty::Vec3))?;
    sleep(2.0);
    let b = v3(m.value(pos, Ty::Vec3))?;
    Some(rules::len(rules::sub(b, a)) / 2.0)
}

fn run_speed_phase(m: &dyn Mem, pos: u64, log: &Log) -> Vec<u64> {
    let window: Vec<u64> = (0..0x1000u64).map(|k| pos.saturating_sub(0x2000) + 4 * k).collect();
    let mut cands: BTreeSet<u64> = BTreeSet::new();
    for (i, v) in sample(m, &window, Ty::F32).into_iter().enumerate() {
        if num(v) == Some(1.0) {
            cands.insert(window[i]);
        }
    }
    let blocks = m.blocks();
    let main = m.main();
    let inside = |p: u64| (p < main.0 || p >= main.0 + main.1) && blocks.iter().any(|&(a, l)| p >= a && p + 0x2000 <= a + l);
    for k in (0..0x4000u64).step_by(8) {
        let Some(p) = m.read_u64((pos.saturating_sub(0x2000) & !7) + k) else { continue };
        if !inside(p) || p & 7 != 0 {
            continue;
        }
        let around: Vec<u64> = (0..0x800u64).map(|j| p + 4 * j).collect();
        for (i, v) in sample(m, &around, Ty::F32).into_iter().enumerate() {
            if num(v) == Some(1.0) {
                cands.insert(around[i]);
            }
        }
        if cands.len() > 6000 {
            break;
        }
    }
    let cands: Vec<u64> = cands.into_iter().collect();
    show(log, "Sprint in a straight line now and keep sprinting, turning only when you must, until this message goes");
    sleep(2.0);
    let base: Vec<f64> = (0..2).filter_map(|_| speed(m, pos)).collect();
    if base.len() < 2 || base.iter().any(|b| *b < 0.5) {
        hide();
        log.say("run speed: the player did not run, test skipped");
        return Vec::new();
    }
    let d0 = (base[0] + base[1]) / 2.0;
    log.say(&format!("run speed: {} candidates, sprint {d0:.2} m/s", cands.len()));
    let set = |group: &[u64], v: f64| {
        for &a in group {
            m.put(a, Ty::F32, Val::Num(v));
        }
    };
    let faster = |group: &[u64]| -> bool {
        set(group, 1.45);
        let s = speed(m, pos);
        set(group, 1.0);
        s.is_some_and(|s| s > d0 * 1.2)
    };
    let mut found = Vec::new();
    for chunk in cands.chunks(512) {
        if !faster(chunk) {
            continue;
        }
        let mut g = chunk.to_vec();
        while g.len() > 1 {
            let (a, b) = g.split_at(g.len() / 2);
            g = if faster(a) { a.to_vec() } else if faster(b) { b.to_vec() } else { Vec::new() };
        }
        if let Some(&a) = g.first()
            && faster(&[a])
        {
            found.push(a);
            break;
        }
    }
    hide();
    log.say(&format!("run speed: {} fields make the player faster", found.len()));
    found
}

fn dispatch_site(m: &dyn Mem, dir: &Path, log: &Log) -> Option<u64> {
    evidence::flush();
    let text = std::fs::read_to_string(dir.join("samples.tsv")).unwrap_or_default();
    let stacks: Vec<Vec<evidence::Frame>> = text.lines().filter_map(|l| l.split('\t').nth(2).map(evidence::parse_frames)).collect();
    let main = m.main();
    let Some(site) = evidence::dispatch_sites(&stacks).into_iter().find(|s| s.callees >= 20) else {
        log.say(&format!("native trace: no call site with 20 or more callees in {} samples", stacks.len()));
        return None;
    };
    let ret = main.0 + site.ret;
    let mut code = [0u8; 7];
    if !m.read(ret - 7, &mut code) {
        log.say("native trace: the call site's code is not readable");
        return None;
    }
    let Some(back) = evidence::call_before(&code) else {
        log.say(&format!("native trace: no indirect call ends at main+{:#x}", site.ret));
        return None;
    };
    let at = ret - 7 + back as u64;
    log.say(&format!("native trace: call at main+{:#x} ({} callees, {} hits)", at - main.0, site.callees, site.hits));
    Some(at)
}

pub(crate) fn native_row(call: &[u64], main: (u64, u64)) -> (u64, String) {
    let to = if call[1] >= main.0 && call[1] < main.0 + main.1 { call[1] - main.0 } else { call[1] };
    let words: Vec<String> = call[2..].iter().map(|w| format!("{w:#x}")).collect();
    (to, format!("{}\t{to:#x}\t{}", call[0], words.join("\t")))
}

fn native_trace(m: &dyn Mem, at: u64, log: &Log, rows: &'static str, summary: &'static str) -> HashMap<u64, usize> {
    let main = m.main();
    let calls = evidence::trace_calls(at, Duration::from_secs(15));
    let mut by: HashMap<u64, usize> = HashMap::new();
    for c in &calls {
        let (to, row) = native_row(c, main);
        *by.entry(to).or_insert(0) += 1;
        evidence::line(rows, format_args!("{row}"));
    }
    let mut counts: Vec<(u64, usize)> = by.iter().map(|(to, n)| (*to, *n)).collect();
    counts.sort_by_key(|r| (std::cmp::Reverse(r.1), r.0));
    for (to, n) in &counts {
        evidence::line(summary, format_args!("{to:#x}\t{n}"));
    }
    evidence::flush();
    log.say(&format!("native trace: {} calls to {} different functions in 15 s ({rows})", calls.len(), counts.len()));
    by
}

pub(crate) fn new_callees(before: &HashMap<u64, usize>, after: &HashMap<u64, usize>) -> Vec<(u64, usize)> {
    let mut out: Vec<(u64, usize)> = after.iter().filter(|(to, _)| !before.contains_key(to)).map(|(to, n)| (*to, *n)).collect();
    out.sort_by_key(|r| (std::cmp::Reverse(r.1), r.0));
    out
}

pub(crate) fn chain_all(m: &dyn Mem, log: &Log, wanted: &[(String, Ty, u64, Option<f64>)]) -> Vec<Found> {
    if wanted.is_empty() {
        return Vec::new();
    }
    let targets: Vec<u64> = wanted.iter().map(|w| w.2).collect();
    let t = Instant::now();
    let s = mem::chains(m, &targets, 4);
    log.say(&format!("pointer chains: {} found for {} fields in {:.1} s", s.found.len(), targets.len(), t.elapsed().as_secs_f64()));
    let main = m.main().0;
    let mut tries: Vec<Vec<Chain>> = (0..wanted.len()).map(|i| s.best(i, 8)).collect();
    for _ in 0..10 {
        for (i, list) in tries.iter_mut().enumerate() {
            list.retain(|c| c.resolve(main, &mut |a| m.read_u64(a)) == Some(wanted[i].2));
        }
        sleep(0.5);
    }
    let mut out = Vec::new();
    for (i, list) in tries.into_iter().enumerate() {
        let w = &wanted[i];
        match list.into_iter().next() {
            Some(chain) => out.push(Found { name: w.0.clone(), ty: w.1, chain, max: w.3 }),
            None => log.say(&format!("{} at {:#x}: no pointer chain held", w.0, w.2)),
        }
    }
    out
}

fn save(out: &Out, dir: &Path, log: &Log) {
    let path = dir.join("fields.txt");
    match out.save(&path) {
        Ok(()) => {
            log.say(&format!("fields.txt written: {} fields, verified {:?}", out.fields.len(), out.verified));
            let live = vael_gpu::modmenu::use_fields(&path);
            log.say(if live { "the menu now reads this fields.txt" } else { "the menu could not read this fields.txt" });
        }
        Err(e) => log.say(&format!("fields.txt not written: {e}")),
    }
}

pub(crate) fn changed_pairs(old: &[(u64, u32)], now: &[Option<u32>]) -> Vec<((u32, u32), Vec<u64>)> {
    let mut by: HashMap<(u32, u32), Vec<u64>> = HashMap::new();
    for (i, &(at, was)) in old.iter().enumerate() {
        if let Some(Some(is)) = now.get(i)
            && *is != was
        {
            by.entry((was, *is)).or_default().push(at);
        }
    }
    let mut out: Vec<((u32, u32), Vec<u64>)> = by.into_iter().collect();
    out.sort_by_key(|(pair, at)| (std::cmp::Reverse(at.len()), *pair));
    out
}

fn model_step(m: &dyn Mem, dir: &Path, log: &Log, out: &mut Out) -> R<()> {
    if !offer(log, "Player model discovery: stand still on foot as your usual character, then press F9", 180) {
        out.notes.push("player model: discovery step skipped".into());
        return Ok(());
    }
    let base = still_snap(m, dir, log)?;
    if !offer(log, "Now switch character or change outfit in the game, come back on foot, stand still, then press F9", 300) {
        out.notes.push("player model: no character or outfit change was made".into());
        return Ok(());
    }
    let found = diff(m, &base, log, "player model", &[Want { ty: Ty::U32, test: &rules::model_changed, cap: 400_000 }])?;
    let calm = stable(m, &addrs(&found[0]), Ty::U32, 3, 1.0, 0.0);
    let was: HashMap<u64, u32> = found[0].iter().map(|h| (h.0, rules::u32_of(&h.1[..4]))).collect();
    let old: Vec<(u64, u32)> = calm.iter().map(|a| (*a, was[a])).collect();
    let now: Vec<Option<u32>> = sample(m, &calm, Ty::U32).into_iter().map(|v| num(v).map(|n| n as u32)).collect();
    let pairs = changed_pairs(&old, &now);
    for ((a, b), at) in pairs.iter().take(200) {
        evidence::line("model-change.tsv", format_args!("{a:#x}\t{b:#x}\t{}\t{:#x}", at.len(), at[0]));
    }
    evidence::flush();
    let Some(((a, b), at)) = pairs.first().filter(|(_, at)| at.len() >= 2) else {
        log.say(&format!("player model: {} steady fields changed, none of them in two or more places", calm.len()));
        out.notes.push("player model: no value changed in two or more places with the character or outfit change".into());
        return Ok(());
    };
    log.say(&format!("player model: {} fields went from {a:#x} to {b:#x}; {} different changes in all", at.len(), pairs.len()));
    out.values.push(("model.seen.before".into(), u64::from(*a)));
    out.values.push(("model.seen.after".into(), u64::from(*b)));
    show(log, "Switch character or change outfit once more now: the game code that does it is being watched for 30 seconds");
    let hits = evidence::writers(at[0], 4, Duration::from_secs(30));
    hide();
    let mut by: HashMap<(u32, u64), usize> = HashMap::new();
    for &(t, pc) in &hits {
        *by.entry((t, pc)).or_insert(0) += 1;
    }
    for ((t, pc), n) in &by {
        evidence::line("model-writers.tsv", format_args!("{t}\t{}\t{n}", vael_loader::locate(*pc as usize)));
    }
    evidence::flush();
    log.say(&format!("player model: {} writes from {} places in the game's code while it changed again", hits.len(), by.len()));
    out.notes.push(format!("player model: evidence only, {} fields changed {a:#x} to {b:#x}, {} writer sites in model-writers.tsv; the menu row needs a natives table", at.len(), by.len()));
    Ok(())
}

fn cars_step(m: &dyn Mem, dir: &Path, log: &Log, out: &mut Out) {
    if !offer(log, "Spawn car discovery: stand on foot where no vehicles are in sight, then press F9", 300) {
        out.notes.push("spawn car: discovery step skipped".into());
        return;
    }
    let site = dispatch_site(m, dir, log);
    show(log, "Stay where no vehicles are in sight for about 20 seconds");
    let quiet = evidence::census(m);
    let quiet_calls = site.map(|at| native_trace(m, at, log, "natives-quiet.tsv", "natives-quiet-summary.tsv")).unwrap_or_default();
    hide();
    if !offer(log, "Now go to a busy road and wait until traffic drives past you, then press F9", 300) {
        out.notes.push("spawn car: no traffic was watched".into());
        return;
    }
    show(log, "Keep watching the traffic for about 20 seconds");
    let busy_calls = site.map(|at| native_trace(m, at, log, "natives-traffic.tsv", "natives-traffic-summary.tsv")).unwrap_or_default();
    let busy = evidence::census(m);
    hide();
    let change = evidence::census_change(&quiet, &busy);
    for (v, d, n) in change.iter().take(200) {
        evidence::line("census-cars.tsv", format_args!("main+{v:#x}\t{d:+}\t{n}"));
    }
    let only = new_callees(&quiet_calls, &busy_calls);
    for (to, n) in &only {
        evidence::line("natives-cars.tsv", format_args!("{to:#x}\t{n}"));
    }
    evidence::flush();
    log.say(&format!("spawn car: {} kinds of object changed their count with traffic; {} functions were called only with traffic", change.len(), only.len()));
    out.notes.push(format!("spawn car: evidence only, {} object kinds in census-cars.tsv, {} callees in natives-cars.tsv; the menu rows need a natives table", change.len(), only.len()));
}

pub(crate) fn near_height(m: &dyn Mem, z: f64, slack: f64, cap: usize) -> (Vec<u64>, bool) {
    let mut out = Vec::new();
    let mut full = false;
    m.each(&mut |addr, data| {
        let mut off = (addr.next_multiple_of(4) - addr) as usize;
        while off + 4 <= data.len() {
            if out.len() >= cap {
                full = true;
                return;
            }
            let v = f64::from(f32::from_le_bytes(data[off..off + 4].try_into().unwrap_or([0; 4])));
            if v.is_finite() && (v - z).abs() <= slack {
                out.push(addr + off as u64);
            }
            off += 4;
        }
    });
    (out, full)
}

pub(crate) fn floats(samples: &[[f64; 3]]) -> Option<f64> {
    let first = samples.first()?;
    let still = samples.iter().all(|p| (p[2] - first[2]).abs() <= 0.6 && (p[0] - first[0]).abs() <= 1.5 && (p[1] - first[1]).abs() <= 1.5);
    (samples.len() >= 3 && still).then(|| samples.iter().map(|p| p[2]).sum::<f64>() / samples.len() as f64)
}

fn floating(m: &dyn Mem, pos: u64) -> Option<f64> {
    let mut seen = Vec::new();
    for _ in 0..4 {
        seen.push(v3(m.value(pos, Ty::Vec3))?);
        sleep(0.5);
    }
    floats(&seen)
}

pub(crate) fn lifted(before: [f64; 3], after: [f64; 3]) -> bool {
    after[2] - before[2] > 0.8 && (after[0] - before[0]).abs() < 3.0 && (after[1] - before[1]).abs() < 3.0
}

fn lifts(m: &dyn Mem, pos: u64, at: u64) -> bool {
    let Some(was) = num(m.value(at, Ty::F32)) else { return false };
    let Some(before) = v3(m.value(pos, Ty::Vec3)) else { return false };
    if !m.put(at, Ty::F32, Val::Num(was + 2.0)) {
        return false;
    }
    sleep(3.0);
    let held = num(m.value(at, Ty::F32)).is_some_and(|v| (v - (was + 2.0)).abs() < 0.01);
    let rose = v3(m.value(pos, Ty::Vec3)).is_some_and(|after| lifted(before, after));
    m.put(at, Ty::F32, Val::Num(was));
    sleep(3.0);
    held && rose
}

const WATER_TESTS: usize = 16;

fn water_step(m: &dyn Mem, log: &Log, pos: u64, out: &mut Out) -> Vec<u64> {
    if !offer(log, "Water level discovery: swim out into open water, float still, then press F9", 300) {
        out.notes.push("water level: discovery step skipped".into());
        return Vec::new();
    }
    show(log, "Keep floating still");
    let Some(z) = floating(m, pos) else {
        hide();
        out.notes.push("water level: the player was not floating still".into());
        return Vec::new();
    };
    let (near, full) = near_height(m, z, 1.5, 2_000_000);
    let mut calm = stable(m, &near, Ty::F32, 3, 1.0, 0.0);
    let first = sample(m, &calm, Ty::F32);
    hide();
    log.say(&format!("water: the player floats at height {z:.2}; {} steady fields hold a height within 1.5 m of it{}", calm.len(), if full { " (the search stopped at its limit)" } else { "" }));
    for (i, a) in calm.iter().enumerate().take(5000) {
        evidence::line("water-near.tsv", format_args!("{a:#x}\t{}", num(first[i]).unwrap_or(f64::NAN)));
    }
    evidence::flush();
    let mut moved = false;
    if !full && calm.len() > WATER_TESTS && offer(log, "Now go to a shoreline and stand at the water's edge, then press F9", 300) {
        let second = sample(m, &calm, Ty::F32);
        calm = keep(&calm, |i| first[i].is_some() && first[i] == second[i]);
        moved = true;
        log.say(&format!("water: {} fields kept their height at the shoreline", calm.len()));
    }
    if full || calm.is_empty() || calm.len() > WATER_TESTS {
        out.notes.push(format!("water level: {} steady fields sit near the floating height {z:.2}, not one to {WATER_TESTS}; none was written, see water-near.tsv", calm.len()));
        return Vec::new();
    }
    if moved && !offer(log, "Last water step: swim back out, float still, then press F9; the water may rise under you for a moment", 300) {
        out.notes.push(format!("water level: {} fields left to test, the write test was skipped", calm.len()));
        return Vec::new();
    }
    show(log, "Keep floating still: the water may rise under you for a moment");
    let ok: Vec<u64> = calm.iter().copied().filter(|&a| lifts(m, pos, a)).collect();
    hide();
    log.say(&format!("water: {} of {} fields lifted the floating player when raised", ok.len(), calm.len()));
    if ok.is_empty() {
        out.notes.push(format!("water level: none of {} fields lifted the floating player", calm.len()));
    }
    ok
}

type Wanted = Vec<(String, Ty, u64, Option<f64>)>;

pub(crate) fn discover(m: &dyn Mem, dir: &Path, log: &Log) -> R<()> {
    let census0 = evidence::census(m);
    evidence::write_census("start", &census0);
    let mut out = Out::default();
    let hashes = weather_hashes(m, log);
    let weather_start = weather_now(m, &hashes);
    out.values.extend(hashes.iter().cloned());
    let mut shots = Vec::new();
    match world_phase(m, dir, log) {
        Ok((clock, fell)) => {
            shots = fell;
            if let Some(c) = clock {
                let mut wanted: Wanted = c.minute.into_iter().map(|a| ("clock_minute".to_owned(), Ty::I32, a, None)).collect();
                wanted.extend(c.hour.into_iter().map(|a| ("clock_hour".to_owned(), Ty::I32, a, None)));
                out.fields.extend(chain_all(m, log, &wanted));
                out.verify(&["time_of_day", "freeze_time"], &["clock_hour", "clock_minute"]);
            }
        }
        Err(e) => log.say(&format!("clock test stopped: {e}")),
    }
    save(&out, dir, log);
    let mut wanted: Wanted = Vec::new();
    let mut keys: Vec<(Vec<&str>, Vec<&str>)> = Vec::new();
    let mut player = None;
    let mut in_car = false;
    let phases = (|| -> R<()> {
        let walk = walk_phase(m, dir, log)?;
        player = Some(walk.pos[0]);
        for &p in &walk.pos {
            wanted.push(("player_position".into(), Ty::Vec3, p, None));
        }
        show(log, "Walk forward now and keep walking until this message goes");
        sleep(1.5);
        let hits = evidence::writers(walk.pos[0], 4, Duration::from_millis(1500));
        hide();
        let main = m.main();
        let mut by: HashMap<(u32, u64), usize> = HashMap::new();
        for &(t, pc) in &hits {
            *by.entry((t, pc)).or_insert(0) += 1;
        }
        for ((t, pc), n) in &by {
            evidence::line("writers.tsv", format_args!("{t}\t{}\t{n}", vael_loader::locate(*pc as usize)));
        }
        let writer = evidence::busiest(&hits, main);
        let inputs = evidence::input_thread_counts();
        let safe = evidence::safe_point(writer, &inputs);
        log.say(&format!("the player is moved by thread {writer:?}; pad readers {inputs:?}; safe point {safe:?}"));
        if let Some(t) = safe {
            vael_gpu::modmenu::set_safe_thread(t);
            out.notes.push(format!("safe point: the thread that moves the player reads the pad ({} reads)", inputs.get(&t).copied().unwrap_or(0)));
        }
        if let Some(at) = dispatch_site(m, dir, log) {
            native_trace(m, at, log, "natives.tsv", "natives-summary.tsv");
        }
        let vel = jump_phase(m, walk.pos[0], &walk.vel, log);
        if !vel.is_empty() {
            for v in vel {
                wanted.push(("player_velocity".into(), Ty::Vec3, v, None));
            }
            keys.push((vec!["super_jump"], vec!["player_velocity"]));
        }
        let ammo = ammo_phase(m, &shots, log);
        if ammo.is_empty() {
            out.notes.push("ammo: not found; hold a gun with ammunition and fire when discovery asks".into());
        }
        for a in ammo {
            wanted.push(("ammo".into(), Ty::I32, a, None));
            keys.push((vec!["infinite_ammo"], vec!["ammo"]));
        }
        if let Some((health, full, maxes)) = hurt_phase(m, dir, &walk.pos, log)? {
            for a in health {
                wanted.push(("health".into(), Ty::F32, a, None));
            }
            for a in maxes.into_iter().take(2) {
                wanted.push(("health_max".into(), Ty::F32, a, None));
            }
            out.notes.push(format!("health was {full} before the damage"));
            keys.push((vec!["heal", "invincible"], vec!["health", "health_max"]));
        }
        let stars = wanted_phase(m, dir, log)?;
        for a in stars {
            wanted.push(("wanted_level".into(), Ty::I32, a, None));
            keys.push((vec!["clear_wanted", "never_wanted"], vec!["wanted_level"]));
        }
        let (points, went) = waypoint_phase(m, dir, &walk.pos, log)?;
        for a in points.into_iter().take(2) {
            wanted.push(("waypoint_position".into(), Ty::Vec3, a, None));
        }
        if went {
            keys.push((vec!["teleport_waypoint"], vec!["player_position", "waypoint_position"]));
        }
        in_car = true;
        for (a, full) in vehicle_phase(m, dir, log)? {
            wanted.push(("vehicle_health".into(), Ty::F32, a, Some(full)));
            keys.push((vec!["repair_vehicle", "vehicle_god"], vec!["vehicle_health"]));
        }
        let census1 = evidence::census(m);
        evidence::write_census("after-vehicle", &census1);
        for (v, d, n) in evidence::census_change(&census0, &census1).into_iter().take(200) {
            evidence::line("census-change.tsv", format_args!("main+{v:#x}\t{d:+}\t{n}"));
        }
        Ok(())
    })();
    if let Err(e) = &phases {
        log.say(&format!("discovery stopped early: {e}; what was found so far is kept"));
    }
    let mut weather = weather_changed(&weather_start, &weather_now(m, &hashes));
    log.say(&format!("weather: {} of {} menu names hashed; {} fields changed between two weathers so far", hashes.len(), rules::WEATHER_NAMES.len(), weather.len()));
    for &a in weather.iter().take(2) {
        wanted.push(("weather_now".into(), Ty::U32, a, None));
        keys.push((vec!["weather"], vec!["weather_now"]));
    }
    out.fields.extend(chain_all(m, log, &wanted));
    for (k, n) in &keys {
        out.verify(k, n);
    }
    save(&out, dir, log);
    evidence::flush();
    if in_car {
        ask(log, "Get out of the car and stand still on foot", 20);
    }
    if let Some(pos) = player {
        if offer(log, "Run speed discovery: go on foot to an open area where you can sprint for about a minute, then press F9", 120) {
            let fast = run_speed_phase(m, pos, log);
            if !fast.is_empty() {
                let more: Wanted = fast.iter().map(|&a| ("run_speed_multiplier".to_owned(), Ty::F32, a, None)).collect();
                out.fields.extend(chain_all(m, log, &more));
                out.verify(&["run_speed"], &["run_speed_multiplier"]);
            }
        } else {
            out.notes.push("run speed: discovery step skipped".into());
        }
    }
    if let Err(e) = model_step(m, dir, log, &mut out) {
        log.say(&format!("player model step stopped: {e}"));
    }
    cars_step(m, dir, log, &mut out);
    if let Some(pos) = player {
        let water: Wanted = water_step(m, log, pos, &mut out).into_iter().take(2).map(|a| ("water_height".to_owned(), Ty::F32, a, None)).collect();
        if !water.is_empty() {
            out.fields.extend(chain_all(m, log, &water));
            out.verify(&["water_level"], &["water_height"]);
        }
    } else {
        out.notes.push("water level: needs the player's position, which was not found".into());
    }
    if weather.is_empty() {
        weather = weather_changed(&weather_start, &weather_now(m, &hashes));
        log.say(&format!("weather: {} fields changed between two weathers by the end of the run", weather.len()));
        let late: Wanted = weather.iter().take(2).map(|&a| ("weather_now".to_owned(), Ty::U32, a, None)).collect();
        if !late.is_empty() {
            out.fields.extend(chain_all(m, log, &late));
            out.verify(&["weather"], &["weather_now"]);
        }
    }
    if !out.has("weather_now") {
        out.notes.push("weather: the weather did not change during the run, so its field is not known; run discovery again in a new folder across a change of weather".into());
    }
    save(&out, dir, log);
    evidence::flush();
    phases
}

pub(crate) fn find_safe_thread(m: &dyn Mem, chain: &Chain) -> Option<u32> {
    let main = m.main();
    let at = chain.resolve(main.0, &mut |a| m.read_u64(a))?;
    let hits = evidence::writers(at, 4, Duration::from_millis(1500));
    evidence::safe_point(evidence::busiest(&hits, main), &evidence::input_thread_counts())
}

pub(crate) fn check(m: &dyn Mem, o: &Out, key: &str) -> Result<(), String> {
    let needs: &[&str] = match key {
        "heal" | "invincible" => &["health", "health_max"],
        "clear_wanted" | "never_wanted" => &["wanted_level"],
        "super_jump" => &["player_velocity"],
        "run_speed" => &["run_speed_multiplier"],
        "repair_vehicle" | "vehicle_god" => &["vehicle_health"],
        "teleport_waypoint" => &["player_position", "waypoint_position"],
        "time_of_day" | "freeze_time" => &["clock_hour", "clock_minute"],
        "weather" => &["weather_now"],
        "infinite_ammo" => &["ammo"],
        "water_level" => &["water_height"],
        _ => return Err("no check for it".into()),
    };
    let main = m.main().0;
    for n in needs {
        let mut any = false;
        for f in o.fields.iter().filter(|f| f.name == *n) {
            let at = f.chain.resolve(main, &mut |a| m.read_u64(a)).ok_or_else(|| format!("{n}: chain {} does not resolve", f.chain.text()))?;
            m.value(at, f.ty).ok_or_else(|| format!("{n}: not readable"))?;
            any = true;
        }
        if !any {
            return Err(format!("{n}: missing"));
        }
    }
    Ok(())
}

pub(crate) fn confirm(m: &dyn Mem, dir: &Path, log: &Log) -> R<()> {
    let text = std::fs::read_to_string(dir.join("fields.txt")).map_err(|e| e.to_string())?;
    let o = Out::read(&text);
    let main = m.main().0;
    let mut lines = Vec::new();
    let pos: Vec<u64> = o.fields.iter().filter(|f| f.name == "player_position").filter_map(|f| f.chain.resolve(main, &mut |a| m.read_u64(a))).collect();
    let nudged = pos.first().is_some_and(|&p| nudge_ok(m, p));
    lines.push(format!("player_position {}", if nudged { "ok: a nudge moved the player" } else { "failed: a nudge did not move the player" }));
    for key in &o.verified {
        let mut r = check(m, &o, key);
        if r.is_err() && (key == "repair_vehicle" || key == "vehicle_god") {
            lines.push(format!("{key} not judged: the player is not in a car (press F9 from inside a car to judge it)"));
            continue;
        }
        if r.is_ok() && key == "teleport_waypoint" && !nudged {
            r = Err("the position does not move the player".into());
        }
        if r.is_ok() && (key == "time_of_day" || key == "freeze_time") {
            r = clock_holds(m, &o).then_some(()).ok_or_else(|| "a clock write did not hold".to_owned());
        }
        let ok = r.is_ok();
        vael_gpu::modmenu::set_confirmed(key, ok);
        lines.push(format!("{key} {}", match r {
            Ok(()) => "ok".to_owned(),
            Err(e) => format!("failed: {e}"),
        }));
    }
    if super::calls_wanted(&text)
        && let Some(f) = o.fields.iter().find(|f| f.name == "player_position")
    {
        match find_safe_thread(m, &f.chain) {
            Some(t) => {
                vael_gpu::modmenu::set_safe_thread(t);
                lines.push(format!("safe point ok: thread {t}"));
            }
            None => lines.push("safe point failed: the thread that moves the player does not read the pad".into()),
        }
    }
    for l in &lines {
        log.say(l);
    }
    std::fs::write(dir.join("confirm.txt"), lines.join("\n") + "\n").map_err(|e| e.to_string())
}

fn clock_holds(m: &dyn Mem, o: &Out) -> bool {
    let main = m.main().0;
    let at = |n: &str| o.fields.iter().find(|f| f.name == n).and_then(|f| f.chain.resolve(main, &mut |a| m.read_u64(a)));
    let (Some(h), Some(mi)) = (at("clock_hour"), at("clock_minute")) else { return false };
    let Some(was) = num(m.value(h, Ty::I32)) else { return false };
    let want = (was + 3.0).rem_euclid(24.0);
    if !m.put(h, Ty::I32, Val::Num(want)) || !m.put(mi, Ty::I32, Val::Num(20.0)) {
        return false;
    }
    sleep(1.0);
    let held = num(m.value(h, Ty::I32)) == Some(want) && num(m.value(mi, Ty::I32)).is_some_and(|x| (20.0..=23.0).contains(&x));
    m.put(h, Ty::I32, Val::Num(was));
    held
}

#[cfg(test)]
mod tests {
    use super::mem::fake::Fake;
    use super::*;

    #[test]
    fn the_real_position_drags_a_good_share_of_its_copies() {
        assert!(drags(3, 10));
        assert!(!drags(2, 10));
        assert!(!drags(0, 0));
        assert!(drags(1, 1));
    }

    #[test]
    fn samples_read_by_page_match_single_reads() {
        let heap = 0x20_0000u64;
        let mut h = vec![0u8; 0x3000];
        for i in 0..0x300 {
            h[i * 16..i * 16 + 4].copy_from_slice(&(i as f32).to_le_bytes());
        }
        let m = Fake::new((0x1000, 0x1000), vec![(heap, h)]);
        let at: Vec<u64> = (0..0x300u64).map(|i| heap + i * 16).chain([heap + 0x2ffe, 0x99]).collect();
        let s = sample(&m, &at, Ty::F32);
        for (i, &a) in at.iter().enumerate() {
            assert_eq!(s[i], m.value(a, Ty::F32), "{a:#x}");
        }
        assert_eq!(s[5], Some(Val::Num(5.0)));
        assert_eq!(s[s.len() - 1], None);
    }

    #[test]
    fn a_check_needs_every_field_to_resolve() {
        let main = (0x10_1000u64, 0x100u64);
        let obj = 0x80_8000u64;
        let mut image = vec![0u8; 0x100];
        image[0x10..0x18].copy_from_slice(&obj.to_le_bytes());
        let mut o = vec![0u8; 0x100];
        o[0x20..0x24].copy_from_slice(&3i32.to_le_bytes());
        let m = Fake::new(main, vec![(main.0, image), (obj, o)]);
        let out = Out::read("field wanted_level i32 main+0x10,0x20\nfield ammo i32 main+0x18,0x20\nfield water_height f32 main+0x10,0x24\nverified clear_wanted\n");
        assert_eq!(check(&m, &out, "clear_wanted"), Ok(()));
        assert_eq!(check(&m, &out, "water_level"), Ok(()));
        assert!(check(&m, &out, "infinite_ammo").is_err());
        assert!(check(&m, &out, "heal").is_err());
        assert!(check(&m, &out, "spawn.0").is_err());
    }

    #[test]
    fn a_native_trace_row_writes_every_address_with_0x() {
        let main = (0x7ff6_0000_0000u64, 0x800_0000u64);
        let (to, row) = native_row(&[5120, main.0 + 0x221_c1f0, 0x1c0, 0, 0xffff, 7], main);
        assert_eq!(to, 0x221_c1f0);
        assert_eq!(row, "5120\t0x221c1f0\t0x1c0\t0x0\t0xffff\t0x7");
        let (outside, row) = native_row(&[9, 0x7ffa_1234_5678, 1], main);
        assert_eq!(outside, 0x7ffa_1234_5678);
        assert_eq!(row, "9\t0x7ffa12345678\t0x1");
        assert!(row.split('\t').skip(1).all(|w| w.starts_with("0x") && u64::from_str_radix(&w[2..], 16).is_ok()));
    }

    #[test]
    fn callees_seen_only_with_traffic_are_listed_busiest_first() {
        let quiet: HashMap<u64, usize> = [(0x10, 50), (0x20, 3)].into_iter().collect();
        let busy: HashMap<u64, usize> = [(0x10, 60), (0x30, 2), (0x40, 9), (0x50, 2)].into_iter().collect();
        assert_eq!(new_callees(&quiet, &busy), vec![(0x40, 9), (0x30, 2), (0x50, 2)]);
        assert!(new_callees(&busy, &busy).is_empty());
    }

    #[test]
    fn a_model_change_is_the_same_two_values_in_several_places() {
        let old = [(0x100u64, 0xAAAA_0001u32), (0x200, 0xAAAA_0001), (0x300, 0x5555_0000), (0x400, 0xAAAA_0001), (0x500, 7)];
        let now = [Some(0xBBBB_0002u32), Some(0xBBBB_0002), Some(0x5555_0009), None, Some(7)];
        let pairs = changed_pairs(&old, &now);
        assert_eq!(pairs.len(), 2);
        assert_eq!(pairs[0], ((0xAAAA_0001, 0xBBBB_0002), vec![0x100, 0x200]));
        assert_eq!(pairs[1].1, vec![0x300]);
    }

    #[test]
    fn weather_fields_are_the_ones_that_went_from_one_weather_to_another() {
        let start = [(0x10u64, 1u32), (0x20, 2), (0x30, 3)];
        let end = [(0x10u64, 1u32), (0x20, 5), (0x40, 2)];
        assert_eq!(weather_changed(&start, &end), vec![0x20]);
        assert!(weather_changed(&start, &start).is_empty());
    }

    #[test]
    fn water_candidates_sit_near_the_floating_height_and_the_search_has_a_limit() {
        let heap = 0x30_0000u64;
        let mut h = vec![0u8; 0x2000];
        for (i, v) in [0.4f32, 1.9, -1.2, 2.2, f32::NAN, 400.0].iter().enumerate() {
            h[0x100 + i * 4..0x104 + i * 4].copy_from_slice(&v.to_le_bytes());
        }
        let main = (0x1000u64, 0x1000u64);
        let m = Fake::new(main, vec![(main.0, vec![0u8; 0x1000]), (heap, h)]);
        let (near, full) = near_height(&m, 0.5, 1.5, 1_000_000);
        assert!(!full);
        assert!(near.contains(&(heap + 0x100)));
        assert!(near.contains(&(heap + 0x104)));
        assert!(!near.contains(&(heap + 0x108)));
        assert!(!near.contains(&(heap + 0x10c)));
        assert!(!near.contains(&(heap + 0x110)));
        assert!(!near.contains(&(heap + 0x114)));
        assert!(near.len() > 1000);
        let (few, full) = near_height(&m, 0.5, 1.5, 64);
        assert!(full);
        assert_eq!(few.len(), 64);
        let (high, full) = near_height(&m, 400.5, 1.5, 64);
        assert_eq!((high, full), (vec![heap + 0x114], false));
    }

    #[test]
    fn floating_is_holding_one_height_and_a_lift_is_a_rise_in_place() {
        assert_eq!(floats(&[[5.0, 6.0, 0.2], [5.1, 6.0, 0.4], [5.0, 6.2, 0.3]]).map(|z| (z * 100.0).round()), Some(30.0));
        assert_eq!(floats(&[[5.0, 6.0, 0.2], [5.1, 6.0, 1.4], [5.0, 6.2, 0.3]]), None);
        assert_eq!(floats(&[[5.0, 6.0, 0.2], [9.0, 6.0, 0.2], [5.0, 6.2, 0.3]]), None);
        assert_eq!(floats(&[[5.0, 6.0, 0.2], [5.0, 6.0, 0.2]]), None);
        assert!(lifted([5.0, 6.0, 0.2], [5.3, 6.1, 1.9]));
        assert!(!lifted([5.0, 6.0, 0.2], [5.3, 6.1, 0.6]));
        assert!(!lifted([5.0, 6.0, 0.2], [25.0, 6.1, 1.9]));
    }

    #[test]
    fn discovery_never_touches_the_pad() {
        let source = include_str!("values.rs");
        for word in [["pad", "::"].concat(), ["Pre", "ss"].concat(), ["inj", "ect"].concat(), ["VAEL", "_PAD"].concat()] {
            assert!(!source.contains(&word), "{word}");
        }
    }
}
