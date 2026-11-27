//! Colour-managed HDR→SDR tonemapping, Discord upload-cap fitting,
//! presets, proxy/poster generation, and queued export execution.

pub mod fit;
pub mod preset;
pub mod queue;
pub mod runner;
pub mod tonemap;

pub use fit::{compute_fit, DiscordPlan, FitEstimate, UploadCapTable};
pub use preset::{AudioMixOptions, ExportPreset};
pub use queue::{ExportJobKind, ExportQueue, JobId, JobPriority, JobStatus};
pub use runner::{
    export_clip, extract_poster, ffmpeg_bin, ffprobe_bin, generate_proxy, probe_media, ExportError,
    ExportResult, MediaProbe,
};
pub use tonemap::{build_hdr_to_sdr_filter, build_sdr_scale_filter, TonemapConfig, TonemapCurve};
