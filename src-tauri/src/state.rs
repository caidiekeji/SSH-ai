//! Application state: sessions, profiles, connections, whitelist.
//! Secrets live ONLY in the OS keychain (HC-02). JSON files hold
//! non-sensitive configuration only.

use crate::provider::ProviderProfile;
use crate::safety::risk::RiskEngine;
use crate::ssh::session::Session;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::Emitter;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionConfig {
    pub id: String,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub username: String,
    /// "password" | "publickey" (SSH only)
    pub auth_method: String,
    /// `"ssh"` | `"telnet"` | `"raw"`. Older config files have no field and
    /// load as SSH, which is what they were.
    #[serde(default = "default_transport")]
    pub transport: String,
    #[serde(default)]
    pub key_path: Option<String>,
    /// Optional group label for the session list (e.g. "生产环境").
    #[serde(default)]
    pub group: String,
}

/// One named prompt in the prompt library. A prompt can target the
/// diagnosis mode, the chat mode, or both; all prompts enabled for a mode
/// are joined as that mode's custom directive.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptEntry {
    pub id: String,
    pub name: String,
    pub content: String,
    #[serde(default)]
    pub for_diag: bool,
    #[serde(default)]
    pub for_chat: bool,
    #[serde(default)]
    pub for_agent: bool,
}

/// Global app settings (non-sensitive). `prompts` is the prompt library;
/// `system_prompt`/`prompt_for_*` are legacy fields kept only to migrate the
/// pre-library single prompt on first read. `diagnosis_depth`: how many
/// recent command-output blocks one-click diagnosis feeds to the AI.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default)]
    pub system_prompt: String,
    #[serde(default = "default_diagnosis_depth")]
    pub diagnosis_depth: u32,
    #[serde(default = "default_true")]
    pub prompt_for_diag: bool,
    #[serde(default = "default_true")]
    pub prompt_for_chat: bool,
    #[serde(default)]
    pub prompts: Vec<PromptEntry>,
    /// Agent mode: auto-execute green (low-risk) commands without approval.
    ///
    /// DEFAULT OFF. A green classification only means "the local rules read
    /// it as read-only" — it is NOT the user's authorization. On by default,
    /// a prompt-injected or mistaken read command ran on the server with
    /// nobody in the loop; the user now has to enable it deliberately.
    #[serde(default)]
    pub agent_auto_green: bool,
    /// Agent mode: per-command exec timeout in seconds (5..=300).
    #[serde(default = "default_agent_exec_timeout")]
    pub agent_exec_timeout: u64,
    /// Agent mode: authorization scope for planned write operations.
    ///
    /// * `"readonly"` — only read-only commands run unattended (default);
    /// * `"plan"`   — commands that are part of the APPROVED plan run
    ///   unattended, anything outside it is confirmed individually;
    /// * `"step"`   — every write command is confirmed individually.
    #[serde(default = "default_agent_policy")]
    pub agent_policy: String,
    /// MCP server (for external IDEs): enable flag, bind port, bearer token.
    #[serde(default)]
    pub mcp_enabled: bool,
    #[serde(default = "default_mcp_port")]
    pub mcp_port: u16,
    #[serde(default)]
    pub mcp_token: String,
    /// Allow the MCP `upload_file` tool (writes remote files). Off by
    /// default: `exec_command` is read-only, and an unguarded upload would
    /// make that promise meaningless.
    #[serde(default)]
    pub mcp_allow_file_write: bool,
}

fn default_diagnosis_depth() -> u32 {
    1
}

fn default_true() -> bool {
    true
}

fn default_agent_exec_timeout() -> u64 {
    60
}

fn default_transport() -> String {
    "ssh".into()
}

fn default_agent_policy() -> String {
    "readonly".into()
}

fn default_mcp_port() -> u16 {
    8615
}

pub struct AppState {
    pub app: tauri::AppHandle,
    pub data_dir: PathBuf,
    pub known_hosts_path: PathBuf,
    /// Sessions, keyed by id.
    ///
    /// `Arc`-wrapped so the whole state can be CLONED and handed to a
    /// background task: the Agent controller lives in a spawned task that
    /// must own its state for `'static` (a task cannot borrow from the
    /// command that started it). Cloning the `Arc`s shares the same
    /// underlying data — the controller sees the same sessions as the UI.
    pub sessions: Arc<Mutex<HashMap<u64, Session>>>,
    /// Session id counter — `Arc`-wrapped so a CLONE of the state keeps
    /// handing out fresh ids instead of duplicating the original's counter.
    next_session_id: Arc<AtomicU64>,
    pub profiles: Arc<Mutex<Vec<ProviderProfile>>>,
    pub connections: Arc<Mutex<Vec<ConnectionConfig>>>,
    pub whitelist_file: PathBuf,
    pub risk: Arc<RiskEngine>,
    /// Pending TOFU decision: the russh handler parks here while the UI asks
    /// the user to trust an unknown host key. Resolved by host_key_respond.
    pub pending_hostkey: Arc<tokio::sync::Mutex<Option<PendingHostKey>>>,
    pub settings: Arc<Mutex<AppSettings>>,
    /// Live agent runs, keyed by run id.
    pub agent_runs: Arc<crate::agent_runner::RunRegistry>,
}

