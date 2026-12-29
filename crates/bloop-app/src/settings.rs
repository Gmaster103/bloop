//! Versioned settings, capture profiles, consequence help strings, and atomic persistence.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use bloop_core::encode::EncoderLoad;
use bloop_export::{DiscordPlan, ExportAcceleration, TikTokReframe, TonemapCurve, UploadCapTable};
use bloop_hotkeys::{detect_conflicts, parse_bind, Action, Bind};
use bloop_platform::{normalize_exe_name, sanitize_game_name, LocalDateTime};
use serde::{Deserialize, Serialize};

pub const SETTINGS_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodecPreference {
    #[default]
    Auto,
    Hevc,
    Av1,
    H264,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioMixerMode {
    #[default]
    Simple,
    ExcludeApp,
    Advanced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MicControlMode {
    #[default]
    OpenMic,
    PushToTalk,
    PushToMute,
}

impl MicControlMode {
    pub fn as_str(self) -> &'static str {
        match self {
            MicControlMode::OpenMic => "open_mic",
            MicControlMode::PushToTalk => "push_to_talk",
            MicControlMode::PushToMute => "push_to_mute",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncoderLoadSetting {
    Light,
    #[default]
    Balanced,
    Quality,
}

impl EncoderLoadSetting {
    pub fn into_core(self) -> EncoderLoad {
        match self {
            EncoderLoadSetting::Light => EncoderLoad::Light,
            EncoderLoadSetting::Balanced => EncoderLoad::Balanced,
            EncoderLoadSetting::Quality => EncoderLoad::Quality,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CaptureTarget {
    Display {
        display_id: u32,
    },
    Window {
        exe_name: String,
        #[serde(default)]
        title_hint: Option<String>,
        #[serde(default)]
        hwnd: Option<isize>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureProfile {
    pub id: String,
    pub name: String,
    pub display_id: u32,
    pub capture_target: Option<CaptureTarget>,
    pub cap_fps: Option<u32>,
    pub resolution_scale: f32,
    pub encoder_load: EncoderLoadSetting,
    pub live_preview: bool,
    pub live_preview_fps: u32,
    pub health_warnings: bool,
    pub replay_length_s: u64,
    pub keyframe_interval_s: u32,
    pub bitrate_mbps: u32,
    pub codec_preference: CodecPreference,
    pub hardware_fallback: bool,
    pub audio_mode: AudioMixerMode,
    pub audio_system: bool,
    pub audio_mic: bool,
    pub system_device_id: Option<String>,
    pub mic_device_id: Option<String>,
    pub excluded_audio_app: Option<String>,
    pub audio_apps: Vec<String>,
    pub system_gain: f32,
    pub mic_gain: f32,
    pub mic_control_mode: MicControlMode,
    pub mic_high_pass: bool,
    pub mic_noise_gate_enabled: bool,
    pub mic_gate_threshold_db: f32,
    pub mic_gate_hold_ms: u32,
    pub mic_gate_release_ms: u32,
    pub preserve_stems: bool,
    pub merge_audio_tracks: bool,
    pub record_preroll: bool,
}

impl CaptureProfile {
    /// Resolve the active capture target, falling back to `display_id` for v0.4.0 profiles.
    pub fn resolved_capture_target(&self) -> CaptureTarget {
        match &self.capture_target {
            Some(target) => target.clone(),
            None => CaptureTarget::Display {
                display_id: self.display_id,
            },
        }
    }
}

impl Default for CaptureProfile {
    fn default() -> Self {
        Self {
            id: "default".to_string(),
            name: "Default · 45s".to_string(),
            display_id: 0,
            capture_target: None,
            cap_fps: None,
            resolution_scale: 1.0,
            encoder_load: EncoderLoadSetting::Balanced,
            live_preview: false,
            live_preview_fps: 4,
            health_warnings: true,
            replay_length_s: 45,
            keyframe_interval_s: 1,
            bitrate_mbps: 40,
            codec_preference: CodecPreference::Auto,
            hardware_fallback: true,
            audio_mode: AudioMixerMode::Simple,
            audio_system: true,
            audio_mic: false,
            system_device_id: None,
            mic_device_id: None,
            excluded_audio_app: None,
            audio_apps: Vec::new(),
            system_gain: 1.0,
            mic_gain: 1.0,
            mic_control_mode: MicControlMode::OpenMic,
            mic_high_pass: false,
            mic_noise_gate_enabled: false,
            mic_gate_threshold_db: -40.0,
            mic_gate_hold_ms: 180,
            mic_gate_release_ms: 150,
            preserve_stems: false,
            merge_audio_tracks: false,
            record_preroll: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageSettings {
    pub clip_folder: PathBuf,
    pub clean_clip_folder: bool,
    pub data_folder: Option<PathBuf>,
    pub screenshot_folder: Option<PathBuf>,
    pub proxy_retention_days: Option<u32>,
    pub clip_quota_gib: Option<u32>,
    pub free_space_floor_gib: u32,
    pub detect_active_app: bool,
    pub game_subfolders: bool,
}

impl Default for StorageSettings {
    fn default() -> Self {
        Self {
            clip_folder: PathBuf::from("bloop"),
            clean_clip_folder: false,
            data_folder: None,
            screenshot_folder: None,
            proxy_retention_days: None,
            clip_quota_gib: None,
            free_space_floor_gib: 10,
            detect_active_app: true,
            game_subfolders: false,
        }
    }
}

/// Default support/data root used when clean clip folder mode is enabled and
/// no custom `data_folder` is configured.
pub fn default_data_folder(clip_folder: &Path) -> PathBuf {
    default_data_folder_from(
        std::env::var_os("LOCALAPPDATA"),
        std::env::var_os("APPDATA"),
        clip_folder,
    )
}

fn default_data_folder_from(
    local: Option<OsString>,
    roaming: Option<OsString>,
    clip_folder: &Path,
) -> PathBuf {
    let base = local
        .filter(|v| !v.is_empty())
        .or_else(|| roaming.filter(|v| !v.is_empty()))
        .map(PathBuf::from);
    match base {
        Some(dir) => dir.join("bloop").join("data"),
        None => clip_folder.join(".bloop-data"),
    }
}

/// Resolved concrete directories for clips, support data, metadata sidecars,
/// screenshots, and default exports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageLayout {
    pub clean_mode: bool,
    pub game_subfolders: bool,
    pub clips_root: PathBuf,
    pub data_root: PathBuf,
    pub db_path: PathBuf,
    pub buffer_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub sidecar_dir: Option<PathBuf>,
    pub screenshot_sidecar_dir: Option<PathBuf>,
    pub hdr_master_dir: Option<PathBuf>,
    pub exports_dir: Option<PathBuf>,
    pub screenshots_root: PathBuf,
    pub custom_screenshot_dir: Option<PathBuf>,
}

impl StorageSettings {
    /// Resolve all concrete storage directories for the active mode.
    pub fn resolve_layout(&self) -> StorageLayout {
        let custom_screenshot_dir = self
            .screenshot_folder
            .as_ref()
            .filter(|p| !p.as_os_str().is_empty())
            .cloned();
        let clips_root = self.clip_folder.clone();

        if !self.clean_clip_folder {
            let screenshots_root = custom_screenshot_dir
                .clone()
                .unwrap_or_else(|| clips_root.clone());
            return StorageLayout {
                clean_mode: false,
                game_subfolders: self.game_subfolders,
                data_root: clips_root.clone(),
                db_path: clips_root.join("library.db"),
                buffer_dir: clips_root.join("buffer"),
                cache_dir: clips_root.join(".cache"),
                sidecar_dir: None,
                screenshot_sidecar_dir: None,
                hdr_master_dir: None,
                exports_dir: None,
                screenshots_root,
                custom_screenshot_dir,
                clips_root,
            };
        }

        let data_root = self
            .data_folder
            .as_ref()
            .filter(|p| !p.as_os_str().is_empty())
            .cloned()
            .unwrap_or_else(|| default_data_folder(&clips_root));
        let screenshots_root = custom_screenshot_dir
            .clone()
            .unwrap_or_else(|| data_root.join("screenshots"));

        StorageLayout {
            clean_mode: true,
            game_subfolders: self.game_subfolders,
            clips_root,
            db_path: data_root.join("library.db"),
            buffer_dir: data_root.join("buffer"),
            cache_dir: data_root.join("cache"),
            sidecar_dir: Some(data_root.join("metadata")),
            screenshot_sidecar_dir: Some(data_root.join("metadata").join("screenshots")),
            hdr_master_dir: Some(data_root.join("hdr-masters")),
            exports_dir: Some(data_root.join("exports")),
            screenshots_root,
            custom_screenshot_dir,
            data_root,
        }
    }
}

impl StorageLayout {
    pub fn clip_save_dir(&self, unix_s: i64) -> PathBuf {
        if self.clean_mode {
            self.clips_root.clone()
        } else {
            bloop_store::dated_clip_dir(&self.clips_root, unix_s)
        }
    }

    pub fn clip_save_dir_for_game(&self, unix_s: i64, game: Option<&str>) -> PathBuf {
        if !self.game_subfolders {
            return self.clip_save_dir(unix_s);
        }
        let folder = game
            .and_then(sanitize_game_name)
            .unwrap_or_else(|| "Desktop".to_string());
        bloop_store::game_clip_dir(&self.clips_root, self.clean_mode, &folder)
    }

    pub fn recording_save_dir(&self) -> PathBuf {
        self.clips_root.clone()
    }

    pub fn recording_save_dir_for_game(&self, game: Option<&str>) -> PathBuf {
        if !self.game_subfolders {
            return self.recording_save_dir();
        }
        let folder = game
            .and_then(sanitize_game_name)
            .unwrap_or_else(|| "Desktop".to_string());
        bloop_store::game_clip_dir(&self.clips_root, self.clean_mode, &folder)
    }

    pub fn screenshot_save_dir(&self, unix_s: i64) -> PathBuf {
        if let Some(dir) = &self.custom_screenshot_dir {
            dir.clone()
        } else if self.clean_mode {
            bloop_store::dated_screenshot_dir(&self.data_root, unix_s)
        } else {
            bloop_store::dated_screenshot_dir(&self.clips_root, unix_s)
        }
    }

    pub fn screenshot_save_dir_for_game(&self, unix_s: i64, game: Option<&str>) -> PathBuf {
        if !self.game_subfolders {
            return self.screenshot_save_dir(unix_s);
        }
        let folder = game
            .and_then(sanitize_game_name)
            .unwrap_or_else(|| "Desktop".to_string());
        if let Some(dir) = &self.custom_screenshot_dir {
            bloop_store::game_screenshot_dir(dir, true, &folder)
        } else if self.clean_mode {
            bloop_store::game_screenshot_dir(&self.data_root, false, &folder)
        } else {
            bloop_store::game_screenshot_dir(&self.clips_root, false, &folder)
        }
    }

    pub fn scan_screenshots_root(&self) -> PathBuf {
        self.screenshots_root.clone()
    }

    pub fn default_export_path(&self, clip_path: &Path, suffix: &str) -> PathBuf {
        let stem = clip_path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("clip");
        let clean_suffix = suffix.trim_start_matches('.');
        let file_name = format!("{stem}.{clean_suffix}.mp4");
        if let Some(exports_dir) = &self.exports_dir {
            return exports_dir.join(file_name);
        }
        match clip_path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join(file_name),
            _ => PathBuf::from(file_name),
        }
    }

    pub fn default_trimmed_path(&self, clip_path: &Path) -> PathBuf {
        if !self.clean_mode {
            return bloop_export::default_trimmed_path(clip_path);
        }
        let stem = clip_path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("clip");
        let candidate = self.clips_root.join(format!("{stem}.trim.mkv"));
        if !candidate.exists() {
            return candidate;
        }
        for n in 2..10_000 {
            let numbered = self.clips_root.join(format!("{stem}.trim-{n}.mkv"));
            if !numbered.exists() {
                return numbered;
            }
        }
        self.clips_root.join(format!("{stem}.trim-overflow.mkv"))
    }

    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        fs::create_dir_all(&self.clips_root)?;
        fs::create_dir_all(&self.data_root)?;
        if let Some(dir) = &self.sidecar_dir {
            fs::create_dir_all(dir)?;
        }
        if let Some(dir) = &self.screenshot_sidecar_dir {
            fs::create_dir_all(dir)?;
        }
        if let Some(dir) = &self.hdr_master_dir {
            fs::create_dir_all(dir)?;
        }
        if let Some(dir) = &self.custom_screenshot_dir {
            fs::create_dir_all(dir)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PresetDestinations {
    pub discord_dir: Option<PathBuf>,
    pub discord_dont_ask: bool,
    pub youtube_dir: Option<PathBuf>,
    pub youtube_dont_ask: bool,
    pub tiktok_dir: Option<PathBuf>,
    pub tiktok_dont_ask: bool,
    pub custom_dir: Option<PathBuf>,
    pub custom_dont_ask: bool,
}

impl Default for PresetDestinations {
    fn default() -> Self {
        Self {
            discord_dir: None,
            discord_dont_ask: true,
            youtube_dir: None,
            youtube_dont_ask: false,
            tiktok_dir: None,
            tiktok_dont_ask: false,
            custom_dir: None,
            custom_dont_ask: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExportSettings {
    pub auto_discord_on_save: bool,
    pub auto_copy_discord_export: bool,
    pub auto_copy_auto_discord: bool,
    pub default_discord_plan: DiscordPlan,
    pub upload_caps: UploadCapTable,
    pub tiktok_reframe: TikTokReframe,
    pub default_tonemap_curve: TonemapCurve,
    pub export_acceleration: ExportAcceleration,
    pub allow_while_buffering: bool,
    pub destinations: PresetDestinations,
}

impl Default for ExportSettings {
    fn default() -> Self {
        Self {
            auto_discord_on_save: false,
            auto_copy_discord_export: true,
            auto_copy_auto_discord: false,
            default_discord_plan: DiscordPlan::Free,
            upload_caps: UploadCapTable::default(),
            tiktok_reframe: TikTokReframe::CentreCrop,
            default_tonemap_curve: TonemapCurve::Hable,
            export_acceleration: ExportAcceleration::Auto,
            allow_while_buffering: false,
            destinations: PresetDestinations::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeySettings {
    pub save_clip: String,
    pub toggle_recording: String,
    pub screenshot_full: String,
    pub screenshot_region: String,
    pub open_library: String,
    pub mic_control: String,
}

impl Default for HotkeySettings {
    fn default() -> Self {
        Self {
            save_clip: "F13".to_string(),
            toggle_recording: "F14".to_string(),
            screenshot_full: "F15".to_string(),
            screenshot_region: "F16".to_string(),
            open_library: "Ctrl+Shift+B".to_string(),
            mic_control: String::new(),
        }
    }
}

impl HotkeySettings {
    pub fn entries(&self) -> [(Action, &str); 6] {
        [
            (Action::SaveClip, self.save_clip.as_str()),
            (Action::ToggleRecording, self.toggle_recording.as_str()),
            (Action::ScreenshotFull, self.screenshot_full.as_str()),
            (Action::ScreenshotRegion, self.screenshot_region.as_str()),
            (Action::OpenLibrary, self.open_library.as_str()),
            (Action::MicControl, self.mic_control.as_str()),
        ]
    }

    pub fn to_action_binds(&self) -> Result<Vec<(Action, Bind)>, String> {
        let mut parsed = Vec::new();
        for (action, raw) in self.entries() {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let bind = parse_bind(trimmed).map_err(|err| {
                format!("invalid hotkey for `{}` (`{trimmed}`): {err}", action.id())
            })?;
            parsed.push((action, bind));
        }
        Ok(parsed)
    }

    pub fn normalize_all(&mut self) -> Result<Vec<HotkeyConflictDto>, String> {
        let mut parsed = Vec::with_capacity(6);
        for (action, raw) in self.entries() {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let bind = parse_bind(trimmed).map_err(|err| {
                format!("invalid hotkey for `{}` (`{trimmed}`): {err}", action.id())
            })?;
            parsed.push((action, bind));
        }
        for (action, bind) in &parsed {
            let formatted = bind.format_display();
            match action {
                Action::SaveClip => self.save_clip = formatted,
                Action::ToggleRecording => self.toggle_recording = formatted,
                Action::ScreenshotFull => self.screenshot_full = formatted,
                Action::ScreenshotRegion => self.screenshot_region = formatted,
                Action::OpenLibrary => self.open_library = formatted,
                Action::MicControl => self.mic_control = formatted,
            }
        }
        let conflicts = detect_conflicts(&parsed)
            .into_iter()
            .map(|c| HotkeyConflictDto {
                bind: c.bind,
                actions: c.actions.into_iter().map(|a| a.id().to_string()).collect(),
            })
            .collect();
        Ok(conflicts)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeyConflictDto {
    pub bind: String,
    pub actions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StartupSettings {
    pub launch_at_login: bool,
    pub start_buffering_on_launch: bool,
    pub start_minimized_to_tray: bool,
    pub pause_on_battery: bool,
    pub check_updates_on_startup: bool,
}

impl Default for StartupSettings {
    fn default() -> Self {
        Self {
            launch_at_login: false,
            start_buffering_on_launch: false,
            start_minimized_to_tray: false,
            pause_on_battery: true,
            check_updates_on_startup: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureSettings {
    pub show_capture_border: bool,
    pub hide_from_capture: bool,
}

impl Default for CaptureSettings {
    fn default() -> Self {
        Self {
            show_capture_border: true,
            hide_from_capture: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SoundSettings {
    pub sound_cues_enabled: bool,
    pub sound_cues_volume: f32,
}

impl Default for SoundSettings {
    fn default() -> Self {
        Self {
            sound_cues_enabled: false,
            sound_cues_volume: 0.4,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub version: u32,
    pub active_profile_id: String,
    pub profiles: Vec<CaptureProfile>,
    pub storage: StorageSettings,
    pub exports: ExportSettings,
    pub hotkeys: HotkeySettings,
    pub startup: StartupSettings,
    pub capture: CaptureSettings,
    pub sound: SoundSettings,
    pub game_aliases: BTreeMap<String, String>,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self::default_for_root(PathBuf::from("bloop"))
    }
}

impl AppSettings {
    pub fn default_for_root(clip_folder: PathBuf) -> Self {
        let p1 = CaptureProfile::default();
        let p2 = CaptureProfile {
            id: "high-quality-2m".to_string(),
            name: "4K HDR · 2m".to_string(),
            replay_length_s: 120,
            bitrate_mbps: 60,
            ..CaptureProfile::default()
        };
        let p3 = CaptureProfile {
            id: "light-75-30s".to_string(),
            name: "Light · 75% · 30s".to_string(),
            resolution_scale: 0.75,
            cap_fps: Some(60),
            encoder_load: EncoderLoadSetting::Light,
            replay_length_s: 30,
            bitrate_mbps: 20,
            ..CaptureProfile::default()
        };
        Self {
            version: SETTINGS_VERSION,
            active_profile_id: p1.id.clone(),
            profiles: vec![p1, p2, p3],
            storage: StorageSettings {
                clip_folder,
                ..StorageSettings::default()
            },
            exports: ExportSettings::default(),
            hotkeys: HotkeySettings::default(),
            startup: StartupSettings::default(),
            capture: CaptureSettings::default(),
            sound: SoundSettings::default(),
            game_aliases: BTreeMap::new(),
        }
    }

    pub fn active_profile(&self) -> &CaptureProfile {
        self.profiles
            .iter()
            .find(|p| p.id == self.active_profile_id)
            .or_else(|| self.profiles.first())
            .expect("AppSettings always holds at least one profile")
    }

    pub fn active_profile_mut(&mut self) -> &mut CaptureProfile {
        if let Some(idx) = self
            .profiles
            .iter()
            .position(|p| p.id == self.active_profile_id)
        {
            return &mut self.profiles[idx];
        }
        self.profiles
            .first_mut()
            .expect("AppSettings always holds at least one profile")
    }

    pub fn validate(&mut self) -> Result<Vec<HotkeyConflictDto>, String> {
        self.version = SETTINGS_VERSION;
        if self.profiles.is_empty() {
            self.profiles.push(CaptureProfile::default());
        }
        for (idx, profile) in self.profiles.iter_mut().enumerate() {
            if profile.id.trim().is_empty() {
                profile.id = format!("profile-{}", idx + 1);
            }
            if profile.name.trim().is_empty() {
                profile.name = format!("Profile {}", idx + 1);
            }
            profile.replay_length_s = profile.replay_length_s.clamp(15, 600);
            profile.keyframe_interval_s = profile.keyframe_interval_s.clamp(1, 5);
            profile.bitrate_mbps = profile.bitrate_mbps.clamp(10, 120);
            profile.resolution_scale = if profile.resolution_scale.is_finite() {
                profile.resolution_scale.clamp(0.5, 1.0)
            } else {
                1.0
            };
            if let Some(target) = &mut profile.capture_target {
                match target {
                    CaptureTarget::Display { display_id } => {
                        profile.display_id = *display_id;
                    }
                    CaptureTarget::Window {
                        exe_name,
                        title_hint,
                        ..
                    } => {
                        if let Some(norm) = normalize_exe_name(exe_name) {
                            *exe_name = norm;
                        } else {
                            *exe_name = exe_name.trim().to_string();
                        }
                        *title_hint = title_hint
                            .take()
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty());
                    }
                }
            }
            profile.live_preview_fps = profile.live_preview_fps.clamp(1, 10);
            profile.system_gain = profile.system_gain.clamp(0.0, 2.0);
            profile.mic_gain = profile.mic_gain.clamp(0.0, 2.0);
            profile.mic_gate_threshold_db = if profile.mic_gate_threshold_db.is_finite() {
                profile.mic_gate_threshold_db.clamp(-70.0, -10.0)
            } else {
                -40.0
            };
            profile.mic_gate_hold_ms = profile.mic_gate_hold_ms.clamp(20, 1_000);
            profile.mic_gate_release_ms = profile.mic_gate_release_ms.clamp(20, 1_000);
            profile.system_device_id = profile
                .system_device_id
                .take()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            profile.mic_device_id = profile
                .mic_device_id
                .take()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            profile.excluded_audio_app = profile
                .excluded_audio_app
                .take()
                .and_then(|s| normalize_exe_name(&s));
            let mut deduped = Vec::new();
            for raw in profile.audio_apps.drain(..) {
                let trimmed = raw.trim().to_string();
                if !trimmed.is_empty()
                    && !deduped
                        .iter()
                        .any(|existing: &String| existing.eq_ignore_ascii_case(&trimmed))
                {
                    deduped.push(trimmed);
                }
            }
            profile.audio_apps = deduped;
        }
        if !self.profiles.iter().any(|p| p.id == self.active_profile_id) {
            self.active_profile_id = self.profiles[0].id.clone();
        }
        self.sound.sound_cues_volume = if self.sound.sound_cues_volume.is_finite() {
            self.sound.sound_cues_volume.clamp(0.0, 1.0)
        } else {
            0.4
        };
        self.storage.free_space_floor_gib = self.storage.free_space_floor_gib.clamp(0, 500);
        self.storage.clip_quota_gib = self.storage.clip_quota_gib.map(|v| v.clamp(5, 10_000));
        self.exports.upload_caps.free_bytes = self.exports.upload_caps.free_bytes.max(1024 * 1024);
        self.exports.upload_caps.nitro_basic_bytes =
            self.exports.upload_caps.nitro_basic_bytes.max(1024 * 1024);
        self.exports.upload_caps.nitro_bytes =
            self.exports.upload_caps.nitro_bytes.max(1024 * 1024);

        let mut normalized_aliases = BTreeMap::new();
        for (raw_exe, raw_game) in std::mem::take(&mut self.game_aliases) {
            if let (Some(exe), Some(game)) =
                (normalize_exe_name(&raw_exe), sanitize_game_name(&raw_game))
            {
                normalized_aliases.insert(exe, game);
            }
        }
        self.game_aliases = normalized_aliases;

        self.hotkeys.normalize_all()
    }
}

/// Build a collision-free human-readable filename stem inside `dest_dir`.
///
/// Format: `<Game> YYYY-MM-DD HH-MM-SS` when `game` is present, or
/// `<fallback_prefix>-YYYY-MM-DD HH-MM-SS` otherwise. Appends `-2`, `-3`, ...
/// if a file with that stem and extension already exists.
pub fn unique_media_stem(
    dest_dir: &Path,
    ext: &str,
    game: Option<&str>,
    fallback_prefix: &str,
    now: &LocalDateTime,
) -> String {
    let ts = now.format_filename_timestamp();
    let base = match game.and_then(sanitize_game_name) {
        Some(name) => format!("{name} {ts}"),
        None => format!("{fallback_prefix}-{ts}"),
    };
    let clean_ext = ext.trim_start_matches('.');
    if !dest_dir.join(format!("{base}.{clean_ext}")).exists() {
        return base;
    }
    for n in 2..10_000 {
        let candidate = format!("{base}-{n}");
        if !dest_dir.join(format!("{candidate}.{clean_ext}")).exists() {
            return candidate;
        }
    }
    format!("{base}-overflow")
}

#[derive(Debug, Clone, Serialize)]
pub struct HelpEntryDto {
    pub id: &'static str,
    pub label: &'static str,
    pub tooltip: &'static str,
    pub caption: &'static str,
}

/// Single source of consequence-oriented help text shared with the UI and README (§7.12).
pub const SETTINGS_HELP: &[HelpEntryDto] = &[
    HelpEntryDto {
        id: "replay_length_s",
        label: "Replay length",
        tooltip: "Sets both ring-buffer capacity and saved clip duration. Longer windows use more disk space; boundary remux keeps saves under ~1s up to 2m.",
        caption: "One setting controls buffer capacity and clip length (15s–10m); longer clips take a few seconds to remux at boundaries.",
    },
    HelpEntryDto {
        id: "keyframe_interval_s",
        label: "Keyframe interval",
        tooltip: "Shorter keyframe intervals make Fast trims land closer to where you click, at a small file-size cost.",
        caption: "Shorter keyframe interval: Fast trims land closer to your click, files get slightly larger.",
    },
    HelpEntryDto {
        id: "bitrate_mbps",
        label: "Bitrate ceiling",
        tooltip: "Maximum video bitrate for MKV masters. Higher ceilings keep fast motion crisp on 1440p/4K HDR displays.",
        caption: "Higher bitrate ceiling preserves fast-motion detail and consumes proportionally more ring-buffer disk space.",
    },
    HelpEntryDto {
        id: "tonemap_curve",
        label: "HDR → SDR tonemap",
        tooltip: "Compress HDR highlights into SDR BT.709 using the display peak luminance and desktop SDR white level.",
        caption: "Hable preserves highlight roll-off without washing out midtones on Discord and TikTok exports.",
    },
    HelpEntryDto {
        id: "preset_discord",
        label: "Discord preset",
        tooltip: "Tonemaps HDR to SDR BT.709 and fits bitrate strictly under your plan's upload cap.",
        caption: "Discord · up to 1080p · SDR BT.709 · sized strictly within your upload limit.",
    },
    HelpEntryDto {
        id: "preset_youtube",
        label: "YouTube preset",
        tooltip: "Full-resolution MP4 with 10-bit PQ HDR stream copy when valid, or high-quality SDR.",
        caption: "YouTube · source resolution · preserves HEVC HDR when valid, or exports high-quality SDR.",
    },
    HelpEntryDto {
        id: "preset_tiktok",
        label: "TikTok preset",
        tooltip: "Vertical 1080×1920 SDR BT.709 MP4 using centre-crop or blurred-bars reframing.",
        caption: "TikTok · 1080×1920 vertical · SDR BT.709 · centre-crop keeps full resolution; blurred bars preserve edges.",
    },
    HelpEntryDto {
        id: "auto_discord_on_save",
        label: "Auto-Discord on save",
        tooltip: "Automatically queue a Discord SDR MP4 copy whenever a replay clip is saved (skipped with a toast if the clip exceeds the upload cap).",
        caption: "Off by default so saving stays instant; turning this on queues an automatic Discord SDR copy after each clip save.",
    },
    HelpEntryDto {
        id: "mic_control_mode",
        label: "Mic control mode",
        tooltip: "Open Mic toggles mute on hotkey press. Push-to-Talk keeps the mic muted except while held. Push-to-Mute mutes only while held.",
        caption: "Pair with the optional Mic Mute / PTT hotkey in Settings → Hotkeys (empty by default).",
    },
    HelpEntryDto {
        id: "mic_noise_gate",
        label: "Mic noise gate & high-pass",
        tooltip: "Pure-Rust 80 Hz high-pass filter and hysteresis noise gate (zero extra dependencies, 0 ms latency). Adjust threshold while watching the live VU meter marker.",
        caption: "Closes smoothly during silence to suppress keyboard clicks and fan hum without clipping speech.",
    },
    HelpEntryDto {
        id: "clip_quota_gib",
        label: "Clip folder quota",
        tooltip: "Off by default. When set, oldest non-favorite clips move to the Windows Recycle Bin automatically after saving and on startup. Favorites ★ and screenshots are never pruned.",
        caption: "Uses the Windows Recycle Bin (recoverable) and never touches starred favorites or screenshots.",
    },
    HelpEntryDto {
        id: "allow_while_buffering",
        label: "Allow export while buffering",
        tooltip: "Exports pause behind an active GPU buffer by default so gameplay never drops frames.",
        caption: "Off by default to protect GPU encoder headroom during gameplay; turning this on runs exports concurrently.",
    },
    HelpEntryDto {
        id: "free_space_floor_gib",
        label: "Free-space floor",
        tooltip: "Stops buffering cleanly before filling your drive while keeping saved clips intact.",
        caption: "Buffering stops automatically if free disk space drops below this floor so Windows and games stay safe.",
    },
    HelpEntryDto {
        id: "launch_at_login",
        label: "Launch at Windows login",
        tooltip: "Registers bloop in HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run for your user account.",
        caption: "Starts bloop automatically when you sign in to Windows (no admin privileges required).",
    },
    HelpEntryDto {
        id: "pause_on_battery",
        label: "Pause buffering on battery",
        tooltip: "Stops the GPU capture buffer when running on battery so laptop battery life is preserved.",
        caption: "Protects battery life by stopping background capture whenever AC power is disconnected.",
    },
    HelpEntryDto {
        id: "record_preroll",
        label: "Recording pre-roll",
        tooltip: "Include the preceding replay buffer when starting a continuous recording.",
        caption: "Off by default so recordings begin cleanly where you pressed Record; turning this on keeps the replay pre-roll.",
    },
    HelpEntryDto {
        id: "audio_mode",
        label: "Audio mixer mode",
        tooltip: "System captures desktop loopback + Mic. System · Exclude 1 App captures all system audio except one Windows 11 process tree (auto hot-switches on launch/exit). Selected Apps captures only chosen app processes + Mic.",
        caption: "Modes are mutually exclusive so voice chat or excluded apps are never doubled into system audio.",
    },
    HelpEntryDto {
        id: "system_device_id",
        label: "Output device",
        tooltip: "Select which physical Windows render endpoint to capture in System mode. Unavailable in Exclude 1 App and Selected Apps modes because Windows virtual process loopback captures the system mixer.",
        caption: "Defaults to Windows default output device; falls back automatically if unplugged at capture start.",
    },
    HelpEntryDto {
        id: "mic_device_id",
        label: "Microphone device",
        tooltip: "Select which physical Windows capture endpoint to record when microphone capture is enabled.",
        caption: "Defaults to Windows default microphone; falls back automatically if unavailable at capture start.",
    },
    HelpEntryDto {
        id: "excluded_audio_app",
        label: "Excluded application",
        tooltip: "Executable name (e.g. spotify.exe) excluded from System audio via Windows 11 PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE (OS limit: 1 process tree per session).",
        caption: "If the app is not running yet, standard System loopback is used and automatically hot-switches when it launches, closes, or restarts.",
    },
    HelpEntryDto {
        id: "auto_copy_discord_export",
        label: "Auto-copy Discord exports",
        tooltip: "Automatically places completed manual Discord MP4 exports on the Windows clipboard (CF_HDROP) so you can paste directly with Ctrl+V.",
        caption: "On by default for manual Discord exports. YouTube, TikTok, and Custom exports never overwrite your clipboard automatically.",
    },
    HelpEntryDto {
        id: "auto_copy_auto_discord",
        label: "Auto-copy background Auto-Discord exports",
        tooltip: "Also copies background save-triggered Discord MP4 exports to the Windows clipboard when finished.",
        caption: "Off by default so background exports do not overwrite your clipboard mid-game.",
    },
    HelpEntryDto {
        id: "sound_cues_enabled",
        label: "Sound cues",
        tooltip: "Plays subtle synthesized chimes (no external audio files) for Save Clip, Recording Start/Stop, and Screenshot. Save Clip plays after the replay boundary is frozen, though saving a second clip seconds later under System loopback could faintly capture the previous chime.",
        caption: "Off by default. Synthesized in memory and played asynchronously off the capture and hotkey threads.",
    },
    HelpEntryDto {
        id: "sound_cues_volume",
        label: "Sound cues volume",
        tooltip: "Volume multiplier (0–100%) applied to synthesized sound cues.",
        caption: "Defaults to 40% for subtle feedback.",
    },
    HelpEntryDto {
        id: "merge_audio_tracks",
        label: "Merge audio tracks in MKV",
        tooltip: "Mixes all enabled audio sources into one track inside saved MKV clips using Default System / Mic Gain so media players play full audio without exporting to MP4.",
        caption: "Off by default to keep separate tracks for export rebalancing. When on, MKV clips contain a single unified audio track ('Mix').",
    },
    HelpEntryDto {
        id: "live_preview",
        label: "Live preview thumbnail",
        tooltip: "Downscales the captured frame to 480×270 on GPU a few times per second so you can verify capture and colours.",
        caption: "Off by default to avoid periodic GPU readback; turn on when checking display HDR/SDR status.",
    },
    HelpEntryDto {
        id: "show_capture_border",
        label: "Windows capture border",
        tooltip: "Shows the yellow border Windows draws around the display while bloop is capturing. Hiding it requires Windows 11 (or Windows 10 build 20348+).",
        caption: "On by default so you always know capture is active; turning it off hides the border from the next time buffering starts (screenshots apply it immediately).",
    },
    HelpEntryDto {
        id: "hide_from_capture",
        label: "Hide window from capture",
        tooltip: "Flags the main bloop window with WDA_EXCLUDEFROMCAPTURE so it does not appear in bloop recordings or external screen shares such as Discord.",
        caption: "Off by default so bloop remains visible in Discord streams; turn on to prevent hall-of-mirrors when using Live Preview on the same monitor. Takes effect immediately.",
    },
    HelpEntryDto {
        id: "clean_clip_folder",
        label: "Clean clip folder",
        tooltip: "Keep only .mkv clips in the Clips folder and store database, sidecar metadata, ring buffer, cache, default screenshots, and default exports in a separate Support / Data folder.",
        caption: "Off by default. Turning this on applies to new files without moving or deleting existing files.",
    },
    HelpEntryDto {
        id: "data_folder",
        label: "Support / Data folder",
        tooltip: "Folder tree holding library.db, metadata sidecars, ring buffer segments, cache, and default screenshots/exports when Clean clip folder is enabled.",
        caption: "Defaults to %LOCALAPPDATA%\\bloop\\data; choose another drive if you want buffer writes off your OS drive.",
    },
    HelpEntryDto {
        id: "detect_active_app",
        label: "Auto-detect active game or app",
        tooltip: "Inspects the topmost window on the captured monitor offline (no hooks, no network) to name files and tag clips/screenshots.",
        caption: "On by default. Turn off to save with generic timestamped filenames and no game tag.",
    },
    HelpEntryDto {
        id: "game_subfolders",
        label: "Organize in per-game subfolders",
        tooltip: "Replaces the date subfolder with the detected game name for new clips, recordings, and screenshots.",
        caption: "Off by default. Existing files are never moved when toggling this setting.",
    },
    HelpEntryDto {
        id: "export_acceleration",
        label: "Export acceleration",
        tooltip: "Auto (GPU) uses Vulkan libplacebo tonemapping and hardware H.264 encoding (with automatic CPU fallback). Discord tight-cap exports always encode on libx264 for accurate size fitting.",
        caption: "Auto (GPU) speeds up HDR→SDR exports and proxies while falling back safely to CPU whenever needed.",
    },
    HelpEntryDto {
        id: "encoder_load",
        label: "Encoder load preset",
        tooltip: "Tunes NVENC/AMF/QSV speed vs compression efficiency. Light reduces GPU encoder headroom on mid-range GPUs.",
        caption: "Balanced is recommended; choose Light for minimal GPU impact or Quality for sharper recordings.",
    },
    HelpEntryDto {
        id: "resolution_scale",
        label: "Resolution scale",
        tooltip: "Downscales captured frames on the GPU before encoding (VideoProcessor for SDR, linear scRGB shader for HDR).",
        caption: "75% or 50% reduces GPU load and buffer disk usage while keeping HDR colour accuracy intact.",
    },
    HelpEntryDto {
        id: "capture_target",
        label: "Capture target",
        tooltip: "Capture an entire monitor or a single application/game window via Windows Graphics Capture. Window mode enters zero-overhead standby when closed.",
        caption: "Window capture pauses cleanly when minimized and waits at 0% GPU/disk load until the app reopens.",
    },
    HelpEntryDto {
        id: "clean_clip_folder",
        label: "Clean media folders",
        tooltip: "Keeps only .mkv clips in the Clips folder and only SDR .png files in the Screenshots folder. Moves .bloop.json sidecars to data/metadata/ and 16-bit .hdr.png masters to data/hdr-masters/ automatically.",
        caption: "Existing clip and screenshot sidecars/HDR masters are migrated automatically when enabled.",
    },
    HelpEntryDto {
        id: "check_updates_on_startup",
        label: "Check for updates on startup",
        tooltip: "When enabled, checks GitHub Releases once shortly after launch. Off by default so bloop makes zero network requests unless you ask.",
        caption: "Off by default for strict offline privacy. You can always check manually in Settings → Startup.",
    },
];

pub fn default_settings_path(fallback_root: &Path) -> PathBuf {
    if let Some(appdata) = std::env::var_os("APPDATA") {
        return PathBuf::from(appdata).join("bloop").join("settings.json");
    }
    fallback_root.join("settings.json")
}

pub fn load_settings(path: &Path, fallback_root: &Path) -> AppSettings {
    if path.exists() {
        if let Ok(raw) = fs::read_to_string(path) {
            if let Ok(mut parsed) = serde_json::from_str::<AppSettings>(&raw) {
                let _ = parsed.validate();
                return parsed;
            }
        }
    }
    let mut defaults = AppSettings::default_for_root(fallback_root.to_path_buf());
    let _ = defaults.validate();
    defaults
}

pub fn save_settings(path: &Path, settings: &AppSettings) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create settings dir: {e}"))?;
        }
    }
    let json = serde_json::to_vec_pretty(settings)
        .map_err(|e| format!("failed to serialize settings: {e}"))?;
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("settings");
    let temp = path.with_file_name(format!("{stem}.bloop-tmp.json"));
    let write_res = (|| -> std::io::Result<()> {
        let mut f = fs::File::create(&temp)?;
        f.write_all(&json)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&temp);
        return Err(format!("failed to write settings: {err}"));
    }
    if path.exists() {
        let _ = fs::remove_file(path);
    }
    fs::rename(&temp, path).map_err(|e| format!("failed to finalize settings: {e}"))?;
    Ok(())
}

pub fn export_hotkeys_json(hotkeys: &HotkeySettings, path: &Path) -> Result<(), String> {
    let json = serde_json::to_vec_pretty(hotkeys)
        .map_err(|e| format!("failed to serialize hotkeys: {e}"))?;
    fs::write(path, json).map_err(|e| format!("failed to write {}: {e}", path.display()))
}

pub fn import_hotkeys_json(
    path: &Path,
) -> Result<(HotkeySettings, Vec<HotkeyConflictDto>), String> {
    let raw =
        fs::read_to_string(path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let mut parsed: HotkeySettings =
        serde_json::from_str(&raw).map_err(|e| format!("invalid hotkeys JSON: {e}"))?;
    let conflicts = parsed.normalize_all()?;
    Ok((parsed, conflicts))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_and_clamp_validation() {
        let dir = std::env::temp_dir().join(format!("bloop-settings-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("settings.json");

        let mut cfg = AppSettings::default_for_root(dir.join("clips"));
        cfg.profiles[0].replay_length_s = 9999; // clamped to 600
        cfg.profiles[0].keyframe_interval_s = 0; // clamped to 1
        cfg.profiles[0].merge_audio_tracks = true;
        cfg.hotkeys.save_clip = "shift+ctrl+f9".to_string();
        cfg.exports.tiktok_reframe = TikTokReframe::BlurredBars;

        let conflicts = cfg.validate().expect("validates");
        assert!(conflicts.is_empty());
        assert_eq!(cfg.profiles[0].replay_length_s, 600);
        assert_eq!(cfg.profiles[0].keyframe_interval_s, 1);
        assert!(cfg.profiles[0].merge_audio_tracks);
        assert_eq!(cfg.hotkeys.save_clip, "Ctrl+Shift+F9");

        save_settings(&path, &cfg).expect("saves atomically");
        let loaded = load_settings(&path, &dir);
        assert_eq!(loaded, cfg);

        // Legacy settings JSON without `merge_audio_tracks` defaults to `false`.
        let legacy_path = dir.join("legacy-settings.json");
        let legacy_json = r#"{"version":1,"active_profile_id":"default","profiles":[{"id":"default","name":"Default"}]}"#;
        fs::write(&legacy_path, legacy_json).expect("write legacy");
        let legacy_loaded = load_settings(&legacy_path, &dir);
        assert!(!legacy_loaded.active_profile().merge_audio_tracks);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hotkeys_detect_conflicts_and_export_import_round_trips() {
        let dir = std::env::temp_dir().join(format!("bloop-hotkeys-io-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("binds.json");

        let mut hk = HotkeySettings {
            save_clip: "ctrl+shift+f9".to_string(),
            toggle_recording: "shift+ctrl+f9".to_string(),
            screenshot_full: "f15".to_string(),
            screenshot_region: "mouse4".to_string(),
            open_library: "".to_string(),
            mic_control: "".to_string(),
        };
        let conflicts = hk.normalize_all().expect("normalizes");
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].bind, "Ctrl+Shift+F9");

        export_hotkeys_json(&hk, &file).expect("exports hotkeys");
        let (imported, import_conflicts) = import_hotkeys_json(&file).expect("imports hotkeys");
        assert_eq!(imported, hk);
        assert_eq!(import_conflicts.len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_help_entries_have_non_empty_consequence_text() {
        assert!(SETTINGS_HELP.len() >= 10);
        for entry in SETTINGS_HELP {
            assert!(!entry.id.is_empty());
            assert!(!entry.tooltip.is_empty());
            assert!(!entry.caption.is_empty());
        }
    }

    #[test]
    fn capture_border_defaults_on_and_round_trips_false() {
        let from_empty: AppSettings = serde_json::from_str("{}").expect("deserialize empty json");
        assert!(from_empty.capture.show_capture_border);
        assert!(!from_empty.capture.hide_from_capture);

        let mut cfg = AppSettings::default();
        cfg.capture.show_capture_border = false;
        cfg.capture.hide_from_capture = true;
        let json = serde_json::to_string(&cfg).expect("serialize");
        let parsed: AppSettings = serde_json::from_str(&json).expect("deserialize");
        assert!(!parsed.capture.show_capture_border);
        assert!(parsed.capture.hide_from_capture);
    }

    #[test]
    fn clean_clip_folder_defaults_off_and_resolves_separate_support_tree() {
        let from_empty: AppSettings = serde_json::from_str("{}").expect("deserialize empty json");
        assert!(!from_empty.storage.clean_clip_folder);
        assert_eq!(from_empty.storage.data_folder, None);

        let clips = PathBuf::from("D:\\Clips");
        let legacy_layout = StorageSettings {
            clip_folder: clips.clone(),
            ..StorageSettings::default()
        }
        .resolve_layout();
        assert!(!legacy_layout.clean_mode);
        assert_eq!(legacy_layout.db_path, clips.join("library.db"));
        assert_eq!(legacy_layout.buffer_dir, clips.join("buffer"));
        assert_eq!(legacy_layout.cache_dir, clips.join(".cache"));
        assert_eq!(legacy_layout.sidecar_dir, None);
        assert_eq!(legacy_layout.exports_dir, None);
        assert_eq!(
            legacy_layout.clip_save_dir(1_795_737_600),
            clips.join("clips").join("2026-11-27")
        );

        let custom_data = PathBuf::from("E:\\bloop-data");
        let clean_layout = StorageSettings {
            clip_folder: clips.clone(),
            clean_clip_folder: true,
            data_folder: Some(custom_data.clone()),
            screenshot_folder: None,
            proxy_retention_days: None,
            clip_quota_gib: None,
            free_space_floor_gib: 10,
            detect_active_app: true,
            game_subfolders: false,
        }
        .resolve_layout();
        assert!(clean_layout.clean_mode);
        assert_eq!(clean_layout.clips_root, clips);
        assert_eq!(clean_layout.data_root, custom_data);
        assert_eq!(clean_layout.db_path, custom_data.join("library.db"));
        assert_eq!(clean_layout.buffer_dir, custom_data.join("buffer"));
        assert_eq!(clean_layout.cache_dir, custom_data.join("cache"));
        assert_eq!(
            clean_layout.sidecar_dir,
            Some(custom_data.join("metadata"))
        );
        assert_eq!(
            clean_layout.exports_dir,
            Some(custom_data.join("exports"))
        );
        assert_eq!(clean_layout.clip_save_dir(1_795_737_600), clips);
        assert_eq!(
            clean_layout.screenshot_save_dir(1_795_737_600),
            custom_data.join("screenshots").join("2026-11-27")
        );
        assert_eq!(
            clean_layout.default_export_path(&clips.join("clip-1.mkv"), "discord"),
            custom_data.join("exports").join("clip-1.discord.mp4")
        );
        assert_eq!(
            default_data_folder_from(
                Some(OsString::from("C:\\Users\\test\\AppData\\Local")),
                None,
                &clips,
            ),
            PathBuf::from("C:\\Users\\test\\AppData\\Local")
                .join("bloop")
                .join("data")
        );
    }

    #[test]
    fn active_profile_mut_updates_active_profile_display_id() {
        let mut settings = AppSettings::default_for_root(PathBuf::from("clips"));
        settings.active_profile_id = "high-quality-2m".to_string();
        settings.active_profile_mut().display_id = 65537;

        assert_eq!(settings.active_profile().display_id, 65537);
        assert_eq!(settings.profiles[0].display_id, 0);
        assert_eq!(settings.profiles[1].display_id, 65537);
    }

    #[test]
    fn game_subfolders_replace_date_folder_across_standard_clean_and_custom_modes() {
        let clips = PathBuf::from("D:\\Videos\\bloop");
        let data = PathBuf::from("E:\\bloop-data");
        let custom_shots = PathBuf::from("F:\\Shots");

        let std_layout = StorageSettings {
            clip_folder: clips.clone(),
            clean_clip_folder: false,
            data_folder: None,
            screenshot_folder: None,
            proxy_retention_days: None,
            clip_quota_gib: None,
            free_space_floor_gib: 10,
            detect_active_app: true,
            game_subfolders: true,
        }
        .resolve_layout();
        assert_eq!(
            std_layout.clip_save_dir_for_game(1_795_737_600, Some("Elden Ring")),
            clips.join("clips").join("Elden Ring")
        );
        assert_eq!(
            std_layout.recording_save_dir_for_game(Some("Elden Ring")),
            clips.join("clips").join("Elden Ring")
        );
        assert_eq!(
            std_layout.screenshot_save_dir_for_game(1_795_737_600, Some("Elden Ring")),
            clips.join("screenshots").join("Elden Ring")
        );

        let clean_layout = StorageSettings {
            clip_folder: clips.clone(),
            clean_clip_folder: true,
            data_folder: Some(data.clone()),
            screenshot_folder: None,
            proxy_retention_days: None,
            clip_quota_gib: None,
            free_space_floor_gib: 10,
            detect_active_app: true,
            game_subfolders: true,
        }
        .resolve_layout();
        assert_eq!(
            clean_layout.clip_save_dir_for_game(1_795_737_600, Some("Elden Ring")),
            clips.join("Elden Ring")
        );
        assert_eq!(
            clean_layout.screenshot_save_dir_for_game(1_795_737_600, Some("Elden Ring")),
            data.join("screenshots").join("Elden Ring")
        );

        let custom_layout = StorageSettings {
            clip_folder: clips,
            clean_clip_folder: true,
            data_folder: Some(data),
            screenshot_folder: Some(custom_shots.clone()),
            proxy_retention_days: None,
            clip_quota_gib: None,
            free_space_floor_gib: 10,
            detect_active_app: true,
            game_subfolders: true,
        }
        .resolve_layout();
        assert_eq!(
            custom_layout.screenshot_save_dir_for_game(1_795_737_600, Some("Elden Ring")),
            custom_shots.join("Elden Ring")
        );
    }

    #[test]
    fn unique_media_stem_handles_collisions_and_game_aliases_normalize() {
        let dir = std::env::temp_dir().join(format!("bloop-stem-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let now = LocalDateTime {
            year: 2026,
            month: 12,
            day: 4,
            hour: 18,
            minute: 30,
            second: 12,
        };

        let first = unique_media_stem(&dir, "mkv", Some("Elden Ring™"), "clip", &now);
        assert_eq!(first, "Elden Ring 2026-12-04 18-30-12");
        fs::write(dir.join(format!("{first}.mkv")), b"a").unwrap();

        let second = unique_media_stem(&dir, "mkv", Some("Elden Ring"), "clip", &now);
        assert_eq!(second, "Elden Ring 2026-12-04 18-30-12-2");

        let fallback = unique_media_stem(&dir, "png", None, "shot", &now);
        assert_eq!(fallback, "shot-2026-12-04 18-30-12");

        let mut settings = AppSettings::default_for_root(dir.clone());
        settings
            .game_aliases
            .insert("EldenRing".to_string(), "Elden Ring: Shadow™".to_string());
        let _ = settings.validate();
        assert_eq!(
            settings.game_aliases.get("eldenring.exe").map(String::as_str),
            Some("Elden Ring Shadow")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn v040_settings_backward_compat_exclude_app_and_sound_cues() {
        // v0.3.0 JSON without any v0.4.0 fields deserializes with safe defaults.
        let v030 = r#"{
            "version": 1,
            "active_profile_id": "default",
            "profiles": [{"id": "default", "name": "Default", "audio_mode": "simple"}],
            "exports": {"auto_discord_on_save": true}
        }"#;
        let parsed: AppSettings = serde_json::from_str(v030).expect("deserialize v0.3.0 settings");
        assert!(parsed.exports.auto_copy_discord_export);
        assert!(!parsed.exports.auto_copy_auto_discord);
        assert_eq!(parsed.active_profile().audio_mode, AudioMixerMode::Simple);
        assert_eq!(parsed.active_profile().system_device_id, None);
        assert_eq!(parsed.active_profile().mic_device_id, None);
        assert_eq!(parsed.active_profile().excluded_audio_app, None);
        assert!(!parsed.sound.sound_cues_enabled);
        assert!((parsed.sound.sound_cues_volume - 0.4).abs() < 1e-6);

        // ExcludeApp mode, device ID trimming, exe canonicalization, and volume clamp.
        let mut cfg = AppSettings::default();
        cfg.profiles[0].audio_mode = AudioMixerMode::ExcludeApp;
        cfg.profiles[0].system_device_id = Some("   ".to_string());
        cfg.profiles[0].mic_device_id = Some("  {0.0.1.00000000}.{abc}  ".to_string());
        cfg.profiles[0].excluded_audio_app = Some("Spotify".to_string());
        cfg.sound.sound_cues_enabled = true;
        cfg.sound.sound_cues_volume = 3.0;
        let _ = cfg.validate();

        assert_eq!(cfg.profiles[0].audio_mode, AudioMixerMode::ExcludeApp);
        assert_eq!(cfg.profiles[0].system_device_id, None);
        assert_eq!(
            cfg.profiles[0].mic_device_id.as_deref(),
            Some("{0.0.1.00000000}.{abc}")
        );
        assert_eq!(
            cfg.profiles[0].excluded_audio_app.as_deref(),
            Some("spotify.exe")
        );
        assert!((cfg.sound.sound_cues_volume - 1.0).abs() < 1e-6);

        let json = serde_json::to_string(&cfg).expect("serialize");
        assert!(json.contains("\"exclude_app\""));
        let round_tripped: AppSettings = serde_json::from_str(&json).expect("round-trip");
        assert_eq!(round_tripped, cfg);
    }

    #[test]
    fn v050_settings_defaults_light_profile_and_backward_compat() {
        let defaults = AppSettings::default_for_root(PathBuf::from("clips"));
        let light = defaults
            .profiles
            .iter()
            .find(|p| p.id == "light-75-30s")
            .expect("built-in Light profile exists");
        assert_eq!(light.name, "Light · 75% · 30s");
        assert!((light.resolution_scale - 0.75).abs() < 1e-6);
        assert_eq!(light.cap_fps, Some(60));
        assert_eq!(light.encoder_load, EncoderLoadSetting::Light);
        assert_eq!(light.replay_length_s, 30);
        assert_eq!(light.bitrate_mbps, 20);
        assert_eq!(defaults.exports.export_acceleration, ExportAcceleration::Auto);

        // v0.4.0 JSON without capture_target, encoder_load, or export_acceleration.
        let v040 = r#"{
            "version": 1,
            "active_profile_id": "default",
            "profiles": [{"id": "default", "name": "Default", "display_id": 2}]
        }"#;
        let mut parsed: AppSettings =
            serde_json::from_str(v040).expect("deserialize v0.4.0 settings");
        let _ = parsed.validate();
        assert_eq!(
            parsed.active_profile().resolved_capture_target(),
            CaptureTarget::Display { display_id: 2 }
        );
        assert_eq!(
            parsed.active_profile().encoder_load,
            EncoderLoadSetting::Balanced
        );
        assert_eq!(parsed.exports.export_acceleration, ExportAcceleration::Auto);

        // Window target normalizes exe_name and preserves display_id sync for Display target.
        parsed.profiles[0].capture_target = Some(CaptureTarget::Display { display_id: 1 });
        let _ = parsed.validate();
        assert_eq!(parsed.profiles[0].display_id, 1);

        parsed.profiles[0].capture_target = Some(CaptureTarget::Window {
            exe_name: " MyGame ".to_string(),
            title_hint: Some("  Title  ".to_string()),
            hwnd: Some(1234),
        });
        parsed.profiles[0].resolution_scale = f32::NAN;
        let _ = parsed.validate();
        assert!((parsed.profiles[0].resolution_scale - 1.0).abs() < 1e-6);
        assert_eq!(
            parsed.profiles[0].capture_target,
            Some(CaptureTarget::Window {
                exe_name: "mygame.exe".to_string(),
                title_hint: Some("Title".to_string()),
                hwnd: Some(1234),
            })
        );
    }

    #[test]
    fn v060_clean_screenshot_dirs_and_updater_default_off() {
        let from_empty: AppSettings = serde_json::from_str("{}").expect("empty json");
        assert!(!from_empty.startup.check_updates_on_startup);

        let clips = PathBuf::from("D:\\Clips");
        let data = PathBuf::from("E:\\bloop-data");
        let layout = StorageSettings {
            clip_folder: clips,
            clean_clip_folder: true,
            data_folder: Some(data.clone()),
            ..StorageSettings::default()
        }
        .resolve_layout();
        assert_eq!(
            layout.screenshot_sidecar_dir,
            Some(data.join("metadata").join("screenshots"))
        );
        assert_eq!(layout.hdr_master_dir, Some(data.join("hdr-masters")));
    }

    #[test]
    fn v070_settings_defaults_mic_dsp_and_quota_backward_compat() {
        let mut parsed: AppSettings = serde_json::from_str("{}").expect("empty json");
        let conflicts = parsed.validate().expect("validate defaults");
        assert!(conflicts.is_empty());
        let p = &parsed.profiles[0];
        assert_eq!(p.mic_control_mode, MicControlMode::OpenMic);
        assert!(!p.mic_high_pass);
        assert!(!p.mic_noise_gate_enabled);
        assert!((p.mic_gate_threshold_db - (-40.0)).abs() < 1e-5);
        assert_eq!(p.mic_gate_hold_ms, 180);
        assert_eq!(p.mic_gate_release_ms, 150);
        assert_eq!(parsed.hotkeys.mic_control, "");
        assert_eq!(parsed.storage.clip_quota_gib, None);

        parsed.profiles[0].mic_control_mode = MicControlMode::PushToTalk;
        parsed.profiles[0].mic_gate_threshold_db = -120.0;
        parsed.profiles[0].mic_gate_hold_ms = 5_000;
        parsed.profiles[0].mic_gate_release_ms = 1;
        parsed.storage.clip_quota_gib = Some(1);
        parsed.hotkeys.mic_control = "mouse4".to_string();
        let _ = parsed.validate().expect("validate clamps");
        assert!((parsed.profiles[0].mic_gate_threshold_db - (-70.0)).abs() < 1e-5);
        assert_eq!(parsed.profiles[0].mic_gate_hold_ms, 1_000);
        assert_eq!(parsed.profiles[0].mic_gate_release_ms, 20);
        assert_eq!(parsed.storage.clip_quota_gib, Some(5));
        assert_eq!(parsed.hotkeys.mic_control, "Mouse4");
    }
}
