use azahar_i18n::{TextKey, Translator};
use eframe::egui::{self, vec2, CornerRadius, Margin, Sense, Stroke};

use crate::icons::{icon_button, paint_icon, Icon};
use crate::theme::{rich_regular, rich_semibold, AppPalette};

const CMD: &str = if cfg!(target_os = "macos") { "Cmd" } else { "Ctrl" };

fn shortcut_rows(tr: &Translator) -> Vec<(String, &str)> {
    let c = |k: &str| format!("{CMD}+{k}");
    let wheel = tr.t(TextKey::ShortcutScrollWheel);
    vec![
        (c("O"), tr.t(TextKey::ShortcutOpen)),
        (c("W"), tr.t(TextKey::ShortcutCloseTab)),
        (c("S"), tr.t(TextKey::ShortcutSave)),
        (format!("{CMD}+Shift+S"), tr.t(TextKey::ShortcutSaveCopy)),
        (c("P"), tr.t(TextKey::ShortcutPrint)),
        (c("F"), tr.t(TextKey::ShortcutFind)),
        ("F3 / Shift+F3".to_owned(), tr.t(TextKey::ShortcutFindNextPrev)),
        (c("G"), tr.t(TextKey::ShortcutGoToPage)),
        (c("A"), tr.t(TextKey::ShortcutSelectAll)),
        (c("C"), tr.t(TextKey::ShortcutCopy)),
        (
            format!("{CMD}+Tab / {CMD}+Shift+Tab"),
            tr.t(TextKey::ShortcutSwitchTab),
        ),
        (format!("{CMD}++ / {CMD}+-"), tr.t(TextKey::ShortcutZoom)),
        (format!("{CMD}+{wheel}"), tr.t(TextKey::ShortcutZoomWheel)),
        (c("0"), tr.t(TextKey::ShortcutZoomReset)),
        ("PgDn / PgUp, → / ←".to_owned(), tr.t(TextKey::ShortcutPageNav)),
        ("↑ / ↓".to_owned(), tr.t(TextKey::ShortcutScrollKeys)),
        ("Home / End".to_owned(), tr.t(TextKey::ShortcutFirstLast)),
        (
            if cfg!(target_os = "macos") {
                "Cmd+[ / Cmd+], Alt+← / Alt+→".to_owned()
            } else {
                "Alt+← / Alt+→".to_owned()
            },
            tr.t(TextKey::ShortcutBackForward),
        ),
        ("F5".to_owned(), tr.t(TextKey::ShortcutReload)),
        ("F11".to_owned(), tr.t(TextKey::ShortcutSlideshow)),
        (
            "Del / ⌫".to_owned(),
            tr.t(TextKey::ShortcutDeleteAnnotation),
        ),
        ("Esc".to_owned(), tr.t(TextKey::ShortcutEscape)),
        ("F1".to_owned(), tr.t(TextKey::ShortcutHelp)),
    ]
}

/// Renders the keyboard shortcuts window while `open` is set; clicking the close
/// button clears it.
pub fn render_shortcuts_dialog(
    open: &mut bool,
    tr: &Translator,
    palette: &AppPalette,
    ctx: &egui::Context,
) {
    if !*open {
        return;
    }

    egui::Window::new(tr.t(TextKey::ShortcutsTitle))
        .id(egui::Id::unique("azahar_shortcuts_dialog"))
        .title_bar(false)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .frame(
            egui::Frame::default()
                .fill(palette.surface)
                .stroke(Stroke::new(1.0_f32, palette.border))
                .corner_radius(CornerRadius::same(12))
                .shadow(palette.page_shadow)
                .inner_margin(Margin::same(18)),
        )
        .show(ctx, |ui| {
            ui.set_min_width(420.0);
            ui.set_max_width(520.0);

            ui.horizontal(|ui| {
                let (icon_rect, _) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::hover());
                paint_icon(ui.painter(), icon_rect, Icon::Keyboard, palette.accent);
                ui.label(rich_semibold(
                    tr.t(TextKey::ShortcutsTitle),
                    16.0,
                    palette.text,
                ));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if icon_button(ui, palette, Icon::Close, 24.0, false, true, "Esc").clicked() {
                        *open = false;
                    }
                });
            });
            ui.add_space(10.0);

            egui::Grid::new("azahar_shortcuts_grid")
                .num_columns(2)
                .spacing(vec2(18.0, 7.0))
                .striped(true)
                .show(ui, |ui| {
                    for (keys, desc) in shortcut_rows(tr) {
                        ui.label(rich_semibold(keys, 12.5, palette.accent));
                        ui.label(rich_regular(desc, 12.5, palette.text));
                        ui.end_row();
                    }
                });
        });
}
