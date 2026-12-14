//! The owner's click for sensitive AI agent requests (audit finding M1).
//!
//! An agent request through the local gateway that would save an erase mark, a
//! "To Redownload" mark or a backup assertion, confirm a manual mirror, start or resume
//! a copy, turn Auto-copy on, or recover the journal is held: nothing runs and nothing is saved. The app
//! window shows it, and only the owner's click on "Allow once" there lets the agent
//! repeat exactly the same request with the approval ID, once. Approvals live in
//! memory only, so a restart drops them. The window resolves them through the Tauri
//! commands at the end of this file; the gateway has no route to them.
use crate::{filesystem, store::{error, hash}, AppState, Shared};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde_json::{json, Value};
use std::{collections::VecDeque, sync::Mutex};

/// At most this many requests wait for the owner at once; another one is refused.
pub(crate) const MAX_WAITING: usize = 8;
const LIFETIME_MS: i64 = 10 * 60 * 1000;
const REASON_CHARS: usize = 600;
const PATH_CHARS: usize = 600;
const LISTED_PATHS: usize = 5;
const CLOSED_MEMORY: usize = 256;

const UNKNOWN_METHOD: &str =
    "Unknown local RPC method. Read the advertised API capabilities for supported operations.";
const NEXT: &str = "Ask the user to approve this in the PC Migration Helper window, then repeat exactly the same request with approvalId.";
const NOT_NEEDED: &str = "This request does not need the user's approval in the app window. Send it without approvalId.";
const NEEDS_INSTRUCTION: &str = "A request that needs the user's approval in the app window must state basis user_instruction and a nonempty reason.";
const FULL: &str = "8 AI requests are already waiting for the user in the PC Migration Helper window. Nothing was changed. Ask the user to answer them, or wait until they expire, before sending another.";
const DENIED: &str = "The user denied this request in the PC Migration Helper window. Nothing was changed. Do not repeat it unless the user asks again; a new request starts without approvalId.";
const EXPIRED: &str = "This approval expired before it was used. Nothing was changed. Start over: send the request without approvalId so the user can review it again.";
const USED: &str = "This approval was already used. Nothing was changed by this request. Read the current state for the outcome; to do it again, start over without approvalId.";
const UNKNOWN: &str = "This approvalId is unknown. Approvals are kept in memory and end when the app restarts. Nothing was changed. Start over without approvalId.";
const DIFFERS: &str = "This request differs from the one the user approved. Nothing was changed. Start over without approvalId so the user can review the new request.";

/// The approved list (a–f): what an agent may do only after the owner's click.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Category {
    /// (a) save or change a decision to "To be ERASED".
    Erase,
    /// (b) save or change a decision to "Already on F:" or a confirmed manual backup.
    BackupAssertion,
    /// (c) confirm a manual mirror.
    MirrorConfirmation,
    /// (d) start or resume a copy, or turn Auto-copy on.
    Copy,
    /// (e) recover the journal from its backup copy.
    Recovery,
    /// (f) save or change a decision to "To Redownload": not backed up, fetched again
    /// after the wipe, so like an erase mark it accepts losing the data.
    Redownload,
}

impl Category {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Erase => "erase-mark",
            Self::BackupAssertion => "backup-assertion",
            Self::MirrorConfirmation => "mirror-confirmation",
            Self::Copy => "copy",
            Self::Recovery => "journal-recovery",
            Self::Redownload => "redownload-mark",
        }
    }
}

fn status_category(status: &Value) -> Option<Category> {
    match status.as_str() {
        Some("erase") => Some(Category::Erase),
        Some("redownload") => Some(Category::Redownload),
        Some("on-external" | "manual-confirmed") => Some(Category::BackupAssertion),
        _ => None,
    }
}

/// The one classification of every gateway method, `mutate` operation and
/// `control_ui` action. Anything not listed here is refused, never treated as harmless.
pub(crate) fn sensitivity(s: &AppState, method: &str, params: &Value) -> Result<Option<Category>, String> {
    Ok(match method {
        "get_state" | "get_review_view" | "list_folder" | "get_details" | "list_decisions"
        | "list_suggestions" | "read_review_text" | "get_review_group" | "get_status"
        | "get_assisted_review" | "next_attention" | "search_dirs" | "audit_status"
        | "audit_notifications" | "copy_queue_snapshot" | "get_ui_state" | "get_recovery_state"
        | "preview_mirror_binding" | "mirror_comparison_status" | "read_mirror_evidence"
        | "read_mirror_confirmation" | "preview_copy_conflict" | "get_adaptive_question_packet"
        | "read_copy_effect_history" | "export_journal" => None,
        "scan" | "audit_control" | "audit_read_notifications" | "start_mirror_comparison"
        | "cancel_mirror_comparison" | "prepare_mirror_confirmation" | "reconcile_copy_history" => None,
        "recover_review" => Some(Category::Recovery),
        "control_copy_queue" => match params["action"].as_str() {
            Some("start" | "resume" | "startSeparate") => Some(Category::Copy),
            Some("pause") => None,
            _ => return Err("Unknown copy control action".into()),
        },
        "mutate" => operation_sensitivity(s, &params["operation"], &params["basis"])?,
        "control_ui" => ui_sensitivity(&params["command"])?,
        _ => return Err(UNKNOWN_METHOD.into()),
    })
}

