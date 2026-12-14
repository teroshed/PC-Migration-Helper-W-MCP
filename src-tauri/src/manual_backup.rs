mod change_time;
pub(crate) use change_time::file_change_time;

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
    pub(crate) fn covers(&self, path: &str) -> bool {
        self.unmonitored
            .lock()
            .is_ok_and(|roots| !roots.iter().any(|root| filesystem::under(path, root)))
    }
}

/// Whether a backup assertion at `path` made at `asserted_at` (D) is still supported,
/// apart from the live fingerprint each caller compares.
///
/// - Live monitoring must be running for the path, with no retained fault, and must
///   not exclude it; a watcher event at or below the path after D is a change.
/// - With no unobserved interval (gap) since D, the watcher is the arbiter: every
///   change after D raised an event. A difference the inventory or the checksum audit
///   finds later is stamped when it was found, so without an event it predates D.
/// - After a gap G, a digest change with unchanged metadata found after G cannot be
///   dated and counts. A file is otherwise judged by its live fingerprint. A folder is
///   covered by metadata when its baseline (a complete re-observation finished after D
///   with no gap in between, at T_b) precedes G, nothing differs from that baseline, and
///   the subtree was re-observed after G, and NTFS change times agree; or by content when a checksum pass after
///   G completely covered it, recorded nothing new since D, and neither the audit nor
///   the inventory found any difference after G.
pub(crate) fn unchanged_since(s: &AppState, path: &str, folder: bool, asserted_at: &str, file_baseline: Option<i64>) -> bool {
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
            || (folder && s.audit.change_log_exclusions().iter().any(|excluded|
                filesystem::under(excluded, path) && !unread.iter().any(|skipped| filesystem::under(excluded, skipped))))
            || s.audit.changed_since(path, asserted_at, &unread)?
        {
            return Ok(false);
        }
        let Some(gap) = s.audit.gap_since(path, asserted_at)? else {
            return Ok(true);
        };
        if s.audit.content_changed_after(path, &gap)? {
            return Ok(false);
        }
        if !folder {
            return Ok(file_change_time(std::path::Path::new(path)).is_some_and(|current|
                file_baseline.map_or_else(|| change_time::cutoff(asserted_at).is_some_and(|time| current <= time),
                    |saved| current == saved)));
        }
        if let Some(baseline) = s.index.assertion_baseline(path, asserted_at)? {
            if baseline < gap && s.recheck.gap_checked(path, asserted_at, &gap) == Some(true)
                && !s.index.changed_below(path, &baseline)?
                && s.index.observed_after(path, &gap)?
            {
                return Ok(true);
            }
        }
        Ok(s.audit.checksum_complete_after(path, &gap, asserted_at)?
            && !s.audit.differs_after(path, &gap)?
            && !s.index.changed_below(path, &gap)?)
    })()
    .unwrap_or(false)
}

/// The background walk that brings a folder assertion's metadata baseline up to date
/// after it is saved, and re-observes asserted folders after a gap. Exit cancels it.
#[derive(Default)]
pub struct Recheck {
    cancel: AtomicBool,
    running: AtomicBool,
    again: AtomicBool,
    // One result per asserted folder. A newer assertion or a newer gap requires another walk.
    change_times: Mutex<HashMap<String, (String, String, bool)>>,
}

