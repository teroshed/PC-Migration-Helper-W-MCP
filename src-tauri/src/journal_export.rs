//! Exports the saved review journal to a new folder on the copy destination.
//! Nothing there is ever overwritten or deleted, and no journal revision is written.
use crate::{
    copy_destination, copy_queue,
    store::{error, hash, now},
    AppState, Shared,
};
use serde_json::{json, Value};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};
use tauri::State;

const EXPORT_PARENT: &str = "PC Migration Helper journal export";
const LIST_NAME: &str = "decisions.tsv";

#[tauri::command]
pub(crate) async fn export_journal(state: State<'_, Shared>) -> Result<Value, String> {
    let s = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || export_journal_service(&s))
        .await
        .map_err(error)?
}

fn tsv_text(value: &str) -> String {
    value
        .replace('\r', "\\r")
        .replace('\n', "\\n")
        .replace('\t', "\\t")
}

fn decided_by(record: &Value) -> &str {
    match record["provenance"]["kind"].as_str() {
        Some("manual-ui") => "user",
        Some("agent-mcp") => "agent",
        Some("native-tdsh") => "agent (native tdsh)",
        Some(other) => other,
        None => "unknown",
    }
}

/// One line per saved record, sorted by path. UTF-8 with a BOM, tab separated.
fn decision_list(journal: &Value) -> (String, usize) {
    let mut rows = Vec::new();
    let mut note_only = 0;
    for (key, record) in journal["decisions"].as_object().into_iter().flatten() {
        let is_note = record["noteOnly"] == true;
        note_only += usize::from(is_note);
        let path = record["path"].as_str().unwrap_or(key);
        let status = if is_note { "note-only" } else { record["status"].as_str().unwrap_or("") };
        rows.push((
            path.to_lowercase(),
            format!(
                "{}\t{}\t{}\t{}\t{}",
                tsv_text(path),
                tsv_text(status),
                tsv_text(record["decidedAt"].as_str().unwrap_or("")),
                tsv_text(decided_by(record)),
                tsv_text(record["notes"].as_str().unwrap_or("")),
            ),
        ));
    }
    rows.sort();
    let mut text = String::from("\u{feff}Path\tDecision\tDecided at (UTC)\tDecided by\tNote\r\n");
    for (_, row) in rows {
        text.push_str(&row);
        text.push_str("\r\n");
    }
    (text, note_only)
}

fn create_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| format!("Could not create {}: {e}", path.display()))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("Could not write {}: {e}", path.display()))
}

