//! Live display capture source: WGC frames converted on the GPU into the
//! encoder's 4:2:0 format without leaving video memory.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use windows::core::Interface;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIFactory1, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
};

use bloop_core::clock::FramePacer;
use bloop_core::color::ColorInfo;
use bloop_core::encode::{Frame, FrameHandle, GpuFormat};
use bloop_core::pipeline::{FrameSource, FrameSourceError};

use crate::capture::{CaptureSession, CapturedFrame};
use crate::convert::{Converter, DxgiInput};
use crate::device::DeviceHandle;
use crate::display::DisplayInfo;
use crate::hdr::HdrTransform;
use crate::screenshot::{readback_still_cached, StagingCache};
use crate::PlatformError;

/// Default peak luminance when an HDR display does not specify one.
const DEFAULT_PEAK_NITS: f32 = 1000.0;
/// Minimum interval between display colour-space polls.
const COLOR_POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Fallback full display check interval even when `IDXGIFactory1::IsCurrent` is true.
const FULL_COLOR_POLL_INTERVAL: Duration = Duration::from_secs(5);
/// Number of frames buffered in WGC's frame pool (4 absorbs DWM/game jitter).
const WGC_POOL_FRAMES: i32 = 4;

/// A [`FrameSource`] backed by Windows Graphics Capture and GPU shaders.
pub struct CaptureSource {
    device: DeviceHandle,
    display_id: u32,
    state: RefCell<State>,
}

struct State {
    session: CaptureSession,
    color: ColorInfo,
    sdr_white_nits: Option<f32>,
    display_size: (u32, u32),
    last_color_check: Instant,
    last_full_color_check: Instant,
    dxgi_factory: Option<IDXGIFactory1>,
    transform: Option<HdrTransform>,
    converter: Option<Converter>,
    size: Option<(u32, u32)>,
    pacer: FramePacer,
    pre_dropped: u64,
    health_primed: bool,
    /// Previous captured frame kept alive so WGC does not recycle its texture
    /// before the GPU finishes reading it, and sampled by `health_sample`.
    held: Option<CapturedFrame>,
    /// Reusable staging texture for zero-allocation still readbacks.
    readback_staging: StagingCache,
}

impl CaptureSource {
    /// Start capturing `display_id`, optionally dropping frames faster than
    /// `cap_fps` before running GPU conversion.
    pub fn start(display_id: u32, cap_fps: Option<u32>) -> Result<Self, PlatformError> {
        let device = DeviceHandle::for_display(display_id)?;
        let session = CaptureSession::start(&device, display_id, WGC_POOL_FRAMES)?;
        let display = session.display();
        let color = display.color;
        let sdr_white_nits = display.sdr_white_nits;
        let display_size = (display.width, display.height);
        // SAFETY: creating a read-only DXGI factory for `IsCurrent()` checks.
        let dxgi_factory = unsafe { CreateDXGIFactory1::<IDXGIFactory1>().ok() };
        let now = Instant::now();

        Ok(Self {
            device,
            display_id,
            state: RefCell::new(State {
                session,
                color,
                sdr_white_nits,
                display_size,
                last_color_check: now,
                last_full_color_check: now,
                dxgi_factory,
                transform: None,
                converter: None,
                size: None,
                pacer: FramePacer::new(cap_fps),
                pre_dropped: 0,
                health_primed: false,
                held: None,
                readback_staging: StagingCache::default(),
            }),
        })
    }

    /// The D3D11 device shared by capture, conversion and encoding.
    pub fn device(&self) -> DeviceHandle {
        self.device.clone()
    }

    /// Resolved display metadata for the active capture session.
    pub fn display_info(&self) -> DisplayInfo {
        self.state.borrow().session.display().clone()
    }

    /// Width and height of the frames this source produces.
    pub fn display_size(&self) -> (u32, u32) {
        let state = self.state.borrow();
        state.size.unwrap_or_else(|| {
            let display = state.session.display();
            (display.width, display.height)
        })
    }
}

impl FrameSource for CaptureSource {
    fn display_color(&self) -> ColorInfo {
        let mut state = self.state.borrow_mut();
        if state.last_color_check.elapsed() >= COLOR_POLL_INTERVAL {
            state.last_color_check = Instant::now();
            // SAFETY: `IsCurrent` is a lightweight flag read on the DXGI factory.
            let factory_current = state
                .dxgi_factory
                .as_ref()
                .is_some_and(|f| unsafe { f.IsCurrent().as_bool() });
            if !factory_current || state.last_full_color_check.elapsed() >= FULL_COLOR_POLL_INTERVAL
            {
                // SAFETY: refreshes the DXGI factory for subsequent `IsCurrent()` checks.
                state.dxgi_factory = unsafe { CreateDXGIFactory1::<IDXGIFactory1>().ok() };
                state.last_full_color_check = Instant::now();
                if let Some((new_color, new_size)) = crate::display::color_and_size(self.display_id)
                {
                    if new_color != state.color || new_size != state.display_size {
                        let _ = restart_session(&self.device, self.display_id, &mut state);
                    }
                }
            }
        }
        state.color
    }

