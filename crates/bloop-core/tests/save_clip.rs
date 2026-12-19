//! Saving must produce one playable, correctly tagged clip from the segments the
//! ring already holds, and must never invent colour metadata.

use std::path::{Path, PathBuf};
use std::process::Command;

use bloop_core::color::ColorInfo;
use bloop_core::mux::{MuxConfig, SegmentWriter};
use bloop_core::ring::{RingIndex, Segment};
use bloop_core::save::{save_clip, SaveError, SaveRequest};
use ffmpeg_next::Rescale;

const MS: i64 = 1_000_000;

/// Path to `ffmpeg`, overridable for builds that are not on PATH.
fn ffmpeg() -> String {
    std::env::var("FFMPEG_PATH").unwrap_or_else(|_| "ffmpeg".to_string())
}

/// Path to `ffprobe`, overridable for builds that are not on PATH.
fn ffprobe() -> String {
    std::env::var("FFPROBE_PATH").unwrap_or_else(|_| "ffprobe".to_string())
}

/// A fresh directory for one test.
fn workdir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("bloop-save-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create test directory");
    dir
}

/// Where the test buffer keeps its segments.
fn buffer(dir: &Path) -> PathBuf {
    let buffer = dir.join("buffer");
    std::fs::create_dir_all(&buffer).expect("create buffer directory");
    buffer
}

/// Generate a clean 4-second 10-bit HDR source with one keyframe per second.
fn generate_source(path: &Path) {
    generate_source_of(path, "4");
}

/// Generate a clean `duration`-long 10-bit HDR source with one keyframe per second.
///
/// A source must be encoded as a complete stream: cutting it at an arbitrary
/// point would leave the last few B-frames referencing a frame that was cut
/// away, and the decoder would rightly complain.
fn generate_source_of(path: &Path, duration: &str) {
    let output = Command::new(ffmpeg())
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc2=size=320x240:rate=30:duration={duration}"),
            "-pix_fmt",
            "yuv420p10le",
            "-c:v",
            "libx265",
            "-x265-params",
            "log-level=error:keyint=30:min-keyint=30:scenecut=0:open-gop=0",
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
        .unwrap_or_else(|error| panic!("could not run `{}`: {error}", ffmpeg()));
    assert!(
        output.status.success(),
        "ffmpeg failed to generate the source: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Split the source into segment files of `[from_ms, to_ms)` and index them.
fn segments_from_source(src: &Path, dir: &Path, cuts: &[(i64, i64)]) -> Vec<Segment> {
    let _ = ffmpeg_next::init();
    let color = ColorInfo::hdr_pq_2020(1000.0);

    cuts.iter()
        .enumerate()
        .map(|(position, (from_ms, to_ms))| {
            // Each cut reads the source from the start: one pass cannot serve
            // two disjoint windows.
            let mut input = ffmpeg_next::format::input(src).expect("open the generated source");
            let (index, params, time_base) = {
                let stream = input.stream(0).expect("the source has a video stream");
                (stream.index(), stream.parameters(), stream.time_base())
            };

            let path = dir.join(format!("seg-{position:04}.mkv"));
            let mut writer = SegmentWriter::create(
                path.clone(),
                MuxConfig {
                    color,
                    params: params.clone(),
                    time_base,
                    audio: Vec::new(),
                },
            )
            .expect("create segment");

            let mut first_ns = None;
            let mut last_ns = None;
            for (stream, packet) in input.packets() {
                if stream.index() != index {
                    continue;
                }
                let pts_ns = packet
                    .pts()
                    .expect("the source has timestamps")
                    .rescale(time_base, ffmpeg_next::Rational(1, 1_000_000_000));
                if pts_ns < from_ms * MS || pts_ns >= to_ms * MS {
                    continue;
                }
                first_ns.get_or_insert(pts_ns);
                // nd_ns is the newest frame's timestamp, not the timestamp of
                // the packet that happened to be read last: B-frames arrive out of
                // presentation order.
                last_ns = Some(last_ns.map_or(pts_ns, |last: i64| last.max(pts_ns)));
                writer.write_packet(&packet).expect("write packet");
            }

            let keyframes_ns = writer.keyframes_ns().to_vec();
            let bytes = writer.finalize().expect("finalize segment");
            Segment {
                index: position as u64,
                path,
                start_ns: first_ns.expect("the cut contains frames"),
                end_ns: last_ns.expect("the cut contains frames"),
                keyframes_ns,
                bytes,
                color,
                retained: false,
            }
        })
        .collect()
}

/// Probe the first video stream of a clip.
fn probe_stream(path: &Path) -> String {
    let output = Command::new(ffprobe())
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_streams",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .unwrap_or_else(|error| panic!("could not run `{}`: {error}", ffprobe()));
    assert!(
        output.status.success(),
        "ffprobe failed on {}: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("ffprobe json is utf-8")
}

/// The clip's duration in seconds, from ffprobe.
fn duration_s(path: &Path) -> f64 {
    let output = Command::new(ffprobe())
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=nw=1:nk=1",
        ])
        .arg(path)
        .output()
        .expect("run ffprobe");
    String::from_utf8(output.stdout)
        .expect("duration is utf-8")
        .trim()
        .parse()
        .expect("duration is a number")
}

/// Every packet's keyframe flag and pts, in input order.
fn frame_count(path: &Path) -> u64 {
    let output = Command::new(ffprobe())
        .args([
            "-v",
            "error",
            "-count_frames",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=nb_read_frames",
            "-of",
            "default=nw=1:nk=1",
        ])
        .arg(path)
        .output()
        .expect("run ffprobe");
    String::from_utf8(output.stdout)
        .expect("count is utf-8")
        .trim()
        .parse()
        .expect("count is a number")
}

/// Decode the whole clip and report whether anything complained.
fn decodes_cleanly(path: &Path) -> bool {
    let output = Command::new(ffmpeg())
        .args(["-hide_banner", "-v", "error", "-i"])
        .arg(path)
        .args(["-f", "null", "-"])
        .output()
        .expect("run ffmpeg");
    output.status.success() && output.stderr.is_empty()
}

/// Read `"key": "value"` out of flat ffprobe JSON.
fn json_string(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":");
    let rest = &json[json.find(&needle)? + needle.len()..];
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('"')?;
    Some(rest[..rest.find('"')?].to_string())
}

