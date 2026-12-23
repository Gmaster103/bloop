//! The pipeline's promise is that a colour-space change or a suspend never
//! produces a clip that lies about what it contains.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::ptr;
use std::rc::Rc;

use bloop_core::color::ColorInfo;
use bloop_core::encode::{EncodeError, EncoderConfig, Frame, FrameHandle, GpuFormat, VideoEncoder};
use bloop_core::health::{Health, SAMPLE_LEN};
use bloop_core::mux::{MuxConfig, MuxError};
use bloop_core::pipeline::{
    FrameSource, FrameSourceError, Pipeline, PipelineConfig, PipelineError, PipelineNotice,
    PipelineParts, Saver, SegmentFile, State, TickOutcome,
};
use bloop_core::save::{SaveRequest, SavedClip};

const MS: i64 = 1_000_000;
const SEC: i64 = 1_000_000_000;

/// A source that hands out pre-set frames and reports the colour space that goes
/// with the next one.
struct FakeSource {
    frames: RefCell<VecDeque<(ColorInfo, i64, u32, u32)>>,
    last_color: RefCell<ColorInfo>,
    sample: Option<Vec<u8>>,
    pre_dropped: Cell<u64>,
}

impl FakeSource {
    fn new(frames: Vec<(ColorInfo, i64)>) -> Self {
        Self::with_sizes(
            frames
                .into_iter()
                .map(|(color, pts)| (color, pts, 320, 240))
                .collect(),
        )
    }

    fn with_sizes(frames: Vec<(ColorInfo, i64, u32, u32)>) -> Self {
        Self {
            last_color: RefCell::new(frames[0].0),
            frames: RefCell::new(frames.into()),
            sample: None,
            pre_dropped: Cell::new(0),
        }
    }

    fn with_sample(frames: Vec<(ColorInfo, i64)>, sample: Vec<u8>) -> Self {
        Self {
            sample: Some(sample),
            ..Self::new(frames)
        }
    }

    fn with_pre_dropped(frames: Vec<(ColorInfo, i64)>, pre_dropped: u64) -> Self {
        Self {
            pre_dropped: Cell::new(pre_dropped),
            ..Self::new(frames)
        }
    }
}

impl FrameSource for FakeSource {
    fn display_color(&self) -> ColorInfo {
        match self.frames.borrow().front() {
            Some((color, _, _, _)) => {
                *self.last_color.borrow_mut() = *color;
                *color
            }
            None => *self.last_color.borrow(),
        }
    }

    fn next_frame(&self) -> Result<Option<Frame>, FrameSourceError> {
        Ok(self
            .frames
            .borrow_mut()
            .pop_front()
            .map(|(_, pts_ns, width, height)| Frame {
                pts_ns,
                handle: FrameHandle {
                    raw: ptr::null_mut(),
                    device: ptr::null_mut(),
                    width,
                    height,
                    format: GpuFormat::Nv12,
                    owner: None,
                },
            }))
    }

    fn health_sample(&self) -> Option<Vec<u8>> {
        self.sample.clone()
    }

    fn take_dropped_before_delivery(&self) -> u64 {
        self.pre_dropped.replace(0)
    }
}

/// An encoder that turns each frame into one packet, with a keyframe on every
/// whole second of its own session, like the real one-second GOP.
struct FakeEncoder {
    session_start_ns: Option<i64>,
    next_key_ns: i64,
    periodic_gap_ns: i64,
    pending: Vec<ffmpeg_next::Packet>,
    params: ffmpeg_next::codec::Parameters,
    keyframe_requests: Rc<Cell<u32>>,
    /// Number of upcoming frames that ignore a forced keyframe before the
    /// encoder actually emits one, mimicking an async encoder's in-flight GOP.
    skip_forced_keyframes: u32,
}

impl Default for FakeEncoder {
    fn default() -> Self {
        Self {
            session_start_ns: None,
            next_key_ns: 0,
            periodic_gap_ns: SEC,
            pending: Vec::new(),
            params: ffmpeg_next::codec::Parameters::new(),
            keyframe_requests: Rc::new(Cell::new(0)),
            skip_forced_keyframes: 0,
        }
    }
}

