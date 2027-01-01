use std::sync::Arc;

use chrono::Utc;
use const_oid::ObjectIdentifier;
use der::asn1::{OctetString, SetOfVec, UtcTime};
use der::{Any, Decode, Encode, Tag};
use pkcs8::DecodePrivateKey;
use sha2::{Digest, Sha256};
use spki::AlgorithmIdentifierOwned;
use azahar_engine::{Document, ObjRef, PdfObject};
use x509_cert::Certificate as X509Cert;

use crate::pkcs12::SigningIdentity;
use crate::signer::CmsSigner;
use crate::tsa::{TimestampProvider, OID_SIGNATURE_TIMESTAMP_TOKEN};
use crate::{Result, SignError};

const CONTENTS_RESERVED_BYTES: usize = 16384; // 32,768 hex chars (fits RSA-4096 + multi-cert chains)
/// Extra `/Contents` room for an RFC 3161 token (TSA certificate chains are often 4-10 KB).
const TIMESTAMP_RESERVED_BYTES: usize = 20480;
const BYTERANGE_PLACEHOLDER: &str = "[0 0000000000 0000000000 0000000000]";

const OID_ID_DATA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.7.1");
const OID_ID_SIGNED_DATA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.7.2");
const OID_CONTENT_TYPE: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.3");
const OID_MESSAGE_DIGEST: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.4");
const OID_SIGNING_TIME: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.5");
const OID_SIGNING_CERT_V2: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.16.2.47");
const OID_SHA256: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.16.840.1.101.3.4.2.1");
const OID_SHA256_WITH_RSA: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.11");
const OID_ECDSA_WITH_SHA256: ObjectIdentifier =
    ObjectIdentifier::new_unwrap("1.2.840.10045.4.3.2");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SignatureSubFilter {
    #[default]
    PadesB,
    Pkcs7Detached,
}

impl SignatureSubFilter {
    pub fn pdf_name(self) -> &'static str {
        match self {
            SignatureSubFilter::PadesB => "ETSI.CAdES.detached",
            SignatureSubFilter::Pkcs7Detached => "adbe.pkcs7.detached",
        }
    }
}

#[derive(Debug, Clone)]
pub struct VisibleSignatureRect {
    pub page_index: usize,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Default)]
pub struct SignOptions {
    pub reason: Option<String>,
    pub location: Option<String>,
    pub contact_info: Option<String>,
    pub subfilter: SignatureSubFilter,
    pub visible: Option<VisibleSignatureRect>,
}

/// Sign a PDF document using an incremental update, preserving all original bytes and signatures.
pub fn sign_pdf(pdf_bytes: &[u8], identity: &SigningIdentity, opts: &SignOptions) -> Result<Vec<u8>> {
    sign_pdf_with(pdf_bytes, identity, opts, None)
}

