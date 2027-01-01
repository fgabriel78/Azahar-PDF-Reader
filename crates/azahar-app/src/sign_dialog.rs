use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver};

use eframe::egui::{self, vec2, Color32, CornerRadius, Margin, Stroke};
use azahar_i18n::TextKey;
use azahar_sign::keystore::{list_system_certificates, pkcs11, system_store_supported};
use azahar_sign::{
    generate_test_p12, sign_pdf_with, CertificateEntry, HttpTsa, KeySource, SignError,
    SignOptions, SignatureSubFilter, SignerSpec, TimestampProvider, VisibleSignatureRect,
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
    pub source: KeySource,
    pub certs: Vec<CertificateEntry>,
    /// Source the `certs` list was loaded for.
    certs_for: Option<KeySource>,
    pub selected_id: Option<String>,
    pub pin: String,
    pub pkcs11_module: Option<PathBuf>,
    pub tsa_enabled: bool,
    pub tsa_url: String,
    prefs_loaded: bool,
    list_job: Option<Receiver<Result<Vec<CertificateEntry>, JobError>>>,
    sign_job: Option<Receiver<Result<Vec<u8>, JobError>>>,
}

enum JobError {
    Pin,
    Other(String),
}

impl From<SignError> for JobError {
    fn from(e: SignError) -> Self {
        match e {
            SignError::PinIncorrect => JobError::Pin,
            other => JobError::Other(other.to_string()),
        }
    }
}

fn source_key(s: KeySource) -> &'static str {
    match s {
        KeySource::Pkcs12 => "p12",
        KeySource::System => "system",
        KeySource::Pkcs11 => "pkcs11",
    }
}

fn source_from_key(s: &str) -> KeySource {
    match s {
        "system" => KeySource::System,
        "pkcs11" => KeySource::Pkcs11,
        _ => KeySource::Pkcs12,
    }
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
            source: KeySource::Pkcs12,
            certs: Vec::new(),
            certs_for: None,
            selected_id: None,
            pin: String::new(),
            pkcs11_module: None,
            tsa_enabled: false,
            tsa_url: String::new(),
            prefs_loaded: false,
            list_job: None,
            sign_job: None,
        }
    }
}

impl SignDialogState {
    pub fn open_for_page(&mut self, page_index: usize) {
        self.open = true;
        self.page_index = page_index;
        self.show_password = false;
        self.message = None;
        self.pin.clear();
        // Re-scan stores/tokens each time (cards may have been inserted).
        self.certs_for = None;
    }

    fn busy(&self) -> bool {
        self.sign_job.is_some()
    }

    fn start_listing(&mut self, ctx: &egui::Context) {
        self.certs.clear();
        self.certs_for = Some(self.source);
        let (tx, rx) = channel();
        let source = self.source;
        let module = self.pkcs11_module.clone();
        let pin = (!self.pin.is_empty()).then(|| self.pin.clone());
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let res = match source {
                KeySource::System => list_system_certificates().map_err(JobError::from),
                KeySource::Pkcs11 => match module {
                    Some(m) => pkcs11::list_certificates(&m, pin.as_deref()).map_err(JobError::from),
                    None => Ok(Vec::new()),
                },
                KeySource::Pkcs12 => Ok(Vec::new()),
            };
            let _ = tx.send(res);
            ctx.request_repaint();
        });
        self.list_job = Some(rx);
    }
}

fn err_text(app_tr: &azahar_i18n::Translator, e: JobError) -> String {
    match e {
        JobError::Pin => app_tr.t(TextKey::SignErrorPin).to_string(),
        JobError::Other(msg) => app_tr.t_fmt(TextKey::SignErrorGeneric, &[("msg", &msg)]),
    }
}

fn render_cert_list(ui: &mut egui::Ui, sd: &mut SignDialogState, tr: &azahar_i18n::Translator, palette: &AppPalette) {
    if sd.list_job.is_some() {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(rich_regular(tr.t(TextKey::SignLoadingCerts), 12.0, palette.text_muted));
        });
        return;
    }
    if sd.certs.is_empty() {
        ui.label(rich_regular(tr.t(TextKey::SignNoCertsFound), 12.0, palette.text_muted));
        return;
    }
    egui::ScrollArea::vertical()
        .id_salt("sign_cert_list")
        .max_height(150.0)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for c in &sd.certs {
                let selected = sd.selected_id.as_deref() == Some(c.id.as_str());
                let mut title = c.subject.clone();
                if let Some(l) = &c.token_label {
                    title.push_str(&format!(" · {l}"));
                }
                if !c.currently_valid {
                    title.push_str(&format!(" {}", tr.t(TextKey::SignCertExpiredTag)));
                }
                let sub = tr.t_fmt(
                    TextKey::SignCertIssuer,
                    &[("issuer", &c.issuer), ("date", &c.not_after)],
                );
                let col = if c.currently_valid { palette.text } else { palette.text_muted };
                let resp = egui::Frame::default()
                    .fill(if selected { palette.accent_soft } else { palette.surface_subtle })
                    .stroke(Stroke::new(
                        1.0_f32,
                        if selected { palette.accent } else { palette.border },
                    ))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::symmetric(8, 4))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(rich_semibold(title, 12.0, col));
                        ui.label(rich_regular(sub, 11.0, palette.text_muted));
                    })
                    .response
                    .interact(egui::Sense::click());
                if resp.clicked() {
                    sd.selected_id = Some(c.id.clone());
                }
                ui.add_space(3.0);
            }
        });
}

