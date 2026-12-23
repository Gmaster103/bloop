//! Pipeline: one capture session feeding one encoder into one ring of segments.
//!
//! The pipeline owns the state machine and the session lifecycle. Two events
//! force a rebuild rather than a continue:
//!
//! - the display's colour space changed, so the next frames are in a different
//!   colour space and must not share a segment with the old ones;
//! - a suspend-sized gap appeared, so the buffer restarts and a save takes the
//!   newer side of the gap instead of producing a clip with a hole in it.
//!
//! Everything that touches hardware sits behind the [`FrameSource`] and factory
//! traits, so the state machine is tested without a GPU.

use std::collections::HashMap;
use std::error::Error as StdError;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ffmpeg::Rational;
use ffmpeg_next as ffmpeg;

use crate::audio::{AudioMixEncoder, AudioSource, AudioSourceError, AudioStemEncoder, StemKind};
use crate::clock::{Counters, FrameClock, Verdict};
use crate::color::ColorInfo;
use crate::encode::{EncodeError, EncoderConfig, EncoderLoad, Frame, VideoEncoder};
use crate::health::{Health, HealthMonitor};
use crate::mux::{AudioStreamConfig, MuxConfig, MuxError, SegmentWriter};
use crate::ring::{ClipPlan, RingIndex, Segment};
use crate::save::{SaveError, SaveRequest, SavedClip};

/// How often capture health is judged, in nanoseconds.
pub const HEALTH_INTERVAL_NS: i64 = 250_000_000;

/// How long a sample must stay byte-identical before capture is called frozen.
pub const FROZEN_AFTER_NS: i64 = 15_000_000_000;

/// Shortest replay length the buffer accepts: below this the ring cannot hold a
/// keyframe-aligned window that is worth saving.
pub const MIN_REPLAY_NS: i64 = 10 * 1_000_000_000;

/// Longest replay length the buffer accepts, in nanoseconds.
pub const MAX_REPLAY_NS: i64 = 600 * 1_000_000_000;

/// How often a segment is sealed when the caller has no opinion, in
/// nanoseconds. Small enough that eviction is gentle, large enough that a save
/// hard-links most of the clip.
pub const DEFAULT_SEGMENT_NS: i64 = 10 * 1_000_000_000;

/// Extra slack beyond `keyframe_interval_s` before forcing a timed IDR, so
/// steady-rate periodic GOPs are not double-triggered at exact boundaries.
const KEYFRAME_GRACE_NS: i64 = 50_000_000;

/// Minimum interval between reconnect attempts after an audio endpoint is lost.
const AUDIO_RECONNECT_INTERVAL_NS: i64 = 1_000_000_000;
const AUDIO_RECONNECT_WALL_INTERVAL: Duration = Duration::from_secs(1);
/// Maximum consecutive mid-buffer encoder restarts before failing the session.
const MAX_ENCODER_RECOVERY_ATTEMPTS: u32 = 3;

/// Recoverable status notice surfaced by the capture pipeline (§7.13).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipelineNotice {
    /// Encoder died mid-buffer and was restarted cleanly, preserving prior segments.
    EncoderRestarted(String),
    /// A lock/sleep gap was detected and the buffer restarted cleanly.
    Suspended,
}

/// Status notification emitted when an audio stem loses or recovers its device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioEvent {
    /// Endpoint was unplugged or invalidated; the stem is padding silence.
    DeviceLost(StemKind),
    /// Previously lost endpoint was reopened and is supplying audio again.
    Restored(StemKind),
    /// Endpoint is unavailable right now; the stem is padding silence.
    Unavailable(StemKind),
}

/// Live status of one configured audio stem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioStemStatus {
    /// Logical stem identity.
    pub kind: StemKind,
    /// `true` while live audio is flowing, `false` while padding silence due to device loss.
    pub active: bool,
}

/// Encoded packets are timestamped in nanoseconds, so the muxer's time base is
/// fixed here rather than guessed per encoder.
const NS_TIME_BASE: Rational = Rational(1, 1_000_000_000);

/// Where frames come from: a real capture session, or a fake in tests.
pub trait FrameSource {
    /// The colour space the source is presenting in right now.
    fn display_color(&self) -> ColorInfo;
    /// The next captured frame, or `None` when none is ready yet.
    fn next_frame(&self) -> Result<Option<Frame>, FrameSourceError>;

    /// A small sample of the newest frame, for health checks, or `None` when the
    /// source cannot produce one.
    ///
    /// The sample is 64x36 pixels of four bytes each, in BGRA or RGBA order. The
    /// real source downscales on the GPU so this stays cheap; the default is for
    /// sources that have no frames to sample.
    fn health_sample(&self) -> Option<Vec<u8>> {
        None
    }

    /// Return and clear the number of frames dropped by a pre-conversion rate
    /// gate inside the source since the previous poll.
    fn take_dropped_before_delivery(&self) -> u64 {
        0
    }

    /// Return and clear the number of converted frames evicted from the
    /// source's bounded capture-to-encode queue since the previous poll.
    fn take_queue_dropped(&self) -> u64 {
        0
    }

    /// Read back the newest captured frame as a full-resolution still image.
    ///
    /// Returns `Ok(None)` when the source has not captured a frame yet or does
    /// not support still readback (such as test fakes).
    fn capture_still(&self) -> Result<Option<crate::screenshot::CapturedStill>, FrameSourceError> {
        Ok(None)
    }

    /// Downscale and tonemap the newest captured frame to an SDR BGRA thumbnail
    /// `(width, height, bgra_bytes)` for optional live preview UI.
    fn preview_frame(&self) -> Option<(u32, u32, Vec<u8>)> {
        None
    }

    /// Display refresh rate in Hz used as the encoder's framerate fallback when
    /// `cap_fps` is `None`.
    fn display_refresh_hz(&self) -> u32 {
        60
    }

    /// Wait up to `timeout` for the next frame to arrive from the capture source.
    fn wait_for_frame(&self, timeout: Duration) {
        std::thread::sleep(timeout.min(Duration::from_millis(2)));
    }
}

/// Why a frame source failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameSourceError {
    /// Capture is not available right now (locked session, protected content).
    Unavailable,
    /// The device was lost and the session must be rebuilt.
    DeviceLost,
    /// The frame size or format does not match the running capture session.
    FormatChanged,
    /// The captured target window was closed by the user or application.
    WindowClosed,
}

