//! Preferences window: default zoom, accessibility and annotation author.

use azahar_i18n::TextKey;
use eframe::egui::{self, vec2, CornerRadius, Key, Margin, Sense, Stroke};

use crate::app::AzaharPdfApp;
use crate::icons::{icon_button, paint_icon, Icon};
use crate::theme::{rich_regular, rich_semibold};

/// Renders the settings window; returns true when a preference changed.
pub fn render_settings_dialog(app: &mut AzaharPdfApp, ctx: &egui::Context) -> bool {
    let palette = crate::theme::AppPalette::for_mode(app.dark_mode, app.prefs.high_contrast);
    let tr = &app.tr;
    let prefs = &mut app.prefs;
    let before = prefs.clone();
    let mut close = ctx.input(|i| i.key_pressed(Key::Escape));

    egui::Window::new(tr.t(TextKey::SettingsTitle))
        .id(egui::Id::unique("azahar_settings_dialog"))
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
            ui.set_min_width(400.0);
            ui.horizontal(|ui| {
                let (icon_rect, _) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::hover());
                paint_icon(ui.painter(), icon_rect, Icon::Settings, palette.accent);
                ui.label(rich_semibold(
                    tr.t(TextKey::SettingsTitle),
                    16.0,
                    palette.text,
                ));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if icon_button(ui, &palette, Icon::Close, 24.0, false, true, "Esc").clicked() {
                        close = true;
                    }
                });
            });
            ui.add_space(12.0);

            egui::Grid::new("azahar_settings_grid")
                .num_columns(2)
                .spacing(vec2(16.0, 10.0))
                .show(ui, |ui| {
                    ui.label(rich_regular(
                        tr.t(TextKey::SettingsDefaultZoom),
                        13.0,
                        palette.text,
                    ));
                    let options = [
                        ("remember", TextKey::SettingsZoomRemember),
                        ("width", TextKey::SettingsZoomFitWidth),
                        ("page", TextKey::SettingsZoomFitPage),
                        ("100", TextKey::SettingsZoomActual),
                    ];
                    let current = options
                        .iter()
                        .find(|(code, _)| *code == prefs.default_zoom)
                        .map(|(_, key)| tr.t(*key))
                        .unwrap_or_else(|| tr.t(TextKey::SettingsZoomRemember));
                    egui::ComboBox::from_id_salt("settings_default_zoom")
                        .selected_text(current)
                        .width(200.0)
                        .show_ui(ui, |ui| {
                            for (code, key) in options {
                                ui.selectable_value(
                                    &mut prefs.default_zoom,
                                    code.to_string(),
                                    tr.t(key),
                                );
                            }
                        });
                    ui.end_row();

                    ui.label(rich_regular(
                        tr.t(TextKey::SettingsAuthor),
                        13.0,
                        palette.text,
                    ));
                    let hint = prefs.effective_author();
                    ui.add(
                        egui::TextEdit::singleline(&mut prefs.author_name)
                            .hint_text(hint)
                            .desired_width(200.0),
                    );
                    ui.end_row();
                });

            ui.add_space(8.0);
            ui.checkbox(
                &mut prefs.high_contrast,
                rich_regular(tr.t(TextKey::SettingsHighContrast), 13.0, palette.text),
            );
            ui.checkbox(
                &mut prefs.confirm_links,
                rich_regular(tr.t(TextKey::SettingsConfirmLinks), 13.0, palette.text),
            );
        });

    if close {
        app.settings_open = false;
    }
    app.prefs != before
}
