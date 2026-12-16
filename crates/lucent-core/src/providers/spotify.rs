//! Spotify's Web API, for what Windows' media controls cannot do: the user's playlists, the shuffle, and adding the
//! playing song to the playlist it plays from. The user signs in to an app of their own (Settings › Accounts): its
//! client id is a setting, PKCE needs no client secret, the refresh token is kept by DPAPI (`storage::secrets`) and the
//! access token only in memory. Nothing is asked while no Spotify widget shows.
//!
//! State: the `spotify:web` topic, `{ signedIn, shuffle, smart, context, track, target, saved, playlists, error }`.

use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use parking_lot::Mutex;
use reqwest::{Method, Url};
use serde_json::{Value, json};

use super::api_poller::CLIENT;
use crate::host::HostRef;
use crate::storage::secrets;

const API: &str = "https://api.spotify.com/v1";
const AUTHORIZE: &str = "https://accounts.spotify.com/authorize";
const TOKEN_URL: &str = "https://accounts.spotify.com/api/token";
/// What the user registers in their Spotify app.
pub const REDIRECT: &str = "http://127.0.0.1:43917/callback";
const PORT: u16 = 43917;
pub const REFRESH_TOKEN: &str = "spotify_refresh_token";
const SCOPES: &str = "playlist-read-private playlist-read-collaborative playlist-modify-public playlist-modify-private user-library-read user-library-modify user-read-playback-state user-modify-playback-state user-read-recently-played";
/// How long the browser has to come back.
const SIGN_IN: Duration = Duration::from_secs(5 * 60);
/// Playlists are read again after this long.
const LISTS_FOR: Duration = Duration::from_secs(5 * 60);
/// Largest playlist read to tell whether a song is in it: 100 songs a page.
const MAX_PAGES: usize = 60;

/// Why a call failed, as the widget words it.
#[derive(Debug, Clone, PartialEq)]
pub enum Fail {
    /// Not signed in, or the sign-in was revoked.
    SignedOut,
    /// Spotify plays nowhere.
    NoDevice,
    /// Asked too much: for so many seconds.
    Busy(u64),
    Http(u16, String),
    Network(String),
}

impl Fail {
    pub fn text(&self) -> String {
        match self {
            Fail::SignedOut => "signed out".into(),
            Fail::NoDevice => "no device".into(),
            Fail::Busy(s) => format!("busy for {s} s"),
            Fail::Http(code, m) => format!("{code} {m}"),
            Fail::Network(e) => e.clone(),
        }
    }
}

type R<T> = Result<T, Fail>;

#[derive(Clone, Debug, PartialEq)]
struct Playlist {
    id: String,
    uri: String,
    name: String,
    /// Songs can be added: the user's own, or a collaborative one.
    editable: bool,
    snapshot: String,
    /// Spotify made it (its mixes): its order is part of it.
    by_spotify: bool,
    /// How many songs, when Spotify says.
    songs: Option<u64>,
    /// The address of its small picture.
    cover: Option<String>,
}

/// A playlist's songs at a snapshot.
type Songs = (String, HashSet<String>);

struct State {
    access: Option<(String, Instant)>,
    lists: Option<(Vec<Playlist>, Instant)>,
    songs: BTreeMap<String, Songs>,
    quiet_until: Option<Instant>,
}

static STATE: Mutex<State> = Mutex::new(State { access: None, lists: None, songs: BTreeMap::new(), quiet_until: None });
static SIGN_INS: AtomicU64 = AtomicU64::new(0);
static READS: AtomicU64 = AtomicU64::new(0);

fn forget() {
    let mut s = STATE.lock();
    (s.access, s.lists) = (None, None);
    s.songs.clear();
}

fn client_id(host: &HostRef) -> String {
    host.settings().providers.spotify_client_id.trim().to_string()
}

pub fn signed_in(host: &HostRef) -> bool {
    !client_id(host).is_empty() && secrets::get(host.db(), REFRESH_TOKEN).is_some()
}

// ---------- sign-in ----------

