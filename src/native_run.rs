//! The engine's control thread.

use crate::audio;
use crate::driver;
use crate::dsp::Params;
use crate::engine::{
    CALL_APP_SCAN, Cmd, FAST_POLL_MS, NativeConfig, SILENT_AFTER, Status, TCC_REQUIRED, WakeUi,
    call_apps, drop_stale_applies, filter_playback_devices, poll_sleep,
};
use crate::eq::auto_preamp;
use crate::native::{ASLEEP, Health, MONO, Meters, NativeIo, VOICE_ISOLATION};
use crate::spectrum::Ring;
use crate::tap::{self, ObjectId, TccStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const RETRY: Duration = Duration::from_secs(2);
/// The longest wait between tries of an output that keeps failing. The sound plays without EQ meanwhile.
const RETRY_MAX: Duration = Duration::from_secs(60);
/// An engine that ran this long wasn't failing right away.
const PROVEN: Duration = Duration::from_secs(10);
/// How long the tap stays after a call app stopped recording, so a mic mute doesn't switch back and forth.
const CALL_RETURN_DELAY: Duration = Duration::from_secs(6);
/// The first and the longest wait before the driver gets another chance after it failed.
const LOW_LATENCY_RETRY: Duration = Duration::from_secs(60);
const LOW_LATENCY_RETRY_MAX: Duration = Duration::from_secs(3600);
/// A driver that ran this long before it failed starts over with the first wait.
const DRIVER_PROVEN: Duration = Duration::from_secs(600);
/// The mute fade, so stopping and moving to another device don't click.
const FADE: Duration = Duration::from_millis(420);

/// The devices close after nothing played for this long: while they run, macOS doesn't go to sleep by itself.
const REST_AFTER: Duration = Duration::from_secs(300);
/// How often a resting engine looks for an app that plays again.
const REST_POLL: Duration = Duration::from_millis(250);

/// What the UI's `Engine` and the control thread both hold.
#[derive(Clone)]
pub struct Shared {
    pub status: Arc<Mutex<Status>>,
    pub stop: Arc<AtomicBool>,
    /// Levels at ~30 Hz while the window shows active audio; ~1 Hz while hidden/stopped.
    pub fast_poll: Arc<AtomicBool>,
    pub analyze: Arc<AtomicBool>,
    /// The tapped audio for the spectrum analyzer, filled while `analyze` is set and the engine runs.
    pub spectrum: Arc<Ring>,
    /// Wakes the UI when engine state or audio activity changes while the UI is sleeping.
    pub wake_ui: WakeUi,
    pub gap_mutes: Arc<Mutex<driver::GapMutes>>,
}

impl Shared {
    pub fn new() -> Shared {
        Shared {
            status: Default::default(),
            stop: Default::default(),
            fast_poll: Default::default(),
            analyze: Default::default(),
            spectrum: Arc::new(Ring::new()),
            wake_ui: Default::default(),
            gap_mutes: Default::default(),
        }
    }
}

struct Live {
    io: NativeIo,
    /// The output's real rate, which the coefficients are made for.
    rate: u32,
    /// The requested buffer size used to open this route.
    buffer: u32,
    call_apps: Vec<ObjectId>,
}

/// A route replacement deferred while muted, applied as soon as the app unmutes.
#[derive(Clone, Debug, PartialEq)]
struct DeferredApply {
    config: NativeConfig,
    rate: u32,
    force_rate: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum UnmutePlan {
    Route(DeferredApply),
    SyncSource,
    Unmute,
}

/// Whether replacing `old` with `new` has to wait until the app is unmuted, so closing the route never leaks direct
/// playback in the gap. `health` is the live route's. One that is broken, or plays to another output than the
/// wanted one, mutes nothing worth keeping: waiting would leave the new output unmuted.
fn apply_deferred(
    mute: bool,
    health: Option<Health>,
    old: Option<&NativeConfig>,
    new: &NativeConfig,
) -> bool {
    mute && health == Some(Health::Running) && old.is_some_and(|old| old.output == new.output)
}

struct Runner {
    sh: Shared,
    mute: bool,
    /// When `mute` was last switched on.
    muted_at: Instant,
    exclude_call_apps: bool,
    /// What should be playing; None after Stop.
    wanted: Option<NativeConfig>,
    live: Option<Live>,
    last_try: Instant,
    /// The rate last opened with, which can be one we followed instead of the wanted one.
    rate: u32,
    /// `rate` was picked but hasn't played yet, so a retry sets it instead of following the device.
    force_rate: bool,
    retry: Duration,
    /// Clips counted before the last reset.
    clipped_base: u64,
    /// When the driver may be tried next, and the wait after its next failure.
    driver_after: Instant,
    driver_retry: Duration,
    /// The last try through the driver ended with `ASLEEP`.
    asleep_before: bool,
    /// Both sources need the input hidden by Voice Isolation.
    waiting_for_standard: bool,
    /// When a call app was last seen recording; None once the call is over.
    last_call_active: Option<Instant>,
    /// When a DAW was last seen running audio IO; None once idle.
    last_daw_active: Option<Instant>,
    last_call_scan: Instant,
    /// A route replacement requested while muted, waiting to be applied on unmute.
    pending_apply: Option<DeferredApply>,
    /// A source change (driver/tap) requested while muted, applied on unmute.
    source_pending: bool,
    /// When to try again to take back a mute of an output.
    gap_retry: Instant,
    /// The route is closed because nothing plays.
    resting: bool,
    /// When another app was last seen playing, and when that was last looked up.
    last_playing: Instant,
    last_play_scan: Instant,
}

const AUDIBLE_DBFS: f32 = -60.0;

fn dbfs(v: f32) -> f32 {
    20.0 * v.max(1e-10).log10()
}

/// Whether `new` needs other devices or buffers than `old`, which runs at `rate` with `live_buffer`; anything else
/// only changes parameters.
fn needs_restart(
    old: &NativeConfig,
    new: &NativeConfig,
    rate: u32,
    live_buffer: u32,
    next_buffer: u32,
) -> bool {
    (&old.output, old.low_latency) != (&new.output, new.low_latency)
        || live_buffer != next_buffer
        || (new.rate != old.rate && new.rate != rate)
}

/// The rate to keep when `new` replaces `live`, the config that plays now and its real rate, which may be one we
/// followed. None when the output or the wanted rate changes, so `new.rate` counts.
fn kept_rate(live: Option<(&NativeConfig, u32)>, new: &NativeConfig) -> Option<u32> {
    live.filter(|(old, _)| (&old.output, old.rate) == (&new.output, new.rate))
        .map(|(_, rate)| rate)
}

/// The next `last_call_active`, `last` being the one so far; `active` is None when the process list can't be read.
fn call_active_update(
    last: Option<Instant>,
    exclude: bool,
    active: Option<bool>,
    now: Instant,
) -> Option<Instant> {
    match active {
        _ if !exclude => None,
        Some(true) => Some(now),
        Some(false) => last.filter(|&t| now.duration_since(t) < CALL_RETURN_DELAY),
        None => last,
    }
}

/// The rate for another try: the one the device has now, which may have changed while nothing played, unless
/// `force_rate` asks for the `remembered` one.
fn retry_rate(force_rate: bool, remembered: u32, device_rate: Option<u32>) -> u32 {
    match device_rate {
        Some(rate) if !force_rate => rate,
        _ => remembered,
    }
}

impl Runner {
    fn new(sh: Shared, mute: bool, exclude_call_apps: bool) -> Runner {
        Runner {
            sh,
            mute,
            muted_at: Instant::now(),
            exclude_call_apps,
            wanted: None,
            live: None,
            last_try: Instant::now(),
            rate: 0,
            force_rate: false,
            retry: RETRY,
            clipped_base: 0,
            driver_after: Instant::now(),
            driver_retry: LOW_LATENCY_RETRY,
            asleep_before: false,
            waiting_for_standard: false,
            last_call_active: None,
            last_daw_active: None,
            last_call_scan: Instant::now(),
            pending_apply: None,
            source_pending: false,
            gap_retry: Instant::now(),
            resting: false,
            last_playing: Instant::now(),
            last_play_scan: Instant::now(),
        }
    }

    fn params(&self, c: &NativeConfig, rate: u32) -> Params {
        let fs = f64::from(rate);
        let preamp = if c.auto_preamp && !c.bands.is_empty() {
            auto_preamp(&c.bands, fs)
        } else {
            c.preamp
        };
        // bypass drops the bands but keeps their preamp, so the level still matches
        let bands = if c.bypass { &[][..] } else { &c.bands };
        Params::new(bands, preamp, self.mute, fs)
    }

    fn push_params(&self) {
        if let (Some(c), Some(l)) = (&self.wanted, &self.live) {
            l.io.set_params(&self.params(c, l.rate));
        }
    }

    /// Returns once the live engine is silent, which it may already be. It stays open and `wanted`'s next parameters
    /// fade it in again.
    fn fade_out(&self) {
        let (Some(c), Some(l)) = (&self.wanted, &self.live) else {
            return;
        };
        if !self.mute {
            l.io.set_params(&Params {
                mute: true,
                ..self.params(c, l.rate)
            });
        }
        // the callback only sees it at its next buffer, and that one still has to play
        let buffers = 2 * u64::from(l.io.buffer()) * 1000 / u64::from(l.rate.max(1));
        let fade = FADE + Duration::from_millis(buffers);
        thread::sleep(fade_left(fade, self.mute.then(|| self.muted_at.elapsed())));
    }

    /// Fades out and lets the tapped apps play straight to the output again.
    fn close(&mut self) {
        let restarted = tap::COREAUDIO_RESTARTED.load(Ordering::SeqCst);
        let fades = self
            .live
            .as_ref()
            .is_some_and(|l| fades_on_close(restarted, l.io.health()));
        if fades && !self.mute {
            self.fade_out();
        }
        if let Some(l) = self.live.take() {
            if restarted {
                l.io.forget();
            } else {
                drop(l.io);
            }
        }
        self.sh.status.lock().unwrap().low_latency = "";
    }

    /// Before a route that will be replaced closes while muted, or the apps would be heard in between.
    fn hold_mute(&self, output: &str) {
        if self.mute {
            self.sh.gap_mutes.lock().unwrap().hold(output);
        }
    }

    /// Mutes the wanted output itself while the app is muted without a route, and takes back what isn't needed.
    fn sync_gap_mute(&mut self) {
        let wanted = self.wanted.as_ref().filter(|_| self.live.is_none());
        let keep = wanted.filter(|_| self.mute).map(|c| c.output.as_str());
        if let Some(output) = keep {
            self.hold_mute(output);
        }
        // an unplugged output can stay listed for days: don't look for it 30 times a second
        if Instant::now() >= self.gap_retry && !self.sh.gap_mutes.lock().unwrap().release(keep) {
            self.gap_retry = Instant::now() + Duration::from_secs(1);
        }
    }

    /// Closes the route once nothing has played for a while; `recover` opens it again. Not while muted: the next
    /// sound would be heard until then.
    fn rest_when_idle(&mut self) {
        self.last_play_scan = Instant::now();
        if keeps_awake(self.mute, tap::others_playing) {
            self.last_playing = Instant::now();
        } else if rest_due(self.last_playing.elapsed()) {
            self.close();
            self.retry = RETRY;
            self.resting = true;
        }
    }

    /// Whether `c` can play through the driver at `rate` now; says why not in the status.
    fn driver_ready(&self, c: &NativeConfig, rate: u32) -> bool {
        let (ready, note) = if !c.low_latency {
            (false, "")
        } else if driver::installed().is_none() {
            (
                false,
                "Not installed: see Low latency in the README. Using the tap.",
            )
        } else if !driver::RATES.contains(&rate) {
            (false, "The driver has no such sample rate. Using the tap.")
        } else if !driver::permitted() {
            (false, "Needs the Microphone permission. Using the tap.")
        } else if Instant::now() < self.driver_after {
            (
                false,
                "The driver failed; trying again later. Using the tap.",
            )
        } else if self.last_call_active.is_some() && tap::tcc_preflight() == TccStatus::Granted {
            (false, "In a call; using the tap to exclude call apps.")
        } else {
            (true, driver::PLAYING)
        };
        self.sh.status.lock().unwrap().low_latency = note;
        ready
    }

    fn driver_failed(&mut self) {
        let ran = match &self.live {
            Some(_) => self.last_try.elapsed(),
            None => Duration::ZERO,
        };
        let wait = driver_wait(self.driver_retry, ran);
        self.driver_after = Instant::now() + wait;
        self.driver_retry = (wait * 4).min(LOW_LATENCY_RETRY_MAX);
    }

    /// Whether the driver is to blame for `e`, so the tap should take over. An output that is asleep, mono, gone or
    /// not `at_rate` isn't its fault, but one asleep twice in a row may still wake for the tap.
    fn blame_driver(&mut self, e: &str, at_rate: bool) -> bool {
        if e == ASLEEP {
            self.asleep_before = !self.asleep_before;
            return !self.asleep_before;
        }
        self.asleep_before = false;
        e != MONO && e != VOICE_ISOLATION && at_rate
    }

    fn open_failed(&mut self, e: &str) {
        // A slow open can already have consumed the retry interval before the UI sees the error.
        if e == ASLEEP || e == VOICE_ISOLATION {
            self.last_try = Instant::now();
            self.waiting_for_standard = e == VOICE_ISOLATION;
            self.retry = if self.waiting_for_standard {
                RETRY
            } else {
                next_retry(self.retry, Duration::ZERO)
            };
        }
    }

    /// Starts `wanted` at `rate`, through the driver if possible.
    fn open(&mut self, rate: u32) -> Result<(), String> {
        self.last_try = Instant::now();
        self.waiting_for_standard = false;
        (self.resting, self.last_playing) = (false, self.last_try);
        self.rate = rate;
        self.scan_call_apps();
        self.scan_daw();
        let Some(c) = &self.wanted else {
            return Ok(());
        };
        let buffer = self.effective_buffer(c);
        let ready = self.driver_ready(c, rate);
        if ready {
            let start = || {
                NativeIo::start_low_latency(
                    &c.output,
                    rate,
                    buffer,
                    &self.params(c, rate),
                    self.sh.spectrum.clone(),
                )
            };
            let mut io = start();
            if io
                .as_ref()
                .is_err_and(|e| e != ASLEEP && e != VOICE_ISOLATION)
                && !self.sh.stop.load(Ordering::SeqCst)
            {
                // macOS can hold on to the buffers of the last devices; the next ones are new
                driver::wait_until_gone();
                io = start();
            }
            match io {
                Ok(io) => {
                    self.went_live(io, rate, buffer, Vec::new());
                    return Ok(());
                }
                Err(e) => {
                    eprintln!("low latency path: {e}");
                    let at_rate = audio::device_sample_rate(&c.output) == Some(rate);
                    if !self.blame_driver(&e, at_rate) {
                        self.sh.status.lock().unwrap().low_latency = "";
                        self.open_failed(&e);
                        return Err(e);
                    }
                    self.driver_failed();
                    // `driver_ready` on the next try will say this too; don't evaluate it twice here
                    self.sh.status.lock().unwrap().low_latency =
                        "The driver failed; trying again later. Using the tap.";
                }
            }
        }
        self.asleep_before = false;
        let Some(c) = &self.wanted else {
            return Ok(());
        };
        if tap::tcc_preflight() != TccStatus::Granted {
            return Err(TCC_REQUIRED.into());
        }
        driver::wait_until_gone();
        // an unreadable process list is read again by the next scan
        let apps = call_apps(self.exclude_call_apps).unwrap_or_default();
        let io = NativeIo::start(
            &c.output,
            rate,
            buffer,
            &apps,
            &self.params(c, rate),
            self.sh.spectrum.clone(),
        )
        .inspect_err(|e| self.open_failed(e))?;
        self.went_live(io, rate, buffer, apps);
        Ok(())
    }

    fn went_live(&mut self, io: NativeIo, rate: u32, buffer: u32, call_apps: Vec<ObjectId>) {
        self.clipped_base = 0;
        self.settled();
        self.live = Some(Live {
            io,
            rate,
            buffer,
            call_apps,
        });
    }

    /// The output plays at `rate`: what earlier tries left no longer counts.
    fn settled(&mut self) {
        (self.asleep_before, self.force_rate) = (false, false);
    }

    /// Moves a healthy engine to the driver once that can be used, e.g. was just installed, and back to the tap when
    /// it no longer can, e.g. in a call or without the Microphone permission, which would be silent. A tap that lost its Audio
    /// Capture permission is silent too; `open` then stops at `TCC_REQUIRED`.
    fn sync_source(&mut self) -> Result<(), String> {
        self.sync_source_impl(true)
    }

    fn sync_source_impl(&mut self, defer: bool) -> Result<(), String> {
        let (Some(l), Some(c)) = (&self.live, &self.wanted) else {
            return Ok(());
        };
        if l.io.health() != Health::Running {
            return Ok(());
        }
        let on_driver = l.io.low_latency();
        let revoked = !on_driver && tap::tcc_preflight() != TccStatus::Granted;
        let buffer_changed = l.buffer != self.effective_buffer(c);
        if on_driver == self.driver_ready(c, l.rate) && !revoked && !buffer_changed {
            return Ok(());
        }
        let (rate, output) = (l.rate, c.output.clone());
        if defer && self.mute {
            self.source_pending = true;
            return Ok(());
        }
        self.source_pending = false;
        self.hold_mute(&output);
        self.close();
        self.open(rate)
    }

    fn apply(&mut self, c: NativeConfig) -> Result<(), String> {
        // nothing plays: `recover` opens the route with it when something does
        let unchanged = |old: &NativeConfig| {
            !needs_restart(
                old,
                &c,
                self.rate,
                self.effective_buffer(old),
                self.effective_buffer(&c),
            )
        };
        if self.resting && self.wanted.as_ref().is_some_and(unchanged) {
            self.wanted = Some(c);
            return Ok(());
        }
        let next_buffer = self.effective_buffer(&c);
        let keep = match (&self.live, &self.wanted) {
            (Some(l), Some(old)) => !needs_restart(old, &c, l.rate, l.buffer, next_buffer),
            _ => false,
        };
        let health = self.live.as_ref().map(|l| l.io.health());
        if !keep && apply_deferred(self.mute, health, self.wanted.as_ref(), &c) {
            let live = self.live.as_ref().map(|l| l.rate);
            let kept = kept_rate(self.wanted.as_ref().zip(live), &c);
            let rate = kept.unwrap_or(c.rate);
            self.pending_apply = Some(DeferredApply {
                config: c,
                rate,
                force_rate: kept.is_none(),
            });
            self.source_pending = false;
            return Ok(());
        }
        if keep {
            let enabling = self
                .wanted
                .as_ref()
                .is_none_or(|old| old.daw_buffer <= old.buffer)
                && c.daw_buffer > c.buffer;
            self.pending_apply = None;
            self.retry = RETRY;
            self.wanted = Some(c);
            self.push_params();
            if enabling {
                self.scan_daw();
                return self.sync_source();
            }
            return Ok(());
        }
        let resting = self.resting.then_some(self.rate);
        let live = self.live.as_ref().map(|l| l.rate).or(resting);
        let kept = kept_rate(self.wanted.as_ref().zip(live), &c);
        let rate = kept.unwrap_or(c.rate);
        self.start_route(c, rate, kept.is_none())
    }

    fn start_route(&mut self, c: NativeConfig, rate: u32, force_rate: bool) -> Result<(), String> {
        self.hold_mute(&c.output);
        self.close();
        self.retry = RETRY;
        self.wanted = Some(c);
        self.pending_apply = None;
        self.source_pending = false;
        (self.driver_after, self.driver_retry) = (Instant::now(), LOW_LATENCY_RETRY);
        (self.asleep_before, self.force_rate) = (false, force_rate);
        self.open(rate)
    }

    /// Applies any route transition deferred while muted before fading the new route in.
    fn take_unmute_plan(&mut self) -> UnmutePlan {
        if let Some(deferred) = self.pending_apply.take() {
            self.source_pending = false;
            UnmutePlan::Route(deferred)
        } else if std::mem::take(&mut self.source_pending) {
            UnmutePlan::SyncSource
        } else {
            UnmutePlan::Unmute
        }
    }

    fn unmute(&mut self) -> Result<(), String> {
        let plan = self.take_unmute_plan();
        let result = match plan {
            UnmutePlan::Route(d) => self.start_route(d.config, d.rate, d.force_rate),
            UnmutePlan::SyncSource => self.sync_source_impl(false),
            UnmutePlan::Unmute => Ok(()),
        };
        // apply params at the new (muted) route before fading in, so unmuting never leaks direct sound
        self.mute = false;
        self.push_params();
        result
    }

    /// Looks up the call apps that run now and whether one is in a call; None when the list can't be read.
    fn scan_call_apps(&mut self) -> Option<Vec<ObjectId>> {
        self.last_call_scan = Instant::now();
        let apps = call_apps(self.exclude_call_apps);
        self.last_call_active = call_active_update(
            self.last_call_active,
            self.exclude_call_apps,
            apps.as_deref().map(tap::any_process_running_input),
            Instant::now(),
        );
        apps
    }

    fn effective_buffer(&self, c: &NativeConfig) -> u32 {
        if self.last_daw_active.is_some() {
            c.buffer.max(c.daw_buffer)
        } else {
            c.buffer
        }
    }

    fn scan_daw(&mut self) {
        let enabled = self
            .wanted
            .as_ref()
            .is_some_and(|c| c.daw_buffer > c.buffer);
        let active = if enabled {
            tap::any_bundle_running(tap::DAW_APP_BUNDLE_IDS)
        } else {
            Some(false)
        };
        self.last_daw_active =
            call_active_update(self.last_daw_active, enabled, active, Instant::now());
    }

    /// Leaves the call apps that run now out of the tap. When that fails it keeps the last ones, and the next scan
    /// tries again.
    fn sync_call_apps(&mut self) {
        if let Some(apps) = self.scan_call_apps()
            && let Some(l) = &mut self.live
            && l.call_apps != apps
            && l.io.set_call_apps(&apps).is_ok()
        {
            l.call_apps = apps;
        }
    }

    /// Makes a deferred Apply the wanted one once no healthy route is left that it had to wait for.
    fn promote_pending(&mut self) {
        if let Some(d) = self.pending_apply.take() {
            self.wanted = Some(d.config);
            (self.rate, self.force_rate) = (d.rate, d.force_rate);
            self.source_pending = false;
        }
    }

    fn retry_due(&self, voice_isolation: impl FnOnce() -> bool) -> bool {
        let elapsed = self.last_try.elapsed();
        elapsed >= self.retry
            && (!self.waiting_for_standard || elapsed >= RETRY_MAX || !voice_isolation())
    }

    /// Brings a broken or not yet started engine back; Ok(false) when there was nothing to do.
    fn recover(&mut self) -> Result<bool, String> {
        let health = self.live.as_ref().map(|l| l.io.health());
        if health == Some(Health::Running) {
            return Ok(false);
        }
        if self.resting && !keeps_awake(self.mute, tap::others_playing) {
            return Ok(false);
        }
        self.promote_pending();
        let Some(wanted) = &self.wanted else {
            return Ok(false);
        };
        if self.live.is_none() && !self.retry_due(tap::voice_isolation) {
            return Ok(false);
        }
        let output = wanted.output.clone();
        let rate = match &self.live {
            None => retry_rate(
                self.force_rate,
                self.rate,
                audio::device_sample_rate(&wanted.output),
            ),
            Some(l) => match health.unwrap_or(Health::OutputGone) {
                // follow it instead of fighting whoever changed it, e.g. a DAW opening a project, unless a
                // deferred Apply picked another rate
                Health::RateChanged(r) => retry_rate(self.force_rate, self.rate, Some(r)),
                bad => {
                    if bad == Health::Stalled && l.io.low_latency() {
                        self.driver_failed();
                    }
                    // it mutes the Mac as long as it's open, so give the plain sound back before trying again
                    self.retry = next_retry(self.retry, self.last_try.elapsed());
                    self.hold_mute(&output);
                    self.close();
                    self.last_try = Instant::now();
                    return Err(match bad {
                        Health::OutputGone => "The output device is gone".into(),
                        _ => "The output device stopped taking sound; playing without EQ".into(),
                    });
                }
            },
        };
        self.hold_mute(&output);
        self.close();
        let opened = self.open(rate);
        if opened.as_ref().is_err_and(|e| e == MONO) {
            self.restore_rate();
        }
        opened.map(|()| true)
    }

    /// The rate of a headset's call mode goes away with it, so the next try is at the wanted one.
    fn restore_rate(&mut self) {
        if let Some(c) = &self.wanted {
            (self.rate, self.force_rate) = (c.rate, true);
        }
    }

    /// Returns whether the UI has something new to show besides levels, and whether sound is playing.
    fn publish(&mut self, error: Option<String>) -> (bool, bool) {
        let live = self
            .live
            .as_ref()
            .map(|l| (l.io.meters(), l.io.clipped(), l.rate, l.io.latency()));
        let daw_buffer_active = self
            .live
            .as_ref()
            .zip(self.wanted.as_ref())
            .is_some_and(|(l, c)| l.buffer > c.buffer);
        let mut st = self.sh.status.lock().unwrap();
        let mut changed = (st.running, st.resting, st.daw_buffer_active)
            != (live.is_some(), self.resting, daw_buffer_active);
        (st.running, st.resting, st.daw_buffer_active) =
            (live.is_some(), self.resting, daw_buffer_active);
        if let Some(e) = error
            && st.error != e
        {
            st.error = e;
            changed = true;
        }
        let Some((m, clipped, rate, latency)) = live else {
            st.capture_peak.clear();
            st.capture_rms.clear();
            st.playback_peak.clear();
            st.playback_rms.clear();
            (st.load, st.capture_rate, st.latency_ms) = (0.0, None, None);
            (st.clipped, st.underruns) = (0, 0);
            return (changed, false);
        };
        let Some(m) = m else {
            // a buffer longer than the poll: the last levels still stand
            return (changed, st.capture_peak.iter().any(|&p| p > AUDIBLE_DBFS));
        };
        let clipped = clipped.saturating_sub(self.clipped_base);
        let latency_ms = latency.map(|frames| frames as f32 * 1000.0 / rate as f32);
        changed |= (st.clipped, st.underruns, st.capture_rate, st.latency_ms)
            != (clipped, m.overloads, Some(rate), latency_ms);
        (st.clipped, st.underruns, st.capture_rate, st.latency_ms) =
            (clipped, m.overloads, Some(rate), latency_ms);
        // Status carries percent
        st.load = m.load * 100.0;
        set_levels(&mut st, &m);
        (changed, m.in_peak.iter().any(|&p| dbfs(p) > AUDIBLE_DBFS))
    }
}

/// Whether closing a live route fades it out first. After a rate change the sound already broke off, and a fade would
/// only play longer with the wrong coefficients.
fn fades_on_close(restarted: bool, health: Health) -> bool {
    !restarted && health == Health::Running
}

/// What is left of a `fade` that began `ago`; all of it when it begins now.
fn fade_left(fade: Duration, ago: Option<Duration>) -> Duration {
    fade.saturating_sub(ago.unwrap_or_default())
}

/// Whether the route has to stay open, or open again when it rests.
fn keeps_awake(mute: bool, playing: impl FnOnce() -> bool) -> bool {
    mute || playing()
}

/// Whether a route may close after nothing played for `quiet`.
fn rest_due(quiet: Duration) -> bool {
    quiet >= REST_AFTER
}

/// The wait after a driver that ran for `ran` failed; `next` is what the last failure left.
fn driver_wait(next: Duration, ran: Duration) -> Duration {
    if ran >= DRIVER_PROVEN {
        LOW_LATENCY_RETRY
    } else {
        next
    }
}

/// The wait after an engine that ran for `ran` broke.
fn next_retry(last: Duration, ran: Duration) -> Duration {
    if ran >= PROVEN {
        RETRY
    } else {
        (last * 2).min(RETRY_MAX)
    }
}

fn set_levels(st: &mut Status, m: &Meters) {
    for (dst, src) in [
        (&mut st.capture_peak, m.in_peak),
        (&mut st.capture_rms, m.in_rms),
        (&mut st.playback_peak, m.out_peak),
        (&mut st.playback_rms, m.out_rms),
    ] {
        dst.clear();
        dst.extend(src.map(dbfs));
    }
}

pub fn run(rx: Receiver<Cmd>, sh: Shared, mute: bool, exclude_call_apps: bool) {
    let mut r = Runner::new(sh, mute, exclude_call_apps);
    let mut last_audible = Instant::now();
    let mut was_audible = false;
    let mut cmds: Vec<Cmd> = Vec::new();
    r.sh.status.lock().unwrap().connected = true;
    loop {
        tap::ensure_coreaudio_restart_watch();
        if tap::COREAUDIO_RESTARTED.swap(false, Ordering::SeqCst)
            && let Some(l) = r.live.take()
        {
            l.io.forget();
        }
        cmds.extend(rx.try_iter());
        drop_stale_applies(&mut cmds);
        let mut error = None;
        let mut refresh = false;
        for cmd in cmds.drain(..) {
            let result = match cmd {
                Cmd::Apply(c) => {
                    last_audible = Instant::now();
                    r.apply(c).inspect(|()| error = Some(String::new()))
                }
                Cmd::Stop => {
                    r.close();
                    r.wanted = None;
                    r.resting = false;
                    r.asleep_before = false;
                    r.last_call_active = None;
                    r.last_daw_active = None;
                    r.pending_apply = None;
                    r.source_pending = false;
                    error = Some(String::new());
                    Ok(())
                }
                Cmd::Mute(m) => {
                    if m == r.mute {
                        r.push_params();
                        Ok(())
                    } else if m {
                        r.muted_at = Instant::now();
                        r.mute = true;
                        r.push_params();
                        Ok(())
                    } else {
                        r.unmute()
                    }
                }
                Cmd::ResetClipped => {
                    r.clipped_base = r.live.as_ref().map_or(0, |l| l.io.clipped());
                    Ok(())
                }
                Cmd::RefreshDevices => {
                    r.sh.status.lock().unwrap().playback_devices =
                        filter_playback_devices(audio::output_names()).into();
                    refresh = true;
                    Ok(())
                }
                Cmd::SetExcludeCallApps(v) => {
                    r.exclude_call_apps = v;
                    r.sync_call_apps();
                    r.sync_source()
                }
                Cmd::Wake => Ok(()),
            };
            if let Err(e) = result {
                error = Some(e);
            }
        }
        if r.sh.stop.load(Ordering::SeqCst) {
            r.close();
            r.sh.gap_mutes.lock().unwrap().release(None);
            // the next engine starts with a tap
            driver::wait_until_gone();
            return;
        }
        match r.recover() {
            Ok(true) => error = Some(String::new()),
            Ok(false) => {}
            Err(e) => error = Some(e),
        }
        if r.live.is_some() && r.last_call_scan.elapsed() >= CALL_APP_SCAN {
            r.sync_call_apps();
            r.scan_daw();
            // after the scan, so a call that starts or ends moves the sound right away
            if let Err(e) = r.sync_source() {
                error = Some(e);
            }
        }
        if r.live.is_some() && r.last_play_scan.elapsed() >= CALL_APP_SCAN {
            r.rest_when_idle();
        }
        if let Some(l) = &r.live {
            l.io.sync_route();
            l.io.set_analyze(r.sh.analyze.load(Ordering::Relaxed));
        }
        r.sync_gap_mute();
        let (changed, audible) = r.publish(error);
        if audible {
            last_audible = Instant::now();
        }
        if (changed || refresh || audible && !was_audible)
            && let Some(wake) = r.sh.wake_ui.get()
        {
            wake();
        }
        was_audible = audible;
        let fast = r.sh.fast_poll.load(Ordering::Relaxed) && r.live.is_some();
        let sleep = poll_sleep(fast, last_audible.elapsed() >= SILENT_AFTER);
        let sleep = if r.resting { REST_POLL } else { sleep };
        debug_assert!(sleep >= Duration::from_millis(FAST_POLL_MS));
        match rx.recv_timeout(sleep) {
            Ok(cmd) => cmds.push(cmd),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                r.close();
                r.sh.gap_mutes.lock().unwrap().release(None);
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_device_settings_restart_the_io() {
        let a = NativeConfig {
            output: "DAC".into(),
            rate: 48000,
            buffer: 128,
            ..Default::default()
        };
        let edit = |f: fn(&mut NativeConfig)| {
            let mut b = a.clone();
            f(&mut b);
            needs_restart(&a, &b, 96000, a.buffer, b.buffer)
        };
        assert!(!edit(|c| c.preamp = -6.0));
        assert!(!edit(|c| c.bands = crate::eq::default_bands()));
        assert!(edit(|c| c.output = "Other".into()));
        assert!(edit(|c| c.rate = 44100));
        // the UI catching up with a rate we already followed
        assert!(!edit(|c| c.rate = 96000));
        assert!(edit(|c| c.buffer = 64));
        assert!(edit(|c| c.low_latency = true));
    }

    #[test]
    fn only_a_running_route_fades_before_it_closes() {
        assert!(fades_on_close(false, Health::Running));
        assert!(!fades_on_close(true, Health::Running));
        for bad in [
            Health::RateChanged(44100),
            Health::Stalled,
            Health::OutputGone,
        ] {
            assert!(!fades_on_close(false, bad));
        }
    }

    #[test]
    fn a_route_rests_only_after_a_long_quiet_and_never_while_muted() {
        assert!(!rest_due(REST_AFTER - Duration::from_secs(1)));
        assert!(rest_due(REST_AFTER));
        assert!(keeps_awake(true, || false));
        assert!(keeps_awake(false, || true));
        assert!(!keeps_awake(false, || false));
    }

    #[test]
    fn an_edit_while_resting_waits_and_keeps_the_followed_rate() {
        let mut r = stopped_runner();
        let config = NativeConfig {
            output: "No such output".into(),
            rate: 48_000,
            ..NativeConfig::default()
        };
        (r.wanted, r.rate, r.resting) = (Some(config.clone()), 96_000, true);
        let edited = NativeConfig {
            preamp: -3.0,
            ..config.clone()
        };
        assert_eq!(r.apply(edited.clone()), Ok(()));
        assert_eq!(r.wanted, Some(edited));
        assert!(r.resting && r.rate == 96_000 && !r.force_rate);
        // another buffer needs the devices, so this one opens, and fails
        let buffer = NativeConfig {
            buffer: 512,
            ..config
        };
        assert!(r.apply(buffer).is_err());
        assert!(!r.resting && r.rate == 96_000 && !r.force_rate);
    }

    #[test]
    fn a_mute_that_is_over_needs_no_wait() {
        assert_eq!(fade_left(FADE, None), FADE);
        let part = Duration::from_millis(100);
        assert_eq!(fade_left(FADE, Some(part)), FADE - part);
        assert_eq!(fade_left(FADE, Some(FADE * 2)), Duration::ZERO);
    }

    #[test]
    fn an_output_that_keeps_failing_is_tried_less_often() {
        let quick = Duration::from_secs(3);
        assert_eq!(next_retry(RETRY, quick), RETRY * 2);
        assert_eq!(next_retry(RETRY_MAX, quick), RETRY_MAX);
        assert_eq!(next_retry(RETRY_MAX, PROVEN), RETRY);
    }

    #[test]
    fn an_output_that_stays_asleep_falls_back_to_the_tap() {
        let mut r = stopped_runner();
        // a long wait left by other errors doesn't count
        r.retry = RETRY_MAX;
        // the first miss only waits, the second one in a row gives up on the driver, and then it starts over
        for blamed in [false, true, false] {
            assert_eq!(r.blame_driver(ASLEEP, true), blamed);
        }
        // playing in between, or another error, starts over too
        r.settled();
        assert!(!r.blame_driver(ASLEEP, true));
        assert!(!r.blame_driver(MONO, true));
        assert!(!r.blame_driver(ASLEEP, true));
        assert!(!r.blame_driver("gone", false));
        assert!(!r.blame_driver(ASLEEP, true));
        assert!(r.blame_driver("no sound", true));
        assert!(!r.blame_driver(ASLEEP, true));
    }

    #[test]
    fn a_retry_follows_the_device_only_after_the_picked_rate_played() {
        let mut r = stopped_runner();
        let picked = NativeConfig {
            rate: 96000,
            ..Default::default()
        };
        // the first open failed before the device switched
        (r.rate, r.force_rate) = (picked.rate, kept_rate(None, &picked).is_none());
        assert_eq!(retry_rate(r.force_rate, r.rate, Some(48000)), 96000);
        // it played, then a DAW moved the device while the engine was down
        r.settled();
        assert_eq!(retry_rate(r.force_rate, r.rate, Some(44100)), 44100);
        assert_eq!(retry_rate(r.force_rate, r.rate, None), 96000);
        // a headset in call mode
        r.wanted = Some(picked);
        r.rate = 16000;
        r.restore_rate();
        assert_eq!(retry_rate(r.force_rate, r.rate, Some(16000)), 96000);
    }

    #[test]
    fn a_followed_rate_survives_a_buffer_change() {
        let old = NativeConfig {
            output: "DAC".into(),
            rate: 48000,
            buffer: 128,
            ..Default::default()
        };
        let edit = |f: fn(&mut NativeConfig)| {
            let mut c = old.clone();
            f(&mut c);
            kept_rate(Some((&old, 96000)), &c)
        };
        assert_eq!(edit(|c| c.buffer = 64), Some(96000));
        assert_eq!(edit(|c| c.rate = 44100), None);
        assert_eq!(edit(|c| c.output = "Other".into()), None);
        assert_eq!(kept_rate(None, &old), None);
    }

    #[test]
    fn params_follow_the_actual_rate_for_auto_preamp_and_bypass() {
        let mk = |freq| crate::eq::Band {
            on: true,
            kind: crate::eq::Kind::Peaking,
            freq,
            gain: 12.0,
            q: 20.0,
        };
        let c = NativeConfig {
            bands: vec![mk(22100.0), mk(23000.0)],
            auto_preamp: true,
            preamp: 0.0,
            ..Default::default()
        };
        let r = stopped_runner();
        let p44 = r.params(&c, 44100);
        assert_eq!(p44.preamp_db, auto_preamp(&c.bands, 44100.0));
        assert!((p44.preamp_db + 24.0).abs() <= 0.1, "{}", p44.preamp_db);
        let p48 = r.params(&c, 48000);
        assert_eq!(p48.preamp_db, auto_preamp(&c.bands, 48000.0));
        assert_ne!(p44.preamp_db, p48.preamp_db);
        let manual = NativeConfig {
            auto_preamp: false,
            preamp: -2.5,
            ..c.clone()
        };
        assert_eq!(r.params(&manual, 44100).preamp_db, -2.5);
        // bypass is flat but keeps the level-matched preamp, also at a followed rate
        for (c, preamp) in [(&c, p44.preamp_db), (&manual, -2.5)] {
            let bypass = NativeConfig {
                bypass: true,
                ..c.clone()
            };
            let flat = Params::new(&[], preamp, false, 44100.0);
            assert_eq!(r.params(&bypass, 44100), flat);
        }
        let no_bands = NativeConfig {
            auto_preamp: true,
            preamp: -7.0,
            ..Default::default()
        };
        assert_eq!(r.params(&no_bands, 44100).preamp_db, -7.0);
    }

    #[test]
    fn only_a_healthy_route_to_the_same_output_defers_an_apply_while_muted() {
        let old = NativeConfig {
            output: "A".into(),
            rate: 48000,
            buffer: 128,
            ..Default::default()
        };
        let deferred = |mute, health, f: fn(&mut NativeConfig)| {
            let mut new = old.clone();
            f(&mut new);
            assert!(needs_restart(&old, &new, 48000, old.buffer, new.buffer));
            apply_deferred(mute, health, Some(&old), &new)
        };
        let same_output: [fn(&mut NativeConfig); 3] = [
            |c| c.buffer = 64,
            |c| c.low_latency = true,
            |c| c.rate = 96000,
        ];
        for edit in same_output {
            assert!(deferred(true, Some(Health::Running), edit));
            assert!(!deferred(false, Some(Health::Running), edit));
            for health in [
                None,
                Some(Health::Stalled),
                Some(Health::OutputGone),
                Some(Health::RateChanged(44100)),
            ] {
                assert!(!deferred(true, health, edit));
            }
        }
        // macOS switched its default output: the old route no longer mutes what plays
        assert!(!deferred(true, Some(Health::Running), |c| {
            c.output = "B".into()
        }));
    }

    #[test]
    fn recovery_opens_the_deferred_apply() {
        let config = |buffer, rate| NativeConfig {
            output: "A".into(),
            rate,
            buffer,
            ..Default::default()
        };
        // a picked rate is set, a kept one follows the device
        for (force_rate, opened) in [(true, 96000), (false, 44100)] {
            let mut r = stopped_runner();
            r.mute = true;
            (r.wanted, r.rate) = (Some(config(128, 48000)), 48000);
            let new = config(64, 96000);
            r.pending_apply = Some(DeferredApply {
                config: new.clone(),
                rate: 96000,
                force_rate,
            });
            r.source_pending = true;
            // the last try was just now, so this stops before it opens a device
            assert_eq!(r.recover(), Ok(false));
            assert_eq!(r.wanted, Some(new));
            assert_eq!((r.rate, r.force_rate), (96000, force_rate));
            assert!(r.pending_apply.is_none() && !r.source_pending);
            assert_eq!(retry_rate(r.force_rate, r.rate, Some(44100)), opened);
            assert_eq!(r.take_unmute_plan(), UnmutePlan::Unmute);
        }
    }

    #[test]
    fn unmuting_applies_what_was_deferred() {
        let mut r = stopped_runner();
        r.mute = true;
        let deferred = DeferredApply {
            config: NativeConfig {
                output: "Other".into(),
                buffer: 64,
                ..Default::default()
            },
            rate: 44100,
            force_rate: true,
        };
        r.pending_apply = Some(deferred.clone());
        assert_eq!(r.take_unmute_plan(), UnmutePlan::Route(deferred));
        assert!(r.pending_apply.is_none());
        r.source_pending = true;
        assert_eq!(r.take_unmute_plan(), UnmutePlan::SyncSource);
        assert_eq!(r.take_unmute_plan(), UnmutePlan::Unmute);
    }

    fn stopped_runner() -> Runner {
        Runner::new(Shared::new(), false, false)
    }

    #[test]
    fn mic_mode_recovery_does_not_keep_reopening_or_leave_the_driver_on_cooldown() {
        let mut r = stopped_runner();
        r.last_try -= RETRY_MAX;
        r.retry = RETRY_MAX;
        assert!(r.retry_due(|| panic!("unrelated error")));
        assert!(!r.blame_driver(VOICE_ISOLATION, true));
        r.open_failed(VOICE_ISOLATION);
        // The error is still local to the control loop, before publish().
        assert!(!r.retry_due(|| panic!("same tick")));
        r.last_try -= RETRY;
        assert!(!r.retry_due(|| true));
        assert!(r.retry_due(|| false));
        assert!(r.driver_after <= Instant::now());
        assert_eq!(r.driver_retry, LOW_LATENCY_RETRY);
        r.last_try -= RETRY_MAX;
        assert!(r.retry_due(|| true));
    }

    #[test]
    fn a_call_holds_the_tap_until_it_is_over_for_a_while() {
        let t0 = Instant::now();
        let at = |secs| t0 + Duration::from_secs(secs);
        let update = |last, active, now| call_active_update(last, true, active, now);
        // call apps that only run in the background aren't a call
        assert_eq!(update(None, Some(false), t0), None);
        assert_eq!(update(None, None, t0), None);
        // one that records counts at once, and each scan moves the hold along
        assert_eq!(update(None, Some(true), t0), Some(t0));
        assert_eq!(update(Some(t0), Some(true), at(2)), Some(at(2)));
        // a short mute keeps it
        let just_before = t0 + CALL_RETURN_DELAY - Duration::from_millis(1);
        assert_eq!(update(Some(t0), Some(false), just_before), Some(t0));
        assert_eq!(update(Some(t0), Some(false), t0 + CALL_RETURN_DELAY), None);
        // an unreadable process list says nothing
        assert_eq!(update(Some(t0), None, at(60)), Some(t0));
        // no longer excluding call apps ends it at once
        for active in [Some(true), Some(false), None] {
            assert_eq!(call_active_update(Some(t0), false, active, t0), None);
        }
    }

    #[test]
    fn stopping_clears_the_counters() {
        let mut r = stopped_runner();
        {
            let mut st = r.sh.status.lock().unwrap();
            (st.running, st.clipped, st.underruns) = (true, 5, 2);
        }
        assert_eq!(r.publish(None), (true, false));
        let st = r.sh.status.lock().unwrap();
        assert_eq!((st.running, st.clipped, st.underruns), (false, 0, 0));
    }

    #[test]
    fn a_driver_that_keeps_failing_is_tried_less_often() {
        let mut r = stopped_runner();
        for minutes in [1, 4, 16, 60, 60] {
            let before = Instant::now();
            r.driver_failed();
            let wait = r.driver_after - before;
            assert_eq!(wait.as_secs(), minutes * 60);
        }
        // one that ran well starts over
        let quick = Duration::from_secs(3);
        assert_eq!(
            driver_wait(LOW_LATENCY_RETRY_MAX, quick),
            LOW_LATENCY_RETRY_MAX
        );
        assert_eq!(
            driver_wait(LOW_LATENCY_RETRY_MAX, DRIVER_PROVEN),
            LOW_LATENCY_RETRY
        );
    }

    #[test]
    fn daw_buffer_raises_when_active_and_only_restarts_when_effective_buffer_changes() {
        let mut r = stopped_runner();
        let cfg = |buffer, daw_buffer| NativeConfig {
            output: "DAC".into(),
            rate: 48000,
            buffer,
            daw_buffer,
            ..Default::default()
        };
        let base = cfg(64, 256);
        let higher = cfg(512, 256);
        let off = cfg(64, 0);
        let lower = cfg(32, 256);

        assert_eq!(r.effective_buffer(&base), 64);
        assert!(!needs_restart(
            &base,
            &off,
            48000,
            64,
            r.effective_buffer(&off)
        ));

        r.last_daw_active = Some(Instant::now());
        assert_eq!(r.effective_buffer(&base), 256);
        assert_eq!(r.effective_buffer(&higher), 512);
        assert_eq!(r.effective_buffer(&off), 64);

        assert!(needs_restart(
            &off,
            &base,
            48000,
            r.effective_buffer(&off),
            r.effective_buffer(&base)
        ));
        assert!(!needs_restart(
            &base,
            &lower,
            48000,
            r.effective_buffer(&base),
            r.effective_buffer(&lower)
        ));
        assert!(needs_restart(
            &base,
            &off,
            48000,
            r.effective_buffer(&base),
            r.effective_buffer(&off)
        ));

        r.wanted = Some(base);
        r.publish(None);
        assert!(!r.sh.status.lock().unwrap().daw_buffer_active);
    }

    #[test]
    fn levels_are_dbfs() {
        assert_eq!(dbfs(1.0), 0.0);
        assert_eq!(dbfs(0.0), -200.0);
    }
}
