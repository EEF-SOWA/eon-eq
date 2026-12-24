//! Realtime spectrum of the tapped audio: a wait-free sample ring the IOProc fills, and the FFT the UI runs on it.

use std::f32::consts::PI;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

// shortcut: one 8192-point FFT (5.9 Hz bins at 48 kHz), upgrade to multi-resolution if the lows look stepped
const N: usize = 8192;
const HALF: usize = N / 2;
const MASK: usize = N - 1;
const _: () = assert!(N.is_power_of_two());
/// The graph shows this many dB below full scale.
pub const RANGE_DB: f32 = 90.0;
/// Lifts the highs so music, which falls about this much per octave, reads flat.
const TILT_DB_OCT: f32 = 4.5;
const TILT_PIVOT_HZ: f32 = 1000.0;
const RELEASE_DB_S: f32 = 30.0;
const SILENT_DB: f32 = -200.0;
/// No new samples for this long means the IOProc stopped, so the spectrum falls instead of freezing.
const STALE_S: f32 = 0.1;

/// The newest `N` mono samples. One writer (the IOProc) and one reader; a torn read only blurs one frame.
pub struct Ring {
    buf: Box<[AtomicU32]>,
    pos: AtomicUsize,
    rate: AtomicU32,
}

impl Ring {
    pub fn new() -> Ring {
        Ring {
            buf: (0..N).map(|_| AtomicU32::new(0)).collect(),
            pos: AtomicUsize::new(0),
            rate: AtomicU32::new(0),
        }
    }

    #[cfg(test)]
    pub fn push(&self, v: f32) {
        let i = self.pos.load(Ordering::Relaxed);
        self.buf[i & MASK].store(v.to_bits(), Ordering::Relaxed);
        self.pos.store(i.wrapping_add(1), Ordering::Release);
    }

    /// Writes `count` mono samples produced by `sample` with one Release barrier at the end of the block.
    #[inline]
    pub fn push_block(&self, count: usize, mut sample: impl FnMut(usize) -> f32) {
        if count == 0 {
            return;
        }
        let mut i = self.pos.load(Ordering::Relaxed);
        for frame in 0..count {
            self.buf[i & MASK].store(sample(frame).to_bits(), Ordering::Relaxed);
            i = i.wrapping_add(1);
        }
        self.pos.store(i, Ordering::Release);
    }

    pub fn set_rate(&self, hz: u32) {
        self.rate.store(hz, Ordering::Relaxed);
    }

    /// Oldest to newest into `out`; the write position it was read at.
    #[cfg(test)]
    fn latest(&self, out: &mut [f32]) -> usize {
        let end = self.pos.load(Ordering::Acquire);
        let start = end & MASK;
        let first = N - start;
        for (dst, src) in out[..first].iter_mut().zip(&self.buf[start..]) {
            *dst = f32::from_bits(src.load(Ordering::Relaxed));
        }
        for (dst, src) in out[first..].iter_mut().zip(&self.buf[..start]) {
            *dst = f32::from_bits(src.load(Ordering::Relaxed));
        }
        end
    }

    /// Windowed real samples packed as even -> `re`, odd -> `im` for an N/2-point real-to-complex FFT.
    fn latest_packed_windowed(
        &self,
        window: &[f32],
        re: &mut [f32],
        im: &mut [f32],
        end: usize,
    ) {
        let start = end & MASK;
        let mut idx = start;
        let mut w = 0;
        for k in 0..HALF {
            let even = f32::from_bits(self.buf[idx].load(Ordering::Relaxed)) * window[w];
            idx = (idx + 1) & MASK;
            let odd = f32::from_bits(self.buf[idx].load(Ordering::Relaxed)) * window[w + 1];
            idx = (idx + 1) & MASK;
            re[k] = even;
            im[k] = odd;
            w += 2;
        }
    }
}