/// Sign with any [`CmsSigner`] (PKCS#12, OS keystore, PKCS#11 token). When `tsa` is given, an
/// RFC 3161 token over the signature value is embedded as `id-aa-signatureTimeStampToken`
/// (PAdES-B-T).
pub fn sign_pdf_with(
    pdf_bytes: &[u8],
    signer: &dyn CmsSigner,
    opts: &SignOptions,
    tsa: Option<&dyn TimestampProvider>,
) -> Result<Vec<u8>> {
    let subject_cn = signer.subject_cn();
    let reserved = CONTENTS_RESERVED_BYTES + if tsa.is_some() { TIMESTAMP_RESERVED_BYTES } else { 0 };
    let doc = Document::from_bytes(Arc::new(pdf_bytes.to_vec()))?;
    let root_ref = doc
        .root_ref()
        .ok_or_else(|| SignError::InvalidPdf("missing trailer /Root".to_string()))?;
    let catalog = doc.catalog()?;
    let catalog_dict = catalog
        .as_dict()
        .ok_or_else(|| SignError::InvalidPdf("catalog is not a dict".to_string()))?;

    let target_page_idx = opts
        .visible
        .as_ref()
        .map(|v| v.page_index.min(doc.page_count().saturating_sub(1)))
        .unwrap_or(0);
    let page_entry = doc.page_info(target_page_idx)?;
    let page_ref = page_entry
        .obj_ref
        .ok_or_else(|| SignError::InvalidPdf("target page is not an indirect object".to_string()))?;

    // Collect existing AcroForm fields.
    let mut existing_fields: Vec<ObjRef> = Vec::new();
    if let Some(af_obj) = catalog_dict.get("AcroForm") {
        if let Ok(af) = doc.resolve(af_obj) {
            if let Some(fields_obj) = af.dict_get("Fields") {
                if let Ok(PdfObject::Array(arr)) = doc.resolve(fields_obj) {
                    for f in arr {
                        if let Some(r) = f.as_ref() {
                            existing_fields.push(r);
                        }
                    }
                }
            }
        }
    }
    let sig_index = existing_fields.len() + 1;
    let field_name = format!("Signature{sig_index}");

    // Allocate new object numbers after the current max object number.
    let mut next_num = doc.max_obj_num() + 1;
    let sig_num = next_num;
    next_num += 1;
    let widget_num = next_num;
    next_num += 1;
    let ap_num = if opts.visible.is_some() {
        let n = next_num;
        next_num += 1;
        Some(n)
    } else {
        None
    };
    let font_num = if opts.visible.is_some() {
        let n = next_num;
        next_num += 1;
        Some(n)
    } else {
        None
    };
    let new_size = next_num;

    // Collect existing /Annots on the target page.
    let mut page_annots: Vec<String> = Vec::new();
    if let Some(annots_obj) = page_entry.dict.get("Annots") {
        match doc.resolve(annots_obj) {
            Ok(PdfObject::Array(arr)) => {
                if let Some(raw_arr) = annots_obj.as_array() {
                    for item in raw_arr {
                        page_annots.push(serialize_pdf_obj(item));
                    }
                } else {
                    for item in &arr {
                        page_annots.push(serialize_pdf_obj(item));
                    }
                }
            }
            _ => {}
        }
    }
    page_annots.push(format!("{widget_num} 0 R"));

    let now = Utc::now();
    let pdf_date = now.format("D:%Y%m%d%H%M%SZ").to_string();
    let display_date = now.format("%Y-%m-%d %H:%M UTC").to_string();

    // Start incremental output from exact original bytes.
    let mut out = pdf_bytes.to_vec();
    if !out.ends_with(b"\n") {
        out.push(b'\n');
    }

    let mut new_offsets: Vec<(u32, u16, usize)> = Vec::new();

    // 1. Write signature value dictionary object with fixed ByteRange & Contents slots.
    let sig_offset = out.len();
    let mut sig_body = format!(
        "{sig_num} 0 obj\n<< /Type /Sig /Filter /Adobe.PPKLite /SubFilter /{} /M ({}) /Name {}",
        opts.subfilter.pdf_name(),
        pdf_date,
        pdf_string_literal(&subject_cn)
    );
    if let Some(ref r) = opts.reason {
        if !r.trim().is_empty() {
            sig_body.push_str(&format!(" /Reason {}", pdf_string_literal(r)));
        }
    }
    if let Some(ref loc) = opts.location {
        if !loc.trim().is_empty() {
            sig_body.push_str(&format!(" /Location {}", pdf_string_literal(loc)));
        }
    }
    if let Some(ref c) = opts.contact_info {
        if !c.trim().is_empty() {
            sig_body.push_str(&format!(" /ContactInfo {}", pdf_string_literal(c)));
        }
    }
    sig_body.push_str(" /ByteRange ");
    let br_start = out.len() + sig_body.len();
    sig_body.push_str(BYTERANGE_PLACEHOLDER);
    sig_body.push_str(" /Contents <");
    let contents_hex_start = out.len() + sig_body.len();
    sig_body.push_str(&"0".repeat(reserved * 2));
    let contents_hex_end = out.len() + sig_body.len();
    sig_body.push_str("> >>\nendobj\n");
    out.extend_from_slice(sig_body.as_bytes());
    new_offsets.push((sig_num, 0, sig_offset));

    // 2. Optional visible appearance Form XObject + font.
    if let (Some(vis), Some(ap_n), Some(f_n)) = (&opts.visible, ap_num, font_num) {
        let f_off = out.len();
        out.extend_from_slice(
            format!("{f_n} 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>\nendobj\n")
                .as_bytes(),
        );
        new_offsets.push((f_n, 0, f_off));

        let w = vis.width.max(40.0);
        let h = vis.height.max(24.0);
        let reason_line = opts
            .reason
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Digitally signed");
        let avail_w = (w - 12.0).max(20.0);
        let cn_size =
            (avail_w / (subject_cn.chars().count().max(1) as f64 * 0.62)).clamp(5.0, 8.0);
        let reason_size =
            (avail_w / (reason_line.chars().count().max(1) as f64 * 0.55)).clamp(5.0, 6.5);
        let stream_txt = format!(
            "q\n\
             0 0 {w:.2} {h:.2} re W n\n\
             0.95 0.97 1 rg 0 0 {w:.2} {h:.2} re f\n\
             0.12 0.35 0.65 RG 1.2 w 0.6 0.6 {:.2} {:.2} re S\n\
             0.10 0.25 0.50 rg\n\
             BT /F1 {cn_size:.2} Tf 6 {:.2} Td {} Tj ET\n\
             0.20 0.20 0.20 rg\n\
             BT /F1 {reason_size:.2} Tf 6 {:.2} Td {} Tj ET\n\
             BT /F1 6 Tf 6 {:.2} Td {} Tj ET\n\
             Q",
            w - 1.2,
            h - 1.2,
            h - 12.0,
            pdf_winansi_literal(&subject_cn),
            h - 22.0,
            pdf_winansi_literal(reason_line),
            (h - 31.0).max(4.0),
            pdf_winansi_literal(&display_date),
        );
        let ap_off = out.len();
        out.extend_from_slice(
            format!(
                "{ap_n} 0 obj\n<< /Type /XObject /Subtype /Form /BBox [0 0 {w:.2} {h:.2}] /Resources << /Font << /F1 {f_n} 0 R >> >> /Length {} >>\nstream\n{stream_txt}\nendstream\nendobj\n",
                stream_txt.len()
            )
            .as_bytes(),
        );
        new_offsets.push((ap_n, 0, ap_off));
    }

    // 3. Write Widget annotation object.
    let rect_str = match &opts.visible {
        Some(v) => format!(
            "[{:.2} {:.2} {:.2} {:.2}]",
            v.x,
            v.y,
            v.x + v.width.max(40.0),
            v.y + v.height.max(24.0)
        ),
        None => "[0 0 0 0]".to_string(),
    };
    let ap_entry = ap_num
        .map(|n| format!(" /AP << /N {n} 0 R >>"))
        .unwrap_or_default();
    let widget_off = out.len();
    out.extend_from_slice(
        format!(
            "{widget_num} 0 obj\n<< /Type /Annot /Subtype /Widget /FT /Sig /T {} /V {sig_num} 0 R /P {} {} R /F 132 /Rect {rect_str}{ap_entry} >>\nendobj\n",
            pdf_string_literal(&field_name),
            page_ref.num,
            page_ref.gen
        )
        .as_bytes(),
    );
    new_offsets.push((widget_num, 0, widget_off));

    // 4. Write updated Page dictionary (preserving existing entries, updating /Annots).
    let mut updated_page_dict = page_entry.dict.clone();
    updated_page_dict.remove("Annots");
    let mut page_str = format!("{} {} obj\n<<", page_ref.num, page_ref.gen);
    for (k, v) in &updated_page_dict {
        page_str.push_str(&format!(" /{k} {}", serialize_pdf_obj(v)));
    }
    page_str.push_str(&format!(" /Annots [{}] >>\nendobj\n", page_annots.join(" ")));
    let page_off = out.len();
    out.extend_from_slice(page_str.as_bytes());
    new_offsets.push((page_ref.num, page_ref.gen, page_off));

    // 5. Write updated Catalog dictionary with /AcroForm << /Fields [...] /SigFlags 3 >>.
    existing_fields.push(ObjRef::new(widget_num, 0));
    let fields_str: String = existing_fields
        .iter()
        .map(|r| format!("{} {} R", r.num, r.gen))
        .collect::<Vec<_>>()
        .join(" ");
    let mut updated_cat = catalog_dict.clone();
    updated_cat.remove("AcroForm");
    let mut cat_str = format!("{} {} obj\n<<", root_ref.num, root_ref.gen);
    for (k, v) in &updated_cat {
        cat_str.push_str(&format!(" /{k} {}", serialize_pdf_obj(v)));
    }
    cat_str.push_str(&format!(
        " /AcroForm << /Fields [{fields_str}] /SigFlags 3 >> >>\nendobj\n"
    ));
    let cat_off = out.len();
    out.extend_from_slice(cat_str.as_bytes());
    new_offsets.push((root_ref.num, root_ref.gen, cat_off));

    // 6. Write incremental xref table + trailer pointing /Prev to old startxref.
    let xref_off = out.len();
    new_offsets.sort_by_key(|(num, _, _)| *num);
    out.extend_from_slice(b"xref\n");
    for (num, gen, off) in &new_offsets {
        out.extend_from_slice(
            format!("{num} 1\n{off:010} {gen:05} n \n").as_bytes(),
        );
    }
    let prev = doc.xref.last_startxref;
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {new_size} /Root {} {} R /Prev {prev} >>\nstartxref\n{xref_off}\n%%EOF\n",
            root_ref.num, root_ref.gen
        )
        .as_bytes(),
    );

    // 7. Patch /ByteRange in place (exact byte width preserved with trailing spaces).
    let b0 = 0usize;
    let l0 = contents_hex_start - 1; // up to and excluding '<'
    let b1 = contents_hex_end + 1; // starting right after '>'
    let l1 = out.len() - b1;
    let mut br_formatted = format!("[{b0} {l0} {b1} {l1}]");
    while br_formatted.len() < BYTERANGE_PLACEHOLDER.len() {
        br_formatted.push(' ');
    }
    if br_formatted.len() > BYTERANGE_PLACEHOLDER.len() {
        return Err(SignError::InvalidPdf(
            "PDF too large for reserved /ByteRange slot".to_string(),
        ));
    }
    out[br_start..br_start + BYTERANGE_PLACEHOLDER.len()]
        .copy_from_slice(br_formatted.as_bytes());

    // 8. Compute SHA-256 over both ByteRange spans.
    let mut hasher = Sha256::new();
    hasher.update(&out[b0..b0 + l0]);
    hasher.update(&out[b1..b1 + l1]);
    let message_digest: [u8; 32] = hasher.finalize().into();

    // 9. Build RFC 5652 CMS SignedData DER (PAdES-B or PKCS#7 detached).
    let cms_der = build_cms_signed_data(signer, &message_digest, opts.subfilter, now, tsa)?;
    if cms_der.len() > reserved {
        return Err(SignError::SignatureTooLarge);
    }

    // 10. Write hex-encoded CMS DER into /Contents <...>.
    let mut hex_buf = String::with_capacity(cms_der.len() * 2);
    for b in &cms_der {
        hex_buf.push_str(&format!("{b:02X}"));
    }
    out[contents_hex_start..contents_hex_start + hex_buf.len()]
        .copy_from_slice(hex_buf.as_bytes());

    Ok(out)
}

