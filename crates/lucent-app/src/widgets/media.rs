//! Media controller (MediaController.tsx) and Image Frame (MediaFrameWidget.tsx).
//!
//! Media: SMTC `media:state` (pushed by the core, no polling). The cover is a picture layer (data URL decoded off
//! the UI thread); transport and the seek bar keep left-to-right order in Arabic too. The wheel over the tile sets
//! the playing app's own mixer volume. The tile redraws on its own only while a seek bar is shown and playing.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::time::Instant;

use lucent_core::win32::media_smtc::MediaCommand;
use lucent_render::Quad;
use serde_json::{Value, json};

use super::audio::{Pending, resolve, wheel_step};
use super::data::{flag, num, text};
use super::format;
use super::ui::{Ui, glyph};
use super::act::lyrics_key;
use super::act::SpotifyOp;
use super::{Act, Cx, DockWidget, Need, Span, tile_height};
use crate::dock::Measure;
use crate::ui::paint::Align;
use crate::ui::theme::{Size, oklch, with_alpha};

pub fn make(id: &str) -> Option<Box<dyn DockWidget>> {
    match id {
        "media" => Some(Box::new(Media::default())),
        "spotify" => Some(Box::new(Media { spotify: true, ..Default::default() })),
        "media-frame" => Some(Box::new(Frame::default())),
        _ => None,
    }
}

/// The player widgets: the one that follows any app, and Spotify's.
pub fn is_player(widget: &str) -> bool {
    matches!(widget, "media" | "spotify")
}

/// The state a player widget shows.
pub fn topic_of(widget: &str) -> &'static str {
    if widget == "spotify" { "spotify:state" } else { "media:state" }
}

fn hash_key(prefix: &str, s: &str) -> String {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    format!("{prefix}:{:x}", h.finish())
}

pub(crate) use lucent_core::win32::meter::{exe_key, same_app};

