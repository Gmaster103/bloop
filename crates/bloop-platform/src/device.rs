//! The D3D11 device that capture, colour transform and encoding all share.
//!
//! A frame only ever moves between those three stages as a GPU texture, and a
//! texture is only usable by a device that shares it. One device therefore owns
//! the whole path, and every stage is handed a handle to it rather than being
//! allowed to create its own.

use std::any::Any;
use std::ffi::c_void;
use std::sync::Arc;

use windows::core::{IInspectable, Interface};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Win32::Foundation::{HMODULE, TRUE};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN};
use windows::Win32::Graphics::Direct3D10::ID3D10Multithread;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIDevice};
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice;

use crate::PlatformError;

/// The one D3D11 device a recording session uses.
///
/// Cloning is cheap and shares the same device: COM adds a reference, and every
/// clone is good for as long as it is held.
#[derive(Clone)]
pub struct DeviceHandle {
    device: ID3D11Device,
    /// The immediate context. Held here so every stage of the path uses one
    /// context, and used by the transform that lands next.
    #[allow(dead_code)]
    context: ID3D11DeviceContext,
    rt_device: IDirect3DDevice,
    gpu_priority_elevated: bool,
}

// SAFETY: `SetMultithreadProtected(TRUE)` is enabled on creation, and
// `ID3D11Device` / `IDirect3DDevice` are free-threaded COM objects.
unsafe impl Send for DeviceHandle {}

impl DeviceHandle {
    /// Create the hardware device on the default adapter, with the features
    /// capture and encoding need.
    ///
    /// `D3D11_CREATE_DEVICE_VIDEO_SUPPORT` is what makes the video processor and
    /// the encoder's NV12/P010 input views available; without it the device is
    /// only good for drawing.
    pub fn get() -> Result<Self, PlatformError> {
        Self::create_on_adapter(None)
    }

    /// Create the hardware device on the DXGI adapter driving `display_id`.
    ///
    /// Keeps capture, conversion, and encoding on the same GPU that owns the
    /// captured output, avoiding cross-adapter copies on multi-GPU systems.
    pub fn for_display(display_id: u32) -> Result<Self, PlatformError> {
        let adapter = crate::display::adapter_for(display_id)?;
        Self::create_on_adapter(Some(&adapter))
    }

    /// Shared D3D11 + WinRT device constructor for an optional explicit adapter.
    fn create_on_adapter(adapter: Option<&IDXGIAdapter>) -> Result<Self, PlatformError> {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        // D3D11 requires `D3D_DRIVER_TYPE_UNKNOWN` whenever an explicit DXGI
        // adapter is passed, and `D3D_DRIVER_TYPE_HARDWARE` when `adapter` is None.
        let driver_type = if adapter.is_some() {
            D3D_DRIVER_TYPE_UNKNOWN
        } else {
            D3D_DRIVER_TYPE_HARDWARE
        };

        // SAFETY: every out-parameter points at a local Option the call fills
        // in, and the feature-level list is omitted so the driver picks.
        unsafe {
            D3D11CreateDevice(
                adapter,
                driver_type,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(PlatformError::Win)?;
        }

        let device = device.ok_or(PlatformError::CaptureUnavailable)?;
        let context = context.ok_or(PlatformError::CaptureUnavailable)?;

        // WGC's free-threaded frame pool touches the device from its own
        // threads while the pipeline thread uses it too. The multithread
        // protection is what that arrangement requires.
        let multithread: ID3D10Multithread = device.cast().map_err(PlatformError::Win)?;
        // SAFETY: the interface is live and the call only sets a flag.
        unsafe {
            let _ = multithread.SetMultithreadProtected(TRUE);
        }

        let dxgi_device: IDXGIDevice = device.cast().map_err(PlatformError::Win)?;
        // Prioritize GPU scheduling for capture/encode over background tasks;
        // best-effort (non-admin callers may be capped, so record whether it succeeded).
        // SAFETY: `dxgi_device` is live and `SetGPUThreadPriority` accepts -7..=7.
        let gpu_priority_elevated = unsafe { dxgi_device.SetGPUThreadPriority(5) }.is_ok();
        // SAFETY: `dxgi_device` is a live IDXGIDevice; the returned inspectable
        // is the WinRT projection of the same underlying device.
        let inspectable: IInspectable =
            unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }
                .map_err(PlatformError::Win)?;
        let rt_device: IDirect3DDevice = inspectable.cast().map_err(PlatformError::Win)?;

        Ok(Self {
            device,
            context,
            rt_device,
            gpu_priority_elevated,
        })
    }

