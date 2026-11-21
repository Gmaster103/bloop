//! Clip save: turn the ring's segments into one clip.
//!
//! The anti-goal is a clip that starts mid-GOP, lies about its colour, or mixes
//! two colour spaces. [`save_clip`] plans the window keyframe-first, refuses a
//! mixed-colour window, stream-copies the packets in range, and writes a sidecar
//! so the metadata survives next to the file.
//!
//! The design's "hardlink the interior" step cannot be honoured for a single
//! Matroska file: a hardlink shares an inode, it does not concatenate two files.
//! The interior is therefore stream-copied, which keeps the frames bit-identical
//! and costs a disk read and write rather than a re-encode.

use std::error::Error as StdError;
use std::fmt;
use std::fs;
use std::io;
use std::path::PathBuf;

use ffmpeg::format::context::Input;
use ffmpeg::media;
use ffmpeg::Rational;
use ffmpeg::Rescale;
use ffmpeg_next as ffmpeg;

use crate::color::ColorInfo;
use crate::mux::{MuxConfig, MuxError, SegmentWriter};
use crate::ring::{ClipPlan, RingIndex, Segment};

/// The time base every packet handed to a [`SegmentWriter`] carries.
const NS_TIME_BASE: Rational = Rational(1, 1_000_000_000);

/// A segment file stores timestamps in milliseconds, so a keyframe recorded in
/// nanoseconds may land up to one millisecond away from where the file puts it.
/// A frame lasts several milliseconds even at 360 Hz, so this tolerance can only
/// ever match the intended packet.
const SEEK_TOLERANCE_NS: i64 = 1_000_000;

/// What to save and where.
#[derive(Debug, Clone)]
pub struct SaveRequest {
    /// History the clip should cover; the ring truncates if it has less.
    pub replay_ns: i64,
    /// Directory the clip and its sidecar are written into.
    pub dest_dir: PathBuf,
    /// File name without the extension.
    pub filename_stem: String,
}

/// A clip that was written to disk.
#[derive(Debug, Clone, PartialEq)]
pub struct SavedClip {
    /// The clip file.
    pub path: PathBuf,
    /// Capture timestamp of the clip's first frame.
    pub start_ns: i64,
    /// Planned duration: `end_ns - start_ns`, in nanoseconds.
    pub duration_ns: i64,
    /// Colour space the clip was encoded in.
    pub color: ColorInfo,
    /// Whether the ring held less history than the request asked for.
    pub truncated: bool,
    /// Size of the clip file in bytes.
    pub bytes: u64,
}

/// Why a save could not produce a clip. No empty or partial file survives an
/// error.
#[derive(Debug)]
pub enum SaveError {
    /// The ring holds no sealed segment, so there is nothing to save.
    NothingBuffered,
    /// The window would mix colour spaces; no clip is written.
    MixedColour,
    /// The planned start is not a keyframe, so the clip could not decode.
    NoKeyframe,
    /// The destination could not be prepared or written.
    Io(io::Error),
    /// A segment could not be read or the clip could not be muxed.
    Remux(MuxError),
}

impl fmt::Display for SaveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SaveError::NothingBuffered => formatter.write_str("nothing is buffered to save"),
            SaveError::MixedColour => {
                formatter.write_str("the requested window mixes SDR and HDR segments")
            }
            SaveError::NoKeyframe => {
                formatter.write_str("the requested window does not start on a keyframe")
            }
            SaveError::Io(error) => write!(formatter, "writing the clip failed: {error}"),
            SaveError::Remux(error) => write!(formatter, "remuxing the clip failed: {error}"),
        }
    }
}

impl StdError for SaveError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            SaveError::Io(error) => Some(error),
            SaveError::Remux(error) => Some(error),
            SaveError::NothingBuffered | SaveError::MixedColour | SaveError::NoKeyframe => None,
        }
    }
}

impl From<io::Error> for SaveError {
    fn from(error: io::Error) -> Self {
        SaveError::Io(error)
    }
}

impl Clone for SaveError {
    /// The pipeline keeps the failure that stopped a recording and also hands
    /// it to the caller, so save errors have to be copyable. An I/O error is
    /// rebuilt from its kind and message, like [`crate::pipeline::PipelineError`].
    fn clone(&self) -> Self {
        match self {
            SaveError::NothingBuffered => SaveError::NothingBuffered,
            SaveError::MixedColour => SaveError::MixedColour,
            SaveError::NoKeyframe => SaveError::NoKeyframe,
            SaveError::Io(error) => SaveError::Io(io::Error::new(error.kind(), error.to_string())),
            SaveError::Remux(error) => SaveError::Remux(error.clone()),
        }
    }
}

