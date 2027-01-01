use std::sync::Arc;

use cms::cert::CertificateChoices;
use cms::content_info::ContentInfo;
use cms::signed_data::{SignedData, SignerIdentifier};
use const_oid::ObjectIdentifier;
use der::{Decode, Encode};
use digest::Digest;
use sha1::Sha1;
use sha2::{Sha256, Sha384, Sha512};
use azahar_engine::object::{mat_mul, mat_transform_point, parse_rect, IDENTITY_MAT};
use azahar_engine::{Document, ObjRef, PageEntry, PdfObject};
use x509_cert::Certificate as X509Cert;

use crate::asn1::{parse_time, Tlv};
use crate::pkcs12::extract_cn;
use crate::raw::{RawSignedData, OID_SIGNING_TIME};
use crate::trust::{ChainCert, RevocationStatus, TrustStatus, TrustVerdict};
use crate::tsa::{verify_timestamp_token, TimestampInfo, OID_SIGNATURE_TIMESTAMP_TOKEN};
use crate::{Result, SignError};

const OID_ADBE_REVOCATION_ARCHIVAL: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.113583.1.1.8");

const OID_CONTENT_TYPE_SIGNED_DATA: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.113549.1.7.2");
const OID_MESSAGE_DIGEST: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.4");

const OID_SHA1: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.14.3.2.26");
const OID_SHA256: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.16.840.1.101.3.4.2.1");
const OID_SHA384: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.16.840.1.101.3.4.2.2");
const OID_SHA512: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.16.840.1.101.3.4.2.3");

const OID_RSA_ENCRYPTION: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.1");
const OID_SHA1_WITH_RSA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.5");
const OID_SHA256_WITH_RSA: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.11");
const OID_SHA384_WITH_RSA: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.12");
const OID_SHA512_WITH_RSA: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.13");
const OID_EC_PUBLIC_KEY: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.10045.2.1");
const OID_ECDSA_WITH_SHA256: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.10045.4.3.2");
const OID_ECDSA_WITH_SHA384: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.10045.4.3.3");

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignatureStatus {
    Valid,
    ValidWithPostModifications,
    InvalidDigest,
    InvalidSignature,
    Malformed(String),
}

#[derive(Debug, Clone)]
pub struct SignatureInfo {
    pub field_name: String,
    pub signer_name: Option<String>,
    pub issuer_name: Option<String>,
    pub serial_hex: Option<String>,
    pub not_before: Option<String>,
    pub not_after: Option<String>,
    pub date: Option<String>,
    pub reason: Option<String>,
    pub location: Option<String>,
    pub contact_info: Option<String>,
    pub subfilter: Option<String>,
    pub covers_whole_document: bool,
    pub page_idx: Option<usize>,
    /// Normalized `[x0, y0, x1, y1]` widget stamp rectangle in unrotated page space (`[0..1]`).
    pub widget_rect: Option<[f32; 4]>,
    pub status: SignatureStatus,
    /// DER of the signer certificate (TSA certificate for document timestamps).
    pub signer_cert_der: Option<Vec<u8>>,
    /// Certificates embedded in the CMS and the PDF `/DSS`.
    pub embedded_certs_der: Vec<Vec<u8>>,
    /// OCSP responses from `adbe-revocationInfoArchival` and `/DSS /OCSPs`.
    pub embedded_ocsps_der: Vec<Vec<u8>>,
    /// CRLs from the CMS, `adbe-revocationInfoArchival` and `/DSS /CRLs`.
    pub embedded_crls_der: Vec<Vec<u8>>,
    /// Signer-claimed signing time (CMS `signingTime`, else `/M`), Unix seconds.
    pub claimed_signing_time: Option<i64>,
    /// RFC 3161 signature timestamp (PAdES-B-T) or document timestamp token.
    pub timestamp: Option<TimestampInfo>,
    /// `true` for `/SubFilter /ETSI.RFC3161` document timestamps.
    pub is_document_timestamp: bool,
    /// Signer trust (filled by [`crate::evaluate_trust`] / [`crate::check_revocation_online`]).
    pub trust: TrustStatus,
    /// Certificate path, leaf first (filled by trust evaluation).
    pub chain: Vec<ChainCert>,
    pub revocation: RevocationStatus,
}

