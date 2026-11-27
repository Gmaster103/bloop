//! The segment writer must stamp exactly the colour metadata it was given, and a
//! failed write must poison the segment instead of leaving a half-file behind.

use std::path::{Path, PathBuf};
use std::process::Command;

use bloop_core::color::ColorInfo;
use bloop_core::mux::{MuxConfig, MuxError, SegmentWriter};

/// Path to `ffmpeg`, overriding with `FFMPEG_PATH` when the build is not on PATH.
fn ffmpeg() -> String {
    std::env::var("FFMPEG_PATH").unwrap_or_else(|_| "ffmpeg".to_string())
}

/// Path to `ffprobe`, overriding with `FFPROBE_PATH` when the build is not on PATH.
fn ffprobe() -> String {
    std::env::var("FFPROBE_PATH").unwrap_or_else(|_| "ffprobe".to_string())
}

/// A fresh directory for one test, emptied first.
fn workdir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("bloop-mkv-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create test directory");
    dir
}

/// Generate a two-second 10-bit HEVC clip tagged HDR PQ / BT.2020.
fn generate_hdr_source(path: &Path) {
    generate_source(path, &[]);
}

/// Generate the same clip losslessly, so the muxer must flush while packets flow.
fn generate_lossless_source(path: &Path) {
    generate_source(path, &["-crf", "0"]);
}

/// Generate the tagged clip, appending `extra` encoder arguments.
fn generate_source(path: &Path, extra: &[&str]) {
    let output = Command::new(ffmpeg())
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=30:duration=2",
            "-pix_fmt",
            "yuv420p10le",
            "-c:v",
            "libx265",
            "-x265-params",
            "log-level=error",
            "-color_primaries",
            "bt2020",
            "-color_trc",
            "smpte2084",
            "-colorspace",
            "bt2020nc",
            "-color_range",
            "tv",
        ])
        .args(extra)
        .arg(path)
        .output()
        .unwrap_or_else(|e| {
            panic!(
                "could not run `{}`: {e}. Install an FFmpeg build with libx265 and put it on \
                 PATH, or set FFMPEG_PATH to its ffmpeg.exe",
                ffmpeg()
            )
        });
    assert!(
        output.status.success(),
        "ffmpeg failed to generate the source: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Remux the source through `SegmentWriter` and return the bytes written.
fn remux(src: &Path, dst: &Path) -> u64 {
    let _ = ffmpeg_next::init();

    let mut input = ffmpeg_next::format::input(src).expect("open the generated source");
    let (index, params, time_base) = {
        let stream = input.stream(0).expect("the source has a video stream");
        (stream.index(), stream.parameters(), stream.time_base())
    };

    let config = MuxConfig {
        color: ColorInfo::hdr_pq_2020(1000.0),
        params,
        time_base,
        audio: Vec::new(),
    };
    let mut writer = SegmentWriter::create(dst.to_path_buf(), config).expect("create segment");

    for (stream, packet) in input.packets() {
        if stream.index() == index {
            writer.write_packet(&packet).expect("write packet");
        }
    }

    writer.finalize().expect("finalize segment")
}

/// Run `ffprobe -show_streams` on the first video stream and return its JSON.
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
        .unwrap_or_else(|e| {
            panic!(
                "could not run `{}`: {e}. Install an FFmpeg build and put it on PATH, or set \
                 FFPROBE_PATH to its ffprobe.exe",
                ffprobe()
            )
        });
    assert!(
        output.status.success(),
        "ffprobe failed on {}: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("ffprobe json is utf-8")
}

/// Read `"key": "value"` out of the flat JSON ffprobe emits for one stream.
fn json_string(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":");
    let rest = &json[json.find(&needle)? + needle.len()..];
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('"')?;
    Some(rest[..rest.find('"')?].to_string())
}

