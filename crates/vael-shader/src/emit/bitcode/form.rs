use std::collections::{HashMap, HashSet};

use super::{Attr, Bin, Cast, Module, Op, Term, Ty, V, for_each_operand, pred, successors};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Site {
    Uniform,
    Waterfall,
    Count(u32),
}

pub(crate) struct Sites {
    pub(crate) first: Vec<(u32, Site)>,
    pub(crate) counts: u32,
    pub(crate) other_lanes: bool,
}

pub(crate) struct VertexForm {
    pub(crate) vid: V,
    pub(crate) threads: u32,
    pub(crate) job: Option<V>,
    pub(crate) side: Option<V>,
    pub(crate) front: Vec<V>,
}

pub(crate) struct IndexForm {
    pub(crate) threads: u32,
    pub(crate) prims: u32,
    pub(crate) job: V,
    pub(crate) index: V,
    pub(crate) side: Option<V>,
    pub(crate) front: Vec<V>,
}

struct Calls {
    i32t: Ty,
    i8t: Ty,
    void: Ty,
    ret: Ty,
}

impl Module {
    fn callee(&self, i: u32) -> Option<(&str, &[V])> {
        match &self.insts[i as usize].op {
            Op::Call(f, args) => {
                let n = self.funcs[*f as usize].name.as_str();
                let n = n.strip_prefix("dx.op.").unwrap_or(n);
                Some((n.split('.').next().unwrap_or(n), args.as_slice()))
            }
            _ => None,
        }
    }

    fn full_name(&self, i: u32) -> &str {
        match &self.insts[i as usize].op {
            Op::Call(f, _) => self.funcs[*f as usize].name.as_str(),
            _ => "",
        }
    }

    fn constant_table(&self, p: V) -> bool {
        let base = match p {
            V::Inst(g) => match &self.insts[g as usize].op {
                Op::Gep(_, base, _) => *base,
                _ => p,
            },
            _ => p,
        };
        matches!(base, V::Global(g) if self.globals[g as usize].init.is_some())
    }

    fn in_cycle(&self, b: usize) -> bool {
        let mut seen = vec![false; self.blocks.len()];
        let mut stack: Vec<usize> = successors(self.blocks[b].term).iter().copied().collect();
        while let Some(x) = stack.pop() {
            if x == b {
                return true;
            }
            if std::mem::replace(&mut seen[x], true) {
                continue;
            }
            stack.extend(successors(self.blocks[x].term).iter().copied());
        }
        false
    }

