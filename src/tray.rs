//! Menu bar icon and dropdown, plus the main-run-loop timer that keeps them live while the window is hidden.

use crate::engine::Status;
use crate::eq::Settings;
use crate::tap::{MsgId, MsgSetBool, MsgSetId, class, msg, sel};
use crate::usage::Usage;
use crate::{ERR, db_text, engine_error, engine_state, start_disabled_reason};
use std::ffi::{c_char, c_void};
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Arc, Mutex};
// the menu bar icon keeps Graphite's colours in every skin
const ACCENT: eframe::egui::Color32 = crate::SKINS[0].accent;
const INK_DIM: eframe::egui::Color32 = crate::SKINS[0].ink_dim;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{
    Icon, MouseButton, MouseButtonState, Rect, TrayIcon, TrayIconBuilder, TrayIconEvent,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IconState {
    EqOn,
    Bypassed,
    Warning,
}

/// Warning whenever audio isn't flowing through the EQ: no Audio Capture permission, stopped or engine trouble.
pub fn icon_state(
    running: bool,
    bypass: bool,
    connected: bool,
    engine_running: bool,
    has_error: bool,
    tcc_ok: bool,
) -> IconState {
    if !tcc_ok || !running || !connected || !engine_running || has_error {
        IconState::Warning
    } else if bypass {
        IconState::Bypassed
    } else {
        IconState::EqOn
    }
}

pub fn status_line(st: &Status, running: bool) -> String {
    if let Some(e) = engine_error(st) {
        return format!("Error: {e}");
    }
    let mut line = engine_state(st, running).1.to_string();
    if st.connected && st.running {
        if let Some(rate) = st.capture_rate {
            line += &format!(" · {rate} Hz");
        }
        if st.underruns > 0 {
            line += &format!(" · {} underruns", st.underruns);
        }
    }
    line
}

pub fn dbfs_line(st: &Status) -> String {
    let max = |v: &[f32]| v.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    format!(
        "IN {} / OUT {} dBFS",
        db_text(max(&st.capture_peak)),
        db_text(max(&st.playback_peak))
    )
}

const ICON_W: usize = 38;
const ICON_H: usize = 20;

/// Gauge fills as lit rows of the 16 px meters; any load lights at least one.
fn bar_levels(fills: [f32; 3]) -> [u8; 3] {
    fills.map(|fill| {
        if fill > 0.0 {
            (fill * 16.0).round().max(1.0) as u8
        } else {
            0
        }
    })
}

/// 38x20 RGBA: the EQ glyph (three bars, plus a red badge dot for warnings), then CPU, RAM and DSP meters.
/// Kept narrow so the status item doesn't end up behind the notch.
fn icon_rgba(state: IconState, levels: [u8; 3]) -> Vec<u8> {
    const N: usize = 20;
    let bar = if state == IconState::EqOn {
        ACCENT
    } else {
        INK_DIM
    };
    // (x range, top row); all bars end at row 18
    let bars = [(2..6, 8), (8..12, 3), (14..18, 11)];
    let mut px = vec![0u8; ICON_W * ICON_H * 4];
    for y in 0..N {
        for x in 0..N {
            let mut c = bars
                .iter()
                .any(|(xs, top)| xs.contains(&x) && (*top..18).contains(&y))
                .then_some(bar);
            if state == IconState::Warning {
                let d = (x as f32 + 0.5 - 15.5).hypot(y as f32 + 0.5 - 4.5);
                if d < 5.0 {
                    // a clear ring keeps the dot crisp against the bars
                    c = None;
                }
                if d < 3.8 {
                    c = Some(ERR.gamma_multiply((3.8 - d).clamp(0.0, 1.0)));
                }
            }
            if let Some(c) = c {
                px[(y * ICON_W + x) * 4..][..4].copy_from_slice(&c.to_srgba_unmultiplied());
            }
        }
    }
    // mid grey reads on a dark and on a light menu bar alike
    for (i, (level, fill)) in levels
        .into_iter()
        .zip([INK_DIM, INK_DIM, ACCENT])
        .enumerate()
    {
        let fill = if level >= 15 { ERR } else { fill };
        let x0 = 22 + i * 6;
        for y in 2..18 {
            let c = if y >= 18 - usize::from(level) {
                fill
            } else {
                INK_DIM.gamma_multiply(0.3)
            };
            for x in x0..x0 + 4 {
                px[(y * ICON_W + x) * 4..][..4].copy_from_slice(&c.to_srgba_unmultiplied());
            }
        }
    }
    px
}

fn icon(state: IconState, levels: [u8; 3]) -> Icon {
    let rgba = icon_rgba(state, levels);
    Icon::from_rgba(rgba, ICON_W as u32, ICON_H as u32).expect("38x20 RGBA")
}

/// muda strips a single `&` as a mnemonic marker and shows `&&` as `&`.
fn escape_label(text: &str) -> String {
    text.replace('&', "&&")
}

/// Sets text/checked/enabled only when our cached value differs, avoiding AppKit FFI calls when idle.
fn set_text(item: &MenuItem, cached: &mut String, text: &str) {
    if cached != text {
        item.set_text(escape_label(text));
        cached.clear();
        cached.push_str(text);
    }
}

fn set_check(item: &CheckMenuItem, cached: &mut bool, checked: bool, force: bool) {
    if force || *cached != checked {
        if item.is_checked() != checked {
            item.set_checked(checked);
        }
        *cached = checked;
    }
}

struct Items {
    status: MenuItem,
    usage: MenuItem,
    app: MenuItem,
    dbfs: MenuItem,
    presets: Vec<(String, CheckMenuItem)>,
    eq: CheckMenuItem,
    mute: CheckMenuItem,
    start: MenuItem,
}

#[derive(Default)]
struct MenuCache {
    status: String,
    usage: String,
    app: String,
    dbfs: String,
    start: String,
    start_enabled: Option<bool>,
    eq: bool,
    mute: bool,
    preset: String,
}

pub struct Tray {
    icon: TrayIcon,
    shown: (IconState, [u8; 3]),
    tooltip: String,
    /// Preset names: the menu is rebuilt when they change.
    layout: Vec<String>,
    items: Items,
    cache: MenuCache,
}

impl Tray {
    pub fn new() -> Result<Tray, String> {
        let shown = (IconState::Warning, [0; 3]);
        // the handler runs while AppKit still dispatches the press, so Control is read from that very event
        TrayIconEvent::set_event_handler(Some(|ev| {
            if CLICKS.lock().unwrap().record(ev, control_held) {
                wake_timer();
            }
        }));
        MenuEvent::set_event_handler(Some(Arc::new(|ev| {
            push_menu_event(ev.id.0);
        })));
        handle_reopen();
        let icon = TrayIconBuilder::new()
            .with_icon(icon(shown.0, shown.1))
            .with_tooltip("EON EQ")
            // left click opens the popover window; right click keeps the native menu
            .with_menu_on_left_click(false)
            .build()
            .map_err(|e| e.to_string())?;
        // VoiceOver presses the status button itself, whose tray-icon action only opens the menu on left click
        if let Some(item) = icon.ns_status_item() {
            let item = &*item as *const _ as *mut c_void;
            redirect_ax_press(item);
        }
        let (menu, items) = build_menu(&[]);
        icon.set_menu(Some(Box::new(menu)));
        Ok(Tray {
            icon,
            shown,
            tooltip: String::new(),
            layout: Vec::new(),
            items,
            cache: MenuCache::default(),
        })
    }

    pub fn update(
        &mut self,
        st: &Status,
        s: &Settings,
        usage: &Usage,
        running: bool,
        tcc_ok: bool,
    ) {
        let presets_changed = self.layout.len() != s.presets.len()
            || self
                .layout
                .iter()
                .zip(s.presets.keys())
                .any(|(a, b)| a != b);
        if presets_changed {
            let names: Vec<String> = s.presets.keys().cloned().collect();
            let (menu, items) = build_menu(&names);
            self.icon.set_menu(Some(Box::new(menu)));
            (self.items, self.layout) = (items, names);
            self.cache = MenuCache::default();
        }
        let state = icon_state(
            running,
            s.bypass,
            st.connected,
            st.running || st.resting,
            !st.error.is_empty(),
            tcc_ok,
        );
        let shown = (state, bar_levels(usage.fills()));
        if shown != self.shown {
            let _ = self.icon.set_icon(Some(icon(shown.0, shown.1)));
            self.shown = shown;
        }
        let tooltip = usage.line();
        if tooltip != self.tooltip {
            let _ = self.icon.set_tooltip(Some(tooltip));
            self.tooltip.clear();
            self.tooltip.push_str(tooltip);
        }
        let i = &self.items;
        let c = &mut self.cache;
        // muda toggles a clicked CheckMenuItem before emitting MenuEvent, so resync checkmarks after any menu click
        let menu_dirty = MENU_DIRTY.swap(false, Ordering::AcqRel);
        set_text(&i.status, &mut c.status, &status_line(st, running));
        set_text(&i.usage, &mut c.usage, usage.line());
        set_text(&i.app, &mut c.app, usage.app_line());
        set_text(&i.dbfs, &mut c.dbfs, &dbfs_line(st));
        if menu_dirty || c.preset != s.preset {
            for (name, item) in &i.presets {
                let checked = *name == s.preset;
                if item.is_checked() != checked {
                    item.set_checked(checked);
                }
            }
            c.preset.clear();
            c.preset.push_str(&s.preset);
        }
        set_check(&i.eq, &mut c.eq, !s.bypass, menu_dirty);
        set_check(&i.mute, &mut c.mute, s.mute && running, menu_dirty);
        if i.mute.is_enabled() != running {
            i.mute.set_enabled(running);
        }
        let start_label = if running {
            "Stop Processing"
        } else {
            "Start Processing"
        };
        set_text(&i.start, &mut c.start, start_label);
        let can = running || start_disabled_reason(st.connected, &s.playback, tcc_ok).is_none();
        if c.start_enabled != Some(can) {
            i.start.set_enabled(can);
            c.start_enabled = Some(can);
        }
    }

    /// Drains icon events; the icon rect of the last left-button release or accessibility press, if any.
    pub fn take_left_click(&self) -> Option<Rect> {
        let last = CLICKS.lock().unwrap().last.take();
        if AX_PRESSED.swap(false, Ordering::Relaxed) {
            return last.or_else(|| self.icon.rect());
        }
        last
    }

    /// Drains queued menu item clicks.
    pub fn take_menu_events() -> Vec<String> {
        std::mem::take(&mut *MENU_EVENTS.lock().unwrap())
    }
}

static MENU_EVENTS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static MENU_DIRTY: AtomicBool = AtomicBool::new(false);

fn push_menu_event(id: String) {
    MENU_DIRTY.store(true, Ordering::Release);
    MENU_EVENTS.lock().unwrap().push(id);
    wake_timer();
}

/// Left-button state kept by tray-icon's event handler, which replaces its event channel.
struct Clicks {
    /// Control was held at the last left press: tray-icon showed the menu for it, so its release isn't a click.
    ctrl_down: bool,
    /// Icon rect of the last plain left-button release.
    last: Option<Rect>,
}

impl Clicks {
    /// `ctrl` reads the modifiers of the event being dispatched; it's only asked on a left press.
    /// Returns true when a left click release was recorded.
    fn record(&mut self, ev: TrayIconEvent, ctrl: impl FnOnce() -> bool) -> bool {
        if let TrayIconEvent::Click {
            rect,
            button: MouseButton::Left,
            button_state,
            ..
        } = ev
        {
            match button_state {
                MouseButtonState::Down => self.ctrl_down = ctrl(),
                MouseButtonState::Up if !self.ctrl_down => {
                    self.last = Some(rect);
                    return true;
                }
                MouseButtonState::Up => {}
            }
        }
        false
    }
}

static CLICKS: Mutex<Clicks> = Mutex::new(Clicks {
    ctrl_down: false,
    last: None,
});

/// Menu item ids; presets are "preset:<name>".
pub const EQ: &str = "eq";
pub const MUTE: &str = "mute";
pub const START: &str = "start";
pub const OPEN: &str = "open";
pub const HELP: &str = "help";
pub const QUIT: &str = "quit";

fn preset_item(name: &str) -> CheckMenuItem {
    let id = format!("preset:{name}");
    CheckMenuItem::with_id(id, escape_label(name), true, false, None)
}

fn build_menu(presets: &[String]) -> (Menu, Items) {
    let items = Items {
        status: MenuItem::new("Starting…", false, None),
        usage: MenuItem::new(Usage::default().line(), false, None),
        app: MenuItem::new(Usage::default().app_line(), false, None),
        dbfs: MenuItem::new(dbfs_line(&Status::default()), false, None),
        presets: presets
            .iter()
            .map(|n| (n.clone(), preset_item(n)))
            .collect(),
        eq: CheckMenuItem::with_id(EQ, "EQ Active", true, false, None),
        mute: CheckMenuItem::with_id(MUTE, "Mute", true, false, None),
        start: MenuItem::with_id(START, "Start Processing", false, None),
    };
    let menu = Menu::new();
    let sep = PredefinedMenuItem::separator;
    let _ = menu.append(&items.status);
    let _ = menu.append(&items.usage);
    let _ = menu.append(&items.app);
    let _ = menu.append(&items.dbfs);
    let _ = menu.append(&sep());
    if !items.presets.is_empty() {
        for (_, item) in &items.presets {
            let _ = menu.append(item);
        }
        let _ = menu.append(&sep());
    }
    let _ = menu.append(&items.eq);
    let _ = menu.append(&items.mute);
    let _ = menu.append(&items.start);
    let _ = menu.append(&sep());
    let _ = menu.append(&MenuItem::with_id(OPEN, "Open EQ Window", true, None));
    let _ = menu.append(&MenuItem::with_id(HELP, "Troubleshooting…", true, None));
    let _ = menu.append(&MenuItem::with_id(QUIT, "Quit EON EQ", true, None));
    (menu, items)
}

/// Popover top-left relative to its screen: centered under the icon, kept 8 pt inside the screen edges,
/// and at least below the menu bar (an auto-hiding menu bar can report the icon above the screen).
pub fn popover_origin(
    icon_x: f32,
    icon_y: f32,
    icon_w: f32,
    icon_h: f32,
    pop_w: f32,
    screen_w: f32,
) -> (f32, f32) {
    let x = (icon_x + icon_w / 2.0 - pop_w / 2.0).clamp(8.0, (screen_w - pop_w - 8.0).max(8.0));
    (x, (icon_y + icon_h + 4.0).max(34.0))
}

/// A display in global logical points (top-left origin of the main display, as tray-icon and winit use) and
/// its backing scale.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Screen {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub scale: f32,
}

