#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Ty {
    F32,
    I32,
    U32,
    U8,
    Vec3,
}

impl Ty {
    pub fn bytes(self) -> usize {
        match self {
            Ty::F32 | Ty::I32 | Ty::U32 => 4,
            Ty::U8 => 1,
            Ty::Vec3 => 12,
        }
    }

    pub fn align(self) -> usize {
        if self == Ty::U8 { 1 } else { 4 }
    }

    pub fn name(self) -> &'static str {
        match self {
            Ty::F32 => "f32",
            Ty::I32 => "i32",
            Ty::U32 => "u32",
            Ty::U8 => "u8",
            Ty::Vec3 => "vec3",
        }
    }

    pub fn parse(text: &str) -> Option<Ty> {
        Some(match text {
            "f32" => Ty::F32,
            "i32" => Ty::I32,
            "u32" => Ty::U32,
            "u8" => Ty::U8,
            "vec3" => Ty::Vec3,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Val {
    Num(f64),
    V3([f64; 3]),
}

pub fn raw(ty: Ty, b: &[u8]) -> Val {
    let f = |i: usize| f64::from(f32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]));
    match ty {
        Ty::F32 => Val::Num(f(0)),
        Ty::I32 => Val::Num(f64::from(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))),
        Ty::U32 => Val::Num(f64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))),
        Ty::U8 => Val::Num(f64::from(b[0])),
        Ty::Vec3 => Val::V3([f(0), f(4), f(8)]),
    }
}

pub fn decode(ty: Ty, b: &[u8]) -> Option<Val> {
    let v = raw(ty, b);
    let sane = match v {
        Val::Num(n) => n.is_finite() && (ty != Ty::F32 || n == 0.0 || n.abs() > 1e-6) && n.abs() < 1e7,
        Val::V3(p) => p.iter().all(|c| c.is_finite() && c.abs() < 20_000.0) && p.iter().any(|c| c.abs() > 1.0),
    };
    sane.then_some(v)
}

