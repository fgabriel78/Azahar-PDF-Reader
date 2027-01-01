//! Windows personal ("MY") certificate store via CryptoAPI + CNG (NCrypt).
//! Smart-card minidrivers (DNIe, corporate cards) also surface here.

use std::ptr;

use const_oid::ObjectIdentifier;
use sha2::{Digest, Sha256};
use windows_sys::Win32::Foundation::BOOL;
use windows_sys::Win32::Security::Cryptography::*;

use super::{sha1_thumbprint, CertificateEntry, KeySource};
use crate::asn1::ecdsa_raw_to_der;
use crate::crypto::{OID_ECDSA_WITH_SHA256, OID_SHA256_WITH_RSA};
use crate::signer::{sha256_sig_alg_for_cert, CmsSigner};
use crate::{Result, SignError};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct Store(HCERTSTORE);

impl Store {
    fn open_my() -> Result<Self> {
        let name = wide("MY");
        // SAFETY: valid NUL-terminated UTF-16 string.
        let h = unsafe { CertOpenSystemStoreW(0, name.as_ptr()) };
        if h.is_null() {
            return Err(SignError::Keystore("cannot open the personal certificate store".into()));
        }
        Ok(Self(h))
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        // SAFETY: handle obtained from CertOpenSystemStoreW.
        unsafe { CertCloseStore(self.0, 0) };
    }
}

/// Owned `CERT_CONTEXT` duplicate (keeps its store alive internally).
struct CertCtx(*const CERT_CONTEXT);

// SAFETY: CERT_CONTEXT handles are reference-counted and thread-agnostic.
unsafe impl Send for CertCtx {}

impl Drop for CertCtx {
    fn drop(&mut self) {
        // SAFETY: context obtained via CertDuplicateCertificateContext.
        unsafe { CertFreeCertificateContext(self.0) };
    }
}

unsafe fn ctx_der(ctx: *const CERT_CONTEXT) -> Vec<u8> {
    let c = &*ctx;
    std::slice::from_raw_parts(c.pbCertEncoded, c.cbCertEncoded as usize).to_vec()
}

unsafe fn has_private_key(ctx: *const CERT_CONTEXT) -> bool {
    let mut size = 0u32;
    CertGetCertificateContextProperty(ctx, CERT_KEY_PROV_INFO_PROP_ID, ptr::null_mut(), &mut size) != 0
}

/// Enumerate the store, returning duplicated contexts of certificates with a private key.
fn enumerate() -> Result<Vec<(CertCtx, Vec<u8>)>> {
    let store = Store::open_my()?;
    let mut out = Vec::new();
    let mut prev: *const CERT_CONTEXT = ptr::null();
    loop {
        // SAFETY: `prev` is null or the previous context returned by this call (freed by it).
        let cur = unsafe { CertEnumCertificatesInStore(store.0, prev) };
        if cur.is_null() {
            break;
        }
        prev = cur;
        // SAFETY: `cur` is a valid context.
        unsafe {
            if has_private_key(cur) {
                let der = ctx_der(cur);
                out.push((CertCtx(CertDuplicateCertificateContext(cur)), der));
            }
        }
    }
    Ok(out)
}

pub(super) fn list() -> Result<Vec<CertificateEntry>> {
    let mut out: Vec<CertificateEntry> = Vec::new();
    for (_, der) in enumerate()? {
        if sha256_sig_alg_for_cert(&der).is_none() {
            continue;
        }
        let id = sha1_thumbprint(&der);
        if out.iter().any(|e| e.id == id) {
            continue;
        }
        if let Some(e) = CertificateEntry::from_der(id, der, KeySource::System, None) {
            out.push(e);
        }
    }
    out.sort_by(|a, b| b.currently_valid.cmp(&a.currently_valid).then(a.subject.cmp(&b.subject)));
    Ok(out)
}

pub(crate) struct StoreSigner {
    ctx: CertCtx,
    cert_der: Vec<u8>,
    chain: Vec<Vec<u8>>,
    sig_alg: ObjectIdentifier,
}

