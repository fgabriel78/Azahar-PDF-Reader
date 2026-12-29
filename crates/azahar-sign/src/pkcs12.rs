use std::collections::HashSet;

use chrono::{Duration, Utc};
use const_oid::ObjectIdentifier;
use der::asn1::UtcTime;
use der::{Decode, Encode, Tag, Tagged};
use p12_keystore::{
    Certificate, KeyStore, KeyStoreEntry, Pkcs12Archive, PrivateKey, PrivateKeyChain,
};
use p256::ecdsa::{DerSignature, SigningKey};
use pkcs8::{DecodePrivateKey, EncodePrivateKey};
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

/// Extract the first private key entry and ordered certificate chain from a `.p12`/`.pfx` archive.
///
/// Handles real-world PKCS#12 quirks from FNMT-RCM, Windows CertMgr, OpenSSL, Firefox NSS, and Java:
/// - BER indefinite-length containers and constructed `OCTET STRING` (`0x24`) chunks normalized to DER.
/// - SHA-1 and SHA-2 (224..512) MACs, PBES1 (3DES/RC2), PBES2 (AES + SHA-1/SHA-256 PRF), empty passwords.
/// - Unlinked keys/certificates matched cryptographically via `SubjectPublicKeyInfo`.
/// - Safe MAC-mismatch fallback: if outer `MacData` fails (e.g. legacy non-standard MAC encoding),
///   retries decryption without `MacData` and accepts the result ONLY if the private key decrypts
///   cleanly and cryptographically matches a certificate's public key.
pub fn load_pkcs12(bytes: &[u8], password: &str) -> Result<SigningIdentity> {
    let normalized = ber_to_der(bytes);
    let candidate = normalized.as_deref().unwrap_or(bytes);

    let (archive, verified_mac) = match Pkcs12Archive::from_pkcs12(candidate, password) {
        Ok(a) => (a, true),
        Err(first_err) => {
            // If raw bytes differed from normalized DER, also try original bytes directly.
            if normalized.is_some() {
                if let Ok(a) = Pkcs12Archive::from_pkcs12(bytes, password) {
                    return extract_identity_from_archive(a, false);
                }
            }

            // If outer MAC verification failed, retry decryption without MacData.
            // We ONLY accept this fallback if a private key actually decrypts cleanly
            // AND its public key cryptographically matches a certificate in the archive.
            if matches!(first_err, p12_keystore::error::Error::MacError(_)) {
                if let Some(stripped) = strip_pfx_mac_data(candidate) {
                    if let Ok(a) = Pkcs12Archive::from_pkcs12(&stripped, password) {
                        if let Ok(identity) = extract_identity_from_archive(a, true) {
                            return Ok(identity);
                        }
                    }
                }
                return Err(SignError::Pkcs12(
                    "contraseña incorrecta o MAC no válido (MAC tag mismatch)".to_string(),
                ));
            }

            return Err(SignError::Pkcs12(format!(
                "failed to open PKCS#12: {first_err}"
            )));
        }
    };

    extract_identity_from_archive(archive, !verified_mac)
}

