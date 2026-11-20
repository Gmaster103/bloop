//! The probe is the last line of defence for colour accuracy: an HDR session
//! must never quietly end up in an 8-bit SDR encoder.

use bloop_core::color::ColorInfo;
use bloop_core::encode::{probe_encoder, EncoderKind};

/// An HDR session needs a 10-bit encoder, or the recording must not start.
#[test]
fn hdr_never_falls_back_to_eight_bit() {
    let kind = probe_encoder(&ColorInfo::hdr_pq_2020(1000.0))
        .expect("this machine has no 10-bit hardware encoder; HDR capture cannot run here");
    assert_ne!(
        kind,
        EncoderKind::H264X264Sdr,
        "an HDR session must never use the 8-bit software encoder"
    );
}

/// Every machine can still record SDR, at worst with the software encoder.
#[test]
fn sdr_may_fall_back() {
    assert!(
        probe_encoder(&ColorInfo::sdr_709()).is_some(),
        "no usable SDR encoder at all"
    );
}

/// Probing twice gives the same answer, so a rebuild cannot silently downgrade.
#[test]
fn probe_is_deterministic() {
    let color = ColorInfo::hdr_pq_2020(1000.0);
    assert_eq!(probe_encoder(&color), probe_encoder(&color));
}
