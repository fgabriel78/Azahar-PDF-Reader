//! Extensible typed internationalization crate for Azahar PDF Reader.
//!
//! Ships with Spanish (`es`) and English (`en`) embedded at compile time and
//! allows loading additional JSON locale packs at runtime.

use std::collections::HashMap;
use std::path::Path;

const ES_JSON: &str = include_str!("../locales/es.json");
const EN_JSON: &str = include_str!("../locales/en.json");

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Language {
    Es,
    En,
    Custom(String),
}

impl Language {
    pub fn code(&self) -> &str {
        match self {
            Language::Es => "es",
            Language::En => "en",
            Language::Custom(c) => c.as_str(),
        }
    }

    pub fn display_name(&self) -> &str {
        match self {
            Language::Es => "Español",
            Language::En => "English",
            Language::Custom(c) => c.as_str(),
        }
    }

    pub fn detect_system() -> Self {
        if let Some(locale) = sys_locale::get_locale() {
            let lower = locale.to_ascii_lowercase();
            if lower.starts_with("es") {
                return Language::Es;
            }
        }
        Language::En
    }
}

macro_rules! define_keys {
    ($($variant:ident => $key:literal),* $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum TextKey {
            $($variant,)*
        }

        impl TextKey {
            pub const ALL: &'static [TextKey] = &[$(TextKey::$variant,)*];

            pub fn as_str(self) -> &'static str {
                match self {
                    $(TextKey::$variant => $key,)*
                }
            }
        }
    };
}

