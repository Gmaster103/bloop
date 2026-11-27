//! Audio stems, drift-compensated resampling, and Opus encoding.
//!
//! Every audio source runs on its own hardware oscillator (WASAPI loopback or
//! microphone), which drifts relative to the video QPC clock over long
//! recordings. [`AudioStemEncoder`] resamples incoming PCM chunks continuously
//! onto the video timeline so multi-minute clips stay lip-synced, and fills
//! silence gaps (idle loopback or unplugged headset) without stalling capture.

use std::collections::VecDeque;
use std::error::Error as StdError;
use std::ffi::CString;
use std::fmt;
use std::ptr;

use ffmpeg::codec::packet::Mut;
use ffmpeg::ffi;
use ffmpeg::{Packet, Rational};
use ffmpeg_next as ffmpeg;

use crate::encode::EncodeError;
use crate::mux::MuxError;

/// Canonical sample rate for all master MKV audio stems.
pub const MASTER_SAMPLE_RATE: u32 = 48_000;
/// Canonical stereo channel count for all master audio stems.
pub const MASTER_CHANNELS: u16 = 2;
/// Target bitrate per stereo Opus stem (160 kbps — transparent and <0.5% of video).
pub const MASTER_AUDIO_BITRATE: usize = 160_000;
/// Opus 20 ms frame length at 48 kHz.
pub const OPUS_FRAME_SAMPLES: usize = 960;
/// One second in nanoseconds.
pub const NS_PER_SEC: i64 = 1_000_000_000;

/// Errors beyond this threshold are treated as real discontinuities (silence
/// gaps or device loss) rather than clock drift.
const DISCONTINUITY_NS: i64 = 40_000_000;
/// Lag threshold before `advance_to` synthesizes silence, keeping a jitter
/// cushion so live audio packets are never preempted prematurely.
const SILENCE_TRIGGER_LAG_NS: i64 = 80_000_000;
const SILENCE_CUSHION_NS: i64 = 40_000_000;
/// Proportional and integral clock-tracking gains, and maximum rate correction (±2%).
const DRIFT_KP: f64 = 0.5;
const DRIFT_KI: f64 = 0.08;
const MAX_CORRECTION_PPM: f64 = 20_000.0;

const NS_TIME_BASE: Rational = Rational(1, 1_000_000_000);

/// Which logical source an audio stem captures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StemKind {
    /// Desktop render loopback (Windows 10 2004+).
    System,
    /// Microphone input.
    Mic,
    /// Per-process loopback (Windows 11 build 20348+).
    App {
        /// Target process id.
        pid: u32,
        /// Human-readable application name for track metadata.
        name: String,
    },
}

impl StemKind {
    /// Matroska track title for this stem.
    pub fn label(&self) -> &str {
        match self {
            StemKind::System => "System",
            StemKind::Mic => "Mic",
            StemKind::App { name, .. } => name.as_str(),
        }
    }
}

/// One captured batch of interleaved `f32` PCM samples stamped on the shared
/// QPC/video clock.
#[derive(Debug, Clone)]
pub struct AudioChunk {
    /// Timestamp of the first frame in `samples`, in nanoseconds.
    pub pts_ns: i64,
    /// Interleaved `f32` samples (`frames * channels`).
    pub samples: Vec<f32>,
    /// Native capture sample rate in Hz.
    pub sample_rate: u32,
    /// Native capture channel count.
    pub channels: u16,
}

impl AudioChunk {
    /// Number of multi-channel audio frames in this chunk.
    pub fn frames(&self) -> usize {
        let channels = usize::from(self.channels.max(1));
        self.samples.len() / channels
    }

    /// Nominal duration of this chunk in nanoseconds at `sample_rate`.
    pub fn duration_ns(&self) -> i64 {
        if self.sample_rate == 0 {
            return 0;
        }
        self.frames() as i64 * NS_PER_SEC / i64::from(self.sample_rate)
    }
}

