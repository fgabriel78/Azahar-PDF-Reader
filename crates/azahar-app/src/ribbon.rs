use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, CornerRadius, Layout, Margin, Rect, Sense, Stroke,
    StrokeKind,
};
use azahar_i18n::{Language, TextKey};

use crate::app::AzaharPdfApp;
use crate::document_tab::{
    AnnotationTool, DocTab, LayoutMode, PendingAnnotation, PendingAnnotationKind, SigSummaryKind,
    StampKind, ANNOTATION_COLORS,
};
use crate::icons::{icon_button, paint_icon, ribbon_button, ribbon_divider, Icon};
use crate::sidebar::SidebarTab;
use crate::theme::{
    blend_opaque, font_regular, font_semibold, layout_single_line_ellipsis, rich_regular,
    rich_semibold, AppPalette, ReadingMode,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RibbonTab {
    Home,
    View,
    Annotate,
    Fill,
    Sign,
}

const ZOOM_PRESETS: [u32; 8] = [50, 75, 100, 125, 150, 200, 300, 400];

pub fn render_top_chrome(app: &mut AzaharPdfApp, root_ui: &mut egui::Ui, palette: &AppPalette) {
    if app.slideshow {
        return;
    }
    let ctx = root_ui.ctx().clone();

    // Tier 1: Multi-document tab strip (PDFgear style)
    let mut activate_home = false;
    let mut activate_tab: Option<usize> = None;
    let mut close_tab: Option<usize> = None;
    let mut open_new = false;
    let mut toggle_theme = false;
    let mut toggle_shortcuts = false;
    let mut set_lang: Option<Language> = None;
    let mut enter_slideshow = false;

    egui::Panel::top("tab_strip")
        .exact_size(36.0)
        .frame(
            egui::Frame::default()
                .fill(palette.tab_strip_bg)
                .inner_margin(Margin::symmetric(8, 0))
                .stroke(Stroke::new(1.0_f32, palette.border)),
        )
        .show(root_ui, |ui| {
            ui.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;

                // Home tab pill
                let home_active = app.active_tab.is_none();
                let (h_rect, h_resp) = ui.allocate_exact_size(vec2(82.0, 28.0), Sense::click());
                let h_bg = if home_active {
                    palette.tab_active_bg
                } else if h_resp.hovered() {
                    palette.tab_hover_bg
                } else {
                    Color32::TRANSPARENT
                };
                if h_bg != Color32::TRANSPARENT {
                    ui.painter().rect_filled(
                        h_rect,
                        CornerRadius {
                            nw: 7,
                            ne: 7,
                            sw: if home_active { 0 } else { 7 },
                            se: if home_active { 0 } else { 7 },
                        },
                        h_bg,
                    );
                }
                if home_active {
                    ui.painter().rect_filled(
                        Rect::from_min_max(h_rect.left_top(), pos2(h_rect.right(), h_rect.top() + 2.5)),
                        CornerRadius::same(2),
                        palette.accent,
                    );
                }
                if let Some(ref tex) = app.app_icon_tex {
                    ui.painter().image(
                        tex.id(),
                        Rect::from_center_size(pos2(h_rect.left() + 17.0, h_rect.center().y), vec2(16.0, 16.0)),
                        Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );
                } else {
                    paint_icon(
                        ui.painter(),
                        Rect::from_center_size(pos2(h_rect.left() + 17.0, h_rect.center().y), vec2(15.0, 15.0)),
                        Icon::Home,
                        if home_active { palette.accent } else { palette.text_muted },
                    );
                }
                ui.painter().text(
                    pos2((h_rect.left() + 31.0).round(), h_rect.center().y.round()),
                    Align2::LEFT_CENTER,
                    app.tr.t(TextKey::TabHome),
                    if home_active { font_semibold(13.0) } else { font_regular(13.0) },
                    if home_active { palette.text } else { palette.text_muted },
                );
                if home_active {
                    // Cover bottom seam so active tab blends cleanly into the panel below
                    ui.painter().rect_filled(
                        Rect::from_min_max(
                            pos2(h_rect.left(), h_rect.bottom() - 1.0),
                            pos2(h_rect.right(), h_rect.bottom() + 4.0),
                        ),
                        CornerRadius::ZERO,
                        palette.tab_active_bg,
                    );
                }
                if h_resp.clicked() {
                    activate_home = true;
                }

                // Document tabs
                let right_reserve = 148.0;
                let tabs_avail = (ui.available_width() - right_reserve).max(60.0);
                ui.allocate_ui(vec2(tabs_avail, 30.0), |ui| {
                    egui::ScrollArea::horizontal()
                        .id_salt("doc_tabs_scroll")
                        .auto_shrink([false, true])
                        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                        .show(ui, |ui| {
                            ui.horizontal_centered(|ui| {
                                ui.spacing_mut().item_spacing.x = 3.0;
                                for (i, tab) in app.tabs.iter().enumerate() {
                                    let is_active = app.active_tab == Some(i);
                                    let tab_w = 240.0_f32.min(
                                        (tabs_avail / (app.tabs.len().max(1) as f32) - 4.0)
                                            .max(120.0),
                                    );
                                    let (t_rect, t_resp) =
                                        ui.allocate_exact_size(vec2(tab_w, 28.0), Sense::click());
                                    let t_bg = if is_active {
                                        palette.tab_active_bg
                                    } else if t_resp.hovered() {
                                        palette.tab_hover_bg
                                    } else {
                                        Color32::TRANSPARENT
                                    };
                                    if t_bg != Color32::TRANSPARENT {
                                        ui.painter().rect_filled(
                                            t_rect,
                                            CornerRadius {
                                                nw: 7,
                                                ne: 7,
                                                sw: if is_active { 0 } else { 7 },
                                                se: if is_active { 0 } else { 7 },
                                            },
                                            t_bg,
                                        );
                                    }
                                    if is_active {
                                        ui.painter().rect_filled(
                                            Rect::from_min_max(
                                                t_rect.left_top(),
                                                pos2(t_rect.right(), t_rect.top() + 2.5),
                                            ),
                                            CornerRadius::same(2),
                                            palette.accent,
                                        );
                                        // Cover bottom seam so active tab blends cleanly into the panel below
                                        ui.painter().rect_filled(
                                            Rect::from_min_max(
                                                pos2(t_rect.left(), t_rect.bottom() - 1.0),
                                                pos2(t_rect.right(), t_rect.bottom() + 4.0),
                                            ),
                                            CornerRadius::ZERO,
                                            palette.tab_active_bg,
                                        );
                                    }

                                    // Small PDF dot
                                    let dot_rect = Rect::from_center_size(
                                        pos2(t_rect.left() + 14.0, t_rect.center().y),
                                        vec2(14.0, 14.0),
                                    );
                                    ui.painter().rect_filled(
                                        dot_rect,
                                        CornerRadius::same(3),
                                        palette.pdf_badge_bg,
                                    );
                                    ui.painter().text(
                                        pos2(dot_rect.center().x.round(), dot_rect.center().y.round()),
                                        Align2::CENTER_CENTER,
                                        "P",
                                        font_semibold(9.0),
                                        palette.pdf_badge_fg,
                                    );

                                    // Title (single-line pixel-accurate truncation with ellipsis)
                                    let close_center = pos2(t_rect.right() - 14.0, t_rect.center().y);
                                    let title_left = (dot_rect.right() + 7.0).round();
                                    let title_right = (close_center.x - 13.0).round();
                                    let max_tx = (title_right - title_left).max(16.0);
                                    let t_font = if is_active { font_semibold(13.0) } else { font_regular(13.0) };
                                    let t_col = if is_active { palette.text } else { palette.text_muted };
                                    let galley = layout_single_line_ellipsis(
                                        ui,
                                        tab.title.clone(),
                                        t_font,
                                        t_col,
                                        max_tx,
                                    );
                                    let title_clip = Rect::from_min_max(
                                        pos2(title_left, (t_rect.top() + 3.0).round()),
                                        pos2(title_right, (t_rect.bottom() - 1.0).round()),
                                    );
                                    ui.painter().with_clip_rect(title_clip).galley(
                                        pos2(
                                            title_left,
                                            (t_rect.center().y - galley.size().y * 0.5).round(),
                                        ),
                                        galley,
                                        t_col,
                                    );

                                    // Close button
                                    let x_rect = Rect::from_center_size(close_center, vec2(18.0, 18.0));
                                    let mut child =
                                        ui.new_child(egui::UiBuilder::new().max_rect(x_rect));
                                    let x_resp = icon_button(
                                        &mut child,
                                        palette,
                                        Icon::Close,
                                        18.0,
                                        false,
                                        true,
                                        app.tr.t(TextKey::CloseTabTooltip),
                                    );
                                    let full_tip = tab
                                        .path
                                        .as_ref()
                                        .map(|p| p.to_string_lossy().into_owned())
                                        .unwrap_or_else(|| tab.title.clone());
                                    let t_resp = t_resp.on_hover_text(full_tip);

                                    if x_resp.clicked() || t_resp.middle_clicked() {
                                        close_tab = Some(i);
                                    } else if t_resp.clicked() {
                                        activate_tab = Some(i);
                                    }
                                }

                                if icon_button(
                                    ui,
                                    palette,
                                    Icon::Plus,
                                    26.0,
                                    false,
                                    true,
                                    app.tr.t(TextKey::NewTabTooltip),
                                )
                                .clicked()
                                {
                                    open_new = true;
                                }
                            });
                        });
                });

                // Right-aligned quick controls
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    if app.active_tab.is_some()
                        && icon_button(
                            ui,
                            palette,
                            Icon::Slideshow,
                            26.0,
                            false,
                            true,
                            app.tr.t(TextKey::ToolSlideshow),
                        )
                        .clicked()
                    {
                        enter_slideshow = true;
                    }
                    let (t_icon, t_tip) = if app.dark_mode {
                        (Icon::Sun, app.tr.t(TextKey::ThemeLight))
                    } else {
                        (Icon::Moon, app.tr.t(TextKey::ThemeDark))
                    };
                    if icon_button(ui, palette, t_icon, 26.0, false, true, t_tip).clicked() {
                        toggle_theme = true;
                    }
                    if icon_button(
                        ui,
                        palette,
                        Icon::Keyboard,
                        26.0,
                        app.shortcuts_open,
                        true,
                        app.tr.t(TextKey::ShortcutsHint),
                    )
                    .clicked()
                    {
                        toggle_shortcuts = true;
                    }
                    let lang_code = app.tr.language().code().to_uppercase();
                    egui::ComboBox::from_id_salt("top_lang_selector")
                        .selected_text(rich_semibold(lang_code, 12.0, palette.text))
                        .width(50.0)
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_label(*app.tr.language() == Language::Es, "Español")
                                .clicked()
                            {
                                set_lang = Some(Language::Es);
                            }
                            if ui
                                .selectable_label(*app.tr.language() == Language::En, "English")
                                .clicked()
                            {
                                set_lang = Some(Language::En);
                            }
                        });
                });
            });
        });

    if activate_home {
        app.active_tab = None;
    }
    if let Some(i) = activate_tab {
        app.active_tab = Some(i);
    }
    if let Some(i) = close_tab {
        app.request_close_tab(i);
    }
    if open_new {
        app.prompt_open_file(false);
    }
    if toggle_theme {
        app.dark_mode = !app.dark_mode;
        app.save_prefs();
    }
    if toggle_shortcuts {
        app.shortcuts_open = !app.shortcuts_open;
    }
    if let Some(l) = set_lang {
        app.tr.set_language(l);
        app.save_prefs();
    }
    if enter_slideshow {
        app.set_slideshow(&ctx, true);
    }

    // Tier 2: Office / PDFgear style Ribbon (only when a document tab is active)
    if app.active_tab.is_none() {
        return;
    }

    // Ribbon category bar
    egui::Panel::top("ribbon_categories")
        .exact_size(28.0)
        .frame(
            egui::Frame::default()
                .fill(palette.surface)
                .inner_margin(Margin::symmetric(10, 0))
                .stroke(Stroke::new(1.0_f32, palette.border)),
        )
        .show(root_ui, |ui| {
            ui.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let active_has_forms = app
                    .active_tab
                    .and_then(|idx| app.tabs.get(idx))
                    .is_some_and(|tab| !tab.form_fields.is_empty());
                if app.ribbon_tab == RibbonTab::Fill && !active_has_forms {
                    app.ribbon_tab = RibbonTab::Home;
                }
                let mut categories = vec![
                    (RibbonTab::Home, TextKey::RibbonHome),
                    (RibbonTab::View, TextKey::RibbonView),
                    (RibbonTab::Annotate, TextKey::RibbonAnnotate),
                ];
                if active_has_forms {
                    categories.push((RibbonTab::Fill, TextKey::RibbonFill));
                }
                categories.push((RibbonTab::Sign, TextKey::RibbonSign));
                for (rt, key) in categories {
                    let active = app.ribbon_tab == rt;
                    let label = app.tr.t(key);
                    let font = if active { font_semibold(13.0) } else { font_regular(13.0) };
                    let galley = ui.painter().layout_no_wrap(label.to_string(), font.clone(), palette.text);
                    let (rect, resp) = ui.allocate_exact_size(
                        vec2(galley.size().x + 22.0, 26.0),
                        Sense::click(),
                    );
                    if resp.hovered() && !active {
                        ui.painter()
                            .rect_filled(rect, CornerRadius::same(4), palette.hover_fill);
                    }
                    ui.painter().text(
                        pos2(rect.center().x.round(), rect.center().y.round()),
                        Align2::CENTER_CENTER,
                        label,
                        font,
                        if active { palette.accent } else { palette.text_muted },
                    );
                    if active {
                        let line = Rect::from_min_max(
                            pos2(rect.left() + 6.0, rect.bottom() - 2.5),
                            pos2(rect.right() - 6.0, rect.bottom()),
                        );
                        ui.painter()
                            .rect_filled(line, CornerRadius::same(2), palette.accent);
                    }
                    if resp.clicked() {
                        app.ribbon_tab = rt;
                        app.ribbon_collapsed = false;
                    }
                }

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let (c_icon, c_tip) = if app.ribbon_collapsed {
                        (Icon::ChevronDown, app.tr.t(TextKey::RibbonExpand))
                    } else {
                        (Icon::ChevronUp, app.tr.t(TextKey::RibbonCollapse))
                    };
                    if icon_button(ui, palette, c_icon, 22.0, false, true, c_tip).clicked() {
                        app.ribbon_collapsed = !app.ribbon_collapsed;
                        app.save_prefs();
                    }
                    if icon_button(
                        ui,
                        palette,
                        Icon::Settings,
                        22.0,
                        app.settings_open,
                        true,
                        app.tr.t(TextKey::SettingsTitle),
                    )
                    .clicked()
                    {
                        app.settings_open = true;
                    }
                });
            });
        });

    // Ribbon tool strip
    let mut ribbon_open = false;
    let mut ribbon_save = false;
    let mut ribbon_print = false;
    let mut ribbon_save_copy = false;
    let mut ribbon_email = false;
    let mut ribbon_reveal = false;
    let mut ribbon_export_page = false;
    let mut ribbon_undo = false;
    let mut ribbon_delete_annotation = false;
    let mut ribbon_copy = false;
    let mut ribbon_sign = false;
    let mut ribbon_verify = false;
    let mut ribbon_props = false;
    let mut ribbon_slideshow = false;
    let mut ribbon_toggle_sidebar = false;
    let mut set_default_reading: Option<ReadingMode> = None;

    if !app.ribbon_collapsed {
    egui::Panel::top("ribbon_tools")
        .exact_size(60.0)
        .frame(
            egui::Frame::default()
                .fill(palette.surface)
                .inner_margin(Margin::symmetric(10, 4))
                .stroke(Stroke::new(1.0_f32, palette.border)),
        )
        .show(root_ui, |ui| {
            let sr = ctx.content_rect();
            let avail_w = (sr.width() - if app.show_sidebar { 300.0 } else { 52.0 }).max(240.0);
            let avail_h = (sr.height() - 160.0).max(240.0);

            egui::ScrollArea::horizontal()
                .id_salt("ribbon_tools_scroll")
                .auto_shrink([false, true])
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                .show(ui, |ui| {
                    ui.horizontal_centered(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let Some(idx) = app.active_tab else { return };
                        let Some(tab) = app.tabs.get_mut(idx) else { return };

                        match app.ribbon_tab {
                            RibbonTab::Home => {
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::OpenFolder,
                                    app.tr.t(TextKey::ToolbarOpen),
                                    false,
                                    true,
                                )
                                .clicked()
                                {
                                    ribbon_open = true;
                                }
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::Save,
                                    app.tr.t(TextKey::ToolSave),
                                    false,
                                    tab.has_unsaved_changes(),
                                )
                                .clicked()
                                {
                                    ribbon_save = true;
                                }
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::Save,
                                    app.tr.t(TextKey::ToolSaveCopy),
                                    false,
                                    true,
                                )
                                .clicked()
                                {
                                    ribbon_save_copy = true;
                                }
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::Print,
                                    app.tr.t(TextKey::ToolPrint),
                                    false,
                                    !app.print_in_progress,
                                )
                                .clicked()
                                {
                                    ribbon_print = true;
                                }
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::Mail,
                                    app.tr.t(TextKey::ToolEmail),
                                    false,
                                    tab.path.is_some(),
                                )
                                .clicked()
                                {
                                    ribbon_email = true;
                                }
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::Reveal,
                                    app.tr.t(TextKey::ToolReveal),
                                    false,
                                    tab.path.is_some(),
                                )
                                .clicked()
                                {
                                    ribbon_reveal = true;
                                }
                                ribbon_divider(ui, palette);

                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::SelectText,
                                    app.tr.t(TextKey::ToolSelectText),
                                    !tab.hand_tool,
                                    true,
                                )
                                .clicked()
                                {
                                    tab.hand_tool = false;
                                }
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::Hand,
                                    app.tr.t(TextKey::ToolHand),
                                    tab.hand_tool,
                                    true,
                                )
                                .clicked()
                                {
                                    tab.hand_tool = true;
                                }
                                tool_toggle_button(
                                    ui,
                                    palette,
                                    tab,
                                    Icon::Camera,
                                    app.tr.t(TextKey::ToolSnapshot),
                                    AnnotationTool::Snapshot,
                                );
                                let has_sel = tab.selected_text().is_some();
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::Copy,
                                    app.tr.t(TextKey::ToolCopy),
                                    false,
                                    has_sel,
                                )
                                .clicked()
                                {
                                    ribbon_copy = true;
                                }
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::Search,
                                    app.tr.t(TextKey::ToolSearch),
                                    tab.search_open,
                                    true,
                                )
                                .clicked()
                                {
                                    if tab.search_open {
                                        tab.close_search();
                                    } else {
                                        tab.search_open = true;
                                        tab.search_focus_req = true;
                                    }
                                }
                                ribbon_divider(ui, palette);

                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::ZoomOut,
                                    app.tr.t(TextKey::ToolbarZoomOut),
                                    false,
                                    tab.zoom_pct > 25,
                                )
                                .clicked()
                                {
                                    tab.set_zoom(tab.zoom_pct.saturating_sub(25));
                                }

                                let zoom_str = format!("{}%", tab.zoom_pct);
                                egui::ComboBox::from_id_salt("ribbon_zoom_preset")
                                    .selected_text(rich_semibold(zoom_str, 12.0, palette.text))
                                    .width(70.0)
                                    .show_ui(ui, |ui| {
                                        for preset in ZOOM_PRESETS {
                                            if ui
                                                .selectable_label(
                                                    tab.zoom_pct == preset,
                                                    format!("{preset}%"),
                                                )
                                                .clicked()
                                            {
                                                tab.set_zoom(preset);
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

                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::ZoomIn,
                                    app.tr.t(TextKey::ToolbarZoomIn),
                                    false,
                                    tab.zoom_pct < 400,
                                )
                                .clicked()
                                {
                                    tab.set_zoom(tab.zoom_pct.saturating_add(25));
                                }
                                tool_toggle_button(
                                    ui,
                                    palette,
                                    tab,
                                    Icon::ZoomArea,
                                    app.tr.t(TextKey::ToolZoomArea),
                                    AnnotationTool::ZoomArea,
                                );
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::FitWidth,
                                    app.tr.t(TextKey::ToolbarFitWidth),
                                    false,
                                    true,
                                )
                                .clicked()
                                {
                                    tab.fit_width(avail_w);
                                }
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::FitPage,
                                    app.tr.t(TextKey::ToolbarFitPage),
                                    false,
                                    true,
                                )
                                .clicked()
                                {
                                    tab.fit_page(avail_w, avail_h);
                                }
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::ActualSize,
                                    app.tr.t(TextKey::ToolbarZoom100),
                                    tab.zoom_pct == 100,
                                    true,
                                )
                                .clicked()
                                {
                                    tab.set_zoom(100);
                                }
                                ribbon_divider(ui, palette);

                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::RotateLeft,
                                    app.tr.t(TextKey::ToolRotateLeft),
                                    false,
                                    true,
                                )
                                .clicked()
                                {
                                    tab.rotate_left();
                                }
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::RotateRight,
                                    app.tr.t(TextKey::ToolRotateRight),
                                    false,
                                    true,
                                )
                                .clicked()
                                {
                                    tab.rotate_right();
                                }
                                ribbon_divider(ui, palette);

                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::Sign,
                                    app.tr.t(TextKey::ToolbarSign),
                                    false,
                                    true,
                                )
                                .clicked()
                                {
                                    ribbon_sign = true;
                                }
                            }
                            RibbonTab::View => {
                                for (mode, ic, key) in [
                                    (LayoutMode::SinglePage, Icon::SinglePage, TextKey::LayoutSingle),
                                    (LayoutMode::Continuous, Icon::Continuous, TextKey::LayoutContinuous),
                                    (LayoutMode::TwoPage, Icon::TwoPage, TextKey::LayoutTwoPage),
                                    (LayoutMode::TwoPageContinuous, Icon::TwoPageCont, TextKey::LayoutTwoPageCont),
                                ] {
                                    if ribbon_button(
                                        ui,
                                        palette,
                                        ic,
                                        app.tr.t(key),
                                        tab.layout_mode == mode,
                                        true,
                                    )
                                    .clicked()
                                    {
                                        tab.set_layout(mode);
                                    }
                                }
                                ribbon_divider(ui, palette);

                                ui.label(rich_regular(
                                    app.tr.t(TextKey::ReadingBgLabel),
                                    12.0,
                                    palette.text_muted,
                                ));
                                for mode in ReadingMode::ALL {
                                    let active = tab.reading_mode == mode;
                                    let label = app.tr.t(mode.label_key());
                                    let pill_font = if active { font_semibold(12.0) } else { font_regular(12.0) };
                                    let l_galley = ui.painter().layout_no_wrap(
                                        label.to_string(),
                                        pill_font.clone(),
                                        if active { palette.accent } else { palette.text },
                                    );
                                    let pill_w = (l_galley.size().x + 36.0).max(66.0);
                                    let (rect, resp) =
                                        ui.allocate_exact_size(vec2(pill_w, 32.0), Sense::click());
                                    let bg = if active {
                                        palette.accent_soft
                                    } else if resp.hovered() {
                                        palette.hover_fill
                                    } else {
                                        palette.surface_subtle
                                    };
                                    ui.painter().rect_filled(rect, CornerRadius::same(6), bg);
                                    ui.painter().rect_stroke(
                                        rect,
                                        CornerRadius::same(6),
                                        Stroke::new(
                                            if active { 1.4_f32 } else { 1.0_f32 },
                                            if active { palette.accent } else { palette.border },
                                        ),
                                        StrokeKind::Inside,
                                    );
                                    let sw_center = pos2((rect.left() + 14.0).round(), rect.center().y.round());
                                    ui.painter().circle_filled(sw_center, 6.5, mode.swatch_color());
                                    ui.painter().circle_stroke(
                                        sw_center,
                                        6.5,
                                        Stroke::new(1.0_f32, palette.border_strong),
                                    );
                                    ui.painter().galley(
                                        pos2(
                                            (rect.left() + 26.0).round(),
                                            (rect.center().y - l_galley.size().y * 0.5).round(),
                                        ),
                                        l_galley,
                                        if active { palette.accent } else { palette.text },
                                    );
                                    if resp.on_hover_text(label).clicked() {
                                        tab.set_reading_mode(mode);
                                        set_default_reading = Some(mode);
                                    }
                                }
                                ribbon_divider(ui, palette);

                                let scroll_icon = if tab.auto_scroll {
                                    Icon::Pause
                                } else {
                                    Icon::AutoScroll
                                };
                                if ribbon_button(
                                    ui,
                                    palette,
                                    scroll_icon,
                                    app.tr.t(TextKey::ToolAutoScroll),
                                    tab.auto_scroll,
                                    tab.layout_mode.is_continuous(),
                                )
                                .clicked()
                                {
                                    tab.auto_scroll = !tab.auto_scroll;
                                }
                                if tab.auto_scroll && tab.layout_mode.is_continuous() {
                                    ui.vertical(|ui| {
                                        ui.add_space(6.0);
                                        ui.label(rich_regular(
                                            app.tr.t(TextKey::ToolAutoScrollSpeed),
                                            11.0,
                                            palette.text_muted,
                                        ));
                                        ui.add(
                                            egui::Slider::new(&mut tab.auto_scroll_speed, 15.0..=260.0)
                                                .show_value(false)
                                                .step_by(5.0),
                                        );
                                    });
                                }
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::Slideshow,
                                    app.tr.t(TextKey::ToolSlideshow),
                                    false,
                                    true,
                                )
                                .clicked()
                                {
                                    ribbon_slideshow = true;
                                }
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::Camera,
                                    app.tr.t(TextKey::ToolExportPage),
                                    false,
                                    true,
                                )
                                .clicked()
                                {
                                    ribbon_export_page = true;
                                }
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::Sidebar,
                                    app.tr.t(TextKey::ToolbarSidebar),
                                    app.show_sidebar,
                                    true,
                                )
                                .clicked()
                                {
                                    ribbon_toggle_sidebar = true;
                                }
                            }
                            RibbonTab::Annotate => {
                                let selection = tab
                                    .selection
                                    .as_ref()
                                    .filter(|selection| {
                                        !selection.rects.is_empty()
                                    })
                                    .map(|selection| (selection.page_idx, selection.rects.clone()));
                                let has_selection = selection.is_some();
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::Highlight,
                                    app.tr.t(TextKey::AnnotationHighlight),
                                    false,
                                    has_selection,
                                )
                                .clicked()
                                {
                                    if let Some((page_idx, rects)) = selection.clone() {
                                        tab.add_annotation(
                                            PendingAnnotation::new(
                                                page_idx,
                                                PendingAnnotationKind::Highlight { rects },
                                            )
                                            .with_color(tab.annotation_color),
                                        );
                                        tab.selection = None;
                                    }
                                }
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::Underline,
                                    app.tr.t(TextKey::AnnotationUnderline),
                                    false,
                                    has_selection,
                                )
                                .clicked()
                                {
                                    if let Some((page_idx, rects)) = selection.clone() {
                                        tab.add_annotation(
                                            PendingAnnotation::new(
                                                page_idx,
                                                PendingAnnotationKind::Underline { rects },
                                            )
                                            .with_color(tab.annotation_color),
                                        );
                                        tab.selection = None;
                                    }
                                }
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::StrikeOut,
                                    app.tr.t(TextKey::AnnotationStrikeOut),
                                    false,
                                    has_selection,
                                )
                                .clicked()
                                {
                                    if let Some((page_idx, rects)) = selection {
                                        tab.add_annotation(
                                            PendingAnnotation::new(
                                                page_idx,
                                                PendingAnnotationKind::StrikeOut { rects },
                                            )
                                            .with_color(tab.annotation_color),
                                        );
                                        tab.selection = None;
                                    }
                                }
                                ribbon_divider(ui, palette);
                                tool_toggle_button(
                                    ui,
                                    palette,
                                    tab,
                                    Icon::Sign,
                                    app.tr.t(TextKey::AnnotationFreehand),
                                    AnnotationTool::Ink,
                                );
                                tool_toggle_button(
                                    ui,
                                    palette,
                                    tab,
                                    Icon::TextNote,
                                    app.tr.t(TextKey::AnnotationTextNote),
                                    AnnotationTool::TextNote,
                                );
                                tool_toggle_button(
                                    ui,
                                    palette,
                                    tab,
                                    Icon::TextBox,
                                    app.tr.t(TextKey::AnnotationTextBox),
                                    AnnotationTool::FreeText,
                                );
                                tool_toggle_button(
                                    ui,
                                    palette,
                                    tab,
                                    Icon::Square,
                                    app.tr.t(TextKey::AnnotationRect),
                                    AnnotationTool::Rect,
                                );
                                tool_toggle_button(
                                    ui,
                                    palette,
                                    tab,
                                    Icon::Arrow,
                                    app.tr.t(TextKey::AnnotationArrow),
                                    AnnotationTool::Arrow,
                                );
                                let stamp_active =
                                    matches!(tab.annotation_tool, AnnotationTool::Stamp(_));
                                let stamp_resp = ribbon_button(
                                    ui,
                                    palette,
                                    Icon::Stamp,
                                    app.tr.t(TextKey::AnnotationStamp),
                                    stamp_active,
                                    true,
                                );
                                egui::Popup::menu(&stamp_resp).show(|ui| {
                                    for kind in StampKind::ALL {
                                        let selected =
                                            tab.annotation_tool == AnnotationTool::Stamp(kind);
                                        let c = kind.color();
                                        let text = egui::RichText::new(
                                            app.tr.t(kind.text_key()).to_uppercase(),
                                        )
                                        .color(Color32::from_rgb(c[0], c[1], c[2]))
                                        .strong();
                                        if ui.selectable_label(selected, text).clicked() {
                                            tab.annotation_tool = AnnotationTool::Stamp(kind);
                                            tab.hand_tool = false;
                                            ui.close();
                                        }
                                    }
                                });
                                ribbon_divider(ui, palette);
                                color_swatches(ui, palette, tab, app.tr.t(TextKey::AnnotationColor));
                                ribbon_divider(ui, palette);
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::RotateLeft,
                                    app.tr.t(TextKey::AnnotationUndo),
                                    false,
                                    !tab.annotations.is_empty(),
                                )
                                .clicked()
                                {
                                    ribbon_undo = true;
                                }
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::Eraser,
                                    app.tr.t(TextKey::AnnotationDelete),
                                    false,
                                    tab.selected_annotation.is_some(),
                                )
                                .clicked()
                                {
                                    ribbon_delete_annotation = true;
                                }
                                ribbon_divider(ui, palette);
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::Save,
                                    app.tr.t(TextKey::ToolSave),
                                    false,
                                    tab.has_unsaved_changes(),
                                )
                                .clicked()
                                {
                                    ribbon_save = true;
                                }
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::Save,
                                    app.tr.t(TextKey::ToolSaveCopy),
                                    false,
                                    true,
                                )
                                .clicked()
                                {
                                    ribbon_save_copy = true;
                                }
                            }
                            RibbonTab::Fill => {
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::Save,
                                    app.tr.t(TextKey::ToolSave),
                                    false,
                                    tab.has_unsaved_changes(),
                                )
                                .clicked()
                                {
                                    ribbon_save = true;
                                }
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::Save,
                                    app.tr.t(TextKey::FormSaveCopy),
                                    false,
                                    true,
                                )
                                .clicked()
                                {
                                    ribbon_save_copy = true;
                                }
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::Eraser,
                                    app.tr.t(TextKey::FormClear),
                                    false,
                                    tab.has_form_changes(),
                                )
                                .clicked()
                                {
                                    tab.reset_form();
                                }
                                ribbon_divider(ui, palette);
                                ui.label(rich_regular(
                                    app.tr.t(TextKey::FormFillHint),
                                    12.0,
                                    palette.text_muted,
                                ));
                            }
                            RibbonTab::Sign => {
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::Sign,
                                    app.tr.t(TextKey::ToolbarSign),
                                    false,
                                    true,
                                )
                                .clicked()
                                {
                                    ribbon_sign = true;
                                }
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::ShieldOk,
                                    app.tr.t(TextKey::ToolVerify),
                                    app.show_sidebar && app.sidebar_tab == SidebarTab::Signatures,
                                    true,
                                )
                                .clicked()
                                {
                                    ribbon_verify = true;
                                }
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::Info,
                                    app.tr.t(TextKey::TabProperties),
                                    app.show_sidebar && app.sidebar_tab == SidebarTab::Properties,
                                    true,
                                )
                                .clicked()
                                {
                                    ribbon_props = true;
                                }
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::Save,
                                    app.tr.t(TextKey::ToolSaveCopy),
                                    false,
                                    true,
                                )
                                .clicked()
                                {
                                    ribbon_save_copy = true;
                                }
                                if ribbon_button(
                                    ui,
                                    palette,
                                    Icon::Print,
                                    app.tr.t(TextKey::ToolPrint),
                                    false,
                                    !app.print_in_progress,
                                )
                                .clicked()
                                {
                                    ribbon_print = true;
                                }
                                ribbon_divider(ui, palette);

                                let (badge_col, badge_ic, badge_txt) = match tab.sig_summary() {
                                    SigSummaryKind::None => (
                                        palette.text_muted,
                                        Icon::Info,
                                        app.tr.t(TextKey::SigUnsignedBadge).to_string(),
                                    ),
                                    SigSummaryKind::Valid(n) => (
                                        palette.status_ok,
                                        Icon::ShieldOk,
                                        app.tr.t_fmt(TextKey::SigValidBadge, &[("count", &n.to_string())]),
                                    ),
                                    SigSummaryKind::Modified(n) => (
                                        palette.status_warn,
                                        Icon::ShieldWarn,
                                        app.tr.t_fmt(TextKey::SigWarnBadge, &[("count", &n.to_string())]),
                                    ),
                                    SigSummaryKind::Untrusted(n) => (
                                        palette.status_warn,
                                        Icon::ShieldWarn,
                                        app.tr.t_fmt(TextKey::SigUntrustedBadge, &[("count", &n.to_string())]),
                                    ),
                                    SigSummaryKind::Checking(_) => (
                                        palette.text_muted,
                                        Icon::ShieldOk,
                                        app.tr.t(TextKey::SigCheckingBadge).to_string(),
                                    ),
                                    SigSummaryKind::Invalid => (
                                        palette.status_err,
                                        Icon::ShieldErr,
                                        app.tr.t(TextKey::SigInvalidBadge).to_string(),
                                    ),
                                };
                                egui::Frame::default()
                                    .fill(badge_col.linear_multiply(0.14))
                                    .stroke(Stroke::new(1.0_f32, badge_col.linear_multiply(0.5)))
                                    .corner_radius(CornerRadius::same(14))
                                    .inner_margin(Margin::symmetric(10, 5))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            let (ir, _) = ui.allocate_exact_size(
                                                vec2(15.0, 15.0),
                                                Sense::hover(),
                                            );
                                            paint_icon(ui.painter(), ir, badge_ic, badge_col);
                                            ui.label(rich_semibold(badge_txt, 12.0, badge_col));
                                        });
                                    });
                            }
                        }
                    });
                });
        });

    }

    if ribbon_open {
        app.prompt_open_file(false);
    }
    if ribbon_save {
        app.save_active_tab();
    }
    if ribbon_save_copy {
        app.save_copy_active_tab();
    }
    if ribbon_email {
        app.email_active_tab();
    }
    if ribbon_reveal {
        app.reveal_active_tab();
    }
    if ribbon_export_page {
        if let Some(page) = app.active_tab.and_then(|i| app.tabs.get(i).map(|t| t.current_page)) {
            app.export_page_png(&ctx, page);
        }
    }
    if ribbon_undo {
        if let Some(idx) = app.active_tab {
            app.undo_annotation(idx);
        }
    }
    if ribbon_delete_annotation {
        app.delete_selected_annotation();
    }
    if ribbon_print {
        app.print_active_tab(&ctx);
    }
    if ribbon_copy {
        app.copy_active_selection(&ctx);
    }
    if let Some(mode) = set_default_reading {
        app.default_reading_mode = mode;
        app.save_prefs();
    }
    if ribbon_sign {
        if let Some(page) = app.active_tab.and_then(|i| app.tabs.get(i).map(|t| t.current_page)) {
            app.sign_dialog.open_for_page(page);
        }
    }
    if ribbon_verify {
        app.show_sidebar = true;
        app.sidebar_tab = SidebarTab::Signatures;
    }
    if ribbon_props {
        app.show_sidebar = true;
        app.sidebar_tab = SidebarTab::Properties;
    }
    if ribbon_slideshow {
        app.set_slideshow(&ctx, true);
    }
    if ribbon_toggle_sidebar {
        app.show_sidebar = !app.show_sidebar;
        app.save_prefs();
    }

    // Tier 2.5: Signature stamp visual placement banner
    if app.sig_place_mode {
        let mut cancel_pick = false;
        egui::Panel::top("sig_place_banner")
            .exact_size(36.0)
            .frame(
                egui::Frame::default()
                    .fill(blend_opaque(
                        palette.surface,
                        palette.accent,
                        if palette.dark { 0.24 } else { 0.12 },
                    ))
                    .inner_margin(Margin::symmetric(12, 4))
                    .stroke(Stroke::new(
                        1.0_f32,
                        blend_opaque(
                            palette.surface,
                            palette.accent,
                            if palette.dark { 0.55 } else { 0.40 },
                        ),
                    )),
            )
            .show(root_ui, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let (ir, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                    paint_icon(ui.painter(), ir, Icon::Crosshair, palette.accent);
                    ui.label(rich_semibold(
                        app.tr.t(TextKey::SignPickBanner),
                        12.5,
                        palette.accent,
                    ));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(rich_semibold(
                                    app.tr.t(TextKey::SignPickCancel),
                                    12.0,
                                    palette.text,
                                ))
                                .corner_radius(CornerRadius::same(5)),
                            )
                            .clicked()
                        {
                            cancel_pick = true;
                        }
                    });
                });
            });
        if cancel_pick {
            app.sig_place_mode = false;
            app.sig_place_drag = None;
            app.sign_dialog.open = true;
        }
    }

    // Tier 3: Digital Signature Verification Banner (when signed & not dismissed)
    let mut open_sig_sidebar = false;
    let banner_info = app.active_tab.and_then(|i| app.tabs.get(i)).and_then(|tab| {
        if tab.sig_banner_dismissed {
            return None;
        }
        match tab.sig_summary() {
            SigSummaryKind::None => None,
            SigSummaryKind::Valid(n) => Some((
                palette.status_ok,
                Icon::ShieldOk,
                app.tr
                    .t_fmt(TextKey::SigBannerValid, &[("count", &n.to_string())]),
            )),
            SigSummaryKind::Modified(n) => Some((
                palette.status_warn,
                Icon::ShieldWarn,
                app.tr
                    .t_fmt(TextKey::SigBannerModified, &[("count", &n.to_string())]),
            )),
            SigSummaryKind::Untrusted(n) => Some((
                palette.status_warn,
                Icon::ShieldWarn,
                app.tr
                    .t_fmt(TextKey::SigBannerUntrusted, &[("count", &n.to_string())]),
            )),
            SigSummaryKind::Checking(n) => Some((
                palette.text_muted,
                Icon::ShieldOk,
                app.tr
                    .t_fmt(TextKey::SigBannerChecking, &[("count", &n.to_string())]),
            )),
            SigSummaryKind::Invalid => Some((
                palette.status_err,
                Icon::ShieldErr,
                app.tr.t(TextKey::SigBannerInvalid).to_string(),
            )),
        }
    });
    if let Some((b_col, b_icon, b_msg)) = banner_info {
        let mut dismiss_banner = false;
        egui::Panel::top("sig_verify_banner")
            .exact_size(34.0)
            .frame(
                egui::Frame::default()
                    .fill(blend_opaque(
                        palette.surface,
                        b_col,
                        if palette.dark { 0.22 } else { 0.12 },
                    ))
                    .inner_margin(Margin::symmetric(12, 4))
                    .stroke(Stroke::new(
                        1.0_f32,
                        blend_opaque(
                            palette.surface,
                            b_col,
                            if palette.dark { 0.45 } else { 0.35 },
                        ),
                    )),
            )
            .show(root_ui, |ui| {
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let (ir, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                    paint_icon(ui.painter(), ir, b_icon, b_col);
                    ui.label(rich_semibold(b_msg, 12.5, b_col));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if icon_button(ui, palette, Icon::Close, 22.0, false, true, "").clicked() {
                            dismiss_banner = true;
                        }
                        let view_btn = egui::Button::new(rich_semibold(
                            app.tr.t(TextKey::SigBannerView),
                            12.0,
                            b_col,
                        ))
                        .fill(palette.surface)
                        .stroke(Stroke::new(1.0_f32, b_col.linear_multiply(0.6)))
                        .corner_radius(CornerRadius::same(5));
                        if ui.add(view_btn).clicked() {
                            open_sig_sidebar = true;
                        }
                    });
                });
            });
        if dismiss_banner {
            if let Some(tab) = app.active_tab.and_then(|i| app.tabs.get_mut(i)) {
                tab.sig_banner_dismissed = true;
            }
        }
        if open_sig_sidebar {
            app.show_sidebar = true;
            app.sidebar_tab = SidebarTab::Signatures;
        }
    }

    // Tier 4: Document Search Bar (Ctrl+F)
    let search_open = app
        .active_tab
        .and_then(|i| app.tabs.get(i))
        .is_some_and(|t| t.search_open);
    if search_open {
        let show_results_active = app.show_sidebar && app.sidebar_tab == SidebarTab::Search;
        let mut show_results_clicked = false;
        egui::Panel::top("doc_search_bar")
            .exact_size(38.0)
            .frame(
                egui::Frame::default()
                    .fill(palette.surface_subtle)
                    .inner_margin(Margin::symmetric(12, 4))
                    .stroke(Stroke::new(1.0_f32, palette.border)),
            )
            .show(root_ui, |ui| {
                let Some(tab) = app.active_tab.and_then(|i| app.tabs.get_mut(i)) else {
                    return;
                };
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let (ir, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                    paint_icon(ui.painter(), ir, Icon::Search, palette.text_muted);

                    let edit = egui::TextEdit::singleline(&mut tab.search_query)
                        .id_salt(("search_input", tab.id))
                        .hint_text(app.tr.t(TextKey::SearchPlaceholder))
                        .desired_width(260.0);
                    let resp = ui.add(edit);
                    if tab.search_focus_req {
                        resp.request_focus();
                        tab.search_focus_req = false;
                    }

                    // Re-run search automatically when the query or options change
                    if tab.search_query != tab.search_last_query
                        || tab.search_opts != tab.search_last_opts
                    {
                        tab.run_search();
                    }

                    // Enter / Shift+Enter navigation inside search box
                    if resp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        if ui.input(|i| i.modifiers.shift) {
                            tab.search_prev();
                        } else {
                            tab.search_next();
                        }
                        resp.request_focus();
                    }

                    let opts = &mut tab.search_opts;
                    search_toggle(
                        ui,
                        palette,
                        "Aa",
                        &mut opts.case_sensitive,
                        app.tr.t(TextKey::SearchCaseSensitive),
                    );
                    search_toggle(
                        ui,
                        palette,
                        "\u{2039}ab\u{203A}",
                        &mut opts.whole_word,
                        app.tr.t(TextKey::SearchWholeWord),
                    );
                    search_toggle(
                        ui,
                        palette,
                        "\u{e1}=a",
                        &mut opts.ignore_accents,
                        app.tr.t(TextKey::SearchIgnoreAccents),
                    );

                    let has_hits = !tab.search_hits.is_empty();
                    if icon_button(
                        ui,
                        palette,
                        Icon::ChevronUp,
                        24.0,
                        false,
                        has_hits,
                        app.tr.t(TextKey::SearchPrev),
                    )
                    .clicked()
                    {
                        tab.search_prev();
                    }
                    if icon_button(
                        ui,
                        palette,
                        Icon::ChevronDown,
                        24.0,
                        false,
                        has_hits,
                        app.tr.t(TextKey::SearchNext),
                    )
                    .clicked()
                    {
                        tab.search_next();
                    }

                    if !tab.search_query.trim().is_empty() {
                        if has_hits {
                            ui.label(rich_semibold(
                                format!("{} / {}", tab.search_current + 1, tab.search_hits.len()),
                                12.0,
                                palette.text,
                            ));
                        } else {
                            ui.label(rich_regular(
                                app.tr.t(TextKey::SearchNoMatches),
                                12.0,
                                palette.status_err,
                            ));
                        }
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if icon_button(
                            ui,
                            palette,
                            Icon::Close,
                            24.0,
                            false,
                            true,
                            app.tr.t(TextKey::SearchClose),
                        )
                        .clicked()
                        {
                            tab.close_search();
                        }
                        if icon_button(
                            ui,
                            palette,
                            Icon::Sidebar,
                            24.0,
                            show_results_active,
                            true,
                            app.tr.t(TextKey::SearchShowResults),
                        )
                        .clicked()
                        {
                            show_results_clicked = true;
                        }
                    });
                });
            });
        if show_results_clicked {
            if show_results_active {
                app.show_sidebar = false;
            } else {
                app.show_sidebar = true;
                app.sidebar_tab = SidebarTab::Search;
            }
        }
    }
}

