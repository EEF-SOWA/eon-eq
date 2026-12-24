use crate::spectrum::Ring;
use crate::tap::{self, AggregateSpec, ObjectId, TapDescription, TapDevice, TccStatus};
use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::{Value, json};
use std::fs::{File, TryLockError};
use std::io::{Read, Seek, SeekFrom};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tungstenite::{Message, WebSocket};

const DEFAULT_PORT: u16 = 1235;

/// Websocket port; CAMILLA_TAP_PORT overrides it (e.g. when another engine owns the default).
pub fn port() -> u16 {
    std::env::var("CAMILLA_TAP_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(DEFAULT_PORT)
}

/// Engine log in `dir`; non-default ports get their own so two instances never share a log or pidfile.
pub fn log_path(dir: &Path, port: u16) -> PathBuf {
    if port == DEFAULT_PORT {
        dir.join("camilladsp.log")
    } else {
        dir.join(format!("camilladsp-{port}.log"))
    }
}

fn log_level(value: Option<&str>) -> &'static str {
    ["error", "warn", "info", "debug", "trace"]
        .into_iter()
        .find(|level| value.is_some_and(|v| v.eq_ignore_ascii_case(level)))
        .unwrap_or("warn")
}

/// The engine log line for one playback underrun; the one for the recovery is below the default log level.
const UNDERRUN: &str = "Playback interrupted, no data available";
const TCC_REQUIRED: &str = "Audio Capture permission is required before starting";
const EXCLUDE_FAILED: &str =
    "Couldn't exclude camilladsp from process tap; stopped to prevent feedback";
const TAP_TAKEN: &str =
    "Another CamillaTap took over the system audio; quit it and this one goes on by itself";

/// A camilladsp config and the preamp in dB its `Volume` filter reads from the Aux1 fader.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub json: String,
    pub preamp: f64,
    /// The filter's ramp time.
    pub ramp_ms: u64,
}

/// The config a reconnect or auto-restart replays.
#[derive(Debug, Clone, PartialEq)]
struct SavedConfig {
    config: Config,
    /// The engine accepted it; false while it only waited for the tap or a dead websocket.
    proven: bool,
}

/// Our live tap and the lock that keeps other CamillaTaps off it. Fields drop in order: the tap goes before the lock.
struct OwnedTap {
    /// The analyzer's reader, first so it stops before the tap it reads goes away.
    spectrum: Option<tap::SpectrumIo>,
    dev: TapDevice,
    lock: File,
}

impl OwnedTap {
    /// Forgets a tap whose ids are stale, without destroying them; the lock comes back still held.
    fn forget_dev(self) -> File {
        std::mem::forget(self.dev);
        self.lock
    }
}

/// Locks the system-wide tap for this process, whatever its port: `tap.lock` next to `sibling` (our log or pidfile).
/// Held until the file is dropped; the kernel releases it on a crash.
fn lock_tap(sibling: &Path) -> Result<File, TryLockError> {
    let file = File::create(sibling.with_file_name("tap.lock")).map_err(TryLockError::Error)?;
    file.try_lock()?;
    Ok(file)
}

/// Runs `clean` under the tap lock, or not at all while another CamillaTap holds it.
fn clean_unowned_tap(sibling: &Path, clean: impl FnOnce()) {
    if let Ok(_lock) = lock_tap(sibling) {
        clean();
    }
}

#[derive(Debug, PartialEq)]
pub enum Cmd {
    Apply(Config),
    Stop,
    Mute(bool),
    ResetClipped,
    RefreshDevices,
    SetExcludeCallApps(bool),
}

#[derive(Default, Clone)]
pub struct Status {
    pub connected: bool,
    pub state: String,
    pub stop_reason: String,
    pub load: f32,
    pub capture_rate: Option<u32>,
    pub buffer_level: Option<u64>,
    pub capture_peak: Vec<f32>,
    pub playback_peak: Vec<f32>,
    pub capture_rms: Vec<f32>,
    pub playback_rms: Vec<f32>,
    pub clipped: u64,
    /// Underruns the engine we spawned has logged since it started.
    pub underruns: u64,
    pub error: String,
    /// Set when we attached to an engine we didn't spawn: its mute, for the UI to adopt.
    pub foreign: Option<bool>,
    /// Our process tap exists, so system audio is captured (and muted at the source while camilladsp reads it).
    pub tap_active: bool,
    /// Shared, so the UI's per-frame Status clone doesn't copy every device name.
    pub playback_devices: Arc<[String]>,
}

pub struct Engine {
    pub tx: Sender<Cmd>,
    pub status: Arc<Mutex<Status>>,
    child: Arc<Mutex<Option<Child>>>,
    /// Our process tap, also dropped here on quit so system audio is never left muted.
    tap: Arc<Mutex<Option<OwnedTap>>>,
    stop: Arc<AtomicBool>,
    /// Levels at ~60 Hz while the window shows a running engine; everything at ~10 Hz otherwise.
    fast_poll: Arc<AtomicBool>,
    /// The tapped audio for the spectrum analyzer, filled while `analyze` is set and the engine runs.
    pub spectrum: Arc<Ring>,
    analyze: Arc<AtomicBool>,
}

impl Engine {
    /// Pid of the camilladsp we spawned, None while attached to someone else's.
    pub fn child_pid(&self) -> Option<i32> {
        self.child.lock().unwrap().as_ref().map(|c| c.id() as i32)
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // fade out through the engine's 400 ms mute ramp so quitting doesn't click
        let ours = self.child.lock().unwrap().is_some();
        if ours
            && self.status.lock().unwrap().state == "Running"
            && self.tx.send(Cmd::Mute(true)).is_ok()
        {
            thread::sleep(Duration::from_millis(600));
        }
        // only kill an engine we spawned; an attached one keeps running
        let mut ch = self.child.lock().unwrap();
        self.stop.store(true, Ordering::SeqCst);
        if let Some(mut c) = ch.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        drop(self.tap.lock().unwrap().take());
    }
}

/// The camilladsp v5 binary. The app keeps its own copy: one in PATH may be a v4, which speaks another protocol.
pub fn binary_path() -> PathBuf {
    crate::data_dir().join("camilladsp")
}

/// Parent pid from `ps -o ppid=,command=` output, if that process is a camilladsp we started in wait mode
/// (`camilladsp -w -p`); the app binary `camillatap` never matches.
fn engine_parent(ps: &str) -> Option<u32> {
    let (ppid, cmd) = ps.trim().split_once(' ')?;
    if cmd.contains("camilladsp -w -p") {
        ppid.parse().ok()
    } else {
        None
    }
}

/// Cleans up an engine and tap left behind by a crashed run; leaves both untouched when another CamillaTap owns them.
fn kill_orphan(pidfile: &Path) {
    let Some(pid) = std::fs::read_to_string(pidfile)
        .ok()
        .and_then(|p| p.trim().parse::<u32>().ok())
    else {
        return;
    };
    let ps = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "ppid=,command="])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    match engine_parent(&ps) {
        // reparented to launchd: the app that spawned it is gone
        Some(1) => {
            let _ = Command::new("kill").arg(pid.to_string()).status();
            thread::sleep(Duration::from_millis(300));
        }
        // another running CamillaTap owns it (e.g. the .app while `cargo run` starts): attach instead
        Some(_) => return,
        None => {}
    }
    let _ = std::fs::remove_file(pidfile);
    clean_unowned_tap(pidfile, || {
        tap::destroy_leftovers(tap::TAP_AGGREGATE_UID, tap::TAP_AGGREGATE_NAME)
    });
}

/// Underrun lines the engine appended to its log after byte `pos`, and the offset to continue from.
/// A log shorter than `pos` was truncated or replaced, so it's read from the start.
fn count_underruns(log: &Path, pos: u64) -> (u64, u64) {
    let mut buf = Vec::new();
    let mut start = pos;
    let read = std::fs::File::open(log).and_then(|mut f| {
        if f.metadata()?.len() < pos {
            start = 0;
        }
        f.seek(SeekFrom::Start(start))?;
        f.read_to_end(&mut buf)
    });
    if read.is_err() {
        return (0, pos);
    }
    // stop at the last newline: a line still being written is read whole next time
    let end = buf.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let n = String::from_utf8_lossy(&buf[..end])
        .matches(UNDERRUN)
        .count();
    (n as u64, start + end as u64)
}

/// Drops every Apply that a later Apply or Stop supersedes, e.g. a burst queued while the engine was down.
fn drop_stale_applies(cmds: &mut Vec<Cmd>) {
    let last = cmds
        .iter()
        .rposition(|c| matches!(c, Cmd::Apply(_) | Cmd::Stop));
    let mut i = 0;
    cmds.retain(|c| {
        i += 1;
        !matches!(c, Cmd::Apply(_)) || last == Some(i - 1)
    });
}

/// Folds commands queued while our engine was down into the state a reconnect replays, so a queued Stop or
/// newer Apply wins over `config`. Returns what's left to run, with a Stop first if one came last, and the
/// newest Apply, which only becomes `config` once the engine accepts it.
fn fold_queued(
    cmds: Vec<Cmd>,
    config: &mut Option<SavedConfig>,
    mute: &mut bool,
) -> (Vec<Cmd>, Option<Config>) {
    let mut rest = Vec::new();
    let mut apply = None;
    let mut stop = false;
    for c in cmds {
        match c {
            Cmd::Apply(x) => (apply, stop) = (Some(x), false),
            Cmd::Stop => (*config, apply, stop) = (None, None, true),
            Cmd::Mute(m) => *mute = m,
            other => rest.push(other),
        }
    }
    if stop {
        rest.insert(0, Cmd::Stop);
    }
    (rest, apply)
}

