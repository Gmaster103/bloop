//! Capture health must catch the two silent failures without ever getting in
//! the way.

use bloop_core::health::{Health, HealthMonitor, SAMPLE_H, SAMPLE_LEN, SAMPLE_W};

const SEC: i64 = 1_000_000_000;

/// A non-black sample with a little texture, so every pixel differs from a
/// uniform field.
fn changing_sample(seed: u8) -> Vec<u8> {
    (0..SAMPLE_LEN)
        .map(|index| ((index as u8).wrapping_mul(3).wrapping_add(seed)).max(1))
        .collect()
}

#[test]
fn all_zero_sample_is_black() {
    assert_eq!(SAMPLE_W * SAMPLE_H * 4, SAMPLE_LEN as u32);

    let mut monitor = HealthMonitor::new(15 * SEC);
    assert_eq!(monitor.observe(0, &[0u8; SAMPLE_LEN]), Health::AllBlack);
}

#[test]
fn identical_samples_become_frozen_after_the_window() {
    let mut monitor = HealthMonitor::new(15 * SEC);
    let sample = changing_sample(0);

    assert_eq!(monitor.observe(0, &sample), Health::Ok);
    assert_eq!(monitor.observe(1 * SEC, &sample), Health::Ok);
    assert_eq!(monitor.observe(16 * SEC, &sample), Health::Frozen);
}

#[test]
fn a_changed_sample_clears_frozen() {
    let mut monitor = HealthMonitor::new(15 * SEC);
    let sample = changing_sample(0);

    let _ = monitor.observe(0, &sample);
    assert_eq!(monitor.observe(16 * SEC, &sample), Health::Frozen);

    assert_eq!(monitor.observe(17 * SEC, &changing_sample(1)), Health::Ok);
}

#[test]
fn reset_forgets_history() {
    let mut monitor = HealthMonitor::new(15 * SEC);
    let sample = changing_sample(0);

    let _ = monitor.observe(0, &sample);
    assert_eq!(monitor.observe(16 * SEC, &sample), Health::Frozen);

    monitor.reset();
    assert_eq!(monitor.observe(17 * SEC, &sample), Health::Ok);
}

#[test]
fn an_opaque_black_frame_is_still_black() {
    // WGC marks opaque desktop pixels with alpha 255, and a black screen then
    // arrives as 00 00 00 FF rather than four zero bytes.
    let mut monitor = HealthMonitor::new(15 * SEC);
    let mut sample = [0u8; SAMPLE_LEN];
    for pixel in sample.chunks_exact_mut(4) {
        pixel[3] = 255;
    }

    assert_eq!(monitor.observe(0, &sample), Health::AllBlack);
}

#[test]
fn a_sample_of_the_wrong_size_does_not_change_the_verdict() {
    let mut monitor = HealthMonitor::new(15 * SEC);
    assert_eq!(monitor.observe(0, &[0u8; 16]), Health::Ok);

    let _ = monitor.observe(1 * SEC, &changing_sample(0));
    assert_eq!(
        monitor.observe(2 * SEC, &[0u8; 3]),
        Health::Ok,
        "a malformed sample must not turn a healthy verdict into a failure"
    );
}
