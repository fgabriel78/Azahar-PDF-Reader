//! Electronic signature creation and verification (PAdES-B / PKCS#7 Detached).
//!
//! Uses incremental PDF updates so existing signatures and original bytes remain intact.

pub mod pkcs12;
pub mod annotations;
pub mod attachments;
pub mod layers;
pub mod forms;
pub mod sign;
pub mod verify;

pub use pkcs12::{generate_test_p12, load_pkcs12, SigningIdentity};
pub use annotations::{
    add_annotations, list_annotations, remove_annotations, ExistingAnnotation, PdfAnnotation,
    PdfAnnotationKind,
};
pub use attachments::{list_attachments, read_attachment, PdfAttachment};
pub use forms::{fill_form_fields, form_field_meta, form_value_is_empty, FormFieldMeta};
pub use layers::{apply_layer_visibility, list_layers, PdfLayer};
pub use sign::{sign_pdf, SignOptions, SignatureSubFilter, VisibleSignatureRect};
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
