use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, CornerRadius, Layout, Margin, Rect, Sense, Stroke,
    StrokeKind,
};
use azahar_i18n::TextKey;

use crate::app::AzaharPdfApp;
use crate::document_tab::{format_bytes, CacheKey, DocTab, PendingAnnotationKind, SigSummaryKind};
use crate::icons::{icon_button, paint_icon, rail_button, Icon};
use crate::outline::OutlineItem;
use crate::theme::{font_regular, font_semibold, rich_regular, rich_semibold, AppPalette, ReadingMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarTab {
    Thumbnails,
    Bookmarks,
    Signatures,
    Properties,
    Search,
    Comments,
    Attachments,
    Layers,
}

/// Deferred sidebar actions that need the whole app.
enum SidebarAction {
    DeleteExisting(usize, azahar_engine::ObjRef),
    RebuildView,
    OpenAttachment(usize),
    SaveAttachment(usize),
}

pub fn render_left_rail_and_sidebar(
    app: &mut AzaharPdfApp,
    root_ui: &mut egui::Ui,
    palette: &AppPalette,
) {
    if app.slideshow || app.active_tab.is_none() {
        return;
    }

    let sig_dot = app.active_tab.and_then(|i| app.tabs.get(i)).and_then(|tab| {
        match tab.sig_summary() {
            SigSummaryKind::None => None,
            SigSummaryKind::Valid(_) => Some(palette.status_ok),
            SigSummaryKind::Modified(_) | SigSummaryKind::Untrusted(_) => Some(palette.status_warn),
            SigSummaryKind::Checking(_) => Some(palette.text_muted),
            SigSummaryKind::Invalid => Some(palette.status_err),
        }
    });

    let (has_attachments, has_layers) = app
        .active_tab
        .and_then(|i| app.tabs.get_mut(i))
        .map(|tab| (!tab.attachments().is_empty(), !tab.layers.is_empty()))
        .unwrap_or((false, false));
    if (app.sidebar_tab == SidebarTab::Attachments && !has_attachments)
        || (app.sidebar_tab == SidebarTab::Layers && !has_layers)
    {
        app.sidebar_tab = SidebarTab::Thumbnails;
    }

    // Far-left navigation icon rail (44px wide)
    egui::Panel::left("nav_rail")
        .resizable(false)
        .exact_size(44.0)
        .frame(
            egui::Frame::default()
                .fill(palette.surface_subtle)
                .inner_margin(Margin::symmetric(3, 8))
                .stroke(Stroke::new(1.0_f32, palette.border)),
        )
        .show(root_ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                let mut entries = vec![
                    (SidebarTab::Thumbnails, Icon::Thumbnails, TextKey::TabThumbnails, None),
                    (SidebarTab::Bookmarks, Icon::Bookmarks, TextKey::TabBookmarks, None),
                    (SidebarTab::Comments, Icon::Comments, TextKey::TabComments, None),
                ];
                if has_attachments {
                    entries.push((
                        SidebarTab::Attachments,
                        Icon::Paperclip,
                        TextKey::TabAttachments,
                        Some(palette.accent),
                    ));
                }
                if has_layers {
                    entries.push((SidebarTab::Layers, Icon::Layers, TextKey::TabLayers, None));
                }
                entries.extend([
                    (SidebarTab::Signatures, Icon::Signatures, TextKey::TabSignatures, sig_dot),
                    (SidebarTab::Properties, Icon::Info, TextKey::TabProperties, None),
                    (SidebarTab::Search, Icon::Search, TextKey::TabSearchResults, None),
                ]);
                for (st, icon, tip_key, dot) in entries {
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
    let mut trust_actions = crate::sig_trust_ui::SigTrustActions::default();
    let mut open_search = false;
    let mut action: Option<SidebarAction> = None;
    let mut render_requests: Vec<(u64, std::sync::Arc<azahar_engine::Document>, CacheKey, u32)> =
        Vec::new();

    egui::Panel::left("sidebar_drawer")
        .default_size(248.0)
        .min_size(190.0)
        .max_size(380.0)
        .frame(
            egui::Frame::default()
                .fill(palette.surface)
                .inner_margin(Margin::same(0))
                .stroke(Stroke::new(1.0_f32, palette.border)),
        )
        .show(root_ui, |ui| {
            let header_key = match app.sidebar_tab {
                SidebarTab::Thumbnails => TextKey::TabThumbnails,
                SidebarTab::Bookmarks => TextKey::TabBookmarks,
                SidebarTab::Signatures => TextKey::TabSignatures,
                SidebarTab::Properties => TextKey::TabProperties,
                SidebarTab::Search => TextKey::TabSearchResults,
                SidebarTab::Comments => TextKey::TabComments,
                SidebarTab::Attachments => TextKey::TabAttachments,
                SidebarTab::Layers => TextKey::TabLayers,
            };
            egui::Frame::default()
                .fill(palette.surface_subtle)
                .inner_margin(Margin::symmetric(12, 8))
                .stroke(Stroke::new(1.0_f32, palette.border))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(rich_semibold(
                            app.tr.t(header_key),
                            13.0,
                            palette.text,
                        ));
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
                    let pending = app.trust_checker.is_pending(tab.id);
                    if render_signatures(tab, ui, palette, &app.tr, pending, &mut trust_actions) {
                        open_sign = true;
                    }
                }
                SidebarTab::Properties => {
                    render_properties(tab, ui, palette, &app.tr);
                }
                SidebarTab::Search => {
                    if render_search_results(tab, ui, palette, &app.tr) {
                        open_search = true;
                    }
                }
                SidebarTab::Comments => {
                    action = render_comments(tab, ui, palette, &app.tr);
                }
                SidebarTab::Attachments => {
                    action = render_attachments(tab, ui, palette, &app.tr);
                }
                SidebarTab::Layers => {
                    action = render_layers(tab, ui, palette, &app.tr);
                }
            }
        });

    for (tab_id, doc, key, max_side) in render_requests {
        app.dispatch_render(tab_id, doc, key, max_side);
    }
    if close_drawer {
        app.show_sidebar = false;
    }
    if let (Some(action), Some(idx)) = (action, app.active_tab) {
        match action {
            SidebarAction::DeleteExisting(page, obj) => {
                app.delete_existing_annotation(idx, page, obj)
            }
            SidebarAction::RebuildView => app.rebuild_tab_view(idx),
            SidebarAction::OpenAttachment(i) => app.request_open_attachment(idx, i),
            SidebarAction::SaveAttachment(i) => app.save_attachment(idx, i),
        }
    }
    if open_search {
        if let Some(tab) = app.active_tab.and_then(|i| app.tabs.get_mut(i)) {
            tab.search_open = true;
            tab.search_focus_req = true;
        }
    }
    if let Some(der) = trust_actions.trust_cert.take() {
        crate::trust_dialog::trust_certificate(app, &der);
    }
    if trust_actions.recheck {
        if let Some(id) = app.active_tab.and_then(|i| app.tabs.get(i)).map(|t| t.id) {
            app.trust_checker.recheck(id);
        }
    }
    if trust_actions.manage {
        app.trust_dialog.show();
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
    requests: &mut Vec<(u64, std::sync::Arc<azahar_engine::Document>, CacheKey, u32)>,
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
                let num_str = tab.page_label(p);
                let pill_w = (num_str.chars().count() as f32 * 7.5 + 16.0).clamp(30.0, slot.width());
                let pill_rect = Rect::from_center_size(
                    pos2(slot.center().x, slot.bottom() - 14.0),
                    vec2(pill_w, 18.0),
                );
                if selected {
                    ui.painter()
                        .rect_filled(pill_rect, CornerRadius::same(9), palette.accent);
                }
                ui.painter().text(
                    pos2(pill_rect.center().x.round(), pill_rect.center().y.round()),
                    Align2::CENTER_CENTER,
                    num_str,
                    if selected { font_semibold(12.0) } else { font_regular(12.0) },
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
        tab.jump_to_page(p);
    }
}

/// List every search hit with its surrounding text. Returns true when the user asks to
/// open the search bar from the empty state.
fn render_search_results(
    tab: &mut crate::document_tab::DocTab,
    ui: &mut egui::Ui,
    palette: &AppPalette,
    tr: &azahar_i18n::Translator,
) -> bool {
    let searched = !tab.search_last_query.trim().is_empty();
    if !searched || tab.search_hits.is_empty() {
        let mut open = false;
        ui.vertical_centered(|ui| {
            ui.add_space(36.0);
            let (ir, _) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::hover());
            paint_icon(ui.painter(), ir, Icon::Search, palette.text_muted.linear_multiply(0.5));
            ui.add_space(8.0);
            let text = if searched {
                tr.t(TextKey::SearchNoMatches)
            } else {
                tr.t(TextKey::SearchResultsHint)
            };
            ui.add(egui::Label::new(rich_regular(text, 13.0, palette.text_muted)).wrap());
            if !tab.search_open {
                ui.add_space(8.0);
                if ui.button(tr.t(TextKey::SearchPlaceholder)).clicked() {
                    open = true;
                }
            }
        });
        return open;
    }

    const MAX_HITS: usize = 2000;
    let total = tab.search_hits.len();
    let summary = if total >= MAX_HITS {
        tr.t_fmt(TextKey::SearchResultsTruncated, &[("count", &total.to_string())])
    } else {
        tr.t_fmt(TextKey::SearchResultsCount, &[("count", &total.to_string())])
    };
    egui::Frame::default()
        .inner_margin(Margin::symmetric(12, 6))
        .show(ui, |ui| {
            ui.label(rich_regular(summary, 12.0, palette.text_muted));
        });

    let row_height = 48.0;
    let mut select: Option<usize> = None;
    egui::ScrollArea::vertical()
        .id_salt(("search_results_scroll", tab.id))
        .auto_shrink([false, false])
        .show_rows(ui, row_height, total, |ui, range| {
            for i in range {
                let hit = &tab.search_hits[i];
                let selected = i == tab.search_current;
                let (rect, resp) = ui.allocate_exact_size(
                    vec2(ui.available_width(), row_height),
                    Sense::click(),
                );
                let fill = if selected {
                    palette.accent_soft
                } else if resp.hovered() {
                    palette.surface_subtle
                } else {
                    Color32::TRANSPARENT
                };
                ui.painter().rect_filled(rect.shrink2(vec2(6.0, 2.0)), CornerRadius::same(5), fill);

                let inner = rect.shrink2(vec2(14.0, 6.0));
                let page_text = tr.t_fmt(
                    TextKey::SearchResultPage,
                    &[("page", &tab.page_label(hit.page_idx))],
                );
                ui.painter().text(
                    inner.left_top(),
                    Align2::LEFT_TOP,
                    page_text,
                    font_semibold(11.0),
                    if selected { palette.accent } else { palette.text_muted },
                );

                let mut job = egui::text::LayoutJob::default();
                job.wrap.max_width = inner.width();
                job.wrap.max_rows = 1;
                job.wrap.break_anywhere = true;
                let plain = egui::TextFormat {
                    font_id: font_regular(12.5),
                    color: palette.text,
                    ..Default::default()
                };
                let strong = egui::TextFormat {
                    font_id: font_semibold(12.5),
                    color: palette.text,
                    background: palette.status_warn.linear_multiply(0.35),
                    ..Default::default()
                };
                job.append(&hit.context_before, 0.0, plain.clone());
                job.append(&hit.context_match, 0.0, strong);
                job.append(&hit.context_after, 0.0, plain);
                let galley = ui.fonts_mut(|f| f.layout_job(job));
                ui.painter().galley(
                    pos2(inner.left(), inner.top() + 17.0),
                    galley,
                    palette.text,
                );

                if resp.clicked() {
                    select = Some(i);
                }
            }
        });

    if let Some(i) = select {
        tab.select_search_hit(i);
    }
    false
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
            ui.label(rich_regular(empty_text, 13.0, palette.text_muted));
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
        tab.jump_to_page(p);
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
        let label = if is_active {
            rich_semibold(&item.title, 13.0, palette.accent)
        } else {
            rich_regular(&item.title, 13.0, palette.text)
        };
        let resp = ui.selectable_label(is_active, label);
        if resp.clicked() {
            if let Some(p) = item.page_idx {
                *jump_to = Some(p);
            }
        }
    } else {
        let header_lbl = if is_active {
            rich_semibold(&item.title, 13.0, palette.accent)
        } else {
            rich_regular(&item.title, 13.0, palette.text)
        };
        egui::CollapsingHeader::new(header_lbl)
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
    tr: &azahar_i18n::Translator,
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
                                ui.label(rich_semibold(label, 12.0, palette.text_muted));
                                ui.add(
                                    egui::Label::new(rich_regular(val, 12.0, palette.text)).wrap(),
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
    tab: &mut crate::document_tab::DocTab,
    ui: &mut egui::Ui,
    palette: &AppPalette,
    tr: &azahar_i18n::Translator,
    trust_pending: bool,
    actions: &mut crate::sig_trust_ui::SigTrustActions,
) -> bool {
    let mut sign_clicked = false;
    let mut jump_to_page: Option<usize> = None;
    egui::Frame::default()
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            let sign_btn = egui::Button::new(rich_semibold(
                tr.t(TextKey::ToolbarSign),
                13.0,
                Color32::WHITE,
            ))
            .fill(palette.accent)
            .stroke(Stroke::NONE)
            .corner_radius(CornerRadius::same(6))
            .min_size(vec2(ui.available_width(), 32.0));
            if ui.add(sign_btn).clicked() {
                sign_clicked = true;
            }
            ui.add_space(4.0);
            if ui
                .add(
                    egui::Button::new(rich_regular(tr.t(TextKey::SigManageTrustBtn), 12.0, palette.text))
                        .min_size(vec2(ui.available_width(), 26.0)),
                )
                .clicked()
            {
                actions.manage = true;
            }
            ui.add_space(10.0);

            let Some(ref report) = tab.verify_report else {
                ui.label(rich_regular(tr.t(TextKey::SigNone), 13.0, palette.text_muted));
                return;
            };
            if report.signatures.is_empty() {
                ui.label(rich_regular(tr.t(TextKey::SigNone), 13.0, palette.text_muted));
                return;
            }

            let count_str = report.signatures.len().to_string();
            let (banner_col, banner_icon, banner_txt) = match tab.sig_summary() {
                SigSummaryKind::Invalid => (
                    palette.status_err,
                    Icon::ShieldErr,
                    tr.t(TextKey::SigSummaryInvalid).to_string(),
                ),
                SigSummaryKind::Modified(_) => (
                    palette.status_warn,
                    Icon::ShieldWarn,
                    tr.t_fmt(TextKey::SigSummaryModified, &[("count", &count_str)]),
                ),
                SigSummaryKind::Untrusted(_) => (
                    palette.status_warn,
                    Icon::ShieldWarn,
                    tr.t(TextKey::SigSummaryUntrusted).to_string(),
                ),
                SigSummaryKind::Checking(n) => (
                    palette.text_muted,
                    Icon::ShieldOk,
                    tr.t_fmt(TextKey::SigBannerChecking, &[("count", &n.to_string())]),
                ),
                _ => (
                    palette.status_ok,
                    Icon::ShieldOk,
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
                    ui.horizontal(|ui| {
                        let (ir, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                        paint_icon(ui.painter(), ir, banner_icon, banner_col);
                        ui.add(
                            egui::Label::new(rich_semibold(banner_txt, 12.0, banner_col)).wrap(),
                        );
                    });
                });
            ui.add_space(8.0);

            let none = tr.t(TextKey::PropNone);
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for sig in &report.signatures {
                        let (badge_color, badge_icon, status_label) =
                            crate::sig_trust_ui::sig_visual(sig, trust_pending, palette, tr);
                        egui::Frame::default()
                            .fill(palette.surface_subtle)
                            .stroke(Stroke::new(1.0_f32, badge_color.linear_multiply(0.45)))
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(Margin::symmetric(10, 8))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    let (ir, _) =
                                        ui.allocate_exact_size(vec2(15.0, 15.0), Sense::hover());
                                    paint_icon(ui.painter(), ir, badge_icon, badge_color);
                                    ui.add(
                                        egui::Label::new(rich_semibold(
                                            format!(
                                                "{} — {}",
                                                sig.field_name,
                                                sig.signer_name.as_deref().unwrap_or(none)
                                            ),
                                            12.5,
                                            badge_color,
                                        ))
                                        .wrap(),
                                    );
                                });
                                ui.label(rich_regular(status_label, 12.0, badge_color));
                                ui.add_space(4.0);
                                ui.add(
                                    egui::Label::new(rich_regular(
                                        format!(
                                            "{}: {}",
                                            tr.t(TextKey::SigIssuer),
                                            sig.issuer_name.as_deref().unwrap_or(none)
                                        ),
                                        11.5,
                                        palette.text_muted,
                                    ))
                                    .wrap(),
                                );
                                ui.label(rich_regular(
                                    format!(
                                        "{}: {}",
                                        tr.t(TextKey::SigDate),
                                        sig.date.as_deref().unwrap_or(none)
                                    ),
                                    11.5,
                                    palette.text_muted,
                                ));
                                if let Some(ref serial) = sig.serial_hex {
                                    ui.add(
                                        egui::Label::new(rich_regular(
                                            format!("{}: {serial}", tr.t(TextKey::SigCertSerial)),
                                            11.5,
                                            palette.text_muted,
                                        ))
                                        .wrap(),
                                    );
                                }
                                if let (Some(ref nb), Some(ref na)) =
                                    (&sig.not_before, &sig.not_after)
                                {
                                    ui.add(
                                        egui::Label::new(rich_regular(
                                            format!(
                                                "{}: {nb} → {na}",
                                                tr.t(TextKey::SigCertValidity)
                                            ),
                                            11.5,
                                            palette.text_muted,
                                        ))
                                        .wrap(),
                                    );
                                }
                                if let Some(ref r) = sig.reason {
                                    ui.add(
                                        egui::Label::new(rich_regular(
                                            format!("{}: {r}", tr.t(TextKey::SigReason)),
                                            11.5,
                                            palette.text_muted,
                                        ))
                                        .wrap(),
                                    );
                                }
                                if let Some(ref loc) = sig.location {
                                    ui.add(
                                        egui::Label::new(rich_regular(
                                            format!("{}: {loc}", tr.t(TextKey::SigLocation)),
                                            11.5,
                                            palette.text_muted,
                                        ))
                                        .wrap(),
                                    );
                                }
                                if let Some(ref sf) = sig.subfilter {
                                    ui.label(rich_regular(
                                        format!("{}: {sf}", tr.t(TextKey::SigSubfilter)),
                                        11.5,
                                        palette.text_muted,
                                    ));
                                }
                                let cover = if sig.covers_whole_document {
                                    tr.t(TextKey::SigCoversAll)
                                } else {
                                    tr.t(TextKey::SigPartialCover)
                                };
                                ui.label(rich_regular(
                                    format!("{}: {cover}", tr.t(TextKey::SigByterange)),
                                    11.5,
                                    palette.text_muted,
                                ));
                                crate::sig_trust_ui::render_trust_details(
                                    ui,
                                    sig,
                                    trust_pending,
                                    palette,
                                    tr,
                                    actions,
                                );
                                if let Some(p_idx) = sig.page_idx {
                                    ui.add_space(4.0);
                                    let p_str = (p_idx + 1).to_string();
                                    let btn = egui::Button::new(rich_semibold(
                                        tr.t_fmt(TextKey::SigGoToPage, &[("page", &p_str)]),
                                        11.5,
                                        palette.accent,
                                    ))
                                    .fill(palette.accent_soft)
                                    .stroke(Stroke::new(1.0_f32, palette.accent.linear_multiply(0.5)))
                                    .corner_radius(CornerRadius::same(5));
                                    if ui.add(btn).clicked() {
                                        jump_to_page = Some(p_idx);
                                    }
                                }
                            });
                        ui.add_space(6.0);
                    }
                });
        });
    if let Some(p) = jump_to_page {
        tab.jump_to_page(p);
    }
    sign_clicked
}

