//! Integration tests for HDR→SDR tonemapping, Discord/YouTube exports,
//! poster extraction, 720p SDR proxy generation, and `ExportQueue` scheduling.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use bloop_export::{
    export_clip, extract_poster, ffmpeg_bin, ffprobe_bin, generate_proxy, probe_media,
    AudioMixOptions, DiscordPlan, ExportError, ExportJobKind, ExportPreset, ExportQueue,
    JobPriority, JobStatus, TonemapConfig, UploadCapTable,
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
