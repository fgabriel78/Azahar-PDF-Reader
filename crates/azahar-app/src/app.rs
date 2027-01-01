use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use azahar_engine::{pdf_rect_from_norm, Document, Limits, PdfError};
use azahar_i18n::{TextKey, Translator};
use azahar_sign::{
    add_annotations, fill_form_fields, read_attachment, remove_annotations, verify_pdf,
    PdfAnnotation, PdfAnnotationKind,
};
use eframe::egui::{self, ColorImage, CornerRadius, Key, Margin, Stroke, TextureHandle, TextureOptions};

use crate::bottom_bar::render_bottom_bar;
use crate::confirm_dialog::{render_confirm_dialog, ConfirmChoice, ConfirmDialog, ConfirmKind};
use crate::document_tab::{
    AnnotationTool, CacheKey, DocTab, FitMode, NoteDraft, PendingAnnotationKind,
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
use crate::settings_dialog::render_settings_dialog;
use crate::sign_dialog::{render_sign_dialog, SignDialogState};
use crate::system_actions;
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

/// Result of a background snapshot / page export job.
pub enum ImageJobResult {
    Clipboard(ColorImage),
    Saved(PathBuf),
    Failed(String),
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
    pub pending_confirm: Option<ConfirmDialog>,
    pub settings_open: bool,
    quit_requested: bool,

    pub tabs: Vec<DocTab>,
    pub active_tab: Option<usize>,
    next_tab_id: u64,

    pub app_icon_tex: Option<TextureHandle>,
    last_window_title: String,
    toast: Option<(String, bool, Instant)>,
    palette: AppPalette,
    applied_theme: Option<(bool, bool)>,
    image_tx: Sender<ImageJobResult>,
    image_rx: Receiver<ImageJobResult>,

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
        let (image_tx, image_rx) = mpsc::channel::<ImageJobResult>();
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
            pending_confirm: None,
            settings_open: false,
            quit_requested: false,
            tabs: Vec::new(),
            active_tab: None,
            next_tab_id: 1,
            app_icon_tex,
            last_window_title: "Azahar PDF Reader".to_string(),
            toast: None,
            palette: AppPalette::for_mode(dark_mode, false),
            applied_theme: None,
            image_tx,
            image_rx,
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
            if tab.has_pending_changes() {
                if let Ok(mod_bytes) = build_modified_pdf_bytes(tab, &self.prefs.effective_author()) {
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
        match self.prefs.default_zoom.as_str() {
            "width" => tab.pending_fit = Some(FitMode::Width),
            "page" => tab.pending_fit = Some(FitMode::Page),
            "100" => tab.set_zoom(100),
            _ => {}
        }
        if let Some((last_page, saved_zoom)) = saved_pos {
            if let (Some(z), "remember") = (saved_zoom, self.prefs.default_zoom.as_str()) {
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
        if !manual && tab.has_unsaved_changes() {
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

    /// Close a tab, asking first when it has unsaved annotations or form input.
    pub fn request_close_tab(&mut self, idx: usize) {
        let Some(tab) = self.tabs.get(idx) else { return };
        if tab.has_unsaved_changes() {
            self.active_tab = Some(idx);
            self.pending_confirm = Some(ConfirmDialog::new(ConfirmKind::CloseUnsaved {
                tab_id: tab.id,
                title: tab.title.clone(),
            }));
        } else {
            self.close_tab(idx);
        }
    }

    fn tab_index_by_id(&self, tab_id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == tab_id)
    }

    /// Ctrl+S: write the changes into the open file (incremental update, atomic replace).
    pub fn save_active_tab(&mut self) {
        let Some(idx) = self.active_tab else { return };
        let Some(tab) = self.tabs.get(idx) else { return };
        if tab.path.is_none() {
            self.save_copy_active_tab();
            return;
        }
        if !tab.has_pending_changes() {
            let msg = self.tr.t(TextKey::SaveNothingToSave).to_string();
            self.show_toast(msg, true);
            return;
        }
        let missing = tab.missing_required_fields();
        if !missing.is_empty() {
            self.pending_confirm = Some(ConfirmDialog::new(ConfirmKind::SaveMissingRequired {
                tab_id: tab.id,
                copy: false,
                fields: missing,
            }));
            return;
        }
        self.save_tab_in_place(idx);
    }

    /// Ctrl+Shift+S: write the document (with any pending changes) to a new file.
    pub fn save_copy_active_tab(&mut self) {
        let Some(idx) = self.active_tab else { return };
        let Some(tab) = self.tabs.get(idx) else { return };
        let missing = if tab.has_pending_changes() {
            tab.missing_required_fields()
        } else {
            Vec::new()
        };
        if !missing.is_empty() {
            self.pending_confirm = Some(ConfirmDialog::new(ConfirmKind::SaveMissingRequired {
                tab_id: tab.id,
                copy: true,
                fields: missing,
            }));
            return;
        }
        self.save_tab_copy(idx);
    }

    fn modified_bytes_or_toast(&mut self, idx: usize) -> Option<Vec<u8>> {
        let author = self.prefs.effective_author();
        let tab = self.tabs.get(idx)?;
        match build_modified_pdf_bytes(tab, &author) {
            Ok(bytes) => Some(bytes),
            Err(err) => {
                let msg = self
                    .tr
                    .t_fmt(TextKey::ErrorSave, &[("msg", &err.to_string())]);
                self.show_toast(msg, false);
                None
            }
        }
    }

    fn save_tab_in_place(&mut self, idx: usize) -> bool {
        let Some(path) = self.tabs.get(idx).and_then(|t| t.path.clone()) else {
            return self.save_tab_copy(idx);
        };
        let Some(bytes) = self.modified_bytes_or_toast(idx) else {
            return false;
        };
        if let Err(err) = write_file_atomically(&path, &bytes) {
            let msg = self.tr.t_fmt(TextKey::ErrorSave, &[("msg", &err)]);
            self.show_toast(msg, false);
            return false;
        }
        let password = self.tabs[idx].password.clone();
        match Document::from_bytes_with_options(Arc::new(bytes.clone()), &password, Limits::default())
        {
            Ok(doc) => self.rebuild_tab(idx, path, bytes, Arc::new(doc)),
            Err(_) => self.reload_tab(idx, true),
        }
        let msg = self.tr.t(TextKey::SaveSuccess).to_string();
        self.show_toast(msg, true);
        true
    }

    fn save_tab_copy(&mut self, idx: usize) -> bool {
        let Some(tab) = self.tabs.get(idx) else { return false };
        let has_changes = tab.has_pending_changes();
        let source_path = tab.path.clone();
        let default_name = source_path
            .as_ref()
            .and_then(|p| p.file_stem())
            .map(|s| format!("{}_copy.pdf", s.to_string_lossy()))
            .unwrap_or_else(|| "document_copy.pdf".to_string());
        let bytes = if has_changes {
            match self.modified_bytes_or_toast(idx) {
                Some(bytes) => bytes,
                None => return false,
            }
        } else {
            self.tabs[idx].raw_bytes.clone()
        };
        let mut dialog = rfd::FileDialog::new()
            .set_file_name(&default_name)
            .add_filter("PDF", &["pdf"]);
        if let Some(dir) = source_path.as_ref().and_then(|p| p.parent()) {
            dialog = dialog.set_directory(dir);
        }
        let Some(save_path) = dialog.save_file() else {
            return false;
        };
        if source_path
            .as_ref()
            .is_some_and(|source| paths_equal(source, &save_path))
        {
            let msg = self.tr.t(TextKey::SaveCopySamePath).to_string();
            self.show_toast(msg, false);
            return false;
        }
        match write_file_atomically(&save_path, &bytes) {
            Ok(()) => {
                if has_changes {
                    if let Some(tab) = self.tabs.get_mut(idx) {
                        tab.changes_saved = true;
                    }
                }
                let msg = self.tr.t(TextKey::SaveCopySuccess).to_string();
                self.show_toast(msg, true);
                true
            }
            Err(err) => {
                let msg = self.tr.t_fmt(TextKey::ErrorSave, &[("msg", &err)]);
                self.show_toast(msg, false);
                false
            }
        }
    }

    /// Re-create the displayed document after deleting annotations or toggling layers.
    pub fn rebuild_tab_view(&mut self, idx: usize) {
        let new_id = self.next_tab_id;
        self.next_tab_id += 1;
        let Some(tab) = self.tabs.get_mut(idx) else { return };
        if let Err(err) = tab.rebuild_view(new_id) {
            let msg = self.tr.t_fmt(TextKey::ErrorOpen, &[("msg", &err)]);
            self.show_toast(msg, false);
        }
    }

    /// Hide an annotation stored in the file; it is removed from the PDF on save.
    pub fn delete_existing_annotation(&mut self, idx: usize, page: usize, obj_ref: azahar_engine::ObjRef) {
        let Some(tab) = self.tabs.get_mut(idx) else { return };
        if tab.deleted_annotations.contains(&(page, obj_ref)) {
            return;
        }
        tab.deleted_annotations.push((page, obj_ref));
        tab.changes_saved = false;
        self.rebuild_tab_view(idx);
    }

    /// Undo the last annotation change: remove the newest pending annotation, otherwise
    /// restore the most recently deleted one.
    pub fn undo_annotation(&mut self, idx: usize) {
        let Some(tab) = self.tabs.get_mut(idx) else { return };
        if !tab.annotations.is_empty() {
            let last = tab.annotations.len() - 1;
            tab.remove_pending_annotation(last);
        } else if tab.deleted_annotations.pop().is_some() {
            self.rebuild_tab_view(idx);
        }
    }

    pub fn delete_selected_annotation(&mut self) {
        let Some(idx) = self.active_tab else { return };
        let Some(tab) = self.tabs.get_mut(idx) else { return };
        if let Some(sel) = tab.selected_annotation {
            tab.remove_pending_annotation(sel);
        }
    }

    pub fn request_open_link(&mut self, url: String) {
        if !system_actions::is_safe_uri(&url) {
            return;
        }
        if self.prefs.confirm_links {
            self.pending_confirm = Some(ConfirmDialog::new(ConfirmKind::OpenLink { url }));
        } else {
            system_actions::open_uri(&url);
        }
    }

    pub fn request_open_attachment(&mut self, idx: usize, att_index: usize) {
        let Some(tab) = self.tabs.get_mut(idx) else { return };
        let list = tab.attachments();
        let Some(att) = list.get(att_index) else { return };
        let name = system_actions::sanitize_file_name(&att.name);
        self.pending_confirm = Some(ConfirmDialog::new(ConfirmKind::OpenAttachment {
            tab_id: tab.id,
            index: att_index,
            dangerous: system_actions::is_dangerous_extension(&name),
            name,
        }));
    }

    fn attachment_bytes(&mut self, idx: usize, att_index: usize) -> Option<(String, Vec<u8>)> {
        let tab = self.tabs.get_mut(idx)?;
        let list = tab.attachments();
        let att = list.get(att_index)?;
        match read_attachment(&tab.doc, att) {
            Ok(bytes) => Some((system_actions::sanitize_file_name(&att.name), bytes)),
            Err(err) => {
                let msg = self
                    .tr
                    .t_fmt(TextKey::AttachmentError, &[("msg", &err.to_string())]);
                self.show_toast(msg, false);
                None
            }
        }
    }

    pub fn save_attachment(&mut self, idx: usize, att_index: usize) {
        let Some((name, bytes)) = self.attachment_bytes(idx, att_index) else {
            return;
        };
        let Some(path) = rfd::FileDialog::new().set_file_name(&name).save_file() else {
            return;
        };
        match std::fs::write(&path, bytes) {
            Ok(()) => {
                let msg = self.tr.t(TextKey::AttachmentSaved).to_string();
                self.show_toast(msg, true);
            }
            Err(err) => {
                let msg = self
                    .tr
                    .t_fmt(TextKey::AttachmentError, &[("msg", &err.to_string())]);
                self.show_toast(msg, false);
            }
        }
    }

    fn open_attachment(&mut self, idx: usize, att_index: usize) {
        let Some((name, bytes)) = self.attachment_bytes(idx, att_index) else {
            return;
        };
        if system_actions::is_dangerous_extension(&name) {
            return;
        }
        let dir = std::env::temp_dir()
            .join("azahar-attachments")
            .join(format!("{}-{}", std::process::id(), self.tabs[idx].id));
        let path = dir.join(&name);
        let result = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&path, bytes));
        match result {
            Ok(()) => system_actions::open_path(&path),
            Err(err) => {
                let msg = self
                    .tr
                    .t_fmt(TextKey::AttachmentError, &[("msg", &err.to_string())]);
                self.show_toast(msg, false);
            }
        }
    }

    pub fn email_active_tab(&mut self) {
        let Some(tab) = self.active_tab.and_then(|i| self.tabs.get(i)) else {
            return;
        };
        let Some(path) = tab.path.clone() else { return };
        let unsaved = tab.has_unsaved_changes();
        let subject = tab.title.clone();
        match system_actions::email_file(&path, &subject) {
            Ok(()) if unsaved => {
                let msg = self.tr.t(TextKey::EmailUnsavedWarning).to_string();
                self.show_toast(msg, false);
            }
            Ok(()) => {}
            Err(err) => {
                let msg = self.tr.t_fmt(TextKey::EmailError, &[("msg", &err)]);
                self.show_toast(msg, false);
            }
        }
    }

    pub fn reveal_active_tab(&mut self) {
        let Some(path) = self
            .active_tab
            .and_then(|i| self.tabs.get(i))
            .and_then(|t| t.path.clone())
        else {
            return;
        };
        if let Err(err) = system_actions::reveal_in_folder(&path) {
            let msg = self.tr.t_fmt(TextKey::ErrorOpen, &[("msg", &err)]);
            self.show_toast(msg, false);
        }
    }

    /// Copy a page area (displayed, rotated normalized coords) to the clipboard as an image.
    pub fn copy_area_as_image(&mut self, ctx: &egui::Context, page_idx: usize, area: [f32; 4]) {
        let Some(tab) = self.active_tab.and_then(|i| self.tabs.get(i)) else {
            return;
        };
        let doc = Arc::clone(&tab.doc);
        let rot = tab.extra_rot;
        let zoom = tab.zoom_pct;
        let tx = self.image_tx.clone();
        let ctx = ctx.clone();
        let _ = thread::Builder::new()
            .name("azahar-snapshot".to_string())
            .spawn(move || {
                // Twice the on-screen resolution (at least 150 dpi) for a crisp paste.
                let scale = (zoom as f64 / 100.0 * 2.0).max(150.0 / 72.0);
                let result = render_page_rgba(&doc, page_idx, rot, scale, 6000).map(
                    |(w, h, rgba)| {
                        let x0 = ((area[0].clamp(0.0, 1.0) * w as f32) as usize).min(w - 1);
                        let y0 = ((area[1].clamp(0.0, 1.0) * h as f32) as usize).min(h - 1);
                        let x1 = ((area[2].clamp(0.0, 1.0) * w as f32).ceil() as usize).clamp(x0 + 1, w);
                        let y1 = ((area[3].clamp(0.0, 1.0) * h as f32).ceil() as usize).clamp(y0 + 1, h);
                        let cw = x1 - x0;
                        let mut out = Vec::with_capacity(cw * (y1 - y0) * 4);
                        for y in y0..y1 {
                            out.extend_from_slice(&rgba[(y * w + x0) * 4..(y * w + x1) * 4]);
                        }
                        ColorImage::from_rgba_unmultiplied([cw, y1 - y0], &out)
                    },
                );
                let _ = tx.send(match result {
                    Ok(img) => ImageJobResult::Clipboard(img),
                    Err(e) => ImageJobResult::Failed(e),
                });
                ctx.request_repaint();
            });
    }

    /// Export one page as a 200 dpi PNG image.
    pub fn export_page_png(&mut self, ctx: &egui::Context, page_idx: usize) {
        let Some(tab) = self.active_tab.and_then(|i| self.tabs.get(i)) else {
            return;
        };
        let stem = tab
            .path
            .as_ref()
            .and_then(|p| p.file_stem())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "page".to_string());
        let mut dialog = rfd::FileDialog::new()
            .set_file_name(format!("{stem}_p{}.png", page_idx + 1))
            .add_filter("PNG", &["png"]);
        if let Some(dir) = tab.path.as_ref().and_then(|p| p.parent()) {
            dialog = dialog.set_directory(dir);
        }
        let Some(path) = dialog.save_file() else { return };
        let doc = Arc::clone(&tab.doc);
        let rot = tab.extra_rot;
        let tx = self.image_tx.clone();
        let ctx = ctx.clone();
        let _ = thread::Builder::new()
            .name("azahar-export".to_string())
            .spawn(move || {
                let result = render_page_rgba(&doc, page_idx, rot, 200.0 / 72.0, 8000)
                    .and_then(|(w, h, rgba)| encode_png(&path, w as u32, h as u32, &rgba));
                let _ = tx.send(match result {
                    Ok(()) => ImageJobResult::Saved(path),
                    Err(e) => ImageJobResult::Failed(e),
                });
                ctx.request_repaint();
            });
    }

    fn handle_confirm_choice(&mut self, kind: ConfirmKind, choice: ConfirmChoice, dont_ask: bool) {
        match kind {
            ConfirmKind::OpenLink { url } => {
                if choice == ConfirmChoice::Primary {
                    if dont_ask {
                        self.prefs.confirm_links = false;
                        self.save_prefs();
                    }
                    system_actions::open_uri(&url);
                }
            }
            ConfirmKind::OpenAttachment { tab_id, index, .. } => {
                let Some(idx) = self.tab_index_by_id(tab_id) else { return };
                match choice {
                    ConfirmChoice::Primary => self.open_attachment(idx, index),
                    ConfirmChoice::Secondary => self.save_attachment(idx, index),
                    ConfirmChoice::Cancel => {}
                }
            }
            ConfirmKind::SaveMissingRequired { tab_id, copy, .. } => {
                if choice == ConfirmChoice::Primary {
                    if let Some(idx) = self.tab_index_by_id(tab_id) {
                        if copy {
                            self.save_tab_copy(idx);
                        } else {
                            self.save_tab_in_place(idx);
                        }
                    }
                }
            }
            ConfirmKind::CloseUnsaved { tab_id, .. } => {
                let Some(idx) = self.tab_index_by_id(tab_id) else { return };
                match choice {
                    ConfirmChoice::Primary => {
                        if self.save_tab_in_place(idx) {
                            self.close_tab(idx);
                        } else {
                            self.quit_requested = false;
                        }
                    }
                    ConfirmChoice::Secondary => self.close_tab(idx),
                    ConfirmChoice::Cancel => self.quit_requested = false,
                }
            }
        }
    }

    /// Intercept window close while documents have unsaved changes and ask tab by tab.
    fn handle_quit_request(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.viewport().close_requested())
            && self.tabs.iter().any(DocTab::has_unsaved_changes)
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.quit_requested = true;
        }
        if !self.quit_requested || self.pending_confirm.is_some() {
            return;
        }
        if let Some(idx) = self.tabs.iter().position(DocTab::has_unsaved_changes) {
            self.request_close_tab(idx);
        } else {
            self.quit_requested = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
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

        while let Ok(res) = self.image_rx.try_recv() {
            match res {
                ImageJobResult::Clipboard(img) => {
                    ctx.copy_image(img);
                    let msg = self.tr.t(TextKey::SnapshotCopied).to_string();
                    self.show_toast(msg, true);
                }
                ImageJobResult::Saved(path) => {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let msg = self.tr.t_fmt(TextKey::ExportPageSuccess, &[("file", &name)]);
                    self.show_toast(msg, true);
                }
                ImageJobResult::Failed(err) => {
                    let msg = self.tr.t_fmt(TextKey::ErrorSave, &[("msg", &err)]);
                    self.show_toast(msg, false);
                }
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
        if self.print_options.open
            || self.annotation_note.is_some()
            || self.pending_confirm.is_some()
            || self.settings_open
        {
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
            ctrl_shift_s,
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
            delete_key,
        ) = ctx.input(|i| {
            let cmd = i.modifiers.ctrl || i.modifiers.mac_cmd;
            let alt = i.modifiers.alt;
            (
                cmd && i.key_pressed(Key::O),
                cmd && i.key_pressed(Key::W),
                cmd && !i.modifiers.shift && i.key_pressed(Key::S),
                cmd && i.modifiers.shift && i.key_pressed(Key::S),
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
                !wants_kb && (i.key_pressed(Key::Delete) || i.key_pressed(Key::Backspace)),
            )
        });

        if ctrl_o {
            self.prompt_open_file(false);
        }
        if ctrl_w {
            if let Some(i) = self.active_tab {
                self.request_close_tab(i);
            }
        }
        if ctrl_s && self.active_tab.is_some() {
            self.save_active_tab();
        }
        if ctrl_shift_s && self.active_tab.is_some() {
            self.save_copy_active_tab();
        }
        if delete_key {
            self.delete_selected_annotation();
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
                        tab.shape_drag = None;
                    } else if tab.selected_annotation.is_some() {
                        tab.selected_annotation = None;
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
        let theme_state = (self.dark_mode, self.prefs.high_contrast);
        if self.applied_theme != Some(theme_state) {
            self.palette = apply_theme(&ctx, self.dark_mode, self.prefs.high_contrast);
            self.applied_theme = Some(theme_state);
        }
        self.handle_quit_request(&ctx);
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
        if self.settings_open && render_settings_dialog(self, &ctx) {
            self.save_prefs();
        }
        if let Some((kind, choice, dont_ask)) =
            render_confirm_dialog(&mut self.pending_confirm, &self.tr, &palette, &ctx)
        {
            self.handle_confirm_choice(kind, choice, dont_ask);
        }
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

/// Apply every pending change (removed annotations, form input, new annotations) to the
/// original bytes as incremental updates.
fn build_modified_pdf_bytes(tab: &DocTab, author: &str) -> azahar_sign::Result<Vec<u8>> {
    let mut bytes = tab.raw_bytes.clone();
    if !tab.deleted_annotations.is_empty() {
        bytes = remove_annotations(&bytes, &tab.deleted_annotations)?;
    }
    if tab.has_form_changes() {
        bytes = fill_form_fields(&bytes, &tab.form_fields)?;
    }
    if !tab.annotations.is_empty() {
        let author = author.trim();
        let mut annotations = Vec::with_capacity(tab.annotations.len());
        for annotation in &tab.annotations {
            let page = tab.doc.page_info(annotation.page_idx).map_err(|_| {
                azahar_sign::SignError::InvalidPdf("could not read the annotated page".to_string())
            })?;
            let point = |[x, y]: [f32; 2]| {
                let pdf = pdf_rect_from_norm(&page, [x, y, x, y]);
                [pdf[0], pdf[1]]
            };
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
                    points: points.iter().map(|&p| point(p)).collect(),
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
                PendingAnnotationKind::Square { rect } => PdfAnnotationKind::Square {
                    rect: pdf_rect_from_norm(&page, *rect),
                    width: 2.0,
                },
                PendingAnnotationKind::Arrow { start, end } => PdfAnnotationKind::Arrow {
                    start: point(*start),
                    end: point(*end),
                    width: 2.0,
                },
                PendingAnnotationKind::FreeText { rect, text } => PdfAnnotationKind::FreeText {
                    rect: pdf_rect_from_norm(&page, *rect),
                    text: text.clone(),
                    font_size: FREE_TEXT_FONT_PT,
                },
                PendingAnnotationKind::Stamp {
                    rect,
                    stamp,
                    label,
                    date,
                } => PdfAnnotationKind::Stamp {
                    rect: pdf_rect_from_norm(&page, *rect),
                    name: stamp.pdf_name().to_string(),
                    label: label.clone(),
                    subtitle: Some(if author.is_empty() {
                        date.clone()
                    } else {
                        format!("{author}, {date}")
                    }),
                },
            };
            let mut pdf_annotation = PdfAnnotation::new(annotation.page_idx, kind);
            pdf_annotation.color = annotation
                .color
                .map(|[r, g, b]| [r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0]);
            if !author.is_empty() {
                pdf_annotation.author = Some(author.to_string());
            }
            annotations.push(pdf_annotation);
        }
        bytes = add_annotations(&bytes, &annotations)?;
    }
    Ok(bytes)
}

/// Font size of new text boxes, in points (also used for the on-screen preview).
pub const FREE_TEXT_FONT_PT: f64 = 12.0;

/// Write to a sibling temporary file and rename it over `path`, so a failure never leaves a
/// truncated PDF behind.
fn write_file_atomically(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "document.pdf".to_string());
    let tmp = path.with_file_name(format!(".{file_name}.azahar-{}.tmp", std::process::id()));
    let result = (|| {
        std::fs::write(&tmp, bytes)?;
        if let Ok(meta) = std::fs::metadata(path) {
            let _ = std::fs::set_permissions(&tmp, meta.permissions());
        }
        std::fs::rename(&tmp, path)
    })();
    if let Err(err) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.to_string());
    }
    Ok(())
}

/// Render a page (with the view rotation) at `scale` px/pt, flattened on white.
fn render_page_rgba(
    doc: &Document,
    page_idx: usize,
    extra_rot: i32,
    scale: f64,
    max_side: u32,
) -> Result<(usize, usize, Vec<u8>), String> {
    let info = doc.page_info(page_idx).map_err(|e| e.to_string())?;
    let (wpt, hpt) = info.size_pt();
    let (eff_w, eff_h) = if extra_rot == 90 || extra_rot == 270 {
        (hpt, wpt)
    } else {
        (wpt, hpt)
    };
    let side = ((eff_w.max(eff_h) * scale).round() as u32).clamp(16, max_side);
    let (wpx, hpx) = azahar_engine::fit_dimensions(eff_w, eff_h, side);
    let pix = doc
        .render_page_size(page_idx, wpx, hpx, extra_rot)
        .map_err(|e| e.to_string())?;
    if pix.width == 0 || pix.height == 0 {
        return Err("empty page".to_string());
    }
    let rgba = composite_page_rgba(&pix.data, ReadingMode::Day);
    Ok((pix.width as usize, pix.height as usize, rgba))
}

fn encode_png(path: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<(), String> {
    let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_pixel_dims(Some(png::PixelDimensions {
        xppu: 7874, // 200 dpi
        yppu: 7874,
        unit: png::Unit::Meter,
    }));
    let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
    writer.write_image_data(rgba).map_err(|e| e.to_string())?;
    writer.finish().map_err(|e| e.to_string())
}

fn is_pdf_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
}
