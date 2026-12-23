//! FFmpeg/FFprobe execution for poster thumbnails, 720p SDR proxies, and exports.

use std::error::Error as StdError;
use std::fmt;
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::fit::{compute_fit, FitEstimate, DEFAULT_AUDIO_BPS};
use crate::preset::{AudioMixOptions, ExportPreset, TikTokReframe};
use crate::tonemap::{
    build_hdr_to_sdr_filter, build_hdr_to_sdr_libplacebo_filter, build_sdr_scale_filter,
    build_tiktok_blurred_bars_complex, build_tiktok_blurred_bars_libplacebo_complex,
    build_tiktok_centre_crop_filter, build_tiktok_centre_crop_libplacebo_filter, TonemapConfig,
};
use crate::trim::TrimRange;

/// User-selectable export acceleration policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportAcceleration {
    #[default]
    Auto,
    CpuOnly,
}

/// Hardware H.264 encoder available to FFmpeg exports and proxies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportHwEncoder {
    Nvenc,
    Amf,
    Qsv,
}

impl ExportHwEncoder {
    /// FFmpeg encoder name.
    pub fn codec_name(self) -> &'static str {
        match self {
            ExportHwEncoder::Nvenc => "h264_nvenc",
            ExportHwEncoder::Amf => "h264_amf",
            ExportHwEncoder::Qsv => "h264_qsv",
        }
    }
}

/// Session-cached GPU export capabilities probed from the active FFmpeg binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExportCapabilities {
    pub vulkan_libplacebo: bool,
    pub hw_h264: Option<ExportHwEncoder>,
}

/// Probe Vulkan `libplacebo` and hardware H.264 encoder availability once per process.
pub fn probe_export_capabilities() -> ExportCapabilities {
    static CAPS: OnceLock<ExportCapabilities> = OnceLock::new();
    *CAPS.get_or_init(|| {
        let vulkan_libplacebo = probe_vulkan_libplacebo();
        let hw_h264 = [
            ExportHwEncoder::Nvenc,
            ExportHwEncoder::Amf,
            ExportHwEncoder::Qsv,
        ]
        .into_iter()
        .find(|enc| probe_hw_h264_encoder(*enc));
        ExportCapabilities {
            vulkan_libplacebo,
            hw_h264,
        }
    })
}

fn probe_vulkan_libplacebo() -> bool {
    let mut cmd = tool_command(ffmpeg_bin());
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-init_hw_device",
        "vulkan=vk",
        "-filter_hw_device",
        "vk",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=160x90:d=0.05,format=p010le,setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc:range=tv",
        "-vf",
        "hwupload,libplacebo=tonemapping=bt.2390:peak_detect=false:contrast_recovery=0:gamut_mode=perceptual:colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv:format=nv12,hwdownload,format=nv12",
        "-frames:v",
        "1",
        "-f",
        "null",
        "-",
    ]);
    cmd.output().is_ok_and(|out| out.status.success())
}

fn probe_hw_h264_encoder(enc: ExportHwEncoder) -> bool {
    let mut cmd = tool_command(ffmpeg_bin());
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=160x90:d=0.05,format=nv12",
        "-frames:v",
        "1",
        "-c:v",
        enc.codec_name(),
        "-f",
        "null",
        "-",
    ]);
    cmd.output().is_ok_and(|out| out.status.success())
}

fn short_fallback_reason(err: &ExportError) -> String {
    let msg = err.to_string();
    let line = msg
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("GPU export failed")
        .trim();
    if line.chars().count() > 160 {
        let mut s: String = line.chars().take(157).collect();
        s.push_str("...");
        s
    } else {
        line.to_string()
    }
}

/// MP4 video codec tag for HDR stream-copy passthrough (`hevc` -> `hvc1`, `av1` -> `av01`).
pub fn passthrough_video_tag(video_codec: &str) -> Option<&'static str> {
    if video_codec.eq_ignore_ascii_case("hevc") {
        Some("hvc1")
    } else if video_codec.eq_ignore_ascii_case("av1") {
        Some("av01")
    } else {
        None
    }
}

enum HwH264Mode {
    Proxy,
    Bitrate {
        target_bps: u64,
        max_bps: u64,
        buf_bps: u64,
    },
}

