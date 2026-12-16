//! Settings › About › Updates: one check or download at a time, checked at start and every 30 minutes (`watch`) and on
//! demand, every state published as the `update` topic:
//! `checking` → `latest` | `no-release` | `error` | `available` → `downloading` → `verified` | `failed`.
//! Installing is the app's job (`Do::Install`): taskbar back, mutex released, installer started, exit.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use lucent_core::diagnostics;
use lucent_core::host::HostRef;
use lucent_core::updater::{self, CheckError, Release};
use parking_lot::Mutex;
use serde_json::{Value, json};

/// The release the last check found: what « Download » fetches.
static FOUND: Mutex<Option<Release>> = Mutex::new(None);
static BUSY: AtomicBool = AtomicBool::new(false);
/// « Update now » (Start menu): install as soon as the download is verified.
static INSTALL_WHEN_READY: AtomicBool = AtomicBool::new(false);

const CHECK_EVERY: Duration = Duration::from_secs(30 * 60);
/// The mouse and keyboard rest this long before an update restarts the bar.
const REST_MS: u32 = 15_000;
/// The last version installed by itself: one whose installer did not take is not tried again at every start.
const TRIED: &str = "update_tried";

/// Checks shortly after the start, then every 30 minutes; what it finds installs itself at a quiet moment.
pub async fn watch(host: HostRef) {
    tokio::time::sleep(Duration::from_secs(20)).await;
    loop {
        check(host.clone()).await;
        let found = FOUND.lock().clone();
        if let Some(rel) = found {
            if host.db().kv_get(TRIED).as_deref() != Some(rel.version.as_str()) {
                install_quietly(&host, &rel).await;
            }
        }
        tokio::time::sleep(CHECK_EVERY).await;
    }
}

async fn install_quietly(host: &HostRef, rel: &Release) {
    wait_for_quiet().await;
    let Some(path) = download(host.clone()).await else { return };
    wait_for_quiet().await;
    // Not noted, not installed: it could come back at every start.
    if let Err(e) = host.db().kv_set(TRIED, &rel.version) {
        diagnostics::note("updater", "error", &e.to_string());
        return;
    }
    host.emit("update:install", json!(path));
}

async fn wait_for_quiet() {
    while !quiet() {
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
}

/// Nobody is typing or clicking, and no game or fullscreen app is in front.
pub fn quiet() -> bool {
    use lucent_core::win32::dock::{d3d_fullscreen, foreground_info, should_hide_for};
    let fg = foreground_info(unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() });
    let busy = fg.as_ref().is_some_and(|f| f.game || should_hide_for(Some(f), f.monitor, d3d_fullscreen()));
    !busy && lucent_core::win32::screen_time::idle_ms() >= REST_MS
}

/// Download the found update and install it once verified.
pub async fn update_now(host: HostRef) {
    INSTALL_WHEN_READY.store(true, Ordering::SeqCst);
    download(host).await;
}

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The `update` payload of a check's outcome. Pure.
pub fn checked(r: &Result<Option<Release>, CheckError>) -> Value {
    match r {
        Ok(Some(rel)) => json!({ "state": "available", "release": rel }),
        Ok(None) => json!({ "state": "latest" }),
        Err(CheckError::NoRelease) => json!({ "state": "no-release" }),
        Err(CheckError::Failed(e)) => json!({ "state": "error", "error": e }),
    }
}

pub async fn check(host: HostRef) {
    if BUSY.swap(true, Ordering::SeqCst) {
        return;
    }
    host.emit("update", json!({ "state": "checking" }));
    let r = updater::check(VERSION).await;
    if let Ok(Some(rel)) = &r {
        *FOUND.lock() = Some(rel.clone());
    }
    if let Err(CheckError::Failed(e)) = &r {
        diagnostics::note("updater", "error", e);
    }
    BUSY.store(false, Ordering::SeqCst);
    host.emit("update", checked(&r));
}

/// The verified installer, unless it failed, another one runs, or « Update now » already took it.
pub async fn download(host: HostRef) -> Option<std::path::PathBuf> {
    let rel = FOUND.lock().clone()?;
    if BUSY.swap(true, Ordering::SeqCst) {
        return None;
    }
    let last = Mutex::new(Instant::now() - Duration::from_secs(1));
    let r = updater::download(&rel, |got, total| {
        // At most 10 repaints a second, and always the last chunk.
        let mut at = last.lock();
        if at.elapsed() >= Duration::from_millis(100) || Some(got) == total {
            *at = Instant::now();
            host.emit("update", json!({ "state": "downloading", "release": rel, "received": got, "total": total }));
        }
    })
    .await;
    let ready = r.as_ref().ok().cloned();
    let v = match r {
        Ok(path) if INSTALL_WHEN_READY.swap(false, Ordering::SeqCst) => {
            BUSY.store(false, Ordering::SeqCst);
            host.emit("update", json!({ "state": "verified", "release": rel, "path": path }));
            host.emit("update:install", json!(path));
            return None;
        }
        Ok(path) => json!({ "state": "verified", "release": rel, "path": path }),
        Err(e) => {
            INSTALL_WHEN_READY.store(false, Ordering::SeqCst);
            diagnostics::note("updater", "error", &e);
            json!({ "state": "failed", "release": rel, "error": e })
        }
    };
    BUSY.store(false, Ordering::SeqCst);
    host.emit("update", v);
    ready
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_check_outcome_has_its_state() {
        let rel = Release { version: "9.9.9".into(), notes: "n".into(), pub_date: String::new(), url: "u".into(), sha256: "0".repeat(64) };
        assert_eq!(checked(&Ok(Some(rel)))["release"]["version"], "9.9.9");
        assert_eq!(checked(&Ok(None))["state"], "latest");
        assert_eq!(checked(&Err(CheckError::NoRelease))["state"], "no-release");
        assert_eq!(checked(&Err(CheckError::Failed("offline".into())))["error"], "offline");
    }
}
