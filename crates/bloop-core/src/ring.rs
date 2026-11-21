//! Ring index: which sealed segments make up a clip.
//!
//! The anti-goal is a clip that starts before it has a frame. The ring holds the
//! newest sealed segments, bounded by the replay length; [`RingIndex::plan_clip`]
//! chooses the head segment (containing the clip's first keyframe), the interior
//! segments that can be hard-linked whole, and the tail segment, and reports
//! when the requested history was not there yet.

use std::path::PathBuf;

use crate::color::ColorInfo;

/// One sealed capture segment on disk.
#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    /// Index of the segment in the recording; it rises with the start time.
    pub index: u64,
    /// File the encoder sealed the segment into.
    pub path: PathBuf,
    /// Capture timestamp of the segment's first frame.
    pub start_ns: i64,
    /// Capture timestamp just past the segment's last frame.
    pub end_ns: i64,
    /// Keyframe timestamps, ascending; the first is the segment's own start.
    pub keyframes_ns: Vec<i64>,
    /// Size of the sealed file in bytes.
    pub bytes: u64,
    /// Colour space the segment was encoded in. A clip must not mix them.
    pub color: ColorInfo,
    /// Whether a recording still needs this segment. A retained segment is
    /// never evicted, so a long recording can grow past the replay window.
    pub retained: bool,
}

/// The segments that make up one clip, from head to tail.
#[derive(Debug, Clone, PartialEq)]
pub struct ClipPlan {
    /// Keyframe the clip starts at: the newest one at or before the requested
    /// start.
    pub start_ns: i64,
    /// Timestamp the clip ends at, which is the newest captured frame.
    pub end_ns: i64,
    /// Segment containing `start_ns`; the writer remuxes it from `start_ns`.
    pub head: Segment,
    /// Segments strictly between head and tail, oldest first; the writer can
    /// hard-link them whole.
    pub interior: Vec<Segment>,
    /// Newest segment; the writer remuxes it up to `end_ns`.
    pub tail: Segment,
    /// Whether the ring held less than the replay length, so the clip starts at
    /// the oldest keyframe available.
    pub truncated: bool,
}

/// Sealed segments ordered oldest to newest, bounded by a replay length.
#[derive(Debug, Clone)]
pub struct RingIndex {
    /// How much history a clip should cover, in nanoseconds.
    replay_ns: i64,
    /// Segments in append order: oldest first, newest last.
    segments: Vec<Segment>,
}

impl RingIndex {
    /// An empty ring whose clips cover `replay_ns` of history.
    pub fn new(replay_ns: i64) -> Self {
        Self {
            replay_ns,
            segments: Vec::new(),
        }
    }

    /// Append a sealed segment, then evict the oldest segments that are no
    /// longer needed to keep a full replay window. Returns the evicted segments
    /// in eviction order.
    ///
    /// At least two segments are always kept: with coarse segments, evicting to
    /// one would leave a clip that is entirely boundary. The kept span is at
    /// least `replay_ns` whenever the pushed history can provide it, and at most
    /// `replay_ns` plus one segment.
    pub fn push(&mut self, seg: Segment) -> Vec<Segment> {
        self.segments.push(seg);

        let mut evicted = Vec::new();
        while self.segments.len() > 2
            && self.segments.last().unwrap().end_ns - self.segments[1].start_ns >= self.replay_ns
        {
            // A recording owns the oldest segments still; deleting one would
            // split the recording, so the ring grows past its window instead.
            if self.segments[0].retained {
                break;
            }
            evicted.push(self.segments.remove(0));
        }
        evicted
    }

    /// Mark every segment that overlaps the range starting at `from_ns` as
    /// retained by a recording.
    ///
    /// The segment containing `from_ns` is retained whole: a clip cannot start
    /// inside a segment without starting at one of its keyframes anyway, and a
    /// segment cannot be cut on disk.
    pub fn retain_range(&mut self, from_ns: i64) {
        for segment in &mut self.segments {
            if segment.end_ns > from_ns {
                segment.retained = true;
            }
        }
    }

