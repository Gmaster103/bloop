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

use bloop_core::encode::FrameHandle;
use windows::core::{factory, IInspectable, Interface};
use windows::Foundation::TimeSpan;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11Texture2D, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

use crate::display::{output_desc, DisplayInfo};
use crate::PlatformError;

/// How long `next_frame` waits before asking the pool again.
const POLL_INTERVAL: Duration = Duration::from_millis(1);

/// A SystemRelativeTime tick is one hundred nanoseconds.
const NS_PER_TICK: i64 = 100;

/// A frame handed over by the capture session.
///
/// The texture behind `handle` stays alive for as long as this value does, so
/// the encoder must be done with it before the frame is dropped.
pub struct CapturedFrame {
    /// The GPU texture, described without naming a Windows type.
    pub handle: FrameHandle,
    /// Presentation time in nanoseconds, from the frame's system-relative time.
    pub pts_ns: i64,
    /// Holds the texture alive for as long as the handle is valid.
    _owner: Option<ID3D11Texture2D>,
}

impl std::fmt::Debug for CapturedFrame {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CapturedFrame")
            .field("pts_ns", &self.pts_ns)
            .field("width", &self.handle.width)
            .field("height", &self.handle.height)
            .finish_non_exhaustive()
    }
}

/// A live capture session on one display.
pub struct CaptureSession {
    /// Kept alive for the lifetime of the session; WGC owns it past here.
    _item: GraphicsCaptureItem,
    /// The device every captured texture belongs to. Encoders must use it too,
    /// otherwise the texture is unusable to them.
    device: ID3D11Device,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    display: DisplayInfo,
}

impl CaptureSession {
    /// Start capturing `display_id`, buffering `pool_frames` frames.
    ///
    /// `pool_frames` of two or more keeps encoding from being the bottleneck at
    /// the price of a frame of latency; the caller decides.
    pub fn start(display_id: u32, pool_frames: i32) -> Result<Self, PlatformError> {
        let (desc, display) = match crate::display::find(display_id) {
            Some(found) => found,
            None if output_desc(display_id).is_some() => {
                return Err(PlatformError::ColourUnreadable)
            }
            None => return Err(PlatformError::NoSuchDisplay),
        };

        let (d3d_device, device) = create_device()?;
        let item = capture_item(desc.Monitor)?;

        let size = SizeInt32 {
            Width: display.width as i32,
            Height: display.height as i32,
        };

        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            pool_frames.max(2),
            size,
        )
        .map_err(capture_error)?;

        let session = pool.CreateCaptureSession(&item).map_err(capture_error)?;
        session.StartCapture().map_err(capture_error)?;

        Ok(Self {
            _item: item,
            device: d3d_device,
            pool,
            session,
            display,
        })
    }

    /// The next presented frame, waiting until the compositor produces one.
    pub fn next_frame(&self) -> Result<CapturedFrame, PlatformError> {
        loop {
            match self.pool.TryGetNextFrame() {
                Ok(frame) => return self.describe(frame),
                Err(_) => thread::sleep(POLL_INTERVAL),
            }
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

        let surface = frame.Surface().map_err(capture_error)?;
        let access: windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess =
            surface.cast().map_err(capture_error)?;
        // SAFETY: the surface really does wrap a D3D11 texture; that is the only
        // interface WGC hands out.
        let texture: ID3D11Texture2D = unsafe { access.GetInterface() }.map_err(capture_error)?;

        let handle = FrameHandle {
            raw: texture.as_raw(),
            device: self.device.as_raw(),
            width: self.display.width,
            height: self.display.height,
        };

        Ok(CapturedFrame {
            handle,
            pts_ns,
            _owner: Some(texture),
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

/// A D3D11 device with BGRA support, so WGC can hand us its frames.
fn create_device() -> Result<(ID3D11Device, IDirect3DDevice), PlatformError> {
    let mut device: Option<ID3D11Device> = None;
    let mut context = None;

    // SAFETY: every out-parameter is a valid pointer to an Option the call
    // fills in, and the feature-level list is omitted on purpose so the driver
    // picks.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .map_err(capture_error)?;
    }

    let d3d11_device = device.ok_or(PlatformError::CaptureUnavailable)?;
    let dxgi_device: IDXGIDevice = d3d11_device.cast().map_err(capture_error)?;

    // SAFETY: `dxgi_device` is a live IDXGIDevice; the returned inspectable is
    // the WinRT projection of the same device.
    let inspectable: IInspectable =
        unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }.map_err(capture_error)?;

    let rt_device: IDirect3DDevice = inspectable.cast().map_err(capture_error)?;
    Ok((d3d11_device, rt_device))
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
