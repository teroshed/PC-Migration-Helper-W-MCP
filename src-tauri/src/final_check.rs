//! On-demand read-only assessment of the saved plan. Issues are streamed to a private
//! delete-on-close file so a drive-sized report can be paged without growing memory.
mod evidence;
use crate::{
    copy_queue,
    filesystem::{self, Volume},
    store::{error, hash, now},
    AppState, Shared,
};
use serde_json::{json, Value};
use std::{
    cell::RefCell,
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{BufRead, BufReader, BufWriter, Seek, SeekFrom, Write},
    os::windows::fs::OpenOptionsExt,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tauri::State;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_DELETE_ON_CLOSE, FILE_FLAG_OPEN_REPARSE_POINT,
};

const SAMPLES: usize = 12;
const PAGE: usize = 50;

struct Run {
    view: Value,
    cancel: Arc<AtomicBool>,
    log: Arc<Mutex<File>>,
    signature: String,
    checked_revision: u64,
    journal_hash: String,
    destination: Volume,
    policies: HashMap<String, bool>,
    overrides: std::collections::HashSet<String>,
    changed: Option<String>,
}

#[derive(Default)]
pub(crate) struct Runtime {
    job: Mutex<Option<Run>>,
    active: AtomicBool,
}

impl Runtime {
    pub(crate) fn active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
    pub(crate) fn interrupt(&self) {
        if let Ok(guard) = self.job.lock() {
            if let Some(r) = guard.as_ref() {
                r.cancel.store(true, Ordering::Release);
            }
        }
    }
    pub(crate) fn observe(&self, events: &[crate::watcher::WatchEvent]) {
        use crate::watcher::WatchEvent;
        let Ok(mut guard) = self.job.lock() else {
            return;
        };
        let Some(run) = guard.as_mut() else { return };
        if run.changed.is_some()
            || !matches!(run.view["phase"].as_str(), Some("running" | "complete"))
        {
            return;
        }
        for event in events {
            let reason=match event {
                WatchEvent::Changed{path,..} if relevant(&run.policies,&run.overrides,path)=>format!("A reviewed source changed at {path}. Run Final check again."),
                WatchEvent::RescanRequired{root,..}|WatchEvent::Unavailable{root,..}=>format!("Source monitoring was interrupted for {root}. Run Final check again after monitoring resumes."),
                _=>continue,
            };
            run.changed = Some(reason);
            break;
        }
    }
}

fn relevant(
    policies: &HashMap<String, bool>,
    overrides: &std::collections::HashSet<String>,
    path: &str,
) -> bool {
    let path = path.to_lowercase();
    if overrides.contains(&path) {
        return true;
    }
    for ancestor in Path::new(&path).ancestors() {
        if let Some(omitted) = policies.get(ancestor.to_string_lossy().as_ref()) {
            return !omitted;
        }
    }
    true
}

fn plan_signature(doc: &Value) -> String {
    let plan = json!([
        doc["decisions"],
        doc["assistance"]["deferred"],
        doc["mirrorBindings"],
        doc["mirrorConfirmations"],
        doc["copyOperations"]
    ]);
    hash(plan.to_string().as_bytes())
}

fn journal(s: &AppState) -> Result<(Value, String), String> {
    let guard = s.store.lock().map_err(error)?;
    let store = guard.as_ref().ok_or("The saved journal is unavailable.")?;
    if let Some(problem) = &store.problem {
        return Err(problem.clone());
    }
    let digest = store.checked_disk_hash()?;
    Ok((store.doc.clone(), digest))
}

fn work_state(s: &AppState) -> Result<(), String> {
    if s.copy_queue.status()?["running"] == true {
        return Err("A copy is running. Let it finish or pause it before Final check.".into());
    }
    if s.mirrors.active()? {
        return Err(
            "A mirror comparison is still running. Wait for its result before Final check.".into(),
        );
    }
    Ok(())
}

