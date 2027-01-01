//! macOS Keychain identities (certificate + private key) via Security.framework.

use const_oid::ObjectIdentifier;
use security_framework::certificate::SecCertificate;
use security_framework::identity::SecIdentity;
use security_framework::item::{ItemClass, ItemSearchOptions, Limit, Reference, SearchResult};
use security_framework::key::Algorithm;
use security_framework::policy::SecPolicy;
use security_framework::trust::SecTrust;

use super::{sha1_thumbprint, CertificateEntry, KeySource};
use crate::crypto::{OID_ECDSA_WITH_SHA256, OID_SHA256_WITH_RSA};
use crate::signer::{sha256_sig_alg_for_cert, CmsSigner};
use crate::{Result, SignError};

fn identities() -> Result<Vec<SecIdentity>> {
    let results = ItemSearchOptions::new()
        .class(ItemClass::identity())
        .load_refs(true)
        .limit(Limit::All)
        .search();
    let results = match results {
        Ok(r) => r,
        // errSecItemNotFound: no identities at all.
        Err(e) if e.code() == -25300 => return Ok(Vec::new()),
        Err(e) => return Err(SignError::Keystore(e.to_string())),
    };
    Ok(results
        .into_iter()
        .filter_map(|r| match r {
            SearchResult::Ref(Reference::Identity(id)) => Some(id),
            _ => None,
        })
        .collect())
}

pub(super) fn list() -> Result<Vec<CertificateEntry>> {
    let mut out: Vec<CertificateEntry> = Vec::new();
    for id in identities()? {
        let Ok(cert) = id.certificate() else { continue };
        let der = cert.to_der();
        if sha256_sig_alg_for_cert(&der).is_none() {
            continue;
        }
        let thumb = sha1_thumbprint(&der);
        if out.iter().any(|e| e.id == thumb) {
            continue;
        }
        if let Some(e) = CertificateEntry::from_der(thumb, der, KeySource::System, None) {
            out.push(e);
        }
    }
    out.sort_by(|a, b| b.currently_valid.cmp(&a.currently_valid).then(a.subject.cmp(&b.subject)));
    Ok(out)
}

pub(crate) struct KeychainSigner {
    identity: SecIdentity,
    cert_der: Vec<u8>,
    chain: Vec<Vec<u8>>,
    sig_alg: ObjectIdentifier,
}

impl KeychainSigner {
    pub(crate) fn open(id: &str) -> Result<Self> {
        let identity = identities()?
            .into_iter()
            .find(|i| i.certificate().is_ok_and(|c| sha1_thumbprint(&c.to_der()) == id))
            .ok_or_else(|| SignError::Keystore("certificate not found in Keychain".into()))?;
        let cert = identity.certificate().map_err(|e| SignError::Keystore(e.to_string()))?;
        let cert_der = cert.to_der();
        let sig_alg = sha256_sig_alg_for_cert(&cert_der)
            .ok_or_else(|| SignError::Key("unsupported key type".into()))?;
        let chain = build_chain(&cert);
        Ok(Self { identity, cert_der, chain, sig_alg })
    }
}

/// Intermediates (and root) as resolved by the system trust engine; best effort.
fn build_chain(leaf: &SecCertificate) -> Vec<Vec<u8>> {
    let Ok(trust) = SecTrust::create_with_certificates(std::slice::from_ref(leaf), &[SecPolicy::create_x509()])
    else {
        return Vec::new();
    };
    let _ = trust.evaluate_with_error();
    let mut out = Vec::new();
    #[allow(deprecated)]
    let n = trust.certificate_count();
    for i in 1..n {
        #[allow(deprecated)]
        if let Some(c) = trust.certificate_at_index(i) {
            out.push(c.to_der());
        }
    }
    out
}

impl CmsSigner for KeychainSigner {
    fn certificate_der(&self) -> &[u8] {
        &self.cert_der
    }

    fn chain_der(&self) -> Vec<Vec<u8>> {
        self.chain.clone()
    }

    fn sign(&self, data: &[u8]) -> Result<(ObjectIdentifier, Vec<u8>)> {
        let key = self
            .identity
            .private_key()
            .map_err(|e| SignError::Key(e.to_string()))?;
        let alg = if self.sig_alg == OID_SHA256_WITH_RSA {
            Algorithm::RSASignatureMessagePKCS1v15SHA256
        } else if self.sig_alg == OID_ECDSA_WITH_SHA256 {
            Algorithm::ECDSASignatureMessageX962SHA256
        } else {
            return Err(SignError::Key("unsupported key type".into()));
        };
        let sig = key
            .create_signature(alg, data)
            .map_err(|e| SignError::Key(e.to_string()))?;
        Ok((self.sig_alg, sig))
    }
}
