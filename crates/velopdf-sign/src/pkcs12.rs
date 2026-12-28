use chrono::{Duration, Utc};
use const_oid::ObjectIdentifier;
use der::asn1::UtcTime;
use der::{Decode, Encode, Tag};
use p12_keystore::{Certificate, KeyStore, KeyStoreEntry, PrivateKeyChain};
use p256::ecdsa::{DerSignature, SigningKey};
use pkcs8::EncodePrivateKey;
use rand::RngCore;
use signature::Signer;
use spki::EncodePublicKey;
use x509_cert::Certificate as X509Cert;

use crate::{Result, SignError};

const OID_ECDSA_WITH_SHA256: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.10045.4.3.2");
const OID_CN: ObjectIdentifier = const_oid::db::rfc4519::CN;

/// Decoded signing identity holding raw DER bytes to keep `p12-keystore` isolated.
#[derive(Debug, Clone)]
pub struct SigningIdentity {
    pub cert_der: Vec<u8>,
    pub chain_der: Vec<Vec<u8>>,
    pub private_key_pkcs8_der: Vec<u8>,
    pub subject_cn: String,
    pub issuer_cn: String,
    pub not_before: String,
    pub not_after: String,
}

/// Extract the first private key entry and certificate chain from a `.p12`/`.pfx` archive.
pub fn load_pkcs12(bytes: &[u8], password: &str) -> Result<SigningIdentity> {
    let ks = KeyStore::from_pkcs12(bytes, password)
        .map_err(|e| SignError::Pkcs12(format!("failed to open PKCS#12: {e}")))?;

    let Some((_, entry)) = ks
        .entries()
        .find(|(_, e)| matches!(e, KeyStoreEntry::PrivateKeyChain(_)))
    else {
        return Err(SignError::Pkcs12(
            "no private key entry found in PKCS#12 archive".to_string(),
        ));
    };

    let KeyStoreEntry::PrivateKeyChain(chain) = entry else {
        unreachable!()
    };

    let certs = chain.chain();
    let Some(leaf) = certs.first() else {
        return Err(SignError::Pkcs12(
            "private key entry has no associated certificate".to_string(),
        ));
    };

    let cert_der = leaf.as_der().to_vec();
    let chain_der: Vec<Vec<u8>> = certs.iter().skip(1).map(|c| c.as_der().to_vec()).collect();
    let private_key_pkcs8_der = chain.key().to_vec();

    let (subject_cn, issuer_cn, not_before, not_after) = parse_cert_metadata(&cert_der)?;

    Ok(SigningIdentity {
        cert_der,
        chain_der,
        private_key_pkcs8_der,
        subject_cn,
        issuer_cn,
        not_before,
        not_after,
    })
}