fn sidebar_empty_state(ui: &mut egui::Ui, palette: &AppPalette, icon: Icon, text: &str) {
    ui.vertical_centered(|ui| {
        ui.add_space(36.0);
        let (ir, _) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::hover());
        paint_icon(ui.painter(), ir, icon, palette.text_muted.linear_multiply(0.5));
        ui.add_space(8.0);
        ui.add(egui::Label::new(rich_regular(text, 13.0, palette.text_muted)).wrap());
    });
}

fn pending_kind_key(kind: &PendingAnnotationKind) -> TextKey {
    match kind {
        PendingAnnotationKind::Highlight { .. } => TextKey::AnnotationHighlight,
        PendingAnnotationKind::Underline { .. } => TextKey::AnnotationUnderline,
        PendingAnnotationKind::StrikeOut { .. } => TextKey::AnnotationStrikeOut,
        PendingAnnotationKind::Ink { .. } => TextKey::AnnotationFreehand,
        PendingAnnotationKind::TextNote { .. } => TextKey::AnnotationTextNote,
        PendingAnnotationKind::Square { .. } => TextKey::AnnotationRect,
        PendingAnnotationKind::Arrow { .. } => TextKey::AnnotationArrow,
        PendingAnnotationKind::FreeText { .. } => TextKey::AnnotationTextBox,
        PendingAnnotationKind::Stamp { .. } => TextKey::AnnotationStamp,
    }
}

