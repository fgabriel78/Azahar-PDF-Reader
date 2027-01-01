use std::sync::Arc;

use eframe::egui::{
    self, pos2, vec2, Align2, Color32, CornerRadius, CursorIcon, Margin, Rect, Sense, Stroke,
    StrokeKind,
};
use azahar_engine::{
    pdf_rect_from_norm, rotate_norm_rect, unrotate_norm_point, Document, FormFieldKind,
    FormFieldValue, LinkTarget, ObjRef,
};
use azahar_i18n::TextKey;
use azahar_sign::SignatureStatus;

use crate::app::AzaharPdfApp;
use crate::document_tab::{
    AnnotationTool, CacheKey, DocTab, DraftTarget, FitMode, LayoutMode, NoteDraft,
    PendingAnnotation, PendingAnnotationKind, TextSelection,
};
use crate::icons::{icon_button, paint_icon, Icon};
use crate::sidebar::SidebarTab;
use crate::theme::{
    blend_opaque, font_regular, font_semibold, layout_single_line_ellipsis, rich_regular,
    rich_semibold, AppPalette, ReadingMode,
};

const PAGE_GAP_Y: f32 = 16.0;
const PAGE_GAP_X: f32 = 12.0;
const CANVAS_PAD_Y: f32 = 20.0;

struct ViewportActions {
    requests: Vec<(u64, Arc<Document>, CacheKey, u32)>,
    exit_slideshow: bool,
    open_signatures_sidebar: bool,
    picked_sig_rect: Option<(usize, [f64; 4])>,
    copy_selection: bool,
    print_doc: bool,
    note_draft: Option<NoteDraft>,
    fit_width_avail: Option<f32>,
    fit_page_avail: Option<(f32, f32)>,
    open_link: Option<String>,
    delete_existing: Option<(usize, ObjRef)>,
    snapshot: Option<(usize, [f32; 4])>,
    export_page: Option<usize>,
}

impl Default for ViewportActions {
    fn default() -> Self {
        Self {
            requests: Vec::new(),
            exit_slideshow: false,
            open_signatures_sidebar: false,
            picked_sig_rect: None,
            copy_selection: false,
            print_doc: false,
            note_draft: None,
            fit_width_avail: None,
            fit_page_avail: None,
            open_link: None,
            delete_existing: None,
            snapshot: None,
            export_page: None,
        }
    }
}

pub fn render_viewport(app: &mut AzaharPdfApp, root_ui: &mut egui::Ui, palette: &AppPalette) {
    let ctx = root_ui.ctx().clone();
    let slideshow = app.slideshow;
    let sig_place_mode = app.sig_place_mode;
    let bg = if slideshow {
        Color32::from_rgb(13, 15, 18)
    } else {
        palette.canvas_bg
    };

    let mut actions = ViewportActions::default();

    egui::CentralPanel::default()
        .frame(egui::Frame::default().fill(bg).inner_margin(Margin::ZERO))
        .show(root_ui, |ui| {
            let Some(idx) = app.active_tab else { return };
            let Some(tab) = app.tabs.get_mut(idx) else { return };

            if tab.page_count == 0 {
                return;
            }

            if slideshow {
                render_slideshow_page(
                    tab,
                    ui,
                    palette,
                    &app.tr,
                    &mut actions.requests,
                    &mut actions.exit_slideshow,
                );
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
            match tab.pending_fit.take() {
                Some(FitMode::Width) => tab.fit_width(viewport_w),
                Some(FitMode::Page) => tab.fit_page(viewport_w, viewport_h),
                None => {}
            }

            match tab.layout_mode {
                LayoutMode::SinglePage => {
                    render_single_or_two_page(
                        tab,
                        ui,
                        palette,
                        &app.tr,
                        false,
                        sig_place_mode,
                        &mut app.sig_place_drag,
                        viewport_w,
                        viewport_h,
                        &mut actions,
                    );
                }
                LayoutMode::TwoPage => {
                    render_single_or_two_page(
                        tab,
                        ui,
                        palette,
                        &app.tr,
                        true,
                        sig_place_mode,
                        &mut app.sig_place_drag,
                        viewport_w,
                        viewport_h,
                        &mut actions,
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
                        sig_place_mode,
                        &mut app.sig_place_drag,
                        viewport_w,
                        viewport_h,
                        &mut actions,
                    );
                }
            }
        });

    for (tab_id, doc, key, max_side) in actions.requests {
        app.dispatch_render(tab_id, doc, key, max_side);
    }
    if let Some(w) = actions.fit_width_avail {
        if let Some(tab) = app.active_tab.and_then(|i| app.tabs.get_mut(i)) {
            tab.fit_width(w);
        }
    }
    if let Some((w, h)) = actions.fit_page_avail {
        if let Some(tab) = app.active_tab.and_then(|i| app.tabs.get_mut(i)) {
            tab.fit_page(w, h);
        }
    }
    if actions.copy_selection {
        app.copy_active_selection(&ctx);
    }
    if actions.print_doc {
        app.print_active_tab(&ctx);
    }
    if let Some(note_draft) = actions.note_draft {
        app.annotation_note = Some(note_draft);
    }
    if let Some(url) = actions.open_link {
        app.request_open_link(url);
    }
    if let Some((page, obj)) = actions.delete_existing {
        if let Some(idx) = app.active_tab {
            app.delete_existing_annotation(idx, page, obj);
        }
    }
    if let Some((page, area)) = actions.snapshot {
        app.copy_area_as_image(&ctx, page, area);
    }
    if let Some(page) = actions.export_page {
        app.export_page_png(&ctx, page);
    }
    if let Some((page_idx, pdf_rect)) = actions.picked_sig_rect {
        app.sig_place_mode = false;
        app.sig_place_drag = None;
        app.sign_dialog.page_index = page_idx;
        app.sign_dialog.pos_x = pdf_rect[0].max(0.0);
        app.sign_dialog.pos_y = pdf_rect[1].max(0.0);
        app.sign_dialog.width = (pdf_rect[2] - pdf_rect[0]).max(40.0);
        app.sign_dialog.height = (pdf_rect[3] - pdf_rect[1]).max(24.0);
        app.sign_dialog.visible = true;
        app.sign_dialog.open = true;
        let msg = app
            .tr
            .t_fmt(TextKey::SignPickApplied, &[("page", &(page_idx + 1).to_string())]);
        app.show_toast(msg, true);
    }
    if actions.exit_slideshow {
        app.set_slideshow(&ctx, false);
    }
    if actions.open_signatures_sidebar {
        app.show_sidebar = true;
        app.sidebar_tab = SidebarTab::Signatures;
    }
    render_annotation_note_dialog(app, &ctx, palette);
}

fn render_annotation_note_dialog(
    app: &mut AzaharPdfApp,
    ctx: &egui::Context,
    palette: &AppPalette,
) {
    let Some(draft) = app.annotation_note.as_mut() else {
        return;
    };
    let is_text_box = !matches!(draft.target, DraftTarget::TextNote { .. });
    let (title_key, prompt_key) = if is_text_box {
        (TextKey::AnnotationTextBoxTitle, TextKey::AnnotationTextBoxPrompt)
    } else {
        (TextKey::AnnotationNoteTitle, TextKey::AnnotationNotePrompt)
    };
    let mut add_note = false;
    let mut cancel = ctx.input(|input| input.key_pressed(egui::Key::Escape));
    let ctrl_enter = ctx.input(|input| {
        (input.modifiers.ctrl || input.modifiers.mac_cmd) && input.key_pressed(egui::Key::Enter)
    });
    if ctrl_enter && !draft.contents.trim().is_empty() {
        add_note = true;
    }

    egui::Window::new(app.tr.t(title_key))
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
        .frame(
            egui::Frame::default()
                .fill(palette.surface)
                .stroke(Stroke::new(1.0, palette.border))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(16))
                .shadow(egui::Shadow {
                    offset: [0, 6],
                    blur: 18,
                    spread: 0,
                    color: Color32::from_black_alpha(52),
                }),
        )
        .show(ctx, |ui| {
            ui.set_min_width(340.0);
            ui.label(rich_regular(
                app.tr.t(prompt_key),
                13.0,
                palette.text,
            ));
            ui.add_space(6.0);
            let edit_id = ui
                .scope_id()
                .with(("annotation_note_draft_input", draft.tab_id));
            let resp = ui.add(
                egui::TextEdit::multiline(&mut draft.contents)
                    .id(edit_id)
                    .desired_width(340.0)
                    .desired_rows(5)
                    .hint_text(app.tr.t(TextKey::AnnotationNotePlaceholder)),
            );
            if ctx.memory(|m| m.focused().is_none()) {
                resp.request_focus();
            }
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        !draft.contents.trim().is_empty(),
                        egui::Button::new(app.tr.t(TextKey::AnnotationNoteAdd)),
                    )
                    .clicked()
                {
                    add_note = true;
                }
                if ui.button(app.tr.t(TextKey::PasswordDialogCancel)).clicked() {
                    cancel = true;
                }
            });
        });

    if cancel {
        app.annotation_note = None;
    } else if add_note {
        if let Some(draft) = app.annotation_note.take() {
            if let Some(tab) = app.tabs.iter_mut().find(|tab| tab.id == draft.tab_id) {
                let text = draft.contents.trim().to_string();
                match draft.target {
                    DraftTarget::TextNote { point } => {
                        tab.add_annotation(PendingAnnotation::new(
                            draft.page_idx,
                            PendingAnnotationKind::TextNote {
                                point,
                                contents: text,
                            },
                        ));
                    }
                    DraftTarget::FreeText { rect } => {
                        let color = tab.annotation_color;
                        tab.add_annotation(
                            PendingAnnotation::new(
                                draft.page_idx,
                                PendingAnnotationKind::FreeText { rect, text },
                            )
                            .with_color(color),
                        );
                        tab.selected_annotation = Some(tab.annotations.len() - 1);
                    }
                    DraftTarget::EditFreeText { index } => {
                        if let Some(PendingAnnotationKind::FreeText { text: old, .. }) =
                            tab.annotations.get_mut(index).map(|a| &mut a.kind)
                        {
                            *old = text;
                            tab.changes_saved = false;
                        }
                    }
                }
            }
        }
    }
}

fn rgb(c: [u8; 3]) -> Color32 {
    Color32::from_rgb(c[0], c[1], c[2])
}

/// Screen pixels per PDF point for `page_idx` as currently displayed.
fn px_per_pt(tab: &DocTab, page_rect: Rect, page_idx: usize) -> f32 {
    // `page_size_pt` is already in displayed (rotated) orientation.
    let (disp_w, _) = tab.page_size_pt(page_idx);
    page_rect.width() / (disp_w.max(1.0) as f32)
}

fn norm_point_to_screen(page_rect: Rect, p: [f32; 2], extra_rot: i32) -> egui::Pos2 {
    let r = rotate_norm_rect([p[0], p[1], p[0], p[1]], extra_rot);
    pos2(
        page_rect.left() + r[0] * page_rect.width(),
        page_rect.top() + r[1] * page_rect.height(),
    )
}

fn paint_arrow(painter: &egui::Painter, from: egui::Pos2, to: egui::Pos2, stroke: Stroke, head: f32) {
    painter.line_segment([from, to], stroke);
    let dir = to - from;
    let len = dir.length();
    if len < 1.0 {
        return;
    }
    let d = dir / len;
    let n = vec2(-d.y, d.x);
    let back = to - d * head;
    painter.line_segment([to, back + n * head * 0.5], stroke);
    painter.line_segment([to, back - n * head * 0.5], stroke);
}

