//! Counts of a module's instructions by kind (a diagnostic): what a
//! translated program costs before the driver's compiler sees it.
//!
//! `VAEL_SHADER_CENSUS` (any value) turns the counting on; the counts of
//! the module a thread wrote last are read with [`take`]. The `translate`
//! command writes them as a table (see `apps/vael/src/translate.rs`).

use super::{Cast, Module, Op, Tag, Term, V, for_each_operand};
use std::cell::RefCell;
use std::collections::HashMap;

/// The kinds, in the order of [`Census::counts`].
pub const KINDS: [&str; 37] = [
    "total",
    "arith",
    "math_call",
    "bitcast",
    "cast",
    "select",
    "guard_select",
    "phi",
    "extract",
    "buffer_load",
    "cbuffer_load",
    "texture_read",
    "lds_load",
    "buffer_store",
    "lds_store",
    "atomic",
    "handle",
    "annotate",
    "dimensions",
    "barrier",
    "wave_op",
    "io_other",
    "gep",
    "clamp",
    "loop_counter",
    "blocks",
    "heap_handle",
    "heap_handle_dup",
    "annotate_dup",
    "cbuffer_dup",
    "pure_dup",
    "wave_first",
    "wave_first_uniform",
    "wave_first_of_wave",
    "wave_first_view",
    "ballot",
    "cast_chain",
];

/// Instruction counts of one written module, by [`KINDS`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Census {
    pub counts: [u32; KINDS.len()],
    pub ops: Vec<(String, u32, u32)>,
}

impl Default for Census {
    fn default() -> Self {
        Self { counts: [0; KINDS.len()], ops: Vec::new() }
    }
}