/// URL-safe random text (RFC 7636: 43 to 128 characters).
fn random() -> Result<String, String> {
    use windows::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
    let mut bytes = [0u8; 48];
    unsafe { BCryptGenRandom(None, &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG) }.ok().map_err(|e| e.to_string())?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn challenge(verifier: &str) -> Result<String, String> {
    Ok(URL_SAFE_NO_PAD.encode(crate::updater::sha256(verifier.as_bytes())?))
}

fn authorize_url(client: &str, redirect: &str, state: &str, challenge: &str) -> Result<Url, String> {
    Url::parse_with_params(
        AUTHORIZE,
        [("client_id", client), ("response_type", "code"), ("redirect_uri", redirect), ("scope", SCOPES), ("state", state), ("code_challenge_method", "S256"), ("code_challenge", challenge)],
    )
    .map_err(|e| e.to_string())
}

/// The browser's answer, from a request line (« GET /callback?code=…&state=… HTTP/1.1 »). None: another page
/// (the icon, another program), or an answer to another sign-in.
fn answer(line: &str, state: &str) -> Option<Result<String, String>> {
    let target = line.strip_prefix("GET ")?.split(' ').next()?;
    let url = Url::parse("http://127.0.0.1").ok()?.join(target).ok()?;
    if url.path() != "/callback" {
        return None;
    }
    let get = |k: &str| url.query_pairs().find(|(n, _)| n == k).map(|(_, v)| v.into_owned());
    if get("state").as_deref() != Some(state) {
        return None;
    }
    Some(match get("code") {
        Some(code) => Ok(code),
        None => Err(get("error").unwrap_or_else(|| "no answer".into())),
    })
}

/// What a finished sign-in needs to become a token.
pub struct Grant {
    client: String,
    code: String,
    verifier: String,
    redirect: String,
}

/// Opens Spotify's sign-in page and waits for the browser to come back, with `done` as the page's text. Blocking: on a
/// thread of its own. None: another sign-in replaced it.
pub fn ask(host: &HostRef, done: &str) -> Result<Option<Grant>, String> {
    let client = client_id(host);
    if client.is_empty() {
        return Err("no client ID".into());
    }
    let turn = SIGN_INS.fetch_add(1, Ordering::SeqCst) + 1;
    // The earlier one lets the port go within its polling.
    let mut listener = TcpListener::bind(("127.0.0.1", PORT));
    for _ in 0..10 {
        if listener.is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
        listener = TcpListener::bind(("127.0.0.1", PORT));
    }
    // Taken by another program: with PKCE Spotify takes any port of this address.
    let listener = listener.or_else(|_| TcpListener::bind(("127.0.0.1", 0))).map_err(|e| e.to_string())?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let redirect = format!("http://127.0.0.1:{}/callback", listener.local_addr().map_err(|e| e.to_string())?.port());
    let (verifier, state) = (random()?, random()?);
    let url = authorize_url(&client, &redirect, &state, &challenge(&verifier)?)?;
    crate::win32::apps_enum::open_target(url.as_str())?;
    let end = Instant::now() + SIGN_IN;
    while Instant::now() < end {
        if SIGN_INS.load(Ordering::SeqCst) != turn {
            return Ok(None);
        }
        let Ok((mut c, _)) = listener.accept() else {
            std::thread::sleep(Duration::from_millis(80));
            continue;
        };
        let _ = c.set_nonblocking(false);
        let _ = c.set_read_timeout(Some(Duration::from_secs(2)));
        let mut buf = [0u8; 8192];
        let n = c.read(&mut buf).unwrap_or(0);
        let head = String::from_utf8_lossy(&buf[..n]).into_owned();
        let got = answer(head.lines().next().unwrap_or_default(), &state);
        let (code, text) = match &got {
            Some(Ok(_)) => ("200 OK", done),
            Some(Err(_)) => ("200 OK", "Spotify"),
            None => ("404 Not Found", ""),
        };
        let page = format!("<!doctype html><meta charset=utf-8><title>Lucent</title><body style='font:20px Segoe UI,sans-serif;display:grid;place-items:center;height:90vh'>{text}");
        let _ = write!(c, "HTTP/1.1 {code}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}", page.len());
        match got {
            Some(Ok(code)) => return Ok(Some(Grant { client, code, verifier, redirect })),
            Some(Err(e)) => return Err(e),
            None => {}
        }
    }
    Err("the browser did not come back".into())
}

/// The browser's code becomes the tokens.
pub async fn finish(host: &HostRef, g: Grant) -> R<()> {
    let v = token_request(&[("grant_type", "authorization_code"), ("code", &g.code), ("redirect_uri", &g.redirect), ("client_id", &g.client), ("code_verifier", &g.verifier)]).await?;
    forget();
    keep(host, &v).map(drop)
}

pub fn sign_out(host: &HostRef) -> Result<(), String> {
    forget();
    secrets::set(host.db(), REFRESH_TOKEN, "")
}

async fn token_request(form: &[(&str, &str)]) -> R<Value> {
    let r = CLIENT.post(TOKEN_URL).form(form).send().await.map_err(|e| Fail::Network(e.to_string()))?;
    let status = r.status();
    let v: Value = r.json().await.unwrap_or_default();
    if status.is_success() {
        return Ok(v);
    }
    let why = v.get("error").and_then(Value::as_str).unwrap_or_default();
    // Revoked, or another app's: only a new sign-in helps.
    Err(if matches!(why, "invalid_grant" | "invalid_client") { Fail::SignedOut } else { Fail::Http(status.as_u16(), why.to_string()) })
}

/// Stores a token answer; its access token.
fn keep(host: &HostRef, v: &Value) -> R<String> {
    let access = v.get("access_token").and_then(Value::as_str).ok_or(Fail::SignedOut)?.to_string();
    // The refresh token may change at each use: the last one is the one that works.
    if let Some(t) = v.get("refresh_token").and_then(Value::as_str) {
        secrets::set(host.db(), REFRESH_TOKEN, t).map_err(Fail::Network)?;
    }
    let life = v.get("expires_in").and_then(Value::as_u64).unwrap_or(3600).saturating_sub(60);
    STATE.lock().access = Some((access.clone(), Instant::now() + Duration::from_secs(life)));
    Ok(access)
}

async fn access(host: &HostRef) -> R<String> {
    /// One renewal at a time: the second would use a refresh token the first just replaced.
    static RENEWING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one = RENEWING.lock().await;
    if let Some((t, until)) = &STATE.lock().access {
        if Instant::now() < *until {
            return Ok(t.clone());
        }
    }
    let client = client_id(host);
    let refresh = secrets::get(host.db(), REFRESH_TOKEN).filter(|_| !client.is_empty()).ok_or(Fail::SignedOut)?;
    match token_request(&[("grant_type", "refresh_token"), ("refresh_token", &refresh), ("client_id", &client)]).await {
        Ok(v) => keep(host, &v),
        Err(Fail::SignedOut) => {
            let _ = sign_out(host);
            Err(Fail::SignedOut)
        }
        Err(e) => Err(e),
    }
}

// ---------- calls ----------

/// One call; Null when Spotify answers nothing.
async fn call(host: &HostRef, method: Method, path: &str, query: &[(&str, &str)], body: Option<Value>) -> R<Value> {
    if let Some(left) = STATE.lock().quiet_until.and_then(|t| t.checked_duration_since(Instant::now())) {
        return Err(Fail::Busy(left.as_secs() + 1));
    }
    for again in [true, false] {
        let mut req = CLIENT.request(method.clone(), format!("{API}{path}")).bearer_auth(access(host).await?).query(query);
        req = match &body {
            Some(b) => req.json(b),
            // Spotify refuses a PUT without a length.
            None if method != Method::GET => req.header("Content-Length", "0"),
            None => req,
        };
        let r = req.send().await.map_err(|e| Fail::Network(e.to_string()))?;
        let status = r.status().as_u16();
        let wait = r.headers().get("Retry-After").and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
        let text = r.text().await.unwrap_or_default();
        if (200..300).contains(&status) {
            return Ok(serde_json::from_str(&text).unwrap_or_default());
        }
        let v: Value = serde_json::from_str(&text).unwrap_or_default();
        let message = v.pointer("/error/message").and_then(Value::as_str).unwrap_or_default().to_string();
        let reason = v.pointer("/error/reason").and_then(Value::as_str).unwrap_or_default();
        match status {
            401 if again => STATE.lock().access = None,
            401 => return Err(Fail::SignedOut),
            429 => {
                let s = wait.unwrap_or(30);
                STATE.lock().quiet_until = Some(Instant::now() + Duration::from_secs(s));
                return Err(Fail::Busy(s));
            }
            404 if reason == "NO_ACTIVE_DEVICE" || path.starts_with("/me/player") => return Err(Fail::NoDevice),
            _ => return Err(Fail::Http(status, message)),
        }
    }
    Err(Fail::SignedOut)
}

async fn get(host: &HostRef, path: &str, query: &[(&str, &str)]) -> R<Value> {
    call(host, Method::GET, path, query, None).await
}

fn str_at(v: &Value, p: &str) -> String {
    v.pointer(p).and_then(Value::as_str).unwrap_or_default().to_string()
}

fn parse_playlists(page: &Value, me: &str) -> Vec<Playlist> {
    page.get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|p| p.get("id").is_some_and(Value::is_string))
        .map(|p| Playlist {
            id: str_at(p, "/id"),
            uri: str_at(p, "/uri"),
            name: str_at(p, "/name"),
            editable: str_at(p, "/owner/id") == me || p.get("collaborative").and_then(Value::as_bool) == Some(true),
            snapshot: str_at(p, "/snapshot_id"),
            by_spotify: str_at(p, "/owner/id") == "spotify",
            songs: ["/items/total", "/tracks/total"].iter().find_map(|k| p.pointer(k)?.as_u64()),
            cover: cover_of(p),
        })
        .collect()
}