/// The source app's display name from its AUMID (`sourceName`).
fn source_name(aumid: &str) -> String {
    // The players people use most, by name (Deezer's AUMID ends in « Music », browsers in their exe).
    let low = aumid.to_ascii_lowercase();
    for (needle, name) in [("liner", "Liner"), ("spotifast", "Spotifast"), ("spotify", "Spotify"), ("deezer", "Deezer"), ("zunemusic", "Media Player"), ("msedge", "Edge"), ("chrome", "Chrome"), ("firefox", "Firefox"), ("opera", "Opera"), ("brave", "Brave")] {
        if low.contains(needle) {
            return name.into();
        }
    }
    let base = aumid.rsplit('!').next().unwrap_or(aumid);
    let base = base.strip_suffix(".exe").unwrap_or(base);
    let name = base.split(['.', '_']).filter(|s| !s.is_empty()).last().unwrap_or("");
    let mut c = name.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

/// Small « open the app that plays » button in the corner `b` (bar tile, floating player).
pub(crate) fn open_source(ui: &mut Ui, b: [f32; 4], m: &Value, color: lucent_render::Rgba) {
    let aumid = text(m, "sourceApp");
    if aumid.is_empty() {
        return;
    }
    if ui.icon_button(b, '\u{E8A7}', 10.0, color, None) {
        ui.act(Act::ShowPlayer(aumid.to_string()));
    }
}

/// The song « add » would add: the one Spotify's servers report, only once it is the one on screen.
fn addable(w: &Value, m: &Value) -> Option<String> {
    let t = w.get("track")?;
    (w.get("saved").is_some_and(Value::is_boolean) && !text(t, "uri").is_empty() && text(t, "name") == text(m, "title")).then(|| text(t, "uri").to_string())
}

/// The playlist « add » puts it in; None: the liked songs.
fn target_id(w: &Value) -> Option<String> {
    w.get("target").map(|t| text(t, "id").to_string()).filter(|id| !id.is_empty())
}

/// Signed in, but the last answer did not say how Spotify is set, though there is a song (or the read failed).
fn unsettled(w: &Value, m: &Value) -> bool {
    flag(w, "signedIn") && w.get("shuffle").is_none_or(|s| !s.is_boolean()) && (w.get("error").is_some() || !text(m, "title").is_empty())
}

/// The waits before asking again; the last one goes on.
const RETRY_S: [f32; 4] = [3.0, 10.0, 30.0, 60.0];

const WEB_BUTTON: f32 = 34.0;
/// A row of them, with room for a name under it.
const WEB_ROW: f32 = WEB_BUTTON + 20.0;
const PULSE_S: f32 = 0.9;

/// `line` (with its « {list} ») centred in `b`, the playlist's name in bold and in the accent colour; a long name is cut.
fn named(ui: &mut Ui, b: [f32; 4], line: &str, list: &str, color: lucent_render::Rgba) {
    const SIZE: f32 = 11.5;
    let (before, after) = line.split_once("{list}").unwrap_or((line, ""));
    let accent = ui.t().accent;
    // Measured with a mark behind: a space at the end counts for nothing on its own.
    let dot = ui.measure(".", SIZE, 500);
    let mut wide = |t: &str| if t.is_empty() { 0.0 } else { ui.measure(&format!(".{t}."), SIZE, 500) - 2.0 * dot };
    let (wb, wa) = (wide(before), wide(after));
    let wl = ui.measure(list, SIZE, 700).min((b[2] - 12.0 - wb - wa).max(20.0));
    let cy = b[1] + b[3] / 2.0;
    let mut off = (b[2] - wb - wl - wa) / 2.0;
    for (t, w, weight, c) in [(before, wb, 500, color), (list, wl, 700, accent), (after, wa, 500, color)] {
        if !t.is_empty() {
            // Without its spaces, against the name.
            let lead = if t.starts_with(' ') { w - ui.measure(t.trim(), SIZE, weight) } else { 0.0 };
            ui.label(t.trim(), SIZE, weight, ui.at(b, off + lead.max(0.0), w + 1.0), w + 1.0, cy, Align::Start, c);
        }
        off += w;
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Position now: the player's last report advanced by the time spent playing since (`livePosition`).
fn live_position(m: &Value, now: i64) -> i64 {
    let dur = num(m, "durationMs").unwrap_or(0.0) as i64;
    let at = num(m, "positionAt").unwrap_or(0.0) as i64;
    let playing = text(m, "status") == "Playing";
    let elapsed = if playing && at > 0 { (now - at).max(0) } else { 0 };
    (num(m, "positionMs").unwrap_or(0.0) as i64 + elapsed).min(dur)
}

#[derive(Default)]
pub(crate) struct Media {
    /// Spotify's widget: its state and its buttons, whatever else plays.
    spotify: bool,
    /// The last lyrics that were this widget's track (`lyrics_key`, lines): the two players share one topic.
    lines: (String, Vec<(i64, String)>),
    /// The song Spotify's Web API was last asked about, and the playlists show beside the flyout.
    web_for: Option<String>,
    /// When its Web API state was last asked for, and the flyout last drawn.
    web_at: Option<Instant>,
    /// Reads in a row that did not say how Spotify is set (shuffle, repeat).
    web_tries: usize,
    drawn: Option<Instant>,
    lists: bool,
    /// A switch pressed a moment ago, its new side, and when; the last reshuffle.
    flipped: Option<(&'static str, bool, Instant)>,
    pulsed: Option<Instant>,
    /// A seek the player has not reported back yet: (target ms, when, the report it answered).
    held: Option<(i64, Instant, i64)>,
    last_wheel: Option<Instant>,
    /// The source app's volume after the last wheel notch, and the badge's deadline.
    app_volume: Option<(u32, Pending)>,
    badge_until: Option<Instant>,
    /// The track lyrics were last asked for (`lyrics_key`).
    asked: String,
}

impl Media {
    fn topic(&self) -> &'static str {
        topic_of(if self.spotify { "spotify" } else { "media" })
    }

    fn command(&self, c: MediaCommand) -> Act {
        if self.spotify { Act::Spotify(c) } else { Act::Media(c) }
    }

    /// Spotify's widget, signed in: its Web API state, read again when the song changes or it starts or stops, and
    /// asked again for a while when the answer does not say how it is set: just started, Spotify's servers know no
    /// player yet (and with Windows the network may not be up).
    fn web<'d>(&mut self, ui: &mut Ui<'d>, m: &Value) -> Option<&'d Value> {
        if !self.spotify {
            return None;
        }
        let cx = ui.cx;
        let song = format!("{}\u{1f}{}", lyrics_key(text(m, "artist"), text(m, "title")), text(m, "status") == "Playing");
        let w = cx.data.get("spotify:web");
        if self.web_for.as_ref() != Some(&song) {
            let late = self.web_for.replace(song).is_some();
            self.web_tries = 0;
            self.web_at = Some(Instant::now());
            ui.act(Act::SpotifyWeb(SpotifyOp::Read(late)));
        } else if unsettled(w, m) {
            let wait = RETRY_S[self.web_tries.min(RETRY_S.len() - 1)];
            let since = self.web_at.map_or(wait, |t| t.elapsed().as_secs_f32());
            if since >= wait {
                self.web_tries += 1;
                self.web_at = Some(Instant::now());
                ui.act(Act::SpotifyWeb(SpotifyOp::Read(false)));
                ui.wake_in(RETRY_S[self.web_tries.min(RETRY_S.len() - 1)]);
            } else {
                ui.wake_in(wait - since);
            }
        }
        Some(w).filter(|w| flag(w, "signedIn"))
    }

    /// Small « add to the playlist » button in `b`, or the tick once the song is in it. Nothing while that is unknown.
    fn quick_add(&mut self, ui: &mut Ui, b: [f32; 4], w: &Value, m: &Value, ink: lucent_render::Rgba) -> bool {
        let Some(song) = addable(w, m) else { return false };
        if flag(w, "saved") {
            ui.glyph(glyph::CHECK, 9.0, b[0] + b[2] / 2.0, b[1] + b[3] / 2.0, with_alpha(ink, 0.6));
            return false;
        }
        if ui.icon_button(b, glyph::ADD, 10.0, ink, None) {
            ui.act(Act::SpotifyWeb(SpotifyOp::Add(song, target_id(w))));
            return true;
        }
        false
    }

    /// A switch just pressed shows its new side at once: Spotify's servers take a second to say so.
    fn switched(&self, ui: &mut Ui, name: &str, real: bool) -> bool {
        match &self.flipped {
            Some((n, on, at)) if *n == name && at.elapsed().as_secs_f32() < 3.0 => {
                ui.wake_in(3.0 - at.elapsed().as_secs_f32());
                *on
            }
            _ => real,
        }
    }

    /// A round icon button centred on `x`, its name under it while pointed at. `live`: it answers a click.
    #[allow(clippy::too_many_arguments)]
    fn web_button(ui: &mut Ui, r: [f32; 4], x: f32, y: f32, icon: &str, name: &str, on: bool, live: bool) -> bool {
        let t = ui.cx.theme;
        let b = [x - WEB_BUTTON / 2.0, y, WEB_BUTTON, WEB_BUTTON];
        let hover = ui.hovered(b);
        let fill = if on { with_alpha(t.accent, 0.22) } else if hover && live { t.card_hover } else { t.track };
        ui.quad(Quad::new(b[0], b[1], b[2], b[3], fill).radius(WEB_BUTTON / 2.0).scaled(if live && ui.held(b) { 0.92 } else { 1.0 }));
        let ink = if on { t.accent } else if live { t.text } else { t.muted };
        let s = 17.0;
        ui.loaded_mask(&crate::ui::icons::lucide_key(icon), [x - s / 2.0, y + (WEB_BUTTON - s) / 2.0, s, s], ink);
        if hover {
            let w = ui.measure(name, 11.0, 600);
            let x0 = (x - w / 2.0).clamp(r[0], (r[0] + r[2] - w).max(r[0]));
            ui.label(name, 11.0, 600, x0, w.min(r[2]) + 1.0, y + WEB_BUTTON + 9.0, Align::Center, t.text);
        }
        live && ui.clicked(b)
    }

    /// Two rings that open out of the reshuffle button: it did something, though nothing on screen changes.
    fn pulse(&mut self, ui: &mut Ui, x: f32, y: f32) {
        let Some(at) = self.pulsed else { return };
        let t = at.elapsed().as_secs_f32() / PULSE_S;
        if t >= 1.0 {
            self.pulsed = None;
            return;
        }
        let accent = ui.t().accent;
        for late in [0.0, 0.3] {
            let k = ((t - late) / 0.7).clamp(0.0, 1.0);
            if k <= 0.0 || k >= 1.0 {
                continue;
            }
            let d = WEB_BUTTON + 22.0 * (1.0 - (1.0 - k).powi(2));
            ui.quad(Quad::new(x - d / 2.0, y + (WEB_BUTTON - d) / 2.0, d, d, [0.0; 4]).radius(d / 2.0).border(2.0, with_alpha(accent, 0.8 * (1.0 - k))));
        }
        ui.moving = true;
    }

    /// Under the player's buttons: shuffle, repeat the list and repeat the song;
    /// a new random order and the playlists; then the playlist this song is in, or goes to. Or « connect ».
    fn web_rows(&mut self, ui: &mut Ui, r: [f32; 4], y: f32, w: Option<&Value>, m: &Value) -> f32 {
        let cx = ui.cx;
        let t = cx.theme;
        let Some(w) = w else {
            let b = [r[0], y, r[2], 30.0];
            ui.quad(Quad::new(b[0], b[1], b[2], b[3], if ui.hovered(b) { t.card_hover } else { t.track }).radius(8.0));
            ui.label(cx.t("spotify.connect"), 11.5, 600, b[0] + 6.0, b[2] - 12.0, b[1] + 15.0, Align::Center, t.text);
            if ui.clicked(b) {
                // No app of the user's yet: nothing to sign in to.
                let ready = !cx.settings.providers.spotify_client_id.trim().is_empty();
                ui.act(if ready { Act::SignIn("spotify") } else { Act::OpenSetting("spotify".into()) });
            }
            return 30.0;
        };
        let mid = r[0] + r[2] / 2.0;
        let shuffle = self.switched(ui, "shuffle", flag(w, "shuffle"));
        // Spotify keeps one repeat mode (off, the list, the song): the button just pressed decides both until it says so.
        let mode = match self.flipped {
            Some((name @ ("repeat" | "repeatList"), _, _)) if self.switched(ui, name, false) => if name == "repeat" { "track" } else { "context" },
            Some(("repeat" | "repeatList", _, at)) if at.elapsed().as_secs_f32() < 3.0 => "off",
            _ => text(w, "repeat"),
        };
        let (list, song) = (mode == "context", mode == "track");
        let mut flip = |ui: &mut Ui, name: &'static str, on: bool, op: SpotifyOp| {
            self.flipped = Some((name, on, Instant::now()));
            ui.act(Act::SpotifyWeb(op));
        };
        if Self::web_button(ui, r, mid - 60.0, y, "shuffle", cx.t("spotify.shuffle"), shuffle, true) {
            flip(ui, "shuffle", !shuffle, SpotifyOp::Shuffle(!shuffle));
        }
        if Self::web_button(ui, r, mid, y, "repeat", cx.t("spotify.repeatList"), list, true) {
            flip(ui, "repeatList", !list, SpotifyOp::RepeatList(!list));
        }
        if Self::web_button(ui, r, mid + 60.0, y, "repeat-1", cx.t("spotify.repeat"), song, true) {
            flip(ui, "repeat", !song, SpotifyOp::Repeat(!song));
        }
        let y2 = y + WEB_ROW;
        self.pulse(ui, mid - 30.0, y2);
        let lit = self.pulsed.is_some();
        if Self::web_button(ui, r, mid - 30.0, y2, "refresh-cw", cx.t("spotify.reshuffle"), lit, true) {
            self.pulsed = Some(Instant::now());
            ui.moving = true;
            ui.act(Act::SpotifyWeb(SpotifyOp::Reshuffle));
        }
        if Self::web_button(ui, r, mid + 30.0, y2, "list-music", cx.t("spotify.playlists"), self.lists, true) {
            self.lists = !self.lists;
        }
        let end = y2 + WEB_ROW;
        // The place of this line stays while Spotify's servers catch up with the song: the card must not jump.
        let Some(song) = addable(w, m) else { return end + 30.0 - y };
        let list = match w.get("target").map_or("", |t| text(t, "name")) {
            "" => cx.t("spotify.liked"),
            n => n,
        };
        let b = [r[0], end, r[2], 30.0];
        if flag(w, "saved") {
            named(ui, b, cx.t("spotify.inList"), list, t.muted);
            return end + 30.0 - y;
        }
        ui.quad(Quad::new(b[0], b[1], b[2], b[3], if ui.hovered(b) { t.card_hover } else { t.track }).radius(8.0));
        named(ui, b, cx.t("spotify.addTo"), list, t.text);
        if ui.clicked(b) {
            ui.act(Act::SpotifyWeb(SpotifyOp::Add(song, target_id(w))));
        }
        end + 30.0 - y
    }

    /// The playlists with their pictures, scrolled in `r`: a click plays one.
    fn web_lists(&mut self, ui: &mut Ui, r: [f32; 4], w: &Value) {
        const ROW: f32 = 44.0;
        const PIC: f32 = 32.0;
        let cx = ui.cx;
        let t = cx.theme;
        let lists = w.get("playlists").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
        if lists.is_empty() {
            ui.label(cx.t("spotify.noPlaylists"), 12.0, 400, r[0] + 8.0, r[2] - 16.0, r[1] + r[3] / 2.0, Align::Center, t.muted);
            return;
        }
        let playing = text(w, "context");
        let mut pin = None;
        let picked = ui.scroll(0x59, r, lists.len() as f32 * ROW, |ui, off| {
            let mut picked = None;
            for (i, p) in lists.iter().enumerate() {
                let b = [r[0], r[1] + i as f32 * ROW - off, r[2] - 6.0, ROW];
                if b[1] + ROW < r[1] || b[1] > r[1] + r[3] {
                    continue;
                }
                let now = !playing.is_empty() && text(p, "uri") == playing;
                let hover = ui.hovered(b);
                if hover {
                    ui.quad(Quad::new(b[0], b[1] + 1.0, b[2], b[3] - 2.0, t.card_hover).radius(10.0));
                }
                let pic = [ui.at(b, 6.0, PIC), b[1] + (ROW - PIC) / 2.0, PIC, PIC];
                let icon = text(p, "icon");
                if icon.is_empty() || !ui.loaded_icon(icon, pic) {
                    ui.quad(Quad::new(pic[0], pic[1], PIC, PIC, t.track).radius(6.0));
                    ui.music_note(pic, t.muted);
                }
                let pinned = flag(p, "pinned");
                let mark = [ui.at(b, b[2] - 30.0, 24.0), b[1] + (ROW - 24.0) / 2.0, 24.0, 24.0];
                let on_mark = hover && ui.hovered(mark);
                if pinned || hover {
                    let c = if on_mark { t.text } else if pinned { t.accent } else { t.muted };
                    ui.loaded_mask(&crate::ui::icons::lucide_key(if pinned && on_mark { "pin-off" } else { "pin" }), [mark[0] + 5.0, mark[1] + 5.0, 14.0, 14.0], c);
                }
                let (x, tw) = (PIC + 16.0, b[2] - PIC - 24.0 - if pinned || hover { 26.0 } else { 0.0 });
                ui.label(text(p, "name"), 12.5, if now { 700 } else { 500 }, ui.at(b, x, tw), tw, b[1] + ROW / 2.0, Align::Start, if now { t.accent } else { t.text });
                if ui.clicked(b) {
                    let uri = text(p, "uri").to_string();
                    if on_mark { pin = Some((uri, !pinned)) } else { picked = Some(uri) }
                }
            }
            picked
        });
        if let Some((uri, on)) = pin {
            ui.act(Act::SpotifyWeb(SpotifyOp::Pin(uri, on)));
        }
        if let Some(uri) = picked {
            ui.act(Act::SpotifyWeb(SpotifyOp::Play(uri)));
            self.lists = false;
        }
    }

    fn position(&mut self, m: &Value) -> i64 {
        let now = now_ms();
        let reported = num(m, "positionAt").unwrap_or(0.0) as i64;
        let playing = text(m, "status") == "Playing";
        let dur = num(m, "durationMs").unwrap_or(0.0) as i64;
        match self.held {
            Some((ms, at, rep)) if rep == reported && at.elapsed().as_millis() < 2500 => {
                (ms + if playing { at.elapsed().as_millis() as i64 } else { 0 }).min(dur)
            }
            _ => {
                self.held = None;
                live_position(m, now)
            }
        }
    }

    /// The seek bar along `r`: a click seeks there (never mirrored).
    fn seek_bar(&mut self, ui: &mut Ui, r: [f32; 4], m: &Value) {
        let dur = num(m, "durationMs").unwrap_or(0.0) as i64;
        let pos = self.position(m);
        let hit = [r[0], r[1] - 5.0, r[2], r[3] + 8.0];
        // Pressed on the bar, the pointer is the bar's: the card / dock never moves with it. Scrubs while held, seeks
        // on release.
        let id = ui.id(0x5ee6);
        if ui.enabled && ui.input.press.is_some_and(|(x, y, b)| b == crate::dock::Button::Left && crate::widgets::ui::inside(hit, (x, y))) {
            ui.input.active = Some(id);
        }
        let scrub = (ui.input.active == Some(id)).then(|| ((ui.input.cursor.0 - r[0]) / r[2]).clamp(0.0, 1.0));
        if let Some(frac) = scrub {
            if ui.input.down {
                ui.moving = true;
            } else {
                let target = (frac as f64 * dur as f64) as i64;
                self.held = Some((target, Instant::now(), num(m, "positionAt").unwrap_or(0.0) as i64));
                ui.act(if self.spotify { Act::SpotifySeek(target) } else { Act::Seek(target) });
            }
        }
        let frac = scrub.unwrap_or(if dur > 0 { pos as f32 / dur as f32 } else { 0.0 });
        let accent = ui.t().accent;
        ui.progress_ltr(r, frac, accent);
    }

    /// Wheel over the tile: the source app's own mixer volume, with a short « Spotify 45% » badge.
    /// The wheel over `r` sets the playing app's own volume (its mixer session).
    pub(crate) fn wheel(&mut self, ui: &mut Ui, r: [f32; 4], m: &Value) {
        let lines = ui.wheel(r);
        if lines == 0.0 || !flag(m, "available") {
            return;
        }
        let key = exe_key(text(m, "sourceApp"));
        let mixer = ui.cx.data.get("mixer");
        let Some(app) = mixer.as_array().into_iter().flatten().find(|a| !flag(a, "isSystem") && same_app(&key, &exe_key(text(a, "exe")))) else {
            // Not read yet (or the player is not in the mixer): ask, the next notch finds it.
            ui.act(Act::Poke(Need::Mixer));
            return;
        };
        let pid = num(app, "pid").unwrap_or(0.0) as u32;
        let real = num(app, "volume");
        let mut pending = self.app_volume.map(|(_, p)| p).filter(|_| self.app_volume.is_some_and(|(p, _)| p == pid));
        let current = resolve(&mut pending, real, 2.0).unwrap_or(0.0);
        let v = (current + wheel_step(lines, &mut self.last_wheel, ui.cx.settings.volume_step) as f64).clamp(0.0, 100.0);
        self.app_volume = Some((pid, Pending { value: v, at: Instant::now() }));
        self.badge_until = Some(Instant::now() + std::time::Duration::from_millis(1200));
        ui.act(Act::AppVolume(pid, v as u32));
    }

    /// The floating player: right after a wheel notch, the volume fills the card's background from the reading
    /// start, with the number in large faint type behind the content.
    pub(crate) fn backdrop(&mut self, ui: &mut Ui, r: [f32; 4], radius: f32) {
        let Some(until) = self.badge_until else { return };
        let left = until.saturating_duration_since(Instant::now()).as_secs_f32();
        if left <= 0.0 {
            self.badge_until = None;
            return;
        }
        ui.wake_in(left);
        let Some((_, p)) = self.app_volume else { return };
        let a = (left / 0.25).min(1.0);
        let w = r[2] * (p.value as f32 / 100.0).clamp(0.0, 1.0);
        let x = if ui.rtl() { r[0] + r[2] - w } else { r[0] };
        ui.clipped(r, |ui| ui.quad(Quad::new(x, r[1], w, r[3], [1.0, 1.0, 1.0, 0.16 * a]).radius(radius)));
        let label = format!("{} %", p.value.round());
        ui.label_ltr(&label, 30.0, 800, r[0], r[2] - 16.0, r[1] + r[3] / 2.0, Align::End, [1.0, 1.0, 1.0, 0.22 * a]);
    }

    pub(crate) fn badge(&mut self, ui: &mut Ui, r: [f32; 4], m: &Value) {
        let Some(until) = self.badge_until else { return };
        if Instant::now() >= until {
            self.badge_until = None;
            return;
        }
        ui.wake_in(until.saturating_duration_since(Instant::now()).as_secs_f32());
        let Some((_, p)) = self.app_volume else { return };
        let mixer = ui.cx.data.get("mixer");
        let key = exe_key(text(m, "sourceApp"));
        let name = mixer.as_array().into_iter().flatten().find(|a| same_app(&key, &exe_key(text(a, "exe")))).map(|a| text(a, "name").to_string()).filter(|n| !n.is_empty()).unwrap_or_else(|| source_name(text(m, "sourceApp")));
        let small = ui.cx.size.small;
        let label = format!("{name} {}%", p.value.round());
        let w = ui.measure(&label, small, 600) + 14.0;
        let b = [r[0] + (r[2] - w) / 2.0, r[1] + 3.0, w, small + 8.0];
        let theme = ui.cx.theme;
        ui.quad(Quad::new(b[0], b[1], b[2], b[3], theme.menu).radius(b[3] / 2.0).border(1.0, theme.border));
        ui.label_ltr(&label, small, 600, b[0], b[2], b[1] + b[3] / 2.0, Align::Center, theme.text);
    }

    /// Prev / play / next, left to right whatever the language, the group at the reading end. True: one was hit.
    fn transport(&mut self, ui: &mut Ui, r: [f32; 4], m: &Value, full: bool, on_cover: bool) -> bool {
        let playing = text(m, "status") == "Playing";
        let cy = r[1] + r[3] / 2.0;
        let (small_b, play_b, gap) = (24.0, 28.0, 8.0);
        let w = if full { small_b * 2.0 + play_b + gap * 2.0 } else { play_b };
        let x0 = ui.at(r, r[2] - 8.0 - w, w);
        let ink = if on_cover { [1.0; 4] } else { ui.t().text };
        let faint = with_alpha(ink, 0.3);
        let mut hit = false;
        let mut x = x0;
        if full {
            let can = flag(m, "canPrevious");
            if ui.icon_button([x, cy - small_b / 2.0, small_b, small_b], glyph::PREV, 12.0, if can { ui.media_ink(ink) } else { faint }, None) && can {
                ui.act(self.command(MediaCommand::Previous));
                hit = true;
            }
            x += small_b + gap;
        }
        if ui.icon_button([x, cy - play_b / 2.0, play_b, play_b], if playing { glyph::PAUSE } else { glyph::PLAY }, 14.0, ui.media_ink(ink), None) {
            ui.act(self.command(MediaCommand::TogglePlayPause));
            hit = true;
        }
        x += play_b + gap;
        if full {
            let can = flag(m, "canNext");
            if ui.icon_button([x, cy - small_b / 2.0, small_b, small_b], glyph::NEXT, 12.0, if can { ui.media_ink(ink) } else { faint }, None) && can {
                ui.act(self.command(MediaCommand::Next));
                hit = true;
            }
        }
        hit
    }
}

