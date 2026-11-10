use crate::filesystem::Volume;
use crate::{filesystem, store::error, AppState};
use serde_json::Value;
use std::{cell::RefCell, collections::HashMap, path::PathBuf, sync::Mutex};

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
        if s.watcher_fault.lock().map_err(error)?.is_some()
            || !s.monitoring.covers(path)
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
