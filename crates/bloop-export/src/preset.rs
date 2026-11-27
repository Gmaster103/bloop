//! Export preset definitions and audio mixdown configuration.

use serde::{Deserialize, Serialize};

use crate::fit::{DiscordPlan, UploadCapTable, DEFAULT_AUDIO_BPS};
use crate::tonemap::TonemapConfig;

/// Audio mixdown settings applied when exporting a multi-stem MKV master.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioMixOptions {
    /// Linear gain multiplier per input audio stem (defaults to `1.0` when omitted).
    pub stem_gains: Vec<f32>,
    /// Keep separate audio streams instead of mixing down to one track.
    pub preserve_stems: bool,
    /// Target AAC bitrate per output audio stream in bits per second.
    pub audio_bitrate_bps: u64,
}

impl Default for AudioMixOptions {
    fn default() -> Self {
        Self {
            stem_gains: Vec::new(),
            preserve_stems: false,
            audio_bitrate_bps: DEFAULT_AUDIO_BPS,
        }
    }
}

/// Vertical reframe policy for 9:16 TikTok exports (design spec §10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TikTokReframe {
    #[default]
    CentreCrop,
    BlurredBars,
}

/// Destination-oriented export bundle (design spec §7.9).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ExportPreset {
    /// 1080p→720p H.264 SDR BT.709 MP4 sized strictly within Discord's upload limit.
    Discord {
        plan: DiscordPlan,
        caps: UploadCapTable,
        tonemap: TonemapConfig,
        audio: AudioMixOptions,
    },
    /// Full-resolution HEVC HDR passthrough (when valid) or high-quality SDR H.264 MP4.
    YouTube {
        passthrough_hdr: bool,
        tonemap: TonemapConfig,
        audio: AudioMixOptions,
    },
    /// Vertical 1080×1920 SDR BT.709 MP4 for short-form platforms.
    TikTok {
        reframe: TikTokReframe,
        tonemap: TonemapConfig,
        audio: AudioMixOptions,
    },
    /// User-configurable MP4 export.
    Custom {
        max_height: Option<u32>,
        video_bitrate_bps: u64,
        hdr_passthrough: bool,
        tonemap: TonemapConfig,
        audio: AudioMixOptions,
    },
}
