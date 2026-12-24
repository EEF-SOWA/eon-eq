//! Realtime spectrum of the tapped audio: a wait-free sample ring the IOProc fills, and the FFT the UI runs on it.

use std::f32::consts::PI;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

// shortcut: one 8192-point FFT (5.9 Hz bins at 48 kHz), upgrade to multi-resolution if the lows look stepped
const N: usize = 8192;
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

    pub fn push(&self, v: f32) {
        let i = self.pos.load(Ordering::Relaxed);
        self.buf[i % N].store(v.to_bits(), Ordering::Relaxed);
        self.pos.store(i.wrapping_add(1), Ordering::Release);
    }

    pub fn set_rate(&self, hz: u32) {
        self.rate.store(hz, Ordering::Relaxed);
    }

    /// Oldest to newest into `out`; the write position it was read at.
    fn latest(&self, out: &mut [f32]) -> usize {
        let end = self.pos.load(Ordering::Acquire);
        for (k, o) in out.iter_mut().enumerate() {
            *o = f32::from_bits(self.buf[(end + k) % N].load(Ordering::Relaxed));
        }
        end
    }
}

/// In-place radix-2 FFT; `tw[k]` is e^(-2πik/n) for k < n/2.
fn fft(re: &mut [f32], im: &mut [f32], tw: &[(f32, f32)]) {
    let n = re.len();
    let mut j = 0;
    for i in 1..n {
        let mut bit = n >> 1;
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
    while len <= n {
        let (half, step) = (len / 2, n / len);
        for start in (0..n).step_by(len) {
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

/// Power (1.0 = a full-scale sine) at each of `points`' frequencies from the spectrum `power` (bins of `rate / N`
/// Hz): the loudest bin a column covers, or a blend of its two neighbours where columns are narrower than a bin.
fn columns(power: &[f32], rate: f32, points: &[[f64; 2]], out: &mut Vec<f32>) {
    // a full-scale sine through the Hann window peaks at N/4
    let full_scale = (N as f32 / 4.0).powi(2);
    let bin = |f: f64| (f as f32 * N as f32 / rate).min(power.len() as f32 - 1.0);
    out.clear();
    out.extend((0..points.len()).map(|i| {
        let f = points[i][0];
        let lo = points
            .get(i.wrapping_sub(1))
            .map_or(f, |p| (p[0] * f).sqrt());
        let hi = points.get(i + 1).map_or(f, |p| (p[0] * f).sqrt());
        if f as f32 >= rate / 2.0 {
            return 0.0;
        }
        let (a, b) = (bin(lo).ceil() as usize, bin(hi).floor() as usize);
        let p = if a <= b {
            power[a..=b].iter().copied().fold(0.0, f32::max)
        } else {
            let x = bin(f);
            let (k, t) = (x.floor() as usize, x.fract());
            power[k] * (1.0 - t) + power[(k + 1).min(power.len() - 1)] * t
        };
        p / full_scale
    }));
}

/// The spectrum as drawn: one tilted, smoothed dB value per graph column, with meter-like ballistics.
pub struct Analyzer {
    window: Vec<f32>,
    tw: Vec<(f32, f32)>,
    re: Vec<f32>,
    im: Vec<f32>,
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
            tw: (0..N / 2)
                .map(|k| (angle(k).cos(), -angle(k).sin()))
                .collect(),
            re: vec![0.0; N],
            im: vec![0.0; N],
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
        let pos = self.re_fill(ring);
        self.stale = if pos == self.seen {
            self.stale + dt
        } else {
            0.0
        };
        if pos != self.seen && rate > 0.0 {
            self.seen = pos;
            self.im.fill(0.0);
            fft(&mut self.re, &mut self.im, &self.tw);
            for k in 0..N / 2 {
                self.re[k] = self.re[k] * self.re[k] + self.im[k] * self.im[k];
            }
            columns(&self.re[..N / 2], rate, points, &mut self.live);
            self.smooth_and_tilt(points);
        } else if self.stale > STALE_S {
            self.live.clear();
        }
        self.live.resize(points.len(), SILENT_DB);
        self.shown.resize(points.len(), SILENT_DB);
        for (s, &l) in self.shown.iter_mut().zip(&self.live) {
            *s = l.max(*s - RELEASE_DB_S * dt);
        }
    }

    /// Windowed samples into `re`; the ring position they end at.
    fn re_fill(&mut self, ring: &Ring) -> usize {
        let pos = ring.pos.load(Ordering::Acquire);
        if pos != self.seen {
            ring.latest(&mut self.re);
            for (v, w) in self.re.iter_mut().zip(&self.window) {
                *v *= w;
            }
        }
        pos
    }

    /// `live` from power to dB: a 7-column triangle (about 1/6 octave) takes the grass off the highs, then the
    /// tilt. Averaging power, not dB, keeps a lone tone within 7 dB of its level.
    fn smooth_and_tilt(&mut self, points: &[[f64; 2]]) {
        const W: [f32; 7] = [1.0, 2.0, 3.0, 4.0, 3.0, 2.0, 1.0];
        let raw = self.live.clone();
        for (i, v) in self.live.iter_mut().enumerate() {
            let (mut sum, mut weight) = (0.0, 0.0);
            for (k, w) in W.iter().enumerate() {
                if let Some(d) = (i + k).checked_sub(3).and_then(|j| raw.get(j)) {
                    sum += d * w;
                    weight += w;
                }
            }
            let octaves = (points[i][0] as f32 / TILT_PIVOT_HZ).log2();
            // an overflow to inf would never fall again; not clamp(), which keeps NaN
            #[allow(clippy::manual_clamp)]
            let db = (10.0 * (sum / weight).log10()).max(SILENT_DB).min(60.0);
            *v = db + TILT_DB_OCT * octaves;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(ring: &Ring, hz: f32, samples: usize) {
        ring.set_rate(48000);
        for n in 0..samples {
            ring.push((2.0 * PI * hz * n as f32 / 48000.0).sin());
        }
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
    fn full_scale_sine_reads_0_dbfs_at_its_own_column() {
        let (ring, mut a, pts) = (Ring::new(), Analyzer::new(), points());
        tone(&ring, 1000.0, N);
        a.re_fill(&ring);
        a.im.fill(0.0);
        fft(&mut a.re, &mut a.im, &a.tw);
        let power: Vec<f32> = (0..N / 2)
            .map(|k| a.re[k].powi(2) + a.im[k].powi(2))
            .collect();
        let mut db = Vec::new();
        columns(&power, 48000.0, &pts, &mut db);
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
            let silence = |n: usize| (0..n).for_each(|_| ring.push(0.0));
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
