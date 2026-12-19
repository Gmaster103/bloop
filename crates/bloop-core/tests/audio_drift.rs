//! Audio stem encoding, 30-minute clock-drift correction, and device-loss
//! gap filling.

use bloop_core::audio::{AudioChunk, AudioStemEncoder, StemKind, MASTER_SAMPLE_RATE, NS_PER_SEC};
use ffmpeg_next as ffmpeg;

/// Simulate 30 minutes of capture where the audio device crystal runs 2000 ppm
/// fast (3.6 seconds of raw skew over 1800 s) and 2000 ppm slow, verifying that
/// drift compensation keeps encoded timestamps locked within 30 ms of video time.
#[test]
fn thirty_minute_clock_drift_stays_locked_to_video_timeline() {
    for ppm in [2000.0_f64, -2000.0_f64] {
        let mut encoder =
            AudioStemEncoder::new(StemKind::System, 1).expect("libopus encoder opens");
        encoder.start_session(0);

        let total_secs = 1_800_i64;
        let chunk_frames = 480_usize; // 10 ms nominal chunks
        let nominal_step_ns = 10_000_000_f64;
        // Real QPC duration per 480 samples when oscillator runs at (1 + ppm/1e6) * 48kHz.
        let qpc_step_ns = nominal_step_ns / (1.0 + ppm / 1_000_000.0);

        let mut last_packet_end_ns = 0_i64;
        let mut packet_count = 0_u64;
        let mut t_ns = 0.0_f64;
        let mut prev_pts: Option<i64> = None;

        let mut idx = 0_u64;
        while (t_ns as i64) < total_secs * NS_PER_SEC {
            let pts_ns = t_ns.round() as i64;
            let samples = vec![0.1_f32; chunk_frames * 2];
            encoder
                .push_chunk(&AudioChunk {
                    pts_ns,
                    samples,
                    sample_rate: MASTER_SAMPLE_RATE,
                    channels: 2,
                })
                .expect("push chunk");

            if idx.is_multiple_of(10) {
                encoder
                    .drain_into(&mut |pkt| {
                        let pts = pkt.pts().expect("audio packet has pts");
                        if let Some(prev) = prev_pts {
                            assert!(pts > prev, "non-monotonic audio pts: {pts} <= {prev}");
                        }
                        prev_pts = Some(pts);
                        last_packet_end_ns = pts + pkt.duration();
                        packet_count += 1;
                        Ok(())
                    })
                    .expect("drain packets");
            }

            t_ns += qpc_step_ns;
            idx += 1;
        }

        encoder.flush().expect("flush");
        encoder
            .drain_into(&mut |pkt| {
                let pts = pkt.pts().expect("audio packet has pts");
                last_packet_end_ns = pts + pkt.duration();
                packet_count += 1;
                Ok(())
            })
            .expect("drain tail");

        let expected_end_ns = t_ns.round() as i64;
        let drift_ms = (last_packet_end_ns - expected_end_ns).abs() / 1_000_000;
        assert!(
            packet_count >= 89_900,
            "expected ~90000 20ms packets for 30 min, got {packet_count}"
        );
        assert!(
            drift_ms <= 30,
            "30-minute drift at {ppm} ppm was {drift_ms} ms (end={last_packet_end_ns}, expected={expected_end_ns})"
        );
    }
}

/// A device-loss / silence gap must be filled with silence so post-gap audio
/// stays aligned to the video timeline rather than rushing forward.
#[test]
fn silence_gap_and_device_loss_stay_aligned() {
    let mut encoder = AudioStemEncoder::new(StemKind::Mic, 1).expect("libopus encoder opens");
    encoder.start_session(10 * NS_PER_SEC);

    // 1 second of mono mic audio at 44.1 kHz (tests rate + channel conversion too).
    let sr = 44_100_u32;
    let one_sec_mono: Vec<f32> = (0..sr)
        .map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / sr as f32).sin() * 0.25)
        .collect();
    encoder
        .push_chunk(&AudioChunk {
            pts_ns: 10 * NS_PER_SEC,
            samples: one_sec_mono.clone(),
            sample_rate: sr,
            channels: 1,
        })
        .expect("push pre-gap chunk");

    // Advance video clock across a 2-second unplugged gap (no audio chunks arrive).
    encoder
        .advance_to(13 * NS_PER_SEC)
        .expect("advance across gap emits silence");

    let mut gap_packets: Vec<ffmpeg::Packet> = Vec::new();
    encoder
        .drain_into(&mut |pkt| {
            gap_packets.push(pkt.clone());
            Ok(())
        })
        .expect("drain gap");
    assert!(
        gap_packets.len() >= 140,
        "expected ~150 packets over 3s, got {}",
        gap_packets.len()
    );

    // Reconnect at t=13s and push 1 second more.
    encoder
        .push_chunk(&AudioChunk {
            pts_ns: 13 * NS_PER_SEC,
            samples: one_sec_mono,
            sample_rate: sr,
            channels: 1,
        })
        .expect("push post-gap chunk");
    encoder.flush().expect("flush");

    let mut total_packets = gap_packets;
    encoder
        .drain_into(&mut |pkt| {
            total_packets.push(pkt.clone());
            Ok(())
        })
        .expect("drain post-gap");

    let last = total_packets.last().expect("at least one packet");
    let span_ns = last.pts().unwrap() + last.duration() - 10 * NS_PER_SEC;
    assert!(
        (3_950_000_000..=4_050_000_000).contains(&span_ns),
        "expected 4.0s total span after gap + reconnect, got {span_ns} ns"
    );
}

