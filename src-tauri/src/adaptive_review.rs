//! External interview mode. Model replies are local, proposal-only records.
//! The caller owns source observation, authorization and journal commits.
use crate::{assistance, filesystem, mirror, store, AppState, Shared};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{path::{Path,PathBuf}, sync::{atomic::{AtomicBool,AtomicU64,Ordering},Mutex}};

const SLATE_LIMIT: usize = 12;
const MAX_QUESTIONS: u64 = 128;
const REQUEST_BYTES: usize = 24 * 1024;
const REPLY_BYTES: usize = 8 * 1024;

#[derive(Default)]
pub(crate) struct Runtime {
    exchange: Mutex<Option<Exchange>>,
    preparation: Mutex<()>,
    canceled: AtomicBool,
    pub(crate) tdsh: Mutex<()>,
    pub(crate) tdsh_cancel: AtomicU64,
}

impl Runtime {
    pub(crate) fn interrupt(&self) { self.canceled.store(true,Ordering::SeqCst); }
    pub(crate) fn reopen(&self) { self.canceled.store(false,Ordering::SeqCst); }
    pub(crate) fn interrupted(&self) -> bool { self.canceled.load(Ordering::SeqCst) }
}

#[derive(Clone)]
pub(crate) struct Evidence {
    pub(crate) scope: String,
    pub(crate) scan_stamp: String,
    pub(crate) membership_digest: String,
    pub(crate) source_receipt: Value,
}

#[derive(Clone)]
struct Exchange {
    instance: String,
    revision: u64,
    review: String,
    session: String,
    evidence: Evidence,
    public: Value,
    candidates: Vec<(String, Value)>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Reply {
    version: u32,
    request_id: String,
    candidate_id: String,
    question: String,
    reason: String,
    recommendation: String,
}

fn random_id() -> Result<String, String> {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).map_err(store::error)?;
    Ok(store::hash(&bytes))
}

pub(crate) fn active(doc: &Value) -> bool {
    doc["adaptiveInterview"]["mode"] == "external"
}

fn session(doc: &Value) -> Result<&str, String> {
    doc["adaptiveInterview"]["sessionId"].as_str().ok_or("No active external interview".into())
}

fn remaining(doc: &Value) -> u64 {
    doc["adaptiveInterview"]["questionLimit"].as_u64().unwrap_or(0)
        .saturating_sub(doc["adaptiveInterview"]["proposals"].as_u64().unwrap_or(0))
}

pub(crate) fn can_prepare_question(doc: &Value) -> bool {
    active(doc) && proposal(doc).is_none() && remaining(doc) > 0
}

pub(crate) fn state(doc: &Value) -> Value {
    let mode = if active(doc) { "external" } else { "local" };
    let saved = &doc["adaptiveInterview"];
    json!({"mode":mode,"sessionId":saved["sessionId"],"remainingQuestions":remaining(doc),
        "questionLimit":saved["questionLimit"],"proposalId":saved["proposal"]["question"]["id"],
        "connectedAt":saved["connectedAt"],"usage":"External client usage is not measured by this app."})
}

pub(crate) fn configure(s: &AppState, doc: &mut Value, request: &Value) -> Result<(), String> {
    match request["action"].as_str() {
        Some("external") => {
            let scope = doc["assistance"]["scope"].as_str().ok_or("Choose an interview scope first")?.to_owned();
            filesystem::safe(&scope, &s.volumes, false)?;
            let cap = request["questionLimit"].as_u64().filter(|n| (1..=MAX_QUESTIONS).contains(n))
                .ok_or("Choose a question limit between 1 and 128")?;
            if active(doc) && doc["adaptiveInterview"]["scope"] == scope {
                return Err("An external interview is already active for this scope.".into());
            }
            if doc["adaptiveInterview"].is_object() {
                if doc.get("adaptiveHistory").is_none() { doc["adaptiveHistory"] = json!([]); }
                let previous = doc["adaptiveInterview"].clone();
                doc["adaptiveHistory"].as_array_mut().ok_or("Saved external interview history needs recovery")?
                    .push(previous);
            }
            doc["adaptiveInterview"] = json!({"mode":"external","sessionId":random_id()?,
                "scope":scope,"questionLimit":cap,"proposals":0,"answers":[],"proposal":null,
                "startedAt":store::now()});
        }
        Some("local") => {
            if doc["adaptiveInterview"].is_object() {
                doc["adaptiveInterview"]["mode"] = json!("local");
                doc["adaptiveInterview"]["disconnectedAt"] = json!(store::now());
            }
        }
        Some("resume") => resume(s, doc)?,
        _ => return Err("Choose External model or Local questions".into()),
    }
    doc["schemaVersion"] = json!(2);
    Ok(())
}

