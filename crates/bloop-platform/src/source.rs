//! Live display capture source: WGC frames converted on the GPU into the
//! encoder's 4:2:0 format on a dedicated high-priority capture thread.
//!
//! Decoupling WGC + GPU conversion from the encode/mux thread keeps WGC's frame
//! pool drained even when a game saturates the GPU 3D engine or NVENC stalls.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::Interface;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIFactory1, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
};
use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONEAREST};

use bloop_core::clock::FramePacer;
use bloop_core::color::ColorInfo;
use bloop_core::encode::{Frame, FrameHandle, GpuFormat};
use bloop_core::pipeline::{FrameSource, FrameSourceError};
use bloop_core::screenshot::CapturedStill;

use crate::capture::{CaptureSession, CapturedFrame};
use crate::convert::{Converter, DxgiInput};
use crate::device::DeviceHandle;
use crate::display::DisplayInfo;
use crate::screenshot::{readback_still_cached, StagingCache};
use crate::PlatformError;

/// Default peak luminance when an HDR display does not specify one.
const DEFAULT_PEAK_NITS: f32 = 1000.0;
/// Minimum interval between display colour-space polls.
const COLOR_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Fallback full display check interval even when `IDXGIFactory1::IsCurrent` is true.
const FULL_COLOR_POLL_INTERVAL: Duration = Duration::from_secs(5);
/// Minimum interval between non-blocking health samples on the capture worker.
const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// Number of frames buffered in WGC's frame pool.
const WGC_POOL_FRAMES: i32 = 6;
/// Maximum converted frames queued between the capture worker and encode loop.
const MAX_QUEUED_FRAMES: usize = 8;

type StillReplySender = mpsc::Sender<Result<Option<CapturedStill>, FrameSourceError>>;
type SessionNotifier = Arc<(Mutex<bool>, Condvar)>;

struct SharedState {
    color: Mutex<ColorInfo>,
    display_info: Mutex<DisplayInfo>,
    display_size: Mutex<(u32, u32)>,
    queue: Mutex<VecDeque<Frame>>,
    frame_ready: Condvar,
    error: Mutex<Option<FrameSourceError>>,
    pre_dropped: AtomicU64,
    queue_dropped: AtomicU64,
    latest_health: Mutex<Option<Vec<u8>>>,
    latest_preview: Mutex<Option<(u32, u32, Vec<u8>)>>,
    preview_requested: AtomicBool,
    still_req: Mutex<Option<StillReplySender>>,
    session_notifier: Mutex<Option<SessionNotifier>>,
}

/// A [`FrameSource`] backed by Windows Graphics Capture and GPU shaders/VideoProcessor.
pub struct CaptureSource {
    device: DeviceHandle,
    shared: Arc<SharedState>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureTargetKind {
    Display(u32),
    Window { hwnd: isize },
}

impl CaptureSource {
    /// Start capturing `display_id` at full resolution (`scale = 1.0`).
    pub fn start(display_id: u32, cap_fps: Option<u32>) -> Result<Self, PlatformError> {
        Self::start_with_scale(display_id, cap_fps, 1.0)
    }

    /// Start capturing `display_id` on a dedicated high-priority worker thread,
    /// optionally scaling output on the GPU (`resolution_scale` in `0.5..=1.0`).
    pub fn start_with_scale(
        display_id: u32,
        cap_fps: Option<u32>,
        resolution_scale: f32,
    ) -> Result<Self, PlatformError> {
        Self::start_target(
            CaptureTargetKind::Display(display_id),
            display_id,
            cap_fps,
            resolution_scale,
        )
    }

