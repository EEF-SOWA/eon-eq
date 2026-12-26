//! The engine's device side: one private aggregate holding the real output and a source, our muting process
//! tap or the driver's loopback, and one IOProc that reads the source, runs `Dsp` and writes the output.

use crate::audio::{AudioBuffer, BUFFER_FRAME_SIZE_RANGE, SCOPE_OUTPUT, find_output, rate_of};
use crate::driver::{self, Devices, LATENCY, LOOPBACK_UID, Route};
use crate::dsp::{BlockStats, Dsp, Params, frames_in, lookahead_frames};
use crate::eq::N_BANDS;
use crate::spectrum::Ring;
use crate::tap::{
    self, AggregateGuard, AggregateInput, AggregateSpec, IoProcGuard, ListenerGuard, OVERLOADS,
    ObjectId, PROCESSOR_OVERLOAD, SCOPE_GLOBAL, SCOPE_INPUT, TapDescription, TapDevice, fourcc,
    get, get_ids_result, get_string, set, set_nominal_rate,
};
use std::cell::Cell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering, fence};
use std::thread;
use std::time::{Duration, Instant};

const AGGREGATE_UID: &str = "dev.local.eoneq.native";
const AGGREGATE_NAME: &str = "EON EQ Native";
const DEVICE_UID: u32 = fourcc(b"uid ");
const DEVICE_IS_ALIVE: u32 = fourcc(b"livn");
const BUFFER_FRAME_SIZE: u32 = fourcc(b"fsiz");
const STREAMS: u32 = fourcc(b"stm#");
const STREAM_FORMAT: u32 = fourcc(b"sfmt");
const STREAM_TERMINAL: u32 = fourcc(b"term");
const SAFETY_OFFSET: u32 = fourcc(b"saft");
const LINEAR_PCM: u32 = fourcc(b"lpcm");
const FLAG_IS_FLOAT: u32 = 1;
/// How long a new rate or a new aggregate may take to show up.
const SETTLE: Duration = Duration::from_millis(500);
const SETTLE_POLL: Duration = Duration::from_millis(10);
const STALL: Duration = Duration::from_secs(2);
/// What the loopback's read-ahead leaves of the driver's headroom.
const ADVANCE_MARGIN_MS: f64 = 1.5;
/// Several of the driver's write cycles, to see its headroom at the lowest.
const MEASURE: Duration = Duration::from_millis(50);
/// The driver's own limit.
const MAX_ADVANCE: u32 = 512;
/// The error for an output no engine can play to, e.g. a headset in call mode.
pub const MONO: &str = "The output device needs two channels";
/// Errors of `start_low_latency`: the output never asked for sound, and the driver didn't deliver any.
pub const ASLEEP: &str = "The output device didn't start";
const NO_SOUND: &str = "No sound came through EON EQ.driver";
/// Fixed-point scale of the sums of squares, so meters can take them with one atomic swap.
const SUM_SCALE: f64 = (1u64 << 32) as f64;

/// Levels since the previous `NativeIo::meters` call, linear.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Meters {
    pub in_peak: [f32; 2],
    pub in_rms: [f32; 2],
    pub out_peak: [f32; 2],
    pub out_rms: [f32; 2],
    /// Total since `start`.
    pub overloads: u64,
    /// Callback time over buffer time, 0..1, the worst since the previous call.
    pub load: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Health {
    Running,
    /// No callback with the tap's sound for a while.
    Stalled,
    OutputGone,
    /// The output now runs at this rate, so the coefficients are wrong.
    RateChanged(u32),
}

/// AudioStreamBasicDescription.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct StreamFormat {
    rate: f64,
    id: u32,
    flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels: u32,
    bits: u32,
    reserved: u32,
}

impl StreamFormat {
    fn is_f32(&self) -> bool {
        self.id == LINEAR_PCM && self.flags & FLAG_IS_FLOAT != 0 && self.bits == 32
    }
}

#[derive(Clone, Copy, Debug)]
struct Stream {
    format: StreamFormat,
    /// What it's wired to, e.g. a microphone; 0 for a tap.
    terminal: u32,
}

/// A device's streams, in the order of the IOProc's buffers; an enumeration error is returned, not
/// mistaken for a device with no streams.
fn streams(device: ObjectId, scope: u32) -> Result<Vec<Stream>, i32> {
    let ids = get_ids_result(device, STREAMS, scope)?;
    ids.into_iter()
        .map(|s| {
            Ok(Stream {
                format: get(s, STREAM_FORMAT, SCOPE_GLOBAL)?,
                terminal: get(s, STREAM_TERMINAL, SCOPE_GLOBAL).unwrap_or(0),
            })
        })
        .collect()
}

fn stream_error(what: &str, status: i32) -> String {
    format!(
        "Couldn't read the {what} (OSStatus {})",
        tap::status_text(status)
    )
}

/// Whether the output's first stream has both channels, so a device tap can be used; an enumeration
/// failure is propagated instead of silently falling back to a global tap.
fn tap_uses_device(streams: Result<Vec<Stream>, i32>) -> Result<bool, String> {
    let streams = streams.map_err(|e| stream_error("output device's streams", e))?;
    Ok(streams.first().is_some_and(|s| s.format.channels >= 2))
}

/// `tap_index` after checking both stream enumerations; an error never becomes an empty stream list.
fn tap_index_from(
    own: Result<Vec<Stream>, i32>,
    inputs: Result<Vec<Stream>, i32>,
) -> Result<usize, String> {
    let own = own.map_err(|e| stream_error("output device's input streams", e))?;
    let inputs = inputs.map_err(|e| stream_error("aggregate device's input streams", e))?;
    tap_index(&own, &inputs)
}

/// Index of the tap's buffer in the aggregate's input: right after the output device's `own` input streams, which
/// must look the same in the aggregate, so a microphone is never taken for the tap.
fn tap_index(own: &[Stream], inputs: &[Stream]) -> Result<usize, String> {
    let look = |s: &Stream| (s.format.channels, s.terminal);
    match inputs.split_last() {
        Some((tap, rest))
            if tap.format.channels >= 2
                && tap.format.is_f32()
                && rest.iter().map(look).eq(own.iter().map(look)) =>
        {
            Ok(rest.len())
        }
        _ => Err("The tap isn't the last input of its aggregate device".into()),
    }
}

fn settles(mut ready: impl FnMut() -> bool) -> bool {
    let t = Instant::now();
    loop {
        if ready() {
            return true;
        }
        if t.elapsed() >= SETTLE {
            return false;
        }
        thread::sleep(SETTLE_POLL);
    }
}

const PARAM_WORDS: usize = N_BANDS * 5 + 2;

/// A seqlock: the newest `Params` for the audio thread, which never waits. One writer, one reader.
struct Handoff {
    /// Odd while a write is under way.
    seq: AtomicU32,
    words: [AtomicU64; PARAM_WORDS],
}

impl Handoff {
    fn new() -> Handoff {
        Handoff {
            seq: AtomicU32::new(0),
            words: [const { AtomicU64::new(0) }; PARAM_WORDS],
        }
    }

