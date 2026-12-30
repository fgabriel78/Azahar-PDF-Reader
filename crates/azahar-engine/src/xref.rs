use std::collections::{HashMap, HashSet};

use crate::filter::decode_stream_bytes;
use crate::lexer::{Lexer, Token};
use crate::limits::{Limits, PdfError, Result};
use crate::object::{Dict, ObjRef, PdfObject};

#[derive(Debug, Clone, Copy)]
pub enum XrefEntry {
    Free,
    InUse { offset: u64, gen: u16 },
    Compressed { obj_stm: u32, index: usize },
}

/// Dense-first xref entry map: stores object numbers `< 4_000_000` in a contiguous `Vec`
/// (zero SipHash overhead and O(1) indexing for multi-million-object PDFs like `infinito`)
/// with a sparse `HashMap` fallback for huge/non-contiguous object numbers.
#[derive(Debug, Clone, Default)]
pub struct XrefEntries {
    dense: Vec<Option<XrefEntry>>,
    sparse: HashMap<u32, XrefEntry>,
    count: usize,
}

const DENSE_XREF_CAP: usize = 4_000_000;

impl XrefEntries {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reserve_dense(&mut self, max_num_excl: usize) {
        let target = max_num_excl.min(DENSE_XREF_CAP);
        if self.dense.len() < target {
            self.dense.resize(target, None);
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.count
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    #[inline]
    pub fn get(&self, num: &u32) -> Option<&XrefEntry> {
        let idx = *num as usize;
        if idx < self.dense.len() {
            self.dense[idx].as_ref()
        } else {
            self.sparse.get(num)
        }
    }

    #[inline]
    pub fn insert(&mut self, num: u32, entry: XrefEntry) {
        let idx = num as usize;
        if idx < DENSE_XREF_CAP {
            if idx >= self.dense.len() {
                self.dense.resize(idx + 1, None);
            }
            if self.dense[idx].is_none() {
                self.count += 1;
            }
            self.dense[idx] = Some(entry);
        } else {
            if self.sparse.insert(num, entry).is_none() {
                self.count += 1;
            }
        }
    }

    #[inline]
    pub fn insert_if_absent(&mut self, num: u32, entry: XrefEntry) {
        let idx = num as usize;
        if idx < DENSE_XREF_CAP {
            if idx >= self.dense.len() {
                self.dense.resize(idx + 1, None);
            }
            if self.dense[idx].is_none() {
                self.dense[idx] = Some(entry);
                self.count += 1;
            }
        } else if !self.sparse.contains_key(&num) {
            self.sparse.insert(num, entry);
            self.count += 1;
        }
    }

    pub fn max_key(&self) -> u32 {
        let dense_max = self
            .dense
            .iter()
            .rposition(|e| e.is_some())
            .map(|i| i as u32)
            .unwrap_or(0);
        let sparse_max = self.sparse.keys().copied().max().unwrap_or(0);
        dense_max.max(sparse_max)
    }

    pub fn extend_from(&mut self, other: XrefEntries) {
        for (i, slot) in other.dense.into_iter().enumerate() {
            if let Some(e) = slot {
                self.insert(i as u32, e);
            }
        }
        for (k, v) in other.sparse {
            self.insert(k, v);
        }
    }
}

#[derive(Debug, Clone)]
pub struct XrefTable {
    pub entries: XrefEntries,
    pub trailer: Dict,
    pub last_startxref: u64,
    pub used_xref_stream: bool,
}

/// Find the last `startxref` offset in the trailing bytes of a PDF file.
pub fn find_startxref(data: &[u8]) -> Option<u64> {
    let search_start = data.len().saturating_sub(4096);
    let tail = &data[search_start..];
    let needle = b"startxref";
    let mut pos = tail.len().checked_sub(needle.len())?;
    loop {
        if &tail[pos..pos + needle.len()] == needle {
            let after = &tail[pos + needle.len()..];
            let mut i = 0;
            while i < after.len() && crate::lexer::is_whitespace(after[i]) {
                i += 1;
            }
            let num_start = i;
            while i < after.len() && after[i].is_ascii_digit() {
                i += 1;
            }
            if i > num_start {
                if let Ok(s) = std::str::from_utf8(&after[num_start..i]) {
                    if let Ok(off) = s.parse::<u64>() {
                        return Some(off);
                    }
                }
            }
        }
        if pos == 0 {
            break;
        }
        pos -= 1;
    }
    None
}

/// Read up to `buf.len()` bytes from `file` at `offset` using 100% safe OS APIs.
pub(crate) fn file_read_at(file: &std::fs::File, offset: u64, mut buf: &mut [u8]) -> usize {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileExt;
        let mut total = 0usize;
        let mut off = offset;
        while !buf.is_empty() {
            match file.seek_read(buf, off) {
                Ok(0) => break,
                Ok(n) => {
                    total += n;
                    off += n as u64;
                    buf = &mut buf[n..];
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        total
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        let mut total = 0usize;
        let mut off = offset;
        while !buf.is_empty() {
            match file.read_at(buf, off) {
                Ok(0) => break,
                Ok(n) => {
                    total += n;
                    off += n as u64;
                    buf = &mut buf[n..];
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        total
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (file, offset, buf);
        0
    }
}

/// Parse xref directly from a `std::fs::File` without reading the entire PDF into RAM.
/// Returns `Err` if `startxref` is missing or broken so the caller can fall back to full-file scan.
pub fn load_xref_file(
    file: &std::fs::File,
    file_len: usize,
    limits: &Limits,
) -> Result<XrefTable> {
    let tail_start = file_len.saturating_sub(4096);
    let mut tail = vec![0u8; file_len - tail_start];
    let n = file_read_at(file, tail_start as u64, &mut tail);
    tail.truncate(n);
    let Some(start) = find_startxref(&tail) else {
        return Err(PdfError::MissingXref);
    };

    let mut entries = XrefEntries::new();
    let mut trailer: Option<Dict> = None;
    let mut visited: HashSet<u64> = HashSet::new();
    let mut current_off = Some(start);
    let mut used_xref_stream = false;
    let mut is_first = true;

    while let Some(off) = current_off {
        if visited.len() >= limits.max_xref_chain {
            return Err(PdfError::LimitExceeded("xref /Prev chain length"));
        }
        if !visited.insert(off) {
            break;
        }
        let off_usize = off as usize;
        if off_usize >= file_len {
            if is_first {
                return Err(PdfError::MissingXref);
            }
            break;
        }

        // Peek first 8 KiB at `off` to identify classic `xref` vs xref stream.
        let avail = file_len - off_usize;
        let mut peek = vec![0u8; avail.min(8192)];
        let pn = file_read_at(file, off, &mut peek);
        peek.truncate(pn);
        let mut peek_lex = Lexer::new(&peek, 0, limits);
        peek_lex.skip_ws_and_comments();

        let next_prev = if peek_lex.remaining().starts_with(b"xref") {
            // Read classic xref section: start with min(avail, 1 MiB), grow if trailer not reached.
            let mut win_len = avail.min(1024 * 1024);
            let section_res = loop {
                let mut slice = vec![0u8; win_len];
                let rn = file_read_at(file, off, &mut slice);
                slice.truncate(rn);
                let mut lex = Lexer::new(&slice, 0, limits);
                lex.skip_ws_and_comments();
                let mut tmp_entries = XrefEntries::new();
                match parse_classic_xref(&mut lex, &mut tmp_entries, limits) {
                    Ok(section_trailer) => {
                        // Merge entries (newer sections take precedence, so insert_if_absent).
                        for (i, slot) in tmp_entries.dense.into_iter().enumerate() {
                            if let Some(e) = slot {
                                entries.insert_if_absent(i as u32, e);
                            }
                        }
                        for (k, v) in tmp_entries.sparse {
                            entries.insert_if_absent(k, v);
                        }
                        break Ok(section_trailer);
                    }
                    Err(e) => {
                        if win_len >= avail || win_len >= 64 * 1024 * 1024 {
                            break Err(e);
                        }
                        win_len = (win_len * 4).min(avail).min(64 * 1024 * 1024);
                    }
                }
            };
            match section_res {
                Ok(section_trailer) => {
                    if let Some(stm_off) = section_trailer.get("XRefStm").and_then(|o| o.as_int()) {
                        if stm_off >= 0 && (stm_off as usize) < file_len {
                            let _ = parse_xref_stream_file(
                                file,
                                file_len,
                                stm_off as usize,
                                &mut entries,
                                limits,
                            );
                        }
                    }
                    let prev = section_trailer
                        .get("Prev")
                        .and_then(|o| o.as_int())
                        .and_then(|v| if v >= 0 { Some(v as u64) } else { None });
                    if trailer.is_none() {
                        trailer = Some(section_trailer);
                    }
                    prev
                }
                Err(e) => {
                    if is_first {
                        return Err(e);
                    }
                    None
                }
            }
        } else {
            match parse_xref_stream_file(file, file_len, off_usize, &mut entries, limits) {
                Ok(stm_dict) => {
                    if is_first {
                        used_xref_stream = true;
                    }
                    let prev = stm_dict
                        .get("Prev")
                        .and_then(|o| o.as_int())
                        .and_then(|v| if v >= 0 { Some(v as u64) } else { None });
                    if trailer.is_none() {
                        trailer = Some(stm_dict);
                    }
                    prev
                }
                Err(e) => {
                    if is_first {
                        return Err(e);
                    }
                    None
                }
            }
        };
        is_first = false;
        current_off = next_prev;
    }

    let Some(final_trailer) = trailer else {
        return Err(PdfError::MissingXref);
    };

    Ok(XrefTable {
        entries,
        trailer: final_trailer,
        last_startxref: start,
        used_xref_stream,
    })
}

fn parse_xref_stream_file(
    file: &std::fs::File,
    file_len: usize,
    offset: usize,
    entries: &mut XrefEntries,
    limits: &Limits,
) -> Result<Dict> {
    let avail = file_len.saturating_sub(offset);
    let mut header = vec![0u8; avail.min(8192)];
    let hn = file_read_at(file, offset as u64, &mut header);
    header.truncate(hn);
    let mut lex = Lexer::new(&header, 0, limits);
    let _obj_num = lex.read_token()?;
    let _gen_num = lex.read_token()?;
    let kw = lex.read_token()?;
    if !matches!(kw, Some(Token::Keyword(ref s)) if s == "obj") {
        return Err(PdfError::InvalidXref("expected 'obj' at xref stream".to_string()));
    }
    let dict = match lex.parse_object(0)? {
        PdfObject::Dict(d) => d,
        _ => return Err(PdfError::InvalidXref("xref stream missing dict".to_string())),
    };
    let declared_len = dict
        .get("Length")
        .and_then(|o| o.as_int())
        .and_then(|v| if v >= 0 { Some(v as usize) } else { None });
    let stm_kw = lex.read_token()?;
    if !matches!(stm_kw, Some(Token::Keyword(ref s)) if s == "stream") {
        return Err(PdfError::InvalidXref("expected 'stream' keyword".to_string()));
    }
    if header.get(lex.pos) == Some(&b'\r') {
        lex.pos += 1;
        if header.get(lex.pos) == Some(&b'\n') {
            lex.pos += 1;
        }
    } else if header.get(lex.pos) == Some(&b'\n') {
        lex.pos += 1;
    }
    let abs_data_start = offset + lex.pos;
    let stream_avail = file_len.saturating_sub(abs_data_start);
    let Some(data_len) = declared_len.map(|l| l.min(stream_avail)) else {
        return Err(PdfError::InvalidXref("xref stream missing integer /Length".to_string()));
    };
    if data_len > 64 * 1024 * 1024 {
        return Err(PdfError::LimitExceeded("xref stream size"));
    }
    let mut slice = vec![0u8; lex.pos + data_len + 32];
    let to_read = slice.len().min(avail);
    slice.truncate(to_read);
    let rn = file_read_at(file, offset as u64, &mut slice);
    slice.truncate(rn);
    parse_xref_stream(&slice, 0, entries, limits)
}

/// Parse classic xref tables, hybrid `/XRefStm`, and PDF 1.5+ xref streams following `/Prev`.
pub fn load_xref(data: &[u8], limits: &Limits) -> Result<XrefTable> {
    let Some(start) = find_startxref(data) else {
        return recover_xref(data, limits);
    };

    let mut entries = XrefEntries::new();
    let mut trailer: Option<Dict> = None;
    let mut visited: HashSet<u64> = HashSet::new();
    let mut current_off = Some(start);
    let mut used_xref_stream = false;
    let mut is_first = true;

    while let Some(off) = current_off {
        if visited.len() >= limits.max_xref_chain {
            return Err(PdfError::LimitExceeded("xref /Prev chain length"));
        }
        if !visited.insert(off) {
            break; // Cycle protection
        }
        let off_usize = off as usize;
        if off_usize >= data.len() {
            if is_first {
                return recover_xref(data, limits);
            }
            break;
        }
        let mut lex = Lexer::new(data, off_usize, limits);
        lex.skip_ws_and_comments();
        let next_prev = if lex.remaining().starts_with(b"xref") {
            match parse_classic_xref(&mut lex, &mut entries, limits) {
                Ok(section_trailer) => {
                    // Hybrid PDF: check /XRefStm inside trailer
                    if let Some(stm_off) = section_trailer.get("XRefStm").and_then(|o| o.as_int()) {
                        if stm_off >= 0 && (stm_off as usize) < data.len() {
                            let _ = parse_xref_stream(data, stm_off as usize, &mut entries, limits);
                        }
                    }
                    let prev = section_trailer
                        .get("Prev")
                        .and_then(|o| o.as_int())
                        .and_then(|v| if v >= 0 { Some(v as u64) } else { None });
                    if trailer.is_none() {
                        trailer = Some(section_trailer);
                    }
                    prev
                }
                Err(_) => {
                    if is_first {
                        return recover_xref(data, limits);
                    }
                    None
                }
            }
        } else {
            // Try xref stream
            match parse_xref_stream(data, off_usize, &mut entries, limits) {
                Ok(stm_dict) => {
                    if is_first {
                        used_xref_stream = true;
                    }
                    let prev = stm_dict
                        .get("Prev")
                        .and_then(|o| o.as_int())
                        .and_then(|v| if v >= 0 { Some(v as u64) } else { None });
                    if trailer.is_none() {
                        trailer = Some(stm_dict);
                    }
                    prev
                }
                Err(_) => {
                    if is_first {
                        return recover_xref(data, limits);
                    }
                    None
                }
            }
        };
        is_first = false;
        current_off = next_prev;
    }

    let Some(final_trailer) = trailer else {
        return recover_xref(data, limits);
    };

    Ok(XrefTable {
        entries,
        trailer: final_trailer,
        last_startxref: start,
        used_xref_stream,
    })
}

fn parse_classic_xref(
    lex: &mut Lexer<'_>,
    entries: &mut XrefEntries,
    limits: &Limits,
) -> Result<Dict> {
    let kw = lex.read_token()?;
    if !matches!(kw, Some(Token::Keyword(ref s)) if s == "xref") {
        return Err(PdfError::InvalidXref("expected 'xref'".to_string()));
    }
    loop {
        lex.skip_ws_and_comments();
        if lex.remaining().starts_with(b"trailer") {
            let _ = lex.read_token()?;
            break;
        }
        let first_tok = match lex.read_token()? {
            Some(Token::Int(n)) if n >= 0 => n as u32,
            Some(Token::Keyword(ref s)) if s == "trailer" => break,
            _ => break,
        };
        let count_tok = match lex.read_token()? {
            Some(Token::Int(c)) if c >= 0 => c as u32,
            _ => return Err(PdfError::InvalidXref("expected subsection count".to_string())),
        };
        if (count_tok as usize) > limits.max_objects {
            return Err(PdfError::LimitExceeded("xref subsection count"));
        }
        let max_num_excl = (first_tok as usize).saturating_add(count_tok as usize);
        if max_num_excl <= limits.max_objects.saturating_add(1024) {
            entries.reserve_dense(max_num_excl);
        }

        // Fast zero-allocation byte parser for standard classic xref rows (`nnnnnnnnnn ggggg n/f`).
        let mut raw_entries: Vec<(i64, i64, u8)> = Vec::with_capacity((count_tok as usize).min(65_536));
        for _ in 0..count_tok {
            lex.skip_ws_and_comments();
            let rem = lex.remaining();
            if rem.is_empty() || rem.starts_with(b"trailer") {
                break;
            }
            if rem[0].is_ascii_digit() {
                let mut p = 0usize;
                let mut offset: i64 = 0;
                while p < rem.len() && rem[p].is_ascii_digit() {
                    offset = offset.saturating_mul(10).saturating_add((rem[p] - b'0') as i64);
                    p += 1;
                }
                while p < rem.len() && crate::lexer::is_whitespace(rem[p]) {
                    p += 1;
                }
                let g_start = p;
                let mut gen: i64 = 0;
                while p < rem.len() && rem[p].is_ascii_digit() {
                    gen = gen.saturating_mul(10).saturating_add((rem[p] - b'0') as i64);
                    p += 1;
                }
                while p < rem.len() && crate::lexer::is_whitespace(rem[p]) {
                    p += 1;
                }
                if p > g_start && p < rem.len() && (rem[p] == b'n' || rem[p] == b'f') {
                    let flag = rem[p];
                    p += 1;
                    lex.pos += p;
                    raw_entries.push((offset, gen, flag));
                    continue;
                }
            }
            let Some(Token::Int(offset)) = lex.read_token()? else {
                break;
            };
            let Some(Token::Int(gen)) = lex.read_token()? else {
                break;
            };
            let Some(Token::Keyword(flag)) = lex.read_token()? else {
                break;
            };
            let fb = if flag == "n" { b'n' } else { b'f' };
            raw_entries.push((offset, gen, fb));
        }
        // Recover from off-by-1 xref subsection start (e.g. `1 N` starting with `0000000000 65535 f`).
        let base_num = if first_tok == 1
            && raw_entries.len() >= 2
            && raw_entries[0].0 == 0
            && raw_entries[0].1 == 65535
            && raw_entries[0].2 == b'f'
        {
            0u32
        } else {
            first_tok
        };
        for (i, (offset, gen, flag)) in raw_entries.into_iter().enumerate() {
            let obj_num = base_num.saturating_add(i as u32);
            // Newer incremental updates take precedence: only insert if absent.
            let entry = if flag == b'n' && offset >= 0 && gen >= 0 && gen <= u16::MAX as i64 {
                XrefEntry::InUse {
                    offset: offset as u64,
                    gen: gen as u16,
                }
            } else {
                XrefEntry::Free
            };
            entries.insert_if_absent(obj_num, entry);
            if entries.len() > limits.max_objects {
                return Err(PdfError::LimitExceeded("total xref objects"));
            }
        }
    }
    match lex.parse_object(0)? {
        PdfObject::Dict(d) => Ok(d),
        _ => Err(PdfError::InvalidXref("trailer is not a dictionary".to_string())),
    }
}

fn parse_xref_stream(
    data: &[u8],
    offset: usize,
    entries: &mut XrefEntries,
    limits: &Limits,
) -> Result<Dict> {
    let mut lex = Lexer::new(data, offset, limits);
    let _obj_num = lex.read_token()?;
    let _gen_num = lex.read_token()?;
    let kw = lex.read_token()?;
    if !matches!(kw, Some(Token::Keyword(ref s)) if s == "obj") {
        return Err(PdfError::InvalidXref("expected 'obj' at xref stream".to_string()));
    }
    let dict = match lex.parse_object(0)? {
        PdfObject::Dict(d) => d,
        _ => return Err(PdfError::InvalidXref("xref stream missing dict".to_string())),
    };
    let declared_len = dict
        .get("Length")
        .and_then(|o| o.as_int())
        .and_then(|v| if v >= 0 { Some(v as usize) } else { None });
    let stm_kw = lex.read_token()?;
    if !matches!(stm_kw, Some(Token::Keyword(ref s)) if s == "stream") {
        return Err(PdfError::InvalidXref("expected 'stream' keyword".to_string()));
    }
    if data.get(lex.pos) == Some(&b'\r') {
        lex.pos += 1;
        if data.get(lex.pos) == Some(&b'\n') {
            lex.pos += 1;
        }
    } else if data.get(lex.pos) == Some(&b'\n') {
        lex.pos += 1;
    }
    let data_start = lex.pos;
    let data_len = declared_len
        .unwrap_or_else(|| Lexer::find_endstream_from(data, data_start))
        .min(data.len().saturating_sub(data_start));
    let decoded = decode_stream_bytes(&data[data_start..data_start + data_len], &dict, limits)?;

    let w_arr = dict
        .get("W")
        .and_then(|o| o.as_array())
        .ok_or_else(|| PdfError::InvalidXref("xref stream missing /W".to_string()))?;
    if w_arr.len() < 3 {
        return Err(PdfError::InvalidXref("/W must have 3 entries".to_string()));
    }
    let w0 = w_arr[0].as_int().unwrap_or(0).max(0) as usize;
    let w1 = w_arr[1].as_int().unwrap_or(0).max(0) as usize;
    let w2 = w_arr[2].as_int().unwrap_or(0).max(0) as usize;
    let entry_size = w0
        .checked_add(w1)
        .and_then(|v| v.checked_add(w2))
        .ok_or_else(|| PdfError::InvalidXref("overflow in /W".to_string()))?;
    if entry_size == 0 || entry_size > 32 {
        return Err(PdfError::InvalidXref("invalid /W entry size".to_string()));
    }

    let size = dict.get("Size").and_then(|o| o.as_int()).unwrap_or(0).max(0) as u32;
    let ranges: Vec<(u32, u32)> = match dict.get("Index").and_then(|o| o.as_array()) {
        Some(arr) => {
            let mut r = Vec::new();
            let mut i = 0;
            while i + 1 < arr.len() {
                let first = arr[i].as_int().unwrap_or(0).max(0) as u32;
                let count = arr[i + 1].as_int().unwrap_or(0).max(0) as u32;
                r.push((first, count));
                i += 2;
            }
            r
        }
        None => vec![(0, size)],
    };

    let read_uint = |slice: &[u8]| -> u64 {
        let mut v = 0u64;
        for &b in slice {
            v = (v << 8) | b as u64;
        }
        v
    };

    let mut pos = 0usize;
    let max_end = ranges
        .iter()
        .map(|&(f, c)| (f as usize).saturating_add(c as usize))
        .max()
        .unwrap_or(0);
    if max_end <= limits.max_objects.saturating_add(1024) {
        entries.reserve_dense(max_end);
    }
    for (first, count) in ranges {
        for i in 0..count {
            if pos + entry_size > decoded.len() {
                break;
            }
            let f0 = if w0 == 0 {
                1
            } else {
                read_uint(&decoded[pos..pos + w0])
            };
            let f1 = if w1 == 0 {
                0
            } else {
                read_uint(&decoded[pos + w0..pos + w0 + w1])
            };
            let f2 = if w2 == 0 {
                0
            } else {
                read_uint(&decoded[pos + w0 + w1..pos + entry_size])
            };
            pos += entry_size;
            let obj_num = first.saturating_add(i);
            let entry = match f0 {
                0 => XrefEntry::Free,
                1 => XrefEntry::InUse {
                    offset: f1,
                    gen: (f2 & 0xFFFF) as u16,
                },
                2 => XrefEntry::Compressed {
                    obj_stm: f1 as u32,
                    index: f2 as usize,
                },
                _ => XrefEntry::Free,
            };
            entries.insert_if_absent(obj_num, entry);
            if entries.len() > limits.max_objects {
                return Err(PdfError::LimitExceeded("total xref stream objects"));
            }
        }
    }

    Ok(dict)
}

/// Fallback linear scan for PDFs with missing or slightly broken `startxref`.
pub fn scan_objects_fallback(data: &[u8], limits: &Limits) -> Result<XrefTable> {
    scan_objects(data, limits, false)
}

fn recover_xref(data: &[u8], limits: &Limits) -> Result<XrefTable> {
    scan_objects(data, limits, true)
}

fn scan_objects(data: &[u8], limits: &Limits, recover_stream: bool) -> Result<XrefTable> {
    let mut entries = XrefEntries::new();
    let mut trailer = Dict::new();
    let mut last_object = None;
    let mut i = 0usize;
    while i < data.len() {
        if data[i].is_ascii_digit() {
            let start = i;
            let mut j = i;
            while j < data.len() && data[j].is_ascii_digit() {
                j += 1;
            }
            let num_slice = &data[start..j];
            if j < data.len() && data[j] == b' ' {
                let mut k = j + 1;
                let g_start = k;
                while k < data.len() && data[k].is_ascii_digit() {
                    k += 1;
                }
                if k > g_start && data[k..].starts_with(b" obj") {
                    if let (Ok(num_s), Ok(gen_s)) =
                        (std::str::from_utf8(num_slice), std::str::from_utf8(&data[g_start..k]))
                    {
                        if let (Ok(num), Ok(gen)) = (num_s.parse::<u32>(), gen_s.parse::<u16>()) {
                            last_object = Some((start, k + 4));
                            entries.insert(
                                num,
                                XrefEntry::InUse {
                                    offset: start as u64,
                                    gen,
                                },
                            );
                            if entries.len() > limits.max_objects {
                                break;
                            }
                            if trailer.is_empty() {
                                // Peek dict for /Type /Catalog
                                let mut lex = Lexer::new(data, k + 4, limits);
                                if let Ok(PdfObject::Dict(d)) = lex.parse_object(0) {
                                    if d.get("Type").and_then(|o| o.as_name()) == Some("Catalog") {
                                        trailer.insert(
                                            "Root".to_string(),
                                            PdfObject::Ref(ObjRef::new(num, gen)),
                                        );
                                    }
                                }
                            }
                        }
                    }
                    i = k + 4;
                    continue;
                }
            }
            i = j + 1;
        } else {
            i += 1;
        }
    }
    if entries.is_empty() {
        return Err(PdfError::MissingXref);
    }
    // A damaged startxref can point at a removed linearization section while
    // the final xref stream still has the only index of compressed objects.
    if let Some((offset, body)) = last_object.filter(|_| recover_stream) {
        let mut lex = Lexer::new(data, body, limits);
        if let Ok(PdfObject::Dict(dict)) = lex.parse_object(0) {
            if dict.get("Type").and_then(|o| o.as_name()) == Some("XRef") {
                let mut recovered = XrefEntries::new();
                if let Ok(mut stream_trailer) = parse_xref_stream(data, offset, &mut recovered, limits) {
                    // The main xref of a linearized PDF may omit objects from
                    // its first-page section. Keep the scanned offsets for those.
                    for (num, entry) in entries.dense.into_iter().enumerate() {
                        if let Some(entry) = entry {
                            recovered.insert_if_absent(num as u32, entry);
                        }
                    }
                    for (num, entry) in entries.sparse {
                        recovered.insert_if_absent(num, entry);
                    }
                    if recovered.len() > limits.max_objects {
                        return Err(PdfError::LimitExceeded("recovered xref objects"));
                    }
                    for (key, value) in trailer {
                        stream_trailer.entry(key).or_insert(value);
                    }
                    return Ok(XrefTable {
                        entries: recovered,
                        trailer: stream_trailer,
                        last_startxref: offset as u64,
                        used_xref_stream: true,
                    });
                }
            }
        }
    }
    Ok(XrefTable {
        entries,
        trailer,
        last_startxref: 0,
        used_xref_stream: false,
    })
}
