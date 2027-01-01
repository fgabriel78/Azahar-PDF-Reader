use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui::TextureHandle;
use azahar_engine::{
    extract_form_fields, extract_page_labels, extract_page_links, extract_page_text_notes,
    Document, DocumentInfo, FormField, FormFieldValue, Limits, ObjRef, PageLink, PageText,
    PageTextNote, SearchOptions,
};
use azahar_i18n::TextKey;
use azahar_sign::{
    apply_layer_visibility, form_field_meta, list_annotations, list_attachments, list_layers,
    remove_annotations, ExistingAnnotation, FormFieldMeta, PdfAttachment, PdfLayer,
    SignatureStatus, VerifyReport,
};

use crate::file_watch::FileStamp;
use crate::outline::OutlineItem;
use crate::theme::ReadingMode;

pub const MAX_CACHED_TEXTURES: usize = 32;
const MAX_HISTORY: usize = 100;
const CONTEXT_CHARS_BEFORE: usize = 32;
const CONTEXT_CHARS_AFTER: usize = 64;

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
    /// Intact, but signer trust / revocation not confirmed.
    Untrusted(usize),
    /// Intact; trust evaluation still running.
    Checking(usize),
    Invalid,
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub page_idx: usize,
    pub rects: Vec<[f32; 4]>,
    /// Surrounding page text, split around the match, for the results list.
    pub context_before: String,
    pub context_match: String,
    pub context_after: String,
}

