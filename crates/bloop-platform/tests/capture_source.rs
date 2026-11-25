//! End-to-end platform source check: WGC capture through GPU conversion into
//! P010 (HDR) or NV12 (SDR) frames with a live health sample.

use std::time::{Duration, Instant};

use bloop_core::encode::GpuFormat;
use bloop_core::health::{SAMPLE_H, SAMPLE_W};
use bloop_core::pipeline::FrameSource;
use bloop_platform::CaptureSource;

#[test]
fn a_second_of_capture_produces_frames_in_the_display_format() {
    let source = CaptureSource::start(0, Some(30)).expect("capture starts");
    let expected = if source.display_color().is_hdr() {
        GpuFormat::P010
    } else {
        GpuFormat::Nv12
    };
    let mut frames = 0;
    let deadline = Instant::now() + Duration::from_secs(3);
    while frames < 10 && Instant::now() < deadline {
        match source.next_frame().expect("capture is healthy") {
            Some(frame) => {
                assert_eq!(frame.handle.format, expected);
                assert_eq!(frame.handle.width, source.display_size().0);
                assert_eq!(frame.handle.height, source.display_size().1);
                assert!(frame.handle.owner.is_some(), "the frame owns its texture");
                frames += 1;
            }
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    }
    assert!(frames >= 10, "only {frames} frames arrived");

    let sample = source
        .health_sample()
        .expect("a live desktop yields a sample");
    assert_eq!(sample.len(), SAMPLE_W as usize * SAMPLE_H as usize * 4);
    assert!(
        sample.iter().any(|byte| *byte != 0),
        "a live desktop is not black"
    );
}