fn operation_sensitivity(s: &AppState, op: &Value, basis: &Value) -> Result<Option<Category>, String> {
    Ok(match op["type"].as_str() {
        // A suggestion only records a proposal; the owner approves it in the window.
        Some("classify") if basis.as_str() == Some("assistant_suggestion") => None,
        Some("classify" | "assistAnswer" | "bulkClassify") => status_category(&op["status"]),
        Some("mirrorConfirm") => Some(Category::MirrorConfirmation),
        // Grouped Undo is not limited to the agent's own groups, so restoring an erase or
        // redownload mark or a backup assertion that a group replaced counts as saving one.
        // With several kinds restored, the category names the one that loses the most.
        Some("undoGroup") => {
            let restored = restored_members(&crate::document(s)?, &op["groupId"]);
            if restored.iter().any(|(_, status)| status == "erase") {
                Some(Category::Erase)
            } else if restored.iter().any(|(_, status)| status == "redownload") {
                Some(Category::Redownload)
            } else if restored.is_empty() {
                None
            } else {
                Some(Category::BackupAssertion)
            }
        }
        Some("note" | "undo" | "view" | "review" | "assist" | "adaptiveControl"
            | "adaptiveProposal" | "inventoryPriority" | "mirrorBind") => None,
        _ => return Err("Unsupported operation".into()),
    })
}

fn ui_sensitivity(command: &Value) -> Result<Option<Category>, String> {
    Ok(match command["action"].as_str() {
        Some("setAutoCopy") => (command["enabled"] == true).then_some(Category::Copy),
        // Only Next saves. Choose pre-selects a choice the owner still sees and can change.
        Some("ezReview") if command["mode"] == "next" => status_category(&command["choice"]),
        Some("ezReview" | "setFollowAI" | "openPanel" | "closePanels" | "refreshVisible"
            | "searchKnownFolders" | "flushPending" | "retryPending" | "compareConflict"
            | "closeWindow" | "exitApp" | "retryExit" | "cancelExit" | "setSavedRecords"
            | "setNotifications" | "setAssistanceOverride" | "navigateAssistance"
            | "setCopyDetails" | "setGatewayDetails" | "setAssistanceScanDetails"
            | "setAssistanceDetails" | "setRowMenu" | "setEntrySelection"
            | "clearEntrySelection" | "openSelectionReview" | "retryReviewed"
            | "dismissFeedback" | "listPending" | "readPendingText") => None,
        _ => return Err("Unsupported UI action".into()),
    })
}

/// Members of an open grouped mark whose earlier decision was an erase or redownload mark
/// or a backup assertion, as (path, status). Undoing the group restores those decisions.
fn restored_members(doc: &Value, group: &Value) -> Vec<(String, String)> {
    doc["history"].as_array()
        .and_then(|history| history.iter().rev().find(|event| event["id"] == *group
            && event["type"] == "bulkClassify" && event["undoneAt"].is_null()))
        .and_then(|event| event["members"].as_array())
        .map(|members| members.iter().filter(|member| status_category(&member["before"]["status"]).is_some())
            .map(|member| (member["target"]["path"].as_str().unwrap_or("").to_owned(),
                member["before"]["status"].as_str().unwrap_or("").to_owned()))
            .collect())
        .unwrap_or_default()
}

/// Fields that legitimately change between the first request and its approved repeat:
/// fences and identifiers. Everything else decides what happens and is hashed.
fn volatile_fields(method: &str) -> &'static [&'static str] {
    match method {
        "mutate" => &["approvalId", "operationId", "expectedRevision", "expectedInstanceId"],
        "control_copy_queue" => &["approvalId", "operationId", "expectedRevision", "expectedInstanceId",
            "expectedQueueSignature", "expectedSourceVolumeSignature", "expectedConflictFingerprint"],
        "recover_review" => &["approvalId", "operationId", "expectedInstanceId"],
        "control_ui" => &["approvalId", "operationId", "expectedRevision", "expectedInstanceId",
            "expectedUiSessionId", "expectedQueueSignature", "expectedSourceVolumeSignature"],
        _ => &["approvalId"],
    }
}

fn decisive_request(method: &str, params: &Value) -> Value {
    let mut decisive = params.clone();
    if let Some(fields) = decisive.as_object_mut() {
        for field in volatile_fields(method) {
            fields.remove(*field);
        }
    }
    // A grouped target's metadata fingerprint is a fence on the current entry, not a choice.
    if method == "mutate" && decisive["operation"]["type"] == "bulkClassify" {
        if let Some(targets) = decisive["operation"]["targets"].as_array_mut() {
            for target in targets.iter_mut().filter_map(Value::as_object_mut) {
                target.remove("fingerprint");
            }
        }
    }
    crate::canonical_json(&json!({"method":method,"params":decisive}))
}

fn request_hash(method: &str, params: &Value) -> Result<String, String> {
    Ok(hash(&serde_json::to_vec(&decisive_request(method, params)).map_err(error)?))
}

fn status_label(status: &str) -> &'static str {
    match status {
        "erase" => "To be ERASED",
        "on-external" => "Already on F:",
        "manual-confirmed" => "Confirmed Manual Backup",
        "manual-pending" => "Marked for Manual Backup",
        "migrate-now" => "Migrate now",
        "last-moment" => "Migrate Last Moment",
        "redownload" => "To Redownload",
        _ => "Needs attention",
    }
}

fn clip(text: &str, limit: usize) -> String {
    let mut clipped: String = text.chars().take(limit).collect();
    if clipped.len() < text.len() {
        clipped.push('…');
    }
    clipped
}