    /// Forget retention and hand back the retained segments, oldest first, so
    /// the caller can delete their files.
    ///
    /// Segments that were not retained stay in the ring: they are still useful
    /// history for an ordinary replay save.
    pub fn release_retained(&mut self) -> Vec<Segment> {
        let (retained, kept): (Vec<Segment>, Vec<Segment>) = self
            .segments
            .drain(..)
            .partition(|segment| segment.retained);
        self.segments = kept;
        retained
    }

    /// Plan the clip that ends at `newest_ns` and reaches back the ring's own
    /// replay length.
    pub fn plan_clip(&self, newest_ns: i64) -> Option<ClipPlan> {
        self.plan_window(newest_ns, self.replay_ns)
    }

    /// Plan the clip that ends at `newest_ns` and reaches back `replay_ns`.
    ///
    /// A caller may ask for a different window than the ring's capacity, which
    /// is how a save request is honoured without keeping a second number in the
    /// configuration. When the ring holds less history than asked for, the plan
    /// is truncated and says so.
    ///
    /// `start_ns` snaps back to the newest keyframe at or before
    /// `newest_ns - replay_ns`. When the ring holds less history than that, the
    /// plan starts at the oldest keyframe available instead and is marked
    /// [`truncated`](ClipPlan::truncated).
    pub fn plan_window(&self, newest_ns: i64, replay_ns: i64) -> Option<ClipPlan> {
        let tail = self.segments.last()?;
        let target_ns = newest_ns - replay_ns;

        // The head is the newest segment that starts at least `replay_ns` before
        // `newest_ns`: every newer segment reaches back less far, so the clip
        // needs this one and everything after it.
        let head_idx = self
            .segments
            .iter()
            .rposition(|seg| newest_ns - seg.start_ns >= replay_ns);

        // What a clip starts at when the requested start predates the ring: the
        // oldest segment's first keyframe, which is its own start.
        let oldest = &self.segments[0];
        let oldest_start_ns = oldest
            .keyframes_ns
            .first()
            .copied()
            .unwrap_or(oldest.start_ns);

        let (head_idx, start_ns, truncated) = match head_idx {
            Some(idx) => {
                match self.segments[idx]
                    .keyframes_ns
                    .iter()
                    .rev()
                    .find(|keyframe| **keyframe <= target_ns)
                {
                    Some(keyframe) => (idx, *keyframe, false),
                    // Unreachable while the first keyframe is the segment's
                    // own start; fall back to the oldest history rather than
                    // plan a clip from a keyframe that does not exist.
                    None => (0, oldest_start_ns, true),
                }
            }
            // The requested start predates the oldest segment.
            None => (0, oldest_start_ns, true),
        };

        let tail_idx = self.segments.len() - 1;
        let interior = if head_idx < tail_idx {
            self.segments[head_idx + 1..tail_idx].to_vec()
        } else {
            Vec::new()
        };

        Some(ClipPlan {
            start_ns,
            end_ns: newest_ns,
            head: self.segments[head_idx].clone(),
            interior,
            tail: tail.clone(),
            truncated,
        })
    }

    /// Span from the oldest segment's start to the newest segment's end, or
    /// zero when the ring is empty.
    pub fn len_ns(&self) -> i64 {
        match (self.segments.first(), self.segments.last()) {
            (Some(first), Some(last)) => last.end_ns - first.start_ns,
            _ => 0,
        }
    }

