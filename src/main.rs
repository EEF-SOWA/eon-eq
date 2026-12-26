mod audio;
mod driver;
mod dsp;
mod engine;
mod eq;
mod help;
#[cfg(test)]
mod latency_check;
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
use engine::{Cmd, Engine, Status, is_virtual};
use eq::{Band, F_MAX, F_MIN, Kind, Preset, Settings};
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// One look of the window: dark surfaces, ink and a single accent. Meter and band colours are the same in all of them.
pub struct Skin {
    pub name: &'static str,
    pub bg: Color32,
    pub raised: Color32,
    pub hover: Color32,
    pub press: Color32,
    pub well: Color32,
    pub line: Color32,
    pub ink: Color32,
    pub ink_dim: Color32,
    pub off: Color32,
    pub accent: Color32,
    pub accent_dim: Color32,
}

// each tuned like Graphite, the first and default: surfaces around one hue, band hues share one lightness
pub const SKINS: [Skin; 5] = [
    Skin {
        name: "Graphite",
        bg: Color32::from_rgb(0x19, 0x17, 0x14),
        raised: Color32::from_rgb(0x25, 0x22, 0x1f),
        hover: Color32::from_rgb(0x30, 0x2d, 0x2a),
        press: Color32::from_rgb(0x3e, 0x3a, 0x36),
        well: Color32::from_rgb(0x0e, 0x0c, 0x0a),
        line: Color32::from_rgb(0x37, 0x33, 0x30),
        ink: Color32::from_rgb(0xeb, 0xe7, 0xdf),
        ink_dim: Color32::from_rgb(0xa2, 0x9e, 0x96),
        off: Color32::from_rgb(0x67, 0x63, 0x5d),
        accent: Color32::from_rgb(0xf5, 0xae, 0x39),
        accent_dim: Color32::from_rgb(0x52, 0x37, 0x09),
    },
    Skin {
        name: "Slate",
        bg: Color32::from_rgb(0x14, 0x17, 0x1b),
        raised: Color32::from_rgb(0x1e, 0x23, 0x29),
        hover: Color32::from_rgb(0x29, 0x30, 0x38),
        press: Color32::from_rgb(0x35, 0x3d, 0x47),
        well: Color32::from_rgb(0x0a, 0x0c, 0x0f),
        line: Color32::from_rgb(0x2f, 0x36, 0x3e),
        ink: Color32::from_rgb(0xe1, 0xe7, 0xee),
        ink_dim: Color32::from_rgb(0x96, 0x9f, 0xa9),
        off: Color32::from_rgb(0x5c, 0x64, 0x6d),
        accent: Color32::from_rgb(0x5c, 0xc8, 0xf0),
        accent_dim: Color32::from_rgb(0x0c, 0x3a, 0x4e),
    },
    Skin {
        name: "Pine",
        bg: Color32::from_rgb(0x13, 0x18, 0x16),
        raised: Color32::from_rgb(0x1c, 0x24, 0x21),
        hover: Color32::from_rgb(0x27, 0x30, 0x2c),
        press: Color32::from_rgb(0x33, 0x3d, 0x38),
        well: Color32::from_rgb(0x09, 0x0d, 0x0b),
        line: Color32::from_rgb(0x2d, 0x37, 0x33),
        ink: Color32::from_rgb(0xe2, 0xe9, 0xe5),
        ink_dim: Color32::from_rgb(0x97, 0xa2, 0x9c),
        off: Color32::from_rgb(0x5c, 0x66, 0x61),
        accent: Color32::from_rgb(0x3f, 0xd0, 0xb0),
        accent_dim: Color32::from_rgb(0x0b, 0x41, 0x36),
    },
    Skin {
        name: "Plum",
        bg: Color32::from_rgb(0x18, 0x15, 0x1a),
        raised: Color32::from_rgb(0x23, 0x1f, 0x26),
        hover: Color32::from_rgb(0x2e, 0x2a, 0x32),
        press: Color32::from_rgb(0x3b, 0x36, 0x40),
        well: Color32::from_rgb(0x0d, 0x0b, 0x0e),
        line: Color32::from_rgb(0x35, 0x30, 0x39),
        ink: Color32::from_rgb(0xe8, 0xe3, 0xec),
        ink_dim: Color32::from_rgb(0xa0, 0x99, 0xa6),
        off: Color32::from_rgb(0x65, 0x5f, 0x6a),
        accent: Color32::from_rgb(0xc7, 0x9b, 0xf7),
        accent_dim: Color32::from_rgb(0x3f, 0x25, 0x60),
    },
    Skin {
        name: "Mono",
        bg: Color32::from_rgb(0x16, 0x16, 0x16),
        raised: Color32::from_rgb(0x21, 0x21, 0x21),
        hover: Color32::from_rgb(0x2c, 0x2c, 0x2c),
        press: Color32::from_rgb(0x39, 0x39, 0x39),
        well: Color32::from_rgb(0x0b, 0x0b, 0x0b),
        line: Color32::from_rgb(0x33, 0x33, 0x33),
        ink: Color32::from_rgb(0xe8, 0xe8, 0xe8),
        ink_dim: Color32::from_rgb(0x9e, 0x9e, 0x9e),
        off: Color32::from_rgb(0x63, 0x63, 0x63),
        accent: Color32::from_rgb(0xf2, 0xf2, 0xf2),
        accent_dim: Color32::from_rgb(0x44, 0x44, 0x44),
    },
];
static SKIN: AtomicUsize = AtomicUsize::new(0);

/// The skin in use.
fn skin() -> &'static Skin {
    &SKINS[SKIN.load(Ordering::Relaxed)]
}

/// Index of the skin called `name`; Graphite for a name this version doesn't know.
fn skin_index(name: &str) -> usize {
    SKINS.iter().position(|s| s.name == name).unwrap_or(0)
}

const OK: Color32 = Color32::from_rgb(0x7c, 0xcd, 0x8e);
const WARN: Color32 = Color32::from_rgb(0xe9, 0xd2, 0x5b);
const ERR: Color32 = Color32::from_rgb(0xf3, 0x63, 0x56);
const ERR_DIM: Color32 = Color32::from_rgb(0x4c, 0x1d, 0x19);
const PALETTE: [Color32; 8] = [
    Color32::from_rgb(0xf5, 0x96, 0x96),
    Color32::from_rgb(0xed, 0xa0, 0x6a),
    Color32::from_rgb(0xc5, 0xb6, 0x5a),
    Color32::from_rgb(0x84, 0xc8, 0x86),
    Color32::from_rgb(0x44, 0xcb, 0xc4),
    Color32::from_rgb(0x6a, 0xbe, 0xf6),
    Color32::from_rgb(0xad, 0xaa, 0xfb),
    Color32::from_rgb(0xde, 0x99, 0xd7),
];
/// The graphs show ±15 dB.
const DB_RANGE: f64 = 15.0;
const GRAB_PX: f32 = 14.0;
const BAND_NUMBERS: [&str; eq::N_BANDS] = ["1", "2", "3", "4", "5", "6", "7", "8"];

const METER_HEAD: f32 = 38.0;
const METER_FOOT: f32 = 18.0;
/// Height of the band strip under the graph.
const STRIP_H: f32 = 104.0;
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

/// Wide enough for the band strip (EDITOR_MIN_W) inside the popover's frame.
const POP_W: f32 = 520.0;
/// Full editor size on first open, also its minimum, in screen points.
const FULL_SIZE: [f32; 2] = [860.0, 560.0];
/// Side of the hidden window: Metal keeps drawables of the window's size, about 15 MB for the full editor.
const HIDDEN_SIDE: f32 = 64.0;
/// Taller content scrolls between the status row and the footer, so the footer stays on even small screens.
const POP_MAX_H: f32 = 680.0;

/// `POP_MAX_H` screen points in egui points, so a zoomed-in popover still fits the screen.
fn pop_max_h(zoom: f32) -> f32 {
    (POP_MAX_H / zoom.max(0.1)).max(200.0)
}

/// The full editor's size to restore later, in screen points: `inner` (egui points) while it's `showing`, else `saved`.
/// Smaller than `FULL_SIZE` means the window is still growing back from the hidden or popover size; the 1 pt slack is
/// for pixel rounding.
fn full_size(saved: Vec2, inner: Option<Rect>, zoom: f32, showing: bool) -> Vec2 {
    let min = Vec2::from(FULL_SIZE);
    match inner.map(|r| r.size() * zoom) {
        Some(s) if showing && s.x >= min.x - 1.0 && s.y >= min.y - 1.0 => s.max(min),
        _ => saved,
    }
}

/// macOS sizes a native fullscreen window itself, so its size is neither saved nor changed.
fn fullscreen(ctx: &egui::Context) -> bool {
    ctx.input(|i| i.viewport().fullscreen.unwrap_or(false))
}

/// Where a full editor of size `saved` goes on screen `sc`: centered, and shrunk to fit; all in screen points.
fn full_rect_on(sc: tray::Screen, saved: Vec2) -> Rect {
    // 40 pt clears the menu bar, notch included
    const TOP: f32 = 40.0;
    let size = saved.min(Vec2::new(sc.w, sc.h - TOP)).max(FULL_SIZE.into());
    let x = sc.x + ((sc.w - size.x) / 2.0).max(0.0);
    Rect::from_min_size(egui::pos2(x, sc.y + TOP), size)
}

/// The Buffer (chunksize) choices.
const CHUNKSIZES: [u32; 9] = [16, 32, 64, 128, 256, 512, 1024, 2048, 4096];

/// macOS activation can briefly unfocus a freshly shown popover; focus loss within this doesn't dismiss it.
const POPOVER_GRACE: Duration = Duration::from_millis(250);

/// Edits reach the engine and the disk at most this often; a drag changes something every frame.
const APPLY_EVERY: Duration = Duration::from_millis(100);
const SAVE_EVERY: Duration = Duration::from_secs(1);

/// Long enough to read; the 2 s usage refresh takes it off the screen.
const NOTICE_FOR: Duration = Duration::from_secs(10);

/// How often the Audio Capture permission is read again.
const TCC_EVERY: Duration = Duration::from_secs(2);

/// New (playback, samplerate) when following the macOS default output: a switch to another real device takes
/// its rate too; on the same device only a real OS rate change (vs `last_default_rate`) moves the rate, so a
/// manual Sample rate pick sticks. A virtual default (loopback, our tap) is ignored. None when nothing changes.
fn follow_output_update(
    follow: bool,
    default_out: Option<&str>,
    default_rate: Option<u32>,
    last_default_rate: Option<u32>,
    current_pb: &str,
    current_rate: u32,
) -> Option<(Option<String>, Option<u32>)> {
    let dev = default_out.filter(|d| follow && !is_virtual(d))?;
    let pb = (dev != current_pb).then(|| dev.to_string());
    let rate = default_rate
        .filter(|&r| r != current_rate && (pb.is_some() || default_rate != last_default_rate));
    (pb.is_some() || rate.is_some()).then_some((pb, rate))
}

/// First-run output: the macOS default output when it's a real listed device, else the first real one.
fn initial_playback(default_out: Option<&str>, devices: &[String]) -> Option<String> {
    default_out
        .filter(|d| !is_virtual(d) && devices.iter().any(|x| x == d))
        .map(String::from)
        .or_else(|| devices.iter().find(|d| !is_virtual(d)).cloned())
}

/// Whether to autostart now: once per launch, as soon as the engine is `ready` and the permission is granted.
fn autostart_now(checked: &mut bool, enabled: bool, ready: bool, tcc: tap::TccStatus) -> bool {
    if *checked || !ready || tcc != tap::TccStatus::Granted {
        return false;
    }
    *checked = true;
    enabled
}

/// Saves unless `blocked`, when the file couldn't be read and saving would destroy it.
fn save_unless_blocked(path: &Path, s: &mut Settings, blocked: bool) -> Result<(), String> {
    if blocked {
        return Err("Not saving: settings.json couldn't be read and would be overwritten".into());
    }
    eq::save_settings(path, s)
}

/// Turning Auto preamp off keeps the current level by starting the manual value there.
fn manual_preamp_from_auto(effective: f64) -> f64 {
    effective.clamp(eq::PREAMP_MIN, 0.0)
}

/// Clamps a finite edit to `range`, and rejects a non-finite one by keeping `old`.
fn clamp_edit(old: f64, new: f64, min: f64, max: f64) -> f64 {
    if new.is_finite() {
        new.clamp(min, max)
    } else if old.is_finite() {
        old
    } else {
        min
    }
}

