use crate::limits::{Limits, PdfError, Result};
use crate::object::{Dict, ObjRef, PdfObject, PdfStream};

/// 256-byte PDF character class LUT: 1 = whitespace, 2 = delimiter, 0 = regular.
const CHAR_CLASS: [u8; 256] = {
    let mut t = [0u8; 256];
    t[0] = 1;
    t[9] = 1;
    t[10] = 1;
    t[12] = 1;
    t[13] = 1;
    t[32] = 1;
    t[b'(' as usize] = 2;
    t[b')' as usize] = 2;
    t[b'<' as usize] = 2;
    t[b'>' as usize] = 2;
    t[b'[' as usize] = 2;
    t[b']' as usize] = 2;
    t[b'{' as usize] = 2;
    t[b'}' as usize] = 2;
    t[b'/' as usize] = 2;
    t[b'%' as usize] = 2;
    t
};

#[inline(always)]
pub fn is_whitespace(b: u8) -> bool {
    CHAR_CLASS[b as usize] == 1
}

/// Index of the first non-whitespace byte in `data[pos..end]` (or `end`). Long runs of
/// whitespace (megabytes of padding in hostile streams) are skipped 32 bytes at a time with a
/// branchless test the compiler can vectorise.
#[inline]
pub fn skip_whitespace(data: &[u8], mut pos: usize, end: usize) -> usize {
    #[inline(always)]
    fn ws(c: u8) -> bool {
        // NUL, TAB, LF, FF, CR (bits 0, 9, 10, 12, 13) or space.
        (c == b' ') | ((c <= 13) & ((0x3601u16 >> (c & 15)) & 1 != 0))
    }
    let end = end.min(data.len());
    while pos < end && is_whitespace(data[pos]) {
        pos += 1;
        if pos < end && ws(data[pos]) {
            while pos + 32 <= end && data[pos..pos + 32].iter().fold(true, |a, &c| a & ws(c)) {
                pos += 32;
            }
        }
    }
    pos
}

#[inline(always)]
pub fn is_delimiter(b: u8) -> bool {
    CHAR_CLASS[b as usize] == 2
}

#[inline(always)]
pub fn is_ws_or_delim(b: u8) -> bool {
    CHAR_CLASS[b as usize] != 0
}

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    Bool(bool),
    Int(i64),
    Real(f64),
    Name(String),
    Str(Vec<u8>),
    Null,
    ArrayStart,
    ArrayEnd,
    DictStart,
    DictEnd,
    Keyword(String),
}

#[derive(Debug, Clone)]
pub enum ContentToken<'a> {
    Int(i64),
    Real(f64),
    Keyword(&'a [u8]),
    SimpleName(&'a str),
    Token(Token),
}

pub struct Lexer<'a> {
    data: &'a [u8],
    pub pos: usize,
    limits: &'a Limits,
}

impl<'a> Lexer<'a> {
    pub fn new(data: &'a [u8], pos: usize, limits: &'a Limits) -> Self {
        Self {
            data,
            pos: pos.min(data.len()),
            limits,
        }
    }