fn existing_kind_label(tr: &azahar_i18n::Translator, subtype: &str) -> String {
    let key = match subtype {
        "Highlight" => TextKey::AnnotationHighlight,
        "Underline" => TextKey::AnnotationUnderline,
        "StrikeOut" => TextKey::AnnotationStrikeOut,
        "Ink" => TextKey::AnnotationFreehand,
        "Text" => TextKey::AnnotationTextNote,
        "Square" => TextKey::AnnotationRect,
        "Line" => TextKey::AnnotationArrow,
        "FreeText" => TextKey::AnnotationTextBox,
        "Stamp" => TextKey::AnnotationStamp,
        other => return other.to_string(),
    };
    tr.t(key).to_string()
}

/// Format a PDF date (`D:YYYYMMDDHHmmSS...`) as `DD/MM/YYYY HH:mm`.
fn format_pdf_date(raw: &str) -> String {
    let d = raw.trim().trim_start_matches("D:");
    let digits: String = d.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.len() >= 8 {
        let mut out = format!("{}/{}/{}", &digits[6..8], &digits[4..6], &digits[0..4]);
        if digits.len() >= 12 {
            out.push_str(&format!(" {}:{}", &digits[8..10], &digits[10..12]));
        }
        out
    } else {
        raw.to_string()
    }
}