fn described_path(s: &AppState, path: &str) -> String {
    let kind = if filesystem::identify(path, &s.volumes).is_ok() {
        match filesystem::inspect(std::path::Path::new(path)).kind.as_str() {
            "unavailable" => "not found now".to_owned(),
            kind => kind.to_owned(),
        }
    } else {
        "outside the review drives".to_owned()
    };
    format!("{} ({kind})", clip(path, PATH_CHARS))
}

fn listed(paths: impl Iterator<Item = String>, total: usize) -> Vec<String> {
    let mut lines: Vec<String> = paths.take(LISTED_PATHS).map(|path| clip(&path, PATH_CHARS)).collect();
    if total > lines.len() {
        lines.push(format!("…and {} more", total - lines.len()));
    }
    lines
}

fn entries(count: usize) -> String {
    if count == 1 { "1 entry".into() } else { format!("{count} entries") }
}

/// What the owner reads: built here, in plain words, from the same request whose hash is
/// approved and from the saved review. Agent free text is never part of it.
fn describe(s: &AppState, method: &str, params: &Value) -> (String, Vec<String>) {
    let text = |value: &Value| value.as_str().unwrap_or("").to_owned();
    match method {
        "mutate" => {
            let op = &params["operation"];
            let status = op["status"].as_str().unwrap_or("");
            match op["type"].as_str() {
                Some("classify") => (format!("Mark as \"{}\": {}", status_label(status),
                    described_path(s, &text(&op["path"]))), Vec::new()),
                Some("assistAnswer") => (format!("Answer the review question: mark as \"{}\": {}",
                    status_label(status), described_path(s, &text(&op["path"]))), Vec::new()),
                Some("bulkClassify") => {
                    let targets = op["targets"].as_array().map(Vec::as_slice).unwrap_or_default();
                    (format!("Mark {} as \"{}\"", entries(targets.len()), status_label(status)),
                        listed(targets.iter().map(|target| text(&target["path"])), targets.len()))
                }
                Some("undoGroup") => {
                    let restored = restored_members(&crate::document(s).unwrap_or_default(), &op["groupId"]);
                    let count = |wanted: &str| restored.iter().filter(|(_, status)| status == wanted).count();
                    let parts: Vec<String> = ["erase", "redownload", "on-external", "manual-confirmed"].into_iter()
                        .filter(|status| count(status) > 0)
                        .map(|status| format!("\"{}\" on {}", status_label(status), entries(count(status))))
                        .collect();
                    (format!("Undo a grouped mark, which restores {}", parts.join(" and ")),
                        listed(restored.iter().map(|(path, _)| path.clone()), restored.len()))
                }
                Some("mirrorConfirm") => {
                    let digest = text(&op["membershipDigest"]);
                    match crate::mirror_service::prepared_scope(s, &digest) {
                        Some(scope) => (format!("Confirm the manual mirror for {} ↔ {}",
                            clip(&scope.source, PATH_CHARS), clip(&scope.mirror, PATH_CHARS)),
                            vec![format!("{} files and {} folders match; {} listed exceptions",
                                scope.files, scope.folders, scope.exceptions)]),
                        None => ("Confirm a manual mirror backup".into(),
                            vec![format!("Prepared membership {}… is not open in the app now; the request will be refused unless it is prepared again.",
                                clip(&digest, 12))]),
                    }
                }
                _ => ("Change saved review decisions".into(), Vec::new()),
            }
        }
        "control_copy_queue" => (match (params["action"].as_str(), params["mode"].as_str()) {
            (Some("start"), Some("ordered")) => "Start copying in order (all \"Migrate now\" marks)".into(),
            (Some("start"), Some("all")) => "Copy everything (all \"Migrate now\" marks)".into(),
            (Some("start"), Some("last-moment-batch")) => "Copy all Last Moment marks".into(),
            (Some("start"), Some("last-moment")) =>
                format!("Start a Last Moment copy of {}", described_path(s, &text(&params["scope"]))),
            (Some("resume"), _) => "Resume the paused copy pass".into(),
            (Some("startSeparate"), _) => format!("Copy {} to the backup drive under the new name \"{}\"",
                clip(&text(&params["sourcePath"]), PATH_CHARS), clip(&text(&params["alternateName"]), 255)),
            _ => "Start copying to the backup drive".into(),
        }, Vec::new()),
        "recover_review" => ("Recover the journal from its backup copy".into(),
            vec![format!("Backup copy SHA-256 {}…", clip(&text(&params["expectedBackupSha256"]), 16))]),
        "control_ui" => {
            let command = &params["command"];
            if command["action"] == "setAutoCopy" {
                return ("Turn Auto-copy on".into(),
                    vec!["New \"Migrate now\" marks are then copied without another click while the app is open.".into()]);
            }
            let label = status_label(command["choice"].as_str().unwrap_or(""));
            let question = crate::assisted_review_service(s).ok()
                .map(|view| view["question"].clone())
                .filter(|question| question["id"] == command["questionId"]);
            match question {
                Some(question) => (format!("EZ review: mark as \"{label}\": {}",
                    described_path(s, &text(&question["path"]))), Vec::new()),
                None => (format!("EZ review: mark the shown question as \"{label}\""),
                    vec!["The question shown in EZ review has changed since this request; it will not apply to a different question.".into()]),
            }
        }
        _ => ("Change the review".into(), Vec::new()),
    }
}

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

