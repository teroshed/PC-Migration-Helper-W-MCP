//! Read-only, whole-source coverage for the final wipe review.
use crate::{filesystem, index, manual_backup, mirror, store, AppState};
use rusqlite::{params, Connection};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Coverage {
    pub blockers: u64,
    pub files: u64,
    pub directories: u64,
    pub transfer_files: u64,
    pub manual_assertions: u64,
    pub manual_verified: u64,
    pub mirror_evidence_stamp: Option<String>,
    pub redownload: u64,
    pub erase: u64,
    pub volumes: Vec<VolumeCoverage>,
    pub exclusions: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VolumeCoverage {
    root: String,
    volume_id: String,
    available: bool,
    files: u64,
    directories: u64,
    blockers: u64,
    excluded_entries: u64,
}

struct Mark<'a> {
    path: String,
    decision: &'a Value,
}

impl Mark<'_> {
    fn status(&self) -> &str {
        self.decision["status"].as_str().unwrap_or("attention")
    }
}

struct Walk<'a, P, I> {
    s: &'a AppState,
    doc: &'a Value,
    cancel: &'a AtomicBool,
    progress: P,
    issue: I,
    coverage: Coverage,
    marks: BTreeMap<String, Mark<'a>>,
    seen_marks: HashSet<String>,
    reported_absent: HashSet<String>,
    confirmations: manual_backup::ConfirmationCache,
    mirror_proof: Option<MirrorProof>,
    tick: u64,
}

/// The surrounding job monitors relevant source changes throughout this walk and
/// the separate byte-verification phase. Report coverage reflects live entries,
/// and consults the inventory only for adverse historical evidence.
pub(crate) fn assess(
    s: &AppState,
    doc: &Value,
    cancel: &AtomicBool,
    progress: impl FnMut(&str, u64),
    issue: impl FnMut(&str, &str, &str, &str) -> Result<(), String>,
) -> Result<Coverage, String> {
    let mut walk = Walk {
        s,
        doc,
        cancel,
        progress,
        issue,
        coverage: Coverage {
            exclusions: s.exclusions.clone(),
            ..Coverage::default()
        },
        marks: BTreeMap::new(),
        seen_marks: HashSet::new(),
        reported_absent: HashSet::new(),
        confirmations: manual_backup::ConfirmationCache::default(),
        mirror_proof: current_mirror_proof(s, doc),
        tick: 0,
    };
    walk.load_marks()?;
    walk.report_deferred()?;
    let inventory = s.index.connect()?;
    for volume in &s.volumes {
        walk.check_cancel()?;
        walk.volume(&inventory, volume)?;
    }
    if s.volumes.is_empty() {
        walk.block(
            "source-unavailable",
            "",
            "The app has no configured source volumes.",
            "Identify the source drives before repeating the final check.",
        )?;
    }
    walk.report_unseen_marks()?;
    if walk.coverage.manual_verified > 0 {
        if let Some(proof) = &walk.mirror_proof {
            walk.coverage.mirror_evidence_stamp = Some(proof.stamp.clone());
        }
        if walk
            .coverage
            .mirror_evidence_stamp
            .as_ref()
            .is_none_or(|stamp| !mirror_evidence_current(s, doc, stamp))
        {
            walk.block("mirror-stale", "", "The independently verified destination changed or lost monitoring during the live review.",
                "Repeat the mirror comparison on the intended external destination, then run the final check again.")?;
        }
    }
    walk.check_cancel()?;
    Ok(walk.coverage)
}

