//! NVENC over FFmpeg's D3D11 hardware device, driven one GPU texture at a time.
//!
//! No pixel ever visits system memory. The caller hands over a D3D11 texture in
//! the encoder's 4:2:0 layout; this module copies it into one of a fixed set of
//! pool surfaces and wraps that surface in an `AVFrame` whose `data[0]` is the
//! texture pointer, then lets libavcodec's `nvenc.c` hand the same texture to
//! the hardware encoder.
//!
//! Three details are load-bearing and easy to lose:
//!
//! * NVENC registers a texture by pointer and keeps only four registrations
//!   alive, so a brand-new texture per frame fails after two or three frames.
//!   Every frame is staged into a [`SurfacePool`] surface for that reason; see
//!   [`SurfacePool`] for the measured behaviour.
//! * `nvenc.c` ignores a frame that has no `buf[0]`, so every frame carries an
//!   `AVBuffer` whose free callback is the only thing keeping the surface alive.
//!   The pipeline's owner is boxed into that buffer's opaque pointer.
//! * The device is passed to FFmpeg by writing the raw pointer into the first
//!   field of `AVD3D11VADeviceContext`. `ffmpeg-sys-next` does not bind that
//!   struct, so the layout is asserted here instead of guessed at the call site:
//!   in FFmpeg 8.1 (`libavutil/hwcontext_d3d11va.h`) the struct starts with
//!   `ID3D11Device *device;`.

use std::any::Any;
use std::collections::VecDeque;
use std::ffi::{c_void, CString};
use std::ptr;
use std::sync::Arc;

use ffmpeg::codec::packet::Mut;
use ffmpeg::ffi;
use ffmpeg::{Packet, Rational};
use ffmpeg_next as ffmpeg;

use super::{
    profile, DeviceLease, EncodeError, EncoderConfig, EncoderKind, EncoderLoad, Frame, FrameHandle,
    GpuFormat, SurfacePool, VideoEncoder,
};
use crate::mux::raw_color;

/// The time base every timestamp in this crate is expressed in.
const NS_TIME_BASE: Rational = Rational(1, 1_000_000_000);
/// Default frame rate when the display does not cap it.
const DEFAULT_FPS: u32 = 60;

/// A D3D11 hardware encoder (NVENC, AMF, or QSV via derived device context).
pub struct D3d11Encoder {
    ctx: *mut ffi::AVCodecContext,
    frames: *mut ffi::AVBufferRef,
    device: *mut ffi::AVBufferRef,
    /// Derived QSV hardware device context when driving `*_qsv` encoders.
    qsv_device: *mut ffi::AVBufferRef,
    /// Derived QSV hardware frames context when driving `*_qsv` encoders.
    qsv_frames: *mut ffi::AVBufferRef,
    is_qsv: bool,
    /// The device pointer, kept because the lease gives its reference away.
    device_raw: *mut c_void,
    params: ffmpeg::codec::Parameters,
    format: GpuFormat,
    width: u32,
    height: u32,
    /// Where each frame is copied before it is encoded.
    pool: Box<dyn SurfacePool>,
    /// Staged surfaces whose frame has not become a packet yet, oldest first.
    inflight: VecDeque<FrameHandle>,
    /// Set by [`VideoEncoder::flush`], so the last drain can free what is left.
    flushed: bool,
    /// Set by [`VideoEncoder::request_keyframe`], consumed by the next submit.
    force_keyframe: bool,
    /// Packets received while making room for a frame the driver refused (EAGAIN).
    /// They belong to earlier frames, so they are delivered before anything new.
    pending: VecDeque<Packet>,
}

impl D3d11Encoder {
    /// Open an encoder for one session.
    ///
    /// `pool` supplies the surfaces frames are copied into; it must be built for
    /// the same device, size and layout as `cfg`.
    pub fn new(
        device: DeviceLease,
        pool: Box<dyn SurfacePool>,
        kind: EncoderKind,
        cfg: &EncoderConfig,
    ) -> Result<Self, EncodeError> {
        if !kind.is_d3d11_hardware() {
            return Err(EncodeError::UnsupportedEncoder(kind));
        }
        if cfg.color.is_hdr() && !kind.supports_hdr() {
            return Err(EncodeError::HdrUnsupported(kind));
        }
        if cfg.width == 0
            || cfg.height == 0
            || !cfg.width.is_multiple_of(2)
            || !cfg.height.is_multiple_of(2)
        {
            // 4:2:0 subsampling needs both dimensions even.
            return Err(EncodeError::Frame {
                width: cfg.width,
                height: cfg.height,
            });
        }

        let format = GpuFormat::for_color(&cfg.color);
        let module = Module::open(device, format, cfg)?;
        module.finish(kind, cfg, pool)
    }
}