impl SignatureInfo {
    pub(crate) fn empty(field_name: &str) -> Self {
        Self {
            field_name: field_name.to_string(),
            signer_name: None,
            issuer_name: None,
            serial_hex: None,
            not_before: None,
            not_after: None,
            date: None,
            reason: None,
            location: None,
            contact_info: None,
            subfilter: None,
            covers_whole_document: false,
            page_idx: None,
            widget_rect: None,
            status: SignatureStatus::Malformed("missing /ByteRange or /Contents".to_string()),
            signer_cert_der: None,
            embedded_certs_der: Vec::new(),
            embedded_ocsps_der: Vec::new(),
            embedded_crls_der: Vec::new(),
            claimed_signing_time: None,
            timestamp: None,
            is_document_timestamp: false,
            trust: TrustStatus::NotChecked,
            chain: Vec::new(),
            revocation: RevocationStatus::NotChecked,
        }
    }

    /// Timestamp time when the token is valid and its TSA is trusted.
    pub fn trusted_timestamp_time(&self) -> Option<i64> {
        self.timestamp
            .as_ref()
            .filter(|t| t.valid && t.tsa_trusted == Some(true))
            .map(|t| t.time_unix)
    }

    /// Time at which certificates are validated: trusted timestamp, else the
    /// claimed signing time, else now.
    pub fn validation_time(&self) -> i64 {
        self.trusted_timestamp_time()
            .or(self.claimed_signing_time)
            .unwrap_or_else(|| chrono::Utc::now().timestamp())
    }

