//! The visibility watcher, one thread for every dock: lucent-core's foreground-only fullscreen rule (`should_hide_for`,
//! woken at once by the sentinel's EVENT_SYSTEM_FOREGROUND hook, 150 ms fallback poll) and its auto-hide state machine
//! (`AutoHide`, 35 ms polls near a dock or mid-slide, 100 ms otherwise), plus monitor hot-plug detection. It only
//! decides; the event loop shows, hides and slides the windows.

use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use lucent_core::win32::dock::{
    AUTO_HIDE_IDLE_POLL, AUTO_HIDE_MARGIN, AUTO_HIDE_POLL, AutoHide, AutoHideEffect, AutoHideSample, DockEdge, EdgeDwell, ForegroundInfo, SHELL_CLASSES, StaleHold, at_reveal_edge,
    d3d_fullscreen, foreground_info, game_fullscreen, in_edge_gap, near_any, should_hide_for,
};
use parking_lot::Mutex;
use windows::Win32::Foundation::{LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, IsIconic, IsWindowVisible};
use windows::core::BOOL;
use winit::event_loop::EventLoopProxy;

fn buttons_down() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON};
    unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) < 0 || GetAsyncKeyState(VK_RBUTTON.0 as i32) < 0 }
}

const FULLSCREEN_POLL: Duration = Duration::from_millis(150);
/// How often the windows on each screen are looked at (a foreground change looks at once).
const BARE_POLL: Duration = Duration::from_millis(200);
const MONITOR_POLL: Duration = Duration::from_millis(500);
/// Cursor polls stay fast within this many physical px of a dock (as the Tauri watcher's `POLL_NEAR_PX`).
const NEAR_PX: i32 = 240;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// Dock `index` is behind a fullscreen app on its monitor (true) or not any more.
    Fullscreen(usize, bool),
    AutoHide(usize, AutoHideEffect),
    /// Whatever keeps dock `index` open was left behind (`StaleHold`): close it.
    ReleaseHolds(usize),
    /// Monitors were added, removed or moved, or a work area changed. True when a screen itself changed (not just its
    /// work area).
    Monitors(bool),
    /// Every 500 ms (taskbar re-hide).
    Tick,
    /// A maximized or fullscreen app window is in front on dock `index`'s screen (the adaptive bar stretches).
    Maximized(usize, bool),
    /// « Mode jeu »: a game is in front (every dock steps back, Lucent goes quiet) or not any more.
    Game(bool),
    /// The edge clock of dock `index`: its bar is auto-hidden while a game or fullscreen app keeps another screen's bar
    /// away (true), or not any more.
    EdgeClock(usize, bool),
}

/// What the watcher knows of one dock (screen physical px), kept current by the event loop.
#[derive(Debug, Clone, Default)]
pub struct Dock {
    pub monitor: RECT,
    pub window: RECT,
    /// The capsule, an open menu, the preview card: what counts as "near the dock".
    pub rects: Vec<RECT>,
    pub scale: f64,
    /// Something open keeps it on screen.
    pub hold: bool,
    /// The event loop showed it itself (Win key): the watcher's auto-hide starts again from « shown ».
    pub revealed: bool,
    /// The dock window (kept above Windows' auto-hide taskbar).
    pub hwnd: isize,
    /// Its own edge when it differs per screen; `None` = the shared one.
    pub edge: Option<DockEdge>,
}

impl Dock {
    fn touches_reveal_edge(&self, cursor: POINT, edge: DockEdge) -> bool {
        let span = if edge.vertical() { (self.window.top, self.window.bottom) } else { (self.window.left, self.window.right) };
        at_reveal_edge(cursor, self.monitor, span, edge)
    }
}

