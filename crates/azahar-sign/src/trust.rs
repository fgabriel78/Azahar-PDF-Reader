//! Signer trust evaluation: certificate path building against OS and user trust
//! anchors, validity / CA-constraint checks and revocation (OCSP, CRL).
//!
//! [`evaluate_trust`] is offline and fast (embedded revocation data only);
//! [`check_revocation_online`] may hit the network and must run off the UI thread.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::asn1::{format_unix, hex};
use crate::crypto;
use crate::raw::{pem_blocks, RawCert};
use crate::revocation::{self, CertRev};
use crate::verify::{SignatureInfo, VerifyReport};

/// Where a trust anchor came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnchorSource {
    /// Operating-system root store.
    System,
    /// Imported by the user into the app's trusted-certificates folder.
    User,
}

/// One certificate of a built chain (leaf first).
#[derive(Debug, Clone)]
pub struct ChainCert {
    pub subject: String,
    pub subject_dn: String,
    pub issuer: String,
    pub serial_hex: String,
    pub not_before: String,
    pub not_after: String,
    pub der: Vec<u8>,
    /// `Some` when this certificate is the trust anchor that terminated the chain.
    pub anchor: Option<AnchorSource>,
}

/// Overall trust verdict for a signer certificate.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum TrustStatus {
    /// Trust has not been evaluated yet.
    #[default]
    NotChecked,
    /// Chains to a trust anchor, valid at signing time and not known to be revoked.
    Trusted,
    /// No path to a trusted root could be built.
    UnknownIssuer,
    /// Signer certificate is self-signed and not explicitly trusted.
    SelfSigned,
    /// A certificate in the chain was not valid at the validation time.
    Expired,
    /// Path exists but violates a constraint (bad signature, not a CA, key usage...).
    InvalidChain(String),
    /// Signer (or an intermediate) was revoked before the signing time.
    Revoked { date: String, reason: Option<String> },
    /// Chain is trusted but revocation status could not be determined.
    RevocationUnknown,
}

/// How revocation status was obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevocationSource {
    EmbeddedOcsp,
    EmbeddedCrl,
    Ocsp,
    Crl,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum RevocationStatus {
    #[default]
    NotChecked,
    Good { via: RevocationSource },
    Revoked {
        date: String,
        reason: Option<String>,
        via: RevocationSource,
        /// Revoked only after a trusted timestamp: the signature remains valid.
        after_signing: bool,
        subject: String,
    },
    Unknown(String),
}

/// Three-level verdict for UI colouring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustVerdict {
    /// Intact, trusted, revocation fine (green).
    Good,
    /// Intact but signer not trusted, revocation unknown, or later modifications (yellow).
    Warning,
    /// Tampered, invalid or revoked (red).
    Bad,
}

struct Anchor {
    der: Vec<u8>,
    source: AnchorSource,
}

/// Set of trust anchors (OS roots + user-imported certificates).
#[derive(Default)]
pub struct TrustStore {
    anchors: Vec<Anchor>,
    by_subject: HashMap<Vec<u8>, Vec<usize>>,
}

impl TrustStore {
    pub fn empty() -> Self {
        Self::default()
    }

    /// OS trust store (Windows ROOT, macOS Keychain roots, Linux CA bundle).
    pub fn load_system() -> Self {
        let mut s = Self::empty();
        s.add_system();
        s
    }

    /// OS roots plus every certificate in `user_dir` (if given).
    pub fn load(user_dir: Option<&Path>) -> Self {
        let mut s = Self::load_system();
        if let Some(dir) = user_dir {
            for (_, der) in read_user_dir(dir) {
                s.add_anchor_der(der, AnchorSource::User);
            }
        }
        s
    }

    fn add_system(&mut self) {
        let res = rustls_native_certs::load_native_certs();
        for c in res.certs {
            self.add_anchor_der(c.as_ref().to_vec(), AnchorSource::System);
        }
    }

    pub fn add_anchor_der(&mut self, der: Vec<u8>, source: AnchorSource) {
        let Some(subject) = RawCert::parse(&der).map(|c| c.subject_raw.to_vec()) else {
            return;
        };
        let idx = self.anchors.len();
        self.anchors.push(Anchor { der, source });
        self.by_subject.entry(subject).or_default().push(idx);
    }

    pub fn len(&self) -> usize {
        self.anchors.len()
    }

    pub fn is_empty(&self) -> bool {
        self.anchors.is_empty()
    }

