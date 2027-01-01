use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use azahar_engine::{pdf_rect_from_norm, Document, Limits, PdfError};
use azahar_i18n::{TextKey, Translator};
use azahar_sign::{
    add_annotations, fill_form_fields, verify_pdf, PdfAnnotation, PdfAnnotationKind,
};
use eframe::egui::{self, ColorImage, CornerRadius, Key, Margin, Stroke, TextureHandle, TextureOptions};

use crate::bottom_bar::render_bottom_bar;
use crate::document_tab::{
    AnnotationTool, CacheKey, DocTab, NoteDraft, PendingAnnotationKind,
};
use crate::file_watch::{FileStamp, FileWatcher};
use crate::home::render_home;
use crate::outline::extract_outline;
use crate::password_dialog::{render_password_dialog, PasswordDialogAction, PasswordDialogState};
use crate::prefs::AppPrefs;
use crate::print::{
    render_print_options_dialog, spawn_print_dialog, PrintJobResult, PrintOptionsAction,
    PrintOptionsDialog, PrintSettings,
};
#[cfg(not(target_os = "windows"))]
use crate::print::{spawn_paper_query, spawn_printer_discovery, PrintOptionsResponse};
use crate::recent::{paths_equal, RecentFiles};
use crate::ribbon::{render_top_chrome, RibbonTab};
use crate::shortcuts::render_shortcuts_dialog;
use crate::sidebar::{render_left_rail_and_sidebar, SidebarTab};
use crate::sign_dialog::{render_sign_dialog, SignDialogState};
use crate::theme::{
    apply_theme, composite_page_rgba, configure_fonts, rich_semibold, AppPalette, ReadingMode,
};
use crate::viewport::render_viewport;

pub struct RenderRequest {
    pub tab_id: u64,
    pub doc: Arc<Document>,
    pub key: CacheKey,
    pub max_side: u32,
}

pub struct RenderResponse {
    pub tab_id: u64,
    pub key: CacheKey,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub elapsed_ms: f64,
    pub error: Option<String>,
}

pub struct AzaharPdfApp {
    pub tr: Translator,
    pub prefs: AppPrefs,
    pub default_reading_mode: ReadingMode,
    pub dark_mode: bool,
    pub ribbon_tab: RibbonTab,
    pub ribbon_collapsed: bool,
    pub show_sidebar: bool,
    pub sidebar_tab: SidebarTab,
    pub slideshow: bool,
    pub os_registered: bool,
    pub sign_dialog: SignDialogState,
    pub trust_checker: crate::trust_check::TrustChecker,
    pub trust_dialog: crate::trust_dialog::TrustDialogState,
    pub password_dialog: PasswordDialogState,
    pub shortcuts_open: bool,
    pub print_options: PrintOptionsDialog,
    pub annotation_note: Option<NoteDraft>,
    pub sig_place_mode: bool,
    pub sig_place_drag: Option<(usize, [f32; 2], [f32; 2])>,
    pub print_in_progress: bool,
    pub recent: RecentFiles,

    pub tabs: Vec<DocTab>,
    pub active_tab: Option<usize>,
    next_tab_id: u64,

    pub app_icon_tex: Option<TextureHandle>,
    last_window_title: String,
    toast: Option<(String, bool, Instant)>,
    palette: AppPalette,
    applied_dark_mode: Option<bool>,

    tx: Sender<RenderRequest>,
    rx: Receiver<RenderResponse>,
    ipc_rx: Receiver<Option<PathBuf>>,
    file_watcher: FileWatcher,
    last_watched: Vec<(PathBuf, Option<FileStamp>)>,
    print_tx: Sender<PrintJobResult>,
    print_rx: Receiver<PrintJobResult>,
    #[cfg(not(target_os = "windows"))]
    print_options_tx: Sender<PrintOptionsResponse>,
    #[cfg(not(target_os = "windows"))]
    print_options_rx: Receiver<PrintOptionsResponse>,
}

