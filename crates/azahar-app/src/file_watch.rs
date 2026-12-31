//! Lightweight polling watcher that reports when open PDFs change on disk.
//!
//! A single background thread stats each watched path about once a second. A change is
//! reported only after the file's size and modification time stay the same for two
//! consecutive polls, so files that are still being written are not reloaded half-way.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime};

use eframe::egui;

const POLL_INTERVAL: Duration = Duration::from_millis(700);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    modified: Option<SystemTime>,
    len: u64,
}

impl FileStamp {
    pub fn of(path: &std::path::Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        Some(Self {
            modified: meta.modified().ok(),
            len: meta.len(),
        })
    }
}

/// Per-path state: last stamp seen by a poll and the stamp the app already knows about.
struct Watched {
    last_seen: Option<FileStamp>,
    acknowledged: Option<FileStamp>,
}

/// Decide whether a newly polled stamp should be reported as a change.
fn should_report(state: &mut Watched, now: Option<FileStamp>) -> bool {
    let stable = now.is_some() && now == state.last_seen;
    state.last_seen = now;
    if stable && now != state.acknowledged {
        state.acknowledged = now;
        return true;
    }
    false
}

pub struct FileWatcher {
    /// Paths to watch, each with the stamp of the bytes currently loaded in the app.
    watched: Arc<Mutex<Vec<(PathBuf, Option<FileStamp>)>>>,
    pub rx: Receiver<PathBuf>,
}

impl FileWatcher {
    pub fn spawn(ctx: egui::Context) -> Self {
        let watched: Arc<Mutex<Vec<(PathBuf, Option<FileStamp>)>>> = Arc::default();
        let (tx, rx) = mpsc::channel();
        let shared = Arc::clone(&watched);
        let _ = thread::Builder::new()
            .name("azahar-file-watch".into())
            .spawn(move || poll_loop(shared, tx, ctx));
        Self { watched, rx }
    }

    /// Replace the watched set; `stamp` is what the app currently has loaded for the path.
    pub fn set_watched(&self, paths: Vec<(PathBuf, Option<FileStamp>)>) {
        if let Ok(mut w) = self.watched.lock() {
            *w = paths;
        }
    }
}

fn poll_loop(
    watched: Arc<Mutex<Vec<(PathBuf, Option<FileStamp>)>>>,
    tx: Sender<PathBuf>,
    ctx: egui::Context,
) {
    let mut state: HashMap<PathBuf, Watched> = HashMap::new();
    loop {
        thread::sleep(POLL_INTERVAL);
        let snapshot = match watched.lock() {
            Ok(w) => w.clone(),
            Err(_) => return,
        };
        state.retain(|p, _| snapshot.iter().any(|(sp, _)| sp == p));
        let mut changed = false;
        for (path, loaded) in snapshot {
            let now = FileStamp::of(&path);
            let entry = state.entry(path.clone()).or_insert(Watched {
                last_seen: loaded,
                acknowledged: loaded,
            });
            // The app reloaded or reopened the file: adopt its stamp as the baseline.
            if loaded.is_some() && loaded != entry.acknowledged && loaded == now {
                entry.acknowledged = loaded;
            }
            if should_report(entry, now) {
                if tx.send(path).is_err() {
                    return;
                }
                changed = true;
            }
        }
        if changed {
            ctx.request_repaint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(len: u64) -> Option<FileStamp> {
        Some(FileStamp {
            modified: None,
            len,
        })
    }

    #[test]
    fn reports_only_after_stamp_is_stable() {
        let mut w = Watched {
            last_seen: stamp(1),
            acknowledged: stamp(1),
        };
        assert!(!should_report(&mut w, stamp(1)));
        // Writer still busy: size keeps changing.
        assert!(!should_report(&mut w, stamp(5)));
        assert!(!should_report(&mut w, stamp(9)));
        // Stable for two polls -> reported once.
        assert!(should_report(&mut w, stamp(9)));
        assert!(!should_report(&mut w, stamp(9)));
        // Deleted file is never reported.
        assert!(!should_report(&mut w, None));
        assert!(!should_report(&mut w, None));
    }
}
