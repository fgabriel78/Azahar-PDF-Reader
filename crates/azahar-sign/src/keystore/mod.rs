//! Signing key sources: PKCS#12 files, the OS certificate store (macOS Keychain,
//! Windows "MY" store) and PKCS#11 tokens (smart cards, DNIe, USB tokens).
//!
//! UI code works with the `Send + Clone` [`SignerSpec`] descriptor and opens the
//! actual [`CmsSigner`] on a background thread, since token operations may block.

use std::path::PathBuf;

use crate::asn1::{format_unix, hex};
use crate::raw::RawCert;
use crate::signer::CmsSigner;
use crate::Result;
#[cfg(not(any(target_os = "macos", windows)))]
use crate::SignError;

#[cfg(target_os = "macos")]
mod macos;
pub mod pkcs11;
#[cfg(windows)]
mod windows;

/// Where the signing key lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeySource {
    #[default]
    Pkcs12,
    /// macOS Keychain / Windows personal certificate store.
    System,
    /// PKCS#11 token (smart card, DNIe, USB token).
    Pkcs11,
}

/// A certificate with an associated private key, as listed to the user.
#[derive(Debug, Clone)]
pub struct CertificateEntry {
    /// Stable identifier used in [`SignerSpec`] (SHA-1 thumbprint, or
    /// `<slot id>:<CKA_ID hex>` for tokens).
    pub id: String,
    pub subject: String,
    pub issuer: String,
    pub not_before: String,
    pub not_after: String,
    /// `true` when the certificate is currently inside its validity period.
    pub currently_valid: bool,
    pub cert_der: Vec<u8>,
    pub source: KeySource,
    /// Token label for PKCS#11 entries.
    pub token_label: Option<String>,
}

impl CertificateEntry {
    pub(crate) fn from_der(
        id: String,
        der: Vec<u8>,
        source: KeySource,
        token_label: Option<String>,
    ) -> Option<Self> {
        let rc = RawCert::parse(&der)?;
        let now = chrono::Utc::now().timestamp();
        Some(Self {
            id,
            subject: rc.subject_cn(),
            issuer: rc.issuer_cn(),
            not_before: format_unix(rc.not_before),
            not_after: format_unix(rc.not_after),
            currently_valid: rc.not_before <= now && now <= rc.not_after,
            source,
            token_label,
            cert_der: der,
        })
    }
}

/// Description of the key to sign with; cheap to clone and opened on a worker thread.
#[derive(Clone)]
pub enum SignerSpec {
    Pkcs12 { bytes: Vec<u8>, password: String },
    /// Certificate from the OS store, identified by [`CertificateEntry::id`].
    System { id: String },
    /// Certificate on a PKCS#11 token.
    Pkcs11 { module: PathBuf, id: String, pin: String },
}

impl std::fmt::Debug for SignerSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SignerSpec::Pkcs12 { .. } => f.write_str("SignerSpec::Pkcs12"),
            SignerSpec::System { id } => write!(f, "SignerSpec::System({id})"),
            SignerSpec::Pkcs11 { module, id, .. } => {
                write!(f, "SignerSpec::Pkcs11({}, {id})", module.display())
            }
        }
    }
}

impl SignerSpec {
    /// Open the key (loads the P12, looks up the store entry or logs into the token).
    pub fn open(&self) -> Result<Box<dyn CmsSigner + Send>> {
        match self {
            SignerSpec::Pkcs12 { bytes, password } => {
                Ok(Box::new(crate::pkcs12::load_pkcs12(bytes, password)?))
            }
            SignerSpec::System { id } => open_system_signer(id),
            SignerSpec::Pkcs11 { module, id, pin } => {
                Ok(Box::new(pkcs11::Pkcs11Signer::open(module, id, pin)?))
            }
        }
    }
}

/// Whether this platform has an OS certificate store backend.
pub fn system_store_supported() -> bool {
    cfg!(any(target_os = "macos", windows))
}

/// Certificates with a usable private key in the OS store (macOS Keychain, Windows MY).
/// Returns an empty list on platforms without a backend (use PKCS#11 there).
pub fn list_system_certificates() -> Result<Vec<CertificateEntry>> {
    #[cfg(target_os = "macos")]
    {
        macos::list()
    }
    #[cfg(windows)]
    {
        windows::list()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        Ok(Vec::new())
    }
}

fn open_system_signer(id: &str) -> Result<Box<dyn CmsSigner + Send>> {
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(macos::KeychainSigner::open(id)?))
    }
    #[cfg(windows)]
    {
        Ok(Box::new(windows::StoreSigner::open(id)?))
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = id;
        Err(SignError::Keystore("no system certificate store on this platform".into()))
    }
}

#[allow(dead_code)]
pub(crate) fn sha1_thumbprint(der: &[u8]) -> String {
    use sha1::{Digest, Sha1};
    hex(&Sha1::digest(der))
}