/// Whether the cached device list is still empty although the default output is a real device.
fn needs_device_rescan(devices: &[String], default_out: Option<&str>) -> bool {
    devices.is_empty() && default_out.is_some_and(|d| !is_virtual(d))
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

/// A small legend in capitals, like the print on a faceplate.
fn cap(text: &str) -> RichText {
    RichText::new(text)
        .font(strong(10.5))
        .color(skin().ink_dim)
        .extra_letter_spacing(1.0)
}

/// Label of the main Start, Stop, EQ and Mute buttons.
fn big(text: &str, color: Color32) -> RichText {
    RichText::new(text).font(strong(14.5)).color(color)
}

const USAGE_TIP: &str = "CPU and memory in use on the whole Mac, and the load of the engine's real-time DSP \
                         thread.";
const ANALYZER_TIP: &str = "Live spectrum behind the curve: the filled area is the sound before the EQ, the line \
                            after it. Tilted 4.5 dB/octave so music reads flat.";
const LATENCY_TIP: &str = "From an app playing a sound to the output playing it, as EON EQ reports it to macOS, \
                           which delays video to match: the output's own latency, two buffers and the limiter's \
                           lookahead.";
const TAP_LATENCY_TIP: &str = "The process tap adds about 54 ms at a buffer of 128 frames, more with a larger one. \
                               macOS doesn't report it, so it isn't measured live. Low latency in Settings needs \
                               EON EQ.driver.";
const STATE_TIP: &str = "Engine status: grey while starting or stopped, green when running. After you start \
                         processing, device errors are retried, and a device sample-rate change is followed.";
const RATE_TIP: &str = "The rate the output runs at; should match the configured sample rate";
const UNDERRUN_TIP: &str =
    "IO cycles missed since the engine started. If rising, increase Buffer (chunksize).";
const EQ_TIP: &str = "A/B compare (B key). Bypass keeps the preamp so loudness stays matched.";
const MUTE_TIP: &str = "Toggle mute (M key, 400 ms fade)";

fn eq_button(bypass: bool, size: Vec2) -> egui::Button<'static> {
    if bypass {
        egui::Button::new(big("Bypassed", WARN))
    } else {
        egui::Button::new(big("EQ on", skin().accent))
            .fill(skin().accent_dim)
            .stroke(Stroke::new(1.0, skin().accent))
    }
    .min_size(size)
}

fn mute_button(mute: bool, size: Vec2) -> egui::Button<'static> {
    if mute {
        egui::Button::new(big("Muted", ERR))
            .fill(ERR_DIM)
            .stroke(Stroke::new(1.0, ERR))
    } else {
        egui::Button::new(big("Mute", skin().ink))
    }
    .min_size(size)
}

/// Controls in `ui` show no frame until hovered, so the toolbar and the band strip stay quiet around the graph.
fn quiet(ui: &mut egui::Ui) {
    let w = &mut ui.visuals_mut().widgets;
    w.inactive.weak_bg_fill = Color32::TRANSPARENT;
    w.inactive.bg_fill = Color32::TRANSPARENT;
    w.inactive.bg_stroke = Stroke::NONE;
}

/// A lamp and its word: lit when on, a hollow ring when off. `changed()` after a click.
fn switch(ui: &mut egui::Ui, on: &mut bool, text: impl Into<egui::WidgetText>) -> egui::Response {
    let galley = text.into().into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Body,
    );
    let size = Vec2::new(
        22.0 + galley.size().x,
        ui.spacing().interact_size.y.max(galley.size().y),
    );
    let (r, mut resp) = ui.allocate_exact_size(size, Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    resp.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::CheckBox, ui.is_enabled(), *on, galley.text())
    });
    let p = ui.painter();
    let lamp = pos2(r.left() + 7.0, r.center().y);
    let lively = resp.hovered() || resp.has_focus();
    if *on {
        p.circle_filled(lamp, 4.5, skin().accent);
    } else {
        let ring = if lively { skin().ink_dim } else { skin().off };
        p.circle_stroke(lamp, 4.0, Stroke::new(1.0, ring));
    }
    let ink = if *on || lively {
        skin().ink
    } else {
        skin().ink_dim
    };
    let at = pos2(r.left() + 18.0, r.center().y - galley.size().y / 2.0);
    p.galley(at, galley, ink);
    if resp.has_focus() {
        p.rect_stroke(
            r,
            4.0,
            Stroke::new(1.0, skin().accent),
            egui::StrokeKind::Outside,
        );
    }
    resp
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
    restyle(ctx);
}

