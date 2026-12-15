//! Updates of this fork's own builds: a manifest shaped like the Tauri updater's `latest.json`, with the installer's
//! SHA-256, read from the fork's releases (`.github/workflows/build.yml` publishes both once every test passed).
//!
//! The builds are not signed: what is trusted is HTTPS and this one repository. So the feed is fixed, an installer from
//! anywhere else is refused (`parse`), and so is one whose SHA-256 differs from the manifest's (`verify`).
//!
//! The caller decides when, restores the taskbar, runs the verified installer and exits (`installer_args`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

/// The manifest: an asset of the latest GitHub release.
pub const FEED: &str = "https://github.com/jAngelpg96/Lucent-Obsidian-C/releases/latest/download/latest.json";
/// Installers come from here and nowhere else.
const DOWNLOADS: &str = "https://github.com/jAngelpg96/Lucent-Obsidian-C/releases/download/";
/// The manifest's platform entry.
const PLATFORM: &str = "windows-x86_64";

/// One release, as the manifest describes it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Release {
    pub version: String,
    pub notes: String,
    pub pub_date: String,
    pub url: String,
    /// Lower-case hex.
    pub sha256: String,
}

/// `latest.json` -> the Windows release. Pure.
pub fn parse(manifest: &str) -> Result<Release, String> {
    let v: Value = serde_json::from_str(manifest).map_err(|e| format!("manifest: {e}"))?;
    let p = &v["platforms"][PLATFORM];
    let text = |x: &Value| x.as_str().unwrap_or_default().trim().to_string();
    let r = Release {
        version: text(&v["version"]).trim_start_matches('v').to_string(),
        notes: text(&v["notes"]),
        pub_date: text(&v["pub_date"]),
        url: text(&p["url"]),
        sha256: text(&p["sha256"]).to_ascii_lowercase(),
    };
    if r.version.is_empty() || r.url.is_empty() || r.sha256.len() != 64 || !r.sha256.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!("manifest: no complete {PLATFORM} entry (version, url, sha256)"));
    }
    if !r.url.starts_with(DOWNLOADS) || r.url.contains("..") {
        return Err(format!("manifest: {} is not one of this repository's releases", r.url));
    }
    Ok(r)
}

/// `major.minor.patch[-pre]` as comparable parts; a pre-release sorts before its release. Pure.
fn key(v: &str) -> Option<(u64, u64, u64, bool, String)> {
    let v = v.trim().trim_start_matches('v');
    let (core, pre) = v.split_once('-').map_or((v, ""), |(c, p)| (c, p));
    let mut it = core.split('.').map(|n| n.parse::<u64>().ok());
    let (a, b, c) = (it.next()??, it.next().unwrap_or(Some(0))?, it.next().unwrap_or(Some(0))?);
    Some((a, b, c, pre.is_empty(), pre.to_string()))
}

/// True when `latest` is a newer version than `current`. Unparsable versions are never newer.
pub fn newer(current: &str, latest: &str) -> bool {
    match (key(current), key(latest)) {
        (Some(c), Some(l)) => l > c,
        _ => false,
    }
}

/// The client for the manifest and the download: a long overall timeout (the shared API client's 20 s would cut a
/// slow download), a short connect timeout.
fn client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .https_only(true)
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(600))
        .user_agent(concat!("LucentObsidian/", env!("CARGO_PKG_VERSION"), " (Windows)"))
        .build()
        .map_err(|e| e.to_string())
}

/// Why a check found nothing to install.
#[derive(Debug, PartialEq)]
pub enum CheckError {
    /// The manifest does not exist (404): no native release was published yet.
    NoRelease,
    Failed(String),
}

/// Reads the manifest. `Ok(None)`: `current` is the latest version.
pub async fn check(current: &str) -> Result<Option<Release>, CheckError> {
    let resp = client().map_err(CheckError::Failed)?.get(FEED).send().await.map_err(|e| CheckError::Failed(e.to_string()))?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(CheckError::NoRelease);
    }
    let resp = resp.error_for_status().map_err(|e| CheckError::Failed(e.to_string()))?;
    let text = resp.text().await.map_err(|e| CheckError::Failed(e.to_string()))?;
    let r = parse(&text).map_err(CheckError::Failed)?;
    Ok(newer(current, &r.version).then_some(r))
}

/// `%TEMP%\LucentObsidian_<version>_x64-setup.exe`.
pub fn download_path(version: &str) -> PathBuf {
    let safe: String = version.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-')).collect();
    std::env::temp_dir().join(format!("LucentObsidian_{safe}_x64-setup.exe"))
}

/// Downloads the installer, reporting `(received, total)` as it comes, then checks its SHA-256. The file is written only
/// once it matches; a failed check leaves nothing on disk.
pub async fn download(r: &Release, progress: impl Fn(u64, Option<u64>)) -> Result<PathBuf, String> {
    let mut resp = client()?.get(&r.url).send().await.map_err(|e| e.to_string())?.error_for_status().map_err(|e| e.to_string())?;
    let total = resp.content_length();
    let mut bytes = Vec::with_capacity(total.unwrap_or(0).min(256 << 20) as usize);
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        bytes.extend_from_slice(&chunk);
        progress(bytes.len() as u64, total);
    }
    verify(&bytes, r)?;
    let path = download_path(&r.version);
    std::fs::write(&path, &bytes).map_err(|e| e.to_string())?;
    Ok(path)
}