pub(crate) fn scope_changed(doc: &mut Value, scope: &str) {
    if active(doc) && !doc["adaptiveInterview"]["scope"].as_str()
        .is_some_and(|saved| saved.eq_ignore_ascii_case(scope)) {
        doc["adaptiveInterview"]["mode"] = json!("local");
        doc["adaptiveInterview"]["disconnectedAt"] = json!(store::now());
    }
}

fn review_fence(doc: &Value) -> Result<String, String> {
    let fields = doc.as_object().ok_or("Invalid review document")?;
    // Navigation autosaves and receipt bookkeeping have no review authority.
    // Keep every other field in the fence, including decisions and suggestions.
    let review: std::collections::BTreeMap<_, _> = fields.iter()
        .filter(|(key, _)| !matches!(key.as_str(), "revision" | "updatedAt" |
            "view" | "viewProvenance" | "recentOperations" | "agentOperations"))
        .collect();
    Ok(store::hash(&serde_json::to_vec(&review).map_err(store::error)?))
}

fn recommendations(candidate: &Value) -> Vec<&'static str> {
    let mut actions = vec!["keep", "defer"];
    if candidate["kind"] == "folder" {
        actions.push("review-children");
    }
    if candidate["rebuildableHint"] == true {
        actions.push("ask-rebuildability");
    }
    actions
}

fn prompt(runtime: &Runtime, doc: &Value, instance: &str,
    evidence: Evidence, candidates: Vec<Value>) -> Result<(Value, u64), String> {
    let review_scope = doc["adaptiveInterview"]["scope"].as_str().unwrap_or("");
    if !active(doc) || session(doc)?.is_empty() || review_scope.is_empty()
        || (review_scope != evidence.scope && !(assistance::is_early_stamp(&evidence.scan_stamp)
            && filesystem::under(&evidence.scope, review_scope)))
    {
        return Err("Start an external interview from the desktop for this scope.".into());
    }
    if !doc["adaptiveInterview"]["proposal"].is_null() {
        return Err("The current question is waiting for the user's answer.".into());
    }
    if remaining(doc) == 0 {
        return Err("This external interview reached its question limit. Use local questions to continue.".into());
    }
    let revision = doc["revision"].as_u64().ok_or("Invalid journal revision")?;
    let review = review_fence(doc)?;
    let session_id = session(doc)?;
    let mut pending = runtime.exchange.lock().map_err(store::error)?;
    if let Some(previous) = &*pending {
        if previous.review == review && previous.session == session_id && previous.instance == instance
            && previous.evidence.scope == evidence.scope
            && previous.evidence.membership_digest == evidence.membership_digest
            && previous.evidence.scan_stamp == evidence.scan_stamp
            && previous.candidates.iter().map(|(_, candidate)| candidate)
                .eq(candidates.iter().filter(|candidate| candidate["manualConfirmation"] != true))
        {
            return Ok((previous.public.clone(), previous.revision));
        }
    }
    let mut mapped = Vec::new();
    let mut public = Vec::new();
    for candidate in candidates.into_iter().take(SLATE_LIMIT) {
        if candidate["manualConfirmation"] == true { continue; }
        let Some(kind @ ("folder" | "file")) = candidate["kind"].as_str() else { continue; };
        let category = if candidate["protected"] == true { "protected-exception" }
            else if candidate["rebuildableHint"] == true { "rebuild-candidate" } else { "ordinary" };
        let id = random_id()?;
        let bytes = candidate["bytes"].as_u64().unwrap_or(0);
        let bucket = if bytes == 0 { 0 } else { bytes.checked_next_power_of_two().unwrap_or(1 << 63) };
        public.push(json!({"id":id,"kind":kind,"category":category,"knownLeaves":candidate["files"],
            "sizeBucketBytes":bucket,"coverageGaps":candidate["coverageGaps"],"explicitExceptions":candidate["exceptions"],
            "allowedRecommendations":recommendations(&candidate)}));
        mapped.push((id, candidate));
    }
    if mapped.is_empty() {
        return Err("No eligible external question is ready. Review unknown branches or continue with local questions.".into());
    }
    let prior: Vec<Value> = doc["adaptiveInterview"]["answers"].as_array().into_iter().flatten()
        .rev().take(12).map(|item| json!({"choice":item["choice"],"kind":item["kind"]})).collect();
    let request_id = random_id()?;
    let packet = json!({"version":1,"requestId":request_id,"candidates":public,"priorAnswers":prior,
        "responseFields":{"version":1,"requestId":request_id,"candidateId":"Copy the chosen candidate's id.",
            "question":"A short plain-text question, at most 600 UTF-8 bytes.",
            "reason":"A short plain-text explanation, at most 1200 UTF-8 bytes.",
            "recommendation":"Copy one of the chosen candidate's allowedRecommendations."},
        "instructions":"Return one JSON object with exactly the responseFields keys. Use the values as instructions where indicated. Choose one opaque candidate. Offer preservation or inspection when uncertain. No answer or copy is authorized."});
    if serde_json::to_vec(&packet).map_err(store::error)?.len() > REQUEST_BYTES {
        return Err("The bounded model packet exceeds its size limit.".into());
    }
    *pending = Some(Exchange { instance:instance.into(),revision,review,session:session_id.into(),
        evidence, public:packet.clone(), candidates:mapped });
    Ok((packet, revision))
}