/// The objects built so far, freed on any failure before the encoder is complete.
struct Module {
    ctx: *mut ffi::AVCodecContext,
    frames: *mut ffi::AVBufferRef,
    device: *mut ffi::AVBufferRef,
    qsv_device: *mut ffi::AVBufferRef,
    qsv_frames: *mut ffi::AVBufferRef,
    device_raw: *mut c_void,
    format: GpuFormat,
}

impl Module {
    /// Build the hardware device context and the frame context, in that order.
    fn open(
        device: DeviceLease,
        format: GpuFormat,
        cfg: &EncoderConfig,
    ) -> Result<Self, EncodeError> {
        let device_raw = device.as_ptr();

        // SAFETY: alloc returns a context this module now owns; nothing else
        // refers to it yet.
        let mut device_ref =
            unsafe { ffi::av_hwdevice_ctx_alloc(ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA) };
        if device_ref.is_null() {
            return Err(EncodeError::Ffmpeg(ffmpeg::Error::Unknown));
        }

        // SAFETY: the context is live and zeroed by the allocator; its `hwctx`
        // is the AVD3D11VADeviceContext whose first field is the device.
        unsafe {
            let hw = (*device_ref).data as *mut ffi::AVHWDeviceContext;
            let d3d11 = (*hw).hwctx as *mut *mut c_void;
            *d3d11 = device_raw;
        }
        // FFmpeg's device context now owns the reference: it releases the device
        // itself, so the lease must not also do so.
        device.disarm();
        // SAFETY: the struct fields were filled above; init only reads them and
        // finishes the format-specific setup.
        if unsafe { ffi::av_hwdevice_ctx_init(device_ref) } < 0 {
            // SAFETY: the context owns one reference, released here. Its uninit
            // path releases the device we handed over.
            unsafe { ffi::av_buffer_unref(&mut device_ref) };
            return Err(EncodeError::Ffmpeg(ffmpeg::Error::Unknown));
        }

        // The frame context takes ownership of the reference it is given, so it
        // gets its own; this module keeps one for `Drop`.
        // SAFETY: `device_ref` is live; `av_buffer_ref` adds a reference.
        let device_for_frames = unsafe { ffi::av_buffer_ref(device_ref) };
        // SAFETY: the allocator takes the reference passed in.
        let mut frames_ref = unsafe { ffi::av_hwframe_ctx_alloc(device_for_frames) };
        if frames_ref.is_null() {
            // SAFETY: `av_hwframe_ctx_alloc` failed before taking the reference.
            unsafe {
                let mut leaked = device_for_frames;
                ffi::av_buffer_unref(&mut leaked);
                ffi::av_buffer_unref(&mut device_ref);
            }
            return Err(EncodeError::Ffmpeg(ffmpeg::Error::Unknown));
        }

        let sw_format = match format {
            GpuFormat::Nv12 => ffi::AVPixelFormat::AV_PIX_FMT_NV12,
            GpuFormat::P010 => ffi::AVPixelFormat::AV_PIX_FMT_P010LE,
        };
        // SAFETY: the context is live and this module is the only owner yet.
        unsafe {
            let frames = (*frames_ref).data as *mut ffi::AVHWFramesContext;
            (*frames).format = ffi::AVPixelFormat::AV_PIX_FMT_D3D11;
            (*frames).sw_format = sw_format;
            (*frames).width = cfg.width as i32;
            (*frames).height = cfg.height as i32;
            // A zero pool makes the D3D11 backend depend on `realloc(NULL, 0)`
            // succeeding; one unused texture costs nothing and is safe. The pool
            // is never used: every frame carries its own texture.
            (*frames).initial_pool_size = 1;
        }
        // SAFETY: all fields are set and the context is live.
        if unsafe { ffi::av_hwframe_ctx_init(frames_ref) } < 0 {
            // SAFETY: both contexts own one reference each, released here. The
            // frames context also releases its own device reference.
            unsafe {
                ffi::av_buffer_unref(&mut frames_ref);
                ffi::av_buffer_unref(&mut device_ref);
            }
            return Err(EncodeError::Ffmpeg(ffmpeg::Error::Unknown));
        }

        Ok(Self {
            ctx: ptr::null_mut(),
            frames: frames_ref,
            device: device_ref,
            qsv_device: ptr::null_mut(),
            qsv_frames: ptr::null_mut(),
            device_raw,
            format,
        })
    }