#[derive(Debug, Clone)]
pub struct TextSelection {
    pub page_idx: usize,
    pub anchor_norm: [f32; 2],
    pub rects: Vec<[f32; 4]>,
    pub text: String,
    pub dragging: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AnnotationTool {
    #[default]
    None,
    Ink,
    TextNote,
    Rect,
    Arrow,
    FreeText,
    Stamp(StampKind),
    /// Drag a rectangle to copy that area as an image.
    Snapshot,
    /// Drag a rectangle to zoom into it.
    ZoomArea,
}

impl AnnotationTool {
    /// Tools that are driven by dragging a rectangle (or line) on the page.
    pub fn is_drag_shape(self) -> bool {
        matches!(
            self,
            AnnotationTool::Rect
                | AnnotationTool::Arrow
                | AnnotationTool::FreeText
                | AnnotationTool::Stamp(_)
                | AnnotationTool::Snapshot
                | AnnotationTool::ZoomArea
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StampKind {
    Approved,
    Reviewed,
    Received,
    Confidential,
    Draft,
    Rejected,
}

impl StampKind {
    pub const ALL: [StampKind; 6] = [
        StampKind::Approved,
        StampKind::Reviewed,
        StampKind::Received,
        StampKind::Confidential,
        StampKind::Draft,
        StampKind::Rejected,
    ];

    pub fn pdf_name(self) -> &'static str {
        match self {
            StampKind::Approved => "Approved",
            StampKind::Reviewed => "Reviewed",
            StampKind::Received => "Received",
            StampKind::Confidential => "Confidential",
            StampKind::Draft => "Draft",
            StampKind::Rejected => "NotApproved",
        }
    }

    pub fn text_key(self) -> TextKey {
        match self {
            StampKind::Approved => TextKey::StampApproved,
            StampKind::Reviewed => TextKey::StampReviewed,
            StampKind::Received => TextKey::StampReceived,
            StampKind::Confidential => TextKey::StampConfidential,
            StampKind::Draft => TextKey::StampDraft,
            StampKind::Rejected => TextKey::StampRejected,
        }
    }

    pub fn color(self) -> [u8; 3] {
        match self {
            StampKind::Approved => [22, 128, 61],
            StampKind::Reviewed => [29, 78, 216],
            StampKind::Received => [109, 40, 217],
            StampKind::Confidential | StampKind::Rejected => [196, 30, 30],
            StampKind::Draft => [90, 100, 115],
        }
    }
}

/// Colour swatches offered for new and selected annotations.
pub const ANNOTATION_COLORS: [[u8; 3]; 7] = [
    [255, 218, 0],
    [46, 204, 113],
    [0, 170, 255],
    [25, 82, 205],
    [205, 38, 38],
    [232, 62, 140],
    [20, 20, 20],
];

#[derive(Debug, Clone, PartialEq)]
pub enum PendingAnnotationKind {
    Highlight { rects: Vec<[f32; 4]> },
    Underline { rects: Vec<[f32; 4]> },
    StrikeOut { rects: Vec<[f32; 4]> },
    Ink { points: Vec<[f32; 2]> },
    TextNote { point: [f32; 2], contents: String },
    Square { rect: [f32; 4] },
    Arrow { start: [f32; 2], end: [f32; 2] },
    FreeText { rect: [f32; 4], text: String },
    Stamp {
        rect: [f32; 4],
        stamp: StampKind,
        label: String,
        date: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct PendingAnnotation {
    pub page_idx: usize,
    pub kind: PendingAnnotationKind,
    /// Explicit colour; `None` uses the kind's default.
    pub color: Option<[u8; 3]>,
}

impl PendingAnnotation {
    pub fn new(page_idx: usize, kind: PendingAnnotationKind) -> Self {
        Self {
            page_idx,
            kind,
            color: None,
        }
    }

    pub fn with_color(mut self, color: Option<[u8; 3]>) -> Self {
        self.color = color;
        self
    }

    pub fn default_color(&self) -> [u8; 3] {
        match &self.kind {
            PendingAnnotationKind::Highlight { .. } => [255, 218, 0],
            PendingAnnotationKind::Underline { .. } | PendingAnnotationKind::Ink { .. } => {
                [25, 82, 205]
            }
            PendingAnnotationKind::StrikeOut { .. }
            | PendingAnnotationKind::Square { .. }
            | PendingAnnotationKind::Arrow { .. } => [205, 38, 38],
            PendingAnnotationKind::TextNote { .. } => [255, 230, 97],
            PendingAnnotationKind::FreeText { .. } => [20, 20, 20],
            PendingAnnotationKind::Stamp { stamp, .. } => stamp.color(),
        }
    }

    pub fn effective_color(&self) -> [u8; 3] {
        self.color.unwrap_or_else(|| self.default_color())
    }

    /// Whether the colour can be changed (text notes keep the classic yellow icon).
    pub fn supports_color(&self) -> bool {
        !matches!(self.kind, PendingAnnotationKind::TextNote { .. })
    }

    /// Bounding box in unrotated normalized page coordinates.
    pub fn bounds(&self) -> Option<[f32; 4]> {
        fn union(rects: impl Iterator<Item = [f32; 4]>) -> Option<[f32; 4]> {
            rects.fold(None, |acc, r| {
                Some(match acc {
                    None => r,
                    Some(a) => [a[0].min(r[0]), a[1].min(r[1]), a[2].max(r[2]), a[3].max(r[3])],
                })
            })
        }
        match &self.kind {
            PendingAnnotationKind::Highlight { rects }
            | PendingAnnotationKind::Underline { rects }
            | PendingAnnotationKind::StrikeOut { rects } => union(rects.iter().copied()),
            PendingAnnotationKind::Ink { points } => {
                union(points.iter().map(|p| [p[0], p[1], p[0], p[1]]))
            }
            PendingAnnotationKind::TextNote { point, .. } => {
                Some([point[0], point[1], point[0] + 0.03, point[1] + 0.03])
            }
            PendingAnnotationKind::Square { rect }
            | PendingAnnotationKind::FreeText { rect, .. }
            | PendingAnnotationKind::Stamp { rect, .. } => Some(*rect),
            PendingAnnotationKind::Arrow { start, end } => Some([
                start[0].min(end[0]),
                start[1].min(end[1]),
                start[0].max(end[0]),
                start[1].max(end[1]),
            ]),
        }
    }

    /// Move the annotation by `(dx, dy)` in normalized page units, keeping it on the page.
    pub fn translate(&mut self, dx: f32, dy: f32) {
        let Some(b) = self.bounds() else { return };
        let dx = dx.clamp(-b[0], 1.0 - b[2]);
        let dy = dy.clamp(-b[1], 1.0 - b[3]);
        let mv_rect = |r: &mut [f32; 4]| {
            r[0] += dx;
            r[2] += dx;
            r[1] += dy;
            r[3] += dy;
        };
        let mv_point = |p: &mut [f32; 2]| {
            p[0] += dx;
            p[1] += dy;
        };
        match &mut self.kind {
            PendingAnnotationKind::Highlight { rects }
            | PendingAnnotationKind::Underline { rects }
            | PendingAnnotationKind::StrikeOut { rects } => rects.iter_mut().for_each(mv_rect),
            PendingAnnotationKind::Ink { points } => points.iter_mut().for_each(mv_point),
            PendingAnnotationKind::TextNote { point, .. } => mv_point(point),
            PendingAnnotationKind::Square { rect }
            | PendingAnnotationKind::FreeText { rect, .. }
            | PendingAnnotationKind::Stamp { rect, .. } => mv_rect(rect),
            PendingAnnotationKind::Arrow { start, end } => {
                mv_point(start);
                mv_point(end);
            }
        }
    }

    /// Short text shown in the comments list.
    pub fn summary_text(&self) -> Option<&str> {
        match &self.kind {
            PendingAnnotationKind::TextNote { contents, .. } => Some(contents),
            PendingAnnotationKind::FreeText { text, .. } => Some(text),
            PendingAnnotationKind::Stamp { label, .. } => Some(label),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum DraftTarget {
    /// New sticky note at a point.
    TextNote { point: [f32; 2] },
    /// New text box in a rectangle.
    FreeText { rect: [f32; 4] },
    /// Edit the text of an existing pending text box.
    EditFreeText { index: usize },
}

#[derive(Debug, Clone)]
pub struct NoteDraft {
    pub tab_id: u64,
    pub page_idx: usize,
    pub target: DraftTarget,
    pub contents: String,
}

#[derive(Debug, Clone)]
pub struct LayerState {
    pub layer: PdfLayer,
    pub visible: bool,
}

/// How the zoom is chosen when a document is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FitMode {
    Width,
    Page,
}

pub struct DocTab {
    pub id: u64,
    pub path: Option<PathBuf>,
    pub title: String,
    pub raw_bytes: Vec<u8>,
    /// Password that unlocked the document, reused when reloading it from disk.
    pub password: Vec<u8>,
    /// Size and modification time of the file on disk when it was (re)loaded.
    pub file_stamp: Option<FileStamp>,
    pub doc: Arc<Document>,
    pub doc_info: DocumentInfo,
    pub outline: Vec<OutlineItem>,
    pub page_count: usize,
    pub page_labels: Option<Vec<String>>,
    pub page_sizes_pt: Vec<(f64, f64)>,
    pub current_page: usize,
    pub page_input_buf: String,
    pub page_input_focus_req: bool,
    pub pending_scroll_to_page: Option<usize>,
    /// Exact scroll offset to apply on the next frame (used after reloading).
    pub restore_scroll: Option<(f32, f32)>,
    pub nav_back: Vec<usize>,
    pub nav_forward: Vec<usize>,
    pub zoom_pct: u32,
    pub extra_rot: i32,
    pub layout_mode: LayoutMode,
    pub reading_mode: ReadingMode,
    pub hand_tool: bool,
    pub auto_scroll: bool,
    pub auto_scroll_speed: f32,
    pub verify_report: Option<VerifyReport>,
    pub sig_banner_dismissed: bool,
    pub last_render_ms: Option<f64>,
    pub scroll_offset_y: f32,
    pub scroll_offset_x: f32,

    pub text_cache: HashMap<usize, Arc<PageText>>,
    pub links_cache: HashMap<usize, Arc<Vec<PageLink>>>,
    pub text_notes_cache: HashMap<usize, Arc<Vec<PageTextNote>>>,
    pub search_open: bool,
    pub search_focus_req: bool,
    pub search_query: String,
    pub search_opts: SearchOptions,
    pub search_last_query: String,
    pub search_last_opts: SearchOptions,
    pub search_hits: Vec<SearchHit>,
    pub search_current: usize,
    pub selection: Option<TextSelection>,
    pub annotations: Vec<PendingAnnotation>,
    /// True once the current pending changes were written to a copy (nothing left to lose).
    pub changes_saved: bool,
    pub annotation_tool: AnnotationTool,
    /// Colour used for new annotations (`None` = per-kind default).
    pub annotation_color: Option<[u8; 3]>,
    pub selected_annotation: Option<usize>,
    /// In-progress drag of a shape tool: `(page, start, end)` in unrotated normalized coords.
    pub shape_drag: Option<(usize, [f32; 2], [f32; 2])>,
    /// In-progress move of the selected pending annotation: last pointer position.
    pub move_drag: Option<[f32; 2]>,
    /// Existing annotations (page, object) removed from the view and to be removed on save.
    pub deleted_annotations: Vec<(usize, ObjRef)>,
    existing_annotations: Option<Arc<Vec<ExistingAnnotation>>>,
    attachments: Option<Arc<Vec<PdfAttachment>>>,
    pub layers: Vec<LayerState>,
    pub form_fields: Vec<FormField>,
    pub form_meta: Vec<FormFieldMeta>,
    /// Center this displayed (rotated) normalized point of a page in the viewport next frame.
    pub pending_scroll_to_point: Option<(usize, [f32; 2])>,
    /// Fit mode to apply once the viewport size is known (default zoom preference).
    pub pending_fit: Option<FitMode>,

    pub textures: HashMap<CacheKey, TextureHandle>,
    pub lru: VecDeque<CacheKey>,
    pub pending_keys: HashMap<CacheKey, ()>,
    pub last_page_keys: HashMap<usize, CacheKey>,
}

impl DocTab {
    pub fn add_annotation(&mut self, annotation: PendingAnnotation) {
        self.annotations.push(annotation);
        self.changes_saved = false;
    }

    pub fn remove_pending_annotation(&mut self, index: usize) {
        if index >= self.annotations.len() {
            return;
        }
        self.annotations.remove(index);
        self.selected_annotation = match self.selected_annotation {
            Some(sel) if sel == index => None,
            Some(sel) if sel > index => Some(sel - 1),
            other => other,
        };
        self.move_drag = None;
        self.changes_saved = false;
    }

    /// Unsaved annotations, deletions or form input that would be lost on close.
    pub fn has_unsaved_changes(&self) -> bool {
        !self.changes_saved && self.has_pending_changes()
    }

    /// Any modification relative to the file on disk (saved to a copy or not).
    pub fn has_pending_changes(&self) -> bool {
        self.has_form_changes()
            || !self.annotations.is_empty()
            || !self.deleted_annotations.is_empty()
    }

    /// Annotations stored in the (view) document, cached.
    pub fn existing_annotations(&mut self) -> Arc<Vec<ExistingAnnotation>> {
        if let Some(list) = &self.existing_annotations {
            return Arc::clone(list);
        }
        let list = Arc::new(list_annotations(&self.doc));
        self.existing_annotations = Some(Arc::clone(&list));
        list
    }

    pub fn attachments(&mut self) -> Arc<Vec<PdfAttachment>> {
        if let Some(list) = &self.attachments {
            return Arc::clone(list);
        }
        let list = Arc::new(list_attachments(&self.doc));
        self.attachments = Some(Arc::clone(&list));
        list
    }

    /// Re-create the on-screen document from the original bytes plus view-only changes
    /// (removed annotations and layer visibility). `new_id` discards in-flight renders.
    pub fn rebuild_view(&mut self, new_id: u64) -> Result<(), String> {
        let mut bytes = self.raw_bytes.clone();
        if !self.deleted_annotations.is_empty() {
            bytes = remove_annotations(&bytes, &self.deleted_annotations)
                .map_err(|e| e.to_string())?;
        }
        if self.layers.iter().any(|l| l.visible != l.layer.default_visible) {
            let states: Vec<(ObjRef, bool)> = self
                .layers
                .iter()
                .map(|l| (l.layer.obj_ref, l.visible))
                .collect();
            bytes = apply_layer_visibility(&bytes, &self.password, &states)
                .map_err(|e| e.to_string())?;
        }
        let doc = Document::from_bytes_with_options(Arc::new(bytes), &self.password, Limits::default())
            .map_err(|e| e.to_string())?;
        self.doc = Arc::new(doc);
        self.id = new_id;
        self.textures.clear();
        self.lru.clear();
        self.pending_keys.clear();
        self.last_page_keys.clear();
        self.text_cache.clear();
        self.links_cache.clear();
        self.text_notes_cache.clear();
        self.existing_annotations = None;
        Ok(())
    }

    /// Names of required form fields that are still empty.
    pub fn missing_required_fields(&self) -> Vec<String> {
        self.form_fields
            .iter()
            .zip(&self.form_meta)
            .filter(|(field, meta)| meta.required && azahar_sign::form_value_is_empty(&field.value))
            .map(|(field, _)| field.display_label().to_string())
            .collect()
    }

    /// Reset every field to its default value (`/DV`, or empty).
    pub fn reset_form(&mut self) {
        for (field, meta) in self.form_fields.iter_mut().zip(&self.form_meta) {
            field.value = meta.default_value.clone();
        }
        self.changes_saved = false;
    }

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
        let page_labels = extract_page_labels(&doc);
        let doc_info = doc.info();
        let form_fields = extract_form_fields(&doc);
        let form_meta = form_field_meta(&doc, &form_fields);
        let layers = list_layers(&doc)
            .into_iter()
            .map(|layer| LayerState {
                visible: layer.default_visible,
                layer,
            })
            .collect();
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
            password: Vec::new(),
            file_stamp: None,
            doc,
            doc_info,
            outline,
            page_count,
            page_input_buf: page_labels
                .as_ref()
                .and_then(|l| l.first().cloned())
                .unwrap_or_else(|| "1".to_string()),
            page_labels,
            page_sizes_pt,
            current_page: 0,
            page_input_focus_req: false,
            pending_scroll_to_page: None,
            restore_scroll: None,
            nav_back: Vec::new(),
            nav_forward: Vec::new(),
            zoom_pct: 110,
            extra_rot: 0,
            layout_mode: LayoutMode::Continuous,
            reading_mode: ReadingMode::Day,
            hand_tool: false,
            auto_scroll: false,
            auto_scroll_speed: 65.0,
            verify_report,
            sig_banner_dismissed: false,
            last_render_ms: None,
            scroll_offset_y: 0.0,
            scroll_offset_x: 0.0,
            text_cache: HashMap::new(),
            links_cache: HashMap::new(),
            text_notes_cache: HashMap::new(),
            search_open: false,
            search_focus_req: false,
            search_query: String::new(),
            search_opts: SearchOptions {
                ignore_accents: true,
                ..SearchOptions::default()
            },
            search_last_query: String::new(),
            search_last_opts: SearchOptions::default(),
            search_hits: Vec::new(),
            search_current: 0,
            selection: None,
            annotations: Vec::new(),
            changes_saved: false,
            annotation_tool: AnnotationTool::None,
            annotation_color: None,
            selected_annotation: None,
            shape_drag: None,
            move_drag: None,
            deleted_annotations: Vec::new(),
            existing_annotations: None,
            attachments: None,
            layers,
            form_fields,
            form_meta,
            pending_scroll_to_point: None,
            pending_fit: None,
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
        self.page_input_buf = self.page_label(clamped);
        self.pending_scroll_to_page = Some(clamped);
    }

    /// Navigate to `page_idx` as a jump (link, outline, search, typed page...), recording
    /// the current page so `go_back` can return to it.
    pub fn jump_to_page(&mut self, page_idx: usize) {
        if self.page_count == 0 {
            return;
        }
        let target = page_idx.min(self.page_count - 1);
        if target != self.current_page {
            if self.nav_back.last() != Some(&self.current_page) {
                self.nav_back.push(self.current_page);
                if self.nav_back.len() > MAX_HISTORY {
                    self.nav_back.remove(0);
                }
            }
            self.nav_forward.clear();
        }
        self.go_to_page(target);
    }

    pub fn can_go_back(&self) -> bool {
        !self.nav_back.is_empty()
    }

    pub fn can_go_forward(&self) -> bool {
        !self.nav_forward.is_empty()
    }

    pub fn go_back(&mut self) {
        if let Some(p) = self.nav_back.pop() {
            self.nav_forward.push(self.current_page);
            self.go_to_page(p);
        }
    }

    pub fn go_forward(&mut self) {
        if let Some(p) = self.nav_forward.pop() {
            self.nav_back.push(self.current_page);
            self.go_to_page(p);
        }
    }

    /// Logical page label (from `/PageLabels`) or the 1-based physical page number.
    pub fn page_label(&self, page_idx: usize) -> String {
        self.page_labels
            .as_ref()
            .and_then(|l| l.get(page_idx))
            .filter(|l| !l.is_empty())
            .cloned()
            .unwrap_or_else(|| (page_idx + 1).to_string())
    }

    /// Resolve user input from the page box: an exact page label first, then a label
    /// ignoring case, then a 1-based physical page number.
    pub fn resolve_page_input(&self, input: &str) -> Option<usize> {
        let input = input.trim();
        if input.is_empty() {
            return None;
        }
        if let Some(labels) = &self.page_labels {
            if let Some(i) = labels.iter().position(|l| l == input) {
                return Some(i);
            }
            if let Some(i) = labels.iter().position(|l| l.eq_ignore_ascii_case(input)) {
                return Some(i);
            }
        }
        input
            .parse::<usize>()
            .ok()
            .filter(|&p| p >= 1 && p <= self.page_count)
            .map(|p| p - 1)
    }

    pub fn sync_current_page_from_scroll(&mut self, page_idx: usize) {
        if self.page_count == 0 {
            return;
        }
        let clamped = page_idx.min(self.page_count - 1);
        if self.current_page != clamped {
            self.current_page = clamped;
            self.page_input_buf = self.page_label(clamped);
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
        let any_bad = report
            .signatures
            .iter()
            .any(|s| s.verdict() == azahar_sign::trust::TrustVerdict::Bad);
        if any_invalid || any_bad {
            return SigSummaryKind::Invalid;
        }
        let any_mod = report
            .signatures
            .iter()
            .any(|s| s.status == SignatureStatus::ValidWithPostModifications);
        let n = report.signatures.len();
        if any_mod {
            SigSummaryKind::Modified(n)
        } else if report
            .signatures
            .iter()
            .any(|s| s.trust == azahar_sign::trust::TrustStatus::NotChecked)
        {
            SigSummaryKind::Checking(n)
        } else if report
            .signatures
            .iter()
            .any(|s| s.verdict() != azahar_sign::trust::TrustVerdict::Good)
        {
            SigSummaryKind::Untrusted(n)
        } else {
            SigSummaryKind::Valid(report.signatures.len())
        }
    }

    /// Lazily extract and cache reading-order text and glyph boxes for `page_idx`.
    pub fn page_text(&mut self, page_idx: usize) -> Arc<PageText> {
        if let Some(cached) = self.text_cache.get(&page_idx) {
            return Arc::clone(cached);
        }
        let extracted = Arc::new(self.doc.extract_page_text(page_idx).unwrap_or_default());
        self.text_cache.insert(page_idx, Arc::clone(&extracted));
        extracted
    }

    /// Lazily extract and cache clickable `/Link` annotations for `page_idx`.
    pub fn page_links(&mut self, page_idx: usize) -> Arc<Vec<PageLink>> {
        if let Some(cached) = self.links_cache.get(&page_idx) {
            return Arc::clone(cached);
        }
        let extracted = Arc::new(extract_page_links(&self.doc, page_idx));
        self.links_cache.insert(page_idx, Arc::clone(&extracted));
        extracted
    }

    pub fn page_text_notes(&mut self, page_idx: usize) -> Arc<Vec<PageTextNote>> {
        if let Some(cached) = self.text_notes_cache.get(&page_idx) {
            return Arc::clone(cached);
        }
        let extracted = Arc::new(extract_page_text_notes(&self.doc, page_idx));
        self.text_notes_cache
            .insert(page_idx, Arc::clone(&extracted));
        extracted
    }

    pub fn has_form_changes(&self) -> bool {
        self.form_fields
            .iter()
            .any(|field| field.value != field.initial_value)
    }

    pub fn set_form_value(&mut self, field_idx: usize, value: FormFieldValue) {
        if let Some(field) = self.form_fields.get_mut(field_idx) {
            if field.value != value {
                field.value = value;
                self.changes_saved = false;
            }
        }
    }

    /// Select all extracted text on `page_idx`.
    pub fn select_all_on_page(&mut self, page_idx: usize) {
        let pt = self.page_text(page_idx);
        if pt.glyphs.is_empty() {
            return;
        }
        let text = pt.text.trim_matches('\0').trim().to_string();
        if text.is_empty() {
            return;
        }
        let mut rects: Vec<[f32; 4]> = Vec::new();
        for g in &pt.glyphs {
            if let Some(last) = rects.last_mut() {
                let same_y = (last[1] - g.rect[1]).abs() < 0.008
                    && (last[3] - g.rect[3]).abs() < 0.008;
                let close_x = (g.rect[0] - last[2]) < 0.03;
                if same_y && close_x {
                    last[0] = last[0].min(g.rect[0]);
                    last[1] = last[1].min(g.rect[1]);
                    last[2] = last[2].max(g.rect[2]);
                    last[3] = last[3].max(g.rect[3]);
                    continue;
                }
            }
            rects.push(g.rect);
        }
        if !rects.is_empty() {
            let anchor_norm = [rects[0][0], rects[0][1]];
            self.selection = Some(TextSelection {
                page_idx,
                anchor_norm,
                rects,
                text,
                dragging: false,
            });
        }
    }

    /// Execute full-document search for `self.search_query` and jump to the nearest match.
    pub fn run_search(&mut self) {
        self.collect_search_hits();
        if !self.search_hits.is_empty() {
            // Pick the first hit on or after the current page.
            let target = self
                .search_hits
                .iter()
                .position(|h| h.page_idx >= self.current_page)
                .unwrap_or(0);
            self.search_current = target;
            let pg = self.search_hits[target].page_idx;
            if pg != self.current_page {
                self.jump_to_page(pg);
            }
        }
    }

    /// Recompute hits (e.g. after a reload) without moving the view.
    pub fn refresh_search(&mut self, keep_current: usize) {
        self.collect_search_hits();
        self.search_current = keep_current.min(self.search_hits.len().saturating_sub(1));
    }

    fn collect_search_hits(&mut self) {
        self.search_last_query = self.search_query.clone();
        self.search_last_opts = self.search_opts;
        self.search_hits.clear();
        self.search_current = 0;

        let q = self.search_query.trim().to_string();
        if q.is_empty() || self.page_count == 0 {
            return;
        }

        const MAX_HITS: usize = 2000;
        let opts = self.search_opts;
        for p in 0..self.page_count {
            let pt = self.page_text(p);
            let matches = pt.find_matches_with(&q, opts);
            for m in matches {
                let (context_before, context_match, context_after) =
                    match_context(&pt.text, m.byte_start, m.byte_end);
                self.search_hits.push(SearchHit {
                    page_idx: p,
                    rects: m.rects,
                    context_before,
                    context_match,
                    context_after,
                });
                if self.search_hits.len() >= MAX_HITS {
                    break;
                }
            }
            if self.search_hits.len() >= MAX_HITS {
                break;
            }
        }
    }

    /// Select search hit `i` (e.g. from the results list) and jump to its page.
    pub fn select_search_hit(&mut self, i: usize) {
        if let Some(hit) = self.search_hits.get(i) {
            let pg = hit.page_idx;
            self.search_current = i;
            self.jump_to_page(pg);
        }
    }

    pub fn search_next(&mut self) {
        if self.search_hits.is_empty() {
            if !self.search_query.trim().is_empty() {
                self.run_search();
            }
            return;
        }
        self.search_current = (self.search_current + 1) % self.search_hits.len();
        let pg = self.search_hits[self.search_current].page_idx;
        self.go_to_page(pg);
    }

    pub fn search_prev(&mut self) {
        if self.search_hits.is_empty() {
            if !self.search_query.trim().is_empty() {
                self.run_search();
            }
            return;
        }
        self.search_current = if self.search_current == 0 {
            self.search_hits.len() - 1
        } else {
            self.search_current - 1
        };
        let pg = self.search_hits[self.search_current].page_idx;
        self.go_to_page(pg);
    }

    pub fn close_search(&mut self) {
        self.search_open = false;
        self.search_focus_req = false;
        self.search_hits.clear();
        self.search_last_query.clear();
    }

    pub fn selected_text(&self) -> Option<&str> {
        self.selection
            .as_ref()
            .map(|s| s.text.as_str())
            .filter(|t| !t.is_empty())
    }
}

fn clean_context(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Split the page text around a match into (before, match, after) snippets.
fn match_context(text: &str, start: usize, end: usize) -> (String, String, String) {
    let before_raw = &text[..start];
    let before_start = before_raw
        .char_indices()
        .rev()
        .nth(CONTEXT_CHARS_BEFORE - 1)
        .map_or(0, |(i, _)| i);
    let after_raw = &text[end..];
    let after_end = after_raw
        .char_indices()
        .nth(CONTEXT_CHARS_AFTER)
        .map_or(after_raw.len(), |(i, _)| i);
    let mut before = clean_context(&before_raw[before_start..]);
    if before_start > 0 {
        before.insert(0, '…');
    }
    if before_raw[before_start..].ends_with(|c: char| c.is_whitespace() || c.is_control()) {
        before.push(' ');
    }
    let mut after = String::new();
    if after_raw.starts_with(|c: char| c.is_whitespace() || c.is_control()) {
        after.push(' ');
    }
    after.push_str(&clean_context(&after_raw[..after_end]));
    if after_end < after_raw.len() {
        after.push('…');
    }
    (before, clean_context(&text[start..end]), after)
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
