//! Core Audio process taps (macOS 14.2+) through raw FFI: the Audio Capture TCC preflight, CATapDescription,
//! RAII guards for a tap, its aggregate device and an IOProc, and RT-safe helpers that measure the tap's
//! AudioBufferList and pack it as stereo f32 into a lock-free ring.

use std::ffi::{CStr, c_char, c_void};
use std::mem::{MaybeUninit, offset_of, size_of};
use std::ptr::{null, null_mut};
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize};
use std::sync::{Arc, OnceLock};
use std::thread::sleep;
use std::time::Duration;

pub type ObjectId = u32;
type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;
type Id = *mut c_void;
type Sel = *mut c_void;

#[repr(C)]
struct PropertyAddress {
    selector: u32,
    scope: u32,
    element: u32,
}

const fn fourcc(code: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*code)
}

const SYSTEM_OBJECT: ObjectId = 1;
const DEVICES: u32 = fourcc(b"dev#");
const DEFAULT_OUTPUT: u32 = fourcc(b"dOut");
const UID_TO_DEVICE: u32 = fourcc(b"uidd");
const PID_TO_PROCESS: u32 = fourcc(b"id2p");
const TAP_LIST: u32 = fourcc(b"tps#");
const NAME: u32 = fourcc(b"lnam");
const DEVICE_UID: u32 = fourcc(b"uid ");
const STREAMS: u32 = fourcc(b"stm#");
const STREAM_CONFIGURATION: u32 = fourcc(b"slay");
const NOMINAL_RATE: u32 = fourcc(b"nsrt");
const STREAM_USAGE: u32 = fourcc(b"suse");
const TAP_UID: u32 = fourcc(b"tuid");
const TAP_DESCRIPTION: u32 = fourcc(b"tdsc");
const TAP_FORMAT: u32 = fourcc(b"tfmt");
const SCOPE_GLOBAL: u32 = fourcc(b"glob");
pub const SCOPE_INPUT: u32 = fourcc(b"inpt");
pub const SCOPE_OUTPUT: u32 = fourcc(b"outp");
const ELEMENT_MAIN: u32 = 0;
/// kAudioHardwareBadObjectError; 'tfmt' briefly reports it right after a tap is created (macOS 15.7+).
const BAD_OBJECT: i32 = 0x216f_626a; // '!obj'
/// kAudioHardwareBadPropertySizeError, used when CoreAudio returns fewer bytes than the type needs.
const BAD_SIZE: i32 = fourcc(b"!siz") as i32;
const FORMAT_NON_INTERLEAVED: u32 = 0x20;
const UTF8: u32 = 0x0800_0100;
const CF_NUMBER_SINT32: isize = 3;
const RTLD_LAZY: i32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AudioStreamBasicDescription {
    pub sample_rate: f64,
    pub format_id: u32,
    pub format_flags: u32,
    pub bytes_per_packet: u32,
    pub frames_per_packet: u32,
    pub bytes_per_frame: u32,
    pub channels_per_frame: u32,
    pub bits_per_channel: u32,
    _reserved: u32,
}

impl AudioStreamBasicDescription {
    pub fn is_interleaved(&self) -> bool {
        self.format_flags & FORMAT_NON_INTERLEAVED == 0
    }

    pub fn summary(&self) -> String {
        format!(
            "rate={} ch={} flags=0x{:x} interleaved={} bits={} bytes_per_frame={} bytes_per_packet={} frames_per_packet={} format_id={}",
            self.sample_rate,
            self.channels_per_frame,
            self.format_flags,
            self.is_interleaved(),
            self.bits_per_channel,
            self.bytes_per_frame,
            self.bytes_per_packet,
            self.frames_per_packet,
            status_text(self.format_id as i32),
        )
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AudioBuffer {
    pub number_channels: u32,
    pub data_byte_size: u32,
    pub data: *mut c_void,
}

/// The C struct ends in a variable-length array; `number_buffers` entries follow at offset 8.
#[repr(C)]
pub struct AudioBufferList {
    pub number_buffers: u32,
    pub buffers: [AudioBuffer; 1],
}

type IoProc = unsafe extern "C" fn(
    ObjectId,
    *const c_void,
    *const AudioBufferList,
    *const c_void,
    *mut AudioBufferList,
    *const c_void,
    *mut c_void,
) -> i32;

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
    fn AudioHardwareCreateProcessTap(desc: *mut c_void, out_tap_id: *mut ObjectId) -> i32;
    fn AudioHardwareDestroyProcessTap(tap_id: ObjectId) -> i32;
    fn AudioHardwareCreateAggregateDevice(desc: CFTypeRef, out_device_id: *mut ObjectId) -> i32;
    fn AudioHardwareDestroyAggregateDevice(device_id: ObjectId) -> i32;
    fn AudioDeviceCreateIOProcID(
        device: ObjectId,
        proc_: IoProc,
        client_data: *mut c_void,
        out_id: *mut *mut c_void,
    ) -> i32;
    fn AudioDeviceDestroyIOProcID(device: ObjectId, id: *mut c_void) -> i32;
    fn AudioDeviceStart(device: ObjectId, id: *mut c_void) -> i32;
    fn AudioDeviceStop(device: ObjectId, id: *mut c_void) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeArrayCallBacks: c_void;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    fn CFStringCreateWithBytes(
        alloc: CFTypeRef,
        bytes: *const u8,
        len: isize,
        encoding: u32,
        external: u8,
    ) -> CFStringRef;
    fn CFStringGetLength(s: CFStringRef) -> isize;
    fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
    fn CFStringGetCString(s: CFStringRef, buf: *mut c_char, size: isize, encoding: u32) -> u8;
    fn CFNumberCreate(alloc: CFTypeRef, kind: isize, value: *const c_void) -> CFTypeRef;
    fn CFArrayCreate(
        alloc: CFTypeRef,
        values: *const CFTypeRef,
        count: isize,
        callbacks: *const c_void,
    ) -> CFTypeRef;
    fn CFDictionaryCreate(
        alloc: CFTypeRef,
        keys: *const CFTypeRef,
        values: *const CFTypeRef,
        count: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFTypeRef;
    fn CFRelease(cf: CFTypeRef);
}

// NSNumber, NSArray and NSUUID live here
#[link(name = "Foundation", kind = "framework")]
unsafe extern "C" {}

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Id;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

// libSystem
unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: i32) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

type MsgId = unsafe extern "C" fn(Id, Sel) -> Id;
type MsgIdId = unsafe extern "C" fn(Id, Sel, Id) -> Id;
type MsgSetId = unsafe extern "C" fn(Id, Sel, Id);
type MsgSetBool = unsafe extern "C" fn(Id, Sel, bool);
type MsgSetInt = unsafe extern "C" fn(Id, Sel, isize);
type MsgNumber = unsafe extern "C" fn(Id, Sel, u32) -> Id;
type MsgArray = unsafe extern "C" fn(Id, Sel, *const Id, usize) -> Id;
type MsgVoid = unsafe extern "C" fn(Id, Sel);

/// objc_msgSend cast to the exact C signature of the method it dispatches to.
macro_rules! msg {
    ($ty:ty) => {
        std::mem::transmute::<unsafe extern "C" fn(), $ty>(objc_msgSend)
    };
}

fn sel(name: &CStr) -> Sel {
    // SAFETY: registers or looks up a selector from a NUL-terminated name
    unsafe { sel_registerName(name.as_ptr()) }
}

fn class(name: &CStr) -> Id {
    // SAFETY: looks up a class by NUL-terminated name; null when it isn't loaded
    unsafe { objc_getClass(name.as_ptr()) }
}

/// "560947818 '!obj'" for four-char codes, else the plain number.
pub fn status_text(status: i32) -> String {
    let bytes = status.to_be_bytes();
    if bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
        format!("{status} '{}'", String::from_utf8_lossy(&bytes))
    } else {
        status.to_string()
    }
}

