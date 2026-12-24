//! The native engine's device side: one private aggregate holding the real output and our muting process tap, and
//! one IOProc that reads the tap, runs `Dsp` and writes the output.

use crate::dsp::Params;
use crate::spectrum::Ring;
use crate::tap::ObjectId;
use std::sync::Arc;

/// Levels since the previous `NativeIo::meters` call, linear.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Meters {
    pub in_peak: [f32; 2],
    pub in_rms: [f32; 2],
    pub out_peak: [f32; 2],
    pub out_rms: [f32; 2],
    /// Totals since `start`.
    pub clipped: u64,
    pub overloads: u64,
    /// Callback time over buffer time, 0..1, the worst since the previous call.
    pub load: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Health {
    Running,
    /// No callback for a while.
    Stalled,
    OutputGone,
    /// The output now runs at this rate, so the coefficients are wrong.
    RateChanged(u32),
}

pub struct NativeIo {}

impl NativeIo {
    /// Plays system audio, except our own process and `call_apps`, through `params` to the output device named
    /// `output`. Sets that device to `rate` first when it runs at another one.
    pub fn start(
        _output: &str,
        _rate: u32,
        _buffer: u32,
        _call_apps: &[ObjectId],
        _params: &Params,
        _ring: Arc<Ring>,
    ) -> Result<NativeIo, String> {
        Err("not implemented".into())
    }

    pub fn set_params(&self, _params: &Params) {}

    /// Edits the live tap in place.
    pub fn set_call_apps(&self, _call_apps: &[ObjectId]) -> Result<(), String> {
        Ok(())
    }

    /// Whether the callback also feeds the analyzer's Ring with the sound before the EQ.
    pub fn set_analyze(&self, _on: bool) {}

    pub fn meters(&self) -> Meters {
        Meters::default()
    }

    pub fn health(&self) -> Health {
        Health::Stalled
    }

    /// Frames per callback the device really uses.
    pub fn buffer(&self) -> u32 {
        0
    }

    /// Drops it without touching CoreAudio objects, whose ids are stale after coreaudiod restarted.
    pub fn forget(self) {}
}
