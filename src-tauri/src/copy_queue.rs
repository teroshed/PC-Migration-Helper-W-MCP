//! Explicit, no-replace copying of the unnamed data stream from a decision snapshot.

pub(crate) mod final_verify;
use crate::{
    filesystem::{self, Volume},
    store::{error, hash, now},
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
    thread,
    time::Duration,
};
use windows_sys::Win32::Storage::FileSystem::{
    FileBasicInfo, FileDispositionInfo, FileIdInfo, FileRenameInfo, FileStreamInfo,
    GetDiskFreeSpaceExW, GetFileInformationByHandleEx, GetFinalPathNameByHandleW, GetVolumeInformationW,
    GetVolumeNameForVolumeMountPointW, SetFileInformationByHandle, DELETE, FILE_BASIC_INFO,
    FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_NO_RECALL,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAG_SEQUENTIAL_SCAN, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    FILE_ID_INFO, FILE_LIST_DIRECTORY, FILE_NAME_OPENED, FILE_READ_ATTRIBUTES, FILE_RENAME_INFO,
    FILE_SHARE_READ, FILE_SHARE_WRITE, VOLUME_NAME_GUID,
};

const PAGE: usize = 200;
const ISSUE_LIMIT: usize = 24;
// Skips the engine makes by its own policy. They are counted apart from failures.
const LINK_SKIP: &str = "Links, reparse paths and offline data are outside the copy scope";
const APP_SKIP_PLAN: &str = "App artifacts are outside the copy scope";
const APP_SKIP_COPY: &str = "This entry is excluded from migration copying.";
const BUFFER_BYTES: usize = 1024 * 1024;
// How long a fence open that hits a sharing violation (for example a journal
// save renaming into that folder) is retried before it becomes an issue.
#[cfg(not(test))]
const GUARD_SHARING_RETRY: Duration = Duration::from_secs(2);
#[cfg(test)]
const GUARD_SHARING_RETRY: Duration = Duration::from_millis(1000);
// How long a worker holding no handles waits for a waiting save before it
// takes the guards for its next entry.
#[cfg(not(test))]
const SAVE_GAP_WAIT: Duration = Duration::from_secs(5);
#[cfg(test)]
const SAVE_GAP_WAIT: Duration = Duration::from_millis(1000);
const PAUSED: &str = "Copy paused";
const CHANGED_SCOPE_PAUSE: &str = "A decision inside this copy changed. Start another pass to use the current marks.";
const SCOPE: &str = "Copies eligible regular files and empty folders. Manual passes read and compare SHA-256 for the unnamed data stream of each eligible source and destination file. Auto-copy can reuse a matching receipt. A downloaded file's Zone.Identifier (\"from the internet\") label stream is not copied; each file copied without it is counted in zoneLabelsLeftBehind. Files with any other additional stream, links, offline data, and app artifacts are reported as gaps. ACLs, application consistency, and restore usability are outside this copy check.";

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Decision {
    #[serde(skip)]
    key: String,
    path: String,
    status: String,
    decided_at: Option<String>,
    #[serde(skip)]
    relative: String,
}

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Progress {
    phase: String,
    job_id: Option<String>,
    mode: Option<String>,
    scope: Option<String>,
    source_revision: Option<u64>,
    destination_id: Option<String>,
    planned: u64,
    copied: u64,
    skipped: u64,
    compared_existing: u64,
    reused_receipts: u64,
    failed: u64,
    skipped_by_policy: u64,
    // Files published in this pass whose source carried only the extra
    // Zone.Identifier ("from the internet") stream, which is not copied.
    zone_labels_left_behind: u64,
    bytes_copied: u64,
    current_path: Option<String>,
    problem: Option<String>,
    issues: Vec<Value>,
    issue_log: Option<String>,
    issue_log_problem: Option<String>,
    // Why the pass was told to stop when it was not the owner's or an agent's request.
    pause_reason: Option<String>,
    // Lowercased marked paths of the running pass. A policy skip of one of
    // these is a failure: nothing inside the mark was copied.
    #[serde(skip)]
    marked_roots: std::collections::HashSet<String>,
}

pub struct CopyQueue {
    database: PathBuf,
    exclusions: Vec<String>,
    fixture: bool,
    progress: Mutex<Progress>,
    destination_gate: Mutex<()>,
    cancel: AtomicBool,
    worker_handle: Mutex<Option<thread::JoinHandle<()>>>,
    issue_log: Mutex<Option<File>>,
    audit: OnceLock<Arc<crate::audit::Audit>>,
    session: String,
    source_checks: Mutex<SourceChecks>,
    reserved_destination_bytes: AtomicU64,
    #[cfg(test)]
    worker_barrier: Mutex<Option<Arc<std::sync::Barrier>>>,
    #[cfg(test)]
    destination_capacity_limit: AtomicU64,
}

#[derive(Default)]
struct SourceChecks {
    sequence: i64,
    changed: std::collections::HashMap<(String, String), bool>,
}

struct SpaceReservation<'a> {
    total: &'a AtomicU64,
    remaining: u64,
}

impl SpaceReservation<'_> {
    fn wrote(&mut self, bytes: u64) {
        let written = self.remaining.min(bytes);
        self.total.fetch_sub(written, Ordering::SeqCst);
        self.remaining -= written;
    }
}