    /// Configure and open the codec, then extract its parameters.
    fn finish(
        mut self,
        kind: EncoderKind,
        cfg: &EncoderConfig,
        pool: Box<dyn SurfacePool>,
    ) -> Result<D3d11Encoder, EncodeError> {
        let fps = match cfg.cap_fps {
            Some(cap) if cap > 0 => cap,
            _ if cfg.source_fps > 0 => cfg.source_fps,
            _ => DEFAULT_FPS,
        }
        .clamp(1, 360);
        let name = CString::new(kind.codec_name()).expect("encoder names have no NUL");
        // SAFETY: the name is NUL-terminated and lives for the call.
        let codec = unsafe { ffi::avcodec_find_encoder_by_name(name.as_ptr()) };
        if codec.is_null() {
            return Err(EncodeError::UnsupportedEncoder(kind));
        }

        // SAFETY: the allocator returns a context this module owns.
        let mut ctx = unsafe { ffi::avcodec_alloc_context3(codec) };
        if ctx.is_null() {
            return Err(EncodeError::Ffmpeg(ffmpeg::Error::Unknown));
        }

        let is_qsv = kind.is_qsv();
        if is_qsv {
            // SAFETY: `self.device` and `self.frames` are initialized D3D11VA contexts;
            // FFmpeg populates the derived QSV contexts on success.
            let dev_rc = unsafe {
                ffi::av_hwdevice_ctx_create_derived(
                    &mut self.qsv_device,
                    ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_QSV,
                    self.device,
                    0,
                )
            };
            if dev_rc < 0 {
                // SAFETY: `ctx` owns one reference.
                unsafe { ffi::avcodec_free_context(&mut ctx) };
                return Err(EncodeError::Ffmpeg(ffmpeg::Error::from(dev_rc)));
            }
            let frames_rc = unsafe {
                ffi::av_hwframe_ctx_create_derived(
                    &mut self.qsv_frames,
                    ffi::AVPixelFormat::AV_PIX_FMT_QSV,
                    self.qsv_device,
                    self.frames,
                    0,
                )
            };
            if frames_rc < 0 {
                // SAFETY: `ctx` owns one reference.
                unsafe { ffi::avcodec_free_context(&mut ctx) };
                return Err(EncodeError::Ffmpeg(ffmpeg::Error::from(frames_rc)));
            }
        }

        let (primaries, transfer, space, range) = raw_color(&cfg.color);
        let (pix_fmt, hw_frames_src) = if is_qsv {
            (ffi::AVPixelFormat::AV_PIX_FMT_QSV, self.qsv_frames)
        } else {
            (ffi::AVPixelFormat::AV_PIX_FMT_D3D11, self.frames)
        };
        // SAFETY: `ctx` is live, and `hw_frames_src` is a live hardware frame context.
        unsafe {
            let context = &mut *ctx;
            context.width = cfg.width as i32;
            context.height = cfg.height as i32;
            context.time_base = ffi::AVRational {
                num: 1,
                den: 1_000_000_000,
            };
            context.framerate = ffi::AVRational {
                num: fps as i32,
                den: 1,
            };
            context.pix_fmt = pix_fmt;
            context.hw_frames_ctx = ffi::av_buffer_ref(hw_frames_src);
            context.bit_rate = cfg.bitrate_bps as i64;
            context.rc_max_rate = (cfg.bitrate_bps as i64).saturating_mul(3) / 2;
            context.rc_buffer_size = cfg.bitrate_bps.min(i32::MAX as u64) as i32;
            context.gop_size = (fps * cfg.keyframe_interval_s) as i32;
            context.max_b_frames = 0;
            context.profile = profile(kind, &cfg.color);
            context.color_primaries = primaries;
            context.color_trc = transfer;
            context.colorspace = space;
            context.color_range = range;
            context.flags |= ffi::AV_CODEC_FLAG_GLOBAL_HEADER as i32;
        }

        let mut options: *mut ffi::AVDictionary = ptr::null_mut();
        for (key, value) in vendor_options(kind, cfg.load) {
            set_option(&mut options, key, value);
        }
        // SAFETY: the codec is the encoder found above and `ctx` was allocated
        // for it; the dictionary is freed right after.
        let opened = unsafe { ffi::avcodec_open2(ctx, codec, &mut options) };
        // SAFETY: the dictionary is owned here.
        unsafe { ffi::av_dict_free(&mut options) };
        if opened < 0 {
            // SAFETY: `ctx` owns one reference; free-context releases it and its
            // frame context reference.
            unsafe { ffi::avcodec_free_context(&mut ctx) };
            return Err(EncodeError::Ffmpeg(ffmpeg::Error::from(opened)));
        }
        self.ctx = ctx;

        let mut params = ffmpeg::codec::Parameters::new();
        // SAFETY: the context is open and the parameters are allocated.
        let copied = unsafe { ffi::avcodec_parameters_from_context(params.as_mut_ptr(), self.ctx) };
        if copied < 0 {
            return Err(EncodeError::Ffmpeg(ffmpeg::Error::from(copied)));
        }
        // FFmpeg copies the hardware format (`AV_PIX_FMT_D3D11`); the muxer wants
        // the software layout the texture actually holds.
        let soft_format = match self.format {
            GpuFormat::Nv12 => ffi::AVPixelFormat::AV_PIX_FMT_NV12,
            GpuFormat::P010 => ffi::AVPixelFormat::AV_PIX_FMT_P010LE,
        };
        // SAFETY: the parameters are live and writable here.
        unsafe {
            let raw = &mut *params.as_mut_ptr();
            raw.format = soft_format as i32;
        }

        // Moving the references out of `self` is not allowed directly because
        // `Module` frees them on drop; nulling them hands ownership over and keeps
        // that drop a no-op.
        let ctx = std::mem::replace(&mut self.ctx, ptr::null_mut());
        let frames = std::mem::replace(&mut self.frames, ptr::null_mut());
        let device = std::mem::replace(&mut self.device, ptr::null_mut());
        let qsv_device = std::mem::replace(&mut self.qsv_device, ptr::null_mut());
        let qsv_frames = std::mem::replace(&mut self.qsv_frames, ptr::null_mut());

        Ok(D3d11Encoder {
            ctx,
            frames,
            device,
            qsv_device,
            qsv_frames,
            is_qsv,
            device_raw: self.device_raw,
            params,
            format: self.format,
            width: cfg.width,
            height: cfg.height,
            pool,
            inflight: VecDeque::new(),
            flushed: false,
            force_keyframe: false,
            pending: VecDeque::new(),
        })
    }
}