/// Its smallest picture that is not smaller than a row's (the sizes come in any order, or not at all).
fn cover_of(p: &Value) -> Option<String> {
    let images = p.get("images")?.as_array()?;
    let width = |i: &Value| i.get("width").and_then(Value::as_u64).unwrap_or(640);
    let best = images.iter().filter(|i| width(i) >= 60).min_by_key(|i| width(i)).or(images.first())?;
    Some(str_at(best, "/url")).filter(|u| u.starts_with("https://"))
}

// ---------- pictures ----------

fn covers_dir() -> std::path::PathBuf {
    crate::storage::db::data_dir().join("spotify_covers")
}

/// Where the picture at `url` is kept.
fn cover_file(url: &str) -> Option<std::path::PathBuf> {
    let hash = crate::updater::hex(&crate::updater::sha256(url.as_bytes()).ok()?);
    Some(covers_dir().join(format!("{}.img", &hash[..24])))
}

// ---------- order ----------

/// The playlists pinned in the widget, in order (Spotify tells no app which ones are pinned in its own). Part of the
/// setup that goes to other PCs.
pub const PINS: &str = "spotify_pins";
/// When each playlist was last heard: uri -> Unix s.
const HEARD: &str = "spotify_heard";

type Heard = BTreeMap<String, i64>;

