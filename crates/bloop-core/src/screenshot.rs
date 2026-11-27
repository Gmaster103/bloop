//! Still-frame screenshot types, crop geometry, and pixel buffer validation.

use std::error::Error as StdError;
use std::fmt;

use crate::color::{ColorError, ColorInfo};

/// Pixel layout of a captured still frame read back from the GPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StillPixelFormat {
    /// 8-bit sRGB BGRA (4 bytes per pixel: B, G, R, A).
    Bgra8Srgb,
    /// 16-bit floating-point scRGB RGBA (8 bytes per pixel: 4x little-endian f16).
    Rgba16FloatScrgb,
}

impl StillPixelFormat {
    /// Number of bytes occupied by one pixel in tightly packed rows.
    pub fn bytes_per_pixel(self) -> usize {
        match self {
            StillPixelFormat::Bgra8Srgb => 4,
            StillPixelFormat::Rgba16FloatScrgb => 8,
        }
    }
}

/// Errors validating still-frame dimensions, crops, colour metadata, or buffers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StillError {
    /// Frame dimensions must be non-zero.
    InvalidDimensions,
    /// Crop rectangle is empty or falls outside the frame bounds.
    InvalidCrop,
    /// Pixel buffer length does not match `width * height * bytes_per_pixel`.
    PixelBufferMismatch,
    /// Colour metadata failed [`ColorInfo::validate`].
    InvalidColor(ColorError),
}

impl fmt::Display for StillError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StillError::InvalidDimensions => {
                formatter.write_str("screenshot dimensions must be non-zero")
            }
            StillError::InvalidCrop => {
                formatter.write_str("screenshot region is empty or outside the display bounds")
            }
            StillError::PixelBufferMismatch => {
                formatter.write_str("screenshot pixel buffer size does not match its dimensions")
            }
            StillError::InvalidColor(err) => {
                write!(formatter, "invalid screenshot colour metadata: {err:?}")
            }
        }
    }
}

impl StdError for StillError {}

impl From<ColorError> for StillError {
    fn from(err: ColorError) -> Self {
        StillError::InvalidColor(err)
    }
}

/// Rectangular pixel region within a captured display frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CropRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl CropRect {
    /// Verify this rectangle lies strictly inside `frame_width × frame_height` and is non-empty.
    pub fn validate_against(
        self,
        frame_width: u32,
        frame_height: u32,
    ) -> Result<CropRect, StillError> {
        if self.width == 0 || self.height == 0 {
            return Err(StillError::InvalidCrop);
        }
        if self.x >= frame_width || self.y >= frame_height {
            return Err(StillError::InvalidCrop);
        }
        let right = self.x.checked_add(self.width).ok_or(StillError::InvalidCrop)?;
        let bottom = self
            .y
            .checked_add(self.height)
            .ok_or(StillError::InvalidCrop)?;
        if right > frame_width || bottom > frame_height {
            return Err(StillError::InvalidCrop);
        }
        Ok(self)
    }

    /// Clamp this rectangle to `frame_width × frame_height`, rejecting empty results.
    pub fn clamped_to(self, frame_width: u32, frame_height: u32) -> Result<CropRect, StillError> {
        if frame_width == 0 || frame_height == 0 {
            return Err(StillError::InvalidDimensions);
        }
        if self.x >= frame_width || self.y >= frame_height {
            return Err(StillError::InvalidCrop);
        }
        let max_w = frame_width - self.x;
        let max_h = frame_height - self.y;
        let width = self.width.min(max_w);
        let height = self.height.min(max_h);
        if width == 0 || height == 0 {
            return Err(StillError::InvalidCrop);
        }
        Ok(CropRect {
            x: self.x,
            y: self.y,
            width,
            height,
        })
    }
}

/// A full-display frame read back from the capture session with colour metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct CapturedStill {
    pub width: u32,
    pub height: u32,
    pub format: StillPixelFormat,
    pub color: ColorInfo,
    pub sdr_white_nits: Option<f32>,
    pub pixels: Vec<u8>,
}

impl CapturedStill {
    /// Validate dimensions, colour metadata, and tightly packed pixel buffer length.
    pub fn validate(&self) -> Result<(), StillError> {
        if self.width == 0 || self.height == 0 {
            return Err(StillError::InvalidDimensions);
        }
        self.color.validate()?;
        let expected = (self.width as usize)
            .checked_mul(self.height as usize)
            .and_then(|px| px.checked_mul(self.format.bytes_per_pixel()))
            .ok_or(StillError::InvalidDimensions)?;
        if self.pixels.len() != expected {
            return Err(StillError::PixelBufferMismatch);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crop_rect_validates_and_clamps_bounds() {
        let valid = CropRect {
            x: 10,
            y: 20,
            width: 100,
            height: 50,
        };
        assert_eq!(valid.validate_against(1920, 1080), Ok(valid));

        let zero_w = CropRect {
            x: 0,
            y: 0,
            width: 0,
            height: 10,
        };
        assert_eq!(
            zero_w.validate_against(1920, 1080),
            Err(StillError::InvalidCrop)
        );
        assert_eq!(zero_w.clamped_to(1920, 1080), Err(StillError::InvalidCrop));

        let overflow = CropRect {
            x: 1900,
            y: 1000,
            width: 100,
            height: 200,
        };
        assert_eq!(
            overflow.validate_against(1920, 1080),
            Err(StillError::InvalidCrop)
        );
        assert_eq!(
            overflow.clamped_to(1920, 1080),
            Ok(CropRect {
                x: 1900,
                y: 1000,
                width: 20,
                height: 80,
            })
        );

        let outside = CropRect {
            x: 1920,
            y: 0,
            width: 10,
            height: 10,
        };
        assert_eq!(outside.clamped_to(1920, 1080), Err(StillError::InvalidCrop));
    }

    #[test]
    fn captured_still_validates_buffer_and_color() {
        let ok_sdr = CapturedStill {
            width: 4,
            height: 2,
            format: StillPixelFormat::Bgra8Srgb,
            color: ColorInfo::sdr_709(),
            sdr_white_nits: None,
            pixels: vec![0; 4 * 2 * 4],
        };
        assert_eq!(ok_sdr.validate(), Ok(()));

        let bad_len = CapturedStill {
            pixels: vec![0; 10],
            ..ok_sdr.clone()
        };
        assert_eq!(bad_len.validate(), Err(StillError::PixelBufferMismatch));

        let bad_dims = CapturedStill {
            width: 0,
            height: 2,
            pixels: Vec::new(),
            ..ok_sdr
        };
        assert_eq!(bad_dims.validate(), Err(StillError::InvalidDimensions));
    }
}