    fn write(&self, p: &Params) {
        let seq = self.seq.load(Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        let (coeffs, rest) = self.words.split_at(N_BANDS * 5);
        for (word, c) in coeffs.iter().zip(p.coeffs.as_flattened()) {
            word.store(c.to_bits(), Ordering::Relaxed);
        }
        rest[0].store(p.preamp_db.to_bits(), Ordering::Relaxed);
        let flags = u64::from(p.limiter) | u64::from(p.mute) << 1;
        rest[1].store(flags, Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(2), Ordering::Release);
    }

    /// Params newer than `seen`; None too when a write is under way, for the next callback to get.
    fn read(&self, seen: &mut u32) -> Option<Params> {
        let seq = self.seq.load(Ordering::Acquire);
        if seq == *seen || seq % 2 == 1 {
            return None;
        }
        let word = |i: usize| self.words[i].load(Ordering::Relaxed);
        let mut coeffs = [[0.0; 5]; N_BANDS];
        for (i, c) in coeffs.as_flattened_mut().iter_mut().enumerate() {
            *c = f64::from_bits(word(i));
        }
        let preamp_db = f64::from_bits(word(PARAM_WORDS - 2));
        let flags = word(PARAM_WORDS - 1);
        fence(Ordering::Acquire);
        if self.seq.load(Ordering::Relaxed) != seq {
            return None;
        }
        *seen = seq;
        Some(Params {
            coeffs,
            preamp_db,
            limiter: flags & 1 != 0,
            mute: flags & 2 != 0,
        })
    }
}

/// What the control thread and the callback both touch.
struct Shared {
    params: Handoff,
    analyze: AtomicBool,
    epoch: Instant,
    /// Nanoseconds from `epoch` to the last callback.
    last: AtomicU64,
    /// Frames in the last callback.
    buffer: AtomicU32,
    // since the last `take_meters`; peaks and load are f32 bits, which order like the numbers when not negative
    frames: AtomicU64,
    in_peak: [AtomicU32; 2],
    in_sum_sq: [AtomicU64; 2],
    out_peak: [AtomicU32; 2],
    out_sum_sq: [AtomicU64; 2],
    load: AtomicU32,
    clipped: AtomicU64,
}

impl Shared {
    fn new(buffer: u32) -> Shared {
        Shared {
            params: Handoff::new(),
            analyze: AtomicBool::new(false),
            epoch: Instant::now(),
            last: AtomicU64::new(0),
            buffer: AtomicU32::new(buffer),
            frames: AtomicU64::new(0),
            in_peak: Default::default(),
            in_sum_sq: Default::default(),
            out_peak: Default::default(),
            out_sum_sq: Default::default(),
            load: AtomicU32::new(0),
            clipped: AtomicU64::new(0),
        }
    }

    fn now(&self) -> u64 {
        self.epoch.elapsed().as_nanos() as u64
    }

    fn record(&self, frames: usize, s: &BlockStats) {
        for c in 0..2 {
            self.in_peak[c].fetch_max(s.in_peak[c].to_bits(), Ordering::Relaxed);
            self.out_peak[c].fetch_max(s.out_peak[c].to_bits(), Ordering::Relaxed);
            self.in_sum_sq[c].fetch_add((s.in_sum_sq[c] * SUM_SCALE) as u64, Ordering::Relaxed);
            self.out_sum_sq[c].fetch_add((s.out_sum_sq[c] * SUM_SCALE) as u64, Ordering::Relaxed);
        }
        self.frames.fetch_add(frames as u64, Ordering::Relaxed);
        self.clipped
            .fetch_add(u64::from(s.clipped), Ordering::Relaxed);
    }

    /// None when no callback ran since the last call. `overloads` is left at 0.
    fn take_meters(&self) -> Option<Meters> {
        let frames = self.frames.swap(0, Ordering::Relaxed) as f64;
        if frames == 0.0 {
            return None;
        }
        let max = |a: &AtomicU32| f32::from_bits(a.swap(0, Ordering::Relaxed));
        let rms = |a: &AtomicU64| {
            (a.swap(0, Ordering::Relaxed) as f64 / SUM_SCALE / frames).sqrt() as f32
        };
        Some(Meters {
            in_peak: self.in_peak.each_ref().map(max),
            in_rms: self.in_sum_sq.each_ref().map(rms),
            out_peak: self.out_peak.each_ref().map(max),
            out_rms: self.out_sum_sq.each_ref().map(rms),
            overloads: 0,
            load: max(&self.load),
        })
    }

    fn stalled(&self) -> bool {
        let last = Duration::from_nanos(self.last.load(Ordering::Relaxed));
        self.epoch.elapsed().saturating_sub(last) >= STALL
    }
}

/// The AudioBuffers of an AudioBufferList.
///
/// # Safety
/// `list` is null or a live AudioBufferList: a u32 count and then that many AudioBuffers at offset 8.
unsafe fn buffers<'a>(list: *const c_void) -> &'a [AudioBuffer] {
    if list.is_null() {
        return &[];
    }
    // SAFETY: see above
    unsafe {
        std::slice::from_raw_parts(
            list.byte_add(8).cast::<AudioBuffer>(),
            *list.cast::<u32>() as usize,
        )
    }
}

/// A buffer's samples; empty for a stream that is switched off, which has null data.
///
/// # Safety
/// `b` describes live Float32 memory that nothing else uses while the slice lives.
unsafe fn samples<'a>(b: &AudioBuffer) -> &'a mut [f32] {
    if b.data.is_null() {
        return &mut [];
    }
    // SAFETY: see above
    unsafe { std::slice::from_raw_parts_mut(b.data.cast::<f32>(), b.size as usize / 4) }
}

/// A read-only buffer's samples, without inventing a mutable alias to CoreAudio's input pages.
///
/// # Safety
/// `b` describes live Float32 memory that isn't written while the slice lives.
unsafe fn samples_ref<'a>(b: &AudioBuffer) -> &'a [f32] {
    if b.data.is_null() {
        return &[];
    }
    // SAFETY: see above
    unsafe { std::slice::from_raw_parts(b.data.cast::<f32>(), b.size as usize / 4) }
}

fn frames_of(b: &AudioBuffer) -> usize {
    b.size as usize / 4 / (b.channels as usize).max(1)
}

/// Copies the first two of the interleaved `tap`'s `channels` from frame `at` on; silence past its end.
fn read_tap(tap: &[f32], channels: usize, at: usize, out: &mut [[f32; 2]]) {
    let mut frames = tap.chunks_exact(channels.max(2)).skip(at);
    for dst in out {
        *dst = frames.next().map_or([0.0; 2], |f| [f[0], f[1]]);
    }
}

/// Writes `frames` to the first two channels from frame `at` on, whether they share a buffer or not.
///
/// # Safety
/// As for `samples`, for each buffer.
unsafe fn write_output(output: &[AudioBuffer], at: usize, frames: &[[f32; 2]]) {
    let mut first = 0;
    for b in output {
        let channels = b.channels as usize;
        if channels > 0 && first < 2 {
            // SAFETY: see above
            let samples = unsafe { samples(b) };
            for (dst, src) in samples.chunks_exact_mut(channels).skip(at).zip(frames) {
                for (dst, src) in dst.iter_mut().zip(&src[first..]) {
                    *dst = *src;
                }
            }
        }
        first += channels;
    }
}

/// What the IOProc owns.
struct Callback {
    shared: Arc<Shared>,
    ring: Arc<Ring>,
    dsp: Dsp,
    /// The last `Handoff` sequence number applied.
    seen: u32,
    tap_index: usize,
    rate: f64,
    scratch: Vec<[f32; 2]>,
    /// The tap's channels past the first two.
    others: usize,
    /// Their last lookahead frames, interleaved: `Dsp` delays the first two by that when the limiter is on.
    others_delay: VecDeque<f32>,
}

/// Silence for `Callback::others_delay`, with room for the limiter's delay even when it's off, so the callback never
/// grows it.
fn others_delay(others: usize, rate: f64, limiter: bool) -> VecDeque<f32> {
    let mut delay = VecDeque::with_capacity(others * lookahead_frames(rate, true));
    delay.resize(others * lookahead_frames(rate, limiter), 0.0);
    delay
}

impl Callback {
    /// Switches the limiter's delay on all channels together, so they stay aligned.
    fn set_limiter_delay(&mut self, enabled: bool) {
        self.dsp.set_limiter_delay(enabled);
        let len = self.others * lookahead_frames(self.rate, enabled);
        if self.others_delay.len() != len {
            self.others_delay.clear();
            self.others_delay.resize(len, 0.0);
        }
    }

