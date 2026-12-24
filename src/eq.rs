use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::f64::consts::PI;
use std::fmt::Write;
use std::path::Path;

/// The response curves' frequency axis.
pub const F_MIN: f64 = 20.0;
pub const F_MAX: f64 = 20000.0;

// what the editor offers and the engine config is held to
pub const FREQ_MIN: f64 = 10.0;
pub const GAIN_MIN: f64 = -24.0;
pub const GAIN_MAX: f64 = 12.0;
pub const Q_MIN: f64 = 0.1;
pub const Q_MAX: f64 = 20.0;
pub const PREAMP_MIN: f64 = -30.0;

/// Highest band frequency at sample rate `fs`, just under Nyquist.
pub fn freq_max(fs: f64) -> f64 {
    (fs / 2.0 - 100.0).max(FREQ_MIN)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Kind {
    Peaking,
    Lowshelf,
    Highshelf,
    Lowpass,
    Highpass,
}

impl Kind {
    pub const ALL: [Kind; 5] = [
        Kind::Peaking,
        Kind::Lowshelf,
        Kind::Highshelf,
        Kind::Lowpass,
        Kind::Highpass,
    ];
    pub fn has_gain(self) -> bool {
        !matches!(self, Kind::Lowpass | Kind::Highpass)
    }
    pub fn label(self) -> &'static str {
        match self {
            Kind::Peaking => "Peak",
            Kind::Lowshelf => "Low shelf",
            Kind::Highshelf => "High shelf",
            Kind::Lowpass => "Low pass",
            Kind::Highpass => "High pass",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Band {
    pub on: bool,
    pub kind: Kind,
    pub freq: f64,
    pub gain: f64,
    pub q: f64,
}

impl Default for Band {
    fn default() -> Self {
        Band {
            on: true,
            kind: Kind::Peaking,
            freq: 1000.0,
            gain: 0.0,
            q: 1.0,
        }
    }
}

impl Band {
    /// The band as the engine runs it, held to the editor's ranges: camilladsp rejects the whole config for a
    /// Q <= 0 or a frequency at or past Nyquist (an old 48 kHz band after a switch to a 44.1 kHz output, an import).
    pub fn sane(&self, fs: f64) -> Band {
        Band {
            freq: self.freq.clamp(FREQ_MIN, freq_max(fs)),
            gain: self.gain.clamp(GAIN_MIN, GAIN_MAX),
            q: self.q.clamp(Q_MIN, Q_MAX),
            ..self.clone()
        }
    }
}

pub const N_BANDS: usize = 8;

/// The fixed 8-band layout: low cut, low shelf, five bells, high shelf. All off until touched.
pub fn default_bands() -> Vec<Band> {
    const SLOTS: [(Kind, f64, f64); N_BANDS] = [
        (Kind::Highpass, 30.0, 0.71),
        (Kind::Lowshelf, 100.0, 0.7),
        (Kind::Peaking, 200.0, 1.0),
        (Kind::Peaking, 500.0, 1.0),
        (Kind::Peaking, 1000.0, 1.0),
        (Kind::Peaking, 2500.0, 1.0),
        (Kind::Peaking, 5000.0, 1.0),
        (Kind::Highshelf, 10000.0, 0.7),
    ];
    SLOTS
        .iter()
        .map(|&(kind, freq, q)| Band {
            on: false,
            kind,
            freq,
            gain: 0.0,
            q,
        })
        .collect()
}

/// Forces any band list (old settings, presets, imports) into the 8 slots and the ranges the engine plays; bands that
/// are off go first, unused slots stay default and off.
pub fn fit_bands(bands: &mut Vec<Band>) {
    if bands.len() > N_BANDS {
        bands.retain(|b| b.on);
    }
    for b in bands.iter_mut() {
        b.gain = b.gain.clamp(GAIN_MIN, GAIN_MAX);
        b.q = b.q.clamp(Q_MIN, Q_MAX);
    }
    bands.truncate(N_BANDS);
    bands.extend_from_slice(&default_bands()[bands.len()..]);
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Preset {
    pub bands: Vec<Band>,
    pub auto_preamp: bool,
    pub preamp: f64,
}

impl Preset {
    /// `*self == s.to_preset()` without cloning the bands every frame.
    pub fn matches(&self, s: &Settings) -> bool {
        self.bands == s.bands && self.auto_preamp == s.auto_preamp && self.preamp == s.preamp
    }
}

/// Unknown keys (the old `capture`, `volume` and `resampler`) are ignored, so older settings files still load.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub playback: String,
    pub samplerate: u32,
    pub chunksize: u32,
    pub mute: bool,
    pub auto_preamp: bool,
    pub preamp: f64,
    /// Turn peaks down before they clip.
    pub limiter: bool,
    pub bands: Vec<Band>,
    /// A/B compare: drop the bands but keep the preamp so the level stays matched.
    pub bypass: bool,
    pub autostart: bool,
    pub start_hidden: bool,
    /// Playback and sample rate track the macOS default output.
    pub follow_default_output: bool,
    /// FaceTime, Zoom and other call apps bypass the tap (and the EQ).
    pub exclude_call_apps: bool,
    /// Run the EQ in this process instead of in camilladsp.
    pub native_engine: bool,
    /// The native engine takes the sound from CamillaTap.driver, when it's installed, instead of from a tap.
    pub low_latency: bool,
    /// Draw the live spectrum behind the response curve.
    pub analyzer: bool,
    pub presets: BTreeMap<String, Preset>,
    pub preset: String,
}

impl Settings {
    pub fn to_preset(&self) -> Preset {
        Preset {
            bands: self.bands.clone(),
            auto_preamp: self.auto_preamp,
            preamp: self.preamp,
        }
    }
    /// The loaded preset exists and the EQ was edited since.
    pub fn preset_modified(&self) -> bool {
        self.presets
            .get(&self.preset)
            .is_some_and(|p| !p.matches(self))
    }
    pub fn load_preset(&mut self, p: &Preset) {
        (self.bands, self.auto_preamp, self.preamp) = (p.bands.clone(), p.auto_preamp, p.preamp);
        fit_bands(&mut self.bands);
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            playback: String::new(),
            samplerate: 48000,
            chunksize: 128,
            mute: false,
            auto_preamp: true,
            preamp: 0.0,
            limiter: true,
            bands: default_bands(),
            bypass: false,
            autostart: false,
            start_hidden: false,
            follow_default_output: true,
            exclude_call_apps: true,
            native_engine: false,
            low_latency: true,
            analyzer: true,
            presets: BTreeMap::new(),
            preset: String::new(),
        }
    }
}

/// Reads the settings file. One that doesn't parse is moved to `settings.json.bad` so the next save can't
/// overwrite its presets; the returned note tells the user. The flag is true when the file could be neither
/// read nor moved aside: saving must then stay off so the unread file survives.
pub fn load_settings(path: &Path) -> (Settings, String, bool) {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (Settings::default(), String::new(), false);
        }
        Err(e) => {
            let note = format!(
                "Couldn't read settings.json ({e}); started with defaults and won't save over it"
            );
            return (Settings::default(), note, true);
        }
    };
    match serde_json::from_slice(&bytes) {
        Ok(s) => (s, String::new(), false),
        Err(e) => {
            // never replace an earlier backup: settings.json.bad, then .bad.1, .bad.2, …
            let bad = (0..)
                .map(|i| match i {
                    0 => path.with_extension("json.bad"),
                    i => path.with_extension(format!("json.bad.{i}")),
                })
                .find(|p| !p.exists())
                .unwrap();
            match std::fs::rename(path, &bad) {
                Ok(()) => {
                    let note = format!(
                        "Couldn't read settings.json ({e}); moved it to {} and started with defaults",
                        bad.display()
                    );
                    (Settings::default(), note, false)
                }
                Err(re) => {
                    let note = format!(
                        "Couldn't read settings.json ({e}) or move it aside ({re}); started with defaults and won't save over it"
                    );
                    (Settings::default(), note, true)
                }
            }
        }
    }
}