#[derive(Clone, Copy, PartialEq)]
enum Decision {
    Waiting,
    Allowed(DateTime<Utc>),
    Denied,
}

#[derive(Clone, Copy)]
enum Closed {
    Used,
    Expired,
    Denied,
}

struct Held {
    id: String,
    digest: String,
    method: String,
    category: Category,
    summary: String,
    details: Vec<String>,
    reason: String,
    created_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    decision: Decision,
}

#[derive(Default)]
struct Book {
    held: Vec<Held>,
    closed: VecDeque<(String, Closed)>,
    revision: u64,
    lifetime: Option<Duration>,
}

impl Book {
    fn close(&mut self, id: String, kind: Closed) {
        self.closed.push_back((id, kind));
        if self.closed.len() > CLOSED_MEMORY {
            self.closed.pop_front();
        }
        self.revision += 1;
    }
    fn sweep(&mut self, now: DateTime<Utc>) {
        let (expired, live): (Vec<Held>, Vec<Held>) =
            std::mem::take(&mut self.held).into_iter().partition(|held| held.expires_at <= now);
        self.held = live;
        for held in expired {
            let kind = if held.decision == Decision::Denied { Closed::Denied } else { Closed::Expired };
            self.close(held.id, kind);
        }
    }
}

fn held_result(held: &Held) -> Value {
    json!({"approvalRequired":true,"approvalId":held.id,"status":"pending","summary":held.summary,
        "expiresAt":stamp(held.expires_at),"next":NEXT})
}

pub(crate) enum Taken {
    /// Still waiting for the owner: the same approvalRequired result.
    Waiting(Value),
    /// Allowed and now used up: the record to keep with the provenance.
    Allowed(Value),
}

/// In-memory approvals for this app run.
#[derive(Default)]
pub(crate) struct Approvals {
    book: Mutex<Book>,
}

impl Approvals {
    fn hold(&self, method: &str, category: Category, digest: String, summary: String,
        details: Vec<String>, reason: String) -> Result<Value, String> {
        let mut book = self.book.lock().map_err(error)?;
        let now = Utc::now();
        book.sweep(now);
        if book.held.iter().filter(|held| held.decision != Decision::Denied).count() >= MAX_WAITING {
            return Err(FULL.into());
        }
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(error)?;
        let id = format!("approval-{}", random.iter().map(|b| format!("{b:02x}")).collect::<String>());
        let held = Held { id, digest, method: method.into(), category, summary, details, reason,
            created_at: now, expires_at: now + book.lifetime.unwrap_or(Duration::milliseconds(LIFETIME_MS)),
            decision: Decision::Waiting };
        let result = held_result(&held);
        book.held.push(held);
        book.revision += 1;
        Ok(result)
    }

    /// Checks a repeated request against its approval and, when allowed, uses it up in the
    /// same locked step, so two racing repeats can never both run.
    pub(crate) fn take(&self, id: &str, digest: &str) -> Result<Taken, String> {
        let mut book = self.book.lock().map_err(error)?;
        book.sweep(Utc::now());
        if let Some(position) = book.held.iter().position(|held| held.id == id) {
            if book.held[position].digest != digest {
                return Err(DIFFERS.into());
            }
            return match book.held[position].decision {
                Decision::Waiting => Ok(Taken::Waiting(held_result(&book.held[position]))),
                Decision::Denied => Err(DENIED.into()),
                Decision::Allowed(at) => {
                    let held = book.held.remove(position);
                    let record = json!({"approvalId":held.id,"approvedAt":stamp(at),"summary":held.summary,
                        "category":held.category.label()});
                    book.close(held.id, Closed::Used);
                    Ok(Taken::Allowed(record))
                }
            };
        }
        match book.closed.iter().rev().find(|(closed, _)| closed == id).map(|(_, kind)| *kind) {
            Some(Closed::Used) => Err(USED.into()),
            Some(Closed::Expired) => Err(EXPIRED.into()),
            Some(Closed::Denied) => Err(DENIED.into()),
            None => Err(UNKNOWN.into()),
        }
    }

    /// Requests waiting for the owner's click, oldest first.
    pub(crate) fn list(&self) -> Result<Value, String> {
        let mut book = self.book.lock().map_err(error)?;
        let now = Utc::now();
        book.sweep(now);
        let requests: Vec<Value> = book.held.iter().filter(|held| held.decision == Decision::Waiting)
            .map(|held| json!({"approvalId":held.id,"method":held.method,"category":held.category.label(),
                "summary":held.summary,"details":held.details,"reason":held.reason,
                "createdAt":stamp(held.created_at),"expiresAt":stamp(held.expires_at)}))
            .collect();
        Ok(json!({"revision":book.revision,"now":stamp(now),"requests":requests}))
    }

    pub(crate) fn resolve(&self, id: &str, allow: bool) -> Result<Value, String> {
        let mut book = self.book.lock().map_err(error)?;
        let now = Utc::now();
        book.sweep(now);
        let held = book.held.iter_mut().find(|held| held.id == id && held.decision == Decision::Waiting)
            .ok_or("This AI request is no longer waiting. It may have expired or been answered already.")?;
        held.decision = if allow { Decision::Allowed(now) } else { Decision::Denied };
        book.revision += 1;
        Ok(json!({"approvalId":id,"status":if allow {"allowed"} else {"denied"}}))
    }