/// Why an [`AudioSource`] could not supply audio right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioSourceError {
    /// Endpoint invalidated/unplugged; the stem falls silent rather than stopping capture.
    DeviceLost,
    /// Endpoint cannot be opened or has no format.
    Unavailable,
}

impl fmt::Display for AudioSourceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AudioSourceError::DeviceLost => formatter.write_str("audio device was lost"),
            AudioSourceError::Unavailable => formatter.write_str("audio source is unavailable"),
        }
    }
}

impl StdError for AudioSourceError {}

/// Live or fake audio capture source feeding one stem.
pub trait AudioSource: Send {
    /// Which stem this source represents.
    fn kind(&self) -> &StemKind;
    /// Drain all queued PCM chunks since the previous poll.
    fn drain_chunks(&mut self) -> Result<Vec<AudioChunk>, AudioSourceError>;
    /// Attempt to re-open a lost endpoint (e.g. default device restored).
    fn reconnect(&mut self) -> Result<(), AudioSourceError> {
        Err(AudioSourceError::Unavailable)
    }
}

/// Encodes one audio stem to 48 kHz stereo Opus locked to the video timeline.
pub struct AudioStemEncoder {
    kind: StemKind,
    stream_index: usize,
    ctx: *mut ffi::AVCodecContext,
    params: ffmpeg::codec::Parameters,
    frame_size: usize,
    base_ns: Option<i64>,
    /// Total 48 kHz stereo frames fed to the Opus encoder in this session.
    encoded_frames: u64,
    /// Interleaved stereo `f32` samples awaiting a full Opus frame (`frame_size * 2`).
    fifo: VecDeque<f32>,
    /// Last stereo frame seen by the linear resampler.
    prev_sample: [f32; 2],
    /// Fractional input frame cursor in `[0.0, 1.0)` carried across chunks.
    phase: f64,
    /// PI integrator state (in ppm) tracking oscillator drift vs video QPC.
    integral_ppm: f64,
    /// Highest encoded packet PTS emitted so far, keeping Matroska monotonic.
    last_packet_pts_ns: Option<i64>,
    /// Packets drained during `avcodec_send_frame` `EAGAIN` retries.
    pending: VecDeque<Packet>,
    flushed: bool,
}

// SAFETY: `ctx` is an owned libavcodec context touched only through `&mut self`.
unsafe impl Send for AudioStemEncoder {}

impl AudioStemEncoder {
    /// Open an Opus stem encoder targeting Matroska stream `stream_index`.
    pub fn new(kind: StemKind, stream_index: usize) -> Result<Self, EncodeError> {
        ffmpeg::init().map_err(EncodeError::Ffmpeg)?;

        let codec_name = CString::new("libopus").expect("valid codec name");
        // SAFETY: static NUL-terminated codec name.
        let codec = unsafe { ffi::avcodec_find_encoder_by_name(codec_name.as_ptr()) };
        if codec.is_null() {
            return Err(EncodeError::NoEncoder);
        }

        // SAFETY: `codec` is live; returns an owned AVCodecContext.
        let mut ctx = unsafe { ffi::avcodec_alloc_context3(codec) };
        if ctx.is_null() {
            return Err(EncodeError::Ffmpeg(ffmpeg::Error::Unknown));
        }

        // SAFETY: `ctx` was allocated above and is configured before `avcodec_open2`.
        unsafe {
            let raw = &mut *ctx;
            raw.sample_fmt = ffi::AVSampleFormat::AV_SAMPLE_FMT_FLT;
            raw.sample_rate = MASTER_SAMPLE_RATE as i32;
            raw.bit_rate = MASTER_AUDIO_BITRATE as i64;
            raw.time_base = ffi::AVRational {
                num: 1,
                den: MASTER_SAMPLE_RATE as i32,
            };
            ffi::av_channel_layout_default(&mut raw.ch_layout, i32::from(MASTER_CHANNELS));
        }

        // SAFETY: `ctx` and `codec` are valid; clean up on error.
        let opened = unsafe { ffi::avcodec_open2(ctx, codec, ptr::null_mut()) };
        if opened < 0 {
            unsafe { ffi::avcodec_free_context(&mut ctx) };
            return Err(EncodeError::Ffmpeg(ffmpeg::Error::from(opened)));
        }

        let frame_size = unsafe {
            let size = (*ctx).frame_size;
            if size > 0 {
                size as usize
            } else {
                OPUS_FRAME_SAMPLES
            }
        };

        let mut params = ffmpeg::codec::Parameters::new();
        // SAFETY: `ctx` is open and `params` is allocated.
        let copied = unsafe { ffi::avcodec_parameters_from_context(params.as_mut_ptr(), ctx) };
        if copied < 0 {
            unsafe { ffi::avcodec_free_context(&mut ctx) };
            return Err(EncodeError::Ffmpeg(ffmpeg::Error::from(copied)));
        }

        Ok(Self {
            kind,
            stream_index,
            ctx,
            params,
            frame_size,
            base_ns: None,
            encoded_frames: 0,
            fifo: VecDeque::with_capacity(frame_size * 4),
            prev_sample: [0.0; 2],
            phase: 0.0,
            integral_ppm: 0.0,
            last_packet_pts_ns: None,
            pending: VecDeque::new(),
            flushed: false,
        })
    }