/// Global top-left in points for a `pop_w` wide popover under icon `r` on screen `sc`.
pub fn popover_at(r: &Rect, sc: Screen, pop_w: f32) -> (f32, f32) {
    // tray-icon 0.28 on macOS reports the icon frame in physical pixels: points times the backing scale
    let pt = |v: f64| v as f32 / sc.scale;
    let (x, y) = popover_origin(
        pt(r.position.x) - sc.x,
        pt(r.position.y) - sc.y,
        pt(r.size.width.into()),
        pt(r.size.height.into()),
        pop_w,
        sc.w,
    );
    (x + sc.x, y + sc.y)
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
struct CGRect {
    origin: CGPoint,
    w: f64,
    h: f64,
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGMainDisplayID() -> u32;
    fn CGGetActiveDisplayList(max: u32, displays: *mut u32, count: *mut u32) -> i32;
    fn CGGetDisplaysWithPoint(point: CGPoint, max: u32, displays: *mut u32, count: *mut u32)
    -> i32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGDisplayCopyDisplayMode(display: u32) -> *mut c_void;
    fn CGDisplayModeGetPixelWidth(mode: *mut c_void) -> usize;
    fn CGDisplayModeRelease(mode: *mut c_void);
    fn CGEventCreate(source: *const c_void) -> *mut c_void;
    fn CGEventGetLocation(event: *mut c_void) -> CGPoint;
}

/// The screen whose pixels `r` is in: its center must lie on the screen, and of several candidates
/// (a 1x and a 2x screen can both contain the same pixel coordinates) the one where the icon is menu bar
/// sized in points wins.
fn screen_for(r: &Rect, screens: &[Screen]) -> Option<Screen> {
    let hits: Vec<Screen> = screens
        .iter()
        .copied()
        .filter(|s| {
            let cx = (r.position.x + f64::from(r.size.width) / 2.0) as f32 / s.scale - s.x;
            let cy = (r.position.y + f64::from(r.size.height) / 2.0) as f32 / s.scale - s.y;
            // an auto-hiding menu bar can still be sliding in above the screen
            (0.0..s.w).contains(&cx) && (-50.0..s.h).contains(&cy)
        })
        .collect();
    let bar_sized = |s: &Screen| (20.0..40.0).contains(&(r.size.height as f32 / s.scale));
    hits.iter()
        .copied()
        .find(bar_sized)
        .or(hits.first().copied())
}

/// The screen with the clicked icon `r`; else the one under the pointer, else the main one.
pub fn screen_of(r: &Rect) -> Screen {
    let mut ids = [0u32; 16];
    let mut n = 0;
    // SAFETY: CG writes at most ids.len() display ids and the count
    let ok = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut n) } == 0;
    let screens: Vec<Screen> = if ok {
        ids[..n as usize]
            .iter()
            .filter_map(|&id| screen_info(id))
            .collect()
    } else {
        Vec::new()
    };
    screen_for(r, &screens).unwrap_or_else(cursor_screen)
}

