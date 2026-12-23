//! The edge clock: while a game or fullscreen app keeps the bar off one screen and another screen's bar is slid away
//! by auto-hide, the bar's clock stays at that free screen's docked edge in a glass card of its tile size. It fades out
//! as the bar comes back and in again when it leaves. Dragged, it slides along the edge (kept in `kv.edge_clock`); a
//! right-click turns the card into a Lock / Unlock button. A plain click does nothing. Beside the time (under it on a
//! side edge) it shows one battery ring per device that tells its charge, as the device batteries widget does.

use std::time::Instant;

use lucent_core::i18n::Lang;
use lucent_core::win32::dock::DockEdge;
use lucent_render::{Gpu, Quad};
use serde_json::{Value, json};
use windows::Win32::Foundation::RECT;
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::ActiveEventLoop;

use crate::panel::{Frame, Panel, Style};
use crate::ui::paint::Align;
use crate::ui::theme::Size;
use crate::widgets::data::Data;
use crate::widgets::{self, DockWidget, Span, devices};

pub const KV: &str = "edge_clock";
/// Gap between the card and the screen's edge and ends, CSS px.
const MARGIN: f32 = 8.0;
/// Fade in / out, seconds.
const FADE_S: f32 = 0.22;
/// Pointer travel (CSS px) before a press becomes a move.
const MOVE_PX: f32 = 3.0;

/// Where the card sits along the edge (0 = left / top end, 1 = right / bottom end) and whether it may move.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Place {
    pub at: f32,
    pub locked: bool,
}

impl Default for Place {
    fn default() -> Place {
        Place { at: 1.0, locked: false }
    }
}

pub fn parse(raw: Option<&str>) -> Place {
    let Some(Value::Object(v)) = raw.and_then(|r| serde_json::from_str::<Value>(r).ok()) else { return Place::default() };
    let at = v.get("at").and_then(Value::as_f64).filter(|a| a.is_finite()).map_or(1.0, |a| a.clamp(0.0, 1.0) as f32);
    Place { at, locked: v.get("locked").and_then(Value::as_bool).unwrap_or(false) }
}

pub fn to_json(p: Place) -> String {
    json!({ "at": p.at, "locked": p.locked }).to_string()
}

/// Room around each battery ring, CSS px.
const RING_PAD: f32 = 6.0;

/// The diameter of the battery rings on a card whose clock tile is `clock`.
fn ring_size(clock: (f32, f32)) -> f32 {
    clock.0.min(clock.1) - RING_PAD
}

/// The card holding the clock tile and `rings` battery rings: in a row, or in a column on a side edge.
fn card_size(clock: (f32, f32), vertical: bool, rings: usize) -> (f32, f32) {
    if rings == 0 {
        return clock;
    }
    let more = rings as f32 * (ring_size(clock) + RING_PAD) + RING_PAD;
    if vertical { (clock.0, clock.1 + more) } else { (clock.0 + more, clock.1) }
}

/// The room the card can slide in along `edge` of `mon` (physical px): its first top-left coordinate and the length.
fn track(mon: RECT, edge: DockEdge, card: (i32, i32), margin: i32) -> (i32, i32) {
    if edge.vertical() {
        (mon.top + margin, (mon.bottom - mon.top - 2 * margin - card.1).max(0))
    } else {
        (mon.left + margin, (mon.right - mon.left - 2 * margin - card.0).max(0))
    }
}

fn physical(card: (f32, f32), scale: f64) -> (i32, i32) {
    ((card.0 as f64 * scale).round() as i32, (card.1 as f64 * scale).round() as i32)
}

/// The card's top-left (screen px) at `at` along `edge` of `mon`.
pub fn pos_at(mon: RECT, edge: DockEdge, card: (f32, f32), scale: f64, at: f32) -> (i32, i32) {
    let m = (MARGIN as f64 * scale).round() as i32;
    let c = physical(card, scale);
    let (start, len) = track(mon, edge, c, m);
    let along = start + (len as f64 * at.clamp(0.0, 1.0) as f64).round() as i32;
    match edge {
        DockEdge::Bottom => (along, mon.bottom - m - c.1),
        DockEdge::Top => (along, mon.top + m),
        DockEdge::Left => (mon.left + m, along),
        DockEdge::Right => (mon.right - m - c.0, along),
    }
}

/// Where along the edge a card whose top-left is at `p` sits (0..1).
pub fn at_of(mon: RECT, edge: DockEdge, card: (f32, f32), scale: f64, p: (i32, i32)) -> f32 {
    let m = (MARGIN as f64 * scale).round() as i32;
    let (start, len) = track(mon, edge, physical(card, scale), m);
    let v = if edge.vertical() { p.1 } else { p.0 };
    if len == 0 { 0.5 } else { ((v - start) as f32 / len as f32).clamp(0.0, 1.0) }
}

pub enum Out {
    None,
    /// Let go after a move: save the place.
    Moved,
}