fn check(status: i32, what: &str) -> Result<(), String> {
    if status == 0 {
        Ok(())
    } else {
        Err(format!("{what} failed (OSStatus {})", status_text(status)))
    }
}

/// An owned (+1) CoreFoundation object, released exactly once on drop.
struct Cf(CFTypeRef);

impl Cf {
    fn owned(cf: CFTypeRef) -> Self {
        assert!(!cf.is_null(), "CoreFoundation returned NULL");
        Self(cf)
    }

    fn string(s: &str) -> Self {
        // SAFETY: `s` is valid UTF-8 of `s.len()` bytes; CF copies it
        Self::owned(unsafe {
            CFStringCreateWithBytes(null(), s.as_ptr(), s.len() as isize, UTF8, 0)
        })
    }

    fn number(v: i32) -> Self {
        // SAFETY: points at one i32 matching kCFNumberSInt32Type; CF copies it
        Self::owned(unsafe { CFNumberCreate(null(), CF_NUMBER_SINT32, (&v as *const i32).cast()) })
    }

    /// The array retains each item, so the passed owners release theirs when dropped here.
    fn array(items: Vec<Cf>) -> Self {
        let ptrs: Vec<CFTypeRef> = items.iter().map(|c| c.0).collect();
        // SAFETY: `ptrs` holds live CF objects; kCFTypeArrayCallBacks retains them
        Self::owned(unsafe {
            CFArrayCreate(
                null(),
                ptrs.as_ptr(),
                ptrs.len() as isize,
                &raw const kCFTypeArrayCallBacks,
            )
        })
    }

    /// The dictionary retains keys and values, so the passed owners release theirs when dropped here.
    fn dict(pairs: Vec<(&str, Cf)>) -> Self {
        let keys: Vec<Cf> = pairs.iter().map(|(k, _)| Cf::string(k)).collect();
        let key_ptrs: Vec<CFTypeRef> = keys.iter().map(|c| c.0).collect();
        let value_ptrs: Vec<CFTypeRef> = pairs.iter().map(|(_, v)| v.0).collect();
        // SAFETY: both arrays hold `pairs.len()` live CF objects; the kCFType callbacks retain them
        Self::owned(unsafe {
            CFDictionaryCreate(
                null(),
                key_ptrs.as_ptr(),
                value_ptrs.as_ptr(),
                pairs.len() as isize,
                &raw const kCFTypeDictionaryKeyCallBacks,
                &raw const kCFTypeDictionaryValueCallBacks,
            )
        })
    }
}

impl Drop for Cf {
    fn drop(&mut self) {
        // SAFETY: we hold exactly one reference
        unsafe { CFRelease(self.0) }
    }
}

