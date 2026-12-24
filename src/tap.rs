//! Core Audio process taps (macOS 14.2+) through raw FFI: the Audio Capture TCC preflight and request,
//! CATapDescription, RAII guards for a tap and the aggregate device that exposes it, and process lookups.

use crate::audio::AudioBuffer;
use crate::spectrum::Ring;
use std::ffi::{CStr, c_char, c_void};
use std::mem::{MaybeUninit, size_of};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub type ObjectId = u32;
type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;
type Id = *mut c_void;
type Sel = *mut c_void;

/// UID and name of the public tap-only aggregate camilladsp captures from.
pub const TAP_AGGREGATE_UID: &str = "dev.local.camillatap.tap";
pub const TAP_AGGREGATE_NAME: &str = "CamillaTap Input";
/// The private aggregate that only exists for a moment to trigger the Audio Capture prompt.
const PERMISSION_AGGREGATE_UID: &str = "dev.local.camillatap.permission";
const PERMISSION_AGGREGATE_NAME: &str = "CamillaTap Permission";
const SPECTRUM_AGGREGATE_UID: &str = "dev.local.camillatap.spectrum";
const SPECTRUM_AGGREGATE_NAME: &str = "CamillaTap Spectrum";
/// Calls stay out of the EQ (and keep their own echo cancellation) when excluded from the tap.
pub const CALL_APP_BUNDLE_IDS: &[&str] = &[
    "com.apple.FaceTime",
    // plays FaceTime and iPhone call audio
    "com.apple.avconferenced",
    "us.zoom.xos",
    "com.hnc.Discord",
    "com.microsoft.teams2",
    "com.tinyspeck.slackmacgap",
    "net.whatsapp.WhatsApp",
    "ru.keepcoder.Telegram",
    "com.kakao.KakaoTalkMac",
];

#[repr(C)]
pub struct PropertyAddress {
    selector: u32,
    scope: u32,
    element: u32,
}

pub const fn fourcc(code: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*code)
}

pub const SYSTEM_OBJECT: ObjectId = 1;
pub const DEFAULT_OUTPUT: u32 = fourcc(b"dOut");
const UID_TO_DEVICE: u32 = fourcc(b"uidd");
const BUNDLE_ID_TO_PLUGIN: u32 = fourcc(b"bidp");
const PID_TO_PROCESS: u32 = fourcc(b"id2p");
const PROCESS_LIST: u32 = fourcc(b"prs#");
const PROCESS_BUNDLE_ID: u32 = fourcc(b"pbid");
const PROCESS_RUNNING_INPUT: u32 = fourcc(b"piri");
const PROCESS_RUNNING_OUTPUT: u32 = fourcc(b"piro");
const NOMINAL_RATE: u32 = fourcc(b"nsrt");
const TAP_LIST: u32 = fourcc(b"tps#");
const SERVICE_RESTARTED: u32 = fourcc(b"srst");
const PROCESSOR_OVERLOAD: u32 = fourcc(b"over");
const IO_PROC_STREAM_USAGE: u32 = fourcc(b"suse");
pub const OBJECT_NAME: u32 = fourcc(b"lnam");
const TAP_UID: u32 = fourcc(b"tuid");
const TAP_DESCRIPTION: u32 = fourcc(b"tdsc");
pub const SCOPE_GLOBAL: u32 = fourcc(b"glob");
pub const SCOPE_INPUT: u32 = fourcc(b"inpt");
const ELEMENT_MAIN: u32 = 0;
/// kAudioHardwareBadPropertySizeError, used when CoreAudio returns fewer bytes than the type needs.
const BAD_SIZE: i32 = fourcc(b"!siz") as i32;
const UTF8: u32 = 0x0800_0100;
const CF_NUMBER_SINT32: isize = 3;
const RTLD_LAZY: i32 = 1;
/// CATapMuteBehavior. CATapMuted (1) is left out on purpose: it would silence the system even with nobody reading.
const TAP_UNMUTED: isize = 0;
const TAP_MUTED_WHEN_TAPPED: isize = 2;

pub type IoProc = unsafe extern "C" fn(
    ObjectId,
    *const c_void,
    *const c_void,
    *const c_void,
    *mut c_void,
    *const c_void,
    *mut c_void,
) -> i32;

