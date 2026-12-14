use crate::{filesystem, store::error, AppState, Shared};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::Path,
    sync::{atomic::Ordering, Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Default)]
pub struct Cache(
    Mutex<Option<Arc<Inventory>>>,
    Mutex<Option<Offered>>,
    Mutex<Option<BranchRefresh>>,
);

/// The question last offered for a scope. It keeps being offered until it is answered,
/// skipped, split or becomes invalid; a branch that finishes later queues behind it.
#[derive(Clone)]
struct Offered {
    scope: String,
    /// The finished branch it was asked from while the inventory ran, if any.
    branch: Option<String>,
    path: String,
}

struct BranchRefresh {
    scope: String,
    scan: String,
    attempted_at: Instant,
}

struct Inventory {
    scope: String,
    stamp: String,
    observed_after: String,
    directories: Vec<Directory>,
    // The same visible question is polled repeatedly. Retain only the most recent short slate.
    ready: Mutex<Option<CachedSlate>>,
    gaps: usize,
    skipped_generated: usize,
    /// `index::change_version` of the scope when this snapshot was read.
    version: i64,
    loaded: Instant,

}

/// A snapshot whose scope has since changed somewhere deeper is reused for this long:
/// rebuilding a drive-sized tree on every change would keep the app busy. The folder a
/// question is about is checked on its own every time.
const INVENTORY_REUSE: Duration = Duration::from_secs(300);

/// The folder whose change version stands for a question: the folder itself, or a
/// file's parent folder.
fn anchor<'a>(path: &'a str, kind: &str) -> &'a str {
    if kind == "folder" { path } else { Path::new(path).parent().and_then(Path::to_str).unwrap_or(path) }
}

struct Directory {
    path: String,
    files: u64,
    leaves: u64,
    bytes: u64,
    readable: bool,
    gap_below: bool,
    reusable: bool,
    protected: bool,
    parent_id: Option<usize>,
    children: Vec<usize>,
}

fn parent(path: &str) -> Option<String> {
    Some(Path::new(path).parent()?.to_str()?.to_lowercase())
}

fn basename(path: &str) -> &str {
    path.rsplit('\\').next().unwrap_or(path)
}

fn reusable_name(path: &str) -> bool {
    matches!(
        basename(path).to_ascii_lowercase().as_str(),
        "node_modules"
            | ".npm-cache"
            | ".pnpm-store"
            | "__pycache__"
            | ".pytest_cache"
            | ".ruff_cache"
    )
}

fn protected_name(path: &str) -> bool {
    matches!(
        basename(path).to_ascii_lowercase().as_str(),
        "patches" | "local-patches" | "vendor-patches" | "local-edits" | "secrets" | "credentials"
    )
}

fn prefixes<'a>(paths: impl Iterator<Item = &'a String>) -> HashSet<String> {
    let mut result = HashSet::new();
    for path in paths {
        let mut current = parent(path);
        while let Some(path) = current {
            current = parent(&path);
            if !result.insert(path) {
                break;
            }
        }
    }
    result
}

impl Inventory {
    fn load(s: &AppState, scope: &str, scan: &Value, stamp: &str) -> Result<Self, String> {
        let db = s.index.connect()?;
        let db = db.unchecked_transaction().map_err(error)?;
        let current: String = db
            .query_row("SELECT value FROM meta WHERE key='scan'", [], |r| r.get(0))
            .map_err(error)?;
        let current: Value = serde_json::from_str(&current).map_err(error)?;
        let version = crate::index::change_version(&db, scope)?;
        let mut pass_started = scan["startedAt"].as_str().unwrap_or("").to_owned();
        let observed_after = if is_early_stamp(stamp) {
            early_basis(&db, scope, &current)?.filter(|basis| basis.stamp == stamp)
                .map(|basis| basis.observed_after)
        } else if let Some(basis) = s.index.scope_basis(&db, scope)?.filter(|basis| basis.finished == stamp) {
            pass_started = basis.started;
            Some(stamp.to_owned())
        } else {
            None
        }.ok_or("The inventory changed while preparing the interview. Refresh to continue.")?;
        let (low, high) = subtree_range(scope);
        let mut query = db
            .prepare(
                "SELECT q.path, coalesce(d.files,0), coalesce(d.bytes,0),
                    q.state='done' AND d.signature IS NOT NULL AND d.problem IS NULL,
                    q.state='skipped'
             FROM queue q LEFT JOIN directories d ON d.path=q.path
             WHERE q.path=?1 OR (q.path>=?2 AND q.path<?3)
             ORDER BY length(q.path), q.path COLLATE NOCASE",
            )
            .map_err(error)?;
        let rows = query
            .query_map(params![scope, low, high], |r| {
                let path: String = r.get(0)?;
                let readable: bool = r.get(3)?;
                Ok((Directory {
                    reusable: reusable_name(&path),
                    path,
                    files: crate::index::nonnegative(r.get(1)?, 1)?,
                    leaves: 0,
                    bytes: crate::index::nonnegative(r.get(2)?, 2)?,
                    readable,
                    gap_below: !readable,
                    protected: false,
                    parent_id: None,
                    children: Vec::new(),
                }, r.get::<_, bool>(4)?))
            })
            .map_err(error)?;
        // A resumed inventory can have older observations beneath a newly skipped root.
        // Keep those observations in storage but exclude them from this interview.
        let mut hidden = HashSet::new();
        let mut directories = Vec::new();
        let mut skipped_generated = 0;
        for row in rows {
            let (directory, skipped) = row.map_err(error)?;
            let beneath_skip = parent(&directory.path).is_some_and(|path| hidden.contains(&path));
            if beneath_skip || skipped {
                hidden.insert(directory.path.to_lowercase());
            }
            if !beneath_skip {
                directories.push(directory);
                skipped_generated += usize::from(skipped);
            }
        }
        let ids: HashMap<_, _> = directories
            .iter()
            .enumerate()
            .map(|(id, directory)| (directory.path.to_lowercase(), id))
            .collect();
        if directories
            .first()
            .is_none_or(|d| !d.path.eq_ignore_ascii_case(scope))
        {
            return Err(
                "The scope was not reached by the completed inventory. Scan this folder.".into(),
            );
        }
        let mut gap_paths: HashSet<String> = directories
            .iter()
            .filter(|directory| !directory.readable)
            .map(|directory| directory.path.to_lowercase())
            .collect();
        let mut gaps = db
            .prepare(
                // A folder that is gone has left the inventoried tree: its parent's
                // listing, which is part of the tree, already shows the absence.
                "SELECT path FROM directories WHERE problem IS NOT NULL AND problem<>?4
             AND observed_at>=?1 AND path>=?2 AND path<?3",
            )
            .map_err(error)?;
        for row in gaps
            .query_map(
                params![pass_started, low, high, crate::index::MISSING],
                |row| row.get::<_, String>(0),
            )
            .map_err(error)?
        {
            gap_paths.insert(row.map_err(error)?.to_lowercase());
        }
        let ancestors = prefixes(gap_paths.iter());
        let mut inside_cache = vec![false; directories.len()];
        for (id, dir) in directories.iter_mut().enumerate() {
            let key = dir.path.to_lowercase();
            dir.gap_below |= ancestors.contains(&key) || gap_paths.contains(&key);
            dir.parent_id = parent(&dir.path).and_then(|path| ids.get(&path).copied());
            if id > 0 && dir.parent_id.is_none() {
                // A branch may have disappeared during enumeration. Its rows do not establish coverage.
                dir.readable = false;
                dir.gap_below = true;
                gap_paths.insert(key);
            }
            let parent_cache = dir.parent_id.is_some_and(|id| inside_cache[id]);
            dir.protected = parent_cache && protected_name(&dir.path);
            inside_cache[id] = parent_cache || dir.reusable;
        }
        for id in (0..directories.len()).rev() {
            let dir = &mut directories[id];
            if dir.readable {
                dir.leaves = dir.leaves.saturating_add(dir.files);
            } else {
                dir.bytes = 0;
            }
            let leaves = dir.leaves;
            let bytes = dir.bytes;
            let gap = dir.gap_below;
            if let Some(parent) = dir.parent_id {
                let owner = &mut directories[parent];
                owner.leaves = owner.leaves.saturating_add(leaves);
                owner.bytes = owner.bytes.saturating_add(bytes);
                owner.gap_below |= gap;
                owner.children.push(id);
            }
        }
        Ok(Self {
            scope: scope.to_string(),
            stamp: stamp.to_string(),
            observed_after,
            directories,
            ready: Mutex::new(None),
            gaps: gap_paths.len(),
            skipped_generated,
            version,
            loaded: Instant::now(),
        })
    }
}

/// The evidence stamp AI questions are prepared from: the finished pass and the
/// scope's own listing. Changes deeper inside are covered by each candidate's frozen
/// source evidence, so a busy drive does not void every prepared question.
pub(crate) fn scope_stamp(s: &AppState, scope: &str, finished: &str) -> String {
    format!("scope:{finished}|{}", s.index.signature(scope).unwrap_or_default())
}

/// The scope's snapshot for `stamp`, read again when the scope changed and the
/// cached one is older than `INVENTORY_REUSE`, or at once with `force`.
fn inventory_for(s: &AppState, scope: &str, scan: &Value, stamp: &str, force: bool) -> Result<Arc<Inventory>, String> {
    let version = crate::index::change_version(&s.index.connect()?, scope)?;
    let mut cache = s.assistance.0.lock().map_err(error)?;
    if cache.as_ref().is_none_or(|cached| cached.stamp != stamp || cached.scope != scope
        || (cached.version != version && (force || cached.loaded.elapsed() >= INVENTORY_REUSE))) {
        *cache = Some(Arc::new(Inventory::load(s, scope, scan, stamp)?));
    }
    cache.as_ref().cloned().ok_or("Inventory snapshot unavailable".into())
}

struct CachedSlate {
    revision: u64,
    prefer: Option<String>,
    limit: usize,
    questions: Vec<Question>,
}

/// Questions whose branch has nothing waiting to be read, and how many were passed
/// over because a re-read is still due there.
fn pick_ready(s: &AppState, doc: &Value, inventory: &Inventory, limit: usize, prefer: Option<&str>)
    -> Result<(Vec<Question>, usize, usize), String> {
    let db = s.index.connect()?;
    // Manual assertions depend on live evidence even without a journal edit.
    let cacheable = doc["revision"].is_u64() && !doc["decisions"].as_object().into_iter().flat_map(|d| d.values())
        .any(|d| matches!(d["status"].as_str(), Some("on-external" | "manual-confirmed")))
        && !s.index.branch_busy(&db, &inventory.scope)?;
    let revision = doc["revision"].as_u64().unwrap_or(0);
    if cacheable {
        if let Some(hit) = inventory.ready.lock().map_err(error)?.as_ref() {
            if hit.revision == revision && hit.limit == limit && hit.prefer.as_deref() == prefer {
                return Ok((hit.questions.clone(), 0, 0));
            }
        }
    }
    let result = pick_question_skipping(s, doc, inventory, limit, prefer, &mut |folder| s.index.branch_busy(&db, folder))?;
    if cacheable && result.1 == 0 && result.2 == 0 && !result.0.is_empty() {
        *inventory.ready.lock().map_err(error)? = Some(CachedSlate {
            revision, prefer: prefer.map(str::to_owned), limit, questions: result.0.clone(),
        });
    }
    Ok(result)
}

