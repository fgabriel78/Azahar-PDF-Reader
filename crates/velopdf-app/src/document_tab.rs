use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui::TextureHandle;
use velopdf_engine::{Document, DocumentInfo};
use velopdf_sign::{SignatureStatus, VerifyReport};

use crate::outline::OutlineItem;
use crate::theme::ReadingMode;

pub const MAX_CACHED_TEXTURES: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LayoutMode {
    SinglePage,
    Continuous,
    TwoPage,
    TwoPageContinuous,
}

impl LayoutMode {
    pub fn is_continuous(self) -> bool {
        matches!(self, LayoutMode::Continuous | LayoutMode::TwoPageContinuous)
    }

    pub fn is_two_page(self) -> bool {
        matches!(self, LayoutMode::TwoPage | LayoutMode::TwoPageContinuous)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CacheKey {
    pub page_idx: usize,
    pub zoom_pct: u32,
    pub extra_rot: i32,
    pub reading_mode: ReadingMode,
    pub is_thumb: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigSummaryKind {
    None,
    Valid(usize),
    Modified(usize),
    Invalid,
}

pub struct DocTab {
    pub id: u64,
    pub path: Option<PathBuf>,
    pub title: String,
    pub raw_bytes: Vec<u8>,
    pub doc: Arc<Document>,
    pub doc_info: DocumentInfo,
    pub outline: Vec<OutlineItem>,
    pub page_count: usize,
    pub page_sizes_pt: Vec<(f64, f64)>,
    pub current_page: usize,
    pub page_input_buf: String,
    pub pending_scroll_to_page: Option<usize>,
    pub zoom_pct: u32,
    pub extra_rot: i32,
    pub layout_mode: LayoutMode,
    pub reading_mode: ReadingMode,
    pub hand_tool: bool,
    pub auto_scroll: bool,
    pub auto_scroll_speed: f32,
    pub verify_report: Option<VerifyReport>,
    pub last_render_ms: Option<f64>,
    pub scroll_offset_y: f32,
    pub scroll_offset_x: f32,

    pub textures: HashMap<CacheKey, TextureHandle>,
    pub lru: VecDeque<CacheKey>,
    pub pending_keys: HashMap<CacheKey, ()>,
    pub last_page_keys: HashMap<usize, CacheKey>,
}

impl DocTab {
    pub fn new(
        id: u64,
        path: Option<PathBuf>,
        title: String,
        raw_bytes: Vec<u8>,
        doc: Arc<Document>,
        outline: Vec<OutlineItem>,
        verify_report: Option<VerifyReport>,
    ) -> Self {
        let page_count = doc.page_count();
        let doc_info = doc.info();
        let page_sizes_pt = (0..page_count)
            .map(|i| {
                doc.page_info(i)
                    .ok()
                    .map(|p| p.size_pt())
                    .unwrap_or((612.0, 792.0))
            })
            .collect();

        Self {
            id,
            path,
            title,
            raw_bytes,
            doc,
            doc_info,
            outline,
            page_count,
            page_sizes_pt,
            current_page: 0,
            page_input_buf: "1".to_string(),
            pending_scroll_to_page: None,
            zoom_pct: 110,
            extra_rot: 0,
            layout_mode: LayoutMode::Continuous,
            reading_mode: ReadingMode::Day,
            hand_tool: true,
            auto_scroll: false,
            auto_scroll_speed: 65.0,
            verify_report,
            last_render_ms: None,
            scroll_offset_y: 0.0,
            scroll_offset_x: 0.0,
            textures: HashMap::new(),
            lru: VecDeque::new(),
            pending_keys: HashMap::new(),
            last_page_keys: HashMap::new(),
        }
    }

    pub fn page_size_pt(&self, page_idx: usize) -> (f64, f64) {
        let base = self
            .page_sizes_pt
            .get(page_idx)
            .copied()
            .unwrap_or((612.0, 792.0));
        if self.extra_rot == 90 || self.extra_rot == 270 {
            (base.1, base.0)
        } else {
            base
        }
    }

    pub fn page_display_size(&self, page_idx: usize, zoom_pct: u32) -> (f32, f32) {
        let (wpt, hpt) = self.page_size_pt(page_idx);
        let scale = zoom_pct as f64 / 72.0;
        ((wpt * scale).max(16.0) as f32, (hpt * scale).max(16.0) as f32)
    }

    pub fn go_to_page(&mut self, page_idx: usize) {
        if self.page_count == 0 {
            return;
        }
        let clamped = page_idx.min(self.page_count - 1);
        self.current_page = clamped;
        self.page_input_buf = (clamped + 1).to_string();
        self.pending_scroll_to_page = Some(clamped);
    }

    pub fn sync_current_page_from_scroll(&mut self, page_idx: usize) {
        if self.page_count == 0 {
            return;
        }
        let clamped = page_idx.min(self.page_count - 1);
        if self.current_page != clamped {
            self.current_page = clamped;
            self.page_input_buf = (clamped + 1).to_string();
        }
    }

    pub fn set_zoom(&mut self, zoom_pct: u32) {
        let clamped = zoom_pct.clamp(25, 400);
        if self.zoom_pct != clamped {
            self.zoom_pct = clamped;
            if self.layout_mode.is_continuous() {
                self.pending_scroll_to_page = Some(self.current_page);
            }
        }
    }

    pub fn fit_width(&mut self, avail_w: f32) {
        let avail = (avail_w - 48.0).max(160.0) as f64;
        let needed_w = if self.layout_mode.is_two_page() && self.page_count > 1 {
            let pair_start = (self.current_page / 2) * 2;
            let (w1, _) = self.page_size_pt(pair_start);
            let w2 = if pair_start + 1 < self.page_count {
                self.page_size_pt(pair_start + 1).0
            } else {
                0.0
            };
            (w1 + w2).max(1.0)
        } else {
            self.page_size_pt(self.current_page).0.max(1.0)
        };
        let extra_gap = if self.layout_mode.is_two_page() && self.page_count > 1 {
            16.0
        } else {
            0.0
        };
        let pct = ((avail - extra_gap).max(120.0) / needed_w * 72.0).round() as u32;
        self.set_zoom(pct);
    }

    pub fn fit_page(&mut self, avail_w: f32, avail_h: f32) {
        let aw = (avail_w - 48.0).max(160.0) as f64;
        let ah = (avail_h - 40.0).max(160.0) as f64;
        let (pw, ph) = if self.layout_mode.is_two_page() && self.page_count > 1 {
            let pair_start = (self.current_page / 2) * 2;
            let (w1, h1) = self.page_size_pt(pair_start);
            let (w2, h2) = if pair_start + 1 < self.page_count {
                self.page_size_pt(pair_start + 1)
            } else {
                (0.0, 0.0)
            };
            ((w1 + w2).max(1.0), h1.max(h2).max(1.0))
        } else {
            let (w, h) = self.page_size_pt(self.current_page);
            (w.max(1.0), h.max(1.0))
        };
        let scale = (aw / pw).min(ah / ph);
        self.set_zoom((scale * 72.0).round() as u32);
    }

    pub fn rotate_right(&mut self) {
        self.extra_rot = (self.extra_rot + 90) % 360;
        self.last_page_keys.clear();
        if self.layout_mode.is_continuous() {
            self.pending_scroll_to_page = Some(self.current_page);
        }
    }

    pub fn rotate_left(&mut self) {
        self.extra_rot = (self.extra_rot + 270) % 360;
        self.last_page_keys.clear();
        if self.layout_mode.is_continuous() {
            self.pending_scroll_to_page = Some(self.current_page);
        }
    }

    pub fn set_layout(&mut self, mode: LayoutMode) {
        if self.layout_mode != mode {
            self.layout_mode = mode;
            if !mode.is_continuous() {
                self.auto_scroll = false;
            }
            self.pending_scroll_to_page = Some(self.current_page);
        }
    }

    pub fn set_reading_mode(&mut self, mode: ReadingMode) {
        self.reading_mode = mode;
    }

    pub fn touch_texture(&mut self, key: &CacheKey) {
        if self.textures.contains_key(key) {
            self.lru.retain(|k| k != key);
            self.lru.push_back(*key);
        }
    }

    pub fn insert_texture(&mut self, key: CacheKey, tex: TextureHandle) {
        self.textures.insert(key, tex);
        self.lru.retain(|k| k != &key);
        self.lru.push_back(key);
        if !key.is_thumb {
            self.last_page_keys.insert(key.page_idx, key);
        }
        while self.lru.len() > MAX_CACHED_TEXTURES {
            if let Some(old) = self.lru.pop_front() {
                if !old.is_thumb && old.page_idx == self.current_page && self.lru.len() > 2 {
                    self.lru.push_back(old);
                    continue;
                }
                self.textures.remove(&old);
            }
        }
    }

    pub fn fallback_texture(&self, page_idx: usize) -> Option<&TextureHandle> {
        self.last_page_keys
            .get(&page_idx)
            .and_then(|k| self.textures.get(k))
    }

    pub fn sig_summary(&self) -> SigSummaryKind {
        let Some(ref report) = self.verify_report else {
            return SigSummaryKind::None;
        };
        if report.signatures.is_empty() {
            return SigSummaryKind::None;
        }
        let any_invalid = report.signatures.iter().any(|s| {
            matches!(
                s.status,
                SignatureStatus::InvalidDigest
                    | SignatureStatus::InvalidSignature
                    | SignatureStatus::Malformed(_)
            )
        });
        if any_invalid {
            return SigSummaryKind::Invalid;
        }
        let any_mod = report
            .signatures
            .iter()
            .any(|s| s.status == SignatureStatus::ValidWithPostModifications);
        if any_mod {
            SigSummaryKind::Modified(report.signatures.len())
        } else {
            SigSummaryKind::Valid(report.signatures.len())
        }
    }
}

pub fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}
