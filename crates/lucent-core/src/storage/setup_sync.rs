//! The same setup on several PCs, through a file in the user's OneDrive (`Lucent\setup.json`, a `setup_file`).
//!
//! Each PC writes it after a change of its own and takes it when another one wrote it. Changed on both at once, the main
//! PC's wins. A PC gives back what it could not use (an app it does not have, a place off its screens) as it came, so
//! that a change made there loses nothing here (`Origin`).

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::db::{Db, data_dir};
use super::settings::Settings;
use super::setup_file::{self, LoadError, Origin, SetupFile};

/// This PC's side of it: not part of the setup.
const KEY: &str = "setup_sync";
const ORIGIN: &str = "setup-origin.json";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Off,
    /// Its setup starts the sharing, and wins when both changed.
    Main,
    Other,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sync {
    pub mode: Mode,
    /// The last revision written or taken.
    seen: Option<String>,
    /// This PC's setup at that moment. None: to be read (just taken: the start may still settle it).
    mark: Option<String>,
    /// When (Unix s).
    pub at: i64,
}

impl Sync {
    pub fn load(db: &Db) -> Sync {
        db.kv_get(KEY).and_then(|j| serde_json::from_str(&j).ok()).unwrap_or_default()
    }

    fn save(&self, db: &Db) -> Result<(), String> {
        let json = serde_json::to_string(self).map_err(|e| e.to_string())?;
        db.kv_set(KEY, &json).map_err(|e| e.to_string())
    }
}

/// Another role: it starts over (the main PC writes, another one takes).
pub fn set_mode(db: &Db, mode: Mode) -> Result<(), String> {
    Sync { mode, ..Default::default() }.save(db)
}

/// The shared file: the personal OneDrive first, so that two PCs that also have a school's or a company's meet.
pub fn shared_file() -> Option<PathBuf> {
    ["OneDriveConsumer", "OneDrive", "OneDriveCommercial"].iter().filter_map(std::env::var_os).map(PathBuf::from).find(|p| p.is_dir()).map(|p| p.join("Lucent").join("setup.json"))
}

#[derive(Debug, PartialEq)]
enum Step {
    Nothing,
    /// The shared file is not there (yet).
    Wait,
    /// Note this PC's setup as the one in step with the file.
    Mark,
    Write,
    Take,
}

fn decide(s: &Sync, here: &str, shared: Option<&str>) -> Step {
    let main = s.mode == Mode::Main;
    let changed = s.mark.as_deref().is_some_and(|m| m != here);
    match (shared, s.seen.as_deref()) {
        (None, _) => if main { Step::Write } else { Step::Wait },
        (Some(_), None) => if main { Step::Write } else { Step::Take },
        (Some(r), Some(seen)) if r == seen => match (s.mark.is_none(), changed) {
            (true, _) => Step::Mark,
            (_, true) => Step::Write,
            _ => Step::Nothing,
        },
        _ => if main && changed { Step::Write } else { Step::Take },
    }
}

/// What tells two setups apart: not how their settings are written, nor what moves by itself.
fn fingerprint(f: &SetupFile) -> Result<String, String> {
    let mut all = String::new();
    for (k, v) in f.kv.iter().filter(|(k, _)| !k.starts_with("folder_sort:") && *k != "island_pos") {
        let v = if k == "settings" { plain_settings(v) } else { v.clone() };
        all.push_str(&format!("{k}\n{v}\n"));
    }
    for (k, v) in f.notes.iter().filter(|(k, v)| setup_file::is_setup_note(k) && !v.is_empty()) {
        all.push_str(&format!("{k}\n{v}\n"));
    }
    Ok(crate::updater::sha256(all.as_bytes())?.iter().map(|b| format!("{b:02x}")).collect())
}

fn plain_settings(json: &str) -> String {
    let mut v = serde_json::to_value(Settings::parse(json).0).unwrap_or_default();
    if let Some(o) = v.as_object_mut() {
        setup_file::LOCAL_SETTINGS.iter().for_each(|k| drop(o.remove(*k)));
    }
    v.to_string()
}

// ---------- giving back ----------

