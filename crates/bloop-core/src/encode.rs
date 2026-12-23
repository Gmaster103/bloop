//! Video encoders: capability probe plus the thin interface the pipeline drives.
//!
//! The probe is deliberately pessimistic. It opens each candidate encoder with
//! the pixel format and profile the session would really use and keeps the first
//! one that opens, so an HDR session can never end up in an 8-bit path: if no
//! candidate accepts a 10-bit format, [`probe_encoder`] returns `None` and the
//! caller must refuse to record rather than silently wash the colour out.
//!
//! Frames arrive as opaque GPU texture pointers. `bloop-core` never links the
//! Windows APIs, so the platform crate hands over the texture address and the
//! encoder implementation casts it to the driver type it needs.

use std::any::Any;
use std::error::Error as StdError;
use std::ffi::c_void;
use std::fmt;
use std::sync::Arc;

use ffmpeg::format::Pixel;
use ffmpeg_next as ffmpeg;

use crate::color::ColorInfo;
use crate::mux::{raw_color, MuxError};

pub mod d3d11;

pub use d3d11::D3d11Encoder;

/// Resolution the probe opens its candidates at. Any modern encoder that can do
/// 1080p 10-bit can do the same at the session's size.
const PROBE_WIDTH: u32 = 1920;
/// See [`PROBE_WIDTH`].
const PROBE_HEIGHT: u32 = 1080;
/// Bitrate the probe configures, enough that a rate controller has real work.
const PROBE_BITRATE: usize = 20_000_000;
/// One second between keyframes, matching the ring buffer's contract.
const PROBE_GOP: u32 = 30;

/// Which encoder a session will use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderKind {
    /// NVIDIA HEVC, hardware.
    HevcNvenc,
    /// AMD HEVC, hardware.
    HevcAmf,
    /// Intel HEVC, hardware.
    HevcQsv,
    /// NVIDIA AV1, hardware.
    Av1Nvenc,
    /// AMD AV1, hardware.
    Av1Amf,
    /// Intel AV1, hardware.
    Av1Qsv,
    /// NVIDIA H.264, hardware, 8-bit only.
    H264Nvenc,
    /// AMD H.264, hardware, 8-bit only.
    H264Amf,
    /// Intel H.264, hardware, 8-bit only.
    H264Qsv,
    /// Software H.264, the last resort for SDR sessions.
    H264X264Sdr,
}

/// Hardware encoder quality/latency trade-off preset mapped per vendor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EncoderLoad {
    /// Lowest GPU encoder load / fastest preset.
    Light,
    /// Balanced speed and compression quality (default).
    #[default]
    Balanced,
    /// Highest quality hardware preset.
    Quality,
}

impl EncoderKind {
    /// The lavc encoder name.
    pub fn codec_name(self) -> &'static str {
        match self {
            EncoderKind::HevcNvenc => "hevc_nvenc",
            EncoderKind::HevcAmf => "hevc_amf",
            EncoderKind::HevcQsv => "hevc_qsv",
            EncoderKind::Av1Nvenc => "av1_nvenc",
            EncoderKind::Av1Amf => "av1_amf",
            EncoderKind::Av1Qsv => "av1_qsv",
            EncoderKind::H264Nvenc => "h264_nvenc",
            EncoderKind::H264Amf => "h264_amf",
            EncoderKind::H264Qsv => "h264_qsv",
            EncoderKind::H264X264Sdr => "libx264",
        }
    }

    /// The container codec id this encoder produces.
    pub fn codec_id(self) -> ffmpeg::codec::Id {
        match self {
            EncoderKind::HevcNvenc | EncoderKind::HevcAmf | EncoderKind::HevcQsv => {
                ffmpeg::codec::Id::HEVC
            }
            EncoderKind::Av1Nvenc | EncoderKind::Av1Amf | EncoderKind::Av1Qsv => {
                ffmpeg::codec::Id::AV1
            }
            EncoderKind::H264Nvenc
            | EncoderKind::H264Amf
            | EncoderKind::H264Qsv
            | EncoderKind::H264X264Sdr => ffmpeg::codec::Id::H264,
        }
    }

    /// Whether this encoder is the 8-bit software fallback.
    pub fn is_software(self) -> bool {
        matches!(self, EncoderKind::H264X264Sdr)
    }

    /// Whether this encoder can carry ten bits per component.
    ///
    /// H.264 has no 10-bit hardware path worth relying on, and the 8-bit kinds are
    /// exactly what an HDR session must never fall back to.
    pub fn supports_hdr(self) -> bool {
        matches!(
            self,
            EncoderKind::HevcNvenc
                | EncoderKind::HevcAmf
                | EncoderKind::HevcQsv
                | EncoderKind::Av1Nvenc
                | EncoderKind::Av1Amf
                | EncoderKind::Av1Qsv
        )
    }

    /// Whether this is one of the NVIDIA encoders.
    pub fn is_nvenc(self) -> bool {
        matches!(
            self,
            EncoderKind::HevcNvenc | EncoderKind::H264Nvenc | EncoderKind::Av1Nvenc
        )
    }

    /// Whether this is one of the AMD AMF encoders.
    pub fn is_amf(self) -> bool {
        matches!(
            self,
            EncoderKind::HevcAmf | EncoderKind::Av1Amf | EncoderKind::H264Amf
        )
    }

    /// Whether this is one of the Intel QSV encoders.
    pub fn is_qsv(self) -> bool {
        matches!(
            self,
            EncoderKind::HevcQsv | EncoderKind::Av1Qsv | EncoderKind::H264Qsv
        )
    }

    /// Whether this encoder runs on the zero-copy D3D11 hardware path.
    pub fn is_d3d11_hardware(self) -> bool {
        !self.is_software()
    }
}