/// Simulates a dynamic `System` (44.1 kHz) <-> `ExcludeApp` (48 kHz) hot-swap
/// on the same stem with a short swap gap, ensuring monotonic PTS and bounded drift.
#[test]
fn exclude_app_hot_swap_maintains_continuity_and_bounded_drift() {
    let kind = StemKind::SystemExcludeApp {
        name: "spotify.exe".to_string(),
    };
    assert_eq!(kind.label(), "System");
    let mut encoder = AudioStemEncoder::new(kind, 1).expect("libopus encoder opens");
    let mut mixer = bloop_core::audio::AudioMixEncoder::new(
        vec![
            (
                StemKind::SystemExcludeApp {
                    name: "spotify.exe".to_string(),
                },
                1.0,
            ),
            (StemKind::Mic, 0.8),
        ],
        1,
    )
    .expect("mix encoder opens");

    encoder.start_session(0);
    mixer.start_session(0);

    // Phase A: 1.0s System Loopback at 44.1 kHz.
    let sr_a = 44_100_u32;
    let sys_a = AudioChunk {
        pts_ns: 0,
        samples: vec![0.15_f32; sr_a as usize * 2],
        sample_rate: sr_a,
        channels: 2,
    };
    encoder.push_chunk(&sys_a).expect("push phase A");
    mixer.push_chunk_deferred(0, &sys_a);

    // Phase B: 50ms swap gap, then 1.0s ExcludeApp Process Loopback at 48 kHz.
    let swap_b_ns = 1_050_000_000_i64;
    let sys_b = AudioChunk {
        pts_ns: swap_b_ns,
        samples: vec![0.2_f32; MASTER_SAMPLE_RATE as usize * 2],
        sample_rate: MASTER_SAMPLE_RATE,
        channels: 2,
    };
    encoder.advance_to(swap_b_ns).expect("advance to swap B");
    encoder.push_chunk(&sys_b).expect("push phase B");
    mixer.push_chunk_deferred(0, &sys_b);

    // Phase C: 60ms swap gap (app closed), back to 44.1 kHz System Loopback for 1.0s.
    let swap_c_ns = 2_110_000_000_i64;
    let sys_c = AudioChunk {
        pts_ns: swap_c_ns,
        samples: vec![0.1_f32; sr_a as usize * 2],
        sample_rate: sr_a,
        channels: 2,
    };
    encoder.advance_to(swap_c_ns).expect("advance to swap C");
    encoder.push_chunk(&sys_c).expect("push phase C");
    mixer.push_chunk_deferred(0, &sys_c);

    // Continuous mic stream across the whole 3.11s window.
    let mic_frames = (MASTER_SAMPLE_RATE as f64 * 3.11) as usize;
    mixer.push_chunk_deferred(
        1,
        &AudioChunk {
            pts_ns: 0,
            samples: vec![0.05_f32; mic_frames * 2],
            sample_rate: MASTER_SAMPLE_RATE,
            channels: 2,
        },
    );

    encoder.flush().expect("flush encoder");
    mixer.advance_to(Some(3_110_000_000)).expect("advance mixer");
    mixer.flush().expect("flush mixer");

    for (label, packets) in [
        (
            "stem",
            {
                let mut out = Vec::new();
                encoder
                    .drain_into(&mut |pkt| {
                        out.push(pkt.clone());
                        Ok(())
                    })
                    .expect("drain stem");
                out
            },
        ),
        (
            "mix",
            {
                let mut out = Vec::new();
                mixer
                    .drain_into(&mut |pkt| {
                        out.push(pkt.clone());
                        Ok(())
                    })
                    .expect("drain mix");
                out
            },
        ),
    ] {
        assert!(!packets.is_empty(), "{label} emitted packets");
        let mut prev_pts: Option<i64> = None;
        for pkt in &packets {
            let pts = pkt.pts().expect("pts present");
            if let Some(prev) = prev_pts {
                assert!(pts > prev, "{label} non-monotonic pts: {pts} <= {prev}");
            }
            prev_pts = Some(pts);
        }
        let end_ns = packets.last().unwrap().pts().unwrap() + packets.last().unwrap().duration();
        let drift_ms = (end_ns - 3_110_000_000).abs() / 1_000_000;
        assert!(
            drift_ms <= 60,
            "{label} drift after System<->ExcludeApp hot-swap was {drift_ms} ms (end={end_ns})"
        );
    }
}