fn policies(
    doc: &Value,
    volumes: &[Volume],
) -> (HashMap<String, bool>, std::collections::HashSet<String>) {
    let mut result = HashMap::new();
    let mut ancestors = std::collections::HashSet::new();
    for d in doc["decisions"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.values())
        .filter(|d| d["noteOnly"] != true)
    {
        let (Some(volume), Some(relative)) = (
            volumes.iter().find(|v| d["volumeId"] == v.id),
            d["relativePath"].as_str(),
        ) else {
            continue;
        };
        let path = if relative.is_empty() {
            volume.root.clone()
        } else {
            Path::new(&volume.root)
                .join(relative)
                .to_string_lossy()
                .into_owned()
        };
        let Ok(path) = filesystem::normalize(&path) else {
            continue;
        };
        if !filesystem::under(&path, &volume.root) {
            continue;
        }
        let path = path.to_lowercase();
        let omitted = matches!(d["status"].as_str(), Some("redownload" | "erase"));
        if !omitted {
            ancestors.extend(
                Path::new(&path)
                    .ancestors()
                    .map(|p| p.to_string_lossy().into_owned()),
            );
        }
        result.insert(path, omitted);
    }
    (result, ancestors)
}

fn open_log(s: &AppState, id: &str) -> Result<File, String> {
    let _guards = copy_queue::guard_copy_state_directory(&s.runtime)?;
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .share_mode(0)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(s.runtime.join(format!("final-check-{id}.jsonl")))
        .map_err(error)
}

fn start(s: &Shared) -> Result<Value, String> {
    let _admission = s.background.start_guard()?;
    if s.final_check.active() {
        return Err("A Final check is already running.".into());
    }
    work_state(s)?;
    let (doc, journal_hash) = journal(s)?;
    let destination = crate::copy_destination(s);
    let mut random = [0u8; 16];
    getrandom::fill(&mut random).map_err(error)?;
    let id = hash(&random);
    let log = Arc::new(Mutex::new(open_log(s, &id)?));
    let writer = log.lock().map_err(error)?.try_clone().map_err(error)?;
    let cancel = Arc::new(AtomicBool::new(false));
    let signature = plan_signature(&doc);
    let revision = doc["revision"]
        .as_u64()
        .ok_or("Missing journal revision.")?;
    let (policies, overrides) = policies(&doc, &s.volumes);
    let view = json!({"phase":"running","verdict":null,"runId":id,"startedAt":now(),"finishedAt":null,"stage":"coverage",
        "currentPath":"","entriesReviewed":0,"filesChecked":0,"bytesCompared":0,"basisRevision":revision,"problem":null,
        "fixture":s.fixture,"physicalDestination":"unverified","destination":destination,"volumeRoots":s.volumes.iter().map(|v|&v.root).collect::<Vec<_>>(),
        "issues":[],"exclusions":[],"counts":{"issues":0,"blockers":0,"manualAssertions":0,"manualVerified":0,"redownload":0,"erase":0,"files":0,"directories":0,"transferFiles":0,"filesChecked":0,"bytesCompared":0}});
    *s.final_check.job.lock().map_err(error)? = Some(Run {
        view: view.clone(),
        cancel: cancel.clone(),
        log,
        signature,
        checked_revision: revision,
        journal_hash: journal_hash.clone(),
        destination: destination.clone(),
        policies,
        overrides,
        changed: None,
    });
    s.final_check.active.store(true, Ordering::Release);
    let shared = s.clone();
    let spawned = std::thread::Builder::new()
        .name("migration-final-check".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                execute(&shared, &doc, &journal_hash, &destination, &cancel, writer)
            }))
            .unwrap_or_else(|_| {
                Err("Final check stopped unexpectedly. Retry from the beginning.".into())
            });
            finish(&shared, &cancel, result);
        });
    if let Err(e) = spawned {
        finish(s, &AtomicBool::new(false), Err(error(&e)));
        return Err(format!("Could not start Final check. {e}"));
    }
    Ok(view)
}

fn update(s: &AppState, edit: impl FnOnce(&mut Value)) -> Result<(), String> {
    let mut guard = s.final_check.job.lock().map_err(error)?;
    edit(&mut guard.as_mut().ok_or("No current Final check.")?.view);
    Ok(())
}

struct Issues {
    out: BufWriter<File>,
    samples: Vec<Value>,
    total: u64,
    manual: u64,
}
impl Issues {
    fn add(&mut self, kind: &str, path: &str, detail: &str, action: &str) -> Result<(), String> {
        let issue = json!({"kind":kind,"path":path,"detail":detail,"action":action});
        serde_json::to_writer(&mut self.out, &issue).map_err(error)?;
        self.out.write_all(b"\n").map_err(error)?;
        self.total += 1;
        if kind == "manual-assertion" {
            self.manual += 1;
        }
        if self.samples.len() < SAMPLES {
            self.samples.push(issue);
        }
        Ok(())
    }
}