/// Small on/off pill used for the search options (case, whole word, accents).
/// Ribbon button that toggles an annotation/tool mode on the active tab.
fn tool_toggle_button(
    ui: &mut egui::Ui,
    palette: &AppPalette,
    tab: &mut DocTab,
    icon: Icon,
    label: &str,
    tool: AnnotationTool,
) {
    let active = tab.annotation_tool == tool;
    if ribbon_button(ui, palette, icon, label, active, true).clicked() {
        tab.annotation_tool = if active { AnnotationTool::None } else { tool };
        tab.shape_drag = None;
        tab.hand_tool = false;
    }
}

/// Colour picker for new annotations; recolours the selected annotation when there is one.
fn color_swatches(ui: &mut egui::Ui, palette: &AppPalette, tab: &mut DocTab, label: &str) {
    let selected = tab
        .selected_annotation
        .and_then(|i| tab.annotations.get(i))
        .filter(|a| a.supports_color())
        .map(|a| a.effective_color());
    let current = selected.or(tab.annotation_color);
    ui.vertical(|ui| {
        ui.add_space(4.0);
        ui.label(rich_regular(label, 11.0, palette.text_muted));
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            for c in ANNOTATION_COLORS {
                let (rect, resp) = ui.allocate_exact_size(vec2(18.0, 18.0), Sense::click());
                let col = Color32::from_rgb(c[0], c[1], c[2]);
                let is_current = current == Some(c);
                ui.painter().circle_filled(rect.center(), 7.0, col);
                let ring = if is_current {
                    Stroke::new(2.0_f32, palette.accent)
                } else if resp.hovered() {
                    Stroke::new(1.5_f32, palette.text_muted)
                } else {
                    Stroke::new(1.0_f32, palette.border)
                };
                ui.painter().circle_stroke(rect.center(), 8.5, ring);
                let name = format!("#{:02X}{:02X}{:02X}", c[0], c[1], c[2]);
                resp.widget_info(|| {
                    egui::WidgetInfo::selected(egui::Role::RadioButton, true, is_current, &name)
                });
                if resp.on_hover_text(&name).clicked() {
                    if let Some(a) = tab
                        .selected_annotation
                        .and_then(|i| tab.annotations.get_mut(i))
                        .filter(|a| a.supports_color())
                    {
                        a.color = Some(c);
                        tab.changes_saved = false;
                    }
                    tab.annotation_color = Some(c);
                }
            }
        });
    });
}

fn search_toggle(ui: &mut egui::Ui, palette: &AppPalette, label: &str, value: &mut bool, tip: &str) {
    let on = *value;
    let btn = egui::Button::new(rich_semibold(
        label,
        12.0,
        if on { palette.accent } else { palette.text_muted },
    ))
    .fill(if on { palette.accent_soft } else { palette.surface })
    .stroke(Stroke::new(
        1.0_f32,
        if on { palette.accent } else { palette.border },
    ))
    .corner_radius(CornerRadius::same(5));
    if ui.add(btn).on_hover_text(tip).clicked() {
        *value = !on;
    }
}
