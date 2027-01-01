//! Dialog to manage user-trusted certificates (signature validation anchors).

use azahar_i18n::TextKey;
use azahar_sign::trust::{
    import_certificates_file, import_trusted_list, list_user_trusted_certs,
    remove_user_trusted_cert, UserTrustedCert,
};
use eframe::egui::{self, vec2, CornerRadius, Margin, Stroke};

use crate::app::AzaharPdfApp;
use crate::prefs::AppPrefs;
use crate::theme::{rich_regular, rich_semibold, AppPalette};

#[derive(Default)]
pub struct TrustDialogState {
    pub open: bool,
    entries: Option<Vec<UserTrustedCert>>,
    message: Option<(bool, String)>,
}

impl TrustDialogState {
    pub fn show(&mut self) {
        self.open = true;
        self.entries = None;
        self.message = None;
    }
}

/// Add a certificate to the user trust folder and re-evaluate open documents.
pub fn trust_certificate(app: &mut AzaharPdfApp, der: &[u8]) {
    let Some(dir) = AppPrefs::trusted_certs_dir() else {
        return;
    };
    match azahar_sign::trust::add_user_trusted_cert(&dir, der) {
        Ok(_) => {
            app.trust_checker.invalidate();
            app.trust_dialog.entries = None;
            let msg = app.tr.t(TextKey::SigTrustAdded).to_string();
            app.show_toast(msg, true);
        }
        Err(e) => {
            let msg = app
                .tr
                .t_fmt(TextKey::SignErrorGeneric, &[("msg", &e.to_string())]);
            app.show_toast(msg, false);
        }
    }
}

pub fn render_trust_dialog(app: &mut AzaharPdfApp, ctx: &egui::Context, palette: &AppPalette) {
    if !app.trust_dialog.open {
        return;
    }
    let Some(dir) = AppPrefs::trusted_certs_dir() else {
        app.trust_dialog.open = false;
        return;
    };
    let mut changed = false;
    let mut close = false;
    let tr = &app.tr;
    let st = &mut app.trust_dialog;
    let entries = st
        .entries
        .get_or_insert_with(|| list_user_trusted_certs(&dir));

    egui::Window::new(tr.t(TextKey::TrustDialogTitle))
        .collapsible(false)
        .resizable(true)
        .default_width(520.0)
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
            ui.add(
                egui::Label::new(rich_regular(
                    tr.t(TextKey::TrustDialogHelp),
                    12.0,
                    palette.text_muted,
                ))
                .wrap(),
            );
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                if ui.button(tr.t(TextKey::TrustImportCertBtn)).clicked() {
                    if let Some(files) = rfd::FileDialog::new()
                        .add_filter("X.509", &["cer", "crt", "pem", "der"])
                        .pick_files()
                    {
                        let mut n = 0;
                        for f in files {
                            match import_certificates_file(&dir, &f) {
                                Ok(k) => n += k,
                                Err(e) => st.message = Some((false, e.to_string())),
                            }
                        }
                        if n > 0 || st.message.is_none() {
                            st.message = Some((
                                true,
                                tr.t_fmt(TextKey::TrustImported, &[("count", &n.to_string())]),
                            ));
                        }
                        changed = true;
                    }
                }
                if ui
                    .button(tr.t(TextKey::TrustImportTslBtn))
                    .on_hover_text(tr.t(TextKey::TrustTslWarning))
                    .clicked()
                {
                    if let Some(f) = rfd::FileDialog::new()
                        .add_filter("TSL XML", &["xml"])
                        .pick_file()
                    {
                        st.message = Some(match import_trusted_list(&dir, &f) {
                            Ok(n) => (
                                true,
                                tr.t_fmt(TextKey::TrustImported, &[("count", &n.to_string())]),
                            ),
                            Err(e) => (false, e.to_string()),
                        });
                        changed = true;
                    }
                }
            });
            ui.add(
                egui::Label::new(rich_regular(
                    tr.t(TextKey::TrustTslWarning),
                    11.0,
                    palette.status_warn,
                ))
                .wrap(),
            );
            if let Some((ok, msg)) = &st.message {
                let col = if *ok {
                    palette.status_ok
                } else {
                    palette.status_err
                };
                ui.label(rich_regular(msg, 12.0, col));
            }
            ui.add_space(6.0);
            ui.separator();
            if entries.is_empty() {
                ui.label(rich_regular(
                    tr.t(TextKey::TrustEmpty),
                    12.0,
                    palette.text_muted,
                ));
            }
            let mut remove = None;
            egui::ScrollArea::vertical()
                .max_height(320.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for (i, e) in entries.iter().enumerate() {
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                let tag = if e.from_tsl {
                                    format!(" [{}]", tr.t(TextKey::TrustFromTsl))
                                } else {
                                    String::new()
                                };
                                ui.label(rich_semibold(
                                    format!("{}{tag}", e.subject),
                                    12.0,
                                    palette.text,
                                ));
                                ui.label(rich_regular(
                                    format!(
                                        "{}: {} · {}",
                                        tr.t(TextKey::SigIssuer),
                                        e.issuer,
                                        tr.t_fmt(TextKey::TrustExpires, &[("date", &e.not_after)])
                                    ),
                                    11.0,
                                    palette.text_muted,
                                ));
                            });
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.small_button(tr.t(TextKey::TrustRemoveBtn)).clicked() {
                                        remove = Some(i);
                                    }
                                },
                            );
                        });
                        ui.add_space(2.0);
                    }
                });
            if let Some(i) = remove {
                if let Err(e) = remove_user_trusted_cert(&entries[i].path) {
                    st.message = Some((false, e.to_string()));
                }
                changed = true;
            }
            ui.add_space(8.0);
            if ui
                .add(egui::Button::new(tr.t(TextKey::TrustCloseBtn)).min_size(vec2(92.0, 28.0)))
                .clicked()
            {
                close = true;
            }
        });

    if changed {
        app.trust_dialog.entries = None;
        app.trust_checker.invalidate();
    }
    if close {
        app.trust_dialog.open = false;
    }
}