/// Bracket the disk reads with Windows notifications. A lost notification, an
/// unavailable root, or a relevant change invalidates the point-in-time result.
struct Witness {
    handle: crate::watcher::WatchHandle,
    roots: Vec<String>,
    initial: Vec<Option<u64>>,
}

impl Witness {
    fn start(
        s: &AppState,
        doc: &Value,
        dest: &Volume,
        cancel: &AtomicBool,
    ) -> Result<Self, String> {
        let mut roots = s
            .volumes
            .iter()
            .filter(|v| v.available)
            .map(|v| v.root.clone())
            .collect::<Vec<_>>();
        if dest.available {
            roots.push(dest.root.clone());
        }
        let (policy, overrides) = policies(doc, &s.volumes);
        let handle = crate::watcher::start_filtered(
            roots.clone(),
            s.exclusions.clone(),
            Arc::new(|_| {}),
            Some(Arc::new(move |path| relevant(&policy, &overrides, path))),
        )?;
        let mut result = Self {
            handle,
            roots,
            initial: Vec::new(),
        };
        result.initial = result.positions(cancel);
        Ok(result)
    }
    fn positions(&self, cancel: &AtomicBool) -> Vec<Option<u64>> {
        // A completion may be signalled while its reader discards a normal excluded
        // event. Allow it to settle, without accepting any lost or changed sequence.
        let until = Instant::now() + Duration::from_millis(750);
        loop {
            let entries = (0..self.roots.len())
                .map(|i| {
                    self.handle
                        .evidence_position(i)
                        .filter(|position| position.continuous)
                        .map(|position| position.sequence)
                })
                .collect::<Vec<_>>();
            if entries.iter().all(Option::is_some)
                || cancel.load(Ordering::Acquire)
                || Instant::now() >= until
            {
                return entries;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }
    fn finish(&self, cancel: &AtomicBool, issues: &mut Issues) -> Result<(), String> {
        for ((root, start), end) in self
            .roots
            .iter()
            .zip(&self.initial)
            .zip(self.positions(cancel))
        {
            if start.is_none() || end.is_none() {
                issues.add("monitor-unavailable",root,"Could not continuously monitor this volume throughout Final check.","Reconnect the volume, close applications writing to it, and run Final check again.")?;
            } else if *start != end {
                issues.add(
                    "changed-during-check",
                    root,
                    "A relevant file or folder on this volume changed during Final check.",
                    "Finish any pending writes and run Final check again.",
                )?;
            }
        }
        Ok(())
    }
}

fn execute(
    s: &AppState,
    doc: &Value,
    journal_hash: &str,
    dest: &Volume,
    cancel: &AtomicBool,
    writer: File,
) -> Result<(), String> {
    let issues = RefCell::new(Issues {
        out: BufWriter::new(writer),
        samples: Vec::new(),
        total: 0,
        manual: 0,
    });
    let witness = Witness::start(s, doc, dest, cancel);
    if let Err(reason) = &witness {
        issues.borrow_mut().add(
            "monitor-unavailable",
            "",
            "Continuous change monitoring could not start.",
            &format!("Check the configured volumes and retry. {reason}"),
        )?;
    }
    let mut published = None;
    let coverage = crate::final_coverage::assess(
        s,
        doc,
        cancel,
        |path, entries| {
            if should_publish(&mut published) {
                let _ = update(s, |v| {
                    v["currentPath"] = json!(path);
                    v["entriesReviewed"] = json!(entries);
                });
            }
        },
        |kind, path, detail, action| issues.borrow_mut().add(kind, path, detail, action),
    )?;
    if cancel.load(Ordering::Acquire) {
        return Err("Cancelled.".into());
    }
    let cov = serde_json::to_value(&coverage).map_err(error)?;
    update(s, |v| {
        v["stage"] = json!("transfers");
        v["currentPath"] = Value::Null;
        for name in [
            "files",
            "directories",
            "transferFiles",
            "manualAssertions",
            "manualVerified",
            "redownload",
            "erase",
        ] {
            v["counts"][name] = cov[name].clone();
        }
        v["entriesReviewed"] = json!(coverage.files + coverage.directories);
        v["mirrorEvidenceStamp"] = cov["mirrorEvidenceStamp"].clone();
        v["exclusions"] = cov["exclusions"].clone();
        v["volumes"] = cov["volumes"].clone();
    })?;
    let mut physical = match evidence::separate(s, dest) {
        Ok(()) => {
            if s.fixture {
                "fixture"
            } else {
                "separate"
            }
        }
        Err(e) => {
            issues.borrow_mut().add(
                "destination",
                &dest.root,
                &e,
                "Reconnect the backup on a separate physical disk, then run Final check again.",
            )?;
            "unverified"
        }
    };
    published = None;
    let report = copy_queue::final_verify::verify(
        &s.copy_queue,
        doc,
        &s.volumes,
        dest,
        cancel,
        |p| {
            if should_publish(&mut published) {
                let _ = update(s, |v| {
                    v["currentPath"] = json!(p.current_path);
                    v["filesChecked"] = json!(p.files_checked);
                    v["bytesCompared"] = json!(p.bytes_compared);
                });
            }
        },
        |issue| {
            let mut detail = issue.message.clone();
            if let Some(dest) = &issue.destination_path {
                detail.push_str(&format!(" Destination: {dest}"));
            }
            let action=match issue.kind{
            "missing"=>"Copy the missing item to the intended destination and run Final check again.",
            "different"=>"Review the source and destination versions, preserve the one you need, then run Final check again.",
            "changed-during-check"=>"Close the application changing this item and run Final check again.",
            _=>"Review this path and its backup method, then run Final check again.",
        };
            issues
                .borrow_mut()
                .add(issue.kind, &issue.path, &detail, action)
        },
    )?;
    if cancel.load(Ordering::Acquire) {
        return Err("Cancelled.".into());
    }
    if !report.complete && issues.borrow().total == issues.borrow().manual {
        issues.borrow_mut().add(
            "transfer-incomplete",
            &dest.root,
            "Transfer verification could not complete.",
            "Resolve the incomplete verification and run Final check again.",
        )?;
    }
    if coverage.transfer_files > report.files_checked
        && issues.borrow().total == issues.borrow().manual
    {
        issues.borrow_mut().add(
            "transfer-count",
            &dest.root,
            "Some required source files did not receive a byte comparison.",
            "Check the source decisions and run a new comparison.",
        )?;
    }
    update(s, |v| v["stage"] = json!("finishing"))?;
    if physical != "unverified" {
        if let Err(e) = evidence::separate(s, dest) {
            physical = "unverified";
            issues.borrow_mut().add(
                "destination",
                &dest.root,
                &e,
                "Reconnect the verified destination and run Final check again.",
            )?;
        }
    }
    let export = evidence::journal_export(s, dest, journal_hash);
    let mut issues = issues.into_inner();
    if export["state"] != "matched" {
        issues.add("journal-export",&dest.root,export["detail"].as_str().unwrap_or("The saved migration journal could not be verified on the backup."),"Use Export journal on the main screen to preserve your current decisions and alternate filenames, then run Final check again.")?;
    }
    if let Ok(witness) = &witness {
        witness.finish(cancel, &mut issues)?;
    }
    issues
        .out
        .flush()
        .map_err(|e| format!("Could not finish the issue report. {e}"))?;
    let blockers = issues.total - issues.manual;
    update(s, |v| {
        v["counts"]["issues"] = json!(issues.total);
        v["counts"]["blockers"] = json!(blockers);
        v["counts"]["filesChecked"] = json!(report.files_checked);
        v["filesChecked"] = json!(report.files_checked);
        v["counts"]["bytesCompared"] = json!(report.bytes_compared);
        v["bytesCompared"] = json!(report.bytes_compared);
        v["transferSummary"] = json!(report);
        v["issues"] = json!(issues.samples);
        v["physicalDestination"] = json!(physical);
        v["journalExport"] = export;
        v["currentPath"] = Value::Null;
        v["verdict"] = json!(if blockers > 0 {
            "attention"
        } else if issues.manual > 0 || coverage.manual_assertions > 0 {
            "manual-review"
        } else {
            "ready"
        });
    })?;
    Ok(())
}

fn should_publish(last: &mut Option<Instant>) -> bool {
    if last.is_some_and(|t| t.elapsed() < Duration::from_millis(150)) {
        return false;
    }
    *last = Some(Instant::now());
    true
}

fn changed(s: &AppState, run: &Run, check_disk: bool) -> Result<(u64, Option<String>), String> {
    if let Some(reason) = &run.changed {
        return Ok((run.checked_revision, Some(reason.clone())));
    }
    let guard = s.store.lock().map_err(error)?;
    let store = guard.as_ref().ok_or("Saved journal unavailable.")?;
    if let Some(e) = &store.problem {
        return Err(e.clone());
    }
    if check_disk && store.checked_disk_hash()? != run.journal_hash {
        return Ok((run.checked_revision,Some("The saved journal changed during Final check. Export the current journal and run Final check again.".into())));
    }
    let revision = store.doc["revision"]
        .as_u64()
        .ok_or("Missing journal revision.")?;
    let edited = revision != run.checked_revision && plan_signature(&store.doc) != run.signature;
    let mirror_stale = run.view["mirrorEvidenceStamp"]
        .as_str()
        .is_some_and(|stamp| !crate::final_coverage::mirror_evidence_current(s, &store.doc, stamp));
    drop(guard);
    let source_changed = !s.fixture
        && s.volumes
            .iter()
            .any(|v| filesystem::volume(&v.root).id != v.id);
    let reason = if edited {
        Some("Saved decisions or manual evidence changed. Run Final check again.".into())
    } else if mirror_stale {
        Some("The manual mirror comparison no longer has current evidence. Compare the mirror and run Final check again.".into())
    } else if source_changed {
        Some(
            "A source volume changed. Reconnect the original volume and run Final check again."
                .into(),
        )
    } else if crate::copy_destination(s).id != run.destination.id {
        Some("The backup destination changed. Run Final check again.".into())
    } else if s.copy_queue.status()?["running"] == true {
        Some("A copy started after this check. Run Final check again after it finishes.".into())
    } else {
        None
    };
    Ok((revision, reason))
}

fn finish(s: &AppState, cancel: &AtomicBool, result: Result<(), String>) {
    let mut guard = s.final_check.job.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(run) = guard.as_mut() {
        run.view["finishedAt"] = json!(now());
        run.view["currentPath"] = Value::Null;
        if cancel.load(Ordering::Acquire) {
            run.view["phase"] = json!("cancelled");
            run.view["verdict"] = Value::Null;
        } else if let Err(problem) = result {
            run.view["phase"] = json!("error");
            run.view["problem"] = json!(problem);
            run.view["verdict"] = Value::Null;
        } else {
            refresh_fence(s, run, true);
        }
    }
    s.final_check.active.store(false, Ordering::Release);
}

fn refresh_fence(s: &AppState, run: &mut Run, check_disk: bool) {
    match changed(s, run, check_disk) {
        Ok((revision, None)) => {
            run.checked_revision = revision;
            run.view["phase"] = json!("complete");
        }
        result => {
            let reason = match result {
                Ok((_, Some(msg))) => msg,
                Err(e) => e,
                _ => unreachable!(),
            };
            run.view["phase"] = json!("stale");
            run.view["problem"] = json!(reason);
            run.view["verdict"] = Value::Null;
        }
    }
}

fn status(s: &AppState) -> Result<Value, String> {
    let mut guard = s.final_check.job.lock().map_err(error)?;
    let Some(run) = guard.as_mut() else {
        return Ok(json!({"phase":"idle","verdict":null,"issues":[]}));
    };
    if run.view["phase"] == "complete" {
        refresh_fence(s, run, false);
    }
    Ok(run.view.clone())
}

fn cancel(s: &AppState, id: &str) -> Result<Value, String> {
    let mut guard = s.final_check.job.lock().map_err(error)?;
    let run = guard
        .as_mut()
        .filter(|r| r.view["runId"] == id)
        .ok_or("This run was replaced. Refresh Final check.")?;
    if run.view["phase"] == "running" {
        run.cancel.store(true, Ordering::Release);
    }
    Ok(run.view.clone())
}

fn page(s: &AppState, id: &str, offset: u64) -> Result<Value, String> {
    let (log, total) = {
        let guard = s.final_check.job.lock().map_err(error)?;
        let run = guard
            .as_ref()
            .filter(|r| r.view["runId"] == id)
            .ok_or("This report was replaced. Open the newest report.")?;
        if !matches!(run.view["phase"].as_str(), Some("complete" | "stale")) {
            return Err("Wait for the completed issue report.".into());
        }
        (
            run.log.clone(),
            run.view["counts"]["issues"].as_u64().unwrap_or(0),
        )
    };
    let mut file = log.lock().map_err(error)?;
    let length = file.metadata().map_err(error)?.len();
    if offset > length {
        return Err("Invalid report cursor.".into());
    }
    file.seek(SeekFrom::Start(offset)).map_err(error)?;
    let mut reader = BufReader::new(&mut *file);
    let mut items = Vec::new();
    let mut next = offset;
    for _ in 0..PAGE {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(error)?;
        if n == 0 {
            break;
        }
        items.push(serde_json::from_str::<Value>(&line).map_err(error)?);
        next += n as u64;
    }
    Ok(
        json!({"items":items,"offset":offset,"nextOffset":(next<length).then_some(next),"total":total}),
    )
}

#[tauri::command]
pub(crate) async fn final_check_start(state: State<'_, Shared>) -> Result<Value, String> {
    let s = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || start(&s))
        .await
        .map_err(error)?
}
#[tauri::command]
pub(crate) async fn final_check_status(state: State<'_, Shared>) -> Result<Value, String> {
    let s = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || status(&s))
        .await
        .map_err(error)?
}
#[tauri::command]
pub(crate) fn final_check_cancel(
    state: State<'_, Shared>,
    run_id: String,
) -> Result<Value, String> {
    cancel(&state, &run_id)
}
#[tauri::command]
pub(crate) async fn final_check_issues(
    state: State<'_, Shared>,
    run_id: String,
    offset: u64,
) -> Result<Value, String> {
    let s = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || page(&s, &run_id, offset))
        .await
        .map_err(error)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{apply, fixture};

    fn setup() -> Shared {
        let s = Arc::new(fixture());
        std::fs::create_dir_all(&s.runtime).unwrap();
        std::fs::create_dir_all(crate::copy_destination(&s).root).unwrap();
        s
    }

    fn wait(s: &AppState) -> Value {
        let until = Instant::now() + Duration::from_secs(30);
        while s.final_check.active() {
            assert!(Instant::now() < until, "Final check did not stop");
            std::thread::sleep(Duration::from_millis(10));
        }
        status(s).unwrap()
    }

    #[test]
    fn exact_journal_export_required_and_plan_edits_expire_completed_run() {
        let s = setup();
        let work = Path::new(&s.volumes[0].root).join("Work");
        apply(
            &s,
            "redownload-work",
            json!({"type":"classify","path":work,"status":"redownload"}),
        );
        start(&s).unwrap();
        let missing = wait(&s);
        assert_eq!(missing["verdict"], "attention", "{missing}");
        assert!(missing["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["kind"] == "journal-export"));
        let exported = crate::journal_export::export_journal_service(&s).unwrap();
        let archive = Path::new(exported["folder"].as_str().unwrap())
            .join(exported["journalFile"].as_str().unwrap());
        let bytes = std::fs::read(&archive).unwrap();
        let mut changed_bytes = bytes.clone();
        changed_bytes[0] ^= 1;
        std::fs::write(&archive, &changed_bytes).unwrap();
        start(&s).unwrap();
        assert_eq!(wait(&s)["verdict"], "attention");
        std::fs::write(&archive, &bytes).unwrap();
        start(&s).unwrap();
        let matched = wait(&s);
        assert_eq!(matched["verdict"], "ready", "{matched}");
        assert_eq!(matched["journalExport"]["state"], "matched");
        apply(
            &s,
            "keep-work",
            json!({"type":"classify","path":work,"status":"last-moment"}),
        );
        assert_eq!(status(&s).unwrap()["phase"], "stale");
        assert!(status(&s).unwrap()["verdict"].is_null());
    }

    #[test]
    fn issue_pages_are_complete_and_cursors_cannot_cross_runs() {
        let s = setup();
        for i in 0..78 {
            std::fs::write(
                Path::new(&s.volumes[0].root).join(format!("unreviewed-{i}.txt")),
                b"fixture",
            )
            .unwrap();
        }
        let run = start(&s).unwrap();
        let id = run["runId"].as_str().unwrap();
        assert!(cancel(&s, "wrong-run").is_err());
        let report = wait(&s);
        let count = report["counts"]["issues"].as_u64().unwrap();
        assert!(count >= 78);
        let first = page(&s, id, 0).unwrap();
        let second = page(&s, id, first["nextOffset"].as_u64().unwrap()).unwrap();
        assert_eq!(first["items"].as_array().unwrap().len(), PAGE);
        assert_eq!(
            PAGE + second["items"].as_array().unwrap().len(),
            count as usize
        );
        assert!(second["nextOffset"].is_null());
        start(&s).unwrap();
        assert!(page(&s, id, 0).is_err());
        let current = status(&s).unwrap();
        cancel(&s, current["runId"].as_str().unwrap()).unwrap();
        let ended = wait(&s);
        assert_eq!(ended["phase"], "cancelled", "{ended}");
        assert!(ended["verdict"].is_null());
    }
}
