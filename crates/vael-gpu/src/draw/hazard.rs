use super::{Root, State};
use crate::descriptor::View;
use crate::host::HostList;
use crate::list::waits::{self, Access, RASTER, READ, WRITE};
use crate::object::This;

fn texture(resource: usize) -> Option<(u64, u64)> {
    let (at, desc) = crate::resource::texture_memory(resource as This)?;
    let size = crate::resource::texture_layout(&desc)?.size;
    (!at.is_null() && size > 0).then_some((at as u64, size))
}

fn range(view: &View) -> Option<(u64, u64)> {
    match view {
        View::Constant(at, size) => Some((*at, u64::from(*size))),
        View::Unordered(_, counter, _) if *counter != 0 => None,
        View::Shader(r, _) | View::Unordered(r, _, _) if crate::resource::buffer_bytes(*r as This).is_none() => texture(*r),
        View::Placed(_, resource, desc) if resource[0] != 1 => {
            let at = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            Some((at, crate::resource::placed_bytes(resource)?))
        }
        View::Sampler(_) | View::ConsoleSampler(_) => Some((0, 0)),
        _ => crate::descriptor::host::buffer_range(view),
    }
}

impl State {
    pub(crate) fn hazard(&self, list: &HostList, indexed: bool) {
        if waits::old() {
            return;
        }
        let access = self.accesses(indexed);
        if list.wait_region().op(access.as_ref()) {
            crate::list::drain(list, 3);
        }
    }

    fn accesses(&self, indexed: bool) -> Option<Access> {
        let mut a = Access::default();
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return Some(a);
        };
        let lean = super::thin_lean();
        for stage in &p.stages {
            let asked;
            let plan: &waits::plan::Plan = match lean.then(|| waits::plan::kept(&stage.shader)).flatten() {
                Some(plan) => plan,
                None => {
                    asked = waits::plan::of(&stage.shader);
                    let Some(plan) = &asked else {
                        a.unplanned = true;
                        continue;
                    };
                    if lean {
                        waits::plan::keep(&stage.shader, plan);
                    }
                    plan
                }
            };
            a.unknown_read |= plan.unknown_read;
            a.unknown_write |= plan.unknown_write;
            a.atomics |= plan.atomics;
            for (write, entries) in [(false, &plan.reads), (true, &plan.writes)] {
                for &(slot, byte) in entries {
                    let found = match self.graphics.get(usize::from(slot)) {
                        Some(&Root::Table(table)) => crate::descriptor::view(table + u64::from(byte & !31)).and_then(|v| range(&v)),
                        _ => None,
                    };
                    match found {
                        Some((at, len)) => a.add(at, len, if write { WRITE } else { READ }),
                        None if write => a.unknown_write = true,
                        None => a.unknown_read = true,
                    }
                }
            }
        }
        if !p.mesh {
            for (slot, v) in self.vertex.iter().enumerate() {
                if p.slots & 1 << slot != 0 && v.address != 0 {
                    a.add(v.address, u64::from(v.size), READ);
                }
            }
            if indexed && self.index.address != 0 {
                a.add(self.index.address, u64::from(self.index.size), READ);
            }
        }
        for &t in self.targets.iter().chain((self.depth != 0).then_some(&self.depth)) {
            match texture(t) {
                Some((at, len)) => a.add(at, len, RASTER),
                None => a.unknown_write = true,
            }
        }
        Some(a)
    }
}
