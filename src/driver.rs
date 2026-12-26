//! The app's side of EON EQ.driver: a virtual output that macOS plays into and a hidden input that plays the
//! same samples back. It replaces the process tap, which costs about 50 ms on macOS 15.

use crate::audio::{SCOPE_OUTPUT, find_output, rate_of};
use crate::tap::{
    self, IoProcGuard, ListenerGuard, ObjectId, TccStatus, fourcc, get, set_nominal_rate,
};
use std::cell::Cell;
use std::ffi::c_void;
use std::path::PathBuf;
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
pub const LATENCY: u32 = fourcc(b"ltnc");
/// How long a requested latency may take to show up before it's asked for again.
const LATENCY_RETRY: Duration = Duration::from_millis(500);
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

/// The real outputs we muted ourselves because the app is muted and no route is open to do it. A mute outlives the
/// app, so the names are in a file until it's taken back: a crash or an output that was unplugged can't leave one.
#[derive(Default)]
pub struct GapMutes {
    file: PathBuf,
    names: Vec<String>,
}

impl GapMutes {
    pub fn load(file: PathBuf) -> GapMutes {
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        GapMutes {
            file,
            names: text.lines().map(String::from).collect(),
        }
    }

    fn save(&self) -> std::io::Result<()> {
        std::fs::write(&self.file, self.names.join("\n"))
    }

    /// Mutes `output`, unless it has no mute control or someone else muted it, which must then stay.
    pub fn hold(&mut self, output: &str) {
        if self.names.iter().any(|n| n == output) {
            return;
        }
        let Some(id) = find_output(output).ok().flatten() else {
            return;
        };
        if mute(id) != Some(0) {
            return;
        }
        self.names.push(output.into());
        // no mute that couldn't be taken back after a crash
        let held =
            self.save().is_ok() && tap::set_in(id, MUTE, SCOPE_OUTPUT, &1u32, "set mute").is_ok();
        if !held {
            self.names.pop();
            let _ = self.save();
        }
    }

    /// Takes back every mute but that of `keep`. False when one can't be yet: it stays
    /// listed for the next call.
    pub fn release(&mut self, keep: Option<&str>) -> bool {
        let before = self.names.len();
        self.names
            .retain(|n| Some(n.as_str()) == keep || !unmute(n));
        if self.names.len() != before {
            let _ = self.save();
        }
        self.names.iter().all(|n| Some(n.as_str()) == keep)
    }
}

/// Whether `output` is there and not muted any more.
fn unmute(output: &str) -> bool {
    let Ok(Some(id)) = find_output(output) else {
        return false;
    };
    let mirrored = REAL.load(Ordering::Acquire) == id;
    if mirrored && mute(VIRTUAL.load(Ordering::Acquire)) == Some(0) && mute(id) == Some(1) {
        // our mute is still on its way to the virtual output, and would come back as someone's change
        return false;
    }
    tap::set_in(id, MUTE, SCOPE_OUTPUT, &0u32, "set mute").is_ok()
}

fn level(id: ObjectId) -> Level {
    (volume(id), mute(id))
}

/// Gives an output the volume and mute in `from`, calling `before` first if they differ.
fn set_level(from: Level, to: ObjectId, before: impl FnOnce()) -> Result<(), String> {
    let new_volume = from.0.zip(volume(to)).filter(|&(a, b)| !same_volume(a, b));
    let new_mute = from.1.zip(mute(to)).filter(|(a, b)| a != b);
    if new_volume.is_some() || new_mute.is_some() {
        before();
    }
    if let Some((v, _)) = new_volume {
        tap::set_in(to, VOLUME, SCOPE_OUTPUT, &v, "set the volume")?;
    }
    if let Some((m, _)) = new_mute {
        tap::set_in(to, MUTE, SCOPE_OUTPUT, &m, "set mute")?;
    }
    Ok(())
}

fn real_to_virtual(real: ObjectId, virt: ObjectId) -> Result<(), String> {
    let now = level(real);
    let old = level(virt);
    // first, because the echo may come before the calls below return
    ECHOES.lock().unwrap().write(now, old);
    set_level(now, virt, || ())
}

