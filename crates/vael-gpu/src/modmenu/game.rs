use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::calls::Arg;
use super::fields::{self, Field, Fields, Value};
use super::steps;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Feature {
    Invincible,
    NeverWanted,
    ClearWanted,
    Heal,
    SuperJump,
    RunSpeed,
    Model(u8),
    RepairVehicle,
    VehicleGod,
    Spawn(u8),
    TeleportWaypoint,
    TimeOfDay,
    Weather,
    FreezeTime,
    GiveAllWeapons,
    InfiniteAmmo,
    WaterLevel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Lack {
    NotFound,
    NeedsDiscovery,
}

impl Lack {
    pub(crate) fn text(self) -> &'static str {
        match self {
            Lack::NotFound => "not found",
            Lack::NeedsDiscovery => "needs discovery",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    Set(Feature, bool),
    Pick(Feature, usize),
    Run(Feature),
}

pub(crate) const RUN_MULTIPLIERS: [f64; 4] = [1.0, 1.25, 1.49, 2.0];
pub(crate) const WATER_OFFSETS: [f64; 4] = [0.0, -2.0, 2.0, 6.0];
const WATER_RANGE: (f64, f64) = (-500.0, 500.0);
const VEHICLE_PARTS: [&str; 4] = ["vehicle_health", "vehicle_body_health", "vehicle_engine_health", "vehicle_tank_health"];
const TICK: Duration = Duration::from_millis(16);
const RECHECK: Duration = Duration::from_millis(500);
const WAIT_POLLS: u32 = 300;

fn num(field: &Field) -> Option<f64> {
    match fields::get(field)? {
        Value::Num(n) if n.is_finite() => Some(n),
        _ => None,
    }
}

fn vec3(field: &Field) -> Option<[f32; 3]> {
    match fields::get(field)? {
        Value::Vec3(p) if p.iter().all(|c| c.is_finite() && c.abs() < 100_000.0) => Some(p),
        _ => None,
    }
}

fn sane(f: &Fields, name: &str, lo: f64, hi: f64) -> bool {
    let mut any = false;
    for field in f.named(name) {
        match num(field) {
            Some(v) if v >= lo && v <= hi => any = true,
            _ => return false,
        }
    }
    any
}

fn full_of(f: &Fields, field: &Field) -> Option<f64> {
    if let Some(max) = field.max {
        return Some(max);
    }
    let max_name = format!("{}_max", field.name);
    f.first(&max_name).and_then(num).filter(|m| *m > 0.0)
}

fn health_ok(f: &Fields) -> bool {
    f.first("health").is_some_and(|h| full_of(f, h).is_some_and(|max| num(h).is_some_and(|v| v >= 0.0 && v <= max * 1.5)))
}

fn vehicle_ok(f: &Fields) -> bool {
    f.first("vehicle_health").is_some_and(|h| full_of(f, h).is_some_and(|max| num(h).is_some_and(|v| v.abs() <= max * 1.5)))
}

fn vec3_ok(f: &Fields, name: &str) -> bool {
    let mut any = false;
    for field in f.named(name) {
        if vec3(field).is_none() {
            return false;
        }
        any = true;
    }
    any
}

fn weather_ok(f: &Fields) -> bool {
    let known: Vec<u64> = super::pages::WEATHERS.iter().filter_map(|w| f.values.get(&format!("weather.{w}")).copied()).collect();
    if known.len() < 2 {
        return false;
    }
    let mut any = false;
    for field in f.named("weather_now") {
        match num(field) {
            Some(v) if v >= 0.0 && known.contains(&(v as u64)) => any = true,
            _ => return false,
        }
    }
    any
}

pub(crate) fn key(feature: Feature) -> String {
    match feature {
        Feature::Invincible => "invincible".into(),
        Feature::NeverWanted => "never_wanted".into(),
        Feature::ClearWanted => "clear_wanted".into(),
        Feature::Heal => "heal".into(),
        Feature::SuperJump => "super_jump".into(),
        Feature::RunSpeed => "run_speed".into(),
        Feature::Model(i) => format!("model.{i}"),
        Feature::RepairVehicle => "repair_vehicle".into(),
        Feature::VehicleGod => "vehicle_god".into(),
        Feature::Spawn(i) => format!("spawn.{i}"),
        Feature::TeleportWaypoint => "teleport_waypoint".into(),
        Feature::TimeOfDay => "time_of_day".into(),
        Feature::Weather => "weather".into(),
        Feature::FreezeTime => "freeze_time".into(),
        Feature::GiveAllWeapons => "give_all_weapons".into(),
        Feature::InfiniteAmmo => "infinite_ammo".into(),
        Feature::WaterLevel => "water_level".into(),
    }
}

fn failed() -> &'static Mutex<std::collections::HashSet<String>> {
    static FAILED: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    FAILED.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

pub fn set_confirmed(key: &str, ok: bool) {
    let mut set = failed().lock().unwrap_or_else(|e| e.into_inner());
    if ok {
        set.remove(key);
    } else {
        set.insert(key.to_owned());
    }
    checked().lock().unwrap_or_else(|e| e.into_inner()).clear();
}

fn player_spot(f: &Fields) -> Option<[f32; 3]> {
    f.first("player_position").and_then(vec3)
}

fn call_job(f: &Fields, k: &str) -> Option<super::calls::Job> {
    let r = f.recipe(k)?;
    let at = super::natives::inside(r.rva, fields::title_image()?)?;
    let needs_spot = r.args.iter().any(|a| matches!(a, Arg::Pos(..)));
    let spot = if needs_spot { Some(player_spot(f)?) } else { None };
    let args = super::calls::words(&r.args, spot, &|name| f.values.get(name).copied())?;
    Some(super::calls::Job { label: k.to_owned(), f: at, args })
}

fn native_plan(f: &Fields, feature: Feature) -> Option<Vec<steps::Step>> {
    let value = |name: &str| f.values.get(name).copied();
    if feature == Feature::GiveAllWeapons {
        return Some(vec![steps::step("GIVE_ALL_WEAPONS", &[], None, None, &value)?]);
    }
    let model = match feature {
        Feature::Spawn(i) => format!("model.spawn.{i}"),
        Feature::Model(_) => key(feature),
        _ => return None,
    };
    let model = Arg::Value(model);
    let spot = player_spot(f);
    let mut out = vec![
        steps::step("REQUEST_MODEL", std::slice::from_ref(&model), None, None, &value)?,
        steps::step("HAS_MODEL_LOADED", std::slice::from_ref(&model), Some(WAIT_POLLS), None, &value)?,
    ];
    match feature {
        Feature::Spawn(_) => {
            let args = [model.clone(), Arg::Pos(0, 4.0), Arg::Pos(1, 0.0), Arg::Pos(2, 0.0), Arg::Float(0.0), Arg::Int(0), Arg::Int(1)];
            out.push(steps::step("CREATE_VEHICLE", &args, None, spot, &value)?);
        }
        _ => out.push(steps::step("SET_PLAYER_MODEL", &[Arg::Int(0), model.clone()], None, None, &value)?),
    }
    out.push(steps::step("SET_MODEL_AS_NO_LONGER_NEEDED", std::slice::from_ref(&model), None, None, &value)?);
    Some(out)
}

pub(crate) fn lack_of(feature: Feature, verified: bool) -> Option<Lack> {
    match feature {
        Feature::TimeOfDay | Feature::Weather | Feature::FreezeTime => Some(Lack::NotFound),
        Feature::WaterLevel | Feature::Spawn(_) | Feature::Model(_) => Some(if verified { Lack::NotFound } else { Lack::NeedsDiscovery }),
        Feature::GiveAllWeapons if verified => Some(Lack::NotFound),
        _ => None,
    }
}

pub(crate) fn lack(feature: Feature) -> Option<Lack> {
    lack_of(feature, fields::loaded().verified.contains(&key(feature)))
}

fn object_ok(f: &Fields, feature: Feature) -> bool {
    super::calls::safe_thread().is_some() && (call_job(f, &key(feature)).is_some() || native_plan(f, feature).is_some_and(|plan| steps::ready(&plan)))
}

pub(crate) fn works_with(f: &Fields, feature: Feature) -> bool {
    let k = key(feature);
    if !f.verified.contains(&k) || failed().lock().unwrap_or_else(|e| e.into_inner()).contains(&k) {
        return false;
    }
    match feature {
        Feature::Heal | Feature::Invincible => health_ok(f),
        Feature::ClearWanted | Feature::NeverWanted => sane(f, "wanted_level", 0.0, 10.0),
        Feature::SuperJump => vec3_ok(f, "player_velocity"),
        Feature::RunSpeed => sane(f, "run_speed_multiplier", 0.0, 10.0),
        Feature::RepairVehicle | Feature::VehicleGod => vehicle_ok(f),
        Feature::TeleportWaypoint => vec3_ok(f, "player_position") && vec3_ok(f, "waypoint_position"),
        Feature::TimeOfDay | Feature::FreezeTime => sane(f, "clock_hour", 0.0, 23.0) && sane(f, "clock_minute", 0.0, 59.0),
        Feature::Weather => weather_ok(f),
        Feature::InfiniteAmmo => sane(f, "ammo", 0.0, 100_000.0),
        Feature::WaterLevel => sane(f, "water_height", WATER_RANGE.0, WATER_RANGE.1),
        Feature::Model(_) | Feature::Spawn(_) | Feature::GiveAllWeapons => object_ok(f, feature),
    }
}

fn checked() -> &'static Mutex<HashMap<Feature, (bool, Instant)>> {
    static SEEN: OnceLock<Mutex<HashMap<Feature, (bool, Instant)>>> = OnceLock::new();
    SEEN.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn forget_checks() {
    checked().lock().unwrap_or_else(|e| e.into_inner()).clear();
}

pub(crate) fn available(feature: Feature) -> bool {
    let f = fields::loaded();
    if f.fields.is_empty() || fields::title_image().is_none() {
        return false;
    }
    let now = Instant::now();
    let mut seen = checked().lock().unwrap_or_else(|e| e.into_inner());
    if let Some((ok, when)) = seen.get(&feature)
        && now.duration_since(*when) < RECHECK
    {
        return *ok;
    }
    let ok = works_with(f, feature);
    seen.insert(feature, (ok, now));
    ok
}

fn set_all(f: &Fields, name: &str, v: Value) -> bool {
    let mut any = false;
    let mut all = true;
    for field in f.named(name) {
        any = true;
        all &= fields::set(field, v);
    }
    any && all
}

fn fill(f: &Fields, name: &str) -> bool {
    let mut done = false;
    for field in f.named(name) {
        if let Some(max) = full_of(f, field) {
            done |= fields::set(field, Value::Num(max));
        }
    }
    done
}

fn heal(f: &Fields) -> bool {
    let done = fill(f, "health");
    fill(f, "armor");
    done
}

fn repair(f: &Fields) -> bool {
    let done = fill(f, "vehicle_health");
    for part in &VEHICLE_PARTS[1..] {
        fill(f, part);
    }
    done
}

fn teleport(f: &Fields) -> bool {
    let Some(to) = f.first("waypoint_position").and_then(vec3) else { return false };
    if to.iter().all(|c| *c == 0.0) {
        return false;
    }
    let Some(here) = player_spot(f) else { return false };
    set_all(f, "player_position", Value::Vec3(landing(to, here)))
}

pub(crate) fn landing(to: [f32; 3], here: [f32; 3]) -> [f32; 3] {
    let z = if to[2].abs() > 1.0 { to[2] + 1.0 } else { here[2] };
    [to[0], to[1], z]
}

fn set_clock(f: &Fields, hour: f64, minute: f64) -> bool {
    set_all(f, "clock_hour", Value::Num(hour)) && set_all(f, "clock_minute", Value::Num(minute))
}

fn set_weather(f: &Fields, index: usize) -> bool {
    let Some(name) = super::pages::WEATHERS.get(index) else { return false };
    let Some(&value) = f.values.get(&format!("weather.{name}")) else { return false };
    let now = set_all(f, "weather_now", Value::Num(value as f64));
    if f.first("weather_next").is_some() {
        set_all(f, "weather_next", Value::Num(value as f64));
    }
    now
}

#[derive(Default)]
struct Holds {
    invincible: bool,
    never_wanted: bool,
    vehicle_god: bool,
    super_jump: bool,
    run_speed: Option<f64>,
    clock: Option<(f64, f64)>,
    ammo: Option<f64>,
    water: Option<(f64, f64)>,
    last_rise: f32,
}

impl Holds {
    fn any(&self) -> bool {
        self.invincible || self.never_wanted || self.vehicle_god || self.super_jump || self.run_speed.is_some() || self.clock.is_some() || self.ammo.is_some() || self.water.is_some()
    }
}

fn holds() -> &'static Mutex<Holds> {
    static HOLDS: OnceLock<Mutex<Holds>> = OnceLock::new();
    HOLDS.get_or_init(|| Mutex::new(Holds::default()))
}

fn tick(f: &Fields, h: &mut Holds) {
    let ok = |feature: Feature| works_with(f, feature);
    if h.invincible && ok(Feature::Invincible) {
        heal(f);
    }
    if h.never_wanted && ok(Feature::NeverWanted) {
        set_all(f, "wanted_level", Value::Num(0.0));
    }
    if h.vehicle_god && ok(Feature::VehicleGod) {
        repair(f);
    }
    if let Some(m) = h.run_speed
        && ok(Feature::RunSpeed)
    {
        set_all(f, "run_speed_multiplier", Value::Num(m));
    }
    if let Some((hour, minute)) = h.clock
        && ok(Feature::FreezeTime)
    {
        set_clock(f, hour, minute);
    }
    if let Some(n) = h.ammo
        && ok(Feature::InfiniteAmmo)
    {
        set_all(f, "ammo", Value::Num(n));
    }
    if let Some((_, level)) = h.water
        && ok(Feature::WaterLevel)
    {
        set_all(f, "water_height", Value::Num(level));
    }
    if h.super_jump
        && ok(Feature::SuperJump)
        && let Some(field) = f.first("player_velocity")
        && let Some(v) = vec3(field)
    {
        if v[2] > 2.0 && h.last_rise <= 0.5 {
            fields::set(field, Value::Vec3([v[0], v[1], v[2] * 3.0]));
        }
        h.last_rise = v[2];
    }
}

pub(crate) fn water_target(base: f64, index: usize) -> Option<f64> {
    let level = base + WATER_OFFSETS.get(index)?;
    (level >= WATER_RANGE.0 && level <= WATER_RANGE.1).then_some(level)
}

fn set_water(f: &Fields, index: usize) -> bool {
    keep_holding();
    let mut h = holds().lock().unwrap_or_else(|e| e.into_inner());
    let Some(base) = h.water.map(|w| w.0).or_else(|| f.first("water_height").and_then(num)) else { return false };
    let Some(level) = water_target(base, index) else { return false };
    let done = set_all(f, "water_height", Value::Num(level));
    if done {
        h.water = (index != 0).then_some((base, level));
    }
    done
}

fn keep_holding() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let made = std::thread::Builder::new().name("vael-mod-menu-holds".into()).spawn(|| {
            loop {
                std::thread::sleep(TICK);
                let f = fields::loaded();
                let mut h = holds().lock().unwrap_or_else(|e| e.into_inner());
                if h.any() {
                    tick(f, &mut h);
                }
            }
        });
        if let Err(e) = made {
            tracing::warn!(error = %e, "mod menu: hold thread not started");
        }
    });
}

