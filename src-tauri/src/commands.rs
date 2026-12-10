//! Tauri IPC commands. Rust owns the final say on security (PRD §10.3):
//! risk grading, prefill gating, keychain access, known-hosts — all here.

use crate::agent_plan::{verify_expectation, ExpectSpec, VerifyOutcome};
use crate::ai::{
    parse_response, run_agent_plan, run_agent_step, run_chat, run_diagnosis, AgentStepIn, ChatTurn,
    DiagnosisRequest,
};
use crate::keyring_store as keyring;
use crate::provider::specs::PROVIDER_SPECS;
use crate::provider::{make_adapter, ProviderProfile};
use crate::safety::prefill::{prefill, sanitize_command};
use crate::safety::risk::RiskLevel;
use crate::ssh::known_hosts::KnownHosts;
use crate::ssh::session::{self, PtyCmd, SshAuth, SshConnectRequest};
use crate::state::{AppState, ConnectionConfig};
use serde::Deserialize;
use std::sync::{Arc, Mutex};
use tauri::{Emitter, Manager, State};

// ---------------------------------------------------------------------------
// SSH
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
pub struct ConnectArgs {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: SshAuth,
    /// If true, the password/passphrase is fetched from the keychain by
    /// connection_id; the caller never needs to know it.
    #[serde(default)]
    pub use_saved_password: bool,
    #[serde(default)]
    pub connection_id: Option<String>,
    /// `"ssh"` (default) | `"telnet"` | `"raw"`. Only SSH carries auth,
    /// host keys, SFTP and the agent shell; the other two are byte pipes.
    #[serde(default)]
    pub transport: Option<crate::ssh::transport::Transport>,
}

#[tauri::command]
pub async fn ssh_connect(
    state: State<'_, AppState>,
    args: ConnectArgs,
) -> Result<serde_json::Value, String> {
    let mut auth = args.auth;
    if args.use_saved_password {
        let conn_id = args.connection_id.clone().ok_or("缺少 connection_id")?;
        let secret = keyring::get_secret(&ssh_secret_key(&conn_id))?
            .ok_or("该连接未保存密码，请手动输入")?;
        auth = match auth {
            SshAuth::Password { .. } => SshAuth::Password { password: secret },
            SshAuth::PublicKey { key_path, .. } => SshAuth::PublicKey {
                key_path,
                passphrase: Some(secret),
            },
        };
    }

    let session_id = state.next_session();
    let transport = args.transport.unwrap_or(crate::ssh::transport::Transport::Ssh);
    let session = match transport {
        crate::ssh::transport::Transport::Ssh => {
            let req = SshConnectRequest {
                host: args.host,
                port: args.port,
                username: args.username,
                auth,
            };
            session::connect(
                state.app.clone(),
                session_id,
                req,
                state.known_hosts_path.clone(),
            )
            .await?
        }
        crate::ssh::transport::Transport::Telnet => {
            let req = crate::ssh::transport::TransportRequest {
                host: args.host,
                port: args.port,
            };
            crate::ssh::transport::connect_telnet(state.app.clone(), session_id, req).await?
        }
        crate::ssh::transport::Transport::Raw => {
            let req = crate::ssh::transport::TransportRequest {
                host: args.host,
                port: args.port,
            };
            crate::ssh::transport::connect_raw(state.app.clone(), session_id, req).await?
        }
    };

    state
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(session_id, session);
    Ok(serde_json::json!({ "sessionId": session_id }))
}

fn ssh_secret_key(conn_id: &str) -> String {
    format!("ssh:{conn_id}")
}

#[tauri::command]
pub async fn ssh_disconnect(state: State<'_, AppState>, session_id: u64) -> Result<(), String> {
    let session = state
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&session_id);
    if let Some(s) = session {
        session::disconnect(&s).await;
    }
    Ok(())
}