/// A request writing `stem`.mkv into `dir`.
fn request(dir: &Path, replay_ns: i64, stem: &str) -> SaveRequest {
    SaveRequest {
        replay_ns,
        dest_dir: dir.to_path_buf(),
        filename_stem: stem.to_string(),
        sidecar_dir: None,
        game: None,
        exe_name: None,
    }
}

#[test]
fn clip_starts_on_a_keyframe_and_duration_matches_the_window() {
    let dir = workdir("window");
    let src = dir.join("src.mkv");
    generate_source(&src);
    let segments = segments_from_source(&src, &buffer(&dir), &[(0, 2_000), (2_000, 4_000)]);

    let mut ring = RingIndex::new(3_000 * MS);
    for segment in &segments {
        let _ = ring.push(segment.clone());
    }

    let out = dir.join("clips");
    let saved = save_clip(&ring, 4_000 * MS, &request(&out, 3_000 * MS, "clip"))
        .expect("the save succeeds");

    assert_eq!(
        saved.start_ns,
        1_000 * MS,
        "the clip starts on the 1 s keyframe"
    );
    assert_eq!(saved.color, ColorInfo::hdr_pq_2020(1000.0));
    assert!(!saved.truncated);
    assert!(saved.path.exists());

    let json = probe_stream(&saved.path);
    assert_eq!(
        json_string(&json, "color_primaries").as_deref(),
        Some("bt2020")
    );
    assert_eq!(
        json_string(&json, "color_transfer").as_deref(),
        Some("smpte2084")
    );
    assert_eq!(
        json_string(&json, "color_space").as_deref(),
        Some("bt2020nc")
    );
    assert_eq!(
        json_string(&json, "pix_fmt").as_deref(),
        Some("yuv420p10le")
    );

    let duration = duration_s(&saved.path);
    assert!(
        (duration - 3.0).abs() < 0.2,
        "clip duration is {duration} s, expected about 3"
    );
}