thread_local! {
    /// The modules this thread wrote since the last [`take`]: the length and
    /// a hash of each one's bitcode, with its counts (a program may be
    /// emitted in several forms before one is kept).
    static WRITTEN: RefCell<Vec<(usize, u64, Census)>> = const { RefCell::new(Vec::new()) };
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Whether modules are counted (`VAEL_SHADER_CENSUS` set).
#[cfg(test)]
thread_local! {
    pub(crate) static TEST_ENABLED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn enabled() -> bool {
    #[cfg(test)]
    if TEST_ENABLED.get() {
        return true;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VAEL_SHADER_CENSUS").is_some())
}

/// The counts of the module whose bitcode the container `dxil` holds, if
/// this thread wrote it since the last call (which forgets the others).
pub fn take(dxil: &[u8]) -> Option<Census> {
    let written = WRITTEN.with(|l| std::mem::take(&mut *l.borrow_mut()));
    let at = dxil.windows(4).position(|w| w == b"BC\xC0\xDE")?;
    written
        .into_iter()
        .rev()
        .find(|(len, hash, _)| dxil.get(at..at + len).is_some_and(|b| fnv(b) == *hash))
        .map(|w| w.2)
}

/// Counts `m`, whose written form is `bitcode`, and keeps the result for
/// [`take`].
pub(crate) fn note(m: &Module, bitcode: &[u8]) {
    if !enabled() {
        return;
    }
    let c = m.census();
    WRITTEN.with(|l| l.borrow_mut().push((bitcode.len(), fnv(bitcode), c)));
}

fn kind(name: &str) -> usize {
    let n = name.strip_prefix("dx.op.").unwrap_or(name);
    let n = n.split('.').next().unwrap_or(n);
    let k = |s: &str| KINDS.iter().position(|k| *k == s).expect("kind");
    match n {
        "unary" | "binary" | "tertiary" | "unaryBits" | "legacyF16ToF32" | "legacyF32ToF16"
        | "isSpecialFloat" | "dot2" | "dot3" | "dot4" | "quaternary" => k("math_call"),
        "bufferLoad" | "rawBufferLoad" => k("buffer_load"),
        "cbufferLoadLegacy" | "cbufferLoad" => k("cbuffer_load"),
        "bufferStore" | "rawBufferStore" | "textureStore" => k("buffer_store"),
        "atomicBinOp" | "atomicCompareExchange" => k("atomic"),
        "createHandle" | "createHandleFromBinding" | "createHandleFromHeap" => k("handle"),
        "annotateHandle" => k("annotate"),
        "getDimensions" => k("dimensions"),
        "barrier" => k("barrier"),
        _ if n.starts_with("wave") || n.starts_with("quad") => k("wave_op"),
        _ if n.starts_with("textureLoad")
            || n.starts_with("sample")
            || n.starts_with("textureGather")
            || n.starts_with("calculateLOD") =>
        {
            k("texture_read")
        }
        _ => k("io_other"),
    }
}

impl Module {
    /// The instructions [`Module::write`] writes, by kind.
    pub(crate) fn census(&self) -> Census {
        let k = |s: &str| KINDS.iter().position(|k| *k == s).expect("kind");
        let call_kind: Vec<usize> = self.funcs.iter().map(|f| kind(&f.name)).collect();
        let live = self.live();
        // The blocks `write` lays out: those reached from the entry.
        let mut seen = vec![false; self.blocks.len()];
        let mut stack = vec![0usize];
        if !self.blocks.is_empty() {
            seen[0] = true;
        }
        while let Some(b) = stack.pop() {
            for &s in super::successors(self.blocks[b].term).iter() {
                if !seen[s] {
                    seen[s] = true;
                    stack.push(s);
                }
            }
        }
        let mut c = Census::default();
        let mut by_origin: Vec<(u32, u32)> = Vec::new();
        for (b, blk) in self.blocks.iter().enumerate() {
            if !seen[b] {
                continue;
            }
            c.counts[k("blocks")] += 1;
            let _: Option<Term> = blk.term;
            for &i in blk
                .phis
                .iter()
                .filter(|&&i| live[i as usize])
                .chain(&blk.body)
            {
                c.counts[0] += 1;
                let at = match &self.insts[i as usize].op {
                    Op::Bin(..) | Op::Cmp(..) => k("arith"),
                    Op::Cast(Cast::Bitcast, _) => k("bitcast"),
                    Op::Cast(..) => k("cast"),
                    Op::Select(..) => k("select"),
                    Op::Extract(..) => k("extract"),
                    Op::Phi(_) => k("phi"),
                    Op::Gep(..) => k("gep"),
                    Op::Load(_) => k("lds_load"),
                    Op::Store(..) => k("lds_store"),
                    Op::AtomicRmw(..) | Op::CmpXchg(..) => k("atomic"),
                    Op::Call(f, _) => call_kind[*f as usize],
                };
                c.counts[at] += 1;
                if let Some(&o) = self.origins.get(&i) {
                    let o = o as usize;
                    if by_origin.len() <= o {
                        by_origin.resize(o + 1, (0, 0));
                    }
                    by_origin[o].0 += 1;
                    let free = matches!(
                        self.insts[i as usize].op,
                        Op::Cast(Cast::Bitcast, _) | Op::Extract(..) | Op::Phi(_)
                    );
                    if !free {
                        by_origin[o].1 += 1;
                    }
                }
                match self.tags.get(&i) {
                    Some(Tag::Guard) => c.counts[k("guard_select")] += 1,
                    Some(Tag::Clamp) => c.counts[k("clamp")] += 1,
                    Some(Tag::Counter) => c.counts[k("loop_counter")] += 1,
                    None => {}
                }
                let _ = V::Inst(i);
            }
        }
        c.ops = by_origin
            .iter()
            .enumerate()
            .filter(|(_, n)| n.0 > 0)
            .map(|(o, n)| (self.origin_names[o].clone(), n.0, n.1))
            .collect();
        self.census_shapes(&live, &seen, &mut c);
        c
    }

    fn census_shapes(&self, live: &[bool], seen: &[bool], c: &mut Census) {
        let k = |s: &str| KINDS.iter().position(|k| *k == s).expect("kind");
        let effects = self.effects();
        let n = self.insts.len();
        let mut vn: Vec<u64> = vec![0; n];
        let mut uni = vec![false; n];
        let mut wave = vec![false; n];
        let mut ids: HashMap<Vec<u64>, u64> = HashMap::new();
        let operand = |vn: &[u64], v: V| -> u64 {
            match v {
                V::Inst(j) => vn[j as usize],
                V::Const(j) => (1 << 62) | u64::from(j),
                V::Global(j) => (2 << 60) | u64::from(j),
                V::Func(j) => (3 << 60) | u64::from(j),
            }
        };
        let is_uni = |uni: &[bool], v: V| match v {
            V::Inst(j) => uni[j as usize],
            _ => true,
        };
        let is_wave = |uni: &[bool], wave: &[bool], v: V| match v {
            V::Inst(j) => uni[j as usize] || wave[j as usize],
            _ => true,
        };
        let name_of = |f: u32| {
            let n = self.funcs.get(f as usize).map_or("", |f| f.name.as_str());
            n.strip_prefix("dx.op.").unwrap_or(n).split('.').next().unwrap_or(n)
        };
        let uniform_call = |name: &str| {
            matches!(
                name,
                "cbufferLoadLegacy"
                    | "createHandleFromHeap"
                    | "createHandleFromBinding"
                    | "annotateHandle"
                    | "binary"
                    | "unary"
                    | "tertiary"
                    | "unaryBits"
                    | "dot2"
                    | "dot3"
                    | "dot4"
                    | "legacyF16ToF32"
                    | "legacyF32ToF16"
                    | "isSpecialFloat"
            )
        };
        for i in 0..n {
            if !live[i] {
                vn[i] = (1 << 63) | i as u64;
                continue;
            }
            let inst = &self.insts[i];
            let mut sig: Vec<u64> = Vec::new();
            let mut ops: Vec<V> = Vec::new();
            for_each_operand(&inst.op, |v| ops.push(v));
            let pure = match &inst.op {
                Op::Bin(b, ..) => {
                    sig.extend([1, *b as u64]);
                    true
                }
                Op::Cast(cst, _) => {
                    sig.extend([2, *cst as u64]);
                    true
                }
                Op::Cmp(p, ..) => {
                    sig.extend([3, u64::from(*p)]);
                    true
                }
                Op::Select(..) => {
                    sig.push(4);
                    true
                }
                Op::Extract(_, x) => {
                    sig.extend([5, u64::from(*x)]);
                    true
                }
                Op::Gep(..) => {
                    sig.push(6);
                    true
                }
                Op::Call(f, _) if effects.get(*f as usize) == Some(&super::opt::Effect::Pure) => {
                    sig.extend([7, u64::from(*f)]);
                    true
                }
                _ => false,
            };
            let call = match &inst.op {
                Op::Call(f, _) => Some(name_of(*f)),
                _ => None,
            };
            uni[i] = match (&inst.op, call) {
                (Op::Bin(..) | Op::Cast(..) | Op::Cmp(..) | Op::Select(..) | Op::Extract(..), _) => {
                    ops.iter().all(|&v| is_uni(&uni, v))
                }
                (Op::Call(..), Some(name)) if uniform_call(name) => {
                    ops.iter().all(|&v| is_uni(&uni, v))
                }
                _ => false,
            };
            wave[i] = !uni[i]
                && match (&inst.op, call) {
                    (Op::Call(..), Some(name))
                        if name.starts_with("waveReadLane") || name.starts_with("waveActive") =>
                    {
                        true
                    }
                    (Op::Bin(..) | Op::Cast(..) | Op::Cmp(..) | Op::Select(..) | Op::Extract(..), _) => {
                        ops.iter().all(|&v| is_wave(&uni, &wave, v))
                    }
                    _ => false,
                };
            if pure {
                sig.push(u64::from(inst.ty.0));
                sig.extend(ops.iter().map(|&v| operand(&vn, v)));
                let next = ids.len() as u64;
                vn[i] = *ids.entry(sig).or_insert(next);
            } else {
                vn[i] = (1 << 63) | i as u64;
            }
        }
        let strict = self.uniform_values(false);
        let views = self.uniform_values(true);
        let mut firsts: HashMap<u64, u32> = HashMap::new();
        for (b, blk) in self.blocks.iter().enumerate() {
            if !seen[b] {
                continue;
            }
            for &i in blk.phis.iter().filter(|&&i| live[i as usize]).chain(&blk.body) {
                let inst = &self.insts[i as usize];
                let group = match &inst.op {
                    Op::Call(f, args) => {
                        let arg = args.get(1).copied();
                        match name_of(*f) {
                            "createHandleFromHeap" => {
                                c.counts[k("heap_handle")] += 1;
                                Some(k("heap_handle_dup"))
                            }
                            "annotateHandle" => Some(k("annotate_dup")),
                            "cbufferLoadLegacy" => Some(k("cbuffer_dup")),
                            "waveReadLaneFirst" => {
                                c.counts[k("wave_first")] += 1;
                                match arg {
                                    Some(v) if is_uni(&strict, v) => {
                                        c.counts[k("wave_first_uniform")] += 1
                                    }
                                    Some(v) if is_uni(&views, v) => {
                                        c.counts[k("wave_first_view")] += 1
                                    }
                                    Some(v) if is_wave(&uni, &wave, v) => {
                                        c.counts[k("wave_first_of_wave")] += 1
                                    }
                                    _ => {}
                                }
                                None
                            }
                            "waveActiveBallot" => {
                                c.counts[k("ballot")] += 1;
                                None
                            }
                            _ => None,
                        }
                    }
                    Op::Cast(_, V::Inst(j)) if matches!(self.insts[*j as usize].op, Op::Cast(..)) => {
                        c.counts[k("cast_chain")] += 1;
                        None
                    }
                    _ => None,
                };
                if vn[i as usize] >> 63 != 0 {
                    continue;
                }
                let seen_before = firsts.entry(vn[i as usize]).or_insert(0);
                *seen_before += 1;
                if *seen_before > 1 {
                    c.counts[k("pure_dup")] += 1;
                    if let Some(g) = group {
                        c.counts[g] += 1;
                    }
                }
            }
        }
    }
}