    /// Combined integrity + trust verdict for UI colouring.
    pub fn verdict(&self) -> TrustVerdict {
        match self.status {
            SignatureStatus::Valid => {}
            SignatureStatus::ValidWithPostModifications => {
                if matches!(self.trust, TrustStatus::Revoked { .. }) {
                    return TrustVerdict::Bad;
                }
                return TrustVerdict::Warning;
            }
            _ => return TrustVerdict::Bad,
        }
        if self.timestamp.as_ref().is_some_and(|t| !t.valid) {
            return TrustVerdict::Warning;
        }
        match self.trust {
            TrustStatus::Trusted => TrustVerdict::Good,
            TrustStatus::Revoked { .. } => TrustVerdict::Bad,
            _ => TrustVerdict::Warning,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct VerifyReport {
    pub signatures: Vec<SignatureInfo>,
}

/// Convert a PDF annotation `/Rect` into normalized `[0..1]` top-left unrotated page coordinates.
fn normalize_widget_rect(page: &PageEntry, raw: [f64; 4]) -> Option<[f32; 4]> {
    let rx0 = raw[0].min(raw[2]);
    let ry0 = raw[1].min(raw[3]);
    let rx1 = raw[0].max(raw[2]);
    let ry1 = raw[1].max(raw[3]);
    if (rx1 - rx0) < 1.0 || (ry1 - ry0) < 1.0 {
        return None;
    }
    let vb = page.view_box();
    let vw = (vb[2] - vb[0]).abs().max(1e-6);
    let vh = (vb[3] - vb[1]).abs().max(1e-6);
    let rot = ((page.rotate % 360) + 360) % 360;
    let t_origin = [1.0, 0.0, 0.0, 1.0, -vb[0], -vb[1]];
    let (r_mat, rw, rh) = match rot {
        90 => ([0.0, -1.0, 1.0, 0.0, 0.0, vw], vh, vw),
        180 => ([-1.0, 0.0, 0.0, -1.0, vw, vh], vw, vh),
        270 => ([0.0, 1.0, -1.0, 0.0, vh, 0.0], vh, vw),
        _ => (IDENTITY_MAT, vw, vh),
    };
    let scale_flip = [1.0 / rw.max(1e-6), 0.0, 0.0, -1.0 / rh.max(1e-6), 0.0, 1.0];
    let ctm = mat_mul(mat_mul(t_origin, r_mat), scale_flip);
    let corners = [
        mat_transform_point(ctm, rx0, ry0),
        mat_transform_point(ctm, rx1, ry0),
        mat_transform_point(ctm, rx1, ry1),
        mat_transform_point(ctm, rx0, ry1),
    ];
    let x0 = corners.iter().map(|p| p.0).fold(f64::INFINITY, f64::min).clamp(0.0, 1.0) as f32;
    let y0 = corners.iter().map(|p| p.1).fold(f64::INFINITY, f64::min).clamp(0.0, 1.0) as f32;
    let x1 = corners.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max).clamp(0.0, 1.0) as f32;
    let y1 = corners.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max).clamp(0.0, 1.0) as f32;
    if (x1 - x0) > 0.002 && (y1 - y0) > 0.002 {
        Some([x0, y0, x1, y1])
    } else {
        None
    }
}

/// Format an ISO 32000 PDF date string (`D:YYYYMMDDHHmmSS+HH'mm'`) into a readable timestamp.
pub(crate) fn format_pdf_date(raw: String) -> String {
    let s = raw.strip_prefix("D:").unwrap_or(&raw);
    let bytes = s.as_bytes();
    if bytes.len() < 8 || !bytes[..8].iter().all(|b| b.is_ascii_digit()) {
        return raw;
    }
    let yyyy = &s[0..4];
    let mm = &s[4..6];
    let dd = &s[6..8];
    let mut out = format!("{yyyy}-{mm}-{dd}");
    if bytes.len() >= 14 && bytes[8..14].iter().all(|b| b.is_ascii_digit()) {
        out.push_str(&format!(" {}:{}:{}", &s[8..10], &s[10..12], &s[12..14]));
        if bytes.len() > 14 {
            let tz = s[14..].replace('\'', ":").trim_end_matches(':').to_string();
            if !tz.is_empty() {
                out.push(' ');
                out.push_str(&tz);
            }
        }
    }
    out
}

/// Inspect and cryptographically verify all digital signature fields in a PDF.
pub fn verify_pdf(pdf_bytes: &[u8]) -> Result<VerifyReport> {
    let doc = Document::from_bytes(Arc::new(pdf_bytes.to_vec()))?;
    let mut sig_fields: Vec<(String, PdfObject, Option<usize>, Option<[f32; 4]>)> = Vec::new();
    let mut seen_refs = std::collections::HashSet::new();

    // Map annotation ObjRef -> (page_idx, normalized widget rect) across all pages.
    let mut annot_locs: std::collections::HashMap<ObjRef, (usize, Option<[f32; 4]>)> =
        std::collections::HashMap::new();
    let mut page_annots: Vec<(usize, PdfObject, Option<ObjRef>, Option<[f32; 4]>)> = Vec::new();
    for p_idx in 0..doc.page_count() {
        let Ok(page) = doc.page_info(p_idx) else {
            continue;
        };
        let Some(annots_obj) = page.dict.get("Annots") else {
            continue;
        };
        let Ok(PdfObject::Array(annots)) = doc.resolve(annots_obj) else {
            continue;
        };
        for a in annots {
            let aref = a.as_ref();
            if let Ok(ad) = doc.resolve(&a) {
                let wrect = ad
                    .dict_get("Rect")
                    .and_then(|o| doc.resolve(o).ok())
                    .and_then(|o| parse_rect(&o))
                    .and_then(|r| normalize_widget_rect(&page, r));
                if let Some(r) = aref {
                    annot_locs.insert(r, (p_idx, wrect));
                }
                page_annots.push((p_idx, ad, aref, wrect));
            }
        }
    }

    // 1. Collect from /Catalog -> /AcroForm -> /Fields
    if let Ok(catalog) = doc.catalog() {
        if let Some(af_obj) = catalog.dict_get("AcroForm") {
            if let Ok(af) = doc.resolve(af_obj) {
                if let Some(fields_obj) = af.dict_get("Fields") {
                    if let Ok(PdfObject::Array(fields)) = doc.resolve(fields_obj) {
                        for f in fields {
                            let fref = f.as_ref();
                            if let Some(r) = fref {
                                if !seen_refs.insert(r) {
                                    continue;
                                }
                            }
                            if let Ok(fd) = doc.resolve(&f) {
                                if fd.dict_get("FT").and_then(|o| o.as_name()) == Some("Sig") {
                                    let name = fd
                                        .dict_get("T")
                                        .and_then(|o| o.as_text_string())
                                        .unwrap_or_else(|| "Signature".to_string());
                                    let mut loc = fref.and_then(|r| annot_locs.get(&r).copied());
                                    if loc.is_none() {
                                        // Check /Kids widget annotations
                                        if let Some(kids_obj) = fd.dict_get("Kids") {
                                            if let Ok(PdfObject::Array(kids)) = doc.resolve(kids_obj)
                                            {
                                                for k in kids {
                                                    if let Some(kr) = k.as_ref() {
                                                        if let Some(found) = annot_locs.get(&kr) {
                                                            loc = Some(*found);
                                                            break;
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                    if let Some(v) = fd.dict_get("V") {
                                        if let Ok(v_res) = doc.resolve(v) {
                                            sig_fields.push((
                                                name,
                                                v_res,
                                                loc.map(|l| l.0),
                                                loc.and_then(|l| l.1),
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 2. Also scan page /Annots for any orphan /Sig widgets not listed in /AcroForm /Fields.
    for (p_idx, ad, aref, wrect) in page_annots {
        if let Some(r) = aref {
            if !seen_refs.insert(r) {
                continue;
            }
        }
        if ad.dict_get("FT").and_then(|o| o.as_name()) == Some("Sig") {
            let name = ad
                .dict_get("T")
                .and_then(|o| o.as_text_string())
                .unwrap_or_else(|| "Signature".to_string());
            if let Some(v) = ad.dict_get("V") {
                if let Ok(v_res) = doc.resolve(v) {
                    sig_fields.push((name, v_res, Some(p_idx), wrect));
                }
            }
        }
    }

    let dss = collect_dss(&doc);
    let mut signatures = Vec::with_capacity(sig_fields.len());
    for (field_name, sig_obj, page_idx, widget_rect) in sig_fields {
        let mut info =
            verify_single_signature(pdf_bytes, &doc, field_name, &sig_obj, page_idx, widget_rect);
        info.embedded_certs_der.extend(dss.certs.iter().cloned());
        info.embedded_ocsps_der.extend(dss.ocsps.iter().cloned());
        info.embedded_crls_der.extend(dss.crls.iter().cloned());
        signatures.push(info);
    }

    Ok(VerifyReport { signatures })
}

fn verify_single_signature(
    pdf_bytes: &[u8],
    doc: &Document,
    field_name: String,
    sig_obj: &PdfObject,
    page_idx: Option<usize>,
    widget_rect: Option<[f32; 4]>,
) -> SignatureInfo {
    let raw_m = sig_obj.dict_get("M").and_then(|o| o.as_text_string());
    let mut info = SignatureInfo {
        signer_name: sig_obj.dict_get("Name").and_then(|o| o.as_text_string()),
        claimed_signing_time: raw_m.as_deref().and_then(parse_pdf_date_unix),
        date: raw_m.map(format_pdf_date),
        reason: sig_obj.dict_get("Reason").and_then(|o| o.as_text_string()),
        location: sig_obj.dict_get("Location").and_then(|o| o.as_text_string()),
        contact_info: sig_obj
            .dict_get("ContactInfo")
            .and_then(|o| o.as_text_string()),
        subfilter: sig_obj
            .dict_get("SubFilter")
            .and_then(|o| o.as_name())
            .map(str::to_owned),
        page_idx,
        widget_rect,
        ..SignatureInfo::empty(&field_name)
    };

    let Some(br_obj) = sig_obj.dict_get("ByteRange") else {
        return info;
    };
    let Ok(PdfObject::Array(br_arr)) = doc.resolve(br_obj) else {
        info.status = SignatureStatus::Malformed("invalid /ByteRange array".to_string());
        return info;
    };
    if br_arr.len() != 4 {
        info.status = SignatureStatus::Malformed("/ByteRange must have 4 ints".to_string());
        return info;
    }
    let vals: Option<Vec<usize>> = br_arr
        .iter()
        .map(|o| o.as_int().and_then(|v| (v >= 0).then_some(v as usize)))
        .collect();
    let Some(br) = vals else {
        info.status = SignatureStatus::Malformed("non-integer /ByteRange".to_string());
        return info;
    };
    let (b0, l0, b1, l1) = (br[0], br[1], br[2], br[3]);
    let end0 = b0.saturating_add(l0);
    let end1 = b1.saturating_add(l1);
    if end0 > b1 || end0 > pdf_bytes.len() || end1 > pdf_bytes.len() {
        info.status = SignatureStatus::Malformed("/ByteRange out of bounds".to_string());
        return info;
    }
    info.covers_whole_document = b0 == 0 && end1 == pdf_bytes.len();

    let Some(contents_obj) = sig_obj.dict_get("Contents") else {
        info.status = SignatureStatus::Malformed("missing /Contents".to_string());
        return info;
    };
    let Ok(PdfObject::Str(mut cms_bytes)) = doc.resolve(contents_obj) else {
        info.status = SignatureStatus::Malformed("/Contents is not a hex string".to_string());
        return info;
    };
    // Trim trailing zero padding bytes placed inside fixed-size PDF /Contents slot.
    while cms_bytes.last() == Some(&0) {
        cms_bytes.pop();
    }

    if info.subfilter.as_deref() == Some("ETSI.RFC3161") {
        let mut covered = Vec::with_capacity(l0 + l1);
        covered.extend_from_slice(&pdf_bytes[b0..end0]);
        covered.extend_from_slice(&pdf_bytes[b1..end1]);
        let raw_full = sig_obj.dict_get("Contents").and_then(|o| o.as_bytes()).unwrap_or(&[]);
        let token = der_element_len(raw_full).map(|n| &raw_full[..n]).unwrap_or(&cms_bytes);
        verify_document_timestamp(&mut info, token, &covered);
        return info;
    }

    let ci = match ContentInfo::from_der(&cms_bytes) {
        Ok(c) => c,
        Err(_) => {
            // In case the DER itself genuinely ended with 0x00, try parsing from exact DER TLV length.
            let raw_full = sig_obj
                .dict_get("Contents")
                .and_then(|o| o.as_bytes())
                .unwrap_or(&[]);
            match der_element_len(raw_full)
                .and_then(|len| ContentInfo::from_der(&raw_full[..len]).ok())
            {
                Some(c) => c,
                None => {
                    info.status = SignatureStatus::Malformed("invalid CMS ContentInfo DER".to_string());
                    return info;
                }
            }
        }
    };

    if ci.content_type != OID_CONTENT_TYPE_SIGNED_DATA {
        info.status = SignatureStatus::Malformed("CMS content is not SignedData".to_string());
        return info;
    }
    let sd_der = match ci.content.to_der() {
        Ok(b) => b,
        Err(e) => {
            info.status = SignatureStatus::Malformed(format!("CMS encode error: {e}"));
            return info;
        }
    };
    let sd = match SignedData::from_der(&sd_der) {
        Ok(s) => s,
        Err(e) => {
            info.status = SignatureStatus::Malformed(format!("invalid SignedData: {e}"));
            return info;
        }
    };

    let Some(signer_info) = sd.signer_infos.0.iter().next() else {
        info.status = SignatureStatus::Malformed("no SignerInfo present".to_string());
        return info;
    };

    // Locate signer certificate.
    let signer_cert = find_signer_cert(&sd, &signer_info.sid);
    let Some(cert) = signer_cert else {
        info.status = SignatureStatus::Malformed("signer certificate not embedded".to_string());
        return info;
    };

    info.signer_name = Some(extract_cn(&cert.tbs_certificate.subject));
    info.issuer_name = Some(extract_cn(&cert.tbs_certificate.issuer));
    info.serial_hex = Some(hex_encode(cert.tbs_certificate.serial_number.as_bytes()));
    info.not_before = Some(cert.tbs_certificate.validity.not_before.to_string());
    info.not_after = Some(cert.tbs_certificate.validity.not_after.to_string());

    // Hash the two ByteRange slices.
    let digest_oid = signer_info.digest_alg.oid;
    let slice1 = &pdf_bytes[b0..end0];
    let slice2 = &pdf_bytes[b1..end1];
    let computed_digest = match compute_digest(digest_oid, slice1, slice2) {
        Ok(d) => d,
        Err(e) => {
            info.status = SignatureStatus::Malformed(e.to_string());
            return info;
        }
    };

    // Build message to verify against signature value.
    let verify_target: Vec<u8> = if let Some(ref signed_attrs) = signer_info.signed_attrs {
        // Verify messageDigest attribute matches ByteRange digest.
        let mut attr_digest = None;
        for attr in signed_attrs.iter() {
            if attr.oid == OID_MESSAGE_DIGEST {
                if let Some(first_val) = attr.values.iter().next() {
                    if let Ok(os) = der::asn1::OctetString::from_der(&first_val.to_der().unwrap_or_default()) {
                        attr_digest = Some(os.as_bytes().to_vec());
                    }
                }
            }
        }
        if attr_digest.as_deref() != Some(computed_digest.as_slice()) {
            info.status = SignatureStatus::InvalidDigest;
            return info;
        }
        // RFC 5652 §5.4: SignedAttrs MUST be hashed with universal SET tag (0x31).
        let mut encoded = match signed_attrs.to_der() {
            Ok(b) => b,
            Err(e) => {
                info.status = SignatureStatus::Malformed(format!("signed_attrs DER: {e}"));
                return info;
            }
        };
        if let Some(tag) = encoded.first_mut() {
            *tag = 0x31;
        }
        encoded
    } else {
        let mut buf = Vec::with_capacity(slice1.len() + slice2.len());
        buf.extend_from_slice(slice1);
        buf.extend_from_slice(slice2);
        buf
    };

    let sig_bytes = signer_info.signature.as_bytes();
    let spki_der = match cert.tbs_certificate.subject_public_key_info.to_der() {
        Ok(b) => b,
        Err(e) => {
            info.status = SignatureStatus::Malformed(format!("SPKI encode: {e}"));
            return info;
        }
    };

    let ok = verify_crypto_signature(
        &spki_der,
        signer_info.signature_algorithm.oid,
        digest_oid,
        &verify_target,
        sig_bytes,
    );

    let raw_full = sig_obj.dict_get("Contents").and_then(|o| o.as_bytes()).unwrap_or(&[]);
    let exact = der_element_len(raw_full).map(|n| &raw_full[..n]).unwrap_or(&cms_bytes);
    if let Ok(der) = cert.to_der() {
        info.signer_cert_der = Some(der);
    }
    fill_cms_extras(&mut info, exact);

    info.status = if ok {
        if info.covers_whole_document {
            SignatureStatus::Valid
        } else {
            SignatureStatus::ValidWithPostModifications
        }
    } else {
        SignatureStatus::InvalidSignature
    };

    info
}

/// Certificates, CRLs, signingTime, revocation archival and timestamp from the raw CMS.
fn fill_cms_extras(info: &mut SignatureInfo, cms_der: &[u8]) {
    let Some(sd) = RawSignedData::parse_content_info(cms_der) else {
        return;
    };
    info.embedded_certs_der.extend(sd.certs.iter().map(|c| c.to_vec()));
    info.embedded_crls_der.extend(sd.crls.iter().map(|c| c.to_vec()));
    let Some(si) = sd.signers.first() else {
        return;
    };
    if let Some(t) = si
        .signed_attr(OID_SIGNING_TIME)
        .and_then(|a| a.values.first())
        .and_then(parse_time)
    {
        info.claimed_signing_time = Some(t);
    }
    if let Some(arch) = si
        .signed_attr(OID_ADBE_REVOCATION_ARCHIVAL)
        .and_then(|a| a.values.first())
    {
        for part in arch.children() {
            let Some(list) = Tlv::parse_one(part.value) else { continue };
            let items = list.children().into_iter().map(|t| t.raw.to_vec());
            match part.tag {
                0xA0 => info.embedded_crls_der.extend(items),
                0xA1 => info.embedded_ocsps_der.extend(items),
                _ => {}
            }
        }
    }
    if let Some(tok) = si
        .unsigned_attrs
        .iter()
        .find(|a| a.oid == OID_SIGNATURE_TIMESTAMP_TOKEN)
        .and_then(|a| a.values.first())
    {
        let ts = verify_timestamp_token(tok.raw, si.signature);
        info.embedded_certs_der.extend(ts.tsa_certs_der.iter().cloned());
        info.timestamp = Some(ts);
    }
}

/// `/SubFilter /ETSI.RFC3161`: the token's imprint covers the ByteRange bytes.
fn verify_document_timestamp(info: &mut SignatureInfo, token: &[u8], covered: &[u8]) {
    info.is_document_timestamp = true;
    let ts = verify_timestamp_token(token, covered);
    info.signer_name = ts.tsa_name.clone().or(info.signer_name.take());
    info.signer_cert_der = ts.tsa_cert_der.clone();
    if let Some(rc) = ts.tsa_cert_der.as_deref().and_then(crate::raw::RawCert::parse) {
        info.issuer_name = Some(rc.issuer_cn());
        info.serial_hex = Some(crate::asn1::hex(rc.serial));
        info.not_before = Some(crate::asn1::format_unix(rc.not_before));
        info.not_after = Some(crate::asn1::format_unix(rc.not_after));
    }
    info.embedded_certs_der.extend(ts.tsa_certs_der.iter().cloned());
    if ts.error.is_none() || ts.time_unix != 0 {
        info.claimed_signing_time = Some(ts.time_unix);
        info.date = Some(ts.time.clone());
    }
    info.status = if ts.valid {
        if info.covers_whole_document {
            SignatureStatus::Valid
        } else {
            SignatureStatus::ValidWithPostModifications
        }
    } else if ts.error.as_deref().is_some_and(|e| e.contains("imprint")) {
        SignatureStatus::InvalidDigest
    } else {
        SignatureStatus::InvalidSignature
    };
    info.timestamp = Some(ts);
}

#[derive(Default)]
struct DssData {
    certs: Vec<Vec<u8>>,
    ocsps: Vec<Vec<u8>>,
    crls: Vec<Vec<u8>>,
}

/// Document Security Store (PAdES-LT) `/DSS << /Certs /OCSPs /CRLs >>` streams.
fn collect_dss(doc: &Document) -> DssData {
    let mut out = DssData::default();
    let Ok(catalog) = doc.catalog() else {
        return out;
    };
    let Some(dss) = catalog.dict_get("DSS").and_then(|o| doc.resolve(o).ok()) else {
        return out;
    };
    let read = |key: &str, into: &mut Vec<Vec<u8>>| {
        let Some(PdfObject::Array(items)) = dss.dict_get(key).and_then(|o| doc.resolve(o).ok())
        else {
            return;
        };
        for it in items.iter().take(500) {
            let r = it.as_ref();
            if let Ok(obj) = doc.resolve(it) {
                if let Some(stream) = obj.as_stream() {
                    if let Ok(data) = doc.decode_stream(stream, r) {
                        into.push(data);
                    }
                }
            }
        }
    };
    read("Certs", &mut out.certs);
    read("OCSPs", &mut out.ocsps);
    read("CRLs", &mut out.crls);
    out
}

/// Parse a PDF date (`D:YYYYMMDDHHmmSS+HH'mm'`) into Unix seconds (UTC).
fn parse_pdf_date_unix(raw: &str) -> Option<i64> {
    let s = raw.strip_prefix("D:").unwrap_or(raw);
    let num = |a: usize, b: usize| -> Option<u32> { s.get(a..b)?.parse().ok() };
    let year: i32 = s.get(0..4)?.parse().ok()?;
    let date = chrono::NaiveDate::from_ymd_opt(year, num(4, 6).unwrap_or(1), num(6, 8).unwrap_or(1))?;
    let dt = date.and_hms_opt(num(8, 10).unwrap_or(0), num(10, 12).unwrap_or(0), num(12, 14).unwrap_or(0))?;
    let mut ts = dt.and_utc().timestamp();
    if let Some(sign) = s.get(14..15) {
        let off = (num(15, 17).unwrap_or(0) as i64) * 3600
            + (s.get(18..20).and_then(|m| m.parse::<i64>().ok()).unwrap_or(0)) * 60;
        match sign {
            "+" => ts -= off,
            "-" => ts += off,
            _ => {}
        }
    }
    Some(ts)
}

fn find_signer_cert(sd: &SignedData, sid: &SignerIdentifier) -> Option<X509Cert> {
    let certs = sd.certificates.as_ref()?;
    for choice in certs.0.iter() {
        if let CertificateChoices::Certificate(cert) = choice {
            match sid {
                SignerIdentifier::IssuerAndSerialNumber(isn) => {
                    if cert.tbs_certificate.issuer == isn.issuer
                        && cert.tbs_certificate.serial_number == isn.serial_number
                    {
                        return Some(cert.clone());
                    }
                }
                SignerIdentifier::SubjectKeyIdentifier(_) => {
                    return Some(cert.clone());
                }
            }
        }
    }
    None
}

fn compute_digest(oid: ObjectIdentifier, part1: &[u8], part2: &[u8]) -> Result<Vec<u8>> {
    if oid == OID_SHA256 {
        let mut h = Sha256::new();
        h.update(part1);
        h.update(part2);
        Ok(h.finalize().to_vec())
    } else if oid == OID_SHA384 {
        let mut h = Sha384::new();
        h.update(part1);
        h.update(part2);
        Ok(h.finalize().to_vec())
    } else if oid == OID_SHA512 {
        let mut h = Sha512::new();
        h.update(part1);
        h.update(part2);
        Ok(h.finalize().to_vec())
    } else if oid == OID_SHA1 {
        let mut h = Sha1::new();
        h.update(part1);
        h.update(part2);
        Ok(h.finalize().to_vec())
    } else {
        Err(SignError::Cms(format!("unsupported digest OID: {oid}")))
    }
}

fn verify_crypto_signature(
    spki_der: &[u8],
    sig_alg_oid: ObjectIdentifier,
    digest_oid: ObjectIdentifier,
    message: &[u8],
    sig_bytes: &[u8],
) -> bool {
    let Ok(spki) = spki::SubjectPublicKeyInfoRef::from_der(spki_der) else {
        return false;
    };
    let key_oid = spki.algorithm.oid;

    if key_oid == OID_RSA_ENCRYPTION
        || matches!(
            sig_alg_oid,
            OID_RSA_ENCRYPTION
                | OID_SHA256_WITH_RSA
                | OID_SHA384_WITH_RSA
                | OID_SHA512_WITH_RSA
                | OID_SHA1_WITH_RSA
        )
    {
        use pkcs8::DecodePublicKey;
        use rsa::pkcs1v15::{Signature as RsaSig, VerifyingKey};
        use signature::Verifier;

        let Ok(pub_key) = rsa::RsaPublicKey::from_public_key_der(spki_der) else {
            return false;
        };
        let Ok(sig) = RsaSig::try_from(sig_bytes) else {
            return false;
        };
        if sig_alg_oid == OID_SHA256_WITH_RSA || digest_oid == OID_SHA256 {
            return VerifyingKey::<Sha256>::new(pub_key)
                .verify(message, &sig)
                .is_ok();
        }
        if sig_alg_oid == OID_SHA384_WITH_RSA || digest_oid == OID_SHA384 {
            return VerifyingKey::<Sha384>::new(pub_key)
                .verify(message, &sig)
                .is_ok();
        }
        if sig_alg_oid == OID_SHA512_WITH_RSA || digest_oid == OID_SHA512 {
            return VerifyingKey::<Sha512>::new(pub_key)
                .verify(message, &sig)
                .is_ok();
        }
        if sig_alg_oid == OID_SHA1_WITH_RSA || digest_oid == OID_SHA1 {
            return VerifyingKey::<Sha1>::new(pub_key)
                .verify(message, &sig)
                .is_ok();
        }
        return false;
    }

    if key_oid == OID_EC_PUBLIC_KEY
        || matches!(sig_alg_oid, OID_ECDSA_WITH_SHA256 | OID_ECDSA_WITH_SHA384)
    {
        use pkcs8::DecodePublicKey;
        use signature::Verifier;

        if let Ok(vk) = p256::ecdsa::VerifyingKey::from_public_key_der(spki_der) {
            if let Ok(sig) = p256::ecdsa::DerSignature::from_bytes(sig_bytes) {
                if vk.verify(message, &sig).is_ok() {
                    return true;
                }
            }
            if let Ok(sig) = p256::ecdsa::Signature::from_slice(sig_bytes) {
                return vk.verify(message, &sig).is_ok();
            }
            return false;
        }
        if let Ok(vk) = p384::ecdsa::VerifyingKey::from_public_key_der(spki_der) {
            if let Ok(sig) = p384::ecdsa::DerSignature::from_bytes(sig_bytes) {
                if vk.verify(message, &sig).is_ok() {
                    return true;
                }
            }
            if let Ok(sig) = p384::ecdsa::Signature::from_slice(sig_bytes) {
                return vk.verify(message, &sig).is_ok();
            }
            return false;
        }
    }

    false
}

/// Compute total byte length of the first DER TLV element (safe against trailing 0x00 bytes).
fn der_element_len(data: &[u8]) -> Option<usize> {
    if data.len() < 2 {
        return None;
    }
    let len_byte = data[1];
    if (len_byte & 0x80) == 0 {
        let len = (len_byte as usize) + 2;
        return (len <= data.len()).then_some(len);
    }
    let n_octets = (len_byte & 0x7F) as usize;
    if n_octets == 0 || n_octets > 4 || 2 + n_octets > data.len() {
        return None;
    }
    let mut len = 0usize;
    for i in 0..n_octets {
        len = (len << 8) | data[2 + i] as usize;
    }
    let total = 2usize.checked_add(n_octets)?.checked_add(len)?;
    (total <= data.len()).then_some(total)
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02X}"));
    }
    s
}