#[test]
fn segment_preserves_hdr_colour_tags() {
    let dir = workdir("tags");
    let src = dir.join("src.mkv");
    let dst = dir.join("dst.mkv");
    generate_hdr_source(&src);

    let bytes = remux(&src, &dst);
    assert!(bytes > 0, "finalize reports the bytes written");

    let json = probe_stream(&dst);
    assert_eq!(
        json_string(&json, "color_primaries").as_deref(),
        Some("bt2020"),
        "primaries were not preserved: {json}"
    );
    assert_eq!(
        json_string(&json, "color_transfer").as_deref(),
        Some("smpte2084"),
        "transfer was not preserved: {json}"
    );
    assert_eq!(
        json_string(&json, "color_space").as_deref(),
        Some("bt2020nc"),
        "matrix was not preserved: {json}"
    );
    assert_eq!(
        json_string(&json, "pix_fmt").as_deref(),
        Some("yuv420p10le"),
        "pixel format changed: {json}"
    );
}

#[test]
fn write_error_poisons_the_segment() {
    let dir = workdir("poison");
    let src = dir.join("src.mkv");
    let dst = dir.join("dst.mkv");
    generate_lossless_source(&src);

    let _ = ffmpeg_next::init();
    let mut input = ffmpeg_next::format::input(&src).expect("open the generated source");
    let (index, params, time_base) = {
        let stream = input.stream(0).expect("the source has a video stream");
        (stream.index(), stream.parameters(), stream.time_base())
    };
    let config = MuxConfig {
        color: ColorInfo::hdr_pq_2020(1000.0),
        params,
        time_base,
        audio: Vec::new(),
    };
    let mut writer = SegmentWriter::create(dst.to_path_buf(), config).expect("create segment");

    // Windows byte-range locks are mandatory, so the muxer's next flush fails.
    let lock = lock_whole_file(&dst);

    let mut failure = None;
    for (stream, packet) in input.packets() {
        if stream.index() != index {
            continue;
        }
        if let Err(error) = writer.write_packet(&packet) {
            failure = Some(error);
            break;
        }
    }

    drop(lock);

    let error = failure.expect("the locked file must make a packet write fail");
    assert!(
        matches!(error, MuxError::Write(_)),
        "an I/O failure must be reported as Write, got {error:?}"
    );

    let finalize = writer.finalize();
    assert!(
        matches!(finalize, Err(MuxError::Write(_))),
        "a poisoned segment must refuse to finalize, got {finalize:?}"
    );
    assert!(
        !dst.exists(),
        "the partial segment must be removed, not left looking valid"
    );
}

#[test]
fn encoder_that_claims_another_colour_space_is_rejected() {
    let dir = workdir("mismatch");
    let src = dir.join("src.mkv");
    let dst = dir.join("dst.mkv");
    generate_hdr_source(&src);

    let _ = ffmpeg_next::init();
    let input = ffmpeg_next::format::input(&src).expect("open the generated source");
    let (params, time_base) = {
        let stream = input.stream(0).expect("the source has a video stream");
        (stream.parameters(), stream.time_base())
    };
    let mut params = params;
    claim_bt709(&mut params);

    let error = SegmentWriter::create(
        dst.to_path_buf(),
        MuxConfig {
            color: ColorInfo::hdr_pq_2020(1000.0),
            params,
            time_base,
            audio: Vec::new(),
        },
    )
    .err()
    .expect("an SDR encoder must not be labelled HDR");

    assert!(
        matches!(error, MuxError::ColourMismatch),
        "a contradicting encoder must be a ColourMismatch, got {error:?}"
    );
    assert!(
        !dst.exists(),
        "a rejected segment must not leave a file behind"
    );
}

/// Make the parameters claim BT.709 SDR, which contradicts an HDR config.
fn claim_bt709(params: &mut ffmpeg_next::codec::Parameters) {
    use ffmpeg_next::ffi;

    // SAFETY: `as_mut_ptr` is valid for the lifetime of `params`.
    unsafe {
        let raw = params.as_mut_ptr();
        (*raw).color_primaries = ffi::AVColorPrimaries::AVCOL_PRI_BT709;
        (*raw).color_trc = ffi::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
        (*raw).color_space = ffi::AVColorSpace::AVCOL_SPC_BT709;
        (*raw).color_range = ffi::AVColorRange::AVCOL_RANGE_MPEG;
    }
}