/// Jump to a page and centre an (unrotated) normalized rectangle on screen.
fn jump_to_rect(tab: &mut DocTab, page: usize, rect: Option<[f32; 4]>) {
    tab.go_to_page(page);
    if let Some(r) = rect {
        let d = azahar_engine::rotate_norm_rect(r, tab.extra_rot);
        tab.pending_scroll_to_point = Some((page, [(d[0] + d[2]) * 0.5, (d[1] + d[3]) * 0.5]));
    }
}

struct CommentRow {
    pending_index: Option<usize>,
    existing: Option<(usize, Option<azahar_engine::ObjRef>)>,
    page: usize,
    rect: Option<[f32; 4]>,
    kind: String,
    author: Option<String>,
    date: Option<String>,
    text: Option<String>,
    color: Color32,
}

fn render_comments(
    tab: &mut DocTab,
    ui: &mut egui::Ui,
    palette: &AppPalette,
    tr: &azahar_i18n::Translator,
) -> Option<SidebarAction> {
    let existing = tab.existing_annotations();
    let mut rows: Vec<CommentRow> = Vec::new();
    for (i, a) in tab.annotations.iter().enumerate() {
        let c = a.effective_color();
        rows.push(CommentRow {
            pending_index: Some(i),
            existing: None,
            page: a.page_idx,
            rect: a.bounds(),
            kind: tr.t(pending_kind_key(&a.kind)).to_string(),
            author: None,
            date: None,
            text: a.summary_text().map(str::to_string),
            color: Color32::from_rgb(c[0], c[1], c[2]),
        });
    }
    for a in existing.iter() {
        rows.push(CommentRow {
            pending_index: None,
            existing: Some((a.page_index, a.obj_ref)),
            page: a.page_index,
            rect: a.rect,
            kind: existing_kind_label(tr, &a.subtype),
            author: a.author.clone(),
            date: a.modified.as_deref().map(format_pdf_date),
            text: a.contents.clone(),
            color: palette.text_muted,
        });
    }
    rows.sort_by_key(|r| (r.page, r.pending_index.is_some()));

    if rows.is_empty() {
        sidebar_empty_state(ui, palette, Icon::Comments, tr.t(TextKey::CommentsEmpty));
        return None;
    }

    let filter_id = egui::Id::unique(("comments_filter", tab.id));
    let mut filter: String = ui.data(|d| d.get_temp(filter_id)).unwrap_or_default();
    egui::Frame::default()
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            let resp = ui.add(
                egui::TextEdit::singleline(&mut filter)
                    .hint_text(tr.t(TextKey::CommentsFilter))
                    .desired_width(f32::INFINITY),
            );
            if resp.changed() {
                ui.data_mut(|d| d.insert_temp(filter_id, filter.clone()));
            }
        });
    let needle = filter.trim().to_lowercase();
    if !needle.is_empty() {
        rows.retain(|r| {
            [Some(&r.kind), r.author.as_ref(), r.text.as_ref()]
                .into_iter()
                .flatten()
                .any(|s| s.to_lowercase().contains(&needle))
        });
    }

    let mut action = None;
    let mut select: Option<(usize, Option<[f32; 4]>, Option<usize>)> = None;
    let mut delete_pending: Option<usize> = None;
    let unsaved = tr.t(TextKey::CommentsUnsaved);
    let delete_tip = tr.t(TextKey::AnnotationDelete);
    egui::ScrollArea::vertical()
        .id_salt(("comments_scroll", tab.id))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for (row_i, r) in rows.iter().enumerate() {
                let selected =
                    r.pending_index.is_some() && r.pending_index == tab.selected_annotation;
                let frame = egui::Frame::default()
                    .inner_margin(Margin::symmetric(12, 6))
                    .outer_margin(Margin::symmetric(6, 2))
                    .corner_radius(CornerRadius::same(5))
                    .fill(if selected { palette.accent_soft } else { Color32::TRANSPARENT });
                let inner = frame.show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let (dot, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                        ui.painter().circle_filled(dot.center(), 4.0, r.color);
                        ui.label(rich_semibold(&r.kind, 12.0, palette.text));
                        ui.label(rich_regular(
                            tr.t_fmt(TextKey::SearchResultPage, &[("page", &tab.page_label(r.page))]),
                            11.0,
                            palette.text_muted,
                        ));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let can_delete = r.pending_index.is_some()
                                || r.existing.is_some_and(|(_, o)| o.is_some());
                            if can_delete
                                && icon_button(ui, palette, Icon::Eraser, 18.0, false, true, delete_tip)
                                    .clicked()
                            {
                                if let Some(i) = r.pending_index {
                                    delete_pending = Some(i);
                                } else if let Some((page, Some(obj))) = r.existing {
                                    action = Some(SidebarAction::DeleteExisting(page, obj));
                                }
                            }
                            if r.pending_index.is_some() {
                                ui.label(rich_regular(unsaved, 10.5, palette.status_warn));
                            }
                        });
                    });
                    let meta: Vec<&str> = [r.author.as_deref(), r.date.as_deref()]
                        .into_iter()
                        .flatten()
                        .collect();
                    if !meta.is_empty() {
                        ui.label(rich_regular(meta.join(" · "), 11.0, palette.text_muted));
                    }
                    if let Some(text) = r.text.as_deref().filter(|t| !t.trim().is_empty()) {
                        ui.add(egui::Label::new(rich_regular(text, 12.0, palette.text)).wrap());
                    }
                });
                let resp = ui.interact(
                    inner.response.rect,
                    egui::Id::unique(("comment_row", tab.id, row_i)),
                    Sense::click(),
                );
                if resp.hovered() && !selected {
                    ui.painter().rect_stroke(
                        inner.response.rect,
                        CornerRadius::same(5),
                        Stroke::new(1.0_f32, palette.border),
                        StrokeKind::Inside,
                    );
                }
                if resp.clicked() {
                    select = Some((r.page, r.rect, r.pending_index));
                }
            }
        });

    if let Some(i) = delete_pending {
        tab.remove_pending_annotation(i);
    } else if let Some((page, rect, pending)) = select {
        tab.selected_annotation = pending;
        jump_to_rect(tab, page, rect);
    }
    action
}

