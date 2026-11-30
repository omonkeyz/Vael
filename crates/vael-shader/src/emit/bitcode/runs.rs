use std::collections::HashMap;

use super::opt::{Effect, map_operands};
use super::{Module, Op, Tag, Term, V, for_each_operand};

pub(crate) const LEAST: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Head,
    Post,
    Inner,
    Sel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pos {
    Cond,
    True,
    False,
    Other,
}

fn lane_bound(name: &str) -> bool {
    let n = name.strip_prefix("dx.op.").unwrap_or(name);
    let n = n.split('.').next().unwrap_or(n);
    matches!(n, "sample" | "sampleBias" | "sampleCmp" | "sampleCmpBias" | "calculateLOD")
        || n.starts_with("deriv")
        || n.starts_with("wave")
        || n.starts_with("quad")
}

impl Module {
    fn movable(&self, effects: &[Effect], i: u32) -> bool {
        match &self.insts[i as usize].op {
            Op::Bin(..) | Op::Cast(..) | Op::Cmp(..) | Op::Select(..) | Op::Extract(..) | Op::Gep(..) | Op::Load(_) => {
                true
            }
            Op::Call(f, args) => {
                let func = &self.funcs[*f as usize];
                if lane_bound(&func.name) {
                    return false;
                }
                let n = func.name.strip_prefix("dx.op.").unwrap_or(&func.name);
                if n.starts_with("unary")
                    && let Some(&a) = args.first()
                    && let Some((_, k)) = self.int_k(a)
                    && (83..=86).contains(&k)
                {
                    return false;
                }
                matches!(effects[*f as usize], Effect::Pure | Effect::Reads)
            }
            _ => false,
        }
    }

    fn boundary(&self, effects: &[Effect], i: u32) -> bool {
        match &self.insts[i as usize].op {
            Op::Store(..) | Op::AtomicRmw(..) | Op::CmpXchg(..) => true,
            Op::Call(f, _) => effects[*f as usize] == Effect::Writes,
            _ => false,
        }
    }

    fn guard_of(&self, i: u32) -> Option<(V, V, V)> {
        if self.tags.get(&i) != Some(&Tag::Guard) {
            return None;
        }
        match self.insts[i as usize].op {
            Op::Select(c, t, f) => Some((c, t, f)),
            _ => None,
        }
    }

    pub(crate) fn guard_runs(&mut self, least: usize) -> bool {
        let effects = self.effects();
        let mut reached = self.reached();
        let mut changed = false;
        let mut b = 0;
        while b < self.blocks.len() {
            if !reached[b] {
                b += 1;
                continue;
            }
            match self.guard_run_in(b, &effects, least) {
                Some((then, join)) => {
                    reached.resize(self.blocks.len(), false);
                    reached[then] = true;
                    reached[join] = true;
                    changed = true;
                }
                None => b += 1,
            }
        }
        changed
    }

    fn guard_run_in(&mut self, b: usize, effects: &[Effect], least: usize) -> Option<(usize, usize)> {
        let body = self.blocks[b].body.clone();
        let mut start = 0;
        while start < body.len() {
            let mut end = start;
            while end < body.len() && !self.boundary(effects, body[end]) {
                end += 1;
            }
            if end - start >= least {
                let mut counts: HashMap<V, usize> = HashMap::new();
                for &i in &body[start..end] {
                    if let Some((c, ..)) = self.guard_of(i) {
                        *counts.entry(c).or_default() += 1;
                    }
                }
                let mut conds: Vec<(V, usize)> = counts.into_iter().filter(|&(_, n)| n >= least).collect();
                conds.sort_by(|x, y| y.1.cmp(&x.1).then(x.0.cmp(&y.0)));
                for (g, _) in conds {
                    if let Some(made) = self.sink_run(b, start, end, g, effects, least) {
                        return Some(made);
                    }
                }
            }
            start = end + 1;
        }
        None
    }

