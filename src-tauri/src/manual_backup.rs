use crate::filesystem::Volume;
use crate::{filesystem, store::error, AppState};
use serde_json::Value;
use std::{
    cell::RefCell,
    collections::HashMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
};

/// Watched roots whose live change monitoring is not running in this session: the
/// watcher could not start, or stopped for that root. An unobserved interval there is
/// still open, so no later re-observation can show an assertion below it is current.
#[derive(Default)]
pub struct Monitoring {
    unmonitored: Mutex<Vec<String>>,
}

impl Monitoring {
    pub fn starting(&self) {
        if let Ok(mut roots) = self.unmonitored.lock() {
            roots.clear();
        }
    }
    pub fn stopped(&self, root: &str) {
        if let Ok(mut roots) = self.unmonitored.lock() {
            roots.push(root.to_string());
        }
    }
    fn covers(&self, path: &str) -> bool {
        self.unmonitored
            .lock()
            .is_ok_and(|roots| !roots.iter().any(|root| filesystem::under(path, root)))
    }
}

/// Whether a backup assertion at `path` made at `asserted_at` is still supported, apart
/// from the live fingerprint each caller compares: live monitoring is running, nothing
/// changed at or below the path since then, and every unobserved interval (gap) since
/// then is covered. For a folder, a gap is covered by a complete metadata re-observation
/// or checksum pass of the whole scope after it; for a file or link, the caller's live
/// fingerprint comparison is that evidence.
pub(crate) fn unchanged_since(s: &AppState, path: &str, folder: bool, asserted_at: &str) -> bool {
    (|| -> Result<bool, String> {
        // Changes inside a folder excluded from the change log are not observed, so an
        // assertion on such a path is never treated as covered by live monitoring.
        if s.watcher_fault.lock().map_err(error)?.is_some()
            || !s.monitoring.covers(path)
            || s.audit.change_log_excluded(path)
            || s.index.changed_below(path, asserted_at)?
            || s.audit.changed_since(path, asserted_at)?
        {
            return Ok(false);
        }
        let Some(gap) = s.audit.gap_since(path, asserted_at)? else {
            return Ok(true);
        };
        Ok(!folder
            || s.index.observed_after(path, &gap)?
            || s.audit.checksum_complete_after(path, &gap)?)
    })()
    .unwrap_or(false)
}

/// The background re-check that follows a recorded gap. Exit cancels it.
#[derive(Default)]
pub struct Recheck {
    cancel: AtomicBool,
    running: AtomicBool,
}

impl Recheck {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
    #[cfg(test)]
    pub fn running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }
}

/// Folders the owner asserted as backed up ("Already on F:" or manual-confirmed),
/// with their assertion times, shortest path first.
fn asserted_scopes(s: &AppState) -> Vec<(String, String)> {
    let Ok(doc) = crate::document(s) else {
        return Vec::new();
    };
    let mut scopes = Vec::new();
    for decision in doc["decisions"].as_object().into_iter().flat_map(|marks| marks.values()) {
        if decision["noteOnly"] == true
            || !matches!(decision["status"].as_str(), Some("on-external" | "manual-confirmed"))
        {
            continue;
        }
        let (Some(id), Some(relative), Some(at)) = (
            decision["volumeId"].as_str(),
            decision["relativePath"].as_str(),
            decision["decidedAt"].as_str(),
        ) else {
            continue;
        };
        let Some(volume) = s.volumes.iter().find(|volume| volume.id == id && volume.available) else {
            continue;
        };
        let path = if relative.is_empty() {
            volume.root.clone()
        } else {
            format!("{}\\{relative}", volume.root.trim_end_matches('\\'))
        };
        scopes.push((path, at.to_string()));
    }
    scopes.sort_by_key(|(path, _)| path.len());
    scopes
}

