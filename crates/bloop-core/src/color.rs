//! Colour metadata for recorded video, with validation.
//!
//! The anti-goal is a clip that plays but looks wrong. A [`ColorInfo`] describes
//! the colour primaries, transfer characteristic, matrix and range that a stream
//! is encoded with; [`ColorInfo::validate`] rejects the inconsistent
//! combinations that produce washed-out or over-saturated output.

/// Colour primaries (chromaticity of red, green and blue).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorPrimaries {
    /// BT.709 primaries, used by SDR HD video.
    Bt709,
    /// BT.2020 primaries, used by HDR video.
    Bt2020,
}

/// Transfer characteristic (how sample values map to light).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferCharacteristic {
    /// sRGB transfer, used by SDR video.
    Srgb,
    /// Perceptual Quantizer, used by HDR10 video.
    Pq,
}

/// Matrix coefficients (how RGB is converted to luma and chroma).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorMatrix {
    /// BT.709 matrix, paired with BT.709 primaries.
    Bt709,
    /// BT.2020 non-constant luminance matrix, paired with BT.2020 primaries.
    Bt2020Nc,
}

/// Quantisation range of the encoded samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorRange {
    /// Studio range (16-235 for 8-bit luma).
    Limited,
    /// Full range (0-255 for 8-bit luma).
    Full,
}

/// A complete description of a stream's colour metadata.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ColorInfo {
    /// Colour primaries.
    pub primaries: ColorPrimaries,
    /// Transfer characteristic.
    pub transfer: TransferCharacteristic,
    /// Matrix coefficients.
    pub matrix: ColorMatrix,
    /// Quantisation range.
    pub range: ColorRange,
    /// Peak luminance in nits; required for HDR, forbidden for SDR.
    pub peak_nits: Option<f32>,
}

/// A reason a [`ColorInfo`] is not a consistent set of colour metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorError {
    /// HDR transfer characteristic without a positive peak luminance.
    HdrWithoutPeak,
    /// SDR transfer characteristic carrying a peak luminance.
    PeakOnSdr,
    /// Transfer characteristic paired with primaries or matrix from the other family.
    MismatchedFamily,
}

impl ColorInfo {
    /// SDR BT.709 metadata: sRGB transfer, BT.709 matrix, limited range, no peak luminance.
    pub fn sdr_709() -> Self {
        Self {
            primaries: ColorPrimaries::Bt709,
            transfer: TransferCharacteristic::Srgb,
            matrix: ColorMatrix::Bt709,
            range: ColorRange::Limited,
            peak_nits: None,
        }
    }

    /// HDR10 metadata: PQ transfer, BT.2020 primaries and matrix, limited range,
    /// with the given peak luminance in nits.
    pub fn hdr_pq_2020(peak_nits: f32) -> Self {
        Self {
            primaries: ColorPrimaries::Bt2020,
            transfer: TransferCharacteristic::Pq,
            matrix: ColorMatrix::Bt2020Nc,
            range: ColorRange::Limited,
            peak_nits: Some(peak_nits),
        }
    }

    /// Check that this metadata is internally consistent.
    pub fn validate(&self) -> Result<(), ColorError> {
        match self.transfer {
            TransferCharacteristic::Pq => {
                if !matches!(self.peak_nits, Some(nits) if nits > 0.0) {
                    return Err(ColorError::HdrWithoutPeak);
                }
                if self.primaries != ColorPrimaries::Bt2020 || self.matrix != ColorMatrix::Bt2020Nc
                {
                    return Err(ColorError::MismatchedFamily);
                }
            }
            TransferCharacteristic::Srgb => {
                if self.peak_nits.is_some() {
                    return Err(ColorError::PeakOnSdr);
                }
            }
        }

        Ok(())
    }

    /// Whether this metadata describes an HDR stream.
    pub fn is_hdr(&self) -> bool {
        matches!(self.transfer, TransferCharacteristic::Pq)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdr_709_is_valid_and_not_hdr() {
        let info = ColorInfo::sdr_709();
        assert_eq!(info.validate(), Ok(()));
        assert!(!info.is_hdr());
    }

    #[test]
    fn hdr_pq_2020_requires_peak_luminance() {
        assert_eq!(
            ColorInfo::hdr_pq_2020(0.0).validate(),
            Err(ColorError::HdrWithoutPeak)
        );
        assert_eq!(ColorInfo::hdr_pq_2020(1000.0).validate(), Ok(()));
    }

    #[test]
    fn mixed_families_are_rejected() {
        let pq_with_709_primaries = ColorInfo {
            primaries: ColorPrimaries::Bt709,
            transfer: TransferCharacteristic::Pq,
            matrix: ColorMatrix::Bt2020Nc,
            range: ColorRange::Limited,
            peak_nits: Some(1000.0),
        };
        assert_eq!(
            pq_with_709_primaries.validate(),
            Err(ColorError::MismatchedFamily)
        );

        let pq_with_709_matrix = ColorInfo {
            primaries: ColorPrimaries::Bt2020,
            transfer: TransferCharacteristic::Pq,
            matrix: ColorMatrix::Bt709,
            range: ColorRange::Limited,
            peak_nits: Some(1000.0),
        };
        assert_eq!(
            pq_with_709_matrix.validate(),
            Err(ColorError::MismatchedFamily)
        );
    }

    #[test]
    fn sdr_with_peak_luminance_is_rejected() {
        let info = ColorInfo {
            primaries: ColorPrimaries::Bt709,
            transfer: TransferCharacteristic::Srgb,
            matrix: ColorMatrix::Bt2020Nc,
            range: ColorRange::Limited,
            peak_nits: Some(1000.0),
        };
        assert_eq!(info.validate(), Err(ColorError::PeakOnSdr));
    }
}
