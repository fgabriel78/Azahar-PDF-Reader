#[cfg(not(target_os = "windows"))]
use std::process::Command;
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread;

use azahar_engine::Document;
use azahar_i18n::{TextKey, Translator};
use eframe::egui;

#[derive(Debug, Default)]
pub struct PrintOptionsDialog {
    pub open: bool,
    pub page_count: usize,
    pub from_page: usize,
    pub to_page: usize,
    pub use_range: bool,
    pub tab_id: u64,
    pub printers: Vec<String>,
    pub default_printer: Option<String>,
    pub selected_printer: Option<String>,
    pub printer_error: Option<String>,
    pub printers_loading: bool,
    pub copies: u32,
    pub paper_options: Vec<PaperOption>,
    pub selected_paper: Option<PaperOption>,
    pub paper_error: Option<String>,
    pub paper_loading: bool,
    #[cfg(not(target_os = "windows"))]
    pub session_id: u64,
    #[cfg(not(target_os = "windows"))]
    pub paper_request_id: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaperOption {
    pub option: String,
    pub value: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrintSettings {
    pub printer: Option<String>,
    pub copies: u32,
    pub paper: Option<PaperOption>,
}

impl Default for PrintSettings {
    fn default() -> Self {
        Self {
            printer: None,
            copies: 1,
            paper: None,
        }
    }
}

#[cfg(not(target_os = "windows"))]
pub enum PrintOptionsResponse {
    Discovery {
        session_id: u64,
        printers: Result<Vec<String>, String>,
        default_printer: Result<Option<String>, String>,
        paper_options: Result<Vec<PaperOption>, String>,
    },
    Paper {
        session_id: u64,
        request_id: u64,
        printer: Option<String>,
        result: Result<Vec<PaperOption>, String>,
    },
}

pub enum PrintOptionsAction {
    None,
    Cancel,
    #[cfg(not(target_os = "windows"))]
    QueryPaper {
        session_id: u64,
        request_id: u64,
        printer: Option<String>,
    },
    Print {
        page_range: Option<(usize, usize)>,
        tab_id: u64,
        settings: PrintSettings,
    },
}

impl PrintOptionsDialog {
    #[cfg(not(target_os = "windows"))]
    pub fn open_for(&mut self, tab_id: u64, current_page: usize, page_count: usize) -> u64 {
        self.session_id = self.session_id.wrapping_add(1);
        self.open = true;
        self.page_count = page_count;
        self.from_page = current_page.saturating_add(1).clamp(1, page_count.max(1));
        self.to_page = self.from_page;
        self.use_range = false;
        self.tab_id = tab_id;
        self.printers.clear();
        self.default_printer = None;
        self.selected_printer = None;
        self.printer_error = None;
        self.printers_loading = true;
        self.copies = 1;
        self.paper_options.clear();
        self.selected_paper = None;
        self.paper_error = None;
        self.paper_loading = true;
        self.session_id
    }

    #[cfg(not(target_os = "windows"))]
    pub fn begin_paper_query(&mut self) -> (u64, u64, Option<String>) {
        self.paper_request_id = self.paper_request_id.wrapping_add(1);
        self.paper_loading = true;
        self.paper_error = None;
        self.paper_options.clear();
        self.selected_paper = None;
        (
            self.session_id,
            self.paper_request_id,
            self.selected_printer.clone(),
        )
    }

    #[cfg(not(target_os = "windows"))]
    pub fn apply_response(&mut self, response: PrintOptionsResponse) {
        match response {
            PrintOptionsResponse::Discovery {
                session_id,
                printers,
                default_printer,
                paper_options,
            } if self.open && session_id == self.session_id => {
                self.printers_loading = false;
                self.paper_loading = false;
                match printers {
                    Ok(mut printers) => {
                        if let Ok(Some(default)) = &default_printer {
                            if !printers.contains(default) {
                                printers.push(default.clone());
                            }
                        }
                        self.printers = printers;
                    }
                    Err(err) => self.printer_error = Some(err),
                }
                match default_printer {
                    Ok(printer) => self.default_printer = printer,
                    Err(err) => {
                        self.printer_error = Some(join_error(self.printer_error.take(), err))
                    }
                }
                match paper_options {
                    Ok(options) => self.paper_options = options,
                    Err(err) => self.paper_error = Some(err),
                }
            }
            PrintOptionsResponse::Paper {
                session_id,
                request_id,
                printer,
                result,
            } if self.open
                && session_id == self.session_id
                && request_id == self.paper_request_id
                && printer == self.selected_printer =>
            {
                self.paper_loading = false;
                match result {
                    Ok(options) => self.paper_options = options,
                    Err(err) => self.paper_error = Some(err),
                }
            }
            _ => {}
        }
    }

    #[cfg(not(target_os = "windows"))]
    pub fn set_discovery_error(&mut self, session_id: u64, error: String) {
        if self.open && session_id == self.session_id {
            self.printers_loading = false;
            self.paper_loading = false;
            self.printer_error = Some(error.clone());
            self.paper_error = Some(error);
        }
    }

    #[cfg(not(target_os = "windows"))]
    pub fn set_paper_query_error(&mut self, session_id: u64, request_id: u64, error: String) {
        if self.open && session_id == self.session_id && request_id == self.paper_request_id {
            self.paper_loading = false;
            self.paper_error = Some(error);
        }
    }

    pub fn close(&mut self) {
        self.open = false;
    }
}

#[cfg(not(target_os = "windows"))]
fn join_error(existing: Option<String>, next: String) -> String {
    existing.map_or(next.clone(), |current| format!("{current}; {next}"))
}

#[cfg(not(target_os = "windows"))]
pub fn spawn_printer_discovery(
    session_id: u64,
    tx: Sender<PrintOptionsResponse>,
    ctx: egui::Context,
) -> Result<(), String> {
    thread::Builder::new()
        .name("azahar-printer-discovery".to_string())
        .spawn(move || {
            let printers = query_printers();
            let default_printer = query_default_printer();
            let paper_options = query_paper_options(None);
            let _ = tx.send(PrintOptionsResponse::Discovery {
                session_id,
                printers,
                default_printer,
                paper_options,
            });
            ctx.request_repaint();
        })
        .map(|_| ())
        .map_err(|err| format!("failed to start printer discovery: {err}"))
}

#[cfg(not(target_os = "windows"))]
pub fn spawn_paper_query(
    session_id: u64,
    request_id: u64,
    printer: Option<String>,
    tx: Sender<PrintOptionsResponse>,
    ctx: egui::Context,
) -> Result<(), String> {
    thread::Builder::new()
        .name("azahar-paper-query".to_string())
        .spawn(move || {
            let result = query_paper_options(printer.as_deref());
            let _ = tx.send(PrintOptionsResponse::Paper {
                session_id,
                request_id,
                printer,
                result,
            });
            ctx.request_repaint();
        })
        .map(|_| ())
        .map_err(|err| format!("failed to start paper-size query: {err}"))
}

#[cfg(not(target_os = "windows"))]
fn command_stdout(command: &str, args: &[&str]) -> Result<String, String> {
    let output = Command::new(command)
        .args(args)
        .output()
        .map_err(|err| format!("failed to run {command}: {err}"))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let suffix = if detail.is_empty() {
            String::new()
        } else {
            format!(": {detail}")
        };
        return Err(format!("{command} exited with {}{suffix}", output.status));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(not(target_os = "windows"))]
fn query_printers() -> Result<Vec<String>, String> {
    let output = command_stdout("lpstat", &["-e"])?;
    let mut printers = Vec::new();
    for printer in output.lines().map(str::trim).filter(|s| !s.is_empty()) {
        if !printers.iter().any(|existing| existing == printer) {
            printers.push(printer.to_string());
        }
    }
    Ok(printers)
}

#[cfg(not(target_os = "windows"))]
fn query_default_printer() -> Result<Option<String>, String> {
    let output = command_stdout("lpstat", &["-d"])?;
    let Some((_, value)) = output.rsplit_once(':') else {
        return Err("lpstat did not report the default printer".to_string());
    };
    let value = value.trim();
    let lower = value.to_ascii_lowercase();
    if value.is_empty()
        || lower.starts_with("no ")
        || lower.starts_with("no hay ")
        || lower.starts_with("ningún ")
        || lower.starts_with("ninguna ")
    {
        Ok(None)
    } else {
        Ok(Some(value.to_string()))
    }
}

#[cfg(not(target_os = "windows"))]
fn query_paper_options(printer: Option<&str>) -> Result<Vec<PaperOption>, String> {
    let args = printer.map_or_else(
        || vec!["-l".to_string()],
        |name| vec!["-p".to_string(), name.to_string(), "-l".to_string()],
    );
    let output = Command::new("lpoptions")
        .args(&args)
        .output()
        .map_err(|err| format!("failed to run lpoptions: {err}"))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let suffix = if detail.is_empty() {
            String::new()
        } else {
            format!(": {detail}")
        };
        return Err(format!("lpoptions exited with {}{suffix}", output.status));
    }
    parse_paper_options(&String::from_utf8_lossy(&output.stdout))
}

fn parse_paper_options(output: &str) -> Result<Vec<PaperOption>, String> {
    let mut media = None;
    let mut page_size = None;
    for line in output.lines() {
        let Some((name, values)) = line.split_once(':') else {
            continue;
        };
        let option = name.split('/').next().unwrap_or_default().trim();
        let normalized = option.to_ascii_lowercase();
        if normalized != "media" && normalized != "pagesize" {
            continue;
        }
        let options: Vec<PaperOption> = values
            .split_whitespace()
            .map(|entry| entry.trim_start_matches('*'))
            .filter(|value| !value.is_empty())
            .map(|value| PaperOption {
                option: option.to_string(),
                value: value.to_string(),
                label: paper_label(value),
            })
            .collect();
        if options.is_empty() {
            continue;
        }
        if normalized == "media" {
            media = Some(options);
            break;
        }
        page_size = Some(options);
    }
    media
        .or(page_size)
        .ok_or_else(|| "printer did not report configurable paper sizes".to_string())
}

fn paper_label(value: &str) -> String {
    match value.to_ascii_lowercase().as_str() {
        "a4" | "iso_a4_210x297mm" => "A4".to_string(),
        "a3" | "iso_a3_297x420mm" => "A3".to_string(),
        "a5" | "iso_a5_148x210mm" => "A5".to_string(),
        "letter" | "na_letter_8.5x11in" => "Letter".to_string(),
        "legal" | "na_legal_8.5x14in" => "Legal".to_string(),
        "tabloid" | "ledger" | "na_ledger_11x17in" => "Tabloid / Ledger".to_string(),
        _ => value.to_string(),
    }
}

pub fn render_print_options_dialog(
    state: &mut PrintOptionsDialog,
    tr: &Translator,
    ctx: &egui::Context,
) -> PrintOptionsAction {
    if !state.open {
        return PrintOptionsAction::None;
    }

    let mut cancelled = ctx.input(|i| i.key_pressed(egui::Key::Escape));
    let mut submitted = false;
    #[cfg(not(target_os = "windows"))]
    let mut query_paper = false;

    egui::Window::new(tr.t(TextKey::PrintOptionsTitle))
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .show(ctx, |ui| {
            ui.set_min_width(420.0);
            ui.radio_value(&mut state.use_range, false, tr.t(TextKey::PrintAllPages));
            ui.radio_value(&mut state.use_range, true, tr.t(TextKey::PrintPageRange));

            if state.use_range {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(tr.t(TextKey::PrintFromPage));
                    ui.add(
                        egui::DragValue::new(&mut state.from_page)
                            .range(1..=state.page_count.max(1)),
                    );
                    ui.label(tr.t(TextKey::PrintToPage));
                    ui.add(
                        egui::DragValue::new(&mut state.to_page).range(1..=state.page_count.max(1)),
                    );
                });
            }

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.label(tr.t(TextKey::PrintPrinter));
                let selected_printer = state.selected_printer.as_deref().map_or_else(
                    || {
                        state.default_printer.as_deref().map_or_else(
                            || tr.t(TextKey::PrintSystemDefault).to_string(),
                            |name| format!("{} ({name})", tr.t(TextKey::PrintSystemDefault)),
                        )
                    },
                    str::to_string,
                );
                let _response = egui::ComboBox::from_id_salt("print_printer")
                    .selected_text(selected_printer)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut state.selected_printer,
                            None,
                            tr.t(TextKey::PrintSystemDefault),
                        );
                        for printer in &state.printers {
                            ui.selectable_value(
                                &mut state.selected_printer,
                                Some(printer.clone()),
                                printer,
                            );
                        }
                    });
                #[cfg(not(target_os = "windows"))]
                {
                    query_paper = _response.response.changed();
                }
            });
            if state.printers_loading {
                ui.label(tr.t(TextKey::PrintLoading));
            } else if state.printers.is_empty() {
                ui.label(tr.t(TextKey::PrintNoPrinters));
            }
            if let Some(err) = &state.printer_error {
                ui.colored_label(
                    ui.visuals().error_fg_color,
                    tr.t_fmt(TextKey::PrintError, &[("msg", err)]),
                );
            }

            ui.horizontal(|ui| {
                ui.label(tr.t(TextKey::PrintCopies));
                ui.add(egui::DragValue::new(&mut state.copies).range(1..=99));
            });
            ui.horizontal(|ui| {
                ui.label(tr.t(TextKey::PrintPaper));
                let paper_label = state.selected_paper.as_ref().map_or_else(
                    || tr.t(TextKey::PrintPaperDefault).to_string(),
                    |p| p.label.clone(),
                );
                egui::ComboBox::from_id_salt("print_paper")
                    .selected_text(paper_label)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut state.selected_paper,
                            None,
                            tr.t(TextKey::PrintPaperDefault),
                        );
                        for paper in &state.paper_options {
                            ui.selectable_value(
                                &mut state.selected_paper,
                                Some(paper.clone()),
                                &paper.label,
                            );
                        }
                    });
            });
            if state.paper_loading {
                ui.label(tr.t(TextKey::PrintLoading));
            }
            if let Some(err) = &state.paper_error {
                ui.colored_label(
                    ui.visuals().error_fg_color,
                    tr.t_fmt(TextKey::PrintError, &[("msg", err)]),
                );
            }

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        !state.printers_loading && !state.paper_loading,
                        egui::Button::new(tr.t(TextKey::ToolPrint)),
                    )
                    .clicked()
                {
                    submitted = true;
                }
                if ui.button(tr.t(TextKey::PasswordDialogCancel)).clicked() {
                    cancelled = true;
                }
            });
        });

    if cancelled {
        state.close();
        return PrintOptionsAction::Cancel;
    }

    #[cfg(not(target_os = "windows"))]
    if query_paper {
        let (session_id, request_id, printer) = state.begin_paper_query();
        return PrintOptionsAction::QueryPaper {
            session_id,
            request_id,
            printer,
        };
    }

    if submitted {
        let Some((start, end)) = resolve_page_range(
            state.use_range,
            state.from_page,
            state.to_page,
            state.page_count,
        ) else {
            state.close();
            return PrintOptionsAction::Cancel;
        };
        let page_range = state.use_range.then_some((start, end));
        let tab_id = state.tab_id;
        let settings = PrintSettings {
            printer: state.selected_printer.clone(),
            copies: state.copies.clamp(1, 99),
            paper: state.selected_paper.clone(),
        };
        state.close();
        return PrintOptionsAction::Print {
            page_range,
            tab_id,
            settings,
        };
    }

    PrintOptionsAction::None
}

