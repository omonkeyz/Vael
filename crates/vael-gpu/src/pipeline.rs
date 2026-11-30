//! Pipeline states. Both descriptions start as on PC: the root signature,
//! then the shader stages (five for graphics, one for compute); streams
//! carry the rest of the graphics state as subobjects of the standard
//! types.
//!
//! Host pipelines are made on a pipeline's first draw, not at creation:
//! The title creates some 60,000 pipelines in its first 20
//! seconds and draws with a few dozen (decision 0007, step 3). Shader
//! containers are shared by content hash and translated once, on first
//! use (decision 0003).
//!
//! shortcut: only vertex plus pixel pipelines from streams and compute
//! pipelines get host pipelines; mesh, tessellation and geometry stages,
//! and the plain graphics description, keep their containers only. The 32-byte
//! packet after the header stays zero: titles only copy it inline, which
//! our null command-list limits keep from running.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::HashMap;
use std::mem::offset_of;
use std::sync::{Arc, Mutex, OnceLock};

use crate::object::{self, E_INVALIDARG, HRESULT, Iid, Object, PIPELINE, Table, This, guid};
use crate::resource::PAGEABLE_IIDS;

const PIPELINE_IIDS: [Iid; 4] = [
    guid(
        0x765a30f3,
        0xf624,
        0x4c6f,
        [0xa8, 0x28, 0xac, 0xe9, 0x48, 0x62, 0x24, 0x45],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

#[repr(C)]
pub(crate) struct Bytecode {
    code: *const u8,
    size: usize,
}

#[repr(C)]
pub(crate) struct GraphicsHead {
    root: This,
    /// Vertex, pixel, domain, hull, geometry.
    stages: [Bytecode; 5],
}

#[repr(C)]
pub(crate) struct ComputeHead {
    root: This,
    stage: Bytecode,
}

/// A shader container a title passed, shared by every pipeline with the
/// same bytes.
pub(crate) struct Shader {
    pub(crate) stage: &'static str,
    /// The first 8 bytes of its BLAKE3, as logged.
    pub(crate) hash: String,
    container: Vec<u8>,
    /// Its part in the stand-in for the indirect light.
    #[cfg(windows)]
    pub(crate) ambient: Option<crate::ambient::Role>,
    #[cfg(windows)]
    translated: OnceLock<Option<Translated>>,
    #[cfg(windows)]
    forms: OnceLock<Option<Forms>>,
    #[cfg(windows)]
    pub(crate) hazard_plan: OnceLock<Arc<crate::list::waits::plan::Plan>>,
}

impl Shader {
    #[cfg(windows)]
    pub(crate) fn label(&self) -> Option<String> {
        crate::cardrank::program_name(&self.container)
    }
}

impl std::fmt::Debug for Shader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.stage, self.hash)
    }
}

/// Every container seen, by full content hash.
static SHADERS: Mutex<Option<HashMap<[u8; 32], Arc<Shader>>>> = Mutex::new(None);

/// For the memory lines: containers kept and their bytes, translations
/// kept and the bytes of their host code. None of them is ever let go.
static KEPT: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// What the shader table and the pipeline library keep in memory:
/// containers and their bytes, translations and their bytes, the bytes of
/// the library's file (kept whole while the library lives) and what its
/// last save wrote.
#[cfg(windows)]
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) fn kept() -> [u64; 7] {
    use std::sync::atomic::Ordering::Relaxed;
    [
        KEPT[0].load(Relaxed),
        KEPT[1].load(Relaxed),
        KEPT[2].load(Relaxed),
        KEPT[3].load(Relaxed),
        library::BLOB.load(Relaxed),
        library::SAVED.load(Relaxed),
        library::TRIMMED_BYTES.load(Relaxed),
    ]
}