/// Everything an encoder needs to know before the first frame arrives.
pub struct EncoderConfig {
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Colour space the frames are in and the bitstream must be tagged with.
    pub color: ColorInfo,
    /// Target bitrate in bits per second.
    pub bitrate_bps: u64,
    /// Seconds between keyframes; the ring buffer needs one every second.
    pub keyframe_interval_s: u32,
    /// Frame rate cap, when the display refreshes faster than we encode.
    pub cap_fps: Option<u32>,
    /// Display refresh rate fallback when `cap_fps` is `None`; `0` falls back to 60.
    pub source_fps: u32,
    /// Per-vendor hardware encoder load/quality preset.
    pub load: EncoderLoad,
}

/// The GPU surface layout a frame carries into the encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuFormat {
    /// 8-bit 4:2:0, what every SDR path takes.
    Nv12,
    /// 10-bit 4:2:0, the only honest input for an HDR master.
    P010,
}

impl GpuFormat {
    /// Whether this format carries ten bits per component.
    pub fn is_10_bit(self) -> bool {
        matches!(self, GpuFormat::P010)
    }

    /// The format a colour space must be encoded from.
    pub fn for_color(color: &ColorInfo) -> Self {
        if color.is_hdr() {
            GpuFormat::P010
        } else {
            GpuFormat::Nv12
        }
    }

    /// The FFmpeg pixel format with the same layout.
    pub fn av_pixel_format(self) -> Pixel {
        match self {
            GpuFormat::Nv12 => Pixel::NV12,
            GpuFormat::P010 => Pixel::P010LE,
        }
    }
}

/// One frame on the GPU, described without naming any Windows type.
///
/// The owner keeps the texture alive: a capture frame can be handed to an
/// encoder whose work outlives the capture session's own borrow, and the
/// texture must not be recycled underneath it.
#[derive(Clone)]
pub struct FrameHandle {
    /// Opaque driver texture pointer, valid while `owner` is held.
    pub raw: *mut c_void,
    /// Opaque device the texture belongs to: an encoder must not use another.
    pub device: *mut c_void,
    /// Texture width in pixels.
    pub width: u32,
    /// Texture height in pixels.
    pub height: u32,
    /// The surface layout the texture is in.
    pub format: GpuFormat,
    /// Keeps the texture alive; `None` for a borrowed texture.
    pub owner: Option<Arc<dyn Any + Send + Sync>>,
}

impl fmt::Debug for FrameHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FrameHandle")
            .field("raw", &self.raw)
            .field("device", &self.device)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("format", &self.format)
            .finish_non_exhaustive()
    }
}

// SAFETY: the pointer is an opaque GPU resource handle; ownership and lifetime
// are agreed between the capture session and the encoder, not by Rust's aliasing
// rules on the pointee.
unsafe impl Send for FrameHandle {}

