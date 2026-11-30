//! Menu-bar mixer (native AppKit via pure FFI — no crates).
//!
//! - A mixer icon lives in the menu bar; clicking it opens a popover.
//! - The popover lists every app that is playing audio — one row per app,
//!   helpers folded in — with its icon, a 0–200 % slider and a mute button.
//! - Moving a slider away from 100 % taps that app and applies the gain live.
//!   Back at 100 % and unmuted, the tap is released and the app plays through
//!   its normal, zero-latency path again.
//! - "Reset All" releases every tap; "Quit" restores audio and exits.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::ffi::*;
use crate::node::AppVolumeNode;
use crate::procs::{self, AudioApp};

// ------------------------------------------------------------ layout

const W: f64 = 320.0;
const PAD: f64 = 16.0;
const HEADER_H: f64 = 56.0;
const BODY_PAD: f64 = 10.0;
const ROW_H: f64 = 52.0;
const EMPTY_H: f64 = 96.0;
const FOOTER_H: f64 = 44.0;
const ICON: f64 = 30.0;
const RIGHT_COL: f64 = 44.0;

// AppKit constants.
const POPOVER_TRANSIENT: isize = 1;
const EDGE_MIN_Y: usize = 1;
const ACTIVATION_ACCESSORY: isize = 1;
const CONTROL_SMALL: usize = 1;
const BOX_SEPARATOR: usize = 2;
const TRUNCATE_TAIL: usize = 4;
const IMAGE_SCALE_FIT: usize = 3;
const WEIGHT_REGULAR: f64 = 0.0;
const WEIGHT_MEDIUM: f64 = 0.23;
const WEIGHT_SEMIBOLD: f64 = 0.3;
// NSTextAlignment swaps center/right between Intel and Apple silicon.
#[cfg(target_arch = "aarch64")]
const ALIGN_CENTER: isize = 1;
#[cfg(target_arch = "aarch64")]
const ALIGN_RIGHT: isize = 2;
#[cfg(not(target_arch = "aarch64"))]
const ALIGN_CENTER: isize = 2;
#[cfg(not(target_arch = "aarch64"))]
const ALIGN_RIGHT: isize = 1;

#[link(name = "AppKit", kind = "framework")]
extern "C" {
    static NSRunLoopCommonModes: Id;
    static NSAppearanceNameAqua: Id;
    static NSAppearanceNameDarkAqua: Id;
    fn objc_allocateClassPair(superclass: Id, name: *const std::ffi::c_char, extra: usize) -> Id;
    fn objc_registerClassPair(cls: Id);
    fn class_addMethod(cls: Id, sel: Sel, imp: *const c_void, types: *const std::ffi::c_char) -> bool;
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NSRect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NSSize {
    w: f64,
    h: f64,
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect { x, y, w, h }
}

const NIL: Id = std::ptr::null_mut();

// ------------------------------------------------------------ state

/// Live taps, keyed by app key. Boxed: CoreAudio holds raw pointers to them.
static NODES: Mutex<Vec<(String, Box<AppVolumeNode>)>> = Mutex::new(Vec::new());

#[derive(Clone, Copy)]
struct Pref {
    pct: f64,
    muted: bool,
}

impl Default for Pref {
    fn default() -> Self {
        Self { pct: 100.0, muted: false }
    }
}

impl Pref {
    fn gain(&self) -> f32 {
        if self.muted {
            0.0
        } else {
            (self.pct.clamp(0.0, 200.0) / 100.0) as f32
        }
    }
    fn is_neutral(&self) -> bool {
        !self.muted && (self.pct - 100.0).abs() < 0.5
    }
}

struct Row {
    key: String,
    slider: Id,
    pct_label: Id,
    mute_btn: Id,
}

struct Ui {
    popover: Id,
    status_button: Id,
    delegate: Id,
    /// The popover's content view (flipped: y grows downwards).
    root: Id,
    subtitle: Id,
    reset_btn: Id,
    apps: Vec<AudioApp>,
    rows: Vec<Row>,
    prefs: HashMap<String, Pref>,
    signature: Option<String>,
    error: Option<String>,
    starved: Option<String>,
}

thread_local! {
    // AppKit is main-thread only, and so is all of this.
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
    static LAST_CLOSE: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Runs `f` on the UI state. Silently skips on re-entrancy rather than
/// panicking inside an ObjC callback.
fn with_ui(f: impl FnOnce(&mut Ui)) {
    UI.with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut() {
            if let Some(ui) = guard.as_mut() {
                f(ui);
            }
        }
    });
}

/// Destroys every tap, restoring normal audio. Safe from the signal handler.
pub fn shutdown_ui() {
    if let Ok(mut nodes) = NODES.try_lock() {
        for (_, n) in nodes.iter_mut() {
            n.stop();
        }
        nodes.clear();
    }
}

fn controlled_keys() -> Vec<String> {
    NODES.lock().map(|n| n.iter().map(|(k, _)| k.clone()).collect()).unwrap_or_default()
}

// ------------------------------------------------------------ view helpers

unsafe fn color(name: &str) -> Id {
    call(class("NSColor"), sel(name))
}