impl DockWidget for Media {
    fn expanded(&mut self, ui: &mut Ui, r: [f32; 4]) -> bool {
        let cx = ui.cx;
        let m = cx.data.get(self.topic());
        let (text_c, muted) = (cx.theme.text, cx.theme.muted);
        // No card of its own: the window behind it (island backdrop, pinned glass) is the background.
        let card_click = ui.clicked(r);
        let pad = 14.0;
        let side = 64.0;
        let art = [ui.at(r, pad, side), r[1] + pad, side, side];
        let thumb = text(m, "thumbnail");
        ui.quad(Quad::new(art[0], art[1], side, side, cx.theme.card_hover).radius(12.0));
        // The floating player's own key: the one its small card already loaded.
        if thumb.is_empty() || !ui.picture(&crate::island::cover_key(thumb), thumb, art, true, 12.0) {
            ui.music_note(art, text_c);
        }
        let tx = pad + side + 12.0;
        let tw = r[2] - tx - pad;
        let title = match text(m, "title") {
            "" => cx.t("media.notPlaying"),
            t => t,
        };
        let second = match text(m, "artist") {
            "" => source_name(text(m, "sourceApp")),
            a => a.to_string(),
        };
        ui.label(title, 15.0, 700, ui.at(r, tx, tw), tw, art[1] + 20.0, Align::Start, text_c);
        ui.label(&second, 12.0, 400, ui.at(r, tx, tw), tw, art[1] + 40.0, Align::Start, muted);
        // Seek bar with both times, then the transport centred under it.
        let sy = art[1] + side + 14.0;
        let seek = [r[0] + pad, sy, r[2] - 2.0 * pad, 4.0];
        let dur = num(m, "durationMs").unwrap_or(0.0);
        if dur > 0.0 {
            self.seek_bar(ui, seek, m);
            let pos = self.position(m);
            ui.label_ltr(&format::clock(pos as f64 / 1000.0), 10.5, 500, seek[0], seek[2], sy + 14.0, Align::Start, muted);
            ui.label_ltr(&format::clock(dur / 1000.0), 10.5, 500, seek[0], seek[2], sy + 14.0, Align::End, muted);
        }
        let ty = r[1] + r[3] - 26.0;
        let mid = r[0] + r[2] / 2.0;
        let ink = ui.media_ink(text_c);
        let playing = text(m, "status") == "Playing";
        let mut hit = false;
        if ui.icon_button([mid - 66.0, ty - 16.0, 32.0, 32.0], glyph::PREV, 15.0, ink, None) {
            ui.act(self.command(MediaCommand::Previous));
            hit = true;
        }
        if ui.icon_button([mid - 20.0, ty - 20.0, 40.0, 40.0], if playing { glyph::PAUSE } else { glyph::PLAY }, 20.0, ink, None) {
            ui.act(self.command(MediaCommand::TogglePlayPause));
            hit = true;
        }
        if ui.icon_button([mid + 34.0, ty - 16.0, 32.0, 32.0], glyph::NEXT, 15.0, ink, None) {
            ui.act(self.command(MediaCommand::Next));
            hit = true;
        }
        self.wheel(ui, r, m);
        self.badge(ui, r, m);
        let on_seek = ui.hovered([seek[0], seek[1] - 8.0, seek[2], 20.0]);
        if card_click && !hit && !on_seek {
            ui.toggle_flyout = true;
        }
        if playing {
            ui.wake_in(0.5);
        }
        true
    }

