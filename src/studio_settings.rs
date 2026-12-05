//! File > Studio Settings (Alt+S): Studio's native Qt settings dialog
//! (RobloxSettingsDialog) and the values behind settings().
//!
//! Studio 0.747 (Vinegar, checks/studio-settings/inventory.md) shows a
//! search box, a page list (Studio, Selection, Script Editor, Diagnostics,
//! Network, Physics, Rendering), each page a property grid of settings()
//! members grouped by category, and Reset all settings / Close. The pages,
//! labels, order and defaults are generated into studio_settings_schema.rs.
//!
//! One store for the process: the dialog edits it, settings().Studio and
//! friends read and write it from Luau (crates/rustudio-engine/src/domains/services.rs), and the
//! editor reads the wired ones where it used fixed numbers before (camera
//! speeds, selection / hover outline, script editor and Output fonts and
//! colours, script timeout, soft snap margin, physics sleep, main volume…).
//!
//! Kept in `$XDG_CONFIG_HOME/rustudio/studio-settings.json` (only values
//! that differ from the defaults), for runs a person drives
//! (`layout_store::enabled`); tests and harness runs use the defaults and
//! never write. `RUSTUDIO_STUDIO_SETTINGS=<file>` picks the file for any
//! run (the persistence test uses it).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{OnceLock, RwLock};
use rustudio_core::time::Instant;

use egui::{Color32, FontId, Pos2, Rect, Sense, Vec2};

#[path = "studio_settings_schema.rs"]
mod schema;
pub use schema::DEFS;

/// A row's value type, as the dialog edits it.
#[derive(Clone, Copy, Debug)]
pub enum Kind {
    Bool,
    Int,
    Float,
    /// Enum name and its items (name, value, as the dialog spells it).
    Enum(&'static str, &'static [(&'static str, u32, &'static str)]),
    Color,
    Str,
    /// QFont: family and point size.
    Font,
    /// QDir: a folder.
    Dir,
    /// Shown greyed (Diagnostics' counts and version).
    ReadOnly,
}

/// A row's default.
#[derive(Clone, Copy, Debug)]
pub enum Dflt {
    B(bool),
    N(f64),
    E(u32),
    C(f64, f64, f64),
    S(&'static str),
    F(&'static str, f64),
    /// A folder under rustudio's data directory (Studio: %LOCALAPPDATA%\Roblox\<name>).
    Dir(&'static str),
    Live,
}

/// The settings rustudio acts on (camera, selection, Output, script editor,
/// plugins, audio, physics sleep, script timeout…). Every other row is
/// greyed out in the dialog. Read-only Diagnostics rows always count.
const HAS_EFFECT: &[(&str, &str)] = &[
    ("Studio", "Camera Speed"),
    ("Studio", "Camera Pan Speed"),
    ("Studio", "Camera Shift Speed"),
    ("Studio", "Camera Mouse Wheel Speed"),
    ("Studio", "Camera Zoom to Mouse Position"),
    ("Studio", "PluginsDir"),
    ("Studio", "ReloadLocalPluginsOnChange"),
    ("Studio", "Theme"),
    ("Studio", "Clear Output On Start"),
    ("Studio", "Output Font"),
    ("Studio", "Maximum Output Lines"),
    ("Studio", "ScriptTimeoutLength"),
    ("Studio", "Main Volume"),
    ("Studio", "Show Hidden Objects in Explorer"),
    ("Studio", "Show Core GUI in Explorer while Playing"),
    ("Studio", "Show Plugin GUI Service in Explorer"),
    ("Studio", "Show Light Guides"),
    ("Studio", "Select/Hover Color"),
    ("Studio", "Line Thickness"),
    ("Studio", "DraggerSoftSnapMarginFactor"),
    ("Studio", "Use Bounding Box Move Handles"),
    ("Studio", "DraggerShowTargetSnap"),
    ("Studio", "DraggerShowMeasurement"),
    ("Studio", "DraggerActiveColor"),
    ("Studio", "DraggerPassiveColor"),
    ("Studio", "Pivot Snap To Geometry Color"),
    ("Studio", "Show Hover Over"),
    ("Studio", "Select Color"),
    ("Studio", "Hover Over Color"),
    ("Studio", "Active Color"),
    ("Studio", "Selection Line Thickness"),
    ("Studio", "Hover Line Thickness"),
    ("Studio", "Font"),
    ("Studio", "Text Wrapping"),
    ("Studio", "Text Color"),
    ("Studio", "Background Color"),
    ("Studio", "Keyword Color"),
    ("Studio", "Built-in Function Color"),
    ("Studio", "String Color"),
    ("Studio", "Number Color"),
    ("Studio", "Comment Color"),
    ("Studio", "Operator Color"),
    // Auto-indent (script_editor/indent.rs).
    ("Studio", "Tab Width"),
    ("Studio", "Indent Using Spaces"),
    ("Studio", "Auto Indent Rule"),
    ("Studio", "Format On Type"),
    ("Studio", "Auto Clean Empty Line"),
    ("Studio", "Auto-Recovery Enabled"),
    ("Studio", "Auto-Recovery Interval (Minutes)"),
    ("PhysicsSettings", "AllowSleep"),
    ("PhysicsSettings", "AreAnchorsShown"),
    ("RenderSettings", "ShowBoundingBoxes"),
];

pub fn has_effect(d: &Def) -> bool {
    matches!(d.kind, Kind::ReadOnly) || HAS_EFFECT.contains(&(d.class, d.prop))
}

pub struct Def {
    pub page: &'static str,
    pub cat: &'static str,
    pub label: &'static str,
    /// The settings() item's class and the member's name.
    pub class: &'static str,
    pub prop: &'static str,
    pub kind: Kind,
    pub dflt: Dflt,
}

/// The dialog's pages in order.
pub const PAGES: &[&str] = &["Studio", "Selection", "Script Editor", "Diagnostics", "Network", "Physics", "Rendering"];

/// The page after Studio's: rustudio's own options (crates/rustudio-core/src/rustudio_settings.rs).
pub const RUSTUDIO_PAGE: usize = PAGES.len();
const RUSTUDIO_PAGE_NAME: &str = "rustudio";

fn page_name(i: usize) -> &'static str {
    PAGES.get(i).copied().unwrap_or(RUSTUDIO_PAGE_NAME)
}


#[derive(Clone, Debug, PartialEq)]
pub enum Val {
    Bool(bool),
    Num(f64),
    Enum(u32),
    Color([f32; 3]),
    Str(String),
    Font(String, f64),
}

impl Def {
    pub fn default_val(&self) -> Val {
        match self.dflt {
            Dflt::B(b) => Val::Bool(b),
            Dflt::N(n) => Val::Num(n),
            Dflt::E(e) => Val::Enum(e),
            Dflt::C(r, g, b) => Val::Color([r as f32, g as f32, b as f32]),
            Dflt::S(s) => Val::Str(s.to_string()),
            Dflt::F(f, pt) => Val::Font(f.to_string(), pt),
            Dflt::Dir(d) => Val::Str(default_dir(d)),
            Dflt::Live => Val::Str(String::new()),
        }
    }

    fn key(&self) -> String {
        format!("{}.{}", self.class, self.prop)
    }
}

fn default_dir(name: &str) -> String {
    rustudio_core::paths::data().join("rustudio").join(name).display().to_string()
}

/// Index of (class, member) in DEFS.
pub fn index(class: &str, prop: &str) -> Option<usize> {
    static IDX: OnceLock<HashMap<(&'static str, &'static str), usize>> = OnceLock::new();
    IDX.get_or_init(|| DEFS.iter().enumerate().map(|(i, d)| ((d.class, d.prop), i)).collect())
        .get(&(class, prop))
        .copied()
}

// ------------------------------------------------------------------ store

struct Store {
    vals: Vec<Val>,
    file: Option<PathBuf>,
    /// Changed since the last write, and when.
    dirty: Option<Instant>,
}

fn store() -> &'static RwLock<Store> {
    static S: OnceLock<RwLock<Store>> = OnceLock::new();
    S.get_or_init(|| {
        let file = std::env::var_os("RUSTUDIO_STUDIO_SETTINGS").map(PathBuf::from);
        let mut s = Store { vals: DEFS.iter().map(Def::default_val).collect(), file: None, dirty: None };
        if let Some(f) = file {
            load_into(&mut s, &f);
            s.file = Some(f);
        }
        RwLock::new(s)
    })
}

fn default_file() -> PathBuf {
    rustudio_core::paths::config().join("rustudio").join("studio-settings.json")
}

/// Startup: a run a person drives reads and keeps the user's settings
/// (RUSTUDIO_STUDIO_SETTINGS already chose a file otherwise).
pub fn init(persist: bool) {
    install_hooks();
    let mut s = store().write().unwrap();
    if s.file.is_none() && persist {
        let f = default_file();
        load_into(&mut s, &f);
        s.file = Some(f);
    }
    drop(s);
    apply_all();
}

/// The hooks the code below studio reads this store through, installed once:
/// the engine's settings() store and ScriptTimeoutLength
/// (crates/rustudio-engine/src/domains/settings_host.rs) and the flag reader physics and Play use
/// (`rustudio_settings::studio_flag`). Every start-up path that builds a
/// runtime calls this (through `init`; `#[cfg(test)]` code that builds one
/// without the app's start-up calls it too).
pub fn install_hooks() {
    // The engine's view of the store (settings() items and the runtime's
    // ScriptTimeoutLength, crates/rustudio-engine/src/domains/settings_host.rs): this is that hook.
    rustudio_engine::runtime::domains::settings_host::install(&HOST);
    // Physics and Play read Studio Settings from below the engine crate
    // through rustudio_settings (core): this is that reader.
    rustudio_core::rustudio_settings::install_studio_flag(|class, prop| match get(class, prop) {
        Some(Val::Bool(b)) => Some(b),
        _ => None,
    });
}

#[cfg(target_arch = "wasm32")]
const WEB_STORAGE_KEY: &str = "rustudio_studio_settings_v1";

fn load_into(s: &mut Store, f: &std::path::Path) {
    #[cfg(target_arch = "wasm32")]
    let text = {
        let _ = f;
        let Some(t) = web_sys::window()
            .and_then(|w| w.local_storage().ok().flatten())
            .and_then(|st| st.get_item(WEB_STORAGE_KEY).ok().flatten())
        else {
            return;
        };
        t
    };
    #[cfg(not(target_arch = "wasm32"))]
    let Ok(text) = std::fs::read_to_string(f) else { return };
    let map: serde_json::Map<String, serde_json::Value> = match serde_json::from_str(&text) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("rustudio: ignoring {}: {e}", f.display());
            return;
        }
    };
    for (i, d) in DEFS.iter().enumerate() {
        if let Some(v) = map.get(&d.key()).and_then(|j| from_json(d, j)) {
            s.vals[i] = v;
        }
    }
}

