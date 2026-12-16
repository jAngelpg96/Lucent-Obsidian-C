//! « Fil de la journée » (today's calendar events on a line, with a now marker) and « Lever et coucher du soleil »
//! (DayWidgets.tsx). The sun times are computed on this PC from the weather location (`Need::Sun`, no network).
//! The time axis and the sun's arc never mirror right to left.

use chrono::{Duration, Local, TimeZone};
use lucent_render::Quad;
use serde_json::Value;

use super::calendar::{self, day_start};
use super::data::{num, text};
use super::provider;
use super::ui::{AMBER, GREEN, RED, Ui, glyph};
use super::{Cx, DockWidget, Need, Span, brand, format};
use crate::ui::paint::Align;
use crate::ui::theme::with_alpha;

pub fn make(id: &str) -> Option<Box<dyn DockWidget>> {
    Some(match id {
        "day-timeline" => Box::new(DayTimeline),
        "sun" => Box::new(Sun),
        _ => return None,
    })
}

const HOUR: i64 = 3_600_000;

/// The window the line covers (ms): 8:00–20:00, widened to every event of the day and to now ± 1 h.
fn timeline_window(day: i64, events: &[(i64, i64)], now: i64) -> (i64, i64) {
    let floor = |ms: i64| ms.div_euclid(HOUR) * HOUR;
    let ceil = |ms: i64| (ms + HOUR - 1).div_euclid(HOUR) * HOUR;
    let (mut from, mut to) = (day + 8 * HOUR, day + 20 * HOUR);
    for &(s, e) in events {
        from = from.min(floor(s));
        to = to.max(ceil(e));
    }
    from = from.min(floor(now - HOUR));
    to = to.max(ceil(now + HOUR));
    (from.max(day), to.min(day + 24 * HOUR))
}

struct DayTimeline;