/// The shared container for `bytes`.
fn shader(stage: &'static str, bytes: &[u8]) -> Arc<Shader> {
    let full = blake3::hash(bytes);
    let mut shaders = SHADERS.lock().unwrap_or_else(|e| e.into_inner());
    shaders
        .get_or_insert_with(HashMap::new)
        .entry(*full.as_bytes())
        .or_insert_with(|| {
            KEPT[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            KEPT[1].fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
            Arc::new(Shader {
                stage,
                hash: full.to_hex()[..16].to_owned(),
                container: bytes.to_vec(),
                #[cfg(windows)]
                ambient: (stage == "compute").then(|| crate::ambient::role(bytes)).flatten(),
                #[cfg(windows)]
                translated: OnceLock::new(),
                #[cfg(windows)]
                forms: OnceLock::new(),
                #[cfg(windows)]
                hazard_plan: OnceLock::new(),
            })
        })
        .clone()
}

/// A translated shader and the console resources its code reads.
#[cfg(windows)]
pub(crate) struct Translated {
    pub(crate) host: vael_shader::emit::HostShader,
    /// A compute program's threads in a group.
    pub(crate) threads: Option<[u32; 3]>,
    pub(crate) used: Vec<vael_shader::UsedResource>,
    pub(crate) tables: crate::draw::TablePlan,
    /// Whether the shader's code can store to buffer memory ([`stores`]);
    /// true when its code is not known.
    pub(crate) stores: bool,
    /// Whether it can store through raw addresses ([`stores_by_address`]).
    pub(crate) stores_by_address: bool,
    /// Whether it stores through a view it picks from the heap by an index,
    /// once asked (`crate::picked`).
    pub(crate) picks: std::sync::atomic::AtomicU8,
}

#[cfg(windows)]
impl Shader {
    /// The translation, made on first use; a shader that does not
    /// translate is logged once.
    pub(crate) fn translated(&self) -> Option<&Translated> {
        self.translated
            .get_or_init(|| {
                let done = translate(&self.container);
                // `VAEL_SHADER_SAVE=<dir>`: each shader as the title gave it (`.cdxil`) and as
                // translated (`.dxil`), by the hash crash reports name it with
                if let Some(dir) = std::env::var_os("VAEL_SHADER_SAVE") {
                    let dir = std::path::PathBuf::from(dir);
                    let _ = std::fs::create_dir_all(&dir);
                    let stem = format!("{}.{}", self.hash, self.stage);
                    let _ = std::fs::write(dir.join(format!("{stem}.cdxil")), &self.container);
                    if let Ok(t) = &done {
                        let _ = std::fs::write(dir.join(format!("{stem}.dxil")), &t.host.dxil);
                    }
                }
                if let Ok(t) = &done {
                    KEPT[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    KEPT[3].fetch_add(t.host.dxil.len() as u64, std::sync::atomic::Ordering::Relaxed);
                }
                match &done {
                    Ok(t) => tracing::info!(
                        stage = self.stage,
                        hash = %self.hash,
                        user_data = t.host.user_data.len(),
                        samplers = t.host.samplers.len(),
                        "shader translated"
                    ),
                    Err(e) => tracing::warn!(
                        stage = self.stage,
                        hash = %self.hash,
                        error = %e,
                        "shader does not translate; its pipelines' draws are dropped"
                    ),
                }
                done.ok()
            })
            .as_ref()
    }
}

#[cfg(windows)]
impl Shader {
    /// The console programs of the container; `None` if they are not known.
    pub(crate) fn programs(&self) -> Option<Vec<vael_shader::NativeProgram>> {
        use vael_shader::{Container, FourCC};
        let c = Container::parse(&self.container).ok()?;
        let part = c.part(FourCC::DXIL).or(c.part(FourCC::ACCC))?;
        vael_shader::native_programs(part.data).ok()
    }
}

#[cfg(windows)]
pub(crate) struct Forms {
    pub(crate) vertex: vael_shader::emit::HostShader,
    pub(crate) index: vael_shader::emit::HostShader,
    pub(crate) info: vael_shader::emit::FormInfo,
}

#[cfg(windows)]
impl Shader {
    pub(crate) fn forms(&self) -> Option<&Forms> {
        self.forms
            .get_or_init(|| {
                let made = self.make_forms();
                match &made {
                    Ok(f) => tracing::info!(hash = %self.hash, info = ?f.info, "mesh program forms"),
                    Err(e) => tracing::info!(hash = %self.hash, error = %e, "mesh program keeps its mesh form only"),
                }
                made.ok()
            })
            .as_ref()
    }

    fn make_forms(&self) -> Result<Forms, String> {
        use vael_shader::emit::{MeshForm, translate_form};
        if self.stage != "mesh" {
            return Err("not a mesh program".into());
        }
        let mesh = &self.translated().ok_or("no mesh form")?.host;
        let (vertex, info) = translate_form(&self.container, MeshForm::Vertex).map_err(|e| e.to_string())?;
        let (index, index_info) = translate_form(&self.container, MeshForm::Index).map_err(|e| e.to_string())?;
        if info != index_info {
            return Err("the forms disagree on their groups".into());
        }
        let ours = |s: &[u8]| -> Vec<u8> {
            s.iter()
                .copied()
                .filter(|&slot| {
                    !matches!(
                        slot,
                        vael_shader::emit::SLOT_FORM_JOB
                            | vael_shader::emit::SLOT_FORM_INDEX
                            | vael_shader::emit::SLOT_FORM_SIDE
                    )
                })
                .collect()
        };
        for form in [&vertex, &index] {
            let same = form.user_data == mesh.user_data
                && form.samplers == mesh.samplers
                && form.root_cbvs == mesh.root_cbvs
                && ours(&form.root_srvs) == mesh.root_srvs
                && ours(&form.root_uavs) == mesh.root_uavs
                && form.root_indexed_views == mesh.root_indexed_views;
            if !same {
                return Err("a form binds otherwise than the mesh form".into());
            }
        }
        if let Some(dir) = std::env::var_os("VAEL_SHADER_SAVE") {
            let dir = std::path::PathBuf::from(dir);
            let _ = std::fs::write(dir.join(format!("{}.vertex-form.dxil", self.hash)), &vertex.dxil);
            let _ = std::fs::write(dir.join(format!("{}.index-form.dxil", self.hash)), &index.dxil);
        }
        Ok(Forms { vertex, index, info })
    }

    pub(crate) fn reads_primitive_id(&self) -> bool {
        self.translated().is_none_or(|t| t.host.dxil.windows(14).any(|w| w == b"SV_PrimitiveID"))
    }
}

#[cfg(windows)]
fn translate(container: &[u8]) -> Result<Translated, String> {
    use vael_shader::{Container, FourCC, HwStage};
    // The translation depends on it (a view index past a capped heap).
    crate::descriptor::host::probe_view_limit();
    let c = Container::parse(container).map_err(|e| e.to_string())?;
    let programs = match c.part(FourCC::DXIL).or(c.part(FourCC::ACCC)) {
        Some(part) => vael_shader::native_programs(part.data).map_err(|e| e.to_string())?,
        None => Vec::new(),
    };
    let host = crate::shader_cache::host_shader(container)?;
    let stores = programs.is_empty() || programs.iter().any(stores);
    let threads = programs.iter().find_map(|p| match &p.io {
        vael_shader::native::StageIo::Cs(cs) if cs.threads.iter().all(|&n| n > 0) => Some(cs.threads),
        _ => None,
    });
    let stores_by_address = programs.is_empty() || programs.iter().any(stores_by_address);
    let used = programs
        .into_iter()
        .find(|p| {
            matches!(
                p.stage,
                HwStage::Vs | HwStage::Ps | HwStage::Ms | HwStage::Cs
            )
        })
        .map(|p| p.used)
        .unwrap_or_default();
    let tables = crate::draw::TablePlan::new(&used, &host.root_indexed_views);
    Ok(Translated {
        host,
        threads,
        used,
        tables,
        stores,
        stores_by_address,
        picks: Default::default(),
    })
}

/// The compute pipelines of the console's ray-tracing structure builder
/// (`XboxBvhBuilder.dll`; its programs are the ones with a spilled
/// user-data table) run **all or none**. Its stages feed each other
/// through memory: a stage that runs on what a dropped stage never wrote
/// computes its store offsets from garbage. The structures lie in plain
/// title memory, between the title's own objects, and a root view has no
/// size, so those stores land on the neighbours (run 98, with 14 of 35
/// stages translated: the title died within a second of the first builder
/// submission, on pointers that had become bounding-box bit patterns).
///
/// So a builder dispatch runs only while every builder pipeline the title
/// has created has a host pipeline; the first builder dispatch makes them
/// all on the spot instead of over the next frames (a stage "still being
/// made" would be a dropped stage). While one cannot be made the builder
/// is off; it is looked at again when the title creates another. A stage
/// that could not be bound stops the stages after it for the rest of that
/// frame and the next ([`builder_rests`]); it turned the builder off for the
/// rest of the run at first.
///
/// shortcut: and only with `VAEL_BVH_BUILDER=1`, until a run has shown
/// the whole builder and the host side of title memory by address
/// (`memory.rs`) working on a card; nothing reads the structures before
/// the programs that walk them translate.
#[cfg(windows)]
struct Builder {
    pipelines: Vec<Arc<make::Pending>>,
    /// Every one of `pipelines` has a host pipeline.
    whole: bool,
    /// One could not be made, of so many (0: none).
    off: usize,
    /// No stage runs before this frame.
    rests: u64,
}

#[cfg(windows)]
static BUILDER: Mutex<Builder> = Mutex::new(Builder {
    pipelines: Vec::new(),
    whole: false,
    off: 0,
    rests: 0,
});

/// Whether `shaders` are a pipeline of the structure builder.
#[cfg(windows)]
fn of_builder(shaders: &[Arc<Shader>]) -> bool {
    use vael_shader::{Container, FourCC};
    let [shader] = shaders else { return false };
    if shader.stage != "compute" {
        return false;
    }
    let Ok(c) = Container::parse(&shader.container) else {
        return false;
    };
    c.part(FourCC::DXIL)
        .or(c.part(FourCC::ACCC).filter(|_| deserialize_on()))
        .and_then(|part| vael_shader::native_programs(part.data).ok())
        .is_some_and(|programs| programs.iter().any(vael_shader::spill::is_spilled))
}

/// `VAEL_BVH_QUARANTINE=1`: what the structure builder's stages store
/// stays in the host's copies and is not copied back into title memory. A
/// check for a first run of the whole builder: a stage that stores where
/// it should not can then not reach the title's own objects (run 98), and
/// the programs that walk the structures read the host's copies anyway.
/// shortcut: not a way to run: the title also reads results back (sizes,
/// counters) and gets none, and a copy's pages are overwritten from title
/// memory when the title writes them.
#[cfg(windows)]
pub(crate) fn builder_quarantined(this: This) -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    is_builder(this) && *ON.get_or_init(|| std::env::var_os("VAEL_BVH_QUARANTINE").is_some_and(|v| v == "1"))
}

/// Whether the title's pipeline `this` is one of the structure builder's.
#[cfg(windows)]
pub(crate) fn is_builder(this: This) -> bool {
    !this.is_null() && pipeline(this).builder
}

#[cfg(windows)]
pub(crate) fn builder_hashes(this: This) -> String {
    if this.is_null() {
        return String::new();
    }
    make::hashes(&pipeline(this).host)
}

/// A stage of the builder was dropped after all: none runs for the rest of
/// this frame and the next (what it fed is not there).
#[cfg(windows)]
pub(crate) fn builder_rests(why: &'static str) {
    let mut b = BUILDER.lock().unwrap_or_else(|e| e.into_inner());
    b.rests = crate::frame::current() + 2;
    static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 20 {
        tracing::warn!(why, "the ray-tracing structure builder rests for this frame and the next: its stages run all or none");
    }
}

/// At a dispatch of a builder pipeline: whether the builder runs (see
/// [`Builder`]).
#[cfg(windows)]
pub(crate) fn builder_runs() -> bool {
    static ALLOWED: OnceLock<bool> = OnceLock::new();
    if !*ALLOWED.get_or_init(|| std::env::var_os("VAEL_BVH_BUILDER").is_some_and(|v| v == "1")) {
        return false;
    }
    let mut b = BUILDER.lock().unwrap_or_else(|e| e.into_inner());
    if b.off == b.pipelines.len() || crate::frame::current() < b.rests {
        return false;
    }
    if b.whole {
        return true;
    }
    let missing: Vec<String> = b.pipelines.iter().filter(|p| !make::now(p)).map(|p| make::hashes(p)).collect();
    if !missing.is_empty() {
        b.off = b.pipelines.len();
        tracing::warn!(
            missing = missing.len(),
            of = b.pipelines.len(),
            which = ?missing,
            "the ray-tracing structure builder stays off: not all of its programs have a host pipeline, and its stages run all or none"
        );
        return false;
    }
    b.off = 0;
    tracing::info!(
        pipelines = b.pipelines.len(),
        "the ray-tracing structure builder runs: all of its programs have host pipelines"
    );
    b.whole = true;
    true
}

/// Whether a console program can store to buffer memory: it has a buffer,
/// typed-buffer, scalar-memory, flat or global store or atomic, or code
/// that is not all known (an instruction of those kinds outside our table,
/// an indirect jump, code that does not decode). Stores to textures
/// (image instructions) and to the program's own scratch memory do not
/// count: neither reaches a buffer's host copy. As a previous approach,
/// which leaves scalar-memory stores out and counts image stores.
#[cfg(windows)]
fn stores(program: &vael_shader::NativeProgram) -> bool {
    use vael_shader::gfx10::{Encoding, decode};
    let Ok(code) = decode(&program.code) else {
        return true;
    };
    code.iter().any(|i| {
        let name = i.name();
        match i.encoding {
            Encoding::Mubuf
            | Encoding::Mtbuf
            | Encoding::Smem
            | Encoding::Flat
            | Encoding::Global => name.is_none_or(|n| {
                (n.contains("store") || n.contains("atomic")) && !n.contains("scratch")
            }),
            Encoding::Sop1 => name.is_none_or(|n| matches!(n, "s_setpc_b64" | "s_swappc_b64")),
            _ => false,
        }
    })
}

/// Whether a console program can store to memory through raw addresses
/// (`crate::memory`): a flat or global store or atomic, or code that does
/// not decode. The programs that only walk ray-tracing structures do not,
/// whatever they store through views.
#[cfg(windows)]
fn stores_by_address(program: &vael_shader::NativeProgram) -> bool {
    use vael_shader::gfx10::{Encoding, decode};
    let Ok(code) = decode(&program.code) else {
        return true;
    };
    code.iter().any(|i| {
        matches!(i.encoding, Encoding::Flat | Encoding::Global)
            && i.name()
                .is_none_or(|n| (n.contains("store") || n.contains("atomic")) && !n.contains("scratch"))
    })
}

#[repr(C)]
struct Pipeline {
    object: Object,
    packet: [u32; 8],
    /// Each used stage's container.
    shaders: Vec<Arc<Shader>>,
    /// Whether a list has bound it yet (its shaders are logged then).
    bound: std::sync::atomic::AtomicBool,
    /// What its host pipeline is made from, and the host pipeline once made
    /// (by a worker: the title may release the pipeline meanwhile).
    #[cfg(windows)]
    host: Arc<make::Pending>,
    /// One of the ray-tracing structure builder's ([`Builder`]).
    #[cfg(windows)]
    builder: bool,
}
const _: () = assert!(offset_of!(Pipeline, packet) == 0x10);

/// Stage names, in description order.
const GRAPHICS_STAGES: [&str; 5] = ["vertex", "pixel", "domain", "hull", "geometry"];

fn pipeline<'a>(this: This) -> &'a Pipeline {
    // SAFETY: the title passes one of our pipelines.
    unsafe { &*this.cast::<Pipeline>() }
}

/// List method: logs each pipeline's shaders the first time a list binds
/// it, so a run lists the shaders its frames need first.
pub(crate) fn bound(this: This) {
    if this.is_null() {
        return;
    }
    let p = pipeline(this);
    if p.bound.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let frame = crate::frame::current();
    for shader in &p.shaders {
        tracing::info!(pipeline = ?this, frame, stage = shader.stage, size = shader.container.len(), hash = %shader.hash, "first bind");
    }
}

/// The host pipeline of a title pipeline; `None` if one of its shaders does
/// not translate, the host refuses it, or it is still being made (its first
/// use starts that, see [`make`]).
#[cfg(windows)]
pub(crate) fn host_pipeline<'a>(this: This) -> Option<&'a host::HostPipeline> {
    if this.is_null() {
        return None;
    }
    make::ready(&pipeline(this).host)
}

/// Host pipelines queued and not made yet.
#[cfg(windows)]
pub(crate) fn making() -> u64 {
    make::waiting()
}

#[cfg(windows)]
pub(crate) fn making_asked() -> [u64; 5] {
    make::waiting_asked()
}

#[cfg(windows)]
pub(crate) fn make_times() -> String {
    make::make_times()
}

/// Draws and dispatches asked of pipelines left out on purpose since the last
/// call (ray-tracing passes without the structure builder).
#[cfg(windows)]
pub(crate) fn take_left_out() -> u64 {
    make::take_left_out()
}

/// Draws and dispatches dropped since the last [`take_drops`], by reason
/// (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
static DROPS: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

/// Shader hashes as printed in the pipeline diagnostics.
#[cfg(all(windows, feature = "diagnostics"))]
fn parse_skip_hashes(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|hash| !hash.is_empty())
        .filter_map(|hash| {
            if hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                Some(hash.to_ascii_lowercase())
            } else {
                tracing::warn!(
                    hash,
                    "VAEL_SKIP_PIPELINES expects 16-digit shader hashes"
                );
                None
            }
        })
        .collect()
}