fn human_text(value: &str, limit: usize) -> bool {
    !value.trim().is_empty() && value.len() <= limit && !value.chars().any(char::is_control)
}

fn apply_proposal(runtime: &Runtime, doc: &mut Value, instance: &str, expected_revision: u64,
    reply: &Value, validate_evidence: impl FnOnce(&Evidence, &Value) -> Result<String, String>,
    provenance: &Value) -> Result<(), String> {
    if !active(doc) || !doc["adaptiveInterview"]["proposal"].is_null() || remaining(doc) == 0 {
        return Err("This external interview is not accepting another question.".into());
    }
    if serde_json::to_vec(reply).map_err(store::error)?.len() > REPLY_BYTES {
        return Err("The proposal exceeds its response limit.".into());
    }
    let reply: Reply = serde_json::from_value(reply.clone()).map_err(store::error)?;
    if reply.version != 1 || !human_text(&reply.question, 600) || !human_text(&reply.reason, 1200) {
        return Err("Submit one short, plain-text question with one explanation.".into());
    }
    let exchange = runtime.exchange.lock().map_err(store::error)?.clone()
        .ok_or("This model request expired. Read a fresh question packet.")?;
    if exchange.instance != instance || exchange.revision != expected_revision
        || exchange.review != review_fence(doc)?
        || exchange.session != session(doc)? || exchange.public["requestId"] != reply.request_id
    {
        return Err("The source review or model request changed. Read a new packet.".into());
    }
    let (_, candidate) = exchange.candidates.iter().find(|(id,_)| *id == reply.candidate_id)
        .ok_or("The model chose an ineligible candidate.")?;
    let recommendation = reply.recommendation.as_str();
    if !recommendations(candidate).contains(&recommendation) {
        return Err("The model proposed an unsupported action for this candidate.".into());
    }
    let verified_candidate = validate_evidence(&exchange.evidence, candidate)?;
    let mut question = candidate.clone();
    let id = store::hash(&serde_json::to_vec(&json!([exchange.session,reply.request_id,
        reply.candidate_id,exchange.evidence.membership_digest,verified_candidate,
        reply.question,reply.reason,reply.recommendation])).map_err(store::error)?);
    question["id"] = json!(id);
    question["prompt"] = json!(reply.question);
    question["reason"] = json!(reply.reason);
    question["source"] = json!("codex");
    question["status"] = json!("last-moment");
    question["agentStatus"] = Value::Null;
    question["manualConfirmation"] = json!(false);
    question["adaptive"] = json!(true);
    question["recommendation"] = json!(recommendation);
    if provenance["kind"] == "native-tdsh" {
        question["provider"] = json!("tdsh");
        question["model"] = provenance["model"].clone();
    }
    let count = doc["adaptiveInterview"]["proposals"].as_u64().unwrap_or(0);
    doc["adaptiveInterview"]["proposals"] = json!(count + 1);
    doc["adaptiveInterview"]["connectedAt"] = json!(store::now());
    doc["adaptiveInterview"]["proposal"] = json!({"question":question,"instanceId":instance,
        "scope":exchange.evidence.scope,"scanStamp":exchange.evidence.scan_stamp,
        "membershipDigest":exchange.evidence.membership_digest,
        "sourceReceipt":exchange.evidence.source_receipt,"candidateFence":verified_candidate,
        "presentedAt":store::now(),"provenance":provenance,"authority":"proposal-only"});
    Ok(())
}

pub(crate) fn proposal(doc: &Value) -> Option<&Value> {
    let value = &doc["adaptiveInterview"]["proposal"];
    (active(doc) && value.is_object()).then_some(value)
}

pub(crate) fn record_answer(doc: &mut Value, question: &Value, choice: &str) -> Result<(), String> {
    let Some(proposal) = proposal(doc).filter(|value| value["question"]["id"] == question["id"]) else {
        return Ok(());
    };
    let record = json!({"questionId":question["id"],"kind":question["kind"],"choice":choice,
        "path":question["path"],"proposal":proposal,"answeredAt":store::now()});
    doc["adaptiveInterview"]["answers"].as_array_mut().ok_or("Saved interview history needs recovery")?
        .push(record);
    doc["adaptiveInterview"]["proposal"] = Value::Null;
    Ok(())
}

