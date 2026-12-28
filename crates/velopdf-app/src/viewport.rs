use std::sync::Arc;

use eframe::egui::{
    self, pos2, vec2, Align2, Color32, CornerRadius, CursorIcon, FontId, Margin, Rect, RichText,
    Sense, Stroke, StrokeKind,
};
use velopdf_engine::Document;
use velopdf_i18n::TextKey;

use crate::app::AzaharPdfApp;
use crate::document_tab::{CacheKey, DocTab, LayoutMode};
use crate::icons::{icon_button, Icon};
use crate::theme::AppPalette;

const PAGE_GAP_Y: f32 = 16.0;
const PAGE_GAP_X: f32 = 12.0;
const CANVAS_PAD_Y: f32 = 20.0;

pub fn render_viewport(app: &mut AzaharPdfApp, ctx: &egui::Context, palette: &AppPalette) {
    let slideshow = app.slideshow;
    let bg = if slideshow {
        Color32::from_rgb(13, 15, 18)
    } else {
        palette.canvas_bg
    };

    let mut requests: Vec<(u64, Arc<Document>, CacheKey, u32)> = Vec::new();
    let mut exit_slideshow = false;

    egui::CentralPanel::default()
        .frame(egui::Frame::default().fill(bg).inner_margin(Margin::ZERO))
        .show(ctx, |ui| {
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
                    render_single_or_two_page(tab, ui, palette, false, &mut requests);
                }
                LayoutMode::TwoPage => {
                    render_single_or_two_page(tab, ui, palette, true, &mut requests);
                }
                LayoutMode::Continuous | LayoutMode::TwoPageContinuous => {
                    render_continuous(
                        tab,
                        ui,
                        ctx,
                        palette,
                        tab.layout_mode.is_two_page(),
                        viewport_w,
                        viewport_h,
                        &mut requests,
                    );
                }
            }
        });

    for (tab_id, doc, key, max_side) in requests {
        app.dispatch_render(tab_id, doc, key, max_side);
    }
    if exit_slideshow {
        app.set_slideshow(ctx, false);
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

fn draw_page_card(
    tab: &mut DocTab,
    ui: &egui::Ui,
    palette: &AppPalette,
    rect: Rect,
    key: &CacheKey,
    show_shadow: bool,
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
            rect.center(),
            Align2::CENTER_CENTER,
            format!("{}", key.page_idx + 1),
            FontId::proportional(20.0),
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
}

fn apply_hand_pan(ui: &egui::Ui, tab: &mut DocTab, rect: Rect, id_salt: impl std::hash::Hash) -> Option<egui::Vec2> {
    if !tab.hand_tool {
        return None;
    }
    let resp = ui.interact(rect, ui.id().with(id_salt), Sense::drag());
    if resp.dragged() {
        ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
        let d = resp.drag_delta();
        tab.scroll_offset_x = (tab.scroll_offset_x - d.x).max(0.0);
        tab.scroll_offset_y = (tab.scroll_offset_y - d.y).max(0.0);
        return Some(vec2(tab.scroll_offset_x, tab.scroll_offset_y));
    } else if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::Grab);
    }
    None
}

fn render_single_or_two_page(
    tab: &mut DocTab,
    ui: &mut egui::Ui,
    palette: &AppPalette,
    two_page: bool,
    requests: &mut Vec<(u64, Arc<Document>, CacheKey, u32)>,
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
        let pan = apply_hand_pan(ui, tab, canvas_rect, "hand_single");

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
            draw_page_card(tab, ui, palette, rect, &key, true);
            x += pw + PAGE_GAP_X;
        }
        pan
    });

    if let Some(target_pan) = out.inner {
        let mut st = out.state;
        st.offset = target_pan;
        st.store(ui.ctx(), out.id);
    } else {
        tab.scroll_offset_x = out.state.offset.x;
        tab.scroll_offset_y = out.state.offset.y;
    }
}

#[allow(clippy::too_many_arguments)]
fn render_continuous(
    tab: &mut DocTab,
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    palette: &AppPalette,
    two_page: bool,
    viewport_w: f32,
    viewport_h: f32,
    requests: &mut Vec<(u64, Arc<Document>, CacheKey, u32)>,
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
        let pan = apply_hand_pan(ui, tab, canvas_rect, "hand_cont");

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
                    draw_page_card(tab, ui, palette, rect, &key, true);
                }
                x += pw + PAGE_GAP_X;
            }
        }

        if forced_offset.is_none() {
            tab.sync_current_page_from_scroll(best_page);
        }
        pan
    });

    if let Some(target_pan) = out.inner {
        let mut st = out.state;
        st.offset = target_pan;
        st.store(ctx, out.id);
    } else if forced_offset.is_none() {
        tab.scroll_offset_x = out.state.offset.x;
        tab.scroll_offset_y = out.state.offset.y;
    }
}

fn render_slideshow_page(
    tab: &mut DocTab,
    ui: &mut egui::Ui,
    palette: &AppPalette,
    tr: &velopdf_i18n::Translator,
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
    draw_page_card(tab, ui, palette, page_rect, &key, true);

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
        ui.label(
            RichText::new(format!("{} / {}", tab.current_page + 1, tab.page_count))
                .size(13.0)
                .strong()
                .color(Color32::WHITE),
        );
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
        let exit_btn = egui::Button::new(
            RichText::new(tr.t(TextKey::SlideshowExit))
                .size(11.5)
                .color(Color32::WHITE),
        )
        .fill(Color32::from_white_alpha(32))
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(14));
        if ui.add(exit_btn).clicked() {
            *exit_slideshow = true;
        }
    });
}
