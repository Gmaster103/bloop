//! Application state, DTOs, SQLite/export queue coordination, and job tracking.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use bloop_core::save::SavedClip;
use bloop_core::screenshot::{CapturedStill, CropRect, StillPixelFormat};
use bloop_export::fit::DEFAULT_AUDIO_BPS;
use bloop_export::{
    compute_fit, extract_poster, save_screenshot_hdr_master_in_dirs, save_screenshot_sdr_in_dirs,
    write_preview_bmp, AudioMixOptions, DiscordPlan, ExportJobKind, ExportPreset, ExportQueue,
    JobId, JobPriority, JobProgress, JobStatus, RenderedSdrPixels, ScreenshotMeta, TikTokReframe,
    TonemapConfig, TonemapCurve, TrimMode, TrimRange,
};
use bloop_hotkeys::{Action, ActionEvent};
use bloop_platform::{
    capture_one_shot_still_with_display, copy_files_to_clipboard, copy_image_to_clipboard,
    detect_active_app, free_disk_bytes, get_launch_at_login, list_displays, local_now,
    normalize_exe_name, play_sound_cue, power_source, sanitize_game_name, AudioAppCandidate,
    AudioDeviceInfo, AudioDevicesList, AudioMeter, AudioMeterLevels, DetectedApp, DisplayInfo,
    PowerSource, RunningProcessInfo, SoundCue, WindowInfo,
};
use bloop_store::{
    patch_clip_sidecar_metadata, patch_screenshot_sidecar_metadata_with_dir, poster_path,
    proxy_path, screenshot_hdr_master_path_for, screenshot_sidecar_path_for, sidecar_path_for,
    waveform_path, ClipRecord, ColorFilter, LibraryStore, ProxyStatus, ScreenshotRecord,
};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};