impl StdError for FrameSourceError {}

impl fmt::Display for FrameSourceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FrameSourceError::Unavailable => formatter.write_str("capture is unavailable"),
            FrameSourceError::DeviceLost => formatter.write_str("the capture device was lost"),
            FrameSourceError::FormatChanged => formatter
                .write_str("the frame size or format is not the one the session was built for"),
            FrameSourceError::WindowClosed => formatter.write_str("the captured window was closed"),
        }
    }
}

/// What the pipeline is doing.
#[derive(Debug, Clone)]
pub enum State {
    /// Created, nothing captured yet.
    Idle,
    /// Capturing into the ring buffer.
    Buffering,
    /// Buffering with the current run retained for a recording.
    Recording,
    /// Stopped on an error; the caller must decide what to report.
    Failed(PipelineError),
}

/// What one [`Pipeline::tick`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickOutcome {
    /// The frame was encoded.
    Delivered,
    /// The frame was dropped, by the rate cap or because none was ready.
    Dropped,
    /// The frame followed a suspend-sized gap; the buffer restarted.
    Suspended,
    /// The frame arrived in a new colour space; encoder and segment were rebuilt.
    Rebuilt,
    /// Encoder failed mid-buffer and was automatically restarted on the next segment.
    Recovered,
}

/// Why the pipeline stopped.
#[derive(Debug)]
pub enum PipelineError {
    /// The requested replay length is outside [`MIN_REPLAY_NS`]..=[`MAX_REPLAY_NS`].
    InvalidReplay,
    /// No encoder can produce the session's colour space.
    Encoder(EncodeError),
    /// A segment could not be written.
    Mux(MuxError),
    /// The frame source failed.
    Source(FrameSourceError),
    /// The buffer directory could not be prepared, or a recording could not be
    /// finished.
    Io(io::Error),
    /// Stopping a recording could not produce its clip.
    Save(SaveError),
}

impl fmt::Display for PipelineError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PipelineError::InvalidReplay => formatter
                .write_str("replay length is outside the supported ten seconds to ten minutes"),
            PipelineError::Encoder(error) => write!(formatter, "encoder failed: {error}"),
            PipelineError::Mux(error) => write!(formatter, "segment failed: {error}"),
            PipelineError::Source(error) => write!(formatter, "capture failed: {error}"),
            PipelineError::Io(error) => write!(formatter, "buffer directory failed: {error}"),
            PipelineError::Save(error) => {
                write!(formatter, "recording could not be saved: {error}")
            }
        }
    }
}

impl StdError for PipelineError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            PipelineError::Encoder(error) => Some(error),
            PipelineError::Mux(error) => Some(error),
            PipelineError::Source(error) => Some(error),
            PipelineError::Io(error) => Some(error),
            PipelineError::Save(error) => Some(error),
            PipelineError::InvalidReplay => None,
        }
    }
}

impl Clone for PipelineError {
    /// The state machine keeps the failure that stopped it, and the caller also
    /// receives it, so failures have to be copyable. An I/O error is rebuilt
    /// from its kind and message; nothing downstream depends on its identity.
    fn clone(&self) -> Self {
        match self {
            PipelineError::InvalidReplay => PipelineError::InvalidReplay,
            PipelineError::Encoder(error) => match error {
                EncodeError::NoEncoder => PipelineError::Encoder(EncodeError::NoEncoder),
                EncodeError::Frame { width, height } => {
                    PipelineError::Encoder(EncodeError::Frame {
                        width: *width,
                        height: *height,
                    })
                }
                EncodeError::Ffmpeg(error) => PipelineError::Encoder(EncodeError::Ffmpeg(*error)),
                EncodeError::UnsupportedEncoder(kind) => {
                    PipelineError::Encoder(EncodeError::UnsupportedEncoder(*kind))
                }
                EncodeError::HdrUnsupported(kind) => {
                    PipelineError::Encoder(EncodeError::HdrUnsupported(*kind))
                }
                EncodeError::FrameFormat { expected, got } => {
                    PipelineError::Encoder(EncodeError::FrameFormat {
                        expected: *expected,
                        got: *got,
                    })
                }
                EncodeError::DeviceMismatch => PipelineError::Encoder(EncodeError::DeviceMismatch),
                EncodeError::SurfacesExhausted => {
                    PipelineError::Encoder(EncodeError::SurfacesExhausted)
                }
                EncodeError::Mux(error) => {
                    PipelineError::Encoder(EncodeError::Mux(clone_mux(error)))
                }
            },
            PipelineError::Mux(error) => PipelineError::Mux(clone_mux(error)),
            PipelineError::Source(error) => PipelineError::Source(*error),
            PipelineError::Io(error) => {
                PipelineError::Io(io::Error::new(error.kind(), error.to_string()))
            }
            PipelineError::Save(error) => PipelineError::Save(error.clone()),
        }
    }
}

/// Clone a mux error, rebuilding any I/O error from its kind and message.
fn clone_mux(error: &MuxError) -> MuxError {
    error.clone()
}

/// Translate a pipeline failure from sealing a segment into a save failure.
fn save_error(error: PipelineError) -> SaveError {
    match error {
        PipelineError::Mux(error) => SaveError::Remux(error),
        PipelineError::Io(error) => SaveError::Io(error),
        other => SaveError::Io(io::Error::other(other.to_string())),
    }
}

/// One open segment file: what the pipeline writes encoded packets into.
pub trait SegmentFile {
    /// Write one encoded packet.
    fn write_packet(&mut self, packet: &ffmpeg::Packet) -> Result<(), MuxError>;
    /// Keyframe timestamps written so far, in nanoseconds.
    fn keyframes_ns(&self) -> &[i64];
    /// Close the file and report its size in bytes.
    fn finalize(self: Box<Self>) -> Result<u64, MuxError>;
}

impl SegmentFile for SegmentWriter {
    fn write_packet(&mut self, packet: &ffmpeg::Packet) -> Result<(), MuxError> {
        SegmentWriter::write_packet(self, packet)
    }

    fn keyframes_ns(&self) -> &[i64] {
        SegmentWriter::keyframes_ns(self)
    }

    fn finalize(self: Box<Self>) -> Result<u64, MuxError> {
        SegmentWriter::finalize(*self)
    }
}

/// Builds the encoder for a session.
pub type EncoderFactory = Box<dyn Fn(&EncoderConfig) -> Result<Box<dyn VideoEncoder>, EncodeError>>;