pub fn render_sign_dialog(app: &mut AzaharPdfApp, ctx: &egui::Context, palette: &AppPalette) {
    if !app.sign_dialog.open {
        return;
    }
    if !app.sign_dialog.prefs_loaded {
        let sd = &mut app.sign_dialog;
        sd.prefs_loaded = true;
        sd.source = source_from_key(&app.prefs.sign_source);
        sd.selected_id = app.prefs.sign_cert_id.clone();
        sd.pkcs11_module = app
            .prefs
            .pkcs11_module
            .as_ref()
            .map(PathBuf::from)
            .filter(|p| p.exists())
            .or_else(pkcs11::detect_module);
        sd.tsa_enabled = app.prefs.tsa_enabled;
        sd.tsa_url = app.prefs.tsa_url.clone();
    }
    if let Some(rx) = &app.sign_dialog.list_job {
        if let Ok(res) = rx.try_recv() {
            let sd = &mut app.sign_dialog;
            sd.list_job = None;
            match res {
                Ok(list) => {
                    if !list.iter().any(|c| Some(&c.id) == sd.selected_id.as_ref()) {
                        sd.selected_id = list.iter().find(|c| c.currently_valid).map(|c| c.id.clone());
                    }
                    sd.certs = list;
                }
                Err(e) => sd.message = Some((false, err_text(&app.tr, e))),
            }
        }
    }
    let mut signed_bytes: Option<Vec<u8>> = None;
    if let Some(rx) = &app.sign_dialog.sign_job {
        if let Ok(res) = rx.try_recv() {
            app.sign_dialog.sign_job = None;
            match res {
                Ok(b) => signed_bytes = Some(b),
                Err(e) => app.sign_dialog.message = Some((false, err_text(&app.tr, e))),
            }
        }
    }
    if app.sign_dialog.source != KeySource::Pkcs12
        && app.sign_dialog.certs_for != Some(app.sign_dialog.source)
        && app.sign_dialog.list_job.is_none()
    {
        app.sign_dialog.start_listing(ctx);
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
    let mut refresh_list = false;
    let mut signed_output: Option<(Vec<u8>, PathBuf)> = None;
    let mut start_sign: Option<(SignerSpec, SignOptions, Option<String>)> = None;

    if let Some(out_bytes) = signed_bytes {
        if let Some(save_path) = rfd::FileDialog::new()
            .set_file_name(&default_name)
            .add_filter("PDF", &["pdf"])
            .save_file()
        {
            match std::fs::write(&save_path, &out_bytes) {
                Ok(()) => signed_output = Some((out_bytes, save_path)),
                Err(e) => {
                    app.sign_dialog.message = Some((
                        false,
                        app.tr.t_fmt(TextKey::SignErrorGeneric, &[("msg", &e.to_string())]),
                    ))
                }
            }
        }
    }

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

            let busy = sd.busy();
            ui.add_enabled_ui(!busy, |ui| {
                ui.label(rich_semibold(app.tr.t(TextKey::SignSourceLabel), 13.0, palette.text));
                ui.horizontal_wrapped(|ui| {
                    let before = sd.source;
                    ui.selectable_value(&mut sd.source, KeySource::Pkcs12, app.tr.t(TextKey::SignSourceP12));
                    if system_store_supported() {
                        ui.selectable_value(&mut sd.source, KeySource::System, app.tr.t(TextKey::SignSourceSystem));
                    }
                    ui.selectable_value(&mut sd.source, KeySource::Pkcs11, app.tr.t(TextKey::SignSourceToken));
                    if sd.source != before {
                        sd.message = None;
                    }
                });
                ui.add_space(6.0);
                match sd.source {
                    KeySource::Pkcs12 => {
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

                    }
                    KeySource::System => {
                        ui.horizontal(|ui| {
                            ui.label(rich_semibold(app.tr.t(TextKey::SignCertLabel), 13.0, palette.text));
                            if ui.small_button(app.tr.t(TextKey::SignRefreshBtn)).clicked() {
                                refresh_list = true;
                            }
                        });
                        render_cert_list(ui, sd, &app.tr, palette);
                    }
                    KeySource::Pkcs11 => {
                        ui.label(rich_semibold(app.tr.t(TextKey::SignModuleLabel), 13.0, palette.text));
                        ui.horizontal(|ui| {
                            let shown = sd
                                .pkcs11_module
                                .as_ref()
                                .map(|p| p.display().to_string())
                                .unwrap_or_else(|| app.tr.t(TextKey::SignModuleNone).to_string());
                            ui.add(egui::Label::new(rich_regular(shown, 11.5, palette.text_muted)).truncate());
                            if ui.small_button(app.tr.t(TextKey::SignModuleBrowse)).clicked() {
                                if let Some(p) = rfd::FileDialog::new()
                                    .add_filter("PKCS#11", &["so", "dylib", "dll"])
                                    .pick_file()
                                {
                                    sd.pkcs11_module = Some(p);
                                    refresh_list = true;
                                }
                            }
                        });
                        ui.add_space(4.0);
                        ui.label(rich_semibold(app.tr.t(TextKey::SignPinLabel), 13.0, palette.text));
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut sd.pin)
                                    .password(true)
                                    .desired_width(160.0),
                            );
                            if ui.small_button(app.tr.t(TextKey::SignRefreshBtn)).clicked() {
                                refresh_list = true;
                            }
                        });
                        ui.add_space(4.0);
                        ui.label(rich_semibold(app.tr.t(TextKey::SignCertLabel), 13.0, palette.text));
                        render_cert_list(ui, sd, &app.tr, palette);
                    }
                }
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
                ui.checkbox(&mut sd.tsa_enabled, app.tr.t(TextKey::SignTsaCheckbox));
                if sd.tsa_enabled {
                    ui.horizontal(|ui| {
                        ui.label(rich_regular(app.tr.t(TextKey::SignTsaUrlLabel), 12.0, palette.text));
                        ui.add(egui::TextEdit::singleline(&mut sd.tsa_url).desired_width(f32::INFINITY));
                    });
                }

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

            });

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
                if busy {
                    ui.spinner();
                    ui.label(rich_regular(app.tr.t(TextKey::SignSigning), 12.0, palette.text_muted));
                } else if ui.add(apply_btn).clicked() {
                    let spec = match sd.source {
                        KeySource::Pkcs12 => {
                            let bytes = if let Some(ref mem) = sd.cert_bytes_mem {
                                Ok(mem.clone())
                            } else if let Some(ref path) = sd.cert_path {
                                std::fs::read(path).map_err(|e| e.to_string())
                            } else {
                                Err(app.tr.t(TextKey::SignErrorNoCert).to_string())
                            };
                            bytes.map(|bytes| SignerSpec::Pkcs12 { bytes, password: sd.password.clone() })
                        }
                        KeySource::System => match &sd.selected_id {
                            Some(id) => Ok(SignerSpec::System { id: id.clone() }),
                            None => Err(app.tr.t(TextKey::SignErrorNoSelection).to_string()),
                        },
                        KeySource::Pkcs11 => match (&sd.pkcs11_module, &sd.selected_id) {
                            (None, _) => Err(app.tr.t(TextKey::SignModuleNone).to_string()),
                            (_, None) => Err(app.tr.t(TextKey::SignErrorNoSelection).to_string()),
                            (Some(m), Some(id)) => Ok(SignerSpec::Pkcs11 {
                                module: m.clone(),
                                id: id.clone(),
                                pin: sd.pin.clone(),
                            }),
                        },
                    };
                    match spec {
                        Ok(spec) => {
                            let opts = SignOptions {
                                reason: (!sd.reason.trim().is_empty()).then(|| sd.reason.clone()),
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
                            let tsa = (sd.tsa_enabled && !sd.tsa_url.trim().is_empty())
                                .then(|| sd.tsa_url.trim().to_string());
                            sd.message = None;
                            start_sign = Some((spec, opts, tsa));
                        }
                        Err(msg) => sd.message = Some((false, msg)),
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

    if refresh_list {
        app.sign_dialog.start_listing(ctx);
    }
    if let Some((spec, opts, tsa_url)) = start_sign {
        let sd = &app.sign_dialog;
        app.prefs.sign_source = source_key(sd.source).to_string();
        if sd.source != KeySource::Pkcs12 {
            app.prefs.sign_cert_id = sd.selected_id.clone();
        }
        app.prefs.pkcs11_module = sd.pkcs11_module.as_ref().map(|p| p.display().to_string());
        app.prefs.tsa_enabled = sd.tsa_enabled;
        if !sd.tsa_url.trim().is_empty() {
            app.prefs.tsa_url = sd.tsa_url.trim().to_string();
        }
        app.prefs.save();

        let (tx, rx) = channel();
        let ctx2 = ctx.clone();
        std::thread::spawn(move || {
            let res = (|| -> Result<Vec<u8>, JobError> {
                let signer = spec.open()?;
                let tsa = tsa_url.map(HttpTsa::new);
                let out = sign_pdf_with(
                    &pdf_bytes,
                    signer.as_ref(),
                    &opts,
                    tsa.as_ref().map(|t| t as &dyn TimestampProvider),
                )?;
                Ok(out)
            })();
            let _ = tx.send(res);
            ctx2.request_repaint();
        });
        app.sign_dialog.sign_job = Some(rx);
    }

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
