use crate::scan::{Ty, Val, raw};

pub fn f32_of(b: &[u8]) -> f64 {
    match raw(Ty::F32, b) {
        Val::Num(n) => n,
        Val::V3(_) => f64::NAN,
    }
}

pub fn i32_of(b: &[u8]) -> f64 {
    match raw(Ty::I32, b) {
        Val::Num(n) => n,
        Val::V3(_) => f64::NAN,
    }
}

pub fn u32_of(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

pub fn v3_of(b: &[u8]) -> [f64; 3] {
    match raw(Ty::Vec3, b) {
        Val::V3(p) => p,
        Val::Num(_) => [f64::NAN; 3],
    }
}

pub fn place(p: [f64; 3]) -> bool {
    p.iter().all(|c| c.is_finite() && c.abs() < 20_000.0) && (p[0].abs() > 1.0 || p[1].abs() > 1.0)
}

pub fn len(p: [f64; 3]) -> f64 {
    (p[0] * p[0] + p[1] * p[1] + p[2] * p[2]).sqrt()
}

pub fn sub(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

pub fn cos_xy(a: [f64; 3], b: [f64; 3]) -> f64 {
    let la = (a[0] * a[0] + a[1] * a[1]).sqrt();
    let lb = (b[0] * b[0] + b[1] * b[1]).sqrt();
    if la < 1e-6 || lb < 1e-6 {
        return 0.0;
    }
    (a[0] * b[0] + a[1] * b[1]) / (la * lb)
}

pub fn walked(old: &[u8], new: &[u8]) -> bool {
    let (a, b) = (v3_of(old), v3_of(new));
    place(a) && place(b) && (1.0..=200.0).contains(&len(sub(b, a))) && (b[2] - a[2]).abs() < 10.0
}

pub fn moving(old: &[u8], new: &[u8]) -> bool {
    let (a, b) = (v3_of(old), v3_of(new));
    a.iter().all(|c| c.is_finite() && c.abs() < 0.05) && (0.5..=15.0).contains(&len(b)) && b[2].abs() < 3.0
}

pub fn minute_moved(old: &[u8], new: &[u8]) -> bool {
    let (a, b) = (i32_of(old), i32_of(new));
    (0.0..=59.0).contains(&a) && (0.0..=59.0).contains(&b) && a != b
}

pub fn shot(old: &[u8], new: &[u8]) -> bool {
    let (a, b) = (i32_of(old), i32_of(new));
    (1.0..=9999.0).contains(&a) && b >= 0.0 && b < a && a - b <= 250.0
}

pub fn hurt(old: &[u8], new: &[u8]) -> bool {
    let (a, b) = (f32_of(old), f32_of(new));
    (50.0..=5000.0).contains(&a) && b.is_finite() && b >= 0.0 && b < a - 0.5
}

pub fn wanted(old: &[u8], new: &[u8]) -> bool {
    i32_of(old) == 0.0 && (1.0..=5.0).contains(&i32_of(new))
}

pub fn waypoint(old: &[u8], new: &[u8]) -> bool {
    let (a, b) = (v3_of(old), v3_of(new));
    place(b) && b.iter().all(|c| c.is_finite()) && (a.iter().any(|c| !c.is_finite()) || len(sub(b, a)) > 50.0)
}

pub fn damaged(old: &[u8], new: &[u8]) -> bool {
    let (a, b) = (f32_of(old), f32_of(new));
    (100.0..=10_000.0).contains(&a) && b.is_finite() && b < a - 1.0 && b > -5000.0
}

pub fn model_changed(old: &[u8], new: &[u8]) -> bool {
    let (a, b) = (u32_of(old), u32_of(new));
    a != b && a > 0xFFFF && b > 0xFFFF && a != u32::MAX && b != u32::MAX
}

pub fn is_position_track(still: &[[f64; 3]], forward: [f64; 3], back: [f64; 3]) -> bool {
    let steady = still.windows(2).all(|w| len(sub(w[1], w[0])) < 0.05);
    let f = len(forward);
    let b = len(back);
    steady && (1.0..=60.0).contains(&f) && (1.0..=60.0).contains(&b) && cos_xy(forward, back) < -0.5
}

pub fn is_velocity_track(still: [f64; 3], walking: [f64; 3], walked: [f64; 3]) -> bool {
    len(still) < 0.1 && (0.5..=15.0).contains(&len(walking)) && cos_xy(walking, walked) > 0.6
}

pub fn clock_steps(samples: &[f64]) -> Option<usize> {
    if samples.len() < 3 || samples.iter().any(|v| !(0.0..=59.0).contains(v) || v.fract() != 0.0) {
        return None;
    }
    let mut moved = 0;
    for w in samples.windows(2) {
        let step = (w[1] - w[0]).rem_euclid(60.0);
        if step > 3.0 {
            return None;
        }
        if step > 0.0 {
            moved += 1;
        }
    }
    (moved >= 2).then_some(moved)
}

pub fn joaat(text: &str) -> u32 {
    let mut h: u32 = 0;
    for b in text.bytes() {
        h = h.wrapping_add(u32::from(b.to_ascii_lowercase()));
        h = h.wrapping_add(h << 10);
        h ^= h >> 6;
    }
    h = h.wrapping_add(h << 3);
    h ^= h >> 11;
    h.wrapping_add(h << 15)
}

pub const WEATHER_NAMES: [(&str, &[&str]); 8] = [
    ("Clear", &["CLEAR"]),
    ("Sunny", &["EXTRASUNNY", "SUNNY"]),
    ("Clouds", &["CLOUDS", "CLOUDY"]),
    ("Overcast", &["OVERCAST"]),
    ("Rain", &["RAIN"]),
    ("Thunder", &["THUNDER"]),
    ("Fog", &["FOGGY", "FOG"]),
    ("Smog", &["SMOG"]),
];

pub fn whole_word(data: &[u8], at: usize, word: &[u8]) -> bool {
    if at + word.len() > data.len() || !data[at..at + word.len()].eq_ignore_ascii_case(word) {
        return false;
    }
    let before = at == 0 || data[at - 1] == 0;
    let after = data.get(at + word.len()).is_none_or(|&b| b == 0);
    before && after
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(p: [f32; 3]) -> Vec<u8> {
        p.iter().flat_map(|c| c.to_le_bytes()).collect()
    }

    #[test]
    fn walking_moves_a_place_and_the_velocity_starts_from_rest() {
        assert!(walked(&v([100.0, 200.0, 30.0]), &v([104.0, 201.0, 30.2])));
        assert!(!walked(&v([100.0, 200.0, 30.0]), &v([100.1, 200.0, 30.0])));
        assert!(!walked(&v([0.0, 0.0, 0.0]), &v([5.0, 0.0, 0.0])));
        assert!(moving(&v([0.0, 0.0, 0.0]), &v([1.2, 0.4, 0.0])));
        assert!(!moving(&v([1.0, 0.0, 0.0]), &v([1.2, 0.4, 0.0])));
    }

    #[test]
    fn a_track_must_stand_still_go_and_come_back() {
        let still = [[1.0, 2.0, 3.0], [1.0, 2.0, 3.01]];
        assert!(is_position_track(&still, [3.0, 0.5, 0.0], [-2.8, -0.4, 0.0]));
        assert!(!is_position_track(&still, [3.0, 0.5, 0.0], [2.8, 0.4, 0.0]));
        assert!(!is_position_track(&[[1.0, 2.0, 3.0], [1.5, 2.0, 3.0]], [3.0, 0.0, 0.0], [-3.0, 0.0, 0.0]));
        assert!(is_velocity_track([0.0, 0.01, 0.0], [1.3, 0.2, 0.0], [3.0, 0.5, 0.0]));
        assert!(!is_velocity_track([0.0, 0.01, 0.0], [-1.3, -0.2, 0.0], [3.0, 0.5, 0.0]));
    }

    #[test]
    fn the_clock_minute_steps_forward_and_wraps() {
        assert_eq!(clock_steps(&[57.0, 58.0, 58.0, 59.0, 0.0, 1.0]), Some(4));
        assert_eq!(clock_steps(&[10.0, 9.0, 8.0]), None);
        assert_eq!(clock_steps(&[10.0, 10.0, 10.0]), None);
        assert_eq!(clock_steps(&[10.0, 30.0, 31.0]), None);
        assert_eq!(clock_steps(&[10.5, 11.0, 12.0]), None);
    }

    #[test]
    fn damage_shots_and_stars_read_as_expected() {
        assert!(hurt(&200f32.to_le_bytes(), &170f32.to_le_bytes()));
        assert!(!hurt(&200f32.to_le_bytes(), &200f32.to_le_bytes()));
        assert!(shot(&30i32.to_le_bytes(), &24i32.to_le_bytes()));
        assert!(!shot(&30i32.to_le_bytes(), &31i32.to_le_bytes()));
        assert!(wanted(&0i32.to_le_bytes(), &2i32.to_le_bytes()));
        assert!(!wanted(&1i32.to_le_bytes(), &2i32.to_le_bytes()));
        assert!(minute_moved(&12i32.to_le_bytes(), &19i32.to_le_bytes()));
        assert!(damaged(&1000f32.to_le_bytes(), &812f32.to_le_bytes()));
        assert!(model_changed(&0xB779_A091u32.to_le_bytes(), &0x9C9E_FFD8u32.to_le_bytes()));
        assert!(!model_changed(&0xB779_A091u32.to_le_bytes(), &0xB779_A091u32.to_le_bytes()));
        assert!(!model_changed(&3u32.to_le_bytes(), &0x9C9E_FFD8u32.to_le_bytes()));
        assert!(!model_changed(&0xB779_A091u32.to_le_bytes(), &u32::MAX.to_le_bytes()));
    }

    #[test]
    fn names_hash_as_the_engine_hashes_them() {
        assert_eq!(joaat("adder"), 0xB779_A091);
        assert_eq!(joaat("ADDER"), joaat("adder"));
        let data = b"\0EXTRASUNNY\0CLEAR\0CLEARING\0";
        assert!(whole_word(data, 1, b"extrasunny"));
        assert!(whole_word(data, 12, b"CLEAR"));
        assert!(!whole_word(data, 18, b"CLEAR"));
    }
}