impl Drop for Module {
    fn drop(&mut self) {
        // SAFETY: each pointer either is null or owns the reference it holds.
        unsafe {
            if !self.ctx.is_null() {
                ffi::avcodec_free_context(&mut self.ctx);
            }
            if !self.qsv_frames.is_null() {
                ffi::av_buffer_unref(&mut self.qsv_frames);
            }
            if !self.qsv_device.is_null() {
                ffi::av_buffer_unref(&mut self.qsv_device);
            }
            if !self.frames.is_null() {
                ffi::av_buffer_unref(&mut self.frames);
            }
            if !self.device.is_null() {
                ffi::av_buffer_unref(&mut self.device);
            }
        }
    }
}

impl VideoEncoder for D3d11Encoder {
    fn submit(&mut self, frame: &Frame) -> Result<(), EncodeError> {
        self.check(&frame.handle)?;
        let force = std::mem::take(&mut self.force_keyframe);

        // SAFETY: the allocator returns a frame this call owns.
        let mut av_frame = unsafe { ffi::av_frame_alloc() };
        if av_frame.is_null() {
            return Err(EncodeError::Ffmpeg(ffmpeg::Error::Unknown));
        }

        // A surface only comes back once its frame is a packet, so an empty
        // pool means packets are due: take them, which releases surfaces, and
        // ask again.
        let staged = loop {
            match self.pool.stage(&frame.handle) {
                Ok(Some(staged)) => break staged,
                Ok(None) if self.stash_ready()? > 0 => continue,
                Ok(None) => {
                    // SAFETY: the frame was allocated above and owns nothing.
                    unsafe { ffi::av_frame_free(&mut av_frame) };
                    return Err(EncodeError::SurfacesExhausted);
                }
                Err(error) => {
                    // SAFETY: the frame was allocated above and owns nothing.
                    unsafe { ffi::av_frame_free(&mut av_frame) };
                    return Err(error);
                }
            }
        };
        // A pool that hands back the wrong surface would make the encoder read
        // another layout; refuse it rather than encode nonsense.
        if let Err(error) = self.check(&staged) {
            self.pool.release(&staged);
            // SAFETY: the frame was allocated above and owns nothing.
            unsafe { ffi::av_frame_free(&mut av_frame) };
            return Err(error);
        }

        // The boxed owner travels in the buffer's opaque pointer and is freed by
        // `free_owner` when libavcodec releases the frame.
        let owner: Box<Option<Arc<dyn Any + Send + Sync>>> = Box::new(staged.owner.clone());
        // SAFETY: the buffer takes the boxed owner; `free_owner` is the matching
        // destructor and the data pointer is unused.
        let buffer = unsafe {
            ffi::av_buffer_create(
                ptr::null_mut(),
                0,
                Some(free_owner),
                Box::into_raw(owner).cast(),
                0,
            )
        };
        if buffer.is_null() {
            self.pool.release(&staged);
            // SAFETY: the frame was allocated here and owns nothing yet.
            unsafe { ffi::av_frame_free(&mut av_frame) };
            return Err(EncodeError::Ffmpeg(ffmpeg::Error::Unknown));
        }

        // SAFETY: `av_frame` is live, `self.frames` is a live frame context, and
        // the surface pointer is valid for as long as the pool holds it.
        unsafe {
            let raw = &mut *av_frame;
            raw.format = ffi::AVPixelFormat::AV_PIX_FMT_D3D11 as i32;
            raw.width = self.width as i32;
            raw.height = self.height as i32;
            raw.pts = frame.pts_ns;
            raw.hw_frames_ctx = ffi::av_buffer_ref(self.frames);
            raw.data[0] = staged.raw.cast();
            raw.data[1] = ptr::null_mut();
            // nvenc.c skips any frame without this buffer, regardless of data.
            raw.buf[0] = buffer;
            if force {
                raw.pict_type = ffi::AVPictureType::AV_PICTURE_TYPE_I;
                // FFmpeg 8 removed the `key_frame` field; the frame flag replaces it.
                raw.flags |= ffi::AV_FRAME_FLAG_KEY;
            }
        }

        // For QSV encoders, map the D3D11 frame into the derived QSV frames context.
        let mut send_frame = av_frame;
        let mut qsv_frame: *mut ffi::AVFrame = ptr::null_mut();
        if self.is_qsv {
            // SAFETY: `self.qsv_frames` is live and `av_frame` holds a valid D3D11 surface.
            qsv_frame = unsafe { ffi::av_frame_alloc() };
            if qsv_frame.is_null() {
                unsafe { ffi::av_frame_free(&mut av_frame) };
                self.pool.release(&staged);
                return Err(EncodeError::Ffmpeg(ffmpeg::Error::Unknown));
            }
            let map_rc = unsafe {
                let raw_qsv = &mut *qsv_frame;
                raw_qsv.format = ffi::AVPixelFormat::AV_PIX_FMT_QSV as i32;
                raw_qsv.hw_frames_ctx = ffi::av_buffer_ref(self.qsv_frames);
                ffi::av_hwframe_map(
                    qsv_frame,
                    av_frame,
                    ffi::AV_HWFRAME_MAP_READ as i32,
                )
            };
            if map_rc < 0 {
                unsafe {
                    ffi::av_frame_free(&mut qsv_frame);
                    ffi::av_frame_free(&mut av_frame);
                }
                self.pool.release(&staged);
                return Err(EncodeError::Ffmpeg(ffmpeg::Error::from(map_rc)));
            }
            unsafe {
                let raw_qsv = &mut *qsv_frame;
                raw_qsv.pts = frame.pts_ns;
                if force {
                    raw_qsv.pict_type = ffi::AVPictureType::AV_PICTURE_TYPE_I;
                    raw_qsv.flags |= ffi::AV_FRAME_FLAG_KEY;
                }
            }
            send_frame = qsv_frame;
        }

        // SAFETY: the frame is complete; send does not take ownership of it, and
        // an EAGAIN leaves it untouched for the retry below.
        let result = loop {
            let sent = unsafe { ffi::avcodec_send_frame(self.ctx, send_frame) };
            if sent >= 0 {
                break Ok(());
            }
            let error = ffmpeg::Error::from(sent);
            if !is_eagain(error) {
                break Err(EncodeError::Ffmpeg(error));
            }
            // Every input surface is still held by the driver. Receiving the
            // packets that are ready recycles them, and the frame is retried.
            // This is FFmpeg's own send loop, not an error path.
            match self.stash_ready() {
                Ok(stashed) if stashed > 0 => continue,
                Ok(_) => break Err(EncodeError::Ffmpeg(error)),
                Err(error) => break Err(error),
            }
        };

        // SAFETY: the frames were allocated above and are still owned here. Release
        // also runs `free_owner`, dropping the surface owner.
        unsafe {
            if !qsv_frame.is_null() {
                ffi::av_frame_free(&mut qsv_frame);
            }
            ffi::av_frame_free(&mut av_frame);
        }
        match result {
            // The surface stays in flight until this frame comes out as a packet.
            Ok(()) => {
                self.inflight.push_back(staged);
                Ok(())
            }
            Err(error) => {
                self.pool.release(&staged);
                Err(error)
            }
        }
    }