/// Opens a segment file.
pub type SegmentFactory = Box<dyn Fn(&Path, &MuxConfig) -> Result<Box<dyn SegmentFile>, MuxError>>;

/// Turns a window of the ring into one clip file.
pub type Saver = Box<dyn Fn(&RingIndex, i64, &SaveRequest) -> Result<SavedClip, SaveError>>;

/// What the caller supplies: a frame source, optional audio sources, and the
/// factories that touch hardware and disk.
pub struct PipelineParts {
    /// Where frames come from.
    pub source: Box<dyn FrameSource>,
    /// Optional audio stem sources multiplexed alongside video.
    pub audio_sources: Vec<Box<dyn AudioSource>>,
    /// Builds the encoder for each colour space.
    pub encoder_factory: EncoderFactory,
    /// Opens each segment file.
    pub segment_factory: SegmentFactory,
    /// Writes a clip; [`crate::save::save_clip`] in production, a fake in tests.
    pub saver: Saver,
}

/// Everything the pipeline needs to know before the first frame.
#[derive(Debug, Clone)]
pub struct PipelineConfig {
    /// Display to capture, as [`crate::pipeline`]'s caller identified it.
    pub display_id: u32,
    /// History the ring keeps, and the length of a saved clip.
    pub replay_ns: i64,
    /// Directory the segments live in.
    pub buffer_dir: PathBuf,
    /// Directory a finished recording is written into.
    pub output_dir: PathBuf,
    /// Optional separate directory for `.bloop.json` sidecars written by recordings.
    pub sidecar_dir: Option<PathBuf>,
    /// Seconds between encoder keyframes.
    pub keyframe_interval_s: u32,
    /// Target bitrate in bits per second.
    pub bitrate_bps: u64,
    /// Frame rate cap, when the display refreshes faster than we encode.
    pub cap_fps: Option<u32>,
    /// How long one segment covers before it is sealed.
    pub segment_ns: i64,
    /// Whether starting a manual recording retains the preceding replay buffer (§7.3).
    pub record_preroll: bool,
    /// When `true` and 2+ audio sources are active, mix all sources into a single Opus track (`"Mix"`).
    pub merge_audio_tracks: bool,
    /// Linear gain multiplier per audio source when `merge_audio_tracks` is enabled.
    pub audio_stem_gains: Vec<f32>,
    /// Per-vendor hardware encoder load/quality preset.
    pub encoder_load: EncoderLoad,
}

enum SessionAudio {
    Separate(Vec<AudioStemEncoder>),
    Mixed(AudioMixEncoder),
}

/// One encoding session: an encoder, optional audio stem encoders, the segment
/// it is writing, and the colour space and dimensions both were built for.
struct Session {
    encoder: Box<dyn VideoEncoder>,
    audio: SessionAudio,
    audio_configs: Vec<AudioStreamConfig>,
    pending_audio: Vec<ffmpeg::Packet>,
    writer: Box<dyn SegmentFile>,
    writer_path: PathBuf,
    color: ColorInfo,
    width: u32,
    height: u32,
    /// Start of the segment currently being written.
    start_ns: i64,
    /// Presentation timestamp of the latest keyframe seen in this session.
    last_keyframe_ns: i64,
    /// Whether a forced keyframe has already been requested and is awaiting its packet.
    keyframe_requested: bool,
    /// Whether the current writer has been finalized and the pipeline is waiting
    /// for the next keyframe to open a replacement segment.
    sealed: bool,
}

struct AudioSlot {
    source: Box<dyn AudioSource>,
    active: bool,
    last_reconnect_pts_ns: Option<i64>,
    last_reconnect_wall: Option<Instant>,
}

/// A self-contained snapshot of the ring buffer ready to be saved off the
/// capture thread without stalling frame delivery.
///
/// Dropping the snapshot unpins its segment files so deferred deletions can
/// clean them up on the next ring eviction or pipeline drop.
pub struct SaveSnapshot {
    /// Cloned ring index containing the segments needed for `request`.
    pub ring: RingIndex,
    /// Newest captured timestamp at the moment the snapshot was taken.
    pub newest_ns: i64,
    /// Target path, replay length, and filename stem.
    pub request: SaveRequest,
    pinned: Arc<Mutex<HashMap<PathBuf, usize>>>,
    paths: Vec<PathBuf>,
}

impl Drop for SaveSnapshot {
    fn drop(&mut self) {
        if let Ok(mut pinned) = self.pinned.lock() {
            for path in &self.paths {
                if let Some(count) = pinned.get_mut(path) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        pinned.remove(path);
                    }
                }
            }
        }
    }
}

/// The capture pipeline.
pub struct Pipeline {
    state: State,
    cfg: PipelineConfig,
    source: Box<dyn FrameSource>,
    audio: Vec<AudioSlot>,
    audio_events: Vec<AudioEvent>,
    notices: Vec<PipelineNotice>,
    consecutive_encoder_failures: u32,
    encoder_factory: EncoderFactory,
    segment_factory: SegmentFactory,
    saver: Saver,
    clock: FrameClock,
    ring: RingIndex,
    session: Option<Session>,
    /// Timestamp of the newest packet written, for clip planning.
    newest_ns: i64,
    next_index: u64,
    /// Black and frozen detection over the captured frames.
    health: HealthMonitor,
    /// When the next sample is due, or `None` before the first frame.
    next_health_ns: Option<i64>,
    /// The capture time a recording started at, while one is retained.
    recording_start_ns: Option<i64>,
    /// Segment files pinned by active background [`SaveSnapshot`] jobs.
    pinned: Arc<Mutex<HashMap<PathBuf, usize>>>,
    /// Evicted/released segment files waiting for their readers to finish.
    deferred_deletes: Vec<PathBuf>,
}

