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
use std::path::{Path, PathBuf};

use ffmpeg::format::context::Input;
use ffmpeg::media;
use ffmpeg::Rational;
use ffmpeg::Rescale;
use ffmpeg_next as ffmpeg;

use crate::color::ColorInfo;
use crate::mux::{AudioStreamConfig, MuxConfig, MuxError, SegmentWriter};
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
    /// Directory the clip is written into.
    pub dest_dir: PathBuf,
    /// File name without the extension.
    pub filename_stem: String,
    /// Optional separate directory for the `.bloop.json` sidecar (clean mode).
    /// When `None`, the sidecar is written next to the MKV clip.
    pub sidecar_dir: Option<PathBuf>,
    /// Detected or inherited game/app display name stored in the sidecar.
    pub game: Option<String>,
    /// Detected or inherited executable name (lowercase, e.g. `eldenring.exe`).
    pub exe_name: Option<String>,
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
    /// Detected or inherited game/app display name, if any.
    pub game: Option<String>,
    /// Detected or inherited executable name (lowercase), if any.
    pub exe_name: Option<String>,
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
    let (params, audio_streams) = segment_streams(&plan.head.path)?;
    let mut writer = SegmentWriter::create(
        path.clone(),
        MuxConfig {
            color: plan.head.color,
            params,
            time_base: NS_TIME_BASE,
            audio: audio_streams.clone(),
        },
    )
    .map_err(SaveError::Remux)?;

    // The clip's own timeline starts at zero, whatever the capture clock said.
    let mut timeline = Timeline::new(audio_streams.len());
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
        game: req.game.clone(),
        exe_name: req.exe_name.clone(),
    };

    if let Err(error) = write_sidecar(&saved, req.sidecar_dir.as_deref()) {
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

/// Read the video stream parameters and all audio stem configurations from the head segment.
fn segment_streams(
    path: &std::path::Path,
) -> Result<(ffmpeg::codec::Parameters, Vec<AudioStreamConfig>), SaveError> {
    let input =
        ffmpeg::format::input(path).map_err(|error| SaveError::Remux(MuxError::Ffmpeg(error)))?;
    let video = input
        .streams()
        .best(media::Type::Video)
        .ok_or(SaveError::Remux(MuxError::Ffmpeg(
            ffmpeg::Error::InvalidData,
        )))?;
    let video_params = video.parameters();

    let mut audio = Vec::new();
    for stream in input.streams() {
        if stream.parameters().medium() == media::Type::Audio {
            let title = stream
                .metadata()
                .get("title")
                .unwrap_or("Audio")
                .to_string();
            audio.push(AudioStreamConfig {
                title,
                params: stream.parameters(),
                time_base: NS_TIME_BASE,
            });
        }
    }
    Ok((video_params, audio))
}

/// Minimum video DTS step in nanoseconds matching Matroska's 1 ms timestamp scale.
const MKV_TICK_NS: i64 = 1_000_000;

/// Where the clip's timeline is, while packets are being copied.
struct Timeline {
    /// Capture timestamp that the clip's zero is, taken from the first packet.
    base_ns: Option<i64>,
    /// Decode timestamp of the last video packet written, so consecutive
    /// packets stay strictly monotonic at Matroska's 1 ms resolution.
    last_dts_ns: Option<i64>,
    /// Highest video PTS emitted by any earlier segment, used to deduplicate
    /// overlapping boundary packets without dropping reordered intra-segment B-frames.
    prev_segment_max_video_pts_ns: Option<i64>,
    /// Last decode timestamp per audio stem stream.
    last_audio_dts_ns: Vec<Option<i64>>,
}

impl Timeline {
    fn new(audio_streams: usize) -> Self {
        Self {
            base_ns: None,
            last_dts_ns: None,
            prev_segment_max_video_pts_ns: None,
            last_audio_dts_ns: vec![None; audio_streams],
        }
    }
}

/// Normalize one video packet's `(pts, dts)` relative to `base_ns` so that:
/// - `dts` strictly advances by at least `MKV_TICK_NS` (1 ms) past `last_dts_ns`,
/// - `pts >= dts` always holds (required by Matroska / FFmpeg 8.1 muxers).
fn normalize_video_packet_ts(
    pts_ns: i64,
    dts_ns: i64,
    base_ns: i64,
    last_dts_ns: &mut Option<i64>,
) -> (i64, i64) {
    let mut dts = dts_ns - base_ns;
    if let Some(last) = *last_dts_ns {
        dts = dts.max(last + MKV_TICK_NS);
    }
    *last_dts_ns = Some(dts);
    let rel_pts = (pts_ns - base_ns).max(dts);
    (rel_pts, dts)
}

/// Stream-copy the video and audio packets of one segment whose timestamps fall
/// inside `[lo_ns, hi_ns]` into the clip.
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
    let audio_map = audio_streams(&input);

    // One segment is at most a few seconds, so holding its packets while the
    // decode order is computed is cheap. The clip as a whole is not buffered.
    let mut kept_video: Vec<(ffmpeg::Packet, i64)> = Vec::new();
    let mut kept_audio: Vec<(ffmpeg::Packet, i64, usize)> = Vec::new();
    for (stream, packet) in input.packets() {
        let s_idx = stream.index();
        if s_idx == video_index {
            let Some(pts_ns) = packet.pts().map(|pts| pts.rescale(time_base, NS_TIME_BASE)) else {
                continue;
            };
            if pts_ns + SEEK_TOLERANCE_NS < lo_ns || pts_ns > hi_ns + SEEK_TOLERANCE_NS {
                continue;
            }
            if let Some(prev_max) = timeline.prev_segment_max_video_pts_ns {
                if pts_ns <= prev_max {
                    continue;
                }
            }
            kept_video.push((packet, pts_ns));
        } else if let Some(&(out_stream, audio_tb, _)) =
            audio_map.iter().find(|entry| entry.2 == s_idx)
        {
            let Some(pts_ns) = packet.pts().map(|pts| pts.rescale(audio_tb, NS_TIME_BASE)) else {
                continue;
            };
            if pts_ns + SEEK_TOLERANCE_NS < lo_ns || pts_ns > hi_ns + SEEK_TOLERANCE_NS {
                continue;
            }
            kept_audio.push((packet, pts_ns, out_stream));
        }
    }

    // `dts[i]` is the smallest presentation timestamp from `i` to the end.
    let mut suffix_min = vec![0; kept_video.len()];
    let mut smallest = i64::MAX;
    for (index, (_, pts_ns)) in kept_video.iter().enumerate().rev() {
        smallest = smallest.min(*pts_ns);
        suffix_min[index] = smallest;
    }

    let base = *timeline
        .base_ns
        .get_or_insert_with(|| kept_video.first().map(|(_, pts)| *pts).unwrap_or(0));

    let mut prepared_video: Vec<(ffmpeg::Packet, i64)> = Vec::with_capacity(kept_video.len());
    let mut seg_max_video_pts = timeline.prev_segment_max_video_pts_ns;
    for ((mut packet, pts_ns), dts_ns) in kept_video.into_iter().zip(suffix_min) {
        seg_max_video_pts = Some(seg_max_video_pts.map_or(pts_ns, |m| m.max(pts_ns)));
        let (rel_pts, dts) =
            normalize_video_packet_ts(pts_ns, dts_ns, base, &mut timeline.last_dts_ns);

        packet.set_pts(Some(rel_pts));
        packet.set_dts(Some(dts));
        packet.set_duration(packet.duration().rescale(time_base, NS_TIME_BASE));
        packet.set_time_base(NS_TIME_BASE);
        packet.set_stream(0);
        prepared_video.push((packet, dts));
    }
    timeline.prev_segment_max_video_pts_ns = seg_max_video_pts;

    let mut prepared_audio: Vec<(ffmpeg::Packet, i64)> = Vec::with_capacity(kept_audio.len());
    for (mut packet, pts_ns, out_stream) in kept_audio {
        if out_stream == 0 || out_stream > timeline.last_audio_dts_ns.len() {
            continue;
        }
        let rel_pts = pts_ns - base;
        if rel_pts < 0 {
            continue;
        }
        let slot = &mut timeline.last_audio_dts_ns[out_stream - 1];
        let dts = if let Some(last) = *slot {
            rel_pts.max(last + 1)
        } else {
            rel_pts
        };
        *slot = Some(dts);

        let audio_tb = audio_map
            .iter()
            .find(|entry| entry.0 == out_stream)
            .map(|entry| entry.1)
            .unwrap_or(NS_TIME_BASE);
        packet.set_pts(Some(dts));
        packet.set_dts(Some(dts));
        packet.set_duration(packet.duration().rescale(audio_tb, NS_TIME_BASE));
        packet.set_time_base(NS_TIME_BASE);
        packet.set_stream(out_stream);
        prepared_audio.push((packet, dts));
    }

    // Interleave video and audio packets by DTS before handing to the muxer.
    let mut v_iter = prepared_video.into_iter().peekable();
    let mut a_iter = prepared_audio.into_iter().peekable();
    loop {
        let take_video = match (v_iter.peek(), a_iter.peek()) {
            (Some((_, v_dts)), Some((_, a_dts))) => *v_dts <= *a_dts,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => break,
        };
        let packet = if take_video {
            v_iter.next().expect("peeked").0
        } else {
            a_iter.next().expect("peeked").0
        };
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

/// `(output_stream_index, input_time_base, input_stream_index)` for each audio stem.
fn audio_streams(input: &Input) -> Vec<(usize, Rational, usize)> {
    let mut out_index = 1usize;
    let mut mapped = Vec::new();
    for stream in input.streams() {
        if stream.parameters().medium() == media::Type::Audio {
            mapped.push((out_index, stream.time_base(), stream.index()));
            out_index += 1;
        }
    }
    mapped
}

/// Write the sidecar that records what the clip is, either inside `sidecar_dir`
/// or next to the clip when `sidecar_dir` is `None`.
fn write_sidecar(clip: &SavedClip, sidecar_dir: Option<&Path>) -> io::Result<()> {
    let sidecar = match sidecar_dir {
        Some(dir) => {
            fs::create_dir_all(dir)?;
            let stem = clip
                .path
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("clip");
            dir.join(format!("{stem}.bloop.json"))
        }
        None => clip.path.with_extension("bloop.json"),
    };
    let mut extra = String::new();
    if let Some(game) = clip.game.as_deref().filter(|s| !s.trim().is_empty()) {
        extra.push_str(",\"game\":");
        extra.push_str(&json_string_literal(game));
    }
    if let Some(exe) = clip.exe_name.as_deref().filter(|s| !s.trim().is_empty()) {
        extra.push_str(",\"exe_name\":");
        extra.push_str(&json_string_literal(exe));
    }
    let json = format!(
        "{{\"color\":{},\"start_ns\":{},\"duration_ns\":{},\"truncated\":{},\"favorite\":false{}}}",
        color_json(&clip.color),
        clip.start_ns,
        clip.duration_ns,
        clip.truncated,
        extra
    );
    fs::write(sidecar, json)
}

fn json_string_literal(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_video_packet_ts_enforces_mkv_tick_monotonicity_and_pts_ge_dts() {
        let base = 1_000_000_000_i64;
        let mut last_dts = None;

        // First packet at base => pts=0, dts=0.
        assert_eq!(
            normalize_video_packet_ts(base, base, base, &mut last_dts),
            (0, 0)
        );
        // Sub-millisecond duplicate DTS => forced forward by MKV_TICK_NS (1 ms).
        assert_eq!(
            normalize_video_packet_ts(base + 200_000, base + 100_000, base, &mut last_dts),
            (1_000_000, 1_000_000)
        );
        // Reordered B-frame whose original pts < forced dts => pts clamped to dts.
        assert_eq!(
            normalize_video_packet_ts(base + 500_000, base + 200_000, base, &mut last_dts),
            (2_000_000, 2_000_000)
        );
        // Normal later frame passes through unchanged relative to base.
        assert_eq!(
            normalize_video_packet_ts(base + 33_333_333, base + 16_666_666, base, &mut last_dts),
            (33_333_333, 16_666_666)
        );
    }
}
