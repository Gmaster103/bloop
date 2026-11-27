//! FFmpeg/FFprobe execution for poster thumbnails, 720p SDR proxies, and exports.

use std::error::Error as StdError;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::fit::{compute_fit, FitEstimate, DEFAULT_AUDIO_BPS};
use crate::preset::{AudioMixOptions, ExportPreset, TikTokReframe};
use crate::tonemap::{
    build_hdr_to_sdr_filter, build_sdr_scale_filter, build_tiktok_blurred_bars_complex,
    build_tiktok_centre_crop_filter, TonemapConfig,
};
use crate::trim::TrimRange;

/// Probed properties of an MKV master or MP4 clip.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaProbe {
    pub duration_s: f64,
    pub width: u32,
    pub height: u32,
    pub is_hdr: bool,
    pub video_codec: String,
    pub audio_streams: usize,
    pub audio_stream_titles: Vec<String>,
}

/// Summary of a finished export file.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportResult {
    pub path: PathBuf,
    pub bytes: u64,
    pub duration_s: f64,
    pub fit: Option<FitEstimate>,
}

/// Errors returned while probing or exporting clips.
#[derive(Debug)]
pub enum ExportError {
    Probe(String),
    Ffmpeg(String),
    Io(io::Error),
    ExceedsUploadCap(FitEstimate),
    Unsupported(String),
}

impl fmt::Display for ExportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExportError::Probe(msg) => write!(formatter, "media probe failed: {msg}"),
            ExportError::Ffmpeg(msg) => write!(formatter, "ffmpeg failed: {msg}"),
            ExportError::Io(err) => write!(formatter, "export I/O error: {err}"),
            ExportError::ExceedsUploadCap(fit) => write!(
                formatter,
                "clip duration {:.1}s exceeds Discord upload limit ({:.1}s max at quality floor)",
                fit.clip_duration_s, fit.floor_fit_s
            ),
            ExportError::Unsupported(msg) => write!(formatter, "unsupported export: {msg}"),
        }
    }
}

impl StdError for ExportError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            ExportError::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for ExportError {
    fn from(err: io::Error) -> Self {
        ExportError::Io(err)
    }
}

/// Resolve `ffmpeg` binary (`FFMPEG_PATH`, executable sibling, `FFMPEG_DIR\bin\ffmpeg.exe`, or `PATH`).
pub fn ffmpeg_bin() -> PathBuf {
    resolve_tool("ffmpeg", "FFMPEG_PATH")
}

/// Resolve `ffprobe` binary (`FFPROBE_PATH`, executable sibling, `FFMPEG_DIR\bin\ffprobe.exe`, or `PATH`).
pub fn ffprobe_bin() -> PathBuf {
    resolve_tool("ffprobe", "FFPROBE_PATH")
}

pub(crate) fn tool_command(bin: PathBuf) -> Command {
    let mut cmd = Command::new(bin);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn resolve_tool(name: &str, env_key: &str) -> PathBuf {
    let explicit = std::env::var(env_key).ok();
    let exe = std::env::current_exe().ok();
    let ffmpeg_dir = std::env::var("FFMPEG_DIR").ok();
    resolve_tool_with(name, explicit.as_deref(), exe.as_deref(), ffmpeg_dir.as_deref())
}

fn resolve_tool_with(
    name: &str,
    explicit_env: Option<&str>,
    exe_path: Option<&Path>,
    ffmpeg_dir: Option<&str>,
) -> PathBuf {
    if let Some(explicit) = explicit_env.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(explicit);
    }

    let bin_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };

    if let Some(exe_dir) = exe_path.and_then(Path::parent) {
        let sibling = exe_dir.join(&bin_name);
        if sibling.is_file() {
            return sibling;
        }
        let nested = exe_dir.join("bin").join(&bin_name);
        if nested.is_file() {
            return nested;
        }
    }

    if let Some(dir) = ffmpeg_dir.map(str::trim).filter(|s| !s.is_empty()) {
        let candidate = PathBuf::from(dir).join("bin").join(&bin_name);
        if candidate.is_file() {
            return candidate;
        }
    }

    PathBuf::from(name)
}

#[derive(Debug, Deserialize)]
struct FfprobeJson {
    format: Option<FfprobeFormat>,
    #[serde(default)]
    streams: Vec<FfprobeStream>,
}

