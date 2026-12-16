//! The whole setup in one file, to carry to another PC: settings, widgets and their order, pinned apps and folders,
//! Start menu, floating widgets, profiles and the pictures they use. Never the secrets (sealed to this Windows user),
//! nor what a widget holds (tasks, clipboard, screen time).
//!
//! Loading translates it first: the folders of the PC that wrote it (user, desktop, OneDrive…) become this one's, an app
//! installed elsewhere is found by its name, what is not here is left out and reported. The result waits in
//! `setup-pending.json` and goes in at the next start, before anything reads the database: a running bar would write its
//! own state over it.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::db::{Db, data_dir};
use super::media;
use crate::win32::app_search;
use crate::win32::apps_enum;

const KIND: &str = "lucent-obsidian-setup";
const FORMAT: u32 = 1;
/// The kv keys that make the setup; one missing from a file is cleared here, so the bar ends up the same.
const KEYS: [&str; 13] = [
    "settings", "layout", "pinned_apps", "start_pins", "screen_settings", "pinned_widgets", "floating_pictures", "island_widget", "island_pos", "profiles", "launcher_apps", "edge_clock",
    crate::providers::spotify::PINS,
];
/// Same, by the start of the key: a screen's own widgets, a pinned folder's order.
const PREFIXES: [&str; 2] = ["layout:", "folder_sort:"];
/// Settings about the machine, or about now, not the taste: this PC's stay.
pub(super) const LOCAL_SETTINGS: [&str; 5] = ["gpuPreference", "ecoMode", "adminKeys", "doNotDisturb", "captureVisible"];
/// Largest file read (its pictures are capped one by one).
const MAX_FILE: u64 = 400 * 1024 * 1024;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct SetupFile {
    pub(super) kind: String,
    pub(super) format: u32,
    #[serde(default)]
    pub(super) version: String,
    /// One per write of the shared file, so that each PC knows what it has already taken (`setup_sync`).
    #[serde(default)]
    pub(super) revision: String,
    /// Where the folders of that PC are, by name.
    #[serde(default)]
    pub(super) folders: BTreeMap<String, String>,
    pub(super) kv: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) notes: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) images: BTreeMap<String, String>,
}

/// What a load writes at the next start.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct Pending {
    pub(super) kv: BTreeMap<String, String>,
    pub(super) notes: BTreeMap<String, String>,
    pub(super) missing: Vec<String>,
    /// Written by the sync: nothing to announce.
    #[serde(default)]
    quiet: bool,
}

/// What a loaded setup was before this PC's own apps and screens went in: what another PC gets back (`setup_sync`), so
/// that an app missing here is not lost there.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Origin {
    /// As written here, and as it was (its paths already this PC's).
    pub(super) kv: BTreeMap<String, (String, String)>,
    pub(super) notes: BTreeMap<String, (String, String)>,
    /// An app found elsewhere on this PC, in lower case -> where the setup had it.
    pub(super) moved: BTreeMap<String, String>,
    /// The targets not on this PC, in lower case.
    pub(super) gone: Vec<String>,
}

pub(super) fn is_setup_key(key: &str) -> bool {
    KEYS.contains(&key) || PREFIXES.iter().any(|p| key.starts_with(p))
}

/// A widget's own setup (a folder's apps, a picture frame, the Start menu's folders), not a text the user wrote.
pub(super) fn is_setup_note(id: &str) -> bool {
    id.starts_with("folder:") || id.starts_with("media-frame:") || super::profiles::NOTE_KEYS.contains(&id)
}

pub fn backup_path() -> PathBuf {
    data_dir().join(BACKUP)
}

const BACKUP: &str = "setup-before-load.json";
const PENDING: &str = "setup-pending.json";

// ---------- paths ----------

/// This PC's folders, by the names a file uses.
pub(super) fn folders() -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = app_search::user_folders().into_iter().map(|(k, p)| (k.to_string(), p.to_string_lossy().into_owned())).collect();
    for (name, var) in [
        ("user", "USERPROFILE"), ("onedrive", "OneDrive"), ("appdata", "APPDATA"), ("localappdata", "LOCALAPPDATA"), ("programdata", "ProgramData"), ("public", "PUBLIC"),
        ("programfiles", "ProgramFiles"), ("programfilesx86", "ProgramFiles(x86)"), ("windows", "SystemRoot"),
    ] {
        if let Ok(p) = std::env::var(var) {
            out.insert(name.into(), p);
        }
    }
    out.retain(|_, p| app_search::is_local_path(p) && p.len() > 3);
    out
}