unsafe fn font(size: f64, weight: f64) -> Id {
    call2(class("NSFont"), sel("systemFontOfSize:weight:"), size, weight)
}

unsafe fn digit_font(size: f64, weight: f64) -> Id {
    call2(class("NSFont"), sel("monospacedDigitSystemFontOfSize:weight:"), size, weight)
}

unsafe fn symbol(name: &str, point_size: f64, weight: f64) -> Id {
    let img: Id = call2(
        class("NSImage"),
        sel("imageWithSystemSymbolName:accessibilityDescription:"),
        ns_string(name),
        NIL,
    );
    if img.is_null() {
        return img;
    }
    let cfg: Id = call2(
        class("NSImageSymbolConfiguration"),
        sel("configurationWithPointSize:weight:"),
        point_size,
        weight,
    );
    call1(img, sel("imageWithSymbolConfiguration:"), cfg)
}

unsafe fn label(text: &str, frame: NSRect, f: Id, color_name: &str) -> Id {
    let l: Id = call1(class("NSTextField"), sel("labelWithString:"), ns_string(text));
    call1::<(), _>(l, sel("setFont:"), f);
    call1::<(), _>(l, sel("setTextColor:"), color(color_name));
    call1::<(), _>(l, sel("setLineBreakMode:"), TRUNCATE_TAIL);
    call1::<(), _>(l, sel("setFrame:"), frame);
    l
}

unsafe fn separator(y: f64) -> Id {
    let b: Id = call(class("NSBox"), sel("alloc"));
    let b: Id = call1(b, sel("initWithFrame:"), rect(0.0, y, W, 1.0));
    call1::<(), _>(b, sel("setBoxType:"), BOX_SEPARATOR);
    b
}

unsafe fn text_button(title: &str, target: Id, action: &str, frame: NSRect) -> Id {
    let b: Id = call3(
        class("NSButton"),
        sel("buttonWithTitle:target:action:"),
        ns_string(title),
        target,
        sel(action),
    );
    call1::<(), _>(b, sel("setControlSize:"), CONTROL_SMALL);
    call1::<(), _>(b, sel("setFont:"), font(11.0, WEIGHT_REGULAR));
    call1::<(), _>(b, sel("setFrame:"), frame);
    b
}

unsafe fn app_icon(path: Option<&str>) -> Id {
    if let Some(p) = path {
        let ws: Id = call(class("NSWorkspace"), sel("sharedWorkspace"));
        let img: Id = call1(ws, sel("iconForFile:"), ns_string(p));
        if !img.is_null() {
            return img;
        }
    }
    symbol("waveform.circle.fill", 24.0, WEIGHT_REGULAR)
}

unsafe fn add(parent: Id, child: Id) {
    call1::<(), _>(parent, sel("addSubview:"), child);
}

unsafe fn set_text(l: Id, text: &str) {
    call1::<(), _>(l, sel("setStringValue:"), ns_string(text));
}

// ------------------------------------------------------------ rendering

fn pct_text(p: &Pref) -> String {
    if p.muted {
        "Muted".to_string()
    } else {
        format!("{}%", p.pct.round() as i64)
    }
}

/// Reflects one row's preference in its controls.
unsafe fn paint_row(row: &Row, p: &Pref) {
    set_text(row.pct_label, &pct_text(p));
    let tone = if p.muted {
        "tertiaryLabelColor"
    } else if p.pct > 100.5 {
        "systemOrangeColor" // amplifying: may clip
    } else if p.is_neutral() {
        "secondaryLabelColor"
    } else {
        "labelColor"
    };
    call1::<(), _>(row.pct_label, sel("setTextColor:"), color(tone));

    let silent = p.muted || p.pct < 0.5;
    let icon = if silent { "speaker.slash.fill" } else { "speaker.wave.2.fill" };
    call1::<(), _>(row.mute_btn, sel("setImage:"), symbol(icon, 13.0, WEIGHT_MEDIUM));
    let tint = if p.muted { "systemRedColor" } else { "secondaryLabelColor" };
    call1::<(), _>(row.mute_btn, sel("setContentTintColor:"), color(tint));
    call1::<(), _>(
        row.mute_btn,
        sel("setToolTip:"),
        ns_string(if p.muted { "Unmute" } else { "Mute" }),
    );
}

unsafe fn paint_status(ui: &Ui) {
    if ui.subtitle.is_null() {
        return;
    }
    let (text, tone) = if let Some(err) = &ui.error {
        (err.clone(), "systemRedColor")
    } else if let Some(name) = &ui.starved {
        (
            format!("No sound from {name} yet — check Audio Recording permission"),
            "systemOrangeColor",
        )
    } else {
        let adjusted = ui.prefs.values().filter(|p| !p.is_neutral()).count();
        let n = ui.apps.len();
        let mut s = match n {
            0 => "Nothing is playing".to_string(),
            1 => "1 app playing".to_string(),
            _ => format!("{n} apps playing"),
        };
        if adjusted > 0 {
            s.push_str(&format!("  ·  {adjusted} adjusted"));
        }
        (s, "secondaryLabelColor")
    };
    set_text(ui.subtitle, &text);
    call1::<(), _>(ui.subtitle, sel("setTextColor:"), color(tone));
    call1::<(), _>(ui.subtitle, sel("setToolTip:"), ns_string(&text));

    if !ui.reset_btn.is_null() {
        let any = ui.prefs.values().any(|p| !p.is_neutral()) || !controlled_keys().is_empty();
        call1::<(), _>(ui.reset_btn, sel("setEnabled:"), any as u8);
    }
}

