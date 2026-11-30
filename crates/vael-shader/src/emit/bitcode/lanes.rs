use std::collections::HashMap;

use super::{Bin, Const, Module, Op, Term, V, for_each_operand};
use super::opt::Effect;

fn uniform_call(name: &str) -> bool {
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
            | "legacyF16ToF32"
            | "legacyF32ToF16"
            | "makeDouble"
            | "splitDouble"
            | "dot4AddPacked"
            | "groupId"
    )
}

impl Module {
    fn call_name(&self, f: u32) -> &str {
        let n = self.funcs.get(f as usize).map_or("", |f| f.name.as_str());
        let n = n.strip_prefix("dx.op.").unwrap_or(n);
        n.split('.').next().unwrap_or(n)
    }

    fn read_only_view(&self, h: V) -> bool {
        let V::Inst(a) = h else { return false };
        let Op::Call(f, args) = &self.insts[a as usize].op else {
            return false;
        };
        if self.call_name(*f) != "annotateHandle" {
            return false;
        }
        let Some(&V::Const(props)) = args.get(2) else {
            return false;
        };
        let Const::Aggregate(fields) = &self.consts[props as usize].1 else {
            return false;
        };
        match fields.first().map(|&k| &self.consts[k as usize].1) {
            Some(Const::Int(kind)) => kind & 0x1000 == 0 && matches!(kind & 0xff, 10..=12),
            _ => false,
        }
    }