fn cursor_screen() -> Screen {
    // SAFETY: plain CoreGraphics queries; the created event is released once
    let id = unsafe {
        let mut id = CGMainDisplayID();
        let ev = CGEventCreate(std::ptr::null());
        if !ev.is_null() {
            let at = CGEventGetLocation(ev);
            CFRelease(ev);
            let (mut hit, mut n) = (0, 0);
            if CGGetDisplaysWithPoint(at, 1, &mut hit, &mut n) == 0 && n > 0 {
                id = hit;
            }
        }
        id
    };
    // MacBook Air/Pro 14" default
    screen_info(id).unwrap_or(Screen {
        x: 0.0,
        y: 0.0,
        w: 1512.0,
        h: 982.0,
        scale: 2.0,
    })
}

/// A display's bounds in points and its backing scale (mode pixel width over point width).
fn screen_info(id: u32) -> Option<Screen> {
    // SAFETY: plain CoreGraphics queries; the copied mode is released once
    unsafe {
        let b = CGDisplayBounds(id);
        if b.w <= 0.0 {
            return None;
        }
        let mode = CGDisplayCopyDisplayMode(id);
        let px = if mode.is_null() {
            b.w
        } else {
            let px = CGDisplayModeGetPixelWidth(mode) as f64;
            CGDisplayModeRelease(mode);
            px
        };
        Some(Screen {
            x: b.origin.x as f32,
            y: b.origin.y as f32,
            w: b.w as f32,
            h: b.h as f32,
            scale: (px / b.w).max(1.0) as f32,
        })
    }
}

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_allocateClassPair(
        superclass: *mut c_void,
        name: *const c_char,
        extra: usize,
    ) -> *mut c_void;
    fn objc_registerClassPair(cls: *mut c_void);
    fn class_addMethod(
        cls: *mut c_void,
        sel: *mut c_void,
        imp: *const c_void,
        types: *const c_char,
    ) -> bool;
}

