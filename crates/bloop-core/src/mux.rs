//! Matroska segment writer: stamps colour metadata and refuses to lie about it.
//!
//! The anti-goal is a clip that plays but looks wrong. The writer copies the
//! encoder's parameters into the stream, stamps the session's colour metadata on
//! top, and refuses a stream whose encoder already claims a *different* colour
//! space before a single byte is written. A write failure poisons the segment and
//! removes the partial file, so downstream code can never mistake it for a
//! complete one.

use std::error::Error as StdError;
use std::fmt;
use std::io;
use std::path::PathBuf;

use ffmpeg::codec::{Context, Parameters};
use ffmpeg::ffi;
use ffmpeg::format::context::Output;
use ffmpeg::Rational;
use ffmpeg::Rescale;
use ffmpeg_next as ffmpeg;

use crate::color::{ColorInfo, ColorMatrix, ColorPrimaries, ColorRange, TransferCharacteristic};

/// How long one nanosecond is, as an ffmpeg time base.
const NS_TIME_BASE: Rational = Rational(1, 1_000_000_000);

/// Configuration for one audio stem multiplexed alongside the video stream.
#[derive(Clone)]
pub struct AudioStreamConfig {
    /// Matroska stream title (e.g. `"System"`, `"Mic"`).
    pub title: String,
    /// Audio encoder parameters (codec, sample rate, channel layout, extradata).
    pub params: Parameters,
    /// Time base of packets written to this stream.
    pub time_base: Rational,
}

/// What the muxer needs besides the destination path.
#[derive(Clone)]
pub struct MuxConfig {
    /// Colour metadata to stamp on the stream and to check the encoder against.
    pub color: ColorInfo,
    /// The encoder's parameters: codec, extradata, dimensions, pixel format.
    pub params: Parameters,
    /// The time base of the packets that will be written.
    pub time_base: Rational,
    /// Audio stems muxed on streams `1..=audio.len()`.
    pub audio: Vec<AudioStreamConfig>,
}

/// One segment file being written.
pub struct SegmentWriter {
    output: Option<Output>,
    path: PathBuf,
    video_stream_index: usize,
    /// Per-stream `(input_time_base, muxer_stream_time_base)`, indexed by stream index.
    stream_time_bases: Vec<(Rational, Rational)>,
    keyframes_ns: Vec<i64>,
    poisoned: bool,
    finished: bool,
}

/// Why a segment could not be created, written, or finalized.
#[derive(Debug)]
pub enum MuxError {
    /// The configured colour space is invalid or the encoder disagrees with it.
    ColourMismatch,
    /// The destination could not be written.
    Write(io::Error),
    /// FFmpeg rejected the stream for a reason that is not an I/O failure.
    Ffmpeg(ffmpeg::Error),
}

impl fmt::Display for MuxError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MuxError::ColourMismatch => formatter
                .write_str("encoder colour metadata disagrees with the configured colour space"),
            MuxError::Write(error) => write!(formatter, "segment write failed: {error}"),
            MuxError::Ffmpeg(error) => write!(formatter, "segment muxing failed: {error}"),
        }
    }
}

impl StdError for MuxError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            MuxError::Write(error) => Some(error),
            MuxError::Ffmpeg(error) => Some(error),
            MuxError::ColourMismatch => None,
        }
    }
}

impl Clone for MuxError {
    /// The pipeline keeps the failure that stopped it and also hands it to the
    /// caller, so mux errors have to be copyable. I/O errors are rebuilt from
    /// their kind and message; nothing downstream depends on their identity.
    fn clone(&self) -> Self {
        match self {
            MuxError::ColourMismatch => MuxError::ColourMismatch,
            MuxError::Write(error) => {
                MuxError::Write(io::Error::new(error.kind(), error.to_string()))
            }
            MuxError::Ffmpeg(error) => MuxError::Ffmpeg(*error),
        }
    }
}

impl SegmentWriter {
    /// Create `path` and write its header with the configured colour metadata.
    pub fn create(path: PathBuf, cfg: MuxConfig) -> Result<Self, MuxError> {
        cfg.color.validate().map_err(|_| MuxError::ColourMismatch)?;

        let color = raw_color(&cfg.color);
        if disagrees(raw_color_of(&cfg.params), color) {
            return Err(MuxError::ColourMismatch);
        }

        ffmpeg::init().map_err(MuxError::Ffmpeg)?;

        let mut output = ffmpeg::format::output_as(&path, "matroska").map_err(MuxError::Ffmpeg)?;

        // Any failure from here leaves a file that must not survive.
        let setup = (|| -> Result<(usize, Vec<(Rational, Rational)>), MuxError> {
            let mut params = cfg.params.clone();
            stamp_color(&mut params, color);
            let context = Context::from_parameters(params).map_err(MuxError::Ffmpeg)?;

            let mut input_tbs = Vec::with_capacity(1 + cfg.audio.len());
            let video_index = {
                let mut stream = output.add_stream_with(&context).map_err(MuxError::Ffmpeg)?;
                stream.set_time_base(cfg.time_base);
                stream.index()
            };
            input_tbs.push(cfg.time_base);

            for audio in &cfg.audio {
                let audio_ctx =
                    Context::from_parameters(audio.params.clone()).map_err(MuxError::Ffmpeg)?;
                let mut stream = output
                    .add_stream_with(&audio_ctx)
                    .map_err(MuxError::Ffmpeg)?;
                stream.set_time_base(audio.time_base);
                let mut dict = ffmpeg::Dictionary::new();
                dict.set("title", &audio.title);
                stream.set_metadata(dict);
                input_tbs.push(audio.time_base);
            }

            output.write_header().map_err(MuxError::Ffmpeg)?;
            let time_bases = input_tbs
                .into_iter()
                .enumerate()
                .map(|(index, in_tb)| (in_tb, stream_time_base(&output, index)))
                .collect();
            Ok((video_index, time_bases))
        })();

        let (video_stream_index, stream_time_bases) = match setup {
            Ok(setup) => setup,
            Err(error) => {
                drop(output);
                let _ = std::fs::remove_file(&path);
                return Err(error);
            }
        };

        Ok(Self {
            output: Some(output),
            path,
            video_stream_index,
            stream_time_bases,
            keyframes_ns: Vec::new(),
            poisoned: false,
            finished: false,
        })
    }