    /// # Safety
    /// As for `samples`, for each buffer of both.
    unsafe fn run(&mut self, input: &[AudioBuffer], output: &[AudioBuffer]) {
        let start = self.shared.now();
        if let Some(p) = self.shared.params.read(&mut self.seen) {
            self.set_limiter_delay(p.limiter);
            self.dsp.set(&p);
        }
        let analyze = self.shared.analyze.load(Ordering::Relaxed);
        let (tap, channels): (&[f32], _) = match input.get(self.tap_index) {
            // SAFETY: see above
            Some(b) if b.channels >= 2 => (unsafe { samples_ref(b) }, b.channels as usize),
            _ => (&[], 2),
        };
        for b in output {
            // SAFETY: see above
            unsafe { samples(b) }.fill(0.0);
        }
        let total = output.first().map_or(0, frames_of);
        let mut at = 0;
        while at < total {
            let n = (total - at).min(self.scratch.len());
            let block = &mut self.scratch[..n];
            read_tap(tap, channels, at, block);
            if analyze {
                self.ring
                    .push_block(n, |f| 0.5 * (block[f][0] + block[f][1]));
            }
            let from = self.dsp.fade();
            let stats = self.dsp.process(block);
            self.shared.record(n, &stats);
            // SAFETY: see above
            unsafe { write_output(output, at, block) };
            // the tap muted the other channels too, e.g. a DAW's cue mix: they pass without EQ
            let out: &mut [f32] = match output.first() {
                // SAFETY: see above
                Some(b) if b.channels as usize == channels => unsafe { samples(b) },
                _ => &mut [],
            };
            let step = (self.dsp.fade() - from) / n as f32;
            let mut out = out.chunks_exact_mut(channels).skip(at);
            let mut tap = tap.chunks_exact(channels).skip(at);
            for i in 0..n {
                let gain = from + step * (i + 1) as f32;
                let (mut dst, src) = (out.next(), tap.next());
                for ch in 2..2 + self.others {
                    let x = src
                        .and_then(|f| f.get(ch))
                        .map_or(0.0, |&x| if x.is_finite() { x } else { 0.0 });
                    let delayed = if self.others_delay.is_empty() {
                        x
                    } else {
                        let delayed = self.others_delay.pop_front().unwrap_or(x);
                        self.others_delay.push_back(x);
                        delayed
                    };
                    if let Some(dst) = dst.as_mut().and_then(|f| f.get_mut(ch)) {
                        *dst = delayed * gain;
                    }
                }
            }
            at += n;
        }
        let end = self.shared.now();
        self.shared.buffer.store(total as u32, Ordering::Relaxed);
        // without the tap's sound the Mac is silent, so that counts as a stall
        if !tap.is_empty() {
            self.shared.last.store(end, Ordering::Relaxed);
        }
        if total > 0 {
            let load = (end - start) as f64 * 1e-9 * self.rate / total as f64;
            self.shared
                .load
                .fetch_max((load as f32).to_bits(), Ordering::Relaxed);
        }
    }
}

unsafe extern "C" fn io_proc(
    _device: ObjectId,
    _now: *const c_void,
    input: *const c_void,
    _input_time: *const c_void,
    output: *mut c_void,
    _output_time: *const c_void,
    client: *mut c_void,
) -> i32 {
    // SAFETY: `client` is the Callback its NativeIo keeps alive until the IOProc has stopped, used by nothing else;
    // the lists are this cycle's, Float32 as checked before the start
    unsafe {
        let callback = &mut *client.cast::<Callback>();
        callback.run(buffers(input), buffers(output.cast_const()));
    }
    0
}

/// Plays -120 dBFS, just enough to see whether it arrives.
unsafe extern "C" fn probe_proc(
    _device: ObjectId,
    _now: *const c_void,
    _input: *const c_void,
    _input_time: *const c_void,
    output: *mut c_void,
    _output_time: *const c_void,
    _client: *mut c_void,
) -> i32 {
    // SAFETY: this cycle's list, Float32 as the driver's devices always are
    unsafe {
        for b in buffers(output.cast_const()) {
            samples(b).fill(1e-6);
        }
    }
    0
}

/// The heap `Callback` CoreAudio holds a pointer to. A raw pointer because a Box would claim it isn't aliased.
/// It is freed only when the IOProc teardown confirmed it stopped and was destroyed; otherwise it is leaked so
/// a still-running callback can never touch freed memory.
struct CallbackPtr {
    ptr: *mut Callback,
    reclaimed: Arc<AtomicBool>,
}

// SAFETY: an owning pointer
unsafe impl Send for CallbackPtr where Callback: Send {}

impl Drop for CallbackPtr {
    fn drop(&mut self) {
        if self.reclaimed.load(Ordering::Acquire) {
            // SAFETY: from Box::into_raw in `open`, after the IOProc was stopped and destroyed
            drop(unsafe { Box::from_raw(self.ptr) });
        }
    }
}

/// Private tap of everything but `own` and `call_apps` that plays to `output`, muted at the source while it's read.
fn tap_description(
    output: ObjectId,
    own: ObjectId,
    call_apps: &[ObjectId],
) -> Result<TapDescription, String> {
    tap_description_with(output, own, call_apps, streams(output, SCOPE_OUTPUT))
}

fn tap_description_with(
    output: ObjectId,
    own: ObjectId,
    call_apps: &[ObjectId],
    output_streams: Result<Vec<Stream>, i32>,
) -> Result<TapDescription, String> {
    let mut exclude = vec![own];
    exclude.extend(call_apps);
    let desc = if tap_uses_device(output_streams)? {
        let uid = get_string(output, DEVICE_UID).ok_or("The output device has no UID")?;
        TapDescription::device_excluding_muted(&exclude, &uid)?
    } else {
        // one stream per channel: only the mix has both sides
        TapDescription::global_excluding(&exclude, tap::TAP_MUTED_WHEN_TAPPED)?
    };
    desc.set_private(true);
    desc.set_name(AGGREGATE_NAME);
    Ok(desc)
}

fn property_frames(id: ObjectId, selector: u32, scope: u32) -> u32 {
    get(id, selector, scope).unwrap_or(0)
}

/// Frames the aggregate reads its input behind the time it was played.
fn aggregate_input_offset(aggregate: ObjectId) -> u32 {
    property_frames(aggregate, SAFETY_OFFSET, SCOPE_INPUT)
        + 2 * property_frames(aggregate, LATENCY, SCOPE_INPUT)
}

/// How far ahead the loopback can read: no more than the aggregate lags, with `margin` frames of headroom left.
fn safe_advance(extra_input: u32, min_headroom: u32, margin: u32) -> u32 {
    if min_headroom == u32::MAX {
        // nothing was observed
        return 0;
    }
    extra_input
        .min(min_headroom.saturating_sub(margin))
        .min(MAX_ADVANCE)
}

/// `want` within what the output takes and then the aggregate, which can have a higher minimum than the output it
/// follows. Both are an AudioValueRange: minimum, maximum.
fn clamp_buffer(want: u32, output: [f64; 2], aggregate: Option<[f64; 2]>) -> u32 {
    [Some(output), aggregate]
        .into_iter()
        .flatten()
        .fold(want, |buffer, [min, max]| {
            buffer.min(max as u32).max(min as u32)
        })
}

/// The buffer the callback got, or the one asked for when it hasn't run.
fn effective_buffer(actual: u32, asked: u32) -> u32 {
    if actual == 0 { asked } else { actual }
}

/// `fixed` is what the devices add.
fn total_latency(buffer: u32, fixed: u32, rate: u32, limiter: bool) -> u32 {
    2 * buffer + fixed + lookahead_frames(rate.into(), limiter) as u32
}

/// `latency` with the limiter's delay as `from` switched to `to`.
fn switched_latency(latency: u32, rate: u32, from: bool, to: bool) -> u32 {
    let lookahead = |limiter| lookahead_frames(rate.into(), limiter) as u32;
    latency - lookahead(from) + lookahead(to)
}

/// Frames from playing into the driver to the speaker: the output's own latency, two buffers, the aggregate's
/// offsets and the limiter's lookahead. Within 1 ms of what was measured.
fn reported_latency(
    aggregate: ObjectId,
    output: ObjectId,
    buffer: u32,
    rate: u32,
    limiter: bool,
) -> u32 {
    let stream = get_ids_result(output, STREAMS, SCOPE_OUTPUT)
        .ok()
        .and_then(|ids| ids.first().copied())
        .map_or(0, |s| property_frames(s, LATENCY, SCOPE_GLOBAL));
    let fixed = aggregate_input_offset(aggregate)
        + property_frames(aggregate, SAFETY_OFFSET, SCOPE_OUTPUT)
        + stream
        + property_frames(output, LATENCY, SCOPE_OUTPUT);
    total_latency(buffer, fixed, rate, limiter)
}

/// Where the sound comes from, with the aggregate that reads it.
enum Source {
    Tap(TapDevice),
    /// Dropped in order: the aggregate before the driver's devices.
    Loopback {
        aggregate: AggregateGuard,
        devices: Devices,
    },
}

impl Source {
    fn aggregate(&self) -> ObjectId {
        match self {
            Source::Tap(dev) => dev.aggregate.id,
            Source::Loopback { aggregate, .. } => aggregate.id,
        }
    }
}

/// Which `Source` to open.
enum Via<'a> {
    Tap(&'a TapDescription),
    Loopback,
}

/// Makes `output` the macOS output again when dropped, if macOS picked the driver's `virt` by itself, as the last
/// output in use.
struct GiveBack {
    virt: ObjectId,
    output: ObjectId,
}

impl Drop for GiveBack {
    fn drop(&mut self) {
        if tap::default_output() == Some(self.virt) {
            let _ = tap::set_default_output(self.output);
        }
    }
}

/// How long a new callback buffer size must persist before the reported latency follows it.
const BUFFER_SETTLE: Duration = Duration::from_millis(500);

/// Tracks the callback buffer the reported latency was computed for and promotes a different one once it
/// has stayed for `BUFFER_SETTLE`, ignoring transient sizes during reconfiguration.
#[derive(Clone, Copy, Debug, PartialEq)]
struct BufferWatch {
    reported: u32,
    candidate: Option<(u32, Instant)>,
}

impl BufferWatch {
    fn new(buffer: u32) -> Self {
        BufferWatch {
            reported: buffer,
            candidate: None,
        }
    }