#[derive(Default)]
struct State {
    generation: u64,
    docks: Vec<Dock>,
    auto_hide: bool,
    hide_on_fullscreen: bool,
    hide_on_maximized: bool,
    game_mode: bool,
    edge: Option<DockEdge>,
    /// « Seulement sur le bureau »: an app window in front slides the dock away like auto-hide.
    desktop_only: bool,
    show_on_bare_desktop: bool,
    /// Over a fullscreen app, the cursor resting at the docked edge brings the dock back until it leaves.
    fullscreen_reveal: bool,
    keep_others: bool,
    edge_clock: bool,
}

/// What `set_docks` needs besides the docks.
#[derive(Debug, Clone, Copy)]
pub struct Rules {
    pub auto_hide: bool,
    pub hide_on_fullscreen: bool,
    pub hide_on_maximized: bool,
    /// « Mode jeu »: a fullscreen game in front hides the dock on its screen (on every screen without `keep_others`).
    pub game_mode: bool,
    pub edge: DockEdge,
    pub desktop_only: bool,
    /// A screen with no app window in sight keeps its dock, auto-hide or not.
    pub show_on_bare_desktop: bool,
    pub fullscreen_reveal: bool,
    /// Only the screen a game or fullscreen app covers loses its dock, and for as long as it is covered.
    pub keep_others: bool,
    /// The bar's clock stays at the edge of a free screen while its bar is hidden and another screen is covered.
    pub edge_clock: bool,
}

#[derive(Clone)]
pub struct Watch {
    state: Arc<Mutex<State>>,
    poke: Sender<()>,
}

impl Watch {
    /// A new set of docks or rules: a new dock window starts over, one that stays keeps its state.
    pub fn set_docks(&self, docks: Vec<Dock>, r: Rules) {
        let mut s = self.state.lock();
        s.generation += 1;
        (s.docks, s.auto_hide, s.hide_on_fullscreen, s.edge, s.desktop_only, s.fullscreen_reveal, s.game_mode, s.keep_others) = (docks, r.auto_hide, r.hide_on_fullscreen, Some(r.edge), r.desktop_only, r.fullscreen_reveal, r.game_mode, r.keep_others);
        s.hide_on_maximized = r.hide_on_maximized;
        s.show_on_bare_desktop = r.show_on_bare_desktop;
        s.edge_clock = r.edge_clock;
        drop(s);
        self.poke();
    }

    pub fn update(&self, index: usize, f: impl FnOnce(&mut Dock)) {
        if let Some(d) = self.state.lock().docks.get_mut(index) {
            f(d);
        }
    }

    /// Foreground changed: check now.
    pub fn poke(&self) {
        let _ = self.poke.send(());
    }
}

pub fn start<E: From<Event> + Send + 'static + std::fmt::Debug>(proxy: EventLoopProxy<E>) -> Watch {
    let (poke, rx) = mpsc::channel();
    let watch = Watch { state: Arc::new(Mutex::new(State::default())), poke };
    let state = watch.state.clone();
    let _ = std::thread::Builder::new().name("lucent-watch".into()).spawn(move || run(state, rx, proxy));
    watch
}

struct PerDock {
    /// The dock window this state is about.
    hwnd: isize,
    full: bool,
    /// The window that covers this screen (`keep_others`), 0 when none.
    cover: isize,
    maximized: bool,
    auto: AutoHide,
    /// Shown over a fullscreen app by the edge (`fullscreen_reveal`).
    peek: bool,
    dwell: EdgeDwell,
    stale: StaleHold,
    /// A game or fullscreen app keeps this screen's bar away (an edge peek aside).
    covered: bool,
    /// What covers it is a remote desktop session: no edge clock elsewhere on its account.
    remote: bool,
    /// Its edge clock is wanted.
    clock: bool,
}

impl PerDock {
    fn new(hwnd: isize) -> Self {
        Self { hwnd, full: false, cover: 0, maximized: false, auto: AutoHide::default(), peek: false, dwell: EdgeDwell::default(), stale: StaleHold::default(), covered: false, remote: false, clock: false }
    }
}