/// Copies a CFString (or toll-free bridged NSString) into Rust without taking ownership.
fn cf_to_string(s: CFStringRef) -> Option<String> {
    if s.is_null() {
        return None;
    }
    // SAFETY: `s` is a live CFString; the buffer holds the maximum UTF-8 size plus NUL
    unsafe {
        let max = CFStringGetMaximumSizeForEncoding(CFStringGetLength(s), UTF8) + 1;
        let mut buf = vec![0u8; max.max(1) as usize];
        if CFStringGetCString(s, buf.as_mut_ptr().cast(), buf.len() as isize, UTF8) == 0 {
            return None;
        }
        CStr::from_bytes_until_nul(&buf)
            .ok()
            .map(|c| c.to_string_lossy().into_owned())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TccStatus {
    Granted,
    Denied,
    Unknown,
    Unavailable,
}

impl TccStatus {
    fn from_code(code: i32) -> Self {
        match code {
            0 => Self::Granted,
            1 => Self::Denied,
            2 => Self::Unknown,
            _ => Self::Unavailable,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Granted => "0",
            Self::Denied => "1",
            Self::Unknown => "2",
            Self::Unavailable => "unavailable",
        }
    }
}

type Preflight = unsafe extern "C" fn(CFStringRef, *const c_void) -> i32;

/// TCCAccessPreflight from the private TCC framework; the dlopen handle stays open for the process lifetime so
/// the cached symbol stays valid.
fn preflight_fn() -> Option<Preflight> {
    static PREFLIGHT: OnceLock<Option<Preflight>> = OnceLock::new();
    *PREFLIGHT.get_or_init(|| {
        // SAFETY: dlopen/dlsym with NUL-terminated strings; the symbol has the declared C signature
        unsafe {
            let handle = dlopen(
                c"/System/Library/PrivateFrameworks/TCC.framework/TCC".as_ptr(),
                RTLD_LAZY,
            );
            if handle.is_null() {
                return None;
            }
            let sym = dlsym(handle, c"TCCAccessPreflight".as_ptr());
            (!sym.is_null()).then(|| std::mem::transmute::<*mut c_void, Preflight>(sym))
        }
    })
}

/// Audio Capture (process tap) permission of this app, read without prompting.
pub fn tcc_preflight() -> TccStatus {
    let Some(preflight) = preflight_fn() else {
        return TccStatus::Unavailable;
    };
    let service = Cf::string("kTCCServiceAudioCapture");
    // SAFETY: a live CFString service name and a null options dictionary
    TccStatus::from_code(unsafe { preflight(service.0, null()) })
}

fn address(selector: u32, scope: u32) -> PropertyAddress {
    PropertyAddress {
        selector,
        scope,
        element: ELEMENT_MAIN,
    }
}

/// A fixed-size property, with an optional qualifier passed by address with its exact size.
fn get_q<T, Q>(id: ObjectId, selector: u32, scope: u32, qualifier: Option<&Q>) -> Result<T, i32> {
    let (q_size, q_ptr) = qualifier.map_or((0, null()), |q| {
        (size_of::<Q>() as u32, (q as *const Q).cast::<c_void>())
    });
    let mut value = MaybeUninit::<T>::zeroed();
    let mut size = size_of::<T>() as u32;
    // SAFETY: CoreAudio reads `q_size` qualifier bytes and writes at most `size` bytes into `value`
    let status = unsafe {
        AudioObjectGetPropertyData(
            id,
            &address(selector, scope),
            q_size,
            q_ptr,
            &mut size,
            value.as_mut_ptr().cast(),
        )
    };
    if status != 0 {
        return Err(status);
    }
    if size as usize != size_of::<T>() {
        return Err(BAD_SIZE);
    }
    // SAFETY: CoreAudio filled all of it (plain-data types only)
    Ok(unsafe { value.assume_init() })
}

fn get<T>(id: ObjectId, selector: u32, scope: u32) -> Result<T, i32> {
    get_q::<T, ()>(id, selector, scope, None)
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

/// A property holding packed AudioObjectIDs.
fn get_ids(id: ObjectId, selector: u32, scope: u32) -> Vec<ObjectId> {
    let Some((buf, size)) = get_bytes(id, selector, scope) else {
        return Vec::new();
    };
    // SAFETY: the u64 words hold `size` bytes of packed u32 ids
    unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<ObjectId>(), size / 4) }.to_vec()
}

/// A CFString property; the getter hands us a +1 copy, released here.
fn get_string(id: ObjectId, selector: u32) -> Option<String> {
    let s: CFStringRef = get(id, selector, SCOPE_GLOBAL).ok()?;
    if s.is_null() {
        return None;
    }
    let owned = Cf(s);
    cf_to_string(owned.0)
}

pub fn default_output() -> Option<ObjectId> {
    get(SYSTEM_OBJECT, DEFAULT_OUTPUT, SCOPE_GLOBAL)
        .ok()
        .filter(|&id| id != 0)
}

pub fn device_name(id: ObjectId) -> Option<String> {
    get_string(id, NAME)
}

pub fn device_uid(id: ObjectId) -> Option<String> {
    get_string(id, DEVICE_UID)
}

pub fn tap_uid(tap: ObjectId) -> Option<String> {
    get_string(tap, TAP_UID)
}

pub fn nominal_rate(id: ObjectId) -> Option<f64> {
    get(id, NOMINAL_RATE, SCOPE_GLOBAL).ok()
}

/// Number of streams ('stm#') on one side of a device.
pub fn stream_count(id: ObjectId, scope: u32) -> usize {
    get_ids(id, STREAMS, scope).len()
}

/// Channels of each stream ('slay' buffer) on one side of a device.
pub fn stream_channels(id: ObjectId, scope: u32) -> Vec<u32> {
    let Some((buf, size)) = get_bytes(id, STREAM_CONFIGURATION, scope) else {
        return Vec::new();
    };
    if size < 8 {
        return Vec::new();
    }
    let count = (buf[0] as u32 as usize).min((size - 8) / size_of::<AudioBuffer>());
    // SAFETY: `count` buffers fit inside the bytes CoreAudio wrote, starting at offset 8
    let buffers =
        unsafe { std::slice::from_raw_parts(buf.as_ptr().add(1).cast::<AudioBuffer>(), count) };
    buffers.iter().map(|b| b.number_channels).collect()
}

pub fn channels(id: ObjectId, scope: u32) -> u32 {
    stream_channels(id, scope).iter().sum()
}

/// The first device named exactly `name`.
pub fn device_named(name: &str) -> Option<ObjectId> {
    get_ids(SYSTEM_OBJECT, DEVICES, SCOPE_GLOBAL)
        .into_iter()
        .find(|&d| device_name(d).as_deref() == Some(name))
}

/// 'uidd': the qualifier is the address of the CFStringRef, sized as a pointer.
pub fn device_by_uid(uid: &str) -> Option<ObjectId> {
    let cf = Cf::string(uid);
    let qualifier: CFStringRef = cf.0;
    get_q::<ObjectId, CFStringRef>(SYSTEM_OBJECT, UID_TO_DEVICE, SCOPE_GLOBAL, Some(&qualifier))
        .ok()
        .filter(|&id| id != 0)
}

/// 'id2p': CoreAudio's process object for `pid`, None while the process hasn't touched CoreAudio.
pub fn process_object(pid: i32) -> Option<ObjectId> {
    get_q::<ObjectId, i32>(SYSTEM_OBJECT, PID_TO_PROCESS, SCOPE_GLOBAL, Some(&pid))
        .ok()
        .filter(|&id| id != 0)
}

pub fn tap_list() -> Vec<ObjectId> {
    get_ids(SYSTEM_OBJECT, TAP_LIST, SCOPE_GLOBAL)
}

/// The tap's stream format, retried while a freshly created tap still reports '!obj'.
pub fn tap_format(tap: ObjectId) -> Result<AudioStreamBasicDescription, String> {
    let mut status = 0;
    for _ in 0..10 {
        match get(tap, TAP_FORMAT, SCOPE_GLOBAL) {
            Ok(format) => return Ok(format),
            Err(BAD_OBJECT) => {
                status = BAD_OBJECT;
                sleep(Duration::from_millis(50));
            }
            Err(s) => {
                status = s;
                break;
            }
        }
    }
    Err(format!("tap format: OSStatus {}", status_text(status)))
}

/// Destroys an aggregate left behind by a crashed run; Ok(false) when none has `uid`.
pub fn destroy_aggregate_by_uid(uid: &str) -> Result<bool, String> {
    let Some(id) = device_by_uid(uid) else {
        return Ok(false);
    };
    // SAFETY: plain call with a device id
    check(
        unsafe { AudioHardwareDestroyAggregateDevice(id) },
        "AudioHardwareDestroyAggregateDevice",
    )?;
    Ok(true)
}

pub fn destroy_tap(tap: ObjectId) -> Result<(), String> {
    // SAFETY: plain call with a tap id
    check(
        unsafe { AudioHardwareDestroyProcessTap(tap) },
        "AudioHardwareDestroyProcessTap",
    )
}

/// CATapMuteBehavior for process-targeted taps. Global taps keep the default CATapUnmuted (0), and CATapMuted (1)
/// is left out on purpose: nothing here may silence the whole system.
#[derive(Clone, Copy)]
pub enum Mute {
    MutedWhenTapped = 2,
}

/// An owned (+1) CATapDescription, released on drop.
pub struct TapDescription(Id);

impl TapDescription {
    fn new(init: &CStr, processes: &[ObjectId]) -> Result<Self, String> {
        let cls = class(c"CATapDescription");
        if cls.is_null() {
            return Err("CATapDescription is unavailable (needs macOS 14.2+)".into());
        }
        // SAFETY: alloc/init and the NSNumber/NSArray factories through their exact signatures; the pool
        // frees the autoreleased array after init copied it
        let desc = unsafe {
            let pool = objc_autoreleasePoolPush();
            let numbers: Vec<Id> = processes
                .iter()
                .map(|&id| msg!(MsgNumber)(class(c"NSNumber"), sel(c"numberWithUnsignedInt:"), id))
                .collect();
            let array = msg!(MsgArray)(
                class(c"NSArray"),
                sel(c"arrayWithObjects:count:"),
                if numbers.is_empty() {
                    null()
                } else {
                    numbers.as_ptr()
                },
                numbers.len(),
            );
            let desc = msg!(MsgIdId)(msg!(MsgId)(cls, sel(c"alloc")), sel(init), array);
            objc_autoreleasePoolPop(pool);
            desc
        };
        if desc.is_null() {
            return Err(format!("CATapDescription {init:?} returned nil"));
        }
        Ok(Self(desc))
    }

    /// Stereo mix of every process except `processes`; always CATapUnmuted.
    pub fn global_excluding(processes: &[ObjectId]) -> Result<Self, String> {
        Self::new(c"initStereoGlobalTapButExcludeProcesses:", processes)
    }

    /// Stereo mix of only `processes`.
    pub fn mixdown_of(processes: &[ObjectId], mute: Mute) -> Result<Self, String> {
        let desc = Self::new(c"initStereoMixdownOfProcesses:", processes)?;
        // SAFETY: setMuteBehavior: takes an NSInteger
        unsafe { msg!(MsgSetInt)(desc.0, sel(c"setMuteBehavior:"), mute as isize) };
        Ok(desc)
    }

    pub fn set_private(&self, private: bool) {
        // SAFETY: setPrivate: takes a BOOL
        unsafe { msg!(MsgSetBool)(self.0, sel(c"setPrivate:"), private) }
    }

    pub fn set_name(&self, name: &str) {
        let name = Cf::string(name);
        // SAFETY: setName: copies the (toll-free bridged) string
        unsafe { msg!(MsgSetId)(self.0, sel(c"setName:"), name.0.cast_mut()) }
    }

    /// Gives this description an existing tap's UUID, so setting it on that tap ('tdsc') edits it in place.
    pub fn set_uuid(&self, uuid: &str) -> Result<(), String> {
        let text = Cf::string(uuid);
        // SAFETY: NSUUID alloc/initWithUUIDString: (+1, released below) and setUUID:, which copies it
        unsafe {
            let ns = msg!(MsgIdId)(
                msg!(MsgId)(class(c"NSUUID"), sel(c"alloc")),
                sel(c"initWithUUIDString:"),
                text.0.cast_mut(),
            );
            if ns.is_null() {
                return Err(format!("invalid tap UUID {uuid}"));
            }
            msg!(MsgSetId)(self.0, sel(c"setUUID:"), ns);
            msg!(MsgVoid)(ns, sel(c"release"));
        }
        Ok(())
    }

    pub fn uuid(&self) -> Option<String> {
        // SAFETY: UUID and UUIDString getters; the autoreleased string is copied before the pool pops
        unsafe {
            let pool = objc_autoreleasePoolPush();
            let uuid = msg!(MsgId)(self.0, sel(c"UUID"));
            let s = if uuid.is_null() {
                None
            } else {
                cf_to_string(msg!(MsgId)(uuid, sel(c"UUIDString")).cast_const())
            };
            objc_autoreleasePoolPop(pool);
            s
        }
    }
}

impl Drop for TapDescription {
    fn drop(&mut self) {
        // SAFETY: we own the one reference alloc/init returned
        unsafe { msg!(MsgVoid)(self.0, sel(c"release")) }
    }
}

/// A process tap, destroyed on drop.
pub struct TapGuard {
    pub id: ObjectId,
}

impl TapGuard {
    pub fn create(desc: &TapDescription) -> Result<Self, String> {
        let mut id = 0;
        // SAFETY: a live CATapDescription and an out pointer to one id
        check(
            unsafe { AudioHardwareCreateProcessTap(desc.0, &mut id) },
            "AudioHardwareCreateProcessTap",
        )?;
        Ok(Self { id })
    }

    /// 'tdsc': the data is the address of the CATapDescription pointer, sized as a pointer.
    pub fn set_description(&self, desc: &TapDescription) -> Result<(), String> {
        let ptr: Id = desc.0;
        // SAFETY: passes a pointer to one object pointer with its size
        let status = unsafe {
            AudioObjectSetPropertyData(
                self.id,
                &address(TAP_DESCRIPTION, SCOPE_GLOBAL),
                0,
                null(),
                size_of::<Id>() as u32,
                (&ptr as *const Id).cast(),
            )
        };
        check(status, "set kAudioTapPropertyDescription")
    }
}

impl Drop for TapGuard {
    fn drop(&mut self) {
        let _ = destroy_tap(self.id);
    }
}

pub struct AggregateSpec<'a> {
    pub uid: &'a str,
    pub name: &'a str,
    pub private: bool,
    /// Drift-compensate the tap against the main sub-device's clock.
    pub drift: bool,
    /// Also the clock master; None makes a tap-only aggregate.
    pub main_subdevice: Option<&'a str>,
}

