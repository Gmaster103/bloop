//! One capture session on one display, handing back GPU textures.
//!
//! Capture goes through Windows Graphics Capture: bloop asks the compositor for
//! the display's frames and never touches the game process, so there is no
//! injection, no hooking, and nothing for an anti-cheat to object to.
//!
//! The frame pool is free-threaded, which means the capture callback and the
//! encoder can live on different threads without the session needing its own
//! thread and message pump.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::core::{factory, IInspectable, Interface};
use windows::Foundation::{EventRegistrationToken, TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureAccess,
    GraphicsCaptureAccessKind, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::SizeInt32;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

use crate::device::DeviceHandle;
use crate::display::{output_desc, DisplayInfo};
use crate::PlatformError;

/// A SystemRelativeTime tick is one hundred nanoseconds.
const NS_PER_TICK: i64 = 100;

/// Whether new capture sessions ask Windows to draw its yellow capture border.
static BORDER_REQUIRED: AtomicBool = AtomicBool::new(true);

/// Choose whether capture sessions started from now on show the Windows capture
/// border. Hiding it needs Windows 11 / Windows 10 build 20348+; older builds keep it.
pub fn set_capture_border_required(required: bool) {
    BORDER_REQUIRED.store(required, Ordering::Relaxed);
}

/// The border preference new capture sessions will use.
pub fn capture_border_required() -> bool {
    BORDER_REQUIRED.load(Ordering::Relaxed)
}

/// Ask once per process for borderless capture access; unpackaged apps are
/// granted it silently on builds that support it.
fn request_borderless_access() {
    static REQUESTED: OnceLock<()> = OnceLock::new();
    REQUESTED.get_or_init(|| {
        if let Ok(op) =
            GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless)
        {
            let _ = op.get();
        }
    });
}

/// Apply the border preference; must run before `StartCapture`.
fn apply_border_preference(session: &GraphicsCaptureSession) {
    if capture_border_required() {
        return; // Windows default: border shown.
    }
    request_borderless_access();
    // IsBorderRequired lives on IGraphicsCaptureSession3; older Windows builds
    // lack it, so a failure simply leaves the border visible.
    let _ = session.SetIsBorderRequired(false);
}

/// A frame handed over by the capture session.
///
/// The texture and underlying WGC frame stay alive for as long as this value
/// does, so DWM cannot recycle the slot before GPU shaders finish reading it.
pub struct CapturedFrame {
    /// Presentation time in nanoseconds, from the frame's system-relative time.
    pub pts_ns: i64,
    /// Capture width in pixels.
    pub width: u32,
    /// Capture height in pixels, which is the whole display, not the content.
    pub height: u32,
    texture: ID3D11Texture2D,
    _frame: Direct3D11CaptureFrame,
}

impl Drop for CapturedFrame {
    fn drop(&mut self) {
        let _ = self._frame.Close();
    }
}

impl CapturedFrame {
    /// The WGC texture, valid for as long as this frame is alive.
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }
}

impl std::fmt::Debug for CapturedFrame {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CapturedFrame")
            .field("pts_ns", &self.pts_ns)
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// A live capture session on one display.
pub struct CaptureSession {
    /// Kept alive for the lifetime of the session; WGC owns it past here.
    _item: GraphicsCaptureItem,
    /// The device every captured texture belongs to. The session holds a clone
    /// so it can never outlive the device it hands frames out from.
    _device: ID3D11Device,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    display: DisplayInfo,
    arrived: Arc<(Mutex<bool>, Condvar)>,
    frame_arrived_token: Option<EventRegistrationToken>,
}

impl CaptureSession {
    /// Start capturing `display_id` on `device`, buffering `pool_frames` frames.
    ///
    /// `pool_frames` of two or more keeps encoding from being the bottleneck at
    /// the price of a frame of latency; the caller decides.
    pub fn start(
        device: &DeviceHandle,
        display_id: u32,
        pool_frames: i32,
    ) -> Result<Self, PlatformError> {
        let (desc, display) = match crate::display::find(display_id) {
            Some(found) => found,
            None if output_desc(display_id).is_some() => {
                return Err(PlatformError::ColourUnreadable)
            }
            None => return Err(PlatformError::NoSuchDisplay),
        };

        let item = capture_item(desc.Monitor)?;

        let size = SizeInt32 {
            Width: display.width as i32,
            Height: display.height as i32,
        };

        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            device.rt_device(),
            crate::source::pool_format(&display.color),
            pool_frames.max(2),
            size,
        )
        .map_err(capture_error)?;

        let session = pool.CreateCaptureSession(&item).map_err(capture_error)?;
        apply_border_preference(&session);

        let arrived = Arc::new((Mutex::new(false), Condvar::new()));
        let arrived_cb = Arc::clone(&arrived);
        let handler = TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
            move |_, _| {
                if let Ok(mut ready) = arrived_cb.0.lock() {
                    *ready = true;
                    arrived_cb.1.notify_one();
                }
                Ok(())
            },
        );
        let token = pool.FrameArrived(&handler).map_err(capture_error)?;
        if let Err(err) = session.StartCapture().map_err(capture_error) {
            let _ = pool.RemoveFrameArrived(token);
            return Err(err);
        }