    fn anchors_for<'s>(&'s self, subject: &[u8]) -> impl Iterator<Item = &'s Anchor> + 's {
        self.by_subject
            .get(subject)
            .into_iter()
            .flatten()
            .map(move |&i| &self.anchors[i])
    }

    /// Source if `cert` itself (same subject and key) is an anchor.
    fn anchor_of(&self, cert: &RawCert<'_>) -> Option<AnchorSource> {
        let mut best = None;
        for a in self.anchors_for(cert.subject_raw) {
            if RawCert::parse(&a.der).is_some_and(|rc| rc.spki_raw == cert.spki_raw) {
                if a.source == AnchorSource::User {
                    return Some(AnchorSource::User);
                }
                best = Some(a.source);
            }
        }
        best
    }
}

// ---------------------------------------------------------------- user folder

/// A certificate stored in the user's trusted-certificates folder.
#[derive(Debug, Clone)]
pub struct UserTrustedCert {
    pub path: PathBuf,
    pub subject: String,
    pub issuer: String,
    pub not_after: String,
    /// `true` when it was imported from a Trusted List (file name `tsl-*.cer`).
    pub from_tsl: bool,
}

fn read_user_dir(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        let ext = p.extension().and_then(|x| x.to_str()).unwrap_or("").to_ascii_lowercase();
        if !matches!(ext.as_str(), "cer" | "crt" | "der" | "pem") {
            continue;
        }
        if let Ok(bytes) = std::fs::read(&p) {
            for der in certs_from_bytes(&bytes) {
                out.push((p.clone(), der));
            }
        }
    }
    out
}

/// Parse DER or (multi-)PEM certificate bytes.
fn certs_from_bytes(bytes: &[u8]) -> Vec<Vec<u8>> {
    if RawCert::parse(bytes).is_some() {
        return vec![bytes.to_vec()];
    }
    pem_blocks(&String::from_utf8_lossy(bytes))
        .into_iter()
        .filter(|d| RawCert::parse(d).is_some())
        .collect()
}

fn store_cert(dir: &Path, prefix: &str, der: &[u8]) -> std::io::Result<bool> {
    std::fs::create_dir_all(dir)?;
    let name = format!("{prefix}-{}.cer", hex(&Sha256::digest(der))[..32].to_ascii_lowercase());
    let path = dir.join(name);
    if path.exists() {
        return Ok(false);
    }
    std::fs::write(path, der)?;
    Ok(true)
}

/// Add one DER certificate to the user trust folder. Returns `false` if already present.
pub fn add_user_trusted_cert(dir: &Path, der: &[u8]) -> std::io::Result<bool> {
    if RawCert::parse(der).is_none() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "not an X.509 certificate"));
    }
    store_cert(dir, "user", der)
}

/// Import every certificate from a `.cer` / `.crt` / `.der` / `.pem` file. Returns the count added.
pub fn import_certificates_file(dir: &Path, file: &Path) -> std::io::Result<usize> {
    let bytes = std::fs::read(file)?;
    let certs = certs_from_bytes(&bytes);
    if certs.is_empty() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "no certificates found"));
    }
    let mut n = 0;
    for c in certs {
        if store_cert(dir, "user", &c)? {
            n += 1;
        }
    }
    Ok(n)
}

/// Import the CA/QC service certificates of an ETSI TS 119 612 Trusted List XML file.
///
/// **The XML signature of the list is NOT verified**: this is an explicit user
/// decision to trust the file's contents. Returns the number of certificates added.
pub fn import_trusted_list(dir: &Path, file: &Path) -> std::io::Result<usize> {
    let xml = std::fs::read_to_string(file)?;
    let certs = crate::tsl::extract_tsl_certificates(&xml);
    if certs.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "no CA/QC certificates found in trusted list",
        ));
    }
    let mut n = 0;
    for c in certs {
        if store_cert(dir, "tsl", &c)? {
            n += 1;
        }
    }
    Ok(n)
}

pub fn list_user_trusted_certs(dir: &Path) -> Vec<UserTrustedCert> {
    let mut out: Vec<UserTrustedCert> = read_user_dir(dir)
        .into_iter()
        .filter_map(|(path, der)| {
            let rc = RawCert::parse(&der)?;
            let from_tsl = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("tsl-"));
            Some(UserTrustedCert {
                subject: rc.subject_cn(),
                issuer: rc.issuer_cn(),
                not_after: format_unix(rc.not_after),
                path,
                from_tsl,
            })
        })
        .collect();
    out.sort_by_key(|a| a.subject.to_lowercase());
    out
}

