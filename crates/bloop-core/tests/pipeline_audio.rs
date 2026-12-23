//! End-to-end pipeline audio tests: multi-stem Opus muxing, segment rotation,
//! `save_now` sealing, and mid-capture device loss + recovery without halting
//! video capture.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr;
use std::sync::{Arc, Mutex};

use bloop_core::audio::{
    AudioChunk, AudioSource, AudioSourceError, StemKind, MASTER_SAMPLE_RATE, NS_PER_SEC,
};
use bloop_core::color::ColorInfo;
use bloop_core::encode::{EncodeError, EncoderConfig, Frame, FrameHandle, GpuFormat, VideoEncoder};
use bloop_core::mux::{MuxConfig, MuxError, SegmentWriter};
use bloop_core::pipeline::{
    AudioEvent, FrameSource, FrameSourceError, Pipeline, PipelineConfig, PipelineParts,
    SegmentFile, State, TickOutcome,
};
use bloop_core::save::{save_clip, SaveRequest};
use ffmpeg_next::Rescale;

const SEC: i64 = 1_000_000_000;

fn ffmpeg() -> String {
    std::env::var("FFMPEG_PATH").unwrap_or_else(|_| "ffmpeg".to_string())
}

fn ffprobe() -> String {
    std::env::var("FFPROBE_PATH").unwrap_or_else(|_| "ffprobe".to_string())
}

fn workdir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("bloop-pipe-audio-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create test workdir");
    dir
}

/// Generate a 4-second 10-bit HEVC source with deterministic 1 s keyframes.
fn generate_video_source(path: &Path) {
    let output = Command::new(ffmpeg())
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=30:duration=4",
            "-pix_fmt",
            "yuv420p10le",
            "-c:v",
            "libx265",
            "-x265-params",
            "log-level=error:keyint=30:min-keyint=30:scenecut=0:open-gop=0:bframes=0",
            "-color_primaries",
            "bt2020",
            "-color_trc",
            "smpte2084",
            "-colorspace",
            "bt2020nc",
            "-color_range",
            "tv",
        ])
        .arg(path)
        .output()
        .expect("run ffmpeg");
    assert!(
        output.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

struct LoadedStream {
    params: ffmpeg_next::codec::Parameters,
    packets: Vec<(ffmpeg_next::Packet, i64)>,
}

fn load_video_packets(path: &Path) -> LoadedStream {
    let _ = ffmpeg_next::init();
    let mut input = ffmpeg_next::format::input(path).expect("open source mkv");
    let (v_idx, params, tb) = {
        let s = input.stream(0).expect("video stream");
        (s.index(), s.parameters(), s.time_base())
    };
    let mut packets = Vec::new();
    for (stream, mut pkt) in input.packets() {
        if stream.index() != v_idx {
            continue;
        }
        let Some(pts) = pkt.pts() else { continue };
        let pts_ns = pts.rescale(tb, ffmpeg_next::Rational(1, 1_000_000_000));
        let dts_ns = pkt
            .dts()
            .map(|d| d.rescale(tb, ffmpeg_next::Rational(1, 1_000_000_000)))
            .unwrap_or(pts_ns);
        pkt.set_pts(Some(pts_ns));
        pkt.set_dts(Some(dts_ns));
        pkt.set_duration(
            pkt.duration()
                .rescale(tb, ffmpeg_next::Rational(1, 1_000_000_000)),
        );
        pkt.set_time_base(ffmpeg_next::Rational(1, 1_000_000_000));
        pkt.set_stream(0);
        packets.push((pkt, pts_ns));
    }
    LoadedStream { params, packets }
}

struct ReplayFrameSource {
    color: ColorInfo,
    timestamps_ns: RefCell<VecDeque<i64>>,
}

impl ReplayFrameSource {
    fn new(color: ColorInfo, packets: &[(ffmpeg_next::Packet, i64)]) -> Self {
        Self {
            color,
            timestamps_ns: RefCell::new(packets.iter().map(|(_, pts)| *pts).collect()),
        }
    }
}

impl FrameSource for ReplayFrameSource {
    fn display_color(&self) -> ColorInfo {
        self.color
    }

    fn next_frame(&self) -> Result<Option<Frame>, FrameSourceError> {
        Ok(self
            .timestamps_ns
            .borrow_mut()
            .pop_front()
            .map(|pts_ns| Frame {
                pts_ns,
                handle: FrameHandle {
                    raw: ptr::null_mut(),
                    device: ptr::null_mut(),
                    width: 320,
                    height: 240,
                    format: GpuFormat::P010,
                    owner: None,
                },
            }))
    }
}

/// Replay real pre-encoded HEVC packets from `generate_video_source` inside `Pipeline`.
struct ReplayEncoder {
    params: ffmpeg_next::codec::Parameters,
    packets: VecDeque<ffmpeg_next::Packet>,
    pending: Vec<ffmpeg_next::Packet>,
}

impl VideoEncoder for ReplayEncoder {
    fn submit(&mut self, _frame: &Frame) -> Result<(), EncodeError> {
        if let Some(pkt) = self.packets.pop_front() {
            self.pending.push(pkt);
        }
        Ok(())
    }

    fn drain_into(
        &mut self,
        sink: &mut dyn FnMut(&ffmpeg_next::Packet) -> Result<(), MuxError>,
    ) -> Result<(), EncodeError> {
        for pkt in self.pending.drain(..) {
            sink(&pkt).map_err(EncodeError::Mux)?;
        }
        Ok(())
    }

    fn stream_params(&self) -> &ffmpeg_next::codec::Parameters {
        &self.params
    }
}

#[derive(Default)]
struct MockControl {
    scripted: VecDeque<Result<Vec<AudioChunk>, AudioSourceError>>,
    reconnect_succeeds: bool,
    reconnect_calls: usize,
}

struct ScriptedAudioSource {
    kind: StemKind,
    ctrl: Arc<Mutex<MockControl>>,
}

impl AudioSource for ScriptedAudioSource {
    fn kind(&self) -> &StemKind {
        &self.kind
    }

    fn drain_chunks(&mut self) -> Result<Vec<AudioChunk>, AudioSourceError> {
        let mut guard = self.ctrl.lock().unwrap();
        guard.scripted.pop_front().unwrap_or(Ok(Vec::new()))
    }

    fn reconnect(&mut self) -> Result<(), AudioSourceError> {
        let mut guard = self.ctrl.lock().unwrap();
        guard.reconnect_calls += 1;
        if guard.reconnect_succeeds {
            Ok(())
        } else {
            Err(AudioSourceError::Unavailable)
        }
    }
}

fn tone_chunk(pts_ns: i64, duration_ms: i64, freq_hz: f32) -> AudioChunk {
    let frames = (MASTER_SAMPLE_RATE as i64 * duration_ms / 1_000) as usize;
    let mut samples = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        let v = (2.0 * std::f32::consts::PI * freq_hz * i as f32 / MASTER_SAMPLE_RATE as f32).sin()
            * 0.25;
        samples.push(v);
        samples.push(v);
    }
    AudioChunk {
        pts_ns,
        samples,
        sample_rate: MASTER_SAMPLE_RATE,
        channels: 2,
    }
}

