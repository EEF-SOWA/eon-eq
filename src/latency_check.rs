//! Hand-run latency measurement of the engine.

use crate::audio::AudioBuffer;
use crate::tap::{
    AggregateSpec, IoProcGuard, ObjectId, TapDescription, TapDevice, nominal_rate, process_object,
};
use std::ffi::c_void;
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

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