/// Leaves "tapautostart" unset: the tap runs only while someone does IO on the aggregate.
fn aggregate_dictionary(spec: &AggregateSpec, tap_uid: &str) -> Cf {
    let tap = Cf::dict(vec![
        ("uid", Cf::string(tap_uid)),
        ("drift", Cf::number(spec.drift.into())),
    ]);
    let mut pairs = vec![
        ("uid", Cf::string(spec.uid)),
        ("name", Cf::string(spec.name)),
        ("private", Cf::number(spec.private.into())),
        ("taps", Cf::array(vec![tap])),
    ];
    if let Some(sub) = spec.main_subdevice {
        pairs.push((
            "subdevices",
            Cf::array(vec![Cf::dict(vec![("uid", Cf::string(sub))])]),
        ));
        pairs.push(("master", Cf::string(sub)));
    }
    Cf::dict(pairs)
}

/// An aggregate device, destroyed on drop.
pub struct AggregateGuard {
    pub id: ObjectId,
}

impl AggregateGuard {
    fn create(spec: &AggregateSpec, tap_uid: &str) -> Result<Self, String> {
        let desc = aggregate_dictionary(spec, tap_uid);
        let mut id = 0;
        // SAFETY: a live CFDictionary and an out pointer to one id
        check(
            unsafe { AudioHardwareCreateAggregateDevice(desc.0, &mut id) },
            "AudioHardwareCreateAggregateDevice",
        )?;
        Ok(Self { id })
    }
}