#[derive(Debug, Clone)]
pub struct PrintJobResult {
    pub printed_pages: usize,
    pub error: Option<String>,
    pub cancelled: bool,
}

/// Resolve a print dialog page range into an inclusive 0-based `(start, end)` pair.
///
/// Returns `None` if `page_count == 0`. When `use_range` is `false`, returns
/// `(0, page_count - 1)`. When `use_range` is `true`, swaps if `from_page > to_page`,
/// converts 1-based page numbers to 0-based indices, and clamps cleanly to
/// `0..page_count`.
pub fn resolve_page_range(
    use_range: bool,
    from_page: usize,
    to_page: usize,
    page_count: usize,
) -> Option<(usize, usize)> {
    if page_count == 0 {
        return None;
    }
    let last = page_count - 1;
    if !use_range {
        return Some((0, last));
    }
    let (lo, hi) = if from_page <= to_page {
        (from_page, to_page)
    } else {
        (to_page, from_page)
    };
    let start = lo.saturating_sub(1).min(last);
    let end = hi.saturating_sub(1).min(last);
    Some((start.min(end), start.max(end)))
}

fn resolve_cups_range(
    page_range: Option<(usize, usize)>,
    page_count: usize,
) -> Option<(Option<String>, usize)> {
    let (start, end) = resolve_page_range(
        page_range.is_some(),
        page_range.map_or(1, |(start, _)| start.saturating_add(1)),
        page_range.map_or(page_count, |(_, end)| end.saturating_add(1)),
        page_count,
    )?;
    let cups_range = page_range.map(|_| format!("{}-{}", start + 1, end + 1));
    Some((cups_range, end - start + 1))
}