#[derive(Debug, Deserialize)]
struct FfprobeFormat {
    duration: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FfprobeStream {
    codec_type: Option<String>,
    codec_name: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    color_transfer: Option<String>,
    #[serde(default)]
    tags: Option<std::collections::HashMap<String, String>>,
}

/// Inspect a media file's duration, dimensions, HDR transfer, codec, and audio stream count.
pub fn probe_media(path: &Path) -> Result<MediaProbe, ExportError> {
    let output = tool_command(ffprobe_bin())
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .output()
        .map_err(|err| ExportError::Probe(format!("failed to invoke ffprobe: {err}")))?;

    if !output.status.success() {
        return Err(ExportError::Probe(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }

    let parsed: FfprobeJson = serde_json::from_slice(&output.stdout)
        .map_err(|err| ExportError::Probe(format!("invalid ffprobe json: {err}")))?;

    let video = parsed
        .streams
        .iter()
        .find(|s| s.codec_type.as_deref() == Some("video"))
        .ok_or_else(|| ExportError::Probe("file has no video stream".to_string()))?;

    let duration_s = parsed
        .format
        .and_then(|f| f.duration)
        .and_then(|d| d.parse::<f64>().ok())
        .unwrap_or(0.0);
    let audio_stream_titles: Vec<String> = parsed
        .streams
        .iter()
        .filter(|s| s.codec_type.as_deref() == Some("audio"))
        .enumerate()
        .map(|(idx, s)| {
            s.tags
                .as_ref()
                .and_then(|tags| {
                    tags.iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("title"))
                        .map(|(_, v)| v.trim().to_string())
                        .filter(|v| !v.is_empty())
                })
                .unwrap_or_else(|| format!("Track {}", idx + 1))
        })
        .collect();
    let audio_streams = audio_stream_titles.len();

    Ok(MediaProbe {
        duration_s,
        width: video.width.unwrap_or(0),
        height: video.height.unwrap_or(0),
        is_hdr: video.color_transfer.as_deref() == Some("smpte2084"),
        video_codec: video.codec_name.clone().unwrap_or_default(),
        audio_streams,
        audio_stream_titles,
    })
}

/// Extract a single SDR thumbnail from the first keyframe (`<= 360p`).
pub fn extract_poster(
    input: &Path,
    output: &Path,
    is_hdr: bool,
    tonemap: &TonemapConfig,
) -> Result<PathBuf, ExportError> {
    ensure_parent_dir(output)?;
    let temp = temp_sibling(output);
    let vf = if is_hdr {
        build_hdr_to_sdr_filter(tonemap, Some(360))
    } else {
        build_sdr_scale_filter(Some(360))
    };

    let mut cmd = tool_command(ffmpeg_bin());
    cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(input)
        .args(["-frames:v", "1", "-vf", &vf, "-an"]);
    if output.extension().and_then(|e| e.to_str()) == Some("jpg") {
        cmd.args(["-q:v", "3"]);
    }
    cmd.arg(&temp);

    run_atomic_ffmpeg(cmd, &temp, output)?;
    Ok(output.to_path_buf())
}

/// Extract a single 720p SDR comparison PNG at `time_s` for side-by-side tonemap review (§8).
pub fn extract_comparison_frame(
    input: &Path,
    output: &Path,
    time_s: f64,
    is_hdr: bool,
    tonemap: &TonemapConfig,
) -> Result<PathBuf, ExportError> {
    ensure_parent_dir(output)?;
    let temp = temp_sibling(output);
    let clamped_s = if time_s.is_finite() {
        time_s.max(0.0)
    } else {
        0.0
    };
    let vf = if is_hdr {
        build_hdr_to_sdr_filter(tonemap, Some(720))
    } else {
        build_sdr_scale_filter(Some(720))
    };

    let mut cmd = tool_command(ffmpeg_bin());
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-ss",
        &format!("{clamped_s:.3}"),
        "-i",
    ])
    .arg(input)
    .args(["-frames:v", "1", "-vf", &vf, "-an"])
    .arg(&temp);

    run_atomic_ffmpeg(cmd, &temp, output)?;
    Ok(output.to_path_buf())
}

