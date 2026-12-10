// Typed Tauri IPC wrappers. The frontend collects user intent; every
// security decision happens on the Rust side (PRD §10.3).

import { invoke } from "@tauri-apps/api/core";
import type {
  AgentPlan,
  AgentPolicy,
  AgentRunSnapshot,
  AgentStepHistory,
  ConnectionConfig,
  DiagnosisResult,
  ExpectSpec,
  KeyConvertRequest,
  KeyConvertResult,
  KeyGenRequest,
  KeyGenResult,
  KeyInfo,
  ProviderProfile,
  ProviderSpec,
  RiskAssessment,
  Transport,
  VerifyOutcome,
} from "./types";

export const ipc = {
  // ---- SSH ----
  sshConnect: (args: {
    host: string;
    port: number;
    username: string;
    auth: { kind: "password"; password: string } | { kind: "publickey"; key_path: string; passphrase: string | null };
    use_saved_password?: boolean;
    connection_id?: string;
    /** Omitted = SSH (older callers). */
    transport?: Transport;
  }) => invoke<{ sessionId: number }>("ssh_connect", { args }),

  sshDisconnect: (sessionId: number) => invoke<void>("ssh_disconnect", { sessionId }),

  /**
   * List the live SSH sessions held by the backend.
   *
   * The session table lives in the backend, so it survives a window reload.
   * The UI calls this on startup to rebuild its tab strip.
   */
  listSessions: () =>
    invoke<{ sessionId: number; host: string; username: string; transport: string }[]>("list_sessions"),

  terminalWrite: (sessionId: number, bytes: Uint8Array) => {
    // Chunked: building the binary string one char at a time is O(n²) and a
    // spread over a multi-MB paste overflows the call stack.
    let bin = "";
    const CHUNK = 0x8000;
    for (let i = 0; i < bytes.length; i += CHUNK) {
      bin += String.fromCharCode(...bytes.subarray(i, i + CHUNK));
    }
    const dataB64 = btoa(bin);
    return invoke<void>("terminal_write", { sessionId, dataB64 });
  },

  terminalResize: (sessionId: number, cols: number, rows: number) =>
    invoke<void>("terminal_resize", { sessionId, cols, rows }),

  // ---- Connections ----
  listConnections: () => invoke<ConnectionConfig[]>("list_connections"),
  saveConnection: (conn: ConnectionConfig, password: string | null) =>
    invoke<void>("save_connection", { conn, password }),
  deleteConnection: (connId: string) => invoke<void>("delete_connection", { connId }),
  hasSavedPassword: (connId: string) => invoke<boolean>("has_saved_password", { connId }),

  // ---- Known hosts ----
  listKnownHosts: () =>
    invoke<{ addr: string; algo: string; fingerprint: string; added_at: string }[]>("list_known_hosts"),
  removeKnownHost: (addr: string) => invoke<boolean>("remove_known_host", { addr }),
  hostKeyRespond: (addr: string, fingerprint: string, trust: boolean) =>
    invoke<void>("host_key_respond", { addr, fingerprint, trust }),

  // ---- Providers ----
  listProviderSpecs: () => invoke<ProviderSpec[]>("list_provider_specs"),
  listProfiles: () => invoke<ProviderProfile[]>("list_profiles"),
  saveProfile: (profile: ProviderProfile, apiKey: string | null) =>
    invoke<void>("save_profile", { profile, apiKey }),
  deleteProfile: (profileId: string) => invoke<void>("delete_profile", { profileId }),
  hasApiKey: (profileId: string) => invoke<boolean>("has_api_key", { profileId }),
  deleteApiKey: (profileId: string) => invoke<void>("delete_api_key", { profileId }),
  // ---- Unified credential center: SSH secrets (password / passphrase) ----
  deleteSavedPassword: (connId: string) => invoke<void>("delete_saved_password", { connId }),
  fetchModels: (profile: ProviderProfile, apiKey: string | null) =>
    invoke<{ id: string }[]>("fetch_models", { profile, apiKey }),
  testProvider: (profile: ProviderProfile, apiKey: string | null) =>
    invoke<{ ok: boolean; model: string; reply: string }>("test_provider", { profile, apiKey }),

  // ---- Safety ----
  assessRisk: (command: string, aiRiskHint: string) =>
    invoke<RiskAssessment>("assess_risk", { command, aiRiskHint }),
  prefillCommand: (args: {
    sessionId: number;
    command: string;
    aiRiskHint: string;
    userAck: RiskAssessment["level"];
  }) => invoke<RiskAssessment>("prefill_command", { args }),
  listWhitelist: () => invoke<string[]>("list_whitelist"),
  addWhitelist: (command: string) => invoke<void>("add_whitelist", { command }),
  removeWhitelist: (command: string) => invoke<void>("remove_whitelist", { command }),

  // ---- Diagnosis ----
  aiDiagnose: (sessionId: number, question: string, profileId?: string | null) =>
    invoke<{ result: DiagnosisResult; provider: string; model: string }>("ai_diagnose", {
      sessionId,
      question,
      profileId: profileId ?? null,
    }),

  // ---- Chat mode (multi-turn, no terminal context) ----
  aiChat: (history: { role: string; content: string }[], question: string, profileId?: string | null) =>
    invoke<string>("ai_chat", { history, question, profileId: profileId ?? null }),

  // ---- Agent mode (automated ops loop) ----
  //
  // The controller runs in the BACKEND. The frontend never runs the loop:
  // it starts a run, answers approval requests, stops it, and renders the
  // snapshot the backend pushes over the `agent-state` event.
  //
  // The `agentStep` / `agentPlan` / `agentVerify` commands below are kept
  // for the MCP server and for debugging; the UI no longer calls them.

  /** Start an agent task in the backend. Returns the run id. */
  agentRunStart: (sessionId: number, goal: string, profileId?: string | null) =>
    invoke<number>("agent_run_start", {
      sessionId,
      goal,
      profileId: profileId ?? null,
    }),

  /** Answer a pending approval request. */
  agentApprove: (runId: number, approved: boolean) =>
    invoke<void>("agent_approve", { runId, approved }),

  /** Graded answer: approve / edit / reject-step / reject-run. */
  agentApproveDecision: (
    runId: number,
    decision: "approve" | { edit: string } | "rejectStep" | "rejectRun",
  ) => invoke<void>("agent_approve_decision", { runId, decision }),

  /** Stop a running agent task (also cancels the in-flight remote command). */
  agentRunStop: (runId: number) => invoke<void>("agent_run_stop", { runId }),

  /** Read the current snapshot of a run (used to reattach after a reload). */
  agentRunSnapshot: (runId: number) =>
    invoke<AgentRunSnapshot>("agent_run_snapshot", { runId }),

  /** The run attached to a session, if any (used to reattach after a reload). */
  agentRunForSession: (sessionId: number) =>
    invoke<AgentRunSnapshot | null>("agent_run_for_session", { sessionId }),

  /** One step of the reactive loop (fallback / replanning path). */
  agentStep: (
    sessionId: number,
    goal: string,
    steps: AgentStepHistory[],
    requireVerification?: boolean,
    profileId?: string | null,
    agentCwd?: string | null,
  ) =>
    invoke<{
      action: "command" | "verify" | "done" | "giveup" | "pty";
      command?: string;
      description?: string;
      reasoning?: string;
      summary?: string;
      reason?: string;
      /** Raw expectation as returned by the model (object or string). */
      expect?: ExpectSpec | string;
      /** Normalized machine-checkable assertion (object form only). */
      expectSpec?: ExpectSpec;
      /** Plain-text description of the expectation (display only). */
      expectText?: string;
      keys?: string;
      riskHint?: string;
    }>("agent_step", {
      sessionId,
      goal,
      steps,
      requireVerification,
      profileId: profileId ?? null,
      agentCwd: agentCwd ?? null,
    }),

  /** Planner: ONE model call produces the whole ordered plan. */
  agentPlan: (sessionId: number, goal: string, profileId?: string | null, agentCwd?: string | null) =>
    invoke<AgentPlan>("agent_plan", {
      sessionId,
      goal,
      profileId: profileId ?? null,
      agentCwd: agentCwd ?? null,
    }),

  /** Verifier: Rust decides whether a step's assertions passed. */
  agentVerify: (expect: ExpectSpec, exitCode: number | null, output: string) =>
    invoke<VerifyOutcome>("agent_verify", { expect, exitCode, output }),

  /** Cancel the in-flight command on the agent's persistent shell. */
  agentCancel: (sessionId: number) => invoke<void>("agent_cancel", { sessionId }),

  /** Gated PTY write: the Rust side grades the payload and requires approval. */
  agentPtyWrite: (sessionId: number, keys: string, userAck?: "approved") =>
    invoke<string>("agent_pty_write", { sessionId, keys, userAck: userAck ?? null }),

  getAgentConfig: () =>
    invoke<{ autoGreen: boolean; agentExecTimeout: number; policy: AgentPolicy }>("get_agent_config"),
  setAgentConfig: (autoGreen: boolean, agentExecTimeout: number, policy?: AgentPolicy) =>
    invoke<void>("set_agent_config", { autoGreen, agentExecTimeout, policy: policy ?? null }),
  // Nothing calls this from the UI any more: the BACKEND writes its own
  // audit log on every terminal state, so a window reload cannot lose it.
  // The command is kept for MCP / debugging; a failure is reported, not
  // swallowed.
  saveAgentLog: (goal: string, status: string, steps: unknown) =>
    invoke<string>("save_agent_log", { goal, status, steps }),

  // ---- MCP server (external IDE integration) ----
  getMcpConfig: () =>
    invoke<{ enabled: boolean; port: number; token: string; allowFileWrite: boolean }>("get_mcp_config"),
  setMcpConfig: (enabled: boolean, port: number, allowFileWrite?: boolean) =>
    invoke<void>("set_mcp_config", { enabled, port, allowFileWrite: allowFileWrite ?? null }),

  // ---- AI system prompt (global, optional) ----
  // ---- Prompt library (multiple named prompts, bound to modes) ----
  listPrompts: () =>
    invoke<{ id: string; name: string; content: string; forDiag: boolean; forChat: boolean; forAgent: boolean }[]>(
      "list_prompts",
    ),
  savePrompt: (entry: {
    id: string;
    name: string;
    content: string;
    forDiag: boolean;
    forChat: boolean;
    forAgent: boolean;
  }) => invoke<void>("save_prompt", { entry }),
  deletePrompt: (id: string) => invoke<void>("delete_prompt", { id }),
  getDiagnosisDepth: () => invoke<number>("get_diagnosis_depth"),
  setDiagnosisDepth: (depth: number) => invoke<void>("set_diagnosis_depth", { depth }),

  // ---- Server dashboard (user-initiated exec on a separate channel) ----
  // userAck: "approved" marks a user-authorized write command (the Rust
  // execution layer re-grades EVERY command as the final authority; RED is
  // always refused). Omitting it allows only GREEN (read-only) commands.
  execOneshot: (
    sessionId: number,
    command: string,
    timeoutSecs?: number,
    userAck?: "approved",
  ) => invoke<string>("exec_oneshot", { sessionId, command, timeoutSecs, userAck: userAck ?? null }),

  // ---- Agent execution: PERSISTENT shell (cd/export survive across steps) ----
  // Same execution-layer gate as execOneshot. Returns structured result:
  // exitCode!=0 is DATA (AI self-corrects), not a thrown error; a thrown
  // error means the gate refused or the channel is broken.
  // `userAck` carries the USER's authorization ("approved"), never a
  // frontend-derived risk level — the Rust gate re-grades by itself.
  agentExec: (
    sessionId: number,
    command: string,
    timeoutSecs?: number,
    userAck?: "approved",
  ) =>
    invoke<{
      output: string;
      exitCode: number | null;
      timedOut: boolean;
      shellGone: boolean;
      written: boolean;
      /** The command MAY have run remotely — do NOT replay it blindly. */
      maybeExecuted: boolean;
      /** The shell's live cwd after the command. */
      cwd: string | null;
    }>("agent_exec", { sessionId, command, timeoutSecs, userAck: userAck ?? null }),

  // Read terminal screen tail from the LOCAL screen model (no remote exec).
  readScreenTail: (sessionId: number, lines?: number) =>
    invoke<string>("read_screen_tail", { sessionId, lines }),

  // ---- SFTP (user-initiated file transfer) ----
  sftpDownload: (sessionId: number, remotePath: string) =>
    invoke<string>("sftp_download", { sessionId, remotePath }),
  sftpUploadData: (
    sessionId: number,
    remotePath: string,
    dataB64: string,
    userAck: "approved",
  ) => invoke<string>("sftp_upload_data", { sessionId, remotePath, dataB64, userAck }),

  // ---- Private key upload ----
  saveUploadedKey: (name: string, content: string) =>
    invoke<string>("save_uploaded_key", { name, content }),

  // ---- Key tools (system ssh-keygen) ----
  generateKeyPair: (req: KeyGenRequest) =>
    invoke<KeyGenResult>("generate_key_pair", { req }),
  inspectKeyFile: (path: string) => invoke<KeyInfo>("inspect_key_file", { path }),
  convertKeyFormat: (req: KeyConvertRequest, oldPassphrase: string | null) =>
    invoke<KeyConvertResult>("convert_key_format", { req, oldPassphrase }),
  publicKeyOf: (path: string) => invoke<string>("public_key_of", { path }),
};