fn instance(s: &AppState) -> Result<String, String> {
    s.gateway.lock().map_err(store::error)?["instanceId"].as_str().map(str::to_owned)
        .ok_or("The local MCP gateway is unavailable".into())
}

fn source_environment(s: &AppState) -> Result<mirror::SourceEnvironment<'_>, String> {
    if s.fixture {
        Ok(mirror::SourceEnvironment::Fixture {
            source_root:Path::new(&s.volumes.first().ok_or("Fixture source is unavailable")?.root)
        })
    } else {
        Ok(mirror::SourceEnvironment::Live { review_volumes:&s.volumes })
    }
}

fn evidence_directory(s: &AppState) -> PathBuf { s.runtime.join("interview-evidence") }

fn ready_scan(view: &Value) -> Option<&str> {
    matches!(view["phase"].as_str(), Some("question" | "complete"))
        .then(|| view["earlyStamp"].as_str().or_else(|| view["scopeStamp"].as_str())).flatten()
}

/// The evidence a question was prepared from is still what the inventory shows:
/// the same finished pass, no difference found below the scope since, and no
/// unobserved interval.
fn scope_check(s: &AppState, scope: &str, stamp: &str) -> Result<(), String> {
    if assistance::is_early_stamp(stamp) {
        return if assistance::early_branch_current(s, scope, stamp)? { Ok(()) }
        else { Err("The inventoried branch changed. Request a fresh question.".into()) };
    }
    let changed = || Err("Inventory or source observations changed. Request a fresh question; if the app was restarted, scan the scope again.".into());
    let Some((finished, _)) = stamp.strip_prefix("scope:").and_then(|rest| rest.rsplit_once('|')) else {
        return changed();
    };
    let db = s.index.connect()?;
    let Some(basis) = s.index.scope_basis(&db, scope)?.filter(|basis| basis.finished == finished) else {
        return changed();
    };
    // An unobserved interval is acceptable once every folder of the scope was checked again.
    let unobserved = s.audit.gap_since(scope, finished)?.is_some_and(|gap|
        basis.verify_gap.as_ref().is_none_or(|queued| queued.as_str() < gap.as_str()));
    if assistance::scope_stamp(s, scope, finished) != stamp
        || unobserved || s.index.verifying_below(&db, scope)?
        || s.watcher_fault.lock().map_err(store::error)?.is_some()
    {
        return changed();
    }
    Ok(())
}

fn candidate_fence(s: &AppState, evidence: &Evidence, candidate: &Value) -> Result<String, String> {
    let receipt: mirror::SourceReceipt = serde_json::from_value(evidence.source_receipt.clone()).map_err(store::error)?;
    if receipt.manifest_digest != evidence.membership_digest || receipt.endpoint.root != evidence.scope {
        return Err("Frozen source evidence does not match the reviewed scope.".into());
    }
    let candidate_path = candidate["path"].as_str().ok_or("Missing candidate identity")?;
    let prefix = Path::new(&evidence.scope);
    let relative = Path::new(candidate_path).strip_prefix(prefix).map_err(|_|
        "The candidate is outside the exact interview scope")?.to_str().ok_or("Unsupported candidate path")?;
    let proof = mirror::revalidate_source_scope(&evidence_directory(s), &receipt,
        source_environment(s)?, relative, &s.adaptive.canceled)?;
    if proof.kind != candidate["kind"] || proof.files != candidate["files"] {
        return Err("The selected candidate membership changed. Review it again.".into());
    }
    Ok(proof.fingerprint)
}

