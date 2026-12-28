use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, CornerRadius, FontId, Layout, Margin, Rect,
    RichText, Sense, Stroke, StrokeKind,
};
use velopdf_i18n::TextKey;
use velopdf_sign::SignatureStatus;

use crate::app::AzaharPdfApp;
use crate::document_tab::{format_bytes, CacheKey, SigSummaryKind};
use crate::icons::{icon_button, paint_icon, rail_button, Icon};
use crate::outline::OutlineItem;
use crate::theme::{AppPalette, ReadingMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarTab {
    Thumbnails,
    Bookmarks,
    Signatures,
    Properties,
}

pub fn render_left_rail_and_sidebar(
    app: &mut AzaharPdfApp,
    ctx: &egui::Context,
    palette: &AppPalette,
) {
    if app.slideshow || app.active_tab.is_none() {
        return;
    }

    let sig_dot = app.active_tab.and_then(|i| app.tabs.get(i)).and_then(|tab| {
        match tab.sig_summary() {
            SigSummaryKind::None => None,
            SigSummaryKind::Valid(_) => Some(palette.status_ok),
            SigSummaryKind::Modified(_) => Some(palette.status_warn),
            SigSummaryKind::Invalid => Some(palette.status_err),
        }
    });

    // Far-left navigation icon rail (44px wide)
    egui::SidePanel::left("nav_rail")
        .resizable(false)
        .exact_width(44.0)
        .frame(
            egui::Frame::default()
                .fill(palette.surface_subtle)
                .inner_margin(Margin::symmetric(3, 8))
                .stroke(Stroke::new(1.0_f32, palette.border)),
        )
        .show(ctx, |ui| {
            ui.vertical_centered(|ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                for (st, icon, tip_key, dot) in [
                    (SidebarTab::Thumbnails, Icon::Thumbnails, TextKey::TabThumbnails, None),
                    (SidebarTab::Bookmarks, Icon::Bookmarks, TextKey::TabBookmarks, None),
                    (SidebarTab::Signatures, Icon::Signatures, TextKey::TabSignatures, sig_dot),
                    (SidebarTab::Properties, Icon::Info, TextKey::TabProperties, None),
                ] {
                    let active = app.show_sidebar && app.sidebar_tab == st;
                    if rail_button(ui, palette, icon, app.tr.t(tip_key), active, dot).clicked() {
                        if active {
                            app.show_sidebar = false;
                        } else {
                            app.sidebar_tab = st;
                            app.show_sidebar = true;
                        }
                    }
                }
            });
        });

    if !app.show_sidebar {
        return;
    }

    let mut close_drawer = false;
    let mut open_sign = false;
    let mut render_requests: Vec<(u64, std::sync::Arc<velopdf_engine::Document>, CacheKey, u32)> =
        Vec::new();

    egui::SidePanel::left("sidebar_drawer")
        .default_width(248.0)
        .min_width(190.0)
        .max_width(380.0)
        .frame(
            egui::Frame::default()
                .fill(palette.surface)
                .inner_margin(Margin::same(0))
                .stroke(Stroke::new(1.0_f32, palette.border)),
        )
        .show(ctx, |ui| {
            let header_key = match app.sidebar_tab {
                SidebarTab::Thumbnails => TextKey::TabThumbnails,
                SidebarTab::Bookmarks => TextKey::TabBookmarks,
                SidebarTab::Signatures => TextKey::TabSignatures,
                SidebarTab::Properties => TextKey::TabProperties,
            };
            egui::Frame::default()
                .fill(palette.surface_subtle)
                .inner_margin(Margin::symmetric(12, 8))
                .stroke(Stroke::new(1.0_f32, palette.border))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(app.tr.t(header_key))
                                .size(12.5)
                                .strong()
                                .color(palette.text),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if icon_button(
                                ui,
                                palette,
                                Icon::Close,
                                20.0,
                                false,
                                true,
                                "",
                            )
                            .clicked()
                            {
                                close_drawer = true;
                            }
                        });
                    });
                });

            let Some(idx) = app.active_tab else { return };
            let Some(tab) = app.tabs.get_mut(idx) else { return };

            match app.sidebar_tab {
                SidebarTab::Thumbnails => {
                    render_thumbnails(tab, ui, palette, &mut render_requests);
                }
                SidebarTab::Bookmarks => {
                    render_bookmarks(tab, ui, palette, app.tr.t(TextKey::BookmarksEmpty));
                }
                SidebarTab::Signatures => {
                    if render_signatures(tab, ui, palette, &app.tr) {
                        open_sign = true;
                    }
                }
                SidebarTab::Properties => {
                    render_properties(tab, ui, palette, &app.tr);
                }
            }
        });

    for (tab_id, doc, key, max_side) in render_requests {
        app.dispatch_render(tab_id, doc, key, max_side);
    }
    if close_drawer {
        app.show_sidebar = false;
    }
    if open_sign {
        if let Some(p) = app.active_tab.and_then(|i| app.tabs.get(i).map(|t| t.current_page)) {
            app.sign_dialog.open_for_page(p);
        }
    }
}

