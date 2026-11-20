//! Capture has to work, not just compile: this starts a real WGC session on the
//! first display and takes one frame.

use bloop_platform::{list_displays, CaptureSession};

#[test]
fn a_capture_session_delivers_a_frame_with_a_timestamp() {
    let displays = list_displays();
    let display = displays.first().expect("a display to capture");

    let session = CaptureSession::start(display.id, 2).expect("start a capture session");
    assert_eq!(session.display().id, display.id);
    assert_eq!(session.display().color, display.color);

    let frame = session.next_frame().expect("a captured frame");
    assert!(
        frame.pts_ns > 0,
        "the frame must carry the compositor's presentation time"
    );
    assert!(
        !frame.handle.raw.is_null(),
        "the frame must carry a texture"
    );
    assert_eq!(frame.handle.width, display.width);
    assert_eq!(frame.handle.height, display.height);
}