    /// Label for Matroska track metadata.
    pub fn kind(&self) -> &StemKind {
        &self.kind
    }

    /// Stream index inside [`MuxConfig`](crate::mux::MuxConfig) / [`SegmentWriter`](crate::mux::SegmentWriter).
    pub fn stream_index(&self) -> usize {
        self.stream_index
    }

    /// Stream codec parameters (48 kHz stereo Opus with OpusHead extradata).
    pub fn stream_params(&self) -> &ffmpeg::codec::Parameters {
        &self.params
    }

    /// Time base carried by encoded packets (`1 ns`).
    pub fn time_base(&self) -> Rational {
        NS_TIME_BASE
    }

    /// Anchor this stem's timeline to the video session's opening timestamp.
    pub fn start_session(&mut self, start_ns: i64) {
        self.base_ns = Some(start_ns);
    }

    /// Nanosecond timestamp of the next sample that would be written to `fifo`.
    pub fn timeline_end_ns(&self) -> Option<i64> {
        let base = self.base_ns?;
        let buffered_frames = (self.fifo.len() / usize::from(MASTER_CHANNELS)) as u64;
        let total_frames = self.encoded_frames + buffered_frames;
        Some(base + total_frames as i64 * NS_PER_SEC / i64::from(MASTER_SAMPLE_RATE))
    }

