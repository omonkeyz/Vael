use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

pub(crate) mod calls;
pub(crate) mod fields;
pub(crate) mod game;
pub(crate) mod layout;
pub(crate) mod natives;
pub(crate) mod pages;
pub(crate) mod steps;

use game::{Command, Feature, Lack};
use pages::{Item, Kind, PageId, Setting, Target, page};

pub const PAD_A: u32 = 0x4;
pub const PAD_B: u32 = 0x8;
pub const PAD_UP: u32 = 0x40;
pub const PAD_DOWN: u32 = 0x80;
pub const PAD_LEFT: u32 = 0x100;
pub const PAD_RIGHT: u32 = 0x200;
pub const PAD_RB: u32 = 0x800;
pub const PAD_NAV: u32 = PAD_A | PAD_B | PAD_UP | PAD_DOWN | PAD_LEFT | PAD_RIGHT;

const ORDER: [u32; 6] = [PAD_UP, PAD_DOWN, PAD_LEFT, PAD_RIGHT, PAD_A, PAD_B];
const REPEAT_AFTER: Duration = Duration::from_millis(380);
const REPEAT_EVERY: Duration = Duration::from_millis(90);
pub(crate) const VISIBLE_ROWS: usize = 12;

pub use calls::{drain_calls, set_safe_thread};
pub use fields::{set_title_image, use_fields, write_title};
pub use game::set_confirmed;

static BANNER: Mutex<Option<String>> = Mutex::new(None);

pub fn prompt(text: Option<&str>) {
    *BANNER.lock().unwrap_or_else(|e| e.into_inner()) = text.map(str::to_owned);
    lock(shared()).changed = true;
}

pub(crate) fn banner(menu: &Menu) -> Option<View> {
    let text = BANNER.lock().unwrap_or_else(|e| e.into_inner()).clone()?;
    Some(View {
        title: "Mod Discovery".into(),
        caption: text,
        position: (0, 0),
        rows: Vec::new(),
        more_above: false,
        more_below: false,
        note: None,
        side: menu.choice(Target::Layer(Setting::Side)),
        size: menu.choice(Target::Layer(Setting::Size)),
        colour: menu.choice(Target::Layer(Setting::Colour)),
    })
}

static SNAPSHOTS: AtomicBool = AtomicBool::new(false);
static SNAPSHOT_ASKED: AtomicBool = AtomicBool::new(false);

pub fn enable_snapshots() {
    SNAPSHOTS.store(true, Ordering::Release);
}

pub(crate) fn snapshots_enabled() -> bool {
    SNAPSHOTS.load(Ordering::Acquire)
}

pub fn take_snapshot_request() -> bool {
    SNAPSHOT_ASKED.swap(false, Ordering::AcqRel)
}

