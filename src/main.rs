mod audio;
mod driver;
mod dsp;
mod engine;
#[cfg(test)]
mod engine_check;
mod eq;
mod help;
mod native;
mod native_run;
mod spectrum;
mod tap;
mod tray;
mod usage;

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontFamily, FontId, Frame, Margin, Pos2, Rect, RichText,
    Sense, Shape, Stroke, TextStyle, Vec2, pos2,
};
use engine::{Cmd, Engine, Status};
use eq::{Band, F_MAX, F_MIN, Kind, Preset, Settings};
use std::fs::{File, TryLockError};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

// Cool slate surfaces; amber is the only accent, band hues share one lightness.
const BG: Color32 = Color32::from_rgb(0x15, 0x16, 0x1a);
const RAISED: Color32 = Color32::from_rgb(0x1f, 0x21, 0x27);
const WELL: Color32 = Color32::from_rgb(0x0e, 0x0f, 0x12);
const LINE: Color32 = Color32::from_rgb(0x2d, 0x30, 0x38);
const INK: Color32 = Color32::from_rgb(0xec, 0xee, 0xf2);
const INK_DIM: Color32 = Color32::from_rgb(0x9a, 0x9f, 0xac);
const OFF: Color32 = Color32::from_rgb(0x5a, 0x5f, 0x6b);
const ACCENT: Color32 = Color32::from_rgb(0xf0, 0xa4, 0x3a);
const ACCENT_DIM: Color32 = Color32::from_rgb(0x4d, 0x38, 0x1b);
const OK: Color32 = Color32::from_rgb(0x7f, 0xc4, 0x8c);
const WARN: Color32 = Color32::from_rgb(0xe8, 0xc1, 0x4a);
const ERR: Color32 = Color32::from_rgb(0xe5, 0x60, 0x4d);
const ERR_DIM: Color32 = Color32::from_rgb(0x4a, 0x22, 0x1c);
const PALETTE: [Color32; 8] = [
    Color32::from_rgb(0xe8, 0x80, 0x6f),
    Color32::from_rgb(0xde, 0xa5, 0x5a),
    Color32::from_rgb(0xb9, 0xbf, 0x5e),
    Color32::from_rgb(0x73, 0xc4, 0x8f),
    Color32::from_rgb(0x56, 0xc1, 0xc2),
    Color32::from_rgb(0x6f, 0xb0, 0xea),
    Color32::from_rgb(0xa5, 0x9c, 0xf0),
    Color32::from_rgb(0xd4, 0x8f, 0xd6),
];
/// The graphs show ±15 dB.
const DB_RANGE: f64 = 15.0;
const GRAB_PX: f32 = 14.0;
const BAND_NUMBERS: [&str; eq::N_BANDS] = ["1", "2", "3", "4", "5", "6", "7", "8"];

const METER_HEAD: f32 = 18.0;
const METER_FOOT: f32 = 30.0;
const HOLD_S: f32 = 2.0;
const DECAY_DB_S: f32 = 15.0;
// meter bars fall 20 dB in 0.3 s (exponential in amplitude): fast enough to follow music, slow enough to stay smooth
const RELEASE_DB_S: f32 = 20.0 / 0.3;
// matches the engine's ~30 Hz level polling while animating; user input still repaints at display refresh rate
const ANIMATE_FRAME: Duration = Duration::from_millis(33);
/// The dBFS numbers change at 10 Hz: readable, and their text isn't laid out anew every frame.
const READOUT_EVERY: Duration = Duration::from_millis(100);
/// The meter scale's dB marks and labels.
const METER_SCALE: [(f32, &str); 8] = [
    (0.0, "0"),
    (-3.0, "3"),
    (-6.0, "6"),
    (-12.0, "12"),
    (-24.0, "24"),
    (-36.0, "36"),
    (-48.0, "48"),
    (-60.0, "60"),
];
// OUT colours: amber above -6 dBFS, red above -2 dBFS
const ZONES: [(f32, f32, Color32); 3] = [(-60.0, -6.0, OK), (-6.0, -2.0, WARN), (-2.0, 0.0, ERR)];

const POP_W: f32 = 330.0;
/// Full editor size on first open and when it replaces the popover, also its minimum.
const FULL_SIZE: [f32; 2] = [860.0, 560.0];
/// Taller content scrolls between the status row and the footer, so the footer stays on even small screens.
const POP_MAX_H: f32 = 560.0;

/// `POP_MAX_H` screen points in egui points, so a zoomed-in popover still fits the screen.
fn pop_max_h(zoom: f32) -> f32 {
    (POP_MAX_H / zoom.max(0.1)).max(200.0)
}

/// The Buffer (chunksize) choices.
const CHUNKSIZES: [u32; 7] = [64, 128, 256, 512, 1024, 2048, 4096];

/// Warns when one CoreAudio IO pull exceeds the largest ringbuffer target CamillaDSP allows.
fn io_buffer_warning(chunksize: u32, samplerate: u32, io_frames: u32) -> Option<String> {
    let target = eq::target_level_with_io(chunksize, samplerate, io_frames);
    (chunksize > 0 && target < io_frames).then(|| {
        let fix = CHUNKSIZES
            .iter()
            .find(|&&c| eq::target_level_with_io(c, samplerate, io_frames) >= io_frames)
            .map_or("raise Buffer".to_string(), |c| format!("raise Buffer to {c}+"));
        format!(
            "IO buffer is {io_frames} frames (> max target {target} at chunksize {chunksize}) — {fix} to prevent underruns"
        )
    })
}
/// macOS activation can briefly unfocus a freshly shown popover; focus loss within this doesn't dismiss it.
const POPOVER_GRACE: Duration = Duration::from_millis(250);

/// How often an IO buffer read that missed a device is retried, so a device plugged in later is picked up.
const IO_RETRY: Duration = Duration::from_secs(5);

/// Whether to read the device IO buffers again: the device pair or chunksize changed, or a device was
/// missing at the last read and `IO_RETRY` has passed since.
fn io_probe_due(same_key: bool, missed_since: Option<Duration>) -> bool {
    !same_key || missed_since.is_some_and(|d| d >= IO_RETRY)
}

/// How often a missing Audio Capture permission is read again.
const TCC_EVERY: Duration = Duration::from_secs(2);

/// New (playback, samplerate) when following the macOS default output: a switch to another real device takes
/// its rate too; on the same device only a real OS rate change (vs `last_default_rate`) moves the rate, so a
/// manual Sample rate pick sticks. A virtual default (loopback, our tap) is ignored. None when nothing changes,
/// unless a rate change `stopped` the engine and the rate is back already, e.g. a DAW opening a project.
fn follow_output_update(
    follow: bool,
    default_out: Option<&str>,
    default_rate: Option<u32>,
    last_default_rate: Option<u32>,
    current_pb: &str,
    current_rate: u32,
    stopped: bool,
) -> Option<(Option<String>, Option<u32>)> {
    let dev = default_out.filter(|d| follow && !is_virtual(d))?;
    let pb = (dev != current_pb).then(|| dev.to_string());
    let rate = default_rate
        .filter(|&r| r != current_rate && (pb.is_some() || default_rate != last_default_rate));
    let back = stopped && default_rate == Some(current_rate);
    (pb.is_some() || rate.is_some() || back).then_some((pb, rate))
}

/// First-run output: the macOS default output when it's a real listed device, else the first real one.
fn initial_playback(default_out: Option<&str>, devices: &[String]) -> Option<String> {
    default_out
        .filter(|d| !is_virtual(d) && devices.iter().any(|x| x == d))
        .map(String::from)
        .or_else(|| devices.iter().find(|d| !is_virtual(d)).cloned())
}

/// One window, two looks: the compact menu bar popover or the full editor.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ViewMode {
    Popover,
    Full,
}

fn band_color(i: usize) -> Color32 {
    PALETTE[i % PALETTE.len()]
}

/// Condensed semibold, for the wordmark, captions and primary buttons.
fn strong(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("strong".into()))
}

fn mono(size: f32) -> FontId {
    FontId::new(size, FontFamily::Monospace)
}

fn cap(text: &str) -> RichText {
    RichText::new(text)
        .font(strong(11.5))
        .color(INK_DIM)
        .extra_letter_spacing(0.8)
}

/// Label of the main Start, Stop, EQ and Mute buttons.
fn big(text: &str, color: Color32) -> RichText {
    RichText::new(text).font(strong(14.5)).color(color)
}

const USAGE_TIP: &str = "CPU and memory in use on the whole Mac, and the load of camilladsp's real-time DSP \
                         thread.";
const ANALYZER_TIP: &str = "Live spectrum behind the curve: the filled area is the sound before the EQ, the line \
                            after it. Tilted 4.5 dB/octave so music reads flat.";
const EQ_TIP: &str = "A/B compare (B key). Bypass keeps the preamp so loudness stays matched.";
const MUTE_TIP: &str = "Toggle mute (M key, 400 ms fade)";

fn eq_button(bypass: bool, size: Vec2) -> egui::Button<'static> {
    if bypass {
        egui::Button::new(big("Bypassed", WARN))
    } else {
        egui::Button::new(big("EQ on", ACCENT))
            .fill(ACCENT_DIM)
            .stroke(Stroke::new(1.0, ACCENT))
    }
    .min_size(size)
}

fn mute_button(mute: bool, size: Vec2) -> egui::Button<'static> {
    if mute {
        egui::Button::new(big("Muted", ERR))
            .fill(ERR_DIM)
            .stroke(Stroke::new(1.0, ERR))
    } else {
        egui::Button::new(big("Mute", INK))
    }
    .min_size(size)
}

/// The raised surface that groups controls.
fn card() -> Frame {
    Frame::new()
        .fill(RAISED)
        .corner_radius(8)
        .inner_margin(Margin::same(10))
}

fn theme(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let mut add = |name: &str, bytes: &'static [u8]| {
        fonts.font_data.insert(
            name.to_owned(),
            Arc::new(egui::FontData::from_static(bytes)),
        );
    };
    add(
        "MonaSans",
        include_bytes!("../assets/fonts/MonaSans-Regular.otf"),
    );
    add(
        "MonaSansCondensed",
        include_bytes!("../assets/fonts/MonaSansCondensed-SemiBold.otf"),
    );
    // fixed-width digits keep the live readouts from jittering
    add(
        "GeistMono",
        include_bytes!("../assets/fonts/GeistMono-Regular.otf"),
    );
    // GeistMono covers all UI math/arrow glyphs (e.g. ↗); system_fonts handles any other Unicode names on demand
    fonts.families.insert(
        FontFamily::Name("strong".into()),
        vec!["MonaSansCondensed".to_owned(), "GeistMono".to_owned()],
    );
    fonts.families.insert(
        FontFamily::Proportional,
        vec!["MonaSans".to_owned(), "GeistMono".to_owned()],
    );
    fonts
        .families
        .insert(FontFamily::Monospace, vec!["GeistMono".to_owned()]);
    ctx.set_fonts(fonts);

    // one fixed look: the palette is tuned for a dim studio, not for macOS light mode
    ctx.set_theme(egui::Theme::Dark);
    ctx.style_mut_of(egui::Theme::Dark, |st| {
        st.text_styles = [
            (TextStyle::Heading, strong(17.0)),
            (TextStyle::Body, FontId::proportional(13.5)),
            (TextStyle::Button, FontId::proportional(13.5)),
            (TextStyle::Small, FontId::proportional(11.5)),
            (TextStyle::Monospace, mono(12.0)),
        ]
        .into();
        st.drag_value_text_style = TextStyle::Monospace;
        st.spacing.item_spacing = Vec2::new(8.0, 6.0);
        st.spacing.button_padding = Vec2::new(9.0, 4.0);
        st.spacing.interact_size.y = 24.0;
        // never pop tooltips mid-drag on the graph handles or the fader
        st.interaction.tooltip_delay = 0.45;
        st.interaction.show_tooltips_only_when_still = true;

        let v = &mut st.visuals;
        v.panel_fill = BG;
        v.window_fill = RAISED;
        v.window_stroke = Stroke::new(1.0, LINE);
        v.window_corner_radius = CornerRadius::same(10);
        v.menu_corner_radius = CornerRadius::same(8);
        v.extreme_bg_color = WELL;
        v.faint_bg_color = RAISED;
        v.weak_text_color = Some(INK_DIM);
        v.hyperlink_color = ACCENT;
        v.warn_fg_color = WARN;
        v.error_fg_color = ERR;
        v.selection.bg_fill = ACCENT_DIM;
        v.selection.stroke = Stroke::new(1.0, ACCENT);
        v.slider_trailing_fill = true;
        v.handle_shape = egui::style::HandleShape::Circle;
        let w = &mut v.widgets;
        for (wv, fill, edge) in [
            (&mut w.noninteractive, RAISED, LINE),
            (&mut w.inactive, Color32::from_rgb(0x2a, 0x2d, 0x35), LINE),
            (&mut w.hovered, Color32::from_rgb(0x35, 0x39, 0x43), INK_DIM),
            (&mut w.active, Color32::from_rgb(0x40, 0x45, 0x51), ACCENT),
            (&mut w.open, Color32::from_rgb(0x2a, 0x2d, 0x35), ACCENT),
        ] {
            wv.bg_fill = fill;
            wv.weak_bg_fill = fill;
            wv.bg_stroke = Stroke::new(1.0, edge);
            wv.fg_stroke = Stroke::new(1.0, INK);
            wv.corner_radius = CornerRadius::same(6);
            wv.expansion = 0.0;
        }
    });
}

fn kind_tooltip(k: Kind) -> &'static str {
    match k {
        Kind::Peaking => "Peak: boost or cut a bell around the center frequency",
        Kind::Lowshelf => "Low shelf: boost or cut everything below the corner frequency",
        Kind::Highshelf => "High shelf: boost or cut everything above the corner frequency",
        Kind::Lowpass => "Low pass: remove content above the corner frequency",
        Kind::Highpass => "High pass: remove content below the corner frequency",
    }
}

/// 0..=1 across the log-frequency axis from F_MIN to F_MAX for `f` Hz; outside it beyond either end.
fn norm_x(f: f64) -> f32 {
    ((f / F_MIN).log10() / (F_MAX / F_MIN).log10()) as f32
}

/// Screen x of `f` Hz in the graph rect `r`, unclamped: frequencies off the axis land outside `r`.
fn x_of_freq(r: Rect, f: f64) -> f32 {
    r.left() + norm_x(f) * r.width()
}

/// Frequency at screen x in `r`, clamped to F_MIN..F_MAX.
fn freq_of_x(r: Rect, x: f32) -> f64 {
    let t = ((x - r.left()) / r.width()).clamp(0.0, 1.0) as f64;
    F_MIN * (F_MAX / F_MIN).powf(t)
}

/// Screen y of `db` in `r`, unclamped: gains past ±DB_RANGE land outside `r`.
fn y_of_db(r: Rect, db: f64) -> f32 {
    r.center().y - (db / DB_RANGE) as f32 * r.height() / 2.0
}

/// One curve point at `x` (0..=1 across the axis) and `db`. The painter clips what leaves `r`; ±100 dB only keeps
/// a degenerate filter's huge or infinite gain from producing unusable coordinates.
fn curve_pos(r: Rect, x: f32, db: f64) -> Pos2 {
    pos2(
        r.left() + x * r.width(),
        y_of_db(r, db.clamp(-100.0, 100.0)),
    )
}

/// Gain at screen y in `r`, clamped to ±DB_RANGE.
fn db_of_y(r: Rect, y: f32) -> f64 {
    (((r.center().y - y) / (r.height() / 2.0)) as f64 * DB_RANGE).clamp(-DB_RANGE, DB_RANGE)
}

fn rect_bits(r: Rect) -> [u32; 4] {
    [r.min.x, r.min.y, r.max.x, r.max.y].map(f32::to_bits)
}

/// The old egui_plot grid colour: lines `spacing` px apart fade in from 8 px to full ink at 900 px.
fn grid_color(spacing: f32) -> Option<Color32> {
    (spacing > 8.0).then(|| INK.gamma_multiply(((spacing - 8.0) / 892.0).min(1.0).powf(0.8)))
}

/// A strip of quads between `pts` and the line at `zero`; a polygon fill would need the shape to be convex.
fn wash(pts: &[Pos2], zero: f32, tint: Color32) -> egui::Mesh {
    let mut mesh = egui::Mesh::default();
    mesh.vertices.reserve(pts.len() * 2);
    mesh.indices.reserve(pts.len().saturating_sub(1) * 6);
    for (i, q) in pts.iter().enumerate() {
        mesh.colored_vertex(*q, tint);
        mesh.colored_vertex(pos2(q.x, zero), tint);
        if i > 0 {
            let k = 2 * i as u32;
            mesh.add_triangle(k - 2, k - 1, k);
            mesh.add_triangle(k - 1, k, k + 1);
        }
    }
    mesh
}

/// Tessellates `shapes` once into a mesh that is repainted as is until its inputs change.
fn tessellate(ppp: f32, shapes: impl IntoIterator<Item = Shape>) -> egui::Mesh {
    // no text here, so the font texture size is never read
    let mut t = egui::epaint::Tessellator::new(ppp, Default::default(), [1, 1], Vec::new());
    let mut mesh = egui::Mesh::default();
    for s in shapes {
        t.tessellate_shape(s, &mut mesh);
    }
    mesh
}

