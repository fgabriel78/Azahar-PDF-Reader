use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::crypto::SecurityHandler;
use crate::filter::decode_stream_bytes;
use crate::interpreter::{extract_page_text_internal, render_page_internal, SessionRenderCache};
use crate::lexer::{Lexer, Token};
use crate::limits::{Limits, PdfError, Result};
use crate::object::{Dict, ObjRef, PdfObject, PdfStream};
use crate::raster::Pixmap;
use crate::xref::{file_read_at, load_xref, load_xref_file, XrefEntry, XrefTable};

/// Safe random-access PDF backing store: either an in-memory buffer or a `std::fs::File`
/// read on demand (avoids copying multi-megabyte / multi-gigabyte PDFs into RAM on `open`).
pub(crate) enum PdfData {
    Memory(Arc<Vec<u8>>),
    File {
        file: Arc<std::fs::File>,
        len: usize,
    },
}

/// Bounded `std::io::Read` view over a file slice, used to stream massive FlateDecode streams
/// (`abismo` 129 MB, `helipuerto` 140 MB) directly from OS page cache without an upfront copy.
pub(crate) struct BoundedFileReader {
    file: Arc<std::fs::File>,
    pos: u64,
    end: u64,
}

impl std::io::Read for BoundedFileReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.end || buf.is_empty() {
            return Ok(0);
        }
        let rem = (self.end - self.pos) as usize;
        let to_read = buf.len().min(rem);
        let n = file_read_at(&self.file, self.pos, &mut buf[..to_read]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl PdfData {
    #[inline]
    fn len(&self) -> usize {
        match self {
            PdfData::Memory(v) => v.len(),
            PdfData::File { len, .. } => *len,
        }
    }

    #[inline]
    fn as_memory(&self) -> Option<&[u8]> {
        match self {
            PdfData::Memory(v) => Some(v.as_slice()),
            PdfData::File { .. } => None,
        }
    }

    fn read_range(&self, start: usize, len: usize) -> Vec<u8> {
        let end = start.saturating_add(len).min(self.len());
        let s = start.min(end);
        let n = end - s;
        if n == 0 {
            return Vec::new();
        }
        match self {
            PdfData::Memory(v) => v[s..end].to_vec(),
            PdfData::File { file, .. } => {
                let mut out = vec![0u8; n];
                let got = file_read_at(file, s as u64, &mut out);
                out.truncate(got);
                out
            }
        }
    }

    fn read_all(&self) -> Result<Arc<Vec<u8>>> {
        match self {
            PdfData::Memory(v) => Ok(Arc::clone(v)),
            PdfData::File { file, len } => {
                let mut out = vec![0u8; *len];
                let got = file_read_at(file, 0, &mut out);
                out.truncate(got);
                Ok(Arc::new(out))
            }
        }
    }

    fn bounded_reader(&self, start: usize, len: usize) -> Option<BoundedFileReader> {
        match self {
            PdfData::Memory(_) => None,
            PdfData::File { file, len: flen } => {
                let end = start.saturating_add(len).min(*flen);
                let s = start.min(end);
                Some(BoundedFileReader {
                    file: Arc::clone(file),
                    pos: s as u64,
                    end: end as u64,
                })
            }
        }
    }

    fn find_endstream_from(&self, abs_offset: usize) -> usize {
        match self {
            PdfData::Memory(v) => Lexer::find_endstream_from(v, abs_offset),
            PdfData::File { file, len } => {
                let total = *len;
                if abs_offset >= total {
                    return 0;
                }
                const CHUNK: usize = 64 * 1024;
                const OVERLAP: usize = 16;
                let mut pos = abs_offset;
                let mut prev_tail: Vec<u8> = Vec::new();
                let mut buf = vec![0u8; CHUNK];
                while pos < total {
                    let to_read = CHUNK.min(total - pos);
                    let got = file_read_at(file, pos as u64, &mut buf[..to_read]);
                    if got == 0 {
                        break;
                    }
                    let mut search_buf = Vec::with_capacity(prev_tail.len() + got);
                    search_buf.extend_from_slice(&prev_tail);
                    search_buf.extend_from_slice(&buf[..got]);
                    let found = Lexer::find_endstream_from(&search_buf, 0);
                    if found < search_buf.len() {
                        let base = pos.saturating_sub(prev_tail.len());
                        return (base + found).saturating_sub(abs_offset);
                    }
                    let keep = OVERLAP.min(search_buf.len());
                    prev_tail.clear();
                    prev_tail.extend_from_slice(&search_buf[search_buf.len() - keep..]);
                    pos += got;
                }
                total.saturating_sub(abs_offset)
            }
        }
    }
}

/// Metadata extracted from the document `/Info` dictionary.
#[derive(Debug, Clone, Default)]
pub struct DocumentInfo {
    pub title: Option<String>,
    pub author: Option<String>,
    pub subject: Option<String>,
    pub creator: Option<String>,
    pub producer: Option<String>,
}

/// Resolved metadata for a single page (including inherited attributes from `/Pages` tree).
#[derive(Debug, Clone)]
pub struct PageEntry {
    pub obj_ref: Option<ObjRef>,
    pub dict: Dict,
    pub media_box: [f64; 4],
    pub crop_box: [f64; 4],
    pub rotate: i32, // normalized to 0, 90, 180, 270
    pub user_unit: f64,
    pub resources: Dict,
}

fn normalize_valid_rect(r: [f64; 4]) -> Option<[f64; 4]> {
    let x0 = r[0].min(r[2]);
    let y0 = r[1].min(r[3]);
    let x1 = r[0].max(r[2]);
    let y1 = r[1].max(r[3]);
    if !x0.is_finite()
        || !y0.is_finite()
        || !x1.is_finite()
        || !y1.is_finite()
        || (x1 - x0) < 1e-6
        || (y1 - y0) < 1e-6
    {
        None
    } else {
        Some([x0, y0, x1, y1])
    }
}

impl PageEntry {
    /// Effective visible box (intersection of CropBox and MediaBox).
    pub fn view_box(&self) -> [f64; 4] {
        let mb = normalize_valid_rect(self.media_box).unwrap_or([0.0, 0.0, 612.0, 792.0]);
        let cb = normalize_valid_rect(self.crop_box).unwrap_or(mb);
        let x0 = mb[0].max(cb[0]);
        let y0 = mb[1].max(cb[1]);
        let x1 = mb[2].min(cb[2]);
        let y1 = mb[3].min(cb[3]);
        if x1 - x0 >= 1e-6 && y1 - y0 >= 1e-6 {
            [x0, y0, x1, y1]
        } else {
            mb
        }
    }

    /// Page dimensions in PDF points after applying `/UserUnit` and `/Rotate`.
    pub fn size_pt(&self) -> (f64, f64) {
        let vb = self.view_box();
        let w = (vb[2] - vb[0]).abs() * self.user_unit;
        let h = (vb[3] - vb[1]).abs() * self.user_unit;
        if self.rotate == 90 || self.rotate == 270 {
            (h.max(1e-6), w.max(1e-6))
        } else {
            (w.max(1e-6), h.max(1e-6))
        }
    }
}

/// Match PDF-Arena's `encajar()` rounding rule from `comun.h`.
pub fn fit_dimensions(w_pt: f64, h_pt: f64, max_side: u32) -> (u32, u32) {
    let lado = max_side.max(1) as f64;
    let (mut wpx, mut hpx) = if w_pt >= h_pt {
        (lado as i64, (lado * h_pt / w_pt + 0.5) as i64)
    } else {
        ((lado * w_pt / h_pt + 0.5) as i64, lado as i64)
    };
    if wpx < 1 {
        wpx = 1;
    }
    if hpx < 1 {
        hpx = 1;
    }
    (wpx as u32, hpx as u32)
}

#[derive(Clone)]
struct InheritedPageAttrs {
    media_box: Option<[f64; 4]>,
    crop_box: Option<[f64; 4]>,
    rotate: i32,
    resources: Arc<Dict>,
}

struct LazyPages {
    root_ref: Option<ObjRef>,
    root_dict: Dict,
    total_count: usize,
    cache: Mutex<HashMap<usize, Arc<PageEntry>>>,
    checkpoints: Mutex<Vec<(usize, usize, ObjRef, InheritedPageAttrs)>>,
}

struct CachedObjStm {
    raw: Vec<u8>,
    first: usize,
    offsets: Vec<usize>,
}

impl CachedObjStm {
    fn object_bytes(&self, index: usize) -> Option<&[u8]> {
        let start = self.first.checked_add(*self.offsets.get(index)?)?;
        let end = self
            .offsets
            .get(index + 1)
            .map_or(self.raw.len(), |&off| self.first.saturating_add(off));
        self.raw.get(start..end)
    }
}

type PlainPages = (Option<ObjRef>, usize);
type ObjStmPageIndex = Box<[(usize, PlainPages)]>;

// Reserve part of the existing cache budget for compact page-tree lookups.
const OBJSTM_PAGE_INDEX_BYTES: usize = 40 * 1024 * 1024;
const OBJSTM_RAW_CACHE_BYTES: usize = 128 * 1024 * 1024 - OBJSTM_PAGE_INDEX_BYTES;

#[derive(Default)]
struct ObjStmCache {
    map: HashMap<u32, Arc<CachedObjStm>>,
    total_bytes: usize,
    page_indexes: HashMap<u32, ObjStmPageIndex>,
    page_index_bytes: usize,
}

impl ObjStmCache {
    fn index_pages(&mut self, stream: u32, entries: ObjStmPageIndex) {
        let bytes = std::mem::size_of_val(entries.as_ref())
            + std::mem::size_of::<(u32, ObjStmPageIndex)>();
        if self.page_index_bytes + bytes <= OBJSTM_PAGE_INDEX_BYTES {
            if let std::collections::hash_map::Entry::Vacant(slot) = self.page_indexes.entry(stream) {
                slot.insert(entries);
                self.page_index_bytes += bytes;
            }
        }
    }
}

/// Loaded PDF document backed by an immutable byte buffer or lazy random-access file.
pub struct Document {
    data: PdfData,
    pub xref: XrefTable,
    pub limits: Limits,
    security: Option<SecurityHandler>,
    pages: Vec<Arc<PageEntry>>,
    lazy_pages: Option<LazyPages>,
    ocg_states: HashMap<ObjRef, bool>,
    objstm_cache: Mutex<ObjStmCache>,
    render_cache: Mutex<SessionRenderCache>,
}

impl Document {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let file = std::fs::File::open(path)?;
        let len = file.metadata()?.len() as usize;
        // Small PDFs (<= 256 KiB): read in one syscall; larger PDFs use safe lazy File access
        // so opening multi-MB / multi-GB files (`pergamino`, `abismo`, `gigapixel`) takes <1 ms.
        #[cfg(any(windows, unix))]
        if len > 256 * 1024 {
            let mut hdr = vec![0u8; len.min(1024)];
            let hn = file_read_at(&file, 0, &mut hdr);
            if !hdr[..hn].windows(5).any(|w| w == b"%PDF-") {
                return Err(PdfError::InvalidHeader);
            }
            let limits = Limits::default();
            if let Ok(xref) = load_xref_file(&file, len, &limits) {
                let data = PdfData::File {
                    file: Arc::new(file),
                    len,
                };
                if let Ok(doc) = Self::from_pdf_data_with_xref(data, xref, b"", limits) {
                    return Ok(doc);
                }
            }
            // Fallback for malformed PDFs whose xref requires a full-file linear scan.
            let bytes = std::fs::read(path)?;
            return Self::from_bytes(Arc::new(bytes));
        }
        let bytes = std::fs::read(path)?;
        Self::from_bytes(Arc::new(bytes))
    }

    pub fn from_bytes(data: Arc<Vec<u8>>) -> Result<Self> {
        Self::from_bytes_with_options(data, b"", Limits::default())
    }

    pub fn from_bytes_with_options(
        data: Arc<Vec<u8>>,
        password: &[u8],
        limits: Limits,
    ) -> Result<Self> {
        if !data.windows(5).take(1024).any(|w| w == b"%PDF-") {
            return Err(PdfError::InvalidHeader);
        }
        let xref = load_xref(&data, &limits)?;
        Self::from_pdf_data_with_xref(PdfData::Memory(data), xref, password, limits)
    }

    fn from_pdf_data_with_xref(
        data: PdfData,
        mut xref: XrefTable,
        password: &[u8],
        limits: Limits,
    ) -> Result<Self> {
        // Parse security handler if /Encrypt is present in trailer.
        let mut security = None;
        let enc_ref_num = xref
            .trailer
            .get("Encrypt")
            .and_then(|o| o.as_ref())
            .map(|r| r.num);
        if let Some(enc_obj) = xref.trailer.get("Encrypt").cloned() {
            let mut enc_dict = match enc_obj {
                PdfObject::Dict(ref d) => Some(d.clone()),
                PdfObject::Ref(r) => read_raw_object_from_data(&data, &xref, r, &limits)
                    .ok()
                    .and_then(|o| o.as_dict().cloned()),
                _ => None,
            };
            if enc_dict.is_none() {
                if let PdfObject::Ref(r) = enc_obj {
                    if let Ok(all) = data.read_all() {
                        if let Ok(scanned) = crate::xref::scan_objects_fallback(&all, &limits) {
                            xref.entries.extend_from(scanned.entries);
                            if xref.trailer.get("Root").is_none() {
                                if let Some(root) = scanned.trailer.get("Root").cloned() {
                                    xref.trailer.insert("Root".to_string(), root);
                                }
                            }
                            enc_dict = read_raw_object(&all, &xref, r, &limits, None)
                                .ok()
                                .and_then(|o| o.as_dict().cloned());
                        }
                    }
                }
            }
            if let Some(d) = enc_dict {
                let id_first = xref
                    .trailer
                    .get("ID")
                    .and_then(|o| o.as_array())
                    .and_then(|a| a.first())
                    .and_then(|o| o.as_bytes())
                    .unwrap_or(&[]);
                security = Some(SecurityHandler::from_encrypt_dict(
                    &d,
                    id_first,
                    password,
                    enc_ref_num,
                )?);
            }
        }

        let mut doc = Self {
            data,
            xref,
            limits,
            security,
            pages: Vec::new(),
            lazy_pages: None,
            ocg_states: HashMap::new(),
            objstm_cache: Mutex::new(ObjStmCache::default()),
            render_cache: Mutex::new(SessionRenderCache::default()),
        };

        let first_idx_res = doc.init_pages();
        if first_idx_res.is_err() || doc.page_count() == 0 {
            if let Ok(all) = doc.data.read_all() {
                if let Ok(scanned) = crate::xref::scan_objects_fallback(&all, &doc.limits) {
                    doc.data = PdfData::Memory(all);
                    doc.xref.entries.extend_from(scanned.entries);
                    if let Some(root) = scanned.trailer.get("Root").cloned() {
                        doc.xref.trailer.entry("Root".to_string()).or_insert(root);
                    }
                    doc.pages.clear();
                    doc.lazy_pages = None;
                    {
                        let mut c = doc.objstm_cache.lock().unwrap();
                        *c = ObjStmCache::default();
                    }
                    if doc.init_pages().is_err() || doc.page_count() == 0 {
                        if let Some(root) = scanned.trailer.get("Root").cloned() {
                            doc.xref.trailer.insert("Root".to_string(), root);
                            doc.pages.clear();
                            doc.lazy_pages = None;
                            let _ = doc.init_pages();
                        }
                    }
                } else {
                    first_idx_res?;
                }
            } else {
                first_idx_res?;
            }
        }
        doc.load_ocg_states();
        Ok(doc)
    }

    pub fn raw_bytes_arc(&self) -> Arc<Vec<u8>> {
        self.data.read_all().unwrap_or_else(|_| Arc::new(Vec::new()))
    }

    pub fn page_count(&self) -> usize {
        if let Some(ref lazy) = self.lazy_pages {
            lazy.total_count
        } else {
            self.pages.len()
        }
    }

    pub fn page_info(&self, page_idx: usize) -> Result<Arc<PageEntry>> {
        if let Some(ref lazy) = self.lazy_pages {
            if page_idx >= lazy.total_count {
                return Err(PdfError::InvalidPage(page_idx));
            }
            return self.get_lazy_page(lazy, page_idx);
        }
        self.pages
            .get(page_idx)
            .cloned()
            .ok_or(PdfError::InvalidPage(page_idx))
    }

    pub fn root_ref(&self) -> Option<ObjRef> {
        self.xref.trailer.get("Root").and_then(|o| o.as_ref())
    }

    pub fn catalog(&self) -> Result<PdfObject> {
        match self.xref.trailer.get("Root") {
            Some(obj) => self.resolve(obj),
            None => Err(PdfError::InvalidObject("missing trailer /Root".to_string())),
        }
    }

    pub fn info(&self) -> DocumentInfo {
        let mut out = DocumentInfo::default();
        let Some(info_obj) = self.xref.trailer.get("Info") else {
            return out;
        };
        let Ok(resolved) = self.resolve(info_obj) else {
            return out;
        };
        let Some(dict) = resolved.as_dict() else {
            return out;
        };
        out.title = dict.get("Title").and_then(|o| o.as_text_string());
        out.author = dict.get("Author").and_then(|o| o.as_text_string());
        out.subject = dict.get("Subject").and_then(|o| o.as_text_string());
        out.creator = dict.get("Creator").and_then(|o| o.as_text_string());
        out.producer = dict.get("Producer").and_then(|o| o.as_text_string());
        out
    }

    /// Resolve a PDF rectangle array whose elements may themselves be indirect references.
    pub fn resolve_rect(&self, obj: &PdfObject) -> Option<[f64; 4]> {
        let resolved = self.resolve(obj).ok()?;
        let arr = resolved.as_array()?;
        if arr.len() < 4 {
            return None;
        }
        let mut out = [0.0f64; 4];
        for i in 0..4 {
            out[i] = self.resolve(&arr[i]).ok()?.as_f64()?;
        }
        normalize_valid_rect(out)
    }

    /// Resolve a `PdfObject`: if it's an indirect reference, fetch and decrypt it.
    pub fn resolve(&self, obj: &PdfObject) -> Result<PdfObject> {
        let mut current = obj.clone();
        let mut visited = HashSet::new();
        for _ in 0..self.limits.max_recursion_depth {
            match current {
                PdfObject::Ref(r) => {
                    if !visited.insert(r) {
                        return Err(PdfError::InvalidObject(format!(
                            "cyclic object reference {} {} R",
                            r.num, r.gen
                        )));
                    }
                    current = self.get_object(r)?;
                }
                other => return Ok(other),
            }
        }
        Err(PdfError::LimitExceeded("indirect reference chain"))
    }

    pub fn get_object(&self, obj_ref: ObjRef) -> Result<PdfObject> {
        let Some(&entry) = self.xref.entries.get(&obj_ref.num) else {
            return Ok(PdfObject::Null);
        };
        match entry {
            XrefEntry::Free => Ok(PdfObject::Null),
            XrefEntry::InUse { offset, gen } => {
                let actual_ref = ObjRef::new(obj_ref.num, gen);
                let off_usize = offset as usize;
                let total_len = self.data.len();
                let mut obj = if let Some(mem) = self.data.as_memory() {
                    let mut lex = Lexer::new(mem, off_usize, &self.limits);
                    let _n = lex.read_token()?;
                    let _g = lex.read_token()?;
                    let kw = lex.read_token()?;
                    if !matches!(kw, Some(Token::Keyword(ref s)) if s == "obj") {
                        return Err(PdfError::InvalidObject(format!(
                            "expected 'obj' at offset {offset} for {} {} R",
                            obj_ref.num, obj_ref.gen
                        )));
                    }
                    lex.parse_indirect_object_body_with_len(0, total_len, |len_ref| {
                        match self.get_object_no_recurse(len_ref) {
                            Ok(PdfObject::Int(n)) if n >= 0 => Some(n as usize),
                            _ => None,
                        }
                    })?
                    .unwrap_or(PdfObject::Null)
                } else {
                    // File-backed lazy object read: read a small header window and grow only if
                    // a non-stream object (e.g. a huge /Kids array) spans beyond the window.
                    let avail = total_len.saturating_sub(off_usize);
                    let mut win_len = avail.min(8192);
                    loop {
                        let win = self.data.read_range(off_usize, win_len);
                        let mut lex = Lexer::new(&win, 0, &self.limits);
                        let parsed = (|| -> Result<PdfObject> {
                            let _n = lex.read_token()?;
                            let _g = lex.read_token()?;
                            let kw = lex.read_token()?;
                            if !matches!(kw, Some(Token::Keyword(ref s)) if s == "obj") {
                                return Err(PdfError::InvalidObject(format!(
                                    "expected 'obj' at offset {offset} for {} {} R",
                                    obj_ref.num, obj_ref.gen
                                )));
                            }
                            Ok(lex
                                .parse_indirect_object_body_with_len(
                                    off_usize,
                                    total_len,
                                    |len_ref| match self.get_object_no_recurse(len_ref) {
                                        Ok(PdfObject::Int(n)) if n >= 0 => Some(n as usize),
                                        _ => None,
                                    },
                                )?
                                .unwrap_or(PdfObject::Null))
                        })();
                        match parsed {
                            Ok(o) => {
                                // Make sure a non-stream dict/array wasn't cut off right before `stream`
                                // or mid-token at the end of a partial window.
                                let near_window_end = win_len < avail && lex.pos + 16 >= win.len();
                                if near_window_end && !matches!(o, PdfObject::Stream(_)) {
                                    win_len = (win_len * 4).min(avail).min(64 * 1024 * 1024);
                                    continue;
                                }
                                break o;
                            }
                            Err(_) if win_len < avail && win_len < 64 * 1024 * 1024 => {
                                win_len = (win_len * 4).min(avail).min(64 * 1024 * 1024);
                            }
                            Err(e) => return Err(e),
                        }
                    }
                };
                if let PdfObject::Stream(ref mut stm) = obj {
                    if stm.data_len == usize::MAX {
                        stm.data_len = self.data.find_endstream_from(stm.data_offset);
                    }
                }
                // Decrypt strings inside object if security handler is active.
                if let Some(ref sec) = self.security {
                    decrypt_object_strings(&mut obj, actual_ref, sec);
                }
                Ok(obj)
            }
            XrefEntry::Compressed { obj_stm, index } => {
                self.get_compressed_object(obj_stm, index)
            }
        }
    }

    fn get_object_no_recurse(&self, obj_ref: ObjRef) -> Result<PdfObject> {
        let Some(&XrefEntry::InUse { offset, .. }) = self.xref.entries.get(&obj_ref.num) else {
            return Ok(PdfObject::Null);
        };
        let off_usize = offset as usize;
        if let Some(mem) = self.data.as_memory() {
            let mut lex = Lexer::new(mem, off_usize, &self.limits);
            let _ = lex.read_token()?;
            let _ = lex.read_token()?;
            let kw = lex.read_token()?;
            if !matches!(kw, Some(Token::Keyword(ref s)) if s == "obj") {
                return Ok(PdfObject::Null);
            }
            lex.parse_object(0)
        } else {
            let win = self.data.read_range(off_usize, 512);
            let mut lex = Lexer::new(&win, 0, &self.limits);
            let _ = lex.read_token()?;
            let _ = lex.read_token()?;
            let kw = lex.read_token()?;
            if !matches!(kw, Some(Token::Keyword(ref s)) if s == "obj") {
                return Ok(PdfObject::Null);
            }
            lex.parse_object(0)
        }
    }

    fn get_cached_objstm(&self, stm_num: u32) -> Result<Option<Arc<CachedObjStm>>> {
        {
            let cache = self.objstm_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = cache.map.get(&stm_num) {
                return Ok(Some(Arc::clone(entry)));
            }
        }
        let stm_obj = self.get_object(ObjRef::new(stm_num, 0))?;
        let Some(stm) = stm_obj.as_stream() else {
            return Ok(None);
        };
        let n = stm.dict.get("N").and_then(|o| o.as_int()).unwrap_or(0).max(0) as usize;
        let first = stm
            .dict
            .get("First")
            .and_then(|o| o.as_int())
            .unwrap_or(0)
            .max(0) as usize;
        let raw = self.decode_stream_with_limit(
            stm,
            Some(ObjRef::new(stm_num, 0)),
            64 * 1024 * 1024,
        )?;
        // Fast scan of the N (obj_num, offset) integer pairs in the ObjStm header.
        let mut offsets = Vec::with_capacity(n.min(4096));
        let mut p = 0usize;
        let hdr_end = first.min(raw.len());
        for _ in 0..n {
            // Skip obj_num
            while p < hdr_end && !raw[p].is_ascii_digit() {
                p += 1;
            }
            if p >= hdr_end {
                break;
            }
            while p < hdr_end && raw[p].is_ascii_digit() {
                p += 1;
            }
            // Read byte offset
            while p < hdr_end && !raw[p].is_ascii_digit() {
                p += 1;
            }
            if p >= hdr_end {
                break;
            }
            let mut off = 0usize;
            while p < hdr_end && raw[p].is_ascii_digit() {
                off = off.saturating_mul(10).saturating_add((raw[p] - b'0') as usize);
                p += 1;
            }
            offsets.push(off);
        }
        let raw_len = raw.len();
        let entry = Arc::new(CachedObjStm { raw, first, offsets });
        let mut cache = self.objstm_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = cache.map.get(&stm_num) {
            return Ok(Some(Arc::clone(existing)));
        }
        if cache.total_bytes.saturating_add(raw_len) > OBJSTM_RAW_CACHE_BYTES {
            cache.map.clear();
            cache.total_bytes = 0;
        }
        cache.total_bytes = cache.total_bytes.saturating_add(raw_len);
        cache.map.insert(stm_num, Arc::clone(&entry));
        Ok(Some(entry))
    }

    fn get_compressed_object(&self, stm_num: u32, index: usize) -> Result<PdfObject> {
        let Some(entry) = self.get_cached_objstm(stm_num)? else {
            return Ok(PdfObject::Null);
        };
        let Some(&off) = entry.offsets.get(index) else {
            return Ok(PdfObject::Null);
        };
        let abs = entry.first.saturating_add(off).min(entry.raw.len());
        let mut olex = Lexer::new(&entry.raw, abs, &self.limits);
        Ok(olex.parse_object(0).unwrap_or(PdfObject::Null))
    }

    /// Borrow raw stream bytes without copying when the stream is stored directly in memory
    /// and no encryption handler is active (enables zero-copy streaming FlateDecode).
    pub fn raw_stream_slice<'a>(&'a self, stm: &'a PdfStream) -> Option<&'a [u8]> {
        if self.security.is_some() {
            return None;
        }
        if let Some(ref inline) = stm.inline_data {
            return Some(inline.as_slice());
        }
        let mem = self.data.as_memory()?;
        let end = stm
            .data_offset
            .saturating_add(stm.data_len)
            .min(mem.len());
        let start = stm.data_offset.min(end);
        Some(&mem[start..end])
    }

    /// Return a bounded streaming file reader when the stream lives in a file-backed PDF
    /// without encryption (avoids copying 100+ MB streams into RAM before FlateDecode).
    pub(crate) fn raw_stream_file_reader(&self, stm: &PdfStream) -> Option<BoundedFileReader> {
        if self.security.is_some() || stm.inline_data.is_some() {
            return None;
        }
        self.data.bounded_reader(stm.data_offset, stm.data_len)
    }

    /// Up to `n` leading raw bytes of an unencrypted stream (for peeking at headers).
    pub(crate) fn raw_stream_prefix(&self, stm: &PdfStream, n: usize) -> Option<Vec<u8>> {
        if self.security.is_some() {
            return None;
        }
        if let Some(ref inline) = stm.inline_data {
            return Some(inline[..inline.len().min(n)].to_vec());
        }
        Some(self.data.read_range(stm.data_offset, stm.data_len.min(n)))
    }

    /// Retrieve raw (possibly decrypted) bytes of a stream before filter decoding.
    pub fn raw_stream_bytes(&self, stm: &PdfStream, obj_ref: Option<ObjRef>) -> Vec<u8> {
        if let Some(ref inline) = stm.inline_data {
            return if let (Some(ref sec), Some(r)) = (&self.security, obj_ref) {
                sec.decrypt_stream(r, inline)
            } else {
                inline.clone()
            };
        }
        let raw = self.data.read_range(stm.data_offset, stm.data_len);
        if let (Some(ref sec), Some(r)) = (&self.security, obj_ref) {
            sec.decrypt_stream(r, &raw)
        } else {
            raw
        }
    }

    /// Return a stream dictionary with indirect `/Filter` and `/DecodeParms` resolved.
    pub fn resolve_stream_filter_dict(&self, dict: &Dict) -> Dict {
        let mut resolved_dict = dict.clone();
        if let Some(f) = dict.get("Filter") {
            if f.as_ref().is_some() {
                if let Ok(rf) = self.resolve(f) {
                    resolved_dict.insert("Filter".to_string(), rf);
                }
            }
        }
        if let Some(dp) = dict.get("DecodeParms") {
            if let Ok(rdp) = self.resolve(dp) {
                let final_dp = match rdp {
                    PdfObject::Array(arr) => PdfObject::Array(
                        arr.into_iter()
                            .map(|item| {
                                if item.as_ref().is_some() {
                                    self.resolve(&item).unwrap_or(item)
                                } else {
                                    item
                                }
                            })
                            .collect(),
                    ),
                    other => other,
                };
                resolved_dict.insert("DecodeParms".to_string(), final_dp);
            }
        }
        resolved_dict
    }

    /// Decrypt and decode a PDF stream using its `/Filter` pipeline.
    pub fn decode_stream(&self, stm: &PdfStream, obj_ref: Option<ObjRef>) -> Result<Vec<u8>> {
        self.decode_stream_with_limit(stm, obj_ref, self.limits.max_stream_decode_bytes)
    }

    /// Decrypt and decode a PDF stream capped to `max_bytes` (e.g. for `/ObjStm` or embedded fonts).
    pub fn decode_stream_with_limit(
        &self,
        stm: &PdfStream,
        obj_ref: Option<ObjRef>,
        max_bytes: usize,
    ) -> Result<Vec<u8>> {
        let raw = self.raw_stream_bytes(stm, obj_ref);
        let mut lim = self.limits.clone();
        lim.max_stream_decode_bytes = lim.max_stream_decode_bytes.min(max_bytes);
        let needs_resolve = stm.dict.get("Filter").is_some_and(|o| o.as_ref().is_some())
            || stm.dict.get("DecodeParms").is_some_and(|o| {
                o.as_ref().is_some()
                    || o.as_array()
                        .is_some_and(|a| a.iter().any(|x| x.as_ref().is_some()))
            });
        if needs_resolve {
            let rdict = self.resolve_stream_filter_dict(&stm.dict);
            decode_stream_bytes(&raw, &rdict, &lim)
        } else {
            decode_stream_bytes(&raw, &stm.dict, &lim)
        }
    }

    /// Initialize page access: uses fast O(1) lazy `/Pages` tree lookup for large documents
    /// (`declared_count > 64`, e.g. `pergamino` 1k pages or `infinito` 1M pages) and eager
    /// traversal for small/malformed PDFs (`<= 64` pages).
    fn init_pages(&mut self) -> Result<()> {
        let catalog = self.catalog()?;
        let Some(pages_obj) = catalog.dict_get("Pages") else {
            return Ok(());
        };
        let root_ref = pages_obj.as_ref();
        let root_pages = self.resolve(pages_obj)?;
        let Some(root_dict) = root_pages.as_dict().cloned() else {
            return Ok(());
        };
        let declared_count = root_dict
            .get("Count")
            .and_then(|o| self.resolve(o).ok())
            .and_then(|o| o.as_int())
            .unwrap_or(0);
        let has_nonempty_kids = root_dict
            .get("Kids")
            .and_then(|o| self.resolve(o).ok())
            .and_then(|o| o.as_array().map(|a| !a.is_empty()))
            .unwrap_or(false);
        if declared_count > 64
            && (declared_count as usize) <= self.limits.max_pages
            && has_nonempty_kids
        {
            self.lazy_pages = Some(LazyPages {
                root_ref,
                root_dict,
                total_count: declared_count as usize,
                cache: Mutex::new(HashMap::new()),
                checkpoints: Mutex::new(Vec::new()),
            });
            return Ok(());
        }
        self.index_pages()
    }

    /// Count-guided lazy lookup in `/Pages` tree with sparse checkpoints for deep degenerate
    /// trees (`infinito`) and O(log N) descent for balanced trees (`pergamino`).
    fn get_lazy_page(&self, lazy: &LazyPages, target_idx: usize) -> Result<Arc<PageEntry>> {
        {
            let cache = lazy.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = cache.get(&target_idx) {
                return Ok(Arc::clone(entry));
            }
        }

        match self.get_lazy_page_inner(lazy, target_idx, true) {
            Err(PdfError::InvalidPage(_)) => self.get_lazy_page_inner(lazy, target_idx, false),
            res => res,
        }
    }

    fn get_lazy_page_inner(
        &self,
        lazy: &LazyPages,
        target_idx: usize,
        use_checkpoints: bool,
    ) -> Result<Arc<PageEntry>> {
        let empty_attrs = || InheritedPageAttrs {
            media_box: None,
            crop_box: None,
            rotate: 0,
            resources: Arc::new(Dict::new()),
        };

        // Start from the tightest containing checkpoint [start, end) covering target_idx (or root).
        let (mut cur_idx, start_ref, start_dict, start_attrs) = if use_checkpoints {
            let cps = lazy.checkpoints.lock().unwrap_or_else(|e| e.into_inner());
            let pos = cps.partition_point(|(s, _, _, _)| *s <= target_idx);
            let best = cps[..pos]
                .iter()
                .filter(|(s, e, _, _)| *s <= target_idx && target_idx < *e)
                .min_by_key(|(s, e, _, _)| (e - s, std::cmp::Reverse(*s)));
            if let Some(&(cp_idx, _, cp_ref, ref cp_attrs)) = best {
                if let Ok(obj) = self.get_object(cp_ref) {
                    if let Some(d) = obj.as_dict().cloned() {
                        (cp_idx, Some(cp_ref), d, cp_attrs.clone())
                    } else {
                        (0, lazy.root_ref, lazy.root_dict.clone(), empty_attrs())
                    }
                } else {
                    (0, lazy.root_ref, lazy.root_dict.clone(), empty_attrs())
                }
            } else {
                (0, lazy.root_ref, lazy.root_dict.clone(), empty_attrs())
            }
        } else {
            (0, lazy.root_ref, lazy.root_dict.clone(), empty_attrs())
        };

        let mut stack: Vec<(Option<ObjRef>, Dict, InheritedPageAttrs)> =
            vec![(start_ref, start_dict, start_attrs)];
        let mut visited: HashSet<ObjRef> = HashSet::new();
        if let Some(r) = start_ref {
            visited.insert(r);
        }
        let mut last_cp_idx = cur_idx;
        let max_steps = self.limits.max_pages.saturating_mul(2).max(200_000);
        let mut steps = 0usize;

        while let Some((node_ref, dict, inherited)) = stack.pop() {
            steps += 1;
            if steps > max_steps {
                return Err(PdfError::LimitExceeded("lazy page tree walk"));
            }

            let media_box = dict
                .get("MediaBox")
                .and_then(|o| self.resolve_rect(o))
                .or(inherited.media_box);
            let crop_box = dict
                .get("CropBox")
                .and_then(|o| self.resolve_rect(o))
                .or(inherited.crop_box);
            let rotate = dict
                .get("Rotate")
                .and_then(|o| self.resolve(o).ok())
                .and_then(|o| o.as_int())
                .map(|r| ((r % 360 + 360) % 360) as i32)
                .unwrap_or(inherited.rotate);
            let resources = if let Some(res_obj) = dict.get("Resources") {
                if let Ok(resolved_res) = self.resolve(res_obj) {
                    if let Some(res_dict) = resolved_res.as_dict() {
                        let mut merged = (*inherited.resources).clone();
                        merge_resources(&mut merged, res_dict);
                        Arc::new(merged)
                    } else {
                        Arc::clone(&inherited.resources)
                    }
                } else {
                    Arc::clone(&inherited.resources)
                }
            } else {
                Arc::clone(&inherited.resources)
            };

            let node_type = dict.get("Type").and_then(|o| o.as_name()).unwrap_or("");
            let has_kids = dict.contains_key("Kids");

            if node_type == "Page" || (!has_kids && node_type != "Pages") {
                if cur_idx == target_idx {
                    let mb = media_box.unwrap_or([0.0, 0.0, 612.0, 792.0]);
                    let cb = crop_box.unwrap_or(mb);
                    let user_unit = dict
                        .get("UserUnit")
                        .and_then(|o| self.resolve(o).ok())
                        .and_then(|o| o.as_f64())
                        .filter(|&u| u > 0.0 && u.is_finite())
                        .unwrap_or(1.0);
                    let entry = Arc::new(PageEntry {
                        obj_ref: node_ref,
                        dict,
                        media_box: mb,
                        crop_box: cb,
                        rotate,
                        user_unit,
                        resources: (*resources).clone(),
                    });
                    let mut cache = lazy.cache.lock().unwrap_or_else(|e| e.into_inner());
                    if cache.len() >= 512 {
                        cache.clear();
                    }
                    cache.insert(target_idx, Arc::clone(&entry));
                    return Ok(entry);
                }
                cur_idx += 1;
                continue;
            }

            let parent_count = dict
                .get("Count")
                .and_then(|o| self.resolve(o).ok())
                .and_then(|o| o.as_int())
                .filter(|&c| c > 0)
                .map(|c| c as usize);

            // Record sparse checkpoints with explicit [start, end) bounds every 512 pages.
            if use_checkpoints {
                if let (Some(r), Some(cnt)) = (node_ref, parent_count) {
                    if cnt > 0 && cur_idx > 0 && cur_idx >= last_cp_idx + 512 {
                        last_cp_idx = cur_idx;
                        let end_idx = cur_idx.saturating_add(cnt);
                        let mut cps = lazy.checkpoints.lock().unwrap_or_else(|e| e.into_inner());
                        let pos = cps.partition_point(|(s, e, _, _)| (*s, *e) < (cur_idx, end_idx));
                        if cps
                            .get(pos)
                            .map_or(true, |(s, e, _, _)| (*s, *e) != (cur_idx, end_idx))
                            && cps.len() < 4096
                        {
                            cps.insert(
                                pos,
                                (
                                    cur_idx,
                                    end_idx,
                                    r,
                                    InheritedPageAttrs {
                                        media_box: inherited.media_box,
                                        crop_box: inherited.crop_box,
                                        rotate: inherited.rotate,
                                        resources: Arc::clone(&inherited.resources),
                                    },
                                ),
                            );
                        }
                    }
                }
            }

            let next_attrs = InheritedPageAttrs {
                media_box,
                crop_box,
                rotate,
                resources,
            };

            if let Some(kids_obj) = dict.get("Kids") {
                if let Ok(kids_res) = self.resolve(kids_obj) {
                    if let Some(kids) = kids_res.as_array() {
                        // Fast O(1)-per-level skip for deep right-leaning degenerate `/Pages` chains
                        // (e.g. `Kids [leaf_page next_pages]`): check `kids[1]` first and advance
                        // directly through consecutive plain `/Pages` nodes without resolving `kids[0]`
                        // or allocating `HashMap`s when no inherited attributes are overridden.
                        if kids.len() == 2 && cur_idx < target_idx {
                            if let (Some(p_cnt), Some(k1_ref)) = (parent_count, kids[1].as_ref()) {
                                if let Some((mut cur_ref, mut cur_cnt)) =
                                    self.fast_peek_plain_pages_child(k1_ref)
                                {
                                    if cur_cnt < p_cnt && cur_idx + (p_cnt - cur_cnt) <= target_idx
                                    {
                                        cur_idx += p_cnt - cur_cnt;
                                        visited.insert(cur_ref);
                                        // Tight zero-alloc loop along consecutive plain `/Pages` links.
                                        while cur_idx < target_idx && steps < max_steps {
                                            steps += 1;
                                            if use_checkpoints
                                                && cur_cnt > 0
                                                && cur_idx > 0
                                                && cur_idx >= last_cp_idx + 512
                                            {
                                                last_cp_idx = cur_idx;
                                                let end_idx = cur_idx.saturating_add(cur_cnt);
                                                let mut cps = lazy
                                                    .checkpoints
                                                    .lock()
                                                    .unwrap_or_else(|e| e.into_inner());
                                                let pos = cps.partition_point(|(s, e, _, _)| {
                                                    (*s, *e) < (cur_idx, end_idx)
                                                });
                                                if cps
                                                    .get(pos)
                                                    .map_or(true, |(s, e, _, _)| {
                                                        (*s, *e) != (cur_idx, end_idx)
                                                    })
                                                    && cps.len() < 4096
                                                {
                                                    cps.insert(
                                                        pos,
                                                        (
                                                            cur_idx,
                                                            end_idx,
                                                            cur_ref,
                                                            next_attrs.clone(),
                                                        ),
                                                    );
                                                }
                                            }
                                            let Some((next_k1, next_cnt)) =
                                                self.fast_advance_plain_pages(cur_ref)
                                            else {
                                                break;
                                            };
                                            if next_cnt >= cur_cnt {
                                                break;
                                            }
                                            let skip = cur_cnt - next_cnt;
                                            if cur_idx + skip > target_idx {
                                                break;
                                            }
                                            if !visited.insert(next_k1) {
                                                break;
                                            }
                                            cur_idx += skip;
                                            cur_ref = next_k1;
                                            cur_cnt = next_cnt;
                                        }
                                        if let Ok(obj) = self.get_object(cur_ref) {
                                            if let Some(d) = obj.as_dict().cloned() {
                                                stack.push((Some(cur_ref), d, next_attrs));
                                                continue;
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        // Scan kids left-to-right, skipping entire subtrees whose /Count <= target - cur_idx.
                        let mut to_visit: Vec<(Option<ObjRef>, Dict)> = Vec::new();
                        for kid in kids {
                            let kid_ref = kid.as_ref();
                            if let Some(r) = kid_ref {
                                if !visited.insert(r) {
                                    continue;
                                }
                            }
                            let Ok(kid_obj) = self.resolve(kid) else {
                                continue;
                            };
                            let Some(kid_dict) = kid_obj.as_dict().cloned() else {
                                continue;
                            };
                            let kt = kid_dict.get("Type").and_then(|o| o.as_name()).unwrap_or("");
                            let k_has_kids = kid_dict.contains_key("Kids");
                            if kt == "Page" || (!k_has_kids && kt != "Pages") {
                                if cur_idx == target_idx {
                                    to_visit.push((kid_ref, kid_dict));
                                    break;
                                }
                                cur_idx += 1;
                            } else {
                                let sub_count = kid_dict
                                    .get("Count")
                                    .and_then(|o| self.resolve(o).ok())
                                    .and_then(|o| o.as_int())
                                    .unwrap_or(-1);
                                if sub_count >= 0 && cur_idx + (sub_count as usize) <= target_idx {
                                    cur_idx += sub_count as usize;
                                    continue;
                                }
                                to_visit.push((kid_ref, kid_dict));
                                if sub_count >= 0 && cur_idx + (sub_count as usize) > target_idx {
                                    break;
                                }
                            }
                        }
                        for (kr, kd) in to_visit.into_iter().rev() {
                            stack.push((kr, kd, next_attrs.clone()));
                        }
                    }
                }
            }
        }

        Err(PdfError::InvalidPage(target_idx))
    }

    /// Zero-alloc peek into an object (compressed or direct) to check whether it is a plain
    /// `/Type /Pages` node with NO inherited attribute overrides (`/MediaBox`, `/CropBox`,
    /// `/Rotate`, `/Resources`) and return `(obj_ref, count)`.
    fn fast_peek_plain_pages_child(&self, r: ObjRef) -> Option<(ObjRef, usize)> {
        let (_, cnt) = self.fast_scan_plain_pages_dict(r)?;
        Some((r, cnt))
    }

    /// Given a plain `/Pages` node `r` with `/Kids [k0 k1]` and no inherited attribute overrides,
    /// peek `k1` and return `(k1, k1_count)` if `k1` is also a plain `/Pages` node.
    fn fast_advance_plain_pages(&self, r: ObjRef) -> Option<(ObjRef, usize)> {
        let (k1_opt, _) = self.fast_scan_plain_pages_dict(r)?;
        let k1 = k1_opt?;
        let (_, k1_cnt) = self.fast_scan_plain_pages_dict(k1)?;
        Some((k1, k1_cnt))
    }

    /// Scan a raw `/Pages` dictionary slice without allocating a `HashMap`.
    /// Returns `Some((second_kid_ref, count))` ONLY when the object is a direct
    /// `/Type /Pages` dictionary containing NO `/MediaBox`, `/CropBox`, `/Rotate`, or `/Resources`.
    fn fast_scan_plain_pages_dict(&self, r: ObjRef) -> Option<PlainPages> {
        let entry = *self.xref.entries.get(&r.num)?;
        match entry {
            XrefEntry::Compressed { obj_stm, index } => {
                self.fast_scan_objstm_pages(obj_stm, index)
            }
            XrefEntry::InUse { offset, .. } => {
                let start = offset as usize;
                if start >= self.data.len() {
                    return None;
                }
                if let Some(mem) = self.data.as_memory() {
                    let end = (start + 512).min(mem.len());
                    let slice = &mem[start..end];
                    let dpos = slice.windows(2).position(|w| w == b"<<")?;
                    parse_plain_pages_slice(&slice[dpos..])
                } else {
                    let win = self.data.read_range(start, 512);
                    let dpos = win.windows(2).position(|w| w == b"<<")?;
                    parse_plain_pages_slice(&win[dpos..])
                }
            }
            XrefEntry::Free => None,
        }
    }

    fn fast_scan_objstm_pages(&self, stream: u32, index: usize) -> Option<PlainPages> {
        let remaining = {
            let cache = self.objstm_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entries) = cache.page_indexes.get(&stream) {
                let pos = entries.binary_search_by_key(&index, |&(i, _)| i).ok()?;
                return Some(entries[pos].1);
            }
            (OBJSTM_PAGE_INDEX_BYTES - cache.page_index_bytes)
                .checked_sub(std::mem::size_of::<(u32, ObjStmPageIndex)>())
        };
        let stm = self.get_cached_objstm(stream).ok()??;
        let result = parse_plain_pages_slice(stm.object_bytes(index)?);
        if remaining.is_some_and(|bytes| {
            stm.offsets.len() <= bytes / std::mem::size_of::<(usize, PlainPages)>()
        }) && stm.offsets.windows(2).all(|pair| pair[0] < pair[1])
        {
            // Deep page trees can jump between object streams. Keep the page metadata
            // after the much larger decoded streams have been evicted.
            let entries = (0..stm.offsets.len())
                .filter_map(|i| Some((i, parse_plain_pages_slice(stm.object_bytes(i)?)?)))
                .collect();
            let mut cache = self.objstm_cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.index_pages(stream, entries);
        }
        result
    }

    /// Iterative traversal of the `/Pages` tree (safe against cycles and extreme depth).
    fn index_pages(&mut self) -> Result<()> {
        let catalog = self.catalog()?;
        let Some(pages_obj) = catalog.dict_get("Pages") else {
            return Ok(());
        };
        let root_ref = pages_obj.as_ref();
        let root_pages = self.resolve(pages_obj)?;
        let Some(root_dict) = root_pages.as_dict().cloned() else {
            return Ok(());
        };

        struct Frame {
            obj_ref: Option<ObjRef>,
            dict: Dict,
            media_box: Option<[f64; 4]>,
            crop_box: Option<[f64; 4]>,
            rotate: i32,
            resources: Dict,
        }

        let mut stack = vec![Frame {
            obj_ref: root_ref,
            dict: root_dict,
            media_box: None,
            crop_box: None,
            rotate: 0,
            resources: Dict::new(),
        }];
        let mut visited: HashSet<ObjRef> = HashSet::new();
        if let Some(r) = root_ref {
            visited.insert(r);
        }

        while let Some(frame) = stack.pop() {
            let media_box = frame
                .dict
                .get("MediaBox")
                .and_then(|o| self.resolve_rect(o))
                .or(frame.media_box);
            let crop_box = frame
                .dict
                .get("CropBox")
                .and_then(|o| self.resolve_rect(o))
                .or(frame.crop_box);
            let rotate = frame
                .dict
                .get("Rotate")
                .and_then(|o| self.resolve(o).ok())
                .and_then(|o| o.as_int())
                .map(|r| ((r % 360 + 360) % 360) as i32)
                .unwrap_or(frame.rotate);

            let mut resources = frame.resources.clone();
            if let Some(res_obj) = frame.dict.get("Resources") {
                if let Ok(resolved_res) = self.resolve(res_obj) {
                    if let Some(res_dict) = resolved_res.as_dict() {
                        merge_resources(&mut resources, res_dict);
                    }
                }
            }

            let node_type = frame.dict.get("Type").and_then(|o| o.as_name()).unwrap_or("");
            let has_kids = frame.dict.contains_key("Kids");

            if node_type == "Page" || (!has_kids && node_type != "Pages") {
                let mb = media_box.unwrap_or([0.0, 0.0, 612.0, 792.0]);
                let cb = crop_box.unwrap_or(mb);
                let user_unit = frame
                    .dict
                    .get("UserUnit")
                    .and_then(|o| self.resolve(o).ok())
                    .and_then(|o| o.as_f64())
                    .filter(|&u| u > 0.0 && u.is_finite())
                    .unwrap_or(1.0);
                self.pages.push(Arc::new(PageEntry {
                    obj_ref: frame.obj_ref,
                    dict: frame.dict,
                    media_box: mb,
                    crop_box: cb,
                    rotate,
                    user_unit,
                    resources,
                }));
                if self.pages.len() > self.limits.max_pages {
                    return Err(PdfError::LimitExceeded("page count"));
                }
            } else if let Some(kids_obj) = frame.dict.get("Kids") {
                if let Ok(kids_res) = self.resolve(kids_obj) {
                    if let Some(kids) = kids_res.as_array() {
                        // Push in reverse so first kid is popped first.
                        for kid in kids.iter().rev() {
                            let kid_ref = kid.as_ref();
                            if let Some(r) = kid_ref {
                                if !visited.insert(r) {
                                    continue; // Cycle detected and skipped safely.
                                }
                            }
                            if let Ok(kid_obj) = self.resolve(kid) {
                                if let Some(kid_dict) = kid_obj.as_dict().cloned() {
                                    stack.push(Frame {
                                        obj_ref: kid_ref,
                                        dict: kid_dict,
                                        media_box,
                                        crop_box,
                                        rotate,
                                        resources: resources.clone(),
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// Render a page fitted so its longest side equals `max_side` pixels.
    /// Returns `(pixmap, (w_pt, h_pt))`.
    pub fn render_page_fit(&self, page_idx: usize, max_side: u32) -> Result<(Pixmap, (f64, f64))> {
        let entry = self.page_info(page_idx)?;
        let (w_pt, h_pt) = entry.size_pt();
        let (w_px, h_px) = fit_dimensions(w_pt, h_pt, max_side);
        let pix = self.render_page_size(page_idx, w_px, h_px, 0)?;
        Ok((pix, (w_pt, h_pt)))
    }

    /// Render a page to explicit pixel dimensions with an extra UI rotation (0, 90, 180, 270).
    pub fn render_page_size(
        &self,
        page_idx: usize,
        width: u32,
        height: u32,
        extra_rotate_deg: i32,
    ) -> Result<Pixmap> {
        let entry = self.page_info(page_idx)?;
        if (width as u64) * (height as u64) > self.limits.max_image_pixels {
            return Err(PdfError::LimitExceeded("render output pixel count"));
        }
        let mut session = self.render_cache.lock().unwrap_or_else(|e| e.into_inner());
        render_page_internal(self, &entry, width, height, extra_rotate_deg, &mut session)
    }

    /// Extract reading-order Unicode text and normalized character bounding boxes for `page_idx`.
    pub fn extract_page_text(&self, page_idx: usize) -> Result<crate::text::PageText> {
        let entry = self.page_info(page_idx)?;
        let mut session = self.render_cache.lock().unwrap_or_else(|e| e.into_inner());
        extract_page_text_internal(self, &entry, &mut session)
    }

    pub fn max_obj_num(&self) -> u32 {
        self.xref.entries.max_key()
    }

    /// Evaluate whether an optional content object (`/OCG` or `/OCMD`) is visible.
    pub fn is_oc_visible(&self, obj: &PdfObject) -> bool {
        let mut seen = HashSet::new();
        self.eval_oc_visible(obj, &mut seen, 0)
    }

    fn eval_oc_visible(&self, obj: &PdfObject, seen: &mut HashSet<ObjRef>, depth: usize) -> bool {
        if depth > self.limits.max_recursion_depth {
            return true;
        }
        let obj_ref = obj.as_ref();
        if let Some(r) = obj_ref {
            if !seen.insert(r) {
                return true;
            }
        }
        let Ok(resolved) = self.resolve(obj) else {
            return true;
        };
        let Some(dict) = resolved.as_dict() else {
            return true;
        };
        let oc_type = dict.get("Type").and_then(|o| o.as_name()).unwrap_or("");
        if oc_type == "OCG" {
            if let Some(r) = obj_ref {
                return self.ocg_states.get(&r).copied().unwrap_or(true);
            }
            return true;
        }
        if oc_type == "OCMD" {
            // ISO 32000 §8.11.2.2.2: /VE (Visibility Expression) takes precedence over /P and /OCGs.
            if let Some(ve_obj) = dict.get("VE") {
                let mut memo = HashMap::new();
                let mut steps = 0usize;
                return self.eval_oc_ve(ve_obj, &mut memo, &mut steps, depth + 1);
            }
            let policy = dict.get("P").and_then(|o| o.as_name()).unwrap_or("AnyOn");
            let Some(ocgs_obj) = dict.get("OCGs") else {
                return true;
            };
            let list: Vec<PdfObject> = match self.resolve(ocgs_obj) {
                Ok(PdfObject::Array(a)) => a,
                Ok(_) => vec![ocgs_obj.clone()],
                Err(_) => return true,
            };
            let mut states = Vec::with_capacity(list.len());
            for item in &list {
                if matches!(item, PdfObject::Null) {
                    continue;
                }
                states.push(self.eval_oc_visible(item, seen, depth + 1));
            }
            if states.is_empty() {
                return true;
            }
            return match policy {
                "AllOn" => states.iter().all(|&s| s),
                "AnyOff" => states.iter().any(|&s| !s),
                "AllOff" => states.iter().all(|&s| !s),
                _ => states.iter().any(|&s| s), // AnyOn
            };
        }
        true
    }

    fn eval_oc_ve(
        &self,
        obj: &PdfObject,
        memo: &mut HashMap<ObjRef, bool>,
        steps: &mut usize,
        depth: usize,
    ) -> bool {
        *steps += 1;
        if *steps > 10_000 || depth > self.limits.max_recursion_depth {
            return true;
        }
        let obj_ref = obj.as_ref();
        if let Some(r) = obj_ref {
            if let Some(&cached) = memo.get(&r) {
                return cached;
            }
            // Insert temporary sentinel to break cycles safely.
            memo.insert(r, true);
        }
        let Ok(resolved) = self.resolve(obj) else {
            return true;
        };
        let res = match resolved {
            PdfObject::Array(arr) => {
                if arr.is_empty() {
                    true
                } else {
                    match arr[0].as_name().unwrap_or("") {
                        "Not" => arr
                            .get(1)
                            .map(|a| !self.eval_oc_ve(a, memo, steps, depth + 1))
                            .unwrap_or(true),
                        "And" => arr[1..]
                            .iter()
                            .all(|a| self.eval_oc_ve(a, memo, steps, depth + 1)),
                        "Or" => arr[1..]
                            .iter()
                            .any(|a| self.eval_oc_ve(a, memo, steps, depth + 1)),
                        _ => true,
                    }
                }
            }
            PdfObject::Dict(ref d) => {
                let oc_type = d.get("Type").and_then(|o| o.as_name()).unwrap_or("");
                if oc_type == "OCG" || obj_ref.map_or(false, |r| self.ocg_states.contains_key(&r)) {
                    obj_ref
                        .and_then(|r| self.ocg_states.get(&r).copied())
                        .unwrap_or(true)
                } else {
                    true
                }
            }
            _ => true,
        };
        if let Some(r) = obj_ref {
            memo.insert(r, res);
        }
        res
    }

    fn load_ocg_states(&mut self) {
        let Ok(catalog) = self.catalog() else {
            return;
        };
        let Some(oc_props_obj) = catalog.dict_get("OCProperties") else {
            return;
        };
        let Ok(oc_props) = self.resolve(oc_props_obj) else {
            return;
        };
        let mut all_ocgs: Vec<ObjRef> = Vec::new();
        if let Some(ocgs_obj) = oc_props.dict_get("OCGs") {
            if let Ok(PdfObject::Array(arr)) = self.resolve(ocgs_obj) {
                for item in arr {
                    if let Some(r) = item.as_ref() {
                        all_ocgs.push(r);
                    }
                }
            }
        }
        let Some(d_obj) = oc_props.dict_get("D") else {
            return;
        };
        let Ok(d) = self.resolve(d_obj) else {
            return;
        };
        let base_on = d.dict_get("BaseState").and_then(|o| o.as_name()) != Some("OFF");
        for r in all_ocgs {
            self.ocg_states.insert(r, base_on);
        }
        if let Some(on_obj) = d.dict_get("ON") {
            if let Ok(PdfObject::Array(arr)) = self.resolve(on_obj) {
                for item in arr {
                    if let Some(r) = item.as_ref() {
                        self.ocg_states.insert(r, true);
                    }
                }
            }
        }
        if let Some(off_obj) = d.dict_get("OFF") {
            if let Ok(PdfObject::Array(arr)) = self.resolve(off_obj) {
                for item in arr {
                    if let Some(r) = item.as_ref() {
                        self.ocg_states.insert(r, false);
                    }
                }
            }
        }
    }
}

fn read_raw_object_from_data(
    data: &PdfData,
    xref: &XrefTable,
    obj_ref: ObjRef,
    limits: &Limits,
) -> Result<PdfObject> {
    if let Some(mem) = data.as_memory() {
        return read_raw_object(mem, xref, obj_ref, limits, None);
    }
    let Some(&XrefEntry::InUse { offset, .. }) = xref.entries.get(&obj_ref.num) else {
        return Ok(PdfObject::Null);
    };
    let win = data.read_range(offset as usize, 8192);
    let mut lex = Lexer::new(&win, 0, limits);
    let _ = lex.read_token()?;
    let _ = lex.read_token()?;
    let kw = lex.read_token()?;
    if !matches!(kw, Some(Token::Keyword(ref s)) if s == "obj") {
        return Ok(PdfObject::Null);
    }
    lex.parse_indirect_object_body(None)
}

fn read_raw_object(
    data: &[u8],
    xref: &XrefTable,
    obj_ref: ObjRef,
    limits: &Limits,
    _sec: Option<&SecurityHandler>,
) -> Result<PdfObject> {
    let Some(&XrefEntry::InUse { offset, .. }) = xref.entries.get(&obj_ref.num) else {
        return Ok(PdfObject::Null);
    };
    let mut lex = Lexer::new(data, offset as usize, limits);
    let _ = lex.read_token()?;
    let _ = lex.read_token()?;
    let kw = lex.read_token()?;
    if !matches!(kw, Some(Token::Keyword(ref s)) if s == "obj") {
        return Ok(PdfObject::Null);
    }
    lex.parse_indirect_object_body(None)
}

fn decrypt_object_strings(obj: &mut PdfObject, obj_ref: ObjRef, sec: &SecurityHandler) {
    match obj {
        PdfObject::Str(ref mut s) => {
            *s = sec.decrypt_string(obj_ref, s);
        }
        PdfObject::Array(ref mut arr) => {
            for item in arr.iter_mut() {
                decrypt_object_strings(item, obj_ref, sec);
            }
        }
        PdfObject::Dict(ref mut dict) => {
            for val in dict.values_mut() {
                decrypt_object_strings(val, obj_ref, sec);
            }
        }
        PdfObject::Stream(ref mut stm) => {
            for val in stm.dict.values_mut() {
                decrypt_object_strings(val, obj_ref, sec);
            }
        }
        _ => {}
    }
}

fn merge_resources(base: &mut Dict, child: &Dict) {
    for (k, v) in child {
        if let (Some(PdfObject::Dict(existing)), PdfObject::Dict(incoming)) = (base.get_mut(k), v) {
            for (sk, sv) in incoming {
                existing.insert(sk.clone(), sv.clone());
            }
        } else {
            base.insert(k.clone(), v.clone());
        }
    }
}

/// Zero-alloc scanner for a plain `/Type /Pages` dictionary byte slice.
/// Returns `Some((second_kid_ref_if_two_kids, count))` ONLY when the dictionary
/// has `/Type /Pages`, an integer `/Count`, direct `/Kids [r0 r1]`, and NO inherited attribute
/// keys (`/MediaBox`, `/CropBox`, `/Rotate`, `/Resources`). Returns `None` on anything unusual
/// so callers fall back to full `Lexer::parse_object`.
fn parse_plain_pages_slice(bytes: &[u8]) -> Option<PlainPages> {
    let mut p = 0usize;
    let len = bytes.len();
    while p < len && matches!(bytes[p], b' ' | b'\t' | b'\r' | b'\n' | 0x0C | 0x00) {
        p += 1;
    }
    if p + 1 >= len || bytes[p] != b'<' || bytes[p + 1] != b'<' {
        return None;
    }
    p += 2;

    let mut is_pages = false;
    let mut count: Option<usize> = None;
    let mut second_kid: Option<ObjRef> = None;

    let skip_ws = |b: &[u8], i: &mut usize| {
        while *i < b.len() {
            match b[*i] {
                b' ' | b'\t' | b'\r' | b'\n' | 0x0C | 0x00 => *i += 1,
                b'%' => {
                    while *i < b.len() && b[*i] != b'\n' && b[*i] != b'\r' {
                        *i += 1;
                    }
                }
                _ => break,
            }
        }
    };
    fn read_name<'a>(b: &'a [u8], i: &mut usize) -> Option<&'a [u8]> {
        if *i >= b.len() || b[*i] != b'/' {
            return None;
        }
        *i += 1;
        let s = *i;
        while *i < b.len()
            && !matches!(
                b[*i],
                b' ' | b'\t'
                    | b'\r'
                    | b'\n'
                    | 0x0C
                    | 0x00
                    | b'('
                    | b')'
                    | b'<'
                    | b'>'
                    | b'['
                    | b']'
                    | b'{'
                    | b'}'
                    | b'/'
                    | b'%'
            )
        {
            if b[*i] == b'#' {
                return None; // Hex-escaped name: fall back to full lexer.
            }
            *i += 1;
        }
        Some(&b[s..*i])
    }
    let read_uint = |b: &[u8], i: &mut usize| -> Option<u64> {
        skip_ws(b, i);
        let s = *i;
        let mut v = 0u64;
        while *i < b.len() && b[*i].is_ascii_digit() {
            v = v.checked_mul(10)?.checked_add((b[*i] - b'0') as u64)?;
            *i += 1;
        }
        if *i == s { None } else { Some(v) }
    };

    while p < len {
        skip_ws(bytes, &mut p);
        if p + 1 < len && bytes[p] == b'>' && bytes[p + 1] == b'>' {
            break;
        }
        let key = read_name(bytes, &mut p)?;
        skip_ws(bytes, &mut p);
        match key {
            b"MediaBox" | b"CropBox" | b"Rotate" | b"Resources" => {
                // Inherited attribute present: bail out to full dict parser.
                return None;
            }
            b"Type" => {
                let v = read_name(bytes, &mut p)?;
                if v != b"Pages" {
                    return None;
                }
                is_pages = true;
            }
            b"Count" => {
                let c = read_uint(bytes, &mut p)?;
                // Make sure it's not an indirect ref (`12 0 R`).
                let save = p;
                skip_ws(bytes, &mut p);
                if p < len && bytes[p].is_ascii_digit() {
                    return None;
                }
                p = save;
                count = Some(c as usize);
            }
            b"Kids" => {
                if p >= len || bytes[p] != b'[' {
                    return None;
                }
                p += 1;
                let mut refs: [Option<ObjRef>; 3] = [None, None, None];
                let mut n_refs = 0usize;
                loop {
                    skip_ws(bytes, &mut p);
                    if p >= len {
                        return None;
                    }
                    if bytes[p] == b']' {
                        p += 1;
                        break;
                    }
                    if n_refs >= 2 {
                        // More than 2 kids: skip to end of array.
                        while p < len && bytes[p] != b']' {
                            p += 1;
                        }
                        if p < len {
                            p += 1;
                        }
                        n_refs = 3;
                        break;
                    }
                    let num = read_uint(bytes, &mut p)?;
                    let gen = read_uint(bytes, &mut p)?;
                    skip_ws(bytes, &mut p);
                    if p >= len || bytes[p] != b'R' {
                        return None;
                    }
                    p += 1;
                    refs[n_refs] = Some(ObjRef::new(num as u32, gen as u16));
                    n_refs += 1;
                }
                if n_refs == 2 {
                    second_kid = refs[1];
                }
            }
            b"Parent" => {
                // Skip indirect ref `N G R`
                let _ = read_uint(bytes, &mut p)?;
                let _ = read_uint(bytes, &mut p)?;
                skip_ws(bytes, &mut p);
                if p >= len || bytes[p] != b'R' {
                    return None;
                }
                p += 1;
            }
            _ => {
                // Unknown extra key: fall back to full parser to stay 100% safe.
                return None;
            }
        }
    }

    if is_pages {
        Some((second_kid, count?))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compressed_page_index_survives_decoded_stream_eviction() {
        let doc = Document::from_bytes(Arc::new(crate::build_simple_pdf(100.0, 100.0, b"")))
            .unwrap();
        let first = b"<< /Type /Pages /Kids [11 0 R 12 0 R] /Count 3 >>";
        let second = b"<< /Type /Pages /Kids [13 0 R] /Count 1 >>";
        let inherited = b"<< /Type /Pages /Kids [14 0 R] /Count 1 /Rotate 90 >>";
        let raw = [first.as_slice(), second.as_slice(), inherited.as_slice()].concat();
        let stm = Arc::new(CachedObjStm {
            raw,
            first: 0,
            offsets: vec![0, first.len(), first.len() + second.len()],
        });
        let stream = 100;
        doc.objstm_cache.lock().unwrap().map.insert(stream, stm);

        assert_eq!(
            doc.fast_scan_objstm_pages(stream, 0),
            Some((Some(ObjRef::new(12, 0)), 3))
        );
        doc.objstm_cache.lock().unwrap().map.clear();
        assert_eq!(doc.fast_scan_objstm_pages(stream, 1), Some((None, 1)));
        assert_eq!(doc.fast_scan_objstm_pages(stream, 2), None);
    }
}
