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
    /// Q <= 0 or a frequency at or past Nyquist (an old 48 kHz band after a switch to a 44.1 kHz output, a REW import).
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

/// Forces any band list (old settings, presets, imports) into the 8 slots; unused slots stay default and off.
pub fn fit_bands(bands: &mut Vec<Band>) {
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
    pub bands: Vec<Band>,
    /// A/B compare: drop the bands but keep the preamp so the level stays matched.
    pub bypass: bool,
    pub autostart: bool,
    pub start_hidden: bool,
    /// Playback and sample rate track the macOS default output.
    pub follow_default_output: bool,
    /// FaceTime, Zoom and other call apps bypass the tap (and the EQ).
    pub exclude_call_apps: bool,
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
            bands: default_bands(),
            bypass: false,
            autostart: false,
            start_hidden: false,
            follow_default_output: true,
            exclude_call_apps: true,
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
fn coeffs(b: &Band, fs: f64) -> [f64; 5] {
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

/// The bands boost more than the preamp takes away, so loud passages would clip without the peak limiter.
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

/// Fixed rate-adjust interval for small chunks, where the buffer is shallowest.
pub fn adjust_interval(chunksize: u32) -> Option<u32> {
    (chunksize > 0 && chunksize <= 256).then_some(3)
}

/// Full CamillaDSP v5 config: the process tap aggregate in, the DAC out, preamp + biquads on both channels.
/// Tests only; the app passes the devices' probed IO buffer to `build_config_with_io`.
#[cfg(test)]
pub fn build_config(s: &Settings) -> Value {
    build_config_with_io(s, s.chunksize)
}

/// `build_config` with `target_level` sized for the CoreAudio IO buffer the engine will get.
pub fn build_config_with_io(s: &Settings, io_frames: u32) -> Value {
    let mut filters = serde_json::Map::new();
    let mut names = vec![json!("preamp")];
    filters.insert(
        "preamp".into(),
        json!({"type": "Gain", "parameters": {"gain": effective_preamp(s)}}),
    );
    for (i, b) in s
        .bands
        .iter()
        .enumerate()
        .filter(|(_, b)| b.on && !s.bypass)
        .map(|(i, b)| (i, b.sane(s.samplerate as f64)))
    {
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
        "pipeline": [{"type": "Filter", "channels": [0, 1], "names": names}],
    });
    if !s.bypass && boost_exceeds_preamp(s) {
        // one per channel: a single compressor sums the channels it monitors, which squashes mono by 6 dB;
        // each turns both channels down together, so the stereo image stays put
        for (ch, name) in ["limit_left", "limit_right"].into_iter().enumerate() {
            config["processors"][name] = json!({"type": "Compressor", "parameters": {
                "channels": 2, "monitor_channels": [ch],
                "attack": 0.001, "attack_unit": "s", "release": 0.15, "release_unit": "s", "threshold": -2.0, "factor": 20.0,
            }});
            if let Some(steps) = config["pipeline"].as_array_mut() {
                steps.push(json!({"type": "Processor", "name": name}));
            }
        }
    }
    // the default target is one chunk, which underran 16-18/min on sustained CoreAudio at chunksize 64
    if s.chunksize > 0 {
        config["devices"]["target_level"] =
            json!(target_level_with_io(s.chunksize, s.samplerate, io_frames));
        if let Some(interval) = adjust_interval(s.chunksize) {
            config["devices"]["adjust_interval_s"] = json!(interval);
        }
    }
    config
}

/// The EQ as Equalizer APO text, which `parse_rew` reads back.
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

/// Parses REW "Export filter settings as text" / Equalizer APO lines.
/// Returns the bands and the preamp line if present.
pub fn parse_rew(text: &str) -> (Vec<Band>, Option<f64>) {
    let mut bands = Vec::new();
    let mut preamp = None;
    for line in text.lines() {
        let t: Vec<&str> = line.split_whitespace().collect();
        if t.first().is_some_and(|w| w.eq_ignore_ascii_case("preamp:")) {
            preamp = t.get(1).and_then(|v| v.parse().ok());
            continue;
        }
        let Some(pos) = t.iter().position(|w| *w == "ON" || *w == "OFF") else {
            continue;
        };
        if !t[0].starts_with("Filter") {
            continue;
        }
        // shortcut: every shelf variant imports as Q 0.707 (REW LS/HS are fixed-slope, LSC/HSC conventions differ);
        // approximate, map slope/corner exactly if shelf imports sound off.
        let kind = match t.get(pos + 1).copied().unwrap_or("") {
            "PK" | "PEQ" | "Modal" => Kind::Peaking,
            "LS" | "LSC" | "LSQ" => Kind::Lowshelf,
            "HS" | "HSC" | "HSQ" => Kind::Highshelf,
            "LP" | "LPQ" => Kind::Lowpass,
            "HP" | "HPQ" => Kind::Highpass,
            _ => continue,
        };
        let val = |key: &str| {
            t.iter()
                .position(|w| *w == key)
                .and_then(|i| t.get(i + 1))
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|v| v.is_finite())
        };
        let Some(freq) = val("Fc") else { continue };
        // "BW Oct N" → Q = sqrt(2^N) / (2^N - 1)
        let q = val("Q").or_else(|| val("Oct").map(|n| 2f64.powf(n).sqrt() / (2f64.powf(n) - 1.0)));
        bands.push(Band {
            on: t[pos] == "ON",
            kind,
            freq,
            gain: val("Gain").unwrap_or(0.0),
            q: q.unwrap_or(0.707),
        });
    }
    (bands, preamp)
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
        assert_eq!(long, vec![mine; N_BANDS]);
    }

    #[test]
    fn parses_rew_and_apo_lines() {
        let txt = "Filter Settings file\n\nEqualiser: Generic\nFilter  1: ON  PK       Fc   63.0 Hz  Gain  -3.50 dB  Q  4.000\n\
                   Filter  2: OFF LS       Fc   105 Hz  Gain   2.0 dB\nFilter  3: ON  None\n\
                   Preamp: -6.2 dB\nFilter 4: ON HPQ Fc 25 Hz Q 0.5\nFilter 6: ON PEQ Fc 100 Hz Gain 1.0 dB BW Oct 1.0\nFilter 5: ON PK Fc x Hz Gain 1 dB Q 1";
        let (b, pre) = parse_rew(txt);
        assert_eq!(pre, Some(-6.2));
        assert_eq!(b.len(), 4);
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
                q: 0.707
            }
        );
        assert_eq!(b[2].kind, Kind::Highpass);
        assert_eq!(b[2].q, 0.5);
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
        let (bands, preamp) = parse_rew(&text);
        assert_eq!(bands, s.bands);
        assert_eq!(preamp, Some(effective_preamp(&s)));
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
        assert_eq!(c["filters"]["preamp"]["parameters"]["gain"], 0.0);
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
    fn config_skips_disabled_bands_and_gain_on_filters() {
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
                    ..Band::default()
                },
            ],
            ..Settings::default()
        };
        let c = build_config(&s);
        assert_eq!(c["pipeline"][0]["names"], json!(["preamp", "band1"]));
        assert!(c["filters"]["band1"]["parameters"].get("gain").is_none());
        assert!(c["filters"].get("band2").is_none());
    }

    #[test]
    fn bypass_keeps_preamp_drops_bands() {
        let mut s = Settings {
            bands: vec![Band {
                gain: 3.0,
                ..Band::default()
            }],
            bypass: true,
            ..Settings::default()
        };
        let c = build_config(&s);
        assert_eq!(c["pipeline"][0]["names"], json!(["preamp"]));
        assert_eq!(c["filters"]["preamp"]["parameters"]["gain"], json!(-3.0));
        s.bypass = false;
        assert_eq!(
            build_config(&s)["pipeline"][0]["names"],
            json!(["preamp", "band1"])
        );
    }

    #[test]
    fn peak_limiter_runs_only_when_the_bands_outgrow_the_preamp() {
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
        let c = build_config(&s);
        assert_eq!(
            c["pipeline"].as_array().unwrap()[1..],
            [
                json!({"type": "Processor", "name": "limit_left"}),
                json!({"type": "Processor", "name": "limit_right"}),
            ]
        );
        for (name, ch) in [("limit_left", 0), ("limit_right", 1)] {
            assert_eq!(
                c["processors"][name]["parameters"]["monitor_channels"],
                json!([ch])
            );
        }
        let limited = |s: &Settings| build_config(s).get("processors").is_some();
        // bypass, enough manual preamp, auto preamp and a cut-only EQ all stay untouched
        s.bypass = true;
        assert!(!limited(&s));
        s.bypass = false;
        s.preamp = -9.0;
        assert!(!limited(&s));
        (s.preamp, s.auto_preamp) = (0.0, true);
        assert!(!limited(&s));
        s.auto_preamp = false;
        s.bands[7].gain = -8.0;
        assert!(!limited(&s));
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
    fn low_chunksize_tunes_rate_adjust() {
        for (chunksize, samplerate, target, adjust) in [
            (16, 48000, 96, Some(3)),
            (64, 48000, 192, Some(3)),
            (128, 48000, 256, Some(3)),
            (256, 48000, 512, Some(3)),
            (1024, 48000, 2048, None),
            (64, 96000, 384, Some(3)),
            (128, 96000, 384, Some(3)),
            (256, 96000, 512, Some(3)),
            (1024, 96000, 2048, None),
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
            assert_eq!(
                d.get("adjust_interval_s"),
                adjust.as_ref().map(|a| json!(a)).as_ref(),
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
        // the +2 dB bands with no preamp also put the peak limiter in the config
        s.auto_preamp = false;
        assert!(boost_exceeds_preamp(&s));
        let p = std::env::temp_dir().join("camillatap-check.yml");
        for chunksize in [1024, 256, 128, 64] {
            s.chunksize = chunksize;
            for io_frames in [chunksize, 512] {
                let config = build_config_with_io(&s, io_frames);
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
