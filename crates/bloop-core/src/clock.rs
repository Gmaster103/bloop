//! Frame clock: a variable-rate stream with an optional rate cap, and a
//! measurable definition of a dropped frame.
//!
//! The anti-goal is a clip that silently loses time. Capture is variable-rate,
//! so frames arrive when they arrive; [`FrameClock`] decides which of them reach
//! the encoder, records why the others did not, and turns a suspend/resume or
//! lock/unlock gap into a defined event instead of a corrupt clip.

/// A gap longer than this between successive frames is a suspend, not a slow
/// frame: the machine slept, the session was locked, or the process was starved.
pub const SUSPEND_THRESHOLD_NS: i64 = 5_000_000_000;

/// Running totals for one recording. Every frame offered to a [`FrameClock`]
/// lands in exactly one of `delivered`, `dropped_cap` or `dropped_stall`, and in
/// `captured`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counters {
    /// Frames offered to the clock.
    pub captured: u64,
    /// Frames handed on for encoding.
    pub delivered: u64,
    /// Frames dropped for arriving faster than the rate cap allows.
    pub dropped_cap: u64,
    /// Frames dropped for following a suspend-sized gap.
    pub dropped_stall: u64,
}

/// What a [`FrameClock`] decided about one frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Hand the frame on for encoding.
    Deliver,
    /// Drop the frame: it arrived too soon after the last delivered one.
    DropForCap,
    /// Drop the frame and start a new session: the gap was a suspend.
    SuspendDetected,
}

/// Phase-accumulating frame rate pacer.
///
/// Instead of comparing `pts - last_pts < period` (which drops 60 Hz frames on
/// sub-millisecond DWM jitter and locks 144 Hz @ 60 cap to 48 fps), this tracks
/// the next due presentation timestamp on a fixed grid with a small jitter
/// tolerance (`period / 8`).
#[derive(Debug, Clone)]
pub struct FramePacer {
    period_ns: Option<i64>,
    tolerance_ns: i64,
    next_due_ns: Option<i64>,
}

impl FramePacer {
    /// Build a pacer for `cap_fps` (`None` or `Some(0)` means uncapped).
    pub fn new(cap_fps: Option<u32>) -> Self {
        let period_ns = cap_fps
            .filter(|fps| *fps > 0)
            .map(|fps| 1_000_000_000 / i64::from(fps));
        let tolerance_ns = period_ns.map_or(0, |p| p / 8);
        Self {
            period_ns,
            tolerance_ns,
            next_due_ns: None,
        }
    }

    /// Return `true` if a frame at `pts_ns` should be delivered.
    pub fn allow(&mut self, pts_ns: i64) -> bool {
        let Some(period_ns) = self.period_ns else {
            return true;
        };
        let Some(next_due) = self.next_due_ns else {
            self.next_due_ns = Some(pts_ns + period_ns);
            return true;
        };
        if pts_ns + self.tolerance_ns < next_due {
            return false;
        }
        // If we are resuming after a pause/static desktop (>= 1 full period late),
        // re-anchor from `pts_ns` so we never burst-deliver stale catch-up frames.
        if pts_ns >= next_due + period_ns {
            self.next_due_ns = Some(pts_ns + period_ns);
        } else {
            self.next_due_ns = Some(next_due + period_ns);
        }
        true
    }

    /// Forget the phase anchor so the next frame starts fresh.
    pub fn reset(&mut self) {
        self.next_due_ns = None;
    }
}

/// A variable-rate frame clock with an optional rate cap and suspend detection.
///
/// Timestamps are capture timestamps in nanoseconds. The first frame of a
/// session always delivers, because there is no earlier frame to compare with.
#[derive(Debug, Clone)]
pub struct FrameClock {
    /// Phase-accumulating rate cap.
    pacer: FramePacer,
    /// Timestamp of the most recent frame observed, whatever its verdict.
    last_pts: Option<i64>,
    counters: Counters,
}

impl FrameClock {
    /// A clock that delivers at most `cap_fps` frames per second, or an uncapped
    /// clock when given `None`. A cap of `Some(0)` allows no rate at all and is
    /// treated as uncapped.
    pub fn new(cap_fps: Option<u32>) -> Self {
        Self {
            pacer: FramePacer::new(cap_fps),
            last_pts: None,
            counters: Counters::default(),
        }
    }

    /// Decide what happens to the frame captured at `pts_ns`.
    ///
    /// A suspend-sized gap is checked before the cap, so a frame that is both
    /// late and above the rate counts as `dropped_stall` only.
    pub fn on_frame(&mut self, pts_ns: i64) -> Verdict {
        self.counters.captured += 1;

        let suspended = self
            .last_pts
            .is_some_and(|last| pts_ns - last > SUSPEND_THRESHOLD_NS);
        if suspended {
            self.counters.dropped_stall += 1;
            self.reset_session();
            return Verdict::SuspendDetected;
        }
        self.last_pts = Some(pts_ns);

        if !self.pacer.allow(pts_ns) {
            self.counters.dropped_cap += 1;
            return Verdict::DropForCap;
        }

        self.counters.delivered += 1;
        Verdict::Deliver
    }

    /// The counters accumulated since construction.
    pub fn counters(&self) -> Counters {
        self.counters
    }

    /// Forget the timestamps of the previous session, so the next frame starts a
    /// new one. Counters are kept: they describe the whole recording.
    pub fn reset_session(&mut self) {
        self.last_pts = None;
        self.pacer.reset();
    }