impl Pipeline {
    /// Build a pipeline and validate its configuration.
    pub fn start(cfg: PipelineConfig, parts: PipelineParts) -> Result<Self, PipelineError> {
        if !(MIN_REPLAY_NS..=MAX_REPLAY_NS).contains(&cfg.replay_ns) {
            return Err(PipelineError::InvalidReplay);
        }
        fs::create_dir_all(&cfg.buffer_dir).map_err(PipelineError::Io)?;
        cleanup_stale_buffer_segments(&cfg.buffer_dir);

        let audio = parts
            .audio_sources
            .into_iter()
            .map(|source| AudioSlot {
                source,
                active: true,
                last_reconnect_pts_ns: None,
                last_reconnect_wall: None,
            })
            .collect();

        Ok(Self {
            state: State::Idle,
            clock: FrameClock::new(cfg.cap_fps),
            ring: RingIndex::new(cfg.replay_ns),
            cfg,
            source: parts.source,
            audio,
            audio_events: Vec::new(),
            notices: Vec::new(),
            consecutive_encoder_failures: 0,
            encoder_factory: parts.encoder_factory,
            segment_factory: parts.segment_factory,
            saver: parts.saver,
            session: None,
            newest_ns: 0,
            next_index: 0,
            health: HealthMonitor::new(FROZEN_AFTER_NS),
            next_health_ns: None,
            recording_start_ns: None,
            pinned: Arc::new(Mutex::new(HashMap::new())),
            deferred_deletes: Vec::new(),
        })
    }

    /// The current health verdict. Sampling never gates or drops a frame.
    pub fn health(&self) -> Health {
        self.health.health()
    }

    /// Drain pending audio device-loss/recovery notifications.
    pub fn take_audio_events(&mut self) -> Vec<AudioEvent> {
        std::mem::take(&mut self.audio_events)
    }

    /// Drain pending pipeline recovery/suspend notifications.
    pub fn take_notices(&mut self) -> Vec<PipelineNotice> {
        std::mem::take(&mut self.notices)
    }

    /// Active colour space of the running session (or source before first frame).
    pub fn active_color(&self) -> ColorInfo {
        self.session
            .as_ref()
            .map(|s| s.color)
            .unwrap_or_else(|| self.source.display_color())
    }

    /// Optional live preview SDR BGRA thumbnail `(width, height, bgra)`.
    pub fn preview_frame(&self) -> Option<(u32, u32, Vec<u8>)> {
        self.source.preview_frame()
    }

    /// Wait up to `timeout` for the next frame from the capture source.
    pub fn wait_for_frame(&self, timeout: Duration) {
        self.source.wait_for_frame(timeout);
    }

    /// Return and clear the number of frames dropped from the source's
    /// capture-to-encode queue since the previous poll.
    pub fn take_queue_dropped(&self) -> u64 {
        self.source.take_queue_dropped()
    }

    /// Current live status of every configured audio stem.
    pub fn audio_statuses(&self) -> Vec<AudioStemStatus> {
        self.audio
            .iter()
            .map(|slot| AudioStemStatus {
                kind: slot.source.kind().clone(),
                active: slot.active,
            })
            .collect()
    }

    /// The current state.
    pub fn state(&self) -> &State {
        &self.state
    }

    /// The counters accumulated since the pipeline started.
    pub fn counters(&self) -> Counters {
        self.clock.counters()
    }

    /// The sealed segments, oldest first.
    pub fn ring(&self) -> &RingIndex {
        &self.ring
    }

    /// The clip a save right now would produce.
    pub fn plan_clip(&self) -> Option<ClipPlan> {
        self.ring.plan_clip(self.newest_ns)
    }

    /// Read back the newest captured frame as a full-resolution still image.
    pub fn capture_still(&self) -> Result<Option<crate::screenshot::CapturedStill>, PipelineError> {
        self.source.capture_still().map_err(PipelineError::Source)
    }

    /// Start or stop retaining the buffer as a recording.
    ///
    /// Starting marks the segment containing the newest frame, and every later
    /// segment, permanent. Stopping finishes the run into one clip and reports
    /// only whether it succeeded; call [`finish_recording`](Self::finish_recording)
    /// instead when the clip's path is wanted. A failed save leaves the
    /// recording intact, so nothing is lost.
    pub fn set_recording(&mut self, on: bool) -> Result<(), PipelineError> {
        if on {
            if let State::Failed(error) = &self.state {
                return Err(error.clone());
            }
            if self.recording_start_ns.is_none() {
                let start_ns = if self.cfg.record_preroll {
                    let oldest_ns = self
                        .ring
                        .segments()
                        .first()
                        .map(|seg| seg.start_ns)
                        .or_else(|| self.session.as_ref().map(|s| s.start_ns))
                        .unwrap_or(self.newest_ns);
                    self.newest_ns
                        .saturating_sub(self.cfg.replay_ns)
                        .max(oldest_ns)
                } else {
                    self.newest_ns
                };
                self.recording_start_ns = Some(start_ns);
                self.ring.retain_range(start_ns);
                if matches!(self.state, State::Buffering) {
                    self.state = State::Recording;
                }
            }
            return Ok(());
        }

        if self.recording_start_ns.is_some() {
            self.finish_recording()
                .map(|_| ())
                .map_err(PipelineError::Save)?;
        }
        Ok(())
    }

    /// Seal the current segment and save the newest `request.replay_ns` of
    /// history into `request.dest_dir`.
    ///
    /// Sealing asks the encoder for a keyframe so the next segment can open
    /// cleanly; packets still belonging to the closed GOP are dropped until
    /// that keyframe arrives.
    pub fn save_now(&mut self, request: &SaveRequest) -> Result<SavedClip, SaveError> {
        self.seal_current(true).map_err(save_error)?;
        let saver = &self.saver;
        let ring = &self.ring;
        saver(ring, self.newest_ns, request)
    }

    /// Seal the current segment and capture a [`SaveSnapshot`] that can be
    /// remuxed on a worker thread without blocking capture.
    pub fn prepare_save(&mut self, request: SaveRequest) -> Result<SaveSnapshot, SaveError> {
        self.seal_current(true).map_err(save_error)?;
        let plan = self
            .ring
            .plan_window(self.newest_ns, request.replay_ns)
            .ok_or(SaveError::NothingBuffered)?;

        let mut paths = vec![plan.head.path];
        for segment in plan.interior {
            paths.push(segment.path);
        }
        if plan.tail.index != plan.head.index {
            paths.push(plan.tail.path);
        }

        if let Ok(mut pinned) = self.pinned.lock() {
            for path in &paths {
                *pinned.entry(path.clone()).or_insert(0) += 1;
            }
        }

        Ok(SaveSnapshot {
            ring: self.ring.clone(),
            newest_ns: self.newest_ns,
            request,
            pinned: Arc::clone(&self.pinned),
            paths,
        })
    }