    fn drain_into(
        &mut self,
        sink: &mut dyn FnMut(&Packet) -> Result<(), crate::mux::MuxError>,
    ) -> Result<(), EncodeError> {
        // Packets stashed to make room for a submit belong to earlier frames.
        while let Some(packet) = self.pending.pop_front() {
            sink(&packet).map_err(EncodeError::Mux)?;
        }

        // SAFETY: the allocator returns a packet this call owns.
        let mut packet = unsafe { ffi::av_packet_alloc() };
        if packet.is_null() {
            return Err(EncodeError::Ffmpeg(ffmpeg::Error::Unknown));
        }

        let result = loop {
            // SAFETY: the context is open and `packet` is a live, empty packet.
            let received = unsafe { ffi::avcodec_receive_packet(self.ctx, packet) };
            if received < 0 {
                let error = ffmpeg::Error::from(received);
                if is_drained(error) {
                    break Ok(());
                }
                break Err(EncodeError::Ffmpeg(error));
            }

            let mut out = Packet::empty();
            // SAFETY: both packets are live and `out` owns nothing yet.
            unsafe { ffi::av_packet_move_ref(out.as_mut_ptr(), packet) };
            out.set_stream(0);
            out.set_time_base(NS_TIME_BASE);
            self.release_encoded();
            let delivered = sink(&out);
            drop(out);
            if let Err(error) = delivered {
                break Err(EncodeError::Mux(error));
            }
        };

        // SAFETY: the packet was allocated above and is still owned here.
        unsafe { ffi::av_packet_free(&mut packet) };
        if result.is_ok() && self.flushed {
            // After a flush nothing is left inside the encoder, so a surface
            // still in flight is one that never became a packet.
            self.release_all();
        }
        result
    }

