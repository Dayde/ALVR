use std::{collections::VecDeque, time::Duration};

const HISTORY_FRAMES: usize = 45;
const LOW_SLACK_PERCENTILE: f32 = 0.25;
const CORRECTION_PER_FRAME: f32 = 0.01;
const MAX_STEP_S: f32 = 20e-6;
const LOCKED_ERROR_S: f32 = 0.0005;
const PAUSE_AFTER_FAILED_SEARCH: Duration = Duration::from_secs(30);

/// Aligns the streamer's virtual vsync with the headset's
#[derive(Default)]
pub struct PhaseLock {
    slack_history_s: VecDeque<f32>,
    travel_since_locked_s: f32,
    paused_samples: u32,
}

impl PhaseLock {
    /// `slack` is the time between the end of the decoding of a frame and the vsync it was
    /// submitted for. Returns how many seconds later the next vsyncs should be.
    pub fn submit_sample(
        &mut self,
        slack: Duration,
        target: Duration,
        frame_interval: Duration,
    ) -> f32 {
        if self.paused_samples > 0 {
            self.paused_samples -= 1;
            return 0.0;
        }

        if self.slack_history_s.len() >= HISTORY_FRAMES {
            self.slack_history_s.pop_front();
        }
        self.slack_history_s.push_back(slack.as_secs_f32());

        if self.slack_history_s.len() < HISTORY_FRAMES {
            return 0.0;
        }

        let mut sorted = self.slack_history_s.iter().copied().collect::<Vec<_>>();
        sorted.sort_by(f32::total_cmp);
        let low_slack_s = sorted[(HISTORY_FRAMES as f32 * LOW_SLACK_PERCENTILE) as usize];

        let interval_s = frame_interval.as_secs_f32();
        let error_s = low_slack_s - target.as_secs_f32();
        let shortest_error_s = error_s - (error_s / interval_s).round() * interval_s;

        let step_s = (shortest_error_s * CORRECTION_PER_FRAME).clamp(-MAX_STEP_S, MAX_STEP_S);

        self.travel_since_locked_s = if shortest_error_s.abs() < LOCKED_ERROR_S {
            0.0
        } else {
            self.travel_since_locked_s + step_s
        };
        let tried_every_phase = self.travel_since_locked_s.abs() > interval_s;
        if tried_every_phase {
            self.reset();
            self.paused_samples = (PAUSE_AFTER_FAILED_SEARCH.as_secs_f32() / interval_s) as u32;
        }

        step_s
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERVAL_S: f64 = 1.0 / 90.0;
    const INTERVAL: Duration = Duration::from_nanos(11_111_111);
    const FEEDBACK_DELAY_FRAMES: usize = 6;
    const CLIENT_CUTOFF_S: f64 = 0.0087;
    const RUNTIME_CUTOFF_S: f64 = 0.0132;
    const TARGET_S: f64 = 0.0145;

    fn simulate_slacks(
        initial_phase_s: f64,
        client_drift: f64,
        jitter_s: f64,
        frames: usize,
    ) -> Vec<f64> {
        let mut lock = PhaseLock::default();
        let mut in_flight = VecDeque::new();
        let mut slacks = vec![];
        let mut phase_s = initial_phase_s;
        let mut random = 12345_u64;

        for i in 0..frames {
            random = random
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let noise = (random >> 33) as f64 / (1_u64 << 31) as f64 - 0.5;

            let decoded_s = phase_s + i as f64 * client_drift * INTERVAL_S + 2.0 * noise * jitter_s;
            let slack_s = CLIENT_CUTOFF_S + (-decoded_s).rem_euclid(INTERVAL_S);
            slacks.push(slack_s);

            in_flight.push_back(slack_s);
            if in_flight.len() > FEEDBACK_DELAY_FRAMES {
                let sample = Duration::from_secs_f64(in_flight.pop_front().unwrap());
                phase_s +=
                    lock.submit_sample(sample, Duration::from_secs_f64(TARGET_S), INTERVAL) as f64;
            }
        }

        slacks
    }

    fn assert_locked(slacks: &[f64], jitter_s: f64) {
        let settled = &slacks[slacks.len() - 1000..];
        let mean = settled.iter().sum::<f64>() / settled.len() as f64;
        let missed = settled.iter().filter(|s| **s < RUNTIME_CUTOFF_S).count();

        assert!(mean < TARGET_S + jitter_s + 0.0005, "mean {mean}");
        assert!(missed <= 10, "{missed} frames missed their vsync");
    }

    #[test]
    fn locks_from_any_phase() {
        for step in 0..20 {
            let phase = step as f64 / 20.0 * INTERVAL_S;
            assert_locked(&simulate_slacks(phase, 0.0, 0.0005, 4000), 0.0005);
        }
    }

    #[test]
    fn follows_clock_drift() {
        let more_than_quartz_drift = 1e-4;
        for drift in [-more_than_quartz_drift, more_than_quartz_drift] {
            assert_locked(&simulate_slacks(0.004, drift, 0.0005, 8000), 0.0005);
        }
    }

    #[test]
    fn is_stable_with_jitter() {
        assert_locked(&simulate_slacks(0.007, 2e-5, 0.0015, 8000), 0.0015);
    }

    #[test]
    fn waits_for_enough_samples() {
        let sample = Duration::from_millis(18);
        let target = Duration::from_millis(14);
        let mut lock = PhaseLock::default();
        for _ in 0..HISTORY_FRAMES - 1 {
            assert_eq!(lock.submit_sample(sample, target, INTERVAL), 0.0);
        }
        assert!(lock.submit_sample(sample, target, INTERVAL) > 0.0);

        lock.reset();
        assert_eq!(lock.submit_sample(sample, target, INTERVAL), 0.0);
    }

    #[test]
    fn ignores_late_frames() {
        let mut lock = PhaseLock::default();
        for i in 0..1000 {
            let slack = if i % 6 == 0 { 0.0100 } else { TARGET_S };
            let slack = Duration::from_secs_f64(slack);
            let step = lock.submit_sample(slack, Duration::from_secs_f64(TARGET_S), INTERVAL);
            assert!(step.abs() < 1e-6, "{step}");
        }
    }

    #[test]
    fn stops_when_the_target_cannot_be_met() {
        let mut lock = PhaseLock::default();
        let travel = (0..3600)
            .map(|_| {
                lock.submit_sample(
                    Duration::from_millis(12),
                    Duration::from_millis(15),
                    Duration::from_nanos(8_333_333),
                )
            })
            .sum::<f32>();
        assert!(travel.abs() < 0.0085, "{travel}");
    }
}