    /// Resample one captured chunk onto the video timeline and encode complete frames.
    pub fn push_chunk(&mut self, chunk: &AudioChunk) -> Result<(), EncodeError> {
        let Some(base_ns) = self.base_ns else {
            return Ok(());
        };
        if chunk.sample_rate == 0 || chunk.channels == 0 || chunk.frames() == 0 {
            return Ok(());
        }

        let mut stereo = to_stereo(&chunk.samples, chunk.channels);
        let mut chunk_pts_ns = chunk.pts_ns;

        // Discard any pre-roll captured before the video session started.
        if chunk_pts_ns < base_ns {
            let skip_ns = base_ns - chunk_pts_ns;
            let skip_frames = ((skip_ns as i128 * i128::from(chunk.sample_rate))
                / i128::from(NS_PER_SEC)) as usize;
            if skip_frames >= stereo.len() {
                return Ok(());
            }
            stereo.drain(..skip_frames);
            chunk_pts_ns += (skip_frames as i128 * i128::from(NS_PER_SEC)
                / i128::from(chunk.sample_rate)) as i64;
        }

        let Some(mut cursor_ns) = self.timeline_end_ns() else {
            return Ok(());
        };
        let gap_ns = chunk_pts_ns - cursor_ns;

        if gap_ns > DISCONTINUITY_NS {
            self.push_silence_ns(gap_ns);
            self.phase = 0.0;
            self.prev_sample = [0.0; 2];
            cursor_ns = self.timeline_end_ns().unwrap_or(chunk_pts_ns);
        } else if gap_ns < -DISCONTINUITY_NS {
            let overlap_ns = cursor_ns - chunk_pts_ns;
            let skip_frames = ((overlap_ns as i128 * i128::from(chunk.sample_rate))
                / i128::from(NS_PER_SEC)) as usize;
            if skip_frames >= stereo.len() {
                return Ok(());
            }
            stereo.drain(..skip_frames);
            chunk_pts_ns += (skip_frames as i128 * i128::from(NS_PER_SEC)
                / i128::from(chunk.sample_rate)) as i64;
        }

        let error_s = (cursor_ns - chunk_pts_ns) as f64 / NS_PER_SEC as f64;
        let dt_s = stereo.len() as f64 / f64::from(chunk.sample_rate);
        self.integral_ppm = (self.integral_ppm + error_s * 1_000_000.0 * DRIFT_KI * dt_s)
            .clamp(-MAX_CORRECTION_PPM, MAX_CORRECTION_PPM);
        let correction_ppm = (error_s * 1_000_000.0 * DRIFT_KP + self.integral_ppm)
            .clamp(-MAX_CORRECTION_PPM, MAX_CORRECTION_PPM);
        let step = (f64::from(chunk.sample_rate) / f64::from(MASTER_SAMPLE_RATE))
            * (1.0 + correction_ppm / 1_000_000.0);

        self.resample_into_fifo(&stereo, step);
        self.encode_available_frames()
    }

    /// Synthesize silence if this stem lags significantly behind `video_pts_ns`,
    /// e.g. while desktop loopback is idle or an audio device was unplugged.
    pub fn advance_to(&mut self, video_pts_ns: i64) -> Result<(), EncodeError> {
        let Some(cursor_ns) = self.timeline_end_ns() else {
            return Ok(());
        };
        let lag_ns = video_pts_ns - cursor_ns;
        if lag_ns > SILENCE_TRIGGER_LAG_NS {
            let pad_ns = lag_ns - SILENCE_CUSHION_NS;
            self.push_silence_ns(pad_ns);
            self.encode_available_frames()?;
        }
        Ok(())
    }

    /// Drain all encoded Opus packets stamped on `NS_TIME_BASE` for `stream_index`.
    pub fn drain_into(
        &mut self,
        sink: &mut dyn FnMut(&Packet) -> Result<(), MuxError>,
    ) -> Result<(), EncodeError> {
        while let Some(packet) = self.pending.pop_front() {
            sink(&packet).map_err(EncodeError::Mux)?;
        }

        self.receive_packets(sink)
    }