    /// Fold frames dropped by a source's pre-conversion rate gate into the
    /// session totals so `captured == delivered + dropped_cap + dropped_stall`.
    pub fn record_external_cap_drops(&mut self, count: u64) {
        self.counters.captured += count;
        self.counters.dropped_cap += count;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_frame_always_delivers() {
        let mut clock = FrameClock::new(Some(60));

        assert_eq!(clock.on_frame(0), Verdict::Deliver);

        let counters = clock.counters();
        assert_eq!(counters.captured, 1);
        assert_eq!(counters.delivered, 1);
    }

    #[test]
    fn cap_drops_frames_above_the_rate() {
        // A 60 fps cap needs 16_666_666 ns between delivered frames, so a
        // stream spaced 16_700_000 ns apart is legal and delivers in full.
        let mut clock = FrameClock::new(Some(60));
        for pts_ns in [0, 16_700_000, 33_400_000] {
            assert_eq!(clock.on_frame(pts_ns), Verdict::Deliver);
        }

        // 1 ms after the last delivered frame is far above 60 fps.
        assert_eq!(clock.on_frame(34_400_000), Verdict::DropForCap);
        assert_eq!(clock.counters().dropped_cap, 1);
    }

    #[test]
    fn counters_conserve_frames() {
        let mut clock = FrameClock::new(Some(60));
        clock.on_frame(0); // Deliver
        clock.on_frame(1_000_000); // DropForCap
        clock.on_frame(16_700_000); // Deliver
        clock.on_frame(20_000_000); // DropForCap
        clock.on_frame(60_000_000); // Deliver
        clock.on_frame(70_000_000_000); // SuspendDetected
        clock.on_frame(70_016_700_000); // Deliver, first frame after the reset
        clock.on_frame(70_017_000_000); // DropForCap

        let counters = clock.counters();
        assert_eq!(counters.captured, 8);
        assert_eq!(counters.delivered, 4);
        assert_eq!(counters.dropped_cap, 3);
        assert_eq!(counters.dropped_stall, 1);
        assert_eq!(
            counters.captured,
            counters.delivered + counters.dropped_cap + counters.dropped_stall
        );
    }

    #[test]
    fn a_long_gap_is_a_suspend_not_a_drop() {
        let mut clock = FrameClock::new(Some(60));
        assert_eq!(clock.on_frame(0), Verdict::Deliver);
        assert_eq!(clock.on_frame(6_000_000_000), Verdict::SuspendDetected);

        let counters = clock.counters();
        assert_eq!(counters.dropped_stall, 1);
        assert_eq!(counters.dropped_cap, 0);

        // The reset only clears the timestamp memory; counters survive, and the
        // next frame is the first of the new session.
        assert_eq!(clock.on_frame(6_001_000_000), Verdict::Deliver);
        let counters = clock.counters();
        assert_eq!(counters.captured, 3);
        assert_eq!(counters.delivered, 2);
        assert_eq!(counters.dropped_stall, 1);
    }

    #[test]
    fn no_cap_delivers_everything() {
        let mut clock = FrameClock::new(None);
        for frame in 0..1_000 {
            assert_eq!(
                clock.on_frame(i64::from(frame) * 1_000_000),
                Verdict::Deliver
            );
        }

        let counters = clock.counters();
        assert_eq!(counters.captured, 1_000);
        assert_eq!(counters.delivered, 1_000);
    }

    #[test]
    fn external_cap_drops_conserve_frames() {
        let mut clock = FrameClock::new(Some(60));
        assert_eq!(clock.on_frame(0), Verdict::Deliver);
        clock.record_external_cap_drops(3);

        let counters = clock.counters();
        assert_eq!(counters.captured, 4);
        assert_eq!(counters.delivered, 1);
        assert_eq!(counters.dropped_cap, 3);
        assert_eq!(
            counters.captured,
            counters.delivered + counters.dropped_cap + counters.dropped_stall
        );
    }

    #[test]
    fn pacer_60hz_with_jitter_delivers_all_frames() {
        let mut pacer = FramePacer::new(Some(60));
        let period = 1_000_000_000_i64 / 60;
        let jitters = [0_i64, -500_000, 400_000, -300_000, 500_000, -450_000];
        let mut delivered = 0;
        for i in 0..120_i64 {
            let pts = i * period + jitters[(i as usize) % jitters.len()];
            if pacer.allow(pts) {
                delivered += 1;
            }
        }
        assert_eq!(delivered, 120);
    }

    #[test]
    fn pacer_120hz_capped_at_60_delivers_evenly() {
        let mut pacer = FramePacer::new(Some(60));
        let step_120 = 1_000_000_000_i64 / 120;
        let jitters = [0_i64, 250_000, -250_000, 150_000];
        let mut indices = Vec::new();
        for i in 0..12_i64 {
            let pts = i * step_120 + jitters[(i as usize) % jitters.len()];
            if pacer.allow(pts) {
                indices.push(i);
            }
        }
        assert_eq!(indices, vec![0, 2, 4, 6, 8, 10]);
    }

    #[test]
    fn pacer_144hz_capped_at_60_delivers_60fps() {
        let mut pacer = FramePacer::new(Some(60));
        let step_144 = 1_000_000_000_i64 / 144;
        let mut delivered = 0;
        for i in 0..144_i64 {
            if pacer.allow(i * step_144) {
                delivered += 1;
            }
        }
        assert!(
            (59..=61).contains(&delivered),
            "expected ~60 fps from 144 Hz stream, got {delivered}"
        );
    }

    #[test]
    fn pacer_after_pause_does_not_burst() {
        let mut pacer = FramePacer::new(Some(60));
        let step = 1_000_000_000_i64 / 60;
        assert!(pacer.allow(0));
        assert!(pacer.allow(step));
        // 500 ms static desktop pause, then two rapid frames 4 ms apart.
        let resume = 500_000_000_i64;
        assert!(pacer.allow(resume));
        assert!(!pacer.allow(resume + 4_000_000));
        assert!(pacer.allow(resume + step));
    }
}
