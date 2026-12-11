pub(crate) fn valid_dispatch(
    render: [u32; 2], upscale: [u32; 2], max_render: [u32; 2], max_upscale: [u32; 2],
    jitter: [f32; 2], scale: [f32; 2],
) -> bool {
    let fits = |size: [u32; 2], limit: [u32; 2]| {
        !size.contains(&0) && size.into_iter().zip(limit).all(|(n, max)| n <= max)
    };
    fits(render, max_render) && (upscale == [0, 0] || fits(upscale, max_upscale))
        && jitter.into_iter().chain(scale).all(f32::is_finite)
}

pub(crate) fn frame_time(ms: f32) -> (f32, bool) {
    if !ms.is_finite() || ms <= 0.0 {
        (33.333, true)
    } else {
        (ms.min(250.0), ms > 250.0)
    }
}

#[derive(Default)]
pub(crate) struct History {
    last: Option<([u32; 2], [u32; 2], u64)>,
    epoch: Option<u64>,
}

impl History {
    pub(crate) fn begin_epoch(&mut self, epoch: u64) {
        if self.epoch != Some(epoch) {
            self.invalidate();
            self.epoch = Some(epoch);
        }
    }

    pub(crate) fn reset(&self, render: [u32; 2], upscale: [u32; 2], frame: u64, requested: bool) -> bool {
        requested || self.last.is_none_or(|(old_render, old_upscale, old_frame)| {
            let gap = frame != 0 && old_frame != 0 && (frame < old_frame || frame - old_frame > 1);
            gap || old_upscale != upscale || old_render.into_iter().zip(render).any(|(old, new)| {
                old.abs_diff(new) as u64 * 8 > u64::from(old.max(1))
            })
        })
    }

    pub(crate) fn record(&mut self, render: [u32; 2], upscale: [u32; 2], frame: u64, succeeded: bool) {
        self.last = succeeded.then_some((render, upscale, frame));
    }

    pub(crate) fn invalidate(&mut self) {
        self.last = None;
    }
}

#[cfg(test)]
mod tests {
    use super::{History, frame_time, valid_dispatch};

    #[test]
    fn invalid_upscale_dispatch_never_reaches_runtime() {
        let render = [960, 540];
        let output = [1920, 1080];
        let check = |r, o, j, v| valid_dispatch(r, o, [1280, 720], output, j, v);
        assert!(check(render, output, [0.0; 2], [960.0, 540.0]));
        assert!(check(render, [0, 0], [0.0; 2], [1.0; 2]));
        assert!(!check([0, 540], output, [0.0; 2], [1.0; 2]));
        assert!(!check([1281, 720], output, [0.0; 2], [1.0; 2]));
        assert!(!check(render, [1920, 1081], [0.0; 2], [1.0; 2]));
        assert!(!check(render, [0, 1080], [0.0; 2], [1.0; 2]));
        assert!(!check(render, output, [f32::NAN, 0.0], [1.0; 2]));
        assert!(!check(render, output, [0.0; 2], [1.0, f32::INFINITY]));
    }

    #[test]
    fn frame_reset_epoch_and_invalid_frame_times_restart_history() {
        let mut h = History::default();
        let a = [960, 540];
        let b = [1920, 1080];
        h.begin_epoch(1);
        h.record(a, b, 10, true);
        h.begin_epoch(1);
        assert!(!h.reset(a, b, 11, false));
        h.begin_epoch(2);
        assert!(h.reset(a, b, 11, false));
        assert_eq!(frame_time(60.0), (60.0, false));
        assert_eq!(frame_time(500.0), (250.0, true));
        assert_eq!(frame_time(f32::NAN), (33.333, true));
        assert_eq!(frame_time(0.0), (33.333, true));
    }

    #[test]
    fn temporal_history_resets_after_gaps_or_resolution_changes() {
        let mut h = History::default();
        let a = [960, 540];
        let b = [1280, 720];
        let out = [1920, 1080];
        assert!(h.reset(a, out, 10, false));
        h.record(a, out, 10, true);
        assert!(!h.reset(a, out, 10, false));
        assert!(!h.reset(a, out, 11, false));
        assert!(h.reset(a, out, 12, false));
        assert!(h.reset(a, out, 9, false));
        assert!(!h.reset(a, out, 0, false));
        assert!(!h.reset([976, 544], out, 11, false));
        assert!(h.reset(b, out, 11, false));
        assert!(h.reset(a, b, 11, false));
        assert!(h.reset(a, out, 11, true));
        h.record(a, out, 11, false);
        assert!(h.reset(a, out, 10, false));
        h.record(a, out, 10, true);
        h.invalidate();
        assert!(h.reset(a, out, 10, false));
    }
}
