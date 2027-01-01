//! Shared presentation of signature trust state (badges, colours, details).

use azahar_i18n::{TextKey, Translator};
use azahar_sign::trust::{
    AnchorSource, RevocationSource, RevocationStatus, TrustStatus, TrustVerdict,
};
use azahar_sign::{SignatureInfo, SignatureStatus};
use eframe::egui::{self, Color32, CornerRadius, Stroke};

use crate::icons::Icon;
use crate::theme::{rich_regular, rich_semibold, AppPalette};

/// User actions requested from the signature details UI.
#[derive(Default)]
pub struct SigTrustActions {
    /// DER certificate the user chose to trust.
    pub trust_cert: Option<Vec<u8>>,
    pub recheck: bool,
    pub manage: bool,
}

/// Colour, icon and one-line status for a signature (integrity + trust).
pub fn sig_visual(
    sig: &SignatureInfo,
    pending: bool,
    palette: &AppPalette,
    tr: &Translator,
) -> (Color32, Icon, String) {
    let integrity = match &sig.status {
        SignatureStatus::Valid => tr.t(TextKey::SigStatusValid),
        SignatureStatus::ValidWithPostModifications => tr.t(TextKey::SigStatusModified),
        SignatureStatus::InvalidDigest => tr.t(TextKey::SigStatusInvalidDigest),
        SignatureStatus::InvalidSignature => tr.t(TextKey::SigStatusInvalidSig),
        SignatureStatus::Malformed(_) => tr.t(TextKey::SigStatusMalformed),
    };
    let intact = matches!(
        sig.status,
        SignatureStatus::Valid | SignatureStatus::ValidWithPostModifications
    );
    if !intact {
        return (palette.status_err, Icon::ShieldErr, integrity.to_string());
    }
    let label = if sig.trust == TrustStatus::Trusted && sig.status == SignatureStatus::Valid {
        integrity.to_string()
    } else {
        format!("{integrity} · {}", trust_label(&sig.trust, tr))
    };
    if sig.trust == TrustStatus::NotChecked && pending {
        return (palette.text_muted, Icon::ShieldOk, label);
    }
    match sig.verdict() {
        TrustVerdict::Good => (palette.status_ok, Icon::ShieldOk, label),
        TrustVerdict::Warning => (palette.status_warn, Icon::ShieldWarn, label),
        TrustVerdict::Bad => (palette.status_err, Icon::ShieldErr, label),
    }
}

pub fn trust_label(t: &TrustStatus, tr: &Translator) -> String {
    match t {
        TrustStatus::NotChecked => tr.t(TextKey::TrustNotChecked).to_string(),
        TrustStatus::Trusted => tr.t(TextKey::TrustTrusted).to_string(),
        TrustStatus::UnknownIssuer => tr.t(TextKey::TrustUnknownIssuer).to_string(),
        TrustStatus::SelfSigned => tr.t(TextKey::TrustSelfSigned).to_string(),
        TrustStatus::Expired => tr.t(TextKey::TrustExpired).to_string(),
        TrustStatus::InvalidChain(msg) => tr.t_fmt(TextKey::TrustInvalidChain, &[("msg", msg)]),
        TrustStatus::Revoked { date, .. } => tr.t_fmt(TextKey::TrustRevoked, &[("date", date)]),
        TrustStatus::RevocationUnknown => tr.t(TextKey::TrustRevocationUnknown).to_string(),
    }
}

fn via_label(v: RevocationSource, tr: &Translator) -> &str {
    match v {
        RevocationSource::EmbeddedOcsp => tr.t(TextKey::RevViaEmbeddedOcsp),
        RevocationSource::EmbeddedCrl => tr.t(TextKey::RevViaEmbeddedCrl),
        RevocationSource::Ocsp => tr.t(TextKey::RevViaOcsp),
        RevocationSource::Crl => tr.t(TextKey::RevViaCrl),
    }
}

pub fn revocation_label(r: &RevocationStatus, pending: bool, tr: &Translator) -> String {
    match r {
        RevocationStatus::NotChecked if pending => tr.t(TextKey::RevChecking).to_string(),
        RevocationStatus::NotChecked => tr.t(TextKey::RevNotChecked).to_string(),
        RevocationStatus::Good { via } => {
            tr.t_fmt(TextKey::RevGood, &[("via", via_label(*via, tr))])
        }
        RevocationStatus::Revoked {
            date,
            reason,
            via,
            after_signing,
            subject,
        } => {
            let key = if *after_signing {
                TextKey::RevRevokedAfter
            } else {
                TextKey::RevRevoked
            };
            let mut s = tr.t_fmt(
                key,
                &[
                    ("subject", subject),
                    ("date", date),
                    ("via", via_label(*via, tr)),
                ],
            );
            if let Some(r) = reason {
                s.push_str(&format!(" — {r}"));
            }
            s
        }
        RevocationStatus::Unknown(msg) => tr.t_fmt(TextKey::RevUnknown, &[("msg", msg)]),
    }
}