#[cfg(all(windows, feature = "diagnostics"))]
fn skipped_shader(p: &Pipeline) -> Option<&str> {
    static HASHES: OnceLock<Vec<String>> = OnceLock::new();
    let hashes = HASHES.get_or_init(|| {
        let value = std::env::var("VAEL_SKIP_PIPELINES").unwrap_or_default();
        parse_skip_hashes(&value)
    });
    if hashes.is_empty() {
        return None;
    }
    p.shaders
        .iter()
        .find(|shader| hashes.contains(&shader.hash))
        .map(|shader| shader.hash.as_str())
}

#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn is_skipped(this: This) -> bool {
    !this.is_null() && skipped_shader(pipeline(this)).is_some()
}

#[cfg(windows)]
pub(crate) fn drop_cause(this: This) -> (u8, Option<String>) {
    if this.is_null() {
        return (crate::dropwhy::NO_PIPELINE_SET, None);
    }
    make::cause(&pipeline(this).host)
}

/// Counts a draw or dispatch of `this` intentionally skipped or dropped
/// for want of a host pipeline (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn note_drop(this: This) {
    let why = if this.is_null() {
        Some("no pipeline set".to_owned())
    } else {
        let p = pipeline(this);
        skipped_shader(p)
            .map(|hash| format!("skipped shader {hash}"))
            .or_else(|| make::missing(&p.host))
    };
    if let Some(why) = why {
        note_why(why);
    }
}