/// The real output plays at full when it has no control, so the virtual one must not show anything else.
fn hold_full(virt: ObjectId) -> Result<(), String> {
    if NO_VOLUME.load(Ordering::Acquire) && volume(virt).is_some_and(|v| v < 1.0) {
        tap::set_in(virt, VOLUME, SCOPE_OUTPUT, &1f32, "set the volume")?;
    }
    if NO_MUTE.load(Ordering::Acquire) && mute(virt) == Some(1) {
        tap::set_in(virt, MUTE, SCOPE_OUTPUT, &0u32, "set mute")?;
    }
    Ok(())
}

/// Whether the real and virtual outputs disagree on volume or mute.
fn levels_differ(real: Level, virt: Level) -> bool {
    real.0.zip(virt.0).is_some_and(|(a, b)| !same_volume(a, b))
        || real.1.zip(virt.1).is_some_and(|(a, b)| a != b)
}

fn report(err: Result<(), String>) {
    if let Err(e) = err {
        eprintln!("EON EQ driver volume: {e}");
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
        report(set_level(new, real, || {
            ECHOES.lock().unwrap().sent = Some(Instant::now());
        }));
        report(hold_full(virt));
    } else if real != 0 && id == real && !ECHOES.lock().unwrap().real_echoes(Instant::now()) {
        report(real_to_virtual(real, virt));
    }
    0
}

/// Whether the device's rate differs from `target`; None (gone or unreadable) counts as off too.
fn rate_off(rate: Option<u32>, target: u32) -> bool {
    rate != Some(target)
}

/// The next `off_since`: set when `off` first turns true, kept while it stays true, cleared once fixed.
fn off_since_next(since: Option<Instant>, off: bool, now: Instant) -> Option<Instant> {
    off.then(|| since.unwrap_or(now))
}

/// Turns the advance off after an underrun, and asks for the latency to report until the output has it: the audio
/// server may drop a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AdvanceGuard {
    /// What the output reports without an advance.
    base_latency: u32,
    /// How far ahead the loopback reads, 0 once it was turned off.
    advance: u32,
    /// The output may not report `target` yet.
    pending: bool,
    /// The last request that went through, and when.
    sent: Option<(u32, Instant)>,
}

impl AdvanceGuard {
    #[cfg(test)]
    fn new(base_latency: u32, advance: u32) -> Self {
        Self::new_pending(base_latency, advance, false)
    }

    fn new_pending(base_latency: u32, advance: u32, pending: bool) -> Self {
        AdvanceGuard {
            base_latency,
            advance,
            pending,
            sent: None,
        }
    }

    fn target(&self) -> u32 {
        self.base_latency.saturating_sub(self.advance)
    }

    fn set_base_latency(&mut self, frames: u32) {
        self.pending |= self.base_latency != frames;
        self.base_latency = frames;
    }