pub type PropertyListener =
    unsafe extern "C" fn(ObjectId, u32, *const PropertyAddress, *mut c_void) -> i32;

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
    fn AudioObjectAddPropertyListener(
        id: ObjectId,
        address: *const PropertyAddress,
        listener: PropertyListener,
        client_data: *mut c_void,
    ) -> i32;
    fn AudioObjectRemovePropertyListener(
        id: ObjectId,
        address: *const PropertyAddress,
        listener: PropertyListener,
        client_data: *mut c_void,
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
    pub(crate) fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

// libSystem
unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: i32) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

pub(crate) type MsgId = unsafe extern "C" fn(Id, Sel) -> Id;
type MsgIdId = unsafe extern "C" fn(Id, Sel, Id) -> Id;
pub(crate) type MsgSetId = unsafe extern "C" fn(Id, Sel, Id);
pub(crate) type MsgSetBool = unsafe extern "C" fn(Id, Sel, bool);
type MsgInitDevice = unsafe extern "C" fn(Id, Sel, Id, Id, isize) -> Id;
type MsgSetInt = unsafe extern "C" fn(Id, Sel, isize);
type MsgNumber = unsafe extern "C" fn(Id, Sel, u32) -> Id;
type MsgArray = unsafe extern "C" fn(Id, Sel, *const Id, usize) -> Id;
type MsgVoid = unsafe extern "C" fn(Id, Sel);

/// objc_msgSend cast to the exact C signature of the method it dispatches to.
macro_rules! msg {
    ($ty:ty) => {
        std::mem::transmute::<unsafe extern "C" fn(), $ty>($crate::tap::objc_msgSend)
    };
}
pub(crate) use msg;

pub(crate) fn sel(name: &CStr) -> Sel {
    // SAFETY: registers or looks up a selector from a NUL-terminated name
    unsafe { sel_registerName(name.as_ptr()) }
}

pub(crate) fn class(name: &CStr) -> Id {
    // SAFETY: looks up a class by NUL-terminated name; null when it isn't loaded
    unsafe { objc_getClass(name.as_ptr()) }
}

/// "560947818 '!obj'" for four-char codes, else the plain number.
fn status_text(status: i32) -> String {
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
    preflight("kTCCServiceAudioCapture")
}

/// Microphone permission of this app, which reading any input device needs; read without prompting.
pub fn microphone_preflight() -> TccStatus {
    preflight("kTCCServiceMicrophone")
}

fn preflight(service: &str) -> TccStatus {
    let Some(preflight) = preflight_fn() else {
        return TccStatus::Unavailable;
    };
    let service = Cf::string(service);
    // SAFETY: a live CFString service name and a null options dictionary
    TccStatus::from_code(unsafe { preflight(service.0, null()) })
}

/// Shows the Audio Capture prompt when macOS hasn't asked yet: briefly runs IO on a private, non-muting tap so
/// nothing is ever silenced before permission exists. Blocks only as long as CoreAudio takes to start the IO.
pub fn request_audio_capture_permission() -> TccStatus {
    let status = tcc_preflight();
    if status != TccStatus::Unknown {
        return status;
    }
    let _ = (|| -> Result<(), String> {
        let desc = TapDescription::global_excluding_unmuted(&[])?;
        desc.set_private(true);
        desc.set_name(PERMISSION_AGGREGATE_NAME);
        let dev = TapDevice::create(
            &desc,
            &AggregateSpec {
                uid: PERMISSION_AGGREGATE_UID,
                name: PERMISSION_AGGREGATE_NAME,
                private: true,
                output_uid: None,
            },
        )?;
        // a later local, so the IOProc stops before the aggregate and tap go away
        let mut io = IoProcGuard::create(dev.aggregate.id, noop_proc, null_mut())?;
        io.start()
    })();
    tcc_preflight()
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

pub fn get<T>(id: ObjectId, selector: u32, scope: u32) -> Result<T, i32> {
    get_q::<T, ()>(id, selector, scope, None)
}

/// A variable-size property and its size in bytes, read into u64 words so struct data inside is 8-byte aligned.
pub fn get_bytes(id: ObjectId, selector: u32, scope: u32) -> Option<(Vec<u64>, usize)> {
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

/// A property holding packed AudioObjectIDs; empty when it can't be read.
pub fn get_ids(id: ObjectId, selector: u32, scope: u32) -> Vec<ObjectId> {
    let Some((buf, size)) = get_bytes(id, selector, scope) else {
        return Vec::new();
    };
    // SAFETY: the u64 words hold `size` bytes of packed u32 ids
    unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<ObjectId>(), size / 4) }.to_vec()
}

