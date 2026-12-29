use std::sync::Arc;

use eframe::egui::{
    self, pos2, vec2, Align2, Color32, CornerRadius, CursorIcon, Margin, Rect, Sense, Stroke,
    StrokeKind,
};
use azahar_engine::{rotate_norm_rect, unrotate_norm_point, Document};
use azahar_i18n::TextKey;
use azahar_sign::SignatureStatus;

use crate::app::AzaharPdfApp;
use crate::document_tab::{CacheKey, DocTab, LayoutMode, TextSelection};
use crate::icons::{icon_button, paint_icon, Icon};
use crate::sidebar::SidebarTab;
use crate::theme::{font_semibold, rich_regular, rich_semibold, AppPalette};

const PAGE_GAP_Y: f32 = 16.0;
const PAGE_GAP_X: f32 = 12.0;
const CANVAS_PAD_Y: f32 = 20.0;

pub fn render_viewport(app: &mut AzaharPdfApp, root_ui: &mut egui::Ui, palette: &AppPalette) {
    let ctx = root_ui.ctx().clone();
    let slideshow = app.slideshow;
    let bg = if slideshow {
        Color32::from_rgb(13, 15, 18)
    } else {
        palette.canvas_bg
    };

    let mut requests: Vec<(u64, Arc<Document>, CacheKey, u32)> = Vec::new();
    let mut exit_slideshow = false;
    let mut open_signatures_sidebar = false;

    egui::CentralPanel::default()
        .frame(egui::Frame::default().fill(bg).inner_margin(Margin::ZERO))
        .show(root_ui, |ui| {
            let Some(idx) = app.active_tab else { return };
            let Some(tab) = app.tabs.get_mut(idx) else { return };

            if tab.page_count == 0 {
                return;
            }

            if slideshow {
                render_slideshow_page(tab, ui, palette, &app.tr, &mut requests, &mut exit_slideshow);
                return;
            }

            // Ctrl + Scroll Wheel smooth zoom
            let (ctrl_held, wheel_y) = ctx.input(|i| {
                (
                    i.modifiers.ctrl || i.modifiers.mac_cmd,
                    i.smooth_scroll_delta.y,
                )
            });
            if ctrl_held && wheel_y.abs() > 0.5 && ui.rect_contains_pointer(ui.max_rect()) {
                let step: i32 = if wheel_y > 0.0 { 10 } else { -10 };
                let new_zoom = (tab.zoom_pct as i32 + step).clamp(25, 400) as u32;
                tab.set_zoom(new_zoom);
            }

            let avail_rect = ui.available_rect_before_wrap();
            let viewport_w = avail_rect.width().max(100.0);
            let viewport_h = avail_rect.height().max(100.0);

            match tab.layout_mode {
                LayoutMode::SinglePage => {
                    render_single_or_two_page(
                        tab,
                        ui,
                        palette,
                        &app.tr,
                        false,
                        &mut requests,
                        &mut open_signatures_sidebar,
                    );
                }
                LayoutMode::TwoPage => {
                    render_single_or_two_page(
                        tab,
                        ui,
                        palette,
                        &app.tr,
                        true,
                        &mut requests,
                        &mut open_signatures_sidebar,
                    );
                }
                LayoutMode::Continuous | LayoutMode::TwoPageContinuous => {
                    render_continuous(
                        tab,
                        ui,
                        &ctx,
                        palette,
                        &app.tr,
                        tab.layout_mode.is_two_page(),
                        viewport_w,
                        viewport_h,
                        &mut requests,
                        &mut open_signatures_sidebar,
                    );
                }
            }
        });

    for (tab_id, doc, key, max_side) in requests {
        app.dispatch_render(tab_id, doc, key, max_side);
    }
    if exit_slideshow {
        app.set_slideshow(&ctx, false);
    }
    if open_signatures_sidebar {
        app.show_sidebar = true;
        app.sidebar_tab = SidebarTab::Signatures;
    }
}

fn ensure_page_requested(
    tab: &mut DocTab,
    page_idx: usize,
    zoom_pct: u32,
    requests: &mut Vec<(u64, Arc<Document>, CacheKey, u32)>,
) -> CacheKey {
    let key = CacheKey {
        page_idx,
        zoom_pct,
        extra_rot: tab.extra_rot,
        reading_mode: tab.reading_mode,
        is_thumb: false,
    };
    if !tab.textures.contains_key(&key) && !tab.pending_keys.contains_key(&key) {
        let (wpt, hpt) = tab.page_size_pt(page_idx);
        let max_side = ((wpt.max(hpt) * zoom_pct as f64 / 72.0).round() as u32).clamp(160, 3600);
        tab.pending_keys.insert(key, ());
        requests.push((tab.id, Arc::clone(&tab.doc), key, max_side));
    }
    key
}