/// Counts a draw or dispatch dropped for `why` (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn note_why(why: String) {
    crate::capture::op(0, || format!("DROPPED {why}"));
    let mut drops = DROPS.lock().unwrap_or_else(|e| e.into_inner());
    *drops.get_or_insert_with(HashMap::new).entry(why).or_default() += 1;
}

/// The drops counted since the last call, most first (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn take_drops() -> Vec<(String, u64)> {
    let drops = DROPS.lock().unwrap_or_else(|e| e.into_inner()).take();
    let mut drops: Vec<(String, u64)> = drops.into_iter().flatten().collect();
    // Frame reports only show the first 40 reasons. Keep ties ordered so
    // a HashMap iteration order change cannot change which reasons appear.
    drops.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    drops
}

/// The stage's container, if it has one.
fn copy(stage: &'static str, code: &Bytecode) -> Option<Arc<Shader>> {
    if code.code.is_null() || code.size == 0 {
        return None;
    }
    // SAFETY: the title passes `size` bytes of shader code.
    Some(shader(stage, unsafe {
        std::slice::from_raw_parts(code.code, code.size)
    }))
}

fn hand_out(
    shaders: Vec<Arc<Shader>>,
    #[cfg(windows)] graphics: Option<Box<host::GraphicsState>>,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    tracing::trace!(?shaders, "pipeline state");
    #[cfg(windows)]
    let host = Arc::new(make::Pending::new(shaders.clone(), graphics));
    #[cfg(windows)]
    known::note(host.key(), &shaders, host.graphics.as_deref());
    #[cfg(windows)]
    make::early(&host);
    #[cfg(windows)]
    let builder = of_builder(&shaders);
    #[cfg(windows)]
    if builder {
        // Another stage: the group is looked at again at its next dispatch.
        let mut b = BUILDER.lock().unwrap_or_else(|e| e.into_inner());
        b.pipelines.push(host.clone());
        b.whole = false;
    }
    let pipeline = Box::new(Pipeline {
        object: Object::new(&FUNCTIONS),
        packet: [0; 8],
        #[cfg(windows)]
        host,
        #[cfg(windows)]
        builder,
        shaders,
        bound: std::sync::atomic::AtomicBool::new(false),
    });
    object::hand_out(PIPELINE, pipeline, iid, &PIPELINE_IIDS, out)
}

/// Device method.
pub(crate) extern "system" fn create_graphics(
    _: This,
    desc: *const GraphicsHead,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let stages = GRAPHICS_STAGES.iter().zip(&desc.stages);
    let shaders = stages.filter_map(|(s, c)| copy(s, c)).collect();
    hand_out(
        shaders,
        #[cfg(windows)]
        None,
        iid,
        out,
    )
}

/// Device method.
pub(crate) extern "system" fn create_compute(
    _: This,
    desc: *const ComputeHead,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    hand_out(
        copy("compute", &desc.stage).into_iter().collect(),
        #[cfg(windows)]
        None,
        iid,
        out,
    )
}

/// Device method 0x1f0: the plain compute description plus console
/// extensions `(desc, extension count, extensions, iid, out)`.
/// shortcut: the extensions (console shader settings) are ignored, as is
/// the rest of the description.
pub(crate) extern "system" fn create_compute_x(
    this: This,
    desc: *const ComputeHead,
    _extensions: u32,
    _extended: *const u8,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    create_compute(this, desc, iid, out)
}

#[repr(C)]
pub(crate) struct DeserializeShader {
    code: *const u8,
    code_size: usize,
    meta: *const u8,
    meta_size: usize,
}

#[repr(C)]
pub(crate) struct DeserializeCompute {
    root: This,
    packet: *const u8,
    packet_size: usize,
    meta: *const u8,
    meta_size: usize,
    cs: DeserializeShader,
}
const _: () = assert!(size_of::<DeserializeCompute>() == 0x48);

pub(crate) const DRIVER_VERSION_MISMATCH: HRESULT = 0x887E_0002_u32 as i32;

pub(crate) fn deserialize_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VAEL_DESERIALIZE_COMPUTE").is_none_or(|v| v != "0"))
}

fn title_bytes<'a>(at: *const u8, size: usize, most: usize) -> Option<&'a [u8]> {
    if at.is_null() || size == 0 || size > most {
        return None;
    }
    Some(unsafe { std::slice::from_raw_parts(at, size) })
}