#[test]
fn a_window_starting_mid_gop_starts_at_the_previous_keyframe() {
    let dir = workdir("midgop");
    let src = dir.join("src.mkv");
    generate_source(&src);
    let segments = segments_from_source(&src, &buffer(&dir), &[(0, 2_000), (2_000, 4_000)]);

    let mut ring = RingIndex::new(2_600 * MS);
    for segment in &segments {
        let _ = ring.push(segment.clone());
    }

    // 4.0 s newest, 2.6 s of history: the nominal start is 1.4 s, inside a GOP.
    let saved = save_clip(
        &ring,
        4_000 * MS,
        &request(&dir.join("clips"), 2_600 * MS, "midgop"),
    )
    .expect("the save succeeds");

    assert_eq!(saved.start_ns, 1_000 * MS, "1.4 s must snap back to 1.0 s");
    assert!(
        decodes_cleanly(&saved.path),
        "the remuxed boundary must decode without errors"
    );
}

#[test]
fn the_interior_is_stream_copied_not_re_encoded() {
    let dir = workdir("interior");
    let src = dir.join("src.mkv");
    generate_source(&src);
    let buffer_dir = buffer(&dir);
    let segments = segments_from_source(
        &src,
        &buffer_dir,
        &[(0, 1_000), (1_000, 2_000), (2_000, 3_000), (3_000, 4_000)],
    );

    let mut ring = RingIndex::new(2_000 * MS);
    for segment in &segments {
        let _ = ring.push(segment.clone());
    }

    let saved = save_clip(
        &ring,
        4_000 * MS,
        &request(&dir.join("clips"), 2_000 * MS, "interior"),
    )
    .expect("the save succeeds");

    // Stream copy keeps every frame the segments held inside the window.
    let source_frames: u64 = segments
        .iter()
        .filter(|segment| segment.start_ns >= saved.start_ns)
        .try_fold(0, |total, segment| Some(total + frame_count(&segment.path)))
        .expect("count source frames");
    assert_eq!(
        frame_count(&saved.path),
        source_frames,
        "every buffered frame must appear in the clip unchanged"
    );
    assert!(
        decodes_cleanly(&saved.path),
        "the stream-copied clip must decode without errors"
    );
}

#[test]
fn truncated_save_reports_truncated() {
    let dir = workdir("truncated");
    let src = dir.join("src.mkv");
    generate_source(&src);
    let segments = segments_from_source(&src, &buffer(&dir), &[(0, 2_000), (2_000, 4_000)]);

    let mut ring = RingIndex::new(45_000 * MS);
    for segment in &segments {
        let _ = ring.push(segment.clone());
    }

    let saved = save_clip(
        &ring,
        4_000 * MS,
        &request(&dir.join("clips"), 45_000 * MS, "short"),
    )
    .expect("a short buffer still saves");

    assert!(
        saved.truncated,
        "the caller must know it got less than it asked"
    );
    assert_eq!(saved.start_ns, 0);
    let duration = duration_s(&saved.path);
    assert!(
        (duration - 4.0).abs() < 0.3,
        "clip duration is {duration} s, expected about 4"
    );
}

