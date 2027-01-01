//! Raw (byte-exact) views of CMS `SignedData` and X.509 certificates, built on
//! [`crate::asn1::Tlv`]. Used where the typed `cms` / `x509-cert` decoders are
//! either too strict (BER from some TSAs) or hide the exact bytes we must hash.

use const_oid::ObjectIdentifier;
use der::Decode;

use crate::asn1::{parse_time, Tlv};
use crate::pkcs12::extract_cn;

pub(crate) const OID_SIGNED_DATA: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.113549.1.7.2");
pub(crate) const OID_MESSAGE_DIGEST: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.4");
pub(crate) const OID_SIGNING_TIME: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.5");

pub(crate) const OID_EXT_SKI: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.29.14");
pub(crate) const OID_EXT_KEY_USAGE: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.29.15");
pub(crate) const OID_EXT_BASIC_CONSTRAINTS: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("2.5.29.19");
pub(crate) const OID_EXT_CRL_DP: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.29.31");
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const OID_EXT_AKI: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.29.35");
pub(crate) const OID_EXT_EKU: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.29.37");
pub(crate) const OID_EXT_AIA: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.3.6.1.5.5.7.1.1");
pub(crate) const OID_AD_OCSP: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.3.6.1.5.5.7.48.1");
pub(crate) const OID_AD_CA_ISSUERS: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.3.6.1.5.5.7.48.2");

/// One attribute: OID plus the raw value elements of its SET.
pub(crate) struct RawAttr<'a> {
    pub oid: ObjectIdentifier,
    pub values: Vec<Tlv<'a>>,
}

pub(crate) struct RawSignerInfo<'a> {
    /// `(issuer Name raw DER, serial INTEGER content)` when sid is IssuerAndSerialNumber.
    pub issuer_serial: Option<(&'a [u8], &'a [u8])>,
    /// `subjectKeyIdentifier` when sid is `[0]`.
    pub ski: Option<&'a [u8]>,
    pub digest_alg: ObjectIdentifier,
    /// Raw `[0] IMPLICIT SignedAttributes` element (tag 0xA0).
    pub signed_attrs_raw: Option<&'a [u8]>,
    pub signed_attrs: Vec<RawAttr<'a>>,
    pub sig_alg: ObjectIdentifier,
    pub signature: &'a [u8],
    pub unsigned_attrs: Vec<RawAttr<'a>>,
}

impl<'a> RawSignerInfo<'a> {
    pub fn signed_attr(&self, oid: ObjectIdentifier) -> Option<&RawAttr<'a>> {
        self.signed_attrs.iter().find(|a| a.oid == oid)
    }

    /// Bytes covered by the signature: signed attributes re-tagged as universal SET.
    pub fn signed_attrs_for_verify(&self) -> Option<Vec<u8>> {
        let mut v = self.signed_attrs_raw?.to_vec();
        v[0] = 0x31;
        Some(v)
    }
}

pub(crate) struct RawSignedData<'a> {
    pub econtent_type: ObjectIdentifier,
    pub econtent: Option<&'a [u8]>,
    pub certs: Vec<&'a [u8]>,
    pub crls: Vec<&'a [u8]>,
    pub signers: Vec<RawSignerInfo<'a>>,
}

fn parse_attrs<'a>(container: &Tlv<'a>) -> Vec<RawAttr<'a>> {
    container
        .children()
        .iter()
        .filter_map(|a| {
            let k = a.children();
            Some(RawAttr {
                oid: k.first()?.as_oid()?,
                values: k.get(1).map(|s| s.children()).unwrap_or_default(),
            })
        })
        .collect()
}

impl<'a> RawSignedData<'a> {
    /// Parse a DER `ContentInfo` wrapping `SignedData`.
    pub fn parse_content_info(der: &'a [u8]) -> Option<Self> {
        let ci = Tlv::parse_one(der)?;
        let k = ci.children();
        if k.first()?.as_oid()? != OID_SIGNED_DATA || k.get(1)?.tag != 0xA0 {
            return None;
        }
        let sd = Tlv::parse_one(k[1].value)?;
        Self::parse_signed_data(&sd)
    }

