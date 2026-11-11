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
        // Generated folders the inventory skipped are not part of the backed-up check
        // (owner decision), unless the asserted path is itself in one.
        let unread = if folder && !s.index.skipped_ancestor(path)? {
            s.index.skipped_generated_below(path)?
        } else {
            Vec::new()
        };
        if s.watcher_fault.lock().map_err(error)?.is_some()
            || !s.monitoring.covers(path)
            || s.audit.change_log_excluded(path)
            || s.index.changed_below(path, asserted_at)?
            || s.audit.changed_since(path, asserted_at, &unread)?
        {
            return Ok(false);
        }
        let Some(gap) = s.audit.gap_since(path, asserted_at)? else {
            return Ok(true);
        };
        Ok(!folder
            || s.index.observed_after(path, &gap)?
            || s.audit.checksum_complete_after(path, &gap, asserted_at)?)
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
/// events or source observations are always checked by the next operation. The
/// second field holds that operation's copy completion of Migrate now marks.
#[derive(Default)]
pub struct ConfirmationCache(
    RefCell<HashMap<String, bool>>,
    RefCell<Option<Option<HashMap<String, bool>>>>,
);

impl ConfirmationCache {
    /// Whether the Migrate now mark with decision `key` has a complete pass for the
    /// current copy destination under its current pass signature. Looked up once per
    /// operation; None when the destination is unavailable or the state is unknown.
    pub fn copy_checked(&self, s: &AppState, doc: &Value, key: &str) -> Option<bool> {
        let mut checked = self.1.borrow_mut();
        let checked = checked.get_or_insert_with(|| {
            let destination = crate::copy_destination(s);
            destination.available.then(|| s.copy_queue.migrate_now_checked(doc, &s.volumes, &destination).ok()).flatten()
        });
        checked.as_ref()?.get(key).copied()
    }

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

#[cfg(test)]
mod generated_folder_tests {
    use super::*;
    use serde_json::json;
    use std::{path::Path, sync::Arc, time::Duration};