fn body_height(rows: usize) -> f64 {
    if rows == 0 {
        EMPTY_H
    } else {
        rows as f64 * ROW_H + 2.0 * BODY_PAD
    }
}

/// Total panel height for a number of app rows.
fn panel_height(rows: usize) -> f64 {
    HEADER_H + body_height(rows) + FOOTER_H
}

/// Rebuilds the popover content for the current app list.
unsafe fn rebuild(ui: &mut Ui) {
    let n = ui.apps.len();
    let body_h = body_height(n);
    let height = panel_height(n);

    let page: Id = call(class("VWFlippedView"), sel("alloc"));
    let page: Id = call1(page, sel("initWithFrame:"), rect(0.0, 0.0, W, height));

    // ---- header
    add(
        page,
        label(
            "Volume Mixer",
            rect(PAD, 13.0, W - 2.0 * PAD, 18.0),
            font(13.0, WEIGHT_SEMIBOLD),
            "labelColor",
        ),
    );
    ui.subtitle = label(
        "",
        rect(PAD, 32.0, W - 2.0 * PAD, 15.0),
        font(11.0, WEIGHT_REGULAR),
        "secondaryLabelColor",
    );
    add(page, ui.subtitle);
    add(page, separator(HEADER_H - 1.0));

    // ---- body
    ui.rows.clear();
    if n == 0 {
        let top = HEADER_H + 26.0;
        let title = label(
            "No apps are playing audio",
            rect(PAD, top, W - 2.0 * PAD, 18.0),
            font(13.0, WEIGHT_MEDIUM),
            "secondaryLabelColor",
        );
        call1::<(), _>(title, sel("setAlignment:"), ALIGN_CENTER);
        add(page, title);
        let hint = label(
            "Start music or a video and it shows up here.",
            rect(PAD, top + 21.0, W - 2.0 * PAD, 15.0),
            font(11.0, WEIGHT_REGULAR),
            "tertiaryLabelColor",
        );
        call1::<(), _>(hint, sel("setAlignment:"), ALIGN_CENTER);
        add(page, hint);
    }
    for (i, app) in ui.apps.iter().enumerate() {
        let y = HEADER_H + BODY_PAD + i as f64 * ROW_H;
        let pref = ui.prefs.get(&app.key).copied().unwrap_or_default();
        let text_x = PAD + ICON + 10.0;
        let right_x = W - PAD - RIGHT_COL;

        let icon: Id = call(class("NSImageView"), sel("alloc"));
        let icon: Id = call1(
            icon,
            sel("initWithFrame:"),
            rect(PAD, y + (ROW_H - ICON) / 2.0, ICON, ICON),
        );
        call1::<(), _>(icon, sel("setImage:"), app_icon(app.icon_path.as_deref()));
        call1::<(), _>(icon, sel("setImageScaling:"), IMAGE_SCALE_FIT);
        add(page, icon);

        let name = label(
            &app.name,
            rect(text_x, y + 6.0, right_x - text_x - 6.0, 17.0),
            font(13.0, WEIGHT_REGULAR),
            "labelColor",
        );
        call1::<(), _>(name, sel("setToolTip:"), ns_string(&app.name));
        add(page, name);

        let pct_label = label(
            "",
            rect(right_x, y + 7.0, RIGHT_COL, 15.0),
            digit_font(11.0, WEIGHT_MEDIUM),
            "secondaryLabelColor",
        );
        call1::<(), _>(pct_label, sel("setAlignment:"), ALIGN_RIGHT);
        add(page, pct_label);

        let slider: Id = call5(
            class("NSSlider"),
            sel("sliderWithValue:minValue:maxValue:target:action:"),
            pref.pct,
            0.0f64,
            200.0f64,
            ui.delegate,
            sel("sliderChanged:"),
        );
        call1::<(), _>(slider, sel("setControlSize:"), CONTROL_SMALL);
        call1::<(), _>(slider, sel("setContinuous:"), 1u8);
        call1::<(), _>(slider, sel("setTag:"), i as isize);
        call1::<(), _>(
            slider,
            sel("setFrame:"),
            rect(text_x + 2.0, y + 25.0, right_x - text_x - 10.0, 20.0),
        );
        call1::<(), _>(
            slider,
            sel("setToolTip:"),
            ns_string("Drag to set this app's volume (0–200%)"),
        );
        add(page, slider);

        let mute_btn: Id = call3(
            class("NSButton"),
            sel("buttonWithImage:target:action:"),
            symbol("speaker.wave.2.fill", 13.0, WEIGHT_MEDIUM),
            ui.delegate,
            sel("muteClicked:"),
        );
        call1::<(), _>(mute_btn, sel("setBordered:"), 0u8);
        call1::<(), _>(mute_btn, sel("setTag:"), i as isize);
        call1::<(), _>(
            mute_btn,
            sel("setFrame:"),
            rect(W - PAD - 22.0, y + 24.0, 26.0, 22.0),
        );
        add(page, mute_btn);

        let row = Row { key: app.key.clone(), slider, pct_label, mute_btn };
        paint_row(&row, &pref);
        ui.rows.push(row);
    }

    // ---- footer
    let footer_y = HEADER_H + body_h;
    add(page, separator(footer_y));
    ui.reset_btn = text_button(
        "Reset All",
        ui.delegate,
        "resetAll:",
        rect(PAD, footer_y + 9.0, 84.0, 26.0),
    );
    call1::<(), _>(
        ui.reset_btn,
        sel("setToolTip:"),
        ns_string("Put every app back to its normal volume"),
    );
    add(page, ui.reset_btn);
    let quit = text_button(
        "Quit",
        ui.delegate,
        "quit:",
        rect(W - PAD - 60.0, footer_y + 9.0, 60.0, 26.0),
    );
    call1::<(), _>(quit, sel("setToolTip:"), ns_string("Restore normal audio and quit"));
    add(page, quit);

    // ---- swap in
    call1::<(), _>(ui.root, sel("setFrameSize:"), NSSize { w: W, h: height });
    let subviews: Id = call1(class("NSArray"), sel("arrayWithObject:"), page);
    call1::<(), _>(ui.root, sel("setSubviews:"), subviews);
    call::<()>(page, sel("release"));
    if !ui.popover.is_null() {
        call1::<(), _>(ui.popover, sel("setContentSize:"), NSSize { w: W, h: height });
    }
    paint_status(ui);
}

