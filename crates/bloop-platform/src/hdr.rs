//! Colour math for the HDR capture path, on the CPU.
//!
//! The GPU shader in [`HdrTransform`](crate::HdrTransform) and these functions
//! must agree: the shader is a transcription of [`master_pq`], and the tests
//! here are the reference the GPU tests compare against.
//!
//! The HDR composition bloop captures is absolute scRGB: `1.0` is always
//! [`SCRGB_WHITE_NITS`], regardless of where the user put the desktop's SDR
//! white slider. The slider moves where SDR white sits *in* that scale; it must
//! never be applied again as a capture gain.

/// The scRGB reference white: `1.0` in an HDR capture is 80 nits.
pub const SCRGB_WHITE_NITS: f32 = 80.0;

/// The peak light level the PQ encoding can carry.
const PQ_MAX_NITS: f32 = 10_000.0;

/// ST.2084 constants.
const PQ_M1: f32 = 0.159_301_76;
const PQ_M2: f32 = 78.843_75;
const PQ_C1: f32 = 0.835_937_5;
const PQ_C2: f32 = 18.851_563;
const PQ_C3: f32 = 18.687_5;

/// Rec. ITU-R BT.2087: BT.709 RGB to BT.2020 RGB.
const BT709_TO_BT2020: [[f32; 3]; 3] = [
    [0.627_404, 0.329_283, 0.043_313],
    [0.069_097, 0.919_540, 0.011_362],
    [0.016_391, 0.088_013, 0.895_596],
];

/// Encode absolute linear light, in nits, as an ST.2084 (PQ) signal.
///
/// `NaN` becomes black, negatives become black, and anything above 10 000 nits
/// saturates: a poisoned sample must never reach the encoder.
pub fn pq_encode(linear_nits: f32) -> f32 {
    let normalised = sanitise(linear_nits).min(PQ_MAX_NITS) / PQ_MAX_NITS;
    let powered = normalised.powf(PQ_M1);
    ((PQ_C1 + PQ_C2 * powered) / (1.0 + PQ_C3 * powered)).powf(PQ_M2)
}

/// Convert BT.709 linear RGB to BT.2020 linear RGB.
pub fn bt709_to_bt2020(rgb: [f32; 3]) -> [f32; 3] {
    BT709_TO_BT2020.map(|row| row[0] * rgb[0] + row[1] * rgb[1] + row[2] * rgb[2])
}

/// scRGB to linear BT.709 light, in nits, clamped to what the display can show.
///
/// The peak is the display's own maximum luminance: light above it is not
/// visible on that panel, so carrying it into the master would be inventing
/// highlights the user never saw.
pub fn master_linear(scrgb: [f32; 3], peak_nits: f32) -> [f32; 3] {
    let peak = if peak_nits.is_finite() && peak_nits > 0.0 {
        peak_nits
    } else {
        PQ_MAX_NITS
    };

    scrgb.map(|component| (sanitise(component) * SCRGB_WHITE_NITS).min(peak))
}

/// The whole capture transform: scRGB to PQ-encoded BT.2020 codes in `0..=1`.
pub fn master_pq(scrgb: [f32; 3], peak_nits: f32) -> [f32; 3] {
    bt709_to_bt2020(master_linear(scrgb, peak_nits)).map(pq_encode)
}

/// Clamp a sample to a finite, non-negative value, turning `NaN` into black.
fn sanitise(value: f32) -> f32 {
    if value.is_nan() {
        0.0
    } else {
        value.max(0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pq_matches_st2084_reference_points() {
        assert!((pq_encode(80.0) - 0.485_857).abs() < 1e-4);
        assert!((pq_encode(200.0) - 0.579_133).abs() < 1e-4);
        assert!((pq_encode(1000.0) - 0.751_827).abs() < 1e-4);
        assert!(pq_encode(0.0).abs() < 1e-6);
    }

    #[test]
    fn pure_709_primaries_land_on_their_2020_coordinates() {
        let red = bt709_to_bt2020([1.0, 0.0, 0.0]);
        assert!((red[0] - 0.627_404).abs() < 1e-4);
        assert!((red[1] - 0.069_097).abs() < 1e-4);
        let blue = bt709_to_bt2020([0.0, 0.0, 1.0]);
        assert!((blue[2] - 0.895_596).abs() < 1e-4);
    }

    #[test]
    fn neutral_grey_keeps_its_luminance_through_the_matrix() {
        // Every row sums to one, so a neutral grey must stay neutral. A typo in
        // any coefficient shows up here as a colour cast.
        for level in [0.0, 0.25, 1.0] {
            for channel in bt709_to_bt2020([level; 3]) {
                assert!((channel - level).abs() < 1e-5, "{level} became {channel}");
            }
        }
    }

    #[test]
    fn sc_white_stays_at_80_nits_whatever_the_desktop_slider_says() {
        // The HDR composition is absolute: 1.0 in scRGB is always 80 nits. The
        // desktop's SDR white is already at SDRWhiteLevel/80 (2.5 for 200 nits),
        // so applying that level again would double the boost.
        let white = master_pq([1.0; 3], 1000.0);
        assert!((white[0] - 0.485_857).abs() < 1e-4);
        let sdr_at_200 = master_pq([2.5; 3], 1000.0);
        assert!((sdr_at_200[0] - 0.579_133).abs() < 1e-4);
    }

    #[test]
    fn out_of_range_and_non_finite_values_are_clamped() {
        let clean = master_linear([f32::NAN, -2.0, 1e9], 1000.0);
        assert!(clean.iter().all(|v| v.is_finite() && *v >= 0.0));
        assert_eq!(clean[0], 0.0);
        assert_eq!(clean[1], 0.0);
        assert_eq!(clean[2], 1000.0);

        // +infinity (what FP16 stores for 1e9) clamps to the peak, like any other
        // over-peak value; only NaN becomes black.
        let infinite = master_pq([f32::INFINITY; 3], 1000.0);
        assert!((infinite[0] - pq_encode(1000.0)).abs() < 1e-4);
    }
}