impl AzaharPdfApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        initial_pdf: Option<PathBuf>,
        ipc_rx: Receiver<Option<PathBuf>>,
        wake_ctx: Arc<Mutex<Option<egui::Context>>>,
    ) -> Self {
        configure_fonts(&cc.egui_ctx);
        if let Ok(mut guard) = wake_ctx.lock() {
            *guard = Some(cc.egui_ctx.clone());
        }
        let prefs = AppPrefs::load();
        let mut tr = Translator::from_system();
        if let Some(lang) = prefs.language_enum() {
            tr.set_language(lang);
        }
        let default_reading_mode = prefs.reading_mode();
        let dark_mode = prefs.dark_mode;
        let show_sidebar = prefs.show_sidebar;
        let ribbon_collapsed = prefs.ribbon_collapsed;

        let app_icon_tex = eframe::icon_data::from_png_bytes(crate::APP_ICON_PNG)
            .ok()
            .map(|icon| {
                cc.egui_ctx.load_texture(
                    "azahar_app_icon",
                    ColorImage::from_rgba_unmultiplied(
                        [icon.width as usize, icon.height as usize],
                        &icon.rgba,
                    ),
                    TextureOptions::LINEAR,
                )
            });

        let ctx = cc.egui_ctx.clone();
        let (req_tx, req_rx) = mpsc::channel::<RenderRequest>();
        let (res_tx, res_rx) = mpsc::channel::<RenderResponse>();
        let (print_tx, print_rx) = mpsc::channel::<PrintJobResult>();
        #[cfg(not(target_os = "windows"))]
        let (print_options_tx, print_options_rx) = mpsc::channel::<PrintOptionsResponse>();

        thread::Builder::new()
            .name("azahar-renderer".to_string())
            .spawn(move || {
                while let Ok(req) = req_rx.recv() {
                    let t0 = Instant::now();
                    let result = if let Ok(info) = req.doc.page_info(req.key.page_idx) {
                        let (wpt, hpt) = info.size_pt();
                        let (eff_w, eff_h) =
                            if req.key.extra_rot == 90 || req.key.extra_rot == 270 {
                                (hpt, wpt)
                            } else {
                                (wpt, hpt)
                            };
                        let (wpx, hpx) =
                            azahar_engine::fit_dimensions(eff_w, eff_h, req.max_side);
                        req.doc
                            .render_page_size(req.key.page_idx, wpx, hpx, req.key.extra_rot)
                    } else {
                        Err(azahar_engine::PdfError::InvalidPage(req.key.page_idx))
                    };
                    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                    let resp = match result {
                        Ok(pix) => {
                            let rgba = composite_page_rgba(&pix.data, req.key.reading_mode);
                            RenderResponse {
                                tab_id: req.tab_id,
                                key: req.key,
                                width: pix.width,
                                height: pix.height,
                                rgba,
                                elapsed_ms,
                                error: None,
                            }
                        }
                        Err(e) => RenderResponse {
                            tab_id: req.tab_id,
                            key: req.key,
                            width: 0,
                            height: 0,
                            rgba: Vec::new(),
                            elapsed_ms,
                            error: Some(e.to_string()),
                        },
                    };
                    let _ = res_tx.send(resp);
                    ctx.request_repaint();
                }
            })
            .expect("failed to spawn render worker");

        let mut app = Self {
            tr,
            prefs,
            default_reading_mode,
            dark_mode,
            ribbon_tab: RibbonTab::Home,
            ribbon_collapsed,
            show_sidebar,
            sidebar_tab: SidebarTab::Thumbnails,
            slideshow: false,
            os_registered: crate::os_integration::ensure_registered_if_allowed(),
            sign_dialog: SignDialogState::default(),
            trust_checker: crate::trust_check::TrustChecker::default(),
            trust_dialog: crate::trust_dialog::TrustDialogState::default(),
            password_dialog: PasswordDialogState::default(),
            shortcuts_open: false,
            print_options: PrintOptionsDialog::default(),
            annotation_note: None,
            sig_place_mode: false,
            sig_place_drag: None,
            print_in_progress: false,
            recent: RecentFiles::load(),
            tabs: Vec::new(),
            active_tab: None,
            next_tab_id: 1,
            app_icon_tex,
            last_window_title: "Azahar PDF Reader".to_string(),
            toast: None,
            palette: if dark_mode {
                AppPalette::dark()
            } else {
                AppPalette::light()
            },
            applied_dark_mode: None,
            tx: req_tx,
            rx: res_rx,
            ipc_rx,
            file_watcher: FileWatcher::spawn(cc.egui_ctx.clone()),
            last_watched: Vec::new(),
            print_tx,
            print_rx,
            #[cfg(not(target_os = "windows"))]
            print_options_tx,
            #[cfg(not(target_os = "windows"))]
            print_options_rx,
        };

        if let Some(path) = initial_pdf {
            app.open_file_path(path, false);
        }
        app
    }

    pub fn save_prefs(&mut self) {
        self.prefs.dark_mode = self.dark_mode;
        self.prefs.show_sidebar = self.show_sidebar;
        self.prefs.ribbon_collapsed = self.ribbon_collapsed;
        self.prefs.set_reading_mode(self.default_reading_mode);
        self.prefs.set_language(self.tr.language());
        self.prefs.save();
    }

    pub fn print_active_tab(&mut self, ctx: &egui::Context) {
        if self.print_in_progress || self.print_options.open {
            return;
        }
        #[cfg(not(target_os = "windows"))]
        {
            let Some(tab) = self.active_tab.and_then(|idx| self.tabs.get(idx)) else {
                return;
            };
            if tab.page_count == 0 {
                return;
            }
            let session_id = self
                .print_options
                .open_for(tab.id, tab.current_page, tab.page_count);
            if let Err(err) = spawn_printer_discovery(
                session_id,
                self.print_options_tx.clone(),
                ctx.clone(),
            ) {
                self.print_options.set_discovery_error(session_id, err);
            }
        }
        #[cfg(target_os = "windows")]
        self.start_print_job(ctx, None, None, PrintSettings::default());
    }

    fn start_print_job(
        &mut self,
        ctx: &egui::Context,
        page_range: Option<(usize, usize)>,
        target_tab_id: Option<u64>,
        settings: PrintSettings,
    ) {
        if self.print_in_progress {
            return;
        }
        let idx = match target_tab_id {
            Some(id) => self.tabs.iter().position(|tab| tab.id == id),
            None => self.active_tab,
        };
        let Some(idx) = idx else { return };
        let (doc, raw_bytes, title, current_page, extra_rot) = {
            let Some(tab) = self.tabs.get(idx) else { return };
            if tab.page_count == 0 {
                return;
            }
            if tab.has_form_changes() || !tab.annotations.is_empty() {
                if let Ok(mod_bytes) = build_modified_pdf_bytes(tab) {
                    if let Ok(mod_doc) = Document::from_bytes(Arc::new(mod_bytes.clone())) {
                        (
                            Arc::new(mod_doc),
                            mod_bytes,
                            tab.title.clone(),
                            tab.current_page,
                            tab.extra_rot,
                        )
                    } else {
                        (
                            Arc::clone(&tab.doc),
                            tab.raw_bytes.clone(),
                            tab.title.clone(),
                            tab.current_page,
                            tab.extra_rot,
                        )
                    }
                } else {
                    (
                        Arc::clone(&tab.doc),
                        tab.raw_bytes.clone(),
                        tab.title.clone(),
                        tab.current_page,
                        tab.extra_rot,
                    )
                }
            } else {
                (
                    Arc::clone(&tab.doc),
                    tab.raw_bytes.clone(),
                    tab.title.clone(),
                    tab.current_page,
                    tab.extra_rot,
                )
            }
        };
        self.print_in_progress = true;
        let msg = self.tr.t(TextKey::PrintStarted).to_string();
        self.show_toast(msg, true);
        spawn_print_dialog(
            doc,
            raw_bytes,
            title,
            current_page,
            extra_rot,
            page_range,
            settings,
            self.print_tx.clone(),
            ctx.clone(),
        );
    }

    pub fn show_toast(&mut self, msg: String, ok: bool) {
        self.toast = Some((msg, ok, Instant::now() + Duration::from_secs(4)));
    }

    pub fn copy_active_selection(&mut self, ctx: &egui::Context) {
        let selected = self
            .active_tab
            .and_then(|i| self.tabs.get(i))
            .and_then(|t| t.selected_text())
            .map(str::to_owned);
        if let Some(text) = selected {
            ctx.copy_text(text);
            let msg = self.tr.t(TextKey::CopySuccess).to_string();
            self.show_toast(msg, true);
        }
    }

    pub fn register_os_integration(&mut self) {
        match crate::os_integration::register_pdf_handler() {
            Ok(()) => {
                self.os_registered = true;
                let msg = self.tr.t(TextKey::OsIntegrationSuccess).to_string();
                self.show_toast(msg, true);
            }
            Err(e) => {
                self.os_registered = crate::os_integration::is_registered_for_current_exe();
                let msg = self
                    .tr
                    .t_fmt(TextKey::OsIntegrationError, &[("msg", &e)]);
                self.show_toast(msg, false);
            }
        }
    }

    pub fn unregister_os_integration(&mut self) {
        match crate::os_integration::unregister_pdf_handler() {
            Ok(()) => {
                self.os_registered = false;
                let msg = self.tr.t(TextKey::OsIntegrationRemoved).to_string();
                self.show_toast(msg, true);
            }
            Err(e) => {
                self.os_registered = crate::os_integration::is_registered_for_current_exe();
                let msg = self
                    .tr
                    .t_fmt(TextKey::OsIntegrationError, &[("msg", &e)]);
                self.show_toast(msg, false);
            }
        }
    }

    pub fn prompt_open_file(&mut self, open_sign_after: bool) {
        if let Some(path) = rfd::FileDialog::new()
            .add_filter("PDF", &["pdf", "PDF"])
            .pick_file()
        {
            self.open_file_path(path, open_sign_after);
        }
    }

    pub fn open_file_path(&mut self, path: PathBuf, open_sign_after: bool) {
        // Focus existing tab if already open
        if let Some(existing_idx) = self
            .tabs
            .iter()
            .position(|t| t.path.as_deref().is_some_and(|p| paths_equal(p, &path)))
        {
            self.active_tab = Some(existing_idx);
            if open_sign_after {
                let page = self.tabs[existing_idx].current_page;
                self.sign_dialog.open_for_page(page);
            }
            return;
        }

        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                let msg = self.tr.t_fmt(TextKey::ErrorOpen, &[("msg", &e.to_string())]);
                self.show_toast(msg, false);
                return;
            }
        };

        match Document::from_bytes(Arc::new(bytes.clone())) {
            Ok(d) => {
                self.finish_open_tab(path, bytes, Arc::new(d), Vec::new(), open_sign_after);
            }
            Err(PdfError::Encrypted(_)) => {
                self.password_dialog.open_for(path, bytes, open_sign_after);
            }
            Err(e) => {
                let msg = self.tr.t_fmt(TextKey::ErrorOpen, &[("msg", &e.to_string())]);
                self.show_toast(msg, false);
            }
        }
    }

    pub fn open_pdf_bytes_with_password(
        &mut self,
        path: PathBuf,
        bytes: Vec<u8>,
        password: &[u8],
        open_sign_after: bool,
    ) -> bool {
        match Document::from_bytes_with_options(
            Arc::new(bytes.clone()),
            password,
            Limits::default(),
        ) {
            Ok(d) => {
                self.finish_open_tab(path, bytes, Arc::new(d), password.to_vec(), open_sign_after);
                true
            }
            Err(PdfError::Encrypted(_)) => false,
            Err(e) => {
                let msg = self.tr.t_fmt(TextKey::ErrorOpen, &[("msg", &e.to_string())]);
                self.show_toast(msg, false);
                true
            }
        }
    }

    fn finish_open_tab(
        &mut self,
        path: PathBuf,
        bytes: Vec<u8>,
        doc: Arc<Document>,
        password: Vec<u8>,
        open_sign_after: bool,
    ) {
        let file_stamp = FileStamp::of(&path);
        let outline = extract_outline(&doc);
        let verify_report = verify_pdf(&bytes).ok();
        let file_size = bytes.len() as u64;
        let page_count = doc.page_count();
        let title = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "PDF".to_string());

        let saved_pos = self.recent.saved_position(&path);

        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let mut tab =
            DocTab::new(id, Some(path.clone()), title, bytes, doc, outline, verify_report);
        tab.password = password;
        tab.file_stamp = file_stamp;
        tab.set_reading_mode(self.default_reading_mode);
        if let Some((last_page, saved_zoom)) = saved_pos {
            if let Some(z) = saved_zoom {
                tab.set_zoom(z);
            }
            if page_count > 0 && last_page > 0 {
                tab.go_to_page(last_page.min(page_count - 1));
            }
        }
        self.tabs.push(tab);
        self.active_tab = Some(self.tabs.len() - 1);
        self.recent.record(&path, page_count, file_size);

        if open_sign_after {
            let pg = self.tabs.last().map(|t| t.current_page).unwrap_or(0);
            self.sign_dialog.open_for_page(pg);
        }
    }

    pub fn replace_active_tab_bytes(&mut self, bytes: Vec<u8>, path: PathBuf) {
        let Some(idx) = self.active_tab else { return };
        let password = self.tabs.get(idx).map(|t| t.password.clone()).unwrap_or_default();
        let Ok(doc) =
            Document::from_bytes_with_options(Arc::new(bytes.clone()), &password, Limits::default())
        else {
            return;
        };
        self.rebuild_tab(idx, path, bytes, Arc::new(doc));
    }

    /// Re-read tab `idx` from disk, keeping the view (page, scroll, zoom, history, search).
    /// Automatic reloads (`manual == false`) never discard unsaved annotations or form input.
    pub fn reload_tab(&mut self, idx: usize, manual: bool) {
        let Some(tab) = self.tabs.get(idx) else { return };
        let Some(path) = tab.path.clone() else { return };
        let has_unsaved = tab.has_form_changes()
            || (!tab.annotations.is_empty() && !tab.annotations_saved);
        if !manual && has_unsaved {
            let msg = self
                .tr
                .t_fmt(TextKey::ReloadChangedUnsaved, &[("file", &tab.title)]);
            self.show_toast(msg, false);
            return;
        }
        let password = tab.password.clone();
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                let msg = self.tr.t_fmt(TextKey::ErrorOpen, &[("msg", &e.to_string())]);
                self.show_toast(msg, false);
                return;
            }
        };
        match Document::from_bytes_with_options(Arc::new(bytes.clone()), &password, Limits::default())
        {
            Ok(doc) => {
                self.rebuild_tab(idx, path, bytes, Arc::new(doc));
                let title = self.tabs.get(idx).map(|t| t.title.clone()).unwrap_or_default();
                let msg = self.tr.t_fmt(TextKey::ReloadSuccess, &[("file", &title)]);
                self.show_toast(msg, true);
            }
            Err(e) => {
                let msg = self.tr.t_fmt(TextKey::ErrorOpen, &[("msg", &e.to_string())]);
                self.show_toast(msg, false);
            }
        }
    }

    /// Replace tab `idx` with a freshly parsed document while preserving its view state.
    fn rebuild_tab(&mut self, idx: usize, path: PathBuf, bytes: Vec<u8>, doc: Arc<Document>) {
        let Some(old) = self.tabs.get_mut(idx) else { return };
        let outline = extract_outline(&doc);
        let verify_report = verify_pdf(&bytes).ok();
        let file_size = bytes.len() as u64;
        let page_count = doc.page_count();
        let title = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "PDF".to_string());

        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let mut tab =
            DocTab::new(id, Some(path.clone()), title, bytes, doc, outline, verify_report);
        tab.password = std::mem::take(&mut old.password);
        tab.file_stamp = FileStamp::of(&path);
        tab.zoom_pct = old.zoom_pct;
        tab.extra_rot = old.extra_rot;
        tab.layout_mode = old.layout_mode;
        tab.reading_mode = old.reading_mode;
        tab.hand_tool = old.hand_tool;
        tab.sig_banner_dismissed = old.sig_banner_dismissed;
        if page_count > 0 {
            let keep_page = old.current_page.min(page_count - 1);
            if page_count == old.page_count {
                tab.current_page = keep_page;
                tab.page_input_buf = tab.page_label(keep_page);
                tab.scroll_offset_x = old.scroll_offset_x;
                tab.scroll_offset_y = old.scroll_offset_y;
                tab.restore_scroll = Some((old.scroll_offset_x, old.scroll_offset_y));
            } else {
                tab.go_to_page(keep_page);
            }
            tab.nav_back = old.nav_back.iter().copied().filter(|&p| p < page_count).collect();
            tab.nav_forward =
                old.nav_forward.iter().copied().filter(|&p| p < page_count).collect();
        }
        tab.search_open = old.search_open;
        tab.search_query = std::mem::take(&mut old.search_query);
        tab.search_opts = old.search_opts;
        if tab.search_open {
            tab.refresh_search(old.search_current);
        }
        *old = tab;
        self.recent.record(&path, page_count, file_size);
    }

    fn sync_file_watcher(&mut self) {
        let watched: Vec<(PathBuf, Option<FileStamp>)> = self
            .tabs
            .iter()
            .filter_map(|t| t.path.clone().map(|p| (p, t.file_stamp)))
            .collect();
        if watched != self.last_watched {
            self.file_watcher.set_watched(watched.clone());
            self.last_watched = watched;
        }
    }

    pub fn close_tab(&mut self, idx: usize) {
        if idx >= self.tabs.len() {
            return;
        }
        let closed = self.tabs.remove(idx);
        if let Some(ref path) = closed.path {
            self.recent
                .update_position(path, closed.current_page, closed.zoom_pct);
        }
        if self.tabs.is_empty() {
            self.active_tab = None;
            self.slideshow = false;
        } else if let Some(active) = self.active_tab {
            if active == idx {
                self.active_tab = Some(idx.min(self.tabs.len() - 1));
            } else if active > idx {
                self.active_tab = Some(active - 1);
            }
        }
    }

    pub fn save_copy_active_tab(&mut self) {
        let Some(idx) = self.active_tab else { return };
        let Some(tab) = self.tabs.get(idx) else { return };
        if tab.has_form_changes() {
            self.save_filled_form_copy_active_tab();
            return;
        }
        if !tab.annotations.is_empty() {
            self.save_annotated_copy_active_tab();
            return;
        }
        let default_name = tab
            .path
            .as_ref()
            .and_then(|p| p.file_stem())
            .map(|s| format!("{}_copy.pdf", s.to_string_lossy()))
            .unwrap_or_else(|| "document_copy.pdf".to_string());
        if let Some(save_path) = rfd::FileDialog::new()
            .set_file_name(&default_name)
            .add_filter("PDF", &["pdf"])
            .save_file()
        {
            match std::fs::write(&save_path, &tab.raw_bytes) {
                Ok(()) => {
                    let msg = self.tr.t(TextKey::SaveCopySuccess).to_string();
                    self.show_toast(msg, true);
                }
                Err(e) => {
                    let msg = self.tr.t_fmt(TextKey::ErrorSave, &[("msg", &e.to_string())]);
                    self.show_toast(msg, false);
                }
            }
        }
    }

    pub fn save_annotated_copy_active_tab(&mut self) {
        let Some(idx) = self.active_tab else { return };
        let Some(tab) = self.tabs.get(idx) else { return };
        if tab.annotations.is_empty() {
            let msg = self.tr.t(TextKey::AnnotationNothingToSave).to_string();
            self.show_toast(msg, false);
            return;
        }

        let modified_bytes = match build_modified_pdf_bytes(tab) {
            Ok(bytes) => bytes,
            Err(err) => {
                let msg = self
                    .tr
                    .t_fmt(TextKey::ErrorSave, &[("msg", &err.to_string())]);
                self.show_toast(msg, false);
                return;
            }
        };

        let default_name = tab
            .path
            .as_ref()
            .and_then(|path| path.file_stem())
            .map(|stem| format!("{}_annotated.pdf", stem.to_string_lossy()))
            .unwrap_or_else(|| "annotated.pdf".to_string());
        let source_path = tab.path.clone();
        if let Some(save_path) = rfd::FileDialog::new()
            .set_file_name(&default_name)
            .add_filter("PDF", &["pdf"])
            .save_file()
        {
            if source_path
                .as_ref()
                .is_some_and(|source| paths_equal(source, &save_path))
            {
                let msg = self.tr.t_fmt(
                    TextKey::ErrorSave,
                    &[("msg", "choose a different path to preserve the original PDF")],
                );
                self.show_toast(msg, false);
                return;
            }
            match std::fs::write(&save_path, &modified_bytes) {
                Ok(()) => {
                    if let Some(tab) = self.tabs.get_mut(idx) {
                        tab.annotations_saved = true;
                    }
                    let msg = self.tr.t(TextKey::AnnotationSaveSuccess).to_string();
                    self.show_toast(msg, true);
                }
                Err(err) => {
                    let msg = self
                        .tr
                        .t_fmt(TextKey::ErrorSave, &[("msg", &err.to_string())]);
                    self.show_toast(msg, false);
                }
            }
        }
    }

    pub fn save_filled_form_copy_active_tab(&mut self) {
        let Some(idx) = self.active_tab else { return };
        let Some(tab) = self.tabs.get(idx) else { return };
        if !tab.has_form_changes() {
            let msg = self.tr.t(TextKey::FormNothingToSave).to_string();
            self.show_toast(msg, false);
            return;
        }

        let modified_bytes = match build_modified_pdf_bytes(tab) {
            Ok(bytes) => bytes,
            Err(err) => {
                let msg = self
                    .tr
                    .t_fmt(TextKey::ErrorSave, &[("msg", &err.to_string())]);
                self.show_toast(msg, false);
                return;
            }
        };

        let default_name = tab
            .path
            .as_ref()
            .and_then(|path| path.file_stem())
            .map(|stem| format!("{}_filled.pdf", stem.to_string_lossy()))
            .unwrap_or_else(|| "filled.pdf".to_string());
        let source_path = tab.path.clone();
        if let Some(save_path) = rfd::FileDialog::new()
            .set_file_name(&default_name)
            .add_filter("PDF", &["pdf"])
            .save_file()
        {
            if source_path
                .as_ref()
                .is_some_and(|source| paths_equal(source, &save_path))
            {
                let msg = self.tr.t_fmt(
                    TextKey::ErrorSave,
                    &[("msg", "choose a different path to preserve the original PDF")],
                );
                self.show_toast(msg, false);
                return;
            }
            match std::fs::write(&save_path, &modified_bytes) {
                Ok(()) => {
                    let msg = self.tr.t(TextKey::FormSaveSuccess).to_string();
                    self.show_toast(msg, true);
                }
                Err(err) => {
                    let msg = self
                        .tr
                        .t_fmt(TextKey::ErrorSave, &[("msg", &err.to_string())]);
                    self.show_toast(msg, false);
                }
            }
        }
    }

    pub fn set_slideshow(&mut self, ctx: &egui::Context, enabled: bool) {
        let next = enabled && self.active_tab.is_some();
        if self.slideshow != next {
            self.slideshow = next;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(next));
        }
    }

    pub fn dispatch_render(&self, tab_id: u64, doc: Arc<Document>, key: CacheKey, max_side: u32) {
        let _ = self.tx.send(RenderRequest {
            tab_id,
            doc,
            key,
            max_side: max_side.clamp(64, 4096),
        });
    }

    fn drain_responses(&mut self, ctx: &egui::Context) {
        // Incoming single-instance IPC requests
        let mut ipc_paths = Vec::new();
        let mut ipc_ping = false;
        while let Ok(item) = self.ipc_rx.try_recv() {
            ipc_ping = true;
            if let Some(p) = item {
                ipc_paths.push(p);
            }
        }
        if ipc_ping {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            for p in ipc_paths {
                self.open_file_path(p, false);
            }
        }

        // Open files changed on disk
        let mut changed: Vec<PathBuf> = Vec::new();
        while let Ok(p) = self.file_watcher.rx.try_recv() {
            changed.push(p);
        }
        for p in changed {
            let tabs: Vec<usize> = self
                .tabs
                .iter()
                .enumerate()
                .filter(|(_, t)| {
                    t.path.as_deref().is_some_and(|tp| paths_equal(tp, &p))
                        && t.file_stamp != FileStamp::of(&p)
                })
                .map(|(i, _)| i)
                .collect();
            for i in tabs {
                self.reload_tab(i, false);
            }
        }

        // Completed background print jobs
        while let Ok(res) = self.print_rx.try_recv() {
            self.print_in_progress = false;
            if res.cancelled {
                continue;
            }
            if let Some(err) = res.error {
                let msg = self.tr.t_fmt(TextKey::PrintError, &[("msg", &err)]);
                self.show_toast(msg, false);
            } else {
                let c = res.printed_pages.to_string();
                let msg = self.tr.t_fmt(TextKey::PrintSuccess, &[("count", &c)]);
                self.show_toast(msg, true);
            }
        }

        #[cfg(not(target_os = "windows"))]
        while let Ok(response) = self.print_options_rx.try_recv() {
            self.print_options.apply_response(response);
        }

        let mut pending_error: Option<String> = None;
        while let Ok(resp) = self.rx.try_recv() {
            let Some(tab) = self.tabs.iter_mut().find(|t| t.id == resp.tab_id) else {
                continue;
            };
            tab.pending_keys.remove(&resp.key);
            if let Some(err) = resp.error {
                if !resp.key.is_thumb {
                    let p = (resp.key.page_idx + 1).to_string();
                    pending_error = Some(
                        self.tr
                            .t_fmt(TextKey::ErrorRender, &[("page", &p), ("msg", &err)]),
                    );
                }
                continue;
            }
            let image = ColorImage::from_rgba_unmultiplied(
                [resp.width as usize, resp.height as usize],
                &resp.rgba,
            );
            let tex = ctx.load_texture(
                format!(
                    "t{}_p{}_z{}_r{}_m{:?}_th{}",
                    resp.tab_id,
                    resp.key.page_idx,
                    resp.key.zoom_pct,
                    resp.key.extra_rot,
                    resp.key.reading_mode,
                    resp.key.is_thumb
                ),
                image,
                TextureOptions::LINEAR,
            );
            tab.insert_texture(resp.key, tex);
            if !resp.key.is_thumb {
                tab.last_render_ms = Some(resp.elapsed_ms);
            }
        }
        if let Some(msg) = pending_error {
            self.show_toast(msg, false);
        }
    }

    fn handle_shortcuts_and_drop(&mut self, ctx: &egui::Context) {
        if self.print_options.open || self.annotation_note.is_some() {
            return;
        }

        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .filter(|p| is_pdf_path(p))
                .collect()
        });
        for p in dropped {
            self.open_file_path(p, false);
        }

        if self.password_dialog.open {
            return;
        }

        if self.sig_place_mode {
            if ctx.input(|i| i.key_pressed(Key::Escape)) {
                self.sig_place_mode = false;
                self.sig_place_drag = None;
                self.sign_dialog.open = true;
            }
            return;
        }

        if self.sign_dialog.open {
            if ctx.input(|i| i.key_pressed(Key::Escape)) {
                self.sign_dialog.open = false;
            }
            return;
        }

        if self.trust_dialog.open {
            if ctx.input(|i| i.key_pressed(Key::Escape)) {
                self.trust_dialog.open = false;
            }
            return;
        }

        if self.shortcuts_open {
            if ctx.input(|i| i.key_pressed(Key::Escape) || i.key_pressed(Key::F1)) {
                self.shortcuts_open = false;
            }
            return;
        }
        if ctx.input(|i| i.key_pressed(Key::F1)) {
            self.shortcuts_open = true;
            return;
        }

        let wants_kb = ctx.egui_wants_keyboard_input();
        let (
            ctrl_o,
            ctrl_w,
            ctrl_s,
            ctrl_p,
            ctrl_f,
            ctrl_g,
            ctrl_a,
            ctrl_c,
            f3_next,
            f3_prev,
            ctrl_tab,
            ctrl_shift_tab,
            ctrl_plus,
            ctrl_minus,
            ctrl_0,
            next,
            prev,
            home,
            end,
            f11,
            esc,
            nav_back,
            nav_forward,
            f5,
        ) = ctx.input(|i| {
            let cmd = i.modifiers.ctrl || i.modifiers.mac_cmd;
            let alt = i.modifiers.alt;
            (
                cmd && i.key_pressed(Key::O),
                cmd && i.key_pressed(Key::W),
                cmd && i.key_pressed(Key::S),
                cmd && i.key_pressed(Key::P),
                cmd && i.key_pressed(Key::F),
                cmd && i.key_pressed(Key::G),
                cmd && i.key_pressed(Key::A),
                cmd && i.key_pressed(Key::C),
                !i.modifiers.shift && i.key_pressed(Key::F3),
                i.modifiers.shift && i.key_pressed(Key::F3),
                cmd && !i.modifiers.shift && i.key_pressed(Key::Tab),
                cmd && i.modifiers.shift && i.key_pressed(Key::Tab),
                cmd && (i.key_pressed(Key::Plus) || i.key_pressed(Key::Equals)),
                cmd && i.key_pressed(Key::Minus),
                cmd && i.key_pressed(Key::Num0),
                !wants_kb
                    && (i.key_pressed(Key::PageDown) || (!alt && i.key_pressed(Key::ArrowRight))),
                !wants_kb
                    && (i.key_pressed(Key::PageUp) || (!alt && i.key_pressed(Key::ArrowLeft))),
                !wants_kb && i.key_pressed(Key::Home),
                !wants_kb && i.key_pressed(Key::End),
                i.key_pressed(Key::F11),
                i.key_pressed(Key::Escape),
                (!wants_kb && alt && i.key_pressed(Key::ArrowLeft))
                    || (cfg!(target_os = "macos") && cmd && i.key_pressed(Key::OpenBracket))
                    || i.pointer.button_pressed(egui::PointerButton::Extra1),
                (!wants_kb && alt && i.key_pressed(Key::ArrowRight))
                    || (cfg!(target_os = "macos") && cmd && i.key_pressed(Key::CloseBracket))
                    || i.pointer.button_pressed(egui::PointerButton::Extra2),
                i.key_pressed(Key::F5),
            )
        });

        if ctrl_o {
            self.prompt_open_file(false);
        }
        if ctrl_w {
            if let Some(i) = self.active_tab {
                self.close_tab(i);
            }
        }
        if ctrl_s && self.active_tab.is_some() {
            self.save_copy_active_tab();
        }
        if ctrl_p && self.active_tab.is_some() {
            self.print_active_tab(ctx);
        }
        if ctrl_c && !wants_kb {
            self.copy_active_selection(ctx);
        }
        if ctrl_tab && !self.tabs.is_empty() {
            let next_i = match self.active_tab {
                Some(i) => (i + 1) % self.tabs.len(),
                None => 0,
            };
            self.active_tab = Some(next_i);
        }
        if ctrl_shift_tab && !self.tabs.is_empty() {
            let prev_i = match self.active_tab {
                Some(i) => (i + self.tabs.len() - 1) % self.tabs.len(),
                None => self.tabs.len() - 1,
            };
            self.active_tab = Some(prev_i);
        }
        if f11 && self.active_tab.is_some() {
            self.set_slideshow(ctx, !self.slideshow);
        }
        if f5 {
            if let Some(i) = self.active_tab {
                self.reload_tab(i, true);
            }
        }

        let mut exit_slideshow = false;
        if let Some(idx) = self.active_tab {
            if let Some(tab) = self.tabs.get_mut(idx) {
                if ctrl_f {
                    tab.search_open = true;
                    tab.search_focus_req = true;
                    if let Some(sel) = tab.selected_text().map(str::to_owned) {
                        if !sel.contains('\n') && sel.len() <= 80 {
                            tab.search_query = sel;
                            tab.run_search();
                        }
                    }
                }
                if ctrl_g {
                    tab.page_input_focus_req = true;
                }
                if nav_back {
                    tab.go_back();
                }
                if nav_forward {
                    tab.go_forward();
                }
                if ctrl_a && !wants_kb {
                    tab.select_all_on_page(tab.current_page);
                }
                if f3_next && tab.search_open {
                    tab.search_next();
                }
                if f3_prev && tab.search_open {
                    tab.search_prev();
                }
                if esc {
                    if wants_kb {
                        if let Some(fid) = ctx.memory(|m| m.focused()) {
                            ctx.memory_mut(|m| m.surrender_focus(fid));
                        }
                    } else if tab.annotation_tool != AnnotationTool::None {
                        tab.annotation_tool = AnnotationTool::None;
                    } else if tab.search_open {
                        tab.close_search();
                    } else if tab.selection.is_some() {
                        tab.selection = None;
                    } else if self.slideshow {
                        exit_slideshow = true;
                    }
                }
                if ctrl_plus {
                    tab.set_zoom(tab.zoom_pct.saturating_add(25));
                }
                if ctrl_minus {
                    tab.set_zoom(tab.zoom_pct.saturating_sub(25));
                }
                if ctrl_0 {
                    tab.set_zoom(100);
                }
                if next && tab.page_count > 0 {
                    tab.go_to_page(tab.current_page.saturating_add(1));
                }
                if prev && tab.page_count > 0 {
                    tab.go_to_page(tab.current_page.saturating_sub(1));
                }
                if home && tab.page_count > 0 {
                    tab.jump_to_page(0);
                }
                if end && tab.page_count > 0 {
                    tab.jump_to_page(tab.page_count - 1);
                }
            }
        } else if esc && self.slideshow {
            exit_slideshow = true;
        }
        if exit_slideshow {
            self.set_slideshow(ctx, false);
        }
    }

    fn render_toast(&mut self, ctx: &egui::Context, palette: &crate::theme::AppPalette) {
        let Some((msg, ok, until)) = self.toast.clone() else {
            return;
        };
        if Instant::now() >= until {
            self.toast = None;
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(250));
        let col = if ok {
            palette.status_ok
        } else {
            palette.status_err
        };
        egui::Area::new(egui::Id::unique("toast_area"))
            .anchor(egui::Align2::CENTER_BOTTOM, [0.0, -52.0])
            .interactable(false)
            .show(ctx, |ui| {
                egui::Frame::default()
                    .fill(palette.surface)
                    .stroke(Stroke::new(1.0_f32, col.linear_multiply(0.75)))
                    .corner_radius(CornerRadius::same(18))
                    .shadow(palette.card_shadow)
                    .inner_margin(Margin::symmetric(16, 8))
                    .show(ui, |ui| {
                        ui.label(rich_semibold(msg, 13.0, col));
                    });
            });
    }
}