    fn tile(&mut self, ui: &mut Ui, r: [f32; 4], span: Span) {
        let cx = ui.cx;
        let m = cx.data.get(self.topic());
        let idle = !flag(m, "available") || text(m, "title").is_empty();
        let (text_c, muted_c) = (cx.theme.text, cx.theme.muted);
        let (font, small) = (cx.size.font, cx.size.small);
        let cy = r[1] + r[3] / 2.0;
        let art_side = r[3] - 8.0;
        let art = [ui.at(r, 4.0, art_side), r[1] + 4.0, art_side, art_side];
        let inner_radius = (cx.card_radius - 4.0).max(6.0);
        if idle && self.spotify {
            // Nothing in it (or Spotify closed): the whole tile opens it.
            let web = self.web(ui, m).is_some();
            if ui.card(r, true) {
                // Its playlists, once connected: one click starts Spotify and the music.
                if web { ui.toggle_flyout = true } else { ui.act(Act::OpenSpotify) }
            }
            ui.quad(Quad::new(art[0], art[1], art[2], art[3], cx.theme.card_hover).radius(inner_radius));
            ui.music_note(art, text_c);
            let x = art_side + 12.0;
            let w = r[2] - x - 8.0;
            let up = if span == Span::One { 0.0 } else { crate::widgets::ls(7.0) };
            ui.label("Spotify", font, 600, ui.at(r, x, w), w, cy - up, Align::Start, text_c);
            if span != Span::One {
                ui.label(cx.t("media.notPlaying"), small, 400, ui.at(r, x, w), w, cy + crate::widgets::ls(8.0), Align::Start, muted_c);
            }
            return;
        }
        if idle {
            ui.card(r, false);
            ui.quad(Quad::new(art[0], art[1], art[2], art[3], cx.theme.card_hover).radius(inner_radius));
            ui.music_note(art, text_c);
            // The artwork opens Liner (the WebView's « Open Liner » button).
            if ui.clicked(art) {
                ui.act(Act::OpenLiner);
            }
            let x = art_side + 12.0;
            let w = r[2] - x - 8.0;
            if span == Span::One {
                ui.label(cx.t("media.notPlaying"), font, 600, ui.at(r, x, w), w, cy, Align::Start, text_c);
            } else {
                ui.label(cx.t("media.notPlaying"), font, 600, ui.at(r, x, w), w, cy - crate::widgets::ls(7.0), Align::Start, text_c);
                ui.label(cx.t("media.hint"), small, 400, ui.at(r, x, w), w, cy + crate::widgets::ls(8.0), Align::Start, muted_c);
            }
            return;
        }
        let thumb = text(m, "thumbnail");
        let full = span != Span::One;
        let seek = full && flag(m, "canSeek") && num(m, "durationMs").unwrap_or(0.0) > 0.0;
        // Card first (the click lands on it unless a control took it).
        let card_click = ui.card(r, true);
        let backdrop = ui.backdrop_cover && !thumb.is_empty();
        let on_cover = backdrop || (!thumb.is_empty() && full && ui.picture(&hash_key("cover", thumb), thumb, r, true, cx.card_radius));
        if on_cover && !backdrop {
            // `.lb-cover-scrim`: keeps white text readable over any cover.
            ui.quad(Quad::new(r[0], r[1], r[2], r[3], [0.0; 4]).radius(cx.card_radius).ramp(1.0, [0.0, 0.55, 1.0], [[0.0, 0.0, 0.0, 0.62], [0.0, 0.0, 0.0, 0.42], [0.0, 0.0, 0.0, 0.3]]));
        } else {
            ui.quad(Quad::new(art[0], art[1], art[2], art[3], cx.theme.card_hover).radius(inner_radius));
            if thumb.is_empty() || !ui.picture(&hash_key("cover", thumb), thumb, art, true, inner_radius) {
                ui.music_note(art, text_c);
            }
        }
        let (ink, ink2) = if on_cover { ([1.0; 4], [1.0, 1.0, 1.0, 0.72]) } else { (text_c, muted_c) };
        let corner = [ui.at(r, r[2] - 20.0, 16.0), r[1] + 3.0, 16.0, 16.0];
        // The corner button only shows under the pointer: always there, it was clicked by mistake. Spotify's widget has none.
        let hit = self.transport(ui, r, m, full, on_cover) | (!self.spotify && ui.hovered(corner));
        if !self.spotify && ui.hovered(r) {
            open_source(ui, corner, m, ui.media_ink(ink));
        }
        let lift = if seek { 3.0 } else { 0.0 };
        let x = if on_cover { 12.0 } else { art_side + 12.0 };
        let tw = if full { 24.0 * 2.0 + 28.0 + 16.0 + 16.0 } else { 28.0 + 16.0 };
        let w = (r[2] - x - tw).max(10.0);
        let second = match text(m, "artist") {
            "" => source_name(text(m, "sourceApp")),
            a => a.to_string(),
        };
        ui.label(text(m, "title"), font, 600, ui.at(r, x, w), w, cy - crate::widgets::ls(7.0) - lift, Align::Start, ink);
        // A wide tile shows the sung line in place of the artist (same LRCLIB lines as the floating player).
        let mut line = None;
        if full && cx.settings.show_lyrics {
            let key = lyrics_key(text(m, "artist"), text(m, "title"));
            if key != self.asked {
                self.asked = key.clone();
                let dur_ms = num(m, "durationMs").unwrap_or(0.0).round() as i64;
                ui.act(Act::Lyrics(text(m, "artist").into(), text(m, "title").into(), text(m, "album").into(), dur_ms, text(m, "sourceApp").into()));
            }
            let ly = cx.data.get("lyrics");
            if ly.get("key").and_then(Value::as_str) == Some(key.as_str()) {
                let lines = ly.get("lines").and_then(|l| serde_json::from_value(l.clone()).ok()).unwrap_or_default();
                self.lines = (key.clone(), lines);
            }
            if self.lines.0 == key {
                let lines = self.lines.1.clone();
                if !lines.is_empty() {
                    let pos = self.position(m);
                    let i = lucent_core::providers::lyrics::current(&lines, pos);
                    let next = lines.get(i.map_or(0, |i| i + 1)).map(|n| n.0);
                    if let (Some(n), true) = (next, text(m, "status") == "Playing") {
                        ui.wake_in(((n - pos).max(30) as f32) / 1000.0);
                    }
                    // The line lit whole once it starts; a line wider than the tile scrolls over its time (`progress`).
                    let t = i.map_or(0.0, |i| lucent_core::providers::lyrics::sung(&lines, i, pos));
                    let p = i.map_or(0.0, |i| lucent_core::providers::lyrics::progress(&lines, i, pos));
                    let sung_line = i.map(|i| lines[i].1.clone()).filter(|t| !t.is_empty());
                    if sung_line.is_some() && t < 1.0 && text(m, "status") == "Playing" {
                        ui.wake_in(1.0 / 60.0);
                    }
                    // The ♪ of an instrumental gap is not sung: drawn whole.
                    line = Some(match sung_line {
                        Some(l) => (l, t, p),
                        None => ("♪".into(), 1.0, 1.0),
                    });
                }
            }
        }
        let web = self.web(ui, m);
        let mut added = false;
        match line {
            Some((l, t, p)) => {
                let full_w = ui.measure(&l, small, 700);
                let x0 = ui.at(r, x, w);
                if full_w > w {
                    // Too long: it slides right to left as it is sung, held still at both ends (the floating player's way).
                    let off = (full_w - w) * ((p - 0.15) / 0.7).clamp(0.0, 1.0);
                    let lx = if cx.rtl { x0 + w - full_w + off } else { x0 - off };
                    ui.clipped([x0, r[1], w, r[3]], |ui| ui.karaoke(&l, small, 700, lx, cy + crate::widgets::ls(8.0) - lift, ink, t));
                    if text(m, "status") == "Playing" {
                        ui.wake_in(1.0 / 60.0);
                    }
                    0.0
                } else {
                    let lx = if cx.rtl { x0 + w - full_w } else { x0 };
                    ui.karaoke(&l, small, 700, lx, cy + crate::widgets::ls(8.0) - lift, ink, t)
                }
            }
            None => {
                let y2 = cy + crate::widgets::ls(8.0) - lift;
                let b = [ui.at(r, x + w - 16.0, 16.0), y2 - 8.0, 16.0, 16.0];
                let room = match web {
                    Some(v) if full && addable(v, m).is_some() => {
                        added = self.quick_add(ui, b, v, m, ui.media_ink(ink)) | ui.hovered(b);
                        w - 18.0
                    }
                    _ => w,
                };
                ui.label(&second, small, 400, ui.at(r, x, room), room, y2, Align::Start, ink2)
            }
        };
        if seek {
            let inset = cx.card_radius.min(14.0);
            let line = [r[0] + inset, r[1] + r[3] - 6.0, r[2] - 2.0 * inset, 3.0];
            if self.spotify {
                // Spotify's tile only shows the time: it was moved by accident. Seeking is the flyout's.
                let frac = self.position(m) as f32 / num(m, "durationMs").unwrap_or(1.0) as f32;
                let accent = ui.t().accent;
                ui.progress_ltr(line, frac, accent);
            } else {
                self.seek_bar(ui, line, m);
            }
        }
        self.wheel(ui, r, m);
        self.badge(ui, r, m);
        if card_click && !hit && !added {
            ui.toggle_flyout = true;
        }
    }

