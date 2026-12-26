//! AudioServerPlugIn with one stereo output device and a hidden input device that plays the same samples back.
//! Neither exists until EON EQ switches them on, and both go when it quits or dies, so a Mac without a running
//! EON EQ never plays into silence.

mod ring;

use ring::Ring;
use std::collections::VecDeque;
use std::ffi::{CStr, c_char, c_void};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

type Id = u32;
type CfRef = *const c_void;
type DriverRef = *mut c_void;

const fn cc(s: &[u8; 4]) -> u32 {
    u32::from_be_bytes(*s)
}

// what an object is; the host sees `id` of it
const PLUGIN: Id = 1;
const OUT_DEVICE: Id = 2;
const OUT_STREAM: Id = 3;
const VOLUME: Id = 4;
const MUTE: Id = 5;
const IN_DEVICE: Id = 6;
const IN_STREAM: Id = 7;

const OUT_UID: &str = "dev.local.eoneq.out";
const IN_UID: &str = "dev.local.eoneq.loopback";

/// On the plug-in object, a CFString: the latency in frames the output device should report, or empty to remove the
/// devices. It was 'eqon' in 0.1.1, which could hang the audio server.
const ACTIVE: u32 = cc(b"lend");
/// Also there, a CFString: the ring's least headroom in frames, its underruns and the advance, with commas between.
const HEADROOM: u32 = cc(b"hdrm");
/// Also there, a CFString: how many frames ahead of its time the loopback reads. Only the owner sets it.
const ADVANCE: u32 = cc(b"advn");
const MAX_ADVANCE: u32 = 512;

const SCOPE_GLOBAL: u32 = cc(b"glob");
const SCOPE_INPUT: u32 = cc(b"inpt");
const SCOPE_OUTPUT: u32 = cc(b"outp");
const WRITE_MIX: u32 = cc(b"rite");
const READ_INPUT: u32 = cc(b"read");

const OK: i32 = 0;
const UNKNOWN_PROPERTY: i32 = cc(b"who?") as i32;
const BAD_OBJECT: i32 = cc(b"!obj") as i32;
const BAD_SIZE: i32 = cc(b"!siz") as i32;
const ILLEGAL: i32 = cc(b"nope") as i32;
const UNSUPPORTED: i32 = cc(b"unop") as i32;
const BAD_FORMAT: i32 = cc(b"!dat") as i32;
const NO_INTERFACE: i32 = 0x8000_0004u32 as i32;

const RATES: [u32; 6] = [44_100, 48_000, 88_200, 96_000, 176_400, 192_000];
/// Frames between the clock's time stamps.
const PERIOD: u32 = 16384;
const MIN_DB: f32 = -64.0;

#[repr(C)]
struct Address {
    selector: u32,
    scope: u32,
    element: u32,
}

#[repr(C)]
struct ClientInfo {
    id: u32,
    pid: i32,
    native_endian: u8,
    bundle: CfRef,
}

#[repr(C)]
struct Host {
    properties_changed: unsafe extern "C" fn(*const Host, Id, u32, *const Address) -> i32,
    storage: [*const c_void; 3],
    request_change: unsafe extern "C" fn(*const Host, Id, u64, *mut c_void) -> i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Timebase {
    numer: u32,
    denom: u32,
}

/// struct kevent
#[repr(C)]
#[derive(Clone, Copy)]
struct Event {
    ident: usize,
    filter: i16,
    flags: u16,
    note: u32,
    data: isize,
    user: usize,
}

/// EVFILT_PROC, EV_ADD, NOTE_EXIT
const PROC: i16 = -5;
const ADD: u16 = 1;
const EXIT: u32 = 0x8000_0000;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithBytes(a: CfRef, b: *const u8, n: isize, enc: u32, ext: u8) -> CfRef;
    fn CFStringGetLength(s: CfRef) -> isize;
    fn CFStringGetIntValue(s: CfRef) -> i32;
    fn CFEqual(a: CfRef, b: CfRef) -> u8;
    fn CFRelease(a: CfRef);
    fn CFUUIDGetUUIDBytes(u: CfRef) -> Uuid;
}

unsafe extern "C" {
    fn kqueue() -> i32;
    fn kevent(q: i32, c: *const Event, n: i32, e: *mut Event, m: i32, t: *const c_void) -> i32;
    fn close(fd: i32) -> i32;
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut Timebase) -> i32;
    fn syslog(priority: i32, format: *const c_char, ...);
}

static RING: Ring = Ring::new();
static HOST: AtomicPtr<Host> = AtomicPtr::new(std::ptr::null_mut());
static STATE: State = State {
    owner: AtomicI32::new(0),
    latency: AtomicU32::new(0),
    advance: AtomicU32::new(0),
    clocks: [const { Clock::new() }; 2],
    target: AtomicU32::new(48_000),
    start: AtomicU64::new(0),
    volume: AtomicU32::new(1.0f32.to_bits()),
    mute: AtomicBool::new(false),
    running: [AtomicU32::new(0), AtomicU32::new(0)],
};

struct State {
    /// Process that switched the devices on; 0 while they don't exist.
    owner: AtomicI32,
    latency: AtomicU32,
    /// Frames the loopback reads ahead of its time.
    advance: AtomicU32,
    /// The output's and the loopback's. Each changes only while the host has that device's IO stopped.
    clocks: [Clock; 2],
    /// The rate last asked for, which both are on their way to.
    target: AtomicU32,
    /// Host time of sample 0 at every rate, so two devices at one rate always count the same samples.
    start: AtomicU64,
    /// Scalar. EON EQ copies it to the real output; the samples here stay untouched.
    volume: AtomicU32,
    mute: AtomicBool,
    /// Clients doing IO, per device.
    running: [AtomicU32; 2],
}

struct Clock {
    rate: AtomicU32,
    /// Counts the changes of rate, each a new time line for the host.
    seed: AtomicU64,
}

impl Clock {
    const fn new() -> Clock {
        Clock {
            rate: AtomicU32::new(48_000),
            seed: AtomicU64::new(1),
        }
    }