fn render_thumbnails(
    tab: &mut crate::document_tab::DocTab,
    ui: &mut egui::Ui,
    palette: &AppPalette,
    requests: &mut Vec<(u64, std::sync::Arc<velopdf_engine::Document>, CacheKey, u32)>,
) {
    let row_height = 176.0;
    let count = tab.page_count;
    let mut jump_to: Option<usize> = None;

    egui::ScrollArea::vertical()
        .id_salt(("thumb_scroll", tab.id))
        .auto_shrink([false, false])
        .show_rows(ui, row_height, count, |ui, range| {
            let start = range.start.saturating_sub(2);
            let end = (range.end + 2).min(count);
            for p in start..end {
                let key = CacheKey {
                    page_idx: p,
                    zoom_pct: 100,
                    extra_rot: tab.extra_rot,
                    reading_mode: ReadingMode::Day,
                    is_thumb: true,
                };
                if !tab.textures.contains_key(&key) && !tab.pending_keys.contains_key(&key) {
                    tab.pending_keys.insert(key, ());
                    requests.push((tab.id, std::sync::Arc::clone(&tab.doc), key, 180));
                }
            }

            for p in range {
                let key = CacheKey {
                    page_idx: p,
                    zoom_pct: 100,
                    extra_rot: tab.extra_rot,
                    reading_mode: ReadingMode::Day,
                    is_thumb: true,
                };
                let selected = p == tab.current_page;
                let (wpt, hpt) = tab.page_size_pt(p);
                let max_box = 132.0_f32;
                let scale = max_box / wpt.max(hpt).max(1.0) as f32;
                let disp = vec2((wpt as f32 * scale).max(24.0), (hpt as f32 * scale).max(24.0));

                let (slot, resp) = ui.allocate_exact_size(
                    vec2(ui.available_width(), row_height - 4.0),
                    Sense::click(),
                );
                let card_rect = Rect::from_center_size(
                    pos2(slot.center().x, slot.top() + 10.0 + disp.y * 0.5 + (max_box - disp.y) * 0.5),
                    disp,
                );

                // Drop shadow + page card
                let sh = egui::Shadow {
                    offset: [0, 2],
                    blur: 6,
                    spread: 0,
                    color: Color32::from_black_alpha(if palette.dark { 90 } else { 28 }),
                };
                ui.painter().add(sh.as_shape(card_rect, CornerRadius::same(2)));
                ui.painter()
                    .rect_filled(card_rect, CornerRadius::same(2), Color32::WHITE);

                if let Some(tex) = tab.textures.get(&key) {
                    let tid = tex.id();
                    ui.painter().image(
                        tid,
                        card_rect,
                        Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );
                    tab.touch_texture(&key);
                }

                let border_stroke = if selected {
                    Stroke::new(2.2_f32, palette.accent)
                } else if resp.hovered() {
                    Stroke::new(1.5_f32, palette.border_strong)
                } else {
                    Stroke::new(1.0_f32, palette.border)
                };
                ui.painter().rect_stroke(
                    card_rect,
                    CornerRadius::same(2),
                    border_stroke,
                    StrokeKind::Outside,
                );

                // Page number pill
                let num_str = format!("{}", p + 1);
                let pill_rect = Rect::from_center_size(
                    pos2(slot.center().x, slot.bottom() - 14.0),
                    vec2(30.0, 18.0),
                );
                if selected {
                    ui.painter()
                        .rect_filled(pill_rect, CornerRadius::same(9), palette.accent);
                }
                ui.painter().text(
                    pill_rect.center(),
                    Align2::CENTER_CENTER,
                    num_str,
                    FontId::proportional(11.0),
                    if selected {
                        Color32::WHITE
                    } else {
                        palette.text_muted
                    },
                );

                if resp.clicked() {
                    jump_to = Some(p);
                }
            }
        });

    if let Some(p) = jump_to {
        tab.go_to_page(p);
    }
}