impl Drop for AggregateGuard {
    fn drop(&mut self) {
        // SAFETY: plain call with a device id we created
        unsafe { AudioHardwareDestroyAggregateDevice(self.id) };
    }
}

/// A tap and the aggregate that exposes it. Fields drop in order, so the aggregate goes before its tap; keep an
/// IoProcGuard in a later local so it drops first.
pub struct TapDevice {
    pub aggregate: AggregateGuard,
    pub tap: TapGuard,
    pub tap_uid: String,
}

impl TapDevice {
    /// The caller still owns (and releases) `desc`; the tap keeps its own copy.
    pub fn create(desc: &TapDescription, spec: &AggregateSpec) -> Result<Self, String> {
        let tap = TapGuard::create(desc)?;
        // CoreAudio's 'tuid' is authoritative for the aggregate's tap list and later 'tdsc' edits
        let tap_uid = tap_uid(tap.id)
            .or_else(|| desc.uuid())
            .ok_or("tap has no UID")?;
        let aggregate = AggregateGuard::create(spec, &tap_uid)?;
        Ok(Self {
            aggregate,
            tap,
            tap_uid,
        })
    }
}

/// AudioHardwareIOProcStreamUsage as u64 words (8-byte aligned) plus its exact byte size, 12 + 4 * n:
/// mIOProc at 0, mNumberStreams at 8, mStreamIsOn[n] from 12.
pub fn stream_usage(io_proc: *mut c_void, enabled: &[bool]) -> (Vec<u64>, u32) {
    let size = 12 + 4 * enabled.len();
    let mut words = vec![0u64; size.div_ceil(8)];
    // SAFETY: views the words' own bytes; u8 has no alignment needs
    let bytes =
        unsafe { std::slice::from_raw_parts_mut(words.as_mut_ptr().cast::<u8>(), words.len() * 8) };
    bytes[..8].copy_from_slice(&(io_proc as usize).to_ne_bytes());
    bytes[8..12].copy_from_slice(&(enabled.len() as u32).to_ne_bytes());
    for (i, &on) in enabled.iter().enumerate() {
        bytes[12 + 4 * i..16 + 4 * i].copy_from_slice(&u32::from(on).to_ne_bytes());
    }
    (words, size as u32)
}

/// Peak and sum of squares over every sample of the enabled buffers.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Scan {
    peak: f32,
    sum_sq: f64,
    samples: u64,
    frames: u64,
}

fn dbfs(x: f64) -> f64 {
    if x > 0.0 {
        20.0 * x.log10()
    } else {
        f64::NEG_INFINITY
    }
}

impl Scan {
    /// (peak dBFS, RMS dBFS, frames); -inf for silence.
    pub fn levels(&self) -> (f64, f64, u64) {
        let rms = if self.samples == 0 {
            0.0
        } else {
            (self.sum_sq / self.samples as f64).sqrt()
        };
        (dbfs(f64::from(self.peak)), dbfs(rms), self.frames)
    }
}

/// The buffers of one f32 AudioBufferList, interleaved (one buffer of N channels) or not (N one-channel
/// buffers); each buffer's channel count says which.
#[derive(Clone, Copy)]
pub struct BufferListRef<'a>(&'a [AudioBuffer]);

