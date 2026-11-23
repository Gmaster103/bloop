//! The device handle: one D3D11 device shared by capture, transform and encode.

use bloop_platform::DeviceHandle;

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
