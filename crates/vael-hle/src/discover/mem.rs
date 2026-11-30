use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;

use crate::scan::{Ty, Val, raw};

pub trait Mem: Sync {
    fn read(&self, at: u64, out: &mut [u8]) -> bool;
    fn write(&self, at: u64, bytes: &[u8]) -> bool;
    fn blocks(&self) -> Vec<(u64, u64)>;
    fn main(&self) -> (u64, u64);

    fn value(&self, at: u64, ty: Ty) -> Option<Val> {
        let mut b = [0u8; 12];
        let b = &mut b[..ty.bytes()];
        self.read(at, b).then(|| raw(ty, b))
    }

    fn put(&self, at: u64, ty: Ty, v: Val) -> bool {
        let bytes: Vec<u8> = match (ty, v) {
            (Ty::F32, Val::Num(n)) => (n as f32).to_le_bytes().to_vec(),
            (Ty::I32, Val::Num(n)) => (n as i32).to_le_bytes().to_vec(),
            (Ty::U32, Val::Num(n)) => (n as u32).to_le_bytes().to_vec(),
            (Ty::U8, Val::Num(n)) => vec![n as u8],
            (Ty::Vec3, Val::V3(p)) => p.iter().flat_map(|c| (*c as f32).to_le_bytes()).collect(),
            _ => return false,
        };
        self.write(at, &bytes)
    }

    fn read_u64(&self, at: u64) -> Option<u64> {
        let mut b = [0u8; 8];
        self.read(at, &mut b).then(|| u64::from_le_bytes(b))
    }

    fn each(&self, f: &mut dyn FnMut(u64, &[u8])) {
        const CHUNK: u64 = 1 << 20;
        let mut buf = vec![0u8; CHUNK as usize];
        for (at, len) in self.blocks() {
            let mut a = at;
            while a < at + len {
                let n = (at + len - a).min(CHUNK) as usize;
                if self.read(a, &mut buf[..n]) {
                    f(a, &buf[..n]);
                } else {
                    for page in (0..n).step_by(4096) {
                        let m = 4096.min(n - page);
                        if self.read(a + page as u64, &mut buf[page..page + m]) {
                            f(a + page as u64, &buf[page..page + m]);
                        }
                    }
                }
                a += n as u64;
            }
        }
    }
}

pub fn baseline(mem: &dyn Mem, path: &Path) -> std::io::Result<u64> {
    let mut out = BufWriter::with_capacity(8 << 20, std::fs::File::create(path)?);
    let mut bytes = 0u64;
    let mut err = None;
    mem.each(&mut |at, data| {
        if err.is_some() {
            return;
        }
        let mut page = 0;
        while page < data.len() {
            let n = 4096.min(data.len() - page);
            if data[page..page + n].iter().all(|&b| b == 0) {
                page += n;
                continue;
            }
            let first = page;
            while page < data.len() {
                let n = 4096.min(data.len() - page);
                if data[page..page + n].iter().all(|&b| b == 0) {
                    break;
                }
                page += n;
            }
            let r = (|| {
                out.write_all(&(at + first as u64).to_le_bytes())?;
                out.write_all(&((page - first) as u32).to_le_bytes())?;
                out.write_all(&0u32.to_le_bytes())?;
                out.write_all(&data[first..page])
            })();
            if let Err(e) = r {
                err = Some(e);
                return;
            }
            bytes += (page - first) as u64;
        }
    });
    if let Some(e) = err {
        return Err(e);
    }
    out.flush()?;
    Ok(bytes)
}

pub type Test = dyn Fn(&[u8], &[u8]) -> bool + Sync;

pub struct Want<'a> {
    pub ty: Ty,
    pub test: &'a Test,
    pub cap: usize,
}

pub type Hit = (u64, [u8; 12]);