/// Writes a sibling temp file and renames it over `path`, so a crash mid-write can't leave half a file.
pub fn save_settings(path: &Path, s: &Settings) -> Result<(), String> {
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let body = serde_json::to_vec_pretty(s).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, body)
        .and_then(|()| std::fs::rename(&tmp, path))
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("Couldn't save settings.json: {e}")
        })
}

/// RBJ cookbook coefficients normalized to a0 = 1: [b0, b1, b2, a1, a2].
pub fn coeffs(b: &Band, fs: f64) -> [f64; 5] {
    let b = &b.sane(fs);
    let w0 = 2.0 * PI * b.freq / fs;
    let (sn, cs) = w0.sin_cos();
    let alpha = sn / (2.0 * b.q);
    let a = 10f64.powf(b.gain / 40.0);
    let sa = 2.0 * a.sqrt() * alpha;
    let (b0, b1, b2, a0, a1, a2) = match b.kind {
        Kind::Peaking => (
            1.0 + alpha * a,
            -2.0 * cs,
            1.0 - alpha * a,
            1.0 + alpha / a,
            -2.0 * cs,
            1.0 - alpha / a,
        ),
        Kind::Lowshelf => (
            a * ((a + 1.0) - (a - 1.0) * cs + sa),
            2.0 * a * ((a - 1.0) - (a + 1.0) * cs),
            a * ((a + 1.0) - (a - 1.0) * cs - sa),
            (a + 1.0) + (a - 1.0) * cs + sa,
            -2.0 * ((a - 1.0) + (a + 1.0) * cs),
            (a + 1.0) + (a - 1.0) * cs - sa,
        ),
        Kind::Highshelf => (
            a * ((a + 1.0) + (a - 1.0) * cs + sa),
            -2.0 * a * ((a - 1.0) + (a + 1.0) * cs),
            a * ((a + 1.0) + (a - 1.0) * cs - sa),
            (a + 1.0) - (a - 1.0) * cs + sa,
            2.0 * ((a - 1.0) - (a + 1.0) * cs),
            (a + 1.0) - (a - 1.0) * cs - sa,
        ),
        Kind::Lowpass => (
            (1.0 - cs) / 2.0,
            1.0 - cs,
            (1.0 - cs) / 2.0,
            1.0 + alpha,
            -2.0 * cs,
            1.0 - alpha,
        ),
        Kind::Highpass => (
            (1.0 + cs) / 2.0,
            -(1.0 + cs),
            (1.0 + cs) / 2.0,
            1.0 + alpha,
            -2.0 * cs,
            1.0 - alpha,
        ),
    };
    [b0 / a0, b1 / a0, b2 / a0, a1 / a0, a2 / a0]
}

fn mag_db(c: &[f64; 5], w: f64) -> f64 {
    // |b0 + b1 z^-1 + b2 z^-2| / |1 + a1 z^-1 + a2 z^-2| with z = e^{jw}
    let (s1, c1) = w.sin_cos();
    let (s2, c2) = (2.0 * w).sin_cos();
    let nr = c[0] + c[1] * c1 + c[2] * c2;
    let ni = -(c[1] * s1 + c[2] * s2);
    let dr = 1.0 + c[3] * c1 + c[4] * c2;
    let di = -(c[3] * s1 + c[4] * s2);
    10.0 * ((nr * nr + ni * ni) / (dr * dr + di * di)).log10()
}

/// One band's gain in dB at frequency `f`.
pub fn band_db_at(b: &Band, fs: f64, f: f64) -> f64 {
    mag_db(&coeffs(b, fs), 2.0 * PI * f / fs)
}

/// Combined EQ response (without preamp) at log-spaced points from 20 Hz to 20 kHz.
pub fn response(bands: &[Band], fs: f64, points: usize) -> Vec<[f64; 2]> {
    let cs: Vec<_> = bands
        .iter()
        .filter(|b| b.on)
        .map(|b| coeffs(b, fs))
        .collect();
    (0..points)
        .map(|i| {
            let f = F_MIN * (F_MAX / F_MIN).powf(i as f64 / (points - 1) as f64);
            let w = 2.0 * PI * f / fs;
            [f, cs.iter().map(|c| mag_db(c, w)).sum()]
        })
        .collect()
}

/// Preamp that cancels the largest boost of the curve, so the EQ never adds gain.
pub fn auto_preamp(bands: &[Band], fs: f64) -> f64 {
    let cs: Vec<_> = bands
        .iter()
        .filter(|b| b.on)
        .map(|b| coeffs(b, fs))
        .collect();
    // dense log grid from ~DC to Nyquist plus every band centre, so narrow peaks and shelf plateaus aren't missed
    let grid = (0..2000).map(|i| (fs / 2.0f64).powf(i as f64 / 1999.0));
    let peak = grid
        .chain(bands.iter().filter(|b| b.on).map(|b| b.freq))
        .map(|f| {
            cs.iter()
                .map(|c| mag_db(c, 2.0 * PI * f.min(fs / 2.0 - 1.0) / fs))
                .sum::<f64>()
        })
        .fold(0.0, f64::max);
    // 1e-6 absorbs float noise at an exact boost; + 0.0 turns -0.0 into 0.0 for display
    -(peak * 10.0 - 1e-6).ceil() / 10.0 + 0.0
}

pub fn effective_preamp(s: &Settings) -> f64 {
    if s.auto_preamp {
        auto_preamp(&s.bands, s.samplerate as f64)
    } else {
        s.preamp.clamp(PREAMP_MIN, 0.0)
    }
}

/// The bands boost more than the preamp takes away, so the peak limiter turns loud passages down.
pub fn boost_exceeds_preamp(s: &Settings) -> bool {
    effective_preamp(s) > auto_preamp(&s.bands, s.samplerate as f64)
}

/// Ringbuffer target fill: at least ~4 ms and two CoreAudio IO callbacks, clamped to the engine's
/// chunksize..=6*chunksize limits. A target under one IO pull (128-chunk vs 512-frame callback) underruns.
pub fn target_level_with_io(chunksize: u32, samplerate: u32, io_frames: u32) -> u32 {
    if chunksize == 0 {
        return 0;
    }
    let margin_4ms = (samplerate as f64 * 0.004).round() as u32;
    let callback_margin = io_frames.max(chunksize).saturating_mul(2);
    margin_4ms
        .max(callback_margin)
        .clamp(chunksize, chunksize.saturating_mul(6))
}