type Ws = WebSocket<TcpStream>;

/// Connects to a camilladsp v5; anything else on the port (a v4 rejects every command) doesn't count.
fn connect(port: u16) -> Option<Ws> {
    let stream =
        TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(300))
            .ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
    let (mut ws, _) = tungstenite::client(format!("ws://127.0.0.1:{port}"), stream).ok()?;
    call(&mut ws, json!({"command": "GetVersion"})).ok()?;
    Some(ws)
}

/// Sends one command and returns the reply's text.
fn send_text(ws: &mut Ws, msg: Message) -> Result<tungstenite::Utf8Bytes, String> {
    ws.send(msg).map_err(|e| format!("ws send: {e}"))?;
    loop {
        match ws.read().map_err(|e| format!("ws read: {e}"))? {
            Message::Text(t) => return Ok(t),
            Message::Close(_) => return Err("ws closed".into()),
            _ => {}
        }
    }
}

/// Sends one command and returns its `value`, or the engine's error text.
fn call(ws: &mut Ws, msg: Value) -> Result<Value, String> {
    parse_reply(&send_text(ws, Message::text(msg.to_string()))?)
}

#[derive(Deserialize)]
struct Reply<T> {
    /// "Ok" or the error's name.
    result: String,
    value: Option<T>,
    message: Option<String>,
}

/// The `value` of an Ok reply (the default when it has none), or the engine's error text.
fn parse_reply<T: DeserializeOwned + Default>(t: &str) -> Result<T, String> {
    let r: Reply<T> = serde_json::from_str(t).map_err(|e| format!("engine: {e}: {t}"))?;
    match (r.result.as_str(), r.message) {
        ("Ok", _) => Ok(r.value.unwrap_or_default()),
        (e, Some(m)) => Err(format!("engine: {e}: {m}")),
        (e, None) => Err(format!("engine: {e}")),
    }
}

/// Signal levels in dBFS per channel.
#[derive(Deserialize, Default, Debug, PartialEq)]
#[serde(default)]
struct Levels {
    #[serde(deserialize_with = "numbers")]
    capture_peak: Vec<f32>,
    #[serde(deserialize_with = "numbers")]
    playback_peak: Vec<f32>,
    #[serde(deserialize_with = "numbers")]
    capture_rms: Vec<f32>,
    #[serde(deserialize_with = "numbers")]
    playback_rms: Vec<f32>,
}

/// Drops nulls (how serde_json writes a non-finite level), as the old `Value` parsing did.
fn numbers<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<f32>, D::Error> {
    Ok(Vec::<Option<f32>>::deserialize(d)?
        .into_iter()
        .flatten()
        .collect())
}

/// The ~60 Hz level poll: a fixed request and a typed reply, so it allocates no JSON tree either way.
fn signal_levels(ws: &mut Ws) -> Result<Levels, String> {
    const GET_LEVELS: &str = r#"{"command":"GetSignalLevels"}"#;
    parse_reply(&send_text(
        ws,
        Message::Text(tungstenite::Utf8Bytes::from_static(GET_LEVELS)),
    )?)
}

fn optional_number<T: TryFrom<u64>>(reply: Result<Value, String>) -> Result<Option<T>, String> {
    match reply {
        Ok(v) => Ok(v.as_u64().and_then(|v| T::try_from(v).ok())),
        Err(e) if e.starts_with("ws ") => Err(e),
        Err(_) => Ok(None),
    }
}

fn diagnostics_for_state(
    state: &str,
    capture_rate: Option<u32>,
    buffer_level: Option<u64>,
) -> (Option<u32>, Option<u64>) {
    if state == "Inactive" {
        (None, None)
    } else {
        // CoreAudio reports 0 for both until the first adjust interval (2-3 s); a stalled buffer really is 0
        (
            capture_rate.filter(|&v| v != 0),
            buffer_level.filter(|&v| v != 0 || state == "Stalled"),
        )
    }
}

/// The device's sample rate changed (e.g. `{"CaptureFormatChange":44100}`). Replaying the old config
/// can't fix it when capture and playback disagree, so retrying would just loop forever.
fn is_format_change(stop_reason: &str) -> bool {
    stop_reason.contains("FormatChange")
}

/// CamillaDSP device errors leave the websocket up but the engine Inactive. Format changes are
/// excluded: they need the user to match device rates rather than a blind retry.
fn should_auto_restart(state: &str, stop_reason: &str) -> bool {
    state == "Inactive" && is_error_stop(stop_reason) && !is_format_change(stop_reason)
}

#[derive(Debug, PartialEq)]
enum PollAction {
    FormatChange,
    Retry,
    Nothing,
}

/// What a full poll does about a stopped engine. While another CamillaTap owns the tap, the stop reason is left
/// over from before the waiting config, so it's ignored.
fn poll_action(state: &str, stop_reason: &str, tap_taken: bool) -> PollAction {
    if state == "Inactive" && !tap_taken && is_format_change(stop_reason) {
        PollAction::FormatChange
    } else if should_auto_restart(state, stop_reason) || (tap_taken && state == "Inactive") {
        PollAction::Retry
    } else {
        PollAction::Nothing
    }
}

/// False for the stop reasons of an engine that is idle or finished normally.
pub fn is_error_stop(stop_reason: &str) -> bool {
    !matches!(stop_reason, "" | "None" | "Done" | "null")
}

fn device_names(v: Value) -> Vec<String> {
    // each entry is [id, name|null]
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|d| d[0].as_str().map(String::from))
        .collect()
}

/// Playback choices: every CoreAudio output except our own tap aggregate.
fn filter_playback_devices(names: Vec<String>) -> Vec<String> {
    names
        .into_iter()
        .filter(|n| n != tap::TAP_AGGREGATE_NAME)
        .collect()
}

/// What the tap leaves out: camilladsp first, then the call apps, each once.
fn exclusion_list(cdsp: ObjectId, call_apps: &[ObjectId]) -> Vec<ObjectId> {
    let mut list = vec![cdsp];
    for &p in call_apps {
        if !list.contains(&p) {
            list.push(p);
        }
    }
    list
}

/// How often running call apps are looked up again (a scan takes about 2 ms).
const CALL_APP_SCAN: Duration = Duration::from_secs(2);

fn call_apps(exclude: bool) -> Vec<ObjectId> {
    if exclude {
        tap::process_objects_by_bundle_ids(tap::CALL_APP_BUNDLE_IDS)
    } else {
        Vec::new()
    }
}

/// Public global stereo tap of everything but `exclude`, muted at the source while it's read.
fn tap_description(exclude: &[ObjectId]) -> Result<TapDescription, String> {
    let desc = TapDescription::global_excluding_muted(exclude)?;
    desc.set_private(false);
    desc.set_name(tap::TAP_AGGREGATE_NAME);
    Ok(desc)
}

/// Destroys our tap and its aggregate: system audio plays straight to the output again.
fn drop_tap(tap_slot: &Mutex<Option<OwnedTap>>, status: &Mutex<Status>) {
    drop(tap_slot.lock().unwrap().take());
    status.lock().unwrap().tap_active = false;
}

/// Rewrites the live tap's exclusions in place ('tdsc'), so it never drops out.
fn update_exclusions(
    tap_slot: &Mutex<Option<OwnedTap>>,
    cdsp: ObjectId,
    call_apps: &[ObjectId],
) -> Result<(), String> {
    let desc = tap_description(&exclusion_list(cdsp, call_apps))?;
    let slot = tap_slot.lock().unwrap();
    let dev = &slot.as_ref().ok_or("The process tap is gone")?.dev;
    desc.set_uuid(&dev.tap_uid)?;
    dev.tap.set_description(&desc)
}