// ------------------------------------------------------------ audio glue

/// Appends a line to ~/Library/Logs/VolumeWizard.log (a bundled app has no
/// terminal to print to, so this is where to look when sound misbehaves).
fn log(line: &str) {
    use std::io::Write;
    let Some(home) = std::env::var_os("HOME") else { return };
    let path = std::path::Path::new(&home).join("Library/Logs/VolumeWizard.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(f, "{secs} {line}");
    }
}

/// Makes the tap for `key` match its preference: create, update or release.
fn apply(ui: &mut Ui, key: &str) {
    let pref = ui.prefs.get(key).copied().unwrap_or_default();
    let gain = pref.gain();
    let mut nodes = NODES.lock().unwrap();
    if let Some((_, node)) = nodes.iter().find(|(k, _)| k == key) {
        node.set_volume(gain);
        return;
    }
    if pref.is_neutral() {
        return; // untouched apps keep their normal audio path
    }
    let Some(app) = ui.apps.iter().find(|a| a.key == key) else { return };
    let mut node = AppVolumeNode::new(app);
    node.set_initial_volume(gain); // before start: no full-volume blip
    match node.start() {
        Ok(()) => {
            log(&format!("tap started: {} ids={:?} gain={gain}", app.name, app.object_ids));
            nodes.push((key.to_string(), node));
            ui.error = None;
        }
        Err(e) => {
            log(&format!("tap FAILED: {} ids={:?}: {e}", app.name, app.object_ids));
            eprintln!("✗ \"{}\": {e}", app.name);
            ui.error = Some(format!(
                "Can't control {} — allow audio capture in Privacy settings",
                app.name
            ));
        }
    }
}

/// Releases taps the user has put back to plain 100 % (not while dragging).
fn release_neutral(ui: &Ui) {
    let mut nodes = NODES.lock().unwrap();
    nodes.retain(|(key, _)| !ui.prefs.get(key).copied().unwrap_or_default().is_neutral());
}

/// Re-creates a controlled app's tap when it no longer fits:
/// - the app started playing from another process (new browser tab, new
///   helper) that the tap does not cover yet, or
/// - the tap has only ever received silence, which is what macOS delivers
///   until audio recording is allowed — a fresh tap picks the grant up.
fn retap_if_needed(app: &AudioApp) {
    if app.object_ids.is_empty() {
        return; // not playing right now
    }
    let mut nodes = NODES.lock().unwrap();
    let Some(slot) = nodes.iter_mut().find(|(k, _)| *k == app.key) else { return };
    let covered = slot.1.object_ids();
    let complete = app.object_ids.iter().all(|id| covered.contains(id));
    let starved = slot.1.wants_retry(Duration::from_secs(4));
    if complete && !starved {
        return;
    }
    let mut next = AppVolumeNode::new(app);
    if starved {
        next.set_replaces_starved(); // keep the warning up across retries
    }
    next.set_initial_volume(slot.1.volume());
    // Start the replacement first so the app never leaks through unmuted.
    if next.start().is_ok() {
        slot.1 = next; // old node is dropped → its tap is destroyed
    }
}