pub fn remove_user_trusted_cert(path: &Path) -> std::io::Result<()> {
    std::fs::remove_file(path)
}

// --------------------------------------------------------------- path building

struct BuiltChain {
    certs: Vec<(Vec<u8>, Option<AnchorSource>)>,
    status: TrustStatus,
}

fn build_chain(leaf: &[u8], pool: &[Vec<u8>], store: &TrustStore, at: i64) -> BuiltChain {
    let mut certs: Vec<(Vec<u8>, Option<AnchorSource>)> = vec![(leaf.to_vec(), None)];
    if RawCert::parse(leaf).is_none() {
        return BuiltChain { certs, status: TrustStatus::InvalidChain("unparsable certificate".into()) };
    }
    let mut status = TrustStatus::UnknownIssuer;
    for _ in 0..12 {
        let cur_der = certs.last().unwrap().0.clone();
        let cur = RawCert::parse(&cur_der).unwrap();
        if let Some(src) = store.anchor_of(&cur) {
            certs.last_mut().unwrap().1 = Some(src);
            status = TrustStatus::Trusted;
            break;
        }
        let verifies = |issuer_der: &[u8]| {
            RawCert::parse(issuer_der)
                .is_some_and(|i| crypto::verify_signed_structure(&cur_der, i.spki_raw))
        };
        if let Some(a) = store.anchors_for(cur.issuer_raw).find(|a| verifies(&a.der)) {
            certs.push((a.der.clone(), Some(a.source)));
            status = TrustStatus::Trusted;
            break;
        }
        if cur.is_self_issued() {
            status = if certs.len() == 1 && verifies(&cur_der) {
                TrustStatus::SelfSigned
            } else {
                TrustStatus::UnknownIssuer
            };
            break;
        }
        let next = pool.iter().find(|p| {
            RawCert::parse(p).is_some_and(|rc| rc.subject_raw == cur.issuer_raw)
                && !certs.iter().any(|(c, _)| c == *p)
                && verifies(p)
        });
        match next {
            Some(n) => certs.push((n.clone(), None)),
            None => break,
        }
    }

    if status == TrustStatus::Trusted {
        status = check_constraints(&certs, at);
    }
    BuiltChain { certs, status }
}

fn check_constraints(certs: &[(Vec<u8>, Option<AnchorSource>)], at: i64) -> TrustStatus {
    for (i, (der, anchor)) in certs.iter().enumerate() {
        let Some(rc) = RawCert::parse(der) else {
            return TrustStatus::InvalidChain("unparsable certificate".into());
        };
        // Anchors are trusted as name+key; their own validity is not enforced.
        if anchor.is_none() && (at < rc.not_before || at > rc.not_after) {
            return TrustStatus::Expired;
        }
        if i == 0 {
            if rc.key_usage_bit(0) == Some(false) && rc.key_usage_bit(1) == Some(false) {
                return TrustStatus::InvalidChain("key usage does not allow signing".into());
            }
        } else {
            if anchor.is_none() && rc.basic_constraints_ca() != Some(true) {
                return TrustStatus::InvalidChain(format!("{} is not a CA", rc.subject_cn()));
            }
            if rc.key_usage_bit(5) == Some(false) {
                return TrustStatus::InvalidChain(format!(
                    "{} may not sign certificates",
                    rc.subject_cn()
                ));
            }
        }
    }
    TrustStatus::Trusted
}

fn chain_summary(certs: &[(Vec<u8>, Option<AnchorSource>)]) -> Vec<ChainCert> {
    certs
        .iter()
        .filter_map(|(der, anchor)| {
            let rc = RawCert::parse(der)?;
            Some(ChainCert {
                subject: rc.subject_cn(),
                subject_dn: rc.subject_dn(),
                issuer: rc.issuer_cn(),
                serial_hex: hex(rc.serial),
                not_before: format_unix(rc.not_before),
                not_after: format_unix(rc.not_after),
                der: der.clone(),
                anchor: *anchor,
            })
        })
        .collect()
}

// -------------------------------------------------------------------- revocation

enum RevMode<'a> {
    Embedded,
    #[allow(dead_code)]
    Online(&'a mut Vec<String>),
}

