//! Smoke tests for platform WASAPI audio capture sources.

use std::time::Duration;

use bloop_core::audio::{AudioSource, AudioSourceError, StemKind};
use bloop_platform::{available_audio_sources, supports_process_loopback, WasapiAudioSource};

#[test]
fn wasapi_system_loopback_opens_or_reports_unavailable_cleanly() {
    match WasapiAudioSource::open_system() {
        Ok(mut src) => {
            assert_eq!(src.kind(), &StemKind::System);
            std::thread::sleep(Duration::from_millis(40));
            let res = src.drain_chunks();
            assert!(
                res.is_ok() || matches!(res, Err(AudioSourceError::DeviceLost)),
                "unexpected drain error: {res:?}"
            );
            // Reconnect must also either succeed cleanly or return a typed error.
            let _ = src.reconnect();
        }
        Err(AudioSourceError::Unavailable | AudioSourceError::DeviceLost) => {
            // Headless machines without an active audio render device report cleanly.
        }
    }
}

#[test]
fn available_audio_sources_and_capability_probe_do_not_panic() {
    let _win11 = supports_process_loopback();
    let sources = available_audio_sources();
    for mut src in sources {
        let _ = src.drain_chunks();
    }
}
