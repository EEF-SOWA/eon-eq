//! macOS default output device and device IO buffers and rates, read and switched through CoreAudio directly.

use std::ffi::{CStr, c_char, c_void};
use std::mem::{MaybeUninit, size_of};
use std::ptr::null;

type ObjectId = u32;
type CFStringRef = *const c_void;

#[repr(C)]
struct PropertyAddress {
    selector: u32,
    scope: u32,
    element: u32,
}

/// AudioBuffer; an AudioBufferList is a u32 count followed by these (8-byte aligned).
#[repr(C)]
struct AudioBuffer {
    channels: u32,
    _size: u32,
    _data: *mut c_void,
}

const SYSTEM_OBJECT: ObjectId = 1;
const DEFAULT_OUTPUT: u32 = 0x644f_7574; // 'dOut'
const DEVICES: u32 = 0x6465_7623; // 'dev#'
const NAME: u32 = 0x6c6e_616d; // 'lnam'
const STREAM_CONFIGURATION: u32 = 0x736c_6179; // 'slay'
const BUFFER_FRAME_SIZE: u32 = u32::from_be_bytes(*b"fsiz");
const SCOPE_GLOBAL: u32 = 0x676c_6f62; // 'glob'
const SCOPE_OUTPUT: u32 = 0x6f75_7470; // 'outp'
const SCOPE_INPUT: u32 = u32::from_be_bytes(*b"inpt");
const ELEMENT_MAIN: u32 = 0;
const UTF8: u32 = 0x0800_0100;

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyDataSize(
        id: ObjectId,
        address: *const PropertyAddress,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
    ) -> i32;
    fn AudioObjectGetPropertyData(
        id: ObjectId,
        address: *const PropertyAddress,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
        data: *mut c_void,
    ) -> i32;
    fn AudioObjectSetPropertyData(
        id: ObjectId,
        address: *const PropertyAddress,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: u32,
        data: *const c_void,
    ) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringGetLength(s: CFStringRef) -> isize;
    fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
    fn CFStringGetCString(s: CFStringRef, buf: *mut c_char, size: isize, encoding: u32) -> u8;
    fn CFRelease(cf: *const c_void);
}

fn address(selector: u32, scope: u32) -> PropertyAddress {
    PropertyAddress {
        selector,
        scope,
        element: ELEMENT_MAIN,
    }
}

/// A fixed-size property (device id, CFStringRef).
fn get<T>(id: ObjectId, selector: u32, scope: u32) -> Option<T> {
    let mut value = MaybeUninit::<T>::zeroed();
    let mut size = size_of::<T>() as u32;
    // SAFETY: CoreAudio writes at most `size` bytes into `value`
    let status = unsafe {
        AudioObjectGetPropertyData(
            id,
            &address(selector, scope),
            0,
            null(),
            &mut size,
            value.as_mut_ptr().cast(),
        )
    };
    // SAFETY: CoreAudio filled all of it
    (status == 0 && size as usize == size_of::<T>()).then(|| unsafe { value.assume_init() })
}

/// A variable-size property, read into u64 words so struct data inside is 8-byte aligned.
fn get_bytes(id: ObjectId, selector: u32, scope: u32) -> Option<(Vec<u64>, usize)> {
    let addr = address(selector, scope);
    let mut size = 0u32;
    // SAFETY: only writes the u32 size
    if unsafe { AudioObjectGetPropertyDataSize(id, &addr, 0, null(), &mut size) } != 0 {
        return None;
    }
    let mut buf = vec![0u64; (size as usize).div_ceil(8)];
    // SAFETY: `buf` holds at least `size` bytes
    let status = unsafe {
        AudioObjectGetPropertyData(id, &addr, 0, null(), &mut size, buf.as_mut_ptr().cast())
    };
    (status == 0).then_some((buf, size as usize))
}

fn device_name(id: ObjectId) -> Option<String> {
    let s: CFStringRef = get(id, NAME, SCOPE_GLOBAL)?;
    if s.is_null() {
        return None;
    }
    // SAFETY: `s` is a CFString we own (the getter returns a copy), released exactly once below
    unsafe {
        let max = CFStringGetMaximumSizeForEncoding(CFStringGetLength(s), UTF8) + 1;
        let mut buf = vec![0u8; max.max(1) as usize];
        let ok = CFStringGetCString(s, buf.as_mut_ptr().cast(), buf.len() as isize, UTF8);
        CFRelease(s);
        if ok == 0 {
            return None;
        }
        CStr::from_bytes_until_nul(&buf)
            .ok()
            .map(|c| c.to_string_lossy().into_owned())
    }
}

