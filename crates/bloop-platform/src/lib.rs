//! Windows platform layer: displays, their colour spaces, and WGC capture.
//!
//! Everything here exists so that a frame reaching the encoder carries the right
//! colour meaning: the display's colour space is read from DXGI rather than
//! guessed, and a display whose colour space cannot be read is reported as an
//! error instead of being recorded with a plausible-looking default.

pub mod active_app;
pub mod audio_capture;
pub mod capture;
pub mod clipboard;
pub mod convert;
pub mod device;
pub mod display;
pub mod hdr;
pub mod screenshot;
pub mod sound;
pub mod source;
pub mod surface;
pub mod system;
pub mod trash;
pub mod updater;

use std::error::Error as StdError;
use std::fmt;

pub use active_app::{
    detect_active_app, local_now, normalize_exe_name, resolve_app_name, sanitize_game_name,
    DetectedApp, LocalDateTime,
};
pub use audio_capture::{
    available_audio_sources, list_audio_devices, supports_process_loopback, AudioDeviceInfo,
    AudioDevicesList, AudioMeter, AudioMeterLevels, ExcludeAppAudioSource, WasapiAudioSource,
};

pub use capture::{
    capture_border_required, is_window_alive, is_window_minimized, list_capturable_windows,
    set_capture_border_required, CaptureSession, CapturedFrame, WindowInfo,
};
pub use clipboard::{copy_files_to_clipboard, copy_image_to_clipboard};
pub use convert::{
    scaled_dimensions, ConvertedSurface, Converter, DxgiInput, PREVIEW_HEIGHT, PREVIEW_WIDTH,
};
pub use device::{share_texture, DeviceHandle, DeviceLease};
pub use display::{color_of_display, list_displays, DisplayInfo};
pub use hdr::HdrTransform;
pub use screenshot::{
    capture_one_shot_still, capture_one_shot_still_with_display, readback_still,
    warm_one_shot_capture,
};
pub use sound::{play_sound_cue, synthesize_cue_wav, SoundCue};
pub use source::CaptureSource;
pub use surface::D3d11SurfacePool;
pub use system::{
    elevate_capture_thread, find_root_process_pid, format_run_command, free_disk_bytes,
    get_launch_at_login, list_audio_app_candidates, list_running_processes, power_source,
    set_launch_at_login, AudioAppCandidate, PowerSource, RunningProcessInfo,
};
pub use trash::{format_explorer_select_raw_arg, normalize_shell_path, reveal_in_explorer, trash_files};
pub use updater::{
    compute_file_sha256, is_allowed_asset_url, is_allowed_repo_url, is_newer_version,
    launch_installer_and_detach, open_external_url, parse_semver, parse_sha256_file,
    verify_and_stage_installer, winhttp_download_to_file, winhttp_get_bytes,
    GITHUB_RELEASES_API_URL, MAX_API_BYTES, MAX_INSTALLER_BYTES, MAX_SHA256_BYTES,
};

/// Why the platform layer could not do what was asked.
#[derive(Debug)]
pub enum PlatformError {
    /// No output with that id is attached.
    NoSuchDisplay,
    /// The display exists but cannot be captured.
    CaptureUnavailable,
    /// The display's colour space is one we cannot describe honestly.
    ColourUnreadable,
    /// A shader would not compile; the message is the compiler's own.
    Shader(String),
    /// The GPU cannot perform the conversion this session needs.
    ConversionUnavailable,
    /// A frame reached the converter in a layout it does not convert.
    WrongSourceFormat,
    /// The frame's reported content size is empty or larger than the capture pool.
    ContentSize,
    /// The captured window was closed by the user or application.
    WindowClosed,
    /// Caller supplied an invalid path or empty input list.
    InvalidInput(String),
    /// Moving files to the Windows Recycle Bin failed or was aborted.
    TrashFailed(String),
    /// Windows returned an error we pass through unchanged.
    Win(windows::core::Error),
}

impl fmt::Display for PlatformError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlatformError::NoSuchDisplay => formatter.write_str("no display with that id"),
            PlatformError::CaptureUnavailable => {
                formatter.write_str("the display cannot be captured")
            }
            PlatformError::ColourUnreadable => {
                formatter.write_str("the display's colour space is not one this build can describe")
            }
            PlatformError::Shader(message) => {
                write!(formatter, "shader did not compile: {message}")
            }
            PlatformError::ConversionUnavailable => {
                formatter.write_str("this GPU cannot convert to the encoder's format")
            }
            PlatformError::WrongSourceFormat => {
                formatter.write_str("a frame reached the converter in the wrong layout")
            }
            PlatformError::ContentSize => {
                formatter.write_str("captured content size is invalid for the capture pool")
            }
            PlatformError::WindowClosed => formatter.write_str("the captured window was closed"),
            PlatformError::InvalidInput(message) => write!(formatter, "invalid input: {message}"),
            PlatformError::TrashFailed(message) => {
                write!(formatter, "recycle bin failed: {message}")
            }
            PlatformError::Win(error) => write!(formatter, "windows error: {error}"),
        }
    }
}

impl StdError for PlatformError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            PlatformError::Win(error) => Some(error),
            _ => None,
        }
    }
}

impl From<windows::core::Error> for PlatformError {
    fn from(error: windows::core::Error) -> Self {
        PlatformError::Win(error)
    }
}