fn paint_stamp(
    painter: &egui::Painter,
    rect: Rect,
    color: Color32,
    label: &str,
    subtitle: &str,
    scale: f32,
) {
    let radius = (rect.height() * 0.18).clamp(2.0, 14.0) as u8;
    painter.rect_filled(rect, CornerRadius::same(radius), color.gamma_multiply(0.08));
    painter.rect_stroke(
        rect.shrink(1.0 * scale),
        CornerRadius::same(radius),
        Stroke::new((2.0 * scale).max(1.0), color),
        StrokeKind::Inside,
    );
    let has_sub = !subtitle.is_empty();
    let label_size = if has_sub { rect.height() * 0.40 } else { rect.height() * 0.52 };
    let label_size = label_size.min(rect.width() / (label.chars().count().max(1) as f32 * 0.66));
    let label_y = if has_sub { rect.top() + rect.height() * 0.40 } else { rect.center().y };
    painter.text(
        pos2(rect.center().x, label_y),
        Align2::CENTER_CENTER,
        label,
        font_semibold(label_size.max(4.0)),
        color,
    );
    if has_sub {
        painter.text(
            pos2(rect.center().x, rect.top() + rect.height() * 0.78),
            Align2::CENTER_CENTER,
            subtitle,
            font_regular((rect.height() * 0.2).max(3.0)),
            color,
        );
    }
}

fn paint_free_text(ui: &egui::Ui, rect: Rect, text: &str, color: Color32, scale: f32) {
    let font = font_regular(((crate::app::FREE_TEXT_FONT_PT as f32) * scale).max(3.0));
    let pad = 2.0 * scale;
    let galley = ui.painter().layout(
        text.to_string(),
        font,
        color,
        (rect.width() - 2.0 * pad).max(1.0),
    );
    ui.painter()
        .with_clip_rect(rect)
        .galley(rect.min + vec2(pad, pad), galley, color);
}

fn paint_pending_markup_and_ink(
    tab: &DocTab,
    ui: &egui::Ui,
    palette: &AppPalette,
    page_rect: Rect,
    page_idx: usize,
    extra_rot: i32,
) {
    let scale = px_per_pt(tab, page_rect, page_idx);
    for (index, annotation) in tab
        .annotations
        .iter()
        .enumerate()
        .filter(|(_, annotation)| annotation.page_idx == page_idx)
    {
        let color = rgb(annotation.effective_color());
        match &annotation.kind {
            PendingAnnotationKind::Highlight { rects } => {
                for &nr in rects {
                    ui.painter().rect_filled(
                        norm_rect_to_screen(page_rect, nr, extra_rot),
                        CornerRadius::same(1),
                        Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 88),
                    );
                }
            }
            PendingAnnotationKind::Underline { rects } => {
                for &nr in rects {
                    let rect = norm_rect_to_screen(page_rect, nr, extra_rot);
                    ui.painter().line_segment(
                        [rect.left_bottom(), rect.right_bottom()],
                        Stroke::new(1.8, color),
                    );
                }
            }
            PendingAnnotationKind::StrikeOut { rects } => {
                for &nr in rects {
                    let rect = norm_rect_to_screen(page_rect, nr, extra_rot);
                    ui.painter().line_segment(
                        [
                            pos2(rect.left(), rect.center().y),
                            pos2(rect.right(), rect.center().y),
                        ],
                        Stroke::new(1.8, color),
                    );
                }
            }
            PendingAnnotationKind::Ink { points } => {
                let screen_points = points
                    .iter()
                    .map(|&point| norm_point_to_screen(page_rect, point, extra_rot))
                    .collect::<Vec<_>>();
                if screen_points.len() >= 2 {
                    ui.painter()
                        .add(egui::Shape::line(screen_points, Stroke::new(2.2, color)));
                }
            }
            PendingAnnotationKind::TextNote { .. } => {}
            PendingAnnotationKind::Square { rect } => {
                ui.painter().rect_stroke(
                    norm_rect_to_screen(page_rect, *rect, extra_rot),
                    CornerRadius::ZERO,
                    Stroke::new((2.0 * scale).max(1.0), color),
                    StrokeKind::Inside,
                );
            }
            PendingAnnotationKind::Arrow { start, end } => {
                paint_arrow(
                    ui.painter(),
                    norm_point_to_screen(page_rect, *start, extra_rot),
                    norm_point_to_screen(page_rect, *end, extra_rot),
                    Stroke::new((2.0 * scale).max(1.0), color),
                    (9.0 * scale).max(6.0),
                );
            }
            PendingAnnotationKind::FreeText { rect, text } => {
                let screen = norm_rect_to_screen(page_rect, *rect, extra_rot);
                paint_free_text(ui, screen, text, color, scale);
                if tab.selected_annotation != Some(index) {
                    ui.painter().rect_stroke(
                        screen,
                        CornerRadius::ZERO,
                        Stroke::new(1.0, color.gamma_multiply(0.25)),
                        StrokeKind::Inside,
                    );
                }
            }
            PendingAnnotationKind::Stamp {
                rect, label, date, ..
            } => {
                paint_stamp(
                    ui.painter(),
                    norm_rect_to_screen(page_rect, *rect, extra_rot),
                    color,
                    label,
                    date,
                    scale,
                );
            }
        }
        if tab.selected_annotation == Some(index) {
            if let Some(bounds) = annotation.bounds() {
                let r = norm_rect_to_screen(page_rect, bounds, extra_rot).expand(4.0);
                ui.painter().rect_stroke(
                    r,
                    CornerRadius::same(2),
                    Stroke::new(1.5, palette.accent),
                    StrokeKind::Outside,
                );
                for corner in [r.left_top(), r.right_top(), r.left_bottom(), r.right_bottom()] {
                    ui.painter().rect_filled(
                        Rect::from_center_size(corner, vec2(6.0, 6.0)),
                        CornerRadius::same(1),
                        palette.accent,
                    );
                }
            }
        }
    }

    // Live preview while dragging a shape / area tool.
    if let Some((drag_page, start, end)) = tab.shape_drag {
        if drag_page != page_idx {
            return;
        }
        let color = tab
            .annotation_color
            .map(rgb)
            .unwrap_or(Color32::from_rgb(205, 38, 38));
        let rect = norm_rect_to_screen(page_rect, norm_rect_from_points(start, end), extra_rot);
        let stroke = Stroke::new((2.0 * scale).max(1.0), color);
        match tab.annotation_tool {
            AnnotationTool::Rect => {
                ui.painter()
                    .rect_stroke(rect, CornerRadius::ZERO, stroke, StrokeKind::Inside);
            }
            AnnotationTool::Arrow => paint_arrow(
                ui.painter(),
                norm_point_to_screen(page_rect, start, extra_rot),
                norm_point_to_screen(page_rect, end, extra_rot),
                stroke,
                (9.0 * scale).max(6.0),
            ),
            AnnotationTool::Stamp(kind) => {
                paint_stamp(ui.painter(), rect, rgb(kind.color()), "", "", scale);
            }
            _ => {
                ui.painter().rect_filled(rect, CornerRadius::ZERO, palette.accent_soft);
                ui.painter().rect_stroke(
                    rect,
                    CornerRadius::ZERO,
                    Stroke::new(1.5, palette.accent),
                    StrokeKind::Inside,
                );
            }
        }
    }
}

fn norm_rect_from_points(a: [f32; 2], b: [f32; 2]) -> [f32; 4] {
    [a[0].min(b[0]), a[1].min(b[1]), a[0].max(b[0]), a[1].max(b[1])]
}

fn paint_text_note_badge(
    painter: &egui::Painter,
    rect: Rect,
    hovered: bool,
    open: bool,
    accent: Color32,
) {
    let fill = if open || hovered {
        Color32::from_rgb(255, 224, 78)
    } else {
        Color32::from_rgb(255, 232, 108)
    };
    let fold_col = Color32::from_rgb(228, 186, 42);
    let border_col = if open {
        accent
    } else if hovered {
        Color32::from_rgb(138, 92, 10)
    } else {
        Color32::from_rgb(160, 114, 20)
    };
    let line_col = Color32::from_rgb(142, 102, 18);

    if open || hovered {
        painter.rect_filled(
            rect.translate(vec2(0.0, 1.5)),
            CornerRadius::same(3),
            Color32::from_black_alpha(38),
        );
    }
    painter.rect_filled(rect, CornerRadius::same(2), fill);

    // Subtle folded bottom-right corner
    let fold = (rect.width().min(rect.height()) * 0.27).clamp(3.5, 7.0);
    painter.add(egui::Shape::convex_polygon(
        vec![
            pos2(rect.right() - fold, rect.bottom()),
            pos2(rect.right(), rect.bottom() - fold),
            pos2(rect.right() - fold, rect.bottom() - fold),
        ],
        fold_col,
        Stroke::NONE,
    ));

    painter.rect_stroke(
        rect,
        CornerRadius::same(2),
        Stroke::new(if open { 1.8 } else if hovered { 1.4 } else { 1.0 }, border_col),
        StrokeKind::Inside,
    );

    // Three clean horizontal note lines
    let w = rect.width();
    let h = rect.height();
    let lx0 = rect.left() + w * 0.20;
    let lx1 = rect.left() + w * 0.80;
    let lx1_short = rect.left() + w * 0.58;
    let line_stroke = Stroke::new((h * 0.075).clamp(1.0, 1.8), line_col);
    painter.line_segment(
        [pos2(lx0, rect.top() + h * 0.30), pos2(lx1, rect.top() + h * 0.30)],
        line_stroke,
    );
    painter.line_segment(
        [pos2(lx0, rect.top() + h * 0.50), pos2(lx1, rect.top() + h * 0.50)],
        line_stroke,
    );
    painter.line_segment(
        [
            pos2(lx0, rect.top() + h * 0.70),
            pos2(lx1_short, rect.top() + h * 0.70),
        ],
        line_stroke,
    );
}

fn note_preview_tooltip(contents: &str) -> String {
    let trimmed = contents.trim();
    if trimmed.chars().count() <= 160 {
        trimmed.to_string()
    } else {
        let mut s: String = trimmed.chars().take(157).collect();
        s.push('…');
        s
    }
}

fn text_note_popup_frame(palette: &AppPalette) -> egui::Frame {
    let bg = if palette.dark {
        Color32::from_rgb(46, 42, 32)
    } else {
        Color32::from_rgb(255, 252, 232)
    };
    let border = if palette.dark {
        Color32::from_rgb(138, 110, 44)
    } else {
        Color32::from_rgb(218, 184, 72)
    };
    egui::Frame::default()
        .fill(bg)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::same(10))
        .shadow(egui::Shadow {
            offset: [0, 5],
            blur: 14,
            spread: 0,
            color: Color32::from_black_alpha(44),
        })
}