impl Recheck {
    fn gap_checked(&self, path: &str, asserted: &str, gap: &str) -> Option<bool> {
        let checks = self.change_times.lock().ok()?;
        let (at, observed_gap, result) = checks.get(&path.to_lowercase())?;
        (at == asserted && observed_gap == gap).then_some(*result)
    }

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

/// Re-observe the metadata of asserted folders in the background, one already-observed
/// folder at a time with the existing single-directory observation, never through the
/// inventory queue and never inside skipped generated folders. Two cases:
/// - an assertion saved since its last baseline: walk its subtree and, if the walk
///   completed with no gap since the assertion, record the baseline (T_b);
/// - a gap after a recorded baseline that left the folder unproven: walk it again.
/// Started at launch and after every saved classification. It does nothing without
/// assertions, yields to a running inventory, and stops when Exit is requested. A
/// request while a walk runs makes that walk go round once more.
pub fn start_recheck(state: &crate::Shared) {
    if crate::healthy_owner(state).is_err() || asserted_scopes(state).is_empty() {
        return;
    }
    state.recheck.again.store(true, Ordering::SeqCst);
    if state.recheck.running.swap(true, Ordering::SeqCst) {
        return;
    }
    state.recheck.cancel.store(false, Ordering::SeqCst);
    let s = state.clone();
    let spawned = std::thread::Builder::new()
        .name("migration-assertion-recheck".into())
        .spawn(move || loop {
            while s.recheck.again.swap(false, Ordering::SeqCst) && !s.recheck.cancel.load(Ordering::SeqCst) {
                let scopes = asserted_scopes(&s);
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| recheck(&s, scopes)));
            }
            s.recheck.running.store(false, Ordering::SeqCst);
            // A request that arrived after the last round and found the walk still running.
            if !s.recheck.again.load(Ordering::SeqCst) || s.recheck.running.swap(true, Ordering::SeqCst) {
                break;
            }
        });
    if spawned.is_err() {
        state.recheck.running.store(false, Ordering::SeqCst);
    }
}

/// Start the walk again whenever an inventory run ends: a walk refused while it ran left
/// assertions without a baseline. Holds only a weak handle, so it never keeps the app alive.
pub fn recheck_after_inventories(state: &crate::Shared) {
    let weak = std::sync::Arc::downgrade(state);
    state.index.on_run_finished(std::sync::Arc::new(move || {
        if let Some(state) = weak.upgrade() {
            start_recheck(&state);
        }
    }));
}

enum Walk {
    Completed,
    Unreadable,
    Stopped,
}

/// Re-read every already-observed folder at or below `scope`.
fn walk(s: &AppState, scope: &str) -> Walk {
    let cancel = &s.recheck.cancel;
    let mut last = String::new();
    loop {
        let Ok(batch) = s.index.observed_folders(scope, &last, 256) else {
            return Walk::Unreadable;
        };
        if batch.is_empty() {
            return Walk::Completed;
        }
        for folder in batch {
            if cancel.load(Ordering::SeqCst) {
                return Walk::Stopped;
            }
            // Exit waits for open observations and refuses new ones once requested.
            let Ok(_observation) = s.background.observe() else {
                return Walk::Stopped;
            };
            match s.index.refresh_outside_scan(&folder, &s.volumes, cancel) {
                Ok(()) => {}
                Err(problem) if problem == "Paused" || problem == crate::index::SCAN_OWNS_ENUMERATION => {
                    return Walk::Stopped
                }
                // A folder that cannot be re-read leaves this assertion unproven.
                Err(_) => return Walk::Unreadable,
            }
            last = folder;
        }
    }
}

// Uses the inventory's observed-folder pages and the same reparse-point guards as the scan.
fn check_change_times(s: &AppState, scope: &str, asserted: &str) -> Option<bool> {
    let cutoff = change_time::cutoff(asserted)?;
    let mut last = String::new();
    loop {
        let folders = s.index.observed_folders(scope, &last, 256).ok()?;
        if folders.is_empty() { return Some(!last.is_empty()); }
        for folder in folders {
            if s.recheck.cancel.load(Ordering::SeqCst) || s.index.running.load(Ordering::SeqCst) { return None; }
            let _observation = s.background.observe().ok()?;
            let (path, _guards) = filesystem::guard_path(&folder, &s.volumes, false).ok()?;
            if !change_time::directory_unchanged(&path, cutoff, &s.recheck.cancel) {
                return (!s.recheck.cancel.load(Ordering::SeqCst)).then_some(false);
            }
            last = folder;
        }
    }
}

