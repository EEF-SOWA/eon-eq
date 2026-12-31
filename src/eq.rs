use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::f64::consts::PI;
use std::fmt::Write;
use std::io::Write as _;
use std::path::Path;

/// The response curves' frequency axis.
pub const F_MIN: f64 = 20.0;
pub const F_MAX: f64 = 20000.0;

// what the editor offers and the engine is held to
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
    /// The band as the engine runs it, held to the editor's ranges: the filter math breaks on a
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
        // no upper limit: it depends on the sample rate, which can change later, so `sane` applies it
        b.freq = b.freq.max(FREQ_MIN);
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

/// Unknown keys are ignored, so settings files of other versions still load.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub playback: String,
    pub samplerate: u32,
    pub chunksize: u32,
    /// Minimum IO buffer while a DAW runs audio; 0 disables automatic switching.
    pub daw_buffer: u32,
    pub mute: bool,
    pub auto_preamp: bool,
    pub preamp: f64,
    /// A loaded file had more than 8 bands, so its original must be backed up before saving the fitted layout.
    #[serde(skip)]
    pub needs_lossy_backup: bool,
    pub bands: Vec<Band>,
    /// A/B compare: drop the bands but keep the preamp so the level stays matched.
    pub bypass: bool,
    pub autostart: bool,
    pub start_hidden: bool,
    /// Playback and sample rate track the macOS default output.
    pub follow_default_output: bool,
    /// FaceTime, Zoom and other call apps bypass the tap (and the EQ).
    pub exclude_call_apps: bool,
    /// The engine takes the sound from EON EQ.driver, when it's installed, instead of from a tap.
    pub low_latency: bool,
    /// Draw the live spectrum behind the response curve.
    pub analyzer: bool,
    pub presets: BTreeMap<String, Preset>,
    pub preset: String,
    /// Name of the window's colour skin.
    pub skin: String,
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
        self.preamp = self.preamp.clamp(PREAMP_MIN, 0.0);
        fit_bands(&mut self.bands);
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            playback: String::new(),
            samplerate: 48000,
            chunksize: 64,
            daw_buffer: 256,
            mute: false,
            auto_preamp: true,
            preamp: 0.0,
            needs_lossy_backup: false,
            bands: default_bands(),
            bypass: false,
            autostart: false,
            start_hidden: false,
            follow_default_output: true,
            exclude_call_apps: true,
            low_latency: true,
            analyzer: true,
            presets: BTreeMap::new(),
            preset: String::new(),
            skin: "Graphite".into(),
        }
    }
}

/// Whether fitting the loaded layout would drop bands the file holds.
fn drops_bands(s: &Settings) -> bool {
    s.bands.len() > N_BANDS || s.presets.values().any(|p| p.bands.len() > N_BANDS)
}

/// `settings.json.<suffix>`, then `.<suffix>.1`, `.2`, …: the first that doesn't replace an earlier backup.
fn free_backup_path(path: &Path, suffix: &str) -> std::path::PathBuf {
    (0..)
        .map(|i| match i {
            0 => path.with_extension(format!("json.{suffix}")),
            i => path.with_extension(format!("json.{suffix}.{i}")),
        })
        .find(|p| !p.exists())
        .unwrap()
}