    fn flyout_width(&self, _cx: &Cx) -> Option<f32> {
        Some(280.0)
    }

    /// The playlists: asked for, or because nothing plays yet.
    fn side_width(&self, cx: &Cx) -> Option<f32> {
        let signed_in = self.spotify && flag(cx.data.get("spotify:web"), "signedIn");
        (signed_in && (self.lists || text(cx.data.get(self.topic()), "title").is_empty())).then_some(260.0)
    }

    fn side(&mut self, ui: &mut Ui, r: [f32; 4]) {
        let w = ui.cx.data.get("spotify:web");
        self.web_lists(ui, r, w);
    }

    fn opened(&mut self, _acts: &mut Vec<Act>) {
        self.lists = false;
    }

    fn flyout(&mut self, ui: &mut Ui, r: [f32; 4]) -> f32 {
        let cx = ui.cx;
        let m = cx.data.get(self.topic());
        let (text_c, muted_c, track, hover) = (cx.theme.text, cx.theme.muted, cx.theme.track, cx.theme.card_hover);
        let (font, small) = (cx.size.font, cx.size.small);
        let mut y = r[1];
        let side = r[2];
        let web = self.web(ui, m);
        // Just opened: the shuffle or the lists may have changed in Spotify itself.
        let old = |t: Option<Instant>, s: f32| t.is_none_or(|t| t.elapsed().as_secs_f32() > s);
        if web.is_some() && old(self.drawn, 1.0) && old(self.web_at, 10.0) {
            self.web_at = Some(Instant::now());
            ui.act(Act::SpotifyWeb(SpotifyOp::Read(false)));
        }
        self.drawn = Some(Instant::now());
        // On a desktop card there is no second one: the playlists take the cover's place.
        let lists = web.filter(|_| self.lists && !ui.open);
        // « Ambiance Musique »: the cover's own colour glows under it.
        // (that colour is the main player's: not under another cover)
        let same_cover = !self.spotify || text(m, "thumbnail") == text(cx.data.get("media:state"), "thumbnail");
        if let Some(c) = Some(cx.data.get("ambient:palette")).filter(|_| same_cover).and_then(|p| p.get(0)).and_then(|c| serde_json::from_value::<[f32; 3]>(c.clone()).ok()) {
            ui.quad(Quad::new(r[0] + 8.0, y + 14.0, side - 16.0, side - 8.0, [c[0], c[1], c[2], 0.55]).radius(18.0).soft(22.0));
        }
        ui.quad(Quad::new(r[0], y, side, side, hover).radius(12.0));
        let thumb = text(m, "thumbnail");
        if let Some(w) = lists {
            self.web_lists(ui, [r[0] + 4.0, y + 6.0, side - 8.0, side - 12.0], w);
        } else if thumb.is_empty() || !ui.picture(&hash_key("cover", thumb), thumb, [r[0], y, side, side], true, 12.0) {
            ui.music_note([r[0], y, side, side], text_c);
        }
        y += side + 12.0;
        let title = match text(m, "title") {
            "" => cx.t("media.notPlaying"),
            t => t,
        };
        ui.label(title, font, 600, r[0], r[2], y + 8.0, Align::Start, text_c);
        y += 18.0;
        let second = match text(m, "artist") {
            "" => source_name(text(m, "sourceApp")),
            a => a.to_string(),
        };
        ui.label(&second, small, 400, r[0], r[2], y + 8.0, Align::Start, muted_c);
        y += 26.0;
        if flag(m, "canSeek") && num(m, "durationMs").unwrap_or(0.0) > 0.0 {
            self.seek_bar(ui, [r[0], y, r[2], 4.0], m);
            let pos = self.position(m);
            let dur = num(m, "durationMs").unwrap_or(0.0) as i64;
            y += 14.0;
            ui.label_ltr(&format::clock(pos as f64 / 1000.0), small, 500, r[0], r[2], y, Align::Start, muted_c);
            ui.label_ltr(&format::clock(dur as f64 / 1000.0), small, 500, r[0], r[2], y, Align::End, muted_c);
            y += 14.0;
        }
        // Transport, centred, left to right.
        let playing = text(m, "status") == "Playing";
        let cyt = y + 22.0;
        let mid = r[0] + r[2] / 2.0;
        let faint = with_alpha(text_c, 0.3);
        let ink = ui.media_ink(text_c);
        let (cp, cn) = (flag(m, "canPrevious"), flag(m, "canNext"));
        if ui.icon_button([mid - 22.0 - 16.0 - 36.0, cyt - 18.0, 36.0, 36.0], glyph::PREV, 16.0, if cp { ink } else { faint }, None) && cp {
            ui.act(self.command(MediaCommand::Previous));
        }
        if ui.icon_button([mid - 22.0, cyt - 22.0, 44.0, 44.0], if playing { glyph::PAUSE } else { glyph::PLAY }, 20.0, ink, None) {
            ui.act(self.command(MediaCommand::TogglePlayPause));
        }
        if ui.icon_button([mid + 22.0 + 16.0, cyt - 18.0, 36.0, 36.0], glyph::NEXT, 16.0, if cn { ink } else { faint }, None) && cn {
            ui.act(self.command(MediaCommand::Next));
        }
        y += 44.0;
        if self.spotify {
            y += 12.0;
            y += self.web_rows(ui, r, y, web, m);
        }
        if flag(m, "isLiner") {
            y += 12.0;
            let b = [r[0], y, r[2], 32.0];
            ui.quad(Quad::new(b[0], b[1], b[2], b[3], if ui.hovered(b) { hover } else { track }).radius(8.0));
            ui.label(cx.t("media.showLiner"), 12.0, 600, b[0], b[2], b[1] + 16.0, Align::Center, text_c);
            if ui.clicked(b) {
                ui.act(Act::OpenLiner);
            }
            y += 32.0;
        }
        y - r[1]
    }

