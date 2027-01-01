//! Small modal confirmation prompts (links, attachments, unsaved changes, required fields).

use azahar_i18n::{TextKey, Translator};
use eframe::egui::{self, vec2, CornerRadius, Key, Margin, Sense, Stroke};

use crate::icons::{paint_icon, Icon};
use crate::theme::{rich_regular, rich_semibold, AppPalette};

#[derive(Debug, Clone)]
pub enum ConfirmKind {
    OpenLink {
        url: String,
    },
    OpenAttachment {
        tab_id: u64,
        index: usize,
        name: String,
        dangerous: bool,
    },
    SaveMissingRequired {
        tab_id: u64,
        copy: bool,
        fields: Vec<String>,
    },
    CloseUnsaved {
        tab_id: u64,
        title: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmChoice {
    Primary,
    Secondary,
    Cancel,
}

#[derive(Debug, Clone)]
pub struct ConfirmDialog {
    pub kind: ConfirmKind,
    pub dont_ask: bool,
}

impl ConfirmDialog {
    pub fn new(kind: ConfirmKind) -> Self {
        Self {
            kind,
            dont_ask: false,
        }
    }
}

struct Texts {
    icon: Icon,
    title: String,
    body: String,
    detail: Option<String>,
    warning: Option<String>,
    primary: Option<String>,
    secondary: Option<String>,
    dont_ask: Option<String>,
}

fn texts(kind: &ConfirmKind, tr: &Translator) -> Texts {
    match kind {
        ConfirmKind::OpenLink { url } => Texts {
            icon: Icon::Globe,
            title: tr.t(TextKey::ConfirmLinkTitle).to_string(),
            body: tr.t(TextKey::ConfirmLinkBody).to_string(),
            detail: Some(url.chars().take(300).collect()),
            warning: None,
            primary: Some(tr.t(TextKey::ConfirmOpen).to_string()),
            secondary: None,
            dont_ask: Some(tr.t(TextKey::ConfirmDontAskAgain).to_string()),
        },
        ConfirmKind::OpenAttachment {
            name, dangerous, ..
        } => Texts {
            icon: Icon::Paperclip,
            title: tr.t(TextKey::AttachmentOpenTitle).to_string(),
            body: tr.t(TextKey::AttachmentOpenBody).to_string(),
            detail: Some(name.clone()),
            warning: dangerous.then(|| tr.t(TextKey::AttachmentDangerous).to_string()),
            primary: (!dangerous).then(|| tr.t(TextKey::ConfirmOpen).to_string()),
            secondary: Some(tr.t(TextKey::AttachmentSaveAs).to_string()),
            dont_ask: None,
        },
        ConfirmKind::SaveMissingRequired { fields, .. } => {
            let mut list: Vec<String> = fields.iter().take(8).cloned().collect();
            if fields.len() > 8 {
                list.push(format!("… (+{})", fields.len() - 8));
            }
            Texts {
                icon: Icon::ShieldWarn,
                title: tr.t(TextKey::FormRequiredTitle).to_string(),
                body: tr.t(TextKey::FormRequiredBody).to_string(),
                detail: Some(list.join("\n")),
                warning: None,
                primary: Some(tr.t(TextKey::FormRequiredSaveAnyway).to_string()),
                secondary: None,
                dont_ask: None,
            }
        }
        ConfirmKind::CloseUnsaved { title, .. } => Texts {
            icon: Icon::Save,
            title: tr.t(TextKey::UnsavedTitle).to_string(),
            body: tr.t_fmt(TextKey::UnsavedBody, &[("file", title)]),
            detail: None,
            warning: None,
            primary: Some(tr.t(TextKey::UnsavedSave).to_string()),
            secondary: Some(tr.t(TextKey::UnsavedDiscard).to_string()),
            dont_ask: None,
        },
    }
}

/// Shows the pending confirmation, if any. Returns the finished dialog with the user's
/// choice and the state of the "don't ask again" box.
pub fn render_confirm_dialog(
    pending: &mut Option<ConfirmDialog>,
    tr: &Translator,
    palette: &AppPalette,
    ctx: &egui::Context,
) -> Option<(ConfirmKind, ConfirmChoice, bool)> {
    let dialog = pending.as_mut()?;
    let t = texts(&dialog.kind, tr);
    let mut choice = None;

    egui::Modal::new(egui::Id::unique("azahar_confirm_dialog"))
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
            ui.set_max_width(480.0);
            ui.horizontal(|ui| {
                let (icon_rect, _) = ui.allocate_exact_size(vec2(20.0, 20.0), Sense::hover());
                paint_icon(ui.painter(), icon_rect, t.icon, palette.accent);
                ui.label(rich_semibold(&t.title, 16.0, palette.text));
            });
            ui.add_space(8.0);
            ui.label(rich_regular(&t.body, 13.0, palette.text));
            if let Some(detail) = &t.detail {
                ui.add_space(6.0);
                egui::Frame::default()
                    .fill(palette.surface_subtle)
                    .stroke(Stroke::new(1.0_f32, palette.border))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(rich_regular(detail, 12.5, palette.text_muted)).wrap(),
                        );
                    });
            }
            if let Some(warning) = &t.warning {
                ui.add_space(6.0);
                ui.label(rich_semibold(warning, 12.5, palette.status_err));
            }
            if let Some(label) = &t.dont_ask {
                ui.add_space(6.0);
                ui.checkbox(
                    &mut dialog.dont_ask,
                    rich_regular(label, 12.5, palette.text),
                );
            }
            ui.add_space(12.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if let Some(primary) = &t.primary {
                    let btn = egui::Button::new(rich_semibold(primary, 13.0, egui::Color32::WHITE))
                        .fill(palette.accent);
                    let resp = ui.add(btn);
                    if resp.clicked() {
                        choice = Some(ConfirmChoice::Primary);
                    }
                    if !ui.memory(|m| m.focused().is_some()) {
                        resp.request_focus();
                    }
                }
                if let Some(secondary) = &t.secondary {
                    if ui
                        .button(rich_regular(secondary, 13.0, palette.text))
                        .clicked()
                    {
                        choice = Some(ConfirmChoice::Secondary);
                    }
                }
                if ui
                    .button(rich_regular(tr.t(TextKey::Cancel), 13.0, palette.text))
                    .clicked()
                {
                    choice = Some(ConfirmChoice::Cancel);
                }
            });
        });

    if choice.is_none() && ctx.input(|i| i.key_pressed(Key::Escape)) {
        choice = Some(ConfirmChoice::Cancel);
    }
    let choice = choice?;
    let dialog = pending.take()?;
    Some((dialog.kind, choice, dialog.dont_ask))
}
