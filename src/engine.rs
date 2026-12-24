use crate::driver;
use crate::eq::Band;
use crate::native_run;
use crate::spectrum::Ring;
use crate::tap::{self, AggregateSpec, ObjectId, TapDescription, TapDevice, TccStatus};
use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::{Value, json};
use std::fs::{File, TryLockError};
use std::io::{Read, Seek, SeekFrom};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use tungstenite::{Message, WebSocket};

fn log_level(value: Option<&str>) -> &'static str {
    ["error", "warn", "info", "debug", "trace"]
        .into_iter()
        .find(|level| value.is_some_and(|v| v.eq_ignore_ascii_case(level)))
        .unwrap_or("warn")
}

/// The engine log line for one playback underrun; the one for the recovery is below the default log level.
const UNDERRUN: &str = "Playback interrupted, no data available";
pub const TCC_REQUIRED: &str = "Audio Capture permission is required before starting";
const EXCLUDE_FAILED: &str =
    "Couldn't exclude camilladsp from process tap; not started to prevent feedback";

/// A camilladsp config and the preamp in dB its `Volume` filter reads from the Aux1 fader.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub json: String,
    pub preamp: f64,
    /// The filter's ramp time.
    pub ramp_ms: u64,
    /// The same settings for the native engine.
    pub native: NativeConfig,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct NativeConfig {
    pub output: String,
    pub rate: u32,
    pub buffer: u32,
    pub bands: Vec<Band>,
    pub preamp: f64,
    pub limiter: bool,
    /// Through CamillaTap.driver when it can be used.
    pub low_latency: bool,
}

pub type WakeUi = Arc<OnceLock<Box<dyn Fn() + Send + Sync>>>;

/// The config a reconnect or auto-restart replays.
#[derive(Debug, Clone, PartialEq)]
struct SavedConfig {
    config: Config,
    /// The engine accepted it; false when the websocket died before it answered.
    proven: bool,
}

/// Our live tap.
struct OwnedTap {
    /// The analyzer's reader, on a tap of its own.
    spectrum: Option<tap::SpectrumIo>,
    dev: TapDevice,
    /// Our camilladsp's process object, always left out of the tap.
    cdsp: ObjectId,
    /// Call apps currently left out too.
    call_apps: Vec<ObjectId>,
}

impl OwnedTap {
    /// Forgets a tap whose ids are stale, without destroying them.
    fn forget_dev(self) {
        if let Some(s) = self.spectrum {
            s.forget_dev();
        }
        std::mem::forget(self.dev);
    }
}

/// Makes this the only running CamillaTap: `tap.lock` in `dir`, which older versions lock while they own the tap.
/// Held until the file is dropped; the kernel releases it on a crash.
pub fn lock_instance(dir: &Path) -> Result<File, TryLockError> {
    let file = File::create(dir.join("tap.lock")).map_err(TryLockError::Error)?;
    file.try_lock()?;
    Ok(file)
}

#[derive(Debug, PartialEq)]
pub enum Cmd {
    Apply(Config),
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
    /// Our process tap exists, so system audio is captured (and muted at the source while camilladsp reads it).
    pub tap_active: bool,
    /// What the low latency path is doing, for the settings window; empty when it's off.
    pub low_latency: &'static str,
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
    /// Levels at ~30 Hz while the window shows active audio; ~1 Hz while hidden/stopped.
    fast_poll: Arc<AtomicBool>,
    /// The tapped audio for the spectrum analyzer, filled while `analyze` is set and the engine runs.
    pub spectrum: Arc<Ring>,
    analyze: Arc<AtomicBool>,
    /// Wakes the UI when engine state or audio activity changes while the UI is sleeping.
    wake_ui: WakeUi,
    /// The native engine's thread, None with camilladsp.
    native: Option<thread::JoinHandle<()>>,
}

impl Engine {
    /// Pid of the camilladsp we spawned, None while there is none.
    pub fn child_pid(&self) -> Option<i32> {
        self.child.lock().unwrap().as_ref().map(|c| c.id() as i32)
    }

    /// Outlives the engine, so its replacement can wake the same UI.
    pub fn wake_ui(&self) -> WakeUi {
        self.wake_ui.clone()
    }

    pub fn set_wake_ui(&self, f: impl Fn() + Send + Sync + 'static) {
        let _ = self.wake_ui.set(Box::new(f));
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if let Some(t) = self.native.take() {
            // the thread fades out and closes its devices before it ends
            self.stop.store(true, Ordering::SeqCst);
            let _ = self.tx.send(Cmd::Wake);
            // a CoreAudio call that hangs must not keep the app open: its end is what removes the tap
            let t0 = Instant::now();
            while !t.is_finished() && t0.elapsed() < Duration::from_secs(3) {
                thread::sleep(Duration::from_millis(10));
            }
            return;
        }
        // fade out through the engine's 400 ms mute ramp so quitting doesn't click
        let alive = self.child.lock().unwrap().is_some();
        if alive
            && self.status.lock().unwrap().state == "Running"
            && self.tx.send(Cmd::Mute(true)).is_ok()
        {
            thread::sleep(Duration::from_millis(600));
        }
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

/// Cleans up an engine and tap left behind by a crashed run.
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
        // an older version is running: it only locks us out while it owns the tap
        Some(_) => return,
        None => {}
    }
    let _ = std::fs::remove_file(pidfile);
    tap::destroy_leftovers(tap::TAP_AGGREGATE_UID, tap::TAP_AGGREGATE_NAME);
}