/// SHA-256 of `bytes` against the release. Pure apart from the hash provider.
pub fn verify(bytes: &[u8], r: &Release) -> Result<(), String> {
    let hash = hex(&sha256(bytes)?);
    if hash != r.sha256 {
        return Err(format!("SHA-256 mismatch: got {hash}, the manifest says {}", r.sha256));
    }
    Ok(())
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// SHA-256 with Windows CNG (BCrypt*: Vista+, no new crate; BCryptHash itself is Windows 10 only).
pub fn sha256(data: &[u8]) -> Result<[u8; 32], String> {
    use windows::Win32::Security::Cryptography::{
        BCRYPT_ALG_HANDLE, BCRYPT_HASH_HANDLE, BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS, BCRYPT_SHA256_ALGORITHM, BCryptCloseAlgorithmProvider,
        BCryptCreateHash, BCryptDestroyHash, BCryptFinishHash, BCryptHashData, BCryptOpenAlgorithmProvider,
    };
    let mut out = [0u8; 32];
    unsafe {
        let mut alg = BCRYPT_ALG_HANDLE::default();
        BCryptOpenAlgorithmProvider(&mut alg, BCRYPT_SHA256_ALGORITHM, None, BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS(0)).ok().map_err(|e| e.to_string())?;
        let mut h = BCRYPT_HASH_HANDLE::default();
        let r = (|| {
            BCryptCreateHash(alg, &mut h, None, None, 0).ok()?;
            for chunk in data.chunks(u32::MAX as usize) {
                BCryptHashData(h, chunk, 0).ok()?;
            }
            BCryptFinishHash(h, &mut out, 0).ok()
        })();
        if !h.is_invalid() {
            let _ = BCryptDestroyHash(h);
        }
        let _ = BCryptCloseAlgorithmProvider(alg, 0);
        r.map_err(|e| e.to_string())?;
    }
    Ok(out)
}

/// The installer's command line for an update: silent, then it starts the new version (`/RELAUNCH`, read by
/// packaging/nsis/installer.nsi).
pub fn installer_args() -> [&'static str; 2] {
    ["/S", "/RELAUNCH"]
}

/// Starts the verified installer, detached. The caller has already restored the taskbar and released the mutex,
/// and exits right after.
pub fn launch_installer(path: &Path) -> Result<(), String> {
    std::process::Command::new(path).args(installer_args()).spawn().map(|_| ()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    #[test]
    fn versions_compare_by_number_and_pre_releases_come_first() {
        assert!(newer("0.1.0", "0.1.1"));
        assert!(newer("0.9.9", "0.10.0"));
        // This fork: upstream patch x 1000 + build number.
        assert!(newer("3.0.17", "3.0.17004") && newer("3.0.17004", "3.0.17005") && newer("3.0.17120", "3.0.18121"));
        assert!(newer("v1.2.3", "2.0"));
        assert!(newer("1.0.0-beta.2", "1.0.0"));
        assert!(!newer("1.0.0", "1.0.0-rc.1"));
        assert!(!newer("1.0.0", "1.0.0"));
        assert!(!newer("1.0.1", "1.0.0"));
        assert!(!newer("1.0.0", "garbage"));
    }

    #[test]
    fn the_manifest_needs_a_complete_windows_entry() {
        let ok = format!(r#"{{"version":"v0.2.0","notes":"Faster","pub_date":"2026-12-06T10:00:00Z","platforms":{{"windows-x86_64":{{"url":"https://github.com/jAngelpg96/Lucent-Obsidian-C/releases/download/v0.2.0/LucentObsidian_0.2.0_x64-setup.exe","sha256":"{}"}}}}}}"#, SHA.to_uppercase());
        let r = parse(&ok).unwrap();
        assert_eq!((r.version.as_str(), r.notes.as_str(), r.sha256.as_str()), ("0.2.0", "Faster", SHA));
        assert!(parse(r#"{"version":"0.2.0","platforms":{"windows-x86_64":{"url":"u"}}}"#).is_err());
        assert!(parse(r#"{"version":"0.2.0","platforms":{"darwin-aarch64":{"url":"u","sha256":"00"}}}"#).is_err());
        // Another repository, plain HTTP, a look-alike host or a path that climbs out: refused whatever the hash says.
        for url in ["https://github.com/other/Lucent-Obsidian-C/releases/download/v1/a.exe", "http://github.com/jAngelpg96/Lucent-Obsidian-C/releases/download/v1/a.exe", "https://github.com.evil.com/jAngelpg96/Lucent-Obsidian-C/releases/download/v1/a.exe", "https://github.com/jAngelpg96/Lucent-Obsidian-C/releases/download/../../../../other/a.exe"] {
            let m = serde_json::json!({ "version": "9.0.0", "platforms": { "windows-x86_64": { "url": url, "sha256": SHA } } }).to_string();
            assert!(parse(&m).unwrap_err().contains("not one of"), "{url}");
        }
        assert!(parse("not json").is_err());
    }

    #[test]
    fn sha256_matches_the_known_vectors() {
        assert_eq!(hex(&sha256(b"").unwrap()), SHA);
        assert_eq!(hex(&sha256(b"abc").unwrap()), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn a_wrong_hash_is_refused() {
        let r = Release { version: "1.0.0".into(), notes: String::new(), pub_date: String::new(), url: String::new(), sha256: SHA.into() };
        assert!(verify(b"tampered", &r).unwrap_err().starts_with("SHA-256 mismatch"));
        assert!(verify(b"", &r).is_ok());
    }

    #[test]
    fn downloads_are_named_after_the_installer() {
        assert!(download_path("0.2.0").ends_with("LucentObsidian_0.2.0_x64-setup.exe"));
        assert!(download_path("..\\..\\evil").ends_with("LucentObsidian_....evil_x64-setup.exe"));
    }
}
