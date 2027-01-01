use eframe::egui::{self, vec2, Align, Align2, CornerRadius, Layout, Margin, Sense, Stroke};
use azahar_i18n::TextKey;

use crate::app::AzaharPdfApp;
use crate::document_tab::{LayoutMode, SigSummaryKind};
use crate::icons::{icon_button, paint_icon, Icon};
use crate::sidebar::SidebarTab;
use crate::theme::{rich_regular, rich_semibold, AppPalette, ReadingMode};

const ZOOM_PRESETS: [u32; 8] = [50, 75, 100, 125, 150, 200, 300, 400];

pub fn render_bottom_bar(app: &mut AzaharPdfApp, root_ui: &mut egui::Ui, palette: &AppPalette) {
    if app.slideshow || app.active_tab.is_none() {
        return;
    }
    let ctx = root_ui.ctx().clone();

    let mut toggle_sidebar = false;
    let mut open_signatures = false;
    let mut set_default_reading: Option<ReadingMode> = None;

    egui::Panel::bottom("bottom_bar")
        .exact_size(36.0)
        .frame(
            egui::Frame::default()
                .fill(palette.surface)
                .inner_margin(Margin::symmetric(10, 0))
                .stroke(Stroke::new(1.0_f32, palette.border)),
        )
        .show(root_ui, |ui| {
            let sr = ctx.content_rect();
            let avail_w = (sr.width() - if app.show_sidebar { 300.0 } else { 52.0 }).max(240.0);
            let avail_h = (sr.height() - 160.0).max(240.0);

            let Some(idx) = app.active_tab else { return };
            let Some(tab) = app.tabs.get_mut(idx) else { return };

            ui.columns(3, |cols| {
                // Left: sidebar toggle, render time, signature status pill
                cols[0].horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if icon_button(
                        ui,
                        palette,
                        Icon::Sidebar,
                        24.0,
                        app.show_sidebar,
                        true,
                        app.tr.t(TextKey::ToolbarSidebar),
                    )
                    .clicked()
                    {
                        toggle_sidebar = true;
                    }
                    if let Some(ms) = tab.last_render_ms {
                        ui.label(rich_regular(format!("{ms:.1} ms"), 12.0, palette.text_muted));
                    }
                    let (col, ic, text) = match tab.sig_summary() {
                        SigSummaryKind::None => (None, Icon::Info, String::new()),
                        SigSummaryKind::Valid(n) => (
                            Some(palette.status_ok),
                            Icon::ShieldOk,
                            app.tr.t_fmt(TextKey::SigValidBadge, &[("count", &n.to_string())]),
                        ),
                        SigSummaryKind::Modified(n) => (
                            Some(palette.status_warn),
                            Icon::ShieldWarn,
                            app.tr.t_fmt(TextKey::SigWarnBadge, &[("count", &n.to_string())]),
                        ),
                        SigSummaryKind::Untrusted(n) => (
                            Some(palette.status_warn),
                            Icon::ShieldWarn,
                            app.tr.t_fmt(TextKey::SigUntrustedBadge, &[("count", &n.to_string())]),
                        ),
                        SigSummaryKind::Checking(_) => (
                            Some(palette.text_muted),
                            Icon::ShieldOk,
                            app.tr.t(TextKey::SigCheckingBadge).to_string(),
                        ),
                        SigSummaryKind::Invalid => (
                            Some(palette.status_err),
                            Icon::ShieldErr,
                            app.tr.t(TextKey::SigInvalidBadge).to_string(),
                        ),
                    };
                    if let Some(c) = col {
                        let resp = egui::Frame::default()
                            .fill(c.linear_multiply(0.14))
                            .corner_radius(CornerRadius::same(10))
                            .inner_margin(Margin::symmetric(8, 2))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    let (ir, _) =
                                        ui.allocate_exact_size(vec2(13.0, 13.0), Sense::hover());
                                    paint_icon(ui.painter(), ir, ic, c);
                                    ui.label(rich_semibold(text, 12.0, c));
                                });
                            })
                            .response
                            .interact(Sense::click());
                        if resp.clicked() {
                            open_signatures = true;
                        }
                    }
                });

                // Center: page navigation
                cols[1].horizontal_centered(|ui| {
                    let has_labels = tab.page_labels.is_some();
                    let center_w = if has_labels { 318.0 } else { 254.0 };
                    let pad = ((ui.available_width() - center_w) * 0.5).max(0.0);
                    ui.add_space(pad);
                    ui.spacing_mut().item_spacing.x = 4.0;

                    let has_doc = tab.page_count > 0;
                    if icon_button(
                        ui,
                        palette,
                        Icon::NavBack,
                        24.0,
                        false,
                        tab.can_go_back(),
                        app.tr.t(TextKey::NavBack),
                    )
                    .clicked()
                    {
                        tab.go_back();
                    }
                    if icon_button(
                        ui,
                        palette,
                        Icon::NavForward,
                        24.0,
                        false,
                        tab.can_go_forward(),
                        app.tr.t(TextKey::NavForward),
                    )
                    .clicked()
                    {
                        tab.go_forward();
                    }
                    ui.add_space(4.0);
                    if icon_button(
                        ui,
                        palette,
                        Icon::FirstPage,
                        24.0,
                        false,
                        has_doc && tab.current_page > 0,
                        app.tr.t(TextKey::NavFirst),
                    )
                    .clicked()
                    {
                        tab.jump_to_page(0);
                    }
                    if icon_button(
                        ui,
                        palette,
                        Icon::PrevPage,
                        24.0,
                        false,
                        has_doc && tab.current_page > 0,
                        app.tr.t(TextKey::ToolbarPrev),
                    )
                    .clicked()
                    {
                        tab.go_to_page(tab.current_page.saturating_sub(1));
                    }

                    let edit = ui.add_enabled(
                        has_doc,
                        egui::TextEdit::singleline(&mut tab.page_input_buf)
                            .desired_width(if has_labels { 56.0 } else { 36.0 })
                            .align(Align2::CENTER_CENTER),
                    );
                    if tab.page_input_focus_req {
                        tab.page_input_focus_req = false;
                        edit.request_focus();
                        if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), edit.id) {
                            let ccursor = egui::text::CCursorRange::two(
                                egui::text::CCursor::new(0),
                                egui::text::CCursor::new(tab.page_input_buf.chars().count()),
                            );
                            state.cursor.set_char_range(Some(ccursor));
                            state.store(ui.ctx(), edit.id);
                        }
                    }
                    let pressed_enter = edit.has_focus()
                        && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if (edit.lost_focus() || pressed_enter) && has_doc {
                        match tab.resolve_page_input(&tab.page_input_buf) {
                            Some(p) => tab.jump_to_page(p),
                            None => tab.page_input_buf = tab.page_label(tab.current_page),
                        }
                        if pressed_enter {
                            edit.surrender_focus();
                        }
                    }
                    let total = if has_labels {
                        format!("({} / {})", tab.current_page + 1, tab.page_count)
                    } else {
                        format!("/ {}", tab.page_count)
                    };
                    ui.label(rich_regular(total, 12.0, palette.text_muted));

                    if icon_button(
                        ui,
                        palette,
                        Icon::NextPage,
                        24.0,
                        false,
                        has_doc && tab.current_page + 1 < tab.page_count,
                        app.tr.t(TextKey::ToolbarNext),
                    )
                    .clicked()
                    {
                        tab.go_to_page(tab.current_page.saturating_add(1));
                    }
                    if icon_button(
                        ui,
                        palette,
                        Icon::LastPage,
                        24.0,
                        false,
                        has_doc && tab.current_page + 1 < tab.page_count,
                        app.tr.t(TextKey::NavLast),
                    )
                    .clicked()
                    {
                        tab.jump_to_page(tab.page_count - 1);
                    }
                });

                // Right: layout quick switch, reading bg, fit width/page, zoom slider + presets
                cols[2].with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;

                    let zoom_txt = format!("{}%", tab.zoom_pct);
                    egui::ComboBox::from_id_salt("bottom_zoom_presets")
                        .selected_text(rich_semibold(zoom_txt, 12.0, palette.text))
                        .width(60.0)
                        .show_ui(ui, |ui| {
                            for p in ZOOM_PRESETS {
                                if ui.selectable_label(tab.zoom_pct == p, format!("{p}%")).clicked()
                                {
                                    tab.set_zoom(p);
                                }
                            }
                            ui.separator();
                            if ui
                                .selectable_label(false, app.tr.t(TextKey::ToolbarFitWidth))
                                .clicked()
                            {
                                tab.fit_width(avail_w);
                            }
                            if ui
                                .selectable_label(false, app.tr.t(TextKey::ToolbarFitPage))
                                .clicked()
                            {
                                tab.fit_page(avail_w, avail_h);
                            }
                        });

                    if icon_button(
                        ui,
                        palette,
                        Icon::ZoomIn,
                        22.0,
                        false,
                        tab.zoom_pct < 400,
                        app.tr.t(TextKey::ToolbarZoomIn),
                    )
                    .clicked()
                    {
                        tab.set_zoom(tab.zoom_pct.saturating_add(25));
                    }

                    let mut z = tab.zoom_pct;
                    let slider = ui.add_sized(
                        vec2(88.0, 18.0),
                        egui::Slider::new(&mut z, 25..=400).show_value(false),
                    );
                    if slider.changed() {
                        tab.set_zoom(z);
                    }

                    if icon_button(
                        ui,
                        palette,
                        Icon::ZoomOut,
                        22.0,
                        false,
                        tab.zoom_pct > 25,
                        app.tr.t(TextKey::ToolbarZoomOut),
                    )
                    .clicked()
                    {
                        tab.set_zoom(tab.zoom_pct.saturating_sub(25));
                    }

                    ui.separator();

                    if icon_button(
                        ui,
                        palette,
                        Icon::FitPage,
                        22.0,
                        false,
                        true,
                        app.tr.t(TextKey::ToolbarFitPage),
                    )
                    .clicked()
                    {
                        tab.fit_page(avail_w, avail_h);
                    }
                    if icon_button(
                        ui,
                        palette,
                        Icon::FitWidth,
                        22.0,
                        false,
                        true,
                        app.tr.t(TextKey::ToolbarFitWidth),
                    )
                    .clicked()
                    {
                        tab.fit_width(avail_w);
                    }

                    // Reading background popup selector
                    ui.menu_button("◉", |ui| {
                        for mode in ReadingMode::ALL {
                            if ui
                                .selectable_label(
                                    tab.reading_mode == mode,
                                    app.tr.t(mode.label_key()),
                                )
                                .clicked()
                            {
                                tab.set_reading_mode(mode);
                                set_default_reading = Some(mode);
                                ui.close();
                            }
                        }
                    })
                    .response
                    .on_hover_text(app.tr.t(TextKey::ReadingBgLabel));

                    for (mode, ic, key) in [
                        (LayoutMode::TwoPage, Icon::TwoPage, TextKey::LayoutTwoPage),
                        (LayoutMode::Continuous, Icon::Continuous, TextKey::LayoutContinuous),
                        (LayoutMode::SinglePage, Icon::SinglePage, TextKey::LayoutSingle),
                    ] {
                        if icon_button(
                            ui,
                            palette,
                            ic,
                            22.0,
                            tab.layout_mode == mode,
                            true,
                            app.tr.t(key),
                        )
                        .clicked()
                        {
                            tab.set_layout(mode);
                        }
                    }
                });
            });
        });

    if toggle_sidebar {
        app.show_sidebar = !app.show_sidebar;
        app.save_prefs();
    }
    if let Some(mode) = set_default_reading {
        app.default_reading_mode = mode;
        app.save_prefs();
    }
    if open_signatures {
        app.show_sidebar = true;
        app.sidebar_tab = SidebarTab::Signatures;
    }
}