impl VideoEncoder for FakeEncoder {
    fn submit(&mut self, frame: &Frame) -> Result<(), EncodeError> {
        let start = *self.session_start_ns.get_or_insert(frame.pts_ns);
        let forced = self.next_key_ns == i64::MIN;
        let key = if forced && self.skip_forced_keyframes > 0 {
            self.skip_forced_keyframes -= 1;
            false
        } else {
            frame.pts_ns == start || frame.pts_ns >= self.next_key_ns
        };
        if key {
            self.next_key_ns = frame.pts_ns.saturating_add(self.periodic_gap_ns);
        }

        let mut packet = ffmpeg_next::Packet::new(8);
        packet.set_pts(Some(frame.pts_ns));
        packet.set_dts(Some(frame.pts_ns));
        let mut flags = packet.flags();
        if key {
            flags.insert(ffmpeg_next::packet::Flags::KEY);
        }
        packet.set_flags(flags);
        self.pending.push(packet);
        Ok(())
    }

    fn drain_into(
        &mut self,
        sink: &mut dyn FnMut(&ffmpeg_next::Packet) -> Result<(), MuxError>,
    ) -> Result<(), EncodeError> {
        for packet in self.pending.drain(..) {
            sink(&packet).map_err(EncodeError::Mux)?;
        }
        Ok(())
    }

    fn stream_params(&self) -> &ffmpeg_next::codec::Parameters {
        &self.params
    }

    fn request_keyframe(&mut self) {
        self.keyframe_requests.set(self.keyframe_requests.get() + 1);
        self.next_key_ns = i64::MIN;
    }
}

/// A segment file that writes nothing (or touches a real file) and remembers keyframes.
struct FakeSegment {
    keyframes_ns: Vec<i64>,
}

impl FakeSegment {
    fn new(_path: &Path) -> Self {
        Self {
            keyframes_ns: Vec::new(),
        }
    }

    fn with_file(path: &Path) -> Self {
        let _ = std::fs::write(path, b"fake");
        Self::new(path)
    }
}

impl SegmentFile for FakeSegment {
    fn write_packet(&mut self, packet: &ffmpeg_next::Packet) -> Result<(), MuxError> {
        if packet.is_key() {
            self.keyframes_ns
                .push(packet.pts().expect("a fake packet always has a pts"));
        }
        Ok(())
    }

    fn keyframes_ns(&self) -> &[i64] {
        &self.keyframes_ns
    }

    fn finalize(self: Box<Self>) -> Result<u64, MuxError> {
        Ok(1_000)
    }
}

/// Parts wired to the fakes, for a pipeline that never touches a GPU or a file.
fn fake_parts(source: FakeSource) -> PipelineParts {
    fake_parts_with_saver(
        source,
        Box::new(|_ring, _newest, request| Ok(fake_saved_clip(request))),
    )
}

/// A saved clip that reports the window it was asked for.
fn fake_saved_clip(request: &SaveRequest) -> SavedClip {
    SavedClip {
        path: request
            .dest_dir
            .join(format!("{}.mkv", request.filename_stem)),
        start_ns: 0,
        duration_ns: request.replay_ns,
        color: ColorInfo::sdr_709(),
        truncated: false,
        bytes: 0,
        game: request.game.clone(),
        exe_name: request.exe_name.clone(),
    }
}

fn fake_parts_with_saver(source: FakeSource, saver: Saver) -> PipelineParts {
    PipelineParts {
        source: Box::new(source),
        audio_sources: Vec::new(),
        encoder_factory: Box::new(|_cfg: &EncoderConfig| {
            Ok(Box::new(FakeEncoder::default()) as Box<dyn VideoEncoder>)
        }),
        segment_factory: Box::new(|path: &Path, _cfg: &MuxConfig| {
            Ok(Box::new(FakeSegment::new(path)) as Box<dyn SegmentFile>)
        }),
        saver,
    }
}

