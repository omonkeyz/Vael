use std::collections::{HashMap, HashSet};
use std::sync::RwLock;
use std::sync::atomic::{AtomicUsize, Ordering};

static IMAGE_BASE: AtomicUsize = AtomicUsize::new(0);
static IMAGE_SIZE: AtomicUsize = AtomicUsize::new(0);

pub fn set_title_image(base: usize, size: usize) {
    IMAGE_SIZE.store(size, Ordering::Release);
    IMAGE_BASE.store(base, Ordering::Release);
}

pub(crate) fn title_image() -> Option<(usize, usize)> {
    match IMAGE_BASE.load(Ordering::Acquire) {
        0 => None,
        base => Some((base, IMAGE_SIZE.load(Ordering::Acquire))),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ty {
    F32,
    I32,
    U32,
    U8,
    Vec3,
}

impl Ty {
    pub(crate) fn bytes(self) -> usize {
        match self {
            Ty::F32 | Ty::I32 | Ty::U32 => 4,
            Ty::U8 => 1,
            Ty::Vec3 => 12,
        }
    }

    fn parse(text: &str) -> Option<Ty> {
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

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Field {
    pub(crate) name: String,
    pub(crate) ty: Ty,
    pub(crate) max: Option<f64>,
    pub(crate) rva: usize,
    pub(crate) offsets: Vec<usize>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Fields {
    pub(crate) fields: Vec<Field>,
    pub(crate) values: HashMap<String, u64>,
    pub(crate) verified: HashSet<String>,
    pub(crate) recipes: Vec<super::calls::Recipe>,
}

fn number(text: &str) -> Option<u64> {
    let t = text.trim();
    match t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => t.parse().ok(),
    }
}

fn chain(text: &str) -> Option<(usize, Vec<usize>)> {
    let mut parts = text.split(',');
    let first = parts.next()?.trim().strip_prefix("main+")?;
    let rva = number(first)? as usize;
    let offsets = parts.map(|p| number(p).map(|v| v as usize)).collect::<Option<Vec<_>>>()?;
    Some((rva, offsets))
}

impl Fields {
    pub(crate) fn parse(text: &str) -> (Fields, Vec<String>) {
        let mut out = Fields::default();
        let mut errors = Vec::new();
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let words: Vec<&str> = line.split_whitespace().collect();
            let parsed = match words.as_slice() {
                ["field", name, ty, at, rest @ ..] => (|| {
                    let ty = Ty::parse(ty)?;
                    let (rva, offsets) = chain(at)?;
                    let mut max = None;
                    for w in rest {
                        let v = w.strip_prefix("max=")?;
                        max = Some(v.parse::<f64>().ok()?);
                    }
                    out.fields.push(Field { name: (*name).to_owned(), ty, max, rva, offsets });
                    Some(())
                })(),
                ["value", name, v] => number(v).map(|v| {
                    out.values.insert((*name).to_owned(), v);
                }),
                ["verified", key] => {
                    out.verified.insert((*key).to_owned());
                    Some(())
                }
                ["call", rest @ ..] => super::calls::recipe(rest).map(|r| out.recipes.push(r)),
                _ => None,
            };
            if parsed.is_none() {
                errors.push(format!("line {}: {line}", n + 1));
            }
        }
        (out, errors)
    }

    pub(crate) fn named<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a Field> + 'a {
        let name = name.to_owned();
        self.fields.iter().filter(move |f| f.name == name)
    }

    pub(crate) fn first(&self, name: &str) -> Option<&Field> {
        self.named(name).next()
    }

    pub(crate) fn recipe(&self, key: &str) -> Option<&super::calls::Recipe> {
        self.recipes.iter().find(|r| r.key == key)
    }
}

fn from_file(path: &std::path::Path) -> Option<Fields> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let (fields, errors) = Fields::parse(&text);
            tracing::info!(path = %path.display(), fields = fields.fields.len(), values = fields.values.len(), bad = errors.len(), "game fields loaded");
            for e in errors {
                tracing::warn!("game fields: not understood: {e}");
            }
            Some(fields)
        }
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "game fields not read");
            None
        }
    }
}

static CURRENT: RwLock<Option<&'static Fields>> = RwLock::new(None);

