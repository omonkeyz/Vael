use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const A: u32 = 0x4;
pub const B: u32 = 0x8;
pub const X: u32 = 0x10;
pub const Y: u32 = 0x20;
const MENU: u32 = 0x1;
const VIEW: u32 = 0x2;
const LEFT: u32 = 0x100;
const RB: u32 = 0x800;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Press {
    pub buttons: u32,
    pub lt: f32,
    pub rt: f32,
    pub lx: f32,
    pub ly: f32,
    pub rx: f32,
    pub ry: f32,
}

impl Press {
    pub const NONE: Press = Press { buttons: 0, lt: 0.0, rt: 0.0, lx: 0.0, ly: 0.0, rx: 0.0, ry: 0.0 };

    pub fn stick(lx: f32, ly: f32) -> Press {
        Press { lx, ly, ..Press::NONE }
    }

    pub fn button(b: u32) -> Press {
        Press { buttons: b, ..Press::NONE }
    }

    pub fn allowed(&self) -> bool {
        let chord = self.buttons & RB != 0 && self.buttons & LEFT != 0;
        let system = self.buttons & (MENU | VIEW) != 0;
        let range = [self.lx, self.ly, self.rx, self.ry].iter().all(|v| (-1.0..=1.0).contains(v)) && [self.lt, self.rt].iter().all(|v| (0.0..=1.0).contains(v));
        !chord && !system && range
    }