#[test]
fn save_one_second_after_start_produces_a_playable_clip() {
    let dir = workdir("early");
    let src = dir.join("src.mkv");
    generate_source_of(&src, "1.2");
    let segments = segments_from_source(&src, &buffer(&dir), &[(0, 5_000)]);

    let mut ring = RingIndex::new(45_000 * MS);
    for segment in &segments {
        let _ = ring.push(segment.clone());
    }

    let saved = save_clip(
        &ring,
        1_200 * MS,
        &request(&dir.join("clips"), 45_000 * MS, "early"),
    )
    .expect("a one-second buffer still saves");

    assert!(
        saved.truncated,
        "the caller must know it got less than it asked for"
    );
    assert_eq!(saved.start_ns, 0);
    let duration = duration_s(&saved.path);
    assert!(
        (0.9..=1.3).contains(&duration),
        "clip duration is {duration} s, expected about 1.2"
    );
    assert!(
        decodes_cleanly(&saved.path),
        "a clip saved a second after launch must decode without errors"
    );
}

#[test]
fn nothing_buffered_is_an_error_not_an_empty_file() {
    let dir = workdir("empty");
    let ring = RingIndex::new(45_000 * MS);

    let error = save_clip(
        &ring,
        0,
        &request(&dir.join("clips"), 45_000 * MS, "nothing"),
    )
    .expect_err("an empty ring cannot produce a clip");

    assert!(matches!(error, SaveError::NothingBuffered));
    assert!(!dir.join("clips").join("nothing.mkv").exists());
}

#[test]
fn a_clip_never_mixes_colour_spaces() {
    let dir = workdir("mixed");
    let src = dir.join("src.mkv");
    generate_source(&src);
    let mut segments = segments_from_source(&src, &buffer(&dir), &[(0, 2_000), (2_000, 4_000)]);
    segments[1].color = ColorInfo::sdr_709();

    let mut ring = RingIndex::new(3_000 * MS);
    for segment in &segments {
        let _ = ring.push(segment.clone());
    }

    let error = save_clip(
        &ring,
        4_000 * MS,
        &request(&dir.join("clips"), 3_000 * MS, "mixed"),
    )
    .expect_err("a clip must not mix SDR and HDR segments");

    assert!(matches!(error, SaveError::MixedColour));
}