fn keep(fields: Fields) -> &'static Fields {
    Box::leak(Box::new(fields))
}

pub(crate) fn loaded() -> &'static Fields {
    if let Some(f) = *CURRENT.read().unwrap_or_else(|e| e.into_inner()) {
        return f;
    }
    let mut slot = CURRENT.write().unwrap_or_else(|e| e.into_inner());
    if let Some(f) = *slot {
        return f;
    }
    let read = std::env::var_os("VAEL_GAME_FIELDS").and_then(|path| from_file(std::path::Path::new(&path)));
    let f = keep(read.unwrap_or_default());
    *slot = Some(f);
    f
}

pub fn use_fields(path: &std::path::Path) -> bool {
    let Some(fields) = from_file(path) else { return false };
    *CURRENT.write().unwrap_or_else(|e| e.into_inner()) = Some(keep(fields));
    super::game::forget_checks();
    true
}

pub(crate) fn read(at: usize, out: &mut [u8]) -> bool {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    if at == 0 || out.is_empty() {
        return false;
    }
    let mut got = 0usize;
    let ok = unsafe { ReadProcessMemory(GetCurrentProcess(), at as *const _, out.as_mut_ptr().cast(), out.len(), &mut got) };
    ok != 0 && got == out.len()
}

fn read_u64(at: usize) -> Option<u64> {
    let mut b = [0u8; 8];
    read(at, &mut b).then(|| u64::from_le_bytes(b))
}

fn writable(at: usize, len: usize) -> bool {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY, PAGE_READWRITE, PAGE_WRITECOPY, VirtualQuery,
    };
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    let got = unsafe { VirtualQuery(at as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
    if got == 0 || info.State != MEM_COMMIT {
        return false;
    }
    let end = info.BaseAddress as usize + info.RegionSize;
    at + len <= end && matches!(info.Protect, PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY)
}

pub fn write_title(at: usize, bytes: &[u8]) -> bool {
    write(at, bytes)
}

pub(crate) fn write(at: usize, bytes: &[u8]) -> bool {
    if at == 0 || bytes.is_empty() {
        return false;
    }
    let mut probe = vec![0u8; bytes.len()];
    if !read(at, &mut probe) {
        return false;
    }
    if !writable(at, bytes.len()) {
        crate::watch::writing(at, bytes.len());
        if !writable(at, bytes.len()) {
            return false;
        }
    }
    for (i, b) in bytes.iter().enumerate() {
        unsafe { ((at + i) as *mut u8).write_volatile(*b) };
    }
    true
}

pub(crate) fn address_in(field: &Field, base: usize, read_u64: &dyn Fn(usize) -> Option<u64>) -> Option<usize> {
    let mut at = base.checked_add(field.rva)?;
    for off in &field.offsets {
        let p = read_u64(at)?;
        if p < 0x10000 {
            return None;
        }
        at = (p as usize).checked_add(*off)?;
    }
    Some(at)
}

pub(crate) fn address(field: &Field) -> Option<usize> {
    let (base, _) = title_image()?;
    address_in(field, base, &read_u64)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Value {
    Num(f64),
    Vec3([f32; 3]),
}

pub(crate) fn decode(ty: Ty, b: &[u8]) -> Value {
    let f = |i: usize| f32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    match ty {
        Ty::F32 => Value::Num(f64::from(f(0))),
        Ty::I32 => Value::Num(f64::from(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))),
        Ty::U32 => Value::Num(f64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))),
        Ty::U8 => Value::Num(f64::from(b[0])),
        Ty::Vec3 => Value::Vec3([f(0), f(4), f(8)]),
    }
}

pub(crate) fn encode(ty: Ty, v: Value) -> Vec<u8> {
    match (ty, v) {
        (Ty::F32, Value::Num(n)) => (n as f32).to_le_bytes().to_vec(),
        (Ty::I32, Value::Num(n)) => (n as i32).to_le_bytes().to_vec(),
        (Ty::U32, Value::Num(n)) => (n as u32).to_le_bytes().to_vec(),
        (Ty::U8, Value::Num(n)) => vec![n as u8],
        (Ty::Vec3, Value::Vec3(p)) => p.iter().flat_map(|c| c.to_le_bytes()).collect(),
        _ => Vec::new(),
    }
}