    fn stream_params(&self) -> &ffmpeg::codec::Parameters {
        &self.params
    }

    fn request_keyframe(&mut self) {
        self.force_keyframe = true;
    }

    fn flush(&mut self) -> Result<(), EncodeError> {
        // Sending a null frame puts the encoder into flushing mode: every frame
        // still inside it comes out as packets. Without this the tail of a
        // recording would be silently missing.
        loop {
            // SAFETY: the context is open; a null frame is the documented flush.
            let sent = unsafe { ffi::avcodec_send_frame(self.ctx, ptr::null()) };
            if sent >= 0 {
                self.flushed = true;
                return Ok(());
            }
            let error = ffmpeg::Error::from(sent);
            if !is_eagain(error) {
                return Err(EncodeError::Ffmpeg(error));
            }
            if self.stash_ready()? == 0 {
                return Err(EncodeError::Ffmpeg(error));
            }
        }
    }
}

impl D3d11Encoder {
    /// Reject a handle this encoder cannot encode.
    fn check(&self, handle: &FrameHandle) -> Result<(), EncodeError> {
        if handle.format != self.format {
            return Err(EncodeError::FrameFormat {
                expected: self.format,
                got: handle.format,
            });
        }
        if handle.width != self.width || handle.height != self.height {
            return Err(EncodeError::Frame {
                width: handle.width,
                height: handle.height,
            });
        }
        if handle.device != self.device_raw {
            return Err(EncodeError::DeviceMismatch);
        }
        Ok(())
    }

