//! The app's side of EON EQ.driver: a virtual output that macOS plays into and a hidden input that plays the
//! same samples back. It replaces the process tap, which costs about 50 ms on macOS 15.

use crate::audio::{SCOPE_OUTPUT, rate_of};
use crate::tap::{
    self, IoProcGuard, ListenerGuard, ObjectId, TccStatus, fourcc, get, set_nominal_rate,
};
use std::cell::Cell;
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// The name the installed driver gives its output.
pub const OUTPUT_NAME: &str = "EON EQ";
/// `Status::low_latency` while the engine plays through the driver.
pub const PLAYING: &str = "Playing through EON EQ.driver";
pub const LOOPBACK_UID: &str = "dev.local.eoneq.loopback";
const OUTPUT_UID: &str = "dev.local.eoneq.out";
const BUNDLE_ID: &str = "dev.local.eoneq.driver";
/// What its devices run at.
pub const RATES: [u32; 6] = [44_100, 48_000, 88_200, 96_000, 176_400, 192_000];
/// The driver's own property: the latency in frames to report, or empty to remove the devices.
// 0.1.1 called it 'eqon': that driver could hang the audio server, so it must not be found
const ACTIVE: u32 = fourcc(b"lend");
/// Its least headroom, underruns and advance. Older drivers have neither this nor the next.
const HEADROOM: u32 = fourcc(b"hdrm");
/// How many frames ahead of its time the loopback reads.
const ADVANCE: u32 = fourcc(b"advn");
const VOLUME: u32 = fourcc(b"vmvc");
const MUTE: u32 = fourcc(b"mute");
const APPEAR: Duration = Duration::from_secs(2);
/// How long after we set the real volume its notifications are only echoes of that.
const ECHO: Duration = Duration::from_millis(300);
/// Closer volumes are the same: a device rounds what it's set to.
const SAME_VOLUME: f32 = 0.004;

/// The virtual output and the real one it stands for, 0 while there is no `Route`.
static VIRTUAL: AtomicU32 = AtomicU32::new(0);
static REAL: AtomicU32 = AtomicU32::new(0);
/// The real output has no volume or no mute control, set with `REAL`.
static NO_VOLUME: AtomicBool = AtomicBool::new(false);
static NO_MUTE: AtomicBool = AtomicBool::new(false);
/// This process has had the devices, so any that are there now are its own.
static HELD: AtomicBool = AtomicBool::new(false);
/// `permitted` has the devices for a moment, so that macOS asks for the permission.
static ASKING: AtomicBool = AtomicBool::new(false);
static ECHOES: Mutex<Echoes> = Mutex::new(Echoes::NONE);

/// Volume and mute, None without the control.
type Level = (Option<f32>, Option<u32>);

/// What tells a change someone made on one of the two outputs from the echo of our copying it there.
struct Echoes {
    /// When the virtual output's level last went to the real one.
    sent: Option<Instant>,
    volume: Written<f32>,
    mute: Written<u32>,
}

/// One control of the virtual output, as the real one last set it. Both None once someone changed it there.
struct Written<T> {
    to: Option<T>,
    /// What it still reads until the write arrives.
    from: Option<T>,
}

impl Echoes {
    const NONE: Echoes = Echoes {
        sent: None,
        volume: Written {
            to: None,
            from: None,
        },
        mute: Written {
            to: None,
            from: None,
        },
    };

    /// Whether a notification from the real output is only an echo.
    fn real_echoes(&mut self, now: Instant) -> bool {
        self.sent = self.sent.filter(|&t| now.duration_since(t) <= ECHO);
        self.sent.is_some()
    }

    /// The virtual output, now at `virt`, is about to get the level `real`.
    fn write(&mut self, real: Level, virt: Level) {
        self.volume.write(real.0, virt.0, same_volume);
        self.mute.write(real.1, virt.1, |a, b| a == b);
    }

    /// What of the virtual output's level `now` isn't an echo. A control that didn't notify is None.
    fn without_echo(&mut self, now: Level) -> Level {
        (
            self.volume.without_echo(now.0, same_volume),
            self.mute.without_echo(now.1, |a, b| a == b),
        )
    }
}

impl<T: Copy> Written<T> {
    fn write(&mut self, real: Option<T>, virt: Option<T>, same: impl Fn(T, T) -> bool) {
        self.to = real;
        self.from = real
            .zip(virt)
            .filter(|&(a, b)| !same(a, b))
            .map(|(_, old)| old);
    }