    pub fn remaining(&self) -> &'a [u8] {
        &self.data[self.pos..]
    }

    pub fn is_eof(&self) -> bool {
        self.pos >= self.data.len()
    }

    pub fn skip_ws_and_comments(&mut self) {
        let len = self.data.len();
        while self.pos < len {
            let b = self.data[self.pos];
            if is_whitespace(b) {
                self.pos += 1;
            } else if b == b'%' {
                self.pos += 1;
                while self.pos < len && !matches!(self.data[self.pos], b'\n' | b'\r') {
                    self.pos += 1;
                }
            } else {
                break;
            }
        }
    }

    pub fn peek_byte(&mut self) -> Option<u8> {
        self.skip_ws_and_comments();
        self.data.get(self.pos).copied()
    }

    /// Zero-allocation fast token reader for PDF content streams.
    /// Avoids heap-allocating `String` for operators and simple `/Names`, and avoids
    /// indirect-reference lookahead (illegal in content streams per ISO 32000 §7.8.2).
    #[inline]
    pub fn read_content_token(&mut self) -> Result<Option<ContentToken<'a>>> {
        self.skip_ws_and_comments();
        let len = self.data.len();
        if self.pos >= len {
            return Ok(None);
        }
        let b = self.data[self.pos];
        match b {
            b'/' => {
                let start = self.pos + 1;
                let mut p = start;
                let mut has_hash = false;
                while p < len {
                    let c = self.data[p];
                    if is_ws_or_delim(c) {
                        break;
                    }
                    if c == b'#' {
                        has_hash = true;
                        break;
                    }
                    p += 1;
                }
                if !has_hash && p - start <= self.limits.max_name_len {
                    if let Ok(s) = std::str::from_utf8(&self.data[start..p]) {
                        self.pos = p;
                        return Ok(Some(ContentToken::SimpleName(s)));
                    }
                }
                self.read_name().map(|n| Some(ContentToken::Token(Token::Name(n))))
            }
            b'(' | b'<' | b'>' | b'[' | b']' | b')' | b'{' | b'}' => {
                self.read_token().map(|opt| opt.map(ContentToken::Token))
            }
            _ => {
                let start = self.pos;
                let mut p = start + 1;
                while p < len && !is_ws_or_delim(self.data[p]) {
                    p += 1;
                }
                self.pos = p;
                let raw = &self.data[start..p];
                if matches!(b, b'0'..=b'9' | b'-' | b'+' | b'.') {
                    if let Some(tok) = parse_number_fast(raw) {
                        return Ok(Some(tok));
                    }
                }
                match raw {
                    b"true" => Ok(Some(ContentToken::Token(Token::Bool(true)))),
                    b"false" => Ok(Some(ContentToken::Token(Token::Bool(false)))),
                    b"null" => Ok(Some(ContentToken::Token(Token::Null))),
                    _ => Ok(Some(ContentToken::Keyword(raw))),
                }
            }
        }
    }

    pub fn read_token(&mut self) -> Result<Option<Token>> {
        self.skip_ws_and_comments();
        if self.pos >= self.data.len() {
            return Ok(None);
        }
        let b = self.data[self.pos];
        match b {
            b'/' => self.read_name().map(|n| Some(Token::Name(n))),
            b'(' => self.read_literal_string().map(|s| Some(Token::Str(s))),
            b'<' => {
                if self.data.get(self.pos + 1) == Some(&b'<') {
                    self.pos += 2;
                    Ok(Some(Token::DictStart))
                } else {
                    self.read_hex_string().map(|s| Some(Token::Str(s)))
                }
            }
            b'>' => {
                if self.data.get(self.pos + 1) == Some(&b'>') {
                    self.pos += 2;
                    Ok(Some(Token::DictEnd))
                } else {
                    self.pos += 1;
                    Ok(Some(Token::Keyword(">".to_string())))
                }
            }
            b'[' => {
                self.pos += 1;
                Ok(Some(Token::ArrayStart))
            }
            b']' => {
                self.pos += 1;
                Ok(Some(Token::ArrayEnd))
            }
            b')' | b'{' | b'}' => {
                self.pos += 1;
                Ok(Some(Token::Keyword((b as char).to_string())))
            }
            _ => {
                let start = self.pos;
                while self.pos < self.data.len() {
                    let c = self.data[self.pos];
                    if is_whitespace(c) || is_delimiter(c) {
                        break;
                    }
                    self.pos += 1;
                }
                if self.pos == start {
                    return Ok(None);
                }
                let raw = &self.data[start..self.pos];
                if let Some(tok) = parse_number(raw) {
                    return Ok(Some(tok));
                }
                match raw {
                    b"true" => Ok(Some(Token::Bool(true))),
                    b"false" => Ok(Some(Token::Bool(false))),
                    b"null" => Ok(Some(Token::Null)),
                    _ => Ok(Some(Token::Keyword(
                        String::from_utf8_lossy(raw).into_owned(),
                    ))),
                }
            }
        }
    }

    fn read_name(&mut self) -> Result<String> {
        self.pos += 1; // skip '/'
        let mut out = Vec::new();
        while self.pos < self.data.len() {
            let b = self.data[self.pos];
            if is_whitespace(b) || is_delimiter(b) {
                break;
            }
            if out.len() >= self.limits.max_name_len {
                return Err(PdfError::LimitExceeded("PDF name length"));
            }
            if b == b'#' && self.pos + 2 < self.data.len() {
                let h1 = hex_val(self.data[self.pos + 1]);
                let h2 = hex_val(self.data[self.pos + 2]);
                if let (Some(a), Some(c)) = (h1, h2) {
                    out.push((a << 4) | c);
                    self.pos += 3;
                    continue;
                }
            }
            out.push(b);
            self.pos += 1;
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    fn read_literal_string(&mut self) -> Result<Vec<u8>> {
        self.pos += 1; // skip '('
        let mut out = Vec::new();
        let mut depth: usize = 1;
        while self.pos < self.data.len() && depth > 0 {
            let b = self.data[self.pos];
            self.pos += 1;
            match b {
                b'(' => {
                    depth = depth.saturating_add(1);
                    if depth > self.limits.max_recursion_depth * 4 {
                        return Err(PdfError::LimitExceeded("string parenthesis depth"));
                    }
                    out.push(b'(');
                }
                b')' => {
                    depth -= 1;
                    if depth > 0 {
                        out.push(b')');
                    }
                }
                b'\\' => {
                    if self.pos >= self.data.len() {
                        break;
                    }
                    let esc = self.data[self.pos];
                    self.pos += 1;
                    match esc {
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'b' => out.push(0x08),
                        b'f' => out.push(0x0C),
                        b'(' => out.push(b'('),
                        b')' => out.push(b')'),
                        b'\\' => out.push(b'\\'),
                        b'\r' => {
                            if self.data.get(self.pos) == Some(&b'\n') {
                                self.pos += 1;
                            }
                        }
                        b'\n' => {}
                        b'0'..=b'7' => {
                            let mut val = (esc - b'0') as u32;
                            for _ in 0..2 {
                                if let Some(&d) = self.data.get(self.pos) {
                                    if (b'0'..=b'7').contains(&d) {
                                        val = val * 8 + (d - b'0') as u32;
                                        self.pos += 1;
                                    } else {
                                        break;
                                    }
                                }
                            }
                            out.push((val & 0xFF) as u8);
                        }
                        other => out.push(other),
                    }
                }
                b'\r' => {
                    if self.data.get(self.pos) == Some(&b'\n') {
                        self.pos += 1;
                    }
                    out.push(b'\n');
                }
                other => out.push(other),
            }
            if out.len() > self.limits.max_string_len {
                return Err(PdfError::LimitExceeded("literal string length"));
            }
        }
        Ok(out)
    }

    fn read_hex_string(&mut self) -> Result<Vec<u8>> {
        self.pos += 1; // skip '<'
        let mut out = Vec::new();
        let mut high: Option<u8> = None;
        while self.pos < self.data.len() {
            let b = self.data[self.pos];
            self.pos += 1;
            if b == b'>' {
                break;
            }
            if is_whitespace(b) {
                continue;
            }
            if let Some(v) = hex_val(b) {
                if let Some(h) = high.take() {
                    out.push((h << 4) | v);
                } else {
                    high = Some(v);
                }
                if out.len() > self.limits.max_string_len {
                    return Err(PdfError::LimitExceeded("hex string length"));
                }
            }
        }
        if let Some(h) = high {
            out.push(h << 4);
        }
        Ok(out)
    }

    /// Parse a PDF object starting at current position (supports indirect refs `N G R`).
    pub fn parse_object(&mut self, depth: usize) -> Result<PdfObject> {
        if depth > self.limits.max_recursion_depth {
            return Err(PdfError::LimitExceeded("object nesting depth"));
        }
        let tok = self
            .read_token()?
            .ok_or_else(|| PdfError::Syntax("unexpected EOF parsing object".to_string()))?;
        self.parse_object_from_token(tok, depth)
    }

    pub fn parse_object_from_token(&mut self, tok: Token, depth: usize) -> Result<PdfObject> {
        if depth > self.limits.max_recursion_depth {
            return Err(PdfError::LimitExceeded("object nesting depth"));
        }
        match tok {
            Token::Null => Ok(PdfObject::Null),
            Token::Bool(b) => Ok(PdfObject::Bool(b)),
            Token::Name(n) => Ok(PdfObject::Name(n)),
            Token::Str(s) => Ok(PdfObject::Str(s)),
            Token::Real(r) => Ok(PdfObject::Real(r)),
            Token::Int(n) => {
                // Check for indirect reference: `n gen R`
                if n >= 0 && n <= u32::MAX as i64 {
                    let saved = self.pos;
                    if let Ok(Some(Token::Int(g))) = self.read_token() {
                        if g >= 0 && g <= u16::MAX as i64 {
                            if let Ok(Some(Token::Keyword(k))) = self.read_token() {
                                if k == "R" {
                                    return Ok(PdfObject::Ref(ObjRef::new(n as u32, g as u16)));
                                }
                            }
                        }
                    }
                    self.pos = saved;
                }
                Ok(PdfObject::Int(n))
            }
            Token::ArrayStart => {
                let mut arr = Vec::new();
                loop {
                    let next = self.read_token()?.ok_or_else(|| {
                        PdfError::Syntax("unterminated array".to_string())
                    })?;
                    if matches!(next, Token::ArrayEnd) {
                        break;
                    }
                    // Tolerate stray operators / standalone signs embedded inside malformed arrays
                    // (e.g. `[(text) 0.0 Tc -250.0 (more)] TJ` in `operator-in-TJ-array`).
                    if matches!(next, Token::Keyword(_)) {
                        continue;
                    }
                    arr.push(self.parse_object_from_token(next, depth + 1)?);
                }
                Ok(PdfObject::Array(arr))
            }
            Token::DictStart => {
                let mut dict = Dict::new();
                loop {
                    let next = self.read_token()?.ok_or_else(|| {
                        PdfError::Syntax("unterminated dictionary".to_string())
                    })?;
                    if matches!(next, Token::DictEnd) {
                        break;
                    }
                    let key = match next {
                        Token::Name(k) => k,
                        _ => {
                            return Err(PdfError::Syntax(
                                "dictionary key must be a name".to_string(),
                            ));
                        }
                    };
                    let val = self.parse_object(depth + 1)?;
                    dict.insert(key, val);
                }
                Ok(PdfObject::Dict(dict))
            }
            Token::ArrayEnd | Token::DictEnd => Err(PdfError::Syntax(
                "unexpected closing delimiter".to_string(),
            )),
            Token::Keyword(k) => Err(PdfError::Syntax(format!("unexpected keyword: {k}"))),
        }
    }

    /// Parse an indirect object body right after `N G obj`. Handles streams lazily.
    /// When `total_source_len` is `Some(n)`, stream length bounds are checked against `n`
    /// (allowing `self.data` to be a small header window starting at `base_offset` in a file).
    pub fn parse_indirect_object_body_with_len<F>(
        &mut self,
        base_offset: usize,
        total_source_len: usize,
        resolve_len: F,
    ) -> Result<Option<PdfObject>>
    where
        F: FnOnce(ObjRef) -> Option<usize>,
    {
        let obj = self.parse_object(0)?;
        if let PdfObject::Dict(dict) = obj {
            let saved = self.pos;
            if let Ok(Some(Token::Keyword(k))) = self.read_token() {
                if k == "stream" {
                    // Per ISO 32000 7.3.8.1: EOL after `stream` is CRLF or LF (or rarely CR).
                    if self.data.get(self.pos) == Some(&b'\r') {
                        self.pos += 1;
                        if self.data.get(self.pos) == Some(&b'\n') {
                            self.pos += 1;
                        }
                    } else if self.data.get(self.pos) == Some(&b'\n') {
                        self.pos += 1;
                    }
                    let local_data_offset = self.pos;
                    let abs_data_offset = base_offset.saturating_add(local_data_offset);
                    let avail = total_source_len.saturating_sub(abs_data_offset);
                    let declared = match dict.get("Length") {
                        Some(PdfObject::Int(n)) if *n >= 0 => Some((*n as usize).min(avail)),
                        Some(PdfObject::Ref(r)) => resolve_len(*r).map(|n| n.min(avail)),
                        _ => None,
                    };
                    let data_len = if let Some(len) = declared {
                        if base_offset == 0 && self.data.len() == total_source_len {
                            let after = local_data_offset.saturating_add(len);
                            if endstream_follows(self.data, after) {
                                len
                            } else {
                                find_endstream(&self.data[local_data_offset..])
                            }
                        } else {
                            len
                        }
                    } else if base_offset == 0 && self.data.len() == total_source_len {
                        find_endstream(&self.data[local_data_offset..])
                    } else {
                        // Signal caller to scan file for `endstream` (missing /Length on file source).
                        return Ok(Some(PdfObject::Stream(PdfStream {
                            dict,
                            data_offset: abs_data_offset,
                            data_len: usize::MAX,
                            inline_data: None,
                        })));
                    };
                    self.pos = local_data_offset
                        .saturating_add(data_len)
                        .min(self.data.len());
                    return Ok(Some(PdfObject::Stream(PdfStream {
                        dict,
                        data_offset: abs_data_offset,
                        data_len,
                        inline_data: None,
                    })));
                }
            }
            self.pos = saved;
            return Ok(Some(PdfObject::Dict(dict)));
        }
        Ok(Some(obj))
    }

    /// Parse an indirect object body right after `N G obj`. Handles streams lazily.
    pub fn parse_indirect_object_body(
        &mut self,
        declared_length: Option<usize>,
    ) -> Result<PdfObject> {
        let total = self.data.len();
        if let Some(len) = declared_length {
            let obj = self.parse_object(0)?;
            if let PdfObject::Dict(dict) = obj {
                let saved = self.pos;
                if let Ok(Some(Token::Keyword(k))) = self.read_token() {
                    if k == "stream" {
                        if self.data.get(self.pos) == Some(&b'\r') {
                            self.pos += 1;
                            if self.data.get(self.pos) == Some(&b'\n') {
                                self.pos += 1;
                            }
                        } else if self.data.get(self.pos) == Some(&b'\n') {
                            self.pos += 1;
                        }
                        let data_offset = self.pos;
                        let data_len = len.min(total.saturating_sub(data_offset));
                        self.pos = data_offset.saturating_add(data_len).min(total);
                        return Ok(PdfObject::Stream(PdfStream {
                            dict,
                            data_offset,
                            data_len,
                            inline_data: None,
                        }));
                    }
                }
                self.pos = saved;
                return Ok(PdfObject::Dict(dict));
            }
            return Ok(obj);
        }
        Ok(self
            .parse_indirect_object_body_with_len(0, total, |_| None)?
            .unwrap_or(PdfObject::Null))
    }

    /// Skip ahead to `endstream` (used when /Length is missing or invalid).
    pub fn find_endstream_from(data: &[u8], offset: usize) -> usize {
        find_endstream(&data[offset.min(data.len())..])
    }
}

fn endstream_follows(data: &[u8], pos: usize) -> bool {
    let mut p = pos;
    let limit = pos.saturating_add(16).min(data.len());
    while p < limit && matches!(data[p], b' ' | b'\t' | b'\r' | b'\n' | 0) {
        p += 1;
    }
    data.get(p..p + 9) == Some(b"endstream")
}

fn find_endstream(slice: &[u8]) -> usize {
    let needle = b"endstream";
    if slice.len() < needle.len() {
        return slice.len();
    }
    let mut i = 0;
    while i + needle.len() <= slice.len() {
        if &slice[i..i + needle.len()] == needle {
            let mut end = i;
            if end > 0 && slice[end - 1] == b'\n' {
                end -= 1;
            }
            if end > 0 && slice[end - 1] == b'\r' {
                end -= 1;
            }
            return end;
        }
        i += 1;
    }
    slice.len()
}

pub fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub const POW10: [f64; 16] = [
    1.0,
    10.0,
    100.0,
    1_000.0,
    10_000.0,
    100_000.0,
    1_000_000.0,
    10_000_000.0,
    100_000_000.0,
    1_000_000_000.0,
    10_000_000_000.0,
    100_000_000_000.0,
    1_000_000_000_000.0,
    10_000_000_000_000.0,
    100_000_000_000_000.0,
    1_000_000_000_000_000.0,
];

/// Value of a PDF numeric token, parsed as by the content stream lexer.
pub(crate) fn parse_pdf_number(raw: &[u8]) -> Option<f64> {
    match parse_number_fast(raw)? {
        ContentToken::Int(v) => Some(v as f64),
        ContentToken::Real(v) => Some(v),
        _ => None,
    }
}

/// Fast exact parser for PDF integers and fixed-point decimals (<= 15 significant digits
/// divide an exact `u64` mantissa by an exact `f64` power of 10 -> 0.5 ULP IEEE-754 exact).
#[inline]
fn parse_number_fast<'a>(raw: &'a [u8]) -> Option<ContentToken<'a>> {
    if raw.is_empty() {
        return None;
    }
    let mut i = 0;
    let neg = if raw[0] == b'-' {
        i = 1;
        true
    } else if raw[0] == b'+' {
        i = 1;
        false
    } else {
        false
    };
    if i >= raw.len() {
        return None;
    }
    let mut mantissa: u64 = 0;
    let mut sig_digits: usize = 0;
    let mut frac_digits: usize = 0;
    let mut has_dot = false;
    let mut has_digit = false;
    let mut overflow = false;

    while i < raw.len() {
        let b = raw[i];
        if b.is_ascii_digit() {
            has_digit = true;
            let d = (b - b'0') as u64;
            if sig_digits > 0 || d != 0 {
                sig_digits += 1;
                if sig_digits <= 15 {
                    mantissa = mantissa * 10 + d;
                } else {
                    overflow = true;
                }
            }
            if has_dot {
                frac_digits += 1;
            }
        } else if b == b'.' && !has_dot {
            has_dot = true;
        } else {
            return None;
        }
        i += 1;
    }
    if !has_digit {
        return None;
    }
    if !has_dot && !overflow {
        let v = mantissa as i64;
        return Some(ContentToken::Int(if neg { -v } else { v }));
    }
    if !overflow && frac_digits < POW10.len() {
        let f = if frac_digits == 0 {
            mantissa as f64
        } else {
            (mantissa as f64) / POW10[frac_digits]
        };
        return Some(ContentToken::Real(if neg { -f } else { f }));
    }
    match parse_number(raw)? {
        Token::Int(v) => Some(ContentToken::Int(v)),
        Token::Real(v) => Some(ContentToken::Real(v)),
        _ => None,
    }
}

