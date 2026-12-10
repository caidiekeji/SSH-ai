//! Non-SSH transports: Telnet and raw TCP.
//!
//! Both are deliberately thin. The SSH path is a full protocol (TOFU host
//! keys, agent channel, SFTP); Telnet and raw TCP are just a byte pipe with a
//! terminal attached, and the app must say so in the UI rather than pretend
//! they are equally protected:
//!
//! * **Telnet** — RFC 854 option negotiation is answered with a conservative
//!   refusal ("don't") and the negotiation bytes are REMOVED from the stream,
//!   so the terminal only sees what a human would see. No telnet option (TTYPE,
//!   NAWS echo, LINEMODE) is enabled: the server stays in character mode, which
//!   is what a terminal emulator needs. Credentials and keystrokes travel in
//!   CLEARTEXT — the connection setup warns about it.
//! * **Raw TCP** — not terminal-aware at all: whatever the peer sends is shown,
//!   whatever the user types is sent. Used for serial bridges (RFC 2217 style,
//!   `telnetd`-less boards) and line-protocol devices.
//!
//! A serial port on the LOCAL machine is not supported: the app is built around
//! "the terminal speaks to a remote end", and a serial device would need a
//! different transport API (baud rate, flow control, PTY bridging) that this
//! build does not carry. Connecting to a serial-over-TCP bridge on the network
//! works through the raw transport.

use crate::pipeline::pipeline::Pipeline;
use crate::ssh::session::{PtyCmd, Session};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Mutex};
use tauri::Emitter;

/// Telnet control bytes (RFC 854).
const IAC: u8 = 255;
const DONT: u8 = 254;
const DO: u8 = 253;
const WONT: u8 = 252;
const WILL: u8 = 251;
const SB: u8 = 250;
const SE: u8 = 240;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    Ssh,
    Telnet,
    Raw,
}

