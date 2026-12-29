use std::path::PathBuf;

use azahar_i18n::{TextKey, Translator};
use eframe::egui::{self, vec2, Color32, CornerRadius, Margin, Sense, Stroke};

use crate::icons::{paint_icon, Icon};
use crate::theme::{rich_regular, rich_semibold, AppPalette};

#[derive(Default)]
pub struct PasswordDialogState {
    pub open: bool,
    pub path: Option<PathBuf>,
    pub raw_bytes: Option<Vec<u8>>,
    pub open_sign_after: bool,
    pub password: String,
    pub show_password: bool,
    pub wrong_password: bool,
    pub focus_req: bool,
}

pub enum PasswordDialogAction {
    None,
    Submit {
        path: PathBuf,
        bytes: Vec<u8>,
        password: String,
        open_sign_after: bool,
    },
    Cancel,
}

impl PasswordDialogState {
    pub fn open_for(&mut self, path: PathBuf, raw_bytes: Vec<u8>, open_sign_after: bool) {
        self.open = true;
        self.path = Some(path);
        self.raw_bytes = Some(raw_bytes);
        self.open_sign_after = open_sign_after;
        self.password.clear();
        self.show_password = false;
        self.wrong_password = false;
        self.focus_req = true;
    }

    pub fn mark_wrong_password(&mut self) {
        self.wrong_password = true;
        self.focus_req = true;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.path = None;
        self.raw_bytes = None;
        self.open_sign_after = false;
        self.password.clear();
        self.show_password = false;
        self.wrong_password = false;
        self.focus_req = false;
    }
}

pub fn render_password_dialog(
    state: &mut PasswordDialogState,
    tr: &Translator,
    palette: &AppPalette,
    ctx: &egui::Context,
) -> PasswordDialogAction {
    if !state.open {
        return PasswordDialogAction::None;
    }

    let file_name = state
        .path
        .as_ref()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();

    let mut submitted = false;
    let mut cancelled = ctx.input(|i| i.key_pressed(egui::Key::Escape));

    egui::Window::new(tr.t(TextKey::PasswordDialogTitle))
        .id(egui::Id::unique("azahar_password_dialog"))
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
            ui.set_min_width(380.0);
            ui.set_max_width(440.0);

            ui.horizontal(|ui| {
                let (icon_rect, _) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::hover());
                paint_icon(ui.painter(), icon_rect, Icon::Lock, palette.accent);
                ui.label(rich_semibold(
                    tr.t(TextKey::PasswordDialogTitle),
                    16.0,
                    palette.text,
                ));
            });

            ui.add_space(8.0);
            ui.label(rich_regular(
                tr.t_fmt(TextKey::PasswordDialogPrompt, &[("file", &file_name)]),
                13.0,
                palette.text_muted,
            ));

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                let toggle_label = if state.show_password {
                    tr.t(TextKey::SignHidePassword)
                } else {
                    tr.t(TextKey::SignShowPassword)
                };
                let avail = (ui.available_width() - 78.0).max(160.0);
                let te_resp = ui.add(
                    egui::TextEdit::singleline(&mut state.password)
                        .password(!state.show_password)
                        .hint_text(tr.t(TextKey::PasswordDialogPlaceholder))
                        .desired_width(avail),
                );
                if state.focus_req {
                    te_resp.request_focus();
                    state.focus_req = false;
                }
                if te_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    submitted = true;
                }
                if ui
                    .add_sized([70.0, 24.0], egui::Button::new(toggle_label))
                    .clicked()
                {
                    state.show_password = !state.show_password;
                }
            });

            if state.wrong_password {
                ui.add_space(8.0);
                let col = palette.status_err;
                egui::Frame::default()
                    .fill(col.linear_multiply(0.14))
                    .stroke(Stroke::new(1.0_f32, col.linear_multiply(0.6)))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(rich_regular(
                            tr.t(TextKey::PasswordDialogWrong),
                            12.0,
                            col,
                        ));
                    });
            }

            ui.add_space(14.0);
            ui.horizontal(|ui| {
                let unlock_btn = egui::Button::new(rich_semibold(
                    tr.t(TextKey::PasswordDialogUnlock),
                    13.0,
                    Color32::WHITE,
                ))
                .fill(palette.accent)
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::same(7))
                .min_size(vec2(120.0, 32.0));
                if ui.add(unlock_btn).clicked() {
                    submitted = true;
                }
                if ui
                    .add(
                        egui::Button::new(tr.t(TextKey::PasswordDialogCancel))
                            .min_size(vec2(92.0, 32.0)),
                    )
                    .clicked()
                {
                    cancelled = true;
                }
            });
        });

    if cancelled {
        state.close();
        PasswordDialogAction::Cancel
    } else if submitted {
        if let (Some(path), Some(bytes)) = (state.path.clone(), state.raw_bytes.clone()) {
            PasswordDialogAction::Submit {
                path,
                bytes,
                password: state.password.clone(),
                open_sign_after: state.open_sign_after,
            }
        } else {
            state.close();
            PasswordDialogAction::Cancel
        }
    } else {
        PasswordDialogAction::None
    }
}