/// Compute a centered destination rectangle `(dest_x, dest_y, dest_w, dest_h)`
/// that fits `(page_w, page_h)` inside `(area_w, area_h)` while preserving
/// aspect ratio with no clipping.
#[cfg(any(target_os = "windows", test))]
pub fn compute_print_fit_rect(
    page_w: u32,
    page_h: u32,
    area_w: i32,
    area_h: i32,
) -> (i32, i32, i32, i32) {
    if page_w == 0 || page_h == 0 || area_w <= 0 || area_h <= 0 {
        return (0, 0, area_w.max(0), area_h.max(0));
    }
    let pw = page_w as f64;
    let ph = page_h as f64;
    let aw = area_w as f64;
    let ah = area_h as f64;
    let scale = (aw / pw).min(ah / ph);
    let dest_w = ((pw * scale).round() as i32).clamp(1, area_w);
    let dest_h = ((ph * scale).round() as i32).clamp(1, area_h);
    let dest_x = (area_w - dest_w) / 2;
    let dest_y = (area_h - dest_h) / 2;
    (dest_x, dest_y, dest_w, dest_h)
}

pub fn spawn_print_dialog(
    doc: Arc<Document>,
    raw_bytes: Vec<u8>,
    title: String,
    current_page: usize,
    extra_rot: i32,
    page_range: Option<(usize, usize)>,
    settings: PrintSettings,
    tx: Sender<PrintJobResult>,
    ctx: egui::Context,
) {
    if doc.page_count() == 0 {
        let _ = tx.send(PrintJobResult {
            printed_pages: 0,
            error: Some("empty document".to_string()),
            cancelled: false,
        });
        ctx.request_repaint();
        return;
    }

    let tx_err = tx.clone();
    let ctx_err = ctx.clone();
    let spawn_res = thread::Builder::new()
        .name("azahar-printer".to_string())
        .spawn(move || {
            let result = run_print_job(
                doc,
                raw_bytes,
                title,
                current_page,
                extra_rot,
                page_range,
                settings,
            );
            let _ = tx.send(result);
            ctx.request_repaint();
        });

    if let Err(err) = spawn_res {
        let _ = tx_err.send(PrintJobResult {
            printed_pages: 0,
            error: Some(format!("failed to start print thread: {err}")),
            cancelled: false,
        });
        ctx_err.request_repaint();
    }
}