impl Drop for SpaceReservation<'_> {
    fn drop(&mut self) {
        self.total.fetch_sub(self.remaining, Ordering::SeqCst);
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ConflictPlan {
    pub(crate) source: String,
    pub(crate) original_relative: String,
    pub(crate) separate_relative: String,
    pub(crate) name: String,
    pub(crate) fingerprint: String,
}

struct ReviewedConflict {
    plan: ConflictPlan,
    _source_guards: Vec<File>,
    _destination_guards: Vec<File>,
    _original: File,
}

enum WorkPlan {
    Ordinary { mode: Mode, scope: Option<String>, resume_from: Option<String> },
    Separate(ConflictPlan),
}

#[derive(Clone, Copy)]
enum Mode {
    Ordered,
    AutoNew,
    All,
    LastMoment,
    LastMomentBatch,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExistingFilePolicy {
    CompareBytes,
    ReuseMatchingReceipt,
    Refuse,
}

impl Mode {
    fn parse(mode: &str) -> Result<Self, String> {
        match mode {
            "ordered" => Ok(Self::Ordered),
            "auto-new" => Ok(Self::AutoNew),
            "all" => Ok(Self::All),
            "last-moment" => Ok(Self::LastMoment),
            "last-moment-batch" => Ok(Self::LastMomentBatch),
            _ => Err("Unknown copy mode".into()),
        }
    }

    fn status(self) -> &'static str {
        match self {
            Self::Ordered | Self::All | Self::AutoNew => "migrate-now",
            Self::LastMoment | Self::LastMomentBatch => "last-moment",
        }
    }
}

impl CopyQueue {
    pub fn new(database: PathBuf, exclusions: Vec<String>, fixture: bool) -> Arc<Self> {
        Arc::new(Self {
            database,
            exclusions,
            fixture,
            progress: Mutex::new(Progress {
                phase: "idle".into(),
                ..Progress::default()
            }),
            destination_gate: Mutex::new(()),
            cancel: AtomicBool::new(false),
            worker_handle: Mutex::new(None),
            issue_log: Mutex::new(None),
            audit: OnceLock::new(),
            session: hash(format!("{}|{}", std::process::id(), now()).as_bytes()),
            source_checks: Mutex::new(SourceChecks::default()),
            reserved_destination_bytes: AtomicU64::new(0),
            #[cfg(test)]
            worker_barrier: Mutex::new(None),
            #[cfg(test)]
            destination_capacity_limit: AtomicU64::new(u64::MAX),
        })
    }

    pub(crate) fn attach_audit(&self, audit: Arc<crate::audit::Audit>) {
        let _ = self.audit.set(audit);
    }

    fn connect(&self) -> Result<Connection, String> {
        let db = Connection::open(&self.database).map_err(error)?;
        db.busy_timeout(Duration::from_secs(5)).map_err(error)?;
        db.execute_batch("PRAGMA synchronous=NORMAL;").map_err(error)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS receipts(
                destination TEXT, source TEXT, target TEXT, source_stamp TEXT,
                target_stamp TEXT, digest TEXT,
                PRIMARY KEY(destination,source,target));
             CREATE TABLE IF NOT EXISTS passes(
                destination TEXT, decision TEXT, decided_at TEXT, completed_at TEXT,
                PRIMARY KEY(destination,decision,decided_at));
             CREATE TABLE IF NOT EXISTS copy_attempts(
                destination TEXT NOT NULL, decision TEXT NOT NULL, signature TEXT NOT NULL,
                session TEXT NOT NULL, job TEXT NOT NULL, started_at TEXT NOT NULL,
                state TEXT NOT NULL, completed_at TEXT,
                PRIMARY KEY(destination,decision,signature));",
        )
        .map_err(error)?;
        Ok(db)
    }

    fn connect_writer(&self) -> Result<Connection, String> {
        let db = self.connect()?;
        db.pragma_update(None, "journal_mode", "WAL").map_err(error)?;
        Ok(db)
    }

    pub fn snapshot(
        &self,
        document: &Value,
        volumes: &[Volume],
        destination: &Volume,
    ) -> Result<Value, String> {
        let marks = decisions(document, volumes);
        let db = if self.database.is_file() {
            Some(self.connect()?)
        } else {
            None
        };
        let mut migrate_now = Vec::new();
        let mut last_moment = Vec::new();
        let mut migrate_now_count = 0usize;
        let mut last_moment_count = 0usize;
        let mut pending_migrate_now = 0usize;
        let mut auto_eligible = 0usize;
        let mut pending_last_moment = 0usize;
        let mut signature = Sha256::new();
        let source_sequence = self.source_sequence();
        for mark in marks
            .iter()
            .filter(|m| matches!(m.status.as_str(), "migrate-now" | "last-moment"))
        {
            let (state, completed) = self.mark_state(db.as_ref(), document, destination, mark, &marks, source_sequence)?;
            let mut item = serde_json::to_value(mark).map_err(error)?;
            item["state"] = json!(state);
            item["completedAt"] = json!(completed);
            if mark.status == "migrate-now" {
                migrate_now_count += 1;
                pending_migrate_now += usize::from(state != "checked");
                auto_eligible += usize::from(state == "pending");
                if migrate_now.len() < PAGE {
                    migrate_now.push(item);
                }
            } else {
                last_moment_count += 1;
                pending_last_moment += usize::from(state != "checked");
                last_moment.push(item);
            }
        }
        // Child overrides also change the scope of an existing parent mark.
        for mark in &marks {
            signature.update(serde_json::to_vec(mark).map_err(error)?);
        }
        signature.update(destination.id.as_bytes());
        Ok(json!({
            "destination": destination, "migrateNow": migrate_now, "lastMoment": last_moment,
            "migrateNowCount": migrate_now_count, "lastMomentCount": last_moment_count,
            "pendingMigrateNow": pending_migrate_now, "hasPendingMigrateNow": pending_migrate_now > 0,
            "autoEligibleMigrateNow": auto_eligible, "pendingLastMoment": pending_last_moment,
            "queueSignature": format!("{:x}", signature.finalize()),
            "status": self.status()?,
        }))
    }

    /// Current presentation for each mark. A check describes a completed pass at a
    /// point in time; it does not witness the current destination or a usable restore.
    pub(crate) fn migrate_now_states(
        &self,
        document: &Value,
        volumes: &[Volume],
        destination: &Volume,
    ) -> Result<std::collections::HashMap<String, &'static str>, String> {
        let marks = decisions(document, volumes);
        let db = if self.database.is_file() { Some(self.connect()?) } else { None };
        let source_sequence = self.source_sequence();
        marks.iter().filter(|m| m.status == "migrate-now").map(|mark| {
            let (state, _) = self.mark_state(db.as_ref(), document, destination, mark, &marks, source_sequence)?;
            Ok((mark.key.clone(), state))
        }).collect()
    }

    fn source_sequence(&self) -> Option<i64> {
        match self.audit.get() {
            Some(audit) => audit.evidence_sequences().ok().map(|(_, watcher)| watcher),
            None => Some(0),
        }
    }

    fn source_changed_since(&self, path: &str, since: &str, sequence: Option<i64>) -> bool {
        let Some(audit) = self.audit.get() else { return false; };
        let Some(sequence) = sequence else { return true; };
        if audit.change_log_exclusions().iter().any(|excluded| {
            filesystem::under(path, excluded) || filesystem::under(excluded, path)
        }) {
            return true;
        }
        let Ok(mut checks) = self.source_checks.lock() else { return true; };
        if checks.sequence != sequence {
            checks.changed.clear();
            checks.sequence = sequence;
        }
        *checks.changed.entry((path.into(), since.into()))
            .or_insert_with(|| audit.watch_changed(path, since).unwrap_or(true))
    }

    fn mark_state(
        &self,
        db: Option<&Connection>,
        document: &Value,
        destination: &Volume,
        mark: &Decision,
        marks: &[Decision],
        source_sequence: Option<i64>,
    ) -> Result<(&'static str, Option<String>), String> {
        let admission = latest_copy_admission(document, destination, mark);
        let Some(db) = db else {
            return Ok((if admission.is_some() { "recheck-required" } else { "pending" }, None));
        };
        let signature = pass_signature(mark, marks)?;
        let mut latest = db.prepare_cached(
            "SELECT session,job,started_at,state,completed_at FROM copy_attempts
             WHERE destination=?1 AND decision=?2 AND signature=?3",
        ).map_err(error)?;
        let attempt: Option<(String, String, String, String, Option<String>)> = latest.query_row(
            params![destination.id, mark.key, signature],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        ).optional().map_err(error)?;
        if let Some((session, job, started, state, completed)) = attempt {
            if admission.is_some_and(|(id, requested, auto)| !auto && id != job && requested >= started.as_str()) {
                return Ok(("recheck-required", completed));
            }
            match state.as_str() {
                "checked" if session == self.session && destination.available => {
                    // Only indexed source-change evidence is needed for polling. An offline
                    // interval or read error cannot preserve a fresh-check presentation.
                    if self.source_changed_since(&mark.path, &started, source_sequence)
                        || !target_root_is_present(destination, mark)
                    {
                        return Ok(("recheck-required", completed));
                    }
                    return Ok(("checked", completed));
                }
                "checked" => return Ok(("recheck-required", completed)),
                "checking" if session == self.session => {
                    let progress = self.progress.lock().map_err(error)?;
                    if active(&progress.phase) && progress.job_id.as_deref() == Some(job.as_str()) {
                        return Ok(("checking", completed));
                    }
                }
                "policy-gaps" => return Ok(("policy-gaps", completed)),
                _ => {}
            }
            return Ok(("incomplete", completed));
        }
        // A legacy pass only recorded successes (including policy skips). It has
        // neither a newest-attempt fence nor a basis for current coverage.
        let legacy = completed_at(Some(db), destination, mark, marks)?;
        if legacy.is_some() || admission.is_some() {
            return Ok(("recheck-required", legacy));
        }
        // A changed child override creates a different plan signature. Do not
        // automatically replay an older decision with unresolved effects.
        let mut earlier = db.prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM copy_attempts WHERE destination=?1 AND decision=?2
             UNION ALL SELECT 1 FROM passes WHERE destination=?1 AND decision=?2)",
        ).map_err(error)?;
        let prior_attempt = earlier.query_row(params![destination.id, mark.key], |row| row.get::<_, bool>(0))
            .map_err(error)?;
        Ok((if prior_attempt { "recheck-required" } else { "pending" }, None))
    }

    pub fn status(&self) -> Result<Value, String> {
        let progress = self.progress.lock().map_err(error)?;
        let mut value = serde_json::to_value(&*progress).map_err(error)?;
        value["running"] = json!(active(&progress.phase));
        value["pauseRequested"] = json!(self.cancel.load(Ordering::SeqCst));
        value["scopeNotes"] = json!(SCOPE);
        Ok(value)
    }

    pub fn pause(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    /// After a saved classification: stop a running pass only when a changed decision is at,
    /// below or above a path the pass copies (its marks and roots), since its remaining files
    /// would follow outdated marks. `None` means the changed paths are unknown: stop it. With
    /// no pass running, nothing is touched. Returns whether the pass was told to stop.
    pub(crate) fn pause_for_changed_marks(&self, changed: Option<&[String]>) -> bool {
        let Ok(mut progress) = self.progress.lock() else {
            return false;
        };
        if !active(&progress.phase) || self.cancel.load(Ordering::SeqCst) {
            return false;
        }
        // Before planning records its scope, the pass cannot be judged unaffected.
        let affected = progress.marked_roots.is_empty()
            || changed.is_none_or(|paths| paths.iter().any(|path| {
                progress.marked_roots.iter().any(|root| {
                    filesystem::under(path, root) || filesystem::under(root, path)
                })
            }));
        if affected {
            progress.pause_reason = Some(CHANGED_SCOPE_PAUSE.into());
            self.cancel.store(true, Ordering::SeqCst);
        }
        affected
    }

    pub fn join_stopped(&self) -> Result<(), String> {
        let mut worker = self.worker_handle.lock().map_err(error)?;
        if self.status()?["running"] == true {
            return Err("Copy coordinator is still stopping".into());
        }
        if let Some(handle) = worker.take() {
            handle
                .join()
                .map_err(|_| "Copy coordinator panicked during shutdown".to_owned())?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn hold_next_worker(&self, barrier: Arc<std::sync::Barrier>) {
        *self.worker_barrier.lock().unwrap() = Some(barrier);
    }

    pub fn pause_job(&self, expected_job_id: &str) -> Result<Value, String> {
        let progress = self.progress.lock().map_err(error)?;
        if progress.job_id.as_deref() != Some(expected_job_id) {
            return Err("The copy job changed. Inspect the current job before pausing.".into());
        }
        if !active(&progress.phase) && progress.phase != "paused" {
            return Err("This copy job has already stopped.".into());
        }
        self.cancel.store(true, Ordering::SeqCst);
        drop(progress);
        self.status()
    }

    pub fn validate_start_request(
        &self,
        volumes: &[Volume],
        destination: &Volume,
        mode: &str,
        scope: Option<&str>,
    ) -> Result<Option<String>, String> {
        let parsed_mode = Mode::parse(mode)?;
        validate_destination(destination, volumes, self.fixture)?;
        let scope = match (parsed_mode, scope) {
            (Mode::LastMoment, Some(path)) => {
                let path = filesystem::normalize(path)?;
                filesystem::identify(&path, volumes)?;
                Some(path)
            }
            (Mode::LastMoment, None) => return Err("Choose a Last Moment path explicitly".into()),
            (_, Some(_)) => return Err("This copy action uses its full marked queue".into()),
            (_, None) => None,
        };
        if self.status()?["running"] == true {
            return Err("A copy pass is already running".into());
        }
        Ok(scope)
    }

    pub fn start(
        self: &Arc<Self>,
        document: Value,
        volumes: Vec<Volume>,
        destination: Volume,
        mode: &str,
        scope: Option<&str>,
    ) -> Result<Value, String> {
        let job_id = hash(format!("{}|{}|{mode}", std::process::id(), now()).as_bytes());
        self.start_with_job(document, volumes, destination, mode, scope, &job_id, None, None)
    }

    pub fn start_with_job(
        self: &Arc<Self>,
        document: Value,
        volumes: Vec<Volume>,
        destination: Volume,
        mode: &str,
        scope: Option<&str>,
        job_id: &str,
        launch: Option<mpsc::Receiver<()>>,
        resume_from: Option<&str>,
    ) -> Result<Value, String> {
        let parsed_mode = Mode::parse(mode)?;
        let scope = self.validate_start_request(&volumes, &destination, mode, scope)?;
        self.start_work(document, volumes, destination, mode, scope.clone(), job_id, launch,
            WorkPlan::Ordinary { mode: parsed_mode, scope, resume_from: resume_from.map(str::to_owned) })
    }

    pub(crate) fn preview_conflict(&self, document: &Value, volumes: &[Volume], destination: &Volume,
        source: &str, name: &str) -> Result<ConflictPlan, String> {
        self.review_conflict(document, volumes, destination, source, name).map(|review| review.plan)
    }

    pub(crate) fn start_conflict_job(self: &Arc<Self>, document: Value, volumes: Vec<Volume>,
        destination: Volume, job_id: &str, launch: mpsc::Receiver<()>, plan: ConflictPlan) -> Result<Value, String> {
        self.start_work(document, volumes, destination, "separate-file", Some(plan.source.clone()),
            job_id, Some(launch), WorkPlan::Separate(plan))
    }

    fn start_work(self: &Arc<Self>, document: Value, volumes: Vec<Volume>, destination: Volume,
        mode: &str, scope: Option<String>, job_id: &str, launch: Option<mpsc::Receiver<()>>,
        plan: WorkPlan) -> Result<Value, String> {
        let mut coordinator = self.worker_handle.lock().map_err(error)?;
        if self.status()?["running"] == true {
            return Err("A copy pass is already running".into());
        }
        if let Some(handle) = coordinator.take() {
            handle
                .join()
                .map_err(|_| "Previous copy coordinator panicked".to_owned())?;
        }
        {
            let mut progress = self.progress.lock().map_err(error)?;
            if active(&progress.phase) {
                return Err("A copy pass is already running".into());
            }
            self.cancel.store(false, Ordering::SeqCst);
            *progress = Progress {
                phase: "planning".into(),
                job_id: Some(job_id.into()),
                mode: Some(mode.into()),
                scope: scope.clone(),
                source_revision: document["revision"].as_u64(),
                destination_id: Some(destination.id.clone()),
                ..Progress::default()
            };
            let (file, path, problem) = self.begin_issue_log(job_id);
            progress.issue_log = path;
            progress.issue_log_problem = problem;
            *self.issue_log.lock().map_err(error)? = file;
        }
        let queue = self.clone();
        #[cfg(test)]
        let barrier = self.worker_barrier.lock().map_err(error)?.take();
        let spawned =
            thread::Builder::new()
                .name("migration-copy".into())
                .spawn(move || {
                    // Shared API admission is journaled while this worker waits.
                    // A lost/failed acknowledgement closes the gate without I/O.
                    if let Some(launch) = launch {
                        if launch.recv().is_err() {
                            queue.finish(Err("Copy launch acknowledgement was not saved; file copying was not started".into()));
                            return;
                        }
                    }
                    #[cfg(test)]
                    if let Some(barrier) = barrier {
                        barrier.wait();
                    }
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        match plan {
                            WorkPlan::Ordinary { mode, scope, resume_from } =>
                                queue.run(&document, &volumes, &destination, mode, scope.as_deref(), resume_from.as_deref()),
                            WorkPlan::Separate(plan) =>
                                queue.run_conflict(&document, &volumes, &destination, &plan),
                        }
                    }))
                    .unwrap_or_else(|_| Err("The copy worker stopped unexpectedly".into()));
                    queue.finish(result);
                });
        match spawned {
            Ok(handle) => *coordinator = Some(handle),
            Err(problem) => {
                self.finish(Err(error(problem)));
                return Err("Could not start the copy worker".into());
            }
        }
        self.status()
    }

    fn review_conflict(&self, document: &Value, volumes: &[Volume], destination: &Volume,
        source: &str, name: &str) -> Result<ReviewedConflict, String> {
        validate_destination(destination, volumes, self.fixture)?;
        let source = filesystem::normalize(source)?;
        if excluded(&source, &self.exclusions) {
            return Err("This file is excluded from migration copying.".into());
        }
        let (volume, original_relative, _) = filesystem::identify(&source, volumes)?;
        validate_relative(&original_relative)?;
        if name.is_empty() || name.contains(['\\','/']) {
            return Err("Enter a new filename in the same destination directory.".into());
        }
        validate_relative(name)?;
        let marks = decisions(document, volumes);
        let by_key = marks.iter().enumerate().map(|(index, mark)| (mark.key.as_str(),index)).collect();
        if nearest(&source, volumes, &by_key).is_none_or(|rank|
            !matches!(marks[rank].status.as_str(), "migrate-now" | "last-moment"))
        {
            return Err("This source file is not marked for migration.".into());
        }
        let (checked, source_guards) = guard_source(&source, volume)?;
        let input = open_read(&checked).map_err(error)?;
        let metadata = regular_file(&input)?;
        check_named_streams(&input)?;
        let source_stamp = stamp(&input, &metadata).ok_or("Could not establish the source identity")?;
        let original = Path::new(&original_relative);
        let parent = original.parent().ok_or("Missing relative parent")?;
        let original_name = original.file_name().ok_or("Choose a regular file")?;
        if original_name.to_string_lossy().to_lowercase() == name.to_lowercase() {
            return Err("The alternate filename must differ from the existing file.".into());
        }
        let (target_dir, destination_guards) = destination_directory_with_policy(
            destination, &parent.to_string_lossy(), self.fixture, false)?;
        let existing = open_read(&target_dir.join(original_name))
            .map_err(|e| format!("The original destination file cannot be reviewed: {e}"))?;
        let existing_meta = regular_file(&existing)?;
        check_named_streams(&existing)?;
        if same_file(&input, &existing) {
            return Err("Source and destination resolve to the same file.".into());
        }
        let existing_stamp = stamp(&existing, &existing_meta).ok_or("Could not establish the existing destination identity")?;
        match fs::symlink_metadata(target_dir.join(name)) {
            Err(problem) if problem.kind() == std::io::ErrorKind::NotFound => {}
            _ => return Err("The alternate filename is already present or unavailable; it was left untouched.".into()),
        }
        let separate_relative = parent.join(name).to_string_lossy().into_owned();
        let fingerprint = hash(serde_json::to_vec(&json!([source,destination.id,original_relative,
            separate_relative,source_stamp,existing_stamp])).map_err(error)?.as_slice());
        Ok(ReviewedConflict { plan:ConflictPlan {source, original_relative, separate_relative,
            name:name.to_owned(),fingerprint}, _source_guards:source_guards,
            _destination_guards:destination_guards, _original:existing })
    }

    fn run_conflict(&self, document: &Value, volumes: &[Volume], destination: &Volume,
        expected: &ConflictPlan) -> Result<(), String> {
        self.check_cancel()?;
        let reviewed = self.review_conflict(document, volumes, destination, &expected.source, &expected.name)?;
        if reviewed.plan.fingerprint != expected.fingerprint {
            return Err("The reviewed source or collision changed before copying.".into());
        }
        {
            let mut progress = self.progress.lock().map_err(error)?;
            progress.phase = "copying".into();
            progress.planned = 1;
            progress.current_path = Some(expected.source.clone());
        }
        let db = self.connect_writer()?;
        let job = Job { rank:0, source:expected.source.clone(), relative:expected.separate_relative.clone(),
            target:expected.separate_relative.to_uppercase(), directory:false };
        match self.copy_one(&db, &job, volumes, destination, ExistingFilePolicy::Refuse)? {
            Outcome::Published(bytes) => {
                let mut progress = self.progress.lock().map_err(error)?;
                progress.copied = 1;
                progress.bytes_copied = bytes;
            }
            _ => return Err("The reviewed alternate file was not published.".into()),
        }
        drop(reviewed);
        Ok(())
    }

    fn finish(&self, result: Result<(), String>) {
        if let Ok(mut state) = self.progress.lock() {
            state.current_path = None;
            match result {
                Ok(()) if self.cancel.load(Ordering::SeqCst) => state.phase = "paused".into(),
                Ok(()) if state.failed == 0 => state.phase = "complete".into(),
                Ok(()) => state.phase = "partial".into(),
                Err(problem) if problem == PAUSED => state.phase = "paused".into(),
                Err(problem) => {
                    state.phase = "failed".into();
                    state.problem = Some(problem);
                }
            }
        }
    }

    /// A policy skip is only a leaf source entry below a marked path: the skip
    /// messages are produced only for the entry itself (ancestor and destination
    /// components get their own failure text), and a skip of the marked path
    /// itself is recorded as a failure.
    fn issue(&self, path: &str, message: impl Into<String>) {
        let mut message = message.into();
        let mut skipped = matches!(message.as_str(), LINK_SKIP | APP_SKIP_PLAN | APP_SKIP_COPY);
        if let Ok(mut progress) = self.progress.lock() {
            if skipped && progress.marked_roots.contains(&path.to_lowercase()) {
                skipped = false;
                message = format!("This marked entry itself is outside the copy scope ({message}); nothing was copied for it.");
            }
            if skipped {
                progress.skipped_by_policy += 1;
            } else {
                progress.failed += 1;
            }
            if progress.issues.len() < ISSUE_LIMIT {
                progress
                    .issues
                    .push(json!({"path":path,"message":message.clone()}));
            }
        }
        self.log_issue(path, if skipped { "skipped" } else { "failed" }, &message);
    }

    /// Creates this pass's own log beside the receipts database. A problem here
    /// is reported in status and never stops the copy.
    fn begin_issue_log(&self, job_id: &str) -> (Option<File>, Option<String>, Option<String>) {
        let Some(folder) = self.database.parent() else {
            return (None, None, Some("No runtime folder for the issue log".into()));
        };
        let tag: String = job_id.chars().filter(char::is_ascii_alphanumeric).take(12).collect();
        let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S");
        let opened = fs::create_dir_all(folder).and_then(|()| {
            for attempt in 0..1000 {
                let suffix = if attempt == 0 { String::new() } else { format!("-{attempt}") };
                let path = folder.join(format!("copy-issues-{stamp}-{tag}{suffix}.jsonl"));
                match OpenOptions::new().write(true).create_new(true).open(&path) {
                    Err(problem) if problem.kind() == std::io::ErrorKind::AlreadyExists => {}
                    other => return other.map(|file| (file, path)),
                }
            }
            Err(std::io::Error::other("Too many issue logs with the same name"))
        });
        match opened {
            Ok((file, path)) => (Some(file), Some(path.to_string_lossy().into_owned()), None),
            Err(problem) => (None, None, Some(format!("Could not create the issue log: {problem}"))),
        }
    }

    fn log_issue(&self, path: &str, kind: &str, reason: &str) {
        let Ok(mut log) = self.issue_log.lock() else { return };
        let Some(file) = log.as_mut() else { return };
        let line = format!("{}\n", json!({"path":path,"kind":kind,"reason":reason,"at":now()}));
        if let Err(problem) = file.write_all(line.as_bytes()) {
            *log = None;
            drop(log);
            if let Ok(mut progress) = self.progress.lock() {
                progress.issue_log_problem = Some(format!("Could not write the issue log: {problem}"));
            }
        }
    }

    fn run(
        &self,
        document: &Value,
        volumes: &[Volume],
        destination: &Volume,
        mode: Mode,
        scope: Option<&str>,
        resume_from: Option<&str>,
    ) -> Result<(), String> {
        let marks = decisions(document, volumes);
        let by_key: std::collections::HashMap<&str, usize> = marks
            .iter()
            .enumerate()
            .map(|(index, mark)| (mark.key.as_str(), index))
            .collect();
        let mut db = self.connect_writer()?;
        let mut auto_new = std::collections::HashSet::new();
        if matches!(mode, Mode::AutoNew) {
            let source_sequence = self.source_sequence();
            let mut was_in_paused_job = db.prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM copy_attempts
                 WHERE destination=?1 AND decision=?2 AND signature=?3 AND job=?4 AND session=?5 AND state='checking')"
            ).map_err(error)?;
            for mark in marks.iter().filter(|mark| mark.status == mode.status()) {
                let included = if let Some(previous_job) = resume_from {
                    let signature = pass_signature(mark, &marks)?;
                    was_in_paused_job.query_row(
                        params![destination.id, mark.key, signature, previous_job, self.session],
                        |row| row.get::<_, bool>(0),
                    ).map_err(error)?
                } else {
                    self.mark_state(Some(&db), document, destination, mark, &marks, source_sequence)?.0 == "pending"
                };
                if included {
                    auto_new.insert(mark.key.as_str());
                }
            }
            drop(was_in_paused_job);
        }
        let allowed = |mark: &Decision| {
            mark.status == mode.status() &&
                (!matches!(mode, Mode::AutoNew) || auto_new.contains(mark.key.as_str()))
        };
        let eligible = marks.iter().filter(|m| {
            allowed(m) && scope.is_none_or(|path| filesystem::under(&m.path, path))
        });
        let impacted = marks.iter().filter(|mark| {
            allowed(mark) && scope.is_none_or(|path| {
                filesystem::under(&mark.path, path) || filesystem::under(path, &mark.path)
            })
        });
        db.pragma_update(None, "synchronous", "FULL").map_err(error)?;
        let started = now();
        let job = self.progress.lock().map_err(error)?.job_id.clone().ok_or("Missing copy job ID")?;
        let tx = db.transaction().map_err(error)?;
        for mark in impacted.clone() {
            let signature = pass_signature(mark, &marks)?;
            tx.execute(
                "INSERT OR REPLACE INTO copy_attempts VALUES(?1,?2,?3,?4,?5,?6,'checking',NULL)",
                params![destination.id, mark.key, signature, self.session, job, started],
            ).map_err(error)?;
            tx.execute(
                "DELETE FROM passes WHERE destination=?1 AND decision=?2 AND decided_at=?3",
                params![destination.id, mark.key, signature],
            ).map_err(error)?;
        }
        tx.commit().map_err(error)?;
        db.pragma_update(None, "synchronous", "NORMAL").map_err(error)?;
        let _fixture_guards = if self.fixture {
            let (_, mut guards) = destination_directory(destination, "", true)?;
            for source in volumes {
                guards.extend(hold_directories(Path::new(&source.root), false)?);
            }
            guards
        } else {
            Vec::new()
        };
        let mut roots = Vec::<String>::new();
        for mark in eligible.clone() {
            if roots.iter().any(|root| filesystem::under(&mark.path, root)) {
                continue;
            }
            roots.retain(|root| !filesystem::under(root, &mark.path));
            roots.push(mark.path.clone());
        }
        if let Some(path) = scope {
            if nearest(path, volumes, &by_key)
                .is_some_and(|rank| allowed(&marks[rank]))
            {
                roots.clear();
                roots.push(path.into());
            }
        }
        if roots.is_empty() {
            return Err(format!(
                "No {} choices are eligible in this scope",
                mode.status()
            ));
        }
        self.progress.lock().map_err(error)?.marked_roots = eligible
            .clone()
            .map(|mark| mark.path.to_lowercase())
            .chain(roots.iter().map(|root| root.to_lowercase()))
            .collect();
        db.execute_batch(
            "CREATE TEMP TABLE pending(source TEXT PRIMARY KEY, done INTEGER DEFAULT 0);
             CREATE INDEX temp.pending_open ON pending(done,source);
             CREATE TEMP TABLE plan(
                source TEXT PRIMARY KEY, relative TEXT, target TEXT, rank INTEGER, directory INTEGER);
             CREATE INDEX temp.plan_target ON plan(target);
             CREATE INDEX temp.plan_order ON plan(rank,target,source);
             CREATE TEMP TABLE blocked(target TEXT PRIMARY KEY);",
        ).map_err(error)?;
        for root in &roots {
            db.execute("INSERT INTO pending(source) VALUES(?1)", [root])
                .map_err(error)?;
        }
        while let Some(path) = db
            .query_row(
                "SELECT source FROM pending WHERE done=0 ORDER BY source LIMIT 1",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(error)?
        {
            self.check_cancel()?;
            let tx = db.transaction().map_err(error)?;
            tx.execute("UPDATE pending SET done=1 WHERE source=?1", [&path])
                .map_err(error)?;
            if let Err(problem) = self.plan_path(&tx, &path, volumes, &marks, &by_key, &allowed) {
                if problem == PAUSED {
                    return Err(problem);
                }
                self.issue(&path, problem);
            }
            tx.commit().map_err(error)?;
        }
        block_conflicts(&db)?;
        let planned = db
            .query_row("SELECT count(*) FROM plan WHERE directory=0", [], |r| {
                r.get::<_, i64>(0)
            })
            .map_err(error)?;
        {
            let mut progress = self.progress.lock().map_err(error)?;
            progress.phase = "copying".into();
            progress.planned = planned as u64;
        }
        if matches!(mode, Mode::All) {
            self.copy_parallel(&db, volumes, destination)?;
        } else {
            let policy = if matches!(mode, Mode::AutoNew) {
                ExistingFilePolicy::ReuseMatchingReceipt
            } else {
                ExistingFilePolicy::CompareBytes
            };
            self.each_job(&db, |job| {
                self.copy_job(&db, &job, volumes, destination, policy);
                Ok(())
            })?;
        }
        self.check_cancel()?;
        let (failed, skips) = {
            let progress = self.progress.lock().map_err(error)?;
            (progress.failed > 0, progress.skipped_by_policy > 0)
        };
        let at = now();
        db.pragma_update(None, "synchronous", "FULL").map_err(error)?;
        let tx = db.transaction().map_err(error)?;
        for mark in impacted {
            let covers_mark = scope.is_none_or(|path| filesystem::under(&mark.path, path));
            let state = if failed || !covers_mark {
                "incomplete"
            } else if skips {
                "policy-gaps"
            } else {
                "checked"
            };
            let signature = pass_signature(mark, &marks)?;
            tx.execute(
                "UPDATE copy_attempts SET state=?5,completed_at=?6
                 WHERE destination=?1 AND decision=?2 AND signature=?3 AND job=?4",
                params![destination.id, mark.key, signature, job, state, at],
            ).map_err(error)?;
            // Keep old readers able to see exact completed passes without allowing a
            // rollback to resurrect a formerly checked scope after an incomplete run.
            tx.execute(
                "DELETE FROM passes WHERE destination=?1 AND decision=?2 AND decided_at=?3",
                params![destination.id, mark.key, signature],
            ).map_err(error)?;
            if state == "checked" {
                tx.execute(
                    "INSERT INTO passes VALUES(?1,?2,?3,?4)",
                    params![destination.id, mark.key, signature, at],
                ).map_err(error)?;
            }
        }
        tx.commit().map_err(error)?;
        Ok(())
    }

    fn each_job(
        &self,
        db: &Connection,
        mut consume: impl FnMut(Job) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut cursor = (-1i64, String::new(), String::new());
        loop {
            self.check_cancel()?;
            let batch = next_jobs(db, &cursor, 32)?;
            let Some(last) = batch.last() else {
                return Ok(());
            };
            cursor = (last.rank, last.target.clone(), last.source.clone());
            for job in batch {
                self.check_cancel()?;
                if is_blocked(db, &job.target)? {
                    self.issue(&job.source, "Multiple selected source paths need the same destination. Resolve the collision before copying.");
                } else {
                    consume(job)?;
                }
            }
        }
    }

    fn copy_parallel(
        &self,
        db: &Connection,
        volumes: &[Volume],
        destination: &Volume,
    ) -> Result<(), String> {
        const WORKERS: usize = 3;
        let connections = (0..WORKERS)
            .map(|_| self.connect())
            .collect::<Result<Vec<_>, _>>()?;
        let (send, receive) = mpsc::sync_channel::<Job>(WORKERS * 2);
        let receive = Arc::new(Mutex::new(receive));
        thread::scope(|scope| {
            for connection in connections {
                let receive = receive.clone();
                scope.spawn(move || loop {
                    let next = {
                        let Ok(receive) = receive.lock() else { return };
                        receive.recv()
                    };
                    let Ok(job) = next else { return };
                    self.copy_job(&connection, &job, volumes, destination, ExistingFilePolicy::CompareBytes);
                });
            }
            drop(receive);
            let result = self.each_job(db, |job| send.send(job).map_err(error));
            if result.is_err() {
                self.cancel.store(true, Ordering::SeqCst);
            }
            drop(send);
            // Scoped workers join on both success and error before a new run is allowed.
            result
        })
    }

    fn plan_path(
        &self,
        db: &Connection,
        path: &str,
        volumes: &[Volume],
        marks: &[Decision],
        by_key: &std::collections::HashMap<&str, usize>,
        allowed: &impl Fn(&Decision) -> bool,
    ) -> Result<(), String> {
        let rank = nearest(path, volumes, by_key)
            .filter(|&rank| allowed(&marks[rank]))
            .ok_or("This path no longer has an eligible decision in the captured scope")?;
        if excluded(path, &self.exclusions) {
            return Err(APP_SKIP_PLAN.into());
        }
        let (volume, relative, _) = filesystem::identify(path, volumes)?;
        validate_relative(&relative)?;
        self.leave_gap_for_waiting_save();
        let (guarded, guards) = guard_source(path, volume)?;
        let metadata = guards
            .last()
            .ok_or("Missing source identity handle")?
            .metadata()
            .map_err(error)?;
        eligible_metadata(&metadata)?;
        if metadata.is_dir() {
            for entry in fs::read_dir(&guarded).map_err(error)? {
                self.check_cancel()?;
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(problem) => {
                        self.issue(path, error(problem));
                        continue;
                    }
                };
                let Some(name) = entry.file_name().into_string().ok() else {
                    self.issue(
                        path,
                        "A child name cannot be represented safely on the destination",
                    );
                    continue;
                };
                let child = guarded.join(name).to_string_lossy().into_owned();
                if nearest(&child, volumes, by_key)
                    .is_some_and(|rank| allowed(&marks[rank]))
                {
                    db.execute("INSERT OR IGNORE INTO pending(source) VALUES(?1)", [&child])
                        .map_err(error)?;
                } else {
                    // Reach explicit eligible roots beyond an intervening override
                    // without enumerating or copying the excluded branch.
                    for mark in marks.iter().filter(|m| {
                        allowed(m) && m.path != child
                            && filesystem::under(&m.path, &child)
                            && filesystem::under(&m.path, &volume.root)
                    }) {
                        db.execute(
                            "INSERT OR IGNORE INTO pending(source) VALUES(?1)",
                            [&mark.path],
                        )
                        .map_err(error)?;
                    }
                }
            }
        }
        if metadata.is_dir() {
            let after = guards
                .last()
                .ok_or("Missing source directory handle")?
                .metadata()
                .map_err(error)?;
            if metadata.modified().ok() != after.modified().ok() {
                return Err("Source directory changed while planning. Run another pass for complete coverage.".into());
            }
        }
        if !relative.is_empty() {
            db.execute(
                "INSERT OR IGNORE INTO plan VALUES(?1,?2,?3,?4,?5)",
                params![
                    path,
                    relative,
                    relative.to_uppercase(),
                    rank as i64,
                    metadata.is_dir()
                ],
            )
            .map_err(error)?;
        }
        Ok(())
    }

    /// Called only where this worker holds no source or destination handle
    /// (the fixture-wide guards in `run` share writes and do not block saves).
    fn leave_gap_for_waiting_save(&self) {
        crate::store::SAVE_SIGNAL
            .wait_until_clear(SAVE_GAP_WAIT, || self.cancel.load(Ordering::SeqCst));
    }

    fn check_cancel(&self) -> Result<(), String> {
        if self.cancel.load(Ordering::SeqCst) {
            Err(PAUSED.into())
        } else {
            Ok(())
        }
    }

    fn copy_job(
        &self, db: &Connection, job: &Job, volumes: &[Volume], destination: &Volume, policy: ExistingFilePolicy,
    ) {
        if let Ok(mut state) = self.progress.lock() {
            state.current_path = Some(job.source.clone());
        }
        self.leave_gap_for_waiting_save();
        let result = self.copy_one(db, job, volumes, destination, policy);
        match result {
            Ok(outcome) => {
                if let Ok(mut state) = self.progress.lock() {
                    match outcome {
                        Outcome::Directory => {}
                        Outcome::ExistingCompared => {
                            state.skipped += 1;
                            state.compared_existing += 1;
                        }
                        Outcome::ExistingReceipt => {
                            state.skipped += 1;
                            state.reused_receipts += 1;
                        }
                        Outcome::Published(bytes) => {
                            state.copied += 1;
                            state.bytes_copied += bytes;
                        }
                    }
                }
            }
            Err(problem) if problem == PAUSED => {}
            Err(problem) => self.issue(&job.source, problem),
        }
    }

    fn copy_one(
        &self,
        db: &Connection,
        job: &Job,
        volumes: &[Volume],
        destination: &Volume,
        policy: ExistingFilePolicy,
    ) -> Result<Outcome, String> {
        let require_empty = policy == ExistingFilePolicy::Refuse;
        self.check_cancel()?;
        if excluded(&job.source, &self.exclusions) {
            return Err(APP_SKIP_COPY.into());
        }
        validate_destination(destination, volumes, self.fixture)?;
        let (volume, _, _) = filesystem::identify(&job.source, volumes)?;
        let (source_path, source_guards) = guard_source(&job.source, volume)?;
        let source_meta = source_guards
            .last()
            .ok_or("Missing source identity handle")?
            .metadata()
            .map_err(error)?;
        eligible_metadata(&source_meta)?;
        if job.directory {
            if !source_meta.is_dir() {
                return Err("Source directory changed type after planning".into());
            }
            let _gate = self.destination_gate.lock().map_err(error)?;
            self.check_cancel()?;
            destination_directory(destination, &job.relative, self.fixture)?;
            return Ok(Outcome::Directory);
        }
        let mut source = open_read(&source_path).map_err(error)?;
        let before = regular_file(&source)?;
        let source_stamp = stamp(&source, &before);
        let zone_label = check_named_streams(&source)?;
        let relative = Path::new(&job.relative);
        let parent = relative
            .parent()
            .ok_or("Missing destination parent")?
            .to_string_lossy();
        let gate = self.destination_gate.lock().map_err(error)?;
        self.check_cancel()?;
        let (target_parent, _target_guards) =
            destination_directory_with_policy(destination, &parent, self.fixture, !require_empty)?;
        let strict_parent = hold_entry(&target_parent, false, true, true)?;
        let name = relative.file_name().ok_or("Missing destination filename")?;
        let target = target_parent.join(name);
        match open_read(&target) {
            Ok(_) if require_empty => return Err("The alternate file already exists. It was not changed.".into()),
            Ok(mut existing) => {
                drop(strict_parent);
                drop(gate);
                let existing_before = regular_file(&existing).map_err(destination_failure)?;
                check_named_streams(&existing)?;
                if same_file(&source, &existing) {
                    return Err("Source and destination resolve to the same file".into());
                }
                let target_stamp = stamp(&existing, &existing_before);
                if let (ExistingFilePolicy::ReuseMatchingReceipt, Some(source_stamp), Some(target_stamp)) =
                    (policy, &source_stamp, &target_stamp)
                {
                    let mut lookup = db.prepare_cached(
                        "SELECT 1 FROM receipts WHERE destination=?1 AND source=?2 AND target=?3
                         AND source_stamp=?4 AND target_stamp=?5"
                    ).map_err(error)?;
                    let cached = lookup.query_row(
                        params![destination.id, job.source, job.target, source_stamp, target_stamp],
                        |_| Ok(()),
                    ).optional().map_err(error)?;
                    if cached.is_some() {
                        return Ok(Outcome::ExistingReceipt);
                    }
                }
                if before.len() != existing_before.len() {
                    return Err(
                        "Destination already contains a different file. It was left intact.".into(),
                    );
                }
                let (source_digest, bytes) = self.transfer(&mut source, None)?;
                let (target_digest, target_bytes) = self.transfer(&mut existing, None)?;
                check_stable(&source, &before, &source_stamp, bytes)?;
                check_stable(&existing, &existing_before, &target_stamp, target_bytes)
                    .map_err(destination_failure)?;
                if source_digest != target_digest {
                    return Err(
                        "Destination already contains a different file. It was left intact.".into(),
                    );
                }
                // A missing receipt is this file's one outcome: a failure, not also "already present".
                remember(db, destination, job, source_stamp, target_stamp, &source_digest)
                    .map_err(|problem| format!(
                        "Existing file verified, but its receipt could not be saved: {problem}"
                    ))?;
                return Ok(Outcome::ExistingCompared);
            }
            Err(problem) if problem.kind() == std::io::ErrorKind::NotFound => {}
            Err(problem) => {
                return Err(format!(
                    "Could not safely inspect the destination: {problem}"
                ))
            }
        }
        // The gate serializes claims by our copy workers. Other processes may
        // still consume space, so short writes remain ordinary copy failures.
        let reserved = self.reserved_destination_bytes.load(Ordering::SeqCst);
        let available = destination_space(destination)?;
        #[cfg(test)]
        let available = available.min(self.destination_capacity_limit.load(Ordering::SeqCst));
        let remaining = available.saturating_sub(reserved);
        if before.len() > remaining {
            return Err(format!(
                "Insufficient destination space for this file: {} bytes needed, {remaining} bytes available after active copies.",
                before.len()
            ));
        }
        self.reserved_destination_bytes.fetch_add(before.len(), Ordering::SeqCst);
        let mut reservation = SpaceReservation {
            total: &self.reserved_destination_bytes,
            remaining: before.len(),
        };
        let mut staged = StagedFile::create(&target_parent)?;
        drop(strict_parent);
        drop(gate);
        let (source_digest, bytes) = self.transfer(
            &mut source, Some((&mut staged.file, &mut reservation))
        )?;
        check_stable(&source, &before, &source_stamp, bytes)?;
        staged.file.seek(SeekFrom::Start(0)).map_err(error)?;
        let (target_digest, target_bytes) = self.transfer(&mut staged.file, None)?;
        if source_digest != target_digest || bytes != target_bytes {
            return Err("Staged copy failed SHA-256 verification".into());
        }
        if let Ok(modified) = before.modified() {
            staged
                .file
                .set_times(fs::FileTimes::new().set_modified(modified))
                .map_err(error)?;
        }
        staged.file.sync_all().map_err(error)?;
        self.check_cancel()?;
        validate_destination(destination, volumes, self.fixture)?;
        {
            let _gate = self.destination_gate.lock().map_err(error)?;
            self.check_cancel()?;
            staged.publish(&target)?;
        }
        if zone_label {
            if let Ok(mut progress) = self.progress.lock() {
                progress.zone_labels_left_behind += 1;
            }
        }
        let target_stamp = staged
            .file
            .metadata()
            .ok()
            .and_then(|m| stamp(&staged.file, &m));
        if let Err(problem) = remember(
            db,
            destination,
            job,
            source_stamp,
            target_stamp,
            &source_digest,
        ) {
            self.issue(
                &job.source,
                format!("File copied and verified, but its receipt could not be saved: {problem}"),
            );
        }
        Ok(Outcome::Published(bytes))
    }

    fn transfer(
        &self,
        input: &mut File,
        mut output: Option<(&mut File, &mut SpaceReservation<'_>)>,
    ) -> Result<(String, u64), String> {
        let mut hasher = Sha256::new();
        let mut bytes = 0u64;
        let mut buffer = vec![0; BUFFER_BYTES];
        loop {
            self.check_cancel()?;
            let count = input.read(&mut buffer).map_err(error)?;
            if count == 0 {
                return Ok((format!("{:x}", hasher.finalize()), bytes));
            }
            if let Some((file, reservation)) = output.as_mut() {
                file.write_all(&buffer[..count]).map_err(error)?;
                reservation.wrote(count as u64);
            }
            hasher.update(&buffer[..count]);
            bytes += count as u64;
        }
    }
}