const BASE_RAMP_MS: f64 = 25.0;

/// Ramp time of the preamp, at least one chunk: camilladsp rounds it to whole chunks, and zero chunks is a jump.
pub fn preamp_ramp_ms(chunksize: u32, samplerate: u32) -> f64 {
    if samplerate == 0 {
        return BASE_RAMP_MS;
    }
    BASE_RAMP_MS.max((chunksize as f64 * 1000.0 / samplerate as f64).ceil())
}

/// Full CamillaDSP v5 config: the process tap aggregate in, the DAC out, preamp + biquads on both channels.
/// Tests only; the app passes the devices' probed IO buffer to `build_config_with_io`.
#[cfg(test)]
pub fn build_config(s: &Settings) -> Value {
    build_config_with_io(s, s.chunksize)
}

/// `build_config` with `target_level` sized for the CoreAudio IO buffer the engine will get.
/// The preamp's value isn't in it: the engine thread sets it on the Aux1 fader.
pub fn build_config_with_io(s: &Settings, io_frames: u32) -> Value {
    let mut filters = serde_json::Map::new();
    let mut names = vec![json!("preamp")];
    filters.insert(
        "preamp".into(),
        // a Gain filter jumps to a new value, which clicks; this one ramps
        json!({"type": "Volume", "parameters": {"fader": "Aux1", "ramp_time_ms": preamp_ramp_ms(s.chunksize, s.samplerate)}}),
    );
    for (i, b) in s.bands.iter().enumerate() {
        let mut b = b.sane(s.samplerate as f64);
        // off is a 0 dB bell, which changes nothing: camilladsp clicks when a filter or step comes or goes
        if !b.on || s.bypass {
            (b.kind, b.gain) = (Kind::Peaking, 0.0);
        }
        let name = format!("band{}", i + 1);
        let mut p = json!({"type": format!("{:?}", b.kind), "freq": b.freq, "q": b.q});
        if b.kind.has_gain() {
            p["gain"] = json!(b.gain);
        }
        filters.insert(name.clone(), json!({"type": "Biquad", "parameters": p}));
        names.push(json!(name));
    }
    let mut config = json!({
        "title": "camillatap",
        "devices": {
            "samplerate": s.samplerate,
            "chunksize": s.chunksize,
            // the tap and the DAC run on different clocks; the resampler absorbs the drift
            "enable_rate_adjust": true,
            // AsyncPoly has no anti-imaging filter: Cubic distorts 10 kHz at -34 dB and loses 4 dB at 20 kHz;
            // this one stays under -130 dB for 1.3 ms more latency
            "resampler": {"type": "AsyncSinc", "profile": "Fast"},
            "capture": {"type": "CoreAudio", "channels": 2, "device": crate::tap::TAP_AGGREGATE_NAME},
            "playback": {"type": "CoreAudio", "channels": 2, "device": s.playback},
        },
        "filters": filters,
        // delays the sound by the attack time, so it's already turned down when a peak arrives;
        // on by default, since cuts alone can raise the peaks of a loud master by several dB;
        // a peak at exactly 0 dB counts as clipped on integer DAC formats
        "processors": {"limiter": {"type": "LookaheadLimiter", "parameters": {
            "channels": 2, "limit": -0.1, "attack": 1.0, "attack_unit": "ms", "release": 150.0, "release_unit": "ms",
        }}},
        "pipeline": [
            {"type": "Filter", "channels": [0, 1], "names": names},
            {"type": "Processor", "name": "limiter"},
        ],
    });
    if !s.limiter {
        config["pipeline"].as_array_mut().unwrap().pop();
    }
    // the default target is one chunk, which underran 16-18/min on sustained CoreAudio at chunksize 64
    if s.chunksize > 0 {
        config["devices"]["target_level"] =
            json!(target_level_with_io(s.chunksize, s.samplerate, io_frames));
    }
    config
}

/// The config for running `camilladsp <file>` without the app: nothing sets the fader there, so the preamp is a plain gain.
pub fn standalone_config(s: &Settings, io_frames: u32) -> Value {
    let mut config = build_config_with_io(s, io_frames);
    config["filters"]["preamp"] =
        json!({"type": "Gain", "parameters": {"gain": effective_preamp(s)}});
    config
}

/// The EQ as Equalizer APO text, which `parse_apo` reads back.
pub fn to_apo(s: &Settings) -> String {
    let mut text = format!(
        "Preamp: {} dB
",
        effective_preamp(s)
    );
    for (i, b) in s.bands.iter().enumerate() {
        let b = b.sane(s.samplerate as f64);
        let state = if b.on { "ON" } else { "OFF" };
        let code = match b.kind {
            Kind::Peaking => "PK",
            Kind::Lowshelf => "LSC",
            Kind::Highshelf => "HSC",
            Kind::Lowpass => "LPQ",
            Kind::Highpass => "HPQ",
        };
        let _ = write!(text, "Filter {}: {state} {code} Fc {} Hz", i + 1, b.freq);
        if b.kind.has_gain() {
            let _ = write!(text, " Gain {} dB", b.gain);
        }
        let _ = writeln!(text, " Q {}", b.q);
    }
    text
}

/// RBJ Q of a shelf with slope `s` (1 = 12 dB/oct), as Equalizer APO's BiQuad.cpp computes it.
fn shelf_q(gain: f64, s: f64) -> f64 {
    let a = 10f64.powf(gain / 40.0);
    let x = (a + 1.0 / a) * (1.0 / s - 1.0) + 2.0;
    // too steep for a biquad (Equalizer APO gets NaN here): use 12 dB/oct
    if x > 0.0 { x } else { 2.0 }.sqrt().recip()
}

/// How far Equalizer APO's BiQuadFilter.cpp puts a shelf's center from its corner, as a frequency ratio >= 1.
fn shelf_corner_ratio(gain: f64, q: f64) -> f64 {
    let a = 10f64.powf(gain / 40.0);
    let inv_s = (1.0 / (q * q) - 2.0) / (a + 1.0 / a) + 1.0;
    10f64.powf(gain.abs() / 80.0 * inv_s)
}

/// The dB/oct right after a shelf's type: "6dB" or "6 dB". None if missing, malformed or not positive.
fn apo_slope(t: &[&str]) -> Option<f64> {
    let first = t.first()?.to_ascii_lowercase();
    let n = match first.strip_suffix("db") {
        Some(n) => n,
        None if t.get(1)?.eq_ignore_ascii_case("db") => &first,
        None => return None,
    };
    n.parse().ok().filter(|v: &f64| v.is_finite() && *v > 0.0)
}

/// Where ON or OFF stands in the words of a `Filter` line; None for any other line.
fn apo_state(t: &[&str]) -> Option<usize> {
    let pos = t.iter().position(|w| *w == "ON" || *w == "OFF")?;
    t[0].starts_with("Filter").then_some(pos)
}