impl DockWidget for DayTimeline {
    fn tile(&mut self, ui: &mut Ui, r: [f32; 4], span: Span) {
        let cx = ui.cx;
        let v = provider::view(cx, "calendar");
        if ui.card(r, v.data.is_none()) {
            ui.act(provider::retry(&v, "calendar"));
        }
        let now = cx.now.timestamp_millis();
        let today = cx.now.date_naive();
        let day = day_start(today).timestamp_millis();
        let day_end = day_start(today + Duration::days(1)).timestamp_millis();
        let all = v.data.map(calendar::events).unwrap_or_default();
        let timed: Vec<(i64, i64, &str)> = all
            .iter()
            .filter(|e| !e.all_day)
            .map(|e| (e.start.timestamp_millis(), e.end.timestamp_millis(), e.title))
            .filter(|&(s, e, _)| e > day && s < day_end)
            .collect();
        let all_day = all.iter().filter(|e| e.all_day && e.end.timestamp_millis() > day && e.start.timestamp_millis() < day_end).count();
        let spans: Vec<(i64, i64)> = timed.iter().map(|&(s, e, _)| (s, e)).collect();
        let (from, to) = timeline_window(day, &spans, now);
        let sample = v.sample();
        let name = |t: &str| if sample { cx.t("toast.test.sampleMeeting").to_string() } else { t.to_string() };
        let current = timed.iter().find(|&&(s, e, _)| s <= now && now < e);
        let next = timed.iter().find(|&&(s, _, _)| s > now);
        let headline = if v.data.is_none() {
            if v.status == "loading" { cx.t("common.loading").to_string() } else { cx.t("timeline.connect").to_string() }
        } else if let Some(c) = current {
            cx.tf("timeline.now", &[("title", &name(c.2))])
        } else if let Some(n) = next {
            format!("{} · {}", name(n.2), format::countdown(cx.lang, (n.0 - now) as f64 / 60_000.0, false))
        } else {
            cx.t("timeline.free").to_string()
        };

        let (ix, iw) = (r[0] + 10.0, r[2] - 20.0);
        let inner = [ix, r[1], iw, r[3]];
        let three = span == Span::Three;
        let (hy, by, ly) = if three { (0.26, 0.56, 0.83) } else { (0.36, 0.68, 0.0) };
        let small = cx.size.small;
        let (text_c, faint) = (cx.theme.text, cx.theme.faint);
        let extra = (all_day > 0).then(|| format!("· {}", cx.tf("timeline.allDay", &[("n", &all_day.to_string())])));
        let ew = extra.as_ref().map_or(0.0, |e| ui.measure(e, small - 1.0, 400) + 6.0);
        let hw = ui.label(&headline, small, 600, ui.at(inner, 0.0, iw - ew), iw - ew, r[1] + r[3] * hy, Align::Start, text_c);
        if let Some(e) = &extra {
            ui.label(e, small - 1.0, 400, ui.at(inner, hw + 6.0, ew), ew, r[1] + r[3] * hy, Align::Start, cx.theme.muted);
        }

        // The line: time runs left to right in every language.
        let x_of = |ms: i64| ix + ((ms - from) as f32 / (to - from).max(1) as f32).clamp(0.0, 1.0) * iw;
        let cy = r[1] + r[3] * by;
        let track = cx.theme.track;
        ui.quad(Quad::new(ix, cy - crate::widgets::ls(1.0), iw, 2.0, track).radius(1.0));
        let step = if three { 3 } else { 4 } * HOUR;
        let mut ticks = Vec::new();
        // Ticks on local hours, counted from local midnight.
        let mut h = day + (from - day + step - 1) / step * step;
        while h <= to {
            ticks.push(h);
            h += step;
        }
        for &t in &ticks {
            ui.quad(Quad::new(x_of(t) - 0.5, cy - crate::widgets::ls(3.0), 1.0, 6.0, faint));
        }
        let accent = cx.theme.accent;
        for &(s, e, _) in &timed {
            let (x0, x1) = (x_of(s), x_of(e));
            let w = (x1 - x0).max(iw * 0.012);
            let on = s <= now && now < e;
            let c = if on { GREEN } else { accent };
            ui.quad(Quad::new(x0, cy - crate::widgets::ls(4.0), w, 8.0, if e <= now { with_alpha(c, 0.4) } else { c }).radius(4.0));
        }
        let nx = x_of(now);
        ui.quad(Quad::new(nx - 1.0, cy - crate::widgets::ls(6.0), 2.0, 12.0, RED).radius(1.0));
        if three {
            for &t in &ticks {
                let hour = ((t - day) / HOUR) as u32 % 24;
                let label = format::hour(cx.lang, &cx.settings.time_format, hour);
                ui.label_ltr(&label, 9.0, 400, x_of(t) - 20.0, 40.0, r[1] + r[3] * ly, Align::Center, faint);
            }
        }
    }

    fn needs(&self, _open: bool) -> Vec<Need> {
        vec![Need::Providers]
    }

    fn tick(&self, cx: &Cx, _open: bool) -> Option<f32> {
        Some(super::clock::to_next_minute(cx))
    }
}

struct Sun;

/// One day of `SunTimes`: (sunrise, sunset) ms, or the polar state.
fn sun_day(v: &Value) -> Result<(i64, i64), &str> {
    match text(v, "polar") {
        "" => Ok((num(v, "sunrise").unwrap_or(0.0) as i64, num(v, "sunset").unwrap_or(0.0) as i64)),
        p => Err(p),
    }
}