/// Underrun lines the engine appended to its log after byte `pos`, and the offset to continue from.
/// A log shorter than `pos` was truncated or replaced, so it's read from the start.
fn count_underruns(log: &Path, pos: u64) -> (u64, u64) {
    // skip open+read when nothing was appended (the common case)
    let Ok(meta) = std::fs::metadata(log) else {
        return (0, pos);
    };
    let len = meta.len();
    if len == pos {
        return (0, pos);
    }
    let mut buf = Vec::new();
    let start = if len < pos { 0 } else { pos };
    let read = std::fs::File::open(log).and_then(|mut f| {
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
            Cmd::Wake => {}
            other => rest.push(other),
        }
    }
    if stop {
        rest.insert(0, Cmd::Stop);
    }
    (rest, apply)
}

/// Whether a successful `cmd` takes the engine's error off the screen; these two say nothing about it.
fn clears_error(cmd: &Cmd) -> bool {
    !matches!(cmd, Cmd::Mute(_) | Cmd::ResetClipped | Cmd::Wake)
}

/// A loopback port nobody listens on right now.
fn free_port() -> std::io::Result<u16> {
    Ok(TcpListener::bind(("127.0.0.1", 0))?.local_addr()?.port())
}

/// Starts camilladsp on a new free port. Returns it with the port and the size `log` had before its first line.
fn spawn_engine(log: &Path) -> Result<(Child, u16, u64), String> {
    let bin = binary_path();
    if !bin.is_file() {
        return Err(format!("camilladsp v5 not found at {}", bin.display()));
    }
    let port = free_port().map_err(|e| format!("No free port for camilladsp: {e}"))?;
    // keep the previous engine's log (crash, underruns) instead of truncating it;
    // an empty one (failed spawn) must not replace it
    let old = std::fs::metadata(log).map_or(0, |m| m.len());
    let kept = old > 0 && std::fs::rename(log, log.with_extension("prev.log")).is_err();
    // rotation failed: append, and count only what the new engine writes
    let (out, log_pos) = if kept {
        (File::options().append(true).open(log), old)
    } else {
        (File::create(log), 0)
    };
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
    if let Ok(f) = out {
        cmd.stderr(f.try_clone().map(Stdio::from).unwrap_or(Stdio::null()))
            .stdout(f);
    }
    let child = cmd.spawn().map_err(|e| format!("spawn camilladsp: {e}"))?;
    let _ = std::fs::write(log.with_extension("pid"), child.id().to_string());
    Ok((child, port, log_pos))
}

type Ws = WebSocket<TcpStream>;

/// Connects to a camilladsp v5; anything else on the port (a v4 rejects every command) doesn't count.
fn connect(port: u16) -> Option<Ws> {
    let stream =
        TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(300))
            .ok()?;
    let _ = stream.set_nodelay(true);
    stream.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
    let (mut ws, _) = tungstenite::client(format!("ws://127.0.0.1:{port}"), stream).ok()?;
    call(&mut ws, json!({"command": "GetVersion"})).ok()?;
    Some(ws)
}

/// Reads the next text reply from `ws`, ignoring pings/pongs.
fn read_text(ws: &mut Ws) -> Result<tungstenite::Utf8Bytes, String> {
    loop {
        match ws.read().map_err(|e| format!("ws read: {e}"))? {
            Message::Text(t) => return Ok(t),
            Message::Close(_) => return Err("ws closed".into()),
            _ => {}
        }
    }
}

/// Sends one command and returns the reply's text.
fn send_text(ws: &mut Ws, msg: Message) -> Result<tungstenite::Utf8Bytes, String> {
    ws.send(msg).map_err(|e| format!("ws send: {e}"))?;
    read_text(ws)
}