/// A frame and the moment it was presented.
#[derive(Debug, Clone)]
pub struct Frame {
    /// Presentation timestamp in nanoseconds, from the frame clock.
    pub pts_ns: i64,
    /// The GPU texture to encode.
    pub handle: FrameHandle,
}

/// What can go wrong while encoding.
#[derive(Debug)]
pub enum EncodeError {
    /// No encoder on this machine can produce the session's colour space.
    NoEncoder,
    /// This encoder implementation does not drive that hardware vendor.
    UnsupportedEncoder(EncoderKind),
    /// The colour space needs more bits than this encoder produces.
    HdrUnsupported(EncoderKind),
    /// The frame does not match the encoder's configuration.
    Frame { width: u32, height: u32 },
    /// The frame carries a different surface layout than the encoder takes.
    FrameFormat {
        /// The layout the encoder was built for.
        expected: GpuFormat,
        /// The layout the frame actually carries.
        got: GpuFormat,
    },
    /// The frame's texture belongs to a different D3D11 device.
    DeviceMismatch,
    /// Every surface in the encoder's pool is still held by an unencoded frame.
    SurfacesExhausted,
    /// libavcodec rejected a frame or produced no output.
    Ffmpeg(ffmpeg::Error),
    /// The segment writer refused an encoded packet.
    Mux(MuxError),
}

impl fmt::Display for EncodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EncodeError::NoEncoder => {
                formatter.write_str("no encoder on this machine can produce this colour space")
            }
            EncodeError::UnsupportedEncoder(kind) => write!(
                formatter,
                "the D3D11 encoder path does not drive {:?}",
                kind
            ),
            EncodeError::HdrUnsupported(kind) => {
                write!(formatter, "{:?} cannot carry HDR", kind)
            }
            EncodeError::Frame { width, height } => {
                write!(
                    formatter,
                    "frame is {width}x{height}, which the encoder cannot take"
                )
            }
            EncodeError::FrameFormat { expected, got } => write!(
                formatter,
                "frame is {got:?}, but the encoder takes {expected:?}"
            ),
            EncodeError::DeviceMismatch => {
                formatter.write_str("the frame's texture belongs to another D3D11 device")
            }
            EncodeError::SurfacesExhausted => {
                formatter.write_str("every encoder surface is still in use")
            }
            EncodeError::Ffmpeg(error) => write!(formatter, "encoder failed: {error}"),
            EncodeError::Mux(error) => write!(formatter, "segment write failed: {error}"),
        }
    }
}

impl StdError for EncodeError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            EncodeError::Ffmpeg(error) => Some(error),
            EncodeError::Mux(error) => Some(error),
            EncodeError::NoEncoder
            | EncodeError::UnsupportedEncoder(_)
            | EncodeError::HdrUnsupported(_)
            | EncodeError::Frame { .. }
            | EncodeError::FrameFormat { .. }
            | EncodeError::DeviceMismatch
            | EncodeError::SurfacesExhausted => None,
        }
    }
}

/// One owned GPU device reference, waiting for an owner that will release it.
///
/// FFmpeg's hardware device context takes ownership of the raw pointer and
/// releases it itself; everywhere else, dropping the lease releases it. The
/// pointer is opaque here because `bloop-core` never names a Windows type.
pub struct DeviceLease {
    raw: *mut c_void,
    release: unsafe extern "C" fn(*mut c_void),
}

impl DeviceLease {
    /// Wrap a pointer that owns exactly one reference.
    ///
    /// # Safety
    /// `raw` must own exactly one reference and `release` must free exactly one.
    pub unsafe fn from_raw(raw: *mut c_void, release: unsafe extern "C" fn(*mut c_void)) -> Self {
        Self { raw, release }
    }

    /// The pointer; the lease still owns it.
    pub fn as_ptr(&self) -> *mut c_void {
        self.raw
    }

    /// Give up ownership to a caller that will release it (FFmpeg's hardware
    /// device context does). Forgetting the lease without this leaks a
    /// reference.
    pub fn disarm(self) {
        std::mem::forget(self);
    }
}

impl Drop for DeviceLease {
    fn drop(&mut self) {
        // SAFETY: the lease holds exactly one owned reference.
        unsafe { (self.release)(self.raw) }
    }
}