/// Set by the status button's accessibility press, taken by `Tray::take_left_click`.
static AX_PRESSED: AtomicBool = AtomicBool::new(false);

extern "C" fn ax_press(_this: *mut c_void, _cmd: *mut c_void, _sender: *mut c_void) {
    AX_PRESSED.store(true, Ordering::Relaxed);
    wake_timer();
}

/// A new object whose `press:` action records an accessibility press. Never released: NSButton holds its
/// target weakly and the status item lives as long as the app.
fn ax_press_target() -> *mut c_void {
    // SAFETY: objc_msgSend is called through the exact signatures of alloc and init; `press:` matches "v@:@"
    unsafe {
        let name = c"EON EQ TrayPress";
        let cls = objc_allocateClassPair(class(c"NSObject"), name.as_ptr(), 0);
        // null when an earlier call already registered the class
        if !cls.is_null() {
            class_addMethod(
                cls,
                sel(c"press:"),
                ax_press as *const c_void,
                c"v@:@".as_ptr(),
            );
            objc_registerClassPair(cls);
        }
        let obj = msg!(MsgId)(class(name), sel(c"alloc"));
        msg!(MsgId)(obj, sel(c"init"))
    }
}

/// Points the NSStatusItem `item`'s button action at `ax_press`; mouse clicks land on tray-icon's subview instead.
fn redirect_ax_press(item: *mut c_void) {
    // SAFETY: objc_msgSend is called through the exact signatures of button, setTarget: and setAction:
    unsafe {
        let button = msg!(MsgId)(item, sel(c"button"));
        if button.is_null() {
            return;
        }
        msg!(MsgSetId)(button, sel(c"setTarget:"), ax_press_target());
        msg!(MsgSetId)(button, sel(c"setAction:"), sel(c"press:"));
    }
}