/// Take an exclusive lock over the whole file, which makes other handles' writes fail.
#[cfg(windows)]
fn lock_whole_file(path: &Path) -> std::fs::File {
    use std::os::windows::io::AsRawHandle;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        event: *mut std::ffi::c_void,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LockFileEx(
            file: *mut std::ffi::c_void,
            flags: u32,
            reserved: u32,
            bytes_low: u32,
            bytes_high: u32,
            overlapped: *mut Overlapped,
        ) -> i32;
    }

    const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x0000_0002;

    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .expect("open the segment a second time");
    let mut overlapped = Overlapped {
        internal: 0,
        internal_high: 0,
        offset: 0,
        offset_high: 0,
        event: std::ptr::null_mut(),
    };
    let locked = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK,
            0,
            u32::MAX,
            u32::MAX,
            &mut overlapped,
        )
    };
    assert_eq!(
        locked,
        1,
        "LockFileEx failed: {}",
        std::io::Error::last_os_error()
    );
    file
}

#[test]
fn segment_preserves_multiple_audio_stems() {
    use bloop_core::audio::{AudioChunk, AudioStemEncoder, StemKind, MASTER_SAMPLE_RATE};
    use bloop_core::mux::AudioStreamConfig;

    let dir = workdir("audio-stems");
    let src = dir.join("src.mkv");
    let dst = dir.join("dst.mkv");
    generate_hdr_source(&src);

    let _ = ffmpeg_next::init();
    let mut input = ffmpeg_next::format::input(&src).expect("open source");
    let (v_index, v_params, v_tb) = {
        let stream = input.stream(0).expect("video stream");
        (stream.index(), stream.parameters(), stream.time_base())
    };

    let mut sys = AudioStemEncoder::new(StemKind::System, 1).expect("system opus");
    let mut mic = AudioStemEncoder::new(StemKind::Mic, 2).expect("mic opus");
    sys.start_session(0);
    mic.start_session(0);

    let config = MuxConfig {
        color: ColorInfo::hdr_pq_2020(1000.0),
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
    };

    let mut writer =
        SegmentWriter::create(dst.clone(), config).expect("create multi-track segment");
    for (stream, packet) in input.packets() {
        if stream.index() == v_index {
            writer.write_packet(&packet).expect("write video packet");
        }
    }

    let one_sec = vec![0.1_f32; MASTER_SAMPLE_RATE as usize * 2];
    sys.push_chunk(&AudioChunk {
        pts_ns: 0,
        samples: one_sec.clone(),
        sample_rate: MASTER_SAMPLE_RATE,
        channels: 2,
    })
    .unwrap();
    mic.push_chunk(&AudioChunk {
        pts_ns: 0,
        samples: one_sec,
        sample_rate: MASTER_SAMPLE_RATE,
        channels: 2,
    })
    .unwrap();
    sys.flush().unwrap();
    mic.flush().unwrap();
    sys.drain_into(&mut |pkt| writer.write_packet(pkt))
        .expect("write system audio");
    mic.drain_into(&mut |pkt| writer.write_packet(pkt))
        .expect("write mic audio");

    let bytes = writer.finalize().expect("finalize multi-track segment");
    assert!(bytes > 0);

    let output = Command::new(ffprobe())
        .args([
            "-v",
            "error",
            "-show_streams",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(&dst)
        .output()
        .expect("run ffprobe");
    let text = String::from_utf8_lossy(&output.stdout);
    let audio_codecs: Vec<&str> = text
        .lines()
        .filter_map(|line| line.strip_prefix("codec_name="))
        .collect();
    assert_eq!(audio_codecs, vec!["hevc", "opus", "opus"]);
    assert!(
        text.contains("TAG:title=System"),
        "missing System title in:\n{text}"
    );
    assert!(
        text.contains("TAG:title=Mic"),
        "missing Mic title in:\n{text}"
    );
}
