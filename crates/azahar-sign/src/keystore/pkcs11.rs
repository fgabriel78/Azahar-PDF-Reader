//! PKCS#11 tokens (smart cards, Spanish DNIe, corporate USB tokens) via `cryptoki`.
//! The vendor module (e.g. OpenSC's `opensc-pkcs11`) is loaded at runtime.

use std::path::{Path, PathBuf};

use const_oid::ObjectIdentifier;
use cryptoki::context::{CInitializeArgs, CInitializeFlags, Pkcs11};
use cryptoki::error::{Error as CkError, RvError};
use cryptoki::mechanism::Mechanism;
use cryptoki::object::{Attribute, AttributeType, ObjectClass, ObjectHandle};
use cryptoki::session::{Session, UserType};
use cryptoki::slot::Slot;
use cryptoki::types::AuthPin;
use sha2::{Digest, Sha256};

use super::{CertificateEntry, KeySource};
use crate::asn1::{ecdsa_raw_to_der, hex};
use crate::crypto::{OID_ECDSA_WITH_SHA256, OID_SHA256_WITH_RSA};
use crate::raw::RawCert;
use crate::signer::{sha256_sig_alg_for_cert, CmsSigner, SHA256_DIGEST_INFO_PREFIX};
use crate::{Result, SignError};

/// Well-known PKCS#11 module locations for this platform (OpenSC, DNIe).
pub fn default_module_paths() -> Vec<PathBuf> {
    let candidates: &[&str] = if cfg!(target_os = "macos") {
        &[
            "/Library/OpenSC/lib/opensc-pkcs11.so",
            "/opt/homebrew/lib/opensc-pkcs11.so",
            "/usr/local/lib/opensc-pkcs11.so",
            "/usr/local/lib/libpkcs11-dnie.so",
            "/Library/Libpkcs11-dnie/lib/libpkcs11-dnie.so",
        ]
    } else if cfg!(windows) {
        &[
            r"C:\Windows\System32\opensc-pkcs11.dll",
            r"C:\Program Files\OpenSC Project\OpenSC\pkcs11\opensc-pkcs11.dll",
        ]
    } else {
        &[
            "/usr/lib/x86_64-linux-gnu/opensc-pkcs11.so",
            "/usr/lib/x86_64-linux-gnu/pkcs11/opensc-pkcs11.so",
            "/usr/lib/aarch64-linux-gnu/opensc-pkcs11.so",
            "/usr/lib/opensc-pkcs11.so",
            "/usr/lib64/opensc-pkcs11.so",
            "/usr/lib/libpkcs11-dnie.so",
        ]
    };
    candidates.iter().map(PathBuf::from).collect()
}

/// First existing default module, if any.
pub fn detect_module() -> Option<PathBuf> {
    default_module_paths().into_iter().find(|p| p.exists())
}

fn ck(e: CkError) -> SignError {
    match e {
        CkError::Pkcs11(RvError::PinIncorrect, _)
        | CkError::Pkcs11(RvError::PinInvalid, _)
        | CkError::Pkcs11(RvError::PinLenRange, _) => SignError::PinIncorrect,
        other => SignError::Keystore(other.to_string()),
    }
}

fn load(module: &Path) -> Result<Pkcs11> {
    let ctx = Pkcs11::new(module).map_err(ck)?;
    match ctx.initialize(CInitializeArgs::new(CInitializeFlags::OS_LOCKING_OK)) {
        Ok(()) | Err(CkError::Pkcs11(RvError::CryptokiAlreadyInitialized, _)) => Ok(ctx),
        Err(e) => Err(ck(e)),
    }
}

fn attr_bytes(session: &Session, obj: ObjectHandle, t: AttributeType) -> Option<Vec<u8>> {
    session.get_attributes(obj, &[t]).ok()?.into_iter().find_map(|a| match a {
        Attribute::Value(v) | Attribute::Id(v) | Attribute::Label(v) => Some(v),
        _ => None,
    })
}

/// `(CKA_ID, DER)` of every certificate on the token.
fn token_certs(session: &Session) -> Vec<(Vec<u8>, Vec<u8>)> {
    let Ok(objs) = session.find_objects(&[Attribute::Class(ObjectClass::CERTIFICATE)]) else {
        return Vec::new();
    };
    objs.into_iter()
        .filter_map(|o| {
            let der = attr_bytes(session, o, AttributeType::Value)?;
            let id = attr_bytes(session, o, AttributeType::Id).unwrap_or_default();
            Some((id, der))
        })
        .collect()
}

fn private_key(session: &Session, id: &[u8]) -> Option<ObjectHandle> {
    session
        .find_objects(&[
            Attribute::Class(ObjectClass::PRIVATE_KEY),
            Attribute::Id(id.to_vec()),
        ])
        .ok()?
        .into_iter()
        .next()
}