fn norm_rect_to_screen(page_rect: Rect, norm: [f32; 4], extra_rot: i32) -> Rect {
    let r = rotate_norm_rect(norm, extra_rot);
    Rect::from_min_max(
        pos2(
            page_rect.left() + r[0] * page_rect.width(),
            page_rect.top() + r[1] * page_rect.height(),
        ),
        pos2(
            page_rect.left() + r[2] * page_rect.width(),
            page_rect.top() + r[3] * page_rect.height(),
        ),
    )
}

#[allow(clippy::too_many_arguments)]
fn draw_page_card(
    tab: &mut DocTab,
    ui: &egui::Ui,
    palette: &AppPalette,
    tr: Option<&azahar_i18n::Translator>,
    rect: Rect,
    key: &CacheKey,
    show_shadow: bool,
    interactive: bool,
    open_signatures_sidebar: &mut bool,
) {
    if show_shadow {
        ui.painter()
            .add(palette.page_shadow.as_shape(rect, CornerRadius::same(2)));
    }
    ui.painter()
        .rect_filled(rect, CornerRadius::same(2), tab.reading_mode.paper_color());

    if let Some(tex) = tab.textures.get(key) {
        let tid = tex.id();
        ui.painter().image(
            tid,
            rect,
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        tab.touch_texture(key);
    } else if let Some(fb) = tab.fallback_texture(key.page_idx) {
        let tid = fb.id();
        ui.painter().image(
            tid,
            rect,
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::WHITE,
        );
    } else {
        ui.painter().text(
            pos2(rect.center().x.round(), rect.center().y.round()),
            Align2::CENTER_CENTER,
            format!("{}", key.page_idx + 1),
            font_semibold(20.0),
            palette.text_muted.linear_multiply(0.35),
        );
    }

    if !palette.dark {
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(2),
            Stroke::new(0.75_f32, Color32::from_black_alpha(26)),
            StrokeKind::Outside,
        );
    }

    if !interactive {
        return;
    }

    let page_idx = key.page_idx;
    let extra_rot = tab.extra_rot;

    // 1. Paint Ctrl+F search match highlights on this page
    if tab.search_open && !tab.search_hits.is_empty() {
        let other_fill = Color32::from_rgba_unmultiplied(250, 204, 21, 96);
        let active_fill = Color32::from_rgba_unmultiplied(249, 115, 22, 130);
        let active_stroke = Stroke::new(1.5_f32, Color32::from_rgb(234, 88, 12));
        for (hit_i, hit) in tab.search_hits.iter().enumerate() {
            if hit.page_idx != page_idx {
                continue;
            }
            let is_active = hit_i == tab.search_current;
            for &nr in &hit.rects {
                let sr = norm_rect_to_screen(rect, nr, extra_rot).expand(1.0);
                ui.painter().rect_filled(
                    sr,
                    CornerRadius::same(2),
                    if is_active { active_fill } else { other_fill },
                );
                if is_active {
                    ui.painter().rect_stroke(
                        sr,
                        CornerRadius::same(2),
                        active_stroke,
                        StrokeKind::Outside,
                    );
                }
            }
        }
    }

    // 2. Paint interactive text selection highlights on this page
    if let Some(ref sel) = tab.selection {
        if sel.page_idx == page_idx {
            let sel_fill = Color32::from_rgba_unmultiplied(
                palette.accent.r(),
                palette.accent.g(),
                palette.accent.b(),
                74,
            );
            for &nr in &sel.rects {
                let sr = norm_rect_to_screen(rect, nr, extra_rot);
                ui.painter()
                    .rect_filled(sr, CornerRadius::same(2), sel_fill);
            }
        }
    }

    // 3. Paint clickable signature verification overlays on signed widget stamps
    if let (Some(ref report), Some(tr)) = (&tab.verify_report, tr) {
        let none = tr.t(TextKey::PropNone);
        for (si, sig) in report.signatures.iter().enumerate() {
            if sig.page_idx != Some(page_idx) {
                continue;
            }
            let Some(wr) = sig.widget_rect else {
                continue;
            };
            let srect = norm_rect_to_screen(rect, wr, extra_rot);
            if srect.width() < 8.0 || srect.height() < 8.0 {
                continue;
            }
            let (col, icon, status_lbl) = match &sig.status {
                SignatureStatus::Valid => {
                    (palette.status_ok, Icon::ShieldOk, tr.t(TextKey::SigStatusValid))
                }
                SignatureStatus::ValidWithPostModifications => (
                    palette.status_warn,
                    Icon::ShieldWarn,
                    tr.t(TextKey::SigStatusModified),
                ),
                SignatureStatus::InvalidDigest => (
                    palette.status_err,
                    Icon::ShieldErr,
                    tr.t(TextKey::SigStatusInvalidDigest),
                ),
                SignatureStatus::InvalidSignature => (
                    palette.status_err,
                    Icon::ShieldErr,
                    tr.t(TextKey::SigStatusInvalidSig),
                ),
                SignatureStatus::Malformed(_) => (
                    palette.status_err,
                    Icon::ShieldErr,
                    tr.t(TextKey::SigStatusMalformed),
                ),
            };
            let sresp = ui.interact(
                srect,
                ui.scope_id().with(("sig_overlay", tab.id, page_idx, si)),
                Sense::click(),
            );
            let border_w = if sresp.hovered() { 2.0 } else { 1.25 };
            ui.painter().rect_stroke(
                srect,
                CornerRadius::same(3),
                Stroke::new(border_w, col.linear_multiply(if sresp.hovered() { 0.95 } else { 0.7 })),
                StrokeKind::Outside,
            );
            if sresp.hovered() {
                ui.painter().rect_filled(
                    srect,
                    CornerRadius::same(3),
                    col.linear_multiply(0.08),
                );
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            // Small verification shield pill at top-right corner of the signature stamp
            let badge_center = pos2(
                (srect.right() - 9.0).max(srect.left() + 9.0),
                (srect.top() + 9.0).min(srect.bottom() - 9.0),
            );
            let badge_rect = Rect::from_center_size(badge_center, vec2(18.0, 18.0));
            ui.painter().circle_filled(badge_center, 9.0, palette.surface);
            ui.painter()
                .circle_stroke(badge_center, 9.0, Stroke::new(1.2, col));
            paint_icon(
                ui.painter(),
                badge_rect.shrink(3.0),
                icon,
                col,
            );

            let tip = format!(
                "{} — {}\n{}\n{}: {}",
                sig.field_name,
                sig.signer_name.as_deref().unwrap_or(none),
                status_lbl,
                tr.t(TextKey::SigDate),
                sig.date.as_deref().unwrap_or(none),
            );
            if sresp.on_hover_text(tip).clicked() {
                *open_signatures_sidebar = true;
            }
        }
    }

    // 4. Interactive text selection when Select Text tool is active (`!tab.hand_tool`)
    if !tab.hand_tool {
        let resp = ui.interact(
            rect,
            ui.scope_id().with(("text_sel", tab.id, page_idx)),
            Sense::click_and_drag(),
        );
        if resp.hovered() || resp.dragged() {
            ui.ctx().set_cursor_icon(CursorIcon::Text);
        }
        let to_norm = |pos: egui::Pos2| -> [f32; 2] {
            let nx = ((pos.x - rect.left()) / rect.width().max(1.0)).clamp(0.0, 1.0);
            let ny = ((pos.y - rect.top()) / rect.height().max(1.0)).clamp(0.0, 1.0);
            unrotate_norm_point([nx, ny], extra_rot)
        };
        if resp.double_clicked() {
            if let Some(pos) = resp.interact_pointer_pos() {
                let pt_norm = to_norm(pos);
                let page_text = tab.page_text(page_idx);
                if let Some((rects, text)) = page_text.word_at(pt_norm) {
                    tab.selection = Some(TextSelection {
                        page_idx,
                        anchor_norm: pt_norm,
                        rects,
                        text,
                        dragging: false,
                    });
                }
            }
        } else if resp.drag_started_by(egui::PointerButton::Primary) {
            if let Some(pos) = resp.interact_pointer_pos() {
                let pt_norm = to_norm(pos);
                tab.selection = Some(TextSelection {
                    page_idx,
                    anchor_norm: pt_norm,
                    rects: Vec::new(),
                    text: String::new(),
                    dragging: true,
                });
            }
        } else if resp.dragged_by(egui::PointerButton::Primary) {
            if let Some(pos) = resp.interact_pointer_pos() {
                let pt_norm = to_norm(pos);
                let anchor = tab
                    .selection
                    .as_ref()
                    .filter(|s| s.page_idx == page_idx && s.dragging)
                    .map(|s| s.anchor_norm)
                    .unwrap_or(pt_norm);
                let page_text = tab.page_text(page_idx);
                if let Some((rects, text)) = page_text.selection_between(anchor, pt_norm) {
                    tab.selection = Some(TextSelection {
                        page_idx,
                        anchor_norm: anchor,
                        rects,
                        text,
                        dragging: true,
                    });
                }
            }
        } else if resp.drag_stopped() {
            if let Some(ref mut sel) = tab.selection {
                sel.dragging = false;
                if sel.text.is_empty() {
                    tab.selection = None;
                }
            }
        } else if resp.clicked_by(egui::PointerButton::Primary) {
            tab.selection = None;
        }
    }
}

fn apply_hand_pan(ui: &egui::Ui, tab: &mut DocTab, rect: Rect, id_salt: impl egui::AsIdSalt) -> bool {
    let middle_down = ui.input(|i| i.pointer.middle_down());
    if !tab.hand_tool && !middle_down {
        return false;
    }
    let resp = ui.interact(rect, ui.scope_id().with(id_salt), Sense::drag());
    let middle_pan = resp.dragged_by(egui::PointerButton::Middle);
    if (tab.hand_tool && resp.dragged_by(egui::PointerButton::Primary)) || middle_pan {
        ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
        let d = resp.drag_delta();
        ui.scroll_with_delta_animation(d, egui::style::ScrollAnimation::none());
        return true;
    } else if tab.hand_tool && resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::Grab);
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn render_single_or_two_page(
    tab: &mut DocTab,
    ui: &mut egui::Ui,
    palette: &AppPalette,
    tr: &azahar_i18n::Translator,
    two_page: bool,
    requests: &mut Vec<(u64, Arc<Document>, CacheKey, u32)>,
    open_signatures_sidebar: &mut bool,
) {
    let pair_start = if two_page {
        (tab.current_page / 2) * 2
    } else {
        tab.current_page
    };
    let pages: Vec<usize> = if two_page && pair_start + 1 < tab.page_count {
        vec![pair_start, pair_start + 1]
    } else {
        vec![pair_start]
    };

    let mut total_w = 0.0_f32;
    let mut max_h = 0.0_f32;
    let sizes: Vec<(f32, f32)> = pages
        .iter()
        .map(|&p| {
            let s = tab.page_display_size(p, tab.zoom_pct);
            total_w += s.0;
            max_h = max_h.max(s.1);
            s
        })
        .collect();
    if pages.len() == 2 {
        total_w += PAGE_GAP_X;
    }

    let scroll_override = if tab.pending_scroll_to_page.take().is_some() {
        tab.scroll_offset_y = 0.0;
        Some(vec2(tab.scroll_offset_x, 0.0))
    } else {
        None
    };

    let mut scroll = egui::ScrollArea::both()
        .id_salt(("single_scroll", tab.id, two_page))
        .auto_shrink([false, false]);
    if let Some(off) = scroll_override {
        scroll = scroll.scroll_offset(off);
    }

    let out = scroll.show(ui, |ui| {
        let content_w = ui.available_width().max(total_w + 48.0);
        let content_h = ui.available_height().max(max_h + CANVAS_PAD_Y * 2.0);
        let (canvas_rect, _) = ui.allocate_exact_size(vec2(content_w, content_h), Sense::hover());
        let _ = apply_hand_pan(ui, tab, canvas_rect, "hand_single");

        let mut x = canvas_rect.center().x - total_w * 0.5;
        let y_center = if max_h + CANVAS_PAD_Y * 2.0 <= ui.available_height() {
            canvas_rect.center().y
        } else {
            canvas_rect.top() + CANVAS_PAD_Y + max_h * 0.5
        };

        for (i, &p) in pages.iter().enumerate() {
            let (pw, ph) = sizes[i];
            let key = ensure_page_requested(tab, p, tab.zoom_pct, requests);
            let rect = Rect::from_min_size(pos2(x, y_center - ph * 0.5), vec2(pw, ph));
            draw_page_card(
                tab,
                ui,
                palette,
                Some(tr),
                rect,
                &key,
                true,
                true,
                open_signatures_sidebar,
            );
            x += pw + PAGE_GAP_X;
        }
    });

    let off = out.state.clamped_offset();
    tab.scroll_offset_x = off.x;
    tab.scroll_offset_y = off.y;
}

#[allow(clippy::too_many_arguments)]
fn render_continuous(
    tab: &mut DocTab,
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    palette: &AppPalette,
    tr: &azahar_i18n::Translator,
    two_page: bool,
    viewport_w: f32,
    viewport_h: f32,
    requests: &mut Vec<(u64, Arc<Document>, CacheKey, u32)>,
    open_signatures_sidebar: &mut bool,
) {
    struct RowLayout {
        pages: Vec<usize>,
        sizes: Vec<(f32, f32)>,
        y_top: f32,
        height: f32,
        total_w: f32,
    }

    let mut rows: Vec<RowLayout> = Vec::new();
    let mut y = CANVAS_PAD_Y;
    let mut max_row_w = 0.0_f32;
    let step = if two_page { 2 } else { 1 };
    let mut p = 0;
    while p < tab.page_count {
        let pages = if two_page && p + 1 < tab.page_count {
            vec![p, p + 1]
        } else {
            vec![p]
        };
        let mut total_w = 0.0_f32;
        let mut h = 0.0_f32;
        let mut sizes = Vec::with_capacity(pages.len());
        for &pg in &pages {
            let s = tab.page_display_size(pg, tab.zoom_pct);
            total_w += s.0;
            h = h.max(s.1);
            sizes.push(s);
        }
        if pages.len() == 2 {
            total_w += PAGE_GAP_X;
        }
        max_row_w = max_row_w.max(total_w);
        rows.push(RowLayout {
            pages,
            sizes,
            y_top: y,
            height: h,
            total_w,
        });
        y += h + PAGE_GAP_Y;
        p += step;
    }
    let total_h = (y + CANVAS_PAD_Y).max(viewport_h);
    let content_w = viewport_w.max(max_row_w + 48.0);

    // Handle pending scroll-to-page jump
    let mut forced_offset: Option<egui::Vec2> = None;
    if let Some(target_page) = tab.pending_scroll_to_page.take() {
        let row_idx = if two_page {
            target_page / 2
        } else {
            target_page
        };
        if let Some(r) = rows.get(row_idx) {
            let target_y = (r.y_top - CANVAS_PAD_Y).max(0.0);
            tab.scroll_offset_y = target_y;
            forced_offset = Some(vec2(tab.scroll_offset_x, target_y));
        }
    }

    // Handle Auto-Scroll
    if tab.auto_scroll {
        let dt = ctx.input(|i| i.stable_dt).clamp(0.0, 0.1);
        let max_scroll = (total_h - viewport_h).max(0.0);
        let next_y = tab.scroll_offset_y + tab.auto_scroll_speed * dt;
        if next_y >= max_scroll {
            tab.scroll_offset_y = max_scroll;
            tab.auto_scroll = false;
        } else {
            tab.scroll_offset_y = next_y;
            ctx.request_repaint();
        }
        forced_offset = Some(vec2(tab.scroll_offset_x, tab.scroll_offset_y));
    }

    let mut scroll = egui::ScrollArea::both()
        .id_salt(("cont_scroll", tab.id, two_page))
        .auto_shrink([false, false]);
    if let Some(off) = forced_offset {
        scroll = scroll.scroll_offset(off);
    }

    let out = scroll.show_viewport(ui, |ui, vis| {
        let (canvas_rect, _) = ui.allocate_exact_size(vec2(content_w, total_h), Sense::hover());
        let _ = apply_hand_pan(ui, tab, canvas_rect, "hand_cont");

        let vis_top = vis.top() - 400.0;
        let vis_bottom = vis.bottom() + 400.0;
        let center_y = (vis.top() + vis.bottom()) * 0.5;
        let mut best_page = tab.current_page;
        let mut best_dist = f32::INFINITY;

        for row in &rows {
            let r_bottom = row.y_top + row.height;
            if r_bottom < vis_top || row.y_top > vis_bottom {
                continue;
            }
            let r_center = (row.y_top + r_bottom) * 0.5;
            let dist = (r_center - center_y).abs();
            if dist < best_dist {
                best_dist = dist;
                best_page = row.pages[0];
            }

            let mut x = canvas_rect.center().x - row.total_w * 0.5;
            for (i, &pg) in row.pages.iter().enumerate() {
                let (pw, ph) = row.sizes[i];
                let key = ensure_page_requested(tab, pg, tab.zoom_pct, requests);
                let rect = Rect::from_min_size(
                    pos2(x, canvas_rect.top() + row.y_top + (row.height - ph) * 0.5),
                    vec2(pw, ph),
                );
                if rect.bottom() >= canvas_rect.top() + vis.top() - 40.0
                    && rect.top() <= canvas_rect.top() + vis.bottom() + 40.0
                {
                    draw_page_card(
                        tab,
                        ui,
                        palette,
                        Some(tr),
                        rect,
                        &key,
                        true,
                        true,
                        open_signatures_sidebar,
                    );
                }
                x += pw + PAGE_GAP_X;
            }
        }

        if forced_offset.is_none() {
            tab.sync_current_page_from_scroll(best_page);
        }
    });

    if forced_offset.is_none() {
        let off = out.state.clamped_offset();
        tab.scroll_offset_x = off.x;
        tab.scroll_offset_y = off.y;
    }
}

fn render_slideshow_page(
    tab: &mut DocTab,
    ui: &mut egui::Ui,
    palette: &AppPalette,
    tr: &azahar_i18n::Translator,
    requests: &mut Vec<(u64, Arc<Document>, CacheKey, u32)>,
    exit_slideshow: &mut bool,
) {
    let rect = ui.max_rect();
    let (wpt, hpt) = tab.page_size_pt(tab.current_page);
    let scale = ((rect.width() - 40.0).max(120.0) as f64 / wpt.max(1.0))
        .min((rect.height() - 80.0).max(120.0) as f64 / hpt.max(1.0));
    let zoom_pct = (scale * 72.0).round().clamp(25.0, 400.0) as u32;
    let disp = vec2((wpt * scale) as f32, (hpt * scale) as f32);
    let page_rect = Rect::from_center_size(pos2(rect.center().x, rect.center().y - 10.0), disp);

    let key = ensure_page_requested(tab, tab.current_page, zoom_pct, requests);
    let mut dummy_open_sig = false;
    draw_page_card(
        tab,
        ui,
        palette,
        None,
        page_rect,
        &key,
        true,
        false,
        &mut dummy_open_sig,
    );

    // Translucent floating HUD at bottom center
    let hud_w = 290.0;
    let hud_h = 40.0;
    let hud_rect = Rect::from_center_size(
        pos2(rect.center().x, rect.bottom() - 34.0),
        vec2(hud_w, hud_h),
    );
    ui.painter()
        .rect_filled(hud_rect, CornerRadius::same(20), Color32::from_black_alpha(175));
    ui.painter().rect_stroke(
        hud_rect,
        CornerRadius::same(20),
        Stroke::new(1.0_f32, Color32::from_white_alpha(40)),
        StrokeKind::Inside,
    );

    let mut hud_ui = ui.new_child(egui::UiBuilder::new().max_rect(hud_rect));
    hud_ui.horizontal_centered(|ui| {
        ui.add_space(12.0);
        if icon_button(
            ui,
            palette,
            Icon::PrevPage,
            26.0,
            false,
            tab.current_page > 0,
            tr.t(TextKey::ToolbarPrev),
        )
        .clicked()
        {
            tab.go_to_page(tab.current_page.saturating_sub(1));
        }
        ui.label(rich_semibold(
            format!("{} / {}", tab.current_page + 1, tab.page_count),
            13.0,
            Color32::WHITE,
        ));
        if icon_button(
            ui,
            palette,
            Icon::NextPage,
            26.0,
            false,
            tab.current_page + 1 < tab.page_count,
            tr.t(TextKey::ToolbarNext),
        )
        .clicked()
        {
            tab.go_to_page(tab.current_page.saturating_add(1));
        }
        ui.add_space(8.0);
        let exit_btn = egui::Button::new(rich_regular(
            tr.t(TextKey::SlideshowExit),
            12.0,
            Color32::WHITE,
        ))
        .fill(Color32::from_white_alpha(32))
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(14));
        if ui.add(exit_btn).clicked() {
            *exit_slideshow = true;
        }
    });
}