fn paint_interactive_text_notes(
    tab: &mut DocTab,
    ui: &mut egui::Ui,
    palette: &AppPalette,
    tr: Option<&azahar_i18n::Translator>,
    page_rect: Rect,
    page_idx: usize,
    extra_rot: i32,
) {
    let interactive = tab.annotation_tool == AnnotationTool::None
        || tab.annotation_tool == AnnotationTool::TextNote;
    let default_title = tr
        .map(|t| t.t(TextKey::AnnotationNoteTitle))
        .unwrap_or("Text note");
    let copy_label = tr.map(|t| t.t(TextKey::CtxCopy)).unwrap_or("Copy");
    let header_col = if palette.dark {
        Color32::from_rgb(245, 212, 108)
    } else {
        Color32::from_rgb(122, 86, 12)
    };
    let body_col = if palette.dark {
        Color32::from_rgb(242, 238, 224)
    } else {
        Color32::from_rgb(38, 32, 18)
    };

    // 1. Saved PDF `/Subtype /Text` annotations (independent of pending `tab.annotations`!).
    let text_notes = tab.page_text_notes(page_idx);
    for (note_index, note) in text_notes.iter().enumerate() {
        let raw_rect = norm_rect_to_screen(page_rect, note.rect, extra_rot);
        let badge_size = vec2(raw_rect.width().max(16.0), raw_rect.height().max(16.0));
        let badge_rect = Rect::from_center_size(raw_rect.center(), badge_size);
        let hit_rect = Rect::from_center_size(
            badge_rect.center(),
            vec2(badge_size.x.max(20.0), badge_size.y.max(20.0)),
        );
        let id = ui
            .scope_id()
            .with(("pdf_text_note", tab.id, page_idx, note_index));

        if !interactive {
            paint_text_note_badge(ui.painter(), badge_rect, false, false, palette.accent);
            continue;
        }

        let resp = ui.interact(hit_rect, id, Sense::click());
        let popup_id = egui::Popup::default_response_id(&resp);
        let is_open = egui::Popup::is_id_open(ui.ctx(), popup_id);
        let hovered = resp.hovered();
        if hovered {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        paint_text_note_badge(ui.painter(), badge_rect, hovered, is_open, palette.accent);

        let title = note.author.as_deref().unwrap_or(default_title);
        egui::Popup::from_toggle_button_response(&resp)
            .anchor(egui::PopupAnchor::ParentRect(badge_rect))
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .frame(text_note_popup_frame(palette))
            .width(268.0)
            .gap(4.0)
            .show(|ui| {
                ui.horizontal(|ui| {
                    let (icon_r, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
                    paint_icon(ui.painter(), icon_r, Icon::TextNote, header_col);
                    ui.label(rich_semibold(title, 12.5, header_col));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let (cr, cresp) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::click());
                        if cresp.hovered() {
                            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                            ui.painter().rect_filled(cr, CornerRadius::same(4), palette.hover_fill);
                        }
                        paint_icon(ui.painter(), cr.shrink(4.0), Icon::Close, header_col);
                        if cresp.clicked() {
                            egui::Popup::close_id(ui.ctx(), popup_id);
                        }
                    });
                });
                ui.separator();
                egui::ScrollArea::vertical()
                    .id_salt(("pdf_note_scroll", tab.id, page_idx, note_index))
                    .max_height(200.0)
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(rich_regular(&note.contents, 13.0, body_col)).wrap(),
                        );
                    });
                ui.add_space(6.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .small_button(rich_regular(copy_label, 11.5, palette.text))
                        .clicked()
                    {
                        ui.ctx().copy_text(note.contents.clone());
                    }
                });
            });

        if !is_open {
            resp.on_hover_text(note_preview_tooltip(&note.contents));
        }
    }

    // 2. Pending (unsaved) text notes created in this session (viewable, editable, deletable).
    let (page_w_pt, page_h_pt) = tab
        .page_sizes_pt
        .get(page_idx)
        .copied()
        .unwrap_or((612.0, 792.0));
    let dw = (20.0 / page_w_pt.max(1.0)) as f32;
    let dh = (20.0 / page_h_pt.max(1.0)) as f32;

    let mut delete_idx: Option<usize> = None;
    let mut edited: Option<(usize, String)> = None;

    for (annotation_index, annotation) in tab
        .annotations
        .iter()
        .enumerate()
        .filter(|(_, annotation)| annotation.page_idx == page_idx)
    {
        let PendingAnnotationKind::TextNote { point, contents } = &annotation.kind else {
            continue;
        };
        let x0 = point[0].clamp(0.0, (1.0 - dw).max(0.0));
        let y0 = point[1].clamp(0.0, (1.0 - dh).max(0.0));
        let norm = [x0, y0, (x0 + dw).min(1.0), (y0 + dh).min(1.0)];
        let raw_rect = norm_rect_to_screen(page_rect, norm, extra_rot);
        let badge_size = vec2(raw_rect.width().max(16.0), raw_rect.height().max(16.0));
        let badge_rect = Rect::from_center_size(raw_rect.center(), badge_size);
        let hit_rect = Rect::from_center_size(
            badge_rect.center(),
            vec2(badge_size.x.max(20.0), badge_size.y.max(20.0)),
        );
        let id = ui
            .scope_id()
            .with(("pending_note", tab.id, page_idx, annotation_index));

        if !interactive {
            paint_text_note_badge(ui.painter(), badge_rect, false, false, palette.accent);
            continue;
        }

        let resp = ui.interact(hit_rect, id, Sense::click());
        let popup_id = egui::Popup::default_response_id(&resp);
        let is_open = egui::Popup::is_id_open(ui.ctx(), popup_id);
        let hovered = resp.hovered();
        if hovered {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        paint_text_note_badge(ui.painter(), badge_rect, hovered, is_open, palette.accent);

        let mut buf = contents.clone();
        egui::Popup::from_toggle_button_response(&resp)
            .anchor(egui::PopupAnchor::ParentRect(badge_rect))
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .frame(text_note_popup_frame(palette))
            .width(276.0)
            .gap(4.0)
            .show(|ui| {
                ui.horizontal(|ui| {
                    let (icon_r, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
                    paint_icon(ui.painter(), icon_r, Icon::TextNote, header_col);
                    ui.label(rich_semibold(default_title, 12.5, header_col));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let (cr, cresp) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::click());
                        if cresp.hovered() {
                            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                            ui.painter().rect_filled(cr, CornerRadius::same(4), palette.hover_fill);
                        }
                        paint_icon(ui.painter(), cr.shrink(4.0), Icon::Close, header_col);
                        if cresp.clicked() {
                            egui::Popup::close_id(ui.ctx(), popup_id);
                        }
                    });
                });
                ui.separator();
                egui::ScrollArea::vertical()
                    .id_salt(("pending_note_scroll", tab.id, page_idx, annotation_index))
                    .max_height(180.0)
                    .show(ui, |ui| {
                        let te_resp = ui.add(
                            egui::TextEdit::multiline(&mut buf)
                                .desired_width(256.0)
                                .desired_rows(4)
                                .font(font_regular(13.0))
                                .text_color(body_col),
                        );
                        if te_resp.changed() {
                            edited = Some((annotation_index, buf.clone()));
                        }
                    });
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let (dr, dresp) = ui.allocate_exact_size(vec2(24.0, 22.0), Sense::click());
                    if dresp.hovered() {
                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                        ui.painter()
                            .rect_filled(dr, CornerRadius::same(4), palette.status_err.linear_multiply(0.14));
                    }
                    paint_icon(ui.painter(), dr.shrink(4.0), Icon::Trash, palette.status_err);
                    if dresp.clicked() {
                        delete_idx = Some(annotation_index);
                        egui::Popup::close_id(ui.ctx(), popup_id);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .small_button(rich_regular(copy_label, 11.5, palette.text))
                            .clicked()
                        {
                            ui.ctx().copy_text(buf.clone());
                        }
                    });
                });
            });

        if !is_open {
            resp.on_hover_text(note_preview_tooltip(contents));
        }
    }

    if let Some((idx, new_text)) = edited {
        if let Some(PendingAnnotation {
            kind: PendingAnnotationKind::TextNote { contents, .. },
            ..
        }) = tab.annotations.get_mut(idx)
        {
            *contents = new_text;
            tab.changes_saved = false;
        }
    }
    if let Some(idx) = delete_idx {
        tab.remove_pending_annotation(idx);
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
    ui: &mut egui::Ui,
    palette: &AppPalette,
    tr: Option<&azahar_i18n::Translator>,
    rect: Rect,
    key: &CacheKey,
    show_shadow: bool,
    interactive: bool,
    sig_place_mode: bool,
    sig_place_drag: &mut Option<(usize, [f32; 2], [f32; 2])>,
    viewport_w: f32,
    viewport_h: f32,
    actions: &mut ViewportActions,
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

    // 2. Paint pending markup/ink annotations and interactive text selection highlights
    paint_pending_markup_and_ink(tab, ui, palette, rect, page_idx, extra_rot);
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
                actions.open_signatures_sidebar = true;
            }
        }
    }

    let to_norm = |pos: egui::Pos2| -> [f32; 2] {
        let nx = ((pos.x - rect.left()) / rect.width().max(1.0)).clamp(0.0, 1.0);
        let ny = ((pos.y - rect.top()) / rect.height().max(1.0)).clamp(0.0, 1.0);
        unrotate_norm_point([nx, ny], extra_rot)
    };

    // 3.5 Interactive visual signature stamp placement mode
    if sig_place_mode {
        let resp = ui.interact(
            rect,
            ui.scope_id().with(("sig_pick", tab.id, page_idx)),
            Sense::click_and_drag(),
        );
        if resp.hovered() || resp.dragged() {
            ui.ctx().set_cursor_icon(CursorIcon::Crosshair);
        }
        if resp.drag_started_by(egui::PointerButton::Primary) {
            if let Some(pos) = resp.interact_pointer_pos() {
                let p = to_norm(pos);
                *sig_place_drag = Some((page_idx, p, p));
            }
        } else if resp.dragged_by(egui::PointerButton::Primary) {
            if let Some(pos) = resp.interact_pointer_pos() {
                let p = to_norm(pos);
                if let Some((dp, start, _)) = *sig_place_drag {
                    if dp == page_idx {
                        *sig_place_drag = Some((page_idx, start, p));
                    }
                } else {
                    *sig_place_drag = Some((page_idx, p, p));
                }
            }
        } else if resp.drag_stopped() {
            if let Some((dp, a, b)) = *sig_place_drag {
                if dp == page_idx {
                    let nr = [
                        a[0].min(b[0]),
                        a[1].min(b[1]),
                        a[0].max(b[0]),
                        a[1].max(b[1]),
                    ];
                    if let Ok(info) = tab.doc.page_info(page_idx) {
                        let pdf_r = pdf_rect_from_norm(&info, nr);
                        let w = (pdf_r[2] - pdf_r[0]).abs();
                        let h = (pdf_r[3] - pdf_r[1]).abs();
                        let final_r = if w >= 20.0 && h >= 14.0 {
                            pdf_r
                        } else {
                            // Tiny drag -> place default 190x62 pt stamp centered here
                            default_stamp_rect_at(&info, pdf_r[0], pdf_r[1])
                        };
                        actions.picked_sig_rect = Some((page_idx, final_r));
                    }
                    *sig_place_drag = None;
                }
            }
        } else if resp.clicked_by(egui::PointerButton::Primary) {
            if let Some(pos) = resp.interact_pointer_pos() {
                let p = to_norm(pos);
                if let Ok(info) = tab.doc.page_info(page_idx) {
                    let pt_r = pdf_rect_from_norm(&info, [p[0], p[1], p[0], p[1]]);
                    let final_r = default_stamp_rect_at(&info, pt_r[0], pt_r[1]);
                    actions.picked_sig_rect = Some((page_idx, final_r));
                }
            }
        }

        if let Some((dp, a, b)) = *sig_place_drag {
            if dp == page_idx {
                let nr = [
                    a[0].min(b[0]),
                    a[1].min(b[1]),
                    a[0].max(b[0]),
                    a[1].max(b[1]),
                ];
                let sr = norm_rect_to_screen(rect, nr, extra_rot);
                ui.painter().rect_filled(
                    sr,
                    CornerRadius::same(3),
                    palette.accent.linear_multiply(0.20),
                );
                ui.painter().rect_stroke(
                    sr,
                    CornerRadius::same(3),
                    Stroke::new(1.8_f32, palette.accent),
                    StrokeKind::Outside,
                );
                if let Ok(info) = tab.doc.page_info(page_idx) {
                    let pr = pdf_rect_from_norm(&info, nr);
                    let lbl = format!("{:.0} × {:.0} pt", (pr[2] - pr[0]).abs(), (pr[3] - pr[1]).abs());
                    let bpos = pos2(sr.left() + 4.0, (sr.top() - 18.0).max(rect.top() + 2.0));
                    let brect = Rect::from_min_size(bpos, vec2(84.0, 16.0));
                    ui.painter().rect_filled(brect, CornerRadius::same(3), palette.accent);
                    ui.painter().text(
                        brect.center(),
                        Align2::CENTER_CENTER,
                        lbl,
                        font_semibold(10.5),
                        Color32::WHITE,
                    );
                }
            }
        }
        return;
    }

    // 3.8 Clickable `/Link` annotations (internal pages & external URIs)
    if let Some(tr) = tr {
        let links = tab.page_links(page_idx);
        let mut jump_to_page: Option<usize> = None;
        for (li, link) in links.iter().enumerate() {
            let srect = norm_rect_to_screen(rect, link.rect, extra_rot);
            if srect.width() < 4.0 || srect.height() < 4.0 {
                continue;
            }
            let lresp = ui.interact(
                srect,
                ui.scope_id().with(("link_annot", tab.id, page_idx, li)),
                Sense::click(),
            );
            if lresp.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                ui.painter().rect_filled(
                    srect,
                    CornerRadius::same(2),
                    palette.accent.linear_multiply(0.12),
                );
                ui.painter().line_segment(
                    [
                        pos2(srect.left(), srect.bottom()),
                        pos2(srect.right(), srect.bottom()),
                    ],
                    Stroke::new(1.2_f32, palette.accent.linear_multiply(0.8)),
                );
            }
            let tip = match &link.target {
                LinkTarget::Page(p) => {
                    tr.t_fmt(TextKey::LinkGoToPage, &[("page", &(p + 1).to_string())])
                }
                LinkTarget::Uri(url) => tr.t_fmt(TextKey::LinkOpenExternal, &[("url", url)]),
            };
            if lresp.on_hover_text(tip).clicked() {
                match &link.target {
                    LinkTarget::Page(p) => jump_to_page = Some(*p),
                    LinkTarget::Uri(url) => actions.open_link = Some(url.clone()),
                }
            }
        }
        if let Some(p) = jump_to_page {
            tab.jump_to_page(p);
        }
    }

    // 4. Annotation tools take pointer input before text selection.
    // Assigned by whichever tool branch handles the pointer below.
    #[allow(clippy::needless_late_init)]
    let ctx_resp: Option<egui::Response>;
    let hit_tol = 6.0 / rect.width().max(1.0);
    if tab.annotation_tool == AnnotationTool::Ink {
        let resp = ui.interact(
            rect,
            ui.scope_id().with(("ink_annotation", tab.id, page_idx)),
            Sense::click_and_drag(),
        );
        if resp.hovered() || resp.dragged() {
            ui.ctx().set_cursor_icon(CursorIcon::Crosshair);
        }
        if let Some(pos) = resp.interact_pointer_pos() {
            let point = to_norm(pos);
            if resp.drag_started_by(egui::PointerButton::Primary) {
                let color = tab.annotation_color;
                tab.add_annotation(
                    PendingAnnotation::new(
                        page_idx,
                        PendingAnnotationKind::Ink {
                            points: vec![point],
                        },
                    )
                    .with_color(color),
                );
            } else if resp.dragged_by(egui::PointerButton::Primary) {
                if let Some(PendingAnnotation {
                    kind: PendingAnnotationKind::Ink { points },
                    ..
                }) = tab
                    .annotations
                    .iter_mut()
                    .rev()
                    .find(|annotation| annotation.page_idx == page_idx)
                {
                    if let Some(last) = points.last() {
                        if (last[0] - point[0]).abs() + (last[1] - point[1]).abs() > 0.002 {
                            points.push(point);
                        }
                    }
                }
            }
        }
        if resp.drag_stopped_by(egui::PointerButton::Primary) {
            let remove_single_point = tab
                .annotations
                .iter()
                .rposition(|annotation| {
                    annotation.page_idx == page_idx
                        && matches!(&annotation.kind, PendingAnnotationKind::Ink { points } if points.len() < 2)
                });
            if let Some(index) = remove_single_point {
                tab.remove_pending_annotation(index);
            }
        }
        ctx_resp = Some(resp);
    } else if tab.annotation_tool == AnnotationTool::TextNote {
        let resp = ui.interact(
            rect,
            ui.scope_id().with(("text_note", tab.id, page_idx)),
            Sense::click(),
        );
        if resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::Crosshair);
        }
        if resp.clicked_by(egui::PointerButton::Primary) {
            if let Some(pos) = resp.interact_pointer_pos() {
                let point = to_norm(pos);
                actions.note_draft = Some(NoteDraft {
                    tab_id: tab.id,
                    page_idx,
                    target: DraftTarget::TextNote {
                        point: [point[0].min(0.965), point[1].min(0.965)],
                    },
                    contents: String::new(),
                });
            }
        }
        ctx_resp = Some(resp);
    } else if tab.annotation_tool.is_drag_shape() {
        let resp = ui.interact(
            rect,
            ui.scope_id().with(("shape_tool", tab.id, page_idx)),
            Sense::click_and_drag(),
        );
        if resp.hovered() || resp.dragged() {
            let icon = if tab.annotation_tool == AnnotationTool::ZoomArea {
                CursorIcon::ZoomIn
            } else {
                CursorIcon::Crosshair
            };
            ui.ctx().set_cursor_icon(icon);
        }
        let mut finished: Option<([f32; 2], [f32; 2])> = None;
        if let Some(pos) = resp.interact_pointer_pos() {
            let p = to_norm(pos);
            if resp.drag_started_by(egui::PointerButton::Primary) {
                tab.shape_drag = Some((page_idx, p, p));
            } else if resp.dragged_by(egui::PointerButton::Primary) {
                if let Some((dp, start, _)) = tab.shape_drag {
                    if dp == page_idx {
                        tab.shape_drag = Some((page_idx, start, p));
                    }
                }
            } else if resp.clicked_by(egui::PointerButton::Primary) {
                finished = Some((p, p));
            }
        }
        if resp.drag_stopped_by(egui::PointerButton::Primary) {
            if let Some((dp, a, b)) = tab.shape_drag.take() {
                if dp == page_idx {
                    finished = Some((a, b));
                }
            }
        }
        if let Some((a, b)) = finished {
            finish_shape_tool(
                tab, tr, page_idx, a, b, rect, extra_rot, viewport_w, viewport_h, actions,
            );
        }
        ctx_resp = Some(resp);
    } else {
        // Selection mode (text or hand): pending annotations can be picked, moved, edited.
        let sense = if tab.hand_tool {
            Sense::click()
        } else {
            Sense::click_and_drag()
        };
        let id_salt = if tab.hand_tool { "ctx_hand" } else { "text_sel" };
        let resp = ui.interact(rect, ui.scope_id().with((id_salt, tab.id, page_idx)), sense);
        let hover_hit = resp
            .hover_pos()
            .and_then(|pos| hit_pending_annotation(tab, page_idx, to_norm(pos), hit_tol));
        if tab.move_drag.is_some() {
            ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
        } else if hover_hit.is_some() {
            ui.ctx().set_cursor_icon(CursorIcon::Grab);
        } else if !tab.hand_tool && (resp.hovered() || resp.dragged()) {
            ui.ctx().set_cursor_icon(CursorIcon::Text);
        }
        let press_hit = resp
            .interact_pointer_pos()
            .and_then(|pos| hit_pending_annotation(tab, page_idx, to_norm(pos), hit_tol));

        if resp.secondary_clicked() {
            let hit = resp.interact_pointer_pos().and_then(|pos| {
                let p = to_norm(pos);
                if let Some(i) = hit_pending_annotation(tab, page_idx, p, hit_tol) {
                    tab.selected_annotation = Some(i);
                    return Some(ContextHit::Pending(i));
                }
                hit_existing_annotation(tab, page_idx, p)
                    .map(|obj| ContextHit::Existing(page_idx, obj))
            });
            ui.ctx()
                .data_mut(|d| d.insert_temp(ui.scope_id().with("ctx_hit"), hit));
        }

        if resp.double_clicked() {
            if let Some(i) = press_hit {
                if matches!(
                    tab.annotations[i].kind,
                    PendingAnnotationKind::FreeText { .. }
                ) {
                    let text = match &tab.annotations[i].kind {
                        PendingAnnotationKind::FreeText { text, .. } => text.clone(),
                        _ => String::new(),
                    };
                    actions.note_draft = Some(NoteDraft {
                        tab_id: tab.id,
                        page_idx,
                        target: DraftTarget::EditFreeText { index: i },
                        contents: text,
                    });
                }
            } else if !tab.hand_tool {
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
            }
        } else if resp.drag_started_by(egui::PointerButton::Primary) {
            if let Some(pos) = resp.interact_pointer_pos() {
                let pt_norm = to_norm(pos);
                if let Some(i) = press_hit {
                    tab.selected_annotation = Some(i);
                    tab.move_drag = Some(pt_norm);
                    tab.selection = None;
                } else {
                    tab.selected_annotation = None;
                    tab.selection = Some(TextSelection {
                        page_idx,
                        anchor_norm: pt_norm,
                        rects: Vec::new(),
                        text: String::new(),
                        dragging: true,
                    });
                }
            }
        } else if resp.dragged_by(egui::PointerButton::Primary) {
            if let Some(pos) = resp.interact_pointer_pos() {
                let pt_norm = to_norm(pos);
                if let (Some(last), Some(sel)) = (tab.move_drag, tab.selected_annotation) {
                    if let Some(annotation) = tab.annotations.get_mut(sel) {
                        annotation.translate(pt_norm[0] - last[0], pt_norm[1] - last[1]);
                    }
                    tab.move_drag = Some(pt_norm);
                    tab.changes_saved = false;
                } else {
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
            }
        } else if resp.drag_stopped() {
            if tab.move_drag.take().is_none() {
                if let Some(ref mut sel) = tab.selection {
                    sel.dragging = false;
                    if sel.text.is_empty() {
                        tab.selection = None;
                    }
                }
            }
        } else if resp.clicked_by(egui::PointerButton::Primary) {
            tab.selection = None;
            tab.selected_annotation = press_hit;
        }
        ctx_resp = Some(resp);
    }

    if let (Some(resp), Some(tr)) = (&ctx_resp, tr) {
        let label = tr.t_fmt(
            TextKey::PageAccessibleLabel,
            &[
                ("page", &(page_idx + 1).to_string()),
                ("total", &tab.page_count.to_string()),
            ],
        );
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Document, true, label.clone()));
    }

    let forms_interactive = tab.annotation_tool == AnnotationTool::None && !tab.hand_tool;
    paint_form_fields(
        tab,
        ui,
        palette,
        rect,
        page_idx,
        extra_rot,
        forms_interactive,
    );
    paint_interactive_text_notes(tab, ui, palette, tr, rect, page_idx, extra_rot);

    // 5. Right-click context menu on page
    if let (Some(resp), Some(tr)) = (ctx_resp, tr) {
        let hit_id = ui.scope_id().with("ctx_hit");
        resp.context_menu(|ui| {
            let hit: Option<ContextHit> = ui.ctx().data(|d| d.get_temp(hit_id)).flatten();
            if let Some(hit) = hit {
                let label = tr.t(TextKey::AnnotationDelete);
                if ui.button(label).clicked() {
                    match hit {
                        ContextHit::Pending(i) => tab.remove_pending_annotation(i),
                        ContextHit::Existing(page, obj) => {
                            actions.delete_existing = Some((page, obj));
                        }
                    }
                    ui.close();
                }
                ui.separator();
            }
            let has_sel = tab.selected_text().is_some();
            if ui
                .add_enabled(has_sel, egui::Button::new(tr.t(TextKey::CtxCopy)))
                .clicked()
            {
                actions.copy_selection = true;
                ui.close();
            }
            if ui.button(tr.t(TextKey::CtxSelectAll)).clicked() {
                tab.select_all_on_page(page_idx);
                ui.close();
            }
            if has_sel && ui.button(tr.t(TextKey::CtxSearchSelection)).clicked() {
                if let Some(sel) = tab.selected_text().map(str::to_owned) {
                    tab.search_open = true;
                    tab.search_focus_req = true;
                    tab.search_query = sel.chars().take(80).collect();
                    tab.run_search();
                }
                ui.close();
            }
            ui.separator();
            if ui.button(tr.t(TextKey::CtxRotateLeft)).clicked() {
                tab.rotate_left();
                ui.close();
            }
            if ui.button(tr.t(TextKey::CtxRotateRight)).clicked() {
                tab.rotate_right();
                ui.close();
            }
            if ui.button(tr.t(TextKey::CtxFitWidth)).clicked() {
                actions.fit_width_avail = Some(viewport_w);
                ui.close();
            }
            if ui.button(tr.t(TextKey::CtxFitPage)).clicked() {
                actions.fit_page_avail = Some((viewport_w, viewport_h));
                ui.close();
            }
            ui.separator();
            if ui.button(tr.t(TextKey::CtxCopyPageImage)).clicked() {
                actions.snapshot = Some((page_idx, [0.0, 0.0, 1.0, 1.0]));
                ui.close();
            }
            if ui.button(tr.t(TextKey::CtxExportPagePng)).clicked() {
                actions.export_page = Some(page_idx);
                ui.close();
            }
            if ui.button(tr.t(TextKey::CtxPrint)).clicked() {
                actions.print_doc = true;
                ui.close();
            }
        });
    }
}