impl eframe::App for AzaharPdfApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.applied_dark_mode != Some(self.dark_mode) {
            self.palette = apply_theme(&ctx, self.dark_mode);
            self.applied_dark_mode = Some(self.dark_mode);
        }
        let palette = self.palette;

        // Keep native window title in sync
        let app_title = self.tr.t(TextKey::AppTitle);
        let desired_title = match self.active_tab.and_then(|i| self.tabs.get(i)) {
            Some(tab) if !tab.title.is_empty() => format!("{} — {app_title}", tab.title),
            _ => app_title.to_string(),
        };
        if desired_title != self.last_window_title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(desired_title.clone()));
            self.last_window_title = desired_title;
        }

        self.drain_responses(&ctx);
        self.trust_checker.poll(&mut self.tabs, &ctx);
        self.handle_shortcuts_and_drop(&ctx);

        render_top_chrome(self, ui, &palette);
        if self.active_tab.is_some() {
            render_bottom_bar(self, ui, &palette);
            render_left_rail_and_sidebar(self, ui, &palette);
            render_viewport(self, ui, &palette);
        } else {
            render_home(self, ui, &palette);
        }

        self.sync_file_watcher();
        render_sign_dialog(self, &ctx, &palette);
        crate::trust_dialog::render_trust_dialog(self, &ctx, &palette);
        render_shortcuts_dialog(&mut self.shortcuts_open, &self.tr, &palette, &ctx);
        match render_password_dialog(&mut self.password_dialog, &self.tr, &palette, &ctx) {
            PasswordDialogAction::Submit {
                path,
                bytes,
                password,
                open_sign_after,
            } => {
                if self.open_pdf_bytes_with_password(
                    path,
                    bytes,
                    password.as_bytes(),
                    open_sign_after,
                ) {
                    self.password_dialog.close();
                } else {
                    self.password_dialog.mark_wrong_password();
                }
            }
            PasswordDialogAction::Cancel => {
                self.password_dialog.close();
            }
            PasswordDialogAction::None => {}
        }
        match render_print_options_dialog(&mut self.print_options, &self.tr, &ctx) {
            PrintOptionsAction::Print {
                page_range,
                tab_id,
                settings,
            } => self.start_print_job(&ctx, page_range, Some(tab_id), settings),
            #[cfg(not(target_os = "windows"))]
            PrintOptionsAction::QueryPaper {
                session_id,
                request_id,
                printer,
            } => {
                if let Err(err) = spawn_paper_query(
                    session_id,
                    request_id,
                    printer,
                    self.print_options_tx.clone(),
                    ctx.clone(),
                ) {
                    self.print_options
                        .set_paper_query_error(session_id, request_id, err);
                }
            }
            PrintOptionsAction::Cancel | PrintOptionsAction::None => {}
        }
        self.render_toast(&ctx, &palette);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        let mut changed = false;
        for tab in &self.tabs {
            if let Some(ref path) = tab.path {
                if self
                    .recent
                    .update_position_no_save(path, tab.current_page, tab.zoom_pct)
                {
                    changed = true;
                }
            }
        }
        if changed {
            self.recent.save();
        }
        self.save_prefs();
    }
}