    fn set_rate(&self, rate: u32) {
        if self.rate.swap(rate, Ordering::Relaxed) != rate {
            self.seed.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn rate(&self) -> u32 {
        self.rate.load(Ordering::Relaxed)
    }
}

/// Counts the times the devices were published. Each time they get new ids: the host can still hold the buffers of
/// the last ones, and gives those, silent forever, to a device with the same id.
static GENERATION: AtomicU32 = AtomicU32::new(0);

fn id_at(generation: u32, kind: Id) -> Id {
    match kind {
        PLUGIN => PLUGIN,
        _ => generation << 3 | kind,
    }
}

fn id(kind: Id) -> Id {
    id_at(GENERATION.load(Ordering::Acquire), kind)
}

/// 0 when there is no such object, or no longer.
fn kind(object: Id) -> Id {
    match object & 7 {
        kind if id(kind) == object => kind,
        _ => 0,
    }
}

/// Index of a device in the per-device arrays.
fn index(device: Id) -> Option<usize> {
    [OUT_DEVICE, IN_DEVICE].iter().position(|&d| d == device)
}

fn log(text: &CStr, a: i32, b: i32) {
    // SAFETY: every `text` is a literal with two %d
    unsafe { syslog(5, text.as_ptr(), a, b) }
}

fn ticks_per_second() -> f64 {
    static TICKS: OnceLock<f64> = OnceLock::new();
    *TICKS.get_or_init(|| {
        let mut t = Timebase { numer: 1, denom: 1 };
        // SAFETY: writes the struct it's given
        unsafe { mach_timebase_info(&mut t) };
        1e9 * f64::from(t.denom) / f64::from(t.numer)
    })
}

fn changed(object: Id, selector: u32, scope: u32) {
    let host = HOST.load(Ordering::Acquire);
    if host.is_null() {
        return;
    }
    let address = Address {
        selector,
        scope,
        element: 0,
    };
    // SAFETY: the host interface lives as long as the plug-in
    unsafe { ((*host).properties_changed)(host, id(object), 1, &address) };
}

/// Background property workers that may still call the host.
static WORKERS: Mutex<usize> = Mutex::new(0);
static WORKERS_DONE: Condvar = Condvar::new();

fn worker_done() {
    let mut workers = WORKERS.lock().unwrap_or_else(|e| e.into_inner());
    *workers -= 1;
    if *workers == 0 {
        WORKERS_DONE.notify_all();
    }
}

/// Runs `job` on one background thread, without panicking if the OS refuses a thread.
fn spawn_worker(job: impl FnOnce() + Send + 'static) -> bool {
    *WORKERS.lock().unwrap_or_else(|e| e.into_inner()) += 1;
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            worker_done();
        }
    }
    match std::thread::Builder::new().spawn(move || {
        let _done = Done;
        job();
    }) {
        Ok(_) => true,
        Err(_) => {
            worker_done();
            false
        }
    }
}

#[cfg(test)]
fn wait_for_workers() {
    let mut workers = WORKERS.lock().unwrap_or_else(|e| e.into_inner());
    while *workers > 0 {
        workers = WORKERS_DONE
            .wait(workers)
            .unwrap_or_else(|e| e.into_inner());
    }
}

static NOTIFY: Mutex<Notify> = Mutex::new(Notify {
    pending: false,
    active: false,
});

struct Notify {
    pending: bool,
    active: bool,
}

fn owner_changed() {
    let spawn = {
        let mut notify = NOTIFY.lock().unwrap_or_else(|e| e.into_inner());
        notify.pending = true;
        if notify.active {
            false
        } else {
            notify.active = true;
            true
        }
    };
    if spawn && !spawn_worker(notify_owner_changed) {
        let mut notify = NOTIFY.lock().unwrap_or_else(|e| e.into_inner());
        notify.active = false;
        notify.pending = false;
    }
}

fn notify_owner_changed() {
    // the host may ask for the new list from inside the notification, which must not be inside its own call
    loop {
        let run = {
            let mut notify = NOTIFY.lock().unwrap_or_else(|e| e.into_inner());
            if notify.pending {
                notify.pending = false;
                true
            } else {
                notify.active = false;
                false
            }
        };
        if !run {
            return;
        }
        changed(PLUGIN, cc(b"dev#"), SCOPE_GLOBAL);
        changed(PLUGIN, cc(b"ownd"), SCOPE_GLOBAL);
    }
}

/// How long the devices stay after they were given up. The app's aggregate device goes at the same moment, and the
/// audio server hangs for good when it takes down both at once. Taking them again in this time keeps them.
const LINGER: Duration = Duration::from_millis(500);

/// Counts the times the devices were taken or given up; held while `owner` changes.
static LEASE: Mutex<u64> = Mutex::new(0);
/// Process whose exit a thread waits for.
static WATCHED: AtomicI32 = AtomicI32::new(0);

#[derive(Clone, Copy)]
struct Disown {
    active: bool,
    pid: i32,
    lease: u64,
    due: Option<Instant>,
}

static DISOWN: Mutex<Disown> = Mutex::new(Disown {
    active: false,
    pid: 0,
    lease: 0,
    due: None,
});

fn disown(pid: i32) {
    let mut lease = LEASE.lock().unwrap_or_else(|e| e.into_inner());
    if STATE.owner.load(Ordering::Acquire) != pid {
        return;
    }
    *lease += 1;
    let mine = *lease;
    let spawn = {
        let mut disown = DISOWN.lock().unwrap_or_else(|e| e.into_inner());
        disown.pid = pid;
        disown.lease = mine;
        disown.due = Some(Instant::now() + LINGER);
        if disown.active {
            false
        } else {
            disown.active = true;
            true
        }
    };
    drop(lease);
    if spawn && !spawn_worker(disown_worker) {
        let mut disown = DISOWN.lock().unwrap_or_else(|e| e.into_inner());
        disown.active = false;
        disown.due = None;
    }
}