pub struct EdgeClock {
    pub panel: Panel,
    /// The dock whose screen it shows on.
    pub bar: usize,
    pub mon: RECT,
    pub edge: DockEdge,
    widget: Box<dyn DockWidget>,
    span: Span,
    /// The clock tile's own size, CSS px (the card is bigger when devices show).
    tile: (f32, f32),
    pub place: Place,
    /// Wanted on screen: fades toward 1, else toward 0 and hides.
    want: bool,
    fade: f32,
    step_at: Instant,
    /// A left press: where on the card (CSS px), and whether it became a move.
    grab: Option<((f32, f32), bool)>,
    /// The right-click Lock / Unlock button shows instead of the clock.
    menu: bool,
    /// The clock changes then with no event: draw again.
    pub wake: Option<Instant>,
}

impl EdgeClock {
    #[allow(clippy::too_many_arguments)]
    pub fn new(event_loop: &ActiveEventLoop, gpus: &mut Vec<Gpu>, bar: usize, mon: RECT, edge: DockEdge, scale: f64, span: Span, size: &Size, place: Place, lang: Lang, exclude: bool) -> Result<EdgeClock, String> {
        let widget = widgets::make("clock").ok_or("no clock widget")?;
        let c = (widgets::span_width(size, span), widgets::tile_height(size));
        let mut panel = Panel::new(event_loop, gpus, pos_at(mon, edge, c, scale, place.at), c, (c.1 * 0.36).round(), lang, "LucentObsidianEdgeClock", exclude)?;
        panel.instance = "edge-clock".into();
        let mut clock = EdgeClock { panel, bar, mon, edge, widget, span, tile: c, place, want: false, fade: 0.0, step_at: Instant::now(), grab: None, menu: false, wake: None };
        clock.layout();
        Ok(clock)
    }

    /// Back on its place along the edge, at the window's current scale.
    fn layout(&mut self) {
        let pos = pos_at(self.mon, self.edge, self.panel.card, self.panel.scale, self.place.at);
        self.panel.place(pos);
    }

    /// Wanted on screen (its devices are read while it is).
    pub fn wanted(&self) -> bool {
        self.want
    }

    pub fn set_want(&mut self, on: bool) {
        if on == self.want {
            return;
        }
        self.want = on;
        self.step_at = Instant::now();
        if on {
            self.layout();
            self.panel.show();
        } else {
            self.menu = false;
            self.grab = None;
        }
        self.panel.redraw();
    }