    fn observe(&mut self, buffer: u32, now: Instant) -> Option<u32> {
        if buffer == 0 || buffer == self.reported {
            self.candidate = None;
            return None;
        }
        match self.candidate {
            Some((b, since)) if b == buffer => {
                if now.duration_since(since) >= BUFFER_SETTLE {
                    self.reported = buffer;
                    self.candidate = None;
                    return Some(buffer);
                }
            }
            _ => self.candidate = Some((buffer, now)),
        }
        None
    }

    fn dry_latency(&self, fixed: u32) -> u32 {
        2u32.saturating_mul(self.reported).saturating_add(fixed)
    }
}

/// Fields drop in order: apps go back to the real output, the IOProc stops before its device goes, and the Callback
/// goes last.
pub struct NativeIo {
    route: Option<Route>,
    /// Frames the devices and aggregate add, independent of buffer size and limiter lookahead.
    latency_fixed: u32,
    /// The callback buffer the reported latency was computed for, watched for runtime changes.
    buffer_watch: Cell<BufferWatch>,
    /// Whether the limiter's delay is part of `route`'s reported latency.
    limiter: Cell<bool>,
    _io: IoProcGuard,
    _overloads: ListenerGuard,
    source: Source,
    _callback: CallbackPtr,
    shared: Arc<Shared>,
    output: ObjectId,
    rate: u32,
    /// Our process object, always left out of the tap.
    own: ObjectId,
    /// `OVERLOADS` once the setup was over.
    overloads_before: u64,
}

impl NativeIo {
    /// Plays system audio, except our own process and `call_apps`, through `params` to the output device named
    /// `output`. Sets that device to `rate` first when it runs at another one.
    pub fn start(
        output: &str,
        rate: u32,
        buffer: u32,
        call_apps: &[ObjectId],
        params: &Params,
        ring: Arc<Ring>,
    ) -> Result<NativeIo, String> {
        let device =
            find_output(output)?.ok_or_else(|| format!("No macOS output device named {output}"))?;
        // tapping what we play ourselves would feed back
        let own = tap::process_object(std::process::id() as i32)
            .ok_or("Couldn't leave EON EQ itself out of the process tap")?;
        let desc = tap_description(device, own, call_apps)?;
        Self::open(Via::Tap(&desc), own, device, rate, buffer, params, ring)
    }

    /// `start` with the sound from EON EQ.driver, which then takes the place of `output` as the macOS output.
    /// It carries whatever plays to the macOS output, call apps too.
    pub fn start_low_latency(
        output: &str,
        rate: u32,
        buffer: u32,
        params: &Params,
        ring: Arc<Ring>,
    ) -> Result<NativeIo, String> {
        let device =
            find_output(output)?.ok_or_else(|| format!("No macOS output device named {output}"))?;
        Self::open(Via::Loopback, 0, device, rate, buffer, params, ring)
    }