#[cfg(windows)]
fn committed(at: usize, len: usize) -> bool {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_GUARD, PAGE_NOACCESS, VirtualQuery,
    };
    let Some(end) = at.checked_add(len) else {
        return false;
    };
    let mut next = at;
    while next < end {
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { VirtualQuery(next as *const _, &mut info, size_of_val(&info)) } == 0 {
            return false;
        }
        if info.State != MEM_COMMIT || info.Protect & (PAGE_NOACCESS | PAGE_GUARD) != 0 || info.Protect == 0 {
            return false;
        }
        next = info.BaseAddress as usize + info.RegionSize;
    }
    true
}

#[cfg(not(windows))]
fn committed(at: usize, len: usize) -> bool {
    at != 0 && at.checked_add(len).is_some()
}

fn read_at<'a>(at: usize, len: usize) -> Option<&'a [u8]> {
    committed(at, len).then(|| unsafe { std::slice::from_raw_parts(at as *const u8, len) })
}

fn u32_in(d: &[u8], at: usize) -> Option<usize> {
    d.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize)
}

const FSPX_PACKET_AT: usize = 0x50;
const CONTAINER_REACH: usize = 0x1000;

pub(crate) fn fspx_in_place(desc: &DeserializeCompute) -> Result<usize, String> {
    let packet = desc.packet as usize;
    let base = packet.checked_sub(FSPX_PACKET_AT).ok_or("no packet")?;
    let head = read_at(base, 0x10).ok_or("no serialized FSPX before the packet: a packed record")?;
    if &head[..4] != b"FSPX" {
        return Err(format!("no serialized FSPX before the packet: a packed record (pipeline metadata at packet{:+#x})", desc.meta as isize - packet as isize));
    }
    let count = u32_in(head, 8).ok_or("FSPX")?;
    let total = u32_in(head, 12).ok_or("FSPX")?;
    if count == 0 || count > 16 || total < 0x10 + 16 * count || total > 32 << 20 {
        return Err(format!("an FSPX of {count} entries in {total:#x} bytes"));
    }
    let f = read_at(base, 0x10 + 16 * count).ok_or("FSPX entries")?;
    let mut seen = 0u8;
    for e in (0..count).map(|i| 0x10 + 16 * i) {
        let (kind, off, size) = (u32_in(f, e).unwrap(), u32_in(f, e + 4).unwrap(), u32_in(f, e + 8).unwrap());
        let here = base + off;
        let fits = match kind {
            0 => here == packet && size == desc.packet_size,
            1 => here == desc.meta as usize && size == desc.meta_size,
            6 => {
                size == desc.cs.code_size
                    && read_at(here, size)
                        .zip(title_bytes(desc.cs.code, desc.cs.code_size, 16 << 20))
                        .is_some_and(|(a, b)| a == b)
            }
            7 => here == desc.cs.meta as usize && size == desc.cs.meta_size,
            _ => true,
        };
        if !fits {
            return Err(format!("FSPX entry of kind {kind} is not what the call names"));
        }
        if kind < 8 {
            seen |= 1 << kind;
        }
    }
    if seen & 0b1100_0011 != 0b1100_0011 {
        return Err("an FSPX without packet, pipeline metadata, code and program metadata".into());
    }
    Ok(base)
}

fn enclosing_container(base: usize) -> Option<Vec<u8>> {
    let part = base.checked_sub(8)?;
    let accc = read_at(part, 8)?;
    if &accc[..4] != b"ACCC" {
        return None;
    }
    let part_end = base + u32_in(accc, 4)?;
    let mut from = part.saturating_sub(CONTAINER_REACH);
    if !committed(from, part - from) {
        from = part & !0xfff;
    }
    let before = read_at(from, part - from)?;
    let start = (0..before.len().saturating_sub(0x20)).rev().find_map(|i| {
        let d = &before[i..];
        if &d[..4] != b"DXBC" {
            return None;
        }
        let at = from + i;
        let size = u32_in(d, 0x18)?;
        let parts = u32_in(d, 0x1c)?;
        (at + size >= part_end && parts <= 64 && (0..parts).any(|k| u32_in(d, 0x20 + 4 * k) == Some(part - at))).then_some((at, size))
    })?;
    let bytes = read_at(start.0, start.1)?;
    vael_shader::Container::parse(bytes).ok()?;
    Some(bytes.to_vec())
}

pub(crate) fn serialized_container(desc: &DeserializeCompute) -> Result<Vec<u8>, String> {
    const MOST_CODE: usize = 16 << 20;
    const MOST_META: usize = 1 << 20;
    let base = fspx_in_place(desc)?;
    let part = |name: &str, at, size, most| title_bytes(at, size, most).ok_or(format!("no {name} ({size:#x} bytes at {at:p})"));
    let serialized = vael_shader::native::SerializedCompute {
        packet: part("packet", desc.packet, desc.packet_size, 0x100)?,
        pipeline: part("pipeline metadata", desc.meta, desc.meta_size, 0x100)?,
        code: part("code", desc.cs.code, desc.cs.code_size, MOST_CODE)?,
        meta: part("program metadata", desc.cs.meta, desc.cs.meta_size, MOST_META)?,
    };
    serialized.program().map_err(|e| e.to_string())?;
    Ok(enclosing_container(base).unwrap_or_else(|| serialized.container()))
}

pub(crate) extern "system" fn deserialize_compute(
    _: This,
    desc: *const DeserializeCompute,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    use std::sync::atomic::{AtomicU32, Ordering};
    static MADE: AtomicU32 = AtomicU32::new(0);
    static REFUSED: AtomicU32 = AtomicU32::new(0);
    if !out.is_null() {
        unsafe { *out = std::ptr::null() };
    }
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    match serialized_container(desc) {
        Ok(container) => {
            let shader = shader("compute", &container);
            let made = MADE.fetch_add(1, Ordering::Relaxed) + 1;
            if made <= 4 || made.is_power_of_two() {
                tracing::info!(
                    made,
                    hash = %shader.hash,
                    code = desc.cs.code_size,
                    "compute pipeline made from its serialized form (DeserializeComputePipelineStateX)"
                );
            }
            hand_out(
                vec![shader],
                #[cfg(windows)]
                None,
                iid,
                out,
            )
        }
        Err(why) => {
            let refused = REFUSED.fetch_add(1, Ordering::Relaxed) + 1;
            if refused <= 4 || refused.is_power_of_two() {
                tracing::warn!(
                    refused,
                    why = %why,
                    "a serialized compute pipeline in a form we do not read: refused, the title makes it from its shader instead"
                );
            }
            DRIVER_VERSION_MISMATCH
        }
    }
}

/// A pipeline described as a stream: its size and the subobjects, each a
/// type then its data, padded to 8 bytes.
#[repr(C)]
pub(crate) struct StreamDesc {
    size: usize,
    stream: *const u8,
}

