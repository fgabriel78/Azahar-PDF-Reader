use std::path::PathBuf;

use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, CornerRadius, Layout, Margin, Rect, Sense, Stroke,
    StrokeKind,
};
use velopdf_i18n::{Language, TextKey};

use crate::app::AzaharPdfApp;
use crate::document_tab::format_bytes;
use crate::icons::{icon_button, paint_icon, Icon};
use crate::theme::{
    font_regular, font_semibold, layout_single_line_ellipsis, rich_regular, rich_semibold,
    AppPalette,
};

pub enum HomeAction {
    OpenFile,
    OpenAndSign,
    OpenPath(PathBuf),
    RemoveRecent(PathBuf),
    ClearRecent,
    ToggleTheme,
    ToggleLanguage,
    RegisterOs,
    UnregisterOs,
}

pub fn render_home(app: &mut AzaharPdfApp, root_ui: &mut egui::Ui, palette: &AppPalette) {
    let mut action: Option<HomeAction> = None;

    egui::CentralPanel::default()
        .frame(egui::Frame::default().fill(palette.surface_subtle))
        .show(root_ui, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let max_w = (ui.available_width() - 48.0).clamp(320.0, 860.0);
                    ui.vertical_centered(|ui| {
                        ui.add_space(28.0);
                        ui.allocate_ui(vec2(max_w, 0.0), |ui| {
                            // Hero Welcome Card
                            egui::Frame::default()
                                .fill(palette.surface)
                                .stroke(Stroke::new(1.0_f32, palette.border))
                                .corner_radius(CornerRadius::same(12))
                                .shadow(palette.card_shadow)
                                .inner_margin(Margin::symmetric(28, 24))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        if let Some(ref tex) = app.app_icon_tex {
                                            ui.image(egui::load::SizedTexture::new(
                                                tex.id(),
                                                vec2(64.0, 64.0),
                                            ));
                                            ui.add_space(14.0);
                                        }
                                        ui.vertical(|ui| {
                                            ui.label(rich_semibold(
                                                app.tr.t(TextKey::AppTitle),
                                                26.0,
                                                palette.text,
                                            ));
                                            ui.add_space(2.0);
                                            ui.label(rich_regular(
                                                app.tr.t(TextKey::HomeSubtitle),
                                                14.0,
                                                palette.text_muted,
                                            ));
                                            ui.add_space(12.0);
                                            ui.horizontal(|ui| {
                                                let open_btn = egui::Button::new(rich_semibold(
                                                    app.tr.t(TextKey::EmptyOpenBtn),
                                                    14.0,
                                                    Color32::WHITE,
                                                ))
                                                .fill(palette.accent)
                                                .stroke(Stroke::NONE)
                                                .corner_radius(CornerRadius::same(7))
                                                .min_size(vec2(148.0, 36.0));
                                                if ui.add(open_btn).clicked() {
                                                    action = Some(HomeAction::OpenFile);
                                                }

                                                let sign_btn = egui::Button::new(rich_regular(
                                                    app.tr.t(TextKey::HomeOpenSign),
                                                    14.0,
                                                    palette.text,
                                                ))
                                                .fill(palette.surface_subtle)
                                                .stroke(Stroke::new(1.0_f32, palette.border_strong))
                                                .corner_radius(CornerRadius::same(7))
                                                .min_size(vec2(138.0, 36.0));
                                                if ui.add(sign_btn).clicked() {
                                                    action = Some(HomeAction::OpenAndSign);
                                                }
                                            });
                                        });
                                    });
                                    ui.add_space(10.0);
                                    ui.horizontal(|ui| {
                                        ui.label(rich_regular(
                                            app.tr.t(TextKey::HomeDropHint),
                                            12.0,
                                            palette.text_muted,
                                        ));
                                        ui.with_layout(
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                if app.os_registered {
                                                    if ui
                                                        .button(rich_regular(
                                                            app.tr.t(
                                                                TextKey::OsIntegrationUnregisterBtn,
                                                            ),
                                                            12.0,
                                                            palette.text_muted,
                                                        ))
                                                        .clicked()
                                                    {
                                                        action = Some(HomeAction::UnregisterOs);
                                                    }
                                                    ui.label(rich_semibold(
                                                        app.tr
                                                            .t(TextKey::OsIntegrationRegistered),
                                                        12.0,
                                                        palette.status_ok,
                                                    ));
                                                } else if ui
                                                    .button(rich_regular(
                                                        app.tr.t(TextKey::OsIntegrationRegisterBtn),
                                                        12.0,
                                                        palette.accent,
                                                    ))
                                                    .clicked()
                                                {
                                                    action = Some(HomeAction::RegisterOs);
                                                }
                                            },
                                        );
                                    });
                                });

                            ui.add_space(16.0);

                            // Quick Actions Row
                            ui.label(rich_semibold(
                                app.tr.t(TextKey::HomeQuickActions),
                                13.0,
                                palette.text_muted,
                                ));
                            ui.add_space(6.0);
                            let card_gap = 12.0;
                            let card_w = ((ui.available_width() - card_gap * 3.0) / 4.0).max(110.0);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = card_gap;
                                if quick_card(
                                    ui,
                                    palette,
                                    card_w,
                                    Icon::OpenFolder,
                                    palette.accent,
                                    app.tr.t(TextKey::ToolbarOpen),
                                )
                                .clicked()
                                {
                                    action = Some(HomeAction::OpenFile);
                                }
                                if quick_card(
                                    ui,
                                    palette,
                                    card_w,
                                    Icon::Sign,
                                    Color32::from_rgb(38, 118, 210),
                                    app.tr.t(TextKey::HomeOpenSign),
                                )
                                .clicked()
                                {
                                    action = Some(HomeAction::OpenAndSign);
                                }
                                let (theme_icon, theme_label) = if app.dark_mode {
                                    (Icon::Sun, app.tr.t(TextKey::ThemeLight))
                                } else {
                                    (Icon::Moon, app.tr.t(TextKey::ThemeDark))
                                };
                                if quick_card(
                                    ui,
                                    palette,
                                    card_w,
                                    theme_icon,
                                    Color32::from_rgb(206, 132, 24),
                                    theme_label,
                                )
                                .clicked()
                                {
                                    action = Some(HomeAction::ToggleTheme);
                                }
                                let lang_label = match app.tr.language() {
                                    Language::Es => "Español / EN",
                                    _ => "English / ES",
                                };
                                if quick_card(
                                    ui,
                                    palette,
                                    card_w,
                                    Icon::Globe,
                                    Color32::from_rgb(122, 92, 206),
                                    lang_label,
                                )
                                .clicked()
                                {
                                    action = Some(HomeAction::ToggleLanguage);
                                }
                            });

                            ui.add_space(18.0);

                            // Recent Documents Card
                            egui::Frame::default()
                                .fill(palette.surface)
                                .stroke(Stroke::new(1.0_f32, palette.border))
                                .corner_radius(CornerRadius::same(12))
                                .shadow(palette.card_shadow)
                                .inner_margin(Margin::symmetric(20, 16))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        let (ic_r, _) =
                                            ui.allocate_exact_size(vec2(18.0, 18.0), Sense::hover());
                                        paint_icon(ui.painter(), ic_r, Icon::Recent, palette.accent);
                                        ui.label(rich_semibold(
                                            app.tr.t(TextKey::RecentTitle),
                                            15.0,
                                            palette.text,
                                        ));
                                        if !app.recent.entries.is_empty() {
                                            ui.with_layout(
                                                Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    if ui
                                                        .button(rich_regular(
                                                            app.tr.t(TextKey::RecentClear),
                                                            12.0,
                                                            palette.text_muted,
                                                        ))
                                                        .clicked()
                                                    {
                                                        action = Some(HomeAction::ClearRecent);
                                                    }
                                                },
                                            );
                                        }
                                    });
                                    ui.add_space(8.0);
                                    ui.separator();
                                    ui.add_space(4.0);

                                    if app.recent.entries.is_empty() {
                                        ui.vertical_centered(|ui| {
                                            ui.add_space(20.0);
                                            let (doc_r, _) = ui.allocate_exact_size(
                                                vec2(34.0, 34.0),
                                                Sense::hover(),
                                            );
                                            paint_icon(
                                                ui.painter(),
                                                doc_r,
                                                Icon::Document,
                                                palette.text_muted.linear_multiply(0.5),
                                            );
                                            ui.add_space(6.0);
                                            ui.label(rich_regular(
                                                app.tr.t(TextKey::RecentEmpty),
                                                13.0,
                                                palette.text_muted,
                                            ));
                                            ui.add_space(20.0);
                                        });
                                    } else {
                                        for entry in &app.recent.entries {
                                            let row_w = ui.available_width();
                                            let (row_rect, row_resp) = ui.allocate_exact_size(
                                                vec2(row_w, 52.0),
                                                Sense::click(),
                                            );
                                            let hovered = row_resp.hovered();
                                            if hovered {
                                                ui.painter().rect_filled(
                                                    row_rect,
                                                    CornerRadius::same(7),
                                                    palette.hover_fill,
                                                );
                                            }

                                            // Red PDF pill badge
                                            let badge_rect = Rect::from_center_size(
                                                pos2(
                                                    (row_rect.left() + 24.0).round(),
                                                    row_rect.center().y.round(),
                                                ),
                                                vec2(36.0, 24.0),
                                            );
                                            ui.painter().rect_filled(
                                                badge_rect,
                                                CornerRadius::same(4),
                                                palette.pdf_badge_bg,
                                            );
                                            ui.painter().text(
                                                pos2(
                                                    badge_rect.center().x.round(),
                                                    badge_rect.center().y.round(),
                                                ),
                                                Align2::CENTER_CENTER,
                                                "PDF",
                                                font_semibold(10.0),
                                                palette.pdf_badge_fg,
                                            );

                                            // Filename + parent path (single-line ellipsis)
                                            let text_left = (badge_rect.right() + 12.0).round();
                                            let right_meta_w = 166.0;
                                            let text_max = (row_rect.right() - right_meta_w - text_left).max(80.0);
                                            let name_galley = layout_single_line_ellipsis(
                                                ui,
                                                entry.file_name.clone(),
                                                font_semibold(14.0),
                                                palette.text,
                                                text_max,
                                            );
                                            ui.painter().galley(
                                                pos2(text_left, (row_rect.top() + 7.0).round()),
                                                name_galley,
                                                palette.text,
                                            );
                                            let parent_str = entry
                                                .path
                                                .parent()
                                                .map(|p| p.to_string_lossy().into_owned())
                                                .unwrap_or_default();
                                            let path_galley = layout_single_line_ellipsis(
                                                ui,
                                                parent_str,
                                                font_regular(12.0),
                                                palette.text_muted,
                                                text_max,
                                            );
                                            ui.painter().galley(
                                                pos2(text_left, (row_rect.top() + 27.0).round()),
                                                path_galley,
                                                palette.text_muted,
                                            );

                                            // Page count + size
                                            let pages_text = app.tr.t_fmt(
                                                TextKey::RecentPages,
                                                &[("count", &entry.page_count.to_string())],
                                            );
                                            let meta_text = format!(
                                                "{pages_text} · {}",
                                                format_bytes(entry.file_size)
                                            );
                                            ui.painter().text(
                                                pos2(
                                                    (row_rect.right() - 42.0).round(),
                                                    row_rect.center().y.round(),
                                                ),
                                                Align2::RIGHT_CENTER,
                                                meta_text,
                                                font_regular(12.0),
                                                palette.text_muted,
                                            );

                                            // Remove button
                                            let rm_rect = Rect::from_center_size(
                                                pos2(row_rect.right() - 18.0, row_rect.center().y),
                                                vec2(24.0, 24.0),
                                            );
                                            let mut rm_clicked = false;
                                            let mut child = ui.new_child(
                                                egui::UiBuilder::new().max_rect(rm_rect),
                                            );
                                            if icon_button(
                                                &mut child,
                                                palette,
                                                Icon::Close,
                                                22.0,
                                                false,
                                                true,
                                                app.tr.t(TextKey::RecentRemove),
                                            )
                                            .clicked()
                                            {
                                                rm_clicked = true;
                                            }

                                            if rm_clicked {
                                                action = Some(HomeAction::RemoveRecent(
                                                    entry.path.clone(),
                                                ));
                                            } else if row_resp.clicked() {
                                                action =
                                                    Some(HomeAction::OpenPath(entry.path.clone()));
                                            }
                                        }
                                    }
                                });
                        });
                        ui.add_space(28.0);
                    });
                });
        });

    if let Some(act) = action {
        match act {
            HomeAction::OpenFile => app.prompt_open_file(false),
            HomeAction::OpenAndSign => app.prompt_open_file(true),
            HomeAction::OpenPath(p) => app.open_file_path(p, false),
            HomeAction::RemoveRecent(p) => app.recent.remove(&p),
            HomeAction::ClearRecent => app.recent.clear(),
            HomeAction::ToggleTheme => app.dark_mode = !app.dark_mode,
            HomeAction::ToggleLanguage => {
                let next = match app.tr.language() {
                    Language::Es => Language::En,
                    _ => Language::Es,
                };
                app.tr.set_language(next);
            }
            HomeAction::RegisterOs => app.register_os_integration(),
            HomeAction::UnregisterOs => app.unregister_os_integration(),
        }
    }
}