/// Revocation for every non-anchor certificate of the chain.
fn check_chain_revocation(
    sig: &SignatureInfo,
    certs: &[(Vec<u8>, Option<AnchorSource>)],
    mut mode: RevMode<'_>,
) -> RevocationStatus {
    let mut overall: Option<RevocationSource> = None;
    let mut unknown: Option<String> = None;
    let ts_time = sig.trusted_timestamp_time();
    for w in certs.windows(2) {
        let (cert_der, anchor) = (&w[0].0, w[0].1);
        if anchor.is_some() {
            break;
        }
        let (Some(cert), Some(issuer)) = (RawCert::parse(cert_der), RawCert::parse(&w[1].0)) else {
            continue;
        };
        let mut found: Option<(CertRev, RevocationSource)> = None;
        for o in &sig.embedded_ocsps_der {
            if let Ok(r) = revocation::check_ocsp_response(o, &cert, &issuer) {
                found = Some((r, RevocationSource::EmbeddedOcsp));
                break;
            }
        }
        if found.is_none() {
            for c in &sig.embedded_crls_der {
                if let Ok(r) = revocation::check_crl(c, &cert, &issuer) {
                    found = Some((r, RevocationSource::EmbeddedCrl));
                    break;
                }
            }
        }
        #[cfg(feature = "online")]
        if found.is_none() {
            if let RevMode::Online(errors) = &mut mode {
                match revocation::fetch_ocsp(&cert, &issuer) {
                    Ok(r) => found = Some((r, RevocationSource::Ocsp)),
                    Err(e1) => match revocation::fetch_crl(&cert, &issuer) {
                        Ok(r) => found = Some((r, RevocationSource::Crl)),
                        Err(e2) => errors.push(format!("{}: OCSP: {e1}; CRL: {e2}", cert.subject_cn())),
                    },
                }
            }
        }
        #[cfg(not(feature = "online"))]
        let _ = &mut mode;
        match found {
            Some((CertRev::Revoked { time, reason }, via)) => {
                return RevocationStatus::Revoked {
                    date: format_unix(time),
                    reason,
                    via,
                    after_signing: ts_time.is_some_and(|t| time > t),
                    subject: cert.subject_cn(),
                };
            }
            Some((CertRev::Good, via)) => {
                // Report the leaf's source; intermediates only matter if revoked.
                overall.get_or_insert(via);
            }
            None => {
                unknown.get_or_insert_with(|| format!("no revocation data for {}", cert.subject_cn()));
            }
        }
    }
    match (unknown, overall) {
        (Some(u), _) => {
            if let RevMode::Online(errors) = mode {
                if let Some(e) = errors.first() {
                    return RevocationStatus::Unknown(e.clone());
                }
            }
            RevocationStatus::Unknown(u)
        }
        (None, Some(via)) => RevocationStatus::Good { via },
        (None, None) => RevocationStatus::NotChecked,
    }
}

fn apply_revocation(sig: &mut SignatureInfo, rev: RevocationStatus, online: bool) {
    if sig.trust == TrustStatus::Trusted || sig.trust == TrustStatus::RevocationUnknown {
        match &rev {
            RevocationStatus::Revoked { date, reason, after_signing: false, .. } => {
                sig.trust = TrustStatus::Revoked { date: date.clone(), reason: reason.clone() };
            }
            RevocationStatus::Unknown(_) if online => sig.trust = TrustStatus::RevocationUnknown,
            RevocationStatus::Good { .. } => sig.trust = TrustStatus::Trusted,
            _ => {}
        }
    }
    sig.revocation = rev;
}

// ------------------------------------------------------------------ entry points

fn pool_for(sig: &SignatureInfo) -> Vec<Vec<u8>> {
    sig.embedded_certs_der.clone()
}

fn evaluate_tsa(sig: &mut SignatureInfo, store: &TrustStore) {
    let Some(ts) = sig.timestamp.as_mut() else {
        return;
    };
    if !ts.valid {
        ts.tsa_trusted = Some(false);
        return;
    }
    let Some(cert) = ts.tsa_cert_der.clone() else {
        return;
    };
    let mut pool = ts.tsa_certs_der.clone();
    pool.extend(sig.embedded_certs_der.iter().cloned());
    let built = build_chain(&cert, &pool, store, ts.time_unix);
    ts.tsa_trusted = Some(built.status == TrustStatus::Trusted);
}

/// Offline trust evaluation of one signature (chain + embedded revocation data).
pub fn evaluate_signature_trust(sig: &mut SignatureInfo, store: &TrustStore) {
    evaluate_tsa(sig, store);
    let Some(leaf) = sig.signer_cert_der.clone() else {
        sig.trust = TrustStatus::InvalidChain("signer certificate not embedded".into());
        return;
    };
    let built = build_chain(&leaf, &pool_for(sig), store, sig.validation_time());
    sig.chain = chain_summary(&built.certs);
    sig.trust = built.status;
    let rev = check_chain_revocation(sig, &built.certs, RevMode::Embedded);
    apply_revocation(sig, rev, false);
}

