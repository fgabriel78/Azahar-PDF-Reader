//! Certificate revocation checking: OCSP (RFC 6960) and CRL (RFC 5280).
//! Responses/CRLs are parsed byte-exactly and their signatures verified against
//! the issuing CA (or an OCSP responder delegated by it).

use const_oid::ObjectIdentifier;
use sha1::{Digest as _, Sha1};

use crate::asn1::{self, parse_time, Tlv};
use crate::crypto::{self, OID_SHA1};
use crate::raw::RawCert;

const OID_OCSP_BASIC: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.6.1.5.5.7.48.1.1");
const OID_KP_OCSP_SIGNING: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.6.1.5.5.7.3.9");
const OID_CRL_REASON: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.29.21");

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CertRev {
    Good,
    Revoked { time: i64, reason: Option<String> },
}

pub(crate) fn reason_name(code: u8) -> String {
    match code {
        0 => "unspecified",
        1 => "keyCompromise",
        2 => "cACompromise",
        3 => "affiliationChanged",
        4 => "superseded",
        5 => "cessationOfOperation",
        6 => "certificateHold",
        8 => "removeFromCRL",
        9 => "privilegeWithdrawn",
        10 => "aACompromise",
        _ => return format!("reason {code}"),
    }
    .to_string()
}

fn strip_zeros(mut x: &[u8]) -> &[u8] {
    while x.len() > 1 && x[0] == 0 {
        x = &x[1..];
    }
    x
}

fn same_int(a: &[u8], b: &[u8]) -> bool {
    strip_zeros(a) == strip_zeros(b)
}

/// DER `OCSPRequest` for one certificate (SHA-1 CertID, as universally supported).
pub(crate) fn build_ocsp_request(cert: &RawCert<'_>, issuer: &RawCert<'_>) -> Vec<u8> {
    let cert_id = asn1::seq(&[
        asn1::alg_null(OID_SHA1),
        asn1::octets(&Sha1::digest(issuer.subject_raw)),
        asn1::octets(&Sha1::digest(issuer.spki_key_bits)),
        asn1::wrap(0x02, cert.serial),
    ]);
    asn1::seq(&[asn1::seq(&[asn1::seq(&[asn1::seq(&[cert_id])])])])
}

