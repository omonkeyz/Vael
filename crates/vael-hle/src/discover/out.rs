use std::collections::BTreeSet;
use std::path::Path;

use crate::scan::{Chain, Ty};

#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub name: String,
    pub ty: Ty,
    pub chain: Chain,
    pub max: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Out {
    pub fields: Vec<Found>,
    pub values: Vec<(String, u64)>,
    pub verified: BTreeSet<String>,
    pub notes: Vec<String>,
}

impl Out {
    pub fn text(&self) -> String {
        let mut s = String::new();
        for f in &self.fields {
            s.push_str(&format!("field {} {} {}", f.name, f.ty.name(), f.chain.text()));
            if let Some(m) = f.max {
                s.push_str(&format!(" max={m}"));
            }
            s.push('\n');
        }
        for (k, v) in &self.values {
            s.push_str(&format!("value {k} {v:#x}\n"));
        }
        for k in &self.verified {
            s.push_str(&format!("verified {k}\n"));
        }
        for n in &self.notes {
            s.push_str(&format!("# {n}\n"));
        }
        s
    }

    pub fn has(&self, name: &str) -> bool {
        self.fields.iter().any(|f| f.name == name)
    }

    pub fn verify(&mut self, keys: &[&str], needs: &[&str]) -> bool {
        if needs.iter().all(|n| self.has(n)) {
            self.verified.extend(keys.iter().map(|k| (*k).to_owned()));
            true
        } else {
            false
        }
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let part = path.with_extension("part");
        std::fs::write(&part, self.text())?;
        std::fs::rename(&part, path)
    }

    pub fn read(text: &str) -> Out {
        let mut out = Out::default();
        for line in text.lines() {
            let w: Vec<&str> = line.split_whitespace().collect();
            match w.as_slice() {
                ["field", name, ty, chain, rest @ ..] => {
                    let (Some(ty), Some(chain)) = (Ty::parse(ty), Chain::parse(chain)) else { continue };
                    let max = rest.iter().find_map(|r| r.strip_prefix("max=")?.parse().ok());
                    out.fields.push(Found { name: (*name).to_owned(), ty, chain, max });
                }
                ["value", k, v] => {
                    if let Some(v) = crate::scan::number(v) {
                        out.values.push(((*k).to_owned(), v));
                    }
                }
                ["verified", k] => {
                    out.verified.insert((*k).to_owned());
                }
                _ => {}
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_is_what_the_menu_reads_and_reads_back() {
        let mut o = Out::default();
        o.fields.push(Found { name: "health".into(), ty: Ty::F32, chain: Chain { rva: 0x2a1b3c8, offsets: vec![8, 0x280] }, max: Some(200.0) });
        o.fields.push(Found { name: "player_position".into(), ty: Ty::Vec3, chain: Chain { rva: 0x100, offsets: vec![0x30] }, max: None });
        o.values.push(("weather.Rain".into(), 0x54a6_9840));
        assert!(o.verify(&["heal", "invincible"], &["health"]));
        assert!(!o.verify(&["teleport_waypoint"], &["player_position", "waypoint_position"]));
        o.notes.push("teleport needs a waypoint".into());
        let t = o.text();
        assert_eq!(
            t,
            "field health f32 main+0x2a1b3c8,0x8,0x280 max=200\nfield player_position vec3 main+0x100,0x30\nvalue weather.Rain 0x54a69840\nverified heal\nverified invincible\n# teleport needs a waypoint\n"
        );
        let back = Out::read(&t);
        assert_eq!(back.fields, o.fields);
        assert_eq!(back.values, o.values);
        assert_eq!(back.verified, o.verified);
    }
}