    fn parse_signed_data(sd: &Tlv<'a>) -> Option<Self> {
        let k = sd.children();
        let encap = k.get(2)?.children();
        let econtent_type = encap.first()?.as_oid()?;
        let econtent = encap
            .get(1)
            .filter(|t| t.tag == 0xA0)
            .and_then(|t| Tlv::parse_one(t.value))
            .filter(|t| t.tag == 0x04)
            .map(|t| t.value);
        let mut certs = Vec::new();
        let mut crls = Vec::new();
        let mut signers = Vec::new();
        for el in &k[3..] {
            match el.tag {
                0xA0 => certs.extend(el.children().iter().filter(|c| c.tag == 0x30).map(|c| c.raw)),
                0xA1 => crls.extend(el.children().iter().filter(|c| c.tag == 0x30).map(|c| c.raw)),
                0x31 => {
                    for si in el.children() {
                        if let Some(s) = Self::parse_signer(&si) {
                            signers.push(s);
                        }
                    }
                }
                _ => {}
            }
        }
        Some(Self { econtent_type, econtent, certs, crls, signers })
    }

    fn parse_signer(si: &Tlv<'a>) -> Option<RawSignerInfo<'a>> {
        let k = si.children();
        let sid = k.get(1)?;
        let (issuer_serial, ski) = match sid.tag {
            0x30 => {
                let s = sid.children();
                (Some((s.first()?.raw, s.get(1)?.value)), None)
            }
            0x80 => (None, Some(sid.value)),
            _ => (None, None),
        };
        let digest_alg = k.get(2)?.children().first()?.as_oid()?;
        let mut idx = 3;
        let mut signed_attrs_raw = None;
        let mut signed_attrs = Vec::new();
        if k.get(idx)?.tag == 0xA0 {
            signed_attrs_raw = Some(k[idx].raw);
            signed_attrs = parse_attrs(&k[idx]);
            idx += 1;
        }
        let sig_alg = k.get(idx)?.children().first()?.as_oid()?;
        let signature = k.get(idx + 1).filter(|t| t.tag == 0x04)?.value;
        let unsigned_attrs = k
            .get(idx + 2)
            .filter(|t| t.tag == 0xA1)
            .map(parse_attrs)
            .unwrap_or_default();
        Some(RawSignerInfo {
            issuer_serial,
            ski,
            digest_alg,
            signed_attrs_raw,
            signed_attrs,
            sig_alg,
            signature,
            unsigned_attrs,
        })
    }

    /// Find the embedded certificate identified by the signer's `sid`.
    pub fn signer_cert(&self, si: &RawSignerInfo<'_>) -> Option<&'a [u8]> {
        self.certs.iter().copied().find(|c| {
            let Some(rc) = RawCert::parse(c) else {
                return false;
            };
            if let Some((issuer, serial)) = si.issuer_serial {
                rc.issuer_raw == issuer && strip_int(rc.serial) == strip_int(serial)
            } else if let Some(ski) = si.ski {
                rc.ski() == Some(ski)
            } else {
                false
            }
        })
    }
}

fn strip_int(b: &[u8]) -> &[u8] {
    let mut b = b;
    while b.len() > 1 && b[0] == 0 {
        b = &b[1..];
    }
    b
}

/// Byte-exact view over an X.509 certificate.
#[derive(Clone)]
pub(crate) struct RawCert<'a> {
    pub der: &'a [u8],
    pub serial: &'a [u8],
    pub issuer_raw: &'a [u8],
    pub subject_raw: &'a [u8],
    pub spki_raw: &'a [u8],
    /// `subjectPublicKey` BIT STRING content without the unused-bits octet.
    pub spki_key_bits: &'a [u8],
    pub not_before: i64,
    pub not_after: i64,
    extensions: Vec<(ObjectIdentifier, bool, &'a [u8])>,
}

impl<'a> RawCert<'a> {
    pub fn parse(der: &'a [u8]) -> Option<Self> {
        let cert = Tlv::parse_one(der)?;
        let tbs = *cert.children().first()?;
        let k = tbs.children();
        let mut i = 0;
        if k.first()?.tag == 0xA0 {
            i = 1;
        }
        let serial = k.get(i)?.value;
        let issuer_raw = k.get(i + 2)?.raw;
        let validity = k.get(i + 3)?.children();
        let not_before = parse_time(validity.first()?)?;
        let not_after = parse_time(validity.get(1)?)?;
        let subject_raw = k.get(i + 4)?.raw;
        let spki = k.get(i + 5)?;
        let spki_key_bits = spki.children().get(1)?.value.get(1..)?;
        let mut extensions = Vec::new();
        for el in &k[i + 6..] {
            if el.tag == 0xA3 {
                if let Some(seq) = Tlv::parse_one(el.value) {
                    for ext in seq.children() {
                        let e = ext.children();
                        let Some(oid) = e.first().and_then(|t| t.as_oid()) else {
                            continue;
                        };
                        let critical = e.get(1).is_some_and(|t| t.tag == 0x01 && t.value == [0xFF]);
                        if let Some(v) = e.last().filter(|t| t.tag == 0x04) {
                            extensions.push((oid, critical, v.value));
                        }
                    }
                }
            }
        }
        Some(Self {
            der,
            serial,
            issuer_raw,
            subject_raw,
            spki_raw: spki.raw,
            spki_key_bits,
            not_before,
            not_after,
            extensions,
        })
    }

    pub fn ext(&self, oid: ObjectIdentifier) -> Option<&'a [u8]> {
        self.extensions.iter().find(|e| e.0 == oid).map(|e| e.2)
    }

    pub fn is_self_issued(&self) -> bool {
        self.issuer_raw == self.subject_raw
    }

    pub fn ski(&self) -> Option<&'a [u8]> {
        Tlv::parse_one(self.ext(OID_EXT_SKI)?).filter(|t| t.tag == 0x04).map(|t| t.value)
    }