/// Sets a fixed-size global property; `what` names the change in the error.
pub fn set<T>(id: ObjectId, selector: u32, value: &T, what: &str) -> Result<(), String> {
    set_in(id, selector, SCOPE_GLOBAL, value, what)
}

/// `set` in another scope.
pub fn set_in<T>(
    id: ObjectId,
    selector: u32,
    scope: u32,
    value: &T,
    what: &str,
) -> Result<(), String> {
    // SAFETY: passes a pointer to one `T` with its size
    let status = unsafe {
        AudioObjectSetPropertyData(
            id,
            &address(selector, scope),
            0,
            null(),
            size_of::<T>() as u32,
            (value as *const T).cast(),
        )
    };
    check(status, what)
}

/// A CFString property; the getter hands us a +1 copy, released here.
pub fn get_string(id: ObjectId, selector: u32) -> Option<String> {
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

pub fn set_default_output(id: ObjectId) -> Result<(), String> {
    // ahead of the listener, which can run after the caller has already gone on
    mark_default_output_changed();
    set(
        SYSTEM_OBJECT,
        DEFAULT_OUTPUT,
        &id,
        "switch the macOS output",
    )
}

pub fn tap_uid(tap: ObjectId) -> Option<String> {
    get_string(tap, TAP_UID)
}

pub fn nominal_rate(id: ObjectId) -> Option<f64> {
    get(id, NOMINAL_RATE, SCOPE_GLOBAL).ok()
}

/// Returns before the device has switched.
pub fn set_nominal_rate(id: ObjectId, rate: f64) -> Result<(), String> {
    set(id, NOMINAL_RATE, &rate, "set the nominal sample rate")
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

/// Whether `process` is really doing both input and output IO; true when that can't be read.
pub fn process_runs_io(process: ObjectId) -> bool {
    [PROCESS_RUNNING_INPUT, PROCESS_RUNNING_OUTPUT]
        .iter()
        .all(|&s| get::<u32>(process, s, SCOPE_GLOBAL).unwrap_or(1) != 0)
}

/// `bundle` is one of `targets` or a helper inside one (e.g. "com.hnc.Discord.helper"), which Electron apps play
/// their audio from.
pub fn matches_bundle_id(bundle: &str, targets: &[&str]) -> bool {
    targets.iter().any(|t| {
        bundle
            .strip_prefix(t)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
    })
}

/// CoreAudio process objects ('prs#') whose bundle ID ('pbid') matches one of `bundle_ids`.
pub fn process_objects_by_bundle_ids(bundle_ids: &[&str]) -> Vec<ObjectId> {
    get_ids(SYSTEM_OBJECT, PROCESS_LIST, SCOPE_GLOBAL)
        .into_iter()
        .filter(|&p| {
            get_string(p, PROCESS_BUNDLE_ID).is_some_and(|b| matches_bundle_id(&b, bundle_ids))
        })
        .collect()
}

/// coreaudiod restarted since the engine loop last looked, so every object id read before is stale.
pub static COREAUDIO_RESTARTED: AtomicBool = AtomicBool::new(false);
/// CoreAudio's process list ('prs#') changed since the engine loop last scanned call apps.
pub static PROCESSES_CHANGED: AtomicBool = AtomicBool::new(true);
/// macOS default output device ('dOut') changed since the UI last read it.
pub static DEFAULT_OUTPUT_CHANGED: AtomicBool = AtomicBool::new(true);
/// When the default output last changed, see `default_output_settle`.
static DEFAULT_OUTPUT_CHANGED_AT: Mutex<Option<Instant>> = Mutex::new(None);
const DEFAULT_OUTPUT_SETTLE: Duration = Duration::from_millis(500);

pub fn mark_default_output_changed() {
    *DEFAULT_OUTPUT_CHANGED_AT.lock().unwrap() = Some(Instant::now());
}

/// How long to still leave camilladsp's devices alone: its AudioUnit moves to a new default output by itself, and
/// closing it meanwhile deadlocks inside CoreAudio.
pub fn default_output_settle() -> Duration {
    DEFAULT_OUTPUT_CHANGED_AT
        .lock()
        .unwrap()
        .map_or(Duration::ZERO, |t| {
            DEFAULT_OUTPUT_SETTLE.saturating_sub(t.elapsed())
        })
}

unsafe extern "C" fn on_service_restarted(
    _id: ObjectId,
    _count: u32,
    _addresses: *const PropertyAddress,
    _client: *mut c_void,
) -> i32 {
    COREAUDIO_RESTARTED.store(true, Ordering::SeqCst);
    PROCESSES_CHANGED.store(true, Ordering::Release);
    DEFAULT_OUTPUT_CHANGED.store(true, Ordering::Release);
    0
}

unsafe extern "C" fn on_processes_changed(
    _id: ObjectId,
    _count: u32,
    _addresses: *const PropertyAddress,
    _client: *mut c_void,
) -> i32 {
    PROCESSES_CHANGED.store(true, Ordering::Release);
    0
}

unsafe extern "C" fn on_default_output_changed(
    _id: ObjectId,
    _count: u32,
    _addresses: *const PropertyAddress,
    _client: *mut c_void,
) -> i32 {
    mark_default_output_changed();
    DEFAULT_OUTPUT_CHANGED.store(true, Ordering::Release);
    0
}

/// Sets `COREAUDIO_RESTARTED` whenever coreaudiod restarts ('srst').
pub fn watch_coreaudio_restarts() -> Result<(), String> {
    let addr = address(SERVICE_RESTARTED, SCOPE_GLOBAL);
    // SAFETY: the listener is a static function that ignores its client data
    check(
        unsafe {
            AudioObjectAddPropertyListener(SYSTEM_OBJECT, &addr, on_service_restarted, null_mut())
        },
        "AudioObjectAddPropertyListener",
    )
}

/// Sets `PROCESSES_CHANGED` whenever an audio process starts or exits ('prs#').
pub fn watch_process_list() -> Result<(), String> {
    let addr = address(PROCESS_LIST, SCOPE_GLOBAL);
    // SAFETY: the listener is a static function that ignores its client data
    check(
        unsafe {
            AudioObjectAddPropertyListener(SYSTEM_OBJECT, &addr, on_processes_changed, null_mut())
        },
        "AudioObjectAddPropertyListener(prs#)",
    )
}

/// Sets `DEFAULT_OUTPUT_CHANGED` whenever macOS switches the default output device ('dOut').
pub fn watch_default_output() -> Result<(), String> {
    let addr = address(DEFAULT_OUTPUT, SCOPE_GLOBAL);
    // SAFETY: the listener is a static function that ignores its client data
    check(
        unsafe {
            AudioObjectAddPropertyListener(
                SYSTEM_OBJECT,
                &addr,
                on_default_output_changed,
                null_mut(),
            )
        },
        "AudioObjectAddPropertyListener(dOut)",
    )
}

/// Calls `listener`, without client data, when a property changes, until dropped.
pub struct ListenerGuard {
    id: ObjectId,
    selector: u32,
    scope: u32,
    listener: PropertyListener,
}

impl ListenerGuard {
    pub fn new(
        id: ObjectId,
        selector: u32,
        scope: u32,
        listener: PropertyListener,
    ) -> Result<Self, String> {
        let addr = address(selector, scope);
        // SAFETY: the listener is a static function that gets no client data
        check(
            unsafe { AudioObjectAddPropertyListener(id, &addr, listener, null_mut()) },
            "AudioObjectAddPropertyListener",
        )?;
        Ok(Self {
            id,
            selector,
            scope,
            listener,
        })
    }
}

impl Drop for ListenerGuard {
    fn drop(&mut self) {
        let addr = address(self.selector, self.scope);
        // SAFETY: the same listener and client data `new` added
        unsafe { AudioObjectRemovePropertyListener(self.id, &addr, self.listener, null_mut()) };
    }
}

/// IO cycles missed on any device an `OverloadWatch` is on.
// static, so a notification still in flight while its watch is removed can't touch freed memory
pub static OVERLOADS: AtomicU64 = AtomicU64::new(0);

unsafe extern "C" fn on_overload(
    _id: ObjectId,
    _count: u32,
    _addresses: *const PropertyAddress,
    _client: *mut c_void,
) -> i32 {
    OVERLOADS.fetch_add(1, Ordering::Relaxed);
    0
}

/// Counts a device's missed IO cycles ('over') in `OVERLOADS` until dropped.
pub struct OverloadWatch {
    device: ObjectId,
}

impl OverloadWatch {
    pub fn new(device: ObjectId) -> Result<Self, String> {
        let addr = address(PROCESSOR_OVERLOAD, SCOPE_GLOBAL);
        // SAFETY: the listener is a static function that ignores its client data
        check(
            unsafe { AudioObjectAddPropertyListener(device, &addr, on_overload, null_mut()) },
            "AudioObjectAddPropertyListener(over)",
        )?;
        Ok(Self { device })
    }
}

impl Drop for OverloadWatch {
    fn drop(&mut self) {
        let addr = address(PROCESSOR_OVERLOAD, SCOPE_GLOBAL);
        // SAFETY: the same listener and client data `new` added
        unsafe { AudioObjectRemovePropertyListener(self.device, &addr, on_overload, null_mut()) };
    }
}

/// The audio server plug-in with this bundle id, None when it isn't installed.
pub fn plugin_by_bundle_id(id: &str) -> Option<ObjectId> {
    let cf = Cf::string(id);
    let qualifier: CFStringRef = cf.0;
    get_q::<ObjectId, CFStringRef>(
        SYSTEM_OBJECT,
        BUNDLE_ID_TO_PLUGIN,
        SCOPE_GLOBAL,
        Some(&qualifier),
    )
    .ok()
    .filter(|&id| id != 0)
}

/// Sets a CFString property.
pub fn set_text(id: ObjectId, selector: u32, text: &str) -> Result<(), String> {
    let cf = Cf::string(text);
    set(id, selector, &cf.0, "set a text property")
}

/// Destroys a leftover aggregate (`uid`) and any leftover taps named `tap_name` from a crashed run.
pub fn destroy_leftovers(uid: &str, tap_name: &str) {
    if let Some(id) = device_by_uid(uid) {
        // SAFETY: plain call with a device id we looked up by UID
        unsafe { AudioHardwareDestroyAggregateDevice(id) };
    }
    for tap in get_ids(SYSTEM_OBJECT, TAP_LIST, SCOPE_GLOBAL) {
        if get_string(tap, OBJECT_NAME).as_deref() == Some(tap_name) {
            // SAFETY: plain call with a tap id from CoreAudio's tap list
            unsafe { AudioHardwareDestroyProcessTap(tap) };
        }
    }
}

/// An owned (+1) CATapDescription, released on drop.
pub struct TapDescription(Id);

impl TapDescription {
    /// `device` is the UID that an `init` ending in `andDeviceUID:withStream:` takes, always with its first stream.
    fn new(init: &CStr, processes: &[ObjectId], device: Option<&str>) -> Result<Self, String> {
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
            let desc = msg!(MsgId)(cls, sel(c"alloc"));
            let desc = match device.map(Cf::string) {
                Some(uid) => msg!(MsgInitDevice)(desc, sel(init), array, uid.0.cast_mut(), 0),
                None => msg!(MsgIdId)(desc, sel(init), array),
            };
            objc_autoreleasePoolPop(pool);
            desc
        };
        if desc.is_null() {
            return Err(format!("CATapDescription {init:?} returned nil"));
        }
        Ok(Self(desc))
    }

    /// Stereo mix of every process except `processes`, with the given CATapMuteBehavior.
    fn global_excluding(processes: &[ObjectId], mute: isize) -> Result<Self, String> {
        let desc = Self::new(c"initStereoGlobalTapButExcludeProcesses:", processes, None)?;
        // SAFETY: setMuteBehavior: takes an NSInteger
        unsafe { msg!(MsgSetInt)(desc.0, sel(c"setMuteBehavior:"), mute) };
        Ok(desc)
    }

    /// CATapMutedWhenTapped: tapped processes go silent on their own outputs only while someone reads the tap.
    pub fn global_excluding_muted(processes: &[ObjectId]) -> Result<Self, String> {
        Self::global_excluding(processes, TAP_MUTED_WHEN_TAPPED)
    }

    /// CATapMutedWhenTapped, but only what goes to the first stream of the output `device`, with that stream's
    /// channels. The stereo mix halves the level of an output with four channels.
    pub fn device_excluding_muted(processes: &[ObjectId], device: &str) -> Result<Self, String> {
        let init = c"initExcludingProcesses:andDeviceUID:withStream:";
        let desc = Self::new(init, processes, Some(device))?;
        // SAFETY: setMuteBehavior: takes an NSInteger
        unsafe { msg!(MsgSetInt)(desc.0, sel(c"setMuteBehavior:"), TAP_MUTED_WHEN_TAPPED) };
        Ok(desc)
    }

    /// CATapUnmuted: tapped processes keep playing as before.
    pub fn global_excluding_unmuted(processes: &[ObjectId]) -> Result<Self, String> {
        Self::global_excluding(processes, TAP_UNMUTED)
    }

    /// CATapUnmuted stereo mix of only `processes`, for measuring what one of them plays.
    #[cfg(test)]
    pub fn mix_of(processes: &[ObjectId]) -> Result<Self, String> {
        let desc = Self::new(c"initStereoMixdownOfProcesses:", processes, None)?;
        // SAFETY: setMuteBehavior: takes an NSInteger
        unsafe { msg!(MsgSetInt)(desc.0, sel(c"setMuteBehavior:"), TAP_UNMUTED) };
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
        set(
            self.id,
            TAP_DESCRIPTION,
            &desc.0,
            "set kAudioTapPropertyDescription",
        )
    }
}

impl Drop for TapGuard {
    fn drop(&mut self) {
        // SAFETY: plain call with a tap id we created
        unsafe { AudioHardwareDestroyProcessTap(self.id) };
    }
}

pub struct AggregateSpec<'a> {
    pub uid: &'a str,
    pub name: &'a str,
    pub private: bool,
    /// UID of a real output to play to from the same IOProc; it is then the aggregate's clock.
    pub output_uid: Option<&'a str>,
}