    pub fn event(&mut self, event: &WindowEvent) -> Out {
        match event {
            WindowEvent::Moved(p) => {
                let scale = self.panel.scale;
                self.panel.moved((p.x, p.y));
                if (self.panel.scale - scale).abs() > 1e-6 {
                    self.layout();
                }
                return Out::None;
            }
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Right, .. } => {
                self.menu = !self.menu;
                self.grab = None;
                self.panel.redraw();
                return Out::None;
            }
            WindowEvent::MouseInput { state, button: MouseButton::Left, .. } => {
                let pressed = *state == ElementState::Pressed;
                if pressed && !self.menu && !self.place.locked {
                    self.grab = Some((self.panel.input.cursor, false));
                }
                if !pressed && let Some((_, moved)) = self.grab.take() {
                    if moved {
                        self.panel.input.down = false;
                        self.panel.input.press_at = None;
                        self.panel.input.press = None;
                        self.panel.redraw();
                        return Out::Moved;
                    }
                }
            }
            WindowEvent::CursorMoved { .. } => {
                self.panel.window_event(event, None);
                if let Some((at, moved)) = self.grab {
                    let c = self.panel.input.cursor;
                    if moved || (c.0 - at.0).hypot(c.1 - at.1) > MOVE_PX {
                        self.grab = Some((at, true));
                        self.slide_to(at);
                    }
                }
                self.panel.redraw();
                return Out::None;
            }
            WindowEvent::CursorLeft { .. } if self.grab.is_none() => self.menu = false,
            _ => {}
        }
        if self.panel.window_event(event, None) {
            self.panel.redraw();
        }
        Out::None
    }

    /// While dragged: the card follows the pointer along the edge, held where it was grabbed.
    fn slide_to(&mut self, grab: (f32, f32)) {
        let Some(c) = crate::overlay::cursor() else { return };
        let s = self.panel.scale;
        let off = ((grab.0 - crate::dock::PAD) as f64 * s, (grab.1 - crate::dock::PAD) as f64 * s);
        let top_left = (c.0 - off.0.round() as i32, c.1 - off.1.round() as i32);
        self.place.at = at_of(self.mon, self.edge, self.panel.card, s, top_left);
        let pos = pos_at(self.mon, self.edge, self.panel.card, s, self.place.at);
        if pos != self.panel.pos {
            self.panel.place(pos);
        }
    }

    /// Paint the clock (or the Lock button). True in the second value when that button was clicked.
    pub fn draw(&mut self, style: &Style, data: &Data) -> (Frame, bool) {
        let now = Instant::now();
        let dt = now.duration_since(self.step_at).as_secs_f32().min(0.05);
        self.step_at = now;
        let target = if self.want { 1.0 } else { 0.0 };
        self.fade = if crate::motion::reduced() { target } else if self.fade < target { (self.fade + dt / FADE_S).min(target) } else { (self.fade - dt / FADE_S).max(target) };
        let eased = self.fade * self.fade * (3.0 - 2.0 * self.fade);
        self.panel.alpha = eased;
        self.panel.opacity = eased;
        self.panel.zoom = 0.94 + 0.06 * eased;
        // Devices come and go: the card grows and shrinks with them, staying in its place along the edge.
        let devices = devices::charged(data);
        let (tile, vertical) = (self.tile, self.edge.vertical());
        let size = card_size(tile, vertical, devices.len());
        if size != self.panel.card {
            self.panel.resize(size);
            self.layout();
        }
        let (widget, span, menu, locked) = (&mut self.widget, self.span, self.menu, self.place.locked);
        let mut toggled = false;
        let mut frame = self.panel.draw(style, data, |ui, r| {
            if menu {
                let t = ui.t().clone();
                if ui.hovered(r) {
                    ui.quad(Quad::new(r[0] + 3.0, r[1] + 3.0, r[2] - 6.0, r[3] - 6.0, t.card_hover).radius((r[3] * 0.36 - 3.0).max(4.0)));
                }
                let cy = r[1] + r[3] / 2.0;
                let size = ui.cx.size.small;
                ui.glyph(if locked { '\u{E785}' } else { '\u{E72E}' }, 13.0, r[0] + r[2] / 2.0, cy - size * 0.6, t.text);
                let label = ui.cx.t(if locked { "edgeClock.unlock" } else { "edgeClock.lock" });
                ui.label(label, size, 600, r[0] + 4.0, r[2] - 8.0, cy + size * 0.7, Align::Center, t.text);
                toggled = ui.clicked(r);
            } else {
                let clock = if vertical { [r[0], r[1], r[2], tile.1] } else { [r[0], r[1], tile.0, r[3]] };
                widget.tile(ui, clock, span);
                let d = ring_size(tile);
                for (k, dev) in devices.iter().enumerate() {
                    let along = k as f32 * (d + RING_PAD) + d / 2.0;
                    let c = if vertical { (r[0] + r[2] / 2.0, r[1] + tile.1 + along) } else { (r[0] + tile.0 + along, r[1] + r[3] / 2.0) };
                    devices::ring_at(ui, c, d, dev);
                }
            }
            // A plain click does nothing here: no flyout.
            ui.toggle_flyout = false;
            ui.close_flyout = false;
        });
        if toggled {
            self.menu = false;
            self.panel.redraw();
        }
        frame.moving |= self.fade != target;
        if self.fade == 0.0 && !self.want {
            self.panel.hide();
        }
        (frame, toggled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_place_round_trips_and_falls_back() {
        let p = Place { at: 0.25, locked: true };
        assert_eq!(parse(Some(&to_json(p))), p);
        assert_eq!(parse(None), Place::default());
        assert_eq!(parse(Some("nope")), Place::default());
        assert_eq!(parse(Some(r#"{"at":7}"#)), Place { at: 1.0, locked: false });
    }

    #[test]
    fn the_card_grows_with_its_devices() {
        assert_eq!(card_size((100.0, 56.0), false, 0), (100.0, 56.0));
        assert_eq!(card_size((100.0, 56.0), false, 2), (100.0 + 2.0 * 56.0 + 6.0, 56.0));
        assert_eq!(card_size((60.0, 56.0), true, 3), (60.0, 56.0 + 3.0 * 56.0 + 6.0));
    }

    #[test]
    fn the_card_slides_along_each_edge_inside_the_screen() {
        let mon = RECT { left: -1360, top: 371, right: 0, bottom: 1139 };
        let card = (100.0, 40.0);
        assert_eq!(pos_at(mon, DockEdge::Bottom, card, 1.0, 0.0), (-1352, 1139 - 8 - 40));
        assert_eq!(pos_at(mon, DockEdge::Bottom, card, 1.0, 1.0), (-8 - 100, 1091));
        assert_eq!(pos_at(mon, DockEdge::Top, card, 1.0, 0.5).1, 379);
        assert_eq!(pos_at(mon, DockEdge::Left, card, 1.0, 0.0), (-1352, 379));
        assert_eq!(pos_at(mon, DockEdge::Right, card, 1.0, 1.0), (-108, 1139 - 8 - 40));
        for edge in [DockEdge::Bottom, DockEdge::Top, DockEdge::Left, DockEdge::Right] {
            for at in [0.0, 0.3, 1.0] {
                let p = pos_at(mon, edge, card, 1.5, at);
                assert!((at_of(mon, edge, card, 1.5, p) - at).abs() < 0.01, "{edge:?} {at}");
            }
        }
        // Dragged past an end: it stops there.
        assert_eq!(at_of(mon, DockEdge::Bottom, card, 1.0, (-5000, 0)), 0.0);
    }
}
