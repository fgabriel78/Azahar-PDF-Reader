//! RFC 3161 time-stamping (PAdES-B-T signature timestamps).

use const_oid::ObjectIdentifier;

use crate::asn1::{self, format_unix, parse_time, Tlv};
use crate::crypto::{self, OID_SHA256};
use crate::raw::{RawCert, RawSignedData, OID_MESSAGE_DIGEST};
use crate::{Result, SignError};

/// `id-aa-signatureTimeStampToken` unsigned attribute (RFC 3161 Appendix A).
pub const OID_SIGNATURE_TIMESTAMP_TOKEN: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.16.2.14");
pub(crate) const OID_CT_TSTINFO: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.16.1.4");
pub(crate) const OID_KP_TIMESTAMPING: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.3.6.1.5.5.7.3.8");

/// Default public TSA used when the user enables timestamps without changing the URL.
pub const DEFAULT_TSA_URL: &str = "http://timestamp.digicert.com";

/// Source of RFC 3161 timestamp tokens.
pub trait TimestampProvider {
    /// Return a DER `TimeStampToken` (CMS `ContentInfo`) whose message imprint is
    /// `sha256_imprint` (SHA-256 of the data being timestamped).
    fn timestamp(&self, sha256_imprint: &[u8; 32]) -> Result<Vec<u8>>;
}

/// Build a DER `TimeStampReq` for a SHA-256 imprint, requesting the TSA certificate.
pub(crate) fn build_request(sha256_imprint: &[u8; 32], nonce: u64) -> Vec<u8> {
    asn1::seq(&[
        asn1::uint(&[1]),
        asn1::seq(&[asn1::alg_null(OID_SHA256), asn1::octets(sha256_imprint)]),
        asn1::uint(&nonce.to_be_bytes()),
        vec![0x01, 0x01, 0xFF], // certReq TRUE
    ])
}

/// Extract the `TimeStampToken` from a DER `TimeStampResp`, checking the PKI status.
pub(crate) fn parse_response(resp: &[u8]) -> Result<Vec<u8>> {
    let err = |m: &str| SignError::Timestamp(m.to_string());
    let outer = Tlv::parse_one(resp).ok_or_else(|| err("malformed TimeStampResp"))?;
    let k = outer.children();
    let status_info = k.first().ok_or_else(|| err("missing PKIStatusInfo"))?.children();
    let status = status_info
        .first()
        .filter(|t| t.tag == 0x02)
        .and_then(|t| t.value.last().copied())
        .ok_or_else(|| err("missing PKIStatus"))?;
    if status > 1 {
        let text = status_info
            .get(1)
            .and_then(|s| s.children().first().map(|u| String::from_utf8_lossy(u.value).into_owned()))
            .unwrap_or_default();
        return Err(err(&format!("TSA rejected the request (status {status}) {text}")));
    }
    let token = k.get(1).ok_or_else(|| err("response has no token"))?;
    Ok(token.raw.to_vec())
}

/// Verified details of an RFC 3161 token embedded in a signature.
#[derive(Debug, Clone, Default)]
pub struct TimestampInfo {
    /// `genTime` as Unix seconds.
    pub time_unix: i64,
    /// `genTime` formatted as `YYYY-MM-DD HH:MM:SS UTC`.
    pub time: String,
    pub tsa_name: Option<String>,
    /// Imprint matches and token signature verified.
    pub valid: bool,
    pub error: Option<String>,
    /// TSA signing certificate (DER), if embedded.
    pub tsa_cert_der: Option<Vec<u8>>,
    /// Every certificate embedded in the token.
    pub tsa_certs_der: Vec<Vec<u8>>,
    /// Filled by trust evaluation: whether the TSA chains to a trust anchor.
    pub tsa_trusted: Option<bool>,
}

struct TokenParts {
    imprint_alg: ObjectIdentifier,
    imprint: Vec<u8>,
    gen_time: i64,
    info: TimestampInfo,
}