#[test]
fn pipeline_muxes_multiple_stems_rotates_and_saves_playable_mkv() {
    let dir = workdir("multi-stem");
    let src_mkv = dir.join("src.mkv");
    generate_video_source(&src_mkv);
    let loaded = load_video_packets(&src_mkv);
    let color = ColorInfo::hdr_pq_2020(1000.0);

    let frame_source = ReplayFrameSource::new(color, &loaded.packets);
    let frame_count = loaded.packets.len();
    let params = loaded.params.clone();
    let video_packets: VecDeque<ffmpeg_next::Packet> =
        loaded.packets.into_iter().map(|(pkt, _)| pkt).collect();

    // Feed 100ms audio chunks every 3 video frames (30fps video -> 3 frames = 100ms).
    let sys_ctrl = Arc::new(Mutex::new(MockControl::default()));
    let mic_ctrl = Arc::new(Mutex::new(MockControl::default()));
    for i in 0..frame_count {
        let pts_ns = i as i64 * NS_PER_SEC / 30;
        if i.is_multiple_of(3) {
            sys_ctrl
                .lock()
                .unwrap()
                .scripted
                .push_back(Ok(vec![tone_chunk(pts_ns, 100, 440.0)]));
            mic_ctrl
                .lock()
                .unwrap()
                .scripted
                .push_back(Ok(vec![tone_chunk(pts_ns, 100, 880.0)]));
        } else {
            sys_ctrl.lock().unwrap().scripted.push_back(Ok(Vec::new()));
            mic_ctrl.lock().unwrap().scripted.push_back(Ok(Vec::new()));
        }
    }

    let video_cell = Arc::new(Mutex::new(Some((params, video_packets))));
    let parts = PipelineParts {
        source: Box::new(frame_source),
        audio_sources: vec![
            Box::new(ScriptedAudioSource {
                kind: StemKind::System,
                ctrl: Arc::clone(&sys_ctrl),
            }),
            Box::new(ScriptedAudioSource {
                kind: StemKind::Mic,
                ctrl: Arc::clone(&mic_ctrl),
            }),
        ],
        encoder_factory: Box::new(move |_cfg: &EncoderConfig| {
            let (params, packets) = video_cell
                .lock()
                .unwrap()
                .take()
                .expect("single session expected");
            Ok(Box::new(ReplayEncoder {
                params,
                packets,
                pending: Vec::new(),
            }) as Box<dyn VideoEncoder>)
        }),
        segment_factory: Box::new(|path: &Path, cfg: &MuxConfig| {
            Ok(
                Box::new(SegmentWriter::create(path.to_path_buf(), cfg.clone())?)
                    as Box<dyn SegmentFile>,
            )
        }),
        saver: Box::new(save_clip),
    };

    let mut pipeline = Pipeline::start(
        PipelineConfig {
            display_id: 0,
            replay_ns: 10 * SEC,
            output_dir: dir.join("clips"),
            sidecar_dir: None,
            buffer_dir: dir.join("buffer"),
            keyframe_interval_s: 1,
            bitrate_bps: 8_000_000,
            cap_fps: None,
            segment_ns: 2 * SEC, // Forces a mid-run segment rotation at t=2s.
            record_preroll: false,
            merge_audio_tracks: false,
            audio_stem_gains: Vec::new(),
        encoder_load: bloop_core::encode::EncoderLoad::Balanced,
        },
        parts,
    )
    .expect("pipeline starts");

    // Feed first 90 frames (0..3s) -> triggers segment rotation at 2s.
    for _ in 0..90 {
        let outcome = pipeline.tick().expect("tick succeeds");
        assert_eq!(outcome, TickOutcome::Delivered);
    }

    // Trigger save_now mid-stream, sealing the segment, then keep feeding 3..4s.
    let clip_one = pipeline
        .save_now(&SaveRequest {
            replay_ns: 10 * SEC,
            dest_dir: dir.join("clips"),
            filename_stem: "first".to_string(),
            sidecar_dir: None,
            game: None,
            exe_name: None,
        })
        .expect("first save succeeds");

    for _ in 90..frame_count {
        let outcome = pipeline.tick().expect("post-save tick succeeds");
        assert_eq!(outcome, TickOutcome::Delivered);
    }

    let clip_two = pipeline
        .save_now(&SaveRequest {
            replay_ns: 10 * SEC,
            dest_dir: dir.join("clips"),
            filename_stem: "second".to_string(),
            sidecar_dir: None,
            game: None,
            exe_name: None,
        })
        .expect("second save succeeds");

    for clip in [&clip_one, &clip_two] {
        let probe = Command::new(ffprobe())
            .args([
                "-v",
                "error",
                "-show_streams",
                "-of",
                "default=noprint_wrappers=1",
            ])
            .arg(&clip.path)
            .output()
            .expect("run ffprobe");
        assert!(probe.status.success());
        let text = String::from_utf8_lossy(&probe.stdout);
        let codecs: Vec<&str> = text
            .lines()
            .filter_map(|line| line.strip_prefix("codec_name="))
            .collect();
        assert_eq!(codecs, vec!["hevc", "opus", "opus"]);
        assert!(text.contains("TAG:title=System"));
        assert!(text.contains("TAG:title=Mic"));

        let decode = Command::new(ffmpeg())
            .args(["-v", "error", "-i"])
            .arg(&clip.path)
            .args(["-f", "null", "-"])
            .output()
            .expect("run ffmpeg decode");
        assert_eq!(decode.status.code(), Some(0));
        assert!(
            decode.stderr.is_empty(),
            "decode errors on {}: {}",
            clip.path.display(),
            String::from_utf8_lossy(&decode.stderr)
        );
    }
}