    fn needs(&self, _open: bool) -> Vec<Need> {
        vec![Need::Media]
    }

    fn tick(&self, cx: &Cx, open: bool) -> Option<f32> {
        let m = cx.data.get(self.topic());
        let playing = text(m, "status") == "Playing";
        let seek = flag(m, "canSeek") && num(m, "durationMs").unwrap_or(0.0) > 0.0;
        if !playing || !seek || text(m, "title").is_empty() {
            return None;
        }
        // About one step per 0.4 px of a ~180 px bar: duration / 400, between 0.1 and 1 s (`useNow` in SeekBar).
        let dur = num(m, "durationMs").unwrap_or(0.0) as f32 / 1000.0;
        let every = (dur / 400.0).clamp(0.1, 1.0);
        Some(if open { every.min(0.5) } else { every })
    }
}

/// `FrameConfig` of the note `media-frame:<instance>`.
#[derive(Clone, Debug, PartialEq)]
struct FrameConfig {
    /// `file` (a frame file name), `url`, `preset` (aurora / dusk / mono) or none.
    source: Option<(String, String)>,
    cover: bool,
    ratio: f32,
}

impl Default for FrameConfig {
    fn default() -> FrameConfig {
        FrameConfig { source: Some(("preset".into(), "aurora".into())), cover: true, ratio: 1.0 }
    }
}