pub(crate) fn get(field: &Field) -> Option<Value> {
    let at = address(field)?;
    let mut b = vec![0u8; field.ty.bytes()];
    read(at, &mut b).then(|| decode(field.ty, &b))
}

pub(crate) fn set(field: &Field, v: Value) -> bool {
    let bytes = encode(field.ty, v);
    if bytes.len() != field.ty.bytes() {
        return false;
    }
    address(field).is_some_and(|at| write(at, &bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_file_is_read_and_bad_lines_are_named() {
        let text = "# from the scan\nfield health f32 main+0x2a1b3c8,0x8,0x280 max=200\nfield player_position vec3 main+0x100,0x30\nvalue weather.Rain 4\nvalue weather.Fog 0x9\nfield odd f64 main+0x10\nfield nochain f32 0x10\n";
        let (f, errors) = Fields::parse(text);
        assert_eq!(f.fields.len(), 2);
        assert_eq!(f.fields[0], Field { name: "health".into(), ty: Ty::F32, max: Some(200.0), rva: 0x2a1_b3c8, offsets: vec![8, 0x280] });
        assert_eq!(f.first("player_position").unwrap().ty, Ty::Vec3);
        assert_eq!(f.values["weather.Rain"], 4);
        assert_eq!(f.values["weather.Fog"], 9);
        assert_eq!(errors.len(), 2);
        let (g, errors) = Fields::parse("verified heal
call spawn.1 main+0x40 v:model.spawn.1 px+4 py pz
call bad 0x10
");
        assert!(g.verified.contains("heal"));
        assert_eq!(g.recipe("spawn.1").unwrap().rva, 0x40);
        assert_eq!(errors.len(), 1);
    }

    #[test]
    fn a_fields_file_written_later_replaces_the_one_in_use() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fields.txt");
        assert!(!use_fields(&path));
        std::fs::write(&path, "field clock_hour i32 main+0x10\nverified time_of_day\n").unwrap();
        assert!(use_fields(&path));
        assert!(loaded().verified.contains("time_of_day"));
        assert_eq!(loaded().fields.len(), 1);
        std::fs::write(&path, "verified weather\n").unwrap();
        assert!(use_fields(&path));
        assert!(loaded().verified.contains("weather"));
        assert!(!loaded().verified.contains("time_of_day"));
        std::fs::write(&path, "").unwrap();
        assert!(use_fields(&path));
        assert!(loaded().fields.is_empty() && loaded().verified.is_empty());
    }

    #[test]
    fn a_chain_follows_each_pointer_then_adds_the_last_offset() {
        let mut object = [0u8; 0x300];
        object[0x280..0x284].copy_from_slice(&150.0f32.to_le_bytes());
        let object_at = object.as_ptr() as u64;
        let mut holder = [0u64; 4];
        holder[1] = object_at;
        let holder_at = holder.as_ptr() as u64;
        let image = [holder_at, 0, 0];
        let base = image.as_ptr() as usize;
        let field = Field { name: "health".into(), ty: Ty::F32, max: None, rva: 0, offsets: vec![8, 0x280] };
        let at = address_in(&field, base, &read_u64).unwrap();
        assert_eq!(at, object_at as usize + 0x280);
        let mut b = [0u8; 4];
        assert!(read(at, &mut b));
        assert_eq!(decode(Ty::F32, &b), Value::Num(150.0));
        let broken = Field { offsets: vec![16, 0x280], ..field };
        assert_eq!(address_in(&broken, base, &read_u64), None);
    }

    #[test]
    fn writes_land_only_in_writable_memory() {
        let mut cell = Box::new([0u8; 16]);
        let at = cell.as_mut_ptr() as usize;
        assert!(write(at + 4, &7i32.to_le_bytes()));
        assert_eq!(i32::from_le_bytes(cell[4..8].try_into().unwrap()), 7);
        assert!(!write(0, &[1]));
        let code = writes_land_only_in_writable_memory as *const () as usize;
        assert!(!write(code, &[0x90]));
        assert_eq!(encode(Ty::Vec3, Value::Vec3([1.0, 2.0, 3.0])).len(), 12);
        assert!(encode(Ty::F32, Value::Vec3([0.0; 3])).is_empty());
    }
}
