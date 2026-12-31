//! macOS default output device and device IO buffer limits and rates, read and switched through CoreAudio directly.

use crate::tap::{
    OBJECT_NAME, ObjectId, SCOPE_GLOBAL, SYSTEM_OBJECT, fourcc, get_bytes, get_ids, get_string,
};
use std::ffi::c_void;

/// AudioBuffer; an AudioBufferList is a u32 count followed by these (8-byte aligned).
#[repr(C)]
pub(crate) struct AudioBuffer {
    pub(crate) channels: u32,
    pub(crate) size: u32,
    pub(crate) data: *mut c_void,
}

/// The AudioBuffers of an AudioBufferList.
///
/// # Safety
/// `list` is null or a live AudioBufferList: a u32 count and then that many AudioBuffers at offset 8.
pub(crate) unsafe fn buffers<'a>(list: *const c_void) -> &'a [AudioBuffer] {
    if list.is_null() {
        return &[];
    }
    // SAFETY: see above
    unsafe {
        std::slice::from_raw_parts(
            list.byte_add(8).cast::<AudioBuffer>(),
            *list.cast::<u32>() as usize,
        )
    }
}

/// A read-only buffer's samples, without inventing a mutable alias to CoreAudio's input pages.
///
/// # Safety
/// `b` describes live Float32 memory that isn't written while the slice lives.
pub(crate) unsafe fn samples_ref<'a>(b: &AudioBuffer) -> &'a [f32] {
    if b.data.is_null() {
        return &[];
    }
    // SAFETY: see above
    unsafe { std::slice::from_raw_parts(b.data.cast::<f32>(), b.size as usize / 4) }
}

pub(crate) fn frames_of(b: &AudioBuffer) -> usize {
    b.size as usize / 4 / (b.channels as usize).max(1)
}

const DEVICES: u32 = fourcc(b"dev#");
const STREAM_CONFIGURATION: u32 = fourcc(b"slay");
pub(crate) const BUFFER_FRAME_SIZE_RANGE: u32 = fourcc(b"fsz#");
pub(crate) const SCOPE_OUTPUT: u32 = fourcc(b"outp");

fn output_channels(id: ObjectId) -> u32 {
    let Some((buf, size)) = get_bytes(id, STREAM_CONFIGURATION, SCOPE_OUTPUT) else {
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

/// The output device named exactly `name`; Err when the device list can't be read.
pub(crate) fn find_output(name: &str) -> Result<Option<ObjectId>, String> {
    let ids = get_ids(SYSTEM_OBJECT, DEVICES, SCOPE_GLOBAL);
    if ids.is_empty() {
        return Err("Couldn't list the macOS audio devices".into());
    }
    let named = |&d: &ObjectId| {
        output_channels(d) > 0 && get_string(d, OBJECT_NAME).as_deref() == Some(name)
    };
    // two of one model share a name: the one macOS plays to is meant
    // shortcut: a later switch between the two goes unnoticed, compare UIDs if someone owns such a pair
    let default = crate::tap::default_output().map(crate::driver::real_output);
    Ok(default
        .filter(named)
        .or_else(|| ids.into_iter().find(named)))
}

/// Names of every device with output channels.
pub fn output_names() -> Vec<String> {
    get_ids(SYSTEM_OBJECT, DEVICES, SCOPE_GLOBAL)
        .into_iter()
        .filter(|&d| output_channels(d) > 0)
        .filter_map(|d| get_string(d, OBJECT_NAME))
        .collect()
}

/// (name, nominal rate) of the macOS default output device in one `default_output()` lookup; the real output
/// while the driver's stands in for it.
pub fn default_output_info() -> (Option<String>, Option<u32>) {
    let Some(id) = crate::tap::default_output().map(crate::driver::real_output) else {
        return (None, None);
    };
    (get_string(id, OBJECT_NAME), rate_of(id))
}

/// Nominal rate ('nsrt') in whole Hz of a known device id, None when unreadable or not positive.
pub fn rate_of(id: ObjectId) -> Option<u32> {
    crate::tap::nominal_rate(id)
        .filter(|&r| r > 0.0)
        .map(|r| r.round() as u32)
}

/// Nominal sample rate of the output device named exactly `name`.
pub fn device_sample_rate(name: &str) -> Option<u32> {
    rate_of(find_output(name).ok()??)
}

/// Makes the output device named exactly `target` the macOS default output.
pub fn set_default_output_by_name(target: &str) -> Result<(), String> {
    let id =
        find_output(target)?.ok_or_else(|| format!("No macOS output device named {target}"))?;
    crate::tap::set_default_output(id).map_err(|e| format!("{target}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read-only; needs real CoreAudio hardware: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn coreaudio_reads_default_output_rate() {
        let (name, rate) = default_output_info();
        let (name, rate) = (name.unwrap(), rate.unwrap());
        assert!((8000..=768_000).contains(&rate), "{rate}");
        assert_eq!(device_sample_rate(&name), Some(rate));
    }
}