#[cfg(target_os = "windows")]
mod win {
    use core::ffi::c_void;
    use core::mem::size_of;
    use core::ptr;
    use std::sync::Arc;

    use azahar_engine::Document;

    use super::{compute_print_fit_rect, resolve_page_range, PrintJobResult};
    use crate::theme::{composite_page_rgba, ReadingMode};

    const PD_ALLPAGES: u32 = 0x0;
    const PD_PAGENUMS: u32 = 0x2;
    const PD_NOSELECTION: u32 = 0x4;
    const PD_RETURNDC: u32 = 0x100;
    const PD_USEDEVMODECOPIESANDCOLLATE: u32 = 0x40000;

    const HORZRES: i32 = 8;
    const VERTRES: i32 = 10;
    const LOGPIXELSX: i32 = 88;
    const LOGPIXELSY: i32 = 90;

    const DIB_RGB_COLORS: u32 = 0;
    const SRCCOPY: u32 = 0x00CC0020;
    const BI_RGB: u32 = 0;

    const MAX_PRINT_DPI: f64 = 300.0;
    const MAX_PRINT_SIDE_PX: f64 = 3600.0;

    #[cfg_attr(target_arch = "x86", repr(C, packed(1)))]
    #[cfg_attr(not(target_arch = "x86"), repr(C))]
    // Win32 ABI fields mirror `<commdlg.h>` `PRINTDLGW` and are read by `comdlg32::PrintDlgW`.
    #[allow(non_snake_case, dead_code)]
    pub(super) struct PrintDlgW {
        pub(super) lStructSize: u32,
        pub(super) hwndOwner: *mut c_void,
        pub(super) hDevMode: *mut c_void,
        pub(super) hDevNames: *mut c_void,
        pub(super) hDC: *mut c_void,
        pub(super) Flags: u32,
        pub(super) nFromPage: u16,
        pub(super) nToPage: u16,
        pub(super) nMinPage: u16,
        pub(super) nMaxPage: u16,
        pub(super) nCopies: u16,
        pub(super) hInstance: *mut c_void,
        pub(super) lCustData: isize,
        pub(super) lpfnPrintHook: *mut c_void,
        pub(super) lpfnSetupHook: *mut c_void,
        pub(super) lpPrintTemplateName: *const u16,
        pub(super) lpSetupTemplateName: *const u16,
        pub(super) hPrintTemplate: *mut c_void,
        pub(super) hSetupTemplate: *mut c_void,
    }

    #[repr(C)]
    // Win32 ABI fields mirror `<wingdi.h>` `DOCINFOW` and are read by `gdi32::StartDocW`.
    #[allow(non_snake_case, dead_code)]
    pub(super) struct DocInfoW {
        pub(super) cbSize: i32,
        pub(super) lpszDocName: *const u16,
        pub(super) lpszOutput: *const u16,
        pub(super) lpszDatatype: *const u16,
        pub(super) fwType: u32,
    }

