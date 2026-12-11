use std::time::Duration;

const MAX_INTERVAL: Duration = Duration::from_millis(250);
const MIN_INTERVAL: Duration = Duration::from_millis(4);

#[derive(Default)]
pub(crate) struct Cadence {
    previous: Option<Duration>,
    interval: Option<Duration>,
}

impl Cadence {
    pub(crate) fn observe(&mut self, step: Duration) -> Option<Duration> {
        if step.is_zero() || step > MAX_INTERVAL {
            *self = Self::default();
            return None;
        }
        let previous = self.previous.replace(step);
        if previous.is_some_and(|last| step > (last * 2).max(last + Duration::from_millis(40))) {
            self.interval = None;
            return None;
        }
        let step = clamp_step(step);
        let interval = self.interval.map_or(step, |last| ((last + step) / 2).min(step));
        self.interval = Some(interval);
        Some(interval)
    }
}

pub(crate) fn clamp_step(step: Duration) -> Duration {
    step.clamp(MIN_INTERVAL, MAX_INTERVAL)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration { Duration::from_millis(n) }

    #[test]
    fn stable_low_fps_remains_eligible() {
        for n in [67, 83, 100, 125, 167, 200, 250] {
            let mut c = Cadence::default();
            assert_eq!(c.observe(ms(33)), Some(ms(33)));
            if n > 73 {
                assert_eq!(c.observe(ms(n)), None);
            } else {
                assert!(c.observe(ms(n)).is_some());
            }
            for _ in 0..20 {
                assert!(c.observe(ms(n)).is_some());
            }
            let pace = c.observe(ms(n)).unwrap();
            assert!(pace <= ms(n) && pace >= ms(n-1));
        }
    }

    #[test]
    fn low_fps_jitter_and_pacing() {
        let mut c = Cadence::default();
        for n in [100, 130, 85, 140, 100, 170, 90, 100] {
            let pace = c.observe(ms(n)).unwrap();
            assert!(pace <= ms(n));
            assert!(pace >= ms(85));
        }
    }

    #[test]
    fn stalls_reset_but_recover_on_real_frames() {
        let mut c = Cadence::default();
        assert_eq!(c.observe(ms(33)), Some(ms(33)));
        assert_eq!(c.observe(ms(200)), None);
        assert_eq!(c.observe(ms(33)), Some(ms(33)));
        assert_eq!(c.observe(ms(500)), None);
        assert_eq!(c.observe(ms(100)), Some(ms(100)));
        assert_eq!(c.observe(ms(1000)), None);
        assert_eq!(c.observe(ms(200)), Some(ms(200)));
        assert_eq!(c.observe(ms(251)), None);
        assert_eq!(c.observe(Duration::ZERO), None);
        assert_eq!(c.observe(ms(125)), Some(ms(125)));
    }

    #[test]
    fn timing_bounds_match_low_fps() {
        assert_eq!(clamp_step(ms(1)), ms(4));
        assert_eq!(clamp_step(ms(100)), ms(100));
        assert_eq!(clamp_step(ms(200)), ms(200));
        assert_eq!(clamp_step(ms(500)), ms(250));
    }
}