/// The Full graph's static layers in `r`: grid, EQ wash, selected band, preamp line and EQ curve.
fn plot_mesh(
    r: Rect,
    ppp: f32,
    c: &mut CurveCache,
    s: &Settings,
    selected: Option<usize>,
) -> egui::Mesh {
    let selected = selected.filter(|&i| s.bands[i].on);
    c.get(s);
    if let Some(i) = selected {
        c.band(s, i);
    }
    let c = &*c;
    let mut shapes = Vec::new();
    // log-frequency grid: decades strong, 2 and 5 medium, the rest faint
    let per_decade = r.width() / (F_MAX / F_MIN).log10() as f32;
    for decade in 1..=4 {
        for m in 1..=9 {
            let f = m as f64 * 10f64.powi(decade);
            let step = match m {
                1 => 1.0,
                2 | 5 => 0.5,
                _ => 0.1,
            };
            if (F_MIN..=F_MAX).contains(&f)
                && let Some(color) = grid_color(step * per_decade)
            {
                let x = x_of_freq(r, f);
                shapes.push(Shape::vline(x, r.y_range(), Stroke::new(1.0, color)));
            }
        }
    }
    // gain grid every 3 dB, with 6 dB steps and the 0 dB reference stronger
    let per_db = r.height() / (2.0 * DB_RANGE) as f32;
    for k in -5..=5 {
        let step = match k {
            0 => 24.0,
            k if k % 2 == 0 => 6.0,
            _ => 3.0,
        };
        if let Some(color) = grid_color(step * per_db) {
            let y = y_of_db(r, k as f64 * 3.0);
            shapes.push(Shape::hline(r.x_range(), y, Stroke::new(1.0, color)));
        }
    }
    let pts = |dbs: &mut dyn Iterator<Item = f64>| -> Vec<Pos2> {
        c.full_x
            .iter()
            .zip(dbs)
            .map(|(&x, db)| curve_pos(r, x, db))
            .collect()
    };
    let zero = y_of_db(r, 0.0);
    let eq = pts(&mut c.full.iter().map(|p| p[1]));
    let (eq_color, tint) = if s.bypass {
        (OFF, OFF)
    } else {
        (ACCENT, ACCENT)
    };
    // amber wash between the curve and 0 dB shows what is boosted or cut
    shapes.push(Shape::mesh(wash(&eq, zero, tint.gamma_multiply(0.16))));
    if let Some(i) = selected {
        let own = pts(&mut c.band_db.iter().copied());
        shapes.push(Shape::mesh(wash(
            &own,
            zero,
            band_color(i).gamma_multiply(0.14),
        )));
        shapes.push(Shape::line(own, Stroke::new(1.0, band_color(i))));
    }
    // egui_plot's loose dashes: 10 px, golden-ratio gaps
    shapes.extend(Shape::dashed_line(
        &pts(&mut c.full.iter().map(|p| p[1] + c.pre)),
        Stroke::new(1.0, OFF),
        10.0,
        6.18,
    ));
    shapes.push(Shape::line(eq, Stroke::new(2.5, eq_color)));
    tessellate(ppp, shapes)
}

fn data_dir() -> PathBuf {
    let d = PathBuf::from(std::env::var("HOME").unwrap_or_default())
        .join("Library/Application Support/camilla-tap");
    let _ = std::fs::create_dir_all(&d);
    d
}

fn settings_path() -> PathBuf {
    data_dir().join("settings.json")
}

/// Output devices that are loopbacks/aggregates or our own tap, never a sensible default for playback.
fn is_virtual(name: &str) -> bool {
    name.contains("BlackHole")
        || name.contains("Multi-Output")
        || name.contains("Aggregate")
        || name == tap::TAP_AGGREGATE_NAME
        || name == driver::OUTPUT_NAME
}

/// Per-channel peak hold in dBFS: holds the highest peak for HOLD_S, then falls at DECAY_DB_S to the live peak.
#[derive(Default)]
struct PeakHold {
    /// (held dBFS, seconds since it was set) per channel.
    held: Vec<(f32, f32)>,
}

impl PeakHold {
    fn update(&mut self, peaks: &[f32], dt: f32) {
        self.held.resize(peaks.len(), (f32::NEG_INFINITY, 0.0));
        for ((db, age), &p) in self.held.iter_mut().zip(peaks) {
            *age += dt;
            if p >= *db {
                (*db, *age) = (p, 0.0);
            } else if *age > HOLD_S {
                // only the part of this frame past the hold time decays
                let decayed = *db - DECAY_DB_S * (*age - HOLD_S).min(dt);
                if p > -100.0 && p >= decayed {
                    // the falling tick met the live peak: hold that one for a fresh 2 s
                    (*db, *age) = (p, 0.0);
                } else {
                    *db = decayed.max(p);
                }
            }
        }
    }

    fn get(&self, ch: usize) -> f32 {
        self.held.get(ch).map_or(-1000.0, |h| h.0)
    }

    fn active(&self) -> bool {
        self.held.iter().any(|&(db, _)| db > -60.0)
    }
}

/// Meter bar dBFS after `dt` s: rises to the live level at once, falls toward it at RELEASE_DB_S, and shows the
/// live value again once it drops off the -60 dB scale, so silence still reads -inf.
fn ballistic(shown: f32, live: f32, dt: f32) -> f32 {
    let live = if live.is_nan() { -1000.0 } else { live };
    let fallen = shown - RELEASE_DB_S * dt;
    // a non-finite shown value (NaN, +inf) falls through to the live one instead of sticking
    if fallen.is_finite() && fallen > live && fallen >= -60.0 {
        fallen
    } else {
        live
    }
}

const UNDO_STEPS: usize = 100;
/// Edits closer together than this undo as one step, so a drag isn't a hundred of them.
const EDIT_PAUSE: Duration = Duration::from_millis(500);

/// An undo step: the EQ and the name of the preset that was loaded.
type EqState = (Preset, String);

/// Undo and redo of EQ edits, found by comparing the settings on every tick, so no edit has to report itself.
struct History {
    undo: Vec<EqState>,
    redo: Vec<EqState>,
    current: EqState,
    /// When the edit still being made last changed something; None once it's finished.
    changed_at: Option<Instant>,
}

impl History {
    fn new(s: &Settings) -> History {
        History {
            undo: Vec::new(),
            redo: Vec::new(),
            current: (s.to_preset(), s.preset.clone()),
            changed_at: None,
        }
    }

    /// `held`: a drag is in progress, so a pause doesn't finish the edit.
    fn record(&mut self, s: &Settings, now: Instant, held: bool) {
        if !held && self.changed_at.is_some_and(|t| now - t >= EDIT_PAUSE) {
            self.changed_at = None;
        }
        if self.current.0.matches(s) {
            // saving or deleting a preset renames the state without changing the EQ
            if self.current.1 != s.preset {
                self.current.1 = s.preset.clone();
            }
            return;
        }
        let old = std::mem::replace(&mut self.current, (s.to_preset(), s.preset.clone()));
        if self.changed_at.is_none() {
            self.undo.push(old);
            if self.undo.len() > UNDO_STEPS {
                self.undo.remove(0);
            }
        }
        self.redo.clear();
        self.changed_at = Some(now);
        // the edit ended where it began, e.g. a band switched on and off again
        if self.undo.last().is_some_and(|(eq, _)| eq.matches(s)) {
            self.undo.pop();
            self.changed_at = None;
        }
    }

    fn step(&mut self, redo: bool) -> Option<EqState> {
        let (from, to) = if redo {
            (&mut self.redo, &mut self.undo)
        } else {
            (&mut self.undo, &mut self.redo)
        };
        let next = from.pop()?;
        to.push(std::mem::replace(&mut self.current, next.clone()));
        self.changed_at = None;
        Some(next)
    }
}

/// EQ response for the Full plot (400 points) and the popover (96) and the effective preamp, kept until the
/// settings they read change, since redrawing every frame would otherwise recompute them each time.
#[derive(Default)]
struct CurveCache {
    /// (bands, samplerate, auto_preamp, preamp) they were computed from.
    key: Option<(Vec<Band>, u32, bool, f64)>,
    /// Bumped on every recompute, so meshes built from these curves know when they're stale.
    version: u64,
    full: Vec<[f64; 2]>,
    /// `full`'s frequencies as 0..=1 across the log-frequency axis.
    full_x: Vec<f32>,
    mini: Vec<[f64; 2]>,
    pre: f64,
    /// The preamp doesn't cover the largest boost.
    limiting: bool,
    /// (version, band) that `band_db` was computed for.
    band_key: Option<(u64, usize)>,
    /// One band's own response at the `full` frequencies.
    band_db: Vec<f64>,
}

impl CurveCache {
    fn get(&mut self, s: &Settings) -> &Self {
        let stale = self.key.as_ref().is_none_or(|(bands, rate, auto, pre)| {
            *bands != s.bands || *rate != s.samplerate || *auto != s.auto_preamp || *pre != s.preamp
        });
        if stale {
            let fs = s.samplerate as f64;
            self.full = eq::response(&s.bands, fs, 400);
            self.full_x = self.full.iter().map(|p| norm_x(p[0])).collect();
            self.mini = eq::response(&s.bands, fs, 96);
            self.pre = eq::effective_preamp(s);
            self.limiting = eq::boost_exceeds_preamp(s);
            self.key = Some((s.bands.clone(), s.samplerate, s.auto_preamp, s.preamp));
            self.version += 1;
        }
        self
    }

    /// Band `i`'s own response at the `full` frequencies, recomputed only when the curves or `i` change.
    fn band(&mut self, s: &Settings, i: usize) -> &[f64] {
        self.get(s);
        if self.band_key != Some((self.version, i)) {
            let fs = s.samplerate as f64;
            let b = &s.bands[i];
            self.band_db = self
                .full
                .iter()
                .map(|p| eq::band_db_at(b, fs, p[0]))
                .collect();
            self.band_key = Some((self.version, i));
        }
        &self.band_db
    }
}

/// (rect, pixels per point, curve version, bypass, selected band, selected band on) of the Full graph mesh.
type PlotKey = ([u32; 4], u32, u64, bool, Option<usize>, bool);
/// (rect, pixels per point, curve version, bypass) of the popover graph mesh.
type MiniKey = ([u32; 4], u32, u64, bool);

/// A pre-tessellated graph mesh, rebuilt only when its key changes, so steady frames paint it without
/// tessellating or allocating.
#[derive(Default)]
struct PlotCache<K> {
    key: Option<K>,
    mesh: Arc<egui::Mesh>,
}

impl<K: PartialEq> PlotCache<K> {
    fn get(&mut self, key: K, build: impl FnOnce() -> egui::Mesh) -> Arc<egui::Mesh> {
        if self.key.as_ref() != Some(&key) {
            self.mesh = Arc::new(build());
            self.key = Some(key);
        }
        Arc::clone(&self.mesh)
    }
}

/// Everything the window and the menu bar share; the menu bar's timer keeps it ticking while the window is hidden.
struct Shared {
    s: Settings,
    /// Taken on Quit, so the engine fades out and stops before the app exits.
    engine: Option<Engine>,
    running: bool,
    /// EQ edits waiting to be sent to the engine.
    dirty_eq: Option<Instant>,
    /// Changes waiting to be written to settings.json.
    dirty_save: Option<Instant>,
    /// The last save failed; it's retried with the next edit or on exit, not every frame.
    save_failed: bool,
    /// settings.json couldn't be read or moved aside; saving would destroy it.
    save_blocked: bool,
    import_text: Option<String>,
    show_settings: bool,
    /// The Troubleshooting window is open.
    show_help: bool,
    note: String,
    /// CoreAudio IO buffer the engine gets (chunksize, or the device's minimum when larger); sizes `target_level`.
    io_frames: Option<u32>,
    /// (playback, chunksize) of the last IO buffer probe; None makes the next probe read fresh.
    probed_for: Option<(String, u32)>,
    /// When the last IO buffer probe couldn't read a named device.
    io_missed_at: Option<Instant>,
    /// Audio Capture permission; START stays off until it's granted.
    tcc: tap::TccStatus,
    tcc_checked: Instant,
    /// A Grant Audio Capture request is running on its own thread.
    tcc_requesting: Arc<AtomicBool>,
    /// Default output rate at the last 2 s check; a change means the OS (not the user) moved it.
    last_default_rate: Option<u32>,
    autostart_checked: bool,
    selected: Option<usize>,
    dragging: Option<usize>,
    new_preset: String,
    history: History,
    /// macOS default output, refreshed on CoreAudio 'dOut' notifications (rate checked every 2 s).
    default_output: Option<String>,
    default_output_id: Option<tap::ObjectId>,
    default_output_watch_ok: bool,
    output_checked: Instant,
    /// Reusable buffer for `tick_into`, so reading engine status allocates nothing per frame.
    status_buf: Status,
    /// Shared with the engine thread's UI-wake callback so hidden windows aren't woken unnecessarily.
    ui_awake: Arc<AtomicBool>,
    /// Peak hold for IN and OUT, and when it last advanced.
    hold: [PeakHold; 2],
    hold_tick: Instant,
    /// (peak, rms) per channel for IN and OUT as drawn, after `ballistic`.
    bars: [(Vec<f32>, Vec<f32>); 2],
    /// (peak, rms) dBFS numbers shown for IN and OUT, and when they last changed; see `readout_due`.
    readout: [(f32, f32); 2],
    readout_at: Instant,
    curves: CurveCache,
    plot: PlotCache<PlotKey>,
    mini_plot: PlotCache<MiniKey>,
    /// Set by the menu bar Quit; every other close only hides the window.
    allow_quit: bool,
    /// The menu bar icon exists; without it closing the window quits, since a hidden window couldn't come back.
    has_tray: bool,
    usage: usage::Usage,
    analyzer: spectrum::Analyzer,
    mode: ViewMode,
    /// Tracked here because eframe doesn't report whether a hidden window is shown again.
    window_visible: bool,
    /// Another window covers ours or it's minimized, so eframe draws nothing; read in `App::logic`.
    covered: bool,
    popover_opened_at: Option<Instant>,
    /// Popover height that fits its content, measured every frame.
    pop_h: f32,
    /// Where the full editor goes when it replaces the popover: centered on the popover's screen, in screen
    /// points (egui points times the zoom factor).
    full_at: Option<egui::Pos2>,
}

impl Shared {
    fn new() -> Shared {
        let (mut s, note, save_blocked) = eq::load_settings(&settings_path());
        eq::fit_bands(&mut s.bands);
        s.presets
            .values_mut()
            .for_each(|p| eq::fit_bands(&mut p.bands));
        let engine = Engine::start(
            data_dir().join("camilladsp.log"),
            s.mute,
            s.exclude_call_apps,
            s.native_engine,
            Default::default(),
        );
        // the editor below the graph starts on a band that's in use
        let selected = s.bands.iter().position(|b| b.on);
        let default_output_watch_ok = tap::watch_default_output().is_ok();
        // DEFAULT_OUTPUT_CHANGED stays set: the first tick then follows what changed while the app was closed, before
        // autostart opens the saved output at the saved rate
        let (default_output_id, default_output, _) = audio::default_output_info();
        Shared {
            new_preset: s.preset.clone(),
            history: History::new(&s),
            s,
            engine: Some(engine),
            running: false,
            dirty_eq: None,
            dirty_save: None,
            save_failed: false,
            save_blocked,
            import_text: None,
            show_settings: false,
            show_help: false,
            note,
            io_frames: None,
            probed_for: None,
            io_missed_at: None,
            tcc: tap::tcc_preflight(),
            tcc_checked: Instant::now(),
            tcc_requesting: Arc::new(AtomicBool::new(false)),
            last_default_rate: None,
            autostart_checked: false,
            selected,
            dragging: None,
            default_output,
            default_output_id,
            default_output_watch_ok,
            output_checked: Instant::now(),
            status_buf: Status::default(),
            ui_awake: Arc::new(AtomicBool::new(true)),
            hold: Default::default(),
            hold_tick: Instant::now(),
            bars: Default::default(),
            readout: [(-1000.0, -1000.0); 2],
            readout_at: Instant::now(),
            curves: CurveCache::default(),
            plot: PlotCache::default(),
            mini_plot: PlotCache::default(),
            allow_quit: false,
            has_tray: false,
            usage: usage::Usage::default(),
            analyzer: spectrum::Analyzer::new(),
            mode: ViewMode::Full,
            window_visible: true,
            covered: false,
            popover_opened_at: None,
            pop_h: 390.0,
            full_at: None,
        }
    }

    /// Saves now. A write error stays in `note` until a later save works.
    fn persist(&mut self) {
        self.dirty_save = None;
        if self.save_blocked {
            self.note =
                "Not saving: settings.json couldn't be read and would be overwritten".into();
            return;
        }
        let saved = eq::save_settings(&settings_path(), &self.s);
        let failed_before = std::mem::replace(&mut self.save_failed, saved.is_err());
        match saved {
            // any other note, e.g. about a broken settings.json, stays
            Ok(()) if failed_before => self.note.clear(),
            Ok(()) => {}
            Err(e) => self.note = e,
        }
    }

    fn send(&self, cmd: Cmd) {
        if let Some(e) = &self.engine {
            let _ = e.tx.send(cmd);
        }
    }

    /// Reads the output's smallest IO buffer when `io_probe_due`, never per EQ edit; returns the IO buffer size to plan for.
    fn probe_io_frames(&mut self) -> u32 {
        let key = (self.s.playback.clone(), self.s.chunksize);
        let same_key = self.probed_for.as_ref() == Some(&key);
        if !io_probe_due(same_key, self.io_missed_at.map(|t| t.elapsed())) {
            return self.io_frames.unwrap_or(self.s.chunksize);
        }
        let pb = audio::min_output_buffer_size(&key.0);
        let missed = !key.0.is_empty() && pb.is_none();
        self.io_missed_at = missed.then(Instant::now);
        let io_frames = pb.unwrap_or(0).max(key.1);
        self.io_frames = Some(io_frames);
        self.probed_for = Some(key);
        io_frames
    }