/// Check waiting work and subtree versions against one database snapshot. Changes to
/// siblings leave the question stable. A change anywhere it covers invalidates it.
fn current_versions(s: &AppState, inventory: &Inventory, questions: &[Question]) -> Result<Option<Vec<i64>>, String> {
    let db = s.index.connect()?;
    let snapshot = db.unchecked_transaction().map_err(error)?;
    if questions.is_empty() && crate::index::change_version(&snapshot, &inventory.scope)? > inventory.version {
        return Ok(None);
    }
    let mut versions = Vec::with_capacity(questions.len());
    for question in questions {
        let folder = anchor(&question.path, question.kind);
        let version = crate::index::change_version(&snapshot, folder)?;
        if version > inventory.version || s.index.branch_busy(&snapshot, folder)? {
            return Ok(None);
        }
        versions.push(version);
    }
    Ok(Some(versions))
}

const EARLY_DIRECTORY_LIMIT: usize = 256;
const EARLY_FILE_LIMIT: u64 = 25_000;
const AUTO_REFRESH_ENTRY_LIMIT: usize = 2_000;
const AUTO_REFRESH_ATTEMPT_LIMIT: usize = 4;
const BRANCH_SEARCH_LIMIT: usize = 128;

fn subtree_range(scope: &str) -> (String, String) {
    let scope = scope.trim_end_matches('\\');
    (format!("{scope}\\"), format!("{scope}]"))
}

fn scan_contains(scan: &Value, scope: &str) -> bool {
    scan["roots"].as_array().into_iter().flatten().filter_map(Value::as_str)
        .any(|root| filesystem::under(scope, root))
}

struct EarlyBasis {
    stamp: String,
    observed_after: String,
}

pub(crate) fn is_early_stamp(stamp: &str) -> bool { stamp.starts_with("branch:") }

fn early_basis(db: &Connection, path: &str, scan: &Value) -> Result<Option<EarlyBasis>, String> {
    let Some(started) = scan["startedAt"].as_str() else { return Ok(None) };
    if !matches!(scan["status"].as_str(), Some("running" | "paused" | "complete"))
        || !scan_contains(scan, path)
    {
        return Ok(None);
    }
    let mut ancestor = parent(path);
    while let Some(candidate) = ancestor {
        let skipped = db.query_row("SELECT EXISTS(SELECT 1 FROM queue WHERE path=?1 AND state='skipped')",
            [&candidate], |row| row.get::<_, bool>(0)).map_err(error)?;
        if skipped { return Ok(None); }
        ancestor = parent(&candidate);
    }
    let (low, high) = subtree_range(path);
    let mut rows = db.prepare(
        "SELECT q.path, q.state, d.signature, d.problem, d.observed_at, d.files, h.generation
         FROM queue q LEFT JOIN directories d ON d.path=q.path
         LEFT JOIN observation_heads h ON h.parent=lower(q.path)
         WHERE q.path IN (
             SELECT path FROM queue WHERE path=?1
             UNION ALL SELECT path FROM (SELECT path FROM queue WHERE path>=?2 AND path<?3 ORDER BY path LIMIT ?4)
         ) ORDER BY q.path"
    ).map_err(error)?;
    let mut rows = rows.query(params![path, low, high, (EARLY_DIRECTORY_LIMIT + 1) as i64]).map_err(error)?;
    let mut missing = db.prepare(
        "SELECT EXISTS(SELECT 1 FROM directory_children c LEFT JOIN queue q ON q.path=c.path
         WHERE c.parent=?1 AND c.generation=?2 AND (q.state IS NULL OR q.state<>'done'))"
    ).map_err(error)?;
    let mut observations = Vec::new();
    let mut observed_after = None::<String>;
    let mut files = 0u64;
    let mut saw_root = false;
    while let Some(row) = rows.next().map_err(error)? {
        let dir: String = row.get(0).map_err(error)?;
        let state: String = row.get(1).map_err(error)?;
        let signature: Option<String> = row.get(2).map_err(error)?;
        let problem: Option<String> = row.get(3).map_err(error)?;
        let observed: Option<String> = row.get(4).map_err(error)?;
        let leaves: Option<i64> = row.get(5).map_err(error)?;
        let generation: Option<String> = row.get(6).map_err(error)?;
        let (Some(signature), Some(observed), Some(leaves), Some(generation)) =
            (signature, observed, leaves, generation) else { return Ok(None) };
        let Ok(leaves) = u64::try_from(leaves) else { return Ok(None) };
        files = files.saturating_add(leaves);
        if state != "done" || problem.is_some() || observed.as_str() < started
            || observations.len() == EARLY_DIRECTORY_LIMIT || files > EARLY_FILE_LIMIT
            || missing.query_row(params![dir, generation], |row| row.get::<_, bool>(0)).map_err(error)?
        {
            return Ok(None);
        }
        saw_root |= dir.eq_ignore_ascii_case(path);
        if observed_after.as_ref().is_none_or(|first| &observed < first) {
            observed_after = Some(observed);
        }
        observations.push((dir, signature));
    }
    if !saw_root { return Ok(None); }
    let evidence = serde_json::to_vec(&(started, observations)).map_err(error)?;
    Ok(observed_after.map(|observed_after| EarlyBasis {
        stamp: format!("branch:{}", crate::store::hash(&evidence)),
        observed_after,
    }))
}

fn current_early_basis(s: &AppState, path: &str) -> Result<Option<EarlyBasis>, String> {
    let db = s.index.connect()?;
    let db = db.unchecked_transaction().map_err(error)?;
    let scan: String = db.query_row("SELECT value FROM meta WHERE key='scan'", [], |row| row.get(0)).map_err(error)?;
    let scan = serde_json::from_str(&scan).map_err(error)?;
    let Some(basis) = early_basis(&db, path, &scan)? else { return Ok(None) };
    // A change event makes its folder due for re-reading; once re-read, the
    // signatures in the stamp show the change. An unobserved interval cannot be re-read.
    if s.watcher_fault.lock().map_err(error)?.is_some()
        || s.index.branch_busy(&db, path)?
        || s.audit.gap_since(path, &basis.observed_after)?.is_some()
    {
        return Ok(None);
    }
    Ok(Some(basis))
}

pub(crate) fn early_branch_current(s: &AppState, path: &str, stamp: &str) -> Result<bool, String> {
    Ok(current_early_basis(s, path)?.is_some_and(|basis| basis.stamp == stamp))
}

fn early_children(s: &AppState, scope: &str) -> Result<Vec<String>, String> {
    let db = s.index.connect()?;
    let mut query = db.prepare(
        "SELECT q.path FROM directory_children c JOIN observation_heads h ON h.parent=lower(c.parent)
         JOIN queue q ON q.path=c.path WHERE c.parent=?1 AND c.generation=h.generation AND q.state='done'
         ORDER BY q.path LIMIT 128"
    ).map_err(error)?;
    let rows = query.query_map([scope], |row| row.get::<_, String>(0)).map_err(error)?;
    rows.collect::<Result<_, _>>().map_err(error)
}

fn branch_search_ranges(s: &AppState, doc: &Value, scope: &str, split: &HashSet<String>,
    deferred: &HashSet<String>) -> Vec<(String, String)> {
    let marks: Vec<_> = doc["decisions"].as_object().into_iter().flatten()
        .filter(|(_, mark)| mark["noteOnly"] != true)
        .filter_map(|(key, mark)| Some((key, mark["path"].as_str()?, mark["status"].as_str()?)))
        .collect();
    let overrides: BTreeSet<_> = marks.iter().map(|(_, path, _)| path.to_ascii_lowercase())
        .chain(split.iter().cloned()).collect();
    let inherited = marks.into_iter().filter_map(|(key, path, status)| {
        if !path.is_ascii() || !matches!(status, "migrate-now" | "last-moment" | "redownload" | "erase" | "manual-pending")
            || !filesystem::locate(path, &s.volumes).is_ok_and(|(_, _, located)| located == *key) {
            return None;
        }
        let (low, high) = subtree_range(&path.to_ascii_lowercase());
        overrides.range(low.clone()..high.clone()).next().is_none().then_some((low, high))
    });
    let mut blocked: Vec<_> = inherited.chain(
        deferred.iter().filter(|path| path.is_ascii()).map(|path| subtree_range(path))
    ).collect();
    blocked.sort_unstable();
    let (mut start, end) = subtree_range(&scope.to_ascii_lowercase());
    let mut ranges = Vec::new();
    for (low, high) in blocked {
        if high <= start { continue; }
        if low >= end { break; }
        if start < low { ranges.push((start, low)); }
        start = high;
        if start >= end { break; }
    }
    if start < end { ranges.push((start, end)); }
    ranges
}

fn completed_leaf_branches(s: &AppState, doc: &Value, scope: &str, split: &HashSet<String>,
    deferred: &HashSet<String>) -> Result<Vec<String>, String> {
    let db = s.index.connect()?;
    let entry_limit = AUTO_REFRESH_ENTRY_LIMIT as i64;
    let mut candidates = Vec::new();
    if db.query_row(
        "SELECT EXISTS(SELECT 1 FROM directories WHERE path=?1 AND problem IS NULL
         AND folders=0 AND files BETWEEN 1 AND ?2)",
        params![scope, entry_limit], |row| row.get::<_, bool>(0),
    ).map_err(error)? {
        candidates.push(scope.to_owned());
    }
    // Seek on the path index. The queue's state index would sort the entire
    // completed queue before applying LIMIT, even for a small candidate batch.
    let mut query = db.prepare(
        "SELECT q.path FROM queue q INDEXED BY sqlite_autoindex_queue_1
         CROSS JOIN directories d ON d.path=q.path
         WHERE q.path>=?1 AND q.path<?2 AND q.state='done'
         AND d.problem IS NULL AND d.folders=0 AND d.files BETWEEN 1 AND ?3
         ORDER BY q.path LIMIT ?4"
    ).map_err(error)?;
    for (low, high) in branch_search_ranges(s, doc, scope, split, deferred) {
        let remaining = (BRANCH_SEARCH_LIMIT - candidates.len()) as i64;
        let rows = query.query_map(params![low, high, entry_limit, remaining], |row|
            row.get::<_, String>(0)).map_err(error)?;
        for row in rows { candidates.push(row.map_err(error)?); }
        if candidates.len() == BRANCH_SEARCH_LIMIT { break; }
    }
    Ok(candidates)
}

fn branch_eligible(s: &AppState, doc: &Value, path: &str, confirmations: &crate::manual_backup::ConfirmationCache,
    split: &HashSet<String>, deferred: &HashSet<String>) -> bool {
    if crate::adaptive_review::active(doc) && s.runtime.to_str().is_some_and(|runtime|
        filesystem::under(runtime, path) || filesystem::under(path, runtime)) {
        return false;
    }
    if deferred.iter().any(|ancestor| filesystem::under(path, ancestor)) {
        return false;
    }
    !resolved(s, doc, path, confirmations) || split.contains(&path.to_lowercase())
}

