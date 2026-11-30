use std::sync::atomic::Ordering;

use super::{List, Part, ValueWait, fresh_list};
use crate::draw::form::{COUNTS, REFUSED, Region};
use crate::host::HostList;
use crate::object::This;

pub(super) struct Open {
    region: Region,
    next: HostList,
    waits: Vec<ValueWait>,
}

unsafe impl Send for Open {}

fn list_of<'a>(this: This) -> Option<&'a mut List> {
    if this.is_null() {
        return None;
    }
    Some(unsafe { &mut *this.cast_mut().cast::<List>() })
}

pub(super) fn shut(this: This) {
    let Some(list) = list_of(this) else {
        return;
    };
    shut_list(list);
}

fn shut_list(list: &mut List) {
    let Some(Open { mut region, next, waits }) = list.form.take() else {
        return;
    };
    let Some(draws) = list.host.replace(next) else {
        return;
    };
    region.close(&draws);
    let Region { pre, after, .. } = region;
    pre.close();
    draws.close();
    after.close();
    list.earlier.push(Part { waits, host: pre });
    list.earlier.push(Part { waits: Vec::new(), host: draws });
    list.earlier.push(Part { waits: Vec::new(), host: after });
    list.form_replay.store(true, Ordering::Relaxed);
}

pub(super) fn drop_open(list: &mut List) {
    list.form = None;
    list.form_replay.store(false, Ordering::Relaxed);
}

pub(super) fn execute(this: This, (kind, max): (u32, u32), address: u64, counted: bool) -> bool {
    let Some(list) = list_of(this) else {
        return false;
    };
    if list.host.is_none() || !crate::pipeline::host::mesh_forms_on() || !crate::queue::keeps_parts() {
        return false;
    }
    let ready = {
        let mut s = list.state.lock().unwrap_or_else(|e| e.into_inner());
        if list.form_replay.swap(false, Ordering::Relaxed)
            && let Some(h) = list.host.as_ref()
        {
            s.replay(h);
        }
        s.form_ready((kind, max), counted, address)
    };
    let Some(ready) = ready else {
        shut_list(list);
        return false;
    };
    for _ in 0..2 {
        if list.form.is_none() && !open(list, &ready) {
            return false;
        }
        let List { host, state, form, .. } = &mut *list;
        let (Some(draws), Some(o)) = (host.as_ref(), form.as_mut()) else {
            return false;
        };
        let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
        if s.form_draw(draws, &mut o.region, &ready).is_some() {
            draws.recorded_work();
            o.region.pre.recorded_work();
            return true;
        }
        drop(s);
        shut_list(list);
        if list.form_replay.swap(false, Ordering::Relaxed)
            && let Some(h) = list.host.as_ref()
        {
            list.state.lock().unwrap_or_else(|e| e.into_inner()).replay(h);
        }
    }
    false
}

fn open(list: &mut List, ready: &crate::draw::form::Ready) -> bool {
    let (Some(pre), Some(after), Some(next)) = (fresh_list(), fresh_list(), fresh_list()) else {
        COUNTS[REFUSED].fetch_add(1, Ordering::Relaxed);
        return false;
    };
    let Some(current) = list.host.as_ref() else {
        return false;
    };
    current.flush_indirect();
    let waits = if current.untouched() {
        std::mem::take(&mut list.gate)
    } else {
        let Some(fresh) = fresh_list() else {
            COUNTS[REFUSED].fetch_add(1, Ordering::Relaxed);
            return false;
        };
        current.close();
        if let Some(done) = list.host.replace(fresh) {
            let waits = std::mem::take(&mut list.gate);
            list.earlier.push(Part { waits, host: done });
        }
        if let Some(host) = list.host.as_ref() {
            list.state.lock().unwrap_or_else(|e| e.into_inner()).replay(host);
        }
        Vec::new()
    };
    let Some(draws) = list.host.as_ref() else {
        return false;
    };
    let made = list.state.lock().unwrap_or_else(|e| e.into_inner()).form_open(draws, pre, after, ready);
    match made {
        Some(region) => {
            list.form = Some(Open { region, next, waits });
            true
        }
        None => {
            list.gate = waits;
            COUNTS[REFUSED].fetch_add(1, Ordering::Relaxed);
            false
        }
    }
}

pub(super) fn replay_due(list: &List, s: &mut crate::draw::State, host: &HostList) {
    if list.form_replay.swap(false, Ordering::Relaxed) {
        s.replay(host);
    }
}