#[derive(Debug, Clone, Copy)]
enum ContextHit {
    Pending(usize),
    Existing(usize, ObjRef),
}

/// Topmost pending annotation (except sticky notes, which have their own badge) under `p`.
fn hit_pending_annotation(tab: &DocTab, page_idx: usize, p: [f32; 2], tol: f32) -> Option<usize> {
    tab.annotations
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, a)| {
            a.page_idx == page_idx && !matches!(a.kind, PendingAnnotationKind::TextNote { .. })
        })
        .find(|(_, a)| {
            a.bounds().is_some_and(|b| {
                p[0] >= b[0] - tol && p[0] <= b[2] + tol && p[1] >= b[1] - tol && p[1] <= b[3] + tol
            })
        })
        .map(|(i, _)| i)
}

/// Smallest removable annotation stored in the file under `p`.
fn hit_existing_annotation(tab: &mut DocTab, page_idx: usize, p: [f32; 2]) -> Option<ObjRef> {
    tab.existing_annotations()
        .iter()
        .filter(|a| a.page_index == page_idx)
        .filter_map(|a| Some((a.obj_ref?, a.rect?)))
        .filter(|(_, r)| p[0] >= r[0] && p[0] <= r[2] && p[1] >= r[1] && p[1] <= r[3])
        .min_by(|(_, a), (_, b)| {
            let area = |r: &[f32; 4]| (r[2] - r[0]) * (r[3] - r[1]);
            area(a).total_cmp(&area(b))
        })
        .map(|(obj, _)| obj)
}