fn detail_line(ui: &mut egui::Ui, label: &str, value: &str, col: Color32) {
    ui.add(egui::Label::new(rich_regular(format!("{label}: {value}"), 11.5, col)).wrap());
}

/// Trust, revocation, timestamp and chain details for one signature.
pub fn render_trust_details(
    ui: &mut egui::Ui,
    sig: &SignatureInfo,
    pending: bool,
    palette: &AppPalette,
    tr: &Translator,
    actions: &mut SigTrustActions,
) {
    let (trust_col, _, _) = sig_visual(sig, pending, palette, tr);
    let trust_col = if sig.trust == TrustStatus::Trusted {
        palette.status_ok
    } else {
        trust_col
    };
    detail_line(
        ui,
        tr.t(TextKey::SigTrustLabel),
        &trust_label(&sig.trust, tr),
        trust_col,
    );
    let rev_col = match &sig.revocation {
        RevocationStatus::Good { .. } => palette.status_ok,
        RevocationStatus::Revoked {
            after_signing: false,
            ..
        } => palette.status_err,
        RevocationStatus::Revoked { .. } | RevocationStatus::Unknown(_) => palette.status_warn,
        RevocationStatus::NotChecked => palette.text_muted,
    };
    detail_line(
        ui,
        tr.t(TextKey::SigRevocationLabel),
        &revocation_label(&sig.revocation, pending, tr),
        rev_col,
    );
    if let Some(ts) = &sig.timestamp {
        let (txt, col) = if ts.valid {
            let mut tsa = ts.tsa_name.clone().unwrap_or_default();
            if ts.tsa_trusted == Some(false) {
                tsa.push_str(&format!(" ({})", tr.t(TextKey::TsUntrustedTsa)));
            }
            let col = if ts.tsa_trusted == Some(false) {
                palette.status_warn
            } else {
                palette.text_muted
            };
            (
                tr.t_fmt(TextKey::TsValid, &[("time", &ts.time), ("tsa", &tsa)]),
                col,
            )
        } else {
            let msg = ts.error.clone().unwrap_or_default();
            (
                tr.t_fmt(TextKey::TsInvalid, &[("msg", &msg)]),
                palette.status_warn,
            )
        };
        let label = if sig.is_document_timestamp {
            tr.t(TextKey::SigDocTimestamp)
        } else {
            tr.t(TextKey::SigTimestampLabel)
        };
        detail_line(ui, label, &txt, col);
    }

    if !sig.chain.is_empty() {
        egui::CollapsingHeader::new(rich_regular(
            tr.t(TextKey::SigChainLabel),
            11.5,
            palette.text_muted,
        ))
        .id_salt(("sig_chain", &sig.field_name))
        .default_open(false)
        .show(ui, |ui| {
            for (i, c) in sig.chain.iter().enumerate() {
                let anchor = match c.anchor {
                    Some(AnchorSource::System) => {
                        format!(" — {}", tr.t(TextKey::ChainAnchorSystem))
                    }
                    Some(AnchorSource::User) => format!(" — {}", tr.t(TextKey::ChainAnchorUser)),
                    None => String::new(),
                };
                let indent = "  ".repeat(i);
                ui.add(
                    egui::Label::new(rich_semibold(
                        format!("{indent}{}{anchor}", c.subject),
                        11.5,
                        palette.text,
                    ))
                    .wrap(),
                )
                .on_hover_text(&c.subject_dn);
                ui.add(
                    egui::Label::new(rich_regular(
                        format!(
                            "{indent}{} → {} · #{}",
                            c.not_before, c.not_after, c.serial_hex
                        ),
                        10.5,
                        palette.text_muted,
                    ))
                    .wrap(),
                );
            }
        });
    }

    let untrusted = matches!(
        sig.trust,
        TrustStatus::UnknownIssuer | TrustStatus::SelfSigned
    );
    ui.horizontal_wrapped(|ui| {
        if untrusted {
            if let Some(top) = sig.chain.last() {
                let btn = egui::Button::new(rich_semibold(
                    tr.t_fmt(TextKey::SigTrustCertBtn, &[("name", &top.subject)]),
                    11.0,
                    palette.status_warn,
                ))
                .fill(palette.surface)
                .stroke(Stroke::new(
                    1.0_f32,
                    palette.status_warn.linear_multiply(0.6),
                ))
                .corner_radius(CornerRadius::same(5));
                if ui
                    .add(btn)
                    .on_hover_text(tr.t(TextKey::SigTrustCertHint))
                    .clicked()
                {
                    actions.trust_cert = Some(top.der.clone());
                }
            }
        }
        if !pending
            && matches!(
                sig.revocation,
                RevocationStatus::NotChecked | RevocationStatus::Unknown(_)
            )
            && ui.small_button(tr.t(TextKey::SigCheckOnlineBtn)).clicked()
        {
            actions.recheck = true;
        }
    });
}
