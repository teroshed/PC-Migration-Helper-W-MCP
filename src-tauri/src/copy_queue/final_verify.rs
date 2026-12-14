//! Read-only comparison of the current transfer plan with the selected backup.
use super::{
    decisions, eligible_metadata, excluded, file_id, guard_source, hold_entry, nearest, open_read,
    stamp, validate_destination, validate_relative, wide, CopyQueue, Decision, Volume,
    BUFFER_BYTES,
};
use crate::{filesystem, store::error};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, Metadata},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{ERROR_HANDLE_EOF, ERROR_INVALID_PARAMETER, INVALID_HANDLE_VALUE},
    Storage::FileSystem::{
        FindClose, FindFirstStreamW, FindNextStreamW, FindStreamInfoStandard,
        WIN32_FIND_STREAM_DATA,
    },
};

const SAMPLE_LIMIT: usize = 32;
const SCOPE: &str = "Read-only comparison of selected Migrate now and Last Moment files and folders with the reviewed backup. SHA-256 covers unnamed file data streams. The Windows download label (Zone.Identifier) on regular files is excluded from comparison. Other named streams, links and offline data require separate review. Matching an explicitly approved alternate filename records that alternate mapping. This check gives point-in-time evidence for the paths it inspected. It does not check destination extras, ACLs, application consistency or restore usability, and it cannot lock both drives as one atomic snapshot.";

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Progress {
    pub(crate) phase: &'static str,
    pub(crate) current_path: Option<String>,
    pub(crate) files_checked: u64,
    pub(crate) directories_checked: u64,
    pub(crate) bytes_compared: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Issue {
    pub(crate) path: String,
    pub(crate) destination_path: Option<String>,
    pub(crate) kind: &'static str,
    pub(crate) message: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Alternate {
    pub(crate) path: String,
    pub(crate) destination_path: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Report {
    pub(crate) complete: bool,
    pub(crate) files_checked: u64,
    pub(crate) directories_checked: u64,
    pub(crate) bytes_compared: u64,
    pub(crate) missing: u64,
    pub(crate) different: u64,
    pub(crate) unsupported: u64,
    pub(crate) changed_during_check: u64,
    pub(crate) zone_labels_excluded: u64,
    pub(crate) alternates_checked: u64,
    pub(crate) alternate_samples: Vec<Alternate>,
    pub(crate) issues: Vec<Issue>,
    pub(crate) scope_notes: &'static str,
}

#[derive(Clone, Copy)]
enum Kind {
    Missing,
    Different,
    Unsupported,
    Changed,
}

struct Problem {
    kind: Kind,
    message: String,
}

impl Problem {
    fn unsupported(message: impl Into<String>) -> Self {
        Self {
            kind: Kind::Unsupported,
            message: message.into(),
        }
    }

    fn different(message: impl Into<String>) -> Self {
        Self {
            kind: Kind::Different,
            message: message.into(),
        }
    }

    fn changed(message: impl Into<String>) -> Self {
        Self {
            kind: Kind::Changed,
            message: message.into(),
        }
    }

    fn io(side: &str, problem: io::Error) -> Self {
        let kind = if problem.kind() == io::ErrorKind::NotFound {
            Kind::Missing
        } else {
            Kind::Unsupported
        };
        Self {
            kind,
            message: format!("{side}: {problem}"),
        }
    }

    fn guard(side: &str, message: String) -> Self {
        // The shared guarded-open helpers return formatted std::io errors.
        let kind = if message.ends_with("(os error 2)") || message.ends_with("(os error 3)") {
            Kind::Missing
        } else {
            Kind::Unsupported
        };
        Self {
            kind,
            message: format!("{side}: {message}"),
        }
    }
}

struct Target {
    path: PathBuf,
    file: File,
    _guards: Vec<File>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Compare,
    Recheck,
}

struct Verify<'a, P, I> {
    queue: &'a CopyQueue,
    volumes: &'a [Volume],
    destination: &'a Volume,
    marks: &'a [Decision],
    marks_by_key: HashMap<&'a str, usize>,
    candidate_alternates: HashMap<String, String>,
    verified_alternates: HashMap<String, String>,
    // Retain exact destinations only where scopes on different volumes can
    // overlap or where an approved separate filename can introduce a collision.
    collision_prefixes: Vec<String>,
    alternate_targets: HashSet<String>,
    collision_targets: HashMap<String, (String, bool)>,
    visited_marks: HashSet<usize>,
    cancel: &'a AtomicBool,
    publish_progress: P,
    publish_issue: I,
    progress: Progress,
    last_progress: Instant,
    report: Report,
    buffer: Vec<u8>,
    transcript: Sha256,
    phase: Phase,
}

pub(crate) fn verify(
    queue: &CopyQueue,
    document: &Value,
    volumes: &[Volume],
    destination: &Volume,
    cancel: &AtomicBool,
    progress: impl FnMut(&Progress),
    issue: impl FnMut(&Issue) -> Result<(), String>,
) -> Result<Report, String> {
    let marks = decisions(document, volumes);
    let marks_by_key = marks
        .iter()
        .enumerate()
        .map(|(index, mark)| (mark.key.as_str(), index))
        .collect();
    let candidate_alternates = alternate_candidates(document, volumes, destination);
    let alternate_targets = candidate_alternates
        .values()
        .map(|path| path.to_uppercase())
        .collect();
    let mut check = Verify {
        queue,
        volumes,
        destination,
        marks: &marks,
        marks_by_key,
        candidate_alternates,
        alternate_targets,
        verified_alternates: HashMap::new(),
        collision_prefixes: overlapping_prefixes(&marks),
        collision_targets: HashMap::new(),
        visited_marks: HashSet::new(),
        cancel,
        publish_progress: progress,
        publish_issue: issue,
        progress: Progress {
            phase: "comparing",
            current_path: None,
            files_checked: 0,
            directories_checked: 0,
            bytes_compared: 0,
        },
        last_progress: Instant::now(),
        report: Report {
            complete: false,
            files_checked: 0,
            directories_checked: 0,
            bytes_compared: 0,
            missing: 0,
            different: 0,
            unsupported: 0,
            changed_during_check: 0,
            zone_labels_excluded: 0,
            alternates_checked: 0,
            alternate_samples: Vec::new(),
            issues: Vec::new(),
            scope_notes: SCOPE,
        },
        buffer: vec![0; BUFFER_BYTES],
        transcript: Sha256::new(),
        phase: Phase::Compare,
    };
    check.ensure_running()?;
    let marked = document["decisions"]
        .as_object()
        .into_iter()
        .flat_map(|choices| choices.iter())
        .filter(|(_, choice)| {
            choice["noteOnly"] != true && choice["status"].as_str().is_some_and(is_transfer)
        });
    for (key, choice) in marked {
        if !check
            .marks_by_key
            .get(key.as_str())
            .is_some_and(|&index| is_transfer(&marks[index].status))
        {
            let path = choice["path"].as_str().unwrap_or(key);
            check.issue(path, None, Problem::unsupported("Saved transfer mark has an unavailable or invalid source identity. Reconnect the original volume and review this mark."))?;
        }
    }
    let mut roots: Vec<_> = marks
        .iter()
        .enumerate()
        .filter(|(_, mark)| is_transfer(&mark.status))
        .collect();
    roots.sort_unstable_by(|(_, a), (_, b)| {
        a.path
            .len()
            .cmp(&b.path.len())
            .then_with(|| a.path.cmp(&b.path))
    });
    if roots.is_empty() {
        return Ok(check.finish());
    }
    if let Err(problem) = validate_destination(destination, volumes, queue.fixture) {
        check.issue(&destination.root, None, Problem::unsupported(problem))?;
        return Ok(check.finish());
    }
    let initial_roots = check.volume_witness(&roots)?;
    for &(index, mark) in &roots {
        if !check.visited_marks.contains(&index) {
            check.walk(&mark.path)?;
        }
    }
    if check.report.issues.is_empty() {
        let compared = std::mem::take(&mut check.transcript).finalize();
        check.phase = Phase::Recheck;
        check.progress.phase = "rechecking";
        check.progress.current_path = None;
        check.visited_marks.clear();
        check.collision_targets.clear();
        (check.publish_progress)(&check.progress);
        for &(index, mark) in &roots {
            if !check.visited_marks.contains(&index) {
                check.walk(&mark.path)?;
            }
        }
        if check.report.issues.is_empty() && compared != check.transcript.clone().finalize() {
            check.issue(&destination.root, None, Problem::changed(
                "A checked source or destination changed between comparison and the membership recheck. Close applications that write to these folders and run the check again."
            ))?;
        }
    }
    let final_roots = check.volume_witness(&roots)?;
    if initial_roots != final_roots {
        check.issue(
            &destination.root,
            None,
            Problem::changed("A source or destination root changed during the check."),
        )?;
    }
    check.ensure_running()?;
    Ok(check.finish())
}

impl<P: FnMut(&Progress), I: FnMut(&Issue) -> Result<(), String>> Verify<'_, P, I> {
    fn ensure_running(&self) -> Result<(), String> {
        if self.cancel.load(Ordering::SeqCst) {
            Err("Final check canceled".into())
        } else {
            Ok(())
        }
    }

    fn volume_witness(&mut self, roots: &[(usize, &Decision)]) -> Result<Vec<String>, String> {
        let mut witnessed = Vec::new();
        let mut seen = HashSet::new();
        if let Err(problem) =
            validate_destination(self.destination, self.volumes, self.queue.fixture)
        {
            self.issue(&self.destination.root, None, Problem::changed(problem))?;
        }
        for (_, mark) in roots {
            self.ensure_running()?;
            let Some((volume_id, _)) = mark.key.split_once('|') else {
                continue;
            };
            if !seen.insert(volume_id) {
                continue;
            }
            let result = (|| -> Result<String, String> {
                let (volume, _, _) = filesystem::identify(&mark.path, self.volumes)?;
                let (_, guards) = guard_source(&volume.root, volume)?;
                guards
                    .last()
                    .and_then(file_id)
                    .ok_or("Could not verify source root identity".into())
            })();
            match result {
                Ok(identity) => witnessed.push(identity),
                Err(problem) => self.issue(&mark.path, None, Problem::unsupported(problem))?,
            }
        }
        Ok(witnessed)
    }

    fn publish(&mut self) {
        if self.last_progress.elapsed() >= Duration::from_millis(200) {
            (self.publish_progress)(&self.progress);
            self.last_progress = Instant::now();
        }
    }

    fn finish(mut self) -> Report {
        self.progress.current_path = None;
        (self.publish_progress)(&self.progress);
        self.report.files_checked = self.progress.files_checked;
        self.report.directories_checked = self.progress.directories_checked;
        self.report.bytes_compared = self.progress.bytes_compared;
        self.report.complete = self.report.issues.is_empty();
        self.report
    }

    fn issue(
        &mut self,
        path: &str,
        relative: Option<&str>,
        problem: Problem,
    ) -> Result<(), String> {
        let kind = match problem.kind {
            Kind::Missing => {
                self.report.missing += 1;
                "missing"
            }
            Kind::Different => {
                self.report.different += 1;
                "different"
            }
            Kind::Unsupported => {
                self.report.unsupported += 1;
                "unsupported"
            }
            Kind::Changed => {
                self.report.changed_during_check += 1;
                "changed-during-check"
            }
        };
        let issue = Issue {
            path: path.to_owned(),
            destination_path: relative.map(|path| display_target(self.destination, path)),
            kind,
            message: problem.message,
        };
        (self.publish_issue)(&issue)?;
        if self.report.issues.len() < SAMPLE_LIMIT {
            self.report.issues.push(issue);
        }
        Ok(())
    }

    fn walk(&mut self, root: &str) -> Result<(), String> {
        let mut stack = vec![root.to_owned()];
        while let Some(path) = stack.pop() {
            self.ensure_running()?;
            self.progress.current_path = Some(path.clone());
            self.publish();
            let (volume, relative, key) = match filesystem::locate(&path, self.volumes) {
                Ok(values) => values,
                Err(problem) => {
                    self.issue(&path, None, Problem::unsupported(problem))?;
                    continue;
                }
            };
            let explicit = self.marks_by_key.get(key.as_str()).copied();
            if let Some(index) = explicit {
                self.visited_marks.insert(index);
            }
            if excluded(&path, &self.queue.exclusions) {
                // Match the transfer planner: an operational app exclusion is
                // outside inherited scope, but cannot satisfy its own saved mark.
                if explicit.is_some_and(|index| is_transfer(&self.marks[index].status)) {
                    self.issue(&path, Some(&relative), Problem::unsupported(
                        "This explicitly marked transfer is excluded by the app's transfer policy. Select a different backup method for it."
                    ))?;
                }
                continue;
            }
            if let Err(problem) = validate_relative(&relative) {
                self.issue(&path, Some(&relative), Problem::unsupported(problem))?;
                continue;
            }
            let mut source = match open_source(&path, volume) {
                Ok(source) => source,
                Err(problem) => {
                    self.issue(&path, Some(&relative), problem)?;
                    continue;
                }
            };
            let metadata = match source.file.metadata() {
                Ok(metadata) => metadata,
                Err(problem) => {
                    self.issue(&path, Some(&relative), Problem::io("Source", problem))?;
                    continue;
                }
            };
            if metadata.is_dir() {
                self.check_directory(&path, &relative, &source, &metadata, &mut stack)?;
            } else {
                self.check_file(&path, &relative, &mut source, &metadata)?;
            }
        }
        Ok(())
    }

    fn check_directory(
        &mut self,
        path: &str,
        relative: &str,
        source: &Target,
        source_meta: &Metadata,
        stack: &mut Vec<String>,
    ) -> Result<(), String> {
        let result = (|| -> Result<(String, String), Problem> {
            let target = self.open_target(relative)?;
            let target_meta = target
                .file
                .metadata()
                .map_err(|problem| Problem::io("Destination", problem))?;
            if !target_meta.is_dir() {
                return Err(Problem::different(
                    "A source directory maps to a destination file.",
                ));
            }
            ensure_no_named_streams(&source.path).map_err(Problem::unsupported)?;
            ensure_no_named_streams(&target.path).map_err(Problem::unsupported)?;
            let a = strong_stamp(&source.file, source_meta, "Source directory")?;
            let b = strong_stamp(&target.file, &target_meta, "Destination directory")?;
            Ok((a, b))
        })();
        match result {
            Ok((a, b)) => {
                self.record(path, relative, true, &a, &b)?;
                if self.phase == Phase::Compare {
                    self.progress.directories_checked += 1;
                }
            }
            Err(problem) => self.issue(path, Some(relative), problem)?,
        }
        let entries = match fs::read_dir(&source.path) {
            Ok(entries) => entries,
            Err(problem) => {
                return self.issue(
                    path,
                    Some(relative),
                    Problem::io("Source directory listing", problem),
                )
            }
        };
        let mut selected = Vec::new();
        let mut folded_names = HashSet::new();
        for entry in entries {
            self.ensure_running()?;
            let entry = match entry {
                Ok(entry) => entry,
                Err(problem) => {
                    self.issue(path, Some(relative), Problem::io("Source child", problem))?;
                    continue;
                }
            };
            let name = match entry.file_name().into_string() {
                Ok(name) => name,
                Err(_) => {
                    self.issue(
                        path,
                        Some(relative),
                        Problem::unsupported("A child name cannot be represented safely."),
                    )?;
                    continue;
                }
            };
            let child = source.path.join(&name).to_string_lossy().into_owned();
            if let Err(problem) = filesystem::locate(&child, self.volumes) {
                self.issue(&child, None, Problem::unsupported(problem))?;
                continue;
            }
            if !nearest(&child, self.volumes, &self.marks_by_key)
                .is_some_and(|index| is_transfer(&self.marks[index].status))
            {
                continue;
            }
            if !folded_names.insert(name.to_uppercase()) {
                self.issue(
                    &child,
                    None,
                    Problem::unsupported(
                        "Two source names collide in the destination's case-insensitive namespace.",
                    ),
                )?;
                continue;
            }
            selected.push(child);
        }
        selected.sort_unstable();
        stack.extend(selected.into_iter().rev());
        Ok(())
    }

    fn check_file(
        &mut self,
        path: &str,
        relative: &str,
        source: &mut Target,
        source_meta: &Metadata,
    ) -> Result<(), String> {
        if !source_meta.is_file() {
            return self.issue(
                path,
                Some(relative),
                Problem::unsupported("Source is not a regular file."),
            );
        }
        match check_streams(&source.path, true) {
            Ok(true) if self.phase == Phase::Compare => self.report.zone_labels_excluded += 1,
            Ok(_) => {}
            Err(problem) => return self.issue(path, Some(relative), Problem::unsupported(problem)),
        }
        let actual = self
            .verified_alternates
            .get(path)
            .cloned()
            .unwrap_or_else(|| relative.to_owned());
        let mut chosen = actual;
        let mut checked = self.compare_file(source, source_meta, &chosen)?;
        if self.phase == Phase::Compare
            && checked
                .as_ref()
                .is_err_and(|problem| matches!(problem.kind, Kind::Missing | Kind::Different))
        {
            if let Some(alternate) = self.candidate_alternates.get(path).cloned() {
                match self.compare_file(source, source_meta, &alternate)? {
                    Ok(witness) => {
                        self.verified_alternates
                            .insert(path.into(), alternate.clone());
                        self.report.alternates_checked += 1;
                        if self.report.alternate_samples.len() < SAMPLE_LIMIT {
                            self.report.alternate_samples.push(Alternate {
                                path: path.into(),
                                destination_path: display_target(self.destination, &alternate),
                            });
                        }
                        chosen = alternate;
                        checked = Ok(witness);
                    }
                    Err(problem) => {
                        let mut primary = checked.err().expect("primary comparison failed");
                        primary.message.push_str(&format!(
                            " The recorded alternate {alternate} also failed: {}",
                            problem.message
                        ));
                        checked = Err(primary);
                    }
                }
            }
        }
        match checked {
            Ok((a, b)) => {
                if self.phase == Phase::Compare {
                    self.progress.files_checked += 1;
                }
                self.record(path, &chosen, false, &a, &b)?;
            }
            Err(problem) => self.issue(path, Some(&chosen), problem)?,
        }
        Ok(())
    }

    fn compare_file(
        &mut self,
        source: &mut Target,
        source_meta: &Metadata,
        relative: &str,
    ) -> Result<Result<(String, String), Problem>, String> {
        let mut compare = || -> Result<(String, String), Problem> {
            let mut target = self.open_target(relative)?;
            let target_meta = target
                .file
                .metadata()
                .map_err(|problem| Problem::io("Destination", problem))?;
            if !target_meta.is_file() {
                return Err(Problem::different(
                    "A source file maps to a destination directory.",
                ));
            }
            check_streams(&target.path, true).map_err(Problem::unsupported)?;
            if file_id(&source.file) == file_id(&target.file) {
                return Err(Problem::unsupported("Source and destination are the same file, or their independence cannot be established."));
            }
            let a = strong_stamp(&source.file, source_meta, "Source file")?;
            let b = strong_stamp(&target.file, &target_meta, "Destination file")?;
            if self.phase == Phase::Compare {
                let (source_digest, source_bytes) = self.read_stream(&mut source.file, "Source")?;
                let (target_digest, target_bytes) =
                    self.read_stream(&mut target.file, "Destination")?;
                stable(&source.file, &a, source_bytes, "Source file")?;
                stable(&target.file, &b, target_bytes, "Destination file")?;
                if source_bytes != target_bytes || source_digest != target_digest {
                    return Err(Problem::different("Source and destination file bytes differ. A fresh copy or an explicitly reviewed alternate is required."));
                }
            }
            Ok((a, b))
        };
        let result = compare();
        self.ensure_running()?;
        Ok(result)
    }

    fn read_stream(&mut self, file: &mut File, side: &str) -> Result<([u8; 32], u64), Problem> {
        use std::io::{Seek, SeekFrom};
        file.seek(SeekFrom::Start(0))
            .map_err(|problem| Problem::io(side, problem))?;
        let mut hash = Sha256::new();
        let mut bytes = 0u64;
        loop {
            self.ensure_running().map_err(Problem::unsupported)?;
            let count = file
                .read(&mut self.buffer)
                .map_err(|problem| Problem::io(side, problem))?;
            if count == 0 {
                return Ok((hash.finalize().into(), bytes));
            }
            hash.update(&self.buffer[..count]);
            bytes += count as u64;
            self.progress.bytes_compared += count as u64;
            self.publish();
        }
    }

    fn open_target(&self, relative: &str) -> Result<Target, Problem> {
        let (parent, leaf) = relative.rsplit_once('\\').unwrap_or(("", relative));
        let (parent_path, mut guards) = super::destination_directory_with_policy(
            self.destination,
            parent,
            self.queue.fixture,
            false,
        )
        .map_err(|problem| Problem::guard("Destination", problem))?;
        if leaf.is_empty() {
            let file = guards
                .pop()
                .ok_or_else(|| Problem::unsupported("Missing destination root guard"))?;
            return Ok(Target {
                path: parent_path,
                file,
                _guards: guards,
            });
        }
        let strict_parent = hold_entry(&parent_path, false, true, true)
            .map_err(|problem| Problem::guard("Destination", problem))?;
        let path = parent_path.join(leaf);
        let directory = {
            let metadata = fs::symlink_metadata(&path)
                .map_err(|problem| Problem::io("Destination", problem))?;
            eligible_metadata(&metadata).map_err(Problem::unsupported)?;
            metadata.is_dir()
        };
        let file = if directory {
            hold_entry(&path, false, true, true)
                .map_err(|problem| Problem::guard("Destination", problem))?
        } else {
            open_read(&path).map_err(|problem| Problem::io("Destination", problem))?
        };
        guards.push(strict_parent);
        let metadata = file
            .metadata()
            .map_err(|problem| Problem::io("Destination", problem))?;
        eligible_metadata(&metadata).map_err(Problem::unsupported)?;
        Ok(Target {
            path,
            file,
            _guards: guards,
        })
    }

    fn record(
        &mut self,
        path: &str,
        relative: &str,
        directory: bool,
        a: &str,
        b: &str,
    ) -> Result<(), String> {
        let key = relative.to_uppercase();
        let track = self.alternate_targets.contains(&key)
            || self
                .collision_prefixes
                .iter()
                .any(|prefix| relative_under(&key, prefix));
        if track {
            if let Some((prior, prior_directory)) = self.collision_targets.get(&key) {
                if prior != path && !(directory && *prior_directory) {
                    let message = format!("Also mapped from {prior}. This destination path cannot verify two distinct source entries.");
                    self.issue(path, Some(relative), Problem::unsupported(message))?;
                }
            } else {
                self.collision_targets
                    .insert(key, (path.to_owned(), directory));
            }
        }
        self.transcript.update(if directory { b"d" } else { b"f" });
        for value in [path, relative, a, b] {
            self.transcript.update((value.len() as u64).to_le_bytes());
            self.transcript.update(value.as_bytes());
        }
        Ok(())
    }
}

fn is_transfer(status: &str) -> bool {
    matches!(status, "migrate-now" | "last-moment")
}

fn display_target(destination: &Volume, relative: &str) -> String {
    Path::new(&destination.root)
        .join(relative)
        .to_string_lossy()
        .into_owned()
}

fn relative_under(path: &str, root: &str) -> bool {
    root.is_empty()
        || path == root
        || path
            .strip_prefix(root)
            .is_some_and(|tail| tail.starts_with('\\'))
}

fn overlapping_prefixes(marks: &[Decision]) -> Vec<String> {
    let mut per_volume: HashMap<&str, Vec<String>> = HashMap::new();
    for mark in marks.iter().filter(|mark| is_transfer(&mark.status)) {
        if let Some((volume, _)) = mark.key.split_once('|') {
            per_volume
                .entry(volume)
                .or_default()
                .push(mark.relative.to_uppercase());
        }
    }
    let scopes: Vec<_> = per_volume.values().collect();
    let mut prefixes = HashSet::new();
    for (index, left) in scopes.iter().enumerate() {
        for right in &scopes[index + 1..] {
            for a in left.iter() {
                for b in right.iter() {
                    if relative_under(a, b) {
                        prefixes.insert(a.clone());
                    }
                    if relative_under(b, a) {
                        prefixes.insert(b.clone());
                    }
                }
            }
        }
    }
    prefixes.into_iter().collect()
}

fn alternate_candidates(
    document: &Value,
    volumes: &[Volume],
    destination: &Volume,
) -> HashMap<String, String> {
    let mut candidates = HashMap::new();
    let mut receipts: Vec<_> = document["copyOperations"]
        .as_object()
        .into_iter()
        .flat_map(|items| items.values())
        .collect();
    receipts.sort_unstable_by_key(|receipt| receipt["intentRevision"].as_u64().unwrap_or(0));
    for receipt in receipts {
        if receipt["action"] != "startSeparate"
            || receipt["phase"] != "accepted"
            || receipt["destinationId"] != destination.id
        {
            continue;
        }
        let separate = &receipt["separateFile"];
        let (Some(source), Some(original), Some(alternate)) = (
            separate["sourcePath"].as_str(),
            separate["originalRelative"].as_str(),
            separate["alternateRelative"].as_str(),
        ) else {
            continue;
        };
        let Ok((_, relative, _)) = filesystem::locate(source, volumes) else {
            continue;
        };
        if relative.is_empty()
            || !relative.eq_ignore_ascii_case(original)
            || relative.eq_ignore_ascii_case(alternate)
            || validate_relative(alternate).is_err()
            || !same_parent(&relative, alternate)
        {
            continue;
        }
        candidates.insert(source.to_owned(), alternate.to_owned());
    }
    candidates
}

fn same_parent(a: &str, b: &str) -> bool {
    let parent = |value: &str| value.rfind('\\').unwrap_or(0);
    a[..parent(a)].eq_ignore_ascii_case(&b[..parent(b)])
}

fn open_source(path: &str, volume: &Volume) -> Result<Target, Problem> {
    if !volume.available {
        return Err(Problem::unsupported("Saved source volume is unavailable."));
    }
    let (path, mut guards) =
        guard_source(path, volume).map_err(|problem| Problem::guard("Source", problem))?;
    let metadata = guards
        .last()
        .ok_or_else(|| Problem::unsupported("Missing source guard"))?
        .metadata()
        .map_err(|problem| Problem::io("Source", problem))?;
    let file = if metadata.is_dir() {
        guards.pop().expect("source guard is present")
    } else {
        open_read(&path).map_err(|problem| Problem::io("Source", problem))?
    };
    Ok(Target {
        path,
        file,
        _guards: guards,
    })
}

fn strong_stamp(file: &File, metadata: &Metadata, label: &str) -> Result<String, Problem> {
    stamp(file, metadata).ok_or_else(|| {
        Problem::unsupported(format!(
            "{label} does not expose reliable identity and change time for a stable comparison."
        ))
    })
}

fn stable(file: &File, initial: &str, read_bytes: u64, label: &str) -> Result<(), Problem> {
    let metadata = file
        .metadata()
        .map_err(|problem| Problem::io(label, problem))?;
    if read_bytes != metadata.len() || strong_stamp(file, &metadata, label)? != initial {
        return Err(Problem::changed(format!(
            "{label} changed while its bytes were being read."
        )));
    }
    Ok(())
}

pub(crate) fn ensure_no_named_streams(path: &Path) -> Result<(), String> {
    check_streams(path, false).map(|_| ())
}

fn check_streams(path: &Path, allow_download_label: bool) -> Result<bool, String> {
    let filename = wide(path);
    let mut data = WIN32_FIND_STREAM_DATA::default();
    let handle = unsafe {
        FindFirstStreamW(
            filename.as_ptr(),
            FindStreamInfoStandard,
            (&mut data as *mut WIN32_FIND_STREAM_DATA).cast(),
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        let problem = io::Error::last_os_error();
        return match problem.raw_os_error().map(|code| code as u32) {
            Some(ERROR_HANDLE_EOF) => Ok(false),
            Some(ERROR_INVALID_PARAMETER | 1 | 50) if volume_has_no_streams(path) => Ok(false),
            _ => Err(format!(
                "Could not establish data stream coverage: {problem}"
            )),
        };
    }
    // FindClose is required for stream enumeration handles, even on a gap.
    let mut saw_download_label = false;
    let result = (|| loop {
        let end = data
            .cStreamName
            .iter()
            .position(|&value| value == 0)
            .unwrap_or(data.cStreamName.len());
        let name = String::from_utf16(&data.cStreamName[..end]).map_err(error)?;
        if allow_download_label
            && name.eq_ignore_ascii_case(":Zone.Identifier:$DATA")
            && !saw_download_label
        {
            saw_download_label = true;
        } else if name != "::$DATA" {
            return Err(format!(
                "Named data stream {name} requires separate backup review."
            ));
        }
        if unsafe { FindNextStreamW(handle, (&mut data as *mut WIN32_FIND_STREAM_DATA).cast()) }
            == 0
        {
            let problem = io::Error::last_os_error();
            return if problem.raw_os_error() == Some(ERROR_HANDLE_EOF as i32) {
                Ok(saw_download_label)
            } else {
                Err(format!("Could not finish listing data streams: {problem}"))
            };
        }
    })();
    unsafe { FindClose(handle) };
    result
}

fn volume_has_no_streams(path: &Path) -> bool {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        GetVolumeInformationByHandleW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    const FILE_NAMED_STREAMS: u32 = 0x0004_0000;
    let Ok(file) = fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
    else {
        return false;
    };
    let mut flags = 0;
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut flags,
            std::ptr::null_mut(),
            0,
        )
    };
    ok != 0 && flags & FILE_NAMED_STREAMS == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::copy_queue::destination;
    use serde_json::json;
    use std::sync::atomic::AtomicU64;

    fn fixture() -> (PathBuf, CopyFixture) {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "migration-final-verify-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(root.join("source")).unwrap();
        fs::create_dir_all(root.join("destination")).unwrap();
        let fixture = CopyFixture {
            queue: CopyQueue::new(root.join("copy-receipts.sqlite"), Vec::new(), true),
            volume: filesystem::volumes(Some(&root.join("source"))),
            destination: destination(Some(&root)),
            cancel: AtomicBool::new(false),
        };
        (root, fixture)
    }

    struct CopyFixture {
        queue: std::sync::Arc<CopyQueue>,
        volume: Vec<Volume>,
        destination: Volume,
        cancel: AtomicBool,
    }

    impl CopyFixture {
        fn mark(&self, doc: &mut Value, path: &Path, status: &str) {
            let path = path.to_str().unwrap();
            let (volume, relative, key) = filesystem::locate(path, &self.volume).unwrap();
            doc["decisions"][key] = json!({
                "path":path, "relativePath":relative, "volumeId":volume.id, "status":status
            });
        }

        fn run(
            &self,
            doc: &Value,
            progress: impl FnMut(&Progress),
            issues: impl FnMut(&Issue) -> Result<(), String>,
        ) -> Report {
            verify(
                &self.queue,
                doc,
                &self.volume,
                &self.destination,
                &self.cancel,
                progress,
                issues,
            )
            .unwrap()
        }
    }

    #[test]
    fn downloaded_file_label_is_reported_and_other_streams_block_a_match() {
        let (root, fixture) = fixture();
        let name = root.join(r"source\download.txt");
        fs::write(&name, b"kept").unwrap();
        fs::write(
            root.join(r"source\download.txt:Zone.Identifier"),
            b"[ZoneTransfer]",
        )
        .unwrap();
        fs::write(root.join(r"destination\download.txt"), b"kept").unwrap();
        let mut doc = json!({"decisions":{}});
        fixture.mark(&mut doc, &name, "migrate-now");
        let checked = fixture.run(&doc, |_| {}, |_| Ok(()));
        assert!(checked.complete, "{:?}", checked.issues);
        assert_eq!(checked.zone_labels_excluded, 1);
        fs::write(root.join(r"source\download.txt:Notes"), b"other data").unwrap();
        assert!(!fixture.run(&doc, |_| {}, |_| Ok(())).complete);
    }

    #[test]
    fn final_verify_matches_both_transfer_modes_with_child_exceptions_and_no_writes() {
        let (root, fixture) = fixture();
        let source = root.join("source");
        let target = root.join("destination");
        for base in [&source, &target] {
            fs::create_dir_all(base.join(r"Project\Empty")).unwrap();
            fs::create_dir_all(base.join(r"Project\Generated")).unwrap();
            fs::write(base.join(r"Project\.settings"), b"normal").unwrap();
            fs::write(base.join(r"Project\Generated\keep.txt"), b"late").unwrap();
        }
        fs::write(source.join(r"Project\Generated\build.txt"), b"rebuild").unwrap();
        let mut doc = json!({"decisions":{}});
        fixture.mark(&mut doc, &source.join("Project"), "migrate-now");
        fixture.mark(&mut doc, &source.join(r"Project\Generated"), "redownload");
        fixture.mark(
            &mut doc,
            &source.join(r"Project\Generated\keep.txt"),
            "last-moment",
        );
        let mut phases = Vec::new();
        let report = fixture.run(&doc, |progress| phases.push(progress.phase), |_| Ok(()));
        assert!(report.complete, "{report:?}");
        assert_eq!(report.files_checked, 2);
        assert_eq!(report.directories_checked, 2);
        assert_eq!(report.bytes_compared, 20);
        assert!(phases.contains(&"rechecking"));
        assert!(!target.join(r"Project\Generated\build.txt").exists());
        assert!(!fixture.queue.database.exists());
    }

    #[test]
    fn final_verify_streams_every_issue_and_reports_missing_different_and_named_streams() {
        let (root, fixture) = fixture();
        let source = root.join(r"source\Project");
        let target = root.join(r"destination\Project");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&target).unwrap();
        for index in 0..40 {
            fs::write(source.join(format!("missing-{index}.txt")), b"missing").unwrap();
        }
        fs::write(source.join("different.txt"), b"old").unwrap();
        fs::write(target.join("different.txt"), b"new").unwrap();
        fs::write(source.join("stream.txt"), b"same").unwrap();
        fs::write(target.join("stream.txt"), b"same").unwrap();
        fs::write(source.join("stream.txt:Additional"), b"named").unwrap();
        fs::write(
            source.with_file_name("Project:DirectoryStream"),
            b"directory named stream",
        )
        .unwrap();
        let mut doc = json!({"decisions":{}});
        fixture.mark(&mut doc, &source, "migrate-now");
        let mut streamed = Vec::new();
        let report = fixture.run(
            &doc,
            |_| {},
            |issue| {
                streamed.push(issue.clone());
                Ok(())
            },
        );
        assert!(!report.complete, "{report:?}");
        assert_eq!(report.missing, 40, "{report:?}");
        assert_eq!(report.different, 1, "{report:?}");
        assert_eq!(report.unsupported, 2, "{report:?}");
        assert_eq!(report.issues.len(), SAMPLE_LIMIT);
        assert_eq!(streamed.len(), 43);
        assert!(streamed.iter().any(|issue| issue
            .destination_path
            .as_deref()
            .is_some_and(|path| path.ends_with("missing-39.txt"))));
        assert_eq!(fs::read(target.join("different.txt")).unwrap(), b"new");
    }

    #[test]
    fn final_verify_rejects_same_length_and_timestamp_edit_between_phases() {
        let (root, fixture) = fixture();
        let source = root.join(r"source\marked.txt");
        let target = root.join(r"destination\marked.txt");
        fs::write(&source, b"good").unwrap();
        fs::write(&target, b"good").unwrap();
        let original_time = fs::metadata(&source).unwrap().modified().unwrap();
        let mut doc = json!({"decisions":{}});
        fixture.mark(&mut doc, &source, "migrate-now");
        let mut injected = false;
        let report = fixture.run(
            &doc,
            |progress| {
                if progress.phase == "rechecking" && !injected {
                    fs::write(&source, b"edit").unwrap();
                    File::options()
                        .write(true)
                        .open(&source)
                        .unwrap()
                        .set_times(fs::FileTimes::new().set_modified(original_time))
                        .unwrap();
                    injected = true;
                }
            },
            |_| Ok(()),
        );
        assert!(injected);
        assert!(!report.complete, "{report:?}");
        assert_eq!(report.changed_during_check, 1, "{report:?}");
        assert_eq!(fs::read(target).unwrap(), b"good");
    }

    #[test]
    fn final_verify_checks_recorded_alternate_bytes_and_rejects_same_file_alias() {
        let (root, fixture) = fixture();
        let source = root.join(r"source\marked.txt");
        let target = root.join(r"destination\marked.txt");
        let alternate = root.join(r"destination\other.txt");
        fs::write(&source, b"selected").unwrap();
        fs::write(&target, b"old").unwrap();
        fs::write(&alternate, b"selected").unwrap();
        let mut doc = json!({"decisions":{}});
        fixture.mark(&mut doc, &source, "last-moment");
        assert_eq!(fixture.run(&doc, |_| {}, |_| Ok(())).different, 1);
        doc["copyOperations"]["approved"] = json!({
            "action":"startSeparate","phase":"accepted","destinationId":fixture.destination.id,"intentRevision":3,
            "separateFile":{"sourcePath":source,"originalRelative":"marked.txt","alternateRelative":"other.txt"}
        });
        let report = fixture.run(&doc, |_| {}, |_| Ok(()));
        assert!(report.complete, "{report:?}");
        assert_eq!(report.alternates_checked, 1);
        assert_eq!(
            report.alternate_samples[0].destination_path,
            alternate.to_str().unwrap()
        );
        fs::remove_file(target.clone()).unwrap();
        fs::hard_link(&source, target).unwrap();
        let aliased = fixture.run(&doc, |_| {}, |_| Ok(()));
        assert!(!aliased.complete, "{aliased:?}");
        assert_eq!(aliased.unsupported, 1);
    }

    #[test]
    fn final_verify_skips_inherited_app_exclusions_but_blocks_explicit_marks_inside() {
        let (root, mut fixture) = fixture();
        let source = root.join(r"source\Selected");
        let operational = source.join("AppArtifacts");
        let explicit = operational.join("data.json");
        fs::create_dir_all(&operational).unwrap();
        fs::create_dir(root.join(r"destination\Selected")).unwrap();
        fs::write(&explicit, b"owned runtime file").unwrap();
        fixture.queue = CopyQueue::new(
            root.join("copy-receipts.sqlite"),
            vec![operational.to_str().unwrap().to_owned()],
            true,
        );
        let mut doc = json!({"decisions":{}});
        fixture.mark(&mut doc, &source, "migrate-now");
        assert!(fixture.run(&doc, |_| {}, |_| Ok(())).complete);
        fixture.mark(&mut doc, &explicit, "last-moment");
        let report = fixture.run(&doc, |_| {}, |_| Ok(()));
        assert!(!report.complete, "{report:?}");
        assert_eq!(report.unsupported, 1);
        assert_eq!(report.issues[0].path, explicit.to_str().unwrap());
    }

    #[test]
    fn final_verify_requires_destination_for_real_marks_and_reports_orphaned_marks() {
        let (root, mut fixture) = fixture();
        fixture.destination.available = false;
        assert!(
            fixture
                .run(&json!({"decisions":{}}), |_| {}, |_| Ok(()))
                .complete
        );
        let mut doc = json!({"decisions":{}});
        fixture.mark(&mut doc, &root.join(r"source\marked.txt"), "migrate-now");
        doc["decisions"]["unrecognized|orphan.txt"] =
            json!({"status":"last-moment","path":r"C:\orphan.txt"});
        let report = fixture.run(&doc, |_| {}, |_| Ok(()));
        assert!(!report.complete);
        assert_eq!(report.unsupported, 2, "{report:?}");
        fixture.cancel.store(true, Ordering::SeqCst);
        assert_eq!(
            verify(
                &fixture.queue,
                &doc,
                &fixture.volume,
                &fixture.destination,
                &fixture.cancel,
                |_| {},
                |_| Ok(())
            )
            .unwrap_err(),
            "Final check canceled"
        );
    }
}