    /// Current IO buffer warning, recomputed so chunksize or samplerate edits never leave it stale.
    fn io_warning(&self) -> Option<String> {
        if self.s.native_engine {
            return None;
        }
        io_buffer_warning(self.s.chunksize, self.s.samplerate, self.io_frames?)
    }

    fn apply(&mut self) {
        let io_frames = self.probe_io_frames();
        self.send(Cmd::Apply(engine::Config {
            json: eq::build_config_with_io(&self.s, io_frames).to_string(),
            preamp: eq::effective_preamp(&self.s),
            ramp_ms: eq::preamp_ramp_ms(self.s.chunksize, self.s.samplerate) as u64,
            native: engine::NativeConfig {
                output: self.s.playback.clone(),
                rate: self.s.samplerate,
                buffer: self.s.chunksize,
                bands: if self.s.bypass {
                    Vec::new()
                } else {
                    self.s.bands.clone()
                },
                preamp: eq::effective_preamp(&self.s),
                limiter: self.s.limiter,
                low_latency: self.s.low_latency,
            },
        }));
    }

    /// Replaces the engine after the native switch changed; the old one fades out first.
    fn switch_engine(&mut self) {
        let Some(old) = self.engine.take() else {
            return;
        };
        let wake = old.wake_ui();
        drop(old);
        self.engine = Some(Engine::start(
            data_dir().join("camilladsp.log"),
            self.s.mute,
            self.s.exclude_call_apps,
            self.s.native_engine,
            wake,
        ));
        if self.running {
            self.apply();
        }
    }

    fn start(&mut self) {
        self.running = true;
        // another device may have taken this name since the last probe
        self.probed_for = None;
        self.apply();
    }

    fn stop(&mut self) {
        self.running = false;
        self.sync_poll_rate(false);
        self.send(Cmd::Stop);
    }

    /// Fast level polling only pays off while the window shows our engine running (`engine_running`: connected
    /// and in state Running), the same condition that animates the meters. Start goes fast via the next tick.
    fn sync_poll_rate(&self, engine_running: bool) {
        let visible = self.window_visible && !self.covered;
        self.ui_awake.store(visible, Ordering::Relaxed);
        if let Some(e) = &self.engine {
            let shown = visible && self.running && engine_running;
            e.set_fast_poll(shown);
            e.set_analyze(shown && self.s.analyzer && self.mode == ViewMode::Full);
        }
    }

    /// Marks the config changed; it's sent at most every 100 ms so slider drags don't flood the engine.
    fn touch(&mut self) {
        self.dirty_eq.get_or_insert(Instant::now());
        self.save_soon();
    }

    /// Saves within 100 ms without touching the engine config.
    fn save_soon(&mut self) {
        self.dirty_save.get_or_insert(Instant::now());
    }

    /// Applies and saves now instead of after the 100 ms debounce, for one-shot menu bar actions.
    fn commit(&mut self) {
        self.dirty_eq = None;
        if self.running {
            self.apply();
        }
        self.persist();
    }

    /// Sends due EQ edits to the engine and writes due saves.
    fn flush(&mut self) {
        let due = |t: Option<Instant>| t.is_some_and(|t| t.elapsed() >= Duration::from_millis(100));
        if due(self.dirty_eq) {
            self.dirty_eq = None;
            if self.running {
                self.apply();
            }
        }
        if due(self.dirty_save) {
            self.persist();
        }
    }

    /// Engine status, permission recheck, first-run output pick, following the macOS output, autostart and due
    /// flushes. Runs every frame and on the menu bar timer, so all of it keeps working with the window hidden.
    /// Copies into `st` in place to avoid allocating `Status` vectors and strings on every frame.
    fn tick_into(&mut self, st: &mut Status) {
        match &self.engine {
            None => *st = Status::default(),
            Some(e) => st.clone_from(&e.status.lock().unwrap()),
        }
        let engine = self.engine.as_ref().and_then(Engine::child_pid);
        let dsp = (st.connected && st.state == "Running").then_some(st.load);
        self.usage.sample(engine, dsp);
        if self.tcc != tap::TccStatus::Granted {
            if self.tcc_requesting.load(Ordering::SeqCst) {
                // read it again right after the request returns
                self.tcc_checked = Instant::now() - TCC_EVERY;
            } else if self.tcc_checked.elapsed() >= TCC_EVERY {
                self.recheck_tcc();
            }
        }
        if self.s.playback.is_empty()
            && let Some(d) = initial_playback(self.default_output.as_deref(), &st.playback_devices)
        {
            self.s.playback = d;
            if let Some(r) = audio::device_sample_rate(&self.s.playback) {
                self.s.samplerate = r;
            }
            self.touch();
        }
        let default_changed = tap::DEFAULT_OUTPUT_CHANGED.swap(false, Ordering::AcqRel);
        if default_changed || self.output_checked.elapsed() >= Duration::from_secs(2) {
            self.output_checked = Instant::now();
            let default_rate = if default_changed || !self.default_output_watch_ok {
                let (id, name, rate) = audio::default_output_info();
                self.default_output_id = id;
                self.default_output = name;
                rate
            } else {
                // device id didn't change: only query its sample rate without re-reading CFString name
                self.default_output_id.and_then(audio::rate_of)
            };
            let update = follow_output_update(
                self.s.follow_default_output,
                self.default_output.as_deref(),
                default_rate,
                self.last_default_rate,
                &self.s.playback,
                self.s.samplerate,
                self.running && st.state == "Inactive" && engine::is_format_change(&st.stop_reason),
            );
            self.last_default_rate = default_rate;
            if let Some((pb, rate)) = update {
                if let Some(pb) = pb {
                    self.s.playback = pb;
                }
                if let Some(rate) = rate {
                    self.s.samplerate = rate;
                }
                self.probed_for = None;
                self.commit();
            }
        }
        // once per launch
        if !self.autostart_checked && st.connected && !st.playback_devices.is_empty() {
            self.autostart_checked = true;
            if self.s.autostart
                && !self.s.playback.is_empty()
                && self.tcc == tap::TccStatus::Granted
            {
                self.start();
            }
        }
        // keeps io_frames current for the tooltips, warning and export while stopped too
        let planned_for = self.io_frames;
        self.probe_io_frames();
        if self.running && self.io_frames != planned_for {
            // e.g. a DAC plugged in after Start: the engine still replays a target sized without it
            self.dirty_eq.get_or_insert(Instant::now());
        }
        self.history
            .record(&self.s, Instant::now(), self.dragging.is_some());
        self.flush();
        // runs on every frame and on the menu bar timer, so an engine error or disconnect drops back to idle
        self.sync_poll_rate(st.connected && st.state == "Running");
    }

    /// The user picked an output: macOS plays there too, and the sample rate follows the device.
    fn pick_output(&mut self) {
        if let Err(e) = audio::set_default_output_by_name(&self.s.playback) {
            self.note = e;
        }
        tap::DEFAULT_OUTPUT_CHANGED.store(false, Ordering::Release);
        let (id, name, rate) = audio::default_output_info();
        self.default_output_id = id;
        self.default_output = name;
        self.output_checked = Instant::now();
        self.last_default_rate = rate;
        if let Some(r) = audio::device_sample_rate(&self.s.playback) {
            self.s.samplerate = r;
        }
        self.probed_for = None;
        self.commit();
    }

    fn recheck_tcc(&mut self) {
        self.tcc = tap::tcc_preflight();
        self.tcc_checked = Instant::now();
    }

    /// Asks macOS for Audio Capture permission on another thread, so the prompt never blocks the UI.
    fn request_tcc(&mut self) {
        if self.tcc_requesting.swap(true, Ordering::SeqCst) {
            return;
        }
        let busy = self.tcc_requesting.clone();
        std::thread::spawn(move || {
            tap::request_audio_capture_permission();
            busy.store(false, Ordering::SeqCst);
        });
    }

