use std::sync::atomic::Ordering::Relaxed;

use super::memwait;

const PREPARING_US: usize = 0;
const COPIES_US: usize = 1;
const TEXTURES_US: usize = 2;
const BACK_US: usize = 3;
const WORKED_US: usize = 4;
const AT_PRESENT_US: usize = 5;
const UNTRANSLATED_US: usize = 6;
const COUNTERS: usize = 7;

fn counters() -> [u64; COUNTERS] {
    let [worked, at_present, untranslated] = crate::queue::behind_frame_counts();
    [
        super::SUBMISSION_US[0].load(Relaxed),
        super::PREPARING[0].load(Relaxed),
        super::PREPARING[2].load(Relaxed),
        super::COPY_BACK[0].load(Relaxed),
        worked,
        at_present,
        untranslated,
    ]
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Frame {
    pub(crate) us: u64,
    pub(crate) index: u32,
    pub(crate) spent: [u64; COUNTERS],
    pub(crate) waits: memwait::FrameWaits,
}

pub(crate) struct Longest {
    last_present: Option<std::time::Instant>,
    last: [u64; COUNTERS],
    frames: u32,
    total_us: u64,
    worst: Frame,
}

impl Longest {
    pub(crate) fn new() -> Self {
        Longest { last_present: None, last: counters(), frames: 0, total_us: 0, worst: Frame::default() }
    }

    pub(crate) fn frame(&mut self) {
        let now = std::time::Instant::now();
        let current = counters();
        let spent = std::array::from_fn(|i| current[i].saturating_sub(self.last[i]));
        self.last = current;
        let waits = memwait::frame_take();
        let Some(before) = self.last_present.replace(now) else { return };
        let us = now.duration_since(before).as_micros() as u64;
        self.frames += 1;
        self.total_us += us;
        if us >= self.worst.us {
            self.worst = Frame { us, index: self.frames, spent, waits };
        }
    }

    pub(crate) fn line(&mut self) {
        if self.frames > 0 {
            tracing::info!("{}", text(&self.worst, self.frames, self.total_us));
        }
        if let Some(slowest) = crate::list::slowest::line() {
            tracing::info!("{slowest}");
        }
        (self.frames, self.total_us, self.worst) = (0, 0, Frame::default());
    }

    pub(crate) fn rebase(&mut self) {
        self.last = counters();
    }
}

pub(crate) fn text(worst: &Frame, frames: u32, total_us: u64) -> String {
    let ms = |us: u64| us as f64 / 1000.0;
    let s = &worst.spent;
    format!(
        "the longest frame of the last second: {:.1} ms, frame {} of {} ({:.1} ms on average); in it, roughly: preparing {:.1} ms \
         (copies {:.1}, textures {:.1}), the thread that prepares submissions worked {:.1} ms and stood {:.1} ms for lists \
         not translated yet, the title waited {:.1} ms at presents, copying back {:.1} ms; {}",
        ms(worst.us),
        worst.index,
        frames,
        ms(total_us) / f64::from(frames.max(1)),
        ms(s[PREPARING_US]),
        ms(s[COPIES_US]),
        ms(s[TEXTURES_US]),
        ms(s[WORKED_US]),
        ms(s[UNTRANSLATED_US]),
        ms(s[AT_PRESENT_US]),
        ms(s[BACK_US]),
        memwait::frame_text(&worst.waits)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_names_the_longest_frame_and_its_parts() {
        let worst = Frame {
            us: 398_500,
            index: 2,
            spent: [220_800, 56_500, 4_800, 2_600, 216_000, 10_200, 133_100],
            waits: memwait::FrameWaits { wait_us: 412_000, longest_us: 399_100, kind: memwait::UPLOAD, thread: memwait::LINE_THREAD },
        };
        assert_eq!(
            text(&worst, 3, 1_000_000),
            "the longest frame of the last second: 398.5 ms, frame 2 of 3 (333.3 ms on average); in it, roughly: preparing 220.8 ms \
             (copies 56.5, textures 4.8), the thread that prepares submissions worked 216.0 ms and stood 133.1 ms for lists \
             not translated yet, the title waited 10.2 ms at presents, copying back 2.6 ms; 412.0 ms waiting for new memory, \
             the longest 399.1 ms for upload buffers (the thread that prepares submissions)"
        );
        assert!(text(&Frame::default(), 0, 0).ends_with("; no new memory waited for"));
    }

    #[test]
    fn the_worst_of_the_frames_is_kept_and_cleared_by_the_line() {
        let mut longest = Longest::new();
        longest.frame();
        assert_eq!(longest.frames, 0);
        longest.frame();
        longest.frame();
        assert_eq!(longest.frames, 2);
        assert!(longest.worst.index >= 1);
        longest.line();
        assert_eq!((longest.frames, longest.total_us, longest.worst), (0, 0, Frame::default()));
    }
}