    /// Snapshot already-sealed buffer segments without sealing or mutating the active buffer.
    ///
    /// Used by the live "Peek buffer" preview so peeking never alters ring state (§7.7).
    pub fn snapshot_buffer_readonly(
        &self,
        dest_dir: PathBuf,
        filename_stem: String,
    ) -> Result<SaveSnapshot, SaveError> {
        let newest_sealed_ns = self
            .ring
            .segments()
            .last()
            .map(|seg| seg.end_ns)
            .ok_or(SaveError::NothingBuffered)?;
        let plan = self
            .ring
            .plan_window(newest_sealed_ns, self.cfg.replay_ns)
            .ok_or(SaveError::NothingBuffered)?;

        let mut paths = vec![plan.head.path];
        for segment in plan.interior {
            paths.push(segment.path);
        }
        if plan.tail.index != plan.head.index {
            paths.push(plan.tail.path);
        }

        if let Ok(mut pinned) = self.pinned.lock() {
            for path in &paths {
                *pinned.entry(path.clone()).or_insert(0) += 1;
            }
        }

        Ok(SaveSnapshot {
            ring: self.ring.clone(),
            newest_ns: newest_sealed_ns,
            request: SaveRequest {
                replay_ns: self.cfg.replay_ns,
                dest_dir,
                filename_stem,
                sidecar_dir: None,
                game: None,
                exe_name: None,
            },
            pinned: Arc::clone(&self.pinned),
            paths,
        })
    }

    /// Finish the retained run into one clip.
    ///
    /// The open segment is sealed first, so the clip includes the newest frame
    /// (R32). On success the retained segments are deleted and the buffer
    /// returns to its normal window; on failure the recording is left intact
    /// and can be retried.
    pub fn finish_recording(&mut self) -> Result<SavedClip, SaveError> {
        let Some(start_ns) = self.recording_start_ns else {
            return Err(SaveError::NothingBuffered);
        };
        self.finish_recording_into(
            self.cfg.output_dir.clone(),
            format!("recording-{start_ns}"),
            None,
            None,
        )
    }

    /// Finish the retained run into a specific destination folder and filename
    /// stem, recording optional detected `game` and `exe_name` metadata.
    pub fn finish_recording_into(
        &mut self,
        dest_dir: PathBuf,
        filename_stem: String,
        game: Option<String>,
        exe_name: Option<String>,
    ) -> Result<SavedClip, SaveError> {
        let Some(start_ns) = self.recording_start_ns else {
            return Err(SaveError::NothingBuffered);
        };

        self.seal_current(true).map_err(save_error)?;

        let request = SaveRequest {
            replay_ns: self.newest_ns - start_ns,
            dest_dir,
            filename_stem,
            sidecar_dir: self.cfg.sidecar_dir.clone(),
            game,
            exe_name,
        };
        let saved = {
            let saver = &self.saver;
            let ring = &self.ring;
            saver(ring, self.newest_ns, &request)
        };
        let saved = match saved {
            Ok(saved) => saved,
            Err(error) => {
                // Nothing was buffered at all: there is no recording to retry.
                if matches!(error, SaveError::NothingBuffered) {
                    self.recording_start_ns = None;
                    if matches!(self.state, State::Recording) {
                        self.state = State::Buffering;
                    }
                }
                return Err(error);
            }
        };

        for segment in self.ring.release_retained() {
            self.remove_segment_file(segment.path);
        }
        self.recording_start_ns = None;
        if matches!(self.state, State::Recording) {
            self.state = State::Buffering;
        }
        Ok(saved)
    }

    /// Pull one frame and do whatever it requires.
    pub fn tick(&mut self) -> Result<TickOutcome, PipelineError> {
        let color = self.source.display_color();

        let next = self.source.next_frame();
        let pre_dropped = self.source.take_dropped_before_delivery();
        if pre_dropped > 0 {
            self.clock.record_external_cap_drops(pre_dropped);
        }

        let frame = match next {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                let audio_packets = self.poll_audio(None)?;
                self.write_audio_only(audio_packets)?;
                return Ok(TickOutcome::Dropped);
            }
            Err(error) => return self.fail(PipelineError::Source(error)),
        };

        // Health is judged off to the side: whatever it says, the frame follows
        // exactly the path it would have followed without a sample.
        self.sample_health(frame.pts_ns);

        // A colour or dimension change rebuilds before the first frame of the
        // new format is encoded, so no segment ever mixes them.
        let rebuild = match self.session.as_ref() {
            Some(session) => {
                session.color != color
                    || session.width != frame.handle.width
                    || session.height != frame.handle.height
            }
            None => false,
        };

        if rebuild {
            return match self.rebuild(color, &frame) {
                Ok(()) => Ok(TickOutcome::Rebuilt),
                Err(error) => self.fail(error),
            };
        }

