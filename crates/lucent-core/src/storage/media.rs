//! « Cadre image » files: GIF / PNG / JPEG / WebP the user picked, copied into
//! `%APPDATA%\lucent\widget_media\` and served read-only as `wgmedia://localhost/<name>`
//! (SQLite only keeps the file name, never the bytes).

use std::path::PathBuf;

use super::db::data_dir;

/// Larger files are refused: an animated wallpaper-sized GIF in a 46 px tile is wasted RAM.
pub const MAX_BYTES: usize = 25 * 1024 * 1024;

fn dir() -> PathBuf {
    data_dir().join("widget_media")
}

pub fn content_type(ext: &str) -> Option<&'static str> {
    match ext {
        "gif" => Some("image/gif"),
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// A name this module created: `frame-<digits>.<known ext>`, so no path can leave the folder.
pub fn valid_name(name: &str) -> bool {
    let Some((stem, ext)) = name.rsplit_once('.') else { return false };
    content_type(ext).is_some() && stem.strip_prefix("frame-").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// The bytes really are the image type the extension claims (magic numbers).
pub fn matches_magic(ext: &str, bytes: &[u8]) -> bool {
    match ext {
        "gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "png" => bytes.starts_with(&[0x89, b'P', b'N', b'G']),
        "jpg" | "jpeg" => bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
        "webp" => bytes.len() > 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        _ => false,
    }
}

/// Store an uploaded image; returns its file name. `replace` (the previous file) is deleted.
pub fn save(ext: &str, bytes: &[u8], replace: Option<&str>) -> Result<String, String> {
    let ext = ext.to_ascii_lowercase();
    if content_type(&ext).is_none() {
        return Err("only GIF, PNG, JPG and WebP images are supported".into());
    }
    if bytes.len() > MAX_BYTES {
        return Err(format!("the image is larger than {} MB", MAX_BYTES / 1024 / 1024));
    }
    if !matches_magic(&ext, bytes) {
        return Err("this file is not a valid image".into());
    }
    std::fs::create_dir_all(dir()).map_err(|e| e.to_string())?;
    let name = format!("frame-{}.{ext}", chrono::Utc::now().timestamp_micros());
    std::fs::write(dir().join(&name), bytes).map_err(|e| e.to_string())?;
    if let Some(old) = replace {
        delete(old);
    }
    Ok(name)
}

/// A picture brought by a setup file, under the name that setup uses.
pub fn put(name: &str, bytes: &[u8]) -> Result<(), String> {
    let ext = name.rsplit_once('.').map_or("", |(_, e)| e);
    if !valid_name(name) || bytes.len() > MAX_BYTES || !matches_magic(ext, bytes) {
        return Err("this file is not a valid image".into());
    }
    std::fs::create_dir_all(dir()).and_then(|()| std::fs::write(dir().join(name), bytes)).map_err(|e| e.to_string())
}

pub fn delete(name: &str) {
    if valid_name(name) {
        let _ = std::fs::remove_file(dir().join(name));
    }
}

/// `wgmedia://localhost/<name>` -> the file's bytes and content type, read from disk on each request (the
/// webview caches it). `None`: not one of our file names, or missing.
pub fn read(path: &str) -> Option<(Vec<u8>, &'static str)> {
    let name = path.trim_start_matches('/');
    let bytes = valid_name(name).then(|| std::fs::read(dir().join(name)).ok()).flatten()?;
    Some((bytes, content_type(name.rsplit_once('.').map(|(_, e)| e).unwrap_or("")).unwrap_or("application/octet-stream")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_our_own_file_names_are_served() {
        assert!(valid_name("frame-1764512345678901.gif"));
        assert!(valid_name("frame-1.webp"));
        for bad in ["../lucent.db", "frame-1.exe", "frame-.gif", "frame-1/../x.gif", "x.gif", "frame-12a.png", r"..\frame-1.gif"] {
            assert!(!valid_name(bad), "{bad}");
        }
        assert!(read("/../lucent.db").is_none());
    }

    #[test]
    fn uploads_must_be_real_images_of_the_claimed_type() {
        assert!(matches_magic("gif", b"GIF89a....."));
        assert!(matches_magic("webp", b"RIFF\0\0\0\0WEBPVP8 "));
        assert!(!matches_magic("png", b"GIF89a"));
        assert!(save("exe", b"MZ", None).is_err());
        assert!(save("png", b"not a png", None).is_err());
        assert!(save("gif", &vec![0u8; MAX_BYTES + 1], None).is_err());
    }
}