fn build_cms_signed_data(
    signer: &dyn CmsSigner,
    message_digest: &[u8; 32],
    subfilter: SignatureSubFilter,
    now: chrono::DateTime<Utc>,
    tsa: Option<&dyn TimestampProvider>,
) -> Result<Vec<u8>> {
    let leaf_der = signer.certificate_der().to_vec();
    let cert = X509Cert::from_der(&leaf_der)
        .map_err(|e| SignError::Certificate(format!("invalid cert DER: {e}")))?;

    // Build signed attributes as DER SET OF Attribute (tag 0x31).
    let mut attrs: Vec<Vec<u8>> = Vec::new();

    // Attribute: contentType = id-data
    attrs.push(encode_attr(
        OID_CONTENT_TYPE,
        OID_ID_DATA
            .to_der()
            .map_err(|e| SignError::Cms(e.to_string()))?,
    )?);

    // Attribute: signingTime
    let st = UtcTime::from_unix_duration(std::time::Duration::from_secs(
        now.timestamp().max(0) as u64,
    ))
    .map_err(|e| SignError::Cms(e.to_string()))?;
    attrs.push(encode_attr(
        OID_SIGNING_TIME,
        st.to_der().map_err(|e| SignError::Cms(e.to_string()))?,
    )?);

    // Attribute: messageDigest
    let md_os = OctetString::new(message_digest.as_slice())
        .map_err(|e| SignError::Cms(e.to_string()))?;
    attrs.push(encode_attr(
        OID_MESSAGE_DIGEST,
        md_os.to_der().map_err(|e| SignError::Cms(e.to_string()))?,
    )?);

    // Attribute (PAdES-B / ETSI.CAdES.detached): id-aa-signingCertificateV2
    if subfilter == SignatureSubFilter::PadesB {
        let cert_hash = Sha256::digest(&leaf_der);
        let ess_cert_id_v2 = der_seq(&[der_octet_string(&cert_hash)]);
        let signing_cert_v2 = der_seq(&[der_seq(&[ess_cert_id_v2])]);
        attrs.push(encode_attr(OID_SIGNING_CERT_V2, signing_cert_v2)?);
    }

    // Sort attributes lexicographically per DER SET OF rule (X.690 §11.6).
    attrs.sort();
    let signed_attrs_set = der_set_from_encoded(&attrs);

    // Sign the DER SET OF signed attributes.
    let (sig_alg_oid, sig_bytes) = signer.sign(&signed_attrs_set)?;

    // Build SignerInfo.
    let issuer_der = cert
        .tbs_certificate
        .issuer
        .to_der()
        .map_err(|e| SignError::Certificate(e.to_string()))?;
    let serial_der = cert
        .tbs_certificate
        .serial_number
        .to_der()
        .map_err(|e| SignError::Certificate(e.to_string()))?;
    let issuer_and_serial = der_seq(&[issuer_der, serial_der]);

    let alg_sha256 = AlgorithmIdentifierOwned {
        oid: OID_SHA256,
        parameters: Some(Any::null()),
    }
    .to_der()
    .map_err(|e| SignError::Cms(e.to_string()))?;

    let alg_sig = AlgorithmIdentifierOwned {
        oid: sig_alg_oid,
        parameters: if sig_alg_oid == OID_SHA256_WITH_RSA {
            Some(Any::null())
        } else {
            None
        },
    }
    .to_der()
    .map_err(|e| SignError::Cms(e.to_string()))?;

    // SignedAttrs encoded with IMPLICIT [0] tag (0xA0) inside SignerInfo.
    let mut implicit_attrs = signed_attrs_set.clone();
    if let Some(first) = implicit_attrs.first_mut() {
        *first = 0xA0;
    }

    let mut signer_info_parts = vec![
        der_int_u8(1), // CMSVersion v1
        issuer_and_serial,
        alg_sha256.clone(),
        implicit_attrs,
        alg_sig,
        der_octet_string(&sig_bytes),
    ];
    // PAdES-B-T: unsignedAttrs [1] IMPLICIT { id-aa-signatureTimeStampToken }
    if let Some(tsa) = tsa {
        let imprint: [u8; 32] = Sha256::digest(&sig_bytes).into();
        let token = tsa.timestamp(&imprint)?;
        let attr = encode_attr(OID_SIGNATURE_TIMESTAMP_TOKEN, token)?;
        signer_info_parts.push(der_tag_wrap(0xA1, &attr));
    }
    let signer_info = der_seq(&signer_info_parts);

    // Build certificates [0] IMPLICIT CertificateSet
    let chain = signer.chain_der();
    let mut cert_blobs: Vec<Vec<u8>> = Vec::with_capacity(1 + chain.len());
    cert_blobs.push(leaf_der.clone());
    cert_blobs.extend(chain);
    let certs_ctx0 = der_tag_wrap(0xA0, &cert_blobs.concat());

    // EncapsulatedContentInfo (detached: id-data with no content)
    let encap_content = der_seq(&[der_oid(OID_ID_DATA)]);

    // SignedData
    let signed_data = der_seq(&[
        der_int_u8(1), // version
        der_set_from_encoded(&[alg_sha256]),
        encap_content,
        certs_ctx0,
        der_set_from_encoded(&[signer_info]),
    ]);

    // ContentInfo wrapping SignedData
    let content_info = der_seq(&[der_oid(OID_ID_SIGNED_DATA), der_tag_wrap(0xA0, &signed_data)]);

    // Sanity check parseability with `cms::content_info::ContentInfo`.
    let _ = cms::content_info::ContentInfo::from_der(&content_info)
        .map_err(|e| SignError::Cms(format!("generated CMS failed self-check: {e}")))?;

    Ok(content_info)
}