/// The question offered earlier for this scope, if any.
fn offered(s: &AppState, scope: &str) -> Result<Option<Offered>, String> {
    Ok(s.assistance.1.lock().map_err(error)?.clone()
        .filter(|offered| offered.scope.eq_ignore_ascii_case(scope)))
}

/// `prefer` orders the offered question first when it is still a question of this branch;
/// `exact` offers nothing unless the first question is that path.
#[allow(clippy::too_many_arguments)]
fn offer_early_branch(s: &AppState, doc: &Value, scope: &str, path: &str, scan: &Value,
    slate: &mut Vec<Value>, limit: usize, view: &mut Value, prefer: Option<&str>, exact: bool) -> Result<bool, String> {
    let Some(basis) = current_early_basis(s, path)? else { return Ok(false) };
    let inventory = Inventory::load(s, path, scan, &basis.stamp)?;
    if inventory.directories[0].gap_below || inventory.gaps != 0 { return Ok(false); }
    let (questions, unavailable) = pick_question(s, doc, &inventory, limit, prefer)?;
    if questions.is_empty() || unavailable != 0 || !early_branch_current(s, path, &basis.stamp)? {
        return Ok(false);
    }
    if exact && !prefer.is_some_and(|prefer| questions[0].path.eq_ignore_ascii_case(prefer)) {
        return Ok(false);
    }
    let Some(versions) = current_versions(s, &inventory, &questions)? else { return Ok(false) };
    for (question, version) in questions.into_iter().zip(versions) {
        let mut displayed = question.display(s, doc, scope, &basis.stamp, &inventory.observed_after, version);
        displayed["earlyBranch"] = json!(path);
        slate.push(displayed);
    }
    view["phase"] = json!("question");
    view["question"] = slate[0].clone();
    view["earlyBranch"] = json!(path);
    view["earlyStamp"] = json!(basis.stamp);
    view["files"] = json!(inventory.directories[0].leaves);
    view["skippedGenerated"] = json!(0);
    view["scan"]["error"] = Value::Null;
    Ok(true)
}

fn early_questions(s: &AppState, doc: &Value, scope: &str, scan: &Value,
    slate: &mut Vec<Value>, limit: usize, view: &mut Value) -> Result<(), String> {
    // The branch of the question already offered comes first, so a branch that finishes
    // later queues behind it instead of replacing it.
    let pinned = offered(s, scope)?;
    let mut candidates = vec![scope.to_owned()];
    candidates.extend(early_children(s, scope)?);
    if let Some(path) = pinned.as_ref().and_then(|offered| offered.branch.clone()) {
        if filesystem::under(&path, scope) {
            candidates.retain(|candidate| !candidate.eq_ignore_ascii_case(&path));
            candidates.insert(0, path);
        }
    }
    let prefer = pinned.as_ref().map(|offered| offered.path.as_str());
    let confirmations = crate::manual_backup::ConfirmationCache::default();
    let overrides = saved_paths(doc, "split");
    let deferred = saved_paths(doc, "deferred");
    for path in candidates {
        if branch_eligible(s, doc, &path, &confirmations, &overrides, &deferred)
            && offer_early_branch(s, doc, scope, &path, scan, slate, limit, view, prefer, false)? {
            return Ok(());
        }
    }
    Ok(())
}

fn completed_branch_questions(s: &AppState, doc: &Value, scope: &str, scan: &Value,
    slate: &mut Vec<Value>, limit: usize, view: &mut Value, refresh: bool) -> Result<(), String> {
    if s.watcher_fault.lock().map_err(error)?.is_some() {
        return Ok(());
    }
    let confirmations = crate::manual_backup::ConfirmationCache::default();
    let split = saved_paths(doc, "split");
    let deferred = saved_paths(doc, "deferred");
    let candidates = completed_leaf_branches(s, doc, scope, &split, &deferred)?;
    let db = s.index.connect()?;
    let mut stale = Vec::new();
    for path in candidates {
        if !branch_eligible(s, doc, &path, &confirmations, &split, &deferred) {
            continue;
        }
        if offer_early_branch(s, doc, scope, &path, scan, slate, limit, view, None, false)? {
            return Ok(());
        }
        if refresh && stale.len() < AUTO_REFRESH_ATTEMPT_LIMIT && early_basis(&db, &path, scan)?.is_some() {
            stale.push(path);
        }
    }
    if stale.is_empty() { return Ok(()); }

    let scan_id = scan["startedAt"].as_str().ok_or("Inventory start time is missing")?;
    let Ok(mut attempt) = s.assistance.2.try_lock() else { return Ok(()) };
    if attempt.as_ref().is_some_and(|last| last.scope == scope && last.scan == scan_id
        && last.attempted_at.elapsed() < Duration::from_secs(15)) {
        return Ok(());
    }
    *attempt = Some(BranchRefresh {
        scope: scope.to_owned(), scan: scan_id.to_owned(), attempted_at: Instant::now(),
    });
    for path in stale {
        if s.index.refresh_interview_branch(&path, &s.volumes, AUTO_REFRESH_ENTRY_LIMIT).is_ok()
            && offer_early_branch(s, doc, scope, &path, scan, slate, limit, view, None, false)? {
            break;
        }
    }
    Ok(())
}

fn scan_state(s: &AppState) -> Result<Value, String> {
    // Reuse the inventory controls' durable queue snapshot, including pending work.
    s.index.scan_status()
}

fn saved_paths(doc: &Value, field: &str) -> HashSet<String> {
    doc["assistance"][field]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_lowercase)
        .collect()
}

fn resolved(
    s: &AppState,
    doc: &Value,
    path: &str,
    confirmations: &crate::manual_backup::ConfirmationCache,
) -> bool {
    let Ok((volume, relative, key)) = filesystem::locate(path, &s.volumes) else {
        return false;
    };
    let own = &doc["decisions"][key];
    if own.is_object() && own["noteOnly"] != true {
        if own["status"] == "manual-confirmed" {
            return confirmations.current(s, own, volume);
        }
        if own["status"] == "on-external" {
            return filesystem::guard_path(path, &s.volumes, false).is_ok_and(|(path, _guards)| {
                let entry = filesystem::inspect(&path);
                entry.problem.is_none()
                    && crate::recorded_effective(s, doc, &entry)["status"] == "on-external"
            });
        }
        return own["status"]
            .as_str()
            .is_some_and(|status| status != "attention");
    }
    let mut rel = relative.as_str();
    while !rel.is_empty() {
        rel = rel.rsplit_once('\\').map_or("", |(left, _)| left);
        let inherited = &doc["decisions"][format!("{}|{}", volume.id, rel.to_lowercase())];
        if inherited.is_object() && inherited["noteOnly"] != true {
            return matches!(
                inherited["status"].as_str(),
                Some("migrate-now" | "last-moment" | "redownload" | "erase" | "manual-pending")
            );
        }
    }
    false
}

#[derive(Clone)]
struct Question {
    path: String,
    kind: &'static str,
    files: u64,
    bytes: u64,
    reusable: bool,
    protected: bool,
    manual_confirmation: bool,
    manual_basis: Option<String>,
}

impl Question {
    fn directory(dir: &Directory) -> Self {
        Self {
            path: dir.path.clone(),
            kind: "folder",
            files: dir.leaves,
            bytes: dir.bytes,
            reusable: dir.reusable,
            protected: dir.protected,
            manual_confirmation: false,
            manual_basis: None,
        }
    }

    fn display(self, s: &AppState, doc: &Value, scope: &str, stamp: &str, observed_after: &str, branch_version: i64) -> Value {
        let name = basename(&self.path);
        let (prompt, reason) = if self.manual_confirmation {
            (format!("Have you completed the manual backup of {name}?"),
             "Confirm only after your manual copy is complete. This records your assertion for the selected path. Children still need their own review. Destination checksums and a restore test remain separate evidence.")
        } else if self.protected {
            (format!("Keep {name} separately from its parent?"),
             "This branch might contain local changes or private data. A separate keep decision protects it if you later choose to recreate the parent.")
        } else if self.reusable {
            (format!("Keep {name} unless you can rebuild it?"),
             "The name suggests generated data. Choose To Redownload only if the retained inputs, lockfile and local patches can reproduce what you need.")
        } else if self.kind == "folder" {
            (format!("Keep {name} with the final migration?"),
             "One decision can cover this branch. Review children if some need a different decision.")
        } else {
            (format!("Keep {name} with the final migration?"),
             "This file needs its own decision. The local suggestion is to keep it if you still need it.")
        };
        let key = filesystem::locate(&self.path, &s.volumes)
            .ok()
            .map(|(_, _, key)| key);
        let suggestion = doc["suggestions"]
            .as_array()
            .into_iter()
            .flatten()
            .rev()
            .find(|value| {
                !self.manual_confirmation
                    && value["state"] == "proposed"
                    && key
                        .as_ref()
                        .is_some_and(|key| value["key"].as_str() == Some(key))
                    && matches!(
                        value["status"].as_str(),
                        Some(
                            "migrate-now"
                                | "last-moment"
                                | "redownload"
                                | "manual-pending"
                                | "manual-confirmed"
                        )
                    )
                    && value["reason"]
                        .as_str()
                        .is_some_and(|reason| !reason.trim().is_empty())
                    && value["createdAt"]
                        .as_str()
                        .is_some_and(|date| date >= observed_after)
            });
        let agent_status = suggestion.and_then(|v| v["status"].as_str());
        let proposed = if self.manual_confirmation {
            "manual-confirmed"
        } else {
            agent_status
                .filter(|status| matches!(*status, "migrate-now" | "manual-pending"))
                .unwrap_or("last-moment")
        };
        let evidence: String = suggestion
            .and_then(|v| v["reason"].as_str())
            .unwrap_or(reason)
            .chars()
            .take(1200)
            .collect();
        let source_fingerprint = filesystem::guard_path(&self.path, &s.volumes, false)
            .ok()
            .map(|(path, _guards)| filesystem::inspect(&path).fingerprint);
        let id = crate::store::hash(
            format!(
                "{stamp}|{branch_version}|{scope}|{}|{}|{proposed}|{agent_status:?}|{evidence}|{}|{}|{}|{:?}|{source_fingerprint:?}",
                self.path.to_lowercase(),
                self.kind,
                self.files,
                self.bytes,
                self.manual_confirmation,
                self.manual_basis
            )
            .as_bytes(),
        );
        let child_marks: Vec<&Value> = doc["decisions"].as_object().into_iter().flat_map(|marks| marks.values())
            .filter(|mark| mark["noteOnly"] != true && mark["path"].as_str().is_some_and(|path|
                !path.eq_ignore_ascii_case(&self.path) && filesystem::under(path, &self.path))).collect();
        let child_exceptions = child_marks.len();
        // Saved decisions inside this folder, by status: they keep winning over a folder answer.
        let mut child_statuses = serde_json::Map::new();
        for status in child_marks.iter().filter_map(|mark| mark["status"].as_str()) {
            let count = child_statuses.get(status).and_then(Value::as_u64).unwrap_or(0) + 1;
            child_statuses.insert(status.to_owned(), json!(count));
        }
        json!({"id":id,"path":self.path,"kind":self.kind,"files":self.files,"bytes":self.bytes,
            "prompt":prompt,"status":proposed,"agentStatus":agent_status,"reason":evidence,
            "source":if suggestion.is_some() {"codex"} else {"local"},"manualConfirmation":self.manual_confirmation,
            "protected":self.protected,"rebuildableHint":self.reusable,"exceptions":child_exceptions,
            "childDecisions":{"total":child_exceptions,"statuses":child_statuses},"coverageGaps":0,
            "sourceFingerprint":source_fingerprint})
    }
}

