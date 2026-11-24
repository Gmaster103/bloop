//! Windows platform layer: displays, their colour spaces, and WGC capture.
//!
//! Everything here exists so that a frame reaching the encoder carries the right
//! colour meaning: the display's colour space is read from DXGI rather than
//! guessed, and a display whose colour space cannot be read is reported as an
//! error instead of being recorded with a plausible-looking default.

pub mod capture;
pub mod device;
pub mod display;
pub mod hdr;

use std::error::Error as StdError;
use std::fmt;

pub use capture::{CaptureSession, CapturedFrame};
pub use device::{share_texture, DeviceHandle, DeviceLease};
pub use display::{color_of_display, list_displays, DisplayInfo};
pub use hdr::HdrTransform;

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