impl DockWidget for Sun {
    fn tile(&mut self, ui: &mut Ui, r: [f32; 4], span: Span) {
        let cx = ui.cx;
        ui.card(r, false);
        let sun = cx.data.get("sun");
        let (text_c, muted) = (cx.theme.text, cx.theme.muted);
        let cy = r[1] + r[3] / 2.0;
        let (font, small) = (cx.size.font, cx.size.small);
        let iw = r[2] - 20.0;
        if sun.is_null() {
            ui.label(cx.t("common.loading"), font, 400, ui.at(r, 10.0, iw), iw, cy, Align::Start, muted);
            return;
        }
        let tf = &cx.settings.time_format;
        let (rise, set) = match sun_day(&sun["today"]) {
            Ok(t) => t,
            Err(p) => {
                let day = p == "day";
                let g = if day { glyph::SUN } else { glyph::MOON };
                let label = if day { cx.t("sun.polarDay") } else { cx.t("sun.polarNight") };
                if span == Span::One {
                    ui.glyph(g, 17.0, r[0] + r[2] / 2.0, cy, AMBER);
                } else {
                    ui.glyph(g, 17.0, ui.at(r, 10.0, 17.0) + 8.5, cy, AMBER);
                    ui.label(label, font, 600, ui.at(r, 35.0, iw - 25.0), iw - 25.0, cy, Align::Start, text_c);
                }
                return;
            }
        };
        let now = cx.now.timestamp_millis();
        let daytime = now >= rise && now < set;
        let next_at = if now < rise {
            rise
        } else if daytime {
            set
        } else {
            sun_day(&sun["tomorrow"]).ok().and_then(|t| (t.0 > 0).then_some(t.0)).unwrap_or(rise + 24 * HOUR)
        };
        let at = |ms: i64| Local.timestamp_millis_opt(ms).single().map(|t| format::time(cx.lang, tf, &t)).unwrap_or_default();
        // shortcut: sunrise and sunset share the Fluent sunrise glyph (no sunset glyph checked in the font yet).
        let g = glyph::SUNRISE;
        if span == Span::One {
            ui.glyph(g, 15.0, r[0] + r[2] / 2.0, cy - crate::widgets::ls(8.0), AMBER);
            ui.label_ltr(&at(next_at), small, 600, r[0], r[2], cy + crate::widgets::ls(8.0), Align::Center, text_c);
            return;
        }
        let label = if daytime { cx.t("sun.sunset") } else { cx.t("sun.sunrise") };
        let countdown = format::countdown(cx.lang, (next_at - now) as f64 / 60_000.0, false);
        let daylight = cx.tf("sun.daylight", &[("d", &format::duration(cx.lang, (set - rise) as f64 / 1000.0))]);

        // The arc, 44 x 24: horizon, dotted day path, the part the sun has run in amber.
        let ax = ui.at(r, 10.0, 44.0);
        let (c, rad) = ((ax + 22.0, cy + crate::widgets::ls(8.0)), 17.0);
        ui.quad(Quad::new(ax + 1.0, c.1 - 0.5, 42.0, 1.0, cx.theme.faint));
        let track = cx.theme.track;
        let mut a = -90.0;
        while a < 90.0 {
            brand::arc(ui, c, rad, a, (a + 7.0).min(90.0), 1.6, track);
            a += 15.0;
        }
        if daytime {
            let p = (now - rise) as f32 / (set - rise).max(1) as f32;
            let end = -90.0 + 180.0 * p;
            brand::arc(ui, c, rad, -90.0, end, 1.8, AMBER);
            let e = end.to_radians();
            let (sx, sy) = (c.0 + rad * e.sin(), c.1 - rad * e.cos());
            ui.quad(Quad::new(sx - 3.6, sy - 3.6, 7.2, 7.2, AMBER).radius(3.6));
        }
        let x = 10.0 + 44.0 + 8.0;
        let w = r[2] - x - 10.0;
        ui.glyph(g, 12.0, ui.at(r, x, 12.0) + 6.0, cy - crate::widgets::ls(7.0), AMBER);
        ui.label(&format!("{label} {}", at(next_at)), font, 600, ui.at(r, x + 16.0, w - 16.0), w - 16.0, cy - crate::widgets::ls(7.0), Align::Start, text_c);
        let sub = if span == Span::Three { format!("{countdown} · {daylight}") } else { countdown };
        ui.label(&sub, small, 400, ui.at(r, x, w), w, cy + crate::widgets::ls(8.0), Align::Start, muted);
    }

    fn needs(&self, _open: bool) -> Vec<Need> {
        vec![Need::Sun]
    }

    fn tick(&self, cx: &Cx, _open: bool) -> Option<f32> {
        // The arc moves and the countdown counts down by the minute.
        Some(super::clock::to_next_minute(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_timeline_widens_to_events_and_now() {
        let day = 0;
        assert_eq!(timeline_window(day, &[], 12 * HOUR), (8 * HOUR, 20 * HOUR));
        // An early meeting and a late evening now.
        assert_eq!(timeline_window(day, &[(6 * HOUR + 30 * 60_000, 7 * HOUR)], 22 * HOUR + 10 * 60_000), (6 * HOUR, 24 * HOUR));
        // Never past the day's ends.
        assert_eq!(timeline_window(day, &[], 30 * 60_000), (0, 20 * HOUR));
    }
}
