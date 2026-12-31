use crate::driver;
use crate::eq::Band;
use crate::native_run::{self, Shared};
use crate::tap::{self, ObjectId};
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

pub const TCC_REQUIRED: &str = "Audio Capture permission is required before starting";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct NativeConfig {
    pub output: String,
    pub rate: u32,
    pub buffer: u32,
    pub daw_buffer: u32,
    pub bands: Vec<Band>,
    pub preamp: f64,
    pub auto_preamp: bool,
    /// Drop the bands but keep the auto/preamp level matched.
    pub bypass: bool,
    /// Through EON EQ.driver when it can be used.
    pub low_latency: bool,
}

pub type WakeUi = Arc<OnceLock<Box<dyn Fn() + Send + Sync>>>;

/// Makes this the only running EON EQ, through `tap.lock` in `dir`. Held until the file is dropped; the kernel
/// releases it on a crash.
pub fn lock_instance(dir: &Path) -> Result<File, TryLockError> {
    let file = File::create(dir.join("tap.lock")).map_err(TryLockError::Error)?;
    file.try_lock()?;
    Ok(file)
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
    /// Nothing plays, so the devices are closed until something does.
    pub resting: bool,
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
    /// Buffer was raised for a running DAW.
    pub daw_buffer_active: bool,
    /// Shared, so the UI's per-frame Status clone doesn't copy every device name.
    pub playback_devices: Arc<[String]>,
}

pub struct Engine {
    pub tx: Sender<Cmd>,
    pub sh: Shared,
    thread: thread::JoinHandle<()>,
}

impl Engine {
    pub fn set_wake_ui(&self, f: impl Fn() + Send + Sync + 'static) {
        let _ = self.sh.wake_ui.set(Box::new(f));
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // the thread fades out and closes its devices before it ends
        self.sh.stop.store(true, Ordering::SeqCst);
        let _ = self.tx.send(Cmd::Wake);
        // a CoreAudio call that hangs must not keep the app open: its end is what removes the tap
        let t0 = Instant::now();
        while !self.thread.is_finished() && t0.elapsed() < Duration::from_secs(3) {
            thread::sleep(Duration::from_millis(10));
        }
        // a mute of the output would stay after the app is gone
        if !self.thread.is_finished()
            && let Ok(mut gap) = self.sh.gap_mutes.try_lock()
        {
            gap.release(None);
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
        // the driver's output and the engine's private device
        || name == driver::OUTPUT_NAME
        || name.starts_with("EON EQ ")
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
        if self.sh.fast_poll.swap(fast, Ordering::Relaxed) != fast && fast {
            let _ = self.tx.send(Cmd::Wake);
        }
    }

    pub fn set_analyze(&self, on: bool) {
        if self.sh.analyze.swap(on, Ordering::Relaxed) != on {
            let _ = self.tx.send(Cmd::Wake);
        }
    }

    /// `gap_file` remembers the outputs muted for the app, see `GapMutes`.
    pub fn start(mute: bool, exclude_call_apps: bool, gap_file: PathBuf) -> Engine {
        let (tx, rx) = channel();
        tx.send(Cmd::RefreshDevices).ok();
        let sh = Shared::new();
        *sh.gap_mutes.lock().unwrap() = driver::GapMutes::load(gap_file);
        let shared = sh.clone();
        let thread = thread::spawn(move || native_run::run(rx, shared, mute, exclude_call_apps));
        Engine { tx, sh, thread }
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
        std::fs::create_dir_all(&dir).unwrap();
        let held = lock_instance(&dir).unwrap();
        assert!(matches!(lock_instance(&dir), Err(TryLockError::WouldBlock)));
        drop(held);
        assert!(lock_instance(&dir).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn playback_list_hides_virtual_devices() {
        let names = vec![
            "DAC".to_string(),
            driver::OUTPUT_NAME.to_string(),
            "EON EQ Engine".to_string(),
            "BlackHole 2ch".to_string(),
            "Multi-Output Device".to_string(),
            "Aggregate Device".to_string(),
            "MacBook Pro Speakers".to_string(),
        ];
        assert_eq!(
            filter_playback_devices(names),
            ["DAC", "MacBook Pro Speakers"]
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
