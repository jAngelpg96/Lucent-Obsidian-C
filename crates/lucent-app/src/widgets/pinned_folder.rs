//! The dropdown of a folder pinned among the dock's apps: a click on its icon shows what it holds, in Explorer's order,
//! and a click there launches it. Like the Start menu it is not a widget of the strip: one per dock, opened over the
//! icon of the folder (`Widgets::toggle_folder`), whose path is the instance's name.

use serde_json::Value;

use super::data::{flag, text};
use super::ui::Ui;
use super::{Act, Cx, DockWidget, Span};
use crate::ui::paint::Align;

pub const ID: &str = "pinned-folder";

const COLUMNS: usize = 4;
const CELL_W: f32 = 84.0;
const CELL_H: f32 = 84.0;
const ICON: f32 = 44.0;
/// Rows shown before the grid scrolls; the half one tells that it does.
const ROWS: f32 = 4.5;
const HEAD: f32 = 34.0;

/// The topic a folder's content arrives on.
pub fn topic(path: &str) -> String {
    format!("{ID}:{path}")
}

pub fn make() -> Box<dyn DockWidget> {
    Box::new(PinnedFolder)
}

struct PinnedFolder;

impl DockWidget for PinnedFolder {
    fn tile(&mut self, _ui: &mut Ui, _r: [f32; 4], _span: Span) {}

    fn flyout_width(&self, _cx: &Cx) -> Option<f32> {
        Some(COLUMNS as f32 * CELL_W + 24.0)
    }

    fn flyout(&mut self, ui: &mut Ui, r: [f32; 4]) -> f32 {
        let cx = ui.cx;
        let path = cx.instance;
        let name = path.trim_end_matches('\\').rsplit('\\').next().unwrap_or(path);
        let (text_c, muted) = (cx.theme.text, cx.theme.muted);
        let bi = |fr, en| lucent_core::i18n::bi(cx.lang, fr, en);
        let (open_r, open) = ui.pill_button(if cx.rtl { r[0] } else { r[0] + r[2] }, r[1] + 12.0, bi("Ouvrir le dossier", "Open folder"), 12.0, !cx.rtl);
        if open {
            ui.act(Act::OpenFolder(path.to_string()));
            ui.close_flyout = true;
        }
        let w = r[2] - open_r[2] - 14.0;
        ui.label(name, 14.0, 600, ui.at(r, 4.0, w), w, r[1] + 12.0, Align::Start, text_c);
        let y = r[1] + HEAD;

        let data = cx.data.get(&topic(path));
        let items = data.get("items").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
        if items.is_empty() {
            let line = if data.is_null() {
                cx.t("common.loading")
            } else if data.get("error").is_some() {
                bi("Ce dossier est introuvable.", "This folder cannot be found.")
            } else {
                bi("Ce dossier est vide.", "This folder is empty.")
            };
            ui.label(line, 12.0, 400, r[0], r[2], y + 26.0, Align::Center, muted);
            return HEAD + 52.0;
        }
        let content = items.len().div_ceil(COLUMNS) as f32 * CELL_H;
        let view = [r[0], y, r[2], content.min(CELL_H * ROWS)];
        let gx = r[0] + (r[2] - COLUMNS as f32 * CELL_W) / 2.0;
        ui.scroll(1, view, content, |ui, off| {
            for (i, it) in items.iter().enumerate() {
                let (col, row) = (i % COLUMNS, i / COLUMNS);
                let col = if cx.rtl { COLUMNS - 1 - col } else { col };
                let b = [gx + col as f32 * CELL_W + 2.0, y - off + row as f32 * CELL_H + 2.0, CELL_W - 4.0, CELL_H - 4.0];
                if b[1] + b[3] < view[1] || b[1] > view[1] + view[3] {
                    continue;
                }
                if ui.row(b) {
                    let target = text(it, "path").to_string();
                    ui.act(if flag(it, "dir") { Act::OpenFolder(target) } else { Act::Launch(target) });
                    ui.close_flyout = true;
                }
                ui.app_icon(text(it, "path"), [b[0] + (b[2] - ICON) / 2.0, b[1] + 8.0, ICON, ICON]);
                ui.label(text(it, "name"), 11.0, 500, b[0] + 4.0, b[2] - 8.0, b[1] + 8.0 + ICON + 14.0, Align::Center, text_c);
            }
        });
        HEAD + view[3]
    }
}