fn append_hw_h264_args(cmd: &mut Command, enc: ExportHwEncoder, mode: HwH264Mode) {
    cmd.args(["-c:v", enc.codec_name()]);
    match (enc, mode) {
        (ExportHwEncoder::Nvenc, HwH264Mode::Proxy) => {
            cmd.args(["-preset", "p1", "-rc", "vbr", "-cq", "26", "-b:v", "0"]);
        }
        (ExportHwEncoder::Amf, HwH264Mode::Proxy) => {
            cmd.args(["-quality", "speed", "-rc", "cqp", "-qp_i", "26", "-qp_p", "26"]);
        }
        (ExportHwEncoder::Qsv, HwH264Mode::Proxy) => {
            cmd.args(["-preset", "veryfast", "-global_quality", "26"]);
        }
        (
            ExportHwEncoder::Nvenc,
            HwH264Mode::Bitrate {
                target_bps,
                max_bps,
                buf_bps,
            },
        ) => {
            cmd.args([
                "-preset",
                "p4",
                "-rc",
                "vbr",
                "-b:v",
                &format!("{}k", (target_bps / 1000).max(300)),
                "-maxrate",
                &format!("{}k", (max_bps / 1000).max(450)),
                "-bufsize",
                &format!("{}k", (buf_bps / 1000).max(600)),
            ]);
        }
        (
            ExportHwEncoder::Amf,
            HwH264Mode::Bitrate {
                target_bps,
                max_bps,
                buf_bps,
            },
        ) => {
            cmd.args([
                "-quality",
                "balanced",
                "-rc",
                "vbr_latency",
                "-b:v",
                &format!("{}k", (target_bps / 1000).max(300)),
                "-maxrate",
                &format!("{}k", (max_bps / 1000).max(450)),
                "-bufsize",
                &format!("{}k", (buf_bps / 1000).max(600)),
            ]);
        }
        (
            ExportHwEncoder::Qsv,
            HwH264Mode::Bitrate {
                target_bps,
                max_bps,
                buf_bps,
            },
        ) => {
            cmd.args([
                "-preset",
                "medium",
                "-b:v",
                &format!("{}k", (target_bps / 1000).max(300)),
                "-maxrate",
                &format!("{}k", (max_bps / 1000).max(450)),
                "-bufsize",
                &format!("{}k", (buf_bps / 1000).max(600)),
            ]);
        }
    }
    cmd.args([
        "-pix_fmt",
        "nv12",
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

fn append_vulkan_hw_args(cmd: &mut Command) {
    cmd.args([
        "-init_hw_device",
        "vulkan=vk",
        "-filter_hw_device",
        "vk",
    ]);
}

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

/// Live progress snapshot reported while an FFmpeg export, trim, or proxy runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobProgress {
    pub percent: f32,
    pub eta_seconds: Option<f64>,
    pub speed: Option<f64>,
    pub out_time_s: f64,
    pub total_duration_s: f64,
}

/// Borrowed progress callback passed to FFmpeg runner functions.
pub type ProgressFn<'a> = &'a (dyn Fn(JobProgress) + Send + Sync);

const EMA_ALPHA: f64 = 0.3;
const MIN_ETA_ELAPSED_S: f64 = 0.5;
const MIN_ETA_MEDIA_S: f64 = 0.05;
const MIN_EMIT_INTERVAL_S: f64 = 0.25;

/// Smooths FFmpeg progress samples into throttled percentages and remaining-time ETAs.
#[derive(Debug, Clone)]
pub struct ProgressEstimator {
    total_duration_s: f64,
    ema_rate: Option<f64>,
    last_sample_elapsed_s: Option<f64>,
    last_sample_out_time_s: f64,
    last_emit_elapsed_s: Option<f64>,
}

impl ProgressEstimator {
    pub fn new(total_duration_s: f64) -> Self {
        let total = if total_duration_s.is_finite() && total_duration_s > 0.0 {
            total_duration_s
        } else {
            0.0
        };
        Self {
            total_duration_s: total,
            ema_rate: None,
            last_sample_elapsed_s: None,
            last_sample_out_time_s: 0.0,
            last_emit_elapsed_s: None,
        }
    }

    /// Incorporate one FFmpeg progress block at `elapsed_s` wall time since start.
    pub fn update_at(
        &mut self,
        out_time_s: f64,
        ffmpeg_speed: Option<f64>,
        elapsed_s: f64,
        is_end: bool,
    ) -> Option<JobProgress> {
        let out_time = if out_time_s.is_finite() {
            out_time_s.max(0.0)
        } else {
            0.0
        };
        let valid_ffmpeg_speed = ffmpeg_speed.filter(|s| s.is_finite() && *s > 0.001);

        if is_end {
            let rate = valid_ffmpeg_speed.or(self.ema_rate);
            let final_out = if self.total_duration_s > 0.0 {
                self.total_duration_s.max(out_time)
            } else {
                out_time
            };
            self.last_emit_elapsed_s = Some(elapsed_s);
            return Some(JobProgress {
                percent: 100.0,
                eta_seconds: Some(0.0),
                speed: rate,
                out_time_s: final_out,
                total_duration_s: self.total_duration_s,
            });
        }

        let inst_rate = match self.last_sample_elapsed_s {
            Some(prev_elapsed) if elapsed_s - prev_elapsed >= 0.1 => {
                let delta_wall = elapsed_s - prev_elapsed;
                let delta_media = out_time - self.last_sample_out_time_s;
                if delta_media > 0.0 {
                    Some(delta_media / delta_wall)
                } else {
                    valid_ffmpeg_speed
                }
            }
            _ => valid_ffmpeg_speed,
        };

        self.last_sample_elapsed_s = Some(elapsed_s);
        self.last_sample_out_time_s = out_time;

        if let Some(rate) = inst_rate.filter(|r| r.is_finite() && *r > 0.001) {
            self.ema_rate = Some(match self.ema_rate {
                Some(prev) => EMA_ALPHA * rate + (1.0 - EMA_ALPHA) * prev,
                None => rate,
            });
        }

        if let Some(prev_emit) = self.last_emit_elapsed_s {
            if elapsed_s - prev_emit < MIN_EMIT_INTERVAL_S {
                return None;
            }
        }
        self.last_emit_elapsed_s = Some(elapsed_s);

        let percent = if self.total_duration_s > 0.0 {
            ((out_time / self.total_duration_s) * 100.0).clamp(0.0, 99.9) as f32
        } else {
            0.0
        };

        let eta_seconds = if elapsed_s >= MIN_ETA_ELAPSED_S
            && out_time > MIN_ETA_MEDIA_S
            && self.total_duration_s > 0.0
        {
            self.ema_rate
                .filter(|r| r.is_finite() && *r > 0.001)
                .map(|rate| (self.total_duration_s - out_time).max(0.0) / rate)
        } else {
            None
        };

        Some(JobProgress {
            percent,
            eta_seconds,
            speed: self.ema_rate.or(valid_ffmpeg_speed),
            out_time_s: out_time,
            total_duration_s: self.total_duration_s,
        })
    }
}

/// Line-by-line parser for FFmpeg's `-progress pipe:1` key/value output.
#[derive(Debug, Default)]
pub(crate) struct FfmpegProgressParser {
    out_time_us: Option<f64>,
    out_time_hms: Option<f64>,
    speed: Option<f64>,
}

impl FfmpegProgressParser {
    pub(crate) fn feed_line(&mut self, line: &str) -> Option<(f64, Option<f64>, bool)> {
        let trimmed = line.trim();
        let (key, val) = trimmed.split_once('=')?;
        let key = key.trim();
        let val = val.trim();

        match key {
            "out_time_us" => {
                if !val.eq_ignore_ascii_case("N/A") {
                    if let Ok(us) = val.parse::<i64>() {
                        if us >= 0 {
                            self.out_time_us = Some((us as f64) / 1_000_000.0);
                        }
                    }
                }
            }
            "out_time" => {
                if !val.eq_ignore_ascii_case("N/A") && !val.starts_with('-') {
                    if let Some(secs) = parse_hms_seconds(val) {
                        self.out_time_hms = Some(secs);
                    }
                }
            }
            "speed" => {
                if !val.eq_ignore_ascii_case("N/A") {
                    let num = val.trim_end_matches(['x', 'X']).trim();
                    if let Ok(s) = num.parse::<f64>() {
                        if s.is_finite() && s > 0.0 {
                            self.speed = Some(s);
                        }
                    }
                }
            }
            "progress" => {
                let is_end = val == "end";
                if is_end || val == "continue" {
                    let out_time = self.out_time_us.or(self.out_time_hms).unwrap_or(0.0);
                    let speed = self.speed;
                    self.out_time_us = None;
                    self.out_time_hms = None;
                    self.speed = None;
                    return Some((out_time, speed, is_end));
                }
            }
            _ => {}
        }
        None
    }
}

fn parse_hms_seconds(raw: &str) -> Option<f64> {
    let mut parts = raw.split(':');
    let h: f64 = parts.next()?.parse().ok()?;
    let m: f64 = parts.next()?.parse().ok()?;
    let s: f64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let total = h * 3600.0 + m * 60.0 + s;
    if total.is_finite() && total >= 0.0 {
        Some(total)
    } else {
        None
    }
}

/// Summary of a finished export file.
#[derive(Debug, Clone, PartialEq)]
pub struct ExportResult {
    pub path: PathBuf,
    pub bytes: u64,
    pub duration_s: f64,
    pub fit: Option<FitEstimate>,
    pub used_gpu: bool,
    pub fallback_reason: Option<String>,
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
    extract_poster_with_accel(input, output, is_hdr, tonemap, ExportAcceleration::Auto)
}

/// Extract a single SDR thumbnail from the first keyframe (`<= 360p`) honoring `accel`.
pub fn extract_poster_with_accel(
    input: &Path,
    output: &Path,
    is_hdr: bool,
    tonemap: &TonemapConfig,
    accel: ExportAcceleration,
) -> Result<PathBuf, ExportError> {
    ensure_parent_dir(output)?;
    let use_gpu = is_hdr
        && accel == ExportAcceleration::Auto
        && probe_export_capabilities().vulkan_libplacebo;
    if use_gpu && try_extract_poster(input, output, is_hdr, tonemap, true).is_ok() {
        return Ok(output.to_path_buf());
    }
    try_extract_poster(input, output, is_hdr, tonemap, false)
}

fn try_extract_poster(
    input: &Path,
    output: &Path,
    is_hdr: bool,
    tonemap: &TonemapConfig,
    use_vulkan: bool,
) -> Result<PathBuf, ExportError> {
    let temp = temp_sibling(output);
    let vf = if is_hdr {
        if use_vulkan {
            build_hdr_to_sdr_libplacebo_filter(tonemap, Some(360), "yuv420p")
        } else {
            build_hdr_to_sdr_filter(tonemap, Some(360))
        }
    } else {
        build_sdr_scale_filter(Some(360))
    };

    let mut cmd = tool_command(ffmpeg_bin());
    cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
    if use_vulkan && is_hdr {
        append_vulkan_hw_args(&mut cmd);
    }
    cmd.arg("-i")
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
    extract_comparison_frame_with_accel(
        input,
        output,
        time_s,
        is_hdr,
        tonemap,
        ExportAcceleration::Auto,
    )
}

/// Extract a single 720p SDR comparison PNG at `time_s` honoring `accel`.
pub fn extract_comparison_frame_with_accel(
    input: &Path,
    output: &Path,
    time_s: f64,
    is_hdr: bool,
    tonemap: &TonemapConfig,
    accel: ExportAcceleration,
) -> Result<PathBuf, ExportError> {
    ensure_parent_dir(output)?;
    let use_gpu = is_hdr
        && accel == ExportAcceleration::Auto
        && probe_export_capabilities().vulkan_libplacebo;
    if use_gpu && try_extract_comparison_frame(input, output, time_s, is_hdr, tonemap, true).is_ok()
    {
        return Ok(output.to_path_buf());
    }
    try_extract_comparison_frame(input, output, time_s, is_hdr, tonemap, false)
}

fn try_extract_comparison_frame(
    input: &Path,
    output: &Path,
    time_s: f64,
    is_hdr: bool,
    tonemap: &TonemapConfig,
    use_vulkan: bool,
) -> Result<PathBuf, ExportError> {
    let temp = temp_sibling(output);
    let clamped_s = if time_s.is_finite() {
        time_s.max(0.0)
    } else {
        0.0
    };
    let vf = if is_hdr {
        if use_vulkan {
            build_hdr_to_sdr_libplacebo_filter(tonemap, Some(720), "yuv420p")
        } else {
            build_hdr_to_sdr_filter(tonemap, Some(720))
        }
    } else {
        build_sdr_scale_filter(Some(720))
    };

    let mut cmd = tool_command(ffmpeg_bin());
    cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
    if use_vulkan && is_hdr {
        append_vulkan_hw_args(&mut cmd);
    }
    cmd.args(["-ss", &format!("{clamped_s:.3}"), "-i"])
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
    generate_proxy_with_progress(input, output, is_hdr, tonemap, None)
}

/// Generate a 720p 8-bit SDR H.264/AAC MP4 preview proxy while reporting live progress.
pub fn generate_proxy_with_progress(
    input: &Path,
    output: &Path,
    is_hdr: bool,
    tonemap: &TonemapConfig,
    on_progress: Option<ProgressFn<'_>>,
) -> Result<PathBuf, ExportError> {
    generate_proxy_with_options(
        input,
        output,
        is_hdr,
        tonemap,
        ExportAcceleration::Auto,
        on_progress,
    )
    .map(|(path, _, _)| path)
}

/// Generate a 720p 8-bit SDR H.264/AAC MP4 preview proxy with GPU acceleration and CPU fallback.
/// Returns `(output_path, used_gpu, fallback_reason)`.
pub fn generate_proxy_with_options(
    input: &Path,
    output: &Path,
    is_hdr: bool,
    tonemap: &TonemapConfig,
    accel: ExportAcceleration,
    on_progress: Option<ProgressFn<'_>>,
) -> Result<(PathBuf, bool, Option<String>), ExportError> {
    ensure_parent_dir(output)?;
    let probe = probe_media(input)?;
    let effective_hdr = is_hdr || probe.is_hdr;
    let caps = if accel == ExportAcceleration::Auto {
        probe_export_capabilities()
    } else {
        ExportCapabilities::default()
    };
    let use_vulkan = effective_hdr && caps.vulkan_libplacebo;
    let hw_enc = caps.hw_h264;
    let attempt_gpu = use_vulkan || hw_enc.is_some();

    if attempt_gpu {
        match try_generate_proxy(
            input,
            output,
            &probe,
            effective_hdr,
            tonemap,
            use_vulkan,
            hw_enc,
            on_progress,
        ) {
            Ok(()) => return Ok((output.to_path_buf(), true, None)),
            Err(err) => {
                let reason = short_fallback_reason(&err);
                try_generate_proxy(
                    input,
                    output,
                    &probe,
                    effective_hdr,
                    tonemap,
                    false,
                    None,
                    on_progress,
                )?;
                return Ok((output.to_path_buf(), false, Some(reason)));
            }
        }
    }

    try_generate_proxy(
        input,
        output,
        &probe,
        effective_hdr,
        tonemap,
        false,
        None,
        on_progress,
    )?;
    Ok((output.to_path_buf(), false, None))
}

#[allow(clippy::too_many_arguments)]
fn try_generate_proxy(
    input: &Path,
    output: &Path,
    probe: &MediaProbe,
    is_hdr: bool,
    tonemap: &TonemapConfig,
    use_vulkan: bool,
    hw_enc: Option<ExportHwEncoder>,
    on_progress: Option<ProgressFn<'_>>,
) -> Result<(), ExportError> {
    let temp = temp_sibling(output);
    let out_fmt = if hw_enc.is_some() { "nv12" } else { "yuv420p" };
    let vf = if is_hdr {
        if use_vulkan {
            build_hdr_to_sdr_libplacebo_filter(tonemap, Some(720), out_fmt)
        } else {
            build_hdr_to_sdr_filter(tonemap, Some(720))
        }
    } else if hw_enc.is_some() {
        "scale=-2:'min(ih,720)':flags=lanczos,format=nv12".to_string()
    } else {
        build_sdr_scale_filter(Some(720))
    };
    let audio_opts = AudioMixOptions::default();

    let mut cmd = tool_command(ffmpeg_bin());
    cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
    if use_vulkan {
        append_vulkan_hw_args(&mut cmd);
    }
    cmd.arg("-i").arg(input);
    apply_filters_and_audio(
        &mut cmd,
        VideoFilterSpec::Simple(&vf),
        probe.audio_streams,
        &audio_opts,
    );
    if let Some(enc) = hw_enc {
        append_hw_h264_args(&mut cmd, enc, HwH264Mode::Proxy);
    } else {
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
        ]);
    }

    run_atomic_ffmpeg_with_progress(cmd, &temp, output, probe.duration_s, on_progress)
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
    export_clip_range_with_progress(input, output, preset, range, None)
}