fn render_bookmarks(
    tab: &mut crate::document_tab::DocTab,
    ui: &mut egui::Ui,
    palette: &AppPalette,
    empty_text: &str,
) {
    if tab.outline.is_empty() {
        ui.vertical_centered(|ui| {
            ui.add_space(36.0);
            let (ir, _) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::hover());
            paint_icon(
                ui.painter(),
                ir,
                Icon::Bookmarks,
                palette.text_muted.linear_multiply(0.5),
            );
            ui.add_space(8.0);
            ui.label(RichText::new(empty_text).size(12.0).color(palette.text_muted));
        });
        return;
    }

    let mut jump_to: Option<usize> = None;
    let items = tab.outline.clone();
    egui::ScrollArea::vertical()
        .id_salt(("bookmarks_scroll", tab.id))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.add_space(6.0);
            egui::Frame::default()
                .inner_margin(Margin::symmetric(8, 2))
                .show(ui, |ui| {
                    for (idx, item) in items.iter().enumerate() {
                        draw_outline_node(item, idx, ui, palette, tab.current_page, &mut jump_to);
                    }
                });
            ui.add_space(12.0);
        });

    if let Some(p) = jump_to {
        tab.go_to_page(p);
    }
}

fn draw_outline_node(
    item: &OutlineItem,
    id_salt: usize,
    ui: &mut egui::Ui,
    palette: &AppPalette,
    current_page: usize,
    jump_to: &mut Option<usize>,
) {
    let is_active = item.page_idx == Some(current_page);
    if item.children.is_empty() {
        let label = RichText::new(&item.title).size(12.0).color(if is_active {
            palette.accent
        } else {
            palette.text
        });
        let resp = ui.selectable_label(is_active, label);
        if resp.clicked() {
            if let Some(p) = item.page_idx {
                *jump_to = Some(p);
            }
        }
    } else {
        egui::CollapsingHeader::new(
            RichText::new(&item.title)
                .size(12.0)
                .color(if is_active {
                    palette.accent
                } else {
                    palette.text
                }),
        )
        .id_salt(("outline", id_salt, &item.title))
        .default_open(true)
        .show(ui, |ui| {
            for (ci, child) in item.children.iter().enumerate() {
                draw_outline_node(child, ci, ui, palette, current_page, jump_to);
            }
        });
    }
}

fn render_properties(
    tab: &crate::document_tab::DocTab,
    ui: &mut egui::Ui,
    palette: &AppPalette,
    tr: &velopdf_i18n::Translator,
) {
    let none = tr.t(TextKey::PropNone);
    let path_str = tab
        .path
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| none.to_string());
    let file_size = format_bytes(tab.raw_bytes.len() as u64);
    let (wpt, hpt) = tab.page_size_pt(tab.current_page);
    let dim_str = format!("{wpt:.0} × {hpt:.0} pt");

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Frame::default()
                .inner_margin(Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    egui::Grid::new("doc_props_grid")
                        .num_columns(2)
                        .spacing([10.0, 8.0])
                        .show(ui, |ui| {
                            let row = |ui: &mut egui::Ui, label: &str, val: &str| {
                                ui.label(
                                    RichText::new(label)
                                        .size(11.5)
                                        .strong()
                                        .color(palette.text_muted),
                                );
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(val).size(11.5).color(palette.text),
                                    )
                                    .wrap(),
                                );
                                ui.end_row();
                            };
                            row(ui, tr.t(TextKey::PropFile), &tab.title);
                            row(ui, tr.t(TextKey::PropPath), &path_str);
                            row(ui, tr.t(TextKey::PropSize), &file_size);
                            row(ui, tr.t(TextKey::PropPages), &tab.page_count.to_string());
                            row(ui, tr.t(TextKey::PropPageDim), &dim_str);
                            row(
                                ui,
                                tr.t(TextKey::PropTitle),
                                tab.doc_info.title.as_deref().unwrap_or(none),
                            );
                            row(
                                ui,
                                tr.t(TextKey::PropAuthor),
                                tab.doc_info.author.as_deref().unwrap_or(none),
                            );
                            row(
                                ui,
                                tr.t(TextKey::PropSubject),
                                tab.doc_info.subject.as_deref().unwrap_or(none),
                            );
                            row(
                                ui,
                                tr.t(TextKey::PropCreator),
                                tab.doc_info.creator.as_deref().unwrap_or(none),
                            );
                            row(
                                ui,
                                tr.t(TextKey::PropProducer),
                                tab.doc_info.producer.as_deref().unwrap_or(none),
                            );
                        });
                });
        });
}