/// macOS asks the running app to reopen, e.g. on a click on its Dock icon. NO: we show the window ourselves.
extern "C" fn reopen(_this: *mut c_void, _cmd: *mut c_void, _app: *mut c_void, _: bool) -> bool {
    push_menu_event(OPEN.into());
    false
}

/// Adds the reopen handler winit's app delegate lacks.
fn handle_reopen() {
    // SAFETY: objc_msgSend is called through the exact signatures of sharedApplication, delegate and class;
    // `reopen` matches "B@:@B"
    unsafe {
        let app = msg!(MsgId)(class(c"NSApplication"), sel(c"sharedApplication"));
        let delegate = msg!(MsgId)(app, sel(c"delegate"));
        if !delegate.is_null() {
            class_addMethod(
                msg!(MsgId)(delegate, sel(c"class")),
                sel(c"applicationShouldHandleReopen:hasVisibleWindows:"),
                reopen as *const c_void,
                c"B@:@B".as_ptr(),
            );
        }
    }
}

/// Brings the app to the front; an LSUIElement app isn't activated by showing its window.
pub fn activate_app() {
    // SAFETY: objc_msgSend must be called through the exact signature of the method it dispatches to
    unsafe {
        let app = msg!(MsgId)(class(c"NSApplication"), sel(c"sharedApplication"));
        msg!(MsgSetBool)(app, sel(c"activateIgnoringOtherApps:"), true);
    }
}