    fn next_frame(&self) -> Result<Option<Frame>, FrameSourceError> {
        let mut state = self.state.borrow_mut();

        loop {
            let captured = match state.session.try_next_frame() {
                Ok(Some(captured)) => captured,
                Ok(None) => return Ok(None),
                Err(PlatformError::ContentSize) => {
                    // A display mode increase before the 1 Hz poll makes the new
                    // frame's ContentSize exceed the old WGC pool; rebuild the
                    // session once and wait for the next frame.
                    restart_session(&self.device, self.display_id, &mut state)
                        .map_err(source_error)?;
                    return Ok(None);
                }
                Err(error) => return Err(source_error(error)),
            };

            let color = state.color;
            let frame_size = (captured.width, captured.height);

            if state.size != Some(frame_size) {
                rebuild_processors(&self.device, &mut state, color, frame_size)
                    .map_err(source_error)?;
            }

            if !state.pacer.allow(captured.pts_ns) {
                state.pre_dropped += 1;
                continue;
            }

            let format = GpuFormat::for_color(&color);
            let State {
                ref mut transform,
                ref mut converter,
                ..
            } = *state;
            let converter = converter
                .as_mut()
                .expect("converter is initialized before conversion");
            let converted = if let Some(transform) = transform.as_mut() {
                transform.run(captured.texture()).map_err(source_error)?;
                converter
                    .convert(transform.output())
                    .map_err(source_error)?
            } else {
                converter
                    .convert(captured.texture())
                    .map_err(source_error)?
            };

            let pts_ns = captured.pts_ns;
            state.held = Some(captured);

            return Ok(Some(Frame {
                pts_ns,
                handle: FrameHandle {
                    raw: converted.as_raw(),
                    device: self.device.pointer(),
                    width: frame_size.0,
                    height: frame_size.1,
                    format,
                    owner: Some(converted.into_owner()),
                },
            }));
        }
    }

    fn health_sample(&self) -> Option<Vec<u8>> {
        let mut state = self.state.borrow_mut();
        let State {
            ref mut converter,
            ref held,
            ref mut health_primed,
            ..
        } = *state;
        let converter = converter.as_mut()?;
        let held = held.as_ref()?;
        if !*health_primed {
            *health_primed = true;
            converter.sample_health(held.texture()).ok()
        } else {
            converter.sample_health_nonblocking(held.texture()).ok().flatten()
        }
    }

    fn take_dropped_before_delivery(&self) -> u64 {
        std::mem::take(&mut self.state.borrow_mut().pre_dropped)
    }

    fn capture_still(
        &self,
    ) -> Result<Option<bloop_core::screenshot::CapturedStill>, FrameSourceError> {
        let mut state = self.state.borrow_mut();
        let State {
            ref held,
            color,
            sdr_white_nits,
            ref mut readback_staging,
            ..
        } = *state;
        let Some(held) = held.as_ref() else {
            return Ok(None);
        };
        readback_still_cached(&self.device, held, color, sdr_white_nits, readback_staging)
            .map(Some)
            .map_err(source_error)
    }

    fn preview_frame(&self) -> Option<(u32, u32, Vec<u8>)> {
        let mut state = self.state.borrow_mut();
        let State {
            ref transform,
            ref mut converter,
            ref held,
            ..
        } = *state;
        let converter = converter.as_mut()?;
        let held = held.as_ref()?;
        let src_tex = if let Some(t) = transform.as_ref() {
            t.output()
        } else {
            held.texture()
        };
        converter
            .sample_preview(src_tex)
            .ok()
            .flatten()
            .map(|bytes| (crate::convert::PREVIEW_WIDTH, crate::convert::PREVIEW_HEIGHT, bytes))
    }

    fn display_refresh_hz(&self) -> u32 {
        self.state.borrow().session.display().refresh_hz
    }

    fn wait_for_frame(&self, timeout: Duration) {
        self.state.borrow().session.wait_for_frame(timeout);
    }
}

/// Restart the WGC capture session after a display mode or colour change.
fn restart_session(
    device: &DeviceHandle,
    display_id: u32,
    state: &mut State,
) -> Result<(), PlatformError> {
    let new_session = CaptureSession::start(device, display_id, WGC_POOL_FRAMES)?;
    let display = new_session.display();
    state.color = display.color;
    state.sdr_white_nits = display.sdr_white_nits;
    state.display_size = (display.width, display.height);
    state.session = new_session;
    state.transform = None;
    state.converter = None;
    state.size = None;
    state.pacer.reset();
    state.health_primed = false;
    state.held = None;
    state.readback_staging.clear();
    Ok(())
}

/// Build or rebuild the GPU shader stages for `color` and `frame_size`.
fn rebuild_processors(
    device: &DeviceHandle,
    state: &mut State,
    color: ColorInfo,
    frame_size: (u32, u32),
) -> Result<(), PlatformError> {
    state.transform = if color.is_hdr() {
        let peak_nits = color.peak_nits.unwrap_or(DEFAULT_PEAK_NITS);
        Some(HdrTransform::new(
            device,
            frame_size.0,
            frame_size.1,
            peak_nits,
        )?)
    } else {
        None
    };
    state.converter = Some(Converter::new(
        device,
        converter_input(&color),
        GpuFormat::for_color(&color),
        frame_size.0,
        frame_size.1,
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
        DxgiInput::PqRgb10
    } else {
        DxgiInput::SrgbBgra
    }
}

/// Map platform errors across the `FrameSource` boundary.
fn source_error(error: PlatformError) -> FrameSourceError {
    match error {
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
            DxgiInput::PqRgb10
        ));
    }
}
