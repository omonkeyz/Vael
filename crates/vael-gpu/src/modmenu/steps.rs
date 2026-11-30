use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard};

use super::calls::{self, Arg};
use super::natives;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Step {
    pub(crate) native: &'static str,
    pub(crate) args: [u64; 8],
    pub(crate) until: Option<u32>,
}

pub(crate) fn step(native: &'static str, args: &[Arg], until: Option<u32>, spot: Option<[f32; 3]>, value: &dyn Fn(&str) -> Option<u64>) -> Option<Step> {
    Some(Step { native, args: calls::words(args, spot, value)?, until })
}

struct Plan {
    label: String,
    steps: VecDeque<Step>,
    polls: u32,
    busy: bool,
}

static PLAN: Mutex<Option<Plan>> = Mutex::new(None);

fn slot() -> MutexGuard<'static, Option<Plan>> {
    PLAN.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn ready_with(steps: &[Step], resolve: &dyn Fn(&str) -> Option<usize>) -> bool {
    steps.iter().all(|s| resolve(s.native).is_some())
}

pub(crate) fn ready(steps: &[Step]) -> bool {
    ready_with(steps, &natives::address)
}

pub(crate) fn start_with(label: String, steps: Vec<Step>, resolve: &dyn Fn(&str) -> Option<usize>) -> bool {
    if steps.is_empty() || calls::safe_thread().is_none() || !ready_with(&steps, resolve) {
        return false;
    }
    let mut plan = slot();
    if plan.is_some() {
        return false;
    }
    *plan = Some(Plan { label, steps: steps.into(), polls: 0, busy: false });
    true
}

pub(crate) fn start(label: String, steps: Vec<Step>) -> bool {
    start_with(label, steps, &natives::address)
}

#[cfg(test)]
pub(crate) fn running() -> bool {
    slot().is_some()
}

fn next(resolve: &dyn Fn(&str) -> Option<usize>) -> Option<(usize, Step)> {
    let mut plan = slot();
    let current = plan.as_mut()?;
    if current.busy {
        return None;
    }
    let Some(step) = current.steps.front().copied() else {
        *plan = None;
        return None;
    };
    let Some(at) = resolve(step.native) else {
        tracing::warn!(native = step.native, plan = %current.label, "mod menu: native not found, plan stopped");
        *plan = None;
        return None;
    };
    current.busy = true;
    Some((at, step))
}

fn settle(step: Step, ret: u64) {
    let mut plan = slot();
    let Some(current) = plan.as_mut() else { return };
    current.busy = false;
    let finished = match step.until {
        Some(limit) if ret as u8 == 0 => {
            current.polls += 1;
            let gave_up = current.polls >= limit;
            if gave_up {
                tracing::warn!(plan = %current.label, "mod menu: wait timed out, plan stopped");
            }
            gave_up
        }
        _ => {
            current.steps.pop_front();
            current.polls = 0;
            current.steps.is_empty()
        }
    };
    if finished {
        *plan = None;
    }
}

pub(crate) fn advance_with(thread: u32, resolve: &dyn Fn(&str) -> Option<usize>, run: &mut dyn FnMut(usize, &[u64; 8]) -> u64) -> usize {
    if calls::safe_thread() != Some(thread) {
        return 0;
    }
    let Some((at, step)) = next(resolve) else { return 0 };
    let ret = run(at, &step.args);
    settle(step, ret);
    1
}