/// Complete a drag (or click, when `a == b`) of a rectangle-based tool.
#[allow(clippy::too_many_arguments)]
fn finish_shape_tool(
    tab: &mut DocTab,
    tr: Option<&azahar_i18n::Translator>,
    page_idx: usize,
    a: [f32; 2],
    b: [f32; 2],
    page_rect: Rect,
    extra_rot: i32,
    viewport_w: f32,
    viewport_h: f32,
    actions: &mut ViewportActions,
) {
    let (base_w, base_h) = tab
        .page_sizes_pt
        .get(page_idx)
        .copied()
        .unwrap_or((612.0, 792.0));
    let (base_w, base_h) = (base_w.max(1.0) as f32, base_h.max(1.0) as f32);
    let nr = norm_rect_from_points(a, b);
    let w_pt = (nr[2] - nr[0]) * base_w;
    let h_pt = (nr[3] - nr[1]) * base_h;
    let tiny = w_pt < 6.0 && h_pt < 6.0;
    // Box of `w`×`h` points with its top-left corner at `a`, kept on the page.
    let box_at = |w: f32, h: f32, centered: bool| -> [f32; 4] {
        let dw = (w / base_w).min(1.0);
        let dh = (h / base_h).min(1.0);
        let (x, y) = if centered {
            (a[0] - dw / 2.0, a[1] - dh / 2.0)
        } else {
            (a[0], a[1])
        };
        let x = x.clamp(0.0, 1.0 - dw);
        let y = y.clamp(0.0, 1.0 - dh);
        [x, y, x + dw, y + dh]
    };
    let color = tab.annotation_color;
    match tab.annotation_tool {
        AnnotationTool::Rect => {
            if w_pt >= 4.0 && h_pt >= 4.0 {
                tab.add_annotation(
                    PendingAnnotation::new(page_idx, PendingAnnotationKind::Square { rect: nr })
                        .with_color(color),
                );
            }
        }
        AnnotationTool::Arrow => {
            if w_pt.hypot(h_pt) >= 8.0 {
                tab.add_annotation(
                    PendingAnnotation::new(
                        page_idx,
                        PendingAnnotationKind::Arrow { start: a, end: b },
                    )
                    .with_color(color),
                );
            }
        }
        AnnotationTool::FreeText => {
            let rect = if tiny || w_pt < 24.0 || h_pt < 14.0 {
                box_at(180.0, 36.0, false)
            } else {
                nr
            };
            actions.note_draft = Some(NoteDraft {
                tab_id: tab.id,
                page_idx,
                target: DraftTarget::FreeText { rect },
                contents: String::new(),
            });
            tab.annotation_tool = AnnotationTool::None;
        }
        AnnotationTool::Stamp(kind) => {
            let rect = if tiny || w_pt < 30.0 || h_pt < 14.0 {
                box_at(150.0, 46.0, true)
            } else {
                nr
            };
            let label = tr
                .map(|t| t.t(kind.text_key()).to_uppercase())
                .unwrap_or_else(|| kind.pdf_name().to_uppercase());
            let date = chrono::Local::now().format("%d/%m/%Y").to_string();
            tab.add_annotation(PendingAnnotation::new(
                page_idx,
                PendingAnnotationKind::Stamp {
                    rect,
                    stamp: kind,
                    label,
                    date,
                },
            ));
            tab.selected_annotation = Some(tab.annotations.len() - 1);
            tab.annotation_tool = AnnotationTool::None;
        }
        AnnotationTool::Snapshot => {
            let area = if tiny {
                [0.0, 0.0, 1.0, 1.0]
            } else {
                rotate_norm_rect(nr, extra_rot)
            };
            actions.snapshot = Some((page_idx, area));
            tab.annotation_tool = AnnotationTool::None;
        }
        AnnotationTool::ZoomArea => {
            let shown = rotate_norm_rect(nr, extra_rot);
            let sw = (shown[2] - shown[0]) * page_rect.width();
            let sh = (shown[3] - shown[1]) * page_rect.height();
            let factor = if sw < 8.0 || sh < 8.0 {
                1.25
            } else {
                (0.95 * viewport_w / sw).min(0.95 * viewport_h / sh)
            };
            let new_zoom = ((tab.zoom_pct as f32 * factor).round() as u32).clamp(25, 400);
            tab.set_zoom(new_zoom);
            tab.pending_scroll_to_point = Some((
                page_idx,
                [(shown[0] + shown[2]) / 2.0, (shown[1] + shown[3]) / 2.0],
            ));
        }
        _ => {}
    }
}

struct FormVisualColors {
    paper: Color32,
    bg: Color32,
    border: Color32,
    border_hover: Color32,
    border_focus: Color32,
    fg: Color32,
    mark: Color32,
    sel_bg: Color32,
    hover_bg: Color32,
}

fn rgb_f32_to_color32(rgb: [f32; 3]) -> Color32 {
    Color32::from_rgb(
        (rgb[0].clamp(0.0, 1.0) * 255.0).round() as u8,
        (rgb[1].clamp(0.0, 1.0) * 255.0).round() as u8,
        (rgb[2].clamp(0.0, 1.0) * 255.0).round() as u8,
    )
}

fn adapt_form_colors(
    mode: ReadingMode,
    palette: &AppPalette,
    bg_rgb: Option<[f32; 3]>,
    border_rgb: Option<[f32; 3]>,
    text_rgb: Option<[f32; 3]>,
) -> FormVisualColors {
    let paper = mode.paper_color();
    if mode == ReadingMode::Night {
        let bg = Color32::from_rgb(40, 44, 52);
        let border = Color32::from_rgb(92, 104, 118);
        let fg = Color32::from_rgb(232, 237, 243);
        let mark = palette.accent;
        return FormVisualColors {
            paper,
            bg,
            border,
            border_hover: blend_opaque(border, palette.accent, 0.55),
            border_focus: palette.accent,
            fg,
            mark,
            sel_bg: blend_opaque(bg, palette.accent, 0.30),
            hover_bg: blend_opaque(bg, palette.accent, 0.14),
        };
    }

    let raw_bg = bg_rgb.map(rgb_f32_to_color32).unwrap_or(Color32::WHITE);
    let bg = if mode == ReadingMode::Day {
        raw_bg
    } else {
        // Tint field background gently to match EyeProtection / Parchment paper.
        Color32::from_rgb(
            ((raw_bg.r() as u16 * paper.r() as u16) / 255) as u8,
            ((raw_bg.g() as u16 * paper.g() as u16) / 255) as u8,
            ((raw_bg.b() as u16 * paper.b() as u16) / 255) as u8,
        )
    };
    let border = border_rgb
        .map(rgb_f32_to_color32)
        .unwrap_or(Color32::from_rgb(156, 174, 188));
    let fg = text_rgb
        .map(rgb_f32_to_color32)
        .unwrap_or(Color32::from_rgb(23, 46, 72));
    // Prefer the widget's own saturated border color for checkmarks/radio dots (matches PDF style).
    let mark = border_rgb
        .filter(|[r, g, b]| {
            let max = r.max(*g).max(*b);
            let min = r.min(*g).min(*b);
            max - min > 0.12
        })
        .map(rgb_f32_to_color32)
        .unwrap_or(palette.accent);

    FormVisualColors {
        paper,
        bg,
        border,
        border_hover: blend_opaque(border, palette.accent, 0.55),
        border_focus: palette.accent,
        fg,
        mark,
        sel_bg: blend_opaque(bg, palette.accent, 0.16),
        hover_bg: blend_opaque(bg, palette.accent, 0.08),
    }
}

fn paint_chevron(painter: &egui::Painter, center: egui::Pos2, half_w: f32, open: bool, color: Color32) {
    let hw = half_w.clamp(3.0, 6.0);
    let hh = hw * 0.55;
    let stroke = Stroke::new((hw * 0.34).clamp(1.25, 2.0), color);
    let pts = if open {
        [
            pos2(center.x - hw, center.y + hh),
            pos2(center.x, center.y - hh),
            pos2(center.x + hw, center.y + hh),
        ]
    } else {
        [
            pos2(center.x - hw, center.y - hh),
            pos2(center.x, center.y + hh),
            pos2(center.x + hw, center.y - hh),
        ]
    };
    painter.line_segment([pts[0], pts[1]], stroke);
    painter.line_segment([pts[1], pts[2]], stroke);
}

fn paint_checkmark(painter: &egui::Painter, rect: Rect, color: Color32) {
    let w = rect.width();
    let h = rect.height();
    let p0 = pos2(rect.left() + w * 0.21, rect.top() + h * 0.53);
    let p1 = pos2(rect.left() + w * 0.42, rect.top() + h * 0.74);
    let p2 = pos2(rect.left() + w * 0.80, rect.top() + h * 0.27);
    let stroke_w = (w.min(h) * 0.14).clamp(1.5, 3.2);
    let stroke = Stroke::new(stroke_w, color);
    painter.line_segment([p0, p1], stroke);
    painter.line_segment([p1, p2], stroke);
}

