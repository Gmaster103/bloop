//! The fixed set of GPU surfaces an encoder encodes from.
//!
//! NVENC identifies a D3D11 texture by its pointer and keeps only four
//! registrations alive, so a new texture per frame fails after two or three
//! frames with `EncodePicture failed: invalid param`. The encoder therefore
//! copies every frame into a surface from this pool and encodes that; the copy
//! is `CopyResource`, which never leaves the GPU.

use std::any::Any;
use std::ffi::c_void;
use std::sync::Arc;

use bloop_core::encode::{EncodeError, FrameHandle, GpuFormat, SurfacePool};

use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_SAMPLE_DESC,
};

use crate::device::{share_texture, DeviceHandle};
use crate::PlatformError;

/// How many surfaces the pool holds.
///
/// NVENC keeps at most four frames inside itself (its surface count is
/// `max(4, frameIntervalP * 4)` and bloop configures no B-frames). Two extra
/// mean a copy never has to wait for an encode to finish.
const SURFACES: usize = 6;

/// A pool of `SURFACES` textures, all created the same way.
pub struct D3d11SurfacePool {
    /// The device the textures belong to, as the encoder compares it.
    device: *mut c_void,
    context: ID3D11DeviceContext,
    width: u32,
    height: u32,
    format: GpuFormat,
    slots: Vec<Slot>,
}

struct Slot {
    resource: ID3D11Resource,
    /// Keeps the texture alive for as long as a frame names it.
    owner: Arc<dyn Any + Send + Sync>,
    /// Held by a frame that has not become a packet yet.
    busy: bool,
}

// SAFETY: D3D11 resources are free-threaded and the pool is only ever used from
// one thread at a time; only its owning handles cross a thread boundary, which
// is exactly what `share_texture` already assumes.
unsafe impl Send for D3d11SurfacePool {}

impl D3d11SurfacePool {
    /// Create every surface up front.
    ///
    /// Creating them lazily would defeat the point: a texture NVENC has not
    /// seen before costs a registration, and only four of those fit.
    pub fn new(
        device: &DeviceHandle,
        width: u32,
        height: u32,
        format: GpuFormat,
    ) -> Result<Self, PlatformError> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: dxgi_format(format),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            // D3D11 requires at least one bind flag, and NVENC's D3D11 path has
            // always taken render targets.
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };

        let mut slots = Vec::with_capacity(SURFACES);
        for _ in 0..SURFACES {
            let mut texture: Option<ID3D11Texture2D> = None;
            // SAFETY: the description is complete and the out-parameter points
            // at a local the call fills in.
            unsafe {
                device
                    .d3d_device()
                    .CreateTexture2D(&desc, None, Some(&mut texture))
            }
            .map_err(PlatformError::Win)?;
            let texture = texture.ok_or(PlatformError::CaptureUnavailable)?;
            let resource: ID3D11Resource = texture.cast().map_err(PlatformError::Win)?;
            slots.push(Slot {
                resource,
                owner: share_texture(texture),
                busy: false,
            });
        }

        Ok(Self {
            device: device.pointer(),
            context: device.context().clone(),
            width,
            height,
            format,
            slots,
        })
    }
}

impl SurfacePool for D3d11SurfacePool {
    fn stage(&mut self, source: &FrameHandle) -> Result<Option<FrameHandle>, EncodeError> {
        let Some(index) = self.slots.iter().position(|slot| !slot.busy) else {
            return Ok(None);
        };

        let context = self.context.clone();
        let slot = &mut self.slots[index];
        let raw = slot.resource.as_raw();
        if source.raw != raw {
            // SAFETY: `source.raw` is a live texture on this device — the
            // encoder validates every frame before staging it — and the copy
            // stays on the GPU. The wrapper must not release a reference it
            // does not own, hence `ManuallyDrop`.
            let borrowed =
                std::mem::ManuallyDrop::new(unsafe { ID3D11Resource::from_raw(source.raw.cast()) });
            unsafe { context.CopyResource(&slot.resource, Some(&*borrowed)) };
        }
        slot.busy = true;

        Ok(Some(FrameHandle {
            raw,
            device: self.device,
            width: self.width,
            height: self.height,
            format: self.format,
            owner: Some(slot.owner.clone()),
        }))
    }

    fn release(&mut self, surface: &FrameHandle) {
        if let Some(slot) = self
            .slots
            .iter_mut()
            .find(|slot| slot.resource.as_raw() == surface.raw)
        {
            slot.busy = false;
        }
    }
}

/// The DXGI layout that matches a frame layout.
fn dxgi_format(format: GpuFormat) -> DXGI_FORMAT {
    match format {
        GpuFormat::Nv12 => DXGI_FORMAT_NV12,
        GpuFormat::P010 => DXGI_FORMAT_P010,
    }
}