/// List signing certificates on every token of `module`. Certificates are public
/// objects, so no PIN is needed; if `pin` is given the session logs in first
/// (some tokens only expose objects after login).
pub fn list_certificates(module: &Path, pin: Option<&str>) -> Result<Vec<CertificateEntry>> {
    let ctx = load(module)?;
    let mut out = Vec::new();
    for slot in ctx.get_slots_with_token().map_err(ck)? {
        let label = ctx
            .get_token_info(slot)
            .map(|t| t.label().trim().to_string())
            .ok();
        let Ok(session) = ctx.open_ro_session(slot) else { continue };
        if let Some(pin) = pin.filter(|p| !p.is_empty()) {
            session
                .login(UserType::User, Some(&AuthPin::from(pin.to_string())))
                .map_err(ck)?;
        }
        let certs = token_certs(&session);
        for (ckid, der) in &certs {
            // Only certificates with a matching private key, or every end-entity
            // cert when keys are hidden before login.
            let has_key = private_key(&session, ckid).is_some();
            let is_ca = RawCert::parse(der).and_then(|c| c.basic_constraints_ca()) == Some(true);
            if (!has_key && (pin.is_some() || is_ca)) || sha256_sig_alg_for_cert(der).is_none() {
                continue;
            }
            let id = format!("{}:{}", slot.id(), hex(ckid));
            if let Some(e) = CertificateEntry::from_der(id, der.clone(), KeySource::Pkcs11, label.clone()) {
                out.push(e);
            }
        }
        if pin.is_some() {
            let _ = session.logout();
        }
    }
    Ok(out)
}

fn parse_id(id: &str) -> Option<(u64, Vec<u8>)> {
    let (slot, ckid) = id.split_once(':')?;
    let slot = slot.parse().ok()?;
    let bytes = (0..ckid.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(ckid.get(i..i + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    Some((slot, bytes))
}

pub(crate) struct Pkcs11Signer {
    session: Session,
    key: ObjectHandle,
    cert_der: Vec<u8>,
    chain: Vec<Vec<u8>>,
    sig_alg: ObjectIdentifier,
    _ctx: Pkcs11,
}

impl Pkcs11Signer {
    pub(crate) fn open(module: &Path, id: &str, pin: &str) -> Result<Self> {
        let (slot_id, ckid) =
            parse_id(id).ok_or_else(|| SignError::Keystore("invalid token certificate id".into()))?;
        let ctx = load(module)?;
        let slot = ctx
            .get_slots_with_token()
            .map_err(ck)?
            .into_iter()
            .find(|s: &Slot| s.id() == slot_id)
            .ok_or_else(|| SignError::Keystore("token not present".into()))?;
        let session = ctx.open_ro_session(slot).map_err(ck)?;
        match session.login(UserType::User, Some(&AuthPin::from(pin.to_string()))) {
            Ok(()) | Err(CkError::Pkcs11(RvError::UserAlreadyLoggedIn, _)) => {}
            Err(e) => return Err(ck(e)),
        }
        let certs = token_certs(&session);
        let cert_der = certs
            .iter()
            .find(|(i, _)| *i == ckid)
            .map(|(_, d)| d.clone())
            .ok_or_else(|| SignError::Keystore("certificate not found on token".into()))?;
        let key = private_key(&session, &ckid)
            .ok_or_else(|| SignError::Keystore("private key not found on token".into()))?;
        let sig_alg = sha256_sig_alg_for_cert(&cert_der)
            .ok_or_else(|| SignError::Key("unsupported key type".into()))?;
        // Embed issuer certificates stored on the token (DNIe ships its intermediate CA).
        let mut chain = Vec::new();
        let mut cur = cert_der.clone();
        for _ in 0..4 {
            let Some(rc) = RawCert::parse(&cur) else { break };
            if rc.is_self_issued() {
                break;
            }
            let issuer_raw = rc.issuer_raw.to_vec();
            let Some((_, next)) = certs.iter().find(|(_, d)| {
                RawCert::parse(d).is_some_and(|c| c.subject_raw == issuer_raw.as_slice()) && *d != cur
            }) else {
                break;
            };
            chain.push(next.clone());
            cur = next.clone();
        }
        Ok(Self { session, key, cert_der, chain, sig_alg, _ctx: ctx })
    }
}

impl CmsSigner for Pkcs11Signer {
    fn certificate_der(&self) -> &[u8] {
        &self.cert_der
    }

    fn chain_der(&self) -> Vec<Vec<u8>> {
        self.chain.clone()
    }

    fn sign(&self, data: &[u8]) -> Result<(ObjectIdentifier, Vec<u8>)> {
        let hash = Sha256::digest(data);
        if self.sig_alg == OID_SHA256_WITH_RSA {
            let mut di = SHA256_DIGEST_INFO_PREFIX.to_vec();
            di.extend_from_slice(&hash);
            let sig = self.session.sign(&Mechanism::RsaPkcs, self.key, &di).map_err(ck)?;
            Ok((self.sig_alg, sig))
        } else if self.sig_alg == OID_ECDSA_WITH_SHA256 {
            let raw = self.session.sign(&Mechanism::Ecdsa, self.key, &hash).map_err(ck)?;
            let der = ecdsa_raw_to_der(&raw)
                .ok_or_else(|| SignError::Key("token returned malformed ECDSA signature".into()))?;
            Ok((self.sig_alg, der))
        } else {
            Err(SignError::Key("unsupported key type".into()))
        }
    }
}

impl Drop for Pkcs11Signer {
    fn drop(&mut self) {
        let _ = self.session.logout();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_id_round_trip() {
        assert_eq!(parse_id("3:0A1B"), Some((3, vec![0x0A, 0x1B])));
        assert_eq!(parse_id("1:"), Some((1, vec![])));
        assert!(parse_id("x:00").is_none());
        assert!(!default_module_paths().is_empty());
    }

    #[test]
    fn missing_module_is_an_error() {
        assert!(list_certificates(Path::new("/nonexistent/pkcs11.so"), None).is_err());
    }
}
