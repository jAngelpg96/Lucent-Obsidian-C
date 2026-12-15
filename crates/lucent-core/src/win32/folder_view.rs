//! What a folder pinned to the bar holds, in the order Explorer shows it. Explorer keeps a folder's sort to itself, so it
//! is read from a window open on that folder and remembered (`folder_sort:<path>`); by name, as Explorer starts, until then.

use std::cmp::Ordering;
use std::os::windows::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant};

use serde::Serialize;
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IServiceProvider};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Shell::{IFolderView2, IPersistFolder2, IShellBrowser, IShellWindows, SHGetPathFromIDListW, SID_STopLevelBrowser, SORT_ASCENDING, SORTCOLUMN, ShellWindows, StrCmpLogicalW};
use windows::core::{GUID, Interface, PCWSTR};

use super::{from_wide, wide};
use crate::storage::db::Db;

/// More than this is not a dropdown any more.
const MAX_ITEMS: usize = 300;
const HIDDEN_OR_SYSTEM: u32 = 0x2 | 0x4;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Item {
    pub name: String,
    pub path: String,
    pub dir: bool,
    #[serde(skip)]
    facts: Facts,
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Facts {
    modified: u64,
    created: u64,
    size: u64,
    ext: String,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum By {
    Name,
    Modified,
    Created,
    Size,
    Type,
}

/// Explorer's sort of one folder: the column and its direction.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sort {
    pub by: By,
    pub descending: bool,
}

const BY_NAME: Sort = Sort { by: By::Name, descending: false };

impl Sort {
    fn code(self) -> String {
        let by = match self.by {
            By::Name => "name",
            By::Modified => "modified",
            By::Created => "created",
            By::Size => "size",
            By::Type => "type",
        };
        format!("{by}{}", if self.descending { "-" } else { "+" })
    }

    fn parse(s: &str) -> Option<Sort> {
        let (by, descending) = match s.strip_suffix('-') {
            Some(by) => (by, true),
            None => (s.strip_suffix('+')?, false),
        };
        let by = match by {
            "name" => By::Name,
            "modified" => By::Modified,
            "created" => By::Created,
            "size" => By::Size,
            "type" => By::Type,
            _ => return None,
        };
        Some(Sort { by, descending })
    }
}

/// Explorer's own comparison: « 2 » before « 10 », whatever the case.
fn natural(a: &str, b: &str) -> Ordering {
    let (a, b) = (wide(a), wide(b));
    unsafe { StrCmpLogicalW(PCWSTR(a.as_ptr()), PCWSTR(b.as_ptr())) }.cmp(&0)
}

fn order(items: &mut [Item], sort: Sort) {
    items.sort_by(|a, b| {
        let turn = |o: Ordering| if sort.descending { o.reverse() } else { o };
        // Folders come first; by name they follow the direction, as in Explorer.
        let dirs = b.dir.cmp(&a.dir);
        let dirs = if sort.by == By::Name { turn(dirs) } else { dirs };
        let (x, y) = (&a.facts, &b.facts);
        let column = match sort.by {
            By::Name => natural(&a.name, &b.name),
            By::Modified => x.modified.cmp(&y.modified),
            By::Created => x.created.cmp(&y.created),
            By::Size => x.size.cmp(&y.size),
            By::Type => natural(&x.ext, &y.ext),
        };
        dirs.then(turn(column)).then_with(|| natural(&a.name, &b.name))
    });
}

/// The name Explorer shows: no extension on what one launches.
fn shown_name(file: &str, dir: bool) -> String {
    match file.rsplit_once('.') {
        Some((stem, ext)) if !dir && !stem.is_empty() && ["lnk", "url", "exe"].iter().any(|e| ext.eq_ignore_ascii_case(e)) => stem.to_string(),
        _ => file.to_string(),
    }
}

fn read(folder: &Path) -> Result<Vec<Item>, String> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(folder).map_err(|e| e.to_string())?.flatten() {
        let Ok(meta) = e.metadata() else { continue };
        // desktop.ini and whatever else Explorer does not show.
        if meta.file_attributes() & HIDDEN_OR_SYSTEM != 0 {
            continue;
        }
        let file = e.file_name().to_string_lossy().into_owned();
        // A shortcut or a junction to a folder is opened, not listed: only real folders count as one.
        let dir = meta.is_dir();
        let ext = if dir { String::new() } else { Path::new(&file).extension().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default() };
        out.push(Item { name: shown_name(&file, dir), path: e.path().to_string_lossy().into_owned(), dir, facts: Facts { modified: meta.last_write_time(), created: meta.creation_time(), size: meta.file_size(), ext } });
    }
    Ok(out)
}