    /// Permission notice with Grant and Recheck, shown until Audio Capture is granted.
    fn tcc_banner(&mut self, ui: &mut egui::Ui) {
        let text = match self.tcc {
            tap::TccStatus::Granted => return,
            tap::TccStatus::Denied => {
                "Audio Capture is denied: allow CamillaTap in System Settings › Privacy & Security › \
                 Screen & System Audio Recording › System Audio Recording Only"
            }
            tap::TccStatus::Unavailable => {
                "Audio Capture permission can't be read (needs macOS 14.2+)"
            }
            tap::TccStatus::Unknown => {
                "CamillaTap needs Audio Capture permission to hear system audio"
            }
        };
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(WARN, text);
            let busy = self.tcc_requesting.load(Ordering::SeqCst);
            if ui
                .add_enabled(!busy, egui::Button::new("Grant Audio Capture…"))
                .on_hover_text(
                    "Ask macOS for permission to capture system audio with a process tap",
                )
                .clicked()
            {
                self.request_tcc();
            }
            if ui
                .button("Recheck")
                .on_hover_text("Read the permission again")
                .clicked()
            {
                self.recheck_tcc();
            }
        });
    }

    /// Amber hint while macOS plays into a virtual device that nobody hears.
    fn virtual_output_hint(&self) -> Option<String> {
        self.default_output
            .as_deref()
            .filter(|d| is_virtual(d))
            .map(|d| {
                format!(
                    "macOS output is {d}, a virtual device: pick your speakers or DAC as Output"
                )
            })
    }

    /// A click in the menu bar dropdown.
    fn menu_event(&mut self, id: &str, ctx: &egui::Context) {
        match id {
            tray::EQ => {
                self.s.bypass = !self.s.bypass;
                self.commit();
            }
            tray::MUTE => self.toggle_mute(),
            tray::START if self.running => self.stop(),
            tray::START => self.start(),
            tray::OPEN | tray::HELP => self.open_full(ctx, id == tray::HELP),
            tray::QUIT => {
                self.quit();
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            _ => {
                if let Some(n) = id.strip_prefix("preset:") {
                    self.load_named_preset(n);
                }
            }
        }
        ctx.request_repaint();
    }

    /// Loads a saved preset, saves and applies it right away.
    fn load_named_preset(&mut self, name: &str) {
        if let Some(p) = self.s.presets.get(name).cloned() {
            self.s.load_preset(&p);
            self.s.preset = name.to_string();
            self.new_preset = self.s.preset.clone();
            self.selected = None;
            self.commit();
        }
    }

    /// Takes back the last EQ edit, or puts it back with `redo`.
    fn undo(&mut self, redo: bool) {
        let Some((eq, name)) = self.history.step(redo) else {
            return;
        };
        self.s.load_preset(&eq);
        if name != self.s.preset {
            // the preset may have been deleted since
            self.s.preset = if self.s.presets.contains_key(&name) {
                name
            } else {
                String::new()
            };
            self.new_preset = self.s.preset.clone();
        }
        self.touch();
    }

    /// A left click on the menu bar icon: toggles the popover; an open full editor turns into the popover.
    fn tray_click(&mut self, r: &tray_icon::Rect, ctx: &egui::Context) {
        use egui::ViewportCommand as V;
        match (self.window_visible, self.mode) {
            (true, ViewMode::Popover) => self.hide(ctx),
            _ => {
                let sc = tray::screen_of(r);
                // egui-winit scales window positions and sizes by zoom × backing scale, so screen points are divided by zoom
                let zoom = ctx.zoom_factor().max(0.1);
                let (x, y) = tray::popover_at(r, sc, POP_W * zoom);
                // 40 pt clears the menu bar, notch included
                self.full_at = Some(egui::pos2(
                    sc.x + ((sc.w - FULL_SIZE[0] * zoom) / 2.0).max(0.0),
                    sc.y + 40.0,
                ));
                for c in [
                    V::MinInnerSize(Vec2::new(300.0, 260.0)),
                    V::Decorations(false),
                    V::WindowLevel(egui::WindowLevel::AlwaysOnTop),
                    V::Resizable(false),
                    V::InnerSize(Vec2::new(POP_W, self.pop_h)),
                    V::OuterPosition(egui::pos2(x, y) / zoom),
                    V::Visible(true),
                    V::Minimized(false),
                    V::Focus,
                ] {
                    ctx.send_viewport_cmd(c);
                }
                self.mode = ViewMode::Popover;
                self.window_visible = true;
                self.ui_awake.store(true, Ordering::Relaxed);
                self.popover_opened_at = Some(Instant::now());
                // lists earbuds connected since the last scan in the popover's output picker
                self.send(Cmd::RefreshDevices);
                tray::activate_app();
            }
        }
        ctx.request_repaint();
    }

    /// Shows the full editor (and the Troubleshooting window with `help`), turning the popover back into a normal window.
    fn open_full(&mut self, ctx: &egui::Context, help: bool) {
        use egui::ViewportCommand as V;
        self.show_help |= help;
        // only a popover needs the window rebuilt; an open editor keeps the size the user gave it
        if self.mode == ViewMode::Popover {
            for c in [
                V::Decorations(true),
                V::WindowLevel(egui::WindowLevel::Normal),
                V::Resizable(true),
                V::MinInnerSize(FULL_SIZE.into()),
                V::InnerSize(FULL_SIZE.into()),
            ] {
                ctx.send_viewport_cmd(c);
            }
            if let Some(p) = self.full_at {
                ctx.send_viewport_cmd(V::OuterPosition(p / ctx.zoom_factor().max(0.1)));
            }
        }
        for c in [V::Visible(true), V::Minimized(false), V::Focus] {
            ctx.send_viewport_cmd(c);
        }
        self.mode = ViewMode::Full;
        self.window_visible = true;
        self.ui_awake.store(true, Ordering::Relaxed);
        tray::activate_app();
        ctx.request_repaint();
    }

    fn hide(&mut self, ctx: &egui::Context) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        self.window_visible = false;
        self.sync_poll_rate(false);
    }

    /// Saves, stops our engine and removes the tap. Safe to call again: later calls do nothing.
    fn quit(&mut self) {
        if self.dirty_save.is_some() || self.save_failed {
            self.persist();
        }
        // Drop fades out through the mute ramp, kills the camilladsp we spawned and destroys the tap
        self.engine = None;
        self.allow_quit = true;
    }

    fn header(&mut self, ui: &mut egui::Ui, st: &Status) {
        ui.horizontal(|ui| {
            let (lamp, state) = engine_state(st, self.running);
            let state_tip = "Engine status: grey while starting or stopped, green when running. \
                             After you start processing, device errors trigger retries every 2 s; \
                             a device sample-rate change stops and asks you to match rates.";
            let (r, lamp_resp) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
            lamp_resp.on_hover_text(state_tip);
            ui.painter().circle_filled(r.center(), 4.0, lamp);
            ui.label(RichText::new(state).font(strong(16.0)))
                .on_hover_text(state_tip);
            // only the rate mismatch warns here
            let mut rate_warn = false;
            if st.connected {
                let mut first = true;
                let mut item = |ui: &mut egui::Ui, text: &str, warn: bool| {
                    if !std::mem::take(&mut first) {
                        // with item spacing, about the three monospace spaces the joined string used
                        ui.add_space(14.0);
                    }
                    let color = if warn { WARN } else { INK_DIM };
                    ui.label(RichText::new(text).monospace().color(color))
                };
                let configured = self.s.samplerate;
                // tips that quote live values are only formatted while shown
                if let Some(rate) = st.capture_rate {
                    if rate_mismatch(rate, configured) {
                        rate_warn = true;
                        item(ui, &format!("{rate} Hz ≠ {configured} Hz"), true).on_hover_ui(|ui| {
                            ui.label(format!(
                                "Measured capture rate is {rate} Hz but the configured rate is {configured} Hz. \
                                 Set both devices to the same rate in Audio MIDI Setup."
                            ));
                        });
                    } else {
                        item(ui, &format!("{rate} Hz"), false).on_hover_text(
                            "Measured capture rate from the process tap; should match the configured sample rate",
                        );
                    }
                }
                item(ui, self.usage.line(), false).on_hover_text(USAGE_TIP);
                if st.underruns > 0 {
                    item(ui, &format!("underruns {}", st.underruns), false).on_hover_text(
                        "Playback buffer underruns since engine start. If rising, increase Buffer (chunksize).",
                    );
                }
            }
            if rate_warn {
                self.help_button(ui);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let size = Vec2::new(86.0, 30.0);
                let start = egui::Button::new(big("Start", BG)).fill(ACCENT);
                let stop = egui::Button::new(big("Stop", INK));
                self.start_stop(ui, st, start.min_size(size), stop.min_size(size));
                if ui
                    .add(eq_button(self.s.bypass, Vec2::new(104.0, 30.0)))
                    .on_hover_text(EQ_TIP)
                    .clicked()
                {
                    self.toggle_bypass();
                }
                if ui
                    .add(egui::Button::new("Settings").min_size(Vec2::new(0.0, 30.0)))
                    .on_hover_text("Output, sample rate, buffer and startup")
                    .clicked()
                {
                    self.show_settings = !self.show_settings;
                }
            });
        });
        if let Some(e) = engine_error(st, self.running) {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(ERR, e);
                self.help_button(ui);
            });
        }
        self.tcc_banner(ui);
        if let Some(w) = self.io_warning() {
            ui.colored_label(WARN, w).on_hover_text(
                "CoreAudio pulls more frames per callback than CamillaDSP's max 6x chunksize ringbuffer.",
            );
        }
        if let Some(hint) = self.virtual_output_hint() {
            ui.colored_label(WARN, hint);
        }
    }

    /// Shows `stop` while processing, else `start`, greyed out with the reason while it can't run.
    fn start_stop(
        &mut self,
        ui: &mut egui::Ui,
        st: &Status,
        start: egui::Button,
        stop: egui::Button,
    ) {
        if self.running {
            if ui
                .add(stop)
                .on_hover_text(
                    "Stop processing; the tap goes away and macOS plays straight to the output",
                )
                .clicked()
            {
                self.stop();
            }
            return;
        }
        let why = start_disabled_reason(
            st.connected,
            &self.s.playback,
            self.tcc == tap::TccStatus::Granted,
        );
        if ui
            .add_enabled(why.is_none(), start)
            .on_hover_text("Send the current settings to camilladsp and start processing")
            .on_disabled_hover_text(why.unwrap_or_default())
            .clicked()
        {
            self.start();
        }
    }

    fn help_button(&mut self, ui: &mut egui::Ui) {
        if ui
            .small_button("Help")
            .on_hover_text("Open the quick-fix guide")
            .clicked()
        {
            self.show_help = true;
        }
    }

    /// Right-hand channel strip: in/out meters, preamp, clip counter, mute. Returns true if the preamp changed.
    fn io_strip(&mut self, ui: &mut egui::Ui, st: &Status) -> bool {
        let h = (ui.available_height() - 158.0).max(120.0);
        meters(
            ui,
            h,
            [
                (&self.bars[0].0, &self.bars[0].1, &self.hold[0]),
                (&self.bars[1].0, &self.bars[1].1, &self.hold[1]),
            ],
            self.readout,
        );
        let changed = card()
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                self.preamp(ui)
            })
            .inner;
        let b = mute_button(self.s.mute, Vec2::new(ui.available_width(), 32.0));
        let muted = ui
            .vertical_centered_justified(|ui| ui.add(b).on_hover_text(MUTE_TIP).clicked())
            .inner;
        if muted {
            self.toggle_mute();
        }
        self.clip_counter(ui, st);
        changed
    }

    /// Preamp value, its auto switch, the limiter switch and whether the peak limiter has to hold the EQ's boost back.
    fn preamp(&mut self, ui: &mut egui::Ui) -> bool {
        let mut changed = false;
        let curves = self.curves.get(&self.s);
        let (pre, limiter) = (curves.pre, curves.limiting && !self.s.bypass);
        let name = ui.label(cap("Preamp")).id;
        ui.horizontal(|ui| {
            changed |= ui
                .checkbox(&mut self.s.auto_preamp, "Auto")
                .on_hover_text(
                    "Turn everything down by the largest EQ boost, so the limiter has little to do",
                )
                .changed();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.s.auto_preamp {
                    ui.label(RichText::new(format!("{pre:.1} dB")).monospace());
                } else {
                    changed |= ui
                        .add(
                            egui::DragValue::new(&mut self.s.preamp)
                                .range(eq::PREAMP_MIN..=0.0)
                                .speed(0.1)
                                .suffix(" dB"),
                        )
                        .labelled_by(name)
                        .on_hover_text("Manual preamp (-30 to 0 dB)")
                        .changed();
                }
            });
        });
        let (text, color, tip) = if !self.s.limiter {
            (
                "Limiter off",
                if limiter { ERR } else { INK_DIM },
                "Peaks above 0 dB clip and distort. Use Auto or lower the preamp, or turn the limiter on.",
            )
        } else if limiter {
            (
                "Limiter active",
                ACCENT,
                "The EQ boosts more than the preamp takes away, so loud peaks are turned down instead of clipping. \
                 Lower the preamp or use Auto to keep the full dynamics.",
            )
        } else {
            (
                "Limiter ready",
                INK_DIM,
                "The preamp covers the EQ's boost, so only a rare peak of a loud song is turned down.",
            )
        };
        changed |= ui
            .checkbox(
                &mut self.s.limiter,
                RichText::new(text).small().color(color),
            )
            .on_hover_text(tip)
            .changed();
        changed
    }

    /// Red clipped-sample count, shown once there is one; a click resets it.
    fn clip_counter(&mut self, ui: &mut egui::Ui, st: &Status) {
        if st.clipped > 0
            && ui
                .add(
                    egui::Button::new(
                        RichText::new(format!("{} clipped samples", st.clipped))
                            .small()
                            .color(ERR),
                    )
                    .frame(false),
                )
                .on_hover_text("Lower the preamp if this keeps rising. Click to reset.")
                .clicked()
        {
            self.send(Cmd::ResetClipped);
        }
    }

    fn toggle_bypass(&mut self) {
        self.s.bypass = !self.s.bypass;
        self.touch();
    }

    fn toggle_mute(&mut self) {
        self.s.mute = !self.s.mute;
        self.send(Cmd::Mute(self.s.mute));
        self.save_soon();
    }

    /// The Settings window's content. Returns true if a setting changed.
    fn setup(&mut self, ui: &mut egui::Ui, st: &Status) -> bool {
        let mut changed = false;
        let mut picked = false;
        egui::Grid::new("dev").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
                    ui.label("Input");
                    ui.horizontal(|ui| {
                        ui.label(if st.tap_active { "System audio (active)" } else { "System audio (off)" })
                            .on_hover_text("Every app's audio, from the process tap or from CamillaTap.driver with Low latency");
                        if ui.button("Rescan").on_hover_text("Refresh the output list").clicked() {
                            self.send(Cmd::RefreshDevices);
                        }
                    });
                    ui.end_row();
                    ui.label("Output (speakers/DAC)");
                    picked = device_combo(ui, "pb", &mut self.s.playback, &st.playback_devices, 240.0, "Real output that plays the EQ'd audio (speakers, headphones or DAC); also becomes the macOS output");
                    ui.end_row();
                    ui.label("Sample rate");
                    egui::ComboBox::from_id_salt("sr")
                        .selected_text(self.s.samplerate.to_string())
                        .show_ui(ui, |ui| {
                            for r in [44100, 48000, 88200, 96000] {
                                changed |= ui.selectable_value(&mut self.s.samplerate, r, r.to_string()).changed();
                            }
                        })
                        .response
                        .on_hover_text("Processing rate; follows the output device when you pick it or with Follow macOS default output");
                    ui.end_row();
                    ui.label("Buffer (chunksize)");
                    let io_frames = self.io_frames.unwrap_or(self.s.chunksize);
                    let cs_tip = format!(
                        "Frames per processing chunk; smaller means lower latency. Target buffer {} \
                         frames at {} Hz (the larger of 4 ms and two {io_frames}-frame IO buffers, at \
                         most 6 chunks). Raise it if underruns occur.",
                        eq::target_level_with_io(self.s.chunksize, self.s.samplerate, io_frames),
                        self.s.samplerate
                    );
                    egui::ComboBox::from_id_salt("cs")
                        .selected_text(self.s.chunksize.to_string())
                        .show_ui(ui, |ui| {
                            for c in CHUNKSIZES {
                                changed |= ui.selectable_value(&mut self.s.chunksize, c, c.to_string()).changed();
                            }
                        })
                        .response
                        .on_hover_text(cs_tip);
                    ui.end_row();
                    if let Some(level) = st.buffer_level {
                        ui.label("Buffered now");
                        ui.label(RichText::new(format!("{level} frames")).monospace())
                            .on_hover_text("Playback ringbuffer fill. Drops toward 0 before underruns.");
                        ui.end_row();
                    }
                });
        let follow = ui
            .checkbox(
                &mut self.s.follow_default_output,
                "Follow macOS default output",
            )
            .on_hover_text(
                "Output and sample rate track the macOS default output (checked every 2 s).",
            )
            .changed();
        if follow {
            // take the rate it has now, too
            self.last_default_rate = None;
            changed = true;
        }
        let through_driver = st.low_latency == driver::PLAYING;
        if ui
            .add_enabled(
                !through_driver,
                egui::Checkbox::new(
                    &mut self.s.exclude_call_apps,
                    "Exclude call apps (FaceTime, Zoom, KakaoTalk...)",
                ),
            )
            .on_hover_text(
                "Call audio skips the EQ and plays directly, so echo cancellation keeps working.",
            )
            .on_disabled_hover_text(
                "Low latency sends call apps through the EQ. Turn Low latency off to exclude them again.",
            )
            .changed()
        {
            self.send(Cmd::SetExcludeCallApps(self.s.exclude_call_apps));
            self.save_soon();
        }
        if ui
            .checkbox(&mut self.s.native_engine, "Built-in engine (experimental)")
            .on_hover_text(
                "Runs the EQ inside CamillaTap instead of camilladsp: lower latency, one process less. \
                 Switch back here if anything sounds wrong.",
            )
            .changed()
        {
            self.switch_engine();
            self.save_soon();
        }
        if self.s.native_engine {
            changed |= ui
                .checkbox(&mut self.s.low_latency, "Low latency (needs CamillaTap.driver)")
                .on_hover_text(
                    "macOS plays into a virtual output that CamillaTap reads directly: about 11 ms instead of 54. \
                     Call apps then go through the EQ too, and apps set to a particular output skip it.",
                )
                .changed();
            if !st.low_latency.is_empty() {
                ui.label(cap(st.low_latency));
            }
        }
        changed |= ui
            .checkbox(&mut self.s.autostart, "Start processing when the app opens")
            .on_hover_text("Start processing at launch once Audio Capture is granted.")
            .changed();
        changed |= ui
            .checkbox(&mut self.s.start_hidden, "Start hidden in menu bar")
            .on_hover_text("Open in the menu bar without showing this window.")
            .changed();
        ui.label(
                    RichText::new(
                        "System audio comes from a Core Audio Process Tap (macOS 14.2+), or from CamillaTap.driver. \
                         Grant Audio Capture once; after Stop or Quit audio plays directly again.",
                    )
                    .small()
                    .weak(),
                );
        if picked {
            self.pick_output();
        }
        changed
    }

    /// Presets, undo and the rarely used EQ actions, above the graph. Returns true if the EQ changed.
    fn toolbar(&mut self, ui: &mut egui::Ui) -> bool {
        let mut changed = false;
        ui.horizontal(|ui| {
            let modified = self.s.preset_modified();
            let shown = match (self.s.preset.as_str(), modified) {
                ("", _) if self.s.presets.is_empty() => "No presets yet".to_string(),
                ("", _) => "Choose a preset".to_string(),
                (n, true) => format!("{n} *"),
                (n, false) => n.to_string(),
            };
            ui.add_enabled_ui(!self.s.presets.is_empty(), |ui| {
                egui::ComboBox::from_id_salt("preset")
                    .width(200.0)
                    .selected_text(shown)
                    .show_ui(ui, |ui| {
                        let names: Vec<String> = self.s.presets.keys().cloned().collect();
                        for n in names {
                            if ui.selectable_label(self.s.preset == n, &n).clicked() {
                                self.load_named_preset(&n);
                            }
                        }
                    })
                    .response
                    .on_hover_text("Switch saved EQ curves; '*' marks unsaved changes");
            });
            egui::containers::menu::MenuButton::new("Save preset")
                .config(
                    egui::containers::menu::MenuConfig::new()
                        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside),
                )
                .ui(ui, |ui| self.save_preset(ui));
            for (redo, label, tip) in [
                (false, "Undo", "Take back the last EQ change (Cmd+Z)"),
                (true, "Redo", "Put the EQ change back (Shift+Cmd+Z)"),
            ] {
                let steps = if redo {
                    &self.history.redo
                } else {
                    &self.history.undo
                };
                if ui
                    .add_enabled(!steps.is_empty(), egui::Button::new(label))
                    .on_hover_text(tip)
                    .clicked()
                {
                    self.undo(redo);
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.menu_button("More", |ui| changed |= self.more_menu(ui));
                if ui
                    .add(egui::Button::selectable(self.s.analyzer, "Analyzer"))
                    .on_hover_text(ANALYZER_TIP)
                    .clicked()
                {
                    self.s.analyzer = !self.s.analyzer;
                    self.save_soon();
                }
            });
        });
        changed
    }

    /// Name field and button under Save preset; the loaded preset's name is filled in, so saving again updates it.
    fn save_preset(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.new_preset)
                    .hint_text("Preset name")
                    .desired_width(160.0),
            );
            let name = self.new_preset.trim().to_string();
            let (label, tip) = if self.s.presets.contains_key(&name) {
                ("Overwrite", "Replace this preset with the current EQ")
            } else {
                ("Save", "Save the current EQ as a new preset")
            };
            if ui
                .add_enabled(!name.is_empty(), egui::Button::new(label))
                .on_hover_text(tip)
                .on_disabled_hover_text("Enter a preset name first")
                .clicked()
            {
                self.s.presets.insert(name.clone(), self.s.to_preset());
                self.s.preset = name;
                self.persist();
                ui.close();
            }
        });
    }

    /// Import, export, reset and help. Returns true if the EQ changed.
    fn more_menu(&mut self, ui: &mut egui::Ui) -> bool {
        let mut changed = false;
        if ui
            .button("Import EqAPO…")
            .on_hover_text("Paste Equalizer APO filter text (up to 8 bands)")
            .clicked()
        {
            self.import_text = Some(String::new());
        }
        if ui
            .button("Copy as EqAPO")
            .on_hover_text("Copy the EQ as Equalizer APO text, which Import reads back")
            .clicked()
        {
            ui.ctx().copy_text(eq::to_apo(&self.s));
            self.note = "EQ copied as Equalizer APO text".into();
        }
        if ui
            .button("Export config")
            .on_hover_text("Write a YAML config usable with `camilladsp <file>`")
            .clicked()
        {
            let p = data_dir().join("camillatap.yml");
            // JSON is valid YAML, so camilladsp reads it directly
            let io_frames = self.io_frames.unwrap_or(self.s.chunksize);
            let body =
                serde_json::to_string_pretty(&eq::standalone_config(&self.s, io_frames)).unwrap();
            self.note = match std::fs::write(&p, body) {
                Ok(_) => format!("saved {}", p.display()),
                Err(e) => format!("save failed: {e}"),
            };
        }
        ui.separator();
        if ui
            .button("Reset EQ")
            .on_hover_text("All eight bands back to default, off")
            .clicked()
        {
            self.s.bands = eq::default_bands();
            self.selected = None;
            changed = true;
        }
        if ui
            .add_enabled(
                !self.s.preset.is_empty(),
                egui::Button::new("Delete preset"),
            )
            .on_hover_text("Delete the loaded preset")
            .on_disabled_hover_text("No preset loaded")
            .clicked()
        {
            self.s.presets.remove(&self.s.preset);
            self.s.preset.clear();
            self.persist();
        }
        ui.separator();
        if ui
            .button("Troubleshooting…")
            .on_hover_text("Quick fixes for silence, rate mismatch, underruns and permissions")
            .clicked()
        {
            self.show_help = true;
        }
        changed
    }

    /// Response curve with draggable band handles. Returns true if the EQ changed.
    fn curve(&mut self, ui: &mut egui::Ui, height: f32) -> bool {
        let fs = self.s.samplerate as f64;
        let mut changed = false;
        let mut scroll_q = false;

        let well = Frame::new()
            .fill(WELL)
            .corner_radius(8)
            .inner_margin(Margin {
                left: 6,
                right: 16,
                top: 6,
                bottom: 6,
            });
        well.show(ui, |ui| {
            let (outer, _) =
                ui.allocate_exact_size(Vec2::new(ui.available_width(), height), Sense::hover());
            // room for the gain labels on the left and the frequency labels below
            let r = Rect::from_min_max(
                outer.min + Vec2::new(30.0, 0.0),
                outer.max - Vec2::new(0.0, 18.0),
            );
            let resp = ui.interact(r, ui.scope_id().with("resp"), Sense::click_and_drag());

            // handle sits at the band's own gain (shelves/peaks) or on the curve (HP/LP); None when off the graph,
            // so it's neither drawn nor grabbed at an edge where a drag would jump it into range
            let handle = |b: &Band| {
                let db = if b.kind.has_gain() {
                    b.gain
                } else {
                    eq::band_db_at(b, fs, b.freq)
                };
                let p = pos2(x_of_freq(r, b.freq), y_of_db(r, db));
                r.expand(0.5).contains(p).then_some(p)
            };
            // egui reports a drag only after a few pixels, when the pointer may have left the dot
            let ptr = if resp.drag_started() {
                ui.input(|i| i.pointer.press_origin())
            } else {
                resp.interact_pointer_pos().or(resp.hover_pos())
            };
            let nearest = ptr.and_then(|sp| {
                self.s
                    .bands
                    .iter()
                    .enumerate()
                    .filter_map(|(i, b)| Some((i, handle(b)?.distance(sp))))
                    .filter(|(_, d)| *d < GRAB_PX)
                    .min_by(|a, b| a.1.total_cmp(&b.1))
                    .map(|(i, _)| i)
            });
            if resp.drag_started() || resp.clicked() {
                self.selected = nearest;
                self.dragging = if resp.drag_started() { nearest } else { None };
            }
            if resp.drag_stopped() {
                self.dragging = None;
            }
            if let (Some(i), Some(p)) = (self.dragging, resp.interact_pointer_pos()) {
                let b = &mut self.s.bands[i];
                b.on = true;
                b.freq = (freq_of_x(r, p.x) * 10.0).round() / 10.0;
                if b.kind.has_gain() {
                    // the graph's fixed Y range, capped at the gain field's +12 dB so they agree
                    b.gain = (db_of_y(r, p.y).min(eq::GAIN_MAX) * 10.0).round() / 10.0;
                }
                changed = true;
            }
            let dy = ui.ctx().input(|inp| inp.smooth_scroll_delta.y);
            if resp.hovered()
                && dy != 0.0
                && let Some(i) = self.selected
            {
                let b = &mut self.s.bands[i];
                b.q = ((b.q * (dy as f64 * 0.004).exp()).clamp(eq::Q_MIN, eq::Q_MAX) * 100.0)
                    .round()
                    / 100.0;
                scroll_q = true;
                changed = true;
            }

            let painter = ui.painter();
            for (db, label) in [
                (12.0, "+12"),
                (6.0, "+6"),
                (0.0, "0"),
                (-6.0, "-6"),
                (-12.0, "-12"),
            ] {
                painter.text(
                    pos2(r.left() - 6.0, y_of_db(r, db)),
                    Align2::RIGHT_CENTER,
                    label,
                    mono(10.0),
                    INK_DIM,
                );
            }
            for (f, label) in [
                (20.0, "20"),
                (50.0, "50"),
                (100.0, "100"),
                (200.0, "200"),
                (500.0, "500"),
                (1000.0, "1k"),
                (2000.0, "2k"),
                (5000.0, "5k"),
                (10000.0, "10k"),
                (20000.0, "20k"),
            ] {
                painter.text(
                    pos2(x_of_freq(r, f), r.bottom() + 4.0),
                    Align2::CENTER_TOP,
                    label,
                    mono(10.0),
                    INK_DIM,
                );
            }
            // grid and curves are tessellated once per change, then repainted as one mesh
            let ppp = ui.ctx().pixels_per_point();
            let version = self.curves.get(&self.s).version;
            let selected = self.selected;
            let key = (
                rect_bits(r),
                ppp.to_bits(),
                version,
                self.s.bypass,
                selected,
                selected.is_some_and(|i| self.s.bands[i].on),
            );
            let (curves, s) = (&mut self.curves, &self.s);
            if s.analyzer && self.analyzer.moving() {
                let c = curves.get(s);
                // its own scale, like the meters: full scale at the top, -RANGE_DB at the bottom
                let at = |x: f32, db: f64| {
                    let down = (-db as f32 / spectrum::RANGE_DB).clamp(-1.0, 2.0);
                    pos2(r.left() + x * r.width(), r.top() + down * r.height())
                };
                let live = || c.full_x.iter().zip(self.analyzer.db()).zip(&c.full);
                let mut pre = Vec::with_capacity(c.full.len());
                pre.extend(live().map(|((&x, &db), _)| at(x, db as f64)));
                let under = ui.painter_at(r);
                under.add(Shape::mesh(wash(
                    &pre,
                    r.bottom(),
                    INK_DIM.gamma_multiply(0.14),
                )));
                under.add(Shape::line(
                    pre,
                    Stroke::new(1.0, INK_DIM.gamma_multiply(0.35)),
                ));
                if !s.mute {
                    let mut post = Vec::with_capacity(c.full.len());
                    post.extend(live().map(|((&x, &db), p)| {
                        let eq = if s.bypass { 0.0 } else { p[1] };
                        at(x, db as f64 + eq + c.pre)
                    }));
                    under.add(Shape::line(
                        post,
                        Stroke::new(1.0, INK.gamma_multiply(0.55)),
                    ));
                }
            }
            // clipped to the graph: curves past ±15 dB leave it instead of running along its edge
            ui.painter_at(r).add(Shape::Mesh(
                self.plot
                    .get(key, || plot_mesh(r, ppp, curves, s, selected)),
            ));
            for (i, b) in self.s.bands.iter().enumerate() {
                let Some(p) = handle(b) else {
                    continue;
                };
                let c = if b.on { band_color(i) } else { INK_DIM };
                let radius = if selected == Some(i) { 9.0 } else { 6.0 };
                // hollow = band off
                if b.on {
                    painter.circle_filled(p, radius + 2.0, WELL);
                    painter.circle_filled(p, radius, c);
                } else {
                    painter.circle_stroke(p, radius, Stroke::new(1.0, c));
                }
                // fixed pixel gap, so labels clear the dots on a short graph
                painter.text(
                    p - Vec2::new(0.0, 15.0),
                    Align2::CENTER_CENTER,
                    BAND_NUMBERS[i],
                    mono(11.5),
                    c,
                );
            }
            if let Some(p) = resp.hover_pos() {
                painter.text(
                    r.right_top() + Vec2::new(-6.0, 4.0),
                    Align2::RIGHT_TOP,
                    format!("{:.0} Hz  {:+.1} dB", freq_of_x(r, p.x), db_of_y(r, p.y)),
                    mono(11.0),
                    INK,
                );
            }
        });
        if scroll_q {
            // the wheel edits Q here; don't let the page scroll too
            ui.ctx().input_mut(|i| i.smooth_scroll_delta = Vec2::ZERO);
        }
        changed
    }

    /// One chip per band: click selects it for the editor below, its number switches it. Returns true if the EQ changed.
    fn band_chips(&mut self, ui: &mut egui::Ui) -> bool {
        const GAP: f32 = 6.0;
        let mut changed = false;
        let n = eq::N_BANDS as f32;
        let size = Vec2::new((ui.available_width() - GAP * (n - 1.0)) / n, 64.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = GAP;
            for (i, b) in self.s.bands.iter_mut().enumerate() {
                let (r, resp) = ui.allocate_exact_size(size, Sense::click());
                let dot = r.left_top() + Vec2::splat(18.0);
                let switch = ui
                    .interact(
                        Rect::from_center_size(dot, Vec2::splat(28.0)),
                        resp.id.with("on"),
                        Sense::click(),
                    )
                    .on_hover_text("Switch this band on or off");
                let name = format!("Band {} {}", i + 1, b.kind.label());
                switch.widget_info(|| {
                    egui::WidgetInfo::selected(egui::Role::CheckBox, true, b.on, &name)
                });
                let selected = self.selected == Some(i);
                resp.widget_info(|| {
                    egui::WidgetInfo::selected(egui::Role::Button, true, selected, &name)
                });
                if switch.clicked() {
                    b.on = !b.on;
                    changed = true;
                }
                if switch.clicked() || resp.clicked() {
                    self.selected = Some(i);
                }

                let color = band_color(i);
                let p = ui.painter();
                let fill = if resp.hovered() || switch.hovered() {
                    Color32::from_rgb(0x2a, 0x2d, 0x35)
                } else {
                    RAISED
                };
                p.rect_filled(r, 8.0, fill);
                if self.selected == Some(i) {
                    p.rect_stroke(r, 8.0, Stroke::new(1.5, color), egui::StrokeKind::Inside);
                }
                // hollow = band off, as on the graph
                let num = if b.on {
                    p.circle_filled(dot, 9.5, color);
                    BG
                } else {
                    p.circle_stroke(dot, 9.0, Stroke::new(1.0, OFF));
                    INK_DIM
                };
                p.text(
                    dot,
                    Align2::CENTER_CENTER,
                    BAND_NUMBERS[i],
                    strong(13.0),
                    num,
                );
                let ink = if b.on { INK } else { INK_DIM };
                let glyph =
                    Rect::from_center_size(pos2(r.right() - 24.0, dot.y), Vec2::new(28.0, 14.0));
                p.add(kind_glyph(b, glyph, if b.on { color } else { OFF }));
                let line = |y: f32, text: String, ink: Color32| {
                    let at = pos2(r.left() + 9.0, r.top() + y);
                    p.text(at, Align2::LEFT_CENTER, text, mono(11.5), ink);
                };
                line(38.0, format!("{} Hz", freq_text(b.freq)), ink);
                if b.kind.has_gain() {
                    line(53.0, format!("{:+.1} dB", b.gain), INK_DIM);
                } else {
                    line(53.0, format!("Q {:.2}", b.q), INK_DIM);
                }
            }
        });
        changed
    }

    /// Filter type, frequency, gain and Q of the selected band. Returns true if the EQ changed.
    fn band_editor(&mut self, ui: &mut egui::Ui) -> bool {
        let fs = self.s.samplerate as f64;
        let selected = self.selected;
        let bands = &mut self.s.bands;
        let mut changed = false;
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.set_height(56.0);
            let Some(i) = selected else {
                ui.centered_and_justified(|ui| {
                    ui.label(
                        RichText::new("Click a band to edit it, or drag its dot on the graph")
                            .color(INK_DIM),
                    );
                });
                return;
            };
            let b = &mut bands[i];
            ui.columns(4, |c| {
                let ui = &mut c[0];
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("Band {}", i + 1))
                            .font(strong(15.0))
                            .color(band_color(i)),
                    );
                    changed |= ui
                        .checkbox(&mut b.on, "On")
                        .on_hover_text("Off bands are left out of the engine config")
                        .changed();
                });
                egui::ComboBox::from_id_salt("kind")
                    .width(ui.available_width())
                    .selected_text(b.kind.label())
                    .show_ui(ui, |ui| {
                        for k in Kind::ALL {
                            changed |= ui
                                .selectable_value(&mut b.kind, k, k.label())
                                .on_hover_text(kind_tooltip(k))
                                .changed();
                        }
                    })
                    .response
                    .on_hover_text(kind_tooltip(b.kind));

                let speed = b.freq * 0.005;
                let range = eq::FREQ_MIN..=eq::freq_max(fs);
                if knob(
                    &mut c[1],
                    "Frequency",
                    "Center or corner frequency (drag, or double-click the number to type)",
                    &mut b.freq,
                    range.clone(),
                    true,
                    |v| {
                        v.speed(speed)
                            .suffix(" Hz")
                            .custom_formatter(|f, _| freq_text(f))
                    },
                ) {
                    b.freq = (b.freq * 10.0).round() / 10.0;
                    changed = true;
                }
                c[2].add_enabled_ui(b.kind.has_gain(), |ui| {
                    if knob(
                        ui,
                        "Gain",
                        "Boost or cut (-24 to +12 dB); pass filters have none",
                        &mut b.gain,
                        eq::GAIN_MIN..=eq::GAIN_MAX,
                        false,
                        |v| v.speed(0.05).suffix(" dB").max_decimals(1),
                    ) {
                        b.gain = (b.gain * 10.0).round() / 10.0;
                        changed = true;
                    }
                });
                if knob(
                    &mut c[3],
                    "Q",
                    "Filter width: low = wide, high = narrow. Scrolling over the graph changes it too.",
                    &mut b.q,
                    eq::Q_MIN..=eq::Q_MAX,
                    true,
                    |v| v.speed(0.01).max_decimals(2),
                ) {
                    b.q = (b.q * 100.0).round() / 100.0;
                    changed = true;
                }
            });
        });
        changed
    }
}