fn hold(f: &Fields, feature: Feature, on: bool) -> bool {
    keep_holding();
    let mut h = holds().lock().unwrap_or_else(|e| e.into_inner());
    match feature {
        Feature::Invincible => {
            h.invincible = on && heal(f);
            h.invincible == on
        }
        Feature::NeverWanted => {
            h.never_wanted = on && set_all(f, "wanted_level", Value::Num(0.0));
            h.never_wanted == on
        }
        Feature::VehicleGod => {
            h.vehicle_god = on && repair(f);
            h.vehicle_god == on
        }
        Feature::SuperJump => {
            h.super_jump = on;
            h.last_rise = 0.0;
            true
        }
        Feature::FreezeTime => {
            h.clock = if on { f.first("clock_hour").and_then(num).zip(f.first("clock_minute").and_then(num)) } else { None };
            !on || h.clock.is_some()
        }
        Feature::InfiniteAmmo => {
            h.ammo = if on { f.first("ammo").and_then(num) } else { None };
            !on || h.ammo.is_some()
        }
        _ => false,
    }
}

fn pick(f: &Fields, feature: Feature, index: usize) -> bool {
    match feature {
        Feature::RunSpeed => {
            let Some(&m) = RUN_MULTIPLIERS.get(index) else { return false };
            keep_holding();
            let done = set_all(f, "run_speed_multiplier", Value::Num(m));
            holds().lock().unwrap_or_else(|e| e.into_inner()).run_speed = (done && index != 0).then_some(m);
            done
        }
        Feature::TimeOfDay => {
            if index > 23 {
                return false;
            }
            let done = set_clock(f, index as f64, 0.0);
            let mut h = holds().lock().unwrap_or_else(|e| e.into_inner());
            if done && h.clock.is_some() {
                h.clock = Some((index as f64, 0.0));
            }
            done
        }
        Feature::Weather => set_weather(f, index),
        Feature::WaterLevel => set_water(f, index),
        _ => false,
    }
}