/// Generate a self-signed ECDSA P-256 test `.p12` archive in 100% pure Rust (no C/OpenSSL deps).
pub fn generate_test_p12(common_name: &str, password: &str) -> Result<Vec<u8>> {
    let signing_key = SigningKey::random(&mut rand::rngs::OsRng);
    let pkcs8_der = signing_key
        .to_pkcs8_der()
        .map_err(|e| SignError::Key(format!("PKCS#8 encode: {e}")))?;
    let spki_der = signing_key
        .verifying_key()
        .to_public_key_der()
        .map_err(|e| SignError::Key(format!("SPKI encode: {e}")))?;

    // Random positive 16-byte serial number (clear top bit).
    let mut serial = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut serial);
    serial[0] &= 0x7F;
    if serial[0] == 0 {
        serial[0] = 0x01;
    }

    let sig_alg = der_seq(&[der_oid(OID_ECDSA_WITH_SHA256)]);
    let cn_name = der_seq(&[der_set(&[der_seq(&[
        der_oid(OID_CN),
        der_utf8_string(common_name),
    ])])]);

    let now = Utc::now();
    let nb = now - Duration::days(1);
    let na = now + Duration::days(365);
    let nb_der = UtcTime::from_unix_duration(std::time::Duration::from_secs(
        nb.timestamp().max(0) as u64,
    ))
    .map_err(|e| SignError::Certificate(format!("notBefore: {e}")))?
    .to_der()
    .map_err(|e| SignError::Certificate(e.to_string()))?;
    let na_der = UtcTime::from_unix_duration(std::time::Duration::from_secs(
        na.timestamp().max(0) as u64,
    ))
    .map_err(|e| SignError::Certificate(format!("notAfter: {e}")))?
    .to_der()
    .map_err(|e| SignError::Certificate(e.to_string()))?;
    let validity = der_seq(&[nb_der, na_der]);

    // Version v3 = [0] EXPLICIT INTEGER 2
    let version = der_tag_wrap(0xA0, &[0x02, 0x01, 0x02]);
    let serial_der = der_tag_wrap(Tag::Integer.into(), &serial);

    let tbs_der = der_seq(&[
        version,
        serial_der,
        sig_alg.clone(),
        cn_name.clone(), // issuer
        validity,
        cn_name, // subject
        spki_der.as_bytes().to_vec(),
    ]);

    let sig: DerSignature = signing_key.sign(&tbs_der);
    let mut bit_string_body = Vec::with_capacity(1 + sig.as_bytes().len());
    bit_string_body.push(0x00); // 0 unused bits
    bit_string_body.extend_from_slice(sig.as_bytes());
    let sig_bits = der_tag_wrap(Tag::BitString.into(), &bit_string_body);

    let cert_der = der_seq(&[tbs_der, sig_alg, sig_bits]);

    // Sanity-check the generated certificate parses cleanly with `x509-cert`.
    let _ = X509Cert::from_der(&cert_der)
        .map_err(|e| SignError::Certificate(format!("generated test cert invalid: {e}")))?;

    let p12_cert = Certificate::from_der(&cert_der)
        .map_err(|e| SignError::Pkcs12(format!("cert DER import: {e}")))?;
    let local_key_id: [u8; 8] = [0x56, 0x45, 0x4C, 0x4F, 0x50, 0x44, 0x46, 0x01];
    let chain = PrivateKeyChain::new(pkcs8_der.as_bytes().to_vec(), local_key_id, vec![p12_cert]);

    let mut ks = KeyStore::new();
    ks.add_entry(common_name, KeyStoreEntry::PrivateKeyChain(chain));
    ks.writer(password)
        .write()
        .map_err(|e| SignError::Pkcs12(format!("failed to serialize PKCS#12: {e}")))
}

fn der_oid(oid: ObjectIdentifier) -> Vec<u8> {
    der_tag_wrap(Tag::ObjectIdentifier.into(), oid.as_bytes())
}

fn der_utf8_string(s: &str) -> Vec<u8> {
    der_tag_wrap(Tag::Utf8String.into(), s.as_bytes())
}

fn der_seq(items: &[Vec<u8>]) -> Vec<u8> {
    der_tag_wrap(0x30, &items.concat())
}

fn der_set(items: &[Vec<u8>]) -> Vec<u8> {
    der_tag_wrap(0x31, &items.concat())
}

fn der_tag_wrap(tag: u8, body: &[u8]) -> Vec<u8> {
    let len = body.len();
    let mut out = Vec::with_capacity(1 + 5 + len);
    out.push(tag);
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xFF {
        out.push(0x81);
        out.push(len as u8);
    } else if len <= 0xFFFF {
        out.push(0x82);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0x84);
        out.extend_from_slice(&(len as u32).to_be_bytes());
    }
    out.extend_from_slice(body);
    out
}

pub(crate) fn parse_cert_metadata(cert_der: &[u8]) -> Result<(String, String, String, String)> {
    let cert = X509Cert::from_der(cert_der)
        .map_err(|e| SignError::Certificate(format!("invalid X.509 certificate: {e}")))?;
    let subject_cn = extract_cn(&cert.tbs_certificate.subject);
    let issuer_cn = extract_cn(&cert.tbs_certificate.issuer);
    let not_before = cert.tbs_certificate.validity.not_before.to_string();
    let not_after = cert.tbs_certificate.validity.not_after.to_string();
    Ok((subject_cn, issuer_cn, not_before, not_after))
}

pub(crate) fn extract_cn(name: &x509_cert::name::Name) -> String {
    for rdn in name.0.iter() {
        for atv in rdn.0.iter() {
            if atv.oid == OID_CN {
                if let Ok(s) = std::str::from_utf8(atv.value.value()) {
                    return s.to_owned();
                }
            }
        }
    }
    name.to_string()
}