pub(crate) fn sign_bytes_with_key(pkcs8_der: &[u8], data: &[u8]) -> Result<(ObjectIdentifier, Vec<u8>)> {
    use signature::{SignatureEncoding, Signer};

    // Try RSA PKCS#8 first
    if let Ok(rsa_key) = rsa::RsaPrivateKey::from_pkcs8_der(pkcs8_der) {
        let signing_key = rsa::pkcs1v15::SigningKey::<Sha256>::new(rsa_key);
        let sig = signing_key.sign(data);
        return Ok((OID_SHA256_WITH_RSA, sig.to_vec()));
    }
    // Try ECDSA P-256
    if let Ok(ec_key) = p256::ecdsa::SigningKey::from_pkcs8_der(pkcs8_der) {
        let sig: p256::ecdsa::DerSignature = ec_key.sign(data);
        return Ok((OID_ECDSA_WITH_SHA256, sig.as_bytes().to_vec()));
    }
    // Try ECDSA P-384
    if let Ok(ec_key) = p384::ecdsa::SigningKey::from_pkcs8_der(pkcs8_der) {
        let sig: p384::ecdsa::DerSignature = ec_key.sign(data);
        let oid_384 = ObjectIdentifier::new_unwrap("1.2.840.10045.4.3.3");
        return Ok((oid_384, sig.as_bytes().to_vec()));
    }
    Err(SignError::Key(
        "unsupported private key type (supported: RSA, ECDSA P-256, ECDSA P-384)".to_string(),
    ))
}