/// `now` as another PC should get it: untouched since it came, what came; else this PC's change on top of it.
fn give_back(key: &str, now: &str, came: &(String, String), o: &Origin) -> String {
    let (here, was) = came;
    let same = if key == "settings" { plain_settings(now) == plain_settings(here) } else { now == here };
    if same {
        return was.clone();
    }
    let Some(mut v) = setup_file::inner_json(now) else { return now.to_string() };
    setup_file::map_strings(&mut v, &|s| o.moved.get(&s.to_lowercase()).cloned());
    if let Some(old) = setup_file::inner_json(was) {
        // A folder widget keeps its apps one level down.
        let list = |v: &Value| if key.starts_with("folder:") { v.get("apps").cloned() } else { Some(v.clone()) };
        if let (Some(Value::Array(old)), Some(Value::Array(mut new))) = (list(&old), list(&v)) {
            for (i, app) in old.into_iter().enumerate() {
                let gone = setup_file::app_of(&app).is_some_and(|(_, t)| o.gone.contains(&t.to_lowercase()));
                if gone && !new.contains(&app) {
                    new.insert(i.min(new.len()), app);
                }
            }
            if key.starts_with("folder:") { v["apps"] = Value::Array(new) } else { v = Value::Array(new) }
        }
    }
    v.to_string()
}

fn restore(mut f: SetupFile, o: &Origin) -> SetupFile {
    for (k, v) in f.kv.iter_mut() {
        if let Some(came) = o.kv.get(k) {
            *v = give_back(k, v, came, o);
        }
    }
    for (k, v) in f.notes.iter_mut().filter(|(k, _)| setup_file::is_setup_note(k)) {
        if let Some(came) = o.notes.get(k) {
            *v = give_back(k, v, came, o);
        }
    }
    f
}

pub(super) fn forget_origin(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(ORIGIN));
}