/// Styles egui for the skin in use.
fn restyle(ctx: &egui::Context) {
    // one fixed look: the palette is tuned for a dim studio, not for macOS light mode
    ctx.set_theme(egui::Theme::Dark);
    ctx.style_mut_of(egui::Theme::Dark, |st| {
        st.text_styles = [
            (TextStyle::Heading, strong(16.0)),
            (TextStyle::Body, FontId::proportional(13.0)),
            (TextStyle::Button, FontId::proportional(13.0)),
            (TextStyle::Small, FontId::proportional(11.5)),
            (TextStyle::Monospace, mono(12.0)),
        ]
        .into();
        st.drag_value_text_style = TextStyle::Monospace;
        st.spacing.item_spacing = Vec2::new(8.0, 6.0);
        st.spacing.button_padding = Vec2::new(9.0, 4.0);
        st.spacing.interact_size.y = 24.0;
        // never pop tooltips mid-drag on the graph handles or a number
        st.interaction.tooltip_delay = 0.45;
        st.interaction.show_tooltips_only_when_still = true;
        // egui cuts tips off at the window's edge, and the popover is narrow
        st.spacing.tooltip_width = 360.0;

        let v = &mut st.visuals;
        v.panel_fill = skin().bg;
        v.window_fill = skin().raised;
        v.window_stroke = Stroke::new(1.0, skin().line);
        v.window_corner_radius = CornerRadius::same(8);
        v.menu_corner_radius = CornerRadius::same(6);
        v.extreme_bg_color = skin().well;
        v.faint_bg_color = skin().raised;
        v.weak_text_color = Some(skin().ink_dim);
        v.hyperlink_color = skin().accent;
        v.warn_fg_color = WARN;
        v.error_fg_color = ERR;
        v.selection.bg_fill = skin().accent_dim;
        v.selection.stroke = Stroke::new(1.0, skin().accent);
        let w = &mut v.widgets;
        for (wv, fill, edge) in [
            (&mut w.noninteractive, skin().raised, skin().line),
            (&mut w.inactive, skin().raised, skin().line),
            (&mut w.hovered, skin().hover, skin().off),
            (&mut w.active, skin().press, skin().accent),
            (&mut w.open, skin().hover, skin().accent),
        ] {
            wv.bg_fill = fill;
            wv.weak_bg_fill = fill;
            wv.bg_stroke = Stroke::new(1.0, edge);
            wv.fg_stroke = Stroke::new(1.0, skin().ink);
            wv.corner_radius = CornerRadius::same(4);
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
    (spacing > 8.0).then(|| {
        skin()
            .ink
            .gamma_multiply(((spacing - 8.0) / 892.0).min(1.0).powf(0.8))
    })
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
    rate: u32,
    selected: Option<usize>,
) -> egui::Mesh {
    let selected = selected.filter(|&i| s.bands[i].on);
    c.get(s, rate);
    if let Some(i) = selected {
        c.band(s, i, rate);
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
    let color = if s.bypass { skin().off } else { skin().accent };
    // amber wash between the curve and 0 dB shows what is boosted or cut
    shapes.push(Shape::mesh(wash(&eq, zero, color.gamma_multiply(0.16))));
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
        Stroke::new(1.0, skin().off),
        10.0,
        6.18,
    ));
    shapes.push(Shape::line(eq, Stroke::new(2.5, color)));
    tessellate(ppp, shapes)
}

fn data_dir() -> PathBuf {
    let d = PathBuf::from(std::env::var("HOME").unwrap_or_default())
        .join("Library/Application Support/eon-eq");
    let _ = std::fs::create_dir_all(&d);
    d
}

fn settings_path() -> PathBuf {
    data_dir().join("settings.json")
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

/// EQ response for the graph (400 points) and the effective preamp, kept until the settings or the active sample
/// rate they read change, since redrawing every frame would otherwise recompute them each time.
#[derive(Default)]
struct CurveCache {
    /// (bands, active rate, auto_preamp, preamp) they were computed from.
    key: Option<(Vec<Band>, u32, bool, f64)>,
    /// Bumped on every recompute, so meshes built from these curves know when they're stale.
    version: u64,
    full: Vec<[f64; 2]>,
    /// `full`'s frequencies as 0..=1 across the log-frequency axis.
    full_x: Vec<f32>,
    pre: f64,
    /// The preamp doesn't cover the largest boost.
    limiting: bool,
    /// (version, band) that `band_db` was computed for.
    band_key: Option<(u64, usize)>,
    /// One band's own response at the `full` frequencies.
    band_db: Vec<f64>,
}

impl CurveCache {
    fn get(&mut self, s: &Settings, rate: u32) -> &Self {
        let stale = self
            .key
            .as_ref()
            .is_none_or(|(bands, cached_rate, auto, pre)| {
                *bands != s.bands
                    || *cached_rate != rate
                    || *auto != s.auto_preamp
                    || *pre != s.preamp
            });
        if stale {
            let fs = rate as f64;
            self.full = eq::response(&s.bands, fs, 400);
            self.full_x = self.full.iter().map(|p| norm_x(p[0])).collect();
            self.pre = eq::effective_preamp_at(s, fs);
            // an auto preamp covers the boost, so it isn't computed again
            self.limiting = !s.auto_preamp && eq::boost_exceeds_preamp_at(s, fs);
            self.key = Some((s.bands.clone(), rate, s.auto_preamp, s.preamp));
            self.version += 1;
        }
        self
    }

    /// Band `i`'s own response at the `full` frequencies, recomputed only when the curves or `i` change.
    fn band(&mut self, s: &Settings, i: usize, rate: u32) -> &[f64] {
        self.get(s, rate);
        if self.band_key != Some((self.version, i)) {
            let fs = rate as f64;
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

/// (rect, pixels per point, curve version, bypass, selected band, selected band on) of the graph mesh.
type PlotKey = ([u32; 4], u32, u64, bool, Option<usize>, bool);

/// A pre-tessellated graph mesh, rebuilt only when its key changes, so steady frames paint it without
/// tessellating or allocating.
#[derive(Default)]
struct PlotCache {
    key: Option<PlotKey>,
    mesh: Arc<egui::Mesh>,
}

impl PlotCache {
    fn get(&mut self, key: PlotKey, build: impl FnOnce() -> egui::Mesh) -> Arc<egui::Mesh> {
        if self.key.as_ref() != Some(&key) {
            self.mesh = Arc::new(build());
            self.key = Some(key);
        }
        Arc::clone(&self.mesh)
    }
}

/// Cached result of parsing the import window's text.
struct ImportParsed {
    text: String,
    bands: Vec<Band>,
    preamp: Option<f64>,
    warning: Option<String>,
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
    /// What came of the last action, and when; shown for `NOTICE_FOR`.
    notice: Option<(String, Instant)>,
    /// Audio Capture permission; START stays off until it's granted.
    tcc: tap::TccStatus,
    tcc_checked: Instant,
    /// A Grant Audio Capture request is running on its own thread.
    tcc_requesting: Option<std::thread::JoinHandle<Result<(), String>>>,
    /// Default output rate at the last 2 s check; a change means the OS (not the user) moved it.
    last_default_rate: Option<u32>,
    autostart_checked: bool,
    selected: Option<usize>,
    dragging: Option<usize>,
    new_preset: String,
    history: History,
    /// macOS default output at the last check.
    default_output: Option<String>,
    output_checked: Instant,
    /// The rate the engine last reported running at, for live curves and preamp matching DSP.
    capture_rate: Option<u32>,
    /// The last parsed EqAPO import text and its warning, so typing doesn't reparse every frame.
    import_parsed: Option<ImportParsed>,
    /// A save error waiting for Retry or Quit without saving.
    quit_error: Option<String>,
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
    plot: PlotCache,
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
    full_at: Option<Rect>,
    /// The size the user gave the full editor, restored when it's shown again; in screen points, so zoom keeps it.
    saved_full_size: Vec2,
}

impl Shared {
    fn new() -> Shared {
        let (mut s, note, save_blocked) = eq::load_settings(&settings_path());
        eq::fit_bands(&mut s.bands);
        s.presets
            .values_mut()
            .for_each(|p| eq::fit_bands(&mut p.bands));
        let engine = Engine::start(s.mute, s.exclude_call_apps);
        Shared::with(s, note, save_blocked, Some(engine))
    }

    /// The UI state for settings `s`; tests pass no engine.
    fn with(s: Settings, note: String, save_blocked: bool, engine: Option<Engine>) -> Shared {
        // the band whose own curve the graph shows starts on one that's in use
        let selected = s.bands.iter().position(|b| b.on);
        // DEFAULT_OUTPUT_CHANGED stays set: the first tick then follows what changed while the app was closed, before
        // autostart opens the saved output at the saved rate
        let (_, default_output, _) = audio::default_output_info();
        Shared {
            new_preset: s.preset.clone(),
            history: History::new(&s),
            s,
            engine,
            running: false,
            dirty_eq: None,
            dirty_save: None,
            save_failed: false,
            save_blocked,
            import_text: None,
            show_settings: false,
            show_help: false,
            note,
            notice: None,
            tcc: tap::tcc_preflight(),
            tcc_checked: Instant::now(),
            tcc_requesting: None,
            last_default_rate: None,
            autostart_checked: false,
            selected,
            dragging: None,
            default_output,
            output_checked: Instant::now(),
            capture_rate: None,
            import_parsed: None,
            quit_error: None,
            status_buf: Status::default(),
            ui_awake: Arc::new(AtomicBool::new(true)),
            hold: Default::default(),
            hold_tick: Instant::now(),
            bars: Default::default(),
            readout: [(-1000.0, -1000.0); 2],
            readout_at: Instant::now(),
            curves: CurveCache::default(),
            plot: PlotCache::default(),
            allow_quit: false,
            has_tray: false,
            usage: usage::Usage::default(),
            analyzer: spectrum::Analyzer::new(),
            mode: ViewMode::Full,
            window_visible: true,
            covered: false,
            popover_opened_at: None,
            pop_h: 600.0,
            full_at: None,
            saved_full_size: FULL_SIZE.into(),
        }
    }

    /// Saves now. A write error stays in `note` until a later save works.
    fn persist(&mut self) -> Result<(), String> {
        self.dirty_save = None;
        let saved = save_unless_blocked(&settings_path(), &mut self.s, self.save_blocked);
        let failed_before = std::mem::replace(&mut self.save_failed, saved.is_err());
        match &saved {
            // any other note, e.g. about a broken settings.json, stays
            Ok(()) if failed_before => self.note.clear(),
            Ok(()) => {}
            Err(e) => self.note = e.clone(),
        }
        saved
    }

    fn send(&self, cmd: Cmd) {
        if let Some(e) = &self.engine {
            let _ = e.tx.send(cmd);
        }
    }

    fn live_rate(&self, capture_rate: Option<u32>) -> u32 {
        if self.running {
            capture_rate.unwrap_or(self.s.samplerate)
        } else {
            self.s.samplerate
        }
    }

    fn active_rate(&self, st: &Status) -> u32 {
        self.live_rate(st.capture_rate)
    }

    fn apply(&mut self) {
        let rate = self.live_rate(self.capture_rate);
        self.send(Cmd::Apply(engine::NativeConfig {
            output: self.s.playback.clone(),
            rate: self.s.samplerate,
            buffer: self.s.chunksize,
            bands: self.s.bands.clone(),
            preamp: eq::effective_preamp_at(&self.s, f64::from(rate)),
            auto_preamp: self.s.auto_preamp,
            bypass: self.s.bypass,
            limiter: self.s.limiter,
            low_latency: self.s.low_latency,
        }));
    }

    fn start(&mut self) {
        self.running = true;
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
            e.set_analyze(shown && self.s.analyzer);
        }
    }

    /// Marks the config changed; it's sent at most every 100 ms so drags don't flood the engine.
    fn touch(&mut self) {
        self.dirty_eq.get_or_insert(Instant::now());
        self.save_soon();
    }

    /// Saves within `SAVE_EVERY` without touching the engine config.
    fn save_soon(&mut self) {
        self.dirty_save.get_or_insert(Instant::now());
    }

    /// Applies and saves now instead of after the 100 ms debounce, for one-shot menu bar actions.
    fn commit(&mut self) {
        self.dirty_eq = None;
        if self.running {
            self.apply();
        }
        let _ = self.persist();
    }

    /// Sends due EQ edits to the engine and writes due saves.
    fn flush(&mut self) {
        let due = |t: Option<Instant>, every| t.is_some_and(|t| t.elapsed() >= every);
        if due(self.dirty_eq, APPLY_EVERY) {
            self.dirty_eq = None;
            if self.running {
                self.apply();
            }
        }
        if due(self.dirty_save, SAVE_EVERY) {
            let _ = self.persist();
        }
    }

    /// Engine status, permission recheck, first-run output pick, following the macOS output, autostart and due
    /// flushes. Runs every frame and on the menu bar timer, so all of it keeps working with the window hidden.
    /// Copies into `st` in place to avoid allocating `Status` vectors and strings on every frame.
    fn tick_into(&mut self, st: &mut Status) {
        match &self.engine {
            None => *st = Status::default(),
            Some(e) => st.clone_from(&e.sh.status.lock().unwrap()),
        }
        self.capture_rate = st.capture_rate;
        let dsp = (st.connected && st.running).then_some(st.load);
        self.usage.sample(dsp);
        if let Some(request) = self.tcc_requesting.take_if(|t| t.is_finished()) {
            if let Ok(Err(e)) = request.join() {
                self.notice = Some((e, Instant::now()));
            }
            self.recheck_tcc();
        } else if self.tcc_requesting.is_none() && self.tcc_checked.elapsed() >= TCC_EVERY {
            self.recheck_tcc();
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
            let (_, name, default_rate) = audio::default_output_info();
            self.default_output = name;
            let update = follow_output_update(
                self.s.follow_default_output,
                self.default_output.as_deref(),
                default_rate,
                self.last_default_rate,
                &self.s.playback,
                self.s.samplerate,
            );
            self.last_default_rate = default_rate;
            if let Some((pb, rate)) = update {
                if let Some(pb) = pb {
                    self.s.playback = pb;
                }
                if let Some(rate) = rate {
                    self.s.samplerate = rate;
                }
                self.commit();
            }
            // an empty initial cache left autostart dormant; the default output now proves one exists
            if needs_device_rescan(&st.playback_devices, self.default_output.as_deref()) {
                self.send(Cmd::RefreshDevices);
            }
        }
        if autostart_now(
            &mut self.autostart_checked,
            self.s.autostart && !self.s.playback.is_empty(),
            st.connected && !st.playback_devices.is_empty(),
            self.tcc,
        ) {
            self.start();
        }
        self.history
            .record(&self.s, Instant::now(), self.dragging.is_some());
        self.flush();
        // runs on every frame and on the menu bar timer, so an engine error or disconnect drops back to idle
        self.sync_poll_rate(st.connected && st.running);
    }

    /// The user picked an output: macOS plays there too, and the sample rate follows the device. The choice
    /// is only stored and applied once macOS accepted the switch.
    fn pick_output(&mut self, target: String) {
        if let Err(e) = audio::set_default_output_by_name(&target) {
            self.notice = Some((e, Instant::now()));
            return;
        }
        self.s.playback = target;
        tap::DEFAULT_OUTPUT_CHANGED.store(false, Ordering::Release);
        let (_, name, rate) = audio::default_output_info();
        self.default_output = name;
        self.output_checked = Instant::now();
        self.last_default_rate = rate;
        if let Some(r) = audio::device_sample_rate(&self.s.playback) {
            self.s.samplerate = r;
        }
        self.commit();
    }

    fn recheck_tcc(&mut self) {
        self.tcc = tap::tcc_preflight();
        self.tcc_checked = Instant::now();
    }

    /// Asks macOS for Audio Capture permission on another thread, so the prompt never blocks the UI.
    fn request_tcc(&mut self) {
        if self.tcc_requesting.is_none() {
            self.tcc_requesting = Some(std::thread::spawn(tap::request_audio_capture_permission));
        }
    }

    fn notes(&self, ui: &mut egui::Ui) {
        let notice = self.notice.as_ref();
        let recent = notice.filter(|(_, at)| at.elapsed() < NOTICE_FOR);
        for text in [Some(&self.note), recent.map(|(text, _)| text)] {
            if let Some(text) = text.filter(|t| !t.is_empty()) {
                ui.label(RichText::new(text).small().weak());
            }
        }
    }

    /// Permission notice with Recheck, and with Grant while macOS can still ask, shown until Audio Capture is granted.
    fn tcc_banner(&mut self, ui: &mut egui::Ui) {
        let text = match self.tcc {
            tap::TccStatus::Granted => return,
            tap::TccStatus::Denied => {
                "Audio Capture is denied: allow EON EQ in System Settings › Privacy & Security › \
                 Screen & System Audio Recording › System Audio Recording Only"
            }
            tap::TccStatus::Unavailable => {
                "Audio Capture permission can't be read (needs macOS 14.2+)"
            }
            tap::TccStatus::Unknown => "EON EQ needs Audio Capture permission to hear system audio",
        };
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(WARN, text);
            let busy = self.tcc_requesting.is_some();
            if self.tcc == tap::TccStatus::Unknown
                && ui
                    .add_enabled(!busy, egui::Button::new("Grant Audio Capture…"))
                    .on_hover_text(
                        "Ask macOS for permission to capture system audio with a process tap",
                    )
                    .on_disabled_hover_text("Waiting for your answer to the macOS question")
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
            tray::START => {
                // the native menu can be clicked before the periodic tray update disabled it
                let connected = self
                    .engine
                    .as_ref()
                    .is_some_and(|e| e.sh.status.lock().unwrap().connected);
                self.recheck_tcc();
                match start_disabled_reason(
                    connected,
                    &self.s.playback,
                    self.tcc == tap::TccStatus::Granted,
                ) {
                    Some(why) => self.notice = Some((why.into(), Instant::now())),
                    None => self.start(),
                }
            }
            tray::OPEN | tray::HELP => self.open_full(ctx, id == tray::HELP),
            tray::QUIT => self.request_quit(ctx),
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
                self.full_at = Some(full_rect_on(sc, self.saved_full_size));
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
        let zoom = ctx.zoom_factor().max(0.1);
        let min = Vec2::from(FULL_SIZE) / zoom;
        // only a popover needs the window rebuilt; an open editor keeps the size the user gave it
        if self.mode == ViewMode::Popover {
            let size = self.full_at.map_or(self.saved_full_size, |r| r.size());
            for c in [
                V::Decorations(true),
                V::WindowLevel(egui::WindowLevel::Normal),
                V::Resizable(true),
                V::MinInnerSize(min),
                V::InnerSize(size / zoom),
            ] {
                ctx.send_viewport_cmd(c);
            }
            if let Some(r) = self.full_at {
                ctx.send_viewport_cmd(V::OuterPosition(r.min / zoom));
            }
        } else if !self.window_visible && !fullscreen(ctx) {
            // `hide` shrank it
            ctx.send_viewport_cmd(V::MinInnerSize(min));
            ctx.send_viewport_cmd(V::InnerSize(self.saved_full_size / zoom));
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

    fn remember_full_size(&mut self, ctx: &egui::Context) {
        let inner = ctx.input(|i| i.viewport().inner_rect);
        let showing = self.window_visible && self.mode == ViewMode::Full && !fullscreen(ctx);
        self.saved_full_size = full_size(self.saved_full_size, inner, ctx.zoom_factor(), showing);
    }

    fn hide(&mut self, ctx: &egui::Context) {
        use egui::ViewportCommand as V;
        self.remember_full_size(ctx);
        ctx.send_viewport_cmd(V::Visible(false));
        if !fullscreen(ctx) {
            ctx.send_viewport_cmd(V::MinInnerSize(Vec2::splat(HIDDEN_SIDE)));
            ctx.send_viewport_cmd(V::InnerSize(Vec2::splat(HIDDEN_SIDE)));
        }
        self.window_visible = false;
        self.dragging = None;
        self.sync_poll_rate(false);
    }

    /// Stops our engine and removes the tap. Safe to call again: later calls do nothing.
    fn finish_quit(&mut self) {
        // Drop fades out and closes the devices, which destroys the tap
        self.engine = None;
        self.dirty_save = None;
        self.save_failed = false;
        self.quit_error = None;
        self.allow_quit = true;
    }

    /// Explicit Quit: save first; a failed save keeps the app open with Retry / Quit without saving.
    fn request_quit(&mut self, ctx: &egui::Context) {
        let result = if self.dirty_save.is_some() || self.save_failed {
            self.persist()
        } else {
            Ok(())
        };
        match result {
            Ok(()) => {
                self.finish_quit();
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Err(e) => {
                self.quit_error = Some(e);
                self.open_full(ctx, false);
            }
        }
    }

    /// Exit path (on_exit): save best effort, stop the engine and let the app close.
    fn quit(&mut self) {
        if self.dirty_save.is_some() || self.save_failed {
            let _ = self.persist();
        }
        self.finish_quit();
    }

    /// Shown over the window when an explicit Quit couldn't save.
    fn quit_error_window(&mut self, ctx: &egui::Context) {
        let Some(err) = self.quit_error.clone() else {
            return;
        };
        let (mut retry, mut discard) = (false, false);
        egui::Window::new("Couldn't save settings")
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(RichText::new(err).color(ERR));
                ui.label("Your edits are still open. Retry saving, or quit without saving them.");
                ui.horizontal(|ui| {
                    retry = ui.button("Retry save").clicked();
                    discard = ui.button("Quit without saving").clicked();
                });
            });
        if retry {
            match self.persist() {
                Ok(()) => {
                    self.finish_quit();
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                Err(e) => self.quit_error = Some(e),
            }
        } else if discard {
            self.finish_quit();
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn header(&mut self, ui: &mut egui::Ui, st: &Status) {
        ui.horizontal(|ui| {
            // the buttons take their room first, so a long status line is cut short instead of running under them
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let size = Vec2::new(84.0, 28.0);
                let start = egui::Button::new(big("Start", skin().bg)).fill(skin().accent);
                let stop = egui::Button::new(big("Stop", skin().ink));
                self.start_stop(ui, st, start.min_size(size), stop.min_size(size));
                if ui
                    .add(eq_button(self.s.bypass, Vec2::new(104.0, 28.0)))
                    .on_hover_text(EQ_TIP)
                    .clicked()
                {
                    self.toggle_bypass();
                }
                if ui
                    .add(egui::Button::new("Settings").min_size(Vec2::new(0.0, 28.0)))
                    .on_hover_text("Output, sample rate, buffer and startup")
                    .clicked()
                {
                    self.show_settings = !self.show_settings;
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                    self.status_line(ui, st);
                });
            });
        });
        if let Some(e) = engine_error(st) {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(ERR, e);
                self.help_button(ui);
            });
        }
        self.tcc_banner(ui);
        if let Some(hint) = self.virtual_output_hint() {
            ui.colored_label(WARN, hint);
        }
    }

    /// Engine lamp and state, then the output rate, the usage line and the underrun count.
    fn status_line(&mut self, ui: &mut egui::Ui, st: &Status) {
        let (lamp, state) = engine_state(st, self.running);
        let (r, lamp_resp) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
        lamp_resp.on_hover_text(STATE_TIP);
        ui.painter().circle_filled(r.center(), 4.5, lamp);
        ui.label(RichText::new(state).font(strong(16.0)).color(skin().ink))
            .on_hover_text(STATE_TIP);
        if !st.connected {
            return;
        }
        let item = |ui: &mut egui::Ui, text: &str, warn: bool| {
            ui.add_space(6.0);
            let color = if warn { WARN } else { skin().ink_dim };
            ui.label(RichText::new(text).monospace().color(color))
        };
        let configured = self.s.samplerate;
        // tips that quote live values are only formatted while shown
        if let Some(rate) = st.capture_rate {
            // only the rate mismatch warns here
            if rate_mismatch(rate, configured) {
                item(ui, &format!("{rate} Hz ≠ {configured} Hz"), true).on_hover_ui(|ui| {
                    ui.label(format!(
                        "The output runs at {rate} Hz but the configured rate is {configured} Hz. \
                         The EQ follows the output; pick {rate} Hz as Sample rate, or turn on Follow \
                         macOS default output."
                    ));
                });
                self.help_button(ui);
            } else {
                item(ui, &format!("{rate} Hz"), false).on_hover_text(RATE_TIP);
            }
        }
        if let Some((text, tip)) = latency(st) {
            item(ui, &text, false).on_hover_text(tip);
        }
        if st.underruns > 0 {
            item(ui, &format!("underruns {}", st.underruns), false).on_hover_text(UNDERRUN_TIP);
        }
        item(ui, self.usage.line(), false).on_hover_text(USAGE_TIP);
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
            .on_hover_text("Start processing with the current settings")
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

    /// Right-hand output section: in/out meters, preamp, mute, clip counter. Returns true if the preamp changed.
    fn io_strip(&mut self, ui: &mut egui::Ui, st: &Status) -> bool {
        // what the preamp rows, Mute and the clip counter need below the meters
        let h = (ui.available_height() - 176.0).max(120.0);
        meters(
            ui,
            h,
            [
                (&self.bars[0].0, &self.bars[0].1, &self.hold[0]),
                (&self.bars[1].0, &self.bars[1].1, &self.hold[1]),
            ],
            self.readout,
        );
        ui.separator();
        let changed = self.preamp(ui, self.active_rate(st));
        ui.add_space(2.0);
        let b = mute_button(self.s.mute, Vec2::new(ui.available_width(), 30.0));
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
    fn preamp(&mut self, ui: &mut egui::Ui, rate: u32) -> bool {
        let mut changed = false;
        let curves = self.curves.get(&self.s, rate);
        let (pre, limiter) = (curves.pre, curves.limiting && !self.s.bypass);
        ui.horizontal(|ui| {
            let name = ui.label(cap("PREAMP")).id;
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.s.auto_preamp {
                    ui.label(
                        RichText::new(format!("{pre:.1} dB"))
                            .monospace()
                            .color(skin().ink),
                    );
                } else {
                    let manual = ui
                        .add(
                            egui::DragValue::new(&mut self.s.preamp)
                                .range(eq::PREAMP_MIN..=0.0)
                                .speed(0.1)
                                .suffix(" dB"),
                        )
                        .labelled_by(name)
                        .on_hover_text("Manual preamp (-30 to 0 dB)");
                    if manual.changed() && !self.s.preamp.is_finite() {
                        self.s.preamp = if pre.is_finite() { pre } else { 0.0 };
                    }
                    changed |= manual.changed();
                }
            });
        });
        let was_auto = self.s.auto_preamp;
        let auto_changed = switch(ui, &mut self.s.auto_preamp, "Auto")
            .on_hover_text(
                "Turn everything down by the largest EQ boost, so the limiter has little to do",
            )
            .changed();
        if auto_changed {
            if was_auto && !self.s.auto_preamp {
                // keep playback level where Auto had it instead of jumping to 0 dB
                self.s.preamp = manual_preamp_from_auto(pre);
            }
            changed = true;
        }
        let (text, color, tip) = if !self.s.limiter {
            (
                "Limiter off",
                if limiter { ERR } else { skin().ink_dim },
                "Peaks above 0 dB clip and distort. Use Auto or lower the preamp, or turn the limiter on.",
            )
        } else if limiter {
            (
                "Limiter active",
                skin().accent,
                "The EQ boosts more than the preamp takes away, so loud peaks are turned down instead of clipping. \
                 Lower the preamp or use Auto to keep the full dynamics.",
            )
        } else {
            (
                "Limiter ready",
                skin().ink,
                "The preamp covers the EQ's boost, so only a rare peak of a loud song is turned down.",
            )
        };
        changed |= switch(ui, &mut self.s.limiter, RichText::new(text).color(color))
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
        let mut picked = None;
        ui.label(cap("AUDIO"));
        egui::Grid::new("dev")
            .num_columns(2)
            .spacing([16.0, 6.0])
            .show(ui, |ui| {
                ui.label("Input");
                ui.horizontal(|ui| {
                    let input = if st.running {
                        "System audio (active)"
                    } else {
                        "System audio (off)"
                    };
                    ui.label(input).on_hover_text(
                        "Every app's audio, from the process tap or from EON EQ.driver with Low latency",
                    );
                    if ui
                        .button("Rescan")
                        .on_hover_text("Refresh the output list")
                        .clicked()
                    {
                        self.send(Cmd::RefreshDevices);
                    }
                });
                ui.end_row();
                ui.label("Output (speakers/DAC)");
                let mut choice = self.s.playback.clone();
                if device_combo(
                    ui,
                    "pb",
                    &mut choice,
                    &st.playback_devices,
                    240.0,
                    "Real output that plays the EQ'd audio (speakers, headphones or DAC); also becomes the macOS \
                     output",
                ) {
                    picked = Some(choice);
                }
                ui.end_row();
                ui.label("Sample rate");
                egui::ComboBox::from_id_salt("sr")
                    .width(240.0)
                    .selected_text(format!("{} Hz", self.s.samplerate))
                    .show_ui(ui, |ui| {
                        for r in [44100, 48000, 88200, 96000] {
                            changed |= ui
                                .selectable_value(&mut self.s.samplerate, r, format!("{r} Hz"))
                                .changed();
                        }
                    })
                    .response
                    .on_hover_text(
                        "Processing rate; follows the output device when you pick it or with Follow macOS default \
                         output",
                    );
                ui.end_row();
                ui.label("Buffer (chunksize)");
                egui::ComboBox::from_id_salt("cs")
                    .width(240.0)
                    .selected_text(format!("{} frames", self.s.chunksize))
                    .show_ui(ui, |ui| {
                        for c in CHUNKSIZES {
                            changed |= ui
                                .selectable_value(&mut self.s.chunksize, c, format!("{c} frames"))
                                .changed();
                        }
                    })
                    .response
                    .on_hover_text(
                        "IO buffer in frames; smaller means lower latency. Raise it if underruns occur.",
                    );
                ui.end_row();
            });
        ui.add_space(8.0);
        ui.label(cap("ROUTING"));
        let follow = switch(
            ui,
            &mut self.s.follow_default_output,
            "Follow macOS default output",
        )
        .on_hover_text("Output and sample rate track the macOS default output (checked every 2 s).")
        .changed();
        if follow {
            // take the rate it has now, too
            self.last_default_rate = None;
            changed = true;
        }
        if switch(
            ui,
            &mut self.s.exclude_call_apps,
            "Exclude call apps (FaceTime, Zoom, KakaoTalk...)",
        )
        .on_hover_text(
            "Call audio skips the EQ and plays directly, so echo cancellation keeps working. \
             With Low latency on, EON EQ switches to the tap while a call app uses the microphone, \
             and back afterwards.",
        )
        .changed()
        {
            self.send(Cmd::SetExcludeCallApps(self.s.exclude_call_apps));
            self.save_soon();
        }
        ui.horizontal(|ui| {
            changed |= switch(
                ui,
                &mut self.s.low_latency,
                "Low latency (needs EON EQ.driver)",
            )
            .on_hover_text(
                "macOS plays into a virtual output that EON EQ reads directly: about 12 ms instead of 54. \
                 Apps set to a particular output skip the EQ. With Exclude call apps on, EON EQ switches to the tap \
                 while a call app uses the microphone, and back afterwards; otherwise call apps go through the EQ too.",
            )
            .changed();
            if !st.low_latency.is_empty() {
                ui.label(RichText::new(st.low_latency).small().color(skin().ink_dim));
            }
        });
        ui.add_space(8.0);
        ui.label(cap("STARTUP"));
        if switch(
            ui,
            &mut self.s.autostart,
            "Start processing when the app opens",
        )
        .on_hover_text("Start processing at launch once Audio Capture is granted.")
        .changed()
        {
            self.save_soon();
        }
        if switch(ui, &mut self.s.start_hidden, "Start hidden in menu bar")
            .on_hover_text("Open in the menu bar without showing this window.")
            .changed()
        {
            self.save_soon();
        }
        ui.add_space(8.0);
        ui.label(cap("LOOK"));
        ui.horizontal(|ui| {
            ui.label("Skin");
            let mut name = skin().name;
            egui::ComboBox::from_id_salt("skin")
                .selected_text(name)
                .show_ui(ui, |ui| {
                    for s in &SKINS {
                        ui.selectable_value(&mut name, s.name, s.name);
                    }
                })
                .response
                .on_hover_text("Colours of the window. The menu bar icon keeps its own.");
            if name != skin().name {
                self.s.skin = name.into();
                SKIN.store(skin_index(name), Ordering::Relaxed);
                restyle(ui.ctx());
                // its colours are baked into the mesh
                self.plot = PlotCache::default();
                self.save_soon();
            }
        });
        ui.add_space(8.0);
        ui.label(
            RichText::new(
                "System audio comes from a Core Audio Process Tap (macOS 14.2+), or from EON EQ.driver. \
                 Grant Audio Capture once; after Stop or Quit audio plays directly again.",
            )
            .small()
            .weak(),
        );
        if let Some(target) = picked {
            self.pick_output(target);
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
            ui.label(cap("PRESET"));
            ui.add_enabled_ui(!self.s.presets.is_empty(), |ui| {
                egui::ComboBox::from_id_salt("preset")
                    // gives way in a zoomed-in window, so the buttons beside it don't overlap
                    .width((ui.available_width() - 310.0).clamp(120.0, 200.0))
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
                    .on_hover_text("Switch saved EQ curves; '*' marks unsaved changes")
                    .on_disabled_hover_text("Save the current EQ to make the first preset");
            });
            // the preset is the one framed control here
            quiet(ui);
            egui::containers::menu::MenuButton::new("Save")
                .config(
                    egui::containers::menu::MenuConfig::new()
                        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside),
                )
                .ui(ui, |ui| self.save_preset(ui))
                .0
                .on_hover_text("Save the current EQ as a preset");
            for (redo, label, tip, none) in [
                (
                    false,
                    "Undo",
                    "Take back the last EQ change (Cmd+Z)",
                    "No EQ change to take back (Cmd+Z)",
                ),
                (
                    true,
                    "Redo",
                    "Put the EQ change back (Shift+Cmd+Z)",
                    "No EQ change to put back (Shift+Cmd+Z)",
                ),
            ] {
                let steps = if redo {
                    &self.history.redo
                } else {
                    &self.history.undo
                };
                if ui
                    .add_enabled(!steps.is_empty(), egui::Button::new(label))
                    .on_hover_text(tip)
                    .on_disabled_hover_text(none)
                    .clicked()
                {
                    self.undo(redo);
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.menu_button("More", |ui| changed |= self.more_menu(ui))
                    .response
                    .on_hover_text(
                        "Import, copy or reset the EQ, delete the preset, troubleshooting",
                    );
                if switch(ui, &mut self.s.analyzer, "Analyzer")
                    .on_hover_text(ANALYZER_TIP)
                    .changed()
                {
                    self.save_soon();
                }
            });
        });
        changed
    }

    /// Name field and button under Save; the loaded preset's name is filled in, so saving again updates it.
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
                let _ = self.persist();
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
            self.notice = Some(("EQ copied as Equalizer APO text".into(), Instant::now()));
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
            let _ = self.persist();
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
    fn curve(&mut self, ui: &mut egui::Ui, height: f32, rate: u32) -> bool {
        let fs = f64::from(rate);
        let mut changed = false;
        let mut scroll_q = false;

        let well = Frame::new()
            .fill(skin().well)
            .corner_radius(6)
            .inner_margin(Margin {
                left: 6,
                right: 16,
                top: 8,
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
            let Vec2 { x: dx, y: dy } = ui.ctx().input(|inp| inp.smooth_scroll_delta);
            // a sideways swipe scrolls a zoomed-in editor
            if resp.hovered()
                && dy.abs() > dx.abs()
                && let Some(i) = self.selected
            {
                let b = &mut self.s.bands[i];
                let q = (b.q * (dy as f64 * 0.004).exp()).clamp(eq::Q_MIN, eq::Q_MAX);
                // finer than shown, so a slow scroll adds up
                let q = (q * 1e4).round() / 1e4;
                scroll_q = true;
                if q != b.q {
                    b.q = q;
                    changed = true;
                }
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
                    skin().ink_dim,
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
                    skin().ink_dim,
                );
            }
            // grid and curves are tessellated once per change, then repainted as one mesh
            let ppp = ui.ctx().pixels_per_point();
            let version = self.curves.get(&self.s, rate).version;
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
                let c = curves.get(s, rate);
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
                    skin().ink_dim.gamma_multiply(0.14),
                )));
                under.add(Shape::line(
                    pre,
                    Stroke::new(1.0, skin().ink_dim.gamma_multiply(0.35)),
                ));
                if !s.mute {
                    let mut post = Vec::with_capacity(c.full.len());
                    post.extend(live().map(|((&x, &db), p)| {
                        let eq = if s.bypass { 0.0 } else { p[1] };
                        at(x, db as f64 + eq + c.pre)
                    }));
                    under.add(Shape::line(
                        post,
                        Stroke::new(1.0, skin().ink.gamma_multiply(0.55)),
                    ));
                }
            }
            // clipped to the graph: curves past ±15 dB leave it instead of running along its edge
            ui.painter_at(r).add(Shape::Mesh(
                self.plot
                    .get(key, || plot_mesh(r, ppp, curves, s, rate, selected)),
            ));
            for (i, b) in self.s.bands.iter().enumerate() {
                let Some(p) = handle(b) else {
                    continue;
                };
                let radius = if selected == Some(i) { 10.0 } else { 8.0 };
                // the number rides in the dot, so neighbours never cover each other's label; hollow = band off
                painter.circle_filled(p, radius + 2.0, skin().well);
                let ink = if b.on {
                    painter.circle_filled(p, radius, band_color(i));
                    skin().well
                } else {
                    painter.circle_stroke(p, radius, Stroke::new(1.0, skin().ink_dim));
                    skin().ink_dim
                };
                painter.text(p, Align2::CENTER_CENTER, BAND_NUMBERS[i], strong(12.0), ink);
            }
            if let Some(p) = resp.hover_pos() {
                painter.text(
                    r.right_top() + Vec2::new(-6.0, 4.0),
                    Align2::RIGHT_TOP,
                    format!("{:.0} Hz  {:+.1} dB", freq_of_x(r, p.x), db_of_y(r, p.y)),
                    mono(11.0),
                    skin().ink,
                );
            }
            // only on a dot: over the open graph a tip would cover the curve
            if let Some(i) = nearest {
                let b = &self.s.bands[i];
                resp.on_hover_ui_at_pointer(|ui| {
                    ui.label(band_tip(i, b));
                });
            }
        });
        if scroll_q {
            // the wheel edits Q here; don't let the page scroll too
            ui.ctx().input_mut(|i| i.smooth_scroll_delta = Vec2::ZERO);
        }
        changed
    }

    /// One column per band: the numbered lamp switches it, the glyph picks its filter type, and frequency, gain and Q
    /// are edited in place. Returns true if the EQ changed.
    fn band_strip(&mut self, ui: &mut egui::Ui, rate: u32) -> bool {
        let fs = f64::from(rate);
        let mut changed = false;
        let (strip, _) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), STRIP_H), Sense::hover());
        let w = strip.width() / eq::N_BANDS as f32;
        let p = ui.painter().clone();
        // styled once for all the numbers: no frame until hovered, units in the digits' own face, and rows short
        // enough for three in a column
        let numbers = &mut ui.new_child(egui::UiBuilder::new().max_rect(strip));
        quiet(numbers);
        numbers.style_mut().override_font_id = Some(mono(12.0));
        let sp = numbers.spacing_mut();
        (sp.item_spacing.y, sp.button_padding, sp.interact_size.y) =
            (0.0, Vec2::new(2.0, 2.0), FIELD_H);
        for (i, b) in self.s.bands.iter_mut().enumerate() {
            let col = Rect::from_min_size(
                strip.min + Vec2::new(i as f32 * w, 0.0),
                Vec2::new(w, STRIP_H),
            );
            let id = ui.scope_id().with(("band", i));
            let resp = ui.interact(col, id, Sense::click());
            let lamp = col.left_top() + Vec2::new(17.0, 21.0);
            let switch = ui
                .interact(
                    Rect::from_center_size(lamp, Vec2::splat(26.0)),
                    id.with("on"),
                    Sense::click(),
                )
                .on_hover_text("Switch this band on or off");
            // starts right of the lamp even in a column that zoom made narrow
            let glyph = Rect::from_x_y_ranges(
                (col.right() - 44.0).max(col.left() + 32.0)..=col.right() - 6.0,
                lamp.y - 12.0..=lamp.y + 12.0,
            );
            let kind = ui
                .interact(glyph, id.with("kind"), Sense::click())
                .on_hover_text(kind_tooltip(b.kind));
            let selected = self.selected == Some(i);
            resp.widget_info(|| {
                let name = format!("Band {}", i + 1);
                egui::WidgetInfo::selected(egui::Role::Button, true, selected, name)
            });
            switch.widget_info(|| {
                let name = format!("Band {} on", i + 1);
                egui::WidgetInfo::selected(egui::Role::CheckBox, true, b.on, name)
            });
            kind.widget_info(|| {
                let name = format!("Band {} filter type: {}", i + 1, b.kind.label());
                egui::WidgetInfo::labeled(egui::Role::Button, true, name)
            });
            if switch.clicked() {
                b.on = !b.on;
                changed = true;
            }

            let color = band_color(i);
            if selected {
                p.rect_filled(col, 0.0, skin().raised);
            }
            // the band's colour runs along the top of its column while it is on
            let rule = if b.on { color } else { skin().line };
            p.hline(
                col.x_range().shrink(1.0),
                col.top() + 1.0,
                Stroke::new(2.0, rule),
            );
            // hollow = band off, as on the graph
            let num = if b.on {
                p.circle_filled(lamp, 9.5, color);
                skin().well
            } else {
                p.circle_stroke(lamp, 9.0, Stroke::new(1.0, skin().off));
                skin().ink_dim
            };
            p.text(
                lamp,
                Align2::CENTER_CENTER,
                BAND_NUMBERS[i],
                strong(13.0),
                num,
            );
            if kind.hovered() || kind.has_focus() {
                p.rect_filled(glyph, 4.0, skin().hover);
            }
            if switch.hovered() || switch.has_focus() {
                let ring = if switch.has_focus() {
                    skin().accent
                } else {
                    skin().off
                };
                p.circle_stroke(lamp, 12.0, Stroke::new(1.0, ring));
            }
            if resp.has_focus() {
                p.rect_stroke(
                    col,
                    0.0,
                    Stroke::new(1.0, skin().accent),
                    egui::StrokeKind::Inside,
                );
            }
            let curve = Rect::from_center_size(
                glyph.center(),
                Vec2::new((glyph.width() - 10.0).min(28.0), 13.0),
            );
            p.add(kind_glyph(b, curve, if b.on { color } else { skin().off }));
            egui::Popup::menu(&kind).show(|ui| {
                for k in Kind::ALL {
                    if kind_row(ui, k, b, color) {
                        b.kind = k;
                        changed = true;
                        ui.close();
                    }
                }
            });

            let rows = Rect::from_min_max(
                pos2(col.left() + 4.0, col.top() + 38.0),
                pos2(col.right() - 4.0, col.bottom()),
            );
            let ui = &mut numbers.new_child(
                egui::UiBuilder::new()
                    .id_salt(i)
                    .max_rect(rows)
                    .layout(egui::Layout::top_down_justified(egui::Align::Center)),
            );
            if !b.on {
                ui.visuals_mut().override_text_color = Some(skin().ink_dim);
            }
            let n = i + 1;
            // never finer than the 0.1 Hz the value is rounded to, or an arrow key's step would round back
            let speed = (b.freq * 0.005).max(0.1);
            let (freq, freq_changed) = field(
                ui,
                || format!("Band {n} frequency"),
                "Center or corner frequency (drag, or double-click to type)",
                &mut b.freq,
                eq::FREQ_MIN..=eq::freq_max(fs),
                freq_text,
                |v| v.speed(speed).suffix(" Hz"),
            );
            if freq_changed {
                b.freq = (b.freq * 10.0).round() / 10.0;
            }
            let (gain, gain_changed) = if b.kind.has_gain() {
                let (gain, changed) = field(
                    ui,
                    || format!("Band {n} gain"),
                    "Boost or cut (-24 to +12 dB)",
                    &mut b.gain,
                    eq::GAIN_MIN..=eq::GAIN_MAX,
                    |g| format!("{g:+.1}"),
                    // one step is the 0.1 dB the value is rounded to, so an arrow key always moves it
                    |v| v.speed(0.1).max_decimals(1).suffix(" dB"),
                );
                if changed {
                    b.gain = (b.gain * 10.0).round() / 10.0;
                }
                (gain, changed)
            } else {
                let none = ui.add_sized(
                    [rows.width(), FIELD_H],
                    egui::Label::new(RichText::new("—").monospace().color(skin().off)),
                );
                (none.on_hover_text("Pass filters have no gain"), false)
            };
            let (q, q_changed) = field(
                ui,
                || format!("Band {n} Q"),
                "Filter width: low = wide, high = narrow. Scrolling over the graph changes it too.",
                &mut b.q,
                eq::Q_MIN..=eq::Q_MAX,
                |q| format!("{q:.2}"),
                |v| v.speed(0.01).prefix("Q ").fixed_decimals(2),
            );
            if q_changed {
                b.q = (b.q * 100.0).round() / 100.0;
            }
            let fields = [&freq, &gain, &q];
            changed |= freq_changed || gain_changed || q_changed;
            let touched = |r: &&egui::Response| r.clicked() || r.drag_started() || r.gained_focus();
            if resp.clicked() || switch.clicked() || kind.clicked() || fields.iter().any(touched) {
                self.selected = Some(i);
            }
        }
        for i in 1..eq::N_BANDS {
            let x = strip.left() + i as f32 * w;
            p.vline(
                x,
                strip.y_range().shrink(8.0),
                Stroke::new(1.0, skin().line),
            );
        }
        changed
    }
}