pub(crate) fn context(s: &AppState) -> Result<Value, String> {
    let _observation = s.background.observe()?;
    let _preparation = s.adaptive.preparation.try_lock().map_err(|_|
        "Another request is preparing the interview evidence. Read the packet again after it finishes.")?;
    let doc = crate::document(s)?;
    let instance = instance(s)?;
    if !active(&doc) { return Err("Choose External model in AI Assistance first.".into()); }
    if proposal(&doc).is_some() { return Err("The current question is waiting for the user's answer.".into()); }
    let (view, mut slate) = assistance::external_slate(s, &doc, SLATE_LIMIT)?;
    let scan_stamp = ready_scan(&view).ok_or("No finished branch is ready from the inventory yet.")?;
    if view["skippedGenerated"].as_u64().unwrap_or(0) != 0 {
        return Err("This scope has skipped generated folders. Use local questions, choose a narrower scope, or explicitly include generated folders.".into());
    }
    let scope = view["earlyBranch"].as_str().or_else(|| view["scope"].as_str()).ok_or("No interview scope is ready")?;
    scope_check(s, scope, scan_stamp)?;
    if slate.is_empty() || slate[0]["manualConfirmation"] == true {
        return Err("There is no ordinary model question ready. Review manual or unresolved work locally.".into());
    }
    let existing = s.adaptive.exchange.lock().map_err(store::error)?.as_ref().filter(|exchange|
        exchange.instance == instance && exchange.evidence.scope == scope && exchange.evidence.scan_stamp == scan_stamp
    ).map(|exchange| exchange.evidence.clone());
    let evidence = match existing {
        Some(value) => value,
        None => {
            let env = source_environment(s)?;
            let directory = mirror::create_source_evidence_directory(
                &s.runtime, "interview-evidence", scope, env,
            ).map_err(|_| "An external question needs a guarded evidence directory outside its source scope.")?;
            let receipt = mirror::freeze_source(scope, env, &directory, &s.adaptive.canceled, |_| {})
                .map_err(|_| "Current source membership could not be frozen. Review the folder locally or choose a narrower scope.")?;
            Evidence { scope:receipt.endpoint.root.clone(),scan_stamp:scan_stamp.into(),
                membership_digest:receipt.manifest_digest.clone(),
                source_receipt:serde_json::to_value(receipt).map_err(store::error)? }
        }
    };
    // Recheck once for the bounded slate if the frozen proof has a gap.
    // Healthy full scopes are checked again for the chosen candidate at submit.
    if evidence.source_receipt["counts"]["gaps"].as_u64().unwrap_or(1) != 0 {
        slate.retain(|candidate| candidate_fence(s, &evidence, candidate).is_ok());
    }
    scope_check(s, scope, scan_stamp)?;
    if review_fence(&crate::document(s)?)? != review_fence(&doc)? {
        return Err("Saved review changed during question preparation. Request a fresh packet.".into());
    }
    let (packet, revision) = prompt(&s.adaptive, &doc, &instance, evidence, slate)?;
    Ok(json!({"packet":packet,"submission":{"expectedInstanceId":instance,"expectedRevision":revision},
        "authority":"proposal-only"}))
}

pub(crate) fn submit(s: &AppState, doc: &mut Value, expected_revision: u64, op: &Value, provenance: &Value) -> Result<(), String> {
    let instance = instance(s)?;
    apply_proposal(&s.adaptive, doc, &instance, expected_revision, &op["proposal"], |evidence, candidate| {
        scope_check(s, &evidence.scope, &evidence.scan_stamp)?;
        candidate_fence(s, evidence, candidate).map_err(|_| "The candidate changed or has unverified members. Review it locally.".into())
    }, provenance)
}

fn proposal_evidence(value: &Value) -> Result<Evidence, String> {
    let field = |name: &str| value[name].as_str().map(str::to_owned).ok_or("Incomplete saved proposal evidence".to_owned());
    Ok(Evidence { scope:field("scope")?,scan_stamp:field("scanStamp")?,
        membership_digest:field("membershipDigest")?,source_receipt:value["sourceReceipt"].clone() })
}

pub(crate) fn decorate(s: &AppState, doc: &Value, view: &mut Value) -> Result<(), String> {
    let mut adaptive = state(doc);
    if !active(doc) {
        adaptive["phase"] = json!("local");
    } else if let Some(saved) = proposal(doc) {
        let current_instance = instance(s).ok();
        let early = saved["scanStamp"].as_str().filter(|stamp| assistance::is_early_stamp(stamp));
        let evidence_current = if let Some(stamp) = early {
            if let (Some(branch), Some(scope)) = (saved["scope"].as_str(), view["scope"].as_str()) {
                filesystem::under(branch, scope) && assistance::early_branch_current(s, branch, stamp)?
            } else { false }
        } else {
            saved["scanStamp"].as_str() == ready_scan(view) && saved["scope"] == view["scope"]
        };
        let is_current = saved["instanceId"].as_str() == current_instance.as_deref()
            && evidence_current;
        if is_current {
            adaptive["phase"] = json!("question");
            view["question"] = saved["question"].clone();
            view["phase"] = json!("question");
            if early.is_some() {
                view["earlyBranch"] = saved["scope"].clone();
                view["earlyStamp"] = saved["scanStamp"].clone();
            }
        } else {
            adaptive["phase"] = json!("revalidate");
            adaptive["retainedQuestion"] = saved["question"].clone();
            view["question"] = Value::Null;
        }
    } else {
        adaptive["phase"] = json!(if remaining(doc)==0 { "limit" }
            else if ready_scan(view).is_none() { "waiting-inventory" }
            else if view["skippedGenerated"].as_u64().unwrap_or(0) != 0 { "unavailable" }
            else if view["question"].is_null() || view["question"]["manualConfirmation"]==true { "unavailable" }
            else { "waiting-model" });
        view["question"] = Value::Null;
    }
    view["adaptive"] = adaptive;
    Ok(())
}