fn to_json(d: &Def, v: &Val) -> serde_json::Value {
    use serde_json::json;
    match (v, d.kind) {
        (Val::Bool(b), _) => json!(b),
        (Val::Num(n), _) => json!(n),
        (Val::Enum(e), Kind::Enum(_, items)) => {
            json!(items.iter().find(|x| x.1 == *e).map(|x| x.0.to_string()).unwrap_or_else(|| e.to_string()))
        }
        (Val::Enum(e), _) => json!(e),
        (Val::Color(c), _) => json!(c),
        (Val::Str(s), _) => json!(s),
        (Val::Font(f, pt), _) => json!({ "family": f, "size": pt }),
    }
}

fn from_json(d: &Def, j: &serde_json::Value) -> Option<Val> {
    Some(match d.kind {
        Kind::Bool => Val::Bool(j.as_bool()?),
        Kind::Int | Kind::Float => Val::Num(j.as_f64().filter(|n| n.is_finite())?),
        Kind::Enum(_, items) => Val::Enum(items.iter().find(|x| Some(x.0) == j.as_str())?.1),
        Kind::Color => {
            let a = j.as_array()?;
            let c = |i: usize| a.get(i).and_then(|x| x.as_f64()).map(|x| x as f32);
            Val::Color([c(0)?, c(1)?, c(2)?])
        }
        Kind::Str | Kind::Dir => Val::Str(j.as_str()?.to_string()),
        Kind::Font => Val::Font(j.get("family")?.as_str()?.to_string(), j.get("size")?.as_f64()?),
        Kind::ReadOnly => return None,
    })
}

fn file_text(s: &Store) -> String {
    let mut map = serde_json::Map::new();
    for (i, d) in DEFS.iter().enumerate() {
        if s.vals[i] != d.default_val() {
            map.insert(d.key(), to_json(d, &s.vals[i]));
        }
    }
    serde_json::to_string_pretty(&serde_json::Value::Object(map)).unwrap_or_default()
}

/// Writes pending changes now (the dialog closing, the app quitting).
pub fn flush() {
    let (file, text) = {
        let mut s = store().write().unwrap();
        if s.dirty.take().is_none() {
            return;
        }
        let Some(f) = s.file.clone() else { return };
        (f, file_text(&s))
    };
    #[cfg(target_arch = "wasm32")]
    {
        let _ = file;
        if let Some(st) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
            let _ = st.set_item(WEB_STORAGE_KEY, &text);
        }
        return;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if let Some(dir) = file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // Written beside it, then renamed: a crash mid-write keeps the old.
        let tmp = file.with_extension("json.tmp");
        if std::fs::write(&tmp, text).is_ok() {
            let _ = std::fs::rename(&tmp, &file);
        }
    }
}

/// Each frame: writes changes half a second after the last one (a dragged
/// value doesn't rewrite the file every frame).
pub fn tick() {
    let due = store().read().unwrap().dirty.is_some_and(|t| t.elapsed().as_secs_f32() > 0.5);
    if due {
        flush();
    }
}

pub fn get(class: &str, prop: &str) -> Option<Val> {
    let i = index(class, prop)?;
    Some(store().read().unwrap().vals[i].clone())
}

/// Sets a value (the dialog, settings() from Luau). Returns whether it changed.
pub fn set(class: &str, prop: &str, v: Val) -> bool {
    let Some(i) = index(class, prop) else { return false };
    {
        let mut s = store().write().unwrap();
        if s.vals[i] == v {
            return false;
        }
        s.vals[i] = v;
        s.dirty = Some(Instant::now());
    }
    apply(i);
    true
}

/// Every setting back to its default (Reset all settings).
pub fn reset_all() {
    {
        let mut s = store().write().unwrap();
        s.vals = DEFS.iter().map(Def::default_val).collect();
        s.dirty = Some(Instant::now());
    }
    apply_all();
}

/// Pushes a value into the engine parts that keep their own copy.
fn apply(i: usize) {
    let d = &DEFS[i];
    if (d.class, d.prop) == ("Studio", "Main Volume") {
        rustudio_engine::audio::set_studio_main(num("Studio", "Main Volume", 1.0) as f32);
    }
}

fn apply_all() {
    for i in 0..DEFS.len() {
        apply(i);
    }
}

// ------------------------------------------------------------------ typed reads (the wired settings)

pub fn num(class: &str, prop: &str, or: f64) -> f64 {
    match get(class, prop) {
        Some(Val::Num(n)) if n.is_finite() => n,
        _ => or,
    }
}

pub fn flag(class: &str, prop: &str, or: bool) -> bool {
    match get(class, prop) {
        Some(Val::Bool(b)) => b,
        _ => or,
    }
}

pub fn color(class: &str, prop: &str, or: Color32) -> Color32 {
    match get(class, prop) {
        Some(Val::Color(c)) => color32(c),
        _ => or,
    }
}

/// A QFont setting's size in egui points (Studio's 10 pt = rustudio's
/// 13 px text, the size the editor used before the setting existed).
pub fn font_px(class: &str, prop: &str) -> f32 {
    match get(class, prop) {
        Some(Val::Font(_, pt)) if pt.is_finite() && pt > 0.0 => (pt as f32 * 1.3).clamp(6.0, 72.0),
        _ => 13.0,
    }
}

pub fn studio(prop: &str, or: f64) -> f64 {
    num("Studio", prop, or)
}

/// Studio Settings > Camera > Camera Speed: fly studs/s (mech::FLY_SPEED at 1.5).
pub fn fly_speed() -> f32 {
    rustudio_core::mech::FLY_BASE_STEP * studio("Camera Speed", rustudio_core::mech::CAMERA_SPEED as f64) as f32 * rustudio_core::mech::FLY_TICK_HZ
}

/// Camera > Shift Speed: the wheel's studs per notch with Shift, and the
/// fly speed factor with Shift.
pub fn camera_shift_speed() -> f32 {
    studio("Camera Shift Speed", rustudio_core::mech::FLY_SHIFT_FACTOR as f64) as f32
}

/// Camera > Scroll Speed: studs per wheel notch.
pub fn camera_scroll_speed() -> f32 {
    studio("Camera Mouse Wheel Speed", rustudio_core::mech::WHEEL_STEP as f64) as f32
}

/// Camera > Scroll Towards Cursor Position.
pub fn camera_zoom_to_mouse() -> bool {
    flag("Studio", "Camera Zoom to Mouse Position", rustudio_core::mech::WHEEL_ZOOM_TO_MOUSE)
}

/// Camera > Pan Speed (a factor, default 1).
pub fn camera_pan_speed() -> f32 {
    studio("Camera Pan Speed", 1.0).max(0.0) as f32
}

/// The Camera page as the camera reads it (camera.rs takes a CameraPrefs:
/// the store is not reachable from the renderer).
pub fn camera_prefs() -> rustudio_render::camera::CameraPrefs {
    rustudio_render::camera::CameraPrefs {
        fly_speed: fly_speed(),
        shift_speed: camera_shift_speed(),
        scroll_speed: camera_scroll_speed(),
        zoom_to_mouse: camera_zoom_to_mouse(),
        pan_speed: camera_pan_speed(),
        look_sensitivity: rustudio_core::rustudio_settings::camera_sensitivity(),
        invert_y: rustudio_core::rustudio_settings::camera_invert_y(),
    }
}

/// Script Editor > Theme: the colours the editor's highlighter uses.
pub struct ScriptColors {
    pub text: Color32,
    pub background: Color32,
    pub keyword: Color32,
    pub builtin: Color32,
    pub string: Color32,
    pub number: Color32,
    pub comment: Color32,
    pub operator: Color32,
}

pub fn script_colors() -> ScriptColors {
    let s = store().read().unwrap();
    let c = |prop: &str| match index("Studio", prop).map(|i| &s.vals[i]) {
        Some(Val::Color(c)) => color32(*c),
        _ => Color32::GRAY,
    };
    ScriptColors {
        text: c("Text Color"),
        background: c("Background Color"),
        keyword: c("Keyword Color"),
        builtin: c("Built-in Function Color"),
        string: c("String Color"),
        number: c("Number Color"),
        comment: c("Comment Color"),
        operator: c("Operator Color"),
    }
}

/// Selection > Selection Line Thickness (2 = mech::SELECTION_OUTLINE_PX).
pub fn selection_outline_px() -> f32 {
    (rustudio_core::mech::SELECTION_OUTLINE_PX * studio("Selection Line Thickness", 2.0) as f32 / 2.0).clamp(0.0, 32.0)
}

/// Selection > Hover Line Thickness (4 = mech::HOVER_OUTLINE_PX).
pub fn hover_outline_px() -> f32 {
    (rustudio_core::mech::HOVER_OUTLINE_PX * studio("Hover Line Thickness", 4.0) as f32 / 4.0).clamp(0.0, 32.0)
}

/// Studio shows Color3 as floor(c × 255).
fn byte(c: f32) -> u8 {
    (c.clamp(0.0, 1.0) * 255.0 + 1e-4).floor() as u8
}

fn color32(c: [f32; 3]) -> Color32 {
    Color32::from_rgb(byte(c[0]), byte(c[1]), byte(c[2]))
}

// ------------------------------------------------------------------ live values (Diagnostics)

/// Diagnostics' read-only rows: InstanceCount, PlayerCount, DataModel, JobCount.
static LIVE: RwLock<[i64; 4]> = RwLock::new([0, 0, 1, 0]);

pub fn set_live(v: [i64; 4]) {
    *LIVE.write().unwrap() = v;
}

pub fn live(prop: &str) -> Option<i64> {
    let l = *LIVE.read().unwrap();
    Some(match prop {
        "InstanceCount" => l[0],
        "PlayerCount" => l[1],
        "DataModel" => l[2],
        "JobCount" => l[3],
        _ => return None,
    })
}

pub fn version() -> String {
    format!("{} (rustudio)", env!("CARGO_PKG_VERSION"))
}

/// What a row shows in its value column.
pub fn shown(d: &Def, v: &Val) -> String {
    match (v, d.kind) {
        (_, Kind::ReadOnly) => match d.prop {
            "RobloxVersion" => version(),
            p => live(p).unwrap_or(0).to_string(),
        },
        (Val::Bool(b), _) => b.to_string(),
        (Val::Num(n), Kind::Int) => format!("{}", n.round() as i64),
        (Val::Num(n), _) => fmt_num(*n),
        (Val::Enum(e), Kind::Enum(_, items)) => {
            items.iter().find(|x| x.1 == *e).map(|x| x.2.to_string()).unwrap_or_else(|| e.to_string())
        }
        (Val::Enum(e), _) => e.to_string(),
        (Val::Color(c), _) => format!("[{}, {}, {}]", byte(c[0]), byte(c[1]), byte(c[2])),
        (Val::Str(s), _) => s.clone(),
        (Val::Font(f, pt), _) => format!("{f} : {}pt, Normal", fmt_num(*pt)),
    }
}

/// Qt's %g-like number: 1.5, 0.2, 15, 0.04.
fn fmt_num(n: f64) -> String {
    let s = format!("{:.6}", n);
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" { "0".into() } else { s.to_string() }
}