pub fn tell(text: &str) {
    let mut menu = lock(shared());
    menu.say(text, Instant::now());
    menu.changed = true;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LayerCommand {
    FpsLine(bool),
    StatsPanel(bool),
}

pub(crate) struct Menu {
    pub(crate) open: bool,
    stack: Vec<(PageId, usize)>,
    toggles: HashMap<Target, bool>,
    choices: HashMap<Target, usize>,
    note: Option<(String, Instant)>,
    layer: Vec<LayerCommand>,
    available: fn(Feature) -> bool,
    lack: fn(Feature) -> Option<Lack>,
    pub(crate) changed: bool,
}

impl Default for Menu {
    fn default() -> Self {
        Menu::new()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Right {
    None,
    Arrow,
    Check(bool),
    Value(String),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Row {
    pub(crate) label: String,
    pub(crate) right: Right,
    pub(crate) selected: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct View {
    pub(crate) title: String,
    pub(crate) caption: String,
    pub(crate) position: (usize, usize),
    pub(crate) rows: Vec<Row>,
    pub(crate) more_above: bool,
    pub(crate) more_below: bool,
    pub(crate) note: Option<String>,
    pub(crate) side: usize,
    pub(crate) size: usize,
    pub(crate) colour: usize,
}

impl Menu {
    pub(crate) fn new() -> Menu {
        let mut choices = HashMap::new();
        choices.insert(Target::Layer(Setting::Size), 1);
        Menu {
            open: false,
            stack: vec![(PageId::Main, 0)],
            toggles: HashMap::new(),
            choices,
            note: None,
            layer: Vec::new(),
            available: game::available,
            lack: game::lack,
            changed: true,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_available(available: fn(Feature) -> bool) -> Menu {
        Menu { available, lack: |f| game::lack_of(f, false), ..Menu::new() }
    }

    fn works(&self, target: Target) -> bool {
        match target {
            Target::Game(f) => (self.available)(f),
            Target::Layer(s) => pages::layer_works(s),
        }
    }

    fn lack(&self, target: Target) -> Option<Lack> {
        match target {
            Target::Game(f) if !(self.available)(f) => (self.lack)(f),
            _ => None,
        }
    }

    fn refused(&mut self, target: Target, now: Instant) -> bool {
        if self.works(target) {
            return false;
        }
        if let Some(lack) = self.lack(target) {
            self.say(lack.text(), now);
        }
        true
    }

    fn shown(&self, item: &Item) -> bool {
        match item.kind {
            Kind::Sub(next) => !self.items(next).is_empty(),
            Kind::Toggle(t) | Kind::Choice(t, _) | Kind::Action(t) => self.works(t) || self.lack(t).is_some(),
        }
    }

    pub(crate) fn items(&self, id: PageId) -> Vec<Item> {
        page(id).items.iter().copied().filter(|item| self.shown(item)).collect()
    }

    fn settle(&mut self) {
        while self.stack.len() > 1 && self.items(self.page()).is_empty() {
            self.stack.pop();
        }
    }

    pub(crate) fn page(&self) -> PageId {
        self.stack.last().map_or(PageId::Main, |s| s.0)
    }

    pub(crate) fn cursor(&self) -> usize {
        self.stack.last().map_or(0, |s| s.1)
    }

    pub(crate) fn toggle(&self, t: Target) -> bool {
        self.toggles.get(&t).copied().unwrap_or(false)
    }

    pub(crate) fn choice(&self, t: Target) -> usize {
        self.choices.get(&t).copied().unwrap_or(0)
    }

    pub(crate) fn sync_toggle(&mut self, t: Target, on: bool) {
        if self.toggle(t) != on {
            self.toggles.insert(t, on);
            self.changed = true;
        }
    }

    pub(crate) fn take_layer(&mut self) -> Vec<LayerCommand> {
        std::mem::take(&mut self.layer)
    }

    pub(crate) fn set_open(&mut self, open: bool) {
        if self.open != open {
            self.open = open;
            self.changed = true;
            if open {
                self.note = None;
            }
        }
    }

    fn say(&mut self, text: impl Into<String>, now: Instant) {
        self.note = Some((text.into(), now));
    }

    fn send(&mut self, command: Command, now: Instant) -> bool {
        let sent = game::submit(command);
        if !sent {
            self.say("That did not work", now);
        }
        sent
    }

    fn apply_layer(&mut self, setting: Setting, on: bool) {
        match setting {
            Setting::FpsLine => self.layer.push(LayerCommand::FpsLine(on)),
            Setting::StatsPanel => self.layer.push(LayerCommand::StatsPanel(on)),
            _ => {}
        }
    }

    pub(crate) fn press(&mut self, button: u32, now: Instant) {
        self.settle();
        let items = self.items(self.page());
        let n = items.len();
        self.changed = true;
        if n == 0 {
            if button == PAD_B {
                self.set_open(false);
            }
            return;
        }
        let at = self.cursor().min(n - 1);
        let item = items[at];
        match button {
            PAD_UP => self.set_cursor((at + n - 1) % n),
            PAD_DOWN => self.set_cursor((at + 1) % n),
            PAD_B => {
                if self.stack.len() > 1 {
                    self.stack.pop();
                } else {
                    self.set_open(false);
                }
            }
            PAD_RIGHT | PAD_A | PAD_LEFT => self.activate(item.kind, button, now),
            _ => {}
        }
    }

    fn set_cursor(&mut self, at: usize) {
        if let Some(top) = self.stack.last_mut() {
            top.1 = at;
        }
    }

    fn activate(&mut self, kind: Kind, button: u32, now: Instant) {
        match kind {
            Kind::Sub(next) if button != PAD_LEFT => self.stack.push((next, 0)),
            Kind::Toggle(t) if button != PAD_LEFT => {
                if self.refused(t, now) {
                    return;
                }
                let on = !self.toggle(t);
                let done = match t {
                    Target::Game(f) => self.send(Command::Set(f, on), now),
                    Target::Layer(s) => {
                        self.apply_layer(s, on);
                        true
                    }
                };
                if done {
                    self.toggles.insert(t, on);
                }
            }
            Kind::Choice(t, values) => {
                if self.refused(t, now) {
                    return;
                }
                let n = values.len();
                let now_at = self.choice(t);
                let next = if button == PAD_LEFT { (now_at + n - 1) % n } else { (now_at + 1) % n };
                let done = match t {
                    Target::Game(f) => self.send(Command::Pick(f, next), now),
                    Target::Layer(_) => true,
                };
                if done {
                    self.choices.insert(t, next);
                }
            }
            Kind::Action(t) if button == PAD_A => {
                if self.refused(t, now) {
                    return;
                }
                match t {
                    Target::Game(f) => {
                        if self.send(Command::Run(f), now) {
                            self.say("Done", now);
                        }
                    }
                    Target::Layer(Setting::Close) => self.set_open(false),
                    Target::Layer(Setting::Snapshot) => {
                        SNAPSHOT_ASKED.store(true, Ordering::Release);
                        self.say("Snapshot asked for: keep still until it is written", now);
                    }
                    Target::Layer(_) => {}
                }
            }
            _ => {}
        }
    }

    pub(crate) fn view(&mut self, now: Instant) -> View {
        self.settle();
        let p = page(self.page());
        let items = self.items(p.id);
        let n = items.len();
        let at = self.cursor().min(n.saturating_sub(1));
        let first = at.saturating_sub(VISIBLE_ROWS / 2).min(n.saturating_sub(VISIBLE_ROWS));
        let last = (first + VISIBLE_ROWS).min(n);
        let rows = items[first..last]
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let lack = match item.kind {
                    Kind::Sub(_) => None,
                    Kind::Toggle(t) | Kind::Choice(t, _) | Kind::Action(t) => self.lack(t),
                };
                let right = match (lack, item.kind) {
                    (Some(lack), _) => Right::Value(lack.text().to_owned()),
                    (None, Kind::Sub(_)) => Right::Arrow,
                    (None, Kind::Toggle(t)) => Right::Check(self.toggle(t)),
                    (None, Kind::Choice(t, values)) => Right::Value(values[self.choice(t) % values.len()].to_owned()),
                    (None, Kind::Action(_)) => Right::None,
                };
                Row { label: item.label.to_owned(), right, selected: first + i == at }
            })
            .collect();
        let note = match &self.note {
            Some((text, when)) if now.duration_since(*when) < Duration::from_secs(2) => Some(text.clone()),
            _ => None,
        };
        View {
            title: p.title.to_owned(),
            caption: items.get(at).map_or("", |item| item.caption).to_owned(),
            position: (if n == 0 { 0 } else { at + 1 }, n),
            rows,
            more_above: first > 0,
            more_below: last < n,
            note,
            side: self.choice(Target::Layer(Setting::Side)),
            size: self.choice(Target::Layer(Setting::Size)),
            colour: self.choice(Target::Layer(Setting::Colour)),
        }
    }
}

pub(crate) fn shared() -> &'static Mutex<Menu> {
    static MENU: OnceLock<Mutex<Menu>> = OnceLock::new();
    MENU.get_or_init(|| Mutex::new(Menu::new()))
}

pub(crate) fn lock(menu: &Mutex<Menu>) -> MutexGuard<'_, Menu> {
    menu.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct Gate {
    menu: &'static Mutex<Menu>,
    held: u32,
    latched: u32,
    repeat: Option<(u32, Instant)>,
}

impl Gate {
    pub fn global() -> Gate {
        Gate::over(shared())
    }

    pub fn private() -> Gate {
        Gate::over(Box::leak(Box::new(Mutex::new(Menu::new()))))
    }

    fn over(menu: &'static Mutex<Menu>) -> Gate {
        Gate { menu, held: 0, latched: 0, repeat: None }
    }

    pub fn is_open(&self) -> bool {
        lock(self.menu).open
    }

    pub fn filter(&mut self, buttons: u32) -> u32 {
        self.filter_at(buttons, Instant::now())
    }

    pub fn filter_at(&mut self, buttons: u32, now: Instant) -> u32 {
        let shoulder = buttons & PAD_RB != 0;
        let buttons = buttons & PAD_NAV;
        let pressed = buttons & !self.held;
        self.held = buttons;
        let mut menu = lock(self.menu);
        let was_open = menu.open;
        for bit in ORDER {
            if pressed & bit == 0 {
                continue;
            }
            if bit == PAD_LEFT && shoulder {
                let open = !menu.open;
                menu.set_open(open);
                self.repeat = None;
                if open {
                    self.latched |= PAD_LEFT;
                }
                continue;
            }
            if menu.open {
                menu.press(bit, now);
                if bit & (PAD_UP | PAD_DOWN | PAD_LEFT | PAD_RIGHT) != 0 {
                    self.repeat = Some((bit, now + REPEAT_AFTER));
                }
            }
        }
        if let Some((bit, due)) = self.repeat {
            if buttons & bit == 0 || !menu.open {
                self.repeat = None;
            } else if now >= due {
                menu.press(bit, now);
                self.repeat = Some((bit, now + REPEAT_EVERY));
            }
        }
        let open = menu.open;
        drop(menu);
        if was_open && !open {
            self.latched |= buttons;
        }
        self.latched &= buttons;
        if open { PAD_NAV } else { self.latched }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    fn tap(gate: &mut Gate, button: u32, start: Instant, ms: u64) -> (u32, u32) {
        let down = gate.filter_at(button, at(start, ms));
        let up = gate.filter_at(0, at(start, ms + 30));
        (down, up)
    }

    fn chord(gate: &mut Gate, start: Instant, ms: u64) -> (u32, u32, u32) {
        let shoulder = gate.filter_at(PAD_RB, at(start, ms));
        let both = gate.filter_at(PAD_RB | PAD_LEFT, at(start, ms + 20));
        let left_only = gate.filter_at(PAD_LEFT, at(start, ms + 40));
        gate.filter_at(0, at(start, ms + 60));
        (shoulder, both, left_only)
    }

    #[test]
    fn rb_and_left_opens_and_the_opening_left_never_reaches_the_game() {
        let t = Instant::now();
        let mut g = Gate::private();
        let (shoulder, both, left_only) = chord(&mut g, t, 0);
        assert_eq!(shoulder & PAD_LEFT, 0);
        assert!(g.is_open());
        assert_eq!(both, PAD_NAV);
        assert_eq!(left_only, PAD_NAV);
        assert_eq!(lock(g.menu).page(), PageId::Main);
        assert_eq!(lock(g.menu).cursor(), 0);
    }

    #[test]
    fn rb_and_left_closes_and_its_left_stays_swallowed() {
        let t = Instant::now();
        let mut g = Gate::private();
        chord(&mut g, t, 0);
        assert!(g.is_open());
        assert_eq!(g.filter_at(PAD_RB, at(t, 1000)), PAD_NAV);
        let closing = g.filter_at(PAD_RB | PAD_LEFT, at(t, 1020));
        assert!(!g.is_open());
        assert_eq!(closing, PAD_LEFT);
        assert_eq!(g.filter_at(PAD_LEFT, at(t, 1040)), PAD_LEFT);
        assert_eq!(g.filter_at(0, at(t, 1060)), 0);
        assert_eq!(g.filter_at(PAD_LEFT, at(t, 1100)), 0);
    }

    #[test]
    fn left_alone_or_rb_alone_does_nothing() {
        let t = Instant::now();
        let mut g = Gate::private();
        assert_eq!(tap(&mut g, PAD_LEFT, t, 0), (0, 0));
        assert!(!g.is_open());
        assert_eq!(g.filter_at(PAD_RB, at(t, 100)), 0);
        assert_eq!(g.filter_at(0, at(t, 200)), 0);
        assert!(!g.is_open());
        assert_eq!(g.filter_at(PAD_LEFT, at(t, 300)), 0);
        assert_eq!(g.filter_at(PAD_LEFT | PAD_RB, at(t, 320)), 0);
        assert!(!g.is_open());
    }

    #[test]
    fn gate_opens_swallows_and_closes() {
        let t = Instant::now();
        let mut g = Gate::private();
        chord(&mut g, t, 0);
        assert!(g.is_open());
        tap(&mut g, PAD_UP, t, 900);
        assert_eq!(tap(&mut g, PAD_A, t, 1000), (PAD_NAV, PAD_NAV));
        assert_eq!(lock(g.menu).page(), PageId::Settings);
        tap(&mut g, PAD_B, t, 1100);
        assert_eq!(lock(g.menu).page(), PageId::Main);
        assert!(g.is_open());
        let down = g.filter_at(PAD_B, at(t, 1200));
        assert_eq!(down & PAD_B, PAD_B);
        assert!(!g.is_open());
        assert_eq!(g.filter_at(PAD_B, at(t, 1250)), PAD_B);
        assert_eq!(g.filter_at(PAD_B | PAD_UP, at(t, 1260)), PAD_B);
        assert_eq!(g.filter_at(0, at(t, 1300)), 0);
        assert_eq!(g.filter_at(PAD_B, at(t, 1400)), 0);
    }

    #[test]
    fn navigation_wraps_and_repeats() {
        let t = Instant::now();
        let mut g = Gate::private();
        chord(&mut g, t, 0);
        tap(&mut g, PAD_UP, t, 800);
        tap(&mut g, PAD_A, t, 900);
        assert_eq!(lock(g.menu).page(), PageId::Settings);
        let n = lock(g.menu).items(PageId::Settings).len();
        tap(&mut g, PAD_UP, t, 1000);
        assert_eq!(lock(g.menu).cursor(), n - 1);
        tap(&mut g, PAD_DOWN, t, 1100);
        assert_eq!(lock(g.menu).cursor(), 0);
        g.filter_at(PAD_DOWN, at(t, 3000));
        g.filter_at(PAD_DOWN, at(t, 3000 + 380));
        g.filter_at(PAD_DOWN, at(t, 3000 + 470));
        g.filter_at(0, at(t, 3000 + 480));
        assert_eq!(lock(g.menu).cursor(), 3);
    }

    #[test]
    fn layer_toggles_and_choices_step_both_ways() {
        let t = Instant::now();
        let mut m = Menu::new();
        m.set_open(true);
        m.stack = vec![(PageId::Main, 0), (PageId::Settings, 0)];
        m.press(PAD_RIGHT, t);
        assert_eq!(m.choice(Target::Layer(Setting::Side)), 1);
        m.press(PAD_LEFT, t);
        m.press(PAD_LEFT, t);
        assert_eq!(m.choice(Target::Layer(Setting::Side)), 1);
        m.set_cursor(4);
        m.press(PAD_A, t);
        assert!(m.toggle(Target::Layer(Setting::StatsPanel)));
        assert_eq!(m.take_layer(), vec![LayerCommand::StatsPanel(true)]);
        m.set_cursor(5);
        m.press(PAD_A, t);
        assert!(!m.open);
    }

    fn labels(m: &Menu, id: PageId) -> Vec<&'static str> {
        m.items(id).iter().map(|i| i.label).collect()
    }

    fn rights(m: &mut Menu, id: PageId, t: Instant) -> Vec<(String, Right)> {
        m.stack = vec![(PageId::Main, 0), (id, 0)];
        m.view(t).rows.into_iter().map(|r| (r.label, r.right)).collect()
    }

    fn value(text: &str) -> Right {
        Right::Value(text.to_owned())
    }

    #[test]
    fn unverified_rows_are_hidden_or_say_why_they_do_not_work() {
        let t = Instant::now();
        let mut m = Menu::with_available(|_| false);
        m.set_open(true);
        assert_eq!(labels(&m, PageId::Main), vec!["Player", "Vehicle", "World", "Settings"]);
        assert_eq!(labels(&m, PageId::Player), vec!["Change Model"]);
        assert_eq!(labels(&m, PageId::Vehicle), vec!["Spawn Vehicle"]);
        assert!(m.items(PageId::Weapons).is_empty());
        let world = rights(&mut m, PageId::World, t);
        assert_eq!(
            world,
            vec![
                ("Time of Day".to_owned(), value("not found")),
                ("Weather".to_owned(), value("not found")),
                ("Freeze Time".to_owned(), value("not found")),
                ("Water Level".to_owned(), value("needs discovery")),
            ]
        );
        let models = rights(&mut m, PageId::Models, t);
        assert_eq!(models.len(), 3);
        assert!(models.iter().all(|r| r.1 == value("needs discovery")));
        let spawn = rights(&mut m, PageId::Spawn, t);
        assert_eq!(spawn.len(), 5);
        assert!(spawn.iter().all(|r| r.1 == value("needs discovery")));
        m.stack = vec![(PageId::Main, 0), (PageId::Weapons, 1)];
        assert_eq!(m.view(t).title, "Main Menu");
        assert_eq!(m.page(), PageId::Main);
    }

    #[test]
    fn a_row_that_does_not_work_refuses_every_press_and_sends_nothing() {
        let t = Instant::now();
        let mut m = Menu::with_available(|_| false);
        m.set_open(true);
        m.stack = vec![(PageId::Main, 0), (PageId::World, 0)];
        for (row, note) in [(0, "not found"), (1, "not found"), (2, "not found"), (3, "needs discovery")] {
            for button in [PAD_A, PAD_RIGHT, PAD_LEFT] {
                m.note = None;
                m.set_cursor(row);
                m.press(button, t);
                let toggle_left = row == 2 && button == PAD_LEFT;
                assert_eq!(m.view(t).note.as_deref(), if toggle_left { None } else { Some(note) }, "row {row} button {button:#x}");
            }
        }
        assert!(m.toggles.is_empty());
        assert_eq!(m.choices.len(), 1);
        m.stack = vec![(PageId::Main, 0), (PageId::Spawn, 0)];
        m.press(PAD_A, t);
        assert_eq!(m.view(t).note.as_deref(), Some("needs discovery"));
        m.stack = vec![(PageId::Main, 0), (PageId::Models, 0)];
        m.press(PAD_A, t);
        assert_eq!(m.view(t).note.as_deref(), Some("needs discovery"));
    }

    #[test]
    fn a_verified_row_shows_its_value_and_a_verified_row_that_fails_says_not_found() {
        let t = Instant::now();
        let mut m = Menu::with_available(|f| matches!(f, Feature::TimeOfDay | Feature::WaterLevel | Feature::Spawn(3)));
        m.lack = |f| game::lack_of(f, matches!(f, Feature::Spawn(_) | Feature::GiveAllWeapons));
        m.set_open(true);
        let world = rights(&mut m, PageId::World, t);
        assert_eq!(world[0], ("Time of Day".to_owned(), value("00:00")));
        assert_eq!(world[1].1, value("not found"));
        assert_eq!(world[3], ("Water Level".to_owned(), value("Normal")));
        let spawn = rights(&mut m, PageId::Spawn, t);
        assert_eq!(spawn[3], ("Helicopter".to_owned(), Right::None));
        assert_eq!(spawn[0].1, value("not found"));
        assert_eq!(rights(&mut m, PageId::Weapons, t), vec![("Give All Weapons".to_owned(), value("not found"))]);
        assert_eq!(game::lack_of(Feature::GiveAllWeapons, false), None);
        assert_eq!(game::lack_of(Feature::Heal, true), None);
        assert_eq!(game::lack_of(Feature::Model(1), false), Some(Lack::NeedsDiscovery));
        assert_eq!(game::lack_of(Feature::Model(1), true), Some(Lack::NotFound));
    }

    #[test]
    fn one_working_feature_shows_its_row_and_the_way_to_it() {
        let t = Instant::now();
        let mut m = Menu::with_available(|f| f == Feature::Heal);
        m.set_open(true);
        assert_eq!(labels(&m, PageId::Player), vec!["Change Model", "Heal"]);
        m.press(PAD_A, t);
        assert_eq!(m.page(), PageId::Player);
        m.press(PAD_DOWN, t);
        let v = m.view(t);
        assert_eq!(v.rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(), vec!["Change Model", "Heal"]);
        assert_eq!(v.rows[1].right, Right::None);
        assert_eq!(v.caption, "Fill health and armour");
    }

    #[test]
    fn view_scrolls_and_counts() {
        let t = Instant::now();
        let mut m = Menu::with_available(|_| true);
        m.stack = vec![(PageId::Main, 0), (PageId::World, 0)];
        let n = page(PageId::World).items.len();
        for i in 0..n {
            m.set_cursor(i);
            let v = m.view(t);
            assert_eq!(v.position, (i + 1, n));
            assert!(v.rows.len() <= VISIBLE_ROWS);
            assert_eq!(v.rows.iter().filter(|r| r.selected).count(), 1);
            assert_eq!(v.title, "World");
        }
    }
}