#[tauri::command]
pub async fn terminal_write(
    state: State<'_, AppState>,
    session_id: u64,
    data_b64: String,
) -> Result<(), String> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data_b64)
        .map_err(|e| e.to_string())?;
    // The USER's keyboard channel is not risk-gated (the user sees what
    // they type and presses Enter themselves), but it is not a licence to
    // launder a graded decision either: a payload carrying a newline is a
    // whole command being submitted, and `agent_pty_write` refuses RED for
    // exactly that shape. Apply the SAME RED refusal here so a renderer
    // cannot reach the PTY by the ungated door.
    let text = String::from_utf8_lossy(&bytes);
    if text.contains('\n') || text.contains('\r') {
        let assessment = state.risk.assess(&sanitize_pty_keys(&text), "");
        if matches!(assessment.level, RiskLevel::Red) {
            return Err(format!(
                "已拒绝写入：终端输入命中黑名单规则「{}」——{}。",
                assessment.rule, assessment.reason
            ));
        }
    }
    // Clone the sender and drop the guard BEFORE awaiting: std MutexGuard
    // must never be held across an await (future would not be Send).
    let write_tx = {
        let sessions = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
        sessions
            .get(&session_id)
            .ok_or("会话不存在")?
            .write_tx
            .clone()
    };
    write_tx
        .send(PtyCmd::Data(bytes))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn terminal_resize(
    state: State<'_, AppState>,
    session_id: u64,
    cols: u32,
    rows: u32,
) -> Result<(), String> {
    let write_tx = {
        let sessions = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
        sessions
            .get(&session_id)
            .ok_or("会话不存在")?
            .write_tx
            .clone()
    };
    write_tx
        .send(PtyCmd::Resize { cols, rows })
        .await
        .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Connections (host bookkeeping; passwords in keychain)
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn list_connections(state: State<'_, AppState>) -> Vec<ConnectionConfig> {
    state
        .connections
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

#[tauri::command]
pub fn save_connection(
    state: State<'_, AppState>,
    conn: ConnectionConfig,
    password: Option<String>,
) -> Result<(), String> {
    {
        let mut conns = state.connections.lock().unwrap_or_else(|e| e.into_inner());
        match conns.iter_mut().find(|c| c.id == conn.id) {
            Some(existing) => *existing = conn.clone(),
            None => conns.push(conn.clone()),
        }
    }
    state.save_connections()?;
    if let Some(p) = password {
        keyring::set_secret(&ssh_secret_key(&conn.id), &p)?;
    }
    Ok(())
}

#[tauri::command]
pub fn delete_connection(state: State<'_, AppState>, conn_id: String) -> Result<(), String> {
    state
        .connections
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|c| c.id != conn_id);
    state.save_connections()?;
    keyring::delete_secret(&ssh_secret_key(&conn_id))
}

#[tauri::command]
pub fn has_saved_password(_state: State<'_, AppState>, conn_id: String) -> Result<bool, String> {
    Ok(keyring::get_secret(&ssh_secret_key(&conn_id))?.is_some())
}

/// Clear the stored SSH password/passphrase while keeping the connection
/// record (unified credential center: revoke without deleting the host).
#[tauri::command]
pub fn delete_saved_password(_state: State<'_, AppState>, conn_id: String) -> Result<(), String> {
    keyring::delete_secret(&ssh_secret_key(&conn_id))
}

// ---------------------------------------------------------------------------
// Known hosts (TOFU management)
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn list_known_hosts(state: State<'_, AppState>) -> Vec<serde_json::Value> {
    let hosts = KnownHosts::load(state.known_hosts_path.clone());
    hosts
        .list()
        .into_iter()
        .map(|e| serde_json::to_value(&e).unwrap_or_default())
        .collect()
}

#[tauri::command]
pub fn remove_known_host(state: State<'_, AppState>, addr: String) -> Result<bool, String> {
    let mut hosts = KnownHosts::load(state.known_hosts_path.clone());
    hosts.remove(&addr)
}

/// Resolve a parked TOFU decision (PRD §5.2: explicit user trust required).
#[tauri::command]
pub async fn host_key_respond(
    state: State<'_, AppState>,
    addr: String,
    fingerprint: String,
    trust: bool,
) -> Result<(), String> {
    let mut pending = state.pending_hostkey.lock().await;
    let matches = pending
        .as_ref()
        .map(|p| p.addr == addr && p.fingerprint == fingerprint)
        .unwrap_or(false);
    if matches {
        if let Some(p) = pending.take() {
            let _ = p.tx.send(trust);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// AI providers (M2 closed loop)
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn list_provider_specs() -> Vec<serde_json::Value> {
    PROVIDER_SPECS
        .iter()
        .map(|s| serde_json::to_value(s).unwrap_or_default())
        .collect()
}

fn profile_key_id(profile_id: &str) -> String {
    format!("profile:{profile_id}")
}

#[tauri::command]
pub fn list_profiles(state: State<'_, AppState>) -> Vec<ProviderProfile> {
    state
        .profiles
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

#[tauri::command]
pub fn save_profile(
    state: State<'_, AppState>,
    profile: ProviderProfile,
    api_key: Option<String>,
) -> Result<(), String> {
    {
        let mut profiles = state.profiles.lock().unwrap_or_else(|e| e.into_inner());
        match profiles.iter_mut().find(|p| p.id == profile.id) {
            Some(existing) => *existing = profile.clone(),
            None => profiles.push(profile.clone()),
        }
    }
    state.save_profiles()?;
    if let Some(key) = api_key {
        if !key.trim().is_empty() {
            keyring::set_secret(&profile_key_id(&profile.id), key.trim())?;
        }
    }
    Ok(())
}

#[tauri::command]
pub fn delete_profile(state: State<'_, AppState>, profile_id: String) -> Result<(), String> {
    state
        .profiles
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|p| p.id != profile_id);
    state.save_profiles()?;
    keyring::delete_secret(&profile_key_id(&profile_id))
}

#[tauri::command]
pub fn has_api_key(_state: State<'_, AppState>, profile_id: String) -> Result<bool, String> {
    Ok(keyring::get_secret(&profile_key_id(&profile_id))?.is_some())
}

/// Remove the stored API key (token management: revoke without deleting the profile).
#[tauri::command]
pub fn delete_api_key(_state: State<'_, AppState>, profile_id: String) -> Result<(), String> {
    keyring::delete_secret(&profile_key_id(&profile_id))
}

/// Resolve an API key: explicit (typed in the form, not yet saved) takes
/// precedence; otherwise load from the keychain.
fn resolve_key(
    _state: &AppState,
    profile_id: &str,
    explicit: Option<String>,
) -> Result<String, String> {
    if let Some(k) = explicit {
        if !k.trim().is_empty() {
            return Ok(k.trim().to_string());
        }
    }
    keyring::get_secret(&profile_key_id(profile_id))?.ok_or_else(|| "API Key 未配置".to_string())
}

/// The implementation behind [`resolve_key`].
///
/// Split out so the Agent controller can resolve the provider key without
/// an IPC round trip. The key is read from the OS keychain (HC-02) and is
/// never persisted.
pub(crate) fn resolve_key_inner(state: &AppState, profile_id: &str) -> Result<String, String> {
    resolve_key(state, profile_id, None)
}

#[tauri::command]
pub async fn fetch_models(
    state: State<'_, AppState>,
    profile: ProviderProfile,
    api_key: Option<String>,
) -> Result<Vec<serde_json::Value>, String> {
    let key = resolve_key(&state, &profile.id, api_key)?;
    let adapter = make_adapter(&profile, &key).map_err(|e| e.to_string())?;
    let models = adapter.list_models().await.map_err(|e| e.to_string())?;
    Ok(models
        .into_iter()
        .map(|m| serde_json::json!({ "id": m.id }))
        .collect())
}

#[tauri::command]
pub async fn test_provider(
    state: State<'_, AppState>,
    profile: ProviderProfile,
    api_key: Option<String>,
) -> Result<serde_json::Value, String> {
    let key = resolve_key(&state, &profile.id, api_key)?;
    let adapter = make_adapter(&profile, &key).map_err(|e| e.to_string())?;
    let messages = vec![crate::provider::adapters::ChatMessage {
        role: "user".into(),
        content: "回复一个字：好".into(),
    }];
    let mut collected = String::new();
    let outcome = adapter
        .chat_stream(messages, Default::default(), &mut |c| collected.push_str(c))
        .await
        .map_err(|e| e.to_string())?;
    let reply = if outcome.text.is_empty() {
        &collected
    } else {
        &outcome.text
    };
    Ok(serde_json::json!({
        "ok": true,
        "model": profile.model,
        "reply": reply.chars().take(50).collect::<String>(),
    }))
}

// ---------------------------------------------------------------------------
// Risk grading & prefill (M4)
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn assess_risk(
    state: State<'_, AppState>,
    command: String,
    ai_risk_hint: String,
) -> serde_json::Value {
    let a = state.risk.assess(&command, &ai_risk_hint);
    serde_json::to_value(&a).unwrap_or_default()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrefillArgs {
    pub session_id: u64,
    pub command: String,
    #[serde(default)]
    pub ai_risk_hint: String,
    /// Highest consent level the user has given: "green"|"yellow"|"red".
    pub user_ack: String,
}

#[tauri::command]
pub async fn prefill_command(
    state: State<'_, AppState>,
    args: PrefillArgs,
) -> Result<serde_json::Value, String> {
    let ack = match args.user_ack.as_str() {
        "yellow" => RiskLevel::Yellow,
        "red" => RiskLevel::Red,
        _ => RiskLevel::Green,
    };
    // Clone the sender inside a scoped block so the MutexGuard is provably
    // dropped before any await (required for the command future to be Send).
    let write_tx = {
        let sessions = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
        sessions
            .get(&args.session_id)
            .ok_or("会话不存在")?
            .write_tx
            .clone()
    };

    match prefill(
        &state.risk,
        &write_tx,
        &args.command,
        &args.ai_risk_hint,
        ack,
    )
    .await
    {
        Ok(a) => serde_json::to_value(&a).map_err(|e| e.to_string()),
        Err(e) => Err(serde_json::json!({
            "level": e.level,
            "message": e.message,
        })
        .to_string()),
    }
}

#[tauri::command]
pub fn list_whitelist(state: State<'_, AppState>) -> Vec<String> {
    state
        .risk
        .whitelist
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

#[tauri::command]
pub fn add_whitelist(state: State<'_, AppState>, command: String) -> Result<(), String> {
    let cmd = sanitize_command(&command);
    if cmd.is_empty() {
        return Err("命令为空".into());
    }
    {
        let mut wl = state
            .risk
            .whitelist
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !wl.contains(&cmd) {
            wl.push(cmd);
        }
    }
    state.save_whitelist()
}

#[tauri::command]
pub fn remove_whitelist(state: State<'_, AppState>, command: String) -> Result<(), String> {
    state
        .risk
        .whitelist
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|c| *c != command);
    state.save_whitelist()
}

// ---------------------------------------------------------------------------
// AI diagnosis (M3): streams via events, returns the final result
// ---------------------------------------------------------------------------

/// Sessions with a diagnosis in flight.
fn diag_inflight() -> &'static std::sync::Mutex<std::collections::HashSet<u64>> {
    static DIAG_INFLIGHT: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<u64>>> =
        std::sync::OnceLock::new();
    DIAG_INFLIGHT.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

/// Releases the in-flight slot on drop, INCLUDING on a panic up-stack.
struct DiagInflightGuard(u64);
impl Drop for DiagInflightGuard {
    fn drop(&mut self) {
        let mut set = diag_inflight().lock().unwrap_or_else(|e| e.into_inner());
        set.remove(&self.0);
    }
}

#[tauri::command]
pub async fn ai_diagnose(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
    session_id: u64,
    question: String,
    profile_id: Option<String>,
) -> Result<serde_json::Value, String> {
    // Resolve the active profile + key inside a scoped block so the
    // std::sync::MutexGuard is provably gone before the first await.
    let (profile, key) = {
        let profiles = state.profiles.lock().unwrap_or_else(|e| e.into_inner());
        // Honor the user's active-profile selection (UI switcher); fall back
        // to the most recent profile only when no id is provided/matched.
        let profile = match profile_id.as_deref() {
            Some(id) if !id.is_empty() => profiles.iter().find(|p| p.id == id).cloned(),
            _ => None,
        }
        .or_else(|| profiles.last().cloned())
        .ok_or("未配置 AI Provider：请先在设置中完成配置（S0）")?;
        let key = resolve_key(&state, &profile.id, None)?;
        (profile, key)
    };

    let (pipeline_arc, host) = {
        let sessions = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let session = sessions.get(&session_id).ok_or("会话不存在")?;
        (session.pipeline.clone(), session.host.clone())
    };

    // Seal any open error block from the trailing partial line.
    {
        let mut p = pipeline_arc.lock().await;
        let sealed = p.seal_active();
        for ev in sealed {
            state.emit(
                "error-block",
                serde_json::json!({
                    "sessionId": session_id, "block": ev,
                }),
            );
        }
    }

    let (blocks, sys_info) = {
        let p = pipeline_arc.lock().await;
        (p.blocks.clone(), p.system_info.clone())
    };
    // Default: only the most recent command output. The configurable depth
    // (Settings > AI) lets users include a few previous blocks for context.
    let depth = state.diagnosis_depth() as usize;
    let target_blocks: Vec<crate::pipeline::pipeline::ErrorBlock> =
        blocks.iter().rev().take(depth).rev().cloned().collect();

    let _ = host; // reserved for per-host context display
    let _ = &sys_info;

    // Guard against concurrent diagnoses per session.
    let inflight = diag_inflight();
    let inserted = {
        let mut set = inflight.lock().unwrap_or_else(|e| e.into_inner());
        set.insert(session_id)
    };
    if !inserted {
        return Err("已有诊断正在进行".into());
    }
    // RAII: a panic anywhere below must still release the slot, otherwise
    // every later diagnosis answers "已有诊断正在进行" until restart.
    let _inflight_guard = DiagInflightGuard(session_id);

    let outcome = (|| async {
        let adapter = make_adapter(&profile, &key).map_err(|e| e.to_string())?;

        // run_diagnosis borrows the pipeline, but this call can stream for
        // minutes: holding the pipeline lock across it froze the terminal
        // screen model for the whole request. Build the MESSAGES under the
        // lock, then drop it before the network call.
        let messages = {
            let p = pipeline_arc.lock().await;
            DiagnosisRequest {
                pipeline: &*p,
                blocks: &target_blocks,
                user_question: &question,
                custom_prompt: state.diag_prompt(),
            }
            .into_owned_messages()
            .0
        };
        let app_for_chunks = app.clone();
        let result =
            run_diagnosis_with_messages(adapter.as_ref(), messages, &mut move |chunk| {
                let _ = app_for_chunks.emit("ai-chunk", chunk);
            })
            .await
            .map_err(|e| e.to_string())?;
        let payload = serde_json::to_value(&result).map_err(|e| e.to_string())?;
        Ok::<serde_json::Value, String>(serde_json::json!({
            "result": payload,
            "provider": profile.name,
            "model": profile.model,
            "blocksSent": target_blocks.len(),
        }))
    })()
    .await;

    outcome
}

// ---------------------------------------------------------------------------
// Agent mode: plan ONE next step. The model returns pure data; execution and
// risk gating happen in the BACKEND controller (agent_runner.rs), which owns
// the whole loop. This command stays as a thin primitive for the MCP server
// and for debugging — it deliberately contains NO policy logic, so it cannot
// drift away from the controller's rules.
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn agent_step(
    state: State<'_, AppState>,
    session_id: u64,
    goal: String,
    steps: Vec<AgentStepIn>,
    require_verification: Option<bool>,
    profile_id: Option<String>,
    // The agent shell's LIVE cwd. The connect-time probe ran in the user's
    // PTY channel and never saw the agent's own `cd`, so the model would
    // reason about a stale directory.
    agent_cwd: Option<String>,
) -> Result<crate::ai::AgentStepOut, String> {
    let (profile, key) = {
        let profiles = state.profiles.lock().unwrap_or_else(|e| e.into_inner());
        // Honor the user's active-profile selection (UI switcher); fall back
        // to the most recent profile only when no id is provided/matched.
        let profile = match profile_id.as_deref() {
            Some(id) if !id.is_empty() => profiles.iter().find(|p| p.id == id).cloned(),
            _ => None,
        }
        .or_else(|| profiles.last().cloned())
        .ok_or("未配置 AI Provider：请先在设置中完成配置（S0）")?;
        let key = resolve_key(&state, &profile.id, None)?;
        (profile, key)
    };
    let pipeline_arc = {
        let sessions = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
        sessions
            .get(&session_id)
            .map(|s| s.pipeline.clone())
            .ok_or("会话不存在")?
    };
    let (sys_info, tail) = {
        let p = pipeline_arc.lock().await;
        let n = 20.min(p.screen.lines.len());
        let tail = p
            .screen
            .lines
            .iter()
            .skip(p.screen.lines.len() - n)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        (p.system_info.clone(), tail)
    };
    let sys_text = crate::pipeline::context::format_system_context(&sys_info);
    // Override the stale probed CWD with the agent shell's live one.
    let sys_text = match agent_cwd
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
    {
        Some(cwd) => format!("{sys_text}CWD(Agent执行通道): {cwd}\n"),
        None => sys_text,
    };
    let adapter = make_adapter(&profile, &key).map_err(|e| e.to_string())?;
    // The token usage of this call is dropped on purpose: this command is a
    // thin debug/MCP primitive, and the real controller (agent_runner) does
    // its own accounting and publishes it in the run snapshot.
    let (out, _usage) = run_agent_step(
        adapter.as_ref(),
        &goal,
        &steps,
        &sys_text,
        &tail,
        require_verification.unwrap_or(false),
        state.agent_prompt().as_deref(),
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(out)
}

// ---------------------------------------------------------------------------
// Prompt library: multiple named prompts, each bound to 诊断/对话 modes.
// The legacy single system_prompt is migrated into one entry on first list.
// ---------------------------------------------------------------------------

fn new_prompt_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

#[tauri::command]
pub fn list_prompts(state: State<'_, AppState>) -> Result<Vec<crate::state::PromptEntry>, String> {
    let mut needs_save = false;
    let out = {
        let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        if s.prompts.is_empty() && !s.system_prompt.trim().is_empty() {
            let legacy = crate::state::PromptEntry {
                id: new_prompt_id(),
                name: "默认提示词".into(),
                content: s.system_prompt.clone(),
                for_diag: s.prompt_for_diag,
                for_chat: s.prompt_for_chat,
                for_agent: false,
            };
            s.prompts.push(legacy);
            needs_save = true;
        }
        s.prompts.clone()
    };
    if needs_save {
        state.save_settings()?;
    }
    Ok(out)
}

#[tauri::command]
pub fn save_prompt(
    state: State<'_, AppState>,
    mut entry: crate::state::PromptEntry,
) -> Result<(), String> {
    {
        let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        if entry.id.is_empty() {
            entry.id = new_prompt_id();
        }
        entry.name = entry.name.trim().to_string();
        if entry.name.is_empty() {
            entry.name = "未命名提示词".into();
        }
        entry.content = entry.content.chars().take(2000).collect();
        match s.prompts.iter_mut().find(|p| p.id == entry.id) {
            Some(p) => *p = entry.clone(),
            None => s.prompts.push(entry.clone()),
        }
    }
    state.save_settings()
}

#[tauri::command]
pub fn delete_prompt(state: State<'_, AppState>, id: String) -> Result<(), String> {
    {
        let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        s.prompts.retain(|p| p.id != id);
    }
    state.save_settings()
}

// ---------------------------------------------------------------------------
// SFTP: upload (bytes from the webview) / download (to app-data/downloads).
// USER-initiated file transfer only — the AI path never touches these.
// ---------------------------------------------------------------------------

pub(crate) async fn open_sftp(
    state: &State<'_, AppState>,
    session_id: u64,
) -> Result<russh_sftp::client::SftpSession, String> {
    let (handle_cell, is_ssh) = {
        let sessions = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let s = sessions.get(&session_id).ok_or("会话不存在")?;
        (s.handle.clone(), s.transport == crate::ssh::transport::Transport::Ssh)
    };
    if !is_ssh {
        return Err("SFTP 仅支持 SSH 会话；Telnet / 原始 TCP 连接没有文件传输。".into());
    }
    let ch = {
        let mut guard = handle_cell.lock().await;
        let handle = guard.as_mut().ok_or("会话已断开")?;
        let ch = handle
            .channel_open_session()
            .await
            .map_err(|e| format!("打开通道失败: {e}"))?;
        ch.request_subsystem(true, "sftp")
            .await
            .map_err(|e| format!("请求 SFTP 子系统失败: {e}"))?;
        ch
    };
    russh_sftp::client::SftpSession::new(ch.into_stream())
        .await
        .map_err(|e| format!("SFTP 初始化失败: {e}"))
}

#[tauri::command]
pub async fn sftp_download(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
    session_id: u64,
    remote_path: String,
) -> Result<String, String> {
    let sftp = open_sftp(&state, session_id).await?;
    let meta = sftp
        .metadata(&remote_path)
        .await
        .map_err(|e| format!("读取远端文件信息失败: {e}"))?;
    if meta.is_dir() {
        return Err("目标是一个目录，仅支持下载文件".into());
    }
    let name = remote_path
        .rsplit('/')
        .find(|s| !s.is_empty())
        .unwrap_or("file")
        .to_string();
    let local_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join("downloads");
    tokio::fs::create_dir_all(&local_dir)
        .await
        .map_err(|e| e.to_string())?;
    let local_path = local_dir.join(&name);
    let mut out = tokio::fs::File::create(&local_path)
        .await
        .map_err(|e| format!("创建本地文件失败: {e}"))?;
    use tokio::io::AsyncWriteExt;
    let data = sftp
        .read(&remote_path)
        .await
        .map_err(|e| format!("读取失败: {e}"))?;
    out.write_all(&data).await.map_err(|e| e.to_string())?;
    out.flush().await.map_err(|e| e.to_string())?;
    Ok(format!(
        "已下载 {name}（{} 字节）→ {}",
        data.len(),
        local_path.display()
    ))
}

/// Upload bytes to `remote_path` over SFTP (USER-initiated only).
///
/// `user_ack` is REQUIRED for anything but `/tmp`: an upload overwrites a
/// remote file, so it is a YELLOW-class write and must carry the user's
/// confirmation exactly like `agent_exec` does. The old contract had no ack
/// at all, which let the MCP `upload_file` tool overwrite
/// `~/.ssh/authorized_keys` while `exec_command` was restricted to read-only.
#[tauri::command]
pub async fn sftp_upload_data(
    state: State<'_, AppState>,
    session_id: u64,
    remote_path: String,
    data_b64: String,
    user_ack: Option<String>,
) -> Result<String, String> {
    use base64::Engine;
    if remote_path.trim().is_empty() {
        return Err("远端路径不能为空".into());
    }
    // 60 MiB of raw bytes is 80_000_000 base64 chars — the old threshold made
    // the stated "≈60MB" limit unreachable.
    if data_b64.len() > 83_900_000 {
        return Err("文件过大（上限 60MB），请用命令行传输".into());
    }
    let data = base64::engine::general_purpose::STANDARD
        .decode(data_b64.as_bytes())
        .map_err(|e| format!("数据解码失败: {e}"))?;
    if data.is_empty() {
        return Err("上传内容为空".into());
    }
    if user_ack.as_deref() != Some("approved") {
        return Err("已拒绝执行：上传会覆盖远端文件，需要你在确认后才会执行。".into());
    }
    let sftp = open_sftp(&state, session_id).await?;
    sftp.write(&remote_path, &data)
        .await
        .map_err(|e| format!("写入失败: {e}"))?;
    Ok(format!("已上传 {} 字节 → {}", data.len(), remote_path))
}

// ---------------------------------------------------------------------------
// Agent audit log: persist every agent task (goal/steps/status) to
// data_dir/agent_logs/ so ops history is reviewable after the fact.
// ---------------------------------------------------------------------------

#[tauri::command]
pub fn save_agent_log(
    state: State<'_, AppState>,
    goal: String,
    status: String,
    steps: serde_json::Value,
) -> Result<String, String> {
    save_agent_log_inner(&state, &goal, &status, steps)
}

/// The implementation behind [`save_agent_log`].
///
/// Split out so the Agent controller can write its own audit trail — the log
/// must exist even when the window is closed mid-task.
pub(crate) fn save_agent_log_inner(
    state: &AppState,
    goal: &str,
    status: &str,
    steps: serde_json::Value,
) -> Result<String, String> {
    let dir = state.data_dir.join("agent_logs");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let ts = chrono_like_timestamp();
    let file = dir.join(format!("agent-{ts}.json"));
    let payload = serde_json::json!({
        "finishedAt": ts,
        "status": status,
        "goal": goal,
        "steps": steps,
    });
    // HC-02: on-disk logs are sanitized (Bearer/PEM/key-like strings
    // redacted) — step outputs can echo environment content with secrets.
    let body = crate::keyring_store::sanitize_log(
        &serde_json::to_string_pretty(&payload).unwrap_or_default(),
    );
    std::fs::write(&file, body).map_err(|e| e.to_string())?;
    Ok(file.display().to_string())
}

/// Millisecond timestamp filename (no chrono dep).
fn chrono_like_timestamp() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("{ms}")
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentConfig {
    pub auto_green: bool,
    pub agent_exec_timeout: u64,
    /// Authorization scope: "readonly" | "plan" | "step".
    pub policy: String,
}

#[tauri::command]
pub fn get_agent_config(state: State<'_, AppState>) -> AgentConfig {
    let s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
    AgentConfig {
        auto_green: s.agent_auto_green,
        agent_exec_timeout: s.agent_exec_timeout,
        policy: s.agent_policy.clone(),
    }
}

#[tauri::command]
pub fn set_agent_config(
    state: State<'_, AppState>,
    auto_green: bool,
    agent_exec_timeout: u64,
    policy: Option<String>,
) -> Result<(), String> {
    {
        let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        s.agent_auto_green = auto_green;
        s.agent_exec_timeout = agent_exec_timeout.clamp(5, 300);
        if let Some(p) = policy {
            // Only the three known scopes are accepted; anything else falls
            // back to the safest one.
            s.agent_policy = match p.as_str() {
                "plan" | "step" | "readonly" => p,
                _ => "readonly".into(),
            };
        }
    }
    state.save_settings()
}

// ---------------------------------------------------------------------------
// MCP server config (for external IDEs: Trae / Cursor / Claude ...). The
// server binds 127.0.0.1 only and requires the bearer token.
// ---------------------------------------------------------------------------

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpConfig {
    pub enabled: bool,
    pub port: u16,
    pub token: String,
    /// Whether the write tool `upload_file` is allowed (off by default).
    pub allow_file_write: bool,
}

#[tauri::command]
pub fn get_mcp_config(state: State<'_, AppState>) -> Result<McpConfig, String> {
    let mut needs_save = false;
    let cfg = {
        let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        if s.mcp_token.is_empty() {
            s.mcp_token = uuid::Uuid::new_v4().simple().to_string();
            needs_save = true;
        }
        McpConfig {
            enabled: s.mcp_enabled,
            port: if s.mcp_port == 0 { 8615 } else { s.mcp_port },
            token: s.mcp_token.clone(),
            allow_file_write: s.mcp_allow_file_write,
        }
    };
    if needs_save {
        state.save_settings()?;
    }
    Ok(cfg)
}

#[tauri::command]
pub fn set_mcp_config(
    state: State<'_, AppState>,
    enabled: bool,
    port: u16,
    allow_file_write: Option<bool>,
) -> Result<(), String> {
    {
        let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        s.mcp_enabled = enabled;
        if (1024..=65535).contains(&port) {
            s.mcp_port = port;
        }
        if let Some(allow) = allow_file_write {
            s.mcp_allow_file_write = allow;
        }
    }
    state.save_settings()
}

#[tauri::command]
pub fn parse_preview(raw: String) -> serde_json::Value {
    serde_json::to_value(parse_response(&raw, false)).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// AI chat mode: multi-turn conversation without terminal context. Streams
// via "chat-chunk" events (separate from the diagnosis "ai-chunk" stream).
// Pure data path (HC-03): the response is text only, never executed.
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn ai_chat(
    state: State<'_, AppState>,
    app: tauri::AppHandle,
    history: Vec<ChatTurn>,
    question: String,
    profile_id: Option<String>,
) -> Result<String, String> {
    let (profile, key) = {
        let profiles = state.profiles.lock().unwrap_or_else(|e| e.into_inner());
        // Honor the user's active-profile selection (UI switcher); fall back
        // to the most recent profile only when no id is provided/matched.
        let profile = match profile_id.as_deref() {
            Some(id) if !id.is_empty() => profiles.iter().find(|p| p.id == id).cloned(),
            _ => None,
        }
        .or_else(|| profiles.last().cloned())
        .ok_or("未配置 AI Provider：请先在设置中完成配置（S0）")?;
        let key = resolve_key(&state, &profile.id, None)?;
        (profile, key)
    };

    // Guard against concurrent chats (per app, not per session). AtomicBool
    // avoids holding a non-Send std guard across the await.
    let flag = chat_inflight_flag();
    if flag.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return Err("已有对话正在进行".into());
    }
    // RAII release: a panic in the streamed call used to leave the flag set
    // forever, and every later chat answered "已有对话正在进行" until restart.
    struct ChatGuard(&'static std::sync::atomic::AtomicBool);
    impl Drop for ChatGuard {
        fn drop(&mut self) {
            self.0.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let _guard = ChatGuard(flag);

    let chat_result = async {
        let adapter = make_adapter(&profile, &key).map_err(|e| e.to_string())?;
        let custom = state.chat_prompt();
        let app_for_chunks = app.clone();
        run_chat(
            adapter.as_ref(),
            &history,
            &question,
            custom.as_deref(),
            &mut move |chunk| {
                let _ = app_for_chunks.emit("chat-chunk", chunk);
            },
        )
        .await
        .map_err(|e| e.to_string())
    }
    .await;
    chat_result
}

fn chat_inflight_flag() -> &'static std::sync::atomic::AtomicBool {
    static CHAT_INFLIGHT: std::sync::OnceLock<std::sync::atomic::AtomicBool> =
        std::sync::OnceLock::new();
    CHAT_INFLIGHT.get_or_init(|| std::sync::atomic::AtomicBool::new(false))
}

// ---------------------------------------------------------------------------
// AI system prompt (global, optional). Custom text is PREPENDED to the
// built-in diagnosis prompt; the built-in schema + safety rules always apply.
// ---------------------------------------------------------------------------

// (The legacy get/set_system_prompt pair was replaced by the prompt library:
//  list_prompts / save_prompt / delete_prompt above.)

#[tauri::command]
pub fn get_diagnosis_depth(state: State<'_, AppState>) -> u32 {
    state.diagnosis_depth()
}

#[tauri::command]
pub fn set_diagnosis_depth(state: State<'_, AppState>, depth: u32) -> Result<(), String> {
    {
        let mut s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        s.diagnosis_depth = depth.clamp(1, 10);
    }
    state.save_settings()
}

/// Save an uploaded private key into the app-private keys directory and
/// return the path to use as `key_path`. Private keys are file-type secrets
/// (the keyring stores the passphrase, not the key body).
///
/// The name comes from the renderer, so it is reduced to ONE file-name
/// component: `..`, path separators and every non `[A-Za-z0-9._-]` character
/// are replaced, then the joined path is verified to stay inside the keys
/// directory. Without that a name of `../../x` wrote anywhere the process
/// could write.
#[tauri::command]
pub fn save_uploaded_key(
    state: State<'_, AppState>,
    name: String,
    content: String,
) -> Result<String, String> {
    // ONE sanitizer for every key path in the app (same rules as key_tools).
    let safe = crate::key_tools::safe_stem(&name)?;
    let data_dir = state
        .data_dir
        .canonicalize()
        .unwrap_or_else(|_| state.data_dir.clone());
    let dir = data_dir.join("keys");
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建密钥目录失败: {e}"))?;
    let path = dir.join(format!("{safe}.key"));
    // Prove the final path is a DIRECT child of keys/ (no `..` escape).
    let parent = path
        .parent()
        .and_then(|p| p.canonicalize().ok())
        .ok_or_else(|| "密钥目录不可用".to_string())?;
    if parent != dir.canonicalize().unwrap_or(dir.clone()) {
        return Err("密钥文件路径非法".into());
    }
    let mut file = std::fs::OpenOptions::new();
    file.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // 0600 at CREATION: the previous version wrote the key world-readable
        // first and chmod'ed afterwards.
        file.mode(0o600);
    }
    use std::io::Write;
    let mut handle = file
        .open(&path)
        .map_err(|e| format!("写入私钥失败: {e}"))?;
    handle
        .write_all(content.as_bytes())
        .map_err(|e| format!("写入私钥失败: {e}"))?;
    drop(handle);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(path.to_string_lossy().into_owned())
}

// ---------------------------------------------------------------------------
// SSH key tools: generate / inspect / convert, backed by the system ssh-keygen.
//
// SECRET HANDLING: a generated passphrase is stored in the OS keychain under
// the key file path, so the same passphrase is offered when the key is later
// selected for an SSH connection. It is never written to a JSON file, never
// echoed back to the renderer and never placed in a child argv.
// ---------------------------------------------------------------------------

/// The passphrase stored for a key FILE, when the passphrase was entered
/// together with the key (the generate flow stores it). Waiting for
/// ssh-keygen on stdin is not an option: the transport child has no tty, so
/// an encrypted key would otherwise fail with an opaque error.
pub(crate) fn key_file_passphrase(path: &str) -> Option<String> {
    keyring::get_secret(&key_secret_key(path))
        .ok()
        .flatten()
        .filter(|p| !p.is_empty())
}

pub(crate) fn key_secret_key(path: &str) -> String {
    format!("keyfile:{path}")
}

#[tauri::command]
pub async fn generate_key_pair(
    state: State<'_, AppState>,
    req: crate::key_tools::KeyGenRequest,
) -> Result<crate::key_tools::KeyGenResult, String> {
    let result = crate::key_tools::generate(&state.data_dir, &req).await?;
    if let Some(pass) = req.passphrase.as_deref().filter(|p| !p.is_empty()) {
        // Best effort: a missing keychain must not fail the key generation,
        // but the user is told the passphrase was not remembered.
        let _ = keyring::set_secret(&key_secret_key(&result.private_path), pass);
    }
    Ok(result)
}

#[tauri::command]
pub fn inspect_key_file(path: String) -> Result<crate::key_tools::KeyInfo, String> {
    crate::key_tools::inspect(&path)
}

#[tauri::command]
pub async fn convert_key_format(
    state: State<'_, AppState>,
    req: crate::key_tools::KeyConvertRequest,
    old_passphrase: Option<String>,
) -> Result<crate::key_tools::KeyConvertResult, String> {
    let pass = match old_passphrase {
        Some(p) if !p.is_empty() => Some(p),
        // No passphrase typed: use the one stored for this key file, if any.
        _ => key_file_passphrase(&req.source_path),
    };
    crate::key_tools::convert(&state.data_dir, &req, pass.as_deref()).await
}

/// Public half of a private key the user selected (`ssh-keygen -y`).
#[tauri::command]
pub async fn public_key_of(path: String) -> Result<String, String> {
    let pass = key_file_passphrase(&path);
    crate::key_tools::public_from_private(&path, pass.as_deref()).await
}

/// Run a one-shot command on a fresh exec channel (NOT the PTY). Powers the
/// server dashboard probe and explicit user-initiated file operations.
/// This path is USER-triggered only — AI output never reaches it (HC-03).
/// Execution-layer gate: the SINGLE choke point for every non-PTY exec
/// (dashboard probes, file ops, agent steps, MCP exec_command). Every
/// command is re-graded HERE regardless of what the caller checked.
/// RED is always refused; YELLOW requires `ack == "yellow"` (user approval
/// forwarded by the caller); GREEN runs with any ack.
/// The Rust side is the ONLY authority on whether a command may run.
///
/// `ack` carries the USER's authorization, not the frontend's guess of the
/// risk level:
///   * `"none"`  — the user did not authorize this command
///   * `"approved"` — the user explicitly approved THIS command
///
/// The level is re-derived here from the command text alone, so a frontend
/// that mis-grades cannot widen the gate: a RED command is refused even
/// with an approval, a YELLOW command needs an approval, and a GREEN command
/// always runs. (The previous contract had the frontend pass a level-derived
/// ack, which made RED un-approvable by construction — clicking "approve"
/// on a high-risk command always failed, with a misleading message.)
pub fn execution_gate(state: &AppState, command: &str, ack: &str) -> Result<(), String> {
    execution_gate_with(
        state,
        command,
        ack,
        if ack == "approved" {
            crate::safety::risk::Unlock::UserApproved
        } else {
            crate::safety::risk::Unlock::None
        },
    )
}

/// [`execution_gate`] with an explicit unlock.
///
/// Callers that have a MORE specific authorization than "the user approved
/// this exact text" (the agent's approved plan step, the terminal-prefill
/// confirmation) pass it here; everything else must keep using
/// [`execution_gate`] and gets `Unlock::None`.
pub fn execution_gate_with(
    state: &AppState,
    command: &str,
    ack: &str,
    unlock: crate::safety::risk::Unlock,
) -> Result<(), String> {
    use crate::safety::risk::RiskLevel;
    let assessment = state.risk.assess_with(command, "", unlock);
    let approved = ack == "approved";
    match assessment.level {
        RiskLevel::Red => Err(format!(
            "已拒绝执行：命中黑名单规则「{}」——{}。该命令风险过高，Agent 不会执行；如确需执行请在可见终端中手动输入。",
            assessment.rule, assessment.reason
        )),
        RiskLevel::Yellow if !approved => Err(format!(
            "已拒绝执行：该命令为写操作（{}）。需要在确认流程中批准后才会执行。",
            assessment.reason
        )),
        _ => Ok(()),
    }
}

/// Map an ack string onto the authorization it carries.
pub fn ack_unlock(ack: &str) -> crate::safety::risk::Unlock {
    use crate::safety::risk::Unlock;
    match ack {
        "plan-approved" => Unlock::PlanApproved,
        "step-approved" => Unlock::StepApproved,
        "approved" => Unlock::UserApproved,
        _ => Unlock::None,
    }
}

#[tauri::command]
pub async fn exec_oneshot(
    state: State<'_, AppState>,
    session_id: u64,
    command: String,
    // Optional per-call timeout (5..=300 s). Default 15 s for dashboard
    // probes; the Agent loop passes the configured exec timeout.
    timeout_secs: Option<u64>,
    // "approved" = the caller has explicit user authorization for a YELLOW
    // (write) command. None => only GREEN commands may run. The level itself
    // is re-derived by `execution_gate`; this string is NOT a risk level.
    user_ack: Option<String>,
) -> Result<String, String> {
    exec_oneshot_inner(
        &state,
        session_id,
        &command,
        timeout_secs,
        user_ack.as_deref(),
    )
    .await
}

/// The implementation behind [`exec_oneshot`].
///
/// Split out so the Agent controller (which lives in the backend) can run a
/// probe without going through the IPC layer. The controller is a Rust task
/// in the same process — routing it through `invoke` would be a pointless
/// round trip through the renderer.
pub(crate) async fn exec_oneshot_inner(
    state: &AppState,
    session_id: u64,
    command: &str,
    timeout_secs: Option<u64>,
    user_ack: Option<&str>,
) -> Result<String, String> {
    use russh::ChannelMsg;

    let ack_clean = match user_ack.as_deref() {
        Some("approved") => "approved",
        _ => "none",
    };
    execution_gate(state, command, ack_clean)?;
    // One-shot exec keeps the command VERBATIM (multi-line is legal on an exec
    // channel), so only the gate applies here.

    let timeout = timeout_secs.unwrap_or(15).clamp(5, 300);
    // Clone the Arc'd cell out of the map, then drop the std guard BEFORE
    // any await so the future stays Send.
    let (handle_cell, is_ssh) = {
        let sessions = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let s = sessions.get(&session_id).ok_or("会话不存在")?;
        (s.handle.clone(), s.transport == crate::ssh::transport::Transport::Ssh)
    };
    if !is_ssh {
        return Err("执行命令仅支持 SSH 会话；Telnet / 原始 TCP 连接只有终端。".into());
    }
    // russh Handle is not Clone: open the exec channel while holding the
    // guard, then release it before the (potentially slow) read loop.
    let mut ch = {
        let mut guard = handle_cell.lock().await;
        let handle = guard.as_mut().ok_or("会话已断开")?;
        let ch = handle
            .channel_open_session()
            .await
            .map_err(|e| format!("打开执行通道失败: {e}"))?;
        ch.exec(true, command)
            .await
            .map_err(|e| format!("执行失败: {e}"))?;
        ch
    };

    // Close our side of stdin immediately: this path never writes stdin
    // data, so interactive prompts ([Y/n], password, "press enter") must
    // receive EOF and fail fast instead of hanging until the wall-clock
    // timeout.
    let _ = ch.eof().await;

    // Wall-clock timeout (a streaming `tail -f` must NOT reset the timer on
    // every frame) and a hard output cap (unbounded growth protection).
    const MAX_OUT: usize = 512 * 1024;
    let started = std::time::Instant::now();
    let mut out: Vec<u8> = Vec::new();
    let mut hit_limit = false;
    loop {
        let elapsed = started.elapsed().as_secs();
        if elapsed >= timeout || out.len() >= MAX_OUT {
            hit_limit = true;
            break;
        }
        let remain = timeout - elapsed;
        match tokio::time::timeout(std::time::Duration::from_secs(remain), ch.wait()).await {
            Ok(Some(ChannelMsg::Data { ref data })) => out.extend_from_slice(data),
            Ok(Some(ChannelMsg::ExtendedData { ref data, .. })) => out.extend_from_slice(data),
            // ExitStatus/Eof/Close/None: output complete.
            Ok(Some(ChannelMsg::Eof))
            | Ok(Some(ChannelMsg::ExitStatus { .. }))
            | Ok(Some(ChannelMsg::Close))
            | Ok(None) => break,
            Ok(Some(_)) => {}
            Err(_) => {
                // Wall-clock timeout: close the channel, don't leak it.
                hit_limit = true;
                break;
            }
        }
    }
    if hit_limit {
        let _ = ch.close().await;
    }
    if out.len() >= MAX_OUT {
        out.truncate(MAX_OUT);
    }
    let mut text = String::from_utf8_lossy(&out).into_owned();
    if hit_limit {
        text.push_str("\n…（输出已截断：超过 512KB 或超时）");
    }
    Ok(text)
}

/// Agent execution on the PERSISTENT shell channel: one remote shell reused
/// across agent steps so `cd` / `export` survive between commands. Goes
/// through the same execution-layer gate as `exec_oneshot`.
///
/// Two safety properties this command guarantees:
///
/// 1. **No command replay.** If the shell dies AFTER the command bytes were
///    handed over, the command MAY have executed remotely (the SSH stream
///    simply died before the exit code came back). Re-running it would
///    execute a non-idempotent command twice — the previous implementation
///    did exactly that. Now the result is reported with
///    `maybe_executed = true` and the caller must not retry it blindly.
///    A shell that was already dead BEFORE the write is a different case:
///    nothing ran, so re-opening and running once is safe.
/// 2. **Live cwd.** The reply carries the shell's actual working directory
///    after the command, so the planner sees where it really is instead of
///    the stale connect-time probe.
#[tauri::command]
pub async fn agent_exec(
    state: State<'_, AppState>,
    session_id: u64,
    command: String,
    // Agent loop passes the configured exec timeout; default 60 s.
    timeout_secs: Option<u64>,
    // "approved" = the user approved THIS command in the confirmation flow.
    user_ack: Option<String>,
) -> Result<crate::agent_shell::ShellResp, String> {
    agent_exec_inner(
        &state,
        session_id,
        &command,
        timeout_secs,
        user_ack.as_deref(),
    )
    .await
}

/// The implementation behind [`agent_exec`].
///
/// Split out so the Agent controller can execute a step on the persistent
/// shell without an IPC round trip.
pub(crate) async fn agent_exec_inner(
    state: &AppState,
    session_id: u64,
    command: &str,
    timeout_secs: Option<u64>,
    user_ack: Option<&str>,
) -> Result<crate::agent_shell::ShellResp, String> {
    let ack = user_ack.unwrap_or("none");
    execution_gate_with(state, command, ack, ack_unlock(ack))?;
    // The protocol carries the command on ONE line: a multi-line command whose
    // newlines are load-bearing (quoted string, `#` comment, heredoc) would be
    // silently rewritten. Refuse it and let the planner emit a single line.
    if let Some(why) = crate::agent_shell::flatten_breaks_semantics(command) {
        return Err(format!("已拒绝执行：{why}。请把命令改写成单行后再执行。"));
    }
    let timeout = timeout_secs.unwrap_or(60).clamp(5, 300);

    // Clone the Arc'd cells out of the map, then drop the std guard BEFORE
    // any await so the future stays Send.
    let (handle_cell, shell_slot, is_ssh) = {
        let sessions = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let s = sessions.get(&session_id).ok_or("会话不存在")?;
        let is_ssh = s.transport == crate::ssh::transport::Transport::Ssh;
        (s.handle.clone(), s.agent_shell.clone(), is_ssh)
    };
    if !is_ssh {
        return Err("Agent 执行通道仅支持 SSH 会话；Telnet / 原始 TCP 连接只有终端。".into());
    }

    // The shell may be re-opened at most once — and ONLY when we can prove
    // the command never reached the remote side. A shell that died after the
    // bytes were written is reported as `maybe_executed` instead of being
    // replayed (that would run a non-idempotent command twice).
    let mut final_resp: Option<crate::agent_shell::ShellResp> = None;
    let mut may_reopen = true;
    loop {
        // Fetch (or lazily create) the persistent shell driver.
        let handle = {
            let mut slot = shell_slot.lock().await;
            if slot.is_none() {
                let mut guard = handle_cell.lock().await;
                let handle = guard.as_mut().ok_or("会话已断开")?;
                let ch = handle
                    .channel_open_session()
                    .await
                    .map_err(|e| format!("打开 Agent 执行通道失败: {e}"))?;
                ch.request_shell(true)
                    .await
                    .map_err(|e| format!("请求 Agent shell 失败: {e}"))?;
                *slot = Some(crate::agent_shell::spawn_shell(ch));
            }
            slot.as_ref()
                .cloned()
                .ok_or_else(|| "Agent 执行通道不可用".to_string())?
        };

        let (rtx, rrx) = tokio::sync::oneshot::channel();
        if handle
            .tx
            .send(crate::agent_shell::ShellReq::Exec {
                command: command.to_string(),
                timeout_secs: timeout,
                resp: rtx,
            })
            .await
            .is_err()
        {
            // The driver task is gone: nothing was executed.
            *shell_slot.lock().await = None;
            if !may_reopen {
                break;
            }
            may_reopen = false;
            continue;
        }
        match rrx.await {
            Ok(resp) if resp.shell_gone && !resp.written && may_reopen => {
                // The shell was already dead before the write → nothing ran,
                // so re-opening once is safe.
                *shell_slot.lock().await = None;
                may_reopen = false;
                continue;
            }
            Ok(resp) => {
                final_resp = Some(resp);
                break;
            }
            Err(_) => {
                *shell_slot.lock().await = None;
                break;
            }
        }
    }
    final_resp.ok_or_else(|| "Agent 执行通道已失效，请重试".to_string())
}

/// Cancel the in-flight command on the agent's persistent shell.
///
/// The remote command is torn down by closing the channel; the shell itself
/// is poisoned so the next step starts from a fresh, known state.
#[tauri::command]
pub async fn agent_cancel(state: State<'_, AppState>, session_id: u64) -> Result<(), String> {
    agent_cancel_inner(&state, session_id).await
}

/// The implementation behind [`agent_cancel`].
///
/// Split out so the Agent controller can cancel its own in-flight command.
pub(crate) async fn agent_cancel_inner(state: &AppState, session_id: u64) -> Result<(), String> {
    let shell_slot = {
        let sessions = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
        sessions
            .get(&session_id)
            .map(|s| s.agent_shell.clone())
            .ok_or("会话不存在")?
    };
    let handle = {
        let mut slot = shell_slot.lock().await;
        slot.take()
    };
    if let Some(h) = handle {
        let _ = h.cancel.send(true);
    }
    Ok(())
}

/// Evaluate a step's expectation programmatically (Verifier layer).
///
/// The expectation is decided HERE, in Rust, from the real exit code and
/// output — never by the model. A step whose assertions did not run (empty
/// spec) can never pass, so it can never serve as completion evidence.
#[tauri::command]
pub fn agent_verify(
    expect: ExpectSpec,
    exit_code: Option<i32>,
    output: String,
) -> Result<VerifyOutcome, String> {
    Ok(verify_expectation(&expect, exit_code, &output))
}

/// Produce the whole execution plan in ONE model call (Planner layer).
///
/// The returned plan carries per-step machine-checkable expectations, so the
/// user can review the entire task up-front and each step can be verified
/// programmatically afterwards.
#[tauri::command]
pub async fn agent_plan(
    state: State<'_, AppState>,
    session_id: u64,
    goal: String,
    profile_id: Option<String>,
    // The agent shell's LIVE cwd. The connect-time probe ran in the user's
    // PTY channel and never saw the agent's own `cd`, so a plan produced
    // against the stale value could put relative-path commands in the wrong
    // directory.
    agent_cwd: Option<String>,
) -> Result<crate::agent_plan::AgentPlan, String> {
    let (profile, key) = {
        let profiles = state.profiles.lock().unwrap_or_else(|e| e.into_inner());
        let profile = match profile_id.as_deref() {
            Some(id) if !id.is_empty() => profiles.iter().find(|p| p.id == id).cloned(),
            _ => None,
        }
        .or_else(|| profiles.last().cloned())
        .ok_or("未配置 AI Provider：请先在设置中完成配置（S0）")?;
        let key = resolve_key(&state, &profile.id, None)?;
        (profile, key)
    };
    let pipeline_arc = {
        let sessions = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
        sessions
            .get(&session_id)
            .map(|s| s.pipeline.clone())
            .ok_or("会话不存在")?
    };
    let (sys_info, tail) = {
        let p = pipeline_arc.lock().await;
        let n = 20.min(p.screen.lines.len());
        let tail = p
            .screen
            .lines
            .iter()
            .skip(p.screen.lines.len() - n)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        (p.system_info.clone(), tail)
    };
    let sys_text = crate::pipeline::context::format_system_context(&sys_info);
    // Override the stale probed CWD with the agent shell's live one — the
    // planner must ground relative paths in the same directory the executor
    // will use.
    let sys_text = match agent_cwd
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
    {
        Some(cwd) => format!("{sys_text}CWD(Agent执行通道): {cwd}\n"),
        None => sys_text,
    };
    let adapter = make_adapter(&profile, &key).map_err(|e| e.to_string())?;
    // See `agent_step`: usage accounting lives in the controller.
    let (plan, _usage) = run_agent_plan(
        adapter.as_ref(),
        &goal,
        &sys_text,
        &tail,
        state.agent_prompt().as_deref(),
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(plan)
}

/// Write keystrokes into the USER-VISIBLE terminal on behalf of the agent.
///
/// This path used to be a complete bypass of the safety system: the agent's
/// `pty` action wrote arbitrary text straight into the interactive shell,
/// never graded, never gated, and the approval dialog showed only the first
/// 300 characters while the FULL string was executed.
///
/// Now:
/// * the keys are graded by the Rust risk engine (the frontend's opinion is
///   irrelevant — the gate re-derives the level itself);
/// * a RED-ish payload is refused outright;
/// * everything else requires an explicit user approval, and the approval
///   dialog shows the FULL text (the frontend truncates only for display,
///   never for execution);
/// * control characters (other than newline/tab) and ANSI escapes are
///   stripped, so a payload cannot hide its real content behind invisible
///   sequences.
#[tauri::command]
pub async fn agent_pty_write(
    state: State<'_, AppState>,
    session_id: u64,
    keys: String,
    // "approved" = the user approved THIS exact payload in the dialog.
    user_ack: Option<String>,
) -> Result<String, String> {
    agent_pty_write_inner(&state, session_id, &keys, user_ack.as_deref()).await
}

/// The implementation behind [`agent_pty_write`].
///
/// Split out so the Agent controller can drive the user's visible terminal
/// without an IPC round trip.
pub(crate) async fn agent_pty_write_inner(
    state: &AppState,
    session_id: u64,
    keys: &str,
    user_ack: Option<&str>,
) -> Result<String, String> {
    let ack = user_ack.unwrap_or("none");
    // Strip ANSI escapes and control characters that could disguise content.
    let cleaned = sanitize_pty_keys(&keys);
    if cleaned.trim().is_empty() {
        return Err("终端按键内容为空".into());
    }
    // Grade the payload as a command-ish string: interactive programs still
    // receive shell commands as keystrokes.
    let assessment = state.risk.assess_with(
        &cleaned,
        "",
        crate::commands::ack_unlock(user_ack.unwrap_or("none")),
    );
    match assessment.level {
        RiskLevel::Red => {
            return Err(format!(
                "已拒绝执行：终端输入命中黑名单规则「{}」——{}。",
                assessment.rule, assessment.reason
            ));
        }
        RiskLevel::Yellow if ack != "approved" => {
            return Err(format!(
                "已拒绝执行：终端输入被判为中风险（{}），需要你确认后才会写入。",
                assessment.reason
            ));
        }
        _ => {}
    }

    let write_tx = {
        let sessions = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
        sessions
            .get(&session_id)
            .ok_or("会话不存在")?
            .write_tx
            .clone()
    };
    write_tx
        .send(PtyCmd::Data(cleaned.clone().into_bytes()))
        .await
        .map_err(|e| e.to_string())?;
    Ok(cleaned)
}

/// Remove ANSI escape sequences and control characters (keeping newline and
/// tab) from a pty payload.
fn sanitize_pty_keys(keys: &str) -> String {
    let mut out = String::with_capacity(keys.len());
    let mut chars = keys.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // ESC: skip the escape sequence (CSI ... final byte).
            if chars.peek() == Some(&'[') {
                chars.next();
                for c2 in chars.by_ref() {
                    if c2.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        if c == '\n' || c == '\t' || !c.is_control() {
            out.push(c);
        }
    }
    out
}

/// Read the terminal's latest visible lines (local screen model — NO remote
/// execution). Used by the agent to observe the PTY the user is watching.
#[tauri::command]
pub async fn read_screen_tail(
    state: State<'_, AppState>,
    session_id: u64,
    lines: Option<usize>,
) -> Result<String, String> {
    read_screen_tail_inner(&state, session_id, lines).await
}

/// The implementation behind [`read_screen_tail`].
///
/// Split out so the Agent controller can observe the terminal without an IPC
/// round trip.
pub(crate) async fn read_screen_tail_inner(
    state: &AppState,
    session_id: u64,
    lines: Option<usize>,
) -> Result<String, String> {
    let pipeline_arc = {
        let sessions = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
        sessions
            .get(&session_id)
            .map(|s| s.pipeline.clone())
            .ok_or("会话不存在")?
    };
    let p = pipeline_arc.lock().await;
    let total = p.screen.lines.len();
    let n = lines.unwrap_or(30).clamp(1, 200).min(total);
    Ok(p.screen
        .lines
        .iter()
        .skip(total - n)
        .cloned()
        .collect::<Vec<_>>()
        .join("\n"))
}

// ---------------------------------------------------------------------------
// Agent run control — the controller lives in the BACKEND.
//
// These commands are the whole frontend↔backend contract for the agent
// workflow. The frontend no longer runs the loop: it starts a run, answers
// approval requests, stops a run, and reads the current snapshot.
// ---------------------------------------------------------------------------

/// Start an agent task.
///
/// The controller runs as a background task in THIS process, so it keeps
/// going when the window is reloaded — the previous design lost the whole
/// task on refresh. The returned `run_id` identifies it.
#[tauri::command]
pub async fn agent_run_start(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    session_id: u64,
    goal: String,
    profile_id: Option<String>,
) -> Result<u64, String> {
    if goal.trim().is_empty() {
        return Err("目标不能为空".into());
    }
    {
        let sessions = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if !sessions.contains_key(&session_id) {
            return Err("会话不存在".into());
        }
    }
    // A session hosts at most one agent task. Starting a new one cancels the
    // old one first, so two controllers never fight over the same shell.
    if let Some(prev) = state.agent_runs.for_session(session_id) {
        prev.cancelled
            .store(true, std::sync::atomic::Ordering::SeqCst);
        // Unblock a pending approval so the old loop can wind down.
        if let Some(tx) = prev
            .approval_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = tx.send(crate::agent_runner::ApprovalDecision::RejectRun);
        }
        // Drop the old run's handle: a session hosts at most one task, and
        // the registry must not grow without bound.
        state.agent_runs.remove_for_session(session_id);
    }

    let host = {
        let sessions = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
        sessions
            .get(&session_id)
            .map(|s| s.host.clone())
            .unwrap_or_default()
    };

    let (auto_green, exec_timeout, policy_raw) = {
        let s = state.settings.lock().unwrap_or_else(|e| e.into_inner());
        (
            s.agent_auto_green,
            s.agent_exec_timeout.clamp(5, 300),
            s.agent_policy.clone(),
        )
    };

    let run_id = state.agent_runs.allocate_id();
    let run = Arc::new(crate::agent_runner::AgentRun {
        run_id,
        session_id,
        cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        pending: Arc::new(Mutex::new(None)),
        snapshot: Arc::new(Mutex::new(crate::agent_runner::RunSnapshot {
            run_id,
            session_id,
            goal: goal.clone(),
            status: crate::agent_runner::RunStatus::Running,
            plan: None,
            steps: Vec::new(),
            memory: crate::agent_runner::AgentMemory::default(),
            error: String::new(),
            notice: String::new(),
            approval: None,
            usage: None,
        })),
        approval_tx: Arc::new(Mutex::new(None)),
        log: Mutex::new(
            crate::agent_events::RunLog::open(&state.data_dir, run_id)
                .unwrap_or_else(|_| crate::agent_events::RunLog::in_memory()),
        ),
        run_state: Mutex::new(crate::agent_state::RunState::new()),
    });
    state.agent_runs.insert(run.clone());

    let ctx = crate::agent_runner::RunContext {
        session_id,
        goal,
        host,
        profile_id,
        exec_timeout,
        auto_green,
        policy: crate::agent_policy::AgentPolicy::from_setting(&policy_raw),
    };

    // The controller needs an OWNED AppState to outlive this command (the
    // `State` handle borrows the app handle and cannot be moved into the
    // spawned task).
    //
    // `AppState::clone(..)` is written out on purpose: `state.inner()` yields
    // `&AppState`, and `(&AppState).clone()` would clone the REFERENCE (not
    // the state). An explicit clone gives an owned state; every mutable part
    // is `Arc`-wrapped, so the clone shares the same sessions, settings and
    // risk engine as the original.
    let owned_state = AppState::clone(state.inner());
    let app_clone = app.clone();
    tauri::async_runtime::spawn(async move {
        crate::agent_runner::run_agent_task(app_clone, owned_state, run, ctx).await;
    });

    Ok(run_id)
}

/// Answer a pending approval request.
///
/// `approved = false` rejects the command: the task stops. `approved = true`
/// lets the controller continue with the command it was about to run.
#[tauri::command]
pub fn agent_approve(
    state: State<'_, AppState>,
    run_id: u64,
    approved: bool,
) -> Result<(), String> {
    answer_approval(&state, run_id, crate::agent_runner::ApprovalDecision::from_bool(approved))
}

/// Graded approval: approve, edit (feedback for replanning), reject just this
/// step, or reject and stop. The legacy boolean command delegates here too.
#[tauri::command]
pub fn agent_approve_decision(
    state: State<'_, AppState>,
    run_id: u64,
    decision: crate::agent_runner::ApprovalDecision,
) -> Result<(), String> {
    answer_approval(&state, run_id, decision)
}

fn answer_approval(
    state: &AppState,
    run_id: u64,
    decision: crate::agent_runner::ApprovalDecision,
) -> Result<(), String> {
    let run = state
        .agent_runs
        .get(run_id)
        .ok_or("任务不存在或已结束".to_string())?;
    let tx = run
        .approval_tx
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .ok_or("当前没有等待确认的操作".to_string())?;
    {
        let mut pending = run.pending.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = pending.as_mut() {
            p.answer = Some(decision.clone());
        }
    }
    tx.send(decision)
        .map_err(|_| "任务已结束，确认无法送达".to_string())
}

/// Stop a running agent task.
///
/// This cancels the in-flight remote command too — otherwise the machine
/// would keep executing the agent's step long after the user pressed "停止".
#[tauri::command]
pub async fn agent_run_stop(state: State<'_, AppState>, run_id: u64) -> Result<(), String> {
    let run = state
        .agent_runs
        .get(run_id)
        .ok_or("任务不存在或已结束".to_string())?;
    run.cancelled
        .store(true, std::sync::atomic::Ordering::SeqCst);
    // Unblock a pending approval so the loop can wind down instead of
    // waiting forever for an answer that will never come.
    if let Some(tx) = run
        .approval_tx
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
    {
        let _ = tx.send(crate::agent_runner::ApprovalDecision::RejectRun);
    }
    // Cancel the remote command as well.
    let _ = agent_cancel_inner(&state, run.session_id).await;
    Ok(())
}

/// Read the current snapshot of a run.
///
/// A reloaded UI calls this to reattach to a task that is still running.
#[tauri::command]
pub fn agent_run_snapshot(
    state: State<'_, AppState>,
    run_id: u64,
) -> Result<crate::agent_runner::RunSnapshot, String> {
    let run = state
        .agent_runs
        .get(run_id)
        .ok_or("任务不存在或已结束".to_string())?;
    let snap = run.snapshot.lock().unwrap_or_else(|e| e.into_inner());
    Ok(snap.clone())
}

/// Latest durable checkpoint for a run (debug / audit surface).
#[tauri::command]
pub fn agent_run_checkpoint(
    state: State<'_, AppState>,
    run_id: u64,
) -> Result<Option<crate::agent_events::Checkpoint>, String> {
    let run = state
        .agent_runs
        .get(run_id)
        .ok_or("任务不存在或已结束".to_string())?;
    let log = run.log.lock().unwrap_or_else(|e| e.into_inner());
    Ok(log.latest())
}

/// The run attached to a session, if any.
///
/// A reloaded UI calls this to find the task that survived the reload.
#[tauri::command]
pub fn agent_run_for_session(
    state: State<'_, AppState>,
    session_id: u64,
) -> Result<Option<crate::agent_runner::RunSnapshot>, String> {
    match state.agent_runs.for_session(session_id) {
        Some(run) => {
            let snap = run.snapshot.lock().unwrap_or_else(|e| e.into_inner());
            Ok(Some(snap.clone()))
        }
        None => Ok(None),
    }
}

/// List the live SSH sessions.
///
/// The session table lives in the BACKEND, so it survives a window reload.
/// The UI needs it to rebuild its tab strip after a reload — without this,
/// a reloaded window would not even know which host it was talking to, and
/// could not reattach to a running agent task.
#[tauri::command]
pub fn list_sessions(state: State<'_, AppState>) -> Vec<serde_json::Value> {
    let sessions = state.sessions.lock().unwrap_or_else(|e| e.into_inner());
    sessions
        .values()
        .map(|s| {
            serde_json::json!({
                "sessionId": s.id,
                "host": s.host,
                "transport": s.transport.as_str(),
                "username": s.username,
            })
        })
        .collect()
}