/// The state after `set_docks`: a bar that is still the same window keeps what was decided about it. It is still hidden
/// or shown on the event loop's side, so starting over would never tell it to come back.
fn carry_over(mut old: Vec<PerDock>, docks: &[Dock]) -> Vec<PerDock> {
    docks
        .iter()
        .map(|d| match old.iter().position(|o| o.hwnd == d.hwnd) {
            // The edge clocks are asked for again.
            Some(i) => PerDock { clock: false, ..old.swap_remove(i) },
            None => PerDock::new(d.hwnd),
        })
        .collect()
}

/// « Seulement sur le bureau » (Lucent 2.1.5 `desktop_in_front`): the desktop, a shell surface (Start, Alt+Tab, the
/// tray) or Lucent itself is in front.
pub fn desktop_in_front(fg: Option<&ForegroundInfo>) -> bool {
    fg.is_none_or(|fg| fg.own_process || SHELL_CLASSES.contains(&fg.class.as_str()))
}

/// The adaptive bar's trigger: an app window in front on this screen, maximized or covering it.
pub fn maximized_on(fg: Option<&ForegroundInfo>, monitor: RECT) -> bool {
    fg.is_some_and(|fg| {
        let covers = fg.rect.left <= fg.monitor.left && fg.rect.top <= fg.monitor.top && fg.rect.right >= fg.monitor.right && fg.rect.bottom >= fg.monitor.bottom;
        !desktop_in_front(Some(fg)) && fg.monitor == monitor && (fg.zoomed || covers)
    })
}

/// `keep_others`: focus is on another screen (or the desktop, whose window spans them all), so whatever covered this
/// one may still do so.
fn elsewhere(fg: Option<&ForegroundInfo>, monitor: RECT) -> bool {
    fg.is_none_or(|f| f.monitor != monitor || matches!(f.class.as_str(), "Progman" | "WorkerW"))
}

/// Windows' Remote Desktop session window (also what UDS Client opens for PoliLabs).
fn remote_desktop(class: &str) -> bool {
    class == "TscShellContainerClass"
}

/// Window `hwnd` still covers `monitor`.
fn still_covers(hwnd: isize, monitor: RECT) -> bool {
    let h = windows::Win32::Foundation::HWND(hwnd as *mut _);
    let shown = unsafe { IsWindowVisible(h).as_bool() && !IsIconic(h).as_bool() };
    let info = if shown { foreground_info(h) } else { None };
    should_hide_for(info.as_ref(), monitor, true) || (game_fullscreen(info.as_ref(), true) && info.is_some_and(|f| f.monitor == monitor))
}