/// A caption and an editable number over a full-width slider for the same value. Returns true if it changed.
fn knob(
    ui: &mut egui::Ui,
    label: &str,
    tip: &str,
    value: &mut f64,
    range: std::ops::RangeInclusive<f64>,
    log: bool,
    number: impl for<'a> FnOnce(egui::DragValue<'a>) -> egui::DragValue<'a>,
) -> bool {
    let mut changed = false;
    let name = ui.horizontal(|ui| {
        // a number with a unit is taller than one without
        ui.set_min_height(27.0);
        let name = ui.label(cap(label)).id;
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            changed |= ui
                .add(number(
                    // showing a value must not change it: a lower sample rate shrinks the range for a while
                    egui::DragValue::new(value)
                        .range(range.clone())
                        .clamp_existing_to_range(false),
                ))
                .labelled_by(name)
                .on_hover_text(tip)
                .changed();
        });
        name
    });
    ui.spacing_mut().slider_width = ui.available_width();
    changed
        | ui.add(
            egui::Slider::new(value, range)
                .logarithmic(log)
                .clamping(egui::SliderClamping::Edits)
                .show_value(false),
        )
        .labelled_by(name.inner)
        .on_hover_text(tip)
        .changed()
}

/// Precomputed normalized `(x, y)` unit curves for each `(Kind, cut)`, avoiding 168 biquad evals per frame.
fn kind_glyph_unit(kind: Kind, cut: bool) -> &'static [[f32; 2]; 21] {
    static TABLE: OnceLock<[[[f32; 2]; 21]; 10]> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        std::array::from_fn(|slot| {
            let k = Kind::ALL[slot / 2];
            let is_cut = slot % 2 == 1;
            let shape = Band {
                on: true,
                kind: k,
                freq: 632.0,
                gain: if is_cut { -12.0 } else { 12.0 },
                q: if k == Kind::Peaking { 1.4 } else { 0.7 },
            };
            std::array::from_fn(|i| {
                let x = i as f32 / 20.0;
                let f = F_MIN * (F_MAX / F_MIN).powf(x as f64);
                let db = eq::band_db_at(&shape, 48000.0, f);
                [x, (db as f32 / 12.0).clamp(-1.0, 1.0)]
            })
        })
    });
    let idx = match kind {
        Kind::Peaking => 0,
        Kind::Lowshelf => 1,
        Kind::Highshelf => 2,
        Kind::Lowpass => 3,
        Kind::Highpass => 4,
    };
    &table[idx * 2 + usize::from(cut)]
}

/// The filter type as a tiny response curve in `r`, drawn as a cut when the band cuts.
fn kind_glyph(b: &Band, r: Rect, color: Color32) -> Shape {
    let unit = kind_glyph_unit(b.kind, b.gain < 0.0);
    let mut points = Vec::with_capacity(unit.len());
    let (left, w, cy, hh) = (r.left(), r.width(), r.center().y, r.height() * 0.5);
    for &[x, y] in unit {
        points.push(pos2(left + x * w, cy - y * hh));
    }
    Shape::line(points, Stroke::new(1.5, color))
}

/// A band frequency with one decimal below 1 kHz where it matters, whole Hz above.
fn freq_text(f: f64) -> String {
    if f < 1000.0 && f.fract().abs() >= 0.05 {
        format!("{f:.1}")
    } else {
        format!("{f:.0}")
    }
}

fn db_text(db: f32) -> String {
    if db < -100.0 {
        "-inf".into()
    } else {
        format!("{db:.1}")
    }
}

/// (peak, RMS) dBFS readout for one side: the louder of L and R, -1000 (shown as -inf) with no channels.
fn readout(peaks: &[f32], rms: &[f32]) -> (f32, f32) {
    let (mut max_peak, mut max_rms) = (f32::NEG_INFINITY, f32::NEG_INFINITY);
    for ch in 0..2 {
        let peak = peaks.get(ch).copied().unwrap_or(-1000.0);
        let level = rms.get(ch).copied().unwrap_or(-1000.0).min(peak);
        (max_peak, max_rms) = (max_peak.max(peak), max_rms.max(level));
    }
    (max_peak, max_rms)
}

/// Whether the shown dBFS numbers should take the `live` ones: every READOUT_EVERY, and at once when a value
/// enters or leaves -inf so silence and the start of audio show without delay.
fn readout_due(shown: &[(f32, f32); 2], live: &[(f32, f32); 2], since: Duration) -> bool {
    let silent = |v: &[(f32, f32); 2]| v.map(|(p, r)| (p < -100.0, r < -100.0));
    since >= READOUT_EVERY || silent(shown) != silent(live)
}

/// The zone colour at `db` dBFS.
fn zone(db: f32) -> Color32 {
    ZONES.iter().find(|z| db < z.1).map_or(ERR, |z| z.2)
}

/// Fills each zone where it overlaps [from, to] dBFS; `span` is the meter's rect for a dB range.
fn fill_zones(
    p: &egui::Painter,
    span: impl Fn(f32, f32) -> Rect,
    from: f32,
    to: f32,
    strength: f32,
) {
    for (lo, hi, color) in ZONES {
        let (a, b) = (from.max(lo), to.min(hi));
        if a < b {
            p.rect_filled(span(a, b), 0.0, color.gamma_multiply(strength));
        }
    }
}

const IN_TIP: &str = "Pre-EQ capture level from the process tap. Solid bar: RMS. Bright segment: Peak. Tick: 2 s \
                      Peak Hold. P/R: Peak and RMS (dBFS). Stuck at -inf? Grant Audio Capture permission.";
const OUT_TIP: &str = "Post-EQ playback level sent to the DAC. Solid bar: RMS. Bright segment: Peak. Tick: 2 s \
                       Peak Hold. P/R: Peak and RMS (dBFS). Amber above -6 dBFS, red above -2 dBFS.";