fn active(phase: &str) -> bool {
    matches!(phase, "planning" | "copying")
}

fn decisions(document: &Value, volumes: &[Volume]) -> Vec<Decision> {
    let mut marks: Vec<_> = document["decisions"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(key, decision)| {
            if decision["noteOnly"] == true {
                return None;
            }
            let (volume_id, relative) = key.split_once('|')?;
            let volume = volumes.iter().find(|volume| volume.id == volume_id)?;
            let fallback = Path::new(&volume.root).join(relative);
            let fallback = filesystem::normalize(fallback.to_str()?).ok()?;
            let path = decision["path"]
                .as_str()
                .and_then(|path| filesystem::normalize(path).ok());
            let valid = path
                .as_deref()
                .and_then(|path| filesystem::locate(path, volumes).ok())
                .is_some_and(|(_, _, expected_key)| expected_key == *key)
                && decision["volumeId"]
                    .as_str()
                    .is_none_or(|id| id == volume_id);
            // A corrupt explicit record still fences inherited copy permission.
            let (path, status) = if valid {
                (
                    path.unwrap_or(fallback),
                    decision["status"].as_str().unwrap_or("attention"),
                )
            } else {
                (fallback, "attention")
            };
            let (_, relative, _) = filesystem::locate(&path, volumes).ok()?;
            Some(Decision {
                key: key.clone(),
                path,
                status: status.into(),
                decided_at: decision["decidedAt"].as_str().map(String::from),
                relative,
            })
        })
        .collect();
    marks.sort_by(|a, b| {
        let date = |mark: &Decision| {
            mark.decided_at
                .as_deref()
                .and_then(|date| chrono::DateTime::parse_from_rfc3339(date).ok())
        };
        date(a).cmp(&date(b)).then_with(|| a.key.cmp(&b.key))
    });
    marks
}