/// Offline trust evaluation for every signature of a report.
pub fn evaluate_trust(report: &mut VerifyReport, store: &TrustStore) {
    for s in &mut report.signatures {
        evaluate_signature_trust(s, store);
    }
}

/// Online check: completes missing intermediates via AIA caIssuers and queries
/// OCSP (falling back to CRL) for each certificate. Blocking — call off the UI thread.
#[cfg(feature = "online")]
pub fn check_revocation_online(report: &mut VerifyReport, store: &TrustStore) {
    for sig in &mut report.signatures {
        check_signature_online(sig, store);
    }
}

#[cfg(feature = "online")]
fn check_signature_online(sig: &mut SignatureInfo, store: &TrustStore) {
    evaluate_tsa(sig, store);
    let Some(leaf) = sig.signer_cert_der.clone() else {
        return;
    };
    let mut pool = pool_for(sig);
    let at = sig.validation_time();
    let mut built = build_chain(&leaf, &pool, store, at);
    for _ in 0..4 {
        if built.status != TrustStatus::UnknownIssuer {
            break;
        }
        let top_der = built.certs.last().unwrap().0.clone();
        let Some(top) = RawCert::parse(&top_der) else { break };
        let mut fetched = false;
        for url in top.aia_uris(crate::raw::OID_AD_CA_ISSUERS) {
            if let Ok(bytes) = crate::http::get(&url, 1024 * 1024) {
                for c in certs_from_aia(&bytes) {
                    if !pool.contains(&c) {
                        pool.push(c);
                        fetched = true;
                    }
                }
            }
        }
        if !fetched {
            break;
        }
        built = build_chain(&leaf, &pool, store, at);
    }
    sig.chain = chain_summary(&built.certs);
    sig.trust = built.status;
    if !matches!(sig.trust, TrustStatus::Trusted) {
        // Revocation of an untrusted chain is not meaningful, but still show embedded info.
        let rev = check_chain_revocation(sig, &built.certs, RevMode::Embedded);
        apply_revocation(sig, rev, false);
        return;
    }
    let mut errors = Vec::new();
    let rev = check_chain_revocation(sig, &built.certs, RevMode::Online(&mut errors));
    apply_revocation(sig, rev, true);
}