fn shape_ratio(shape: &str) -> f32 {
    match shape {
        "banner" => 5.0 / 2.0,
        "wide" => 16.0 / 9.0,
        _ => 1.0,
    }
}

/// Widest an Image widget gets: 5x the widest shape (banner, 5:2).
pub const FRAME_MAX_RATIO: f32 = 12.5;

/// The picture file an Image widget shows, from its note in `data`.
pub fn frame_file(data: &crate::widgets::Data, instance: &str) -> Option<String> {
    let raw = data.get(&format!("note:media-frame:{instance}")).as_str()?;
    parse_frame(raw).source.filter(|(k, _)| k == "file").map(|(_, n)| n)
}

pub fn frame_ratio(data: &crate::widgets::Data, instance: &str) -> f32 {
    data.get(&format!("note:media-frame:{instance}")).as_str().map_or(1.0, |raw| if raw.is_empty() { 1.0 } else { parse_frame(raw).ratio })
}

/// The note with its width (`ratio`, tile heights) replaced; the rest kept as written.
pub fn frame_with_ratio(data: &crate::widgets::Data, instance: &str, ratio: f32) -> String {
    let raw = data.get(&format!("note:media-frame:{instance}")).as_str().unwrap_or_default();
    let mut v = serde_json::from_str::<Value>(raw).ok().filter(Value::is_object).unwrap_or_else(|| frame_json(&FrameConfig::default(), "square").parse().unwrap_or_default());
    v["ratio"] = json!(ratio.clamp(1.0, FRAME_MAX_RATIO));
    v.to_string()
}

fn parse_frame(raw: &str) -> FrameConfig {
    let Ok(v) = serde_json::from_str::<Value>(raw) else { return FrameConfig::default() };
    let d = FrameConfig::default();
    let source = match v.get("source") {
        None => d.source,
        Some(Value::Null) => None,
        Some(s) => match text(s, "kind") {
            "file" => Some(("file".into(), text(s, "name").into())),
            "url" => Some(("url".into(), text(s, "url").into())),
            "preset" => Some(("preset".into(), text(s, "id").into())),
            _ => None,
        },
    };
    let ratio = num(&v, "ratio").map(|r| r as f32).unwrap_or_else(|| shape_ratio(text(&v, "shape"))).clamp(1.0, FRAME_MAX_RATIO);
    FrameConfig { source, cover: text(&v, "fit") != "contain", ratio }
}

fn frame_json(c: &FrameConfig, shape: &str) -> String {
    let source = match &c.source {
        Some((k, v)) if k == "file" => json!({ "kind": "file", "name": v }),
        Some((k, v)) if k == "url" => json!({ "kind": "url", "url": v }),
        Some((_, v)) => json!({ "kind": "preset", "id": v }),
        None => Value::Null,
    };
    json!({ "source": source, "fit": if c.cover { "cover" } else { "contain" }, "shape": shape, "ratio": c.ratio }).to_string()
}

/// The three preset gradients (`.lb-frame-*`, 120deg in OKLCH).
fn preset_colors(id: &str) -> [lucent_render::Rgba; 3] {
    match id {
        "dusk" => [oklch(0.58, 0.19, 25.0, 1.0), oklch(0.42, 0.17, 320.0, 1.0), oklch(0.74, 0.13, 70.0, 1.0)],
        "mono" => [oklch(0.22, 0.01, 270.0, 1.0), oklch(0.48, 0.01, 270.0, 1.0), oklch(0.30, 0.01, 270.0, 1.0)],
        _ => [oklch(0.62, 0.17, 160.0, 1.0), oklch(0.48, 0.20, 265.0, 1.0), oklch(0.70, 0.15, 200.0, 1.0)],
    }
}

const PRESETS: [(&str, &str); 3] = [("aurora", "frame.preset.aurora"), ("dusk", "frame.preset.dusk"), ("mono", "frame.preset.mono")];
const SHAPES: [(&str, &str); 3] = [("square", "frame.square"), ("wide", "frame.wide"), ("banner", "frame.banner")];

#[derive(Default)]
struct Frame {
    /// Parsed from the note; parsed again whenever the note changes (a picked picture, an edge drag).
    config: Option<FrameConfig>,
    raw: Option<String>,
    asked: bool,
}

impl Frame {
    fn config(&mut self, cx: &Cx) -> FrameConfig {
        if let Some(raw) = cx.data.get(&format!("note:media-frame:{}", cx.instance)).as_str() {
            if self.raw.as_deref() != Some(raw) {
                self.raw = Some(raw.to_string());
                self.config = Some(if raw.is_empty() { FrameConfig::default() } else { parse_frame(raw) });
            }
        }
        self.config.clone().unwrap_or_default()
    }
}

impl DockWidget for Frame {
    fn width(&mut self, cx: &Cx, _m: &mut dyn Measure, _span: Span, size: &Size) -> f32 {
        tile_height(size) * self.config(cx).ratio
    }

    fn tile(&mut self, ui: &mut Ui, r: [f32; 4], _span: Span) {
        let cx = ui.cx;
        if !self.asked {
            self.asked = true;
            ui.act(Act::LoadNote(format!("media-frame:{}", cx.instance)));
        }
        let c = self.config(cx);
        let radius = cx.card_radius;
        if ui.card(r, true) {
            ui.toggle_flyout = true;
        }
        match &c.source {
            Some((k, id)) if k == "preset" => {
                let [a, b, d] = preset_colors(id);
                ui.quad(Quad::new(r[0], r[1], r[2], r[3], a).radius(radius).ramp(2.0, [0.0, 0.5, 1.0], [a, b, d]));
            }
            Some((k, name)) if k == "file" => {
                let key = format!("frame:{name}");
                let shown = if c.cover { ui.picture_framed(&key, name, r, radius) } else { ui.picture(&key, name, r, false, radius) };
                if !shown {
                    ui.glyph(glyph::PHOTO, 16.0, r[0] + r[2] / 2.0, r[1] + r[3] / 2.0, cx.theme.muted);
                }
            }
            // shortcut: web image URLs are not fetched by the native dock (placeholder); fetch through the providers' HTTP client if wanted.
            _ => ui.glyph(glyph::PHOTO, 16.0, r[0] + r[2] / 2.0, r[1] + r[3] / 2.0, cx.theme.muted),
        }
        // Concentric glass rim.
        ui.quad(Quad::new(r[0], r[1], r[2], r[3], [0.0; 4]).radius(radius).border(1.0, [1.0, 1.0, 1.0, 0.14]));
    }