/// Parses what was typed into a row (None: keep the old value).
pub fn parse(d: &Def, text: &str) -> Option<Val> {
    let t = text.trim();
    Some(match d.kind {
        Kind::Int => Val::Num(t.parse::<f64>().ok().filter(|n| n.is_finite())?.round()),
        Kind::Float => Val::Num(t.parse::<f64>().ok().filter(|n| n.is_finite())?),
        Kind::Color => {
            let n: Vec<f32> = t
                .trim_matches(|c| c == '[' || c == ']')
                .split(',')
                .filter_map(|x| x.trim().parse::<f32>().ok())
                .collect();
            if n.len() != 3 {
                return None;
            }
            Val::Color([n[0] / 255.0, n[1] / 255.0, n[2] / 255.0].map(|x| x.clamp(0.0, 1.0)))
        }
        Kind::Str | Kind::Dir => Val::Str(text.to_string()),
        Kind::Font => {
            // "Family : 12pt, Normal" or just a size.
            let (fam, rest) = t.split_once(':').unwrap_or(("", t));
            let pt: f64 = rest.trim().trim_end_matches(", Normal").trim_end_matches("pt").trim().parse().ok()?;
            let fam = if fam.trim().is_empty() { "Fira Mono" } else { fam.trim() };
            Val::Font(fam.to_string(), pt.clamp(1.0, 96.0))
        }
        _ => return None,
    })
}

// ------------------------------------------------------------------ the dialog

/// Dynamic theme-aware colors for the Studio Settings dialog.
mod c {
    use egui::Color32;
    use rustudio_engine::theme;
    #[inline] pub fn bg() -> Color32 { theme::panel() }
    #[inline] pub fn list() -> Color32 { theme::menu_bar() }
    #[inline] pub fn list_sel() -> Color32 {
        if theme::is_dark() && theme::panel() == theme::defaults::PANEL {
            Color32::from_rgb(19, 35, 93)
        } else {
            theme::select_bg()
        }
    }
    #[inline] pub fn list_hover() -> Color32 { theme::hover_bg() }
    #[inline] pub fn search() -> Color32 { theme::panel_alt() }
    #[inline] pub fn row() -> Color32 { theme::panel_dark() }
    #[inline] pub fn row_hover() -> Color32 { theme::hover_bg() }
    #[inline] pub fn button() -> Color32 { theme::panel_alt() }
    #[inline] pub fn text() -> Color32 { theme::text() }
    #[inline] pub fn text_dim() -> Color32 { theme::text_dim() }
    #[inline] pub fn check_on() -> Color32 {
        if theme::is_dark() { theme::text() } else { theme::accent() }
    }
    #[inline] pub fn check_off() -> Color32 { theme::panel_alt() }
    #[inline] pub fn check_mark() -> Color32 {
        if theme::is_dark() { theme::panel_dark() } else { theme::selection_text() }
    }
}

const ROW_H: f32 = 22.0;
const LIST_ROW_H: f32 = 30.0;
const FONT: f32 = 12.0;

