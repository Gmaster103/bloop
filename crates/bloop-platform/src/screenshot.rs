//! Full-frame GPU readback for screenshots from live or one-shot WGC sessions.

use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};

use bloop_core::color::ColorInfo;
use bloop_core::screenshot::{CapturedStill, StillPixelFormat};

use crate::capture::{CaptureSession, CapturedFrame};
use crate::device::DeviceHandle;
use crate::PlatformError;

const ONE_SHOT_TIMEOUT: Duration = Duration::from_secs(2);
const ONE_SHOT_POLL: Duration = Duration::from_millis(2);

/// Copy a captured WGC frame from GPU memory into tightly packed CPU pixels.
///
/// Uses `CopySubresourceRegion` bounded to `(frame.width, frame.height)` so
/// oversized capture-pool padding outside `ContentSize` is never read.
pub fn readback_still(
    device: &DeviceHandle,
    frame: &CapturedFrame,
    color: ColorInfo,
    sdr_white_nits: Option<f32>,
) -> Result<CapturedStill, PlatformError> {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: `frame.texture()` is a live D3D11 texture owned by `frame`.
    unsafe { frame.texture().GetDesc(&mut desc) };

    let format = if color.is_hdr() {
        if desc.Format != DXGI_FORMAT_R16G16B16A16_FLOAT {
            return Err(PlatformError::WrongSourceFormat);
        }
        StillPixelFormat::Rgba16FloatScrgb
    } else {
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Err(PlatformError::WrongSourceFormat);
        }
        StillPixelFormat::Bgra8Srgb
    };

    if frame.width == 0
        || frame.height == 0
        || frame.width > desc.Width
        || frame.height > desc.Height
    {
        return Err(PlatformError::ContentSize);
    }

    let staging_desc = D3D11_TEXTURE2D_DESC {
        Width: frame.width,
        Height: frame.height,
        MipLevels: 1,
        ArraySize: 1,
        Format: desc.Format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };

    let mut staging = None;
    // SAFETY: `staging_desc` is fully initialized and `staging` is a valid out-pointer.
    unsafe {
        device
            .d3d_device()
            .CreateTexture2D(&staging_desc, None, Some(&mut staging))
            .map_err(PlatformError::Win)?;
    }
    let staging = staging.ok_or(PlatformError::CaptureUnavailable)?;

    let region = D3D11_BOX {
        left: 0,
        top: 0,
        front: 0,
        right: frame.width,
        bottom: frame.height,
        back: 1,
    };

    let context = device.context();
    let mut mapped = Default::default();
    // SAFETY: `region` fits inside both `frame.texture()` and `staging`, and
    // `staging` has `D3D11_CPU_ACCESS_READ`.
    unsafe {
        context.CopySubresourceRegion(&staging, 0, 0, 0, 0, frame.texture(), 0, Some(&region));
        context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(PlatformError::Win)?;
    }

    let bpp = format.bytes_per_pixel();
    let row_bytes = (frame.width as usize) * bpp;
    let mut pixels = Vec::with_capacity(row_bytes * frame.height as usize);
    // SAFETY: `mapped` covers `RowPitch * frame.height` bytes and `row_bytes <= RowPitch`.
    unsafe {
        for row in 0..frame.height {
            let start = mapped
                .pData
                .cast::<u8>()
                .add((row * mapped.RowPitch) as usize);
            pixels.extend_from_slice(std::slice::from_raw_parts(start, row_bytes));
        }
        context.Unmap(&staging, 0);
    }

    Ok(CapturedStill {
        width: frame.width,
        height: frame.height,
        format,
        color,
        sdr_white_nits,
        pixels,
    })
}

/// Start a temporary WGC session on `display_id`, capture one frame, and read it back.
pub fn capture_one_shot_still(display_id: u32) -> Result<CapturedStill, PlatformError> {
    let device = DeviceHandle::for_display(display_id)?;
    let session = CaptureSession::start(&device, display_id, 2)?;
    let display = session.display().clone();

    let deadline = Instant::now() + ONE_SHOT_TIMEOUT;
    let frame = loop {
        if let Some(frame) = session.try_next_frame()? {
            break frame;
        }
        if Instant::now() >= deadline {
            return Err(PlatformError::CaptureUnavailable);
        }
        thread::sleep(ONE_SHOT_POLL);
    };

    readback_still(&device, &frame, display.color, display.sdr_white_nits)
}
