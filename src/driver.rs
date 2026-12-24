//! The app's side of CamillaTap.driver: a virtual output that macOS plays into and a hidden input that plays the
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

/// The app's old name, which the installed driver gives its output.
pub const OUTPUT_NAME: &str = "CamillaTap";
/// `Status::low_latency` while the engine plays through the driver.
pub const PLAYING: &str = "Playing through CamillaTap.driver";
pub const LOOPBACK_UID: &str = "dev.local.camillatap.loopback";
const OUTPUT_UID: &str = "dev.local.camillatap.out";
const BUNDLE_ID: &str = "dev.local.camillatap.driver";
/// What its devices run at.
pub const RATES: [u32; 6] = [44_100, 48_000, 88_200, 96_000, 176_400, 192_000];
/// The driver's own property: the latency in frames to report, or empty to remove the devices.
// 0.1.1 called it 'eqon': that driver could hang the audio server, so it must not be found
const ACTIVE: u32 = fourcc(b"lend");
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
/// When the virtual output's volume last went to the real one.
static VOLUME_SENT: Mutex<Option<Instant>> = Mutex::new(None);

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
        let plugin = installed().ok_or("CamillaTap.driver isn't installed")?;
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
                return Err("CamillaTap.driver's devices didn't appear".into());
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
                return Err(format!("CamillaTap.driver didn't switch to {rate} Hz"));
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

/// Copies volume and mute from one of the two outputs to the other, calling `before` first if they differ.
fn copy_volume(from: ObjectId, to: ObjectId, before: impl FnOnce()) {
    let new_volume = volume(from)
        .zip(volume(to))
        .filter(|(a, b)| (a - b).abs() > SAME_VOLUME);
    let new_mute = mute(from).zip(mute(to)).filter(|(a, b)| a != b);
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

/// The real output plays at full when it has no control, so the virtual one must not show anything else.
fn hold_full(virt: ObjectId) {
    if NO_VOLUME.load(Ordering::Acquire) && volume(virt).is_some_and(|v| v < 1.0) {
        let _ = tap::set_in(virt, VOLUME, SCOPE_OUTPUT, &1f32, "set the volume");
    }
    if NO_MUTE.load(Ordering::Acquire) && mute(virt) == Some(1) {
        let _ = tap::set_in(virt, MUTE, SCOPE_OUTPUT, &0u32, "set mute");
    }
}

unsafe extern "C" fn on_volume(
    id: ObjectId,
    _count: u32,
    _addresses: *const tap::PropertyAddress,
    _client: *mut c_void,
) -> i32 {
    let (virt, real) = (
        VIRTUAL.load(Ordering::Acquire),
        REAL.load(Ordering::Acquire),
    );
    if real != 0 && id == virt {
        copy_volume(virt, real, || {
            *VOLUME_SENT.lock().unwrap() = Some(Instant::now());
        });
        hold_full(virt);
    } else if real != 0 && id == real && VOLUME_SENT.lock().unwrap().is_none() {
        copy_volume(real, virt, || ());
    }
    0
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
}

impl Route {
    pub fn new(devices: &Devices, real: ObjectId, rate: u32) -> Result<Route, String> {
        let virt = devices.output;
        NO_VOLUME.store(volume(real).is_none(), Ordering::Release);
        NO_MUTE.store(mute(real).is_none(), Ordering::Release);
        copy_volume(real, virt, || ());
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

    /// Takes over the default output whenever it's the real one, and undoes a rate someone set on the virtual one.
    pub fn sync(&self) {
        let _ = self.take_over();
        let echoed = {
            let mut sent = VOLUME_SENT.lock().unwrap();
            let over = sent.is_some_and(|t| t.elapsed() > ECHO);
            if over {
                *sent = None;
            }
            over
        };
        if echoed {
            // a change on the device itself that came during the echo
            copy_volume(self.real, self.virt, || ());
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
}
