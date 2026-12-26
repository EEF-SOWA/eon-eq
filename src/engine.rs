use crate::driver;
use crate::eq::Band;
use crate::native_run;
use crate::spectrum::Ring;
use crate::tap::{self, ObjectId};
use std::fs::{File, TryLockError};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

pub const TCC_REQUIRED: &str = "Audio Capture permission is required before starting";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct NativeConfig {
    pub output: String,
    pub rate: u32,
    pub buffer: u32,
    pub bands: Vec<Band>,
    pub preamp: f64,
    pub limiter: bool,
    /// Through EON EQ.driver when it can be used.
    pub low_latency: bool,
}

pub type WakeUi = Arc<OnceLock<Box<dyn Fn() + Send + Sync>>>;

/// Makes this the only running EON EQ: `tap.lock` in `dir`, and in `old`, the folder of versions named CamillaTap.
/// The settings in `old` move to `dir` if it has none, so an update keeps them.
/// Held until the files are dropped; the kernel releases them on a crash.
pub fn lock_instance(dir: &Path, old: &Path) -> Result<Vec<File>, TryLockError> {
    let lock = |d: &Path| {
        let file = File::create(d.join("tap.lock")).map_err(TryLockError::Error)?;
        file.try_lock()?;
        Ok(file)
    };
    let mut held = vec![lock(dir)?];
    if old.is_dir() {
        held.push(lock(old)?);
        let (from, to) = (old.join("settings.json"), dir.join("settings.json"));
        if from.exists() && !to.exists() {
            std::fs::rename(from, to).map_err(TryLockError::Error)?;
        }
    }
    Ok(held)
}

#[derive(Debug, PartialEq)]
pub enum Cmd {
    Apply(NativeConfig),
    Stop,
    Mute(bool),
    ResetClipped,
    RefreshDevices,
    SetExcludeCallApps(bool),
    Wake,
}

#[derive(Default, Clone)]
pub struct Status {
    pub connected: bool,
    /// Sound goes through the EQ: the engine has its tap or driver and the output open.
    pub running: bool,
    pub load: f32,
    pub capture_rate: Option<u32>,
    /// Milliseconds from an app playing a sound to the speaker on the low latency path; None on the tap, whose
    /// delay macOS doesn't report.
    pub latency_ms: Option<f32>,
    pub capture_peak: Vec<f32>,
    pub playback_peak: Vec<f32>,
    pub capture_rms: Vec<f32>,
    pub playback_rms: Vec<f32>,
    pub clipped: u64,
    /// IO cycles missed since the engine started.
    pub underruns: u64,
    pub error: String,
    /// What the low latency path is doing, for the settings window; empty when it's off.
    pub low_latency: &'static str,
    /// Shared, so the UI's per-frame Status clone doesn't copy every device name.
    pub playback_devices: Arc<[String]>,
}

pub struct Engine {
    pub tx: Sender<Cmd>,
    pub status: Arc<Mutex<Status>>,
    stop: Arc<AtomicBool>,
    /// Levels at ~30 Hz while the window shows active audio; ~1 Hz while hidden/stopped.
    fast_poll: Arc<AtomicBool>,
    /// The tapped audio for the spectrum analyzer, filled while `analyze` is set and the engine runs.
    pub spectrum: Arc<Ring>,
    analyze: Arc<AtomicBool>,
    /// Wakes the UI when engine state or audio activity changes while the UI is sleeping.
    wake_ui: WakeUi,
    thread: thread::JoinHandle<()>,
}

