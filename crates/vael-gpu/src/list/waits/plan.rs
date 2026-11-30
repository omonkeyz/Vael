use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use vael_shader::NativeProgram;
use vael_shader::gfx10::{Encoding, Fields, decode};
use vael_shader::native::RootType;
use vael_shader::resource::{CODE, MEMORY, Resources, Role, Source};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Plan {
    pub(crate) unknown_read: bool,
    pub(crate) unknown_write: bool,
    pub(crate) atomics: bool,
    pub(crate) reads: Vec<(u8, u32)>,
    pub(crate) writes: Vec<(u8, u32)>,
}

impl Plan {
    fn unknown(&mut self) {
        self.unknown_read = true;
        self.unknown_write = true;
    }

    fn put(&mut self, write: bool, entry: (u8, u32)) {
        let to = if write { &mut self.writes } else { &mut self.reads };
        if !to.contains(&entry) {
            to.push(entry);
        }
    }
}

fn memory_op(name: &str) -> (bool, bool) {
    let atomic = name.contains("atomic");
    (name.contains("store") || atomic, atomic)
}

fn entry(p: &NativeProgram, res: &Resources, leaf: &Source) -> Option<(u8, u32)> {
    let Source::Loaded { load, first } = leaf else {
        return None;
    };
    let (_, a) = res.scalar.iter().find(|(site, _)| site == load)?;
    if a.param == CODE || a.param == MEMORY || a.dynamic.is_some() {
        return None;
    }
    let param = p.layout.get(a.param)?;
    (param.root == RootType::Table).then(|| (param.slot, a.offset.wrapping_add(u32::from(*first) * 4)))
}

pub(crate) fn program(p: &NativeProgram, plan: &mut Plan) {
    let Ok(code) = decode(&p.code) else {
        return plan.unknown();
    };
    for i in &code {
        let Some(name) = i.name() else {
            if !matches!(i.encoding, Encoding::Vop1 | Encoding::Vop2 | Encoding::Vop3 | Encoding::Vop3p | Encoding::Vopc | Encoding::Sop2 | Encoding::Sopc | Encoding::Sopk | Encoding::Exp | Encoding::Vintrp) {
                plan.unknown();
            }
            continue;
        };
        let (writes, atomic) = memory_op(name);
        match i.encoding {
            Encoding::Sop1 if matches!(name, "s_setpc_b64" | "s_swappc_b64") => plan.unknown(),
            Encoding::Sop1 | Encoding::Sop2 | Encoding::Sopk | Encoding::Sopp | Encoding::Sopc => {
                let text = i.text(p.wave64);
                if text.contains("POPS") || text.contains("pops") || text.contains("ORDERED_PS") {
                    plan.unknown();
                }
            }
            Encoding::Flat | Encoding::Global if !name.contains("scratch") => {
                if writes {
                    plan.unknown_write = true;
                } else {
                    plan.unknown_read = true;
                }
            }
            Encoding::Ds => {
                let gds = matches!(i.fields(p.wave64), Fields::Ds { gds: true, .. });
                if gds || ["append", "consume", "ordered", "gws"].iter().any(|n| name.contains(n)) {
                    plan.unknown();
                }
            }
            Encoding::Smem if writes => plan.unknown_write = true,
            _ => {}
        }
        if atomic && matches!(i.encoding, Encoding::Mubuf | Encoding::Mtbuf | Encoding::Mimg | Encoding::Smem) {
            plan.atomics = true;
        }
    }
    let Ok(ir) = vael_shader::spill::build(p) else {
        return plan.unknown();
    };
    let res = vael_shader::resource::track(&ir, &p.layout, p.stage, None).or_else(|_| {
        let st = vael_shader::structure::structure(&ir);
        vael_shader::resource::track(&ir, &p.layout, p.stage, st.as_ref().ok())
    });
    let Ok(res) = res else {
        return plan.unknown();
    };
    let mut seen = Vec::new();
    for d in res.descriptors.iter().filter(|d| d.role == Role::Resource) {
        let Some(inst) = ir.blocks.get(d.site.0).and_then(|b| b.insts.get(d.site.1)) else {
            plan.unknown();
            continue;
        };
        seen.push(inst.machine.offset);
        let (write, _) = memory_op(inst.name());
        let leaves = d.source.leaves();
        let entries: Option<Vec<(u8, u32)>> = leaves.iter().map(|l| entry(p, &res, l)).collect();
        match entries {
            Some(all) if !all.is_empty() => all.into_iter().for_each(|e| plan.put(write, e)),
            _ => {
                if write {
                    plan.unknown_write = true;
                } else {
                    plan.unknown_read = true;
                }
            }
        }
    }
    for i in &code {
        let memory = matches!(i.encoding, Encoding::Mubuf | Encoding::Mtbuf | Encoding::Mimg)
            || (i.encoding == Encoding::Smem && i.name().is_some_and(|n| n.contains("buffer")));
        if memory && !seen.contains(&i.offset) {
            let (write, _) = memory_op(i.name().unwrap_or("store"));
            if write {
                plan.unknown_write = true;
            } else {
                plan.unknown_read = true;
            }
        }
    }
    for (_, a) in &res.scalar {
        if a.param == CODE {
            continue;
        }
        let root = p.layout.get(a.param).map(|l| l.root);
        if !matches!(root, Some(RootType::Table | RootType::ResourceHeap | RootType::SamplerHeap)) {
            plan.unknown_read = true;
        }
    }
}