    /// `Some(is_ca)` when a BasicConstraints extension is present.
    pub fn basic_constraints_ca(&self) -> Option<bool> {
        let seq = Tlv::parse_one(self.ext(OID_EXT_BASIC_CONSTRAINTS)?)?;
        Some(
            seq.children()
                .first()
                .is_some_and(|t| t.tag == 0x01 && t.value.first().is_some_and(|&b| b != 0)),
        )
    }

    /// KeyUsage bit `n` (0 = digitalSignature ... 5 = keyCertSign, 6 = cRLSign),
    /// `None` when the extension is absent.
    pub fn key_usage_bit(&self, n: usize) -> Option<bool> {
        let bits = Tlv::parse_one(self.ext(OID_EXT_KEY_USAGE)?)?;
        let data = bits.value.get(1..).unwrap_or(&[]);
        Some(data.get(n / 8).is_some_and(|b| b & (0x80 >> (n % 8)) != 0))
    }

    pub fn ext_key_usages(&self) -> Option<Vec<ObjectIdentifier>> {
        let seq = Tlv::parse_one(self.ext(OID_EXT_EKU)?)?;
        Some(seq.children().iter().filter_map(|t| t.as_oid()).collect())
    }

    /// URIs of an AIA access method (OCSP or caIssuers).
    pub fn aia_uris(&self, method: ObjectIdentifier) -> Vec<String> {
        let Some(seq) = self.ext(OID_EXT_AIA).and_then(Tlv::parse_one) else {
            return Vec::new();
        };
        seq.children()
            .iter()
            .filter_map(|ad| {
                let k = ad.children();
                if k.first()?.as_oid()? != method {
                    return None;
                }
                let loc = k.get(1).filter(|t| t.tag == 0x86)?;
                Some(String::from_utf8_lossy(loc.value).into_owned())
            })
            .collect()
    }

    pub fn crl_uris(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(v) = self.ext(OID_EXT_CRL_DP) {
            collect_uris(v, &mut out);
        }
        out
    }

    pub fn subject_cn(&self) -> String {
        x509_cert::name::Name::from_der(self.subject_raw)
            .map(|n| extract_cn(&n))
            .unwrap_or_default()
    }

    pub fn issuer_cn(&self) -> String {
        x509_cert::name::Name::from_der(self.issuer_raw)
            .map(|n| extract_cn(&n))
            .unwrap_or_default()
    }

    pub fn subject_dn(&self) -> String {
        x509_cert::name::Name::from_der(self.subject_raw)
            .map(|n| n.to_string())
            .unwrap_or_default()
    }
}

fn collect_uris(data: &[u8], out: &mut Vec<String>) {
    let mut rest = data;
    while let Some((t, r)) = Tlv::parse(rest) {
        if t.tag == 0x86 {
            out.push(String::from_utf8_lossy(t.value).into_owned());
        } else if t.tag & 0x20 != 0 {
            collect_uris(t.value, out);
        }
        rest = r;
    }
}

/// Decode a PEM document containing one or more `CERTIFICATE` / `X509 CRL` blocks
/// (any label is accepted); returns the DER bodies.
pub(crate) fn pem_blocks(text: &str) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut body: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with("-----BEGIN ") {
            body = Some(String::new());
        } else if line.starts_with("-----END ") {
            if let Some(b) = body.take() {
                if let Ok(d) = base64_decode(&b) {
                    out.push(d);
                }
            }
        } else if let Some(b) = body.as_mut() {
            if !line.contains(':') {
                b.push_str(line);
            }
        }
    }
    out
}

pub(crate) fn base64_decode(s: &str) -> std::result::Result<Vec<u8>, String> {
    use base64ct::{Base64, Encoding};
    let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    Base64::decode_vec(&clean).map_err(|e| e.to_string())
}