fn inspect_token(token: &[u8]) -> std::result::Result<TokenParts, String> {
    let owned;
    let token = if Tlv::parse_one(token).is_some_and(|t| t.raw.len() == token.len()) {
        token
    } else {
        owned = crate::pkcs12::ber_to_der(token).ok_or("token is not valid BER")?;
        &owned[..]
    };
    let sd = RawSignedData::parse_content_info(token).ok_or("token is not CMS SignedData")?;
    if sd.econtent_type != OID_CT_TSTINFO {
        return Err("token content is not TSTInfo".into());
    }
    let econtent = sd.econtent.ok_or("token has no TSTInfo")?;
    let tst = Tlv::parse_one(econtent).ok_or("malformed TSTInfo")?;
    let k = tst.children();
    let mi = k.get(2).ok_or("TSTInfo: missing messageImprint")?.children();
    let imprint_alg = mi
        .first()
        .and_then(|a| a.children().first().and_then(|o| o.as_oid()))
        .ok_or("TSTInfo: bad hash algorithm")?;
    let imprint = mi.get(1).ok_or("TSTInfo: missing hash")?.value.to_vec();
    let gen_time = k.get(4).and_then(parse_time).ok_or("TSTInfo: bad genTime")?;

    let mut info = TimestampInfo {
        time_unix: gen_time,
        time: format_unix(gen_time),
        tsa_certs_der: sd.certs.iter().map(|c| c.to_vec()).collect(),
        ..Default::default()
    };
    let si = sd.signers.first().ok_or("token has no SignerInfo")?;
    let cert = sd.signer_cert(si).ok_or("TSA certificate not embedded in token")?;
    let rc = RawCert::parse(cert).ok_or("bad TSA certificate")?;
    info.tsa_name = Some(rc.subject_cn());
    info.tsa_cert_der = Some(cert.to_vec());

    let md_attr = si.signed_attr(OID_MESSAGE_DIGEST).ok_or("token: no messageDigest")?;
    let md = md_attr.values.first().map(|v| v.value).unwrap_or_default();
    let expected = crypto::digest(si.digest_alg, econtent).ok_or("token: unsupported digest")?;
    if md != expected.as_slice() {
        return Err("token messageDigest does not match TSTInfo".into());
    }
    let signed = si.signed_attrs_for_verify().ok_or("token: no signed attributes")?;
    if !crypto::verify_signature(rc.spki_raw, si.sig_alg, Some(si.digest_alg), &signed, si.signature) {
        return Err("token signature is invalid".into());
    }
    if let Some(ekus) = rc.ext_key_usages() {
        if !ekus.contains(&OID_KP_TIMESTAMPING) {
            return Err("TSA certificate lacks timeStamping EKU".into());
        }
    }
    Ok(TokenParts { imprint_alg, imprint, gen_time, info })
}

/// Verify a timestamp token against the bytes it is supposed to cover
/// (the SignerInfo signature value for PAdES-B-T).
pub(crate) fn verify_timestamp_token(token: &[u8], covered: &[u8]) -> TimestampInfo {
    match inspect_token(token) {
        Ok(p) => {
            let mut info = p.info;
            match crypto::digest(p.imprint_alg, covered) {
                Some(h) if h == p.imprint => info.valid = true,
                Some(_) => info.error = Some("timestamp imprint does not match signature".into()),
                None => info.error = Some("unsupported imprint hash algorithm".into()),
            }
            info.time_unix = p.gen_time;
            info
        }
        Err(e) => {
            // Still surface the time if the TSTInfo could be read.
            TimestampInfo { error: Some(e), ..Default::default() }
        }
    }
}

fn check_token_for_imprint(token: &[u8], imprint: &[u8; 32]) -> Result<()> {
    let p = inspect_token(token).map_err(SignError::Timestamp)?;
    if p.imprint_alg != OID_SHA256 || p.imprint != imprint {
        return Err(SignError::Timestamp("TSA returned a token for different data".into()));
    }
    Ok(())
}

/// RFC 3161 client over HTTP(S).
#[cfg(feature = "online")]
#[derive(Debug, Clone)]
pub struct HttpTsa {
    pub url: String,
}

#[cfg(feature = "online")]
impl HttpTsa {
    pub fn new(url: impl Into<String>) -> Self {
        Self { url: url.into() }
    }
}

#[cfg(feature = "online")]
impl TimestampProvider for HttpTsa {
    fn timestamp(&self, sha256_imprint: &[u8; 32]) -> Result<Vec<u8>> {
        let nonce: u64 = rand::random::<u64>() >> 1;
        let req = build_request(sha256_imprint, nonce);
        let resp = crate::http::post(&self.url, "application/timestamp-query", &req, 256 * 1024)
            .map_err(SignError::Network)?;
        let token = parse_response(&resp)?;
        check_token_for_imprint(&token, sha256_imprint)?;
        Ok(token)
    }
}

/// In-process TSA for tests: a self-signed P-256 certificate with the timeStamping EKU.
#[cfg(test)]
pub(crate) struct LocalTsa {
    pub cert_der: Vec<u8>,
    pub key: p256::ecdsa::SigningKey,
    pub gen_time: chrono::DateTime<chrono::Utc>,
}

