//! One capture session on one display, handing back GPU textures.
//!
//! Capture goes through Windows Graphics Capture: bloop asks the compositor for
//! the display's frames and never touches the game process, so there is no
//! injection, no hooking, and nothing for an anti-cheat to object to.
//!
//! The frame pool is free-threaded, which means the capture callback and the
//! encoder can live on different threads without the session needing its own
//! thread and message pump.

use std::thread;
use std::time::Duration;

use windows::core::{factory, Interface};
use windows::Foundation::TimeSpan;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::SizeInt32;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

use crate::device::DeviceHandle;
use crate::display::{output_desc, DisplayInfo};
use crate::PlatformError;

/// How long `next_frame` waits before asking the pool again.
const POLL_INTERVAL: Duration = Duration::from_millis(1);

/// A SystemRelativeTime tick is one hundred nanoseconds.
const NS_PER_TICK: i64 = 100;

/// A frame handed over by the capture session.
///
/// The texture stays alive for as long as this value does, so the encoder must
/// be done with it before the frame is dropped.
pub struct CapturedFrame {
    /// Presentation time in nanoseconds, from the frame's system-relative time.
    pub pts_ns: i64,
    /// Capture width in pixels.
    pub width: u32,
    /// Capture height in pixels, which is the whole display, not the content.
    pub height: u32,
    texture: ID3D11Texture2D,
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
        session.StartCapture().map_err(capture_error)?;

        Ok(Self {
            _item: item,
            _device: device.d3d_device().clone(),
            pool,
            session,
            display,
        })
    }

    /// Take the newest frame if one is ready right now, without waiting.
    pub fn try_next_frame(&self) -> Result<Option<CapturedFrame>, PlatformError> {
        match self.pool.TryGetNextFrame() {
            Ok(frame) => self.describe(frame).map(Some),
            Err(_) => Ok(None),
        }
    }

    /// The next presented frame, waiting until the compositor produces one.
    pub fn next_frame(&self) -> Result<CapturedFrame, PlatformError> {
        loop {
            if let Some(frame) = self.try_next_frame()? {
                return Ok(frame);
            }
            thread::sleep(POLL_INTERVAL);
        }
    }

    /// The display this session is capturing, colour space included.
    pub fn display(&self) -> &DisplayInfo {
        &self.display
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
        })
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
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