impl<'a> BufferListRef<'a> {
    /// # Safety
    /// `list` is null or points to an AudioBufferList with `number_buffers` entries, each with null `data` or
    /// `data_byte_size` bytes of f32 samples, all valid and unaliased by writers for `'a`.
    pub unsafe fn new(list: *const AudioBufferList) -> Self {
        if list.is_null() {
            return Self(&[]);
        }
        // SAFETY: (caller) the entries follow the count at offset 8
        unsafe {
            let first = list.cast::<u8>().add(offset_of!(AudioBufferList, buffers));
            Self(std::slice::from_raw_parts(
                first.cast(),
                (*list).number_buffers as usize,
            ))
        }
    }

    /// Buffers with data, as (samples, channels); disabled streams come with null data or zero size.
    fn enabled(self) -> impl Iterator<Item = (&'a [f32], usize)> {
        self.0
            .iter()
            .filter(|b| !b.data.is_null() && b.data_byte_size > 0)
            // SAFETY: `new`'s contract
            .map(|b| unsafe {
                (
                    std::slice::from_raw_parts(b.data.cast::<f32>(), b.data_byte_size as usize / 4),
                    b.number_channels.max(1) as usize,
                )
            })
    }

    pub fn scan(self) -> Scan {
        let mut scan = Scan::default();
        for (i, (samples, channels)) in self.enabled().enumerate() {
            if i == 0 {
                scan.frames = (samples.len() / channels) as u64;
            }
            for &s in samples {
                scan.peak = scan.peak.max(s.abs());
                scan.sum_sq += f64::from(s) * f64::from(s);
            }
            scan.samples += samples.len() as u64;
        }
        scan
    }

    /// Pushes the last two enabled channels into `ring` as stereo frames (a mono source feeds both sides);
    /// returns the frames stored. Last, because CoreAudio puts the tap stream after any sub-device inputs that
    /// IOProcStreamUsage failed to disable. No allocation.
    pub fn push_stereo(self, ring: &Ring) -> usize {
        // (samples, stride, offset) of a channel
        let mut sources: [Option<(&[f32], usize, usize)>; 2] = [None, None];
        for (samples, channels) in self.enabled() {
            for offset in 0..channels {
                sources = [sources[1], Some((samples, channels, offset))];
            }
        }
        let Some(right) = sources[1] else {
            return 0;
        };
        let left = sources[0].unwrap_or(right);
        let frames = (left.0.len() / left.1).min(right.0.len() / right.1);
        ring.push_frames(frames, |i| {
            [left.0[i * left.1 + left.2], right.0[i * right.1 + right.2]]
        })
    }
}

fn pack([l, r]: [f32; 2]) -> u64 {
    u64::from(l.to_bits()) | u64::from(r.to_bits()) << 32
}

fn unpack(v: u64) -> [f32; 2] {
    [f32::from_bits(v as u32), f32::from_bits((v >> 32) as u32)]
}

/// Lock-free single-producer single-consumer ring of stereo f32 frames, each stored as one AtomicU64 so a
/// misbehaving extra thread can only scramble data, never race memory. Full means new frames are dropped and
/// counted.
pub struct Ring {
    frames: Box<[AtomicU64]>,
    read: AtomicUsize,
    write: AtomicUsize,
    dropped: AtomicU64,
}

impl Ring {
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0);
        Self {
            frames: (0..capacity).map(|_| AtomicU64::new(0)).collect(),
            read: AtomicUsize::new(0),
            write: AtomicUsize::new(0),
            dropped: AtomicU64::new(0),
        }
    }

    /// Producer side: stores `frame(0..frames)` until full and counts the rest as dropped.
    pub fn push_frames(&self, frames: usize, frame: impl Fn(usize) -> [f32; 2]) -> usize {
        let cap = self.frames.len();
        let w = self.write.load(Relaxed);
        let r = self.read.load(Acquire);
        let n = frames.min(cap - w.wrapping_sub(r));
        for i in 0..n {
            self.frames[w.wrapping_add(i) % cap].store(pack(frame(i)), Relaxed);
        }
        self.write.store(w.wrapping_add(n), Release);
        if n < frames {
            self.dropped.fetch_add((frames - n) as u64, Relaxed);
        }
        n
    }

    /// Consumer side: moves up to `out.len()` frames into `out`.
    pub fn pop_frames(&self, out: &mut [[f32; 2]]) -> usize {
        let cap = self.frames.len();
        let r = self.read.load(Relaxed);
        let w = self.write.load(Acquire);
        let n = out.len().min(w.wrapping_sub(r));
        for (i, o) in out[..n].iter_mut().enumerate() {
            *o = unpack(self.frames[r.wrapping_add(i) % cap].load(Relaxed));
        }
        self.read.store(r.wrapping_add(n), Release);
        n
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Relaxed)
    }
}

/// Interleaved F32_LE bytes, as camilladsp's Stdin capture reads them.
pub fn f32_le_bytes(frames: &[[f32; 2]], out: &mut Vec<u8>) {
    out.extend(frames.iter().flatten().flat_map(|s| s.to_le_bytes()));
}

/// What the IOProc saw, plus the optional ring it feeds. Written only from the IO thread.
#[derive(Default)]
pub struct CaptureContext {
    callbacks: AtomicU64,
    frames: AtomicU64,
    samples: AtomicU64,
    peak_bits: AtomicU32,
    sum_sq_bits: AtomicU64,
    ring: Option<Ring>,
}

impl CaptureContext {
    pub fn new(ring: Option<Ring>) -> Arc<Self> {
        Arc::new(Self {
            ring,
            ..Self::default()
        })
    }

    pub fn ring(&self) -> Option<&Ring> {
        self.ring.as_ref()
    }

    fn record(&self, scan: Scan) {
        self.callbacks.fetch_add(1, Relaxed);
        self.frames.fetch_add(scan.frames, Relaxed);
        self.samples.fetch_add(scan.samples, Relaxed);
        // bit order matches numeric order for non-negative floats
        self.peak_bits.fetch_max(scan.peak.to_bits(), Relaxed);
        let _ = self.sum_sq_bits.try_update(Relaxed, Relaxed, |bits| {
            Some((f64::from_bits(bits) + scan.sum_sq).to_bits())
        });
    }