    /// Receive packets from `self.ctx`, convert timestamps to `NS_TIME_BASE`,
    /// and pass each to `sink`.
    fn receive_packets(
        &mut self,
        sink: &mut dyn FnMut(&Packet) -> Result<(), MuxError>,
    ) -> Result<(), EncodeError> {
        let base_ns = self.base_ns.unwrap_or(0);
        // SAFETY: `av_packet_alloc` returns an owned empty packet.
        let mut packet = unsafe { ffi::av_packet_alloc() };
        if packet.is_null() {
            return Err(EncodeError::Ffmpeg(ffmpeg::Error::Unknown));
        }

        let result = loop {
            // SAFETY: `ctx` is open and `packet` is live.
            let received = unsafe { ffi::avcodec_receive_packet(self.ctx, packet) };
            if received < 0 {
                let error = ffmpeg::Error::from(received);
                if is_drained(error) {
                    break Ok(());
                }
                break Err(EncodeError::Ffmpeg(error));
            }

            let mut out = Packet::empty();
            // SAFETY: both packets are live and `out` receives ownership.
            unsafe { ffi::av_packet_move_ref(out.as_mut_ptr(), packet) };

            let raw_pts = out.pts().unwrap_or(0);
            let pts_offset_ns = (i128::from(raw_pts) * i128::from(NS_PER_SEC)
                / i128::from(MASTER_SAMPLE_RATE)) as i64;
            let mut abs_pts_ns = (base_ns + pts_offset_ns).max(base_ns);
            if let Some(prev) = self.last_packet_pts_ns {
                if abs_pts_ns <= prev {
                    abs_pts_ns = prev + 1;
                }
            }
            self.last_packet_pts_ns = Some(abs_pts_ns);

            let duration_ns = (i128::from(out.duration()) * i128::from(NS_PER_SEC)
                / i128::from(MASTER_SAMPLE_RATE)) as i64;
            out.set_pts(Some(abs_pts_ns));
            out.set_dts(Some(abs_pts_ns));
            out.set_duration(duration_ns);
            out.set_time_base(NS_TIME_BASE);
            out.set_stream(self.stream_index);

            if let Err(error) = sink(&out) {
                break Err(EncodeError::Mux(error));
            }
        };

        // SAFETY: `packet` was allocated above.
        unsafe { ffi::av_packet_free(&mut packet) };
        result
    }

    /// Stash any ready packets into `self.pending` when `avcodec_send_frame`
    /// returns `EAGAIN`.
    fn stash_ready(&mut self) -> Result<usize, EncodeError> {
        let mut stashed = Vec::new();
        self.receive_packets(&mut |pkt| {
            stashed.push(pkt.clone());
            Ok(())
        })?;
        let count = stashed.len();
        self.pending.extend(stashed);
        Ok(count)
    }

    /// Pad any remaining partial frame with silence and flush delayed Opus packets.
    pub fn flush(&mut self) -> Result<(), EncodeError> {
        if self.flushed {
            return Ok(());
        }
        let remainder_samples = self.fifo.len();
        if remainder_samples > 0 {
            let needed = self.frame_size * usize::from(MASTER_CHANNELS);
            while self.fifo.len() < needed {
                self.fifo.push_back(0.0);
            }
            self.encode_available_frames()?;
        }
        loop {
            // SAFETY: `ctx` is open; a null frame enters flush mode.
            let sent = unsafe { ffi::avcodec_send_frame(self.ctx, ptr::null()) };
            if sent >= 0 {
                self.flushed = true;
                return Ok(());
            }
            let error = ffmpeg::Error::from(sent);
            if matches!(error, ffmpeg::Error::Eof) {
                self.flushed = true;
                return Ok(());
            }
            if !is_eagain(error) || self.stash_ready()? == 0 {
                return Err(EncodeError::Ffmpeg(error));
            }
        }
    }

    fn push_silence_ns(&mut self, duration_ns: i64) {
        if duration_ns <= 0 {
            return;
        }
        let frames = ((duration_ns as i128 * i128::from(MASTER_SAMPLE_RATE))
            / i128::from(NS_PER_SEC)) as usize;
        let samples = frames * usize::from(MASTER_CHANNELS);
        self.fifo.extend(std::iter::repeat_n(0.0_f32, samples));
    }

    fn resample_into_fifo(&mut self, input: &[[f32; 2]], step: f64) {
        if input.is_empty() {
            return;
        }
        let len = input.len() as f64;
        let mut pos = self.phase;
        while pos < len {
            let (a, b, frac) = if pos < 0.0 {
                (self.prev_sample, input[0], pos + 1.0)
            } else {
                let idx = pos.floor() as usize;
                let a = input[idx];
                let b = if idx + 1 < input.len() {
                    input[idx + 1]
                } else {
                    break;
                };
                (a, b, pos - idx as f64)
            };

            let t = frac as f32;
            self.fifo.push_back(a[0] + (b[0] - a[0]) * t);
            self.fifo.push_back(a[1] + (b[1] - a[1]) * t);
            pos += step;
        }
        self.prev_sample = *input.last().expect("input is non-empty");
        self.phase = pos - len;
    }