#[derive(Default)]
pub struct Dialog {
    pub open: bool,
    pub page: usize,
    pub search: String,
    /// Collapsed categories (page, category).
    collapsed: std::collections::HashSet<(usize, &'static str)>,
    /// The row being typed into and its text.
    editing: Option<(usize, String)>,
    confirm_reset: bool,
    /// Fill the window (the comparison captures, sized like Vinegar's).
    pub fill: bool,
    /// The dialog's rect last frame (captures, tests).
    pub rect: Option<Rect>,
    /// Scroll the grid here once (captures: "Script Editor/700").
    scroll_to: Option<f32>,
    /// What was clickable last frame and where (the self-test clicks these).
    pub hits: Vec<(Hit, Rect)>,
    /// Scroll this row (DEFS index) into view once, as a person scrolls to
    /// it (the self-test, when the window is too short for the page).
    pub reveal: Option<usize>,
    /// Set by the Diagnostics section's "Send Debug Report…" button.
    pub open_debug_report_requested: bool,
    /// Set by the Addons section's "Manage Addons…" button.
    pub open_manage_addons_requested: bool,
    #[cfg(target_arch = "wasm32")]
    web_debug_tag: Option<String>,
    #[cfg(target_arch = "wasm32")]
    web_debug_feedback: Option<(String, Instant)>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Hit {
    Page(usize),
    /// A row's value cell (DEFS index).
    Value(usize),
    /// A rustudio option's value cell (rustudio_settings::OPTS index).
    Opt(usize),
    Close,
}

impl Dialog {
    /// Where `h` was drawn last frame.
    pub fn hit(&self, h: Hit) -> Option<Rect> {
        self.hits.iter().find(|(x, _)| *x == h).map(|(_, r)| *r)
    }
}

impl Dialog {
    /// Opens on `page` ("Physics"; "Studio/600": scrolled 600 px down;
    /// "Studio?speed": searching for "speed").
    pub fn open_at(&mut self, page: &str, fill: bool) {
        self.open = true;
        self.fill = fill;
        let (page, query) = page.split_once('?').unwrap_or((page, ""));
        self.search = query.to_string();
        let (page, scroll) = page.split_once('/').unwrap_or((page, ""));
        self.scroll_to = scroll.parse().ok();
        if let Some(i) = PAGES.iter().position(|p| p.eq_ignore_ascii_case(page)) {
            self.page = i;
        } else if page.eq_ignore_ascii_case(RUSTUDIO_PAGE_NAME) {
            self.page = RUSTUDIO_PAGE;
        }
    }

    fn matches(&self, d: &Def) -> bool {
        let q = self.search.trim().to_lowercase();
        q.is_empty() || d.label.to_lowercase().contains(&q)
    }

    fn matches_opt(&self, o: &rustudio_core::rustudio_settings::Opt) -> bool {
        let q = self.search.trim().to_lowercase();
        q.is_empty() || (o.key == "resolution" && "quality preset".contains(&q)) || o.cat.to_lowercase().contains(&q) || o.label.to_lowercase().contains(&q) || RUSTUDIO_PAGE_NAME.contains(&q)
    }

    pub fn ui(&mut self, ctx: &egui::Context) {
        if !self.open {
            return;
        }
        let screen = ctx.content_rect();
        let mut open = true;
        let mut win = egui::Window::new("Studio Settings")
            .id(egui::Id::new("studio_settings_dialog"))
            .collapsible(false)
            .frame(egui::Frame::window(&ctx.global_style()).fill(c::bg()).inner_margin(egui::Margin::same(0)).corner_radius(0));
        if self.fill {
            win = win.title_bar(false).fixed_rect(screen);
        } else {
            win = win
                .open(&mut open)
                .resizable(true)
                .default_size(Vec2::new(900.0, 620.0).min(screen.size() - Vec2::splat(40.0)))
                .default_pos(screen.center() - Vec2::new(450.0, 310.0).min(screen.size() * 0.5 - Vec2::splat(20.0)));
        }
        let mut close = false;
        let resp = win.show(ctx, |ui| close = self.body(ui));
        self.rect = resp.map(|r| r.response.rect);
        if !open || close {
            self.open = false;
            self.editing = None;
            flush();
            rustudio_core::rustudio_settings::flush();
        }
    }

    /// The search bar, page list, grid and buttons; true when Close was pressed.
    fn body(&mut self, ui: &mut egui::Ui) -> bool {
        self.hits.clear();
        let full = ui.available_rect_before_wrap();
        let full = if full.height() < 200.0 { Rect::from_min_size(full.min, Vec2::new(full.width(), 560.0)) } else { full };
        ui.allocate_rect(full, Sense::hover());
        let p = ui.painter().clone();
        p.rect_filled(full, 0.0, c::bg());

        // Search bar (Studio: 26 px, the magnifier, "Search...").
        let sr = Rect::from_min_size(full.min + Vec2::new(0.0, 10.0), Vec2::new(full.width(), 26.0));
        p.rect_filled(sr, 0.0, c::search());
        rustudio_engine::ti::paint(&p, Rect::from_center_size(Pos2::new(sr.min.x + 15.0, sr.center().y), Vec2::splat(16.0)), "search", c::text_dim());
        let te = Rect::from_min_max(Pos2::new(sr.min.x + 28.0, sr.min.y + 3.0), Pos2::new(sr.max.x - 26.0, sr.max.y - 3.0));
        let mut search = self.search.clone();
        ui.put(
            te,
            egui::TextEdit::singleline(&mut search)
                .id(egui::Id::new("studio_settings_search"))
                .hint_text(egui::RichText::new("Search...").color(c::text_dim()))
                .frame(egui::Frame::NONE)
                .font(FontId::proportional(FONT))
                .text_color(c::text()),
        );
        if !search.is_empty() {
            let xr = Rect::from_center_size(Pos2::new(sr.max.x - 14.0, sr.center().y), Vec2::splat(14.0));
            let x = ui.interact(xr, egui::Id::new("studio_settings_search_x"), Sense::click());
            rustudio_engine::ti::paint(&p, xr, "x", if x.hovered() { c::text() } else { c::text_dim() });
            if x.clicked() {
                search.clear();
            }
        }
        if search != self.search {
            self.search = search;
            self.editing = None;
        }

        // Pages that have a matching row; the shown page stays one of them.
        let mut visible: Vec<usize> = (0..PAGES.len())
            .filter(|&i| DEFS.iter().any(|d| d.page == PAGES[i] && self.matches(d)))
            .collect();
        if rustudio_core::rustudio_settings::OPTS.iter().any(|o| self.matches_opt(o)) {
            visible.push(RUSTUDIO_PAGE);
        }
        if !visible.contains(&self.page) {
            if let Some(&f) = visible.first() {
                self.page = f;
            }
        }

        let top = sr.max.y + 6.0;
        let bottom = full.max.y - 44.0;
        let list_w = (full.width() / 3.0).round();
        let list = Rect::from_min_max(Pos2::new(full.min.x, top), Pos2::new(full.min.x + list_w, bottom));
        p.rect_filled(list, 0.0, c::list());
        for (n, &i) in visible.iter().enumerate() {
            // (rustudio's page sits apart from Studio's, below a rule.)
            let gap = if i == RUSTUDIO_PAGE && n > 0 { 9.0 } else { 0.0 };
            let r = Rect::from_min_size(Pos2::new(list.min.x, list.min.y + n as f32 * LIST_ROW_H + gap), Vec2::new(list_w, LIST_ROW_H));
            if gap > 0.0 {
                p.hline(list.min.x + 4.0..=list.max.x - 4.0, r.min.y - gap / 2.0, egui::Stroke::new(1.0, c::text_dim().gamma_multiply(0.6)));
            }
            let resp = ui.interact(r, egui::Id::new(("studio_settings_page", i)), Sense::click());
            self.hits.push((Hit::Page(i), r));
            if i == self.page {
                p.rect_filled(r, 0.0, c::list_sel());
            } else if resp.hovered() {
                p.rect_filled(r, 0.0, c::list_hover());
            }
            p.text(Pos2::new(r.min.x + 4.0, r.center().y), egui::Align2::LEFT_CENTER, page_name(i), FontId::proportional(FONT), c::text());
            if resp.clicked() && i != self.page {
                self.page = i;
                self.editing = None;
            }
        }

        let grid = Rect::from_min_max(Pos2::new(list.max.x + 5.0, top), Pos2::new(full.max.x - 2.0, bottom));
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(grid).layout(egui::Layout::top_down(egui::Align::Min)));
        child.set_clip_rect(grid);
        let mut area = egui::ScrollArea::vertical()
            .id_salt(("studio_settings_grid", self.page, self.search.clone()))
            .auto_shrink([false, false]);
        if let Some(y) = self.scroll_to.take() {
            area = area.vertical_scroll_offset(y);
        }
        area.show(&mut child, |ui| self.grid(ui));

        // Buttons.
        let mut close = false;
        let font = FontId::proportional(FONT);
        let button = |ui: &mut egui::Ui, r: Rect, id: &str, text: &str| {
            let resp = ui.interact(r, egui::Id::new(id), Sense::click());
            let fill = if resp.hovered() { c::list_hover().gamma_multiply(1.2) } else { c::button() };
            ui.painter().rect_filled(r, 0.0, fill);
            ui.painter().text(r.center(), egui::Align2::CENTER_CENTER, text, font.clone(), c::text());
            resp.clicked()
        };
        let by = full.max.y - 22.0;
        let rw = ui.fonts_mut(|f| f.layout_no_wrap("Reset all settings".into(), font.clone(), c::text()).size().x) + 10.0;
        if button(ui, Rect::from_center_size(Pos2::new(full.min.x + 4.0 + rw / 2.0, by), Vec2::new(rw, 24.0)), "studio_settings_reset", "Reset all settings") {
            self.confirm_reset = true;
        }
        let close_r = Rect::from_center_size(Pos2::new(full.max.x - 4.0 - 37.0, by), Vec2::new(74.0, 24.0));
        self.hits.push((Hit::Close, close_r));
        if button(ui, close_r, "studio_settings_close", "Close") {
            close = true;
        }
        if self.confirm_reset {
            self.reset_confirm(ui.ctx());
        }
        close
    }

    fn reset_confirm(&mut self, ctx: &egui::Context) {
        egui::Modal::new(egui::Id::new("studio_settings_reset_confirm")).show(ctx, |ui| {
            ui.set_width(320.0);
            ui.label(egui::RichText::new("Reset Settings").strong());
            ui.add_space(6.0);
            ui.label("Reset every Studio setting to its default?");
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.button("Reset All Settings").clicked() {
                    reset_all();
                    self.editing = None;
                    self.confirm_reset = false;
                }
                if ui.button("Cancel").clicked() {
                    self.confirm_reset = false;
                }
            });
        });
    }

    /// The page's property grid.
    fn grid(&mut self, ui: &mut egui::Ui) {
        if self.page == RUSTUDIO_PAGE {
            return self.rustudio_grid(ui);
        }
        let page = PAGES[self.page];
        let rows: Vec<usize> = (0..DEFS.len()).filter(|&i| DEFS[i].page == page && self.matches(&DEFS[i])).collect();
        let w = ui.available_width();
        let font = FontId::proportional(FONT);
        // The value column starts after the page's widest label (Qt sizes
        // the first column to its contents).
        let label_w = rows
            .iter()
            .map(|&i| ui.fonts_mut(|f| f.layout_no_wrap(DEFS[i].label.to_string(), font.clone(), c::text()).size().x))
            .fold(0.0f32, f32::max);
        let col = 22.0 + label_w + 8.0;
        ui.spacing_mut().item_spacing = Vec2::ZERO;
        let mut cat = "";
        for &i in &rows {
            let d = &DEFS[i];
            if d.cat != cat {
                cat = d.cat;
                let (r, resp) = ui.allocate_exact_size(Vec2::new(w, ROW_H), Sense::click());
                let open = !self.collapsed.contains(&(self.page, cat));
                paint_category(ui, r, cat, open);
                if resp.clicked() {
                    if open {
                        self.collapsed.insert((self.page, cat));
                    } else {
                        self.collapsed.remove(&(self.page, cat));
                    }
                }
            }
            if self.collapsed.contains(&(self.page, d.cat)) {
                continue;
            }
            self.row(ui, i, w, col);
        }
    }

    fn row(&mut self, ui: &mut egui::Ui, i: usize, w: f32, col: f32) {
        let top = ui.cursor().min;
        self.row_inner(ui, i, w, col);
        if !has_effect(&DEFS[i]) {
            // Greyed: stored and readable from settings() in Luau, but nothing
            // in rustudio acts on it yet.
            let r = Rect::from_min_size(top, Vec2::new(w, ROW_H - 1.0));
            ui.painter().rect_filled(r, 0.0, Color32::from_black_alpha(110));
            ui.interact(r, egui::Id::new(("studio_settings_noeffect", i)), Sense::hover())
                .on_hover_text("No effect in rustudio yet (scripts can still read it through settings())");
        }
    }

    fn row_inner(&mut self, ui: &mut egui::Ui, i: usize, w: f32, col: f32) {
        let d = &DEFS[i];
        let (r, resp) = ui.allocate_exact_size(Vec2::new(w, ROW_H), Sense::click());
        let inner = Rect::from_min_max(r.min, Pos2::new(r.max.x, r.max.y - 1.0));
        let p = ui.painter().clone();
        p.rect_filled(inner, 0.0, if resp.hovered() { c::row_hover() } else { c::row() });
        // The column divider.
        p.vline(r.min.x + col - 4.0, inner.y_range(), egui::Stroke::new(1.0, c::bg()));
        let ro = matches!(d.kind, Kind::ReadOnly);
        let tc = if ro { c::text_dim() } else { c::text() };
        let font = FontId::proportional(FONT);
        p.text(Pos2::new(r.min.x + 22.0, r.center().y), egui::Align2::LEFT_CENTER, d.label, font.clone(), tc);
        let v = store().read().unwrap().vals[i].clone();
        let vx = r.min.x + col;
        let vr = Rect::from_min_max(Pos2::new(vx, inner.min.y), inner.max);
        let vresp = ui.interact(vr, egui::Id::new(("studio_settings_value", i)), Sense::click());
        if self.reveal == Some(i) {
            // (the grid's scroll offset next frame: the row a third down)
            self.reveal = None;
            let in_content = r.min.y - ui.min_rect().min.y;
            self.scroll_to = Some((in_content - ui.clip_rect().height() / 3.0).max(0.0));
        }
        if ui.clip_rect().intersects(vr) {
            self.hits.push((Hit::Value(i), vr.intersect(ui.clip_rect())));
        }
        match (d.kind, &v) {
            (Kind::Bool, Val::Bool(b)) => {
                let br = Rect::from_center_size(Pos2::new(vx + 10.0, r.center().y), Vec2::splat(15.0));
                if *b {
                    p.rect_filled(br, 2.0, c::check_on());
                    rustudio_engine::ti::paint(&p, br.shrink(1.0), "check", c::check_mark());
                } else {
                    p.rect_filled(br, 2.0, c::check_off());
                }
                if vresp.clicked() {
                    set(d.class, d.prop, Val::Bool(!b));
                }
            }
            (Kind::Enum(_, items), Val::Enum(e)) => {
                p.text(Pos2::new(vx + 3.0, r.center().y), egui::Align2::LEFT_CENTER, shown(d, &v), font.clone(), tc);
                let id = egui::Id::new(("studio_settings_enum", i));
                if vresp.clicked() {
                    egui::Popup::open_id(ui.ctx(), id);
                }
                let width = vr.width().clamp(140.0, 320.0);
                let mut picked = None;
                egui::Popup::new(id, ui.ctx().clone(), egui::PopupAnchor::Position(vr.left_bottom()), ui.layer_id())
                    .kind(egui::PopupKind::Menu)
                    .open_memory(None)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClick)
                    .width(width)
                    .frame(egui::Frame::popup(ui.style()).inner_margin(egui::Margin::same(2)).corner_radius(0))
                    .show(|ui| {
                        ui.set_width(width - 4.0);
                        ui.spacing_mut().item_spacing = Vec2::ZERO;
                        egui::ScrollArea::vertical().max_height(19.0 * 12.0).auto_shrink([false, true]).show(ui, |ui| {
                            for (_, n, s) in items.iter() {
                                let (ir, iresp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 19.0), Sense::click());
                                if *n == *e || iresp.hovered() {
                                    ui.painter().rect_filled(ir, 0.0, if *n == *e { c::list_sel() } else { c::list_hover() });
                                }
                                ui.painter().text(Pos2::new(ir.min.x + 6.0, ir.center().y), egui::Align2::LEFT_CENTER, *s, FontId::proportional(FONT), c::text());
                                if iresp.clicked() {
                                    picked = Some(*n);
                                }
                            }
                        });
                    });
                if let Some(n) = picked {
                    set(d.class, d.prop, Val::Enum(n));
                }
            }
            (Kind::ReadOnly, _) => {
                p.text(Pos2::new(vx + 3.0, r.center().y), egui::Align2::LEFT_CENTER, shown(d, &v), font.clone(), c::text_dim());
            }
            _ => {
                // Typed values: the text, or a line edit while editing.
                let mut tx = vx + 3.0;
                if let Val::Color(cv) = &v {
                    let sw = Rect::from_center_size(Pos2::new(vx + 8.0, r.center().y), Vec2::splat(10.0));
                    p.rect_filled(sw, 0.0, color32(*cv));
                    tx = vx + 19.0;
                }
                let editing = self.editing.as_ref().is_some_and(|(e, _)| *e == i);
                if editing {
                    let er = Rect::from_min_max(Pos2::new(tx - 2.0, inner.min.y + 1.0), Pos2::new(inner.max.x - 2.0, inner.max.y - 1.0));
                    let mut text = self.editing.as_ref().map(|(_, t)| t.clone()).unwrap_or_default();
                    let id = egui::Id::new(("studio_settings_edit", i));
                    let te = ui.put(
                        er,
                        egui::TextEdit::singleline(&mut text).id(id).font(font.clone()).margin(egui::Margin::symmetric(2, 1)),
                    );
                    if !te.has_focus() && !te.lost_focus() {
                        te.request_focus();
                    }
                    let enter = ui.input(|inp| inp.key_pressed(egui::Key::Enter));
                    let esc = ui.input(|inp| inp.key_pressed(egui::Key::Escape));
                    if esc {
                        self.editing = None;
                    } else if te.lost_focus() || enter {
                        if let Some(nv) = parse(d, &text) {
                            set(d.class, d.prop, nv);
                        }
                        self.editing = None;
                    } else {
                        self.editing = Some((i, text));
                    }
                } else {
                    p.text(Pos2::new(tx, r.center().y), egui::Align2::LEFT_CENTER, shown(d, &v), font.clone(), tc);
                    if vresp.clicked() {
                        let start = match &v {
                            Val::Num(_) | Val::Color(_) | Val::Font(..) => shown(d, &v),
                            Val::Str(s) => s.clone(),
                            _ => String::new(),
                        };
                        self.editing = Some((i, start));
                    }
                }
            }
        }
    }
}

// ------------------------------------------------------------------ the rustudio page

const DESC_FONT: f32 = 11.0;