/// After a gap is recorded, re-observe the metadata of every folder below each folder
/// backup assertion that the gap left unproven, so an unchanged folder recovers without
/// the owner scanning it. Only folders observed before are re-read, one at a time with
/// the existing single-directory observation, never through the inventory queue. It
/// does nothing without assertions, yields to a running inventory, and stops when Exit
/// is requested.
pub fn start_recheck(state: &crate::Shared) {
    if crate::healthy_owner(state).is_err() {
        return;
    }
    let scopes = asserted_scopes(state);
    if scopes.is_empty() || state.recheck.running.swap(true, Ordering::SeqCst) {
        return;
    }
    state.recheck.cancel.store(false, Ordering::SeqCst);
    let s = state.clone();
    let spawned = std::thread::Builder::new()
        .name("migration-assertion-recheck".into())
        .spawn(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| recheck(&s, scopes)));
            s.recheck.running.store(false, Ordering::SeqCst);
        });
    if spawned.is_err() {
        state.recheck.running.store(false, Ordering::SeqCst);
    }
}

fn recheck(s: &AppState, scopes: Vec<(String, String)>) {
    let cancel = &s.recheck.cancel;
    let mut walked: Vec<String> = Vec::new();
    for (scope, asserted_at) in scopes {
        let eligible = (|| -> Result<bool, String> {
            if walked.iter().any(|done| filesystem::under(&scope, done)) {
                return Ok(false);
            }
            let (path, _guards) = filesystem::guard_path(&scope, &s.volumes, false)?;
            if filesystem::inspect(&path).kind != "folder" {
                return Ok(false);
            }
            let Some(gap) = s.audit.gap_since(&scope, &asserted_at)? else {
                return Ok(false);
            };
            Ok(!s.index.changed_below(&scope, &asserted_at)? && !s.index.observed_after(&scope, &gap)?)
        })();
        if eligible != Ok(true) {
            continue;
        }
        walked.push(scope.clone());
        let mut last = String::new();
        'scope: loop {
            let Ok(batch) = s.index.observed_folders(&scope, &last, 256) else {
                break;
            };
            if batch.is_empty() {
                break;
            }
            for folder in batch {
                if cancel.load(Ordering::SeqCst) {
                    return;
                }
                // Exit waits for open observations and refuses new ones once requested.
                let Ok(_observation) = s.background.observe() else {
                    return;
                };
                match s.index.refresh_outside_scan(&folder, &s.volumes, cancel) {
                    Ok(()) => {}
                    Err(problem) if problem == "Paused" || problem == crate::index::SCAN_OWNS_ENUMERATION => return,
                    // A folder that cannot be re-read leaves this assertion unproven.
                    Err(_) => break 'scope,
                }
                last = folder;
            }
        }
    }
}

/// Results are shared only during one read/planning operation, so later watcher
/// events or source observations are always checked by the next operation.
#[derive(Default)]
pub struct ConfirmationCache(RefCell<HashMap<String, bool>>);

impl ConfirmationCache {
    pub fn current(&self, s: &AppState, decision: &Value, volume: &Volume) -> bool {
        let Some(relative) = decision["relativePath"].as_str() else {
            return false;
        };
        let Some(asserted_at) = decision["decidedAt"].as_str() else {
            return false;
        };
        let Some(fingerprint) = decision["snapshot"]["fingerprint"].as_str() else {
            return false;
        };
        if decision["volumeId"] != volume.id {
            return false;
        }
        let key = format!(
            "{}|{}|{asserted_at}|{fingerprint}",
            volume.id,
            relative.to_lowercase()
        );
        if let Some(current) = self.0.borrow().get(&key) {
            return *current;
        }
        let source = if relative.is_empty() {
            PathBuf::from(&volume.root)
        } else {
            PathBuf::from(&volume.root).join(relative)
        };
        let source = source.to_string_lossy().into_owned();
        let current =
            filesystem::guard_path(&source, &s.volumes, false).is_ok_and(|(path, _guards)| {
                let observed = filesystem::inspect(&path);
                observed.problem.is_none()
                    && observed.fingerprint == fingerprint
                    && unchanged_since(s, &source, observed.kind == "folder", asserted_at)
            });
        self.0.borrow_mut().insert(key, current);
        current
    }
}