/// That PC's folders -> this one's, the deepest first (the desktop before the user's folder).
struct Roots(Vec<(String, String)>);

impl Roots {
    fn new(theirs: &BTreeMap<String, String>, ours: &BTreeMap<String, String>) -> Roots {
        let trim = |s: &str| s.trim_end_matches('\\').to_string();
        let mut v: Vec<(String, String)> = theirs.iter().filter_map(|(k, p)| Some((trim(p), trim(ours.get(k)?)))).filter(|(p, _)| p.len() > 3).collect();
        v.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));
        Roots(v)
    }

    fn translate(&self, s: &str) -> Option<String> {
        let (scheme, path) = s.strip_prefix("file:").map_or(("", s), |p| ("file:", p));
        self.0.iter().find_map(|(from, to)| {
            let head = path.get(..from.len())?;
            let rest = &path[from.len()..];
            (head.eq_ignore_ascii_case(from) && (rest.is_empty() || rest.starts_with('\\'))).then(|| format!("{scheme}{to}{rest}"))
        })
    }
}

/// Every string of `v` (object keys, and the JSON kept inside strings, included) through `f`.
pub(super) fn map_strings(v: &mut Value, f: &dyn Fn(&str) -> Option<String>) {
    match v {
        Value::String(s) => {
            if let Some(new) = map_text(s, f) {
                *s = new;
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|x| map_strings(x, f)),
        Value::Object(o) => {
            for (k, mut x) in std::mem::take(o) {
                map_strings(&mut x, f);
                o.insert(f(&k).unwrap_or(k), x);
            }
        }
        _ => {}
    }
}

/// The JSON `s` holds, when it holds some.
pub(super) fn inner_json(s: &str) -> Option<Value> {
    s.trim_start().starts_with(['{', '[']).then(|| serde_json::from_str(s).ok()).flatten()
}

/// `s` with `f` applied: to the JSON in it, else to itself. None: unchanged.
fn map_text(s: &str, f: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let Some(old) = inner_json(s) else { return f(s) };
    let mut new = old.clone();
    map_strings(&mut new, f);
    (new != old).then(|| new.to_string())
}

// ---------- apps ----------

/// An app entry's (name, target): a pin, a folder widget's or the Start menu's app, or a launcher pair.
pub(super) fn app_of(v: &Value) -> Option<(&str, &str)> {
    match v {
        Value::Object(o) => {
            let target = o.get("target").or_else(|| o.get("path"))?.as_str()?;
            Some((o.get("name")?.as_str()?, target))
        }
        Value::Array(a) if a.len() == 2 => Some((a[0].as_str()?, a[1].as_str()?)),
        _ => None,
    }
    // Two paths are a list of paths (the icons' order), not a name and its app.
    .filter(|(name, target)| !is_target(name) && is_target(target))
}

fn is_target(s: &str) -> bool {
    app_search::is_local_path(s) || s.starts_with(apps_enum::APPS_FOLDER_PREFIX)
}

fn each_app(v: &Value, f: &mut dyn FnMut(&str, &str)) {
    if let Some((name, target)) = app_of(v) {
        return f(name, target);
    }
    match v {
        Value::String(s) => inner_json(s).iter().for_each(|x| each_app(x, f)),
        Value::Array(a) => a.iter().for_each(|x| each_app(x, f)),
        Value::Object(o) => o.values().for_each(|x| each_app(x, f)),
        _ => {}
    }
}

/// Takes the app entries whose target `gone` names out of their lists.
fn drop_apps(v: &mut Value, gone: &dyn Fn(&str) -> bool) {
    match v {
        Value::String(s) => {
            if let Some(old) = inner_json(s) {
                let mut new = old.clone();
                drop_apps(&mut new, gone);
                if new != old {
                    *s = new.to_string();
                }
            }
        }
        Value::Array(a) => {
            a.retain(|x| !app_of(x).is_some_and(|(_, t)| gone(t)));
            a.iter_mut().for_each(|x| drop_apps(x, gone));
        }
        Value::Object(o) => o.values_mut().for_each(|x| drop_apps(x, gone)),
        _ => {}
    }
}

/// What this PC has: its files, its apps by name.
pub(super) trait Here {
    fn exists(&self, target: &str) -> bool;
    fn by_name(&self, name: &str) -> Option<String>;
    fn exe(&self, target: &str) -> Option<String>;
    /// `at` when it is on a screen, else a place that is.
    fn on_screen(&self, at: (i32, i32)) -> (i32, i32);
}

pub(super) struct ThisPc(HashMap<String, String>);

impl ThisPc {
    pub(super) fn new() -> ThisPc {
        ThisPc(app_search::all().into_iter().rev().map(|h| (app_search::fold(&h.name), h.path)).collect())
    }
}

impl Here for ThisPc {
    fn exists(&self, target: &str) -> bool {
        if target.starts_with(apps_enum::APPS_FOLDER_PREFIX) { apps_enum::in_apps_folder(target) } else { Path::new(target).exists() }
    }
    fn by_name(&self, name: &str) -> Option<String> {
        self.0.get(&app_search::fold(name)).cloned()
    }
    fn exe(&self, target: &str) -> Option<String> {
        apps_enum::target_exe(target)
    }
    fn on_screen(&self, (x, y): (i32, i32)) -> (i32, i32) {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MONITORINFO, MonitorFromPoint};
        let p = POINT { x: x.saturating_add(20), y: y.saturating_add(20) };
        unsafe {
            if !MonitorFromPoint(p, MONITOR_DEFAULTTONULL).is_invalid() {
                return (x, y);
            }
            let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            if !GetMonitorInfoW(MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool() {
                return (40, 40);
            }
            let w = mi.rcWork;
            (x.clamp(w.left, (w.right - 400).max(w.left)), y.clamp(w.top, (w.bottom - 300).max(w.top)))
        }
    }
}

/// `file` as this PC can use it, and the names of the apps it does not have.
pub(super) fn adapt(file: SetupFile, ours: &BTreeMap<String, String>, here: &dyn Here, local_settings: &Value) -> (Pending, Origin) {
    let roots = Roots::new(&file.folders, ours);
    let mut kv: BTreeMap<String, Value> = BTreeMap::new();
    for (k, v) in file.kv.into_iter().filter(|(k, _)| is_setup_key(k)) {
        // A pinned folder's order is kept under its path, in lower case.
        let k = match k.strip_prefix("folder_sort:").map(|p| (p, roots.translate(p))) {
            Some((_, Some(p))) => format!("folder_sort:{}", p.to_lowercase()),
            _ => k,
        };
        kv.insert(k, Value::String(v));
    }
    let mut notes: BTreeMap<String, Value> = file.notes.into_iter().map(|(k, v)| (k, Value::String(v))).collect();
    let each = |kv: &mut BTreeMap<String, Value>, notes: &mut BTreeMap<String, Value>, f: &mut dyn FnMut(&mut Value)| {
        kv.values_mut().for_each(&mut *f);
        notes.iter_mut().filter(|(id, _)| is_setup_note(id)).for_each(|(_, v)| f(v));
    };
    each(&mut kv, &mut notes, &mut |v| map_strings(v, &|s| roots.translate(s)));

    let (kv_was, notes_was) = (text(kv.clone()), text(notes.clone()));

    // Apps installed elsewhere on this PC, then the ones it does not have.
    let mut moved: HashMap<String, Option<String>> = HashMap::new();
    let mut missing: Vec<String> = Vec::new();
    let mut origin = Origin::default();
    each(&mut kv, &mut notes, &mut |v| {
        each_app(v, &mut |name, target| {
            let key = target.to_lowercase();
            if moved.contains_key(&key) || here.exists(target) {
                return;
            }
            let stem = Path::new(target).file_stem().and_then(|s| s.to_str()).unwrap_or(name);
            let found = here.by_name(name).or_else(|| here.by_name(stem));
            if found.is_none() && !missing.iter().any(|m| m == name) {
                missing.push(name.to_string());
            }
            match &found {
                Some(f) => drop(origin.moved.insert(f.to_lowercase(), target.to_string())),
                None => origin.gone.push(key.clone()),
            }
            moved.insert(key, found);
        });
    });
    each(&mut kv, &mut notes, &mut |v| {
        map_strings(v, &|s| moved.get(&s.to_lowercase()).cloned().flatten());
        drop_apps(v, &|t| matches!(moved.get(&t.to_lowercase()), Some(None)));
    });

    // The program behind each pin, as installed here (its windows are matched with it).
    let edit = |kv: &mut BTreeMap<String, Value>, key: &str, f: &dyn Fn(&mut Value)| {
        if let Some(Value::String(s)) = kv.get_mut(key) {
            if let Some(mut v) = inner_json(s) {
                f(&mut v);
                *s = v.to_string();
            }
        }
    };
    edit(&mut kv, "pinned_apps", &|v| {
        for pin in v.as_array_mut().into_iter().flatten() {
            if let Some(exe) = pin.get("target").and_then(Value::as_str).and_then(|t| here.exe(t)) {
                pin["exe"] = exe.into();
            }
        }
    });
    let on_screen = |v: &mut Value| {
        let xy = |k: &str| v.get(k).and_then(Value::as_i64).map(|n| n as i32);
        if let (Some(x), Some(y)) = (xy("x"), xy("y")) {
            let (x, y) = here.on_screen((x, y));
            v["x"] = x.into();
            v["y"] = y.into();
        }
    };
    for key in ["pinned_widgets", "floating_pictures"] {
        edit(&mut kv, key, &|v| v.as_array_mut().into_iter().flatten().for_each(on_screen));
    }
    edit(&mut kv, "settings", &|v| {
        if let Some(o) = v.as_object_mut() {
            for k in LOCAL_SETTINGS {
                match local_settings.get(k) {
                    Some(x) => drop(o.insert(k.into(), x.clone())),
                    None => drop(o.remove(k)),
                }
            }
        }
    });
    missing.sort();
    let pending = Pending { kv: text(kv), notes: text(notes), missing, quiet: false };
    let pair = |now: &BTreeMap<String, String>, was: BTreeMap<String, String>| was.into_iter().filter_map(|(k, w)| Some((k.clone(), (now.get(&k)?.clone(), w)))).collect();
    origin.kv = pair(&pending.kv, kv_was);
    origin.notes = pair(&pending.notes, notes_was);
    (pending, origin)
}

fn text(m: BTreeMap<String, Value>) -> BTreeMap<String, String> {
    m.into_iter().filter_map(|(k, v)| if let Value::String(s) = v { Some((k, s)) } else { None }).collect()
}

// ---------- pictures ----------

/// The `widget_media` files named anywhere in `text`.
fn pictures_in(text: &str, out: &mut Vec<String>) {
    for (i, _) in text.match_indices("frame-") {
        let name: String = text[i..].chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.')).collect();
        if media::valid_name(&name) && !out.contains(&name) {
            out.push(name);
        }
    }
}

// ---------- in and out ----------

pub(super) fn read_setup(db: &Db) -> Result<SetupFile, String> {
    let mut kv: BTreeMap<String, String> = db.kv_all().map_err(|e| e.to_string())?.into_iter().filter(|(k, _)| is_setup_key(k)).collect();
    // Not stored until the user changes them: the ones Windows' taskbar gave.
    kv.insert("pinned_apps".into(), serde_json::to_string(&apps_enum::pins()).map_err(|e| e.to_string())?);
    let notes: BTreeMap<String, String> = db.notes_all().map_err(|e| e.to_string())?.into_iter().collect();
    let mut names = Vec::new();
    kv.values().chain(notes.iter().filter(|(id, _)| is_setup_note(id)).map(|(_, v)| v)).for_each(|v| pictures_in(v, &mut names));
    let images = names.into_iter().filter_map(|n| media::read(&n).map(|(b, _)| (n, STANDARD.encode(b)))).collect();
    Ok(SetupFile { kind: KIND.into(), format: FORMAT, version: env!("CARGO_PKG_VERSION").into(), revision: String::new(), folders: folders(), kv, notes, images })
}

/// The setup written to `path`.
pub fn save(db: &Db, path: &Path) -> Result<(), String> {
    write(&read_setup(db)?, path)
}

pub(super) fn write(file: &SetupFile, path: &Path) -> Result<(), String> {
    let text = serde_json::to_string_pretty(file).map_err(|e| e.to_string())?;
    // Whole or not at all: a full disk must not leave half a setup under that name.
    let part = path.with_extension("json.part");
    std::fs::write(&part, text).and_then(|()| std::fs::rename(&part, path)).map_err(|e| {
        let _ = std::fs::remove_file(&part);
        e.to_string()
    })
}

/// None: not a file this version can read.
fn parse(text: &str) -> Option<SetupFile> {
    serde_json::from_str::<SetupFile>(text).ok().filter(|f| f.kind == KIND && f.format <= FORMAT && f.kv.contains_key("settings"))
}

#[derive(Debug, PartialEq)]
pub enum LoadError {
    /// Not a setup file, or a later version's.
    NotASetup,
    Failed(String),
}

/// Readies the setup in `path` for the next start, the present one kept in `backup_path`. The caller then restarts.
pub fn load(db: &Db, path: &Path) -> Result<(), LoadError> {
    let dir = data_dir();
    load_in(db, path, &dir)?;
    super::setup_sync::forget_origin(&dir);
    Ok(())
}

fn load_in(db: &Db, path: &Path, dir: &Path) -> Result<(), LoadError> {
    ready(db, read_file(path)?, dir, false).map(drop)
}

pub(super) fn read_file(path: &Path) -> Result<SetupFile, LoadError> {
    let failed = |e: std::io::Error| LoadError::Failed(e.to_string());
    if std::fs::metadata(path).map_err(failed)?.len() > MAX_FILE {
        return Err(LoadError::NotASetup);
    }
    let text = String::from_utf8(std::fs::read(path).map_err(failed)?).map_err(|_| LoadError::NotASetup)?;
    parse(text.trim_start_matches('\u{feff}')).ok_or(LoadError::NotASetup)
}

/// `file` readied in `dir` for the next start.
pub(super) fn ready(db: &Db, mut file: SetupFile, dir: &Path, quiet: bool) -> Result<Origin, LoadError> {
    let images = std::mem::take(&mut file.images);
    let local = serde_json::to_value(super::settings::Settings::load(db)).unwrap_or_default();
    let (mut pending, origin) = adapt(file, &folders(), &ThisPc::new(), &local);
    pending.quiet = quiet;
    let json = serde_json::to_string(&pending).map_err(|e| LoadError::Failed(e.to_string()))?;
    save(db, &dir.join(BACKUP)).map_err(LoadError::Failed)?;
    for (name, data) in images {
        let put = STANDARD.decode(data).map_err(|e| e.to_string()).and_then(|b| media::put(&name, &b));
        if let Err(e) = put {
            eprintln!("[lucent] setup picture {name}: {e}");
        }
    }
    std::fs::write(dir.join(PENDING), json).map_err(|e| LoadError::Failed(e.to_string()))?;
    Ok(origin)
}

fn store(db: &Db, p: &Pending) -> rusqlite::Result<()> {
    let old: Vec<String> = db.kv_all()?.into_iter().map(|(k, _)| k).filter(|k| is_setup_key(k) && !p.kv.contains_key(k)).collect();
    let kv: Vec<(&str, &str)> = p.kv.iter().filter(|(k, _)| is_setup_key(k)).map(|(k, v)| (k.as_str(), v.as_str())).collect();
    // A text written on this PC is never replaced by the other's.
    let notes: Vec<(&str, &str)> = p.notes.iter().filter(|(id, _)| is_setup_note(id) || db.get_note(id).is_empty()).map(|(k, v)| (k.as_str(), v.as_str())).collect();
    db.replace_setup(&kv, &old, &notes)
}

/// At the start, before anything reads `db`: the setup a load left, if any. The names of the apps not on this PC (None: nothing to
/// tell).
pub fn apply_pending(db: &Db) -> Option<Vec<String>> {
    apply_in(db, &data_dir())
}

pub(super) fn apply_in(db: &Db, dir: &Path) -> Option<Vec<String>> {
    let path = dir.join(PENDING);
    let text = std::fs::read_to_string(&path).ok()?;
    // Gone first: a setup that cannot go in must not be tried at every start.
    std::fs::remove_file(&path).ok()?;
    let pending: Pending = serde_json::from_str(&text).ok()?;
    match store(db, &pending) {
        Ok(()) => (!pending.quiet).then_some(pending.missing),
        Err(e) => {
            eprintln!("[lucent] setup not loaded: {e}");
            None
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serde_json::json;

    pub struct Laptop;
    impl Here for Laptop {
        fn exists(&self, t: &str) -> bool {
            [r"C:\Users\ana\OneDrive\Escritorio\Juegos", r"C:\Users\ana\AppData\Roaming\Menu\Discord.lnk", r"shell:AppsFolder\Wsp!App"].iter().any(|p| p.eq_ignore_ascii_case(t))
        }
        fn by_name(&self, name: &str) -> Option<String> {
            (name == "Spotify").then(|| r"shell:AppsFolder\SpotifyAB!Spotify".to_string())
        }
        fn exe(&self, t: &str) -> Option<String> {
            t.ends_with("Discord.lnk").then(|| r"C:\Users\ana\AppData\Local\Discord\app-2\Discord.exe".to_string())
        }
        fn on_screen(&self, (x, y): (i32, i32)) -> (i32, i32) {
            (x.min(1500), y)
        }
    }

    fn map(v: &[(&str, &str)]) -> BTreeMap<String, String> {
        v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    pub fn tower() -> SetupFile {
        let pins = json!([
            { "target": r"C:\Users\USUARIO\AppData\Roaming\Menu\Discord.lnk", "name": "Discord", "iconKey": r"C:\Users\USUARIO\AppData\Roaming\Menu\Discord.lnk", "exe": r"C:\Users\USUARIO\AppData\Local\Discord\app-1\Discord.exe" },
            { "target": r"C:\Users\USUARIO\Desktop\Juegos", "name": "Juegos", "iconKey": "settings:gaming", "exe": null },
            { "target": r"C:\Users\USUARIO\AppData\Roaming\Spotify\Spotify.exe", "name": "Spotify", "iconKey": r"C:\Users\USUARIO\AppData\Roaming\Spotify\Spotify.exe", "exe": r"C:\Users\USUARIO\AppData\Roaming\Spotify\Spotify.exe" },
            { "target": r"D:\Wallpaper\wallpaper.exe", "name": "Wallpaper Engine", "iconKey": "x", "exe": null },
            { "target": r"shell:AppsFolder\Wsp!App", "name": "WhatsApp", "iconKey": "y", "exe": null },
        ]);
        let settings = json!({
            "theme": "black", "gpuPreference": "discrete", "ecoMode": false,
            "appOrder": [r"C:\Users\USUARIO\AppData\Roaming\Spotify\Spotify.exe", r"C:\Users\USUARIO\Desktop\Juegos"],
            "appIcons": { r"C:\Users\USUARIO\Desktop\Juegos": "frame-12.png" },
        });
        let kv = [
            ("pinned_apps", pins.to_string()),
            ("settings", settings.to_string()),
            ("layout", r#"[{"instanceId":"m","widgetId":"spotify","span":"2x1"}]"#.into()),
            (r"folder_sort:c:\users\usuario\desktop\juegos", "name".into()),
            ("pinned_widgets", r#"[{"x":2600,"y":40,"item":[]}]"#.into()),
            ("profiles", json!({ "active": "Juego", "list": [{ "name": "Juego", "data": { "pinned_apps": pins.to_string() } }] }).to_string()),
            ("launcher_apps", json!([["Spotify", r"C:\Users\USUARIO\AppData\Roaming\Spotify\Spotify.exe"], ["Otra", r"D:\otra.exe"]]).to_string()),
            ("app_index", "[]".into()),
        ];
        let notes = [("folder:f1", json!({ "picture": null, "apps": [{ "name": "Spotify", "path": r"C:\Users\USUARIO\AppData\Roaming\Spotify\Spotify.exe" }] }).to_string()), ("notes-1", r"C:\Users\USUARIO\Desktop".to_string())];
        SetupFile {
            kind: KIND.into(),
            format: 1,
            folders: map(&[("user", r"C:\Users\USUARIO"), ("desktop", r"C:\Users\USUARIO\Desktop"), ("appdata", r"C:\Users\USUARIO\AppData\Roaming")]),
            kv: kv.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(),
            notes: notes.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(),
            ..Default::default()
        }
    }

    pub fn laptop_folders() -> BTreeMap<String, String> {
        map(&[("user", r"C:\Users\ana"), ("desktop", r"C:\Users\ana\OneDrive\Escritorio"), ("appdata", r"C:\Users\ana\AppData\Roaming")])
    }

    fn at(p: &Pending, key: &str) -> Value {
        serde_json::from_str(&p.kv[key]).unwrap()
    }

    #[test]
    fn a_setup_is_translated_to_the_other_pc() {
        let (p, _) = adapt(tower(), &laptop_folders(), &Laptop, &json!({ "gpuPreference": "auto", "ecoMode": true }));
        let pins = at(&p, "pinned_apps");
        let targets: Vec<&str> = pins.as_array().unwrap().iter().map(|p| p["target"].as_str().unwrap()).collect();
        let spotify = r"shell:AppsFolder\SpotifyAB!Spotify";
        assert_eq!(targets, [r"C:\Users\ana\AppData\Roaming\Menu\Discord.lnk", r"C:\Users\ana\OneDrive\Escritorio\Juegos", spotify, r"shell:AppsFolder\Wsp!App"], "same order, what is not here left out");
        assert_eq!(pins[0]["exe"], r"C:\Users\ana\AppData\Local\Discord\app-2\Discord.exe");
        assert_eq!((pins[0]["iconKey"].as_str(), pins[1]["iconKey"].as_str()), (Some(targets[0]), Some("settings:gaming")));
        let s = at(&p, "settings");
        assert_eq!(s["appOrder"], json!([spotify, targets[1]]));
        assert_eq!(s["appIcons"][targets[1]], "frame-12.png");
        assert_eq!((&s["theme"], &s["gpuPreference"], &s["ecoMode"]), (&json!("black"), &json!("auto"), &json!(true)), "this PC's own stay");
        assert!(p.kv.contains_key(r"folder_sort:c:\users\ana\onedrive\escritorio\juegos"));
        assert!(!p.kv.contains_key("app_index"));
        assert_eq!(at(&p, "pinned_widgets")[0]["x"], 1500, "no widget off the screen");
        assert_eq!(at(&p, "launcher_apps"), json!([["Spotify", spotify]]));
        // The pins inside a profile too.
        let inner: Value = serde_json::from_str(at(&p, "profiles")["list"][0]["data"]["pinned_apps"].as_str().unwrap()).unwrap();
        assert_eq!((inner.as_array().unwrap().len(), inner[2]["target"].as_str()), (4, Some(spotify)));
        assert!(p.notes["folder:f1"].contains("SpotifyAB"));
        assert_eq!(p.notes["notes-1"], r"C:\Users\USUARIO\Desktop", "a written text is left as it is");
        assert_eq!(p.missing, ["Otra", "Wallpaper Engine"]);
    }

    #[test]
    fn a_folder_name_is_matched_whole() {
        let r = Roots::new(&map(&[("user", r"C:\Users\ana")]), &map(&[("user", r"C:\Users\luis")]));
        assert_eq!(r.translate(r"c:\users\ANA\x.lnk").as_deref(), Some(r"C:\Users\luis\x.lnk"));
        assert_eq!(r.translate(r"file:C:\Users\ana").as_deref(), Some(r"file:C:\Users\luis"));
        assert_eq!(r.translate(r"C:\Users\anabel\x.lnk"), None);
        assert_eq!(r.translate("ñandú y más texto"), None);
    }

    #[test]
    fn the_load_replaces_the_setup_and_nothing_else() {
        let dir = std::env::temp_dir().join(format!("lucent-setup-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open_file(&dir.join("t.db")).unwrap();
        for (k, v) in [("settings", "old"), ("island_widget", "old"), (r"layout:\\.\DISPLAY2", "old"), ("clipboard_pins", "mine"), ("update_tried", "1")] {
            db.kv_set(k, v).unwrap();
        }
        db.save_note("notes-1", "written here").unwrap();
        let p = Pending { kv: map(&[("settings", "new"), ("layout", "new"), ("clipboard_pins", "theirs")]), notes: map(&[("notes-1", "theirs"), ("notes-2", "theirs"), ("folder:a", "new")]), ..Default::default() };
        store(&db, &p).unwrap();
        assert_eq!((db.kv_get("settings").as_deref(), db.kv_get("layout").as_deref()), (Some("new"), Some("new")));
        assert_eq!((db.kv_get("island_widget"), db.kv_get(r"layout:\\.\DISPLAY2")), (None, None));
        assert_eq!((db.kv_get("clipboard_pins").as_deref(), db.kv_get("update_tried").as_deref()), (Some("mine"), Some("1")));
        assert_eq!((db.get_note("notes-1"), db.get_note("notes-2"), db.get_note("folder:a")), ("written here".into(), "theirs".into(), "new".into()));
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_written_file_reads_back_and_others_are_refused() {
        let dir = std::env::temp_dir().join(format!("lucent-setup-file-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open_file(&dir.join("t.db")).unwrap();
        db.kv_set("settings", r#"{"theme":"black"}"#).unwrap();
        db.put_secret_blob("github", "sealed").unwrap();
        db.save_note("folder:a", "{}").unwrap();
        let path = dir.join("setup.json");
        save(&db, &path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("sealed"), "no secret leaves the PC");
        let f = parse(&text).unwrap();
        assert!(f.kv["settings"].contains("black") && f.notes.contains_key("folder:a") && f.folders.contains_key("user"));
        // On the same PC the setup comes back as it was.
        let (p, _) = adapt(f, &folders(), &ThisPc::new(), &json!({}));
        assert!(p.kv["settings"].contains("black"));
        for bad in ["", "{}", "[]", r#"{"kind":"lucent-obsidian-setup","format":99,"kv":{"settings":"{}"}}"#, r#"{"kind":"other","format":1,"kv":{"settings":"{}"}}"#] {
            assert!(parse(bad).is_none(), "{bad}");
        }
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_is_loaded_at_the_next_start_and_can_be_undone() {
        let dir = std::env::temp_dir().join(format!("lucent-setup-load-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (tower, laptop) = (Db::open_file(&dir.join("tower.db")).unwrap(), Db::open_file(&dir.join("laptop.db")).unwrap());
        tower.kv_set("settings", r#"{"theme":"black"}"#).unwrap();
        tower.kv_set("layout", r#"[{"instanceId":"s","widgetId":"spotify","span":"2x1"}]"#).unwrap();
        laptop.kv_set("settings", r#"{"theme":"beige"}"#).unwrap();
        let file = dir.join("lucent.json");
        save(&tower, &file).unwrap();
        assert!(apply_in(&laptop, &dir).is_none(), "nothing waits");
        load_in(&laptop, &file, &dir).unwrap();
        assert!(laptop.kv_get("settings").unwrap().contains("beige"), "not before the next start");
        assert!(apply_in(&laptop, &dir).is_some());
        assert!(laptop.kv_get("settings").unwrap().contains("black") && laptop.kv_get("layout").unwrap().contains("spotify"));
        assert!(apply_in(&laptop, &dir).is_none(), "once");
        load_in(&laptop, &dir.join(BACKUP), &dir).unwrap();
        apply_in(&laptop, &dir).unwrap();
        assert!(laptop.kv_get("settings").unwrap().contains("beige") && laptop.kv_get("layout").is_none(), "undone");
        std::fs::write(&file, "not a setup").unwrap();
        assert_eq!(load_in(&laptop, &file, &dir), Err(LoadError::NotASetup));
        drop((tower, laptop));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn pictures_are_found_by_name() {
        let mut v = Vec::new();
        pictures_in(r#"{"a":"frame-12.png","b":"media:frame-3.gif","c":"frame-x.png","d":"frame-12.png","e":"media-frame-1"}"#, &mut v);
        assert_eq!(v, ["frame-12.png", "frame-3.gif"]);
    }
}
