/// Accumulates reproduced media time. Source changes and discontinuities only reset the sample.
#[derive(Default, Clone)]
pub struct ViewingMeter {
    playback: Option<i64>,
    total: f64,
    sample: Option<(i64, f64)>,
}

impl ViewingMeter {
    pub fn observe(&mut self, playback: Option<i64>, now_ms: i64, position: f64, rate: f64, running: bool) {
        if self.playback != playback {
            self.playback = playback;
            self.total = 0.0;
            self.sample = None;
        }
        if !running || !position.is_finite() || !rate.is_finite() {
            self.sample = None;
            return;
        }
        if let Some((previous_ms, previous_position)) = self.sample {
            let elapsed = (now_ms - previous_ms) as f64 / 1000.0;
            let advanced = position - previous_position;
            let expected = elapsed * rate.clamp(0.25, 4.0);
            if elapsed > 0.0 && elapsed <= 5.0 && advanced > 0.0 && advanced <= expected + 0.5 {
                self.total += advanced.min(expected);
            }
        }
        self.sample = Some((now_ms, position));
    }

    pub fn total(&self, playback: Option<i64>) -> f64 {
        if self.playback == playback {
            self.total
        } else {
            0.0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_speed_and_repeated_playback_but_excludes_pause_and_seeks() {
        let mut meter = ViewingMeter::default();
        meter.observe(Some(1), 0, 0.0, 2.0, true);
        meter.observe(Some(1), 1000, 2.0, 2.0, true);
        assert_eq!(meter.total(Some(1)), 2.0);
        meter.observe(Some(1), 1000, 2.0, 2.0, false);
        meter.observe(Some(1), 7_200_000, 2.0, 2.0, true);
        assert_eq!(meter.total(Some(1)), 2.0);
        meter.observe(Some(1), 7_201_000, 4000.0, 2.0, true);
        assert_eq!(meter.total(Some(1)), 2.0);
        meter.observe(Some(1), 7_202_000, 4002.0, 2.0, true);
        meter.observe(Some(1), 7_203_000, 0.0, 2.0, true);
        meter.observe(Some(1), 7_204_000, 2.0, 2.0, true);
        assert_eq!(meter.total(Some(1)), 6.0);
        meter.observe(Some(2), 7_205_000, 0.0, 1.0, true);
        assert_eq!(meter.total(Some(2)), 0.0);
    }
}