fn paint_form_fields(
    tab: &mut DocTab,
    ui: &mut egui::Ui,
    palette: &AppPalette,
    page_rect: Rect,
    page_idx: usize,
    extra_rot: i32,
    interactive: bool,
) {
    if tab.form_fields.is_empty() {
        return;
    }
    let (page_w_pt, page_h_pt) = tab.page_size_pt(page_idx);
    let px_per_pt = (page_rect.height() / (page_h_pt as f32).max(1.0))
        .min(page_rect.width() / (page_w_pt as f32).max(1.0))
        .max(0.25);
    let reading_mode = tab.reading_mode;
    let field_count = tab.form_fields.len();

    for field_idx in 0..field_count {
        let kind = tab.form_fields[field_idx].kind.clone();
        let label = tab.form_fields[field_idx].display_label().to_string();
        let field_ref = tab.form_fields[field_idx].object_ref;
        let field_font_size_pt = tab.form_fields[field_idx].font_size_pt;
        let field_text_color = tab.form_fields[field_idx].text_color;
        let field_alignment = tab.form_fields[field_idx].alignment;
        let widgets = tab.form_fields[field_idx].widgets.clone();

        for (widget_idx, widget) in widgets.iter().enumerate() {
            if widget.page_idx != page_idx {
                continue;
            }
            let rect = norm_rect_to_screen(page_rect, widget.rect, extra_rot);
            if rect.width() < 5.0 || rect.height() < 5.0 {
                continue;
            }

            let colors = adapt_form_colors(
                reading_mode,
                palette,
                widget.bg_color,
                widget.border_color,
                field_text_color,
            );
            let border_w = if widget.border_width_pt > 0.0 {
                (widget.border_width_pt * px_per_pt).clamp(0.85, 2.2)
            } else {
                1.0
            };
            let is_listbox = tab.form_fields[field_idx].widget_is_listbox(widget);
            let mut value = tab.form_fields[field_idx].value.clone();

            let changed = match (&kind, &mut value) {
                (
                    FormFieldKind::Text {
                        multiline,
                        password,
                        max_len,
                    },
                    FormFieldValue::Text(text),
                ) => {
                    let base_pt = field_font_size_pt.unwrap_or_else(|| {
                        if *multiline {
                            10.0
                        } else {
                            (widget.size_pt[1] * 0.45).clamp(8.5, 13.0)
                        }
                    });
                    let font_px = if *multiline {
                        (base_pt * px_per_pt).clamp(8.0, 28.0)
                    } else {
                        (base_pt * px_per_pt).clamp(8.0, (rect.height() * 0.72).max(8.0))
                    };
                    let edit_id = ui
                        .scope_id()
                        .with(("form_text", tab.id, field_ref, widget_idx));
                    let has_focus = interactive && ui.memory(|m| m.has_focus(edit_id));
                    let hovered = interactive && ui.rect_contains_pointer(rect);
                    let border_stroke = if has_focus {
                        Stroke::new(1.5_f32.max(border_w), colors.border_focus)
                    } else if hovered {
                        Stroke::new(border_w, colors.border_hover)
                    } else {
                        Stroke::new(border_w, colors.border)
                    };

                    // Opaque backing covers the stale static PDF `/AP` text completely.
                    ui.painter()
                        .rect_filled(rect.expand(0.5), CornerRadius::same(1), colors.bg);
                    ui.painter().rect_stroke(
                        rect,
                        CornerRadius::same(1),
                        border_stroke,
                        StrokeKind::Inside,
                    );

                    if !interactive {
                        let pad_x = (4.0 * px_per_pt).clamp(3.0, 9.0);
                        let display = if *password {
                            "•".repeat(text.chars().count())
                        } else {
                            text.clone()
                        };
                        let clip = rect.shrink(1.5).intersect(ui.clip_rect());
                        let painter = ui.painter().with_clip_rect(clip);
                        if *multiline {
                            let pad_y = (3.0 * px_per_pt).clamp(2.0, 6.0);
                            painter.text(
                                pos2(rect.left() + pad_x, rect.top() + pad_y),
                                Align2::LEFT_TOP,
                                display,
                                font_regular(font_px),
                                colors.fg,
                            );
                        } else {
                            let galley = layout_single_line_ellipsis(
                                ui,
                                display,
                                font_regular(font_px),
                                colors.fg,
                                (rect.width() - pad_x * 2.0).max(8.0),
                            );
                            let tx = match field_alignment {
                                1 => rect.center().x - galley.size().x * 0.5,
                                2 => rect.right() - pad_x - galley.size().x,
                                _ => rect.left() + pad_x,
                            };
                            let ty = rect.center().y - galley.size().y * 0.5;
                            painter.galley(pos2(tx, ty), galley, colors.fg);
                        }
                        false
                    } else {
                        let bg_resp = ui.interact(
                            rect,
                            ui.scope_id()
                                .with(("form_text_bg", tab.id, field_ref, widget_idx)),
                            Sense::click(),
                        );
                        if bg_resp.hovered() {
                            ui.ctx().set_cursor_icon(CursorIcon::Text);
                        }
                        if bg_resp.clicked() {
                            ui.memory_mut(|m| m.request_focus(edit_id));
                        }

                        let h_align = match field_alignment {
                            1 => egui::Align::Center,
                            2 => egui::Align::Max,
                            _ => egui::Align::Min,
                        };
                        let pad_x = (4.0 * px_per_pt).clamp(3.0, 9.0);
                        let mut changed = false;

                        if *multiline {
                            let pad_y = (3.0 * px_per_pt).clamp(2.0, 6.0);
                            let inner = Rect::from_min_max(
                                pos2(rect.left() + pad_x, rect.top() + pad_y),
                                pos2(
                                    (rect.right() - pad_x).max(rect.left() + pad_x + 4.0),
                                    (rect.bottom() - pad_y).max(rect.top() + pad_y + 4.0),
                                ),
                            );
                            ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
                                ui.set_clip_rect(inner.intersect(ui.clip_rect()));
                                egui::ScrollArea::vertical()
                                    .id_salt(("form_ml_scroll", tab.id, field_ref, widget_idx))
                                    .max_height(inner.height())
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        let mut te = egui::TextEdit::multiline(text)
                                            .id(edit_id)
                                            .frame(egui::Frame::NONE)
                                            .font(font_regular(font_px))
                                            .text_color(colors.fg)
                                            .align(Align2([h_align, egui::Align::Min]))
                                            .desired_width(inner.width())
                                            .desired_rows(
                                                ((inner.height() / (font_px * 1.25)).floor() as usize)
                                                    .max(2),
                                            )
                                            .password(*password);
                                        if let Some(limit) = *max_len {
                                            te = te.char_limit(limit);
                                        }
                                        let resp = ui.add(te);
                                        if resp.changed() {
                                            changed = true;
                                        }
                                    });
                            });
                        } else {
                            let line_h = (font_px * 1.38).min((rect.height() - 2.0).max(10.0));
                            let text_rect = Rect::from_min_max(
                                pos2(rect.left() + pad_x, rect.center().y - line_h * 0.5),
                                pos2(
                                    (rect.right() - pad_x).max(rect.left() + pad_x + 4.0),
                                    rect.center().y + line_h * 0.5,
                                ),
                            );
                            ui.scope_builder(egui::UiBuilder::new().max_rect(text_rect), |ui| {
                                ui.set_clip_rect(rect.shrink(1.0).intersect(ui.clip_rect()));
                                ui.spacing_mut().interact_size.y = text_rect.height();
                                let mut te = egui::TextEdit::singleline(text)
                                    .id(edit_id)
                                    .frame(egui::Frame::NONE)
                                    .font(font_regular(font_px))
                                    .text_color(colors.fg)
                                    .align(Align2([h_align, egui::Align::Center]))
                                    .desired_width(text_rect.width())
                                    .password(*password);
                                if let Some(limit) = *max_len {
                                    te = te.char_limit(limit);
                                }
                                let resp = ui.add(te);
                                if resp.changed() {
                                    changed = true;
                                }
                            });
                        }

                        if let Some(limit) = max_len {
                            if text.chars().count() > *limit {
                                *text = text.chars().take(*limit).collect();
                                changed = true;
                            }
                        }
                        changed
                    }
                }
                (FormFieldKind::CheckBox, FormFieldValue::CheckBox(checked)) => {
                    let cb_id = ui
                        .scope_id()
                        .with(("form_cb", tab.id, field_ref, widget_idx));
                    let resp = if interactive {
                        Some(ui.interact(rect, cb_id, Sense::click()))
                    } else {
                        None
                    };
                    let hovered = resp.as_ref().is_some_and(|r| r.hovered());
                    let focused = resp.as_ref().is_some_and(|r| r.has_focus());
                    if hovered {
                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                    }
                    let mut toggled = resp.as_ref().is_some_and(|r| r.clicked());
                    if focused
                        && ui.input(|i| {
                            i.key_pressed(egui::Key::Space) || i.key_pressed(egui::Key::Enter)
                        })
                    {
                        toggled = true;
                    }
                    if toggled {
                        *checked = !*checked;
                    }

                    // Erase the static PDF checkbox & checkmark behind this widget.
                    ui.painter()
                        .rect_filled(rect.expand(0.75), CornerRadius::same(2), colors.paper);
                    let box_fill = if hovered { colors.hover_bg } else { colors.bg };
                    let box_stroke = if focused {
                        Stroke::new(1.6_f32.max(border_w), colors.border_focus)
                    } else if hovered {
                        Stroke::new(border_w.max(1.2), colors.border_hover)
                    } else {
                        Stroke::new(border_w.max(1.0), colors.border)
                    };
                    ui.painter()
                        .rect_filled(rect, CornerRadius::same(2), box_fill);
                    ui.painter().rect_stroke(
                        rect,
                        CornerRadius::same(2),
                        box_stroke,
                        StrokeKind::Inside,
                    );
                    if *checked {
                        paint_checkmark(ui.painter(), rect, colors.mark);
                    }
                    if let Some(r) = resp {
                        r.on_hover_text(&label);
                    }
                    toggled
                }
                (
                    FormFieldKind::Radio { no_toggle_to_off },
                    FormFieldValue::Radio(selected),
                ) => {
                    let rb_id = ui
                        .scope_id()
                        .with(("form_rb", tab.id, field_ref, widget_idx));
                    let resp = if interactive {
                        Some(ui.interact(rect, rb_id, Sense::click()))
                    } else {
                        None
                    };
                    let hovered = resp.as_ref().is_some_and(|r| r.hovered());
                    let focused = resp.as_ref().is_some_and(|r| r.has_focus());
                    if hovered {
                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                    }
                    let mut activated = resp.as_ref().is_some_and(|r| r.clicked());
                    if focused
                        && ui.input(|i| {
                            i.key_pressed(egui::Key::Space) || i.key_pressed(egui::Key::Enter)
                        })
                    {
                        activated = true;
                    }
                    let was_selected = selected.as_deref() == Some(&widget.export_value);
                    let mut changed = false;
                    if activated {
                        if was_selected && !*no_toggle_to_off {
                            *selected = None;
                            changed = true;
                        } else if !was_selected {
                            *selected = Some(widget.export_value.clone());
                            changed = true;
                        }
                    }
                    let is_selected = selected.as_deref() == Some(&widget.export_value);

                    // Erase the static PDF radio circle/dot behind this widget.
                    ui.painter()
                        .rect_filled(rect.expand(0.75), CornerRadius::same(2), colors.paper);
                    let center = rect.center();
                    let radius = (rect.width().min(rect.height()) * 0.44).max(3.5);
                    let fill = if hovered { colors.hover_bg } else { colors.bg };
                    let stroke = if focused {
                        Stroke::new(1.6_f32.max(border_w), colors.border_focus)
                    } else if hovered {
                        Stroke::new(border_w.max(1.2), colors.border_hover)
                    } else {
                        Stroke::new(border_w.max(1.0), colors.border)
                    };
                    ui.painter().circle_filled(center, radius, fill);
                    ui.painter().circle_stroke(center, radius, stroke);
                    if is_selected {
                        ui.painter()
                            .circle_filled(center, (radius * 0.48).max(2.0), colors.mark);
                    }
                    if let Some(r) = resp {
                        r.on_hover_text(&label);
                    }
                    changed
                }
                (
                    FormFieldKind::Choice {
                        options,
                        editable,
                        multi_select,
                        ..
                    },
                    FormFieldValue::Choice(selected),
                ) => {
                    let base_pt = field_font_size_pt.unwrap_or(10.5);
                    let font_px = if is_listbox {
                        (base_pt * px_per_pt).clamp(8.5, 22.0)
                    } else {
                        (base_pt * px_per_pt).clamp(8.5, (rect.height() * 0.68).max(8.5))
                    };

                    if is_listbox && !options.is_empty() {
                        // Scrollable multi-row ListBox covering the entire widget rect.
                        let hovered = interactive && ui.rect_contains_pointer(rect);
                        let border_stroke = if hovered {
                            Stroke::new(border_w, colors.border_hover)
                        } else {
                            Stroke::new(border_w, colors.border)
                        };
                        ui.painter()
                            .rect_filled(rect.expand(0.5), CornerRadius::same(1), colors.bg);
                        ui.painter().rect_stroke(
                            rect,
                            CornerRadius::same(1),
                            border_stroke,
                            StrokeKind::Inside,
                        );

                        let inner = rect.shrink(1.5);
                        let row_h = (font_px * 1.62).clamp(18.0, 36.0);
                        let pad_x = (6.0 * px_per_pt).clamp(4.0, 10.0);
                        let mut changed = false;

                        ui.scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
                            ui.set_clip_rect(inner.intersect(ui.clip_rect()));
                            egui::ScrollArea::vertical()
                                .id_salt(("form_list_scroll", tab.id, field_ref, widget_idx))
                                .max_height(inner.height())
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    ui.spacing_mut().item_spacing.y = 0.0;
                                    let avail_w = ui.available_width().max(inner.width());
                                    for (opt_i, opt) in options.iter().enumerate() {
                                        let is_sel = selected.contains(&opt.value);
                                        let sense = if interactive {
                                            Sense::click()
                                        } else {
                                            Sense::hover()
                                        };
                                        let (row_rect, row_resp) =
                                            ui.allocate_exact_size(vec2(avail_w, row_h), sense);
                                        let row_hov = interactive && row_resp.hovered();
                                        if row_hov {
                                            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                                        }
                                        if is_sel {
                                            ui.painter().rect_filled(
                                                row_rect,
                                                CornerRadius::ZERO,
                                                colors.sel_bg,
                                            );
                                            let bar = Rect::from_min_max(
                                                row_rect.left_top(),
                                                pos2(row_rect.left() + 3.0, row_rect.bottom()),
                                            );
                                            ui.painter().rect_filled(
                                                bar,
                                                CornerRadius::ZERO,
                                                palette.accent,
                                            );
                                        } else if row_hov {
                                            ui.painter().rect_filled(
                                                row_rect,
                                                CornerRadius::ZERO,
                                                colors.hover_bg,
                                            );
                                        }

                                        let mut text_left = row_rect.left() + pad_x;
                                        if *multi_select {
                                            let cb_sz = (font_px * 0.95).clamp(10.0, 15.0);
                                            let cb_rect = Rect::from_center_size(
                                                pos2(text_left + cb_sz * 0.5, row_rect.center().y),
                                                vec2(cb_sz, cb_sz),
                                            );
                                            ui.painter().rect_filled(
                                                cb_rect,
                                                CornerRadius::same(2),
                                                colors.bg,
                                            );
                                            ui.painter().rect_stroke(
                                                cb_rect,
                                                CornerRadius::same(2),
                                                Stroke::new(
                                                    1.0,
                                                    if is_sel {
                                                        palette.accent
                                                    } else {
                                                        colors.border
                                                    },
                                                ),
                                                StrokeKind::Inside,
                                            );
                                            if is_sel {
                                                paint_checkmark(
                                                    ui.painter(),
                                                    cb_rect,
                                                    palette.accent,
                                                );
                                            }
                                            text_left += cb_sz + 6.0;
                                        }

                                        let text_font = if is_sel {
                                            font_semibold(font_px)
                                        } else {
                                            font_regular(font_px)
                                        };
                                        let text_col = if is_sel {
                                            palette.accent
                                        } else {
                                            colors.fg
                                        };
                                        let galley = layout_single_line_ellipsis(
                                            ui,
                                            &opt.label,
                                            text_font,
                                            text_col,
                                            (row_rect.right() - text_left - pad_x).max(8.0),
                                        );
                                        let ty = row_rect.center().y - galley.size().y * 0.5;
                                        ui.painter().galley(
                                            pos2(text_left, ty),
                                            galley,
                                            text_col,
                                        );

                                        if interactive && row_resp.clicked() {
                                            if *multi_select {
                                                if is_sel {
                                                    selected.retain(|v| v != &opt.value);
                                                } else {
                                                    selected.push(opt.value.clone());
                                                }
                                                changed = true;
                                            } else if selected.first() != Some(&opt.value)
                                                || selected.len() != 1
                                            {
                                                *selected = vec![opt.value.clone()];
                                                changed = true;
                                            }
                                        }
                                        let _ = opt_i;
                                    }
                                });
                        });
                        changed
                    } else if *editable && options.is_empty() {
                        // Editable choice with no preset options behaves like a single-line text box.
                        if selected.is_empty() {
                            selected.push(String::new());
                        }
                        let edit_id = ui
                            .scope_id()
                            .with(("form_choice_edit", tab.id, field_ref, widget_idx));
                        let has_focus = interactive && ui.memory(|m| m.has_focus(edit_id));
                        let hovered = interactive && ui.rect_contains_pointer(rect);
                        let border_stroke = if has_focus {
                            Stroke::new(1.5_f32.max(border_w), colors.border_focus)
                        } else if hovered {
                            Stroke::new(border_w, colors.border_hover)
                        } else {
                            Stroke::new(border_w, colors.border)
                        };
                        ui.painter()
                            .rect_filled(rect.expand(0.5), CornerRadius::same(1), colors.bg);
                        ui.painter().rect_stroke(
                            rect,
                            CornerRadius::same(1),
                            border_stroke,
                            StrokeKind::Inside,
                        );
                        if !interactive {
                            false
                        } else {
                            let pad_x = (4.0 * px_per_pt).clamp(3.0, 9.0);
                            let line_h = (font_px * 1.38).min((rect.height() - 2.0).max(10.0));
                            let text_rect = Rect::from_min_max(
                                pos2(rect.left() + pad_x, rect.center().y - line_h * 0.5),
                                pos2(
                                    (rect.right() - pad_x).max(rect.left() + pad_x + 4.0),
                                    rect.center().y + line_h * 0.5,
                                ),
                            );
                            let mut changed = false;
                            ui.scope_builder(egui::UiBuilder::new().max_rect(text_rect), |ui| {
                                ui.set_clip_rect(rect.shrink(1.0).intersect(ui.clip_rect()));
                                ui.spacing_mut().interact_size.y = text_rect.height();
                                let resp = ui.add(
                                    egui::TextEdit::singleline(&mut selected[0])
                                        .id(edit_id)
                                        .frame(egui::Frame::NONE)
                                        .font(font_regular(font_px))
                                        .text_color(colors.fg)
                                        .desired_width(text_rect.width()),
                                );
                                changed = resp.changed();
                            });
                            changed
                        }
                    } else {
                        // Crisp full-rect ComboBox dropdown covering the entire PDF widget rect.
                        let btn_id = ui
                            .scope_id()
                            .with(("form_combo", tab.id, field_ref, widget_idx));
                        let arrow_w = (rect.height() * 0.85).clamp(18.0, 28.0);
                        let trigger_rect = if *editable {
                            Rect::from_min_max(
                                pos2((rect.right() - arrow_w).max(rect.left()), rect.top()),
                                rect.right_bottom(),
                            )
                        } else {
                            rect
                        };
                        let btn_resp = if interactive {
                            Some(ui.interact(trigger_rect, btn_id, Sense::click()))
                        } else {
                            None
                        };
                        let popup_id = btn_resp
                            .as_ref()
                            .map(egui::Popup::default_response_id);
                        let is_open = popup_id
                            .is_some_and(|pid| egui::Popup::is_id_open(ui.ctx(), pid));
                        let hovered = btn_resp.as_ref().is_some_and(|r| r.hovered());
                        let focused = btn_resp.as_ref().is_some_and(|r| r.has_focus());
                        if hovered {
                            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                        }

                        let mut changed = false;
                        // Keyboard support on focused combo box.
                        if let (Some(pid), true) = (popup_id, focused && !*editable) {
                            let (open_key, next_key, prev_key) = ui.input(|i| {
                                (
                                    i.key_pressed(egui::Key::Space)
                                        || i.key_pressed(egui::Key::Enter),
                                    i.key_pressed(egui::Key::ArrowDown),
                                    i.key_pressed(egui::Key::ArrowUp),
                                )
                            });
                            if open_key {
                                egui::Popup::toggle_id(ui.ctx(), pid);
                            } else if !*multi_select && !options.is_empty() && (next_key || prev_key) {
                                let cur_idx = selected
                                    .first()
                                    .and_then(|v| options.iter().position(|o| &o.value == v));
                                let new_idx = match (cur_idx, next_key) {
                                    (Some(i), true) => (i + 1).min(options.len() - 1),
                                    (Some(i), false) => i.saturating_sub(1),
                                    (None, _) => 0,
                                };
                                let next_val = options[new_idx].value.clone();
                                if selected.first() != Some(&next_val) {
                                    *selected = vec![next_val];
                                    changed = true;
                                }
                            }
                        }

                        let border_stroke = if is_open || focused {
                            Stroke::new(1.5_f32.max(border_w), colors.border_focus)
                        } else if hovered {
                            Stroke::new(border_w, colors.border_hover)
                        } else {
                            Stroke::new(border_w, colors.border)
                        };

                        // Opaque backing covers the stale static PDF `/AP` text completely.
                        ui.painter()
                            .rect_filled(rect.expand(0.5), CornerRadius::same(1), colors.bg);
                        if hovered && !is_open && !*editable {
                            ui.painter().rect_filled(
                                rect.shrink(1.0),
                                CornerRadius::same(1),
                                colors.hover_bg,
                            );
                        }
                        ui.painter().rect_stroke(
                            rect,
                            CornerRadius::same(1),
                            border_stroke,
                            StrokeKind::Inside,
                        );

                        let pad_x = (5.0 * px_per_pt).clamp(4.0, 10.0);
                        let text_max_x = (rect.right() - arrow_w).max(rect.left() + pad_x + 4.0);

                        if *editable && interactive {
                            if selected.is_empty() {
                                selected.push(String::new());
                            }
                            let edit_id = ui
                                .scope_id()
                                .with(("form_combo_edit", tab.id, field_ref, widget_idx));
                            let line_h = (font_px * 1.38).min((rect.height() - 2.0).max(10.0));
                            let text_rect = Rect::from_min_max(
                                pos2(rect.left() + pad_x, rect.center().y - line_h * 0.5),
                                pos2(text_max_x, rect.center().y + line_h * 0.5),
                            );
                            ui.scope_builder(egui::UiBuilder::new().max_rect(text_rect), |ui| {
                                ui.set_clip_rect(rect.shrink(1.0).intersect(ui.clip_rect()));
                                ui.spacing_mut().interact_size.y = text_rect.height();
                                if ui
                                    .add(
                                        egui::TextEdit::singleline(&mut selected[0])
                                            .id(edit_id)
                                            .frame(egui::Frame::NONE)
                                            .font(font_regular(font_px))
                                            .text_color(colors.fg)
                                            .desired_width(text_rect.width()),
                                    )
                                    .changed()
                                {
                                    changed = true;
                                }
                            });
                        } else {
                            let selected_text = selected
                                .iter()
                                .map(|val| {
                                    options
                                        .iter()
                                        .find(|opt| &opt.value == val)
                                        .map(|opt| opt.label.as_str())
                                        .unwrap_or(val.as_str())
                                })
                                .collect::<Vec<_>>()
                                .join(", ");
                            if !selected_text.is_empty() {
                                let galley = layout_single_line_ellipsis(
                                    ui,
                                    selected_text,
                                    font_regular(font_px),
                                    colors.fg,
                                    (text_max_x - (rect.left() + pad_x)).max(8.0),
                                );
                                let tx = match field_alignment {
                                    1 => {
                                        (rect.left() + pad_x + text_max_x) * 0.5
                                            - galley.size().x * 0.5
                                    }
                                    2 => text_max_x - galley.size().x - 2.0,
                                    _ => rect.left() + pad_x,
                                };
                                let ty = rect.center().y - galley.size().y * 0.5;
                                let clip = Rect::from_min_max(
                                    pos2(rect.left() + 1.0, rect.top() + 1.0),
                                    pos2(text_max_x, rect.bottom() - 1.0),
                                )
                                .intersect(ui.clip_rect());
                                ui.painter()
                                    .with_clip_rect(clip)
                                    .galley(pos2(tx, ty), galley, colors.fg);
                            }
                        }

                        // Subtle divider + crisp vector chevron in the right slot.
                        let arrow_center = pos2(rect.right() - arrow_w * 0.5, rect.center().y);
                        let chevron_col = if is_open || hovered {
                            palette.accent
                        } else {
                            blend_opaque(colors.bg, colors.fg, 0.65)
                        };
                        paint_chevron(
                            ui.painter(),
                            arrow_center,
                            (arrow_w * 0.19).clamp(3.2, 5.2),
                            is_open,
                            chevron_col,
                        );

                        if let Some(btn_resp) = btn_resp {
                            let popup_frame = egui::Frame::default()
                                .fill(colors.bg)
                                .stroke(Stroke::new(1.0, colors.border))
                                .corner_radius(CornerRadius::same(4))
                                .inner_margin(Margin::symmetric(0, 3))
                                .shadow(egui::Shadow {
                                    offset: [0, 4],
                                    blur: 12,
                                    spread: 0,
                                    color: Color32::from_black_alpha(38),
                                });
                            let popup_w = rect.width().max(120.0);
                            let popup_font_px = font_px.clamp(11.5, 16.0);
                            let item_h = (popup_font_px * 1.95).clamp(24.0, 34.0);
                            egui::Popup::from_toggle_button_response(&btn_resp)
                                .anchor(egui::PopupAnchor::ParentRect(rect))
                                .close_behavior(if *multi_select {
                                    egui::PopupCloseBehavior::CloseOnClickOutside
                                } else {
                                    egui::PopupCloseBehavior::CloseOnClick
                                })
                                .frame(popup_frame)
                                .width(popup_w)
                                .gap(2.0)
                                .show(|ui| {
                                    egui::ScrollArea::vertical()
                                        .id_salt(("form_combo_pop", tab.id, field_ref, widget_idx))
                                        .max_height(240.0)
                                        .show(ui, |ui| {
                                            ui.spacing_mut().item_spacing.y = 0.0;
                                            let w = ui.available_width().max(popup_w);
                                            for opt in options {
                                                let is_sel = selected.contains(&opt.value);
                                                let (opt_rect, opt_resp) = ui.allocate_exact_size(
                                                    vec2(w, item_h),
                                                    Sense::click(),
                                                );
                                                if opt_resp.hovered() {
                                                    ui.ctx()
                                                        .set_cursor_icon(CursorIcon::PointingHand);
                                                    ui.painter().rect_filled(
                                                        opt_rect,
                                                        CornerRadius::ZERO,
                                                        colors.hover_bg,
                                                    );
                                                } else if is_sel {
                                                    ui.painter().rect_filled(
                                                        opt_rect,
                                                        CornerRadius::ZERO,
                                                        colors.sel_bg,
                                                    );
                                                }

                                                let mut tx = opt_rect.left() + 10.0;
                                                if *multi_select {
                                                    let cb_rect = Rect::from_center_size(
                                                        pos2(tx + 6.5, opt_rect.center().y),
                                                        vec2(13.0, 13.0),
                                                    );
                                                    ui.painter().rect_filled(
                                                        cb_rect,
                                                        CornerRadius::same(2),
                                                        colors.bg,
                                                    );
                                                    ui.painter().rect_stroke(
                                                        cb_rect,
                                                        CornerRadius::same(2),
                                                        Stroke::new(
                                                            1.0,
                                                            if is_sel {
                                                                palette.accent
                                                            } else {
                                                                colors.border
                                                            },
                                                        ),
                                                        StrokeKind::Inside,
                                                    );
                                                    if is_sel {
                                                        paint_checkmark(
                                                            ui.painter(),
                                                            cb_rect,
                                                            palette.accent,
                                                        );
                                                    }
                                                    tx += 20.0;
                                                }

                                                let text_col = if is_sel {
                                                    palette.accent
                                                } else {
                                                    colors.fg
                                                };
                                                let font = if is_sel {
                                                    font_semibold(popup_font_px)
                                                } else {
                                                    font_regular(popup_font_px)
                                                };
                                                let right_pad = if !*multi_select && is_sel {
                                                    26.0
                                                } else {
                                                    10.0
                                                };
                                                let galley = layout_single_line_ellipsis(
                                                    ui,
                                                    &opt.label,
                                                    font,
                                                    text_col,
                                                    (opt_rect.right() - tx - right_pad).max(16.0),
                                                );
                                                ui.painter().galley(
                                                    pos2(tx, opt_rect.center().y - galley.size().y * 0.5),
                                                    galley,
                                                    text_col,
                                                );
                                                if !*multi_select && is_sel {
                                                    let chk_rect = Rect::from_center_size(
                                                        pos2(opt_rect.right() - 14.0, opt_rect.center().y),
                                                        vec2(13.0, 13.0),
                                                    );
                                                    paint_checkmark(
                                                        ui.painter(),
                                                        chk_rect,
                                                        palette.accent,
                                                    );
                                                }

                                                if opt_resp.clicked() {
                                                    if *multi_select {
                                                        if is_sel {
                                                            selected.retain(|v| v != &opt.value);
                                                        } else {
                                                            selected.push(opt.value.clone());
                                                        }
                                                        changed = true;
                                                    } else if selected.first() != Some(&opt.value)
                                                        || selected.len() != 1
                                                    {
                                                        *selected = vec![opt.value.clone()];
                                                        changed = true;
                                                    }
                                                }
                                            }
                                        });
                                });
                            if !is_open && !*editable {
                                btn_resp.on_hover_text(&label);
                            }
                        }
                        changed
                    }
                }
                _ => false,
            };
            if changed {
                tab.set_form_value(field_idx, value);
            }
        }
    }
}