/// Validate a DER `OCSPResponse` (or bare `BasicOCSPResponse`) for `cert`.
pub(crate) fn check_ocsp_response(
    resp: &[u8],
    cert: &RawCert<'_>,
    issuer: &RawCert<'_>,
) -> Result<CertRev, String> {
    let outer = Tlv::parse_one(resp).ok_or("malformed OCSP response")?;
    let k = outer.children();
    let basic_der: Vec<u8> = if k.first().is_some_and(|t| t.tag == 0x0A) {
        let status = k[0].value.first().copied().unwrap_or(0xFF);
        if status != 0 {
            return Err(format!("OCSP responder status {status}"));
        }
        let rb = k.get(1).filter(|t| t.tag == 0xA0).ok_or("OCSP: no responseBytes")?;
        let rb = Tlv::parse_one(rb.value).ok_or("OCSP: bad responseBytes")?.children();
        if rb.first().and_then(|t| t.as_oid()) != Some(OID_OCSP_BASIC) {
            return Err("OCSP: unsupported response type".into());
        }
        rb.get(1).ok_or("OCSP: empty response")?.value.to_vec()
    } else {
        resp.to_vec()
    };
    let basic = Tlv::parse_one(&basic_der).ok_or("OCSP: bad BasicOCSPResponse")?;
    let bk = basic.children();
    let tbs = bk.first().ok_or("OCSP: no tbsResponseData")?;
    let sig_alg = bk
        .get(1)
        .and_then(|a| a.children().first().and_then(|o| o.as_oid()))
        .ok_or("OCSP: no signature algorithm")?;
    let sig = bk
        .get(2)
        .filter(|t| t.tag == 0x03)
        .and_then(|t| t.value.get(1..))
        .ok_or("OCSP: no signature")?;
    let resp_certs: Vec<&[u8]> = bk
        .get(3)
        .filter(|t| t.tag == 0xA0)
        .and_then(|t| Tlv::parse_one(t.value))
        .map(|s| s.children().iter().map(|c| c.raw).collect())
        .unwrap_or_default();

    // Signature: issuer itself, or a delegated responder issued by it with id-kp-OCSPSigning.
    let mut signed = crypto::verify_signature(issuer.spki_raw, sig_alg, None, tbs.raw, sig);
    if !signed {
        for rc in resp_certs.iter().filter_map(|d| RawCert::parse(d)) {
            let delegated = rc.issuer_raw == issuer.subject_raw
                && rc.ext_key_usages().is_some_and(|e| e.contains(&OID_KP_OCSP_SIGNING))
                && crypto::verify_signed_structure(rc.der, issuer.spki_raw);
            if delegated && crypto::verify_signature(rc.spki_raw, sig_alg, None, tbs.raw, sig) {
                signed = true;
                break;
            }
        }
    }
    if !signed {
        return Err("OCSP response signature not verifiable".into());
    }

    let mut tk = tbs.children();
    if tk.first().is_some_and(|t| t.tag == 0xA0) {
        tk.remove(0);
    }
    let responses = tk.get(2).ok_or("OCSP: no responses")?;
    for single in responses.children() {
        let s = single.children();
        let Some(cid) = s.first().map(|c| c.children()) else {
            continue;
        };
        if cid.len() < 4 || !same_int(cid[3].value, cert.serial) {
            continue;
        }
        let halg = cid[0].children().first().and_then(|o| o.as_oid()).unwrap_or(OID_SHA1);
        let key_hash = crypto::digest(halg, issuer.spki_key_bits).unwrap_or_default();
        let name_hash = crypto::digest(halg, issuer.subject_raw).unwrap_or_default();
        if cid[2].value != key_hash.as_slice() || cid[1].value != name_hash.as_slice() {
            continue;
        }
        let status = s.get(1).ok_or("OCSP: no certStatus")?;
        return match status.tag {
            0x80 => Ok(CertRev::Good),
            0xA1 => {
                let r = status.children();
                let time = r.first().and_then(parse_time).unwrap_or(0);
                let reason = r
                    .get(1)
                    .filter(|t| t.tag == 0xA0)
                    .and_then(|t| Tlv::parse_one(t.value))
                    .and_then(|e| e.value.first().copied())
                    .map(reason_name);
                Ok(CertRev::Revoked { time, reason })
            }
            _ => Err("OCSP responder does not know the certificate".into()),
        };
    }
    Err("OCSP response does not cover this certificate".into())
}

/// Validate a DER (or PEM) CRL issued by `issuer` and look up `cert`.
pub(crate) fn check_crl(
    crl: &[u8],
    cert: &RawCert<'_>,
    issuer: &RawCert<'_>,
) -> Result<CertRev, String> {
    let pem_der;
    let crl = if crl.starts_with(b"-----") {
        pem_der = crate::raw::pem_blocks(&String::from_utf8_lossy(crl))
            .into_iter()
            .next()
            .ok_or("bad PEM CRL")?;
        &pem_der[..]
    } else {
        crl
    };
    let outer = Tlv::parse_one(crl).ok_or("malformed CRL")?;
    let tbs = *outer.children().first().ok_or("CRL: no tbsCertList")?;
    let mut k = tbs.children();
    if k.first().is_some_and(|t| t.tag == 0x02) {
        k.remove(0);
    }
    let crl_issuer = k.get(1).ok_or("CRL: no issuer")?;
    if crl_issuer.raw != issuer.subject_raw {
        return Err("CRL issued by a different CA".into());
    }
    if !crypto::verify_signed_structure(crl, issuer.spki_raw) {
        return Err("CRL signature invalid".into());
    }
    for el in &k[3..] {
        if el.tag != 0x30 {
            continue;
        }
        for entry in el.children() {
            let e = entry.children();
            if e.first().is_some_and(|s| same_int(s.value, cert.serial)) {
                let time = e.get(1).and_then(parse_time).unwrap_or(0);
                let reason = e.get(2).and_then(|exts| {
                    exts.children().iter().find_map(|x| {
                        let xk = x.children();
                        if xk.first()?.as_oid()? != OID_CRL_REASON {
                            return None;
                        }
                        let v = Tlv::parse_one(xk.last()?.value)?;
                        v.value.first().copied().map(reason_name)
                    })
                });
                return Ok(CertRev::Revoked { time, reason });
            }
        }
    }
    Ok(CertRev::Good)
}

