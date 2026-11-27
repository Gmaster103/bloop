//! Upload-cap bit-budget fitting for Discord exports (design spec §7.9).

use serde::{Deserialize, Serialize};

/// Container/muxer overhead margin reserved upfront so exported files never
/// slightly overshoot Discord's upload limit.
const CONTAINER_OVERHEAD_NUM: u64 = 97;
const CONTAINER_OVERHEAD_DEN: u64 = 100;

/// Bitrate tiers used to present side-by-side fit estimates before encoding.
pub const NATIVE_VIDEO_BPS: u64 = 8_000_000;
pub const STEP_DOWN_VIDEO_BPS: u64 = 4_000_000;
pub const FLOOR_VIDEO_BPS: u64 = 1_200_000;
pub const DEFAULT_AUDIO_BPS: u64 = 128_000;

const MIB: u64 = 1024 * 1024;

/// User's Discord upload tier or custom size limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscordPlan {
    Free,
    NitroBasic,
    Nitro,
    Custom(u64),
}

/// Versioned table of Discord upload limits in bytes (overridable in settings).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadCapTable {
    pub version: u32,
    pub free_bytes: u64,
    pub nitro_basic_bytes: u64,
    pub nitro_bytes: u64,
}

impl Default for UploadCapTable {
    fn default() -> Self {
        Self {
            version: 1,
            free_bytes: 10 * MIB,
            nitro_basic_bytes: 50 * MIB,
            nitro_bytes: 500 * MIB,
        }
    }
}

impl UploadCapTable {
    /// Byte cap corresponding to `plan`.
    pub fn cap_for(&self, plan: &DiscordPlan) -> u64 {
        match *plan {
            DiscordPlan::Free => self.free_bytes,
            DiscordPlan::NitroBasic => self.nitro_basic_bytes,
            DiscordPlan::Nitro => self.nitro_bytes,
            DiscordPlan::Custom(bytes) => bytes,
        }
    }
}

/// Side-by-side upload fit calculation produced before invoking FFmpeg.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FitEstimate {
    pub cap_bytes: u64,
    pub usable_bytes: u64,
    pub clip_duration_s: f64,
    /// Seconds that fit at native 1080p quality (8 Mbps video).
    pub native_fit_s: f64,
    /// Seconds that fit at one step-down 720p quality (4 Mbps video).
    pub step_down_fit_s: f64,
    /// Maximum seconds that fit at the quality floor (720p @ 1.2 Mbps video).
    pub floor_fit_s: f64,
    /// Whether the entire clip fits at or above the quality floor.
    pub fits_whole_clip: bool,
    pub recommended_height: u32,
    pub recommended_video_bps: u64,
    pub audio_bps: u64,
}

/// Compute pre-encode upload-cap fit metrics for a clip of `duration_s`.
pub fn compute_fit(duration_s: f64, cap_bytes: u64, audio_bps: u64) -> FitEstimate {
    let duration = duration_s.max(0.1);
    let usable_bytes = cap_bytes * CONTAINER_OVERHEAD_NUM / CONTAINER_OVERHEAD_DEN;
    let usable_bits = (usable_bytes as f64) * 8.0;

    let native_fit_s = usable_bits / (NATIVE_VIDEO_BPS + audio_bps) as f64;
    let step_down_fit_s = usable_bits / (STEP_DOWN_VIDEO_BPS + audio_bps) as f64;
    let floor_fit_s = usable_bits / (FLOOR_VIDEO_BPS + audio_bps) as f64;

    let budget_total_bps = (usable_bits / duration).floor() as u64;
    let budget_video_bps = budget_total_bps.saturating_sub(audio_bps);

    let (fits_whole_clip, recommended_height, recommended_video_bps) = if duration <= native_fit_s {
        (true, 1080, NATIVE_VIDEO_BPS)
    } else if duration <= step_down_fit_s {
        (
            true,
            720,
            budget_video_bps.clamp(STEP_DOWN_VIDEO_BPS, NATIVE_VIDEO_BPS),
        )
    } else if duration <= floor_fit_s {
        (
            true,
            720,
            budget_video_bps.clamp(FLOOR_VIDEO_BPS, STEP_DOWN_VIDEO_BPS),
        )
    } else {
        (false, 720, FLOOR_VIDEO_BPS)
    };

    FitEstimate {
        cap_bytes,
        usable_bytes,
        clip_duration_s: duration,
        native_fit_s,
        step_down_fit_s,
        floor_fit_s,
        fits_whole_clip,
        recommended_height,
        recommended_video_bps,
        audio_bps,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_clip_fits_native_1080p_on_free_tier() {
        let caps = UploadCapTable::default();
        let fit = compute_fit(5.0, caps.cap_for(&DiscordPlan::Free), DEFAULT_AUDIO_BPS);
        assert!(fit.fits_whole_clip);
        assert_eq!(fit.recommended_height, 1080);
        assert_eq!(fit.recommended_video_bps, NATIVE_VIDEO_BPS);
    }

    #[test]
    fn medium_clip_steps_down_to_720p() {
        let caps = UploadCapTable::default();
        let fit = compute_fit(15.0, caps.cap_for(&DiscordPlan::Free), DEFAULT_AUDIO_BPS);
        assert!(fit.fits_whole_clip);
        assert_eq!(fit.recommended_height, 720);
        assert!(fit.recommended_video_bps >= STEP_DOWN_VIDEO_BPS);
        assert!(fit.recommended_video_bps < NATIVE_VIDEO_BPS);
    }

    #[test]
    fn long_clip_refuses_silently_degrading_below_floor() {
        let caps = UploadCapTable::default();
        let fit = compute_fit(90.0, caps.cap_for(&DiscordPlan::Free), DEFAULT_AUDIO_BPS);
        assert!(!fit.fits_whole_clip);
        assert!(fit.floor_fit_s < 90.0);
        assert_eq!(fit.recommended_video_bps, FLOOR_VIDEO_BPS);
    }
}