fn build_modified_pdf_bytes(tab: &DocTab) -> azahar_sign::Result<Vec<u8>> {
    let mut bytes = tab.raw_bytes.clone();
    if tab.has_form_changes() {
        bytes = fill_form_fields(&bytes, &tab.form_fields)?;
    }
    if !tab.annotations.is_empty() {
        let mut annotations = Vec::with_capacity(tab.annotations.len());
        for annotation in &tab.annotations {
            let page = tab.doc.page_info(annotation.page_idx).map_err(|_| {
                azahar_sign::SignError::InvalidPdf("could not read the annotated page".to_string())
            })?;
            let quads = |rects: &[[f32; 4]]| {
                rects
                    .iter()
                    .map(|&rect| {
                        let pdf = pdf_rect_from_norm(&page, rect);
                        [
                            pdf[0], pdf[3], pdf[2], pdf[3], pdf[0], pdf[1], pdf[2], pdf[1],
                        ]
                    })
                    .collect::<Vec<_>>()
            };
            let kind = match &annotation.kind {
                PendingAnnotationKind::Highlight { rects } => {
                    PdfAnnotationKind::Highlight { quads: quads(rects) }
                }
                PendingAnnotationKind::Underline { rects } => {
                    PdfAnnotationKind::Underline { quads: quads(rects) }
                }
                PendingAnnotationKind::StrikeOut { rects } => {
                    PdfAnnotationKind::StrikeOut { quads: quads(rects) }
                }
                PendingAnnotationKind::Ink { points } => PdfAnnotationKind::Ink {
                    points: points
                        .iter()
                        .map(|&[x, y]| {
                            let pdf = pdf_rect_from_norm(&page, [x, y, x, y]);
                            [pdf[0], pdf[1]]
                        })
                        .collect(),
                },
                PendingAnnotationKind::TextNote { point, contents } => {
                    let (w_pt, h_pt) = page.size_pt();
                    let dw = (20.0 / w_pt.max(1.0)) as f32;
                    let dh = (20.0 / h_pt.max(1.0)) as f32;
                    let x0 = point[0].clamp(0.0, (1.0 - dw).max(0.0));
                    let y0 = point[1].clamp(0.0, (1.0 - dh).max(0.0));
                    let x1 = (x0 + dw).min(1.0);
                    let y1 = (y0 + dh).min(1.0);
                    PdfAnnotationKind::TextNote {
                        rect: pdf_rect_from_norm(&page, [x0, y0, x1, y1]),
                        contents: contents.clone(),
                    }
                }
            };
            annotations.push(PdfAnnotation {
                page_index: annotation.page_idx,
                kind,
            });
        }
        bytes = add_annotations(&bytes, &annotations)?;
    }
    Ok(bytes)
}

fn is_pdf_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
}