fn key(folder: &str) -> String {
    format!("folder_sort:{}", folder.trim_end_matches('\\').to_lowercase())
}

/// The folder's items as Explorer orders them. Any thread but the UI's (disk, and Explorer answers for its windows).
pub fn list(db: &Db, folder: &str) -> Result<Vec<Item>, String> {
    let mut items = read(Path::new(folder))?;
    order(&mut items, learn(db, folder).or_else(|| Sort::parse(&db.kv_get(&key(folder))?)).unwrap_or(BY_NAME));
    items.truncate(MAX_ITEMS);
    Ok(items)
}

/// The sort of an Explorer window open on `folder`, remembered; None when there is none.
fn learn(db: &Db, folder: &str) -> Option<Sort> {
    let sort = explorer_sort(folder)?;
    if db.kv_get(&key(folder)).as_deref() != Some(sort.code().as_str()) {
        let _ = db.kv_set(&key(folder), &sort.code());
    }
    Some(sort)
}

/// After the folder was opened from the bar: a new sort picked in that window is remembered, until it closes.
pub fn follow(db: &Db, folder: &str) {
    let start = Instant::now();
    let mut seen = false;
    while start.elapsed() < Duration::from_secs(30 * 60) {
        std::thread::sleep(Duration::from_secs(2));
        match learn(db, folder) {
            Some(_) => seen = true,
            None if seen || start.elapsed() > Duration::from_secs(20) => return,
            None => {}
        }
    }
}

const STORAGE: GUID = GUID::from_u128(0xB725F130_47EF_101A_A5F1_02608C9EEBAC);

fn column(k: &PROPERTYKEY) -> Option<By> {
    (k.fmtid == STORAGE).then_some(match k.pid {
        10 => By::Name,
        14 => By::Modified,
        15 => By::Created,
        12 => By::Size,
        4 => By::Type,
        _ => return None,
    })
}

fn explorer_sort(folder: &str) -> Option<Sort> {
    let view = explorer_view(folder)?;
    let mut columns = [SORTCOLUMN::default()];
    unsafe { view.GetSortColumns(&mut columns) }.ok()?;
    Some(Sort { by: column(&columns[0].propkey)?, descending: columns[0].direction != SORT_ASCENDING })
}

/// The view of an Explorer window (or tab) that shows `folder`. On a thread with COM (`with_thread`).
fn explorer_view(folder: &str) -> Option<IFolderView2> {
    let wanted = folder.trim_end_matches('\\');
    unsafe {
        let windows: IShellWindows = CoCreateInstance(&ShellWindows, None, CLSCTX_ALL).ok()?;
        (0..windows.Count().ok()?).find_map(|i| {
            let browser: IShellBrowser = windows.Item(&VARIANT::from(i)).ok()?.cast::<IServiceProvider>().ok()?.QueryService(&SID_STopLevelBrowser).ok()?;
            let view: IFolderView2 = browser.QueryActiveShellView().ok()?.cast().ok()?;
            let shown: IPersistFolder2 = view.GetFolder().ok()?;
            let pidl = shown.GetCurFolder().ok()?;
            let mut buf = [0u16; 260];
            let ok = SHGetPathFromIDListW(pidl, &mut buf).as_bool();
            CoTaskMemFree(Some(pidl as *const _));
            let len = buf.iter().position(|c| *c == 0).unwrap_or(0);
            (ok && from_wide(&buf[..len]).trim_end_matches('\\').eq_ignore_ascii_case(wanted)).then_some(view)
        })
    }
}

