use super::*;
use std::ptr::{null, null_mut};
use std::sync::Mutex;

/// The driver is one global, so tests that change it take turns.
static TURN: Mutex<()> = Mutex::new(());

fn turn() -> std::sync::MutexGuard<'static, ()> {
    TURN.lock().unwrap_or_else(|e| e.into_inner())
}

fn at(selector: &[u8; 4], scope: u32) -> Address {
    Address {
        selector: cc(selector),
        scope,
        element: 0,
    }
}

fn wait_until_gone() {
    let t = std::time::Instant::now();
    // not `list`, whose two calls could see them go in between
    while STATE.owner.load(Ordering::Acquire) != 0 {
        assert!(
            t.elapsed().as_secs() < 5,
            "the devices outlived their owner"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn switch_off() {
    set_active(me(), "");
    wait_until_gone();
}

/// Installs a stack host for a test and keeps workers from using it once it is gone.
struct HostGuard;

impl HostGuard {
    fn install(host: *mut Host) -> HostGuard {
        HOST.store(host, Ordering::Release);
        HostGuard
    }
}

impl Drop for HostGuard {
    fn drop(&mut self) {
        HOST.store(null_mut(), Ordering::Release);
        wait_for_workers();
    }
}

/// `object` is a kind or an id from a list.
fn get(object: Id, selector: &[u8; 4], scope: u32) -> Vec<u8> {
    get_with_qualifier(object, selector, scope, &[])
}

fn list(object: Id, selector: &[u8; 4], scope: u32) -> Vec<u32> {
    list_with_qualifier(object, selector, scope, &[])
}

fn get_with_qualifier(object: Id, selector: &[u8; 4], scope: u32, qualifier: &[u8]) -> Vec<u8> {
    let object = if object < 8 { id(object) } else { object };
    let a = at(selector, scope);
    let q: *const c_void = if qualifier.is_empty() {
        null()
    } else {
        qualifier.as_ptr().cast()
    };
    let qsize = qualifier.len() as u32;
    let mut size = 0;
    let expected = unsafe {
        assert_eq!(get_size(null_mut(), object, 1, &a, qsize, q, &mut size), OK);
        size
    };
    let mut data = vec![0u8; expected as usize];
    let got = unsafe {
        get_data(
            null_mut(),
            object,
            1,
            &a,
            qsize,
            q,
            expected,
            &mut size,
            data.as_mut_ptr().cast(),
        )
    };
    assert_eq!((got, size), (OK, expected));
    data
}

fn list_with_qualifier(object: Id, selector: &[u8; 4], scope: u32, qualifier: &[u8]) -> Vec<u32> {
    get_with_qualifier(object, selector, scope, qualifier)
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| u32::from_ne_bytes(*b))
        .collect()
}

fn set_text(selector: &[u8; 4], pid: i32, text: &str) -> i32 {
    let s = cf_string(text);
    let a = at(selector, SCOPE_GLOBAL);
    unsafe {
        let data = (&raw const s).cast();
        let got = set_data(null_mut(), PLUGIN, pid, &a, 0, null(), 8, data);
        CFRelease(s);
        got
    }
}

fn set_active(pid: i32, text: &str) {
    assert_eq!(set_text(b"lend", pid, text), OK);
}

// sizes and offsets printed by clang from the SDK's AudioServerPlugIn.h
#[test]
fn layouts_match_the_sdk() {
    assert_eq!(size_of::<Interface>(), 184);
    assert_eq!(size_of::<Host>(), 40);
    assert_eq!(size_of::<Event>(), 32);
    assert_eq!(format(48_000).len(), 40);
    assert_eq!(formats().len(), 56 * RATES.len());
    assert_eq!(get(OUT_DEVICE, b"srnd", SCOPE_OUTPUT).len(), 12 + 2 * 20);
}

fn me() -> i32 {
    std::process::id() as i32
}

#[test]
fn devices_live_and_die_with_their_owner() {
    let _turn = turn();
    assert_eq!(list(PLUGIN, b"dev#", SCOPE_GLOBAL), []);
    let mut owner = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    set_active(owner.id() as i32, "2000");
    assert_eq!(
        list(PLUGIN, b"dev#", SCOPE_GLOBAL),
        [id(OUT_DEVICE), id(IN_DEVICE)]
    );
    assert_eq!(list(OUT_DEVICE, b"ltnc", SCOPE_OUTPUT), [2000]);
    // someone else's "off"
    set_active(me(), "");
    std::thread::sleep(LINGER + LINGER / 2);
    assert_eq!(list(PLUGIN, b"dev#", SCOPE_GLOBAL).len(), 2);
    owner.kill().unwrap();
    owner.wait().unwrap();
    wait_until_gone();
}

#[test]
fn a_disowned_owner_notifies_on_the_worker() {
    static SELECTORS: Mutex<Vec<u32>> = Mutex::new(Vec::new());
    unsafe extern "C" fn note(_: *const Host, _: Id, _: u32, address: *const Address) -> i32 {
        let selector = unsafe { (*address).selector };
        SELECTORS.lock().unwrap().push(selector);
        OK
    }
    unsafe extern "C" fn quiet(_: *const Host, _: Id, _: u64, _: *mut c_void) -> i32 {
        OK
    }
    let _turn = turn();
    wait_for_workers();
    let mut host = Host {
        properties_changed: note,
        storage: [null(); 3],
        request_change: quiet,
    };
    let _host = HostGuard::install(&mut host);
    let mut owner = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    set_active(owner.id() as i32, "0");
    wait_for_workers();
    SELECTORS.lock().unwrap().clear();
    owner.kill().unwrap();
    owner.wait().unwrap();
    wait_until_gone();
    wait_for_workers();
    assert_eq!(*SELECTORS.lock().unwrap(), [cc(b"dev#"), cc(b"ownd")]);
}

#[test]
fn a_dead_owner_gets_no_devices() {
    let _turn = turn();
    let mut owner = std::process::Command::new("true").spawn().unwrap();
    owner.wait().unwrap();
    assert_eq!(own(owner.id() as i32, 0), ILLEGAL);
    assert_eq!(list(PLUGIN, b"dev#", SCOPE_GLOBAL), []);
}

#[test]
fn a_live_owner_keeps_the_devices() {
    let _turn = turn();
    // one that could be watched, so only the owner is in its way
    let mut other = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let pid = other.id() as i32;
    set_active(me(), "100");
    let lease = *LEASE.lock().unwrap();
    let got = set_text(b"lend", pid, "2000");
    let direct = own(pid, 2000);
    let state = (
        STATE.owner.load(Ordering::Acquire),
        WATCHED.load(Ordering::Acquire),
        *LEASE.lock().unwrap(),
        STATE.latency.load(Ordering::Relaxed),
    );
    other.kill().unwrap();
    other.wait().unwrap();
    switch_off();
    assert_eq!((got, direct), (ILLEGAL, ILLEGAL));
    assert_eq!(state, (me(), me(), lease, 100));
}

fn rates() -> [f64; 2] {
    [OUT_DEVICE, IN_DEVICE]
        .map(|d| f64::from_ne_bytes(get(d, b"nsrt", SCOPE_GLOBAL).try_into().unwrap()))
}

fn loop_back(sample: f64) -> f32 {
    let (mut played, mut read) = ([0.5; 2], [9.0; 2]);
    cycle(OUT_DEVICE, sample, &mut played);
    cycle(IN_DEVICE, sample, &mut read);
    read[0]
}

#[test]
fn each_device_changes_rate_in_its_own_turn() {
    let _turn = turn();
    let perform =
        |device, rate| unsafe { perform_change(null_mut(), id(device), rate, null_mut()) };
    assert_eq!((rates(), loop_back(7000.0)), ([48_000.0; 2], 0.5));
    assert_eq!(request_rate(96_000.0), OK);
    assert_eq!(rates(), [48_000.0; 2]);
    perform(OUT_DEVICE, 96_000);
    assert_eq!((rates(), loop_back(7000.0)), ([96_000.0, 48_000.0], 0.0));
    perform(IN_DEVICE, 96_000);
    assert_eq!((rates(), loop_back(7000.0)), ([96_000.0; 2], 0.5));
    // back again before a change to 44.1 kHz was carried out: the last one wins
    assert_eq!(request_rate(44_100.0), OK);
    assert_eq!(request_rate(48_000.0), OK);
    for rate in [44_100, 48_000, 44_100] {
        perform(OUT_DEVICE, rate);
        perform(IN_DEVICE, rate);
    }
    assert_eq!(rates(), [48_000.0; 2]);
    assert_eq!(request_rate(12_345.0), BAD_FORMAT);
    // an owner that dies in between leaves nothing behind for the next one
    assert_eq!(request_rate(44_100.0), OK);
    perform(OUT_DEVICE, 44_100);
    assert_eq!(loop_back(7000.0), 0.0);
    set_active(me(), "0");
    assert_eq!((rates(), loop_back(7000.0)), ([44_100.0; 2], 0.5));
    switch_off();
    assert_eq!(request_rate(48_000.0), OK);
    perform(OUT_DEVICE, 48_000);
    perform(IN_DEVICE, 48_000);
}

fn clock(device: Id) -> (f64, u64) {
    let (mut sample, mut host, mut seed) = (0.0, 0, 0);
    unsafe { zero_time_stamp(null_mut(), id(device), 1, &mut sample, &mut host, &mut seed) };
    (sample, host)
}

/// Found live: macOS put a remembered rate back while ours was on its way, and only the output went through both.
#[test]
fn devices_at_one_rate_share_one_time_line_however_they_got_there() {
    let _turn = turn();
    let perform =
        |device, rate| unsafe { perform_change(null_mut(), id(device), rate, null_mut()) };
    assert_eq!(request_rate(96_000.0), OK);
    perform(OUT_DEVICE, 96_000);
    assert_eq!(request_rate(48_000.0), OK);
    perform(OUT_DEVICE, 48_000);
    assert_eq!((rates(), loop_back(7000.0)), ([48_000.0; 2], 0.5));
    let (a, b) = (clock(OUT_DEVICE), clock(IN_DEVICE));
    // a time stamp may have passed between the two
    assert!(a == b || a.0 + f64::from(PERIOD) == b.0, "{a:?} {b:?}");
}

/// Found live: the host kept the buffers of a device it had just removed, and the next one with its id stayed silent.
#[test]
fn devices_never_come_back_under_the_same_ids() {
    let _turn = turn();
    set_active(me(), "0");
    let old = list(PLUGIN, b"dev#", SCOPE_GLOBAL);
    switch_off();
    set_active(me(), "0");
    let new = list(PLUGIN, b"dev#", SCOPE_GLOBAL);
    assert!(new.iter().all(|d| !old.contains(d)), "{old:?} {new:?}");
    unsafe {
        start_io(null_mut(), new[0], 1);
        // last calls for the old one
        assert_eq!(start_io(null_mut(), old[0], 1), BAD_OBJECT);
        assert_eq!(stop_io(null_mut(), old[0], 1), OK);
        let (mut sample, mut host, mut seed) = (-1.0, 0, 0);
        let t = zero_time_stamp(null_mut(), old[1], 1, &mut sample, &mut host, &mut seed);
        assert!(t == OK && sample >= 0.0 && host > 0);
        assert_eq!(list(new[0], b"goin", SCOPE_GLOBAL), [1]);
        stop_io(null_mut(), new[0], 1);
        assert_eq!(list(new[0], b"goin", SCOPE_GLOBAL), [0]);
    }
    switch_off();
    assert_eq!([kind(0), kind(9), kind(16)], [0; 3]);
}

/// Found live: taking the devices down together with the app's aggregate hung the audio server.
#[test]
fn devices_linger_and_are_kept_when_taken_again() {
    let _turn = turn();
    set_active(me(), "0");
    let old = list(PLUGIN, b"dev#", SCOPE_GLOBAL);
    set_active(me(), "");
    assert_eq!(list(PLUGIN, b"dev#", SCOPE_GLOBAL), old);
    set_active(me(), "0");
    std::thread::sleep(LINGER + LINGER / 2);
    assert_eq!(list(PLUGIN, b"dev#", SCOPE_GLOBAL), old);
    switch_off();
}

/// The host may drop a request, and then the app asks for the same rate again.
#[test]
fn a_lost_request_can_be_repeated() {
    use std::sync::mpsc::{Sender, channel};
    static SENT: Mutex<Option<Sender<(Id, u64)>>> = Mutex::new(None);
    unsafe extern "C" fn note(_: *const Host, device: Id, rate: u64, _: *mut c_void) -> i32 {
        SENT.lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .send((device, rate))
            .unwrap();
        ILLEGAL
    }
    unsafe extern "C" fn quiet(_: *const Host, _: Id, _: u32, _: *const Address) -> i32 {
        OK
    }
    let _turn = turn();
    let (tx, rx) = channel();
    *SENT.lock().unwrap() = Some(tx);
    let mut host = Host {
        properties_changed: quiet,
        storage: [null(); 3],
        request_change: note,
    };
    let _host = HostGuard::install(&mut host);
    let next = || rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
    for _ in 0..2 {
        assert_eq!(request_rate(96_000.0), OK);
        assert_eq!(
            [next(), next()],
            [(id(OUT_DEVICE), 96_000), (id(IN_DEVICE), 96_000)]
        );
    }
    assert_eq!(request_rate(48_000.0), OK);
    assert_eq!(
        [next(), next()],
        [(id(OUT_DEVICE), 48_000), (id(IN_DEVICE), 48_000)]
    );
    assert_eq!(request_rate(48_000.0), OK);
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!(rx.try_recv().is_err(), "already there");
}

#[test]
fn a_delayed_change_does_not_touch_a_new_generation() {
    static CALLS: Mutex<Vec<(Id, u64)>> = Mutex::new(Vec::new());
    unsafe extern "C" fn record(_: *const Host, device: Id, action: u64, _: *mut c_void) -> i32 {
        CALLS.lock().unwrap().push((device, action));
        OK
    }
    unsafe extern "C" fn quiet(_: *const Host, _: Id, _: u32, _: *const Address) -> i32 {
        OK
    }
    let _turn = turn();
    let generation = GENERATION.load(Ordering::Acquire);
    let old_generation = generation.wrapping_sub(1);
    let mut host = Host {
        properties_changed: quiet,
        storage: [null(); 3],
        request_change: record,
    };
    let _host = HostGuard::install(&mut host);
    CALLS.lock().unwrap().clear();
    deliver_change(ChangeRequest {
        devices: &[OUT_DEVICE],
        action: 48_000,
        generation: old_generation,
    });
    assert!(CALLS.lock().unwrap().is_empty());
    deliver_change(ChangeRequest {
        devices: &[OUT_DEVICE],
        action: 48_000,
        generation,
    });
    assert_eq!(*CALLS.lock().unwrap(), [(id(OUT_DEVICE), 48_000)]);
    let before = list(OUT_DEVICE, b"ltnc", SCOPE_OUTPUT);
    assert_eq!(
        unsafe {
            perform_change(
                null_mut(),
                id_at(old_generation, OUT_DEVICE),
                LATENCY_CHANGE | 1024,
                null_mut(),
            )
        },
        BAD_OBJECT
    );
    assert_eq!(list(OUT_DEVICE, b"ltnc", SCOPE_OUTPUT), before);
}

#[test]
fn every_object_answers_what_the_host_asks() {
    let _turn = turn();
    set_active(me(), "0");
    let mut queue = vec![PLUGIN];
    let mut seen = Vec::new();
    while let Some(object) = queue.pop() {
        assert_eq!(list(object, b"clas", SCOPE_GLOBAL).len(), 1);
        assert_eq!(list(object, b"bcls", SCOPE_GLOBAL).len(), 1);
        for child in list(object, b"ownd", SCOPE_GLOBAL) {
            assert_eq!(list(child, b"stdv", SCOPE_GLOBAL), [object]);
            queue.push(child);
        }
        seen.push(object);
    }
    seen.sort();
    assert_eq!(seen, [1, 2, 3, 4, 5, 6, 7].map(id));
    // the output shows no input and the loopback no output
    assert_eq!(list(OUT_DEVICE, b"stm#", SCOPE_INPUT), []);
    assert_eq!(list(IN_DEVICE, b"stm#", SCOPE_OUTPUT), []);
    assert_eq!(list(IN_DEVICE, b"hidn", SCOPE_GLOBAL), [1]);
    assert_eq!(list(IN_DEVICE, b"dflt", SCOPE_INPUT), [0]);
    let unknown = at(b"zzzz", SCOPE_GLOBAL);
    unsafe {
        assert_eq!(has_property(null_mut(), OUT_DEVICE, 1, &unknown), 0);
        assert_eq!(
            has_property(null_mut(), 8, 1, &at(b"clas", SCOPE_GLOBAL)),
            0
        );
    }
    switch_off();
}

#[test]
fn owned_objects_can_be_filtered_by_class() {
    let _turn = turn();
    set_active(me(), "0");
    // unaligned qualifier bytes
    let classes = |ids: &[u32]| {
        let mut bytes = vec![0u8];
        for id in ids {
            bytes.extend(id.to_ne_bytes());
        }
        bytes
    };
    let query = |object, scope, ids: &[u32]| {
        let bytes = classes(ids);
        list_with_qualifier(object, b"ownd", scope, &bytes[1..])
    };
    let all = [id(OUT_STREAM), id(VOLUME), id(MUTE)];
    assert_eq!(
        list_with_qualifier(OUT_DEVICE, b"ownd", SCOPE_OUTPUT, b""),
        all
    );
    assert_eq!(query(OUT_DEVICE, SCOPE_OUTPUT, &[cc(b"aobj")]), all);
    assert_eq!(
        query(OUT_DEVICE, SCOPE_OUTPUT, &[cc(b"astr")]),
        [id(OUT_STREAM)]
    );
    assert_eq!(
        query(OUT_DEVICE, SCOPE_OUTPUT, &[cc(b"actl")]),
        [id(VOLUME), id(MUTE)]
    );
    assert_eq!(
        query(OUT_DEVICE, SCOPE_OUTPUT, &[cc(b"levl")]),
        [id(VOLUME)]
    );
    assert_eq!(query(OUT_DEVICE, SCOPE_OUTPUT, &[cc(b"togl")]), [id(MUTE)]);
    // 8-byte qualifier of two class IDs must not be read as a pointer
    assert_eq!(
        query(OUT_DEVICE, SCOPE_OUTPUT, &[cc(b"astr"), cc(b"actl")]),
        all
    );
    assert_eq!(query(OUT_DEVICE, SCOPE_OUTPUT, &[cc(b"nsrt")]), []);
    assert_eq!(
        query(PLUGIN, SCOPE_GLOBAL, &[cc(b"adev")]),
        [id(OUT_DEVICE), id(IN_DEVICE)]
    );
    assert_eq!(
        query(PLUGIN, SCOPE_GLOBAL, &[cc(b"aobj")]),
        [id(OUT_DEVICE), id(IN_DEVICE)]
    );
    assert_eq!(query(PLUGIN, SCOPE_GLOBAL, &[cc(b"astr")]), []);
    assert_eq!(
        query(IN_DEVICE, SCOPE_INPUT, &[cc(b"astr")]),
        [id(IN_STREAM)]
    );
    assert_eq!(query(IN_DEVICE, SCOPE_INPUT, &[cc(b"actl")]), []);
    // both size and data queries agree on the filtered list
    let bytes = classes(&[cc(b"actl")]);
    let data = get_with_qualifier(OUT_DEVICE, b"ownd", SCOPE_OUTPUT, &bytes[1..]);
    assert_eq!(data.len(), 8);
    switch_off();
}

#[test]
fn a_stale_input_call_is_silenced() {
    let _turn = turn();
    set_active(me(), "0");
    let old = list(PLUGIN, b"dev#", SCOPE_GLOBAL);
    switch_off();
    set_active(me(), "0");
    let mut cycle = [0f64; 28];
    cycle[INPUT_TIME / 8] = 5000.0;
    let mut out = [9.0f32; 128];
    let got = unsafe {
        do_io(
            null_mut(),
            old[1],
            id(IN_STREAM),
            1,
            READ_INPUT,
            64,
            cycle.as_ptr().cast(),
            out.as_mut_ptr().cast(),
            null_mut(),
        )
    };
    assert_eq!(got, OK);
    assert_eq!(out, [0.0; 128]);
    switch_off();
}

#[test]
fn plays_back_what_was_written_at_the_same_time() {
    let _turn = turn();
    let mut played: Vec<f32> = (0..256).map(|i| i as f32 / 256.0).collect();
    let mut read = vec![9.0f32; 256];
    cycle(OUT_DEVICE, 5000.0, &mut played);
    cycle(IN_DEVICE, 5000.0, &mut read);
    assert_eq!(read, played);
}

#[test]
fn the_clock_runs_at_the_rate() {
    let _turn = turn();
    unsafe { initialize(null_mut(), null_mut()) };
    let ticks = ticks_per_second() / 48_000.0;
    // pretend it started ten seconds ago
    STATE
        .start
        .fetch_sub((ticks * 480_000.0) as u64, Ordering::Relaxed);
    let (mut sample, mut host, mut seed) = (0.0, 0, 0);
    unsafe {
        zero_time_stamp(
            null_mut(),
            id(OUT_DEVICE),
            1,
            &mut sample,
            &mut host,
            &mut seed,
        )
    };
    assert_eq!(sample, f64::from(PERIOD) * 29.0);
    let since = (unsafe { mach_absolute_time() } - host) as f64 / ticks;
    assert!((0.0..f64::from(PERIOD)).contains(&since), "{since}");
}

#[test]
fn volume_converts_both_ways() {
    for v in [0.0, 0.25, 1.0] {
        assert!((to_scalar(to_db(v)) - v).abs() < 1e-6);
    }
}

fn text(selector: &[u8; 4]) -> String {
    let bytes = get(PLUGIN, selector, SCOPE_GLOBAL);
    let s = usize::from_ne_bytes(bytes.try_into().unwrap()) as CfRef;
    let mut out = [0u8; 64];
    unsafe extern "C" {
        fn CFStringGetCString(s: CfRef, to: *mut u8, size: isize, encoding: u32) -> u8;
    }
    unsafe {
        assert_ne!(CFStringGetCString(s, out.as_mut_ptr(), 64, 0x0800_0100), 0);
        CFRelease(s);
    }
    let text = CStr::from_bytes_until_nul(&out).unwrap();
    text.to_str().unwrap().to_owned()
}

fn advance(pid: i32, text: &str) -> i32 {
    set_text(b"advn", pid, text)
}

/// One cycle of `data` at `sample` on the output or the loopback.
fn cycle(device: Id, sample: f64, data: &mut [f32]) {
    let (stream, operation, time) = match device {
        OUT_DEVICE => (OUT_STREAM, WRITE_MIX, OUTPUT_TIME),
        _ => (IN_STREAM, READ_INPUT, INPUT_TIME),
    };
    let mut cycle = [0f64; 28];
    cycle[time / 8] = sample;
    let got = unsafe {
        do_io(
            null_mut(),
            id(device),
            stream,
            1,
            operation,
            data.len() as u32 / 2,
            cycle.as_ptr().cast(),
            data.as_mut_ptr().cast(),
            null_mut(),
        )
    };
    assert_eq!(got, OK);
}

#[test]
fn only_the_owner_advances_the_loopback() {
    let _turn = turn();
    assert_eq!(advance(0, "10"), ILLEGAL);
    assert_eq!(advance(me(), "10"), ILLEGAL);
    set_active(me(), "0");
    assert_eq!(advance(me() + 1, "10"), ILLEGAL);
    assert_eq!(text(b"advn"), "0");
    for (set, got) in [("9999", "512"), ("-5", "0"), ("100", "100")] {
        assert_eq!(advance(me(), set), OK);
        assert_eq!(text(b"advn"), got);
    }
    let mut played: Vec<f32> = (0..512).map(|i| i as f32).collect();
    let mut read = [9.0; 64];
    cycle(OUT_DEVICE, 5000.0, &mut played);
    cycle(IN_DEVICE, 5000.0, &mut read);
    assert_eq!(read, played[200..264]);
    // the next owner starts without it, and without the last owner's samples
    switch_off();
    set_active(me(), "0");
    assert_eq!(text(b"advn"), "0");
    cycle(IN_DEVICE, 5000.0, &mut read);
    assert_eq!(read, [0.0; 64]);
    // only once it plays its own samples are they readable
    let mut fresh: Vec<f32> = (0..512).map(|i| i as f32 * 0.5).collect();
    cycle(OUT_DEVICE, 5000.0, &mut fresh);
    cycle(IN_DEVICE, 5000.0, &mut read);
    assert_eq!(read, fresh[..64]);
    switch_off();
}

#[test]
fn headroom_counts_only_while_the_output_plays() {
    let _turn = turn();
    set_active(me(), "0");
    assert_eq!(text(b"hdrm"), "4294967295,0,0");
    let (mut played, mut read) = ([0.5; 512], [0.0; 64]);
    cycle(OUT_DEVICE, 5000.0, &mut played);
    unsafe { start_io(null_mut(), id(OUT_DEVICE), 1) };
    // what played before the start is no measure
    cycle(IN_DEVICE, 9000.0, &mut read);
    assert_eq!(text(b"hdrm"), "4294967295,0,0");
    cycle(OUT_DEVICE, 9000.0, &mut played);
    cycle(IN_DEVICE, 9000.0, &mut read);
    assert_eq!(text(b"hdrm"), "224,0,0");
    assert_eq!(advance(me(), "100"), OK);
    assert_eq!(text(b"hdrm"), "4294967295,0,100");
    cycle(IN_DEVICE, 9000.0, &mut read);
    assert_eq!(text(b"hdrm"), "124,0,100");
    // past the end, which is an underrun once the output plays there after all
    cycle(IN_DEVICE, 9200.0, &mut read);
    assert_eq!(text(b"hdrm"), "124,0,100");
    cycle(OUT_DEVICE, 9256.0, &mut played);
    assert_eq!(text(b"hdrm"), "0,1,100");
    unsafe { stop_io(null_mut(), id(OUT_DEVICE), 1) };
    // the advance outlives the devices, and other tests read without an owner
    assert_eq!(advance(me(), "0"), OK);
    switch_off();
}

#[test]
fn an_underrun_outlives_a_restart_of_the_output() {
    let _turn = turn();
    set_active(me(), "0");
    assert_eq!(advance(me(), "100"), OK);
    let underrun = || {
        let (mut played, mut read) = ([0.5; 512], [0.0; 64]);
        unsafe { start_io(null_mut(), id(OUT_DEVICE), 1) };
        cycle(OUT_DEVICE, 9000.0, &mut played);
        cycle(IN_DEVICE, 9200.0, &mut read);
        cycle(OUT_DEVICE, 9256.0, &mut played);
        unsafe { stop_io(null_mut(), id(OUT_DEVICE), 1) };
    };
    underrun();
    assert_eq!(text(b"hdrm"), "0,1,100");
    unsafe { start_io(null_mut(), id(OUT_DEVICE), 1) };
    assert_eq!(text(b"hdrm"), "4294967295,1,100");
    unsafe { stop_io(null_mut(), id(OUT_DEVICE), 1) };
    // a new advance starts the count over
    assert_eq!(advance(me(), "100"), OK);
    assert_eq!(text(b"hdrm"), "4294967295,0,100");
    underrun();
    assert_eq!(text(b"hdrm"), "0,1,100");
    // so does the next owner
    switch_off();
    set_active(me(), "0");
    assert_eq!(text(b"hdrm"), "4294967295,0,0");
    switch_off();
}
