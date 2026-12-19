//! Keyframe-snapped stream-copy and exact re-encode trimming for MKV masters.
//!
//! Trimming always writes a new MKV master plus a matching `.bloop.json`
//! sidecar so the original recording is never modified.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::runner::{
    ensure_parent_dir, ffmpeg_bin, ffprobe_bin, probe_media, run_atomic_ffmpeg_with_progress,
    temp_sibling, tool_command, ExportError, MediaProbe, ProgressFn,
};

const MIN_TRIM_DURATION_S: f64 = 0.05;

/// How a master trim cuts at the requested In/Out timestamps (design spec §7.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrimMode {
    /// Stream-copy snapped to the nearest keyframe at or before `start_s`.
    #[default]
    Fast,
    /// Frame-accurate re-encode preserving 10-bit PQ HDR (or 8-bit SDR) and Opus stems.
    Exact,
}

impl TrimMode {
    pub fn as_str(self) -> &'static str {
        match self {
            TrimMode::Fast => "fast",
            TrimMode::Exact => "exact",
        }
    }
}

/// Time window `[start_s, end_s]` in seconds relative to the start of a clip.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TrimRange {
    pub start_s: f64,
    pub end_s: f64,
}

impl TrimRange {
    /// Validate that `start_s` and `end_s` are finite, non-negative, and span at least 50 ms.
    pub fn new(start_s: f64, end_s: f64) -> Result<Self, ExportError> {
        if !start_s.is_finite() || !end_s.is_finite() {
            return Err(ExportError::Unsupported(
                "trim timestamps must be finite numbers".to_string(),
            ));
        }
        if start_s < 0.0 {
            return Err(ExportError::Unsupported(
                "trim start time cannot be negative".to_string(),
            ));
        }
        if end_s <= start_s + MIN_TRIM_DURATION_S {
            return Err(ExportError::Unsupported(
                "trim window must be longer than 0.05 seconds".to_string(),
            ));
        }
        Ok(Self { start_s, end_s })
    }

    /// Length of the selected window in seconds.
    pub fn duration_s(self) -> f64 {
        (self.end_s - self.start_s).max(0.0)
    }

    /// Clamp `end_s` against `total_duration_s` (when known) and re-validate.
    pub fn clamped_to(self, total_duration_s: f64) -> Result<Self, ExportError> {
        let mut range = Self::new(self.start_s, self.end_s)?;
        if total_duration_s.is_finite() && total_duration_s > 0.0 {
            range.end_s = range.end_s.min(total_duration_s);
        }
        Self::new(range.start_s, range.end_s)
    }
}

/// Summary of a newly written trimmed MKV master.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrimResult {
    pub path: PathBuf,
    pub bytes: u64,
    pub mode: TrimMode,
    pub actual_start_s: f64,
    pub duration_s: f64,
}