fn pick_question(
    s: &AppState,
    doc: &Value,
    inventory: &Inventory,
    limit: usize,
    prefer: Option<&str>,
) -> Result<(Vec<Question>, usize), String> {
    pick_question_skipping(s, doc, inventory, limit, prefer, &mut |_| Ok(false)).map(|(questions, unavailable, _)| (questions, unavailable))
}

/// `pick_question`, passing over questions whose folder `busy` reports as waiting to be
/// read; also returns how many were passed over. The candidates keep their order, so
/// any number of waiting branches can be skipped, as after a restart.
fn pick_question_skipping(
    s: &AppState,
    doc: &Value,
    inventory: &Inventory,
    limit: usize,
    prefer: Option<&str>,
    busy: &mut dyn FnMut(&str) -> Result<bool, String>,
) -> Result<(Vec<Question>, usize, usize), String> {
    let mut skipped = 0;
    let split = saved_paths(doc, "split");
    let deferred = saved_paths(doc, "deferred");
    let blocked_ancestors = prefixes(split.iter().chain(&deferred));
    let mut candidates = Vec::new();
    let mut file_parents = Vec::new();
    let mut nested_exceptions = Vec::new();
    let mut protected_exceptions = Vec::new();
    let (volume, _, _) = filesystem::locate(&inventory.scope, &s.volumes)?;
    let volume_root = inventory.scope.eq_ignore_ascii_case(&volume.root);
    let file_overrides: HashSet<_> = doc["decisions"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.values())
        .filter(|d| {
            d["volumeId"] == volume.id && d["noteOnly"] != true && d["status"] == "attention"
        })
        .filter_map(|d| {
            let relative = d["relativePath"].as_str()?;
            parent(&format!(
                "{}\\{relative}",
                volume.root.trim_end_matches('\\')
            ))
        })
        .collect();
    let mut reachable = vec![0];
    let confirmations = crate::manual_backup::ConfirmationCache::default();
    let mut unresolved = vec![0u64; inventory.directories.len()];
    while let Some(id) = reachable.pop() {
        let dir = &inventory.directories[id];
        let key = dir.path.to_lowercase();
        if deferred.contains(&key) {
            continue;
        }
        // Look past decided parents: an explicit attention override can still be unresolved.
        reachable.extend(&dir.children);
        // A name the app cannot save a decision for is never asked about; it stays
        // "Needs attention" in the folder listing, flagged as an unsupported name.
        if !dir.readable || filesystem::normalize(&dir.path).is_err() {
            continue;
        }
        if resolved(s, doc, &dir.path, &confirmations) {
            let (_, _, decision_key) = filesystem::locate(&dir.path, &s.volumes)?;
            if dir.files > 0
                && (file_overrides.contains(&key)
                    || matches!(
                        doc["decisions"][decision_key]["status"].as_str(),
                        Some("on-external" | "manual-confirmed")
                    ))
            {
                file_parents.push(dir);
            }
            continue;
        }
        unresolved[id] = dir.files;
        if (id == 0 && volume_root)
            || dir.gap_below
            || split.contains(&key)
            || blocked_ancestors.contains(&key)
        {
            if dir.files > 0 {
                file_parents.push(dir);
            }
            continue;
        }
        if dir.protected {
            protected_exceptions.push(id);
        } else if dir.reusable {
            nested_exceptions.push(id);
        } else {
            candidates.push(id);
        }
    }
    for (id, dir) in inventory.directories.iter().enumerate().rev() {
        if let Some(parent) = dir.parent_id {
            unresolved[parent] = unresolved[parent].saturating_add(unresolved[id]);
        }
    }
    // Do not group a parent before offering likely exclusions anywhere beneath it.
    let order = |mut ids: Vec<usize>| -> Vec<usize> {
        ids.sort_unstable_by(|&left, &right| {
            let a = &inventory.directories[left];
            let b = &inventory.directories[right];
            unresolved[right].cmp(&unresolved[left]).then(b.bytes.cmp(&a.bytes))
                .then_with(|| a.path.cmp(&b.path))
        });
        // A decision saved elsewhere can change the counts; the offered question stays first.
        if let Some(position) = prefer.and_then(|prefer| ids.iter()
            .position(|&id| inventory.directories[id].path.eq_ignore_ascii_case(prefer))) {
            let id = ids.remove(position);
            ids.insert(0, id);
        }
        ids
    };
    let ids = if !protected_exceptions.is_empty() { order(protected_exceptions) }
        else if !nested_exceptions.is_empty() { order(nested_exceptions) }
        else { order(candidates) };
    let mut branch = Vec::new();
    for id in ids {
        if branch.len() == limit {
            break;
        }
        let dir = &inventory.directories[id];
        if busy(&dir.path)? {
            skipped += 1;
        } else {
            branch.push(Question::directory(dir));
        }
    }
    if !branch.is_empty() {
        return Ok((branch, 0, skipped));
    }
    let db = s.index.connect()?;
    let mut unavailable = 0;
    let mut choices = Vec::new();
    file_parents.sort_by(|a, b| a.path.cmp(&b.path));
    for dir in file_parents {
        if busy(&dir.path)? {
            skipped += 1;
            continue;
        }
        let observed: Option<String> = db
            .query_row(
                "SELECT observed_at FROM listing_heads WHERE parent=?1",
                [&dir.path],
                |r| r.get(0),
            )
            .optional()
            .map_err(error)?;
        if observed.is_none_or(|time| time.as_str() < inventory.observed_after.as_str())
            && s.index.refresh(&dir.path, &s.volumes, None, true).is_err()
        {
            unavailable += 1;
            continue;
        }
        s.index.each_entry(&dir.path, "", |entry| {
            if entry.kind == "file"
                && entry.problem.is_none()
                && filesystem::normalize(&entry.path).is_ok()
                && !deferred.contains(&entry.path.to_lowercase())
                && !resolved(s, doc, &entry.path, &confirmations)
            {
                choices.push(Question {
                    path: entry.path,
                    kind: "file",
                    files: 1,
                    bytes: entry.size,
                    reusable: false,
                    protected: false,
                    manual_confirmation: false,
                    manual_basis: None,
                });
                return choices.len() < limit;
            }
            true
        })?;
        if choices.len() == limit {
            break;
        }
    }
    Ok((choices, unavailable, skipped))
}

fn pending_manual(
    s: &AppState,
    doc: &Value,
    scope: &str,
    volume: &filesystem::Volume,
) -> Vec<Value> {
    let mut pending: Vec<_> = doc["decisions"]
        .as_object()
        .into_iter()
        .flat_map(|marks| marks.values())
        .filter(|decision| {
            decision["status"] == "manual-pending"
                && decision["noteOnly"] != true
                && decision["volumeId"] == volume.id
                && decision["relativePath"].as_str().is_some_and(|relative| {
                    let path = std::path::Path::new(&volume.root).join(relative);
                    let path = path.to_string_lossy();
                    filesystem::under(&path, scope) && !(s.mirrors.verifies_manual_scope(doc, &path, volume, s.fixture)
                        && filesystem::guard_path(&path, &s.volumes, false).is_ok_and(|(path, _guards)| {
                            let entry = filesystem::inspect(&path);
                            matches!(entry.kind.as_str(), "folder" | "file") && entry.problem.is_none()
                        }))
                })
        })
        .cloned()
        .collect();
    if let Ok((_, relative, key)) = filesystem::locate(scope, &s.volumes) {
        let own = &doc["decisions"][key];
        if !own.is_object() || own["noteOnly"] == true {
            let mut ancestor = relative.as_str();
            while !ancestor.is_empty() {
                ancestor = ancestor.rsplit_once('\\').map_or("", |(left, _)| left);
                let decision =
                    &doc["decisions"][format!("{}|{}", volume.id, ancestor.to_lowercase())];
                if decision.is_object() && decision["noteOnly"] != true {
                    if decision["status"] == "manual-pending" {
                        let mut scoped = decision.clone();
                        scoped["path"] = json!(scope);
                        scoped["relativePath"] = json!(relative);
                        pending.push(scoped);
                    }
                    break;
                }
            }
        }
    }
    pending
}

fn pending_question(
    s: &AppState,
    doc: &Value,
    inventory: &Inventory,
    pending: &[Value],
) -> Option<Question> {
    let deferred = saved_paths(doc, "deferred");
    for decision in pending {
        let volume = s
            .volumes
            .iter()
            .find(|volume| decision["volumeId"] == volume.id)?;
        let relative = decision["relativePath"].as_str()?;
        let path = std::path::Path::new(&volume.root)
            .join(relative)
            .to_string_lossy()
            .into_owned();
        if deferred
            .iter()
            .any(|skipped| filesystem::under(&path, skipped))
        {
            continue;
        }
        if s.index
            .changed_below(&path, &inventory.stamp)
            .unwrap_or(true)
            || s.audit
                .changed_below(&path, &inventory.stamp)
                .unwrap_or(true)
        {
            continue;
        }
        let Ok((source, _guards)) = filesystem::guard_path(&path, &s.volumes, false) else {
            continue;
        };
        let entry = filesystem::inspect(&source);
        if entry.problem.is_some() || !matches!(entry.kind.as_str(), "folder" | "file") {
            continue;
        }
        let summary = inventory
            .directories
            .iter()
            .find(|dir| dir.path.eq_ignore_ascii_case(&path));
        if entry.kind == "folder" && summary.is_none_or(|dir| dir.gap_below) {
            continue;
        }
        return Some(Question {
            path,
            kind: if entry.kind == "folder" {
                "folder"
            } else {
                "file"
            },
            files: summary.map_or(1, |dir| dir.leaves),
            bytes: summary.map_or(entry.size, |dir| dir.bytes),
            reusable: false,
            protected: false,
            manual_confirmation: true,
            manual_basis: Some(crate::store::hash(
                format!("{decision}|{}", entry.fingerprint).as_bytes(),
            )),
        });
    }
    None
}