/// Export `input` (or an optional `[start_s, end_s]` window) to `output` while reporting live progress.
pub fn export_clip_range_with_progress(
    input: &Path,
    output: &Path,
    preset: &ExportPreset,
    range: Option<TrimRange>,
    on_progress: Option<ProgressFn<'_>>,
) -> Result<ExportResult, ExportError> {
    export_clip_range_with_options(
        input,
        output,
        preset,
        range,
        ExportAcceleration::Auto,
        on_progress,
    )
}

/// Export `input` (or an optional `[start_s, end_s]` window) honoring `accel` with
/// transparent CPU fallback when GPU tonemapping or hardware encoding fails.
pub fn export_clip_range_with_options(
    input: &Path,
    output: &Path,
    preset: &ExportPreset,
    range: Option<TrimRange>,
    accel: ExportAcceleration,
    on_progress: Option<ProgressFn<'_>>,
) -> Result<ExportResult, ExportError> {
    ensure_parent_dir(output)?;
    let probe = probe_media(input)?;
    let clamped_range = match range {
        Some(r) => Some(r.clamped_to(probe.duration_s)?),
        None => None,
    };
    let effective_duration_s = clamped_range.map_or(probe.duration_s, |r| r.duration_s());

    let caps = if accel == ExportAcceleration::Auto {
        probe_export_capabilities()
    } else {
        ExportCapabilities::default()
    };

    let (use_vulkan, hw_enc) = match preset {
        // Discord tight-cap fitting always encodes on libx264 for accurate bitrate control,
        // while still using Vulkan libplacebo for HDR->SDR tonemapping when available.
        ExportPreset::Discord { .. } => (probe.is_hdr && caps.vulkan_libplacebo, None),
        ExportPreset::YouTube {
            passthrough_hdr, ..
        } => {
            let is_copy = *passthrough_hdr
                && probe.is_hdr
                && passthrough_video_tag(&probe.video_codec).is_some();
            if is_copy {
                (false, None)
            } else {
                (probe.is_hdr && caps.vulkan_libplacebo, caps.hw_h264)
            }
        }
        ExportPreset::TikTok { .. } => {
            // TikTok reframe graph runs CPU crop/blur/overlay after tonemapping; keep
            // libplacebo for HDR->SDR and HW H.264 for final encode when available.
            (probe.is_hdr && caps.vulkan_libplacebo, caps.hw_h264)
        }
        ExportPreset::Custom {
            hdr_passthrough, ..
        } => {
            let is_copy = *hdr_passthrough
                && probe.is_hdr
                && passthrough_video_tag(&probe.video_codec).is_some();
            if is_copy {
                (false, None)
            } else {
                (probe.is_hdr && caps.vulkan_libplacebo, caps.hw_h264)
            }
        }
    };

    let attempt_gpu = use_vulkan || hw_enc.is_some();
    let (fit, used_gpu, fallback_reason) = if attempt_gpu {
        match try_export_clip(
            input,
            output,
            &probe,
            preset,
            clamped_range,
            effective_duration_s,
            use_vulkan,
            hw_enc,
            on_progress,
        ) {
            Ok(fit) => (fit, true, None),
            Err(ExportError::ExceedsUploadCap(e)) => return Err(ExportError::ExceedsUploadCap(e)),
            Err(ExportError::Unsupported(e)) => return Err(ExportError::Unsupported(e)),
            Err(err) => {
                let reason = short_fallback_reason(&err);
                let fit = try_export_clip(
                    input,
                    output,
                    &probe,
                    preset,
                    clamped_range,
                    effective_duration_s,
                    false,
                    None,
                    on_progress,
                )?;
                (fit, false, Some(reason))
            }
        }
    } else {
        let fit = try_export_clip(
            input,
            output,
            &probe,
            preset,
            clamped_range,
            effective_duration_s,
            false,
            None,
            on_progress,
        )?;
        (fit, false, None)
    };

    let bytes = fs::metadata(output)?.len();
    let final_probe = probe_media(output).ok();
    let duration_s = final_probe.map_or(effective_duration_s, |p| p.duration_s);

    Ok(ExportResult {
        path: output.to_path_buf(),
        bytes,
        duration_s,
        fit,
        used_gpu,
        fallback_reason,
    })
}