pub(crate) fn advance(thread: u32, run: &mut dyn FnMut(usize, &[u64; 8]) -> u64) -> usize {
    advance_with(thread, &natives::address, run)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step_of(native: &'static str, until: Option<u32>) -> Step {
        Step { native, args: [0; 8], until }
    }

    fn all(name: &str) -> Option<usize> {
        Some(name.len())
    }

    fn none(_: &str) -> Option<usize> {
        None
    }

    #[test]
    fn a_plan_with_a_missing_native_never_starts() {
        let _alone = calls::alone();
        calls::set_safe_thread(91);
        assert!(!start_with("spawn".into(), vec![step_of("CREATE_VEHICLE", None)], &none));
        assert!(!start_with("empty".into(), Vec::new(), &all));
        assert!(!running());
        calls::set_safe_thread(0);
        assert!(!start_with("no thread".into(), vec![step_of("CREATE_VEHICLE", None)], &all));
        assert!(!running());
    }

    #[test]
    fn a_wait_holds_until_yes_or_gives_up_and_a_plan_runs_in_order() {
        let _alone = calls::alone();
        calls::set_safe_thread(91);
        let mut made = Vec::new();
        assert!(start_with("spawn".into(), vec![step_of("HAS_MODEL_LOADED", Some(3)), step_of("CREATE_VEHICLE", None)], &all));
        let mut answers = vec![0u64, 0, 1, 0].into_iter();
        for _ in 0..6 {
            advance_with(91, &all, &mut |at, _| {
                made.push(at);
                answers.next().unwrap_or(0)
            });
        }
        assert_eq!(made, vec![16, 16, 16, 14]);
        assert!(!running());
        assert!(start_with("spawn".into(), vec![step_of("HAS_MODEL_LOADED", Some(2)), step_of("CREATE_VEHICLE", None)], &all));
        let mut gave_up = Vec::new();
        for _ in 0..4 {
            advance_with(91, &all, &mut |at, _| {
                gave_up.push(at);
                0
            });
        }
        assert_eq!(gave_up, vec![16, 16]);
        assert!(!running());
        calls::set_safe_thread(0);
    }

    #[test]
    fn the_queue_takes_one_plan_runs_one_step_a_turn_and_only_on_the_games_thread() {
        let _alone = calls::alone();
        calls::set_safe_thread(91);
        let plan = || vec![step_of("REQUEST_MODEL", None), step_of("SET_PLAYER_MODEL", None), step_of("SET_MODEL_AS_NO_LONGER_NEEDED", None)];
        assert!(start_with("model".into(), plan(), &all));
        assert!(!start_with("second".into(), plan(), &all));
        let mut made = Vec::new();
        assert_eq!(advance_with(5, &all, &mut |at, _| { made.push(at); 0 }), 0);
        assert!(made.is_empty());
        assert_eq!(advance_with(91, &all, &mut |at, _| { made.push(at); 0 }), 1);
        assert_eq!(made, vec![13]);
        let mut inner = 0;
        assert_eq!(
            advance_with(91, &all, &mut |at, _| {
                made.push(at);
                inner = advance_with(91, &all, &mut |_, _| 7);
                0
            }),
            1
        );
        assert_eq!(inner, 0);
        assert_eq!(made, vec![13, 16]);
        assert_eq!(advance_with(91, &none, &mut |at, _| { made.push(at); 0 }), 0);
        assert_eq!(made, vec![13, 16]);
        assert!(!running());
        assert!(start_with("model".into(), plan(), &all));
        for _ in 0..5 {
            advance_with(91, &all, &mut |at, _| { made.push(at); 0 });
        }
        assert_eq!(made, vec![13, 16, 13, 16, 29]);
        assert!(!running());
        calls::set_safe_thread(0);
    }

    #[test]
    fn a_step_needs_every_value_it_names() {
        let known = |name: &str| (name == "model.spawn.0").then_some(0xB779_A091u64);
        let model = Arg::Value("model.spawn.0".into());
        let s = step("CREATE_VEHICLE", &[model, Arg::Pos(0, 4.0), Arg::Int(1)], None, Some([10.0, 20.0, 30.0]), &known).unwrap();
        assert_eq!(s.args[0], 0xB779_A091);
        assert_eq!(f32::from_bits(s.args[1] as u32), 14.0);
        assert_eq!(s.args[2], 1);
        assert!(step("CREATE_VEHICLE", &[Arg::Value("model.spawn.1".into())], None, None, &known).is_none());
        assert!(step("CREATE_VEHICLE", &[Arg::Pos(0, 4.0)], None, None, &known).is_none());
    }
}