/// Makes the never-reused export folder; a name taken in the same second gets a suffix.
fn new_export_folder(destination_root: &str) -> Result<PathBuf, String> {
    let parent = Path::new(destination_root).join(EXPORT_PARENT);
    match fs::symlink_metadata(&parent) {
        Ok(meta) if !meta.is_dir() || crate::filesystem::reparse(&meta) => {
            return Err(format!(
                "{} exists but is not an ordinary folder; nothing was exported.",
                parent.display()
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(&parent).map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
        }
        Err(e) => return Err(format!("Could not inspect {}: {e}", parent.display())),
    }
    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string();
    for attempt in 0..1000 {
        let name = if attempt == 0 { stamp.clone() } else { format!("{stamp}-{}", attempt + 1) };
        let folder = parent.join(name);
        match fs::create_dir(&folder) {
            Ok(()) => return Ok(folder),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("Could not create {}: {e}", folder.display())),
        }
    }
    Err("Could not find an unused export folder name".into())
}

pub(crate) fn export_journal_service(s: &AppState) -> Result<Value, String> {
    let destination = copy_destination(s);
    copy_queue::validate_destination(&destination, &s.volumes, s.fixture)
        .map_err(|problem| format!("The export destination is not available: {problem}"))?;
    // Holding the store keeps a concurrent save from replacing the file mid-read.
    let bytes = {
        let guard = s.store.lock().map_err(error)?;
        let store = guard
            .as_ref()
            .ok_or("This instance does not own the review data file")?;
        if let Some(problem) = &store.problem {
            return Err(format!("The journal is not in a state that can be exported: {problem}"));
        }
        fs::read(&s.data_path).map_err(|e| format!("Could not read the saved journal: {e}"))?
    };
    let journal: Value = serde_json::from_slice(&bytes)
        .map_err(|e| format!("The saved journal could not be read, so nothing was exported: {e}"))?;
    let sha256 = hash(&bytes);
    let (list, note_only) = decision_list(&journal);
    let decision_count = journal["decisions"].as_object().map_or(0, |records| records.len());
    let journal_name = s
        .data_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "journal.json".into());
    let hash_name = format!("{journal_name}.sha256");

    let folder = new_export_folder(&destination.root)?;
    let journal_path = folder.join(&journal_name);
    let partial = |problem: String| {
        format!("{problem} The export folder {} was left as it is; it is incomplete.", folder.display())
    };
    create_new(&journal_path, &bytes).map_err(partial)?;
    create_new(&folder.join(&hash_name), format!("{sha256}  {journal_name}\n").as_bytes()).map_err(partial)?;
    create_new(&folder.join(LIST_NAME), list.as_bytes()).map_err(partial)?;
    let written = fs::read(&journal_path).map_err(|e| partial(format!("Could not read the journal copy back: {e}")))?;
    if hash(&written) != sha256 {
        return Err(partial("The journal copy does not match the saved journal.".into()));
    }
    Ok(json!({
        "folder": folder.to_string_lossy(),
        "destination": destination.root,
        "journalFile": journal_name, "hashFile": hash_name, "listFile": LIST_NAME,
        "sha256": sha256, "journalBytes": bytes.len(),
        "revision": journal["revision"], "decisionCount": decision_count, "noteOnlyCount": note_only,
        "verifiedByReadback": true, "exportedAt": now(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_with_decisions() -> AppState {
        let s = crate::tests::fixture();
        std::fs::create_dir_all(Path::new(&s.volumes[0].root).join("Work").join("Child")).unwrap();
        std::fs::create_dir_all(copy_destination(&s).root).unwrap();
        s
    }

    #[test]
    fn export_copies_the_journal_exactly_lists_every_decision_and_never_reuses_a_folder() {
        let s = fixture_with_decisions();
        let work = format!("{}\\Work", s.volumes[0].root);
        let child = format!("{work}\\Child");
        crate::tests::apply(&s, "one", json!({"type":"classify","path":work,"status":"migrate-now"}));
        crate::tests::apply(&s, "two", json!({"type":"classify","path":child,"status":"erase"}));
        crate::tests::apply(&s, "three", json!({"type":"note","path":child,"notes":"line one\nline\ttwo"}));
        let revision = crate::document(&s).unwrap()["revision"].clone();

        let first = export_journal_service(&s).unwrap();
        let folder = PathBuf::from(first["folder"].as_str().unwrap());
        assert!(folder.starts_with(Path::new(&copy_destination(&s).root).join(EXPORT_PARENT)));
        let saved = fs::read(&s.data_path).unwrap();
        let copy = fs::read(folder.join(first["journalFile"].as_str().unwrap())).unwrap();
        assert_eq!(copy, saved, "the journal copy must be byte-identical");
        assert_eq!(first["sha256"], hash(&saved));
        assert_eq!(
            fs::read_to_string(folder.join(first["hashFile"].as_str().unwrap())).unwrap(),
            format!("{}  {}\n", hash(&saved), first["journalFile"].as_str().unwrap())
        );
        assert_eq!(first["decisionCount"], 2, "{first}");
        assert_eq!(first["revision"], revision);

        let list = fs::read(folder.join(first["listFile"].as_str().unwrap())).unwrap();
        assert_eq!(&list[..3], b"\xef\xbb\xbf", "the list starts with a UTF-8 BOM");
        let text = String::from_utf8(list).unwrap();
        let rows: Vec<Vec<&str>> = text.trim_start_matches('\u{feff}').lines().skip(1).map(|l| l.split('\t').collect()).collect();
        assert_eq!(rows.len(), 2, "{text}");
        assert_eq!(rows[0][0], format!("{}\\Work", s.volumes[0].root));
        assert_eq!(rows[0][1], "migrate-now");
        assert!(rows[0][2].ends_with('Z') && rows[0][2].len() > 10, "{rows:?}");
        assert_eq!(rows[0][3], "user");
        assert_eq!(rows[0][4], "");
        assert_eq!(rows[1][0], format!("{}\\Work\\Child", s.volumes[0].root));
        assert_eq!(rows[1][1], "erase");
        assert_eq!(rows[1][4], r"line one\nline\ttwo", "newlines and tabs are escaped");
        assert_eq!(rows[1].len(), 5);

        // The export changed nothing in the journal, and a second one goes elsewhere.
        assert_eq!(crate::document(&s).unwrap()["revision"], revision);
        assert_eq!(fs::read(&s.data_path).unwrap(), saved);
        let before: Vec<_> = ["journalFile", "hashFile", "listFile"]
            .iter()
            .map(|k| fs::read(folder.join(first[*k].as_str().unwrap())).unwrap())
            .collect();
        let second = export_journal_service(&s).unwrap();
        assert_ne!(second["folder"], first["folder"]);
        for (index, key) in ["journalFile", "hashFile", "listFile"].iter().enumerate() {
            assert_eq!(fs::read(folder.join(first[*key].as_str().unwrap())).unwrap(), before[index]);
        }
    }

    #[test]
    fn export_refuses_cleanly_when_the_destination_is_unavailable() {
        let s = crate::tests::fixture();
        let problem = export_journal_service(&s).unwrap_err();
        assert!(problem.contains("destination is not available"), "{problem}");
        assert!(!Path::new(&copy_destination(&s).root).join(EXPORT_PARENT).exists());
    }
}
