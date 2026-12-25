use crate::control::Feedback;

/// Sustained jitter above 20 ms triggers the USB/congestion backoff.
pub const JITTER_BACKOFF_US: u32 = 20_000;
/// Consecutive bad feedback intervals required for jitter/RTT backoff.
pub const BACKOFF_STREAK: u8 = 2;
pub const RTT_SPIKE_FACTOR: u32 = 2;

pub struct RateController {
    floor: u32,
    ceiling: u32,
    target: u32,
    rtt_baseline: u32,
    bad_streak: u8,
}

impl RateController {
    pub fn new(floor: u32, ceiling: u32) -> Self {
        let ceiling = ceiling.max(1);
        let floor = floor.min(ceiling);
        Self {
            floor,
            ceiling,
            target: ceiling,
            rtt_baseline: 0,
            bad_streak: 0,
        }
    }

    pub fn target(&self) -> u32 {
        self.target
    }

    pub fn on_feedback(&mut self, feedback: &Feedback) -> Option<u32> {
        if feedback.rtt_us > 0 {
            self.rtt_baseline = if self.rtt_baseline == 0 {
                feedback.rtt_us
            } else {
                self.rtt_baseline.min(feedback.rtt_us)
            };
        }
        let rtt_spike = self.rtt_baseline > 0
            && feedback.rtt_us > self.rtt_baseline.saturating_mul(RTT_SPIKE_FACTOR);
        let jitter_high = feedback.jitter_us > JITTER_BACKOFF_US;
        let congested = jitter_high || rtt_spike;

        if congested {
            self.bad_streak = self.bad_streak.saturating_add(1).min(BACKOFF_STREAK);
        } else {
            self.bad_streak = 0;
        }
        let backoff = self.bad_streak >= BACKOFF_STREAK;
        if backoff {
            self.bad_streak = 0;
        }

        let raw = if feedback.loss_permille > 20 || backoff {
            self.target.saturating_mul(85) / 100
        } else if !congested && feedback.loss_permille < 5 {
            // A clean link always lets the target recover, even when a VBR
            // encoder is legitimately under-delivering on an idle scene
            // (received_kbps far below target). Requiring 90% delivery made
            // that under-delivery permanently block recovery.
            self.target.saturating_mul(105) / 100 + 1
        } else {
            self.target
        };
        let next = raw.clamp(self.floor, self.ceiling);
        let at_bound = next == self.floor || next == self.ceiling;
        if next != self.target && (at_bound || next.abs_diff(self.target) * 20 >= self.target) {
            self.target = next;
            Some(next)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feedback(loss_permille: u32, received_kbps: u32, jitter_us: u32, rtt_us: u32) -> Feedback {
        Feedback {
            rtt_us,
            loss_permille,
            jitter_us,
            decode_us: 0,
            received_kbps,
        }
    }

    #[test]
    fn loss_lowers_the_target_and_clamps_to_the_floor() {
        let mut rate = RateController::new(1000, 4000);
        assert_eq!(rate.on_feedback(&feedback(50, 3900, 0, 0)), Some(3400));
        assert_eq!(rate.on_feedback(&feedback(50, 3900, 0, 0)), Some(2890));
        for _ in 0..20 {
            rate.on_feedback(&feedback(100, 0, 0, 0));
        }
        assert_eq!(rate.target(), 1000);
    }

    #[test]
    fn a_clean_link_raises_the_target_up_to_the_ceiling() {
        let mut rate = RateController::new(1000, 4000);
        rate.on_feedback(&feedback(50, 3900, 0, 0));
        assert_eq!(rate.on_feedback(&feedback(0, 3300, 0, 0)), Some(3571));
        for _ in 0..40 {
            rate.on_feedback(&feedback(0, 4000, 0, 0));
        }
        assert_eq!(rate.target(), 4000);
    }

    #[test]
    fn idle_vbr_under_delivery_does_not_block_recovery() {
        let mut rate = RateController::new(300, 12000);
        // Loss pushes the target down.
        let lowered = rate.on_feedback(&feedback(50, 1000, 0, 800)).unwrap();
        assert!(lowered < 12000);
        // Idle encoder sends almost nothing but the link is clean: target rises.
        let raised = rate.on_feedback(&feedback(0, 100, 0, 800)).unwrap();
        assert!(raised > lowered);
        // Graphic profile floor == ceiling: no adaptation at all.
        let mut fixed = RateController::new(12000, 12000);
        assert_eq!(fixed.on_feedback(&feedback(200, 0, 50_000, 9000)), None);
        assert_eq!(fixed.target(), 12000);
    }

    #[test]
    fn small_changes_are_not_reported() {
        let mut rate = RateController::new(1000, 4000);
        assert_eq!(rate.on_feedback(&feedback(0, 0, 0, 0)), None);
        assert_eq!(rate.target(), 4000);
    }

    #[test]
    fn usb_jitter_backs_off_after_two_consecutive_intervals() {
        let mut rate = RateController::new(1000, 4000);
        // Establish an RTT baseline without congestion.
        assert_eq!(rate.on_feedback(&feedback(0, 4000, 200, 800)), None);
        assert_eq!(rate.target(), 4000);
        // First high-jitter interval suppresses growth but does not back off.
        assert_eq!(rate.on_feedback(&feedback(0, 4000, 25_000, 800)), None);
        assert_eq!(rate.target(), 4000);
        // Second consecutive high-jitter interval applies x0.85.
        assert_eq!(
            rate.on_feedback(&feedback(0, 4000, 25_000, 800)),
            Some(3400)
        );
        // A good interval clears the streak, so raising resumes.
        assert_eq!(rate.on_feedback(&feedback(0, 4000, 100, 800)), Some(3571));
        // Another two bad intervals are needed for the next backoff.
        assert_eq!(rate.on_feedback(&feedback(0, 4000, 21_000, 800)), None);
        assert_eq!(
            rate.on_feedback(&feedback(0, 4000, 21_000, 800)),
            Some(3035)
        );
        for _ in 0..20 {
            rate.on_feedback(&feedback(0, 4000, 50_000, 800));
        }
        assert_eq!(rate.target(), 1000);
    }

    #[test]
    fn rtt_spike_above_twice_the_baseline_backs_off_after_two_intervals() {
        let mut rate = RateController::new(1000, 4000);
        rate.on_feedback(&feedback(0, 4000, 100, 1000));
        rate.on_feedback(&feedback(0, 4000, 100, 900));
        assert_eq!(rate.rtt_baseline, 900);
        // 2 * 900 = 1800; one spike is tolerated.
        assert_eq!(rate.on_feedback(&feedback(0, 4000, 100, 2500)), None);
        assert_eq!(rate.target(), 4000);
        // Two consecutive spikes trigger backoff.
        assert_eq!(rate.on_feedback(&feedback(0, 4000, 100, 2500)), Some(3400));
        // Recovery clears the streak, a single spike no longer backs off.
        assert_eq!(rate.on_feedback(&feedback(0, 4000, 100, 900)), Some(3571));
        assert_eq!(rate.on_feedback(&feedback(0, 4000, 100, 2500)), None);
        assert_eq!(rate.target(), 3571);
    }

    #[test]
    fn jitter_and_loss_do_not_double_decay_in_one_interval() {
        let mut rate = RateController::new(1000, 4000);
        assert_eq!(
            rate.on_feedback(&feedback(40, 1000, 30_000, 5000)),
            Some(3400)
        );
    }
}