    /// Start capturing a single window `hwnd` via WGC `CreateForWindow`,
    /// optionally scaling output on the GPU (`resolution_scale` in `0.5..=1.0`).
    pub fn start_window(
        hwnd: isize,
        cap_fps: Option<u32>,
        resolution_scale: f32,
    ) -> Result<Self, PlatformError> {
        if !crate::capture::is_window_alive(hwnd) {
            return Err(PlatformError::WindowClosed);
        }
        // SAFETY: `hwnd` was verified live above.
        let monitor = unsafe { MonitorFromWindow(HWND(hwnd as *mut _), MONITOR_DEFAULTTONEAREST) };
        let display_id = crate::display::display_id_for_hmonitor(monitor).unwrap_or(0);
        Self::start_target(
            CaptureTargetKind::Window { hwnd },
            display_id,
            cap_fps,
            resolution_scale,
        )
    }

    fn start_target(
        target: CaptureTargetKind,
        device_display_id: u32,
        cap_fps: Option<u32>,
        resolution_scale: f32,
    ) -> Result<Self, PlatformError> {
        let device = DeviceHandle::for_display(device_display_id)?;
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<Arc<SharedState>, PlatformError>>(1);
        let stop = Arc::new(AtomicBool::new(false));
        let safe_scale = if resolution_scale.is_finite() {
            resolution_scale.clamp(0.5, 1.0)
        } else {
            1.0
        };

        let worker_device = device.clone();
        let worker_stop = Arc::clone(&stop);
        let worker = thread::Builder::new()
            .name("bloop-wgc-capture".to_string())
            .spawn(move || {
                run_capture_worker(
                    worker_device,
                    target,
                    cap_fps,
                    safe_scale,
                    worker_stop,
                    ready_tx,
                );
            })
            .map_err(|_| PlatformError::CaptureUnavailable)?;

        let shared = match ready_rx.recv() {
            Ok(Ok(shared)) => shared,
            Ok(Err(err)) => {
                stop.store(true, Ordering::Release);
                let _ = worker.join();
                return Err(err);
            }
            Err(_) => {
                stop.store(true, Ordering::Release);
                let _ = worker.join();
                return Err(PlatformError::CaptureUnavailable);
            }
        };

        Ok(Self {
            device,
            shared,
            stop,
            worker: Some(worker),
        })
    }

    /// The D3D11 device shared by capture, conversion and encoding.
    pub fn device(&self) -> DeviceHandle {
        self.device.clone()
    }

    /// Resolved display metadata for the active capture session.
    pub fn display_info(&self) -> DisplayInfo {
        self.shared
            .display_info
            .lock()
            .expect("display_info lock")
            .clone()
    }