/// Generate a 1-second 720p 10-bit PQ/BT.2020 HDR MKV test pattern for visual tonemap calibration (§8).
pub fn generate_hdr_test_pattern(output: &Path) -> Result<PathBuf, ExportError> {
    ensure_parent_dir(output)?;
    let temp = temp_sibling(output);
    let mut cmd = tool_command(ffmpeg_bin());
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        "smptehdbars=size=1280x720:rate=30:duration=1",
        "-vf",
        "setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc:range=tv",
        "-pix_fmt",
        "yuv420p10le",
        "-c:v",
        "libx265",
        "-x265-params",
        "log-level=error:hdr-opt=1:repeat-headers=1:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,1):max-cll=1000,400",
        "-color_primaries",
        "bt2020",
        "-color_trc",
        "smpte2084",
        "-colorspace",
        "bt2020nc",
        "-color_range",
        "tv",
    ])
    .arg(&temp);

    run_atomic_ffmpeg(cmd, &temp, output)?;
    Ok(output.to_path_buf())
}

/// Generate a 720p 8-bit SDR H.264/AAC MP4 preview proxy for WebView2 playback.
pub fn generate_proxy(
    input: &Path,
    output: &Path,
    is_hdr: bool,
    tonemap: &TonemapConfig,
) -> Result<PathBuf, ExportError> {
    ensure_parent_dir(output)?;
    let probe = probe_media(input)?;
    let temp = temp_sibling(output);
    let vf = if is_hdr || probe.is_hdr {
        build_hdr_to_sdr_filter(tonemap, Some(720))
    } else {
        build_sdr_scale_filter(Some(720))
    };
    let audio_opts = AudioMixOptions::default();

    let mut cmd = tool_command(ffmpeg_bin());
    cmd.args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(input);
    apply_filters_and_audio(
        &mut cmd,
        VideoFilterSpec::Simple(&vf),
        probe.audio_streams,
        &audio_opts,
    );
    cmd.args([
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        "24",
        "-pix_fmt",
        "yuv420p",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
        "-colorspace",
        "bt709",
        "-color_range",
        "tv",
        "-movflags",
        "+faststart",
    ])
    .arg(&temp);

    run_atomic_ffmpeg(cmd, &temp, output)?;
    Ok(output.to_path_buf())
}

/// Export `input` to `output` according to `preset`, mixing audio stems and
/// managing HDR→SDR tonemapping or HDR passthrough.
pub fn export_clip(
    input: &Path,
    output: &Path,
    preset: &ExportPreset,
) -> Result<ExportResult, ExportError> {
    export_clip_range(input, output, preset, None)
}