impl Dialog {
    /// rustudio's own options (crates/rustudio-core/src/rustudio_settings.rs): the grid's look,
    /// each row followed by its description; a row an environment variable
    /// overrides shows that and can't be changed.
    fn rustudio_grid(&mut self, ui: &mut egui::Ui) {
        use rustudio_core::rustudio_settings::{self as rs, OptKind, Shown, OPTS};
        let rows: Vec<usize> = (0..OPTS.len()).filter(|&i| self.matches_opt(&OPTS[i])).collect();
        let w = ui.available_width();
        let font = FontId::proportional(FONT);
        let label_w = rows
            .iter()
            .map(|&i| ui.fonts_mut(|f| f.layout_no_wrap(OPTS[i].label.to_string(), font.clone(), c::text()).size().x))
            .fold(0.0f32, f32::max);
        let col = 22.0 + label_w + 8.0;
        ui.spacing_mut().item_spacing = Vec2::ZERO;
        let mut cat = "";
        for &i in &rows {
            let o = &OPTS[i];
            if o.cat != cat {
                cat = o.cat;
                let (r, resp) = ui.allocate_exact_size(Vec2::new(w, ROW_H), Sense::click());
                let open = !self.collapsed.contains(&(self.page, cat));
                paint_category(ui, r, cat, open);
                if resp.clicked() {
                    if open {
                        self.collapsed.insert((self.page, cat));
                    } else {
                        self.collapsed.remove(&(self.page, cat));
                    }
                }
            }
            if o.key == "resolution" && !self.collapsed.contains(&(self.page, o.cat)) {
                // Each row lists its Low, Medium, and High values. Frame pacing is independent.
                let qualities = [
                    ("resolution", ["50", "75", "100"]),
                    ("detail", ["low", "medium", "high"]),
                    ("ssao", ["off", "on", "on"]),
                    ("shadows", ["reduced", "reduced", "full"]),
                    ("grass", ["reduced", "reduced", "full"]),
                    ("bloom", ["off", "on", "on"]),
                    ("idle", ["pause", "animate", "animate"]),
                ];
                let labels = ["Low", "Medium", "High"];
                let selected = (rs::performance_value("quality") == "manual").then(|| (0..labels.len()).find(|&level| qualities.iter().all(|(key, values)| {
                    let OptKind::Choice(items) = rs::opt(key).kind else { return false };
                    items[rs::performance_choice(key)].0 == values[level]
                }))).flatten();
                ui.horizontal(|ui| {
                    ui.label("Quality preset");
                    egui::ComboBox::from_id_salt("performance_quality_preset")
                        .selected_text(selected.map_or("Custom", |level| labels[level]))
                        .show_ui(ui, |ui| {
                            for (level, label) in labels.iter().enumerate() {
                                if ui.selectable_label(selected == Some(level), *label).clicked() {
                                    rs::set_choice("quality", "manual", "manual");
                                    for (key, values) in qualities {
                                        let option = rs::opt(key);
                                        if rs::overridden_by(option).is_some() { continue; }
                                        if let OptKind::Choice(items) = option.kind {
                                            rs::set_choice(key, values[level], items[0].0);
                                        }
                                    }
                                }
                            }
                        });
                });
            }
            if self.collapsed.contains(&(self.page, o.cat)) {
                continue;
            }
            let env = rs::overridden_by(o);
            let inactive = rs::inactive(o);
            let locked = env.is_some();
            let disabled = locked || inactive.is_some();
            let mut note = o.desc.to_string();
            if let Some(e) = env {
                note = format!("Set by {e} (the environment wins over this setting). {note}");
            } else if let Some(reason) = inactive {
                note = format!("{reason} {note}");
            }
            let galley = ui.fonts_mut(|f| {
                f.layout(note, FontId::proportional(DESC_FONT), c::text_dim(), (w - 22.0 - 8.0).max(80.0))
            });
            let h = ROW_H + galley.size().y + 5.0;
            let (r, resp) = ui.allocate_exact_size(Vec2::new(w, h), Sense::hover());
            let inner = Rect::from_min_max(r.min, Pos2::new(r.max.x, r.max.y - 1.0));
            let p = ui.painter().clone();
            p.rect_filled(inner, 0.0, if resp.hovered() { c::row_hover() } else { c::row() });
            let top = Rect::from_min_size(r.min, Vec2::new(w, ROW_H));
            p.vline(r.min.x + col - 4.0, top.y_range(), egui::Stroke::new(1.0, c::bg()));
            let dim = disabled;
            let tc = if dim { c::text_dim() } else { c::text() };
            let label = p.text(Pos2::new(r.min.x + 22.0, top.center().y), egui::Align2::LEFT_CENTER, o.label, font.clone(), tc);
            if rs::restart_pending(o) {
                p.text(
                    Pos2::new(label.max.x + 8.0, top.center().y),
                    egui::Align2::LEFT_CENTER,
                    "Restart",
                    font.clone(),
                    egui::Color32::from_rgb(245, 166, 35),
                );
            }
            p.galley(Pos2::new(r.min.x + 22.0, top.max.y + 1.0), galley, c::text_dim());
            let vx = r.min.x + col;
            let vr = Rect::from_min_max(Pos2::new(vx, top.min.y), Pos2::new(top.max.x, top.max.y - 1.0));
            let vresp = ui.interact(
                vr,
                egui::Id::new(("rustudio_option_value", i)),
                if disabled || matches!(o.kind, OptKind::Float { .. }) { Sense::hover() } else { Sense::click() },
            );
            if ui.clip_rect().intersects(vr) {
                self.hits.push((Hit::Opt(i), vr.intersect(ui.clip_rect())));
            }
            match (o.kind, rs::shown(o)) {
                (OptKind::Bool, Shown::Bool(b)) => {
                    let effective_b = if o.key == "debug_logging" {
                        crate::debug_report::is_debug_logging_enabled()
                    } else {
                        b
                    };
                    let br = Rect::from_center_size(Pos2::new(vx + 10.0, top.center().y), Vec2::splat(15.0));
                    let on = if dim { c::text_dim() } else { c::check_on() };
                    if effective_b {
                        p.rect_filled(br, 2.0, on);
                        rustudio_engine::ti::paint(&p, br.shrink(1.0), "check", c::check_mark());
                    } else {
                        p.rect_filled(br, 2.0, c::check_off());
                    }
                    if vresp.clicked() {
                        if o.key == "debug_logging" {
                            #[cfg(target_arch = "wasm32")]
                            let tag = self.web_debug_tag.as_deref();
                            #[cfg(not(target_arch = "wasm32"))]
                            let tag: Option<&str> = None;
                            crate::debug_report::set_debug_logging_enabled(!effective_b, tag);
                        } else {
                            rs::set_bool(o.key, !b);
                        }
                    }
                }
                (OptKind::Float { default, min, max, slider_min, slider_max, log }, Shown::Float(current)) => {
                    let mut val = current;
                    let is_default = (val - default).abs() <= 1e-4;
                    let mut reset = false;
                    let mut child = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(vr.shrink2(Vec2::new(4.0, 1.0)))
                            .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    );
                    child.spacing_mut().item_spacing.x = 6.0;
                    let reset_w = if !is_default && !disabled { 42.0 } else { 0.0 };
                    let slider_w = (child.available_width() - 64.0 - reset_w).clamp(60.0, 180.0);
                    child.spacing_mut().slider_width = slider_w;
                    let slider = egui::Slider::new(&mut val, slider_min..=slider_max)
                        .logarithmic(log)
                        .clamping(egui::SliderClamping::Never)
                        .custom_formatter(|n, _| rs::format_float(n as f32))
                        .custom_parser(|s| rs::parse_float(s, min, max).map(f64::from));
                    let resp = child.add_enabled(!disabled, slider);
                    if resp.changed() {
                        rs::set_float(o.key, val, default, min, max);
                    }
                    if !is_default && !disabled
                        && child
                            .add(egui::Button::new(egui::RichText::new("Reset").size(11.0).color(c::text_dim())).frame(false))
                            .clicked()
                    {
                        reset = true;
                    }
                    if reset {
                        rs::set_float(o.key, default, default, min, max);
                    }
                }
                // Editor frame limit: type any number, or pick a preset from ▾.
                (OptKind::Choice(items), Shown::Choice(_)) if o.key == "fps" => {
                    let ei = DEFS.len() + i;
                    let fmt = |f: f32| if f.fract() == 0.0 { format!("{}", f as u32) } else { format!("{f}") };
                    let current = rs::fps_limit();
                    let arrow = Rect::from_min_max(Pos2::new(top.max.x - 20.0, top.min.y + 1.0), Pos2::new(top.max.x - 2.0, top.max.y - 2.0));
                    let id = egui::Id::new(("rustudio_option_choice", i));
                    let editing = self.editing.as_ref().is_some_and(|(e, _)| *e == ei);
                    if editing && !disabled {
                        let er = Rect::from_min_max(Pos2::new(vx + 1.0, top.min.y + 1.0), Pos2::new(arrow.min.x - 2.0, top.max.y - 2.0));
                        let mut text = self.editing.as_ref().map(|(_, t)| t.clone()).unwrap_or_default();
                        let te = ui.put(
                            er,
                            egui::TextEdit::singleline(&mut text)
                                .id(egui::Id::new(("rustudio_option_edit", i)))
                                .hint_text("FPS (empty: Unlimited)")
                                .font(font.clone())
                                .margin(egui::Margin::symmetric(2, 1)),
                        );
                        if !te.has_focus() && !te.lost_focus() {
                            te.request_focus();
                        }
                        let enter = ui.input(|inp| inp.key_pressed(egui::Key::Enter));
                        let esc = ui.input(|inp| inp.key_pressed(egui::Key::Escape));
                        if esc {
                            self.editing = None;
                        } else if te.lost_focus() || enter {
                            let t = text.trim();
                            if t.is_empty() || t.eq_ignore_ascii_case("unlimited") {
                                rs::set_choice(o.key, "unlimited", items[0].0);
                            } else if let Some(f) = rs::parse_fps(t) {
                                rs::set_choice(o.key, &fmt(f), items[0].0);
                            }
                            self.editing = None;
                        } else {
                            self.editing = Some((ei, text));
                        }
                    } else {
                        let label = current.map_or_else(|| "Unlimited".to_string(), |f| format!("{} FPS", fmt(f)));
                        p.text(Pos2::new(vx + 3.0, top.center().y), egui::Align2::LEFT_CENTER, label, font.clone(), tc);
                        let on_arrow = ui.input(|inp| inp.pointer.interact_pos()).is_some_and(|q| arrow.contains(q));
                        if vresp.clicked() && !on_arrow && !disabled {
                            self.editing = Some((ei, current.map(fmt).unwrap_or_default()));
                        }
                        if vresp.clicked() && on_arrow && !disabled {
                            egui::Popup::open_id(ui.ctx(), id);
                        }
                    }
                    rustudio_engine::ti::paint(&p, arrow.shrink(3.0), "caret-down-filled", if disabled { c::text_dim() } else { tc });
                    let width = vr.width().clamp(140.0, 320.0);
                    let mut picked = None;
                    egui::Popup::new(id, ui.ctx().clone(), egui::PopupAnchor::Position(vr.left_bottom()), ui.layer_id())
                        .kind(egui::PopupKind::Menu)
                        .open_memory(None)
                        .close_behavior(egui::PopupCloseBehavior::CloseOnClick)
                        .width(width)
                        .frame(egui::Frame::popup(ui.style()).inner_margin(egui::Margin::same(2)).corner_radius(0))
                        .show(|ui| {
                            ui.set_width(width - 4.0);
                            ui.spacing_mut().item_spacing = Vec2::ZERO;
                            for (n, (v, s)) in items.iter().enumerate() {
                                let sel = rs::parse_fps(v) == current;
                                let (ir, iresp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 19.0), Sense::click());
                                if sel || iresp.hovered() {
                                    ui.painter().rect_filled(ir, 0.0, if sel { c::list_sel() } else { c::list_hover() });
                                }
                                ui.painter().text(Pos2::new(ir.min.x + 6.0, ir.center().y), egui::Align2::LEFT_CENTER, *s, FontId::proportional(FONT), c::text());
                                if iresp.clicked() {
                                    picked = Some(n);
                                }
                            }
                        });
                    if let Some(n) = picked {
                        rs::set_choice(o.key, items[n].0, items[0].0);
                        self.editing = None;
                    }
                }
                (OptKind::Choice(items), Shown::Choice(sel)) => {
                    let text = items.get(sel).map(|x| x.1).unwrap_or("");
                    p.text(Pos2::new(vx + 3.0, top.center().y), egui::Align2::LEFT_CENTER, text, font.clone(), tc);
                    let id = egui::Id::new(("rustudio_option_choice", i));
                    if vresp.clicked() {
                        egui::Popup::open_id(ui.ctx(), id);
                    }
                    let width = vr.width().clamp(140.0, 320.0);
                    let mut picked = None;
                    egui::Popup::new(id, ui.ctx().clone(), egui::PopupAnchor::Position(vr.left_bottom()), ui.layer_id())
                        .kind(egui::PopupKind::Menu)
                        .open_memory(None)
                        .close_behavior(egui::PopupCloseBehavior::CloseOnClick)
                        .width(width)
                        .frame(egui::Frame::popup(ui.style()).inner_margin(egui::Margin::same(2)).corner_radius(0))
                        .show(|ui| {
                            ui.set_width(width - 4.0);
                            ui.spacing_mut().item_spacing = Vec2::ZERO;
                            for (n, (_, s)) in items.iter().enumerate() {
                                let (ir, iresp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 19.0), Sense::click());
                                if n == sel || iresp.hovered() {
                                    ui.painter().rect_filled(ir, 0.0, if n == sel { c::list_sel() } else { c::list_hover() });
                                }
                                ui.painter().text(Pos2::new(ir.min.x + 6.0, ir.center().y), egui::Align2::LEFT_CENTER, *s, FontId::proportional(FONT), c::text());
                                if iresp.clicked() {
                                    picked = Some(n);
                                }
                            }
                        });
                    if let Some(n) = picked {
                        rs::set_choice(o.key, items[n].0, items[0].0);
                    }
                }
                (OptKind::UiTheme, Shown::Text(current_id)) => {
                    let choices = crate::addons::ui_theme_choices();
                    let label = choices
                        .iter()
                        .find(|(id, _, _)| *id == current_id)
                        .map(|(_, name, app)| format!("{name} ({})", app.label()))
                        .unwrap_or_else(|| current_id.clone());
                    p.text(Pos2::new(vx + 3.0, top.center().y), egui::Align2::LEFT_CENTER, label, font.clone(), tc);
                    let arrow = Rect::from_min_max(
                        Pos2::new(top.max.x - 20.0, top.min.y + 1.0),
                        Pos2::new(top.max.x - 2.0, top.max.y - 2.0),
                    );
                    rustudio_engine::ti::paint(
                        &p,
                        arrow.shrink(3.0),
                        "caret-down-filled",
                        if disabled { c::text_dim() } else { tc },
                    );
                    let id = egui::Id::new(("rustudio_option_ui_theme", i));
                    if vresp.clicked() && !disabled {
                        egui::Popup::open_id(ui.ctx(), id);
                    }
                    let width = vr.width().clamp(160.0, 320.0);
                    let mut picked: Option<String> = None;
                    egui::Popup::new(id, ui.ctx().clone(), egui::PopupAnchor::Position(vr.left_bottom()), ui.layer_id())
                        .kind(egui::PopupKind::Menu)
                        .open_memory(None)
                        .close_behavior(egui::PopupCloseBehavior::CloseOnClick)
                        .width(width)
                        .frame(egui::Frame::popup(ui.style()).inner_margin(egui::Margin::same(2)).corner_radius(0))
                        .show(|ui| {
                            ui.set_width(width - 4.0);
                            ui.spacing_mut().item_spacing = Vec2::ZERO;
                            for (tid, name, app) in &choices {
                                let sel = *tid == current_id;
                                let (ir, iresp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 19.0), Sense::click());
                                if sel || iresp.hovered() {
                                    ui.painter().rect_filled(ir, 0.0, if sel { c::list_sel() } else { c::list_hover() });
                                }
                                let item_label = format!("{name} ({})", app.label());
                                ui.painter().text(
                                    Pos2::new(ir.min.x + 6.0, ir.center().y),
                                    egui::Align2::LEFT_CENTER,
                                    item_label,
                                    FontId::proportional(FONT),
                                    c::text(),
                                );
                                if iresp.clicked() {
                                    picked = Some(tid.clone());
                                }
                            }
                        });
                    if let Some(tid) = picked {
                        crate::addons::select_ui_theme(&tid);
                        ui.ctx().request_repaint();
                    }
                }
                (
                    OptKind::ScriptTheme
                    | OptKind::IconPack
                    | OptKind::FontPack
                    | OptKind::KeymapPreset,
                    Shown::Text(current_id),
                ) => {
                    let choices: Vec<(String, String)> = match o.kind {
                        OptKind::ScriptTheme => crate::addons::script_theme_choices(),
                        OptKind::IconPack => crate::addons::icon_pack_choices(),
                        OptKind::FontPack => crate::addons::font_pack_choices(),
                        OptKind::KeymapPreset => crate::addons::keymap_choices(),
                        _ => Vec::new(),
                    };
                    let label = choices
                        .iter()
                        .find(|(id, _)| *id == current_id)
                        .map(|(_, name)| name.clone())
                        .unwrap_or_else(|| current_id.clone());
                    p.text(Pos2::new(vx + 3.0, top.center().y), egui::Align2::LEFT_CENTER, label, font.clone(), tc);
                    let arrow = Rect::from_min_max(
                        Pos2::new(top.max.x - 20.0, top.min.y + 1.0),
                        Pos2::new(top.max.x - 2.0, top.max.y - 2.0),
                    );
                    rustudio_engine::ti::paint(
                        &p,
                        arrow.shrink(3.0),
                        "caret-down-filled",
                        if disabled { c::text_dim() } else { tc },
                    );
                    let id = egui::Id::new(("rustudio_option_addon_choice", i));
                    if vresp.clicked() && !disabled {
                        egui::Popup::open_id(ui.ctx(), id);
                    }
                    let width = vr.width().clamp(160.0, 320.0);
                    let mut picked: Option<String> = None;
                    egui::Popup::new(id, ui.ctx().clone(), egui::PopupAnchor::Position(vr.left_bottom()), ui.layer_id())
                        .kind(egui::PopupKind::Menu)
                        .open_memory(None)
                        .close_behavior(egui::PopupCloseBehavior::CloseOnClick)
                        .width(width)
                        .frame(egui::Frame::popup(ui.style()).inner_margin(egui::Margin::same(2)).corner_radius(0))
                        .show(|ui| {
                            ui.set_width(width - 4.0);
                            ui.spacing_mut().item_spacing = Vec2::ZERO;
                            for (cid, name) in &choices {
                                let sel = *cid == current_id;
                                let (ir, iresp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 19.0), Sense::click());
                                if sel || iresp.hovered() {
                                    ui.painter().rect_filled(ir, 0.0, if sel { c::list_sel() } else { c::list_hover() });
                                }
                                ui.painter().text(
                                    Pos2::new(ir.min.x + 6.0, ir.center().y),
                                    egui::Align2::LEFT_CENTER,
                                    name,
                                    FontId::proportional(FONT),
                                    c::text(),
                                );
                                if iresp.clicked() {
                                    picked = Some(cid.clone());
                                }
                            }
                        });
                    if let Some(cid) = picked {
                        match o.kind {
                            OptKind::ScriptTheme => { crate::addons::select_script_theme(&cid); }
                            OptKind::IconPack => { crate::addons::select_icon_pack(&cid); }
                            OptKind::FontPack => { crate::addons::select_font_pack(&cid); }
                            OptKind::KeymapPreset => { crate::addons::select_keymap(&cid); }
                            _ => {}
                        }
                        ui.ctx().request_repaint();
                    }
                }
                (OptKind::Path, Shown::Path(path)) => {
                    // Index past DEFS so it never shares Studio's rows' edit state.
                    let ei = DEFS.len() + i;
                    let editing = self.editing.as_ref().is_some_and(|(e, _)| *e == ei);
                    if editing && !disabled {
                        let er = Rect::from_min_max(Pos2::new(vx + 1.0, top.min.y + 1.0), Pos2::new(top.max.x - 2.0, top.max.y - 2.0));
                        let mut text = self.editing.as_ref().map(|(_, t)| t.clone()).unwrap_or_default();
                        let te = ui.put(
                            er,
                            egui::TextEdit::singleline(&mut text)
                                .id(egui::Id::new(("rustudio_option_edit", i)))
                                .font(font.clone())
                                .margin(egui::Margin::symmetric(2, 1)),
                        );
                        if !te.has_focus() && !te.lost_focus() {
                            te.request_focus();
                        }
                        let enter = ui.input(|inp| inp.key_pressed(egui::Key::Enter));
                        let esc = ui.input(|inp| inp.key_pressed(egui::Key::Escape));
                        if esc {
                            self.editing = None;
                        } else if te.lost_focus() || enter {
                            rs::set_path(o.key, &text);
                            self.editing = None;
                        } else {
                            self.editing = Some((ei, text));
                        }
                    } else {
                        let (t, col) = if path.is_empty() { ("(off)".to_string(), c::text_dim()) } else { (path.clone(), tc) };
                        p.text(Pos2::new(vx + 3.0, top.center().y), egui::Align2::LEFT_CENTER, t, font.clone(), col);
                        if vresp.clicked() {
                            self.editing = Some((ei, path));
                        }
                    }
                }
                _ => {}
            }
            if o.key == "addon_ui_theme" {
                self.addons_extras(ui, w);
            }
            if o.key == "debug_logging" {
                self.debug_logging_extras(ui, w);
            }
        }
    }

    fn addons_extras(&mut self, ui: &mut egui::Ui, w: f32) {
        let frame = egui::Frame::new()
            .fill(c::row())
            .corner_radius(0)
            .inner_margin(egui::Margin { left: 22, right: 10, top: 6, bottom: 8 });
        frame.show(ui, |ui| {
            ui.set_width((w - 32.0).max(160.0));
            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
            ui.horizontal(|ui| {
                if ui.small_button("Manage Addons…").clicked() {
                    self.open_manage_addons_requested = true;
                }
                ui.label(
                    egui::RichText::new("Browse built-in and installed theme addons, reload, or inspect diagnostics")
                        .size(DESC_FONT)
                        .color(c::text_dim()),
                );
            });
        });
    }

    fn debug_logging_extras(&mut self, ui: &mut egui::Ui, w: f32) {
        let frame = egui::Frame::new()
            .fill(c::row())
            .corner_radius(0)
            .inner_margin(egui::Margin { left: 22, right: 10, top: 6, bottom: 8 });
        #[cfg(target_arch = "wasm32")]
        {
            if let Some((_, at)) = &self.web_debug_feedback {
                if at.elapsed().as_secs_f32() > 3.5 {
                    self.web_debug_feedback = None;
                }
            }
            let enabled = crate::debug_report::web_is_enabled();
            let tag = self
                .web_debug_tag
                .get_or_insert_with(crate::debug_report::web_get_tag);
            let mut tag_buf = tag.clone();
            let mut copy_id: Option<String> = None;
            let mut copy_logs = false;
            let mut flush_now = false;
            let mut tag_changed = false;
            let mut open_modal = false;

            frame.show(ui, |ui| {
                ui.set_width((w - 32.0).max(160.0));
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 5.0);
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Tag / Username:").size(FONT).color(c::text()));
                    let te = ui.add(
                        egui::TextEdit::singleline(&mut tag_buf)
                            .desired_width(150.0)
                            .font(FontId::proportional(FONT))
                            .hint_text("optional (e.g. discord)"),
                    );
                    if te.changed() {
                        let clean = rustudio_core::log::sanitize_tag(&tag_buf);
                        tag_buf = clean;
                        tag_changed = true;
                    }
                });
                let sid = crate::debug_report::web_get_sid();
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Session ID:").size(FONT).color(c::text()));
                    if enabled && !sid.is_empty() {
                        ui.label(
                            egui::RichText::new(&sid)
                                .monospace()
                                .size(FONT)
                                .color(Color32::from_rgb(110, 190, 255)),
                        );
                        if ui.small_button("Copy ID").clicked() {
                            copy_id = Some(sid.clone());
                        }
                    } else {
                        ui.label(
                            egui::RichText::new("(enable Debug logging above)")
                                .size(DESC_FONT)
                                .color(c::text_dim()),
                        );
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    if ui.small_button("Copy Debug Logs").clicked() {
                        copy_logs = true;
                    }
                    if ui
                        .add_enabled(enabled, egui::Button::new("Send Snapshot / Flush").small())
                        .clicked()
                    {
                        flush_now = true;
                    }
                    if ui.small_button("Open Debug Report…").clicked() {
                        open_modal = true;
                    }
                });
                if let Some((msg, _)) = &self.web_debug_feedback {
                    ui.label(
                        egui::RichText::new(msg)
                            .size(DESC_FONT)
                            .color(Color32::from_rgb(130, 220, 155)),
                    );
                }
            });

            if tag_changed {
                self.web_debug_tag = Some(tag_buf.clone());
                crate::debug_report::web_set_config(enabled, &tag_buf);
            }
            if let Some(id) = copy_id {
                ui.ctx().copy_text(id.clone());
                crate::android_bridge::clipboard_set(&id);
                self.web_debug_feedback = Some((format!("Copied ID: {id}"), Instant::now()));
            }
            if copy_logs {
                let ok = crate::debug_report::web_copy_logs();
                self.web_debug_feedback = Some((
                    if ok { "Copied debug logs" } else { "No logs copied" }.to_string(),
                    Instant::now(),
                ));
            }
            if flush_now {
                let ok = crate::debug_report::web_flush_now();
                self.web_debug_feedback = Some((
                    if ok { "Snapshot flushed" } else { "Could not flush snapshot" }.to_string(),
                    Instant::now(),
                ));
            }
            if open_modal {
                self.open_debug_report_requested = true;
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            frame.show(ui, |ui| {
                ui.set_width((w - 32.0).max(160.0));
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                ui.horizontal(|ui| {
                    if ui.small_button("Send Debug Report…").clicked() {
                        self.open_debug_report_requested = true;
                    }
                    ui.label(
                        egui::RichText::new("Preview, copy, save, or send a scrubbed report")
                            .size(DESC_FONT)
                            .color(c::text_dim()),
                    );
                });
            });
        }
    }
}