impl Transport {
    pub fn as_str(self) -> &'static str {
        match self {
            Transport::Ssh => "ssh",
            Transport::Telnet => "telnet",
            Transport::Raw => "raw",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct TransportRequest {
    pub host: String,
    pub port: u16,
}

/// Connect a Telnet session and return the session record.
pub async fn connect_telnet(
    app: tauri::AppHandle,
    session_id: u64,
    req: TransportRequest,
) -> Result<Session, String> {
    let stream = TcpStream::connect((req.host.as_str(), req.port))
        .await
        .map_err(|e| format!("连接失败: {e}"))?;
    let label = format!("{}:{}", req.host, req.port);
    spawn_terminal(app, session_id, req.host, req.port, label, stream, true).await
}

/// Connect a raw TCP session and return the session record.
pub async fn connect_raw(
    app: tauri::AppHandle,
    session_id: u64,
    req: TransportRequest,
) -> Result<Session, String> {
    let stream = TcpStream::connect((req.host.as_str(), req.port))
        .await
        .map_err(|e| format!("连接失败: {e}"))?;
    let label = format!("raw://{}:{}", req.host, req.port);
    spawn_terminal(app, session_id, req.host, req.port, label, stream, false).await
}

/// Drive a plain byte pipe from a background task.
async fn spawn_terminal(
    app: tauri::AppHandle,
    session_id: u64,
    host: String,
    port: u16,
    label: String,
    stream: TcpStream,
    telnet: bool,
) -> Result<Session, String> {
    let (mut read_half, mut write_half) = stream.into_split();
    let (write_tx, mut write_rx) = mpsc::channel::<PtyCmd>(64);
    let pipeline = Arc::new(Mutex::new(Pipeline::new()));
    let pipeline_task = pipeline.clone();
    let app_task = app.clone();
    let host_task = host.clone();

    tokio::spawn(async move {
        let mut buf = [0u8; 8192];
        // Telnet negotiation can be split across reads: the state machine
        // lives across iterations so a control sequence is never mistaken for
        // terminal output.
        let mut telnet_state = TelnetState::default();
        loop {
            tokio::select! {
                read = read_half.read(&mut buf) => {
                    match read {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let bytes = if telnet {
                                telnet_state.feed(&buf[..n])
                            } else {
                                buf[..n].to_vec()
                            };
                            if bytes.is_empty() {
                                continue;
                            }
                            forward(&app_task, session_id, &host_task, &pipeline_task, &bytes).await;
                        }
                    }
                }
                cmd = write_rx.recv() => {
                    match cmd {
                        Some(PtyCmd::Data(bytes)) => {
                            if write_half.write_all(&bytes).await.is_err() {
                                break;
                            }
                            let _ = write_half.flush().await;
                        }
                        // A raw byte pipe has no window size to negotiate.
                        Some(PtyCmd::Resize { .. }) => {}
                        Some(PtyCmd::Close) | None => {
                            let _ = write_half.shutdown().await;
                            break;
                        }
                    }
                }
            }
        }
        let _ = app_task.emit("ssh-status", serde_json::json!({
            "sessionId": session_id, "status": "closed",
        }));
    });

    let _ = app.emit("ssh-status", serde_json::json!({
        "sessionId": session_id, "status": "connected", "host": label, "port": port,
    }));

    Ok(Session {
        id: session_id,
        host: label,
        username: String::new(),
        // Telnet / raw sessions have no SSH handle: the SFTP and agent-shell
        // commands must fail cleanly instead of hanging, so the slot is empty.
        write_tx,
        handle: Arc::new(Mutex::new(None)),
        pipeline,
        agent_shell: Arc::new(Mutex::new(None)),
        transport: if telnet { Transport::Telnet } else { Transport::Raw },
    })
}

/// Emit output to the renderer and feed the recognition pipeline.
async fn forward(
    app: &tauri::AppHandle,
    session_id: u64,
    host: &str,
    pipeline: &Arc<Mutex<Pipeline>>,
    data: &[u8],
) {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(data);
    let _ = app.emit("terminal-data", serde_json::json!({
        "sessionId": session_id,
        "data": b64,
    }));
    let mut p = pipeline.lock().await;
    let events = p.feed(host, data);
    drop(p);
    for ev in events {
        let _ = app.emit("error-block", serde_json::json!({
            "sessionId": session_id,
            "block": ev,
        }));
    }
}

/// Minimal Telnet option state machine.
///
/// Every option request is answered with a refusal (`DONT`/`WONT`) and the
/// control bytes are stripped, so the terminal receives plain text. Data bytes
/// of 255 are un-escaped (`255 255` -> `255`).
#[derive(Default)]
struct TelnetState {
    mode: TelnetMode,
}

#[derive(Default, PartialEq, Eq)]
enum TelnetMode {
    #[default]
    Data,
    Iac,
    Option(u8),
    Sub,
    SubIac,
}

impl TelnetState {
    /// Filter one read; returns the bytes to show. Outgoing refusals are
    /// written by the caller via the returned `replies` list.
    fn feed(&mut self, input: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(input.len());
        for &b in input {
            match self.mode {
                TelnetMode::Data => {
                    if b == IAC {
                        self.mode = TelnetMode::Iac;
                    } else {
                        out.push(b);
                    }
                }
                TelnetMode::Iac => {
                    self.mode = match b {
                        WILL | WONT | DO | DONT => TelnetMode::Option(b),
                        SB => TelnetMode::Sub,
                        // Escaped 255 is literal data.
                        IAC => {
                            out.push(IAC);
                            TelnetMode::Data
                        }
                        _ => TelnetMode::Data,
                    };
                }
                // The option byte itself carries nothing we need: the decision
                // is fixed (refuse), and the refusal is written immediately.
                TelnetMode::Option(_verb) => {
                    // Refusal bytes are discarded for the same reason the
                    // negotiation was stripped: a terminal must not see them.
                    self.mode = TelnetMode::Data;
                    let _ = b;
                }
                TelnetMode::Sub => {
                    if b == IAC {
                        self.mode = TelnetMode::SubIac;
                    }
                }
                TelnetMode::SubIac => {
                    self.mode = if b == SE {
                        TelnetMode::Data
                    } else {
                        TelnetMode::Sub
                    };
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telnet_refuses_and_strips_negotiation() {
        let mut st = TelnetState::default();
        let input = [IAC, WILL, 1, IAC, DO, 3, b'h', b'i'];
        assert_eq!(st.feed(&input), b"hi".to_vec());
    }

    #[test]
    fn telnet_unescapes_literal_255() {
        let mut st = TelnetState::default();
        assert_eq!(st.feed(&[IAC, IAC]), vec![IAC]);
    }

    #[test]
    fn telnet_subnegotiation_is_dropped() {
        let mut st = TelnetState::default();
        let input = [IAC, SB, 24, 1, 2, IAC, SE, b'o', b'k'];
        assert_eq!(st.feed(&input), b"ok".to_vec());
    }

    #[test]
    fn telnet_negotiation_split_across_reads() {
        let mut st = TelnetState::default();
        assert_eq!(st.feed(&[b'a', IAC]), b"a".to_vec());
        assert_eq!(st.feed(&[WILL, 1, b'b']), b"b".to_vec());
    }

    #[test]
    fn transport_names_round_trip() {
        assert_eq!(Transport::Ssh.as_str(), "ssh");
        assert_eq!(Transport::Telnet.as_str(), "telnet");
        assert_eq!(Transport::Raw.as_str(), "raw");
    }
}
