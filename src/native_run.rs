//! The engine's control thread.

use crate::driver;
use crate::dsp::Params;
use crate::engine::{
    CALL_APP_SCAN, Cmd, FAST_POLL_MS, NativeConfig, SILENT_AFTER, SILENT_POLL_MS, Status,
    TCC_REQUIRED, WakeUi, call_apps, drop_stale_applies, filter_playback_devices, poll_sleep,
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
/// How often an engine on the tap looks whether the driver can take over.
const LOW_LATENCY_CHECK: Duration = Duration::from_secs(2);
/// The first and the longest wait before the driver gets another chance after it failed.
const LOW_LATENCY_RETRY: Duration = Duration::from_secs(60);
const LOW_LATENCY_RETRY_MAX: Duration = Duration::from_secs(3600);
/// A driver that ran this long before it failed starts over with the first wait.
const DRIVER_PROVEN: Duration = Duration::from_secs(600);
/// The mute fade, so stopping and moving to another device don't click.
const FADE: Duration = Duration::from_millis(420);

pub struct Shared {
    pub status: Arc<Mutex<Status>>,
    pub stop: Arc<AtomicBool>,
    pub fast_poll: Arc<AtomicBool>,
    pub analyze: Arc<AtomicBool>,
    pub spectrum: Arc<Ring>,
    pub wake_ui: WakeUi,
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
    exclude_call_apps: bool,
    /// What should be playing; None after Stop.
    wanted: Option<NativeConfig>,
    live: Option<Live>,
    last_try: Instant,
    /// The rate last opened with, which can be one we followed instead of the wanted one.
    rate: u32,
    retry: Duration,
    /// Clips counted before the last reset.
    clipped_base: u64,
    /// When the driver may be tried next, and the wait after its next failure.
    driver_after: Instant,
    driver_retry: Duration,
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

impl Runner {
    fn params(&self, c: &NativeConfig, rate: u32) -> Params {
        Params::new(&c.bands, c.preamp, c.limiter, self.mute, rate as f64)
    }

    fn push_params(&self) {
        if let (Some(c), Some(l)) = (&self.wanted, &self.live) {
            l.io.set_params(&self.params(c, l.rate));
        }
    }

    /// Fades out and lets the tapped apps play straight to the output again.
    fn close(&mut self) {
        if let Some(l) = self.live.take() {
            if tap::COREAUDIO_RESTARTED.load(Ordering::SeqCst) {
                l.io.forget();
            } else if l.io.health() != Health::Running {
                l.io.abandon();
            } else if let Some(c) = &self.wanted
                && !self.mute
            {
                let muted = Params {
                    mute: true,
                    ..self.params(c, l.rate)
                };
                l.io.set_params(&muted);
                // the callback only sees it at its next buffer, and that one still has to play
                let buffers = 2 * u64::from(l.io.buffer()) * 1000 / u64::from(l.rate.max(1));
                thread::sleep(FADE + Duration::from_millis(buffers));
            }
        }
        let mut st = self.sh.status.lock().unwrap();
        st.tap_active = false;
        st.low_latency = "";
    }

    /// Whether `c` can play through the driver at `rate` now; says why not in the status.
    fn driver_ready(&self, c: &NativeConfig, rate: u32) -> bool {
        let (ready, note) = if !c.low_latency {
            (false, "")
        } else if driver::installed().is_none() {
            (
                false,
                "Not installed: run driver/install.sh. Using the tap.",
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

    /// Starts `wanted` at `rate`, through the driver if possible.
    fn open(&mut self, rate: u32) -> Result<(), String> {
        self.last_try = Instant::now();
        self.rate = rate;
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
                    // an output that is asleep, mono, gone or at another rate isn't the driver's fault
                    if e == ASLEEP
                        || e == MONO
                        || crate::audio::device_sample_rate(&c.output) != Some(rate)
                    {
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
        let Some(c) = &self.wanted else {
            return Ok(());
        };
        self.driver_ready(c, rate);
        if tap::tcc_preflight() != TccStatus::Granted {
            return Err(TCC_REQUIRED.into());
        }
        driver::wait_until_gone();
        let apps = call_apps(self.exclude_call_apps);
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
        self.live = Some(Live {
            io,
            rate,
            call_apps,
        });
        self.sh.status.lock().unwrap().tap_active = true;
    }

    /// Moves a healthy engine to the driver once that can be used, e.g. was just installed, and back to the tap when
    /// it no longer can, e.g. without the Microphone permission, which would be silent.
    fn sync_source(&mut self) -> Result<(), String> {
        let (Some(l), Some(c)) = (&self.live, &self.wanted) else {
            return Ok(());
        };
        if l.io.health() != Health::Running || l.io.low_latency() == self.driver_ready(c, l.rate) {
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
        if !keep {
            self.close();
        }
        let rate = c.rate;
        self.retry = RETRY;
        self.wanted = Some(c);
        if !keep {
            (self.driver_after, self.driver_retry) = (Instant::now(), LOW_LATENCY_RETRY);
        }
        if keep {
            self.push_params();
            return Ok(());
        }
        self.open(rate)
    }

    fn sync_call_apps(&mut self) -> Result<(), String> {
        let apps = call_apps(self.exclude_call_apps);
        if let Some(l) = &mut self.live
            && l.call_apps != apps
        {
            l.io.set_call_apps(&apps)?;
            l.call_apps = apps;
        }
        Ok(())
    }

    /// Brings a broken or not yet started engine back; Ok(false) when there was nothing to do.
    fn recover(&mut self) -> Result<bool, String> {
        let rate = match &self.live {
            _ if self.wanted.is_none() => return Ok(false),
            None if self.last_try.elapsed() < self.retry => return Ok(false),
            None => self.rate,
            Some(l) => match l.io.health() {
                Health::Running => return Ok(false),
                // follow it instead of fighting whoever changed it, e.g. a DAW opening a project
                Health::RateChanged(r) => r,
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
        if let (Err(e), Some(c)) = (&opened, &self.wanted)
            && e == MONO
        {
            // the rate of a headset's call mode goes away with it
            self.rate = c.rate;
        }
        opened.map(|()| true)
    }

    /// Returns whether the UI has something new to show besides levels, and whether sound is playing.
    fn publish(&mut self, error: Option<String>) -> (bool, bool) {
        let live = self
            .live
            .as_ref()
            .map(|l| (l.io.meters(), l.io.clipped(), l.rate));
        let mut st = self.sh.status.lock().unwrap();
        let state = if live.is_some() {
            "Running"
        } else {
            "Inactive"
        };
        let mut changed = st.state != state;
        if changed {
            st.state = state.into();
        }
        if let Some(e) = error
            && st.error != e
        {
            st.error = e;
            changed = true;
        }
        let Some((m, clipped, rate)) = live else {
            st.capture_peak.clear();
            st.capture_rms.clear();
            st.playback_peak.clear();
            st.playback_rms.clear();
            (st.load, st.capture_rate) = (0.0, None);
            return (changed, false);
        };
        let Some(m) = m else {
            // a buffer longer than the poll: the last levels still stand
            return (changed, st.capture_peak.iter().any(|&p| p > AUDIBLE_DBFS));
        };
        let clipped = clipped.saturating_sub(self.clipped_base);
        changed |=
            (st.clipped, st.underruns, st.capture_rate) != (clipped, m.overloads, Some(rate));
        (st.clipped, st.underruns, st.capture_rate) = (clipped, m.overloads, Some(rate));
        // Status carries percent
        st.load = m.load * 100.0;
        set_levels(&mut st, &m);
        (changed, m.in_peak.iter().any(|&p| dbfs(p) > AUDIBLE_DBFS))
    }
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
    let mut r = Runner {
        sh,
        mute,
        exclude_call_apps,
        wanted: None,
        live: None,
        last_try: Instant::now(),
        rate: 0,
        retry: RETRY,
        clipped_base: 0,
        driver_after: Instant::now(),
        driver_retry: LOW_LATENCY_RETRY,
    };
    let mut last_driver_check = Instant::now();
    let _ = tap::watch_coreaudio_restarts();
    let process_watch_ok = tap::watch_process_list().is_ok();
    let mut last_call_scan = Instant::now();
    let mut last_audible = Instant::now();
    let mut was_audible = false;
    let mut cmds: Vec<Cmd> = Vec::new();
    r.sh.status.lock().unwrap().connected = true;
    loop {
        if tap::COREAUDIO_RESTARTED.swap(false, Ordering::SeqCst)
            && let Some(l) = r.live.take()
        {
            l.io.forget();
            r.sh.status.lock().unwrap().tap_active = false;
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
                    error = Some(String::new());
                    Ok(())
                }
                Cmd::Mute(m) => {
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
                        filter_playback_devices(crate::audio::output_names()).into();
                    refresh = true;
                    Ok(())
                }
                Cmd::SetExcludeCallApps(v) => {
                    r.exclude_call_apps = v;
                    r.sync_call_apps()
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
        let scan_due = if process_watch_ok {
            last_call_scan.elapsed() >= Duration::from_millis(SILENT_POLL_MS)
                && tap::PROCESSES_CHANGED.swap(false, Ordering::AcqRel)
        } else {
            last_call_scan.elapsed() >= CALL_APP_SCAN
        };
        if r.live.is_some() && scan_due {
            last_call_scan = Instant::now();
            if r.sync_call_apps().is_err() {
                // transient failure: retry on the next eligible pass
                tap::PROCESSES_CHANGED.store(true, Ordering::Release);
            }
        }
        if last_driver_check.elapsed() >= LOW_LATENCY_CHECK {
            last_driver_check = Instant::now();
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
            output: "BOOM".into(),
            rate: 48000,
            buffer: 128,
            ..Default::default()
        };
        let edit = |f: fn(&mut NativeConfig)| {
            let mut b = a.clone();
            f(&mut b);
            needs_restart(&a, &b, 96000)
        };
        assert!(!edit(|c| (c.preamp, c.limiter) = (-6.0, true)));
        assert!(!edit(|c| c.bands = crate::eq::default_bands()));
        assert!(edit(|c| c.output = "Other".into()));
        assert!(edit(|c| c.rate = 44100));
        // the UI catching up with a rate we already followed
        assert!(!edit(|c| c.rate = 96000));
        assert!(edit(|c| c.buffer = 64));
        assert!(edit(|c| c.low_latency = true));
    }

    #[test]
    fn an_output_that_keeps_failing_is_tried_less_often() {
        let quick = Duration::from_secs(3);
        assert_eq!(next_retry(RETRY, quick), RETRY * 2);
        assert_eq!(next_retry(RETRY_MAX, quick), RETRY_MAX);
        assert_eq!(next_retry(RETRY_MAX, PROVEN), RETRY);
    }

    #[test]
    fn a_driver_that_keeps_failing_is_tried_less_often() {
        let mut r = Runner {
            sh: Shared {
                status: Default::default(),
                stop: Default::default(),
                fast_poll: Default::default(),
                analyze: Default::default(),
                spectrum: Arc::new(Ring::new()),
                wake_ui: Default::default(),
            },
            mute: false,
            exclude_call_apps: false,
            wanted: None,
            live: None,
            last_try: Instant::now(),
            rate: 0,
            retry: RETRY,
            clipped_base: 0,
            driver_after: Instant::now(),
            driver_retry: LOW_LATENCY_RETRY,
        };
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