pub fn show(v: Option<Val>) -> String {
    match v {
        Some(Val::Num(n)) => format!("{n}"),
        Some(Val::V3(p)) => format!("({:.3}, {:.3}, {:.3})", p[0], p[1], p[2]),
        None => "-".into(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Operand {
    Snap(u32),
    Diff(u32, u32),
    Number(f64),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Op {
    Eq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
    Near,
    Far,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rule {
    left: Operand,
    op: Op,
    right: Operand,
}

const NEAR: f64 = 0.05;

fn operand(t: &str) -> Option<Operand> {
    let t = t.trim();
    if let Some(inner) = t.strip_prefix("d(").and_then(|r| r.strip_suffix(')')) {
        let (a, b) = inner.split_once(',')?;
        return Some(Operand::Diff(a.trim().strip_prefix('s')?.parse().ok()?, b.trim().strip_prefix('s')?.parse().ok()?));
    }
    if let Some(n) = t.strip_prefix('s')
        && let Ok(n) = n.parse()
    {
        return Some(Operand::Snap(n));
    }
    t.parse().ok().map(Operand::Number)
}

pub fn rule(text: &str) -> Option<Rule> {
    for (sym, op) in [("!~", Op::Far), ("==", Op::Eq), ("!=", Op::Ne), ("<=", Op::Le), (">=", Op::Ge), ("~", Op::Near), ("<", Op::Lt), (">", Op::Gt), ("=", Op::Eq)] {
        if let Some((l, r)) = text.split_once(sym) {
            return Some(Rule { left: operand(l)?, op, right: operand(r)? });
        }
    }
    None
}

impl Rule {
    pub fn snaps(&self) -> Vec<u32> {
        let mut out = Vec::new();
        for o in [self.left, self.right] {
            match o {
                Operand::Snap(n) => out.push(n),
                Operand::Diff(a, b) => out.extend([a, b]),
                Operand::Number(_) => {}
            }
        }
        out
    }
}

pub fn distance(a: Val, b: Val) -> f64 {
    match (a, b) {
        (Val::Num(x), Val::Num(y)) => (x - y).abs(),
        (Val::V3(p), Val::V3(q)) => ((p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2) + (p[2] - q[2]).powi(2)).sqrt(),
        _ => f64::INFINITY,
    }
}

pub fn holds(rules: &[Rule], value: &dyn Fn(u32) -> Option<Val>) -> bool {
    rules.iter().all(|r| {
        let side = |o: Operand| -> Option<Val> {
            match o {
                Operand::Snap(n) => value(n),
                Operand::Diff(a, b) => Some(Val::Num(distance(value(a)?, value(b)?))),
                Operand::Number(x) => Some(Val::Num(x)),
            }
        };
        let (Some(l), Some(r2)) = (side(r.left), side(r.right)) else { return false };
        let d = distance(l, r2);
        match (r.op, l, r2) {
            (Op::Near, ..) => d <= NEAR,
            (Op::Far, ..) => d > NEAR,
            (Op::Eq, ..) => d == 0.0,
            (Op::Ne, ..) => d != 0.0,
            (op, Val::Num(a), Val::Num(b)) => match op {
                Op::Lt => a < b,
                Op::Gt => a > b,
                Op::Le => a <= b,
                Op::Ge => a >= b,
                _ => false,
            },
            _ => false,
        }
    })
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Chain {
    pub rva: u64,
    pub offsets: Vec<u64>,
}

impl Chain {
    pub fn text(&self) -> String {
        let mut s = format!("main+{:#x}", self.rva);
        for o in &self.offsets {
            s.push_str(&format!(",{o:#x}"));
        }
        s
    }

    pub fn parse(text: &str) -> Option<Chain> {
        let mut parts = text.split(',');
        let rva = number(parts.next()?.trim().strip_prefix("main+")?)?;
        let offsets = parts.map(number).collect::<Option<Vec<_>>>()?;
        Some(Chain { rva, offsets })
    }

    pub fn resolve(&self, base: u64, read_u64: &mut dyn FnMut(u64) -> Option<u64>) -> Option<u64> {
        let mut at = base.checked_add(self.rva)?;
        for off in &self.offsets {
            let p = read_u64(at)?;
            if p < 0x10000 {
                return None;
            }
            at = p.checked_add(*off)?;
        }
        Some(at)
    }
}

pub fn number(text: &str) -> Option<u64> {
    let t = text.trim();
    match t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => t.parse().ok(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hop {
    pub at: u64,
    pub offsets: Vec<u64>,
}

pub struct ChainSearch {
    pub level: Vec<Hop>,
    pub found: Vec<(usize, Chain)>,
    pub roots: Vec<usize>,
    pub first_offset: u64,
    pub max_offset: u64,
    pub keep: usize,
}

impl ChainSearch {
    pub fn new(targets: &[u64], first_offset: u64, max_offset: u64) -> ChainSearch {
        ChainSearch {
            level: targets.iter().map(|&t| Hop { at: t, offsets: Vec::new() }).collect(),
            found: Vec::new(),
            roots: (0..targets.len()).collect(),
            first_offset,
            max_offset,
            keep: 2_000,
        }
    }

    pub fn step(&mut self, main: (u64, u64), each: &mut dyn FnMut(&mut dyn FnMut(u64, &[u8]))) -> usize {
        let first = self.level.iter().all(|h| h.offsets.is_empty());
        let reach = if first { self.first_offset } else { self.max_offset };
        let mut targets: Vec<(u64, usize)> = self.level.iter().enumerate().map(|(i, t)| (t.at, i)).collect();
        targets.sort();
        let mut next: Vec<Hop> = Vec::new();
        let mut next_roots: Vec<usize> = Vec::new();
        let mut per_root: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
        let level = &self.level;
        let roots = &self.roots;
        let found = &mut self.found;
        let keep = self.keep;
        each(&mut |addr, data| {
            let mut off = (addr.next_multiple_of(8) - addr) as usize;
            while off + 8 <= data.len() {
                let v = u64::from_le_bytes(data[off..off + 8].try_into().unwrap_or([0; 8]));
                off += 8;
                if v < 0x10000 {
                    continue;
                }
                let lo = targets.partition_point(|t| t.0 < v);
                for &(t, i) in targets[lo..].iter().take_while(|t| t.0 - v <= reach) {
                    let at = addr + off as u64 - 8;
                    let mut offsets = vec![t - v];
                    offsets.extend(level[i].offsets.iter().copied());
                    if at >= main.0 && at < main.0 + main.1 {
                        found.push((roots[i], Chain { rva: at - main.0, offsets }));
                    } else {
                        let n = per_root.entry(roots[i]).or_insert(0);
                        if *n < keep * 8 {
                            *n += 1;
                            next.push(Hop { at, offsets });
                            next_roots.push(roots[i]);
                        }
                    }
                }
            }
        });
        let mut order: Vec<usize> = (0..next.len()).collect();
        order.sort_by_key(|&i| (next_roots[i], next[i].offsets.iter().sum::<u64>()));
        let mut taken: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
        order.retain(|&i| {
            let n = taken.entry(next_roots[i]).or_insert(0);
            *n += 1;
            *n <= keep
        });
        self.level = order.iter().map(|&i| next[i].clone()).collect();
        self.roots = order.iter().map(|&i| next_roots[i]).collect();
        self.level.len()
    }

    pub fn best(&self, target: usize, n: usize) -> Vec<Chain> {
        let mut all: Vec<Chain> = self.found.iter().filter(|(t, _)| *t == target).map(|(_, c)| c.clone()).collect();
        all.sort_by_key(|c| (c.offsets.len(), c.offsets.iter().sum::<u64>(), c.rva));
        all.dedup();
        all.truncate(n);
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_read_and_hold() {
        let r: Vec<Rule> = ["s1~s3", "d(s1,s2)>2", "s2<s1", "s4=0"].iter().map(|t| rule(t).unwrap()).collect();
        let vals = |n: u32| match n {
            1 => Some(Val::Num(10.0)),
            2 => Some(Val::Num(5.0)),
            3 => Some(Val::Num(10.01)),
            4 => Some(Val::Num(0.0)),
            _ => None,
        };
        assert!(holds(&r, &vals));
        assert!(!holds(&[rule("s1>s2").unwrap(), rule("s5=1").unwrap()], &vals));
        assert!(rule("nonsense").is_none());
    }

    #[test]
    fn a_chain_search_finds_a_static_root_through_the_heap() {
        let main = (0x10_1000u64, 0x100u64);
        let object = 0x90_9000u64;
        let holder = 0x50_5000u64;
        let mut image = vec![0u8; 0x100];
        image[0x40..0x48].copy_from_slice(&holder.to_le_bytes());
        let mut heap = vec![0u8; 0x100];
        heap[0x10..0x18].copy_from_slice(&(object + 0x10).to_le_bytes());
        let blocks = vec![(main.0, image), (holder, heap)];
        let mut s = ChainSearch::new(&[object + 0x2a0], 0x4000, 0x1000);
        for _ in 0..3 {
            s.step(main, &mut |f| {
                for (a, d) in &blocks {
                    f(*a, d);
                }
            });
        }
        let best = s.best(0, 4);
        assert_eq!(best[0], Chain { rva: 0x40, offsets: vec![0x10, 0x290] });
        let mut mem = |a: u64| blocks.iter().find(|(b, d)| a >= *b && a + 8 <= b + d.len() as u64).map(|(b, d)| {
            let i = (a - b) as usize;
            u64::from_le_bytes(d[i..i + 8].try_into().unwrap())
        });
        assert_eq!(best[0].resolve(main.0, &mut mem), Some(object + 0x2a0));
        assert_eq!(Chain::parse(&best[0].text()), Some(best[0].clone()));
    }

    #[test]
    fn a_busy_target_leaves_room_for_the_others() {
        let main = (0x10_1000u64, 0x100u64);
        let busy = 0x90_0000u64;
        let quiet = 0xa0_0000u64;
        let holder = 0x50_0000u64;
        let mut heap = vec![0u8; 0x8_0000];
        for k in 0..30_000usize {
            heap[k * 8..k * 8 + 8].copy_from_slice(&busy.to_le_bytes());
        }
        heap[0x7_0000..0x7_0008].copy_from_slice(&quiet.to_le_bytes());
        let mut image = vec![0u8; 0x100];
        image[0x20..0x28].copy_from_slice(&(holder + 0x7_0000).to_le_bytes());
        let blocks = vec![(main.0, image), (holder, heap)];
        let mut s = ChainSearch::new(&[busy + 0x10, quiet + 0x20], 0x4000, 0x1000);
        for _ in 0..2 {
            s.step(main, &mut |f| {
                for (a, d) in &blocks {
                    f(*a, d);
                }
            });
        }
        assert_eq!(s.best(1, 1), vec![Chain { rva: 0x20, offsets: vec![0, 0x20] }]);
        assert!(s.level.iter().zip(&s.roots).filter(|(_, r)| **r == 0).count() <= s.keep);
    }

    #[test]
    fn the_first_hop_reaches_further_than_the_rest() {
        let main = (0x10_1000u64, 0x100u64);
        let object = 0x90_9000u64;
        let mut image = vec![0u8; 0x100];
        image[0..8].copy_from_slice(&object.to_le_bytes());
        let blocks = vec![(main.0, image)];
        let mut near = ChainSearch::new(&[object + 0x3000], 0x1000, 0x1000);
        near.step(main, &mut |f| f(blocks[0].0, &blocks[0].1));
        assert!(near.best(0, 1).is_empty());
        let mut far = ChainSearch::new(&[object + 0x3000], 0x4000, 0x1000);
        far.step(main, &mut |f| f(blocks[0].0, &blocks[0].1));
        assert_eq!(far.best(0, 1)[0].offsets, vec![0x3000]);
    }
}
