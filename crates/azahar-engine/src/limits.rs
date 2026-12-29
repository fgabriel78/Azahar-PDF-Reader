use std::fmt;

/// Defensive limits protecting the engine against hostile or malformed PDFs.
#[derive(Debug, Clone)]
pub struct Limits {
    pub max_recursion_depth: usize,
    pub max_gstate_depth: usize,
    pub max_stream_decode_bytes: usize,
    pub max_image_pixels: u64,
    pub max_ps_ops: usize,
    pub max_ps_stack: usize,
    pub max_objects: usize,
    pub max_pages: usize,
    pub max_name_len: usize,
    pub max_string_len: usize,
    pub max_dash_segments: usize,
    pub max_path_points: usize,
    pub max_content_ops: usize,
    pub max_xref_chain: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_recursion_depth: 64,
            max_gstate_depth: 100_000,
            max_stream_decode_bytes: 512 * 1024 * 1024, // 512 MiB
            max_image_pixels: 256_000_000,
            max_ps_ops: 5_000_000,
            max_ps_stack: 1024,
            max_objects: 5_000_000,
            max_pages: 2_000_000,
            max_name_len: 16 * 1024,
            max_string_len: 64 * 1024 * 1024,
            max_dash_segments: 250_000,
            max_path_points: 16_000_000,
            max_content_ops: 10_000_000,
            max_xref_chain: 1024,
        }
    }
}

#[derive(Debug)]
pub enum PdfError {
    Io(std::io::Error),
    InvalidHeader,
    MissingXref,
    InvalidXref(String),
    Syntax(String),
    LimitExceeded(&'static str),
    UnsupportedFilter(String),
    FilterError(String),
    Encrypted(String),
    InvalidPage(usize),
    InvalidObject(String),
    FunctionError(String),
    RenderError(String),
}

impl fmt::Display for PdfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PdfError::Io(e) => write!(f, "I/O error: {e}"),
            PdfError::InvalidHeader => write!(f, "invalid PDF header"),
            PdfError::MissingXref => write!(f, "missing xref table or startxref"),
            PdfError::InvalidXref(msg) => write!(f, "invalid xref: {msg}"),
            PdfError::Syntax(msg) => write!(f, "syntax error: {msg}"),
            PdfError::LimitExceeded(what) => write!(f, "limit exceeded: {what}"),
            PdfError::UnsupportedFilter(name) => write!(f, "unsupported filter: {name}"),
            PdfError::FilterError(msg) => write!(f, "filter decode error: {msg}"),
            PdfError::Encrypted(msg) => write!(f, "encryption error: {msg}"),
            PdfError::InvalidPage(p) => write!(f, "invalid page index: {p}"),
            PdfError::InvalidObject(msg) => write!(f, "invalid object: {msg}"),
            PdfError::FunctionError(msg) => write!(f, "function evaluation error: {msg}"),
            PdfError::RenderError(msg) => write!(f, "render error: {msg}"),
        }
    }
}

impl std::error::Error for PdfError {}

impl From<std::io::Error> for PdfError {
    fn from(value: std::io::Error) -> Self {
        PdfError::Io(value)
    }
}

pub type Result<T> = std::result::Result<T, PdfError>;