fn encode_attr(oid: ObjectIdentifier, value_der: Vec<u8>) -> Result<Vec<u8>> {
    let mut set = SetOfVec::new();
    let any_val = Any::from_der(&value_der).map_err(|e| SignError::Cms(e.to_string()))?;
    set.insert(any_val)
        .map_err(|e| SignError::Cms(e.to_string()))?;
    let set_der = set.to_der().map_err(|e| SignError::Cms(e.to_string()))?;
    Ok(der_seq(&[der_oid(oid), set_der]))
}

fn der_oid(oid: ObjectIdentifier) -> Vec<u8> {
    der_tag_wrap(Tag::ObjectIdentifier.into(), oid.as_bytes())
}

fn der_int_u8(v: u8) -> Vec<u8> {
    vec![0x02, 0x01, v]
}

fn der_octet_string(bytes: &[u8]) -> Vec<u8> {
    der_tag_wrap(Tag::OctetString.into(), bytes)
}

fn der_seq(items: &[Vec<u8>]) -> Vec<u8> {
    let body = items.concat();
    der_tag_wrap(0x30, &body)
}

fn der_set_from_encoded(items: &[Vec<u8>]) -> Vec<u8> {
    let body = items.concat();
    der_tag_wrap(0x31, &body)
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
    } else if len <= 0xFF_FFFF {
        out.push(0x83);
        let b = (len as u32).to_be_bytes();
        out.extend_from_slice(&b[1..]);
    } else {
        out.push(0x84);
        out.extend_from_slice(&(len as u32).to_be_bytes());
    }
    out.extend_from_slice(body);
    out
}