#[cfg(feature = "online")]
pub(crate) fn fetch_ocsp(cert: &RawCert<'_>, issuer: &RawCert<'_>) -> Result<CertRev, String> {
    let urls = cert.aia_uris(crate::raw::OID_AD_OCSP);
    if urls.is_empty() {
        return Err("no OCSP URL".into());
    }
    let req = build_ocsp_request(cert, issuer);
    let mut last = String::new();
    for url in urls.iter().filter(|u| u.starts_with("http")) {
        match crate::http::post(url, "application/ocsp-request", &req, 256 * 1024)
            .and_then(|resp| check_ocsp_response(&resp, cert, issuer))
        {
            Ok(r) => return Ok(r),
            Err(e) => last = e,
        }
    }
    Err(last)
}

#[cfg(feature = "online")]
pub(crate) fn fetch_crl(cert: &RawCert<'_>, issuer: &RawCert<'_>) -> Result<CertRev, String> {
    let urls = cert.crl_uris();
    let mut last = "no CRL distribution point".to_string();
    for url in urls.iter().filter(|u| u.starts_with("http")) {
        match crate::http::get(url, 40 * 1024 * 1024).and_then(|crl| check_crl(&crl, cert, issuer)) {
            Ok(r) => return Ok(r),
            Err(e) => last = e,
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{build_crl, gen_time, CertSpec, Pki};
    use crate::asn1::{oid, octets, seq, wrap};

    #[test]
    fn crl_detects_revoked_serial() {
        let pki = Pki::with_leaf(CertSpec::new("Revoked Signer").serial(4242));
        let leaf = RawCert::parse(&pki.leaf).unwrap();
        let inter = RawCert::parse(&pki.inter).unwrap();
        let when = chrono::Utc::now() - chrono::Duration::hours(2);
        let crl = build_crl(&pki.inter, &pki.inter_key, &[(4242, when)]);
        match check_crl(&crl, &leaf, &inter).unwrap() {
            CertRev::Revoked { time, .. } => assert_eq!(time, when.timestamp()),
            other => panic!("{other:?}"),
        }
        let clean = build_crl(&pki.inter, &pki.inter_key, &[(1, when)]);
        assert_eq!(check_crl(&clean, &leaf, &inter).unwrap(), CertRev::Good);
        // CRL signed by the wrong key is rejected.
        let forged = build_crl(&pki.inter, &pki.root_key, &[]);
        assert!(check_crl(&forged, &leaf, &inter).is_err());
    }

    #[test]
    fn ocsp_response_signed_by_issuer() {
        use signature::Signer;
        let pki = Pki::new();
        let leaf = RawCert::parse(&pki.leaf).unwrap();
        let inter = RawCert::parse(&pki.inter).unwrap();
        let req = build_ocsp_request(&leaf, &inter);
        let cert_id = Tlv::parse_one(&req).unwrap().children()[0].children()[0].children()[0]
            .children()[0]
            .raw
            .to_vec();
        let now = chrono::Utc::now();
        let single = seq(&[cert_id, vec![0x80, 0x00], gen_time(now)]);
        let tbs = seq(&[
            wrap(0xA2, &octets(&Sha1::digest(inter.spki_key_bits))),
            gen_time(now),
            seq(&[single]),
        ]);
        let sig: p256::ecdsa::DerSignature = pki.inter_key.sign(&tbs);
        let mut bits = vec![0];
        bits.extend_from_slice(sig.as_bytes());
        let basic = seq(&[tbs, seq(&[oid(crypto::OID_ECDSA_WITH_SHA256)]), wrap(0x03, &bits)]);
        let resp = seq(&[
            vec![0x0A, 0x01, 0x00],
            wrap(0xA0, &seq(&[oid(OID_OCSP_BASIC), octets(&basic)])),
        ]);
        assert_eq!(check_ocsp_response(&resp, &leaf, &inter).unwrap(), CertRev::Good);
        // Same response is not valid for another issuer key.
        let root = RawCert::parse(&pki.root).unwrap();
        assert!(check_ocsp_response(&resp, &leaf, &root).is_err());
    }
}