impl<P, I> Walk<'_, P, I>
where
    P: FnMut(&str, u64),
    I: FnMut(&str, &str, &str, &str) -> Result<(), String>,
{
    fn check_cancel(&self) -> Result<(), String> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err("Final check cancelled.".into());
        }
        Ok(())
    }

    fn block(&mut self, kind: &str, path: &str, detail: &str, action: &str) -> Result<(), String> {
        (self.issue)(kind, path, detail, action)?;
        self.coverage.blockers += 1;
        Ok(())
    }

    fn load_marks(&mut self) -> Result<(), String> {
        for (key, decision) in self.doc["decisions"].as_object().into_iter().flatten() {
            self.check_cancel()?;
            if decision["noteOnly"] == true {
                continue;
            }
            let displayed = decision["path"].as_str().unwrap_or(key);
            let fields = decision["volumeId"]
                .as_str()
                .zip(decision["relativePath"].as_str());
            let configured = fields.and_then(|(id, relative)| {
                self.s
                    .volumes
                    .iter()
                    .find(|volume| volume.id == id)
                    .map(|volume| (volume, relative))
            });
            let Some((volume, relative)) = configured else {
                self.block(
                    "unresolved-volume-mark",
                    displayed,
                    "This saved decision belongs to a missing or unidentified source volume.",
                    "Reconnect the original source and resolve the saved decision.",
                )?;
                continue;
            };
            let path = if relative.is_empty() {
                volume.root.clone()
            } else {
                format!("{}\\{relative}", volume.root.trim_end_matches('\\'))
            };
            let located = filesystem::locate(&path, &self.s.volumes).ok();
            let valid_status = decision["status"].as_str().is_some_and(store::valid_status);
            if !valid_status
                || located
                    .as_ref()
                    .is_none_or(|(actual, _, canonical)| actual.id != volume.id || canonical != key)
            {
                self.block(
                    "invalid-decision",
                    displayed,
                    "The saved decision cannot be bound unambiguously to a source entry.",
                    "Open the source folder and review or replace the invalid saved decision.",
                )?;
                continue;
            }
            let canonical = filesystem::normalize(&path)?;
            self.marks.insert(
                canonical.to_lowercase(),
                Mark {
                    path: canonical,
                    decision,
                },
            );
        }
        Ok(())
    }

    fn report_deferred(&mut self) -> Result<(), String> {
        let mut seen = HashSet::new();
        for path in self.doc["assistance"]["deferred"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            self.check_cancel()?;
            if seen.insert(path.to_lowercase()) {
                self.block(
                    "deferred",
                    path,
                    "An interview decision is still deferred.",
                    "Return to the deferred item and resolve it before wiping the source.",
                )?;
            }
        }
        Ok(())
    }

    fn report_unseen_marks(&mut self) -> Result<(), String> {
        let unseen: Vec<_> = self
            .marks
            .iter()
            .filter(|(key, mark)| !self.seen_marks.contains(*key) && !intentional(mark.status()))
            .map(|(_, mark)| mark.path.clone())
            .collect();
        for path in unseen {
            self.check_cancel()?;
            self.absent(&path, "A saved decision refers to an entry outside the live review or no longer present on its original source.")?;
        }
        Ok(())
    }

    fn volume(
        &mut self,
        inventory: &Connection,
        volume: &filesystem::Volume,
    ) -> Result<(), String> {
        let before = (
            self.coverage.files,
            self.coverage.directories,
            self.coverage.blockers,
        );
        let mut excluded_entries = 0;
        let available = match filesystem::identify(&volume.root, &self.s.volumes) {
            Ok(_) => true,
            Err(problem) => {
                self.block("source-unavailable", &volume.root, &problem, "Reconnect or unlock the original volume. Check its identity before repeating this review.")?;
                false
            }
        };
        if available {
            (self.progress)(&volume.root, self.tick);
            let mut pending = vec![volume.root.clone()];
            while let Some(path) = pending.pop() {
                self.check_cancel()?;
                if policy_excluded(&path, &volume.root, &self.s.exclusions) {
                    excluded_entries += 1;
                    continue;
                }
                self.entry(
                    inventory,
                    &path,
                    volume,
                    &mut pending,
                    &mut excluded_entries,
                )?;
            }
            self.historical_missing(inventory, volume)?;
            if !self.s.monitoring.covers(&volume.root) {
                self.block(
                    "monitoring-unavailable",
                    &volume.root,
                    "Background monitoring could not establish current coverage for this root.",
                    "Restore monitoring for this source and repeat the final check.",
                )?;
            }
            if filesystem::identify(&volume.root, &self.s.volumes).is_err() {
                self.block(
                    "source-changed",
                    &volume.root,
                    "The source volume identity changed while reading this root.",
                    "Reconnect the original volume and repeat the final check.",
                )?;
            }
        }
        self.coverage.volumes.push(VolumeCoverage {
            root: volume.root.clone(),
            volume_id: volume.id.clone(),
            available,
            files: self.coverage.files - before.0,
            directories: self.coverage.directories - before.1,
            blockers: self.coverage.blockers - before.2,
            excluded_entries,
        });
        Ok(())
    }

    fn entry(
        &mut self,
        inventory: &Connection,
        path: &str,
        volume: &filesystem::Volume,
        pending: &mut Vec<String>,
        excluded_entries: &mut u64,
    ) -> Result<(), String> {
        self.tick += 1;
        if self.tick % 128 == 0 {
            (self.progress)(path, self.tick);
        }
        let Ok(canonical) = filesystem::normalize(path) else {
            return self.block(
                "unsafe-source-name",
                path,
                "Windows path rules make this entry ambiguous to open safely.",
                "Rename or separately handle this entry, then repeat the final check.",
            );
        };
        let key = canonical.to_lowercase();
        let own = self.marks.contains_key(&key);
        if own {
            self.seen_marks.insert(key.clone());
        }
        let governing = nearest(&self.marks, &canonical);
        if governing.is_some_and(|mark| intentional(mark.status())) {
            let status = governing.map(Mark::status).unwrap();
            if status == "erase" {
                self.coverage.erase += 1;
            } else {
                self.coverage.redownload += 1;
            }
            // A deliberate omission covers the prefix, except persisted nearer decisions.
            // Walk only top-level overrides here. A nested override is visited by its
            // parent walk or by that override's own omission handling.
            pending.extend(override_roots(&self.marks, &key));
            return Ok(());
        }
        let (raw, guards) =
            match filesystem::guard_path(&canonical, &self.s.volumes, true) {
                Ok(guarded) => guarded,
                Err(problem) => return self.block(
                    "unreadable-source",
                    &canonical,
                    &problem,
                    "Restore safe access to the original source entry and repeat the final check.",
                ),
            };
        let handle = guards.last().ok_or("Missing source entry handle.")?;
        let first = handle.metadata().map_err(store::error)?;
        if filesystem::reparse(&first)
            || first.file_attributes() & (0x1000 | 0x400000 | 0x40000) != 0
        {
            return self.block("unsupported-source", &canonical, "A link, reparse point or offline entry cannot establish live source coverage.", "Inspect the original target or make the source locally accessible, or record an intentional omission after reviewing it.");
        }
        if first.is_file() {
            self.coverage.files += 1;
            return self.disposition(&canonical, volume, own, true, false);
        }
        if !first.is_dir() {
            return self.block(
                "unsupported-source",
                &canonical,
                "The entry is neither a regular file nor a directory.",
                "Review this entry separately before wiping the source.",
            );
        }
        self.coverage.directories += 1;
        // Transfer verification enumerates a directory's streams when the transfer
        // mark governs that directory. A structural parent can otherwise be skipped
        // by the verifier when only its individual children are marked.
        if !own
            && !governing.is_some_and(|mark| matches!(mark.status(), "migrate-now" | "last-moment"))
        {
            if let Err(problem) = crate::copy_queue::final_verify::ensure_no_named_streams(&raw) {
                self.block("directory-stream", &canonical, &problem,
                    "Back up this directory's named data streams separately or record an intentional omission after reviewing them.")?;
            }
        }
        let initial = first;
        let cursor = match fs::read_dir(raw) {
            Ok(cursor) => cursor,
            Err(problem) => {
                return self.block(
                    "unreadable-source",
                    &canonical,
                    &problem.to_string(),
                    "Restore access to the entire directory listing.",
                )
            }
        };
        let mut names = HashSet::new();
        let mut child_count = 0usize;
        for row in cursor {
            self.check_cancel()?;
            child_count += 1;
            let child = match row {
                Ok(child) => child,
                Err(problem) => {
                    self.block(
                        "incomplete-directory",
                        &canonical,
                        &problem.to_string(),
                        "Restore access and rerun the full check for this directory.",
                    )?;
                    continue;
                }
            };
            let path = child.path();
            let Some(text) = path.to_str() else {
                self.block(
                    "unsafe-source-name",
                    &path.to_string_lossy(),
                    "The source name cannot be represented in the decision journal.",
                    "Rename or handle this entry separately.",
                )?;
                continue;
            };
            if policy_excluded(text, &volume.root, &self.s.exclusions) {
                *excluded_entries += 1;
                continue;
            }
            let name = child.file_name().to_string_lossy().to_lowercase();
            if !names.insert(name) {
                self.block(
                    "ambiguous-source-names",
                    text,
                    "Multiple names map to the same saved decision identity.",
                    "Rename the conflicting entries and review each one explicitly.",
                )?;
                continue;
            }
            pending.push(text.to_owned());
        }
        let end = handle.metadata().map_err(store::error)?;
        if initial.last_write_time() != end.last_write_time()
            || end.file_attributes() != initial.file_attributes()
        {
            self.block(
                "source-changed",
                &canonical,
                "The directory changed while its membership was being read.",
                "Stop relevant writes and run the final check again.",
            )?;
        }
        self.live_against_history(inventory, &canonical, &names, volume)?;
        self.disposition(&canonical, volume, own, false, child_count == 0)
    }

    fn disposition(
        &mut self,
        path: &str,
        volume: &filesystem::Volume,
        own: bool,
        file: bool,
        empty: bool,
    ) -> Result<(), String> {
        let mark = nearest(&self.marks, path);
        let status = mark.map(Mark::status).unwrap_or("attention");
        let leaf = file || empty;
        if matches!(status, "migrate-now" | "last-moment") {
            self.coverage.transfer_files += u64::from(file);
        } else if matches!(
            status,
            "on-external" | "manual-confirmed" | "manual-pending"
        ) && self.mirror_proof.as_ref().is_some_and(|proof| {
            filesystem::under(path, &proof.binding.source.root)
                && self
                    .s
                    .mirrors
                    .verifies_manual_scope(self.doc, path, volume, self.s.fixture)
        }) {
            self.coverage.manual_verified += u64::from(leaf || own);
        } else if matches!(status, "on-external" | "manual-confirmed") && own {
            let entry = filesystem::inspect(Path::new(path));
            let effective =
                crate::recorded_effective_cached(self.s, self.doc, &entry, &self.confirmations);
            if entry.problem.is_none()
                && effective["status"] == status
                && effective["stale"] != true
                && mark.is_some_and(|mark| {
                    mark.decision["decidedAt"].is_string()
                        && mark.decision["snapshot"]["fingerprint"].is_string()
                })
            {
                self.coverage.manual_assertions += 1;
                self.block("manual-assertion", path, "The owner recorded that this entry is backed up. This is an assertion about the destination.", "Verify it with a current mirror comparison, or review the owner assertion separately before wiping.")?;
            } else {
                self.block(
                    "stale-assertion",
                    path,
                    "The saved backup assertion does not have current source evidence.",
                    "Recheck the destination and record current evidence for this exact source.",
                )?;
            }
        } else if status == "manual-pending" && (leaf || own) {
            self.block("manual-pending", path, "This manual backup is still planned without completion evidence.", "Complete and verify the manual backup, or save an intentional different disposition.")?;
        } else if leaf || own {
            let reason = if mark.is_some() {
                "This entry still needs attention under its saved decision."
            } else {
                "No saved decision covers this entry."
            };
            self.block(
                "unclassified",
                path,
                reason,
                "Review this exact entry and choose a backup or an intentional omission.",
            )?;
        }
        Ok(())
    }

    fn live_against_history(
        &mut self,
        inventory: &Connection,
        parent: &str,
        names: &HashSet<String>,
        volume: &filesystem::Volume,
    ) -> Result<(), String> {
        let mut previous = inventory
            .prepare_cached(
                "SELECT name FROM observation_members WHERE parent=?1 AND generation=(
                SELECT generation FROM observation_heads WHERE parent=?1)",
            )
            .map_err(store::error)?;
        let rows = previous
            .query_map([parent.to_lowercase()], |row| row.get::<_, String>(0))
            .map_err(store::error)?;
        for name in rows {
            self.check_cancel()?;
            let name = name.map_err(store::error)?;
            if name.is_empty()
                || name.contains(['\\', '/', ':', '\0'])
                || names.contains(&name.to_lowercase())
            {
                continue;
            }
            let path = Path::new(parent).join(name);
            let Some(text) = path.to_str() else { continue };
            if !policy_excluded(text, &volume.root, &self.s.exclusions) {
                self.absent(
                    text,
                    "A previously observed entry is missing from the current directory listing.",
                )?;
            }
        }
        Ok(())
    }

    fn historical_missing(
        &mut self,
        inventory: &Connection,
        volume: &filesystem::Volume,
    ) -> Result<(), String> {
        self.historical_paths(
            inventory, volume,
            "SELECT path FROM directories WHERE path>?1 AND path<?2 AND problem=?3 ORDER BY path LIMIT 256",
            index::MISSING,
        )?;
        let audit = Connection::open_with_flags(
            self.s.audit.database_path(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .map_err(store::error)?;
        audit
            .busy_timeout(std::time::Duration::from_millis(250))
            .map_err(store::error)?;
        for query in [
            "SELECT path FROM dirs WHERE path>?1 AND path<?2 AND state=?3 ORDER BY path LIMIT 256",
            "SELECT path FROM files WHERE path>?1 AND path<?2 AND state=?3 ORDER BY path LIMIT 256",
        ] {
            self.historical_paths(&audit, volume, query, "missing")?;
        }
        for event in ["removed", "renamed-from"] {
            self.historical_paths(
                &audit, volume,
                "SELECT path FROM watch_changes WHERE path>?1 AND path<?2 AND kind=?3 ORDER BY path LIMIT 256",
                event,
            )?;
        }
        Ok(())
    }

    fn historical_paths(
        &mut self,
        database: &Connection,
        volume: &filesystem::Volume,
        sql: &str,
        condition: &str,
    ) -> Result<(), String> {
        let mut after = format!("{}\\", volume.root.trim_end_matches('\\'));
        let upper = format!("{after}\u{10ffff}");
        loop {
            self.check_cancel()?;
            let page: Vec<String> = {
                let mut statement = database.prepare_cached(sql).map_err(store::error)?;
                let rows = statement
                    .query_map(params![after, upper, condition], |row| row.get(0))
                    .map_err(store::error)?;
                rows.collect::<Result<_, _>>().map_err(store::error)?
            };
            let Some(last) = page.last() else {
                return Ok(());
            };
            after.clone_from(last);
            for path in page {
                self.check_cancel()?;
                if !filesystem::under(&path, &volume.root)
                    || policy_excluded(&path, &volume.root, &self.s.exclusions)
                    || self.reported_absent.contains(&path.to_lowercase())
                    || nearest(&self.marks, &path).is_some_and(|mark| intentional(mark.status()))
                {
                    continue;
                }
                // A disappearance underneath an unsafe ancestor remains unresolved.
                if filesystem::guard_path(&path, &self.s.volumes, false).is_err() {
                    self.absent(&path, "Earlier inventory, checksum or watcher evidence recorded a removal here, and this entry cannot be located safely now.")?;
                }
            }
        }
    }

    fn absent(&mut self, path: &str, detail: &str) -> Result<(), String> {
        if nearest(&self.marks, path).is_some_and(|mark| intentional(mark.status()))
            || !self.reported_absent.insert(path.to_lowercase())
        {
            return Ok(());
        }
        self.block("disappeared-source", path, detail, "Locate the original or verified backup, or review and record the intentional omission.")
    }
}

struct MirrorProof {
    binding: mirror::Binding,
    stamp: String,
}

/// Only byte matches that remain under the same source and external mirror
/// monitoring window qualify. Journal assertions or dated receipts do not.
pub(crate) fn mirror_evidence_current(s: &AppState, doc: &Value, stamp: &str) -> bool {
    current_mirror_proof(s, doc).is_some_and(|proof| proof.stamp == stamp)
}

fn current_mirror_proof(s: &AppState, doc: &Value) -> Option<MirrorProof> {
    let stamp = s.mirrors.matching_stamp()?;
    let binding_id = s.mirrors.matching_binding_id()?;
    let binding: mirror::Binding =
        serde_json::from_value(doc["mirrorBindings"][&binding_id].clone()).ok()?;
    if binding.binding_id != binding_id {
        return None;
    }
    if s.fixture {
        let source = Path::new(&s.volumes.first()?.root);
        let destination = source.parent()?.join("mirror");
        if !filesystem::under(&binding.mirror.root, destination.to_str()?) {
            return None;
        }
        mirror::revalidate_binding(
            &binding,
            mirror::Environment::Fixture {
                source_root: source,
                mirror_root: &destination,
            },
        )
        .ok()?;
    } else {
        if !binding.mirror.volume_root.eq_ignore_ascii_case(r"F:\")
            || !filesystem::under(&binding.mirror.root, r"F:\")
        {
            return None;
        }
        mirror::revalidate_binding(
            &binding,
            mirror::Environment::Live {
                review_volumes: &s.volumes,
            },
        )
        .ok()?;
    }
    if s.mirrors.matching_binding_id().as_deref() != Some(binding_id.as_str())
        || s.mirrors.matching_stamp().as_deref() != Some(stamp.as_str())
    {
        return None;
    }
    Some(MirrorProof { binding, stamp })
}

fn intentional(status: &str) -> bool {
    matches!(status, "redownload" | "erase")
}

fn nearest<'a, 'doc>(
    marks: &'a BTreeMap<String, Mark<'doc>>,
    path: &str,
) -> Option<&'a Mark<'doc>> {
    let folded = path.to_lowercase();
    Path::new(&folded)
        .ancestors()
        .filter_map(Path::to_str)
        .find_map(|ancestor| marks.get(ancestor))
}

fn override_roots(marks: &BTreeMap<String, Mark<'_>>, root: &str) -> Vec<String> {
    let prefix = format!("{}\\", root.trim_end_matches('\\'));
    let mut result: Vec<String> = Vec::new();
    for (key, mark) in marks
        .range(prefix.clone()..)
        .take_while(|(key, _)| key.starts_with(&prefix))
    {
        if key != root
            && result
                .iter()
                .all(|parent| !filesystem::under(&mark.path, parent))
        {
            result.push(mark.path.clone());
        }
    }
    result
}

fn policy_excluded(path: &str, volume_root: &str, rules: &[String]) -> bool {
    if path.eq_ignore_ascii_case(volume_root) {
        return false;
    }
    rules.iter().any(|rule| {
        if let Some(prefix) = rule.strip_suffix('*') {
            path.to_lowercase().starts_with(&prefix.to_lowercase())
        } else {
            filesystem::under(path, rule)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn text(path: &Path) -> String {
        path.to_str().unwrap().to_owned()
    }

    fn mark(s: &AppState, document: &mut Value, path: &Path, status: &str) {
        let text = text(path);
        let (volume, relative, key) = filesystem::locate(&text, &s.volumes).unwrap();
        document["decisions"][key] = json!({
            "status": status, "path":text, "volumeId":volume.id, "relativePath":relative,
            "decidedAt":store::now(), "snapshot":{"fingerprint":filesystem::inspect(path).fingerprint},
        });
    }

    fn review(s: &AppState, doc: &Value) -> (Coverage, Vec<(String, String)>) {
        let mut issues = Vec::new();
        let coverage = assess(
            s,
            doc,
            &AtomicBool::new(false),
            |_, _| {},
            |kind, path, _, _| {
                issues.push((kind.to_owned(), path.to_owned()));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(coverage.blockers, issues.len() as u64);
        (coverage, issues)
    }

    #[test]
    fn live_review_finds_a_file_created_after_the_only_index_listing() {
        let s = crate::tests::fixture();
        let root = PathBuf::from(&s.volumes[0].root);
        let work = root.join("Work");
        let kept = work.join("kept.txt");
        let later = work.join("new.txt");
        fs::write(&kept, b"fixture").unwrap();
        s.index
            .refresh(&text(&work), &s.volumes, None, false)
            .unwrap();
        let mut doc = store::fresh(&s.volumes[0].root);
        mark(&s, &mut doc, &work.join("Child"), "erase");
        mark(&s, &mut doc, &kept, "migrate-now");
        fs::write(&later, b"created after the listing").unwrap();
        let (coverage, issues) = review(&s, &doc);
        assert_eq!(coverage.files, 2);
        assert_eq!(coverage.transfer_files, 1);
        assert!(issues.contains(&("unclassified".into(), text(&later))));
        mark(&s, &mut doc, &later, "last-moment");
        let (coverage, issues) = review(&s, &doc);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(coverage.transfer_files, 2);
    }

    #[test]
    fn a_structural_parent_stream_blocks_individually_classified_children() {
        let s = crate::tests::fixture();
        let root = PathBuf::from(&s.volumes[0].root);
        let work = root.join("Work");
        let kept = work.join("kept.txt");
        fs::write(&kept, b"fixture file").unwrap();
        let mut doc = store::fresh(&s.volumes[0].root);
        mark(&s, &mut doc, &work.join("Child"), "erase");
        mark(&s, &mut doc, &kept, "migrate-now");
        let (_, issues) = review(&s, &doc);
        assert!(issues.is_empty(), "{issues:?}");

        fs::write(format!("{}:Notes", work.display()), b"directory data").unwrap();
        let (coverage, issues) = review(&s, &doc);
        assert_eq!(coverage.transfer_files, 1);
        assert_eq!(issues, vec![("directory-stream".into(), text(&work))]);
    }

    #[test]
    fn intentional_omission_keeps_nearer_explicit_overrides_and_deferred_paths_visible() {
        let s = crate::tests::fixture();
        let root = PathBuf::from(&s.volumes[0].root);
        let override_root = root.join("Work").join("Child");
        let copied = override_root.join("copied.txt");
        let omitted = root.join("Work").join("omitted.txt");
        fs::write(&copied, b"keep").unwrap();
        fs::write(&omitted, b"omit").unwrap();
        let mut doc = store::fresh(&s.volumes[0].root);
        mark(&s, &mut doc, &root, "redownload");
        mark(&s, &mut doc, &override_root, "migrate-now");
        doc["assistance"]["deferred"] = json!([text(&omitted)]);
        let (coverage, issues) = review(&s, &doc);
        assert_eq!(coverage.redownload, 1);
        assert_eq!(coverage.transfer_files, 1);
        assert_eq!(coverage.files, 1);
        assert_eq!(issues, vec![("deferred".into(), text(&omitted))]);
    }

    #[test]
    fn saved_and_historical_missing_source_is_a_blocker_without_intentional_omission() {
        let s = crate::tests::fixture();
        let root = PathBuf::from(&s.volumes[0].root);
        let work = root.join("Work");
        let missing = work.join("missing.txt");
        let watched = work.join("watched.txt");
        let audited = work.join("checksum-known.txt");
        Connection::open(s.audit.database_path())
            .unwrap()
            .execute(
                "INSERT INTO files(path,parent,state) VALUES(?1,?2,'missing')",
                params![text(&audited), text(&work)],
            )
            .unwrap();
        fs::write(&missing, b"before").unwrap();
        s.index
            .refresh(&text(&work), &s.volumes, None, false)
            .unwrap();
        fs::remove_file(&missing).unwrap();
        s.audit
            .record_watch_change(&text(&watched), "renamed-from")
            .unwrap();
        let mut doc = store::fresh(&s.volumes[0].root);
        mark(&s, &mut doc, &work.join("Child"), "erase");
        mark(&s, &mut doc, &missing, "migrate-now");
        let (_, issues) = review(&s, &doc);
        assert_eq!(
            issues
                .iter()
                .filter(|(kind, candidate)| kind == "disappeared-source"
                    && candidate == &text(&missing))
                .count(),
            1
        );
        assert!(issues.contains(&("disappeared-source".into(), text(&watched))));
        assert!(issues.contains(&("disappeared-source".into(), text(&audited))));
        mark(&s, &mut doc, &work, "erase");
        let (_, issues) = review(&s, &doc);
        assert!(issues.contains(&("unreadable-source".into(), text(&missing))));
        assert!(issues.iter().all(|(_, path)| path != &text(&watched)));
    }

    #[test]
    fn owner_attestation_is_separate_from_independent_proof_and_requires_current_source() {
        let s = crate::tests::fixture();
        let root = PathBuf::from(&s.volumes[0].root);
        let work = root.join("Work");
        let asserted = work.join("asserted.txt");
        let pending = work.join("pending.txt");
        fs::write(&asserted, b"before").unwrap();
        fs::write(&pending, b"not yet").unwrap();
        let mut doc = store::fresh(&s.volumes[0].root);
        mark(&s, &mut doc, &work.join("Child"), "erase");
        mark(&s, &mut doc, &asserted, "on-external");
        mark(&s, &mut doc, &pending, "manual-pending");
        let (coverage, issues) = review(&s, &doc);
        assert_eq!(coverage.manual_assertions, 1);
        assert_eq!(coverage.manual_verified, 0);
        assert!(issues.contains(&("manual-assertion".into(), text(&asserted))));
        assert!(issues.contains(&("manual-pending".into(), text(&pending))));
        fs::write(&asserted, b"new content since confirmation").unwrap();
        let (coverage, issues) = review(&s, &doc);
        assert_eq!(coverage.manual_assertions, 0);
        assert!(issues.contains(&("stale-assertion".into(), text(&asserted))));
    }

    #[test]
    fn a_monitored_live_mirror_match_expires_after_the_destination_changes() {
        use std::time::{Duration, Instant};

        let s = crate::tests::fixture();
        let root = PathBuf::from(&s.volumes[0].root);
        let source = root.join("Work");
        let target = s.data_path.parent().unwrap().join("mirror").join("Work");
        fs::create_dir_all(target.join("Child")).unwrap();
        fs::create_dir_all(&s.runtime).unwrap();
        let file = source.join("fixture.txt");
        let copy = target.join("fixture.txt");
        fs::write(&file, b"fixture source").unwrap();
        fs::write(&copy, b"fixture source").unwrap();
        let preview =
            crate::mirror_service::preview(&s, &json!({"source":source,"mirror":target})).unwrap();
        let initial = crate::document(&s).unwrap();
        let bound = crate::run_mutation(&s, initial["revision"].as_u64().unwrap(), "final-coverage-bind".into(),
            json!({"type":"mirrorBind","source":source,"mirror":target,"expectedBindingId":preview["bindingId"],
                "confirmed":true})).unwrap();
        let instance = s.gateway.lock().unwrap()["instanceId"].clone();
        let request = json!({"operationId":"final-coverage-compare","bindingId":preview["bindingId"],
            "expectedInstanceId":instance,"expectedRevision":bound["revision"],"confirmed":true});
        crate::mirror_service::start(&s, &request, crate::MutationOrigin::ManualUi).unwrap();
        let until = Instant::now() + Duration::from_secs(8);
        while s.mirrors.active().unwrap() {
            assert!(Instant::now() < until, "fixture mirror did not finish");
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut doc = crate::document(&s).unwrap();
        mark(&s, &mut doc, &source.join("Child"), "erase");
        mark(&s, &mut doc, &file, "manual-pending");
        let (coverage, issues) = review(&s, &doc);
        assert_eq!(coverage.manual_verified, 1);
        assert_eq!(coverage.manual_assertions, 0);
        assert!(issues.is_empty(), "{issues:?}");
        let stamp = coverage.mirror_evidence_stamp.unwrap();
        assert!(mirror_evidence_current(&s, &doc, &stamp));

        let mut wrong_target = doc.clone();
        let id = preview["bindingId"].as_str().unwrap();
        wrong_target["mirrorBindings"][id]["mirror"]["root"] = json!(source);
        assert!(!mirror_evidence_current(&s, &wrong_target, &stamp));
        fs::write(&copy, b"destination changed").unwrap();
        let until = Instant::now() + Duration::from_secs(8);
        while mirror_evidence_current(&s, &doc, &stamp) {
            assert!(
                Instant::now() < until,
                "fixture destination change was not noticed"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        let (coverage, issues) = review(&s, &doc);
        assert_eq!(coverage.manual_verified, 0);
        assert!(issues.contains(&("manual-pending".into(), text(&file))));
    }

    #[test]
    fn unavailable_source_and_unmapped_saved_volume_are_blocking() {
        let mut s = crate::tests::fixture();
        let source = PathBuf::from(&s.volumes[0].root);
        s.volumes.push(filesystem::Volume {
            root: r"X:\".into(),
            id: "offline-fixture".into(),
            label: "Unavailable fixture".into(),
            available: false,
            problem: None,
        });
        let mut doc = store::fresh(&s.volumes[0].root);
        mark(&s, &mut doc, &source, "erase");
        doc["decisions"]["formerly-configured|old"] = json!({"status":"migrate-now","path":r"Y:\old","volumeId":"formerly-configured","relativePath":"old"});
        let (coverage, issues) = review(&s, &doc);
        assert_eq!(coverage.volumes.len(), 2);
        assert!(issues.contains(&("source-unavailable".into(), r"X:\".into())));
        assert!(issues.contains(&("unresolved-volume-mark".into(), r"Y:\old".into())));
    }
}