    /// Free the surface of the oldest frame, which has just become a packet.
    ///
    /// Packets leave the encoder in submission order because `max_b_frames` is
    /// zero, so the front of the queue is always the frame just encoded.
    fn release_encoded(&mut self) {
        if let Some(surface) = self.inflight.pop_front() {
            self.pool.release(&surface);
        }
    }

    /// Free every surface still in flight, after a flush has drained them all.
    fn release_all(&mut self) {
        while let Some(surface) = self.inflight.pop_front() {
            self.pool.release(&surface);
        }
    }

    /// Move every packet the encoder has ready into the pending queue.
    ///
    /// Returns how many were taken; the caller uses that to decide whether a
    /// refused frame can be retried or whether the encoder is genuinely stuck.
    fn stash_ready(&mut self) -> Result<usize, EncodeError> {
        // SAFETY: the allocator returns a packet this call owns.
        let mut packet = unsafe { ffi::av_packet_alloc() };
        if packet.is_null() {
            return Err(EncodeError::Ffmpeg(ffmpeg::Error::Unknown));
        }

        let mut stashed = 0;
        let result = loop {
            // SAFETY: the context is open and `packet` is a live packet the
            // receive call unrefs before filling.
            let received = unsafe { ffi::avcodec_receive_packet(self.ctx, packet) };
            if received < 0 {
                let error = ffmpeg::Error::from(received);
                if is_drained(error) {
                    break Ok(stashed);
                }
                break Err(EncodeError::Ffmpeg(error));
            }

            let mut out = Packet::empty();
            // SAFETY: both packets are live and `out` owns nothing yet.
            unsafe { ffi::av_packet_move_ref(out.as_mut_ptr(), packet) };
            out.set_stream(0);
            out.set_time_base(NS_TIME_BASE);
            self.release_encoded();
            self.pending.push_back(out);
            stashed += 1;
        };

        // SAFETY: the packet was allocated above and is still owned here.
        unsafe { ffi::av_packet_free(&mut packet) };
        result
    }
}

/// Whether libavcodec is simply out of packets for now.
fn is_drained(error: ffmpeg::Error) -> bool {
    matches!(error, ffmpeg::Error::Eof) || is_eagain(error)
}

/// Whether sending was refused because the encoder's queue is full.
fn is_eagain(error: ffmpeg::Error) -> bool {
    matches!(error, ffmpeg::Error::Other { errno } if errno == ffmpeg::error::EAGAIN)
}

/// The destructor for a frame's owner: nothing is left to do but drop the box.
///
/// # Safety
/// `opaque` must be the pointer `Box::into_raw` returned for the owner type.
unsafe extern "C" fn free_owner(opaque: *mut c_void, _data: *mut u8) {
    if !opaque.is_null() {
        drop(Box::from_raw(
            opaque.cast::<Option<Arc<dyn Any + Send + Sync>>>(),
        ));
    }
}

/// Set one private encoder option, ignoring allocation failure the way FFmpeg
/// itself does: a missing option only costs the default.
fn set_option(options: &mut *mut ffi::AVDictionary, key: &str, value: &str) {
    let key = CString::new(key).expect("option names have no NUL");
    let value = CString::new(value).expect("option values have no NUL");
    // SAFETY: both strings are NUL-terminated and live for the call; the
    // dictionary is freed by the caller.
    unsafe {
        let _ = ffi::av_dict_set(options, key.as_ptr(), value.as_ptr(), 0);
    }
}