    #[repr(C)]
    // Win32 ABI fields mirror `<wingdi.h>` `BITMAPINFOHEADER` and are read by `gdi32::StretchDIBits`.
    #[allow(non_snake_case, dead_code)]
    pub(super) struct BitmapInfoHeader {
        pub(super) biSize: u32,
        pub(super) biWidth: i32,
        pub(super) biHeight: i32,
        pub(super) biPlanes: u16,
        pub(super) biBitCount: u16,
        pub(super) biCompression: u32,
        pub(super) biSizeImage: u32,
        pub(super) biXPelsPerMeter: i32,
        pub(super) biYPelsPerMeter: i32,
        pub(super) biClrUsed: u32,
        pub(super) biClrImportant: u32,
    }

    #[link(name = "comdlg32")]
    extern "system" {
        fn PrintDlgW(lppd: *mut PrintDlgW) -> i32;
    }

    #[link(name = "gdi32")]
    extern "system" {
        fn StartDocW(hdc: *mut c_void, lpdi: *const DocInfoW) -> i32;
        fn StartPage(hdc: *mut c_void) -> i32;
        fn EndPage(hdc: *mut c_void) -> i32;
        fn EndDoc(hdc: *mut c_void) -> i32;
        fn AbortDoc(hdc: *mut c_void) -> i32;
        fn DeleteDC(hdc: *mut c_void) -> i32;
        fn GetDeviceCaps(hdc: *mut c_void, index: i32) -> i32;
        fn StretchDIBits(
            hdc: *mut c_void,
            x_dest: i32,
            y_dest: i32,
            dest_width: i32,
            dest_height: i32,
            x_src: i32,
            y_src: i32,
            src_width: i32,
            src_height: i32,
            lp_bits: *const c_void,
            lpbmi: *const BitmapInfoHeader,
            i_usage: u32,
            rop: u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalFree(hmem: *mut c_void) -> *mut c_void;
    }

    fn free_dev_handles(h_dev_mode: *mut c_void, h_dev_names: *mut c_void) {
        if !h_dev_mode.is_null() {
            // SAFETY: `h_dev_mode` is a non-null global handle returned by `PrintDlgW` and freed once.
            unsafe {
                GlobalFree(h_dev_mode);
            }
        }
        if !h_dev_names.is_null() {
            // SAFETY: `h_dev_names` is a non-null global handle returned by `PrintDlgW` and freed once.
            unsafe {
                GlobalFree(h_dev_names);
            }
        }
    }

    fn cleanup_dc_and_handles(
        hdc: *mut c_void,
        h_dev_mode: *mut c_void,
        h_dev_names: *mut c_void,
    ) {
        if !hdc.is_null() {
            // SAFETY: `hdc` is a valid printer DC returned by `PrintDlgW` and deleted once.
            unsafe {
                DeleteDC(hdc);
            }
        }
        free_dev_handles(h_dev_mode, h_dev_names);
    }

    fn abort_and_cleanup(
        hdc: *mut c_void,
        h_dev_mode: *mut c_void,
        h_dev_names: *mut c_void,
        msg: String,
    ) -> PrintJobResult {
        // SAFETY: `hdc` is an active printer DC with a started document.
        unsafe {
            AbortDoc(hdc);
        }
        cleanup_dc_and_handles(hdc, h_dev_mode, h_dev_names);
        PrintJobResult {
            printed_pages: 0,
            error: Some(msg),
            cancelled: false,
        }
    }

    pub(super) fn run_print_job(
        doc: Arc<Document>,
        raw_bytes: Vec<u8>,
        title: String,
        current_page: usize,
        extra_rot: i32,
    ) -> PrintJobResult {
        let _ = raw_bytes;
        let page_count = doc.page_count();
        if page_count == 0 {
            return PrintJobResult {
                printed_pages: 0,
                error: Some("empty document".to_string()),
                cancelled: false,
            };
        }

        let max_p = page_count.min(u16::MAX as usize) as u16;
        let initial_from = current_page.saturating_add(1).clamp(1, max_p as usize) as u16;

        let mut pd = PrintDlgW {
            lStructSize: size_of::<PrintDlgW>() as u32,
            hwndOwner: ptr::null_mut(),
            hDevMode: ptr::null_mut(),
            hDevNames: ptr::null_mut(),
            hDC: ptr::null_mut(),
            Flags: PD_ALLPAGES | PD_RETURNDC | PD_USEDEVMODECOPIESANDCOLLATE | PD_NOSELECTION,
            nFromPage: initial_from,
            nToPage: max_p,
            nMinPage: 1,
            nMaxPage: max_p,
            nCopies: 1,
            hInstance: ptr::null_mut(),
            lCustData: 0,
            lpfnPrintHook: ptr::null_mut(),
            lpfnSetupHook: ptr::null_mut(),
            lpPrintTemplateName: ptr::null(),
            lpSetupTemplateName: ptr::null(),
            hPrintTemplate: ptr::null_mut(),
            hSetupTemplate: ptr::null_mut(),
        };

        // SAFETY: `pd` is fully initialized with the exact ABI layout and size expected by `PrintDlgW`.
        let dlg_ok = unsafe { PrintDlgW(&mut pd) };
        let h_dev_mode = pd.hDevMode;
        let h_dev_names = pd.hDevNames;
        let hdc = pd.hDC;

        if dlg_ok == 0 {
            cleanup_dc_and_handles(hdc, h_dev_mode, h_dev_names);
            return PrintJobResult {
                printed_pages: 0,
                error: None,
                cancelled: true,
            };
        }

        if hdc.is_null() {
            free_dev_handles(h_dev_mode, h_dev_names);
            return PrintJobResult {
                printed_pages: 0,
                error: Some("PrintDlgW returned a null device context".to_string()),
                cancelled: false,
            };
        }

        let use_range = (pd.Flags & PD_PAGENUMS) != 0;
        let Some((start_idx, end_idx)) = resolve_page_range(
            use_range,
            pd.nFromPage as usize,
            pd.nToPage as usize,
            page_count,
        ) else {
            cleanup_dc_and_handles(hdc, h_dev_mode, h_dev_names);
            return PrintJobResult {
                printed_pages: 0,
                error: Some("empty document".to_string()),
                cancelled: false,
            };
        };

        let doc_name_w: Vec<u16> = title
            .encode_utf16()
            .filter(|&u| u != 0)
            .chain(core::iter::once(0))
            .collect();

        let doc_info = DocInfoW {
            cbSize: size_of::<DocInfoW>() as i32,
            lpszDocName: doc_name_w.as_ptr(),
            lpszOutput: ptr::null(),
            lpszDatatype: ptr::null(),
            fwType: 0,
        };

        // SAFETY: `hdc` is a valid printer DC and `doc_info` points to a NUL-terminated UTF-16 buffer valid for the call.
        let job_id = unsafe { StartDocW(hdc, &doc_info) };
        if job_id <= 0 {
            cleanup_dc_and_handles(hdc, h_dev_mode, h_dev_names);
            return PrintJobResult {
                printed_pages: 0,
                error: Some("StartDocW failed".to_string()),
                cancelled: false,
            };
        }

        let norm_rot = ((extra_rot % 360) + 360) % 360;
        let mut printed_pages = 0usize;

        for page_idx in start_idx..=end_idx {
            // SAFETY: `hdc` has an active print job started by `StartDocW`.
            if unsafe { StartPage(hdc) } <= 0 {
                return abort_and_cleanup(
                    hdc,
                    h_dev_mode,
                    h_dev_names,
                    format!("StartPage failed on page {}", page_idx + 1),
                );
            }

            // SAFETY: `hdc` is a valid printer DC.
            let (horz_res, vert_res, dpi_x, dpi_y) = unsafe {
                (
                    GetDeviceCaps(hdc, HORZRES),
                    GetDeviceCaps(hdc, VERTRES),
                    GetDeviceCaps(hdc, LOGPIXELSX),
                    GetDeviceCaps(hdc, LOGPIXELSY),
                )
            };

            if horz_res <= 0 || vert_res <= 0 {
                return abort_and_cleanup(
                    hdc,
                    h_dev_mode,
                    h_dev_names,
                    "printer reported invalid printable dimensions".to_string(),
                );
            }

            let entry = match doc.page_info(page_idx) {
                Ok(e) => e,
                Err(err) => {
                    return abort_and_cleanup(
                        hdc,
                        h_dev_mode,
                        h_dev_names,
                        format!("failed to read page {}: {err}", page_idx + 1),
                    );
                }
            };

            let (raw_w_pt, raw_h_pt) = entry.size_pt();
            let (w_pt, h_pt) = if norm_rot == 90 || norm_rot == 270 {
                (raw_h_pt, raw_w_pt)
            } else {
                (raw_w_pt, raw_h_pt)
            };

            let target_dpi = if dpi_x > 0 || dpi_y > 0 {
                (dpi_x.max(dpi_y) as f64).clamp(72.0, MAX_PRINT_DPI)
            } else {
                MAX_PRINT_DPI
            };
            let desired_w_px = w_pt * target_dpi / 72.0;
            let desired_h_px = h_pt * target_dpi / 72.0;
            let max_side = desired_w_px
                .max(desired_h_px)
                .round()
                .clamp(1.0, MAX_PRINT_SIDE_PX) as u32;
            let (wpx, hpx) = azahar_engine::fit_dimensions(w_pt, h_pt, max_side);

            let pix = match doc.render_page_size(page_idx, wpx, hpx, extra_rot) {
                Ok(p) => p,
                Err(err) => {
                    return abort_and_cleanup(
                        hdc,
                        h_dev_mode,
                        h_dev_names,
                        format!("failed to render page {}: {err}", page_idx + 1),
                    );
                }
            };

            if pix.width == 0 || pix.height == 0 {
                return abort_and_cleanup(
                    hdc,
                    h_dev_mode,
                    h_dev_names,
                    format!("rendered empty image for page {}", page_idx + 1),
                );
            }

            let mut bgra = composite_page_rgba(&pix.data, ReadingMode::Day);
            let expected_len = (pix.width as usize)
                .saturating_mul(pix.height as usize)
                .saturating_mul(4);
            if bgra.len() < expected_len {
                return abort_and_cleanup(
                    hdc,
                    h_dev_mode,
                    h_dev_names,
                    format!("rendered buffer truncated for page {}", page_idx + 1),
                );
            }
            for px in bgra.chunks_exact_mut(4) {
                px.swap(0, 2);
            }

            let bmi = BitmapInfoHeader {
                biSize: size_of::<BitmapInfoHeader>() as u32,
                biWidth: pix.width as i32,
                biHeight: -(pix.height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: u32::try_from(bgra.len()).unwrap_or(0),
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            };

            let (dest_x, dest_y, dest_w, dest_h) =
                compute_print_fit_rect(pix.width, pix.height, horz_res, vert_res);

            // SAFETY: `hdc` is active after `StartPage`, `bgra` holds at least `pix.width * pix.height * 4`
            // bytes of 32-bpp BGRA pixels matching the top-down `BitmapInfoHeader` descriptor.
            let drawn = unsafe {
                StretchDIBits(
                    hdc,
                    dest_x,
                    dest_y,
                    dest_w,
                    dest_h,
                    0,
                    0,
                    pix.width as i32,
                    pix.height as i32,
                    bgra.as_ptr() as *const c_void,
                    &bmi,
                    DIB_RGB_COLORS,
                    SRCCOPY,
                )
            };
            if drawn <= 0 {
                return abort_and_cleanup(
                    hdc,
                    h_dev_mode,
                    h_dev_names,
                    format!("StretchDIBits failed on page {}", page_idx + 1),
                );
            }

            // SAFETY: `hdc` has an open page started by `StartPage`.
            if unsafe { EndPage(hdc) } <= 0 {
                return abort_and_cleanup(
                    hdc,
                    h_dev_mode,
                    h_dev_names,
                    format!("EndPage failed on page {}", page_idx + 1),
                );
            }

            printed_pages += 1;
        }

        // SAFETY: `hdc` has an active print job with all pages ended cleanly.
        let end_res = unsafe { EndDoc(hdc) };
        cleanup_dc_and_handles(hdc, h_dev_mode, h_dev_names);

        if end_res <= 0 {
            return PrintJobResult {
                printed_pages: 0,
                error: Some("EndDoc failed".to_string()),
                cancelled: false,
            };
        }

        PrintJobResult {
            printed_pages,
            error: None,
            cancelled: false,
        }
    }
}

#[cfg(target_os = "windows")]
fn run_print_job(
    doc: Arc<Document>,
    raw_bytes: Vec<u8>,
    title: String,
    current_page: usize,
    extra_rot: i32,
    _page_range: Option<(usize, usize)>,
    _settings: PrintSettings,
) -> PrintJobResult {
    win::run_print_job(doc, raw_bytes, title, current_page, extra_rot)
}

#[cfg(any(not(target_os = "windows"), test))]
fn lp_print_args(page_range: &Option<String>, settings: &PrintSettings) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(printer) = &settings.printer {
        args.extend(["-d".to_string(), printer.clone()]);
    }
    args.extend(["-n".to_string(), settings.copies.clamp(1, 99).to_string()]);
    append_cups_options(&mut args, page_range, settings);
    args
}

#[cfg(any(not(target_os = "windows"), test))]
fn lpr_print_args(page_range: &Option<String>, settings: &PrintSettings) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(printer) = &settings.printer {
        args.extend(["-P".to_string(), printer.clone()]);
    }
    args.extend(["-#".to_string(), settings.copies.clamp(1, 99).to_string()]);
    append_cups_options(&mut args, page_range, settings);
    args
}