fn render_attachments(
    tab: &mut DocTab,
    ui: &mut egui::Ui,
    palette: &AppPalette,
    tr: &azahar_i18n::Translator,
) -> Option<SidebarAction> {
    let list = tab.attachments();
    if list.is_empty() {
        sidebar_empty_state(ui, palette, Icon::Paperclip, tr.t(TextKey::AttachmentsEmpty));
        return None;
    }
    let mut action = None;
    egui::ScrollArea::vertical()
        .id_salt(("attachments_scroll", tab.id))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for (i, att) in list.iter().enumerate() {
                egui::Frame::default()
                    .inner_margin(Margin::symmetric(12, 6))
                    .outer_margin(Margin::symmetric(6, 2))
                    .corner_radius(CornerRadius::same(5))
                    .stroke(Stroke::new(1.0_f32, palette.border))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            let (ir, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
                            paint_icon(ui.painter(), ir, Icon::Paperclip, palette.text_muted);
                            ui.add(
                                egui::Label::new(rich_semibold(&att.name, 12.0, palette.text))
                                    .truncate(),
                            );
                        });
                        let mut meta = Vec::new();
                        if let Some(size) = att.size {
                            meta.push(format_bytes(size));
                        }
                        if let Some(p) = att.page_index {
                            meta.push(tr.t_fmt(
                                TextKey::SearchResultPage,
                                &[("page", &tab.page_label(p))],
                            ));
                        }
                        if !meta.is_empty() {
                            ui.label(rich_regular(meta.join(" · "), 11.0, palette.text_muted));
                        }
                        if let Some(desc) = att.description.as_deref().filter(|d| !d.is_empty()) {
                            ui.add(egui::Label::new(rich_regular(desc, 11.5, palette.text)).wrap());
                        }
                        ui.horizontal(|ui| {
                            if ui.small_button(tr.t(TextKey::ConfirmOpen)).clicked() {
                                action = Some(SidebarAction::OpenAttachment(i));
                            }
                            if ui.small_button(tr.t(TextKey::AttachmentSaveAs)).clicked() {
                                action = Some(SidebarAction::SaveAttachment(i));
                            }
                        });
                    });
            }
        });
    action
}