pub fn diff(mem: &dyn Mem, path: &Path, wants: &[Want]) -> std::io::Result<Vec<Vec<Hit>>> {
    let mut r = BufReader::with_capacity(8 << 20, std::fs::File::open(path)?);
    let mut found: Vec<Vec<Hit>> = wants.iter().map(|_| Vec::new()).collect();
    let mut head = [0u8; 16];
    let mut old = Vec::new();
    let mut new = Vec::new();
    loop {
        match r.read_exact(&mut head) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e),
        }
        let at = u64::from_le_bytes(head[..8].try_into().unwrap_or([0; 8]));
        let len = u32::from_le_bytes(head[8..12].try_into().unwrap_or([0; 4])) as usize;
        old.resize(len, 0);
        r.read_exact(&mut old)?;
        new.resize(len, 0);
        if !mem.read(at, &mut new) {
            continue;
        }
        for (w, out) in wants.iter().zip(found.iter_mut()) {
            let size = w.ty.bytes();
            let mut off = 0;
            while off + size <= len && out.len() < w.cap {
                if (w.test)(&old[off..off + size], &new[off..off + size]) {
                    let mut keep = [0u8; 12];
                    keep[..size].copy_from_slice(&old[off..off + size]);
                    out.push((at + off as u64, keep));
                }
                off += w.ty.align();
            }
        }
    }
    Ok(found)
}

pub fn chains(mem: &dyn Mem, targets: &[u64], depth: usize) -> crate::scan::ChainSearch {
    let mut s = crate::scan::ChainSearch::new(targets, 0x4000, 0x1000);
    for _ in 0..depth {
        let main = mem.main();
        if s.step(main, &mut |f| mem.each(f)) == 0 {
            break;
        }
    }
    s
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use std::sync::Mutex;

    pub struct Fake {
        pub blocks: Mutex<Vec<(u64, Vec<u8>)>>,
        pub main: (u64, u64),
    }

    impl Fake {
        pub fn new(main: (u64, u64), blocks: Vec<(u64, Vec<u8>)>) -> Fake {
            Fake { blocks: Mutex::new(blocks), main }
        }

        pub fn set(&self, at: u64, bytes: &[u8]) {
            assert!(self.write(at, bytes));
        }
    }

    impl Mem for Fake {
        fn read(&self, at: u64, out: &mut [u8]) -> bool {
            let b = self.blocks.lock().unwrap();
            for (a, d) in b.iter() {
                if at >= *a && at + out.len() as u64 <= a + d.len() as u64 {
                    let i = (at - a) as usize;
                    out.copy_from_slice(&d[i..i + out.len()]);
                    return true;
                }
            }
            false
        }

        fn write(&self, at: u64, bytes: &[u8]) -> bool {
            let mut b = self.blocks.lock().unwrap();
            for (a, d) in b.iter_mut() {
                if at >= *a && at + bytes.len() as u64 <= *a + d.len() as u64 {
                    let i = (at - *a) as usize;
                    d[i..i + bytes.len()].copy_from_slice(bytes);
                    return true;
                }
            }
            false
        }

        fn blocks(&self) -> Vec<(u64, u64)> {
            self.blocks.lock().unwrap().iter().map(|(a, d)| (*a, d.len() as u64)).collect()
        }

        fn main(&self) -> (u64, u64) {
            self.main
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::Fake;
    use super::*;

    #[test]
    fn a_baseline_and_a_diff_find_what_changed_as_asked() {
        let main = (0x1000u64, 0x1000u64);
        let heap = 0x10_0000u64;
        let mut h = vec![0u8; 0x3000];
        h[0x10..0x14].copy_from_slice(&200f32.to_le_bytes());
        h[0x2010..0x2014].copy_from_slice(&200f32.to_le_bytes());
        let m = Fake::new(main, vec![(main.0, vec![0u8; 0x1000]), (heap, h)]);
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("base.bin");
        let written = baseline(&m, &file).unwrap();
        assert_eq!(written, 0x2000);
        m.set(heap + 0x10, &150f32.to_le_bytes());
        let hurt = |o: &[u8], n: &[u8]| {
            let (Val::Num(a), Val::Num(b)) = (raw(Ty::F32, o), raw(Ty::F32, n)) else { return false };
            (50.0..=5000.0).contains(&a) && b < a - 0.5
        };
        let same = |o: &[u8], n: &[u8]| o == n && raw(Ty::F32, o) == Val::Num(200.0);
        let found = diff(&m, &file, &[Want { ty: Ty::F32, test: &hurt, cap: 10 }, Want { ty: Ty::F32, test: &same, cap: 10 }]).unwrap();
        assert_eq!(found[0].iter().map(|h| h.0).collect::<Vec<_>>(), vec![heap + 0x10]);
        assert_eq!(f32::from_le_bytes(found[0][0].1[..4].try_into().unwrap()), 200.0);
        assert_eq!(found[1].iter().map(|h| h.0).collect::<Vec<_>>(), vec![heap + 0x2010]);
    }
}