fn snapshot_inner(s: &AppState, doc: &Value, slate: &mut Vec<Value>, limit: usize,
    refresh_completed: bool) -> Result<Value, String> {
    let Some(scope) = doc["assistance"]["scope"].as_str() else {
        return Ok(json!({"phase":"idle","revision":doc["revision"],"scan":scan_state(s)?}));
    };
    let (volume, _, _) = filesystem::identify(scope, &s.volumes)?;
    if doc["assistance"]["volumeId"] != volume.id {
        return Err("The interview scope is on a different volume. Choose a new scope.".into());
    }
    let pending = pending_manual(s, doc, scope, volume);
    let scan = scan_state(s)?;
    let scoped = scan_contains(&scan, scope);
    let mut view = json!({"phase":"needs-scan","scope":scope,"revision":doc["revision"],
        "deferred":saved_paths(doc,"deferred").len(),"manualPending":pending.len(),"scan":scan});
    // Readiness is judged for this folder, not by the last inventory: a finished pass
    // of the scan root covering it, with nothing at or below it waiting to be read.
    // Another folder's inventory, running or paused, does not undo it.
    s.index.set_verify_focus(Some(scope));
    if !s.monitoring.covers(scope) || s.index.verifying_soon() || s.watcher_fault.lock().map_err(error)?.is_some() {
        view["phase"] = json!("scanning");
        view["verifying"] = json!(true);
        view["scan"]["error"] = json!("Waiting for monitoring and source verification before offering another decision.");
        return Ok(view);
    }
    let basis = s.index.scope_basis(&s.index.connect()?, scope)?;
    let Some(basis) = basis else {
        let scoped = scoped || s.index.pending_below(&s.index.connect()?, scope)?;
        if scan["status"] == "running" || s.index.running.load(Ordering::SeqCst) {
            view["phase"] = json!(if scoped { "scanning" } else { "other-scan" });
            if scoped { early_questions(s, doc, scope, &scan, slate, limit, &mut view)?; }
        } else if scoped && scan["status"] == "paused" {
            view["phase"] = json!("paused");
            early_questions(s, doc, scope, &scan, slate, limit, &mut view)?;
        }
        return Ok(view);
    };
    let stamp = basis.finished.as_str();
    let monitoring_failed = s
        .watcher_fault
        .lock()
        .map(|fault| fault.is_some())
        .unwrap_or(true);
    // Changes while monitoring runs are re-read folder by folder as they happen. After an
    // interval nobody observed (the app was closed, monitoring reconnected), every folder
    // is checked again in the background and the interview uses each branch once its
    // folders are checked. Only when that check was not queued does the scope need a
    // new pass.
    let unobserved = s.audit.gap_since(scope, stamp)?.is_some_and(|gap|
        basis.verify_gap.as_ref().is_none_or(|queued| queued.as_str() < gap.as_str()));
    if unobserved && !monitoring_failed && s.index.verifying_soon() {
        view["phase"] = json!("scanning");
        view["verifying"] = json!(true);
        return Ok(view);
    }
    let stale = monitoring_failed || unobserved;
    let skipped_generated = scan["skippedGenerated"].as_u64().unwrap_or(0) > 0;
    if crate::adaptive_review::active(doc) && !monitoring_failed && (skipped_generated || stale) {
        early_questions(s, doc, scope, &scan, slate, limit, &mut view)?;
        if slate.is_empty() {
            completed_branch_questions(s, doc, scope, &scan, slate, limit, &mut view, refresh_completed)?;
        }
        if !slate.is_empty() { return Ok(view); }
    }
    if stale {
        view["scan"]["error"] = json!("Source observations changed or monitoring was interrupted after this inventory. Scan this folder again before continuing the interview.");
        return Ok(view);
    }
    if skipped_generated && s.index.skipped_within(scope, &basis.root)? {
        view["scan"]["error"] = json!("This folder was skipped as generated. Scan including generated folders to review it.");
        return Ok(view);
    }
    // A question offered from a finished branch while the inventory ran stays offered after
    // the inventory finishes, until it is answered, skipped, split or its branch changes.
    let pinned = offered(s, scope)?;
    if let Some(Offered { branch: Some(branch), path, .. }) = &pinned {
        let confirmations = crate::manual_backup::ConfirmationCache::default();
        let (split, deferred) = (saved_paths(doc, "split"), saved_paths(doc, "deferred"));
        if filesystem::under(branch, scope) && branch_eligible(s, doc, branch, &confirmations, &split, &deferred)
            && offer_early_branch(s, doc, scope, branch, &scan, slate, limit, &mut view, Some(path), true)? {
            return Ok(view);
        }
    }
    let prefer = pinned.as_ref().filter(|offered| offered.branch.is_none()).map(|offered| offered.path.as_str());
    let mut inventory = inventory_for(s, scope, &scan, stamp, false)?;
    let (mut questions, mut unavailable, mut busy) = pick_ready(s, doc, &inventory, limit, prefer)?;
    if questions.is_empty() && busy == 0 {
        questions.extend(pending_question(s, doc, &inventory, &pending));
    }
    let mut versions = current_versions(s, &inventory, &questions)?;
    if versions.is_none() {
        inventory = inventory_for(s, scope, &scan, stamp, true)?;
        (questions, unavailable, busy) = pick_ready(s, doc, &inventory, limit, prefer)?;
        if questions.is_empty() && busy == 0 {
            questions.extend(pending_question(s, doc, &inventory, &pending));
        }
        versions = current_versions(s, &inventory, &questions)?;
    }
    if let Some(versions) = versions {
        slate.extend(questions.into_iter().zip(versions).map(|(question, version)|
            question.display(s, doc, scope, stamp, stamp, version)));
    } else {
        busy += 1;
    }
    view["phase"] = json!(if !slate.is_empty() {
        "question"
    } else if busy > 0 {
        // The remaining questions wait for folders being re-read after a change.
        "scanning"
    } else {
        "complete"
    });
    view["refreshing"] = json!(busy);
    view["verifying"] = json!(s.index.verifying_below(&s.index.connect()?, scope)?);
    view["scopeStamp"] = json!(scope_stamp(s, scope, stamp));
    view["question"] = slate.first().cloned().unwrap_or(Value::Null);
    view["files"] = json!(inventory.directories[0].leaves);
    view["gaps"] = json!(inventory.gaps + unavailable);
    view["skippedGenerated"] = json!(inventory.skipped_generated);
    Ok(view)
}

pub(crate) fn local_slate(s: &AppState, doc: &Value, limit: usize) -> Result<(Value,Vec<Value>), String> {
    interview_slate(s, doc, limit, false)
}

pub(crate) fn external_slate(s: &AppState, doc: &Value, limit: usize) -> Result<(Value,Vec<Value>), String> {
    interview_slate(s, doc, limit, true)
}

fn interview_slate(s: &AppState, doc: &Value, limit: usize, refresh_completed: bool) -> Result<(Value,Vec<Value>), String> {
    let mut slate = Vec::new();
    let view = snapshot_inner(s, doc, &mut slate, limit.clamp(1,12), refresh_completed)?;
    // Remember the question offered now; without one, nothing stays pinned.
    *s.assistance.1.lock().map_err(error)? = slate.first().and_then(|question| Some(Offered {
        scope: view["scope"].as_str()?.to_owned(),
        branch: question["earlyBranch"].as_str().map(str::to_owned),
        path: question["path"].as_str()?.to_owned(),
    }));
    Ok((view,slate))
}

pub fn snapshot(s: &AppState, doc: &Value) -> Result<Value, String> {
    let refresh_completed = crate::adaptive_review::can_prepare_question(doc);
    let (mut view, _) = interview_slate(s, doc, 1, refresh_completed)?;
    view["deferMarked"] = json!(doc["inventoryDeferMarked"] != false);
    crate::adaptive_review::decorate(s, doc, &mut view)?;
    Ok(view)
}

/// Refusal for an answer to a question that is no longer the displayed one, for example
/// because its branch changed while it was open. Nothing is saved; the window shows the
/// refreshed question with this sentence.
pub(crate) const QUESTION_CHANGED: &str =
    "This folder changed while the question was open; here is the updated question.";
/// Refusal for a second answer to a question already answered (by the owner or an agent).
pub(crate) const ALREADY_ANSWERED: &str =
    "This question was already answered, so nothing was changed. Here is the next question.";

/// Refusal for an answer sent while something else was saved: the revision fence refused it.
pub(crate) const SAVED_MEANWHILE: &str =
    "Something else was saved while this question was open, so your answer was not applied. Here is the current question.";

/// The sentence for an answer to an interview question that the revision fence refused: it
/// says what happened to that question in the newer saved state. None for other saves.
pub(crate) fn stale_answer_refusal(s: &AppState, doc: &Value, op: &Value) -> Option<&'static str> {
    let action = op["action"].as_str();
    let answers = op["type"] == "assistAnswer" || (op["type"] == "assist" && matches!(action, Some("split" | "defer")));
    if !answers || !op["questionId"].is_string() {
        return None;
    }
    let answered = doc["history"].as_array().is_some_and(|history| history.iter()
        .any(|event| event["assistanceQuestion"]["id"] == op["questionId"]));
    let path = op["path"].as_str().and_then(|path| filesystem::normalize(path).ok());
    let handled = path.as_ref().is_some_and(|path| {
        let listed = |field: &str| saved_paths(doc, field).contains(&path.to_lowercase());
        let decided = filesystem::identify(path, &s.volumes).is_ok_and(|(_, _, key)| {
            let decision = &doc["decisions"][key];
            decision.is_object() && decision["noteOnly"] != true && decision["status"] != "attention"
        });
        decided || listed("split") || listed("deferred")
    });
    Some(if answered || handled { ALREADY_ANSWERED } else { SAVED_MEANWHILE })
}

pub fn validate_question(s: &AppState, doc: &Value, op: &Value) -> Result<Value, String> {
    let current = snapshot(s, doc)?;
    let question = current["question"].clone();
    if !question.is_object() || question["id"] != op["questionId"] || question["path"] != op["path"]
    {
        let answered = doc["history"].as_array().is_some_and(|history| history.iter()
            .any(|event| event["assistanceQuestion"]["id"] == op["questionId"]));
        return Err(if answered { ALREADY_ANSWERED } else { QUESTION_CHANGED }.into());
    }
    if question["adaptive"] == true {
        crate::adaptive_review::validate_saved_question(s, doc, op)?;
    }
    Ok(question)
}

pub fn update(s: &AppState, doc: &mut Value, op: &Value) -> Result<(), String> {
    match op["action"].as_str() {
        Some("scope") => {
            let path =
                filesystem::normalize(op["path"].as_str().ok_or("Missing interview scope")?)?;
            let (volume, _, _) = filesystem::identify(&path, &s.volumes)?;
            filesystem::safe(&path, &s.volumes, false)?;
            if !doc["assistance"]["scope"]
                .as_str()
                .is_some_and(|scope| scope.eq_ignore_ascii_case(&path))
                || doc["assistance"]["volumeId"] != volume.id
            {
                doc["assistance"] =
                    json!({"scope":path,"volumeId":volume.id,"split":[],"deferred":[]});
            }
            crate::adaptive_review::scope_changed(doc, &path);
        }
        Some("split" | "defer") => {
            let question = validate_question(s, doc, op)?;
            let action = op["action"].as_str().unwrap_or_default();
            if action == "split"
                && (question["kind"] != "folder" || question["manualConfirmation"] == true)
            {
                return Err("Use child decisions in the folder explorer to set manual backup exceptions before confirming this scope.".into());
            }
            let field = if action == "split" {
                "split"
            } else {
                "deferred"
            };
            let items = doc["assistance"][field]
                .as_array_mut()
                .ok_or("The interview state needs recovery")?;
            items.push(question["path"].clone());
            crate::adaptive_review::record_answer(doc, &question, action)?;
        }
        Some("restore") => {
            if doc["assistance"]["scope"].is_string() {
                doc["assistance"]["deferred"] = json!([]);
            }
        }
        _ => return Err("Unknown assistance action".into()),
    }
    Ok(())
}