    /// Width and height of the frames this source produces.
    pub fn display_size(&self) -> (u32, u32) {
        *self.shared.display_size.lock().expect("display_size lock")
    }
}

impl Drop for CaptureSource {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        wake_session(&self.shared);
        self.shared.frame_ready.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl FrameSource for CaptureSource {
    fn display_color(&self) -> ColorInfo {
        *self.shared.color.lock().expect("color lock")
    }

    fn next_frame(&self) -> Result<Option<Frame>, FrameSourceError> {
        let mut queue = self.shared.queue.lock().expect("queue lock");
        if let Some(frame) = queue.pop_front() {
            return Ok(Some(frame));
        }
        if let Some(err) = *self.shared.error.lock().expect("error lock") {
            return Err(err);
        }
        Ok(None)
    }

    fn health_sample(&self) -> Option<Vec<u8>> {
        self.shared
            .latest_health
            .lock()
            .expect("latest_health lock")
            .take()
    }

    fn take_dropped_before_delivery(&self) -> u64 {
        self.shared.pre_dropped.swap(0, Ordering::AcqRel)
    }

    fn take_queue_dropped(&self) -> u64 {
        self.shared.queue_dropped.swap(0, Ordering::AcqRel)
    }

    fn capture_still(&self) -> Result<Option<CapturedStill>, FrameSourceError> {
        let (tx, rx) = mpsc::channel();
        {
            let mut slot = self.shared.still_req.lock().expect("still_req lock");
            *slot = Some(tx);
        }
        wake_session(&self.shared);
        rx.recv_timeout(Duration::from_secs(2))
            .map_err(|_| FrameSourceError::Unavailable)?
    }

    fn preview_frame(&self) -> Option<(u32, u32, Vec<u8>)> {
        self.shared.preview_requested.store(true, Ordering::Release);
        self.shared
            .latest_preview
            .lock()
            .expect("latest_preview lock")
            .take()
    }

    fn display_refresh_hz(&self) -> u32 {
        self.shared
            .display_info
            .lock()
            .expect("display_info lock")
            .refresh_hz
    }

    fn wait_for_frame(&self, timeout: Duration) {
        let guard = self.shared.queue.lock().expect("queue lock");
        if !guard.is_empty() || self.shared.error.lock().expect("error lock").is_some() {
            return;
        }
        let _ = self
            .shared
            .frame_ready
            .wait_timeout_while(guard, timeout, |q| {
                q.is_empty()
                    && !self.stop.load(Ordering::Acquire)
                    && self.shared.error.lock().expect("error lock").is_none()
            });
    }
}

struct WorkerState {
    target: CaptureTargetKind,
    resolution_scale: f32,
    session: CaptureSession,
    color: ColorInfo,
    sdr_white_nits: Option<f32>,
    display_size: (u32, u32),
    last_color_check: Instant,
    last_full_color_check: Instant,
    dxgi_factory: Option<IDXGIFactory1>,
    converter: Option<Converter>,
    size: Option<(u32, u32)>,
    pacer: FramePacer,
    health_primed: bool,
    last_health_sample: Instant,
    held: Option<CapturedFrame>,
    readback_staging: StagingCache,
}

fn open_session(
    device: &DeviceHandle,
    target: CaptureTargetKind,
) -> Result<CaptureSession, PlatformError> {
    match target {
        CaptureTargetKind::Display(display_id) => {
            CaptureSession::start(device, display_id, WGC_POOL_FRAMES)
        }
        CaptureTargetKind::Window { hwnd } => {
            CaptureSession::start_window(device, hwnd, WGC_POOL_FRAMES)
        }
    }
}

fn run_capture_worker(
    device: DeviceHandle,
    target: CaptureTargetKind,
    cap_fps: Option<u32>,
    resolution_scale: f32,
    stop: Arc<AtomicBool>,
    ready_tx: mpsc::SyncSender<Result<Arc<SharedState>, PlatformError>>,
) {
    crate::system::elevate_capture_thread();

    let session = match open_session(&device, target) {
        Ok(s) => s,
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            return;
        }
    };

    let display = session.display().clone();
    let color = display.color;
    let sdr_white_nits = display.sdr_white_nits;
    let display_size = (display.width, display.height);
    let notifier = session.notifier();

    let shared = Arc::new(SharedState {
        color: Mutex::new(color),
        display_info: Mutex::new(display),
        display_size: Mutex::new(display_size),
        queue: Mutex::new(VecDeque::with_capacity(MAX_QUEUED_FRAMES)),
        frame_ready: Condvar::new(),
        error: Mutex::new(None),
        pre_dropped: AtomicU64::new(0),
        queue_dropped: AtomicU64::new(0),
        latest_health: Mutex::new(None),
        latest_preview: Mutex::new(None),
        preview_requested: AtomicBool::new(false),
        still_req: Mutex::new(None),
        session_notifier: Mutex::new(Some(notifier)),
    });

    if ready_tx.send(Ok(Arc::clone(&shared))).is_err() {
        return;
    }

    // SAFETY: creating a read-only DXGI factory for `IsCurrent()` checks.
    let dxgi_factory = unsafe { CreateDXGIFactory1::<IDXGIFactory1>().ok() };
    let now = Instant::now();
    let mut state = WorkerState {
        target,
        resolution_scale,
        session,
        color,
        sdr_white_nits,
        display_size,
        last_color_check: now,
        last_full_color_check: now,
        dxgi_factory,
        converter: None,
        size: None,
        pacer: FramePacer::new(cap_fps),
        health_primed: false,
        last_health_sample: now,
        held: None,
        readback_staging: StagingCache::default(),
    };