    /// (callbacks, totals) since the last take, then starts over.
    pub fn take(&self) -> (u64, Scan) {
        (
            self.callbacks.swap(0, Relaxed),
            Scan {
                peak: f32::from_bits(self.peak_bits.swap(0, Relaxed)),
                sum_sq: f64::from_bits(self.sum_sq_bits.swap(0, Relaxed)),
                samples: self.samples.swap(0, Relaxed),
                frames: self.frames.swap(0, Relaxed),
            },
        )
    }
}

/// RT IOProc: measures the input, feeds the ring if any, and silences any output. No allocation, locks or syscalls.
unsafe extern "C" fn capture_proc(
    _device: ObjectId,
    _now: *const c_void,
    input: *const AudioBufferList,
    _input_time: *const c_void,
    output: *mut AudioBufferList,
    _output_time: *const c_void,
    client: *mut c_void,
) -> i32 {
    // SAFETY: `client` is the CaptureContext the IoProcGuard keeps alive until after AudioDeviceDestroyIOProcID
    let ctx = unsafe { &*client.cast::<CaptureContext>() };
    // SAFETY: CoreAudio's input list is valid for this call
    let input = unsafe { BufferListRef::new(input) };
    ctx.record(input.scan());
    if let Some(ring) = &ctx.ring {
        input.push_stereo(ring);
    }
    // an aggregate with an output sub-device must not play whatever was in its buffers
    // SAFETY: CoreAudio's output list is valid and ours to write for this call
    for b in unsafe { BufferListRef::new(output) }.0 {
        if !b.data.is_null() {
            // SAFETY: `data` holds `data_byte_size` writable bytes
            unsafe { std::ptr::write_bytes(b.data.cast::<u8>(), 0, b.data_byte_size as usize) };
        }
    }
    0
}

/// An IOProc on a device running `capture_proc`; drop stops it, then destroys it, then releases the context.
pub struct IoProcGuard {
    device: ObjectId,
    id: *mut c_void,
    started: bool,
    _context: Arc<CaptureContext>,
}

impl IoProcGuard {
    pub fn create(device: ObjectId, context: Arc<CaptureContext>) -> Result<Self, String> {
        let mut id = null_mut();
        // SAFETY: `context` lives in the guard until after AudioDeviceDestroyIOProcID
        let status = unsafe {
            AudioDeviceCreateIOProcID(
                device,
                capture_proc,
                Arc::as_ptr(&context).cast_mut().cast(),
                &mut id,
            )
        };
        check(status, "AudioDeviceCreateIOProcID")?;
        Ok(Self {
            device,
            id,
            started: false,
            _context: context,
        })
    }

    /// Enables only the input streams marked true for this IOProc; set before `start`.
    pub fn set_stream_usage(&self, enabled: &[bool]) -> Result<(), String> {
        let (words, size) = stream_usage(self.id, enabled);
        // SAFETY: `words` holds `size` bytes of AudioHardwareIOProcStreamUsage
        let status = unsafe {
            AudioObjectSetPropertyData(
                self.device,
                &address(STREAM_USAGE, SCOPE_INPUT),
                0,
                null(),
                size,
                words.as_ptr().cast(),
            )
        };
        check(status, "set kAudioDevicePropertyIOProcStreamUsage")
    }

    pub fn start(&mut self) -> Result<(), String> {
        // SAFETY: our device and IOProc id
        check(
            unsafe { AudioDeviceStart(self.device, self.id) },
            "AudioDeviceStart",
        )?;
        self.started = true;
        Ok(())
    }
}

impl Drop for IoProcGuard {
    fn drop(&mut self) {
        // SAFETY: our device and IOProc id; AudioDeviceStop returns after the last callback
        unsafe {
            if self.started {
                AudioDeviceStop(self.device, self.id);
            }
            AudioDeviceDestroyIOProcID(self.device, self.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffi_layouts_match_c() {
        assert_eq!(size_of::<AudioStreamBasicDescription>(), 40);
        assert_eq!(size_of::<AudioBuffer>(), 16);
        assert_eq!(offset_of!(AudioBufferList, buffers), 8);
        assert_eq!(size_of::<PropertyAddress>(), 12);
    }

    #[test]
    fn stream_usage_layout() {
        let proc_id = 0x1234_5678_9abc_usize as *mut c_void;
        let (words, size) = stream_usage(proc_id, &[false, false, true]);
        assert_eq!(size, 12 + 4 * 3);
        assert_eq!(words.len(), 3);
        // SAFETY: views the words' own bytes
        let bytes =
            unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), size as usize) };
        let u32_at = |o: usize| u32::from_ne_bytes(bytes[o..o + 4].try_into().unwrap());
        assert_eq!(
            usize::from_ne_bytes(bytes[..8].try_into().unwrap()),
            0x1234_5678_9abc
        );
        assert_eq!(u32_at(8), 3);
        assert_eq!([u32_at(12), u32_at(16), u32_at(20)], [0, 0, 1]);
        assert_eq!(stream_usage(proc_id, &[true]).1, 16);
        assert_eq!(stream_usage(proc_id, &[]).1, 12);
    }

    #[repr(C)]
    struct List3 {
        number_buffers: u32,
        buffers: [AudioBuffer; 3],
    }

    fn buffer(samples: &mut [f32], channels: u32) -> AudioBuffer {
        AudioBuffer {
            number_channels: channels,
            data_byte_size: (samples.len() * 4) as u32,
            data: samples.as_mut_ptr().cast(),
        }
    }

    fn disabled() -> AudioBuffer {
        AudioBuffer {
            number_channels: 2,
            data_byte_size: 64,
            data: null_mut(),
        }
    }