    fn sink_run(
        &mut self,
        b: usize,
        start: usize,
        end: usize,
        g: V,
        effects: &[Effect],
        least: usize,
    ) -> Option<(usize, usize)> {
        let body = self.blocks[b].body.clone();
        let window = &body[start..end];
        let n = self.insts.len();
        let mut inside = vec![false; n];
        for &i in window {
            inside[i as usize] = true;
        }
        let mut ext = vec![false; n];
        let mark = |v: V, ext: &mut Vec<bool>| {
            if let V::Inst(j) = v
                && inside[j as usize]
            {
                ext[j as usize] = true;
            }
        };
        for (k, blk) in self.blocks.iter().enumerate() {
            for &i in blk.phis.iter() {
                for_each_operand(&self.insts[i as usize].op, |v| mark(v, &mut ext));
            }
            for &i in blk.body.iter() {
                if k == b && inside[i as usize] {
                    continue;
                }
                for_each_operand(&self.insts[i as usize].op, |v| mark(v, &mut ext));
            }
            if let Some(Term::CondBr(c, ..)) = blk.term {
                mark(c, &mut ext);
            }
        }
        let mut users: HashMap<u32, Vec<(u32, Pos)>> = HashMap::new();
        for &i in window {
            let sel = self.guard_of(i).filter(|s| s.0 == g);
            let mut add = |v: V, pos: Pos| {
                if let V::Inst(j) = v
                    && inside[j as usize]
                {
                    users.entry(j).or_default().push((i, pos));
                }
            };
            match (sel, &self.insts[i as usize].op) {
                (Some(_), Op::Select(c, t, f)) => {
                    add(*c, Pos::Cond);
                    add(*t, Pos::True);
                    add(*f, Pos::False);
                }
                (_, op) => for_each_operand(op, |v| add(v, Pos::Other)),
            }
        }
        let mut class: HashMap<u32, Class> = HashMap::new();
        for &i in window {
            let c = if self.guard_of(i).is_some_and(|s| s.0 == g) {
                Class::Sel
            } else if self.movable(effects, i) {
                Class::Inner
            } else {
                Class::Head
            };
            class.insert(i, c);
        }
        let of = |class: &HashMap<u32, Class>, v: V| match v {
            V::Inst(j) => class.get(&j).copied(),
            _ => None,
        };
        let walk = |class: &HashMap<u32, Class>, m: &Module, mut v: V, side: bool| -> V {
            while let V::Inst(j) = v
                && class.get(&j) == Some(&Class::Sel)
            {
                let Op::Select(_, t, f) = m.insts[j as usize].op else { break };
                v = if side { t } else { f };
            }
            v
        };
        loop {
            let mut moved = false;
            for &i in window {
                let c = class[&i];
                if c == Class::Head || c == Class::Post {
                    let mut post = false;
                    for_each_operand(&self.insts[i as usize].op, |v| {
                        if matches!(of(&class, v), Some(Class::Inner | Class::Sel | Class::Post)) {
                            post = true;
                        }
                    });
                    let want = if post { Class::Post } else { Class::Head };
                    if want != c {
                        class.insert(i, want);
                        moved = true;
                    }
                }
            }
            for &i in window {
                match class[&i] {
                    Class::Inner => {
                        let mut bad = ext[i as usize];
                        if let Some(us) = users.get(&i) {
                            for &(u, pos) in us {
                                match class[&u] {
                                    Class::Inner => {}
                                    Class::Sel if pos == Pos::True => {}
                                    _ => bad = true,
                                }
                            }
                        }
                        for_each_operand(&self.insts[i as usize].op, |v| {
                            if of(&class, v) == Some(Class::Post) {
                                bad = true;
                            }
                        });
                        if bad {
                            class.insert(i, Class::Head);
                            moved = true;
                        }
                    }
                    Class::Sel => {
                        let Op::Select(_, t, f) = self.insts[i as usize].op else { unreachable!() };
                        let low = walk(&class, self, f, false);
                        let high = walk(&class, self, t, true);
                        let bad = matches!(of(&class, low), Some(Class::Inner | Class::Post))
                            || of(&class, high) == Some(Class::Post);
                        if bad {
                            class.insert(i, Class::Head);
                            moved = true;
                        }
                    }
                    _ => {}
                }
            }
            if !moved {
                break;
            }
        }
        if matches!(of(&class, g), Some(Class::Inner | Class::Sel | Class::Post)) {
            return None;
        }
        let sels: Vec<u32> = window.iter().copied().filter(|i| class[i] == Class::Sel).collect();
        if sels.len() < least {
            return None;
        }
        let high: Vec<(u32, V, V)> = sels
            .iter()
            .map(|&s| (s, walk(&class, self, V::Inst(s), true), walk(&class, self, V::Inst(s), false)))
            .collect();
        let then = self.new_block();
        let join = self.new_block();
        for blk in self.blocks.iter() {
            for &p in &blk.phis {
                if let Op::Phi(inc) = &mut self.insts[p as usize].op {
                    for x in inc.iter_mut() {
                        if x.1 == b {
                            x.1 = join;
                        }
                    }
                }
            }
        }
        let mut phi_of: HashMap<u32, V> = HashMap::new();
        for &(s, t, f) in &high {
            let ty = self.insts[s as usize].ty;
            let p = self.phi(join, ty);
            self.set_phi(p, vec![(t, then), (f, b)]);
            phi_of.insert(s, p);
        }
        let true_of: HashMap<u32, V> = high.iter().map(|&(s, t, _)| (s, t)).collect();
        let head: Vec<u32> = body[..start]
            .iter()
            .copied()
            .chain(window.iter().copied().filter(|i| class[i] == Class::Head))
            .collect();
        let inner: Vec<u32> = window.iter().copied().filter(|i| class[i] == Class::Inner).collect();
        let tail: Vec<u32> = window
            .iter()
            .copied()
            .filter(|i| class[i] == Class::Post)
            .chain(body[end..].iter().copied())
            .collect();
        for &i in &inner {
            map_operands(&mut self.insts[i as usize].op, |v| match v {
                V::Inst(j) => true_of.get(&j).copied().unwrap_or(v),
                _ => v,
            });
        }
        let mut skip = vec![false; n];
        for &i in &inner {
            skip[i as usize] = true;
        }
        let join_phis: Vec<u32> = self.blocks[join].phis.clone();
        let remap = |v: V| match v {
            V::Inst(j) => phi_of.get(&j).copied().unwrap_or(v),
            _ => v,
        };
        let count = self.blocks.len();
        for k in 0..count {
            let ids: Vec<u32> = self.blocks[k].phis.iter().chain(self.blocks[k].body.iter()).copied().collect();
            for i in ids {
                if (i as usize) < n && skip[i as usize] {
                    continue;
                }
                if join_phis.contains(&i) {
                    continue;
                }
                map_operands(&mut self.insts[i as usize].op, remap);
            }
        }
        for &i in &tail {
            map_operands(&mut self.insts[i as usize].op, remap);
        }
        let old = self.blocks[b].term;
        let old = match old {
            Some(Term::CondBr(c, x, y)) => Some(Term::CondBr(remap(c), x, y)),
            t => t,
        };
        for k in 0..count {
            if k == b {
                continue;
            }
            if let Some(Term::CondBr(c, x, y)) = self.blocks[k].term {
                self.blocks[k].term = Some(Term::CondBr(remap(c), x, y));
            }
        }
        self.blocks[b].body = head;
        self.blocks[then].body = inner;
        self.blocks[join].body = tail;
        self.blocks[b].term = Some(Term::CondBr(g, then, join));
        self.blocks[then].term = Some(Term::Br(join));
        self.blocks[join].term = old;
        Some((then, join))
    }
}