define_keys! {
    AppTitle => "app_title",
    ToolbarOpen => "toolbar_open",
    ToolbarPrev => "toolbar_prev",
    ToolbarNext => "toolbar_next",
    ToolbarPageLabel => "toolbar_page_label",
    ToolbarZoomIn => "toolbar_zoom_in",
    ToolbarZoomOut => "toolbar_zoom_out",
    ToolbarFitWidth => "toolbar_fit_width",
    ToolbarFitPage => "toolbar_fit_page",
    ToolbarZoom100 => "toolbar_zoom_100",
    ToolbarRotate => "toolbar_rotate",
    ToolbarSidebar => "toolbar_sidebar",
    ToolbarSign => "toolbar_sign",
    ToolbarTheme => "toolbar_theme",
    ToolbarLanguage => "toolbar_language",
    EmptyTitle => "empty_title",
    EmptyHint => "empty_hint",
    EmptyOpenBtn => "empty_open_btn",
    TabThumbnails => "tab_thumbnails",
    TabProperties => "tab_properties",
    TabSignatures => "tab_signatures",
    PropFile => "prop_file",
    PropSize => "prop_size",
    PropPages => "prop_pages",
    PropPageDim => "prop_page_dim",
    PropTitle => "prop_title",
    PropAuthor => "prop_author",
    PropSubject => "prop_subject",
    PropCreator => "prop_creator",
    PropProducer => "prop_producer",
    PropNone => "prop_none",
    SigNone => "sig_none",
    SigSummaryValid => "sig_summary_valid",
    SigSummaryModified => "sig_summary_modified",
    SigSummaryInvalid => "sig_summary_invalid",
    SigField => "sig_field",
    SigSigner => "sig_signer",
    SigIssuer => "sig_issuer",
    SigDate => "sig_date",
    SigReason => "sig_reason",
    SigLocation => "sig_location",
    SigContact => "sig_contact",
    SigSubfilter => "sig_subfilter",
    SigByterange => "sig_byterange",
    SigCoversAll => "sig_covers_all",
    SigPartialCover => "sig_partial_cover",
    SigStatusValid => "sig_status_valid",
    SigStatusModified => "sig_status_modified",
    SigStatusInvalidDigest => "sig_status_invalid_digest",
    SigStatusInvalidSig => "sig_status_invalid_sig",
    SigStatusMalformed => "sig_status_malformed",
    SignDialogTitle => "sign_dialog_title",
    SignCertLabel => "sign_cert_label",
    SignCertBrowse => "sign_cert_browse",
    SignCertNone => "sign_cert_none",
    SignCertGenerateTest => "sign_cert_generate_test",
    SignPasswordLabel => "sign_password_label",
    SignShowPassword => "sign_show_password",
    SignHidePassword => "sign_hide_password",
    SignReasonLabel => "sign_reason_label",
    SignLocationLabel => "sign_location_label",
    SignContactLabel => "sign_contact_label",
    SignProfileLabel => "sign_profile_label",
    SignProfilePades => "sign_profile_pades",
    SignProfilePkcs7 => "sign_profile_pkcs7",
    SignVisibleCheckbox => "sign_visible_checkbox",
    SignPosX => "sign_pos_x",
    SignPosY => "sign_pos_y",
    SignWidth => "sign_width",
    SignHeight => "sign_height",
    SignApplyBtn => "sign_apply_btn",
    SignCancelBtn => "sign_cancel_btn",
    SignSuccess => "sign_success",
    SignErrorNoCert => "sign_error_no_cert",
    SignErrorGeneric => "sign_error_generic",
    ErrorOpen => "error_open",
    ErrorRender => "error_render",
    Rendering => "rendering",
    StatusReady => "status_ready",
    StatusPageMs => "status_page_ms",
    ShortcutsHint => "shortcuts_hint",
    // PDFgear-style UI keys
    TabHome => "tab_home",
    RibbonHome => "ribbon_home",
    RibbonView => "ribbon_view",
    RibbonAnnotate => "ribbon_annotate",
    RibbonFill => "ribbon_fill",
    RibbonSign => "ribbon_sign",
    RibbonCollapse => "ribbon_collapse",
    RibbonExpand => "ribbon_expand",
    NewTabTooltip => "new_tab_tooltip",
    CloseTabTooltip => "close_tab_tooltip",
    HomeSubtitle => "home_subtitle",
    HomeOpenSign => "home_open_sign",
    HomeDropHint => "home_drop_hint",
    RecentTitle => "recent_title",
    RecentClear => "recent_clear",
    RecentEmpty => "recent_empty",
    RecentPages => "recent_pages",
    RecentRemove => "recent_remove",
    HomeQuickActions => "home_quick_actions",
    ToolHand => "tool_hand",
    ToolSaveCopy => "tool_save_copy",
    ToolRotateLeft => "tool_rotate_left",
    ToolRotateRight => "tool_rotate_right",
    SaveCopySuccess => "save_copy_success",
    LayoutSingle => "layout_single",
    LayoutContinuous => "layout_continuous",
    LayoutTwoPage => "layout_two_page",
    LayoutTwoPageCont => "layout_two_page_cont",
    ReadingBgLabel => "reading_bg_label",
    ReadingDay => "reading_day",
    ReadingEyeCare => "reading_eye_care",
    ReadingParchment => "reading_parchment",
    ReadingNight => "reading_night",
    ToolAutoScroll => "tool_auto_scroll",
    ToolAutoScrollSpeed => "tool_auto_scroll_speed",
    ToolSlideshow => "tool_slideshow",
    SlideshowExit => "slideshow_exit",
    TabBookmarks => "tab_bookmarks",
    BookmarksEmpty => "bookmarks_empty",
    ToolVerify => "tool_verify",
    SigUnsignedBadge => "sig_unsigned_badge",
    SigValidBadge => "sig_valid_badge",
    SigWarnBadge => "sig_warn_badge",
    SigInvalidBadge => "sig_invalid_badge",
    NavFirst => "nav_first",
    NavLast => "nav_last",
    ThemeLight => "theme_light",
    ThemeDark => "theme_dark",
    PropPath => "prop_path",
    ErrorSave => "error_save",
    OsIntegrationRegistered => "os_integration_registered",
    OsIntegrationRegisterBtn => "os_integration_register_btn",
    OsIntegrationUnregisterBtn => "os_integration_unregister_btn",
    OsIntegrationSuccess => "os_integration_success",
    OsIntegrationRemoved => "os_integration_removed",
    OsIntegrationError => "os_integration_error",
    ToolSelectText => "tool_select_text",
    ToolCopy => "tool_copy",
    ToolSearch => "tool_search",
    SearchPlaceholder => "search_placeholder",
    SearchNoMatches => "search_no_matches",
    SearchPrev => "search_prev",
    SearchNext => "search_next",
    SearchClose => "search_close",
    SearchCaseSensitive => "search_case_sensitive",
    CopySuccess => "copy_success",
    SigBannerValid => "sig_banner_valid",
    SigBannerModified => "sig_banner_modified",
    SigBannerInvalid => "sig_banner_invalid",
    SigBannerView => "sig_banner_view",
    SigGoToPage => "sig_go_to_page",
    SigCertSerial => "sig_cert_serial",
    SigCertValidity => "sig_cert_validity",
    ToolPrint => "tool_print",
    PrintStarted => "print_started",
    PrintSuccess => "print_success",
    PrintError => "print_error",
    PrintOptionsTitle => "print_options_title",
    PrintAllPages => "print_all_pages",
    PrintPageRange => "print_page_range",
    PrintFromPage => "print_from_page",
    PrintToPage => "print_to_page",
    PrintDefaultPrinter => "print_default_printer",
    PrintPrinter => "print_printer",
    PrintSystemDefault => "print_system_default",
    PrintCopies => "print_copies",
    PrintPaper => "print_paper",
    PrintPaperDefault => "print_paper_default",
    PrintNoPrinters => "print_no_printers",
    PrintLoading => "print_loading",
    AnnotationHighlight => "annotation_highlight",
    AnnotationUnderline => "annotation_underline",
    AnnotationStrikeOut => "annotation_strikeout",
    AnnotationFreehand => "annotation_freehand",
    AnnotationTextNote => "annotation_text_note",
    AnnotationUndo => "annotation_undo",
    AnnotationSaveCopy => "annotation_save_copy",
    AnnotationSaveSuccess => "annotation_save_success",
    AnnotationNothingToSave => "annotation_nothing_to_save",
    FormSaveCopy => "form_save_copy",
    FormSaveSuccess => "form_save_success",
    FormNothingToSave => "form_nothing_to_save",
    FormFillHint => "form_fill_hint",
    AnnotationNoteTitle => "annotation_note_title",
    AnnotationNotePrompt => "annotation_note_prompt",
    AnnotationNotePlaceholder => "annotation_note_placeholder",
    AnnotationNoteAdd => "annotation_note_add",
    PasswordDialogTitle => "password_dialog_title",
    PasswordDialogPrompt => "password_dialog_prompt",
    PasswordDialogPlaceholder => "password_dialog_placeholder",
    PasswordDialogWrong => "password_dialog_wrong",
    PasswordDialogUnlock => "password_dialog_unlock",
    PasswordDialogCancel => "password_dialog_cancel",
    LinkOpenExternal => "link_open_external",
    LinkGoToPage => "link_go_to_page",
    SignPickOnPage => "sign_pick_on_page",
    SignPickBanner => "sign_pick_banner",
    SignPickCancel => "sign_pick_cancel",
    SignPickApplied => "sign_pick_applied",
    CtxCopy => "ctx_copy",
    CtxSelectAll => "ctx_select_all",
    CtxSearchSelection => "ctx_search_selection",
    CtxRotateLeft => "ctx_rotate_left",
    CtxRotateRight => "ctx_rotate_right",
    CtxFitWidth => "ctx_fit_width",
    CtxFitPage => "ctx_fit_page",
    CtxPrint => "ctx_print",
    ShortcutsTitle => "shortcuts_title",
    ShortcutOpen => "shortcut_open",
    ShortcutCloseTab => "shortcut_close_tab",
    ShortcutSaveCopy => "shortcut_save_copy",
    ShortcutPrint => "shortcut_print",
    ShortcutFind => "shortcut_find",
    ShortcutFindNextPrev => "shortcut_find_next_prev",
    ShortcutGoToPage => "shortcut_go_to_page",
    ShortcutSelectAll => "shortcut_select_all",
    ShortcutCopy => "shortcut_copy",
    ShortcutSwitchTab => "shortcut_switch_tab",
    ShortcutZoom => "shortcut_zoom",
    ShortcutZoomWheel => "shortcut_zoom_wheel",
    ShortcutZoomReset => "shortcut_zoom_reset",
    ShortcutPageNav => "shortcut_page_nav",
    ShortcutFirstLast => "shortcut_first_last",
    ShortcutSlideshow => "shortcut_slideshow",
    ShortcutEscape => "shortcut_escape",
    ShortcutHelp => "shortcut_help",
    ShortcutScrollWheel => "shortcut_scroll_wheel",
    NavBack => "nav_back",
    NavForward => "nav_forward",
    SearchWholeWord => "search_whole_word",
    SearchIgnoreAccents => "search_ignore_accents",
    SearchShowResults => "search_show_results",
    TabSearchResults => "tab_search_results",
    SearchResultsHint => "search_results_hint",
    SearchResultsCount => "search_results_count",
    SearchResultsTruncated => "search_results_truncated",
    SearchResultPage => "search_result_page",
    ReloadSuccess => "reload_success",
    ReloadChangedUnsaved => "reload_changed_unsaved",
    ShortcutBackForward => "shortcut_back_forward",
    ShortcutReload => "shortcut_reload",
    AnnotationArrow => "annotation_arrow",
    AnnotationColor => "annotation_color",
    AnnotationDelete => "annotation_delete",
    AnnotationRect => "annotation_rect",
    AnnotationStamp => "annotation_stamp",
    AnnotationTextBox => "annotation_text_box",
    AnnotationTextBoxTitle => "annotation_text_box_title",
    AnnotationTextBoxPrompt => "annotation_text_box_prompt",
    AttachmentDangerous => "attachment_dangerous",
    AttachmentError => "attachment_error",
    AttachmentOpenTitle => "attachment_open_title",
    AttachmentOpenBody => "attachment_open_body",
    AttachmentSaveAs => "attachment_save_as",
    AttachmentSaved => "attachment_saved",
    AttachmentsEmpty => "attachments_empty",
    Cancel => "cancel",
    CommentsEmpty => "comments_empty",
    CommentsFilter => "comments_filter",
    CommentsUnsaved => "comments_unsaved",
    ConfirmDontAskAgain => "confirm_dont_ask_again",
    ConfirmLinkTitle => "confirm_link_title",
    ConfirmLinkBody => "confirm_link_body",
    ConfirmOpen => "confirm_open",
    CtxCopyPageImage => "ctx_copy_page_image",
    CtxExportPagePng => "ctx_export_page_png",
    EmailError => "email_error",
    EmailUnsavedWarning => "email_unsaved_warning",
    ExportPageSuccess => "export_page_success",
    FormClear => "form_clear",
    FormRequiredTitle => "form_required_title",
    FormRequiredBody => "form_required_body",
    FormRequiredSaveAnyway => "form_required_save_anyway",
    LayersEmpty => "layers_empty",
    LayersHint => "layers_hint",
    PageAccessibleLabel => "page_accessible_label",
    SaveCopySamePath => "save_copy_same_path",
    SaveNothingToSave => "save_nothing_to_save",
    SaveSuccess => "save_success",
    SettingsTitle => "settings_title",
    SettingsDefaultZoom => "settings_default_zoom",
    SettingsZoomRemember => "settings_zoom_remember",
    SettingsZoomFitWidth => "settings_zoom_fit_width",
    SettingsZoomFitPage => "settings_zoom_fit_page",
    SettingsZoomActual => "settings_zoom_actual",
    SettingsAuthor => "settings_author",
    SettingsHighContrast => "settings_high_contrast",
    SettingsConfirmLinks => "settings_confirm_links",
    ShortcutSave => "shortcut_save",
    ShortcutScrollKeys => "shortcut_scroll_keys",
    ShortcutDeleteAnnotation => "shortcut_delete_annotation",
    SnapshotCopied => "snapshot_copied",
    StampApproved => "stamp_approved",
    StampReviewed => "stamp_reviewed",
    StampReceived => "stamp_received",
    StampConfidential => "stamp_confidential",
    StampDraft => "stamp_draft",
    StampRejected => "stamp_rejected",
    TabComments => "tab_comments",
    TabAttachments => "tab_attachments",
    TabLayers => "tab_layers",
    ToolSave => "tool_save",
    ToolEmail => "tool_email",
    ToolReveal => "tool_reveal",
    ToolExportPage => "tool_export_page",
    ToolSnapshot => "tool_snapshot",
    ToolZoomArea => "tool_zoom_area",
    UnsavedTitle => "unsaved_title",
    UnsavedBody => "unsaved_body",
    UnsavedSave => "unsaved_save",
    UnsavedDiscard => "unsaved_discard",
    SigUntrustedBadge => "sig_untrusted_badge",
    SigCheckingBadge => "sig_checking_badge",
    SigBannerUntrusted => "sig_banner_untrusted",
    SigBannerChecking => "sig_banner_checking",
    SigSummaryUntrusted => "sig_summary_untrusted",
    SigTrustLabel => "sig_trust_label",
    SigRevocationLabel => "sig_revocation_label",
    SigTimestampLabel => "sig_timestamp_label",
    SigChainLabel => "sig_chain_label",
    TrustNotChecked => "trust_not_checked",
    TrustTrusted => "trust_trusted",
    TrustUnknownIssuer => "trust_unknown_issuer",
    TrustSelfSigned => "trust_self_signed",
    TrustExpired => "trust_expired",
    TrustInvalidChain => "trust_invalid_chain",
    TrustRevoked => "trust_revoked",
    TrustRevocationUnknown => "trust_revocation_unknown",
    RevNotChecked => "rev_not_checked",
    RevChecking => "rev_checking",
    RevGood => "rev_good",
    RevRevoked => "rev_revoked",
    RevRevokedAfter => "rev_revoked_after",
    RevUnknown => "rev_unknown",
    RevViaEmbeddedOcsp => "rev_via_embedded_ocsp",
    RevViaEmbeddedCrl => "rev_via_embedded_crl",
    RevViaOcsp => "rev_via_ocsp",
    RevViaCrl => "rev_via_crl",
    TsValid => "ts_valid",
    TsUntrustedTsa => "ts_untrusted_tsa",
    TsInvalid => "ts_invalid",
    SigDocTimestamp => "sig_doc_timestamp",
    ChainAnchorSystem => "chain_anchor_system",
    ChainAnchorUser => "chain_anchor_user",
    SigTrustCertBtn => "sig_trust_cert_btn",
    SigTrustCertHint => "sig_trust_cert_hint",
    SigCheckOnlineBtn => "sig_check_online_btn",
    SigManageTrustBtn => "sig_manage_trust_btn",
    SigTrustAdded => "sig_trust_added",
    TrustDialogTitle => "trust_dialog_title",
    TrustDialogHelp => "trust_dialog_help",
    TrustImportCertBtn => "trust_import_cert_btn",
    TrustImportTslBtn => "trust_import_tsl_btn",
    TrustTslWarning => "trust_tsl_warning",
    TrustRemoveBtn => "trust_remove_btn",
    TrustEmpty => "trust_empty",
    TrustImported => "trust_imported",
    TrustFromTsl => "trust_from_tsl",
    TrustCloseBtn => "trust_close_btn",
    TrustExpires => "trust_expires",
    SignSourceLabel => "sign_source_label",
    SignSourceP12 => "sign_source_p12",
    SignSourceSystem => "sign_source_system",
    SignSourceToken => "sign_source_token",
    SignNoCertsFound => "sign_no_certs_found",
    SignRefreshBtn => "sign_refresh_btn",
    SignLoadingCerts => "sign_loading_certs",
    SignPinLabel => "sign_pin_label",
    SignModuleLabel => "sign_module_label",
    SignModuleBrowse => "sign_module_browse",
    SignModuleNone => "sign_module_none",
    SignSigning => "sign_signing",
    SignCertIssuer => "sign_cert_issuer",
    SignCertExpiredTag => "sign_cert_expired_tag",
    SignTsaCheckbox => "sign_tsa_checkbox",
    SignTsaUrlLabel => "sign_tsa_url_label",
    SignErrorPin => "sign_error_pin",
    SignErrorNoSelection => "sign_error_no_selection",
    SignSystemUnsupported => "sign_system_unsupported",
}

