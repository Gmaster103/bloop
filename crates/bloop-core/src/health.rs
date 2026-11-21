//! Capture health: whether the frames being recorded are worth keeping.
//!
//! Two silent failures matter: the capture is black (protected content, a lost
//! surface, the wrong display), and the capture is frozen (the compositor or the
//! game stopped updating). Both are judged from a small sample so the check
//! costs almost nothing and can run during recording.

/// Width of a health sample, in pixels.
pub const SAMPLE_W: u32 = 64;

/// Height of a health sample, in pixels.
pub const SAMPLE_H: u32 = 36;

/// How many bytes a sample has: four channels, BGRA or RGBA.
pub const SAMPLE_LEN: usize = (SAMPLE_W * SAMPLE_H * 4) as usize;

/// What the latest sample says about capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    /// Frames are arriving and changing.
    Ok,
    /// The sample is entirely black.
    AllBlack,
    /// The sample has not changed for longer than the monitor's window.
    Frozen,
}

/// Tracks whether samples are black or frozen.
pub struct HealthMonitor {
    /// How long a sample must stay identical before it is called frozen.
    frozen_after_ns: i64,
    /// The last usable sample, reused so observation does not allocate.
    previous: Vec<u8>,
    /// Whether `previous` holds anything yet.
    seen: bool,
    /// When the currently unchanged run began.
    unchanged_since_ns: i64,
    /// The latest verdict.
    state: Health,
}

impl HealthMonitor {
    /// A monitor that calls a sample frozen once it has not changed for
    /// `frozen_after_ns` nanoseconds.
    pub fn new(frozen_after_ns: i64) -> Self {
        Self {
            frozen_after_ns,
            previous: vec![0; SAMPLE_LEN],
            seen: false,
            unchanged_since_ns: 0,
            state: Health::Ok,
        }
    }

    /// Judge one sample taken at `now_ns`.
    ///
    /// A sample of the wrong size carries no information, so it leaves the
    /// verdict alone. This method never fails and never blocks.
    pub fn observe(&mut self, now_ns: i64, sample: &[u8]) -> Health {
        if sample.len() != SAMPLE_LEN {
            return self.state;
        }

        if is_black(sample) {
            self.seen = true;
            self.previous.copy_from_slice(sample);
            self.state = Health::AllBlack;
            return self.state;
        }

        if self.seen && sample == self.previous.as_slice() {
            // An unchanged run longer than the window is frozen; until then the
            // screen may simply be a still menu.
            if now_ns - self.unchanged_since_ns > self.frozen_after_ns {
                self.state = Health::Frozen;
            } else {
                self.state = Health::Ok;
            }
        } else {
            self.seen = true;
            self.previous.copy_from_slice(sample);
            self.unchanged_since_ns = now_ns;
            self.state = Health::Ok;
        }

        self.state
    }

    /// Forget every sample so far.
    pub fn reset(&mut self) {
        self.seen = false;
        self.unchanged_since_ns = 0;
        self.state = Health::Ok;
    }

    /// The latest verdict without observing anything.
    pub fn health(&self) -> Health {
        self.state
    }
}

/// Whether every pixel is black.
///
/// Alpha is ignored: WGC hands opaque desktop pixels with alpha 255, so checking
/// every byte would never call such a frame black.
fn is_black(sample: &[u8]) -> bool {
    sample
        .as_chunks::<4>()
        .0
        .iter()
        .all(|pixel| pixel[0] == 0 && pixel[1] == 0 && pixel[2] == 0)
}