fn nearest(
    path: &str,
    volumes: &[Volume],
    decisions: &std::collections::HashMap<&str, usize>,
) -> Option<usize> {
    let (volume, relative, _) = filesystem::locate(path, volumes).ok()?;
    let mut relative = relative.to_lowercase();
    loop {
        if let Some(rank) = decisions.get(format!("{}|{relative}", volume.id).as_str()) {
            return Some(*rank);
        }
        if relative.is_empty() {
            return None;
        }
        relative.truncate(relative.rfind('\\').unwrap_or(0));
    }
}

/// When `mark` last completed a pass to `destination` under its current pass signature.
/// If the SQLite copy database was lost or rolled back, the durable effect
/// journal still prevents an automatic replay. Admission alone never proves bytes
/// were copied, so an unrepresented authorization is shown as needing recheck.
fn latest_copy_admission<'a>(
    document: &'a Value,
    destination: &Volume,
    mark: &Decision,
) -> Option<(&'a str, &'a str, bool)> {
    ["copyOperations", "reconciledCopyOperations"].into_iter().flat_map(|field| {
        document[field].as_object().into_iter().flat_map(|items| items.values())
    }).filter_map(|receipt| {
        let mode = Mode::parse(receipt["mode"].as_str()?).ok()?;
        let requested = receipt["requestedAt"].as_str()?;
        let scope_time = receipt["autoScopeAt"].as_str().unwrap_or(requested);
        if !matches!(receipt["action"].as_str(), Some("start" | "resume"))
            || receipt["destinationId"] != destination.id
            || mode.status() != mark.status
            || mark.decided_at.as_deref().is_some_and(|decided| decided > scope_time)
            || receipt["scope"].as_str().is_some_and(|scope| {
                !filesystem::under(&mark.path, scope) && !filesystem::under(scope, &mark.path)
            })
        {
            return None;
        }
        Some((
            receipt["intentRevision"].as_u64().unwrap_or(0),
            receipt["jobId"].as_str()?,
            requested,
            matches!(mode, Mode::AutoNew),
        ))
    }).max_by_key(|(revision, _, _, _)| *revision).map(|(_, id, requested, auto)| (id, requested, auto))
}

fn destination_space(destination: &Volume) -> Result<u64, String> {
    let mut available = 0;
    if unsafe { GetDiskFreeSpaceExW(
        wide(Path::new(&destination.root)).as_ptr(),
        &mut available,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
    ) } == 0 {
        return Err(format!("Could not check destination space: {}", std::io::Error::last_os_error()));
    }
    Ok(available)
}

fn target_root_is_present(destination: &Volume, mark: &Decision) -> bool {
    if validate_relative(&mark.relative).is_err() {
        return false;
    }
    let target = Path::new(&destination.root).join(&mark.relative);
    let Ok(source) = fs::symlink_metadata(&mark.path) else { return false; };
    fs::symlink_metadata(target).is_ok_and(|metadata| {
        eligible_metadata(&source).is_ok() && eligible_metadata(&metadata).is_ok() &&
            source.is_dir() == metadata.is_dir() &&
            (source.is_dir() || source.len() == metadata.len())
    })
}