fn render_layers(
    tab: &mut DocTab,
    ui: &mut egui::Ui,
    palette: &AppPalette,
    tr: &azahar_i18n::Translator,
) -> Option<SidebarAction> {
    if tab.layers.is_empty() {
        sidebar_empty_state(ui, palette, Icon::Layers, tr.t(TextKey::LayersEmpty));
        return None;
    }
    let mut changed = false;
    egui::Frame::default()
        .inner_margin(Margin::symmetric(12, 6))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(rich_regular(tr.t(TextKey::LayersHint), 11.5, palette.text_muted))
                    .wrap(),
            );
        });
    egui::ScrollArea::vertical()
        .id_salt(("layers_scroll", tab.id))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            egui::Frame::default()
                .inner_margin(Margin::symmetric(12, 0))
                .show(ui, |ui| {
                    for layer in tab.layers.iter_mut() {
                        ui.horizontal(|ui| {
                            let icon = if layer.visible { Icon::Eye } else { Icon::EyeOff };
                            let col = if layer.visible { palette.text } else { palette.text_muted };
                            let (ir, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
                            paint_icon(ui.painter(), ir, icon, col);
                            if ui
                                .checkbox(&mut layer.visible, rich_regular(&layer.layer.name, 12.5, col))
                                .changed()
                            {
                                changed = true;
                            }
                        });
                    }
                });
        });
    changed.then_some(SidebarAction::RebuildView)
}