    /// Write one encoded packet, remembering video keyframes and poisoning on failure.
    pub fn write_packet(&mut self, packet: &ffmpeg::Packet) -> Result<(), MuxError> {
        if self.poisoned {
            return Err(poisoned());
        }
        let Some(&(input_tb, output_tb)) = self.stream_time_bases.get(packet.stream()) else {
            return Err(MuxError::Ffmpeg(ffmpeg::Error::InvalidData));
        };
        let is_video_key = packet.stream() == self.video_stream_index && packet.is_key();
        if is_video_key {
            if let Some(pts) = packet.pts() {
                self.keyframes_ns.push(pts.rescale(input_tb, NS_TIME_BASE));
            }
        }

        let output = self
            .output
            .as_mut()
            .expect("the output stays open until finalize");
        // `av_interleaved_write_frame` takes the packet's timestamps in the
        // stream's time base and does not rescale them, so a packet produced on
        // the capture clock would otherwise be written a thousand times too long
        // in a Matroska file.
        let mut packet = packet.clone();
        packet.rescale_ts(input_tb, output_tb);
        let result = packet.write_interleaved(output);
        // libavformat records an I/O failure on the AVIO context, and some muxers
        // still report the packet write as a success. Flush on video keyframes
        // (~1/sec, aligned with Matroska clusters) and only check `(*pb).error` on
        // delta/audio packets so we don't force 150+ synchronous syscalls/sec.
        let io_failure = if is_video_key {
            flush_and_take_io_error(output)
        } else {
            check_io_error(output)
        };

        match result {
            Ok(()) if io_failure.is_none() => Ok(()),
            Ok(()) => {
                self.poisoned = true;
                Err(MuxError::Write(
                    io_failure.expect("the branch only runs when an I/O error was taken"),
                ))
            }
            Err(error) => {
                self.poisoned = true;
                Err(io_failure
                    .map(MuxError::Write)
                    .unwrap_or_else(|| write_or_ffmpeg(error)))
            }
        }
    }

    /// Write the trailer, close the file, and return the segment's size in bytes.
    pub fn finalize(mut self) -> Result<u64, MuxError> {
        if self.poisoned {
            self.output.take();
            let _ = std::fs::remove_file(&self.path);
            return Err(poisoned());
        }

        let mut output = self
            .output
            .take()
            .expect("the output stays open until finalize");
        let result = output.write_trailer();
        let io_failure = flush_and_take_io_error(&mut output);
        drop(output);

        if let Some(error) = io_failure {
            let _ = std::fs::remove_file(&self.path);
            return Err(MuxError::Write(error));
        }
        if let Err(error) = result {
            let _ = std::fs::remove_file(&self.path);
            return Err(write_or_ffmpeg(error));
        }

        let size = std::fs::metadata(&self.path)
            .map(|metadata| metadata.len())
            .map_err(MuxError::Write)?;
        self.finished = true;
        Ok(size)
    }

    /// Keyframe timestamps seen so far, in nanoseconds, in write order.
    pub fn keyframes_ns(&self) -> &[i64] {
        &self.keyframes_ns
    }
}