fn parse_number(raw: &[u8]) -> Option<Token> {
    if raw.is_empty() {
        return None;
    }
    let mut has_dot = false;
    let mut has_digit = false;
    let mut i = 0;
    if raw[0] == b'+' || raw[0] == b'-' {
        i = 1;
    }
    if i >= raw.len() {
        return None;
    }
    while i < raw.len() {
        match raw[i] {
            b'0'..=b'9' => has_digit = true,
            b'.' if !has_dot => has_dot = true,
            _ => return None,
        }
        i += 1;
    }
    if !has_digit {
        return None;
    }
    let s = std::str::from_utf8(raw).ok()?;
    if !has_dot {
        if let Ok(v) = s.parse::<i64>() {
            return Some(Token::Int(v));
        }
    }
    if let Ok(v) = s.parse::<f64>() {
        if v.is_finite() {
            return Some(Token::Real(v));
        }
        // Very large/small number literal: clamp rather than panic or NaN.
        if v.is_sign_negative() {
            return Some(Token::Real(f64::MIN / 2.0));
        }
        return Some(Token::Real(f64::MAX / 2.0));
    }
    None
}

#[cfg(test)]
mod skip_whitespace_tests {
    use super::skip_whitespace;

    #[test]
    fn skips_long_mixed_runs_and_respects_bounds() {
        let mut data = b" \t\r\n\x0c\0".repeat(20);
        data.extend_from_slice(b"q");
        let q = data.len() - 1;
        assert_eq!(skip_whitespace(&data, 0, data.len()), q);
        assert_eq!(skip_whitespace(&data, 0, 50), 50);
        assert_eq!(skip_whitespace(&data, q, data.len()), q);
        // A non-whitespace byte inside a 32-byte chunk stops the skip exactly there.
        let mut d2 = vec![b' '; 100];
        d2[70] = b'/';
        assert_eq!(skip_whitespace(&d2, 0, d2.len()), 70);
        // Bytes the chunk test must not mistake for whitespace (11 = VT, 29 = 13 + 16).
        let mut d3 = vec![b' '; 64];
        d3[40] = 11;
        assert_eq!(skip_whitespace(&d3, 0, d3.len()), 40);
        d3[40] = 29;
        assert_eq!(skip_whitespace(&d3, 0, d3.len()), 40);
    }
}