    fn without_echo(&mut self, now: Option<T>, same: impl Fn(T, T) -> bool) -> Option<T> {
        let now = now?;
        if self.to.is_some_and(|to| same(now, to)) {
            // it arrived, so the old value would be someone's change from here on
            self.from = None;
            return None;
        }
        if self.from.is_some_and(|from| same(now, from)) {
            return None;
        }
        (self.to, self.from) = (None, None);
        Some(now)
    }
}

fn same_volume(a: f32, b: f32) -> bool {
    (a - b).abs() <= SAME_VOLUME
}

/// The driver's plug-in object, None when it isn't installed or too old.
pub fn installed() -> Option<ObjectId> {
    tap::plugin_by_bundle_id(BUNDLE_ID).filter(|&id| tap::get_string(id, ACTIVE).is_some())
}

/// Whether the loopback can be read. macOS asks for the Microphone permission the first time, on another thread;
/// without it the loopback is silent.
pub fn permitted() -> bool {
    static ASKED: AtomicBool = AtomicBool::new(false);
    let status = tap::microphone_preflight();
    if status == TccStatus::Unknown && !ASKED.swap(true, Ordering::Relaxed) {
        ASKING.store(true, Ordering::Release);
        thread::spawn(|| {
            if let Ok(devices) = Devices::on()
                && let Ok(mut io) =
                    IoProcGuard::create(devices.loopback, tap::noop_proc, std::ptr::null_mut())
            {
                let _ = io.start();
            }
            wait_while(there);
            ASKING.store(false, Ordering::Release);
        });
    }
    status == TccStatus::Granted && !ASKING.load(Ordering::Acquire)
}

/// What stands behind the macOS default output: the real one when it's ours.
pub fn real_output(id: ObjectId) -> ObjectId {
    let real = REAL.load(Ordering::Acquire);
    if real != 0 && id == VIRTUAL.load(Ordering::Acquire) {
        real
    } else {
        id
    }
}

/// Waits until the devices are gone, which the driver does half a second after they were given up. Creating a tap or
/// an aggregate device meanwhile could hang the audio server.
pub fn wait_until_gone() {
    wait_while(|| ASKING.load(Ordering::Acquire) || there());
}

fn there() -> bool {
    [OUTPUT_UID, LOOPBACK_UID]
        .iter()
        .any(|uid| tap::device_by_uid(uid).is_some())
}

fn wait_while(busy: impl Fn() -> bool) {
    let t = Instant::now();
    while busy() && t.elapsed() < APPEAR {
        thread::sleep(Duration::from_millis(20));
    }
}

/// The driver's two devices, there until this is dropped or the app is gone.
pub struct Devices {
    plugin: ObjectId,
    pub output: ObjectId,
    pub loopback: ObjectId,
}

