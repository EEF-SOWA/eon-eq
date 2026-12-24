//! The native engine's control thread: the counterpart of `engine::run`, without a camilladsp process.

use crate::dsp::Params;
use crate::engine::{
    CALL_APP_SCAN, Cmd, FAST_POLL_MS, NativeConfig, SILENT_AFTER, SILENT_POLL_MS, Status,
    TCC_REQUIRED, WakeUi, call_apps, drop_stale_applies, filter_playback_devices, poll_sleep,
};
use crate::native::{Health, Meters, NativeIo};
use crate::spectrum::Ring;
use crate::tap::{self, ObjectId, TccStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const RETRY: Duration = Duration::from_secs(2);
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
    /// Clips counted before the last reset.
    clipped_base: u64,
}

fn dbfs(v: f32) -> f32 {
    20.0 * v.max(1e-10).log10()
}

/// Whether `new` needs other devices or buffers than `old`; anything else only changes parameters.
fn needs_restart(old: &NativeConfig, new: &NativeConfig) -> bool {
    (&old.output, old.rate, old.buffer) != (&new.output, new.rate, new.buffer)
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
        if let Some(l) = self.live.take()
            && let Some(c) = &self.wanted
            && !self.mute
            && l.io.health() == Health::Running
        {
            let muted = Params {
                mute: true,
                ..self.params(c, l.rate)
            };
            l.io.set_params(&muted);
            thread::sleep(FADE);
        }
        self.sh.status.lock().unwrap().tap_active = false;
    }

    /// Starts `wanted` at `rate`.
    fn open(&mut self, rate: u32) -> Result<(), String> {
        self.last_try = Instant::now();
        let Some(c) = &self.wanted else {
            return Ok(());
        };
        if tap::tcc_preflight() != TccStatus::Granted {
            return Err(TCC_REQUIRED.into());
        }
        let apps = call_apps(self.exclude_call_apps);
        let io = NativeIo::start(
            &c.output,
            rate,
            c.buffer,
            &apps,
            &self.params(c, rate),
            self.sh.spectrum.clone(),
        )?;
        self.clipped_base = 0;
        self.live = Some(Live {
            io,
            rate,
            call_apps: apps,
        });
        self.sh.status.lock().unwrap().tap_active = true;
        Ok(())
    }

    fn apply(&mut self, c: NativeConfig) -> Result<(), String> {
        let keep = self.live.is_some()
            && self
                .wanted
                .as_ref()
                .is_some_and(|old| !needs_restart(old, &c));
        if !keep {
            self.close();
        }
        let rate = c.rate;
        self.wanted = Some(c);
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
        let Some(want) = self.wanted.as_ref().map(|c| c.rate) else {
            return Ok(false);
        };
        let rate = match &self.live {
            None if self.last_try.elapsed() < RETRY => return Ok(false),
            None => want,
            Some(l) => match l.io.health() {
                Health::Running => return Ok(false),
                // follow it instead of fighting whoever changed it, e.g. a DAW opening a project
                Health::RateChanged(r) => r,
                Health::Stalled | Health::OutputGone => l.rate,
            },
        };
        self.close();
        self.open(rate).map(|()| true)
    }

    /// Returns whether the UI has something new to show besides levels, and whether sound is playing.
    fn publish(&mut self, error: Option<String>) -> (bool, bool) {
        let m = self.live.as_ref().map(|l| (l.io.meters(), l.rate));
        let mut st = self.sh.status.lock().unwrap();
        let state = if m.is_some() { "Running" } else { "Inactive" };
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
        let Some((m, rate)) = m else {
            st.capture_peak.clear();
            st.capture_rms.clear();
            st.playback_peak.clear();
            st.playback_rms.clear();
            (st.load, st.capture_rate) = (0.0, None);
            return (changed, false);
        };
        let clipped = m.clipped.saturating_sub(self.clipped_base);
        changed |=
            (st.clipped, st.underruns, st.capture_rate) != (clipped, m.overloads, Some(rate));
        (st.clipped, st.underruns, st.capture_rate) = (clipped, m.overloads, Some(rate));
        // Status carries percent, like camilladsp
        st.load = m.load * 100.0;
        set_levels(&mut st, &m);
        (changed, m.in_peak.iter().any(|&p| dbfs(p) > -60.0))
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
        clipped_base: 0,
    };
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
        }
        cmds.extend(rx.try_iter());
        drop_stale_applies(&mut cmds);
        let mut error = None;
        let mut refresh = false;
        for cmd in cmds.drain(..) {
            let result = match cmd {
                Cmd::Apply(c) => {
                    last_audible = Instant::now();
                    r.apply(c.native).inspect(|()| error = Some(String::new()))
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
                    r.clipped_base = r.live.as_ref().map_or(0, |l| l.io.meters().clipped);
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
        if let Some(l) = &r.live {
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
            needs_restart(&a, &b)
        };
        assert!(!edit(|c| (c.preamp, c.limiter) = (-6.0, true)));
        assert!(!edit(|c| c.bands = crate::eq::default_bands()));
        assert!(edit(|c| c.output = "Other".into()));
        assert!(edit(|c| c.rate = 44100));
        assert!(edit(|c| c.buffer = 64));
    }

    #[test]
    fn levels_are_dbfs() {
        assert_eq!(dbfs(1.0), 0.0);
        assert_eq!(dbfs(0.0), -200.0);
    }
}