/// A grid category header: the caret and the spaced bold name.
fn paint_category(ui: &egui::Ui, r: Rect, cat: &str, open: bool) {
    let p = ui.painter();
    let tri = Rect::from_center_size(Pos2::new(r.min.x + 9.0, r.center().y), Vec2::splat(12.0));
    rustudio_engine::ti::paint(p, tri, if open { "caret-down-filled" } else { "caret-right-filled" }, c::text());
    let mut job = egui::text::LayoutJob::default();
    job.append(
        cat,
        0.0,
        egui::TextFormat {
            font_id: FontId::new(FONT, egui::FontFamily::Name("bold".into())),
            color: c::text(),
            extra_letter_spacing: 1.5,
            ..Default::default()
        },
    );
    let g = ui.fonts_mut(|f| f.layout_job(job));
    p.galley(Pos2::new(r.min.x + 22.0, r.center().y - g.size().y / 2.0), g, c::text());
}

// ------------------------------------------------------------------ Luau (settings())

/// Reads settings().<item>.<member> for a row in the store: None for
/// members the dialog doesn't have (the generic path answers those).
pub fn lua_get(lua: &mlua::Lua, class: &str, key: &str) -> mlua::Result<Option<mlua::Value>> {
    use mlua::Value;
    let Some(i) = index(class, key) else { return Ok(None) };
    let d = &DEFS[i];
    let v = store().read().unwrap().vals[i].clone();
    let rt_err = |m: String| mlua::Error::RuntimeError(m);
    Ok(Some(match (d.kind, v) {
        (Kind::ReadOnly, _) => match key {
            "RobloxVersion" => Value::String(lua.create_string(version())?),
            k => Value::Integer(live(k).unwrap_or(0)),
        },
        // Qt types have no Luau form (Studio: "Unable to get property Font, type QFont").
        (Kind::Font, _) => return Err(rt_err(format!("Unable to get property {key}, type QFont"))),
        (Kind::Dir, _) => return Err(rt_err(format!("Unable to get property {key}, type QDir"))),
        (Kind::Bool, Val::Bool(b)) => Value::Boolean(b),
        (Kind::Int, Val::Num(n)) => Value::Integer(n.round() as i64),
        (Kind::Float, Val::Num(n)) => Value::Number(n),
        // Theme is a StudioTheme object and DisplayLanguage a string in
        // Studio; rustudio has neither object, so they're left unanswered.
        (Kind::Enum(en, _), Val::Enum(_)) if en == "StudioTheme" || en == "Language" => return Ok(None),
        (Kind::Enum(en, _), Val::Enum(e)) => match rustudio_engine::ltypes::LEnumItem::from_value(en, e) {
            Some(item) => rustudio_engine::ltypes::enum_value(lua, item)?,
            None => return Ok(None),
        },
        (Kind::Color, Val::Color(c)) => Value::UserData(lua.create_userdata(rustudio_engine::ltypes::LColor3(c))?),
        (Kind::Str, Val::Str(s)) => Value::String(lua.create_string(s)?),
        _ => return Ok(None),
    }))
}