/// Name of a tapped, playing app that macOS is only feeding silence for —
/// what a missing audio-recording permission looks like from here.
fn starved_app(ui: &Ui) -> Option<String> {
    let nodes = NODES.lock().unwrap();
    nodes
        .iter()
        .filter(|(_, n)| n.is_starved(Duration::from_secs(3)))
        .find_map(|(key, _)| {
            ui.apps
                .iter()
                .find(|a| &a.key == key && !a.object_ids.is_empty())
                .map(|a| a.name.clone())
        })
}

/// Rescans audio apps and rebuilds the rows when the set changed.
unsafe fn refresh(ui: &mut Ui, force: bool) {
    let mut apps = procs::list_audio_apps();

    // Keep rows for controlled apps that paused, so they stay adjustable.
    let controlled = controlled_keys();
    for mut old in ui.apps.drain(..) {
        if controlled.contains(&old.key) && !apps.iter().any(|a| a.key == old.key) {
            old.object_ids.clear(); // not playing right now
            apps.push(old);
        }
    }
    apps.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    for app in &apps {
        retap_if_needed(app);
    }
    ui.apps = apps;
    ui.starved = starved_app(ui);
    // Per-second engine stats, only when asked for (VW_DEBUG=1).
    if std::env::var_os("VW_DEBUG").is_some() {
        let nodes = NODES.lock().unwrap();
        for (_, n) in nodes.iter() {
            let (callbacks, peak) = n.stats();
            log(&format!(
                "node {}: callbacks={callbacks} input_peak={peak} gain={}",
                n.app_name,
                n.volume()
            ));
        }
    }

    let dragging: usize = call(class("NSEvent"), sel("pressedMouseButtons"));
    if dragging != 0 && !force {
        return; // never pull a slider out from under the cursor
    }
    release_neutral(ui);
    ui.prefs.retain(|key, pref| !pref.is_neutral() || ui.apps.iter().any(|a| &a.key == key));

    let sig = ui.apps.iter().map(|a| a.key.as_str()).collect::<Vec<_>>().join("|");
    if force || ui.signature.as_deref() != Some(&sig) {
        ui.signature = Some(sig);
        rebuild(ui);
    } else {
        paint_status(ui);
    }
}

// ------------------------------------------------------------ actions

extern "C" fn slider_changed(_this: Id, _sel: Sel, sender: Id) {
    unsafe {
        let tag: isize = call(sender, sel("tag"));
        let mut v: f64 = call(sender, sel("doubleValue"));
        // Detent at 100 % so "normal" is easy to hit.
        if (v - 100.0).abs() < 4.0 {
            v = 100.0;
            call1::<(), _>(sender, sel("setDoubleValue:"), v);
        }
        let v = v.round();
        with_ui(|ui| {
            let Some(row) = ui.rows.get(tag as usize) else { return };
            let key = row.key.clone();
            let pref = ui.prefs.entry(key.clone()).or_default();
            pref.pct = v;
            pref.muted = false; // touching the slider unmutes, like macOS
            let pref = *pref;
            apply(ui, &key);
            if let Some(row) = ui.rows.get(tag as usize) {
                paint_row(row, &pref);
            }
            paint_status(ui);
        });
    }
}

extern "C" fn mute_clicked(_this: Id, _sel: Sel, sender: Id) {
    unsafe {
        let tag: isize = call(sender, sel("tag"));
        with_ui(|ui| {
            let Some(row) = ui.rows.get(tag as usize) else { return };
            let key = row.key.clone();
            let pref = ui.prefs.entry(key.clone()).or_default();
            pref.muted = !pref.muted;
            if !pref.muted && pref.pct < 0.5 {
                pref.pct = 100.0; // unmuting a zeroed slider should be audible
            }
            let pref = *pref;
            apply(ui, &key);
            if let Some(row) = ui.rows.get(tag as usize) {
                call1::<(), _>(row.slider, sel("setDoubleValue:"), pref.pct);
                paint_row(row, &pref);
            }
            paint_status(ui);
        });
    }
}

extern "C" fn reset_all(_this: Id, _sel: Sel, _sender: Id) {
    unsafe {
        shutdown_ui();
        with_ui(|ui| {
            ui.prefs.clear();
            ui.error = None;
            ui.starved = None;
            refresh(ui, true);
        });
    }
}

extern "C" fn quit(_this: Id, _sel: Sel, _sender: Id) {
    unsafe {
        shutdown_ui();
        let app: Id = call(class("NSApplication"), sel("sharedApplication"));
        call1::<(), _>(app, sel("terminate:"), NIL);
    }
}

extern "C" fn will_terminate(_this: Id, _sel: Sel, _note: Id) {
    shutdown_ui();
}

extern "C" fn tick(_this: Id, _sel: Sel, _timer: Id) {
    unsafe {
        with_ui(|ui| refresh(ui, false));
    }
}

extern "C" fn popover_did_close(_this: Id, _sel: Sel, _note: Id) {
    LAST_CLOSE.with(|c| c.set(Some(Instant::now())));
}