    /// L = [0.5, 0.1], R = [-0.25, 0.2]; disabled buffers that would add 9.0 must be skipped.
    fn check_list(list: &List3) {
        // SAFETY: List3 has AudioBufferList's layout with 3 entries backed by live vectors
        let view = unsafe { BufferListRef::new((list as *const List3).cast()) };
        let (peak, rms, frames) = view.scan().levels();
        assert!((peak - 20.0 * 0.5f64.log10()).abs() < 1e-6, "{peak}");
        let expected_rms = 20.0 * ((0.25 + 0.0625 + 0.01 + 0.04) / 4.0f64).sqrt().log10();
        assert!((rms - expected_rms).abs() < 1e-5, "{rms} vs {expected_rms}");
        assert_eq!(frames, 2);
        let ring = Ring::new(8);
        assert_eq!(view.push_stereo(&ring), 2);
        let mut out = [[0.0; 2]; 4];
        assert_eq!(ring.pop_frames(&mut out), 2);
        assert_eq!(&out[..2], &[[0.5, -0.25], [0.1, 0.2]]);
        let mut bytes = Vec::new();
        f32_le_bytes(&out[..2], &mut bytes);
        assert_eq!(bytes.len(), 16);
        assert_eq!(&bytes[4..8], &(-0.25f32).to_le_bytes());
    }

    #[test]
    fn interleaved_levels_and_packing() {
        let mut lr = vec![0.5, -0.25, 0.1, 0.2];
        let mut zero_size = vec![9.0f32; 4];
        let mut b = buffer(&mut zero_size, 2);
        b.data_byte_size = 0;
        let list = List3 {
            number_buffers: 3,
            buffers: [disabled(), buffer(&mut lr, 2), b],
        };
        check_list(&list);
    }

    #[test]
    fn non_interleaved_levels_and_packing() {
        let (mut l, mut r) = (vec![0.5, 0.1], vec![-0.25, 0.2]);
        let list = List3 {
            number_buffers: 3,
            buffers: [buffer(&mut l, 1), disabled(), buffer(&mut r, 1)],
        };
        check_list(&list);
    }

    #[test]
    fn sub_device_plus_tap_packs_the_tap_channels() {
        let mut sub = vec![9.0, -9.0, 8.0, -8.0];
        let mut tap = vec![0.5, -0.25, 0.1, 0.2];
        let list = List3 {
            number_buffers: 3,
            buffers: [buffer(&mut sub, 2), disabled(), buffer(&mut tap, 2)],
        };
        // SAFETY: as in check_list
        let view = unsafe { BufferListRef::new((&list as *const List3).cast()) };
        let ring = Ring::new(8);
        assert_eq!(view.push_stereo(&ring), 2);
        let mut out = [[0.0; 2]; 4];
        assert_eq!(ring.pop_frames(&mut out), 2);
        assert_eq!(&out[..2], &[[0.5, -0.25], [0.1, 0.2]]);
    }

    #[test]
    fn mono_source_feeds_both_sides() {
        let mut mono = vec![0.5, -0.25];
        let list = List3 {
            number_buffers: 1,
            buffers: [buffer(&mut mono, 1), disabled(), disabled()],
        };
        // SAFETY: as in check_list
        let view = unsafe { BufferListRef::new((&list as *const List3).cast()) };
        let ring = Ring::new(8);
        assert_eq!(view.push_stereo(&ring), 2);
        let mut out = [[0.0; 2]; 4];
        assert_eq!(ring.pop_frames(&mut out), 2);
        assert_eq!(&out[..2], &[[0.5, 0.5], [-0.25, -0.25]]);
    }

    #[test]
    fn null_lists_read_as_nothing() {
        // SAFETY: null is allowed
        let empty = unsafe { BufferListRef::new(null()) };
        assert_eq!(
            empty.scan().levels(),
            (f64::NEG_INFINITY, f64::NEG_INFINITY, 0)
        );
        assert_eq!(empty.push_stereo(&Ring::new(1)), 0);
    }

    #[test]
    fn ring_wraps_drops_and_round_trips_exact_bits() {
        let ring = Ring::new(4);
        let f = |i: usize| [i as f32, -(i as f32)];
        assert_eq!(ring.push_frames(3, f), 3);
        let mut out = [[0.0f32; 2]; 10];
        assert_eq!(ring.pop_frames(&mut out[..2]), 2);
        assert_eq!(&out[..2], &[f(0), f(1)]);
        let odd = [
            [-0.0, f32::MIN_POSITIVE / 2.0],
            [1.5, f32::MAX],
            [0.031_622_78, -1.0],
        ];
        assert_eq!(ring.push_frames(3, |i| odd[i]), 3);
        assert_eq!(ring.push_frames(2, f), 0);
        assert_eq!(ring.dropped(), 2);
        assert_eq!(ring.pop_frames(&mut out), 4);
        let got: Vec<[u32; 2]> = out[..4]
            .iter()
            .map(|[l, r]| [l.to_bits(), r.to_bits()])
            .collect();
        let want: Vec<[u32; 2]> = [f(2), odd[0], odd[1], odd[2]]
            .iter()
            .map(|[l, r]| [l.to_bits(), r.to_bits()])
            .collect();
        assert_eq!(got, want);
        assert_eq!(ring.pop_frames(&mut out), 0);
    }

    #[test]
    fn capture_context_accumulates_and_resets() {
        let ctx = CaptureContext::new(None);
        let mut s = vec![0.5f32, -0.5];
        let list = List3 {
            number_buffers: 1,
            buffers: [buffer(&mut s, 2), disabled(), disabled()],
        };
        // SAFETY: as in check_list
        let view = unsafe { BufferListRef::new((&list as *const List3).cast()) };
        ctx.record(view.scan());
        ctx.record(view.scan());
        let (callbacks, scan) = ctx.take();
        assert_eq!(callbacks, 2);
        let (peak, rms, frames) = scan.levels();
        assert!(
            (peak - rms).abs() < 1e-9 && (peak + 6.0206).abs() < 1e-3,
            "{peak} {rms}"
        );
        assert_eq!(frames, 2);
        assert_eq!(ctx.take().0, 0);
    }

    #[test]
    fn tcc_codes_and_status_text() {
        assert_eq!(TccStatus::from_code(0), TccStatus::Granted);
        assert_eq!(TccStatus::from_code(1), TccStatus::Denied);
        assert_eq!(TccStatus::from_code(2), TccStatus::Unknown);
        assert_eq!(TccStatus::from_code(-1).code(), "unavailable");
        assert_eq!(status_text(BAD_OBJECT), "560947818 '!obj'");
        assert_eq!(status_text(-50), "-50");
    }
}
