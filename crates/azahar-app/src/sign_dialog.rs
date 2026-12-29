use std::path::PathBuf;

use eframe::egui::{self, vec2, Color32, CornerRadius, Margin, Stroke};
use azahar_i18n::TextKey;
use azahar_sign::{
    generate_test_p12, load_pkcs12, sign_pdf, SignOptions, SignatureSubFilter, VisibleSignatureRect,
};

use crate::app::AzaharPdfApp;
use crate::icons::{paint_icon, Icon};
use crate::sidebar::SidebarTab;
use crate::theme::{rich_regular, rich_semibold, AppPalette};

pub struct SignDialogState {
    pub open: bool,
    pub cert_path: Option<PathBuf>,
    pub cert_bytes_mem: Option<Vec<u8>>,
    pub cert_label: Option<String>,
    pub password: String,
    pub show_password: bool,
    pub reason: String,
    pub location: String,
    pub contact: String,
    pub subfilter: SignatureSubFilter,
    pub visible: bool,
    pub page_index: usize,
    pub pos_x: f64,
    pub pos_y: f64,
    pub width: f64,
    pub height: f64,
    pub message: Option<(bool, String)>,
}

impl Default for SignDialogState {
    fn default() -> Self {
        Self {
            open: false,
            cert_path: None,
            cert_bytes_mem: None,
            cert_label: None,
            password: String::new(),
            show_password: false,
            reason: String::new(),
            location: String::new(),
            contact: String::new(),
            subfilter: SignatureSubFilter::PadesB,
            visible: true,
            page_index: 0,
            pos_x: 36.0,
            pos_y: 36.0,
            width: 190.0,
            height: 62.0,
            message: None,
        }
    }
}

impl SignDialogState {
    pub fn open_for_page(&mut self, page_index: usize) {
        self.open = true;
        self.page_index = page_index;
        self.show_password = false;
        self.message = None;
    }
}