fn disown_worker() {
    loop {
        let (pid, mine) = {
            let mut disown = DISOWN.lock().unwrap_or_else(|e| e.into_inner());
            let Some(due) = disown.due else {
                disown.active = false;
                return;
            };
            let now = Instant::now();
            if now < due {
                let wait = due - now;
                drop(disown);
                std::thread::sleep(wait);
                continue;
            }
            disown.due = None;
            (disown.pid, disown.lease)
        };
        let gone = {
            let lease = LEASE.lock().unwrap_or_else(|e| e.into_inner());
            let gone = *lease == mine && STATE.owner.load(Ordering::Acquire) == pid;
            if gone {
                STATE.owner.store(0, Ordering::Release);
            }
            gone
        };
        if gone {
            log(c"EON EQ driver: devices gone, owner was %d (%d)", pid, 0);
            owner_changed();
        }
    }
}

/// Starts over with devices nobody has seen yet; only while none exist.
fn new_generation() {
    for clock in &STATE.clocks {
        // the last owner may have died half way through a rate change
        clock.set_rate(STATE.target.load(Ordering::Relaxed));
    }
    for running in &STATE.running {
        running.store(0, Ordering::Relaxed);
    }
    STATE.advance.store(0, Ordering::Relaxed);
    // a new owner must not read what the last one played, and old-generation IO is stale already
    GENERATION.fetch_add(1, Ordering::AcqRel);
    RING.clear();
    RING.reset_stats();
}

/// Publishes the devices, reporting a latency of `frames`, for as long as process `pid` lives. A process that can't be watched gets none, because its
/// death would leave the Mac playing into silence. Nor does one that comes while another has them: their owner's
/// death would go unnoticed.
fn own(pid: i32, frames: u32) -> i32 {
    let mut lease = LEASE.lock().unwrap();
    let was = STATE.owner.load(Ordering::Acquire);
    if was != 0 && was != pid {
        return ILLEGAL;
    }
    if WATCHED.load(Ordering::Acquire) != pid && !watch(pid) {
        return ILLEGAL;
    }
    *lease += 1;
    if was == 0 {
        new_generation();
        // before anyone can see the devices, or the host would keep the last owner's
        STATE.latency.store(frames, Ordering::Relaxed);
    } else if STATE.latency.load(Ordering::Relaxed) != frames {
        request_change(&[OUT_DEVICE], LATENCY_CHANGE | u64::from(frames));
    }
    STATE.owner.store(pid, Ordering::Release);
    if was == 0 {
        log(c"EON EQ driver: devices on for process %d (%d)", pid, 0);
        owner_changed();
    }
    OK
}

fn set_advance(pid: i32, frames: u32) -> i32 {
    let _lease = LEASE.lock().unwrap();
    if pid == 0 || STATE.owner.load(Ordering::Acquire) != pid {
        return ILLEGAL;
    }
    STATE
        .advance
        .store(frames.min(MAX_ADVANCE), Ordering::Relaxed);
    RING.reset_stats();
    OK
}