#[cfg(feature = "online")]
fn certs_from_aia(bytes: &[u8]) -> Vec<Vec<u8>> {
    if RawCert::parse(bytes).is_some() {
        return vec![bytes.to_vec()];
    }
    if let Some(sd) = crate::raw::RawSignedData::parse_content_info(bytes) {
        return sd.certs.iter().map(|c| c.to_vec()).collect();
    }
    certs_from_bytes(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{build_crl, CertSpec, Pki};
    use chrono::{Duration, Utc};

    fn sig_for(pki: &Pki) -> SignatureInfo {
        let mut s = SignatureInfo::empty("Sig1");
        s.signer_cert_der = Some(pki.leaf.clone());
        s.embedded_certs_der = vec![pki.leaf.clone(), pki.inter.clone()];
        s.status = crate::SignatureStatus::Valid;
        s
    }

    fn store_with(root: &[u8]) -> TrustStore {
        let mut st = TrustStore::empty();
        st.add_anchor_der(root.to_vec(), AnchorSource::User);
        st
    }

    #[test]
    fn chain_trusted_untrusted_and_self_signed() {
        let pki = Pki::new();
        let mut s = sig_for(&pki);
        evaluate_signature_trust(&mut s, &store_with(&pki.root));
        assert_eq!(s.trust, TrustStatus::Trusted);
        assert_eq!(s.chain.len(), 3);
        assert_eq!(s.chain[2].anchor, Some(AnchorSource::User));
        assert_eq!(s.verdict(), TrustVerdict::Good);

        let mut s = sig_for(&pki);
        evaluate_signature_trust(&mut s, &TrustStore::empty());
        assert_eq!(s.trust, TrustStatus::UnknownIssuer);
        assert_eq!(s.verdict(), TrustVerdict::Warning);

        // Missing intermediate -> unknown issuer even with the root trusted.
        let mut s = sig_for(&pki);
        s.embedded_certs_der = vec![pki.leaf.clone()];
        evaluate_signature_trust(&mut s, &store_with(&pki.root));
        assert_eq!(s.trust, TrustStatus::UnknownIssuer);

        let (ss, _) = CertSpec::new("Self").build_self_signed();
        let mut s = SignatureInfo::empty("Sig2");
        s.signer_cert_der = Some(ss.clone());
        s.status = crate::SignatureStatus::Valid;
        evaluate_signature_trust(&mut s, &TrustStore::empty());
        assert_eq!(s.trust, TrustStatus::SelfSigned);
        // Explicitly trusting the self-signed cert makes it trusted.
        evaluate_signature_trust(&mut s, &store_with(&ss));
        assert_eq!(s.trust, TrustStatus::Trusted);

        // A root with the same name but a different key is not accepted.
        let (fake_root, _) = CertSpec::new("Test Root CA").ca().build_self_signed();
        let mut s = sig_for(&pki);
        evaluate_signature_trust(&mut s, &store_with(&fake_root));
        assert_eq!(s.trust, TrustStatus::UnknownIssuer);
    }

    #[test]
    fn expired_and_non_ca_issuer() {
        let now = Utc::now();
        let pki = Pki::with_leaf(
            CertSpec::new("Old Signer").validity(now - Duration::days(30), now - Duration::days(1)),
        );
        let mut s = sig_for(&pki);
        evaluate_signature_trust(&mut s, &store_with(&pki.root));
        assert_eq!(s.trust, TrustStatus::Expired);
        // Valid when the (claimed) signing time is inside the validity period.
        s.claimed_signing_time = Some((now - Duration::days(10)).timestamp());
        evaluate_signature_trust(&mut s, &store_with(&pki.root));
        assert_eq!(s.trust, TrustStatus::Trusted);

        // Leaf used as an issuer (no CA bit) is rejected.
        let (root, root_key) = CertSpec::new("R").ca().build_self_signed();
        let (mid, mid_key) = CertSpec::new("NotCA").build_signed_by(&root, &root_key);
        let (leaf, _) = CertSpec::new("L").build_signed_by(&mid, &mid_key);
        let mut s = SignatureInfo::empty("x");
        s.signer_cert_der = Some(leaf);
        s.embedded_certs_der = vec![mid];
        evaluate_signature_trust(&mut s, &store_with(&root));
        assert!(matches!(s.trust, TrustStatus::InvalidChain(_)), "{:?}", s.trust);
    }

    #[test]
    fn embedded_crl_revokes() {
        let pki = Pki::with_leaf(CertSpec::new("Leaf").serial(77));
        let mut s = sig_for(&pki);
        s.embedded_crls_der = vec![
            build_crl(&pki.inter, &pki.inter_key, &[(77, Utc::now() - Duration::hours(3))]),
            build_crl(&pki.root, &pki.root_key, &[]),
        ];
        evaluate_signature_trust(&mut s, &store_with(&pki.root));
        assert!(matches!(s.trust, TrustStatus::Revoked { .. }), "{:?}", s.trust);
        assert_eq!(s.verdict(), TrustVerdict::Bad);

        let mut s = sig_for(&pki);
        s.embedded_crls_der = vec![
            build_crl(&pki.inter, &pki.inter_key, &[]),
            build_crl(&pki.root, &pki.root_key, &[]),
        ];
        evaluate_signature_trust(&mut s, &store_with(&pki.root));
        assert_eq!(s.trust, TrustStatus::Trusted);
        assert!(matches!(
            s.revocation,
            RevocationStatus::Good { via: RevocationSource::EmbeddedCrl }
        ));
    }

    #[test]
    fn user_dir_import_and_list() {
        let dir = std::env::current_dir().unwrap().join("target").join("trust-test-dir");
        let _ = std::fs::remove_dir_all(&dir);
        let pki = Pki::new();
        assert!(add_user_trusted_cert(&dir, &pki.root).unwrap());
        assert!(!add_user_trusted_cert(&dir, &pki.root).unwrap());
        let list = list_user_trusted_certs(&dir);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].subject, "Test Root CA");
        let mut store = TrustStore::empty();
        for (_, d) in read_user_dir(&dir) {
            store.add_anchor_der(d, AnchorSource::User);
        }
        assert_eq!(store.len(), 1);
        remove_user_trusted_cert(&list[0].path).unwrap();
        assert!(list_user_trusted_certs(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn system_store_loads() {
        // Must not panic; most CI machines have at least some roots.
        let _ = TrustStore::load_system().len();
    }
}