fn channels(id: ObjectId, scope: u32) -> u32 {
    let Some((buf, size)) = get_bytes(id, STREAM_CONFIGURATION, scope) else {
        return 0;
    };
    if size < 8 {
        return 0;
    }
    let count = (buf[0] as u32 as usize).min((size - 8) / size_of::<AudioBuffer>());
    // SAFETY: `count` buffers fit inside the bytes CoreAudio wrote, starting at offset 8
    let buffers =
        unsafe { std::slice::from_raw_parts(buf.as_ptr().add(1).cast::<AudioBuffer>(), count) };
    buffers.iter().map(|b| b.channels).sum()
}

/// The device named exactly `name` that has channels on `scope`; Err when the device list can't be read.
fn find_device(name: &str, scope: u32) -> Result<Option<ObjectId>, String> {
    let (buf, size) = get_bytes(SYSTEM_OBJECT, DEVICES, SCOPE_GLOBAL)
        .ok_or("Couldn't list the macOS audio devices")?;
    // SAFETY: the u64 words hold `size` bytes of packed u32 device ids
    let ids = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<ObjectId>(), size / 4) };
    Ok(ids
        .iter()
        .copied()
        .find(|&d| channels(d, scope) > 0 && device_name(d).as_deref() == Some(name)))
}

fn io_scope(output: bool) -> u32 {
    if output { SCOPE_OUTPUT } else { SCOPE_INPUT }
}

/// Current CoreAudio IO buffer size in frames of the named device on its input or output side.
fn device_buffer_size(name: &str, output: bool) -> Option<u32> {
    let scope = io_scope(output);
    get(find_device(name, scope).ok()??, BUFFER_FRAME_SIZE, scope)
}

/// Largest IO buffer either device currently runs at, never below `fallback`.
// read-only: CoreAudio 'fsiz' is per-process, so setting it here wouldn't reach camilladsp and would poison our own readback
pub fn pair_io_buffer_size(capture: &str, playback: &str, fallback: u32) -> u32 {
    let cap = (!capture.is_empty())
        .then(|| device_buffer_size(capture, false))
        .flatten();
    let pb = (!playback.is_empty())
        .then(|| device_buffer_size(playback, true))
        .flatten();
    cap.unwrap_or(0).max(pb.unwrap_or(0)).max(fallback)
}

/// Name of the macOS default output device (System Settings › Sound › Output).
pub fn default_output_name() -> Option<String> {
    let id: ObjectId = get(SYSTEM_OBJECT, DEFAULT_OUTPUT, SCOPE_GLOBAL)?;
    device_name(id)
}

/// Nominal rate ('nsrt') in whole Hz, None when unreadable or not positive.
fn rounded_rate(id: ObjectId) -> Option<u32> {
    crate::tap::nominal_rate(id)
        .filter(|&r| r > 0.0)
        .map(|r| r.round() as u32)
}

/// Nominal sample rate of the output device named exactly `name`.
pub fn device_sample_rate(name: &str) -> Option<u32> {
    rounded_rate(find_device(name, SCOPE_OUTPUT).ok()??)
}

/// Nominal sample rate of the macOS default output device.
pub fn default_output_rate() -> Option<u32> {
    rounded_rate(crate::tap::default_output()?)
}

/// Makes the output device named exactly `target` the macOS default output.
pub fn set_default_output_by_name(target: &str) -> Result<(), String> {
    let id = find_device(target, SCOPE_OUTPUT)?
        .ok_or_else(|| format!("No macOS output device named {target}"))?;
    // SAFETY: passes a pointer to one u32 device id with its size
    let status = unsafe {
        AudioObjectSetPropertyData(
            SYSTEM_OBJECT,
            &address(DEFAULT_OUTPUT, SCOPE_GLOBAL),
            0,
            null(),
            size_of::<ObjectId>() as u32,
            (&id as *const ObjectId).cast(),
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(format!(
            "Couldn't switch macOS output to {target} (OSStatus {status})"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pair_io_buffer_size_falls_back_without_devices() {
        assert_eq!(pair_io_buffer_size("", "", 128), 128);
    }

    /// Needs real CoreAudio hardware: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn coreaudio_default_output_reads_device_name() {
        assert!(default_output_name().is_some());
    }

    /// Read-only; needs real CoreAudio hardware: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn coreaudio_reads_device_buffer_size() {
        let name = default_output_name().expect("default output device");
        let frames = device_buffer_size(&name, true).expect("buffer size of default output");
        assert!(frames > 0, "{name}: {frames}");
    }

    /// Read-only; needs real CoreAudio hardware: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn coreaudio_reads_default_output_rate() {
        let rate = default_output_rate().expect("rate of the default output");
        assert!((8000..=768_000).contains(&rate), "{rate}");
        let name = default_output_name().expect("default output device");
        assert_eq!(device_sample_rate(&name), Some(rate));
    }
}
