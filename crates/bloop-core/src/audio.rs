//! Audio stems, drift-compensated resampling, and Opus encoding.
//!
//! Every audio source runs on its own hardware oscillator (WASAPI loopback or
//! microphone), which drifts relative to the video QPC clock over long
//! recordings. [`AudioStemEncoder`] and [`AudioMixEncoder`] resample incoming
//! PCM chunks continuously onto the video timeline so multi-minute clips stay
//! lip-synced, and fill silence gaps (idle loopback or unplugged headset)
//! without stalling capture.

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
/// Soft-clipping knee for mixed PCM output.
const SOFT_CLIP_KNEE: f32 = 0.95;
const SOFT_CLIP_HEADROOM: f32 = 0.05;

const NS_TIME_BASE: Rational = Rational(1, 1_000_000_000);

/// Which logical source an audio stem captures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StemKind {
    /// Desktop render loopback (Windows 10 2004+).
    System,
    /// Desktop render loopback excluding one Windows 11 process tree.
    SystemExcludeApp {
        /// Canonical target executable name (e.g. `spotify.exe`).
        name: String,
    },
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
            StemKind::System | StemKind::SystemExcludeApp { .. } => "System",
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

/// Drift-compensated resampler aligning one audio source to the shared video timeline.
struct AudioStemResampler {
    kind: StemKind,
    base_ns: Option<i64>,
    /// Total 48 kHz stereo frames popped from `fifo` in this session.
    emitted_frames: u64,
    /// Interleaved stereo `f32` samples awaiting consumption.
    fifo: VecDeque<f32>,
    /// Last stereo frame seen by the linear resampler.
    prev_sample: [f32; 2],
    /// Fractional input frame cursor in `[0.0, 1.0)` carried across chunks.
    phase: f64,
    /// PI integrator state (in ppm) tracking oscillator drift vs video QPC.
    integral_ppm: f64,
}

impl AudioStemResampler {
    fn new(kind: StemKind) -> Self {
        Self {
            kind,
            base_ns: None,
            emitted_frames: 0,
            fifo: VecDeque::with_capacity(OPUS_FRAME_SAMPLES * 4),
            prev_sample: [0.0; 2],
            phase: 0.0,
            integral_ppm: 0.0,
        }
    }

    fn kind(&self) -> &StemKind {
        &self.kind
    }

    fn start_session(&mut self, start_ns: i64) {
        self.base_ns = Some(start_ns);
    }

    fn timeline_end_ns(&self) -> Option<i64> {
        let base = self.base_ns?;
        let buffered_frames = (self.fifo.len() / usize::from(MASTER_CHANNELS)) as u64;
        let total_frames = self.emitted_frames + buffered_frames;
        Some(base + total_frames as i64 * NS_PER_SEC / i64::from(MASTER_SAMPLE_RATE))
    }

    fn buffered_frames(&self) -> usize {
        self.fifo.len() / usize::from(MASTER_CHANNELS)
    }