unsafe fn show_popover_now() {
    let mut target: Option<(Id, Id)> = None;
    with_ui(|ui| {
        refresh(ui, false);
        target = Some((ui.popover, ui.status_button));
    });
    let Some((popover, button)) = target else { return };
    let app: Id = call(class("NSApplication"), sel("sharedApplication"));
    call1::<(), _>(app, sel("activateIgnoringOtherApps:"), 1u8);
    let bounds: NSRect = call(button, sel("bounds"));
    call3::<(), _, _, _>(
        popover,
        sel("showRelativeToRect:ofView:preferredEdge:"),
        bounds,
        button,
        EDGE_MIN_Y,
    );
    // Key window → sliders draw in their active (accent) colour.
    let vc: Id = call(popover, sel("contentViewController"));
    let view: Id = call(vc, sel("view"));
    let window: Id = call(view, sel("window"));
    if !window.is_null() {
        call::<()>(window, sel("makeKeyWindow"));
        make_see_through(window, view);
    }
}

/// How much of the popover's frosted backdrop is kept (0 = clear glass).
const BACKDROP_ALPHA: f64 = 0.45;

/// Thins out the popover's blurred backdrop so the desktop shows through,
/// while the controls and text stay fully opaque.
unsafe fn make_see_through(window: Id, content: Id) {
    call1::<(), _>(window, sel("setOpaque:"), 0u8);
    call1::<(), _>(window, sel("setBackgroundColor:"), color("clearColor"));
    let top: Id = call(window, sel("contentView"));
    let frame: Id = call(top, sel("superview"));
    let start = if frame.is_null() { top } else { frame };
    if fade_backdrops(start, content) == 0 {
        // Unknown backdrop on this macOS version: fade the whole panel a bit.
        call1::<(), _>(window, sel("setAlphaValue:"), 0.88f64);
    }
}

unsafe fn fade_backdrops(view: Id, content: Id) -> usize {
    if view.is_null() || view == content {
        return 0; // never fade our own controls
    }
    let mut found = 0;
    for name in ["NSVisualEffectView", "NSGlassEffectView"] {
        let cls = class(name);
        if cls.is_null() {
            continue;
        }
        let is_kind: u8 = call1(view, sel("isKindOfClass:"), cls);
        if is_kind != 0 {
            // Only fade it if our content is not inside it.
            let holds: u8 = call1(content, sel("isDescendantOf:"), view);
            if holds == 0 {
                call1::<(), _>(view, sel("setAlphaValue:"), BACKDROP_ALPHA);
                return 1;
            }
        }
    }
    let subs: Id = call(view, sel("subviews"));
    let count: usize = call(subs, sel("count"));
    for i in 0..count {
        let child: Id = call1(subs, sel("objectAtIndex:"), i);
        found += fade_backdrops(child, content);
    }
    found
}

extern "C" fn show_popover(_this: Id, _sel: Sel, _sender: Id) {
    unsafe { show_popover_now() }
}

extern "C" fn toggle_popover(_this: Id, _sel: Sel, _sender: Id) {
    unsafe {
        let mut popover: Id = NIL;
        with_ui(|ui| popover = ui.popover);
        if popover.is_null() {
            return;
        }
        let shown: u8 = call(popover, sel("isShown"));
        if shown != 0 {
            call1::<(), _>(popover, sel("performClose:"), NIL);
            return;
        }
        // A click on the icon while open first dismisses the (transient)
        // popover; don't let the same click reopen it.
        let just_closed = LAST_CLOSE
            .with(|c| c.get())
            .map(|t| t.elapsed() < Duration::from_millis(250))
            .unwrap_or(false);
        if !just_closed {
            show_popover_now();
        }
    }
}

extern "C" fn is_flipped(_this: Id, _sel: Sel) -> bool {
    true
}

unsafe fn register_classes() {
    let controller = objc_allocateClassPair(class("NSObject"), c"VWController".as_ptr(), 0);
    let actions: [(&str, extern "C" fn(Id, Sel, Id)); 9] = [
        ("togglePopover:", toggle_popover),
        ("showPopover:", show_popover),
        ("sliderChanged:", slider_changed),
        ("muteClicked:", mute_clicked),
        ("resetAll:", reset_all),
        ("quit:", quit),
        ("tick:", tick),
        ("popoverDidClose:", popover_did_close),
        ("applicationWillTerminate:", will_terminate),
    ];
    for (name, imp) in actions {
        class_addMethod(controller, sel(name), imp as *const c_void, c"v@:@".as_ptr());
    }
    objc_registerClassPair(controller);

    // Top-left origin makes the row layout read top to bottom.
    let flipped = objc_allocateClassPair(class("NSView"), c"VWFlippedView".as_ptr(), 0);
    class_addMethod(flipped, sel("isFlipped"), is_flipped as *const c_void, c"B@:".as_ptr());
    objc_registerClassPair(flipped);
}

unsafe fn new_ui(popover: Id, status_button: Id, delegate: Id) -> Ui {
    let root: Id = call(class("VWFlippedView"), sel("alloc"));
    let root: Id = call1(root, sel("initWithFrame:"), rect(0.0, 0.0, W, 200.0));
    Ui {
        popover,
        status_button,
        delegate,
        root,
        subtitle: NIL,
        reset_btn: NIL,
        apps: Vec::new(),
        rows: Vec::new(),
        prefs: HashMap::new(),
        signature: None,
        error: None,
        starved: None,
    }
}