fn resume(s: &AppState, doc: &mut Value) -> Result<(), String> {
    let prior = proposal(doc).ok_or("There is no saved external question to revalidate.")?.clone();
    let mut evidence = proposal_evidence(&prior)?;
    if assistance::is_early_stamp(&evidence.scan_stamp) {
        let scope = doc["assistance"]["scope"].as_str().ok_or("Choose an interview scope first.")?;
        if !filesystem::under(&evidence.scope, scope) {
            return Err("The saved question belongs to a different review scope.".into());
        }
    } else {
        let (view, _) = assistance::local_slate(s, doc, 1)?;
        if view["scope"] != evidence.scope { return Err("The saved question belongs to a different review scope.".into()); }
        evidence.scan_stamp = ready_scan(&view).ok_or("Run a fresh inventory before revalidating this question.")?.into();
    }
    scope_check(s, &evidence.scope, &evidence.scan_stamp)?;
    let current = candidate_fence(s, &evidence, &prior["question"])?;
    if prior["candidateFence"] != current {
        return Err("The saved question's exact members changed. Keep it in history and choose local questions or start a new external session.".into());
    }
    doc["adaptiveInterview"]["proposal"]["instanceId"] = json!(instance(s)?);
    doc["adaptiveInterview"]["proposal"]["scanStamp"] = json!(evidence.scan_stamp);
    Ok(())
}

pub(crate) fn validate_saved_question(s: &AppState, doc: &Value, op: &Value) -> Result<(), String> {
    let saved = proposal(doc).ok_or("The external question is no longer pending")?;
    if saved["instanceId"] != instance(s)? || saved["question"]["id"] != op["questionId"] {
        return Err("The saved external question needs revalidation.".into());
    }
    let evidence = proposal_evidence(saved)?;
    scope_check(s, &evidence.scope, &evidence.scan_stamp)?;
    let observed = candidate_fence(s, &evidence, &saved["question"])?;
    // The exact question membership changed: the window shows the refreshed question.
    if saved["candidateFence"] != observed { return Err(crate::assistance::QUESTION_CHANGED.into()); }
    if op["type"] == "assistAnswer" && op["status"] != saved["question"]["status"] {
        if op["overrideConfirmed"] != true {
            return Err("Confirm the explicit override of this model question.".into());
        }
    }
    Ok(())
}