    while !stop.load(Ordering::Acquire) {
        if let CaptureTargetKind::Window { hwnd } = state.target {
            if !crate::capture::is_window_alive(hwnd) {
                *shared.error.lock().expect("error lock") = Some(FrameSourceError::WindowClosed);
                shared.frame_ready.notify_all();
                return;
            }
            if crate::capture::is_window_minimized(hwnd) {
                thread::sleep(Duration::from_millis(50));
                continue;
            }
        }
        poll_display_changes(&device, &mut state, &shared);
        handle_pending_still(&device, &mut state, &shared);

        let mut drained_any = false;
        loop {
            if stop.load(Ordering::Acquire) {
                break;
            }
            match state.session.try_next_frame() {
                Ok(Some(captured)) => {
                    drained_any = true;
                    if let Err(err) = process_captured_frame(&device, captured, &mut state, &shared)
                    {
                        *shared.error.lock().expect("error lock") = Some(source_error(err));
                        shared.frame_ready.notify_all();
                        return;
                    }
                    handle_pending_still(&device, &mut state, &shared);
                }
                Ok(None) => break,
                Err(PlatformError::ContentSize) => {
                    if let Err(err) = restart_session(&device, &mut state, &shared) {
                        *shared.error.lock().expect("error lock") = Some(source_error(err));
                        shared.frame_ready.notify_all();
                        return;
                    }
                    break;
                }
                Err(err) => {
                    *shared.error.lock().expect("error lock") = Some(source_error(err));
                    shared.frame_ready.notify_all();
                    return;
                }
            }
        }

        if !drained_any && !stop.load(Ordering::Acquire) {
            state.session.wait_for_frame(Duration::from_millis(15));
        }
    }
}

fn process_captured_frame(
    device: &DeviceHandle,
    captured: CapturedFrame,
    state: &mut WorkerState,
    shared: &SharedState,
) -> Result<(), PlatformError> {
    let color = state.color;
    let frame_size = (captured.width, captured.height);

    if state.size != Some(frame_size) {
        rebuild_converter(device, state, color, frame_size)?;
        *shared.display_size.lock().expect("display_size lock") = frame_size;
    }

    if !state.pacer.allow(captured.pts_ns) {
        shared.pre_dropped.fetch_add(1, Ordering::Relaxed);
        return Ok(());
    }

    let format = GpuFormat::for_color(&color);
    let converter = state
        .converter
        .as_mut()
        .expect("converter is initialized before conversion");
    let converted = converter.convert(captured.texture())?;
    // Kick off GPU execution immediately instead of letting commands pile up.
    // SAFETY: immediate context is protected by `ID3D10Multithread`.
    unsafe {
        device.context().Flush();
    }

    let pts_ns = captured.pts_ns;
    state.held = Some(captured);

    if let Some(held) = state.held.as_ref() {
        if !state.health_primed {
            state.health_primed = true;
            state.last_health_sample = Instant::now();
            if let Ok(sample) = converter.sample_health(held.texture()) {
                *shared.latest_health.lock().expect("latest_health lock") = Some(sample);
            }
        } else if state.last_health_sample.elapsed() >= HEALTH_POLL_INTERVAL {
            state.last_health_sample = Instant::now();
            if let Ok(Some(sample)) = converter.sample_health_nonblocking(held.texture()) {
                *shared.latest_health.lock().expect("latest_health lock") = Some(sample);
            }
        }

        if shared.preview_requested.swap(false, Ordering::AcqRel) {
            if let Ok(Some(bytes)) = converter.sample_preview(held.texture()) {
                *shared.latest_preview.lock().expect("latest_preview lock") = Some((
                    crate::convert::PREVIEW_WIDTH,
                    crate::convert::PREVIEW_HEIGHT,
                    bytes,
                ));
            }
        }
    }

    let out_size = converter.output_size();
    let frame = Frame {
        pts_ns,
        handle: FrameHandle {
            raw: converted.as_raw(),
            device: device.pointer(),
            width: out_size.0,
            height: out_size.1,
            format,
            owner: Some(converted.into_owner()),
        },
    };

    {
        let mut queue = shared.queue.lock().expect("queue lock");
        while queue.len() >= MAX_QUEUED_FRAMES {
            queue.pop_front();
            shared.queue_dropped.fetch_add(1, Ordering::Relaxed);
        }
        queue.push_back(frame);
    }
    shared.frame_ready.notify_one();
    Ok(())
}

fn poll_display_changes(
    device: &DeviceHandle,
    state: &mut WorkerState,
    shared: &SharedState,
) {
    if state.last_color_check.elapsed() < COLOR_POLL_INTERVAL {
        return;
    }
    state.last_color_check = Instant::now();
    // SAFETY: `IsCurrent` is a lightweight flag read on the DXGI factory.
    let factory_current = state
        .dxgi_factory
        .as_ref()
        .is_some_and(|f| unsafe { f.IsCurrent().as_bool() });
    if factory_current
        && state.last_full_color_check.elapsed() < FULL_COLOR_POLL_INTERVAL
        && matches!(state.target, CaptureTargetKind::Display(_))
    {
        return;
    }
    // SAFETY: refreshes the DXGI factory for subsequent `IsCurrent()` checks.
    state.dxgi_factory = unsafe { CreateDXGIFactory1::<IDXGIFactory1>().ok() };
    state.last_full_color_check = Instant::now();
    match state.target {
        CaptureTargetKind::Display(display_id) => {
            if let Some((new_color, new_size)) = crate::display::color_and_size(display_id) {
                if new_color != state.color || new_size != state.display_size {
                    let _ = restart_session(device, state, shared);
                }
            }
        }
        CaptureTargetKind::Window { hwnd } => {
            if !crate::capture::is_window_alive(hwnd) {
                return;
            }
            // SAFETY: `hwnd` was verified live above.
            let monitor = unsafe { MonitorFromWindow(HWND(hwnd as *mut _), MONITOR_DEFAULTTONEAREST) };
            if let Some((_, info)) = crate::display::find_by_hmonitor(monitor) {
                if info.color != state.color {
                    let _ = restart_session(device, state, shared);
                }
            }
        }
    }
}

fn handle_pending_still(device: &DeviceHandle, state: &mut WorkerState, shared: &SharedState) {
    let req = shared.still_req.lock().expect("still_req lock").take();
    let Some(reply) = req else {
        return;
    };
    let res = match state.held.as_ref() {
        Some(held) => readback_still_cached(
            device,
            held,
            state.color,
            state.sdr_white_nits,
            &mut state.readback_staging,
        )
        .map(Some)
        .map_err(source_error),
        None => Ok(None),
    };
    let _ = reply.send(res);
}

fn wake_session(shared: &SharedState) {
    if let Some(notifier) = shared
        .session_notifier
        .lock()
        .expect("session_notifier lock")
        .as_ref()
    {
        if let Ok(mut ready) = notifier.0.lock() {
            *ready = true;
            notifier.1.notify_one();
        }
    }
}

/// Restart the WGC capture session after a display mode, resize, or colour change.
fn restart_session(
    device: &DeviceHandle,
    state: &mut WorkerState,
    shared: &SharedState,
) -> Result<(), PlatformError> {
    let new_session = open_session(device, state.target)?;
    let display = new_session.display().clone();
    let notifier = new_session.notifier();

    state.color = display.color;
    state.sdr_white_nits = display.sdr_white_nits;
    state.display_size = (display.width, display.height);
    state.session = new_session;
    state.converter = None;
    state.size = None;
    state.pacer.reset();
    state.health_primed = false;
    state.held = None;
    state.readback_staging.clear();

    {
        let mut queue = shared.queue.lock().expect("queue lock");
        queue.clear();
    }
    *shared.color.lock().expect("color lock") = display.color;
    *shared.display_size.lock().expect("display_size lock") = (display.width, display.height);
    *shared.display_info.lock().expect("display_info lock") = display;
    *shared
        .session_notifier
        .lock()
        .expect("session_notifier lock") = Some(notifier);
    Ok(())
}

/// Build or rebuild the GPU converter for `color`, `frame_size`, and `resolution_scale`.
fn rebuild_converter(
    device: &DeviceHandle,
    state: &mut WorkerState,
    color: ColorInfo,
    frame_size: (u32, u32),
) -> Result<(), PlatformError> {
    let peak_nits = color.peak_nits.unwrap_or(DEFAULT_PEAK_NITS);
    let dst_size =
        crate::convert::scaled_dimensions(frame_size.0, frame_size.1, state.resolution_scale);
    state.converter = Some(Converter::new_scaled(
        device,
        converter_input(&color),
        GpuFormat::for_color(&color),
        frame_size.0,
        frame_size.1,
        dst_size.0,
        dst_size.1,
        peak_nits,
    )?);
    state.size = Some(frame_size);
    Ok(())
}

/// Accept `ContentSize` only when it is positive and fits inside `pool`.
///
/// Pixels outside `ContentSize` are undefined and must never leak into frames or
/// health samples, and a smaller content region is cropped rather than
/// stretched.
pub(crate) fn content_size(pool: (u32, u32), content: Option<SizeInt32>) -> Option<(u32, u32)> {
    let content = content?;
    if content.Width <= 0 || content.Height <= 0 {
        return None;
    }
    let width = content.Width as u32;
    let height = content.Height as u32;
    if width > pool.0 || height > pool.1 {
        return None;
    }
    Some((width, height))
}

/// The WGC frame-pool format that preserves the display's colour range.
pub(crate) fn pool_format(color: &ColorInfo) -> DirectXPixelFormat {
    if color.is_hdr() {
        DirectXPixelFormat::R16G16B16A16Float
    } else {
        DirectXPixelFormat::B8G8R8A8UIntNormalized
    }
}

/// The converter input layout matching a display's colour space.
pub(crate) fn converter_input(color: &ColorInfo) -> DxgiInput {
    if color.is_hdr() {
        DxgiInput::ScrgbFp16
    } else {
        DxgiInput::SrgbBgra
    }
}

/// Map platform errors across the `FrameSource` boundary.
fn source_error(error: PlatformError) -> FrameSourceError {
    match error {
        PlatformError::WindowClosed => FrameSourceError::WindowClosed,
        PlatformError::Win(win)
            if win.code() == DXGI_ERROR_DEVICE_REMOVED || win.code() == DXGI_ERROR_DEVICE_RESET =>
        {
            FrameSourceError::DeviceLost
        }
        _ => FrameSourceError::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(width: i32, height: i32) -> SizeInt32 {
        SizeInt32 {
            Width: width,
            Height: height,
        }
    }

    #[test]
    fn content_size_never_stretches_and_refuses_impossible_frames() {
        assert_eq!(
            content_size((640, 360), Some(size(320, 180))),
            Some((320, 180))
        );
        assert_eq!(
            content_size((640, 360), Some(size(640, 360))),
            Some((640, 360))
        );
        assert_eq!(content_size((640, 360), Some(size(1000, 1000))), None);
        assert_eq!(content_size((640, 360), Some(size(0, 180))), None);
        assert_eq!(content_size((640, 360), None), None);
    }

    #[test]
    fn pool_format_follows_the_display() {
        assert_eq!(
            pool_format(&ColorInfo::sdr_709()),
            DirectXPixelFormat::B8G8R8A8UIntNormalized
        );
        assert_eq!(
            pool_format(&ColorInfo::hdr_pq_2020(1000.0)),
            DirectXPixelFormat::R16G16B16A16Float
        );
    }

    #[test]
    fn converter_input_follows_the_display() {
        assert!(matches!(
            converter_input(&ColorInfo::sdr_709()),
            DxgiInput::SrgbBgra
        ));
        assert!(matches!(
            converter_input(&ColorInfo::hdr_pq_2020(1000.0)),
            DxgiInput::ScrgbFp16
        ));
    }
}