/// Writes `bytes` to a fresh sibling backup next to `path` without overwriting an earlier one.
fn backup_settings(path: &Path, bytes: &[u8], suffix: &str) -> Result<std::path::PathBuf, String> {
    let backup = free_backup_path(path, suffix);
    std::fs::write(&backup, bytes)
        .map_err(|e| format!("couldn't write {}: {e}", backup.display()))?;
    Ok(backup)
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
    match serde_json::from_slice::<Settings>(&bytes) {
        Ok(mut s) => {
            s.preamp = s.preamp.clamp(PREAMP_MIN, 0.0);
            // the presets too, or the loaded one would show as modified
            for p in s.presets.values_mut() {
                p.preamp = p.preamp.clamp(PREAMP_MIN, 0.0);
            }
            s.needs_lossy_backup = drops_bands(&s);
            let note = if s.needs_lossy_backup {
                "settings.json had more than 8 bands; the original will be backed up before saving"
                    .into()
            } else {
                String::new()
            };
            (s, note, false)
        }
        Err(e) => {
            let bad = free_backup_path(path, "bad");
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

/// Writes a sibling temp file and renames it over `path`, so a crash or power loss mid-write can't leave half a file.
/// If the loaded file had more than 8 bands, its original is backed up here, just before the first overwrite.
pub fn save_settings(path: &Path, s: &mut Settings) -> Result<(), String> {
    let backup = if s.needs_lossy_backup {
        match std::fs::read(path) {
            Ok(bytes) => Some(
                backup_settings(path, &bytes, "before-8-bands")
                    .map_err(|e| format!("Couldn't back up settings.json before saving: {e}"))?,
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                return Err(format!("Couldn't back up settings.json before saving: {e}"));
            }
        }
    } else {
        None
    };
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let body = serde_json::to_vec_pretty(s).map_err(|e| e.to_string())?;
    std::fs::File::create(&tmp)
        .and_then(|mut file| {
            file.write_all(&body)?;
            // else the rename can reach the disk before the data
            file.sync_all()
        })
        .and_then(|()| std::fs::rename(&tmp, path))
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("Couldn't save settings.json: {e}")
        })?;
    if backup.is_some() {
        s.needs_lossy_backup = false;
    }
    Ok(())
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

fn response_power(cs: &[[f64; 5]], w: f64) -> f64 {
    if cs.is_empty() {
        return 1.0;
    }
    // Multiply numerator and denominator by z so every band shares one sin/cos pair.
    let (s, c) = w.sin_cos();
    cs.iter()
        .map(|&[b0, b1, b2, a1, a2]| {
            let nr = (b0 + b2) * c + b1;
            let ni = (b0 - b2) * s;
            let dr = (1.0 + a2) * c + a1;
            let di = (1.0 - a2) * s;
            (nr * nr + ni * ni) / (dr * dr + di * di)
        })
        .product()
}

fn mag_db(cs: &[[f64; 5]], w: f64) -> f64 {
    10.0 * response_power(cs, w).log10()
}

/// One band's gain in dB at frequency `f`.
pub fn band_db_at(b: &Band, fs: f64, f: f64) -> f64 {
    mag_db(&[coeffs(b, fs)], 2.0 * PI * f / fs)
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
            [f, mag_db(&cs, w)]
        })
        .collect()
}

/// Stationary frequencies of one biquad's |H(e^{jw})|^2, where its numerator/denominator ratio has its
/// extrema: the roots of d/dx (N(x)/D(x)) = 0 with x = cos(w), for x in (-1, 1).
fn stationary_frequencies(c: &[f64; 5], fs: f64) -> [Option<f64>; 2] {
    let [b0, b1, b2, a1, a2] = *c;
    // |b0 + b1 z^-1 + b2 z^-2|^2 = NA x^2 + NB x + NC, likewise for the denominator
    let na = 4.0 * b0 * b2;
    let nb = 2.0 * (b0 * b1 + b1 * b2);
    let nc = b0 * b0 + b1 * b1 + b2 * b2 - 2.0 * b0 * b2;
    let da = 4.0 * a2;
    let db = 2.0 * a1 * (1.0 + a2);
    let dc = 1.0 + a1 * a1 + a2 * a2 - 2.0 * a2;
    // (N' D - N D') / D^2 = (q2 x^2 + q1 x + q0) / D^2
    let q2 = na * db - da * nb;
    let q1 = 2.0 * (na * dc - da * nc);
    let q0 = nb * dc - db * nc;
    let mut out = [None; 2];
    let mut push = |x: f64| {
        if x > -1.0 && x < 1.0 {
            let f = x.acos() * fs / (2.0 * PI);
            if out[0].is_none() {
                out[0] = Some(f);
            } else if out[1].is_none() {
                out[1] = Some(f);
            }
        }
    };
    if q2.abs() > 1e-12 {
        let disc = q1 * q1 - 4.0 * q2 * q0;
        if disc >= 0.0 {
            let sq = disc.sqrt();
            let q = -0.5 * (q1 + q1.signum() * sq);
            if q != 0.0 {
                push(q / q2);
                push(q0 / q);
            } else {
                push(-q1 / (2.0 * q2));
            }
        }
    } else if q1.abs() > 1e-12 {
        push(-q0 / q1);
    }
    out
}