#[test]
fn device_loss_pads_silence_and_restores_without_stopping_capture() {
    let dir = workdir("device-loss");
    let src_mkv = dir.join("src.mkv");
    generate_video_source(&src_mkv);
    let loaded = load_video_packets(&src_mkv);
    let color = ColorInfo::hdr_pq_2020(1000.0);

    let frame_source = ReplayFrameSource::new(color, &loaded.packets);
    let frame_count = loaded.packets.len();
    let params = loaded.params.clone();
    let video_packets: VecDeque<ffmpeg_next::Packet> =
        loaded.packets.into_iter().map(|(pkt, _)| pkt).collect();

    let mic_ctrl = Arc::new(Mutex::new(MockControl {
        reconnect_succeeds: true,
        ..MockControl::default()
    }));

    for i in 0..frame_count {
        let pts_ns = i as i64 * NS_PER_SEC / 30;
        let mut guard = mic_ctrl.lock().unwrap();
        if i == 30 {
            // At t=1.0s, unplug the microphone for 1.5s (frames 30..75), then resume at 2.5s.
            guard.scripted.push_back(Err(AudioSourceError::DeviceLost));
        } else if !(30..75).contains(&i) {
            if i.is_multiple_of(3) {
                guard
                    .scripted
                    .push_back(Ok(vec![tone_chunk(pts_ns, 100, 440.0)]));
            } else {
                guard.scripted.push_back(Ok(Vec::new()));
            }
        } else {
            guard.scripted.push_back(Ok(Vec::new()));
        }
    }

    let video_cell = Arc::new(Mutex::new(Some((params, video_packets))));
    let parts = PipelineParts {
        source: Box::new(frame_source),
        audio_sources: vec![Box::new(ScriptedAudioSource {
            kind: StemKind::Mic,
            ctrl: Arc::clone(&mic_ctrl),
        })],
        encoder_factory: Box::new(move |_cfg: &EncoderConfig| {
            let (params, packets) = video_cell
                .lock()
                .unwrap()
                .take()
                .expect("single session expected");
            Ok(Box::new(ReplayEncoder {
                params,
                packets,
                pending: Vec::new(),
            }) as Box<dyn VideoEncoder>)
        }),
        segment_factory: Box::new(|path: &Path, cfg: &MuxConfig| {
            Ok(
                Box::new(SegmentWriter::create(path.to_path_buf(), cfg.clone())?)
                    as Box<dyn SegmentFile>,
            )
        }),
        saver: Box::new(save_clip),
    };

    let mut pipeline = Pipeline::start(
        PipelineConfig {
            display_id: 0,
            replay_ns: 10 * SEC,
            output_dir: dir.join("clips"),
            sidecar_dir: None,
            buffer_dir: dir.join("buffer"),
            keyframe_interval_s: 1,
            bitrate_bps: 8_000_000,
            cap_fps: None,
            segment_ns: 10 * SEC,
            record_preroll: false,
            merge_audio_tracks: false,
            audio_stem_gains: Vec::new(),
        encoder_load: bloop_core::encode::EncoderLoad::Balanced,
        },
        parts,
    )
    .expect("pipeline starts");

    let mut events = Vec::new();
    for i in 0..frame_count {
        if i == 60 {
            // Re-enable reconnect before the 1s reconnect timer fires (at t=2.0s).
            mic_ctrl.lock().unwrap().reconnect_succeeds = true;
        } else if i == 30 {
            mic_ctrl.lock().unwrap().reconnect_succeeds = false;
        }
        let outcome = pipeline
            .tick()
            .expect("device loss must never fail pipeline");
        assert_eq!(outcome, TickOutcome::Delivered);
        assert!(matches!(pipeline.state(), State::Buffering));
        events.extend(pipeline.take_audio_events());
    }

    assert!(
        events.contains(&AudioEvent::DeviceLost(StemKind::Mic)),
        "expected DeviceLost event, got {events:?}"
    );
    assert!(
        events.contains(&AudioEvent::Restored(StemKind::Mic)),
        "expected Restored event, got {events:?}"
    );
    assert!(pipeline.audio_statuses()[0].active);

    let saved = pipeline
        .save_now(&SaveRequest {
            replay_ns: 10 * SEC,
            dest_dir: dir.join("clips"),
            filename_stem: "recovered".to_string(),
            sidecar_dir: None,
            game: None,
            exe_name: None,
        })
        .expect("save succeeds after device loss");

    let decode = Command::new(ffmpeg())
        .args(["-v", "error", "-i"])
        .arg(&saved.path)
        .args(["-f", "null", "-"])
        .output()
        .expect("run ffmpeg decode");
    assert_eq!(decode.status.code(), Some(0));
    assert!(
        decode.stderr.is_empty(),
        "decode errors after device loss: {}",
        String::from_utf8_lossy(&decode.stderr)
    );
}

