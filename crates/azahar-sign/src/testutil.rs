//! Test-only X.509 / CRL / OCSP builders (P-256, hand-assembled DER).

use chrono::{DateTime, Duration, Utc};
use const_oid::ObjectIdentifier;
use p256::ecdsa::{DerSignature, SigningKey};
use pkcs8::EncodePrivateKey;
use sha1::{Digest as _, Sha1};
use signature::Signer;
use spki::EncodePublicKey;

use crate::asn1::{self, oid, seq, set, wrap};
use crate::crypto::OID_ECDSA_WITH_SHA256;
use crate::raw::*;
use crate::SigningIdentity;

pub(crate) fn name(cn: &str) -> Vec<u8> {
    seq(&[set(&[seq(&[
        oid(ObjectIdentifier::new_unwrap("2.5.4.3")),
        wrap(0x0C, cn.as_bytes()),
    ])])])
}

pub(crate) fn time(t: DateTime<Utc>) -> Vec<u8> {
    wrap(0x17, t.format("%y%m%d%H%M%SZ").to_string().as_bytes())
}

pub(crate) fn gen_time(t: DateTime<Utc>) -> Vec<u8> {
    wrap(0x18, t.format("%Y%m%d%H%M%SZ").to_string().as_bytes())
}

fn ext(id: ObjectIdentifier, critical: bool, value: Vec<u8>) -> Vec<u8> {
    let mut parts = vec![oid(id)];
    if critical {
        parts.push(vec![0x01, 0x01, 0xFF]);
    }
    parts.push(asn1::octets(&value));
    seq(&parts)
}

pub(crate) fn sign_tbs(tbs: Vec<u8>, key: &SigningKey) -> Vec<u8> {
    let sig: DerSignature = key.sign(&tbs);
    let mut bits = vec![0u8];
    bits.extend_from_slice(sig.as_bytes());
    seq(&[tbs, seq(&[oid(OID_ECDSA_WITH_SHA256)]), wrap(0x03, &bits)])
}

#[allow(dead_code)]
pub(crate) struct CertSpec {
    cn: String,
    ca: bool,
    not_before: DateTime<Utc>,
    not_after: DateTime<Utc>,
    eku: Option<ObjectIdentifier>,
    serial: u64,
    ocsp_url: Option<String>,
    crl_url: Option<String>,
}

#[allow(dead_code)]
impl CertSpec {
    pub fn new(cn: &str) -> Self {
        Self {
            cn: cn.to_string(),
            ca: false,
            not_before: Utc::now() - Duration::days(365),
            not_after: Utc::now() + Duration::days(365),
            eku: None,
            serial: rand::random::<u32>() as u64 + 1,
            ocsp_url: None,
            crl_url: None,
        }
    }
    pub fn ca(mut self) -> Self {
        self.ca = true;
        self
    }
    pub fn validity(mut self, nb: DateTime<Utc>, na: DateTime<Utc>) -> Self {
        self.not_before = nb;
        self.not_after = na;
        self
    }
    pub fn eku(mut self, o: ObjectIdentifier) -> Self {
        self.eku = Some(o);
        self
    }
    pub fn serial(mut self, s: u64) -> Self {
        self.serial = s;
        self
    }
    pub fn ocsp(mut self, url: &str) -> Self {
        self.ocsp_url = Some(url.to_string());
        self
    }
    pub fn crl(mut self, url: &str) -> Self {
        self.crl_url = Some(url.to_string());
        self
    }

