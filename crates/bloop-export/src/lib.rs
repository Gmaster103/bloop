//! Colour-managed HDR→SDR tonemapping, Discord upload-cap fitting,
//! presets, proxy/poster generation, and queued export execution.

pub mod fit;
pub mod preset;
pub mod queue;
pub mod runner;
pub mod screenshot;
pub mod tonemap;
pub mod trim;

pub use fit::{compute_fit, DiscordPlan, FitEstimate, UploadCapTable};
pub use preset::{AudioMixOptions, ExportPreset, TikTokReframe};
pub use queue::{ExportJobKind, ExportQueue, JobId, JobPriority, JobStatus};
pub use runner::{
    export_clip, export_clip_range, extract_comparison_frame, extract_poster, ffmpeg_bin,
    ffprobe_bin, generate_hdr_test_pattern, generate_proxy, probe_media, ExportError,
    ExportResult, MediaProbe,
};
pub use screenshot::{
    encode_hdr_pq_png, f16_to_f32, render_sdr_image, save_screenshot, scrgb_to_hdr_pq_rgb16,
    scrgb_to_srgb8, write_preview_png, RenderedSdrImage, SavedScreenshot, ScreenshotRegion,
};
pub use tonemap::{
    build_hdr_to_sdr_filter, build_sdr_scale_filter, build_tiktok_blurred_bars_complex,
    build_tiktok_centre_crop_filter, TonemapConfig, TonemapCurve,
};
pub use trim::{
    default_trimmed_path, probe_keyframes, snap_start_to_keyframe, trim_clip, TrimMode, TrimRange,
    TrimResult,
};