#[cfg(test)]
impl LocalTsa {
    pub fn new() -> Self {
        let (cert_der, key) = crate::testutil::CertSpec::new("Local Test TSA")
            .eku(OID_KP_TIMESTAMPING)
            .build_self_signed();
        Self { cert_der, key, gen_time: chrono::Utc::now() }
    }

    fn token(&self, imprint: &[u8; 32]) -> Vec<u8> {
        use sha2::Digest;
        use signature::Signer;
        let gen = self.gen_time.format("%Y%m%d%H%M%SZ").to_string();
        let tst = asn1::seq(&[
            asn1::uint(&[1]),
            asn1::oid(ObjectIdentifier::new_unwrap("1.2.3.4.1")),
            asn1::seq(&[asn1::alg_null(OID_SHA256), asn1::octets(imprint)]),
            asn1::uint(&[0x2A]),
            asn1::wrap(0x18, gen.as_bytes()),
        ]);
        let rc = RawCert::parse(&self.cert_der).unwrap();
        let md = sha2::Sha256::digest(&tst);
        let attrs = [
            asn1::seq(&[
                asn1::oid(ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.3")),
                asn1::set(&[asn1::oid(OID_CT_TSTINFO)]),
            ]),
            asn1::seq(&[asn1::oid(OID_MESSAGE_DIGEST), asn1::set(&[asn1::octets(&md)])]),
        ];
        let signed = asn1::set(&attrs);
        let sig: p256::ecdsa::DerSignature = self.key.sign(&signed);
        let si = asn1::seq(&[
            asn1::uint(&[1]),
            asn1::seq(&[rc.issuer_raw.to_vec(), asn1::wrap(0x02, rc.serial)]),
            asn1::alg_null(OID_SHA256),
            asn1::wrap(0xA0, &attrs.concat()),
            asn1::seq(&[asn1::oid(crypto::OID_ECDSA_WITH_SHA256)]),
            asn1::octets(sig.as_bytes()),
        ]);
        let sd = asn1::seq(&[
            asn1::uint(&[3]),
            asn1::set(&[asn1::alg_null(OID_SHA256)]),
            asn1::seq(&[asn1::oid(OID_CT_TSTINFO), asn1::wrap(0xA0, &asn1::octets(&tst))]),
            asn1::wrap(0xA0, &self.cert_der),
            asn1::set(&[si]),
        ]);
        asn1::seq(&[asn1::oid(crate::raw::OID_SIGNED_DATA), asn1::wrap(0xA0, &sd)])
    }

    /// A full `TimeStampResp` as an HTTP TSA would return it.
    pub fn response(&self, imprint: &[u8; 32]) -> Vec<u8> {
        asn1::seq(&[asn1::seq(&[asn1::uint(&[0])]), self.token(imprint)])
    }
}

#[cfg(test)]
impl TimestampProvider for LocalTsa {
    fn timestamp(&self, sha256_imprint: &[u8; 32]) -> Result<Vec<u8>> {
        let token = parse_response(&self.response(sha256_imprint))?;
        check_token_for_imprint(&token, sha256_imprint)?;
        Ok(token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::Digest;

    #[test]
    fn local_tsa_token_round_trip() {
        let tsa = LocalTsa::new();
        let data = b"signature value bytes";
        let imprint: [u8; 32] = sha2::Sha256::digest(data).into();
        let token = tsa.timestamp(&imprint).unwrap();
        let info = verify_timestamp_token(&token, data);
        assert!(info.valid, "{:?}", info.error);
        assert_eq!(info.tsa_name.as_deref(), Some("Local Test TSA"));
        assert!((info.time_unix - tsa.gen_time.timestamp()).abs() <= 1);

        let bad = verify_timestamp_token(&token, b"other data");
        assert!(!bad.valid);
        let req = build_request(&imprint, 7);
        assert!(Tlv::parse_one(&req).is_some());
    }

    #[test]
    fn rejected_response_is_error() {
        let resp = asn1::seq(&[asn1::seq(&[asn1::uint(&[2])])]);
        assert!(parse_response(&resp).is_err());
    }

    #[cfg(feature = "online")]
    #[test]
    #[ignore = "network"]
    fn digicert_tsa_online() {
        let data = b"hello";
        let imprint: [u8; 32] = sha2::Sha256::digest(data).into();
        let token = HttpTsa::new(DEFAULT_TSA_URL).timestamp(&imprint).unwrap();
        let info = verify_timestamp_token(&token, data);
        assert!(info.valid, "{:?}", info.error);
    }
}
