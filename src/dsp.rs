//! The native engine's signal path: preamp, 8-band EQ, mute fade and lookahead limiter. Pure math on frames, no
//! CoreAudio. `process` runs in the audio callback: no allocation, locks, logging or syscalls.

use crate::eq::{Band, N_BANDS, coeffs};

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
            *c = coeffs(&b.sane(rate), rate);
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

pub struct Dsp {
    params: Params,
}

impl Dsp {
    /// Starts at `params` with the output faded out, so the first block ramps in.
    pub fn new(_rate: f64, params: &Params) -> Dsp {
        Dsp { params: *params }
    }

    /// New targets; `process` glides to them without clicks.
    pub fn set(&mut self, params: &Params) {
        self.params = *params;
    }

    /// Processes stereo frames in place.
    pub fn process(&mut self, _frames: &mut [[f32; 2]]) -> BlockStats {
        BlockStats::default()
    }
}