/// Preamp that cancels the largest boost of the curve, so the EQ never adds gain.
pub fn auto_preamp(bands: &[Band], fs: f64) -> f64 {
    let enabled: Vec<Band> = bands.iter().filter(|b| b.on).map(|b| b.sane(fs)).collect();
    let cs: Vec<_> = enabled.iter().map(|b| coeffs(b, fs)).collect();
    // dense log grid from ~DC to Nyquist plus each enabled band's clamped centre, a dense local
    // neighbourhood around it, and the analytical stationary frequencies of every band's response
    let grid = (0..2000).map(|i| (fs / 2.0f64).powf(i as f64 / 1999.0));
    let local = enabled.iter().flat_map(|b| {
        let fc = b.freq;
        (-20..=20).map(move |k| fc * (1.0 + k as f64 * 0.0005))
    });
    let stationary = cs
        .iter()
        .flat_map(|c| stationary_frequencies(c, fs).into_iter().flatten());
    let edge = (fs / 2.0 - 1.0).max(0.0);
    let peak_power = grid
        .chain(local)
        .chain(stationary)
        .map(|f| {
            let w = 2.0 * PI * f.clamp(0.0, edge) / fs;
            response_power(&cs, w)
        })
        .fold(1.0, f64::max);
    let peak = 10.0 * peak_power.log10();
    // 1e-6 absorbs float noise at an exact boost; + 0.0 turns -0.0 into 0.0 for display
    -(peak * 10.0 - 1e-6).ceil() / 10.0 + 0.0
}

pub fn effective_preamp(s: &Settings) -> f64 {
    effective_preamp_at(s, s.samplerate as f64)
}

/// `effective_preamp` for the sample rate the engine actually runs at.
pub fn effective_preamp_at(s: &Settings, fs: f64) -> f64 {
    if s.auto_preamp {
        auto_preamp(&s.bands, fs)
    } else {
        s.preamp.clamp(PREAMP_MIN, 0.0)
    }
}

/// The bands boost more than the preamp takes away, so peaks above 0 dBFS clip and distort.
#[cfg(test)]
pub fn boost_exceeds_preamp(s: &Settings) -> bool {
    boost_exceeds_preamp_at(s, s.samplerate as f64)
}

/// `boost_exceeds_preamp` for the sample rate the engine actually runs at.
pub fn boost_exceeds_preamp_at(s: &Settings, fs: f64) -> bool {
    effective_preamp_at(s, fs) > auto_preamp(&s.bands, fs)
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
        if t.contains(&"Oct") && val("Oct").is_none() {
            return None;
        }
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
/// Returns the bands and the sum of the preamp lines if present, not yet held to the editor's ranges.
pub fn parse_apo(text: &str) -> (Vec<Band>, Option<f64>) {
    let mut bands = Vec::new();
    let mut preamp: Option<f64> = None;
    for line in text.lines() {
        let t: Vec<&str> = line.split_whitespace().collect();
        if t.first().is_some_and(|w| w.eq_ignore_ascii_case("preamp:")) {
            if let Some(v) = t
                .get(1)
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|v| v.is_finite())
            {
                // huge values can add up to inf, which would be saved as null
                preamp = Some((preamp.unwrap_or(0.0) + v).clamp(f64::MIN, f64::MAX));
            }
            continue;
        }
        if let Some(band) = apo_state(&t).and_then(|pos| apo_filter(&t, pos)) {
            bands.push(band);
        }
    }
    (bands, preamp)
}

/// What `parse_apo` loses from `text`, as a sentence for the import window; None if the sound is unaffected.
#[cfg(test)]
pub fn apo_warning(text: &str) -> Option<String> {
    let (bands, preamp) = parse_apo(text);
    apo_warning_parsed(text, &bands, preamp)
}