    fn flyout_width(&self, _cx: &Cx) -> Option<f32> {
        Some(260.0)
    }

    fn flyout(&mut self, ui: &mut Ui, r: [f32; 4]) -> f32 {
        let cx = ui.cx;
        let mut c = self.config(cx);
        let (text_c, muted_c, track, hover, accent) = (cx.theme.text, cx.theme.muted, cx.theme.track, cx.theme.card_hover, cx.theme.accent);
        let small = cx.size.small;
        let mut y = r[1];
        let mut changed = false;
        // Presets: three swatches.
        ui.label(cx.t("frame.presets"), small, 600, r[0], r[2], y + 8.0, Align::Start, muted_c);
        y += 20.0;
        let sw = (r[2] - 16.0) / 3.0;
        for (i, (id, label)) in PRESETS.iter().enumerate() {
            let b = [ui.at(r, i as f32 * (sw + 8.0), sw), y, sw, 52.0];
            let [a, m, d] = preset_colors(id);
            ui.quad(Quad::new(b[0], b[1], b[2], 36.0, a).radius(8.0).ramp(2.0, [0.0, 0.5, 1.0], [a, m, d]));
            if c.source.as_ref().is_some_and(|(k, v)| k == "preset" && v == id) {
                ui.quad(Quad::new(b[0], b[1], b[2], 36.0, [0.0; 4]).radius(8.0).border(2.0, accent));
            }
            ui.label(cx.t(label), small, 500, b[0], b[2], b[1] + 46.0, Align::Center, text_c);
            if ui.clicked(b) {
                c.source = Some(("preset".into(), (*id).into()));
                changed = true;
            }
        }
        y += 64.0;
        // Shape, then fit: segmented rows.
        let segmented = |ui: &mut Ui, y: f32, items: &[(&str, &'static str)], on: &dyn Fn(&str) -> bool| -> Option<String> {
            let w = (r[2] - 4.0 * (items.len() as f32 - 1.0)) / items.len() as f32;
            let mut out = None;
            for (i, (id, label)) in items.iter().enumerate() {
                let b = [ui.at(r, i as f32 * (w + 4.0), w), y, w, 28.0];
                let sel = on(id);
                ui.quad(Quad::new(b[0], b[1], b[2], b[3], if sel { with_alpha(accent, 0.9) } else if ui.hovered(b) { hover } else { track }).radius(8.0));
                ui.label(cx.t(label), small, 600, b[0], b[2], b[1] + 14.0, Align::Center, if sel { [1.0; 4] } else { text_c });
                if ui.clicked(b) {
                    out = Some((*id).to_string());
                }
            }
            out
        };
        let ratio = c.ratio;
        let picked_shape = segmented(ui, y, &SHAPES, &|id| (shape_ratio(id) - ratio).abs() < 0.01);
        y += 36.0;
        let cover = c.cover;
        let picked_fit = segmented(ui, y, &[("cover", "frame.cover"), ("contain", "frame.contain")], &|id| (id == "cover") == cover);
        y += 28.0;
        let mut shape = SHAPES.iter().find(|(id, _)| (shape_ratio(id) - c.ratio).abs() < 0.01).map_or("square", |s| s.0).to_string();
        if let Some(s) = picked_shape {
            c.ratio = shape_ratio(&s);
            shape = s;
            changed = true;
        }
        if let Some(f) = picked_fit {
            c.cover = f == "cover";
            changed = true;
        }
        if changed && self.config.as_ref() != Some(&c) {
            ui.act(Act::NoteSave(format!("media-frame:{}", cx.instance), frame_json(&c, &shape)));
            self.config = Some(c);
        }
        y - r[1]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_song_is_added_only_when_both_agree_on_it() {
        let m = json!({ "title": "Song" });
        let w = |name: &str, saved: Value| json!({ "track": { "uri": "spotify:track:1", "name": name }, "target": { "id": "p", "name": "Rock" }, "saved": saved });
        assert_eq!(addable(&w("Song", json!(false)), &m).as_deref(), Some("spotify:track:1"));
        assert_eq!(addable(&w("The one before", json!(false)), &m), None, "Spotify's servers are late");
        assert_eq!(addable(&w("Song", Value::Null), &m), None, "unknown: no button");
        assert_eq!(addable(&json!({ "track": null, "saved": false }), &m), None);
        assert_eq!((target_id(&w("Song", json!(false))).as_deref(), target_id(&json!({ "target": null }))), (Some("p"), None));
    }

    #[test]
    fn an_answer_without_the_switches_is_asked_again() {
        let (song, nothing) = (json!({ "title": "Song" }), json!({ "title": "" }));
        let none = json!({ "signedIn": true, "shuffle": null });
        assert!(unsettled(&none, &song), "no player known yet");
        assert!(!unsettled(&none, &nothing), "Spotify closed");
        assert!(unsettled(&json!({ "signedIn": true, "error": "offline" }), &nothing));
        assert!(!unsettled(&json!({ "signedIn": true, "shuffle": false }), &song));
        assert!(!unsettled(&json!({ "signedIn": false }), &song) && !unsettled(&Value::Null, &song));
    }

    #[test]
    fn spotifys_widget_has_its_own_state_and_buttons() {
        let (any, spotify) = (Media::default(), Media { spotify: true, ..Default::default() });
        assert_eq!((any.topic(), spotify.topic()), ("media:state", "spotify:state"));
        assert!(matches!(any.command(MediaCommand::Next), Act::Media(MediaCommand::Next)));
        assert!(matches!(spotify.command(MediaCommand::Next), Act::Spotify(MediaCommand::Next)));
        assert!(is_player("spotify") && is_player("media") && !is_player("media-frame"));
    }

    #[test]
    fn source_names_and_mixer_keys_match_the_webview() {
        assert_eq!(exe_key("Spotify.exe"), "spotify");
        assert_eq!(exe_key("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify"), "spotify");
        assert_eq!(exe_key(r"C:\Apps\MSEdge.exe"), "msedge");
        assert_eq!(source_name("Spotify.exe"), "Spotify");
        assert_eq!(source_name("spotifast.exe"), "Spotifast");
        assert_eq!(source_name("Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic"), "Media Player");
        assert_eq!(source_name("Deezer.62021768415AF_q7m17pa7q8kj0!Deezer.Music"), "Deezer");
        assert_eq!(source_name("Vlc.exe"), "Vlc");
        assert!(same_app(&exe_key("com.hkamori.liner"), &exe_key("Liner.exe")));
        assert!(same_app("spotify", "spotify") && !same_app("spotify", "") && !same_app("com.a.b", "a"));
    }

    #[test]
    fn the_live_position_runs_only_while_playing() {
        let m = json!({ "status": "Playing", "positionMs": 1000, "positionAt": 10_000, "durationMs": 5000 });
        assert_eq!(live_position(&m, 12_000), 3000);
        assert_eq!(live_position(&m, 99_000), 5000, "capped at the duration");
        let p = json!({ "status": "Paused", "positionMs": 1000, "positionAt": 10_000, "durationMs": 5000 });
        assert_eq!(live_position(&p, 12_000), 1000);
    }

    #[test]
    fn frame_notes_round_trip() {
        let c = parse_frame(r#"{"source":{"kind":"file","name":"frame-1.gif"},"fit":"contain","shape":"wide"}"#);
        assert_eq!(c.source, Some(("file".into(), "frame-1.gif".into())));
        assert!(!c.cover && (c.ratio - 16.0 / 9.0).abs() < 1e-6);
        assert_eq!(parse_frame(&frame_json(&c, "wide")), c);
        assert_eq!(parse_frame("{bad"), FrameConfig::default());
        assert_eq!(parse_frame(r#"{"source":null,"ratio":40}"#).ratio, FRAME_MAX_RATIO);
    }
}
