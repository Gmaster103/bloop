//! The device handle: one D3D11 device shared by capture, transform and encode.

use bloop_platform::{list_displays, DeviceHandle, PlatformError};
use windows::core::Interface;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIDevice, IDXGIFactory1};

/// A lease is an independent owned reference: it keeps the device alive after
/// the handle that produced it is gone, and releases it when dropped.
#[test]
fn a_leased_device_outlives_the_handle() {
    let handle = DeviceHandle::get().expect("a device");
    let lease = handle.lease();
    drop(handle);
    // The lease still owns one live reference; dropping it releases that one.
    assert!(!lease.as_ptr().is_null());
    drop(lease);
}

/// Two handles point at the same device, and each owns its own reference.
#[test]
fn handles_share_one_device() {
    let first = DeviceHandle::get().expect("a device");
    let second = first.clone();
    assert_eq!(first.pointer(), second.pointer());
    assert!(!first.pointer().is_null());
}

/// Selecting by display id binds the D3D11 device to that display's DXGI adapter.
#[test]
fn for_display_binds_to_the_displays_adapter() {
    let displays = list_displays();
    let display = displays.first().expect("at least one display");
    let adapter_index = display.id >> 16;

    // SAFETY: DXGI factory and adapter enumeration are valid for live COM objects.
    let expected_luid = unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().expect("dxgi factory");
        let adapter = factory
            .EnumAdapters1(adapter_index)
            .expect("adapter for display");
        adapter.GetDesc1().expect("adapter desc").AdapterLuid
    };

    let handle = DeviceHandle::for_display(display.id).expect("device for display");
    let dxgi_device: IDXGIDevice = handle.d3d_device().cast().expect("dxgi device");
    // SAFETY: `dxgi_device` is live and returns its own owning adapter.
    let actual_luid = unsafe {
        dxgi_device
            .GetAdapter()
            .expect("device adapter")
            .GetDesc()
            .expect("adapter desc")
            .AdapterLuid
    };

    assert_eq!(actual_luid.LowPart, expected_luid.LowPart);
    assert_eq!(actual_luid.HighPart, expected_luid.HighPart);
}

/// An unknown display id fails loudly with `NoSuchDisplay`.
#[test]
fn for_display_rejects_unknown_display() {
    assert!(matches!(
        DeviceHandle::for_display(u32::MAX),
        Err(PlatformError::NoSuchDisplay)
    ));
}