/// `apo_warning` for a caller that already parsed `text` once.
pub fn apo_warning_parsed(text: &str, bands: &[Band], preamp: Option<f64>) -> Option<String> {
    let mut skipped = 0;
    let mut per_channel = false;
    let mut per_device = false;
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
                "device" => per_device |= !args.trim().eq_ignore_ascii_case("all"),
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
    let devices = per_device
        .then(|| "Device-specific filters are merged and will apply to every device.".to_string());
    let limited = preamp.is_some_and(|p| !(PREAMP_MIN..=0.0).contains(&p))
        || bands.iter().filter(|b| b.on).any(|b| {
            b.freq < FREQ_MIN
                || b.kind.has_gain() && !(GAIN_MIN..=GAIN_MAX).contains(&b.gain)
                || !(Q_MIN..=Q_MAX).contains(&b.q)
        });
    let limits = limited.then(|| {
        format!(
            "Values are limited to preamp {PREAMP_MIN} to 0 dB, frequency {FREQ_MIN} Hz or higher, \
             gain {GAIN_MIN} to +{GAIN_MAX} dB, Q {Q_MIN} to {Q_MAX}."
        )
    });
    let all: Vec<String> = lost.into_iter().chain(devices).chain(limits).collect();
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
            freq: 5.0,
            gain: 20.0,
            q: 50.0,
            ..on.clone()
        }];
        fit_bands(&mut wild);
        assert_eq!(
            (wild[0].freq, wild[0].gain, wild[0].q),
            (FREQ_MIN, GAIN_MAX, Q_MAX)
        );
        // fine at 96 kHz, so it must survive
        let mut high = vec![Band {
            freq: 30000.0,
            ..on
        }];
        fit_bands(&mut high);
        assert_eq!(high[0].freq, 30000.0);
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
            "Filter 1: ON PK Fc 100 Hz Gain -3 dB BW Oct 1,5",
            "Preamp: -6,5 dB",
            "Preamp: -6 dB\nPreamp: x dB",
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
        let device = "Device-specific filters are merged and will apply to every device.";
        for text in [
            "Device: Headphones\nPreamp: -3 dB",
            "Device: Headphones\nDevice: all",
            "Device: all Headphones",
            "Device:",
        ] {
            warns(text, device);
        }
        warns(
            &format!("Device: Headphones\n{l}{r}Filter 3: ON BP Fc 50 Hz"),
            &format!(
                "1 unsupported line was skipped, and per-channel filters will apply to both channels. {device}"
            ),
        );
        let limits = "Values are limited to preamp -30 to 0 dB, frequency 10 Hz or higher, gain -24 to +12 dB, Q 0.1 to 20.";
        for line in [
            "Preamp: -36 dB",
            "Preamp: 3 dB",
            "Preamp: -20 dB\nPreamp: -20 dB",
            "Filter 1: ON PK Fc 5 Hz Gain 1 dB Q 1",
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
            "Device: ALL \nPreamp: -3 dB",
            "# Device: Headphones",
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
    fn the_engine_never_runs_values_out_of_range() {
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
        assert_eq!(effective_preamp(&s), 0.0);
        let b3 = s.bands[2].sane(44100.0);
        assert_eq!((b3.freq, b3.gain, b3.q), (21950.0, 12.0, 0.1));
        let b4 = s.bands[3].sane(44100.0);
        assert_eq!((b4.freq, b4.q), (10.0, 20.0));
        let p = crate::dsp::Params::new(&s.bands, 0.0, false, 44100.0);
        assert!(p.coeffs.iter().flatten().all(|c| c.is_finite()));
        // the drawn curve and the auto preamp see the same clamped bands
        assert!(
            response(&s.bands, 44100.0, 50)
                .iter()
                .all(|p| p[1].is_finite())
        );
        assert!(auto_preamp(&s.bands, 44100.0).is_finite());
    }

    #[test]
    fn coeffs_match_the_rbj_cookbook() {
        use Kind::*;
        #[rustfmt::skip]
        let cases = [
            (Peaking, 1000.0, 6.0, 2.0, 48000.0, [1.02247276822, -1.938116580557, 0.932367743911, -1.938116580557, 0.954840512131]),
            (Lowshelf, 100.0, 4.0, 0.7, 44100.0, [1.002350687642, -1.981816699121, 0.979719266746, -1.981863430119, 0.98202322339]),
            (Highshelf, 10000.0, -5.0, 0.7, 48000.0, [0.717635558924, -0.101063539597, 0.122149011877, -0.467184895745, 0.205905926948]),
            (Lowpass, 15000.0, 0.0, 0.71, 44100.0, [0.481895850248, 0.963791700495, 0.481895850248, 0.67309416419, 0.2544892368]),
            (Highpass, 30.0, 0.0, 0.71, 96000.0, [0.998618204482, -1.997236408964, 0.998618204482, -1.997234483969, 0.997238333959]),
        ];
        for (kind, freq, gain, q, fs, want) in cases {
            let band = Band {
                on: true,
                kind,
                freq,
                gain,
                q,
            };
            for (got, want) in coeffs(&band, fs).into_iter().zip(want) {
                assert!((got - want).abs() < 1e-9, "{kind:?}: {got} != {want}");
            }
        }
    }

    #[test]
    fn peaking_hits_its_gain_at_fc() {
        let b = Band {
            gain: 6.0,
            ..Band::default()
        };
        assert!((band_db_at(&b, 48000.0, b.freq) - 6.0).abs() < 0.01);
    }

    #[test]
    fn auto_preamp_cancels_boost_only() {
        assert_eq!(auto_preamp(&default_bands(), 48000.0), 0.0);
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
        assert_eq!(auto_preamp(&vec![narrow.clone(); N_BANDS], 48000.0), -48.0);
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
    fn bypass_keeps_preamp() {
        let s = Settings {
            bands: vec![Band {
                gain: 3.0,
                ..Band::default()
            }],
            bypass: true,
            ..Settings::default()
        };
        assert_eq!(effective_preamp(&s), -3.0);
    }

    /// JSON has no infinity: it saves as null, and settings.json with a null number doesn't load again.
    #[test]
    fn import_drops_infinite_numbers() {
        let (b, pre) = parse_apo("Preamp: -inf dB\nFilter 1: ON PK Fc 100 Hz Gain 3 dB BW Oct 0");
        assert_eq!((b[0].q, pre), (0.707, None));
    }

    #[test]
    fn import_rejects_an_unreadable_bandwidth() {
        for bw in ["BW Oct 1,5", "BW Oct", "BW Oct inf"] {
            let (b, _) = parse_apo(&format!("Filter 1: ON PK Fc 100 Hz Gain 3 dB {bw}"));
            assert!(b.is_empty(), "{bw}");
        }
    }

    #[test]
    fn import_sums_preamp_lines() {
        assert_eq!(parse_apo("Preamp: -6 dB\nPreamp: -2.5 dB").1, Some(-8.5));
        assert_eq!(parse_apo("Preamp: -6 dB\nPreamp: x dB").1, Some(-6.0));
        assert_eq!(parse_apo("Preamp: x dB").1, None);
        for (v, want) in [("-1e308", f64::MIN), ("1e308", f64::MAX)] {
            let text = format!("Preamp: {v} dB\nPreamp: {v} dB");
            assert_eq!(parse_apo(&text).1, Some(want));
            assert!(apo_warning(&text).is_some_and(|w| w.starts_with("Values are limited")));
        }
    }

    #[test]
    fn loaded_preamps_are_held_to_the_range() {
        let dir = std::env::temp_dir().join(format!("eoneq-preamp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        for (raw, want) in [(-50.0, PREAMP_MIN), (6.0, 0.0), (-7.0, -7.0)] {
            let mut s = Settings {
                auto_preamp: false,
                preamp: raw,
                preset: "Desk".into(),
                ..Settings::default()
            };
            let p = s.to_preset();
            s.presets.insert("Desk".into(), p.clone());
            s.presets.insert("Inactive".into(), p.clone());
            save_settings(&path, &mut s).unwrap();
            let (mut loaded, ..) = load_settings(&path);
            assert_eq!(loaded.preamp, want);
            assert_eq!(loaded.presets["Inactive"].preamp, want);
            assert!(!loaded.preset_modified());
            // loading the preset again changes nothing, so it adds no undo step
            let (before, desk) = (loaded.to_preset(), loaded.presets["Desk"].clone());
            loaded.load_preset(&desk);
            assert!(before.matches(&loaded) && !loaded.preset_modified());
            s.load_preset(&p);
            assert_eq!(s.preamp, want);
        }
        std::fs::remove_dir_all(&dir).unwrap();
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
    fn defaults_follow_the_output_and_exclude_calls() {
        let s = Settings::default();
        assert_eq!(s.chunksize, 64);
        assert_eq!(s.daw_buffer, 256);
        assert!(s.follow_default_output && s.exclude_call_apps);
    }

    #[test]
    fn old_settings_file_still_loads() {
        let s: Settings =
            serde_json::from_str(r#"{"capture":"BlackHole 2ch","volume":-12.0}"#).unwrap();
        assert!(s.presets.is_empty() && !s.bypass && !s.start_hidden);
        assert_eq!(s.daw_buffer, 256);
        assert!(s.follow_default_output && s.exclude_call_apps);
    }

    #[test]
    fn settings_with_removed_volume_and_resampler_load_and_save() {
        use serde_json::{Value, json};
        let dir = std::env::temp_dir().join(format!("eoneq-legacy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        let mut s = Settings {
            preset: "Custom".into(),
            mute: true,
            ..Settings::default()
        };
        s.presets.insert(s.preset.clone(), s.to_preset());
        s.bands[2].on = true;
        for resampler in [json!("AsyncSincBalanced"), Value::Null, json!({})] {
            let mut legacy = serde_json::to_value(&s).unwrap();
            legacy["volume"] = json!(-12.0);
            legacy["resampler"] = resampler;
            legacy["native_engine"] = json!(false);
            std::fs::write(&path, legacy.to_string()).unwrap();
            let (loaded, note, blocked) = load_settings(&path);
            assert!(note.is_empty() && !blocked, "{note}");
            assert!(path.exists());
            assert_eq!(
                (loaded.mute, &loaded.preset, &loaded.presets, &loaded.bands),
                (s.mute, &s.preset, &s.presets, &s.bands)
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unreadable_settings_are_moved_aside() {
        let dir = std::env::temp_dir().join(format!("eoneq-settings-{}", std::process::id()));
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
        let dir = std::env::temp_dir().join(format!("eoneq-blocked-{}", std::process::id()));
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
        let dir = std::env::temp_dir().join(format!("eoneq-save-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        std::fs::write(&path, b"old").unwrap();
        let mut s = Settings {
            start_hidden: true,
            preset: "Desk".into(),
            ..Settings::default()
        };
        s.presets.insert("Desk".into(), s.to_preset());
        save_settings(&path, &mut s).unwrap();
        let (loaded, note, blocked) = load_settings(&path);
        assert!(note.is_empty() && !blocked, "{note}");
        assert_eq!(
            (loaded.start_hidden, &loaded.presets),
            (s.start_hidden, &s.presets)
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        assert!(save_settings(&dir.join("missing/settings.json"), &mut s).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn auto_preamp_cancels_clamped_near_nyquist_bands() {
        let mk = |freq| Band {
            on: true,
            kind: Kind::Peaking,
            freq,
            gain: 12.0,
            q: 20.0,
        };
        // both clamp to 21950 Hz at 44.1 kHz, so their peaks add up to ~24 dB there
        let bands = [mk(22100.0), mk(23000.0)];
        let p = auto_preamp(&bands, 44100.0);
        assert!((p + 24.0).abs() <= 0.1, "{p}");
        assert!(p <= -23.9, "{p}");
    }

    #[test]
    fn loading_more_than_eight_bands_backs_up_the_original() {
        let dir = std::env::temp_dir().join(format!("eoneq-bands-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        let mut s = Settings {
            preset: "Big".into(),
            ..Settings::default()
        };
        s.bands = vec![
            Band {
                on: true,
                gain: 1.0,
                ..Band::default()
            };
            9
        ];
        s.presets.insert("Big".into(), s.to_preset());
        let original = serde_json::to_vec_pretty(&s).unwrap();
        std::fs::write(&path, &original).unwrap();
        let backup = dir.join("settings.json.before-8-bands");
        // loading twice without saving only records the flag, no backup files yet
        let (mut loaded, note, blocked) = load_settings(&path);
        assert!(!blocked && note.contains("more than 8 bands"), "{note}");
        assert!(loaded.needs_lossy_backup);
        assert_eq!(loaded.bands.len(), 9);
        assert_eq!(loaded.presets["Big"].bands.len(), 9);
        let (again, _, _) = load_settings(&path);
        assert!(again.needs_lossy_backup);
        assert!(!backup.exists());
        fit_bands(&mut loaded.bands);
        loaded
            .presets
            .values_mut()
            .for_each(|p| fit_bands(&mut p.bands));
        save_settings(&path, &mut loaded).unwrap();
        assert_eq!(std::fs::read(&backup).unwrap(), original);
        assert!(!loaded.needs_lossy_backup);
        // one backup before the first overwrite, and none on later saves
        save_settings(&path, &mut loaded).unwrap();
        assert!(!dir.join("settings.json.before-8-bands.1").exists());
        let (_, note, blocked) = load_settings(&path);
        assert!(note.is_empty() && !blocked, "{note}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn auto_preamp_catches_high_q_shelf_resonances() {
        let mk = |kind| Band {
            on: true,
            kind,
            freq: 30000.0,
            gain: 12.0,
            q: 20.0,
        };
        for (kind, fs) in [
            (Kind::Highshelf, 48000.0),
            (Kind::Highshelf, 44100.0),
            (Kind::Lowshelf, 48000.0),
        ] {
            let bands = [mk(kind)];
            let p = auto_preamp(&bands, fs);
            let cs = [coeffs(&bands[0], fs)];
            let hi = fs / 2.0 - 1.0;
            // the resonance just below Nyquist is only a few Hz wide, which a log sweep steps over
            let peak = (0..(hi * 10.0) as usize)
                .map(|i| mag_db(&cs, 2.0 * PI * (i as f64 / 10.0) / fs))
                .fold(0.0, f64::max);
            assert!(
                (peak + p).abs() <= 0.2,
                "{kind:?} at {fs}: peak {peak}, preamp {p}"
            );
        }
    }
}