/// `f` on a thread of its own with COM set up, as `list` and `follow` need.
pub fn with_thread(f: impl FnOnce() + Send + 'static) {
    let _ = std::thread::Builder::new().name("lucent-folder".into()).spawn(move || unsafe {
        let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        f();
        if com.is_ok() {
            CoUninitialize();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(name: &str, dir: bool, modified: u64, ext: &str) -> Item {
        Item { name: name.into(), path: name.into(), dir, facts: Facts { modified, created: 0, size: 0, ext: ext.into() } }
    }

    fn names(mut v: Vec<Item>, by: By, descending: bool) -> Vec<String> {
        order(&mut v, Sort { by, descending });
        v.into_iter().map(|i| i.name).collect()
    }

    #[test]
    fn items_come_in_explorers_order() {
        let v = || vec![item("Portal 10", false, 5, "url"), item("hades", false, 9, "lnk"), item("Portal 2", false, 7, "url"), item("Emuladores", true, 1, "")];
        assert_eq!(names(v(), By::Name, false), ["Emuladores", "hades", "Portal 2", "Portal 10"]);
        assert_eq!(names(v(), By::Name, true), ["Portal 10", "Portal 2", "hades", "Emuladores"]);
        assert_eq!(names(v(), By::Modified, true), ["Emuladores", "hades", "Portal 2", "Portal 10"]);
        assert_eq!(names(v(), By::Type, false), ["Emuladores", "hades", "Portal 2", "Portal 10"]);
    }

    #[test]
    fn a_sort_round_trips_and_names_lose_launch_extensions_only() {
        for by in [By::Name, By::Modified, By::Created, By::Size, By::Type] {
            for descending in [false, true] {
                let s = Sort { by, descending };
                assert_eq!(Sort::parse(&s.code()), Some(s));
            }
        }
        assert_eq!((Sort::parse(""), Sort::parse("name"), Sort::parse("x+")), (None, None, None));
        assert_eq!(shown_name("Half-Life 2.lnk", false), "Half-Life 2");
        assert_eq!((shown_name("notas.txt", false), shown_name("v1.exe", true)), ("notas.txt".to_string(), "v1.exe".to_string()));
    }

    #[test]
    fn hidden_files_stay_out() {
        let dir = std::env::temp_dir().join(format!("lucent-folder-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Sub")).unwrap();
        std::fs::write(dir.join("Game.url"), "").unwrap();
        std::fs::write(dir.join("desktop.ini"), "").unwrap();
        let w = wide(&dir.join("desktop.ini").to_string_lossy());
        unsafe { windows::Win32::Storage::FileSystem::SetFileAttributesW(PCWSTR(w.as_ptr()), windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN) }.unwrap();
        let mut items = read(&dir).unwrap();
        order(&mut items, BY_NAME);
        assert_eq!(items.iter().map(|i| (i.name.as_str(), i.dir)).collect::<Vec<_>>(), [("Sub", true), ("Game", false)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A real Explorer window, sorted by date: `cargo test -p lucent-core live_explorer_sort -- --ignored`.
    #[test]
    #[ignore]
    fn live_explorer_sort_is_read_from_its_window() {
        let dir = std::env::temp_dir().join("lucent-live-sort");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.canonicalize().unwrap().to_string_lossy().trim_start_matches(r"\\?\").to_string();
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        std::process::Command::new("explorer.exe").arg(&path).spawn().unwrap();
        let view = (0..60).find_map(|_| {
            std::thread::sleep(Duration::from_millis(500));
            explorer_view(&path)
        });
        let view = view.expect("the window is found");
        let by_date = [SORTCOLUMN { propkey: PROPERTYKEY { fmtid: STORAGE, pid: 14 }, direction: windows::Win32::UI::Shell::SORT_DESCENDING }];
        unsafe { view.SetSortColumns(&by_date) }.unwrap();
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(explorer_sort(&path), Some(Sort { by: By::Modified, descending: true }));
    }
}