fn goertzel_magnitude(samples: &[f32], sample_rate: f64, target_hz: f64) -> f64 {
    let n = samples.len();
    if n == 0 {
        return 0.0;
    }
    let omega = 2.0 * std::f64::consts::PI * target_hz / sample_rate;
    let coeff = 2.0 * omega.cos();
    let mut s_prev = 0.0_f64;
    let mut s_prev2 = 0.0_f64;
    for &x in samples {
        let s = f64::from(x) + coeff * s_prev - s_prev2;
        s_prev2 = s_prev;
        s_prev = s;
    }
    let power = s_prev2 * s_prev2 + s_prev * s_prev - coeff * s_prev * s_prev2;
    power.max(0.0).sqrt() / n as f64
}

#[test]
fn pipeline_merges_multiple_stems_into_single_playable_mkv() {
    let dir = workdir("merged-multi-stem");
    let src_mkv = dir.join("src.mkv");
    generate_video_source(&src_mkv);
    let loaded = load_video_packets(&src_mkv);
    let color = ColorInfo::hdr_pq_2020(1000.0);

    let frame_source = ReplayFrameSource::new(color, &loaded.packets);
    let frame_count = loaded.packets.len();
    let params = loaded.params.clone();
    let video_packets: VecDeque<ffmpeg_next::Packet> =
        loaded.packets.into_iter().map(|(pkt, _)| pkt).collect();

    let sys_ctrl = Arc::new(Mutex::new(MockControl::default()));
    let mic_ctrl = Arc::new(Mutex::new(MockControl::default()));
    for i in 0..frame_count {
        let pts_ns = i as i64 * NS_PER_SEC / 30;
        if i.is_multiple_of(3) {
            sys_ctrl
                .lock()
                .unwrap()
                .scripted
                .push_back(Ok(vec![tone_chunk(pts_ns, 100, 440.0)]));
            mic_ctrl
                .lock()
                .unwrap()
                .scripted
                .push_back(Ok(vec![tone_chunk(pts_ns, 100, 880.0)]));
        } else {
            sys_ctrl.lock().unwrap().scripted.push_back(Ok(Vec::new()));
            mic_ctrl.lock().unwrap().scripted.push_back(Ok(Vec::new()));
        }
    }

    let video_cell = Arc::new(Mutex::new(Some((params, video_packets))));
    let parts = PipelineParts {
        source: Box::new(frame_source),
        audio_sources: vec![
            Box::new(ScriptedAudioSource {
                kind: StemKind::System,
                ctrl: Arc::clone(&sys_ctrl),
            }),
            Box::new(ScriptedAudioSource {
                kind: StemKind::Mic,
                ctrl: Arc::clone(&mic_ctrl),
            }),
        ],
        encoder_factory: Box::new(move |_cfg: &EncoderConfig| {
            let (params, packets) = video_cell
                .lock()
                .unwrap()
                .take()
                .expect("single session expected");
            Ok(Box::new(ReplayEncoder {
                params,
                packets,
                pending: Vec::new(),
            }) as Box<dyn VideoEncoder>)
        }),
        segment_factory: Box::new(|path: &Path, cfg: &MuxConfig| {
            Ok(
                Box::new(SegmentWriter::create(path.to_path_buf(), cfg.clone())?)
                    as Box<dyn SegmentFile>,
            )
        }),
        saver: Box::new(save_clip),
    };

    let mut pipeline = Pipeline::start(
        PipelineConfig {
            display_id: 0,
            replay_ns: 10 * SEC,
            output_dir: dir.join("clips"),
            sidecar_dir: None,
            buffer_dir: dir.join("buffer"),
            keyframe_interval_s: 1,
            bitrate_bps: 8_000_000,
            cap_fps: None,
            segment_ns: 2 * SEC,
            record_preroll: false,
            merge_audio_tracks: true,
            audio_stem_gains: vec![1.0, 1.0],
            encoder_load: bloop_core::encode::EncoderLoad::Balanced,
        },
        parts,
    )
    .expect("pipeline starts");

    for _ in 0..90 {
        assert_eq!(pipeline.tick().expect("tick succeeds"), TickOutcome::Delivered);
    }

    let clip_one = pipeline
        .save_now(&SaveRequest {
            replay_ns: 10 * SEC,
            dest_dir: dir.join("clips"),
            filename_stem: "merged-first".to_string(),
            sidecar_dir: None,
            game: None,
            exe_name: None,
        })
        .expect("first save succeeds");

    for _ in 90..frame_count {
        assert_eq!(
            pipeline.tick().expect("post-save tick succeeds"),
            TickOutcome::Delivered
        );
    }

    let clip_two = pipeline
        .save_now(&SaveRequest {
            replay_ns: 10 * SEC,
            dest_dir: dir.join("clips"),
            filename_stem: "merged-second".to_string(),
            sidecar_dir: None,
            game: None,
            exe_name: None,
        })
        .expect("second save succeeds");

    for clip in [&clip_one, &clip_two] {
        let probe = Command::new(ffprobe())
            .args([
                "-v",
                "error",
                "-show_streams",
                "-of",
                "default=noprint_wrappers=1",
            ])
            .arg(&clip.path)
            .output()
            .expect("run ffprobe");
        assert!(probe.status.success());
        let text = String::from_utf8_lossy(&probe.stdout);
        let codecs: Vec<&str> = text
            .lines()
            .filter_map(|line| line.strip_prefix("codec_name="))
            .collect();
        assert_eq!(codecs, vec!["hevc", "opus"]);
        assert!(text.contains("TAG:title=Mix"));

        let decode = Command::new(ffmpeg())
            .args(["-v", "error", "-i"])
            .arg(&clip.path)
            .args(["-f", "null", "-"])
            .output()
            .expect("run ffmpeg decode");
        assert_eq!(decode.status.code(), Some(0));
        assert!(
            decode.stderr.is_empty(),
            "decode errors on {}: {}",
            clip.path.display(),
            String::from_utf8_lossy(&decode.stderr)
        );
    }

    let pcm_out = Command::new(ffmpeg())
        .args(["-v", "error", "-i"])
        .arg(&clip_two.path)
        .args(["-f", "f32le", "-ac", "1", "-ar", "48000", "pipe:1"])
        .output()
        .expect("decode merged audio to f32le");
    assert!(pcm_out.status.success());
    let samples: Vec<f32> = pcm_out
        .stdout
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect();
    assert!(!samples.is_empty(), "decoded merged audio should not be empty");
    let mag_440 = goertzel_magnitude(&samples, 48_000.0, 440.0);
    let mag_880 = goertzel_magnitude(&samples, 48_000.0, 880.0);
    let mag_660 = goertzel_magnitude(&samples, 48_000.0, 660.0);
    assert!(
        mag_440 > 0.02 && mag_880 > 0.02,
        "expected both 440Hz ({mag_440}) and 880Hz ({mag_880}) in merged audio (noise floor 660Hz={mag_660})"
    );
    assert!(
        mag_440 > mag_660 * 5.0 && mag_880 > mag_660 * 5.0,
        "expected tones well above noise floor: 440Hz={mag_440}, 880Hz={mag_880}, 660Hz={mag_660}"
    );
}