fn stored<T: serde::de::DeserializeOwned + Default>(host: &HostRef, key: &str) -> T {
    host.db().kv_get(key).and_then(|j| serde_json::from_str(&j).ok()).unwrap_or_default()
}

fn store(host: &HostRef, key: &str, v: Value) {
    let _ = host.db().kv_set(key, &v.to_string());
}

/// The last songs played (on any device): when each playlist was last heard.
fn parse_recent(v: &Value) -> Heard {
    let mut out = Heard::new();
    for it in v.get("items").and_then(Value::as_array).into_iter().flatten() {
        let uri = str_at(it, "/context/uri");
        let at = chrono::DateTime::parse_from_rfc3339(&str_at(it, "/played_at")).map(|d| d.timestamp()).unwrap_or(0);
        if uri.starts_with("spotify:playlist:") && at > 0 {
            let e = out.entry(uri).or_insert(0);
            *e = at.max(*e);
        }
    }
    out
}

/// `new` into what is known; true when it changed the order (a playlist that goes on playing writes nothing).
fn hear(heard: &mut Heard, new: Heard) -> bool {
    let newest = heard.iter().max_by_key(|(_, t)| **t).map(|(u, _)| u.clone());
    let mut changed = false;
    for (uri, at) in new {
        let was = heard.get(&uri).copied().unwrap_or(0);
        if at > was && (newest.as_ref() != Some(&uri) || at - was > 600) {
            heard.insert(uri, at);
            changed = true;
        }
    }
    changed
}

fn note_heard(host: &HostRef, new: Heard) {
    let mut heard: Heard = stored(host, HEARD);
    if hear(&mut heard, new) {
        store(host, HEARD, json!(heard));
    }
}

/// Pinned first, then the last heard first, then as Spotify lists them.
fn sorted<'a>(lists: &'a [Playlist], pins: &[String], heard: &Heard) -> Vec<(&'a Playlist, bool)> {
    let mut v: Vec<(&Playlist, Option<usize>)> = lists.iter().map(|p| (p, pins.iter().position(|u| *u == p.uri))).collect();
    v.sort_by_key(|(p, pin)| (pin.unwrap_or(usize::MAX), std::cmp::Reverse(heard.get(&p.uri).copied().unwrap_or(0))));
    v.into_iter().map(|(p, pin)| (p, pin.is_some())).collect()
}

/// Pins the playlist `uri` after the others, or takes its pin off.
pub fn pin(host: &HostRef, uri: &str, on: bool) {
    let mut pins: Vec<String> = stored(host, PINS);
    pins.retain(|u| u != uri);
    if on {
        pins.push(uri.to_string());
    }
    store(host, PINS, json!(pins));
}

/// The playlists as the widget lists them, with the pictures already here.
fn listed(host: &HostRef, lists: &[Playlist]) -> Vec<Value> {
    let icon = |p: &Playlist| p.cover.as_deref().and_then(cover_file).filter(|f| f.is_file()).map(|f| format!("file:{}", f.display()));
    sorted(lists, &stored::<Vec<String>>(host, PINS), &stored(host, HEARD)).into_iter().map(|(p, pinned)| json!({ "uri": p.uri, "name": p.name, "icon": icon(p), "pinned": pinned })).collect()
}