impl StoreSigner {
    pub(crate) fn open(id: &str) -> Result<Self> {
        let (ctx, cert_der) = enumerate()?
            .into_iter()
            .find(|(_, d)| sha1_thumbprint(d) == id)
            .ok_or_else(|| SignError::Keystore("certificate not found in the Windows store".into()))?;
        let sig_alg = sha256_sig_alg_for_cert(&cert_der)
            .ok_or_else(|| SignError::Key("unsupported key type".into()))?;
        // SAFETY: ctx is a valid certificate context.
        let chain = unsafe { build_chain(ctx.0) };
        Ok(Self { ctx, cert_der, chain, sig_alg })
    }
}

/// Issuer certificates from the Windows chain engine (best effort).
unsafe fn build_chain(ctx: *const CERT_CONTEXT) -> Vec<Vec<u8>> {
    let mut para: CERT_CHAIN_PARA = std::mem::zeroed();
    para.cbSize = std::mem::size_of::<CERT_CHAIN_PARA>() as u32;
    let mut chain_ctx: *mut CERT_CHAIN_CONTEXT = ptr::null_mut();
    let ok = CertGetCertificateChain(
        0,
        ctx,
        ptr::null(),
        ptr::null_mut(),
        &para,
        0,
        ptr::null(),
        &mut chain_ctx,
    );
    let mut out = Vec::new();
    if ok == 0 || chain_ctx.is_null() {
        return out;
    }
    let cc = &*chain_ctx;
    if cc.cChain > 0 {
        let simple = &**cc.rgpChain;
        for i in 1..simple.cElement as usize {
            let el = &**simple.rgpElement.add(i);
            if !el.pCertContext.is_null() {
                out.push(ctx_der(el.pCertContext));
            }
        }
    }
    CertFreeCertificateChain(chain_ctx);
    out
}

impl CmsSigner for StoreSigner {
    fn certificate_der(&self) -> &[u8] {
        &self.cert_der
    }

    fn chain_der(&self) -> Vec<Vec<u8>> {
        self.chain.clone()
    }

    fn sign(&self, data: &[u8]) -> Result<(ObjectIdentifier, Vec<u8>)> {
        let hash = Sha256::digest(data);
        // SAFETY: FFI calls with valid pointers; the key handle is freed if required.
        unsafe {
            let mut key: HCRYPTPROV_OR_NCRYPT_KEY_HANDLE = 0;
            let mut spec: CERT_KEY_SPEC = 0;
            let mut must_free: BOOL = 0;
            let ok = CryptAcquireCertificatePrivateKey(
                self.ctx.0,
                CRYPT_ACQUIRE_ONLY_NCRYPT_KEY_FLAG,
                ptr::null(),
                &mut key,
                &mut spec,
                &mut must_free,
            );
            if ok == 0 || spec != CERT_NCRYPT_KEY_SPEC {
                return Err(SignError::Key("cannot access the certificate's private key".into()));
            }
            let rsa = self.sig_alg == OID_SHA256_WITH_RSA;
            let padding = BCRYPT_PKCS1_PADDING_INFO { pszAlgId: BCRYPT_SHA256_ALGORITHM };
            let (pad_ptr, flags) = if rsa {
                (&padding as *const _ as *const core::ffi::c_void, BCRYPT_PAD_PKCS1)
            } else {
                (ptr::null(), 0)
            };
            let mut len = 0u32;
            let mut hr = NCryptSignHash(key, pad_ptr, hash.as_ptr(), hash.len() as u32, ptr::null_mut(), 0, &mut len, flags);
            let mut sig = vec![0u8; len as usize];
            if hr == 0 {
                hr = NCryptSignHash(key, pad_ptr, hash.as_ptr(), hash.len() as u32, sig.as_mut_ptr(), len, &mut len, flags);
            }
            if must_free != 0 {
                NCryptFreeObject(key);
            }
            if hr != 0 {
                return Err(SignError::Key(format!("NCryptSignHash failed (0x{:08X})", hr as u32)));
            }
            sig.truncate(len as usize);
            if self.sig_alg == OID_ECDSA_WITH_SHA256 {
                let der = ecdsa_raw_to_der(&sig)
                    .ok_or_else(|| SignError::Key("malformed ECDSA signature".into()))?;
                return Ok((self.sig_alg, der));
            }
            Ok((self.sig_alg, sig))
        }
    }
}