impl Drop for SegmentWriter {
    fn drop(&mut self) {
        // Close the file before removing it: Windows refuses to delete an open file.
        self.output.take();
        if !self.finished {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// The four colour fields FFmpeg stores on a codec parameter set.
pub(crate) type RawColor = (
    ffi::AVColorPrimaries,
    ffi::AVColorTransferCharacteristic,
    ffi::AVColorSpace,
    ffi::AVColorRange,
);

/// The colour fields our validated [`ColorInfo`] must produce.
pub(crate) fn raw_color(color: &ColorInfo) -> RawColor {
    let primaries = match color.primaries {
        ColorPrimaries::Bt709 => ffi::AVColorPrimaries::AVCOL_PRI_BT709,
        ColorPrimaries::Bt2020 => ffi::AVColorPrimaries::AVCOL_PRI_BT2020,
    };
    let transfer = match color.transfer {
        // SDR 709 masters are tagged BT.709, the standard video transfer.
        TransferCharacteristic::Srgb => ffi::AVColorTransferCharacteristic::AVCOL_TRC_BT709,
        TransferCharacteristic::Pq => ffi::AVColorTransferCharacteristic::AVCOL_TRC_SMPTE2084,
    };
    let space = match color.matrix {
        ColorMatrix::Bt709 => ffi::AVColorSpace::AVCOL_SPC_BT709,
        ColorMatrix::Bt2020Nc => ffi::AVColorSpace::AVCOL_SPC_BT2020_NCL,
    };
    let range = match color.range {
        ColorRange::Limited => ffi::AVColorRange::AVCOL_RANGE_MPEG,
        ColorRange::Full => ffi::AVColorRange::AVCOL_RANGE_JPEG,
    };
    (primaries, transfer, space, range)
}

/// The colour fields an encoder actually carries.
fn raw_color_of(params: &Parameters) -> RawColor {
    // SAFETY: `Params::as_ptr` is valid for the lifetime of `params`.
    let raw = unsafe { &*params.as_ptr() };
    (
        raw.color_primaries,
        raw.color_trc,
        raw.color_space,
        raw.color_range,
    )
}

/// Whether the encoder's colour fields contradict the configured ones.
///
/// A field the encoder left unspecified is not a contradiction: the writer's
/// job is to fill it in. A field the encoder did set must match, otherwise the
/// file would claim a colour space the encoder never produced.
fn disagrees(actual: RawColor, expected: RawColor) -> bool {
    contradiction(
        actual.0,
        expected.0,
        ffi::AVColorPrimaries::AVCOL_PRI_UNSPECIFIED,
    ) || contradiction(
        actual.1,
        expected.1,
        ffi::AVColorTransferCharacteristic::AVCOL_TRC_UNSPECIFIED,
    ) || contradiction(
        actual.2,
        expected.2,
        ffi::AVColorSpace::AVCOL_SPC_UNSPECIFIED,
    ) || contradiction(
        actual.3,
        expected.3,
        ffi::AVColorRange::AVCOL_RANGE_UNSPECIFIED,
    )
}

/// One colour field: set and different, or not a contradiction at all.
fn contradiction<T: PartialEq>(actual: T, expected: T, unspecified: T) -> bool {
    actual != unspecified && actual != expected
}

/// Overwrite the colour fields on a parameter set.
fn stamp_color(params: &mut Parameters, color: RawColor) {
    let (primaries, transfer, space, range) = color;
    // SAFETY: the pointer is owned by `params` and valid for writes.
    unsafe {
        let raw = params.as_mut_ptr();
        (*raw).color_primaries = primaries;
        (*raw).color_trc = transfer;
        (*raw).color_space = space;
        (*raw).color_range = range;
    }
}

/// The time base the muxer settled on for `index` after the header was written.
fn stream_time_base(output: &Output, index: usize) -> Rational {
    // SAFETY: the header has been written, so the stream array is allocated and
    // `index` came from `add_stream_with`.
    let raw = unsafe {
        let context = output.as_ptr() as *mut ffi::AVFormatContext;
        *(*context).streams.add(index)
    };
    // SAFETY: `raw` points at a live AVStream owned by the output.
    unsafe {
        let time_base = (*raw).time_base;
        Rational(time_base.num, time_base.den)
    }
}

/// Check `(*pb).error` on the muxer's AVIO context without flushing.
fn check_io_error(output: &mut Output) -> Option<io::Error> {
    // SAFETY: the output owns a live AVIO context for as long as it is open.
    unsafe {
        let raw = output.as_mut_ptr();
        let pb = (*raw).pb;
        if pb.is_null() {
            return None;
        }
        let code = (*pb).error;
        if code >= 0 {
            return None;
        }
        (*pb).error = 0;
        Some(io::Error::from_raw_os_error(-code))
    }
}

/// Flush the muxer's buffer and take the I/O error libavformat recorded, if any.
fn flush_and_take_io_error(output: &mut Output) -> Option<io::Error> {
    // SAFETY: the output owns a live AVIO context for as long as it is open.
    unsafe {
        let raw = output.as_mut_ptr();
        let pb = (*raw).pb;
        if pb.is_null() {
            return None;
        }
        ffi::avio_flush(pb);
        let code = (*pb).error;
        if code >= 0 {
            return None;
        }
        (*pb).error = 0;
        Some(io::Error::from_raw_os_error(-code))
    }
}

/// Map an FFmpeg error to an I/O failure when it carries a POSIX errno.
fn write_or_ffmpeg(error: ffmpeg::Error) -> MuxError {
    match error {
        ffmpeg::Error::Other { errno } => MuxError::Write(io::Error::from_raw_os_error(errno)),
        other => MuxError::Ffmpeg(other),
    }
}

/// The error every later call reports once a write has failed.
fn poisoned() -> MuxError {
    MuxError::Write(io::Error::new(
        io::ErrorKind::BrokenPipe,
        "segment writer is poisoned by an earlier write failure",
    ))
}