    fn push_chunk(&mut self, chunk: &AudioChunk) {
        let Some(base_ns) = self.base_ns else {
            return;
        };
        if chunk.sample_rate == 0 || chunk.channels == 0 || chunk.frames() == 0 {
            return;
        }

        let mut stereo = to_stereo(&chunk.samples, chunk.channels);
        let mut chunk_pts_ns = chunk.pts_ns;

        // Discard any pre-roll captured before the video session started.
        if chunk_pts_ns < base_ns {
            let skip_ns = base_ns - chunk_pts_ns;
            let skip_frames = ((skip_ns as i128 * i128::from(chunk.sample_rate))
                / i128::from(NS_PER_SEC)) as usize;
            if skip_frames >= stereo.len() {
                return;
            }
            stereo.drain(..skip_frames);
            chunk_pts_ns += (skip_frames as i128 * i128::from(NS_PER_SEC)
                / i128::from(chunk.sample_rate)) as i64;
        }

        let Some(mut cursor_ns) = self.timeline_end_ns() else {
            return;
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
                return;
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
    }

    fn advance_to(&mut self, video_pts_ns: i64) {
        let Some(cursor_ns) = self.timeline_end_ns() else {
            return;
        };
        let lag_ns = video_pts_ns - cursor_ns;
        if lag_ns > SILENCE_TRIGGER_LAG_NS {
            let pad_ns = lag_ns - SILENCE_CUSHION_NS;
            self.push_silence_ns(pad_ns);
        }
    }

    fn pop_frame_into(&mut self, frame_size: usize, dst: &mut [f32]) {
        let frame_samples = frame_size * usize::from(MASTER_CHANNELS);
        debug_assert!(dst.len() >= frame_samples);
        for slot in &mut dst[..frame_samples] {
            *slot = self.fifo.pop_front().unwrap_or(0.0);
        }
        self.emitted_frames += frame_size as u64;
    }

    fn mix_frame_into(&mut self, frame_size: usize, gain: f32, accum: &mut [f32]) {
        let frame_samples = frame_size * usize::from(MASTER_CHANNELS);
        debug_assert!(accum.len() >= frame_samples);
        for slot in &mut accum[..frame_samples] {
            let sample = self.fifo.pop_front().unwrap_or(0.0);
            *slot += sample * gain;
        }
        self.emitted_frames += frame_size as u64;
    }

    fn pad_to_frames(&mut self, min_frames: usize) {
        let needed_samples = min_frames * usize::from(MASTER_CHANNELS);
        if self.fifo.len() < needed_samples {
            self.fifo
                .extend(std::iter::repeat_n(0.0_f32, needed_samples - self.fifo.len()));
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
}

/// Raw libopus stream encoder producing nanosecond-timestamped packets.
struct OpusStreamEncoder {
    stream_index: usize,
    ctx: *mut ffi::AVCodecContext,
    params: ffmpeg::codec::Parameters,
    frame_size: usize,
    base_ns: Option<i64>,
    encoded_frames: u64,
    last_packet_pts_ns: Option<i64>,
    pending: VecDeque<Packet>,
    flushed: bool,
}

// SAFETY: `ctx` is an owned libavcodec context touched only through `&mut self`.
unsafe impl Send for OpusStreamEncoder {}

impl OpusStreamEncoder {
    fn new(stream_index: usize) -> Result<Self, EncodeError> {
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
            stream_index,
            ctx,
            params,
            frame_size,
            base_ns: None,
            encoded_frames: 0,
            last_packet_pts_ns: None,
            pending: VecDeque::new(),
            flushed: false,
        })
    }

    fn stream_index(&self) -> usize {
        self.stream_index
    }

    fn stream_params(&self) -> &ffmpeg::codec::Parameters {
        &self.params
    }

    fn time_base(&self) -> Rational {
        NS_TIME_BASE
    }

    fn frame_size(&self) -> usize {
        self.frame_size
    }

    fn start_session(&mut self, start_ns: i64) {
        self.base_ns = Some(start_ns);
    }

    fn encode_frame(&mut self, samples: &[f32]) -> Result<(), EncodeError> {
        let frame_samples = self.frame_size * usize::from(MASTER_CHANNELS);
        debug_assert!(samples.len() >= frame_samples);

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
            dst.copy_from_slice(&samples[..frame_samples]);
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
        Ok(())
    }

    fn drain_into(
        &mut self,
        sink: &mut dyn FnMut(&Packet) -> Result<(), MuxError>,
    ) -> Result<(), EncodeError> {
        while let Some(packet) = self.pending.pop_front() {
            sink(&packet).map_err(EncodeError::Mux)?;
        }
        self.receive_packets(sink)
    }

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

    fn flush(&mut self) -> Result<(), EncodeError> {
        if self.flushed {
            return Ok(());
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
}

impl Drop for OpusStreamEncoder {
    fn drop(&mut self) {
        if !self.ctx.is_null() {
            // SAFETY: `ctx` is owned by this struct.
            unsafe { ffi::avcodec_free_context(&mut self.ctx) };
        }
    }
}

/// Encodes one audio stem to 48 kHz stereo Opus locked to the video timeline.
pub struct AudioStemEncoder {
    resampler: AudioStemResampler,
    opus: OpusStreamEncoder,
    scratch: Vec<f32>,
}

impl AudioStemEncoder {
    /// Open an Opus stem encoder targeting Matroska stream `stream_index`.
    pub fn new(kind: StemKind, stream_index: usize) -> Result<Self, EncodeError> {
        let opus = OpusStreamEncoder::new(stream_index)?;
        let frame_samples = opus.frame_size() * usize::from(MASTER_CHANNELS);
        Ok(Self {
            resampler: AudioStemResampler::new(kind),
            opus,
            scratch: vec![0.0_f32; frame_samples],
        })
    }

    /// Label for Matroska track metadata.
    pub fn kind(&self) -> &StemKind {
        self.resampler.kind()
    }

    /// Stream index inside [`MuxConfig`](crate::mux::MuxConfig) / [`SegmentWriter`](crate::mux::SegmentWriter).
    pub fn stream_index(&self) -> usize {
        self.opus.stream_index()
    }

    /// Stream codec parameters (48 kHz stereo Opus with OpusHead extradata).
    pub fn stream_params(&self) -> &ffmpeg::codec::Parameters {
        self.opus.stream_params()
    }

    /// Time base carried by encoded packets (`1 ns`).
    pub fn time_base(&self) -> Rational {
        self.opus.time_base()
    }

    /// Anchor this stem's timeline to the video session's opening timestamp.
    pub fn start_session(&mut self, start_ns: i64) {
        self.resampler.start_session(start_ns);
        self.opus.start_session(start_ns);
    }

    /// Nanosecond timestamp of the next sample that would be written to `fifo`.
    pub fn timeline_end_ns(&self) -> Option<i64> {
        self.resampler.timeline_end_ns()
    }

    /// Resample one captured chunk onto the video timeline and encode complete frames.
    pub fn push_chunk(&mut self, chunk: &AudioChunk) -> Result<(), EncodeError> {
        self.resampler.push_chunk(chunk);
        self.encode_available_frames()
    }

    /// Synthesize silence if this stem lags significantly behind `video_pts_ns`,
    /// e.g. while desktop loopback is idle or an audio device was unplugged.
    pub fn advance_to(&mut self, video_pts_ns: i64) -> Result<(), EncodeError> {
        self.resampler.advance_to(video_pts_ns);
        self.encode_available_frames()
    }

    /// Drain all encoded Opus packets stamped on `NS_TIME_BASE` for `stream_index`.
    pub fn drain_into(
        &mut self,
        sink: &mut dyn FnMut(&Packet) -> Result<(), MuxError>,
    ) -> Result<(), EncodeError> {
        self.opus.drain_into(sink)
    }

    /// Pad any remaining partial frame with silence and flush delayed Opus packets.
    pub fn flush(&mut self) -> Result<(), EncodeError> {
        let buffered = self.resampler.buffered_frames();
        if buffered > 0 {
            let frame_size = self.opus.frame_size();
            let target = buffered.div_ceil(frame_size) * frame_size;
            self.resampler.pad_to_frames(target);
            self.encode_available_frames()?;
        }
        self.opus.flush()
    }

    fn encode_available_frames(&mut self) -> Result<(), EncodeError> {
        let frame_size = self.opus.frame_size();
        while self.resampler.buffered_frames() >= frame_size {
            self.resampler.pop_frame_into(frame_size, &mut self.scratch);
            self.opus.encode_frame(&self.scratch)?;
        }
        Ok(())
    }
}

/// Mixes multiple drift-compensated audio stems into a single 48 kHz stereo Opus track.
pub struct AudioMixEncoder {
    title: String,
    stems: Vec<(AudioStemResampler, f32)>,
    opus: OpusStreamEncoder,
    scratch: Vec<f32>,
}

impl AudioMixEncoder {
    /// Open a mixed Opus encoder combining `stems` (each with linear gain) onto `stream_index`.
    pub fn new(stems: Vec<(StemKind, f32)>, stream_index: usize) -> Result<Self, EncodeError> {
        let opus = OpusStreamEncoder::new(stream_index)?;
        let frame_samples = opus.frame_size() * usize::from(MASTER_CHANNELS);
        let resamplers = stems
            .into_iter()
            .map(|(kind, gain)| {
                let safe_gain = if gain.is_finite() {
                    gain.clamp(0.0, 4.0)
                } else {
                    1.0
                };
                (AudioStemResampler::new(kind), safe_gain)
            })
            .collect();
        Ok(Self {
            title: "Mix".to_string(),
            stems: resamplers,
            opus,
            scratch: vec![0.0_f32; frame_samples],
        })
    }

    /// Matroska track title for the unified audio stream.
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Stream index inside [`MuxConfig`](crate::mux::MuxConfig) / [`SegmentWriter`](crate::mux::SegmentWriter).
    pub fn stream_index(&self) -> usize {
        self.opus.stream_index()
    }

    /// Stream codec parameters (48 kHz stereo Opus with OpusHead extradata).
    pub fn stream_params(&self) -> &ffmpeg::codec::Parameters {
        self.opus.stream_params()
    }

    /// Time base carried by encoded packets (`1 ns`).
    pub fn time_base(&self) -> Rational {
        self.opus.time_base()
    }

    /// Anchor every stem's timeline and the Opus stream to the video session's opening timestamp.
    pub fn start_session(&mut self, start_ns: i64) {
        for (resampler, _) in &mut self.stems {
            resampler.start_session(start_ns);
        }
        self.opus.start_session(start_ns);
    }

    /// Resample one captured chunk for `stem_index` and encode any aligned mixed frames.
    pub fn push_chunk(&mut self, stem_index: usize, chunk: &AudioChunk) -> Result<(), EncodeError> {
        self.push_chunk_deferred(stem_index, chunk);
        self.encode_available_frames()
    }

    /// Resample one captured chunk for `stem_index` without encoding yet.
    pub fn push_chunk_deferred(&mut self, stem_index: usize, chunk: &AudioChunk) {
        if let Some((resampler, _)) = self.stems.get_mut(stem_index) {
            resampler.push_chunk(chunk);
        }
    }

    /// Pad silence on any lagging stem up to `horizon_ns` (or the furthest stem) and encode.
    pub fn advance_to(&mut self, horizon_ns: Option<i64>) -> Result<(), EncodeError> {
        let max_stem_end = self
            .stems
            .iter()
            .filter_map(|(r, _)| r.timeline_end_ns())
            .max();
        let effective_horizon = match (horizon_ns, max_stem_end) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        if let Some(ts) = effective_horizon {
            for (resampler, _) in &mut self.stems {
                resampler.advance_to(ts);
            }
        }
        self.encode_available_frames()
    }

    /// Drain all encoded Opus packets stamped on `NS_TIME_BASE` for `stream_index`.
    pub fn drain_into(
        &mut self,
        sink: &mut dyn FnMut(&Packet) -> Result<(), MuxError>,
    ) -> Result<(), EncodeError> {
        self.opus.drain_into(sink)
    }

    /// Pad any remaining partial frames across stems with silence and flush delayed Opus packets.
    pub fn flush(&mut self) -> Result<(), EncodeError> {
        let max_frames = self
            .stems
            .iter()
            .map(|(r, _)| r.buffered_frames())
            .max()
            .unwrap_or(0);
        if max_frames > 0 {
            let frame_size = self.opus.frame_size();
            let target = max_frames.div_ceil(frame_size) * frame_size;
            for (resampler, _) in &mut self.stems {
                resampler.pad_to_frames(target);
            }
            self.encode_available_frames()?;
        }
        self.opus.flush()
    }

    fn encode_available_frames(&mut self) -> Result<(), EncodeError> {
        if self.stems.is_empty() {
            return Ok(());
        }
        let frame_size = self.opus.frame_size();
        loop {
            let min_frames = self
                .stems
                .iter()
                .map(|(r, _)| r.buffered_frames())
                .min()
                .unwrap_or(0);
            if min_frames < frame_size {
                break;
            }
            self.scratch.fill(0.0);
            for (resampler, gain) in &mut self.stems {
                resampler.mix_frame_into(frame_size, *gain, &mut self.scratch);
            }
            for sample in &mut self.scratch {
                *sample = soft_clip(*sample);
            }
            self.opus.encode_frame(&self.scratch)?;
        }
        Ok(())
    }
}

/// Configuration for the zero-dependency pure-Rust microphone DSP chain.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MicDspConfig {
    /// Enable the 2nd-order Butterworth high-pass filter.
    pub high_pass_enabled: bool,
    /// High-pass cutoff frequency in Hz (typically 80 Hz).
    pub high_pass_hz: f32,
    /// Enable the hysteresis noise gate.
    pub noise_gate_enabled: bool,
    /// Gate open threshold in dBFS (e.g. `-40.0`).
    pub open_threshold_db: f32,
    /// Closing hysteresis below `open_threshold_db` in dB (e.g. `6.0`).
    pub hysteresis_db: f32,
    /// Gate attack time in ms.
    pub attack_ms: f32,
    /// Gate hold time in ms after falling below the close threshold.
    pub hold_ms: f32,
    /// Gate release time in ms after hold expires.
    pub release_ms: f32,
}

impl Default for MicDspConfig {
    fn default() -> Self {
        Self {
            high_pass_enabled: false,
            high_pass_hz: 80.0,
            noise_gate_enabled: false,
            open_threshold_db: -40.0,
            hysteresis_db: 6.0,
            attack_ms: 5.0,
            hold_ms: 180.0,
            release_ms: 150.0,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct BiquadState {
    z1: f32,
    z2: f32,
}

#[derive(Debug, Clone, Copy)]
struct BiquadCoeffs {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
}

impl BiquadCoeffs {
    fn butterworth_high_pass(cutoff_hz: f32, sample_rate: u32) -> Self {
        let sr = sample_rate.max(8_000) as f32;
        let fc = cutoff_hz.clamp(20.0, sr * 0.45);
        let w0 = 2.0 * std::f32::consts::PI * fc / sr;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let q = std::f32::consts::FRAC_1_SQRT_2;
        let alpha = sin_w0 / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 + cos_w0) * 0.5) / a0,
            b1: (-(1.0 + cos_w0)) / a0,
            b2: ((1.0 + cos_w0) * 0.5) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
        }
    }

    #[inline]
    fn process(&self, state: &mut BiquadState, input: f32) -> f32 {
        let x = if input.is_finite() { input } else { 0.0 };
        let y = self.b0 * x + state.z1;
        state.z1 = self.b1 * x - self.a1 * y + state.z2;
        state.z2 = self.b2 * x - self.a2 * y;
        if y.is_finite() {
            y
        } else {
            state.z1 = 0.0;
            state.z2 = 0.0;
            0.0
        }
    }
}

/// Stateful per-channel microphone DSP processor: HPF 80 Hz -> hysteresis noise gate -> mute ramp.
pub struct MicProcessor {
    cfg: MicDspConfig,
    sample_rate: u32,
    hpf_coeffs: BiquadCoeffs,
    hpf_states: Vec<BiquadState>,
    env: f32,
    gate_open: bool,
    hold_remaining: u32,
    gate_gain: f32,
    mute_gain: f32,
}

impl MicProcessor {
    pub fn new(cfg: MicDspConfig, initial_muted: bool) -> Self {
        let sr = MASTER_SAMPLE_RATE;
        Self {
            cfg,
            sample_rate: sr,
            hpf_coeffs: BiquadCoeffs::butterworth_high_pass(cfg.high_pass_hz, sr),
            hpf_states: vec![BiquadState::default(); 2],
            env: 0.0,
            gate_open: false,
            hold_remaining: 0,
            gate_gain: if cfg.noise_gate_enabled { 0.0 } else { 1.0 },
            mute_gain: if initial_muted { 0.0 } else { 1.0 },
        }
    }

    /// Clear filter delay lines and envelope follower (used on device reconnect).
    pub fn reset(&mut self) {
        for st in &mut self.hpf_states {
            *st = BiquadState::default();
        }
        self.env = 0.0;
        self.gate_open = false;
        self.hold_remaining = 0;
        self.gate_gain = if self.cfg.noise_gate_enabled { 0.0 } else { 1.0 };
    }

    /// Process an interleaved `f32` PCM chunk in place.
    pub fn process_chunk(&mut self, chunk: &mut AudioChunk, muted: bool) {
        let channels = usize::from(chunk.channels.max(1));
        if chunk.sample_rate != 0 && chunk.sample_rate != self.sample_rate {
            self.sample_rate = chunk.sample_rate;
            self.hpf_coeffs =
                BiquadCoeffs::butterworth_high_pass(self.cfg.high_pass_hz, self.sample_rate);
        }
        if self.hpf_states.len() < channels {
            self.hpf_states.resize(channels, BiquadState::default());
        }

        let sr = self.sample_rate.max(8_000) as f32;
        let open_db = self.cfg.open_threshold_db.clamp(-80.0, -3.0);
        let close_db = (open_db - self.cfg.hysteresis_db.clamp(0.0, 24.0)).max(-90.0);
        let open_lin = db_to_linear(open_db);
        let close_lin = db_to_linear(close_db);

        let env_atk = exp_coeff_ms(1.0, sr);
        let env_rel = exp_coeff_ms(50.0, sr);
        let gate_atk = exp_coeff_ms(self.cfg.attack_ms.max(0.5), sr);
        let gate_rel = exp_coeff_ms(self.cfg.release_ms.max(2.0), sr);
        let hold_samples = ((self.cfg.hold_ms.max(0.0) * sr) / 1000.0).round() as u32;
        let mute_step = 1.0 / (0.005 * sr).max(1.0);
        let mute_target = if muted { 0.0 } else { 1.0 };

        for frame in chunk.samples.chunks_exact_mut(channels) {
            let mut peak = 0.0_f32;
            for (ch, sample) in frame.iter_mut().enumerate() {
                let s = if self.cfg.high_pass_enabled {
                    self.hpf_coeffs.process(&mut self.hpf_states[ch], *sample)
                } else if sample.is_finite() {
                    *sample
                } else {
                    0.0
                };
                *sample = s;
                let a = s.abs();
                if a > peak {
                    peak = a;
                }
            }

            let gate_g = if self.cfg.noise_gate_enabled {
                if peak > self.env {
                    self.env += (peak - self.env) * env_atk;
                } else {
                    self.env += (peak - self.env) * env_rel;
                }

                if !self.gate_open {
                    if self.env >= open_lin {
                        self.gate_open = true;
                        self.hold_remaining = hold_samples;
                    }
                } else if self.env >= close_lin {
                    self.hold_remaining = hold_samples;
                } else if self.hold_remaining > 0 {
                    self.hold_remaining -= 1;
                } else {
                    self.gate_open = false;
                }

                let target = if self.gate_open { 1.0 } else { 0.0 };
                let coeff = if target > self.gate_gain {
                    gate_atk
                } else {
                    gate_rel
                };
                self.gate_gain += (target - self.gate_gain) * coeff;
                if !self.gate_open && self.gate_gain < 1e-4 {
                    self.gate_gain = 0.0;
                }
                self.gate_gain
            } else {
                1.0
            };

            if self.mute_gain < mute_target {
                self.mute_gain = (self.mute_gain + mute_step).min(mute_target);
            } else if self.mute_gain > mute_target {
                self.mute_gain = (self.mute_gain - mute_step).max(mute_target);
            }

            let total_gain = gate_g * self.mute_gain;
            if (total_gain - 1.0).abs() > 1e-6 {
                for sample in frame.iter_mut() {
                    *sample *= total_gain;
                }
            }
        }
    }
}

fn db_to_linear(db: f32) -> f32 {
    10.0_f32.powf(db / 20.0)
}

fn exp_coeff_ms(ms: f32, sample_rate: f32) -> f32 {
    let samples = (ms * sample_rate / 1000.0).max(1.0);
    1.0 - (-1.0 / samples).exp()
}

/// [`AudioSource`] decorator applying [`MicProcessor`] DSP and live click-free mute.
pub struct ProcessedMicSource {
    inner: Box<dyn AudioSource>,
    processor: MicProcessor,
    muted: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl ProcessedMicSource {
    pub fn new(
        inner: Box<dyn AudioSource>,
        cfg: MicDspConfig,
        muted: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        let initial_muted = muted.load(std::sync::atomic::Ordering::Relaxed);
        Self {
            inner,
            processor: MicProcessor::new(cfg, initial_muted),
            muted,
        }
    }
}

impl AudioSource for ProcessedMicSource {
    fn kind(&self) -> &StemKind {
        self.inner.kind()
    }

    fn drain_chunks(&mut self) -> Result<Vec<AudioChunk>, AudioSourceError> {
        let mut chunks = self.inner.drain_chunks()?;
        let is_muted = self.muted.load(std::sync::atomic::Ordering::Relaxed);
        for chunk in &mut chunks {
            self.processor.process_chunk(chunk, is_muted);
        }
        Ok(chunks)
    }

    fn reconnect(&mut self) -> Result<(), AudioSourceError> {
        let res = self.inner.reconnect();
        if res.is_ok() {
            self.processor.reset();
        }
        res
    }
}

/// C1-smooth soft clipper preventing harsh digital wrap/clipping above `0.95`.
pub fn soft_clip(x: f32) -> f32 {
    if !x.is_finite() {
        return 0.0;
    }
    let abs = x.abs();
    if abs <= SOFT_CLIP_KNEE {
        return x;
    }
    x.signum() * (SOFT_CLIP_KNEE + SOFT_CLIP_HEADROOM * ((abs - SOFT_CLIP_KNEE) / SOFT_CLIP_HEADROOM).tanh())
}

fn is_drained(error: ffmpeg::Error) -> bool {
    matches!(error, ffmpeg::Error::Eof) || is_eagain(error)
}

fn is_eagain(error: ffmpeg::Error) -> bool {
    matches!(error, ffmpeg::Error::Other { errno } if errno == ffmpeg::error::EAGAIN)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soft_clip_preserves_linear_region_and_saturates_smoothly() {
        assert_eq!(soft_clip(0.0), 0.0);
        assert_eq!(soft_clip(0.5), 0.5);
        assert_eq!(soft_clip(-0.95), -0.95);
        assert_eq!(soft_clip(f32::NAN), 0.0);
        assert_eq!(soft_clip(f32::INFINITY), 0.0);

        let mild = soft_clip(1.0);
        assert!(mild > 0.95 && mild < 1.0, "expected (0.95, 1.0), got {mild}");
        let over = soft_clip(2.0);
        assert!(over > 0.95 && over <= 1.0, "expected (0.95, 1.0], got {over}");
        let neg_over = soft_clip(-2.0);
        assert!(
            (-1.0..-0.95).contains(&neg_over),
            "expected [-1.0, -0.95), got {neg_over}"
        );
    }

    #[test]
    fn audio_mix_encoder_combines_two_stems_into_single_opus_stream() {
        let mut mixer = AudioMixEncoder::new(
            vec![(StemKind::System, 1.0), (StemKind::Mic, 0.5)],
            1,
        )
        .expect("mixer opens");
        assert_eq!(mixer.title(), "Mix");
        assert_eq!(mixer.stream_index(), 1);
        mixer.start_session(0);

        let frames = MASTER_SAMPLE_RATE as usize / 5; // 200 ms
        let sys_chunk = AudioChunk {
            pts_ns: 0,
            samples: vec![0.2_f32; frames * 2],
            sample_rate: MASTER_SAMPLE_RATE,
            channels: 2,
        };
        let mic_chunk = AudioChunk {
            pts_ns: 0,
            samples: vec![0.4_f32; frames * 2],
            sample_rate: MASTER_SAMPLE_RATE,
            channels: 2,
        };

        mixer.push_chunk_deferred(0, &sys_chunk);
        mixer.push_chunk_deferred(1, &mic_chunk);
        mixer.advance_to(Some(200_000_000)).expect("advance encodes");
        mixer.flush().expect("flush succeeds");

        let mut packets = Vec::new();
        mixer
            .drain_into(&mut |pkt| {
                packets.push(pkt.clone());
                Ok(())
            })
            .expect("drain succeeds");
        assert!(!packets.is_empty());
        assert!(packets.iter().all(|pkt| pkt.stream() == 1));
    }

    fn rms(samples: &[f32]) -> f32 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum_sq: f32 = samples.iter().map(|s| s * s).sum();
        (sum_sq / samples.len() as f32).sqrt()
    }

    fn sine_chunk(freq_hz: f32, amp: f32, frames: usize, offset: usize) -> AudioChunk {
        let sr = MASTER_SAMPLE_RATE as f32;
        let samples = (0..frames)
            .map(|i| {
                let t = (offset + i) as f32 / sr;
                amp * (2.0 * std::f32::consts::PI * freq_hz * t).sin()
            })
            .collect();
        AudioChunk {
            pts_ns: 0,
            samples,
            sample_rate: MASTER_SAMPLE_RATE,
            channels: 1,
        }
    }

    #[test]
    fn mic_hpf_attenuates_50hz_rumble_and_preserves_1khz_speech() {
        let cfg = MicDspConfig {
            high_pass_enabled: true,
            high_pass_hz: 80.0,
            noise_gate_enabled: false,
            ..MicDspConfig::default()
        };

        let mut low_proc = MicProcessor::new(cfg, false);
        let mut low_chunk = sine_chunk(50.0, 0.5, 24_000, 0);
        low_proc.process_chunk(&mut low_chunk, false);
        let low_in_rms = 0.5 / std::f32::consts::SQRT_2;
        let low_out_rms = rms(&low_chunk.samples[12_000..]);
        let low_atten_db = 20.0 * (low_out_rms / low_in_rms).log10();
        assert!(
            low_atten_db <= -6.0,
            "expected 50 Hz attenuation <= -6 dB, got {low_atten_db:.2} dB"
        );

        let mut mid_proc = MicProcessor::new(cfg, false);
        let mut mid_chunk = sine_chunk(1_000.0, 0.5, 24_000, 0);
        mid_proc.process_chunk(&mut mid_chunk, false);
        let mid_out_rms = rms(&mid_chunk.samples[12_000..]);
        let mid_gain_db = 20.0 * (mid_out_rms / low_in_rms).log10();
        assert!(
            mid_gain_db > -0.5 && mid_gain_db < 0.5,
            "expected 1 kHz near unity gain, got {mid_gain_db:.2} dB"
        );
    }

    #[test]
    fn mic_noise_gate_mutes_quiet_noise_opens_on_speech_and_holds_short_gaps() {
        let cfg = MicDspConfig {
            high_pass_enabled: false,
            noise_gate_enabled: true,
            open_threshold_db: -40.0,
            hysteresis_db: 6.0,
            attack_ms: 5.0,
            hold_ms: 180.0,
            release_ms: 150.0,
            ..MicDspConfig::default()
        };
        let mut proc = MicProcessor::new(cfg, false);

        // -55 dB background noise stays gated at ~0.
        let mut quiet = sine_chunk(400.0, db_to_linear(-55.0), 12_000, 0);
        proc.process_chunk(&mut quiet, false);
        assert!(rms(&quiet.samples[4_000..]) < 1e-4);

        // -15 dB speech opens cleanly.
        let mut speech = sine_chunk(400.0, db_to_linear(-15.0), 12_000, 0);
        proc.process_chunk(&mut speech, false);
        let speech_rms = rms(&speech.samples[6_000..]);
        assert!(speech_rms > 0.1, "expected open gate speech RMS > 0.1, got {speech_rms}");

        // Short 60 ms gap (< 180 ms hold) stays open.
        let mut short_gap = sine_chunk(400.0, db_to_linear(-30.0), 2_880, 0);
        proc.process_chunk(&mut short_gap, false);
        assert!(rms(&short_gap.samples[1_440..]) > 0.015);

        // Long silence (1 s > hold + release) closes cleanly back to ~0.
        let mut long_quiet = sine_chunk(400.0, db_to_linear(-55.0), 48_000, 0);
        proc.process_chunk(&mut long_quiet, false);
        assert!(rms(&long_quiet.samples[40_000..]) < 1e-4);
    }

    #[test]
    fn mic_mute_ramp_transitions_smoothly_to_silence_and_back() {
        let mut proc = MicProcessor::new(MicDspConfig::default(), false);
        let mut mute_chunk = sine_chunk(440.0, 0.5, 4_800, 0); // 100 ms
        proc.process_chunk(&mut mute_chunk, true);
        // First sample shouldn't jump directly to 0 (ramping over 5 ms = 240 samples).
        assert!(mute_chunk.samples[1].abs() > 0.0);
        // Tail after 5 ms ramp is exact silence.
        assert!(mute_chunk.samples[1_000..].iter().all(|&s| s == 0.0));

        let mut unmute_chunk = sine_chunk(440.0, 0.5, 4_800, 0);
        proc.process_chunk(&mut unmute_chunk, false);
        assert!(rms(&unmute_chunk.samples[1_000..]) > 0.3);
    }
}