#[tauri::command]
pub(crate) async fn get_adaptive_question_packet(state: tauri::State<'_, Shared>) -> Result<Value, String> {
    let s=state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || context(&s)).await.map_err(store::error)?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MutationOrigin, Store};
    use std::{fs, thread, time::{Duration, Instant}};

    fn revision(s: &AppState) -> u64 {
        crate::document(s).unwrap()["revision"].as_u64().unwrap()
    }

    fn wait_for_inventory(s: &AppState) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while s.index.running.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "fixture inventory did not finish");
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(s.index.scan_status().unwrap()["status"], "complete");
    }

    #[test]
    fn stale_completed_inventory_refreshes_one_nested_branch_and_keeps_the_queue() {
        let s = crate::tests::fixture();
        fs::create_dir_all(&s.runtime).unwrap();
        let root = &s.volumes[0].root;
        let work = Path::new(root).join("Work");
        let child = work.join("Child");
        let marked = work.join("A-marked");
        fs::write(child.join("first.txt"), b"synthetic file").unwrap();
        for number in 0..129 {
            let leaf = marked.join(format!("Leaf{number:03}"));
            fs::create_dir_all(&leaf).unwrap();
            fs::write(leaf.join("already-reviewed.txt"), b"synthetic reviewed file").unwrap();
        }
        fs::create_dir(work.join("node_modules")).unwrap();
        fs::write(work.join("node_modules").join("generated.txt"), b"generated").unwrap();
        crate::run_mutation(&s, revision(&s), "mark-earlier-subtree".into(),
            json!({"type":"classify","path":marked,"status":"last-moment"})).unwrap();
        crate::run_mutation(&s, revision(&s), "completed-adaptive-scope".into(),
            json!({"type":"assist","action":"scope","path":root})).unwrap();
        crate::run_mutation(&s, revision(&s), "completed-adaptive-enable".into(),
            json!({"type":"adaptiveControl","action":"external","questionLimit":2})).unwrap();
        crate::scan_service(&s, "current".into(), root.clone(), false).unwrap();
        wait_for_inventory(&s);
        let before = s.index.scan_status().unwrap();
        assert_eq!(before["skippedGenerated"], 1);
        let journal = crate::document(&s).unwrap();
        let work_before = s.index.directory_info(work.to_str().unwrap()).unwrap();

        // Simulate the watcher gap a desktop restart records and a new file
        // that was absent from the saved inventory.
        s.audit.record_watch_gap(root, "Synthetic monitoring gap").unwrap();
        fs::write(child.join("new.txt"), b"new synthetic file").unwrap();
        let view = assistance::snapshot(&s, &journal).unwrap();
        assert_eq!(view["adaptive"]["phase"], "waiting-model");
        assert_eq!(view["earlyBranch"], json!(child));
        assert_eq!(view["files"], 2);
        assert_eq!(s.index.scan_status().unwrap(), before);
        assert_eq!(s.index.directory_info(work.to_str().unwrap()).unwrap(), work_before);
        assert_eq!(crate::document(&s).unwrap(), journal);

        let request = context(&s).unwrap();
        let packet = &request["packet"];
        assert_eq!(packet["candidates"][0]["knownLeaves"], 2);
        assert_eq!(packet["candidates"][0]["allowedRecommendations"], json!(["keep","defer","review-children"]));
        assert_eq!(packet["responseFields"]["requestId"], packet["requestId"]);
        let reply = json!({"type":"adaptiveProposal","proposal":{"version":1,"requestId":packet["requestId"],
            "candidateId":packet["candidates"][0]["id"],"question":"Keep these files together?",
            "reason":"Preserve the reviewed members.","recommendation":"keep"}});
        // A source edit after the packet must still block the proposal.
        fs::write(child.join("later.txt"), b"changed membership").unwrap();
        let rejected = crate::run_mutation_as(&s, revision(&s), "stale-branch-proposal".into(), reply,
            MutationOrigin::Agent {basis:"assistant_suggestion".into(),reason:"Synthetic stale branch".into()}).unwrap_err();
        assert!(rejected.contains("candidate changed"), "{rejected}");
        assert_eq!(crate::document(&s).unwrap(), journal);
    }

    #[test]
    fn model_packet_and_proposal_use_a_finished_branch_during_inventory() {
        let s = crate::tests::fixture();
        fs::create_dir_all(&s.runtime).unwrap();
        let root = &s.volumes[0].root;
        let ready = Path::new(root).join("Ready");
        fs::create_dir_all(&ready).unwrap();
        fs::write(ready.join("invented-private-name.txt"), b"synthetic file").unwrap();
        crate::run_mutation(&s, revision(&s), "early-adaptive-scope".into(),
            json!({"type":"assist","action":"scope","path":root})).unwrap();
        crate::run_mutation(&s, revision(&s), "early-adaptive-enable".into(),
            json!({"type":"adaptiveControl","action":"external","questionLimit":2})).unwrap();
        crate::scan_service(&s, "current".into(), root.clone(), false).unwrap();
        wait_for_inventory(&s);
        let db = s.index.connect().unwrap();
        db.execute("UPDATE queue SET state='working' WHERE path=?1", [format!("{root}\\Work")]).unwrap();
        db.execute("UPDATE meta SET value=json_set(value,'$.status','running','$.finishedAt',null) WHERE key='scan'", []).unwrap();
        let request = context(&s).unwrap();
        let packet = &request["packet"];
        let encoded = serde_json::to_string(packet).unwrap();
        assert!(!encoded.contains("invented-private-name") && !encoded.contains(root));
        let reply = json!({"type":"adaptiveProposal","proposal":{"version":1,"requestId":packet["requestId"],
            "candidateId":packet["candidates"][0]["id"],"question":"Keep these files together?",
            "reason":"A keep decision covers the reviewed members.","recommendation":"keep"}});
        let saved = crate::run_mutation_as(&s, revision(&s), "early-adaptive-proposal".into(), reply,
            MutationOrigin::Agent {basis:"assistant_suggestion".into(),reason:"Synthetic branch fixture".into()}).unwrap();
        let view = assistance::snapshot(&s, &saved).unwrap();
        assert_eq!(view["scan"]["status"], "running");
        assert_eq!(view["earlyBranch"], json!(ready));
        assert_eq!(view["question"]["source"], "codex");
        assert!(saved["decisions"].as_object().unwrap().is_empty());
        let answer = json!({"type":"assistAnswer","path":view["question"]["path"],
            "questionId":view["question"]["id"],"status":"last-moment"});
        let applied = crate::run_mutation(&s, revision(&s), "early-adaptive-answer".into(), answer).unwrap();
        assert_eq!(applied["decisions"].as_object().unwrap().len(), 1);
    }

    #[test]
    fn external_interview_proposes_only_reopens_and_applies_one_reviewed_answer() {
        let mut s = crate::tests::fixture();
        fs::create_dir_all(&s.runtime).unwrap();
        let folder = Path::new(&s.volumes[0].root).join("Work");
        fs::write(folder.join("invented-private-name.txt"), b"synthetic content").unwrap();
        crate::run_mutation(&s, revision(&s), "scope-fixture".into(),
            json!({"type":"assist","action":"scope","path":folder})).unwrap();
        crate::run_mutation(&s, revision(&s), "enable-model-fixture".into(),
            json!({"type":"adaptiveControl","action":"external","questionLimit":3})).unwrap();
        assert!(context(&s).unwrap_err().contains("inventory"));
        crate::scan_service(&s, "current".into(), folder.to_string_lossy().into_owned(), false).unwrap();
        wait_for_inventory(&s);
        let request = context(&s).unwrap();
        assert_eq!(context(&s).unwrap(), request);
        let packet = &request["packet"];
        let encoded = serde_json::to_string(packet).unwrap();
        assert!(!encoded.contains("invented-private-name") && !encoded.contains("synthetic content"));
        assert!(!encoded.contains(&s.volumes[0].root));
        let reply = json!({"type":"adaptiveProposal","proposal":{"version":1,"requestId":packet["requestId"],
            "candidateId":packet["candidates"][0]["id"],"question":"Should the reviewed group be kept together?",
            "reason":"One answer can keep all observed members.","recommendation":"keep"}});
        let packet_revision = request["submission"]["expectedRevision"].as_u64().unwrap();
        crate::run_mutation(&s, revision(&s), "navigation-while-model-runs".into(),
            json!({"type":"view","patch":{"search":"Another folder"}})).unwrap();
        let before = crate::document(&s).unwrap();
        assert!(revision(&s) > packet_revision);
        assert_eq!(context(&s).unwrap(), request);
        assert!(crate::run_mutation(&s, packet_revision, "invalid-local-proposal".into(), reply.clone()).is_err());
        assert!(crate::run_mutation(&s, packet_revision, "invalid-stale-view".into(),
            json!({"type":"view","patch":{"search":"Stale view"}})).is_err());
        let agent = || MutationOrigin::Agent {basis:"assistant_suggestion".into(),reason:"Synthetic proposal-only fixture".into()};
        let mut injected = reply.clone();
        injected["proposal"]["status"] = json!("erase");
        assert!(crate::run_mutation_as(&s, packet_revision, "injected-model".into(), injected, agent()).is_err());
        let mut unsupported = reply.clone();
        unsupported["proposal"]["recommendation"] = json!("ask-rebuildability");
        assert!(crate::run_mutation_as(&s, packet_revision, "unsupported-model".into(), unsupported, agent())
            .unwrap_err().contains("unsupported action"));
        assert!(crate::run_mutation_as(&s, revision(&s), "incorrect-packet-revision".into(), reply.clone(), agent())
            .unwrap_err().contains("model request changed"));
        let saved = crate::run_mutation_as(&s, packet_revision, "exact-model".into(), reply.clone(), agent()).unwrap();
        assert_eq!(saved["view"], before["view"]);
        assert_eq!(saved["decisions"],before["decisions"]);
        assert_eq!(crate::run_mutation_as(&s,0,"exact-model".into(),reply,agent()).unwrap(),saved);
        assert!(context(&s).is_err());
        let view = assistance::snapshot(&s,&saved).unwrap();
        assert_eq!(view["adaptive"]["phase"],"question");
        assert_eq!(view["question"]["adaptive"],true);

        let owner = s.store.get_mut().unwrap();
        drop(owner.take());
        *owner = Some(Store::open(s.data_path.clone(), &s.volumes[0].root).unwrap());
        s.adaptive = Runtime::default();
        *s.gateway.get_mut().unwrap() = json!({"state":"running","instanceId":"replacement-model-fixture"});
        let retained = assistance::snapshot(&s,&crate::document(&s).unwrap()).unwrap();
        assert_eq!(retained["adaptive"]["phase"],"revalidate");
        assert!(retained["question"].is_null());
        crate::run_mutation(&s,revision(&s),"revalidate-model-fixture".into(),
            json!({"type":"adaptiveControl","action":"resume"})).unwrap();
        let current = assistance::snapshot(&s,&crate::document(&s).unwrap()).unwrap();
        let question = &current["question"];
        let mut answer = json!({"type":"assistAnswer","path":question["path"],"questionId":question["id"],"status":"erase"});
        assert!(crate::run_mutation(&s,revision(&s),"unsafe-model-answer".into(),answer.clone()).is_err());
        answer["overrideConfirmed"] = json!(true);
        // With the explicit override, a model question (a whole folder included) accepts
        // To Redownload or To be ERASED like any other decision.
        answer["status"] = json!("redownload");
        let saved = crate::run_mutation(&s,revision(&s),"model-answer".into(),answer).unwrap();
        let key = crate::filesystem::locate(question["path"].as_str().unwrap(), &s.volumes).unwrap().2;
        assert_eq!(saved["decisions"][&key]["status"], "redownload");
        assert!(saved["adaptiveInterview"]["proposal"].is_null());
        assert_eq!(saved["adaptiveInterview"]["answers"].as_array().unwrap().len(),1);
        assert_eq!(saved["decisions"].as_object().unwrap().len(),1);
    }
}