/// Fetches the pictures not here yet, then publishes the list with them (`spotify:covers`); those of playlists that are
/// gone are deleted. One pass at a time.
async fn fetch_covers(host: &HostRef) {
    static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let Ok(_one) = ONE.try_lock() else { return };
    let Some(lists) = STATE.lock().lists.as_ref().map(|l| l.0.clone()) else { return };
    let files: Vec<(String, std::path::PathBuf)> = lists.iter().filter_map(|p| Some((p.cover.clone()?, cover_file(p.cover.as_deref()?)?))).collect();
    let mut new = false;
    let _ = std::fs::create_dir_all(covers_dir());
    for (url, file) in files.iter().filter(|(_, f)| !f.is_file()) {
        let Ok(r) = CLIENT.get(url).send().await else { continue };
        if !r.status().is_success() || r.content_length().is_some_and(|n| n > 4 << 20) {
            continue;
        }
        if let Ok(bytes) = r.bytes().await {
            new |= bytes.len() <= 4 << 20 && std::fs::write(file, &bytes).is_ok();
        }
    }
    if !new {
        return;
    }
    for old in std::fs::read_dir(covers_dir()).into_iter().flatten().flatten().map(|e| e.path()) {
        if !files.iter().any(|(_, f)| *f == old) {
            let _ = std::fs::remove_file(old);
        }
    }
    host.emit("spotify:covers", listed(host, &lists).into());
}

async fn playlists(host: &HostRef) -> R<Vec<Playlist>> {
    if let Some((l, at)) = &STATE.lock().lists {
        if at.elapsed() < LISTS_FOR {
            return Ok(l.clone());
        }
    }
    let me = str_at(&get(host, "/me", &[]).await?, "/id");
    let mut all = Vec::new();
    // 20 pages of 50: more than anyone scrolls through.
    for page in 0..20 {
        let v = get(host, "/me/playlists", &[("limit", "50"), ("offset", &(page * 50).to_string())]).await?;
        all.extend(parse_playlists(&v, &me));
        if v.get("next").is_none_or(Value::is_null) {
            break;
        }
    }
    // What was heard on the phone or with Lucent closed. A sign-in from before this was asked for may not read it: the
    // order then comes from what plays on this PC.
    if let Ok(v) = get(host, "/me/player/recently-played", &[("limit", "50")]).await {
        note_heard(host, parse_recent(&v));
    }
    STATE.lock().lists = Some((all.clone(), Instant::now()));
    Ok(all)
}

/// A song's names: the same one may play under another release's id (`linked_from`).
fn uris(song: &Value) -> impl Iterator<Item = String> {
    [str_at(song, "/uri"), str_at(song, "/linked_from/uri")].into_iter().filter(|u| !u.is_empty())
}

/// Is `song` in `list`. None: too long to tell.
async fn holds(host: &HostRef, list: &Playlist, song: &[String]) -> R<Option<bool>> {
    if let Some((snap, songs)) = STATE.lock().songs.get(&list.id) {
        if *snap == list.snapshot {
            return Ok(Some(song.iter().any(|u| songs.contains(u))));
        }
    }
    let mut songs = HashSet::new();
    let path = format!("/playlists/{}/items", list.id);
    for page in 0..=MAX_PAGES {
        if page == MAX_PAGES {
            return Ok(None);
        }
        let v = get(host, &path, &[("limit", "100"), ("offset", &(page * 100).to_string()), ("fields", "next,items(item(uri,linked_from(uri)))")]).await?;
        for it in v.get("items").and_then(Value::as_array).into_iter().flatten() {
            songs.extend(uris(it.get("item").unwrap_or(&Value::Null)));
        }
        if v.get("next").is_none_or(Value::is_null) {
            break;
        }
    }
    let found = song.iter().any(|u| songs.contains(u));
    STATE.lock().songs.insert(list.id.clone(), (list.snapshot.clone(), songs));
    Ok(Some(found))
}

async fn liked(host: &HostRef, song: &str) -> R<bool> {
    let v = get(host, "/me/library/contains", &[("uris", song)]).await?;
    Ok(v.get(0).and_then(Value::as_bool).unwrap_or(false))
}

/// Where « add » puts the playing song: the playlist it plays from when songs can be added to it, else the liked ones.
fn target(context: &str, lists: &[Playlist]) -> Option<Playlist> {
    lists.iter().find(|p| p.editable && p.uri == context).cloned()
}

async fn read(host: &HostRef) -> R<Value> {
    let lists = playlists(host).await?;
    let p = get(host, "/me/player", &[]).await?;
    let context = str_at(&p, "/context/uri");
    if context.starts_with("spotify:playlist:") && p.get("is_playing").and_then(Value::as_bool) == Some(true) {
        note_heard(host, [(context.clone(), chrono::Utc::now().timestamp())].into());
    }
    let song: Vec<String> = uris(p.get("item").unwrap_or(&Value::Null)).collect();
    // Local files and podcasts cannot be added by their address.
    let uri = song.first().filter(|u| u.starts_with("spotify:track:")).cloned();
    let to = target(&context, &lists);
    let saved = match (&uri, &to) {
        (None, _) => None,
        // Not being able to tell hides nothing: the button stays, and says so if adding fails.
        (Some(_), Some(list)) => holds(host, list, &song).await.unwrap_or(None),
        (Some(u), None) => liked(host, u).await.ok(),
    };
    Ok(json!({
        "signedIn": true,
        "shuffle": p.get("shuffle_state"),
        "smart": p.get("smart_shuffle"),
        "repeat": p.get("repeat_state"),
        "context": context,
        "track": uri.map(|u| json!({ "uri": u, "name": str_at(&p, "/item/name") })),
        "target": to.map(|t| json!({ "id": t.id, "name": t.name })),
        "saved": saved,
        "playlists": listed(host, &lists),
    }))
}

