//! Signing abstraction: anything that can expose a certificate chain and produce a
//! raw signature (PKCS#12 file, OS keychain / certificate store, PKCS#11 token).

use const_oid::ObjectIdentifier;
use der::Decode;
use x509_cert::Certificate as X509Cert;

use crate::pkcs12::{extract_cn, SigningIdentity};
use crate::Result;

/// A signing key plus its certificate chain.
///
/// `sign` receives the DER `SignedAttributes` and must hash them with SHA-256
/// (or the curve-matched hash for ECDSA P-384) and return the signature
/// algorithm OID (e.g. `sha256WithRSAEncryption`, `ecdsa-with-SHA256`) together
/// with the signature value (PKCS#1 v1.5 for RSA, DER `Ecdsa-Sig-Value` for EC).
pub trait CmsSigner {
    /// DER of the signer (leaf) certificate.
    fn certificate_der(&self) -> &[u8];
    /// DER of issuer certificates to embed (leaf excluded), leaf-most first.
    fn chain_der(&self) -> Vec<Vec<u8>>;
    fn sign(&self, data: &[u8]) -> Result<(ObjectIdentifier, Vec<u8>)>;

    /// Common name shown in `/Name` and in the visible stamp.
    fn subject_cn(&self) -> String {
        X509Cert::from_der(self.certificate_der())
            .map(|c| extract_cn(&c.tbs_certificate.subject))
            .unwrap_or_else(|_| "Unknown signer".to_string())
    }
}

impl CmsSigner for SigningIdentity {
    fn certificate_der(&self) -> &[u8] {
        &self.cert_der
    }

    fn chain_der(&self) -> Vec<Vec<u8>> {
        self.chain_der.clone()
    }

    fn sign(&self, data: &[u8]) -> Result<(ObjectIdentifier, Vec<u8>)> {
        crate::sign::sign_bytes_with_key(&self.private_key_pkcs8_der, data)
    }

    fn subject_cn(&self) -> String {
        self.subject_cn.clone()
    }
}

/// Algorithm OID for a given certificate public key when the signer hashes with SHA-256.
pub(crate) fn sha256_sig_alg_for_cert(cert_der: &[u8]) -> Option<ObjectIdentifier> {
    let cert = X509Cert::from_der(cert_der).ok()?;
    let key_oid = cert.tbs_certificate.subject_public_key_info.algorithm.oid;
    if key_oid == crate::crypto::OID_RSA_ENCRYPTION {
        Some(crate::crypto::OID_SHA256_WITH_RSA)
    } else if key_oid == crate::crypto::OID_EC_PUBLIC_KEY {
        Some(crate::crypto::OID_ECDSA_WITH_SHA256)
    } else {
        None
    }
}

/// `DigestInfo` prefix for SHA-256 (RFC 8017 §9.2), used with raw `CKM_RSA_PKCS` / NCrypt.
#[allow(dead_code)]
pub(crate) const SHA256_DIGEST_INFO_PREFIX: [u8; 19] = [
    0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01, 0x05,
    0x00, 0x04, 0x20,
];
