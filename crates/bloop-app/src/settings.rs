//! Versioned settings, capture profiles, consequence help strings, and atomic persistence.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use bloop_export::{DiscordPlan, TikTokReframe, TonemapCurve, UploadCapTable};
use bloop_hotkeys::{detect_conflicts, parse_bind, Action, Bind};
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
    Advanced,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureProfile {
    pub id: String,
    pub name: String,
    pub display_id: u32,
    pub cap_fps: Option<u32>,
    pub resolution_scale: f32,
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
    pub audio_apps: Vec<String>,
    pub system_gain: f32,
    pub mic_gain: f32,
    pub preserve_stems: bool,
    pub record_preroll: bool,
}

impl Default for CaptureProfile {
    fn default() -> Self {
        Self {
            id: "default".to_string(),
            name: "Default · 45s".to_string(),
            display_id: 0,
            cap_fps: None,
            resolution_scale: 1.0,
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
            audio_apps: Vec::new(),
            system_gain: 1.0,
            mic_gain: 1.0,
            preserve_stems: false,
            record_preroll: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageSettings {
    pub clip_folder: PathBuf,
    pub screenshot_folder: Option<PathBuf>,
    pub proxy_retention_days: Option<u32>,
    pub free_space_floor_gib: u32,
}

impl Default for StorageSettings {
    fn default() -> Self {
        Self {
            clip_folder: PathBuf::from("bloop"),
            screenshot_folder: None,
            proxy_retention_days: None,
            free_space_floor_gib: 10,
        }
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
    pub default_discord_plan: DiscordPlan,
    pub upload_caps: UploadCapTable,
    pub tiktok_reframe: TikTokReframe,
    pub default_tonemap_curve: TonemapCurve,
    pub allow_while_buffering: bool,
    pub destinations: PresetDestinations,
}

impl Default for ExportSettings {
    fn default() -> Self {
        Self {
            auto_discord_on_save: false,
            default_discord_plan: DiscordPlan::Free,
            upload_caps: UploadCapTable::default(),
            tiktok_reframe: TikTokReframe::CentreCrop,
            default_tonemap_curve: TonemapCurve::Hable,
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
}

impl Default for HotkeySettings {
    fn default() -> Self {
        Self {
            save_clip: "F13".to_string(),
            toggle_recording: "F14".to_string(),
            screenshot_full: "F15".to_string(),
            screenshot_region: "F16".to_string(),
            open_library: "Ctrl+Shift+B".to_string(),
        }
    }
}

impl HotkeySettings {
    pub fn entries(&self) -> [(Action, &str); 5] {
        [
            (Action::SaveClip, self.save_clip.as_str()),
            (Action::ToggleRecording, self.toggle_recording.as_str()),
            (Action::ScreenshotFull, self.screenshot_full.as_str()),
            (Action::ScreenshotRegion, self.screenshot_region.as_str()),
            (Action::OpenLibrary, self.open_library.as_str()),
        ]
    }

    pub fn to_action_binds(&self) -> Result<Vec<(Action, Bind)>, String> {
        let mut parsed = Vec::new();
        for (action, raw) in self.entries() {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let bind = parse_bind(trimmed)
                .map_err(|err| format!("invalid hotkey for `{}` (`{trimmed}`): {err}", action.id()))?;
            parsed.push((action, bind));
        }
        Ok(parsed)
    }

    pub fn normalize_all(&mut self) -> Result<Vec<HotkeyConflictDto>, String> {
        let mut parsed = Vec::with_capacity(5);
        for (action, raw) in self.entries() {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let bind = parse_bind(trimmed)
                .map_err(|err| format!("invalid hotkey for `{}` (`{trimmed}`): {err}", action.id()))?;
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
}

impl Default for StartupSettings {
    fn default() -> Self {
        Self {
            launch_at_login: false,
            start_buffering_on_launch: false,
            start_minimized_to_tray: false,
            pause_on_battery: true,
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
        Self {
            version: SETTINGS_VERSION,
            active_profile_id: p1.id.clone(),
            profiles: vec![p1, p2],
            storage: StorageSettings {
                clip_folder,
                ..StorageSettings::default()
            },
            exports: ExportSettings::default(),
            hotkeys: HotkeySettings::default(),
            startup: StartupSettings::default(),
        }
    }

    pub fn active_profile(&self) -> &CaptureProfile {
        self.profiles
            .iter()
            .find(|p| p.id == self.active_profile_id)
            .or_else(|| self.profiles.first())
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
            profile.resolution_scale = profile.resolution_scale.clamp(0.5, 1.0);
            profile.live_preview_fps = profile.live_preview_fps.clamp(1, 10);
            profile.system_gain = profile.system_gain.clamp(0.0, 2.0);
            profile.mic_gain = profile.mic_gain.clamp(0.0, 2.0);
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
        if !self
            .profiles
            .iter()
            .any(|p| p.id == self.active_profile_id)
        {
            self.active_profile_id = self.profiles[0].id.clone();
        }
        self.storage.free_space_floor_gib = self.storage.free_space_floor_gib.clamp(0, 500);
        self.exports.upload_caps.free_bytes = self.exports.upload_caps.free_bytes.max(1024 * 1024);
        self.exports.upload_caps.nitro_basic_bytes =
            self.exports.upload_caps.nitro_basic_bytes.max(1024 * 1024);
        self.exports.upload_caps.nitro_bytes =
            self.exports.upload_caps.nitro_bytes.max(1024 * 1024);

        self.hotkeys.normalize_all()
    }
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
        tooltip: "Simple captures System + Mic. Advanced captures chosen Windows 11 app processes + Mic instead of system loopback.",
        caption: "Simple and Advanced are mutually exclusive so voice chat is never doubled into system audio.",
    },
    HelpEntryDto {
        id: "live_preview",
        label: "Live preview thumbnail",
        tooltip: "Downscales the captured frame to 480×270 on GPU a few times per second so you can verify capture and colours.",
        caption: "Off by default to avoid periodic GPU readback; turn on when checking display HDR/SDR status.",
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
            fs::create_dir_all(parent).map_err(|e| format!("failed to create settings dir: {e}"))?;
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

pub fn import_hotkeys_json(path: &Path) -> Result<(HotkeySettings, Vec<HotkeyConflictDto>), String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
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
        cfg.hotkeys.save_clip = "shift+ctrl+f9".to_string();
        cfg.exports.tiktok_reframe = TikTokReframe::BlurredBars;

        let conflicts = cfg.validate().expect("validates");
        assert!(conflicts.is_empty());
        assert_eq!(cfg.profiles[0].replay_length_s, 600);
        assert_eq!(cfg.profiles[0].keyframe_interval_s, 1);
        assert_eq!(cfg.hotkeys.save_clip, "Ctrl+Shift+F9");

        save_settings(&path, &cfg).expect("saves atomically");
        let loaded = load_settings(&path, &dir);
        assert_eq!(loaded, cfg);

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
}