/// Vendor-specific private encoder options parameterized by [`EncoderLoad`].
pub(crate) fn vendor_options(
    kind: EncoderKind,
    load: EncoderLoad,
) -> Vec<(&'static str, &'static str)> {
    if kind.is_nvenc() {
        let mut opts = vec![("forced-idr", "1"), ("rc", "vbr"), ("surfaces", "12")];
        match load {
            EncoderLoad::Light => {
                opts.extend([("preset", "p1"), ("tune", "ull"), ("multipass", "disabled")]);
            }
            EncoderLoad::Balanced => {
                opts.extend([("preset", "p4"), ("tune", "ll"), ("multipass", "disabled")]);
            }
            EncoderLoad::Quality => {
                opts.extend([("preset", "p6"), ("tune", "hq"), ("multipass", "qres")]);
            }
        }
        opts
    } else if kind.is_amf() {
        let mut opts = vec![("usage", "lowlatency"), ("rc", "vbr_latency")];
        let quality = match load {
            EncoderLoad::Light => "speed",
            EncoderLoad::Balanced => "balanced",
            EncoderLoad::Quality => "quality",
        };
        opts.push(("quality", quality));
        opts
    } else if kind.is_qsv() {
        let mut opts = vec![("async_depth", "2"), ("forced_idr", "1")];
        let preset = match load {
            EncoderLoad::Light => "veryfast",
            EncoderLoad::Balanced => "balanced",
            EncoderLoad::Quality => "slow",
        };
        opts.push(("preset", preset));
        opts
    } else {
        Vec::new()
    }
}

impl Drop for D3d11Encoder {
    fn drop(&mut self) {
        // SAFETY: each pointer either is null or owns the reference it holds.
        // Freeing the codec context first releases its frame-context reference.
        unsafe {
            if !self.ctx.is_null() {
                ffi::avcodec_free_context(&mut self.ctx);
            }
            if !self.qsv_frames.is_null() {
                ffi::av_buffer_unref(&mut self.qsv_frames);
            }
            if !self.qsv_device.is_null() {
                ffi::av_buffer_unref(&mut self.qsv_device);
            }
            if !self.frames.is_null() {
                ffi::av_buffer_unref(&mut self.frames);
            }
            if !self.device.is_null() {
                ffi::av_buffer_unref(&mut self.device);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendor_options_map_load_presets_for_nvenc_amf_and_qsv() {
        let nv_light = vendor_options(EncoderKind::HevcNvenc, EncoderLoad::Light);
        assert!(nv_light.contains(&("preset", "p1")));
        assert!(nv_light.contains(&("tune", "ull")));

        let nv_bal = vendor_options(EncoderKind::Av1Nvenc, EncoderLoad::Balanced);
        assert!(nv_bal.contains(&("preset", "p4")));
        assert!(nv_bal.contains(&("tune", "ll")));

        let nv_q = vendor_options(EncoderKind::H264Nvenc, EncoderLoad::Quality);
        assert!(nv_q.contains(&("preset", "p6")));
        assert!(nv_q.contains(&("multipass", "qres")));

        let amf_light = vendor_options(EncoderKind::Av1Amf, EncoderLoad::Light);
        assert!(amf_light.contains(&("usage", "lowlatency")));
        assert!(amf_light.contains(&("quality", "speed")));

        let amf_bal = vendor_options(EncoderKind::HevcAmf, EncoderLoad::Balanced);
        assert!(amf_bal.contains(&("quality", "balanced")));

        let amf_q = vendor_options(EncoderKind::H264Amf, EncoderLoad::Quality);
        assert!(amf_q.contains(&("quality", "quality")));

        let qsv_light = vendor_options(EncoderKind::H264Qsv, EncoderLoad::Light);
        assert!(qsv_light.contains(&("preset", "veryfast")));

        let qsv_bal = vendor_options(EncoderKind::HevcQsv, EncoderLoad::Balanced);
        assert!(qsv_bal.contains(&("preset", "balanced")));

        let qsv_q = vendor_options(EncoderKind::Av1Qsv, EncoderLoad::Quality);
        assert!(qsv_q.contains(&("preset", "slow")));

        assert!(vendor_options(EncoderKind::H264X264Sdr, EncoderLoad::Balanced).is_empty());
    }
}