/// The graph and the band strip scroll sideways instead of getting narrower: eight columns of "600.4 Hz".
const EDITOR_MIN_W: f32 = 488.0;

/// Height of one number in the band strip.
const FIELD_H: f32 = 21.0;

/// What a band's dot on the graph is set to, and what the mouse does there.
fn band_tip(i: usize, b: &Band) -> String {
    let (n, kind, freq) = (i + 1, b.kind.label(), freq_text(b.freq));
    let (gain, drag) = if b.kind.has_gain() {
        (format!(", {:+.1} dB", b.gain), "frequency and gain")
    } else {
        (String::new(), "frequency")
    };
    let off = if b.on { "" } else { " (off)" };
    format!(
        "Band {n}{off}: {kind}, {freq} Hz{gain}, Q {:.2}\nDrag to change {drag}. Click to select, then scroll to change Q.",
        b.q
    )
}

/// An editable number shown as `text`, whose accessible name is `name`. True after an edit, which stays in `range`.
fn field(
    ui: &mut egui::Ui,
    name: impl Fn() -> String,
    tip: &str,
    value: &mut f64,
    range: std::ops::RangeInclusive<f64>,
    text: impl Fn(f64) -> String,
    number: impl for<'a> FnOnce(egui::DragValue<'a>) -> egui::DragValue<'a>,
) -> (egui::Response, bool) {
    let old = *value;
    let resp = ui
        .add(number(
            // showing a value must not change it: a lower sample rate shrinks the range for a while
            egui::DragValue::new(value)
                .range(range.clone())
                .clamp_existing_to_range(false)
                .custom_formatter(|v, _| text(v)),
        ))
        .on_hover_text(tip);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::SpinButton, ui.is_enabled(), name()));
    if resp.changed() {
        // egui leaves arrow keys and VoiceOver steps unclamped then; TextEdit can also produce NaN/inf
        *value = clamp_edit(old, *value, *range.start(), *range.end());
    }
    // egui reads the text back when the focus leaves, which would round or clamp a number nobody edited
    let shown = text(old).parse::<f64>();
    if resp.lost_focus() && shown.is_ok_and(|v| v.clamp(*range.start(), *range.end()) == *value) {
        *value = old;
    }
    if !value.is_finite() {
        *value = clamp_edit(old, *value, *range.start(), *range.end());
    }
    let changed = *value != old;
    (resp, changed)
}