/// Encode a PDF text string (UTF-16BE with BOM when non-ASCII, literal ASCII otherwise).
fn pdf_string_literal(s: &str) -> String {
    if s.is_ascii() {
        let mut out = String::with_capacity(s.len() + 2);
        out.push('(');
        for b in s.bytes() {
            match b {
                b'(' | b')' | b'\\' => {
                    out.push('\\');
                    out.push(b as char);
                }
                0x20..=0x7E => out.push(b as char),
                other => out.push_str(&format!("\\{other:03o}")),
            }
        }
        out.push(')');
        out
    } else {
        let mut out = String::with_capacity(s.len() * 4 + 6);
        out.push_str("<FEFF");
        for u in s.encode_utf16() {
            out.push_str(&format!("{u:04X}"));
        }
        out.push('>');
        out
    }
}

/// Encode a string for Type1 `/Helvetica` (WinAnsiEncoding) in visible signature stamps.
fn pdf_winansi_literal(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('(');
    for ch in s.chars() {
        let b = match ch {
            '\u{0020}'..='\u{007E}' => ch as u8,
            '\u{00A0}'..='\u{00FF}' => ch as u8,
            '€' => 0x80,
            '–' => 0x96,
            '—' => 0x97,
            _ => b'?',
        };
        match b {
            b'(' | b')' | b'\\' => {
                out.push('\\');
                out.push(b as char);
            }
            0x20..=0x7E => out.push(b as char),
            other => out.push_str(&format!("\\{other:03o}")),
        }
    }
    out.push(')');
    out
}

