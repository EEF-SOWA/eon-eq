//! The engine's signal path: preamp, 8-band EQ and mute fade. Pure math on frames, no
//! CoreAudio. `process` runs in the audio callback: no allocation, locks, logging or syscalls.

use crate::eq::{Band, N_BANDS, coeffs};

/// Everything `process` needs, precomputed off the audio thread and copied to it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Params {
    /// [b0, b1, b2, a1, a2] with a0 = 1; a band that is off is the identity.
    pub coeffs: [[f64; 5]; N_BANDS],
    pub preamp_db: f64,
    pub mute: bool,
}

const IDENTITY: [f64; 5] = [1.0, 0.0, 0.0, 0.0, 0.0];

impl Params {
    pub fn new(bands: &[Band], preamp_db: f64, mute: bool, rate: f64) -> Params {
        let mut c = [IDENTITY; N_BANDS];
        for (c, b) in c.iter_mut().zip(bands).filter(|(_, b)| b.on) {
            *c = coeffs(b, rate);
        }
        Params {
            coeffs: c,
            preamp_db,
            mute,
        }
    }
}

/// What one `process` call saw, per channel.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BlockStats {
    pub in_peak: [f32; 2],
    pub in_sum_sq: [f64; 2],
    pub out_peak: [f32; 2],
    pub out_sum_sq: [f64; 2],
    /// Output samples past full scale.
    pub clipped: u32,
}

impl BlockStats {
    fn add(&mut self, input: [f32; 2], out: [f32; 2]) {
        for ch in 0..2 {
            self.in_peak[ch] = self.in_peak[ch].max(input[ch].abs());
            self.in_sum_sq[ch] += f64::from(input[ch]).powi(2);
            self.out_peak[ch] = self.out_peak[ch].max(out[ch].abs());
            self.out_sum_sq[ch] += f64::from(out[ch]).powi(2);
            self.clipped += u32::from(out[ch].abs() > 1.0);
        }
    }
}

const COEFFS_MS: f64 = 20.0;
/// Pole movement, in pole bandwidths, above this starts a dual-state crossfade instead of a coefficient glide.
/// Halving Q or removing a 12 dB boost moves up to 2.0 and glides cleanly; 60 Hz -> 30 Hz at Q 20 moves 2.5 and doesn't.
const POLE_JUMP: f64 = 2.25;
const PREAMP_MS: f64 = 25.0;
const FADE_OUT_MS: f64 = 400.0;
const FADE_IN_MS: f64 = 100.0;

pub fn frames_in(ms: f64, rate: f64) -> usize {
    (ms * rate / 1000.0).round() as usize
}