/// One filter type in a band's type menu: a lamp on the current one, its response curve and its name. Returns true
/// when it is picked.
fn kind_row(ui: &mut egui::Ui, k: Kind, b: &Band, color: Color32) -> bool {
    let (r, resp) = ui.allocate_exact_size(Vec2::new(150.0, 26.0), Sense::click());
    let on = b.kind == k;
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, on, k.label()));
    let p = ui.painter();
    if resp.hovered() || resp.has_focus() {
        p.rect_filled(r, 4.0, skin().hover);
    }
    let y = r.center().y;
    if on {
        p.circle_filled(pos2(r.left() + 9.0, y), 3.5, skin().accent);
    }
    let shape = Band {
        kind: k,
        ..b.clone()
    };
    let curve = Rect::from_center_size(pos2(r.left() + 36.0, y), Vec2::new(28.0, 13.0));
    p.add(kind_glyph(
        &shape,
        curve,
        if on { color } else { skin().ink_dim },
    ));
    p.text(
        pos2(r.left() + 60.0, y),
        Align2::LEFT_CENTER,
        k.label(),
        FontId::proportional(13.0),
        if on { skin().ink } else { skin().ink_dim },
    );
    resp.on_hover_text(kind_tooltip(k)).clicked()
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
    &table[kind as usize * 2 + usize::from(cut)]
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
                      Peak Hold. Number above: Peak, below: RMS (dBFS). Stuck at -inf? Grant Audio Capture permission.";
const OUT_TIP: &str = "Post-EQ playback level sent to the DAC. Solid bar: RMS. Bright segment: Peak. Tick: 2 s \
                       Peak Hold. Number above: Peak, below: RMS (dBFS). Amber above -6 dBFS, red above -2 dBFS.";

