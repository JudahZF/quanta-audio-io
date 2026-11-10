//! Test-only Core Audio reads that the crate does not expose. They never set a property.

use std::ffi::c_void;

#[repr(C)]
struct Address {
    selector: u32,
    scope: u32,
    element: u32,
}

const SYSTEM_OBJECT: u32 = 1;
const GLOBAL: u32 = u32::from_be_bytes(*b"glob");
const DEVICES: u32 = u32::from_be_bytes(*b"dev#");
const NOMINAL_RATE: u32 = u32::from_be_bytes(*b"nsrt");
const BUFFER_FRAMES: u32 = u32::from_be_bytes(*b"fsiz");

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyDataSize(
        object: u32,
        address: *const Address,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
    ) -> i32;
    fn AudioObjectGetPropertyData(
        object: u32,
        address: *const Address,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
        data: *mut c_void,
    ) -> i32;
}

fn read<T: Copy>(object: u32, selector: u32, mut value: T) -> Option<T> {
    let address = Address {
        selector,
        scope: GLOBAL,
        element: 0,
    };
    let mut size = u32::try_from(size_of::<T>()).ok()?;
    // SAFETY: value is a live, writable T and size is its exact byte size.
    let status = unsafe {
        AudioObjectGetPropertyData(
            object,
            &raw const address,
            0,
            std::ptr::null(),
            &raw mut size,
            (&raw mut value).cast(),
        )
    };
    (status == 0 && size as usize == size_of::<T>()).then_some(value)
}

/// The device's nominal sample rate, or `None` if the object is gone.
pub fn nominal_rate(device: u32) -> Option<f64> {
    read(device, NOMINAL_RATE, 0.0_f64)
}

/// The device's current IO buffer size in frames, for this process.
pub fn buffer_frames(device: u32) -> Option<u32> {
    read(device, BUFFER_FRAMES, 0_u32)
}

/// Every device object that this process can see, without any filter.
pub fn device_ids() -> Vec<u32> {
    let address = Address {
        selector: DEVICES,
        scope: GLOBAL,
        element: 0,
    };
    let mut size = 0;
    // SAFETY: C writes one u32 to a live local.
    let status = unsafe {
        AudioObjectGetPropertyDataSize(
            SYSTEM_OBJECT,
            &raw const address,
            0,
            std::ptr::null(),
            &raw mut size,
        )
    };
    assert_eq!(status, 0, "device list size");
    let mut ids = vec![0_u32; size as usize / size_of::<u32>()];
    // SAFETY: ids has room for `size` bytes; C writes at most that and updates size.
    let status = unsafe {
        AudioObjectGetPropertyData(
            SYSTEM_OBJECT,
            &raw const address,
            0,
            std::ptr::null(),
            &raw mut size,
            ids.as_mut_ptr().cast(),
        )
    };
    assert_eq!(status, 0, "device list");
    ids.truncate(size as usize / size_of::<u32>());
    ids
}