/// Gives the devices up when process `pid` exits; false when that can't be known.
fn watch(pid: i32) -> bool {
    // SAFETY: a new queue, one event in, no events out
    let queue = unsafe { kqueue() };
    let exit = Event {
        ident: pid as usize,
        filter: PROC,
        flags: ADD,
        note: EXIT,
        data: 0,
        user: 0,
    };
    let none = std::ptr::null();
    if queue < 0 || unsafe { kevent(queue, &exit, 1, std::ptr::null_mut(), 0, none) } != 0 {
        log(c"EON EQ driver: can't watch process %d (%d)", pid, queue);
        // SAFETY: ours or -1, which close refuses
        unsafe { close(queue) };
        return false;
    }
    WATCHED.store(pid, Ordering::Release);
    match std::thread::Builder::new().spawn(move || {
        let mut event = exit;
        // SAFETY: waits for the one event registered above, on a queue only this thread uses now
        unsafe {
            while kevent(queue, std::ptr::null(), 0, &mut event, 1, std::ptr::null()) != 1 {
                std::thread::sleep(Duration::from_millis(100));
            }
            close(queue);
        }
        let _ = WATCHED.compare_exchange(pid, 0, Ordering::AcqRel, Ordering::Acquire);
        disown(pid);
    }) {
        Ok(_) => true,
        Err(_) => {
            let _ = WATCHED.compare_exchange(pid, 0, Ordering::AcqRel, Ordering::Acquire);
            // SAFETY: the thread never took the queue
            unsafe { close(queue) };
            log(c"EON EQ driver: can't watch process %d (%d)", pid, queue);
            false
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct ChangeRequest {
    devices: &'static [Id],
    action: u64,
    generation: u32,
}

struct ChangeState {
    pending: VecDeque<ChangeRequest>,
    active: bool,
}

static CHANGES: Mutex<ChangeState> = Mutex::new(ChangeState {
    pending: VecDeque::new(),
    active: false,
});

/// Asks the host to stop each device and call `perform_change` with `action`.
fn request_change(devices: &'static [Id], action: u64) {
    let request = ChangeRequest {
        devices,
        action,
        generation: GENERATION.load(Ordering::Acquire),
    };
    let spawn = {
        let mut state = CHANGES.lock().unwrap_or_else(|e| e.into_inner());
        if !state.pending.contains(&request) {
            state.pending.push_back(request);
        }
        if state.active {
            false
        } else {
            state.active = true;
            true
        }
    };
    if spawn && !spawn_worker(change_worker) {
        let mut state = CHANGES.lock().unwrap_or_else(|e| e.into_inner());
        state.active = false;
        state.pending.clear();
    }
}

fn change_worker() {
    // the host may answer from inside the request, which must not be inside its own property call
    loop {
        let request = {
            let mut state = CHANGES.lock().unwrap_or_else(|e| e.into_inner());
            match state.pending.pop_front() {
                Some(request) => request,
                None => {
                    state.active = false;
                    return;
                }
            }
        };
        deliver_change(request);
    }
}

fn deliver_change(request: ChangeRequest) {
    if GENERATION.load(Ordering::Acquire) != request.generation {
        return;
    }
    let host = HOST.load(Ordering::Acquire);
    if host.is_null() {
        return;
    }
    for &device in request.devices {
        if GENERATION.load(Ordering::Acquire) != request.generation {
            return;
        }
        // SAFETY: the host interface lives as long as the plug-in
        unsafe {
            ((*host).request_change)(
                host,
                id_at(request.generation, device),
                request.action,
                std::ptr::null_mut(),
            )
        };
    }
}

/// Set in the action of a latency change, whose low half is the latency; other actions are a rate.
const LATENCY_CHANGE: u64 = 1 << 63;

fn request_rate(rate: f64) -> i32 {
    let Some(&rate) = RATES.iter().find(|&&r| f64::from(r) == rate) else {
        return BAD_FORMAT;
    };
    // asked for again while a device isn't there yet, the host may have dropped the first request
    if STATE.target.swap(rate, Ordering::AcqRel) != rate
        || STATE.clocks.iter().any(|c| c.rate() != rate)
    {
        request_change(&[OUT_DEVICE, IN_DEVICE], rate.into());
    }
    OK
}

fn cf_string(s: &str) -> CfRef {
    const UTF8: u32 = 0x0800_0100;
    // SAFETY: a pointer and length of live UTF-8; the caller owns the result
    unsafe { CFStringCreateWithBytes(std::ptr::null(), s.as_ptr(), s.len() as isize, UTF8, 0) }
}

enum Value {
    Bytes(Vec<u8>),
    Text(&'static str),
    Owned(String),
}

fn u32s(v: &[u32]) -> Option<Value> {
    Some(Value::Bytes(
        v.iter().flat_map(|x| x.to_ne_bytes()).collect(),
    ))
}

fn ids(kinds: &[Id]) -> Option<Value> {
    u32s(&kinds.iter().map(|&k| id(k)).collect::<Vec<_>>())
}

fn f64s(v: &[f64]) -> Option<Value> {
    Some(Value::Bytes(
        v.iter().flat_map(|x| x.to_ne_bytes()).collect(),
    ))
}

/// An AudioStreamBasicDescription: packed, native-endian Float32 stereo.
fn format(rate: u32) -> Vec<u8> {
    let mut v = f64::from(rate).to_ne_bytes().to_vec();
    v.extend(
        [cc(b"lpcm"), 1 | 8, 8, 1, 8, 2, 32, 0]
            .iter()
            .flat_map(|x| x.to_ne_bytes()),
    );
    v
}

fn formats() -> Vec<u8> {
    let mut v = Vec::new();
    for r in RATES {
        v.extend(format(r));
        v.extend(f64::from(r).to_ne_bytes());
        v.extend(f64::from(r).to_ne_bytes());
    }
    v
}

fn to_db(scalar: f32) -> f32 {
    MIN_DB * (1.0 - scalar.clamp(0.0, 1.0))
}

fn to_scalar(db: f32) -> f32 {
    1.0 - db.clamp(MIN_DB, 0.0) / MIN_DB
}

enum Qualifier {
    None,
    Text(CfRef),
    Classes(Vec<u32>),
}

/// Decodes a host qualifier by selector with alignment-safe reads.
unsafe fn decode_qualifier(selector: u32, size: u32, qualifier: *const c_void) -> Qualifier {
    if size == 0 || qualifier.is_null() {
        return Qualifier::None;
    }
    match &selector.to_be_bytes() {
        b"uidd" if size as usize == size_of::<CfRef>() => {
            // SAFETY: the qualifier points to a CFStringRef
            Qualifier::Text(unsafe { qualifier.cast::<CfRef>().read_unaligned() })
        }
        b"ownd" => {
            // SAFETY: the host passes `size` readable bytes
            let bytes =
                unsafe { std::slice::from_raw_parts(qualifier.cast::<u8>(), size as usize) };
            let classes: Vec<u32> = bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_ne_bytes(*c))
                .collect();
            if classes.is_empty() {
                Qualifier::None
            } else {
                Qualifier::Classes(classes)
            }
        }
        _ => Qualifier::None,
    }
}

/// Whether `object` is an instance of `wanted` through its class hierarchy.
fn class_matches(object: Id, wanted: u32) -> bool {
    let classes: &[u32] = match object {
        PLUGIN => &[cc(b"aplg"), cc(b"aobj")],
        OUT_DEVICE | IN_DEVICE => &[cc(b"adev"), cc(b"aobj")],
        OUT_STREAM | IN_STREAM => &[cc(b"astr"), cc(b"aobj")],
        VOLUME => &[cc(b"vlme"), cc(b"levl"), cc(b"actl"), cc(b"aobj")],
        MUTE => &[cc(b"mute"), cc(b"togl"), cc(b"actl"), cc(b"aobj")],
        _ => &[],
    };
    classes.contains(&wanted)
}

fn owned_list(owned: &[Id], qualifier: &Qualifier) -> Value {
    let filter = match qualifier {
        Qualifier::Classes(classes) if !classes.is_empty() => Some(classes.as_slice()),
        _ => None,
    };
    let bytes: Vec<u8> = owned
        .iter()
        .filter(|&&object| {
            filter.is_none_or(|classes| classes.iter().any(|&wanted| class_matches(object, wanted)))
        })
        .flat_map(|&object| id(object).to_ne_bytes())
        .collect();
    Value::Bytes(bytes)
}

fn plugin_value(selector: u32, qualifier: Qualifier) -> Option<Value> {
    let devices: &[Id] = match STATE.owner.load(Ordering::Acquire) {
        0 => &[],
        _ => &[OUT_DEVICE, IN_DEVICE],
    };
    match &selector.to_be_bytes() {
        b"bcls" => u32s(&[cc(b"aobj")]),
        b"clas" => u32s(&[cc(b"aplg")]),
        b"stdv" => u32s(&[0]),
        b"lmak" => Some(Value::Text("EON EQ")),
        b"ownd" => Some(owned_list(devices, &qualifier)),
        b"dev#" => ids(devices),
        b"box#" | b"clk#" => u32s(&[]),
        b"uidb" => u32s(&[0]),
        b"uidd" => {
            let qualifier = match qualifier {
                Qualifier::Text(q) => q,
                _ => std::ptr::null(),
            };
            let is = |uid: &str| {
                let s = cf_string(uid);
                // SAFETY: two live CF objects; `s` is ours to release
                unsafe {
                    let equal = !qualifier.is_null() && CFEqual(qualifier, s) != 0;
                    CFRelease(s);
                    equal
                }
            };
            u32s(&[if devices.is_empty() {
                0
            } else if is(OUT_UID) {
                id(OUT_DEVICE)
            } else if is(IN_UID) {
                id(IN_DEVICE)
            } else {
                0
            }])
        }
        b"rsrc" => Some(Value::Text("")),
        b"cust" => u32s(&[
            ACTIVE,
            cc(b"cfst"),
            0,
            HEADROOM,
            cc(b"cfst"),
            0,
            ADVANCE,
            cc(b"cfst"),
            0,
        ]),
        b"lend" => Some(Value::Text(if devices.is_empty() { "" } else { "on" })),
        b"hdrm" => {
            let (min_headroom, underruns) = RING.stats();
            let advance = STATE.advance.load(Ordering::Relaxed);
            Some(Value::Owned(format!(
                "{min_headroom},{underruns},{advance}"
            )))
        }
        b"advn" => Some(Value::Owned(
            STATE.advance.load(Ordering::Relaxed).to_string(),
        )),
        _ => None,
    }
}

fn device_value(device: Id, selector: u32, scope: u32, qualifier: &Qualifier) -> Option<Value> {
    let i = index(device)?;
    let out = device == OUT_DEVICE;
    let stream = if out { OUT_STREAM } else { IN_STREAM };
    let own_scope = if out { SCOPE_OUTPUT } else { SCOPE_INPUT };
    let here = scope == own_scope || scope == SCOPE_GLOBAL;
    match &selector.to_be_bytes() {
        b"bcls" => u32s(&[cc(b"aobj")]),
        b"clas" => u32s(&[cc(b"adev")]),
        b"stdv" => u32s(&[PLUGIN]),
        b"lnam" => Some(Value::Text(if out { "EON EQ" } else { "EON EQ Loopback" })),
        b"lmak" => Some(Value::Text("EON EQ")),
        b"uid " => Some(Value::Text(if out { OUT_UID } else { IN_UID })),
        b"muid" => Some(Value::Text("dev.local.eoneq.driver")),
        b"ownd" => Some(owned_list(
            match (here, out) {
                (false, _) => &[],
                (true, true) => &[OUT_STREAM, VOLUME, MUTE],
                (true, false) => &[IN_STREAM],
            },
            qualifier,
        )),
        b"ctrl" => ids(if out { &[VOLUME, MUTE] } else { &[] }),
        b"stm#" => ids(if here {
            std::slice::from_ref(&stream)
        } else {
            &[]
        }),
        b"tran" => u32s(&[cc(b"virt")]),
        b"akin" => ids(&[device]),
        b"clkd" => u32s(&[cc(b"cmtp")]),
        b"livn" => u32s(&[1]),
        b"goin" => u32s(&[(STATE.running[i].load(Ordering::Relaxed) > 0).into()]),
        b"dflt" | b"sflt" => u32s(&[(out && here).into()]),
        b"hidn" => u32s(&[(!out).into()]),
        b"ltnc" if out && scope == SCOPE_OUTPUT => u32s(&[STATE.latency.load(Ordering::Relaxed)]),
        b"ltnc" | b"saft" => u32s(&[0]),
        b"nsrt" => f64s(&[STATE.clocks[i].rate().into()]),
        b"nsr#" => f64s(&RATES.map(|r| [f64::from(r); 2]).concat()),
        b"dch2" => u32s(&[1, 2]),
        // an AudioChannelLayout of two descriptions: left, right
        b"srnd" => u32s(&[0, 0, 2, 1, 0, 0, 0, 0, 2, 0, 0, 0, 0]),
        b"ring" => u32s(&[PERIOD]),
        _ => None,
    }
}

fn stream_value(stream: Id, selector: u32) -> Option<Value> {
    let out = stream == OUT_STREAM;
    match &selector.to_be_bytes() {
        b"bcls" => u32s(&[cc(b"aobj")]),
        b"clas" => u32s(&[cc(b"astr")]),
        b"stdv" => ids(&[if out { OUT_DEVICE } else { IN_DEVICE }]),
        b"ownd" => u32s(&[]),
        b"sact" | b"schn" => u32s(&[1]),
        b"sdir" => u32s(&[(!out).into()]),
        b"term" => u32s(&[if out { cc(b"spkr") } else { cc(b"line") }]),
        b"ltnc" => u32s(&[0]),
        b"sfmt" | b"pft " => Some(Value::Bytes(format(STATE.clocks[usize::from(!out)].rate()))),
        b"sfma" | b"pfta" => Some(Value::Bytes(formats())),
        _ => None,
    }
}

fn control_value(control: Id, selector: u32) -> Option<Value> {
    let volume = || f32::from_bits(STATE.volume.load(Ordering::Relaxed));
    let number = |v: f32| u32s(&[v.to_bits()]);
    match (control, &selector.to_be_bytes()) {
        (VOLUME, b"bcls") => u32s(&[cc(b"levl")]),
        (VOLUME, b"clas") => u32s(&[cc(b"vlme")]),
        (MUTE, b"bcls") => u32s(&[cc(b"togl")]),
        (MUTE, b"clas") => u32s(&[cc(b"mute")]),
        (_, b"stdv") => ids(&[OUT_DEVICE]),
        (_, b"ownd") => u32s(&[]),
        (_, b"cscp") => u32s(&[SCOPE_OUTPUT]),
        (_, b"celm") => u32s(&[0]),
        (VOLUME, b"lcsv") => number(volume()),
        (VOLUME, b"lcdv") => number(to_db(volume())),
        (VOLUME, b"lcdr") => f64s(&[MIN_DB.into(), 0.0]),
        (VOLUME, b"lcsd" | b"lcds") => number(0.0),
        (MUTE, b"bcvl") => u32s(&[STATE.mute.load(Ordering::Relaxed).into()]),
        _ => None,
    }
}

fn value(object: Id, address: &Address, qualifier: Qualifier) -> Result<Value, i32> {
    match object {
        PLUGIN => plugin_value(address.selector, qualifier),
        OUT_DEVICE | IN_DEVICE => device_value(object, address.selector, address.scope, &qualifier),
        OUT_STREAM | IN_STREAM => stream_value(object, address.selector),
        VOLUME | MUTE => control_value(object, address.selector),
        _ => return Err(BAD_OBJECT),
    }
    .ok_or(UNKNOWN_PROPERTY)
}

fn settable(object: Id, selector: u32) -> bool {
    matches!(
        (object, &selector.to_be_bytes()),
        (PLUGIN, b"lend" | b"advn")
            | (OUT_DEVICE | IN_DEVICE, b"nsrt")
            | (OUT_STREAM | IN_STREAM, b"sfmt" | b"pft ")
            | (VOLUME, b"lcsv" | b"lcdv")
            | (MUTE, b"bcvl")
    )
}

unsafe extern "C" fn has_property(_: DriverRef, object: Id, _: i32, address: *const Address) -> u8 {
    let object = kind(object);
    // SAFETY: the host passes a valid address, here and in every call below
    value(object, unsafe { &*address }, Qualifier::None)
        .is_ok()
        .into()
}

unsafe extern "C" fn is_settable(
    _: DriverRef,
    object: Id,
    _: i32,
    address: *const Address,
    out: *mut u8,
) -> i32 {
    let object = kind(object);
    unsafe {
        if let Err(e) = value(object, &*address, Qualifier::None) {
            return e;
        }
        *out = settable(object, (*address).selector).into();
    }
    OK
}

unsafe extern "C" fn get_size(
    _: DriverRef,
    object: Id,
    _: i32,
    address: *const Address,
    qualifier_size: u32,
    qualifier: *const c_void,
    size: *mut u32,
) -> i32 {
    let object = kind(object);
    // SAFETY: the host passes a valid address and `qualifier_size` qualifier bytes
    let (address, qualifier) = unsafe {
        let address = &*address;
        (
            address,
            decode_qualifier(address.selector, qualifier_size, qualifier),
        )
    };
    match value(object, address, qualifier) {
        Ok(v) => {
            unsafe {
                *size = match v {
                    Value::Bytes(b) => b.len() as u32,
                    Value::Text(_) | Value::Owned(_) => size_of::<CfRef>() as u32,
                }
            };
            OK
        }
        Err(e) => e,
    }
}

unsafe extern "C" fn get_data(
    _: DriverRef,
    object: Id,
    _: i32,
    address: *const Address,
    qualifier_size: u32,
    qualifier: *const c_void,
    capacity: u32,
    size: *mut u32,
    data: *mut c_void,
) -> i32 {
    let object = kind(object);
    // SAFETY: `data` holds `capacity` bytes, and the host passes `qualifier_size` qualifier bytes
    unsafe {
        let selector = (*address).selector;
        let q = decode_qualifier(selector, qualifier_size, qualifier);
        if object == VOLUME && capacity >= 4 && [cc(b"lcsd"), cc(b"lcds")].contains(&selector) {
            // converted in place
            let v = data.cast::<f32>();
            *v = if selector == cc(b"lcsd") {
                to_db(*v)
            } else {
                to_scalar(*v)
            };
            *size = 4;
            return OK;
        }
        match value(object, &*address, q) {
            Ok(Value::Bytes(b)) => {
                // lists may be cut short, single values may not
                let list = matches!(
                    &selector.to_be_bytes(),
                    b"ownd"
                        | b"ctrl"
                        | b"stm#"
                        | b"dev#"
                        | b"nsr#"
                        | b"sfma"
                        | b"pfta"
                        | b"akin"
                        | b"cust"
                );
                if !list && b.len() > capacity as usize {
                    return BAD_SIZE;
                }
                let item = match &selector.to_be_bytes() {
                    b"nsr#" => 16,
                    b"sfma" | b"pfta" => 56,
                    b"cust" => 12,
                    _ => 4,
                };
                let n = b.len().min(capacity as usize / item * item);
                std::ptr::copy_nonoverlapping(b.as_ptr(), data.cast(), n);
                *size = n as u32;
                OK
            }
            Ok(Value::Text(s)) if capacity as usize >= size_of::<CfRef>() => {
                *data.cast::<CfRef>() = cf_string(s);
                *size = size_of::<CfRef>() as u32;
                OK
            }
            Ok(Value::Owned(s)) if capacity as usize >= size_of::<CfRef>() => {
                *data.cast::<CfRef>() = cf_string(&s);
                *size = size_of::<CfRef>() as u32;
                OK
            }
            Ok(Value::Text(_) | Value::Owned(_)) => BAD_SIZE,
            Err(e) => e,
        }
    }
}

unsafe extern "C" fn set_data(
    _: DriverRef,
    object: Id,
    pid: i32,
    address: *const Address,
    _: u32,
    _: *const c_void,
    size: u32,
    data: *const c_void,
) -> i32 {
    let object = kind(object);
    // SAFETY: `data` holds `size` bytes, checked before each read
    unsafe {
        let selector = (*address).selector;
        if !settable(object, selector) {
            return value(object, &*address, Qualifier::None)
                .err()
                .unwrap_or(UNSUPPORTED);
        }
        let need = match object {
            VOLUME | MUTE => 4,
            OUT_STREAM | IN_STREAM => 40,
            _ => 8,
        };
        if size < need {
            return BAD_SIZE;
        }
        match object {
            PLUGIN => {
                let s = *data.cast::<CfRef>();
                if selector == ADVANCE {
                    if s.is_null() {
                        return ILLEGAL;
                    }
                    return set_advance(pid, CFStringGetIntValue(s).max(0) as u32);
                }
                if s.is_null() || CFStringGetLength(s) == 0 {
                    disown(pid);
                    return OK;
                }
                own(pid, CFStringGetIntValue(s).max(0) as u32)
            }
            VOLUME => {
                let v = *data.cast::<f32>();
                let v = if selector == cc(b"lcdv") {
                    to_scalar(v)
                } else {
                    v.clamp(0.0, 1.0)
                };
                if STATE.volume.swap(v.to_bits(), Ordering::Relaxed) != v.to_bits() {
                    changed(VOLUME, cc(b"lcsv"), SCOPE_GLOBAL);
                    changed(VOLUME, cc(b"lcdv"), SCOPE_GLOBAL);
                }
                OK
            }
            MUTE => {
                let v = *data.cast::<u32>() != 0;
                if STATE.mute.swap(v, Ordering::Relaxed) != v {
                    changed(MUTE, cc(b"bcvl"), SCOPE_GLOBAL);
                }
                OK
            }
            OUT_STREAM | IN_STREAM => {
                let rate = *data.cast::<f64>();
                let wanted = std::slice::from_raw_parts(data.cast::<u8>().add(8), 28);
                if wanted != &format(48_000)[8..36] {
                    return BAD_FORMAT;
                }
                request_rate(rate)
            }
            _ => request_rate(*data.cast::<f64>()),
        }
    }
}

unsafe extern "C" fn initialize(_: DriverRef, host: *mut Host) -> i32 {
    HOST.store(host, Ordering::Release);
    // before any realtime thread needs it
    ticks_per_second();
    // SAFETY: no arguments
    let now = unsafe { mach_absolute_time() };
    STATE.start.store(now, Ordering::Relaxed);
    log(c"EON EQ driver: loaded (%d %d)", 0, 1);
    OK
}

unsafe extern "C" fn create_device(
    _: DriverRef,
    _: CfRef,
    _: *const ClientInfo,
    _: *mut Id,
) -> i32 {
    UNSUPPORTED
}

unsafe extern "C" fn destroy_device(_: DriverRef, _: Id) -> i32 {
    UNSUPPORTED
}

unsafe extern "C" fn client(_: DriverRef, _: Id, _: *const ClientInfo) -> i32 {
    OK
}

unsafe extern "C" fn perform_change(_: DriverRef, device: Id, action: u64, _: *mut c_void) -> i32 {
    let device = kind(device);
    let Some(i) = index(device) else {
        return BAD_OBJECT;
    };
    if action & LATENCY_CHANGE != 0 {
        STATE.latency.store(action as u32, Ordering::Relaxed);
        return OK;
    }
    // an older one was overtaken by a request that will be here too
    if action == u64::from(STATE.target.load(Ordering::Acquire)) {
        STATE.clocks[i].set_rate(action as u32);
        RING.clear();
    }
    OK
}

unsafe extern "C" fn abort_change(_: DriverRef, _: Id, _: u64, _: *mut c_void) -> i32 {
    OK
}

unsafe extern "C" fn start_io(_: DriverRef, device: Id, _: u32) -> i32 {
    let Some(i) = index(kind(device)) else {
        return BAD_OBJECT;
    };
    if STATE.running[i].load(Ordering::Relaxed) == 0 && i == 0 {
        // or reads before its first write would be measured against the end of what played last
        RING.clear();
    }
    STATE.running[i].fetch_add(1, Ordering::Release);
    OK
}

unsafe extern "C" fn stop_io(_: DriverRef, device: Id, _: u32) -> i32 {
    let device = kind(device);
    if device == 0 {
        // the last calls for a device that is gone
        return OK;
    }
    let Some(i) = index(device) else {
        return BAD_OBJECT;
    };
    let one_less = |n: u32| n.checked_sub(1);
    match STATE.running[i].try_update(Ordering::Release, Ordering::Relaxed, one_less) {
        Ok(_) => OK,
        Err(_) => ILLEGAL,
    }
}

unsafe extern "C" fn zero_time_stamp(
    _: DriverRef,
    device: Id,
    _: u32,
    sample: *mut f64,
    host: *mut u64,
    seed: *mut u64,
) -> i32 {
    // a device that is gone keeps its time until the host has stopped its IO
    let i = index(kind(device)).unwrap_or(0);
    let clock = &STATE.clocks[i];
    let start = STATE.start.load(Ordering::Relaxed);
    let period = ticks_per_second() / f64::from(clock.rate()) * f64::from(PERIOD);
    // SAFETY: the host passes valid pointers
    unsafe {
        let n = (mach_absolute_time().saturating_sub(start) as f64 / period).floor();
        *sample = n * f64::from(PERIOD);
        *host = start + (n * period) as u64;
        *seed = clock.seed.load(Ordering::Relaxed);
    }
    OK
}

fn does(device: Id, operation: u32) -> bool {
    matches!(
        (device, operation),
        (OUT_DEVICE, WRITE_MIX) | (IN_DEVICE, READ_INPUT)
    )
}

unsafe extern "C" fn will_do(
    _: DriverRef,
    device: Id,
    _: u32,
    operation: u32,
    will: *mut u8,
    in_place: *mut u8,
) -> i32 {
    let device = kind(device);
    // SAFETY: the host passes valid pointers
    unsafe {
        *will = does(device, operation).into();
        *in_place = 1;
    }
    OK
}

unsafe extern "C" fn begin_end(
    _: DriverRef,
    _: Id,
    _: u32,
    _: u32,
    _: u32,
    _: *const c_void,
) -> i32 {
    OK
}

/// Where AudioServerPlugInIOCycleInfo keeps mInputTime and mOutputTime, whose first field is the sample time.
const INPUT_TIME: usize = 80;
const OUTPUT_TIME: usize = 144;

unsafe extern "C" fn do_io(
    _: DriverRef,
    device: Id,
    _: Id,
    _: u32,
    operation: u32,
    frames: u32,
    cycle: *const c_void,
    main: *mut c_void,
    _: *mut c_void,
) -> i32 {
    let device = kind(device);
    if device == 0 {
        // the last calls for a device that is gone must not replay a stale host buffer
        if operation == READ_INPUT && !main.is_null() {
            let len = frames as usize * 2;
            // SAFETY: an input call's `main` holds `frames` frames of Float32 stereo
            unsafe { std::slice::from_raw_parts_mut(main.cast::<f32>(), len).fill(0.0) };
        }
        return OK;
    }
    if main.is_null() || !does(device, operation) {
        return OK;
    }
    let len = frames as usize * 2;
    let [out, back] = &STATE.clocks;
    // half way through a rate change the two count different samples
    let same_time = out.rate() == back.rate();
    // SAFETY: `main` holds `frames` frames of the stream's Float32 stereo, `cycle` an AudioServerPlugInIOCycleInfo
    unsafe {
        let at = |offset| (*cycle.byte_add(offset).cast::<f64>()).max(0.0) as u64;
        if operation == READ_INPUT {
            let samples = std::slice::from_raw_parts_mut(main.cast(), len);
            if same_time {
                let advance = u64::from(STATE.advance.load(Ordering::Relaxed));
                let writer_running = STATE.running[0].load(Ordering::Acquire) > 0;
                RING.read(
                    at(INPUT_TIME).saturating_add(advance),
                    samples,
                    writer_running,
                );
            } else {
                samples.fill(0.0);
            }
        } else if same_time {
            RING.write(
                at(OUTPUT_TIME),
                std::slice::from_raw_parts(main.cast(), len),
            );
        }
    }
    OK
}

#[repr(C)]
#[derive(Clone, Copy, PartialEq)]
struct Uuid([u8; 16]);

const PLUGIN_TYPE: Uuid = Uuid(0x443ABAB8_E7B3_491A_B985_BEB9187030DBu128.to_be_bytes());
const DRIVER_INTERFACE: Uuid = Uuid(0xEEA5773D_CC43_49F1_8E00_8F96E7D23B17u128.to_be_bytes());
const IUNKNOWN: Uuid = Uuid(0x00000000_0000_0000_C000_000000000046u128.to_be_bytes());

unsafe extern "C" fn query(driver: DriverRef, id: Uuid, out: *mut DriverRef) -> i32 {
    let known = id == DRIVER_INTERFACE || id == IUNKNOWN;
    // SAFETY: the caller passes a place for the interface
    unsafe { *out = if known { driver } else { std::ptr::null_mut() } };
    if known { OK } else { NO_INTERFACE }
}

/// The one driver object is static, so nobody counts.
unsafe extern "C" fn reference(_: DriverRef) -> u32 {
    1
}

type Cycle = unsafe extern "C" fn(DriverRef, Id, u32, u32, u32, *const c_void) -> i32;
type Client = unsafe extern "C" fn(DriverRef, Id, *const ClientInfo) -> i32;
type Change = unsafe extern "C" fn(DriverRef, Id, u64, *mut c_void) -> i32;
type Io = unsafe extern "C" fn(DriverRef, Id, u32) -> i32;

/// AudioServerPlugInDriverInterface.
#[repr(C)]
struct Interface {
    reserved: usize,
    query: unsafe extern "C" fn(DriverRef, Uuid, *mut DriverRef) -> i32,
    add_ref: unsafe extern "C" fn(DriverRef) -> u32,
    release: unsafe extern "C" fn(DriverRef) -> u32,
    initialize: unsafe extern "C" fn(DriverRef, *mut Host) -> i32,
    create_device: unsafe extern "C" fn(DriverRef, CfRef, *const ClientInfo, *mut Id) -> i32,
    destroy_device: unsafe extern "C" fn(DriverRef, Id) -> i32,
    add_client: Client,
    remove_client: Client,
    perform_change: Change,
    abort_change: Change,
    has_property: unsafe extern "C" fn(DriverRef, Id, i32, *const Address) -> u8,
    is_settable: unsafe extern "C" fn(DriverRef, Id, i32, *const Address, *mut u8) -> i32,
    get_size: unsafe extern "C" fn(
        DriverRef,
        Id,
        i32,
        *const Address,
        u32,
        *const c_void,
        *mut u32,
    ) -> i32,
    get_data: unsafe extern "C" fn(
        DriverRef,
        Id,
        i32,
        *const Address,
        u32,
        *const c_void,
        u32,
        *mut u32,
        *mut c_void,
    ) -> i32,
    set_data: unsafe extern "C" fn(
        DriverRef,
        Id,
        i32,
        *const Address,
        u32,
        *const c_void,
        u32,
        *const c_void,
    ) -> i32,
    start_io: Io,
    stop_io: Io,
    zero_time_stamp: unsafe extern "C" fn(DriverRef, Id, u32, *mut f64, *mut u64, *mut u64) -> i32,
    will_do: unsafe extern "C" fn(DriverRef, Id, u32, u32, *mut u8, *mut u8) -> i32,
    begin_io: Cycle,
    do_io: unsafe extern "C" fn(
        DriverRef,
        Id,
        Id,
        u32,
        u32,
        u32,
        *const c_void,
        *mut c_void,
        *mut c_void,
    ) -> i32,
    end_io: Cycle,
}

static INTERFACE: Interface = Interface {
    reserved: 0,
    query,
    add_ref: reference,
    release: reference,
    initialize,
    create_device,
    destroy_device,
    add_client: client,
    remove_client: client,
    perform_change,
    abort_change,
    has_property,
    is_settable,
    get_size,
    get_data,
    set_data,
    start_io,
    stop_io,
    zero_time_stamp,
    will_do,
    begin_io: begin_end,
    do_io,
    end_io: begin_end,
};

/// What a COM object is: a pointer to its table.
static DRIVER: &Interface = &INTERFACE;

/// The factory named in Info.plist.
///
/// # Safety
/// `kind` must be a CFUUIDRef, as CFPlugIn passes it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn EonEqDriverFactory(_: CfRef, kind: CfRef) -> *mut c_void {
    if unsafe { CFUUIDGetUUIDBytes(kind) } != PLUGIN_TYPE {
        return std::ptr::null_mut();
    }
    (&raw const DRIVER).cast_mut().cast()
}

#[cfg(test)]
mod tests;