#[test]
fn save_clip_preserves_multiple_audio_stems() {
    use bloop_core::audio::{AudioChunk, AudioStemEncoder, StemKind, MASTER_SAMPLE_RATE};
    use bloop_core::mux::AudioStreamConfig;

    let dir = workdir("audio-save");
    let src = dir.join("src.mkv");
    generate_source(&src);
    let buffer_dir = buffer(&dir);

    let _ = ffmpeg_next::init();
    let color = ColorInfo::hdr_pq_2020(1000.0);
    let cuts = [(0_i64, 2_000_i64), (2_000_i64, 4_000_i64)];

    let mut sys = AudioStemEncoder::new(StemKind::System, 1).unwrap();
    let mut mic = AudioStemEncoder::new(StemKind::Mic, 2).unwrap();
    sys.start_session(0);
    mic.start_session(0);

    // Pre-generate 4 seconds of Opus audio packets for both stems.
    let mut sys_packets = Vec::new();
    let mut mic_packets = Vec::new();
    for s in 0..4_i64 {
        let chunk = AudioChunk {
            pts_ns: s * 1_000_000_000,
            samples: vec![0.1_f32; MASTER_SAMPLE_RATE as usize * 2],
            sample_rate: MASTER_SAMPLE_RATE,
            channels: 2,
        };
        sys.push_chunk(&chunk).unwrap();
        mic.push_chunk(&chunk).unwrap();
    }
    sys.flush().unwrap();
    mic.flush().unwrap();
    sys.drain_into(&mut |pkt| {
        sys_packets.push(pkt.clone());
        Ok(())
    })
    .unwrap();
    mic.drain_into(&mut |pkt| {
        mic_packets.push(pkt.clone());
        Ok(())
    })
    .unwrap();

    let mut ring = RingIndex::new(3_000 * MS);
    for (pos, (from_ms, to_ms)) in cuts.iter().enumerate() {
        let mut input = ffmpeg_next::format::input(&src).unwrap();
        let (v_index, v_params, v_tb) = {
            let s = input.stream(0).unwrap();
            (s.index(), s.parameters(), s.time_base())
        };
        let path = buffer_dir.join(format!("seg-{pos:04}.mkv"));
        let mut writer = SegmentWriter::create(
            path.clone(),
            MuxConfig {
                color,
                params: v_params,
                time_base: v_tb,
                audio: vec![
                    AudioStreamConfig {
                        title: "System".to_string(),
                        params: sys.stream_params().clone(),
                        time_base: sys.time_base(),
                    },
                    AudioStreamConfig {
                        title: "Mic".to_string(),
                        params: mic.stream_params().clone(),
                        time_base: mic.time_base(),
                    },
                ],
            },
        )
        .unwrap();

        let mut first_ns = None;
        let mut last_ns = None;
        for (stream, packet) in input.packets() {
            if stream.index() != v_index {
                continue;
            }
            let pts_ns = packet
                .pts()
                .unwrap()
                .rescale(v_tb, ffmpeg_next::Rational(1, 1_000_000_000));
            if pts_ns < *from_ms * MS || pts_ns >= *to_ms * MS {
                continue;
            }
            first_ns.get_or_insert(pts_ns);
            last_ns = Some(last_ns.map_or(pts_ns, |last: i64| last.max(pts_ns)));
            writer.write_packet(&packet).unwrap();
        }
        for pkt in sys_packets.iter().chain(mic_packets.iter()) {
            let pts = pkt.pts().unwrap();
            if pts >= *from_ms * MS && pts < *to_ms * MS {
                writer.write_packet(pkt).unwrap();
            }
        }
        let keyframes_ns = writer.keyframes_ns().to_vec();
        let bytes = writer.finalize().unwrap();
        let _ = ring.push(Segment {
            index: pos as u64,
            path,
            start_ns: first_ns.unwrap(),
            end_ns: last_ns.unwrap(),
            keyframes_ns,
            bytes,
            color,
            retained: false,
        });
    }

    let saved = save_clip(
        &ring,
        4_000 * MS,
        &request(&dir.join("clips"), 3_000 * MS, "stems"),
    )
    .expect("save with stems succeeds");

    assert!(
        decodes_cleanly(&saved.path),
        "clip with stems must decode cleanly"
    );
    let output = Command::new(ffprobe())
        .args([
            "-v",
            "error",
            "-show_streams",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(&saved.path)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    let codecs: Vec<&str> = text
        .lines()
        .filter_map(|line| line.strip_prefix("codec_name="))
        .collect();
    assert_eq!(codecs, vec!["hevc", "opus", "opus"]);
}

#[test]
fn saves_sidecar_into_separate_dir_leaving_clip_dir_mkv_only() {
    let dir = workdir("separate-sidecar");
    let src = dir.join("src.mkv");
    generate_source(&src);
    let segments = segments_from_source(&src, &buffer(&dir), &[(0, 2_000), (2_000, 4_000)]);

    let mut ring = RingIndex::new(3_000 * MS);
    for segment in &segments {
        let _ = ring.push(segment.clone());
    }

    let clips_dir = dir.join("clips");
    let meta_dir = dir.join("data").join("metadata");
    let saved = save_clip(
        &ring,
        4_000 * MS,
        &SaveRequest {
            replay_ns: 2_000 * MS,
            dest_dir: clips_dir.clone(),
            filename_stem: "clean-clip".to_string(),
            sidecar_dir: Some(meta_dir.clone()),
        game: None,
        exe_name: None,
        },
    )
    .expect("save with separate sidecar dir succeeds");

    let entries: Vec<String> = std::fs::read_dir(&clips_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["clean-clip.mkv".to_string()]);
    assert!(!saved.path.with_extension("bloop.json").exists());

    let sidecar_path = meta_dir.join("clean-clip.bloop.json");
    assert!(sidecar_path.exists(), "sidecar must exist in metadata dir");
    let raw = std::fs::read_to_string(&sidecar_path).unwrap();
    assert!(raw.contains("\"transfer\":\"pq\""));
    assert!(raw.contains("\"duration_ns\":"));
}