    /// For the window's regular poll: how many requests wait, and a revision that changes
    /// whenever the list does.
    pub(crate) fn counts(&self) -> Value {
        let Ok(mut book) = self.book.lock() else {
            return json!({"pending":0,"revision":null,"problem":"Waiting AI requests cannot be read."});
        };
        book.sweep(Utc::now());
        let pending = book.held.iter().filter(|held| held.decision == Decision::Waiting).count();
        json!({"pending":pending,"revision":book.revision})
    }

    #[cfg(test)]
    pub(crate) fn set_lifetime(&self, lifetime: Duration) {
        self.book.lock().unwrap().lifetime = Some(lifetime);
    }
}

/// Adds recorded context, such as the owner's approval, to a provenance record.
pub(crate) fn extend(mut provenance: Value, extension: &Value) -> Value {
    if let (Some(target), Some(extra)) = (provenance.as_object_mut(), extension.as_object()) {
        for (key, value) in extra {
            target.insert(key.clone(), value.clone());
        }
    }
    provenance
}

pub(crate) struct Gated {
    /// The request without approvalId, for the existing route.
    pub(crate) params: Value,
    /// Set when the request must wait: the approvalRequired result to return instead.
    pub(crate) hold: Option<Value>,
    /// `{"userApproval":…}` when the owner allowed this request, otherwise null.
    pub(crate) extension: Value,
}

/// Every gateway request passes here before its route runs.
pub(crate) fn gate(s: &AppState, method: &str, params: &Value) -> Result<Gated, String> {
    let approval_id = match params.get("approvalId") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_str().filter(|id| !id.is_empty() && id.len() <= 100)
            .ok_or("approvalId must be the value returned with approvalRequired.")?.to_owned()),
    };
    let mut stripped = params.clone();
    if let Some(fields) = stripped.as_object_mut() {
        fields.remove("approvalId");
    }
    let Some(category) = sensitivity(s, method, &stripped)? else {
        if approval_id.is_some() {
            return Err(NOT_NEEDED.into());
        }
        return Ok(Gated { params: stripped, hold: None, extension: Value::Null });
    };
    let reason = stripped["reason"].as_str().unwrap_or("");
    if stripped["basis"] != "user_instruction" || reason.trim().is_empty() || reason.len() > 8000 {
        return Err(NEEDS_INSTRUCTION.into());
    }
    let digest = request_hash(method, &stripped)?;
    let Some(id) = approval_id else {
        let (summary, details) = describe(s, method, &stripped);
        let held = s.approvals.hold(method, category, digest, summary, details, clip(reason, REASON_CHARS))?;
        return Ok(Gated { params: stripped, hold: Some(held), extension: Value::Null });
    };
    match s.approvals.take(&id, &digest)? {
        Taken::Waiting(held) => Ok(Gated { params: stripped, hold: Some(held), extension: Value::Null }),
        Taken::Allowed(record) => Ok(Gated { params: stripped, hold: None, extension: json!({"userApproval":record}) }),
    }
}

#[tauri::command]
pub(crate) fn list_agent_approvals(state: tauri::State<'_, Shared>) -> Result<Value, String> {
    state.approvals.list()
}

