use crate::{
    filesystem::{self, Entry, Volume},
    store::{error, hash, now},
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

pub(crate) const MISSING: &str = "Missing or changed type since the previous observation; retained for review";
/// Queue lanes, read in this order: folders a change event made due, folders an
/// inventory was asked for most recently, then earlier unfinished inventory work.
const LANE_CHANGE: i64 = 0;
const LANE_REQUESTED: i64 = 1;
const LANE_EARLIER: i64 = 2;
/// A folder with a change event waits this long, so a burst of events is read once.
const CHANGE_SETTLE_SECONDS: i64 = 2;
/// A folder that keeps changing is re-read at most this often.
const CHANGE_REPEAT_SECONDS: i64 = 5;
const CHANGE_BATCH: usize = 50;
const LINK: &str = "Reparse point/link intentionally not followed; target coverage unknown";
pub(crate) const SCAN_OWNS_ENUMERATION: &str = "The running inventory owns directory enumeration.";
/// A `directories` row the latest inventory recorded as a skipped generated folder, or
/// beneath one: the same queue record `skipped_ancestor` reads, not a name guess.
const IN_SKIPPED_GENERATED: &str = "EXISTS(SELECT 1 FROM queue q WHERE q.state='skipped' AND (directories.path=q.path OR (directories.path>=q.path||'\\' AND directories.path<q.path||'\\'||char(1114111))))";
#[derive(Clone, Default)]
struct PriorityPlan {
    revision: u64,
    rules_revision: u64,
    equal_priority: bool,
    rules: Vec<(String, i64)>,
}

/// The finished inventory pass that covers a folder: the scan root nearest to it.
pub(crate) struct ScopeBasis {
    pub root: String,
    pub started: String,
    pub finished: String,
    /// When the check after the newest unobserved interval was queued for this root.
    pub verify_gap: Option<String>,
}

fn subtree(path: &str) -> (String, String) {
    let low = format!("{}\\", path.trim_end_matches('\\'));
    let high = format!("{low}\u{10ffff}");
    (low, high)
}

fn later(seconds: i64) -> String {
    (chrono::Utc::now() + chrono::Duration::seconds(seconds))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[derive(Clone)]
pub struct Index {
    pub path: PathBuf,
    pub running: Arc<AtomicBool>,
    pub cancel: Arc<AtomicBool>,
    refresh_locks: Arc<[Mutex<()>; 64]>,
    worker_handle: Arc<Mutex<Option<std::thread::JoinHandle<()>>>>,
    priority_plan: Arc<Mutex<PriorityPlan>>,
    priority_applied: Arc<Mutex<Option<u64>>>,
    /// Called on the inventory thread after a run ends and `running` is false.
    finished: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>,
    /// Set while the app is exiting: change re-reads stop at their next entry.
    refresh_stop: Arc<AtomicBool>,
    refresher: Arc<Mutex<Option<std::thread::JoinHandle<()>>>>,
    /// The folder under review: its after-restart check is read first.
    verify_focus: Arc<Mutex<Option<String>>>,
    /// After-restart checks still being queued (the queueing runs in the background).
    verify_queueing: Arc<std::sync::atomic::AtomicUsize>,
}
impl Index {
    pub fn open(path: PathBuf) -> Result<Self, String> {
        fs::create_dir_all(path.parent().ok_or("Index path has no parent")?).map_err(error)?;
        let s = Self {
            path,
            running: Arc::new(AtomicBool::new(false)),
            cancel: Arc::new(AtomicBool::new(false)),
            refresh_locks: Arc::new(std::array::from_fn(|_| Mutex::new(()))),
            worker_handle: Arc::new(Mutex::new(None)),
            priority_plan: Arc::new(Mutex::new(PriorityPlan::default())),
            priority_applied: Arc::new(Mutex::new(None)),
            finished: Arc::new(Mutex::new(None)),
            refresh_stop: Arc::new(AtomicBool::new(false)),
            refresher: Arc::new(Mutex::new(None)),
            verify_focus: Arc::new(Mutex::new(None)),
            verify_queueing: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };
        let db = s.connect()?;
        db.execute_batch("PRAGMA journal_mode=WAL;
            CREATE TABLE IF NOT EXISTS directories(path TEXT PRIMARY KEY COLLATE NOCASE,signature TEXT,changed_at TEXT,observed_at TEXT,files INTEGER,folders INTEGER,bytes INTEGER,problem TEXT);
            CREATE TABLE IF NOT EXISTS directory_children(parent TEXT COLLATE NOCASE,path TEXT COLLATE NOCASE,generation TEXT,PRIMARY KEY(parent,path));
            CREATE INDEX IF NOT EXISTS child_parent ON directory_children(parent,generation);
            CREATE TABLE IF NOT EXISTS listing_entries(parent TEXT COLLATE NOCASE,generation TEXT,path TEXT COLLATE NOCASE,name TEXT,kind TEXT,size INTEGER,modified TEXT,fingerprint TEXT,problem TEXT,PRIMARY KEY(parent,generation,path));
            CREATE INDEX IF NOT EXISTS listing_order ON listing_entries(parent,generation,kind,name COLLATE NOCASE);
            CREATE TABLE IF NOT EXISTS listing_heads(parent TEXT PRIMARY KEY COLLATE NOCASE,generation TEXT,observed_at TEXT);
            CREATE TABLE IF NOT EXISTS observation_members(parent TEXT,generation TEXT,name TEXT COLLATE BINARY,folded_name TEXT,kind TEXT,fingerprint TEXT,problem TEXT,PRIMARY KEY(parent,generation,name));
            CREATE INDEX IF NOT EXISTS observation_lookup ON observation_members(parent,generation,folded_name);
            CREATE TABLE IF NOT EXISTS observation_heads(parent TEXT PRIMARY KEY,source_path TEXT,generation TEXT,fingerprint TEXT,identity TEXT,observed_at TEXT,problem TEXT);
            CREATE TABLE IF NOT EXISTS observation_versions(parent TEXT PRIMARY KEY,sequence INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS derived_status_summaries(path TEXT PRIMARY KEY,epoch TEXT NOT NULL,counts TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS queue(path TEXT PRIMARY KEY COLLATE NOCASE,state TEXT);
            CREATE TABLE IF NOT EXISTS scan_progress(path TEXT PRIMARY KEY COLLATE NOCASE,files INTEGER NOT NULL,bytes INTEGER NOT NULL);
            DELETE FROM scan_progress;
            UPDATE queue SET state='pending' WHERE state='working';
            CREATE INDEX IF NOT EXISTS queue_order ON queue(state,length(path),path);
            CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY,value TEXT);
            INSERT OR IGNORE INTO meta VALUES('scan','{}');
            INSERT OR IGNORE INTO meta VALUES('observationSequence','0');
            UPDATE meta SET value=json_set(value,'$.status','paused') WHERE key='scan' AND json_extract(value,'$.status')='running';").map_err(error)?;
        let has_priority: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('queue') WHERE name='priority')", [], |row| row.get(0)
        ).map_err(error)?;
        if !has_priority {
            db.execute("ALTER TABLE queue ADD COLUMN priority INTEGER NOT NULL DEFAULT 0", []).map_err(error)?;
        }
        // One row per asserted folder: when a complete metadata re-observation of its
        // subtree finished after the assertion made at decided_at, with no gap between.
        db.execute("CREATE TABLE IF NOT EXISTS assertion_baselines(path TEXT PRIMARY KEY COLLATE NOCASE,decided_at TEXT NOT NULL,completed_at TEXT NOT NULL)", []).map_err(error)?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS queue_priority_rules(path TEXT PRIMARY KEY COLLATE NOCASE,defer INTEGER NOT NULL);
            CREATE INDEX IF NOT EXISTS queue_priority_order ON queue(state,priority,length(path),path);").map_err(error)?;
        let has_lane: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('queue') WHERE name='lane')", [], |row| row.get(0)
        ).map_err(error)?;
        if !has_lane {
            db.execute("ALTER TABLE queue ADD COLUMN lane INTEGER NOT NULL DEFAULT 1", []).map_err(error)?;
        }
        // The queue is shared by every inventory and by change re-reads; it is
        // never emptied wholesale. Per-root completion replaces the single record.
        db.execute_batch("CREATE INDEX IF NOT EXISTS queue_lane_order ON queue(state,lane,length(path),path);
            CREATE INDEX IF NOT EXISTS queue_lane_priority_order ON queue(state,lane,priority,length(path),path);
            CREATE INDEX IF NOT EXISTS queue_state_path ON queue(state,path);
            CREATE TABLE IF NOT EXISTS refresh_due(path TEXT PRIMARY KEY COLLATE NOCASE,since TEXT NOT NULL,not_before TEXT NOT NULL,reason TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS scan_roots(path TEXT PRIMARY KEY COLLATE NOCASE,started_at TEXT NOT NULL,finished_at TEXT,include_generated INTEGER NOT NULL DEFAULT 0);
            CREATE TABLE IF NOT EXISTS change_versions(parent TEXT PRIMARY KEY,sequence INTEGER NOT NULL);
            INSERT OR IGNORE INTO meta VALUES('changeSequence','0');").map_err(error)?;
        // Folders checked again after an interval nobody observed (the app was closed),
        // and when that check was queued for each scan root. Separate tables, so builds
        // that write `refresh_due` and `scan_roots` by position still work after a rollback.
        db.execute_batch("CREATE TABLE IF NOT EXISTS verify_due(path TEXT PRIMARY KEY COLLATE NOCASE,since TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS scan_root_checks(path TEXT PRIMARY KEY COLLATE NOCASE,verify_gap TEXT NOT NULL);
            CREATE INDEX IF NOT EXISTS refresh_due_order ON refresh_due(not_before);
            CREATE INDEX IF NOT EXISTS queue_lane_path ON queue(state,lane,path);
            CREATE INDEX IF NOT EXISTS directories_problem ON directories(problem) WHERE problem IS NOT NULL;
            DROP INDEX IF EXISTS queue_state;").map_err(error)?;
        let seeded: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM scan_roots)", [], |row| row.get(0)).map_err(error)?;
        if !seeded {
            // Data from a build that kept one record for the last inventory.
            let raw: String = db.query_row("SELECT value FROM meta WHERE key='scan'", [], |row| row.get(0)).map_err(error)?;
            let scan: Value = serde_json::from_str(&raw).unwrap_or_default();
            let finished = (scan["status"] == "complete").then(|| scan["finishedAt"].as_str()).flatten();
            for root in scan["roots"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                db.execute("INSERT OR IGNORE INTO scan_roots(path,started_at,finished_at,include_generated) VALUES(?1,?2,?3,?4)", params![
                    root, scan["startedAt"].as_str().unwrap_or(""), finished, scan["includeGenerated"] == true,
                ]).map_err(error)?;
            }
        }
        Ok(s)
    }
    pub(crate) fn update_priority(&self, doc: &Value, volumes: &[Volume]) {
        let Some(revision) = doc["revision"].as_u64() else { return };
        let mut rules = Vec::new();
        for mark in doc["decisions"].as_object().into_iter().flat_map(|marks| marks.values()) {
            if mark["noteOnly"] == true { continue; }
            let (Some(id), Some(relative), Some(status)) =
                (mark["volumeId"].as_str(), mark["relativePath"].as_str(), mark["status"].as_str())
            else { continue };
            let Some(volume) = volumes.iter().find(|volume| volume.id == id && volume.available) else { continue };
            let path = if relative.is_empty() { volume.root.clone() } else {
                format!("{}\\{relative}", volume.root.trim_end_matches('\\'))
            };
            if filesystem::locate(&path, volumes).is_ok() {
                rules.push((path, i64::from(status != "attention")));
            }
        }
        // Apply parent rules first. A nearer explicit decision can override them.
        rules.sort_unstable_by_key(|(path, _)| path.len());
        if let Ok(mut plan) = self.priority_plan.lock() {
            if revision >= plan.revision {
                if plan.rules != rules {
                    plan.rules = rules;
                    plan.rules_revision = revision;
                }
                plan.revision = revision;
                plan.equal_priority = doc["inventoryDeferMarked"] == false;
            }
        }
    }
    fn apply_priority(&self, db: &mut Connection) -> Result<bool, String> {
        let mut applied = self.priority_applied.lock().map_err(error)?;
        let plan = {
            let plan = self.priority_plan.lock().map_err(error)?;
            if *applied == Some(plan.rules_revision) { return Ok(plan.equal_priority); }
            plan.clone()
        };
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(error)?;
        tx.execute_batch("DELETE FROM queue_priority_rules;
            UPDATE queue SET priority=0 WHERE state IN ('pending','working') AND priority<>0;").map_err(error)?;
        for (path, defer) in plan.rules {
            tx.execute("INSERT OR REPLACE INTO queue_priority_rules VALUES(?1,?2)", params![path,defer]).map_err(error)?;
            let prefix = path.trim_end_matches('\\');
            tx.execute("UPDATE queue SET priority=?1 WHERE state IN ('pending','working')
                AND priority<>?1 AND (path=?2 OR (path>=?3 AND path<?4))",
                params![defer,path,format!("{prefix}\\"),format!("{prefix}]")]).map_err(error)?;
        }
        tx.commit().map_err(error)?;
        *applied = Some(plan.rules_revision);
        Ok(plan.equal_priority)
    }
    pub fn connect(&self) -> Result<Connection, String> {
        let c = Connection::open(&self.path).map_err(error)?;
        c.busy_timeout(std::time::Duration::from_secs(15))
            .map_err(error)?;
        // WAL mode: a crash loses nothing committed; a power cut can lose only the last
        // commits, which the durable queue reads again. FULL cost about 20x per commit.
        // The exit checkpoint still syncs fully (`checkpoint_with_timeout`).
        // After a checkpoint resets the write-ahead log, its file is cut back to 64 MB
        // instead of keeping the largest size it ever reached.
        c.execute_batch("PRAGMA synchronous=NORMAL; PRAGMA journal_size_limit=67108864;").map_err(error)?;
        Ok(c)
    }
    /// A connection kept for a long run of folder reads, with a larger page cache.
    fn connect_worker(&self) -> Result<Connection, String> {
        let c = self.connect()?;
        c.execute_batch("PRAGMA cache_size=-32768;").map_err(error)?;
        Ok(c)
    }
    pub fn join_stopped(&self) -> Result<(), String> {
        let mut worker = self.worker_handle.lock().map_err(error)?;
        if self.running.load(Ordering::SeqCst) {
            return Err("Inventory is still stopping".into());
        }
        if let Some(handle) = worker.take() {
            handle
                .join()
                .map_err(|_| "Inventory coordinator panicked during shutdown".to_owned())?;
        }
        Ok(())
    }
    #[cfg(test)]
    pub fn checkpoint(&self) -> Result<(), String> {
        self.checkpoint_with_timeout(std::time::Duration::from_secs(15))
    }
    pub fn checkpoint_with_timeout(&self, timeout: std::time::Duration) -> Result<(), String> {
        if self.running.load(Ordering::SeqCst) {
            return Err("Inventory must stop before checkpointing".into());
        }
        let db = self.connect()?;
        db.busy_timeout(timeout).map_err(error)?;
        db.execute_batch("PRAGMA synchronous=FULL;")
            .map_err(error)?;
        // TRUNCATE: everything FULL does, then the log file is emptied, so a log that
        // grew large (two copies once blocked each other's checkpoints) shrinks at exit.
        let (busy, log, saved): (i64, i64, i64) = db
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .map_err(error)?;
        if busy != 0 || log != saved {
            return Err(
                "Inventory checkpoint is waiting for another database reader; the app remains open"
                    .into(),
            );
        }
        Ok(())
    }
    pub fn has_observations(&self) -> Result<bool, String> {
        self.connect()?
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM directories WHERE observed_at IS NOT NULL)",
                [],
                |r| r.get(0),
            )
            .map_err(error)
    }
    pub fn scan_status(&self) -> Result<Value, String> {
        let mut db = self.connect()?;
        if !self.running.load(Ordering::SeqCst) {
            self.apply_priority(&mut db)?;
        }
        let db = db.transaction().map_err(error)?;
        let raw: String = db
            .query_row("SELECT value FROM meta WHERE key='scan'", [], |r| r.get(0))
            .map_err(error)?;
        let mut v: Value = serde_json::from_str(&raw).map_err(error)?;
        v["pending"] = json!(db
            .query_row(
                "SELECT count(*) FROM queue WHERE state='pending'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .map_err(error)?);
        v["active"] = json!(db
            .query_row(
                "SELECT count(*) FROM queue WHERE state='working'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .map_err(error)?);
        let (marked_pending, marked_active): (i64, i64) = db.query_row(
            "SELECT (SELECT count(*) FROM queue WHERE state='pending' AND priority=1),
                    (SELECT count(*) FROM queue WHERE state='working' AND priority=1)",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        ).map_err(error)?;
        v["markedPending"] = json!(marked_pending);
        v["markedActive"] = json!(marked_active);
        v["currentPath"] = json!(db
            .query_row(
                "SELECT path FROM queue WHERE state='working' ORDER BY path LIMIT 1",
                [],
                |r| r.get::<_, String>(0)
            )
            .optional()
            .map_err(error)?);
        let (files, bytes): (i64, i64) = db
            .query_row(
                "SELECT coalesce(sum(files),0),coalesce(sum(bytes),0) FROM scan_progress",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(error)?;
        v["currentFiles"] = json!(files);
        v["currentBytes"] = json!(bytes);
        v["workers"] = json!(v["workers"].as_u64().unwrap_or(0));
        // The unseen filesystem has no trustworthy denominator during discovery.
        v["totalKnown"] = json!(v["status"] == "complete");
        v["gaps"] = json!(db
            .query_row(
                "SELECT count(*) FROM directories WHERE problem IS NOT NULL",
                [],
                |r| r.get::<_, i64>(0)
            )
            .map_err(error)?);
        v["skippedGenerated"] = json!(db.query_row(
            "SELECT count(*) FROM queue WHERE state='skipped'",
            [], |row| row.get::<_, i64>(0),
        ).map_err(error)?);
        Ok(v)
    }
    pub fn gaps(&self) -> Result<Value, String> {
        let db = self.connect()?;
        let mut q = db.prepare(
            "SELECT path,problem,observed_at FROM (
                 SELECT path,problem,observed_at FROM directories WHERE problem IS NOT NULL
                 ORDER BY observed_at DESC
                 LIMIT 200-min(20,(SELECT count(*) FROM queue WHERE state='skipped'))
             )
             UNION ALL
             SELECT path,problem,observed_at FROM (
                 SELECT path,'Generated folder skipped by the metadata scan. Index it explicitly to include its contents.' AS problem,
                        json_extract((SELECT value FROM meta WHERE key='scan'),'$.finishedAt') AS observed_at
                 FROM queue WHERE state='skipped' ORDER BY path LIMIT 20
             )",
        ).map_err(error)?;
        let rows=q.query_map([],|r|Ok(json!({"path":r.get::<_,String>(0)?,"problem":r.get::<_,String>(1)?,"observedAt":r.get::<_,Option<String>>(2)?}))).map_err(error)?;
        Ok(Value::Array(
            rows.collect::<Result<Vec<_>, _>>().map_err(error)?,
        ))
    }
    pub(crate) fn skipped_ancestor(&self, path: &str) -> Result<bool, String> {
        let db = self.connect()?;
        let mut lookup = db.prepare("SELECT 1 FROM queue WHERE path=?1 AND state='skipped'")
            .map_err(error)?;
        for ancestor in Path::new(path).ancestors().filter_map(Path::to_str) {
            if lookup.exists([ancestor]).map_err(error)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
    /// When the metadata baseline for the assertion on `path` made at `decided_at`
    /// was completed, if it was.
    pub(crate) fn assertion_baseline(&self, path: &str, decided_at: &str) -> Result<Option<String>, String> {
        self.connect()?.query_row("SELECT completed_at FROM assertion_baselines WHERE path=?1 AND decided_at=?2",
            params![path, decided_at], |r| r.get(0)).optional().map_err(error)
    }
    /// Record that baseline, replacing the one of any earlier assertion on `path`.
    pub(crate) fn record_assertion_baseline(&self, path: &str, decided_at: &str, completed_at: &str) -> Result<(), String> {
        self.connect()?.execute("INSERT INTO assertion_baselines VALUES(?1,?2,?3) ON CONFLICT(path) DO UPDATE SET decided_at=?2,completed_at=?3",
            params![path, decided_at, completed_at]).map(|_| ()).map_err(error)
    }
    /// Folders strictly below `path` that the latest inventory recorded as skipped
    /// generated folders (the record `skipped_ancestor` reads).
    pub(crate) fn skipped_generated_below(&self, path: &str) -> Result<Vec<String>, String> {
        let low = format!("{}\\", path.trim_end_matches('\\'));
        let high = format!("{low}\u{10ffff}");
        let db = self.connect()?;
        let mut q = db.prepare("SELECT path FROM queue WHERE state='skipped' AND path>=?1 AND path<?2").map_err(error)?;
        let rows = q.query_map(params![low, high], |r| r.get(0)).map_err(error)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(error)
    }
    pub fn directory_info(&self, path: &str) -> Result<Option<Value>, String> {
        self.connect()?.query_row("SELECT observed_at,files,folders,bytes,problem,signature,(SELECT observed_at FROM listing_heads WHERE parent=?1) FROM directories WHERE path=?1",[path],|r|Ok(json!({"observedAt":r.get::<_,Option<String>>(0)?,"files":optional_count(r,1)?,"folders":optional_count(r,2)?,"bytes":optional_count(r,3)?,"problem":r.get::<_,Option<String>>(4)?,"signature":r.get::<_,Option<String>>(5)?,"listingObservedAt":r.get::<_,Option<String>>(6)?}))).optional().map_err(error)
    }
    pub fn record_gap(&self, path: &str, problem: &str) -> Result<(), String> {
        let mut db = self.connect()?;
        let tx = db.transaction().map_err(error)?;
        let before: Option<Option<String>> = tx.query_row("SELECT problem FROM directories WHERE path=?1 AND observed_at IS NOT NULL",
            [path], |r| r.get(0)).optional().map_err(error)?;
        tx.execute("INSERT INTO directories(path,problem,observed_at,changed_at) VALUES(?1,?2,?3,?3) ON CONFLICT(path) DO UPDATE SET problem=?2,observed_at=?3,changed_at=CASE WHEN coalesce(problem,'')<>?2 THEN ?3 ELSE changed_at END",params![path,problem,now()]).map_err(error)?;
        if before.is_some_and(|before| before.as_deref() != Some(problem)) {
            touch_changes(&tx, path)?;
        }
        tx.execute(
            "UPDATE observation_heads SET problem=?2 WHERE parent=?1",
            params![path.to_lowercase(), problem],
        )
        .map_err(error)?;
        touch_observations(&tx, path)?;
        tx.commit().map_err(error)?;
        Ok(())
    }
    // Only immediate children are enumerated. A staged generation becomes visible atomically.
    // Browser payloads and lightweight metadata membership are separate. Membership
    // supports derived status counts, never frozen backup or copying authority.
    pub fn refresh(
        &self,
        path: &str,
        volumes: &[Volume],
        cancel: Option<&AtomicBool>,
        cache_files: bool,
    ) -> Result<(), String> {
        self.refresh_with_limit(path, volumes, cancel, cache_files, None)
    }

    pub(crate) fn refresh_interview_branch(
        &self,
        path: &str,
        volumes: &[Volume],
        entry_limit: usize,
    ) -> Result<(), String> {
        let _coordinator = self.worker_handle.lock().map_err(error)?;
        if self.running.load(Ordering::SeqCst) {
            return Err("The running inventory owns branch enumeration.".into());
        }
        self.refresh_with_limit(path, volumes, None, true, Some(entry_limit))
    }

    /// Run `hook` each time an inventory run ends, whether it completed, paused or failed.
    pub(crate) fn on_run_finished(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        if let Ok(mut finished) = self.finished.lock() {
            *finished = Some(hook);
        }
    }

    /// Re-observe one directory outside the inventory queue, as a background check.
    /// Refused while an inventory runs; holding the coordinator lock keeps one from
    /// starting meanwhile, so this never adds to, claims or reorders the queue.
    pub(crate) fn refresh_outside_scan(
        &self,
        path: &str,
        volumes: &[Volume],
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        let _coordinator = self.worker_handle.lock().map_err(error)?;
        if self.running.load(Ordering::SeqCst) {
            return Err(SCAN_OWNS_ENUMERATION.into());
        }
        self.refresh_with_limit(path, volumes, Some(cancel), false, None)
    }

    /// Up to `limit` folders at or below `path`, after `after` in path order, that
    /// have a complete earlier observation. Folders never enumerated, absent folders,
    /// links and unreadable folders are left out, and so is everything at or beneath a
    /// recorded skipped generated folder, even rows an earlier scan left there.
    pub(crate) fn observed_folders(&self, path: &str, after: &str, limit: usize) -> Result<Vec<String>, String> {
        let low = format!("{}\\", path.trim_end_matches('\\'));
        let high = format!("{low}\u{10ffff}");
        let db = self.connect()?;
        let mut q = db.prepare(&format!("SELECT path FROM directories WHERE (path=?1 OR (path>=?2 AND path<?3)) AND path>?4 AND observed_at IS NOT NULL AND problem IS NULL AND NOT {IN_SKIPPED_GENERATED} ORDER BY path LIMIT ?5")).map_err(error)?;
        let rows = q.query_map(params![path, low, high, after, limit as i64], |r| r.get(0)).map_err(error)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(error)
    }

    fn refresh_with_limit(
        &self,
        path: &str,
        volumes: &[Volume],
        cancel: Option<&AtomicBool>,
        cache_files: bool,
        entry_limit: Option<usize>,
    ) -> Result<(), String> {
        self.refresh_with(&mut self.connect()?, path, volumes, cancel, cache_files, entry_limit)
    }
    /// `refresh_with_limit` on a connection the caller keeps. The first statement on a
    /// freshly opened connection after another commit costs milliseconds; inventory
    /// workers read thousands of folders on one connection each.
    fn refresh_with(
        &self,
        db: &mut Connection,
        path: &str,
        volumes: &[Volume],
        cancel: Option<&AtomicBool>,
        cache_files: bool,
        entry_limit: Option<usize>,
    ) -> Result<(), String> {
        // Fixed lock stripes serialize generations of the same directory without retaining a
        // growing map of every visited path. Different directories usually proceed concurrently.
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        path.to_lowercase().hash(&mut hasher);
        let _guard = self.refresh_locks[hasher.finish() as usize % 64]
            .lock()
            .map_err(|_| "Folder refresh lock failed")?;
        let result = self.refresh_observing_on(db, path, volumes, cancel, cache_files, entry_limit, || {});
        if let Err(e) = &result {
            if e != "Paused" {
                self.record_gap(path, e)?;
            }
            // Unpublished generations are never visible, even when cleanup
            // itself is interrupted; a later complete refresh can reclaim them.
            self.clean_observation_generations(db, path)?;
        }
        result
    }
    #[cfg(test)]
    fn refresh_observing(
        &self,
        path: &str,
        volumes: &[Volume],
        cancel: Option<&AtomicBool>,
        cache_files: bool,
        entry_limit: Option<usize>,
        before_publication: impl FnOnce(),
    ) -> Result<(), String> {
        self.refresh_observing_on(&mut self.connect()?, path, volumes, cancel, cache_files, entry_limit, before_publication)
    }
    #[allow(clippy::too_many_arguments)]
    fn refresh_observing_on(
        &self,
        db: &mut Connection,
        path: &str,
        volumes: &[Volume],
        cancel: Option<&AtomicBool>,
        cache_files: bool,
        entry_limit: Option<usize>,
        before_publication: impl FnOnce(),
    ) -> Result<(), String> {
        let (p, _path_guards) = filesystem::guard_path(path, volumes, false)?;
        let before = filesystem::inspect(&p);
        let identity = crate::audit::handle_identity(
            _path_guards
                .last()
                .ok_or("Missing observed directory handle")?,
        )?;
        let listing = fs::read_dir(&p).map_err(error)?;
        let generation = format!(
            "{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        );
        let mut files = 0u64;
        let mut folders = 0u64;
        let mut bytes = 0u64;
        let mut hashes = [0u8; 32];
        let mut samples = Vec::new();
        let mut errors = 0u64;
        let scanning = self.running.load(Ordering::Relaxed) && cancel.is_some();
        let mut chunk = Vec::with_capacity(500);
        for (offset, item) in listing.enumerate() {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err("Paused".into());
            }
            if entry_limit.is_some_and(|limit| offset >= limit) {
                return Err("Folder exceeded the automatic interview refresh limit.".into());
            }
            let item = match item {
                Ok(i) => i,
                Err(e) => {
                    errors += 1;
                    if samples.len() < 20 {
                        samples.push(error(e));
                    }
                    continue;
                }
            };
            let e = filesystem::inspect(&item.path());
            // Order-independent full-digest metadata fingerprint; never backup content verification.
            let digest = Sha256::digest(format!("{}|{}", e.name, e.fingerprint).as_bytes());
            for (i, b) in digest.iter().enumerate() {
                hashes[i] ^= b;
            }
            match e.kind.as_str() {
                "folder" => folders += 1,
                "file" => {
                    files += 1;
                    bytes = bytes
                        .checked_add(e.size)
                        .ok_or("Directory byte count exceeds the supported integer range")?;
                }
                _ => {}
            }
            chunk.push(e);
            if chunk.len() == 500 {
                Self::flush_chunk_on(
                    db,
                    path,
                    &generation,
                    &chunk,
                    cache_files,
                    scanning,
                    files,
                    bytes,
                )?;
                chunk.clear();
            }
        }
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err("Paused".into());
        }
        before_publication();
        let (current, guards) = filesystem::guard_path(path, volumes, false)?;
        if filesystem::inspect(&current).fingerprint != before.fingerprint
            || crate::audit::handle_identity(
                guards.last().ok_or("Missing current directory handle")?,
            )? != identity
        {
            return Err("Directory changed during enumeration; the previous observation was retained and a fresh enumeration is required".into());
        }
        let signature = hash(format!("{:?}|{files}|{folders}|{bytes}|{errors}", hashes).as_bytes());
        let mut problem = if errors == 0 {
            None
        } else {
            Some(format!(
                "{errors} directory enumeration errors. First {}: {}",
                samples.len(),
                samples.join("; ")
            ))
        };
        let tx = db.transaction().map_err(error)?;
        // Publish the final batch and its summary in one commit, avoiding a redundant
        // journal sync for the overwhelmingly common small-directory case.
        Self::flush_chunk_in(
            &tx,
            path,
            &generation,
            &chunk,
            cache_files,
            scanning,
            files,
            bytes,
        )?;
        let ambiguous: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM observation_members WHERE parent=?1 AND generation=?2 GROUP BY folded_name HAVING count(*)>1)",
            params![path.to_lowercase(),generation], |r|r.get(0),
        ).map_err(error)?;
        if ambiguous {
            problem = Some("Names collide under the review identity rules; membership remains unknown until this scope is resolved".into());
        }
        let observed = now();
        let (files_sql, folders_sql, bytes_sql) = (
            sqlite_count(files)?,
            sqlite_count(folders)?,
            sqlite_count(bytes)?,
        );
        // A re-observation that differs from a published one. A first observation has
        // nothing to differ from; its parent's changed listing already counted it.
        let previous: Option<(Option<String>, Option<String>)> = tx.query_row(
            "SELECT signature,problem FROM directories WHERE path=?1 AND signature IS NOT NULL",
            [path], |r| Ok((r.get(0)?, r.get(1)?))).optional().map_err(error)?;
        let mut differs = previous.is_some_and(|(old_signature, old_problem)|
            old_signature.as_deref() != Some(signature.as_str()) || old_problem != problem);
        tx.execute("INSERT INTO directories(path,signature,changed_at,observed_at,files,folders,bytes,problem) VALUES(?1,?2,?3,?3,?4,?5,?6,?7) ON CONFLICT(path) DO UPDATE SET changed_at=CASE WHEN signature IS NOT NULL AND signature=?2 AND coalesce(problem,'')=coalesce(?7,'') THEN changed_at ELSE ?3 END,signature=?2,observed_at=?3,files=?4,folders=?5,bytes=?6,problem=?7",params![path,signature,observed,files_sql,folders_sql,bytes_sql,problem]).map_err(error)?;
        // Absence is established only by complete parent enumeration, never by a failed/paused scan.
        if errors == 0 {
            let mut missing = tx
                .prepare("SELECT path FROM directory_children WHERE parent=?1 AND generation<>?2")
                .map_err(error)?;
            let rows = missing
                .query_map(params![path, generation], |row| row.get::<_, String>(0))
                .map_err(error)?;
            for row in rows {
                let absent = row.map_err(error)?;
                let (low, high) = subtree(&absent);
                differs |= tx.execute("UPDATE directories SET problem=?1,observed_at=?2,changed_at=?2 WHERE (path=?3 OR (path>=?4 AND path<?5)) AND coalesce(problem,'')<>?1",params![MISSING,observed,absent,low,high]).map_err(error)? > 0;
            }
        }
        if differs {
            touch_changes(&tx, path)?;
        }
        if cache_files && errors == 0 && !ambiguous {
            tx.execute("INSERT INTO listing_heads VALUES(?1,?2,?3) ON CONFLICT(parent) DO UPDATE SET generation=?2,observed_at=?3",params![path,generation,observed]).map_err(error)?;
        }
        tx.execute("INSERT INTO observation_heads VALUES(?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(parent) DO UPDATE SET source_path=?2,generation=?3,fingerprint=?4,identity=?5,observed_at=?6,problem=?7",params![path.to_lowercase(),path,generation,before.fingerprint,identity,observed,problem]).map_err(error)?;
        touch_observations(&tx, path)?;
        tx.commit().map_err(error)?;
        self.clean_observation_generations(db, path)?;
        if (errors > 0 || ambiguous) && cache_files {
            return Err(format!(
                "Directory listing incomplete: {}. Previous complete listing retained.",
                problem.unwrap_or_default()
            ));
        }
        if cache_files {
            self.clean_old_generations(path)?;
        }
        Ok(())
    }
    #[cfg(test)]
    fn flush_chunk(
        &self,
        path: &str,
        generation: &str,
        entries: &[Entry],
        cache_files: bool,
        scanning: bool,
        files: u64,
        bytes: u64,
    ) -> Result<(), String> {
        Self::flush_chunk_on(
            &mut self.connect()?,
            path,
            generation,
            entries,
            cache_files,
            scanning,
            files,
            bytes,
        )
    }
    fn flush_chunk_on(
        db: &mut Connection,
        path: &str,
        generation: &str,
        entries: &[Entry],
        cache_files: bool,
        scanning: bool,
        files: u64,
        bytes: u64,
    ) -> Result<(), String> {
        let tx = db.transaction().map_err(error)?;
        Self::flush_chunk_in(
            &tx,
            path,
            generation,
            entries,
            cache_files,
            scanning,
            files,
            bytes,
        )?;
        tx.commit().map_err(error)
    }
    fn flush_chunk_in(
        tx: &rusqlite::Transaction<'_>,
        path: &str,
        generation: &str,
        entries: &[Entry],
        cache_files: bool,
        scanning: bool,
        files: u64,
        bytes: u64,
    ) -> Result<(), String> {
        let observed = now();
        for e in entries {
            tx.execute(
                "INSERT OR REPLACE INTO observation_members VALUES(?1,?2,?3,?4,?5,?6,?7)",
                params![
                    path.to_lowercase(),
                    generation,
                    e.name,
                    e.name.to_lowercase(),
                    e.kind,
                    e.fingerprint,
                    e.problem
                ],
            )
            .map_err(error)?;
            if cache_files {
                tx.execute(
                    "INSERT OR REPLACE INTO listing_entries VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                    params![
                        path,
                        generation,
                        e.path,
                        e.name,
                        e.kind,
                        sqlite_count(e.size)?,
                        e.modified,
                        e.fingerprint,
                        e.problem
                    ],
                )
                .map_err(error)?;
            }
            if e.kind == "folder" || e.kind == "link" || e.problem.is_some() {
                tx.execute("INSERT INTO directory_children VALUES(?1,?2,?3) ON CONFLICT(parent,path) DO UPDATE SET generation=?3",params![path,e.path,generation]).map_err(error)?;
                tx.execute(
                    "INSERT OR IGNORE INTO directories(path,changed_at) VALUES(?1,?2)",
                    params![e.path, observed],
                )
                .map_err(error)?;
            }
            if e.kind == "folder" {
                if scanning {
                    tx.execute(
                        "INSERT OR IGNORE INTO queue(path,state,priority,lane) VALUES(?1,'pending',
                         coalesce((SELECT defer FROM queue_priority_rules WHERE path=?1),
                                  (SELECT priority FROM queue WHERE path=?2),0),
                         coalesce((SELECT lane FROM queue WHERE path=?2),1))",
                        params![e.path, path],
                    )
                    .map_err(error)?;
                }
            } else if e.kind == "link" || e.problem.is_some() {
                let problem = e.problem.as_deref().unwrap_or(LINK);
                tx.execute("UPDATE directories SET problem=?2,observed_at=?3,changed_at=CASE WHEN coalesce(problem,'')<>?2 THEN ?3 ELSE changed_at END WHERE path=?1",params![e.path,problem,observed]).map_err(error)?;
            }
        }
        if scanning {
            tx.execute("INSERT INTO scan_progress VALUES(?1,?2,?3) ON CONFLICT(path) DO UPDATE SET files=?2,bytes=?3",params![path,sqlite_count(files)?,sqlite_count(bytes)?]).map_err(error)?;
        }
        Ok(())
    }
    fn clean_old_generations(&self, path: &str) -> Result<(), String> {
        let db = self.connect()?;
        loop {
            let removed=db.execute("DELETE FROM listing_entries WHERE rowid IN (SELECT rowid FROM listing_entries WHERE parent=?1 AND generation<>coalesce((SELECT generation FROM listing_heads WHERE parent=?1),'') LIMIT 500)",[path]).map_err(error)?;
            if removed == 0 {
                return Ok(());
            }
            std::thread::yield_now();
        }
    }
    fn clean_observation_generations(&self, db: &Connection, path: &str) -> Result<(), String> {
        loop {
            let removed=db.execute("DELETE FROM observation_members WHERE rowid IN (SELECT rowid FROM observation_members WHERE parent=?1 AND generation<>coalesce((SELECT generation FROM observation_heads WHERE parent=?1),'') LIMIT 500)",[path.to_lowercase()]).map_err(error)?;
            if removed == 0 {
                break;
            }
        }
        Ok(())
    }
    // Callback can stop early; this never allocates a complete-directory Vec.
    pub fn each_entry(
        &self,
        path: &str,
        search: &str,
        mut visit: impl FnMut(Entry) -> bool,
    ) -> Result<(), String> {
        let db = self.connect()?;
        let mut q=db.prepare("SELECT path,name,kind,size,modified,fingerprint,problem FROM listing_entries WHERE parent=?1 AND generation=(SELECT generation FROM listing_heads WHERE parent=?1) AND instr(lower(name),lower(?2))>0 ORDER BY CASE kind WHEN 'folder' THEN 0 WHEN 'link' THEN 1 ELSE 2 END,name COLLATE NOCASE").map_err(error)?;
        let rows = q
            .query_map(params![path, search], entry_row)
            .map_err(error)?;
        for row in rows {
            if !visit(row.map_err(error)?) {
                break;
            }
        }
        Ok(())
    }
    pub fn signature(&self, path: &str) -> Option<String> {
        self.connect()
            .ok()?
            .query_row(
                "SELECT signature FROM directories WHERE path=?1",
                [path],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten()
    }
    pub fn changed_below(&self, path: &str, since: &str) -> Result<bool, String> {
        let (low, high) = subtree(path);
        let found=self.connect()?.query_row("SELECT 1 FROM directories WHERE (path=?1 OR (path>=?2 AND path<?3)) AND changed_at>?4 LIMIT 1",params![path,low,high,since],|r|r.get::<_,i64>(0)).optional().map_err(error)?;
        Ok(found.is_some())
    }
    /// Metadata evidence after an unobserved interval: `path` and every folder recorded
    /// below it were enumerated completely and published after `after`. A folder never
    /// enumerated, or with an unreadable or incomplete listing, leaves this false. A link
    /// is observed as its parent's entry; an absent folder through its parent's listing,
    /// unless that listing shows it present again. A generated folder the inventory
    /// recorded as skipped was never read, so it and everything beneath it are outside
    /// this evidence; the parent's listing still covers its own entry. A path at or
    /// inside such a folder has nothing read to show, so it is never covered.
    pub(crate) fn observed_after(&self, path: &str, after: &str) -> Result<bool, String> {
        if self.skipped_ancestor(path)? {
            return Ok(false);
        }
        let low = format!("{}\\", path.trim_end_matches('\\'));
        let high = format!("{low}\u{10ffff}");
        let db = self.connect()?;
        let (own, unobserved): (i64, i64) = db.query_row(&format!("SELECT coalesce(sum(path=?1),0),coalesce(sum((observed_at IS NULL OR observed_at<=?4 OR (problem IS NOT NULL AND problem<>?5)) AND NOT {IN_SKIPPED_GENERATED}),0) FROM directories WHERE coalesce(problem,'')<>?6 AND (path=?1 OR (path>=?2 AND path<?3))"),params![path,low,high,after,LINK,MISSING],|r|Ok((r.get(0)?,r.get(1)?))).map_err(error)?;
        if own == 0 || unobserved > 0 {
            return Ok(false);
        }
        let mut absent = db.prepare(&format!("SELECT path FROM directories WHERE problem=?3 AND path>=?1 AND path<?2 AND NOT {IN_SKIPPED_GENERATED}")).map_err(error)?;
        let absent = absent.query_map(params![low, high, MISSING], |r| r.get::<_, String>(0)).map_err(error)?
            .map(|row| row.map(|p| p.to_lowercase())).collect::<Result<std::collections::HashSet<_>, _>>().map_err(error)?;
        let mut listed = db.prepare("SELECT EXISTS(SELECT 1 FROM observation_members m JOIN observation_heads h ON h.parent=m.parent AND h.generation=m.generation WHERE m.parent=?1 AND m.folded_name=?2)").map_err(error)?;
        for folder in &absent {
            let folder = Path::new(folder);
            let (Some(parent), Some(name)) = (folder.parent().and_then(Path::to_str), folder.file_name().and_then(|n| n.to_str())) else {
                return Ok(false);
            };
            // Inside an absent folder, absence follows from that folder's own absence.
            if !absent.contains(parent) && listed.query_row(params![parent, name], |r| r.get::<_, bool>(0)).map_err(error)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
    pub fn known_dirs(&self, search: &str) -> Result<Vec<String>, String> {
        let db = self.connect()?;
        let mut q=db.prepare("SELECT path FROM directories WHERE instr(lower(path),lower(?1))>0 ORDER BY path COLLATE NOCASE LIMIT 500").map_err(error)?;
        let rows = q.query_map([search], |r| r.get(0)).map_err(error)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(error)
    }
    pub fn each_directory(&self, mut visit: impl FnMut(String) -> bool) -> Result<(), String> {
        let db = self.connect()?;
        let mut query = db
            .prepare(
                "SELECT path FROM directories WHERE problem IS NULL ORDER BY path COLLATE NOCASE",
            )
            .map_err(error)?;
        let rows = query
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(error)?;
        for row in rows {
            if !visit(row.map_err(error)?) {
                break;
            }
        }
        Ok(())
    }
    /// Add `roots` to the running inventory, ahead of its other work. A root the run
    /// already covers keeps what it has read and reads the rest first; any other root
    /// starts over, like a new inventory of it.
    fn focus(&self, roots: &[String], volumes: &[Volume], include_generated: bool) -> Result<(), String> {
        for root in roots {
            filesystem::identify(root, volumes)?;
        }
        let mut db = self.connect()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(error)?;
        let raw: String = tx.query_row("SELECT value FROM meta WHERE key='scan'", [], |row| row.get(0)).map_err(error)?;
        let mut scan: Value = serde_json::from_str(&raw).map_err(error)?;
        if (scan["includeGenerated"] == true) != include_generated {
            return Err("The running inventory made a different choice about generated folders. Pause it or let it finish, then scan this folder.".into());
        }
        let running: Vec<String> = scan["roots"].as_array().into_iter().flatten()
            .filter_map(Value::as_str).map(str::to_owned).collect();
        tx.execute("UPDATE queue SET lane=?1 WHERE state='pending' AND lane=?2", params![LANE_EARLIER, LANE_REQUESTED])
            .map_err(error)?;
        let started = now();
        let mut added = Vec::new();
        for root in roots {
            let (low, high) = subtree(root);
            if running.iter().any(|covering| filesystem::under(root, covering)) {
                tx.execute("UPDATE queue SET lane=?1 WHERE state='pending' AND (path=?2 OR (path>=?3 AND path<?4))",
                    params![LANE_REQUESTED, root, low, high]).map_err(error)?;
            } else {
                tx.execute("DELETE FROM queue WHERE state<>'working' AND (path=?1 OR (path>=?2 AND path<?3))",
                    params![root, low, high]).map_err(error)?;
                tx.execute("INSERT OR IGNORE INTO queue(path,state,lane) VALUES(?1,'pending',?2)", params![root, LANE_REQUESTED])
                    .map_err(error)?;
                claim_root(&tx, root, &started, include_generated)?;
                added.push(root.clone());
            }
        }
        if !added.is_empty() {
            scan["roots"] = json!(merge_roots(running, &added));
            tx.execute("UPDATE meta SET value=?1 WHERE key='scan'", [scan.to_string()]).map_err(error)?;
        }
        tx.commit().map_err(error)
    }

    /// Record a change event for `path` (a file or folder). The folder whose listing
    /// it changes becomes due for re-reading, and so does `path` itself when it is a
    /// folder the inventory has read. Folders never inventoried, links and folders the
    /// inventory skipped as generated are left alone, as a scan would.
    pub(crate) fn note_change(&self, path: &str) -> Result<(), String> {
        let db = self.connect()?;
        let since = now();
        let not_before = later(CHANGE_SETTLE_SECONDS);
        let parent = Path::new(path).parent().and_then(Path::to_str);
        // A removed folder is not read itself: its parent's listing records the absence.
        let itself = Path::new(path).is_dir().then_some(path);
        for target in parent.into_iter().chain(itself) {
            let readable: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM directories WHERE path=?1 AND observed_at IS NOT NULL
                 AND coalesce(problem,'') NOT IN (?2,?3))",
                params![target, LINK, MISSING], |r| r.get(0)).map_err(error)?;
            if !readable || skipped_at_or_above(&db, target)? {
                continue;
            }
            db.execute("INSERT INTO refresh_due(path,since,not_before,reason) VALUES(?1,?2,?3,'change') ON CONFLICT(path) DO UPDATE SET since=?2",
                params![target, since, not_before]).map_err(error)?;
        }
        Ok(())
    }

    /// Stop change re-reads while the app exits (`true`), or let them continue.
    pub(crate) fn pause_change_refresh(&self, stop: bool) {
        self.refresh_stop.store(stop, Ordering::SeqCst);
    }

    /// Re-read folders that change events made due, in the background, for the life
    /// of the process.
    pub(crate) fn start_change_refresher(&self, volumes: Vec<Volume>) {
        let Ok(mut slot) = self.refresher.lock() else { return };
        if slot.is_some() {
            return;
        }
        let index = self.clone();
        *slot = std::thread::Builder::new().name("migration-change-refresh".into()).spawn(move || loop {
            let worked = if index.refresh_stop.load(Ordering::SeqCst) {
                0
            } else {
                index.refresh_due_batch(&volumes).unwrap_or_else(|problem| {
                    eprintln!("Change re-read failed: {problem}");
                    0
                })
            };
            if worked < CHANGE_BATCH {
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
        }).ok();
    }

    /// One pass over folders due for re-reading; how many were handled. While an
    /// inventory runs they go to the front of its queue instead.
    pub(crate) fn refresh_due_batch(&self, volumes: &[Volume]) -> Result<usize, String> {
        let mut db = self.connect_worker()?;
        let running = self.running.load(Ordering::SeqCst);
        let mut due: Vec<String> = {
            let mut q = db.prepare("SELECT path FROM refresh_due WHERE not_before<=?1 ORDER BY not_before LIMIT ?2")
                .map_err(error)?;
            let rows = q.query_map(params![now(), CHANGE_BATCH as i64], |r| r.get(0)).map_err(error)?;
            rows.collect::<Result<_, _>>().map_err(error)?
        };
        // Then the check after an unobserved interval, the folder under review first. Path
        // order reads a parent before its children and finishes one branch at a time. A
        // running inventory reads these itself.
        if !running && due.len() < CHANGE_BATCH {
            let focus = self.verify_focus.lock().ok().and_then(|focus| focus.clone());
            let mut ranges: Vec<(String, String, String)> = focus.iter().map(|focus| {
                let (low, high) = subtree(focus);
                (focus.clone(), low, high)
            }).collect();
            ranges.push((String::new(), String::new(), "\u{10ffff}".into()));
            let mut q = db.prepare("SELECT path FROM verify_due WHERE path=?1 OR (path>=?2 AND path<?3) ORDER BY path LIMIT ?4")
                .map_err(error)?;
            for (exact, low, high) in ranges {
                let room = CHANGE_BATCH - due.len();
                if room == 0 {
                    break;
                }
                let rows = q.query_map(params![exact, low, high, room as i64], |r| r.get::<_, String>(0)).map_err(error)?;
                for row in rows {
                    let path = row.map_err(error)?;
                    if !due.iter().any(|known| known.eq_ignore_ascii_case(&path)) {
                        due.push(path);
                    }
                }
            }
        }
        if due.is_empty() {
            return Ok(0);
        }
        if running {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(error)?;
            for path in &due {
                tx.execute("INSERT INTO queue(path,state,priority,lane) VALUES(?1,'pending',0,?2)
                    ON CONFLICT(path) DO UPDATE SET state='pending',lane=?2 WHERE state<>'working'",
                    params![path, LANE_CHANGE]).map_err(error)?;
                tx.execute("UPDATE refresh_due SET not_before=?2 WHERE path=?1", params![path, later(CHANGE_REPEAT_SECONDS)])
                    .map_err(error)?;
            }
            tx.commit().map_err(error)?;
            return Ok(due.len());
        }
        let mut handled = 0;
        for path in due {
            if self.refresh_stop.load(Ordering::SeqCst) {
                break;
            }
            // Holding the coordinator lock keeps an inventory from starting meanwhile.
            let _coordinator = self.worker_handle.lock().map_err(error)?;
            // Exit drains by taking this lock; nothing starts after it asked.
            if self.running.load(Ordering::SeqCst) || self.refresh_stop.load(Ordering::SeqCst) {
                break;
            }
            // Generated folders the inventory skipped are not read, as a scan would not.
            if skipped_at_or_above(&db, &path)? {
                db.execute("DELETE FROM refresh_due WHERE path=?1", [&path]).map_err(error)?;
                db.execute("DELETE FROM verify_due WHERE path=?1", [&path]).map_err(error)?;
                handled += 1;
                continue;
            }
            let read_from = now();
            let result = self.refresh_with(&mut db, &path, volumes, Some(&self.refresh_stop), false, None);
            match &result {
                Err(problem) if problem == "Paused" => break,
                _ => self.after_change_refresh(&mut db, &path, &read_from, &result, volumes)?,
            }
            handled += 1;
        }
        Ok(handled)
    }

    fn after_change_refresh(&self, db: &mut Connection, path: &str, read_from: &str, result: &Result<(), String>,
        volumes: &[Volume]) -> Result<(), String> {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(error)?;
        let retry = result.as_ref().is_err_and(|problem| problem.starts_with("Directory changed during enumeration"));
        if !retry {
            tx.execute("DELETE FROM refresh_due WHERE path=?1 AND since<=?2", params![path, read_from]).map_err(error)?;
            tx.execute("DELETE FROM verify_due WHERE path=?1 AND since<=?2", params![path, read_from]).map_err(error)?;
        }
        // Events during the read, or a folder busy being written: read again later.
        tx.execute("UPDATE refresh_due SET not_before=?2 WHERE path=?1", params![path, later(CHANGE_REPEAT_SECONDS)])
            .map_err(error)?;
        // Inventoried state, as a scan would leave it. Inventory work stays the
        // inventory's; a change re-read it had queued is done now. A folder that could
        // not be read is never added: it may not exist any more.
        if result.is_ok() {
            tx.execute("INSERT INTO queue(path,state,lane) VALUES(?1,'done',?2)
                ON CONFLICT(path) DO UPDATE SET state='done' WHERE state IN ('done','gap') OR (state='pending' AND lane=?2)",
                params![path, LANE_CHANGE]).map_err(error)?;
        } else {
            tx.execute("UPDATE queue SET state='gap' WHERE path=?1 AND (state='done' OR (state='pending' AND lane=?2))",
                params![path, LANE_CHANGE]).map_err(error)?;
        }
        if result.is_ok() {
            let generation: Option<String> = tx.query_row("SELECT generation FROM observation_heads WHERE parent=?1",
                [path.to_lowercase()], |r| r.get(0)).optional().map_err(error)?;
            // Folders that appeared, or came back, are read next.
            let appeared: Vec<String> = {
                let mut q = tx.prepare("SELECT c.path FROM directory_children c JOIN directories d ON d.path=c.path
                    WHERE c.parent=?1 AND c.generation=?2 AND (d.observed_at IS NULL OR d.problem=?3)").map_err(error)?;
                let rows = q.query_map(params![path, generation, MISSING], |r| r.get(0)).map_err(error)?;
                rows.collect::<Result<_, _>>().map_err(error)?
            };
            for folder in appeared {
                if filters_generated(&tx, &folder)?
                    && generated_ancestor(&folder, &[folder.as_str()], volumes).is_some() {
                    tx.execute("INSERT INTO queue(path,state,lane) VALUES(?1,'skipped',?2)
                        ON CONFLICT(path) DO UPDATE SET state='skipped'", params![folder, LANE_CHANGE]).map_err(error)?;
                    continue;
                }
                tx.execute("INSERT INTO refresh_due(path,since,not_before,reason) VALUES(?1,?2,?2,'new') ON CONFLICT(path) DO NOTHING",
                    params![folder, now()]).map_err(error)?;
            }
            // Folders that are gone leave the inventoried tree.
            let gone: Vec<String> = {
                let mut q = tx.prepare("SELECT path FROM directory_children WHERE parent=?1 AND generation<>?2")
                    .map_err(error)?;
                let rows = q.query_map(params![path, generation], |r| r.get(0)).map_err(error)?;
                rows.collect::<Result<_, _>>().map_err(error)?
            };
            for folder in gone {
                let (low, high) = subtree(&folder);
                tx.execute("DELETE FROM queue WHERE state IN ('done','gap','skipped','skipped-child') AND (path=?1 OR (path>=?2 AND path<?3))",
                    params![folder, low, high]).map_err(error)?;
                tx.execute("DELETE FROM refresh_due WHERE path=?1 OR (path>=?2 AND path<?3)", params![folder, low, high])
                    .map_err(error)?;
                tx.execute("DELETE FROM verify_due WHERE path=?1 OR (path>=?2 AND path<?3)", params![folder, low, high])
                    .map_err(error)?;
            }
        }
        tx.commit().map_err(error)
    }

    /// The finished inventory pass that covers `path`, when `path` was inventoried and
    /// nothing at or below it waits for an inventory to read it. None otherwise.
    pub(crate) fn scope_basis(&self, db: &Connection, path: &str) -> Result<Option<ScopeBasis>, String> {
        let done: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM queue WHERE path=?1 AND state='done')", [path], |r| r.get(0))
            .map_err(error)?;
        if !done || pending_at_or_below(db, path)? {
            return Ok(None);
        }
        let mut q = db.prepare("SELECT r.path,r.started_at,r.finished_at,c.verify_gap FROM scan_roots r
            LEFT JOIN scan_root_checks c ON c.path=r.path").map_err(error)?;
        let rows = q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<String>>(3)?))).map_err(error)?;
        let mut nearest: Option<(String, String, Option<String>, Option<String>)> = None;
        for row in rows {
            let row = row.map_err(error)?;
            if filesystem::under(path, &row.0) && nearest.as_ref().is_none_or(|near| row.0.len() > near.0.len()) {
                nearest = Some(row);
            }
        }
        Ok(nearest.and_then(|(root, started, finished, verify_gap)| Some(ScopeBasis { root, started, finished: finished?, verify_gap })))
    }

    /// The folder under review, whose after-restart check is read first.
    pub(crate) fn set_verify_focus(&self, path: Option<&str>) {
        if let Ok(mut focus) = self.verify_focus.lock() {
            if focus.as_deref() != path {
                *focus = path.map(str::to_owned);
            }
        }
    }

    /// After an interval nobody observed below `root` (the app was closed, or
    /// monitoring reconnected), queue every folder of the finished inventory passes
    /// there to be read again and compared, instead of requiring a new pass. Folders
    /// become current one by one; the interview uses verified branches meanwhile.
    pub(crate) fn mark_unverified(&self, root: &str) -> Result<usize, String> {
        let gap = now();
        let mut db = self.connect()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(error)?;
        let roots: Vec<String> = {
            let mut q = tx.prepare("SELECT path FROM scan_roots WHERE finished_at IS NOT NULL").map_err(error)?;
            let rows = q.query_map([], |r| r.get::<_, String>(0)).map_err(error)?;
            rows.collect::<Result<Vec<_>, _>>().map_err(error)?.into_iter()
                .filter(|pass| filesystem::under(pass, root) || filesystem::under(root, pass)).collect()
        };
        let mut queued = 0;
        for pass in roots {
            // The narrower of the two: the pass root, or the interval's root inside it.
            let target = if filesystem::under(&pass, root) { pass.as_str() } else { root };
            let (low, high) = subtree(target);
            queued += tx.execute("INSERT INTO verify_due(path,since)
                SELECT path,?4 FROM directories WHERE (path=?1 OR (path>=?2 AND path<?3))
                AND observed_at IS NOT NULL AND observed_at<=?4 AND coalesce(problem,'') NOT IN (?5,?6)
                ON CONFLICT(path) DO NOTHING", params![target, low, high, gap, LINK, MISSING]).map_err(error)?;
            tx.execute("INSERT INTO scan_root_checks VALUES(?1,?2) ON CONFLICT(path) DO UPDATE SET verify_gap=?2",
                params![pass, gap]).map_err(error)?;
        }
        tx.commit().map_err(error)?;
        Ok(queued)
    }

    /// `mark_unverified` on a background thread; `verifying_soon` reports it meanwhile.
    pub(crate) fn mark_unverified_in_background(&self, root: String) {
        let index = self.clone();
        self.verify_queueing.fetch_add(1, Ordering::SeqCst);
        let spawned = std::thread::Builder::new().name("migration-verify-queue".into()).spawn(move || {
            if let Err(problem) = index.mark_unverified(&root) {
                eprintln!("Could not queue the check after an unobserved interval for {root}: {problem}");
            }
            index.verify_queueing.fetch_sub(1, Ordering::SeqCst);
        });
        if spawned.is_err() {
            self.verify_queueing.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// The after-restart check is still being queued.
    pub(crate) fn verifying_soon(&self) -> bool {
        self.verify_queueing.load(Ordering::SeqCst) > 0
    }

    /// Folders at or below `path` still wait for their after-restart check.
    pub(crate) fn verifying_below(&self, db: &Connection, path: &str) -> Result<bool, String> {
        let (low, high) = subtree(path);
        db.query_row("SELECT EXISTS(SELECT 1 FROM verify_due WHERE path=?1 OR (path>=?2 AND path<?3))",
            params![path, low, high], |r| r.get(0)).map_err(error)
    }

    /// A folder skipped as generated lies at or above `path` and inside `root`, the
    /// pass covering `path`. A pass started inside a skipped folder read it on request.
    pub(crate) fn skipped_within(&self, path: &str, root: &str) -> Result<bool, String> {
        let db = self.connect()?;
        let mut lookup = db.prepare("SELECT 1 FROM queue WHERE path=?1 AND state='skipped'").map_err(error)?;
        for ancestor in Path::new(path).ancestors().filter_map(Path::to_str) {
            if !filesystem::under(ancestor, root) {
                break;
            }
            if lookup.exists([ancestor]).map_err(error)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether anything at or below `path` waits to be read: a change re-read or
    /// inventory work.
    ///
    /// Inventory work or an after-restart check anywhere below holds the whole branch:
    /// what it would show is not established. A change re-read holds it only when it
    /// changes this folder's own listing or a direct subfolder's; deeper changes alter
    /// counts, not what the question is about, so a large, busy branch is not held
    /// back by every change inside it.
    pub(crate) fn branch_busy(&self, db: &Connection, path: &str) -> Result<bool, String> {
        if self.verifying_below(db, path)? || pending_at_or_below(db, path)? {
            return Ok(true);
        }
        let (low, high) = subtree(path);
        let mut near = db.prepare_cached("SELECT path FROM refresh_due WHERE path=?1 OR (path>=?2 AND path<?3)
            UNION ALL SELECT path FROM queue WHERE state IN ('pending','working') AND lane=0 AND (path=?1 OR (path>=?2 AND path<?3))")
            .map_err(error)?;
        let rows = near.query_map(params![path, low, high], |r| r.get::<_, String>(0)).map_err(error)?;
        for row in rows {
            let due = row.map_err(error)?;
            if due.eq_ignore_ascii_case(path)
                || Path::new(&due).parent().and_then(Path::to_str).is_some_and(|parent| parent.eq_ignore_ascii_case(path)) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(crate) fn pending_below(&self, db: &Connection, path: &str) -> Result<bool, String> {
        pending_at_or_below(db, path)
    }

    pub fn start(
        &self,
        roots: Vec<String>,
        volumes: Vec<Volume>,
        resume: bool,
        include_generated: bool,
    ) -> Result<(), String> {
        let mut coordinator = self.worker_handle.lock().map_err(error)?;
        if self.running.load(Ordering::SeqCst) {
            if resume {
                return Err("An inventory is already running".into());
            }
            // Join the running inventory instead of replacing it.
            return self.focus(&roots, &volumes, include_generated);
        }
        if let Some(handle) = coordinator.take() {
            handle
                .join()
                .map_err(|_| "Previous inventory coordinator panicked".to_owned())?;
        }
        if !resume {
            for root in &roots {
                filesystem::identify(root, &volumes)?;
            }
        }
        if self.running.swap(true, Ordering::SeqCst) {
            return Err("An inventory is already running.".into());
        }
        self.cancel.store(false, Ordering::Relaxed);
        let init = (|| {
            let mut db = self.connect()?;
            let tx = db.transaction().map_err(error)?;
            tx.execute("UPDATE queue SET state='pending' WHERE state='working'", [])
                .map_err(error)?;
            tx.execute("DELETE FROM scan_progress", []).map_err(error)?;
            if !resume {
                let started = now();
                let raw: String = tx.query_row("SELECT value FROM meta WHERE key='scan'", [], |row| row.get(0))
                    .map_err(error)?;
                let previous: Value = serde_json::from_str(&raw).unwrap_or_default();
                // Only the requested folders start over. Unfinished work elsewhere stays
                // queued behind them, so one inventory never discards another's progress.
                tx.execute("UPDATE queue SET lane=?1 WHERE state='pending' AND lane<>?2",
                    params![LANE_EARLIER, LANE_CHANGE]).map_err(error)?;
                for root in &roots {
                    let (low, high) = subtree(root);
                    tx.execute("DELETE FROM queue WHERE path=?1 OR (path>=?2 AND path<?3)", params![root, low, high])
                        .map_err(error)?;
                    tx.execute("INSERT INTO queue(path,state,lane) VALUES(?1,'pending',?2)", params![root, LANE_REQUESTED])
                        .map_err(error)?;
                    claim_root(&tx, root, &started, include_generated)?;
                }
                let mut earlier = Vec::new();
                for root in previous["roots"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                    if pending_at_or_below(&tx, root)? {
                        earlier.push(root.to_owned());
                    }
                }
                let all = merge_roots(earlier, &roots);
                tx.execute("UPDATE meta SET value=?1 WHERE key='scan'",[json!({"status":"running","startedAt":started,"roots":all,"includeGenerated":include_generated,"processed":0,"files":0,"bytes":0,"currentFiles":0,"currentBytes":0}).to_string()]).map_err(error)?;
            } else {
                let pending: i64 = tx
                    .query_row(
                        "SELECT count(*) FROM queue WHERE state='pending'",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(error)?;
                if pending == 0 {
                    return Err(
                        "No paused inventory remains to resume. Start a new inventory instead."
                            .into(),
                    );
                }
                tx.execute("UPDATE meta SET value=json_set(value,'$.status','running','$.error',null) WHERE key='scan'",[]).map_err(error)?;
            }
            tx.commit().map_err(error)
        })();
        if let Err(e) = init {
            self.running.store(false, Ordering::SeqCst);
            return Err(e);
        }
        let worker = self.clone();
        *self.priority_applied.lock().map_err(error)? = None;
        let spawn = std::thread::Builder::new().name("migration-inventory".into()).spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| worker.run(&volumes)))
                .unwrap_or_else(|_| Err("Inventory stopped unexpectedly; the durable queue can be resumed".into()));
            if let Err(e) = result {
                if let Ok(db) = worker.connect() {
                    let _ = db.execute_batch("UPDATE queue SET state='pending' WHERE state='working'; DELETE FROM scan_progress;");
                    let _=db.execute("UPDATE meta SET value=json_set(value,'$.status','error','$.error',?1) WHERE key='scan'",[e]);
                }
            }
            worker.running.store(false, Ordering::SeqCst);
            // No index lock is held here; the hook may start work that refreshes folders.
            let finished = worker.finished.lock().ok().and_then(|hook| hook.clone());
            if let Some(finished) = finished {
                finished();
            }
        });
        match spawn {
            Ok(handle) => *coordinator = Some(handle),
            Err(e) => {
                self.running.store(false, Ordering::SeqCst);
                if let Ok(db) = self.connect() {
                    let _ = db.execute("UPDATE meta SET value=json_set(value,'$.status','error','$.error',?1) WHERE key='scan'", [error(&e)]);
                }
                return Err(error(e));
            }
        }
        Ok(())
    }
    fn run(&self, volumes: &[Volume]) -> Result<(), String> {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .clamp(1, 4);
        self.run_with_workers(volumes, workers)
    }
    fn run_with_workers(&self, volumes: &[Volume], workers: usize) -> Result<(), String> {
        let workers = workers.clamp(1, 8);
        let db = self.connect()?;
        db.execute(
            "UPDATE meta SET value=json_set(value,'$.workers',?1) WHERE key='scan'",
            [workers as i64],
        )
        .map_err(error)?;
        let raw: String = db.query_row("SELECT value FROM meta WHERE key='scan'", [],
            |row| row.get(0)).map_err(error)?;
        let scan: Value = serde_json::from_str(&raw).map_err(error)?;
        let filtered_roots: Vec<&str> = if scan["includeGenerated"] == true {
            Vec::new()
        } else {
            // Volume roots last: a change re-read outside this inventory's roots
            // skips generated folders the same way.
            scan["roots"].as_array().into_iter().flatten().filter_map(Value::as_str)
                .chain(volumes.iter().map(|volume| volume.root.as_str())).collect()
        };
        let filtered_roots = filtered_roots.as_slice();
        // Like the audit pool, bound work and retain the durable queue. Workers claim one
        // directory at a time; no growing in-memory list or unbounded thread creation.
        let result = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            for n in 0..workers {
                let handle = std::thread::Builder::new().name(format!("migration-inventory-{n}")).spawn_scoped(scope, || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.run_worker(volumes, filtered_roots)))
                        .unwrap_or_else(|_| Err("Inventory worker stopped unexpectedly; the durable queue can be resumed".into()));
                    if result.is_err() { self.cancel.store(true, Ordering::SeqCst); }
                    result
                });
                match handle {
                    Ok(handle) => handles.push(handle),
                    Err(e) => {
                        self.cancel.store(true, Ordering::SeqCst);
                        return Err(error(e));
                    }
                }
            }
            let mut failure = None;
            for handle in handles {
                match handle.join() {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        failure.get_or_insert(e);
                    }
                    Err(_) => {
                        failure.get_or_insert("Inventory worker stopped unexpectedly".into());
                    }
                }
            }
            failure.map_or(Ok(()), Err)
        });
        let tx = db.unchecked_transaction().map_err(error)?;
        tx.execute("UPDATE queue SET state='pending' WHERE state='working'", [])
            .map_err(error)?;
        tx.execute("DELETE FROM scan_progress", []).map_err(error)?;
        let status = if result.is_err() {
            "error"
        } else if self.cancel.load(Ordering::Relaxed) {
            "paused"
        } else {
            "complete"
        };
        let finished = now();
        tx.execute("UPDATE meta SET value=json_set(value,'$.status',?1,'$.finishedAt',?2,'$.currentPath',null,'$.currentFiles',0,'$.currentBytes',0) WHERE key='scan'", params![status, (status == "complete").then_some(&finished)]).map_err(error)?;
        // A root is complete once nothing at or below it waits, even when the run
        // paused on work elsewhere.
        let open: Vec<String> = {
            let mut q = tx.prepare("SELECT path FROM scan_roots WHERE finished_at IS NULL").map_err(error)?;
            let rows = q.query_map([], |r| r.get(0)).map_err(error)?;
            rows.collect::<Result<_, _>>().map_err(error)?
        };
        for root in open {
            if !pending_at_or_below(&tx, &root)? {
                tx.execute("UPDATE scan_roots SET finished_at=?2 WHERE path=?1", params![root, finished]).map_err(error)?;
            }
        }
        tx.commit().map_err(error)?;
        result
    }
    fn run_worker(&self, volumes: &[Volume], filtered_roots: &[&str]) -> Result<(), String> {
        let mut db = self.connect_worker()?;
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                return Ok(());
            }
            // IMMEDIATE avoids concurrent read-to-write upgrades and duplicate claims.
            let equal_priority = self.apply_priority(&mut db)?;
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(error)?;
            let claim = if equal_priority {
                "SELECT path FROM queue WHERE state='pending' ORDER BY lane,length(path),path LIMIT 1"
            } else {
                "SELECT path FROM queue WHERE state='pending' ORDER BY lane,priority,length(path),path LIMIT 1"
            };
            let path: Option<String> = tx.query_row(claim, [], |r| r.get(0)).optional().map_err(error)?;
            let Some(path) = path else {
                let working: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM queue WHERE state='working')",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(error)?;
                tx.commit().map_err(error)?;
                if !working {
                    return Ok(());
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
                continue;
            };
            tx.execute("UPDATE queue SET state='working' WHERE path=?1", [&path])
                .map_err(error)?;
            tx.execute(
                "INSERT OR REPLACE INTO scan_progress VALUES(?1,0,0)",
                [&path],
            )
            .map_err(error)?;
            tx.commit().map_err(error)?;
            if let Some(root) = generated_ancestor(&path, filtered_roots, volumes) {
                let tx = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(error)?;
                let descendant_start = format!("{root}\\");
                let descendant_end = format!("{root}]");
                tx.execute("UPDATE queue SET state='skipped-child'
                    WHERE path>=?1 AND path<?2 AND state IN ('pending','working')",
                    params![descendant_start, descendant_end]).map_err(error)?;
                tx.execute("UPDATE queue SET state='skipped' WHERE path=?1", [root])
                    .map_err(error)?;
                tx.execute("DELETE FROM scan_progress WHERE path=?1 OR (path>=?2 AND path<?3)",
                    params![root, descendant_start, descendant_end]).map_err(error)?;
                tx.commit().map_err(error)?;
                continue;
            }
            let read_from = now();
            let result = self.refresh_with(&mut db, &path, volumes, Some(&self.cancel), false, None);
            if result.as_ref().is_err_and(|e| e == "Paused") {
                return Ok(());
            }
            let tx = db
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(error)?;
            // This read covers every change event recorded before it began.
            tx.execute("DELETE FROM refresh_due WHERE path=?1 AND since<=?2", params![path, read_from])
                .map_err(error)?;
            tx.execute("DELETE FROM verify_due WHERE path=?1 AND since<=?2", params![path, read_from])
                .map_err(error)?;
            let finished = tx.execute(
                "UPDATE queue SET state=?2 WHERE path=?1 AND state='working'",
                params![path, if result.is_ok() { "done" } else { "gap" }],
            )
            .map_err(error)?;
            tx.execute("DELETE FROM scan_progress WHERE path=?1", [&path])
                .map_err(error)?;
            if finished != 0 {
                tx.execute("UPDATE meta SET value=json_set(value,'$.processed',coalesce(json_extract(value,'$.processed'),0)+1,'$.files',coalesce(json_extract(value,'$.files'),0)+CASE WHEN ?2 THEN coalesce((SELECT files FROM directories WHERE path=?1),0) ELSE 0 END,'$.bytes',coalesce(json_extract(value,'$.bytes'),0)+CASE WHEN ?2 THEN coalesce((SELECT bytes FROM directories WHERE path=?1),0) ELSE 0 END) WHERE key='scan'",params![path,result.is_ok()]).map_err(error)?;
            }
            tx.commit().map_err(error)?;
        }
    }
}

/// `root` starts a new inventory pass; passes of folders inside it are superseded.
fn claim_root(tx: &Connection, root: &str, started: &str, include_generated: bool) -> Result<(), String> {
    let (low, high) = subtree(root);
    tx.execute("DELETE FROM scan_roots WHERE path>=?1 AND path<?2", params![low, high]).map_err(error)?;
    tx.execute("DELETE FROM scan_root_checks WHERE path=?1 OR (path>=?2 AND path<?3)", params![root, low, high]).map_err(error)?;
    tx.execute("INSERT INTO scan_roots(path,started_at,finished_at,include_generated) VALUES(?1,?2,NULL,?3)
        ON CONFLICT(path) DO UPDATE SET started_at=?2,finished_at=NULL,include_generated=?3",
        params![root, started, include_generated]).map_err(error)?;
    Ok(())
}

/// `earlier` and `added` without duplicates or roots inside another listed root.
fn merge_roots(earlier: Vec<String>, added: &[String]) -> Vec<String> {
    let mut all: Vec<String> = Vec::new();
    for root in earlier.into_iter().chain(added.iter().cloned()) {
        if all.iter().any(|kept| filesystem::under(&root, kept)) {
            continue;
        }
        all.retain(|kept| !filesystem::under(kept, &root));
        all.push(root);
    }
    all
}

/// Inventory work waits at or below `path`. Change re-reads a running inventory took
/// over (lane 0) are not inventory work: they do not make a finished pass unfinished.
fn pending_at_or_below(db: &Connection, path: &str) -> Result<bool, String> {
    let (low, high) = subtree(path);
    db.query_row("SELECT EXISTS(SELECT 1 FROM queue WHERE state IN ('pending','working') AND lane IN (1,2) AND (path=?1 OR (path>=?2 AND path<?3)))",
        params![path, low, high], |r| r.get(0)).map_err(error)
}

/// `path` is, or lies inside, a folder the inventory skipped as generated.
fn skipped_at_or_above(db: &Connection, path: &str) -> Result<bool, String> {
    let mut lookup = db.prepare_cached("SELECT 1 FROM queue WHERE path=?1 AND state='skipped'").map_err(error)?;
    for ancestor in Path::new(path).ancestors().filter_map(Path::to_str) {
        if lookup.exists([ancestor]).map_err(error)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the inventory pass covering `path` skips generated folders (the default).
fn filters_generated(db: &Connection, path: &str) -> Result<bool, String> {
    let mut q = db.prepare_cached("SELECT path,include_generated FROM scan_roots").map_err(error)?;
    let rows = q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?))).map_err(error)?;
    let mut nearest: Option<(String, bool)> = None;
    for row in rows {
        let row = row.map_err(error)?;
        if filesystem::under(path, &row.0) && nearest.as_ref().is_none_or(|near| row.0.len() > near.0.len()) {
            nearest = Some(row);
        }
    }
    Ok(nearest.is_none_or(|(_, include)| !include))
}

