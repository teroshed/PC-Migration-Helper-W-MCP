//! One local DeepSeek Harness turn, using the same proposal fence as MCP.
use crate::{adaptive_review, store, AppState, MutationOrigin, Shared};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant},
};

const ADAPTER: &str = include_str!("../../scripts/ez-tdsh.mjs");
const MAX_CONFIG: u64 = 12_288;
const MAX_REPLY: u64 = 8_192;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Config {
    node: PathBuf,
    sdk: PathBuf,
    cli: PathBuf,
    credentials_file: PathBuf,
    model: String,
}

fn regular_file(path: &Path) -> bool {
    path.is_absolute() && fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
}

fn config(runtime: &Path) -> Result<Config, String> {
    let path = runtime.join("ez-tdsh.json");
    let config_error = "Configure the local tdsh SDK and model for EZ mode, or use Manual MCP.";
    if !regular_file(&path) || fs::metadata(&path).map_err(|_| config_error)?.len() > MAX_CONFIG {
        return Err(config_error.into());
    }
    let file = fs::File::open(path).map_err(|_| config_error)?;
    let config: Config = serde_json::from_reader(file.take(MAX_CONFIG + 1)).map_err(|_| config_error)?;
    if [&config.node, &config.sdk, &config.cli, &config.credentials_file].iter().any(|path| !regular_file(path))
        || config.model.is_empty() || config.model.len() > 100
        || !config.model.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_./:@".contains(&byte))
    {
        return Err(config_error.into());
    }
    Ok(config)
}

fn canceled(s: &AppState, generation: u64) -> bool {
    s.adaptive.tdsh_cancel.load(Ordering::SeqCst) != generation || s.adaptive.interrupted()
}

fn ask(s: &AppState, config: &Config, packet: &Value, generation: u64) -> Result<Value, String> {
    let input = serde_json::to_vec(&json!({"config":config,"runtime":s.runtime,"packet":packet})).map_err(store::error)?;
    if input.len() > 40_960 {
        return Err("The tdsh request exceeds its size limit.".into());
    }
    let mut command = Command::new(&config.node);
    command.args(["--input-type=module", "-e", ADAPTER]).current_dir(&s.runtime)
        .env_clear()
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    for key in ["PATH", "PATHEXT", "SYSTEMROOT", "WINDIR", "SYSTEMDRIVE", "COMSPEC",
        "USERPROFILE", "LOCALAPPDATA", "APPDATA", "PROGRAMFILES", "PROGRAMDATA"] {
        if let Some(value) = std::env::var_os(key) { command.env(key, value); }
    }
    command.env("TEMP", &s.runtime).env("TMP", &s.runtime);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    let mut child = command.spawn().map_err(|_| "Could not start the local tdsh connection.")?;
    let mut stdin = child.stdin.take().expect("piped tdsh input");
    let stdout = child.stdout.take().expect("piped tdsh output");
    let result = thread::scope(|scope| -> Result<Value, String> {
        let writer = scope.spawn(move || stdin.write_all(&input));
        let reader = scope.spawn(move || {
            let mut bytes = Vec::new();
            stdout.take(MAX_REPLY + 1).read_to_end(&mut bytes)?;
            Ok::<_, std::io::Error>(bytes)
        });
        let deadline = Instant::now() + Duration::from_secs(45);
        let status = loop {
            let canceled = canceled(s, generation);
            if canceled || Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(if canceled { "tdsh request canceled." } else { "tdsh timed out. Manual MCP is available." }.into());
            }
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => thread::sleep(Duration::from_millis(35)),
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("Could not verify the local tdsh process.".into());
                }
            }
        };
        let bytes = reader.join().map_err(|_| "Could not read the tdsh reply.")?
            .map_err(|_| "Could not read the tdsh reply.")?;
        if !status.success() || bytes.len() as u64 > MAX_REPLY || !writer.join().is_ok_and(|result| result.is_ok()) {
            return Err("tdsh returned no verified question. Try again or use Manual MCP.".into());
        }
        serde_json::from_slice(&bytes).map_err(|_| "tdsh did not return a valid proposal.".into())
    });
    result
}

fn generate(s: &AppState, expected_model: &str, generation: u64) -> Result<Value, String> {
    let _observation = s.background.observe()?;
    let _job = s.adaptive.tdsh.try_lock().map_err(|_| "A tdsh question is already in progress.")?;
    let config = config(&s.runtime)?;
    if config.model != expected_model {
        return Err("The configured tdsh model changed. Reopen EZ mode to review it.".into());
    }
    let prepared = adaptive_review::context(s)?;
    let revision = prepared["submission"]["expectedRevision"].as_u64().ok_or("Invalid question packet")?;
    let packet = &prepared["packet"];
    let id = packet["requestId"].as_str().ok_or("Missing question request identity")?;
    if canceled(s, generation) {
        return Err("tdsh request canceled.".into());
    }
    let proposal = ask(s, &config, packet, generation)?;
    if canceled(s, generation) {
        return Err("tdsh request canceled.".into());
    }
    let saved = crate::run_mutation_as(s, revision, format!("tdsh-{id}"),
        json!({"type":"adaptiveProposal","proposal":proposal}),
        MutationOrigin::NativeTdsh { model: config.model })?;
    Ok(json!({"revision":saved["revision"],"proposalId":saved["adaptiveInterview"]["proposal"]["question"]["id"]}))
}

#[tauri::command]
pub(crate) fn ez_tdsh_status(state: tauri::State<'_, Shared>) -> Value {
    match config(&state.runtime) {
        Ok(config) => json!({"available":true,"model":config.model}),
        Err(_) => json!({"available":false,"model":null}),
    }
}

#[tauri::command]
pub(crate) async fn ez_tdsh_question(state: tauri::State<'_, Shared>, expected_model: String) -> Result<Value, String> {
    let s = state.inner().clone();
    let generation = s.adaptive.tdsh_cancel.load(Ordering::SeqCst);
    tauri::async_runtime::spawn_blocking(move || generate(&s, &expected_model, generation)).await.map_err(store::error)?
}

#[tauri::command]
pub(crate) fn ez_tdsh_cancel(state: tauri::State<'_, Shared>) {
    state.adaptive.tdsh_cancel.fetch_add(1, Ordering::SeqCst);
}