fn db_to_gain(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

/// Values moving to their targets in equal steps, one per frame.
struct Glide<const N: usize> {
    now: [f64; N],
    step: [f64; N],
    target: [f64; N],
    left: usize,
}

impl<const N: usize> Glide<N> {
    fn new(value: [f64; N]) -> Self {
        Glide {
            now: value,
            step: [0.0; N],
            target: value,
            left: 0,
        }
    }

    fn to(&mut self, target: [f64; N], frames: usize) {
        // an unrelated edit must not stretch a glide that is under way
        if target == self.target {
            return;
        }
        self.step = std::array::from_fn(|i| (target[i] - self.now[i]) / frames as f64);
        self.target = target;
        self.left = frames;
    }

    fn advance(&mut self) {
        match self.left {
            0 => return,
            // lands exactly, whatever the steps' rounding added up to
            1 => self.now = self.target,
            _ => {
                for (now, step) in self.now.iter_mut().zip(&self.step) {
                    *now += step;
                }
            }
        }
        self.left -= 1;
    }

    fn snap(&mut self, value: [f64; N]) {
        self.now = value;
        self.step = [0.0; N];
        self.target = value;
        self.left = 0;
    }
}

/// One band in transposed direct form II, with its state per channel. A large move of its poles crossfades
/// from the old filter's state into a fresh filter at the new coefficients, instead of feeding old stored
/// energy through new poles.
struct Biquad {
    coeffs: Glide<5>,
    s1: [f64; 2],
    s2: [f64; 2],
    /// The old filter being faded out after a pole jump.
    old_coeffs: [f64; 5],
    old_s1: [f64; 2],
    old_s2: [f64; 2],
    fade_left: usize,
    fade_total: usize,
}

impl Biquad {
    fn new(coeffs: [f64; 5]) -> Biquad {
        Biquad {
            coeffs: Glide::new(coeffs),
            s1: [0.0; 2],
            s2: [0.0; 2],
            old_coeffs: IDENTITY,
            old_s1: [0.0; 2],
            old_s2: [0.0; 2],
            fade_left: 0,
            fade_total: 0,
        }
    }

    fn active(&self) -> bool {
        let [b0, b1, b2, a1, a2] = self.coeffs.now;
        // A flat band can still be gliding or playing out its stored energy.
        self.active_left() > 0
            || [b0, b1, b2] != [1.0, a1, a2]
            || [self.s1, self.s2] != [[0.0; 2]; 2]
    }

    fn active_left(&self) -> usize {
        self.coeffs.left.max(self.fade_left)
    }

    fn advance(&mut self) {
        self.coeffs.advance();
        if self.fade_left > 0 {
            self.fade_left -= 1;
        }
    }

    /// A band that is off keeps its poles and puts its zeros on them: just as flat as `IDENTITY`, but the glide is
    /// then a plain fade. Poles coming from 0 would do all of a bass band's change in the last few samples: a click.
    fn set(&mut self, coeffs: [f64; 5], frames: usize) {
        let off = coeffs == IDENTITY;
        let [_, _, _, a1, a2] = if off { self.coeffs.target } else { coeffs };
        let flat = [1.0, a1, a2, a1, a2];
        let target = if off { flat } else { coeffs };
        let empty = [self.s1, self.s2] == [[0.0; 2]; 2];
        // with nothing in the state, as after some time off, the poles can move unheard
        if target != self.coeffs.target && empty {
            self.coeffs.now = flat;
        }
        let [_, _, _, a1, a2] = self.coeffs.now;
        // bass poles sit so close to z = 1 that even a move by octaves is tiny in absolute terms
        let bandwidth = (1.0 - a2).min(1.0 - target[4]).max(1e-6);
        let poles_moved = ((target[3] - a1).abs() + (target[4] - a2).abs()) / bandwidth;
        if !empty && poles_moved > POLE_JUMP && frames > 0 && self.fade_left == 0 {
            self.old_coeffs = self.coeffs.now;
            self.old_s1 = self.s1;
            self.old_s2 = self.s2;
            self.fade_total = frames;
            self.fade_left = frames;
            self.coeffs.snap(target);
            self.s1 = [0.0; 2];
            self.s2 = [0.0; 2];
        } else {
            self.coeffs.to(target, frames);
        }
    }

    #[inline(always)]
    fn step(coeffs: [f64; 5], s1: &mut [f64; 2], s2: &mut [f64; 2], x: [f64; 2]) -> [f64; 2] {
        let [b0, b1, b2, a1, a2] = coeffs;
        let mut y = [0.0; 2];
        for ch in 0..2 {
            y[ch] = b0 * x[ch] + s1[ch];
            s1[ch] = flush(b1 * x[ch] - a1 * y[ch] + s2[ch]);
            s2[ch] = flush(b2 * x[ch] - a2 * y[ch]);
        }
        y
    }

    #[inline(always)]
    fn run(&mut self, x: [f64; 2], gliding: bool) -> [f64; 2] {
        let y = Self::step(self.coeffs.now, &mut self.s1, &mut self.s2, x);
        if !gliding || self.fade_left == 0 {
            return y;
        }
        let old = Self::step(self.old_coeffs, &mut self.old_s1, &mut self.old_s2, x);
        let t = (self.fade_total - self.fade_left) as f64 / self.fade_total as f64;
        [old[0] * (1.0 - t) + y[0] * t, old[1] * (1.0 - t) + y[1] * t]
    }
}

/// A tail fading into silence would end in denormals, which are slow; Apple silicon keeps them by default.
#[inline(always)]
fn flush(x: f64) -> f64 {
    if x.abs() < 1e-30 { 0.0 } else { x }
}

pub struct Dsp {
    rate: f64,
    preamp_db: Glide<1>,
    /// `preamp_db` as a factor.
    preamp: f64,
    biquads: [Biquad; N_BANDS],
    fade: Glide<1>,
}

impl Dsp {
    /// Starts at `params` with the output faded out, so the first block ramps in.
    pub fn new(rate: f64, params: &Params) -> Dsp {
        let mut dsp = Dsp {
            rate,
            preamp_db: Glide::new([params.preamp_db]),
            preamp: db_to_gain(params.preamp_db),
            biquads: params.coeffs.map(Biquad::new),
            fade: Glide::new([0.0]),
        };
        dsp.set(params);
        dsp
    }

    /// New targets; `process` glides to them without clicks.
    pub fn set(&mut self, params: &Params) {
        let frames = |ms| frames_in(ms, self.rate);
        for (biquad, coeffs) in self.biquads.iter_mut().zip(params.coeffs) {
            biquad.set(coeffs, frames(COEFFS_MS));
        }
        self.preamp_db.to([params.preamp_db], frames(PREAMP_MS));
        let (gain, ms) = if params.mute {
            (0.0, FADE_OUT_MS)
        } else {
            (1.0, FADE_IN_MS)
        };
        self.fade.to([gain], frames(ms));
    }

    /// Processes stereo frames in place.
    pub fn process(&mut self, frames: &mut [[f32; 2]]) -> BlockStats {
        let mut stats = BlockStats::default();
        let active = self.biquads.each_ref().map(Biquad::active);
        let gliding = self.glide_left().min(frames.len());
        let (glide, steady) = frames.split_at_mut(gliding);
        for frame in glide {
            self.advance();
            self.run(frame, &mut stats, active, true);
        }
        for frame in steady {
            self.run(frame, &mut stats, active, false);
        }
        stats
    }

    /// The gain of the start, stop and mute fade.
    pub fn fade(&self) -> f32 {
        self.fade.now[0] as f32
    }

    fn glide_left(&self) -> usize {
        self.biquads
            .iter()
            .map(Biquad::active_left)
            .fold(self.preamp_db.left, usize::max)
            .max(self.fade.left)
    }

    fn advance(&mut self) {
        self.biquads.iter_mut().for_each(Biquad::advance);
        self.fade.advance();
        if self.preamp_db.left > 0 {
            self.preamp_db.advance();
            self.preamp = db_to_gain(self.preamp_db.now[0]);
        }
    }

    #[inline(always)]
    fn run(
        &mut self,
        frame: &mut [f32; 2],
        stats: &mut BlockStats,
        active: [bool; N_BANDS],
        gliding: bool,
    ) {
        // a single NaN would stay in the filters for good
        let input = frame.map(|x| if x.is_finite() { x } else { 0.0 });
        let mut x = input.map(|x| f64::from(x) * self.preamp);
        for (biquad, on) in self.biquads.iter_mut().zip(active) {
            if on {
                x = biquad.run(x, gliding);
            }
        }
        *frame = x.map(|x| (x * self.fade.now[0]) as f32);
        stats.add(input, *frame);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eq::{Kind, band_db_at, response};
    use std::f64::consts::PI;

    const RATE: f64 = 48000.0;

    fn band(kind: Kind, freq: f64, gain: f64, q: f64) -> Band {
        Band {
            on: true,
            kind,
            freq,
            gain,
            q,
        }
    }

    fn params(bands: &[Band], preamp_db: f64) -> Params {
        Params::new(bands, preamp_db, false, RATE)
    }

    fn sine(freq: f64, amp: f64, rate: f64, frames: usize) -> Vec<[f32; 2]> {
        (0..frames)
            .map(|i| [(amp * (2.0 * PI * freq * i as f64 / rate).sin()) as f32; 2])
            .collect()
    }

    /// Loud white noise from a fixed xorshift, different on both channels.
    fn noise(amp: f32, frames: usize) -> Vec<[f32; 2]> {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            amp * ((seed >> 40) as f32 / (1u32 << 23) as f32 - 1.0)
        };
        (0..frames).map(|_| [next(), next()]).collect()
    }

    fn peak(x: &[[f32; 2]]) -> f32 {
        x.iter().flatten().fold(0.0, |m, v| m.max(v.abs()))
    }

    /// A Dsp whose fade-in is over.
    fn settled(rate: f64, p: &Params) -> Dsp {
        let mut dsp = Dsp::new(rate, p);
        dsp.process(&mut vec![[0.0; 2]; frames_in(FADE_IN_MS, rate)]);
        dsp
    }

    /// Amplitude of `freq` on the left channel, Hann-windowed so partial cycles don't matter.
    fn amplitude(x: &[[f32; 2]], freq: f64, rate: f64) -> f64 {
        let (mut re, mut im, mut sum) = (0.0, 0.0, 0.0);
        for (i, f) in x.iter().enumerate() {
            let w = 1.0 - (2.0 * PI * i as f64 / x.len() as f64).cos();
            let (sn, cs) = (2.0 * PI * freq * i as f64 / rate).sin_cos();
            re += w * f64::from(f[0]) * cs;
            im += w * f64::from(f[0]) * sn;
            sum += w;
        }
        2.0 * re.hypot(im) / sum
    }

    fn measured_db(bands: &[Band], freq: f64, rate: f64) -> f64 {
        let mut dsp = settled(rate, &Params::new(bands, 0.0, false, rate));
        let mut x = sine(freq, 0.1, rate, (rate * 0.4) as usize);
        dsp.process(&mut x);
        20.0 * (amplitude(&x[x.len() / 2..], freq, rate) / 0.1).log10()
    }

    #[test]
    fn gain_matches_the_drawn_curve() {
        for rate in [44100.0, 96000.0] {
            for kind in Kind::ALL {
                let b = band(kind, 900.0, 6.0, 0.9);
                for freq in [900.0, 5000.0] {
                    let (got, want) = (
                        measured_db(std::slice::from_ref(&b), freq, rate),
                        band_db_at(&b, rate, freq),
                    );
                    assert!(
                        (got - want).abs() < 0.05,
                        "{kind:?} {freq} Hz at {rate}: {got} != {want}"
                    );
                }
            }
            let all: Vec<_> = Kind::ALL
                .iter()
                .zip([300.0, 100.0, 5000.0, 15000.0, 30.0])
                .map(|(&kind, freq)| band(kind, freq, -5.0, 0.7))
                .collect();
            for [freq, want] in response(&all, rate, 5) {
                let got = measured_db(&all, freq, rate);
                assert!(
                    (got - want).abs() < 0.05,
                    "all, {freq} Hz at {rate}: {got} != {want}"
                );
            }
        }
    }

    #[test]
    fn block_split_never_changes_the_output() {
        let start = params(&[band(Kind::Lowshelf, 100.0, 9.0, 0.7)], -3.0);
        let mut edit = params(&[band(Kind::Peaking, 3000.0, -6.0, 2.0)], 0.0);
        edit.mute = true;
        let run = |block: usize| {
            let mut x = noise(1.2, 24000);
            let mut dsp = Dsp::new(RATE, &start);
            let (a, b) = x.split_at_mut(9000);
            let mut clipped = 0;
            for c in a.chunks_mut(block) {
                clipped += dsp.process(c).clipped;
            }
            dsp.set(&edit);
            for c in b.chunks_mut(block) {
                clipped += dsp.process(c).clipped;
            }
            (x, clipped)
        };
        let whole = run(24000);
        for block in [1, 64, 127, 512] {
            assert!(run(block) == whole, "blocks of {block}");
        }
    }

    #[test]
    fn switching_a_band_off_keeps_the_tail_after_the_glide() {
        let start = params(&[band(Kind::Peaking, 60.0, 12.0, 20.0)], 0.0);
        let glide = frames_in(COEFFS_MS, RATE);
        let run = |block| {
            let mut dsp = settled(RATE, &start);
            dsp.process(&mut sine(60.0, 0.1, RATE, 4800));
            dsp.set(&params(&[], 0.0));
            let mut tail = vec![[0.0; 2]; glide + 4096];
            for chunk in tail.chunks_mut(block) {
                dsp.process(chunk);
            }
            tail
        };
        let whole = run(glide + 4096);
        assert!(peak(&whole[glide..]) > 0.0);
        assert!(run(glide) == whole);
    }

    #[test]
    fn flat_passes_samples_through() {
        for rate in [44100.0, 48000.0, 192000.0] {
            let mut dsp = settled(rate, &Params::new(&[], 0.0, false, rate));
            let x = noise(0.5, 4000);
            let mut y = x.clone();
            dsp.process(&mut y);
            assert!(y == x, "{rate}");
        }
    }

    #[test]
    fn stats_see_the_input_and_the_output() {
        let p = params(&[], 6.0);
        let mut dsp = settled(RATE, &p);
        assert_eq!(dsp.process(&mut []), BlockStats::default());
        let mut x = vec![[0.0; 2]; 100];
        x[0] = [0.6, -0.25];
        let s = dsp.process(&mut x);
        let gain = db_to_gain(6.0);
        assert_eq!(s.in_peak, [0.6, 0.25]);
        assert_eq!(s.in_sum_sq, [f64::from(0.6f32).powi(2), 0.0625]);
        assert_eq!(
            s.out_peak,
            [(f64::from(0.6f32) * gain) as f32, x[0][1].abs()]
        );
        assert!((s.out_sum_sq[1] - 0.0625 * gain * gain).abs() < 1e-7);
        assert_eq!(s.clipped, 1);
    }

    #[test]
    fn edits_never_click() {
        let base = params(&[], 0.0);
        let with = |b: Band| params(&[b], 0.0);
        let edits = [
            ("low cut", with(band(Kind::Highpass, 30.0, 0.0, 0.71))),
            ("low shelf", with(band(Kind::Lowshelf, 100.0, 12.0, 0.7))),
            ("bell", with(band(Kind::Peaking, 1000.0, 12.0, 5.0))),
            ("cut", with(band(Kind::Peaking, 60.0, -24.0, 1.0))),
            (
                "high shelf",
                with(band(Kind::Highshelf, 5000.0, -12.0, 0.7)),
            ),
            ("low pass", with(band(Kind::Lowpass, 300.0, 0.0, 0.7))),
            ("preamp", params(&[], -30.0)),
            ("mute", Params { mute: true, ..base }),
        ];
        let step = |x: &[[f32; 2]]| {
            x.windows(2)
                .fold(0.0, |m: f32, w| m.max((w[1][0] - w[0][0]).abs()))
        };
        for (name, edit) in edits {
            for freq in [60.0, 440.0, 1000.0] {
                let mut dsp = settled(RATE, &base);
                let mut x = sine(freq, 0.2, RATE, 96000);
                let (mut before, mut worst) = (0.0f32, 0.0f32);
                // on, back mid-glide, on again, settled, off
                for (i, (c, p)) in x
                    .chunks_mut(19200)
                    .zip([&base, &edit, &base, &edit, &base])
                    .enumerate()
                {
                    dsp.set(p);
                    if i == 2 {
                        dsp.process(&mut c[..300]);
                        dsp.set(&edit);
                        dsp.process(&mut c[300..700]);
                        dsp.set(&base);
                        dsp.process(&mut c[700..]);
                    } else {
                        dsp.process(c);
                    }
                    let settled = step(&c[c.len() - 2400..]);
                    if i > 0 {
                        worst = worst.max(step(c));
                    }
                    before = before.max(settled);
                }
                assert!(
                    worst < before * 1.3,
                    "{name} on {freq} Hz: {worst} after {before}"
                );
            }
        }
    }

    #[test]
    fn recovers_from_non_finite_input() {
        let p = params(&[band(Kind::Lowshelf, 100.0, 6.0, 0.7)], -6.0);
        let (mut dirty, mut zeroed) = (settled(RATE, &p), settled(RATE, &p));
        let mut x = sine(440.0, 0.5, RATE, 4800);
        let mut y = x.clone();
        x[100] = [f32::NAN, f32::INFINITY];
        x[101] = [f32::NEG_INFINITY, f32::NAN];
        (y[100], y[101]) = ([0.0; 2], [0.0; 2]);
        assert_eq!(dirty.process(&mut x), zeroed.process(&mut y));
        assert!(x == y && peak(&x).is_finite());
    }

    #[test]
    fn tails_end_in_true_silence() {
        let mut dsp = settled(
            RATE,
            &params(&[band(Kind::Peaking, 1000.0, 12.0, 5.0)], 0.0),
        );
        dsp.process(&mut noise(0.5, 4800));
        dsp.process(&mut vec![[0.0; 2]; 48000]);
        for b in &dsp.biquads {
            assert_eq!((b.s1, b.s2), ([0.0; 2], [0.0; 2]));
        }
    }

    #[test]
    fn high_q_jump_crossfades_without_a_transient() {
        let start = Params::new(
            &[band(Kind::Peaking, 1000.0, 12.0, 20.0)],
            -12.0,
            false,
            RATE,
        );
        let mut dsp = settled(RATE, &start);
        let mut pre = sine(1000.0, 0.1, RATE, 48000);
        dsp.process(&mut pre);
        let moved = Params::new(&[band(Kind::Peaking, 10.0, 12.0, 20.0)], -12.0, false, RATE);
        dsp.set(&moved);
        let mut post = sine(1000.0, 0.1, RATE, 48000);
        let stats = dsp.process(&mut post);
        let peak = f64::from(peak(&post));
        assert!(peak < 0.25, "transient peak {peak}");
        assert_eq!(stats.clipped, 0);
        let max_step = post
            .windows(2)
            .map(|w| (w[1][0] - w[0][0]).abs())
            .fold(0.0f32, f32::max);
        assert!(max_step < 0.05, "sample step {max_step}");
    }

    #[test]
    fn low_frequency_resonant_jumps_crossfade_without_a_transient() {
        let at = |freq, gain| {
            let bands = [band(Kind::Peaking, freq, gain, 20.0)];
            Params::new(&bands, -12.0, false, RATE)
        };
        let max_step = |x: &[[f32; 2]]| {
            x.windows(2)
                .fold(0.0f32, |m, w| m.max((w[1][0] - w[0][0]).abs()))
        };
        for (from, to) in [(200.0, 20.0), (20.0, 200.0), (60.0, 30.0), (30.0, 60.0)] {
            let mut dsp = settled(RATE, &at(from, 12.0));
            let mut pre = sine(from, 0.1, RATE, 96000);
            dsp.process(&mut pre);
            dsp.set(&at(to, 12.0));
            assert!(dsp.biquads[0].fade_left > 0, "{from} -> {to} glides");
            let mut post = sine(from, 0.1, RATE, 96000);
            let stats = dsp.process(&mut post);
            let peak = peak(&post);
            assert!(peak < 0.15, "{from} -> {to}: peak {peak}");
            assert_eq!(stats.clipped, 0);
            let (step, before) = (max_step(&post), max_step(&pre[48000..]));
            assert!(step < before * 1.1, "{from} -> {to}: {step} after {before}");
        }
        // small moves and gain edits keep gliding
        for (to, gain) in [(196.0, 12.0), (200.0, 9.0), (200.0, 0.0)] {
            let mut dsp = settled(RATE, &at(200.0, 12.0));
            dsp.process(&mut sine(200.0, 0.1, RATE, 4800));
            dsp.set(&at(to, gain));
            assert_eq!(dsp.biquads[0].fade_left, 0, "{to} Hz {gain} dB");
            assert!(dsp.biquads[0].coeffs.left > 0);
        }
    }

    /// `cargo test --release dsp -- --nocapture` prints the cost.
    #[test]
    fn throughput() {
        let bands = vec![band(Kind::Peaking, 1000.0, 3.0, 1.0); N_BANDS];
        let mut dsp = settled(RATE, &params(&bands, 0.0));
        let source = noise(0.5, 512);
        let time = |name: &str, dsp: &mut Dsp, before: &dyn Fn(&mut Dsp, usize)| {
            let blocks = 400;
            let mut spent = std::time::Duration::ZERO;
            for i in 0..blocks {
                let mut x = source.clone();
                before(dsp, i);
                let start = std::time::Instant::now();
                std::hint::black_box(dsp.process(&mut x));
                spent += start.elapsed();
            }
            let ns = spent.as_nanos() as f64 / (blocks * source.len()) as f64;
            println!("{name}: {ns:.1} ns/frame");
        };
        time("steady", &mut dsp, &|_, _| {});
        let flat = params(&[], -6.0);
        let mut bypass = settled(RATE, &flat);
        time("flat", &mut bypass, &|_, _| {});
        let boost = params(&bands, 0.0);
        time("gliding", &mut dsp, &|dsp, i| {
            dsp.set(if i % 2 == 0 { &flat } else { &boost })
        });
    }
}