/// The app state can be cloned into a background task: every mutable part is
/// `Arc`-wrapped, so a clone shares the SAME data with the original.
impl Clone for AppState {
    fn clone(&self) -> Self {
        Self {
            app: self.app.clone(),
            data_dir: self.data_dir.clone(),
            known_hosts_path: self.known_hosts_path.clone(),
            sessions: self.sessions.clone(),
            next_session_id: self.next_session_id.clone(),
            profiles: self.profiles.clone(),
            connections: self.connections.clone(),
            whitelist_file: self.whitelist_file.clone(),
            risk: self.risk.clone(),
            pending_hostkey: self.pending_hostkey.clone(),
            settings: self.settings.clone(),
            agent_runs: self.agent_runs.clone(),
        }
    }
}

pub struct PendingHostKey {
    pub addr: String,
    pub fingerprint: String,
    pub tx: tokio::sync::oneshot::Sender<bool>,
}

impl AppState {
    pub fn new(app: tauri::AppHandle, data_dir: PathBuf) -> Self {
        let known_hosts_path = data_dir.join("known_hosts.json");
        let whitelist_file = data_dir.join("command_whitelist.json");
        let profiles = load_json_or(&data_dir.join("profiles.json"), Vec::new());
        let connections = load_json_or(&data_dir.join("connections.json"), Vec::new());
        let settings = load_json_or(&data_dir.join("settings.json"), AppSettings::default());

        // Load user whitelist into the risk engine.
        let risk = RiskEngine::default();
        let wl_list: Vec<String> = load_json_or(&whitelist_file, Vec::new());
        *risk.whitelist.lock().unwrap_or_else(|e| e.into_inner()) = wl_list;

        Self {
            app,
            data_dir,
            known_hosts_path,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            next_session_id: Arc::new(AtomicU64::new(1)),
            profiles: Arc::new(Mutex::new(profiles)),
            connections: Arc::new(Mutex::new(connections)),
            whitelist_file,
            risk: Arc::new(risk),
            pending_hostkey: Arc::new(tokio::sync::Mutex::new(None)),
            settings: Arc::new(Mutex::new(settings)),
            agent_runs: Arc::new(crate::agent_runner::RunRegistry::new()),
        }
    }

    pub fn next_session(&self) -> u64 {
        self.next_session_id.fetch_add(1, Ordering::SeqCst)
    }

    pub fn save_profiles(&self) -> Result<(), String> {
        let profiles = self.profiles.lock().unwrap_or_else(|e| e.into_inner());
        save_json(&self.data_dir.join("profiles.json"), &*profiles)
    }

    pub fn save_connections(&self) -> Result<(), String> {
        let conns = self.connections.lock().unwrap_or_else(|e| e.into_inner());
        save_json(&self.data_dir.join("connections.json"), &*conns)
    }

    pub fn save_whitelist(&self) -> Result<(), String> {
        let wl = self
            .risk
            .whitelist
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        save_json(&self.whitelist_file, &*wl)
    }

    pub fn save_settings(&self) -> Result<(), String> {
        let settings = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        save_json(&self.data_dir.join("settings.json"), &*settings)
    }

    /// Trimmed custom system prompt; empty string means "use default only".
    pub fn system_prompt(&self) -> String {
        let s = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        s.system_prompt.trim().to_string()
    }

    /// Number of recent output blocks diagnosis sends to the AI (1..=10).
    pub fn diagnosis_depth(&self) -> u32 {
        let s = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        s.diagnosis_depth.clamp(1, 10)
    }

    /// Custom prompt for diagnosis mode: all library prompts enabled for
    /// 诊断 joined (None when empty). Legacy single prompt is migrated by
    /// the list_prompts command, so this only reads the library.
    pub fn diag_prompt(&self) -> Option<String> {
        Self::join_prompts(
            &self
                .settings
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .prompts,
            true,
        )
    }

    /// Custom prompt for chat mode (same join rule, 对话 flag).
    pub fn chat_prompt(&self) -> Option<String> {
        Self::join_prompts(
            &self
                .settings
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .prompts,
            false,
        )
    }

    /// Custom style directive for Agent mode (joined onto the built-in
    /// agent schema prompt as 用户偏好; the JSON schema stays authoritative).
    pub fn agent_prompt(&self) -> Option<String> {
        let s = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        let joined: Vec<&str> = s
            .prompts
            .iter()
            .filter(|p| p.for_agent)
            .map(|p| p.content.trim())
            .filter(|c| !c.is_empty())
            .collect();
        if joined.is_empty() {
            None
        } else {
            Some(joined.join("\n\n").chars().take(1000).collect())
        }
    }

    fn join_prompts(prompts: &[PromptEntry], for_diag: bool) -> Option<String> {
        let joined: Vec<&str> = prompts
            .iter()
            .filter(|p| if for_diag { p.for_diag } else { p.for_chat })
            .map(|p| p.content.trim())
            .filter(|c| !c.is_empty())
            .collect();
        if joined.is_empty() {
            None
        } else {
            Some(joined.join("\n\n").chars().take(4000).collect())
        }
    }

    pub fn emit(&self, event: &str, payload: impl serde::Serialize + Clone) {
        let _ = self.app.emit(event, payload);
    }
}

fn load_json_or<T: serde::de::DeserializeOwned>(path: &PathBuf, default: T) -> T {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(default)
}

pub fn save_json<T: serde::Serialize>(path: &PathBuf, value: &T) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let json = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    std::fs::write(path, json).map_err(|e| e.to_string())
}
