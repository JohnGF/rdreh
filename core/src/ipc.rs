//! Unix-socket JSON-lines IPC. Agent hooks call `rdr state working|idle`,
//! which connects here; the server answers from the UI event loop.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::net::UnixListener;
use tokio::sync::{mpsc::UnboundedSender, oneshot};

use crate::app::Event;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResumeInfo {
    pub harness: String,
    pub locator: String,
}

impl ResumeInfo {
    pub fn restore_issue(&self) -> Option<&'static str> {
        if self.command().is_none() {
            return Some("invalid resume information");
        }
        if !crate::launcher::on_path(&self.harness) {
            return Some("agent executable missing from PATH");
        }
        let locator = Path::new(&self.locator);
        if locator.is_absolute() && !locator.is_file() {
            return Some("agent history file missing");
        }
        None
    }

    pub fn command(&self) -> Option<String> {
        let locator = &self.locator;
        if locator.is_empty() || locator.len() > 4096 || locator.chars().any(char::is_control) {
            return None;
        }
        let file = Path::new(locator).is_absolute();
        let id = !locator.starts_with('-') && locator.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
        });
        let quoted = format!("'{}'", locator.replace('\'', "'\\''"));
        match self.harness.as_str() {
            "codex" if id => Some(format!("codex resume {quoted}")),
            "claude" if id => Some(format!("claude --resume {quoted}")),
            "gemini" if id => Some(format!("gemini --resume {quoted}")),
            "opencode" if id => Some(format!("opencode --session {quoted}")),
            "pi" if id || file => Some(format!("pi --session {quoted}")),
            "aider" if file => Some(format!("aider --restore-chat-history --chat-history-file {quoted}")),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum AgentReply {
    Reply { text: String },
    Decision { question: String, options: Vec<String> },
}

impl AgentReply {
    pub fn is_valid(&self) -> bool {
        let valid_text = |text: &str| !text.trim().is_empty() && text.len() <= 8192;
        match self {
            Self::Reply { text } => valid_text(text),
            Self::Decision { question, options } => {
                valid_text(question)
                    && options.len() <= 16
                    && options.iter().all(|label| !label.trim().is_empty() && label.len() <= 512)
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "kebab-case")]
pub enum Request {
    /// Mark a pane working/idle. `pane` comes from `$RDR_PANE`; without it the
    /// server resolves the pane from the caller's process ancestry.
    State {
        state: String,
        pane: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reply: Option<AgentReply>,
    },
    ResumeInfo { pane: Option<u32>, info: ResumeInfo },
    List,
    CompactAll,
    Counts,
    SyncBadge { count: Option<i64> },
    Notif { action: String },
    Badge { action: String },
    Layout { preset: String },
    Add { dir: String, layout: Option<String> },
    Spawn { dir: String, executable: Option<String>, workspace: Option<u8> },
    Send {
        pane: u32,
        text: String,
        #[serde(default = "default_true")]
        enter: bool,
    },
    Tail {
        pane: u32,
        #[serde(default)]
        lines: Option<usize>,
        #[serde(default)]
        history: bool,
    },
    Restore {
        workspaces: Vec<RestoreWorkspace>,
        #[serde(default)]
        replace: bool,
    },
    Kill,
    RestartIfIdle { expected: serde_json::Value },
    /// Turn this connection into an attached terminal: the client then sends
    /// crossterm events as JSON lines and receives rendered frames.
    Attach { cols: u16, rows: u16 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreWorkspace {
    pub index: u8,
    pub name: String,
    pub layout: String,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub focus: usize,
    #[serde(default)]
    pub zoomed: bool,
    #[serde(default)]
    pub tracked: Option<bool>,
    pub panes: Vec<RestorePane>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestorePane {
    pub cwd: String,
    #[serde(default)]
    pub cmd: Option<String>,
    #[serde(default)]
    pub hold: Option<bool>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<ResumeInfo>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Response {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

impl Response {
    pub fn ok(msg: impl Into<String>) -> Self {
        Self { ok: true, message: Some(msg.into()), data: None }
    }
    pub fn data(v: serde_json::Value) -> Self {
        Self { ok: true, message: None, data: Some(v) }
    }
    pub fn err(msg: impl Into<String>) -> Self {
        Self { ok: false, message: Some(msg.into()), data: None }
    }
}

pub fn socket_path(session: &str) -> PathBuf {
    if let Ok(p) = std::env::var("RDR_SOCKET")
        && !p.is_empty()
    {
        return PathBuf::from(p);
    }
    let base = dirs::runtime_dir()
        .unwrap_or_else(|| std::env::temp_dir().join(format!("rdr-{}", unsafe { libc::getuid() })));
    base.join("rdr").join(format!("{session}.sock"))
}

/// Bind the socket, refusing if another live instance owns it.
pub fn bind(path: &Path) -> Result<UnixListener> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    if path.exists() {
        if StdUnixStream::connect(path).is_ok() {
            bail!("another rdr instance is already running on {}", path.display());
        }
        std::fs::remove_file(path)?; // stale socket from a crash
    }
    UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))
}

pub fn serve(listener: UnixListener, events: UnboundedSender<Event>) {
    let next_client = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1));
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let events = events.clone();
            let next_client = next_client.clone();
            tokio::spawn(async move {
                let peer_pid = stream.peer_cred().ok().and_then(|c| c.pid()).map(|p| p as u32);
                let (rd, mut wr) = stream.into_split();
                let mut lines = tokio::io::BufReader::new(rd).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Ok(Request::Attach { cols, rows }) = serde_json::from_str::<Request>(&line) {
                        let id = next_client.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let (out, mut frames) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
                        // Frames -> socket. Ends when the server drops `out`.
                        tokio::spawn(async move {
                            while let Some(bytes) = frames.recv().await {
                                if wr.write_all(&bytes).await.is_err() {
                                    break;
                                }
                            }
                            let _ = wr.shutdown().await;
                        });
                        if events.send(Event::Attach { id, cols, rows, out }).is_err() {
                            return;
                        }
                        // Socket -> input events, until the client goes away.
                        while let Ok(Some(line)) = lines.next_line().await {
                            if let Ok(ev) = serde_json::from_str::<crossterm::event::Event>(&line) {
                                let _ = events.send(Event::Input { id, ev });
                            }
                        }
                        let _ = events.send(Event::Detached { id });
                        return;
                    }
                    let resp = match serde_json::from_str::<Request>(&line) {
                        Ok(req) => {
                            let (tx, rx) = oneshot::channel();
                            if events.send(Event::Ipc(req, peer_pid, tx)).is_err() {
                                return;
                            }
                            rx.await.unwrap_or_else(|_| Response::err("rdr is shutting down"))
                        }
                        Err(e) => Response::err(format!("bad request: {e}")),
                    };
                    let mut out = serde_json::to_vec(&resp).unwrap_or_default();
                    out.push(b'\n');
                    if wr.write_all(&out).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
}

pub fn request(path: &Path, req: &Request) -> Result<Response> {
    let mut stream = StdUnixStream::connect(path)
        .with_context(|| format!("rdr is not running (no socket at {})", path.display()))?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    let mut line = serde_json::to_vec(req)?;
    line.push(b'\n');
    stream.write_all(&line)?;
    let mut resp = String::new();
    BufReader::new(stream).read_line(&mut resp)?;
    Ok(serde_json::from_str(&resp)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_format() {
        let j = serde_json::to_string(&Request::State {
            state: "working".into(), pane: Some(3), reply: None,
        }).unwrap();
        assert_eq!(j, r#"{"cmd":"state","state":"working","pane":3}"#);
        let old: Request = serde_json::from_str(&j).unwrap();
        assert!(matches!(old, Request::State { reply: None, .. }));
        let r: Request = serde_json::from_str(r#"{"cmd":"sync-badge","count":2}"#).unwrap();
        assert!(matches!(r, Request::SyncBadge { count: Some(2) }));
    }

    #[test]
    fn decision_report_preserves_option_order() {
        let report = AgentReply::Decision {
            question: "Which format?".into(),
            options: vec!["CSV".into(), "JSON".into()],
        };
        assert!(report.is_valid());
        assert_eq!(
            serde_json::to_value(report).unwrap(),
            serde_json::json!({"kind":"decision", "question":"Which format?", "options":["CSV","JSON"]}),
        );
    }
}