fn run<E: From<Event> + std::fmt::Debug>(state: Arc<Mutex<State>>, poke: Receiver<()>, proxy: EventLoopProxy<E>) {
    let send = |e: Event| proxy.send_event(e.into()).is_ok();
    let (mut generation, mut per): (u64, Vec<PerDock>) = (u64::MAX, Vec::new());
    let mut monitors = monitor_rects();
    let mut last_tick = Instant::now();
    let mut was_gaming = false;
    let (mut bare, mut bare_at): (Vec<bool>, Option<Instant>) = (Vec::new(), None);
    loop {
        let (docks, auto_hide, hide_full, hide_max, edge, desktop_only, reveal, game_mode, keep_others, show_bare, edge_clock) = {
            let mut s = state.lock();
            if s.generation != generation {
                generation = s.generation;
                bare_at = None;
                per = carry_over(std::mem::take(&mut per), &s.docks);
            }
            for (d, st) in s.docks.iter_mut().zip(per.iter_mut()) {
                if std::mem::take(&mut d.revealed) {
                    st.auto = AutoHide::default();
                }
            }
            (s.docks.clone(), s.auto_hide, s.hide_on_fullscreen, s.hide_on_maximized, s.edge.unwrap_or(DockEdge::Bottom), s.desktop_only, s.fullscreen_reveal, s.game_mode, s.keep_others, s.show_on_bare_desktop, s.edge_clock)
        };
        let now = Instant::now();
        let front = unsafe { GetForegroundWindow() };
        let fg = foreground_info(front);
        // SHQueryUserNotificationState only when a fullscreen hide is possible at all.
        let d3d = (hide_full || game_mode) && fg.is_some() && d3d_fullscreen();
        let cursor = crate::overlay::cursor().map(|(x, y)| POINT { x, y });
        // An app window in front: a desktop-only dock slides away (the edge still brings it back).
        let app_in_front = desktop_only && !desktop_in_front(fg.as_ref());
        // Screens that show nothing but the desktop: their dock stays, whatever is in front on another one.
        if !(show_bare && (auto_hide || desktop_only)) {
            bare.clear();
            bare_at = None;
        } else if bare_at.is_none_or(|t| now.duration_since(t) >= BARE_POLL) {
            bare = lucent_core::win32::apps_enum::bare_screens(&docks.iter().map(|d| d.monitor).collect::<Vec<_>>());
            bare_at = Some(now);
        }
        // Genie lock: the dock stays put while a window pours into it or back out (its icon is the target).
        let genie = lucent_core::win32::genie::busy();
        let mut fast = false;
        // « Mode jeu »: a fullscreen game in front; one in a window (a launcher too) changes nothing.
        let gaming = game_mode && game_fullscreen(fg.as_ref(), d3d);
        if gaming != was_gaming {
            was_gaming = gaming;
            if !send(Event::Game(gaming)) {
                return;
            }
        }
        for (i, (d, st)) in docks.iter().zip(per.iter_mut()).enumerate() {
            let edge = d.edge.unwrap_or(edge);
            let maximized = maximized_on(fg.as_ref(), d.monitor);
            let fullscreen = should_hide_for(fg.as_ref(), d.monitor, d3d);
            let mut full = (hide_full && fullscreen) || (hide_max && maximized);
            full |= gaming && (!keep_others || fg.as_ref().is_some_and(|f| f.monitor == d.monitor));
            if keep_others && docks.len() > 1 {
                if full {
                    st.cover = front.0 as isize;
                } else if st.cover != 0 && elsewhere(fg.as_ref(), d.monitor) && still_covers(st.cover, d.monitor) {
                    full = true;
                } else {
                    st.cover = 0;
                }
            } else {
                st.cover = 0;
            }
            st.covered = full;
            st.remote = st.cover != 0 && foreground_info(windows::Win32::Foundation::HWND(st.cover as *mut _)).is_some_and(|f| remote_desktop(&f.class));
            // `fullscreen_reveal`, over a fullscreen app: a still cursor at the docked edge (no button down) shows the dock
            // until the cursor leaves it, then it hides again.
            if full && reveal {
                if let Some(c) = cursor {
                    let margin = (AUTO_HIDE_MARGIN * d.scale).round() as i32;
                    let at_edge = d.touches_reveal_edge(c, edge);
                    if st.peek {
                        st.peek = at_edge || near_any(c, &d.rects, margin) || in_edge_gap(c, &d.rects, d.monitor, edge);
                    } else {
                        st.peek = st.dwell.step(at_edge, buttons_down(), c, now);
                    }
                    fast |= at_edge || st.peek;
                }
                full = !st.peek;
            } else {
                st.peek = false;
                st.dwell.reset();
            }
            // Never behind a fullscreen app: only a dock on screen is put back over the taskbar.
            if !full && d.hwnd != 0 && crate::overlay::keep_above_taskbar(windows::Win32::Foundation::HWND(d.hwnd as *mut _), d.window) {
                eprintln!("lucent-obsidian: dock {i} put back over the Windows taskbar");
            }
            if maximized != st.maximized {
                st.maximized = maximized;
                if !send(Event::Maximized(i, maximized)) {
                    return;
                }
            }
            if full != st.full {
                st.full = full;
                if full {
                    st.auto.settle();
                }
                if !send(Event::Fullscreen(i, full)) {
                    return;
                }
            }
            // Edge hover never reveals over a fullscreen app (aim flicks).
            let hides = (auto_hide || app_in_front) && !bare.get(i).copied().unwrap_or(false);
            // A menu, card or drag left open with the pointer away, no button down and another app in front.
            let margin = (AUTO_HIDE_MARGIN * d.scale).round() as i32;
            let left_open = (hides || full) && d.hold && !genie && !buttons_down() && fg.as_ref().is_none_or(|f| !f.own_process) && cursor.is_some_and(|c| !near_any(c, &d.rects, margin));
            if st.stale.step(left_open, now) && !send(Event::ReleaseHolds(i)) {
                return;
            }
            if full || !hides {
                if !hides && st.auto.is_hidden() {
                    st.auto = AutoHide::default();
                    if !send(Event::AutoHide(i, AutoHideEffect::Reveal)) {
                        return;
                    }
                }
                continue;
            }
            let Some(c) = cursor else { continue };
            let sample = AutoHideSample {
                away: !d.rects.is_empty() && !near_any(c, &d.rects, margin) && !in_edge_gap(c, &d.rects, d.monitor, edge),
                at_edge: d.touches_reveal_edge(c, edge),
                hold: d.hold || genie,
            };
            if let Some(effect) = st.auto.step(true, sample, now) {
                if !send(Event::AutoHide(i, effect)) {
                    return;
                }
            }
            fast |= st.auto.is_leaving() || near_any(c, &[d.window], NEAR_PX);
        }
        // The edge clock: a screen whose bar is slid away by auto-hide, while another screen's bar is kept away.
        for i in 0..per.len() {
            let other = per.iter().enumerate().any(|(j, o)| j != i && o.covered && !o.remote);
            let want = edge_clock && other && !per[i].covered && per[i].auto.is_hidden();
            if want != per[i].clock {
                per[i].clock = want;
                if !send(Event::EdgeClock(i, want)) {
                    return;
                }
            }
        }
        if now.duration_since(last_tick) >= MONITOR_POLL {
            last_tick = now;
            let fresh = monitor_rects();
            if fresh != monitors {
                let screens = fresh.len() != monitors.len() || fresh.iter().zip(&monitors).any(|(a, b)| (a.0, a.1, a.2, a.3) != (b.0, b.1, b.2, b.3));
                monitors = fresh;
                if !send(Event::Monitors(screens)) {
                    return;
                }
            }
            if !send(Event::Tick) {
                return;
            }
        }
        let wait = if fast { AUTO_HIDE_POLL } else if !auto_hide && !desktop_only { FULLSCREEN_POLL } else { AUTO_HIDE_IDLE_POLL };
        match poke.recv_timeout(wait) {
            Err(RecvTimeoutError::Disconnected) => return,
            Ok(()) => {
                while poke.try_recv().is_ok() {}
                bare_at = None;
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fg(class: &str, rect: RECT, zoomed: bool) -> ForegroundInfo {
        let monitor = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        ForegroundInfo { class: class.into(), own_process: false, zoomed, has_caption: true, has_thick_frame: true, rect, monitor, game: false, wallpaper: false }
    }

    #[test]
    fn a_bar_that_stays_keeps_its_hidden_state() {
        let dock = |hwnd| Dock { hwnd, ..Dock::default() };
        let old = vec![PerDock { full: true, clock: true, ..PerDock::new(1) }, PerDock::new(2)];
        let per = carry_over(old, &[dock(1), dock(3)]);
        assert!(per[0].full && !per[0].clock, "the same window: still behind the app, the clock asked for again");
        assert!(!per[1].full && per[1].hwnd == 3, "a new window starts over");
    }

    #[test]
    fn the_reveal_zone_follows_each_monitor_edge() {
        let monitor = RECT { left: 1920, top: -150, right: 3520, bottom: 750 };
        let side = RECT { left: 1920, top: -100, right: 2550, bottom: 710 };
        let horizontal = RECT { left: 1960, top: 440, right: 3490, bottom: 750 };
        for (edge, window, cursor, outside_span) in [
            (DockEdge::Left, side, POINT { x: 1920, y: 300 }, POINT { x: 1920, y: -130 }),
            (DockEdge::Right, RECT { left: 2890, right: 3520, ..side }, POINT { x: 3519, y: 300 }, POINT { x: 3519, y: -130 }),
            (DockEdge::Top, RECT { top: -150, bottom: 160, ..horizontal }, POINT { x: 2800, y: -150 }, POINT { x: 1930, y: -150 }),
            (DockEdge::Bottom, horizontal, POINT { x: 2800, y: 749 }, POINT { x: 1930, y: 749 }),
        ] {
            let dock = Dock { monitor, window, ..Dock::default() };
            assert!(dock.touches_reveal_edge(cursor, edge), "{edge:?}");
            assert!(!dock.touches_reveal_edge(outside_span, edge), "{edge:?}");
            assert!(!dock.touches_reveal_edge(POINT { x: 1919, y: 300 }, edge), "{edge:?}");
        }
    }

    #[test]
    fn desktop_only_and_the_adaptive_bar_read_the_foreground() {
        let mon = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let small = RECT { left: 100, top: 100, right: 900, bottom: 700 };
        assert!(desktop_in_front(None));
        assert!(desktop_in_front(Some(&fg("Progman", mon, false))));
        assert!(!desktop_in_front(Some(&fg("Chrome_WidgetWin_1", small, false))));
        assert!(!maximized_on(Some(&fg("Chrome_WidgetWin_1", small, false)), mon));
        assert!(maximized_on(Some(&fg("Chrome_WidgetWin_1", small, true)), mon));
        assert!(maximized_on(Some(&fg("Chrome_WidgetWin_1", mon, false)), mon));
        assert!(!maximized_on(Some(&fg("WorkerW", mon, false)), mon), "the wallpaper never stretches the bar");
        let other = RECT { left: 1920, top: 0, right: 3840, bottom: 1080 };
        assert!(!maximized_on(Some(&fg("Chrome_WidgetWin_1", small, true)), other));
        // A covered screen is let go only once something on that screen comes to the front.
        assert!(elsewhere(Some(&fg("Chrome_WidgetWin_1", small, false)), other));
        assert!(elsewhere(Some(&fg("WorkerW", mon, false)), mon) && elsewhere(None, mon));
        assert!(!elsewhere(Some(&fg("Chrome_WidgetWin_1", small, false)), mon));
    }
}

/// Every monitor's rect and work area, in enumeration order: a change means a hot-plug, a move, a resolution change,
/// or the taskbar / appbars settling on the new size a little after it (a game that switched to 4:3 and back): the
/// docks are placed again on the final work area, not on the one Windows reported mid-change.
fn monitor_rects() -> Vec<(i32, i32, i32, i32, i32, i32, i32, i32)> {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};
    type Out = Vec<(i32, i32, i32, i32, i32, i32, i32, i32)>;
    unsafe extern "system" fn each(m: HMONITOR, _: HDC, r: *mut RECT, data: LPARAM) -> BOOL {
        let out = unsafe { &mut *(data.0 as *mut Out) };
        let r = unsafe { *r };
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let w = if unsafe { GetMonitorInfoW(m, &mut info) }.as_bool() { info.rcWork } else { r };
        out.push((r.left, r.top, r.right, r.bottom, w.left, w.top, w.right, w.bottom));
        BOOL(1)
    }
    let mut out: Out = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(each), LPARAM(&mut out as *mut _ as isize));
    }
    out
}