impl Engine {
    pub fn set_wake_ui(&self, f: impl Fn() + Send + Sync + 'static) {
        let _ = self.wake_ui.set(Box::new(f));
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // the thread fades out and closes its devices before it ends
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.tx.send(Cmd::Wake);
        // a CoreAudio call that hangs must not keep the app open: its end is what removes the tap
        let t0 = Instant::now();
        while !self.thread.is_finished() && t0.elapsed() < Duration::from_secs(3) {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Drops every Apply that a later Apply or Stop supersedes, e.g. a burst queued while the engine was busy.
pub fn drop_stale_applies(cmds: &mut Vec<Cmd>) {
    let last = cmds
        .iter()
        .rposition(|c| matches!(c, Cmd::Apply(_) | Cmd::Stop));
    let mut i = 0;
    cmds.retain(|c| {
        i += 1;
        !matches!(c, Cmd::Apply(_)) || last == Some(i - 1)
    });
}

/// Output devices that are loopbacks/aggregates or our own, never a sensible choice for playback.
pub fn is_virtual(name: &str) -> bool {
    name.contains("BlackHole")
        || name.contains("Multi-Output")
        || name.contains("Aggregate")
        // the driver's output, the engine's private device, and the devices of versions named CamillaTap
        || name == driver::OUTPUT_NAME
        || name.starts_with("EON EQ ")
        || name.starts_with("CamillaTap")
}

/// Playback choices: every CoreAudio output except the virtual ones.
pub fn filter_playback_devices(mut names: Vec<String>) -> Vec<String> {
    names.retain(|n| !is_virtual(n));
    names
}

/// How often running call apps are looked up again (a scan takes about 2 ms).
pub const CALL_APP_SCAN: Duration = Duration::from_secs(2);

/// The call apps to leave out of the tap; None when CoreAudio's process list can't be read.
pub fn call_apps(exclude: bool) -> Option<Vec<ObjectId>> {
    if exclude {
        tap::process_objects_by_bundle_ids(tap::CALL_APP_BUNDLE_IDS)
    } else {
        Some(Vec::new())
    }
}

impl Engine {
    pub fn set_fast_poll(&self, fast: bool) {
        if self.fast_poll.swap(fast, Ordering::Relaxed) != fast && fast {
            let _ = self.tx.send(Cmd::Wake);
        }
    }

    pub fn set_analyze(&self, on: bool) {
        if self.analyze.swap(on, Ordering::Relaxed) != on {
            let _ = self.tx.send(Cmd::Wake);
        }
    }

    pub fn start(mute: bool, exclude_call_apps: bool) -> Engine {
        // an older version that crashed can leave its public "CamillaTap Input" behind
        tap::destroy_leftovers(tap::TAP_AGGREGATE_UID, tap::TAP_AGGREGATE_NAME);
        let (tx, rx) = channel();
        let status = Arc::new(Mutex::new(Status::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let fast_poll = Arc::new(AtomicBool::new(false));
        let spectrum = Arc::new(Ring::new());
        let analyze = Arc::new(AtomicBool::new(false));
        let wake_ui = WakeUi::default();
        tx.send(Cmd::RefreshDevices).ok();
        let sh = native_run::Shared {
            status: status.clone(),
            stop: stop.clone(),
            fast_poll: fast_poll.clone(),
            analyze: analyze.clone(),
            spectrum: spectrum.clone(),
            wake_ui: wake_ui.clone(),
        };
        let thread = thread::spawn(move || native_run::run(rx, sh, mute, exclude_call_apps));
        Engine {
            tx,
            status,
            stop,
            fast_poll,
            spectrum,
            analyze,
            wake_ui,
            thread,
        }
    }
}

pub const FAST_POLL_MS: u64 = 33;
pub const SILENT_POLL_MS: u64 = 250;
const IDLE_POLL_MS: u64 = 1000;
/// After this much silence with the window open, drop from 30 Hz to 4 Hz until sound returns.
pub const SILENT_AFTER: Duration = Duration::from_secs(2);

pub fn poll_sleep(fast: bool, silent: bool) -> Duration {
    if !fast {
        Duration::from_millis(IDLE_POLL_MS)
    } else if silent {
        Duration::from_millis(SILENT_POLL_MS)
    } else {
        Duration::from_millis(FAST_POLL_MS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_newest_config_is_applied() {
        let apply = |c: &str| {
            Cmd::Apply(NativeConfig {
                output: c.into(),
                ..Default::default()
            })
        };
        let mut cmds = vec![
            apply("a"),
            Cmd::ResetClipped,
            apply("b"),
            Cmd::Stop,
            apply("c"),
            Cmd::Mute(true),
            apply("d"),
            Cmd::SetExcludeCallApps(false),
        ];
        drop_stale_applies(&mut cmds);
        assert_eq!(
            cmds,
            [
                Cmd::ResetClipped,
                Cmd::Stop,
                Cmd::Mute(true),
                apply("d"),
                Cmd::SetExcludeCallApps(false)
            ]
        );
        let mut stopped = vec![apply("a"), Cmd::RefreshDevices, Cmd::Stop];
        drop_stale_applies(&mut stopped);
        assert_eq!(stopped, [Cmd::RefreshDevices, Cmd::Stop]);
    }

    #[test]
    fn only_one_instance_holds_the_lock() {
        let dir = std::env::temp_dir().join(format!("eoneq-lock-{}", std::process::id()));
        let old = dir.join("no-old-folder");
        std::fs::create_dir_all(&dir).unwrap();
        let held = lock_instance(&dir, &old).unwrap();
        assert!(matches!(
            lock_instance(&dir, &old),
            Err(TryLockError::WouldBlock)
        ));
        drop(held);
        assert!(lock_instance(&dir, &old).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_update_takes_over_the_old_settings() {
        let root = std::env::temp_dir().join(format!("eoneq-update-{}", std::process::id()));
        let (dir, old) = (root.join("eon-eq"), root.join("camilla-tap"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("settings.json"), "old").unwrap();
        let settings = || std::fs::read_to_string(dir.join("settings.json"));

        // the old app still runs: nothing moves
        let running = File::create(old.join("tap.lock")).unwrap();
        running.try_lock().unwrap();
        assert!(matches!(
            lock_instance(&dir, &old),
            Err(TryLockError::WouldBlock)
        ));
        assert!(settings().is_err());
        drop(running);

        drop(lock_instance(&dir, &old).unwrap());
        assert_eq!(settings().unwrap(), "old");

        // settings already in the new folder win
        std::fs::write(old.join("settings.json"), "stale").unwrap();
        drop(lock_instance(&dir, &old).unwrap());
        assert_eq!(settings().unwrap(), "old");
        assert!(old.join("settings.json").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn playback_list_hides_virtual_devices() {
        let names = vec![
            "BOOM".to_string(),
            tap::TAP_AGGREGATE_NAME.to_string(),
            driver::OUTPUT_NAME.to_string(),
            "CamillaTap".to_string(),
            "EON EQ Engine".to_string(),
            "BlackHole 2ch".to_string(),
            "Multi-Output Device".to_string(),
            "Aggregate Device".to_string(),
            "MacBook Pro Speakers".to_string(),
        ];
        assert_eq!(
            filter_playback_devices(names),
            ["BOOM", "MacBook Pro Speakers"]
        );
        assert!(filter_playback_devices(Vec::new()).is_empty());
    }

    #[test]
    fn no_call_apps_are_looked_up_unless_excluded() {
        assert_eq!(call_apps(false), Some(Vec::new()));
    }

    #[test]
    fn the_engine_sleeps_longer_when_hidden_or_silent() {
        assert_eq!(poll_sleep(true, false), Duration::from_millis(FAST_POLL_MS));
        assert_eq!(
            poll_sleep(true, true),
            Duration::from_millis(SILENT_POLL_MS)
        );
        assert_eq!(
            poll_sleep(false, false),
            Duration::from_millis(IDLE_POLL_MS)
        );
    }
}