    fn encode_available_frames(&mut self) -> Result<(), EncodeError> {
        let frame_samples = self.frame_size * usize::from(MASTER_CHANNELS);
        while self.fifo.len() >= frame_samples {
            // SAFETY: allocates an owned AVFrame configured for stereo float PCM.
            let mut av_frame = unsafe { ffi::av_frame_alloc() };
            if av_frame.is_null() {
                return Err(EncodeError::Ffmpeg(ffmpeg::Error::Unknown));
            }

            // SAFETY: frame fields describe the stereo float buffer allocated below.
            let alloc_res = unsafe {
                let raw = &mut *av_frame;
                raw.format = ffi::AVSampleFormat::AV_SAMPLE_FMT_FLT as i32;
                raw.sample_rate = MASTER_SAMPLE_RATE as i32;
                raw.nb_samples = self.frame_size as i32;
                raw.pts = self.encoded_frames as i64;
                ffi::av_channel_layout_default(&mut raw.ch_layout, i32::from(MASTER_CHANNELS));
                ffi::av_frame_get_buffer(av_frame, 0)
            };
            if alloc_res < 0 {
                unsafe { ffi::av_frame_free(&mut av_frame) };
                return Err(EncodeError::Ffmpeg(ffmpeg::Error::from(alloc_res)));
            }

            // SAFETY: `data[0]` points to `frame_samples * 4` writable bytes.
            unsafe {
                let dst = std::slice::from_raw_parts_mut(
                    (*av_frame).data[0].cast::<f32>(),
                    frame_samples,
                );
                for slot in dst {
                    *slot = self.fifo.pop_front().unwrap_or(0.0);
                }
            }

            // SAFETY: `ctx` is open and `av_frame` holds one complete audio frame.
            let send_res = loop {
                let sent = unsafe { ffi::avcodec_send_frame(self.ctx, av_frame) };
                if sent >= 0 {
                    break Ok(());
                }
                let error = ffmpeg::Error::from(sent);
                if !is_eagain(error) {
                    break Err(EncodeError::Ffmpeg(error));
                }
                match self.stash_ready() {
                    Ok(stashed) if stashed > 0 => continue,
                    Ok(_) => break Err(EncodeError::Ffmpeg(error)),
                    Err(err) => break Err(err),
                }
            };
            unsafe { ffi::av_frame_free(&mut av_frame) };
            send_res?;
            self.encoded_frames += self.frame_size as u64;
        }
        Ok(())
    }
}

fn is_drained(error: ffmpeg::Error) -> bool {
    matches!(error, ffmpeg::Error::Eof) || is_eagain(error)
}

fn is_eagain(error: ffmpeg::Error) -> bool {
    matches!(error, ffmpeg::Error::Other { errno } if errno == ffmpeg::error::EAGAIN)
}

impl Drop for AudioStemEncoder {
    fn drop(&mut self) {
        if !self.ctx.is_null() {
            // SAFETY: `ctx` is owned by this struct.
            unsafe { ffi::avcodec_free_context(&mut self.ctx) };
        }
    }
}

/// Normalize mono, stereo, or surround interleaved `f32` PCM to stereo frames.
fn to_stereo(samples: &[f32], channels: u16) -> Vec<[f32; 2]> {
    match channels {
        0 => Vec::new(),
        1 => samples.iter().map(|&s| [s, s]).collect(),
        2 => samples.as_chunks::<2>().0.to_vec(),
        ch => {
            let stride = usize::from(ch);
            samples.chunks_exact(stride).map(|c| [c[0], c[1]]).collect()
        }
    }
}