    pub fn allowed_in_menu(&self) -> bool {
        Press { buttons: self.buttons & !MENU, ..*self }.allowed()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Step {
    pub press: Press,
    pub hold: Duration,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    steps: Vec<Step>,
}

impl Plan {
    pub fn new() -> Plan {
        Plan::default()
    }

    pub fn hold(mut self, press: Press, secs: f64) -> Plan {
        self.steps.push(Step { press, hold: Duration::from_secs_f64(secs.max(0.0)) });
        self
    }

    #[cfg(test)]
    pub fn rest(self, secs: f64) -> Plan {
        self.hold(Press::NONE, secs)
    }

    pub fn total(&self) -> Duration {
        self.steps.iter().map(|s| s.hold).sum()
    }

    pub fn at(&self, t: Duration) -> Option<Press> {
        let mut end = Duration::ZERO;
        for s in &self.steps {
            end += s.hold;
            if t < end {
                return Some(s.press);
            }
        }
        None
    }

    pub fn allowed(&self) -> bool {
        self.steps.iter().all(|s| s.press.allowed())
    }
}

static NOW: Mutex<Option<Press>> = Mutex::new(None);

pub fn inject(press: Option<Press>) -> bool {
    let press = press.filter(|p| *p != Press::NONE);
    if press.is_some_and(|p| !p.allowed()) {
        return false;
    }
    *NOW.lock().unwrap_or_else(|e| e.into_inner()) = press;
    true
}

fn inject_menu(press: Option<Press>) {
    let press = press.filter(|p| *p != Press::NONE && p.allowed_in_menu());
    *NOW.lock().unwrap_or_else(|e| e.into_inner()) = press;
}

fn play_menu_until(plan: &Plan, done: fn() -> bool) -> bool {
    let start = Instant::now();
    loop {
        if done() {
            inject_menu(None);
            return true;
        }
        let Some(p) = plan.at(start.elapsed()) else { break };
        inject_menu(Some(p));
        std::thread::sleep(Duration::from_millis(8));
    }
    inject_menu(None);
    false
}

pub fn injected() -> Option<Press> {
    *NOW.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn play(plan: &Plan, mut each: impl FnMut(Duration)) {
    if !plan.allowed() {
        tracing::warn!("discover: a pad plan with a forbidden press was not played");
        return;
    }
    let start = Instant::now();
    let end = plan.total();
    loop {
        let t = start.elapsed();
        if t >= end {
            break;
        }
        let Some(p) = plan.at(t) else { break };
        inject(Some(p));
        each(t);
        std::thread::sleep(Duration::from_millis(8));
    }
    inject(None);
}

pub fn parse_plan(text: &str) -> Option<Plan> {
    parse_steps(text, false)
}

pub fn parse_menu_plan(text: &str) -> Option<Plan> {
    parse_steps(text, true)
}

fn parse_steps(text: &str, menu: bool) -> Option<Plan> {
    let mut plan = Plan::new();
    for part in text.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        let (name, secs) = part.split_once(':')?;
        let secs: f64 = secs.trim().parse().ok().filter(|v: &f64| v.is_finite() && *v >= 0.0)?;
        let press = match name.trim().to_ascii_lowercase().as_str() {
            "rest" => Press::NONE,
            "a" => Press::button(A),
            "b" => Press::button(B),
            "x" => Press::button(X),
            "y" => Press::button(Y),
            "start" if menu => Press::button(MENU),
            "up" => Press::stick(0.0, 1.0),
            "down" => Press::stick(0.0, -1.0),
            "left" => Press::stick(-1.0, 0.0),
            "right" => Press::stick(1.0, 0.0),
            "lookleft" => Press { rx: -1.0, ..Press::NONE },
            "lookright" => Press { rx: 1.0, ..Press::NONE },
            _ => return None,
        };
        plan = plan.hold(press, secs);
    }
    let fine = if menu { plan.steps.iter().all(|s| s.press.allowed_in_menu()) } else { plan.allowed() };
    (plan.total() > Duration::ZERO && fine).then_some(plan)
}

fn watch_file(path: std::path::PathBuf) {
    let mut seen: Option<std::time::SystemTime> = None;
    loop {
        std::thread::sleep(Duration::from_millis(250));
        let Ok(when) = std::fs::metadata(&path).and_then(|m| m.modified()) else { continue };
        if seen == Some(when) {
            continue;
        }
        seen = Some(when);
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        let Some(plan) = parse_menu_plan(text.trim()) else {
            tracing::warn!(plan = text.trim(), "pad file: not understood, not played");
            continue;
        };
        tracing::info!(plan = text.trim(), "pad file: playing");
        let start = Instant::now();
        while let Some(p) = plan.at(start.elapsed()) {
            inject_menu(Some(p));
            std::thread::sleep(Duration::from_millis(8));
        }
        inject_menu(None);
        tracing::info!("pad file: played");
    }
}

pub fn start_plan() {
    if let Some(path) = std::env::var_os("VAEL_PAD_FILE") {
        let path = std::path::PathBuf::from(path);
        if let Err(e) = std::thread::Builder::new().name("vael-pad-file".into()).spawn(move || watch_file(path)) {
            tracing::warn!(error = %e, "pad file: thread not started");
        }
    }
    let menu = std::env::var("VAEL_PAD_MENU").ok();
    let after = std::env::var("VAEL_PAD_PLAN").ok();
    if menu.is_none() && after.is_none() {
        return;
    }
    let menu = match menu.as_deref().map(|t| (t, parse_menu_plan(t))) {
        Some((t, None)) => {
            tracing::warn!(plan = t, "pad menu plan: not understood, not played");
            return;
        }
        Some((_, Some(p))) => Some(p),
        None => None,
    };
    let after = match after.as_deref().map(|t| (t, parse_plan(t))) {
        Some((t, None)) => {
            tracing::warn!(plan = t, "pad plan: not understood, not played");
            return;
        }
        Some((_, Some(p))) => Some(p),
        None => None,
    };
    let times = std::env::var("VAEL_PAD_PLAN_TIMES").ok().and_then(|t| t.parse::<u32>().ok()).unwrap_or(1).max(1);
    let made = std::thread::Builder::new().name("vael-pad-plan".into()).spawn(move || {
        if let Some(menu) = menu {
            let begun = Instant::now();
            let mut rounds = 0u32;
            while !play_menu_until(&menu, vael_gpu::world_seen) {
                rounds += 1;
                if begun.elapsed() > Duration::from_secs(900) {
                    tracing::warn!(rounds, "pad menu plan: no world after 15 minutes, stopped");
                    return;
                }
            }
            tracing::info!(rounds, secs = begun.elapsed().as_secs(), "pad menu plan: the world is drawn, menu presses stopped");
        }
        if let Some(plan) = after {
            for n in 0..times {
                tracing::info!(round = n + 1, of = times, "pad plan: playing");
                play(&plan, |_| {});
            }
            tracing::info!("pad plan: finished");
        }
    });
    if let Err(e) = made {
        tracing::warn!(error = %e, "pad plan: thread not started");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_plays_its_steps_in_order_then_ends() {
        let walk = Press::stick(0.0, 1.0);
        let p = Plan::new().rest(1.0).hold(walk, 2.0).hold(Press::button(X), 0.2);
        assert_eq!(p.total(), Duration::from_millis(3200));
        assert_eq!(p.at(Duration::from_millis(500)), Some(Press::NONE));
        assert_eq!(p.at(Duration::from_millis(1000)), Some(walk));
        assert_eq!(p.at(Duration::from_millis(2999)), Some(walk));
        assert_eq!(p.at(Duration::from_millis(3100)), Some(Press::button(X)));
        assert_eq!(p.at(Duration::from_millis(3200)), None);
    }

    #[test]
    fn the_menu_chord_and_system_buttons_are_never_pressed() {
        assert!(!Press::button(RB | LEFT).allowed());
        assert!(!Press::button(MENU).allowed());
        assert!(!Press::button(VIEW).allowed());
        assert!(Press::button(RB).allowed());
        assert!(!Press::stick(0.0, 1.5).allowed());
        assert!(!Plan::new().rest(1.0).hold(Press::button(RB | LEFT), 0.1).allowed());
        assert!(!inject(Some(Press::button(RB | LEFT))));
        assert_eq!(injected(), None);
        assert!(inject(Some(Press::button(A))));
        assert_eq!(injected(), Some(Press::button(A)));
        assert!(inject(Some(Press::NONE)));
        assert_eq!(injected(), None);
    }

    #[test]
    fn a_plan_is_read_from_its_text() {
        let p = parse_plan("rest:2, a:0.2, down:0.1").unwrap();
        assert_eq!(p.total(), Duration::from_millis(2300));
        assert_eq!(p.at(Duration::from_millis(2100)), Some(Press::button(A)));
        assert_eq!(p.at(Duration::from_millis(2250)), Some(Press::stick(0.0, -1.0)));
        assert_eq!(parse_plan("lookright:1").unwrap().at(Duration::ZERO), Some(Press { rx: 1.0, ..Press::NONE }));
        assert!(parse_plan("menu:1").is_none());
        assert!(parse_plan("start:1").is_none());
        assert_eq!(parse_menu_plan("start:1").unwrap().at(Duration::ZERO), Some(Press::button(MENU)));
        assert!(!Press::button(VIEW).allowed_in_menu());
        assert!(!Press::button(RB | LEFT).allowed_in_menu());
        assert!(parse_plan("a:-1").is_none());
        assert!(parse_plan("").is_none());
    }
}