/// Save the newest `req.replay_ns` of history into `req.dest_dir`.
pub fn save_clip(
    ring: &RingIndex,
    newest_ns: i64,
    req: &SaveRequest,
) -> Result<SavedClip, SaveError> {
    let plan = ring
        .plan_window(newest_ns, req.replay_ns)
        .ok_or(SaveError::NothingBuffered)?;
    check_color(&plan)?;

    // The first packet must be a keyframe of the head segment; a clip that
    // starts on a delta frame decodes into garbage.
    if !plan.head.keyframes_ns.contains(&plan.start_ns) {
        return Err(SaveError::NoKeyframe);
    }

    fs::create_dir_all(&req.dest_dir)?;
    let path = req.dest_dir.join(format!("{}.mkv", req.filename_stem));

    ffmpeg::init().map_err(|error| SaveError::Remux(MuxError::Ffmpeg(error)))?;

    // The head segment supplies the stream parameters for the clip, so its
    // extradata and pixel format are exactly what every packet was built for.
    let params = segment_params(&plan.head.path)?;
    let mut writer = SegmentWriter::create(
        path.clone(),
        MuxConfig {
            color: plan.head.color,
            params,
            time_base: NS_TIME_BASE,
        },
    )
    .map_err(SaveError::Remux)?;

    // The clip's own timeline starts at zero, whatever the capture clock said.
    let mut timeline = Timeline::default();
    for part in plan_parts(&plan) {
        let lo_ns = plan.start_ns.max(part.start_ns);
        let hi_ns = plan.end_ns.min(part.end_ns);
        copy_segment(part, lo_ns, hi_ns, &mut writer, &mut timeline)?;
    }

    let bytes = writer.finalize().map_err(SaveError::Remux)?;
    let saved = SavedClip {
        path: path.clone(),
        start_ns: plan.start_ns,
        duration_ns: plan.end_ns - plan.start_ns,
        color: plan.head.color,
        truncated: plan.truncated,
        bytes,
    };

    if let Err(error) = write_sidecar(&saved) {
        let _ = fs::remove_file(&path);
        return Err(SaveError::Io(error));
    }

    Ok(saved)
}

/// Every segment the clip needs, in play order, with the head and tail included
/// exactly once.
fn plan_parts(plan: &ClipPlan) -> Vec<&Segment> {
    let mut parts = vec![&plan.head];
    parts.extend(plan.interior.iter());
    if plan.tail.index != plan.head.index {
        parts.push(&plan.tail);
    }
    parts
}

/// Refuse a window that would put two colour spaces in one file.
fn check_color(plan: &ClipPlan) -> Result<(), SaveError> {
    let color = plan.head.color;
    let mixed = plan
        .interior
        .iter()
        .chain(std::iter::once(&plan.tail))
        .any(|segment| segment.color != color);
    if mixed {
        return Err(SaveError::MixedColour);
    }
    Ok(())
}

/// Read the video stream parameters from the head segment.
fn segment_params(path: &std::path::Path) -> Result<ffmpeg::codec::Parameters, SaveError> {
    let input =
        ffmpeg::format::input(path).map_err(|error| SaveError::Remux(MuxError::Ffmpeg(error)))?;
    let stream = input
        .streams()
        .best(media::Type::Video)
        .ok_or(SaveError::Remux(MuxError::Ffmpeg(
            ffmpeg::Error::InvalidData,
        )))?;
    Ok(stream.parameters())
}

/// Where the clip's timeline is, while packets are being copied.
#[derive(Default)]
struct Timeline {
    /// Capture timestamp that the clip's zero is, taken from the first packet.
    base_ns: Option<i64>,
    /// Decode timestamp of the last packet written, so a missing one can be
    /// filled in without going backwards.
    last_dts_ns: Option<i64>,
}