    /// Whether `IDXGIDevice::SetGPUThreadPriority` succeeded on this device.
    pub fn gpu_priority_elevated(&self) -> bool {
        self.gpu_priority_elevated
    }

    /// The device as an opaque pointer, for passing across the crate boundary.
    pub fn pointer(&self) -> *mut c_void {
        self.device.as_raw()
    }

    /// The device, for creating and inspecting textures on it.
    pub fn d3d_device(&self) -> &ID3D11Device {
        &self.device
    }

    /// The immediate context, which every D3D11 call on this thread uses.
    #[allow(dead_code)]
    pub(crate) fn context(&self) -> &ID3D11DeviceContext {
        &self.context
    }

    /// The WinRT projection WGC's frame pool is created from.
    pub(crate) fn rt_device(&self) -> &IDirect3DDevice {
        &self.rt_device
    }

    /// One owned device reference, to hand to something that will release it.
    pub fn lease(&self) -> DeviceLease {
        let clone = self.device.clone();
        let raw = clone.as_raw();
        // The forgotten clone owns exactly one reference, which the lease now
        // owns; `release_device` frees that same reference.
        std::mem::forget(clone);
        // SAFETY: ownership of one reference was transferred above.
        unsafe { DeviceLease::from_raw(raw, release_device) }
    }
}

/// Release one device reference taken by [`DeviceHandle::lease`].
///
/// # Safety
/// `ptr` must be a live `ID3D11Device` pointer that owns exactly one reference.
unsafe extern "C" fn release_device(ptr: *mut c_void) {
    drop(ID3D11Device::from_raw(ptr));
}

/// The lease type is defined in `bloop-core`, where the encoder consumes it;
/// this re-export keeps the platform's public surface unchanged.
pub use bloop_core::encode::DeviceLease;

/// A captured texture kept alive across threads.
///
/// D3D11 resources are free-threaded, and nothing here ever calls through the
/// texture on another thread; the wrapper exists only so the texture can be
/// held in an `Arc<dyn Any + Send + Sync>` by the encoder's frame owner, where
/// the only operation on it is being dropped.
struct SharedTexture(#[allow(dead_code)] ID3D11Texture2D);

// SAFETY: see the type's documentation: the texture is an owning handle to a
// free-threaded GPU resource, and dropping it off its creating thread is legal.
unsafe impl Send for SharedTexture {}
// SAFETY: as above; sharing the handle never runs GPU work through it.
unsafe impl Sync for SharedTexture {}

/// Keep a texture alive for as long as the returned owner is held.
pub fn share_texture(texture: ID3D11Texture2D) -> Arc<dyn Any + Send + Sync> {
    Arc::new(SharedTexture(texture))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The handle is the single device: cloning shares it, and the pointer is
    /// what the encoder and FFmpeg are given.
    #[test]
    fn cloning_a_handle_shares_one_device() {
        let handle = DeviceHandle::get().expect("a device");
        let clone = handle.clone();
        assert_eq!(handle.pointer(), clone.pointer());
        assert!(!handle.pointer().is_null());
    }

    /// The device can report its own maximum feature level at 11 or better,
    /// which is the floor for the video processor and P010 views.
    #[test]
    fn the_device_reaches_feature_level_11() {
        let handle = DeviceHandle::get().expect("a device");
        // SAFETY: the device is live and the call has no arguments.
        let level = unsafe { handle.d3d_device().GetFeatureLevel() };
        assert!(
            level.0 >= 0xb000,
            "feature level {:#x} cannot feed the encoder",
            level.0
        );
    }

    /// Leasing twice takes two references, and dropping one does not free the
    /// other's device.
    #[test]
    fn a_lease_holds_its_own_reference() {
        let handle = DeviceHandle::get().expect("a device");
        let first = handle.lease();
        let second = handle.lease();
        assert_eq!(first.as_ptr(), second.as_ptr());
        drop(handle);
        drop(first);
        assert!(!second.as_ptr().is_null());
        drop(second);
    }
}