/// A running encoder, driven one frame at a time.
/// A small set of long-lived GPU surfaces an encoder encodes from.
///
/// NVENC identifies a D3D11 texture by its pointer, registers it the first time
/// it sees it, and keeps only as many registrations alive as it has input
/// surfaces — four. Feeding it a brand-new texture every frame therefore fails
/// within two or three frames with `EncodePicture failed: invalid param`, even
/// though each texture on its own is valid. The encoder copies every frame into
/// a surface from this pool and encodes that instead, which keeps the set of
/// registered textures fixed for the whole session. The copy stays on the GPU.
///
/// The platform crate owns the pool because only it can create and copy D3D11
/// textures; this crate only needs to know when a surface is free again.
pub trait SurfacePool: Send {
    /// Copy `source` into a free surface and return it.
    ///
    /// Returns `Ok(None)` when every surface is still held by a frame that has
    /// not been encoded yet; the encoder then collects the ready packets, which
    /// release surfaces, and asks again.
    ///
    /// The returned handle must report the same device, size and layout as
    /// `source`: the encoder rejects anything else rather than encode garbage.
    fn stage(&mut self, source: &FrameHandle) -> Result<Option<FrameHandle>, EncodeError>;

    /// Give a surface from [`SurfacePool::stage`] back to the pool.
    ///
    /// The encoder calls this once the frame that used the surface has become a
    /// packet, which is the point where NVENC stops reading it.
    fn release(&mut self, surface: &FrameHandle);
}

pub trait VideoEncoder {
    /// Hand one frame to the encoder. It may not emit a packet yet.
    fn submit(&mut self, frame: &Frame) -> Result<(), EncodeError>;

    /// Deliver every packet the encoder has ready, in order.
    fn drain_into(
        &mut self,
        sink: &mut dyn FnMut(&ffmpeg::Packet) -> Result<(), MuxError>,
    ) -> Result<(), EncodeError>;

    /// The codec parameters the muxer needs, with colour metadata included.
    fn stream_params(&self) -> &ffmpeg::codec::Parameters;

    /// Make the next submitted frame an IDR.
    ///
    /// The ring buffer cuts clips at keyframes, so a save can ask for one. The
    /// default does nothing: an encoder that cannot force a keyframe is honest
    /// rather than pretending.
    fn request_keyframe(&mut self) {}

    /// Finish the frames still inside the encoder.
    ///
    /// Most encoders buffer a few frames, so without a flush the tail of a
    /// recording never becomes packets. The caller still has to call
    /// [`VideoEncoder::drain_into`] afterwards to collect them.
    fn flush(&mut self) -> Result<(), EncodeError> {
        Ok(())
    }
}

/// User preference order when choosing a hardware video encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EncoderPreference {
    /// Automatic preference: HEVC HDR -> AV1 -> H.264 fallback.
    #[default]
    Auto,
    /// Prefer HEVC hardware encoders first.
    Hevc,
    /// Prefer AV1 hardware encoder first (when available).
    Av1,
    /// Prefer H.264 encoders on SDR displays (HDR always stays 10-bit).
    H264,
}

/// The first encoder that can really produce `color`, in preference order.
///
/// `None` means this machine cannot record this colour space: the caller must
/// report that instead of falling back to 8-bit.
pub fn probe_encoder(color: &ColorInfo) -> Option<EncoderKind> {
    probe_encoder_with_preference(color, EncoderPreference::Auto)
}

/// Probe hardware/fallback encoders matching `color` while respecting `pref`.
///
/// HDR displays never accept 8-bit or software encoders regardless of `pref`.
pub fn probe_encoder_with_preference(
    color: &ColorInfo,
    pref: EncoderPreference,
) -> Option<EncoderKind> {
    // `ffmpeg::init()` is idempotent and makes the codec table available.
    ffmpeg::init().ok()?;

    candidates_for(color, pref)
        .into_iter()
        .find(|kind| can_open(*kind, color))
}