/// settings().<item>.<member> = value: Ok(Some(changed)) when the store took
/// it (changed: the stored value differs), None for a member without a row.
pub fn lua_set(class: &str, key: &str, value: &mlua::Value) -> mlua::Result<Option<bool>> {
    use mlua::Value;
    let Some(i) = index(class, key) else { return Ok(None) };
    let d = &DEFS[i];
    let bad = |want: &str| {
        mlua::Error::RuntimeError(format!("Unable to assign property {key}. {want} expected, got {}", value.type_name()))
    };
    let num = |v: &Value| -> Option<f64> {
        match v {
            Value::Integer(n) => Some(*n as f64),
            Value::Number(n) => Some(*n),
            // Studio converts a string; one that isn't a number reads as 0.
            Value::String(s) => Some(s.to_str().ok()?.trim().parse::<f64>().unwrap_or(0.0)),
            _ => None,
        }
    };
    let nv = match d.kind {
        Kind::ReadOnly => {
            return Err(mlua::Error::RuntimeError(format!("Unable to assign property {key}. Property is read only")));
        }
        Kind::Font | Kind::Dir => return Ok(None),
        // Studio takes any value for a bool setting (truthiness) and reads
        // anything that isn't a number or a numeric string as 0 for a number
        // one (api-walk: write-table ok's bool rule).
        Kind::Bool => Val::Bool(!matches!(value, Value::Nil | Value::Boolean(false))),
        Kind::Int => Val::Num(num(value).unwrap_or(0.0).trunc()),
        Kind::Float => Val::Num(num(value).unwrap_or(0.0)),
        Kind::Str => match value {
            Value::String(s) => Val::Str(s.to_str()?.to_string()),
            Value::Integer(_) | Value::Number(_) => Val::Str(num(value).map(|n| n.to_string()).unwrap_or_default()),
            _ => return Err(bad("string")),
        },
        Kind::Enum(en, items) => {
            if en == "StudioTheme" || en == "Language" {
                return Ok(None);
            }
            let e = enum_from_lua(value, en, items).ok_or_else(|| match value {
                Value::UserData(_) | Value::Integer(_) | Value::Number(_) | Value::String(_) => bad(&format!("Enum.{en}")),
                _ => bad("EnumItem, number, or string"),
            })?;
            if !items.iter().any(|x| x.1 == e) {
                return Err(bad(&format!("Enum.{en}")));
            }
            Val::Enum(e)
        }
        Kind::Color => match value {
            Value::UserData(u) if u.borrow::<rustudio_engine::ltypes::LColor3>().is_ok() => Val::Color(u.borrow::<rustudio_engine::ltypes::LColor3>()?.0),
            _ => return Err(bad("Color3")),
        },
    };
    let changed = set(class, key, nv);
    Ok(Some(changed))
}

/// The store as the engine sees it (crates/rustudio-engine/src/domains/settings_host.rs): the hook
/// `init` installs, for the settings() items the `services` domain answers
/// and the runtime's ScriptTimeoutLength. One for the process.
struct Host;

static HOST: Host = Host;

impl rustudio_engine::runtime::domains::settings_host::StudioSettingsHost for Host {
    fn lua_get(&self, lua: &mlua::Lua, class: &str, key: &str) -> mlua::Result<Option<mlua::Value>> {
        lua_get(lua, class, key)
    }

    fn lua_set(&self, class: &str, key: &str, value: &mlua::Value) -> mlua::Result<Option<bool>> {
        lua_set(class, key, value)
    }

    fn num(&self, class: &str, prop: &str, or: f64) -> f64 {
        num(class, prop, or)
    }
}