/// In-place radix-2 FFT of length `m` (power of two); `tw` holds e^(-2πik/N) for k < N/2, strided by `N / len`.
fn fft_radix2(re: &mut [f32], im: &mut [f32], tw: &[(f32, f32)]) {
    let m = re.len();
    let mut j = 0;
    for i in 1..m {
        let mut bit = m >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= m {
        let (half, step) = (len / 2, N / len);
        for start in (0..m).step_by(len) {
            for k in 0..half {
                let (c, s) = tw[k * step];
                let (a, b) = (start + k, start + k + half);
                let (tr, ti) = (re[b] * c - im[b] * s, re[b] * s + im[b] * c);
                (re[b], im[b]) = (re[a] - tr, im[a] - ti);
                re[a] += tr;
                im[a] += ti;
            }
        }
        len <<= 1;
    }
}

/// Power spectrum `|X[k]|^2` for k = 0..N/2 of an N-point real sequence packed into `(re, im)` (even/odd).
/// Runs an N/2-point complex FFT and unpacks the conjugate-symmetric bins in one pass.
fn rfft_power(re: &mut [f32], im: &mut [f32], tw: &[(f32, f32)], power: &mut [f32]) {
    fft_radix2(re, im, tw);
    let dc = re[0] + im[0];
    power[0] = dc * dc;
    let mid = HALF / 2;
    // k = N/4: W_N^(N/4) = -i, so X[N/4] = re[N/4] - i*im[N/4]
    power[mid] = re[mid] * re[mid] + im[mid] * im[mid];
    for k in 1..mid {
        let j = HALF - k;
        let (rk, ik) = (re[k], im[k]);
        let (rj, ij) = (re[j], im[j]);
        // even part Z_e[k] and odd part Z_o[k]
        let er = 0.5 * (rk + rj);
        let ei = 0.5 * (ik - ij);
        let or = 0.5 * (ik + ij);
        let oi = 0.5 * (rj - rk);
        let (c, s) = tw[k];
        // W_N^k * Z_o[k]
        let tr = or * c - oi * s;
        let ti = or * s + oi * c;
        let (xr, xi) = (er + tr, ei + ti);
        power[k] = xr * xr + xi * xi;
        // X[N/2 - k] = conj(Z_e[k] - W_N^k * Z_o[k])
        let (yr, yi) = (er - tr, ei - ti);
        power[j] = yr * yr + yi * yi;
    }
}

/// Precomputed bin lookup for one graph column.
#[derive(Clone, Copy)]
enum ColBin {
    AboveNyquist,
    MaxRange(usize, usize),
    Interp(usize, f32),
}

/// Cached column mapping and tilt for a fixed `(sample_rate, points)` grid.
struct GridCache {
    key: (u32, usize, u64, u64),
    bins: Vec<ColBin>,
    tilt: Vec<f32>,
}

impl GridCache {
    fn build(rate: f32, points: &[[f64; 2]]) -> Self {
        let key = grid_key(rate, points);
        let max_bin = (HALF - 1) as f32;
        let bin = |f: f64| (f as f32 * N as f32 / rate).min(max_bin);
        let mut bins = Vec::with_capacity(points.len());
        let mut tilt = Vec::with_capacity(points.len());
        for i in 0..points.len() {
            let f = points[i][0];
            tilt.push(TILT_DB_OCT * (f as f32 / TILT_PIVOT_HZ).log2());
            if f as f32 >= rate / 2.0 {
                bins.push(ColBin::AboveNyquist);
                continue;
            }
            let lo = points
                .get(i.wrapping_sub(1))
                .map_or(f, |p| (p[0] * f).sqrt());
            let hi = points.get(i + 1).map_or(f, |p| (p[0] * f).sqrt());
            let (a, b) = (bin(lo).ceil() as usize, bin(hi).floor() as usize);
            if a <= b {
                bins.push(ColBin::MaxRange(a, b));
            } else {
                let x = bin(f);
                bins.push(ColBin::Interp(x.floor() as usize, x.fract()));
            }
        }
        Self { key, bins, tilt }
    }
}

fn grid_key(rate: f32, points: &[[f64; 2]]) -> (u32, usize, u64, u64) {
    let first = points.first().map_or(0, |p| p[0].to_bits());
    let last = points.last().map_or(0, |p| p[0].to_bits());
    (rate.to_bits(), points.len(), first, last)
}

/// Power (1.0 = a full-scale sine) at each column using precomputed bin lookups.
fn columns_cached(power: &[f32], bins: &[ColBin], out: &mut Vec<f32>) {
    // a full-scale sine through the Hann window peaks at N/4
    const INV_FULL_SCALE: f32 = 1.0 / ((N as f32 / 4.0) * (N as f32 / 4.0));
    let last = power.len() - 1;
    out.clear();
    out.extend(bins.iter().map(|&b| {
        let p = match b {
            ColBin::AboveNyquist => return 0.0,
            ColBin::MaxRange(a, hi) => power[a..=hi].iter().copied().fold(0.0, f32::max),
            ColBin::Interp(k, t) => power[k] * (1.0 - t) + power[(k + 1).min(last)] * t,
        };
        p * INV_FULL_SCALE
    }));
}

/// The spectrum as drawn: one tilted, smoothed dB value per graph column, with meter-like ballistics.
pub struct Analyzer {
    window: Vec<f32>,
    tw: Vec<(f32, f32)>,
    re: Vec<f32>,
    im: Vec<f32>,
    power: Vec<f32>,
    grid: Option<GridCache>,
    scratch: Vec<f32>,
    live: Vec<f32>,
    shown: Vec<f32>,
    seen: usize,
    stale: f32,
}

impl Analyzer {
    pub fn new() -> Analyzer {
        let angle = |k: usize| 2.0 * PI * k as f32 / N as f32;
        Analyzer {
            window: (0..N).map(|k| 0.5 - 0.5 * angle(k).cos()).collect(),
            tw: (0..HALF)
                .map(|k| (angle(k).cos(), -angle(k).sin()))
                .collect(),
            re: vec![0.0; HALF],
            im: vec![0.0; HALF],
            power: vec![0.0; HALF],
            grid: None,
            scratch: Vec::new(),
            live: Vec::new(),
            shown: Vec::new(),
            seen: 0,
            stale: 0.0,
        }
    }

    /// Advances by `dt` s: rises to the newest spectrum at once and falls at RELEASE_DB_S. `points` are the
    /// response curve's points, so each value sits at a frequency the EQ gain is already known for.
    pub fn update(&mut self, ring: &Ring, points: &[[f64; 2]], dt: f32) {
        let rate = ring.rate.load(Ordering::Relaxed) as f32;
        let pos = ring.pos.load(Ordering::Acquire);
        self.stale = if pos == self.seen {
            self.stale + dt
        } else {
            0.0
        };
        if pos != self.seen && rate > 0.0 {
            self.seen = pos;
            ring.latest_packed_windowed(&self.window, &mut self.re, &mut self.im, pos);
            rfft_power(&mut self.re, &mut self.im, &self.tw, &mut self.power);
            let key = grid_key(rate, points);
            if self.grid.as_ref().is_none_or(|g| g.key != key) {
                self.grid = Some(GridCache::build(rate, points));
            }
            let grid = self.grid.as_ref().unwrap();
            columns_cached(&self.power, &grid.bins, &mut self.scratch);
            smooth_and_tilt(&self.scratch, &grid.tilt, &mut self.live);
        } else if self.stale > STALE_S {
            self.live.clear();
        }
        self.live.resize(points.len(), SILENT_DB);
        self.shown.resize(points.len(), SILENT_DB);
        for (s, &l) in self.shown.iter_mut().zip(&self.live) {
            *s = l.max(*s - RELEASE_DB_S * dt);
        }
    }

    /// dB per column, 0 at the top of the graph and -RANGE_DB at its bottom.
    pub fn db(&self) -> &[f32] {
        &self.shown
    }

    /// Something is still above the bottom of the graph, so the next frame differs from this one.
    pub fn moving(&self) -> bool {
        self.shown.iter().any(|&d| d > -RANGE_DB)
    }
}

/// `raw` (power) -> `out` (dB): a 7-column triangle (about 1/6 octave) takes the grass off the highs,
/// then the precomputed tilt. Averaging power, not dB, keeps a lone tone within 7 dB of its level.
fn smooth_and_tilt(raw: &[f32], tilt: &[f32], out: &mut Vec<f32>) {
    const W: [f32; 7] = [1.0, 2.0, 3.0, 4.0, 3.0, 2.0, 1.0];
    out.resize(raw.len(), SILENT_DB);
    for (i, (dst, &t)) in out.iter_mut().zip(tilt).enumerate() {
        let (mut sum, mut weight) = (0.0, 0.0);
        for (k, &w) in W.iter().enumerate() {
            if let Some(&d) = (i + k).checked_sub(3).and_then(|j| raw.get(j)) {
                sum += d * w;
                weight += w;
            }
        }
        // an overflow to inf would never fall again
        *dst = (10.0 * (sum / weight).log10()).clamp(SILENT_DB, 60.0) + t;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(ring: &Ring, hz: f32, samples: usize) {
        ring.set_rate(48000);
        ring.push_block(samples, |n| (2.0 * PI * hz * n as f32 / 48000.0).sin());
    }

    fn points() -> Vec<[f64; 2]> {
        crate::eq::response(&[], 48000.0, 400)
    }

    #[test]
    fn ring_keeps_the_newest_samples_in_order() {
        let ring = Ring::new();
        for n in 0..N + 10 {
            ring.push(n as f32);
        }
        let mut out = vec![0.0; N];
        assert_eq!(ring.latest(&mut out), N + 10);
        assert_eq!((out[0], out[N - 1]), (10.0, (N + 9) as f32));
    }

    #[test]
    fn ring_push_block_matches_push() {
        let a = Ring::new();
        let b = Ring::new();
        for n in 0..N + 37 {
            a.push(n as f32 * 0.25);
        }
        b.push_block(N - 13, |n| n as f32 * 0.25);
        b.push_block(50, |n| (N - 13 + n) as f32 * 0.25);
        let (mut oa, mut ob) = (vec![0.0; N], vec![0.0; N]);
        assert_eq!(a.latest(&mut oa), b.latest(&mut ob));
        assert_eq!(oa, ob);
    }

    #[test]
    fn real_fft_matches_direct_dft_on_multi_tone_signal() {
        let ring = Ring::new();
        ring.set_rate(48000);
        ring.push_block(N, |n| {
            let t = n as f32 / 48000.0;
            0.6 * (2.0 * PI * 440.0 * t).sin()
                + 0.3 * (2.0 * PI * 3000.0 * t).cos()
                + 0.1 * (2.0 * PI * 12000.0 * t).sin()
        });
        let mut a = Analyzer::new();
        let pos = ring.pos.load(Ordering::Acquire);
        ring.latest_packed_windowed(&a.window, &mut a.re, &mut a.im, pos);
        rfft_power(&mut a.re, &mut a.im, &a.tw, &mut a.power);

        // Compare against direct DFT at DC, Nyquist/2, and the three tone bins
        let mut samples = vec![0.0; N];
        ring.latest(&mut samples);
        for (s, w) in samples.iter_mut().zip(&a.window) {
            *s *= *w;
        }
        for k in [0usize, 1, 75, 512, 2048, HALF - 1] {
            let (mut re, mut im) = (0.0f64, 0.0f64);
            for (n, &x) in samples.iter().enumerate() {
                let ang = -2.0 * std::f64::consts::PI * (k * n) as f64 / N as f64;
                re += x as f64 * ang.cos();
                im += x as f64 * ang.sin();
            }
            let expected = (re * re + im * im) as f32;
            let tol = expected.abs() * 1e-4 + 1e-2;
            assert!(
                (a.power[k] - expected).abs() < tol,
                "bin {k}: got {} expected {expected}",
                a.power[k]
            );
        }
    }

    #[test]
    fn full_scale_sine_reads_0_dbfs_at_its_own_column() {
        let (ring, mut a, pts) = (Ring::new(), Analyzer::new(), points());
        tone(&ring, 1000.0, N);
        let pos = ring.pos.load(Ordering::Acquire);
        ring.latest_packed_windowed(&a.window, &mut a.re, &mut a.im, pos);
        rfft_power(&mut a.re, &mut a.im, &a.tw, &mut a.power);
        let grid = GridCache::build(48000.0, &pts);
        let mut db = Vec::new();
        columns_cached(&a.power, &grid.bins, &mut db);
        db.iter_mut().for_each(|p| *p = 10.0 * p.log10());
        let (i, peak) = db
            .iter()
            .copied()
            .enumerate()
            .max_by(|x, y| x.1.total_cmp(&y.1))
            .unwrap();
        assert!((pts[i][0] / 1000.0 - 1.0).abs() < 0.02, "{} Hz", pts[i][0]);
        // within the Hann window's scalloping loss
        assert!(peak.abs() < 1.5, "{peak} dB");
        // two octaves away the tone is gone
        let far = pts.iter().position(|p| p[0] > 4000.0).unwrap();
        assert!(db[far] < -80.0, "{} dB", db[far]);
    }

    #[test]
    fn spectrum_rises_at_once_and_falls_when_the_samples_stop() {
        let (ring, mut a, pts) = (Ring::new(), Analyzer::new(), points());
        let peak = |a: &Analyzer| a.db().iter().copied().fold(SILENT_DB, f32::max);
        a.update(&ring, &pts, 0.016);
        assert!(!a.moving());
        tone(&ring, 1000.0, N);
        a.update(&ring, &pts, 0.016);
        let loud = peak(&a);
        assert!(loud > -8.0 && a.moving(), "{loud} dB");
        // no new samples within STALE_S: the picture holds
        a.update(&ring, &pts, 0.05);
        assert_eq!(peak(&a), loud);
        a.update(&ring, &pts, 0.5);
        assert!((peak(&a) - (loud - RELEASE_DB_S * 0.5)).abs() < 0.01);
        tone(&ring, 1000.0, N);
        a.update(&ring, &pts, 0.016);
        assert!((peak(&a) - loud).abs() < 0.01);
    }

    #[test]
    fn one_bad_sample_does_not_freeze_the_spectrum() {
        let pts = points();
        for bad in [f32::INFINITY, f32::NAN, 1e30, 3e38] {
            let (ring, mut a) = (Ring::new(), Analyzer::new());
            let silence = |n: usize| ring.push_block(n, |_| 0.0);
            ring.set_rate(48000);
            silence(N / 2);
            ring.push(bad);
            silence(N / 2 - 1);
            a.update(&ring, &pts, 0.016);
            for _ in 0..100 {
                silence(N / 8);
                a.update(&ring, &pts, 0.1);
            }
            assert!(a.db().iter().all(|d| d.is_finite()), "{bad}");
            assert!(!a.moving(), "{bad}");
        }
    }
}