/// UID of what an aggregate reads, always its last input.
#[derive(Clone, Copy)]
pub enum AggregateInput<'a> {
    Tap(&'a str),
    Device(&'a str),
}

/// The input, plus the output when there is one. Leaves "tapautostart" unset: the tap runs only while someone does IO on the aggregate.
fn aggregate_dictionary(spec: &AggregateSpec, input: AggregateInput) -> Cf {
    let drift = Cf::number(spec.output_uid.is_some().into());
    let source = |uid| Cf::dict(vec![("uid", Cf::string(uid)), ("drift", drift)]);
    let mut subs = Vec::new();
    if let Some(uid) = spec.output_uid {
        subs.push(Cf::dict(vec![("uid", Cf::string(uid))]));
    }
    let mut taps = Vec::new();
    match input {
        AggregateInput::Tap(uid) => taps.push(source(uid)),
        AggregateInput::Device(uid) => subs.push(source(uid)),
    }
    let mut pairs = vec![
        ("uid", Cf::string(spec.uid)),
        ("name", Cf::string(spec.name)),
        ("private", Cf::number(spec.private.into())),
    ];
    if !taps.is_empty() {
        pairs.push(("taps", Cf::array(taps)));
    }
    if !subs.is_empty() {
        pairs.push(("subdevices", Cf::array(subs)));
    }
    if let Some(uid) = spec.output_uid {
        pairs.push(("master", Cf::string(uid)));
    }
    Cf::dict(pairs)
}

/// An aggregate device, destroyed on drop.
pub struct AggregateGuard {
    pub id: ObjectId,
}

impl AggregateGuard {
    pub fn create(spec: &AggregateSpec, input: AggregateInput) -> Result<Self, String> {
        let desc = aggregate_dictionary(spec, input);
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
        let aggregate = AggregateGuard::create(spec, AggregateInput::Tap(&tap_uid))?;
        Ok(Self {
            aggregate,
            tap,
            tap_uid,
        })
    }
}

/// Does nothing: the IO only has to run for macOS to ask for Audio Capture permission.
pub unsafe extern "C" fn noop_proc(
    _device: ObjectId,
    _now: *const c_void,
    _input: *const c_void,
    _input_time: *const c_void,
    _output: *mut c_void,
    _output_time: *const c_void,
    _client: *mut c_void,
) -> i32 {
    0
}

/// Mixes one IO cycle of the tap down to mono and pushes it into the Ring behind `client`.
unsafe extern "C" fn spectrum_proc(
    _device: ObjectId,
    _now: *const c_void,
    input: *const c_void,
    _input_time: *const c_void,
    _output: *mut c_void,
    _output_time: *const c_void,
    client: *mut c_void,
) -> i32 {
    if input.is_null() {
        return 0;
    }
    // SAFETY: `client` is the Ring its SpectrumIo keeps alive until the IOProc has stopped; `input` is this
    // cycle's AudioBufferList, a u32 count and then that many AudioBuffers at offset 8
    unsafe {
        let ring = &*client.cast::<Ring>();
        let count = *input.cast::<u32>() as usize;
        if count == 0 {
            return 0;
        }
        let buffers = std::slice::from_raw_parts(input.byte_add(8).cast::<AudioBuffer>(), count);
        // shortcut: assumes Float32 samples (what process taps deliver), check 'sfmt' if a tap ever reports otherwise
        if count == 1 && buffers[0].channels == 2 && !buffers[0].data.is_null() {
            let n = buffers[0].size as usize / 8;
            let samples = std::slice::from_raw_parts(buffers[0].data.cast::<f32>(), n * 2);
            ring.push_block(n, |f| 0.5 * (samples[f * 2] + samples[f * 2 + 1]));
            return 0;
        }
        let frames = |b: &AudioBuffer| b.size as usize / 4 / (b.channels as usize).max(1);
        let live = || {
            buffers
                .iter()
                .filter(|b| b.channels > 0 && !b.data.is_null())
        };
        let channels: u32 = live().map(|b| b.channels).sum();
        if channels == 0 {
            return 0;
        }
        let inv_ch = 1.0 / channels as f32;
        let n = live().map(frames).min().unwrap_or(0);
        ring.push_block(n, |frame| {
            let mut sum = 0.0;
            for b in live() {
                let ch = b.channels as usize;
                let samples = b.data.cast::<f32>().add(frame * ch);
                for c in 0..ch {
                    sum += *samples.add(c);
                }
            }
            sum * inv_ch
        });
    }
    0
}

/// An IOProc on a device; drop stops it, then destroys it.
pub struct IoProcGuard {
    device: ObjectId,
    id: *mut c_void,
    started: bool,
}

// SAFETY: the id is an opaque CoreAudio token, good on any thread
unsafe impl Send for IoProcGuard {}

impl IoProcGuard {
    /// `client` must outlive the guard when `proc_` reads it.
    pub fn create(device: ObjectId, proc_: IoProc, client: *mut c_void) -> Result<Self, String> {
        let mut id = null_mut();
        // SAFETY: a device id, a proc of the IOProc signature and the client pointer it expects
        let status = unsafe { AudioDeviceCreateIOProcID(device, proc_, client, &mut id) };
        check(status, "AudioDeviceCreateIOProcID")?;
        Ok(Self {
            device,
            id,
            started: false,
        })
    }

    /// Which of the device's input streams, all of them listed, this IOProc reads. An unread one isn't opened and
    /// its buffer has null data.
    pub fn set_input_usage(&self, on: &[bool]) -> Result<(), String> {
        // AudioHardwareIOProcStreamUsage: the IOProc id, a u32 count and a u32 per stream
        let mut buf = vec![0u64; 1 + (1 + on.len()).div_ceil(2)];
        buf[0] = self.id as u64;
        // SAFETY: the words after the first hold at least 1 + on.len() u32s
        let words = unsafe {
            std::slice::from_raw_parts_mut(buf.as_mut_ptr().add(1).cast::<u32>(), 1 + on.len())
        };
        words[0] = on.len() as u32;
        for (word, &on) in words[1..].iter_mut().zip(on) {
            *word = on.into();
        }
        // SAFETY: `buf` holds the 8 + 4 + 4 * on.len() bytes passed
        let status = unsafe {
            AudioObjectSetPropertyData(
                self.device,
                &address(IO_PROC_STREAM_USAGE, SCOPE_INPUT),
                0,
                null(),
                12 + 4 * on.len() as u32,
                buf.as_ptr().cast(),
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

    pub fn restart(&mut self) -> Result<(), String> {
        // SAFETY: our device and IOProc id
        unsafe { AudioDeviceStop(self.device, self.id) };
        self.start()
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

/// The analyzer's reader, feeding a Ring from a private non-muting tap of its own: when any reader of a muting tap
/// stops, macOS unmutes the tapped apps even though camilladsp still reads it, and they play twice. Fields drop in
/// order: the IOProc stops before its device and the Ring it writes to can go.
pub struct SpectrumIo {
    _io: IoProcGuard,
    dev: TapDevice,
    _ring: Arc<Ring>,
}

impl SpectrumIo {
    pub fn start(exclude: &[ObjectId], ring: Arc<Ring>) -> Result<Self, String> {
        destroy_leftovers(SPECTRUM_AGGREGATE_UID, SPECTRUM_AGGREGATE_NAME);
        let desc = TapDescription::global_excluding_unmuted(exclude)?;
        desc.set_private(true);
        desc.set_name(SPECTRUM_AGGREGATE_NAME);
        let dev = TapDevice::create(
            &desc,
            &AggregateSpec {
                uid: SPECTRUM_AGGREGATE_UID,
                name: SPECTRUM_AGGREGATE_NAME,
                private: true,
                output_uid: None,
            },
        )?;
        let device = dev.aggregate.id;
        ring.set_rate(nominal_rate(device).unwrap_or(0.0) as u32);
        let mut io = IoProcGuard::create(device, spectrum_proc, Arc::as_ptr(&ring) as *mut c_void)?;
        io.start()?;
        Ok(Self {
            _io: io,
            dev,
            _ring: ring,
        })
    }

    /// Stops reading without destroying the tap, whose ids are stale.
    pub fn forget_dev(self) {
        std::mem::forget(self.dev);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffi_layouts_match_c() {
        assert_eq!(size_of::<PropertyAddress>(), 12);
    }

    /// Leaks a public tap+aggregate and a bare orphan tap under a test-only name, then verifies
    /// `destroy_leftovers` removes both. Needs CoreAudio: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn coreaudio_destroy_leftovers_removes_leaked_aggregate_and_taps() {
        const UID: &str = "dev.local.camillatap.test.leftover";
        const NAME: &str = "CamillaTap Leftover Test";
        struct Cleanup;
        impl Drop for Cleanup {
            fn drop(&mut self) {
                destroy_leftovers(UID, NAME);
            }
        }
        let taps_named = || {
            get_ids(SYSTEM_OBJECT, TAP_LIST, SCOPE_GLOBAL)
                .into_iter()
                .filter(|&id| get_string(id, OBJECT_NAME).as_deref() == Some(NAME))
                .collect::<Vec<_>>()
        };

        destroy_leftovers(UID, NAME);
        let _cleanup = Cleanup;

        let make_desc = || {
            let desc = TapDescription::global_excluding_unmuted(&[]).expect("tap description");
            desc.set_private(false);
            desc.set_name(NAME);
            desc
        };
        let dev = TapDevice::create(
            &make_desc(),
            &AggregateSpec {
                uid: UID,
                name: NAME,
                private: false,
                output_uid: None,
            },
        )
        .expect("create leaked tap device");
        let orphan = TapGuard::create(&make_desc()).expect("create leaked orphan tap");
        std::mem::forget(dev);
        std::mem::forget(orphan);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while device_by_uid(UID).is_none() || taps_named().len() < 2 {
            assert!(
                std::time::Instant::now() < deadline,
                "leaked aggregate/taps did not appear"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        destroy_leftovers(UID, NAME);

        // AudioHardwareDestroyAggregateDevice is asynchronous
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while device_by_uid(UID).is_some() || !taps_named().is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "leftovers remained: agg={:?}, taps={:?}",
                device_by_uid(UID),
                taps_named()
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    /// The analyzer toggled off and on right away must get its tap back each time. Needs CoreAudio.
    #[test]
    #[ignore]
    fn coreaudio_spectrum_reader_restarts() {
        for _ in 0..3 {
            let io = SpectrumIo::start(&[], Arc::new(Ring::new())).expect("spectrum reader");
            std::thread::sleep(std::time::Duration::from_millis(500));
            drop(io);
        }
    }

    #[test]
    fn tcc_codes_and_status_text() {
        assert_eq!(TccStatus::from_code(0), TccStatus::Granted);
        assert_eq!(TccStatus::from_code(1), TccStatus::Denied);
        assert_eq!(TccStatus::from_code(2), TccStatus::Unknown);
        assert_eq!(TccStatus::from_code(-1), TccStatus::Unavailable);
        assert_eq!(status_text(0x216f_626a), "560947818 '!obj'");
        assert_eq!(status_text(-50), "-50");
    }

    #[test]
    fn bundle_ids_match_the_app_and_its_helpers_only() {
        let t = CALL_APP_BUNDLE_IDS;
        assert!(matches_bundle_id("us.zoom.xos", t));
        assert!(matches_bundle_id("com.hnc.Discord.helper", t));
        assert!(matches_bundle_id(
            "com.tinyspeck.slackmacgap.helper.Renderer",
            t
        ));
        assert!(!matches_bundle_id("com.hnc.DiscordPTB", t));
        assert!(!matches_bundle_id("com.apple.Music", t));
        assert!(!matches_bundle_id("", t));
        assert!(!matches_bundle_id("us.zoom.xos", &[]));
    }
}
