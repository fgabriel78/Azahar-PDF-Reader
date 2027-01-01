//! Algorithm-agile signature verification shared by CMS, certificate-chain,
//! OCSP, CRL and RFC 3161 timestamp validation.

use const_oid::ObjectIdentifier;
use der::Decode;
use digest::Digest;
use sha1::Sha1;
use sha2::{Sha256, Sha384, Sha512};

use crate::asn1::Tlv;

pub(crate) const OID_SHA1: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.14.3.2.26");
pub(crate) const OID_SHA256: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("2.16.840.1.101.3.4.2.1");
pub(crate) const OID_SHA384: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("2.16.840.1.101.3.4.2.2");
pub(crate) const OID_SHA512: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("2.16.840.1.101.3.4.2.3");

pub(crate) const OID_RSA_ENCRYPTION: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.1");
pub(crate) const OID_SHA1_WITH_RSA: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.5");
pub(crate) const OID_SHA256_WITH_RSA: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.11");
pub(crate) const OID_SHA384_WITH_RSA: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.12");
pub(crate) const OID_SHA512_WITH_RSA: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.13");
pub(crate) const OID_EC_PUBLIC_KEY: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.10045.2.1");
pub(crate) const OID_ECDSA_WITH_SHA1: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.10045.4.1");
pub(crate) const OID_ECDSA_WITH_SHA256: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.10045.4.3.2");
pub(crate) const OID_ECDSA_WITH_SHA384: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.10045.4.3.3");
pub(crate) const OID_ECDSA_WITH_SHA512: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.10045.4.3.4");

pub(crate) fn digest(oid: ObjectIdentifier, data: &[u8]) -> Option<Vec<u8>> {
    Some(match oid {
        OID_SHA1 => Sha1::digest(data).to_vec(),
        OID_SHA256 => Sha256::digest(data).to_vec(),
        OID_SHA384 => Sha384::digest(data).to_vec(),
        OID_SHA512 => Sha512::digest(data).to_vec(),
        _ => return None,
    })
}

/// Hash algorithm implied by a signature algorithm OID (`None` for bare key OIDs).
pub(crate) fn hash_of_sig_alg(sig_alg: ObjectIdentifier) -> Option<ObjectIdentifier> {
    match sig_alg {
        OID_SHA1_WITH_RSA | OID_ECDSA_WITH_SHA1 => Some(OID_SHA1),
        OID_SHA256_WITH_RSA | OID_ECDSA_WITH_SHA256 => Some(OID_SHA256),
        OID_SHA384_WITH_RSA | OID_ECDSA_WITH_SHA384 => Some(OID_SHA384),
        OID_SHA512_WITH_RSA | OID_ECDSA_WITH_SHA512 => Some(OID_SHA512),
        _ => None,
    }
}

/// Verify `sig` over `message` with the key in `spki_der`.
///
/// The hash comes from `sig_alg` when it names one, else from `digest_hint`
/// (CMS `digestAlgorithm`), else SHA-256. ECDSA uses prehash verification so
/// any curve/hash pairing (e.g. P-384 with SHA-256) is accepted.
pub(crate) fn verify_signature(
    spki_der: &[u8],
    sig_alg: ObjectIdentifier,
    digest_hint: Option<ObjectIdentifier>,
    message: &[u8],
    sig: &[u8],
) -> bool {
    let Ok(spki) = spki::SubjectPublicKeyInfoRef::from_der(spki_der) else {
        return false;
    };
    let hash_oid = hash_of_sig_alg(sig_alg)
        .or(digest_hint)
        .unwrap_or(OID_SHA256);
    let Some(hashed) = digest(hash_oid, message) else {
        return false;
    };

    if spki.algorithm.oid == OID_RSA_ENCRYPTION {
        use pkcs8::DecodePublicKey;
        use rsa::Pkcs1v15Sign;
        let Ok(key) = rsa::RsaPublicKey::from_public_key_der(spki_der) else {
            return false;
        };
        let scheme = match hash_oid {
            OID_SHA1 => Pkcs1v15Sign::new::<Sha1>(),
            OID_SHA256 => Pkcs1v15Sign::new::<Sha256>(),
            OID_SHA384 => Pkcs1v15Sign::new::<Sha384>(),
            OID_SHA512 => Pkcs1v15Sign::new::<Sha512>(),
            _ => return false,
        };
        return key.verify(scheme, &hashed, sig).is_ok();
    }

    if spki.algorithm.oid == OID_EC_PUBLIC_KEY {
        use pkcs8::DecodePublicKey;
        use signature::hazmat::PrehashVerifier;
        if let Ok(vk) = p256::ecdsa::VerifyingKey::from_public_key_der(spki_der) {
            if let Ok(s) = p256::ecdsa::DerSignature::from_bytes(sig) {
                if vk.verify_prehash(&hashed, &s).is_ok() {
                    return true;
                }
            }
            return p256::ecdsa::Signature::from_slice(sig)
                .is_ok_and(|s| vk.verify_prehash(&hashed, &s).is_ok());
        }
        if let Ok(vk) = p384::ecdsa::VerifyingKey::from_public_key_der(spki_der) {
            if let Ok(s) = p384::ecdsa::DerSignature::from_bytes(sig) {
                if vk.verify_prehash(&hashed, &s).is_ok() {
                    return true;
                }
            }
            return p384::ecdsa::Signature::from_slice(sig)
                .is_ok_and(|s| vk.verify_prehash(&hashed, &s).is_ok());
        }
    }
    false
}

/// Verify an X.509-style signed structure `SEQUENCE { tbs, AlgorithmIdentifier, BIT STRING }`
/// (certificate, CRL) using the exact encoded `tbs` bytes.
pub(crate) fn verify_signed_structure(der: &[u8], issuer_spki_der: &[u8]) -> bool {
    let Some(outer) = Tlv::parse_one(der) else {
        return false;
    };
    let kids = outer.children();
    if kids.len() < 3 || kids[2].tag != 0x03 {
        return false;
    }
    let Some(alg) = kids[1].children().first().and_then(|t| t.as_oid()) else {
        return false;
    };
    let Some((&unused, bits)) = kids[2].value.split_first() else {
        return false;
    };
    if unused != 0 {
        return false;
    }
    verify_signature(issuer_spki_der, alg, None, kids[0].raw, bits)
}