// ------------------------------------------------------------ entry points

pub fn run() -> Result<(), String> {
    unsafe {
        let app: Id = call(class("NSApplication"), sel("sharedApplication"));
        // Menu-bar utility: no Dock icon, no app menu.
        call1::<u8, _>(app, sel("setActivationPolicy:"), ACTIVATION_ACCESSORY);

        register_classes();
        let delegate: Id = call(class("VWController"), sel("alloc"));
        let delegate: Id = call(delegate, sel("init"));
        call1::<(), _>(app, sel("setDelegate:"), delegate);

        // ---- menu-bar item
        let bar: Id = call(class("NSStatusBar"), sel("systemStatusBar"));
        let item: Id = call1(bar, sel("statusItemWithLength:"), -1.0f64);
        if item.is_null() {
            return Err("could not create the menu-bar item".into());
        }
        let _: Id = call(item, sel("retain"));
        let button: Id = call(item, sel("button"));
        let icon = symbol("slider.vertical.3", 15.0, WEIGHT_MEDIUM);
        if icon.is_null() {
            call1::<(), _>(button, sel("setTitle:"), ns_string("Mixer"));
        } else {
            call1::<(), _>(icon, sel("setTemplate:"), 1u8);
            call1::<(), _>(button, sel("setImage:"), icon);
        }
        call1::<(), _>(button, sel("setToolTip:"), ns_string("VolumeWizard — per-app volume"));
        call1::<(), _>(button, sel("setTarget:"), delegate);
        call1::<(), _>(button, sel("setAction:"), sel("togglePopover:"));

        // ---- popover
        let popover: Id = call(class("NSPopover"), sel("alloc"));
        let popover: Id = call(popover, sel("init"));
        call1::<(), _>(popover, sel("setBehavior:"), POPOVER_TRANSIENT);
        call1::<(), _>(popover, sel("setDelegate:"), delegate);

        let mut ui = new_ui(popover, button, delegate);
        let vc: Id = call(class("NSViewController"), sel("alloc"));
        let vc: Id = call(vc, sel("init"));
        call1::<(), _>(vc, sel("setView:"), ui.root);
        call1::<(), _>(popover, sel("setContentViewController:"), vc);
        refresh(&mut ui, true);
        UI.with(|cell| *cell.borrow_mut() = Some(ui));

        // ---- refresh timer (common modes: keeps running while dragging)
        let timer: Id = call5(
            class("NSTimer"),
            sel("timerWithTimeInterval:target:selector:userInfo:repeats:"),
            1.0f64,
            delegate,
            sel("tick:"),
            NIL,
            1u8,
        );
        let run_loop: Id = call(class("NSRunLoop"), sel("currentRunLoop"));
        call2::<(), _, _>(run_loop, sel("addTimer:forMode:"), timer, NSRunLoopCommonModes);

        // Open once at launch, after the menu bar has placed the icon.
        call3::<(), _, _, _>(
            delegate,
            sel("performSelector:withObject:afterDelay:"),
            sel("showPopover:"),
            NIL,
            0.4f64,
        );

        eprintln!("VolumeWizard is in the menu bar (mixer icon). Quit from its panel or with Ctrl-C.");
        call::<()>(app, sel("run"));
        shutdown_ui();
        Ok(())
    }
}