fn render_signatures(
    tab: &crate::document_tab::DocTab,
    ui: &mut egui::Ui,
    palette: &AppPalette,
    tr: &velopdf_i18n::Translator,
) -> bool {
    let mut sign_clicked = false;
    egui::Frame::default()
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            let sign_btn = egui::Button::new(
                RichText::new(tr.t(TextKey::ToolbarSign))
                    .size(12.0)
                    .strong()
                    .color(Color32::WHITE),
            )
            .fill(palette.accent)
            .stroke(Stroke::NONE)
            .corner_radius(CornerRadius::same(6))
            .min_size(vec2(ui.available_width(), 30.0));
            if ui.add(sign_btn).clicked() {
                sign_clicked = true;
            }
            ui.add_space(10.0);

            let Some(ref report) = tab.verify_report else {
                ui.label(
                    RichText::new(tr.t(TextKey::SigNone))
                        .size(12.0)
                        .color(palette.text_muted),
                );
                return;
            };
            if report.signatures.is_empty() {
                ui.label(
                    RichText::new(tr.t(TextKey::SigNone))
                        .size(12.0)
                        .color(palette.text_muted),
                );
                return;
            }

            let count_str = report.signatures.len().to_string();
            let (banner_col, banner_txt) = match tab.sig_summary() {
                SigSummaryKind::Invalid => (palette.status_err, tr.t(TextKey::SigSummaryInvalid).to_string()),
                SigSummaryKind::Modified(_) => (
                    palette.status_warn,
                    tr.t_fmt(TextKey::SigSummaryModified, &[("count", &count_str)]),
                ),
                _ => (
                    palette.status_ok,
                    tr.t_fmt(TextKey::SigSummaryValid, &[("count", &count_str)]),
                ),
            };

            egui::Frame::default()
                .fill(banner_col.linear_multiply(0.14))
                .stroke(Stroke::new(1.0_f32, banner_col.linear_multiply(0.6)))
                .corner_radius(CornerRadius::same(7))
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new(banner_txt)
                            .size(11.5)
                            .strong()
                            .color(banner_col),
                    );
                });
            ui.add_space(8.0);

            let none = tr.t(TextKey::PropNone);
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for sig in &report.signatures {
                        let (badge_color, status_label) = match &sig.status {
                            SignatureStatus::Valid => (palette.status_ok, tr.t(TextKey::SigStatusValid)),
                            SignatureStatus::ValidWithPostModifications => {
                                (palette.status_warn, tr.t(TextKey::SigStatusModified))
                            }
                            SignatureStatus::InvalidDigest => {
                                (palette.status_err, tr.t(TextKey::SigStatusInvalidDigest))
                            }
                            SignatureStatus::InvalidSignature => {
                                (palette.status_err, tr.t(TextKey::SigStatusInvalidSig))
                            }
                            SignatureStatus::Malformed(_) => {
                                (palette.status_err, tr.t(TextKey::SigStatusMalformed))
                            }
                        };
                        egui::Frame::default()
                            .fill(palette.surface_subtle)
                            .stroke(Stroke::new(1.0_f32, palette.border))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::symmetric(10, 8))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(
                                    RichText::new(format!(
                                        "{} — {}",
                                        sig.field_name,
                                        sig.signer_name.as_deref().unwrap_or(none)
                                    ))
                                    .size(12.0)
                                    .strong()
                                    .color(badge_color),
                                );
                                ui.label(
                                    RichText::new(status_label)
                                        .size(11.0)
                                        .color(badge_color),
                                );
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(format!(
                                        "{}: {}",
                                        tr.t(TextKey::SigIssuer),
                                        sig.issuer_name.as_deref().unwrap_or(none)
                                    ))
                                    .size(11.0)
                                    .color(palette.text_muted),
                                );
                                ui.label(
                                    RichText::new(format!(
                                        "{}: {}",
                                        tr.t(TextKey::SigDate),
                                        sig.date.as_deref().unwrap_or(none)
                                    ))
                                    .size(11.0)
                                    .color(palette.text_muted),
                                );
                                if let Some(ref r) = sig.reason {
                                    ui.label(
                                        RichText::new(format!("{}: {r}", tr.t(TextKey::SigReason)))
                                            .size(11.0)
                                            .color(palette.text_muted),
                                    );
                                }
                                if let Some(ref loc) = sig.location {
                                    ui.label(
                                        RichText::new(format!("{}: {loc}", tr.t(TextKey::SigLocation)))
                                            .size(11.0)
                                            .color(palette.text_muted),
                                    );
                                }
                                if let Some(ref sf) = sig.subfilter {
                                    ui.label(
                                        RichText::new(format!("{}: {sf}", tr.t(TextKey::SigSubfilter)))
                                            .size(11.0)
                                            .color(palette.text_muted),
                                    );
                                }
                                let cover = if sig.covers_whole_document {
                                    tr.t(TextKey::SigCoversAll)
                                } else {
                                    tr.t(TextKey::SigPartialCover)
                                };
                                ui.label(
                                    RichText::new(format!("{}: {cover}", tr.t(TextKey::SigByterange)))
                                        .size(11.0)
                                        .color(palette.text_muted),
                                );
                            });
                        ui.add_space(6.0);
                    }
                });
        });
    sign_clicked
}