/// camilladsp's CoreAudio process object, which appears once it opens its devices.
fn wait_for_process_object(pid: i32) -> Option<ObjectId> {
    let t = Instant::now();
    loop {
        if let Some(obj) = tap::process_object(pid) {
            return Some(obj);
        }
        if t.elapsed() >= Duration::from_millis(500) {
            return None;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

const CAPTURE_WAIT_TIMEOUT: Duration = Duration::from_millis(1000);
const CAPTURE_WAIT_POLL: Duration = Duration::from_millis(20);

/// Polls `probe` until it's ready; `Ok(false)` on timeout or an engine error, `Err` on quit or a dead websocket.
fn wait_until_ready<F>(
    timeout: Duration,
    poll: Duration,
    stop: &AtomicBool,
    mut probe: F,
) -> Result<bool, String>
where
    F: FnMut() -> Result<bool, String>,
{
    let t = Instant::now();
    loop {
        if stop.load(Ordering::SeqCst) {
            return Err("quitting".into());
        }
        match probe() {
            Ok(true) => return Ok(true),
            Ok(false) => {}
            Err(e) if e.starts_with("ws ") => return Err(e),
            Err(_) => return Ok(false),
        }
        let remaining = timeout.saturating_sub(t.elapsed());
        if remaining.is_zero() {
            return Ok(false);
        }
        thread::sleep(poll.min(remaining));
    }
}

/// coreaudiod shows a new aggregate to camilladsp's process a little after creating it.
fn wait_for_capture_device(w: &mut Ws, name: &str, stop: &AtomicBool) -> Result<bool, String> {
    wait_until_ready(CAPTURE_WAIT_TIMEOUT, CAPTURE_WAIT_POLL, stop, || {
        let v = call(
            w,
            json!({"command": "GetAvailableCaptureDevices", "backend": "CoreAudio"}),
        )?;
        Ok(device_names(v).iter().any(|n| n == name))
    })
}

/// The wait between a new preamp and the changed config it belongs to, whichever goes first. Everything else
/// needs no wait.
fn preamp_settle(config: &Config, prev: Option<&Config>) -> Duration {
    match prev {
        Some(p) if config.preamp != p.preamp && config.json != p.json => {
            Duration::from_millis(config.ramp_ms.min(100))
        }
        _ => Duration::ZERO,
    }
}

fn set_preamp(w: &mut Ws, preamp: f64) -> Result<Value, String> {
    // fader 1 is Aux1; Main (0) stays free for mute and the fade on quit
    call(
        w,
        json!({"command": "SetFaderVolume", "fader": 1, "value": preamp}),
    )
}

/// Preamp first: a stopped engine then starts at that level, a running one ramps to it. Only a preamp that rises
/// with changed bands goes last. Either way the old or new boost never meets the higher preamp, which would
/// overshoot and pump the limiter. A rejected config leaves `prev`'s preamp, since its bands keep playing.
fn load_config(
    w: &mut Ws,
    config: &Config,
    prev: Option<&Config>,
    stop: &AtomicBool,
) -> Result<Value, String> {
    let settle = || {
        if !stop.load(Ordering::SeqCst) {
            thread::sleep(preamp_settle(config, prev));
        }
    };
    let set_config = json!({"command": "SetConfigJson", "value": config.json});
    if prev.is_some_and(|p| config.preamp > p.preamp && config.json != p.json) {
        let r = call(w, set_config)?;
        settle();
        set_preamp(w, config.preamp)?;
        return Ok(r);
    }
    set_preamp(w, config.preamp)?;
    settle();
    let r = call(w, set_config);
    if let (Err(e), Some(p)) = (&r, prev)
        && !e.starts_with("ws ")
    {
        let _ = set_preamp(w, p.preamp);
    }
    r
}

/// Sends `config` to our engine through the process tap: refuses without Audio Capture permission, creates the
/// tap on first use and keeps camilladsp muted until it's excluded from the tap, so it can never hear itself.
#[allow(clippy::too_many_arguments)]
fn apply_tapped(
    w: &mut Ws,
    config: &Config,
    last_config: &mut Option<SavedConfig>,
    mute: bool,
    excluded_cdsp: &mut Option<ObjectId>,
    exclude_call_apps: bool,
    tap_slot: &Mutex<Option<OwnedTap>>,
    child: &Mutex<Option<Child>>,
    status: &Mutex<Status>,
    stop: &AtomicBool,
    log: &Path,
) -> Result<Value, String> {
    if tap::tcc_preflight() != TccStatus::Granted {
        drop_tap(tap_slot, status);
        *excluded_cdsp = None;
        return Err(TCC_REQUIRED.into());
    }
    // the PID is only ours when we spawned the engine; a foreign one is never tapped or touched
    let Some(pid) = child.lock().unwrap().as_ref().map(|c| c.id() as i32) else {
        drop_tap(tap_slot, status);
        *excluded_cdsp = None;
        return Err(
            "Attached to an external camilladsp; stop it so CamillaTap can manage its own engine"
                .into(),
        );
    };
    let found = tap::device_by_uid(tap::TAP_AGGREGATE_UID);
    let ours = tap_slot
        .lock()
        .unwrap()
        .as_ref()
        .map(|t| t.dev.aggregate.id);
    if ours.is_some() && found != ours {
        status.lock().unwrap().tap_active = false;
        // another copy's tap doesn't leave our camilladsp out, so it would hear itself; retried every 2 s.
        // we hold the lock, so that copy doesn't use it: keep our slot, or the retry would destroy its tap
        if found.is_some() {
            return Err(TAP_TAKEN.into());
        }
        // deleted from outside, e.g. in Audio MIDI Setup: forget it and make a new one
        drop(tap_slot.lock().unwrap().take().map(OwnedTap::forget_dev));
    }
    let created = tap_slot.lock().unwrap().is_none();
    if created {
        let lock = lock_tap(log).map_err(|e| {
            status.lock().unwrap().tap_active = false;
            match e {
                TryLockError::WouldBlock => TAP_TAKEN.to_string(),
                TryLockError::Error(e) => format!("Couldn't lock the process tap: {e}"),
            }
        })?;
        tap::destroy_leftovers(tap::TAP_AGGREGATE_UID, tap::TAP_AGGREGATE_NAME);
        let apps = call_apps(exclude_call_apps);
        let exclude = match *excluded_cdsp {
            Some(obj) => exclusion_list(obj, &apps),
            None => apps,
        };
        let dev = TapDevice::create(
            &tap_description(&exclude)?,
            &AggregateSpec {
                uid: tap::TAP_AGGREGATE_UID,
                name: tap::TAP_AGGREGATE_NAME,
                private: false,
            },
        )?;
        let mut slot = tap_slot.lock().unwrap();
        // Engine::drop may have just taken the tap; a new one must not outlive the app
        if stop.load(Ordering::SeqCst) {
            return Err("quitting".into());
        }
        *slot = Some(OwnedTap {
            spectrum: None,
            dev,
            lock,
        });
        status.lock().unwrap().tap_active = true;
    }
    // the slot lock is released here: Engine::drop needs it while we wait
    if created && let Err(e) = wait_for_capture_device(w, tap::TAP_AGGREGATE_NAME, stop) {
        drop_tap(tap_slot, status);
        return Err(e);
    }
    let excluding = excluded_cdsp.is_none();
    if excluding {
        let _ = call(w, json!({"command": "SetMute", "value": true}));
    }
    // with a new tap, `last_config` may have only waited for it: the engine's fader isn't at its preamp
    let prev = last_config.as_ref().filter(|_| !created).map(|s| &s.config);
    let r = load_config(w, config, prev, stop);
    if r.is_err() {
        if created || last_config.is_none() {
            drop_tap(tap_slot, status);
        }
        if excluding {
            let _ = call(w, json!({"command": "SetMute", "value": mute}));
        }
        return r;
    }
    if excluding {
        let excluded = wait_for_process_object(pid)
            .ok_or_else(|| "camilladsp has no CoreAudio process object".to_string())
            .and_then(|obj| {
                update_exclusions(tap_slot, obj, &call_apps(exclude_call_apps)).map(|()| obj)
            });
        match excluded {
            Ok(obj) => *excluded_cdsp = Some(obj),
            Err(_) => {
                let _ = call(w, json!({"command": "Stop"}));
                drop_tap(tap_slot, status);
                *last_config = None;
                let _ = call(w, json!({"command": "SetMute", "value": mute}));
                return Err(EXCLUDE_FAILED.into());
            }
        }
        let _ = call(w, json!({"command": "SetMute", "value": mute}));
    }
    r
}

fn is_tap_taken(r: &Result<Value, String>) -> bool {
    r.as_ref().is_err_and(|e| e == TAP_TAKEN)
}

/// Whether to replay a config later: a rejected one never is, one that didn't reach the engine is.
fn keeps_config(r: &Result<Value, String>) -> bool {
    is_tap_taken(r) || r.as_ref().map_or_else(|e| e.starts_with("ws "), |_| true)
}

/// Updates what a reconnect or auto-restart replays after `apply_tapped` answered `r` for `config`. A rejected one
/// leaves the last config, unless the engine never accepted that either.
fn record_apply(
    last_config: &mut Option<SavedConfig>,
    tap_taken: &mut bool,
    config: Config,
    r: &Result<Value, String>,
) {
    let keeps = keeps_config(r);
    if keeps {
        let proven = r.is_ok()
            || last_config
                .as_ref()
                .is_some_and(|s| s.proven && s.config == config);
        *last_config = Some(SavedConfig { config, proven });
    } else {
        last_config.take_if(|s| !s.proven);
    }
    // a websocket error says nothing about the tap, so keep waiting for it
    *tap_taken = is_tap_taken(r) || (*tap_taken && keeps && r.is_err());
}

impl Engine {
    pub fn set_fast_poll(&self, fast: bool) {
        self.fast_poll.store(fast, Ordering::Relaxed);
    }

    pub fn set_analyze(&self, on: bool) {
        self.analyze.store(on, Ordering::Relaxed);
    }

    pub fn start(port: u16, log: PathBuf, mute: bool, exclude_call_apps: bool) -> Engine {
        kill_orphan(&log.with_extension("pid"));
        let (tx, rx) = channel();
        let status = Arc::new(Mutex::new(Status::default()));
        let child = Arc::new(Mutex::new(None));
        let tap = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let fast_poll = Arc::new(AtomicBool::new(false));
        let spectrum = Arc::new(Ring::new());
        let analyze = Arc::new(AtomicBool::new(false));
        let (s, c, t, k, f) = (
            status.clone(),
            child.clone(),
            tap.clone(),
            stop.clone(),
            fast_poll.clone(),
        );
        let scope = (spectrum.clone(), analyze.clone());
        thread::spawn(move || run(port, rx, s, c, t, k, f, scope, log, mute, exclude_call_apps));
        tx.send(Cmd::RefreshDevices).ok();
        Engine {
            tx,
            status,
            child,
            tap,
            stop,
            fast_poll,
            spectrum,
            analyze,
        }
    }
}

/// Starts or stops the analyzer's reader on our tap; a failed start only means no spectrum.
fn sync_spectrum(tap_slot: &Mutex<Option<OwnedTap>>, ring: &Arc<Ring>, want: bool) {
    if let Some(t) = tap_slot.lock().unwrap().as_mut() {
        if !want {
            t.spectrum = None;
        } else if t.spectrum.is_none() {
            t.spectrum = tap::SpectrumIo::start(t.dev.aggregate.id, ring.clone()).ok();
        }
    }
}

/// (full poll, next pass) for `pass`. Fast: levels every pass (~60 Hz), everything else every 6th (~10 Hz).
/// Slow: everything every pass (~10 Hz), and the count restarts so going fast again begins with a full pass.
fn poll_step(pass: u32, fast: bool) -> (bool, u32) {
    if fast {
        (pass.is_multiple_of(6), pass.wrapping_add(1))
    } else {
        (true, 0)
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    port: u16,
    rx: Receiver<Cmd>,
    status: Arc<Mutex<Status>>,
    child: Arc<Mutex<Option<Child>>>,
    tap: Arc<Mutex<Option<OwnedTap>>>,
    stop: Arc<AtomicBool>,
    fast_poll: Arc<AtomicBool>,
    (spectrum, analyze): (Arc<Ring>, Arc<AtomicBool>),
    log: PathBuf,
    mut mute: bool,
    mut exclude_call_apps: bool,
) {
    // our camilladsp's process object once it's out of the tap; None until then and after it dies
    let mut excluded_cdsp: Option<ObjectId> = None;
    // call apps as of the last scan that changed the tap
    let mut known_call_apps: Vec<ObjectId> = Vec::new();
    let mut last_call_scan = Instant::now();
    let mut ws: Option<Ws> = None;
    let mut last_config: Option<SavedConfig> = None;
    // the last apply found another CamillaTap's tap, and the engine hasn't answered one since; it may be blank,
    // with no stop reason to retry on
    let mut tap_taken = false;
    // commands left over after a reconnect folded the rest into its replay
    let mut pending: Vec<Cmd> = Vec::new();
    let mut ours = false;
    let mut last_spawn = Instant::now() - Duration::from_secs(10);
    let mut last_restart = Instant::now() - Duration::from_secs(10);
    // an existing log belongs to an earlier run; only count what our engine appends
    let mut log_pos = std::fs::metadata(&log).map_or(0, |m| m.len());
    let mut underruns = 0;
    // see poll_step; a (re)connect resets it to 0
    let mut pass: u32 = 0;
    // state from the last full pass; camilladsp keeps reporting its last levels after Stop
    let mut running = false;
    let set_err = |e: String| status.lock().unwrap().error = e;
    let _ = tap::watch_coreaudio_restarts();
    loop {
        // the auto-restart below then makes a new tap without camilladsp in it
        if tap::COREAUDIO_RESTARTED.swap(false, Ordering::SeqCst) {
            let old = tap.lock().unwrap().take();
            if let Some(old) = old {
                // its ids may belong to someone else's devices now: destroy it by UID and name instead
                let _lock = old.forget_dev();
                tap::destroy_leftovers(tap::TAP_AGGREGATE_UID, tap::TAP_AGGREGATE_NAME);
                status.lock().unwrap().tap_active = false;
            }
            excluded_cdsp = None;
        }
        if ws.is_none() {
            // the first pass after a (re)connect is a full one
            pass = 0;
            {
                let mut st = status.lock().unwrap();
                st.connected = false;
                st.capture_rate = None;
                st.buffer_level = None;
                // no frozen levels during an outage: meters and the menu show -inf
                st.capture_peak.clear();
                st.playback_peak.clear();
                st.capture_rms.clear();
                st.playback_rms.clear();
            }
            ws = connect(port);
            match &mut ws {
                Some(w) => {
                    ours = {
                        let mut ch = child.lock().unwrap();
                        // our child may have died while a foreign engine took the port
                        if ch
                            .as_mut()
                            .and_then(|c| c.try_wait().ok().flatten())
                            .is_some()
                        {
                            *ch = None;
                            excluded_cdsp = None;
                            drop_tap(&tap, &status);
                        }
                        ch.is_some()
                    };
                    if ours {
                        let mut st = status.lock().unwrap();
                        st.connected = true;
                        st.error.clear();
                        drop(st);
                        let queued;
                        (pending, queued) =
                            fold_queued(rx.try_iter().collect(), &mut last_config, &mut mute);
                        // our (re)spawned engine starts blank: push the UI's state; the DAC knob sets the volume
                        let _ = call(w, json!({"command": "SetVolume", "value": 0.0}));
                        let _ = call(w, json!({"command": "SetMute", "value": mute}));
                        if let Some(c) = queued.or_else(|| last_config.clone().map(|s| s.config)) {
                            let r = apply_tapped(
                                w,
                                &c,
                                &mut last_config,
                                mute,
                                &mut excluded_cdsp,
                                exclude_call_apps,
                                &tap,
                                &child,
                                &status,
                                &stop,
                                &log,
                            );
                            record_apply(&mut last_config, &mut tap_taken, c, &r);
                            match r {
                                Ok(_) => {
                                    let _ = call(w, json!({"command": "ResetClippedSamples"}));
                                }
                                Err(e) => set_err(e),
                            }
                        }
                        // the poll below must not resend it right away
                        last_restart = Instant::now();
                    } else {
                        // someone else's engine: never overwrite it until the user presses Start
                        last_config = None;
                        tap_taken = false;
                        let m = call(w, json!({"command": "GetMute"}))
                            .ok()
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        mute = m;
                        underruns = 0;
                        // one lock, so the UI never sees connected without foreign
                        let mut st = status.lock().unwrap();
                        st.connected = true;
                        st.error.clear();
                        st.underruns = 0;
                        st.foreign = Some(m);
                        drop(st);
                        // commands queued for our engine before it went away mustn't reach this one
                        pending = rx
                            .try_iter()
                            .filter(|c| {
                                matches!(c, Cmd::RefreshDevices | Cmd::SetExcludeCallApps(_))
                            })
                            .collect();
                    }
                }
                None => {
                    let mut ch = child.lock().unwrap();
                    // checked under the lock so Drop can't race a respawn
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    if let Some(Ok(Some(code))) = ch.as_mut().map(|c| c.try_wait()) {
                        set_err(format!(
                            "camilladsp exited ({code}), log: {}",
                            log.display()
                        ));
                        *ch = None;
                        excluded_cdsp = None;
                        drop_tap(&tap, &status);
                    }
                    if ch.is_none() && last_spawn.elapsed() > Duration::from_secs(3) {
                        last_spawn = Instant::now();
                        match binary_path() {
                            bin if !bin.is_file() => {
                                set_err(format!("camilladsp v5 not found at {}", bin.display()))
                            }
                            bin => {
                                // keep the previous engine's log (crash, underruns) instead of truncating it;
                                // an empty one (failed spawn) must not replace it
                                let old = std::fs::metadata(&log).map_or(0, |m| m.len());
                                let kept = old > 0
                                    && std::fs::rename(&log, log.with_extension("prev.log"))
                                        .is_err();
                                // rotation failed: append, and count only what the new engine writes
                                (log_pos, underruns) = (if kept { old } else { 0 }, 0);
                                let out = if kept {
                                    std::fs::OpenOptions::new()
                                        .create(true)
                                        .append(true)
                                        .open(&log)
                                } else {
                                    std::fs::File::create(&log)
                                }
                                .ok();
                                let mut cmd = Command::new(bin);
                                let level = std::env::var("CAMILLA_TAP_LOG").ok();
                                cmd.args([
                                    "-w",
                                    "-p",
                                    &port.to_string(),
                                    "-l",
                                    log_level(level.as_deref()),
                                ])
                                .stdin(Stdio::null());
                                if let Some(f) = out {
                                    cmd.stderr(
                                        f.try_clone().map(Stdio::from).unwrap_or(Stdio::null()),
                                    )
                                    .stdout(f);
                                }
                                match cmd.spawn() {
                                    Ok(c) => {
                                        let _ = std::fs::write(
                                            log.with_extension("pid"),
                                            c.id().to_string(),
                                        );
                                        *ch = Some(c);
                                        excluded_cdsp = None;
                                        drop_tap(&tap, &status);
                                    }
                                    Err(e) => set_err(format!("spawn camilladsp: {e}")),
                                }
                            }
                        }
                    }
                    // camilladsp keeps running without a websocket when the port is taken
                    if ch.is_some() && last_spawn.elapsed() > Duration::from_secs(5) {
                        set_err(format!(
                            "No camilladsp v5 answers on port {port}; another program may be using it, log: {}",
                            log.display()
                        ));
                    }
                    drop(ch);
                    thread::sleep(Duration::from_millis(300));
                    continue;
                }
            }
        }
        let w = ws.as_mut().unwrap();
        let mut failed = false;
        let fast = fast_poll.load(Ordering::Relaxed);
        let full;
        (full, pass) = poll_step(pass, fast);
        let mut cmds = std::mem::take(&mut pending);
        cmds.extend(rx.try_iter());
        drop_stale_applies(&mut cmds);
        for cmd in cmds {
            let r = match cmd {
                Cmd::Apply(c) => {
                    let r = apply_tapped(
                        w,
                        &c,
                        &mut last_config,
                        mute,
                        &mut excluded_cdsp,
                        exclude_call_apps,
                        &tap,
                        &child,
                        &status,
                        &stop,
                        &log,
                    );
                    record_apply(&mut last_config, &mut tap_taken, c, &r);
                    if r.is_ok() {
                        // the engine never resets it on its own; the clip warning should describe these settings
                        let _ = call(w, json!({"command": "ResetClippedSamples"}));
                    }
                    last_restart = Instant::now();
                    r
                }
                Cmd::Stop => {
                    last_config = None;
                    tap_taken = false;
                    let r = call(w, json!({"command": "Stop"}));
                    drop_tap(&tap, &status);
                    r
                }
                Cmd::Mute(m) => {
                    mute = m;
                    call(w, json!({"command": "SetMute", "value": m}))
                }
                Cmd::ResetClipped => {
                    let r = call(w, json!({"command": "ResetClippedSamples"}));
                    if r.is_ok() {
                        status.lock().unwrap().clipped = 0;
                    }
                    r
                }
                Cmd::RefreshDevices => {
                    let pb = call(
                        w,
                        json!({"command": "GetAvailablePlaybackDevices", "backend": "CoreAudio"}),
                    );
                    failed |= pb.as_ref().is_err_and(|e| e.starts_with("ws "));
                    // a failed scan keeps the last list
                    if let Ok(v) = pb {
                        status.lock().unwrap().playback_devices =
                            filter_playback_devices(device_names(v)).into();
                    }
                    // a rescan says nothing about the engine, so it must not clear its error
                    continue;
                }
                Cmd::SetExcludeCallApps(v) => {
                    exclude_call_apps = v;
                    let active = tap.lock().unwrap().is_some();
                    match excluded_cdsp {
                        Some(obj) if active => {
                            update_exclusions(&tap, obj, &call_apps(v)).map(|()| Value::Null)
                        }
                        // the next tap is created with the new setting
                        _ => continue,
                    }
                }
            };
            match r {
                Ok(_) => status.lock().unwrap().error.clear(),
                Err(e) if e.starts_with("ws ") => failed = true,
                Err(e) => set_err(e),
            }
        }
        // a call app opened or quit since the last scan; a failed rewrite is retried at the next one
        if exclude_call_apps
            && last_call_scan.elapsed() >= CALL_APP_SCAN
            && let Some(obj) = excluded_cdsp
            && tap.lock().unwrap().is_some()
        {
            last_call_scan = Instant::now();
            let apps = call_apps(true);
            if apps != known_call_apps && update_exclusions(&tap, obj, &apps).is_ok() {
                known_call_apps = apps;
            }
        }
        // a foreign engine doesn't write our log
        if ours && full {
            let (n, pos) = count_underruns(&log, log_pos);
            (underruns, log_pos) = (underruns + n, pos);
        }
        let polled = (|| -> Result<Option<(String, String)>, String> {
            let levels = signal_levels(w)?;
            let state = if full {
                Some(call(w, json!({"command": "GetState"}))?)
            } else {
                None
            };
            if let Some(s) = &state {
                running = s.as_str() == Some("Running");
            }
            {
                // no channels reads as silence in the meters
                let levels = if running { levels } else { Levels::default() };
                let mut st = status.lock().unwrap();
                st.capture_peak = levels.capture_peak;
                st.playback_peak = levels.playback_peak;
                st.capture_rms = levels.capture_rms;
                st.playback_rms = levels.playback_rms;
            }
            let Some(state) = state else {
                return Ok(None);
            };
            let reason = call(w, json!({"command": "GetStopReason"}))?;
            let load = call(w, json!({"command": "GetProcessingLoad"}))?;
            let clipped = call(w, json!({"command": "GetClippedSamples"}))?;
            let capture_rate = optional_number(call(w, json!({"command": "GetCaptureRate"})))?;
            let buffer_level = optional_number(call(w, json!({"command": "GetBufferLevel"})))?;
            let state = state.as_str().unwrap_or("?");
            let (capture_rate, buffer_level) =
                diagnostics_for_state(state, capture_rate, buffer_level);
            let mut st = status.lock().unwrap();
            st.state = state.into();
            st.stop_reason = reason
                .as_str()
                .map(String::from)
                .unwrap_or_else(|| reason.to_string());
            st.load = load.as_f64().unwrap_or(0.0) as f32;
            st.capture_rate = capture_rate;
            st.buffer_level = buffer_level;
            st.clipped = clipped.as_u64().unwrap_or(0);
            st.underruns = underruns;
            Ok(Some((st.state.clone(), st.stop_reason.clone())))
        })();
        // the tap mutes the system while anyone reads it, so we only read along with a running camilladsp
        let want = analyze.load(Ordering::Relaxed) && running && !failed && polled.is_ok();
        sync_spectrum(&tap, &spectrum, want);
        if !failed
            && let Ok(Some((state, reason))) = &polled
            && poll_action(state, reason, tap_taken) == PollAction::FormatChange
        {
            // stop replaying the stale config and tell the user what to fix
            last_config = None;
            drop_tap(&tap, &status);
            set_err(format!(
                "Device sample rate changed ({reason}); set matching rates in Audio MIDI Setup, then press Start"
            ));
        } else if !failed
            && let Ok(Some((state, reason))) = &polled
            && let Some(SavedConfig { config: c, .. }) = last_config.clone()
            && poll_action(state, reason, tap_taken) == PollAction::Retry
            && last_restart.elapsed() >= Duration::from_secs(2)
        {
            last_restart = Instant::now();
            let r = apply_tapped(
                w,
                &c,
                &mut last_config,
                mute,
                &mut excluded_cdsp,
                exclude_call_apps,
                &tap,
                &child,
                &status,
                &stop,
                &log,
            );
            record_apply(&mut last_config, &mut tap_taken, c, &r);
            match r {
                Ok(_) => {
                    let _ = call(w, json!({"command": "ResetClippedSamples"}));
                    status.lock().unwrap().error.clear();
                }
                Err(e) if e.starts_with("ws ") => failed = true,
                // e.g. the USB DAC is still unplugged: show it and retry every 2 s
                Err(e) => set_err(e),
            }
        }
        if failed || polled.is_err() {
            ws = None;
            continue;
        }
        thread::sleep(Duration::from_millis(if fast { 16 } else { 100 }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const TEST_PORT: u16 = 12398;

    fn config(json: &str, preamp: f64) -> Config {
        Config {
            json: json.into(),
            preamp,
            ramp_ms: 25,
        }
    }

    /// What `load_config` sends to an engine that answers SetConfigJson with `reply`, or never when it's None.
    fn sent_by_load_config(prev: Option<&Config>, reply: Option<&'static str>) -> Vec<Value> {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let engine = thread::spawn(move || {
            let mut ws = tungstenite::accept(server.accept().unwrap().0).unwrap();
            let mut got = Vec::new();
            while let Ok(Message::Text(t)) = ws.read() {
                let msg: Value = serde_json::from_str(&t).unwrap();
                let reply = if msg["command"] == "SetConfigJson" {
                    reply
                } else {
                    Some(r#"{"result":"Ok"}"#)
                };
                got.push(msg);
                if let Some(r) = reply {
                    ws.send(Message::text(r)).unwrap();
                }
            }
            got
        });
        let mut ws = connect(port).unwrap();
        if reply.is_none() {
            let timeout = Some(Duration::from_millis(100));
            ws.get_ref().set_read_timeout(timeout).unwrap();
        }
        let r = load_config(&mut ws, &config("new", -6.5), prev, &AtomicBool::new(false));
        match reply {
            Some(t) => assert_eq!(r, parse_reply(t)),
            None => assert!(r.unwrap_err().starts_with("ws ")),
        }
        drop(ws);
        // the first one is connect's GetVersion
        engine.join().unwrap().split_off(1)
    }

    #[test]
    fn a_rejected_config_puts_the_old_preamp_back() {
        let fader = |v: f64| json!({"command": "SetFaderVolume", "fader": 1, "value": v});
        let set = json!({"command": "SetConfigJson", "value": "new"});
        let sent = vec![fader(-6.5), set.clone()];
        let ok = Some(r#"{"result":"Ok"}"#);
        let rejected = Some(r#"{"result":"ConfigValidationError","message":"bad"}"#);
        let prev = config("old", -1.0);
        assert_eq!(sent_by_load_config(Some(&prev), ok), sent);
        assert_eq!(
            sent_by_load_config(Some(&prev), rejected),
            [fader(-6.5), set, fader(-1.0)]
        );
        // nothing to go back to, or no connection to say it on
        assert_eq!(sent_by_load_config(None, rejected), sent);
        assert_eq!(sent_by_load_config(Some(&prev), None), sent);
        // same bands: the preamp goes first, up or down
        for preamp in [-1.0, -12.0] {
            assert_eq!(sent_by_load_config(Some(&config("new", preamp)), ok), sent);
        }
    }

    #[test]
    fn a_preamp_that_rises_with_new_bands_goes_last() {
        let set = json!({"command": "SetConfigJson", "value": "new"});
        let prev = config("old", -12.0);
        assert_eq!(
            sent_by_load_config(Some(&prev), Some(r#"{"result":"Ok"}"#)),
            [
                set.clone(),
                json!({"command": "SetFaderVolume", "fader": 1, "value": -6.5})
            ]
        );
        // the old bands keep playing at their own preamp
        let rejected = r#"{"result":"ConfigValidationError","message":"bad"}"#;
        assert_eq!(sent_by_load_config(Some(&prev), Some(rejected)), [set]);
    }

    #[test]
    fn only_a_new_preamp_with_new_bands_waits_for_the_ramp() {
        let prev = config("old", -3.0);
        let wait = |json, preamp, prev| preamp_settle(&config(json, preamp), prev).as_millis();
        assert_eq!(wait("new", -6.0, Some(&prev)), 25);
        assert_eq!(wait("new", 0.0, Some(&prev)), 25);
        assert_eq!(wait("old", -6.0, Some(&prev)), 0);
        assert_eq!(wait("old", 0.0, Some(&prev)), 0);
        assert_eq!(wait("new", -3.0, Some(&prev)), 0);
        assert_eq!(wait("new", -6.0, None), 0);
        let long = Config {
            ramp_ms: 171,
            ..config("new", -6.0)
        };
        assert_eq!(preamp_settle(&long, Some(&prev)).as_millis(), 100);
    }

    #[test]
    fn diagnostics_clear_when_inactive() {
        assert_eq!(
            diagnostics_for_state("Inactive", Some(48000), Some(1024)),
            (None, None)
        );
        for state in ["Starting", "Running", "Stalled"] {
            for buffer in [Some(0), Some(1024), None] {
                let expected = buffer.filter(|&v| v != 0 || state == "Stalled");
                assert_eq!(
                    diagnostics_for_state(state, Some(48000), buffer),
                    (Some(48000), expected)
                );
                assert_eq!(
                    diagnostics_for_state(state, Some(0), buffer),
                    (None, expected)
                );
            }
        }
        assert_eq!(
            diagnostics_for_state("Running", None, Some(0)),
            (None, None)
        );
        assert_eq!(
            diagnostics_for_state("Running", None, Some(1)),
            (None, Some(1))
        );
        assert_eq!(
            diagnostics_for_state("Stalled", None, Some(0)),
            (None, Some(0))
        );
    }

    #[test]
    fn auto_restart_only_after_device_errors() {
        let errors = [
            "PlaybackError",
            "CaptureError",
            r#"{"PlaybackError":"Playback device is no longer alive"}"#,
        ];
        for reason in errors {
            assert!(should_auto_restart("Inactive", reason), "{reason}");
            for state in ["Running", "Starting", "Paused", "Stalled"] {
                assert!(!should_auto_restart(state, reason), "{state} {reason}");
            }
        }
        for reason in ["", "None", "Done", "null"] {
            assert!(!should_auto_restart("Inactive", reason), "{reason}");
        }
        // a format change needs matching device rates, not a 2 s retry loop
        for reason in ["CaptureFormatChange", r#"{"CaptureFormatChange":44100}"#] {
            assert!(is_format_change(reason), "{reason}");
            assert!(!should_auto_restart("Inactive", reason), "{reason}");
        }
        assert!(!is_format_change("PlaybackError"));
    }

    #[test]
    fn optional_diagnostics_parse_numbers() {
        assert_eq!(optional_number::<u32>(Ok(json!(48000))), Ok(Some(48000)));
        assert_eq!(optional_number::<u64>(Ok(json!(1024))), Ok(Some(1024)));
        assert_eq!(optional_number::<u64>(Ok(json!(0))), Ok(Some(0)));
        assert_eq!(
            optional_number::<u32>(Ok(json!(u32::MAX as u64 + 1))),
            Ok(None)
        );
        for invalid in [Value::Null, json!("unavailable"), json!(-1), json!(1.5)] {
            assert_eq!(optional_number::<u32>(Ok(invalid.clone())), Ok(None));
            assert_eq!(optional_number::<u64>(Ok(invalid)), Ok(None));
        }
    }

    #[test]
    fn optional_diagnostics_propagate_transport_errors() {
        for error in ["ws read: timeout", "ws send: broken pipe", "ws closed"] {
            assert_eq!(optional_number::<u32>(Err(error.into())), Err(error.into()));
            assert_eq!(optional_number::<u64>(Err(error.into())), Err(error.into()));
        }
        assert_eq!(
            optional_number::<u32>(Err("engine: inactive".into())),
            Ok(None)
        );
        assert_eq!(
            optional_number::<u64>(Err("engine: starting".into())),
            Ok(None)
        );
    }

    /// Runs `wait_until_ready` with short durations; returns its result and how often it probed.
    fn wait_counting(
        stop: &AtomicBool,
        mut probe: impl FnMut() -> Result<bool, String>,
    ) -> (Result<bool, String>, u32) {
        let mut calls = 0;
        let r = wait_until_ready(
            Duration::from_millis(20),
            Duration::from_millis(5),
            stop,
            || {
                calls += 1;
                probe()
            },
        );
        (r, calls)
    }

    #[test]
    fn wait_until_ready_returns_once_ready() {
        let stop = AtomicBool::new(false);
        assert_eq!(wait_counting(&stop, || Ok(true)), (Ok(true), 1));
        // no poll delay, so a slow machine can't time out before the third probe
        let mut calls = 0;
        let r = wait_until_ready(Duration::from_secs(5), Duration::ZERO, &stop, || {
            calls += 1;
            Ok(calls == 3)
        });
        assert_eq!((r, calls), (Ok(true), 3));
    }

    #[test]
    fn wait_until_ready_times_out() {
        let t = Instant::now();
        let (r, _) = wait_counting(&AtomicBool::new(false), || Ok(false));
        assert_eq!(r, Ok(false));
        assert!(t.elapsed() >= Duration::from_millis(20));
    }

    #[test]
    fn wait_until_ready_stops_at_the_first_error() {
        let stop = AtomicBool::new(false);
        assert_eq!(
            wait_counting(&stop, || Err("ws closed".into())),
            (Err("ws closed".into()), 1)
        );
        assert_eq!(
            wait_counting(&stop, || Err("engine: unsupported".into())),
            (Ok(false), 1)
        );
    }

    #[test]
    fn wait_until_ready_quits_when_stopped() {
        let stop = AtomicBool::new(true);
        assert_eq!(
            wait_counting(&stop, || Ok(true)),
            (Err("quitting".into()), 0)
        );
        stop.store(false, Ordering::SeqCst);
        let r = wait_counting(&stop, || {
            stop.store(true, Ordering::SeqCst);
            Ok(false)
        });
        assert_eq!(r, (Err("quitting".into()), 1));
    }

    #[test]
    fn poll_cadence_is_full_every_6th_fast_pass_and_every_slow_one() {
        let mut pass = 0;
        let mut fulls = Vec::new();
        for _ in 0..13 {
            let full;
            (full, pass) = poll_step(pass, true);
            fulls.push(full);
        }
        let expect: Vec<bool> = (0..13).map(|i| i % 6 == 0).collect();
        assert_eq!(fulls, expect);
        assert_eq!(pass, 13);
        // slow passes are all full and restart the count
        assert_eq!(poll_step(pass, false), (true, 0));
        assert_eq!(poll_step(4, false), (true, 0));
        // resuming fast after a slow pass, or after a reconnect's reset to 0, starts with a full pass
        assert_eq!(poll_step(0, true), (true, 1));
        assert_eq!(poll_step(1, true), (false, 2));
    }

    #[test]
    fn signal_levels_parse_typed() {
        let ok = r#"{"reply":"GetSignalLevels","result":"Ok","value":{"playback_rms":[-20.5,-21.0],"playback_peak":[-3.0,null,-4.0],"capture_rms":[-30.0,-31.0],"capture_peak":[-6.0,-7.0]}}"#;
        assert_eq!(
            parse_reply(ok),
            Ok(Levels {
                capture_peak: vec![-6.0, -7.0],
                // a null (non-finite) level is dropped, as before
                playback_peak: vec![-3.0, -4.0],
                capture_rms: vec![-30.0, -31.0],
                playback_rms: vec![-20.5, -21.0],
            })
        );
        // an inactive engine may report no channels or no value at all
        for empty in [
            r#"{"reply":"GetSignalLevels","result":"Ok","value":{"playback_rms":[],"playback_peak":[],"capture_rms":[],"capture_peak":[]}}"#,
            r#"{"reply":"GetSignalLevels","result":"Ok","value":null}"#,
            r#"{"reply":"GetSignalLevels","result":"Ok"}"#,
        ] {
            assert_eq!(parse_reply(empty), Ok(Levels::default()), "{empty}");
        }
    }

    #[test]
    fn replies_carry_a_value_or_the_engines_error() {
        for (reply, expected) in [
            (
                r#"{"reply":"GetMute","result":"Ok","value":true}"#,
                Ok(json!(true)),
            ),
            (r#"{"reply":"Stop","result":"Ok"}"#, Ok(Value::Null)),
            (
                r#"{"reply":"SetConfigJson","result":"ConfigReadError","message":"missing field"}"#,
                Err("engine: ConfigReadError: missing field".into()),
            ),
            (
                r#"{"reply":"SetVolume","result":"InvalidValueError"}"#,
                Err("engine: InvalidValueError".into()),
            ),
        ] {
            assert_eq!(parse_reply::<Value>(reply), expected, "{reply}");
        }
        // what a v4 engine answers must fail too, but never as a transport (`ws `) error
        for bad in [r#"{"Invalid":{"error":"unknown variant"}}"#, "not json"] {
            let e = parse_reply::<Value>(bad).unwrap_err();
            assert!(!e.starts_with("ws "), "{bad}: {e}");
        }
    }

    #[test]
    fn log_level_is_case_insensitive_and_defaults_to_warn() {
        for level in ["error", "warn", "info", "debug", "trace"] {
            assert_eq!(log_level(Some(level)), level);
            assert_eq!(log_level(Some(&level.to_uppercase())), level);
        }
        for invalid in [None, Some(""), Some("off"), Some("invalid")] {
            assert_eq!(log_level(invalid), "warn");
        }
    }

    #[test]
    fn only_orphaned_engines_are_ours_to_kill() {
        let ours = "/Users/x/.local/bin/camilladsp -w -p 1235 -l warn";
        assert_eq!(engine_parent(&format!("    1 {ours}\n")), Some(1));
        assert_eq!(engine_parent(&format!(" 9789 {ours}\n")), Some(9789));
        assert_eq!(engine_parent("    1 /usr/sbin/cfprefsd agent\n"), None);
        // the app binary is camillatap and must never be taken for the engine
        assert_eq!(
            engine_parent("    1 /Applications/CamillaTap.app/Contents/MacOS/camillatap\n"),
            None
        );
        assert_eq!(engine_parent(""), None);
    }

    #[test]
    fn only_the_newest_config_is_applied() {
        let apply = |c: &str| Cmd::Apply(config(c, 0.0));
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
    fn underruns_are_counted_once_per_whole_line() {
        let log =
            std::env::temp_dir().join(format!("camillatap-underruns-{}.log", std::process::id()));
        let line = "2026-12-22 13:24:01.923363 WARN [camilladsp::coreaudio_backend::device] <src/coreaudio_backend/device.rs:818> Playback interrupted, no data available.\n";
        let other = "2026-12-22 13:24:01.933977 INFO [camilladsp::coreaudio_backend::device] <src/coreaudio_backend/device.rs:798> Restarting playback after buffer underrun.\n";
        // the last line is cut mid-word, as if camilladsp were still writing it
        let cut = line.len() - 10;
        std::fs::write(&log, format!("{other}{line}{other}{line}{}", &line[..cut])).unwrap();
        let (n, pos) = count_underruns(&log, 0);
        assert_eq!(n, 2);
        let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        std::io::Write::write_all(&mut f, &line.as_bytes()[cut..]).unwrap();
        let len = std::fs::metadata(&log).unwrap().len();
        assert_eq!(count_underruns(&log, pos), (1, len));
        assert_eq!(count_underruns(&log, len), (0, len));
        std::fs::remove_file(&log).unwrap();
        assert_eq!(count_underruns(&log, 7), (0, 7));
    }

    #[test]
    fn truncated_log_is_reread_from_the_start() {
        let log =
            std::env::temp_dir().join(format!("camillatap-truncated-{}.log", std::process::id()));
        let line = format!("{UNDERRUN}.\n");
        std::fs::write(&log, line.repeat(3)).unwrap();
        let (n, pos) = count_underruns(&log, 0);
        assert_eq!((n, pos), (3, 3 * line.len() as u64));
        // replaced by a shorter file: the old offset points past its end
        std::fs::write(&log, &line).unwrap();
        assert_eq!(count_underruns(&log, pos), (1, line.len() as u64));
        std::fs::remove_file(&log).unwrap();
    }

    #[test]
    fn log_and_pid_files_are_per_port() {
        let dir = Path::new("/data");
        let default = log_path(dir, 1235);
        assert_eq!(default, dir.join("camilladsp.log"));
        assert_eq!(default.with_extension("pid"), dir.join("camilladsp.pid"));
        assert_eq!(
            default.with_extension("prev.log"),
            dir.join("camilladsp.prev.log")
        );
        let custom = log_path(dir, 1240);
        assert_eq!(custom, dir.join("camilladsp-1240.log"));
        assert_eq!(
            custom.with_extension("pid"),
            dir.join("camilladsp-1240.pid")
        );
        assert_eq!(
            custom.with_extension("prev.log"),
            dir.join("camilladsp-1240.prev.log")
        );
    }

    /// A log path in its own directory, so parallel tests don't share a tap.lock.
    fn lock_test_log(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("camillatap-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("camilladsp.log")
    }

    #[test]
    fn tap_lock_is_shared_by_every_port_and_released_on_drop() {
        let log = lock_test_log("lock");
        let other = log_path(log.parent().unwrap(), 1240);
        let held = lock_tap(&log).unwrap();
        assert!(matches!(lock_tap(&other), Err(TryLockError::WouldBlock)));
        drop(held);
        assert!(lock_tap(&other).is_ok());
        std::fs::remove_dir_all(log.parent().unwrap()).unwrap();
    }

    #[test]
    fn leftovers_are_cleaned_only_while_nobody_owns_the_tap() {
        let log = lock_test_log("leftovers");
        let pidfile = log.with_extension("pid");
        let mut cleaned = 0;
        let held = lock_tap(&log).unwrap();
        clean_unowned_tap(&pidfile, || cleaned += 1);
        assert_eq!(cleaned, 0);
        drop(held);
        clean_unowned_tap(&pidfile, || {
            cleaned += 1;
            assert!(matches!(lock_tap(&log), Err(TryLockError::WouldBlock)));
        });
        assert_eq!(cleaned, 1);
        assert!(lock_tap(&log).is_ok());
        std::fs::remove_dir_all(log.parent().unwrap()).unwrap();
    }

    #[test]
    fn forgetting_a_stale_tap_does_not_leak_its_lock() {
        let log = lock_test_log("forget");
        // id 0 is kAudioObjectUnknown: no real device
        let stale = OwnedTap {
            spectrum: None,
            lock: lock_tap(&log).unwrap(),
            dev: TapDevice {
                aggregate: tap::AggregateGuard { id: 0 },
                tap: tap::TapGuard { id: 0 },
                tap_uid: String::new(),
            },
        };
        let lock = stale.forget_dev();
        assert!(matches!(lock_tap(&log), Err(TryLockError::WouldBlock)));
        drop(lock);
        assert!(lock_tap(&log).is_ok());
        std::fs::remove_dir_all(log.parent().unwrap()).unwrap();
    }

    #[test]
    fn waiting_for_the_tap_ignores_a_stale_stop_reason() {
        for reason in ["CaptureFormatChange", "PlaybackFormatChange"] {
            let reason = format!("{{\"{reason}\":44100}}");
            assert_eq!(poll_action("Inactive", &reason, true), PollAction::Retry);
            assert_eq!(
                poll_action("Inactive", &reason, false),
                PollAction::FormatChange
            );
        }
        assert_eq!(poll_action("Inactive", "None", true), PollAction::Retry);
        assert_eq!(poll_action("Inactive", "None", false), PollAction::Nothing);
        let error = r#"{"PlaybackError":"gone"}"#;
        assert_eq!(poll_action("Inactive", error, false), PollAction::Retry);
        assert_eq!(poll_action("Running", "None", true), PollAction::Nothing);
    }

    #[test]
    fn configs_are_kept_unless_the_engine_rejected_them() {
        assert!(keeps_config(&Ok(Value::Null)));
        assert!(keeps_config(&Err("ws closed".into())));
        assert!(keeps_config(&Err(TAP_TAKEN.into())));
        assert!(!keeps_config(&Err("ConfigValidationError".into())));
    }

    const REJECTED: Option<&str> = Some("ConfigValidationError: bad");
    const WS_CLOSED: Option<&str> = Some("ws closed");

    fn saved(json: &str, proven: bool) -> Option<SavedConfig> {
        let config = config(json, 0.0);
        Some(SavedConfig { config, proven })
    }

    /// `record_apply` on (last config, tap_taken) for `applied`, answered with `error` or Ok.
    fn recorded(
        (mut last, mut tap_taken): (Option<SavedConfig>, bool),
        applied: &str,
        error: Option<&str>,
    ) -> (Option<SavedConfig>, bool) {
        let r = error.map_or(Ok(Value::Null), |e| Err(e.into()));
        record_apply(&mut last, &mut tap_taken, config(applied, 0.0), &r);
        (last, tap_taken)
    }

    #[test]
    fn a_rejection_forgets_a_config_that_only_waited_for_the_tap() {
        let waiting = recorded((None, false), "c1", Some(TAP_TAKEN));
        assert_eq!(waiting, (saved("c1", false), true));
        // reconnect replay and poll retry send the waiting config itself, Cmd::Apply a newer one
        for applied in ["c1", "c2"] {
            let got = recorded(waiting.clone(), applied, REJECTED);
            assert_eq!(got, (None, false));
        }
        // the connection drops in between
        let undelivered = recorded(waiting, "c1", WS_CLOSED);
        assert_eq!(undelivered, (saved("c1", false), true));
        assert_eq!(recorded(undelivered, "c1", REJECTED), (None, false));
    }

    #[test]
    fn a_rejection_forgets_a_config_that_never_reached_the_engine() {
        for last in [None, saved("old", true)] {
            let undelivered = recorded((last, false), "bad", WS_CLOSED);
            assert_eq!(undelivered, (saved("bad", false), false));
            assert_eq!(recorded(undelivered, "bad", REJECTED), (None, false));
        }
    }

    #[test]
    fn a_rejection_keeps_a_config_the_engine_accepted() {
        let running = recorded((None, false), "old", None);
        assert_eq!(running, (saved("old", true), false));
        // a bad Cmd::Apply, then a retry while the USB DAC is unplugged
        assert_eq!(recorded(running.clone(), "bad", REJECTED), running);
        let unplugged = Some("DeviceError");
        assert_eq!(recorded(running.clone(), "old", unplugged), running);
        // another CamillaTap had the tap, or the connection dropped, before that retry
        for (e, tap_taken) in [(Some(TAP_TAKEN), true), (WS_CLOSED, false)] {
            let waiting = recorded(running.clone(), "old", e);
            assert_eq!(waiting, (saved("old", true), tap_taken));
            assert_eq!(recorded(waiting, "old", unplugged), running);
        }
    }

    #[test]
    fn a_failed_exclusion_leaves_no_config() {
        // apply_tapped has already cleared the last config
        for tap_taken in [false, true] {
            let got = recorded((None, tap_taken), "c", Some(EXCLUDE_FAILED));
            assert_eq!(got, (None, false));
        }
    }

    #[test]
    fn a_new_config_is_proven_only_once_the_engine_accepts_it() {
        for last in [None, saved("old", false), saved("old", true)] {
            for was in [false, true] {
                let after = |e| recorded((last.clone(), was), "new", e);
                assert_eq!(after(None), (saved("new", true), false));
                assert_eq!(after(Some(TAP_TAKEN)), (saved("new", false), true));
                assert_eq!(after(WS_CLOSED), (saved("new", false), was));
            }
        }
    }

    #[test]
    fn playback_list_hides_our_tap() {
        let names = vec![
            "BOOM".to_string(),
            tap::TAP_AGGREGATE_NAME.to_string(),
            "MacBook Pro Speakers".to_string(),
        ];
        assert_eq!(
            filter_playback_devices(names),
            ["BOOM", "MacBook Pro Speakers"]
        );
        assert!(filter_playback_devices(Vec::new()).is_empty());
    }

    #[test]
    fn exclusion_list_puts_camilladsp_first_without_duplicates() {
        assert_eq!(exclusion_list(7, &[]), [7]);
        assert_eq!(exclusion_list(7, &[3, 7, 9, 3]), [7, 3, 9]);
    }

    #[test]
    fn queued_commands_win_over_the_replayed_config() {
        let old = || saved("old", true);
        let (mut last, mut mute) = (old(), false);
        let (rest, apply) = fold_queued(
            vec![
                Cmd::RefreshDevices,
                Cmd::Apply(config("new", -6.0)),
                Cmd::SetExcludeCallApps(true),
                Cmd::ResetClipped,
                Cmd::Mute(true),
                Cmd::Stop,
            ],
            &mut last,
            &mut mute,
        );
        assert_eq!((last, apply, mute), (None, None, true));
        assert_eq!(
            rest,
            [
                Cmd::Stop,
                Cmd::RefreshDevices,
                Cmd::SetExcludeCallApps(true),
                Cmd::ResetClipped
            ]
        );
        let mut last = old();
        let (rest, apply) = fold_queued(
            vec![
                Cmd::Stop,
                Cmd::Apply(config("same", -6.0)),
                Cmd::Apply(config("same", -3.0)),
            ],
            &mut last,
            &mut mute,
        );
        // the Stop clears the old config; the newest preamp waits with its config for the engine to accept it
        assert_eq!((last, apply), (None, Some(config("same", -3.0))));
        assert!(rest.is_empty());
        let mut last = old();
        let (_, apply) = fold_queued(vec![Cmd::Apply(config("new", -6.0))], &mut last, &mut mute);
        assert_eq!((last, apply), (old(), Some(config("new", -6.0))));
    }

    /// Spawns a real camilladsp on a spare port with a silent config. Every Apply goes through the process tap,
    /// so it needs Audio Capture permission for the test binary and creates a live tap; run it only by hand.
    #[test]
    #[ignore]
    fn smoke_silent_engine() {
        let log = std::env::temp_dir().join("camillatap-smoke.log");
        let e = Engine::start(TEST_PORT, log, false, false);
        let silent = json!({
            "devices": {"samplerate": 48000, "chunksize": 1024,
                "capture": {"type": "SignalGenerator", "channels": 2, "signal": {"type": "Sine", "freq": 1000, "level": -20}},
                "playback": {"type": "File", "channels": 2, "filename": "/dev/null", "format": "S16_LE"}},
            "filters": {"g": {"type": "Gain", "parameters": {"gain": -3.0}}},
            "pipeline": [{"type": "Filter", "channels": [0, 1], "names": ["g"]}]
        });
        e.tx.send(Cmd::Apply(config(&silent.to_string(), 0.0)))
            .unwrap();
        // File playback stays in "Starting", where Status hides levels, so ask the engine itself
        let levels = || connect(TEST_PORT).and_then(|mut ws| signal_levels(&mut ws).ok());
        let t = Instant::now();
        while levels().is_none_or(|l| l.playback_peak.is_empty())
            && t.elapsed() < Duration::from_secs(8)
        {
            thread::sleep(Duration::from_millis(100));
        }
        // let the default 400 ms volume ramp settle before reading levels
        thread::sleep(Duration::from_secs(1));
        let st = e.status.lock().unwrap().clone();
        assert!(st.error.is_empty(), "{}", st.error);
        // -20 dBFS sine, -3 dB gain, 0 dB volume
        let peak = levels().unwrap().playback_peak;
        assert!(
            peak.first().is_some_and(|p| (p + 23.0).abs() < 0.5),
            "{peak:?}"
        );
        drop(e);
        thread::sleep(Duration::from_millis(300));
        assert!(
            TcpStream::connect(("127.0.0.1", TEST_PORT)).is_err(),
            "spawned engine should be killed on drop"
        );
    }

    /// Real CoreAudio path with the app's own config, muted: process tap -> default output. Needs Audio Capture
    /// permission for the test binary, so it creates a live tap; run it only by hand.
    #[test]
    #[ignore]
    fn coreaudio_config_runs() {
        let mut st = crate::eq::Settings {
            playback: crate::audio::default_output_name().expect("default output device"),
            ..Default::default()
        };
        st.bands = vec![crate::eq::Band {
            gain: 3.0,
            ..Default::default()
        }];
        let e = Engine::start(
            TEST_PORT + 1,
            std::env::temp_dir().join("camillatap-ca.log"),
            true,
            true,
        );
        e.tx.send(Cmd::Apply(config(
            &crate::eq::build_config(&st).to_string(),
            crate::eq::effective_preamp(&st),
        )))
        .unwrap();
        let tap_uid = || {
            e.tap
                .lock()
                .unwrap()
                .as_ref()
                .map(|t| t.dev.tap_uid.clone())
        };
        // runs until the engine is up on a tap other than `old`
        let runs_on_new_tap = |old: Option<String>| {
            let t = Instant::now();
            let s = loop {
                let s = e.status.lock().unwrap().clone();
                let new_tap = tap_uid().is_some_and(|uid| Some(uid) != old);
                if (s.state == "Running" && new_tap) || t.elapsed() > Duration::from_secs(8) {
                    break s;
                }
                thread::sleep(Duration::from_millis(100));
            };
            assert_ne!(tap_uid(), old);
            assert_eq!(
                s.state, "Running",
                "err={} reason={}",
                s.error, s.stop_reason
            );
            assert!(
                s.error.is_empty() && s.stop_reason == "None",
                "err={} reason={}",
                s.error,
                s.stop_reason
            );
        };
        runs_on_new_tap(None);
        // what the listener does when coreaudiod restarts
        let old = tap_uid();
        tap::COREAUDIO_RESTARTED.store(true, Ordering::SeqCst);
        runs_on_new_tap(old);
        // another copy of the app starting up deletes our tap
        let old = tap_uid();
        tap::destroy_leftovers(tap::TAP_AGGREGATE_UID, tap::TAP_AGGREGATE_NAME);
        runs_on_new_tap(old);
        // and pressing Start there puts its own in place: we wait until it's gone
        let old = tap_uid();
        tap::destroy_leftovers(tap::TAP_AGGREGATE_UID, tap::TAP_AGGREGATE_NAME);
        let other = TapDevice::create(
            &tap_description(&[]).unwrap(),
            &AggregateSpec {
                uid: tap::TAP_AGGREGATE_UID,
                name: tap::TAP_AGGREGATE_NAME,
                private: false,
            },
        )
        .unwrap();
        thread::sleep(Duration::from_secs(5));
        let s = e.status.lock().unwrap().clone();
        assert_eq!(
            (s.state.as_str(), s.error.as_str()),
            ("Inactive", TAP_TAKEN)
        );
        drop(other);
        runs_on_new_tap(old);
    }
}