        Ok(Self {
            _item: item,
            _device: device.d3d_device().clone(),
            pool,
            session,
            display,
            arrived,
            frame_arrived_token: Some(token),
        })
    }

    /// Take the newest frame if one is ready right now, without waiting.
    pub fn try_next_frame(&self) -> Result<Option<CapturedFrame>, PlatformError> {
        *self.arrived.0.lock().unwrap_or_else(|e| e.into_inner()) = false;
        match self.pool.TryGetNextFrame() {
            Ok(frame) => self.describe(frame).map(Some),
            Err(_) => Ok(None),
        }
    }

    /// Block until WGC signals `FrameArrived` or `timeout` elapses.
    pub fn wait_for_frame(&self, timeout: Duration) {
        let guard = self.arrived.0.lock().unwrap_or_else(|e| e.into_inner());
        let (mut guard, _) = self
            .arrived
            .1
            .wait_timeout_while(guard, timeout, |ready| !*ready)
            .unwrap_or_else(|e| e.into_inner());
        *guard = false;
    }

    /// Return a handle that can wake `wait_for_frame` from another thread.
    pub(crate) fn notifier(&self) -> Arc<(Mutex<bool>, Condvar)> {
        Arc::clone(&self.arrived)
    }

    /// The next presented frame, waiting until the compositor produces one.
    pub fn next_frame(&self) -> Result<CapturedFrame, PlatformError> {
        loop {
            if let Some(frame) = self.try_next_frame()? {
                return Ok(frame);
            }
            self.wait_for_frame(Duration::from_millis(16));
        }
    }

    /// The display this session is capturing, colour space included.
    pub fn display(&self) -> &DisplayInfo {
        &self.display
    }

    /// Start a temporary capture session, wait on `FrameArrived` for one frame,
    /// and return both the captured frame and its resolved `DisplayInfo`.
    pub fn start_and_capture_one_frame(
        device: &DeviceHandle,
        display_id: u32,
        timeout: Duration,
    ) -> Result<(CapturedFrame, DisplayInfo), PlatformError> {
        let session = Self::start_without_capturing(device, display_id, 2)?;
        let (tx, rx) = mpsc::sync_channel::<()>(1);
        let handler = TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
            move |_, _| {
                let _ = tx.try_send(());
                Ok(())
            },
        );
        let token = session.pool.FrameArrived(&handler).map_err(capture_error)?;
        let result = (|| {
            session.session.StartCapture().map_err(capture_error)?;
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(frame) = session.try_next_frame()? {
                    return Ok((frame, session.display.clone()));
                }
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return Err(PlatformError::CaptureUnavailable);
                };
                match rx.recv_timeout(remaining) {
                    Ok(()) => {}
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        return session
                            .try_next_frame()?
                            .map(|frame| (frame, session.display.clone()))
                            .ok_or(PlatformError::CaptureUnavailable);
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        return Err(PlatformError::CaptureUnavailable);
                    }
                }
            }
        })();
        let _ = session.pool.RemoveFrameArrived(token);
        result
    }

    fn start_without_capturing(
        device: &DeviceHandle,
        display_id: u32,
        pool_frames: i32,
    ) -> Result<Self, PlatformError> {
        let (desc, display) = match crate::display::find(display_id) {
            Some(found) => found,
            None if output_desc(display_id).is_some() => {
                return Err(PlatformError::ColourUnreadable)
            }
            None => return Err(PlatformError::NoSuchDisplay),
        };

        let item = capture_item(desc.Monitor)?;
        let size = SizeInt32 {
            Width: display.width as i32,
            Height: display.height as i32,
        };

        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            device.rt_device(),
            crate::source::pool_format(&display.color),
            pool_frames.max(2),
            size,
        )
        .map_err(capture_error)?;

        let session = pool.CreateCaptureSession(&item).map_err(capture_error)?;
        apply_border_preference(&session);
        Ok(Self {
            _item: item,
            _device: device.d3d_device().clone(),
            pool,
            session,
            display,
            arrived: Arc::new((Mutex::new(false), Condvar::new())),
            frame_arrived_token: None,
        })
    }

    /// Turn a captured frame into our own description of it.
    fn describe(&self, frame: Direct3D11CaptureFrame) -> Result<CapturedFrame, PlatformError> {
        let time: TimeSpan = frame.SystemRelativeTime().map_err(capture_error)?;
        let pts_ns = time.Duration * NS_PER_TICK;
        let (width, height) = crate::source::content_size(
            (self.display.width, self.display.height),
            frame.ContentSize().ok(),
        )
        .ok_or(PlatformError::ContentSize)?;

        let surface = frame.Surface().map_err(capture_error)?;
        let access: windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess =
            surface.cast().map_err(capture_error)?;
        // SAFETY: the surface really does wrap a D3D11 texture; that is the only
        // interface WGC hands out.
        let texture: ID3D11Texture2D = unsafe { access.GetInterface() }.map_err(capture_error)?;

        Ok(CapturedFrame {
            pts_ns,
            width,
            height,
            texture,
            _frame: frame,
        })
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        if let Some(token) = self.frame_arrived_token.take() {
            let _ = self.pool.RemoveFrameArrived(token);
        }
        // Stop delivering frames before the pool goes away; failures here only
        // mean the session was already closing.
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

/// Ask the compositor for a capture item covering one monitor.
fn capture_item(monitor: HMONITOR) -> Result<GraphicsCaptureItem, PlatformError> {
    if monitor.is_invalid() {
        return Err(PlatformError::CaptureUnavailable);
    }

    let interop =
        factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().map_err(capture_error)?;

    // SAFETY: `monitor` came from DXGI's own description of the output we are
    // capturing, so it names a real monitor.
    unsafe { interop.CreateForMonitor(monitor) }.map_err(capture_error)
}

/// Pass a Windows failure through rather than inventing a friendlier one.
fn capture_error(error: windows::core::Error) -> PlatformError {
    PlatformError::Win(error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_border_preference_toggles_cleanly() {
        let initial = capture_border_required();
        set_capture_border_required(false);
        assert!(!capture_border_required());
        set_capture_border_required(true);
        assert!(capture_border_required());
        set_capture_border_required(initial);
    }
}