/// Reads and publishes the state after `delay` (Spotify's servers follow the app by about a second). Only the last of
/// several close together reads.
pub async fn refresh(host: &HostRef, delay: Duration) {
    let turn = READS.fetch_add(1, Ordering::SeqCst) + 1;
    if !signed_in(host) {
        host.emit("spotify:web", json!({ "signedIn": false }));
        return;
    }
    tokio::time::sleep(delay).await;
    if READS.load(Ordering::SeqCst) != turn {
        return;
    }
    let v = match read(host).await {
        Ok(v) => v,
        Err(Fail::SignedOut) => json!({ "signedIn": false }),
        Err(e) => {
            crate::diagnostics::note("spotify", "warning", &e.text());
            // The lists already read still work; the song is unknown.
            let lists = STATE.lock().lists.as_ref()
                .map(|l| l.0.clone())
                .map(|l| listed(host, &l))
                .unwrap_or_default();
            json!({ "signedIn": true, "error": e.text(), "playlists": lists })
        }
    };
    if READS.load(Ordering::SeqCst) == turn {
        host.emit("spotify:web", v);
        fetch_covers(host).await;
    }
}

// ---------- actions ----------

/// Adds the song to the playlist `to`, or to the liked songs.
pub async fn add(host: &HostRef, song: &str, to: Option<&str>) -> R<()> {
    let Some(id) = to else {
        return call(host, Method::PUT, "/me/library", &[("uris", song)], None).await.map(drop);
    };
    // Asked again: a double click, or the other PC, must not put it there twice.
    let list = playlists(host).await?.into_iter().find(|p| p.id == id);
    if let Some(list) = &list {
        if holds(host, list, &[song.to_string()]).await.unwrap_or(None) == Some(true) {
            return Ok(());
        }
    }
    let v = call(host, Method::POST, &format!("/playlists/{id}/items"), &[], Some(json!({ "uris": [song] }))).await?;
    added(id, song, &str_at(&v, "/snapshot_id"));
    Ok(())
}

/// The lists kept in memory follow an add, rather than being read again.
fn added(id: &str, song: &str, snapshot: &str) {
    let mut s = STATE.lock();
    if snapshot.is_empty() {
        s.songs.remove(id);
        return;
    }
    if let Some((snap, songs)) = s.songs.get_mut(id) {
        *snap = snapshot.to_string();
        songs.insert(song.to_string());
    }
    if let Some(p) = s.lists.as_mut().and_then(|(l, _)| l.iter_mut().find(|p| p.id == id)) {
        p.snapshot = snapshot.to_string();
    }
}

/// This PC among Spotify's devices, else any computer, else the first.
fn pick_device(v: &Value, pc: &str) -> Option<String> {
    let all: Vec<&Value> = v.get("devices").and_then(Value::as_array).into_iter().flatten().filter(|d| d.get("id").is_some_and(Value::is_string)).collect();
    let is = |d: &&&Value, p: &str, s: &str| str_at(d, p).eq_ignore_ascii_case(s);
    all.iter().find(|d| is(d, "/name", pc)).or_else(|| all.iter().find(|d| is(d, "/type", "Computer"))).or_else(|| all.first()).map(|d| str_at(d, "/id"))
}

/// How a playlist starts: the user's and other people's in a random order from a random song, Spotify's own mixes as
/// they were made. (shuffled, the first song's place). `dice`: any number.
fn start(list: Option<&Playlist>, dice: u64) -> (bool, Option<u64>) {
    match list {
        Some(p) if !p.by_spotify => (true, p.songs.filter(|n| *n > 1).map(|n| dice % n)),
        _ => (false, None),
    }
}