/// An EnumItem of `en`, its number, or an item's name.
fn enum_from_lua(v: &mlua::Value, en: &str, items: &[(&str, u32, &str)]) -> Option<u32> {
    match v {
        mlua::Value::UserData(u) => {
            let e = u.borrow::<rustudio_engine::ltypes::LEnumItem>().ok()?;
            (e.enum_type == en).then_some(e.value)
        }
        mlua::Value::Integer(n) => u32::try_from(*n).ok(),
        mlua::Value::Number(n) if n.fract() == 0.0 && *n >= 0.0 => Some(*n as u32),
        mlua::Value::String(s) => {
            let s = s.to_str().ok()?;
            items.iter().find(|x| x.0 == &*s).map(|x| x.1)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn has_effect_names_exist() {
        for (c, p) in super::HAS_EFFECT {
            assert!(super::index(c, p).is_some(), "{c}.{p}");
        }
    }

    use super::*;

    #[test]
    fn schema_is_consistent() {
        // One row per member; every page listed; the dialog's counts.
        let mut seen = std::collections::HashSet::new();
        for d in DEFS {
            assert!(seen.insert((d.class, d.prop)), "{}.{} twice", d.class, d.prop);
            assert!(PAGES.contains(&d.page), "{}", d.page);
            assert!(rustudio_engine::runtime::domains::settings_host::is_item_class(d.class), "{}", d.class);
        }
        let count = |p: &str| DEFS.iter().filter(|d| d.page == p).count();
        assert_eq!(count("Selection"), 25);
        assert_eq!(count("Diagnostics"), 8);
        assert_eq!(count("Network"), 13);
        assert_eq!(count("Rendering"), 11);
        // Studio's defaults as Vinegar answered them.
        assert_eq!(DEFS[index("Studio", "Camera Speed").unwrap()].default_val(), Val::Num(1.5));
        assert_eq!(shown(&DEFS[index("Studio", "Select Color").unwrap()], &DEFS[index("Studio", "Select Color").unwrap()].default_val()), "[25, 153, 255]");
        assert_eq!(shown(&DEFS[index("Studio", "Hover Over Color").unwrap()], &DEFS[index("Studio", "Hover Over Color").unwrap()].default_val()), "[178, 229, 255]");
        let d = &DEFS[index("Studio", "Output Font").unwrap()];
        assert_eq!(shown(d, &d.default_val()), "Fira Mono : 10pt, Normal");
        let d = &DEFS[index("RenderSettings", "EditQualityLevel").unwrap()];
        assert_eq!(shown(d, &d.default_val()), "Level 21");
        let d = &DEFS[index("PhysicsSettings", "PhysicsEnvironmentalThrottle").unwrap()];
        assert_eq!(shown(d, &d.default_val()), "Default Auto");
        let d = &DEFS[index("Studio", "Line Thickness").unwrap()];
        assert_eq!(shown(d, &d.default_val()), "0.04");
    }

    #[test]
    fn json_round_trip() {
        for d in DEFS {
            if matches!(d.kind, Kind::ReadOnly) {
                continue;
            }
            let v = d.default_val();
            assert_eq!(from_json(d, &to_json(d, &v)).as_ref(), Some(&v), "{}", d.label);
        }
    }

    #[test]
    fn explicit_allow_sleep_false_keeps_dynamic_body_awake() {
        use rustudio_core::doc::Document;
        use rustudio_physics::physics::Physics;

        // The overrides are process-global. Run each case in a fresh store.
        if let Ok(expected) = std::env::var("RUSTUDIO_TEST_EXPECT_AWAKE") {
            crate::studio_hooks::install();
            let mut doc = Document::new_place();
            let ws = doc.workspace().unwrap();
            doc.set_prop_live(ws, rbx_dom_weak::ustr("Gravity"), rbx_dom_weak::types::Variant::Float32(0.0));
            doc.dom.insert(ws, rbx_dom_weak::InstanceBuilder::new("Part")
                .with_property("Anchored", false)
                .with_property("CFrame", rbx_dom_weak::types::CFrame::new(
                    rbx_dom_weak::types::Vector3::new(0.0, 20.0, 0.0),
                    rbx_dom_weak::types::Matrix3::identity(),
                )));
            let mut physics = Physics::new(&mut doc);
            assert_eq!(physics.awake(), 1);
            for _ in 0..720 {
                physics.step(&mut doc, 1.0 / 240.0);
            }
            assert_eq!(physics.awake(), expected.parse::<usize>().unwrap());
            return;
        }

        let path = std::env::temp_dir().join(format!("rustudio-sleep-{}.json", std::process::id()));
        for (allow_sleep, awake) in [(false, "1"), (true, "0")] {
            std::fs::write(&path, format!(r#"{{"PhysicsSettings.AllowSleep":{allow_sleep}}}"#)).unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "studio_settings::tests::explicit_allow_sleep_false_keeps_dynamic_body_awake"])
                .env("RUSTUDIO_STUDIO_SETTINGS", &path)
                .env("RUSTUDIO_SOLVER", "rapier")
                .env("RUSTUDIO_TEST_EXPECT_AWAKE", awake)
                .output().unwrap();
            let _ = std::fs::remove_file(&path);
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        }
    }

    /// settings() as Studio has it (Vinegar 0.747, checks/studio-settings/
    /// inventory.md): Instances, PluginSecurity members readable from the
    /// command bar, RobloxScript ones refused, writes reaching the store and
    /// firing Changed, read-only and QFont members refused, game scripts
    /// kept out of settings() altogether.
    #[test]
    fn luau_settings_reads_and_writes_the_store() {
        use rustudio_engine::runtime::security::{with_main_identity, COMMAND, GAME};
        let rt = crate::studio_hooks::new_runtime().unwrap();
        let mut w = rustudio_engine::runtime::World::new(rustudio_core::doc::Document::new_place(), rustudio_engine::runtime::RunMode::Run);
        w.side = rustudio_engine::runtime::Side::Server;
        rt.enter(w);
        rt.bind_globals().unwrap();
        let run = |id: u8, code: &str| -> String {
            with_main_identity(&rt.lua, id, || rt.lua.load(code).set_name("=harness").eval::<String>())
                .unwrap_or_else(|e| format!("ERR {e}"))
        };
        let out = run(
            COMMAND,
            r#"local s = settings()
            local kids = {}
            for _, c in s:GetChildren() do table.insert(kids, c.ClassName .. "=" .. c.Name) end
            return table.concat({s.Name, s.ClassName, s.Studio.ClassName, s:GetService("PhysicsSettings").Name,
                table.concat(kids, ","), tostring(s.Studio["Camera Speed"]), tostring(s.Studio["Select Color"]),
                tostring(s.Rendering.EditQualityLevel), tostring(s.Physics.AllowSleep),
                select(2, pcall(function() return s.Studio["Camera Pan Speed"] end)),
                select(2, pcall(function() return s.Studio.Font end)),
                select(2, pcall(function() s.Diagnostics.InstanceCount = 3 end))}, " | ")"#,
        );
        let parts: Vec<&str> = out.split(" | ").collect();
        assert_eq!(parts.len(), 12, "{out}");
        assert_eq!(&parts[..4], ["Global Settings", "GlobalSettings", "Studio", "Physics"], "{out}");
        assert_eq!(
            parts[4],
            "GameSettings=Game Options,LuaSettings=Lua,DebugSettings=Diagnostics,PhysicsSettings=Physics,\
             Studio=Studio,NetworkSettings=Network,RenderSettings=Rendering,TaskScheduler=Task Scheduler"
        );
        assert_eq!(parts[5], "1.5", "{out}");
        assert!(parts[6].starts_with("0.1, 0.6"), "{out}");
        assert_eq!(parts[7], "Enum.QualityLevel.Level21", "{out}");
        assert_eq!(parts[8], "true", "{out}");
        assert!(parts[9].contains("lacking capability RobloxScript"), "{out}");
        assert!(parts[10].contains("Unable to get property Font, type QFont"), "{out}");
        assert!(parts[11].contains("read only"), "{out}");

        // Writes reach the store (rows nothing else in the tests reads) and
        // fire Changed; the store's value comes back.
        let out = run(
            COMMAND,
            r#"local st = settings().Studio
            SEEN = {}
            st.Changed:Connect(function(p) table.insert(SEEN, p) end)
            st["Tab Width"] = 2
            st["Show Whitespace"] = true
            st["Whitespace Color"] = Color3.fromRGB(255, 0, 0)
            st["Auto Indent Rule"] = Enum.AutoIndentRule.Relative
            local bad = select(2, pcall(function() st["Auto Indent Rule"] = Enum.QualityLevel.Level01 end))
            return table.concat({st["Tab Width"], tostring(st["Show Whitespace"]), tostring(st["Whitespace Color"]),
                tostring(st["Auto Indent Rule"]), tostring(bad)}, " | ")"#,
        );
        assert_eq!(get("Studio", "Tab Width"), Some(Val::Num(2.0)), "{out}");
        assert_eq!(get("Studio", "Show Whitespace"), Some(Val::Bool(true)), "{out}");
        assert_eq!(get("Studio", "Whitespace Color"), Some(Val::Color([1.0, 0.0, 0.0])), "{out}");
        assert_eq!(get("Studio", "Auto Indent Rule"), Some(Val::Enum(2)), "{out}");
        assert!(out.starts_with("2 | true | 1, 0, 0 | Enum.AutoIndentRule.Relative | "), "{out}");
        for _ in 0..3 {
            rt.step(1.0 / 60.0);
        }
        let seen = run(COMMAND, "return table.concat(SEEN, \",\")");
        assert_eq!(seen, "Tab Width,Show Whitespace,Whitespace Color,Auto Indent Rule");
        for (p, d) in [("Tab Width", Val::Num(4.0)), ("Show Whitespace", Val::Bool(false)), ("Auto Indent Rule", Val::Enum(1))] {
            set("Studio", p, d);
        }
        let i = index("Studio", "Whitespace Color").unwrap();
        set("Studio", "Whitespace Color", DEFS[i].default_val());

        // Game scripts can't reach settings() at all.
        let out = run(GAME, "return tostring(select(2, pcall(settings)))");
        assert!(out.contains("lacking capability Plugin"), "{out}");
    }

    #[test]
    fn parses_typed_values() {
        let d = &DEFS[index("Studio", "Select Color").unwrap()];
        assert_eq!(parse(d, "[255, 0, 51]"), Some(Val::Color([1.0, 0.0, 0.2])));
        assert_eq!(parse(d, "nope"), None);
        let d = &DEFS[index("Studio", "Font").unwrap()];
        assert_eq!(parse(d, "Fira Mono : 14pt, Normal"), Some(Val::Font("Fira Mono".into(), 14.0)));
        let d = &DEFS[index("Studio", "Tab Width").unwrap()];
        assert_eq!(parse(d, " 2 "), Some(Val::Num(2.0)));
    }

    #[test]
    fn search_finds_camera_sensitivity_options() {
        let mut dlg = Dialog::default();
        dlg.search = "sens".to_string();
        let hits: Vec<&str> = rustudio_core::rustudio_settings::OPTS
            .iter()
            .filter(|o| dlg.matches_opt(o))
            .map(|o| o.key)
            .collect();
        assert_eq!(hits, vec!["camera_sensitivity", "play_mouse_sensitivity"]);
    }
}