#[allow(clippy::too_many_arguments)]
fn try_export_clip(
    input: &Path,
    output: &Path,
    probe: &MediaProbe,
    preset: &ExportPreset,
    clamped_range: Option<TrimRange>,
    effective_duration_s: f64,
    use_vulkan: bool,
    hw_enc: Option<ExportHwEncoder>,
    on_progress: Option<ProgressFn<'_>>,
) -> Result<Option<FitEstimate>, ExportError> {
    let temp = temp_sibling(output);
    let mut cmd = tool_command(ffmpeg_bin());
    cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
    if use_vulkan {
        append_vulkan_hw_args(&mut cmd);
    }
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
                if use_vulkan {
                    build_hdr_to_sdr_libplacebo_filter(tonemap, height, "yuv420p")
                } else {
                    build_hdr_to_sdr_filter(tonemap, height)
                }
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
            if let Some(tag) = (*passthrough_hdr && probe.is_hdr)
                .then(|| passthrough_video_tag(&probe.video_codec))
                .flatten()
            {
                apply_filters_and_audio(&mut cmd, VideoFilterSpec::None, probe.audio_streams, audio);
                cmd.args(["-c:v", "copy", "-tag:v", tag, "-movflags", "+faststart"]);
                if clamped_range.is_some() {
                    cmd.args(["-avoid_negative_ts", "make_zero"]);
                }
            } else {
                let out_fmt = if hw_enc.is_some() { "nv12" } else { "yuv420p" };
                let vf = if probe.is_hdr {
                    if use_vulkan {
                        build_hdr_to_sdr_libplacebo_filter(tonemap, None, out_fmt)
                    } else {
                        build_hdr_to_sdr_filter(tonemap, None)
                    }
                } else if hw_enc.is_some() {
                    "format=nv12".to_string()
                } else {
                    build_sdr_scale_filter(None)
                };
                apply_filters_and_audio(
                    &mut cmd,
                    VideoFilterSpec::Simple(&vf),
                    probe.audio_streams,
                    audio,
                );
                if let Some(enc) = hw_enc {
                    let target_bps = if probe.height >= 2160 {
                        35_000_000
                    } else if probe.height >= 1440 {
                        20_000_000
                    } else {
                        12_000_000
                    };
                    append_hw_h264_args(
                        &mut cmd,
                        enc,
                        HwH264Mode::Bitrate {
                            target_bps,
                            max_bps: target_bps * 3 / 2,
                            buf_bps: target_bps * 2,
                        },
                    );
                } else {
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
                    owned_filter = if probe.is_hdr && use_vulkan {
                        build_tiktok_centre_crop_libplacebo_filter(tonemap)
                    } else {
                        build_tiktok_centre_crop_filter(probe.is_hdr, tonemap)
                    };
                    VideoFilterSpec::Simple(&owned_filter)
                }
                TikTokReframe::BlurredBars => {
                    owned_filter = if probe.is_hdr && use_vulkan {
                        build_tiktok_blurred_bars_libplacebo_complex(tonemap)
                    } else {
                        build_tiktok_blurred_bars_complex(probe.is_hdr, tonemap)
                    };
                    VideoFilterSpec::Complex(&owned_filter)
                }
            };
            apply_filters_and_audio(&mut cmd, spec, probe.audio_streams, audio);
            if let Some(enc) = hw_enc {
                append_hw_h264_args(
                    &mut cmd,
                    enc,
                    HwH264Mode::Bitrate {
                        target_bps: 10_000_000,
                        max_bps: 15_000_000,
                        buf_bps: 20_000_000,
                    },
                );
            } else {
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
            }
            None
        }
        ExportPreset::Custom {
            max_height,
            video_bitrate_bps,
            hdr_passthrough,
            tonemap,
            audio,
        } => {
            if let Some(tag) = (*hdr_passthrough && probe.is_hdr)
                .then(|| passthrough_video_tag(&probe.video_codec))
                .flatten()
            {
                if max_height.is_some() {
                    return Err(ExportError::Unsupported(
                        "custom HDR passthrough cannot resize without re-encoding".to_string(),
                    ));
                }
                apply_filters_and_audio(&mut cmd, VideoFilterSpec::None, probe.audio_streams, audio);
                cmd.args(["-c:v", "copy", "-tag:v", tag, "-movflags", "+faststart"]);
                if clamped_range.is_some() {
                    cmd.args(["-avoid_negative_ts", "make_zero"]);
                }
            } else {
                let out_fmt = if hw_enc.is_some() { "nv12" } else { "yuv420p" };
                let vf = if probe.is_hdr {
                    if use_vulkan {
                        build_hdr_to_sdr_libplacebo_filter(tonemap, *max_height, out_fmt)
                    } else {
                        build_hdr_to_sdr_filter(tonemap, *max_height)
                    }
                } else if hw_enc.is_some() {
                    match max_height {
                        Some(h) => format!("scale=-2:'min(ih,{h})':flags=lanczos,format=nv12"),
                        None => "format=nv12".to_string(),
                    }
                } else {
                    build_sdr_scale_filter(*max_height)
                };
                apply_filters_and_audio(
                    &mut cmd,
                    VideoFilterSpec::Simple(&vf),
                    probe.audio_streams,
                    audio,
                );
                let target_bps = (*video_bitrate_bps).max(300_000);
                if let Some(enc) = hw_enc {
                    append_hw_h264_args(
                        &mut cmd,
                        enc,
                        HwH264Mode::Bitrate {
                            target_bps,
                            max_bps: target_bps * 3 / 2,
                            buf_bps: target_bps * 2,
                        },
                    );
                } else {
                    let vb = target_bps.to_string();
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
            }
            None
        }
    };

    run_atomic_ffmpeg_with_progress(cmd, &temp, output, effective_duration_s, on_progress)?;
    Ok(fit)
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

