use eframe::egui::{
    self, vec2, Align, CornerRadius, Layout, Margin, RichText, Sense, Stroke,
};
use velopdf_i18n::TextKey;

use crate::app::AzaharPdfApp;
use crate::document_tab::{LayoutMode, SigSummaryKind};
use crate::icons::{icon_button, paint_icon, Icon};
use crate::sidebar::SidebarTab;
use crate::theme::{AppPalette, ReadingMode};

const ZOOM_PRESETS: [u32; 8] = [50, 75, 100, 125, 150, 200, 300, 400];

pub fn render_bottom_bar(app: &mut AzaharPdfApp, ctx: &egui::Context, palette: &AppPalette) {
    if app.slideshow || app.active_tab.is_none() {
        return;
    }

    let mut toggle_sidebar = false;
    let mut open_signatures = false;

    egui::TopBottomPanel::bottom("bottom_bar")
        .exact_height(36.0)
        .frame(
            egui::Frame::default()
                .fill(palette.surface)
                .inner_margin(Margin::symmetric(10, 0))
                .stroke(Stroke::new(1.0_f32, palette.border)),
        )
        .show(ctx, |ui| {
            let sr = ctx.screen_rect();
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
                        ui.label(
                            RichText::new(format!("{ms:.1} ms"))
                                .size(11.0)
                                .color(palette.text_muted),
                        );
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
                                    ui.label(RichText::new(text).size(10.5).strong().color(c));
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
                    let center_w = 196.0;
                    let pad = ((ui.available_width() - center_w) * 0.5).max(0.0);
                    ui.add_space(pad);
                    ui.spacing_mut().item_spacing.x = 4.0;

                    let has_doc = tab.page_count > 0;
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
                        tab.go_to_page(0);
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
                            .desired_width(36.0)
                            .horizontal_align(Align::Center),
                    );
                    if edit.lost_focus() && has_doc {
                        if let Ok(p) = tab.page_input_buf.trim().parse::<usize>() {
                            if p >= 1 && p <= tab.page_count {
                                tab.go_to_page(p - 1);
                            } else {
                                tab.page_input_buf = (tab.current_page + 1).to_string();
                            }
                        } else {
                            tab.page_input_buf = (tab.current_page + 1).to_string();
                        }
                    }
                    ui.label(
                        RichText::new(format!("/ {}", tab.page_count))
                            .size(11.5)
                            .color(palette.text_muted),
                    );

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
                        tab.go_to_page(tab.page_count - 1);
                    }
                });

                // Right: layout quick switch, reading bg, fit width/page, zoom slider + presets
                cols[2].with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;

                    let zoom_txt = format!("{}%", tab.zoom_pct);
                    egui::ComboBox::from_id_salt("bottom_zoom_presets")
                        .selected_text(RichText::new(zoom_txt).size(11.0).strong())
                        .width(56.0)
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
                                ui.close_menu();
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
    }
    if open_signatures {
        app.show_sidebar = true;
        app.sidebar_tab = SidebarTab::Signatures;
    }
}