/// Whether the event AppKit is dispatching right now has Control held.
fn control_held() -> bool {
    type MsgU64 = unsafe extern "C" fn(*mut c_void, *mut c_void) -> u64;
    // NSEventModifierFlagControl
    const CONTROL: u64 = 1 << 18;
    // SAFETY: objc_msgSend is called through the exact signatures of sharedApplication, currentEvent and
    // modifierFlags (NSUInteger)
    unsafe {
        let app = msg!(MsgId)(class(c"NSApplication"), sel(c"sharedApplication"));
        let ev = msg!(MsgId)(app, sel(c"currentEvent"));
        !ev.is_null() && msg!(MsgU64)(ev, sel(c"modifierFlags")) & CONTROL != 0
    }
}

#[repr(C)]
struct TimerContext {
    version: isize,
    info: *mut c_void,
    retain: *const c_void,
    release: *const c_void,
    copy_description: *const c_void,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopCommonModes: *const c_void;
    fn CFRelease(cf: *const c_void);
    fn CFRunLoopGetMain() -> *mut c_void;
    fn CFRunLoopWakeUp(run_loop: *mut c_void);
    fn CFAbsoluteTimeGetCurrent() -> f64;
    fn CFRunLoopTimerCreate(
        allocator: *const c_void,
        fire_date: f64,
        interval: f64,
        flags: usize,
        order: isize,
        callout: extern "C" fn(*mut c_void, *mut c_void),
        context: *mut TimerContext,
    ) -> *mut c_void;
    fn CFRunLoopTimerSetNextFireDate(timer: *mut c_void, fire_date: f64);
    fn CFRunLoopTimerSetTolerance(timer: *mut c_void, tolerance: f64);
    fn CFRunLoopAddTimer(run_loop: *mut c_void, timer: *mut c_void, mode: *const c_void);
}

type Tick = Box<dyn FnMut()>;

static TIMER: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

/// Fires the main run-loop timer right away so tray and menu clicks have zero polling latency.
pub fn wake_timer() {
    let timer = TIMER.load(Ordering::Acquire);
    if !timer.is_null() {
        // SAFETY: `timer` is the app-lifetime CFRunLoopTimer installed on the main run loop
        unsafe {
            CFRunLoopTimerSetNextFireDate(timer, CFAbsoluteTimeGetCurrent());
            CFRunLoopWakeUp(CFRunLoopGetMain());
        }
    }
}

extern "C" fn fire(_timer: *mut c_void, info: *mut c_void) {
    // SAFETY: `info` is the leaked Tick from `every`, only touched on the main thread
    unsafe { (*info.cast::<Tick>())() }
}