/// L/R meters for capture and playback over -60..0 dBFS: dim RMS bar, bright peak segment, peak-hold tick, and
/// the side's (peak, RMS) readout.
fn meters(
    ui: &mut egui::Ui,
    height: f32,
    sides: [(&[f32], &[f32], &PeakHold); 2],
    readouts: [(f32, f32); 2],
) {
    let (gap, scale_w, pair_gap) = (3.0, 22.0, 10.0);
    let pair_w = ((ui.available_width() - scale_w - pair_gap) / 2.0).max(30.0);
    let bar_w = (pair_w - gap) / 2.0;
    let (rect, _) = ui.allocate_exact_size(
        Vec2::new(scale_w + pair_w * 2.0 + pair_gap, height),
        Sense::hover(),
    );
    let p = ui.painter_at(rect);
    let (top, bot) = (rect.top() + METER_HEAD, rect.bottom() - METER_FOOT);
    let y_of = |db: f32| bot - (db.clamp(-60.0, 0.0) + 60.0) / 60.0 * (bot - top);
    for (db, label) in METER_SCALE {
        p.text(
            egui::pos2(rect.left() + scale_w - 6.0, y_of(db)),
            Align2::RIGHT_CENTER,
            label,
            mono(9.5),
            INK_DIM,
        );
    }
    for (k, (label, (peaks, rms, hold))) in ["IN", "OUT"].into_iter().zip(sides).enumerate() {
        let (max_peak, max_rms) = readouts[k];
        let x0 = rect.left() + scale_w + k as f32 * (pair_w + pair_gap);
        let mid = x0 + pair_w / 2.0;
        let tip = if k == 0 { IN_TIP } else { OUT_TIP };
        let pair = egui::Rect::from_min_max(
            egui::pos2(x0, rect.top()),
            egui::pos2(x0 + pair_w, rect.bottom()),
        );
        ui.interact(pair, ui.scope_id().with(("meter", k)), Sense::hover())
            .on_hover_text(tip);
        p.text(
            egui::pos2(mid, rect.top()),
            Align2::CENTER_TOP,
            label,
            strong(11.5),
            INK_DIM,
        );
        // an idle engine reports no channels; the bars just stay dark
        for ch in 0..2 {
            let peak = peaks.get(ch).copied().unwrap_or(-1000.0);
            let level = rms.get(ch).copied().unwrap_or(-1000.0).min(peak);
            let x = x0 + ch as f32 * (bar_w + gap);
            let span = |lo: f32, hi: f32| {
                egui::Rect::from_min_max(egui::pos2(x, y_of(hi)), egui::pos2(x + bar_w, y_of(lo)))
            };
            p.rect_filled(span(-60.0, 0.0), 1.0, RAISED);
            fill_zones(&p, span, -60.0, level, 0.55);
            fill_zones(&p, span, level.max(-60.0), peak, 1.0);
            let held = hold.get(ch);
            if held > -60.0 {
                p.hline(x..=x + bar_w, y_of(held), Stroke::new(2.0, zone(held)));
            }
        }
        for (row, (tag, db)) in [("P", max_peak), ("R", max_rms)].into_iter().enumerate() {
            p.text(
                egui::pos2(mid, bot + 4.0 + row as f32 * 13.0),
                Align2::CENTER_TOP,
                format!("{tag} {:>5}", db_text(db)),
                mono(9.5),
                if row == 0 { INK } else { INK_DIM },
            );
        }
    }
}

fn device_combo(
    ui: &mut egui::Ui,
    id: &str,
    value: &mut String,
    options: &[String],
    width: f32,
    tip: &str,
) -> bool {
    let mut changed = false;
    egui::ComboBox::from_id_salt(id)
        .width(width)
        .selected_text(value.as_str())
        .show_ui(ui, |ui| {
            for o in options {
                changed |= ui.selectable_value(value, o.clone(), o).changed();
            }
        })
        .response
        .on_hover_text(tip);
    changed
}

/// Measured capture rate differing from the configured rate by more than 1% means the devices disagree.
fn rate_mismatch(measured: u32, configured: u32) -> bool {
    measured.abs_diff(configured) > configured / 100
}

/// Lamp colour and text for the engine's state; `running` is false until Start and after Stop.
fn engine_state(st: &Status, running: bool) -> (Color32, &str) {
    match (st.connected, st.state.as_str()) {
        (false, _) => (OFF, "Starting…"),
        (true, "Running") => (OK, "Running"),
        (true, _) if !running => (OFF, "Stopped"),
        (true, "Starting") => (WARN, "Starting…"),
        (true, s) => (WARN, s),
    }
}

/// The engine's error, else the error it stopped with; camilladsp keeps that one after Stop.
fn engine_error(st: &Status, running: bool) -> Option<String> {
    if !st.error.is_empty() {
        Some(st.error.clone())
    } else if running && engine::is_error_stop(&st.stop_reason) && st.state != "Running" {
        Some(format!("stopped: {}", st.stop_reason))
    } else {
        None
    }
}

/// Why START is disabled, or None when it can run.
fn start_disabled_reason(
    connected: bool,
    playback: &str,
    tcc_granted: bool,
) -> Option<&'static str> {
    if !tcc_granted {
        Some("Grant Audio Capture permission first")
    } else if !connected {
        Some("Waiting for the engine to start")
    } else if playback.is_empty() {
        Some("Select an output device in Settings first")
    } else {
        None
    }
}

/// A fresh, unmodified press of `key`: held-key repeats and Cmd/Ctrl/Alt/Shift chords don't count.
fn shortcut(events: &[egui::Event], key: egui::Key) -> bool {
    events.iter().any(|e| {
        matches!(e, egui::Event::Key { key: k, pressed: true, repeat: false, modifiers, .. }
            if *k == key && modifiers.is_none())
    })
}

/// Cmd+Z is Some(false) for undo, Shift+Cmd+Z Some(true) for redo; holding the keys repeats.
fn undo_shortcut(events: &[egui::Event]) -> Option<bool> {
    events.iter().find_map(|e| match e {
        egui::Event::Key {
            key: egui::Key::Z,
            pressed: true,
            modifiers,
            ..
        } if modifiers.command && !modifiers.alt => Some(modifiers.shift),
        _ => None,
    })
}

/// Cmd+W or Cmd+Q (fresh press): hides the window; only the menu bar Quit exits.
fn hide_shortcut(events: &[egui::Event]) -> bool {
    events.iter().any(|e| {
        matches!(e, egui::Event::Key { key: egui::Key::W | egui::Key::Q, pressed: true, repeat: false, modifiers, .. }
            if modifiers.command)
    })
}

impl Shared {
    fn idle_repaint_delay(&self) -> Duration {
        let debounce = [self.dirty_eq, self.dirty_save]
            .into_iter()
            .flatten()
            .map(|t| Duration::from_millis(100).saturating_sub(t.elapsed()))
            .min();
        if let Some(d) = debounce {
            return d.max(Duration::from_millis(16));
        }
        // engine thread wakes us immediately on status/audio changes; otherwise only refresh usage/TCC/rate every 2 s
        self.usage
            .next_sample_in()
            .clamp(Duration::from_millis(100), usage::EVERY)
    }

    fn frame(&mut self, ui: &mut egui::Ui) {
        let mut st = std::mem::take(&mut self.status_buf);
        self.tick_into(&mut st);
        let mut changed = false;

        let ctx = ui.ctx().clone();
        if !ctx.egui_wants_keyboard_input() {
            let (b, m, undo) = ctx.input(|i| {
                (
                    shortcut(&i.events, egui::Key::B),
                    shortcut(&i.events, egui::Key::M),
                    undo_shortcut(&i.events),
                )
            });
            if let Some(redo) = undo {
                self.undo(redo);
            }
            if b {
                self.toggle_bypass();
            }
            if m {
                self.toggle_mute();
            }
        }

        let dt = self.hold_tick.elapsed().as_secs_f32();
        self.hold_tick = Instant::now();
        self.hold[0].update(&st.capture_peak, dt);
        self.hold[1].update(&st.playback_peak, dt);
        let follow = |shown: &mut Vec<f32>, live: &[f32]| {
            shown.resize(live.len(), f32::NEG_INFINITY);
            for (s, &l) in shown.iter_mut().zip(live) {
                *s = ballistic(*s, l, dt);
            }
        };
        follow(&mut self.bars[0].0, &st.capture_peak);
        follow(&mut self.bars[0].1, &st.capture_rms);
        follow(&mut self.bars[1].0, &st.playback_peak);
        follow(&mut self.bars[1].1, &st.playback_rms);
        let live = [
            readout(&self.bars[0].0, &self.bars[0].1),
            readout(&self.bars[1].0, &self.bars[1].1),
        ];
        if readout_due(&self.readout, &live, self.readout_at.elapsed()) {
            (self.readout, self.readout_at) = (live, Instant::now());
        }
        let scope = self.s.analyzer && self.mode == ViewMode::Full;
        if scope && let Some(e) = &self.engine {
            let points = &self.curves.get(&self.s).full;
            self.analyzer.update(&e.spectrum, points, dt);
        }
        // smooth meters while something is on them (and let a stopped spectrum finish decaying);
        // otherwise sleep until the next 2 s usage sample or an immediate wake from the engine thread
        let moving = self
            .bars
            .iter()
            .any(|(peaks, _)| peaks.iter().any(|&p| p > -60.0))
            || self.hold.iter().any(PeakHold::active);
        let animate = self.window_visible
            && (scope && self.analyzer.moving()
                || moving && self.running && st.connected && st.state == "Running");

        if self.mode == ViewMode::Popover {
            self.popover_ui(ui, &st);
            self.flush();
            repaint(&ctx, animate, self.idle_repaint_delay());
            self.status_buf = st;
            return;
        }

        egui::Panel::top("bar")
            .frame(
                Frame::new()
                    .fill(RAISED)
                    .inner_margin(Margin::symmetric(14, 10)),
            )
            .show(ui, |ui| self.header(ui, &st));
        egui::Panel::right("io")
            .resizable(false)
            .exact_size(164.0)
            .frame(Frame::new().fill(BG).inner_margin(Margin {
                left: 0,
                right: 12,
                top: 12,
                bottom: 12,
            }))
            .show_separator_line(false)
            .show(ui, |ui| changed |= self.io_strip(ui, &st));
        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG).inner_margin(Margin::same(12)))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                // scrolls only when warnings or a zoomed-in window leave too little room
                egui::ScrollArea::vertical().show(ui, |ui| {
                    changed |= self.toolbar(ui);
                    if !self.note.is_empty() {
                        ui.label(RichText::new(&self.note).small().weak());
                    }
                    // the graph takes whatever height the band rows leave
                    let plot_h = (ui.available_height() - 172.0).max(150.0);
                    changed |= self.curve(ui, plot_h);
                    changed |= self.band_chips(ui);
                    changed |= self.band_editor(ui);
                });
            });

        let mut open = self.show_settings;
        egui::Window::new("Settings")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .pivot(Align2::CENTER_CENTER)
            .default_pos(ctx.content_rect().center())
            .default_width(480.0)
            .show(&ctx, |ui| changed |= self.setup(ui, &st));
        self.show_settings = open;

        // EqAPO import window
        if let Some(text) = &mut self.import_text {
            let mut open = true;
            let mut done = false;
            egui::Window::new("Import EqAPO filters")
                .open(&mut open)
                .default_width(520.0)
                .show(&ctx, |ui| {
                    ui.label("Paste Equalizer APO filter text here:");
                    ui.add(
                        egui::TextEdit::multiline(text)
                            .desired_rows(12)
                            .code_editor()
                            .desired_width(f32::INFINITY),
                    );
                    let (mut bands, preamp) = eq::parse_apo(text);
                    let more = if bands.iter().filter(|b| b.on).count() > eq::N_BANDS {
                        " — only the first 8 are used"
                    } else {
                        ""
                    };
                    ui.label(format!("{} filters found{more}", bands.len()));
                    if let Some(w) = eq::apo_warning(text) {
                        ui.colored_label(WARN, w);
                    }
                    if ui
                        .add_enabled(!bands.is_empty(), egui::Button::new("Replace EQ"))
                        .clicked()
                    {
                        eq::fit_bands(&mut bands);
                        self.s.bands = bands;
                        if let Some(p) = preamp {
                            self.s.auto_preamp = false;
                            self.s.preamp = p.min(0.0);
                        }
                        self.selected = None;
                        done = true;
                    }
                });
            if done {
                changed = true;
            }
            if done || !open {
                self.import_text = None;
            }
        }

        egui::Window::new("Troubleshooting")
            .open(&mut self.show_help)
            .default_size([540.0, 520.0])
            .show(&ctx, |ui| {
                // leave room for the folder button below the scrolled guide
                egui::ScrollArea::vertical()
                    .max_height(ui.available_height() - 34.0)
                    .show(ui, |ui| {
                        for (title, lines) in help::SECTIONS {
                            ui.label(RichText::new(*title).font(strong(14.5)).color(ACCENT));
                            for line in *lines {
                                match help::code(line) {
                                    Some(c) => ui.label(RichText::new(c).monospace().color(INK)),
                                    None => ui.label(format!("- {line}")),
                                };
                            }
                            ui.add_space(8.0);
                        }
                    });
                ui.separator();
                if ui
                    .button("Open log folder")
                    .on_hover_text("Show camilladsp.log and settings.json in Finder")
                    .clicked()
                    && let Err(e) = Command::new("open").arg(data_dir()).status()
                {
                    self.note = format!("open failed: {e}");
                }
            });

        if changed {
            self.touch();
        }
        self.flush();
        repaint(&ctx, animate, self.idle_repaint_delay());
        self.status_buf = st;
    }

    /// The compact menu bar popover: status, quick fixes, mini curve, meters, presets and the main toggles.
    fn popover_ui(&mut self, ui: &mut egui::Ui, st: &Status) {
        let ctx = ui.ctx().clone();
        let frame = Frame::new()
            .fill(BG)
            .stroke(Stroke::new(1.0, LINE))
            .inner_margin(Margin::same(12));
        let margin = frame.total_margin().sum().y;
        let (body_h, footer_h) = egui::CentralPanel::default()
            .frame(frame)
            .show(ui, |ui| {
                let footer_h = egui::Panel::bottom("pop_footer")
                    .frame(Frame::new())
                    .resizable(false)
                    .show_separator_line(false)
                    .show(ui, |ui| self.popover_footer(ui, st, &ctx))
                    .response
                    .rect
                    .height();
                let body_h = egui::CentralPanel::default()
                    .frame(Frame::new())
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 8.0;
                                self.popover_rows(ui, st, &ctx);
                            })
                            .content_size
                            .y
                    })
                    .inner;
                (body_h, footer_h)
            })
            .inner;
        // the window follows the content, so warnings never push rows out of view; skipped once a button switched to Full
        let want = (body_h + footer_h + margin)
            .ceil()
            .min(pop_max_h(ctx.zoom_factor()));
        if self.mode == ViewMode::Popover && (want - ctx.content_rect().height()).abs() > 1.0 {
            self.pop_h = want;
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::new(POP_W, want)));
        }
    }

    fn popover_rows(&mut self, ui: &mut egui::Ui, st: &Status, ctx: &egui::Context) {
        ui.horizontal_wrapped(|ui| {
            let (lamp, state) = engine_state(st, self.running);
            let (r, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
            ui.painter().circle_filled(r.center(), 4.0, lamp);
            ui.label(RichText::new(state).font(strong(14.5)).color(INK));
            let mut parts: Vec<(String, Color32)> = Vec::new();
            if st.connected {
                if let Some(rate) = st.capture_rate {
                    let c = if rate_mismatch(rate, self.s.samplerate) {
                        WARN
                    } else {
                        INK_DIM
                    };
                    parts.push((format!("{rate} Hz"), c));
                }
                if let Some(level) = st.buffer_level {
                    parts.push((format!("buf {level}"), INK_DIM));
                }
                if st.underruns > 0 {
                    parts.push((format!("underruns {}", st.underruns), INK_DIM));
                }
            }
            let mut job = egui::text::LayoutJob::default();
            for (i, (text, color)) in parts.iter().enumerate() {
                let fmt = |c| egui::TextFormat::simple(mono(11.5), c);
                if i > 0 {
                    job.append(" · ", 0.0, fmt(INK_DIM));
                }
                job.append(text, 0.0, fmt(*color));
            }
            if !job.is_empty() {
                ui.label(job);
            }
        });
        self.tcc_banner(ui);
        if let Some(hint) = self.virtual_output_hint() {
            ui.label(RichText::new(hint).small().color(WARN));
        }
        if let Some(e) = engine_error(st, self.running) {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(e).small().color(ERR));
                if ui
                    .small_button("Help")
                    .on_hover_text("Open the quick-fix guide")
                    .clicked()
                {
                    self.open_full(ctx, true);
                }
            });
        }
        if let Some(w) = self.io_warning() {
            ui.label(RichText::new(w).small().color(WARN));
        }
        if !self.note.is_empty() {
            ui.label(RichText::new(&self.note).small().weak());
        }

        let (mut bypass, mut mute) = (false, false);
        ui.columns(2, |c| {
            let size = Vec2::new(c[0].available_width(), 34.0);
            bypass = c[0]
                .vertical_centered_justified(|ui| ui.add(eq_button(self.s.bypass, size)))
                .inner
                .on_hover_text(EQ_TIP)
                .clicked();
            let m = mute_button(self.s.mute, size);
            mute = c[1]
                .vertical_centered_justified(|ui| ui.add(m))
                .inner
                .on_hover_text(MUTE_TIP)
                .clicked();
        });
        if bypass {
            self.toggle_bypass();
        }
        if mute {
            self.toggle_mute();
        }

        let names: Vec<String> = self.s.presets.keys().cloned().collect();
        if names.is_empty() {
            ui.label(
                RichText::new("No presets yet — save one in Full EQ")
                    .small()
                    .weak(),
            );
        } else {
            let modified = self.s.preset_modified();
            let mut pick = None;
            ui.horizontal_wrapped(|ui| {
                for n in &names {
                    let active = *n == self.s.preset;
                    let text = if active && modified {
                        format!("{n} *")
                    } else {
                        n.clone()
                    };
                    let mut b = egui::Button::new(RichText::new(text).color(if active {
                        ACCENT
                    } else {
                        INK
                    }))
                    .corner_radius(10)
                    .truncate();
                    if active {
                        b = b.fill(ACCENT_DIM).stroke(Stroke::new(1.0, ACCENT));
                    }
                    if ui.add(b).on_hover_text("Load this preset").clicked() {
                        pick = Some(n.clone());
                    }
                }
            });
            if let Some(n) = pick {
                self.load_named_preset(&n);
            }
        }

        Frame::new()
            .fill(WELL)
            .corner_radius(8)
            .inner_margin(Margin::same(6))
            .show(ui, |ui| {
                mini_curve(ui, &self.s, &mut self.curves, &mut self.mini_plot)
            });

        hmeter(
            ui,
            "IN",
            &self.bars[0].0,
            &self.bars[0].1,
            &self.hold[0],
            self.readout[0].0,
        );
        hmeter(
            ui,
            "OUT",
            &self.bars[1].0,
            &self.bars[1].1,
            &self.hold[1],
            self.readout[1].0,
        );
        self.clip_counter(ui, st);

        let tip = format!("{USAGE_TIP}\n{}", self.usage.app_line());
        ui.columns(3, |c| {
            for (ui, (name, value, fill)) in c.iter_mut().zip(self.usage.gauges()) {
                let fill = *fill;
                Frame::new()
                    .fill(RAISED)
                    .corner_radius(8)
                    .inner_margin(Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.set_width(ui.available_width());
                        ui.label(cap(name));
                        ui.label(RichText::new(value.as_str()).font(mono(12.5)).color(INK));
                        let (bar, _) = ui.allocate_exact_size(
                            Vec2::new(ui.available_width(), 3.0),
                            Sense::hover(),
                        );
                        let lit = Rect::from_min_size(bar.min, Vec2::new(bar.width() * fill, 3.0));
                        ui.painter().rect_filled(bar, 1.0, WELL);
                        ui.painter()
                            .rect_filled(lit, 1.0, if fill >= 0.9 { ERR } else { INK });
                    })
                    .response
                    .on_hover_text(&tip);
            }
        });

        let picked = ui.horizontal(|ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
            ui.label("Output");
            let outs: Vec<String> = st
                .playback_devices
                .iter()
                .filter(|d| !is_virtual(d))
                .cloned()
                .collect();
            let w = ui.available_width();
            device_combo(
                ui,
                "pop_pb",
                &mut self.s.playback,
                &outs,
                w,
                "Real output that plays the EQ'd audio (speakers, headphones or DAC)",
            )
        });
        if picked.inner {
            self.pick_output();
        }
    }

    /// Start/Stop, Full EQ, Troubleshooting and Quit, pinned under the scrolling rows.
    fn popover_footer(&mut self, ui: &mut egui::Ui, st: &Status, ctx: &egui::Context) {
        ui.separator();
        ui.horizontal(|ui| {
            let start = egui::Button::new(RichText::new("Start").color(BG)).fill(ACCENT);
            self.start_stop(ui, st, start, egui::Button::new("Stop"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .button("Quit")
                    .on_hover_text("Save, stop the engine and remove the tap")
                    .clicked()
                {
                    self.quit();
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                if ui.button("?").on_hover_text("Troubleshooting").clicked() {
                    self.open_full(ctx, true);
                }
                if ui
                    .button("Full EQ ↗")
                    .on_hover_text("Open the full editor")
                    .clicked()
                {
                    self.open_full(ctx, false);
                }
            });
        });
    }
}