pub(crate) fn of_programs(programs: Option<Vec<NativeProgram>>) -> Plan {
    let mut plan = Plan::default();
    match programs {
        Some(all) if !all.is_empty() => all.iter().for_each(|p| program(p, &mut plan)),
        _ => plan.unknown(),
    }
    plan
}

type Shader = crate::pipeline::Shader;

#[derive(Default)]
struct Book {
    plans: HashMap<usize, (Arc<Shader>, Option<Arc<Plan>>)>,
}

fn book() -> &'static RwLock<Book> {
    static BOOK: OnceLock<RwLock<Book>> = OnceLock::new();
    BOOK.get_or_init(Default::default)
}

pub(crate) fn kept(shader: &Shader) -> Option<&Plan> {
    shader.hazard_plan.get().map(|plan| &**plan)
}

pub(crate) fn keep(shader: &Shader, plan: &Arc<Plan>) -> bool {
    shader.hazard_plan.set(plan.clone()).is_ok()
}

pub(crate) fn of(shader: &Arc<Shader>) -> Option<Arc<Plan>> {
    let key = Arc::as_ptr(shader) as usize;
    if let Some((_, plan)) = book().read().unwrap_or_else(|e| e.into_inner()).plans.get(&key) {
        return plan.clone();
    }
    {
        let mut b = book().write().unwrap_or_else(|e| e.into_inner());
        if let Some((_, plan)) = b.plans.get(&key) {
            return plan.clone();
        }
        b.plans.insert(key, (shader.clone(), None));
    }
    ask(shader.clone());
    None
}

fn ask(shader: Arc<Shader>) {
    use std::sync::mpsc::{Sender, channel};
    static ASKS: OnceLock<Mutex<Sender<Arc<Shader>>>> = OnceLock::new();
    let asks = ASKS.get_or_init(|| {
        let (send, asks) = channel::<Arc<Shader>>();
        let _ = std::thread::Builder::new().name("vael-hazard".into()).spawn(move || {
            use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
            for shader in asks {
                let plan = Arc::new(of_programs(shader.programs()));
                let key = Arc::as_ptr(&shader) as usize;
                if let Some(at) = book().write().unwrap_or_else(|e| e.into_inner()).plans.get_mut(&key) {
                    at.1 = Some(plan);
                }
            }
        });
        Mutex::new(send)
    });
    let _ = asks.lock().unwrap_or_else(|e| e.into_inner()).send(shader);
}
