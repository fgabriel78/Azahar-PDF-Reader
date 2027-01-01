use std::path::PathBuf;

use azahar_i18n::Language;
use serde::{Deserialize, Serialize};

use crate::theme::ReadingMode;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppPrefs {
    pub dark_mode: bool,
    pub language: Option<String>,
    pub reading_mode: String,
    pub show_sidebar: bool,
    pub ribbon_collapsed: bool,
    /// "remember" (last used), "width", "page" or "100".
    pub default_zoom: String,
    pub high_contrast: bool,
    /// Ask before opening web links found in documents.
    pub confirm_links: bool,
    /// Author written into new annotations; empty uses the OS user name.
    pub author_name: String,
    /// Last signing key source: "p12", "system" or "pkcs11".
    pub sign_source: String,
    /// Last certificate id chosen from the system store / token.
    pub sign_cert_id: Option<String>,
    /// PKCS#11 module path chosen by the user (auto-detected when empty).
    pub pkcs11_module: Option<String>,
    /// Add an RFC 3161 timestamp (PAdES-B-T) when signing.
    pub tsa_enabled: bool,
    pub tsa_url: String,
}

impl Default for AppPrefs {
    fn default() -> Self {
        Self {
            dark_mode: false,
            language: None,
            reading_mode: "day".to_string(),
            show_sidebar: true,
            ribbon_collapsed: false,
            default_zoom: "remember".to_string(),
            high_contrast: false,
            confirm_links: true,
            author_name: String::new(),
            sign_source: "p12".to_string(),
            sign_cert_id: None,
            pkcs11_module: None,
            tsa_enabled: false,
            tsa_url: azahar_sign::DEFAULT_TSA_URL.to_string(),
        }
    }
}

impl AppPrefs {
    fn config_path() -> Option<PathBuf> {
        Self::config_dir().map(|d| d.join("prefs.json"))
    }

    pub fn config_dir() -> Option<PathBuf> {
        #[cfg(target_os = "windows")]
        {
            std::env::var_os("APPDATA").map(|base| PathBuf::from(base).join("AzaharPDFReader"))
        }
        #[cfg(not(target_os = "windows"))]
        {
            std::env::var_os("HOME")
                .map(|home| PathBuf::from(home).join(".config").join("azahar-pdf-reader"))
        }
    }

    /// Folder of user-trusted certificates (signature validation anchors).
    pub fn trusted_certs_dir() -> Option<PathBuf> {
        Self::config_dir().map(|d| d.join("trusted-certs"))
    }

    pub fn load() -> Self {
        let Some(path) = Self::config_path() else {
            return Self::default();
        };
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    pub fn save(&self) {
        let Some(path) = Self::config_path() else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, json);
        }
    }

    pub fn reading_mode(&self) -> ReadingMode {
        match self.reading_mode.as_str() {
            "day" => ReadingMode::Day,
            "eye" => ReadingMode::EyeProtection,
            "parchment" => ReadingMode::Parchment,
            "night" => ReadingMode::Night,
            _ => ReadingMode::Day,
        }
    }

    pub fn set_reading_mode(&mut self, mode: ReadingMode) {
        self.reading_mode = match mode {
            ReadingMode::Day => "day",
            ReadingMode::EyeProtection => "eye",
            ReadingMode::Parchment => "parchment",
            ReadingMode::Night => "night",
        }
        .to_string();
    }

    pub fn language_enum(&self) -> Option<Language> {
        let code = self.language.as_deref()?.trim();
        if code.is_empty() {
            return None;
        }
        match code {
            "es" => Some(Language::Es),
            "en" => Some(Language::En),
            other => Some(Language::Custom(other.to_string())),
        }
    }

    pub fn set_language(&mut self, lang: &Language) {
        self.language = Some(lang.code().to_string());
    }

    /// Author for new annotations: the configured name or the OS account name.
    pub fn effective_author(&self) -> String {
        let name = self.author_name.trim();
        if !name.is_empty() {
            return name.to_string();
        }
        std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_from_empty_json() {
        let prefs: AppPrefs = serde_json::from_str("{}").unwrap();
        assert_eq!(prefs, AppPrefs::default());
        assert!(!prefs.dark_mode);
        assert_eq!(prefs.language, None);
        assert_eq!(prefs.reading_mode, "day");
        assert_eq!(prefs.reading_mode(), ReadingMode::Day);
        assert!(prefs.show_sidebar);
        assert!(!prefs.ribbon_collapsed);
    }

    #[test]
    fn json_round_trip() {
        let mut prefs = AppPrefs {
            dark_mode: true,
            language: None,
            reading_mode: "day".to_string(),
            show_sidebar: false,
            ribbon_collapsed: true,
            tsa_enabled: true,
            ..Default::default()
        };
        prefs.set_reading_mode(ReadingMode::Parchment);
        prefs.set_language(&Language::Es);

        let json = serde_json::to_string(&prefs).unwrap();
        let decoded: AppPrefs = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, prefs);
        assert_eq!(decoded.reading_mode(), ReadingMode::Parchment);
        assert_eq!(decoded.language_enum(), Some(Language::Es));
    }

    #[test]
    fn reading_mode_and_language_helpers() {
        let mut prefs = AppPrefs::default();

        for (raw, expected) in [
            ("day", ReadingMode::Day),
            ("eye", ReadingMode::EyeProtection),
            ("parchment", ReadingMode::Parchment),
            ("night", ReadingMode::Night),
            ("unknown", ReadingMode::Day),
        ] {
            prefs.reading_mode = raw.to_string();
            assert_eq!(prefs.reading_mode(), expected);
        }

        for mode in ReadingMode::ALL {
            prefs.set_reading_mode(mode);
            assert_eq!(prefs.reading_mode(), mode);
        }

        prefs.language = None;
        assert_eq!(prefs.language_enum(), None);
        prefs.language = Some("   ".to_string());
        assert_eq!(prefs.language_enum(), None);
        prefs.set_language(&Language::En);
        assert_eq!(prefs.language_enum(), Some(Language::En));
        prefs.set_language(&Language::Es);
        assert_eq!(prefs.language_enum(), Some(Language::Es));
        prefs.set_language(&Language::Custom("fr".to_string()));
        assert_eq!(
            prefs.language_enum(),
            Some(Language::Custom("fr".to_string()))
        );
    }
}