/// A subobject type's size (type included), and the stage it is if it is a
/// shader. The console numbers amplification and mesh shaders 23 and 24
/// (PC: 24 and 25); its own types from 25 on are not sized yet.
fn subobject(kind: u32) -> Option<(usize, Option<&'static str>)> {
    let stage = |name| Some((24, Some(name)));
    match kind {
        1 => stage("vertex"),
        2 => stage("pixel"),
        3 => stage("domain"),
        4 => stage("hull"),
        5 => stage("geometry"),
        6 => stage("compute"),
        23 => stage("amplification"),
        24 => stage("mesh"),
        0 => Some((16, None)),
        12 | 19 => Some((24, None)),
        7 | 15 => Some((40, None)),
        8 => Some((336, None)),
        10 => Some((48, None)),
        11 => Some((56, None)),
        17 => Some((16, None)),
        21 => Some((64, None)),
        22 => Some((32, None)),
        9 | 13 | 14 | 16 | 18 | 20 => Some((8, None)),
        _ => None,
    }
}

/// Device method: a pipeline from a stream; the shaders are kept, and the
/// graphics state for the host pipeline.
pub(crate) extern "system" fn create_stream(
    _: This,
    desc: *const StreamDesc,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if desc.stream.is_null() {
        return E_INVALIDARG;
    }
    let mut shaders = Vec::new();
    #[cfg(windows)]
    let mut graphics = host::GraphicsState::default();
    let mut at = 0;
    while at + 8 <= desc.size {
        // SAFETY: inside the stream the title passes.
        let kind = unsafe { desc.stream.add(at).cast::<u32>().read_unaligned() };
        let Some((size, stage)) = subobject(kind) else {
            tracing::warn!(
                kind,
                at,
                "pipeline subobject of unknown size; the rest is ignored"
            );
            break;
        };
        if let Some(stage) = stage {
            // SAFETY: a shader subobject has its bytecode at +8.
            let code = unsafe { &*desc.stream.add(at + 8).cast::<Bytecode>() };
            shaders.extend(copy(stage, code));
        }
        #[cfg(windows)]
        // SAFETY: a whole subobject of this kind lies at `at`.
        unsafe {
            graphics.read(kind, desc.stream.add(at))
        };
        at += size;
    }
    hand_out(
        shaders,
        #[cfg(windows)]
        Some(Box::new(graphics)),
        iid,
        out,
    )
}

extern "system" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = object::is(iid, &PIPELINE_IIDS).then_some(this);
    object::answer(PIPELINE, iid, found, out)
}
extern "system" fn release(this: This) -> u32 {
    object::release_boxed::<Pipeline>(this)
}

/// IUnknown 3, object 4, device child 1, pipeline 3.
static FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<PIPELINE, 24>());
    f[0] = query as *const ();
    f[2] = release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    Table(f)
};

#[cfg(windows)]
pub(crate) mod host;
#[cfg(windows)]
pub mod known;
#[cfg(windows)]
mod library;
#[cfg(windows)]
mod make;
#[cfg(windows)]
pub(crate) use make::gap_line;
#[cfg(windows)]
pub(crate) mod samplers;

/// Lets the pipeline library's mapped file go from memory when no pipeline
/// has loaded for a while (`library::trim`); called by the host's sweep.
#[cfg(windows)]
pub(crate) fn trim_library() {
    library::trim();
}

/// The pipeline library's part of the report when the host device is
/// removed (`library::removal_note`).
#[cfg(windows)]
pub(crate) fn library_removal_note() -> String {
    library::removal_note()
}

/// Keeps compiled host pipelines, and the list of title pipelines to start
/// early, in `dir` (a folder of the cache) across runs.
#[cfg(windows)]
pub fn use_pipeline_cache(dir: std::path::PathBuf) {
    library::use_pipeline_cache(dir);
}

/// Saves the pipeline cache now if anything was added (at the end of a run).
#[cfg(windows)]
pub fn save_pipeline_cache() {
    library::save(true);
}

#[cfg(test)]
mod tests {
    #[cfg(all(windows, feature = "diagnostics"))]
    #[test]
    fn skip_hashes_accepts_full_hashes_only() {
        assert!(super::parse_skip_hashes(" , ").is_empty());
        assert_eq!(
            super::parse_skip_hashes(" 0123456789ABCDEF, 0123456789abcde, xyz, 0011223344556677,"),
            ["0123456789abcdef", "0011223344556677"]
        );
    }

    use super::*;
    use crate::object::{S_OK, slot};

    fn shaders(p: This) -> Vec<(&'static str, Vec<u8>)> {
        pipeline(p)
            .shaders
            .iter()
            .map(|s| (s.stage, s.container.clone()))
            .collect()
    }

