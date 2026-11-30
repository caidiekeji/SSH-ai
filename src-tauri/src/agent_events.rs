//! Append-only event log and per-transition checkpoints for agent runs.
//!
//! OpenHands keeps an append-only EventStream and LangGraph persists state on
//! every graph transition. The old code wrote a single JSON at terminal
//! state: a crash mid-task lost the whole decision trail, and a reloaded UI
//! could only show the in-memory snapshot.
//!
//! This module adds two durable artifacts under `data_dir/agent_runs/<id>/`:
//!   - `events.jsonl` — one sanitized line per state transition
//!   - `checkpoint.json` — latest `RunState` + `RunSnapshot`, written atomically
//! Neither path executes a remote command; they are pure observability.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::agent_state::RunState;
use super::agent_runner::RunSnapshot;

/// One observable transition. `kind` is a stable machine-readable name;
/// `detail` is human text and is sanitized before it touches disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventRecord {
    pub seq: u64,
    pub kind: String,
    pub phase: String,
    pub step_no: u32,
    pub detail: String,
    pub at_ms: u64,
}

/// The durable state of a run, updated on every transition.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Checkpoint {
    pub run_id: u64,
    pub seq: u64,
    pub state: RunState,
    pub snapshot: RunSnapshot,
    pub at_ms: u64,
}

/// Owns the two files for one run. Created per run, dropped when it ends.
pub struct RunLog {
    /// `None` = disk unavailable; the run still works, it just has no trail.
    dir: Option<PathBuf>,
    seq: u64,
}

impl RunLog {
    pub fn open(data_dir: &Path, run_id: u64) -> std::io::Result<Self> {
        let dir = data_dir.join("agent_runs").join(run_id.to_string());
        std::fs::create_dir_all(&dir)?;
        Ok(Self {
            dir: Some(dir),
            seq: 0,
        })
    }

    /// Degraded mode: event recording becomes a no-op instead of failing the
    /// remote operation it was meant to observe.
    pub fn in_memory() -> Self {
        Self {
            dir: None,
            seq: 0,
        }
    }

    /// Append one event and refresh the checkpoint. Both are best-effort:
    /// persistence must never fail the remote operation it records.
    pub fn record(&mut self, kind: &str, state: &RunState, snapshot: &RunSnapshot, detail: &str) {
        self.seq += 1;
        let Some(dir) = self.dir.as_ref() else {
            return;
        };
        let event = EventRecord {
            seq: self.seq,
            kind: kind.to_string(),
            phase: format!("{:?}", state.phase),
            step_no: state.step_no,
            detail: super::keyring_store::sanitize_log(detail),
            at_ms: now_ms(),
        };
        if let Ok(line) = serde_json::to_string(&event) {
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("events.jsonl"))
            {
                let _ = writeln!(f, "{}", super::keyring_store::sanitize_log(&line));
            }
        }
        let cp = Checkpoint {
            run_id: snapshot.run_id,
            seq: self.seq,
            state: state.clone(),
            snapshot: snapshot.clone(),
            at_ms: now_ms(),
        };
        self.write_checkpoint(&cp);
    }

    /// Atomic replace: a reader never observes a half-written checkpoint.
    fn write_checkpoint(&self, cp: &Checkpoint) {
        let Some(dir) = self.dir.as_ref() else {
            return;
        };
        let Ok(body) = serde_json::to_string_pretty(cp) else {
            return;
        };
        let safe = super::keyring_store::sanitize_log(&body);
        let final_path = dir.join("checkpoint.json");
        let tmp = dir.join("checkpoint.json.tmp");
        if std::fs::write(&tmp, safe).is_ok() {
            let _ = std::fs::rename(&tmp, final_path);
        }
    }

    /// Read the latest checkpoint back (used after a window reload to verify
    /// that the in-memory snapshot agrees with what was persisted).
    pub fn latest(&self) -> Option<Checkpoint> {
        let dir = self.dir.as_ref()?;
        let body = std::fs::read_to_string(dir.join("checkpoint.json")).ok()?;
        serde_json::from_str(&body).ok()
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_runner::RunStatus;

    fn sample() -> RunSnapshot {
        RunSnapshot {
            run_id: 7,
            session_id: 1,
            goal: "check nginx".into(),
            status: RunStatus::Running,
            plan: None,
            steps: vec![],
            memory: Default::default(),
            error: String::new(),
            notice: String::new(),
            approval: None,
            usage: None,
        }
    }

    #[test]
    fn records_events_and_checkpoint() {
        let dir = std::env::temp_dir().join(format!("ssh-agent-events-{}", now_ms()));
        let mut log = RunLog::open(&dir, 7).expect("open");
        let state = RunState::new();
        let snap = sample();
        log.record("plan_ready", &state, &snap, "Authorization: secret-token");
        log.record("step_finished", &state, &snap, "ok");
        let run_dir = dir.join("agent_runs").join("7");
        let body = std::fs::read_to_string(run_dir.join("events.jsonl")).expect("events");
        assert_eq!(body.lines().count(), 2);
        assert!(!body.contains("secret-token"));
        let cp = log.latest().expect("checkpoint");
        assert_eq!(cp.seq, 2);
        assert_eq!(cp.snapshot.run_id, 7);
        std::fs::remove_dir_all(dir).ok();
    }
}