/// The candidate list for a colour space and preference order.
fn candidates_for(color: &ColorInfo, pref: EncoderPreference) -> Vec<EncoderKind> {
    // HDR never includes an 8-bit or software encoder.
    const HDR_AUTO: &[EncoderKind] = &[
        EncoderKind::HevcNvenc,
        EncoderKind::HevcAmf,
        EncoderKind::HevcQsv,
        EncoderKind::Av1Nvenc,
        EncoderKind::Av1Amf,
        EncoderKind::Av1Qsv,
    ];
    // SDR prefers the same hardware encoders, then adds 8-bit and software ones.
    const SDR_AUTO: &[EncoderKind] = &[
        EncoderKind::HevcNvenc,
        EncoderKind::HevcAmf,
        EncoderKind::HevcQsv,
        EncoderKind::Av1Nvenc,
        EncoderKind::Av1Amf,
        EncoderKind::Av1Qsv,
        EncoderKind::H264Nvenc,
        EncoderKind::H264Amf,
        EncoderKind::H264Qsv,
        EncoderKind::H264X264Sdr,
    ];

    let base = if color.is_hdr() { HDR_AUTO } else { SDR_AUTO };
    let prioritized: &[EncoderKind] = match (color.is_hdr(), pref) {
        (_, EncoderPreference::Auto) => return base.to_vec(),
        (_, EncoderPreference::Hevc) => &[
            EncoderKind::HevcNvenc,
            EncoderKind::HevcAmf,
            EncoderKind::HevcQsv,
        ],
        (_, EncoderPreference::Av1) => &[
            EncoderKind::Av1Nvenc,
            EncoderKind::Av1Amf,
            EncoderKind::Av1Qsv,
        ],
        // HDR refuses 8-bit H.264 even if preferred by the profile.
        (true, EncoderPreference::H264) => return base.to_vec(),
        (false, EncoderPreference::H264) => &[
            EncoderKind::H264Nvenc,
            EncoderKind::H264Amf,
            EncoderKind::H264Qsv,
            EncoderKind::H264X264Sdr,
        ],
    };

    let mut ordered = Vec::with_capacity(base.len());
    for kind in prioritized {
        if base.contains(kind) && !ordered.contains(kind) {
            ordered.push(*kind);
        }
    }
    for kind in base {
        if !ordered.contains(kind) {
            ordered.push(*kind);
        }
    }
    ordered
}

/// Open `kind` exactly as the session would, then throw it away.
fn can_open(kind: EncoderKind, color: &ColorInfo) -> bool {
    let Some(codec) = ffmpeg::encoder::find_by_name(kind.codec_name()) else {
        return false;
    };

    let Ok(mut video) = ffmpeg::codec::context::Context::new_with_codec(codec)
        .encoder()
        .video()
    else {
        return false;
    };

    video.set_width(PROBE_WIDTH);
    video.set_height(PROBE_HEIGHT);
    video.set_format(pixel_format(kind, color));
    video.set_gop(PROBE_GOP);
    video.set_bit_rate(PROBE_BITRATE);
    video.set_time_base(ffmpeg::Rational(1, PROBE_GOP as i32));

    // Profile and colour fields are not exposed by every ffmpeg-next builder, so
    // they are written straight onto the context, before it is opened.
    let (primaries, transfer, space, range) = raw_color(color);
    // SAFETY: `video` owns a live AVCodecContext until `open_as` consumes it.
    unsafe {
        let raw = video.as_mut_ptr();
        (*raw).profile = profile(kind, color);
        (*raw).color_primaries = primaries;
        (*raw).color_trc = transfer;
        (*raw).colorspace = space;
        (*raw).color_range = range;
    }

    video.open_as(codec).is_ok()
}

/// The pixel format the session would give this encoder.
fn pixel_format(kind: EncoderKind, color: &ColorInfo) -> Pixel {
    match (kind, color.is_hdr()) {
        // 10-bit hardware paths take P010; 8-bit paths take NV12.
        (
            EncoderKind::H264Nvenc
            | EncoderKind::H264Amf
            | EncoderKind::H264Qsv
            | EncoderKind::H264X264Sdr,
            _,
        ) => Pixel::NV12,
        (_, true) => Pixel::P010LE,
        (_, false) => Pixel::NV12,
    }
}