use crate::capture::{CaptureCallbacks, CaptureController};
use crate::hotkeys::AppHotkeyManager;
use crate::settings::{
    default_data_folder, default_settings_path, load_settings, save_settings, unique_media_stem,
    AppSettings, AudioMixerMode, CaptureTarget, CodecPreference, EncoderLoadSetting, HelpEntryDto,
    HotkeyConflictDto, MicControlMode, StorageLayout, SETTINGS_HELP,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKindDto {
    Poster,
    Proxy,
    Export,
    Trim,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatusDto {
    Queued,
    PausedForBuffer,
    Running,
    Done,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportOrigin {
    ManualDiscord,
    AutoDiscord,
    #[default]
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobRecord {
    pub id: u64,
    pub clip_id: Option<i64>,
    pub clip_title: String,
    pub kind: JobKindDto,
    pub label: String,
    pub output_path: String,
    pub status: JobStatusDto,
    pub error: Option<String>,
    pub progress: Option<JobProgress>,
    pub used_gpu: Option<bool>,
    pub fallback_reason: Option<String>,
    pub created_at_s: i64,
    #[serde(skip)]
    pub export_origin: ExportOrigin,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowInfoDto {
    pub hwnd: isize,
    pub title: String,
    pub exe_name: String,
    pub display_id: u32,
    pub width: u32,
    pub height: u32,
    pub label: String,
}

impl From<&WindowInfo> for WindowInfoDto {
    fn from(info: &WindowInfo) -> Self {
        let short_title = if info.title.chars().count() > 48 {
            let mut s: String = info.title.chars().take(45).collect();
            s.push('…');
            s
        } else {
            info.title.clone()
        };
        let label = format!(
            "{} — {} ({}×{})",
            short_title, info.exe_name, info.width, info.height
        );
        Self {
            hwnd: info.hwnd,
            title: info.title.clone(),
            exe_name: info.exe_name.clone(),
            display_id: info.display_id,
            width: info.width,
            height: info.height,
            label,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplayDto {
    pub id: u32,
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub is_hdr: bool,
    pub peak_nits: Option<f32>,
    pub sdr_white_nits: Option<f32>,
    pub label: String,
}

impl From<&DisplayInfo> for DisplayDto {
    fn from(info: &DisplayInfo) -> Self {
        let is_hdr = info.color.is_hdr();
        let color_tag = if is_hdr {
            match info.color.peak_nits {
                Some(nits) => format!("HDR · {:.0} nits", nits),
                None => "HDR".to_string(),
            }
        } else {
            "SDR".to_string()
        };
        let label = format!(
            "Display {} — {}×{} @ {} Hz ({})",
            info.id, info.width, info.height, info.refresh_hz, color_tag
        );
        Self {
            id: info.id,
            left: info.left,
            top: info.top,
            width: info.width,
            height: info.height,
            refresh_hz: info.refresh_hz,
            is_hdr,
            peak_nits: info.color.peak_nits,
            sdr_white_nits: info.sdr_white_nits,
            label,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureStatusDto {
    pub state: String,
    pub health: String,
    pub display_id: u32,
    pub color_label: String,
    pub is_hdr: bool,
    pub peak_nits: Option<f32>,
    pub sdr_white_nits: f32,
    pub encoder: Option<String>,
    pub captured: u64,
    pub delivered: u64,
    pub dropped_cap: u64,
    pub dropped_stall: u64,
    pub replay_s: u64,
    pub audio_system: bool,
    pub audio_mic: bool,
    pub mic_muted: bool,
    pub mic_control_mode: String,
    pub waiting_exe: Option<String>,
    pub target_label: Option<String>,
    pub error: Option<String>,
}

impl Default for CaptureStatusDto {
    fn default() -> Self {
        Self {
            state: "idle".to_string(),
            health: "ok".to_string(),
            display_id: 0,
            color_label: "Idle".to_string(),
            is_hdr: false,
            peak_nits: None,
            sdr_white_nits: 203.0,
            encoder: None,
            captured: 0,
            delivered: 0,
            dropped_cap: 0,
            dropped_stall: 0,
            replay_s: 45,
            audio_system: true,
            audio_mic: false,
            mic_muted: false,
            mic_control_mode: "open_mic".to_string(),
            waiting_exe: None,
            target_label: None,
            error: None,
        }
    }
}

fn default_keyframe_interval_s() -> u32 {
    1
}

fn default_bitrate_mbps() -> u32 {
    40
}

fn default_true() -> bool {
    true
}

fn default_live_preview_fps() -> u32 {
    4
}

fn default_gain_one() -> f32 {
    1.0
}

fn default_scale_one() -> f32 {
    1.0
}

fn default_gate_threshold_db() -> f32 {
    -40.0
}

fn default_gate_hold_ms() -> u32 {
    180
}

fn default_gate_release_ms() -> u32 {
    150
}

#[derive(Debug, Clone, Deserialize)]
pub struct CaptureStartConfigDto {
    pub display_id: u32,
    #[serde(default)]
    pub capture_target: Option<CaptureTarget>,
    #[serde(default = "default_scale_one")]
    pub resolution_scale: f32,
    #[serde(default)]
    pub encoder_load: EncoderLoadSetting,
    pub replay_s: u64,
    pub cap_fps: Option<u32>,
    pub audio_system: bool,
    pub audio_mic: bool,
    #[serde(default = "default_keyframe_interval_s")]
    pub keyframe_interval_s: u32,
    #[serde(default = "default_bitrate_mbps")]
    pub bitrate_mbps: u32,
    #[serde(default)]
    pub free_space_floor_gib: u32,
    #[serde(default)]
    pub pause_on_battery: bool,
    #[serde(default = "default_true")]
    pub health_warnings: bool,
    #[serde(default)]
    pub codec_preference: CodecPreference,
    #[serde(default)]
    pub audio_mode: AudioMixerMode,
    #[serde(default)]
    pub system_device_id: Option<String>,
    #[serde(default)]
    pub mic_device_id: Option<String>,
    #[serde(default)]
    pub excluded_audio_app: Option<String>,
    #[serde(default)]
    pub audio_apps: Vec<String>,
    #[serde(default)]
    pub merge_audio_tracks: bool,
    #[serde(default = "default_gain_one")]
    pub system_gain: f32,
    #[serde(default = "default_gain_one")]
    pub mic_gain: f32,
    #[serde(default)]
    pub mic_control_mode: MicControlMode,
    #[serde(default)]
    pub mic_high_pass: bool,
    #[serde(default)]
    pub mic_noise_gate_enabled: bool,
    #[serde(default = "default_gate_threshold_db")]
    pub mic_gate_threshold_db: f32,
    #[serde(default = "default_gate_hold_ms")]
    pub mic_gate_hold_ms: u32,
    #[serde(default = "default_gate_release_ms")]
    pub mic_gate_release_ms: u32,
    #[serde(default)]
    pub record_preroll: bool,
    #[serde(default)]
    pub live_preview: bool,
    #[serde(default = "default_live_preview_fps")]
    pub live_preview_fps: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExportPresetKindDto {
    Discord,
    YouTube,
    TikTok,
    Custom,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ExportRequestDto {
    pub clip_id: i64,
    pub preset: ExportPresetKindDto,
    pub output_path: Option<String>,
    pub discord_plan: Option<DiscordPlan>,
    pub custom_cap_mib: Option<u64>,
    pub passthrough_hdr: Option<bool>,
    pub tiktok_reframe: Option<TikTokReframe>,
    pub max_height: Option<u32>,
    pub video_bitrate_mbps: Option<f64>,
    pub tonemap_curve: Option<TonemapCurve>,
    pub sdr_white_nits: Option<f32>,
    #[serde(default)]
    pub stem_gains: Vec<f32>,
    #[serde(default)]
    pub preserve_stems: bool,
    #[serde(default)]
    pub range: Option<TrimRange>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TrimRequestDto {
    pub clip_id: i64,
    pub start_s: f64,
    pub end_s: f64,
    pub mode: TrimMode,
    pub output_path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClipTrimmedPayload {
    pub clip: ClipRecord,
}

#[derive(Debug, Clone, Serialize)]
pub struct TrimFailedPayload {
    pub job_id: u64,
    pub clip_title: String,
    pub error: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AppInfoDto {
    pub version: String,
    pub library_root: String,
    pub clean_clip_folder: bool,
    pub data_folder: String,
    pub default_data_folder: String,
    pub default_exports_dir: Option<String>,
    pub allow_while_buffering: bool,
    pub buffer_active: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExportFinishedPayload {
    pub job_id: u64,
    pub clip_id: Option<i64>,
    pub clip_title: String,
    pub output_path: String,
    pub ok: bool,
    pub error: Option<String>,
    pub copied_to_clipboard: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClipSavedPayload {
    pub clip: ClipRecord,
}

pub struct PendingRegionCapture {
    pub still: CapturedStill,
    pub display: DisplayInfo,
    pub preview_path: PathBuf,
    pub cached_sdr: RenderedSdrPixels,
    pub detected: Option<DetectedApp>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RegionFreezeDto {
    pub preview_path: String,
    pub width: u32,
    pub height: u32,
    pub is_hdr: bool,
    pub display_id: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScreenshotSavedPayload {
    pub screenshot: ScreenshotRecord,
    pub clipboard_ok: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScreenshotFailedPayload {
    pub error: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AutoDiscordSkippedPayload {
    pub clip_title: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct LivePreviewFramePayload {
    pub path: String,
    pub width: u32,
    pub height: u32,
    pub seq: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PipelineNoticePayload {
    pub title: String,
    pub message: String,
    pub is_error: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct TopmostToastPayload {
    pub title: String,
    pub body: String,
    pub is_error: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunningProcessDto {
    pub pid: u32,
    pub name: String,
}

impl From<RunningProcessInfo> for RunningProcessDto {
    fn from(info: RunningProcessInfo) -> Self {
        Self {
            pid: info.pid,
            name: info.name,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AudioAppCandidateDto {
    pub exe_name: String,
    pub display_name: String,
    pub pid: u32,
    pub has_audio_session: bool,
    pub has_window: bool,
}

impl From<AudioAppCandidate> for AudioAppCandidateDto {
    fn from(info: AudioAppCandidate) -> Self {
        Self {
            exe_name: info.exe_name,
            display_name: info.display_name,
            pid: info.pid,
            has_audio_session: info.has_audio_session,
            has_window: info.has_window,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AudioProcessesDto {
    pub supported: bool,
    pub processes: Vec<RunningProcessDto>,
    pub apps: Vec<AudioAppCandidateDto>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AudioDeviceDto {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

impl From<AudioDeviceInfo> for AudioDeviceDto {
    fn from(info: AudioDeviceInfo) -> Self {
        Self {
            id: info.id,
            name: info.name,
            is_default: info.is_default,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AudioDevicesDto {
    pub supported_process_loopback: bool,
    pub outputs: Vec<AudioDeviceDto>,
    pub inputs: Vec<AudioDeviceDto>,
}

impl AudioDevicesDto {
    pub fn from_list(list: AudioDevicesList, supported_process_loopback: bool) -> Self {
        Self {
            supported_process_loopback,
            outputs: list.outputs.into_iter().map(AudioDeviceDto::from).collect(),
            inputs: list.inputs.into_iter().map(AudioDeviceDto::from).collect(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AudioMeterLevelsDto {
    pub output_peak: f32,
    pub output_rms: f32,
    pub input_peak: f32,
    pub input_rms: f32,
    pub output_available: bool,
    pub input_available: bool,
}

impl From<AudioMeterLevels> for AudioMeterLevelsDto {
    fn from(levels: AudioMeterLevels) -> Self {
        Self {
            output_peak: levels.output_peak,
            output_rms: levels.output_rms,
            input_peak: levels.input_peak,
            input_rms: levels.input_rms,
            output_available: levels.output_available,
            input_available: levels.input_available,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct TonemapCompareDto {
    pub left_path: String,
    pub right_path: String,
    pub is_hdr: bool,
    pub time_s: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct StorageQuotaStatusDto {
    pub quota_gib: Option<u32>,
    pub quota_bytes: Option<u64>,
    pub total_clip_bytes: u64,
    pub protected_favorite_bytes: u64,
    pub prunable_clip_bytes: u64,
    pub total_clips: usize,
    pub favorite_clips: usize,
    pub would_prune_count: usize,
    pub would_prune_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct QuotaPruneReportDto {
    pub pruned_count: usize,
    pub freed_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SettingsSnapshotDto {
    pub settings: AppSettings,
    pub conflicts: Vec<HotkeyConflictDto>,
    pub power_source: &'static str,
    pub free_disk_bytes: u64,
    pub launch_at_login_actual: bool,
    pub help: Vec<HelpEntryDto>,
}

pub struct AppState {
    pub library_root: Mutex<PathBuf>,
    pub store: Mutex<LibraryStore>,
    pub queue: Arc<ExportQueue>,
    pub jobs: Arc<Mutex<Vec<JobRecord>>>,
    pub capture: Mutex<CaptureController>,
    pub app_handle: Mutex<Option<AppHandle>>,
    pub pending_region: Mutex<Option<PendingRegionCapture>>,
    pub settings_path: PathBuf,
    pub settings: Mutex<AppSettings>,
    pub hotkeys: Mutex<AppHotkeyManager>,
    pub latest_toast: Mutex<Option<TopmostToastPayload>>,
    pub audio_meter: Mutex<Option<AudioMeter>>,
    pub staged_update_installer: Mutex<Option<(PathBuf, String)>>,
}

impl AppState {
    pub fn new(initial_root: PathBuf) -> Result<Self, String> {
        let settings_path = default_settings_path(&initial_root);
        Self::new_with_settings_path(initial_root, settings_path)
    }

    pub fn new_with_settings_path(
        initial_root: PathBuf,
        settings_path: PathBuf,
    ) -> Result<Self, String> {
        let mut settings = load_settings(&settings_path, &initial_root);
        if !settings_path.exists() || !settings.storage.clip_folder.is_absolute() {
            settings.storage.clip_folder = initial_root.clone();
        }
        let layout = settings.storage.resolve_layout();
        layout
            .ensure_dirs()
            .map_err(|e| format!("failed to prepare storage directories: {e}"))?;
        let store = LibraryStore::open(&layout.db_path)
            .map_err(|e| format!("failed to open library index {}: {e}", layout.db_path.display()))?;
        let _ = store.scan_layout_full(
            &layout.clips_root,
            Some(&layout.scan_screenshots_root()),
            layout.sidecar_dir.as_deref(),
            layout.screenshot_sidecar_dir.as_deref(),
            layout.hdr_master_dir.as_deref(),
            layout.clean_mode,
        );
        if layout.clean_mode {
            let moved = migrate_clean_media_sidecars(&layout, &store);
            if moved > 0 {
                tracing::info!(moved, "migrated legacy sidecar/HDR master files into clean data folders");
            }
        }
        let allow_while_buffering = settings.exports.allow_while_buffering;
        let export_acceleration = settings.exports.export_acceleration;
        let root = layout.clips_root;
        let queue = Arc::new(ExportQueue::new(allow_while_buffering));
        queue.set_acceleration(export_acceleration);

        Ok(Self {
            library_root: Mutex::new(root),
            store: Mutex::new(store),
            queue,
            jobs: Arc::new(Mutex::new(Vec::new())),
            capture: Mutex::new(CaptureController::new()),
            app_handle: Mutex::new(None),
            pending_region: Mutex::new(None),
            settings_path,
            settings: Mutex::new(settings),
            hotkeys: Mutex::new(AppHotkeyManager::new()),
            latest_toast: Mutex::new(None),
            audio_meter: Mutex::new(None),
            staged_update_installer: Mutex::new(None),
        })
    }

    pub fn storage_layout(&self) -> StorageLayout {
        self.settings
            .lock()
            .expect("settings lock")
            .storage
            .resolve_layout()
    }

    pub fn app_info(&self) -> AppInfoDto {
        let layout = self.storage_layout();
        let default_data = default_data_folder(&layout.clips_root);
        AppInfoDto {
            version: env!("CARGO_PKG_VERSION").to_string(),
            library_root: layout.clips_root.to_string_lossy().into_owned(),
            clean_clip_folder: layout.clean_mode,
            data_folder: layout.data_root.to_string_lossy().into_owned(),
            default_data_folder: default_data.to_string_lossy().into_owned(),
            default_exports_dir: layout
                .exports_dir
                .map(|p| p.to_string_lossy().into_owned()),
            allow_while_buffering: self.queue.allow_while_buffering(),
            buffer_active: self.queue.is_buffer_active(),
        }
    }

    pub fn attach_app_handle(self: &Arc<Self>, handle: AppHandle) {
        {
            let mut slot = self.app_handle.lock().expect("app_handle lock");
            *slot = Some(handle);
        }

        let weak_state = Arc::downgrade(self);
        self.queue.set_on_change(move |job_id, status| {
            let Some(state) = weak_state.upgrade() else {
                return;
            };
            state.handle_job_status_change(job_id, status);
        });

        let weak_for_progress = Arc::downgrade(self);
        self.queue.set_on_progress(move |job_id, progress| {
            let Some(state) = weak_for_progress.upgrade() else {
                return;
            };
            state.handle_job_progress(job_id, progress);
        });
    }

    fn handle_job_progress(&self, job_id: JobId, progress: &JobProgress) {
        let changed = {
            let mut jobs = self.jobs.lock().expect("jobs lock");
            if let Some(record) = jobs.iter_mut().find(|j| j.id == job_id.0) {
                record.progress = Some(progress.clone());
                true
            } else {
                false
            }
        };
        if changed {
            let snapshot = self.jobs_snapshot();
            self.emit_event("jobs-updated", snapshot);
        }
    }

    fn handle_job_status_change(&self, job_id: JobId, status: &JobStatus) {
        let updated_job = {
            let mut jobs = self.jobs.lock().expect("jobs lock");
            if let Some(record) = jobs.iter_mut().find(|j| j.id == job_id.0) {
                match status {
                    JobStatus::Queued => {
                        record.status = JobStatusDto::Queued;
                        record.error = None;
                        record.progress = None;
                    }
                    JobStatus::PausedForBuffer => {
                        record.status = JobStatusDto::PausedForBuffer;
                        record.error = None;
                        record.progress = None;
                    }
                    JobStatus::Running => {
                        record.status = JobStatusDto::Running;
                        record.error = None;
                    }
                    JobStatus::Done(path) => {
                        record.status = JobStatusDto::Done;
                        record.output_path = path.to_string_lossy().into_owned();
                        record.error = None;
                        record.progress = None;
                        if let Some((used_gpu, fallback_reason)) = self.queue.job_accel_meta(job_id)
                        {
                            record.used_gpu = Some(used_gpu);
                            record.fallback_reason = fallback_reason;
                        }
                    }
                    JobStatus::Failed(err) => {
                        record.status = JobStatusDto::Failed;
                        record.error = Some(err.clone());
                        record.progress = None;
                    }
                }
                Some(record.clone())
            } else {
                None
            }
        };

        let mut library_changed = false;
        if let Some(job) = &updated_job {
            match (job.kind, job.status, job.clip_id) {
                (JobKindDto::Poster, JobStatusDto::Done, Some(clip_id)) => {
                    let store = self.store.lock().expect("store lock");
                    if store
                        .set_poster(clip_id, Path::new(&job.output_path))
                        .is_ok()
                    {
                        library_changed = true;
                    }
                }
                (JobKindDto::Proxy, JobStatusDto::Done, Some(clip_id)) => {
                    let store = self.store.lock().expect("store lock");
                    if store
                        .set_proxy(
                            clip_id,
                            ProxyStatus::Ready,
                            Some(Path::new(&job.output_path)),
                        )
                        .is_ok()
                    {
                        library_changed = true;
                    }
                }
                (JobKindDto::Proxy, JobStatusDto::Failed, Some(clip_id)) => {
                    let store = self.store.lock().expect("store lock");
                    if store.set_proxy(clip_id, ProxyStatus::Failed, None).is_ok() {
                        library_changed = true;
                    }
                }
                (JobKindDto::Export, JobStatusDto::Done | JobStatusDto::Failed, _) => {
                    let mut copied_to_clipboard = false;
                    if job.status == JobStatusDto::Done {
                        let (auto_copy_manual, auto_copy_bg) = {
                            let s = self.settings.lock().expect("settings lock");
                            (
                                s.exports.auto_copy_discord_export,
                                s.exports.auto_copy_auto_discord,
                            )
                        };
                        let should_copy = match job.export_origin {
                            ExportOrigin::ManualDiscord => auto_copy_manual,
                            ExportOrigin::AutoDiscord => auto_copy_bg,
                            ExportOrigin::Other => false,
                        };
                        if should_copy {
                            let path = PathBuf::from(&job.output_path);
                            match copy_files_to_clipboard(&[path]) {
                                Ok(()) => copied_to_clipboard = true,
                                Err(err) => {
                                    tracing::warn!(
                                        path = %job.output_path,
                                        "auto-copy exported file to clipboard failed: {err}"
                                    );
                                }
                            }
                        }
                        let title = if copied_to_clipboard {
                            "Export finished · Copied to clipboard"
                        } else {
                            "Export finished"
                        };
                        self.show_topmost_toast(title, &job.output_path, false);
                    }
                    self.emit_event(
                        "export-finished",
                        ExportFinishedPayload {
                            job_id: job.id,
                            clip_id: job.clip_id,
                            clip_title: job.clip_title.clone(),
                            output_path: job.output_path.clone(),
                            ok: job.status == JobStatusDto::Done,
                            error: job.error.clone(),
                            copied_to_clipboard,
                        },
                    );
                }
                (JobKindDto::Trim, JobStatusDto::Done, _) => {
                    let trimmed_path = PathBuf::from(&job.output_path);
                    let sidecar_dir = self.storage_layout().sidecar_dir;
                    let ingested = {
                        let store = self.store.lock().expect("store lock");
                        store
                            .ingest_clip_with_sidecar_dir(&trimmed_path, sidecar_dir.as_deref())
                            .ok()
                    };
                    if let Some(mut new_clip) = ingested {
                        let poster = poster_path(&self.cache_dir(), new_clip.id);
                        let tonemap = TonemapConfig {
                            peak_nits: new_clip.peak_nits.unwrap_or(1000.0),
                            sdr_white_nits: new_clip.sdr_white_nits.unwrap_or(203.0),
                            ..TonemapConfig::default()
                        };
                        if extract_poster(&trimmed_path, &poster, new_clip.is_hdr, &tonemap).is_ok()
                        {
                            let store = self.store.lock().expect("store lock");
                            if store.set_poster(new_clip.id, &poster).is_ok() {
                                new_clip.poster_path = Some(poster);
                            }
                        }
                        let _ = self.enqueue_proxy_if_needed(&new_clip);
                        self.emit_event("clip-trimmed", ClipTrimmedPayload { clip: new_clip });
                    }
                    library_changed = true;
                }
                (JobKindDto::Trim, JobStatusDto::Failed, _) => {
                    self.emit_event(
                        "trim-failed",
                        TrimFailedPayload {
                            job_id: job.id,
                            clip_title: job.clip_title.clone(),
                            error: job
                                .error
                                .clone()
                                .unwrap_or_else(|| "trim failed".to_string()),
                        },
                    );
                }
                _ => {}
            }
        }

        if library_changed {
            self.emit_event("library-updated", ());
        }
        let snapshot = self.jobs_snapshot();
        self.emit_event("jobs-updated", snapshot);
    }

    pub fn emit_event<S: Serialize + Clone>(&self, event: &str, payload: S) {
        let handle = self.app_handle.lock().expect("app_handle lock").clone();
        if let Some(app) = handle {
            let _ = app.emit(event, payload);
        }
    }

    pub fn emit_screenshot_failed(&self, error: String) {
        tracing::error!("screenshot failed: {error}");
        self.emit_event("screenshot-failed", ScreenshotFailedPayload { error });
    }

    pub fn jobs_snapshot(&self) -> Vec<JobRecord> {
        let jobs = self.jobs.lock().expect("jobs lock");
        jobs.iter().rev().cloned().collect()
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.storage_layout().cache_dir
    }

    pub fn rename_clip(&self, clip_id: i64, new_name: &str) -> Result<ClipRecord, String> {
        let new_stem = validate_clip_stem(new_name)?;

        let clip = {
            let store = self.store.lock().expect("store lock");
            store
                .get_clip(clip_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("Clip {clip_id} not found."))?
        };

        let parent = clip
            .path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| "Master clip path has no parent directory.".to_string())?;
        let ext = clip
            .path
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| !e.is_empty())
            .unwrap_or("mkv");
        let new_path = parent.join(format!("{new_stem}.{ext}"));

        if new_path == clip.path {
            if clip.title == new_stem {
                return Ok(clip);
            }
            let updated = {
                let store = self.store.lock().expect("store lock");
                store
                    .rename_clip(clip_id, &new_path, &new_stem)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("Clip {clip_id} not found."))?
            };
            self.emit_event("library-updated", ());
            return Ok(updated);
        }

        if !clip.path.exists() {
            return Err("Master MKV file no longer exists on disk.".to_string());
        }

        let case_only = same_path_ignore_case(&clip.path, &new_path);
        if !case_only {
            if new_path.exists() {
                return Err(format!(
                    "A file named \"{new_stem}.{ext}\" already exists in this folder."
                ));
            }
            let in_db = {
                let store = self.store.lock().expect("store lock");
                store
                    .has_clip_at_path_except(&new_path, clip_id)
                    .map_err(|e| e.to_string())?
            };
            if in_db {
                return Err(format!(
                    "Another clip in the library already uses \"{new_stem}.{ext}\"."
                ));
            }
        }

        let layout = self.storage_layout();
        let mut sidecar_moves: Vec<(PathBuf, PathBuf)> = Vec::new();
        let sibling_old = clip.path.with_extension("bloop.json");
        let sibling_new = new_path.with_extension("bloop.json");
        if sibling_old.exists() && sibling_old != sibling_new {
            sidecar_moves.push((sibling_old.clone(), sibling_new));
        }
        if let Some(dir) = &layout.sidecar_dir {
            let meta_old = sidecar_path_for(&clip.path, Some(dir));
            let meta_new = sidecar_path_for(&new_path, Some(dir));
            if meta_old != sibling_old && meta_old.exists() && meta_old != meta_new {
                sidecar_moves.push((meta_old, meta_new));
            }
        }

        let moved_sidecars = self.queue.with_idle_input_rename(
            &clip.path,
            &new_path,
            || {
                "Cannot rename while an export, trim, or proxy job is running for this clip. Wait for it to finish and try again."
                    .to_string()
            },
            || {
                std::fs::rename(&clip.path, &new_path)
                    .map_err(|e| format!("Failed to rename master file: {e}"))?;
                let mut moved: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(sidecar_moves.len());
                for (old_sc, new_sc) in &sidecar_moves {
                    if let Err(err) = std::fs::rename(old_sc, new_sc) {
                        for (prev_old, prev_new) in moved.iter().rev() {
                            let _ = std::fs::rename(prev_new, prev_old);
                        }
                        let _ = std::fs::rename(&new_path, &clip.path);
                        return Err(format!("Failed to rename metadata sidecar: {err}"));
                    }
                    moved.push((old_sc.clone(), new_sc.clone()));
                }
                Ok(moved)
            },
        )?;

        let db_result = {
            let store = self.store.lock().expect("store lock");
            store.rename_clip(clip_id, &new_path, &new_stem)
        };
        let updated = match db_result {
            Ok(Some(rec)) => rec,
            Ok(None) => {
                let _ = self.queue.with_idle_input_rename(
                    &new_path,
                    &clip.path,
                    || (),
                    || {
                        for (old_sc, new_sc) in moved_sidecars.iter().rev() {
                            let _ = std::fs::rename(new_sc, old_sc);
                        }
                        let _ = std::fs::rename(&new_path, &clip.path);
                        Ok(())
                    },
                );
                return Err(format!("Clip {clip_id} not found."));
            }
            Err(err) => {
                let _ = self.queue.with_idle_input_rename(
                    &new_path,
                    &clip.path,
                    || (),
                    || {
                        for (old_sc, new_sc) in moved_sidecars.iter().rev() {
                            let _ = std::fs::rename(new_sc, old_sc);
                        }
                        let _ = std::fs::rename(&new_path, &clip.path);
                        Ok(())
                    },
                );
                return Err(err.to_string());
            }
        };

        let jobs_changed = {
            let mut jobs = self.jobs.lock().expect("jobs lock");
            let mut changed = false;
            for job in jobs.iter_mut() {
                if job.clip_id == Some(clip_id) && job.clip_title != updated.title {
                    job.clip_title = updated.title.clone();
                    changed = true;
                }
            }
            changed
        };
        if jobs_changed {
            let snapshot = self.jobs_snapshot();
            self.emit_event("jobs-updated", snapshot);
        }

        self.emit_event("library-updated", ());
        Ok(updated)
    }

    pub fn enqueue_poster_if_missing(&self, clip: &ClipRecord) -> Option<JobRecord> {
        if let Some(existing) = &clip.poster_path {
            if existing.exists() {
                return None;
            }
        }
        if let Some(active) = self.find_active_job(clip.id, JobKindDto::Poster) {
            return Some(active);
        }

        let output = poster_path(&self.cache_dir(), clip.id);
        let tonemap = TonemapConfig {
            peak_nits: clip.peak_nits.unwrap_or(1000.0),
            sdr_white_nits: clip.sdr_white_nits.unwrap_or(203.0),
            ..TonemapConfig::default()
        };
        let kind = ExportJobKind::Poster {
            input: clip.path.clone(),
            output: output.clone(),
            is_hdr: clip.is_hdr,
            tonemap,
        };
        Some(self.register_and_enqueue(
            JobPriority::Proxy,
            kind,
            Some(clip.id),
            clip.title.clone(),
            JobKindDto::Poster,
            "Poster thumbnail".to_string(),
            output,
            ExportOrigin::Other,
        ))
    }

    pub fn enqueue_proxy_if_needed(&self, clip: &ClipRecord) -> Option<JobRecord> {
        if clip.proxy_status == ProxyStatus::Ready {
            if let Some(path) = &clip.proxy_path {
                if path.exists() {
                    return None;
                }
            }
        }
        if let Some(active) = self.find_active_job(clip.id, JobKindDto::Proxy) {
            return Some(active);
        }

        let output = proxy_path(&self.cache_dir(), clip.id);
        let tonemap = TonemapConfig {
            peak_nits: clip.peak_nits.unwrap_or(1000.0),
            sdr_white_nits: clip.sdr_white_nits.unwrap_or(203.0),
            ..TonemapConfig::default()
        };
        let kind = ExportJobKind::Proxy {
            input: clip.path.clone(),
            output: output.clone(),
            is_hdr: clip.is_hdr,
            tonemap,
        };
        Some(self.register_and_enqueue(
            JobPriority::Proxy,
            kind,
            Some(clip.id),
            clip.title.clone(),
            JobKindDto::Proxy,
            "720p SDR preview proxy".to_string(),
            output,
            ExportOrigin::Other,
        ))
    }

    pub fn enqueue_export(
        &self,
        clip: &ClipRecord,
        output: PathBuf,
        preset: ExportPreset,
        range: Option<TrimRange>,
        label: String,
        export_origin: ExportOrigin,
    ) -> JobRecord {
        let kind = ExportJobKind::Export {
            input: clip.path.clone(),
            output: output.clone(),
            preset,
            range,
        };
        self.register_and_enqueue(
            JobPriority::Export,
            kind,
            Some(clip.id),
            clip.title.clone(),
            JobKindDto::Export,
            label,
            output,
            export_origin,
        )
    }

    pub fn enqueue_trim(
        &self,
        clip: &ClipRecord,
        output: PathBuf,
        range: TrimRange,
        mode: TrimMode,
    ) -> JobRecord {
        let label = match mode {
            TrimMode::Fast => "Trim MKV (Fast keyframe)".to_string(),
            TrimMode::Exact => "Trim MKV (Exact re-encode)".to_string(),
        };
        let kind = ExportJobKind::Trim {
            input: clip.path.clone(),
            output: output.clone(),
            range,
            mode,
            sidecar_dir: self.storage_layout().sidecar_dir,
        };
        self.register_and_enqueue(
            JobPriority::Export,
            kind,
            Some(clip.id),
            clip.title.clone(),
            JobKindDto::Trim,
            label,
            output,
            ExportOrigin::Other,
        )
    }

    fn find_active_job(&self, clip_id: i64, kind: JobKindDto) -> Option<JobRecord> {
        let jobs = self.jobs.lock().expect("jobs lock");
        jobs.iter()
            .find(|j| {
                j.clip_id == Some(clip_id)
                    && j.kind == kind
                    && matches!(
                        j.status,
                        JobStatusDto::Queued
                            | JobStatusDto::PausedForBuffer
                            | JobStatusDto::Running
                    )
            })
            .cloned()
    }

    #[allow(clippy::too_many_arguments)]
    fn register_and_enqueue(
        &self,
        priority: JobPriority,
        kind: ExportJobKind,
        clip_id: Option<i64>,
        clip_title: String,
        kind_dto: JobKindDto,
        label: String,
        output_path: PathBuf,
        export_origin: ExportOrigin,
    ) -> JobRecord {
        let job_id = self.queue.enqueue(priority, kind);
        let status = match self.queue.status(job_id) {
            Some(JobStatus::PausedForBuffer) => JobStatusDto::PausedForBuffer,
            Some(JobStatus::Running) => JobStatusDto::Running,
            Some(JobStatus::Done(_)) => JobStatusDto::Done,
            Some(JobStatus::Failed(_)) => JobStatusDto::Failed,
            _ => JobStatusDto::Queued,
        };
        let record = JobRecord {
            id: job_id.0,
            clip_id,
            clip_title,
            kind: kind_dto,
            label,
            output_path: output_path.to_string_lossy().into_owned(),
            status,
            error: None,
            progress: None,
            used_gpu: None,
            fallback_reason: None,
            created_at_s: unix_now_s(),
            export_origin,
        };
        {
            let mut jobs = self.jobs.lock().expect("jobs lock");
            if let Some(existing) = jobs.iter_mut().find(|j| j.id == record.id) {
                existing.clip_id = record.clip_id;
                existing.clip_title = record.clip_title.clone();
                existing.kind = record.kind;
                existing.label = record.label.clone();
                existing.output_path = record.output_path.clone();
                existing.export_origin = record.export_origin;
            } else {
                jobs.push(record.clone());
            }
        }
        let snapshot = self.jobs_snapshot();
        self.emit_event("jobs-updated", snapshot);
        record
    }

    pub fn ingest_saved_clip(&self, saved: &SavedClip, sdr_white_nits: f32) {
        let sidecar_dir = self.storage_layout().sidecar_dir;
        let mut record = {
            let store = self.store.lock().expect("store lock");
            match store.ingest_clip_with_sidecar_dir(&saved.path, sidecar_dir.as_deref()) {
                Ok(rec) => rec,
                Err(_) => return,
            }
        };

        let poster = poster_path(&self.cache_dir(), record.id);
        let tonemap = TonemapConfig {
            peak_nits: record.peak_nits.unwrap_or(1000.0),
            sdr_white_nits,
            ..TonemapConfig::default()
        };
        if extract_poster(&saved.path, &poster, record.is_hdr, &tonemap).is_ok() {
            let store = self.store.lock().expect("store lock");
            if store.set_poster(record.id, &poster).is_ok() {
                record.poster_path = Some(poster);
            }
        }

        let _ = self.enqueue_proxy_if_needed(&record);
        let record_for_auto = record.clone();
        let title_for_toast = record.title.clone();
        let hdr_tag = if record.is_hdr { "HDR" } else { "SDR" };
        let toast_title = match record.game.as_deref() {
            Some(game) => format!("Clip saved · {game}"),
            None => "Clip saved".to_string(),
        };
        self.emit_event("clip-saved", ClipSavedPayload { clip: record });
        self.emit_event("library-updated", ());
        self.show_topmost_toast(toast_title, format!("{title_for_toast} ({hdr_tag})"), false);
        self.maybe_enqueue_auto_discord(&record_for_auto, sdr_white_nits);
        if let Err(err) = self.prune_clips_to_quota(Some(record_for_auto.id)) {
            tracing::warn!("quota auto-prune after save failed: {err}");
        }
    }

    pub fn storage_quota_status(&self) -> Result<StorageQuotaStatusDto, String> {
        let quota_gib = self.settings.lock().expect("settings lock").storage.clip_quota_gib;
        let quota_bytes = quota_gib.map(|g| u64::from(g) * 1024 * 1024 * 1024);
        let store = self.store.lock().expect("store lock");
        let usage = store.clip_quota_usage().map_err(|e| e.to_string())?;
        let (would_prune_count, would_prune_bytes) = if let Some(limit) = quota_bytes {
            let candidates = store
                .select_clips_to_prune_for_quota(limit, None)
                .map_err(|e| e.to_string())?;
            let bytes: u64 = candidates.iter().map(|c| c.bytes).sum();
            (candidates.len(), bytes)
        } else {
            (0, 0)
        };
        Ok(StorageQuotaStatusDto {
            quota_gib,
            quota_bytes,
            total_clip_bytes: usage.total_clip_bytes,
            protected_favorite_bytes: usage.protected_favorite_bytes,
            prunable_clip_bytes: usage.prunable_clip_bytes,
            total_clips: usage.total_clips,
            favorite_clips: usage.favorite_clips,
            would_prune_count,
            would_prune_bytes,
        })
    }

    /// Move oldest non-favorite clips to the Windows Recycle Bin until total
    /// clip size fits within `clip_quota_gib`. Protects favorites and `protect_clip_id`.
    pub fn prune_clips_to_quota(
        &self,
        protect_clip_id: Option<i64>,
    ) -> Result<QuotaPruneReportDto, String> {
        let quota_gib = self.settings.lock().expect("settings lock").storage.clip_quota_gib;
        let Some(gib) = quota_gib else {
            return Ok(QuotaPruneReportDto {
                pruned_count: 0,
                freed_bytes: 0,
            });
        };
        let quota_bytes = u64::from(gib) * 1024 * 1024 * 1024;
        self.prune_clips_to_quota_bytes(quota_bytes, protect_clip_id, |paths| {
            bloop_platform::trash_files(paths).map_err(|e| e.to_string())
        })
    }

    fn prune_clips_to_quota_bytes<F>(
        &self,
        quota_bytes: u64,
        protect_clip_id: Option<i64>,
        trash_fn: F,
    ) -> Result<QuotaPruneReportDto, String>
    where
        F: Fn(&[PathBuf]) -> Result<(), String>,
    {
        let candidates = {
            let store = self.store.lock().expect("store lock");
            store
                .select_clips_to_prune_for_quota(quota_bytes, protect_clip_id)
                .map_err(|e| e.to_string())?
        };
        if candidates.is_empty() {
            return Ok(QuotaPruneReportDto {
                pruned_count: 0,
                freed_bytes: 0,
            });
        }

        let layout = self.storage_layout();
        let cache_dir = self.cache_dir();
        let sidecar_dir = layout.sidecar_dir.as_deref();
        let mut trash_paths = Vec::new();
        let mut cache_paths = Vec::new();
        let mut ids = Vec::with_capacity(candidates.len());
        let mut freed_bytes = 0u64;

        for clip in &candidates {
            ids.push(clip.id);
            freed_bytes = freed_bytes.saturating_add(clip.bytes);
            trash_paths.push(clip.path.clone());
            let sibling_sc = clip.path.with_extension("bloop.json");
            if let Some(dir) = sidecar_dir {
                let clean_sc = sidecar_path_for(&clip.path, Some(dir));
                trash_paths.push(clean_sc.clone());
                if clean_sc != sibling_sc && sibling_sc.exists() {
                    trash_paths.push(sibling_sc);
                }
            } else {
                trash_paths.push(sibling_sc);
            }
            if let Some(poster) = &clip.poster_path {
                cache_paths.push(poster.clone());
            }
            if let Some(proxy) = &clip.proxy_path {
                cache_paths.push(proxy.clone());
            }
            cache_paths.push(waveform_path(&cache_dir, clip.id));
        }

        trash_fn(&trash_paths)?;
        for path in &cache_paths {
            let _ = std::fs::remove_file(path);
        }
        {
            let store = self.store.lock().expect("store lock");
            store.delete_clips(&ids).map_err(|e| e.to_string())?;
        }

        let pruned_count = ids.len();
        self.emit_event("library-updated", ());
        let freed_gib = freed_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
        self.show_topmost_toast(
            "Quota auto-prune",
            format!("Moved {pruned_count} clip(s) ({freed_gib:.2} GiB) to Recycle Bin"),
            false,
        );
        Ok(QuotaPruneReportDto {
            pruned_count,
            freed_bytes,
        })
    }

    pub fn detect_app_for_display(&self, display_id: u32) -> Option<DetectedApp> {
        let (enabled, aliases) = {
            let s = self.settings.lock().expect("settings lock");
            (s.storage.detect_active_app, s.game_aliases.clone())
        };
        if enabled {
            Some(detect_active_app(Some(display_id), &aliases))
        } else {
            None
        }
    }

    pub fn set_clip_favorite(&self, clip_id: i64, favorite: bool) -> Result<ClipRecord, String> {
        let sidecar_dir = self.storage_layout().sidecar_dir;
        let updated = {
            let store = self.store.lock().expect("store lock");
            store
                .set_clip_favorite(clip_id, favorite)
                .map_err(|e| format!("failed to update favorite: {e}"))?
                .ok_or_else(|| "clip not found in library".to_string())?
        };
        patch_clip_sidecar_metadata(
            &updated.path,
            sidecar_dir.as_deref(),
            None,
            None,
            Some(favorite),
            &updated,
        )
        .map_err(|e| format!("failed to update clip sidecar: {e}"))?;
        self.emit_event("library-updated", ());
        Ok(updated)
    }

    pub fn set_clips_favorite(
        &self,
        clip_ids: &[i64],
        favorite: bool,
    ) -> Result<Vec<ClipRecord>, String> {
        let sidecar_dir = self.storage_layout().sidecar_dir;
        let updated = {
            let store = self.store.lock().expect("store lock");
            store
                .set_clips_favorite(clip_ids, favorite)
                .map_err(|e| format!("failed to update favorites: {e}"))?
        };
        for rec in &updated {
            let _ = patch_clip_sidecar_metadata(
                &rec.path,
                sidecar_dir.as_deref(),
                None,
                None,
                Some(favorite),
                rec,
            );
        }
        self.emit_event("library-updated", ());
        Ok(updated)
    }

    pub fn set_clip_game(
        &self,
        clip_id: i64,
        raw_game: Option<&str>,
        remember_alias: bool,
        apply_to_all_exe: bool,
    ) -> Result<ClipRecord, String> {
        let clean_game = raw_game.and_then(sanitize_game_name);
        let layout = self.storage_layout();
        let sidecar_dir = layout.sidecar_dir;
        let shot_sidecar_dir = layout.screenshot_sidecar_dir;
        let existing = {
            let store = self.store.lock().expect("store lock");
            store
                .get_clip(clip_id)
                .map_err(|e| format!("failed to read clip: {e}"))?
                .ok_or_else(|| "clip not found in library".to_string())?
        };

        let exe_opt = existing.exe_name.clone();
        let updated = if apply_to_all_exe {
            if let Some(ref exe) = exe_opt {
                let (clips, shots) = {
                    let store = self.store.lock().expect("store lock");
                    store
                        .set_game_for_exe(exe, clean_game.as_deref())
                        .map_err(|e| format!("failed to update game for {exe}: {e}"))?
                };
                for rec in &clips {
                    let _ = patch_clip_sidecar_metadata(
                        &rec.path,
                        sidecar_dir.as_deref(),
                        Some(clean_game.as_deref()),
                        None,
                        None,
                        rec,
                    );
                }
                for shot in &shots {
                    let _ = patch_screenshot_sidecar_metadata_with_dir(
                        &shot.path,
                        shot_sidecar_dir.as_deref(),
                        Some(clean_game.as_deref()),
                        None,
                        None,
                        shot,
                    );
                }
                clips
                    .into_iter()
                    .find(|c| c.id == clip_id)
                    .unwrap_or_else(|| {
                        let mut fallback = existing.clone();
                        fallback.game = clean_game.clone();
                        fallback
                    })
            } else {
                self.update_single_clip_game_db_and_sidecar(
                    clip_id,
                    clean_game.as_deref(),
                    sidecar_dir.as_deref(),
                )?
            }
        } else {
            self.update_single_clip_game_db_and_sidecar(
                clip_id,
                clean_game.as_deref(),
                sidecar_dir.as_deref(),
            )?
        };

        if remember_alias {
            if let (Some(exe), Some(game)) = (exe_opt.as_deref(), clean_game.as_deref()) {
                self.remember_game_alias(exe, game)?;
            }
        }

        self.emit_event("library-updated", ());
        Ok(updated)
    }

    pub fn set_clips_game(
        &self,
        clip_ids: &[i64],
        raw_game: Option<&str>,
    ) -> Result<Vec<ClipRecord>, String> {
        let clean_game = raw_game.and_then(sanitize_game_name);
        let sidecar_dir = self.storage_layout().sidecar_dir;
        let updated = {
            let store = self.store.lock().expect("store lock");
            store
                .set_clips_game(clip_ids, clean_game.as_deref())
                .map_err(|e| format!("failed to update games: {e}"))?
        };
        for rec in &updated {
            let _ = patch_clip_sidecar_metadata(
                &rec.path,
                sidecar_dir.as_deref(),
                Some(clean_game.as_deref()),
                None,
                None,
                rec,
            );
        }
        self.emit_event("library-updated", ());
        Ok(updated)
    }

    pub fn set_screenshot_favorite(
        &self,
        screenshot_id: i64,
        favorite: bool,
    ) -> Result<ScreenshotRecord, String> {
        let shot_sidecar_dir = self.storage_layout().screenshot_sidecar_dir;
        let updated = {
            let store = self.store.lock().expect("store lock");
            store
                .set_screenshot_favorite(screenshot_id, favorite)
                .map_err(|e| format!("failed to update favorite: {e}"))?
                .ok_or_else(|| "screenshot not found in library".to_string())?
        };
        patch_screenshot_sidecar_metadata_with_dir(
            &updated.path,
            shot_sidecar_dir.as_deref(),
            None,
            None,
            Some(favorite),
            &updated,
        )
        .map_err(|e| format!("failed to update screenshot sidecar: {e}"))?;
        self.emit_event("library-updated", ());
        Ok(updated)
    }

    pub fn set_screenshots_favorite(
        &self,
        screenshot_ids: &[i64],
        favorite: bool,
    ) -> Result<Vec<ScreenshotRecord>, String> {
        let shot_sidecar_dir = self.storage_layout().screenshot_sidecar_dir;
        let updated = {
            let store = self.store.lock().expect("store lock");
            store
                .set_screenshots_favorite(screenshot_ids, favorite)
                .map_err(|e| format!("failed to update favorites: {e}"))?
        };
        for shot in &updated {
            let _ = patch_screenshot_sidecar_metadata_with_dir(
                &shot.path,
                shot_sidecar_dir.as_deref(),
                None,
                None,
                Some(favorite),
                shot,
            );
        }
        self.emit_event("library-updated", ());
        Ok(updated)
    }

    pub fn set_screenshot_game(
        &self,
        screenshot_id: i64,
        raw_game: Option<&str>,
        remember_alias: bool,
        apply_to_all_exe: bool,
    ) -> Result<ScreenshotRecord, String> {
        let clean_game = raw_game.and_then(sanitize_game_name);
        let layout = self.storage_layout();
        let sidecar_dir = layout.sidecar_dir;
        let shot_sidecar_dir = layout.screenshot_sidecar_dir;
        let existing = {
            let store = self.store.lock().expect("store lock");
            store
                .get_screenshot(screenshot_id)
                .map_err(|e| format!("failed to read screenshot: {e}"))?
                .ok_or_else(|| "screenshot not found in library".to_string())?
        };

        let exe_opt = existing.exe_name.clone();
        let updated = if apply_to_all_exe {
            if let Some(ref exe) = exe_opt {
                let (clips, shots) = {
                    let store = self.store.lock().expect("store lock");
                    store
                        .set_game_for_exe(exe, clean_game.as_deref())
                        .map_err(|e| format!("failed to update game for {exe}: {e}"))?
                };
                for rec in &clips {
                    let _ = patch_clip_sidecar_metadata(
                        &rec.path,
                        sidecar_dir.as_deref(),
                        Some(clean_game.as_deref()),
                        None,
                        None,
                        rec,
                    );
                }
                for shot in &shots {
                    let _ = patch_screenshot_sidecar_metadata_with_dir(
                        &shot.path,
                        shot_sidecar_dir.as_deref(),
                        Some(clean_game.as_deref()),
                        None,
                        None,
                        shot,
                    );
                }
                shots
                    .into_iter()
                    .find(|s| s.id == screenshot_id)
                    .unwrap_or_else(|| {
                        let mut fallback = existing.clone();
                        fallback.game = clean_game.clone();
                        fallback
                    })
            } else {
                self.update_single_screenshot_game_db_and_sidecar(
                    screenshot_id,
                    clean_game.as_deref(),
                    shot_sidecar_dir.as_deref(),
                )?
            }
        } else {
            self.update_single_screenshot_game_db_and_sidecar(
                screenshot_id,
                clean_game.as_deref(),
                shot_sidecar_dir.as_deref(),
            )?
        };

        if remember_alias {
            if let (Some(exe), Some(game)) = (exe_opt.as_deref(), clean_game.as_deref()) {
                self.remember_game_alias(exe, game)?;
            }
        }

        self.emit_event("library-updated", ());
        Ok(updated)
    }

    pub fn set_screenshots_game(
        &self,
        screenshot_ids: &[i64],
        raw_game: Option<&str>,
    ) -> Result<Vec<ScreenshotRecord>, String> {
        let clean_game = raw_game.and_then(sanitize_game_name);
        let shot_sidecar_dir = self.storage_layout().screenshot_sidecar_dir;
        let updated = {
            let store = self.store.lock().expect("store lock");
            store
                .set_screenshots_game(screenshot_ids, clean_game.as_deref())
                .map_err(|e| format!("failed to update games: {e}"))?
        };
        for shot in &updated {
            let _ = patch_screenshot_sidecar_metadata_with_dir(
                &shot.path,
                shot_sidecar_dir.as_deref(),
                Some(clean_game.as_deref()),
                None,
                None,
                shot,
            );
        }
        self.emit_event("library-updated", ());
        Ok(updated)
    }

    fn update_single_clip_game_db_and_sidecar(
        &self,
        clip_id: i64,
        game: Option<&str>,
        sidecar_dir: Option<&Path>,
    ) -> Result<ClipRecord, String> {
        let updated = {
            let store = self.store.lock().expect("store lock");
            store
                .set_clip_game(clip_id, game)
                .map_err(|e| format!("failed to update clip game: {e}"))?
                .ok_or_else(|| "clip not found in library".to_string())?
        };
        patch_clip_sidecar_metadata(&updated.path, sidecar_dir, Some(game), None, None, &updated)
            .map_err(|e| format!("failed to update clip sidecar: {e}"))?;
        Ok(updated)
    }

    fn update_single_screenshot_game_db_and_sidecar(
        &self,
        screenshot_id: i64,
        game: Option<&str>,
        shot_sidecar_dir: Option<&Path>,
    ) -> Result<ScreenshotRecord, String> {
        let updated = {
            let store = self.store.lock().expect("store lock");
            store
                .set_screenshot_game(screenshot_id, game)
                .map_err(|e| format!("failed to update screenshot game: {e}"))?
                .ok_or_else(|| "screenshot not found in library".to_string())?
        };
        patch_screenshot_sidecar_metadata_with_dir(
            &updated.path,
            shot_sidecar_dir,
            Some(game),
            None,
            None,
            &updated,
        )
        .map_err(|e| format!("failed to update screenshot sidecar: {e}"))?;
        Ok(updated)
    }

    fn remember_game_alias(&self, exe_name: &str, game: &str) -> Result<(), String> {
        let Some(norm_exe) = normalize_exe_name(exe_name) else {
            return Ok(());
        };
        let Some(clean_game) = sanitize_game_name(game) else {
            return Ok(());
        };
        let conflicts = {
            let mut settings = self.settings.lock().expect("settings lock");
            settings.game_aliases.insert(norm_exe, clean_game);
            save_settings(&self.settings_path, &settings)
                .map_err(|e| format!("failed to save game alias: {e}"))?;
            settings.hotkeys.normalize_all().unwrap_or_default()
        };
        let snapshot = self.settings_snapshot(conflicts);
        self.emit_event("settings-updated", snapshot);
        Ok(())
    }

    pub fn maybe_enqueue_auto_discord(&self, clip: &ClipRecord, sdr_white_nits: f32) {
        let (
            enabled,
            plan,
            caps,
            curve,
            discord_dir,
            system_gain,
            mic_gain,
            preserve_stems,
            already_merged,
        ) = {
            let s = self.settings.lock().expect("settings lock");
            let p = s.active_profile();
            let enabled_sources = match p.audio_mode {
                AudioMixerMode::Simple => usize::from(p.audio_system) + usize::from(p.audio_mic),
                AudioMixerMode::ExcludeApp => 1 + usize::from(p.audio_mic),
                AudioMixerMode::Advanced => p.audio_apps.len() + usize::from(p.audio_mic),
            };
            (
                s.exports.auto_discord_on_save,
                s.exports.default_discord_plan,
                s.exports.upload_caps,
                s.exports.default_tonemap_curve,
                s.exports.destinations.discord_dir.clone(),
                p.system_gain,
                p.mic_gain,
                p.preserve_stems,
                p.merge_audio_tracks && enabled_sources >= 2,
            )
        };
        if !enabled {
            return;
        }
        let duration_s = if clip.duration_ns > 0 {
            (clip.duration_ns as f64) / 1_000_000_000.0
        } else {
            return;
        };
        let fit = compute_fit(duration_s, caps.cap_for(&plan), DEFAULT_AUDIO_BPS);
        if !fit.fits_whole_clip {
            self.emit_event(
                "auto-discord-skipped",
                AutoDiscordSkippedPayload {
                    clip_title: clip.title.clone(),
                    reason: format!(
                        "{:.1}s exceeds Discord upload limit (max {:.1}s at floor)",
                        fit.clip_duration_s, fit.floor_fit_s
                    ),
                },
            );
            return;
        }

        let mut out_path = self
            .storage_layout()
            .default_export_path(&clip.path, "discord");
        if let Some(dir) = discord_dir {
            if !dir.as_os_str().is_empty() {
                if let Some(file_name) = out_path.file_name() {
                    out_path = dir.join(file_name);
                }
            }
        }
        let preset = ExportPreset::Discord {
            plan,
            caps,
            tonemap: TonemapConfig {
                peak_nits: clip.peak_nits.unwrap_or(1000.0),
                sdr_white_nits,
                desat: 0.0,
                curve,
            },
            audio: AudioMixOptions {
                stem_gains: if already_merged {
                    Vec::new()
                } else {
                    vec![system_gain, mic_gain]
                },
                preserve_stems,
                audio_bitrate_bps: DEFAULT_AUDIO_BPS,
            },
        };
        let _ = self.enqueue_export(
            clip,
            out_path,
            preset,
            None,
            "Auto Discord MP4".to_string(),
            ExportOrigin::AutoDiscord,
        );
    }

    pub fn active_display_id(&self) -> u32 {
        self.settings
            .lock()
            .expect("settings lock")
            .active_profile()
            .display_id
    }

    pub fn grab_still_for_display(
        &self,
        display_id: u32,
    ) -> Result<(CapturedStill, DisplayInfo), String> {
        let active_capture = {
            let capture = self.capture.lock().expect("capture lock");
            if capture.is_active() && capture.status().display_id == display_id {
                let active_id = capture.status().display_id;
                let cached_display = capture.display_info();
                let still = capture.capture_still()?;
                Some((still, active_id, cached_display))
            } else {
                None
            }
        };
        match active_capture {
            Some((still, _resolved_id, Some(display))) => Ok((still, display)),
            Some((still, resolved_id, None)) => {
                let display = resolve_display_info(resolved_id, &still);
                Ok((still, display))
            }
            None => capture_one_shot_still_with_display(display_id)
                .map_err(|e| format!("screenshot capture failed: {e}")),
        }
    }

    pub fn finalize_screenshot(
        self: &Arc<Self>,
        still: CapturedStill,
        region: Option<CropRect>,
        cached_full_rgb: Option<&RenderedSdrPixels>,
        detected: Option<DetectedApp>,
    ) -> Result<(ScreenshotRecord, bool), String> {
        let layout = self.storage_layout();
        let now_s = unix_now_s();
        let game_ref = detected.as_ref().map(|d| d.game.as_str());
        let dest_dir = layout.screenshot_save_dir_for_game(now_s, game_ref);
        let stem = unique_media_stem(&dest_dir, "png", game_ref, "shot", &local_now());
        let meta = detected.as_ref().map(|d| ScreenshotMeta {
            game: Some(d.game.clone()),
            exe_name: d.exe_name.clone(),
            favorite: false,
        });

        let (saved, rendered) = save_screenshot_sdr_in_dirs(
            &still,
            &dest_dir,
            &stem,
            region,
            cached_full_rgb,
            None,
            meta.as_ref(),
            layout.screenshot_sidecar_dir.as_deref(),
        )
        .map_err(|e| format!("failed to save screenshot: {e}"))?;

        let clipboard_ok = copy_image_to_clipboard(
            rendered.width,
            rendered.height,
            &rendered.rgba,
            &rendered.png_bytes,
        )
        .is_ok();
        self.play_cue_if_enabled(SoundCue::Screenshot);

        let record = {
            let store = self.store.lock().expect("store lock");
            store
                .ingest_screenshot_with_dirs(
                    &saved.sdr_path,
                    layout.screenshot_sidecar_dir.as_deref(),
                    layout.hdr_master_dir.as_deref(),
                )
                .map_err(|e| format!("failed to index screenshot: {e}"))?
        };

        let color_tag = if record.is_hdr { "HDR + sRGB" } else { "SDR" };
        let clip_tag = if clipboard_ok {
            " · Copied to clipboard"
        } else {
            ""
        };
        let dims = format!("{}×{} · {color_tag}{clip_tag}", record.width, record.height);
        self.emit_event(
            "screenshot-saved",
            ScreenshotSavedPayload {
                screenshot: record.clone(),
                clipboard_ok,
            },
        );
        let toast_title = match record.game.as_deref() {
            Some(game) => format!("Screenshot saved · {game}"),
            None => "Screenshot saved".to_string(),
        };
        self.emit_event("library-updated", ());
        self.show_topmost_toast(toast_title, dims, false);

        if still.color.is_hdr() && still.format == StillPixelFormat::Rgba16FloatScrgb {
            let state_bg = Arc::clone(self);
            let sdr_path = saved.sdr_path;
            let shot_sidecar_dir = layout.screenshot_sidecar_dir.clone();
            let hdr_master_dir = layout.hdr_master_dir.clone();
            let _ = std::thread::Builder::new()
                .name("bloop-hdr-shot".to_string())
                .spawn(move || {
                    if save_screenshot_hdr_master_in_dirs(
                        &still,
                        &dest_dir,
                        &stem,
                        region,
                        shot_sidecar_dir.as_deref(),
                        hdr_master_dir.as_deref(),
                    )
                    .is_ok()
                        && sdr_path.exists()
                    {
                        let ingested = {
                            let store = state_bg.store.lock().expect("store lock");
                            store
                                .ingest_screenshot_with_dirs(
                                    &sdr_path,
                                    shot_sidecar_dir.as_deref(),
                                    hdr_master_dir.as_deref(),
                                )
                                .is_ok()
                        };
                        if ingested {
                            state_bg.emit_event("library-updated", ());
                        }
                    }
                });
        }

        Ok((record, clipboard_ok))
    }

    pub fn prewarm_windows(&self) {
        let Some(app) = self.app_handle.lock().expect("app_handle lock").clone() else {
            return;
        };
        let _ = ensure_region_selector_window(&app);
        let _ = ensure_toast_window(&app);
    }

    pub fn begin_region_screenshot(
        self: &Arc<Self>,
        still: CapturedStill,
        display: DisplayInfo,
        detected: Option<DetectedApp>,
    ) -> Result<(), String> {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let preview_path = self.cache_dir().join(format!("region-freeze-{millis}.bmp"));
        let cached_sdr = write_preview_bmp(&still, &preview_path, None)
            .map_err(|e| format!("failed to prepare region preview: {e}"))?;

        let dto = RegionFreezeDto {
            preview_path: preview_path.to_string_lossy().into_owned(),
            width: still.width,
            height: still.height,
            is_hdr: still.color.is_hdr(),
            display_id: display.id,
        };

        let prev = {
            let mut slot = self.pending_region.lock().expect("pending_region lock");
            slot.replace(PendingRegionCapture {
                still,
                display: display.clone(),
                preview_path,
                cached_sdr,
                detected,
            })
        };
        if let Some(old) = prev {
            let _ = std::fs::remove_file(old.preview_path);
        }

        let app = self
            .app_handle
            .lock()
            .expect("app_handle lock")
            .clone()
            .ok_or_else(|| "application window is not ready".to_string())?;

        let win = ensure_region_selector_window(&app)?;

        let _ = win.set_position(tauri::Position::Physical(tauri::PhysicalPosition::new(
            display.left,
            display.top,
        )));
        let _ = win.set_size(tauri::Size::Physical(tauri::PhysicalSize::new(
            display.width,
            display.height,
        )));
        let _ = app.emit_to("region-selector", "region-freeze", &dto);
        Ok(())
    }

    pub fn clear_pending_region(&self) {
        let pending = self
            .pending_region
            .lock()
            .expect("pending_region lock")
            .take();
        if let Some(item) = pending {
            let _ = std::fs::remove_file(item.preview_path);
        }
    }

    pub fn dispatch_hotkey_event(self: &Arc<Self>, event: ActionEvent) {
        if event.action == Action::MicControl {
            let changed = {
                let capture = self.capture.lock().expect("capture lock");
                capture.handle_mic_hotkey(event.pressed)
            };
            if let Some((status, muted)) = changed {
                self.play_cue_if_enabled(if muted {
                    SoundCue::MicMute
                } else {
                    SoundCue::MicUnmute
                });
                self.emit_event("capture-status", status);
            }
            return;
        }
        if event.pressed {
            self.dispatch_hotkey_action(event.action);
        }
    }

    pub fn dispatch_hotkey_action(self: &Arc<Self>, action: Action) {
        tracing::info!(action = action.id(), "global hotkey triggered");
        match action {
            Action::SaveClip => {
                let res = {
                    let capture = self.capture.lock().expect("capture lock");
                    capture.save_clip()
                };
                if let Err(err) = res {
                    self.emit_pipeline_notice("Save Clip", &err, true);
                }
            }
            Action::ToggleRecording => {
                let res = {
                    let capture = self.capture.lock().expect("capture lock");
                    capture.toggle_recording()
                };
                if let Err(err) = res {
                    self.emit_pipeline_notice("Recording", &err, true);
                }
            }
            Action::ScreenshotFull => {
                let display_id = self.active_display_id();
                let state = Arc::clone(self);
                std::thread::spawn(move || {
                    let detected = state.detect_app_for_display(display_id);
                    match state.grab_still_for_display(display_id) {
                        Ok((still, _)) => {
                            if let Err(err) = state.finalize_screenshot(still, None, None, detected)
                            {
                                state.emit_screenshot_failed(err);
                            }
                        }
                        Err(err) => {
                            state.emit_screenshot_failed(err);
                        }
                    }
                });
            }
            Action::ScreenshotRegion => {
                let display_id = self.active_display_id();
                let state = Arc::clone(self);
                std::thread::spawn(move || {
                    let detected = state.detect_app_for_display(display_id);
                    match state.grab_still_for_display(display_id) {
                        Ok((still, display)) => {
                            if let Err(err) =
                                state.begin_region_screenshot(still, display, detected)
                            {
                                state.emit_screenshot_failed(err);
                            }
                        }
                        Err(err) => {
                            state.emit_screenshot_failed(err);
                        }
                    }
                });
            }
            Action::OpenLibrary => {
                let handle = self.app_handle.lock().expect("app_handle lock").clone();
                if let Some(app) = handle {
                    if let Some(window) = app.get_webview_window("main") {
                        let _ = window.unminimize();
                        let _ = window.show();
                        let _ = window.set_focus();
                    }
                }
            }
            Action::MicControl => {
                self.dispatch_hotkey_event(ActionEvent {
                    action: Action::MicControl,
                    pressed: true,
                });
            }
        }
    }

    pub fn emit_pipeline_notice(&self, title: &str, message: &str, is_error: bool) {
        if is_error {
            tracing::error!(%title, %message, "pipeline notice");
        } else {
            tracing::info!(%title, %message, "pipeline notice");
        }
        self.emit_event(
            "pipeline-notice",
            PipelineNoticePayload {
                title: title.to_string(),
                message: message.to_string(),
                is_error,
            },
        );
        self.show_topmost_toast(title, message, is_error);
    }

    /// Show a non-focus-stealing, capture-excluded topmost toast when the main
    /// window is hidden or unfocused (§6.4 / §7.6).
    pub fn show_topmost_toast(
        &self,
        title: impl Into<String>,
        body: impl Into<String>,
        is_error: bool,
    ) {
        let Some(app) = self.app_handle.lock().expect("app_handle lock").clone() else {
            return;
        };
        if let Some(main) = app.get_webview_window("main") {
            if main.is_visible().unwrap_or(false) && main.is_focused().unwrap_or(false) {
                return;
            }
        }

        let payload = TopmostToastPayload {
            title: title.into(),
            body: body.into(),
            is_error,
        };
        {
            let mut slot = self.latest_toast.lock().expect("latest_toast lock");
            *slot = Some(payload.clone());
        }

        let Ok(win) = ensure_toast_window(&app) else {
            return;
        };

        let bounds = win
            .primary_monitor()
            .ok()
            .flatten()
            .map(|mon| {
                let pos = mon.position();
                let size = mon.size();
                (pos.x, pos.y, size.width, size.height)
            })
            .or_else(|| {
                list_displays()
                    .into_iter()
                    .next()
                    .map(|d| (d.left, d.top, d.width, d.height))
            });

        if let Some((left, top, width, height)) = bounds {
            let scale = win.scale_factor().unwrap_or(1.0);
            let w_px = (360.0 * scale).round() as i32;
            let h_px = (88.0 * scale).round() as i32;
            let x = (left + width as i32 - w_px - 24).max(left);
            let y = (top + height as i32 - h_px - 64).max(top);
            let _ = win.set_position(tauri::Position::Physical(tauri::PhysicalPosition::new(
                x, y,
            )));
        }
        let _ = app.emit_to("bloop-toast", "toast-show", &payload);
        let _ = win.show();
    }

    pub fn play_cue_if_enabled(&self, cue: SoundCue) {
        let (enabled, volume) = {
            let s = self.settings.lock().expect("settings lock");
            (s.sound.sound_cues_enabled, s.sound.sound_cues_volume)
        };
        if enabled && volume > 0.0 {
            play_sound_cue(cue, volume);
        }
    }

    pub fn stop_audio_meter(&self) {
        let mut slot = self.audio_meter.lock().expect("audio_meter lock");
        if let Some(mut meter) = slot.take() {
            meter.stop();
        }
    }

    pub fn start_audio_meter(
        self: &Arc<Self>,
        output_device_id: Option<String>,
        input_device_id: Option<String>,
        monitor_output: bool,
        monitor_input: bool,
    ) {
        self.stop_audio_meter();
        if !monitor_output && !monitor_input {
            return;
        }
        let weak = Arc::downgrade(self);
        let meter = AudioMeter::start(
            output_device_id,
            input_device_id,
            monitor_output,
            monitor_input,
            move |levels| {
                if let Some(st) = weak.upgrade() {
                    st.emit_event("audio-meter-levels", AudioMeterLevelsDto::from(levels));
                }
            },
        );
        let mut slot = self.audio_meter.lock().expect("audio_meter lock");
        *slot = Some(meter);
    }

    pub fn start_active_profile_capture(self: &Arc<Self>) -> Result<CaptureStatusDto, String> {
        let config = {
            let s = self.settings.lock().expect("settings lock");
            let p = s.active_profile();
            CaptureStartConfigDto {
                display_id: p.display_id,
                capture_target: Some(p.resolved_capture_target()),
                resolution_scale: p.resolution_scale,
                encoder_load: p.encoder_load,
                replay_s: p.replay_length_s,
                cap_fps: p.cap_fps,
                audio_system: p.audio_system,
                audio_mic: p.audio_mic,
                keyframe_interval_s: p.keyframe_interval_s,
                bitrate_mbps: p.bitrate_mbps,
                free_space_floor_gib: s.storage.free_space_floor_gib,
                pause_on_battery: s.startup.pause_on_battery,
                health_warnings: p.health_warnings,
                codec_preference: p.codec_preference,
                audio_mode: p.audio_mode,
                system_device_id: p.system_device_id.clone(),
                mic_device_id: p.mic_device_id.clone(),
                excluded_audio_app: p.excluded_audio_app.clone(),
                audio_apps: p.audio_apps.clone(),
                merge_audio_tracks: p.merge_audio_tracks,
                system_gain: p.system_gain,
                mic_gain: p.mic_gain,
                mic_control_mode: p.mic_control_mode,
                mic_high_pass: p.mic_high_pass,
                mic_noise_gate_enabled: p.mic_noise_gate_enabled,
                mic_gate_threshold_db: p.mic_gate_threshold_db,
                mic_gate_hold_ms: p.mic_gate_hold_ms,
                mic_gate_release_ms: p.mic_gate_release_ms,
                record_preroll: p.record_preroll,
                live_preview: p.live_preview,
                live_preview_fps: p.live_preview_fps,
            }
        };
        let layout = self.storage_layout();
        let queue = Arc::clone(&self.queue);
        let weak_save = Arc::downgrade(self);
        let weak_status = Arc::downgrade(self);
        let weak_notice = Arc::downgrade(self);
        let weak_preview = Arc::downgrade(self);
        let weak_cue = Arc::downgrade(self);
        let weak_ctx = Arc::downgrade(self);
        let callbacks = CaptureCallbacks {
            on_saved: Arc::new(move |saved, sdr_white_nits| {
                if let Some(st) = weak_save.upgrade() {
                    st.ingest_saved_clip(saved, sdr_white_nits);
                }
            }),
            on_status: Arc::new(move |status| {
                if let Some(st) = weak_status.upgrade() {
                    st.emit_event("capture-status", status);
                }
            }),
            on_notice: Arc::new(move |title, msg, is_error| {
                if let Some(st) = weak_notice.upgrade() {
                    st.emit_pipeline_notice(&title, &msg, is_error);
                }
            }),
            on_preview: Arc::new(move |frame| {
                if let Some(st) = weak_preview.upgrade() {
                    st.emit_event("live-preview-frame", frame);
                }
            }),
            on_sound_cue: Arc::new(move |cue| {
                if let Some(st) = weak_cue.upgrade() {
                    st.play_cue_if_enabled(cue);
                }
            }),
            resolve_save_context: Arc::new(move || {
                if let Some(st) = weak_ctx.upgrade() {
                    let s = st.settings.lock().expect("settings lock");
                    (
                        s.storage.resolve_layout(),
                        s.storage.detect_active_app,
                        s.game_aliases.clone(),
                    )
                } else {
                    (StorageLayout {
                        clean_mode: false,
                        game_subfolders: false,
                        clips_root: PathBuf::from("bloop"),
                        data_root: PathBuf::from("bloop"),
                        db_path: PathBuf::from("bloop").join("library.db"),
                        buffer_dir: PathBuf::from("bloop").join("buffer"),
                        cache_dir: PathBuf::from("bloop").join(".cache"),
                        sidecar_dir: None,
                        screenshot_sidecar_dir: None,
                        hdr_master_dir: None,
                        exports_dir: None,
                        screenshots_root: PathBuf::from("bloop"),
                        custom_screenshot_dir: None,
                    }, false, std::collections::BTreeMap::new())
                }
            }),
        };
        let mut capture = self.capture.lock().expect("capture lock");
        capture.start(config, layout, queue, callbacks)
    }

    pub fn settings_snapshot(&self, conflicts: Vec<HotkeyConflictDto>) -> SettingsSnapshotDto {
        let settings = self.settings.lock().expect("settings lock").clone();
        let layout = settings.storage.resolve_layout();
        let power = match power_source() {
            PowerSource::Ac => "ac",
            PowerSource::Battery => "battery",
            PowerSource::Unknown => "unknown",
        };
        let free_clips = free_disk_bytes(&layout.clips_root).ok();
        let free_data = if layout.data_root != layout.clips_root {
            free_disk_bytes(&layout.data_root).ok()
        } else {
            None
        };
        let free_disk = match (free_clips, free_data) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) => 0,
        };
        let launch_actual = get_launch_at_login().unwrap_or(settings.startup.launch_at_login);
        SettingsSnapshotDto {
            settings,
            conflicts,
            power_source: power,
            free_disk_bytes: free_disk,
            launch_at_login_actual: launch_actual,
            help: SETTINGS_HELP.to_vec(),
        }
    }
}

pub fn ensure_region_selector_window(app: &AppHandle) -> Result<tauri::WebviewWindow, String> {
    if let Some(existing) = app.get_webview_window("region-selector") {
        return Ok(existing);
    }
    tauri::WebviewWindowBuilder::new(
        app,
        "region-selector",
        tauri::WebviewUrl::App("region.html".into()),
    )
    .title("bloop region screenshot")
    .decorations(false)
    .always_on_top(true)
    .skip_taskbar(true)
    .shadow(false)
    .resizable(false)
    .visible(false)
    .content_protected(true)
    .build()
    .map_err(|e| format!("failed to open region selector: {e}"))
}

pub fn ensure_toast_window(app: &AppHandle) -> Result<tauri::WebviewWindow, String> {
    if let Some(existing) = app.get_webview_window("bloop-toast") {
        return Ok(existing);
    }
    tauri::WebviewWindowBuilder::new(
        app,
        "bloop-toast",
        tauri::WebviewUrl::App("toast.html".into()),
    )
    .title("bloop notification")
    .decorations(false)
    .always_on_top(true)
    .skip_taskbar(true)
    .resizable(false)
    .focused(false)
    .inner_size(360.0, 88.0)
    .content_protected(true)
    .shadow(true)
    .visible(false)
    .build()
    .map_err(|e| format!("failed to open toast window: {e}"))
}

pub fn resolve_display_info(display_id: u32, still: &CapturedStill) -> DisplayInfo {
    list_displays()
        .into_iter()
        .find(|d| d.id == display_id)
        .unwrap_or(DisplayInfo {
            id: display_id,
            left: 0,
            top: 0,
            width: still.width,
            height: still.height,
            refresh_hz: 60,
            color: still.color,
            sdr_white_nits: still.sdr_white_nits,
        })
}

#[cfg(test)]
pub fn default_export_path(input: &Path, suffix: &str) -> PathBuf {
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("clip");
    let clean_suffix = suffix.trim_start_matches('.');
    let file_name = format!("{stem}.{clean_suffix}.mp4");
    match input.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(file_name),
        _ => PathBuf::from(file_name),
    }
}

pub fn unix_now_s() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

pub fn validate_clip_stem(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let stem = match trimmed.rsplit_once('.') {
        Some((head, ext)) if ext.eq_ignore_ascii_case("mkv") => head.trim(),
        _ => trimmed,
    };
    if stem.is_empty() {
        return Err("Clip name cannot be empty.".to_string());
    }
    if stem == "." || stem == ".." {
        return Err("Clip name cannot be '.' or '..'.".to_string());
    }
    if stem.ends_with('.') {
        return Err("Clip name cannot end with a period.".to_string());
    }
    if stem.chars().count() > 200 {
        return Err("Clip name is too long (max 200 characters).".to_string());
    }
    if stem
        .chars()
        .any(|c| matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_control())
    {
        return Err(
            "Clip name cannot contain < > : \" / \\ | ? * or control characters.".to_string(),
        );
    }
    let base = stem.split('.').next().unwrap_or(stem).trim_end();
    if matches!(
        base.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    ) {
        return Err(format!("\"{base}\" is a reserved Windows device name."));
    }
    Ok(stem.to_string())
}

/// Move legacy sibling `.bloop.json` and `.hdr.png` files into the clean data
/// directories when Clean media folders mode is enabled, updating SQLite paths.
///
/// Cross-drive moves fall back to copy + sync + remove. Existing destination
/// files are never blindly overwritten unless identical in path.
pub fn migrate_clean_media_sidecars(layout: &StorageLayout, store: &LibraryStore) -> usize {
    if !layout.clean_mode {
        return 0;
    }
    let _ = layout.ensure_dirs();
    let mut moved = 0usize;

    if let Some(sidecar_dir) = layout.sidecar_dir.as_deref() {
        if let Ok(clips) = store.list_clips(ColorFilter::All) {
            for clip in clips {
                let legacy = clip.path.with_extension("bloop.json");
                let target = sidecar_path_for(&clip.path, Some(sidecar_dir));
                if move_file_safe(&legacy, &target) {
                    moved += 1;
                }
            }
        }
    }

    let shot_sidecar_dir = layout.screenshot_sidecar_dir.as_deref();
    let hdr_master_dir = layout.hdr_master_dir.as_deref();
    if shot_sidecar_dir.is_some() || hdr_master_dir.is_some() {
        if let Ok(shots) = store.list_screenshots(ColorFilter::All) {
            for shot in shots {
                let mut hdr_moved = false;
                if let Some(sdir) = shot_sidecar_dir {
                    let legacy = shot.path.with_extension("bloop.json");
                    let target = screenshot_sidecar_path_for(&shot.path, Some(sdir));
                    if move_file_safe(&legacy, &target) {
                        moved += 1;
                    }
                }
                if let Some(hdir) = hdr_master_dir {
                    let legacy_sibling = shot.path.with_extension("hdr.png");
                    let target = screenshot_hdr_master_path_for(&shot.path, Some(hdir));
                    if move_file_safe(&legacy_sibling, &target) {
                        moved += 1;
                        hdr_moved = true;
                    } else if let Some(stored_hdr) = shot.hdr_master_path.as_deref() {
                        if !same_path_ignore_case(stored_hdr, &target)
                            && move_file_safe(stored_hdr, &target)
                        {
                            moved += 1;
                            hdr_moved = true;
                        }
                    }
                }
                if hdr_moved && shot.path.exists() {
                    let _ = store.ingest_screenshot_with_dirs(
                        &shot.path,
                        shot_sidecar_dir,
                        hdr_master_dir,
                    );
                }
            }
        }
    }

    moved
}

fn move_file_safe(src: &Path, dst: &Path) -> bool {
    if same_path_ignore_case(src, dst) || !src.is_file() || dst.exists() {
        return false;
    }
    if let Some(parent) = dst.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return false;
        }
    }
    if std::fs::rename(src, dst).is_ok() {
        return true;
    }
    // Cross-volume fallback: copy, fsync, then remove original.
    let copy_ok = (|| -> std::io::Result<()> {
        let mut reader = std::fs::File::open(src)?;
        let mut writer = std::fs::File::create(dst)?;
        std::io::copy(&mut reader, &mut writer)?;
        writer.sync_all()?;
        Ok(())
    })();
    if copy_ok.is_ok() {
        let _ = std::fs::remove_file(src);
        true
    } else {
        let _ = std::fs::remove_file(dst);
        false
    }
}

fn same_path_ignore_case(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        let na = a.to_string_lossy().replace('/', "\\");
        let nb = b.to_string_lossy().replace('/', "\\");
        na.eq_ignore_ascii_case(&nb)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bloop_core::color::ColorInfo;
    use bloop_store::NewClip;

    #[test]
    fn default_export_path_keeps_parent_and_appends_preset_suffix() {
        let p = Path::new("D:\\clips\\2026-11-27\\clip-12001.mkv");
        assert_eq!(
            default_export_path(p, "discord"),
            PathBuf::from("D:\\clips\\2026-11-27\\clip-12001.discord.mp4")
        );
        assert_eq!(
            default_export_path(p, "youtube"),
            PathBuf::from("D:\\clips\\2026-11-27\\clip-12001.youtube.mp4")
        );
    }

    #[test]
    fn display_dto_formats_hdr_and_sdr_labels() {
        let hdr = DisplayInfo {
            id: 1,
            left: 0,
            top: 0,
            width: 3840,
            height: 2160,
            refresh_hz: 144,
            color: ColorInfo::hdr_pq_2020(1000.0),
            sdr_white_nits: Some(203.0),
        };
        let hdr_dto = DisplayDto::from(&hdr);
        assert!(hdr_dto.is_hdr);
        assert!(hdr_dto.label.contains("3840×2160"));
        assert!(hdr_dto.label.contains("HDR · 1000 nits"));

        let sdr = DisplayInfo {
            id: 0,
            left: 1920,
            top: 0,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            color: ColorInfo::sdr_709(),
            sdr_white_nits: None,
        };
        let sdr_dto = DisplayDto::from(&sdr);
        assert!(!sdr_dto.is_hdr);
        assert!(sdr_dto.label.contains("(SDR)"));
    }

    #[test]
    fn enqueue_poster_and_proxy_deduplicate_active_jobs() {
        let root = std::env::temp_dir().join(format!("bloop-app-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let state = AppState::new_with_settings_path(root.clone(), root.join("settings.json"))
            .expect("init app state");
        state.queue.set_buffer_active(true);

        let clip = {
            let store = state.store.lock().unwrap();
            store
                .upsert_clip(&NewClip {
                    path: root.join("clip-1.mkv"),
                    title: "clip-1".to_string(),
                    created_at_s: 1_795_737_600,
                    start_ns: 0,
                    duration_ns: 5_000_000_000,
                    bytes: 1024,
                    is_hdr: true,
                    peak_nits: Some(1000.0),
                    sdr_white_nits: Some(203.0),
                    truncated: false,
                    game: None,
                    exe_name: None,
                    favorite: false,
                })
                .unwrap()
        };

        let p1 = state
            .enqueue_poster_if_missing(&clip)
            .expect("first poster");
        let p2 = state
            .enqueue_poster_if_missing(&clip)
            .expect("dedup poster");
        assert_eq!(p1.id, p2.id);

        let x1 = state.enqueue_proxy_if_needed(&clip).expect("first proxy");
        let x2 = state.enqueue_proxy_if_needed(&clip).expect("dedup proxy");
        assert_eq!(x1.id, x2.id);

        let trim_job = state.enqueue_trim(
            &clip,
            root.join("clip-1.trim.mkv"),
            TrimRange::new(1.0, 3.0).unwrap(),
            TrimMode::Fast,
        );
        assert_eq!(trim_job.kind, JobKindDto::Trim);
        assert_eq!(trim_job.status, JobStatusDto::PausedForBuffer);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn finalize_screenshot_writes_files_and_indexes_in_sqlite() {
        use bloop_core::screenshot::StillPixelFormat;
        use bloop_store::ColorFilter;

        let root = std::env::temp_dir().join(format!("bloop-app-shot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let state = Arc::new(
            AppState::new_with_settings_path(root.clone(), root.join("settings.json"))
                .expect("init app state"),
        );

        let still = CapturedStill {
            width: 4,
            height: 2,
            format: StillPixelFormat::Bgra8Srgb,
            color: ColorInfo::sdr_709(),
            sdr_white_nits: None,
            pixels: vec![128; 4 * 2 * 4],
        };
        let (record, _clipboard_ok) = state
            .finalize_screenshot(
                still,
                Some(CropRect {
                    x: 1,
                    y: 0,
                    width: 2,
                    height: 2,
                }),
                None,
                None,
            )
            .expect("finalize screenshot");
        assert!(record.path.exists());
        assert_eq!(record.width, 2);
        assert_eq!(record.height, 2);
        assert!(record.is_region);
        assert!(!record.is_hdr);

        let listed = state
            .store
            .lock()
            .unwrap()
            .list_screenshots(ColorFilter::All)
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, record.id);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn finalize_hdr_screenshot_indexes_immediately_and_writes_hdr_master_async() {
        use bloop_core::screenshot::StillPixelFormat;
        use bloop_store::ColorFilter;

        let root = std::env::temp_dir().join(format!("bloop-app-hdr-shot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let state = Arc::new(
            AppState::new_with_settings_path(root.clone(), root.join("settings.json"))
                .expect("init app state"),
        );

        let mut pixels = Vec::with_capacity(4 * 2 * 8);
        for _ in 0..(4 * 2) {
            pixels.extend_from_slice(&0x4100u16.to_le_bytes()); // 2.5
            pixels.extend_from_slice(&0x3c00u16.to_le_bytes()); // 1.0
            pixels.extend_from_slice(&0x3c00u16.to_le_bytes()); // 1.0
            pixels.extend_from_slice(&0x3c00u16.to_le_bytes()); // 1.0
        }
        let still = CapturedStill {
            width: 4,
            height: 2,
            format: StillPixelFormat::Rgba16FloatScrgb,
            color: ColorInfo::hdr_pq_2020(1000.0),
            sdr_white_nits: Some(200.0),
            pixels,
        };
        let (record, _clipboard_ok) = state
            .finalize_screenshot(still, None, None, None)
            .expect("finalize HDR screenshot");
        assert!(record.path.exists());
        assert!(record.is_hdr);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut hdr_indexed = false;
        while std::time::Instant::now() < deadline {
            let listed = state
                .store
                .lock()
                .unwrap()
                .list_screenshots(ColorFilter::All)
                .unwrap();
            if let Some(found) = listed.iter().find(|s| s.id == record.id) {
                if let Some(master) = &found.hdr_master_path {
                    if master.exists() {
                        hdr_indexed = true;
                        break;
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(hdr_indexed, "async HDR master was not written and indexed");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn clean_mode_keeps_clip_folder_mkv_only_and_routes_support_files_to_data_dir() {
        use bloop_core::screenshot::StillPixelFormat;

        let dir = std::env::temp_dir().join(format!("bloop-app-clean-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let clips_dir = dir.join("clips_only");
        let data_dir = dir.join("support_data");
        std::fs::create_dir_all(&clips_dir).unwrap();

        let settings_path = dir.join("settings.json");
        let mut cfg = AppSettings::default_for_root(clips_dir.clone());
        cfg.storage.clean_clip_folder = true;
        cfg.storage.data_folder = Some(data_dir.clone());
        crate::settings::save_settings(&settings_path, &cfg).expect("save clean settings");

        let state = Arc::new(
            AppState::new_with_settings_path(clips_dir.clone(), settings_path)
                .expect("init clean AppState"),
        );

        assert!(data_dir.join("library.db").exists());
        assert!(!clips_dir.join("library.db").exists());
        assert_eq!(state.cache_dir(), data_dir.join("cache"));

        let info = state.app_info();
        assert!(info.clean_clip_folder);
        assert_eq!(
            info.default_exports_dir,
            Some(data_dir.join("exports").to_string_lossy().into_owned())
        );

        let still = CapturedStill {
            width: 4,
            height: 2,
            format: StillPixelFormat::Bgra8Srgb,
            color: ColorInfo::sdr_709(),
            sdr_white_nits: None,
            pixels: vec![128; 4 * 2 * 4],
        };
        let (shot, _) = state
            .finalize_screenshot(still, None, None, None)
            .expect("save screenshot in clean mode");
        assert!(shot.path.starts_with(data_dir.join("screenshots")));
        assert_eq!(std::fs::read_dir(&clips_dir).unwrap().count(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_clip_stem_accepts_clean_names_and_rejects_invalid_windows_names() {
        assert_eq!(validate_clip_stem("  clutch play  ").unwrap(), "clutch play");
        assert_eq!(validate_clip_stem("clutch.mkv").unwrap(), "clutch");
        assert_eq!(validate_clip_stem("clutch.MKV").unwrap(), "clutch");
        assert_eq!(validate_clip_stem("café-🎮").unwrap(), "café-🎮");

        assert!(validate_clip_stem("").is_err());
        assert!(validate_clip_stem("   ").is_err());
        assert!(validate_clip_stem(".mkv").is_err());
        assert!(validate_clip_stem(".").is_err());
        assert!(validate_clip_stem("..").is_err());
        assert!(validate_clip_stem("bad.").is_err());
        assert!(validate_clip_stem("a/b").is_err());
        assert!(validate_clip_stem("a:b").is_err());
        assert!(validate_clip_stem("a*b").is_err());
        assert!(validate_clip_stem("CON").is_err());
        assert!(validate_clip_stem("nul.1").is_err());
        assert!(validate_clip_stem(&"x".repeat(201)).is_err());
    }

    #[test]
    fn rename_clip_moves_master_sidecar_updates_index_and_queued_jobs() {
        let dir = std::env::temp_dir().join(format!("bloop-app-rename-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let state = AppState::new_with_settings_path(dir.clone(), dir.join("settings.json"))
            .expect("init app state");
        state.queue.set_buffer_active(true);

        let clip_dir = dir.join("clips").join("2026-12-04");
        std::fs::create_dir_all(&clip_dir).unwrap();
        let old_mkv = clip_dir.join("clip-old.mkv");
        let old_sidecar = old_mkv.with_extension("bloop.json");
        let other_mkv = clip_dir.join("taken.mkv");
        std::fs::write(&old_mkv, b"fake-mkv").unwrap();
        std::fs::write(
            &old_sidecar,
            r#"{"color":{"primaries":"bt709","transfer":"srgb","matrix":"bt709","range":"limited","peak_nits":null},"start_ns":0,"duration_ns":5000000000,"truncated":false,"game":"Elden Ring","exe_name":"eldenring.exe","favorite":true}"#,
        )
        .unwrap();
        std::fs::write(&other_mkv, b"other-mkv").unwrap();

        let clip = {
            let store = state.store.lock().unwrap();
            let rec = store
                .ingest_clip(&old_mkv)
                .expect("ingest old clip");
            let poster = poster_path(&state.cache_dir(), rec.id);
            let proxy = proxy_path(&state.cache_dir(), rec.id);
            store.set_poster(rec.id, &poster).unwrap();
            store
                .set_proxy(rec.id, ProxyStatus::Ready, Some(&proxy))
                .unwrap();
            store.get_clip(rec.id).unwrap().unwrap()
        };

        let paused_job = state.enqueue_trim(
            &clip,
            clip_dir.join("clip-old.trim.mkv"),
            TrimRange::new(1.0, 3.0).unwrap(),
            TrimMode::Fast,
        );
        assert_eq!(paused_job.status, JobStatusDto::PausedForBuffer);

        // Collision with existing file on disk is rejected without touching old_mkv.
        let collision_err = state
            .rename_clip(clip.id, "taken")
            .expect_err("collision should fail");
        assert!(collision_err.contains("already exists"));
        assert!(old_mkv.exists());

        // Rename master + sibling sidecar + DB + queued job title.
        let renamed = state
            .rename_clip(clip.id, "Epic Clutch.mkv")
            .expect("rename succeeds");
        let new_mkv = clip_dir.join("Epic Clutch.mkv");
        let new_sidecar = new_mkv.with_extension("bloop.json");
        assert_eq!(renamed.id, clip.id);
        assert_eq!(renamed.title, "Epic Clutch");
        assert_eq!(renamed.path, new_mkv);
        assert_eq!(renamed.poster_path, clip.poster_path);
        assert_eq!(renamed.proxy_path, clip.proxy_path);
        assert_eq!(renamed.game.as_deref(), Some("Elden Ring"));
        assert_eq!(renamed.exe_name.as_deref(), Some("eldenring.exe"));
        assert!(renamed.favorite);
        assert!(!old_mkv.exists());
        assert!(!old_sidecar.exists());
        assert!(new_mkv.exists());
        assert!(new_sidecar.exists());

        let jobs = state.jobs_snapshot();
        assert_eq!(jobs[0].clip_title, "Epic Clutch");

        // Case-only rename on Windows succeeds.
        let recased = state
            .rename_clip(clip.id, "epic clutch")
            .expect("case-only rename succeeds");
        assert_eq!(recased.title, "epic clutch");

        // No-op rename succeeds cleanly.
        let noop = state
            .rename_clip(clip.id, "epic clutch")
            .expect("noop rename succeeds");
        assert_eq!(noop.title, "epic clutch");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_clip_in_clean_mode_renames_metadata_sidecar() {
        let dir =
            std::env::temp_dir().join(format!("bloop-app-rename-clean-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let clips_dir = dir.join("clips_only");
        let data_dir = dir.join("support_data");
        let meta_dir = data_dir.join("metadata");
        std::fs::create_dir_all(&clips_dir).unwrap();
        std::fs::create_dir_all(&meta_dir).unwrap();

        let settings_path = dir.join("settings.json");
        let mut cfg = AppSettings::default_for_root(clips_dir.clone());
        cfg.storage.clean_clip_folder = true;
        cfg.storage.data_folder = Some(data_dir.clone());
        crate::settings::save_settings(&settings_path, &cfg).expect("save clean settings");

        let state = AppState::new_with_settings_path(clips_dir.clone(), settings_path)
            .expect("init clean AppState");

        let old_mkv = clips_dir.join("raw-name.mkv");
        let old_meta = meta_dir.join("raw-name.bloop.json");
        std::fs::write(&old_mkv, b"fake-hdr-mkv").unwrap();
        std::fs::write(
            &old_meta,
            r#"{"color":{"primaries":"bt2020","transfer":"pq","matrix":"bt2020nc","range":"limited","peak_nits":1000},"start_ns":0,"duration_ns":8000000000,"truncated":false}"#,
        )
        .unwrap();

        let clip = {
            let store = state.store.lock().unwrap();
            store
                .ingest_clip_with_sidecar_dir(&old_mkv, Some(&meta_dir))
                .expect("ingest clean clip")
        };
        assert!(clip.is_hdr);

        let renamed = state
            .rename_clip(clip.id, "final-name")
            .expect("rename in clean mode");
        let new_mkv = clips_dir.join("final-name.mkv");
        let new_meta = meta_dir.join("final-name.bloop.json");
        assert_eq!(renamed.path, new_mkv);
        assert_eq!(renamed.title, "final-name");
        assert!(!old_mkv.exists());
        assert!(!old_meta.exists());
        assert!(new_mkv.exists());
        assert!(new_meta.exists());

        // Re-scanning after rename preserves HDR metadata from the renamed sidecar.
        let store = state.store.lock().unwrap();
        store
            .scan_layout(&clips_dir, None, Some(&meta_dir), true)
            .unwrap();
        let re_read = store.get_clip(clip.id).unwrap().unwrap();
        assert!(re_read.is_hdr);
        assert_eq!(re_read.peak_nits, Some(1000.0));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_clip_game_remembers_alias_and_applies_to_all_matching_exe() {
        let dir = std::env::temp_dir().join(format!("bloop-app-game-alias-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let clips_dir = dir.join("clips");
        std::fs::create_dir_all(&clips_dir).unwrap();

        let settings_path = dir.join("settings.json");
        let state = AppState::new_with_settings_path(dir.clone(), settings_path.clone())
            .expect("init state");

        let mkv_a = clips_dir.join("a.mkv");
        let mkv_b = clips_dir.join("b.mkv");
        std::fs::write(&mkv_a, b"a").unwrap();
        std::fs::write(&mkv_b, b"b").unwrap();
        let sc = r#"{"color":{"primaries":"bt709","transfer":"srgb","matrix":"bt709","range":"limited","peak_nits":null},"start_ns":0,"duration_ns":2000000000,"truncated":false,"game":"Old Name","exe_name":"mygame.exe","favorite":false}"#;
        std::fs::write(mkv_a.with_extension("bloop.json"), sc).unwrap();
        std::fs::write(mkv_b.with_extension("bloop.json"), sc).unwrap();

        let (id_a, id_b) = {
            let store = state.store.lock().unwrap();
            let a = store.ingest_clip(&mkv_a).unwrap();
            let b = store.ingest_clip(&mkv_b).unwrap();
            (a.id, b.id)
        };

        let updated = state
            .set_clip_game(id_a, Some("New Name™"), true, true)
            .expect("set game with alias and batch");
        assert_eq!(updated.game.as_deref(), Some("New Name"));

        // Verify both clips updated in DB and on disk without renaming files.
        assert!(mkv_a.exists() && mkv_b.exists());
        let b_after = state.store.lock().unwrap().get_clip(id_b).unwrap().unwrap();
        assert_eq!(b_after.game.as_deref(), Some("New Name"));

        let loaded = crate::settings::load_settings(&settings_path, &dir);
        assert_eq!(
            loaded.game_aliases.get("mygame.exe").map(String::as_str),
            Some("New Name")
        );

        let sidecar_b: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(mkv_b.with_extension("bloop.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(sidecar_b.get("game").and_then(|v| v.as_str()), Some("New Name"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrate_clean_media_sidecars_moves_clip_and_screenshot_artifacts() {
        let dir = std::env::temp_dir().join(format!("bloop-app-migrate-clean-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let clips_dir = dir.join("clips");
        let shots_dir = dir.join("shots");
        let data_dir = dir.join("data");
        std::fs::create_dir_all(&clips_dir).unwrap();
        std::fs::create_dir_all(&shots_dir).unwrap();

        let settings_path = dir.join("settings.json");
        let mut cfg = AppSettings::default_for_root(clips_dir.clone());
        cfg.storage.screenshot_folder = Some(shots_dir.clone());
        cfg.storage.data_folder = Some(data_dir.clone());
        cfg.storage.clean_clip_folder = false;
        let layout_clean = {
            let mut c = cfg.clone();
            c.storage.clean_clip_folder = true;
            c.storage.resolve_layout()
        };
        layout_clean.ensure_dirs().unwrap();
        crate::settings::save_settings(&settings_path, &cfg).unwrap();

        let mkv = clips_dir.join("clip-1.mkv");
        let mkv_json = clips_dir.join("clip-1.bloop.json");
        std::fs::write(&mkv, b"fake-mkv").unwrap();
        std::fs::write(
            &mkv_json,
            r#"{"color":{"primaries":"bt709","transfer":"srgb","matrix":"bt709","range":"limited","peak_nits":null},"start_ns":0,"duration_ns":2000000000,"truncated":false}"#,
        )
        .unwrap();

        let png = shots_dir.join("shot-1.png");
        let png_json = shots_dir.join("shot-1.bloop.json");
        let hdr_png = shots_dir.join("shot-1.hdr.png");
        std::fs::write(&png, b"fake-png").unwrap();
        std::fs::write(
            &png_json,
            r#"{"width":4,"height":2,"is_hdr":true,"peak_nits":1000.0,"sdr_white_nits":203.0,"game":"Test","favorite":false}"#,
        )
        .unwrap();
        std::fs::write(&hdr_png, b"fake-hdr-master").unwrap();

        let store = LibraryStore::open(&layout_clean.db_path).unwrap();
        store.ingest_clip(&mkv).unwrap();
        store.ingest_screenshot(&png).unwrap();

        let moved = migrate_clean_media_sidecars(&layout_clean, &store);
        assert_eq!(moved, 3);

        assert!(!mkv_json.exists());
        assert!(!png_json.exists());
        assert!(!hdr_png.exists());

        let clean_mkv_json = layout_clean.sidecar_dir.as_ref().unwrap().join("clip-1.bloop.json");
        let clean_png_json = layout_clean
            .screenshot_sidecar_dir
            .as_ref()
            .unwrap()
            .join("shot-1.bloop.json");
        let clean_hdr_png = layout_clean.hdr_master_dir.as_ref().unwrap().join("shot-1.hdr.png");
        assert!(clean_mkv_json.exists());
        assert!(clean_png_json.exists());
        assert!(clean_hdr_png.exists());

        let shots = store.list_screenshots(ColorFilter::All).unwrap();
        assert_eq!(shots.len(), 1);
        assert_eq!(shots[0].hdr_master_path.as_deref(), Some(clean_hdr_png.as_path()));

        // Running migration again is a no-op.
        assert_eq!(migrate_clean_media_sidecars(&layout_clean, &store), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_clips_to_quota_bytes_protects_favorites_and_latest_and_clears_waveform() {
        let dir = std::env::temp_dir().join(format!("bloop-app-quota-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let clips_dir = dir.join("clips");
        std::fs::create_dir_all(&clips_dir).unwrap();
        let state = AppState::new_with_settings_path(clips_dir.clone(), dir.join("settings.json"))
            .expect("init state");

        let make = |name: &str, ts: i64, bytes: u64, favorite: bool| {
            let path = clips_dir.join(format!("{name}.mkv"));
            std::fs::write(&path, b"x").unwrap();
            let store = state.store.lock().unwrap();
            store
                .upsert_clip(&NewClip {
                    path,
                    title: name.to_string(),
                    created_at_s: ts,
                    start_ns: 0,
                    duration_ns: 2_000_000_000,
                    bytes,
                    is_hdr: false,
                    peak_nits: None,
                    sdr_white_nits: None,
                    truncated: false,
                    game: None,
                    exe_name: None,
                    favorite,
                })
                .unwrap()
        };

        let fav = make("fav", 10, 500, true);
        let old = make("old", 20, 400, false);
        let latest = make("latest", 30, 400, false);

        let wf_old = waveform_path(&state.cache_dir(), old.id);
        std::fs::create_dir_all(wf_old.parent().unwrap()).unwrap();
        std::fs::write(&wf_old, b"{}").unwrap();

        let trashed = std::sync::Mutex::new(Vec::<PathBuf>::new());
        let report = state
            .prune_clips_to_quota_bytes(900, Some(latest.id), |paths| {
                trashed.lock().unwrap().extend_from_slice(paths);
                Ok(())
            })
            .expect("prune succeeds");

        assert_eq!(report.pruned_count, 1);
        assert_eq!(report.freed_bytes, 400);
        assert!(trashed.lock().unwrap().contains(&old.path));
        assert!(!wf_old.exists());

        let remaining: Vec<i64> = state
            .store
            .lock()
            .unwrap()
            .list_clips(ColorFilter::All)
            .unwrap()
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert!(remaining.contains(&fav.id));
        assert!(remaining.contains(&latest.id));
        assert!(!remaining.contains(&old.id));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