/// L/R meters for capture and playback over -60..0 dBFS around one shared scale: dim RMS bar, bright peak segment,
/// peak-hold tick, the side's peak above and its RMS below.
fn meters(
    ui: &mut egui::Ui,
    height: f32,
    sides: [(&[f32], &[f32], &PeakHold); 2],
    readouts: [(f32, f32); 2],
) {
    let (gap, scale_w) = (3.0, 26.0);
    let pair_w = ((ui.available_width() - scale_w) / 2.0).max(30.0);
    let bar_w = (pair_w - gap) / 2.0;
    let (rect, _) =
        ui.allocate_exact_size(Vec2::new(scale_w + pair_w * 2.0, height), Sense::hover());
    let p = ui.painter_at(rect);
    let (top, bot) = (rect.top() + METER_HEAD, rect.bottom() - METER_FOOT);
    let y_of = |db: f32| bot - (db.clamp(-60.0, 0.0) + 60.0) / 60.0 * (bot - top);
    for (db, label) in METER_SCALE {
        p.text(
            egui::pos2(rect.center().x, y_of(db)),
            Align2::CENTER_CENTER,
            label,
            mono(9.5),
            skin().ink_dim,
        );
    }
    for (k, (label, (peaks, rms, hold))) in ["IN", "OUT"].into_iter().zip(sides).enumerate() {
        let (max_peak, max_rms) = readouts[k];
        let x0 = rect.left() + k as f32 * (pair_w + scale_w);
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
            strong(10.5),
            skin().ink_dim,
        );
        p.text(
            egui::pos2(mid, rect.top() + 14.0),
            Align2::CENTER_TOP,
            db_text(max_peak),
            mono(13.0),
            skin().ink,
        );
        // an idle engine reports no channels; the bars just stay dark
        for ch in 0..2 {
            let peak = peaks.get(ch).copied().unwrap_or(-1000.0);
            let level = rms.get(ch).copied().unwrap_or(-1000.0).min(peak);
            let x = x0 + ch as f32 * (bar_w + gap);
            let span = |lo: f32, hi: f32| {
                egui::Rect::from_min_max(egui::pos2(x, y_of(hi)), egui::pos2(x + bar_w, y_of(lo)))
            };
            p.rect_filled(span(-60.0, 0.0), 1.0, skin().well);
            fill_zones(&p, span, -60.0, level, 0.4);
            fill_zones(&p, span, level.max(-60.0), peak, 0.9);
            let held = hold.get(ch);
            if held > -60.0 {
                p.hline(x..=x + bar_w, y_of(held), Stroke::new(2.0, zone(held)));
            }
        }
        // the scale's marks cut the bars, so a level reads off them directly
        for (db, _) in &METER_SCALE[1..7] {
            p.hline(x0..=x0 + pair_w, y_of(*db), Stroke::new(1.0, skin().bg));
        }
        p.text(
            egui::pos2(mid, bot + 5.0),
            Align2::CENTER_TOP,
            format!("RMS {:>5}", db_text(max_rms)),
            mono(9.5),
            skin().ink_dim,
        );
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
    let mut picked = false;
    egui::ComboBox::from_id_salt(id)
        .width(width)
        .selected_text(value.as_str())
        .show_ui(ui, |ui| {
            for o in options {
                let selected = value == o;
                if ui.selectable_label(selected, o).clicked() {
                    *value = o.clone();
                    picked = true;
                    ui.close();
                }
            }
        })
        .response
        .on_hover_text(tip);
    picked
}

/// Measured capture rate differing from the configured rate by more than 1% means the devices disagree.
fn rate_mismatch(measured: u32, configured: u32) -> bool {
    measured.abs_diff(configured) > configured / 100
}

/// Lamp colour and text for the engine's state; `running` is false until Start and after Stop.
fn engine_state(st: &Status, running: bool) -> (Color32, &'static str) {
    match (st.connected, st.running) {
        (false, _) => (skin().off, "Starting…"),
        (true, true) => (OK, "Running"),
        (true, false) if !running => (skin().off, "Stopped"),
        (true, false) => (WARN, "Inactive"),
    }
}

/// The latency to show and its tip; None while nothing plays through the engine.
fn latency(st: &Status) -> Option<(String, &'static str)> {
    match st.latency_ms {
        Some(ms) => Some((format!("{ms:.1} ms"), LATENCY_TIP)),
        None => st.running.then(|| ("via tap".into(), TAP_LATENCY_TIP)),
    }
}