    pub(crate) fn uniform_values(&self, views: bool) -> Vec<bool> {
        let n = self.insts.len();
        let mut uni = vec![false; n];
        let is = |uni: &[bool], v: V| match v {
            V::Inst(j) => uni.get(j as usize).copied().unwrap_or(false),
            V::Const(_) | V::Global(_) | V::Func(_) => true,
        };
        let nb = self.blocks.len();
        let mut join_of = vec![usize::MAX; n];
        let mut idom = vec![usize::MAX; nb];
        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); nb];
        if nb > 0 {
            let tree = self.dominator_tree();
            for &b in &tree.order {
                for &c in &tree.children[b] {
                    idom[c] = b;
                }
                for &p in &self.blocks[b].phis {
                    join_of[p as usize] = b;
                }
            }
            preds = tree.preds;
        }
        for i in 0..n {
            let inst = &self.insts[i];
            let mut all = true;
            for_each_operand(&inst.op, |v| all &= is(&uni, v));
            if let Op::Phi(_) = inst.op {
                let j = join_of[i];
                if !all || j == usize::MAX || idom[j] == usize::MAX {
                    continue;
                }
                let top = idom[j];
                let mut seen = vec![false; nb];
                let mut stack: Vec<usize> = preds[j].clone();
                let mut same = !stack.is_empty();
                while let Some(b) = stack.pop() {
                    if std::mem::replace(&mut seen[b], true) {
                        continue;
                    }
                    if let Some(Term::CondBr(c, ..)) = self.blocks[b].term {
                        same &= is(&uni, c);
                    }
                    if !same {
                        break;
                    }
                    if b != top {
                        stack.extend(preds[b].iter().copied());
                    }
                }
                uni[i] = same;
                continue;
            }
            uni[i] = all
                && match &inst.op {
                    Op::Bin(..)
                    | Op::Cast(..)
                    | Op::Cmp(..)
                    | Op::Select(..)
                    | Op::Extract(..)
                    | Op::Gep(..) => true,
                    Op::Load(_) => self.class_of_load(i as u32) == Effect::Pure,
                    Op::Call(f, args) => {
                        let name = self.call_name(*f);
                        uniform_call(name)
                            || views
                                && matches!(name, "rawBufferLoad" | "bufferLoad")
                                && args.get(1).is_some_and(|&h| self.read_only_view(h))
                    }
                    _ => false,
                };
        }
        uni
    }

    fn class_of_load(&self, i: u32) -> Effect {
        let Op::Load(p) = self.insts[i as usize].op else {
            return Effect::Writes;
        };
        let base = match p {
            V::Inst(g) => match &self.insts[g as usize].op {
                Op::Gep(_, base, _) => *base,
                _ => p,
            },
            _ => p,
        };
        match base {
            V::Global(g) if self.globals[g as usize].init.is_some() => Effect::Pure,
            _ => Effect::Reads,
        }
    }

    pub(crate) fn drop_uniform_first(&mut self) -> bool {
        let uni = self.uniform_values(false);
        let reached = self.reached();
        let mut repl: HashMap<u32, V> = HashMap::new();
        for (b, blk) in self.blocks.iter().enumerate() {
            if !reached[b] {
                continue;
            }
            for &i in &blk.body {
                let Op::Call(f, args) = &self.insts[i as usize].op else {
                    continue;
                };
                let opcode = match self.call_name(*f) {
                    "waveReadLaneFirst" if args.len() == 2 => 118,
                    "waveReadLaneAt" if args.len() == 3 => 117,
                    _ => continue,
                };
                if args.first().and_then(|&k| self.int_k(k)).map(|k| k.1) != Some(opcode) {
                    continue;
                }
                let Some(&x) = args.get(1) else { continue };
                let x = match x {
                    V::Inst(j) => repl.get(&j).copied().unwrap_or(x),
                    _ => x,
                };
                let uniform = match x {
                    V::Inst(j) => uni[j as usize],
                    _ => true,
                };
                if uniform {
                    repl.insert(i, x);
                }
            }
        }
        if repl.is_empty() {
            return false;
        }
        let resolve = |v: V| match v {
            V::Inst(j) => repl.get(&j).copied().unwrap_or(v),
            _ => v,
        };
        for blk in &mut self.blocks {
            blk.body.retain(|i| !repl.contains_key(i));
            if let Some(Term::CondBr(c, t, f)) = blk.term {
                blk.term = Some(Term::CondBr(resolve(c), t, f));
            }
        }
        for inst in &mut self.insts {
            super::opt::map_operands(&mut inst.op, resolve);
        }
        true
    }

    pub(crate) fn hoist_uniform(&mut self) -> bool {
        if self.blocks.is_empty() {
            return false;
        }
        let uni = self.uniform_values(false);
        let effects = self.effects();
        let tree = self.dominator_tree();
        let nb = self.blocks.len();
        let mut parent = vec![usize::MAX; nb];
        let mut depth = vec![0usize; nb];
        for &b in &tree.order {
            for &c in &tree.children[b] {
                parent[c] = b;
            }
        }
        for &b in &tree.order {
            if parent[b] != usize::MAX {
                depth[b] = depth[parent[b]] + 1;
            }
        }
        let in_tree = {
            let mut t = vec![false; nb];
            for &b in &tree.order {
                t[b] = true;
            }
            t
        };
        let lca = |mut a: usize, mut b: usize| {
            while depth[a] > depth[b] {
                a = parent[a];
            }
            while depth[b] > depth[a] {
                b = parent[b];
            }
            while a != b {
                a = parent[a];
                b = parent[b];
            }
            a
        };
        let n = self.insts.len();
        let mut home = vec![usize::MAX; n];
        for &b in &tree.order {
            for &i in self.blocks[b].phis.iter().chain(&self.blocks[b].body) {
                home[i as usize] = b;
            }
        }
        let movable = |m: &Module, home: &[usize], i: usize| -> bool {
            if !uni[i] || home[i] == usize::MAX {
                return false;
            }
            match &m.insts[i].op {
                Op::Bin(Bin::UDiv | Bin::SDiv | Bin::URem, ..) => false,
                Op::Bin(..) | Op::Cast(..) | Op::Cmp(..) | Op::Select(..) | Op::Extract(..) | Op::Gep(..) => true,
                Op::Load(_) => m.class_of_load(i as u32) == Effect::Pure,
                Op::Call(f, _) => effects.get(*f as usize) == Some(&Effect::Pure),
                _ => false,
            }
        };
        let mut repl: Vec<Option<V>> = vec![None; n];
        let resolve = |repl: &[Option<V>], mut v: V| {
            while let V::Inst(j) = v {
                match repl[j as usize] {
                    Some(r) => v = r,
                    None => break,
                }
            }
            v
        };
        let operand_key = |v: V| -> (u8, u32) {
            match v {
                V::Inst(j) => (0, j),
                V::Const(j) => (1, j),
                V::Global(j) => (2, j),
                V::Func(j) => (3, j),
            }
        };
        let dominates = |a: usize, mut b: usize| {
            while depth[b] > depth[a] {
                b = parent[b];
            }
            a == b
        };
        let start = home.clone();
        let mut reps: HashMap<Vec<u64>, u32> = HashMap::new();
        let mut changed = false;
        for i in 0..n {
            if !movable(self, &home, i) {
                continue;
            }
            let inst = &self.insts[i];
            let mut key: Vec<u64> = vec![u64::from(inst.ty.0)];
            match &inst.op {
                Op::Bin(b, ..) => key.extend([1, *b as u64]),
                Op::Cast(c, _) => key.extend([2, *c as u64]),
                Op::Cmp(p, ..) => key.extend([3, u64::from(*p)]),
                Op::Select(..) => key.push(4),
                Op::Extract(_, x) => key.extend([5, u64::from(*x)]),
                Op::Gep(t, ..) => key.extend([6, u64::from(t.0)]),
                Op::Load(_) => key.push(7),
                Op::Call(f, _) => key.extend([8, u64::from(*f)]),
                _ => continue,
            }
            for_each_operand(&inst.op, |v| {
                let (k, j) = operand_key(resolve(&repl, v));
                key.push(u64::from(k) << 32 | u64::from(j));
            });
            let Some(&r) = reps.get(&key) else {
                reps.insert(key, i as u32);
                continue;
            };
            let (hr, hi) = (home[r as usize], home[i]);
            let target = lca(hr, hi);
            if target == hi {
                reps.insert(key, i as u32);
                continue;
            }
            if target == hr || !in_tree[target] {
                continue;
            }
            let mut ok = true;
            for_each_operand(&self.insts[r as usize].op, |v| {
                if let V::Inst(j) = resolve(&repl, v) {
                    let h = home[j as usize];
                    ok &= h != usize::MAX && dominates(h, target);
                }
            });
            if !ok {
                continue;
            }
            repl[i] = Some(V::Inst(r));
            home[r as usize] = target;
            changed = true;
        }
        if !changed {
            return false;
        }
        let mut lifted: Vec<u32> = (0..n as u32)
            .filter(|&i| repl[i as usize].is_none() && home[i as usize] != start[i as usize])
            .collect();
        lifted.sort_unstable();
        let gone: Vec<bool> = (0..n)
            .map(|i| repl[i].is_some() || (home[i] != start[i] && home[i] != usize::MAX))
            .collect();
        for blk in &mut self.blocks {
            blk.body.retain(|&i| !gone[i as usize]);
        }
        for i in lifted {
            self.blocks[home[i as usize]].body.push(i);
        }
        for blk in &mut self.blocks {
            if let Some(Term::CondBr(c, t, f)) = blk.term {
                blk.term = Some(Term::CondBr(resolve(&repl, c), t, f));
            }
        }
        for inst in &mut self.insts {
            super::opt::map_operands(&mut inst.op, |v| resolve(&repl, v));
        }
        true
    }
}