/// Export `input` (or an optional `[start_s, end_s]` window) to `output` according to `preset`.
pub fn export_clip_range(
    input: &Path,
    output: &Path,
    preset: &ExportPreset,
    range: Option<TrimRange>,
) -> Result<ExportResult, ExportError> {
    ensure_parent_dir(output)?;
    let probe = probe_media(input)?;
    let clamped_range = match range {
        Some(r) => Some(r.clamped_to(probe.duration_s)?),
        None => None,
    };
    let effective_duration_s = clamped_range.map_or(probe.duration_s, |r| r.duration_s());
    let temp = temp_sibling(output);

    let mut cmd = tool_command(ffmpeg_bin());
    cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
    if let Some(r) = clamped_range {
        cmd.args(["-ss", &format!("{:.6}", r.start_s)]);
    }
    cmd.arg("-i").arg(input);
    if let Some(r) = clamped_range {
        cmd.args(["-t", &format!("{:.6}", r.duration_s())]);
    }

    let fit = match preset {
        ExportPreset::Discord {
            plan,
            caps,
            tonemap,
            audio,
        } => {
            let cap_bytes = caps.cap_for(plan);
            let audio_bps = if probe.audio_streams == 0 {
                0
            } else if audio.preserve_stems {
                audio.audio_bitrate_bps * probe.audio_streams as u64
            } else {
                audio.audio_bitrate_bps.max(DEFAULT_AUDIO_BPS)
            };
            let estimate = compute_fit(effective_duration_s, cap_bytes, audio_bps);
            if !estimate.fits_whole_clip {
                return Err(ExportError::ExceedsUploadCap(estimate));
            }
            let height = Some(estimate.recommended_height);
            let vf = if probe.is_hdr {
                build_hdr_to_sdr_filter(tonemap, height)
            } else {
                build_sdr_scale_filter(height)
            };
            apply_filters_and_audio(
                &mut cmd,
                VideoFilterSpec::Simple(&vf),
                probe.audio_streams,
                audio,
            );

            let vb = estimate.recommended_video_bps.to_string();
            let maxrate = (estimate.recommended_video_bps * 105 / 100).to_string();
            let bufsize = estimate.recommended_video_bps.to_string();
            cmd.args([
                "-c:v",
                "libx264",
                "-preset",
                "medium",
                "-b:v",
                &vb,
                "-maxrate",
                &maxrate,
                "-bufsize",
                &bufsize,
                "-pix_fmt",
                "yuv420p",
                "-color_primaries",
                "bt709",
                "-color_trc",
                "bt709",
                "-colorspace",
                "bt709",
                "-color_range",
                "tv",
                "-movflags",
                "+faststart",
            ]);
            Some(estimate)
        }
        ExportPreset::YouTube {
            passthrough_hdr,
            tonemap,
            audio,
        } => {
            if *passthrough_hdr && probe.is_hdr && probe.video_codec == "hevc" {
                apply_filters_and_audio(&mut cmd, VideoFilterSpec::None, probe.audio_streams, audio);
                cmd.args(["-c:v", "copy", "-tag:v", "hvc1", "-movflags", "+faststart"]);
                if clamped_range.is_some() {
                    cmd.args(["-avoid_negative_ts", "make_zero"]);
                }
            } else {
                let vf = if probe.is_hdr {
                    build_hdr_to_sdr_filter(tonemap, None)
                } else {
                    build_sdr_scale_filter(None)
                };
                apply_filters_and_audio(
                &mut cmd,
                VideoFilterSpec::Simple(&vf),
                probe.audio_streams,
                audio,
            );
                cmd.args([
                    "-c:v",
                    "libx264",
                    "-preset",
                    "medium",
                    "-crf",
                    "18",
                    "-pix_fmt",
                    "yuv420p",
                    "-color_primaries",
                    "bt709",
                    "-color_trc",
                    "bt709",
                    "-colorspace",
                    "bt709",
                    "-color_range",
                    "tv",
                    "-movflags",
                    "+faststart",
                ]);
            }
            None
        }
        ExportPreset::TikTok {
            reframe,
            tonemap,
            audio,
        } => {
            let owned_filter;
            let spec = match reframe {
                TikTokReframe::CentreCrop => {
                    owned_filter = build_tiktok_centre_crop_filter(probe.is_hdr, tonemap);
                    VideoFilterSpec::Simple(&owned_filter)
                }
                TikTokReframe::BlurredBars => {
                    owned_filter = build_tiktok_blurred_bars_complex(probe.is_hdr, tonemap);
                    VideoFilterSpec::Complex(&owned_filter)
                }
            };
            apply_filters_and_audio(&mut cmd, spec, probe.audio_streams, audio);
            cmd.args([
                "-c:v",
                "libx264",
                "-preset",
                "medium",
                "-crf",
                "19",
                "-pix_fmt",
                "yuv420p",
                "-color_primaries",
                "bt709",
                "-color_trc",
                "bt709",
                "-colorspace",
                "bt709",
                "-color_range",
                "tv",
                "-movflags",
                "+faststart",
            ]);
            None
        }
        ExportPreset::Custom {
            max_height,
            video_bitrate_bps,
            hdr_passthrough,
            tonemap,
            audio,
        } => {
            if *hdr_passthrough && probe.is_hdr && probe.video_codec == "hevc" {
                if max_height.is_some() {
                    return Err(ExportError::Unsupported(
                        "custom HDR passthrough cannot resize without re-encoding".to_string(),
                    ));
                }
                apply_filters_and_audio(&mut cmd, VideoFilterSpec::None, probe.audio_streams, audio);
                cmd.args(["-c:v", "copy", "-tag:v", "hvc1", "-movflags", "+faststart"]);
                if clamped_range.is_some() {
                    cmd.args(["-avoid_negative_ts", "make_zero"]);
                }
            } else {
                let vf = if probe.is_hdr {
                    build_hdr_to_sdr_filter(tonemap, *max_height)
                } else {
                    build_sdr_scale_filter(*max_height)
                };
                apply_filters_and_audio(
                &mut cmd,
                VideoFilterSpec::Simple(&vf),
                probe.audio_streams,
                audio,
            );
                let vb = (*video_bitrate_bps).max(300_000).to_string();
                cmd.args([
                    "-c:v",
                    "libx264",
                    "-preset",
                    "medium",
                    "-b:v",
                    &vb,
                    "-pix_fmt",
                    "yuv420p",
                    "-color_primaries",
                    "bt709",
                    "-color_trc",
                    "bt709",
                    "-colorspace",
                    "bt709",
                    "-color_range",
                    "tv",
                    "-movflags",
                    "+faststart",
                ]);
            }
            None
        }
    };

    cmd.arg(&temp);
    run_atomic_ffmpeg(cmd, &temp, output)?;

    let bytes = fs::metadata(output)?.len();
    let final_probe = probe_media(output).ok();
    let duration_s = final_probe.map_or(effective_duration_s, |p| p.duration_s);

    Ok(ExportResult {
        path: output.to_path_buf(),
        bytes,
        duration_s,
        fit,
    })
}

