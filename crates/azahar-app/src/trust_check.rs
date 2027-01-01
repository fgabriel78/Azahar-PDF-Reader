//! Background signer-trust evaluation.
//!
//! `verify_pdf` (integrity) runs synchronously when a document is opened. Trust
//! evaluation needs the OS root store (slow-ish to load) and optional OCSP/CRL
//! network queries, so it runs on worker threads: first an offline pass
//! (anchors + embedded revocation data) whose result is shown immediately, then
//! an online revocation pass that refines it.

use std::collections::HashSet;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};

use azahar_sign::trust::TrustStore;
use azahar_sign::{check_revocation_online, evaluate_trust, VerifyReport};
use eframe::egui;

use crate::document_tab::DocTab;
use crate::prefs::AppPrefs;

struct TrustResult {
    tab_id: u64,
    generation: u64,
    report: VerifyReport,
    finished: bool,
}

pub struct TrustChecker {
    store: Arc<Mutex<Option<Arc<TrustStore>>>>,
    tx: Sender<TrustResult>,
    rx: Receiver<TrustResult>,
    started: HashSet<u64>,
    pending: HashSet<u64>,
    generation: u64,
    pub online: bool,
}

impl Default for TrustChecker {
    fn default() -> Self {
        let (tx, rx) = channel();
        Self {
            store: Arc::new(Mutex::new(None)),
            tx,
            rx,
            started: HashSet::new(),
            pending: HashSet::new(),
            generation: 0,
            online: true,
        }
    }
}

fn shared_store(cache: &Mutex<Option<Arc<TrustStore>>>) -> Arc<TrustStore> {
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(s) = guard.as_ref() {
        return s.clone();
    }
    let dir = AppPrefs::trusted_certs_dir();
    let store = Arc::new(TrustStore::load(dir.as_deref()));
    *guard = Some(store.clone());
    store
}

impl TrustChecker {
    /// True while a trust/revocation check for `tab_id` is still running.
    pub fn is_pending(&self, tab_id: u64) -> bool {
        self.pending.contains(&tab_id)
    }

    /// Reload trust anchors and re-evaluate every open document (e.g. after
    /// the user trusted or removed a certificate).
    pub fn invalidate(&mut self) {
        self.generation += 1;
        self.started.clear();
        self.pending.clear();
        *self.store.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Re-run only the online revocation check for one tab.
    pub fn recheck(&mut self, tab_id: u64) {
        self.started.remove(&tab_id);
    }

    /// Apply finished results and start checks for newly opened signed tabs.
    pub fn poll(&mut self, tabs: &mut [DocTab], ctx: &egui::Context) {
        while let Ok(res) = self.rx.try_recv() {
            if res.generation != self.generation {
                continue;
            }
            if res.finished {
                self.pending.remove(&res.tab_id);
            }
            if let Some(tab) = tabs.iter_mut().find(|t| t.id == res.tab_id) {
                let same_doc = tab
                    .verify_report
                    .as_ref()
                    .is_some_and(|r| r.signatures.len() == res.report.signatures.len());
                if same_doc {
                    tab.verify_report = Some(res.report);
                }
            }
        }

        for tab in tabs.iter() {
            if self.started.contains(&tab.id) {
                continue;
            }
            let Some(report) = tab.verify_report.as_ref() else {
                continue;
            };
            if report.signatures.is_empty() {
                continue;
            }
            self.started.insert(tab.id);
            self.pending.insert(tab.id);
            let mut report = report.clone();
            let tab_id = tab.id;
            let generation = self.generation;
            let online = self.online;
            let tx = self.tx.clone();
            let cache = self.store.clone();
            let ctx = ctx.clone();
            let spawned = std::thread::Builder::new()
                .name("azahar-trust".into())
                .spawn(move || {
                    let store = shared_store(&cache);
                    evaluate_trust(&mut report, &store);
                    let send = |report: VerifyReport, finished: bool| {
                        let _ = tx.send(TrustResult {
                            tab_id,
                            generation,
                            report,
                            finished,
                        });
                        ctx.request_repaint();
                    };
                    if !online {
                        send(report, true);
                        return;
                    }
                    send(report.clone(), false);
                    check_revocation_online(&mut report, &store);
                    send(report, true);
                });
            if spawned.is_err() {
                self.pending.remove(&tab_id);
            }
        }
    }
}