    fn step(
        &mut self,
        now: Instant,
        underran: impl FnOnce() -> bool,
        clear_advance: impl FnOnce() -> Result<(), String>,
        reported: impl FnOnce() -> Option<u32>,
        request: impl FnOnce(u32) -> Result<(), String>,
    ) {
        if self.advance > 0 && underran() && clear_advance().is_ok() {
            self.advance = 0;
            self.pending = true;
        }
        if !self.pending {
            return;
        }
        let target = self.target();
        // the request that may still be on its way
        let settling = self
            .sent
            .filter(|&(_, at)| now.duration_since(at) < LATENCY_RETRY)
            .map(|(frames, _)| frames);
        if reported() == Some(target) {
            // one for another latency could still replace it
            self.pending = settling.is_some_and(|frames| frames != target);
        } else if settling != Some(target) && request(target).is_ok() {
            self.sent = Some((target, now));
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
    advance: Cell<AdvanceGuard>,
}

impl Route {
    /// `advance` is what the loopback reads ahead, already taken off `base_latency` in what the output reports.
    /// `latency_pending` asks the retry loop to reconcile a failed initial latency write or readback.
    pub fn new(
        devices: &Devices,
        real: ObjectId,
        rate: u32,
        base_latency: u32,
        advance: u32,
        latency_pending: bool,
    ) -> Result<Route, String> {
        let virt = devices.output;
        NO_VOLUME.store(volume(real).is_none(), Ordering::Release);
        NO_MUTE.store(mute(real).is_none(), Ordering::Release);
        let now = level(real);
        set_level(now, virt, || ())?;
        // as if it was there already: nobody listens yet, so no echo would end the wait for it
        ECHOES.lock().unwrap().write(now, now);
        hold_full(virt)?;
        VIRTUAL.store(virt, Ordering::Release);
        REAL.store(real, Ordering::Release);
        // macOS may have picked `virt` before that, which the UI read as an output nobody hears
        tap::DEFAULT_OUTPUT_CHANGED.store(true, Ordering::Release);
        let mut listeners = Vec::new();
        for (id, selector, needed) in [
            (virt, VOLUME, true),
            (virt, MUTE, true),
            (real, VOLUME, !NO_VOLUME.load(Ordering::Acquire)),
            (real, MUTE, !NO_MUTE.load(Ordering::Acquire)),
        ] {
            if needed {
                match ListenerGuard::new(id, selector, SCOPE_OUTPUT, on_volume) {
                    Ok(guard) => listeners.push(guard),
                    Err(e) => {
                        forget();
                        return Err(e);
                    }
                }
            }
        }
        let route = Route {
            _listeners: listeners,
            virt,
            loopback: devices.loopback,
            real,
            rate,
            off_since: Cell::new(None),
            plugin: devices.plugin,
            advance: Cell::new(AdvanceGuard::new_pending(
                base_latency,
                advance,
                latency_pending,
            )),
        };
        if let Err(e) = route.take_over() {
            forget();
            return Err(e);
        }
        Ok(route)
    }

    fn take_over(&self) -> Result<(), String> {
        if tap::default_output() == Some(self.real) {
            tap::set_default_output(self.virt)?;
        }
        Ok(())
    }

    /// Gives up the advance once a read came before its sound, and sees to it that the output reports its latency.
    fn guard_advance(&self) {
        let mut guard = self.advance.get();
        guard.step(
            Instant::now(),
            // `set_advance` started the count over, so any underrun came with the advance
            || underran(headroom(self.plugin)),
            || tap::set_text(self.plugin, ADVANCE, "0"),
            || self.reported_latency(),
            |frames| tap::set_text(self.plugin, ACTIVE, &frames.to_string()),
        );
        self.advance.set(guard);
    }

    /// Changes what the output reports without an advance; `sync` asks again until it does. Returns what
    /// `reported_latency` will then be.
    pub fn set_base_latency(&self, frames: u32) -> u32 {
        let mut guard = self.advance.get();
        guard.set_base_latency(frames);
        self.advance.set(guard);
        self.guard_advance();
        self.latency()
    }

    /// Frames from playing into the virtual output to the speaker, as the output reports them once it settled.
    pub fn latency(&self) -> u32 {
        self.advance.get().target()
    }

    pub fn reported_latency(&self) -> Option<u32> {
        get(self.virt, LATENCY, SCOPE_OUTPUT).ok()
    }

    /// Takes over the default output whenever it's the real one, undoes a rate someone set on the virtual
    /// one, and reconciles the virtual output's volume and mute with the real one.
    pub fn sync(&self) {
        let _ = self.take_over();
        self.guard_advance();
        let now = Instant::now();
        let (recent_echo, echoed) = {
            let mut echoes = ECHOES.lock().unwrap();
            let recent = echoes.sent.is_some_and(|t| now.duration_since(t) <= ECHO);
            let expired = echoes.sent.is_some() && !echoes.real_echoes(now);
            (recent, expired)
        };
        if echoed {
            // a change on the device itself that came during the echo
            report(real_to_virtual(self.real, self.virt));
        } else if !recent_echo && levels_differ(level(self.real), level(self.virt)) {
            // a missed notification or a write that failed earlier
            report(real_to_virtual(self.real, self.virt));
        }
        report(hold_full(self.virt));
        let mut off = false;
        for device in [self.virt, self.loopback] {
            let rate = rate_of(device);
            if rate_off(rate, self.rate) {
                off = true;
                if rate.is_some() {
                    let _ = set_nominal_rate(device, self.rate.into());
                }
            }
        }
        self.off_since
            .set(off_since_next(self.off_since.get(), off, now));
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

    fn gap_file(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("eon-eq-{name}-{}", std::process::id()))
    }

    #[test]
    fn a_mute_of_an_unplugged_output_is_not_forgotten() {
        let file = gap_file("unplugged");
        std::fs::write(&file, "No such output").unwrap();
        let mut gap = GapMutes::load(file.clone());
        gap.hold("Another missing output");
        gap.release(None);
        assert_eq!(gap.names, ["No such output"]);
        assert_eq!(GapMutes::load(file.clone()).names, gap.names);
        std::fs::remove_file(file).unwrap();
        assert!(GapMutes::load(gap_file("none")).names.is_empty());
    }

    /// Mutes the macOS output for a moment; quit EON EQ first.
    #[test]
    #[ignore]
    fn a_gap_mute_is_taken_back_even_after_a_crash() {
        let id = real_output(tap::default_output().unwrap());
        let name = tap::get_string(id, tap::OBJECT_NAME).unwrap();
        assert_eq!(mute(id), Some(0), "{name} is muted or has no mute control");
        let file = gap_file("crash");
        let mut gap = GapMutes::load(file.clone());
        gap.hold(&name);
        gap.release(Some(&name));
        assert_eq!(mute(id), Some(1));
        // someone else's mute stays
        let mut other = GapMutes::load(gap_file("other"));
        other.hold(&name);
        assert!(other.names.is_empty());
        // the next launch
        let mut next = GapMutes::load(file.clone());
        next.release(None);
        assert_eq!((mute(id), next.names.len()), (Some(0), 0));
        std::fs::remove_file(file).unwrap();
    }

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

    /// One `step` of a guard, with what the output reports and whether calls go through. Returns what it called.
    fn step(
        guard: &mut AdvanceGuard,
        now: Instant,
        underran: bool,
        reported: u32,
        works: bool,
    ) -> Vec<String> {
        let calls = std::cell::RefCell::new(Vec::new());
        let call = |name: String| {
            calls.borrow_mut().push(name);
            if works { Ok(()) } else { Err("no".into()) }
        };
        guard.step(
            now,
            || underran,
            || call("clear".into()),
            || Some(reported),
            |frames| call(format!("request {frames}")),
        );
        calls.into_inner()
    }

    const NONE: [&str; 0] = [];

    #[test]
    fn a_guard_with_nothing_to_do_calls_nothing() {
        let now = Instant::now();
        let mut off = AdvanceGuard::new(500, 0);
        off.step(
            now,
            || panic!("no advance to check"),
            || panic!("no advance to clear"),
            || panic!("nothing pending"),
            |_| panic!("nothing pending"),
        );
        assert_eq!(off, AdvanceGuard::new(500, 0));
        let mut quiet = AdvanceGuard::new(500, 132);
        assert_eq!(step(&mut quiet, now, false, 0, true), NONE);
        assert_eq!(quiet, AdvanceGuard::new(500, 132));
    }

    #[test]
    fn a_failed_advance_clear_retries_before_restoring_latency() {
        let now = Instant::now();
        let mut guard = AdvanceGuard::new(500, 132);
        for _ in 0..2 {
            assert_eq!(step(&mut guard, now, true, 368, false), ["clear"]);
            assert_eq!(guard, AdvanceGuard::new(500, 132));
        }
        assert_eq!(
            step(&mut guard, now, true, 368, true),
            ["clear", "request 500"]
        );
    }

    #[test]
    fn a_latency_is_pending_until_the_output_reports_it() {
        let t = Instant::now();
        let mut guard = AdvanceGuard::new(500, 132);
        assert_eq!(
            step(&mut guard, t, true, 368, true),
            ["clear", "request 500"]
        );
        // accepted, but not there yet
        let just_before = t + LATENCY_RETRY - Duration::from_millis(1);
        assert_eq!(step(&mut guard, just_before, true, 368, true), NONE);
        assert!(guard.pending);
        // the audio server dropped it
        let later = t + LATENCY_RETRY;
        assert_eq!(step(&mut guard, later, true, 368, true), ["request 500"]);
        assert_eq!(step(&mut guard, later, true, 368, true), NONE);
        assert!(guard.pending);
        assert_eq!(step(&mut guard, later, true, 500, true), NONE);
        assert!(!guard.pending);
    }

    #[test]
    fn a_failed_latency_request_retries_at_once() {
        let t = Instant::now();
        let mut guard = AdvanceGuard::new(500, 0);
        guard.set_base_latency(524);
        for works in [false, false, true] {
            assert_eq!(step(&mut guard, t, false, 500, works), ["request 524"]);
            assert!(guard.pending);
        }
        // also after one that went through but was dropped
        let later = t + LATENCY_RETRY;
        for works in [false, true] {
            assert_eq!(step(&mut guard, later, false, 500, works), ["request 524"]);
        }
        assert_eq!(step(&mut guard, later, false, 500, true), NONE);
    }

    #[test]
    fn a_new_base_latency_keeps_the_advance() {
        let t = Instant::now();
        // with an advance, which goes on being watched
        let mut guard = AdvanceGuard::new(500, 132);
        guard.set_base_latency(500);
        assert!(!guard.pending);
        guard.set_base_latency(524);
        assert_eq!(step(&mut guard, t, false, 368, true), ["request 392"]);
        // an underrun before that one arrived
        assert_eq!(
            step(&mut guard, t, true, 368, true),
            ["clear", "request 524"]
        );
        // while that is being restored
        guard.set_base_latency(500);
        assert_eq!(step(&mut guard, t, true, 368, true), ["request 500"]);
        assert_eq!(step(&mut guard, t, true, 500, true), NONE);
        assert!(!guard.pending);
        // and without one
        guard.set_base_latency(524);
        assert_eq!(step(&mut guard, t, true, 500, true), ["request 524"]);
        assert_eq!(step(&mut guard, t, true, 524, true), NONE);
        assert!(!guard.pending);
    }

    #[test]
    fn a_latency_taken_back_waits_for_the_request_on_its_way() {
        let t = Instant::now();
        let mut guard = AdvanceGuard::new(500, 0);
        guard.set_base_latency(524);
        assert_eq!(step(&mut guard, t, false, 500, true), ["request 524"]);
        guard.set_base_latency(500);
        assert_eq!(step(&mut guard, t, false, 500, true), NONE);
        assert!(guard.pending);
        // it arrives
        let mut arrived = guard;
        assert_eq!(step(&mut arrived, t, false, 524, true), ["request 500"]);
        // or never does
        step(&mut guard, t + LATENCY_RETRY, false, 500, true);
        assert!(!guard.pending);
    }

    #[test]
    fn only_what_notified_is_looked_at() {
        let at = |selector| [selector, SCOPE_OUTPUT, 0];
        assert_eq!(notified(&[at(VOLUME)]), (true, false));
        assert_eq!(notified(&[at(MUTE)]), (false, true));
        assert_eq!(notified(&[at(MUTE), at(VOLUME)]), (true, true));
        assert_eq!(notified(&[]), (true, true));
    }

    #[test]
    fn a_failed_initial_latency_write_or_readback_is_reconciled() {
        let t = Instant::now();
        let mut guard = AdvanceGuard::new_pending(500, 132, true);
        assert_eq!(step(&mut guard, t, false, 500, true), ["request 368"]);
        assert!(guard.pending);
        assert_eq!(step(&mut guard, t, false, 368, true), NONE);
        assert!(!guard.pending);
        // a failed request stays pending and retries at once
        let mut guard = AdvanceGuard::new_pending(500, 0, true);
        for works in [false, false, true] {
            assert_eq!(step(&mut guard, t, false, 999, works), ["request 500"]);
            assert!(guard.pending);
        }
        assert_eq!(step(&mut guard, t, false, 500, true), NONE);
        assert!(!guard.pending);
    }

    #[test]
    fn a_missing_driver_device_counts_as_off_and_keeps_the_grace_timer() {
        assert!(!rate_off(Some(48000), 48000));
        assert!(rate_off(Some(44100), 48000));
        assert!(rate_off(None, 48000));
        let t = Instant::now();
        let since = off_since_next(None, rate_off(None, 48000), t);
        assert_eq!(since, Some(t));
        let later = t + Duration::from_secs(1);
        assert_eq!(off_since_next(since, rate_off(None, 48000), later), Some(t));
        assert_eq!(
            off_since_next(since, rate_off(Some(48000), 48000), later),
            None
        );
        assert!(levels_differ(
            (Some(0.5), Some(0)),
            (Some(0.5 + SAME_VOLUME * 2.0), Some(0))
        ));
        assert!(!levels_differ((Some(0.5), Some(1)), (Some(0.5), Some(1))));
    }
}