/// The band of a `Filter` line with its ON or OFF at `pos`; None if the type or frequency can't be used.
fn apo_filter(t: &[&str], pos: usize) -> Option<Band> {
    let code = t.get(pos + 1).copied().unwrap_or("");
    let kind = match code {
        "PK" | "PEQ" | "Modal" => Kind::Peaking,
        "LS" | "LSC" | "LSQ" => Kind::Lowshelf,
        "HS" | "HSC" | "HSQ" => Kind::Highshelf,
        "LP" | "LPQ" => Kind::Lowpass,
        "HP" | "HPQ" => Kind::Highpass,
        _ => return None,
    };
    let val = |key: &str| {
        t.iter()
            .position(|w| *w == key)
            .and_then(|i| t.get(i + 1))
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite())
    };
    // a number we can't read, e.g. with a decimal comma, must not turn into a default
    if ["Gain", "Q"]
        .iter()
        .any(|k| t.contains(k) && val(k).is_none())
    {
        return None;
    }
    let mut freq = val("Fc")?;
    let gain = val("Gain").unwrap_or(0.0);
    let q = if matches!(kind, Kind::Lowshelf | Kind::Highshelf) {
        // the gain the band will run at, so slope and corner fit it
        let g = gain.clamp(GAIN_MIN, GAIN_MAX);
        let corner = matches!(code, "LS" | "HS");
        let q = apo_slope(&t[pos + 2..])
            .map(|db| shelf_q(g, db / 12.0))
            .or_else(|| val("Q"))
            .filter(|q| q.is_finite() && *q > 0.0);
        // LS/HS give the corner frequency, except in their bare form
        if let (true, Some(q)) = (corner, q) {
            let ratio = shelf_corner_ratio(g, q.clamp(Q_MIN, Q_MAX));
            if kind == Kind::Lowshelf {
                freq *= ratio;
            } else {
                freq /= ratio;
            }
        }
        // the ratio can overflow a huge Fc; inf would be saved as null
        if !freq.is_finite() {
            return None;
        }
        // Equalizer APO's default slope; it ignores "BW Oct" on shelves
        q.unwrap_or_else(|| shelf_q(g, 0.9))
    } else {
        // "BW Oct N" → Q = sqrt(2^N) / (2^N - 1)
        val("Q")
            .or_else(|| val("Oct").map(|n| 2f64.powf(n).sqrt() / (2f64.powf(n) - 1.0)))
            .filter(|q| q.is_finite())
            .unwrap_or(0.707)
    };
    Some(Band {
        on: t[pos] == "ON",
        kind,
        freq,
        gain,
        q,
    })
}

/// Parses Equalizer APO lines.
/// Returns the bands and the preamp line if present.
pub fn parse_apo(text: &str) -> (Vec<Band>, Option<f64>) {
    let mut bands = Vec::new();
    let mut preamp = None;
    for line in text.lines() {
        let t: Vec<&str> = line.split_whitespace().collect();
        if t.first().is_some_and(|w| w.eq_ignore_ascii_case("preamp:")) {
            preamp = t
                .get(1)
                .and_then(|v| v.parse().ok())
                .filter(|v: &f64| v.is_finite());
            continue;
        }
        if let Some(band) = apo_state(&t).and_then(|pos| apo_filter(&t, pos)) {
            bands.push(band);
        }
    }
    (bands, preamp)
}