fn origin(dir: &Path) -> Origin {
    std::fs::read_to_string(dir.join(ORIGIN)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

// ---------- one look ----------

#[derive(Debug, PartialEq)]
pub enum Done {
    Nothing,
    /// The other PC has not shared its setup yet (or OneDrive has not brought it).
    Waiting,
    Wrote,
    /// Its setup is ready: Lucent has to start again.
    Restart,
}

/// What a look remembers for the next one.
#[derive(Default)]
pub struct Watch {
    /// The shared file as last read: its date and size, its revision.
    file: Option<(SystemTime, u64, Option<String>)>,
    /// A change waits for the next look: several in a row are one.
    settling: Option<String>,
}

impl Watch {
    fn revision(&mut self, path: &Path) -> Option<String> {
        let m = std::fs::metadata(path).ok()?;
        let stamp = (m.modified().ok()?, m.len());
        if let Some((at, len, r)) = &self.file {
            if (*at, *len) == stamp {
                return r.clone();
            }
        }
        // Half written or not one: there is a file, so it is neither written over nor taken until it reads.
        let r = setup_file::read_file(path).ok().map(|f| f.revision);
        if r.is_some() {
            self.file = Some((stamp.0, stamp.1, r.clone()));
        }
        Some(r.unwrap_or_default())
    }
}

/// One look at both sides. `quiet`: Lucent may start again now.
pub fn look(db: &Db, w: &mut Watch, quiet: &dyn Fn() -> bool) -> Result<Done, String> {
    let path = shared_file().ok_or("OneDrive")?;
    look_in(db, w, quiet, &path, &data_dir())
}

fn look_in(db: &Db, w: &mut Watch, quiet: &dyn Fn() -> bool, path: &Path, dir: &Path) -> Result<Done, String> {
    let mut s = Sync::load(db);
    if s.mode == Mode::Off {
        return Ok(Done::Nothing);
    }
    let shared = w.revision(path);
    if shared.as_deref() == Some("") {
        return Ok(Done::Nothing);
    }
    let setup = setup_file::read_setup(db)?;
    let here = fingerprint(&setup)?;
    let step = decide(&s, &here, shared.as_deref());
    if step != Step::Write {
        w.settling = None;
    }
    match step {
        Step::Nothing => Ok(Done::Nothing),
        Step::Wait => Ok(Done::Waiting),
        Step::Mark => {
            s.mark = Some(here);
            s.save(db)?;
            Ok(Done::Nothing)
        }
        Step::Write => {
            if w.settling.as_ref() != Some(&here) {
                w.settling = Some(here);
                return Ok(Done::Nothing);
            }
            w.settling = None;
            let mut f = restore(setup, &origin(dir));
            let now = chrono::Utc::now();
            f.revision = format!("{}-{}", now.timestamp_millis(), std::env::var("COMPUTERNAME").unwrap_or_default());
            std::fs::create_dir_all(path.parent().unwrap_or(dir)).map_err(|e| e.to_string())?;
            setup_file::write(&f, path)?;
            (s.seen, s.mark, s.at) = (Some(f.revision), Some(here), now.timestamp());
            s.save(db)?;
            Ok(Done::Wrote)
        }
        Step::Take => {
            if !quiet() {
                return Ok(Done::Nothing);
            }
            let f = match setup_file::read_file(path) {
                Ok(f) => f,
                Err(LoadError::NotASetup) => return Ok(Done::Nothing),
                Err(LoadError::Failed(e)) => return Err(e),
            };
            let revision = f.revision.clone();
            let first = s.seen.is_none();
            let o = setup_file::ready(db, f, dir, !first).map_err(|e| format!("{e:?}"))?;
            std::fs::write(dir.join(ORIGIN), serde_json::to_string(&o).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
            (s.seen, s.mark, s.at) = (Some(revision), None, chrono::Utc::now().timestamp());
            s.save(db)?;
            Ok(Done::Restart)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::setup_file::tests::{Laptop, laptop_folders, tower};
    use super::super::setup_file::{Here, adapt};
    use super::*;
    use serde_json::json;

    #[test]
    fn each_side_knows_its_turn() {
        let s = |mode, seen: Option<&str>, mark: Option<&str>| Sync { mode, seen: seen.map(Into::into), mark: mark.map(Into::into), at: 0 };
        use Mode::*;
        assert_eq!(decide(&s(Main, None, None), "a", None), Step::Write, "the main PC starts it");
        assert_eq!(decide(&s(Other, None, None), "a", None), Step::Wait);
        assert_eq!(decide(&s(Other, None, None), "a", Some("1")), Step::Take);
        assert_eq!(decide(&s(Main, None, None), "a", Some("1")), Step::Write);
        assert_eq!(decide(&s(Other, Some("1"), None), "b", Some("1")), Step::Mark, "just taken");
        assert_eq!(decide(&s(Other, Some("1"), Some("b")), "b", Some("1")), Step::Nothing);
        for m in [Main, Other] {
            assert_eq!(decide(&s(m, Some("1"), Some("b")), "c", Some("1")), Step::Write, "changed here");
            assert_eq!(decide(&s(m, Some("1"), Some("b")), "b", Some("2")), Step::Take, "changed there");
        }
        assert_eq!(decide(&s(Main, Some("1"), Some("b")), "c", Some("2")), Step::Write, "both: the main PC wins");
        assert_eq!(decide(&s(Other, Some("1"), Some("b")), "c", Some("2")), Step::Take);
    }

    /// The tower: everything it wrote is there.
    struct Tower;
    impl Here for Tower {
        fn exists(&self, _: &str) -> bool {
            true
        }
        fn by_name(&self, _: &str) -> Option<String> {
            None
        }
        fn exe(&self, _: &str) -> Option<String> {
            None
        }
        fn on_screen(&self, at: (i32, i32)) -> (i32, i32) {
            at
        }
    }

    fn pins(f: &std::collections::BTreeMap<String, String>) -> Vec<String> {
        let v: Value = serde_json::from_str(&f["pinned_apps"]).unwrap();
        v.as_array().unwrap().iter().map(|p| p["target"].as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn a_change_on_the_laptop_loses_nothing_of_the_tower() {
        let sent = tower();
        let (before, sent_kv) = (pins(&sent.kv), sent.kv.clone());
        let tower_folders = sent.folders.clone();
        let (got, o) = adapt(sent, &laptop_folders(), &Laptop, &json!({}));
        assert_eq!(pins(&got.kv).len(), 4, "Wallpaper Engine is not on the laptop");
        // On the laptop: an app pinned at the end, WhatsApp unpinned; nothing else.
        let mut kv = got.kv.clone();
        let mut list: Vec<Value> = serde_json::from_str(&kv["pinned_apps"]).unwrap();
        list.retain(|p| p["name"] != "WhatsApp");
        list.push(json!({ "target": r"C:\Users\ana\AppData\Roaming\Menu\Nueva.lnk", "name": "Nueva", "iconKey": "n", "exe": null }));
        kv.insert("pinned_apps".into(), Value::Array(list).to_string());
        let laptop = SetupFile { kind: tower().kind, format: 1, folders: laptop_folders(), kv, notes: got.notes.clone(), ..Default::default() };
        let back = adapt(restore(laptop, &o), &tower_folders, &Tower, &json!({})).0;
        let mut want = before;
        want.retain(|t| !t.contains("Wsp"));
        want.push(r"C:\Users\USUARIO\AppData\Roaming\Menu\Nueva.lnk".into());
        assert_eq!(pins(&back.kv), want, "Spotify where it was, Wallpaper Engine in its place");
        let json = |s: &str| serde_json::from_str::<Value>(s).unwrap();
        for k in ["pinned_widgets", "launcher_apps", "profiles", "layout"] {
            assert_eq!(json(&back.kv[k]), json(&sent_kv[k]), "{k}");
        }
        assert_eq!(json(&back.kv["settings"])["appOrder"], json(&sent_kv["settings"])["appOrder"]);
        assert!(back.notes["folder:f1"].contains(r"Roaming\\Spotify\\Spotify.exe"));
    }

    #[test]
    fn two_pcs_follow_each_other() {
        let root = std::env::temp_dir().join(format!("lucent-sync-{}", std::process::id()));
        let (a_dir, b_dir, file) = (root.join("a"), root.join("b"), root.join("cloud").join("setup.json"));
        for d in [&a_dir, &b_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let (a, b) = (Db::open_file(&a_dir.join("t.db")).unwrap(), Db::open_file(&b_dir.join("t.db")).unwrap());
        a.kv_set("settings", r#"{"theme":"black"}"#).unwrap();
        b.kv_set("settings", r#"{"theme":"beige"}"#).unwrap();
        let (mut wa, mut wb) = (Watch::default(), Watch::default());
        let theme = |db: &Db| Settings::load(db).theme;
        let look_a = |w: &mut Watch| look_in(&a, w, &|| true, &file, &a_dir).unwrap();
        let look_b = |w: &mut Watch| look_in(&b, w, &|| true, &file, &b_dir).unwrap();
        assert_eq!(look_a(&mut wa), Done::Nothing, "off");
        set_mode(&b, Mode::Other).unwrap();
        assert_eq!(look_b(&mut wb), Done::Waiting);
        set_mode(&a, Mode::Main).unwrap();
        assert_eq!((look_a(&mut wa), look_a(&mut wa), look_a(&mut wa)), (Done::Nothing, Done::Wrote, Done::Nothing));
        assert_eq!(look_in(&b, &mut wb, &|| false, &file, &b_dir).unwrap(), Done::Nothing, "someone is using the PC");
        assert_eq!(look_b(&mut wb), Done::Restart);
        assert_eq!(theme(&b), "beige", "at the next start");
        setup_file::apply_in(&b, &b_dir);
        assert_eq!(theme(&b), "black");
        assert_eq!((look_b(&mut wb), look_b(&mut wb), look_a(&mut wa)), (Done::Nothing, Done::Nothing, Done::Nothing), "no echo");
        // A change on B comes back to A.
        b.kv_set("settings", r#"{"theme":"obsidian"}"#).unwrap();
        assert_eq!((look_b(&mut wb), look_b(&mut wb)), (Done::Nothing, Done::Wrote));
        assert_eq!(look_a(&mut wa), Done::Restart);
        setup_file::apply_in(&a, &a_dir);
        assert_eq!(theme(&a), "obsidian");
        assert_eq!((look_a(&mut wa), look_a(&mut wa), look_b(&mut wb)), (Done::Nothing, Done::Nothing, Done::Nothing));
        // Half a file: left alone.
        std::fs::write(&file, "{ half").unwrap();
        assert_eq!((look_a(&mut wa), look_b(&mut wb)), (Done::Nothing, Done::Nothing));
        drop((a, b));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn what_moves_by_itself_is_no_change() {
        let f = |settings: &str, more: &[(&str, &str)]| {
            let mut f = SetupFile::default();
            f.kv.insert("settings".into(), settings.into());
            more.iter().for_each(|(k, v)| drop(f.kv.insert(k.to_string(), v.to_string())));
            fingerprint(&f).unwrap()
        };
        let one = f(r#"{"theme":"black"}"#, &[]);
        let full = serde_json::to_string(&Settings::parse(r#"{"theme":"black"}"#).0).unwrap();
        assert_eq!(one, f(&full, &[("island_pos", "x"), (r"folder_sort:c:\j", "name")]), "written out in full by the app");
        assert_eq!(one, f(r#"{"theme":"black","doNotDisturb":true}"#, &[]));
        assert_ne!(one, f(r#"{"theme":"beige"}"#, &[]));
    }
}