/// Compact response curve, 20 Hz..20 kHz over ±15 dB: amber wash to 0 dB and line, grey when bypassed.
fn mini_curve(
    ui: &mut egui::Ui,
    s: &Settings,
    curves: &mut CurveCache,
    cache: &mut PlotCache<MiniKey>,
) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 64.0), Sense::hover());
    let ppp = ui.ctx().pixels_per_point();
    let c = curves.get(s);
    let key = (rect_bits(rect), ppp.to_bits(), c.version, s.bypass);
    let mesh = cache.get(key, || {
        let zero = y_of_db(rect, 0.0);
        let pts: Vec<Pos2> = c
            .mini
            .iter()
            .map(|q| curve_pos(rect, norm_x(q[0]), q[1]))
            .collect();
        let color = if s.bypass { OFF } else { ACCENT };
        tessellate(
            ppp,
            [
                Shape::hline(rect.x_range(), zero, Stroke::new(1.0, LINE)),
                Shape::mesh(wash(&pts, zero, color.gamma_multiply(0.16))),
                Shape::line(pts, Stroke::new(1.5, color)),
            ],
        )
    });
    ui.painter_at(rect).add(Shape::Mesh(mesh));
}

/// One horizontal -60..0 dBFS bar: dim RMS, bright peak, 2 px peak-hold tick and `peak_readout`, each the max across L/R.
fn hmeter(
    ui: &mut egui::Ui,
    label: &str,
    peaks: &[f32],
    rms: &[f32],
    hold: &PeakHold,
    peak_readout: f32,
) {
    // L/R only, like the hold tick and the readout
    let max = |v: &[f32]| v.iter().take(2).copied().fold(-1000.0f32, f32::max);
    let peak = max(peaks);
    let level = max(rms).min(peak);
    let held = hold.get(0).max(hold.get(1));
    let (rect, resp) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 14.0), Sense::hover());
    resp.on_hover_text(
        "Max across L/R, each value on its own: dim bar RMS, bright bar Peak, tick 2 s Peak Hold, \
         number Peak dBFS.",
    );
    let p = ui.painter_at(rect);
    let bar = egui::Rect::from_min_max(
        egui::pos2(rect.left() + 32.0, rect.top() + 2.0),
        egui::pos2(rect.right() - 46.0, rect.bottom() - 2.0),
    );
    let x_of = |db: f32| bar.left() + (db.clamp(-60.0, 0.0) + 60.0) / 60.0 * bar.width();
    p.text(
        egui::pos2(rect.left(), rect.center().y),
        Align2::LEFT_CENTER,
        label,
        strong(11.5),
        INK_DIM,
    );
    p.rect_filled(bar, 1.0, RAISED);
    let span = |lo: f32, hi: f32| egui::Rect::from_x_y_ranges(x_of(lo)..=x_of(hi), bar.y_range());
    fill_zones(&p, span, -60.0, level, 0.55);
    fill_zones(&p, span, level.max(-60.0), peak, 1.0);
    if held > -60.0 {
        p.vline(x_of(held), bar.y_range(), Stroke::new(2.0, zone(held)));
    }
    p.text(
        egui::pos2(rect.right(), rect.center().y),
        Align2::RIGHT_CENTER,
        db_text(peak_readout),
        mono(11.0),
        INK,
    );
}

/// Whether a popover should be dismissed for losing focus; never within the grace period, where macOS
/// activation can blur and refocus it.
fn popover_lost_focus(focused: bool, since_open: Duration) -> bool {
    !focused && since_open >= POPOVER_GRACE
}

/// When an unfocused popover is still inside its grace period, how long until it must be checked again.
fn popover_recheck_in(focused: bool, since_open: Duration) -> Option<Duration> {
    (!focused && since_open < POPOVER_GRACE).then(|| POPOVER_GRACE - since_open)
}

/// Next frame in ANIMATE_FRAME while meters/spectrum animate, else `idle_wait` (woken sooner on input or engine events).
fn repaint(ctx: &egui::Context, animate: bool, idle_wait: Duration) {
    if animate {
        ctx.request_repaint_after(ANIMATE_FRAME);
    } else {
        ctx.request_repaint_after(idle_wait);
    }
}

struct App {
    sh: Arc<Mutex<Shared>>,
    /// eframe shows the window after its first frame regardless of the builder, so a hidden start hides it again.
    hide_first: bool,
}

