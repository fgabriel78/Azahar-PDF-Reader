use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub const MAX_RECENT_FILES: usize = 15;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentEntry {
    pub path: PathBuf,
    pub file_name: String,
    pub page_count: usize,
    pub file_size: u64,
    pub last_opened_unix: u64,
    #[serde(default)]
    pub last_page: usize,
    #[serde(default)]
    pub zoom_pct: Option<u32>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct RecentFiles {
    pub entries: Vec<RecentEntry>,
}

impl RecentFiles {
    fn config_path() -> Option<PathBuf> {
        #[cfg(target_os = "windows")]
        {
            std::env::var_os("APPDATA")
                .map(|base| PathBuf::from(base).join("AzaharPDFReader").join("recent.json"))
        }
        #[cfg(not(target_os = "windows"))]
        {
            std::env::var_os("HOME").map(|home| {
                PathBuf::from(home)
                    .join(".config")
                    .join("azahar-pdf-reader")
                    .join("recent.json")
            })
        }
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

    pub fn record(&mut self, path: &Path, page_count: usize, file_size: u64) {
        self.record_no_save(path, page_count, file_size);
        self.save();
    }

    pub fn record_no_save(&mut self, path: &Path, page_count: usize, file_size: u64) {
        let (last_page, zoom_pct) = self
            .entries
            .iter()
            .find(|e| paths_equal(&e.path, path))
            .map(|e| (e.last_page, e.zoom_pct))
            .unwrap_or((0, None));
        self.entries.retain(|e| !paths_equal(&e.path, path));
        let file_name = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        let last_opened_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.entries.insert(
            0,
            RecentEntry {
                path: path.to_path_buf(),
                file_name,
                page_count,
                file_size,
                last_opened_unix,
                last_page,
                zoom_pct,
            },
        );
        self.entries.truncate(MAX_RECENT_FILES);
    }

    pub fn update_position(&mut self, path: &Path, page: usize, zoom_pct: u32) {
        if self.update_position_no_save(path, page, zoom_pct) {
            self.save();
        }
    }

    pub fn update_position_no_save(&mut self, path: &Path, page: usize, zoom_pct: u32) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|e| paths_equal(&e.path, path)) else {
            return false;
        };
        let new_zoom = Some(zoom_pct);
        if entry.last_page == page && entry.zoom_pct == new_zoom {
            return false;
        }
        entry.last_page = page;
        entry.zoom_pct = new_zoom;
        true
    }

    pub fn saved_position(&self, path: &Path) -> Option<(usize, Option<u32>)> {
        self.entries
            .iter()
            .find(|e| paths_equal(&e.path, path))
            .map(|e| (e.last_page, e.zoom_pct))
    }

    pub fn remove(&mut self, path: &Path) {
        self.entries.retain(|e| !paths_equal(&e.path, path));
        self.save();
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.save();
    }
}

pub fn paths_equal(a: &Path, b: &Path) -> bool {
    #[cfg(target_os = "windows")]
    {
        a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
    }
    #[cfg(not(target_os = "windows"))]
    {
        a == b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backwards_compatible_deserialization_without_position() {
        let legacy_json = r#"{
            "entries": [
                {
                    "path": "/tmp/sample.pdf",
                    "file_name": "sample.pdf",
                    "page_count": 12,
                    "file_size": 4096,
                    "last_opened_unix": 1700000000
                }
            ]
        }"#;
        let recent: RecentFiles = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(recent.entries.len(), 1);
        assert_eq!(recent.entries[0].last_page, 0);
        assert_eq!(recent.entries[0].zoom_pct, None);
        assert_eq!(
            recent.saved_position(Path::new("/tmp/sample.pdf")),
            Some((0, None))
        );
    }

    #[test]
    fn update_and_preserve_position_on_rerecord() {
        let mut recent = RecentFiles::default();
        let p1 = Path::new("/tmp/alpha.pdf");
        let p2 = Path::new("/tmp/beta.pdf");

        recent.record_no_save(p1, 10, 1024);
        assert_eq!(recent.saved_position(p1), Some((0, None)));
        assert_eq!(recent.saved_position(p2), None);

        assert!(!recent.update_position_no_save(p2, 3, 125));
        assert!(recent.update_position_no_save(p1, 4, 150));
        assert!(!recent.update_position_no_save(p1, 4, 150));
        assert_eq!(recent.saved_position(p1), Some((4, Some(150))));

        recent.record_no_save(p2, 5, 512);
        recent.record_no_save(p1, 12, 2048);
        assert_eq!(recent.entries[0].path, p1);
        assert_eq!(recent.entries[0].page_count, 12);
        assert_eq!(recent.entries[0].file_size, 2048);
        assert_eq!(recent.saved_position(p1), Some((4, Some(150))));
    }
}