/// One round of the background walk on the calling thread, as saving a mark starts it.
#[cfg(test)]
pub(crate) fn recheck_now(s: &AppState) {
    recheck(s, asserted_scopes(s));
}

fn recheck(s: &AppState, scopes: Vec<(String, String)>) {
    let mut walked: Vec<String> = Vec::new();
    for (scope, asserted_at) in scopes {
        let task = (|| -> Result<Option<bool>, String> {
            let (path, _guards) = filesystem::guard_path(&scope, &s.volumes, false)?;
            if filesystem::inspect(&path).kind != "folder" {
                return Ok(None);
            }
            let baseline = s.index.assertion_baseline(&scope, &asserted_at)?;
            Ok(match (s.audit.gap_since(&scope, &asserted_at)?, baseline) {
                (None, None) => Some(true),
                (Some(gap), Some(baseline)) => (baseline < gap
                    && !s.index.changed_below(&scope, &baseline)?
                    && s.recheck.gap_checked(&scope, &asserted_at, &gap).is_none())
                    .then_some(false),
                _ => None,
            })
        })();
        let Ok(Some(establish)) = task else {
            continue;
        };
        let gap_before = s.audit.gap_since(&scope, &asserted_at).ok().flatten();
        let covered = walked.iter().any(|done| filesystem::under(&scope, done));
        if !covered {
            match walk(s, &scope) {
                Walk::Completed => walked.push(scope.clone()),
                Walk::Unreadable => continue,
                Walk::Stopped => return,
            }
        }
        if let Some(gap) = gap_before.filter(|_| !establish) {
            if let Some(result) = check_change_times(s, &scope, &asserted_at) {
                if let Ok(mut cache) = s.recheck.change_times.lock() {
                    cache.insert(scope.to_lowercase(), (asserted_at.clone(), gap, result));
                }
            }
        }
        // The baseline holds only if nothing went unobserved between D and its end.
        let unbroken = (|| -> Result<bool, String> {
            Ok(s.watcher_fault.lock().map_err(error)?.is_none()
                && s.monitoring.covers(&scope)
                && s.audit.gap_since(&scope, &asserted_at)?.is_none())
        })();
        if establish && unbroken == Ok(true) {
            let _ = s.index.record_assertion_baseline(&scope, &asserted_at, &crate::store::now());
        }
    }
}
/// Results are shared only during one read/planning operation, so later watcher
/// events or source observations are always checked by the next operation. The
/// second field holds that operation's copy completion of Migrate now marks.
#[derive(Default)]
pub struct ConfirmationCache(
    RefCell<HashMap<String, bool>>,
    RefCell<Option<Option<HashMap<String, &'static str>>>>,
);

impl ConfirmationCache {
    /// Whether the Migrate now mark with decision `key` has a complete pass for the
    /// current copy destination under its current pass signature. Looked up once per
    /// operation; None when the destination is unavailable or the state is unknown.
    pub fn copy_state(&self, s: &AppState, doc: &Value, key: &str) -> Option<&'static str> {
        let mut checked = self.1.borrow_mut();
        let checked = checked.get_or_insert_with(|| {
            let destination = crate::copy_destination(s);
            destination.available.then(|| s.copy_queue.migrate_now_states(doc, &s.volumes, &destination).ok()).flatten()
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
                    && unchanged_since(s, &source, observed.kind == "folder", asserted_at, decision["snapshot"]["ntfsChangeTime"].as_str().and_then(|t| t.parse().ok()))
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
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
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
        recheck_now(s); // the baseline walk saving a mark starts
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
            recheck_now(&s);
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
            recheck_now(&s);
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
            let untouched = rows_beneath(&s, &modules);
            assert_eq!(untouched.len(), 2, "node_modules and pkg rows from the earlier scan");
            assert_work(&s, &work, name); // includes the baseline walk
            assert_eq!(rows_beneath(&s, &modules), untouched, "{name}: the baseline walk read nothing inside");
            gap(&s);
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
