//! Colour-managed HDR→SDR tonemapping, Discord upload-cap fitting,
//! presets, proxy/poster generation, and queued export execution.

pub mod fit;
pub mod preset;
pub mod queue;
pub mod runner;
pub mod screenshot;
pub mod tonemap;
pub mod trim;
pub mod waveform;

pub use fit::{compute_fit, DiscordPlan, FitEstimate, UploadCapTable};
pub use preset::{AudioMixOptions, ExportPreset, TikTokReframe};
pub use queue::{ExportJobKind, ExportQueue, JobId, JobPriority, JobStatus, ProgressListener};
pub use runner::{
    export_clip, export_clip_range, export_clip_range_with_options,
    export_clip_range_with_progress, extract_comparison_frame, extract_comparison_frame_with_accel,
    extract_poster, extract_poster_with_accel, ffmpeg_bin, ffprobe_bin, generate_hdr_test_pattern,
    generate_proxy, generate_proxy_with_options, generate_proxy_with_progress,
    passthrough_video_tag, probe_export_capabilities, probe_media, ExportAcceleration,
    ExportCapabilities, ExportError, ExportHwEncoder, ExportResult, JobProgress, MediaProbe,
    ProgressEstimator, ProgressFn,
};
pub use screenshot::{
    crop_rgb, encode_bmp24_from_rgb, encode_hdr_pq_png, encode_sdr_png_from_rgb, f16_to_f32,
    render_sdr_image, render_sdr_pixels, rgba_from_rgb, save_screenshot,
    save_screenshot_hdr_master, save_screenshot_hdr_master_in_dirs, save_screenshot_sdr,
    save_screenshot_sdr_in_dirs, save_screenshot_sdr_with_meta, scrgb_to_hdr_pq_rgb16, scrgb_to_srgb8, write_preview_bmp, write_preview_png, RenderedSdrImage,
    RenderedSdrPixels, SavedScreenshot, ScreenshotMeta, ScreenshotRegion,
};
pub use tonemap::{
    build_hdr_to_sdr_filter, build_hdr_to_sdr_libplacebo_filter, build_sdr_scale_filter,
    build_tiktok_blurred_bars_complex, build_tiktok_blurred_bars_libplacebo_complex,
    build_tiktok_centre_crop_filter, build_tiktok_centre_crop_libplacebo_filter, TonemapConfig,
    TonemapCurve,
};
pub use trim::{
    default_trimmed_path, probe_keyframes, snap_start_to_keyframe, trim_clip,
    trim_clip_with_options, TrimMode, TrimRange, TrimResult,
};
pub use waveform::{compute_waveform_peaks, extract_clip_waveform, ClipWaveform, WaveformStem};
