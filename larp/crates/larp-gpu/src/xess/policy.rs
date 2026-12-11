pub(crate) fn fits_range(render: [u32; 2], min: [u32; 2], max: [u32; 2]) -> bool {
    !render.contains(&0) && (0..2).all(|i| min[i] <= render[i] && render[i] <= max[i])
}

pub(crate) fn select_preset(
    render: [u32; 2],
    mut resolution: impl FnMut(i32) -> Option<([u32; 2], [u32; 2], [u32; 2])>,
) -> Option<(i32, [u32; 2], [u32; 2])> {
    (100..=106)
        .filter_map(|quality| {
            let (optimal, min, max) = resolution(quality)?;
            if !fits_range(render, min, max) || optimal.contains(&0) {
                return None;
            }
            let distance = (0..2)
                .map(|i| (f64::from(render[i]) / f64::from(optimal[i]) - 1.0).abs())
                .sum::<f64>();
            Some((quality, min, max, distance))
        })
        .min_by(|a, b| a.3.total_cmp(&b.3))
        .map(|(quality, min, max, _)| (quality, min, max))
}

#[derive(Default)]
pub(crate) struct FailureStreak {
    last: Option<u64>,
    count: u8,
}

impl FailureStreak {
    pub(crate) fn record(&mut self, frame: u64, succeeded: bool) -> bool {
        if succeeded {
            *self = Self::default();
            return false;
        }
        if frame == 0 || self.last != Some(frame) {
            self.count = if frame != 0 && self.last.is_some_and(|last| last.checked_add(1) != Some(frame)) {
                1
            } else {
                self.count.saturating_add(1)
            };
            self.last = Some(frame);
        }
        self.count >= 3
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persistent_refusal_not_duplicate_dispatch_triggers_recovery() {
        let mut failures = FailureStreak::default();
        assert!(!failures.record(10, false));
        assert!(!failures.record(10, false));
        assert!(!failures.record(11, false));
        assert!(failures.record(12, false));
        assert!(!failures.record(12, true));
        assert!(!failures.record(13, false));
        assert!(!failures.record(20, false));
        assert!(!failures.record(21, false));
        assert!(failures.record(22, false));
    }

    #[test]
    fn recovery_without_frame_clock_is_bounded() {
        let mut failures = FailureStreak::default();
        assert!(!failures.record(0, false));
        assert!(!failures.record(0, false));
        assert!(failures.record(0, false));
    }

    #[test]
    fn presets_use_driver_ranges() {
        let driver = |q| match q {
            101 => Some(([960, 540], [800, 450], [1100, 620])),
            102 => Some(([1120, 630], [1000, 560], [1280, 720])),
            _ => None,
        };
        assert_eq!(select_preset([960, 540], driver).unwrap().0, 101);
        assert_eq!(select_preset([1120, 630], driver).unwrap().0, 102);
        assert!(select_preset([1920, 1080], driver).is_none());
        assert!(select_preset([0, 540], driver).is_none());
    }

    #[test]
    fn ranges_require_both_axes_and_nonzero() {
        assert!(fits_range([960, 540], [800, 450], [1000, 600]));
        assert!(!fits_range([960, 700], [800, 450], [1000, 600]));
        assert!(!fits_range([0, 540], [0, 450], [1000, 600]));
    }
}
