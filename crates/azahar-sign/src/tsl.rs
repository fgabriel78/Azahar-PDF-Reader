//! Minimal ETSI TS 119 612 Trusted List (TSL) reader: extracts the X.509
//! certificates of CA/QC (and CA/PKC) services.
//!
//! The XML digital signature of the list is **not** verified — importing a
//! TSL is an explicit user trust decision.

use crate::raw::{base64_decode, RawCert};

/// Find `<prefix:Name ...>` / `</prefix:Name>` boundaries regardless of namespace prefix.
fn find_tag(hay: &str, from: usize, local: &str, closing: bool) -> Option<(usize, usize)> {
    let mut i = from;
    while let Some(off) = hay[i..].find('<') {
        let start = i + off;
        let rest = &hay[start + 1..];
        let rest_trim = if closing {
            match rest.strip_prefix('/') {
                Some(r) => r,
                None => {
                    i = start + 1;
                    continue;
                }
            }
        } else {
            rest
        };
        let name_end = rest_trim
            .find(|c: char| c.is_whitespace() || c == '>' || c == '/')
            .unwrap_or(rest_trim.len());
        let qname = &rest_trim[..name_end];
        let lname = qname.rsplit(':').next().unwrap_or(qname);
        if lname == local {
            let end = hay[start..].find('>').map(|e| start + e + 1)?;
            return Some((start, end));
        }
        i = start + 1;
    }
    None
}

/// Iterate over the inner text of every `<*:local>` element in `hay`.
fn elements<'a>(hay: &'a str, local: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some((_, open_end)) = find_tag(hay, pos, local, false) {
        let Some((close_start, close_end)) = find_tag(hay, open_end, local, true) else {
            break;
        };
        out.push(&hay[open_end..close_start]);
        pos = close_end;
    }
    out
}

fn is_ca_service(service_type: &str) -> bool {
    let t = service_type.trim();
    t.ends_with("/Svctype/CA/QC") || t.ends_with("/Svctype/CA/PKC")
}

/// Extract DER certificates of CA/QC and CA/PKC services from a TSL XML document.
pub fn extract_tsl_certificates(xml: &str) -> Vec<Vec<u8>> {
    let mut out: Vec<Vec<u8>> = Vec::new();
    for service in elements(xml, "TSPService") {
        let Some(info) = elements(service, "ServiceInformation").into_iter().next() else {
            continue;
        };
        let is_ca = elements(info, "ServiceTypeIdentifier")
            .first()
            .is_some_and(|t| is_ca_service(t));
        if !is_ca {
            continue;
        }
        for sdi in elements(info, "ServiceDigitalIdentity") {
            for b64 in elements(sdi, "X509Certificate") {
                if let Ok(der) = base64_decode(b64) {
                    if RawCert::parse(&der).is_some() && !out.contains(&der) {
                        out.push(der);
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::CertSpec;
    use base64ct::{Base64, Encoding};

    #[test]
    fn extracts_only_ca_service_certs() {
        let (ca, _) = CertSpec::new("QC CA").ca().build_self_signed();
        let (tsa, _) = CertSpec::new("QTSA").build_self_signed();
        let (signer, _) = CertSpec::new("List signer").build_self_signed();
        let b = |d: &[u8]| {
            let s = Base64::encode_string(d);
            // Wrap like real lists do.
            s.as_bytes().chunks(64).map(|c| std::str::from_utf8(c).unwrap()).collect::<Vec<_>>().join("\n")
        };
        let xml = format!(
            r#"<?xml version="1.0"?>
<tsl:TrustServiceStatusList xmlns:tsl="http://uri.etsi.org/02231/v2#" xmlns:ds="http://www.w3.org/2000/09/xmldsig#">
 <tsl:TrustServiceProviderList><tsl:TrustServiceProvider><tsl:TSPServices>
  <tsl:TSPService><tsl:ServiceInformation>
   <tsl:ServiceTypeIdentifier>http://uri.etsi.org/TrstSvc/Svctype/CA/QC</tsl:ServiceTypeIdentifier>
   <tsl:ServiceDigitalIdentity><tsl:DigitalId><tsl:X509Certificate>
{}
   </tsl:X509Certificate></tsl:DigitalId></tsl:ServiceDigitalIdentity>
  </tsl:ServiceInformation></tsl:TSPService>
  <tsl:TSPService><tsl:ServiceInformation>
   <tsl:ServiceTypeIdentifier>http://uri.etsi.org/TrstSvc/Svctype/TSA/QTST</tsl:ServiceTypeIdentifier>
   <tsl:ServiceDigitalIdentity><tsl:DigitalId><tsl:X509Certificate>{}</tsl:X509Certificate></tsl:DigitalId></tsl:ServiceDigitalIdentity>
  </tsl:ServiceInformation></tsl:TSPService>
 </tsl:TSPServices></tsl:TrustServiceProvider></tsl:TrustServiceProviderList>
 <ds:Signature><ds:KeyInfo><ds:X509Data><ds:X509Certificate>{}</ds:X509Certificate></ds:X509Data></ds:KeyInfo></ds:Signature>
</tsl:TrustServiceStatusList>"#,
            b(&ca),
            b(&tsa),
            b(&signer)
        );
        let certs = extract_tsl_certificates(&xml);
        assert_eq!(certs, vec![ca]);
    }
}