    fn open(
        via: Via,
        own: ObjectId,
        output: ObjectId,
        rate: u32,
        buffer: u32,
        params: &Params,
        ring: Arc<Ring>,
    ) -> Result<NativeIo, String> {
        // before anything is made: this is tried again every 2 s
        match streams(output, SCOPE_OUTPUT) {
            Ok(s) if s.iter().map(|s| s.format.channels).sum::<u32>() < 2 => {
                return Err(MONO.into());
            }
            Ok(_) => {}
            Err(e) => return Err(stream_error("output device's streams", e)),
        }
        tap::destroy_leftovers(AGGREGATE_UID, AGGREGATE_NAME);
        if rate_of(output) != Some(rate) {
            set_nominal_rate(output, rate.into())?;
            if !settles(|| rate_of(output) == Some(rate)) {
                return Err(format!("The output device didn't switch to {rate} Hz"));
            }
        }
        let uid = get_string(output, DEVICE_UID).ok_or("The output device has no UID")?;
        let output_range = get::<[f64; 2]>(output, BUFFER_FRAME_SIZE_RANGE, SCOPE_OUTPUT)
            .map_err(|_| "Couldn't read the output device's buffer sizes")?;
        let own_inputs = streams(output, SCOPE_INPUT);
        let own_len = match &own_inputs {
            Ok(s) => s.len(),
            Err(e) => return Err(stream_error("output device's input streams", *e)),
        };

        let spec = AggregateSpec {
            uid: AGGREGATE_UID,
            name: AGGREGATE_NAME,
            private: true,
            output_uid: Some(&uid),
        };
        // everything from here on is made by the coreaudiod that runs now: a restart before this must not make the
        // engine loop forget it while it plays
        tap::COREAUDIO_RESTARTED.store(false, Ordering::SeqCst);
        // `give_back` comes second, so an error below drops it while the devices are still there
        let (source, mut give_back) = match via {
            Via::Tap(desc) => (Source::Tap(TapDevice::create(desc, &spec)?), None),
            Via::Loopback => {
                let devices = Devices::on()?;
                let give_back = GiveBack {
                    virt: devices.output,
                    output,
                };
                devices.set_rate(rate)?;
                let aggregate =
                    AggregateGuard::create(&spec, AggregateInput::Device(LOOPBACK_UID))?;
                (Source::Loopback { aggregate, devices }, Some(give_back))
            }
        };
        let device = source.aggregate();
        let mut tap_inputs: Result<Vec<Stream>, i32> = Ok(Vec::new());
        let mut tap_outputs: Result<Vec<Stream>, i32> = Ok(Vec::new());
        if !settles(|| {
            tap_inputs = streams(device, SCOPE_INPUT);
            tap_outputs = streams(device, SCOPE_OUTPUT);
            let (Ok(inputs), Ok(outputs)) = (&tap_inputs, &tap_outputs) else {
                return false;
            };
            inputs.len() > own_len && !outputs.is_empty() && rate_of(device) == Some(rate)
        }) {
            return Err("The aggregate device didn't come up".into());
        }
        let tap_index = tap_index_from(own_inputs, tap_inputs.clone())?;
        let inputs = tap_inputs.map_err(|e| stream_error("aggregate device's input streams", e))?;
        let outputs =
            tap_outputs.map_err(|e| stream_error("aggregate device's output streams", e))?;
        if !outputs.iter().all(|s| s.format.is_f32())
            || outputs.iter().map(|s| s.format.channels).sum::<u32>() < 2
        {
            return Err("The output device needs two Float32 channels".into());
        }
        let aggregate_range = get(device, BUFFER_FRAME_SIZE_RANGE, SCOPE_OUTPUT).ok();
        let buffer = clamp_buffer(buffer, output_range, aggregate_range);
        set(device, BUFFER_FRAME_SIZE, &buffer, "set the buffer size")?;

        ring.set_rate(rate);
        let shared = Arc::new(Shared::new(buffer));
        let others = inputs[tap_index].format.channels.saturating_sub(2) as usize;
        // before the callback, which an error here would leak
        let overloads =
            ListenerGuard::new(device, PROCESSOR_OVERLOAD, SCOPE_GLOBAL, tap::on_overload)?;
        let reclaimed = Arc::new(AtomicBool::new(false));
        let callback = CallbackPtr {
            ptr: Box::into_raw(Box::new(Callback {
                shared: shared.clone(),
                ring,
                dsp: Dsp::new(rate.into(), params),
                seen: 0,
                tap_index,
                rate: rate.into(),
                scratch: vec![[0.0; 2]; (output_range[1] as u32).max(buffer).max(1) as usize],
                others,
                others_delay: others_delay(others, rate.into(), params.limiter),
            })),
            reclaimed: reclaimed.clone(),
        };
        // the last local, so an error below stops it before anything it uses goes away
        let mut io =
            match IoProcGuard::create_with_reclaim(device, io_proc, callback.ptr.cast(), reclaimed)
            {
                Ok(io) => io,
                Err(e) => {
                    // no IOProc exists to touch the callback
                    callback.reclaimed.store(true, Ordering::Release);
                    return Err(e);
                }
            };
        // reading the output's own inputs would open the microphone
        let used: Vec<bool> = (0..inputs.len()).map(|i| i == tap_index).collect();
        io.set_input_usage(&used)?;
        io.start()?;
        // a slow start isn't a stall
        shared.last.fetch_max(shared.now(), Ordering::Relaxed);
        let (mut route, mut dry_latency, mut reported_buffer) = (None, 0, 0);
        if let Source::Loopback { devices, .. } = &source {
            // devices taken again keep the last advance, which would spoil the measurement; an old driver has none
            let _ = devices.set_advance(0);
            // a silent loopback would silence the Mac once apps play into it
            let mut probe = IoProcGuard::create(devices.output, probe_proc, std::ptr::null_mut())?;
            probe.start()?;
            let runs = || shared.frames.load(Ordering::Relaxed) != 0;
            if !settles(runs) {
                // dropping the old one gives it back now, so the Mac isn't silent during the wait below
                give_back = Some(GiveBack {
                    virt: devices.output,
                    output,
                });
                // a USB output that was stopped a moment ago can come up without running
                if let Err(e) = io.restart() {
                    // as below
                    std::mem::forget(callback);
                    return Err(e);
                }
                // and one that was asleep takes its time
                let t = Instant::now();
                while !runs() && t.elapsed() < STALL {
                    thread::sleep(SETTLE_POLL);
                }
            }
            // a loopback at the rate macOS remembered for it is silent too
            let heard =
                || devices.set_rate(rate).is_ok() && shared.in_peak[0].load(Ordering::Relaxed) != 0;
            if !settles(heard) {
                // CoreAudio may fail to stop a callback that isn't running right, as in `abandon`
                std::mem::forget(callback);
                return Err(if runs() { NO_SOUND } else { ASLEEP }.into());
            }
            // while the probe plays: without a writer there is no headroom
            thread::sleep(MEASURE);
            let headroom = devices.headroom();
            drop(probe);
            let actual_buffer = effective_buffer(shared.buffer.load(Ordering::Relaxed), buffer);
            reported_buffer = actual_buffer;
            let base_latency =
                reported_latency(device, output, actual_buffer, rate, params.limiter);
            dry_latency = switched_latency(base_latency, rate, params.limiter, false);
            let margin = frames_in(ADVANCE_MARGIN_MS, rate.into()) as u32;
            let mut advance = 0;
            if let Some((min_headroom, ..)) = headroom {
                let want = safe_advance(aggregate_input_offset(device), min_headroom, margin);
                if want > 0 && devices.set_advance(want).is_ok() {
                    advance = want;
                }
            }
            // no picture sync is worse than no EQ, so this may fail, and the guard retries it
            let latency = base_latency.saturating_sub(advance);
            let latency_set = devices.set_latency(latency).is_ok();
            // it stops the virtual output's IO for a moment, so it comes after the probe and before apps play
            let latency_reported =
                settles(|| get(devices.output, LATENCY, SCOPE_OUTPUT) == Ok(latency));
            // only now that it plays, so nothing is lost
            route = Some(Route::new(
                devices,
                output,
                rate,
                base_latency,
                advance,
                !(latency_set && latency_reported),
            )?);
            // `route` does it from here on
            std::mem::forget(give_back);
        }
        Ok(NativeIo {
            route,
            latency_fixed: dry_latency.saturating_sub(2u32.saturating_mul(reported_buffer)),
            buffer_watch: Cell::new(BufferWatch::new(reported_buffer)),
            limiter: Cell::new(params.limiter),
            _io: io,
            _overloads: overloads,
            source,
            _callback: callback,
            shared,
            output,
            rate,
            own,
            // the probe and the latency change above miss cycles before any app plays into it
            overloads_before: OVERLOADS.load(Ordering::Relaxed),
        })
    }

    /// Has the virtual output report the limiter's delay or no longer, for `set_params` that switch it. That stops
    /// the output's IO for a moment, so this waits for it: the sound must not fade in again before.
    pub fn report_limiter_delay(&self, enabled: bool) {
        self.limiter.set(enabled);
        if let Some(route) = &self.route {
            let dry = self.buffer_watch.get().dry_latency(self.latency_fixed);
            let base_latency = switched_latency(dry, self.rate, false, enabled);
            let target = route.set_base_latency(base_latency);
            // `sync_route` goes on asking when it takes longer
            settles(|| route.reported_latency() == Some(target));
        }
    }

    /// Switching the limiter also switches its delay, which only stays unheard once the output has faded out.
    pub fn set_params(&self, params: &Params) {
        self.limiter.set(params.limiter);
        // the only writer: IoProcGuard's raw pointer keeps NativeIo from being Sync
        self.shared.params.write(params);
    }

    /// Edits the live tap in place; the loopback can't leave anyone out.
    pub fn set_call_apps(&self, call_apps: &[ObjectId]) -> Result<(), String> {
        let Source::Tap(dev) = &self.source else {
            return Ok(());
        };
        let desc = tap_description(self.output, self.own, call_apps)?;
        desc.set_uuid(&dev.tap_uid)?;
        dev.tap.set_description(&desc)
    }

    /// Frames from an app playing a sound to the speaker on the driver's path; the tap's delay is macOS's own and
    /// isn't known.
    pub fn latency(&self) -> Option<u32> {
        self.route.as_ref().map(Route::latency)
    }

    /// Whether the sound comes from the driver.
    pub fn low_latency(&self) -> bool {
        matches!(self.source, Source::Loopback { .. })
    }

    /// Keeps macOS playing into the driver when the output it stands for gets picked, and moves the
    /// reported latency when the callback buffer size changes for real.
    pub fn sync_route(&self) {
        if let Some(route) = &self.route {
            let mut watch = self.buffer_watch.get();
            if watch
                .observe(self.shared.buffer.load(Ordering::Relaxed), Instant::now())
                .is_some()
            {
                let dry = watch.dry_latency(self.latency_fixed);
                let base_latency = switched_latency(dry, self.rate, false, self.limiter.get());
                route.set_base_latency(base_latency);
            }
            self.buffer_watch.set(watch);
            route.sync();
        }
    }

    /// Whether the callback also feeds the analyzer's Ring with the sound before the EQ.
    pub fn set_analyze(&self, on: bool) {
        self.shared.analyze.store(on, Ordering::Relaxed);
    }

    /// None when no callback ran since the last call.
    pub fn meters(&self) -> Option<Meters> {
        Some(Meters {
            overloads: OVERLOADS.load(Ordering::Relaxed) - self.overloads_before,
            ..self.shared.take_meters()?
        })
    }

    /// Clipped samples since `start`.
    pub fn clipped(&self) -> u64 {
        self.shared.clipped.load(Ordering::Relaxed)
    }

    pub fn health(&self) -> Health {
        if get::<u32>(self.output, DEVICE_IS_ALIVE, SCOPE_GLOBAL).unwrap_or(0) == 0 {
            return Health::OutputGone;
        }
        match rate_of(self.output) {
            None => Health::OutputGone,
            Some(rate) if rate != self.rate => Health::RateChanged(rate),
            _ if self.shared.stalled() => Health::Stalled,
            _ if self.route.as_ref().is_some_and(Route::broken) => Health::Stalled,
            _ => Health::Running,
        }
    }