#[derive(Debug, Clone)]
pub struct Translator {
    lang: Language,
    table: HashMap<String, String>,
    fallback: HashMap<String, String>,
}

impl Translator {
    pub fn new(lang: Language) -> Self {
        let fallback: HashMap<String, String> =
            serde_json::from_str(EN_JSON).unwrap_or_default();
        let table = match &lang {
            Language::Es => serde_json::from_str(ES_JSON).unwrap_or_default(),
            Language::En => fallback.clone(),
            Language::Custom(_) => fallback.clone(),
        };
        Self {
            lang,
            table,
            fallback,
        }
    }

    pub fn from_system() -> Self {
        Self::new(Language::detect_system())
    }

    /// Load an external JSON translation file for a custom language code.
    pub fn from_file(code: impl Into<String>, path: impl AsRef<Path>) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        let table: HashMap<String, String> =
            serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        let fallback: HashMap<String, String> =
            serde_json::from_str(EN_JSON).unwrap_or_default();
        Ok(Self {
            lang: Language::Custom(code.into()),
            table,
            fallback,
        })
    }

    pub fn language(&self) -> &Language {
        &self.lang
    }

    pub fn set_language(&mut self, lang: Language) {
        *self = Self::new(lang);
    }

    pub fn t(&self, key: TextKey) -> &str {
        let k = key.as_str();
        self.table
            .get(k)
            .or_else(|| self.fallback.get(k))
            .map(String::as_str)
            .unwrap_or(k)
    }

    pub fn t_fmt(&self, key: TextKey, args: &[(&str, &str)]) -> String {
        let mut s = self.t(key).to_owned();
        for (name, value) in args {
            let placeholder = format!("{{{name}}}");
            s = s.replace(&placeholder, value);
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_keys_exist_and_non_empty_in_es_and_en() {
        let es: HashMap<String, String> = serde_json::from_str(ES_JSON).unwrap();
        let en: HashMap<String, String> = serde_json::from_str(EN_JSON).unwrap();

        for key in TextKey::ALL {
            let k = key.as_str();
            let es_val = es.get(k).unwrap_or_else(|| panic!("missing key '{k}' in es.json"));
            assert!(!es_val.trim().is_empty(), "empty value for '{k}' in es.json");
            let en_val = en.get(k).unwrap_or_else(|| panic!("missing key '{k}' in en.json"));
            assert!(!en_val.trim().is_empty(), "empty value for '{k}' in en.json");
        }
    }

    #[test]
    fn formatting_replaces_placeholders() {
        let tr = Translator::new(Language::Es);
        let s = tr.t_fmt(TextKey::ToolbarPageLabel, &[("current", "2"), ("total", "10")]);
        assert_eq!(s, "Página 2 / 10");
    }
}