impl Devices {
    pub fn on() -> Result<Devices, String> {
        let plugin = installed().ok_or("EON EQ.driver isn't installed")?;
        if !HELD.load(Ordering::Acquire) {
            // those of an app that just died: their buffers may be gone, and the next ones are new
            wait_while(there);
        }
        tap::set_text(plugin, ACTIVE, "0")?;
        HELD.store(true, Ordering::Release);
        // from here on dropping it switches them off again
        let mut devices = Devices {
            plugin,
            output: 0,
            loopback: 0,
        };
        let t = Instant::now();
        loop {
            if let (Some(output), Some(loopback)) = (
                tap::device_by_uid(OUTPUT_UID),
                tap::device_by_uid(LOOPBACK_UID),
            ) {
                (devices.output, devices.loopback) = (output, loopback);
                return Ok(devices);
            }
            if t.elapsed() > APPEAR {
                return Err("EON EQ.driver's devices didn't appear".into());
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Asks again until it holds: macOS puts back the rate it remembers a moment after the devices appear.
    pub fn set_rate(&self, rate: u32) -> Result<(), String> {
        let t = Instant::now();
        loop {
            let off = [self.output, self.loopback].map(|d| (d, rate_of(d) != Some(rate)));
            if off.iter().all(|(_, off)| !off) {
                return Ok(());
            }
            if t.elapsed() > APPEAR {
                return Err(format!("EON EQ.driver didn't switch to {rate} Hz"));
            }
            for (device, _) in off.into_iter().filter(|(_, off)| *off) {
                set_nominal_rate(device, rate.into())?;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Players shift their picture by what the output reports.
    pub fn set_latency(&self, frames: u32) -> Result<(), String> {
        tap::set_text(self.plugin, ACTIVE, &frames.to_string())
    }

    /// The fewest frames that were left after a read, `u32::MAX` when unobserved, the underruns and the advance.
    pub fn headroom(&self) -> Option<(u32, u64, u32)> {
        headroom(self.plugin)
    }

    /// Lets the loopback read ahead, and starts the headroom and the underruns over.
    pub fn set_advance(&self, frames: u32) -> Result<(), String> {
        tap::set_text(self.plugin, ADVANCE, &frames.to_string())
    }
}

fn headroom(plugin: ObjectId) -> Option<(u32, u64, u32)> {
    parse_headroom(&tap::get_string(plugin, HEADROOM)?)
}

fn parse_headroom(text: &str) -> Option<(u32, u64, u32)> {
    let mut parts = text.split(',');
    let parsed = (
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
    );
    parts.next().is_none().then_some(parsed)
}

/// Whether a read came before its sound; not when the driver doesn't say.
fn underran(stats: Option<(u32, u64, u32)>) -> bool {
    stats.is_some_and(|(_, underruns, _)| underruns > 0)
}

impl Drop for Devices {
    fn drop(&mut self) {
        let _ = tap::set_text(self.plugin, ACTIVE, "");
    }
}

fn volume(id: ObjectId) -> Option<f32> {
    get(id, VOLUME, SCOPE_OUTPUT).ok()
}

fn mute(id: ObjectId) -> Option<u32> {
    get(id, MUTE, SCOPE_OUTPUT).ok()
}

fn level(id: ObjectId) -> Level {
    (volume(id), mute(id))
}

/// Gives an output the volume and mute in `from`, calling `before` first if they differ.
fn set_level(from: Level, to: ObjectId, before: impl FnOnce()) {
    let new_volume = from.0.zip(volume(to)).filter(|&(a, b)| !same_volume(a, b));
    let new_mute = from.1.zip(mute(to)).filter(|(a, b)| a != b);
    if new_volume.is_some() || new_mute.is_some() {
        before();
    }
    if let Some((v, _)) = new_volume {
        let _ = tap::set_in(to, VOLUME, SCOPE_OUTPUT, &v, "set the volume");
    }
    if let Some((m, _)) = new_mute {
        let _ = tap::set_in(to, MUTE, SCOPE_OUTPUT, &m, "set mute");
    }
}

fn real_to_virtual(real: ObjectId, virt: ObjectId) {
    let now = level(real);
    let old = level(virt);
    // first, because the echo may come before the calls below return
    ECHOES.lock().unwrap().write(now, old);
    set_level(now, virt, || ());
}

/// The real output plays at full when it has no control, so the virtual one must not show anything else.
fn hold_full(virt: ObjectId) {
    if NO_VOLUME.load(Ordering::Acquire) && volume(virt).is_some_and(|v| v < 1.0) {
        let _ = tap::set_in(virt, VOLUME, SCOPE_OUTPUT, &1f32, "set the volume");
    }
    if NO_MUTE.load(Ordering::Acquire) && mute(virt) == Some(1) {
        let _ = tap::set_in(virt, MUTE, SCOPE_OUTPUT, &0u32, "set mute");
    }
}

/// Whether the volume and the mute are among the changed properties, each a selector, a scope and an element.
fn notified(addresses: &[[u32; 3]]) -> (bool, bool) {
    let has = |selector| addresses.is_empty() || addresses.iter().any(|a| a[0] == selector);
    (has(VOLUME), has(MUTE))
}

unsafe extern "C" fn on_volume(
    id: ObjectId,
    count: u32,
    addresses: *const tap::PropertyAddress,
    _client: *mut c_void,
) -> i32 {
    let (virt, real) = (
        VIRTUAL.load(Ordering::Acquire),
        REAL.load(Ordering::Acquire),
    );
    if real != 0 && id == virt {
        let addresses = if addresses.is_null() {
            &[]
        } else {
            // SAFETY: CoreAudio passes `count` addresses, each three u32 in C layout
            unsafe { std::slice::from_raw_parts(addresses.cast::<[u32; 3]>(), count as usize) }
        };
        // the other control may be about to get what the real output has
        let (volume_changed, mute_changed) = notified(addresses);
        let now = (
            volume_changed.then(|| volume(virt)).flatten(),
            mute_changed.then(|| mute(virt)).flatten(),
        );
        let new = ECHOES.lock().unwrap().without_echo(now);
        set_level(new, real, || {
            ECHOES.lock().unwrap().sent = Some(Instant::now());
        });
        hold_full(virt);
    } else if real != 0 && id == real && !ECHOES.lock().unwrap().real_echoes(Instant::now()) {
        real_to_virtual(real, virt);
    }
    0
}

/// How far the advance guard got in turning the advance off and restoring the reported latency.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AdvanceGuard {
    Off,
    Active,
    RestoreLatency,
}

impl AdvanceGuard {
    fn start(advance: u32) -> Self {
        if advance > 0 { Self::Active } else { Self::Off }
    }

    fn step(
        self,
        underran: impl FnOnce() -> bool,
        clear_advance: impl FnOnce() -> Result<(), String>,
        restore_latency: impl FnOnce() -> Result<(), String>,
    ) -> Self {
        match self {
            Self::Off => Self::Off,
            Self::Active => {
                if !underran() {
                    return Self::Active;
                }
                if clear_advance().is_err() {
                    return Self::Active;
                }
                if restore_latency().is_ok() {
                    Self::Off
                } else {
                    Self::RestoreLatency
                }
            }
            Self::RestoreLatency => {
                if restore_latency().is_ok() {
                    Self::Off
                } else {
                    Self::RestoreLatency
                }
            }
        }
    }
}

/// Sends what plays to the real output through the virtual one, and keeps their volumes the same, so the volume
/// keys work and nothing gets louder when it ends.
pub struct Route {
    _listeners: Vec<ListenerGuard>,
    virt: ObjectId,
    loopback: ObjectId,
    real: ObjectId,
    rate: u32,
    /// When `sync` first found a device at another rate.
    off_since: Cell<Option<Instant>>,
    plugin: ObjectId,
    /// What the output reports without an advance.
    base_latency: u32,
    advance: Cell<AdvanceGuard>,
}

impl Route {
    /// `advance` is what the loopback reads ahead, already taken off `base_latency` in what the output reports.
    pub fn new(
        devices: &Devices,
        real: ObjectId,
        rate: u32,
        base_latency: u32,
        advance: u32,
    ) -> Result<Route, String> {
        let virt = devices.output;
        NO_VOLUME.store(volume(real).is_none(), Ordering::Release);
        NO_MUTE.store(mute(real).is_none(), Ordering::Release);
        let now = level(real);
        set_level(now, virt, || ());
        // as if it was there already: nobody listens yet, so no echo would end the wait for it
        ECHOES.lock().unwrap().write(now, now);
        hold_full(virt);
        VIRTUAL.store(virt, Ordering::Release);
        REAL.store(real, Ordering::Release);
        // macOS may have picked `virt` before that, which the UI read as an output nobody hears
        tap::DEFAULT_OUTPUT_CHANGED.store(true, Ordering::Release);
        let listeners = [virt, real]
            .into_iter()
            .flat_map(|id| [(id, VOLUME), (id, MUTE)])
            // an output without the control has nothing to follow
            .filter_map(|(id, selector)| {
                ListenerGuard::new(id, selector, SCOPE_OUTPUT, on_volume).ok()
            })
            .collect();
        let route = Route {
            _listeners: listeners,
            virt,
            loopback: devices.loopback,
            real,
            rate,
            off_since: Cell::new(None),
            plugin: devices.plugin,
            base_latency,
            advance: Cell::new(AdvanceGuard::start(advance)),
        };
        route.take_over()?;
        Ok(route)
    }

    fn take_over(&self) -> Result<(), String> {
        if tap::default_output() == Some(self.real) {
            tap::set_default_output(self.virt)?;
        }
        Ok(())
    }

    /// Gives up the advance once a read came before its sound, and retries restoring the latency it changed.
    fn guard_advance(&self) {
        let base_latency = self.base_latency;
        let next = self.advance.get().step(
            // `set_advance` started the count over, so any underrun came with the advance
            || underran(headroom(self.plugin)),
            || tap::set_text(self.plugin, ADVANCE, "0"),
            || tap::set_text(self.plugin, ACTIVE, &base_latency.to_string()),
        );
        self.advance.set(next);
    }

    /// Takes over the default output whenever it's the real one, and undoes a rate someone set on the virtual one.
    pub fn sync(&self) {
        let _ = self.take_over();
        self.guard_advance();
        let echoed = {
            let mut echoes = ECHOES.lock().unwrap();
            echoes.sent.is_some() && !echoes.real_echoes(Instant::now())
        };
        if echoed {
            // a change on the device itself that came during the echo
            real_to_virtual(self.real, self.virt);
        }
        let mut off = false;
        for device in [self.virt, self.loopback] {
            if rate_of(device).is_some_and(|r| r != self.rate) {
                off = true;
                let _ = set_nominal_rate(device, self.rate.into());
            }
        }
        let since = self.off_since.get().unwrap_or_else(Instant::now);
        self.off_since.set(off.then_some(since));
    }

    /// The two devices are silent while they run at different rates, and that didn't get fixed.
    pub fn broken(&self) -> bool {
        self.off_since.get().is_some_and(|t| t.elapsed() > APPEAR)
    }
}

impl Drop for Route {
    fn drop(&mut self) {
        if tap::default_output() == Some(self.virt) {
            let _ = tap::set_default_output(self.real);
        }
        forget();
    }
}

/// Without a `Route` no output stands for another; also for ids that went stale with coreaudiod.
pub fn forget() {
    REAL.store(0, Ordering::Release);
    VIRTUAL.store(0, Ordering::Release);
    *ECHOES.lock().unwrap() = Echoes::NONE;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The real output's `real` on its way to the virtual one at `virt`.
    fn writing(real: (f32, u32), virt: (f32, u32)) -> Echoes {
        let mut echoes = Echoes::NONE;
        echoes.write((Some(real.0), Some(real.1)), (Some(virt.0), Some(virt.1)));
        echoes
    }

    #[test]
    fn what_the_real_output_sent_does_not_go_back() {
        let mut echoes = writing((0.5, 1), (0.8, 0));
        // a device rounds
        for v in [0.5, 0.5 + SAME_VOLUME / 2.0] {
            assert_eq!(echoes.without_echo((Some(v), Some(1))), (None, None));
        }
    }

    /// Volume and mute are written one after the other, and each notifies.
    #[test]
    fn a_write_that_is_half_done_does_not_go_back() {
        let mut echoes = writing((0.5, 1), (0.8, 0));
        // an older notification, before either write
        assert_eq!(echoes.without_echo((Some(0.8), None)), (None, None));
        // the volume's, alone or read together with the old mute
        assert_eq!(echoes.without_echo((Some(0.5), None)), (None, None));
        assert_eq!(echoes.without_echo((Some(0.5), Some(0))), (None, None));
        assert_eq!(echoes.without_echo((None, Some(1))), (None, None));
        // once both arrived, the old values are someone's change
        assert_eq!(echoes.without_echo((None, Some(0))), (None, Some(0)));
        assert_eq!(echoes.without_echo((Some(0.8), None)), (Some(0.8), None));
    }

    #[test]
    fn a_write_that_changes_nothing_waits_for_no_echo() {
        let mut echoes = writing((0.5, 1), (1.0, 0));
        let now = (Some(0.5), Some(1));
        echoes.write(now, now);
        let user = (Some(1.0), Some(0));
        assert_eq!(echoes.without_echo(user), user);
    }

    /// As `Route::new` leaves it for a real output that is muted and at half.
    #[test]
    fn the_first_unmute_of_a_route_goes_through() {
        let mut echoes = writing((0.5, 1), (0.5, 1));
        assert_eq!(echoes.without_echo((Some(0.5), Some(1))), (None, None));
        assert_eq!(echoes.without_echo((None, Some(0))), (None, Some(0)));
        assert_eq!(echoes.without_echo((Some(1.0), None)), (Some(1.0), None));
    }

    #[test]
    fn a_change_on_the_virtual_output_goes_through() {
        let mut echoes = writing((0.5, 0), (0.5, 0));
        assert_eq!(
            echoes.without_echo((Some(0.5625), None)),
            (Some(0.5625), None)
        );
        // back to where it was isn't an echo any more
        assert_eq!(echoes.without_echo((Some(0.5), None)), (Some(0.5), None));
        // and the mute's own record is still there
        assert_eq!(echoes.without_echo((None, Some(0))), (None, None));
        assert_eq!(echoes.without_echo((None, Some(1))), (None, Some(1)));
    }

    #[test]
    fn what_the_virtual_output_sent_does_not_come_back_for_a_while() {
        let mut echoes = Echoes::NONE;
        let t = Instant::now();
        assert!(!echoes.real_echoes(t));
        echoes.sent = Some(t);
        assert!(echoes.real_echoes(t + ECHO));
        assert!(!echoes.real_echoes(t + ECHO + Duration::from_millis(1)));
        assert_eq!(echoes.sent, None);
    }

    #[test]
    fn a_new_route_starts_without_echoes() {
        *ECHOES.lock().unwrap() = Echoes {
            sent: Some(Instant::now()),
            ..writing((0.5, 1), (0.8, 0))
        };
        forget();
        let mut echoes = ECHOES.lock().unwrap();
        assert!(!echoes.real_echoes(Instant::now()));
        let level = (Some(0.5), Some(1));
        assert_eq!(echoes.without_echo(level), level);
    }

    #[test]
    fn headroom_needs_all_three_numbers() {
        assert_eq!(parse_headroom("204,3,132"), Some((204, 3, 132)));
        assert_eq!(parse_headroom("4294967295,0,0"), Some((u32::MAX, 0, 0)));
        for bad in ["", "on", "204,3", "204,3,132,1", "204,,132", "-1,0,0"] {
            assert_eq!(parse_headroom(bad), None, "{bad}");
        }
    }

    #[test]
    fn only_an_underrun_ends_the_advance() {
        assert!(!underran(None));
        assert!(!underran(Some((u32::MAX, 0, 132))));
        // no headroom left is still in time
        assert!(!underran(Some((0, 0, 132))));
        assert!(underran(Some((0, 1, 132))));
        // the output started again since
        assert!(underran(Some((u32::MAX, 2, 132))));
    }

    #[test]
    fn off_advance_calls_nothing() {
        let (mut checked, mut cleared, mut restored) = (0, 0, 0);
        let next = AdvanceGuard::Off.step(
            || {
                checked += 1;
                true
            },
            || {
                cleared += 1;
                Ok(())
            },
            || {
                restored += 1;
                Ok(())
            },
        );
        assert_eq!(next, AdvanceGuard::Off);
        assert_eq!((checked, cleared, restored), (0, 0, 0));
    }

    #[test]
    fn a_quiet_advance_stays_active() {
        let (mut cleared, mut restored) = (0, 0);
        let next = AdvanceGuard::Active.step(
            || false,
            || {
                cleared += 1;
                Ok(())
            },
            || {
                restored += 1;
                Ok(())
            },
        );
        assert_eq!(next, AdvanceGuard::Active);
        assert_eq!((cleared, restored), (0, 0));
    }

    #[test]
    fn a_failed_advance_clear_retries_before_restoring_latency() {
        let mut restored = 0;
        let next = AdvanceGuard::Active.step(
            || true,
            || Err("no".to_string()),
            || {
                restored += 1;
                Ok(())
            },
        );
        assert_eq!(next, AdvanceGuard::Active);
        assert_eq!(restored, 0);
    }

    #[test]
    fn a_failed_latency_restore_retries_alone() {
        let next = AdvanceGuard::Active.step(|| true, || Ok(()), || Err("no".to_string()));
        assert_eq!(next, AdvanceGuard::RestoreLatency);

        let (mut checked, mut cleared, mut restored) = (0, 0, 0);
        let still = next.step(
            || {
                checked += 1;
                true
            },
            || {
                cleared += 1;
                Ok(())
            },
            || {
                restored += 1;
                Err("no".to_string())
            },
        );
        assert_eq!(still, AdvanceGuard::RestoreLatency);
        assert_eq!((checked, cleared, restored), (0, 0, 1));

        let done = still.step(
            || {
                checked += 1;
                true
            },
            || {
                cleared += 1;
                Ok(())
            },
            || {
                restored += 1;
                Ok(())
            },
        );
        assert_eq!(done, AdvanceGuard::Off);
        assert_eq!((checked, cleared, restored), (0, 0, 2));
    }

    #[test]
    fn an_advance_turns_off_once_cleared_and_latency_restored() {
        let (mut cleared, mut restored) = (0, 0);
        let next = AdvanceGuard::Active.step(
            || true,
            || {
                cleared += 1;
                Ok(())
            },
            || {
                restored += 1;
                Ok(())
            },
        );
        assert_eq!(next, AdvanceGuard::Off);
        assert_eq!((cleared, restored), (1, 1));
        assert_eq!(AdvanceGuard::start(0), AdvanceGuard::Off);
        assert_eq!(AdvanceGuard::start(132), AdvanceGuard::Active);
    }

    #[test]
    fn only_what_notified_is_looked_at() {
        let at = |selector| [selector, SCOPE_OUTPUT, 0];
        assert_eq!(notified(&[at(VOLUME)]), (true, false));
        assert_eq!(notified(&[at(MUTE)]), (false, true));
        assert_eq!(notified(&[at(MUTE), at(VOLUME)]), (true, true));
        assert_eq!(notified(&[]), (true, true));
    }
}