/// Probe video keyframe presentation timestamps (in seconds) using `ffprobe`.
pub fn probe_keyframes(path: &Path) -> Result<Vec<f64>, ExportError> {
    let output = tool_command(ffprobe_bin())
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-skip_frame",
            "nokey",
            "-show_entries",
            "packet=pts_time",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output()
        .map_err(|err| ExportError::Probe(format!("failed to invoke ffprobe: {err}")))?;

    if !output.status.success() {
        return Err(ExportError::Probe(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }

    let mut keyframes: Vec<f64> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.trim().trim_end_matches(',').parse::<f64>().ok())
        .filter(|t| t.is_finite() && *t >= 0.0)
        .collect();

    keyframes.sort_by(|a, b| a.total_cmp(b));
    let mut deduped: Vec<f64> = Vec::with_capacity(keyframes.len());
    for ts in keyframes {
        if deduped
            .last()
            .is_none_or(|prev| (ts - *prev).abs() > 1e-4)
        {
            deduped.push(ts);
        }
    }
    Ok(deduped)
}

/// Snap `requested_start_s` backward to the nearest keyframe at or before it.
pub fn snap_start_to_keyframe(requested_start_s: f64, keyframes: &[f64]) -> f64 {
    let req = requested_start_s.max(0.0);
    if req <= 0.001 {
        return 0.0;
    }
    if keyframes.is_empty() {
        return req;
    }
    keyframes
        .iter()
        .copied()
        .rfind(|kf| *kf <= req + 0.001)
        .unwrap_or(0.0)
}

/// Pick a non-colliding sibling `.trim.mkv` path next to `input`.
pub fn default_trimmed_path(input: &Path) -> PathBuf {
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("clip");
    let candidate = input.with_file_name(format!("{stem}.trim.mkv"));
    if !candidate.exists() {
        return candidate;
    }
    for n in 2..10_000 {
        let numbered = input.with_file_name(format!("{stem}.trim-{n}.mkv"));
        if !numbered.exists() {
            return numbered;
        }
    }
    input.with_file_name(format!("{stem}.trim-overflow.mkv"))
}

/// Trim an MKV master `input` over `range` into a new MKV file `output`, writing a
/// matching `.bloop.json` sidecar next to `output`.
pub fn trim_clip(
    input: &Path,
    output: &Path,
    range: TrimRange,
    mode: TrimMode,
) -> Result<TrimResult, ExportError> {
    trim_clip_with_options(input, output, range, mode, None, None)
}

/// Trim an MKV master `input` over `range` into `output`, optionally placing the
/// `.bloop.json` sidecar in `sidecar_dir` and reporting live progress.
pub fn trim_clip_with_options(
    input: &Path,
    output: &Path,
    range: TrimRange,
    mode: TrimMode,
    sidecar_dir: Option<&Path>,
    on_progress: Option<ProgressFn<'_>>,
) -> Result<TrimResult, ExportError> {
    if paths_match(input, output) {
        return Err(ExportError::Unsupported(
            "trimmed output must not overwrite the original master".to_string(),
        ));
    }

    let probe = probe_media(input)?;
    let clamped = range.clamped_to(probe.duration_s)?;
    ensure_parent_dir(output)?;
    let temp = temp_sibling(output);

    let (actual_start_s, target_dur, cmd) = match mode {
        TrimMode::Fast => {
            let keyframes = probe_keyframes(input).unwrap_or_default();
            let snapped = snap_start_to_keyframe(clamped.start_s, &keyframes);
            let dur = (clamped.end_s - snapped).max(0.1);

            let mut cmd = tool_command(ffmpeg_bin());
            cmd.args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-ss",
                &format!("{snapped:.6}"),
                "-i",
            ])
            .arg(input)
            .args([
                "-t",
                &format!("{dur:.6}"),
                "-map",
                "0:v:0",
                "-map",
                "0:a?",
                "-map_metadata",
                "0",
                "-c",
                "copy",
                "-avoid_negative_ts",
                "make_zero",
            ]);
            (snapped, dur, cmd)
        }
        TrimMode::Exact => {
            let start = clamped.start_s;
            let dur = clamped.duration_s();

            let mut cmd = tool_command(ffmpeg_bin());
            cmd.args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-ss",
                &format!("{start:.6}"),
                "-i",
            ])
            .arg(input)
            .args([
                "-t",
                &format!("{dur:.6}"),
                "-map",
                "0:v:0",
                "-map",
                "0:a?",
                "-map_metadata",
                "0",
            ]);

            if probe.is_hdr {
                cmd.args([
                    "-c:v",
                    "libx265",
                    "-preset",
                    "fast",
                    "-crf",
                    "16",
                    "-pix_fmt",
                    "yuv420p10le",
                    "-x265-params",
                    "log-level=error:repeat-headers=1",
                    "-color_primaries",
                    "bt2020",
                    "-color_trc",
                    "smpte2084",
                    "-colorspace",
                    "bt2020nc",
                    "-color_range",
                    "tv",
                ]);
            } else {
                cmd.args([
                    "-c:v",
                    "libx264",
                    "-preset",
                    "fast",
                    "-crf",
                    "16",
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
                ]);
            }

            if probe.audio_streams > 0 {
                cmd.args(["-c:a", "libopus", "-b:a", "128k"]);
            } else {
                cmd.arg("-an");
            }
            (start, dur, cmd)
        }
    };

    run_atomic_ffmpeg_with_progress(cmd, &temp, output, target_dur, on_progress)?;

    let bytes = fs::metadata(output)?.len();
    let final_duration_s = probe_media(output)
        .ok()
        .map(|p| p.duration_s)
        .filter(|d| *d > 0.0)
        .unwrap_or(target_dur);

    write_trimmed_sidecar(
        input,
        output,
        sidecar_dir,
        &probe,
        actual_start_s,
        final_duration_s,
    )?;

    Ok(TrimResult {
        path: output.to_path_buf(),
        bytes,
        mode,
        actual_start_s,
        duration_s: final_duration_s,
    })
}

fn sidecar_path(path: &Path, sidecar_dir: Option<&Path>) -> PathBuf {
    match sidecar_dir {
        Some(dir) => {
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("clip");
            dir.join(format!("{stem}.bloop.json"))
        }
        None => path.with_extension("bloop.json"),
    }
}