    pub(crate) fn mesh_form_sites(&self) -> Result<Sites, &'static str> {
        let n = self.insts.len();
        let reached = self.reached();
        let mut block_of = vec![usize::MAX; n];
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in blk.phis.iter().chain(&blk.body) {
                block_of[i as usize] = b;
            }
        }
        let mut users: Vec<Vec<u32>> = vec![Vec::new(); n];
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in blk.phis.iter().chain(&blk.body) {
                for_each_operand(&self.insts[i as usize].op, |v| {
                    if let V::Inst(j) = v {
                        users[j as usize].push(i);
                    }
                });
            }
        }
        let uni = self.uniform_values(true);
        let mut first = Vec::new();
        let mut other_lanes = false;
        let mut by_block: HashMap<usize, Vec<V>> = HashMap::new();
        let mut rfl = Vec::new();
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in &blk.body {
                if let Some(store) = match &self.insts[i as usize].op {
                    Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => Some(true),
                    Op::Load(p) => Some(!self.constant_table(*p)),
                    _ => None,
                } && store
                {
                    return Err("group-shared memory in a mesh program");
                }
                let Some((name, args)) = self.callee(i) else { continue };
                match name {
                    "waveReadLaneFirst" => {
                        if self.full_name(i) != "dx.op.waveReadLaneFirst.i32" {
                            return Err("a first-lane read of a value not 32 bits wide");
                        }
                        by_block.entry(b).or_default().push(args[1]);
                        rfl.push((b, i, args[1]));
                    }
                    "groupId" if args.get(1).and_then(|&k| self.int_k(k)).map(|k| k.1) != Some(0) => {
                        return Err("a group id past its first component");
                    }
                    "storePrimitiveOutput" => return Err("per-primitive outputs"),
                    "barrier" => return Err("a group barrier"),
                    _ if name.contains("Store") || name.starts_with("atomic") || name == "discard" => {
                        return Err("a mesh program that stores");
                    }
                    _ if name.starts_with("wave") || name.starts_with("quad") => other_lanes = true,
                    _ => {}
                }
            }
        }
        let thin = |m: &Module, v: V| -> Option<u32> {
            let V::Inst(j) = v else { return None };
            match m.insts[j as usize].op {
                Op::Cast(Cast::ZExt, _) | Op::Bin(Bin::Shl | Bin::Or, ..) => Some(j),
                _ => None,
            }
        };
        let operand_closure = |m: &Module, x: V| -> HashSet<V> {
            let mut seen = HashSet::new();
            let mut stack = vec![x];
            while let Some(y) = stack.pop() {
                if !seen.insert(y) {
                    continue;
                }
                if let V::Inst(j) = y
                    && matches!(
                        m.insts[j as usize].op,
                        Op::Cast(Cast::ZExt, _) | Op::Bin(Bin::Shl | Bin::Or | Bin::LShr | Bin::And, ..)
                    )
                {
                    for_each_operand(&m.insts[j as usize].op, |o| stack.push(o));
                }
            }
            seen
        };
        let mut counts = 0;
        for (b, i, x) in rfl {
            let lane_free = match x {
                V::Inst(j) => uni[j as usize],
                _ => true,
            };
            if lane_free {
                first.push((i, Site::Uniform));
                continue;
            }
            let mine: HashSet<V> = by_block[&b].iter().copied().collect();
            let mut ok = true;
            let mut stack = vec![i];
            let mut seen = HashSet::new();
            while let Some(y) = stack.pop() {
                if !ok {
                    break;
                }
                if !seen.insert(y) {
                    continue;
                }
                for &u in &users[y as usize] {
                    if thin(self, V::Inst(u)).is_some() {
                        stack.push(u);
                        continue;
                    }
                    match self.insts[u as usize].op {
                        Op::Cmp(pred::EQ, a, c) => {
                            let other = if a == V::Inst(y) { c } else { a };
                            if operand_closure(self, other).is_disjoint(&mine) {
                                ok = false;
                            }
                        }
                        _ => ok = false,
                    }
                }
            }
            if ok {
                first.push((i, Site::Waterfall));
                continue;
            }
            let mut seen = HashSet::new();
            let mut stack = vec![i];
            let mut ok = true;
            while let Some(y) = stack.pop() {
                if !seen.insert(y) {
                    continue;
                }
                if let Some((name, _)) = self.callee(y)
                    && y != i
                {
                    let void = self.is_void(self.insts[y as usize].ty);
                    if name.contains("Load")
                        || name.contains("sample")
                        || name.contains("createHandle")
                        || name.contains("gather")
                        || name.contains("Output")
                        || void && name != "emitIndices"
                    {
                        ok = false;
                        break;
                    }
                }
                if matches!(self.insts[y as usize].op, Op::Load(_)) {
                    ok = false;
                    break;
                }
                stack.extend(users[y as usize].iter().copied());
            }
            if !ok {
                return Err("a first-lane read whose value reaches data");
            }
            if self.in_cycle(b) {
                return Err("a first-lane read of the counts inside a loop");
            }
            first.push((i, Site::Count(counts)));
            counts += 1;
        }
        Ok(Sites { first, counts, other_lanes })
    }

    fn make(&mut self, ty: Ty, op: Op) -> V {
        let i = self.insts.len() as u32;
        self.insts.push(super::Inst { ty, op });
        V::Inst(i)
    }

    fn op_fn(&mut self, name: &str, ret: Ty, attr: Attr, args: &[Ty]) -> u32 {
        let i32t = self.int(32);
        let mut params = vec![i32t];
        params.extend_from_slice(args);
        let fty = self.func_ty(ret, params);
        self.ptr(fty);
        let V::Func(f) = self.function(&format!("dx.op.{name}"), fty, Some(attr), false) else {
            unreachable!()
        };
        f
    }

    fn calls(&mut self) -> Calls {
        let i32t = self.int(32);
        let i8t = self.int(8);
        let void = self.void();
        let ret = self.named_struct("dx.types.ResRet.i32", vec![i32t; 5]);
        Calls { i32t, i8t, void, ret }
    }

    fn emit_bin(&mut self, out: &mut Vec<u32>, op: Bin, a: V, b: V) -> V {
        let ty = self.type_of(a);
        let v = self.make(ty, Op::Bin(op, a, b));
        if let V::Inst(i) = v {
            out.push(i);
        }
        v
    }

    fn emit_op(&mut self, out: &mut Vec<u32>, ty: Ty, op: Op) -> V {
        let v = self.make(ty, op);
        if let V::Inst(i) = v {
            out.push(i);
        }
        v
    }

    fn raw_load(&mut self, out: &mut Vec<u32>, c: &Calls, handle: V, at: V) -> V {
        let handle_ty = self.type_of(handle);
        let f = self.op_fn("rawBufferLoad.i32", c.ret, Attr::ReadOnly, &[handle_ty, c.i32t, c.i32t, c.i8t, c.i32t]);
        let (op, undef, one, align) = (self.i32(139), self.undef(c.i32t), self.i8(1), self.i32(4));
        let r = self.emit_op(out, c.ret, Op::Call(f, vec![op, handle, at, undef, one, align]));
        let i32t = c.i32t;
        self.emit_op(out, i32t, Op::Extract(r, 0))
    }

    fn raw_store(&mut self, out: &mut Vec<u32>, c: &Calls, handle: V, at: V, values: &[V]) {
        let handle_ty = self.type_of(handle);
        let i32t = c.i32t;
        let f = self.op_fn(
            "rawBufferStore.i32",
            c.void,
            Attr::NoUnwind,
            &[handle_ty, i32t, i32t, i32t, i32t, i32t, i32t, c.i8t, i32t],
        );
        let (op, undef, align) = (self.i32(140), self.undef(i32t), self.i32(4));
        let mask = self.i8((1u8 << values.len()) - 1);
        let mut args = vec![op, handle, at, undef];
        for k in 0..4 {
            args.push(values.get(k).copied().unwrap_or(undef));
        }
        args.push(mask);
        args.push(align);
        let void = c.void;
        self.emit_op(out, void, Op::Call(f, args));
    }

    fn hoist_front(&mut self, entry: usize, front: &[V]) {
        let mut set: Vec<u32> = Vec::new();
        for &v in front {
            let mut stack = vec![v];
            let mut chain = Vec::new();
            while let Some(x) = stack.pop() {
                if let V::Inst(j) = x
                    && self.blocks[entry].body.contains(&j)
                    && !chain.contains(&j)
                    && !set.contains(&j)
                {
                    chain.push(j);
                    for_each_operand(&self.insts[j as usize].op, |o| stack.push(o));
                }
            }
            chain.sort_unstable();
            set.extend(chain);
        }
        set.sort_unstable();
        set.dedup();
        let body = &mut self.blocks[entry].body;
        body.retain(|i| !set.contains(i));
        let mut next = set;
        next.extend(body.iter().copied());
        *body = next;
    }

    fn apply(&mut self, repl: &HashMap<u32, V>, drop: &HashSet<u32>) {
        let resolve = |mut v: V| {
            let mut n = 0;
            while let V::Inst(j) = v {
                match repl.get(&j) {
                    Some(&r) if n < 64 => {
                        v = r;
                        n += 1;
                    }
                    _ => break,
                }
            }
            v
        };
        for blk in &mut self.blocks {
            blk.body.retain(|i| !drop.contains(i));
            if let Some(Term::CondBr(c, t, f)) = blk.term {
                blk.term = Some(Term::CondBr(resolve(c), t, f));
            }
        }
        for inst in &mut self.insts {
            super::opt::map_operands(&mut inst.op, resolve);
        }
    }

    fn front_call(&mut self, entry: usize, name: &str, opcode: u32, comp: Option<u32>) -> V {
        let i32t = self.int(32);
        let args: Vec<Ty> = comp.iter().map(|_| i32t).collect();
        let f = self.op_fn(name, i32t, Attr::ReadNone, &args);
        let mut a = vec![self.i32(opcode)];
        if let Some(c) = comp {
            a.push(self.i32(c));
        }
        let v = self.make(i32t, Op::Call(f, a));
        if let V::Inst(i) = v {
            self.blocks[entry].body.insert(0, i);
        }
        v
    }

    fn side_slot(&mut self, out: &mut Vec<u32>, base: V, gx: V, flat: V, threads: u32, counts: u32, k: u32) -> V {
        let waves = self.i32(threads.div_ceil(32));
        let five = self.i32(5);
        let w = self.emit_bin(out, Bin::LShr, flat, five);
        let g = self.emit_bin(out, Bin::Mul, gx, waves);
        let s = self.emit_bin(out, Bin::Add, base, g);
        let s = self.emit_bin(out, Bin::Add, s, w);
        let kk = self.i32(counts);
        let s = self.emit_bin(out, Bin::Mul, s, kk);
        let kv = self.i32(k);
        let s = self.emit_bin(out, Bin::Add, s, kv);
        let four = self.i32(4);
        self.emit_bin(out, Bin::Mul, s, four)
    }

    pub(crate) fn vertex_form(&mut self, entry: usize, sites: &Sites, f: VertexForm) -> Result<(), &'static str> {
        if sites.other_lanes {
            return Err("wave operations the vertex form has no lanes for");
        }
        let c = self.calls();
        self.hoist_front(entry, &f.front);
        let site_of: HashMap<u32, Site> = sites.first.iter().copied().collect();
        let mut repl: HashMap<u32, V> = HashMap::new();
        let mut drop: HashSet<u32> = HashSet::new();
        let t = self.i32(f.threads);
        let mut head = Vec::new();
        let flat = self.emit_bin(&mut head, Bin::URem, f.vid, t);
        let gx = self.emit_bin(&mut head, Bin::UDiv, f.vid, t);
        let side_base = match (f.job, sites.counts) {
            (Some(job), n) if n > 0 => {
                let z = self.i32(4);
                Some(self.raw_load(&mut head, &c, job, z))
            }
            _ => None,
        };
        let at = f.front.iter().filter_map(|v| match v {
            V::Inst(j) => self.blocks[entry].body.iter().position(|x| x == j),
            _ => None,
        });
        let at = at.max().map_or(0, |p| p + 1);
        for (k, i) in head.into_iter().enumerate() {
            self.blocks[entry].body.insert(at + k, i);
        }
        let mut store_fns: HashMap<String, u32> = HashMap::new();
        for b in 0..self.blocks.len() {
            let body = std::mem::take(&mut self.blocks[b].body);
            let mut out = Vec::with_capacity(body.len());
            for i in body {
                let Some((name, args)) = self.callee(i) else {
                    out.push(i);
                    continue;
                };
                let args = args.to_vec();
                match name {
                    "flattenedThreadIdInGroup" => {
                        repl.insert(i, flat);
                    }
                    "groupId" => {
                        repl.insert(i, gx);
                    }
                    "setMeshOutputCounts" | "emitIndices" => {
                        drop.insert(i);
                    }
                    "storeVertexOutput" => {
                        let full = self.full_name(i).to_string();
                        let suffix = full.rsplit('.').next().unwrap_or("f32").to_string();
                        let vty = self.type_of(args[4]);
                        let func = match store_fns.get(&suffix) {
                            Some(&g) => g,
                            None => {
                                let i32t = c.i32t;
                                let g = self.op_fn(&format!("storeOutput.{suffix}"), c.void, Attr::NoUnwind, &[i32t, i32t, c.i8t, vty]);
                                store_fns.insert(suffix, g);
                                g
                            }
                        };
                        let op = self.i32(5);
                        let void = c.void;
                        self.emit_op(&mut out, void, Op::Call(func, vec![op, args[1], args[2], args[3], args[4]]));
                        drop.insert(i);
                    }
                    "waveReadLaneFirst" => match site_of.get(&i) {
                        Some(Site::Uniform | Site::Waterfall) => {
                            repl.insert(i, args[1]);
                        }
                        Some(&Site::Count(k)) => {
                            let (Some(side), Some(base)) = (f.side, side_base) else {
                                return Err("a count read without the side buffer");
                            };
                            let slot = self.side_slot(&mut out, base, gx, flat, f.threads, sites.counts, k);
                            let v = self.raw_load(&mut out, &c, side, slot);
                            repl.insert(i, v);
                        }
                        None => return Err("a first-lane read the vertex form cannot place"),
                    },
                    _ => out.push(i),
                }
            }
            self.blocks[b].body = out;
        }
        self.apply(&repl, &drop);
        Ok(())
    }

    pub(crate) fn index_form(&mut self, entry: usize, sites: &Sites, f: IndexForm) -> Result<(), &'static str> {
        let c = self.calls();
        self.hoist_front(entry, &f.front);
        let site_of: HashMap<u32, Site> = sites.first.iter().copied().collect();
        let mut drop: HashSet<u32> = HashSet::new();
        let flat = self.front_call(entry, "flattenedThreadIdInGroup.i32", 96, None);
        let gz = self.front_call(entry, "groupId.i32", 94, Some(2));
        let gy = self.front_call(entry, "groupId.i32", 94, Some(1));
        let gx = self.front_call(entry, "groupId.i32", 94, Some(0));
        let mut head = Vec::new();
        let k0 = self.i32(0);
        let k4 = self.i32(4);
        let k8 = self.i32(8);
        let k12 = self.i32(12);
        let ibase = self.raw_load(&mut head, &c, f.job, k0);
        let sbase = self.raw_load(&mut head, &c, f.job, k4);
        let nx = self.raw_load(&mut head, &c, f.job, k8);
        let ny = self.raw_load(&mut head, &c, f.job, k12);
        let yz = self.emit_bin(&mut head, Bin::Mul, gz, ny);
        let yz = self.emit_bin(&mut head, Bin::Add, yz, gy);
        let g = self.emit_bin(&mut head, Bin::Mul, yz, nx);
        let g = self.emit_bin(&mut head, Bin::Add, g, gx);
        let p = self.i32(f.prims);
        let gp = self.emit_bin(&mut head, Bin::Mul, g, p);
        let t = self.i32(f.threads);
        let vbase = self.emit_bin(&mut head, Bin::Mul, gx, t);
        {
            let s = self.emit_bin(&mut head, Bin::Add, gp, flat);
            let three = self.i32(3);
            let s = self.emit_bin(&mut head, Bin::Mul, s, three);
            let s = self.emit_bin(&mut head, Bin::Add, s, ibase);
            let s = self.emit_bin(&mut head, Bin::Mul, s, k4);
            let i1 = self.int(1);
            let inside = self.emit_op(&mut head, i1, Op::Cmp(pred::IULT, flat, p));
            let s = self.emit_op(&mut head, c.i32t, Op::Select(inside, s, k0));
            self.raw_store(&mut head, &c, f.index, s, &[k0, k0, k0]);
        }
        let at = f.front.iter().filter_map(|v| match v {
            V::Inst(j) => self.blocks[entry].body.iter().position(|x| x == j),
            _ => None,
        });
        let at = at.max().map_or(4, |p| p + 1).max(4);
        for (k, i) in head.into_iter().enumerate() {
            self.blocks[entry].body.insert(at + k, i);
        }
        for b in 0..self.blocks.len() {
            let body = std::mem::take(&mut self.blocks[b].body);
            let mut out = Vec::with_capacity(body.len());
            for i in body {
                let Some((name, args)) = self.callee(i) else {
                    out.push(i);
                    continue;
                };
                let args = args.to_vec();
                match name {
                    "setMeshOutputCounts" | "storeVertexOutput" => {
                        drop.insert(i);
                    }
                    "emitIndices" => {
                        let prim = args[1];
                        let s = self.emit_bin(&mut out, Bin::Add, gp, prim);
                        let three = self.i32(3);
                        let s = self.emit_bin(&mut out, Bin::Mul, s, three);
                        let s = self.emit_bin(&mut out, Bin::Add, s, ibase);
                        let four = self.i32(4);
                        let s = self.emit_bin(&mut out, Bin::Mul, s, four);
                        let i1 = self.int(1);
                        let inside = self.emit_op(&mut out, i1, Op::Cmp(pred::IULT, prim, p));
                        let zero = self.i32(0);
                        let i32t = c.i32t;
                        let s = self.emit_op(&mut out, i32t, Op::Select(inside, s, zero));
                        let corners: Vec<V> = (2..5).map(|k| args[k]).collect();
                        let mut v = Vec::new();
                        for x in corners {
                            v.push(self.emit_bin(&mut out, Bin::Add, x, vbase));
                        }
                        self.raw_store(&mut out, &c, f.index, s, &v);
                        drop.insert(i);
                    }
                    "waveReadLaneFirst" => {
                        out.push(i);
                        if let Some(&Site::Count(k)) = site_of.get(&i) {
                            let Some(side) = f.side else {
                                return Err("a count read without the side buffer");
                            };
                            let slot = self.side_slot(&mut out, sbase, gx, flat, f.threads, sites.counts, k);
                            self.raw_store(&mut out, &c, side, slot, &[V::Inst(i)]);
                        }
                    }
                    _ => out.push(i),
                }
            }
            self.blocks[b].body = out;
        }
        self.apply(&HashMap::new(), &drop);
        Ok(())
    }
}