/// Plays the playlist `uri`: where Spotify plays now, else on this PC, opening the app when it is closed.
pub async fn play(host: &HostRef, uri: &str) -> R<()> {
    let list = playlists(host).await.ok().and_then(|l| l.into_iter().find(|p| p.uri == uri));
    let dice = chrono::Utc::now().timestamp_subsec_nanos() as u64 / 100;
    let (mix, first) = start(list.as_ref(), dice);
    let body = || {
        let mut b = json!({ "context_uri": uri });
        if let Some(n) = first {
            b["offset"] = json!({ "position": n });
        }
        Some(b)
    };
    let mode = if mix { "true" } else { "false" };
    // Before: the first song is followed by the right one. A player that sleeps refuses it, and gets it after.
    let set = shuffle(host, mix).await.is_ok();
    match call(host, Method::PUT, "/me/player/play", &[], body()).await {
        Err(Fail::NoDevice) => {}
        r => {
            r?;
            return if set { Ok(()) } else { shuffle(host, mix).await };
        }
    }
    let pc = std::env::var("COMPUTERNAME").unwrap_or_default();
    for n in 0..8 {
        if let Some(id) = pick_device(&get(host, "/me/player/devices", &[]).await?, &pc) {
            match call(host, Method::PUT, "/me/player/play", &[("device_id", &id)], body()).await {
                Err(Fail::NoDevice) => {}
                r => {
                    r?;
                    // Awake now; the music already plays if this fails.
                    tokio::time::sleep(Duration::from_millis(600)).await;
                    let _ = call(host, Method::PUT, "/me/player/shuffle", &[("state", mode), ("device_id", &id)], None).await;
                    return Ok(());
                }
            }
        }
        if n == 0 {
            let _ = crate::win32::apps_enum::shell_open("spotify:", None);
        }
        tokio::time::sleep(Duration::from_millis(1500)).await;
    }
    Err(Fail::NoDevice)
}

pub async fn shuffle(host: &HostRef, on: bool) -> R<()> {
    call(host, Method::PUT, "/me/player/shuffle", &[("state", if on { "true" } else { "false" })], None).await.map(drop)
}

/// The playing song over and over, or not.
pub async fn repeat_song(host: &HostRef, on: bool) -> R<()> {
    call(host, Method::PUT, "/me/player/repeat", &[("state", if on { "track" } else { "off" })], None).await.map(drop)
}

/// The whole list (playlist, album) again once it ends, or not. Spotify keeps one repeat mode: this one replaces the song's.
pub async fn repeat_list(host: &HostRef, on: bool) -> R<()> {
    call(host, Method::PUT, "/me/player/repeat", &[("state", if on { "context" } else { "off" })], None).await.map(drop)
}