fn completed_at(
    db: Option<&Connection>,
    destination: &Volume,
    mark: &Decision,
    marks: &[Decision],
) -> Result<Option<String>, String> {
    let Some(db) = db else {
        return Ok(None);
    };
    db.query_row(
        "SELECT completed_at FROM passes WHERE destination=?1 AND decision=?2 AND decided_at=?3",
        params![destination.id, mark.key, pass_signature(mark, marks)?],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .map_err(error)
}

fn pass_signature(mark: &Decision, marks: &[Decision]) -> Result<String, String> {
    let prefix = if mark.key.ends_with('|') {
        mark.key.clone()
    } else {
        format!("{}\\", mark.key)
    };
    let mut signature = Sha256::new();
    signature.update(serde_json::to_vec(mark).map_err(error)?);
    for child in marks
        .iter()
        .filter(|candidate| candidate.key != mark.key && candidate.key.starts_with(&prefix))
    {
        signature.update(serde_json::to_vec(child).map_err(error)?);
    }
    Ok(format!("{:x}", signature.finalize()))
}

fn excluded(path: &str, exclusions: &[String]) -> bool {
    let lower = path.to_lowercase();
    exclusions.iter().any(|rule| match rule.strip_suffix('*') {
        Some(prefix) => lower.starts_with(&prefix.to_lowercase()),
        None => filesystem::under(path, rule),
    })
}

fn validate_relative(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Ok(());
    }
    for name in path.split('\\') {
        let stem = name
            .split('.')
            .next()
            .unwrap_or("")
            .trim_end()
            .to_uppercase();
        let reserved_port = ["COM", "LPT"].iter().any(|prefix| {
            stem.strip_prefix(prefix).is_some_and(|suffix| {
                matches!(
                    suffix,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        });
        if name.is_empty()
            || name.ends_with([' ', '.'])
            || matches!(
                stem.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            )
            || reserved_port
            || name.chars().any(|c| c < ' ' || "<>:\"/|?*".contains(c))
        {
            return Err(format!("Unsupported destination filename: {name}"));
        }
    }
    Ok(())
}

pub fn destination(fixture_root: Option<&Path>) -> Volume {
    let root = fixture_root
        .map(|path| path.join("destination"))
        .unwrap_or_else(|| PathBuf::from(r"F:\"));
    let root = root.to_string_lossy().into_owned();
    let result = if fixture_root.is_some() {
        fixture_path(&root)
            .and_then(|_| hold_directories(Path::new(&root), false))
            .and_then(|guards| {
                let file = guards.last().ok_or("Missing fixture destination handle")?;
                let identity =
                    file_id(file).ok_or("Fixture destination needs a stable file identity")?;
                Ok((
                    format!("copy-fixture:{identity}"),
                    "Test destination".into(),
                ))
            })
    } else {
        volume_id(&root)
    };
    match result {
        Ok((id, label)) => Volume {
            root,
            id,
            label,
            available: true,
            problem: None,
        },
        Err(problem) => Volume {
            root: root.clone(),
            id: format!("unavailable-{root}"),
            label: root,
            available: false,
            problem: Some(problem),
        },
    }
}

fn fixture_path(path: &str) -> Result<String, String> {
    filesystem::normalize(path)
}

fn volume_id(root: &str) -> Result<(String, String), String> {
    let name = wide(Path::new(root));
    let mut guid = [0u16; 128];
    let mut label = [0u16; 261];
    let mut serial = 0;
    unsafe {
        if GetVolumeNameForVolumeMountPointW(name.as_ptr(), guid.as_mut_ptr(), guid.len() as u32)
            == 0
            || GetVolumeInformationW(
                guid.as_ptr(),
                label.as_mut_ptr(),
                label.len() as u32,
                &mut serial,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
            ) == 0
        {
            return Err(format!(
                "Destination volume is unavailable: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
    let decode = |value: &[u16]| {
        String::from_utf16_lossy(
            &value[..value.iter().position(|&n| n == 0).unwrap_or(value.len())],
        )
    };
    Ok((format!("{}:{serial:08x}", decode(&guid)), decode(&label)))
}

pub(crate) fn verify_source_volume(volume: &Volume, guards: &[File]) -> Result<(), String> {
    if volume.id == "fixture-volume" {
        return Ok(());
    }
    let root = guards.first().ok_or("Missing source volume handle")?;
    let (expected, _) = volume
        .id
        .rsplit_once(':')
        .ok_or("Invalid source volume identity")?;
    let mut name = [0u16; 128];
    let length = unsafe {
        GetFinalPathNameByHandleW(
            root.as_raw_handle(),
            name.as_mut_ptr(),
            name.len() as u32,
            VOLUME_NAME_GUID | FILE_NAME_OPENED,
        )
    } as usize;
    if length == 0 || length >= name.len() {
        return Err("Could not confirm the opened source volume identity".into());
    }
    let opened = String::from_utf16(&name[..length]).map_err(error)?;
    if !opened
        .trim_end_matches('\\')
        .eq_ignore_ascii_case(expected.trim_end_matches('\\'))
    {
        return Err("The source volume changed while its path was being opened".into());
    }
    Ok(())
}

pub(crate) fn validate_destination(dest: &Volume, sources: &[Volume], fixture: bool) -> Result<(), String> {
    if !dest.available {
        return Err(dest
            .problem
            .clone()
            .unwrap_or_else(|| "Destination is unavailable".into()));
    }
    if fixture {
        fixture_path(&dest.root)?;
        let root = Path::new(&dest.root);
        let parent = root.parent().ok_or("Invalid fixture destination")?;
        if root.file_name().and_then(|s| s.to_str()) != Some("destination")
            || sources.is_empty()
            || sources.iter().any(|source| {
                source.id != "fixture-volume" || Path::new(&source.root) != parent.join("source")
            })
            || destination(Some(parent)).id != dest.id
        {
            return Err(
                "Fixture copying requires the unchanged sibling source and destination".into(),
            );
        }
        return Ok(());
    }
    if !dest.root.eq_ignore_ascii_case(r"F:\") {
        return Err("Choose the configured F: destination".into());
    }
    let (current, _) = volume_id(&dest.root)?;
    let guid = |id: &str| id.rsplit_once(':').map(|(guid, _)| guid.to_lowercase());
    if current != dest.id
        || sources
            .iter()
            .any(|source| guid(&source.id) == guid(&dest.id))
    {
        return Err("Destination changed or points to a source volume. Copy stopped.".into());
    }
    Ok(())
}

fn destination_directory(
    dest: &Volume,
    relative: &str,
    fixture: bool,
) -> Result<(PathBuf, Vec<File>), String> {
    destination_directory_with_policy(dest, relative, fixture, true)
}

fn destination_directory_with_policy(
    dest: &Volume,
    relative: &str,
    fixture: bool,
    create: bool,
) -> Result<(PathBuf, Vec<File>), String> {
    validate_relative(relative)?;
    let root = if fixture {
        PathBuf::from(&dest.root)
    } else {
        let (guid, _) = dest
            .id
            .rsplit_once(':')
            .ok_or("Invalid destination volume identity")?;
        if !guid.starts_with(r"\\?\Volume{") || !guid.ends_with("}\\") {
            return Err("Invalid destination volume identifier".into());
        }
        PathBuf::from(guid)
    };
    let mut guards = hold_directories(&root, false)?;
    if fixture {
        let current = guards
            .last()
            .and_then(file_id)
            .map(|id| format!("copy-fixture:{id}"));
        if current.as_deref() != Some(&dest.id) {
            return Err("The fixture destination directory was replaced".into());
        }
    }
    let mut target = root;
    if !relative.is_empty() {
        for component in relative.split('\\') {
            let _strict_parent = hold_entry(&target, false, true, true)?;
            target.push(component);
            guards.push(hold_directory(&target, create)?);
        }
    }
    Ok((target, guards))
}

fn hold_directories(path: &Path, create: bool) -> Result<Vec<File>, String> {
    let parents: Vec<_> = path.ancestors().take_while(|p| p.has_root()).collect();
    let mut guards = Vec::with_capacity(parents.len());
    let mut previous = None;
    for path in parents.into_iter().rev() {
        let _strict_parent = previous
            .map(|parent| hold_entry(parent, false, true, true))
            .transpose()?;
        guards.push(hold_directory(path, create)?);
        previous = Some(path);
    }
    Ok(guards)
}

pub(crate) fn guard_copy_state_directory(path: &Path) -> Result<Vec<File>, String> {
    if !path.is_absolute() {
        return Err("Copy effect history requires an absolute app data directory.".into());
    }
    hold_directories(path, false)
}

fn hold_directory(path: &Path, create: bool) -> Result<File, String> {
    hold_entry(path, create, true, false)
}

fn guard_source(path: &str, volume: &Volume) -> Result<(PathBuf, Vec<File>), String> {
    let path = PathBuf::from(filesystem::normalize(path)?);
    let parts: Vec<_> = path.ancestors().take_while(|p| p.has_root()).collect();
    let guards = parts
        .into_iter()
        .rev()
        .map(|part| hold_entry_as(part, false, part != path, true, part == path))
        .collect::<Result<Vec<_>, _>>()?;
    verify_source_volume(volume, &guards)?;
    Ok((path, guards))
}

fn hold_entry(path: &Path, create: bool, directory: bool, read_only: bool) -> Result<File, String> {
    hold_entry_as(path, create, directory, read_only, false)
}

/// `leaf` is true only for the source entry being planned or copied. Any other
/// component (a source ancestor or a destination folder) that is a link,
/// reparse point or offline entry is a failure, never a policy skip.
fn hold_entry_as(path: &Path, create: bool, directory: bool, read_only: bool, leaf: bool) -> Result<File, String> {
    // A save renaming into this folder briefly holds it open for writing, which
    // this read-only fence refuses with a sharing violation: retry, bounded.
    let started = std::time::Instant::now();
    let open = || loop {
        let opened = OpenOptions::new()
            // Directory-list (or file-data read) access activates sharing checks.
            // Attribute-only handles do not reliably fence writes and renames.
            .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES)
            .share_mode(if read_only {
                FILE_SHARE_READ
            } else {
                FILE_SHARE_READ | FILE_SHARE_WRITE
            })
            .custom_flags(
                FILE_FLAG_BACKUP_SEMANTICS
                    | FILE_FLAG_OPEN_REPARSE_POINT
                    | FILE_FLAG_OPEN_NO_RECALL,
            )
            .open(path);
        match opened {
            Err(problem) if problem.raw_os_error() == Some(32) && started.elapsed() < GUARD_SHARING_RETRY => {
                thread::sleep(Duration::from_millis(10));
            }
            other => break other,
        }
    };
    let file = match open() {
        Ok(file) => file,
        Err(problem) if create && problem.kind() == std::io::ErrorKind::NotFound => {
            match fs::create_dir(path) {
                Ok(()) => {}
                Err(problem) if problem.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(problem) => return Err(format!("{}: {problem}", path.display())),
            }
            open().map_err(error)?
        }
        Err(problem) => return Err(format!("{}: {problem}", path.display())),
    };
    let metadata = file.metadata().map_err(error)?;
    eligible_metadata(&metadata).map_err(|skip| if leaf { skip } else {
        format!("{}: this folder in the path is a link, reparse point or offline entry; the entry below it was not copied.", path.display())
    })?;
    if directory && !metadata.is_dir() {
        return Err(format!(
            "Path ancestor is not a directory: {}",
            path.display()
        ));
    }
    Ok(file)
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

fn open_read(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .access_mode(FILE_GENERIC_READ)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(
            FILE_FLAG_OPEN_NO_RECALL | FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_SEQUENTIAL_SCAN,
        )
        .open(path)
}

fn eligible_metadata(metadata: &fs::Metadata) -> Result<(), String> {
    use std::os::windows::fs::MetadataExt;
    if filesystem::reparse(metadata)
        || metadata.file_attributes() & (0x1000 | 0x40000 | 0x400000) != 0
    {
        return Err(LINK_SKIP.into());
    }
    Ok(())
}

fn destination_failure(problem: String) -> String {
    if problem == LINK_SKIP {
        "The destination file is a link, reparse path or offline file. It was left intact.".into()
    } else {
        problem
    }
}

fn regular_file(file: &File) -> Result<fs::Metadata, String> {
    let metadata = file.metadata().map_err(error)?;
    eligible_metadata(&metadata)?;
    if !metadata.is_file() {
        return Err("Source or destination is not a regular file".into());
    }
    Ok(metadata)
}

fn file_id(file: &File) -> Option<String> {
    let mut info = FILE_ID_INFO::default();
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    };
    (ok != 0).then(|| {
        format!(
            "{:016x}-{:02x?}",
            info.VolumeSerialNumber, info.FileId.Identifier
        )
    })
}

fn same_file(source: &File, destination: &File) -> bool {
    file_id(source).is_some_and(|source| Some(source) == file_id(destination))
}

fn stamp(file: &File, metadata: &fs::Metadata) -> Option<String> {
    let identity = file_id(file)?;
    let mut info = FILE_BASIC_INFO::default();
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileBasicInfo,
            (&mut info as *mut FILE_BASIC_INFO).cast(),
            std::mem::size_of_val(&info) as u32,
        )
    };
    (ok != 0 && info.ChangeTime != 0).then(|| {
        format!(
            "{identity}|{}|{}|{}|{}",
            metadata.len(),
            info.CreationTime,
            info.LastWriteTime,
            info.ChangeTime
        )
    })
}

fn check_stable(
    file: &File,
    before: &fs::Metadata,
    initial: &Option<String>,
    bytes: u64,
) -> Result<(), String> {
    let after = regular_file(file)?;
    if bytes != before.len()
        || before.len() != after.len()
        || before.modified().ok() != after.modified().ok()
        || *initial != stamp(file, &after)
    {
        return Err("File changed while being read. Copy verification failed.".into());
    }
    Ok(())
}

/// Accepts the unnamed stream plus, at most, the `Zone.Identifier` label that
/// Windows attaches to downloads. Returns whether that label is present. The
/// label is never read or copied; any other named stream is refused.
fn check_named_streams(file: &File) -> Result<bool, String> {
    // The DWORD-aligned buffer holds the unnamed entry and the label entry.
    // A larger stream list fails safely instead of silently dropping data.
    let mut buffer = [0u64; 128];
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileStreamInfo,
            buffer.as_mut_ptr().cast(),
            std::mem::size_of_val(&buffer) as u32,
        )
    };
    if ok == 0 {
        let problem = std::io::Error::last_os_error();
        if matches!(problem.raw_os_error(), Some(1 | 50)) {
            // The filesystem reports that it does not support stream enumeration.
            return Ok(false);
        }
        return Err(format!(
            "Could not establish file stream coverage: {problem}"
        ));
    }
    const REFUSED: &str = "Additional file data streams require separate migration review";
    // FILE_STREAM_INFO: NextEntryOffset, StreamNameLength (bytes), two 8-byte
    // sizes, then the name in UTF-16 at byte 24 of each entry.
    let words = unsafe {
        std::slice::from_raw_parts(buffer.as_ptr().cast::<u16>(), std::mem::size_of_val(&buffer) / 2)
    };
    let (mut unnamed, mut zone, mut offset) = (false, false, 0usize);
    loop {
        if offset % 8 != 0 || offset / 2 + 12 > words.len() {
            return Err(REFUSED.into());
        }
        let next = buffer[offset / 8] as u32 as usize;
        let name_bytes = (buffer[offset / 8] >> 32) as usize;
        let start = offset / 2 + 12;
        let Some(name) = words.get(start..start + name_bytes / 2).filter(|_| name_bytes % 2 == 0) else {
            return Err(REFUSED.into());
        };
        let name = String::from_utf16(name).map_err(|_| REFUSED.to_owned())?;
        if name == "::$DATA" && !unnamed {
            unnamed = true;
        } else if name.eq_ignore_ascii_case(":Zone.Identifier:$DATA") && !zone {
            zone = true;
        } else {
            return Err(REFUSED.into());
        }
        if next == 0 {
            break;
        }
        offset += next;
    }
    if !unnamed {
        return Err(REFUSED.into());
    }
    Ok(zone)
}

struct Job {
    rank: i64,
    source: String,
    relative: String,
    target: String,
    directory: bool,
}

fn next_jobs(
    db: &Connection,
    after: &(i64, String, String),
    workers: usize,
) -> Result<Vec<Job>, String> {
    let mut query = db
        .prepare_cached(
            "SELECT rank,source,relative,target,directory FROM plan
         WHERE (rank,target,source)>(?1,?2,?3) ORDER BY rank,target,source LIMIT ?4",
        )
        .map_err(error)?;
    let jobs = query
        .query_map(params![after.0, after.1, after.2, workers as i64], |row| {
            Ok(Job {
                rank: row.get(0)?,
                source: row.get(1)?,
                relative: row.get(2)?,
                target: row.get(3)?,
                directory: row.get(4)?,
            })
        })
        .map_err(error)?;
    jobs.collect::<Result<Vec<_>, _>>().map_err(error)
}

enum Outcome {
    Directory,
    ExistingCompared,
    ExistingReceipt,
    Published(u64),
}

fn is_blocked(db: &Connection, target: &str) -> Result<bool, String> {
    let mut candidate = target;
    loop {
        let exists = db
            .query_row("SELECT 1 FROM blocked WHERE target=?1", [candidate], |_| {
                Ok(())
            })
            .optional()
            .map_err(error)?
            .is_some();
        if exists {
            return Ok(true);
        }
        let Some((parent, _)) = candidate.rsplit_once('\\') else {
            return Ok(false);
        };
        candidate = parent;
    }
}

fn block_conflicts(db: &Connection) -> Result<(), String> {
    db.execute_batch(
        "INSERT OR IGNORE INTO blocked SELECT target FROM plan GROUP BY target
            HAVING count(*)>1 AND sum(directory=0)>0;
         INSERT OR IGNORE INTO blocked SELECT file.target FROM plan file
            WHERE file.directory=0 AND EXISTS(
              SELECT 1 FROM plan child
              WHERE child.target >= file.target||char(92) AND child.target < file.target||']');",
    )
    .map_err(error)
}

fn remember(
    db: &Connection,
    destination: &Volume,
    job: &Job,
    source: Option<String>,
    target: Option<String>,
    digest: &str,
) -> Result<(), String> {
    if let (Some(source), Some(target)) = (source, target) {
        db.prepare_cached("INSERT OR REPLACE INTO receipts VALUES(?1,?2,?3,?4,?5,?6)")
            .map_err(error)?.execute(params![
                destination.id,
                job.source,
                job.target,
                source,
                target,
                digest
            ],
        )
        .map_err(error)?;
    }
    Ok(())
}

struct StagedFile {
    file: File,
    published: bool,
}

impl StagedFile {
    fn create(parent: &Path) -> Result<Self, String> {
        let mut nonce = [0u8; 24];
        getrandom::fill(&mut nonce).map_err(error)?;
        let path = parent.join(format!(".migration-master-{}.part", hash(&nonce)));
        let file = OpenOptions::new()
            .write(true)
            .access_mode(FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .create_new(true)
            .open(path)
            .map_err(error)?;
        Ok(Self {
            file,
            published: false,
        })
    }

    fn publish(&mut self, target: &Path) -> Result<(), String> {
        // Keep ownership of the staging handle throughout the no-replace rename.
        // The verified destination ancestors remain held while Windows resolves it.
        let text = target.to_str().ok_or("Invalid destination name")?;
        let name = if text.starts_with(r"\\?\") {
            wide(target)
        } else {
            wide(Path::new(&format!(r"\\?\{text}")))
        };
        let header = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
        let byte_count = header + name.len() * 2;
        let mut aligned = vec![0usize; byte_count.div_ceil(std::mem::size_of::<usize>())];
        let info = aligned.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        unsafe {
            (*info).FileNameLength = ((name.len() - 1) * 2) as u32;
            std::ptr::copy_nonoverlapping(
                name.as_ptr(),
                std::ptr::addr_of_mut!((*info).FileName).cast::<u16>(),
                name.len(),
            );
            if SetFileInformationByHandle(
                self.file.as_raw_handle(),
                FileRenameInfo,
                info.cast(),
                byte_count as u32,
            ) == 0
            {
                return Err(format!(
                    "Could not publish without replacing an existing file: {}",
                    std::io::Error::last_os_error()
                ));
            }
        }
        self.published = true;
        Ok(())
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if !self.published {
            let delete = FILE_DISPOSITION_INFO { DeleteFile: true };
            unsafe {
                SetFileInformationByHandle(
                    self.file.as_raw_handle(),
                    FileDispositionInfo,
                    (&delete as *const FILE_DISPOSITION_INFO).cast(),
                    std::mem::size_of_val(&delete) as u32,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::process::CommandExt;
    use std::time::Instant;

    fn fixture() -> (PathBuf, Vec<Volume>, Volume, Arc<CopyQueue>) {
        let root = std::env::temp_dir().join(format!(
            "migration-copy-{}",
            crate::tests::unique_id()
        ));
        fixture_path(&root.to_string_lossy()).unwrap();
        fs::create_dir_all(root.join("source")).unwrap();
        fs::create_dir(root.join("destination")).unwrap();
        let sources = filesystem::volumes(Some(&root.join("source")));
        let target = destination(Some(&root));
        assert!(target.available, "{target:?}");
        let queue = CopyQueue::new(root.join("receipts.sqlite"), Vec::new(), true);
        (root, sources, target, queue)
    }

    fn mark(
        document: &mut Value,
        volumes: &[Volume],
        path: &Path,
        status: &str,
        time: &str,
        note_only: bool,
    ) {
        let path = path.to_string_lossy();
        let (volume, _, key) = filesystem::locate(&path, volumes).unwrap();
        document["decisions"][key] = json!({
            "path":path, "volumeId":volume.id, "status":status, "decidedAt":time, "noteOnly":note_only,
        });
    }

    fn wait(queue: &CopyQueue) -> Value {
        let deadline = Instant::now() + Duration::from_secs(600);
        loop {
            let status = queue.status().unwrap();
            if status["running"] == false {
                return status;
            }
            assert!(Instant::now() < deadline, "{status}");
            thread::sleep(Duration::from_millis(15));
        }
    }

    #[test]
    fn explicit_passes_rehash_existing_bytes_and_auto_can_use_matching_receipts() {
        let (root, volumes, destination, queue) = fixture();
        let ordinary = root.join(r"source\Ordinary");
        let current = ordinary.join("keep.txt");
        let later = root.join(r"source\late.txt");
        fs::create_dir(&ordinary).unwrap();
        fs::write(&current, b"ordinary bytes").unwrap();
        fs::write(&later, b"last moment bytes").unwrap();
        let mut doc = json!({"revision":1,"decisions":{}});
        let marked_at = "2026-11-10T00:00:00Z";
        mark(&mut doc, &volumes, &ordinary, "migrate-now", marked_at, false);
        mark(&mut doc, &volumes, &later, "last-moment", marked_at, false);
        let run = |doc: &Value, mode| {
            queue.start(doc.clone(), volumes.clone(), destination.clone(), mode, None).unwrap();
            let result = wait(&queue);
            assert_eq!(result["phase"], "complete", "{result}");
            result
        };
        run(&doc, "all");
        run(&doc, "last-moment-batch");
        let db = queue.connect().unwrap();
        let digest = |source: &Path| db.query_row(
            "SELECT digest FROM receipts WHERE source=?1", [source.to_str().unwrap()], |row| row.get::<_, String>(0)
        ).unwrap();
        db.execute("UPDATE receipts SET digest='poisoned' WHERE source IN (?1,?2)",
            params![current.to_str().unwrap(), later.to_str().unwrap()]).unwrap();

        mark(&mut doc, &volumes, &current, "migrate-now", marked_at, false);
        let automatic = run(&doc, "auto-new");
        assert_eq!(automatic["reusedReceipts"], 1);
        assert_eq!(automatic["comparedExisting"], 0);
        assert_eq!(digest(&current), "poisoned");

        let manual = run(&doc, "all");
        assert_eq!(manual["comparedExisting"], 1);
        assert_eq!(manual["reusedReceipts"], 0);
        assert_eq!(digest(&current), hash(b"ordinary bytes"));

        let final_pass = run(&doc, "last-moment-batch");
        assert_eq!(final_pass["comparedExisting"], 1);
        assert_eq!(final_pass["reusedReceipts"], 0);
        assert_eq!(digest(&later), hash(b"last moment bytes"));
    }

    #[test]
    fn latest_attempt_and_source_changes_supersede_past_copy_checks() {
        let (root, volumes, destination, queue) = fixture();
        let source_dir = root.join(r"source\Checked");
        let source = source_dir.join("a.txt");
        let target = root.join(r"destination\Checked\a.txt");
        fs::create_dir(&source_dir).unwrap();
        fs::write(&source, b"old").unwrap();
        let audit = crate::audit::Audit::open(root.join("copy-audit.sqlite"), "copy-test".into(), Vec::new()).unwrap();
        audit.set_volumes(volumes.clone()).unwrap();
        queue.attach_audit(audit.clone());
        let mut doc = json!({"revision":1,"decisions":{}});
        mark(&mut doc, &volumes, &source_dir, "migrate-now", "2026-11-10T00:00:00Z", false);
        queue.start(doc.clone(), volumes.clone(), destination.clone(), "ordered", None).unwrap();
        assert_eq!(wait(&queue)["phase"], "complete");
        assert_eq!(queue.snapshot(&doc, &volumes, &destination).unwrap()["migrateNow"][0]["state"], "checked");
        assert_eq!(queue.connect().unwrap().pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0)).unwrap(), "wal");

        fs::write(&source, b"new bytes").unwrap();
        audit.record_watch_change(source.to_str().unwrap(), "modified").unwrap();
        let changed = queue.snapshot(&doc, &volumes, &destination).unwrap();
        assert_eq!(changed["migrateNow"][0]["state"], "recheck-required", "{changed}");
        assert_eq!(changed["pendingMigrateNow"], 1);
        assert_eq!(changed["autoEligibleMigrateNow"], 0);
        queue.start(doc.clone(), volumes.clone(), destination.clone(), "ordered", None).unwrap();
        assert_eq!(wait(&queue)["phase"], "partial");
        assert_eq!(fs::read(&target).unwrap(), b"old");
        let failed = queue.snapshot(&doc, &volumes, &destination).unwrap();
        assert_eq!(failed["migrateNow"][0]["state"], "incomplete", "{failed}");

        let new = root.join(r"source\new.txt");
        fs::write(&new, b"new").unwrap();
        mark(&mut doc, &volumes, &new, "migrate-now", "2026-11-10T00:00:00Z", false);
        assert_eq!(queue.snapshot(&doc, &volumes, &destination).unwrap()["autoEligibleMigrateNow"], 1);
        queue.start(doc.clone(), volumes.clone(), destination.clone(), "auto-new", None).unwrap();
        let job = wait(&queue);
        assert_eq!(job["phase"], "complete", "{job}");
        assert_eq!(job["copied"], 1);
        assert_eq!(fs::read(root.join(r"destination\new.txt")).unwrap(), b"new");
        assert_eq!(fs::read(&target).unwrap(), b"old");
        let final_view = queue.snapshot(&doc, &volumes, &destination).unwrap();
        assert_eq!(final_view["migrateNow"][0]["state"], "incomplete", "{final_view}");
        assert_eq!(final_view["autoEligibleMigrateNow"], 0);
    }

    #[test]
    fn legacy_passes_and_deleted_destinations_require_rechecking() {
        let (root, volumes, destination, queue) = fixture();
        let source = root.join(r"source\a.txt");
        let target = root.join(r"destination\a.txt");
        fs::write(&source, b"old").unwrap();
        let mut doc = json!({"revision":1,"decisions":{}});
        mark(&mut doc, &volumes, &source, "migrate-now", "2026-11-10T00:00:00Z", false);
        let marks = decisions(&doc, &volumes);
        let db = queue.connect().unwrap();
        db.execute("INSERT INTO passes VALUES(?1,?2,?3,?4)",
            params![destination.id, marks[0].key, pass_signature(&marks[0], &marks).unwrap(), now()]).unwrap();
        drop(db);
        let legacy = queue.snapshot(&doc, &volumes, &destination).unwrap();
        assert_eq!(legacy["migrateNow"][0]["state"], "recheck-required", "{legacy}");
        assert_eq!(legacy["autoEligibleMigrateNow"], 0);

        queue.start(doc.clone(), volumes.clone(), destination.clone(), "ordered", None).unwrap();
        assert_eq!(wait(&queue)["phase"], "complete");
        assert_eq!(queue.snapshot(&doc, &volumes, &destination).unwrap()["migrateNow"][0]["state"], "checked");
        let reopened = CopyQueue::new(root.join("receipts.sqlite"), Vec::new(), true);
        assert_eq!(reopened.snapshot(&doc, &volumes, &destination).unwrap()["migrateNow"][0]["state"], "recheck-required");
        fs::remove_file(target).unwrap();
        assert_eq!(queue.snapshot(&doc, &volumes, &destination).unwrap()["migrateNow"][0]["state"], "recheck-required");
    }

    #[test]
    fn durable_copy_admission_prevents_auto_replay_without_the_derived_database() {
        let (root, volumes, destination, queue) = fixture();
        let attempted = root.join(r"source\attempted.txt");
        let fresh = root.join(r"source\fresh.txt");
        let mut doc = json!({"revision":3,"decisions":{},"copyOperations":{
            "prior": {"action":"start","mode":"ordered","destinationId":destination.id,
                      "jobId":"recorded-job","requestedAt":"2026-11-10T01:00:00Z","intentRevision":2}
        }});
        mark(&mut doc, &volumes, &attempted, "migrate-now", "2026-11-10T00:00:00Z", false);
        mark(&mut doc, &volumes, &fresh, "migrate-now", "2026-11-10T02:00:00Z", false);
        assert!(!queue.database.exists());
        let view = queue.snapshot(&doc, &volumes, &destination).unwrap();
        assert_eq!(view["migrateNow"][0]["state"], "recheck-required", "{view}");
        assert_eq!(view["migrateNow"][1]["state"], "pending", "{view}");
        assert_eq!(view["autoEligibleMigrateNow"], 1);
        fs::write(&attempted, b"attempted").unwrap();
        fs::write(&fresh, b"fresh").unwrap();
        queue.start(doc, volumes, destination, "auto-new", None).unwrap();
        assert_eq!(wait(&queue)["phase"], "complete");
        assert!(!root.join(r"destination\attempted.txt").exists());
        assert_eq!(fs::read(root.join(r"destination\fresh.txt")).unwrap(), b"fresh");
    }

    #[test]
    fn insufficient_space_reports_a_gap_without_leaving_a_staged_file() {
        let (root, volumes, destination, queue) = fixture();
        let source = root.join(r"source\copy.txt");
        fs::write(&source, b"eight!!!").unwrap();
        let mut doc = json!({"revision":1,"decisions":{}});
        mark(&mut doc, &volumes, &source, "migrate-now", "2026-11-10T00:00:00Z", false);
        queue.destination_capacity_limit.store(7, Ordering::SeqCst);
        queue.start(doc.clone(), volumes.clone(), destination.clone(), "ordered", None).unwrap();
        let phase = wait(&queue);
        assert_eq!(phase["phase"], "partial", "{phase}");
        assert!(phase["issues"][0]["message"].as_str().unwrap().contains("Insufficient destination space"));
        assert_eq!(fs::read_dir(root.join("destination")).unwrap().count(), 0);
        assert_eq!(queue.reserved_destination_bytes.load(Ordering::SeqCst), 0);
        assert_eq!(queue.snapshot(&doc, &volumes, &destination).unwrap()["migrateNow"][0]["state"], "incomplete");

        queue.destination_capacity_limit.store(u64::MAX, Ordering::SeqCst);
        queue.start(doc, volumes, destination, "ordered", None).unwrap();
        assert_eq!(wait(&queue)["phase"], "complete");
        assert_eq!(fs::read(root.join(r"destination\copy.txt")).unwrap(), b"eight!!!");
    }

    #[test]
    fn a_watcher_gap_or_excluded_descendant_keeps_the_copy_unresolved() {
        let (root, volumes, destination, queue) = fixture();
        let source = root.join(r"source\Project");
        let excluded = source.join("Unwatched");
        fs::create_dir_all(&excluded).unwrap();
        fs::write(excluded.join("data.txt"), b"content").unwrap();
        let audit = crate::audit::Audit::open(root.join("copy-audit.sqlite"), "copy-test".into(), Vec::new()).unwrap();
        audit.set_volumes(volumes.clone()).unwrap();
        queue.attach_audit(audit.clone());
        let mut doc = json!({"revision":1,"decisions":{}});
        mark(&mut doc, &volumes, &source, "migrate-now", "2026-11-10T00:00:00Z", false);

        queue.start(doc.clone(), volumes.clone(), destination.clone(), "ordered", None).unwrap();
        assert_eq!(wait(&queue)["phase"], "complete");
        assert_eq!(queue.snapshot(&doc, &volumes, &destination).unwrap()["migrateNow"][0]["state"], "checked");
        audit.record_watch_gap(&volumes[0].root, "Synthetic missed changes").unwrap();
        assert_eq!(queue.snapshot(&doc, &volumes, &destination).unwrap()["migrateNow"][0]["state"], "recheck-required");
        audit.set_change_log_exclusions(vec![excluded.to_str().unwrap().to_owned()], None);
        queue.start(doc.clone(), volumes.clone(), destination.clone(), "ordered", None).unwrap();
        assert_eq!(wait(&queue)["phase"], "complete");
        let coverage_limited = queue.snapshot(&doc, &volumes, &destination).unwrap();
        assert_eq!(coverage_limited["migrateNow"][0]["state"], "recheck-required", "{coverage_limited}");
        assert_eq!(coverage_limited["autoEligibleMigrateNow"], 0);
    }

    #[test]
    fn last_moment_list_keeps_the_201st_mark_and_batch_excludes_migrate_now() {
        let (root, volumes, destination, queue) = fixture();
        let mut doc = json!({"revision":1,"decisions":{}});
        for i in 0..205 {
            let source = root.join("source").join(format!("late-{i:03}.txt"));
            mark(&mut doc, &volumes, &source, "last-moment", "2026-11-10T00:00:00Z", false);
        }
        let full_view = queue.snapshot(&doc, &volumes, &destination).unwrap();
        assert_eq!(full_view["lastMoment"].as_array().unwrap().len(), 205);
        assert!(full_view["lastMoment"][200]["path"].as_str().unwrap().ends_with("late-200.txt"));
        let mut batch = json!({"revision":2,"decisions":{}});
        for filename in ["late-000.txt", "late-200.txt", "now.txt"] {
            let source = root.join("source").join(filename);
            fs::write(&source, b"copy").unwrap();
            mark(&mut batch, &volumes, &source, if filename == "now.txt" { "migrate-now" } else { "last-moment" },
                "2026-11-10T00:00:00Z", false);
        }
        queue.start(batch.clone(), volumes.clone(), destination.clone(), "last-moment-batch", None).unwrap();
        assert_eq!(wait(&queue)["phase"], "complete");
        assert!(root.join(r"destination\late-000.txt").is_file());
        assert!(root.join(r"destination\late-200.txt").is_file());
        assert!(!root.join(r"destination\now.txt").exists());
        let done = queue.snapshot(&batch, &volumes, &destination).unwrap();
        assert_eq!(done["pendingLastMoment"], 0);
        assert_eq!(done["pendingMigrateNow"], 1);
    }

    #[test]
    fn copies_full_relative_paths_follows_overrides_and_rechecks_existing_content() {
        let (root, volumes, destination, queue) = fixture();
        let source = root.join(r"source\Documents\Projects");
        let target = root.join(r"destination\Documents\Projects");
        let limited = source.join("Later");
        let selected_again = limited.join("Again");
        fs::create_dir_all(&selected_again).unwrap();
        fs::create_dir(source.join("Empty")).unwrap();
        fs::write(source.join("keep.txt"), b"source").unwrap();
        fs::write(source.join("peer.txt"), b"peer").unwrap();
        fs::write(limited.join("only-later.txt"), b"later").unwrap();
        fs::write(selected_again.join("keep-too.txt"), b"again").unwrap();
        let mut doc = json!({"revision":7,"decisions":{}});
        let old = "2026-10-31T00:00:00Z";
        let new = "2026-11-01T00:00:00Z";
        mark(
            &mut doc,
            &volumes,
            &selected_again,
            "migrate-now",
            new,
            false,
        );
        mark(&mut doc, &volumes, &source, "migrate-now", old, false);
        mark(&mut doc, &volumes, &limited, "last-moment", old, false);
        mark(
            &mut doc,
            &volumes,
            &source.join("keep.txt"),
            "erase",
            old,
            true,
        );
        let initial = queue.snapshot(&doc, &volumes, &destination).unwrap();
        assert_eq!(initial["migrateNowCount"], 2);
        assert_eq!(
            initial["migrateNow"][0]["path"],
            source.to_string_lossy().as_ref()
        );
        assert_eq!(initial["pendingMigrateNow"], 2);

        queue
            .start(
                doc.clone(),
                volumes.clone(),
                destination.clone(),
                "all",
                None,
            )
            .unwrap();
        let status = wait(&queue);
        assert_eq!(status["phase"], "complete", "{status}");
        assert_eq!(status["copied"], 3, "{status}");
        assert!(target.join("Empty").is_dir());
        assert!(!target.join(r"Later\only-later.txt").exists());
        assert_eq!(fs::read(target.join("keep.txt")).unwrap(), b"source");
        assert_eq!(fs::read(target.join("peer.txt")).unwrap(), b"peer");
        assert_eq!(
            fs::read(target.join(r"Later\Again\keep-too.txt")).unwrap(),
            b"again"
        );
        let checked = queue.snapshot(&doc, &volumes, &destination).unwrap();
        assert_eq!(checked["pendingMigrateNow"], 0);
        assert_eq!(checked["queueSignature"], initial["queueSignature"]);

        let other = source.join("Other");
        mark(&mut doc, &volumes, &other, "redownload", new, false);
        let changed = queue.snapshot(&doc, &volumes, &destination).unwrap();
        assert_eq!(changed["pendingMigrateNow"], 1);
        assert_ne!(changed["queueSignature"], initial["queueSignature"]);

        queue
            .start(
                doc.clone(),
                volumes.clone(),
                destination.clone(),
                "ordered",
                None,
            )
            .unwrap();
        let status = wait(&queue);
        assert_eq!(status["phase"], "complete", "{status}");
        assert_eq!(status["skipped"], 3, "{status}");
        fs::write(target.join("keep.txt"), b"edited").unwrap();
        queue
            .start(
                doc.clone(),
                volumes.clone(),
                destination.clone(),
                "ordered",
                None,
            )
            .unwrap();
        let status = wait(&queue);
        assert_eq!(status["phase"], "partial", "{status}");
        assert_eq!(status["failed"], 1, "{status}");
        assert_eq!(fs::read(target.join("keep.txt")).unwrap(), b"edited");

        queue
            .start(doc, volumes, destination, "last-moment", limited.to_str())
            .unwrap();
        let status = wait(&queue);
        assert_eq!(status["phase"], "complete", "{status}");
        assert_eq!(status["copied"], 1, "{status}");
        assert_eq!(
            fs::read(target.join(r"Later\only-later.txt")).unwrap(),
            b"later"
        );
    }

    fn junction(link: &Path, target: &Path) {
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            // CREATE_NO_WINDOW: no console window flashes for the helper.
            .creation_flags(0x08000000)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
    }

    fn issue_log_lines(status: &Value) -> Vec<Value> {
        let log = status["issueLog"].as_str().expect("status names the issue log");
        fs::read_to_string(log)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn a_junction_is_counted_as_a_policy_skip_and_written_to_the_pass_log() {
        let (root, volumes, destination, queue) = fixture();
        let source = root.join(r"source\Project");
        fs::create_dir_all(source.join("real")).unwrap();
        fs::write(source.join("keep.txt"), b"keep").unwrap();
        fs::write(source.join(r"real\a.txt"), b"a").unwrap();
        junction(&source.join("linked"), &source.join("real"));
        let mut doc = json!({"revision":1,"decisions":{}});
        mark(&mut doc, &volumes, &source, "migrate-now", "2026-11-10T00:00:00Z", false);
        queue.start(doc, volumes.clone(), destination.clone(), "all", None).unwrap();
        let status = wait(&queue);
        assert_eq!(status["skippedByPolicy"], 1, "{status}");
        assert_eq!(status["failed"], 0, "{status}");
        assert_eq!(status["copied"], 2, "{status}");
        assert_eq!(status["issues"].as_array().unwrap().len(), 1, "{status}");
        assert!(status["issueLogProblem"].is_null(), "{status}");
        assert_eq!(fs::read(root.join(r"destination\Project\keep.txt")).unwrap(), b"keep");
        let lines = issue_log_lines(&status);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0]["path"], source.join("linked").to_string_lossy().as_ref());
        assert_eq!(lines[0]["kind"], "skipped");
        assert!(lines[0]["reason"].as_str().unwrap().contains("Links"), "{lines:?}");
        assert!(chrono::DateTime::parse_from_rfc3339(lines[0]["at"].as_str().unwrap()).is_ok());
        // A second pass after one new file: the junction is a policy skip, not "already present".
        fs::write(source.join("new.txt"), b"new").unwrap();
        let mut doc = json!({"revision":2,"decisions":{}});
        mark(&mut doc, &volumes, &source, "migrate-now", "2026-11-10T00:00:00Z", false);
        queue.start(doc, volumes.clone(), destination.clone(), "all", None).unwrap();
        let again = wait(&queue);
        assert_eq!(again["copied"], 1, "{again}");
        assert_eq!(again["skipped"], 2, "{again}");
        assert_eq!(again["skippedByPolicy"], 1, "{again}");
        assert_eq!(again["failed"], 0, "{again}");
    }

    #[test]
    fn a_junction_inside_a_marked_folder_is_a_reported_skip_not_a_failure() {
        let (root, volumes, destination, queue) = fixture();
        let source = root.join(r"source\Project");
        fs::create_dir_all(source.join("real")).unwrap();
        fs::write(source.join(r"real\a.txt"), b"a").unwrap();
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(source.join("linked"))
            .arg(source.join("real"))
            .creation_flags(0x08000000)
            .status()
            .unwrap();
        assert!(made.success());
        let mut doc = json!({"revision":1,"decisions":{}});
        mark(&mut doc, &volumes, &source, "migrate-now", "2026-11-10T00:00:00Z", false);
        queue.start(doc, volumes, destination, "all", None).unwrap();
        let status = wait(&queue);
        assert_eq!(status["copied"], 1, "{status}");
        assert_eq!(status["failed"], 0, "{status}");
        assert_eq!(status["skippedByPolicy"], 1, "{status}");
    }

    #[test]
    fn policy_skips_finish_the_pass_with_gaps_and_a_failure_leaves_it_incomplete() {
        let (root, volumes, destination, queue) = fixture();
        let source = root.join(r"source\Project");
        fs::create_dir_all(source.join("real")).unwrap();
        fs::write(source.join(r"real\a.txt"), b"a").unwrap();
        junction(&source.join("linked"), &source.join("real"));
        let mut doc = json!({"revision":1,"decisions":{}});
        mark(&mut doc, &volumes, &source, "migrate-now", "2026-11-10T00:00:00Z", false);
        assert_eq!(queue.snapshot(&doc, &volumes, &destination).unwrap()["pendingMigrateNow"], 1);
        queue.start(doc.clone(), volumes.clone(), destination.clone(), "all", None).unwrap();
        let status = wait(&queue);
        assert_eq!(status["phase"], "complete", "{status}");
        assert_eq!(status["skippedByPolicy"], 1, "{status}");
        let snapshot = queue.snapshot(&doc, &volumes, &destination).unwrap();
        assert_eq!(snapshot["pendingMigrateNow"], 1, "{snapshot}");
        assert_eq!(snapshot["autoEligibleMigrateNow"], 0, "{snapshot}");
        assert_eq!(snapshot["migrateNow"][0]["state"], "policy-gaps");
        // A real failure in the same folder still keeps the mark pending.
        fs::write(source.join("b.txt"), b"source").unwrap();
        fs::write(root.join(r"destination\Project\b.txt"), b"different").unwrap();
        mark(&mut doc, &volumes, &source, "migrate-now", "2026-11-10T00:00:01Z", false);
        queue.start(doc.clone(), volumes.clone(), destination.clone(), "all", None).unwrap();
        let status = wait(&queue);
        assert_eq!(status["phase"], "partial", "{status}");
        assert_eq!(status["failed"], 1, "{status}");
        let snapshot = queue.snapshot(&doc, &volumes, &destination).unwrap();
        assert_eq!(snapshot["migrateNow"][0]["state"], "incomplete", "{snapshot}");
    }

    #[test]
    fn a_real_failure_still_counts_as_failed_and_each_pass_keeps_its_own_log() {
        let (root, volumes, destination, queue) = fixture();
        let source = root.join(r"source\Project");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("keep.txt"), b"source").unwrap();
        let mut doc = json!({"revision":1,"decisions":{}});
        mark(&mut doc, &volumes, &source, "migrate-now", "2026-11-10T00:00:00Z", false);
        queue.start(doc.clone(), volumes.clone(), destination.clone(), "all", None).unwrap();
        let first = wait(&queue);
        assert_eq!(first["failed"], 0, "{first}");
        assert_eq!(first["skippedByPolicy"], 0, "{first}");
        assert!(issue_log_lines(&first).is_empty());
        fs::write(root.join(r"destination\Project\keep.txt"), b"edited").unwrap();
        queue.start(doc, volumes, destination, "all", None).unwrap();
        let second = wait(&queue);
        assert_eq!(second["failed"], 1, "{second}");
        assert_eq!(second["skippedByPolicy"], 0, "{second}");
        assert_ne!(second["issueLog"], first["issueLog"]);
        let lines = issue_log_lines(&second);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0]["kind"], "failed");
        assert_eq!(lines[0]["path"], source.join("keep.txt").to_string_lossy().as_ref());
        assert!(lines[0]["reason"].as_str().unwrap().contains("different file"));
        assert!(issue_log_lines(&first).is_empty(), "the first pass's log must stay as it was");
    }

    #[test]
    fn an_unwritable_issue_log_is_reported_in_status() {
        let (root, volumes, destination, _) = fixture();
        fs::write(root.join("blocker"), b"a file where the runtime folder should be").unwrap();
        let queue = CopyQueue::new(root.join(r"blocker\receipts.sqlite"), Vec::new(), true);
        let source = root.join(r"source\Project");
        fs::create_dir_all(&source).unwrap();
        let mut doc = json!({"revision":1,"decisions":{}});
        mark(&mut doc, &volumes, &source, "migrate-now", "2026-11-10T00:00:00Z", false);
        queue.start(doc, volumes, destination, "all", None).unwrap();
        let status = wait(&queue);
        assert!(status["issueLog"].is_null(), "{status}");
        assert!(status["issueLogProblem"].as_str().unwrap().contains("issue log"), "{status}");
    }

    /// Runs one "all" pass over a single mark and returns its status and the
    /// mark's queue state afterwards.
    fn pass_over_one_mark(
        volumes: Vec<Volume>,
        destination: Volume,
        queue: &Arc<CopyQueue>,
        marked: &Path,
    ) -> (Value, Value) {
        let mut doc = json!({"revision":1,"decisions":{}});
        mark(&mut doc, &volumes, marked, "migrate-now", "2026-11-10T00:00:00Z", false);
        queue.start(doc.clone(), volumes.clone(), destination.clone(), "all", None).unwrap();
        let status = wait(queue);
        let snapshot = queue.snapshot(&doc, &volumes, &destination).unwrap();
        (status, snapshot["migrateNow"][0]["state"].clone())
    }

    fn assert_not_checked(status: &Value, state: &Value) {
        assert!(status["failed"].as_u64().unwrap() >= 1, "{status}");
        assert_eq!(status["skippedByPolicy"], 0, "{status}");
        assert_ne!(status["phase"], "complete", "{status}");
        assert_eq!(*state, "incomplete", "{status}");
    }

    #[test]
    fn a_marked_folder_that_is_itself_a_junction_is_a_failure_not_a_skip() {
        let (root, volumes, destination, queue) = fixture();
        let real = root.join(r"source\real");
        fs::create_dir_all(&real).unwrap();
        fs::write(real.join("a.txt"), b"a").unwrap();
        let linked = root.join(r"source\Linked");
        junction(&linked, &real);
        let (status, state) = pass_over_one_mark(volumes, destination, &queue, &linked);
        assert_not_checked(&status, &state);
        let reason = status["issues"][0]["message"].as_str().unwrap();
        assert!(reason.contains("marked entry itself is outside the copy scope"), "{status}");
        let lines = issue_log_lines(&status);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0]["kind"], "failed");
        assert_eq!(fs::read_dir(root.join("destination")).unwrap().count(), 0);
    }

    #[test]
    fn a_marked_folder_reached_through_a_junction_ancestor_is_a_failure_not_a_skip() {
        let (root, volumes, destination, queue) = fixture();
        let real = root.join(r"source\real");
        fs::create_dir_all(real.join("Marked")).unwrap();
        fs::write(real.join(r"Marked\a.txt"), b"a").unwrap();
        junction(&root.join(r"source\Via"), &real);
        let marked = root.join(r"source\Via\Marked");
        let (status, state) = pass_over_one_mark(volumes, destination, &queue, &marked);
        assert_not_checked(&status, &state);
        let reason = status["issues"][0]["message"].as_str().unwrap();
        assert!(reason.contains("folder in the path is a link"), "{status}");
        assert_eq!(fs::read_dir(root.join("destination")).unwrap().count(), 0);
    }

    #[test]
    fn a_marked_offline_file_is_a_failure_not_a_skip() {
        use windows_sys::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_OFFLINE};
        let (root, volumes, destination, queue) = fixture();
        let folder = root.join(r"source\Cloud");
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join("placeholder.bin");
        fs::write(&file, b"bytes").unwrap();
        // The offline attribute can be set without privileges; it is what a
        // cloud-only placeholder reports to this engine.
        assert_ne!(unsafe { SetFileAttributesW(wide(&file).as_ptr(), FILE_ATTRIBUTE_OFFLINE) }, 0);
        let (status, state) = pass_over_one_mark(volumes, destination, &queue, &file);
        assert_not_checked(&status, &state);
        assert!(!root.join(r"destination\Cloud\placeholder.bin").exists());
    }

    #[test]
    fn a_junction_in_the_destination_path_is_a_failure_and_nothing_is_written_through_it() {
        let (root, volumes, destination, queue) = fixture();
        let source = root.join(r"source\Project");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("a.txt"), b"a").unwrap();
        let elsewhere = root.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        junction(&root.join(r"destination\Project"), &elsewhere);
        let (status, state) = pass_over_one_mark(volumes, destination, &queue, &source);
        assert_not_checked(&status, &state);
        assert_eq!(status["copied"], 0, "{status}");
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
    }

    #[test]
    fn a_file_carrying_only_the_mark_of_the_web_is_copied() {
        let (root, volumes, destination, queue) = fixture();
        let source = root.join(r"source\Downloads");
        fs::create_dir_all(&source).unwrap();
        let file = source.join("installer.bin");
        fs::write(&file, b"downloaded bytes").unwrap();
        // The stream every browser download gets on NTFS.
        fs::write(format!("{}:Zone.Identifier", file.display()), b"[ZoneTransfer]\r\nZoneId=3\r\n").unwrap();
        let mut doc = json!({"revision":1,"decisions":{}});
        mark(&mut doc, &volumes, &source, "migrate-now", "2026-11-10T00:00:00Z", false);
        queue.start(doc, volumes, destination, "all", None).unwrap();
        let status = wait(&queue);
        assert_eq!(status["failed"], 0, "{status}");
        assert_eq!(status["phase"], "complete", "{status}");
        assert_eq!(fs::read(root.join(r"destination\Downloads\installer.bin")).unwrap(), b"downloaded bytes");
    }

    fn stream(file: &Path, name: &str) -> PathBuf {
        PathBuf::from(format!("{}:{name}", file.display()))
    }

    fn stream_missing(file: &Path, name: &str) -> bool {
        fs::metadata(stream(file, name)).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    }

    #[test]
    fn the_zone_label_is_left_behind_counted_and_a_second_pass_finds_the_copy_present() {
        let (root, volumes, destination, queue) = fixture();
        let source = root.join(r"source\Downloads");
        fs::create_dir_all(&source).unwrap();
        let file = source.join("setup.exe");
        fs::write(&file, b"installer bytes").unwrap();
        fs::write(stream(&file, "ZONE.IDENTIFIER"), b"[ZoneTransfer]\r\nZoneId=3\r\n").unwrap();
        fs::write(source.join("plain.txt"), b"plain").unwrap();
        let mut doc = json!({"revision":1,"decisions":{}});
        mark(&mut doc, &volumes, &source, "migrate-now", "2026-11-10T00:00:00Z", false);
        queue.start(doc.clone(), volumes.clone(), destination.clone(), "all", None).unwrap();
        let status = wait(&queue);
        assert_eq!(status["phase"], "complete", "{status}");
        assert_eq!((status["copied"].as_u64(), status["zoneLabelsLeftBehind"].as_u64()), (Some(2), Some(1)), "{status}");
        assert_eq!(status["skippedByPolicy"], 0, "{status}");
        assert!(status["issues"].as_array().unwrap().is_empty(), "{status}");
        assert!(status["scopeNotes"].as_str().unwrap().contains("Zone.Identifier"));
        let copy = root.join(r"destination\Downloads\setup.exe");
        assert_eq!(fs::read(&copy).unwrap(), b"installer bytes");
        assert!(stream_missing(&copy, "Zone.Identifier"), "the label must not be copied");
        // The source keeps its label.
        assert_eq!(fs::read(stream(&file, "Zone.Identifier")).unwrap(), b"[ZoneTransfer]\r\nZoneId=3\r\n");

        queue.start(doc.clone(), volumes.clone(), destination.clone(), "all", None).unwrap();
        let again = wait(&queue);
        assert_eq!(again["phase"], "complete", "{again}");
        assert_eq!((again["copied"].as_u64(), again["skipped"].as_u64()), (Some(0), Some(2)), "{again}");
        assert_eq!(again["zoneLabelsLeftBehind"], 0, "{again}");

        // A destination copy that carries its own label is still "already present".
        fs::write(stream(&copy, "Zone.Identifier"), b"[ZoneTransfer]\r\nZoneId=3\r\n").unwrap();
        queue.start(doc, volumes, destination, "all", None).unwrap();
        let labelled = wait(&queue);
        assert_eq!(labelled["phase"], "complete", "{labelled}");
        assert_eq!((labelled["failed"].as_u64(), labelled["skipped"].as_u64()), (Some(0), Some(2)), "{labelled}");
        assert_eq!(fs::read(&copy).unwrap(), b"installer bytes");
    }

    #[test]
    fn any_other_named_stream_is_still_refused_with_or_without_the_zone_label() {
        let (root, volumes, destination, queue) = fixture();
        let source = root.join(r"source\Streams");
        fs::create_dir_all(&source).unwrap();
        let both = source.join("both.bin");
        fs::write(&both, b"both").unwrap();
        fs::write(stream(&both, "Zone.Identifier"), b"[ZoneTransfer]\r\nZoneId=3\r\n").unwrap();
        fs::write(stream(&both, "SmartScreen"), b"anaheim").unwrap();
        let other = source.join("other.bin");
        fs::write(&other, b"other").unwrap();
        fs::write(stream(&other, "Notes"), b"extra data").unwrap();
        let mut doc = json!({"revision":1,"decisions":{}});
        mark(&mut doc, &volumes, &source, "migrate-now", "2026-11-10T00:00:00Z", false);
        queue.start(doc, volumes, destination, "all", None).unwrap();
        let status = wait(&queue);
        assert_eq!(status["phase"], "partial", "{status}");
        assert_eq!((status["failed"].as_u64(), status["copied"].as_u64()), (Some(2), Some(0)), "{status}");
        assert_eq!(status["zoneLabelsLeftBehind"], 0, "{status}");
        for issue in status["issues"].as_array().unwrap() {
            assert!(issue["message"].as_str().unwrap().contains("Additional file data streams"), "{status}");
        }
        assert!(!root.join(r"destination\Streams\both.bin").exists());
        assert!(!root.join(r"destination\Streams\other.bin").exists());
    }

    /// A journal in the source folder above `f.txt`, as in fixture mode and
    /// as for any copy below the real journal's folder.
    fn journal_above_a_source_file() -> (PathBuf, Vec<Volume>, PathBuf, crate::store::Store) {
        let (root, volumes, _, _) = fixture();
        let folder = root.join("source");
        let file = folder.join("f.txt");
        fs::write(&file, b"f").unwrap();
        let journal = folder.join("data.json");
        let store = crate::store::Store::open(journal.clone(), &volumes[0].root).unwrap();
        (file, volumes, journal, store)
    }

    fn saved_on_disk(journal: &Path) -> Value {
        let doc: Value = serde_json::from_slice(&fs::read(journal).unwrap()).unwrap();
        crate::store::validate(&doc).unwrap();
        doc
    }

    #[test]
    fn a_journal_save_waits_for_source_guards_on_its_folder_and_then_succeeds() {
        let (file, volumes, journal, mut store) = journal_above_a_source_file();
        let guards = guard_source(&file.to_string_lossy(), &volumes[0]).unwrap();
        let release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(1200));
            drop(guards);
        });
        let mut candidate = store.doc.clone();
        candidate["savedWhileCopying"] = json!("kept");
        let started = Instant::now();
        let saved = store.commit(candidate).unwrap();
        release.join().unwrap();
        assert!(started.elapsed() >= Duration::from_millis(1000), "the save had to wait for the fence");
        assert_eq!(saved["savedWhileCopying"], "kept");
        assert_eq!(saved_on_disk(&journal), saved);
    }

    #[test]
    fn a_journal_save_gives_up_at_its_deadline_without_changing_the_journal() {
        let (file, volumes, journal, mut store) = journal_above_a_source_file();
        let before = fs::read(&journal).unwrap();
        let doc = store.doc.clone();
        let guards = guard_source(&file.to_string_lossy(), &volumes[0]).unwrap();
        let mut candidate = doc.clone();
        candidate["savedWhileCopying"] = json!("not yet");
        let failed = store.commit(candidate.clone()).unwrap_err();
        drop(guards);
        assert!(failed.starts_with("Save failed: "), "{failed}");
        assert!(failed.contains("os error 32"), "{failed}");
        assert!(failed.contains("holding this folder open"), "{failed}");
        assert!(failed.contains("save can be retried"), "{failed}");
        assert!(failed.contains("Pending data retained at"), "{failed}");
        assert_eq!(store.doc, doc);
        assert_eq!(fs::read(&journal).unwrap(), before);
        saved_on_disk(&journal);
        let saved = store.commit(candidate).unwrap();
        assert_eq!(saved["savedWhileCopying"], "not yet");
        assert_eq!(saved_on_disk(&journal), saved);
    }

    #[test]
    fn a_source_guard_waits_briefly_for_a_folder_held_open_for_adding_a_file() {
        use windows_sys::Win32::Storage::FileSystem::FILE_ADD_FILE;
        let (file, volumes, _, _store) = journal_above_a_source_file();
        // What MoveFileEx opens on the target folder for the journal's rename.
        let add = || {
            OpenOptions::new()
                .access_mode(FILE_ADD_FILE)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
                .open(file.parent().unwrap())
                .unwrap()
        };
        let writer = add();
        let release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            drop(writer);
        });
        guard_source(&file.to_string_lossy(), &volumes[0]).unwrap();
        release.join().unwrap();

        let writer = add();
        let started = Instant::now();
        let failed = guard_source(&file.to_string_lossy(), &volumes[0]).map(|_| ()).unwrap_err();
        drop(writer);
        assert!(failed.contains("os error 32"), "{failed}");
        assert!(started.elapsed() >= GUARD_SHARING_RETRY, "the retry is bounded, not skipped");
    }

    #[test]
    fn a_copy_pass_and_frequent_journal_saves_in_the_folder_above_do_not_fail_each_other() {
        let (root, volumes, destination, queue) = fixture();
        let source = root.join(r"source\Project");
        fs::create_dir_all(&source).unwrap();
        for index in 0..300 {
            fs::write(source.join(format!("file-{index:03}.txt")), format!("bytes {index}")).unwrap();
        }
        let journal = root.join(r"source\data.json");
        let mut store = crate::store::Store::open(journal.clone(), &volumes[0].root).unwrap();
        let mut doc = json!({"revision":1,"decisions":{}});
        mark(&mut doc, &volumes, &source, "migrate-now", "2026-11-10T00:00:00Z", false);
        queue.start(doc, volumes, destination, "all", None).unwrap();
        let (mut saves, mut last) = (0u64, Value::Null);
        while queue.status().unwrap()["running"] == true || saves == 0 {
            let mut candidate = store.doc.clone();
            candidate["saveCounter"] = json!(saves);
            last = store.commit(candidate).unwrap_or_else(|e| panic!("save {saves} failed: {e}"));
            saves += 1;
            thread::sleep(Duration::from_millis(3));
        }
        let status = wait(&queue);
        assert_eq!(status["failed"], 0, "{status}");
        assert_eq!(status["phase"], "complete", "{status}");
        assert_eq!(status["copied"], 300, "{status}");
        assert!(saves > 1, "{saves}");
        assert_eq!(saved_on_disk(&journal), last);
        assert_eq!(fs::read(root.join(r"destination\Project\file-299.txt")).unwrap(), b"bytes 299");
    }

    #[test]
    fn preflight_blocks_exact_file_and_ancestor_collisions() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            r"CREATE TABLE plan(source TEXT, target TEXT, directory INTEGER);
             CREATE TABLE blocked(target TEXT PRIMARY KEY);
             INSERT INTO plan VALUES
                ('C:\Same.txt','SAME.TXT',0), ('E:\same.txt','SAME.TXT',0),
                ('C:\Tree','TREE',0), ('E:\Tree\Child','TREE\CHILD',0),
                ('C:\Shared','SHARED',1), ('E:\Shared','SHARED',1);",
        )
        .unwrap();
        block_conflicts(&db).unwrap();
        for target in ["SAME.TXT", "TREE", r"TREE\CHILD"] {
            assert!(is_blocked(&db, target).unwrap(), "{target}");
        }
        assert!(!is_blocked(&db, "SHARED").unwrap());
        assert!(!is_blocked(&db, "TREE2").unwrap());
    }

    #[test]
    fn no_replace_publish_keeps_racing_destination_and_cleans_owned_temp() {
        let (root, _, _, _) = fixture();
        let parent = root.join("destination");
        let _guard = hold_directory(&parent, false).unwrap();
        let mut stage = StagedFile::create(&parent).unwrap();
        stage.file.write_all(b"staged").unwrap();
        fs::write(parent.join("raced.txt"), b"existing").unwrap();
        assert!(stage.publish(&parent.join("raced.txt")).is_err());
        drop(stage);
        assert_eq!(fs::read(parent.join("raced.txt")).unwrap(), b"existing");
        assert_eq!(fs::read_dir(&parent).unwrap().count(), 1);
    }

    #[test]
    fn changed_destination_identity_refuses_start() {
        let (root, volumes, destination, queue) = fixture();
        let path = root.join("destination");
        fs::rename(&path, root.join("old-destination")).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(queue
            .start(
                json!({"decisions":{}}),
                volumes,
                destination,
                "ordered",
                None
            )
            .is_err());
        assert_eq!(fs::read_dir(&path).unwrap().count(), 0);
    }

    #[test]
    fn volume_guid_paths_publish_inside_the_same_fixture() {
        let (root, _, _, _) = fixture();
        let drive = root.ancestors().last().and_then(Path::to_str).unwrap();
        let (id, label) = volume_id(drive).unwrap();
        let (guid, _) = id.rsplit_once(':').unwrap();
        let parent = root.join("destination");
        let pinned = Path::new(guid).join(&parent.to_string_lossy()[3..]);
        let guards = hold_directories(&pinned, false).unwrap();
        verify_source_volume(
            &Volume {
                root: drive.into(),
                id,
                label,
                available: true,
                problem: None,
            },
            &guards,
        )
        .unwrap();
        let mut stage = StagedFile::create(&pinned).unwrap();
        stage.file.write_all(b"pinned").unwrap();
        stage.publish(&pinned.join("guid.txt")).unwrap();
        drop(stage);
        assert_eq!(fs::read(parent.join("guid.txt")).unwrap(), b"pinned");
    }

    #[test]
    fn open_destination_ancestor_cannot_be_renamed() {
        let (root, _, _, _) = fixture();
        let path = root.join("destination");
        let renamed = root.join("renamed-destination");
        let guard = hold_directory(&path, false).unwrap();
        assert!(fs::rename(&path, &renamed).is_err());
        drop(guard);
        fs::rename(&path, &renamed).unwrap();
    }
}
