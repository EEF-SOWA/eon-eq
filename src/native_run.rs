//! The engine's control thread.

use crate::audio;
use crate::driver;
use crate::dsp::Params;
use crate::engine::{
    CALL_APP_SCAN, Cmd, FAST_POLL_MS, NativeConfig, SILENT_AFTER, Status, TCC_REQUIRED, WakeUi,
    call_apps, drop_stale_applies, filter_playback_devices, poll_sleep,
};
use crate::native::{ASLEEP, Health, MONO, Meters, NativeIo};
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
        }
    }
}

struct Live {
    io: NativeIo,
    /// The output's real rate, which the coefficients are made for.
    rate: u32,
    call_apps: Vec<ObjectId>,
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
    /// When a call app was last seen recording; None once the call is over.
    last_call_active: Option<Instant>,
    last_call_scan: Instant,
}

const AUDIBLE_DBFS: f32 = -60.0;

fn dbfs(v: f32) -> f32 {
    20.0 * v.max(1e-10).log10()
}

/// Whether `new` needs other devices or buffers than `old`, which runs at `rate`; anything else only changes
/// parameters.
fn needs_restart(old: &NativeConfig, new: &NativeConfig, rate: u32) -> bool {
    (&old.output, old.buffer, old.low_latency) != (&new.output, new.buffer, new.low_latency)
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
            last_call_active: None,
            last_call_scan: Instant::now(),
        }
    }

    fn params(&self, c: &NativeConfig, rate: u32) -> Params {
        Params::new(&c.bands, c.preamp, c.limiter, self.mute, rate as f64)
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
        let healthy = |l: &Live| !restarted && l.io.health() == Health::Running;
        let fades = self.live.as_ref().is_some_and(healthy);
        if fades && !self.mute {
            self.fade_out();
        }
        if let Some(l) = self.live.take() {
            if restarted {
                l.io.forget();
            } else if !fades {
                l.io.abandon();
            }
        }
        self.sh.status.lock().unwrap().low_latency = "";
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
        e != MONO && at_rate
    }

    /// Starts `wanted` at `rate`, through the driver if possible.
    fn open(&mut self, rate: u32) -> Result<(), String> {
        self.last_try = Instant::now();
        self.rate = rate;
        self.scan_call_apps();
        let Some(c) = &self.wanted else {
            return Ok(());
        };
        if self.driver_ready(c, rate) {
            let start = || {
                NativeIo::start_low_latency(
                    &c.output,
                    rate,
                    c.buffer,
                    &self.params(c, rate),
                    self.sh.spectrum.clone(),
                )
            };
            let mut io = start();
            if io.as_ref().is_err_and(|e| e != ASLEEP) && !self.sh.stop.load(Ordering::SeqCst) {
                // macOS can hold on to the buffers of the last devices; the next ones are new
                driver::wait_until_gone();
                io = start();
            }
            match io {
                Ok(io) => {
                    self.went_live(io, rate, Vec::new());
                    return Ok(());
                }
                Err(e) => {
                    eprintln!("low latency path: {e}");
                    let at_rate = audio::device_sample_rate(&c.output) == Some(rate);
                    if !self.blame_driver(&e, at_rate) {
                        self.sh.status.lock().unwrap().low_latency = "";
                        if e == ASLEEP {
                            // the try itself took longer than the first wait
                            self.last_try = Instant::now();
                            self.retry = next_retry(self.retry, Duration::ZERO);
                        }
                        return Err(e);
                    }
                    self.driver_failed();
                }
            }
        }
        self.asleep_before = false;
        let Some(c) = &self.wanted else {
            return Ok(());
        };
        self.driver_ready(c, rate);
        if tap::tcc_preflight() != TccStatus::Granted {
            return Err(TCC_REQUIRED.into());
        }
        driver::wait_until_gone();
        // an unreadable process list is read again by the next scan
        let apps = call_apps(self.exclude_call_apps).unwrap_or_default();
        let io = NativeIo::start(
            &c.output,
            rate,
            c.buffer,
            &apps,
            &self.params(c, rate),
            self.sh.spectrum.clone(),
        )?;
        self.went_live(io, rate, apps);
        Ok(())
    }

    fn went_live(&mut self, io: NativeIo, rate: u32, call_apps: Vec<ObjectId>) {
        self.clipped_base = 0;
        self.settled();
        self.live = Some(Live {
            io,
            rate,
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
        let (Some(l), Some(c)) = (&self.live, &self.wanted) else {
            return Ok(());
        };
        if l.io.health() != Health::Running {
            return Ok(());
        }
        let on_driver = l.io.low_latency();
        let revoked = !on_driver && tap::tcc_preflight() != TccStatus::Granted;
        if on_driver == self.driver_ready(c, l.rate) && !revoked {
            return Ok(());
        }
        let rate = l.rate;
        self.close();
        self.open(rate)
    }

    fn apply(&mut self, c: NativeConfig) -> Result<(), String> {
        let keep = match (&self.live, &self.wanted) {
            (Some(l), Some(old)) => !needs_restart(old, &c, l.rate),
            _ => false,
        };
        let limiter = c.limiter;
        let switched = keep
            && self
                .wanted
                .as_ref()
                .is_some_and(|old| old.limiter != limiter);
        let live = self.live.as_ref().map(|l| l.rate);
        let kept = kept_rate(self.wanted.as_ref().zip(live), &c);
        let rate = kept.unwrap_or(c.rate);
        if !keep {
            self.close();
        } else if switched {
            // reopening it instead would let the sound out while muted
            self.fade_out();
        }
        self.retry = RETRY;
        self.wanted = Some(c);
        if !keep {
            (self.driver_after, self.driver_retry) = (Instant::now(), LOW_LATENCY_RETRY);
            (self.asleep_before, self.force_rate) = (false, kept.is_none());
        }
        if keep {
            if switched && let Some(l) = &self.live {
                l.io.report_limiter_delay(limiter);
            }
            self.push_params();
            return Ok(());
        }
        self.open(rate)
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

    /// Brings a broken or not yet started engine back; Ok(false) when there was nothing to do.
    fn recover(&mut self) -> Result<bool, String> {
        let Some(wanted) = &self.wanted else {
            return Ok(false);
        };
        let rate = match &self.live {
            None if self.last_try.elapsed() < self.retry => return Ok(false),
            None => retry_rate(
                self.force_rate,
                self.rate,
                audio::device_sample_rate(&wanted.output),
            ),
            Some(l) => match l.io.health() {
                Health::Running => return Ok(false),
                // follow it instead of fighting whoever changed it, e.g. a DAW opening a project
                Health::RateChanged(r) => {
                    self.force_rate = false;
                    r
                }
                bad => {
                    if bad == Health::Stalled && l.io.low_latency() {
                        self.driver_failed();
                    }
                    // it mutes the Mac as long as it's open, so give the plain sound back before trying again
                    self.retry = next_retry(self.retry, self.last_try.elapsed());
                    self.close();
                    self.last_try = Instant::now();
                    return Err(match bad {
                        Health::OutputGone => "The output device is gone".into(),
                        _ => "The output device stopped taking sound; playing without EQ".into(),
                    });
                }
            },
        };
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
        let mut st = self.sh.status.lock().unwrap();
        let mut changed = st.running != live.is_some();
        st.running = live.is_some();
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

/// What is left of a `fade` that began `ago`; all of it when it begins now.
fn fade_left(fade: Duration, ago: Option<Duration>) -> Duration {
    fade.saturating_sub(ago.unwrap_or_default())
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
                    r.asleep_before = false;
                    r.last_call_active = None;
                    error = Some(String::new());
                    Ok(())
                }
                Cmd::Mute(m) => {
                    if m && !r.mute {
                        r.muted_at = Instant::now();
                    }
                    r.mute = m;
                    r.push_params();
                    Ok(())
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
            // after the scan, so a call that starts or ends moves the sound right away
            if let Err(e) = r.sync_source() {
                error = Some(e);
            }
        }
        if let Some(l) = &r.live {
            l.io.sync_route();
            l.io.set_analyze(r.sh.analyze.load(Ordering::Relaxed));
        }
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
        debug_assert!(sleep >= Duration::from_millis(FAST_POLL_MS));
        match rx.recv_timeout(sleep) {
            Ok(cmd) => cmds.push(cmd),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                r.close();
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
            needs_restart(&a, &b, 96000)
        };
        assert!(!edit(|c| c.preamp = -6.0));
        // or the sound would get out while muted
        assert!(!edit(|c| c.limiter = true));
        assert!(!edit(|c| c.bands = crate::eq::default_bands()));
        assert!(edit(|c| c.output = "Other".into()));
        assert!(edit(|c| c.rate = 44100));
        // the UI catching up with a rate we already followed
        assert!(!edit(|c| c.rate = 96000));
        assert!(edit(|c| c.buffer = 64));
        assert!(edit(|c| c.low_latency = true));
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

    fn stopped_runner() -> Runner {
        Runner::new(Shared::new(), false, false)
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
    fn levels_are_dbfs() {
        assert_eq!(dbfs(1.0), 0.0);
        assert_eq!(dbfs(0.0), -200.0);
    }
}