fn write_trimmed_sidecar(
    input: &Path,
    output: &Path,
    sidecar_dir: Option<&Path>,
    probe: &MediaProbe,
    actual_start_s: f64,
    duration_s: f64,
) -> Result<(), ExportError> {
    let start_offset_ns = (actual_start_s * 1_000_000_000.0).round() as i64;
    let duration_ns = (duration_s * 1_000_000_000.0).round().max(0.0) as i64;

    let src_sidecar = match sidecar_dir {
        Some(dir) => {
            let candidate = sidecar_path(input, Some(dir));
            if candidate.exists() {
                candidate
            } else {
                input.with_extension("bloop.json")
            }
        }
        None => input.with_extension("bloop.json"),
    };
    let out_json: Value = if let Ok(raw) = fs::read_to_string(&src_sidecar) {
        if let Ok(mut parsed) = serde_json::from_str::<Value>(&raw) {
            let orig_start = parsed
                .get("start_ns")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if let Some(obj) = parsed.as_object_mut() {
                obj.insert(
                    "start_ns".to_string(),
                    json!(orig_start.saturating_add(start_offset_ns)),
                );
                obj.insert("duration_ns".to_string(), json!(duration_ns));
                obj.insert("truncated".to_string(), json!(false));
                obj.insert("favorite".to_string(), json!(false));
            }
            parsed
        } else {
            default_sidecar_json(probe, start_offset_ns, duration_ns)
        }
    } else {
        default_sidecar_json(probe, start_offset_ns, duration_ns)
    };

    let dst_sidecar = sidecar_path(output, sidecar_dir);
    ensure_parent_dir(&dst_sidecar)?;
    let serialized = serde_json::to_string(&out_json)
        .map_err(|err| ExportError::Unsupported(format!("sidecar serialization failed: {err}")))?;
    fs::write(dst_sidecar, serialized)?;
    Ok(())
}

fn default_sidecar_json(probe: &MediaProbe, start_ns: i64, duration_ns: i64) -> Value {
    let color = if probe.is_hdr {
        json!({
            "primaries": "bt2020",
            "transfer": "pq",
            "matrix": "bt2020nc",
            "range": "limited",
            "peak_nits": 1000.0
        })
    } else {
        json!({
            "primaries": "bt709",
            "transfer": "srgb",
            "matrix": "bt709",
            "range": "limited",
            "peak_nits": null
        })
    };
    json!({
        "color": color,
        "start_ns": start_ns,
        "duration_ns": duration_ns,
        "truncated": false
    })
}

fn paths_match(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_range_validates_and_clamps() {
        assert!(TrimRange::new(-0.1, 1.0).is_err());
        assert!(TrimRange::new(2.0, 2.0).is_err());
        assert!(TrimRange::new(1.0, 1.02).is_err());
        assert!(TrimRange::new(f64::NAN, 3.0).is_err());

        let r = TrimRange::new(1.5, 12.0).unwrap();
        let clamped = r.clamped_to(5.0).unwrap();
        assert!((clamped.start_s - 1.5).abs() < 1e-9);
        assert!((clamped.end_s - 5.0).abs() < 1e-9);
        assert!((clamped.duration_s() - 3.5).abs() < 1e-9);

        assert!(TrimRange::new(4.98, 6.0).unwrap().clamped_to(5.0).is_err());
    }

    #[test]
    fn snap_start_picks_keyframe_at_or_before_request() {
        let kfs = [0.0, 1.0, 2.0, 3.0];
        assert_eq!(snap_start_to_keyframe(0.0, &kfs), 0.0);
        assert_eq!(snap_start_to_keyframe(1.45, &kfs), 1.0);
        assert_eq!(snap_start_to_keyframe(2.0, &kfs), 2.0);
        assert_eq!(snap_start_to_keyframe(0.4, &kfs), 0.0);
        assert_eq!(snap_start_to_keyframe(1.25, &[]), 1.25);
    }

    #[test]
    fn default_trimmed_path_avoids_existing_collision() {
        let dir = std::env::temp_dir().join(format!("bloop-trim-name-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let master = dir.join("clip-10.mkv");
        let first = default_trimmed_path(&master);
        assert_eq!(first, dir.join("clip-10.trim.mkv"));
        fs::write(&first, b"stub").unwrap();

        let second = default_trimmed_path(&master);
        assert_eq!(second, dir.join("clip-10.trim-2.mkv"));

        let _ = fs::remove_dir_all(&dir);
    }
}