/// What `parse_apo` loses from `text`, as a sentence for the import window; None if the sound is unaffected.
pub fn apo_warning(text: &str) -> Option<String> {
    let mut skipped = 0;
    let mut per_channel = false;
    for line in text.lines() {
        let t: Vec<&str> = line.split_whitespace().collect();
        if let Some(pos) = apo_state(&t) {
            // REW exports its empty slots as "ON None"
            let empty = t.get(pos + 1) == Some(&"None");
            if t[pos] == "ON" && !empty && apo_filter(&t, pos).is_none() {
                skipped += 1;
            }
        } else if let Some((command, args)) = line.split_once(':') {
            match command.trim().to_ascii_lowercase().as_str() {
                "preamp" if parse_apo(line).1.is_none() => skipped += 1,
                "graphiceq" | "convolution" | "delay" | "copy" | "include"
                | "loudnesscorrection" | "vstplugin" => skipped += 1,
                "channel" => {
                    let args = args.to_ascii_lowercase();
                    let has = |name: &str| args.split_whitespace().any(|c| c == name);
                    // left and right together are every channel this app has
                    per_channel |=
                        !(has("all") || (has("l") || has("1")) && (has("r") || has("2")));
                }
                _ => {}
            }
        }
    }
    let lines = match skipped {
        1 => "1 unsupported line was skipped".to_string(),
        n => format!("{n} unsupported lines were skipped"),
    };
    let lost = match (skipped > 0, per_channel) {
        (false, false) => None,
        (true, false) => Some(format!("{lines}.")),
        (false, true) => Some("Per-channel filters will apply to both channels.".to_string()),
        (true, true) => Some(format!(
            "{lines}, and per-channel filters will apply to both channels."
        )),
    };
    let (bands, preamp) = parse_apo(text);
    let limited = preamp.is_some_and(|p| !(PREAMP_MIN..=0.0).contains(&p))
        || bands.iter().filter(|b| b.on).any(|b| {
            b.kind.has_gain() && !(GAIN_MIN..=GAIN_MAX).contains(&b.gain)
                || !(Q_MIN..=Q_MAX).contains(&b.q)
        });
    let limits = limited.then(|| {
        format!(
            "Values are limited to preamp {PREAMP_MIN} to 0 dB, gain {GAIN_MIN} to +{GAIN_MAX} dB, \
             Q {Q_MIN} to {Q_MAX}."
        )
    });
    let all: Vec<String> = lost.into_iter().chain(limits).collect();
    (!all.is_empty()).then(|| all.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_matches_like_to_preset() {
        let mut s = Settings::default();
        let p = s.to_preset();
        let same = |p: &Preset, s: &Settings| {
            assert_eq!(p.matches(s), *p == s.to_preset());
            p.matches(s)
        };
        assert!(same(&p, &s));
        s.bands[2].gain = 1.5;
        assert!(!same(&p, &s));
        s.bands[2].gain = p.bands[2].gain;
        s.bands[3].on = true;
        assert!(!same(&p, &s));
        s.bands = p.bands.clone();
        s.auto_preamp = !s.auto_preamp;
        assert!(!same(&p, &s));
        s.auto_preamp = p.auto_preamp;
        s.preamp -= 1.0;
        assert!(!same(&p, &s));
        s.preamp = p.preamp;
        // settings a preset doesn't store never mark it modified
        s.mute = !s.mute;
        s.samplerate = 96000;
        assert!(same(&p, &s));
    }

    #[test]
    fn bands_always_fit_eight_slots() {
        let d = default_bands();
        assert!(d.len() == N_BANDS && d.iter().all(|b| !b.on));
        let mine = Band {
            freq: 160.0,
            gain: -3.0,
            ..Band::default()
        };
        let mut short = vec![mine.clone()];
        fit_bands(&mut short);
        assert_eq!(short.len(), N_BANDS);
        assert_eq!(short[0], mine);
        assert_eq!(short[1..], d[1..]);
        let mut long = vec![mine.clone(); 11];
        fit_bands(&mut long);
        assert_eq!(long, vec![mine.clone(); N_BANDS]);
        // bands that are off don't take the place of ones that are on
        let on = Band {
            on: true,
            ..mine.clone()
        };
        let off = Band { on: false, ..mine };
        let mut mixed = [vec![off; 3], vec![on.clone(); N_BANDS]].concat();
        fit_bands(&mut mixed);
        assert_eq!(mixed, vec![on.clone(); N_BANDS]);
        let mut wild = vec![Band {
            gain: 20.0,
            q: 50.0,
            ..on
        }];
        fit_bands(&mut wild);
        assert_eq!((wild[0].gain, wild[0].q), (GAIN_MAX, Q_MAX));
    }

    #[test]
    fn parses_apo_lines() {
        let txt = "# comment\n\nDevice: all\nFilter  1: ON  PK       Fc   63.0 Hz  Gain  -3.50 dB  Q  4.000\n\
                   Filter  2: OFF LS       Fc   105 Hz  Gain   2.0 dB\nFilter  3: ON  None\n\
                   Preamp: -6.2 dB\nFilter 4: ON HPQ Fc 25 Hz Q 0.5\nFilter 6: ON PEQ Fc 100 Hz Gain 1.0 dB BW Oct 1.0\nFilter 5: ON PK Fc x Hz Gain 1 dB Q 1\n\
                   Filter 7: ON  Modal    Fc     100 Hz  Gain   3.0 dB  Q  5.41  T60 target   100 ms";
        let (b, pre) = parse_apo(txt);
        assert_eq!(pre, Some(-6.2));
        assert_eq!(b.len(), 5);
        assert_eq!((b[4].kind, b[4].q), (Kind::Peaking, 5.41));
        assert!((b[3].q - std::f64::consts::SQRT_2).abs() < 1e-3);
        assert_eq!(
            b[0],
            Band {
                on: true,
                kind: Kind::Peaking,
                freq: 63.0,
                gain: -3.5,
                q: 4.0
            }
        );
        assert_eq!(
            b[1],
            Band {
                on: false,
                kind: Kind::Lowshelf,
                freq: 105.0,
                gain: 2.0,
                q: shelf_q(2.0, 0.9)
            }
        );
        assert_eq!(b[2].kind, Kind::Highpass);
        assert_eq!(b[2].q, 0.5);
    }

    fn apo_band(filter: &str) -> Band {
        let (mut b, _) = parse_apo(&format!("Filter 1: ON {filter}"));
        assert_eq!(b.len(), 1, "{filter}");
        b.remove(0)
    }

    fn near(a: f64, b: f64, tol: f64) {
        assert!((a - b).abs() < tol, "{a} != {b}");
    }

    // Expected values worked out from Equalizer APO 1.4's BiQuad.cpp and BiQuadFilter.cpp. The Q values in its
    // wiki's shelf examples (0.6473, 0.4272) are not these: they equal the same slopes only at a gain of 20 dB.
    #[test]
    fn apo_shelf_slope_sets_q_at_the_center() {
        for (text, kind, freq, gain, q) in [
            (
                "LSC 10.8 dB Fc 300 Hz Gain 5.0 dB",
                Kind::Lowshelf,
                300.0,
                5.0,
                0.6694,
            ),
            (
                "HSC 6 dB Fc 100 Hz Gain -6.0 dB",
                Kind::Highshelf,
                100.0,
                -6.0,
                0.4926,
            ),
            // no slope and no Q: 0.9 * 12 = 10.8 dB/oct, center frequency
            (
                "LS Fc 300 Hz Gain 5.0 dB",
                Kind::Lowshelf,
                300.0,
                5.0,
                0.6694,
            ),
            (
                "LSC Fc 300 Hz Gain 5.0 dB",
                Kind::Lowshelf,
                300.0,
                5.0,
                0.6694,
            ),
            (
                "LSQ Fc 300 Hz Gain 5.0 dB",
                Kind::Lowshelf,
                300.0,
                5.0,
                0.6694,
            ),
            (
                "HS Fc 1000 Hz Gain -3.0 dB",
                Kind::Highshelf,
                1000.0,
                -3.0,
                0.6703,
            ),
        ] {
            let b = apo_band(text);
            assert_eq!((b.kind, b.freq, b.gain), (kind, freq, gain), "{text}");
            near(b.q, q, 5e-5);
            // half the gain at the center, all of it on the shelf, none on the other side
            near(band_db_at(&b, 48000.0, freq), gain / 2.0, 1e-9);
            let (on, off) = if kind == Kind::Lowshelf {
                (1.0, 23900.0)
            } else {
                (23900.0, 1.0)
            };
            near(band_db_at(&b, 48000.0, on), gain, 0.01);
            near(band_db_at(&b, 48000.0, off), 0.0, 0.01);
        }
        // a stated slope wins over a Q
        let b = apo_band("LSC 12 dB Fc 300 Hz Gain 5 dB Q 3");
        near(b.q, std::f64::consts::FRAC_1_SQRT_2, 1e-9);
    }

    #[test]
    fn apo_shelf_corner_moves_to_the_center() {
        // text, corner, center, Q, dB at the corner
        for (text, corner, freq, q, at_corner) in [
            (
                "LS 6dB Fc 50.0 Hz Gain 7.2 dB",
                50.0,
                75.6781,
                0.48945,
                4.94718,
            ),
            (
                "LS 12dB Fc 2000 Hz Gain -5.0 dB",
                2000.0,
                2309.5640,
                std::f64::consts::FRAC_1_SQRT_2,
                -3.19168,
            ),
            (
                "HS 6dB Fc 12000 Hz Gain 10.0 dB",
                12000.0,
                6748.0959,
                0.47998,
                7.97449,
            ),
            (
                "HS 12dB Fc 500 Hz Gain 5.0 dB",
                500.0,
                432.9822,
                std::f64::consts::FRAC_1_SQRT_2,
                3.18341,
            ),
        ] {
            let b = apo_band(text);
            near(b.freq, freq, 1e-3);
            near(b.q, q, 5e-5);
            near(band_db_at(&b, 48000.0, b.freq), b.gain / 2.0, 1e-9);
            near(band_db_at(&b, 48000.0, corner), at_corner, 1e-3);
        }
    }

    #[test]
    fn apo_shelf_explicit_q_and_ignored_bandwidth() {
        for code in ["LSC", "LSQ", "HSC", "HSQ"] {
            let b = apo_band(&format!("{code} Fc 300 Hz Gain 5 dB Q 0.6473"));
            assert_eq!((b.freq, b.q), (300.0, 0.6473));
        }
        // a bandwidth is ignored: default slope, no corner shift
        for code in ["LS", "LSC", "LSQ", "HS", "HSC", "HSQ"] {
            let b = apo_band(&format!("{code} Fc 300 Hz Gain 5 dB BW Oct 1"));
            assert_eq!(b.freq, 300.0, "{code}");
            near(b.q, 0.6694, 5e-5);
        }
        // with LS/HS the frequency next to a Q is the corner; these Qs are a 6 dB/oct slope at their gain
        let b = apo_band("LS Fc 50 Hz Gain 7.2 dB Q 0.4894525");
        assert_eq!(b.q, 0.4894525);
        near(b.freq, 75.6781, 1e-3);
        let b = apo_band("HS Fc 100 Hz Gain -6 dB Q 0.4926357");
        near(b.freq, apo_band("HS 6dB Fc 100 Hz Gain -6 dB").freq, 1e-3);
    }

    #[test]
    fn apo_shelf_edge_cases_stay_finite() {
        for (a, b) in [
            ("LS 6dB", "LS 6 dB"),
            ("HS 12dB", "HS 12 DB"),
            ("LSC 10.8dB", "LSC 10.8 db"),
            // not a usable slope: same as none
            ("LSC xdB", "LSC"),
            ("LS 0 dB", "LS"),
            ("HS -6dB", "HS"),
            ("HSC dB", "HSC"),
            // too steep for a biquad
            ("LSC 1000 dB", "LSC 12 dB"),
        ] {
            let tail = "Fc 200 Hz Gain 4 dB";
            assert_eq!(
                apo_band(&format!("{a} {tail}")),
                apo_band(&format!("{b} {tail}"))
            );
        }
        for code in ["LS", "HS", "LSC", "HSC", "LSQ", "HSQ"] {
            for slope in [
                "",
                "1e-300 dB",
                "0.01 dB",
                "6dB",
                "12 dB",
                "13 dB",
                "1e300dB",
            ] {
                for gain in [0.0, 5.0, -24.0, 1e300, -1e300] {
                    for q in ["", "Q 0", "Q -1", "Q 1e-300", "Q 1e300", "BW Oct 0"] {
                        let text = format!("{code} {slope} Fc 1000 Hz Gain {gain} dB {q}");
                        let b = apo_band(&text);
                        assert!(b.freq.is_finite() && b.q.is_finite(), "{text}: {b:?}");
                        assert!(band_db_at(&b, 48000.0, 1000.0).is_finite(), "{text}");
                        if gain == 0.0 {
                            assert_eq!(b.freq, 1000.0, "{text}");
                            near(band_db_at(&b, 48000.0, 300.0), 0.0, 1e-9);
                        }
                    }
                }
            }
        }
        // an imported shelf exports as LSC/HSC with its Q and reads back the same
        for text in ["LS 6dB Fc 50 Hz Gain 7.2 dB", "HS Fc 1000 Hz Gain -3 dB"] {
            let s = Settings {
                bands: vec![apo_band(text)],
                ..Settings::default()
            };
            assert_eq!(parse_apo(&to_apo(&s)).0, s.bands);
        }
    }

    #[test]
    fn apo_shelf_drops_an_fc_that_overflows_when_scaled() {
        for text in [
            "Filter 1: ON LS 6dB Fc 1e308 Hz Gain 12 dB",
            "Filter 1: ON LS Fc 1e302 Hz Gain -24 dB Q 0.1",
        ] {
            assert!(parse_apo(text).0.is_empty(), "{text}");
        }
    }

    #[test]
    fn apo_text_round_trips() {
        let mut s = Settings::default();
        for (i, b) in s.bands.iter_mut().enumerate() {
            b.on = i % 3 != 0;
            b.kind = Kind::ALL[i % Kind::ALL.len()];
            b.gain = if b.kind.has_gain() {
                i as f64 - 3.3
            } else {
                0.0
            };
        }
        let text = to_apo(&s);
        assert!(
            text.contains(
                "Filter 2: ON LSC Fc 100 Hz Gain -2.3 dB Q 0.7
"
            ),
            "{text}"
        );
        let (bands, preamp) = parse_apo(&text);
        assert_eq!(bands, s.bands);
        assert_eq!(preamp, Some(effective_preamp(&s)));
    }

    #[test]
    fn apo_warning_names_what_the_import_loses() {
        let warns = |text: &str, want: &str| {
            assert_eq!(apo_warning(text).as_deref(), Some(want), "{text}");
        };
        let (l, r) = (
            "Channel: L\nFilter 1: ON PK Fc 100 Hz Gain -3 dB Q 1\n",
            "Channel: R\nFilter 2: ON PK Fc 100 Hz Gain -5 dB Q 1\n",
        );
        let both = "Per-channel filters will apply to both channels.";
        warns(&format!("{l}{r}"), both);
        warns(&format!("{l}Channel: all\n"), both);
        let one = "1 unsupported line was skipped.";
        for line in [
            "Filter 1: ON NO Fc 50 Hz",
            "Filter 1: ON PK Fc x Hz Gain 1 dB Q 1",
            "Filter 1: ON PK Fc 100 Hz Gain -3,5 dB Q 1",
            "Filter 1: ON PK Fc 100 Hz Gain -3 dB Q 1,41",
            "Preamp: -6,5 dB",
            "Filter 1: ON LS 6dB Fc 1e308 Hz Gain 12 dB",
            "GraphicEQ: 25 0; 40 -1.5",
            "  Include:other.txt",
        ] {
            warns(line, one);
        }
        warns(
            "Filter 1: ON AP Fc 50 Hz Q 1\nDelay: 5 ms",
            "2 unsupported lines were skipped.",
        );
        warns(
            &format!("{l}{r}Filter 3: ON BP Fc 50 Hz"),
            "1 unsupported line was skipped, and per-channel filters will apply to both channels.",
        );
        let limits = "Values are limited to preamp -30 to 0 dB, gain -24 to +12 dB, Q 0.1 to 20.";
        for line in [
            "Preamp: -36 dB",
            "Preamp: 3 dB",
            "Filter 1: ON PK Fc 100 Hz Gain 15 dB Q 1",
            "Filter 1: ON HPQ Fc 100 Hz Q 40",
        ] {
            warns(line, limits);
        }
        warns(
            "Preamp: -36 dB\nFilter 1: ON AP Fc 50 Hz Q 1",
            &format!("{one} {limits}"),
        );
    }

    #[test]
    fn apo_warning_is_quiet_when_nothing_is_lost() {
        for text in [
            "",
            "Filter 1: OFF NO Fc 50 Hz",
            "Filter 1: ON  None",
            "# GraphicEQ: 25 0\n\nFilter Settings file\nNotes: bright\nDevice: all\nChannel: all",
            "Channel: L R\nFilter 1: ON PK Fc 100 Hz Gain -3 dB Q 1",
            "Preamp: -6.4 dB\nFilter 1: ON LSC Fc 105 Hz Gain 5.5 dB Q 0.70\n\
             Filter 2: ON PK Fc 2100 Hz Gain -3.1 dB Q 1.41\nFilter 3: ON HSC Fc 10000 Hz Gain 2 dB Q 0.70",
        ] {
            assert_eq!(apo_warning(text), None, "{text}");
        }
        let mut s = Settings::default();
        for (b, kind) in s.bands.iter_mut().zip(Kind::ALL) {
            (b.on, b.kind) = (true, kind);
        }
        assert_eq!(apo_warning(&to_apo(&s)), None);
    }

    #[test]
    fn engine_config_never_carries_values_camilladsp_rejects() {
        let mut s = Settings {
            samplerate: 44100,
            auto_preamp: false,
            preamp: 6.0,
            ..Settings::default()
        };
        s.bands[2] = Band {
            on: true,
            freq: 23000.0,
            gain: 40.0,
            q: 0.0,
            ..Band::default()
        };
        s.bands[3] = Band {
            on: true,
            freq: 0.0,
            q: f64::INFINITY,
            ..Band::default()
        };
        let c = build_config(&s);
        assert_eq!(effective_preamp(&s), 0.0);
        let b3 = &c["filters"]["band3"]["parameters"];
        assert_eq!(
            (b3["freq"].as_f64(), b3["gain"].as_f64(), b3["q"].as_f64()),
            (Some(21950.0), Some(12.0), Some(0.1))
        );
        let b4 = &c["filters"]["band4"]["parameters"];
        assert_eq!(
            (b4["freq"].as_f64(), b4["q"].as_f64()),
            (Some(10.0), Some(20.0))
        );
        // the drawn curve and the auto preamp see the same clamped bands
        assert!(
            response(&s.bands, 44100.0, 50)
                .iter()
                .all(|p| p[1].is_finite())
        );
        assert!(auto_preamp(&s.bands, 44100.0).is_finite());
    }

    #[test]
    fn peaking_hits_its_gain_at_fc() {
        let b = Band {
            gain: 6.0,
            ..Band::default()
        };
        let c = coeffs(&b, 48000.0);
        assert!((mag_db(&c, 2.0 * PI * 1000.0 / 48000.0) - 6.0).abs() < 0.01);
    }

    #[test]
    fn auto_preamp_cancels_boost_only() {
        let cut = Band {
            gain: -5.0,
            ..Band::default()
        };
        assert_eq!(auto_preamp(std::slice::from_ref(&cut), 48000.0), 0.0);
        let boost = Band {
            gain: 4.0,
            freq: 100.0,
            q: 4.0,
            ..Band::default()
        };
        assert_eq!(auto_preamp(&[boost, cut], 48000.0), -4.0);
        let narrow = Band {
            gain: 6.0,
            freq: 1234.5,
            q: 20.0,
            ..Band::default()
        };
        assert_eq!(auto_preamp(&[narrow], 48000.0), -6.0);
        let shelf = Band {
            kind: Kind::Lowshelf,
            gain: 5.0,
            freq: 30.0,
            q: 0.707,
            ..Band::default()
        };
        assert_eq!(auto_preamp(&[shelf], 48000.0), -5.0);
    }

    #[test]
    fn config_flattens_disabled_bands_and_skips_gain_on_filters() {
        let s = Settings {
            bands: vec![
                Band {
                    kind: Kind::Highpass,
                    freq: 30.0,
                    q: 0.707,
                    ..Band::default()
                },
                Band {
                    on: false,
                    kind: Kind::Lowshelf,
                    gain: 3.0,
                    ..Band::default()
                },
            ],
            ..Settings::default()
        };
        let c = build_config(&s);
        assert!(c["filters"]["band1"]["parameters"].get("gain").is_none());
        assert_eq!(
            c["filters"]["band2"]["parameters"],
            json!({"type": "Peaking", "freq": 1000.0, "q": 1.0, "gain": 0.0})
        );
    }

    #[test]
    fn bypass_keeps_preamp_flattens_bands() {
        let s = Settings {
            bands: vec![Band {
                gain: 3.0,
                ..Band::default()
            }],
            bypass: true,
            ..Settings::default()
        };
        let c = build_config(&s);
        assert_eq!(effective_preamp(&s), -3.0);
        assert_eq!(c["filters"]["band1"]["parameters"]["gain"], json!(0.0));
    }

    /// camilladsp rebuilds its pipeline when a filter or step comes or goes, which clicks.
    #[test]
    fn edits_never_change_the_pipeline() {
        let mut s = Settings::default();
        let steps = |s: &Settings| {
            let c = build_config(s);
            // a changed preamp filter would jump instead of ramp
            (
                c["pipeline"].clone(),
                c["processors"].clone(),
                c["filters"]["preamp"].clone(),
            )
        };
        let all_off = steps(&s);
        assert_eq!(all_off.0[0]["names"].as_array().unwrap().len(), 1 + N_BANDS);
        assert_eq!(
            all_off.0[1],
            json!({"type": "Processor", "name": "limiter"})
        );
        s.bands[7].on = true;
        s.bands[7].gain = 8.0;
        assert_eq!(steps(&s), all_off);
        s.auto_preamp = false;
        assert_eq!(steps(&s), all_off);
        s.bypass = true;
        assert_eq!(steps(&s), all_off);
    }

    #[test]
    fn preamp_ramp_lasts_at_least_one_chunk() {
        for (chunksize, samplerate, ms) in [
            (128, 48000, 25.0),
            (1024, 48000, 25.0),
            (4096, 24000, 171.0),
            (2048, 16000, 128.0),
            (128, 0, 25.0),
        ] {
            assert_eq!(
                preamp_ramp_ms(chunksize, samplerate),
                ms,
                "{chunksize} at {samplerate}"
            );
        }
        let s = Settings {
            chunksize: 4096,
            samplerate: 24000,
            ..Settings::default()
        };
        assert_eq!(
            build_config(&s)["filters"]["preamp"]["parameters"]["ramp_time_ms"],
            171.0
        );
    }

    #[test]
    fn limiter_switch_only_drops_its_pipeline_step() {
        let mut s = Settings::default();
        let on = build_config(&s);
        s.limiter = false;
        let mut off = build_config(&s);
        assert_eq!(off["pipeline"].as_array().unwrap().len(), 1);
        off["pipeline"] = on["pipeline"].clone();
        assert_eq!(off, on);
    }

    #[test]
    fn only_the_exported_config_carries_the_preamp_value() {
        let s = Settings {
            auto_preamp: false,
            preamp: -4.5,
            ..Settings::default()
        };
        let live = build_config_with_io(&s, 512);
        let mut export = standalone_config(&s, 512);
        assert_eq!(live["pipeline"][0]["names"][0], "preamp");
        assert_eq!(
            live["filters"]["preamp"],
            json!({"type": "Volume", "parameters": {"fader": "Aux1", "ramp_time_ms": 25.0}})
        );
        assert_eq!(
            export["filters"]["preamp"],
            json!({"type": "Gain", "parameters": {"gain": -4.5}})
        );
        export["filters"]["preamp"] = live["filters"]["preamp"].clone();
        assert_eq!(export, live);
    }

    /// JSON has no infinity: it saves as null, and settings.json with a null number doesn't load again.
    #[test]
    fn import_drops_infinite_numbers() {
        let (b, pre) = parse_apo("Preamp: -inf dB\nFilter 1: ON PK Fc 100 Hz Gain 3 dB BW Oct 0");
        assert_eq!((b[0].q, pre), (0.707, None));
    }

    #[test]
    fn boost_exceeds_only_a_small_manual_preamp() {
        let mut s = Settings {
            auto_preamp: false,
            ..Settings::default()
        };
        s.bands[7] = Band {
            kind: Kind::Highshelf,
            freq: 4000.0,
            gain: 8.0,
            q: 0.7,
            on: true,
        };
        assert!(boost_exceeds_preamp(&s));
        s.preamp = -9.0;
        assert!(!boost_exceeds_preamp(&s));
        (s.preamp, s.auto_preamp) = (0.0, true);
        assert!(!boost_exceeds_preamp(&s));
        s.auto_preamp = false;
        s.bands[7].gain = -8.0;
        assert!(!boost_exceeds_preamp(&s));
    }

    #[test]
    fn config_captures_the_tap_with_rate_adjust_and_sinc_resampler() {
        let config = build_config(&Settings::default());
        let d = &config["devices"];
        assert_eq!(d["capture"]["device"], json!("CamillaTap Input"));
        assert_eq!(d["enable_rate_adjust"], json!(true));
        assert_eq!(
            d["resampler"],
            json!({"type": "AsyncSinc", "profile": "Fast"})
        );
        assert_eq!(config["title"], json!("camillatap"));
    }

    #[test]
    fn defaults_follow_the_output_and_exclude_calls() {
        let s = Settings::default();
        assert_eq!(s.chunksize, 128);
        assert!(s.follow_default_output && s.exclude_call_apps);
    }

    #[test]
    fn target_level_follows_chunksize_and_rate() {
        for (chunksize, samplerate, target) in [
            (16, 48000, 96),
            (64, 48000, 192),
            (128, 48000, 256),
            (256, 48000, 512),
            (1024, 48000, 2048),
            (64, 96000, 384),
            (128, 96000, 384),
            (256, 96000, 512),
            (1024, 96000, 2048),
        ] {
            let s = Settings {
                chunksize,
                samplerate,
                ..Settings::default()
            };
            let d = &build_config(&s)["devices"];
            assert_eq!(
                d["target_level"],
                json!(target),
                "{chunksize} at {samplerate}"
            );
        }
        assert_eq!(Settings::default().chunksize, 128);
    }

    #[test]
    fn target_level_covers_two_io_callbacks() {
        for (chunksize, io_frames, target) in [
            (64, 64, 192),
            (128, 128, 256),
            (128, 512, 768),
            (256, 256, 512),
            (1024, 512, 2048),
            (0, 512, 0),
        ] {
            assert_eq!(
                target_level_with_io(chunksize, 48000, io_frames),
                target,
                "{chunksize} with {io_frames}-frame IO"
            );
        }
        let s = Settings {
            chunksize: 128,
            ..Settings::default()
        };
        assert_eq!(
            build_config_with_io(&s, 512)["devices"]["target_level"],
            json!(768)
        );
    }

    #[test]
    fn old_settings_file_still_loads() {
        let s: Settings =
            serde_json::from_str(r#"{"capture":"BlackHole 2ch","volume":-12.0}"#).unwrap();
        assert!(s.presets.is_empty() && !s.bypass && !s.start_hidden);
        assert!(s.follow_default_output && s.exclude_call_apps);
    }

    #[test]
    fn settings_with_removed_volume_and_resampler_load_and_save() {
        let dir = std::env::temp_dir().join(format!("camillatap-legacy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        let mut s = Settings {
            preset: "Custom".into(),
            mute: true,
            ..Settings::default()
        };
        s.presets.insert(s.preset.clone(), s.to_preset());
        for resampler in [json!("AsyncSincBalanced"), Value::Null, json!({})] {
            let mut legacy = serde_json::to_value(&s).unwrap();
            legacy["volume"] = json!(-12.0);
            legacy["resampler"] = resampler;
            std::fs::write(&path, legacy.to_string()).unwrap();
            let (loaded, note, blocked) = load_settings(&path);
            assert!(note.is_empty() && !blocked, "{note}");
            assert!(path.exists());
            assert_eq!(
                (loaded.mute, &loaded.preset, &loaded.presets),
                (s.mute, &s.preset, &s.presets)
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unreadable_settings_are_moved_aside() {
        let dir = std::env::temp_dir().join(format!("camillatap-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        let broken = br#"{"presets": {"Genelec": {"bands": ["#;
        std::fs::write(&path, broken).unwrap();
        let (s, note, blocked) = load_settings(&path);
        assert!(
            s.presets.is_empty() && note.contains("settings.json.bad") && !blocked,
            "{note}"
        );
        assert!(!path.exists());
        assert_eq!(
            std::fs::read(dir.join("settings.json.bad")).unwrap(),
            broken
        );
        // a missing file is a first run: defaults, nothing to report
        assert_eq!(load_settings(&path).1, "");
        assert!(!load_settings(&path).2);
        // a second broken file keeps the first backup
        std::fs::write(&path, b"{").unwrap();
        let (_, note, _) = load_settings(&path);
        assert!(note.contains("settings.json.bad.1"), "{note}");
        assert_eq!(
            std::fs::read(dir.join("settings.json.bad")).unwrap(),
            broken
        );
        assert_eq!(
            std::fs::read(dir.join("settings.json.bad.1")).unwrap(),
            b"{"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn settings_that_cant_be_read_or_moved_block_saving() {
        let dir = std::env::temp_dir().join(format!("camillatap-blocked-{}", std::process::id()));
        let path = dir.join("settings.json");
        // a directory: read fails with something other than NotFound
        std::fs::create_dir_all(&path).unwrap();
        let (_, note, blocked) = load_settings(&path);
        assert!(blocked && note.contains("won't save"), "{note}");
        std::fs::remove_dir(&path).unwrap();
        // broken file in a read-only directory, so it can be read but not moved aside
        std::fs::write(&path, b"{").unwrap();
        let perms = |mode| std::os::unix::fs::PermissionsExt::from_mode(mode);
        std::fs::set_permissions(&dir, perms(0o555)).unwrap();
        let (_, note, blocked) = load_settings(&path);
        std::fs::set_permissions(&dir, perms(0o755)).unwrap();
        assert!(blocked && note.contains("move it aside"), "{note}");
        assert_eq!(std::fs::read(&path).unwrap(), b"{");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn settings_save_round_trips_without_temp_files() {
        let dir = std::env::temp_dir().join(format!("camillatap-save-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        std::fs::write(&path, b"old").unwrap();
        let mut s = Settings {
            start_hidden: true,
            preset: "Desk".into(),
            ..Settings::default()
        };
        s.presets.insert("Desk".into(), s.to_preset());
        save_settings(&path, &s).unwrap();
        let (loaded, note, blocked) = load_settings(&path);
        assert!(note.is_empty() && !blocked, "{note}");
        assert_eq!(
            (loaded.start_hidden, &loaded.presets),
            (s.start_hidden, &s.presets)
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        assert!(save_settings(&dir.join("missing/settings.json"), &s).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod engine_check {
    use super::*;

    /// Needs the app's camilladsp binary: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn camilladsp_accepts_generated_config() {
        let mut s = Settings {
            playback: "BOOM".into(),
            ..Settings::default()
        };
        s.bands = Kind::ALL
            .iter()
            .map(|&kind| Band {
                kind,
                gain: 2.0,
                freq: 500.0,
                ..Band::default()
            })
            .collect();
        let p = std::env::temp_dir().join("camillatap-check.yml");
        for chunksize in [1024, 256, 128, 64] {
            s.chunksize = chunksize;
            for io_frames in [chunksize, 512] {
                for config in [
                    build_config_with_io(&s, io_frames),
                    standalone_config(&s, io_frames),
                ] {
                    std::fs::write(&p, serde_json::to_string_pretty(&config).unwrap()).unwrap();
                    let out = std::process::Command::new(crate::engine::binary_path())
                        .arg("-c")
                        .arg(&p)
                        .output()
                        .expect("camilladsp in the app's data folder");
                    assert!(
                        out.status.success(),
                        "{chunksize} with {io_frames}-frame IO: {}",
                        String::from_utf8_lossy(&out.stderr)
                    );
                }
            }
        }
    }
}
