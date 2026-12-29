//! Per-stem normalized audio waveform extraction for the clip trimmer timeline.

use std::path::Path;
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::runner::{ffmpeg_bin, probe_media, ExportError};

const MAX_WAVEFORM_STREAMS: usize = 4;
const WAVEFORM_SAMPLE_RATE: &str = "4000";

/// Normalized waveform peaks for one audio stream inside a clip.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaveformStem {
    pub index: usize,
    pub title: String,
    pub kind: String,
    pub peaks: Vec<f32>,
}

/// Multi-stem audio waveform envelope for one clip.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClipWaveform {
    pub duration_s: f64,
    pub buckets: usize,
    pub stems: Vec<WaveformStem>,
}

/// Classify a track title into `"mic"`, `"mix"`, or `"system"` for UI colouring.
pub fn classify_stem_kind(title: &str) -> &'static str {
    let lower = title.to_ascii_lowercase();
    if lower.contains("mic") {
        "mic"
    } else if lower.contains("mix") {
        "mix"
    } else {
        "system"
    }
}

/// Compute `buckets` normalized peak amplitude values in `0.0..=1.0` from mono PCM samples.
pub fn compute_waveform_peaks(samples: &[f32], buckets: usize) -> Vec<f32> {
    if buckets == 0 {
        return Vec::new();
    }
    if samples.is_empty() {
        return vec![0.0; buckets];
    }

    let mut raw = vec![0.0_f32; buckets];
    let len = samples.len();
    for (b, slot) in raw.iter_mut().enumerate() {
        let start = (b * len) / buckets;
        let mut end = ((b + 1) * len) / buckets;
        if end <= start {
            end = (start + 1).min(len);
        }
        let mut peak = 0.0_f32;
        for &sample in &samples[start..end] {
            if sample.is_finite() {
                let a = sample.abs();
                if a > peak {
                    peak = a;
                }
            }
        }
        *slot = peak.clamp(0.0, 1.0);
    }

    raw
}

/// Extract per-stem normalized audio waveforms (up to 4 streams) from `clip_path`.
pub fn extract_clip_waveform(clip_path: &Path, buckets: usize) -> Result<ClipWaveform, ExportError> {
    let safe_buckets = buckets.clamp(32, 1024);
    let probe = probe_media(clip_path)?;
    let stream_count = probe.audio_streams.min(MAX_WAVEFORM_STREAMS);
    let mut stems = Vec::with_capacity(stream_count);

    for idx in 0..stream_count {
        let title = probe
            .audio_stream_titles
            .get(idx)
            .cloned()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| format!("Audio {}", idx + 1));
        let kind = classify_stem_kind(&title).to_string();

        let mut cmd = Command::new(ffmpeg_bin());
        cmd.args(["-v", "error", "-i"])
            .arg(clip_path)
            .args([
                "-map",
                &format!("0:a:{idx}"),
                "-ac",
                "1",
                "-ar",
                WAVEFORM_SAMPLE_RATE,
                "-f",
                "f32le",
                "pipe:1",
            ]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let output = cmd.output().map_err(ExportError::Io)?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(ExportError::Ffmpeg(format!(
                "waveform extraction failed for stream {idx}: {}",
                stderr.trim()
            )));
        }

        let samples: Vec<f32> = output
            .stdout
            .as_chunks::<4>()
            .0
            .iter()
            .map(|chunk| f32::from_le_bytes(*chunk))
            .collect();
        let peaks = compute_waveform_peaks(&samples, safe_buckets);
        stems.push(WaveformStem {
            index: idx,
            title,
            kind,
            peaks,
        });
    }

    Ok(ClipWaveform {
        duration_s: probe.duration_s.max(0.0),
        buckets: safe_buckets,
        stems,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_waveform_peaks_handles_empty_silence_impulse_and_short_inputs() {
        assert_eq!(compute_waveform_peaks(&[], 8), vec![0.0; 8]);
        assert_eq!(compute_waveform_peaks(&[0.0; 64], 8), vec![0.0; 8]);
        assert_eq!(compute_waveform_peaks(&[0.5, -0.8], 0), Vec::<f32>::new());

        let mut impulse = vec![0.0_f32; 100];
        impulse[75] = -0.9;
        impulse[76] = f32::NAN;
        let peaks = compute_waveform_peaks(&impulse, 10);
        assert_eq!(peaks.len(), 10);
        assert!((peaks[7] - 0.9).abs() < 1e-5);
        assert!(peaks.iter().enumerate().all(|(i, &p)| i == 7 || p == 0.0));

        // Shorter than bucket count still fills every bucket deterministically.
        let short = compute_waveform_peaks(&[0.25, 1.5], 6);
        assert_eq!(short.len(), 6);
        assert_eq!(short[0], 0.25);
        assert_eq!(short[5], 1.0); // clamped
    }

    #[test]
    fn classify_stem_kind_maps_titles() {
        assert_eq!(classify_stem_kind("Mic"), "mic");
        assert_eq!(classify_stem_kind("Microphone (USB)"), "mic");
        assert_eq!(classify_stem_kind("Mix"), "mix");
        assert_eq!(classify_stem_kind("System"), "system");
        assert_eq!(classify_stem_kind("Discord"), "system");
    }
}