fn generated_ancestor<'a>(path: &'a str, roots: &[&str], volumes: &[Volume]) -> Option<&'a str> {
    const GENERATED_NAMES: &[&str] = &[
        "node_modules", ".npm-cache", ".pnpm-store", "__pycache__", ".pytest_cache",
        ".ruff_cache", ".next", ".nuxt", ".svelte-kit",
    ];
    let scope = roots.iter().find(|scope| filesystem::under(path, scope))?;
    let mut generated = None;
    for ancestor in Path::new(path).ancestors() {
        let Some(raw) = ancestor.to_str() else { break };
        if !filesystem::under(raw, scope) {
            break;
        }
        let name = ancestor.file_name().and_then(|name| name.to_str()).unwrap_or("");
        let named = GENERATED_NAMES.iter().any(|generated| name.eq_ignore_ascii_case(generated));
        let cmake = name.eq_ignore_ascii_case("build");
        let cargo = name.eq_ignore_ascii_case("target");
        let npm_cache = name.eq_ignore_ascii_case("_cacache");
        if !(named || cmake || cargo || npm_cache) {
            continue;
        }
        let Ok((directory, _guards)) = filesystem::guard_path(raw, volumes, false) else {
            continue;
        };
        let file = |name: &str| fs::symlink_metadata(directory.join(name))
            .is_ok_and(|meta| meta.is_file() && !filesystem::reparse(&meta));
        let dir = |name: &str| fs::symlink_metadata(directory.join(name))
            .is_ok_and(|meta| meta.is_dir() && !filesystem::reparse(&meta));
        if (named && directory.is_dir())
            || (cmake && file("CMakeCache.txt") && dir("CMakeFiles"))
            || (cargo && file("CACHEDIR.TAG") && file(".rustc_info.json"))
            || (npm_cache && dir("content-v2") && dir("index-v5"))
        {
            generated = Some(raw);
        }
    }
    generated
}
fn touch_observations(db: &Connection, path: &str) -> Result<(), String> {
    db.execute(
        "UPDATE meta SET value=cast(value AS INTEGER)+1 WHERE key='observationSequence'",
        [],
    )
    .map_err(error)?;
    let seq: i64 = db
        .query_row(
            "SELECT cast(value AS INTEGER) FROM meta WHERE key='observationSequence'",
            [],
            |r| r.get(0),
        )
        .map_err(error)?;
    let mut write=db.prepare_cached("INSERT INTO observation_versions VALUES(?1,?2) ON CONFLICT(parent) DO UPDATE SET sequence=?2").map_err(error)?;
    for ancestor in std::path::Path::new(path)
        .ancestors()
        .take_while(|p| p.has_root())
    {
        write
            .execute(params![ancestor.to_string_lossy().to_lowercase(), seq])
            .map_err(error)?;
    }
    Ok(())
}
/// Like `touch_observations`, but only for a re-observation that found a difference:
/// a changed listing, a new or cleared problem, or a folder that disappeared.
fn touch_changes(db: &Connection, path: &str) -> Result<(), String> {
    db.execute("UPDATE meta SET value=cast(value AS INTEGER)+1 WHERE key='changeSequence'", []).map_err(error)?;
    let seq: i64 = db.query_row("SELECT cast(value AS INTEGER) FROM meta WHERE key='changeSequence'", [], |r| r.get(0))
        .map_err(error)?;
    let mut write = db.prepare_cached("INSERT INTO change_versions VALUES(?1,?2) ON CONFLICT(parent) DO UPDATE SET sequence=?2")
        .map_err(error)?;
    for ancestor in Path::new(path).ancestors().take_while(|p| p.has_root()) {
        write.execute(params![ancestor.to_string_lossy().to_lowercase(), seq]).map_err(error)?;
    }
    Ok(())
}
/// Rises whenever a re-observation at or below `path` found a difference. Plain
/// re-reads that found the same listing leave it alone.
pub(crate) fn change_version(db: &Connection, path: &str) -> Result<i64, String> {
    db.query_row("SELECT coalesce((SELECT sequence FROM change_versions WHERE parent=?1),0)",
        [path.to_lowercase()], |r| r.get(0)).map_err(error)
}
pub(crate) fn observation_version(db: &Connection, path: &str) -> Result<i64, String> {
    db.query_row(
        "SELECT coalesce((SELECT sequence FROM observation_versions WHERE parent=?1),0)",
        [path.to_lowercase()],
        |r| r.get(0),
    )
    .map_err(error)
}

