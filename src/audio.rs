//! macOS default output device and device IO buffer limits and rates, read and switched through CoreAudio directly.

use crate::tap::{
    DEFAULT_OUTPUT, OBJECT_NAME, ObjectId, SCOPE_GLOBAL, SYSTEM_OBJECT, fourcc, get, get_bytes,
    get_ids, get_string, set,
};
use std::ffi::c_void;

/// AudioBuffer; an AudioBufferList is a u32 count followed by these (8-byte aligned).
#[repr(C)]
pub(crate) struct AudioBuffer {
    pub(crate) channels: u32,
    pub(crate) size: u32,
    pub(crate) data: *mut c_void,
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
    Ok(ids
        .into_iter()
        .find(|&d| output_channels(d) > 0 && get_string(d, OBJECT_NAME).as_deref() == Some(name)))
}

/// Names of every device with output channels.
pub fn output_names() -> Vec<String> {
    get_ids(SYSTEM_OBJECT, DEVICES, SCOPE_GLOBAL)
        .into_iter()
        .filter(|&d| output_channels(d) > 0)
        .filter_map(|d| get_string(d, OBJECT_NAME))
        .collect()
}

/// Smallest CoreAudio IO buffer in frames of the output device named exactly `name`; camilladsp asks for
/// `chunksize` frames and gets at least this.
// the current size ('fsiz') is per process, so reading it here says nothing about camilladsp's
pub fn min_output_buffer_size(name: &str) -> Option<u32> {
    // AudioValueRange: minimum, maximum
    get::<[f64; 2]>(
        find_output(name).ok()??,
        BUFFER_FRAME_SIZE_RANGE,
        SCOPE_OUTPUT,
    )
    .ok()
    .map(|[min, _]| min as u32)
    .filter(|&frames| frames > 0)
}

/// Name of the macOS default output device (System Settings › Sound › Output).
#[cfg(test)]
pub fn default_output_name() -> Option<String> {
    get_string(crate::tap::default_output()?, OBJECT_NAME)
}

/// (id, name, nominal rate) of the macOS default output device in one `default_output()` lookup.
pub fn default_output_info() -> (Option<ObjectId>, Option<String>, Option<u32>) {
    let Some(id) = crate::tap::default_output() else {
        return (None, None, None);
    };
    (Some(id), get_string(id, OBJECT_NAME), rounded_rate(id))
}

/// Nominal sample rate of a known CoreAudio device id without re-querying `dOut`.
pub fn rate_of(id: ObjectId) -> Option<u32> {
    rounded_rate(id)
}

/// Nominal rate ('nsrt') in whole Hz, None when unreadable or not positive.
fn rounded_rate(id: ObjectId) -> Option<u32> {
    crate::tap::nominal_rate(id)
        .filter(|&r| r > 0.0)
        .map(|r| r.round() as u32)
}

/// Nominal sample rate of the output device named exactly `name`.
pub fn device_sample_rate(name: &str) -> Option<u32> {
    rounded_rate(find_output(name).ok()??)
}

/// Nominal sample rate of the macOS default output device.
#[cfg(test)]
pub fn default_output_rate() -> Option<u32> {
    rounded_rate(crate::tap::default_output()?)
}

/// Makes the output device named exactly `target` the macOS default output.
pub fn set_default_output_by_name(target: &str) -> Result<(), String> {
    let id =
        find_output(target)?.ok_or_else(|| format!("No macOS output device named {target}"))?;
    // ahead of the listener, which can run after the caller has already sent the new config
    crate::tap::mark_default_output_changed();
    set(
        SYSTEM_OBJECT,
        DEFAULT_OUTPUT,
        &id,
        &format!("Switching the macOS output to {target}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs real CoreAudio hardware: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn coreaudio_default_output_reads_device_name() {
        assert!(default_output_name().is_some());
    }

    /// Read-only; needs real CoreAudio hardware: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn coreaudio_reads_smallest_buffer_size() {
        let name = default_output_name().expect("default output device");
        let frames = min_output_buffer_size(&name).expect("buffer sizes of default output");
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
