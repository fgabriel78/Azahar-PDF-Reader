use std::collections::BTreeMap;

/// Indirect object reference (`num gen R`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObjRef {
    pub num: u32,
    pub gen: u16,
}

impl ObjRef {
    pub fn new(num: u32, gen: u16) -> Self {
        Self { num, gen }
    }
}

pub type Dict = BTreeMap<String, PdfObject>;

/// Lazy stream payload reference into the backing PDF byte buffer.
#[derive(Debug, Clone)]
pub struct PdfStream {
    pub dict: Dict,
    pub data_offset: usize,
    pub data_len: usize,
    /// When decoded from an ObjStm or constructed in memory, inline data may be used.
    pub inline_data: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub enum PdfObject {
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    Name(String),
    Str(Vec<u8>),
    Array(Vec<PdfObject>),
    Dict(Dict),
    Stream(PdfStream),
    Ref(ObjRef),
}

impl PdfObject {
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            PdfObject::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            PdfObject::Int(i) => Some(*i),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            PdfObject::Int(i) => Some(*i as f64),
            PdfObject::Real(r) if r.is_finite() => Some(*r),
            _ => None,
        }
    }

    pub fn as_name(&self) -> Option<&str> {
        match self {
            PdfObject::Name(n) => Some(n.as_str()),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            PdfObject::Str(b) => Some(b.as_slice()),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[PdfObject]> {
        match self {
            PdfObject::Array(a) => Some(a.as_slice()),
            _ => None,
        }
    }

    pub fn as_dict(&self) -> Option<&Dict> {
        match self {
            PdfObject::Dict(d) => Some(d),
            PdfObject::Stream(s) => Some(&s.dict),
            _ => None,
        }
    }

    pub fn as_stream(&self) -> Option<&PdfStream> {
        match self {
            PdfObject::Stream(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_ref(&self) -> Option<ObjRef> {
        match self {
            PdfObject::Ref(r) => Some(*r),
            _ => None,
        }
    }

    pub fn dict_get(&self, key: &str) -> Option<&PdfObject> {
        self.as_dict().and_then(|d| d.get(key))
    }

    pub fn is_null(&self) -> bool {
        matches!(self, PdfObject::Null)
    }

    /// Convert a PDF text string (UTF-16BE with BOM, UTF-8 with BOM, or PDFDocEncoding) to String.
    pub fn as_text_string(&self) -> Option<String> {
        let bytes = self.as_bytes()?;
        Some(decode_pdf_text_string(bytes))
    }
}

/// Decode a PDF text string to Rust UTF-8 `String`.
pub fn decode_pdf_text_string(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let mut units = Vec::with_capacity((bytes.len() - 2) / 2);
        let rest = &bytes[2..];
        let mut i = 0;
        while i + 1 < rest.len() {
            units.push(u16::from_be_bytes([rest[i], rest[i + 1]]));
            i += 2;
        }
        return String::from_utf16_lossy(&units);
    }
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(&bytes[3..]).into_owned();
    }
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_owned();
    }
    // PDFDocEncoding fallback (matches Latin-1 for printable ASCII + most 0xA0..=0xFF)
    bytes.iter().map(|&b| b as char).collect()
}

/// Extract a 4-element PDF rectangle `[x0, y0, x1, y1]` normalized so x0 <= x1, y0 <= y1.
pub fn parse_rect(obj: &PdfObject) -> Option<[f64; 4]> {
    let arr = obj.as_array()?;
    if arr.len() < 4 {
        return None;
    }
    let a = arr[0].as_f64()?;
    let b = arr[1].as_f64()?;
    let c = arr[2].as_f64()?;
    let d = arr[3].as_f64()?;
    if !(a.is_finite() && b.is_finite() && c.is_finite() && d.is_finite()) {
        return None;
    }
    Some([a.min(c), b.min(d), a.max(c), b.max(d)])
}

/// Extract a 6-element PDF transformation matrix `[a, b, c, d, e, f]`.
pub fn parse_matrix(obj: &PdfObject) -> Option<[f64; 6]> {
    let arr = obj.as_array()?;
    if arr.len() < 6 {
        return None;
    }
    let mut m = [0.0f64; 6];
    for i in 0..6 {
        let v = arr[i].as_f64()?;
        if !v.is_finite() {
            return None;
        }
        m[i] = v;
    }
    Some(m)
}

/// Multiply two 2D affine matrices: `a` applied after `b` (`a * b` in row-vector PDF order: `b * a`).
/// In PDF row-vector convention `[x y 1] * M`, applying `m1` then `m2` gives `mat_mul(m1, m2)`.
pub fn mat_mul(m1: [f64; 6], m2: [f64; 6]) -> [f64; 6] {
    [
        m1[0] * m2[0] + m1[1] * m2[2],
        m1[0] * m2[1] + m1[1] * m2[3],
        m1[2] * m2[0] + m1[3] * m2[2],
        m1[2] * m2[1] + m1[3] * m2[3],
        m1[4] * m2[0] + m1[5] * m2[2] + m2[4],
        m1[4] * m2[1] + m1[5] * m2[3] + m2[5],
    ]
}

pub fn mat_transform_point(m: [f64; 6], x: f64, y: f64) -> (f64, f64) {
    (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5])
}

pub fn mat_invert(m: [f64; 6]) -> Option<[f64; 6]> {
    let det = m[0] * m[3] - m[1] * m[2];
    if !det.is_finite() || det.abs() < 1e-30 {
        return None;
    }
    let inv = 1.0 / det;
    Some([
        m[3] * inv,
        -m[1] * inv,
        -m[2] * inv,
        m[0] * inv,
        (m[2] * m[5] - m[3] * m[4]) * inv,
        (m[1] * m[4] - m[0] * m[5]) * inv,
    ])
}

pub const IDENTITY_MAT: [f64; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