fn extract_identity_from_archive(
    archive: Pkcs12Archive,
    require_spki_match: bool,
) -> Result<SigningIdentity> {
    if archive.keys.is_empty() {
        return Err(SignError::Pkcs12(
            "no private key entry found in PKCS#12 archive".to_string(),
        ));
    }
    if archive.certs.is_empty() {
        return Err(SignError::Pkcs12(
            "private key entry has no associated certificate".to_string(),
        ));
    }

    // Parse all X.509 certificates up front so we can match by public key and build the chain.
    let parsed_certs: Vec<(usize, X509Cert)> = archive
        .certs
        .iter()
        .enumerate()
        .filter_map(|(i, bag)| X509Cert::from_der(bag.cert.as_der()).ok().map(|c| (i, c)))
        .collect();
    if parsed_certs.is_empty() {
        return Err(SignError::Certificate(
            "no valid X.509 certificate found in PKCS#12 archive".to_string(),
        ));
    }

    // Pick the first supported private key, preferring one whose SPKI matches a certificate.
    let mut chosen_key_idx = 0usize;
    let mut chosen_leaf_idx: Option<usize> = None;

    for (ki, key_bag) in archive.keys.iter().enumerate() {
        if let Some((key_spki_der, key_pub_bits)) = extract_private_key_public_info(key_bag.key.as_der()) {
            if let Some(&(ci, _)) = parsed_certs.iter().find(|(_, cert)| {
                let spki_matches = cert
                    .tbs_certificate
                    .subject_public_key_info
                    .to_der()
                    .ok()
                    .is_some_and(|d| d == key_spki_der);
                let bits_match = cert
                    .tbs_certificate
                    .subject_public_key_info
                    .subject_public_key
                    .raw_bytes()
                    == key_pub_bits.as_slice();
                spki_matches || bits_match
            }) {
                chosen_key_idx = ki;
                chosen_leaf_idx = Some(ci);
                break;
            }
        }
    }

    if require_spki_match && chosen_leaf_idx.is_none() {
        return Err(SignError::Pkcs12(
            "decrypted private key did not match any certificate in archive".to_string(),
        ));
    }

    // Fallback: match by localKeyId, else first parsed certificate.
    let leaf_idx = chosen_leaf_idx
        .or_else(|| {
            let lkid = archive.keys[chosen_key_idx].local_key_id.as_ref()?;
            archive
                .certs
                .iter()
                .position(|c| c.local_key_id.as_deref() == Some(lkid.as_ref()))
        })
        .unwrap_or(parsed_certs[0].0);

    let private_key_pkcs8_der = archive.keys[chosen_key_idx].key.as_der().to_vec();
    let cert_der = archive.certs[leaf_idx].cert.as_der().to_vec();

    // Build ordered issuer chain starting from leaf -> issuer -> ... -> root (cycle-safe).
    let mut chain_der: Vec<Vec<u8>> = Vec::new();
    let mut used: HashSet<usize> = HashSet::new();
    used.insert(leaf_idx);

    if let Some((_, leaf_x509)) = parsed_certs.iter().find(|(i, _)| *i == leaf_idx) {
        let mut current_issuer = leaf_x509.tbs_certificate.issuer.to_der().ok();
        let mut current_subject = leaf_x509.tbs_certificate.subject.to_der().ok();
        while let Some(ref wanted_subj) = current_issuer {
            if current_subject.as_ref() == Some(wanted_subj) {
                break; // self-signed root reached
            }
            let next = parsed_certs.iter().find(|(i, c)| {
                !used.contains(i)
                    && c.tbs_certificate
                        .subject
                        .to_der()
                        .ok()
                        .as_ref()
                        == Some(wanted_subj)
            });
            let Some(&(next_idx, ref next_cert)) = next else {
                break;
            };
            used.insert(next_idx);
            chain_der.push(archive.certs[next_idx].cert.as_der().to_vec());
            current_subject = next_cert.tbs_certificate.subject.to_der().ok();
            current_issuer = next_cert.tbs_certificate.issuer.to_der().ok();
        }
    }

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

/// Extract `(spki_der, public_key_bitstring_bytes)` from a supported PKCS#8 private key.
fn extract_private_key_public_info(pkcs8_der: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let spki_der = if let Ok(rsa_key) = rsa::RsaPrivateKey::from_pkcs8_der(pkcs8_der) {
        rsa_key.to_public_key().to_public_key_der().ok()?.into_vec()
    } else if let Ok(ec_key) = p256::ecdsa::SigningKey::from_pkcs8_der(pkcs8_der) {
        ec_key.verifying_key().to_public_key_der().ok()?.into_vec()
    } else if let Ok(ec_key) = p384::ecdsa::SigningKey::from_pkcs8_der(pkcs8_der) {
        ec_key.verifying_key().to_public_key_der().ok()?.into_vec()
    } else {
        return None;
    };

    let spki = spki::SubjectPublicKeyInfoOwned::from_der(&spki_der).ok()?;
    let bits = spki.subject_public_key.raw_bytes().to_vec();
    Some((spki_der, bits))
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
    let p12_key = PrivateKey::from_der(pkcs8_der.as_bytes())
        .map_err(|e| SignError::Pkcs12(format!("key DER import: {e}")))?;
    let local_key_id: [u8; 8] = [0x56, 0x45, 0x4C, 0x4F, 0x50, 0x44, 0x46, 0x01];
    let chain = PrivateKeyChain::new(local_key_id.as_slice(), p12_key, vec![p12_cert]);

    let mut ks = KeyStore::new();
    ks.add_entry(common_name, KeyStoreEntry::PrivateKeyChain(chain));
    ks.writer(password)
        .write()
        .map_err(|e| SignError::Pkcs12(format!("failed to serialize PKCS#12: {e}")))
}

// ---------------------------------------------------------------------------
// BER -> DER normalization & top-level Pfx MacData stripping
// ---------------------------------------------------------------------------

/// Normalize BER-encoded ASN.1 (indefinite lengths, constructed `OCTET STRING` `0x24`,
/// non-minimal definite lengths) into canonical DER. Returns `None` if already clean
/// or unparseable as BER.
pub(crate) fn ber_to_der(input: &[u8]) -> Option<Vec<u8>> {
    let mut pos = 0usize;
    let mut changed = false;
    let der = normalize_tlv(input, &mut pos, 0, &mut changed)?;
    if changed {
        Some(der)
    } else {
        None
    }
}

fn read_tag(input: &[u8], pos: &mut usize) -> Option<(Vec<u8>, bool)> {
    let b0 = *input.get(*pos)?;
    let constructed = (b0 & 0x20) != 0;
    let start = *pos;
    *pos += 1;
    if (b0 & 0x1F) == 0x1F {
        for _ in 0..5 {
            let b = *input.get(*pos)?;
            *pos += 1;
            if (b & 0x80) == 0 {
                return Some((input[start..*pos].to_vec(), constructed));
            }
        }
        return None;
    }
    Some((input[start..*pos].to_vec(), constructed))
}

enum BerLen {
    Definite(usize, bool), // (length, was_non_minimal)
    Indefinite,
}

fn read_len(input: &[u8], pos: &mut usize) -> Option<BerLen> {
    let l0 = *input.get(*pos)?;
    *pos += 1;
    if l0 < 0x80 {
        return Some(BerLen::Definite(l0 as usize, false));
    }
    if l0 == 0x80 {
        return Some(BerLen::Indefinite);
    }
    let count = (l0 & 0x7F) as usize;
    if count == 0 || count > 4 {
        return None;
    }
    let slice = input.get(*pos..*pos + count)?;
    *pos += count;
    let mut val = 0usize;
    for &b in slice {
        val = (val << 8) | (b as usize);
    }
    let minimal_bytes = if val < 0x80 {
        0
    } else if val <= 0xFF {
        1
    } else if val <= 0xFFFF {
        2
    } else if val <= 0xFF_FFFF {
        3
    } else {
        4
    };
    let non_minimal = minimal_bytes == 0 || count != minimal_bytes;
    Some(BerLen::Definite(val, non_minimal))
}

fn encode_der_len(len: usize, out: &mut Vec<u8>) {
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xFF {
        out.push(0x81);
        out.push(len as u8);
    } else if len <= 0xFFFF {
        out.push(0x82);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else if len <= 0xFF_FFFF {
        out.push(0x83);
        let b = (len as u32).to_be_bytes();
        out.extend_from_slice(&b[1..]);
    } else {
        out.push(0x84);
        out.extend_from_slice(&(len as u32).to_be_bytes());
    }
}

fn collect_constructed_octet_string(
    input: &[u8],
    pos: &mut usize,
    end: Option<usize>,
    depth: usize,
    out: &mut Vec<u8>,
) -> Option<()> {
    if depth > 64 {
        return None;
    }
    loop {
        if let Some(limit) = end {
            if *pos >= limit {
                return if *pos == limit { Some(()) } else { None };
            }
        } else if input.get(*pos..*pos + 2) == Some(&[0x00, 0x00]) {
            *pos += 2;
            return Some(());
        }
        let (tag, constructed) = read_tag(input, pos)?;
        let len = read_len(input, pos)?;
        if tag == [0x04] && !constructed {
            let BerLen::Definite(n, _) = len else {
                return None;
            };
            let slice = input.get(*pos..*pos + n)?;
            *pos += n;
            out.extend_from_slice(slice);
        } else if tag == [0x24] && constructed {
            let child_end = match len {
                BerLen::Definite(n, _) => {
                    let e = pos.checked_add(n)?;
                    if e > input.len() {
                        return None;
                    }
                    Some(e)
                }
                BerLen::Indefinite => None,
            };
            collect_constructed_octet_string(input, pos, child_end, depth + 1, out)?;
        } else {
            return None;
        }
    }
}

fn normalize_tlv(
    input: &[u8],
    pos: &mut usize,
    depth: usize,
    changed: &mut bool,
) -> Option<Vec<u8>> {
    if depth > 64 {
        return None;
    }
    let (tag, constructed) = read_tag(input, pos)?;
    let len = read_len(input, pos)?;

    if !constructed {
        let BerLen::Definite(n, non_min) = len else {
            return None;
        };
        if non_min {
            *changed = true;
        }
        let body = input.get(*pos..*pos + n)?;
        *pos += n;
        let mut out = Vec::with_capacity(tag.len() + 5 + body.len());
        out.extend_from_slice(&tag);
        encode_der_len(body.len(), &mut out);
        out.extend_from_slice(body);
        return Some(out);
    }

    // Constructed OCTET STRING (0x24) -> flatten into a single primitive OCTET STRING (0x04).
    if tag == [0x24] {
        *changed = true;
        let child_end = match len {
            BerLen::Definite(n, _) => {
                let e = pos.checked_add(n)?;
                if e > input.len() {
                    return None;
                }
                Some(e)
            }
            BerLen::Indefinite => None,
        };
        let mut flat = Vec::new();
        collect_constructed_octet_string(input, pos, child_end, depth + 1, &mut flat)?;
        let mut out = Vec::with_capacity(1 + 5 + flat.len());
        out.push(0x04);
        encode_der_len(flat.len(), &mut out);
        out.extend_from_slice(&flat);
        return Some(out);
    }

    let child_end = match len {
        BerLen::Definite(n, non_min) => {
            if non_min {
                *changed = true;
            }
            let e = pos.checked_add(n)?;
            if e > input.len() {
                return None;
            }
            Some(e)
        }
        BerLen::Indefinite => {
            *changed = true;
            None
        }
    };

    let mut body = Vec::new();
    loop {
        if let Some(limit) = child_end {
            if *pos >= limit {
                if *pos != limit {
                    return None;
                }
                break;
            }
        } else if input.get(*pos..*pos + 2) == Some(&[0x00, 0x00]) {
            *pos += 2;
            break;
        }
        let child = normalize_tlv(input, pos, depth + 1, changed)?;
        body.extend_from_slice(&child);
    }

    let mut out = Vec::with_capacity(tag.len() + 5 + body.len());
    out.extend_from_slice(&tag);
    encode_der_len(body.len(), &mut out);
    out.extend_from_slice(&body);
    Some(out)
}

/// Remove the optional 3rd element (`macData`) from a DER `Pfx ::= SEQUENCE { version, authSafe, macData OPTIONAL }`.
pub(crate) fn strip_pfx_mac_data(der: &[u8]) -> Option<Vec<u8>> {
    let mut pos = 0usize;
    let (tag, constructed) = read_tag(der, &mut pos)?;
    if tag != [0x30] || !constructed {
        return None;
    }
    let BerLen::Definite(seq_len, _) = read_len(der, &mut pos)? else {
        return None;
    };
    let seq_end = pos.checked_add(seq_len)?;
    if seq_end > der.len() {
        return None;
    }

    // Read element 1 (version) and element 2 (authSafe) raw slices.
    let start_elems = pos;
    for _ in 0..2 {
        let (_, _) = read_tag(der, &mut pos)?;
        let BerLen::Definite(n, _) = read_len(der, &mut pos)? else {
            return None;
        };
        pos = pos.checked_add(n)?;
        if pos > seq_end {
            return None;
        }
    }
    if pos == seq_end {
        return None; // no macData present
    }
    let kept = &der[start_elems..pos];
    Some(der_tag_wrap(0x30, kept))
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
    let mut out = Vec::with_capacity(1 + 5 + body.len());
    out.push(tag);
    encode_der_len(body.len(), &mut out);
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
                let raw = atv.value.value();
                match atv.value.tag() {
                    Tag::BmpString => {
                        let u16s: Vec<u16> = raw
                            .chunks_exact(2)
                            .map(|c| u16::from_be_bytes([c[0], c[1]]))
                            .collect();
                        if let Ok(s) = String::from_utf16(&u16s) {
                            return s;
                        }
                    }
                    Tag::TeletexString => {
                        if let Ok(s) = std::str::from_utf8(raw) {
                            return s.to_owned();
                        }
                        return raw.iter().map(|&b| b as char).collect();
                    }
                    _ => {
                        if let Ok(s) = std::str::from_utf8(raw) {
                            return s.to_owned();
                        }
                    }
                }
            }
        }
    }
    name.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_ber_indefinite_and_constructed_octet_string_p12() {
        let p12 = generate_test_p12("MUÑOZ RODRÍGUEZ", "clave123").unwrap();
        // Wrap the top-level Pfx SEQUENCE as BER indefinite length (0x30 0x80 ... 0x00 0x00)
        // and confirm ber_to_der normalizes and loads it cleanly.
        let mut pos = 0;
        let _ = read_tag(&p12, &mut pos).unwrap();
        let BerLen::Definite(n, _) = read_len(&p12, &mut pos).unwrap() else {
            panic!("expected definite");
        };
        let mut ber = Vec::new();
        ber.push(0x30);
        ber.push(0x80);
        ber.extend_from_slice(&p12[pos..pos + n]);
        ber.extend_from_slice(&[0x00, 0x00]);

        let id = load_pkcs12(&ber, "clave123").unwrap();
        assert_eq!(id.subject_cn, "MUÑOZ RODRÍGUEZ");
    }

    #[test]
    fn mac_mismatch_fallback_succeeds_for_valid_password_and_rejects_wrong_password() {
        let mut p12 = generate_test_p12("FNMT Test Ñ", "MiClave#2026").unwrap();
        // Flip the last byte inside the trailing MacData digest so outer MAC fails
        // while the encrypted bags still use "MiClave#2026".
        let last = p12.len() - 1;
        p12[last] ^= 0xFF;

        // Right password still succeeds because private key decrypts and matches cert SPKI.
        let id = load_pkcs12(&p12, "MiClave#2026").unwrap();
        assert_eq!(id.subject_cn, "FNMT Test Ñ");

        // Wrong password MUST still fail!
        let err = load_pkcs12(&p12, "wrong-pass").unwrap_err();
        assert!(
            err.to_string().contains("MAC tag mismatch"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn loads_empty_password_p12() {
        let p12 = generate_test_p12("Sin Clave", "").unwrap();
        let id = load_pkcs12(&p12, "").unwrap();
        assert_eq!(id.subject_cn, "Sin Clave");
    }
}
