//! Full-frame GPU readback for screenshots from live or one-shot WGC sessions.

use std::sync::{mpsc, OnceLock};
use std::thread;
use std::time::Duration;

use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET};

use bloop_core::color::ColorInfo;
use bloop_core::screenshot::{CapturedStill, StillPixelFormat};

use crate::capture::{CaptureSession, CapturedFrame};
use crate::device::DeviceHandle;
use crate::display::DisplayInfo;
use crate::PlatformError;

const ONE_SHOT_TIMEOUT: Duration = Duration::from_secs(2);

/// Reusable D3D11 staging texture keyed by `(width, height, format)`.
#[derive(Default)]
pub struct StagingCache {
    cached: Option<(u32, u32, DXGI_FORMAT, ID3D11Texture2D)>,
}

impl StagingCache {
    pub fn clear(&mut self) {
        self.cached = None;
    }

    fn acquire(
        &mut self,
        device: &DeviceHandle,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> Result<&ID3D11Texture2D, PlatformError> {
        let reuse = matches!(
            &self.cached,
            Some((w, h, f, _)) if *w == width && *h == height && *f == format
        );
        if !reuse {
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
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
            self.cached = Some((width, height, format, staging));
        }

        Ok(&self.cached.as_ref().expect("staging cached").3)
    }
}

/// Copy a captured WGC frame from GPU memory into tightly packed CPU pixels,
/// reusing `cache` when `(width, height, format)` matches.
pub fn readback_still_cached(
    device: &DeviceHandle,
    frame: &CapturedFrame,
    color: ColorInfo,
    sdr_white_nits: Option<f32>,
    cache: &mut StagingCache,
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

    let staging = cache.acquire(device, frame.width, frame.height, desc.Format)?;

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
        context.CopySubresourceRegion(staging, 0, 0, 0, 0, frame.texture(), 0, Some(&region));
        context
            .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(PlatformError::Win)?;
    }

    let bpp = format.bytes_per_pixel();
    let row_bytes = (frame.width as usize) * bpp;
    let total_bytes = row_bytes * frame.height as usize;
    let mut pixels = vec![0u8; total_bytes];
    // SAFETY: `mapped` covers `RowPitch * frame.height` bytes and `row_bytes <= RowPitch`.
    unsafe {
        if mapped.RowPitch as usize == row_bytes {
            std::ptr::copy_nonoverlapping(mapped.pData.cast::<u8>(), pixels.as_mut_ptr(), total_bytes);
        } else {
            for (row, dst_row) in pixels.chunks_exact_mut(row_bytes).enumerate() {
                let start = mapped
                    .pData
                    .cast::<u8>()
                    .add(row * (mapped.RowPitch as usize));
                std::ptr::copy_nonoverlapping(start, dst_row.as_mut_ptr(), row_bytes);
            }
        }
        context.Unmap(staging, 0);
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
    let mut cache = StagingCache::default();
    readback_still_cached(device, frame, color, sdr_white_nits, &mut cache)
}

enum OneShotCmd {
    Warm {
        display_id: u32,
    },
    Capture {
        display_id: u32,
        reply: mpsc::Sender<Result<(CapturedStill, DisplayInfo), PlatformError>>,
    },
}

fn one_shot_worker() -> &'static mpsc::Sender<OneShotCmd> {
    static WORKER: OnceLock<mpsc::Sender<OneShotCmd>> = OnceLock::new();
    WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<OneShotCmd>();
        let _ = thread::Builder::new()
            .name("bloop-oneshot-capture".to_string())
            .spawn(move || {
                let mut cached_device: Option<(u32, DeviceHandle)> = None;
                let mut staging_cache = StagingCache::default();

                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        OneShotCmd::Warm { display_id } => {
                            let need_new = !matches!(&cached_device, Some((id, _)) if *id == display_id);
                            if need_new {
                                staging_cache.clear();
                                cached_device = DeviceHandle::for_display(display_id)
                                    .ok()
                                    .map(|dev| (display_id, dev));
                            }
                        }
                        OneShotCmd::Capture { display_id, reply } => {
                            let res = run_one_shot_with_cache(
                                display_id,
                                &mut cached_device,
                                &mut staging_cache,
                            );
                            let _ = reply.send(res);
                        }
                    }
                }
            });
        tx
    })
}

fn run_one_shot_with_cache(
    display_id: u32,
    cached_device: &mut Option<(u32, DeviceHandle)>,
    staging_cache: &mut StagingCache,
) -> Result<(CapturedStill, DisplayInfo), PlatformError> {
    for attempt in 0..2 {
        let need_new = !matches!(cached_device, Some((id, _)) if *id == display_id);
        if need_new {
            staging_cache.clear();
            let dev = DeviceHandle::for_display(display_id)?;
            *cached_device = Some((display_id, dev));
        }

        let device = &cached_device.as_ref().expect("device initialized").1;
        let attempt_res = (|| {
            let (frame, display) =
                CaptureSession::start_and_capture_one_frame(device, display_id, ONE_SHOT_TIMEOUT)?;
            let still = readback_still_cached(
                device,
                &frame,
                display.color,
                display.sdr_white_nits,
                staging_cache,
            )?;
            Ok((still, display))
        })();

        match attempt_res {
            Ok(pair) => return Ok(pair),
            Err(err)
                if attempt == 0
                    && matches!(
                        &err,
                        PlatformError::Win(win)
                            if win.code() == DXGI_ERROR_DEVICE_REMOVED
                                || win.code() == DXGI_ERROR_DEVICE_RESET
                    ) =>
            {
                *cached_device = None;
                staging_cache.clear();
                continue;
            }
            Err(err) => {
                // If the cached device failed for any reason on first try, drop cache and retry once.
                if attempt == 0 {
                    *cached_device = None;
                    staging_cache.clear();
                    continue;
                }
                return Err(err);
            }
        }
    }
    Err(PlatformError::CaptureUnavailable)
}

/// Pre-initialize the one-shot D3D11 device on `display_id` in the background.
pub fn warm_one_shot_capture(display_id: u32) {
    let _ = one_shot_worker().send(OneShotCmd::Warm { display_id });
}

/// Start a temporary WGC session on `display_id`, capture one frame, and return
/// both the read-back pixels and the resolved `DisplayInfo`.
pub fn capture_one_shot_still_with_display(
    display_id: u32,
) -> Result<(CapturedStill, DisplayInfo), PlatformError> {
    let (reply_tx, reply_rx) = mpsc::channel();
    one_shot_worker()
        .send(OneShotCmd::Capture {
            display_id,
            reply: reply_tx,
        })
        .map_err(|_| PlatformError::CaptureUnavailable)?;
    reply_rx
        .recv()
        .map_err(|_| PlatformError::CaptureUnavailable)?
}

/// Start a temporary WGC session on `display_id`, capture one frame, and read it back.
pub fn capture_one_shot_still(display_id: u32) -> Result<CapturedStill, PlatformError> {
    capture_one_shot_still_with_display(display_id).map(|(still, _)| still)
}
