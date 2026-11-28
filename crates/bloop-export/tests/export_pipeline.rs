//! Integration tests for HDR→SDR tonemapping, Discord/YouTube exports,
//! poster extraction, 720p SDR proxy generation, and `ExportQueue` scheduling.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use bloop_core::color::ColorInfo;
use bloop_core::screenshot::{CapturedStill, CropRect, StillPixelFormat};
use bloop_export::{
    export_clip, export_clip_range, extract_comparison_frame, extract_poster, ffmpeg_bin,
    ffprobe_bin, generate_hdr_test_pattern, generate_proxy, probe_keyframes, probe_media,
    save_screenshot, trim_clip, trim_clip_with_options, AudioMixOptions, DiscordPlan, ExportError,
    ExportJobKind, ExportPreset, ExportQueue, JobPriority, JobProgress, JobStatus, TikTokReframe,
    TonemapConfig, TonemapCurve, TrimMode, TrimRange, UploadCapTable,
};

fn workdir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("bloop-export-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create test workdir");
    dir
}

/// Generate a 2-second 10-bit HEVC HDR MKV with two Opus audio stems (440 Hz + 880 Hz).
fn generate_hdr_multi_stem_mkv(path: &Path) {
    let output = Command::new(ffmpeg_bin())
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=1280x720:rate=30:duration=2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=2",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=48000:duration=2",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-map",
            "2:a:0",
            "-vf",
            "setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc:range=tv",
            "-pix_fmt",
            "yuv420p10le",
            "-c:v",
            "libx265",
            "-x265-params",
            "log-level=error:bframes=0",
            "-color_primaries",
            "bt2020",
            "-color_trc",
            "smpte2084",
            "-colorspace",
            "bt2020nc",
            "-color_range",
            "tv",
            "-c:a",
            "libopus",
            "-ac",
            "2",
            "-b:a",
            "128k",
        ])
        .arg(path)
        .output()
        .expect("invoke ffmpeg");
    assert!(
        output.status.success(),
        "ffmpeg fixture failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_decodes_cleanly(path: &Path) {
    let output = Command::new(ffmpeg_bin())
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-f", "null", "-"])
        .output()
        .expect("run ffmpeg decode");
    assert_eq!(output.status.code(), Some(0));
    assert!(
        output.stderr.is_empty(),
        "decode errors on {}: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn ffprobe_summary(path: &Path) -> String {
    let output = Command::new(ffprobe_bin())
        .args([
            "-v",
            "error",
            "-show_streams",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(path)
        .output()
        .expect("run ffprobe");
    assert!(output.status.success());
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn exports_poster_proxy_discord_and_youtube_from_hdr_master() {
    let dir = workdir("presets");
    let master = dir.join("master.mkv");
    generate_hdr_multi_stem_mkv(&master);

    let probe = probe_media(&master).expect("probe master");
    assert!(probe.is_hdr);
    assert_eq!(probe.video_codec, "hevc");
    assert_eq!(probe.audio_streams, 2);
    assert_eq!(probe.audio_stream_titles, vec!["Track 1", "Track 2"]);

    let tonemap = TonemapConfig::default();

    // 1. Poster thumbnail
    let poster = dir.join("poster.jpg");
    extract_poster(&master, &poster, true, &tonemap).expect("extract poster");
    assert!(fs::metadata(&poster).unwrap().len() > 500);

    // 2. 720p SDR WebView2 proxy
    let proxy = dir.join("proxy.mp4");
    generate_proxy(&master, &proxy, true, &tonemap).expect("generate proxy");
    let proxy_info = ffprobe_summary(&proxy);
    assert!(proxy_info.contains("codec_name=h264"));
    assert!(proxy_info.contains("pix_fmt=yuv420p"));
    assert!(proxy_info.contains("color_transfer=bt709"));
    assert!(proxy_info.contains("codec_name=aac"));
    assert_eq!(
        proxy_info.matches("codec_type=audio").count(),
        1,
        "proxy must mix stems down to one AAC stream"
    );
    assert_decodes_cleanly(&proxy);

    // 3. Discord Free tier export (must fit <= 10 MiB and convert HDR -> SDR BT.709)
    let discord_out = dir.join("discord.mp4");
    let discord_res = export_clip(
        &master,
        &discord_out,
        &ExportPreset::Discord {
            plan: DiscordPlan::Free,
            caps: UploadCapTable::default(),
            tonemap,
            audio: AudioMixOptions {
                stem_gains: vec![1.0, 0.75],
                preserve_stems: false,
                audio_bitrate_bps: 128_000,
            },
        },
    )
    .expect("discord export succeeds");
    assert!(discord_res.bytes <= 10 * 1024 * 1024);
    assert!(discord_res.fit.is_some());
    let discord_info = ffprobe_summary(&discord_out);
    assert!(discord_info.contains("codec_name=h264"));
    assert!(discord_info.contains("color_transfer=bt709"));
    assert_eq!(discord_info.matches("codec_type=audio").count(), 1);
    assert_decodes_cleanly(&discord_out);

    // 4. Discord tiny custom cap refuses cleanly before encoding
    let impossible = export_clip(
        &master,
        &dir.join("too_big.mp4"),
        &ExportPreset::Discord {
            plan: DiscordPlan::Custom(100_000),
            caps: UploadCapTable::default(),
            tonemap,
            audio: AudioMixOptions::default(),
        },
    );
    assert!(matches!(impossible, Err(ExportError::ExceedsUploadCap(_))));

    // 5. YouTube HDR passthrough keeps HEVC + smpte2084 while mixing stems to AAC
    let yt_out = dir.join("youtube_hdr.mp4");
    export_clip(
        &master,
        &yt_out,
        &ExportPreset::YouTube {
            passthrough_hdr: true,
            tonemap,
            audio: AudioMixOptions::default(),
        },
    )
    .expect("youtube hdr passthrough succeeds");
    let yt_info = ffprobe_summary(&yt_out);
    assert!(yt_info.contains("codec_name=hevc"));
    assert!(yt_info.contains("color_transfer=smpte2084"));
    assert!(yt_info.contains("color_primaries=bt2020"));
    assert_eq!(yt_info.matches("codec_type=audio").count(), 1);
    assert_decodes_cleanly(&yt_out);
}

#[test]
fn export_queue_defers_while_buffering_and_prioritizes_exports() {
    let dir = workdir("queue");
    let master = dir.join("master.mkv");
    generate_hdr_multi_stem_mkv(&master);

    let queue = ExportQueue::new(false);
    queue.set_buffer_active(true);

    let proxy_out = dir.join("q_proxy.mp4");
    let poster_out = dir.join("q_poster.jpg");

    let proxy_id = queue.enqueue(
        JobPriority::Proxy,
        ExportJobKind::Proxy {
            input: master.clone(),
            output: proxy_out.clone(),
            is_hdr: true,
            tonemap: TonemapConfig::default(),
        },
    );
    let export_id = queue.enqueue(
        JobPriority::Export,
        ExportJobKind::Poster {
            input: master,
            output: poster_out.clone(),
            is_hdr: true,
            tonemap: TonemapConfig::default(),
        },
    );

    assert_eq!(queue.status(proxy_id), Some(JobStatus::PausedForBuffer));
    assert_eq!(queue.status(export_id), Some(JobStatus::PausedForBuffer));

    // Unblock buffer: both jobs complete cleanly.
    queue.set_buffer_active(false);
    assert_eq!(queue.wait_for(export_id), JobStatus::Done(poster_out));
    assert_eq!(queue.wait_for(proxy_id), JobStatus::Done(proxy_out));
}

#[test]
fn export_queue_emits_status_transitions_via_listener() {
    use std::sync::{Arc, Mutex};

    let dir = workdir("listener");
    let master = dir.join("master.mkv");
    generate_hdr_multi_stem_mkv(&master);

    let queue = ExportQueue::new(false);
    assert!(!queue.is_buffer_active());
    assert!(!queue.allow_while_buffering());
    queue.set_buffer_active(true);
    assert!(queue.is_buffer_active());

    let seen: Arc<Mutex<Vec<(bloop_export::JobId, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_cb = Arc::clone(&seen);
    queue.set_on_change(move |id, status| {
        let label = match status {
            JobStatus::Queued => "queued",
            JobStatus::PausedForBuffer => "paused",
            JobStatus::Running => "running",
            JobStatus::Done(_) => "done",
            JobStatus::Failed(_) => "failed",
        };
        seen_cb.lock().unwrap().push((id, label.to_string()));
    });

    let poster_out = dir.join("listener_poster.jpg");
    let job_id = queue.enqueue(
        JobPriority::Export,
        ExportJobKind::Poster {
            input: master,
            output: poster_out.clone(),
            is_hdr: true,
            tonemap: TonemapConfig::default(),
        },
    );

    queue.set_buffer_active(false);
    assert_eq!(queue.wait_for(job_id), JobStatus::Done(poster_out));

    let events: Vec<String> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(id, _)| *id == job_id)
        .map(|(_, s)| s.clone())
        .collect();
    assert_eq!(events, vec!["paused", "queued", "running", "done"]);
}

/// Generate a 4-second 10-bit HEVC HDR MKV with 1s keyframes and titled `System` + `Mic` stems.
fn generate_4s_hdr_master_with_sidecar(path: &Path) {
    let output = Command::new(ffmpeg_bin())
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=1280x720:rate=30:duration=4",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=4",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=48000:duration=4",
            "-map",
            "0:v:0",
            "-map",
            "1:a:0",
            "-map",
            "2:a:0",
            "-metadata:s:a:0",
            "title=System",
            "-metadata:s:a:1",
            "title=Mic",
            "-vf",
            "setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc:range=tv",
            "-pix_fmt",
            "yuv420p10le",
            "-c:v",
            "libx265",
            "-x265-params",
            "log-level=error:keyint=30:min-keyint=30:scenecut=0:bframes=0",
            "-color_primaries",
            "bt2020",
            "-color_trc",
            "smpte2084",
            "-colorspace",
            "bt2020nc",
            "-color_range",
            "tv",
            "-c:a",
            "libopus",
            "-ac",
            "2",
            "-b:a",
            "128k",
        ])
        .arg(path)
        .output()
        .expect("invoke ffmpeg");
    assert!(
        output.status.success(),
        "ffmpeg 4s fixture failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    fs::write(
        path.with_extension("bloop.json"),
        r#"{"color":{"primaries":"bt2020","transfer":"pq","matrix":"bt2020nc","range":"limited","peak_nits":1000.0},"start_ns":5000000000,"duration_ns":4000000000,"truncated":false}"#,
    )
    .expect("write sidecar");
}

#[test]
fn trims_hdr_master_fast_and_exact_and_exports_discord_subrange() {
    let dir = workdir("trim");
    let master = dir.join("master.mkv");
    generate_4s_hdr_master_with_sidecar(&master);
    let orig_bytes = fs::metadata(&master).unwrap().len();

    let keyframes = probe_keyframes(&master).expect("probe keyframes");
    assert!(
        keyframes.len() >= 3,
        "expected >=3 keyframes in 4s 1s-GOP fixture, got {keyframes:?}"
    );

    // Refuses overwriting the original master.
    let overwrite = trim_clip(
        &master,
        &master,
        TrimRange::new(1.0, 2.5).unwrap(),
        TrimMode::Fast,
    );
    assert!(matches!(overwrite, Err(ExportError::Unsupported(_))));

    // 1. Fast keyframe-snapped stream-copy trim.
    let fast_out = dir.join("master.fast.mkv");
    let fast_res = trim_clip(
        &master,
        &fast_out,
        TrimRange::new(1.4, 3.4).unwrap(),
        TrimMode::Fast,
    )
    .expect("fast trim succeeds");
    assert!(fast_res.actual_start_s <= 1.4 + 0.001);
    assert_decodes_cleanly(&fast_out);
    let fast_probe = probe_media(&fast_out).expect("probe fast trim");
    assert!(fast_probe.is_hdr);
    assert_eq!(fast_probe.video_codec, "hevc");
    assert_eq!(fast_probe.audio_streams, 2);
    assert_eq!(fast_probe.audio_stream_titles, vec!["System", "Mic"]);
    assert!(fast_out.with_extension("bloop.json").exists());

    // 2. Exact frame-accurate re-encode trim preserving 10-bit PQ HDR + stems.
    let exact_out = dir.join("master.exact.mkv");
    let exact_res = trim_clip(
        &master,
        &exact_out,
        TrimRange::new(1.4, 2.9).unwrap(),
        TrimMode::Exact,
    )
    .expect("exact trim succeeds");
    assert!((exact_res.duration_s - 1.5).abs() < 0.35);
    assert_decodes_cleanly(&exact_out);
    let exact_info = ffprobe_summary(&exact_out);
    assert!(exact_info.contains("pix_fmt=yuv420p10le"));
    assert!(exact_info.contains("color_transfer=smpte2084"));
    assert!(exact_info.contains("color_primaries=bt2020"));
    assert_eq!(exact_info.matches("codec_type=audio").count(), 2);
    assert!(exact_out.with_extension("bloop.json").exists());

    // Original master remains completely untouched.
    assert_eq!(fs::metadata(&master).unwrap().len(), orig_bytes);

    // 3. Range-aware Discord export: a 600 KiB cap rejects the 4s clip (max ~3.6s at floor)
    // but fits a 1.5s window cleanly.
    let tight_preset = ExportPreset::Discord {
        plan: DiscordPlan::Custom(600 * 1024),
        caps: UploadCapTable::default(),
        tonemap: TonemapConfig::default(),
        audio: AudioMixOptions::default(),
    };
    assert!(matches!(
        export_clip(&master, &dir.join("discord_full.mp4"), &tight_preset),
        Err(ExportError::ExceedsUploadCap(_))
    ));

    let subrange_out = dir.join("discord_subrange.mp4");
    let subrange_res = export_clip_range(
        &master,
        &subrange_out,
        &tight_preset,
        Some(TrimRange::new(1.0, 2.5).unwrap()),
    )
    .expect("1.5s subrange fits tight Discord cap");
    assert!(
        subrange_res.bytes <= 600 * 1024,
        "expected <= {} bytes, got {}",
        600 * 1024,
        subrange_res.bytes
    );
    assert_decodes_cleanly(&subrange_out);
}

#[test]
fn saved_sdr_and_hdr_pngs_decode_cleanly_in_ffmpeg() {
    let dir = workdir("png_ffmpeg");
    // 16x8 HDR scRGB frame with 2.5 (= 200 nits) and 12.5 (= 1000 nits) patterns.
    let width = 16u32;
    let height = 8u32;
    let mut pixels = Vec::with_capacity((width * height * 8) as usize);
    for y in 0..height {
        for x in 0..width {
            let half: u16 = if (x + y) % 2 == 0 { 0x4100 } else { 0x4a40 }; // 2.5 or 12.5
            pixels.extend_from_slice(&half.to_le_bytes());
            pixels.extend_from_slice(&0x4100u16.to_le_bytes());
            pixels.extend_from_slice(&0x3c00u16.to_le_bytes());
            pixels.extend_from_slice(&0x3c00u16.to_le_bytes());
        }
    }
    let still = CapturedStill {
        width,
        height,
        format: StillPixelFormat::Rgba16FloatScrgb,
        color: ColorInfo::hdr_pq_2020(1000.0),
        sdr_white_nits: Some(203.0),
        pixels,
    };

    let (saved, _) = save_screenshot(
        &still,
        &dir,
        "shot-hdr",
        Some(CropRect {
            x: 2,
            y: 1,
            width: 12,
            height: 6,
        }),
        None,
    )
    .expect("save HDR region screenshot");

    assert_decodes_cleanly(&saved.sdr_path);
    let hdr_path = saved.hdr_master_path.expect("HDR master exists");
    assert_decodes_cleanly(&hdr_path);
    let hdr_info = ffprobe_summary(&hdr_path);
    assert!(hdr_info.contains("width=12"));
    assert!(hdr_info.contains("height=6"));
}

#[test]
fn exports_tiktok_vertical_centre_crop_and_blurred_bars_from_hdr() {
    let dir = workdir("tiktok");
    let master = dir.join("master.mkv");
    generate_hdr_multi_stem_mkv(&master);

    let cc_out = dir.join("tiktok_cc.mp4");
    export_clip(
        &master,
        &cc_out,
        &ExportPreset::TikTok {
            reframe: TikTokReframe::CentreCrop,
            tonemap: TonemapConfig::default(),
            audio: AudioMixOptions::default(),
        },
    )
    .expect("TikTok centre-crop export succeeds");
    let cc_info = ffprobe_summary(&cc_out);
    assert!(cc_info.contains("codec_name=h264"));
    assert!(cc_info.contains("width=1080"));
    assert!(cc_info.contains("height=1920"));
    assert!(cc_info.contains("color_transfer=bt709"));
    assert_eq!(cc_info.matches("codec_type=audio").count(), 1);
    assert_decodes_cleanly(&cc_out);

    let bb_out = dir.join("tiktok_bb.mp4");
    export_clip(
        &master,
        &bb_out,
        &ExportPreset::TikTok {
            reframe: TikTokReframe::BlurredBars,
            tonemap: TonemapConfig::default(),
            audio: AudioMixOptions::default(),
        },
    )
    .expect("TikTok blurred-bars export succeeds");
    let bb_info = ffprobe_summary(&bb_out);
    assert!(bb_info.contains("codec_name=h264"));
    assert!(bb_info.contains("width=1080"));
    assert!(bb_info.contains("height=1920"));
    assert!(bb_info.contains("color_transfer=bt709"));
    assert_eq!(bb_info.matches("codec_type=audio").count(), 1);
    assert_decodes_cleanly(&bb_out);
}

#[test]
fn extracts_side_by_side_tonemap_comparison_frames_from_hdr() {
    let dir = workdir("compare");
    let pattern = dir.join("hdr_test_pattern.mkv");
    generate_hdr_test_pattern(&pattern).expect("generate HDR test pattern");
    let probe = probe_media(&pattern).expect("probe pattern");
    assert!(probe.is_hdr, "test pattern must carry smpte2084 HDR metadata");
    assert_eq!(probe.width, 1280);
    assert_eq!(probe.height, 720);

    let left_png = dir.join("compare_clip.png");
    let right_png = dir.join("compare_hable.png");
    extract_comparison_frame(
        &pattern,
        &left_png,
        0.5,
        true,
        &TonemapConfig {
            curve: TonemapCurve::Clip,
            ..TonemapConfig::default()
        },
    )
    .expect("extract Clip comparison frame");
    extract_comparison_frame(
        &pattern,
        &right_png,
        0.5,
        true,
        &TonemapConfig {
            curve: TonemapCurve::Hable,
            ..TonemapConfig::default()
        },
    )
    .expect("extract Hable comparison frame");

    assert_decodes_cleanly(&left_png);
    assert_decodes_cleanly(&right_png);
    let left_bytes = fs::read(&left_png).unwrap();
    let right_bytes = fs::read(&right_png).unwrap();
    assert_ne!(
        left_bytes, right_bytes,
        "Clip and Hable tonemapping must produce distinct comparison PNGs"
    );
}

#[test]
fn export_queue_reports_progress_and_trim_writes_separate_sidecar() {
    use std::sync::{Arc, Mutex};

    let dir = workdir("progress_and_clean_trim");
    let master = dir.join("master.mkv");
    generate_4s_hdr_master_with_sidecar(&master);

    let queue = ExportQueue::new(false);
    let progress_events: Arc<Mutex<Vec<(bloop_export::JobId, JobProgress)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let events_cb = Arc::clone(&progress_events);
    queue.set_on_progress(move |id, progress| {
        events_cb.lock().unwrap().push((id, progress.clone()));
    });

    let proxy_out = dir.join("proxy_progress.mp4");
    let job_id = queue.enqueue(
        JobPriority::Export,
        ExportJobKind::Proxy {
            input: master.clone(),
            output: proxy_out.clone(),
            is_hdr: true,
            tonemap: TonemapConfig::default(),
        },
    );
    assert_eq!(queue.wait_for(job_id), JobStatus::Done(proxy_out));

    let captured: Vec<JobProgress> = progress_events
        .lock()
        .unwrap()
        .iter()
        .filter(|(id, _)| *id == job_id)
        .map(|(_, p)| p.clone())
        .collect();
    assert!(!captured.is_empty(), "expected live progress events");
    assert_eq!(captured.last().unwrap().percent, 100.0);
    assert_eq!(captured.last().unwrap().eta_seconds, Some(0.0));

    let clean_dir = dir.join("clean_clips");
    let meta_dir = dir.join("metadata");
    let trimmed = clean_dir.join("master.clean.mkv");
    let trim_res = trim_clip_with_options(
        &master,
        &trimmed,
        TrimRange::new(1.0, 2.5).unwrap(),
        TrimMode::Fast,
        Some(&meta_dir),
        None,
    )
    .expect("clean trim succeeds");
    assert!(trim_res.path.exists());
    assert!(
        !trimmed.with_extension("bloop.json").exists(),
        "clean clip dir must not receive a sibling sidecar"
    );
    assert!(
        meta_dir.join("master.clean.bloop.json").exists(),
        "metadata dir must receive trimmed sidecar"
    );
}