#[tauri::command]
pub(crate) fn resolve_agent_approval(
    state: tauri::State<'_, Shared>,
    approval_id: String,
    allow: bool,
) -> Result<Value, String> {
    state.approvals.resolve(&approval_id, allow)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document;
    use Category::*;

    /// Every advertised gateway method, every `mutate` operation type and every
    /// `control_ui` action, with its classification. A method or UI action the app accepts
    /// that is missing here fails `the_table_lists_every_method_and_ui_action`.
    fn table(s: &AppState) -> Vec<(&'static str, Value, Option<Category>)> {
        let path = format!("{}\\Work", s.volumes[0].root);
        let op = |op: Value| json!({"basis":"user_instruction","operation":op});
        let ui = |command: Value| json!({"command":command});
        let ez = |mode: &str, choice: &str| ui(json!({"action":"ezReview","mode":mode,"questionId":"a".repeat(64),"choice":choice}));
        let none = json!({});
        vec![
            ("get_state", none.clone(), None), ("get_review_view", none.clone(), None),
            ("list_folder", none.clone(), None), ("get_details", none.clone(), None),
            ("list_decisions", none.clone(), None), ("list_suggestions", none.clone(), None),
            ("read_review_text", none.clone(), None), ("get_review_group", none.clone(), None),
            ("get_status", none.clone(), None), ("get_assisted_review", none.clone(), None),
            ("next_attention", none.clone(), None), ("search_dirs", none.clone(), None),
            ("audit_status", none.clone(), None), ("audit_notifications", none.clone(), None),
            ("copy_queue_snapshot", none.clone(), None), ("get_ui_state", none.clone(), None),
            ("get_recovery_state", none.clone(), None), ("preview_mirror_binding", none.clone(), None),
            ("mirror_comparison_status", none.clone(), None), ("read_mirror_evidence", none.clone(), None),
            ("read_mirror_confirmation", none.clone(), None), ("preview_copy_conflict", none.clone(), None),
            ("get_adaptive_question_packet", none.clone(), None), ("read_copy_effect_history", none.clone(), None),
            ("export_journal", none.clone(), None),
            ("scan", none.clone(), None), ("audit_control", none.clone(), None),
            ("audit_read_notifications", none.clone(), None), ("start_mirror_comparison", none.clone(), None),
            ("cancel_mirror_comparison", none.clone(), None), ("prepare_mirror_confirmation", none.clone(), None),
            ("reconcile_copy_history", none.clone(), None),
            ("recover_review", none.clone(), Some(Recovery)),
            ("control_copy_queue", json!({"action":"start"}), Some(Copy)),
            ("control_copy_queue", json!({"action":"resume"}), Some(Copy)),
            ("control_copy_queue", json!({"action":"startSeparate"}), Some(Copy)),
            ("control_copy_queue", json!({"action":"pause"}), None),
            ("mutate", op(json!({"type":"classify","path":path,"status":"erase"})), Some(Erase)),
            ("mutate", op(json!({"type":"classify","path":path,"status":"on-external"})), Some(BackupAssertion)),
            ("mutate", op(json!({"type":"classify","path":path,"status":"manual-confirmed"})), Some(BackupAssertion)),
            ("mutate", op(json!({"type":"classify","path":path,"status":"migrate-now"})), None),
            ("mutate", op(json!({"type":"classify","path":path,"status":"last-moment"})), None),
            ("mutate", op(json!({"type":"classify","path":path,"status":"redownload"})), Some(Redownload)),
            ("mutate", op(json!({"type":"classify","path":path,"status":"manual-pending"})), None),
            ("mutate", op(json!({"type":"classify","path":path,"status":"attention"})), None),
            ("mutate", json!({"basis":"assistant_suggestion","operation":{"type":"classify","path":path,"status":"erase"}}), None),
            ("mutate", json!({"basis":"assistant_suggestion","operation":{"type":"classify","path":path,"status":"redownload"}}), None),
            ("mutate", op(json!({"type":"assistAnswer","status":"erase"})), Some(Erase)),
            ("mutate", op(json!({"type":"assistAnswer","status":"redownload"})), Some(Redownload)),
            ("mutate", op(json!({"type":"assistAnswer","status":"on-external"})), Some(BackupAssertion)),
            ("mutate", op(json!({"type":"assistAnswer","status":"manual-confirmed"})), Some(BackupAssertion)),
            ("mutate", op(json!({"type":"assistAnswer","status":"manual-pending"})), None),
            ("mutate", op(json!({"type":"bulkClassify","status":"erase"})), Some(Erase)),
            ("mutate", op(json!({"type":"bulkClassify","status":"redownload"})), Some(Redownload)),
            ("mutate", op(json!({"type":"bulkClassify","status":"on-external"})), Some(BackupAssertion)),
            ("mutate", op(json!({"type":"bulkClassify","status":"manual-confirmed"})), Some(BackupAssertion)),
            ("mutate", op(json!({"type":"bulkClassify","status":"migrate-now"})), None),
            ("mutate", op(json!({"type":"mirrorConfirm"})), Some(MirrorConfirmation)),
            ("mutate", op(json!({"type":"undoGroup","groupId":"no-such-group"})), None),
            ("mutate", op(json!({"type":"note"})), None), ("mutate", op(json!({"type":"undo"})), None),
            ("mutate", op(json!({"type":"view"})), None), ("mutate", op(json!({"type":"review"})), None),
            ("mutate", op(json!({"type":"assist"})), None), ("mutate", op(json!({"type":"adaptiveControl"})), None),
            ("mutate", op(json!({"type":"adaptiveProposal"})), None),
            ("mutate", op(json!({"type":"inventoryPriority"})), None), ("mutate", op(json!({"type":"mirrorBind"})), None),
            ("control_ui", ui(json!({"action":"setAutoCopy","enabled":true})), Some(Copy)),
            ("control_ui", ui(json!({"action":"setAutoCopy","enabled":false})), None),
            ("control_ui", ez("next", "erase"), Some(Erase)),
            ("control_ui", ez("next", "on-external"), Some(BackupAssertion)),
            ("control_ui", ez("next", "manual-confirmed"), Some(BackupAssertion)),
            ("control_ui", ez("next", "migrate-now"), None), ("control_ui", ez("next", "last-moment"), None),
            ("control_ui", ez("next", "redownload"), Some(Redownload)), ("control_ui", ez("next", "manual-pending"), None),
            ("control_ui", ez("next", "children"), None), ("control_ui", ez("next", "compare"), None),
            ("control_ui", ez("next", "history"), None), ("control_ui", ez("choose", "erase"), None),
            ("control_ui", ez("choose", "redownload"), None),
            ("control_ui", ez("choose", "on-external"), None), ("control_ui", ez("skip", ""), None),
            ("control_ui", ui(json!({"action":"setFollowAI"})), None), ("control_ui", ui(json!({"action":"openPanel"})), None),
            ("control_ui", ui(json!({"action":"closePanels"})), None), ("control_ui", ui(json!({"action":"refreshVisible"})), None),
            ("control_ui", ui(json!({"action":"searchKnownFolders"})), None), ("control_ui", ui(json!({"action":"flushPending"})), None),
            ("control_ui", ui(json!({"action":"retryPending"})), None), ("control_ui", ui(json!({"action":"compareConflict"})), None),
            ("control_ui", ui(json!({"action":"closeWindow"})), None), ("control_ui", ui(json!({"action":"exitApp"})), None),
            ("control_ui", ui(json!({"action":"retryExit"})), None), ("control_ui", ui(json!({"action":"cancelExit"})), None),
            ("control_ui", ui(json!({"action":"setSavedRecords"})), None), ("control_ui", ui(json!({"action":"setNotifications"})), None),
            ("control_ui", ui(json!({"action":"setAssistanceOverride"})), None), ("control_ui", ui(json!({"action":"navigateAssistance"})), None),
            ("control_ui", ui(json!({"action":"setCopyDetails"})), None), ("control_ui", ui(json!({"action":"setGatewayDetails"})), None),
            ("control_ui", ui(json!({"action":"setAssistanceScanDetails"})), None), ("control_ui", ui(json!({"action":"setAssistanceDetails"})), None),
            ("control_ui", ui(json!({"action":"setRowMenu"})), None), ("control_ui", ui(json!({"action":"setEntrySelection"})), None),
            ("control_ui", ui(json!({"action":"clearEntrySelection"})), None), ("control_ui", ui(json!({"action":"openSelectionReview"})), None),
            ("control_ui", ui(json!({"action":"retryReviewed"})), None), ("control_ui", ui(json!({"action":"dismissFeedback"})), None),
            ("control_ui", ui(json!({"action":"listPending"})), None), ("control_ui", ui(json!({"action":"readPendingText"})), None),
        ]
    }

    #[test]
    fn every_method_operation_and_ui_action_has_its_listed_classification() {
        let s = crate::tests::fixture();
        for (method, params, expected) in table(&s) {
            assert_eq!(sensitivity(&s, method, &params).unwrap(), expected, "{method} {params}");
        }
        for (method, params) in [("resolve_agent_approval", json!({})), ("list_agent_approvals", json!({})),
            ("delete", json!({})), ("mutate", json!({"operation":{"type":"approve"}})),
            ("mutate", json!({"operation":{}})), ("control_copy_queue", json!({"action":"cancel"})),
            ("control_ui", json!({"command":{"action":"resolveAgentApproval"}})),
            ("control_ui", json!({"command":{"action":"pressKey"}})), ("control_ui", json!({}))] {
            assert!(sensitivity(&s, method, &params).is_err(), "{method} {params} must be refused");
        }
    }

    #[test]
    fn the_table_lists_every_method_and_ui_action() {
        let s = crate::tests::fixture();
        let rows = table(&s);
        let methods: std::collections::BTreeSet<&str> = rows.iter().map(|(method, _, _)| *method).collect();
        let api = crate::gateway::api_capabilities();
        let advertised: std::collections::BTreeSet<&str> = api["methods"].as_array().unwrap().iter()
            .map(|method| method.as_str().unwrap()).collect();
        assert_eq!(methods, advertised, "every advertised gateway method needs a classification row");
        let actions: std::collections::BTreeSet<String> = rows.iter()
            .filter_map(|(method, params, _)| (*method == "control_ui").then(|| params["command"]["action"].as_str().unwrap().to_owned()))
            .collect();
        // Any quoted camelCase word in ui_control.rs that its validator accepts as an action
        // is an action an agent can send, and so must have a row.
        let source = include_str!("ui_control.rs");
        let accepted: std::collections::BTreeSet<String> = source.split('"')
            .filter(|word| !word.is_empty() && word.chars().all(|c| c.is_ascii_alphabetic()))
            .filter(|word| crate::ui_control::accepts_action(word))
            .map(String::from).collect();
        assert_eq!(actions, accepted, "every UI action the validator accepts needs a classification row");
    }

    #[test]
    fn decisive_fields_are_hashed_and_fences_are_not() {
        let base = json!({"expectedInstanceId":"one","expectedRevision":4,"operationId":"first-id",
            "basis":"user_instruction","reason":"the user asked",
            "operation":{"type":"bulkClassify","status":"erase","confirmed":true,"acknowledgeQueueEffects":true,
                "targets":[{"path":"C:\\A","volumeId":"v","relativePath":"A","kind":"folder","fingerprint":"f1"}]}});
        let digest = request_hash("mutate", &base).unwrap();
        let mut fences = base.clone();
        fences["expectedInstanceId"] = json!("two");
        fences["expectedRevision"] = json!(9);
        fences["operationId"] = json!("second-id");
        fences["approvalId"] = json!("approval-x");
        fences["operation"]["targets"][0]["fingerprint"] = json!("f2");
        assert_eq!(request_hash("mutate", &fences).unwrap(), digest);
        for (pointer, value) in [("/operation/status", json!("on-external")), ("/operation/targets/0/path", json!("C:\\B")),
            ("/operation/targets/0/kind", json!("file")), ("/operation/type", json!("classify")),
            ("/reason", json!("something else")), ("/operation/acknowledgeFolderEffects", json!(true))] {
            let mut changed = base.clone();
            match changed.pointer_mut(pointer) {
                Some(slot) => *slot = value,
                None => { changed["operation"]["acknowledgeFolderEffects"] = value; }
            }
            assert_ne!(request_hash("mutate", &changed).unwrap(), digest, "{pointer} decides what happens");
        }
        assert_ne!(request_hash("control_ui", &base).unwrap(), digest, "the method is hashed");
    }

    #[test]
    fn a_held_request_waits_then_runs_once_and_closed_ids_say_why() {
        let s = crate::tests::fixture();
        let held = s.approvals.hold("mutate", Erase, "digest".into(), "Mark".into(), Vec::new(), "why".into()).unwrap();
        let id = held["approvalId"].as_str().unwrap();
        assert_eq!(held["approvalRequired"], true);
        assert!(matches!(s.approvals.take(id, "digest").unwrap(), Taken::Waiting(again) if again == held));
        assert_eq!(s.approvals.take(id, "other").err().unwrap(), DIFFERS);
        assert_eq!(s.approvals.counts()["pending"], 1);
        s.approvals.resolve(id, true).unwrap();
        assert!(s.approvals.resolve(id, false).is_err(), "an answered request cannot be answered again");
        assert_eq!(s.approvals.counts()["pending"], 0);
        let Taken::Allowed(record) = s.approvals.take(id, "digest").unwrap() else { panic!("allowed") };
        assert_eq!(record["approvalId"], id);
        assert_eq!(s.approvals.take(id, "digest").err().unwrap(), USED);
        assert_eq!(s.approvals.take("approval-unknown", "digest").err().unwrap(), UNKNOWN);
        let denied = s.approvals.hold("mutate", Erase, "d".into(), "Mark".into(), Vec::new(), "why".into()).unwrap();
        let denied = denied["approvalId"].as_str().unwrap();
        s.approvals.resolve(denied, false).unwrap();
        assert_eq!(s.approvals.take(denied, "d").err().unwrap(), DENIED);
        s.approvals.set_lifetime(Duration::milliseconds(1));
        let late = s.approvals.hold("mutate", Erase, "e".into(), "Mark".into(), Vec::new(), "why".into()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        let late = late["approvalId"].as_str().unwrap();
        assert!(s.approvals.resolve(late, true).is_err(), "an expired request cannot be allowed");
        assert_eq!(s.approvals.take(late, "e").err().unwrap(), EXPIRED);
        assert_eq!(s.approvals.take(denied, "d").err().unwrap(), DENIED, "a denial is remembered after it expires");
    }

    #[test]
    fn at_most_eight_requests_wait_and_none_is_evicted() {
        let s = crate::tests::fixture();
        let ids: Vec<String> = (0..MAX_WAITING).map(|n| s.approvals.hold("mutate", Erase, format!("d{n}"),
            "Mark".into(), Vec::new(), "why".into()).unwrap()["approvalId"].as_str().unwrap().to_owned()).collect();
        assert_eq!(s.approvals.hold("mutate", Erase, "d9".into(), "Mark".into(), Vec::new(), "why".into()).err().unwrap(), FULL);
        assert_eq!(s.approvals.list().unwrap()["requests"].as_array().unwrap().len(), MAX_WAITING);
        s.approvals.resolve(&ids[0], false).unwrap();
        assert!(s.approvals.hold("mutate", Erase, "d9".into(), "Mark".into(), Vec::new(), "why".into()).is_ok(),
            "a denied request no longer occupies a place");
    }

    #[test]
    fn summaries_are_built_from_the_request_not_from_the_reason() {
        let s = crate::tests::fixture();
        let path = format!("{}\\Work", s.volumes[0].root);
        let (summary, _) = describe(&s, "mutate", &json!({"reason":"Mark as \"Migrate now\": harmless",
            "operation":{"type":"classify","path":path,"status":"erase"}}));
        assert_eq!(summary, format!("Mark as \"To be ERASED\": {path} (folder)"));
        let targets: Vec<Value> = (0..37).map(|n| json!({"path":format!("{path}\\item-{n}")})).collect();
        let (summary, details) = describe(&s, "mutate", &json!({"operation":{"type":"bulkClassify","status":"on-external","targets":targets}}));
        assert_eq!(summary, "Mark 37 entries as \"Already on F:\"");
        assert_eq!(details.len(), LISTED_PATHS + 1);
        assert_eq!(details.last().unwrap(), "…and 32 more");
        assert_eq!(describe(&s, "control_copy_queue", &json!({"action":"start","mode":"ordered"})).0,
            "Start copying in order (all \"Migrate now\" marks)");
        assert_eq!(describe(&s, "control_ui", &json!({"command":{"action":"setAutoCopy","enabled":true}})).0, "Turn Auto-copy on");
        assert_eq!(describe(&s, "recover_review", &json!({"expectedBackupSha256":"b".repeat(64)})).0,
            "Recover the journal from its backup copy");
        assert!(document(&s).unwrap()["decisions"].as_object().unwrap().is_empty(), "describing saves nothing");
    }

    #[test]
    fn only_the_owners_answer_unblocks_and_the_reason_is_shown_as_given() {
        let s = crate::tests::fixture();
        let path = format!("{}\\Work", s.volumes[0].root);
        let params = json!({"basis":"user_instruction","reason":"x".repeat(2_000),
            "operation":{"type":"classify","path":path,"status":"erase"}});
        let gated = gate(&s, "mutate", &params).unwrap();
        let held = gated.hold.unwrap();
        let listed = s.approvals.list().unwrap();
        let request = &listed["requests"][0];
        assert_eq!(request["approvalId"], held["approvalId"]);
        assert_eq!(request["category"], "erase-mark");
        assert_eq!(request["reason"].as_str().unwrap().chars().count(), REASON_CHARS + 1);
        let mut suggestion = params.clone();
        suggestion["basis"] = json!("assistant_suggestion");
        assert!(gate(&s, "mutate", &suggestion).unwrap().hold.is_none());
        let mut navigation = params.clone();
        navigation["basis"] = json!("navigation");
        assert_eq!(gate(&s, "mutate", &navigation).err().unwrap(), NEEDS_INSTRUCTION);
        let mut harmless = params.clone();
        harmless["operation"]["status"] = json!("migrate-now");
        harmless["approvalId"] = held["approvalId"].clone();
        assert_eq!(gate(&s, "mutate", &harmless).err().unwrap(), NOT_NEEDED);
    }
}