/// Renders the panel to a PNG without showing anything on screen
/// (`volumewizard snapshot out.png [dark] [demo]`). Used to check the layout.
pub fn snapshot(path: &str, dark: bool, demo: Option<usize>) -> Result<(), String> {
    unsafe {
        let _app: Id = call(class("NSApplication"), sel("sharedApplication"));
        register_classes();
        let mut ui = new_ui(NIL, NIL, NIL);

        if let Some(rows) = demo {
            let pool = [
                ("FaceTime", "/System/Applications/FaceTime.app", Pref { pct: 150.0, muted: false }),
                ("Music", "/System/Applications/Music.app", Pref::default()),
                ("Podcasts", "/System/Applications/Podcasts.app", Pref { pct: 60.0, muted: true }),
                ("Safari", "/Applications/Safari.app", Pref { pct: 35.0, muted: false }),
            ];
            for i in 0..rows {
                let (name, path, pref) = pool[i % pool.len()];
                let key = format!("{path}#{i}");
                ui.prefs.insert(key.clone(), pref);
                ui.apps.push(AudioApp {
                    key,
                    name: if i < pool.len() { name.to_string() } else { format!("{name} {}", i / pool.len() + 1) },
                    pid: 0,
                    icon_path: Some(path.to_string()),
                    object_ids: Vec::new(),
                });
            }
        } else {
            ui.apps = procs::list_audio_apps();
        }
        rebuild(&mut ui);

        let frame: NSRect = call(ui.root, sel("frame"));
        let window: Id = call(class("NSWindow"), sel("alloc"));
        let window: Id = call4(
            window,
            sel("initWithContentRect:styleMask:backing:defer:"),
            rect(-10000.0, -10000.0, frame.w, frame.h),
            0usize,
            2usize,
            0u8,
        );
        let name = if dark { NSAppearanceNameDarkAqua } else { NSAppearanceNameAqua };
        let appearance: Id = call1(class("NSAppearance"), sel("appearanceNamed:"), name);
        call1::<(), _>(window, sel("setAppearance:"), appearance);
        // An opaque backdrop standing in for the popover's own material.
        let backdrop: Id = call(class("NSBox"), sel("alloc"));
        let backdrop: Id = call1(backdrop, sel("initWithFrame:"), rect(0.0, 0.0, frame.w, frame.h));
        call1::<(), _>(backdrop, sel("setBoxType:"), 4usize); // custom
        call1::<(), _>(backdrop, sel("setBorderWidth:"), 0.0f64);
        call1::<(), _>(backdrop, sel("setContentViewMargins:"), NSSize::default());
        call1::<(), _>(backdrop, sel("setFillColor:"), color("windowBackgroundColor"));
        call1::<(), _>(window, sel("setContentView:"), backdrop);
        add(backdrop, ui.root);
        // App icons arrive asynchronously; give them a moment to load.
        let until: Id = call1(class("NSDate"), sel("dateWithTimeIntervalSinceNow:"), 0.5f64);
        let run_loop: Id = call(class("NSRunLoop"), sel("currentRunLoop"));
        call1::<(), _>(run_loop, sel("runUntilDate:"), until);
        call::<()>(window, sel("displayIfNeeded"));

        let bounds: NSRect = call(backdrop, sel("bounds"));
        let rep: Id = call1(backdrop, sel("bitmapImageRepForCachingDisplayInRect:"), bounds);
        if rep.is_null() {
            return Err("could not create a bitmap for the panel".into());
        }
        call2::<(), _, _>(backdrop, sel("cacheDisplayInRect:toBitmapImageRep:"), bounds, rep);
        let props: Id = call(class("NSDictionary"), sel("dictionary"));
        let png: Id = call2(rep, sel("representationUsingType:properties:"), 4usize, props);
        let ok: u8 = call2(png, sel("writeToFile:atomically:"), ns_string(path), 1u8);
        if ok == 0 {
            return Err(format!("could not write {path}"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gain_follows_percent() {
        assert_eq!(Pref { pct: 0.0, muted: false }.gain(), 0.0);
        assert_eq!(Pref { pct: 50.0, muted: false }.gain(), 0.5);
        assert_eq!(Pref { pct: 100.0, muted: false }.gain(), 1.0);
        assert_eq!(Pref { pct: 200.0, muted: false }.gain(), 2.0);
    }

    #[test]
    fn gain_is_clamped_to_the_slider_range() {
        assert_eq!(Pref { pct: -20.0, muted: false }.gain(), 0.0);
        assert_eq!(Pref { pct: 900.0, muted: false }.gain(), 2.0);
    }

    #[test]
    fn mute_silences_but_remembers_the_level() {
        let p = Pref { pct: 150.0, muted: true };
        assert_eq!(p.gain(), 0.0);
        assert_eq!(p.pct, 150.0);
    }

    #[test]
    fn only_unmuted_100_percent_is_neutral() {
        assert!(Pref::default().is_neutral());
        assert!(Pref { pct: 100.2, muted: false }.is_neutral());
        assert!(!Pref { pct: 100.0, muted: true }.is_neutral());
        assert!(!Pref { pct: 99.0, muted: false }.is_neutral());
        assert!(!Pref { pct: 101.0, muted: false }.is_neutral());
    }

    #[test]
    fn percent_label_text() {
        assert_eq!(pct_text(&Pref { pct: 35.4, muted: false }), "35%");
        assert_eq!(pct_text(&Pref { pct: 200.0, muted: false }), "200%");
        assert_eq!(pct_text(&Pref { pct: 60.0, muted: true }), "Muted");
    }

    #[test]
    fn layout_fits_inside_the_panel() {
        let text_x = PAD + ICON + 10.0;
        let right_x = W - PAD - RIGHT_COL;
        assert!(right_x - text_x > 150.0, "slider needs room");
        assert!(ICON < ROW_H);
    }

    #[test]
    fn panel_grows_one_row_at_a_time() {
        assert_eq!(panel_height(0), HEADER_H + EMPTY_H + FOOTER_H);
        for n in 1..40 {
            assert_eq!(panel_height(n + 1) - panel_height(n), ROW_H);
        }
        assert!(panel_height(1) < panel_height(0) + ROW_H, "one row is compact");
    }

    #[test]
    fn slider_detent_and_range_cover_every_position() {
        for pct in 0..=200 {
            let p = Pref { pct: pct as f64, muted: false };
            assert!((0.0..=2.0).contains(&p.gain()));
            assert_eq!(p.is_neutral(), pct == 100);
            assert_eq!(pct_text(&p), format!("{pct}%"));
        }
    }

    #[test]
    fn muting_any_level_is_silent_and_never_neutral() {
        for pct in [0.0, 1.0, 50.0, 100.0, 150.0, 200.0] {
            let p = Pref { pct, muted: true };
            assert_eq!(p.gain(), 0.0);
            assert!(!p.is_neutral());
            assert_eq!(pct_text(&p), "Muted");
        }
    }
}
