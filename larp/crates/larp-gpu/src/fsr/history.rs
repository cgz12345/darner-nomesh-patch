#[derive(Default)]
pub(super) struct History {
    last: Option<([u32; 2], [u32; 2], u64)>,
}

impl History {
    pub(super) fn reset(&self, render: [u32; 2], upscale: [u32; 2], frame: u64, requested: bool) -> bool {
        requested || self.last.is_none_or(|(old_render, old_upscale, old_frame)| {
            let gap = frame != 0 && old_frame != 0 && (frame < old_frame || frame - old_frame > 1);
            gap || old_upscale != upscale || old_render.into_iter().zip(render).any(|(old, new)| {
                old.abs_diff(new) as u64 * 8 > u64::from(old.max(1))
            })
        })
    }

    pub(super) fn record(&mut self, render: [u32; 2], upscale: [u32; 2], frame: u64, succeeded: bool) {
        self.last = succeeded.then_some((render, upscale, frame));
    }

    pub(super) fn invalidate(&mut self) {
        self.last = None;
    }
}

#[cfg(test)]
mod tests {
    use super::History;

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