    fn serialized(code: &[u8], records: &[[u8; 32]]) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let mut packet = vec![0u8; 0x1c];
        packet[0x0c..0x12].copy_from_slice(&[64, 0, 1, 0, 1, 0]);
        let pipeline = vec![7u8; 0x14];
        let mut meta = vec![0u8; 0x18];
        meta[0..4].copy_from_slice(&0x403u32.to_le_bytes());
        meta[4..8].copy_from_slice(&((0x18 + 32 * records.len() - 0x14) as u32).to_le_bytes());
        meta[8..12].copy_from_slice(&((code.len() / 4) as u32).to_le_bytes());
        for r in records {
            meta.extend_from_slice(r);
        }
        (packet, pipeline, meta)
    }

    fn hash_record() -> [u8; 32] {
        let mut r = [0u8; 32];
        r[0] = 0x43;
        r[4..20].copy_from_slice(&[0x5a; 16]);
        r
    }

    fn deserialize_desc(packet: &[u8], pipeline: &[u8], code: &[u8], meta: &[u8]) -> DeserializeCompute {
        DeserializeCompute {
            root: std::ptr::null(),
            packet: packet.as_ptr(),
            packet_size: packet.len(),
            meta: pipeline.as_ptr(),
            meta_size: pipeline.len(),
            cs: DeserializeShader {
                code: code.as_ptr(),
                code_size: code.len(),
                meta: meta.as_ptr(),
                meta_size: meta.len(),
            },
        }
    }

    fn fspx_entry(f: &[u8], kind: u32) -> (usize, usize) {
        let at = |o: usize| u32::from_le_bytes(f[o..o + 4].try_into().unwrap()) as usize;
        (0..at(8)).map(|i| 0x10 + 16 * i).find(|&e| at(e) == kind as usize).map(|e| (at(e + 4), at(e + 8))).unwrap()
    }

    fn in_place_desc(fspx: &[u8], code: &[u8]) -> DeserializeCompute {
        let part = |kind| {
            let (off, size) = fspx_entry(fspx, kind);
            (fspx[off..].as_ptr(), size)
        };
        let ((packet, packet_size), (meta, meta_size), (cs_meta, cs_meta_size)) = (part(0), part(1), part(7));
        DeserializeCompute {
            root: std::ptr::null(),
            packet,
            packet_size,
            meta,
            meta_size,
            cs: DeserializeShader { code: code.as_ptr(), code_size: code.len(), meta: cs_meta, meta_size: cs_meta_size },
        }
    }

    #[test]
    fn device_method_0x218_makes_compute_pipelines_from_their_serialized_form() {
        type Deserialize = extern "system" fn(This, *const DeserializeCompute, *const Iid, *mut This) -> HRESULT;
        let device = crate::device::device();
        let call = slot::<Deserialize>(device, 0x218);
        let code = [0x81u8, 0x00, 0x81, 0xbf, 0x00, 0x00, 0x80, 0xbf];
        let (packet, pmeta, meta) = serialized(&code, &[hash_record()]);
        let parts = vael_shader::native::SerializedCompute { packet: &packet, pipeline: &pmeta, code: &code, meta: &meta };
        let mut image = vec![0xccu8; 0x40];
        image.extend_from_slice(&parts.container());
        image.extend_from_slice(&[0xcc; 0x40]);
        let held = vael_shader::Container::parse(&image[0x40..]).unwrap();
        let fspx = held.part(vael_shader::FourCC::ACCC).unwrap().data;
        let copied = code.to_vec();
        let desc = in_place_desc(fspx, &copied);
        let mut p = std::ptr::null();
        assert_eq!(call(device, &desc, &PIPELINE_IIDS[0], &mut p), S_OK);
        assert!(!p.is_null());
        assert_eq!(shaders(p), [("compute", parts.container())]);
        let c = vael_shader::Container::parse(&pipeline(p).shaders[0].container).unwrap();
        let programs = vael_shader::native_programs(c.part(vael_shader::FourCC::ACCC).unwrap().data).unwrap();
        assert_eq!(programs, vec![parts.program().unwrap()]);
        assert_eq!(programs[0].code, code);
        let mut q = std::ptr::null();
        assert_eq!(call(device, &desc, &PIPELINE_IIDS[0], &mut q), S_OK);
        assert!(Arc::ptr_eq(&pipeline(p).shaders[0], &pipeline(q).shaders[0]));
        assert_eq!(slot::<extern "system" fn(This) -> u32>(p, 0x10)(p), 0);
        assert_eq!(slot::<extern "system" fn(This) -> u32>(q, 0x10)(q), 0);
    }

    #[test]
    fn a_serialized_pipeline_inside_a_container_is_made_from_that_very_container() {
        type Deserialize = extern "system" fn(This, *const DeserializeCompute, *const Iid, *mut This) -> HRESULT;
        let device = crate::device::device();
        let call = slot::<Deserialize>(device, 0x218);
        let code = [0x81u8, 0x00, 0x81, 0xbf, 0x01, 0x00, 0x80, 0xbf];
        let (packet, pmeta, meta) = serialized(&code, &[hash_record()]);
        let parts = vael_shader::native::SerializedCompute { packet: &packet, pipeline: &pmeta, code: &code, meta: &meta };
        let mut held = parts.container();
        held[4..20].copy_from_slice(&[0x3c; 16]);
        let mut image = vec![0u8; 0x24];
        image.extend_from_slice(&held);
        let c = vael_shader::Container::parse(&image[0x24..]).unwrap();
        let desc = in_place_desc(c.part(vael_shader::FourCC::ACCC).unwrap().data, &code.to_vec());
        let mut p = std::ptr::null();
        assert_eq!(call(device, &desc, &PIPELINE_IIDS[0], &mut p), S_OK);
        assert_eq!(shaders(p), [("compute", held.clone())]);
        let bare = parts.fspx();
        let desc = in_place_desc(&bare, &code);
        let mut q = std::ptr::null();
        assert_eq!(call(device, &desc, &PIPELINE_IIDS[0], &mut q), S_OK);
        assert_eq!(shaders(q), [("compute", parts.container())]);
        assert_eq!(slot::<extern "system" fn(This) -> u32>(p, 0x10)(p), 0);
        assert_eq!(slot::<extern "system" fn(This) -> u32>(q, 0x10)(q), 0);
    }

    #[test]
    fn a_serialized_pipeline_packed_as_a_record_is_refused_for_the_titles_fallback() {
        type Deserialize = extern "system" fn(This, *const DeserializeCompute, *const Iid, *mut This) -> HRESULT;
        let device = crate::device::device();
        let call = slot::<Deserialize>(device, 0x218);
        let code = [0x81u8, 0x00, 0x81, 0xbf, 0x00, 0x00, 0x80, 0xbf];
        let (packet, pmeta, meta) = serialized(&code, &[hash_record()]);
        let mut record = vec![0u8; 0x60];
        record.extend_from_slice(&packet);
        record.extend_from_slice(&pmeta);
        record.extend_from_slice(&meta);
        let at = 0x60;
        let desc = deserialize_desc(&record[at..at + 0x1c], &record[at + 0x1c..at + 0x30], &code, &record[at + 0x30..]);
        assert!(vael_shader::native::SerializedCompute { packet: &packet, pipeline: &pmeta, code: &code, meta: &meta }.program().is_ok());
        let mut p = device;
        assert_eq!(call(device, &desc, &PIPELINE_IIDS[0], &mut p), DRIVER_VERSION_MISMATCH);
        assert!(p.is_null());
        let bare = vael_shader::native::SerializedCompute { packet: &packet, pipeline: &pmeta, code: &code, meta: &meta }.fspx();
        let mut moved = in_place_desc(&bare, &code);
        moved.cs.code_size = 4;
        assert_eq!(call(device, &moved, &PIPELINE_IIDS[0], &mut p), DRIVER_VERSION_MISMATCH);
        assert!(p.is_null());
    }

    #[test]
    fn serialized_compute_pipelines_we_do_not_read_are_refused_for_the_titles_fallback() {
        type Deserialize = extern "system" fn(This, *const DeserializeCompute, *const Iid, *mut This) -> HRESULT;
        let device = crate::device::device();
        let call = slot::<Deserialize>(device, 0x218);
        let code = [0u8; 8];
        let mut unknown = [0u8; 32];
        unknown[0] = 0x47;
        let (packet, pmeta, meta) = serialized(&code, &[unknown, hash_record()]);
        let desc = deserialize_desc(&packet, &pmeta, &code, &meta);
        let mut p = device;
        assert_eq!(call(device, &desc, &PIPELINE_IIDS[0], &mut p), DRIVER_VERSION_MISMATCH);
        assert!(p.is_null());
        let (packet, pmeta, meta) = serialized(&code, &[hash_record()]);
        let short = deserialize_desc(&packet[..0x10], &pmeta, &code, &meta);
        assert_eq!(call(device, &short, &PIPELINE_IIDS[0], &mut p), DRIVER_VERSION_MISMATCH);
        let mut no_code = deserialize_desc(&packet, &pmeta, &code, &meta);
        no_code.cs.code = std::ptr::null();
        assert_eq!(call(device, &no_code, &PIPELINE_IIDS[0], &mut p), DRIVER_VERSION_MISMATCH);
        assert!(p.is_null());
        assert_eq!(call(device, std::ptr::null(), &PIPELINE_IIDS[0], &mut p), E_INVALIDARG);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "needs the FidelityFX upscaler DLL outside the repository (VAEL_FSR_DLL)"]
    fn the_upscalers_serialized_pipelines_are_the_programs_of_its_containers() {
        use vael_shader::{Container, FourCC};
        let dll = std::fs::read(std::env::var("VAEL_FSR_DLL").unwrap()).unwrap();
        vael_shader::emit::set_host_max_wave(32);
        let u32_at = |d: &[u8], at: usize| u32::from_le_bytes(d[at..at + 4].try_into().unwrap()) as usize;
        let mut checked = 0;
        let mut at = 0;
        while let Some(found) = dll[at..].windows(4).position(|w| w == b"DXBC") {
            let start = at + found;
            at = start + 4;
            let Some(size) = dll.get(start + 0x18..start + 0x1c).map(|_| u32_at(&dll, start + 0x18)) else {
                break;
            };
            let Some(bytes) = dll.get(start..start + size) else {
                continue;
            };
            let Ok(c) = Container::parse(bytes) else {
                continue;
            };
            let Some(accc) = c.part(FourCC::ACCC) else {
                continue;
            };
            let f = accc.data;
            let entry = |kind: usize| {
                (0..u32_at(f, 8))
                    .map(|i| 0x10 + 16 * i)
                    .find(|&e| u32_at(f, e) == kind)
                    .map(|e| &f[u32_at(f, e + 4)..u32_at(f, e + 4) + u32_at(f, e + 8)])
                    .unwrap()
            };
            let s = vael_shader::native::SerializedCompute {
                packet: entry(0),
                pipeline: entry(1),
                code: entry(6),
                meta: entry(7),
            };
            assert_eq!(s.fspx(), f, "the FSPX rebuilt from its four pieces");
            let program = s.program().unwrap();
            assert_eq!(vec![program], vael_shader::native_programs(f).unwrap());
            assert_eq!(&c.part(FourCC::HASH).unwrap().data[4..], &s.shader_hash().unwrap());
            let made = s.container();
            let copied = s.code.to_vec();
            let in_dll = serialized_container(&in_place_desc(f, &copied)).unwrap();
            assert_eq!(in_dll, bytes, "the DLL's own container");
            let original = vael_shader::emit::translate(bytes);
            let deserialized = vael_shader::emit::translate(&made);
            match (&original, &deserialized) {
                (Ok(a), Ok(b)) => assert_eq!(a.dxil, b.dxil, "the same host program"),
                (Err(a), Err(b)) => assert_eq!(a, b),
                _ => panic!("{original:?} against {deserialized:?}"),
            }
            println!(
                "FSR4 container {} (made in place from the DLL's own container) -> parts alone {}: {}",
                &blake3::hash(bytes).to_hex()[..16],
                &blake3::hash(&made).to_hex()[..16],
                if original.is_ok() { "the same host program" } else { "neither translates" }
            );
            checked += 1;
            at = start + size;
        }
        assert_eq!(checked, 29);
    }

    #[test]
    fn pipelines_keep_their_shaders() {
        let (vs, ps) = ([1u8, 2, 3], [4u8; 5]);
        let none = || Bytecode {
            code: std::ptr::null(),
            size: 0,
        };
        let desc = GraphicsHead {
            root: std::ptr::null(),
            stages: [
                Bytecode {
                    code: vs.as_ptr(),
                    size: vs.len(),
                },
                Bytecode {
                    code: ps.as_ptr(),
                    size: ps.len(),
                },
                none(),
                none(),
                none(),
            ],
        };
        let mut p = std::ptr::null();
        assert_eq!(
            create_graphics(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut p),
            S_OK
        );
        assert_eq!(
            shaders(p),
            [("vertex", vs.to_vec()), ("pixel", ps.to_vec())]
        );
        // A second pipeline with the same pixel shader shares its container.
        let mut q = std::ptr::null();
        create_graphics(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut q);
        assert!(Arc::ptr_eq(
            &pipeline(p).shaders[1],
            &pipeline(q).shaders[1]
        ));
        assert_eq!(slot::<extern "system" fn(This) -> u32>(p, 0x10)(p), 0);
    }

    /// The stream layout the title builds (title+0x86f090): root
    /// signature, five shader slots (the first a mesh shader), blend, sample
    /// mask, rasterizer, depth-stencil 1, sample description, input layout,
    /// topology, render target and depth formats: 0x2b0 bytes.
    #[test]
    fn streams_yield_their_shaders() {
        let (ms, ps) = ([9u8; 7], [4u8; 5]);
        let mut stream = vec![0u8; 0x2b0];
        let mut put = |at: usize, v: u64| stream[at..at + 8].copy_from_slice(&v.to_le_bytes());
        for (at, kind) in [
            (0x10, 24),
            (0x28, 2),
            (0x40, 3),
            (0x58, 4),
            (0x70, 5),
            (0x88, 8),
            (0x1d8, 9),
            (0x1e0, 10),
            (0x210, 21),
            (0x250, 17),
            (0x260, 12),
            (0x278, 14),
            (0x280, 15),
            (0x2a8, 16),
        ] {
            put(at, kind);
        }
        put(0x18, ms.as_ptr() as u64);
        put(0x20, ms.len() as u64);
        put(0x30, ps.as_ptr() as u64);
        put(0x38, ps.len() as u64);
        // Topology type 3 (triangles), one render target of format 28.
        put(0x278, 14 | 3 << 32);
        put(0x280, 15 | 28 << 32);
        put(0x2a0, 1 << 32);
        let desc = StreamDesc {
            size: stream.len(),
            stream: stream.as_ptr(),
        };
        let mut p = std::ptr::null();
        let hr = create_stream(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut p);
        assert_eq!(hr, S_OK);
        assert_eq!(shaders(p), [("mesh", ms.to_vec()), ("pixel", ps.to_vec())]);
        #[cfg(windows)]
        {
            let g = pipeline(p).host.graphics.as_deref().unwrap();
            assert_eq!(g.topology.0, 3);
            assert_eq!(
                (g.targets.NumRenderTargets, g.targets.RTFormats[0].0),
                (1, 28)
            );
        }
    }
}

#[cfg(all(test, windows))]
mod hazard_plan_tests {
    use crate::list::waits::plan;

    #[test]
    fn a_shader_keeps_the_plan_the_book_gave() {
        let shader = super::shader("compute", b"not a container: the hazard plan kept on the shader");
        assert!(plan::kept(&shader).is_none());
        let mut found = None;
        for _ in 0..5000 {
            found = plan::of(&shader);
            if found.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let found = found.expect("the plan is made");
        assert!(plan::keep(&shader, &found));
        assert!(std::ptr::eq(plan::kept(&shader).unwrap(), &*found));
        let again = plan::of(&shader).expect("the plan stays");
        assert!(std::sync::Arc::ptr_eq(&again, &found));
        assert!(!plan::keep(&shader, &again));
        assert!(std::ptr::eq(plan::kept(&shader).unwrap(), &*found));
    }
}