/// The engine's error, if it has one.
fn engine_error(st: &Status) -> Option<&str> {
    (!st.error.is_empty()).then_some(st.error.as_str())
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
        let left =
            |t: Option<Instant>, every: Duration| t.map(|t| every.saturating_sub(t.elapsed()));
        let debounce = [
            left(self.dirty_eq, APPLY_EVERY),
            left(self.dirty_save, SAVE_EVERY),
        ]
        .into_iter()
        .flatten()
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
        self.draw(ui, &st);
        self.status_buf = st;
    }

    /// One frame of the popover or the full editor for the engine status `st`.
    fn draw(&mut self, ui: &mut egui::Ui, st: &Status) {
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
        let scope = self.s.analyzer;
        if scope && let Some(e) = &self.engine {
            let rate = self.active_rate(st);
            let points = &self.curves.get(&self.s, rate).full;
            self.analyzer.update(&e.sh.spectrum, points, dt);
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
                || moving && self.running && st.connected && st.running);

        if self.mode == ViewMode::Popover {
            self.popover_ui(ui, st);
            self.flush();
            repaint(&ctx, animate, self.idle_repaint_delay());
            return;
        }

        egui::Panel::top("bar")
            .frame(
                Frame::new()
                    .fill(skin().bg)
                    .inner_margin(Margin::symmetric(12, 10)),
            )
            .show(ui, |ui| self.header(ui, st));
        // one faceplate: hairlines part the header, the editor and the output section
        egui::Panel::right("io")
            .resizable(false)
            .exact_size(172.0)
            .frame(Frame::new().fill(skin().bg).inner_margin(Margin::same(12)))
            .show(ui, |ui| changed |= self.io_strip(ui, st));
        egui::CentralPanel::default()
            .frame(Frame::new().fill(skin().bg).inner_margin(Margin::same(12)))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                // scrolls only when warnings or a zoomed-in window leave too little room
                egui::ScrollArea::both().show(ui, |ui| {
                    ui.set_min_width(EDITOR_MIN_W);
                    changed |= self.toolbar(ui);
                    self.notes(ui);
                    // the graph takes whatever height the band strip leaves; 24 is the graph frame and the gap
                    let plot_h = (ui.available_height() - STRIP_H - 24.0).max(150.0);
                    let rate = self.active_rate(st);
                    changed |= self.curve(ui, plot_h, rate);
                    changed |= self.band_strip(ui, rate);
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
            .show(&ctx, |ui| changed |= self.setup(ui, st));
        self.show_settings = open;

        // EqAPO import window
        if let Some(text) = &mut self.import_text {
            let mut open = true;
            let mut done = false;
            let mut parsed = self.import_parsed.take().unwrap_or(ImportParsed {
                text: String::new(),
                bands: Vec::new(),
                preamp: None,
                warning: None,
            });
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
                    if parsed.text != *text {
                        let (bands, preamp) = eq::parse_apo(text);
                        let warning = eq::apo_warning_parsed(text, &bands, preamp);
                        parsed = ImportParsed {
                            text: text.clone(),
                            bands,
                            preamp,
                            warning,
                        };
                    }
                    let more = if parsed.bands.iter().filter(|b| b.on).count() > eq::N_BANDS {
                        " — only the first 8 are used"
                    } else {
                        ""
                    };
                    ui.label(format!("{} filters found{more}", parsed.bands.len()));
                    if let Some(w) = &parsed.warning {
                        ui.colored_label(WARN, w);
                    }
                    if ui
                        .add_enabled(!parsed.bands.is_empty(), egui::Button::new("Replace EQ"))
                        .on_hover_text("Replace the bands, and the preamp if the text sets one")
                        .on_disabled_hover_text("Paste text with at least one filter first")
                        .clicked()
                    {
                        let mut bands = parsed.bands.clone();
                        eq::fit_bands(&mut bands);
                        self.s.bands = bands;
                        if let Some(p) = parsed.preamp {
                            self.s.auto_preamp = false;
                            self.s.preamp = p.clamp(eq::PREAMP_MIN, 0.0);
                        }
                        self.selected = None;
                        done = true;
                        changed = true;
                    }
                });
            if done || !open {
                self.import_text = None;
                self.import_parsed = None;
            } else {
                self.import_parsed = Some(parsed);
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
                            ui.label(
                                RichText::new(*title)
                                    .font(strong(14.5))
                                    .color(skin().accent),
                            );
                            for line in *lines {
                                match help::code(line) {
                                    Some(c) => {
                                        ui.label(RichText::new(c).monospace().color(skin().ink))
                                    }
                                    None => ui.label(format!("- {line}")),
                                };
                            }
                            ui.add_space(8.0);
                        }
                    });
                ui.separator();
                if ui
                    .button("Open data folder")
                    .on_hover_text("Show settings.json in Finder")
                    .clicked()
                    && let Err(e) = Command::new("open").arg(data_dir()).status()
                {
                    self.notice = Some((format!("open failed: {e}"), Instant::now()));
                }
            });

        self.quit_error_window(&ctx);

        if changed {
            self.touch();
        }
        self.flush();
        repaint(&ctx, animate, self.idle_repaint_delay());
    }

    /// The compact menu bar popover: status, quick fixes, the EQ editor, meters, presets and the main toggles.
    fn popover_ui(&mut self, ui: &mut egui::Ui, st: &Status) {
        let ctx = ui.ctx().clone();
        let frame = Frame::new()
            .fill(skin().bg)
            .stroke(Stroke::new(1.0, skin().line))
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
        // or the popover was hidden, which must stay small
        let want = (body_h + footer_h + margin)
            .ceil()
            .min(pop_max_h(ctx.zoom_factor()));
        if self.mode == ViewMode::Popover
            && self.window_visible
            && (want - ctx.content_rect().height()).abs() > 1.0
        {
            self.pop_h = want;
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::new(POP_W, want)));
        }
    }

    fn popover_rows(&mut self, ui: &mut egui::Ui, st: &Status, ctx: &egui::Context) {
        ui.horizontal_wrapped(|ui| {
            let (lamp, state) = engine_state(st, self.running);
            let (r, lamp_resp) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
            lamp_resp.on_hover_text(STATE_TIP);
            ui.painter().circle_filled(r.center(), 4.0, lamp);
            ui.label(RichText::new(state).font(strong(14.5)).color(skin().ink))
                .on_hover_text(STATE_TIP);
            let mut parts: Vec<(String, Color32, &str)> = Vec::new();
            if st.connected {
                if let Some(rate) = st.capture_rate {
                    let c = if rate_mismatch(rate, self.s.samplerate) {
                        WARN
                    } else {
                        skin().ink_dim
                    };
                    parts.push((format!("{rate} Hz"), c, RATE_TIP));
                }
                parts.extend(latency(st).map(|(text, tip)| (text, skin().ink_dim, tip)));
                if st.underruns > 0 {
                    parts.push((
                        format!("underruns {}", st.underruns),
                        skin().ink_dim,
                        UNDERRUN_TIP,
                    ));
                }
            }
            let mut job = egui::text::LayoutJob::default();
            for (i, (text, color, _)) in parts.iter().enumerate() {
                let fmt = |c| egui::TextFormat::simple(mono(11.5), c);
                if i > 0 {
                    job.append(" · ", 0.0, fmt(skin().ink_dim));
                }
                job.append(text, 0.0, fmt(*color));
            }
            if !job.is_empty() {
                ui.label(job).on_hover_ui(|ui| {
                    for (text, _, tip) in &parts {
                        ui.label(format!("{text}: {tip}"));
                    }
                });
            }
        });
        self.tcc_banner(ui);
        if let Some(hint) = self.virtual_output_hint() {
            ui.label(RichText::new(hint).small().color(WARN));
        }
        if let Some(e) = engine_error(st) {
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
        self.notes(ui);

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
                        skin().accent
                    } else {
                        skin().ink
                    }))
                    .truncate();
                    if active {
                        b = b
                            .fill(skin().accent_dim)
                            .stroke(Stroke::new(1.0, skin().accent));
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

        let rate = self.active_rate(st);
        let curve_changed = self.curve(ui, 150.0, rate);
        if self.band_strip(ui, rate) || curve_changed {
            self.touch();
        }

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
                ui.scope(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(cap(name));
                    ui.label(
                        RichText::new(value.as_str())
                            .font(mono(12.5))
                            .color(skin().ink),
                    );
                    let (bar, _) = ui
                        .allocate_exact_size(Vec2::new(ui.available_width(), 2.0), Sense::hover());
                    let lit = Rect::from_min_size(bar.min, Vec2::new(bar.width() * fill, 2.0));
                    ui.painter().rect_filled(bar, 0.0, skin().well);
                    ui.painter().rect_filled(
                        lit,
                        0.0,
                        if fill >= 0.9 { ERR } else { skin().ink_dim },
                    );
                })
                .response
                .on_hover_text(&tip);
            }
        });

        let current = self.s.playback.clone();
        let (picked, choice) = ui
            .horizontal(|ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
                ui.label("Output");
                let w = ui.available_width();
                let mut choice = current;
                let picked = device_combo(
                    ui,
                    "pop_pb",
                    &mut choice,
                    &st.playback_devices,
                    w,
                    "Real output that plays the EQ'd audio (speakers, headphones or DAC)",
                );
                (picked, choice)
            })
            .inner;
        if picked {
            self.pick_output(choice);
        }
    }

    /// Start/Stop, Full EQ, Troubleshooting and Quit, pinned under the scrolling rows.
    fn popover_footer(&mut self, ui: &mut egui::Ui, st: &Status, ctx: &egui::Context) {
        ui.separator();
        ui.horizontal(|ui| {
            let start =
                egui::Button::new(RichText::new("Start").color(skin().bg)).fill(skin().accent);
            self.start_stop(ui, st, start, egui::Button::new("Stop"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .button("Quit")
                    .on_hover_text("Save, stop the engine and remove the tap")
                    .clicked()
                {
                    self.request_quit(ctx);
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
        strong(10.5),
        skin().ink_dim,
    );
    p.rect_filled(bar, 1.0, skin().well);
    let span = |lo: f32, hi: f32| egui::Rect::from_x_y_ranges(x_of(lo)..=x_of(hi), bar.y_range());
    fill_zones(&p, span, -60.0, level, 0.4);
    fill_zones(&p, span, level.max(-60.0), peak, 0.9);
    if held > -60.0 {
        p.vline(x_of(held), bar.y_range(), Stroke::new(2.0, zone(held)));
    }
    // cut at the same marks as the full editor's meters
    for (db, _) in &METER_SCALE[1..7] {
        p.vline(x_of(*db), bar.y_range(), Stroke::new(1.0, skin().bg));
    }
    p.text(
        egui::pos2(rect.right(), rect.center().y),
        Align2::RIGHT_CENTER,
        db_text(peak_readout),
        mono(11.0),
        skin().ink,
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
    ctx.request_repaint_after(if animate { ANIMATE_FRAME } else { idle_wait });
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
        // every pass, since a minimized window has no size to read when it's opened again
        sh.remember_full_size(ctx);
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
        // the layout doesn't fit a window that is still at its hidden size
        if ctx.content_rect().size().min_elem() > HIDDEN_SIDE + 1.0 {
            sh.frame(ui);
        }
    }

    /// Any exit (tray Quit, a closed window without tray, app termination) saves, restores and stops the
    /// engine here, so the leaked menu bar timer can't outlive it with the engine running.
    fn on_exit(&mut self) {
        self.sh.lock().unwrap().quit();
    }
}

/// The lock that makes this the only running copy; without it, says why and exits.
fn lock_or_exit() -> File {
    let dir = data_dir();
    let (title, text) = match engine::lock_instance(&dir) {
        Ok(lock) => return lock,
        Err(TryLockError::WouldBlock) => (
            "EON EQ is already running",
            "Quit it from the menu bar first, then open this one again.".to_string(),
        ),
        Err(TryLockError::Error(e)) => (
            "EON EQ can't start",
            format!("Couldn't lock tap.lock in {}: {e}", dir.display()),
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
        label: Some("eon-eq wgpu device"),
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
        "EON EQ",
        options,
        Box::new(move |cc| {
            SKIN.store(skin_index(&shared.s.skin), Ordering::Relaxed);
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

    /// A status as the engine reports it while music plays.
    fn playing() -> Status {
        Status {
            connected: true,
            running: true,
            load: 0.006,
            capture_rate: Some(48000),
            latency_ms: Some(4.7),
            capture_peak: vec![-9.0, -11.0],
            playback_peak: vec![-12.5, -14.0],
            capture_rms: vec![-21.0, -22.0],
            playback_rms: vec![-24.0, -25.5],
            playback_devices: vec!["USB DAC".to_string(), "MacBook Pro Speakers".to_string()]
                .into(),
            ..Status::default()
        }
    }

    /// Settings with a curve like one in daily use.
    fn tuned() -> Settings {
        let mut s = Settings::default();
        let bands = [
            (false, Kind::Highpass, 30.0, 0.0, 0.71),
            (true, Kind::Lowshelf, 39.9, 2.2, 0.67),
            (true, Kind::Peaking, 91.6, -1.0, 1.4),
            (true, Kind::Peaking, 600.4, -1.5, 2.0),
            (true, Kind::Peaking, 191.2, -4.8, 4.0),
            (true, Kind::Peaking, 1722.0, -0.7, 1.0),
            (true, Kind::Peaking, 2195.0, -0.8, 1.2),
            (true, Kind::Highshelf, 9780.0, 1.6, 0.7),
        ];
        for (b, (on, kind, freq, gain, q)) in s.bands.iter_mut().zip(bands) {
            *b = Band {
                on,
                kind,
                freq,
                gain,
                q,
            };
        }
        s.playback = "USB DAC".into();
        s.samplerate = 48000;
        s.auto_preamp = false;
        s.preamp = -3.2;
        for name in ["Desk", "Headphones", "Flat"] {
            s.presets.insert(name.into(), s.to_preset());
        }
        s.preset = "Desk".into();
        s
    }

    fn shared(s: Settings) -> Shared {
        // save_blocked: a test must never write the real settings.json
        let mut sh = Shared::with(s, String::new(), true, None);
        sh.tcc = tap::TccStatus::Granted;
        sh.tcc_checked = Instant::now();
        sh.default_output = None;
        sh.running = true;
        sh.selected = Some(1);
        sh
    }

    /// Both views lay out for a playing and an idle engine, and VoiceOver can name each band's numbers.
    #[test]
    fn views_draw_and_band_fields_have_names() {
        let frame = |sh: &mut Shared, st: &Status, size: [f32; 2]| {
            let out = Hover::new(size).frame(sh, st, vec![]);
            out.platform_output.accesskit_update.unwrap().nodes
        };
        let mut sh = shared(tuned());
        sh.show_settings = true;
        let nodes = frame(&mut sh, &playing(), FULL_SIZE);
        let names: Vec<_> = nodes
            .iter()
            .filter(|(_, n)| n.role() == egui::Role::SpinButton)
            .filter_map(|(_, n)| n.label())
            .collect();
        for name in ["Band 1 frequency", "Band 5 Q", "Band 8 gain"] {
            assert!(names.contains(&name), "{name} in {names:?}");
        }
        // band 1 is a high pass, which has no gain
        assert!(!names.contains(&"Band 1 gain"));
        // the driver's latency as the engine reports it, and none for the tap, which isn't known
        let shows = |nodes: &[(_, egui::accesskit::Node)], text| {
            nodes.iter().any(|(_, n)| n.value() == Some(text))
        };
        assert!(shows(&nodes, "4.7 ms"));
        let tap = Status {
            latency_ms: None,
            ..playing()
        };
        assert!(shows(&frame(&mut sh, &tap, FULL_SIZE), "via tap"));
        sh.mode = ViewMode::Popover;
        frame(&mut sh, &Status::default(), [POP_W, 400.0]);
    }

    /// Tab reaches a band's gain, which selects the band, and an arrow key moves it one 0.1 dB step.
    #[test]
    fn arrow_keys_step_a_band_gain_and_select_the_band() {
        let mut h = Hover::new(FULL_SIZE);
        let (mut sh, st) = (shared(tuned()), playing());
        sh.selected = None;
        // the focused widget's name after a press and release of `k`
        let mut press = |sh: &mut Shared, k: Key| {
            let mut focused = None;
            for pressed in [true, false] {
                let out = h.frame(sh, &st, vec![key(k, pressed, false, Modifiers::NONE)]);
                let update = out.platform_output.accesskit_update.unwrap();
                let node = update.nodes.iter().find(|(id, _)| *id == update.focus);
                focused = node.and_then(|(_, n)| n.label().map(String::from));
            }
            focused
        };
        let reached = (0..80).any(|_| press(&mut sh, Key::Tab).as_deref() == Some("Band 2 gain"));
        assert!(reached, "Tab never reached Band 2 gain");
        assert_eq!(sh.selected, Some(1));
        for want in [2.1, 2.0, 1.9] {
            press(&mut sh, Key::ArrowDown);
            assert_eq!(sh.s.bands[1].gain, want);
        }
        press(&mut sh, Key::ArrowUp);
        assert_eq!(sh.s.bands[1].gain, 2.0);
        // tabbing through the other numbers changed none of them
        assert_eq!(sh.s.bands[0], tuned().bands[0]);
    }

    /// The numbers are shown rounded, and a lower sample rate shrinks the frequency's range.
    #[test]
    fn tabbing_through_the_bands_changes_nothing() {
        let mut h = Hover::new(FULL_SIZE);
        let (mut sh, st) = (shared(tuned()), playing());
        sh.s.samplerate = 44100;
        (sh.s.bands[5].freq, sh.s.bands[5].q) = (1722.4, 1.234);
        (sh.s.bands[6].freq, sh.s.bands[6].gain) = (23000.0, -0.84);
        let before = sh.s.bands.clone();
        let mut visited = std::collections::BTreeSet::new();
        let mut press = |sh: &mut Shared, events| {
            h.frame(sh, &st, events);
        };
        let tab = |pressed| vec![key(Key::Tab, pressed, false, Modifiers::NONE)];
        for _ in 0..80 {
            press(&mut sh, tab(true));
            press(&mut sh, tab(false));
            visited.extend(sh.selected);
        }
        assert_eq!(visited.len(), eq::N_BANDS);
        assert_eq!(sh.s.bands, before);
        // typing still works, also when the focus leaves right after it
        sh.selected = None;
        while sh.selected != Some(5) {
            press(&mut sh, tab(true));
            press(&mut sh, tab(false));
        }
        press(&mut sh, vec![Event::Text("900".into())]);
        press(&mut sh, tab(true));
        press(&mut sh, tab(false));
        assert_eq!(sh.s.bands[5].freq, 900.0);
    }

    #[test]
    fn voiceover_reads_the_name_and_value_of_a_field() {
        let ctx = egui::Context::default();
        theme(&ctx);
        ctx.enable_accesskit();
        let mut gain = 3.0;
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            field(
                ui,
                || "Gain".into(),
                "",
                &mut gain,
                -24.0..=12.0,
                |v| v.to_string(),
                |v| v,
            );
        });
        // egui panics when texture uploads are dropped unseen
        out.textures_delta.clear();
        let nodes = out.platform_output.accesskit_update.unwrap().nodes;
        let spin = |(_, n): &&(_, egui::accesskit::Node)| n.role() == egui::Role::SpinButton;
        let (_, node) = nodes.iter().find(spin).unwrap();
        assert_eq!(
            (node.label(), node.numeric_value()),
            (Some("Gain"), Some(3.0))
        );
    }

    #[test]
    fn full_size_only_follows_a_shown_full_editor() {
        let min = Vec2::from(FULL_SIZE);
        let big = Vec2::new(1200.0, 800.0);
        let rect = |s| Some(Rect::from_min_size(egui::pos2(10.0, 40.0), s));
        // no size reported yet, or minimized
        assert_eq!(full_size(min, None, 1.0, true), min);
        assert_eq!(full_size(big, None, 1.0, true), big);
        // resized by the user, larger and back to the minimum with pixel rounding
        assert_eq!(full_size(min, rect(big), 1.0, true), big);
        assert_eq!(full_size(big, rect(min - Vec2::splat(0.4)), 1.0, true), min);
        // hidden or a popover
        assert_eq!(full_size(min, rect(big), 1.0, false), min);
        // shown again but not grown back yet
        assert_eq!(
            full_size(big, rect(Vec2::splat(HIDDEN_SIDE)), 1.0, true),
            big
        );
        assert_eq!(
            full_size(big, rect(Vec2::new(POP_W, 900.0)), 1.0, true),
            big
        );
        // zoom shrinks the egui points, not the window
        for zoom in [1.5, 2.0] {
            assert_eq!(full_size(big, rect(min / zoom), zoom, true), min);
            assert_eq!(full_size(min, rect(big / zoom), zoom, true), big);
            let hidden = rect(Vec2::splat(HIDDEN_SIDE));
            assert_eq!(full_size(big, hidden, zoom, true), big);
        }
    }

    #[test]
    fn full_editor_fits_the_popovers_screen() {
        let sc = |w, h| tray::Screen {
            x: 100.0,
            y: 0.0,
            w,
            h,
            scale: 2.0,
        };
        let at = |x, w, h| Rect::from_min_size(egui::pos2(x, 40.0), Vec2::new(w, h));
        let saved = Vec2::new(2000.0, 1200.0);
        assert_eq!(
            full_rect_on(sc(2560.0, 1440.0), saved),
            at(380.0, 2000.0, 1200.0)
        );
        assert_eq!(
            full_rect_on(sc(1440.0, 900.0), saved),
            at(100.0, 1440.0, 860.0)
        );
        // never below the minimum
        assert_eq!(
            full_rect_on(sc(800.0, 500.0), saved),
            at(100.0, 860.0, 560.0)
        );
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
    fn a_field_keeps_a_value_until_it_is_edited_and_edits_in_range() {
        let gain_after = |start: f64, arrow: Key| {
            let ctx = egui::Context::default();
            theme(&ctx);
            let mut gain = start;
            // Tab focuses the number
            for key_now in [Key::Tab].into_iter().chain([arrow; 30]) {
                for pressed in [true, false] {
                    let events = vec![key(key_now, pressed, false, Modifiers::NONE)];
                    let input = egui::RawInput {
                        events,
                        ..Default::default()
                    };
                    let mut out = ctx.run_ui(input, |ui| {
                        field(
                            ui,
                            || "Gain".into(),
                            "",
                            &mut gain,
                            -24.0..=12.0,
                            |v| v.to_string(),
                            |v| v,
                        );
                    });
                    out.textures_delta.clear();
                }
            }
            gain
        };
        assert_eq!(gain_after(30.0, Key::F1), 30.0);
        assert_eq!(gain_after(11.0, Key::ArrowUp), 12.0);
        assert_eq!(gain_after(-23.0, Key::ArrowDown), -24.0);
    }

    #[test]
    fn engine_state_follows_start_and_stop() {
        for (connected, engine_running, running, want) in [
            (false, true, true, (skin().off, "Starting…")),
            (true, true, true, (OK, "Running")),
            // still fading out after Stop
            (true, true, false, (OK, "Running")),
            (true, false, false, (skin().off, "Stopped")),
            (true, false, true, (WARN, "Inactive")),
        ] {
            let st = Status {
                connected,
                running: engine_running,
                ..Status::default()
            };
            assert_eq!(
                engine_state(&st, running),
                want,
                "{connected} {engine_running}"
            );
        }
    }

    #[test]
    fn autostart_waits_for_the_permission_and_fires_once() {
        use tap::TccStatus::*;
        let mut checked = false;
        assert!(!autostart_now(&mut checked, true, false, Granted));
        for tcc in [Unknown, Denied, Unavailable] {
            assert!(!autostart_now(&mut checked, true, true, tcc));
        }
        assert!(autostart_now(&mut checked, true, true, Granted));
        assert!(!autostart_now(&mut checked, true, true, Granted));
        // switching it on later in the session doesn't start anything
        let mut checked = false;
        assert!(!autostart_now(&mut checked, false, true, Granted));
        assert!(!autostart_now(&mut checked, true, true, Granted));
    }

    #[test]
    fn blocked_saves_leave_the_settings_file_alone() {
        let path = std::env::temp_dir().join(format!("eoneq-save-{}.json", std::process::id()));
        std::fs::write(&path, "unreadable").unwrap();
        let mut s = Settings::default();
        assert!(save_unless_blocked(&path, &mut s, true).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "unreadable");
        save_unless_blocked(&path, &mut s, false).unwrap();
        let saved = std::fs::read(&path).unwrap();
        assert!(serde_json::from_slice::<Settings>(&saved).is_ok());
        std::fs::remove_file(&path).unwrap();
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

    /// Text, the accent and the lit buttons stay readable in every skin (WCAG contrast ratios).
    #[test]
    fn every_skin_is_readable() {
        let lum = |c: Color32| {
            let lin = |v: u8| {
                let v = f64::from(v) / 255.0;
                if v <= 0.04045 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * lin(c.r()) + 0.7152 * lin(c.g()) + 0.0722 * lin(c.b())
        };
        let ratio = |a, b| {
            let (a, b) = (lum(a), lum(b));
            (a.max(b) + 0.05) / (a.min(b) + 0.05)
        };
        for s in &SKINS {
            for (what, fg, bg, min) in [
                ("ink", s.ink, s.raised, 7.0),
                ("dim ink", s.ink_dim, s.raised, 4.5),
                ("accent", s.accent, s.bg, 4.5),
                ("EQ on", s.accent, s.accent_dim, 4.5),
                ("off", s.off, s.bg, 2.5),
            ] {
                let r = ratio(fg, bg);
                assert!(r >= min, "{} {what}: {r:.1} < {min}", s.name);
            }
        }
        assert_eq!(skin_index("Plum"), 3);
        assert_eq!(skin_index("gone in this version"), 0);
    }

    #[test]
    fn every_kind_has_a_tooltip() {
        assert!(Kind::ALL.into_iter().all(|k| !kind_tooltip(k).is_empty()));
    }

    /// Draws frames one second apart, so a resting pointer gets its tooltip.
    struct Hover {
        ctx: egui::Context,
        size: Vec2,
        time: f64,
    }

    impl Hover {
        fn new(size: [f32; 2]) -> Self {
            let ctx = egui::Context::default();
            theme(&ctx);
            ctx.enable_accesskit();
            Self {
                ctx,
                size: size.into(),
                time: 0.0,
            }
        }

        fn frame(&mut self, sh: &mut Shared, st: &Status, events: Vec<Event>) -> egui::FullOutput {
            self.time += 1.0;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, self.size)),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            let mut out = self.ctx.run_ui(input, |ui| sh.draw(ui, st));
            out.textures_delta.clear();
            out
        }

        /// Where the tooltip shows with the pointer resting at `at`.
        fn tip(&mut self, sh: &mut Shared, st: &Status, at: Pos2) -> Option<Rect> {
            self.frame(sh, st, vec![Event::PointerMoved(at)]);
            self.frame(sh, st, vec![]);
            self.frame(sh, st, vec![]);
            self.ctx.memory(|m| {
                let layers = m.areas().visible_layer_ids();
                let tip = layers.iter().find(|l| l.order == egui::Order::Tooltip)?;
                m.area_rect(tip.id)
            })
        }
    }

    /// Resting the pointer on any control, enabled or not, explains it inside the window.
    #[test]
    fn every_control_has_a_tooltip() {
        use egui::Role;
        let check = |sh: &mut Shared, st: &Status, size: [f32; 2], skip: &[String]| {
            let mut h = Hover::new(size);
            h.frame(sh, st, vec![]);
            let nodes = h.frame(sh, st, vec![]).platform_output.accesskit_update;
            let mut names = Vec::new();
            for (_, n) in nodes.unwrap().nodes {
                let name = n.label().unwrap_or_default().to_string();
                let control = matches!(
                    n.role(),
                    Role::Button | Role::CheckBox | Role::ComboBox | Role::SpinButton
                );
                if !control || skip.contains(&name) {
                    continue;
                }
                let b = n.bounds().unwrap();
                let at = pos2((b.x0 + b.x1) as f32 / 2.0, (b.y0 + b.y1) as f32 / 2.0);
                let tip = h.tip(sh, st, at);
                let window = Rect::from_min_size(Pos2::ZERO, size.into()).expand(0.5);
                assert!(
                    tip.is_some_and(|r| window.contains_rect(r)),
                    "{name:?}: {tip:?}"
                );
                names.push(name);
            }
            assert!(!names.is_empty());
            names
        };
        let (mut sh, idle) = (shared(tuned()), Status::default());
        let mut behind = check(&mut sh, &playing(), FULL_SIZE, &[]);
        // the Settings window covers some of the editor's controls; its close button is egui's own
        behind.push("Close window".into());
        sh.show_settings = true;
        check(&mut sh, &playing(), FULL_SIZE, &behind);
        sh.show_settings = false;
        sh.mode = ViewMode::Popover;
        check(&mut sh, &playing(), [POP_W, POP_MAX_H], &[]);
        // nothing to pick, undo or start yet
        sh.mode = ViewMode::Full;
        sh.running = false;
        sh.tcc = tap::TccStatus::Unknown;
        sh.s.presets.clear();
        sh.s.preset.clear();
        check(&mut sh, &idle, FULL_SIZE, &[]);
    }

    /// The menu bar popover edits the EQ itself: a dot on its graph explains itself and can be dragged.
    #[test]
    fn popover_graph_edits_a_band() {
        let (mut sh, st) = (shared(tuned()), playing());
        sh.mode = ViewMode::Popover;
        let mut h = Hover::new([POP_W, POP_MAX_H]);
        h.frame(&mut sh, &st, vec![]);
        let out = h.frame(&mut sh, &st, vec![]);
        // the graph is drawn before the band strip, so the first "2" is the dot
        let dot = out.shapes.iter().find_map(|s| match &s.shape {
            Shape::Text(t) if t.galley.text() == "2" => {
                Some(t.pos + t.galley.rect.center().to_vec2())
            }
            _ => None,
        });
        let dot = dot.unwrap();
        assert!(h.tip(&mut sh, &st, dot).is_some());
        let button = |pos, pressed| Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        let to = dot + Vec2::new(0.0, -20.0);
        h.frame(&mut sh, &st, vec![button(dot, true)]);
        h.frame(&mut sh, &st, vec![Event::PointerMoved(to)]);
        h.frame(&mut sh, &st, vec![button(to, false)]);
        assert_eq!(sh.selected, Some(1));
        assert!(sh.s.bands[1].gain > tuned().bands[1].gain + 1.0);
        assert!(sh.dirty_save.is_some());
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
    fn output_follows_real_default_devices_and_rates_only() {
        let f = |follow, out, rate, last, pb: &str, current| {
            follow_output_update(follow, out, rate, last, pb, current)
        };
        let dac = Some("DAC".to_string());
        let same = Some(48000);
        assert_eq!(
            f(false, Some("DAC"), Some(44100), same, "Speakers", 48000),
            None
        );
        // (c) a device switch takes the new device and its rate
        assert_eq!(
            f(
                true,
                Some("DAC"),
                Some(44100),
                Some(44100),
                "Speakers",
                48000
            ),
            Some((dac.clone(), Some(44100)))
        );
        assert_eq!(
            f(true, Some("DAC"), None, None, "Speakers", 48000),
            Some((dac, None))
        );
        // (b) a real OS rate change on the same device moves the rate
        assert_eq!(
            f(true, Some("DAC"), Some(96000), same, "DAC", 48000),
            Some((None, Some(96000)))
        );
        // so does the first check after a launch
        assert_eq!(
            f(true, Some("DAC"), Some(96000), None, "DAC", 48000),
            Some((None, Some(96000)))
        );
        // (a) a manual rate pick on the same device sticks while the OS rate stays put
        assert_eq!(f(true, Some("DAC"), Some(48000), same, "DAC", 96000), None);
        assert_eq!(f(true, Some("DAC"), Some(48000), same, "DAC", 48000), None);
        assert_eq!(f(true, None, Some(44100), same, "DAC", 48000), None);
        for virt in ["BlackHole 2ch", driver::OUTPUT_NAME] {
            assert_eq!(
                f(true, Some(virt), Some(44100), same, "DAC", 48000),
                None,
                "{virt}"
            );
        }
    }

    #[test]
    fn first_output_prefers_the_real_macos_default() {
        let devs = ["BlackHole 2ch", "Speakers", "DAC"].map(String::from);
        assert_eq!(initial_playback(Some("DAC"), &devs).as_deref(), Some("DAC"));
        // virtual or unlisted defaults fall back to the first real device
        for d in [Some("BlackHole 2ch"), Some("AirPods"), None] {
            assert_eq!(initial_playback(d, &devs).as_deref(), Some("Speakers"));
        }
        assert_eq!(initial_playback(Some("DAC"), &[]), None);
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
            let g = c.get(s, s.samplerate);
            assert_eq!(g.full, eq::response(&s.bands, fs, 400));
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
        let rate = s.samplerate;
        let v = c.get(&s, rate).version;
        assert_eq!(
            c.get(&s, rate).version,
            v,
            "unchanged settings keep the version"
        );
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
        assert_eq!(c.band(&s, 2, rate), own(&s, 2));
        assert_eq!(c.version, v + 1);
        // same curves and band: the cached values come back without a recompute
        c.band_db[0] = 99.0;
        assert_eq!(c.band(&s, 2, rate)[0], 99.0);
        assert_eq!(c.band(&s, 3, rate), own(&s, 3));
        s.bands[2].gain = -2.0;
        assert_eq!(c.band(&s, 2, rate), own(&s, 2));
        assert_eq!(c.version, v + 2);
        // the live rate changes the curves too
        let c9600 = c.get(&s, 96000);
        assert_eq!(c9600.version, v + 3);
        assert_eq!(c9600.full, eq::response(&s.bands, 96000.0, 400));
    }

    #[test]
    fn plot_cache_rebuilds_only_for_a_new_key() {
        let mut cache = PlotCache::default();
        let mut builds = 0;
        let mut get = |version| {
            cache.get(([0; 4], 0, version, false, None, false), || {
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
            let mesh = plot_mesh(r, 2.0, &mut c, &s, s.samplerate, selected);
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

    #[test]
    fn turning_auto_preamp_off_starts_at_its_level() {
        assert_eq!(manual_preamp_from_auto(-6.4), -6.4);
        assert_eq!(manual_preamp_from_auto(3.0), 0.0);
        assert_eq!(manual_preamp_from_auto(-40.0), eq::PREAMP_MIN);
        // a real curve at 44.1 kHz would otherwise jump up several dB
        let mut s = tuned();
        s.auto_preamp = true;
        s.bands[2].gain = 10.0;
        let prior = eq::effective_preamp(&s);
        let manual = manual_preamp_from_auto(prior);
        assert_eq!(manual, prior);
    }

    #[test]
    fn band_edits_reject_non_finite_and_clamp() {
        assert_eq!(clamp_edit(2.0, f64::NAN, -24.0, 12.0), 2.0);
        assert_eq!(clamp_edit(2.0, f64::INFINITY, -24.0, 12.0), 2.0);
        assert_eq!(clamp_edit(2.0, f64::NEG_INFINITY, -24.0, 12.0), 2.0);
        assert_eq!(clamp_edit(2.0, 50.0, -24.0, 12.0), 12.0);
        assert_eq!(clamp_edit(2.0, -50.0, -24.0, 12.0), -24.0);
        assert_eq!(clamp_edit(f64::NAN, f64::NAN, -24.0, 12.0), -24.0);
    }

    #[test]
    fn empty_device_cache_rescans_when_a_real_default_appears() {
        let none: &[String] = &[];
        assert!(needs_device_rescan(none, Some("DAC")));
        assert!(!needs_device_rescan(none, Some("BlackHole 2ch")));
        assert!(!needs_device_rescan(none, None));
        let listed = ["DAC".to_string()];
        assert!(!needs_device_rescan(&listed, Some("DAC")));
    }

    #[test]
    fn a_failed_explicit_save_keeps_quit_open() {
        let mut sh = shared(tuned());
        sh.save_blocked = true;
        sh.dirty_save = Some(Instant::now());
        let err = sh.persist().unwrap_err();
        assert!(err.contains("Not saving"), "{err}");
        assert!(sh.quit_error.is_none() && !sh.allow_quit);
    }
}