enum VideoFilterSpec<'a> {
    None,
    Simple(&'a str),
    Complex(&'a str),
}

/// Wire video filter and single- or multi-stem audio mapping into `cmd` without
/// mixing `-vf` and `-filter_complex` on the same output.
fn apply_filters_and_audio(
    cmd: &mut Command,
    video_filter: VideoFilterSpec<'_>,
    audio_streams: usize,
    audio: &AudioMixOptions,
) {
    let ab = audio.audio_bitrate_bps.max(64_000).to_string();
    let gain_of = |idx: usize| -> f32 {
        audio
            .stem_gains
            .get(idx)
            .copied()
            .unwrap_or(1.0)
            .clamp(0.0, 4.0)
    };

    if let VideoFilterSpec::Complex(vgraph) = video_filter {
        if audio_streams == 0 {
            cmd.args(["-filter_complex", vgraph, "-map", "[vout]", "-an"]);
            return;
        }
        if !audio.preserve_stems {
            let mut graph = format!("{vgraph};");
            if audio_streams == 1 {
                let gain = gain_of(0);
                graph.push_str(&format!("[0:a:0]volume={gain:.3}[aout]"));
            } else {
                for idx in 0..audio_streams {
                    let gain = gain_of(idx);
                    graph.push_str(&format!("[0:a:{idx}]volume={gain:.3}[a{idx}];"));
                }
                for idx in 0..audio_streams {
                    graph.push_str(&format!("[a{idx}]"));
                }
                graph.push_str(&format!(
                    "amix=inputs={audio_streams}:duration=longest:normalize=0[aout]"
                ));
            }
            cmd.args([
                "-filter_complex",
                &graph,
                "-map",
                "[vout]",
                "-map",
                "[aout]",
                "-c:a",
                "aac",
                "-b:a",
                &ab,
            ]);
            return;
        }

        let mut graph = format!("{vgraph};");
        for idx in 0..audio_streams {
            let gain = gain_of(idx);
            if idx > 0 {
                graph.push(';');
            }
            graph.push_str(&format!("[0:a:{idx}]volume={gain:.3}[a{idx}]"));
        }
        cmd.args(["-filter_complex", &graph, "-map", "[vout]"]);
        for idx in 0..audio_streams {
            cmd.args(["-map", &format!("[a{idx}]")]);
        }
        cmd.args(["-c:a", "aac", "-b:a", &ab]);
        return;
    }

    let simple_vf = match video_filter {
        VideoFilterSpec::Simple(vf) => Some(vf),
        VideoFilterSpec::None | VideoFilterSpec::Complex(_) => None,
    };

    if audio_streams == 0 {
        cmd.args(["-map", "0:v:0", "-an"]);
        if let Some(vf) = simple_vf {
            cmd.args(["-vf", vf]);
        }
        return;
    }

    if audio_streams >= 2 && !audio.preserve_stems {
        let mut graph = String::new();
        if let Some(vf) = simple_vf {
            graph.push_str(&format!("[0:v:0]{vf}[vout];"));
        }
        for idx in 0..audio_streams {
            let gain = gain_of(idx);
            graph.push_str(&format!("[0:a:{idx}]volume={gain:.3}[a{idx}];"));
        }
        for idx in 0..audio_streams {
            graph.push_str(&format!("[a{idx}]"));
        }
        graph.push_str(&format!(
            "amix=inputs={audio_streams}:duration=longest:normalize=0[aout]"
        ));

        cmd.args(["-filter_complex", &graph]);
        if simple_vf.is_some() {
            cmd.args(["-map", "[vout]"]);
        } else {
            cmd.args(["-map", "0:v:0"]);
        }
        cmd.args(["-map", "[aout]", "-c:a", "aac", "-b:a", &ab]);
        return;
    }

    cmd.args(["-map", "0:v:0"]);
    if let Some(vf) = simple_vf {
        cmd.args(["-vf", vf]);
    }
    if audio_streams == 1 && !audio.preserve_stems {
        let gain = gain_of(0);
        cmd.args(["-map", "0:a:0"]);
        if (gain - 1.0).abs() > 0.005 {
            cmd.args(["-af", &format!("volume={gain:.3}")]);
        }
        cmd.args(["-c:a", "aac", "-b:a", &ab]);
    } else {
        for idx in 0..audio_streams {
            cmd.args(["-map", &format!("0:a:{idx}")]);
            let gain = gain_of(idx);
            if (gain - 1.0).abs() > 0.005 {
                cmd.args([&format!("-filter:a:{idx}"), &format!("volume={gain:.3}")]);
            }
        }
        cmd.args(["-c:a", "aac", "-b:a", &ab]);
    }
}

pub(crate) fn ensure_parent_dir(output: &Path) -> io::Result<()> {
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    Ok(())
}

/// Temporary file keeping the original extension so FFmpeg infers the container.
pub(crate) fn temp_sibling(output: &Path) -> PathBuf {
    let stem = output
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("export");
    let ext = output.extension().and_then(|e| e.to_str()).unwrap_or("mp4");
    output.with_file_name(format!("{stem}.bloop-tmp.{ext}"))
}

pub(crate) fn run_atomic_ffmpeg(
    mut cmd: Command,
    temp: &Path,
    output: &Path,
) -> Result<(), ExportError> {
    let result = cmd.output();
    match result {
        Ok(out) if out.status.success() => {
            if output.exists() {
                let _ = fs::remove_file(output);
            }
            fs::rename(temp, output)?;
            Ok(())
        }
        Ok(out) => {
            let _ = fs::remove_file(temp);
            Err(ExportError::Ffmpeg(
                String::from_utf8_lossy(&out.stderr).trim().to_string(),
            ))
        }
        Err(err) => {
            let _ = fs::remove_file(temp);
            Err(ExportError::Ffmpeg(format!(
                "failed to invoke ffmpeg: {err}"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_tool_prefers_explicit_then_exe_sibling_then_ffmpeg_dir() {
        let dir = std::env::temp_dir().join(format!("bloop-resolve-tool-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let exe_dir = dir.join("portable");
        let bin_dir = exe_dir.join("bin");
        let env_dir = dir.join("ffmpeg-root");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(env_dir.join("bin")).unwrap();

        let fake_exe = exe_dir.join("bloop-app.exe");
        let sibling_ffmpeg = exe_dir.join(if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" });
        let nested_ffprobe = bin_dir.join(if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" });
        let env_ffmpeg = env_dir.join("bin").join(if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" });
        fs::write(&sibling_ffmpeg, b"").unwrap();
        fs::write(&nested_ffprobe, b"").unwrap();
        fs::write(&env_ffmpeg, b"").unwrap();

        // 1. Explicit env wins over everything.
        assert_eq!(
            resolve_tool_with(
                "ffmpeg",
                Some("C:\\custom\\ffmpeg.exe"),
                Some(&fake_exe),
                Some(env_dir.to_str().unwrap()),
            ),
            PathBuf::from("C:\\custom\\ffmpeg.exe")
        );

        // 2. Sibling next to executable wins over FFMPEG_DIR.
        assert_eq!(
            resolve_tool_with(
                "ffmpeg",
                None,
                Some(&fake_exe),
                Some(env_dir.to_str().unwrap()),
            ),
            sibling_ffmpeg
        );

        // 3. `<exe_dir>/bin/<tool>` works when not directly in `<exe_dir>`.
        assert_eq!(
            resolve_tool_with("ffprobe", None, Some(&fake_exe), None),
            nested_ffprobe
        );

        // 4. `FFMPEG_DIR/bin/<tool>` is used when no sibling exists.
        let other_exe = dir.join("empty").join("bloop-app.exe");
        assert_eq!(
            resolve_tool_with(
                "ffmpeg",
                None,
                Some(&other_exe),
                Some(env_dir.to_str().unwrap()),
            ),
            env_ffmpeg
        );

        // 5. Fallback to bare tool name (`PATH`) and `tool_command` builds cleanly.
        let fallback = resolve_tool_with("ffmpeg", Some(""), Some(&other_exe), None);
        assert_eq!(fallback, PathBuf::from("ffmpeg"));
        let _cmd = tool_command(fallback);

        let _ = fs::remove_dir_all(&dir);
    }
}