    fn build(self, key: &SigningKey, issuer: Option<(&[u8], &SigningKey)>) -> Vec<u8> {
        let spki = key.verifying_key().to_public_key_der().unwrap().to_vec();
        let rc_key_bits = {
            let t = asn1::Tlv::parse_one(&spki).unwrap();
            t.children()[1].value[1..].to_vec()
        };
        let ski = Sha1::digest(&rc_key_bits).to_vec();
        let subject = name(&self.cn);
        let (issuer_name, aki, signer) = match issuer {
            Some((issuer_der, ikey)) => {
                let rc = RawCert::parse(issuer_der).unwrap();
                (rc.subject_raw.to_vec(), Sha1::digest(rc.spki_key_bits).to_vec(), ikey)
            }
            None => (subject.clone(), ski.clone(), key),
        };
        let mut exts = vec![
            ext(
                OID_EXT_BASIC_CONSTRAINTS,
                true,
                if self.ca { seq(&[vec![0x01, 0x01, 0xFF]]) } else { seq(&[]) },
            ),
            ext(
                OID_EXT_KEY_USAGE,
                true,
                if self.ca { vec![0x03, 0x02, 0x01, 0x06] } else { vec![0x03, 0x02, 0x06, 0xC0] },
            ),
            ext(OID_EXT_SKI, false, asn1::octets(&ski)),
            ext(OID_EXT_AKI, false, seq(&[wrap(0x80, &aki)])),
        ];
        if let Some(e) = self.eku {
            exts.push(ext(OID_EXT_EKU, true, seq(&[oid(e)])));
        }
        if let Some(u) = &self.ocsp_url {
            exts.push(ext(
                OID_EXT_AIA,
                false,
                seq(&[seq(&[oid(OID_AD_OCSP), wrap(0x86, u.as_bytes())])]),
            ));
        }
        if let Some(u) = &self.crl_url {
            exts.push(ext(
                OID_EXT_CRL_DP,
                false,
                seq(&[seq(&[wrap(0xA0, &wrap(0xA0, &wrap(0x86, u.as_bytes())))])]),
            ));
        }
        let tbs = seq(&[
            wrap(0xA0, &asn1::uint(&[2])),
            asn1::uint(&self.serial.to_be_bytes()),
            seq(&[oid(OID_ECDSA_WITH_SHA256)]),
            issuer_name,
            seq(&[time(self.not_before), time(self.not_after)]),
            subject,
            spki,
            wrap(0xA3, &seq(&exts)),
        ]);
        sign_tbs(tbs, signer)
    }

    pub fn build_self_signed(self) -> (Vec<u8>, SigningKey) {
        let key = SigningKey::random(&mut rand::thread_rng());
        let der = self.build(&key, None);
        (der, key)
    }

    pub fn build_signed_by(self, issuer_der: &[u8], issuer_key: &SigningKey) -> (Vec<u8>, SigningKey) {
        let key = SigningKey::random(&mut rand::thread_rng());
        let der = self.build(&key, Some((issuer_der, issuer_key)));
        (der, key)
    }
}

#[allow(dead_code)]
pub(crate) fn identity(leaf_der: &[u8], leaf_key: &SigningKey, chain: Vec<Vec<u8>>) -> SigningIdentity {
    let (subject_cn, issuer_cn, not_before, not_after) =
        crate::pkcs12::parse_cert_metadata(leaf_der).unwrap();
    SigningIdentity {
        cert_der: leaf_der.to_vec(),
        chain_der: chain,
        private_key_pkcs8_der: leaf_key.to_pkcs8_der().unwrap().as_bytes().to_vec(),
        subject_cn,
        issuer_cn,
        not_before,
        not_after,
    }
}

/// Root -> intermediate -> leaf hierarchy.
#[allow(dead_code)]
pub(crate) struct Pki {
    pub root: Vec<u8>,
    pub root_key: SigningKey,
    pub inter: Vec<u8>,
    pub inter_key: SigningKey,
    pub leaf: Vec<u8>,
    pub leaf_key: SigningKey,
}

#[allow(dead_code)]
impl Pki {
    pub fn new() -> Self {
        Self::with_leaf(CertSpec::new("Test Signer"))
    }
    pub fn with_leaf(leaf: CertSpec) -> Self {
        let (root, root_key) = CertSpec::new("Test Root CA").ca().build_self_signed();
        let (inter, inter_key) = CertSpec::new("Test Intermediate CA")
            .ca()
            .build_signed_by(&root, &root_key);
        let (leaf, leaf_key) = leaf.build_signed_by(&inter, &inter_key);
        Self { root, root_key, inter, inter_key, leaf, leaf_key }
    }
    pub fn identity(&self) -> SigningIdentity {
        identity(&self.leaf, &self.leaf_key, vec![self.inter.clone()])
    }
}

/// Build a CRL issued by `issuer` revoking `(serial, revocation time)` entries.
pub(crate) fn build_crl(issuer_der: &[u8], issuer_key: &SigningKey, revoked: &[(u64, DateTime<Utc>)]) -> Vec<u8> {
    let rc = RawCert::parse(issuer_der).unwrap();
    let mut parts = vec![
        asn1::uint(&[1]),
        seq(&[oid(OID_ECDSA_WITH_SHA256)]),
        rc.subject_raw.to_vec(),
        time(Utc::now() - Duration::hours(1)),
        time(Utc::now() + Duration::days(7)),
    ];
    if !revoked.is_empty() {
        let entries: Vec<Vec<u8>> = revoked
            .iter()
            .map(|(s, t)| seq(&[asn1::uint(&s.to_be_bytes()), time(*t)]))
            .collect();
        parts.push(seq(&entries));
    }
    sign_tbs(seq(&parts), issuer_key)
}