/// The profile this encoder must claim to reach the session's bit depth.
fn profile(kind: EncoderKind, color: &ColorInfo) -> i32 {
    use ffmpeg::ffi;

    match kind {
        EncoderKind::HevcNvenc | EncoderKind::HevcAmf | EncoderKind::HevcQsv => {
            if color.is_hdr() {
                ffi::AV_PROFILE_HEVC_MAIN_10
            } else {
                ffi::AV_PROFILE_HEVC_MAIN
            }
        }
        EncoderKind::Av1Nvenc | EncoderKind::Av1Amf | EncoderKind::Av1Qsv => {
            ffi::AV_PROFILE_AV1_MAIN
        }
        EncoderKind::H264Nvenc
        | EncoderKind::H264Amf
        | EncoderKind::H264Qsv
        | EncoderKind::H264X264Sdr => ffi::AV_PROFILE_H264_HIGH,
    }
}

#[cfg(test)]
mod tests {
    use std::ptr;

    use super::*;

    /// A frame handle says what it carries, so the encoder never has to guess
    /// the bit depth from the colour metadata alone.
    #[test]
    fn a_frame_handle_reports_the_format_it_carries() {
        let handle = FrameHandle {
            raw: ptr::null_mut(),
            device: ptr::null_mut(),
            width: 2,
            height: 2,
            format: GpuFormat::P010,
            owner: None,
        };
        assert_eq!(handle.format, GpuFormat::P010);
        assert!(handle.format.is_10_bit());
        assert_eq!(GpuFormat::for_color(&ColorInfo::sdr_709()), GpuFormat::Nv12);
        assert_eq!(
            GpuFormat::for_color(&ColorInfo::hdr_pq_2020(1000.0)),
            GpuFormat::P010
        );
    }

    /// The FFmpeg pixel format is what the encoder is configured with, so the
    /// mapping has to match the probe's choice exactly.
    #[test]
    fn the_gpu_formats_map_to_their_ffmpeg_formats() {
        assert_eq!(GpuFormat::Nv12.av_pixel_format(), Pixel::NV12);
        assert_eq!(GpuFormat::P010.av_pixel_format(), Pixel::P010LE);
    }

    #[test]
    fn encoder_preference_reorders_candidates_and_never_allows_8bit_for_hdr() {
        let hdr = ColorInfo::hdr_pq_2020(1000.0);
        let sdr = ColorInfo::sdr_709();

        let av1_hdr = candidates_for(&hdr, EncoderPreference::Av1);
        assert_eq!(av1_hdr[0], EncoderKind::Av1Nvenc);
        assert!(av1_hdr.iter().all(|k| k.supports_hdr()));

        let h264_hdr = candidates_for(&hdr, EncoderPreference::H264);
        assert!(
            h264_hdr.iter().all(|k| k.supports_hdr()),
            "HDR must never pick 8-bit or software H.264: {h264_hdr:?}"
        );

        let h264_sdr = candidates_for(&sdr, EncoderPreference::H264);
        assert_eq!(h264_sdr[0], EncoderKind::H264Nvenc);
        assert_eq!(h264_sdr[1], EncoderKind::H264Amf);
        assert_eq!(h264_sdr[2], EncoderKind::H264Qsv);
    }

    #[test]
    fn amf_and_qsv_encoders_report_hdr_and_hardware_capabilities() {
        assert_eq!(EncoderKind::Av1Amf.codec_name(), "av1_amf");
        assert_eq!(EncoderKind::Av1Qsv.codec_name(), "av1_qsv");
        assert_eq!(EncoderKind::H264Qsv.codec_name(), "h264_qsv");

        assert!(EncoderKind::Av1Amf.supports_hdr());
        assert!(EncoderKind::Av1Qsv.supports_hdr());
        assert!(!EncoderKind::H264Qsv.supports_hdr());

        assert!(EncoderKind::Av1Amf.is_d3d11_hardware());
        assert!(EncoderKind::Av1Qsv.is_d3d11_hardware());
        assert!(EncoderKind::H264Qsv.is_d3d11_hardware());
        assert!(!EncoderKind::H264X264Sdr.is_d3d11_hardware());

        assert!(EncoderKind::Av1Amf.is_amf());
        assert!(EncoderKind::Av1Qsv.is_qsv());
        assert!(EncoderKind::H264Qsv.is_qsv());

        let av1_hdr = candidates_for(&ColorInfo::hdr_pq_2020(1000.0), EncoderPreference::Av1);
        assert_eq!(
            &av1_hdr[..3],
            &[
                EncoderKind::Av1Nvenc,
                EncoderKind::Av1Amf,
                EncoderKind::Av1Qsv
            ]
        );
    }
}
