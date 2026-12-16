//! « Copy your setup » (Settings › Advanced): the dialogs, toasts and restart around `lucent_core::storage::setup_file`.

use std::path::Path;

use lucent_core::events::Sink;
use lucent_core::host::HostRef;
use lucent_core::i18n::{Lang, ui, ui_fill};
use lucent_core::storage::setup_file::{self, LoadError};
use lucent_core::storage::setup_sync::{self, Done, Mode, Sync, Watch};
use parking_lot::Mutex;
use serde_json::json;

fn toast(title: &str, subtitle: &str, kind: &str) -> serde_json::Value {
    json!({ "id": "setup", "kind": kind, "title": title, "subtitle": subtitle, "durationMs": 12000 })
}

/// Windows' Save dialog over Settings, then the setup written there.
pub fn save(host: &HostRef, owner: isize, lang: Lang) -> Result<(), String> {
    let name = format!("lucent-{}.json", chrono::Local::now().format("%Y-%m-%d"));
    let Some(path) = crate::overlay::pick_save(owner, ui(lang, "setup.title"), &name)? else { return Ok(()) };
    setup_file::save(host.db(), &path)?;
    host.emit("toast", toast(ui(lang, "setup.saved"), &path.to_string_lossy(), "success"));
    Ok(())
}

/// Windows' Open dialog over Settings, then that setup.
pub fn load(host: &HostRef, owner: isize, lang: Lang) -> Result<(), String> {
    match crate::overlay::pick_json(owner, ui(lang, "setup.title"))? {
        Some(path) => load_from(host, &path, lang),
        None => Ok(()),
    }
}

/// The setup before the last load (itself kept the same way: a second press comes back).
pub fn undo(host: &HostRef, lang: Lang) -> Result<(), String> {
    load_from(host, &setup_file::backup_path(), lang)
}

/// Readies the setup in `path`, then starts Lucent again: the new copy closes this one and writes it in.
fn load_from(host: &HostRef, path: &Path, lang: Lang) -> Result<(), String> {
    match setup_file::load(host.db(), path) {
        Ok(()) => {}
        Err(LoadError::NotASetup) => {
            host.emit("toast", toast(ui(lang, "setup.invalid"), &path.to_string_lossy(), "warning"));
            return Ok(());
        }
        Err(LoadError::Failed(e)) => return Err(e),
    }
    restart()
}

fn restart() -> Result<(), String> {
    lucent_core::win32::exit_log("lucent-obsidian: restarting with a loaded setup");
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    std::process::Command::new(exe).arg(crate::RESTART_FLAG).spawn().map(drop).map_err(|e| e.to_string())
}

/// What Settings shows of the sync: this PC's role and how it goes.
static SYNC: Mutex<(Mode, SyncState)> = Mutex::new((Mode::Off, SyncState::Off));

#[derive(Clone, Copy, PartialEq)]
enum SyncState {
    Off,
    NoOneDrive,
    Waiting,
    /// In step since (Unix s); 0: not yet.
    Since(i64),
}

pub fn sync_mode() -> Mode {
    SYNC.lock().0
}

pub fn sync_line(lang: Lang) -> String {
    match SYNC.lock().1 {
        SyncState::Off | SyncState::Since(0) => String::new(),
        SyncState::NoOneDrive => ui(lang, "setup.noOneDrive").into(),
        SyncState::Waiting => ui(lang, "setup.waiting").into(),
        SyncState::Since(t) => {
            let at = chrono::DateTime::from_timestamp(t, 0).map(|d| d.with_timezone(&chrono::Local).format("%d/%m %H:%M").to_string()).unwrap_or_default();
            ui_fill(lang, "setup.lastSync", &[("time", &at)])
        }
    }
}

pub fn set_sync(host: &HostRef, mode: Mode) -> Result<(), String> {
    setup_sync::set_mode(host.db(), mode)?;
    *SYNC.lock() = (mode, if mode == Mode::Off { SyncState::Off } else { SyncState::Since(0) });
    Ok(())
}

/// Keeps this PC in step with the others, when Settings says so. One thread, a look every few seconds.
pub fn watch_sync(host: HostRef) {
    let _ = std::thread::Builder::new().name("lucent-sync".into()).spawn(move || {
        SYNC.lock().0 = Sync::load(host.db()).mode;
        // The start settles first (pins repaired, folders read): that is not a change to share.
        std::thread::sleep(std::time::Duration::from_secs(30));
        let mut w = Watch::default();
        let mut told = String::new();
        loop {
            if sync_mode() != Mode::Off {
                let r = setup_sync::look(host.db(), &mut w, &crate::update::quiet);
                let state = match &r {
                    _ if setup_sync::shared_file().is_none() => SyncState::NoOneDrive,
                    Ok(Done::Waiting) => SyncState::Waiting,
                    _ => SyncState::Since(Sync::load(host.db()).at),
                };
                let mut s = SYNC.lock();
                if s.0 != Mode::Off {
                    s.1 = state;
                }
                drop(s);
                match r {
                    Ok(Done::Restart) => {
                        if let Err(e) = restart() {
                            lucent_core::diagnostics::note("sync", "error", &e);
                        }
                        // The new copy closes this one.
                        return;
                    }
                    Err(e) if e != told => {
                        lucent_core::diagnostics::note("sync", "error", &e);
                        told = e;
                    }
                    _ => {}
                }
            }
            std::thread::sleep(std::time::Duration::from_secs(10));
        }
    });
}

/// After the start that wrote a setup in: says so, once the bars are up, with the apps this PC does not have.
pub fn announce(sink: &Sink, lang: Lang, missing: Vec<String>) {
    let sink = sink.clone();
    let _ = std::thread::Builder::new().name("lucent-setup".into()).spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(3));
        let sub = if missing.is_empty() { String::new() } else { ui_fill(lang, "setup.missing", &[("apps", &missing.join(", "))]) };
        sink.emit("toast", toast(ui(lang, "setup.loaded"), &sub, if missing.is_empty() { "success" } else { "warning" }));
    });
}
