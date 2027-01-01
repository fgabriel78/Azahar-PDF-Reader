//! Minimal DER TLV reader/writer used where exact raw bytes matter (signature
//! verification over `tbsCertificate` / `tbsResponseData`, OCSP, RFC 3161).

use const_oid::ObjectIdentifier;

/// One DER element borrowed from its input buffer.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Tlv<'a> {
    pub tag: u8,
    /// Content octets.
    pub value: &'a [u8],
    /// Whole element (tag + length + content).
    pub raw: &'a [u8],
}

impl<'a> Tlv<'a> {
    /// Parse the first element of `data`, returning it and the remaining bytes.
    pub fn parse(data: &'a [u8]) -> Option<(Tlv<'a>, &'a [u8])> {
        let tag = *data.first()?;
        if tag & 0x1F == 0x1F {
            return None; // multi-byte tags are never needed here
        }
        let l0 = *data.get(1)? as usize;
        let (len, hdr) = if l0 < 0x80 {
            (l0, 2)
        } else {
            let n = l0 & 0x7F;
            if n == 0 || n > 4 || data.len() < 2 + n {
                return None;
            }
            let mut len = 0usize;
            for &b in &data[2..2 + n] {
                len = (len << 8) | b as usize;
            }
            (len, 2 + n)
        };
        let end = hdr.checked_add(len)?;
        if end > data.len() {
            return None;
        }
        Some((
            Tlv {
                tag,
                value: &data[hdr..end],
                raw: &data[..end],
            },
            &data[end..],
        ))
    }

    /// Parse exactly one element spanning all of `data` (trailing bytes ignored).
    pub fn parse_one(data: &'a [u8]) -> Option<Tlv<'a>> {
        Self::parse(data).map(|(t, _)| t)
    }

    /// Children of a constructed element.
    pub fn children(&self) -> Vec<Tlv<'a>> {
        let mut out = Vec::new();
        let mut rest = self.value;
        while !rest.is_empty() {
            let Some((t, r)) = Tlv::parse(rest) else {
                break;
            };
            out.push(t);
            rest = r;
        }
        out
    }

    pub fn as_oid(&self) -> Option<ObjectIdentifier> {
        if self.tag != 0x06 {
            return None;
        }
        ObjectIdentifier::from_bytes(self.value).ok()
    }
}

pub(crate) fn der_len(len: usize, out: &mut Vec<u8>) {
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
        out.extend_from_slice(&(len as u32).to_be_bytes()[1..]);
    } else {
        out.push(0x84);
        out.extend_from_slice(&(len as u32).to_be_bytes());
    }
}

pub(crate) fn wrap(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 6);
    out.push(tag);
    der_len(body.len(), &mut out);
    out.extend_from_slice(body);
    out
}

pub(crate) fn seq(items: &[Vec<u8>]) -> Vec<u8> {
    wrap(0x30, &items.concat())
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn set(items: &[Vec<u8>]) -> Vec<u8> {
    wrap(0x31, &items.concat())
}

pub(crate) fn oid(o: ObjectIdentifier) -> Vec<u8> {
    wrap(0x06, o.as_bytes())
}

pub(crate) fn octets(b: &[u8]) -> Vec<u8> {
    wrap(0x04, b)
}

pub(crate) fn null() -> Vec<u8> {
    vec![0x05, 0x00]
}

/// DER INTEGER from unsigned big-endian magnitude bytes.
pub(crate) fn uint(bytes: &[u8]) -> Vec<u8> {
    let mut b: &[u8] = bytes;
    while b.len() > 1 && b[0] == 0 {
        b = &b[1..];
    }
    let mut body = Vec::with_capacity(b.len() + 1);
    if b.first().is_some_and(|&x| x & 0x80 != 0) {
        body.push(0);
    }
    body.extend_from_slice(if b.is_empty() { &[0] } else { b });
    wrap(0x02, &body)
}

/// `AlgorithmIdentifier` with NULL parameters (hash / RSA algorithms).
pub(crate) fn alg_null(o: ObjectIdentifier) -> Vec<u8> {
    seq(&[oid(o), null()])
}

/// Convert a raw `r || s` ECDSA signature (PKCS#11 / CNG output) into DER `Ecdsa-Sig-Value`.
pub(crate) fn ecdsa_raw_to_der(raw: &[u8]) -> Option<Vec<u8>> {
    if raw.is_empty() || raw.len() % 2 != 0 {
        return None;
    }
    let (r, s) = raw.split_at(raw.len() / 2);
    Some(seq(&[uint(r), uint(s)]))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02X}"));
    }
    s
}

/// Parse a DER `GeneralizedTime` / `UTCTime` element into Unix seconds.
pub(crate) fn parse_time(t: &Tlv<'_>) -> Option<i64> {
    let s = std::str::from_utf8(t.value).ok()?;
    let s = s.trim_end_matches('Z');
    let (year, rest) = match t.tag {
        0x17 => {
            let yy: i32 = s.get(0..2)?.parse().ok()?;
            (if yy >= 50 { 1900 + yy } else { 2000 + yy }, s.get(2..)?)
        }
        0x18 => (s.get(0..4)?.parse().ok()?, s.get(4..)?),
        _ => return None,
    };
    let num = |r: &str, i: usize| -> Option<u32> { r.get(i..i + 2)?.parse().ok() };
    let month = num(rest, 0)?;
    let day = num(rest, 2)?;
    let hour = num(rest, 4).unwrap_or(0);
    let min = num(rest, 6).unwrap_or(0);
    let sec = num(rest, 8).unwrap_or(0);
    let date = chrono::NaiveDate::from_ymd_opt(year, month, day)?;
    let dt = date.and_hms_opt(hour, min, sec.min(59))?;
    Some(dt.and_utc().timestamp())
}

pub(crate) fn format_unix(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|d| d.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        .unwrap_or_else(|| ts.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tlv_round_trip_and_ecdsa_conversion() {
        let s = seq(&[uint(&[0x00, 0x80]), octets(b"abc")]);
        let t = Tlv::parse_one(&s).unwrap();
        let kids = t.children();
        assert_eq!(kids.len(), 2);
        assert_eq!(kids[0].value, &[0x00, 0x80]);
        assert_eq!(kids[1].value, b"abc");
        let der = ecdsa_raw_to_der(&[0x80, 0x01, 0x00, 0x02]).unwrap();
        assert_eq!(der, vec![0x30, 0x08, 0x02, 0x03, 0x00, 0x80, 0x01, 0x02, 0x01, 0x02]);
    }
}