#[cfg(test)]
mod membership_tests {
    use super::*;

    fn generation(db: &Connection, path: &str) -> String {
        db.query_row(
            "SELECT generation FROM observation_heads WHERE parent=?1",
            [path.to_lowercase()],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn staged_members_are_not_published_by_a_paused_refresh() {
        let s = crate::tests::fixture();
        let dir = PathBuf::from(&s.volumes[0].root).join("Work").join("Child");
        let file = dir.join("observed.txt");
        fs::write(&file, b"known member").unwrap();
        let path = dir.to_string_lossy().into_owned();
        s.index.refresh(&path, &s.volumes, None, false).unwrap();
        let db = s.index.connect().unwrap();
        let published = generation(&db, &path);
        let mut staged = filesystem::inspect(&file);
        staged.name = "staged-only.txt".into();
        staged.path = dir.join(&staged.name).to_string_lossy().into_owned();
        s.index
            .flush_chunk(&path, "test-unpublished", &[staged], false, false, 1, 1)
            .unwrap();
        let visible: Vec<String> = {
            let mut q=db.prepare("SELECT name FROM observation_members WHERE parent=?1 AND generation=(SELECT generation FROM observation_heads WHERE parent=?1)").unwrap();
            q.query_map([path.to_lowercase()], |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        assert_eq!(visible, vec!["observed.txt"]);
        let cancelled = AtomicBool::new(true);
        assert_eq!(
            s.index
                .refresh(&path, &s.volumes, Some(&cancelled), false)
                .unwrap_err(),
            "Paused"
        );
        assert_eq!(generation(&db, &path), published);
        let remaining: i64 = db
            .query_row(
                "SELECT count(*) FROM observation_members WHERE parent=?1",
                [path.to_lowercase()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 1);
    }

    #[test]
    fn directory_changed_before_publication_keeps_previous_membership() {
        use std::{
            fs::{FileTimes, OpenOptions},
            os::windows::fs::OpenOptionsExt,
            time::Duration,
        };
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_WRITE_ATTRIBUTES,
        };
        let s = crate::tests::fixture();
        let dir = PathBuf::from(&s.volumes[0].root).join("Work").join("Child");
        fs::write(dir.join("before.txt"), b"original").unwrap();
        let path = dir.to_string_lossy().into_owned();
        s.index.refresh(&path, &s.volumes, None, false).unwrap();
        let db = s.index.connect().unwrap();
        let published = generation(&db, &path);
        let before = fs::metadata(&dir).unwrap().modified().unwrap();
        let failure = s
            .index
            .refresh_observing(&path, &s.volumes, None, false, None, || {
                fs::write(dir.join("added-during-enumeration.txt"), b"new member").unwrap();
                OpenOptions::new()
                    .access_mode(FILE_WRITE_ATTRIBUTES)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                    .open(&dir)
                    .unwrap()
                    .set_times(FileTimes::new().set_modified(before + Duration::from_secs(2)))
                    .unwrap();
            })
            .unwrap_err();
        assert!(failure.contains("changed during enumeration"), "{failure}");
        assert_eq!(generation(&db, &path), published);
        s.index.refresh(&path, &s.volumes, None, false).unwrap();
        assert_ne!(generation(&db, &path), published);
        let visible:i64=db.query_row("SELECT count(*) FROM observation_members WHERE parent=?1 AND generation=(SELECT generation FROM observation_heads WHERE parent=?1)",[path.to_lowercase()],|r|r.get(0)).unwrap();
        assert_eq!(visible, 2);
    }
}
fn sqlite_count(value: u64) -> Result<i64, String> {
    i64::try_from(value).map_err(|_| {
        "An indexed count exceeds SQLite's supported integer range; coverage remains incomplete"
            .into()
    })
}
pub(super) fn nonnegative(value: i64, index: usize) -> rusqlite::Result<u64> {
    u64::try_from(value).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Integer,
            Box::new(e),
        )
    })
}
fn optional_count(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Option<u64>> {
    row.get::<_, Option<i64>>(index)?
        .map(|value| nonnegative(value, index))
        .transpose()
}
fn entry_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Entry> {
    Ok(Entry {
        path: r.get(0)?,
        name: r.get(1)?,
        kind: r.get(2)?,
        size: nonnegative(r.get::<_, i64>(3)?, 3)?,
        modified: r.get(4)?,
        fingerprint: r.get(5)?,
        problem: r.get(6)?,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn marked_folders_are_deferred_and_explicit_attention_restores_normal_priority() {
        let s = crate::tests::fixture();
        let root = &s.volumes[0].root;
        let marked = format!("{root}\\Work");
        let inherited = format!("{marked}\\Inherited");
        let exception = format!("{marked}\\Child");
        let inherited_attention = format!("{exception}\\NeedsReview");
        let unmarked = format!("{root}\\Other");
        let volume = &s.volumes[0].id;
        let mut db = s.index.connect().unwrap();
        for path in [&marked, &inherited, &exception, &inherited_attention, &unmarked] {
            db.execute("INSERT INTO queue(path,state) VALUES(?1,'pending')", [path]).unwrap();
        }
        let mut policy = serde_json::json!({"revision":1,"decisions":{
            "marked":{"volumeId":volume,"relativePath":"Work","status":"last-moment"},
            "exception":{"volumeId":volume,"relativePath":"Work\\Child","status":"attention"}
        }});
        s.index.update_priority(&policy, &s.volumes);
        assert!(!s.index.apply_priority(&mut db).unwrap());
        let priority = |db: &rusqlite::Connection, path: &str| -> i64 {
            db.query_row("SELECT priority FROM queue WHERE path=?1", [path], |row| row.get(0)).unwrap()
        };
        assert_eq!(priority(&db, &marked), 1);
        assert_eq!(priority(&db, &inherited), 1);
        assert_eq!(priority(&db, &exception), 0);
        assert_eq!(priority(&db, &inherited_attention), 0);
        assert_eq!(priority(&db, &unmarked), 0);
        db.execute("UPDATE queue SET state='working' WHERE path=?1", [&inherited]).unwrap();
        let counts = s.index.scan_status().unwrap();
        assert_eq!(counts["pending"], 4);
        assert_eq!(counts["markedPending"], 1);
        assert_eq!(counts["markedActive"], 1);
        policy["revision"] = serde_json::json!(2);
        policy["inventoryDeferMarked"] = serde_json::json!(false);
        s.index.update_priority(&policy, &s.volumes);
        assert!(s.index.apply_priority(&mut db).unwrap());
        assert_eq!(s.index.scan_status().unwrap()["markedPending"], 1);
        policy["revision"] = serde_json::json!(3);
        policy["decisions"]["marked"]["status"] = serde_json::json!("attention");
        s.index.update_priority(&policy, &s.volumes);
        let counts = s.index.scan_status().unwrap();
        assert_eq!(counts["pending"], 4);
        assert_eq!(counts["markedPending"], 0);
        assert_eq!(counts["markedActive"], 0);
    }

    use super::*;
    fn fixture(label: &str) -> (Index, Vec<Volume>, PathBuf) {
        let base = std::env::temp_dir().join(format!(
            "migration-index-{label}-{}",
            crate::tests::unique_id()
        ));
        let source = base.join("source");
        fs::create_dir_all(&source).unwrap();
        let index = Index::open(base.join("index.sqlite")).unwrap();
        let volumes = filesystem::volumes(Some(&source));
        (index, volumes, source)
    }
    fn path(p: &Path) -> String {
        p.to_string_lossy().into()
    }
    fn finish(i: &Index) {
        let started = std::time::Instant::now();
        while i.running.load(Ordering::SeqCst) {
            assert!(started.elapsed() < std::time::Duration::from_secs(15));
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        i.join_stopped().unwrap();
    }
    fn queued(i: &Index, p: &Path) -> Option<(String, i64)> {
        i.connect().unwrap().query_row("SELECT state,lane FROM queue WHERE path=?1", [path(p)],
            |r| Ok((r.get(0)?, r.get(1)?))).optional().unwrap()
    }
    /// Read every folder due after a change now, without the settle delay.
    fn reread_due(i: &Index, v: &[Volume]) -> usize {
        let db = i.connect().unwrap();
        let mut total = 0;
        loop {
            db.execute("UPDATE refresh_due SET not_before=''", []).unwrap();
            let handled = i.refresh_due_batch(v).unwrap();
            if handled == 0 {
                return total;
            }
            total += handled;
        }
    }
    fn changes(i: &Index, p: &Path) -> i64 {
        change_version(&i.connect().unwrap(), &path(p)).unwrap()
    }

    /// Folders per second on a tree shaped like the efficiency audit's bench
    /// (4,111 folders, 32,889 files: 93-105 folders/s at four workers before the
    /// per-worker connection and synchronous=NORMAL). Run with --ignored --nocapture.
    #[test]
    #[ignore]
    fn inventory_wide_tree_rate() {
        let (i, v, p) = fixture("rate");
        for a in 0..16 {
            for b in 0..16 {
                for c in 0..16 {
                    let dir = p.join(format!("a{a:02}")).join(format!("b{b:02}")).join(format!("c{c:02}"));
                    fs::create_dir_all(&dir).unwrap();
                    for f in 0..8 {
                        fs::write(dir.join(format!("f{f}.txt")), b"x").unwrap();
                    }
                }
            }
        }
        for run in ["fresh", "again"] {
            i.start(vec![path(&p)], v.clone(), false, false).unwrap();
            let started = std::time::Instant::now();
            finish(&i);
            let processed = i.scan_status().unwrap()["processed"].as_u64().unwrap();
            let seconds = started.elapsed().as_secs_f64();
            println!("{run}: {processed} folders in {seconds:.1} s = {:.0} folders/s", processed as f64 / seconds);
        }
    }

    #[test]
    fn a_new_inventory_keeps_the_unfinished_work_of_another() {
        let (i, v, p) = fixture("shared-queue");
        let (a, b) = (p.join("A"), p.join("B"));
        for n in 0..3 {
            fs::create_dir_all(a.join(format!("a{n}"))).unwrap();
            fs::create_dir_all(b.join(format!("b{n}"))).unwrap();
        }
        i.start(vec![path(&a)], v.clone(), false, false).unwrap();
        finish(&i);
        // That inventory paused with two of its folders unread.
        let db = i.connect().unwrap();
        for unread in ["a1", "a2"] {
            db.execute("UPDATE queue SET state='pending' WHERE path=?1", [path(&a.join(unread))]).unwrap();
        }
        db.execute("UPDATE scan_roots SET finished_at=NULL WHERE path=?1", [path(&a)]).unwrap();
        db.execute("UPDATE meta SET value=json_set(value,'$.status','paused','$.finishedAt',null) WHERE key='scan'", []).unwrap();
        assert!(i.scope_basis(&db, &path(&a)).unwrap().is_none());

        i.start(vec![path(&b)], v.clone(), false, false).unwrap();
        finish(&i);
        let status = i.scan_status().unwrap();
        assert_eq!(status["status"], "complete");
        assert_eq!(status["roots"], json!([path(&a), path(&b)]));
        for unread in ["a1", "a2"] {
            assert_eq!(queued(&i, &a.join(unread)).unwrap().0, "done", "{unread} was read, not discarded");
        }
        assert!(i.scope_basis(&db, &path(&a)).unwrap().is_some());
        assert!(i.scope_basis(&db, &path(&b.join("b1"))).unwrap().is_some());
    }

    #[test]
    fn asking_for_a_folder_while_an_inventory_runs_puts_it_first() {
        let (i, v, p) = fixture("focus");
        let (a, b) = (p.join("A"), p.join("B"));
        fs::create_dir_all(a.join("a0")).unwrap();
        fs::create_dir_all(b.join("b0")).unwrap();
        i.start(vec![path(&a)], v.clone(), false, false).unwrap();
        finish(&i);
        // An inventory of A runs with a0 still to read.
        let db = i.connect().unwrap();
        db.execute("UPDATE queue SET state='pending',lane=1 WHERE path=?1", [path(&a.join("a0"))]).unwrap();
        db.execute("UPDATE meta SET value=json_set(value,'$.status','running') WHERE key='scan'", []).unwrap();
        i.running.store(true, Ordering::SeqCst);

        i.start(vec![path(&b)], v.clone(), false, false).unwrap();
        assert_eq!(queued(&i, &b), Some(("pending".into(), LANE_REQUESTED)));
        assert_eq!(queued(&i, &a.join("a0")), Some(("pending".into(), LANE_EARLIER)));
        assert_eq!(i.scan_status().unwrap()["roots"], json!([path(&a), path(&b)]));
        // A folder the run already covers keeps what was read and goes first again.
        i.start(vec![path(&a)], v.clone(), false, false).unwrap();
        assert_eq!(queued(&i, &a.join("a0")), Some(("pending".into(), LANE_REQUESTED)));
        assert_eq!(queued(&i, &a), Some(("done".into(), LANE_REQUESTED)));
        assert_eq!(queued(&i, &b), Some(("pending".into(), LANE_EARLIER)));
        assert!(i.start(vec![path(&b)], v.clone(), false, true).is_err(), "a different generated-folder choice");
        i.running.store(false, Ordering::SeqCst);
    }

    #[test]
    fn a_change_event_rereads_only_its_folder_and_follows_new_and_removed_folders() {
        let (i, v, p) = fixture("change");
        let work = p.join("Work");
        fs::create_dir_all(work.join("Old")).unwrap();
        fs::create_dir_all(p.join("Other")).unwrap();
        fs::write(work.join("a.txt"), b"1").unwrap();
        i.start(vec![path(&p)], v.clone(), false, false).unwrap();
        finish(&i);
        let other_seen = i.directory_info(&path(&p.join("Other"))).unwrap().unwrap()["observedAt"].clone();
        let (work_before, other_before) = (changes(&i, &work), changes(&i, &p.join("Other")));

        // Events for folders never inventoried are left alone.
        i.note_change(&path(&p.join("Unseen").join("x.txt"))).unwrap();
        assert_eq!(reread_due(&i, &v), 0);
        // A re-read that finds the same listing changes nothing.
        i.note_change(&path(&work.join("a.txt"))).unwrap();
        assert_eq!(reread_due(&i, &v), 1);
        assert_eq!(changes(&i, &work), work_before);

        // A file grows, a folder with a subfolder appears, a folder is removed.
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(work.join("a.txt"), b"12").unwrap();
        fs::create_dir_all(work.join("New").join("Deep")).unwrap();
        fs::write(work.join("New").join("Deep").join("n.txt"), b"n").unwrap();
        fs::remove_dir(work.join("Old")).unwrap();
        for changed in [work.join("a.txt"), work.join("New"), work.join("Old")] {
            i.note_change(&path(&changed)).unwrap();
        }
        assert_eq!(reread_due(&i, &v), 3, "Work, then the new New and Deep");
        assert!(changes(&i, &work) > work_before);
        assert_eq!(changes(&i, &p.join("Other")), other_before);
        assert_eq!(i.directory_info(&path(&p.join("Other"))).unwrap().unwrap()["observedAt"], other_seen, "Other was not read");
        assert_eq!(queued(&i, &work.join("New").join("Deep")).unwrap().0, "done");
        assert_eq!(i.directory_info(&path(&work.join("New").join("Deep"))).unwrap().unwrap()["files"], 1);
        assert_eq!(queued(&i, &work.join("Old")), None, "a removed folder leaves the inventoried tree");
        assert!(i.directory_info(&path(&work.join("Old"))).unwrap().unwrap()["problem"].as_str().unwrap().contains("Missing"));
        let db = i.connect().unwrap();
        assert_eq!(db.query_row("SELECT count(*) FROM refresh_due", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
        assert!(i.scope_basis(&db, &path(&work)).unwrap().is_some(), "still covered by the finished pass");
    }

    #[test]
    fn after_an_unobserved_interval_every_folder_is_checked_changes_first() {
        let (i, v, p) = fixture("verify");
        for n in 0..60 {
            fs::create_dir_all(p.join(format!("d{n:02}"))).unwrap();
        }
        fs::write(p.join("d59").join("file.txt"), b"1").unwrap();
        i.start(vec![path(&p)], v.clone(), false, false).unwrap();
        finish(&i);
        let db = i.connect().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(i.mark_unverified(&path(&p)).unwrap(), 61, "the root and its 60 folders");
        let basis = i.scope_basis(&db, &path(&p)).unwrap().unwrap();
        assert!(basis.verify_gap.is_some());
        assert!(i.verifying_below(&db, &path(&p.join("d10"))).unwrap());
        assert!(i.branch_busy(&db, &path(&p)).unwrap(), "the whole branch waits for its check");
        // A change made meanwhile is read in the first batch, ahead of the 61 checks.
        fs::write(p.join("d59").join("file.txt"), b"12").unwrap();
        i.note_change(&path(&p.join("d59").join("file.txt"))).unwrap();
        db.execute("UPDATE refresh_due SET not_before=''", []).unwrap();
        assert_eq!(i.refresh_due_batch(&v).unwrap(), CHANGE_BATCH);
        assert_eq!(i.directory_info(&path(&p.join("d59"))).unwrap().unwrap()["bytes"], 2);
        // d59's check became its change re-read: 60 checks + 1 change, 50 read so far.
        assert_eq!(reread_due(&i, &v), 61 - CHANGE_BATCH);
        assert!(!i.verifying_below(&db, &path(&p)).unwrap());
        assert!(!i.branch_busy(&db, &path(&p)).unwrap());
    }

    #[test]
    fn a_change_re_read_holds_only_its_own_folder_and_its_parent() {
        let (i, v, p) = fixture("busy");
        let deep = p.join("Work").join("Child").join("Deeper");
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("data.txt"), b"x").unwrap();
        i.start(vec![path(&p)], v.clone(), false, false).unwrap();
        finish(&i);
        let db = i.connect().unwrap();
        i.note_change(&path(&deep.join("data.txt"))).unwrap();
        assert!(i.branch_busy(&db, &path(&deep)).unwrap(), "the folder whose listing changes");
        assert!(i.branch_busy(&db, &path(&p.join("Work").join("Child"))).unwrap(), "its parent");
        assert!(!i.branch_busy(&db, &path(&p.join("Work"))).unwrap(), "two levels up is not held");
        assert!(!i.branch_busy(&db, &path(&p)).unwrap());
        assert_eq!(reread_due(&i, &v), 1);
        assert!(!i.branch_busy(&db, &path(&deep)).unwrap());
    }

    #[test]
    fn a_folder_that_cannot_be_read_is_never_added_to_the_tree() {
        let (i, v, p) = fixture("unreadable-due");
        i.start(vec![path(&p)], v.clone(), false, false).unwrap();
        finish(&i);
        let gone = p.join("never-existed");
        let db = i.connect().unwrap();
        db.execute("INSERT INTO verify_due VALUES(?1,'')", [path(&gone)]).unwrap();
        assert_eq!(reread_due(&i, &v), 1);
        assert_eq!(queued(&i, &gone), None);
        assert_eq!(db.query_row("SELECT count(*) FROM verify_due", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    }

    #[test]
    fn a_generated_folder_that_appears_is_recorded_as_skipped_not_read() {
        let (i, v, p) = fixture("change-generated");
        let work = p.join("Work");
        fs::create_dir_all(&work).unwrap();
        i.start(vec![path(&p)], v.clone(), false, false).unwrap();
        finish(&i);
        fs::create_dir_all(work.join("node_modules").join("pkg")).unwrap();
        i.note_change(&path(&work.join("node_modules"))).unwrap();
        assert_eq!(reread_due(&i, &v), 1, "only Work");
        assert_eq!(queued(&i, &work.join("node_modules")).unwrap().0, "skipped");
        assert_eq!(queued(&i, &work.join("node_modules").join("pkg")), None);
        // Events inside it are ignored, as a scan ignores its contents.
        i.note_change(&path(&work.join("node_modules").join("pkg").join("index.js"))).unwrap();
        assert_eq!(reread_due(&i, &v), 0);
    }

    #[test]
    fn while_an_inventory_runs_due_folders_go_to_the_front_of_its_queue() {
        let (i, v, p) = fixture("change-running");
        let work = p.join("Work");
        fs::create_dir_all(&work).unwrap();
        i.start(vec![path(&p)], v.clone(), false, false).unwrap();
        finish(&i);
        fs::write(work.join("added.txt"), b"x").unwrap();
        i.note_change(&path(&work.join("added.txt"))).unwrap();
        let db = i.connect().unwrap();
        db.execute("UPDATE refresh_due SET not_before=''", []).unwrap();
        i.running.store(true, Ordering::SeqCst);
        assert_eq!(i.refresh_due_batch(&v).unwrap(), 1);
        assert_eq!(queued(&i, &work), Some(("pending".into(), LANE_CHANGE)));
        i.run(&v).unwrap();
        i.running.store(false, Ordering::SeqCst);
        assert_eq!(queued(&i, &work).unwrap().0, "done");
        assert_eq!(i.directory_info(&path(&work)).unwrap().unwrap()["files"], 1);
        assert_eq!(db.query_row("SELECT count(*) FROM refresh_due", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    }
    #[test]
    fn streaming_and_cancel_preserve_complete_listing() {
        let (i, v, p) = fixture("stream");
        for n in 0..1205 {
            fs::write(p.join(format!("file-{n:04}")), b"x").unwrap();
        }
        i.refresh(&path(&p), &v, None, true).unwrap();
        let mut count = 0;
        i.each_entry(&path(&p), "", |_| {
            count += 1;
            count < 100
        })
        .unwrap();
        assert_eq!(count, 100);
        fs::write(p.join("new-file"), b"new").unwrap();
        // Simulate an interrupted refresh that already committed a staging chunk.
        i.flush_chunk(
            &path(&p),
            "unpublished-fixture",
            &[filesystem::inspect(&p.join("new-file"))],
            true,
            false,
            1,
            3,
        )
        .unwrap();
        let cancel = AtomicBool::new(true);
        assert_eq!(
            i.refresh(&path(&p), &v, Some(&cancel), true).unwrap_err(),
            "Paused"
        );
        let mut count = 0;
        i.each_entry(&path(&p), "", |_| {
            count += 1;
            true
        })
        .unwrap();
        assert_eq!(count, 1205);
        i.refresh(&path(&p), &v, None, true).unwrap();
        let mut count = 0;
        i.each_entry(&path(&p), "", |_| {
            count += 1;
            true
        })
        .unwrap();
        assert_eq!(count, 1206);
    }
    #[test]
    fn rescan_records_missing_dirs() {
        let (i, v, p) = fixture("rescan");
        let child = p.join("child");
        fs::create_dir(&child).unwrap();
        i.refresh(&path(&p), &v, None, true).unwrap();
        let before = i.signature(&path(&p));
        // Removal is restricted to this test-created empty directory.
        fs::remove_dir(&child).unwrap();
        i.refresh(&path(&p), &v, None, true).unwrap();
        assert_ne!(i.signature(&path(&p)), before);
        assert!(i.directory_info(&path(&child)).unwrap().unwrap()["problem"]
            .as_str()
            .unwrap()
            .contains("Missing"));
    }
    #[test]
    fn resume_queue_keeps_files_as_summaries() {
        let (i, v, p) = fixture("resume");
        fs::create_dir(p.join("child")).unwrap();
        fs::write(p.join("loose"), b"fixture").unwrap();
        let db = i.connect().unwrap();
        db.execute("INSERT INTO queue(path,state) VALUES(?1,'pending')", [path(&p)])
            .unwrap();
        db.execute(
            "UPDATE meta SET value=?1 WHERE key='scan'",
            [json!({"status":"paused","processed":0,"files":0,"bytes":0}).to_string()],
        )
        .unwrap();
        i.running.store(true, Ordering::Relaxed);
        i.run(&v).unwrap();
        i.running.store(false, Ordering::Relaxed);
        let s = i.scan_status().unwrap();
        assert_eq!(s["status"], "complete");
        assert_eq!(s["processed"], 2);
        assert_eq!(s["files"], 1);
        assert_eq!(s["pending"], 0);
        assert_eq!(
            db.query_row("SELECT count(*) FROM listing_entries", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
    #[test]
    fn invalid_start_preserves_the_resumable_queue() {
        let (i, v, p) = fixture("invalid-start");
        let db = i.connect().unwrap();
        db.execute("INSERT INTO queue(path,state) VALUES(?1,'pending')", [path(&p)])
            .unwrap();
        assert!(i
            .start(vec![r"Z:\outside-review-root".into()], v, false, false)
            .is_err());
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM queue WHERE state='pending'",
                [],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
        assert!(!i.running.load(Ordering::Relaxed));
    }
    #[test]
    fn npm_cache_requires_its_layout_and_can_be_included_explicitly() {
        let (index, volumes, source) = fixture("npm-cache-policy");
        let npm = source.join(".caches").join("npm");
        let real_cache = npm.join("_cacache");
        let lookalike = source.join("ordinary").join("_cacache");
        for directory in [real_cache.join("content-v2").join("sha512"), real_cache.join("index-v5"),
            lookalike.join("content-v2")] {
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join("example"), b"fixture").unwrap();
        }
        fs::write(npm.join("notes.txt"), b"user fixture").unwrap();
        for (include_generated, files, skipped) in [(false, 2, 1), (true, 4, 0)] {
            index.start(vec![path(&source)], volumes.clone(), false, include_generated).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while index.running.load(Ordering::SeqCst) {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let status = index.scan_status().unwrap();
            assert_eq!(status["status"], "complete");
            assert_eq!(status["files"], files);
            assert_eq!(status["skippedGenerated"], skipped);
            assert!(!index.skipped_ancestor(&path(&npm)).unwrap());
            assert!(!index.skipped_ancestor(&path(&lookalike)).unwrap());
            assert_eq!(index.skipped_ancestor(&path(&real_cache)).unwrap(), !include_generated);
        }
    }

    #[test]
    fn legacy_inventory_resume_skips_queued_generated_descendants_and_keeps_other_work() {
        let (index, volumes, source) = fixture("generated-resume");
        let generated = source.join("NODE_MODULES");
        let retained = generated.join("already-done");
        let queued = generated.join("queued");
        let ordinary = source.join("node_modules-backup");
        for folder in [&retained, &queued, &ordinary] {
            fs::create_dir_all(folder).unwrap();
            fs::write(folder.join("file"), b"fixture").unwrap();
        }
        let db = index.connect().unwrap();
        db.execute("UPDATE meta SET value=?1 WHERE key='scan'", [json!({
            "status":"paused","roots":[path(&source)],"startedAt":now(),"processed":3,"files":1
        }).to_string()]).unwrap();
        for (folder, state) in [(&source, "done"), (&generated, "done"), (&retained, "done"),
            (&queued, "pending"), (&ordinary, "pending")] {
            db.execute("INSERT INTO queue(path,state) VALUES(?1,?2)", params![path(folder),state]).unwrap();
        }
        index.start(Vec::new(), volumes, true, false).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while index.running.load(Ordering::SeqCst) {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let state = |folder: &Path| db.query_row("SELECT state FROM queue WHERE path=?1",
            [path(folder)], |row| row.get::<_, String>(0)).unwrap();
        assert_eq!(state(&generated), "skipped");
        assert_eq!(state(&retained), "done");
        assert_eq!(state(&queued), "skipped-child");
        assert_eq!(state(&ordinary), "done");
        assert!(index.skipped_ancestor(&path(&retained)).unwrap());
        assert!(!index.skipped_ancestor(&path(&ordinary)).unwrap());
        let status = index.scan_status().unwrap();
        assert_eq!(status["status"], "complete");
        assert_eq!(status["processed"], 4);
        assert_eq!(status["files"], 2);
        assert_eq!(status["pending"], 0);
        assert_eq!(status["skippedGenerated"], 1);
        assert!(index.gaps().unwrap().as_array().unwrap().iter().any(|gap|
            gap["path"] == path(&generated) && gap["problem"].as_str().unwrap().contains("Generated folder skipped")));
    }
    #[cfg(windows)]
    #[test]
    fn junction_cycle_is_a_visible_gap_and_is_not_followed() {
        use std::os::windows::process::CommandExt;
        let (i, v, p) = fixture("junction");
        let junction = p.join("cycle");
        let output = std::process::Command::new("cmd.exe")
            .args(["/c", "mklink", "/J", &path(&junction), &path(&p)])
            .creation_flags(0x08000000)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "Fixture junction could not be created: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        i.refresh(&path(&p), &v, None, true).unwrap();
        let mut entries = Vec::new();
        i.each_entry(&path(&p), "", |e| {
            entries.push(e);
            true
        })
        .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].kind, "link");
        assert!(filesystem::safe(&path(&junction), &v, false).is_err());
        assert!(
            i.directory_info(&path(&junction)).unwrap().unwrap()["problem"]
                .as_str()
                .unwrap()
                .contains("not followed")
        );
        assert_eq!(i.scan_status().unwrap()["pending"], 0);
    }
    #[test]
    #[ignore = "Synthetic fixture benchmark; never scans live data"]
    fn inventory_synthetic_benchmark() {
        let (i, v, p) = fixture("benchmark");
        for d in 0..160 {
            let child = p.join(format!("dir-{d:04}"));
            fs::create_dir(&child).unwrap();
            for f in 0..40 {
                fs::write(child.join(format!("file-{f:04}")), b"synthetic").unwrap();
            }
        }
        for workers in [1, 4] {
            for attempt in 0..3 {
                let i = Index::open(
                    i.path
                        .with_file_name(format!("bench-{workers}-{attempt}.sqlite")),
                )
                .unwrap();
                let db = i.connect().unwrap();
                db.execute("INSERT INTO queue(path,state) VALUES(?1,'pending')", [path(&p)])
                    .unwrap();
                i.running.store(true, Ordering::Relaxed);
                let started = std::time::Instant::now();
                i.run_with_workers(&v, workers).unwrap();
                let elapsed_ms = started.elapsed().as_millis();
                i.running.store(false, Ordering::Relaxed);
                i.checkpoint().unwrap();
                let size = fs::metadata(&i.path).unwrap().len();
                let members: i64 = db
                    .query_row("SELECT count(*) FROM observation_members", [], |r| r.get(0))
                    .unwrap();
                let heads: i64 = db
                    .query_row("SELECT count(*) FROM observation_heads", [], |r| r.get(0))
                    .unwrap();
                let listings: i64 = db
                    .query_row("SELECT count(*) FROM listing_entries", [], |r| r.get(0))
                    .unwrap();
                assert_eq!((members, heads, listings), (6560, 161, 0));
                eprintln!(
                    "INVENTORY_BENCH workers={workers} attempt={attempt} elapsed_ms={elapsed_ms} checkpointed_index_bytes={size} members={members} heads={heads} listing_rows={listings} status={}",
                    i.scan_status().unwrap()
                );
                assert_eq!(i.scan_status().unwrap()["processed"], 161);
                assert_eq!(i.scan_status().unwrap()["files"], 6400);
            }
        }
    }
    #[test]
    fn interrupted_claim_is_recovered_without_double_counting() {
        let (i, v, p) = fixture("crash-recovery");
        fs::write(p.join("file"), b"fixture").unwrap();
        let db = i.connect().unwrap();
        db.execute("INSERT INTO queue(path,state) VALUES(?1,'working')", [path(&p)])
            .unwrap();
        db.execute("INSERT INTO scan_progress VALUES(?1,999,999)", [path(&p)])
            .unwrap();
        db.execute(
            "UPDATE meta SET value=?1 WHERE key='scan'",
            [json!({"status":"running","processed":0,"files":0}).to_string()],
        )
        .unwrap();
        drop(db);
        let database = i.path.clone();
        drop(i);
        let i = Index::open(database).unwrap();
        let status = i.scan_status().unwrap();
        assert_eq!(status["status"], "paused");
        assert_eq!(status["pending"], 1);
        assert_eq!(status["active"], 0);
        assert_eq!(status["currentFiles"], 0);
        i.running.store(true, Ordering::Relaxed);
        i.run_with_workers(&v, 4).unwrap();
        let status = i.scan_status().unwrap();
        assert_eq!(status["processed"], 1);
        assert_eq!(status["files"], 1);
        assert_eq!(status["active"], 0);
        assert_eq!(status["pending"], 0);
    }
    #[test]
    fn parallel_pause_drains_claims_and_resume_counts_each_directory_once() {
        let (i, v, p) = fixture("parallel-pause");
        for n in 0..48 {
            let child = p.join(format!("dir-{n}"));
            fs::create_dir(&child).unwrap();
            for f in 0..32 {
                fs::write(child.join(format!("file-{f}")), b"x").unwrap();
            }
        }
        let db = i.connect().unwrap();
        db.execute("INSERT INTO queue(path,state) VALUES(?1,'pending')", [path(&p)])
            .unwrap();
        i.running.store(true, Ordering::Relaxed);
        std::thread::scope(|scope| {
            let scan = scope.spawn(|| i.run_with_workers(&v, 4));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            loop {
                let status = i.scan_status().unwrap();
                assert!(status["active"].as_u64().unwrap() <= 4);
                if status["active"].as_u64().unwrap() >= 2 {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "workers never overlapped: {status}"
                );
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            i.cancel.store(true, Ordering::Relaxed);
            scan.join().unwrap().unwrap();
        });
        let status = i.scan_status().unwrap();
        assert_eq!(status["status"], "paused");
        assert_eq!(status["active"], 0);
        assert_eq!(status["currentFiles"], 0);
        assert!(status["pending"].as_u64().unwrap() > 0);
        assert_eq!(status["totalKnown"], false);
        i.cancel.store(false, Ordering::Relaxed);
        i.run_with_workers(&v, 4).unwrap();
        let status = i.scan_status().unwrap();
        assert_eq!(status["status"], "complete");
        assert_eq!(status["processed"], 49);
        assert_eq!(status["files"], 1536);
        assert_eq!(status["gaps"], 0);
        assert_eq!(status["active"], 0);
        assert_eq!(status["pending"], 0);
        assert_eq!(
            db.query_row("SELECT count(*) FROM listing_entries", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
}
