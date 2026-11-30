use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Subcommand, ValueEnum};
use vael_hle::scan::{self, Rule, Val, holds, rule, show};

#[derive(Args)]
pub struct GameScan {
    #[command(subcommand)]
    what: What,
}

#[derive(Subcommand)]
enum What {
    Info { dump: PathBuf },
    Find {
        dump: PathBuf,
        #[arg(long, value_enum)]
        r#type: Ty,
        #[arg(long = "where", required = true)]
        rules: Vec<String>,
        #[arg(long)]
        base: Option<u32>,
        #[arg(long, default_value_t = 60)]
        limit: usize,
    },
    Chains {
        dump: PathBuf,
        #[arg(long)]
        snap: u32,
        #[arg(long, value_parser = hex)]
        target: u64,
        #[arg(long, value_enum)]
        r#type: Ty,
        #[arg(long, default_value = "field")]
        name: String,
        #[arg(long = "where")]
        rules: Vec<String>,
        #[arg(long, default_value_t = 4)]
        depth: usize,
        #[arg(long, value_parser = hex, default_value = "0x1000")]
        max_offset: u64,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    Check {
        dump: PathBuf,
        #[arg(long)]
        fields: PathBuf,
    },
    Stacks {
        dir: PathBuf,
    },
    Vtables {
        dump: PathBuf,
        #[arg(long)]
        snap: u32,
        #[arg(long, default_value_t = 40)]
        top: usize,
        #[arg(long, value_parser = hex)]
        of: Option<u64>,
    },
}

fn hex(s: &str) -> Result<u64, String> {
    let t = s.trim();
    match t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        Some(h) => u64::from_str_radix(h, 16).map_err(|e| e.to_string()),
        None => t.parse().map_err(|e: std::num::ParseIntError| e.to_string()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum Ty {
    F32,
    I32,
    U32,
    U8,
    Vec3,
}

impl Ty {
    fn bytes(self) -> usize {
        match self {
            Ty::F32 | Ty::I32 | Ty::U32 => 4,
            Ty::U8 => 1,
            Ty::Vec3 => 12,
        }
    }

    fn align(self) -> usize {
        if self == Ty::U8 { 1 } else { 4 }
    }

    fn name(self) -> &'static str {
        match self {
            Ty::F32 => "f32",
            Ty::I32 => "i32",
            Ty::U32 => "u32",
            Ty::U8 => "u8",
            Ty::Vec3 => "vec3",
        }
    }
}

impl From<Ty> for scan::Ty {
    fn from(t: Ty) -> scan::Ty {
        match t {
            Ty::F32 => scan::Ty::F32,
            Ty::I32 => scan::Ty::I32,
            Ty::U32 => scan::Ty::U32,
            Ty::U8 => scan::Ty::U8,
            Ty::Vec3 => scan::Ty::Vec3,
        }
    }
}

pub(crate) fn decode(ty: Ty, b: &[u8]) -> Option<Val> {
    scan::decode(ty.into(), b)
}

struct Run {
    addr: u64,
    len: u32,
    offset: u64,
}

struct Snap {
    n: u32,
    file: File,
    runs: Vec<Run>,
    regions: Vec<(u64, u64, String)>,
}

fn snap_dirs(dump: &Path) -> Result<BTreeMap<u32, PathBuf>> {
    let mut out = BTreeMap::new();
    for e in std::fs::read_dir(dump).with_context(|| format!("reading {}", dump.display()))? {
        let e = e?;
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some(n) = name.strip_prefix("snap-").and_then(|n| n.parse().ok())
            && e.path().join("pages.bin").is_file()
        {
            out.insert(n, e.path());
        }
    }
    Ok(out)
}

fn index(path: &Path) -> Result<Vec<Run>> {
    let mut r = BufReader::with_capacity(1 << 20, File::open(path).with_context(|| format!("opening {}", path.display()))?);
    let total = r.get_ref().metadata()?.len();
    let mut runs = Vec::new();
    let mut at = 0u64;
    let mut head = [0u8; 16];
    while at + 16 <= total {
        r.read_exact(&mut head)?;
        let addr = u64::from_le_bytes(head[..8].try_into()?);
        let len = u32::from_le_bytes(head[8..12].try_into()?);
        runs.push(Run { addr, len, offset: at + 16 });
        r.seek_relative(i64::from(len))?;
        at += 16 + u64::from(len);
    }
    Ok(runs)
}

fn merged(mut regions: Vec<(u64, u64, String)>) -> Vec<(u64, u64, String)> {
    regions.sort_by_key(|r| r.0);
    let mut out: Vec<(u64, u64, String)> = Vec::with_capacity(regions.len());
    for r in regions {
        match out.last_mut() {
            Some(last) if last.1 >= r.0 => {
                last.1 = last.1.max(r.1);
                if last.2 != r.2 && !last.2.contains(&r.2) {
                    last.2 = format!("{}+{}", last.2, r.2);
                }
            }
            _ => out.push(r),
        }
    }
    out
}

impl Snap {
    fn open(n: u32, dir: &Path) -> Result<Snap> {
        let runs = index(&dir.join("pages.bin"))?;
        let mut regions = Vec::new();
        let text = std::fs::read_to_string(dir.join("regions.tsv")).unwrap_or_default();
        for line in text.lines().skip(1) {
            let c: Vec<&str> = line.split('\t').collect();
            if c.len() >= 4
                && let (Ok(a), Ok(l)) = (hex(c[0]), hex(c[1]))
            {
                regions.push((a, a + l, c[3].to_owned()));
            }
        }
        Ok(Snap { n, file: File::open(dir.join("pages.bin"))?, runs, regions: merged(regions) })
    }

    fn mapped(&self, addr: u64, len: u64) -> bool {
        let i = self.regions.partition_point(|r| r.1 <= addr);
        self.regions.get(i).is_some_and(|r| r.0 <= addr && addr + len <= r.1)
    }

    fn read(&mut self, addr: u64, out: &mut [u8]) -> bool {
        if !self.mapped(addr, out.len() as u64) {
            return false;
        }
        out.fill(0);
        let end = addr + out.len() as u64;
        let mut i = self.runs.partition_point(|r| r.addr + u64::from(r.len) <= addr);
        while let Some(r) = self.runs.get(i) {
            if r.addr >= end {
                break;
            }
            let from = addr.max(r.addr);
            let to = end.min(r.addr + u64::from(r.len));
            if self.file.seek(SeekFrom::Start(r.offset + (from - r.addr))).is_err() {
                return false;
            }
            if self.file.read_exact(&mut out[(from - addr) as usize..(to - addr) as usize]).is_err() {
                return false;
            }
            i += 1;
        }
        true
    }

    fn u64_at(&mut self, addr: u64) -> Option<u64> {
        let mut b = [0u8; 8];
        self.read(addr, &mut b).then(|| u64::from_le_bytes(b))
    }

    fn value(&mut self, addr: u64, ty: Ty) -> Option<Val> {
        let mut b = vec![0u8; ty.bytes()];
        if !self.read(addr, &mut b) {
            return None;
        }
        decode(ty, &b)
    }

    fn each_run(&mut self, mut f: impl FnMut(u64, &[u8])) -> Result<()> {
        let mut r = BufReader::with_capacity(4 << 20, self.file.try_clone()?);
        r.seek(SeekFrom::Start(0))?;
        let mut buf = Vec::new();
        for run in &self.runs {
            r.seek(SeekFrom::Start(run.offset))?;
            buf.resize(run.len as usize, 0);
            r.read_exact(&mut buf)?;
            f(run.addr, &buf);
        }
        Ok(())
    }
}

struct Dump {
    dir: PathBuf,
    snaps: BTreeMap<u32, PathBuf>,
    main: (u64, u64),
    sections: Vec<(String, u64, u64, u32)>,
}

impl Dump {
    fn open(dir: &Path) -> Result<Dump> {
        let snaps = snap_dirs(dir)?;
        if snaps.is_empty() {
            bail!("no snap-NNN folders with pages.bin in {}", dir.display());
        }
        let images = std::fs::read_to_string(dir.join("images.tsv")).context("images.tsv")?;
        let main_line = images.lines().find(|l| l.ends_with("\tmain")).ok_or_else(|| anyhow!("images.tsv names no main image"))?;
        let c: Vec<&str> = main_line.split('\t').collect();
        let main = (hex(c[0]).map_err(|e| anyhow!(e))?, hex(c[1]).map_err(|e| anyhow!(e))?);
        let main_name = c[2].to_owned();
        let mut sections = Vec::new();
        for line in std::fs::read_to_string(dir.join("sections.tsv")).unwrap_or_default().lines().skip(1) {
            let c: Vec<&str> = line.split('\t').collect();
            if c.len() == 5
                && c[0] == main_name
                && let (Ok(rva), Ok(size), Ok(flags)) = (hex(c[2]), hex(c[3]), hex(c[4]))
            {
                sections.push((c[1].to_owned(), rva, size, flags as u32));
            }
        }
        Ok(Dump { dir: dir.to_owned(), snaps, main, sections })
    }

    fn snap(&self, n: u32) -> Result<Snap> {
        let dir = self.snaps.get(&n).ok_or_else(|| anyhow!("no snapshot {n} in {}", self.dir.display()))?;
        Snap::open(n, dir)
    }

    fn in_main(&self, addr: u64) -> bool {
        addr >= self.main.0 && addr < self.main.0 + self.main.1
    }

    fn section_of(&self, addr: u64) -> Option<&(String, u64, u64, u32)> {
        if !self.in_main(addr) {
            return None;
        }
        let rva = addr - self.main.0;
        self.sections.iter().find(|s| rva >= s.1 && rva < s.1 + s.2.max(1))
    }

    fn executable(&self, addr: u64) -> bool {
        self.section_of(addr).is_some_and(|s| s.3 & 0x2000_0000 != 0)
    }
}

fn info(dump: &Path) -> Result<()> {
    let d = Dump::open(dump)?;
    println!("main image {:#x} size {:#x}, {} sections", d.main.0, d.main.1, d.sections.len());
    for (n, dir) in &d.snaps {
        let text = std::fs::read_to_string(dir.join("info.txt")).unwrap_or_default();
        let get = |k: &str| text.lines().find_map(|l| l.strip_prefix(k).map(|v| v.trim().to_owned())).unwrap_or_default();
        println!("snap {n:3}: {} MB, {} pieces, at {} s, frame {}", get("nonzero_bytes").parse::<u64>().unwrap_or(0) >> 20, get("pieces"), get("seconds_since_dump_start"), get("frame"));
    }
    Ok(())
}

fn find(dump: &Path, ty: Ty, rules: &[String], base: Option<u32>, limit: usize) -> Result<()> {
    let d = Dump::open(dump)?;
    let rules: Vec<Rule> = rules.iter().map(|r| rule(r).ok_or_else(|| anyhow!("rule not understood: {r}"))).collect::<Result<_>>()?;
    let mut used: Vec<u32> = rules.iter().flat_map(Rule::snaps).collect();
    used.sort();
    used.dedup();
    let base = base.or_else(|| used.first().copied()).ok_or_else(|| anyhow!("the rules name no snapshot"))?;
    let mut base_snap = d.snap(base)?;
    let mut others: HashMap<u32, Snap> = used.iter().filter(|&&n| n != base).map(|&n| Ok((n, d.snap(n)?))).collect::<Result<_>>()?;
    let mut found: Vec<(u64, Vec<Option<Val>>)> = Vec::new();
    let mut total = 0usize;
    let mut chunks: HashMap<u32, Vec<u8>> = HashMap::new();
    base_snap.each_run(|addr, data| {
        for (n, s) in others.iter_mut() {
            let mut buf = vec![0u8; data.len()];
            if !s.read(addr, &mut buf) {
                buf.clear();
            }
            chunks.insert(*n, buf);
        }
        let step = ty.align();
        let mut off = 0usize;
        while off + ty.bytes() <= data.len() {
            let value = |n: u32| -> Option<Val> {
                let b = if n == base { data } else { chunks.get(&n).map(Vec::as_slice).filter(|b| !b.is_empty())? };
                decode(ty, &b[off..off + ty.bytes()])
            };
            if holds(&rules, &value) {
                total += 1;
                if found.len() < limit {
                    found.push((addr + off as u64, used.iter().map(|&n| value(n)).collect()));
                }
            }
            off += step;
        }
    })?;
    println!("{total} places hold every rule ({} shown); snapshots {:?}", found.len(), used);
    for (addr, vals) in found {
        let owner = base_snap.regions.iter().find(|r| r.0 <= addr && addr < r.1).map_or("?", |r| r.2.as_str());
        let vals: Vec<String> = vals.into_iter().map(show).collect();
        println!("{addr:#x}  {owner:12}  {}", vals.join("  "));
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct Chain {
    rva: u64,
    offsets: Vec<u64>,
}

impl Chain {
    fn text(&self) -> String {
        let mut s = format!("main+{:#x}", self.rva);
        for o in &self.offsets {
            s.push_str(&format!(",{o:#x}"));
        }
        s
    }

    fn resolve(&self, base: u64, snap: &mut Snap) -> Option<u64> {
        let mut at = base + self.rva;
        for off in &self.offsets {
            let p = snap.u64_at(at)?;
            if p < 0x10000 {
                return None;
            }
            at = p.checked_add(*off)?;
        }
        Some(at)
    }
}

#[allow(clippy::too_many_arguments)]
fn chains(dump: &Path, n: u32, target: u64, ty: Ty, name: &str, rules: &[String], depth: usize, max_offset: u64, limit: usize) -> Result<()> {
    let d = Dump::open(dump)?;
    let rules: Vec<Rule> = rules.iter().map(|r| rule(r).ok_or_else(|| anyhow!("rule not understood: {r}"))).collect::<Result<_>>()?;
    let mut snap = d.snap(n)?;
    let mut level: Vec<(u64, Vec<u64>)> = vec![(target, Vec::new())];
    let mut found: Vec<Chain> = Vec::new();
    const KEEP: usize = 20_000;
    for step in 0..depth {
        let mut targets: Vec<(u64, usize)> = level.iter().enumerate().map(|(i, t)| (t.0, i)).collect();
        targets.sort();
        let mut next: Vec<(u64, Vec<u64>)> = Vec::new();
        let main = d.main;
        snap.each_run(|addr, data| {
            for off in (0..data.len().saturating_sub(7)).step_by(8) {
                let v = u64::from_le_bytes(data[off..off + 8].try_into().unwrap_or([0; 8]));
                if v < 0x10000 {
                    continue;
                }
                let first = targets.partition_point(|t| t.0 < v);
                for &(t, i) in targets[first..].iter().take_while(|t| t.0 - v <= max_offset) {
                    let at = addr + off as u64;
                    let mut offsets = vec![t - v];
                    offsets.extend(level[i].1.iter().copied());
                    if at >= main.0 && at < main.0 + main.1 {
                        found.push(Chain { rva: at - main.0, offsets });
                    } else if next.len() < KEEP {
                        next.push((at, offsets));
                    }
                }
            }
        })?;
        eprintln!("level {}: {} pointers on, {} static chains so far", step + 1, next.len(), found.len());
        if next.is_empty() {
            break;
        }
        next.sort_by_key(|c| c.1.iter().sum::<u64>());
        level = next;
    }
    let snaps: Vec<u32> = d.snaps.keys().copied().collect();
    let mut opened: Vec<Snap> = snaps.iter().map(|&k| d.snap(k)).collect::<Result<_>>()?;
    let mut rows = Vec::new();
    for c in &found {
        let mut values = HashMap::new();
        let mut resolved = 0;
        for s in opened.iter_mut() {
            if let Some(at) = c.resolve(d.main.0, s) {
                resolved += 1;
                values.insert(s.n, s.value(at, ty));
            }
        }
        let ok = resolved == opened.len() && holds(&rules, &|k| values.get(&k).copied().flatten());
        rows.push((ok, resolved, c.clone(), values));
    }
    rows.sort_by_key(|r| (!r.0, std::cmp::Reverse(r.1), r.2.offsets.len(), r.2.offsets.iter().sum::<u64>()));
    println!("{} static chains reach {target:#x} in snapshot {n}; resolved in each of {} snapshots, rules checked:", found.len(), opened.len());
    for (ok, resolved, c, values) in rows.iter().take(limit) {
        let vals: Vec<String> = snaps.iter().map(|k| format!("s{k}={}", show(values.get(k).copied().flatten()))).collect();
        println!("{} {resolved}/{}  field {name} {} {}  {}", if *ok { "HOLDS" } else { "fails" }, opened.len(), ty.name(), c.text(), vals.join(" "));
    }
    Ok(())
}

fn check(dump: &Path, fields: &Path) -> Result<()> {
    let d = Dump::open(dump)?;
    let text = std::fs::read_to_string(fields).with_context(|| format!("reading {}", fields.display()))?;
    let mut opened: Vec<Snap> = d.snaps.keys().map(|&k| d.snap(k)).collect::<Result<_>>()?;
    for line in text.lines() {
        let w: Vec<&str> = line.split_whitespace().collect();
        let ["field", name, ty, at, ..] = w.as_slice() else { continue };
        let ty = match *ty {
            "f32" => Ty::F32,
            "i32" => Ty::I32,
            "u32" => Ty::U32,
            "u8" => Ty::U8,
            "vec3" => Ty::Vec3,
            _ => continue,
        };
        let mut parts = at.split(',');
        let Some(rva) = parts.next().and_then(|p| p.strip_prefix("main+")).and_then(|p| hex(p).ok()) else { continue };
        let Ok(offsets) = parts.map(hex).collect::<Result<Vec<u64>, _>>() else { continue };
        let c = Chain { rva, offsets };
        let vals: Vec<String> = opened
            .iter_mut()
            .map(|s| {
                let v = c.resolve(d.main.0, s).and_then(|a| s.value(a, ty));
                format!("s{}={}", s.n, show(v))
            })
            .collect();
        println!("{name:24} {}", vals.join(" "));
    }
    Ok(())
}

fn vtables(dump: &Path, n: u32, top: usize, of: Option<u64>) -> Result<()> {
    let d = Dump::open(dump)?;
    let runs = index(&d.dir.join("main-image.bin"))?;
    let regions = vec![(d.main.0, d.main.0 + d.main.1, "image".to_owned())];
    let mut image = Snap { n: 0, file: File::open(d.dir.join("main-image.bin"))?, runs, regions };
    let mut known: HashMap<u64, bool> = HashMap::new();
    let mut is_vtable = |v: u64, image: &mut Snap| -> bool {
        *known.entry(v).or_insert_with(|| {
            d.in_main(v) && !d.executable(v) && (0..2).all(|k| image.u64_at(v + 8 * k).is_some_and(|f| d.executable(f)))
        })
    };
    let mut snap = d.snap(n)?;
    if let Some(addr) = of {
        let from = addr.saturating_sub(0x4000) & !7;
        let mut buf = vec![0u8; (addr - from + 8) as usize];
        if !snap.read(from, &mut buf) {
            bail!("{addr:#x} is not in snapshot {n}");
        }
        for at in (from..=addr).rev().step_by(8) {
            let i = (at - from) as usize;
            let v = u64::from_le_bytes(buf[i..i + 8].try_into()?);
            if is_vtable(v, &mut image) {
                println!("{addr:#x} is {:#x} into an object at {at:#x} whose vtable is main+{:#x}", addr - at, v - d.main.0);
                return Ok(());
            }
        }
        println!("no vtable within 0x4000 below {addr:#x}");
        return Ok(());
    }
    let mut counts: HashMap<u64, (u64, u64)> = HashMap::new();
    snap.each_run(|addr, data| {
        for off in (0..data.len().saturating_sub(7)).step_by(8) {
            let v = u64::from_le_bytes(data[off..off + 8].try_into().unwrap_or([0; 8]));
            if d.in_main(v) && is_vtable(v, &mut image) {
                let e = counts.entry(v).or_insert((0, addr + off as u64));
                e.0 += 1;
            }
        }
    })?;
    let mut rows: Vec<_> = counts.into_iter().collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.1.0));
    println!("{} vtables in use in snapshot {n}", rows.len());
    for (v, (count, first)) in rows.into_iter().take(top) {
        println!("main+{:#x}  {count:8} objects  first at {first:#x}", v - d.main.0);
    }
    Ok(())
}

pub fn run(scan: GameScan) -> Result<()> {
    match scan.what {
        What::Info { dump } => info(&dump),
        What::Find { dump, r#type, rules, base, limit } => find(&dump, r#type, &rules, base, limit),
        What::Chains { dump, snap, target, r#type, name, rules, depth, max_offset, limit } => {
            chains(&dump, snap, target, r#type, &name, &rules, depth, max_offset, limit)
        }
        What::Check { dump, fields } => check(&dump, &fields),
        What::Vtables { dump, snap, top, of } => vtables(&dump, snap, top, of),
        What::Stacks { dir } => vael_hle::discover_summary(&dir, &mut std::io::stdout().lock()).with_context(|| format!("reading {}", dir.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dump_with(dir: &Path, snaps: &[Vec<(u64, Vec<u8>)>], main: (u64, u64)) {
        std::fs::write(dir.join("images.tsv"), format!("base\tsize\tfile\n{:#x}\t{:#x}\tgame.exe\tmain\n", main.0, main.1)).unwrap();
        std::fs::write(dir.join("sections.tsv"), "image\tname\trva\tsize\tflags\ngame.exe\t.text\t0x0\t0x100\t0x60000020\ngame.exe\t.data\t0x100\t0x100\t0xc0000040\n").unwrap();
        for (i, runs) in snaps.iter().enumerate() {
            let s = dir.join(format!("snap-{:03}", i + 1));
            std::fs::create_dir_all(&s).unwrap();
            let mut pages = Vec::new();
            let mut regions = String::from("start\tlength\tprotect\towner\n");
            for (addr, bytes) in runs {
                pages.extend(addr.to_le_bytes());
                pages.extend((bytes.len() as u32).to_le_bytes());
                pages.extend(0u32.to_le_bytes());
                pages.extend(bytes);
                regions.push_str(&format!("{addr:#x}\t{:#x}\trw\ttitle\n", bytes.len()));
            }
            std::fs::write(s.join("pages.bin"), pages).unwrap();
            std::fs::write(s.join("regions.tsv"), regions).unwrap();
        }
    }

    fn heap(pos: [f32; 3], health: f32) -> Vec<u8> {
        let mut b = vec![0u8; 0x200];
        b[0x80..0x88].copy_from_slice(&0x1000_0000u64.to_le_bytes());
        for (i, c) in pos.iter().enumerate() {
            b[0x90 + 4 * i..0x94 + 4 * i].copy_from_slice(&c.to_le_bytes());
        }
        b[0x120..0x124].copy_from_slice(&health.to_le_bytes());
        b
    }

    #[test]
    fn neighbouring_regions_read_as_one() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..").join("target").join(format!("game-scan-split-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let main = (0x1_4000_0000u64, 0x200u64);
        let object = 0x2_0000_0000u64;
        dump_with(&dir, &[vec![(object, heap([100.0, 200.0, 30.0], 200.0))], vec![(object, heap([100.0, 200.0, 30.0], 200.0))]], main);
        let regions = format!("start	length	protect	owner
{object:#x}	0x100	r	title
{:#x}	0x100	rw	title
", object + 0x100);
        std::fs::write(dir.join("snap-002").join("regions.tsv"), regions).unwrap();
        let d = Dump::open(&dir).unwrap();
        let mut s2 = d.snap(2).unwrap();
        assert_eq!(s2.regions.len(), 1);
        assert_eq!(s2.value(object + 0x120, Ty::F32), Some(Val::Num(200.0)));
        let mut buf = vec![0u8; 0x200];
        assert!(s2.read(object, &mut buf));
        assert!(!s2.read(object + 0x1f0, &mut [0u8; 0x20]));
        find(&dir, Ty::F32, &["s1=200".into(), "s2=s1".into()], None, 5).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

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
    fn finds_a_moved_position_and_its_static_chain() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..").join("target").join(format!("game-scan-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let main = (0x1_4000_0000u64, 0x200u64);
        let object = 0x2_0000_0000u64;
        let mut statics = vec![0u8; 0x100];
        statics[0x40..0x48].copy_from_slice(&object.to_le_bytes());
        let snaps = vec![
            vec![(main.0 + 0x100, statics.clone()), (object, heap([100.0, 200.0, 30.0], 200.0))],
            vec![(main.0 + 0x100, statics.clone()), (object, heap([110.0, 205.0, 30.0], 150.0))],
            vec![(main.0 + 0x100, statics.clone()), (object, heap([100.0, 200.0, 30.0], 150.0))],
        ];
        dump_with(&dir, &snaps, main);
        let d = Dump::open(&dir).unwrap();
        let mut s1 = d.snap(1).unwrap();
        assert_eq!(s1.value(object + 0x90, Ty::Vec3), Some(Val::V3([100.0, 200.0, 30.0])));
        let c = Chain { rva: 0x140, offsets: vec![0x90] };
        assert_eq!(c.resolve(main.0, &mut s1), Some(object + 0x90));
        find(&dir, Ty::Vec3, &["s1~s3".into(), "d(s1,s2)>2".into()], None, 10).unwrap();
        chains(&dir, 1, object + 0x90, Ty::Vec3, "player_position", &["s1~s3".into(), "d(s1,s2)>2".into()], 3, 0x1000, 5).unwrap();
        let fields = dir.join("fields.txt");
        std::fs::write(&fields, "field health f32 main+0x140,0x120 max=200\n").unwrap();
        check(&dir, &fields).unwrap();
        let mut s2 = d.snap(2).unwrap();
        let h = Chain { rva: 0x140, offsets: vec![0x120] }.resolve(main.0, &mut s2).unwrap();
        assert_eq!(s2.value(h, Ty::F32), Some(Val::Num(150.0)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
