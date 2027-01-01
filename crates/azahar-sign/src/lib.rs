//! Electronic signature creation and verification (PAdES-B / PAdES-B-T / PKCS#7 Detached).
//!
//! Uses incremental PDF updates so existing signatures and original bytes remain intact.
//! Signer trust (chain building, OCSP/CRL revocation) lives in [`trust`]; signing keys
//! can come from PKCS#12 files, the OS certificate store or PKCS#11 tokens ([`keystore`]).

// Without `online`, some DER builders / AIA helpers are only used by tests.
#![cfg_attr(not(feature = "online"), allow(dead_code))]

pub mod pkcs12;
pub mod annotations;
pub mod attachments;
pub mod layers;
pub mod forms;
pub mod keystore;
pub mod sign;
pub mod signer;
pub mod trust;
pub mod tsa;
pub mod tsl;
pub mod verify;

mod asn1;
mod crypto;
#[cfg(feature = "online")]
mod http;
mod raw;
mod revocation;
#[cfg(test)]
mod testutil;

pub use pkcs12::{generate_test_p12, load_pkcs12, SigningIdentity};
pub use annotations::{
    add_annotations, list_annotations, remove_annotations, ExistingAnnotation, PdfAnnotation,
    PdfAnnotationKind,
};
pub use attachments::{list_attachments, read_attachment, PdfAttachment};
pub use forms::{fill_form_fields, form_field_meta, form_value_is_empty, FormFieldMeta};
pub use keystore::{CertificateEntry, KeySource, SignerSpec};
pub use layers::{apply_layer_visibility, list_layers, PdfLayer};
pub use sign::{sign_pdf, sign_pdf_with, SignOptions, SignatureSubFilter, VisibleSignatureRect};
pub use signer::CmsSigner;
#[cfg(feature = "online")]
pub use trust::check_revocation_online;
pub use trust::{
    evaluate_trust, AnchorSource, ChainCert, RevocationSource, RevocationStatus, TrustStatus,
    TrustStore, TrustVerdict,
};
#[cfg(feature = "online")]
pub use tsa::HttpTsa;
pub use tsa::{TimestampInfo, TimestampProvider, DEFAULT_TSA_URL};
pub use verify::{verify_pdf, SignatureInfo, SignatureStatus, VerifyReport};

use std::fmt;

#[derive(Debug)]
pub enum SignError {
    Engine(azahar_engine::PdfError),
    Pkcs12(String),
    Certificate(String),
    Key(String),
    Cms(String),
    InvalidPdf(String),
    SignatureTooLarge,
    /// Network failure (TSA, OCSP, CRL).
    Network(String),
    /// RFC 3161 timestamp error.
    Timestamp(String),
    /// OS certificate store / PKCS#11 token error.
    Keystore(String),
    /// PKCS#11 login failed (wrong PIN, locked token).
    PinIncorrect,
}

impl fmt::Display for SignError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SignError::Engine(e) => write!(f, "PDF error: {e}"),
            SignError::Pkcs12(m) => write!(f, "PKCS#12 error: {m}"),
            SignError::Certificate(m) => write!(f, "certificate error: {m}"),
            SignError::Key(m) => write!(f, "private key error: {m}"),
            SignError::Cms(m) => write!(f, "CMS error: {m}"),
            SignError::InvalidPdf(m) => write!(f, "invalid PDF structure: {m}"),
            SignError::SignatureTooLarge => write!(f, "CMS signature exceeds reserved /Contents slot"),
            SignError::Network(m) => write!(f, "network error: {m}"),
            SignError::Timestamp(m) => write!(f, "timestamp error: {m}"),
            SignError::Keystore(m) => write!(f, "certificate store error: {m}"),
            SignError::PinIncorrect => write!(f, "incorrect PIN"),
        }
    }
}

impl std::error::Error for SignError {}

impl From<azahar_engine::PdfError> for SignError {
    fn from(value: azahar_engine::PdfError) -> Self {
        SignError::Engine(value)
    }
}

pub type Result<T> = std::result::Result<T, SignError>;