#[test]
fn merged_audio_survives_single_stem_device_loss() {
    let dir = workdir("merged-device-loss");
    let src_mkv = dir.join("src.mkv");
    generate_video_source(&src_mkv);
    let loaded = load_video_packets(&src_mkv);
    let color = ColorInfo::hdr_pq_2020(1000.0);

    let frame_source = ReplayFrameSource::new(color, &loaded.packets);
    let frame_count = loaded.packets.len();
    let params = loaded.params.clone();
    let video_packets: VecDeque<ffmpeg_next::Packet> =
        loaded.packets.into_iter().map(|(pkt, _)| pkt).collect();

    let sys_ctrl = Arc::new(Mutex::new(MockControl::default()));
    let mic_ctrl = Arc::new(Mutex::new(MockControl {
        reconnect_succeeds: true,
        ..MockControl::default()
    }));

    for i in 0..frame_count {
        let pts_ns = i as i64 * NS_PER_SEC / 30;
        if i.is_multiple_of(3) {
            sys_ctrl
                .lock()
                .unwrap()
                .scripted
                .push_back(Ok(vec![tone_chunk(pts_ns, 100, 440.0)]));
        } else {
            sys_ctrl.lock().unwrap().scripted.push_back(Ok(Vec::new()));
        }

        let mut guard = mic_ctrl.lock().unwrap();
        if i == 30 {
            guard.scripted.push_back(Err(AudioSourceError::DeviceLost));
        } else if !(30..75).contains(&i) {
            if i.is_multiple_of(3) {
                guard
                    .scripted
                    .push_back(Ok(vec![tone_chunk(pts_ns, 100, 880.0)]));
            } else {
                guard.scripted.push_back(Ok(Vec::new()));
            }
        } else {
            guard.scripted.push_back(Ok(Vec::new()));
        }
    }

    let video_cell = Arc::new(Mutex::new(Some((params, video_packets))));
    let parts = PipelineParts {
        source: Box::new(frame_source),
        audio_sources: vec![
            Box::new(ScriptedAudioSource {
                kind: StemKind::System,
                ctrl: Arc::clone(&sys_ctrl),
            }),
            Box::new(ScriptedAudioSource {
                kind: StemKind::Mic,
                ctrl: Arc::clone(&mic_ctrl),
            }),
        ],
        encoder_factory: Box::new(move |_cfg: &EncoderConfig| {
            let (params, packets) = video_cell
                .lock()
                .unwrap()
                .take()
                .expect("single session expected");
            Ok(Box::new(ReplayEncoder {
                params,
                packets,
                pending: Vec::new(),
            }) as Box<dyn VideoEncoder>)
        }),
        segment_factory: Box::new(|path: &Path, cfg: &MuxConfig| {
            Ok(
                Box::new(SegmentWriter::create(path.to_path_buf(), cfg.clone())?)
                    as Box<dyn SegmentFile>,
            )
        }),
        saver: Box::new(save_clip),
    };

    let mut pipeline = Pipeline::start(
        PipelineConfig {
            display_id: 0,
            replay_ns: 10 * SEC,
            output_dir: dir.join("clips"),
            sidecar_dir: None,
            buffer_dir: dir.join("buffer"),
            keyframe_interval_s: 1,
            bitrate_bps: 8_000_000,
            cap_fps: None,
            segment_ns: 10 * SEC,
            record_preroll: false,
            merge_audio_tracks: true,
            audio_stem_gains: vec![1.0, 1.0],
            encoder_load: bloop_core::encode::EncoderLoad::Balanced,
        },
        parts,
    )
    .expect("pipeline starts");

    let mut events = Vec::new();
    for i in 0..frame_count {
        if i == 60 {
            mic_ctrl.lock().unwrap().reconnect_succeeds = true;
        } else if i == 30 {
            mic_ctrl.lock().unwrap().reconnect_succeeds = false;
        }
        let outcome = pipeline
            .tick()
            .expect("device loss must never fail merged-audio pipeline");
        assert_eq!(outcome, TickOutcome::Delivered);
        assert!(matches!(pipeline.state(), State::Buffering));
        events.extend(pipeline.take_audio_events());
    }

    assert!(events.contains(&AudioEvent::DeviceLost(StemKind::Mic)));
    assert!(events.contains(&AudioEvent::Restored(StemKind::Mic)));

    let saved = pipeline
        .save_now(&SaveRequest {
            replay_ns: 10 * SEC,
            dest_dir: dir.join("clips"),
            filename_stem: "merged-recovered".to_string(),
            sidecar_dir: None,
            game: None,
            exe_name: None,
        })
        .expect("save succeeds after device loss");

    let probe = Command::new(ffprobe())
        .args([
            "-v",
            "error",
            "-show_streams",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(&saved.path)
        .output()
        .expect("run ffprobe");
    assert!(probe.status.success());
    let text = String::from_utf8_lossy(&probe.stdout);
    let codecs: Vec<&str> = text
        .lines()
        .filter_map(|line| line.strip_prefix("codec_name="))
        .collect();
    assert_eq!(codecs, vec!["hevc", "opus"]);
    assert!(text.contains("TAG:title=Mix"));

    let decode = Command::new(ffmpeg())
        .args(["-v", "error", "-i"])
        .arg(&saved.path)
        .args(["-f", "null", "-"])
        .output()
        .expect("run ffmpeg decode");
    assert_eq!(decode.status.code(), Some(0));
    assert!(
        decode.stderr.is_empty(),
        "decode errors after device loss: {}",
        String::from_utf8_lossy(&decode.stderr)
    );
}