    /// The segments in the ring, oldest first.
    pub fn segments(&self) -> &[Segment] {
        &self.segments
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One second in nanoseconds; the tests build timestamps in whole seconds.
    const SEC: i64 = 1_000_000_000;

    /// A segment covering `start_s..end_s` seconds, with a keyframe on every
    /// whole second inside it. The first keyframe is the segment's own start.
    fn segment(index: u64, start_s: i64, end_s: i64) -> Segment {
        Segment {
            index,
            path: std::path::PathBuf::from(format!("seg-{index:04}.mkv")),
            start_ns: start_s * SEC,
            end_ns: end_s * SEC,
            keyframes_ns: (start_s..end_s).map(|s| s * SEC).collect(),
            bytes: 100_000_000,
            color: crate::color::ColorInfo::sdr_709(),
            retained: false,
        }
    }

    #[test]
    fn plan_covers_the_requested_window() {
        // 10 segments of 10 s each; replay 45 s; newest 100 s.
        let mut ring = RingIndex::new(45 * SEC);
        for i in 0..10_i64 {
            let _ = ring.push(segment(i as u64, i * 10, i * 10 + 10));
        }

        let plan = ring.plan_clip(100 * SEC).expect("a full ring plans a clip");

        assert_eq!(plan.start_ns, 55 * SEC);
        assert_eq!(plan.end_ns, 100 * SEC);
        assert!(!plan.truncated);
        assert_eq!(plan.head.index, 5);
        assert_eq!(plan.head.start_ns, 50 * SEC);
        assert_eq!(plan.tail.index, 9);
        assert_eq!(plan.tail.end_ns, 100 * SEC);
        assert_eq!(
            plan.interior.iter().map(|s| s.index).collect::<Vec<_>>(),
            [6, 7, 8]
        );
        assert_eq!(plan.interior.first().map(|s| s.start_ns), Some(60 * SEC));
        assert_eq!(plan.interior.last().map(|s| s.end_ns), Some(90 * SEC));
    }

    #[test]
    fn push_keeps_a_full_replay_window() {
        // Replay 45 s; ten 10 s segments. The ring keeps the newest 50 s: a full
        // replay window plus the boundary segment.
        let mut ring = RingIndex::new(45 * SEC);
        let mut evicted = Vec::new();
        for i in 0..10_i64 {
            evicted.extend(ring.push(segment(i as u64, i * 10, i * 10 + 10)));
        }

        assert!(ring.len_ns() >= 45 * SEC);
        assert_eq!(
            evicted.iter().map(|s| s.index).collect::<Vec<_>>(),
            [0, 1, 2, 3, 4]
        );
        assert_eq!(
            ring.segments().iter().map(|s| s.index).collect::<Vec<_>>(),
            [5, 6, 7, 8, 9]
        );

        let plan = ring.plan_clip(100 * SEC).expect("a full ring plans a clip");
        assert!(!plan.truncated);
        assert_eq!(plan.start_ns, 55 * SEC);
    }

    #[test]
    fn plan_is_clamped_when_history_is_short() {
        // 2 segments of 10 s; replay 45 s; newest 20 s.
        let mut ring = RingIndex::new(45 * SEC);
        assert!(ring.push(segment(0, 0, 10)).is_empty());
        assert!(ring.push(segment(1, 10, 20)).is_empty());

        let plan = ring.plan_clip(20 * SEC).expect("two segments plan a clip");

        assert_eq!(plan.start_ns, 0);
        assert_eq!(plan.end_ns, 20 * SEC);
        assert!(plan.truncated);
        assert_eq!(plan.head.index, 0);
        assert_eq!(plan.head.start_ns, 0);
        assert_eq!(plan.tail.index, 1);
        assert_eq!(plan.tail.end_ns, 20 * SEC);
        assert!(plan.interior.is_empty());
    }

    #[test]
    fn plan_start_snaps_to_a_keyframe_at_or_before_start() {
        // Keyframes at 0, 1 s and 2 s in the head segment; requested start 1.5 s.
        let head = Segment {
            keyframes_ns: vec![0, SEC, 2 * SEC],
            ..segment(0, 0, 3)
        };
        let mut ring = RingIndex::new(3 * SEC / 2);
        assert!(ring.push(head).is_empty());

        let plan = ring.plan_clip(3 * SEC).expect("one segment plans a clip");

        assert_eq!(plan.start_ns, SEC);
        assert_eq!(plan.end_ns, 3 * SEC);
        assert!(!plan.truncated);
        assert_eq!(plan.head.keyframes_ns, [0, SEC, 2 * SEC]);
        assert_eq!(plan.head.index, plan.tail.index);
        assert!(plan.interior.is_empty());
    }

    #[test]
    fn eviction_returns_segments_older_than_replay() {
        // Replay 20 s; push segments at 0-10, 10-20, 20-30 s.
        let mut ring = RingIndex::new(20 * SEC);

        assert!(ring.push(segment(0, 0, 10)).is_empty());
        assert!(ring.push(segment(1, 10, 20)).is_empty());

        let evicted = ring.push(segment(2, 20, 30));

        assert_eq!(evicted.len(), 1);
        assert_eq!(evicted[0].index, 0);
        assert_eq!(evicted[0].start_ns, 0);
        assert_eq!(
            ring.segments().iter().map(|s| s.index).collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(ring.len_ns(), 20 * SEC);
    }

    #[test]
    fn retain_range_marks_only_segments_that_overlap_the_range() {
        let mut ring = RingIndex::new(45 * SEC);
        for i in 0..3_u64 {
            let _ = ring.push(segment(i, i as i64 * 10, i as i64 * 10 + 10));
        }

        // 25 s falls inside the third segment, which must be retained whole;
        // a segment that merely ends at 25 s would not be.
        ring.retain_range(25 * SEC);

        assert_eq!(
            ring.segments()
                .iter()
                .map(|segment| segment.retained)
                .collect::<Vec<_>>(),
            [false, false, true]
        );
    }

    #[test]
    fn eviction_skips_retained_segments() {
        // Replay 20 s, but the oldest 10 s belongs to a recording.
        let mut ring = RingIndex::new(20 * SEC);
        assert!(ring.push(segment(0, 0, 10)).is_empty());
        ring.retain_range(0);

        for i in 1..=4_u64 {
            let evicted = ring.push(segment(i, i as i64 * 10, i as i64 * 10 + 10));
            assert!(
                evicted.is_empty(),
                "a retained recording must stop eviction, not lose its head"
            );
        }

        assert_eq!(
            ring.segments().iter().map(|s| s.index).collect::<Vec<_>>(),
            [0, 1, 2, 3, 4]
        );
    }

    #[test]
    fn release_retained_keeps_unretained_history() {
        let mut ring = RingIndex::new(45 * SEC);
        for i in 0..4_u64 {
            let _ = ring.push(segment(i, i as i64 * 10, i as i64 * 10 + 10));
        }
        ring.retain_range(25 * SEC);

        let released = ring.release_retained();

        assert_eq!(released.iter().map(|s| s.index).collect::<Vec<_>>(), [2, 3]);
        assert_eq!(
            ring.segments().iter().map(|s| s.index).collect::<Vec<_>>(),
            [0, 1]
        );
    }

    #[test]
    fn empty_ring_plans_nothing() {
        let ring = RingIndex::new(30 * SEC);

        assert_eq!(ring.plan_clip(0), None);
        assert_eq!(ring.len_ns(), 0);
        assert!(ring.segments().is_empty());
    }

    #[test]
    fn head_and_tail_may_be_the_same_segment() {
        // One 10 s segment, replay 2 s.
        let mut ring = RingIndex::new(2 * SEC);
        assert!(ring.push(segment(0, 0, 10)).is_empty());

        let plan = ring.plan_clip(10 * SEC).expect("one segment plans a clip");

        assert_eq!(plan.start_ns, 8 * SEC);
        assert_eq!(plan.end_ns, 10 * SEC);
        assert!(!plan.truncated);
        assert_eq!(plan.head.index, 0);
        assert_eq!(plan.tail.index, 0);
        assert_eq!(plan.head, plan.tail);
        assert!(plan.interior.is_empty());
    }
}
