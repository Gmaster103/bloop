//! bloop core types and pipeline.

pub mod audio;
pub mod clock;
pub mod color;
pub mod encode;
pub mod health;
pub mod mux;
pub mod pipeline;
pub mod ring;
pub mod save;
pub mod screenshot;

#[test]
fn ffmpeg_has_required_encoders() {
    let codecs = ffmpeg_next::codec::encoder::find_by_name("hevc_nvenc");
    assert!(codecs.is_some(), "hevc_nvenc missing from libavcodec");
    assert!(ffmpeg_next::codec::encoder::find_by_name("h264_amf").is_some());
}