/// Stream-copy the packets of one segment whose timestamps fall inside
/// `[lo_ns, hi_ns]` into the clip.
///
/// Decode timestamps are derived from the presentation timestamps instead of
/// being copied from the segment. A Matroska demuxer only stores presentation
/// timestamps and reconstructs decode timestamps heuristically; at a cluster
/// boundary those reconstructions can run backwards, and a muxer that receives
/// them rejects the packet. Taking the running minimum of the remaining
/// presentation timestamps yields a non-decreasing decode order that is never
/// later than the packet it belongs to, which is exactly what the muxer needs
/// and all that Matroska uses it for.
fn copy_segment(
    segment: &Segment,
    lo_ns: i64,
    hi_ns: i64,
    writer: &mut SegmentWriter,
    timeline: &mut Timeline,
) -> Result<(), SaveError> {
    let mut input = open_segment(&segment.path)?;
    let (video_index, time_base) = video_stream(&input)?;

    // One segment is at most a few seconds, so holding its packets while the
    // decode order is computed is cheap. The clip as a whole is not buffered.
    let mut kept: Vec<(ffmpeg::Packet, i64)> = Vec::new();
    for (stream, packet) in input.packets() {
        if stream.index() != video_index {
            continue;
        }
        let Some(pts_ns) = packet.pts().map(|pts| pts.rescale(time_base, NS_TIME_BASE)) else {
            continue;
        };
        if pts_ns + SEEK_TOLERANCE_NS < lo_ns || pts_ns > hi_ns + SEEK_TOLERANCE_NS {
            continue;
        }
        kept.push((packet, pts_ns));
    }

    // `dts[i]` is the smallest presentation timestamp from `i` to the end.
    let mut suffix_min = vec![0; kept.len()];
    let mut smallest = i64::MAX;
    for (index, (_, pts_ns)) in kept.iter().enumerate().rev() {
        smallest = smallest.min(*pts_ns);
        suffix_min[index] = smallest;
    }

    let base = *timeline
        .base_ns
        .get_or_insert_with(|| kept.first().map(|(_, pts)| *pts).unwrap_or(0));

    for ((mut packet, pts_ns), dts_ns) in kept.into_iter().zip(suffix_min) {
        let mut dts = dts_ns - base;
        if let Some(last) = timeline.last_dts_ns {
            dts = dts.max(last);
        }
        timeline.last_dts_ns = Some(dts);

        packet.set_pts(Some(pts_ns - base));
        packet.set_dts(Some(dts));
        packet.set_duration(packet.duration().rescale(time_base, NS_TIME_BASE));
        packet.set_time_base(NS_TIME_BASE);
        packet.set_stream(0);
        writer.write_packet(&packet).map_err(SaveError::Remux)?;
    }
    Ok(())
}

/// Open a segment for reading.
fn open_segment(path: &std::path::Path) -> Result<Input, SaveError> {
    ffmpeg::format::input(path).map_err(|error| SaveError::Remux(MuxError::Ffmpeg(error)))
}

/// The index and time base of a segment's video stream.
fn video_stream(input: &Input) -> Result<(usize, Rational), SaveError> {
    let stream = input
        .streams()
        .best(media::Type::Video)
        .ok_or(SaveError::Remux(MuxError::Ffmpeg(
            ffmpeg::Error::InvalidData,
        )))?;
    Ok((stream.index(), stream.time_base()))
}

/// Write the sidecar that records what the clip is, next to the clip.
fn write_sidecar(clip: &SavedClip) -> io::Result<()> {
    let sidecar = clip.path.with_extension("bloop.json");
    let json = format!(
        "{{\"color\":{},\"start_ns\":{},\"duration_ns\":{},\"truncated\":{}}}",
        color_json(&clip.color),
        clip.start_ns,
        clip.duration_ns,
        clip.truncated
    );
    fs::write(sidecar, json)
}

/// The colour description as flat JSON, because the sidecar needs no schema to
/// be readable by the library and by a person.
fn color_json(color: &ColorInfo) -> String {
    let primaries = match color.primaries {
        crate::color::ColorPrimaries::Bt709 => "bt709",
        crate::color::ColorPrimaries::Bt2020 => "bt2020",
    };
    let transfer = match color.transfer {
        crate::color::TransferCharacteristic::Srgb => "srgb",
        crate::color::TransferCharacteristic::Pq => "pq",
    };
    let matrix = match color.matrix {
        crate::color::ColorMatrix::Bt709 => "bt709",
        crate::color::ColorMatrix::Bt2020Nc => "bt2020nc",
    };
    let range = match color.range {
        crate::color::ColorRange::Limited => "limited",
        crate::color::ColorRange::Full => "full",
    };
    let peak = match color.peak_nits {
        Some(peak) => format!("{peak}"),
        None => "null".to_string(),
    };
    format!(
        "{{\"primaries\":\"{primaries}\",\"transfer\":\"{transfer}\",\"matrix\":\"{matrix}\",\"range\":\"{range}\",\"peak_nits\":{peak}}}"
    )
}