        match self.clock.on_frame(frame.pts_ns) {
            Verdict::DropForCap => {
                let audio_packets = self.poll_audio(Some(frame.pts_ns))?;
                self.write_audio_only(audio_packets)?;
                Ok(TickOutcome::Dropped)
            }
            Verdict::SuspendDetected => match self.restart_after_suspend(color, frame) {
                Ok(()) => {
                    self.consecutive_encoder_failures = 0;
                    self.notices.push(PipelineNotice::Suspended);
                    Ok(TickOutcome::Suspended)
                }
                Err(error) => self.fail(error),
            },
            Verdict::Deliver => match self.deliver(color, &frame) {
                Ok(()) => {
                    self.consecutive_encoder_failures = 0;
                    Ok(TickOutcome::Delivered)
                }
                Err(PipelineError::Encoder(err))
                    if self.session.is_some() || self.consecutive_encoder_failures > 0 =>
                {
                    self.recover_encoder(color, &frame, err)
                }
                Err(error) => self.fail(error),
            },
        }
    }

    /// Recover from a mid-buffer encoder crash by sealing already-written
    /// packets and spinning up a fresh encoder session on the next segment.
    fn recover_encoder(
        &mut self,
        color: ColorInfo,
        frame: &Frame,
        err: EncodeError,
    ) -> Result<TickOutcome, PipelineError> {
        if matches!(
            err,
            EncodeError::NoEncoder
                | EncodeError::HdrUnsupported(_)
                | EncodeError::UnsupportedEncoder(_)
        ) {
            return self.fail(PipelineError::Encoder(err));
        }

        self.consecutive_encoder_failures = self.consecutive_encoder_failures.saturating_add(1);
        if self.consecutive_encoder_failures > MAX_ENCODER_RECOVERY_ATTEMPTS {
            return self.fail(PipelineError::Encoder(err));
        }

        let _ = self.seal_current(false);
        self.session = None;

        match self.deliver(color, frame) {
            Ok(()) => {
                self.consecutive_encoder_failures = 0;
                self.notices.push(PipelineNotice::EncoderRestarted(format!(
                    "Encoder restarted after error: {err}"
                )));
                Ok(TickOutcome::Recovered)
            }
            Err(PipelineError::Encoder(rec_err))
                if matches!(
                    rec_err,
                    EncodeError::NoEncoder
                        | EncodeError::HdrUnsupported(_)
                        | EncodeError::UnsupportedEncoder(_)
                ) =>
            {
                self.fail(PipelineError::Encoder(rec_err))
            }
            Err(recovery_err) => {
                if self.consecutive_encoder_failures >= MAX_ENCODER_RECOVERY_ATTEMPTS {
                    self.fail(recovery_err)
                } else {
                    self.notices.push(PipelineNotice::EncoderRestarted(format!(
                        "Encoder recovery attempt {} failed: {recovery_err}",
                        self.consecutive_encoder_failures
                    )));
                    Ok(TickOutcome::Dropped)
                }
            }
        }
    }

    /// Sample capture health when the schedule says it is due.
    fn sample_health(&mut self, now_ns: i64) {
        let due = match self.next_health_ns {
            None => true,
            Some(next) => now_ns >= next,
        };
        if !due {
            return;
        }
        // Advance from the scheduled time, not from the frame that happened to
        // arrive, so a slow frame does not push the schedule late forever.
        let scheduled = self.next_health_ns.unwrap_or(now_ns);
        self.next_health_ns = Some(scheduled + HEALTH_INTERVAL_NS);
        if let Some(sample) = self.source.health_sample() {
            let _ = self.health.observe(now_ns, &sample);
        }
    }

    /// Deliver one frame, opening a session if this is the first frame.
    fn deliver(&mut self, color: ColorInfo, frame: &Frame) -> Result<(), PipelineError> {
        if self.session.is_none() {
            self.open_session(color, frame)?;
        }

        let key_interval_ns = i64::from(self.cfg.keyframe_interval_s) * 1_000_000_000;
        let mut video_packets = Vec::new();
        {
            let session = self.session.as_mut().expect("a session was opened");
            if key_interval_ns > 0
                && !session.keyframe_requested
                && frame.pts_ns - session.last_keyframe_ns >= key_interval_ns + KEYFRAME_GRACE_NS
            {
                session.encoder.request_keyframe();
                session.keyframe_requested = true;
            }
            session
                .encoder
                .submit(frame)
                .map_err(PipelineError::Encoder)?;
            session
                .encoder
                .drain_into(&mut |packet| {
                    video_packets.push(packet.clone());
                    Ok(())
                })
                .map_err(PipelineError::Encoder)?;
        }

        let audio_packets = self.poll_audio(Some(frame.pts_ns))?;
        self.write_interleaved(&video_packets, audio_packets)
    }

    /// Drain audio sources, push chunks into active encoders, pad silence if a
    /// stem lags `horizon_ns`, and return Opus packets sorted chronologically.
    fn poll_audio(
        &mut self,
        horizon_ns: Option<i64>,
    ) -> Result<Vec<ffmpeg::Packet>, PipelineError> {
        if self.audio.is_empty() {
            return Ok(Vec::new());
        }

        let mut drained_per_stem: Vec<(usize, Vec<crate::audio::AudioChunk>)> =
            Vec::with_capacity(self.audio.len());
        for (idx, slot) in self.audio.iter_mut().enumerate() {
            if !slot.active {
                let due = match horizon_ns {
                    Some(ts) => slot
                        .last_reconnect_pts_ns
                        .is_none_or(|prev| ts - prev >= AUDIO_RECONNECT_INTERVAL_NS),
                    None => slot
                        .last_reconnect_wall
                        .is_none_or(|t| t.elapsed() >= AUDIO_RECONNECT_WALL_INTERVAL),
                };
                if due {
                    slot.last_reconnect_pts_ns = horizon_ns.or(slot.last_reconnect_pts_ns);
                    slot.last_reconnect_wall = Some(Instant::now());
                    if slot.source.reconnect().is_ok() {
                        slot.active = true;
                        self.audio_events
                            .push(AudioEvent::Restored(slot.source.kind().clone()));
                    }
                }
            }

            let drained = if slot.active {
                match slot.source.drain_chunks() {
                    Ok(chunks) => chunks,
                    Err(AudioSourceError::DeviceLost) => {
                        slot.active = false;
                        slot.last_reconnect_pts_ns = horizon_ns;
                        slot.last_reconnect_wall = Some(Instant::now());
                        self.audio_events
                            .push(AudioEvent::DeviceLost(slot.source.kind().clone()));
                        Vec::new()
                    }
                    Err(AudioSourceError::Unavailable) => {
                        slot.active = false;
                        slot.last_reconnect_pts_ns = horizon_ns;
                        slot.last_reconnect_wall = Some(Instant::now());
                        self.audio_events
                            .push(AudioEvent::Unavailable(slot.source.kind().clone()));
                        Vec::new()
                    }
                }
            } else {
                Vec::new()
            };
            drained_per_stem.push((idx, drained));
        }

        let Some(session) = self.session.as_mut() else {
            return Ok(Vec::new());
        };

        let mut packets = Vec::new();
        match &mut session.audio {
            SessionAudio::Separate(encoders) => {
                for (idx, drained) in drained_per_stem {
                    let encoder = &mut encoders[idx];
                    for chunk in drained {
                        encoder.push_chunk(&chunk).map_err(PipelineError::Encoder)?;
                    }
                    if let Some(ts) = horizon_ns {
                        encoder.advance_to(ts).map_err(PipelineError::Encoder)?;
                    }
                    encoder
                        .drain_into(&mut |pkt| {
                            packets.push(pkt.clone());
                            Ok(())
                        })
                        .map_err(PipelineError::Encoder)?;
                }
            }
            SessionAudio::Mixed(mixer) => {
                for (idx, drained) in drained_per_stem {
                    for chunk in drained {
                        mixer.push_chunk_deferred(idx, &chunk);
                    }
                }
                mixer.advance_to(horizon_ns).map_err(PipelineError::Encoder)?;
                mixer
                    .drain_into(&mut |pkt| {
                        packets.push(pkt.clone());
                        Ok(())
                    })
                    .map_err(PipelineError::Encoder)?;
            }
        }

        if packets.len() > 1 {
            packets.sort_by_key(|pkt| pkt.pts().unwrap_or(0));
        }
        Ok(packets)
    }

    /// Write audio packets without accompanying video packets.
    fn write_audio_only(
        &mut self,
        audio_packets: Vec<ffmpeg::Packet>,
    ) -> Result<(), PipelineError> {
        if audio_packets.is_empty() {
            return Ok(());
        }
        let Some(session) = self.session.as_mut() else {
            return Ok(());
        };
        for pkt in audio_packets {
            if session.sealed {
                session.pending_audio.push(pkt);
            } else {
                session
                    .writer
                    .write_packet(&pkt)
                    .map_err(PipelineError::Mux)?;
            }
        }
        Ok(())
    }

    /// Interleave video and audio packets in PTS order so segment rotation and
    /// post-save keyframe resumption split audio cleanly on segment boundaries.
    fn write_interleaved(
        &mut self,
        video_packets: &[ffmpeg::Packet],
        audio_packets: Vec<ffmpeg::Packet>,
    ) -> Result<(), PipelineError> {
        if audio_packets.is_empty() {
            for packet in video_packets {
                self.write_packet(packet)?;
            }
            return Ok(());
        }
        if video_packets.is_empty() {
            return self.write_audio_only(audio_packets);
        }

        let mut v_idx = 0;
        let mut a_idx = 0;
        while v_idx < video_packets.len() || a_idx < audio_packets.len() {
            let take_video = match (video_packets.get(v_idx), audio_packets.get(a_idx)) {
                (Some(v), Some(a)) => v.pts().unwrap_or(0) <= a.pts().unwrap_or(0),
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => break,
            };

            if take_video {
                self.write_packet(&video_packets[v_idx])?;
                v_idx += 1;
            } else {
                let pkt = &audio_packets[a_idx];
                a_idx += 1;
                let Some(session) = self.session.as_mut() else {
                    continue;
                };
                if session.sealed {
                    session.pending_audio.push(pkt.clone());
                } else {
                    session
                        .writer
                        .write_packet(pkt)
                        .map_err(PipelineError::Mux)?;
                }
            }
        }
        Ok(())
    }

    /// Write one packet, sealing the segment first when it is time to rotate.
    fn write_packet(&mut self, packet: &ffmpeg::Packet) -> Result<(), PipelineError> {
        let pts = packet.pts();
        if self.session.as_ref().is_some_and(|session| session.sealed) {
            if !packet.is_key() {
                // This packet belongs to the GOP that was closed on save; drop
                // it cleanly and wait for the forced keyframe to start anew.
                return Ok(());
            }
            let start_ns = pts.unwrap_or(self.newest_ns);
            self.open_writer(start_ns)?;
        } else {
            let rotate = packet.is_key()
                && matches!((self.session.as_ref(), pts), (Some(session), Some(pts))
                    if pts - session.start_ns >= self.cfg.segment_ns);

            if rotate {
                let start_ns = pts.expect("rotation requires a timestamp");
                self.seal_current(false)?;
                self.open_writer(start_ns)?;
            }
        }

        let session = self.session.as_mut().expect("a segment is open");
        session
            .writer
            .write_packet(packet)
            .map_err(PipelineError::Mux)?;

        if let Some(pts) = pts {
            if packet.is_key() {
                session.last_keyframe_ns = session.last_keyframe_ns.max(pts);
                session.keyframe_requested = false;
            }
            self.newest_ns = self.newest_ns.max(pts);
        }
        Ok(())
    }

    /// Seal the current segment into the ring and delete what fell out of it.
    fn seal_current(&mut self, request_key: bool) -> Result<(), PipelineError> {
        let Some(session) = self.session.as_mut() else {
            return Ok(());
        };
        if session.sealed {
            return Ok(());
        }

        let writer = std::mem::replace(&mut session.writer, Box::new(ClosedSegment));
        session.sealed = true;
        let keyframes_ns = writer.keyframes_ns().to_vec();
        let bytes = writer.finalize().map_err(PipelineError::Mux)?;
        if request_key {
            session.encoder.request_keyframe();
            session.keyframe_requested = true;
        }

        let segment = Segment {
            index: self.next_index,
            path: session.writer_path.clone(),
            start_ns: session.start_ns,
            end_ns: self.newest_ns,
            keyframes_ns,
            bytes,
            color: session.color,
            retained: self
                .recording_start_ns
                .is_some_and(|start_ns| self.newest_ns > start_ns),
        };
        self.next_index += 1;

        for evicted in self.ring.push(segment) {
            self.remove_segment_file(evicted.path);
        }
        self.flush_deferred_deletes();
        Ok(())
    }

    /// Seal the current segment and throw it away: the buffer is restarting.
    fn discard_current(&mut self) -> Result<(), PipelineError> {
        let Some(session) = self.session.take() else {
            return Ok(());
        };
        let path = session.writer_path.clone();
        let writer = session.writer;
        let _ = writer.finalize().map_err(PipelineError::Mux)?;
        self.remove_segment_file(path);
        Ok(())
    }

    /// Drop the whole ring, deleting every segment: used when the buffer
    /// restarts after a suspend.
    fn discard_ring(&mut self) {
        let paths: Vec<PathBuf> = self
            .ring
            .segments()
            .iter()
            .map(|segment| segment.path.clone())
            .collect();
        self.ring = RingIndex::new(self.cfg.replay_ns);
        for path in paths {
            self.remove_segment_file(path);
        }
        self.flush_deferred_deletes();
    }

    /// Delete `path` now, or defer until any background [`SaveSnapshot`] holding
    /// it finishes and drops.
    fn remove_segment_file(&mut self, path: PathBuf) {
        let is_pinned = self
            .pinned
            .lock()
            .is_ok_and(|pinned| pinned.contains_key(&path));
        if is_pinned {
            self.deferred_deletes.push(path);
        } else {
            let _ = fs::remove_file(path);
        }
    }

    /// Delete any previously deferred segment files that are no longer pinned.
    fn flush_deferred_deletes(&mut self) {
        if self.deferred_deletes.is_empty() {
            return;
        }
        let Ok(pinned) = self.pinned.lock() else {
            return;
        };
        let mut still_pinned = Vec::new();
        for path in self.deferred_deletes.drain(..) {
            if pinned.contains_key(&path) {
                still_pinned.push(path);
            } else {
                let _ = fs::remove_file(path);
            }
        }
        self.deferred_deletes = still_pinned;
    }

    /// Finish the segment in the old colour space and start a new session.
    fn rebuild(&mut self, color: ColorInfo, frame: &Frame) -> Result<(), PipelineError> {
        self.seal_current(true)?;
        self.session = None;
        self.open_session(color, frame)?;
        self.deliver(color, frame)
    }

    /// Restart the buffer after a suspend-sized gap.
    fn restart_after_suspend(
        &mut self,
        color: ColorInfo,
        frame: Frame,
    ) -> Result<(), PipelineError> {
        self.discard_current()?;
        self.discard_ring();
        self.open_session(color, &frame)?;
        self.deliver(color, &frame)
    }

    /// Create the encoder and the first segment for `color`.
    fn open_session(&mut self, color: ColorInfo, frame: &Frame) -> Result<(), PipelineError> {
        let config = EncoderConfig {
            width: frame.handle.width,
            height: frame.handle.height,
            color,
            bitrate_bps: self.cfg.bitrate_bps,
            keyframe_interval_s: self.cfg.keyframe_interval_s,
            cap_fps: self.cfg.cap_fps,
            source_fps: self.source.display_refresh_hz(),
            load: self.cfg.encoder_load,
        };
        let encoder = (self.encoder_factory)(&config).map_err(PipelineError::Encoder)?;

        let (session_audio, audio_configs) = if self.cfg.merge_audio_tracks && self.audio.len() >= 2
        {
            let stems = self
                .audio
                .iter()
                .enumerate()
                .map(|(idx, slot)| {
                    let gain = self.cfg.audio_stem_gains.get(idx).copied().unwrap_or(1.0);
                    (slot.source.kind().clone(), gain)
                })
                .collect();
            let mut mixer = AudioMixEncoder::new(stems, 1).map_err(PipelineError::Encoder)?;
            mixer.start_session(frame.pts_ns);
            let cfg = AudioStreamConfig {
                title: mixer.title().to_string(),
                params: mixer.stream_params().clone(),
                time_base: mixer.time_base(),
            };
            (SessionAudio::Mixed(mixer), vec![cfg])
        } else {
            let mut audio_encoders = Vec::with_capacity(self.audio.len());
            let mut audio_configs = Vec::with_capacity(self.audio.len());
            for (idx, slot) in self.audio.iter().enumerate() {
                let mut enc = AudioStemEncoder::new(slot.source.kind().clone(), idx + 1)
                    .map_err(PipelineError::Encoder)?;
                enc.start_session(frame.pts_ns);
                audio_configs.push(AudioStreamConfig {
                    title: enc.kind().label().to_string(),
                    params: enc.stream_params().clone(),
                    time_base: enc.time_base(),
                });
                audio_encoders.push(enc);
            }
            (SessionAudio::Separate(audio_encoders), audio_configs)
        };

        let path = self.segment_path();
        let mux = MuxConfig {
            color,
            params: encoder.stream_params().clone(),
            time_base: NS_TIME_BASE,
            audio: audio_configs.clone(),
        };
        let writer = (self.segment_factory)(&path, &mux).map_err(PipelineError::Mux)?;

        self.session = Some(Session {
            encoder,
            audio: session_audio,
            audio_configs,
            pending_audio: Vec::new(),
            writer,
            writer_path: path,
            color,
            width: frame.handle.width,
            height: frame.handle.height,
            start_ns: frame.pts_ns,
            last_keyframe_ns: frame.pts_ns,
            keyframe_requested: false,
            sealed: false,
        });
        if matches!(self.state, State::Idle) {
            self.state = if self.recording_start_ns.is_some() {
                State::Recording
            } else {
                State::Buffering
            };
        }
        Ok(())
    }

    /// Open the next segment of the current session, starting at `start_ns`.
    fn open_writer(&mut self, start_ns: i64) -> Result<(), PipelineError> {
        let path = self.segment_path();
        let Some(session) = self.session.as_mut() else {
            return Ok(());
        };

        let mux = MuxConfig {
            color: session.color,
            params: session.encoder.stream_params().clone(),
            time_base: NS_TIME_BASE,
            audio: session.audio_configs.clone(),
        };
        let writer = (self.segment_factory)(&path, &mux).map_err(PipelineError::Mux)?;

        session.writer = writer;
        session.writer_path = path;
        session.start_ns = start_ns;
        session.sealed = false;

        let pending = std::mem::take(&mut session.pending_audio);
        for pkt in pending {
            if pkt.pts().unwrap_or(i64::MIN) >= start_ns {
                session
                    .writer
                    .write_packet(&pkt)
                    .map_err(PipelineError::Mux)?;
            }
        }
        Ok(())
    }

    /// The path of the next segment file.
    fn segment_path(&self) -> PathBuf {
        self.cfg
            .buffer_dir
            .join(format!("seg-{:06}.mkv", self.next_index))
    }

    /// Move to the failed state and hand the error back.
    fn fail<T>(&mut self, error: PipelineError) -> Result<T, PipelineError> {
        self.state = State::Failed(error.clone());
        Err(error)
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.flush_deferred_deletes();
    }
}

/// Stands in for a segment that has already been finalized, so sealing can take
/// the writer without leaving a dangling one behind.
struct ClosedSegment;

impl SegmentFile for ClosedSegment {
    fn write_packet(&mut self, _packet: &ffmpeg::Packet) -> Result<(), MuxError> {
        Err(MuxError::Write(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "the segment was already finalized",
        )))
    }

    fn keyframes_ns(&self) -> &[i64] {
        &[]
    }

    fn finalize(self: Box<Self>) -> Result<u64, MuxError> {
        Ok(0)
    }
}

/// Remove orphaned `seg-*.mkv` files left behind by an unclean previous shutdown (§7.13).
fn cleanup_stale_buffer_segments(buffer_dir: &Path) {
    let Ok(entries) = fs::read_dir(buffer_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("seg-") && name.ends_with(".mkv") {
            let _ = fs::remove_file(entry.path());
        }
    }
}