/// Runs `f` every `secs` on the main run loop, also while the window is hidden or a menu is open.
/// Must be called on the main thread; the timer lives as long as the app.
pub fn every(secs: f64, f: impl FnMut() + 'static) {
    let info = Box::into_raw(Box::new(Box::new(f) as Tick));
    let mut ctx = TimerContext {
        version: 0,
        info: info.cast(),
        retain: std::ptr::null(),
        release: std::ptr::null(),
        copy_description: std::ptr::null(),
    };
    // SAFETY: CF copies the context; the run loop retains the timer, so our +1 is the app-lifetime reference
    unsafe {
        let timer = CFRunLoopTimerCreate(
            std::ptr::null(),
            CFAbsoluteTimeGetCurrent() + secs,
            secs,
            0,
            0,
            fire,
            &mut ctx,
        );
        // let macOS coalesce idle timer wakeups for battery/CPU efficiency
        CFRunLoopTimerSetTolerance(timer, (secs * 0.2).min(0.25));
        TIMER.store(timer, Ordering::Release);
        CFRunLoopAddTimer(CFRunLoopGetMain(), timer, kCFRunLoopCommonModes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_warns_unless_eq_really_runs() {
        use IconState::*;
        assert_eq!(icon_state(true, false, true, true, false, true), EqOn);
        assert_eq!(icon_state(true, true, true, true, false, true), Bypassed);
        for (running, connected, engine_running, error, tcc_ok) in [
            (false, true, true, false, true),
            (true, false, true, false, true),
            (true, true, false, false, true),
            (true, true, true, true, true),
            (true, true, true, false, false),
        ] {
            assert_eq!(
                icon_state(running, false, connected, engine_running, error, tcc_ok),
                Warning
            );
        }
    }

    #[test]
    fn ampersands_are_escaped_in_labels_only() {
        assert_eq!(escape_label("R&B"), "R&&B");
        assert_eq!(escape_label("Rock"), "Rock");
        let item = preset_item("R&B");
        assert_eq!(item.id().0, "preset:R&B");
        assert_eq!(item.text(), "R&&B");
    }

    #[test]
    fn control_click_release_is_not_a_left_click() {
        use tray_icon::TrayIconId;
        use tray_icon::dpi::{PhysicalPosition, PhysicalSize};
        let rect = Rect {
            size: PhysicalSize::new(44, 48),
            position: PhysicalPosition::new(2400.0, 0.0),
        };
        let click = |button, button_state| TrayIconEvent::Click {
            id: TrayIconId::new("t"),
            position: PhysicalPosition::new(0.0, 0.0),
            rect,
            button,
            button_state,
        };
        let mut c = Clicks {
            ctrl_down: false,
            last: None,
        };
        c.record(click(MouseButton::Left, MouseButtonState::Down), || true);
        c.record(
            click(MouseButton::Left, MouseButtonState::Up),
            || unreachable!(),
        );
        assert_eq!(c.last, None);
        c.record(click(MouseButton::Left, MouseButtonState::Down), || false);
        c.record(
            click(MouseButton::Left, MouseButtonState::Up),
            || unreachable!(),
        );
        assert_eq!(c.last, Some(rect));
        // right clicks never count, nor change the pending press
        c.last = None;
        c.record(
            click(MouseButton::Right, MouseButtonState::Down),
            || unreachable!(),
        );
        c.record(
            click(MouseButton::Right, MouseButtonState::Up),
            || unreachable!(),
        );
        assert_eq!(c.last, None);
    }

    #[test]
    fn ax_press_target_records_a_press() {
        let target = ax_press_target();
        assert!(!target.is_null());
        // SAFETY: `press:` takes one object argument
        unsafe { msg!(MsgSetId)(target, sel(c"press:"), std::ptr::null_mut()) };
        assert!(AX_PRESSED.swap(false, Ordering::Relaxed));
    }

    #[test]
    fn status_line_summarizes_the_engine() {
        let mut st = Status {
            connected: true,
            running: true,
            capture_rate: Some(48000),
            ..Status::default()
        };
        assert_eq!(status_line(&st, true), "Running · 48000 Hz");
        st.underruns = 3;
        assert_eq!(status_line(&st, true), "Running · 48000 Hz · 3 underruns");
        st.running = false;
        assert_eq!(status_line(&st, false), "Stopped");
        assert_eq!(status_line(&st, true), "Inactive");
        st.resting = true;
        assert_eq!(status_line(&st, true), "Idle");
        st.resting = false;
        assert_eq!(status_line(&st, false), "Stopped");
        st.running = true;
        assert_eq!(engine_error(&st), None);
        st.error = "no output device".into();
        assert_eq!(status_line(&st, true), "Error: no output device");
        assert_eq!(status_line(&Status::default(), false), "Starting…");
    }

    #[test]
    fn dbfs_line_uses_the_louder_channel() {
        let st = Status {
            capture_peak: vec![-18.24, -30.0],
            playback_peak: vec![-40.0, -22.4],
            ..Status::default()
        };
        assert_eq!(dbfs_line(&st), "IN -18.2 / OUT -22.4 dBFS");
        assert_eq!(dbfs_line(&Status::default()), "IN -inf / OUT -inf dBFS");
        let silent = Status {
            capture_peak: vec![-1000.0; 2],
            ..Status::default()
        };
        assert_eq!(dbfs_line(&silent), "IN -inf / OUT -inf dBFS");
    }

    #[test]
    fn icons_are_38x20_rgba_with_a_red_badge_only_when_warning() {
        let red = |px: &[u8]| {
            px.chunks(4)
                .any(|p| p[..3] == ERR.to_srgba_unmultiplied()[..3] && p[3] == 255)
        };
        for state in [IconState::EqOn, IconState::Bypassed, IconState::Warning] {
            let px = icon_rgba(state, [0; 3]);
            assert_eq!(px.len(), 38 * 20 * 4);
            assert!(px.chunks(4).any(|p| p[3] == 255), "{state:?} is blank");
            assert_eq!(red(&px), state == IconState::Warning);
        }
    }

    #[test]
    fn meters_fill_from_the_bottom_and_turn_red_when_nearly_full() {
        let px = icon_rgba(IconState::EqOn, [0, 16, 15]);
        let at = |x: usize, y: usize| px[(y * ICON_W + x) * 4..][..4].to_vec();
        let track = INK_DIM.gamma_multiply(0.3).to_srgba_unmultiplied().to_vec();
        let red = ERR.to_srgba_unmultiplied().to_vec();
        for y in 0..ICON_H {
            let inside = (2..18).contains(&y);
            let or_clear = |c: &[u8]| if inside { c.to_vec() } else { vec![0; 4] };
            assert_eq!(at(22, y), or_clear(&track), "empty, row {y}");
            assert_eq!(at(28, y), or_clear(&red), "full, row {y}");
        }
        assert_eq!(at(34, 2), track);
        assert_eq!(at(37, 3), red);
        assert_eq!(at(26, 10), [0; 4]);
        let low = icon_rgba(IconState::EqOn, [14, 0, 14]);
        let px_of = |x: usize| low[(17 * ICON_W + x) * 4..][..4].to_vec();
        assert_eq!(px_of(22), INK_DIM.to_srgba_unmultiplied());
        assert_eq!(px_of(34), ACCENT.to_srgba_unmultiplied());
        assert_eq!(bar_levels([0.0, 0.001, 1.0]), [0, 1, 16]);
    }

    #[test]
    fn popover_centers_under_the_icon_inside_the_screen() {
        // centered: icon 1200..1222 under a 37 pt notch menu bar
        assert_eq!(
            popover_origin(1200.0, 0.0, 22.0, 37.0, 330.0, 1512.0),
            (1046.0, 41.0)
        );
        // right edge
        assert_eq!(
            popover_origin(1480.0, 0.0, 22.0, 24.0, 330.0, 1512.0),
            (1174.0, 34.0)
        );
        // left edge
        assert_eq!(
            popover_origin(20.0, 0.0, 22.0, 24.0, 330.0, 1512.0),
            (8.0, 34.0)
        );
        // auto-hidden menu bar sliding in: the icon is still above the screen
        assert_eq!(
            popover_origin(1200.0, -30.0, 22.0, 24.0, 330.0, 1512.0).1,
            34.0
        );
        // a screen narrower than the popover pins it to the left margin
        assert_eq!(popover_origin(100.0, 0.0, 22.0, 24.0, 330.0, 300.0).0, 8.0);
    }

    #[test]
    fn popover_converts_tray_pixels_to_points_per_screen() {
        use tray_icon::dpi::{PhysicalPosition, PhysicalSize};
        let rect = |x: f64, w: u32, h: u32| Rect {
            size: PhysicalSize::new(w, h),
            position: PhysicalPosition::new(x, 0.0),
        };
        let retina = Screen {
            x: 0.0,
            y: 0.0,
            w: 1512.0,
            h: 982.0,
            scale: 2.0,
        };
        assert_eq!(
            popover_at(&rect(2400.0, 44, 74), retina, 330.0),
            (1046.0, 41.0)
        );
        // 1x external display to the right of the main one
        let ext = Screen {
            x: 1512.0,
            y: 0.0,
            w: 1920.0,
            h: 1080.0,
            scale: 1.0,
        };
        assert_eq!(
            popover_at(&rect(3000.0, 22, 24), ext, 330.0),
            (2846.0, 34.0)
        );

        // both read 3000 px as on-screen (1500 pt on the 2x one); the 24 px icon is only bar-sized at 1x
        let both = [retina, ext];
        assert_eq!(screen_for(&rect(3000.0, 22, 24), &both), Some(ext));
        assert_eq!(screen_for(&rect(2400.0, 44, 74), &both), Some(retina));
        assert_eq!(screen_for(&rect(9000.0, 22, 24), &both), None);
        // auto-hide: the icon is reported above the screen while the bar slides in
        let sliding = Rect {
            size: PhysicalSize::new(44, 48),
            position: PhysicalPosition::new(2400.0, -60.0),
        };
        assert_eq!(screen_for(&sliding, &both), Some(retina));
    }
}