fn serialize_pdf_obj(obj: &PdfObject) -> String {
    match obj {
        PdfObject::Null => "null".to_string(),
        PdfObject::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        PdfObject::Int(i) => i.to_string(),
        PdfObject::Real(r) => {
            if r.fract() == 0.0 {
                format!("{r:.1}")
            } else {
                format!("{r}")
            }
        }
        PdfObject::Name(n) => format!("/{n}"),
        PdfObject::Str(bytes) => {
            let mut s = String::with_capacity(bytes.len() * 2 + 2);
            s.push('<');
            for b in bytes {
                s.push_str(&format!("{b:02X}"));
            }
            s.push('>');
            s
        }
        PdfObject::Array(arr) => {
            let inner: Vec<String> = arr.iter().map(serialize_pdf_obj).collect();
            format!("[{}]", inner.join(" "))
        }
        PdfObject::Dict(d) => {
            let mut s = String::from("<<");
            for (k, v) in d {
                s.push_str(&format!(" /{k} {}", serialize_pdf_obj(v)));
            }
            s.push_str(" >>");
            s
        }
        PdfObject::Ref(r) => format!("{} {} R", r.num, r.gen),
        PdfObject::Stream(_) => "null".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pkcs12::{generate_test_p12, load_pkcs12};
    use crate::verify::{verify_pdf, SignatureStatus};

    #[test]
    fn sign_verify_tamper_and_double_sign() {
        let pdf = azahar_engine::build_simple_pdf(
            400.0,
            600.0,
            b"0.1 0.3 0.7 rg 40 500 320 40 re f",
        );
        let p12 = generate_test_p12("Ana Muñoz García", "secret123").unwrap();
        let id = load_pkcs12(&p12, "secret123").unwrap();
        assert_eq!(id.subject_cn, "Ana Muñoz García");

        // 1. Sign with PAdES-B visible stamp
        let signed = sign_pdf(
            &pdf,
            &id,
            &SignOptions {
                reason: Some("Aprobado".to_string()),
                location: Some("Madrid".to_string()),
                contact_info: None,
                subfilter: SignatureSubFilter::PadesB,
                visible: Some(VisibleSignatureRect {
                    page_index: 0,
                    x: 40.0,
                    y: 40.0,
                    width: 180.0,
                    height: 60.0,
                }),
            },
        )
        .unwrap();

        let report = verify_pdf(&signed).unwrap();
        assert_eq!(report.signatures.len(), 1);
        let s1 = &report.signatures[0];
        assert_eq!(s1.status, SignatureStatus::Valid, "status was {:?}", s1.status);
        assert!(s1.covers_whole_document);
        assert_eq!(s1.subfilter.as_deref(), Some("ETSI.CAdES.detached"));
        assert_eq!(s1.page_idx, Some(0));
        let wr = s1.widget_rect.expect("visible signature should have normalized widget_rect");
        assert!(wr[0] > 0.0 && wr[2] > wr[0] && wr[1] > 0.0 && wr[3] > wr[1]);

        assert!(
            signed
                .windows(b"/Encoding /WinAnsiEncoding".len())
                .any(|w| w == b"/Encoding /WinAnsiEncoding"),
            "visible signature font must declare /Encoding /WinAnsiEncoding"
        );

        // Ensure signed PDF still renders cleanly (with visible stamp!)
        let doc = Document::from_bytes(Arc::new(signed.clone())).unwrap();
        assert!(doc.render_page_fit(0, 300).is_ok());

        // 2. Flip 1 byte in covered content and confirm InvalidDigest
        let mut tampered = signed.clone();
        tampered[20] ^= 0x01;
        let rep_bad = verify_pdf(&tampered).unwrap();
        assert_eq!(rep_bad.signatures[0].status, SignatureStatus::InvalidDigest);

        // 3. Double sign incrementally: first stays valid with post-mods, second covers whole doc
        let double_signed = sign_pdf(
            &signed,
            &id,
            &SignOptions {
                reason: Some("Segunda firma".to_string()),
                location: None,
                contact_info: None,
                subfilter: SignatureSubFilter::Pkcs7Detached,
                visible: None,
            },
        )
        .unwrap();
        let rep2 = verify_pdf(&double_signed).unwrap();
        assert_eq!(rep2.signatures.len(), 2);
        assert_eq!(
            rep2.signatures[0].status,
            SignatureStatus::ValidWithPostModifications
        );
        assert_eq!(rep2.signatures[1].status, SignatureStatus::Valid);
        assert!(rep2.signatures[1].covers_whole_document);
    }

    #[test]
    fn pades_b_t_with_chain_is_trusted_and_timestamped() {
        use crate::trust::{evaluate_trust, AnchorSource, TrustStatus, TrustStore, TrustVerdict};
        let pdf = azahar_engine::build_simple_pdf(300.0, 300.0, b"0 0 1 rg 10 10 50 50 re f");
        let pki = crate::testutil::Pki::new();
        let tsa = crate::tsa::LocalTsa::new();
        let opts = SignOptions {
            reason: None,
            location: None,
            contact_info: None,
            subfilter: SignatureSubFilter::PadesB,
            visible: None,
        };
        let signed = sign_pdf_with(&pdf, &pki.identity(), &opts, Some(&tsa)).unwrap();
        let mut report = verify_pdf(&signed).unwrap();
        let s = &report.signatures[0];
        assert_eq!(s.status, SignatureStatus::Valid);
        let ts = s.timestamp.as_ref().expect("timestamp attribute");
        assert!(ts.valid, "{:?}", ts.error);
        assert!(s.claimed_signing_time.is_some());
        assert!(s.embedded_certs_der.contains(&pki.inter));

        let mut store = TrustStore::empty();
        store.add_anchor_der(pki.root.clone(), AnchorSource::User);
        store.add_anchor_der(tsa.cert_der.clone(), AnchorSource::User);
        evaluate_trust(&mut report, &store);
        let s = &report.signatures[0];
        assert_eq!(s.trust, TrustStatus::Trusted);
        assert_eq!(s.chain.len(), 3);
        assert_eq!(s.timestamp.as_ref().unwrap().tsa_trusted, Some(true));
        assert_eq!(s.trusted_timestamp_time(), Some(ts_time(&report)));
        assert_eq!(s.verdict(), TrustVerdict::Good);

        // Untrusted root -> cryptographically valid but warning.
        let mut report = verify_pdf(&signed).unwrap();
        evaluate_trust(&mut report, &TrustStore::empty());
        assert_eq!(report.signatures[0].trust, TrustStatus::UnknownIssuer);
        assert_eq!(report.signatures[0].verdict(), TrustVerdict::Warning);
    }

    fn ts_time(r: &crate::VerifyReport) -> i64 {
        r.signatures[0].timestamp.as_ref().unwrap().time_unix
    }
}