fn default_stamp_rect_at(info: &azahar_engine::PageEntry, cx: f64, cy: f64) -> [f64; 4] {
    let vb = info.view_box();
    let min_x = vb[0].min(vb[2]);
    let max_x = vb[0].max(vb[2]);
    let min_y = vb[1].min(vb[3]);
    let max_y = vb[1].max(vb[3]);
    let w = 190.0_f64.min((max_x - min_x).max(40.0));
    let h = 62.0_f64.min((max_y - min_y).max(24.0));
    let x0 = (cx - w * 0.5).clamp(min_x, (max_x - w).max(min_x));
    let y0 = (cy - h * 0.5).clamp(min_y, (max_y - h).max(min_y));
    [x0, y0, x0 + w, y0 + h]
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
#[allow(clippy::too_many_arguments)]
fn render_single_or_two_page(
    tab: &mut DocTab,
    ui: &mut egui::Ui,
    palette: &AppPalette,
    tr: &azahar_i18n::Translator,
    two_page: bool,
    sig_place_mode: bool,
    sig_place_drag: &mut Option<(usize, [f32; 2], [f32; 2])>,
    viewport_w: f32,
    viewport_h: f32,
    actions: &mut ViewportActions,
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

    let restore = tab.restore_scroll.take();
    let mut scroll_override = if tab.pending_scroll_to_page.take().is_some() {
        tab.scroll_offset_y = 0.0;
        Some(vec2(tab.scroll_offset_x, 0.0))
    } else {
        restore.map(|(x, y)| vec2(x, y))
    };
    if let Some((target_page, point)) = tab.pending_scroll_to_point.take() {
        if let Some(i) = pages.iter().position(|&p| p == target_page) {
            let content_w = viewport_w.max(total_w + 48.0);
            let x0 = content_w * 0.5 - total_w * 0.5
                + sizes[..i].iter().map(|s| s.0 + PAGE_GAP_X).sum::<f32>();
            let (pw, ph) = sizes[i];
            let y0 = if max_h + CANVAS_PAD_Y * 2.0 <= viewport_h {
                (viewport_h - ph) * 0.5
            } else {
                CANVAS_PAD_Y + (max_h - ph) * 0.5
            };
            let off = vec2(
                (x0 + point[0] * pw - viewport_w * 0.5).max(0.0),
                (y0 + point[1] * ph - viewport_h * 0.5).max(0.0),
            );
            scroll_override = Some(off);
        }
    }
    if scroll_override.is_none() {
        let dy = keyboard_scroll_delta(ui.ctx());
        if dy != 0.0 {
            scroll_override = Some(vec2(tab.scroll_offset_x, (tab.scroll_offset_y + dy).max(0.0)));
        }
    }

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
            let key = ensure_page_requested(tab, p, tab.zoom_pct, &mut actions.requests);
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
                sig_place_mode,
                sig_place_drag,
                viewport_w,
                viewport_h,
                actions,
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
    sig_place_mode: bool,
    sig_place_drag: &mut Option<(usize, [f32; 2], [f32; 2])>,
    viewport_w: f32,
    viewport_h: f32,
    actions: &mut ViewportActions,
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
    let mut forced_offset: Option<egui::Vec2> = tab.restore_scroll.take().map(|(x, y)| vec2(x, y));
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

    if let Some((target_page, point)) = tab.pending_scroll_to_point.take() {
        let row_idx = if two_page { target_page / 2 } else { target_page };
        if let Some(r) = rows.get(row_idx) {
            if let Some(i) = r.pages.iter().position(|&p| p == target_page) {
                let x0 = content_w * 0.5 - r.total_w * 0.5
                    + r.sizes[..i].iter().map(|s| s.0 + PAGE_GAP_X).sum::<f32>();
                let (pw, ph) = r.sizes[i];
                let y0 = r.y_top + (r.height - ph) * 0.5;
                let off = vec2(
                    (x0 + point[0] * pw - viewport_w * 0.5).max(0.0),
                    (y0 + point[1] * ph - viewport_h * 0.5).max(0.0),
                );
                tab.scroll_offset_x = off.x;
                tab.scroll_offset_y = off.y;
                forced_offset = Some(off);
            }
        }
    }
    if forced_offset.is_none() {
        let dy = keyboard_scroll_delta(ctx);
        if dy != 0.0 {
            let max_scroll = (total_h - viewport_h).max(0.0);
            forced_offset = Some(vec2(
                tab.scroll_offset_x,
                (tab.scroll_offset_y + dy).clamp(0.0, max_scroll),
            ));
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
                let key = ensure_page_requested(tab, pg, tab.zoom_pct, &mut actions.requests);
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
                        sig_place_mode,
                        sig_place_drag,
                        viewport_w,
                        viewport_h,
                        actions,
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

/// Arrow-key scrolling of the page canvas (when no text field has focus).
fn keyboard_scroll_delta(ctx: &egui::Context) -> f32 {
    if ctx.egui_wants_keyboard_input() {
        return 0.0;
    }
    ctx.input(|i| {
        if i.modifiers.any() {
            return 0.0;
        }
        let mut dy = 0.0;
        if i.key_pressed(egui::Key::ArrowDown) {
            dy += 60.0;
        }
        if i.key_pressed(egui::Key::ArrowUp) {
            dy -= 60.0;
        }
        dy
    })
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
    let mut dummy_drag = None;
    let mut dummy_actions = ViewportActions::default();
    draw_page_card(
        tab,
        ui,
        palette,
        None,
        page_rect,
        &key,
        true,
        false,
        false,
        &mut dummy_drag,
        rect.width(),
        rect.height(),
        &mut dummy_actions,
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