/// Execute `cmd` (without an output argument yet), appending `-nostats -progress pipe:1`
/// and `temp`, streaming progress to `on_progress`, and atomically moving `temp` to `output`.
pub(crate) fn run_atomic_ffmpeg_with_progress(
    mut cmd: Command,
    temp: &Path,
    output: &Path,
    total_duration_s: f64,
    on_progress: Option<ProgressFn<'_>>,
) -> Result<(), ExportError> {
    cmd.args(["-nostats", "-progress", "pipe:1"])
        .arg(temp)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            let _ = fs::remove_file(temp);
            return Err(ExportError::Ffmpeg(format!(
                "failed to invoke ffmpeg: {err}"
            )));
        }
    };

    let stderr_handle = child.stderr.take().map(|mut stderr| {
        thread::spawn(move || {
            let mut buf = String::new();
            let _ = stderr.read_to_string(&mut buf);
            buf
        })
    });

    if let Some(stdout) = child.stdout.take() {
        let started = Instant::now();
        let mut parser = FfmpegProgressParser::default();
        let mut estimator = ProgressEstimator::new(total_duration_s);
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if let Some((out_time_s, speed, is_end)) = parser.feed_line(&line) {
                        if let Some(cb) = on_progress {
                            let elapsed_s = started.elapsed().as_secs_f64();
                            if let Some(progress) =
                                estimator.update_at(out_time_s, speed, elapsed_s, is_end)
                            {
                                cb(progress);
                            }
                        }
                    }
                }
                Err(_) => break,
            }
        }
    }

    let status = child.wait();
    let stderr_text = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    match status {
        Ok(st) if st.success() => {
            if output.exists() {
                let _ = fs::remove_file(output);
            }
            fs::rename(temp, output)?;
            Ok(())
        }
        Ok(_) => {
            let _ = fs::remove_file(temp);
            Err(ExportError::Ffmpeg(stderr_text.trim().to_string()))
        }
        Err(err) => {
            let _ = fs::remove_file(temp);
            Err(ExportError::Ffmpeg(format!(
                "failed waiting for ffmpeg: {err}"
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

    #[test]
    fn ffmpeg_progress_parser_handles_us_hms_na_and_speed() {
        let mut parser = FfmpegProgressParser::default();
        assert_eq!(parser.feed_line("frame=12"), None);
        assert_eq!(parser.feed_line("out_time_us=1500000"), None);
        assert_eq!(parser.feed_line("speed=2.50x"), None);
        assert_eq!(
            parser.feed_line("progress=continue"),
            Some((1.5, Some(2.5), false))
        );

        // N/A out_time_us falls back to out_time HMS.
        assert_eq!(parser.feed_line("out_time_us=N/A"), None);
        assert_eq!(parser.feed_line("out_time=00:01:02.500000"), None);
        assert_eq!(parser.feed_line("speed=N/A"), None);
        assert_eq!(parser.feed_line("progress=end"), Some((62.5, None, true)));
    }

    #[test]
    fn progress_estimator_warms_up_smooths_throttles_and_finishes() {
        let mut est = ProgressEstimator::new(20.0);

        // Initial sample before 0.5s warmup emits percentage but no speculative ETA.
        let p0 = est
            .update_at(0.5, Some(2.0), 0.25, false)
            .expect("first emit");
        assert!((p0.percent - 2.5).abs() < 0.01);
        assert_eq!(p0.eta_seconds, None);

        // Sample within 250ms throttle window is dropped.
        assert!(est.update_at(1.0, Some(2.0), 0.40, false).is_none());

        // After 0.5s warmup, smoothed ETA is reported.
        let p1 = est
            .update_at(4.0, Some(2.0), 1.0, false)
            .expect("post-warmup emit");
        assert!((p1.percent - 20.0).abs() < 0.01);
        let eta = p1.eta_seconds.expect("eta after warmup");
        assert!(eta > 0.0 && eta < 20.0);

        // End always emits 100% and 0s ETA regardless of throttle window.
        let done = est.update_at(20.0, Some(2.5), 1.05, true).expect("end emit");
        assert_eq!(done.percent, 100.0);
        assert_eq!(done.eta_seconds, Some(0.0));
    }

    #[test]
    fn passthrough_video_tag_supports_hevc_and_av1() {
        assert_eq!(passthrough_video_tag("hevc"), Some("hvc1"));
        assert_eq!(passthrough_video_tag("HEVC"), Some("hvc1"));
        assert_eq!(passthrough_video_tag("av1"), Some("av01"));
        assert_eq!(passthrough_video_tag("AV1"), Some("av01"));
        assert_eq!(passthrough_video_tag("h264"), None);
    }

    #[test]
    fn export_acceleration_serde_round_trips() {
        assert_eq!(ExportAcceleration::default(), ExportAcceleration::Auto);
        assert_eq!(
            serde_json::to_string(&ExportAcceleration::Auto).unwrap(),
            "\"auto\""
        );
        assert_eq!(
            serde_json::to_string(&ExportAcceleration::CpuOnly).unwrap(),
            "\"cpu_only\""
        );
        assert_eq!(
            serde_json::from_str::<ExportAcceleration>("\"cpu_only\"").unwrap(),
            ExportAcceleration::CpuOnly
        );
    }
}