#[cfg(any(not(target_os = "windows"), test))]
fn append_cups_options(
    args: &mut Vec<String>,
    page_range: &Option<String>,
    settings: &PrintSettings,
) {
    if let Some(range) = page_range {
        args.extend(["-o".to_string(), format!("page-ranges={range}")]);
    }
    if let Some(paper) = &settings.paper {
        args.extend([
            "-o".to_string(),
            format!("{}={}", paper.option, paper.value),
        ]);
    }
}

#[cfg(not(target_os = "windows"))]
fn run_print_job(
    doc: Arc<Document>,
    raw_bytes: Vec<u8>,
    title: String,
    current_page: usize,
    extra_rot: i32,
    page_range: Option<(usize, usize)>,
    settings: PrintSettings,
) -> PrintJobResult {
    use std::fs::OpenOptions;
    use std::io::{ErrorKind, Write};
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    let _ = (title, current_page, extra_rot);
    let page_count = doc.page_count();
    if page_count == 0 {
        return PrintJobResult {
            printed_pages: 0,
            error: Some("empty document".to_string()),
            cancelled: false,
        };
    }
    let Some((cups_range, printed_pages)) = resolve_cups_range(page_range, page_count) else {
        return PrintJobResult {
            printed_pages: 0,
            error: Some("invalid page range".to_string()),
            cancelled: false,
        };
    };

    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);
    let seq = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp_path = std::env::temp_dir().join(format!(
        "azahar-print-{}-{nanos}-{seq}.pdf",
        std::process::id()
    ));

    let write_res = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .and_then(|mut file| file.write_all(&raw_bytes));
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return PrintJobResult {
            printed_pages: 0,
            error: Some(format!("failed to write temporary print file: {err}")),
            cancelled: false,
        };
    }

    let lp_result = Command::new("lp")
        .args(lp_print_args(&cups_range, &settings))
        .arg(&tmp_path)
        .status();
    let status_res = match lp_result {
        Err(err) if err.kind() == ErrorKind::NotFound => Command::new("lpr")
            .args(lpr_print_args(&cups_range, &settings))
            .arg(&tmp_path)
            .status(),
        other => other,
    };

    let _ = std::fs::remove_file(&tmp_path);

    match status_res {
        Ok(status) if status.success() => PrintJobResult {
            printed_pages,
            error: None,
            cancelled: false,
        },
        Ok(status) => PrintJobResult {
            printed_pages: 0,
            error: Some(format!("print command exited with status {status}")),
            cancelled: false,
        },
        Err(err) => PrintJobResult {
            printed_pages: 0,
            error: Some(format!("failed to launch print command: {err}")),
            cancelled: false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_page_range_handles_all_and_clamped_ranges() {
        assert_eq!(resolve_page_range(false, 1, 1, 0), None);
        assert_eq!(resolve_page_range(true, 1, 3, 0), None);

        assert_eq!(resolve_page_range(false, 3, 4, 5), Some((0, 4)));
        assert_eq!(resolve_page_range(true, 2, 4, 5), Some((1, 3)));
        assert_eq!(resolve_page_range(true, 4, 2, 5), Some((1, 3)));
        assert_eq!(resolve_page_range(true, 0, 99, 5), Some((0, 4)));
        assert_eq!(resolve_page_range(true, 10, 20, 5), Some((4, 4)));
        assert_eq!(resolve_page_range(true, 1, 1, 1), Some((0, 0)));
    }

    #[test]
    fn cups_page_range_uses_one_based_inclusive_pages() {
        assert_eq!(resolve_cups_range(None, 5), Some((None, 5)));
        assert_eq!(
            resolve_cups_range(Some((1, 3)), 5),
            Some((Some("2-4".to_string()), 3))
        );
        assert_eq!(
            resolve_cups_range(Some((3, 1)), 5),
            Some((Some("2-4".to_string()), 3))
        );
        assert_eq!(
            resolve_cups_range(Some((4, 20)), 5),
            Some((Some("5-5".to_string()), 1))
        );
        assert_eq!(resolve_cups_range(Some((0, 0)), 0), None);
    }

    #[test]
    fn paper_options_prefer_media_and_fall_back_to_page_size() {
        let media = parse_paper_options(
            "PageSize/Page Size: A4 Letter\nmedia/Media: *iso_a4_210x297mm na_letter_8.5x11in\n",
        )
        .unwrap();
        assert_eq!(media.len(), 2);
        assert_eq!(media[0].option, "media");
        assert_eq!(media[0].value, "iso_a4_210x297mm");
        assert_eq!(media[0].label, "A4");

        let page_size = parse_paper_options("PageSize/Page Size: *A4 Letter\n").unwrap();
        assert_eq!(page_size.len(), 2);
        assert!(page_size.iter().all(|option| option.option == "PageSize"));
    }

    #[test]
    fn cups_commands_include_selected_printer_copies_range_and_paper() {
        let settings = PrintSettings {
            printer: Some("office".to_string()),
            copies: 3,
            paper: Some(PaperOption {
                option: "media".to_string(),
                value: "iso_a4_210x297mm".to_string(),
                label: "A4".to_string(),
            }),
        };
        let range = Some("2-4".to_string());

        assert_eq!(
            lp_print_args(&range, &settings),
            vec![
                "-d",
                "office",
                "-n",
                "3",
                "-o",
                "page-ranges=2-4",
                "-o",
                "media=iso_a4_210x297mm"
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
        );
        assert_eq!(
            lpr_print_args(&range, &settings),
            vec![
                "-P",
                "office",
                "-#",
                "3",
                "-o",
                "page-ranges=2-4",
                "-o",
                "media=iso_a4_210x297mm"
            ]
            .into_iter()
            .map(str::to_string)
            .collect::<Vec<_>>()
        );
    }

    #[test]
    fn compute_print_fit_rect_centers_portrait_and_landscape() {
        // Portrait page inside landscape area.
        assert_eq!(compute_print_fit_rect(600, 800, 1000, 800), (200, 0, 600, 800));
        // Landscape page inside portrait area.
        assert_eq!(compute_print_fit_rect(800, 600, 800, 1000), (0, 200, 800, 600));
        // Exact aspect match fills the entire printable area.
        assert_eq!(compute_print_fit_rect(300, 400, 600, 800), (0, 0, 600, 800));
        // Degenerate inputs never panic or produce negative sizes.
        assert_eq!(compute_print_fit_rect(0, 800, 600, 800), (0, 0, 600, 800));
        assert_eq!(compute_print_fit_rect(600, 800, 0, 800), (0, 0, 0, 800));
    }

    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    #[test]
    fn windows_print_struct_layouts_match_abi() {
        use core::mem::{offset_of, size_of};

        use super::win::{BitmapInfoHeader, DocInfoW, PrintDlgW};

        assert_eq!(size_of::<PrintDlgW>(), 120);
        assert_eq!(offset_of!(PrintDlgW, lStructSize), 0);
        assert_eq!(offset_of!(PrintDlgW, hwndOwner), 8);
        assert_eq!(offset_of!(PrintDlgW, hDevMode), 16);
        assert_eq!(offset_of!(PrintDlgW, hDevNames), 24);
        assert_eq!(offset_of!(PrintDlgW, hDC), 32);
        assert_eq!(offset_of!(PrintDlgW, Flags), 40);
        assert_eq!(offset_of!(PrintDlgW, nFromPage), 44);
        assert_eq!(offset_of!(PrintDlgW, nToPage), 46);
        assert_eq!(offset_of!(PrintDlgW, nMinPage), 48);
        assert_eq!(offset_of!(PrintDlgW, nMaxPage), 50);
        assert_eq!(offset_of!(PrintDlgW, nCopies), 52);

        assert_eq!(size_of::<DocInfoW>(), 40);
        assert_eq!(offset_of!(DocInfoW, cbSize), 0);
        assert_eq!(offset_of!(DocInfoW, lpszDocName), 8);
        assert_eq!(offset_of!(DocInfoW, lpszOutput), 16);
        assert_eq!(offset_of!(DocInfoW, lpszDatatype), 24);
        assert_eq!(offset_of!(DocInfoW, fwType), 32);

        assert_eq!(size_of::<BitmapInfoHeader>(), 40);
        assert_eq!(offset_of!(BitmapInfoHeader, biSize), 0);
        assert_eq!(offset_of!(BitmapInfoHeader, biWidth), 4);
        assert_eq!(offset_of!(BitmapInfoHeader, biHeight), 8);
        assert_eq!(offset_of!(BitmapInfoHeader, biPlanes), 12);
        assert_eq!(offset_of!(BitmapInfoHeader, biBitCount), 14);
        assert_eq!(offset_of!(BitmapInfoHeader, biCompression), 16);
        assert_eq!(offset_of!(BitmapInfoHeader, biSizeImage), 20);
    }
}
