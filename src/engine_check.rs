//! Hand-run checks of the native engine: an offline null against camilladsp and a live latency measurement.

use crate::audio::AudioBuffer;
use crate::dsp::{Dsp, Params};
use crate::eq::{Band, Kind, Settings, coeffs, effective_preamp, standalone_config};
use crate::tap::{
    AggregateSpec, IoProcGuard, ObjectId, TapDescription, TapDevice, nominal_rate, process_object,
};
use serde_json::json;
use std::ffi::c_void;
use std::fs::File;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

type Frames = Vec<[f64; 2]>;

/// Removed on drop, so a failed assert leaves nothing behind.
struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Uniform noise from a fixed seed, different on each channel.
fn noise(frames: usize, level: f64) -> Vec<[f32; 2]> {
    let mut seed = [0x9E37_79B9_7F4A_7C15u64, 0xD1B5_4A32_D192_ED03];
    let mut next = |c: usize| {
        let s = &mut seed[c];
        *s ^= *s << 13;
        *s ^= *s >> 7;
        *s ^= *s << 17;
        (((*s >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0) * level) as f32
    };
    (0..frames).map(|_| [next(0), next(1)]).collect()
}

fn run_camilladsp(dir: &Path, s: &Settings, input: &[[f32; 2]]) -> Frames {
    let (inp, out, conf, log) = (
        dir.join("in.raw"),
        dir.join("out.raw"),
        dir.join("config.json"),
        dir.join("log.txt"),
    );
    let bytes: Vec<u8> = input
        .iter()
        .flatten()
        .flat_map(|&v| f64::from(v).to_le_bytes())
        .collect();
    std::fs::write(&inp, bytes).unwrap();
    let mut config = standalone_config(s, 1024);
    config["devices"] = json!({
        "samplerate": s.samplerate,
        "chunksize": 1024,
        "capture": {"type": "RawFile", "channels": 2, "filename": inp, "format": "F64_LE"},
        "playback": {"type": "File", "channels": 2, "filename": out, "format": "F64_LE"},
    });
    std::fs::write(&conf, config.to_string()).unwrap();
    let _ = std::fs::remove_file(&out);
    let logf = File::create(&log).unwrap();
    let mut child = Command::new(crate::engine::binary_path())
        .arg(&conf)
        .stdout(logf.try_clone().unwrap())
        .stderr(logf)
        .spawn()
        .expect("camilladsp in the app's data folder");
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("camilladsp timed out");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(
        status.success(),
        "{}",
        std::fs::read_to_string(&log).unwrap_or_default()
    );
    std::fs::read(&out)
        .unwrap()
        .as_chunks::<16>()
        .0
        .iter()
        .map(|f| [0, 8].map(|i| f64::from_le_bytes(f[i..i + 8].try_into().expect("8-byte sample"))))
        .collect()
}

fn run_native(s: &Settings, input: &[[f32; 2]]) -> Frames {
    let rate = f64::from(s.samplerate);
    let params = Params::new(&s.bands, effective_preamp(s), s.limiter, false, rate);
    let mut dsp = Dsp::new(rate, &params);
    let mut buf = input.to_vec();
    for block in buf.chunks_mut(512) {
        dsp.process(block);
    }
    buf.iter().map(|f| f.map(f64::from)).collect()
}

/// The harness self-check: preamp and a plain biquad cascade, no limiter.
fn run_reference(s: &Settings, input: &[[f32; 2]]) -> Frames {
    let gain = 10f64.powf(effective_preamp(s) / 20.0);
    let mut out: Frames = input
        .iter()
        .map(|f| f.map(|v| f64::from(v) * gain))
        .collect();
    for b in s.bands.iter().filter(|b| b.on) {
        let [b0, b1, b2, a1, a2] = coeffs(b, f64::from(s.samplerate));
        let mut z = [[0.0; 2]; 2];
        for f in &mut out {
            for (v, z) in f.iter_mut().zip(&mut z) {
                let y = b0 * *v + z[0];
                z[0] = b1 * *v - a1 * y + z[1];
                z[1] = b2 * *v - a2 * y;
                *v = y;
            }
        }
    }
    out
}

/// (error energy, reference energy) per channel of `a[i + lag]` against `b[i]` for i in `range`.
fn energies(a: &Frames, b: &Frames, lag: isize, range: std::ops::Range<usize>) -> [(f64, f64); 2] {
    let mut e = [(0.0, 0.0); 2];
    for i in range {
        let x = a[i.checked_add_signed(lag).unwrap()];
        for (c, e) in e.iter_mut().enumerate() {
            e.0 += (x[c] - b[i][c]).powi(2);
            e.1 += b[i][c].powi(2);
        }
    }
    e
}

/// The integer delay of `a` behind `b` that nulls best, and the worse channel's residual there in dB.
fn null(a: &Frames, b: &Frames, skip: usize) -> (isize, f64, f64) {
    const MAX_LAG: usize = 512;
    let end = a.len().min(b.len()) - MAX_LAG;
    assert!(end > skip + 8192, "output too short: {end} frames");
    let error = |lag| {
        let e = energies(a, b, lag, skip..skip + 8192);
        e[0].0 + e[1].0
    };
    let lag = (-(MAX_LAG as isize)..=MAX_LAG as isize)
        .min_by(|&x, &y| error(x).total_cmp(&error(y)))
        .unwrap();
    let e = energies(a, b, lag, skip..end);
    let residual = e
        .iter()
        .map(|&(err, sig)| 10.0 * (err / sig).log10())
        .fold(f64::NEG_INFINITY, f64::max);
    let rms = ((e[0].0 + e[1].0) / (2 * (end - skip)) as f64).sqrt();
    (lag, residual, 20.0 * rms.log10())
}

fn peak_db(x: &Frames) -> f64 {
    20.0 * x
        .iter()
        .flatten()
        .fold(0.0f64, |m, v| m.max(v.abs()))
        .log10()
}

/// `bands` as (kind, freq, gain, q), all on.
fn settings(rate: u32, preamp: f64, limiter: bool, bands: &[(Kind, f64, f64, f64)]) -> Settings {
    let mut s = Settings {
        samplerate: rate,
        auto_preamp: false,
        preamp,
        limiter,
        ..Settings::default()
    };
    for (b, &(kind, freq, gain, q)) in s.bands.iter_mut().zip(bands) {
        *b = Band {
            on: true,
            kind,
            freq,
            gain,
            q,
        };
    }
    s
}

/// Needs the camilladsp binary, no audio device.
#[test]
#[ignore]
fn native_matches_camilladsp() {
    use Kind::*;
    let mixed = [
        (Highpass, 30.0, 0.0, 0.71),
        (Lowshelf, 100.0, 4.0, 0.7),
        (Peaking, 200.0, -3.0, 1.0),
        (Peaking, 500.0, 6.0, 2.0),
        (Peaking, 1000.0, -8.0, 4.0),
        (Lowpass, 18000.0, 0.0, 0.71),
        (Peaking, 5000.0, -5.0, 1.0),
        (Highshelf, 10000.0, 4.0, 0.7),
    ];
    let boost = [
        (Lowshelf, 80.0, 12.0, 0.7),
        (Peaking, 60.0, 9.0, 4.0),
        (Peaking, 250.0, 12.0, 2.0),
        (Peaking, 1000.0, 12.0, 8.0),
        (Peaking, 2000.0, 9.0, 1.0),
        (Peaking, 4000.0, 9.0, 1.0),
        (Peaking, 8000.0, 6.0, 1.0),
        (Highshelf, 9000.0, 9.0, 0.7),
    ];
    let dir = TempDir(std::env::temp_dir().join(format!("camillatap-null-{}", std::process::id())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let mut failed = Vec::new();
    for rate in [44100, 48000, 96000] {
        let skip = rate as usize / 2;
        let quiet = noise(rate as usize * 4, 0.02);
        for (name, s) in [
            ("flat", settings(rate, 0.0, true, &[])),
            ("8 bands, preamp -6", settings(rate, -6.0, true, &mixed)),
            ("boost, limiter off", settings(rate, 0.0, false, &boost)),
        ] {
            let cdsp = run_camilladsp(&dir.0, &s, &quiet);
            // above the limit camilladsp would not be a linear reference
            assert!(peak_db(&cdsp) < -0.2, "{name}: {} dBFS", peak_db(&cdsp));
            let (ref_lag, ref_db, _) = null(&cdsp, &run_reference(&s, &quiet), skip);
            let (lag, db, _) = null(&cdsp, &run_native(&s, &quiet), skip);
            println!(
                "{rate} {name}: reference {ref_db:.1} dB (camilladsp delay {ref_lag}), \
                 native {db:.1} dB (camilladsp - native delay {lag})"
            );
            // NaN must fail too
            if !matches!(ref_db.partial_cmp(&-100.0), Some(std::cmp::Ordering::Less)) {
                failed.push(format!("{rate} {name}: self-check {ref_db:.1} dB"));
            }
            if !matches!(db.partial_cmp(&-100.0), Some(std::cmp::Ordering::Less)) {
                failed.push(format!("{rate} {name}: native {db:.1} dB"));
            }
        }
        let loud = noise(rate as usize * 4, 1.0);
        let s = settings(rate, 0.0, true, &mixed);
        let (cdsp, native) = (run_camilladsp(&dir.0, &s, &loud), run_native(&s, &loud));
        let (lag, _, diff) = null(&cdsp, &native, skip);
        let peak = peak_db(&native);
        println!(
            "{rate} loud: peak camilladsp {:.3} dBFS, native {peak:.3} dBFS, \
             RMS difference {diff:.1} dBFS (delay {lag})",
            peak_db(&cdsp)
        );
        if peak > -0.1 + 0.01 {
            failed.push(format!("{rate} loud: native peak {peak:.3} dBFS"));
        }
    }
    assert!(failed.is_empty(), "\n{}", failed.join("\n"));
}

/// The lag in `lags` where `y[i + lag]` best matches `x[i]`, and the normalized correlation there.
fn best_lag(x: &[f32], y: &[f32], lags: RangeInclusive<isize>) -> (isize, f64) {
    lags.map(|lag| {
        let (xs, ys) = (
            &x[(-lag).max(0).unsigned_abs().min(x.len())..],
            &y[lag.max(0).unsigned_abs().min(y.len())..],
        );
        let (mut xy, mut xx, mut yy) = (0.0, 0.0, 0.0);
        for (&a, &b) in xs.iter().zip(ys) {
            let (a, b) = (f64::from(a), f64::from(b));
            xy += a * b;
            xx += a * a;
            yy += b * b;
        }
        let norm = (xx * yy).sqrt();
        (lag, if norm > 0.0 { xy / norm } else { 0.0 })
    })
    .max_by(|a, b| a.1.total_cmp(&b.1))
    .expect("a non-empty lag range")
}

#[test]
fn best_lag_finds_a_synthetic_delay() {
    let x: Vec<f32> = noise(4000, 0.5).iter().map(|f| f[0]).collect();
    for delay in [0, 137, -52] {
        let y: Vec<f32> = (0..x.len() as isize)
            .map(|i| x.get((i - delay) as usize).map_or(0.0, |v| v * 0.3))
            .collect();
        let (lag, r) = best_lag(&x, &y, -300..=300);
        assert_eq!(lag, delay);
        assert!(r > 0.999, "{r}");
    }
}

/// One tap's mono mix, filled by its IOProc without allocating.
struct Capture {
    samples: Vec<AtomicU32>,
    len: AtomicUsize,
    /// Host and sample time of the first cycle; 0 until it has run.
    first_host: AtomicU64,
    first_sample: AtomicU64,
}

unsafe extern "C" fn capture_proc(
    _device: ObjectId,
    _now: *const c_void,
    input: *const c_void,
    input_time: *const c_void,
    _output: *mut c_void,
    _output_time: *const c_void,
    client: *mut c_void,
) -> i32 {
    if input.is_null() || input_time.is_null() {
        return 0;
    }
    // SAFETY: `client` is the Capture that outlives the IOProc; `input_time` is an AudioTimeStamp (f64 sample time,
    // u64 host time) and `input` an AudioBufferList, a u32 count and then the AudioBuffers at offset 8
    unsafe {
        let cap = &*client.cast::<Capture>();
        let sample = *input_time.cast::<f64>();
        let host = *input_time.byte_add(8).cast::<u64>();
        if cap.first_host.load(Ordering::Relaxed) == 0 {
            cap.first_sample.store(sample.to_bits(), Ordering::Relaxed);
            cap.first_host.store(host, Ordering::Release);
        }
        // by sample time, so a skipped cycle leaves a gap instead of shifting what follows
        let at = (sample - f64::from_bits(cap.first_sample.load(Ordering::Relaxed))) as usize;
        let count = *input.cast::<u32>() as usize;
        let buffers = std::slice::from_raw_parts(input.byte_add(8).cast::<AudioBuffer>(), count);
        for b in buffers {
            let ch = b.channels as usize;
            if ch == 0 || b.data.is_null() {
                continue;
            }
            let n = b.size as usize / 4 / ch;
            let data = std::slice::from_raw_parts(b.data.cast::<f32>(), n * ch);
            for (slot, frame) in cap.samples.iter().skip(at).zip(data.chunks_exact(ch)) {
                let v = f32::from_bits(slot.load(Ordering::Relaxed)) + frame.iter().sum::<f32>();
                slot.store(v.to_bits(), Ordering::Relaxed);
            }
            cap.len
                .fetch_max((at + n).min(cap.samples.len()), Ordering::Release);
        }
    }
    0
}

// same layout as the declaration in usage.rs, or the two clash
#[repr(C)]
struct Timebase {
    numer: u32,
    denom: u32,
}

unsafe extern "C" {
    fn mach_timebase_info(info: *mut Timebase) -> i32;
}

/// A running unmuted tap of one process. Fields drop in order: IOProc, device, then the buffer it writes.
struct Reader {
    _io: IoProcGuard,
    dev: TapDevice,
    cap: Box<Capture>,
}

impl Reader {
    fn start(var: &str, uid: &str) -> Reader {
        let pid: i32 = std::env::var(var)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| panic!("set {var} to a process id"));
        let process = process_object(pid).unwrap_or_else(|| panic!("{var}: no CoreAudio process"));
        let desc = TapDescription::mix_of(&[process]).unwrap();
        desc.set_private(true);
        desc.set_name(uid);
        let dev = TapDevice::create(
            &desc,
            &AggregateSpec {
                uid,
                name: uid,
                private: true,
                output_uid: None,
            },
        )
        .unwrap();
        // room for any rate up to 192 kHz over the measurement
        let cap = Box::new(Capture {
            samples: (0..192_000 * 3).map(|_| AtomicU32::new(0)).collect(),
            len: AtomicUsize::new(0),
            first_host: AtomicU64::new(0),
            first_sample: AtomicU64::new(0),
        });
        let client = std::ptr::from_ref::<Capture>(&cap).cast_mut().cast();
        let mut io = IoProcGuard::create(dev.aggregate.id, capture_proc, client).unwrap();
        io.start().unwrap();
        Reader { _io: io, dev, cap }
    }

    fn samples(&self) -> Vec<f32> {
        self.cap.samples[..self.cap.len.load(Ordering::Acquire)]
            .iter()
            .map(|v| f32::from_bits(v.load(Ordering::Relaxed)))
            .collect()
    }
}

/// Creates two taps: CAMILLATAP_SRC_PID is what plays into the EQ, CAMILLATAP_OUT_PID what plays its output.
#[test]
#[ignore]
fn latency_of_output_process() {
    let src = Reader::start("CAMILLATAP_SRC_PID", "dev.local.camillatap.test.src");
    let out = Reader::start("CAMILLATAP_OUT_PID", "dev.local.camillatap.test.out");
    std::thread::sleep(Duration::from_millis(2200));
    let rate = nominal_rate(src.dev.aggregate.id).expect("tap rate");
    assert_eq!(
        Some(rate),
        nominal_rate(out.dev.aggregate.id),
        "tap rates differ"
    );
    let host = |r: &Reader| r.cap.first_host.load(Ordering::Acquire);
    assert!(host(&src) != 0 && host(&out) != 0, "a tap never ran");
    let mut base = Timebase { numer: 0, denom: 0 };
    // SAFETY: writes the two u32s of mach_timebase_info_data_t
    assert_eq!(unsafe { mach_timebase_info(&mut base) }, 0);
    // seconds the output capture started after the source capture
    let offset = (host(&out) as i64 - host(&src) as i64) as f64 * f64::from(base.numer)
        / f64::from(base.denom)
        / 1e9;
    let (x, y) = (src.samples(), out.samples());
    drop((src, out));
    let window = &x[..x.len().min(rate as usize)];
    let lag = |delay: f64| ((delay - offset) * rate) as isize;
    let (best, r) = best_lag(window, &y, lag(-0.05)..=lag(0.5));
    println!(
        "added delay {:.2} ms, correlation {r:.3}",
        (offset + best as f64 / rate) * 1000.0
    );
}