fn config(dir: PathBuf, replay_ns: i64) -> PipelineConfig {
    PipelineConfig {
        display_id: 0,
        replay_ns,
        output_dir: dir.join("clips"),
        sidecar_dir: None,
        buffer_dir: dir,
        keyframe_interval_s: 1,
        bitrate_bps: 20_000_000,
        cap_fps: None,
        segment_ns: SEC,
        record_preroll: false,
        merge_audio_tracks: false,
        audio_stem_gains: Vec::new(),
        encoder_load: bloop_core::encode::EncoderLoad::Balanced,
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("bloop-pipeline-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the buffer directory");
    dir
}

#[test]
fn colour_change_rebuilds_encoder_and_muxer() {
    let sdr = ColorInfo::sdr_709();
    let hdr = ColorInfo::hdr_pq_2020(1000.0);

    let mut frames = Vec::new();
    for step in 0..=15 {
        frames.push((sdr, step * 100 * MS));
    }
    for step in 16..=29 {
        frames.push((hdr, step * 100 * MS));
    }

    let mut pipeline = Pipeline::start(
        config(temp_dir("colour"), 10 * SEC),
        fake_parts(FakeSource::new(frames)),
    )
    .expect("the pipeline starts");

    let mut rebuilds = 0;
    for _ in 0..29 {
        if pipeline.tick().expect("a tick succeeds") == TickOutcome::Rebuilt {
            rebuilds += 1;
            assert!(
                matches!(pipeline.state(), State::Buffering),
                "a colour change must leave the pipeline buffering, not failed"
            );
        }
    }
    assert_eq!(rebuilds, 1, "the colour changed exactly once");

    let colors: Vec<ColorInfo> = pipeline
        .ring()
        .segments()
        .iter()
        .map(|segment| segment.color)
        .collect();
    assert!(colors.len() >= 2, "the switch must have sealed segments");
    assert_eq!(colors[0], sdr, "the first segment was captured in SDR");
    assert_eq!(
        *colors.last().unwrap(),
        hdr,
        "the newest segment was captured in HDR"
    );
}

#[test]
fn a_long_gap_does_not_produce_a_clip_spanning_it() {
    let sdr = ColorInfo::sdr_709();
    let mut frames = vec![(sdr, 0), (sdr, 100 * MS), (sdr, 6_100 * MS)];
    for step in 62..=80 {
        frames.push((sdr, step * 100 * MS));
    }

    let mut pipeline = Pipeline::start(
        config(temp_dir("gap"), 10 * SEC),
        fake_parts(FakeSource::new(frames)),
    )
    .expect("the pipeline starts");

    assert_eq!(
        pipeline.tick().expect("first frame"),
        TickOutcome::Delivered
    );
    assert_eq!(
        pipeline.tick().expect("second frame"),
        TickOutcome::Delivered
    );
    assert_eq!(
        pipeline.tick().expect("the frame after the gap"),
        TickOutcome::Suspended,
        "a six-second gap must be reported as a suspend"
    );

    // The buffer restarts on wake: nothing from before the gap may survive.
    for segment in pipeline.ring().segments() {
        assert!(
            segment.start_ns >= 6_100 * MS,
            "segment {} spans the gap",
            segment.index
        );
    }

    while pipeline.tick().expect("post-gap frames") != TickOutcome::Dropped {
        // Keep feeding until the source is empty.
    }

    let plan = pipeline
        .plan_clip()
        .expect("there is history after the gap");
    assert!(
        plan.start_ns >= 6_100 * MS,
        "the clip starts at {} ns, before the gap ended",
        plan.start_ns
    );
}

#[test]
fn replay_length_outside_the_supported_range_is_rejected() {
    for replay_s in [5, 11 * 60] {
        let result = Pipeline::start(
            config(temp_dir("reject"), replay_s * SEC),
            fake_parts(FakeSource::new(vec![(ColorInfo::sdr_709(), 0)])),
        );
        assert!(
            matches!(result, Err(PipelineError::InvalidReplay)),
            "{replay_s} s must be rejected"
        );
    }

    for replay_s in [15, 10 * 60] {
        let result = Pipeline::start(
            config(temp_dir("accept"), replay_s * SEC),
            fake_parts(FakeSource::new(vec![(ColorInfo::sdr_709(), 0)])),
        );
        assert!(result.is_ok(), "{replay_s} s must be accepted");
    }
}

#[test]
fn health_is_sampled_on_schedule_and_does_not_gate_frames() {
    let sdr = ColorInfo::sdr_709();
    let frames: Vec<(ColorInfo, i64)> = (0..=8).map(|step| (sdr, step * 100 * MS)).collect();

    let mut black = Pipeline::start(
        config(temp_dir("health-black"), 10 * SEC),
        fake_parts(FakeSource::with_sample(
            frames.clone(),
            vec![0u8; SAMPLE_LEN],
        )),
    )
    .expect("the black pipeline starts");
    let mut healthy = Pipeline::start(
        config(temp_dir("health-ok"), 10 * SEC),
        fake_parts(FakeSource::with_sample(frames, vec![0x40u8; SAMPLE_LEN])),
    )
    .expect("the healthy pipeline starts");

    for _ in 0..9 {
        black.tick().expect("a tick succeeds");
        healthy.tick().expect("a tick succeeds");
    }

    assert_eq!(black.health(), Health::AllBlack);
    assert_eq!(healthy.health(), Health::Ok);
    assert_eq!(
        black.counters().delivered,
        healthy.counters().delivered,
        "health must observe frames, never gate them"
    );
    assert_eq!(black.counters().delivered, 9);
}

#[test]
fn recording_retains_segments_and_finishes_one_clip() {
    let sdr = ColorInfo::sdr_709();
    let mut frames = Vec::new();
    for step in 0..=20 {
        frames.push((sdr, step * 100 * MS));
    }
    for step in 21..=39 {
        frames.push((sdr, step * 100 * MS));
    }

    let calls: Rc<RefCell<Vec<(i64, String)>>> = Rc::new(RefCell::new(Vec::new()));
    let recorder = Rc::clone(&calls);
    let parts = fake_parts_with_saver(
        FakeSource::new(frames),
        Box::new(move |_ring, _newest, request| {
            recorder
                .borrow_mut()
                .push((request.replay_ns, request.filename_stem.clone()));
            Ok(fake_saved_clip(request))
        }),
    );
    let mut pipeline =
        Pipeline::start(config(temp_dir("recording"), 10 * SEC), parts).expect("starts");

    // Two seconds of ordinary buffering, then the recording starts mid-ring.
    for _ in 0..=20 {
        pipeline.tick().expect("a tick succeeds");
    }
    pipeline.set_recording(true).expect("the recording starts");
    assert!(matches!(pipeline.state(), State::Recording));
    assert!(
        pipeline
            .ring()
            .segments()
            .iter()
            .all(|segment| !segment.retained),
        "history before the recording must stay evictable"
    );

    for _ in 21..=39 {
        pipeline.tick().expect("a tick succeeds");
    }

    let clip = pipeline.finish_recording().expect("the recording saves");

    assert_eq!(
        calls.borrow().len(),
        1,
        "stopping a recording writes exactly one clip"
    );
    assert_eq!(calls.borrow()[0].0, 1_900 * MS);
    assert_eq!(clip.duration_ns, 1_900 * MS);
    assert!(matches!(pipeline.state(), State::Buffering));
    assert_eq!(
        pipeline
            .ring()
            .segments()
            .iter()
            .map(|segment| segment.index)
            .collect::<Vec<_>>(),
        [0, 1],
        "the retained run is deleted, ordinary replay history survives"
    );
    assert!(pipeline
        .ring()
        .segments()
        .iter()
        .all(|segment| !segment.retained));
}

#[test]
fn a_save_seals_the_segment_and_the_next_keyframe_starts_a_new_one() {
    let sdr = ColorInfo::sdr_709();
    // Feed 0..2.9 s, then after save_now() feed 3.0 s (dropped non-key),
    // 3.1 s (keyframe that opens the next segment), and 3.2 s.
    let frames: Vec<(ColorInfo, i64)> = (0..=32).map(|step| (sdr, step * 100 * MS)).collect();
    let dir = temp_dir("save-resume");
    let mut parts = fake_parts(FakeSource::new(frames));
    parts.encoder_factory = Box::new(|_cfg: &EncoderConfig| {
        Ok(Box::new(FakeEncoder {
            skip_forced_keyframes: 1,
            ..FakeEncoder::default()
        }) as Box<dyn VideoEncoder>)
    });

    let mut pipeline = Pipeline::start(config(dir.clone(), 10 * SEC), parts).expect("starts");

    for _ in 0..=29 {
        assert_eq!(
            pipeline.tick().expect("pre-save frame"),
            TickOutcome::Delivered
        );
    }

    let request = SaveRequest {
        replay_ns: 10 * SEC,
        dest_dir: dir.join("clips"),
        filename_stem: "first".to_string(),
        sidecar_dir: None,
        game: None,
        exe_name: None,
    };
    pipeline.save_now(&request).expect("first save succeeds");
    let count_after_first = pipeline.ring().segments().len();

    // The frame at 3.0 s emits a non-key packet (in-flight GOP) that must be
    // dropped cleanly rather than failing against a finalized writer.
    assert_eq!(
        pipeline.tick().expect("in-flight non-key frame"),
        TickOutcome::Delivered
    );
    assert_eq!(
        pipeline.ring().segments().len(),
        count_after_first,
        "a dropped non-key packet must not open a segment"
    );

    // The frame at 3.1 s emits the forced keyframe and opens a new segment.
    assert_eq!(
        pipeline.tick().expect("post-save keyframe"),
        TickOutcome::Delivered
    );
    assert_eq!(
        pipeline.tick().expect("post-save delta frame"),
        TickOutcome::Delivered
    );

    let second = SaveRequest {
        replay_ns: 10 * SEC,
        dest_dir: dir.join("clips"),
        filename_stem: "second".to_string(),
        sidecar_dir: None,
        game: None,
        exe_name: None,
    };
    pipeline.save_now(&second).expect("second save succeeds");
    assert_eq!(
        pipeline.ring().segments().len(),
        count_after_first + 1,
        "the post-save keyframe opened a new segment"
    );
    let newest = pipeline.ring().segments().last().expect("newest segment");
    assert_eq!(newest.start_ns, 3_100 * MS);
    assert_eq!(newest.keyframes_ns, [3_100 * MS]);
}

#[test]
fn sealing_twice_without_new_frames_adds_one_segment() {
    let sdr = ColorInfo::sdr_709();
    let frames: Vec<(ColorInfo, i64)> = (0..=15).map(|step| (sdr, step * 100 * MS)).collect();
    let dir = temp_dir("seal-twice");
    let mut pipeline = Pipeline::start(
        config(dir.clone(), 10 * SEC),
        fake_parts(FakeSource::new(frames)),
    )
    .expect("starts");

    for _ in 0..=15 {
        pipeline.tick().expect("frame delivers");
    }

    let before = pipeline.ring().segments().len();
    let request = SaveRequest {
        replay_ns: 10 * SEC,
        dest_dir: dir.join("clips"),
        filename_stem: "clip".to_string(),
        sidecar_dir: None,
        game: None,
        exe_name: None,
    };
    pipeline.save_now(&request).expect("first save succeeds");
    let after_first = pipeline.ring().segments().len();
    pipeline.save_now(&request).expect("second save succeeds");
    let after_second = pipeline.ring().segments().len();

    assert_eq!(after_first, before + 1);
    assert_eq!(after_second, after_first);
}

#[test]
fn a_save_asks_the_encoder_for_a_keyframe() {
    let sdr = ColorInfo::sdr_709();
    // End at 2.3 s (mid-GOP) so 2.4 s would not be a periodic keyframe.
    let frames: Vec<(ColorInfo, i64)> = (0..=24).map(|step| (sdr, step * 100 * MS)).collect();
    let dir = temp_dir("ask-keyframe");
    let keyframe_requests = Rc::new(Cell::new(0));
    let mut parts = fake_parts(FakeSource::new(frames));
    parts.encoder_factory = Box::new({
        let keyframe_requests = Rc::clone(&keyframe_requests);
        move |_cfg: &EncoderConfig| {
            Ok(Box::new(FakeEncoder {
                keyframe_requests: Rc::clone(&keyframe_requests),
                ..FakeEncoder::default()
            }) as Box<dyn VideoEncoder>)
        }
    });

    let mut pipeline = Pipeline::start(config(dir.clone(), 10 * SEC), parts).expect("starts");

    for _ in 0..=23 {
        pipeline.tick().expect("pre-save frame");
    }
    assert_eq!(keyframe_requests.get(), 0);

    let request = SaveRequest {
        replay_ns: 10 * SEC,
        dest_dir: dir.join("clips"),
        filename_stem: "clip".to_string(),
        sidecar_dir: None,
        game: None,
        exe_name: None,
    };
    pipeline.save_now(&request).expect("first save succeeds");
    assert_eq!(keyframe_requests.get(), 1);

    // The 2.4 s frame would normally be a delta frame, so it only opens a new
    // segment if the encoder honoured the keyframe request.
    pipeline.tick().expect("post-save frame");
    pipeline.save_now(&request).expect("second save succeeds");
    let newest = pipeline.ring().segments().last().expect("newest segment");
    assert_eq!(newest.start_ns, 2_400 * MS);
    assert_eq!(newest.keyframes_ns, [2_400 * MS]);
}

#[test]
fn size_change_rebuilds_encoder_and_muxer() {
    let sdr = ColorInfo::sdr_709();
    let mut frames = Vec::new();
    for step in 0..=15 {
        frames.push((sdr, step * 100 * MS, 320, 240));
    }
    for step in 16..=20 {
        frames.push((sdr, step * 100 * MS, 640, 360));
    }

    let sizes: Rc<RefCell<Vec<(u32, u32)>>> = Rc::new(RefCell::new(Vec::new()));
    let mut parts = fake_parts(FakeSource::with_sizes(frames));
    parts.encoder_factory = Box::new({
        let sizes = Rc::clone(&sizes);
        move |cfg: &EncoderConfig| {
            sizes.borrow_mut().push((cfg.width, cfg.height));
            Ok(Box::new(FakeEncoder::default()) as Box<dyn VideoEncoder>)
        }
    });

    let mut pipeline =
        Pipeline::start(config(temp_dir("resize"), 10 * SEC), parts).expect("the pipeline starts");

    let mut rebuilds = 0;
    for _ in 0..=20 {
        if pipeline.tick().expect("a tick succeeds") == TickOutcome::Rebuilt {
            rebuilds += 1;
            assert!(matches!(pipeline.state(), State::Buffering));
        }
    }

    assert_eq!(rebuilds, 1, "the size changed exactly once");
    assert_eq!(*sizes.borrow(), vec![(320, 240), (640, 360)]);
}

#[test]
fn pre_gate_drops_are_counted_in_pipeline_counters() {
    let sdr = ColorInfo::sdr_709();
    let mut pipeline = Pipeline::start(
        config(temp_dir("pre-drop"), 10 * SEC),
        fake_parts(FakeSource::with_pre_dropped(vec![(sdr, 0)], 4)),
    )
    .expect("the pipeline starts");

    assert_eq!(
        pipeline.tick().expect("first frame"),
        TickOutcome::Delivered
    );
    let counters = pipeline.counters();
    assert_eq!(counters.captured, 5);
    assert_eq!(counters.delivered, 1);
    assert_eq!(counters.dropped_cap, 4);
}

#[test]
fn prepare_save_pins_evicted_segments_until_snapshot_drops() {
    let sdr = ColorInfo::sdr_709();
    let dir = temp_dir("pin-save");
    let frames: Vec<(ColorInfo, i64)> = (0..=25).map(|s| (sdr, s * SEC)).collect();
    let mut parts = fake_parts(FakeSource::new(frames));
    parts.segment_factory = Box::new(|path: &Path, _cfg: &MuxConfig| {
        Ok(Box::new(FakeSegment::with_file(path)) as Box<dyn SegmentFile>)
    });

    let mut pipeline = Pipeline::start(config(dir.clone(), 10 * SEC), parts).expect("starts");

    // Buffer 0..=10 s (segments 0..=9), then snapshot a 10 s replay save.
    for _ in 0..=10 {
        pipeline.tick().expect("pre-save frame");
    }
    let oldest_path = pipeline.ring().segments()[0].path.clone();
    assert!(oldest_path.exists());

    let snapshot = pipeline
        .prepare_save(SaveRequest {
            replay_ns: 10 * SEC,
            dest_dir: dir.join("clips"),
            filename_stem: "bg".to_string(),
            sidecar_dir: None,
            game: None,
            exe_name: None,
        })
        .expect("prepare_save succeeds");

    // Advance enough to evict `oldest_path` from the ring while `snapshot` is alive.
    for _ in 11..=25 {
        pipeline.tick().expect("post-save frame");
    }
    assert!(
        pipeline
            .ring()
            .segments()
            .iter()
            .all(|seg| seg.path != oldest_path),
        "segment must have been evicted from the ring"
    );
    assert!(
        oldest_path.exists(),
        "pinned segment file must survive on disk while SaveSnapshot is alive"
    );

    drop(snapshot);
    drop(pipeline);
    assert!(
        !oldest_path.exists(),
        "deferred segment deletion must clean up once snapshot and pipeline drop"
    );
}

#[test]
fn vfr_slow_frames_still_trigger_timed_keyframes() {
    let sdr = ColorInfo::sdr_709();
    let dir = temp_dir("vfr-keyframe");
    // Frames arrive at 5 Hz; a frame-count GOP of 30 frames would wait 6 s for
    // the second keyframe unless the pipeline enforces `keyframe_interval_s` on PTS.
    let frames: Vec<(ColorInfo, i64)> = (0..=12).map(|step| (sdr, step * 200 * MS)).collect();
    let keyframe_requests = Rc::new(Cell::new(0));
    let mut parts = fake_parts(FakeSource::new(frames));
    parts.encoder_factory = Box::new({
        let keyframe_requests = Rc::clone(&keyframe_requests);
        move |_cfg: &EncoderConfig| {
            Ok(Box::new(FakeEncoder {
                periodic_gap_ns: 6 * SEC,
                keyframe_requests: Rc::clone(&keyframe_requests),
                ..FakeEncoder::default()
            }) as Box<dyn VideoEncoder>)
        }
    });

    let mut pipeline = Pipeline::start(config(dir.clone(), 10 * SEC), parts).expect("starts");
    for _ in 0..=12 {
        pipeline.tick().expect("frame delivers");
    }

    assert!(
        keyframe_requests.get() >= 1,
        "slow VFR capture must still force a keyframe near each 1 s boundary"
    );
    pipeline
        .save_now(&SaveRequest {
            replay_ns: 10 * SEC,
            dest_dir: dir.join("clips"),
            filename_stem: "vfr".to_string(),
            sidecar_dir: None,
            game: None,
            exe_name: None,
        })
        .expect("save succeeds");
    let all_keys: Vec<i64> = pipeline
        .ring()
        .segments()
        .iter()
        .flat_map(|seg| seg.keyframes_ns.iter().copied())
        .collect();
    assert!(
        all_keys.iter().any(|pts| *pts > 0 && *pts <= 1_300 * MS),
        "expected a keyframe near 1 s across ring segments, got {all_keys:?}"
    );
}

struct PatternEncoder {
    inner: FakeEncoder,
    session: u32,
    submits: u32,
}

impl VideoEncoder for PatternEncoder {
    fn submit(&mut self, frame: &Frame) -> Result<(), EncodeError> {
        self.submits += 1;
        if self.session == 1 && self.submits >= 3 {
            return Err(EncodeError::SurfacesExhausted);
        }
        if self.session == 2 && self.submits >= 2 {
            return Err(EncodeError::SurfacesExhausted);
        }
        if self.session >= 3 {
            return Err(EncodeError::SurfacesExhausted);
        }
        self.inner.submit(frame)
    }

    fn drain_into(
        &mut self,
        sink: &mut dyn FnMut(&ffmpeg_next::Packet) -> Result<(), MuxError>,
    ) -> Result<(), EncodeError> {
        self.inner.drain_into(sink)
    }

    fn stream_params(&self) -> &ffmpeg_next::codec::Parameters {
        self.inner.stream_params()
    }
}

#[test]
fn mid_buffer_encoder_failure_restarts_and_fails_only_after_exhausting_retries() {
    let sdr = ColorInfo::sdr_709();
    let dir = temp_dir("encoder-recovery");
    let frames: Vec<(ColorInfo, i64)> = (0..10).map(|step| (sdr, step * 500 * MS)).collect();

    let counter = Rc::new(Cell::new(0_u32));
    let mut parts = fake_parts(FakeSource::new(frames));
    parts.encoder_factory = Box::new({
        let counter = Rc::clone(&counter);
        move |_cfg: &EncoderConfig| {
            let n = counter.get() + 1;
            counter.set(n);
            Ok(Box::new(PatternEncoder {
                inner: FakeEncoder::default(),
                session: n,
                submits: 0,
            }) as Box<dyn VideoEncoder>)
        }
    });

    let mut pipeline = Pipeline::start(config(dir, 10 * SEC), parts).expect("starts");
    // Session 1: frames 0, 1 deliver; frame 2 fails and restarts cleanly into session 2 -> Recovered!
    assert_eq!(pipeline.tick().unwrap(), TickOutcome::Delivered);
    assert_eq!(pipeline.tick().unwrap(), TickOutcome::Delivered);
    assert_eq!(pipeline.tick().unwrap(), TickOutcome::Recovered);

    let notices = pipeline.take_notices();
    assert!(
        notices
            .iter()
            .any(|n| matches!(n, PipelineNotice::EncoderRestarted(_))),
        "expected EncoderRestarted notice, got {notices:?}"
    );
    assert!(!pipeline.ring().segments().is_empty(), "prior segment preserved");
    assert!(matches!(pipeline.state(), State::Buffering));

    // Session 2 fails on frame 3; retries 1 and 2 drop while retrying, retry 3 fails hard.
    assert_eq!(pipeline.tick().unwrap(), TickOutcome::Dropped);
    assert_eq!(pipeline.tick().unwrap(), TickOutcome::Dropped);
    let err = pipeline.tick().expect_err("persistent failures must fail on attempt 3");
    assert!(matches!(err, PipelineError::Encoder(_)));
    assert!(matches!(pipeline.state(), State::Failed(_)));
}

#[test]
fn recording_preroll_retains_preceding_buffer_only_when_enabled() {
    let sdr = ColorInfo::sdr_709();
    let dir_off = temp_dir("preroll-off");
    let dir_on = temp_dir("preroll-on");
    let frames: Vec<(ColorInfo, i64)> = (0..=8).map(|step| (sdr, step * SEC)).collect();

    let captured_off = Rc::new(RefCell::new(None));
    let mut parts_off = fake_parts_with_saver(
        FakeSource::new(frames.clone()),
        Box::new({
            let slot = Rc::clone(&captured_off);
            move |_ring, _newest, req| {
                *slot.borrow_mut() = Some(req.replay_ns);
                Ok(fake_saved_clip(req))
            }
        }),
    );
    parts_off.segment_factory = Box::new(|path, _| Ok(Box::new(FakeSegment::with_file(path))));
    let mut cfg_off = config(dir_off, 10 * SEC);
    cfg_off.record_preroll = false;
    let mut p_off = Pipeline::start(cfg_off, parts_off).unwrap();
    for _ in 0..5 {
        p_off.tick().unwrap();
    }
    p_off.set_recording(true).unwrap();
    for _ in 5..=8 {
        p_off.tick().unwrap();
    }
    p_off.finish_recording().unwrap();
    let dur_off = captured_off.borrow().unwrap();
    assert_eq!(dur_off, 4 * SEC, "without preroll recording starts at newest_ns");

    let captured_on = Rc::new(RefCell::new(None));
    let mut parts_on = fake_parts_with_saver(
        FakeSource::new(frames),
        Box::new({
            let slot = Rc::clone(&captured_on);
            move |_ring, _newest, req| {
                *slot.borrow_mut() = Some(req.replay_ns);
                Ok(fake_saved_clip(req))
            }
        }),
    );
    parts_on.segment_factory = Box::new(|path, _| Ok(Box::new(FakeSegment::with_file(path))));
    let mut cfg_on = config(dir_on, 10 * SEC);
    cfg_on.record_preroll = true;
    let mut p_on = Pipeline::start(cfg_on, parts_on).unwrap();
    for _ in 0..5 {
        p_on.tick().unwrap();
    }
    p_on.set_recording(true).unwrap();
    for _ in 5..=8 {
        p_on.tick().unwrap();
    }
    p_on.finish_recording().unwrap();
    let dur_on = captured_on.borrow().unwrap();
    assert_eq!(dur_on, 8 * SEC, "with preroll recording includes preceding buffer");
}

#[test]
fn snapshot_buffer_readonly_does_not_seal_or_mutate_ring() {
    let sdr = ColorInfo::sdr_709();
    let dir = temp_dir("peek-readonly");
    let frames: Vec<(ColorInfo, i64)> = (0..5).map(|step| (sdr, step * SEC)).collect();
    let mut parts = fake_parts(FakeSource::new(frames));
    parts.segment_factory = Box::new(|path, _| Ok(Box::new(FakeSegment::with_file(path))));

    let mut pipeline = Pipeline::start(config(dir.clone(), 10 * SEC), parts).unwrap();
    // Feed 3 frames (0s, 1s, 2s) -> segments 0..1s and 1..2s are sealed in the ring.
    for _ in 0..3 {
        pipeline.tick().unwrap();
    }
    let count_before = pipeline.ring().segments().len();
    assert!(count_before >= 1);

    let snap = pipeline
        .snapshot_buffer_readonly(dir.join(".cache"), "peek".to_string())
        .expect("readonly peek snapshot");
    assert_eq!(
        pipeline.ring().segments().len(),
        count_before,
        "readonly peek must not seal or add segments"
    );
    assert_eq!(snap.ring.segments().len(), count_before);
}

#[test]
fn pipeline_start_cleans_up_stale_segments_but_keeps_other_files() {
    let dir = temp_dir("stale-cleanup");
    let stale = dir.join("seg-000099.mkv");
    let keep = dir.join("notes.txt");
    std::fs::write(&stale, b"stale").unwrap();
    std::fs::write(&keep, b"keep").unwrap();

    let _pipeline = Pipeline::start(
        config(dir.clone(), 10 * SEC),
        fake_parts(FakeSource::new(vec![(ColorInfo::sdr_709(), 0)])),
    )
    .expect("pipeline starts");

    assert!(!stale.exists(), "orphaned seg-*.mkv must be removed on startup");
    assert!(keep.exists(), "unrelated files in buffer_dir must not be deleted");
}