    /// Frames per callback the device really uses.
    pub fn buffer(&self) -> u32 {
        self.shared.buffer.load(Ordering::Relaxed)
    }

    /// Closes a broken one; the callback is freed only if CoreAudio confirms the IOProc stopped and was
    /// destroyed, otherwise it is left leaked so a still-running callback can't touch freed memory.
    pub fn abandon(self) {}

    /// Drops it without touching CoreAudio objects, whose ids are stale after coreaudiod restarted.
    pub fn forget(self) {
        driver::forget();
        // leaks the Callback too, in case the old IO thread is still in it
        std::mem::forget(self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spectrum::Analyzer;
    use crate::tap::device_by_uid;
    use std::process::{Child, Command};
    use std::ptr::null_mut;

    fn params(v: f64) -> Params {
        Params {
            coeffs: [[v; 5]; N_BANDS],
            preamp_db: v,
            limiter: v % 2.0 == 1.0,
            mute: v % 2.0 == 0.0,
        }
    }

    fn stream(channels: u32, terminal: u32) -> Stream {
        let format = StreamFormat {
            rate: 48000.0,
            id: LINEAR_PCM,
            flags: FLAG_IS_FLOAT,
            bytes_per_packet: 4 * channels,
            frames_per_packet: 1,
            bytes_per_frame: 4 * channels,
            channels,
            bits: 32,
            reserved: 0,
        };
        Stream { format, terminal }
    }

    fn buffer(channels: u32, samples: &mut [f32]) -> AudioBuffer {
        AudioBuffer {
            channels,
            size: size_of_val(samples) as u32,
            data: samples.as_mut_ptr().cast(),
        }
    }

    fn callback(tap_index: usize, scratch: usize) -> Callback {
        Callback {
            shared: Arc::new(Shared::new(0)),
            ring: Arc::new(Ring::new()),
            dsp: Dsp::new(48000.0, &Params::new(&[], 0.0, false, false, 48000.0)),
            seen: 0,
            tap_index,
            rate: 48000.0,
            scratch: vec![[0.0; 2]; scratch],
            others: 0,
            others_delay: VecDeque::new(),
        }
    }

    #[test]
    fn native_io_is_send_and_formats_match_c() {
        fn send<T: Send>() {}
        send::<NativeIo>();
        assert_eq!(size_of::<StreamFormat>(), 40);
    }

    #[test]
    fn native_advance_stays_within_the_headroom() {
        assert_eq!(safe_advance(204, u32::MAX, 72), 0);
        assert_eq!(safe_advance(0, 204, 72), 0);
        assert_eq!(safe_advance(204, 71, 72), 0);
        // measured on a USB interface
        assert_eq!(safe_advance(204, 204, 72), 132);
        assert_eq!(safe_advance(204, 5000, 72), 204);
        assert_eq!(safe_advance(5000, 5000, 72), 512);
    }

    #[test]
    fn native_tap_is_the_input_after_the_devices_own() {
        let line = u32::from_be_bytes(*b"line");
        let mono = stream(1, line);
        let stereo = stream(2, line);
        let tap = stream(2, 0);
        assert_eq!(tap_index(&[], &[tap]), Ok(0));
        assert_eq!(tap_index(&[stereo], &[stereo, tap]), Ok(1));
        assert_eq!(tap_index(&[mono, mono], &[mono, mono, tap]), Ok(2));
        assert!(tap_index(&[stereo], &[tap, stereo]).is_err());
        assert!(tap_index(&[mono], &[tap, mono]).is_err());
        assert!(tap_index(&[stereo], &[tap]).is_err());
        assert!(tap_index(&[], &[]).is_err());
        assert!(tap_index(&[], &[tap, tap]).is_err());
        let mut int16 = tap;
        int16.format.bits = 16;
        assert!(tap_index(&[], &[int16]).is_err());
    }

    #[test]
    fn native_reads_the_tap_in_pieces_and_pads_with_silence() {
        let tap = [1.0, -1.0, 2.0, -2.0, 3.0, -3.0];
        let mut out = [[9.0; 2]; 2];
        read_tap(&tap, 2, 0, &mut out);
        assert_eq!(out, [[1.0, -1.0], [2.0, -2.0]]);
        read_tap(&tap, 2, 2, &mut out);
        assert_eq!(out, [[3.0, -3.0], [0.0; 2]]);
        read_tap(&tap, 2, 4, &mut out);
        assert_eq!(out, [[0.0; 2]; 2]);
        read_tap(&[], 2, 0, &mut out);
        assert_eq!(out, [[0.0; 2]; 2]);
        // four channels, like some USB interfaces: the first two
        read_tap(&[1.0, 2.0, 9.0, 9.0, 3.0, 4.0, 9.0, 9.0], 4, 1, &mut out);
        assert_eq!(out[0], [3.0, 4.0]);
        assert_eq!(out[1], [0.0; 2]);
    }

    #[test]
    fn native_writes_the_first_two_channels_of_any_layout() {
        let frames = [[1.0, -1.0], [2.0, -2.0]];
        // one buffer of four channels, from the second frame on
        let mut quad = [0.0; 12];
        // SAFETY: the buffers point at the live arrays, here and below
        unsafe { write_output(&[buffer(4, &mut quad)], 1, &frames) };
        assert_eq!(
            quad,
            [0., 0., 0., 0., 1., -1., 0., 0., 2., -2., 0., 0.],
            "interleaved"
        );
        // one buffer per channel
        let (mut l, mut r, mut c) = ([0.0; 2], [0.0; 2], [0.0; 2]);
        let list = [buffer(1, &mut l), buffer(1, &mut r), buffer(1, &mut c)];
        unsafe { write_output(&list, 0, &frames) };
        assert_eq!((l, r, c), ([1.0, 2.0], [-1.0, -2.0], [0.0; 2]));
        // two stereo buffers, the first switched off
        let mut second = [0.0; 4];
        let off = AudioBuffer {
            channels: 2,
            size: 16,
            data: null_mut(),
        };
        unsafe { write_output(&[off, buffer(2, &mut second)], 0, &frames) };
        assert_eq!(second, [0.0; 4]);
    }

    #[test]
    fn native_callback_always_fills_the_output() {
        let mut cb = callback(1, 3);
        cb.shared.analyze.store(true, Ordering::Relaxed);
        let mut mic = [0.7f32; 20];
        let mut tap = [0.5f32; 20];
        // ten frames through a scratch of three
        let mut out = [9.0f32; 40];
        let input = [buffer(2, &mut mic), buffer(2, &mut tap)];
        // SAFETY: the buffers point at the live arrays, here and below
        unsafe { cb.run(&input, &[buffer(4, &mut out)]) };
        assert!(out.iter().all(|&v| v != 9.0));
        assert!(out.chunks(4).all(|f| f[2..] == [0.0; 2]));
        assert_eq!(cb.shared.buffer.load(Ordering::Relaxed), 10);
        assert_eq!(cb.shared.frames.load(Ordering::Relaxed), 10);
        assert!(cb.shared.last.load(Ordering::Relaxed) > 0);
        // no input at all, or only the microphone: silence
        for input in [&[][..], &input[..1]] {
            let mut cb = callback(1, 64);
            out.fill(9.0);
            unsafe { cb.run(input, &[buffer(4, &mut out)]) };
            assert_eq!(out, [0.0; 40]);
        }
        unsafe { cb.run(&input, &[]) };
    }

    #[test]
    fn native_callback_passes_the_other_channels() {
        // two seconds, so the fade-in is over at the end
        const FRAMES: usize = 96_000;
        let mut cb = callback(0, 512);
        cb.dsp = Dsp::new(48000.0, &Params::new(&[], 0.0, true, false, 48000.0));
        (cb.others, cb.others_delay) = (2, others_delay(2, 48000.0, true));
        let mut tap = [0.0, 0.0, 0.25, -0.5].repeat(FRAMES);
        let mut out = vec![9.0f32; 4 * FRAMES];
        let input = [buffer(4, &mut tap)];
        // SAFETY: the buffers point at the live arrays, here and below
        unsafe { cb.run(&input, &[buffer(4, &mut out)]) };
        assert_eq!(out[out.len() - 4..], [0.0, 0.0, 0.25, -0.5]);
        // it fades in with the rest, without a jump
        assert!(out[2] < 0.001);
        assert!(out.chunks(4).is_sorted_by_key(|f| f[2]));
        // the tap's sound starts at once, so its own onset comes after the delay
        let delay = 4 * lookahead_frames(48000.0, true);
        assert!(out[..delay].iter().all(|&v| v == 0.0));
        assert!(out[delay + 2] < 0.003);
        let steps = out[delay..].chunks(4).zip(out[delay + 4..].chunks(4));
        assert!(steps.map(|(a, b)| b[2] - a[2]).all(|d| d < 0.001));
        // an output with other channels than the tap has no place for them
        let mut six = vec![9.0f32; 6 * FRAMES];
        unsafe { cb.run(&input, &[buffer(6, &mut six)]) };
        assert_eq!(six[six.len() - 4..], [0.0; 4]);
    }

    #[test]
    fn native_callback_delays_the_other_channels_with_the_first_two() {
        const AT: usize = 100;
        for limiter in [true, false] {
            // blocks shorter than the delay, across two callbacks
            let mut cb = callback(0, 7);
            (cb.others, cb.others_delay) = (2, others_delay(2, 48000.0, limiter));
            let capacity = cb.others_delay.capacity();
            cb.dsp = Dsp::new(48000.0, &Params::new(&[], 0.0, limiter, false, 48000.0));
            let mut tap = [0.0f32; 4 * 256];
            tap[4 * AT..][..4].fill(0.5);
            let mut out = [9.0f32; 4 * 256];
            for (tap, out) in tap.chunks_mut(4 * 128).zip(out.chunks_mut(4 * 128)) {
                // SAFETY: the buffers point at the live arrays
                unsafe { cb.run(&[buffer(4, tap)], &[buffer(4, out)]) };
            }
            let delay = lookahead_frames(48000.0, limiter);
            assert_eq!(delay, if limiter { 24 } else { 0 });
            for ch in 0..4 {
                let heard: Vec<usize> = (0..256).filter(|f| out[4 * f + ch] != 0.0).collect();
                assert_eq!(heard, [AT + delay], "channel {ch}, limiter {limiter}");
            }
            assert_eq!(cb.others_delay.capacity(), capacity);
        }
    }

    #[test]
    fn native_callback_switches_the_limiter_unheard_while_muted() {
        const AT: usize = 100;
        let set = |limiter, mute| Params::new(&[], 0.0, limiter, mute, 48000.0);
        for last in [true, false] {
            let mut cb = callback(0, 7);
            cb.dsp = Dsp::new(48000.0, &set(true, true));
            (cb.others, cb.others_delay) = (2, others_delay(2, 48000.0, true));
            let capacity = cb.others_delay.capacity();
            for limiter in [true, false, true, last] {
                cb.shared.params.write(&set(limiter, true));
                let (mut tap, mut out) = ([0.5f32; 4 * 128], [9.0f32; 4 * 128]);
                // SAFETY: the buffers point at the live arrays, here and below
                unsafe { cb.run(&[buffer(4, &mut tap)], &[buffer(4, &mut out)]) };
                assert_eq!(out, [0.0; 4 * 128]);
                assert_eq!(cb.others_delay.len(), if limiter { 48 } else { 0 });
                assert_eq!(cb.others_delay.capacity(), capacity);
            }
            // what the delay held is gone or silent, then all channels come together
            unsafe {
                let (mut tap, mut out) = ([0.0f32; 4 * 128], [9.0f32; 4 * 128]);
                cb.run(&[buffer(4, &mut tap)], &[buffer(4, &mut out)]);
            }
            cb.shared.params.write(&set(last, false));
            let (mut tap, mut out) = ([0.0f32; 4 * 256], [9.0f32; 4 * 256]);
            tap[4 * AT..][..4].fill(0.5);
            unsafe { cb.run(&[buffer(4, &mut tap)], &[buffer(4, &mut out)]) };
            let delay = if last { 24 } else { 0 };
            for ch in 0..4 {
                let heard: Vec<usize> = (0..256).filter(|f| out[4 * f + ch] != 0.0).collect();
                assert_eq!(heard, [AT + delay], "channel {ch}, limiter {last}");
            }
        }
    }

    #[test]
    fn native_buffer_fits_the_output_and_the_aggregate() {
        let output = [15.0, 4096.0];
        assert_eq!(clamp_buffer(16, output, None), 16);
        assert_eq!(clamp_buffer(16, output, Some([32.0, 4096.0])), 32);
        assert_eq!(clamp_buffer(16, output, Some([64.0, 4096.0])), 64);
        assert_eq!(clamp_buffer(16, [32.0, 4096.0], None), 32);
        assert_eq!(clamp_buffer(16, [32.0, 4096.0], Some([64.0, 4096.0])), 64);
        assert_eq!(clamp_buffer(8192, output, Some([32.0, 2048.0])), 2048);
    }

    #[test]
    fn native_latency_counts_the_real_buffer_and_the_limiter() {
        assert_eq!(effective_buffer(64, 16), 64);
        assert_eq!(effective_buffer(0, 16), 16);
        let latency =
            |actual, limiter| total_latency(effective_buffer(actual, 16), 300, 48000, limiter);
        assert_eq!(latency(64, false), 428);
        assert_eq!(latency(0, false), 332);
        assert_eq!(latency(64, true) - latency(64, false), 24);
    }

    #[test]
    fn native_latency_follows_the_limiter_without_drift() {
        for (start, base) in [(true, 452), (false, 428)] {
            let dry = switched_latency(base, 48000, start, false);
            assert_eq!(dry, 428);
            for (limiter, want) in [(true, 452), (false, 428), (true, 452), (true, 452)] {
                assert_eq!(switched_latency(dry, 48000, false, limiter), want);
                assert_eq!(total_latency(64, 300, 48000, limiter), want);
            }
        }
    }

    #[test]
    fn native_callback_without_the_tap_is_a_stall() {
        let shared = Arc::new(Shared::new(4));
        let mut cb = Callback {
            shared: shared.clone(),
            ring: Arc::new(Ring::new()),
            dsp: Dsp::new(48000.0, &Params::new(&[], 0.0, false, false, 48000.0)),
            seen: 0,
            tap_index: 0,
            rate: 48000.0,
            scratch: vec![[0.0; 2]; 4],
            others: 0,
            others_delay: VecDeque::new(),
        };
        let (mut tap, mut out) = ([0.5f32; 8], [1.0f32; 8]);
        let list = |s: &mut [f32]| AudioBuffer {
            channels: 2,
            size: 32,
            data: s.as_mut_ptr().cast(),
        };
        let (input, output) = ([list(&mut tap)], [list(&mut out)]);
        // SAFETY: both lists describe the live arrays above
        unsafe { cb.run(&[], &output) };
        assert_eq!(shared.last.load(Ordering::Relaxed), 0);
        // SAFETY: as above
        unsafe { cb.run(&input, &output) };
        assert_ne!(shared.last.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn native_meters_cover_the_time_since_the_last_call() {
        let s = Shared::new(0);
        let block = |peak: f32, sum: f64| BlockStats {
            in_peak: [peak, 0.0],
            in_sum_sq: [sum, 0.0],
            out_peak: [0.0, peak],
            out_sum_sq: [0.0, sum],
            clipped: 3,
        };
        s.record(10, &block(0.5, 1.0));
        s.record(10, &block(0.25, 4.0));
        let m = s.take_meters().unwrap();
        assert_eq!((m.in_peak, m.out_peak), ([0.5, 0.0], [0.0, 0.5]));
        assert!((m.in_rms[0] - 0.5).abs() < 1e-6 && (m.out_rms[1] - 0.5).abs() < 1e-6);
        assert_eq!(s.clipped.load(Ordering::Relaxed), 6);
        assert_eq!(s.take_meters(), None);
    }

    #[test]
    fn native_stalls_only_after_two_quiet_seconds() {
        let mut s = Shared::new(0);
        assert!(!s.stalled());
        s.epoch -= Duration::from_secs(5);
        assert!(s.stalled());
        s.last.store(4_000_000_000, Ordering::Relaxed);
        assert!(!s.stalled());
    }

    #[test]
    fn native_params_handoff_is_never_torn() {
        const LAST: u64 = 200_000;
        let h = Handoff::new();
        let mut seen = 0;
        assert_eq!(h.read(&mut seen), None);
        thread::scope(|s| {
            s.spawn(|| (1..=LAST).for_each(|v| h.write(&params(v as f64))));
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut last = 0.0;
            while last < LAST as f64 {
                assert!(Instant::now() < deadline, "stuck at {last}");
                if let Some(p) = h.read(&mut seen) {
                    assert_eq!(p, params(p.preamp_db));
                    assert!(p.preamp_db > last);
                    last = p.preamp_db;
                }
            }
        });
        assert_eq!(h.read(&mut seen), None);
    }

    #[test]
    fn native_stream_errors_do_not_fall_back_to_a_global_tap() {
        assert!(tap_description_with(0, 0, &[], Err(-50)).is_err());
        assert!(tap_uses_device(Err(-50)).is_err());
        assert_eq!(tap_uses_device(Ok(Vec::new())), Ok(false));
        let line = u32::from_be_bytes(*b"line");
        assert_eq!(tap_uses_device(Ok(vec![stream(1, line)])), Ok(false));
        assert_eq!(tap_uses_device(Ok(vec![stream(2, 0)])), Ok(true));
    }

    #[test]
    fn native_tap_index_rejects_stream_enumeration_failures() {
        let tap = stream(2, 0);
        let line = u32::from_be_bytes(*b"line");
        assert!(tap_index_from(Err(-50), Ok(vec![tap])).is_err());
        assert!(tap_index_from(Ok(vec![stream(1, line)]), Err(-50)).is_err());
        assert_eq!(tap_index_from(Ok(Vec::new()), Ok(vec![tap])), Ok(0));
        assert!(tap_index_from(Ok(Vec::new()), Ok(vec![stream(1, line), tap])).is_err());
    }

    #[test]
    fn native_callback_sanitizes_other_channels() {
        for limiter in [true, false] {
            let mut cb = callback(0, 64);
            cb.others = 2;
            cb.others_delay = others_delay(2, 48000.0, limiter);
            cb.dsp = Dsp::new(48000.0, &Params::new(&[], 0.0, limiter, false, 48000.0));
            let mut tap = [0.0f32; 4 * 128];
            for frame in tap.as_chunks_mut::<4>().0 {
                frame[2] = f32::NAN;
                frame[3] = f32::INFINITY;
            }
            let mut out = [9.0f32; 4 * 128];
            // SAFETY: the buffers point at the live arrays
            unsafe { cb.run(&[buffer(4, &mut tap)], &[buffer(4, &mut out)]) };
            assert!(out.iter().all(|v| v.is_finite()));
            assert!(
                out.as_chunks::<4>()
                    .0
                    .iter()
                    .all(|f| f[2] == 0.0 && f[3] == 0.0)
            );
            assert!(cb.others_delay.iter().all(|v| v.is_finite()));
        }
    }

    #[test]
    fn native_latency_follows_a_sustained_callback_buffer_change() {
        let t = Instant::now();
        let mut watch = BufferWatch::new(64);
        assert_eq!(watch.observe(96, t), None);
        assert_eq!(
            watch.observe(96, t + BUFFER_SETTLE - Duration::from_millis(1)),
            None
        );
        // a glitch back to the old size resets the candidate
        assert_eq!(watch.observe(64, t + BUFFER_SETTLE), None);
        assert_eq!(watch.observe(96, t + BUFFER_SETTLE), None);
        let later = t + BUFFER_SETTLE * 2;
        assert_eq!(watch.observe(96, later), Some(96));
        assert_eq!(watch.reported, 96);
        assert_eq!(watch.observe(0, later), None);
        assert_eq!(watch.dry_latency(300), 492);
    }

    const SPEAKERS: &str = "MacBook Pro Speakers";
    const NOISE_ENV: &str = "EONEQ_TEST_NOISE";

    /// White noise peaking at -66 dBFS on every channel.
    unsafe extern "C" fn noise_proc(
        _device: ObjectId,
        _now: *const c_void,
        _input: *const c_void,
        _input_time: *const c_void,
        output: *mut c_void,
        _output_time: *const c_void,
        _client: *mut c_void,
    ) -> i32 {
        static SEED: AtomicU32 = AtomicU32::new(1);
        let mut x = SEED.load(Ordering::Relaxed);
        // SAFETY: this cycle's output list
        for v in unsafe { buffers(output.cast_const()) }
            .iter()
            .flat_map(|b| unsafe { samples(b) })
        {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            *v = (x as f32 / u32::MAX as f32 - 0.5) * 0.001;
        }
        SEED.store(x, Ordering::Relaxed);
        0
    }

    /// Runs the real graph on the built-in speakers, tapping only a child copy of this test that plays quiet noise
    /// there (afplay would play to the default output). Needs CoreAudio and Audio Capture permission.
    #[test]
    #[ignore]
    fn native_io_runs_on_the_speakers() {
        let device = find_output(SPEAKERS).unwrap().expect("built-in speakers");
        if std::env::var_os(NOISE_ENV).is_some() {
            let mut io = IoProcGuard::create(device, noise_proc, null_mut()).unwrap();
            io.start().unwrap();
            thread::sleep(Duration::from_secs(10));
            return;
        }
        struct Kill(Child);
        impl Drop for Kill {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let child = Kill(
            Command::new(std::env::current_exe().unwrap())
                .args(["--ignored", "--exact"])
                .arg("native::tests::native_io_runs_on_the_speakers")
                .env(NOISE_ENV, "1")
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let noise = loop {
            if let Some(p) = tap::process_object(child.0.id() as i32) {
                break p;
            }
            assert!(Instant::now() < deadline, "the child has no process object");
            thread::sleep(Duration::from_millis(50));
        };
        let desc = TapDescription::mix_of(&[noise]).unwrap();
        desc.set_private(true);
        desc.set_name(AGGREGATE_NAME);
        let own = tap::process_object(std::process::id() as i32).unwrap();
        // the rate it already runs at, so nothing is switched
        let rate = rate_of(device).unwrap();
        let flat = Params::new(&[], 0.0, false, false, rate.into());
        let ring = Arc::new(Ring::new());
        let io =
            NativeIo::open(Via::Tap(&desc), own, device, rate, 256, &flat, ring.clone()).unwrap();
        println!("TCC {:?}", tap::tcc_preflight());
        println!("in {:?}", streams(io.source.aggregate(), SCOPE_INPUT));
        // `tap_index` relies on an aggregate passing these through
        let terminals = |id| -> Vec<u32> {
            let streams = streams(id, SCOPE_OUTPUT).unwrap();
            streams.iter().map(|s| s.terminal).collect()
        };
        println!("out terminals {:x?}", terminals(device));
        assert_eq!(terminals(io.source.aggregate()), terminals(device));
        io.set_analyze(true);
        thread::sleep(Duration::from_secs(1));
        for _ in 0..3 {
            let before = io.shared.frames.load(Ordering::Relaxed);
            thread::sleep(Duration::from_secs(1));
            let frames = io.shared.frames.load(Ordering::Relaxed) - before;
            let (health, buffer) = (io.health(), io.buffer());
            let m = io.meters().expect("no callback");
            println!("{health:?}, {frames} frames in 1 s by {buffer}, {m:?}");
            assert!(m.in_peak[0] > 0.0 && m.out_peak[0] > 0.0);
            assert_eq!(health, Health::Running);
            assert!(frames.abs_diff(rate.into()) < u64::from(rate) / 20);
        }
        let mut analyzer = Analyzer::new();
        analyzer.update(&ring, &[[500.0, 0.0], [1000.0, 0.0], [2000.0, 0.0]], 0.0);
        println!("tapped noise: {:?} dB", analyzer.db());
        assert!(analyzer.db().iter().all(|&db| db > -150.0), "silent tap");
        drop(io);
        let deadline = Instant::now() + Duration::from_secs(2);
        while device_by_uid(AGGREGATE_UID).is_some() {
            assert!(Instant::now() < deadline, "the aggregate outlived the drop");
            thread::sleep(Duration::from_millis(50));
        }
    }
}