/// A new random order for what comes next; the song that plays goes on.
pub async fn reshuffle(host: &HostRef) -> R<()> {
    shuffle(host, false).await?;
    tokio::time::sleep(Duration::from_millis(400)).await;
    shuffle(host, true).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_challenge_is_the_rfc_7636_one() {
        assert_eq!(challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk").unwrap(), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        let (a, b) = (random().unwrap(), random().unwrap());
        assert!(a != b && (43..=128).contains(&a.len()) && a.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c)));
    }

    #[test]
    fn only_the_answer_to_this_sign_in_counts() {
        assert_eq!(answer("GET /callback?code=AQ%2Fx&state=me HTTP/1.1", "me"), Some(Ok("AQ/x".into())));
        assert_eq!(answer("GET /callback?error=access_denied&state=me HTTP/1.1", "me"), Some(Err("access_denied".into())));
        for other in ["GET /callback?code=x&state=other HTTP/1.1", "GET /callback?code=x HTTP/1.1", "GET /favicon.ico HTTP/1.1", "POST /callback?code=x&state=me HTTP/1.1", "", "GET"] {
            assert_eq!(answer(other, "me"), None, "{other}");
        }
    }

    #[test]
    fn the_sign_in_page_gets_what_it_needs() {
        let u = authorize_url("abc", REDIRECT, "st", "ch").unwrap();
        let q: BTreeMap<_, _> = u.query_pairs().into_owned().collect();
        assert_eq!((q["redirect_uri"].as_str(), q["code_challenge_method"].as_str(), q["client_id"].as_str()), (REDIRECT, "S256", "abc"));
        assert!(REDIRECT.contains(&PORT.to_string()) && q["scope"].contains("playlist-modify-private"));
    }

    #[test]
    fn a_song_goes_to_the_playlist_it_plays_from() {
        let page = json!({ "items": [
            { "id": "1", "uri": "spotify:playlist:1", "name": "Mía", "owner": { "id": "me" }, "collaborative": false, "snapshot_id": "a" },
            { "id": "2", "uri": "spotify:playlist:2", "name": "De otro", "owner": { "id": "x" }, "collaborative": false, "snapshot_id": "b" },
            { "id": "3", "uri": "spotify:playlist:3", "name": "Entre todos", "owner": { "id": "x" }, "collaborative": true, "snapshot_id": "c" },
            null
        ]});
        let l = parse_playlists(&page, "me");
        assert_eq!(l.iter().map(|p| p.editable).collect::<Vec<_>>(), [true, false, true]);
        assert_eq!(target("spotify:playlist:1", &l).map(|p| p.name).as_deref(), Some("Mía"));
        assert_eq!(target("spotify:playlist:2", &l), None, "someone else's: the liked songs");
        assert_eq!(target("spotify:album:9", &l), None);
    }

    #[test]
    fn playlists_start_shuffled_but_spotifys_mixes_do_not() {
        let page = json!({ "items": [
            { "id": "1", "uri": "u1", "name": "Mía", "owner": { "id": "me" }, "items": { "total": 40 } },
            { "id": "2", "uri": "u2", "name": "Daily Mix 1", "owner": { "id": "spotify" }, "items": { "total": 50 } },
            { "id": "3", "uri": "u3", "name": "De otro", "owner": { "id": "x" } },
        ]});
        let l = parse_playlists(&page, "me");
        assert_eq!(start(Some(&l[0]), 1234), (true, Some(34)));
        assert_eq!(start(Some(&l[1]), 1234), (false, None), "in its own order");
        assert_eq!(start(Some(&l[2]), 1234), (true, None), "unknown length: Spotify picks");
        assert_eq!(start(None, 1), (false, None), "an album");
    }

    #[test]
    fn pinned_playlists_come_first_then_the_last_heard() {
        let page = json!({ "items": (1..=5).map(|n| json!({ "id": n.to_string(), "uri": format!("spotify:playlist:{n}"), "name": n.to_string() })).collect::<Vec<_>>() });
        let lists = parse_playlists(&page, "me");
        let recent = json!({ "items": [
            { "played_at": "2026-12-16T10:00:00.123Z", "context": { "uri": "spotify:playlist:3" } },
            { "played_at": "2026-12-16T09:00:00Z", "context": { "uri": "spotify:playlist:5" } },
            { "played_at": "2026-12-16T08:00:00Z", "context": { "uri": "spotify:playlist:3" } },
            { "played_at": "2026-12-16T07:00:00Z", "context": { "uri": "spotify:album:9" } },
            { "played_at": "2026-12-16T07:00:00Z", "context": null },
        ]});
        let mut heard = Heard::new();
        assert!(hear(&mut heard, parse_recent(&recent)) && heard.len() == 2);
        let order = |pins: &[&str], heard: &Heard| sorted(&lists, &pins.iter().map(|p| format!("spotify:playlist:{p}")).collect::<Vec<_>>(), heard).iter().map(|(p, pin)| format!("{}{}", p.id, if *pin { "*" } else { "" })).collect::<Vec<_>>().join(" ");
        assert_eq!(order(&[], &heard), "3 5 1 2 4");
        assert_eq!(order(&["4", "5"], &heard), "4* 5* 3 1 2");
        // The one that plays on: nothing to write for a while; another one: at once.
        let t = heard["spotify:playlist:3"];
        assert!(!hear(&mut heard, [("spotify:playlist:3".to_string(), t + 60)].into()));
        assert!(hear(&mut heard, [("spotify:playlist:1".to_string(), t + 61)].into()));
        assert_eq!(order(&[], &heard), "1 3 5 2 4");
    }

    #[test]
    fn the_small_picture_is_the_one_fetched() {
        let p = |v: Value| cover_of(&json!({ "images": v }));
        let im = |u: &str, w: Value| json!({ "url": u, "width": w });
        assert_eq!(p(json!([im("https://a/640", json!(640)), im("https://a/60", json!(60)), im("https://a/300", json!(300))])).as_deref(), Some("https://a/60"));
        assert_eq!(p(json!([im("https://a/own", Value::Null)])).as_deref(), Some("https://a/own"));
        assert_eq!((p(json!([])), p(Value::Null), p(json!([im("http://a/x", json!(60))]))), (None, None, None));
        assert_ne!(cover_file("https://a/1"), cover_file("https://a/2"));
    }

    #[test]
    fn it_plays_on_this_pc_first() {
        let v = json!({ "devices": [{ "id": "phone", "name": "iPhone", "type": "Smartphone" }, { "id": "lap", "name": "PORTATIL", "type": "Computer" }, { "id": "tower", "name": "Torre", "type": "Computer" }, { "id": null, "name": "TORRE" }] });
        assert_eq!(pick_device(&v, "TORRE").as_deref(), Some("tower"));
        assert_eq!(pick_device(&v, "OTRO").as_deref(), Some("lap"));
        assert_eq!(pick_device(&json!({ "devices": [] }), "TORRE"), None);
    }

    #[test]
    fn a_relinked_song_is_the_same_song() {
        let song = json!({ "uri": "spotify:track:new", "linked_from": { "uri": "spotify:track:old" } });
        assert_eq!(uris(&song).collect::<Vec<_>>(), ["spotify:track:new", "spotify:track:old"]);
        assert_eq!(uris(&Value::Null).count(), 0);
    }
}