pub fn render_sign_dialog(app: &mut AzaharPdfApp, ctx: &egui::Context, palette: &AppPalette) {
    if !app.sign_dialog.open {
        return;
    }
    let Some(active_idx) = app.active_tab else {
        app.sign_dialog.open = false;
        return;
    };
    let (pdf_bytes, default_name) = match app.tabs.get(active_idx) {
        Some(tab) => {
            let name = tab
                .path
                .as_ref()
                .and_then(|p| p.file_stem())
                .map(|s| format!("{}_signed.pdf", s.to_string_lossy()))
                .unwrap_or_else(|| "signed.pdf".to_string());
            (tab.raw_bytes.clone(), name)
        }
        None => {
            app.sign_dialog.open = false;
            return;
        }
    };

    let mut should_close = false;
    let mut start_pick_on_page = false;
    let mut signed_output: Option<(Vec<u8>, PathBuf)> = None;

    egui::Window::new(app.tr.t(TextKey::SignDialogTitle))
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
            ui.set_min_width(440.0);
            let sd = &mut app.sign_dialog;

            ui.label(rich_semibold(
                app.tr.t(TextKey::SignCertLabel),
                13.0,
                palette.text,
            ));
            ui.horizontal(|ui| {
                let shown = sd
                    .cert_label
                    .as_deref()
                    .unwrap_or_else(|| app.tr.t(TextKey::SignCertNone));
                ui.label(rich_regular(shown, 12.0, palette.text_muted));
                if ui.button(app.tr.t(TextKey::SignCertBrowse)).clicked() {
                    if let Some(p) = rfd::FileDialog::new()
                        .add_filter("PKCS#12", &["p12", "pfx"])
                        .pick_file()
                    {
                        sd.cert_label = p.file_name().map(|s| s.to_string_lossy().into_owned());
                        sd.cert_path = Some(p);
                        sd.cert_bytes_mem = None;
                        sd.message = None;
                    }
                }
                if ui.button(app.tr.t(TextKey::SignCertGenerateTest)).clicked() {
                    let pw = if sd.password.is_empty() {
                        "azahar".to_string()
                    } else {
                        sd.password.clone()
                    };
                    match generate_test_p12("Azahar PDF Reader Test Signer", &pw) {
                        Ok(bytes) => {
                            sd.cert_bytes_mem = Some(bytes);
                            sd.cert_path = None;
                            sd.cert_label = Some("test-signer.p12 (in-memory)".to_string());
                            sd.password = pw;
                            sd.message = None;
                        }
                        Err(e) => {
                            sd.message = Some((false, e.to_string()));
                        }
                    }
                }
            });

            ui.add_space(8.0);
            ui.label(rich_semibold(
                app.tr.t(TextKey::SignPasswordLabel),
                13.0,
                palette.text,
            ));
            ui.horizontal(|ui| {
                let toggle_label = if sd.show_password {
                    app.tr.t(TextKey::SignHidePassword)
                } else {
                    app.tr.t(TextKey::SignShowPassword)
                };
                let avail = (ui.available_width() - 72.0).max(160.0);
                ui.add(
                    egui::TextEdit::singleline(&mut sd.password)
                        .password(!sd.show_password)
                        .desired_width(avail),
                );
                if ui.add_sized([64.0, 22.0], egui::Button::new(toggle_label)).clicked() {
                    sd.show_password = !sd.show_password;
                }
            });

            ui.add_space(6.0);
            ui.label(rich_regular(app.tr.t(TextKey::SignReasonLabel), 13.0, palette.text));
            ui.add(egui::TextEdit::singleline(&mut sd.reason).desired_width(f32::INFINITY));
            ui.label(rich_regular(app.tr.t(TextKey::SignLocationLabel), 13.0, palette.text));
            ui.add(egui::TextEdit::singleline(&mut sd.location).desired_width(f32::INFINITY));
            ui.label(rich_regular(app.tr.t(TextKey::SignContactLabel), 13.0, palette.text));
            ui.add(egui::TextEdit::singleline(&mut sd.contact).desired_width(f32::INFINITY));

            ui.add_space(8.0);
            ui.label(rich_semibold(
                app.tr.t(TextKey::SignProfileLabel),
                13.0,
                palette.text,
            ));
            egui::ComboBox::from_id_salt("sig_profile_combo")
                .width(300.0)
                .selected_text(match sd.subfilter {
                    SignatureSubFilter::PadesB => app.tr.t(TextKey::SignProfilePades),
                    SignatureSubFilter::Pkcs7Detached => app.tr.t(TextKey::SignProfilePkcs7),
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut sd.subfilter,
                        SignatureSubFilter::PadesB,
                        app.tr.t(TextKey::SignProfilePades),
                    );
                    ui.selectable_value(
                        &mut sd.subfilter,
                        SignatureSubFilter::Pkcs7Detached,
                        app.tr.t(TextKey::SignProfilePkcs7),
                    );
                });

            ui.add_space(8.0);
            ui.checkbox(&mut sd.visible, app.tr.t(TextKey::SignVisibleCheckbox));
            if sd.visible {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let pick_btn = egui::Button::new(rich_semibold(
                        app.tr.t(TextKey::SignPickOnPage),
                        12.0,
                        palette.accent,
                    ))
                    .fill(palette.accent_soft)
                    .stroke(Stroke::new(1.0_f32, palette.accent.linear_multiply(0.55)))
                    .corner_radius(CornerRadius::same(6));
                    let resp = ui.add(pick_btn);
                    if resp.clicked() {
                        start_pick_on_page = true;
                    }
                    let (ir, _) = ui.allocate_exact_size(vec2(14.0, 14.0), egui::Sense::hover());
                    paint_icon(ui.painter(), ir, Icon::Crosshair, palette.accent);
                    ui.label(rich_regular(
                        format!("{} {}", app.tr.t(TextKey::ToolbarPageLabel), sd.page_index + 1),
                        12.0,
                        palette.text_muted,
                    ));
                });
                ui.add_space(4.0);
                egui::Grid::new("vis_sig_grid")
                    .num_columns(4)
                    .spacing([8.0, 5.0])
                    .show(ui, |ui| {
                        ui.label(app.tr.t(TextKey::SignPosX));
                        ui.add(egui::DragValue::new(&mut sd.pos_x).range(0.0..=5000.0));
                        ui.label(app.tr.t(TextKey::SignPosY));
                        ui.add(egui::DragValue::new(&mut sd.pos_y).range(0.0..=5000.0));
                        ui.end_row();
                        ui.label(app.tr.t(TextKey::SignWidth));
                        ui.add(egui::DragValue::new(&mut sd.width).range(40.0..=1000.0));
                        ui.label(app.tr.t(TextKey::SignHeight));
                        ui.add(egui::DragValue::new(&mut sd.height).range(24.0..=600.0));
                        ui.end_row();
                    });
            }

            if let Some((ok, ref msg)) = sd.message {
                ui.add_space(8.0);
                let col = if ok {
                    palette.status_ok
                } else {
                    palette.status_err
                };
                egui::Frame::default()
                    .fill(col.linear_multiply(0.14))
                    .stroke(Stroke::new(1.0_f32, col.linear_multiply(0.6)))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(rich_regular(msg, 12.0, col));
                    });
            }

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                let apply_btn = egui::Button::new(rich_semibold(
                    app.tr.t(TextKey::SignApplyBtn),
                    13.0,
                    Color32::WHITE,
                ))
                .fill(palette.accent)
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::same(7))
                .min_size(vec2(138.0, 32.0));
                if ui.add(apply_btn).clicked() {
                    let cert_bytes = if let Some(ref mem) = sd.cert_bytes_mem {
                        Ok(mem.clone())
                    } else if let Some(ref path) = sd.cert_path {
                        std::fs::read(path).map_err(|e| e.to_string())
                    } else {
                        Err(app.tr.t(TextKey::SignErrorNoCert).to_string())
                    };

                    match cert_bytes {
                        Ok(cbytes) => match load_pkcs12(&cbytes, &sd.password) {
                            Ok(identity) => {
                                let opts = SignOptions {
                                    reason: (!sd.reason.trim().is_empty())
                                        .then(|| sd.reason.clone()),
                                    location: (!sd.location.trim().is_empty())
                                        .then(|| sd.location.clone()),
                                    contact_info: (!sd.contact.trim().is_empty())
                                        .then(|| sd.contact.clone()),
                                    subfilter: sd.subfilter,
                                    visible: sd.visible.then_some(VisibleSignatureRect {
                                        page_index: sd.page_index,
                                        x: sd.pos_x,
                                        y: sd.pos_y,
                                        width: sd.width,
                                        height: sd.height,
                                    }),
                                };
                                match sign_pdf(&pdf_bytes, &identity, &opts) {
                                    Ok(out_bytes) => {
                                        if let Some(save_path) = rfd::FileDialog::new()
                                            .set_file_name(&default_name)
                                            .add_filter("PDF", &["pdf"])
                                            .save_file()
                                        {
                                            if let Err(e) = std::fs::write(&save_path, &out_bytes) {
                                                sd.message = Some((
                                                    false,
                                                    app.tr.t_fmt(
                                                        TextKey::SignErrorGeneric,
                                                        &[("msg", &e.to_string())],
                                                    ),
                                                ));
                                            } else {
                                                signed_output = Some((out_bytes, save_path));
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        sd.message = Some((
                                            false,
                                            app.tr.t_fmt(
                                                TextKey::SignErrorGeneric,
                                                &[("msg", &e.to_string())],
                                            ),
                                        ));
                                    }
                                }
                            }
                            Err(e) => {
                                sd.message = Some((
                                    false,
                                    app.tr.t_fmt(
                                        TextKey::SignErrorGeneric,
                                        &[("msg", &e.to_string())],
                                    ),
                                ));
                            }
                        },
                        Err(msg) => {
                            sd.message = Some((false, msg));
                        }
                    }
                }
                if ui
                    .add(
                        egui::Button::new(app.tr.t(TextKey::SignCancelBtn))
                            .min_size(vec2(92.0, 32.0)),
                    )
                    .clicked()
                {
                    should_close = true;
                }
            });
        });

    if let Some((out_bytes, path)) = signed_output {
        app.replace_active_tab_bytes(out_bytes, path);
        app.show_sidebar = true;
        app.sidebar_tab = SidebarTab::Signatures;
        app.sign_dialog.open = false;
        app.sign_dialog.message = None;
        let msg = app.tr.t(TextKey::SignSuccess).to_string();
        app.show_toast(msg, true);
    } else if start_pick_on_page {
        app.sign_dialog.open = false;
        app.sig_place_mode = true;
        app.sig_place_drag = None;
    } else if should_close {
        app.sign_dialog.open = false;
    }
}