    const ASSERTIONS: [&str; 2] = ["on-external", "manual-confirmed"];
    fn pause() {
        // Saved times have millisecond precision; keep each step in a later millisecond.
        std::thread::sleep(Duration::from_millis(5));
    }
    fn text(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }
    /// A metadata inventory of `folder`, as the owner starts one.
    fn scan(s: &AppState, folder: &Path, include_generated: bool) {
        s.index.start(vec![text(folder)], s.volumes.clone(), false, include_generated).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while s.index.running.load(Ordering::SeqCst) {
            assert!(std::time::Instant::now() < deadline, "inventory did not finish");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(s.index.scan_status().unwrap()["status"], "complete");
    }
    fn status(s: &AppState, path: &Path) -> serde_json::Value {
        crate::details_service(s, text(path)).unwrap()["effective"]["status"].clone()
    }
    fn gap(s: &AppState) {
        pause();
        s.audit.record_watch_gap("", "Fixture: the app was closed and reopened").unwrap();
        pause();
    }
    /// `Work` with an ordinary file, a subfolder with a file, and a generated
    /// `node_modules` package folder, inventoried with `include_generated`.
    fn work_with_generated(include_generated: bool) -> (AppState, std::path::PathBuf) {
        let s = crate::tests::fixture();
        let work = Path::new(&s.volumes[0].root).join("Work");
        std::fs::write(work.join("content.txt"), b"same bytes").unwrap();
        std::fs::write(work.join("Child").join("kept.txt"), b"kept").unwrap();
        let package = work.join("node_modules").join("pkg");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("index.js"), b"module.exports = 1;").unwrap();
        scan(&s, &work, include_generated);
        (s, work)
    }
    fn assert_work(s: &AppState, work: &Path, status_name: &str) {
        pause();
        crate::tests::apply(s, &format!("assert-{status_name}"),
            json!({"type":"classify","path":text(work),"status":status_name}));
        assert_eq!(status(s, work), status_name);
    }
    fn rows_beneath(s: &AppState, folder: &Path) -> Vec<(String, Option<String>, Option<String>)> {
        let db = s.index.connect().unwrap();
        let mut q = db.prepare("SELECT path,observed_at,signature FROM directories WHERE path=?1 OR path>=?2 AND path<?3 ORDER BY path").unwrap();
        let low = format!("{}\\", text(folder));
        let rows = q.query_map(rusqlite::params![text(folder), low, format!("{low}\u{10ffff}")],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap();
        rows.collect::<Result<Vec<_>, _>>().unwrap()
    }

    #[test]
    fn a_skipped_generated_folder_does_not_block_recovery_by_metadata() {
        for name in ASSERTIONS {
            let (s, work) = work_with_generated(false);
            assert!(s.index.skipped_ancestor(&text(&work.join("node_modules"))).unwrap());
            assert_work(&s, &work, name);
            gap(&s);
            assert_eq!(status(&s, &work), "attention", "{name}");
            scan(&s, &work, false);
            assert_eq!(status(&s, &work), name,
                "{name}: everything the app reads is unchanged; the skipped generated folder is not checked");
        }
    }

    #[test]
    fn a_change_the_app_does_read_still_blocks_recovery_beside_a_generated_folder() {
        for name in ASSERTIONS {
            let (s, work) = work_with_generated(false);
            assert_work(&s, &work, name);
            gap(&s);
            std::fs::write(work.join("Child").join("kept.txt"), b"a different length").unwrap();
            pause();
            scan(&s, &work, false);
            assert_eq!(status(&s, &work), "attention", "{name}");
        }
    }

    #[test]
    fn a_never_read_folder_that_is_not_a_recorded_generated_skip_still_blocks() {
        for name in ASSERTIONS {
            let (s, work) = work_with_generated(false);
            let plain = work.join("Plain");
            std::fs::create_dir(&plain).unwrap();
            // Only Work and Child are read, as the background re-check would:
            // Plain is listed by its parent but never enumerated itself.
            for folder in [&work, &work.join("Child")] {
                s.index.refresh(&text(folder), &s.volumes, None, false).unwrap();
            }
            assert!(!s.index.skipped_ancestor(&text(&plain)).unwrap());
            assert_work(&s, &work, name);
            gap(&s);
            for folder in [&work, &work.join("Child")] {
                s.index.refresh(&text(folder), &s.volumes, None, false).unwrap();
            }
            assert_eq!(status(&s, &work), "attention", "{name}: Plain was never read");
        }
    }

    #[test]
    fn a_generated_name_that_was_read_normally_must_be_read_again() {
        for name in ASSERTIONS {
            let (s, work) = work_with_generated(true);
            let modules = work.join("node_modules");
            assert!(!s.index.skipped_ancestor(&text(&modules)).unwrap());
            assert_work(&s, &work, name);
            gap(&s);
            for folder in [&work, &work.join("Child")] {
                s.index.refresh(&text(folder), &s.volumes, None, false).unwrap();
            }
            assert_eq!(status(&s, &work), "attention", "{name}: node_modules was read before, so it must be read again");
            for folder in [&modules, &modules.join("pkg")] {
                s.index.refresh(&text(folder), &s.volumes, None, false).unwrap();
            }
            assert_eq!(status(&s, &work), name, "{name}");
        }
    }

    #[test]
    fn events_inside_a_skipped_generated_folder_are_not_part_of_the_check() {
        for name in ASSERTIONS {
            let (s, work) = work_with_generated(false);
            assert_work(&s, &work, name);
            let modules = work.join("node_modules");
            s.audit.record_watch_change(&text(&modules.join("pkg").join("index.js")), "modified").unwrap();
            s.audit.record_watch_change(&text(&modules.join("pkg")), "created").unwrap();
            pause();
            assert_eq!(status(&s, &work), name, "{name}: changes inside node_modules are not checked");
            s.audit.record_watch_change(&text(&modules), "removed").unwrap();
            pause();
            assert_eq!(status(&s, &work), "attention", "{name}: the generated folder's own entry still counts");
        }
        // Asserting the generated folder itself keeps its contents in the check.
        let (s, work) = work_with_generated(false);
        let modules = work.join("node_modules");
        assert_work(&s, &modules, "on-external");
        s.audit.record_watch_change(&text(&modules.join("pkg").join("index.js")), "modified").unwrap();
        pause();
        assert_eq!(status(&s, &modules), "attention");
    }

    #[test]
    fn the_asserted_generated_folder_itself_cannot_recover_by_metadata() {
        let (s, work) = work_with_generated(false);
        let modules = work.join("node_modules");
        assert_work(&s, &modules, "on-external");
        gap(&s);
        scan(&s, &work, false);
        assert_eq!(status(&s, &modules), "attention", "nothing inside it was read");
    }

    #[test]
    fn the_background_recheck_restores_the_mark_without_reading_inside_the_generated_folder() {
        for name in ASSERTIONS {
            // An earlier scan read node_modules; the latest one skipped it, leaving
            // legacy rows beneath the recorded skip.
            let (s, work) = work_with_generated(true);
            scan(&s, &work, false);
            let modules = work.join("node_modules");
            assert!(s.index.skipped_ancestor(&text(&modules)).unwrap());
            let s = Arc::new(s);
            assert_work(&s, &work, name);
            gap(&s);
            let untouched = rows_beneath(&s, &modules);
            assert_eq!(untouched.len(), 2, "node_modules and pkg rows from the earlier scan");
            start_recheck(&s);
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while s.recheck.running() {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(status(&s, &work), name, "{name}: restored with no manual scan");
            assert_eq!(rows_beneath(&s, &modules), untouched, "{name}: nothing inside node_modules was read");
        }
    }
}
