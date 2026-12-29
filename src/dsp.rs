//! The engine's signal path: preamp, 8-band EQ, mute fade and lookahead limiter. Pure math on frames, no
//! CoreAudio. `process` runs in the audio callback: no allocation, locks, logging or syscalls.

use crate::eq::{Band, N_BANDS, coeffs};
use std::collections::VecDeque;

/// Everything `process` needs, precomputed off the audio thread and copied to it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Params {
    /// [b0, b1, b2, a1, a2] with a0 = 1; a band that is off is the identity.
    pub coeffs: [[f64; 5]; N_BANDS],
    pub preamp_db: f64,
    pub limiter: bool,
    pub mute: bool,
}

const IDENTITY: [f64; 5] = [1.0, 0.0, 0.0, 0.0, 0.0];

impl Params {
    pub fn new(bands: &[Band], preamp_db: f64, limiter: bool, mute: bool, rate: f64) -> Params {
        let mut c = [IDENTITY; N_BANDS];
        for (c, b) in c.iter_mut().zip(bands).filter(|(_, b)| b.on) {
            *c = coeffs(b, rate);
        }
        Params {
            coeffs: c,
            preamp_db,
            limiter,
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
const LIMITER_SWITCH_MS: f64 = 20.0;
const FADE_OUT_MS: f64 = 400.0;
const FADE_IN_MS: f64 = 100.0;
pub const LOOKAHEAD_MS: f64 = 0.5;
const RELEASE_MS: f64 = 150.0;
/// -0.1 dBFS, rounded down so that rounding the output to f32 can't pass it.
const LIMIT: f64 = 0.988_553;

pub fn frames_in(ms: f64, rate: f64) -> usize {
    (ms * rate / 1000.0).round() as usize
}

pub fn lookahead_frames(rate: f64, limiter: bool) -> usize {
    if limiter {
        frames_in(LOOKAHEAD_MS, rate)
    } else {
        0
    }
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

/// Stereo-linked peak limiter. The queues are sized in `new` and never outgrow that, so neither `run` nor
/// `set_lookahead` allocates.
struct Limiter {
    /// 0 while the limiter is off.
    lookahead: u64,
    max_lookahead: usize,
    release: f64,
    frame: u64,
    delay: VecDeque<[f64; 2]>,
    /// (frame, level) of the peaks not yet out of the delay, loudest first; a peak hidden by a later louder one is
    /// dropped.
    peaks: VecDeque<(u64, f64)>,
    /// The gain with instant attack and slow release.
    held: f64,
    /// Two cascaded moving averages: a C1 S-curve attack ramp with the exact same total delay.
    ramp1: Ramp,
    ramp2: Ramp,
}

/// Whole-number gains keep the running sum exact, so it can't drift over days of playback.
const GAIN_ONE: f64 = (1u64 << 40) as f64;

/// A moving average of complete `GAIN_ONE` units.
struct Ramp {
    gains: VecDeque<f64>,
    sum: f64,
}

impl Ramp {
    fn new(len: usize) -> Ramp {
        Ramp {
            gains: VecDeque::from(vec![GAIN_ONE; len]),
            sum: len as f64 * GAIN_ONE,
        }
    }

    fn reset(&mut self) {
        self.gains.iter_mut().for_each(|g| *g = GAIN_ONE);
        self.sum = self.gains.len() as f64 * GAIN_ONE;
    }

    #[inline(always)]
    fn push(&mut self, gain: f64) -> f64 {
        let newest = (gain * GAIN_ONE).floor();
        self.sum += newest - self.gains.pop_front().unwrap_or(newest);
        self.gains.push_back(newest);
        self.sum / (self.gains.len() as f64 * GAIN_ONE)
    }
}

impl Limiter {
    fn new(rate: f64, enabled: bool) -> Limiter {
        let max_lookahead = lookahead_frames(rate, true);
        let m1 = max_lookahead / 2;
        let m2 = max_lookahead - m1;
        let mut limiter = Limiter {
            lookahead: 0,
            max_lookahead,
            release: 1.0 - (-1000.0 / (RELEASE_MS * rate)).exp(),
            frame: 0,
            delay: VecDeque::with_capacity(max_lookahead),
            // a peak counts from the frame it enters the delay to the one it leaves
            peaks: VecDeque::with_capacity(max_lookahead + 1),
            held: 1.0,
            ramp1: Ramp::new(m1 + 1),
            ramp2: Ramp::new(m2 + 1),
        };
        limiter.set_lookahead(enabled);
        limiter
    }

    /// Switches the delay and starts it over with silence.
    fn set_lookahead(&mut self, enabled: bool) {
        let lookahead = if enabled { self.max_lookahead } else { 0 };
        if self.lookahead == lookahead as u64 {
            return;
        }
        self.lookahead = lookahead as u64;
        self.delay.clear();
        self.delay.resize(lookahead, [0.0; 2]);
        self.peaks.clear();
        self.held = 1.0;
        self.ramp1.reset();
        self.ramp2.reset();
    }

    /// Delays `x` by the lookahead and turns it down; `amount` 0 only delays.
    #[inline(always)]
    fn run(&mut self, x: [f64; 2], amount: f64) -> [f64; 2] {
        let level = x[0].abs().max(x[1].abs());
        if self.lookahead == 0 {
            if amount == 0.0 {
                self.held = 1.0;
                return x;
            }
            let needed = LIMIT / level.max(LIMIT);
            self.held = needed.min(self.held + (needed - self.held) * self.release);
            let gain = 1.0 + (self.held - 1.0) * amount;
            return x.map(|v| v * gain);
        }
        let gain = 1.0 + (self.gain(level) - 1.0) * amount;
        let delayed = self.delay.pop_front().unwrap_or(x);
        self.delay.push_back(x);
        delayed.map(|x| x * gain)
    }

    /// Every gain in the mean is low enough for each peak in the window, so the mean is too.
    #[inline(always)]
    fn gain(&mut self, level: f64) -> f64 {
        let needed = if level <= LIMIT && self.peaks.is_empty() {
            // After a peak leaves the window the release still has to run.
            if self.held == 1.0 {
                return 1.0;
            }
            1.0
        } else {
            LIMIT / self.loudest(level)
        };
        self.held = needed.min(self.held + (needed - self.held) * self.release);
        self.ramp2.push(self.ramp1.push(self.held))
    }

    /// The highest level in the current window, floored at the limiter threshold.
    #[inline(always)]
    fn loudest(&mut self, level: f64) -> f64 {
        while self.peaks.back().is_some_and(|p| p.1 <= level) {
            self.peaks.pop_back();
        }
        let expired = |p: &(u64, f64)| p.0 + self.lookahead < self.frame;
        if self.peaks.front().is_some_and(expired) {
            self.peaks.pop_front();
        }
        if level > LIMIT {
            self.peaks.push_back((self.frame, level));
        }
        self.frame += 1;
        self.peaks.front().map_or(LIMIT, |p| p.1)
    }
}

pub struct Dsp {
    rate: f64,
    preamp_db: Glide<1>,
    /// `preamp_db` as a factor.
    preamp: f64,
    biquads: [Biquad; N_BANDS],
    limiter: Limiter,
    limiter_amount: Glide<1>,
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
            limiter: Limiter::new(rate, params.limiter),
            limiter_amount: Glide::new([f64::from(params.limiter)]),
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
        self.limiter_amount
            .to([f64::from(params.limiter)], frames(LIMITER_SWITCH_MS));
        let (gain, ms) = if params.mute {
            (0.0, FADE_OUT_MS)
        } else {
            (1.0, FADE_IN_MS)
        };
        self.fade.to([gain], frames(ms));
    }

    /// Switches the limiter's lookahead delay, which `set` leaves alone. Only clean while the output is faded out.
    pub fn set_limiter_delay(&mut self, enabled: bool) {
        self.limiter.set_lookahead(enabled);
        // enabling while silent must limit from the first faded-in sample, not after the amount glides
        if enabled {
            self.limiter_amount.snap([1.0]);
        }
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
            .max(self.limiter_amount.left)
            .max(self.fade.left)
    }

    fn advance(&mut self) {
        self.biquads.iter_mut().for_each(Biquad::advance);
        self.limiter_amount.advance();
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
        let x = self.limiter.run(x, self.limiter_amount.now[0]);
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
        Params::new(bands, preamp_db, true, false, RATE)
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
        let mut dsp = settled(rate, &Params::new(bands, 0.0, true, false, rate));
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
        edit.limiter = false;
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
        assert!(peak(&whole[glide + lookahead_frames(RATE, true)..]) > 0.0);
        assert!(run(glide) == whole);
    }

    #[test]
    fn limiter_never_lets_a_sample_past_its_threshold() {
        let threshold = 10f64.powf(-0.1 / 20.0);
        let boost = [band(Kind::Peaking, 1000.0, 12.0, 1.0)];
        let mut impulses = vec![[0.0; 2]; 24000];
        for (i, gap) in [1, 2, 40, 47, 48, 49, 50, 500, 5000].iter().enumerate() {
            impulses[1000 + i * 100 + gap][i % 2] = 1.0 + i as f32 * 3.0;
        }
        for rate in [44100.0, 48000.0, 192000.0] {
            for (name, bands, mut x) in [
                ("noise", &[][..], noise(8.0, 24000)),
                ("impulses", &[][..], impulses.clone()),
                ("boosted sine", &boost[..], sine(1000.0, 1.0, rate, 24000)),
            ] {
                let mut dsp = settled(rate, &Params::new(bands, 0.0, true, false, rate));
                let stats = dsp.process(&mut x);
                let peak = f64::from(peak(&x));
                assert!(peak <= threshold, "{name} at {rate}: {peak}");
                assert!(peak > 0.9 * threshold, "{name} at {rate}: {peak}");
                assert_eq!(stats.clipped, 0);
            }
        }
    }

    #[test]
    fn limiter_lets_go_at_its_release_time() {
        for rate in [44100.0, 48000.0, 192000.0] {
            let mut limiter = Limiter::new(rate, true);
            let mut gain = |level: f64| limiter.gain(level);
            gain(2.0 * LIMIT);
            // the peak leaves the window, which also evens the gain out
            let window = frames_in(LOOKAHEAD_MS, rate) + 1;
            let held = (0..window).map(|_| gain(0.0)).last().unwrap();
            assert!((held - 0.5).abs() < 0.01, "{held} at {rate}");
            let later = (0..frames_in(150.0, rate)).map(|_| gain(0.0)).last();
            assert!(limiter.peaks.is_empty());
            let want = 1.0 - (1.0 - held) * (-1.0f64).exp();
            assert!((later.unwrap() - want).abs() < 0.001, "{later:?} at {rate}");
        }
    }

    #[test]
    fn limiter_off_passes_and_limits_in_place() {
        let mut limiter = Limiter::new(RATE, false);
        let loud = [8.0, -4.0];
        let quiet = [0.5, -0.25];
        assert_eq!(limiter.run(loud, 0.0), loud);
        assert_eq!(limiter.held, 1.0);
        let clamped = limiter.run(loud, 1.0);
        assert!(clamped.iter().all(|v| v.abs() <= LIMIT));
        assert!((clamped[0].abs() - LIMIT).abs() < 1e-12);
        assert!(limiter.held < 1.0);
        let mut held = limiter.held;
        for _ in 0..1000 {
            let y = limiter.run(quiet, 1.0);
            assert!(limiter.held > held && limiter.held <= 1.0);
            assert!((y[0] - quiet[0] * limiter.held).abs() < 1e-12);
            assert!((y[1] - quiet[1] * limiter.held).abs() < 1e-12);
            held = limiter.held;
        }
        let _ = limiter.run(loud, 1.0);
        assert!(limiter.held < 1.0);
        assert_eq!(limiter.run(quiet, 0.0), quiet);
        assert_eq!(limiter.held, 1.0);
        assert_eq!(limiter.run(quiet, 1.0), quiet);
    }

    #[test]
    fn s_curve_attack_is_monotonic_and_never_overshoots() {
        let threshold = 10f64.powf(-0.1 / 20.0);
        for rate in [22050.0, 44100.0, 48000.0, 192000.0] {
            let lookahead = lookahead_frames(rate, true);
            let mut limiter = Limiter::new(rate, true);
            let peak = 2.0 * LIMIT;
            let mut gains = vec![limiter.gain(peak)];
            for _ in 1..=lookahead {
                gains.push(limiter.gain(0.0));
            }
            assert!(
                gains.windows(2).all(|w| w[1] <= w[0]),
                "not monotonic at {rate}: {gains:?}"
            );
            let target = LIMIT / peak;
            assert!((gains[lookahead] - target).abs() < 1e-12, "{rate}");
            let losses: Vec<f64> = gains.windows(2).map(|w| w[0] - w[1]).collect();
            let steepest = losses.iter().fold(0.0f64, |m, &d| m.max(d));
            assert!(losses[0] > 0.0, "{rate}: {losses:?}");
            assert!(losses[0] < 0.5 * steepest, "{rate}: {losses:?}");
            let last = *losses.last().unwrap();
            assert!(last > 0.0, "{rate}: {losses:?}");
            assert!(last < 0.5 * steepest, "{rate}: {losses:?}");
            for step in [false, true] {
                let mut limiter = Limiter::new(rate, true);
                let mut peak_out = 0.0f64;
                for i in 0..(2 * lookahead + 4) {
                    let x = if step || i == 0 { [1.5; 2] } else { [0.0; 2] };
                    let y = limiter.run(x, 1.0);
                    peak_out = peak_out.max(y[0].abs().max(y[1].abs()));
                }
                assert!(peak_out <= threshold, "{step} at {rate}: {peak_out}");
                assert!(peak_out > 0.9 * threshold, "{step} at {rate}: {peak_out}");
            }
        }
        // the smallest lookahead still reaches its target and never overshoots
        let rate = 2000.0;
        assert_eq!(lookahead_frames(rate, true), 1);
        let mut limiter = Limiter::new(rate, true);
        let peak = 2.0 * LIMIT;
        let mut gains = vec![limiter.gain(peak)];
        gains.push(limiter.gain(0.0));
        let target = LIMIT / peak;
        assert!(gains.windows(2).all(|w| w[1] <= w[0]));
        assert!((gains[1] - target).abs() < 1e-12, "{gains:?}");
        for step in [false, true] {
            let mut limiter = Limiter::new(rate, true);
            let mut peak_out = 0.0f64;
            for i in 0..6 {
                let x = if step || i == 0 { [1.5; 2] } else { [0.0; 2] };
                let y = limiter.run(x, 1.0);
                peak_out = peak_out.max(y[0].abs().max(y[1].abs()));
            }
            assert!(peak_out <= threshold, "{step}: {peak_out}");
            assert!(peak_out > 0.9 * threshold, "{step}: {peak_out}");
        }
    }

    #[test]
    fn limiter_queues_never_grow() {
        let sizes = |l: &Limiter| {
            (
                l.delay.capacity(),
                l.peaks.capacity(),
                l.ramp1.gains.capacity(),
                l.ramp2.gains.capacity(),
            )
        };
        let mut limiter = Limiter::new(RATE, true);
        let before = sizes(&limiter);
        assert_eq!(limiter.gain(LIMIT), 1.0);
        assert!(limiter.peaks.is_empty());
        // falling levels hide nothing, the most peaks the window can hold
        for i in 0..1000 {
            limiter.run([1000.0 - f64::from(i); 2], 1.0);
        }
        assert_eq!(limiter.peaks.len(), frames_in(LOOKAHEAD_MS, RATE) + 1);
        assert_eq!(sizes(&limiter), before);

        // nor when it's switched, whatever it started with
        for start in [true, false] {
            let mut limiter = Limiter::new(RATE, start);
            let before = sizes(&limiter);
            for enabled in [false, true, false, true] {
                limiter.set_lookahead(enabled);
                assert_eq!(limiter.delay.len(), lookahead_frames(RATE, enabled));
                for i in 0..1000 {
                    limiter.run([1000.0 - f64::from(i); 2], 1.0);
                }
                assert_eq!(sizes(&limiter), before);
            }
        }
    }

    #[test]
    fn a_switched_limiter_is_like_a_new_one() {
        for enabled in [true, false] {
            let mut switched = Limiter::new(RATE, enabled);
            // much louder than what comes after, so anything left of it shows
            for next in [!enabled, enabled] {
                for x in noise(80.0, 500) {
                    switched.run(x.map(f64::from), 1.0);
                }
                switched.set_lookahead(next);
            }
            let mut new = Limiter::new(RATE, enabled);
            // the delay's silence would hide what is left in these
            let ramps = |l: &Limiter| [&l.ramp1, &l.ramp2].map(|r| (r.gains.clone(), r.sum));
            assert_eq!(ramps(&switched), ramps(&new));
            for x in noise(2.0, 500) {
                let x = x.map(f64::from);
                assert_eq!(switched.run(x, 1.0), new.run(x, 1.0));
            }
        }
    }

    #[test]
    fn flat_is_a_pure_delay() {
        for (rate, delay_on) in [(44100.0, 22), (48000.0, 24), (192000.0, 96)] {
            for limiter in [true, false] {
                let delay = lookahead_frames(rate, limiter);
                assert_eq!(delay, if limiter { delay_on } else { 0 });
                let mut dsp = settled(rate, &Params::new(&[], 0.0, limiter, false, rate));
                let x = noise(0.5, 4000);
                let mut y = x.clone();
                dsp.process(&mut y);
                assert!(y[delay..] == x[..4000 - delay], "{rate} {limiter}");
            }
        }
    }

    #[test]
    fn stats_see_the_input_and_the_output() {
        let mut p = params(&[], 6.0);
        p.limiter = false;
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
            (
                "limiter",
                Params {
                    limiter: false,
                    ..base
                },
            ),
            ("mute", Params { mute: true, ..base }),
        ];
        let step = |x: &[[f32; 2]]| {
            x.windows(2)
                .fold(0.0, |m: f32, w| m.max((w[1][0] - w[0][0]).abs()))
        };
        for (name, edit) in edits {
            for freq in [60.0, 440.0, 1000.0] {
                // loud enough that the limiter works in its own case
                let amp = if name == "limiter" { 1.5 } else { 0.2 };
                let mut dsp = settled(RATE, &base);
                let mut x = sine(freq, amp, RATE, 96000);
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
            false,
            RATE,
        );
        let mut dsp = settled(RATE, &start);
        let mut pre = sine(1000.0, 0.1, RATE, 48000);
        dsp.process(&mut pre);
        let moved = Params::new(
            &[band(Kind::Peaking, 10.0, 12.0, 20.0)],
            -12.0,
            false,
            false,
            RATE,
        );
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
            Params::new(&bands, -12.0, false, false, RATE)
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

    #[test]
    fn enabling_the_limiter_live_limits_from_the_first_sample() {
        let p = Params::new(&[], 30.0, false, false, RATE);
        let mut dsp = Dsp::new(RATE, &p);
        // fade out and stay silent while the route swaps the limiter in
        let mut muted = p;
        muted.mute = true;
        dsp.set(&muted);
        let mut silence = vec![[0.0; 2]; frames_in(FADE_OUT_MS, RATE) + 8];
        dsp.process(&mut silence);
        dsp.set_limiter_delay(true);
        let mut on = p;
        on.limiter = true;
        dsp.set(&on);
        let mut x = sine(1000.0, 1.0, RATE, 24000);
        let stats = dsp.process(&mut x);
        let ceiling = 10f64.powf(-0.1 / 20.0);
        let peak = f64::from(peak(&x));
        assert!(peak <= ceiling, "peak {peak} above {ceiling}");
        assert_eq!(stats.clipped, 0);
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
        bypass.process(&mut [[4.0; 2]]);
        bypass.process(&mut vec![[0.0; 2]; frames_in(5000.0, RATE)]);
        time("flat after peak", &mut bypass, &|_, _| {});
        let boost = params(&bands, 0.0);
        time("gliding", &mut dsp, &|dsp, i| {
            dsp.set(if i % 2 == 0 { &flat } else { &boost })
        });
    }
}
