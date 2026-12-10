#[derive(Default)]
pub(super) struct History {
    last: Option<([u32; 2], [u32; 2])>,
}

impl History {
    pub(super) fn reset(&self, render: [u32; 2], upscale: [u32; 2], requested: bool) -> bool {
        requested || self.last.is_none_or(|(old_render, old_upscale)| {
            old_upscale != upscale || old_render.into_iter().zip(render).any(|(old, new)| {
                old.abs_diff(new) as u64 * 8 > u64::from(old.max(1))
            })
        })
    }

    pub(super) fn record(&mut self, render: [u32; 2], upscale: [u32; 2], succeeded: bool) {
        self.last = succeeded.then_some((render, upscale));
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
        assert!(h.reset(a, out, false));
        h.record(a, out, true);
        assert!(!h.reset(a, out, false));
        assert!(!h.reset([976, 544], out, false));
        assert!(h.reset(b, out, false));
        assert!(h.reset(a, b, false));
        assert!(h.reset(a, out, true));
        h.record(a, out, false);
        assert!(h.reset(a, out, false));
        h.record(a, out, true);
        h.invalidate();
        assert!(h.reset(a, out, false));
    }
}