fn run(f: &Fields, feature: Feature) -> bool {
    match feature {
        Feature::Heal => heal(f),
        Feature::ClearWanted => set_all(f, "wanted_level", Value::Num(0.0)),
        Feature::RepairVehicle => repair(f),
        Feature::TeleportWaypoint => teleport(f),
        Feature::Model(_) | Feature::Spawn(_) | Feature::GiveAllWeapons => match call_job(f, &key(feature)) {
            Some(job) => super::calls::submit(job),
            None => native_plan(f, feature).is_some_and(|plan| steps::start(key(feature), plan)),
        },
        _ => false,
    }
}

pub(crate) fn submit(command: Command) -> bool {
    let feature = match command {
        Command::Set(f, _) | Command::Pick(f, _) | Command::Run(f) => f,
    };
    if !available(feature) {
        return false;
    }
    let f = fields::loaded();
    let done = match command {
        Command::Set(feature, on) => hold(f, feature, on),
        Command::Pick(feature, index) => pick(f, feature, index),
        Command::Run(feature) => run(f, feature),
    };
    tracing::info!(?command, done, "mod menu: game command");
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Feature; 17] = [
        Feature::Invincible,
        Feature::NeverWanted,
        Feature::ClearWanted,
        Feature::Heal,
        Feature::SuperJump,
        Feature::RunSpeed,
        Feature::Model(0),
        Feature::RepairVehicle,
        Feature::VehicleGod,
        Feature::Spawn(0),
        Feature::TeleportWaypoint,
        Feature::TimeOfDay,
        Feature::Weather,
        Feature::FreezeTime,
        Feature::GiveAllWeapons,
        Feature::InfiniteAmmo,
        Feature::WaterLevel,
    ];

    #[test]
    fn nothing_is_available_without_verified_fields() {
        let none = Fields::default();
        for feature in ALL {
            assert!(!works_with(&none, feature), "{feature:?}");
            assert!(!available(feature) || !fields::loaded().fields.is_empty());
        }
    }

    use std::sync::atomic::{AtomicU32, Ordering};

    static IMAGE: [AtomicU32; 16] = [
        AtomicU32::new(0),
        AtomicU32::new(0),
        AtomicU32::new(0x4316_0000),
        AtomicU32::new(0),
        AtomicU32::new(5),
        AtomicU32::new(10),
        AtomicU32::new(0),
        AtomicU32::new(0),
        AtomicU32::new(0x4120_0000),
        AtomicU32::new(0),
        AtomicU32::new(0x11),
        AtomicU32::new(0),
        AtomicU32::new(7),
        AtomicU32::new(20),
        AtomicU32::new(0x460C_A000),
        AtomicU32::new(0),
    ];

    fn image() {
        fields::set_title_image(IMAGE.as_ptr() as usize, 64);
    }

    fn word(i: usize) -> u32 {
        IMAGE[i].load(Ordering::SeqCst)
    }

    #[test]
    fn engine_object_features_stay_hidden_even_with_fields() {
        image();
        let (f, _) = Fields::parse("field health f32 main+0x8 max=200\n");
        assert!(!works_with(&f, Feature::Model(0)));
        assert!(!works_with(&f, Feature::Spawn(1)));
        assert!(!works_with(&f, Feature::GiveAllWeapons));
        let (g, _) = Fields::parse("field player_position vec3 main+0x0\nvalue model.spawn.1 0xB779A091\nvalue model.0 0x1\nverified spawn.1\nverified model.0\nverified give_all_weapons\n");
        assert!(native_plan(&g, Feature::Spawn(1)).is_some());
        assert!(native_plan(&g, Feature::Spawn(2)).is_none());
        assert!(!works_with(&g, Feature::Spawn(1)));
        assert!(!works_with(&g, Feature::Model(0)));
        assert!(!works_with(&g, Feature::GiveAllWeapons));
    }

    #[test]
    fn a_feature_shows_only_when_its_evidence_says_verified() {
        image();
        let (unverified, _) = Fields::parse("field health f32 main+0x8 max=200\n");
        assert!(!works_with(&unverified, Feature::Heal));
        let (f, _) = Fields::parse("field health f32 main+0x8 max=200\nverified heal\n");
        assert!(works_with(&f, Feature::Heal));
        assert!(!works_with(&f, Feature::Invincible));
        set_confirmed("heal", false);
        assert!(!works_with(&f, Feature::Heal));
        set_confirmed("heal", true);
        assert!(works_with(&f, Feature::Heal));
    }

    #[test]
    fn the_clock_rows_need_a_verified_clock_that_reads_like_a_clock() {
        image();
        let fields = "field clock_hour i32 main+0x10\nfield clock_minute i32 main+0x14\n";
        let (unverified, _) = Fields::parse(fields);
        assert!(!works_with(&unverified, Feature::TimeOfDay));
        assert!(!works_with(&unverified, Feature::FreezeTime));
        let (f, _) = Fields::parse(&format!("{fields}verified time_of_day\nverified freeze_time\n"));
        assert!(works_with(&f, Feature::TimeOfDay));
        assert!(works_with(&f, Feature::FreezeTime));
        let (only_time, _) = Fields::parse(&format!("{fields}verified time_of_day\n"));
        assert!(!works_with(&only_time, Feature::FreezeTime));
        let (wrong, _) = Fields::parse("field clock_hour i32 main+0x8\nfield clock_minute i32 main+0x14\nverified time_of_day\n");
        assert!(!works_with(&wrong, Feature::TimeOfDay));
        let (gone, _) = Fields::parse("field clock_hour i32 main+0x0,0x10\nfield clock_minute i32 main+0x14\nverified time_of_day\n");
        assert!(!works_with(&gone, Feature::TimeOfDay));
        assert_eq!(lack_of(Feature::TimeOfDay, false), Some(Lack::NotFound));
        assert_eq!(lack_of(Feature::FreezeTime, true), Some(Lack::NotFound));
        assert_eq!(lack_of(Feature::Weather, false), Some(Lack::NotFound));
    }

    #[test]
    fn a_held_clock_is_written_only_while_the_clock_still_reads_like_a_clock() {
        image();
        let (f, _) = Fields::parse("field clock_hour i32 main+0x30\nfield clock_minute i32 main+0x34\nverified freeze_time\n");
        let mut h = Holds { clock: Some((9.0, 30.0)), ..Holds::default() };
        tick(&f, &mut h);
        assert_eq!((word(12), word(13)), (9, 30));
        IMAGE[12].store(4000, Ordering::SeqCst);
        IMAGE[13].store(31, Ordering::SeqCst);
        tick(&f, &mut h);
        assert_eq!((word(12), word(13)), (4000, 31));
        let (unverified, _) = Fields::parse("field clock_hour i32 main+0x30\nfield clock_minute i32 main+0x34\n");
        IMAGE[12].store(11, Ordering::SeqCst);
        tick(&unverified, &mut h);
        assert_eq!((word(12), word(13)), (11, 31));
    }

    #[test]
    fn weather_needs_a_verified_field_that_holds_a_known_weather() {
        image();
        let values = "value weather.Clear 0x11\nvalue weather.Rain 0x22\n";
        let (f, _) = Fields::parse(&format!("field weather_now u32 main+0x28\n{values}verified weather\n"));
        assert!(works_with(&f, Feature::Weather));
        let (unverified, _) = Fields::parse(&format!("field weather_now u32 main+0x28\n{values}"));
        assert!(!works_with(&unverified, Feature::Weather));
        let (one_name, _) = Fields::parse("field weather_now u32 main+0x28\nvalue weather.Clear 0x11\nverified weather\n");
        assert!(!works_with(&one_name, Feature::Weather));
        let (other_value, _) = Fields::parse(&format!("field weather_now u32 main+0x10\n{values}verified weather\n"));
        assert!(!works_with(&other_value, Feature::Weather));
        assert!(!set_weather(&f, 2));
        assert_eq!(word(10), 0x11);
    }

    #[test]
    fn water_level_needs_discovery_then_a_verified_height_in_range() {
        image();
        let (unverified, _) = Fields::parse("field water_height f32 main+0x20\n");
        assert!(!works_with(&unverified, Feature::WaterLevel));
        assert_eq!(lack_of(Feature::WaterLevel, false), Some(Lack::NeedsDiscovery));
        let (f, _) = Fields::parse("field water_height f32 main+0x20\nverified water_level\n");
        assert!(works_with(&f, Feature::WaterLevel));
        let (too_high, _) = Fields::parse("field water_height f32 main+0x38
verified water_level
");
        assert!(!works_with(&too_high, Feature::WaterLevel));
        let (none, _) = Fields::parse("verified water_level\n");
        assert!(!works_with(&none, Feature::WaterLevel));
        assert_eq!(lack_of(Feature::WaterLevel, true), Some(Lack::NotFound));
        assert_eq!(water_target(10.0, 0), Some(10.0));
        assert_eq!(water_target(10.0, 1), Some(8.0));
        assert_eq!(water_target(10.0, 3), Some(16.0));
        assert_eq!(water_target(498.0, 3), None);
        assert_eq!(water_target(10.0, 9), None);
    }

    #[test]
    fn a_call_recipe_must_point_inside_the_title_image() {
        image();
        let (f, _) = Fields::parse("call spawn.2 main+0x4 i:1\ncall spawn.3 main+0x1000 i:1\n");
        assert!(call_job(&f, "spawn.2").is_some());
        assert!(call_job(&f, "spawn.3").is_none());
        assert!(call_job(&f, "spawn.4").is_none());
    }

    #[test]
    fn a_teleport_lands_as_the_discovery_probe_landed() {
        assert_eq!(landing([100.0, 200.0, 0.0], [5.0, 6.0, 31.0]), [100.0, 200.0, 31.0]);
        assert_eq!(landing([100.0, 200.0, 12.0], [5.0, 6.0, 31.0]), [100.0, 200.0, 13.0]);
    }

    #[test]
    fn fields_that_do_not_resolve_hide_their_feature() {
        let (f, _) = Fields::parse("field wanted_level i32 main+0x0,0x10\nfield health f32 main+0x0,0x10 max=200\n");
        assert!(!works_with(&f, Feature::ClearWanted));
        assert!(!works_with(&f, Feature::Heal));
    }
}