fn quick_card(
    ui: &mut egui::Ui,
    palette: &AppPalette,
    width: f32,
    icon: Icon,
    icon_color: Color32,
    label: &str,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 64.0), Sense::click());
    let bg = if resp.hovered() {
        palette.hover_fill
    } else {
        palette.surface
    };
    ui.painter().rect_filled(rect, CornerRadius::same(10), bg);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(10),
        Stroke::new(
            1.0_f32,
            if resp.hovered() {
                palette.border_strong
            } else {
                palette.border
            },
        ),
        StrokeKind::Inside,
    );
    let badge = Rect::from_center_size(pos2(rect.left() + 26.0, rect.center().y), vec2(32.0, 32.0));
    ui.painter().rect_filled(
        badge,
        CornerRadius::same(8),
        icon_color.linear_multiply(0.16),
    );
    paint_icon(
        ui.painter(),
        Rect::from_center_size(badge.center(), vec2(17.0, 17.0)),
        icon,
        icon_color,
    );
    let label_max = (rect.right() - (badge.right() + 14.0)).max(40.0);
    let galley = ui.painter().layout(
        label.to_string(),
        font_regular(13.0),
        palette.text,
        label_max,
    );
    let x = (badge.right() + 10.0).round();
    let y = (rect.center().y - galley.size().y * 0.5).round();
    ui.painter().galley(pos2(x, y), galley, palette.text);
    resp
}