impl eframe::App for App {
    /// Also runs while the window is occluded or minimized, where eframe skips `ui` but still honours CancelClose.
    /// Keys stay in `ui`: a logic-only pass leaves them for the next ui pass, so handling them here would repeat.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let mut sh = self.sh.lock().unwrap();
        let (close, focused, visible) = ctx.input(|i| {
            (
                i.viewport().close_requested(),
                i.viewport().focused.unwrap_or(true),
                i.viewport().visible().unwrap_or(true),
            )
        });
        // the poll rate follows in this pass's `ui`, or on the menu bar timer when eframe skips it
        sh.covered = !visible;
        sh.ui_awake
            .store(sh.window_visible && visible, Ordering::Relaxed);
        let to_tray = close && sh.has_tray && !sh.allow_quit;
        if to_tray {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        let popover = sh.mode == ViewMode::Popover && sh.window_visible;
        let since_open = sh.popover_opened_at.map_or(Duration::MAX, |t| t.elapsed());
        if to_tray || popover && popover_lost_focus(focused, since_open) {
            sh.hide(ctx);
        } else if popover && let Some(wait) = popover_recheck_in(focused, since_open) {
            // nothing else wakes an occluded window, whose `ui` doesn't run to repaint
            ctx.request_repaint_after(wait);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let mut sh = self.sh.lock().unwrap();
        let to_tray = sh.has_tray && !sh.allow_quit;
        let (hide_keys, esc) = ctx.input(|i| {
            (
                hide_shortcut(&i.events),
                shortcut(&i.events, egui::Key::Escape),
            )
        });
        let dismiss = sh.mode == ViewMode::Popover && sh.window_visible && esc;
        if std::mem::take(&mut self.hide_first) && sh.has_tray || to_tray && hide_keys || dismiss {
            sh.hide(&ctx);
        } else if hide_keys && !sh.has_tray {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        sh.frame(ui);
    }

    /// Any exit (tray Quit, a closed window without tray, app termination) saves, restores and stops the
    /// engine here, so the leaked menu bar timer can't outlive it with camilladsp running.
    fn on_exit(&mut self) {
        self.sh.lock().unwrap().quit();
    }
}

/// The lock that makes this the only running copy; without it, says why and exits.
fn lock_or_exit() -> File {
    let (title, text) = match engine::lock_instance(&data_dir()) {
        Ok(lock) => return lock,
        Err(TryLockError::WouldBlock) => (
            "CamillaTap is already running",
            "Quit it from the menu bar first, then open this one again.".to_string(),
        ),
        Err(TryLockError::Error(e)) => (
            "CamillaTap can't start",
            format!("Couldn't lock tap.lock in {}: {e}", data_dir().display()),
        ),
    };
    eprintln!("{title}. {text}");
    // passed as arguments, so quotes in an error can't break the script
    let _ = Command::new("osascript")
        .args(["-e", "on run argv"])
        .args([
            "-e",
            "display alert (item 1 of argv) message (item 2 of argv)",
        ])
        .args(["-e", "end run", title, &text])
        .stdout(Stdio::null())
        .status();
    std::process::exit(1);
}

fn main() -> eframe::Result {
    // before anything reads settings.json or touches the engine and tap; held until the process ends
    let _lock = lock_or_exit();
    let mut shared = Shared::new();
    let hidden = std::env::args().any(|a| a == "--background") || shared.s.start_hidden;
    shared.window_visible = !hidden;
    let mut wgpu_setup = egui_wgpu::WgpuSetupCreateNew::without_display_handle();
    wgpu_setup.instance_descriptor.backends = egui_wgpu::wgpu::Backends::METAL;
    wgpu_setup.power_preference = egui_wgpu::wgpu::PowerPreference::LowPower;
    wgpu_setup.device_descriptor = Arc::new(|_adapter| egui_wgpu::wgpu::DeviceDescriptor {
        label: Some("camillatap wgpu device"),
        required_limits: egui_wgpu::wgpu::Limits {
            max_texture_dimension_2d: 8192,
            ..egui_wgpu::wgpu::Limits::default()
        },
        memory_hints: egui_wgpu::wgpu::MemoryHints::MemoryUsage,
        ..Default::default()
    });
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            // an empty icon keeps the bundle's AppIcon.icns in the Dock
            .with_icon(Arc::new(egui::IconData::default()))
            .with_inner_size(FULL_SIZE)
            .with_min_inner_size(FULL_SIZE)
            .with_visible(!hidden),
        wgpu_options: egui_wgpu::WgpuConfiguration {
            surface: egui_wgpu::SurfaceConfig::LOW_LATENCY,
            wgpu_setup: egui_wgpu::WgpuSetup::CreateNew(wgpu_setup),
            ..Default::default()
        },
        // winit's default app menu binds Cmd+Q to terminate:, which would quit without stopping the engine
        event_loop_builder: Some(Box::new(|b| {
            use winit::platform::macos::EventLoopBuilderExtMacOS;
            b.with_default_menu(false);
        })),
        ..Default::default()
    };
    eframe::run_native(
        "CamillaTap",
        options,
        Box::new(move |cc| {
            theme(&cc.egui_ctx);
            {
                let wake_ctx = cc.egui_ctx.clone();
                let awake = shared.ui_awake.clone();
                if let Some(e) = &shared.engine {
                    e.set_wake_ui(move || {
                        if awake.load(Ordering::Relaxed) {
                            wake_ctx.request_repaint();
                        }
                    });
                }
            }
            let sh = Arc::new(Mutex::new(shared));
            let mut tray = match tray::Tray::new() {
                Ok(t) => Some(t),
                Err(e) => {
                    sh.lock().unwrap().note = format!("Menu bar icon failed: {e}");
                    None
                }
            };
            sh.lock().unwrap().has_tray = tray.is_some();
            let (ctx, timer_sh) = (cc.egui_ctx.clone(), sh.clone());
            // 1 Hz coalesced timer for background status/usage; tray & menu clicks wake it immediately.
            tray::every(1.0, move || {
                // the window's frame holds the lock; this tick just waits for the next one
                let Ok(mut sh) = timer_sh.try_lock() else {
                    return;
                };
                if sh.allow_quit {
                    // Close wasn't processed (e.g. no frame ran); everything is already saved and stopped
                    std::process::exit(0);
                }
                let mut st = std::mem::take(&mut sh.status_buf);
                sh.tick_into(&mut st);
                for id in tray::Tray::take_menu_events() {
                    sh.menu_event(&id, &ctx);
                }
                if sh.allow_quit {
                    sh.status_buf = st;
                    return;
                }
                if let Some(r) = tray.as_ref().and_then(tray::Tray::take_left_click) {
                    sh.tray_click(&r, &ctx);
                }
                if let Some(t) = &mut tray {
                    let sh = &*sh;
                    t.update(
                        &st,
                        &sh.s,
                        &sh.usage,
                        sh.running,
                        sh.tcc == tap::TccStatus::Granted,
                    );
                }
                sh.status_buf = st;
            });
            Ok(Box::new(App {
                sh,
                hide_first: hidden,
            }))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Key, Modifiers};

    #[test]
    fn voiceover_reads_the_name_of_a_knob() {
        let ctx = egui::Context::default();
        theme(&ctx);
        ctx.enable_accesskit();
        let mut gain = 0.0;
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            knob(ui, "Gain", "", &mut gain, -24.0..=12.0, false, |v| v);
        });
        // egui panics when texture uploads are dropped unseen
        out.textures_delta.clear();
        let nodes = out.platform_output.accesskit_update.unwrap().nodes;
        for role in [egui::Role::SpinButton, egui::Role::Slider] {
            let (_, node) = nodes.iter().find(|(_, n)| n.role() == role).unwrap();
            let label = nodes.iter().find(|(id, _)| *id == node.labelled_by()[0]);
            assert_eq!(label.unwrap().1.value(), Some("Gain"), "{role:?}");
        }
    }

    fn key(key: Key, pressed: bool, repeat: bool, modifiers: Modifiers) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat,
            modifiers,
        }
    }

    #[test]
    fn engine_state_follows_start_and_stop() {
        for (connected, state, running, want) in [
            (false, "Running", true, (OFF, "Starting…")),
            (true, "Running", true, (OK, "Running")),
            // still fading out after Stop
            (true, "Running", false, (OK, "Running")),
            (true, "Inactive", false, (OFF, "Stopped")),
            (true, "Starting", true, (WARN, "Starting…")),
            (true, "Inactive", true, (WARN, "Inactive")),
        ] {
            let st = Status {
                connected,
                state: state.into(),
                ..Status::default()
            };
            assert_eq!(engine_state(&st, running), want, "{connected} {state}");
        }
    }

    #[test]
    fn undo_groups_one_edit_and_redo_ends_with_a_new_one() {
        let mut s = Settings::default();
        eq::fit_bands(&mut s.bands);
        let mut h = History::new(&s);
        let t = Instant::now();
        let ms = Duration::from_millis;
        let mut edit = |h: &mut History, gain: f64, at: u64, held: bool| {
            s.bands[2].gain = gain;
            h.record(&s, t + ms(at), held);
        };
        // a drag with a long pause in the middle is one step
        edit(&mut h, 1.0, 0, true);
        edit(&mut h, 1.0, 900, true);
        edit(&mut h, 2.0, 1000, true);
        assert_eq!(h.undo.len(), 1);
        // the next edit after a pause is another
        edit(&mut h, 2.0, 1600, false);
        edit(&mut h, 3.0, 1700, false);
        assert_eq!(h.undo.len(), 2);

        let gain = |e: Option<EqState>| e.map(|e| e.0.bands[2].gain);
        assert_eq!(gain(h.step(false)), Some(2.0));
        assert_eq!(gain(h.step(false)), Some(0.0));
        assert_eq!(gain(h.step(false)), None);
        assert_eq!(gain(h.step(true)), Some(2.0));
        // the settings now hold the redone state; recording it again adds nothing
        edit(&mut h, 2.0, 1800, false);
        assert_eq!((h.undo.len(), h.redo.len()), (1, 1));
        edit(&mut h, 5.0, 1900, false);
        assert_eq!((h.undo.len(), h.redo.len()), (2, 0));
        // an edit that returns to its start leaves no step
        edit(&mut h, 2.0, 2000, false);
        assert_eq!(h.undo.len(), 1);
    }

    #[test]
    fn shortcuts_ignore_repeats_chords_and_releases() {
        let none = Modifiers::NONE;
        assert!(shortcut(&[key(Key::M, true, false, none)], Key::M));
        assert!(!shortcut(&[key(Key::M, true, false, none)], Key::B));
        for ignored in [
            key(Key::M, true, true, none),
            key(Key::M, false, false, none),
            key(Key::M, true, false, Modifiers::COMMAND),
            key(Key::M, true, false, Modifiers::SHIFT),
            key(Key::M, true, false, Modifiers::ALT),
        ] {
            assert!(!shortcut(&[ignored], Key::M));
        }
        assert!(!shortcut(&[], Key::M));
    }

    #[test]
    fn io_buffer_warning_only_when_io_pull_exceeds_target() {
        assert!(
            io_buffer_warning(64, 48000, 512)
                .unwrap()
                .contains("raise Buffer to 128+")
        );
        assert_eq!(io_buffer_warning(128, 48000, 512), None);
        assert_eq!(io_buffer_warning(256, 48000, 512), None);
        assert_eq!(io_buffer_warning(64, 48000, 64), None);
        assert_eq!(io_buffer_warning(0, 48000, 512), None);
        // 768 < 1024 at 128 already; 256 is the smallest choice that covers it
        assert!(
            io_buffer_warning(128, 48000, 1024)
                .unwrap()
                .contains("raise Buffer to 256+")
        );
    }

    #[test]
    fn popover_cap_stays_within_screen_points() {
        assert_eq!(pop_max_h(1.0), POP_MAX_H);
        assert!(pop_max_h(1.5) * 1.5 <= POP_MAX_H + 0.01);
        assert_eq!(pop_max_h(4.0), 200.0);
        assert_eq!(pop_max_h(0.0), POP_MAX_H / 0.1);
    }

    #[test]
    fn cmd_w_and_cmd_q_hide_the_window() {
        assert!(hide_shortcut(&[key(
            Key::W,
            true,
            false,
            Modifiers::COMMAND
        )]));
        assert!(hide_shortcut(&[key(
            Key::Q,
            true,
            false,
            Modifiers::COMMAND
        )]));
        for ignored in [
            key(Key::Q, true, false, Modifiers::NONE),
            key(Key::W, true, true, Modifiers::COMMAND),
            key(Key::W, false, false, Modifiers::COMMAND),
            key(Key::E, true, false, Modifiers::COMMAND),
        ] {
            assert!(!hide_shortcut(&[ignored]));
        }
    }

    #[test]
    fn every_kind_has_a_tooltip() {
        assert!(Kind::ALL.into_iter().all(|k| !kind_tooltip(k).is_empty()));
    }

    #[test]
    fn popover_dismisses_on_focus_loss_only_after_grace() {
        let ms = Duration::from_millis;
        assert!(!popover_lost_focus(true, ms(1000)));
        // macOS activation can blur it right after opening, even after it was focused once
        assert!(!popover_lost_focus(false, ms(100)));
        assert!(popover_lost_focus(false, ms(250)));
        assert_eq!(popover_recheck_in(false, ms(100)), Some(ms(150)));
        assert_eq!(popover_recheck_in(false, ms(250)), None);
        assert_eq!(popover_recheck_in(true, ms(100)), None);
    }

    #[test]
    fn io_probe_retries_a_missed_device_only_after_the_retry_interval() {
        assert!(io_probe_due(false, None));
        assert!(!io_probe_due(true, None));
        assert!(!io_probe_due(true, Some(Duration::from_secs(1))));
        assert!(io_probe_due(true, Some(IO_RETRY)));
    }

    #[test]
    fn output_follows_real_default_devices_and_rates_only() {
        let f = |follow, out, rate, last, pb: &str, current| {
            follow_output_update(follow, out, rate, last, pb, current, false)
        };
        let boom = Some("BOOM".to_string());
        let same = Some(48000);
        assert_eq!(
            f(false, Some("BOOM"), Some(44100), same, "Speakers", 48000),
            None
        );
        // (c) a device switch takes the new device and its rate
        assert_eq!(
            f(
                true,
                Some("BOOM"),
                Some(44100),
                Some(44100),
                "Speakers",
                48000
            ),
            Some((boom.clone(), Some(44100)))
        );
        assert_eq!(
            f(true, Some("BOOM"), None, None, "Speakers", 48000),
            Some((boom, None))
        );
        // (b) a real OS rate change on the same device moves the rate
        assert_eq!(
            f(true, Some("BOOM"), Some(96000), same, "BOOM", 48000),
            Some((None, Some(96000)))
        );
        // so does the first check after a launch
        assert_eq!(
            f(true, Some("BOOM"), Some(96000), None, "BOOM", 48000),
            Some((None, Some(96000)))
        );
        // (a) a manual rate pick on the same device sticks while the OS rate stays put
        assert_eq!(
            f(true, Some("BOOM"), Some(48000), same, "BOOM", 96000),
            None
        );
        assert_eq!(
            f(true, Some("BOOM"), Some(48000), same, "BOOM", 48000),
            None
        );
        assert_eq!(f(true, None, Some(44100), same, "BOOM", 48000), None);
        for virt in [
            "BlackHole 2ch",
            tap::TAP_AGGREGATE_NAME,
            driver::OUTPUT_NAME,
        ] {
            assert_eq!(
                f(true, Some(virt), Some(44100), same, "BOOM", 48000),
                None,
                "{virt}"
            );
        }
        // the rate changed and came back between two checks: apply again, but only once it matches
        let stopped = |follow, rate| {
            follow_output_update(follow, Some("BOOM"), rate, same, "BOOM", 48000, true)
        };
        assert_eq!(stopped(true, Some(48000)), Some((None, None)));
        assert_eq!(stopped(true, Some(44100)), Some((None, Some(44100))));
        assert_eq!(stopped(true, None), None);
        assert_eq!(stopped(false, Some(48000)), None);
    }

    #[test]
    fn first_output_prefers_the_real_macos_default() {
        let devs = ["BlackHole 2ch", "Speakers", "BOOM"].map(String::from);
        assert_eq!(
            initial_playback(Some("BOOM"), &devs).as_deref(),
            Some("BOOM")
        );
        // virtual or unlisted defaults fall back to the first real device
        for d in [Some("BlackHole 2ch"), Some("AirPods"), None] {
            assert_eq!(initial_playback(d, &devs).as_deref(), Some("Speakers"));
        }
        assert_eq!(initial_playback(Some("BOOM"), &[]), None);
    }

    #[test]
    fn peak_hold_holds_then_decays_to_the_live_peak() {
        let mut h = PeakHold::default();
        h.update(&[-6.0, -20.0], 0.1);
        assert_eq!((h.get(0), h.get(1)), (-6.0, -20.0));
        // a lower peak doesn't move the hold for 2 s
        h.update(&[-40.0, -10.0], 1.9);
        assert_eq!((h.get(0), h.get(1)), (-6.0, -10.0));
        // 2.0 s + 0.2 s: only the 0.1 s past the hold time decays, at 15 dB/s
        h.update(&[-40.0, -10.0], 0.2);
        assert!((h.get(0) + 7.5).abs() < 1e-4, "{}", h.get(0));
        // it never falls below the live peak
        h.update(&[-40.0, -10.0], 10.0);
        assert_eq!(h.get(0), -40.0);
        // an idle engine reports no channels
        h.update(&[], 0.1);
        assert_eq!(h.get(0), -1000.0);
        // a peak equal to the held one restarts the 2 s hold
        let mut h = PeakHold::default();
        h.update(&[-6.0], 0.0);
        h.update(&[-30.0], 1.9);
        h.update(&[-6.0], 0.1);
        h.update(&[-30.0], 1.9);
        assert_eq!(h.get(0), -6.0);
        // decay meeting a lower live peak holds that peak for a fresh 2 s
        let mut h = PeakHold::default();
        h.update(&[-6.0], 0.0);
        h.update(&[-10.0], 2.0);
        h.update(&[-10.0], 0.5);
        assert_eq!(h.get(0), -10.0);
        h.update(&[-30.0], 1.9);
        assert_eq!(h.get(0), -10.0);
        h.update(&[-30.0], 0.2);
        assert!((h.get(0) + 11.5).abs() < 1e-4, "{}", h.get(0));
    }

    #[test]
    fn ballistic_rises_at_once_and_falls_smoothly() {
        assert_eq!(ballistic(f32::NEG_INFINITY, -12.0, 0.0), -12.0);
        assert_eq!(ballistic(-20.0, -6.0, 0.01), -6.0);
        // 0.15 s at 20 dB per 0.3 s: down 10 dB, not yet at the live level
        assert!((ballistic(-6.0, -40.0, 0.15) + 16.0).abs() < 1e-4);
        // never below the live level
        assert_eq!(ballistic(-6.0, -10.0, 0.3), -10.0);
        // falling off the scale shows silence as silence
        assert_eq!(ballistic(-55.0, -1000.0, 0.15), -1000.0);
        // non-finite readings don't stick: NaN is silence, +inf shows once and then gives way
        assert_eq!(ballistic(f32::NAN, -12.0, 0.01), -12.0);
        assert_eq!(ballistic(-55.0, f32::NAN, 0.15), -1000.0);
        assert!((ballistic(-6.0, f32::NAN, 0.15) + 16.0).abs() < 1e-4);
        assert_eq!(ballistic(-6.0, f32::INFINITY, 0.01), f32::INFINITY);
        assert_eq!(ballistic(f32::INFINITY, -12.0, 0.01), -12.0);
    }

    #[test]
    fn curve_cache_follows_every_input_it_reads() {
        let mut s = Settings::default();
        let mut c = CurveCache::default();
        let fresh = |c: &mut CurveCache, s: &Settings| {
            let fs = s.samplerate as f64;
            let g = c.get(s);
            assert_eq!(g.full, eq::response(&s.bands, fs, 400));
            assert_eq!(g.mini, eq::response(&s.bands, fs, 96));
            assert_eq!(g.pre, eq::effective_preamp(s));
        };
        fresh(&mut c, &s);
        s.bands[1].on = true;
        s.bands[1].gain = 6.0;
        fresh(&mut c, &s);
        s.samplerate = 96000;
        fresh(&mut c, &s);
        s.auto_preamp = false;
        s.preamp = -3.0;
        fresh(&mut c, &s);
        s.preamp = -4.0;
        fresh(&mut c, &s);
    }

    #[test]
    fn curve_cache_versions_and_keeps_the_selected_band() {
        let mut s = Settings::default();
        let mut c = CurveCache::default();
        let v = c.get(&s).version;
        assert_eq!(c.get(&s).version, v, "unchanged settings keep the version");
        assert_eq!(c.full_x.len(), c.full.len());
        assert!(c.full_x[0].abs() < 1e-6 && (c.full_x[399] - 1.0).abs() < 1e-6);
        let fs = s.samplerate as f64;
        let own = |s: &Settings, i: usize| -> Vec<f64> {
            c_full(s)
                .iter()
                .map(|p| eq::band_db_at(&s.bands[i], fs, p[0]))
                .collect()
        };
        fn c_full(s: &Settings) -> Vec<[f64; 2]> {
            eq::response(&s.bands, s.samplerate as f64, 400)
        }
        s.bands[2].on = true;
        s.bands[2].gain = 4.0;
        assert_eq!(c.band(&s, 2), own(&s, 2));
        assert_eq!(c.version, v + 1);
        // same curves and band: the cached values come back without a recompute
        c.band_db[0] = 99.0;
        assert_eq!(c.band(&s, 2)[0], 99.0);
        assert_eq!(c.band(&s, 3), own(&s, 3));
        s.bands[2].gain = -2.0;
        assert_eq!(c.band(&s, 2), own(&s, 2));
        assert_eq!(c.version, v + 2);
    }

    #[test]
    fn plot_cache_rebuilds_only_for_a_new_key() {
        let mut cache = PlotCache::<u32>::default();
        let mut builds = 0;
        let mut get = |k| {
            cache.get(k, || {
                builds += 1;
                egui::Mesh::default()
            })
        };
        let a = get(1);
        assert!(Arc::ptr_eq(&a, &get(1)));
        assert!(!Arc::ptr_eq(&a, &get(2)));
        drop(get);
        assert_eq!(builds, 2);
    }

    #[test]
    fn plot_curves_leave_the_graph_instead_of_flattening_at_its_edge() {
        let mut s = Settings::default();
        // far past the ±15 dB range both ways
        for (i, gain) in [(2, 12.0), (3, 12.0), (5, -24.0), (6, -24.0)] {
            s.bands[i].on = true;
            s.bands[i].gain = gain;
            s.bands[i].q = 0.3;
        }
        s.auto_preamp = false;
        s.preamp = -30.0;
        let r = Rect::from_min_size(pos2(30.0, 6.0), Vec2::new(600.0, 300.0));
        let mut c = CurveCache::default();
        for selected in [None, Some(2), Some(0)] {
            let mesh = plot_mesh(r, 2.0, &mut c, &s, selected);
            assert!(!mesh.is_empty() && mesh.is_valid());
            assert!(mesh.vertices.iter().all(|v| v.pos.is_finite()));
            // the -30 dB preamp line and the -24 dB cuts run below the frame, where the painter clips them
            assert!(mesh.vertices.iter().any(|v| v.pos.y > r.bottom() + 20.0));
        }
        // in range a point is exact; past ±15 dB it's not pinned to the edge; absurd gains stay finite
        let x = norm_x(1000.0);
        assert_eq!(
            curve_pos(r, x, 6.0),
            pos2(x_of_freq(r, 1000.0), y_of_db(r, 6.0))
        );
        assert!((curve_pos(r, x, -24.0).y - (r.bottom() + 0.3 * r.height())).abs() < 1e-3);
        assert_eq!(curve_pos(r, x, f64::NEG_INFINITY), curve_pos(r, x, -100.0));
    }

    #[test]
    fn graph_coordinates_round_trip_and_pointer_values_clamp() {
        let r = Rect::from_min_size(pos2(30.0, 6.0), Vec2::new(600.0, 300.0));
        let near = |a: f32, b: f32| (a - b).abs() < 1e-3;
        for f in [20.0, 63.0, 1000.0, 12345.0, 20000.0] {
            assert!(
                (freq_of_x(r, x_of_freq(r, f)) / f - 1.0).abs() < 1e-5,
                "{f}"
            );
        }
        assert!(near(x_of_freq(r, F_MIN), r.left()) && near(x_of_freq(r, F_MAX), r.right()));
        assert!(near(x_of_freq(r, 200.0), r.left() + r.width() / 3.0));
        // band frequencies off the axis land outside the graph instead of on its edges
        assert!(x_of_freq(r, 10.0) < r.left() - 50.0 && x_of_freq(r, 23900.0) > r.right());
        assert_eq!(freq_of_x(r, r.left() - 50.0), F_MIN);
        assert!((freq_of_x(r, r.right() + 50.0) - F_MAX).abs() < 1e-6);
        for db in [-15.0, -6.5, 0.0, 3.0, 15.0] {
            assert!((db_of_y(r, y_of_db(r, db)) - db).abs() < 1e-4, "{db}");
        }
        assert!(near(y_of_db(r, 0.0), r.center().y));
        assert!(near(y_of_db(r, 15.0), r.top()) && near(y_of_db(r, -15.0), r.bottom()));
        assert!(y_of_db(r, 30.0) < r.top() && y_of_db(r, -24.0) > r.bottom());
        assert_eq!(db_of_y(r, r.top() - 40.0), DB_RANGE);
        assert_eq!(db_of_y(r, r.bottom() + 40.0), -DB_RANGE);
    }

    #[test]
    fn readouts_refresh_at_10_hz_and_at_once_for_silence() {
        assert_eq!(readout(&[-6.0, -3.0], &[-20.0, -1.0]), (-3.0, -3.0));
        assert_eq!(readout(&[], &[]), (-1000.0, -1000.0));
        let ms = Duration::from_millis;
        let quiet = [(-1000.0, -1000.0); 2];
        let music = [(-6.0, -18.0), (-8.0, -20.0)];
        let louder = [(-5.0, -17.0), (-8.0, -20.0)];
        assert!(!readout_due(&music, &louder, ms(16)));
        assert!(readout_due(&music, &louder, READOUT_EVERY));
        assert!(readout_due(&quiet, &music, ms(1)));
        assert!(readout_due(&music, &quiet, ms(1)));
        // one side's RMS dropping to -inf counts too
        assert!(readout_due(
            &music,
            &[(-6.0, -1000.0), (-8.0, -20.0)],
            ms(1)
        ));
    }
    #[test]
    fn rate_mismatch_tolerates_rate_adjust_drift() {
        assert!(!rate_mismatch(48000, 48000));
        assert!(!rate_mismatch(47999, 48000));
        assert!(!rate_mismatch(48050, 48000));
        assert!(rate_mismatch(44100, 48000));
        assert!(rate_mismatch(48000, 44100));
        assert!(rate_mismatch(88200, 96000));
    }

    #[test]
    fn start_needs_permission_engine_and_output() {
        assert_eq!(
            start_disabled_reason(true, "DAC", false),
            Some("Grant Audio Capture permission first")
        );
        assert_eq!(
            start_disabled_reason(false, "DAC", true),
            Some("Waiting for the engine to start")
        );
        assert_eq!(
            start_disabled_reason(true, "", true),
            Some("Select an output device in Settings first")
        );
        assert_eq!(start_disabled_reason(true, "DAC", true), None);
    }
}