/// Sends a batch of static commands in one TCP flush and returns their replies in order.
fn send_pipeline<const M: usize>(
    ws: &mut Ws,
    cmds: [&'static str; M],
) -> Result<[tungstenite::Utf8Bytes; M], String> {
    for cmd in cmds {
        ws.write(Message::Text(tungstenite::Utf8Bytes::from_static(cmd)))
            .map_err(|e| format!("ws send: {e}"))?;
    }
    ws.flush().map_err(|e| format!("ws send: {e}"))?;
    let mut out = Vec::with_capacity(M);
    for _ in 0..M {
        out.push(read_text(ws)?);
    }
    Ok(out.try_into().unwrap())
}

const CMD_LEVELS: &str = r#"{"command":"GetSignalLevels"}"#;
const CMD_STATE: &str = r#"{"command":"GetState"}"#;
const CMD_STOP_REASON: &str = r#"{"command":"GetStopReason"}"#;
const CMD_LOAD: &str = r#"{"command":"GetProcessingLoad"}"#;
const CMD_CLIPPED: &str = r#"{"command":"GetClippedSamples"}"#;
const CMD_CAPTURE_RATE: &str = r#"{"command":"GetCaptureRate"}"#;
const CMD_BUFFER_LEVEL: &str = r#"{"command":"GetBufferLevel"}"#;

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

/// The fast level poll: a fixed request and a typed reply, so it allocates no JSON tree either way.
fn signal_levels(ws: &mut Ws) -> Result<Levels, String> {
    parse_reply(&send_text(
        ws,
        Message::Text(tungstenite::Utf8Bytes::from_static(CMD_LEVELS)),
    )?)
}

fn levels_audible(levels: &Levels) -> bool {
    levels
        .capture_peak
        .iter()
        .chain(&levels.playback_peak)
        .any(|&p| p > -60.0)
}

fn copy_vec(dst: &mut Vec<f32>, src: &[f32]) {
    dst.clear();
    dst.extend_from_slice(src);
}

fn set_str(dst: &mut String, src: &str) -> bool {
    if dst == src {
        return false;
    }
    dst.clear();
    dst.push_str(src);
    true
}

fn parse_stop_reason(reply: &str) -> Result<String, String> {
    let v: Value = parse_reply(reply)?;
    Ok(v.as_str()
        .map(String::from)
        .unwrap_or_else(|| v.to_string()))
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
pub fn is_format_change(stop_reason: &str) -> bool {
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

/// What a full poll does about a stopped engine; `failed` is whether the last apply did.
fn poll_action(state: &str, stop_reason: &str, failed: bool) -> PollAction {
    if state == "Inactive" && is_format_change(stop_reason) {
        PollAction::FormatChange
    } else if should_auto_restart(state, stop_reason) || (failed && state == "Inactive") {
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
pub fn filter_playback_devices(names: Vec<String>) -> Vec<String> {
    names
        .into_iter()
        // the driver's output, "CamillaTap Input", and the native engine's private device
        .filter(|n| n != driver::OUTPUT_NAME && !n.starts_with("CamillaTap "))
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
pub const CALL_APP_SCAN: Duration = Duration::from_secs(2);

pub fn call_apps(exclude: bool) -> Vec<ObjectId> {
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

/// Rewrites the live tap's excluded call apps in place ('tdsc'), so it never drops out.
fn update_call_apps(
    tap_slot: &Mutex<Option<OwnedTap>>,
    call_apps: Vec<ObjectId>,
) -> Result<(), String> {
    let mut slot = tap_slot.lock().unwrap();
    let owned = slot.as_mut().ok_or("The process tap is gone")?;
    if owned.call_apps == call_apps {
        return Ok(());
    }
    let desc = tap_description(&exclusion_list(owned.cdsp, &call_apps))?;
    desc.set_uuid(&owned.dev.tap_uid)?;
    owned.dev.tap.set_description(&desc)?;
    owned.call_apps = call_apps;
    // sync_spectrum starts it again with the new exclusions
    owned.spectrum = None;
    Ok(())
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

/// Applies configs through the process tap; the engine loop owns it.
struct Applier {
    /// What a reconnect or auto-restart replays.
    last_config: Option<SavedConfig>,
    /// The last apply failed, so a stopped engine may have no stop reason to retry on.
    failed: bool,
    mute: bool,
    exclude_call_apps: bool,
    tap: Arc<Mutex<Option<OwnedTap>>>,
    child: Arc<Mutex<Option<Child>>>,
    status: Arc<Mutex<Status>>,
    stop: Arc<AtomicBool>,
}

impl Applier {
    /// Sends `config` to the engine and remembers it for a replay.
    fn apply(&mut self, w: &mut Ws, config: Config) -> Result<Value, String> {
        let r = self.apply_tapped(w, &config);
        record_apply(&mut self.last_config, config, &r);
        self.failed = r.is_err();
        if r.is_ok() {
            // the engine never resets it on its own; the clip warning should describe these settings
            let _ = call(w, json!({"command": "ResetClippedSamples"}));
        }
        r
    }

    /// Sends `config` to our engine through the process tap: refuses without Audio Capture permission, creates the
    /// tap on first use, with camilladsp left out from the start so it can never hear itself.
    fn apply_tapped(&mut self, w: &mut Ws, config: &Config) -> Result<Value, String> {
        if tap::tcc_preflight() != TccStatus::Granted {
            drop_tap(&self.tap, &self.status);
            return Err(TCC_REQUIRED.into());
        }
        // only Engine::drop takes the child while its websocket is up
        let Some(pid) = self.child.lock().unwrap().as_ref().map(|c| c.id() as i32) else {
            return Err("quitting".into());
        };
        let found = tap::device_by_uid(tap::TAP_AGGREGATE_UID);
        let ours = self
            .tap
            .lock()
            .unwrap()
            .as_ref()
            .map(|t| t.dev.aggregate.id);
        if ours.is_some() && found != ours {
            self.status.lock().unwrap().tap_active = false;
            // deleted from outside, e.g. in Audio MIDI Setup: forget it and make a new one
            if let Some(old) = self.tap.lock().unwrap().take() {
                old.forget_dev();
            }
        }
        let created = self.tap.lock().unwrap().is_none();
        if created {
            // the native engine may still be closing
            driver::wait_until_gone();
            tap::destroy_leftovers(tap::TAP_AGGREGATE_UID, tap::TAP_AGGREGATE_NAME);
            let apps = call_apps(self.exclude_call_apps);
            // listing devices is what gives camilladsp its CoreAudio process object
            call(
                w,
                json!({"command": "GetAvailableCaptureDevices", "backend": "CoreAudio"}),
            )?;
            let cdsp = tap::process_object(pid).ok_or(EXCLUDE_FAILED)?;
            let dev = TapDevice::create(
                &tap_description(&exclusion_list(cdsp, &apps))?,
                &AggregateSpec {
                    uid: tap::TAP_AGGREGATE_UID,
                    name: tap::TAP_AGGREGATE_NAME,
                    private: false,
                    output_uid: None,
                },
            )?;
            let mut slot = self.tap.lock().unwrap();
            // Engine::drop may have just taken the tap; a new one must not outlive the app
            if self.stop.load(Ordering::SeqCst) {
                return Err("quitting".into());
            }
            *slot = Some(OwnedTap {
                spectrum: None,
                dev,
                cdsp,
                call_apps: apps,
            });
            self.status.lock().unwrap().tap_active = true;
        }
        // the slot lock is released here: Engine::drop needs it while we wait
        if created && let Err(e) = wait_for_capture_device(w, tap::TAP_AGGREGATE_NAME, &self.stop) {
            drop_tap(&self.tap, &self.status);
            return Err(e);
        }
        thread::sleep(tap::default_output_settle());
        // a new tap mostly comes with a new engine, whose fader isn't at the last config's preamp
        let prev = self
            .last_config
            .as_ref()
            .filter(|_| !created)
            .map(|s| &s.config);
        let r = load_config(w, config, prev, &self.stop);
        if r.is_err() && (created || self.last_config.is_none()) {
            drop_tap(&self.tap, &self.status);
        }
        r
    }
}

/// Whether to replay a config later: a rejected one never is, one that didn't reach the engine is.
fn keeps_config(r: &Result<Value, String>) -> bool {
    r.as_ref().map_or_else(|e| e.starts_with("ws "), |_| true)
}

/// Updates what a reconnect or auto-restart replays after `apply_tapped` answered `r` for `config`. A rejected one
/// leaves the last config, unless the engine never accepted that either.
fn record_apply(last_config: &mut Option<SavedConfig>, config: Config, r: &Result<Value, String>) {
    if keeps_config(r) {
        let proven = r.is_ok()
            || last_config
                .as_ref()
                .is_some_and(|s| s.proven && s.config == config);
        *last_config = Some(SavedConfig { config, proven });
    } else {
        last_config.take_if(|s| !s.proven);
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

    /// `native` runs the EQ in this process instead of in a camilladsp.
    pub fn start(
        log: PathBuf,
        mute: bool,
        exclude_call_apps: bool,
        native: bool,
        wake_ui: WakeUi,
    ) -> Engine {
        kill_orphan(&log.with_extension("pid"));
        let (tx, rx) = channel();
        let status = Arc::new(Mutex::new(Status::default()));
        let child = Arc::new(Mutex::new(None));
        let tap = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let fast_poll = Arc::new(AtomicBool::new(false));
        let spectrum = Arc::new(Ring::new());
        let analyze = Arc::new(AtomicBool::new(false));
        tx.send(Cmd::RefreshDevices).ok();
        if native {
            let sh = native_run::Shared {
                status: status.clone(),
                stop: stop.clone(),
                fast_poll: fast_poll.clone(),
                analyze: analyze.clone(),
                spectrum: spectrum.clone(),
                wake_ui: wake_ui.clone(),
            };
            let t = thread::spawn(move || native_run::run(rx, sh, mute, exclude_call_apps));
            return Engine {
                tx,
                status,
                child,
                tap,
                stop,
                fast_poll,
                spectrum,
                analyze,
                wake_ui,
                native: Some(t),
            };
        }
        let applier = Applier {
            last_config: None,
            failed: false,
            mute,
            exclude_call_apps,
            tap: tap.clone(),
            child: child.clone(),
            status: status.clone(),
            stop: stop.clone(),
        };
        let f = fast_poll.clone();
        let scope = (spectrum.clone(), analyze.clone());
        let wake = wake_ui.clone();
        thread::spawn(move || run(rx, applier, f, scope, wake, log));
        Engine {
            tx,
            status,
            child,
            tap,
            stop,
            fast_poll,
            spectrum,
            analyze,
            wake_ui,
            native: None,
        }
    }
}

/// Starts or stops the analyzer's reader, which leaves out what our tap does; a failed start only means no spectrum.
/// `may_start` is only set on full polls, so a start that keeps failing isn't retried at 30 Hz.
fn sync_spectrum(
    tap_slot: &Mutex<Option<OwnedTap>>,
    ring: &Arc<Ring>,
    want: bool,
    may_start: bool,
) {
    if let Some(t) = tap_slot.lock().unwrap().as_mut() {
        if !want {
            t.spectrum = None;
        } else if may_start && t.spectrum.is_none() {
            let exclude = exclusion_list(t.cdsp, &t.call_apps);
            t.spectrum = tap::SpectrumIo::start(&exclude, ring.clone()).ok();
        }
    }
}

/// How long camilladsp may report Running without any IO before it counts as hung.
const IO_STALL: Duration = Duration::from_secs(3);

pub const FAST_POLL_MS: u64 = 33;
pub const SILENT_POLL_MS: u64 = 250;
const IDLE_POLL_MS: u64 = 1000;
/// Full diagnostics every 15th fast pass (~2 Hz at 33 ms); slow passes are always full.
const FAST_FULL_EVERY: u32 = 15;
/// After this much silence with the window open, drop from 30 Hz to 4 Hz until sound returns.
pub const SILENT_AFTER: Duration = Duration::from_secs(2);

/// (full poll, next pass) for `pass`. Fast: levels every pass (~30 Hz), everything else every 15th (~2 Hz).
/// Slow: everything every pass (1 Hz hidden, 4 Hz silent), and the count restarts so going fast begins with a full pass.
fn poll_step(pass: u32, fast: bool) -> (bool, u32) {
    if fast {
        (pass.is_multiple_of(FAST_FULL_EVERY), pass.wrapping_add(1))
    } else {
        (true, 0)
    }
}

pub fn poll_sleep(fast: bool, silent: bool) -> Duration {
    if !fast {
        Duration::from_millis(IDLE_POLL_MS)
    } else if silent {
        Duration::from_millis(SILENT_POLL_MS)
    } else {
        Duration::from_millis(FAST_POLL_MS)
    }
}

fn run(
    rx: Receiver<Cmd>,
    mut a: Applier,
    fast_poll: Arc<AtomicBool>,
    (spectrum, analyze): (Arc<Ring>, Arc<AtomicBool>),
    wake_ui: Arc<OnceLock<Box<dyn Fn() + Send + Sync>>>,
    log: PathBuf,
) {
    let status = a.status.clone();
    let notify_ui = || {
        if let Some(f) = wake_ui.get() {
            f();
        }
    };
    let mut last_call_scan = Instant::now();
    let mut ws: Option<Ws> = None;
    // of the engine we spawned last
    let mut port: Option<u16> = None;
    // commands left over after a reconnect folded the rest into its replay
    let mut pending: Vec<Cmd> = Vec::new();
    let mut last_spawn = Instant::now() - Duration::from_secs(10);
    // when the engine was spawned or its websocket broke
    let mut silent_since = Instant::now();
    let mut last_restart = Instant::now() - Duration::from_secs(10);
    // when a running camilladsp last really did IO
    let mut io_alive = Instant::now();
    // when audio was last above -60 dBFS, so a silent open window drops to 4 Hz polling
    let mut last_audible = Instant::now();
    // whether the previous poll saw audio above -60 dBFS, so any silence->audio transition wakes the UI at once
    let mut prev_audible = false;
    // an existing log belongs to an earlier run; only count what our engine appends
    let mut log_pos = std::fs::metadata(&log).map_or(0, |m| m.len());
    let mut underruns = 0;
    // see poll_step; a (re)connect or Apply/Stop resets it to 0
    let mut pass: u32 = 0;
    // state from the last full pass; camilladsp keeps reporting its last levels after Stop
    let mut running = false;
    let set_err = |e: String| {
        status.lock().unwrap().error = e;
        notify_ui();
    };
    let _ = tap::watch_coreaudio_restarts();
    let process_watch_ok = tap::watch_process_list().is_ok();
    loop {
        // the auto-restart below then makes a new tap without camilladsp in it
        if tap::COREAUDIO_RESTARTED.swap(false, Ordering::SeqCst) {
            let old = a.tap.lock().unwrap().take();
            if let Some(old) = old {
                // its ids may belong to someone else's devices now: destroy it by UID and name instead
                old.forget_dev();
                tap::destroy_leftovers(tap::TAP_AGGREGATE_UID, tap::TAP_AGGREGATE_NAME);
                status.lock().unwrap().tap_active = false;
            }
        }
        if ws.is_none() {
            // the first pass after a (re)connect is a full one
            pass = 0;
            running = false;
            prev_audible = false;
            io_alive = Instant::now();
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
            notify_ui();
            ws = port.and_then(connect);
            match &mut ws {
                Some(w) => {
                    let mut st = status.lock().unwrap();
                    st.connected = true;
                    st.error.clear();
                    drop(st);
                    notify_ui();
                    let queued;
                    (pending, queued) =
                        fold_queued(rx.try_iter().collect(), &mut a.last_config, &mut a.mute);
                    // our (re)spawned engine starts blank: push the UI's state; the DAC knob sets the volume
                    let _ = call(w, json!({"command": "SetVolume", "value": 0.0}));
                    let _ = call(w, json!({"command": "SetMute", "value": a.mute}));
                    if let Some(c) = queued.or_else(|| a.last_config.clone().map(|s| s.config))
                        && let Err(e) = a.apply(w, c)
                    {
                        set_err(e);
                    }
                    // the poll below must not resend it right away
                    last_restart = Instant::now();
                }
                None => {
                    let mut ch = a.child.lock().unwrap();
                    // checked under the lock so Drop can't race a respawn
                    if a.stop.load(Ordering::SeqCst) {
                        return;
                    }
                    if let Some(c) = ch.as_mut() {
                        let gone = match c.try_wait() {
                            Ok(Some(code)) => Some(format!("camilladsp exited ({code})")),
                            // it keeps running without a websocket when another program took its port first
                            _ if silent_since.elapsed() > Duration::from_secs(5) => {
                                let _ = c.kill();
                                let _ = c.wait();
                                Some("camilladsp v5 didn't answer, restarting it".into())
                            }
                            _ => None,
                        };
                        if let Some(e) = gone {
                            set_err(format!("{e}, log: {}", log.display()));
                            *ch = None;
                            drop_tap(&a.tap, &status);
                        }
                    }
                    if ch.is_none() && last_spawn.elapsed() > Duration::from_secs(3) {
                        last_spawn = Instant::now();
                        match spawn_engine(&log) {
                            Ok((c, p, pos)) => {
                                *ch = Some(c);
                                (port, log_pos, underruns) = (Some(p), pos, 0);
                                silent_since = Instant::now();
                            }
                            Err(e) => set_err(e),
                        }
                    }
                    drop(ch);
                    thread::sleep(Duration::from_millis(300));
                    continue;
                }
            }
        }
        let w = ws.as_mut().unwrap();
        let mut failed = false;
        let mut state_mutated = false;
        let mut cmds = std::mem::take(&mut pending);
        cmds.extend(rx.try_iter());
        drop_stale_applies(&mut cmds);
        for cmd in cmds {
            if matches!(cmd, Cmd::Wake) {
                continue;
            }
            let clears = clears_error(&cmd);
            let r = match cmd {
                Cmd::Apply(c) => {
                    pass = 0;
                    last_audible = Instant::now();
                    prev_audible = false;
                    state_mutated = true;
                    let r = a.apply(w, c);
                    last_restart = Instant::now();
                    r
                }
                Cmd::Stop => {
                    pass = 0;
                    prev_audible = false;
                    state_mutated = true;
                    a.last_config = None;
                    let r = call(w, json!({"command": "Stop"}));
                    drop_tap(&a.tap, &status);
                    r
                }
                Cmd::Mute(m) => {
                    a.mute = m;
                    call(w, json!({"command": "SetMute", "value": m}))
                }
                Cmd::ResetClipped => {
                    let r = call(w, json!({"command": "ResetClippedSamples"}));
                    if r.is_ok() {
                        status.lock().unwrap().clipped = 0;
                        state_mutated = true;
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
                        state_mutated = true;
                    }
                    // a rescan says nothing about the engine, so it must not clear its error
                    continue;
                }
                Cmd::SetExcludeCallApps(v) => {
                    a.exclude_call_apps = v;
                    if a.tap.lock().unwrap().is_none() {
                        // the next tap is created with the new setting
                        continue;
                    }
                    update_call_apps(&a.tap, call_apps(v)).map(|()| Value::Null)
                }
                Cmd::Wake => unreachable!(),
            };
            match r {
                Ok(_) if clears => {
                    let mut st = status.lock().unwrap();
                    if !st.error.is_empty() {
                        st.error.clear();
                        state_mutated = true;
                    }
                }
                Ok(_) => {}
                Err(e) if e.starts_with("ws ") => failed = true,
                Err(e) => set_err(e),
            }
        }
        // Only scan CoreAudio processes when the 'prs#' listener fired (or 2 s fallback if unavailable),
        // and only clear PROCESSES_CHANGED when we actually have a live tap to update.
        if a.exclude_call_apps && a.tap.lock().unwrap().is_some() {
            let call_scan_due = if process_watch_ok {
                last_call_scan.elapsed() >= Duration::from_millis(250)
                    && tap::PROCESSES_CHANGED.swap(false, Ordering::AcqRel)
            } else {
                last_call_scan.elapsed() >= CALL_APP_SCAN
            };
            if call_scan_due {
                last_call_scan = Instant::now();
                if update_call_apps(&a.tap, call_apps(true)).is_err() && process_watch_ok {
                    // transient failure: retry on the next eligible pass
                    tap::PROCESSES_CHANGED.store(true, Ordering::Release);
                }
            }
        }
        let fast = fast_poll.load(Ordering::Relaxed);
        let was_silent = last_audible.elapsed() >= SILENT_AFTER;
        let full;
        (full, pass) = poll_step(pass, fast && running && !was_silent);
        if full && running {
            let (n, pos) = count_underruns(&log, log_pos);
            (underruns, log_pos) = (underruns + n, pos);
        }
        let mut woke_audio = false;
        let polled = (|| -> Result<Option<(String, String)>, String> {
            if !full {
                let levels = signal_levels(w)?;
                let audible = levels_audible(&levels);
                if audible {
                    if !prev_audible {
                        woke_audio = true;
                    }
                    last_audible = Instant::now();
                }
                prev_audible = audible;
                let mut st = status.lock().unwrap();
                copy_vec(&mut st.capture_peak, &levels.capture_peak);
                copy_vec(&mut st.playback_peak, &levels.playback_peak);
                copy_vec(&mut st.capture_rms, &levels.capture_rms);
                copy_vec(&mut st.playback_rms, &levels.playback_rms);
                return Ok(None);
            }
            // Full pass: pipeline the needed queries into one TCP flush to minimize kernel round-trips.
            let (state, reason, levels, load, clipped, capture_rate, buffer_level) = if running {
                let [r_state, r_levels, r_load, r_clip, r_rate, r_buf] = send_pipeline(
                    w,
                    [
                        CMD_STATE,
                        CMD_LEVELS,
                        CMD_LOAD,
                        CMD_CLIPPED,
                        CMD_CAPTURE_RATE,
                        CMD_BUFFER_LEVEL,
                    ],
                )?;
                let state: String = parse_reply(&r_state)?;
                let levels: Levels = parse_reply(&r_levels)?;
                let load: f64 = parse_reply(&r_load)?;
                let clipped: u64 = parse_reply(&r_clip)?;
                let capture_rate = optional_number(parse_reply(&r_rate))?;
                let buffer_level = optional_number(parse_reply(&r_buf))?;
                // stop_reason is only consulted when the engine isn't Running
                let reason = if state == "Running" {
                    "None".to_string()
                } else {
                    parse_stop_reason(&send_text(
                        w,
                        Message::Text(tungstenite::Utf8Bytes::from_static(CMD_STOP_REASON)),
                    )?)?
                };
                (
                    state,
                    reason,
                    levels,
                    load,
                    clipped,
                    capture_rate,
                    buffer_level,
                )
            } else {
                let [r_state, r_reason] = send_pipeline(w, [CMD_STATE, CMD_STOP_REASON])?;
                let state: String = parse_reply(&r_state)?;
                let reason = parse_stop_reason(&r_reason)?;
                if state == "Inactive" {
                    (state, reason, Levels::default(), 0.0, 0, None, None)
                } else {
                    let [r_levels, r_load, r_clip, r_rate, r_buf] = send_pipeline(
                        w,
                        [
                            CMD_LEVELS,
                            CMD_LOAD,
                            CMD_CLIPPED,
                            CMD_CAPTURE_RATE,
                            CMD_BUFFER_LEVEL,
                        ],
                    )?;
                    (
                        state,
                        reason,
                        parse_reply(&r_levels)?,
                        parse_reply(&r_load)?,
                        parse_reply(&r_clip)?,
                        optional_number(parse_reply(&r_rate))?,
                        optional_number(parse_reply(&r_buf))?,
                    )
                }
            };
            running = state == "Running";
            let (capture_rate, buffer_level) =
                diagnostics_for_state(&state, capture_rate, buffer_level);
            let audible = running && levels_audible(&levels);
            if audible {
                if !prev_audible {
                    woke_audio = true;
                }
                last_audible = Instant::now();
            }
            prev_audible = audible;
            let mut st = status.lock().unwrap();
            let mut changed = set_str(&mut st.state, &state);
            changed |= set_str(&mut st.stop_reason, &reason);
            changed |= st.capture_rate != capture_rate
                || st.buffer_level != buffer_level
                || st.clipped != clipped
                || st.underruns != underruns;
            st.load = load as f32;
            st.capture_rate = capture_rate;
            st.buffer_level = buffer_level;
            st.clipped = clipped;
            st.underruns = underruns;
            if running {
                copy_vec(&mut st.capture_peak, &levels.capture_peak);
                copy_vec(&mut st.playback_peak, &levels.playback_peak);
                copy_vec(&mut st.capture_rms, &levels.capture_rms);
                copy_vec(&mut st.playback_rms, &levels.playback_rms);
            } else {
                st.capture_peak.clear();
                st.playback_peak.clear();
                st.capture_rms.clear();
                st.playback_rms.clear();
            }
            if changed {
                state_mutated = true;
            }
            Ok(Some((state, reason)))
        })();
        let want = analyze.load(Ordering::Relaxed) && running && !failed && polled.is_ok();
        sync_spectrum(&a.tap, &spectrum, want, full);
        if full {
            let cdsp = a.tap.lock().unwrap().as_ref().map(|t| t.cdsp);
            if !running || cdsp.is_none_or(tap::process_runs_io) {
                io_alive = Instant::now();
            } else if io_alive.elapsed() >= IO_STALL {
                io_alive = Instant::now();
                // its websocket still answers; the dead one makes the loop start a new engine with the last config
                eprintln!("camilladsp reports Running without any IO, restarting it");
                if let Some(c) = a.child.lock().unwrap().as_mut() {
                    let _ = c.kill();
                }
            }
        }
        // not right after an apply: the stop reason may still be the previous run's
        if !failed
            && let Ok(Some((state, reason))) = &polled
            && let Some(SavedConfig { config: c, .. }) = a.last_config.clone()
            && last_restart.elapsed() >= Duration::from_secs(2)
        {
            match poll_action(state, reason, a.failed) {
                PollAction::FormatChange => {
                    // stop replaying the stale config and tell the user what to fix
                    a.last_config = None;
                    drop_tap(&a.tap, &status);
                    set_err(format!(
                        "Device sample rate changed ({reason}); set matching rates in Audio MIDI Setup, press Stop, then Start"
                    ));
                }
                PollAction::Retry => {
                    last_restart = Instant::now();
                    pass = 0;
                    match a.apply(w, c) {
                        Ok(_) => {
                            status.lock().unwrap().error.clear();
                            state_mutated = true;
                        }
                        Err(e) if e.starts_with("ws ") => failed = true,
                        // e.g. the USB DAC is still unplugged: show it and retry every 2 s
                        Err(e) => set_err(e),
                    }
                }
                PollAction::Nothing => {}
            }
        }
        if state_mutated || woke_audio {
            notify_ui();
        }
        if failed || polled.is_err() {
            ws = None;
            silent_since = Instant::now();
            continue;
        }
        let sleep = poll_sleep(
            fast_poll.load(Ordering::Relaxed) && running,
            last_audible.elapsed() >= SILENT_AFTER,
        );
        match rx.recv_timeout(sleep) {
            Ok(cmd) => pending.push(cmd),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(json: &str, preamp: f64) -> Config {
        Config {
            json: json.into(),
            preamp,
            ramp_ms: 25,
            native: NativeConfig::default(),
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
    fn poll_cadence_is_full_every_15th_fast_pass_and_every_slow_one() {
        let mut pass = 0;
        let mut fulls = Vec::new();
        for _ in 0..31 {
            let full;
            (full, pass) = poll_step(pass, true);
            fulls.push(full);
        }
        let expect: Vec<bool> = (0..31).map(|i| i % FAST_FULL_EVERY == 0).collect();
        assert_eq!(fulls, expect);
        assert_eq!(pass, 31);
        // slow passes are all full and restart the count
        assert_eq!(poll_step(pass, false), (true, 0));
        assert_eq!(poll_step(4, false), (true, 0));
        // resuming fast after a slow pass, or after a reconnect's reset to 0, starts with a full pass
        assert_eq!(poll_step(0, true), (true, 1));
        assert_eq!(poll_step(1, true), (false, 2));
        // adaptive sleep intervals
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

    #[test]
    fn send_pipeline_batches_commands_in_order() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let srv = thread::spawn(move || {
            let mut ws = tungstenite::accept(server.accept().unwrap().0).unwrap();
            while let Ok(Message::Text(t)) = ws.read() {
                let v: Value = serde_json::from_str(&t).unwrap();
                let reply = match v["command"].as_str().unwrap() {
                    "GetVersion" => r#"{"result":"Ok","value":"5.0"}"#,
                    "GetState" => r#"{"result":"Ok","value":"Running"}"#,
                    "GetProcessingLoad" => r#"{"result":"Ok","value":1.5}"#,
                    "GetClippedSamples" => r#"{"result":"Ok","value":7}"#,
                    _ => r#"{"result":"Ok"}"#,
                };
                ws.send(Message::text(reply)).unwrap();
            }
        });
        let mut ws = connect(port).unwrap();
        let [s, l, c] = send_pipeline(&mut ws, [CMD_STATE, CMD_LOAD, CMD_CLIPPED]).unwrap();
        assert_eq!(parse_reply::<String>(&s).unwrap(), "Running");
        assert_eq!(parse_reply::<f64>(&l).unwrap(), 1.5);
        assert_eq!(parse_reply::<u64>(&c).unwrap(), 7);
        drop(ws);
        srv.join().unwrap();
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
    fn only_one_instance_holds_the_lock() {
        let dir = std::env::temp_dir().join(format!("camillatap-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let held = lock_instance(&dir).unwrap();
        assert!(matches!(lock_instance(&dir), Err(TryLockError::WouldBlock)));
        drop(held);
        assert!(lock_instance(&dir).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_free_port_can_be_listened_on() {
        let port = free_port().unwrap();
        assert_ne!(port, 0);
        TcpListener::bind(("127.0.0.1", port)).unwrap();
    }

    #[test]
    fn mute_and_clip_reset_leave_the_error() {
        assert!(!clears_error(&Cmd::Mute(true)));
        assert!(!clears_error(&Cmd::ResetClipped));
        for cmd in [
            Cmd::Apply(config("c", 0.0)),
            Cmd::Stop,
            Cmd::SetExcludeCallApps(true),
        ] {
            assert!(clears_error(&cmd), "{cmd:?}");
        }
    }

    #[test]
    fn a_stopped_engine_is_retried_unless_the_format_changed() {
        for reason in ["CaptureFormatChange", "PlaybackFormatChange"] {
            let reason = format!("{{\"{reason}\":44100}}");
            assert_eq!(
                poll_action("Inactive", &reason, false),
                PollAction::FormatChange
            );
        }
        assert_eq!(poll_action("Inactive", "None", false), PollAction::Nothing);
        let error = r#"{"PlaybackError":"gone"}"#;
        assert_eq!(poll_action("Inactive", error, false), PollAction::Retry);
        assert_eq!(poll_action("Running", "None", false), PollAction::Nothing);
        // e.g. a respawned engine that never got its config because the tap couldn't be made yet
        assert_eq!(poll_action("Inactive", "None", true), PollAction::Retry);
        assert_eq!(poll_action("Running", "None", true), PollAction::Nothing);
    }

    #[test]
    fn configs_are_kept_unless_the_engine_rejected_them() {
        assert!(keeps_config(&Ok(Value::Null)));
        assert!(keeps_config(&Err("ws closed".into())));
        assert!(!keeps_config(&Err("ConfigValidationError".into())));
    }

    const REJECTED: Option<&str> = Some("ConfigValidationError: bad");
    const WS_CLOSED: Option<&str> = Some("ws closed");

    fn saved(json: &str, proven: bool) -> Option<SavedConfig> {
        let config = config(json, 0.0);
        Some(SavedConfig { config, proven })
    }

    /// `record_apply` on `last` for `applied`, answered with `error` or Ok.
    fn recorded(
        mut last: Option<SavedConfig>,
        applied: &str,
        error: Option<&str>,
    ) -> Option<SavedConfig> {
        let r = error.map_or(Ok(Value::Null), |e| Err(e.into()));
        record_apply(&mut last, config(applied, 0.0), &r);
        last
    }

    #[test]
    fn a_rejection_forgets_a_config_that_never_reached_the_engine() {
        for last in [None, saved("old", true)] {
            let undelivered = recorded(last, "bad", WS_CLOSED);
            assert_eq!(undelivered, saved("bad", false));
            // the reconnect replays it, or a newer one comes first
            for applied in ["bad", "worse"] {
                assert_eq!(recorded(undelivered.clone(), applied, REJECTED), None);
            }
        }
    }

    #[test]
    fn a_rejection_keeps_a_config_the_engine_accepted() {
        let running = recorded(None, "old", None);
        assert_eq!(running, saved("old", true));
        // a bad Cmd::Apply, then a retry while the USB DAC is unplugged
        assert_eq!(recorded(running.clone(), "bad", REJECTED), running);
        let unplugged = Some("DeviceError");
        assert_eq!(recorded(running.clone(), "old", unplugged), running);
        // the connection dropped before that retry
        let undelivered = recorded(running.clone(), "old", WS_CLOSED);
        assert_eq!(undelivered, running);
        assert_eq!(recorded(undelivered, "old", unplugged), running);
    }

    #[test]
    fn a_new_config_is_proven_only_once_the_engine_accepts_it() {
        for last in [None, saved("old", false), saved("old", true)] {
            assert_eq!(recorded(last.clone(), "new", None), saved("new", true));
            assert_eq!(recorded(last, "new", WS_CLOSED), saved("new", false));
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

    /// The port our camilladsp was started with.
    fn child_port(e: &Engine) -> Option<u16> {
        let ps = Command::new("ps")
            .args(["-p", &e.child_pid()?.to_string(), "-o", "command="])
            .output()
            .ok()?;
        let cmd = String::from_utf8_lossy(&ps.stdout).into_owned();
        cmd.split_once(" -p ")?.1.split(' ').next()?.parse().ok()
    }

    /// Kills, then freezes a real but idle camilladsp: both times a new one must answer on a new port.
    /// No tap and no audio, but it needs the camilladsp binary.
    #[test]
    #[ignore]
    fn engine_comes_back_on_a_new_port() {
        let dir = std::env::temp_dir().join(format!("camillatap-respawn-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let e = Engine::start(
            dir.join("camilladsp.log"),
            false,
            false,
            false,
            WakeUi::default(),
        );
        let answers_after = |old: Option<(i32, u16)>| {
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(20) {
                thread::sleep(Duration::from_millis(100));
                let now = e.child_pid().zip(child_port(&e));
                if now.is_some() && now != old && e.status.lock().unwrap().connected {
                    return now;
                }
            }
            panic!("no engine: {}", e.status.lock().unwrap().error);
        };
        let mut engine = answers_after(None);
        for signal in ["-KILL", "-STOP"] {
            let (pid, port) = engine.unwrap();
            Command::new("kill")
                .args([signal, &pid.to_string()])
                .status()
                .unwrap();
            engine = answers_after(engine);
            assert_ne!(engine.unwrap().1, port, "{signal}");
        }
        drop(e);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Spawns a real camilladsp with a silent config. Every Apply goes through the process tap,
    /// so it needs Audio Capture permission for the test binary and creates a live tap; run it only by hand.
    #[test]
    #[ignore]
    fn smoke_silent_engine() {
        let log = std::env::temp_dir().join("camillatap-smoke.log");
        let e = Engine::start(log, false, false, false, WakeUi::default());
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
        let levels = || connect(child_port(&e)?).and_then(|mut ws| signal_levels(&mut ws).ok());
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
        let port = child_port(&e).unwrap();
        drop(e);
        thread::sleep(Duration::from_millis(300));
        assert!(
            TcpStream::connect(("127.0.0.1", port)).is_err(),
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
        let log = std::env::temp_dir().join("camillatap-ca.log");
        let e = Engine::start(log, true, true, false, WakeUi::default());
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
        // a hung engine: Running, but the process we watch does no IO
        let (old, pid) = (tap_uid(), e.child_pid());
        e.tap.lock().unwrap().as_mut().unwrap().cdsp =
            tap::process_object(std::process::id() as i32).expect("our process object");
        thread::sleep(IO_STALL);
        runs_on_new_tap(old);
        assert_ne!(e.child_pid(), pid);
        // what the listener does when coreaudiod restarts
        let old = tap_uid();
        tap::COREAUDIO_RESTARTED.store(true, Ordering::SeqCst);
        runs_on_new_tap(old);
        // someone deletes our tap, e.g. in Audio MIDI Setup
        let old = tap_uid();
        tap::destroy_leftovers(tap::TAP_AGGREGATE_UID, tap::TAP_AGGREGATE_NAME);
        runs_on_new_tap(old);
    }
}