#[tauri::command]
pub async fn get_assisted_review(state: tauri::State<'_, Shared>) -> Result<Value, String> {
    let app = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || crate::assisted_review_service(&app))
        .await
        .map_err(error)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document;

    #[test]
    fn a_source_change_holds_its_question_until_the_folder_is_read_again() {
        let s = fixture();
        write(&s, "Work\\Child\\keep.txt");
        let leaf = write(&s, "Work\\change.txt");
        scope_and_inventory(&s, "Work");
        let question = current(&s)["question"].clone();
        assert!(question.is_object(), "{question}");
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&leaf, "changed source").unwrap();
        watched(&s, &leaf, "modified");
        let waiting = current(&s);
        assert_ne!(waiting["question"]["path"], question["path"], "Work waits for its re-read; another branch is asked: {waiting}");
        assert!(edit(&s, "answer-while-due", answer(&question, "last-moment")).is_err());

        // Only the changed folder is read again; no new inventory pass is needed.
        assert_eq!(reread_due(&s), 1);
        // The branch offered meanwhile stays offered until it is answered.
        let meanwhile = current(&s)["question"].clone();
        assert_eq!(meanwhile["path"], waiting["question"]["path"]);
        edit(&s, "answer-meanwhile", answer(&meanwhile, "last-moment")).unwrap();
        let fresh = current(&s);
        assert_eq!(fresh["phase"], "question", "{fresh}");
        assert_eq!(fresh["question"]["path"], question["path"]);
        assert_ne!(fresh["question"]["id"], question["id"], "the changed listing replaces the question");
        assert_eq!(edit(&s, "answer-old-source", answer(&question, "last-moment")).unwrap_err(), QUESTION_CHANGED);
        edit(&s, "answer-fresh", answer(&fresh["question"], "last-moment")).unwrap();
    }

    #[test]
    fn a_deep_change_requires_a_new_folder_question() {
        let s = fixture();
        let deep = write(&s, "Work\\Child\\Deeper\\data.txt");
        scope_and_inventory(&s, "Work");
        let question = current(&s)["question"].clone();
        assert!(question["path"].as_str().unwrap().ends_with("Work"), "{question}");
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&deep, "changed far below").unwrap();
        watched(&s, &deep, "modified");
        assert_ne!(current(&s)["question"]["id"], question["id"]);
        assert!(edit(&s, "answer-before-reread", answer(&question, "erase")).is_err());
        assert_eq!(reread_due(&s), 1);
        let fresh = current(&s)["question"].clone();
        assert_ne!(fresh["id"], question["id"]);
        assert_eq!(edit(&s, "answer-stale", answer(&question, "last-moment")).unwrap_err(), QUESTION_CHANGED);
        edit(&s, "answer-work", answer(&fresh, "last-moment")).unwrap();
    }

    #[test]
    fn after_a_restart_folders_are_checked_again_without_a_new_pass() {
        let s = fixture();
        write(&s, "Work\\Alpha\\keep.txt");
        let changed = write(&s, "Work\\Zed\\other.txt");
        scope_and_inventory(&s, "Work");
        let processed = scan_state(&s).unwrap()["processed"].clone();
        let question = current(&s)["question"].clone();
        std::thread::sleep(Duration::from_millis(20));
        // The app was closed and a file changed meanwhile, unobserved.
        std::fs::write(&changed, "changed while closed").unwrap();
        let root = s.volumes[0].root.clone();
        s.audit.record_watch_gap(&root, "The app was closed").unwrap();
        assert!(s.index.mark_unverified(&root).unwrap() >= 3);
        let checking = current(&s);
        assert_eq!(checking["phase"], "scanning", "{checking}");
        assert_eq!(checking["verifying"], true);
        assert!(edit(&s, "answer-unverified", answer(&question, "last-moment")).is_err());

        assert!(reread_due(&s) >= 3);
        let after = current(&s);
        assert_eq!(after["phase"], "question", "{after}");
        assert_eq!(after["verifying"], false);
        assert_eq!(scan_state(&s).unwrap()["processed"], processed, "no new inventory pass");
        let zed = Path::new(&root).join("Work").join("Zed").to_string_lossy().into_owned();
        assert_eq!(s.index.directory_info(&zed).unwrap().unwrap()["bytes"], "changed while closed".len(),
            "the check found the change made while the app was closed");
        edit(&s, "answer-after-check", answer(&after["question"], "last-moment")).unwrap();
    }

    #[test]
    fn an_unobserved_interval_still_needs_a_new_pass() {
        let s = fixture();
        write(&s, "Work\\Child\\keep.txt");
        scope_and_inventory(&s, "Work");
        let question = current(&s)["question"].clone();
        std::thread::sleep(Duration::from_millis(5));
        s.audit.record_watch_gap(&s.volumes[0].root, "Monitoring reconnected").unwrap();
        let stale = current(&s);
        assert_eq!(stale["phase"], "needs-scan");
        assert!(stale["scan"]["error"].as_str().unwrap().contains("Source observations"), "{stale}");
        assert!(edit(&s, "answer-after-gap", answer(&question, "last-moment")).is_err());
    }

    #[test]
    fn a_change_elsewhere_in_the_scope_keeps_the_question() {
        let s = fixture();
        write(&s, "Work\\Alpha\\keep.txt");
        let elsewhere = write(&s, "Work\\Zed\\other.txt");
        scope_and_inventory(&s, "Work");
        // Split the scope so the question is about a branch, not the whole scope.
        let scope_question = current(&s)["question"].clone();
        edit(&s, "split-work", op(&scope_question, "split")).unwrap();
        let question = current(&s)["question"].clone();
        assert!(question["path"].as_str().unwrap().ends_with("Alpha"), "{question}");
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&elsewhere, "changed elsewhere").unwrap();
        watched(&s, &elsewhere, "modified");
        assert_eq!(current(&s)["question"]["id"], question["id"], "Zed is due, Alpha is not");
        assert_eq!(reread_due(&s), 1);
        let after = current(&s);
        assert_eq!(after["question"]["id"], question["id"], "{after}");
        edit(&s, "answer-alpha", answer(&question, "last-moment")).unwrap();
    }

    #[test]
    fn question_identifier_changes_when_target_metadata_changes_without_an_observation() {
        let s = fixture();
        let leaf = write(&s, "Work\\Child\\change.txt");
        scope_and_inventory(&s, "Work\\Child");
        let folder = current(&s)["question"].clone();
        edit(&s, "split-folder", op(&folder, "split")).unwrap();
        let file = current(&s)["question"].clone();
        assert_eq!(file["kind"], "file");
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&leaf, "a larger changed source").unwrap();
        let refreshed = current(&s)["question"].clone();
        assert_ne!(file["id"], refreshed["id"]);
        assert!(edit(&s, "old-file-answer", answer(&file, "last-moment")).is_err());
    }

    #[test]
    fn pending_manual_backups_need_an_explicit_confirmation_and_survive_deferral() {
        let s = fixture();
        let leaf = write(&s, "Work\\Child\\keep.txt");
        let work = Path::new(&s.volumes[0].root)
            .join("Work")
            .to_string_lossy()
            .into_owned();
        edit(
            &s,
            "manual-intent",
            json!({"type":"classify","path":work,"status":"manual-pending"}),
        )
        .unwrap();
        scope_and_inventory(&s, "Work");
        let next = current(&s);
        assert_eq!(next["manualPending"], 1);
        assert_eq!(next["question"]["manualConfirmation"], true);
        assert_eq!(next["question"]["status"], "manual-confirmed");
        let question = next["question"].clone();
        edit(&s, "later", op(&question, "defer")).unwrap();
        let later = current(&s);
        assert_eq!(later["phase"], "complete");
        assert_eq!(later["manualPending"], 1);
        assert_eq!(later["deferred"], 1);
        edit(
            &s,
            "bring-back",
            json!({"type":"assist","action":"restore"}),
        )
        .unwrap();

        let revision = document(&s).unwrap()["revision"].as_u64().unwrap();
        run_mutation_as(
            &s,
            revision,
            "agent-confirmation-proposal".into(),
            json!({"type":"classify","path":work,"status":"manual-confirmed"}),
            MutationOrigin::Agent {
                basis: "assistant_suggestion".into(),
                reason: "Synthetic recommendation only".into(),
            },
        )
        .unwrap();
        let doc = document(&s).unwrap();
        let (_, _, key) = filesystem::locate(&work, &s.volumes).unwrap();
        assert_eq!(doc["decisions"][&key]["status"], "manual-pending");
        assert_eq!(current(&s)["question"]["id"], question["id"]);

        edit(
            &s,
            "user-confirms-manual",
            answer(&question, "manual-confirmed"),
        )
        .unwrap();
        let done = current(&s);
        assert_eq!(done["phase"], "question");
        assert_eq!(done["manualPending"], 0);
        assert_eq!(
            crate::details_service(&s, leaf).unwrap()["effective"]["status"],
            "attention"
        );
    }

    #[test]
    fn inherited_manual_intent_is_accounted_for_inside_a_narrower_interview_scope() {
        let s = fixture();
        write(&s, "Work\\Child\\keep.txt");
        let work = Path::new(&s.volumes[0].root)
            .join("Work")
            .to_string_lossy()
            .into_owned();
        edit(
            &s,
            "manual-parent-intent",
            json!({"type":"classify","path":work,"status":"manual-pending"}),
        )
        .unwrap();
        scope_and_inventory(&s, "Work\\Child");
        let next = current(&s);
        assert_eq!(next["manualPending"], 1);
        assert_eq!(next["question"]["manualConfirmation"], true);
        assert!(next["question"]["path"]
            .as_str()
            .unwrap()
            .ends_with("\\Child"));
    }
    use crate::{run_mutation, run_mutation_as, tests::fixture, MutationOrigin};
    use std::{
        fs, thread,
        time::{Duration, Instant},
    };

    fn edit(s: &AppState, id: &str, operation: Value) -> Result<Value, String> {
        let revision = document(s)?["revision"].as_u64().unwrap();
        run_mutation(s, revision, id.into(), operation)
    }

    fn current(s: &AppState) -> Value {
        snapshot(s, &document(s).unwrap()).unwrap()
    }

    fn op(question: &Value, action: &str) -> Value {
        json!({"type":"assist","action":action,"path":question["path"],"questionId":question["id"]})
    }

    fn answer(question: &Value, status: &str) -> Value {
        json!({"type":"assistAnswer","path":question["path"],"questionId":question["id"],"status":status})
    }

    /// What the watcher does with a change event.
    fn watched(s: &AppState, path: &str, kind: &str) {
        s.index.note_change(path).unwrap();
        s.audit.record_watch_change(path, kind).unwrap();
    }

    /// Read every folder due after a change now, without the settle delay.
    fn reread_due(s: &AppState) -> usize {
        let db = s.index.connect().unwrap();
        let mut total = 0;
        loop {
            db.execute("UPDATE refresh_due SET not_before=''", []).unwrap();
            let handled = s.index.refresh_due_batch(&s.volumes).unwrap();
            if handled == 0 {
                return total;
            }
            total += handled;
        }
    }

    fn write(s: &AppState, relative: &str) -> String {
        let path = Path::new(&s.volumes[0].root).join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "fixture bytes").unwrap();
        path.to_string_lossy().into_owned()
    }

    fn scope_and_inventory(s: &AppState, relative: &str) {
        let scope = Path::new(&s.volumes[0].root)
            .join(relative)
            .to_string_lossy()
            .into_owned();
        edit(
            s,
            "scope",
            json!({"type":"assist","action":"scope","path":scope}),
        )
        .unwrap();
        assert_eq!(current(s)["phase"], "needs-scan");
        run_inventory(s, scope, true);
    }

    fn run_inventory(s: &AppState, scope: String, include_generated: bool) {
        s.index.start(vec![scope], s.volumes.clone(), false, include_generated).unwrap();
        let started = Instant::now();
        while s.index.running.load(Ordering::SeqCst) {
            assert!(started.elapsed() < Duration::from_secs(15));
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(scan_state(s).unwrap()["status"], "complete");
    }

    #[test]
    fn completed_branch_is_reviewable_while_another_branch_is_active() {
        let s = fixture();
        write(&s, r"Ready\keep.txt");
        write(&s, r"Work\Child\pending.txt");
        let root = &s.volumes[0].root;
        let ready = format!("{root}\\Ready");
        let work = format!("{root}\\Work");
        edit(&s, "early-scope", json!({"type":"assist","action":"scope","path":root})).unwrap();
        run_inventory(&s, root.clone(), false);
        let db = s.index.connect().unwrap();
        db.execute("UPDATE queue SET state='working' WHERE path=?1", [&work]).unwrap();
        db.execute("UPDATE meta SET value=json_set(value,'$.status','running','$.finishedAt',null) WHERE key='scan'", []).unwrap();
        let first = current(&s);
        assert_eq!(first["scan"]["status"], "running");
        assert_eq!(first["phase"], "question", "{first}");
        assert_eq!(first["question"]["path"], ready);

        db.execute("UPDATE queue SET state='done' WHERE path=?1", [&work]).unwrap();
        assert_eq!(current(&s)["question"]["id"], first["question"]["id"]);
        thread::sleep(Duration::from_millis(3));
        watched(&s, &format!("{ready}\\keep.txt"), "modified");
        assert_eq!(edit(&s, "stale-early-answer", answer(&first["question"], "last-moment")).unwrap_err(), QUESTION_CHANGED);
        assert!(document(&s).unwrap()["decisions"].as_object().unwrap().is_empty());
    }

    #[test]
    fn an_offered_question_stays_while_more_branches_and_the_inventory_finish() {
        let s = fixture();
        write(&s, r"Zed\keep.txt");
        write(&s, r"Alpha\keep.txt");
        write(&s, r"Work\Child\pending.txt");
        let root = s.volumes[0].root.clone();
        edit(&s, "scope", json!({"type":"assist","action":"scope","path":root})).unwrap();
        run_inventory(&s, root.clone(), false);
        let finished = scan_state(&s).unwrap()["finishedAt"].clone();
        let db = s.index.connect().unwrap();
        let set_state = |path: &str, state: &str| {
            db.execute("UPDATE queue SET state=?2 WHERE path=?1", params![format!("{root}\\{path}"), state]).unwrap();
        };
        set_state("Alpha", "working");
        set_state("Work", "working");
        db.execute("UPDATE meta SET value=json_set(value,'$.status','running','$.finishedAt',null) WHERE key='scan'", []).unwrap();
        let first = current(&s)["question"].clone();
        assert_eq!(first["path"], format!("{root}\\Zed"), "{first}");

        // Branches that finish later, Alpha before Zed by name, queue behind the offered question.
        set_state("Alpha", "done");
        assert_eq!(current(&s)["question"]["id"], first["id"]);
        set_state("Work", "done");
        assert_eq!(current(&s)["question"]["id"], first["id"]);
        // So does the end of the inventory, whose own order would ask about Alpha first.
        db.execute("UPDATE meta SET value=json_set(value,'$.status','complete','$.finishedAt',?1) WHERE key='scan'",
            [finished.as_str().unwrap()]).unwrap();
        let after = current(&s);
        assert_eq!(after["question"]["id"], first["id"], "{after}");

        // Answering it yields the next question.
        edit(&s, "answer-zed", answer(&first, "last-moment")).unwrap();
        let next = current(&s)["question"].clone();
        assert!(next.is_object() && next["path"] != first["path"], "{next}");
        assert_eq!(current(&s)["question"]["id"], next["id"]);
    }

    #[test]
    fn an_answer_refused_for_a_newer_saved_state_says_what_happened_to_its_question() {
        let s = fixture();
        write(&s, r"Work\Child\keep.txt");
        write(&s, r"Other\keep.txt");
        scope_and_inventory(&s, "Work");
        let question = current(&s)["question"].clone();
        let opened = document(&s).unwrap()["revision"].as_u64().unwrap();

        // Something unrelated was saved: the answer is refused and says so.
        edit(&s, "elsewhere", json!({"type":"classify","path":format!("{}\\Other",s.volumes[0].root),"status":"migrate-now"})).unwrap();
        let before = document(&s).unwrap();
        assert_eq!(run_mutation(&s, opened, "late-answer".into(), answer(&question, "erase")).unwrap_err(), SAVED_MEANWHILE);
        assert_eq!(run_mutation(&s, opened, "late-skip".into(), op(&question, "defer")).unwrap_err(), SAVED_MEANWHILE);
        assert_eq!(document(&s).unwrap(), before, "nothing was applied or retried");

        // An agent decided the asked folder meanwhile: the question reads as already answered.
        let revision = before["revision"].as_u64().unwrap();
        run_mutation_as(&s, revision, "agent-decides".into(), json!({"type":"classify","path":question["path"],"status":"migrate-now"}),
            MutationOrigin::Agent { basis: "user_instruction".into(), reason: "The user asked to migrate Work now".into() }).unwrap();
        let decided = document(&s).unwrap();
        assert_eq!(run_mutation(&s, opened, "late-answer-2".into(), answer(&question, "erase")).unwrap_err(), ALREADY_ANSWERED);
        assert_eq!(document(&s).unwrap(), decided);

        // Other saves keep the general message.
        let refused = run_mutation(&s, opened, "late-mark".into(), json!({"type":"classify","path":question["path"],"status":"erase"})).unwrap_err();
        assert!(refused.starts_with("The app has newer saved state."), "{refused}");
    }

    #[test]
    fn a_branch_change_replaces_the_offered_question_and_refuses_its_answer() {
        let s = fixture();
        write(&s, r"Alpha\keep.txt");
        write(&s, r"Zed\keep.txt");
        write(&s, r"Work\Child\pending.txt");
        let root = s.volumes[0].root.clone();
        edit(&s, "scope", json!({"type":"assist","action":"scope","path":root})).unwrap();
        run_inventory(&s, root.clone(), false);
        let db = s.index.connect().unwrap();
        db.execute("UPDATE queue SET state='working' WHERE path=?1", [format!("{root}\\Work")]).unwrap();
        db.execute("UPDATE meta SET value=json_set(value,'$.status','running','$.finishedAt',null) WHERE key='scan'", []).unwrap();
        let first = current(&s)["question"].clone();
        assert_eq!(first["path"], format!("{root}\\Alpha"), "{first}");
        thread::sleep(Duration::from_millis(3));
        watched(&s, &format!("{root}\\Alpha\\keep.txt"), "modified");
        let replaced = current(&s)["question"].clone();
        assert_eq!(replaced["path"], format!("{root}\\Zed"), "{replaced}");
        let before = document(&s).unwrap();
        assert_eq!(edit(&s, "stale-answer", answer(&first, "erase")).unwrap_err(), QUESTION_CHANGED);
        assert_eq!(document(&s).unwrap(), before);
    }

    /// A Ready branch whose inventory finished while another branch is still being scanned.
    fn early_ready_question(s: &AppState) -> (String, Value) {
        write(s, r"Ready\keep.txt");
        write(s, r"Work\Child\pending.txt");
        let root = &s.volumes[0].root;
        edit(s, "early-scope", json!({"type":"assist","action":"scope","path":root})).unwrap();
        run_inventory(s, root.clone(), false);
        let db = s.index.connect().unwrap();
        db.execute("UPDATE queue SET state='working' WHERE path=?1", [&format!("{root}\\Work")]).unwrap();
        db.execute("UPDATE meta SET value=json_set(value,'$.status','running','$.finishedAt',null) WHERE key='scan'", []).unwrap();
        let view = current(s);
        assert_eq!(view["scan"]["status"], "running");
        assert_eq!(view["earlyBranch"], format!("{root}\\Ready"), "{view}");
        (format!("{root}\\Ready"), view["question"].clone())
    }

    #[test]
    fn an_early_question_accepts_every_decision_like_any_other_question() {
        for status in ["erase", "redownload", "on-external"] {
            let s = fixture();
            let (ready, question) = early_ready_question(&s);
            let agent_answer = json!({"basis":"user_instruction","operation":answer(&question, status)});
            assert!(crate::agent_approval::sensitivity(&s, "mutate", &agent_answer).unwrap().is_some(),
                "{status}: an agent's answer still waits for the owner's click");
            let saved = edit(&s, &format!("early-{status}"), answer(&question, status)).unwrap();
            let key = filesystem::locate(&ready, &s.volumes).unwrap().2;
            assert_eq!(saved["decisions"][&key]["status"], status);
            assert_eq!(saved["decisions"][&key]["provenance"]["kind"], "manual-ui");
            let event = saved["history"].as_array().unwrap().last().unwrap();
            assert_eq!(event["type"], "classify");
            assert_eq!(event["assistanceQuestion"]["id"], question["id"]);
            // A second answer to the same question is refused and saves nothing.
            let before = document(&s).unwrap();
            assert_eq!(edit(&s, "second-answer", answer(&question, "last-moment")).unwrap_err(), ALREADY_ANSWERED);
            assert_eq!(document(&s).unwrap(), before);
            if status == "on-external" {
                assert_eq!(crate::details_service(&s, ready.clone()).unwrap()["effective"]["status"], "on-external",
                    "current right after the answer, as from the folder list");
                thread::sleep(Duration::from_millis(5));
                let added = write(&s, r"Ready\later.txt");
                s.audit.record_watch_change(&added, "created").unwrap();
                assert_eq!(crate::details_service(&s, ready.clone()).unwrap()["effective"]["status"], "attention",
                    "new content under an Already on F: answer asks for review");
            }
            // Undo restores the earlier state, and the question can be asked again.
            edit(&s, "undo-answer", json!({"type":"undo"})).unwrap();
            assert!(document(&s).unwrap()["decisions"][&key].is_null());
            if status != "on-external" {
                let again = current(&s);
                assert_eq!(again["question"]["path"], ready, "{again}");
                edit(&s, "answer-again", answer(&again["question"], "migrate-now")).unwrap();
            }
        }
    }

    #[test]
    fn an_answer_the_owner_already_gave_cannot_be_applied_again_by_an_agent_approval() {
        let s = fixture();
        let (_, question) = early_ready_question(&s);
        let request = json!({"basis":"user_instruction","reason":"The user asked to erase Ready",
            "operation":answer(&question, "erase")});
        let held = crate::agent_approval::gate(&s, "mutate", &request).unwrap().hold.unwrap();
        s.approvals.resolve(held["approvalId"].as_str().unwrap(), true).unwrap();
        edit(&s, "owner-answers-first", answer(&question, "last-moment")).unwrap();
        let mut repeat = request.clone();
        repeat["approvalId"] = held["approvalId"].clone();
        let gated = crate::agent_approval::gate(&s, "mutate", &repeat).unwrap();
        assert!(gated.hold.is_none());
        let before = document(&s).unwrap();
        let refused = crate::run_mutation_with(&s, before["revision"].as_u64().unwrap(), "agent-late-answer".into(),
            gated.params["operation"].clone(), MutationOrigin::Agent { basis: "user_instruction".into(),
                reason: "The user asked to erase Ready".into() }, &gated.extension).unwrap_err();
        assert_eq!(refused, ALREADY_ANSWERED);
        assert_eq!(document(&s).unwrap(), before, "nothing was applied twice");
    }

    #[test]
    fn a_folder_question_counts_the_decisions_saved_inside_it() {
        let s = fixture();
        let inside = write(&s, r"Work\Child\keep.txt");
        let child = format!("{}\\Work\\Child", s.volumes[0].root);
        edit(&s, "child-mark", json!({"type":"classify","path":child,"status":"migrate-now"})).unwrap();
        edit(&s, "leaf-mark", json!({"type":"classify","path":inside,"status":"manual-pending"})).unwrap();
        edit(&s, "leaf-note", json!({"type":"note","path":format!("{child}\\other"),"notes":"a note is not a decision"})).ok();
        scope_and_inventory(&s, "Work");
        let question = current(&s)["question"].clone();
        assert!(question["path"].as_str().unwrap().ends_with("\\Work"), "{question}");
        assert_eq!(question["childDecisions"], json!({"total":2,"statuses":{"migrate-now":1,"manual-pending":1}}));
    }

    #[test]
    fn inaccessible_mark_is_rejected_before_save_without_changing_other_marks() {
        let s = fixture();
        let missing = format!("{}\\Missing", s.volumes[0].root);
        let work = format!("{}\\Work", s.volumes[0].root);
        let before = document(&s).unwrap();
        let error = edit(&s, "missing-mark", json!({"type":"classify","path":missing,"status":"last-moment"})).unwrap_err();
        assert!(error.starts_with("Mark rejected before save: "), "{error}");
        assert_eq!(document(&s).unwrap(), before);
        let saved = edit(&s, "reachable-mark", json!({"type":"classify","path":work,"status":"last-moment"})).unwrap();
        assert_eq!(saved["decisions"].as_object().unwrap().len(), 1);
    }

    #[test]
    fn default_inventory_keeps_generated_branches_out_of_questions_until_requested() {
        let s = fixture();
        for file in [
            r"Work\node_modules\dependency\package.js",
            r"Work\build\handwritten.txt",
            r"Work\app\build\CMakeCache.txt",
            r"Work\app\build\CMakeFiles\generated.txt",
            r"Work\app\target\CACHEDIR.TAG",
            r"Work\app\target\.rustc_info.json",
            r"Work\app\.next\chunk.js",
        ] {
            write(&s, file);
        }
        let scope = Path::new(&s.volumes[0].root).join("Work").to_string_lossy().into_owned();
        edit(&s, "filtered-scope", json!({"type":"assist","action":"scope","path":scope})).unwrap();
        run_inventory(&s, scope.clone(), false);
        let filtered = current(&s);
        assert_eq!(filtered["scan"]["skippedGenerated"], 4);
        assert_eq!(filtered["skippedGenerated"], 4);
        assert_eq!(filtered["gaps"], 4);
        assert_eq!(filtered["files"], 1);
        let handwritten = Path::new(&scope).join("build").to_string_lossy().into_owned();
        assert_eq!(filtered["question"]["path"], handwritten);

        let generated = Path::new(&scope).join("node_modules").join("dependency")
            .to_string_lossy().into_owned();
        edit(&s, "generated-scope", json!({"type":"assist","action":"scope","path":generated})).unwrap();
        assert_eq!(current(&s)["phase"], "needs-scan");
        run_inventory(&s, generated, true);
        let included = current(&s);
        assert_eq!(included["scan"]["includeGenerated"], true);
        assert_eq!(included["skippedGenerated"], 0);
        assert_eq!(included["files"], 1);
        assert_eq!(included["phase"], "question");
    }

    #[test]
    fn preserve_nested_exception_and_require_an_explicit_override_for_redownload() {
        let s = fixture();
        let patch = write(&s, "Work\\Project\\node_modules\\patches\\unique.patch");
        write(&s, "Work\\Project\\node_modules\\Installed\\dep.js");
        scope_and_inventory(&s, "Work");
        let first = current(&s)["question"].clone();
        assert!(first["path"].as_str().unwrap().ends_with("\\patches"));
        assert_eq!(first["status"], "last-moment");
        edit(&s, "keep-patch", answer(&first, "last-moment")).unwrap();

        let cache = current(&s)["question"].clone();
        let cache_path = cache["path"].as_str().unwrap();
        assert!(cache_path.ends_with("\\node_modules"));
        let revision = document(&s).unwrap()["revision"].as_u64().unwrap();
        run_mutation_as(
            &s,
            revision,
            "codex-suggestion".into(),
            json!({"type":"classify","path":cache_path,"status":"redownload"}),
            MutationOrigin::Agent {
                basis: "assistant_suggestion".into(),
                reason: "Fixture metadata indicates an install recipe; verify local patches."
                    .into(),
            },
        )
        .unwrap();
        let refreshed = current(&s)["question"].clone();
        assert_eq!(refreshed["agentStatus"], "redownload");
        assert_eq!(refreshed["status"], "last-moment");
        assert_ne!(refreshed["id"], cache["id"]);
        assert!(edit(&s, "stale-answer", answer(&cache, "redownload")).is_err());

        let updated = edit(&s, "owner-confirmed", answer(&refreshed, "redownload")).unwrap();
        let entry = filesystem::inspect(Path::new(&patch));
        assert_eq!(
            crate::recorded_effective(&s, &updated, &entry)["status"],
            "last-moment"
        );
        assert_eq!(
            updated["history"].as_array().unwrap().last().unwrap()["assistanceQuestion"]["id"],
            refreshed["id"]
        );
        assert!(Path::new(&patch).is_file());
        let undone = edit(&s, "undo-cache", json!({"type":"undo"})).unwrap();
        let (_, _, key) = filesystem::locate(cache_path, &s.volumes).unwrap();
        assert!(undone["decisions"].get(key).is_none());
        assert_eq!(current(&s)["question"]["path"], cache_path);
    }

    #[test]
    fn deferred_exception_blocks_ancestor_grouping_and_can_be_restored() {
        let s = fixture();
        write(&s, "Work\\Project\\node_modules\\patches\\unique.patch");
        write(&s, "Work\\Project\\node_modules\\Installed\\dep.js");
        scope_and_inventory(&s, "Work");
        let first = current(&s)["question"].clone();
        edit(&s, "defer-patches", op(&first, "defer")).unwrap();
        let next = current(&s);
        assert_eq!(next["deferred"], 1);
        assert!(next["question"]["path"]
            .as_str()
            .unwrap()
            .ends_with("\\Installed"));
        edit(
            &s,
            "restore-deferred",
            json!({"type":"assist","action":"restore"}),
        )
        .unwrap();
        assert_eq!(current(&s)["question"]["id"], first["id"]);
    }

    #[test]
    fn split_reviews_files_and_does_not_group_an_inventory_gap() {
        let s = fixture();
        let loose = write(&s, "Work\\Project\\unique.txt");
        let hidden = write(&s, "Work\\Project\\Unknown\\hidden.txt");
        scope_and_inventory(&s, "Work");
        let db = s.index.connect().unwrap();
        let unknown = Path::new(&hidden).parent().unwrap().to_str().unwrap();
        db.execute(
            "UPDATE directories SET problem='synthetic inaccessible folder' WHERE path=?1",
            [unknown],
        )
        .unwrap();
        let view = current(&s);
        assert_eq!(view["gaps"], 1);
        let first = view["question"].clone();
        assert!(first["path"].as_str().unwrap().ends_with("\\Child"));
        edit(&s, "keep-child", answer(&first, "last-moment")).unwrap();
        assert_eq!(current(&s)["question"]["path"], loose);
        edit(
            &s,
            "keep-loose",
            answer(&current(&s)["question"], "migrate-now"),
        )
        .unwrap();
        let done = current(&s);
        assert_eq!(done["phase"], "complete");
        assert_eq!(done["gaps"], 1);
        assert_eq!(done["files"], 1);
    }

    #[test]
    fn choosing_review_children_removes_the_parent_question() {
        let s = fixture();
        let file = write(&s, "Work\\unique.txt");
        scope_and_inventory(&s, "Work");
        let first = current(&s)["question"].clone();
        assert!(first["path"].as_str().unwrap().ends_with("\\Work"));
        edit(&s, "split-scope", op(&first, "split")).unwrap();
        let child = current(&s)["question"].clone();
        assert!(child["path"].as_str().unwrap().ends_with("\\Child"));
        edit(&s, "keep-child", answer(&child, "last-moment")).unwrap();
        assert_eq!(current(&s)["question"]["path"], file);
    }

    #[test]
    fn entries_whose_names_cannot_be_saved_are_never_asked_about() {
        let s = fixture();
        let normal = write(&s, "Work\\Odd\\normal.txt");
        let odd = Path::new(&normal).parent().unwrap().to_str().unwrap().to_string();
        // Windows accepts these names only through a verbatim path; no decision can be saved for them.
        std::fs::write(format!(r"\\?\{odd}\trailing-dot."), b"bad").unwrap();
        std::fs::create_dir(format!(r"\\?\{odd}\trailing-space ")).unwrap();
        std::fs::write(format!(r"\\?\{odd}\trailing-space \inside.txt"), b"bad").unwrap();
        scope_and_inventory(&s, "Work");
        let mut asked = Vec::new();
        for step in 0..8 {
            let view = current(&s);
            if view["phase"] != "question" {
                break;
            }
            let question = view["question"].clone();
            let path = question["path"].as_str().unwrap().to_string();
            asked.push(path.clone());
            assert!(filesystem::normalize(&path).is_ok(), "asked about {path}");
            let operation = if question["kind"] == "folder" { op(&question, "split") } else { answer(&question, "last-moment") };
            edit(&s, &format!("step-{step}"), operation).unwrap();
        }
        assert!(asked.contains(&normal), "{asked:?}");
        let done = current(&s);
        assert_eq!(done["phase"], "complete", "{asked:?}");
        // The scope summary still counts them: the file among its files, and the folder
        // (which the inventory cannot enumerate) as a coverage gap.
        assert_eq!(done["files"], 2, "{done}");
        assert_eq!(done["gaps"], 1, "{done}");
    }
}
