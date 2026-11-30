use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot, Mutex};
use serde_json::{json, Value};
use tracing::{debug, info, warn};

#[derive(Clone, Debug)]
pub struct ChildServerConfig {
    pub id: String,
    pub category: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// Child stderr goes to `$LAYA_MCP_LOG_DIR/rdr_mcp_<id>.log` (default `/tmp`),
/// so a server that dies on startup leaves something to read.
fn child_stderr(id: &str) -> Stdio {
    let dir = std::env::var("LAYA_MCP_LOG_DIR").unwrap_or_else(|_| "/tmp".to_string());
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(format!("{dir}/rdr_mcp_{id}.log"))
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::null())
}

/// Pages `tools/list` follows before giving up on a server's `nextCursor`.
const MAX_TOOL_PAGES: usize = 20;

pub struct ChildMcpClient {
    pub config: ChildServerConfig,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>,
    child: Arc<Mutex<Option<Child>>>,
    seq: AtomicU64,
    cached_tools: Arc<Mutex<Option<Vec<Value>>>>,
    /// Bumped on every `tools/list_changed`, so a fetch that raced a change
    /// notification does not cache the list it replaced.
    tools_epoch: Arc<AtomicU64>,
    /// Receives this server's id when it announces `notifications/tools/list_changed`.
    tools_changed: Arc<std::sync::OnceLock<mpsc::Sender<String>>>,
}

impl ChildMcpClient {
    pub fn new(config: ChildServerConfig) -> Self {
        Self {
            config,
            stdin: Arc::new(Mutex::new(None)),
            pending: Arc::new(Mutex::new(HashMap::new())),
            child: Arc::new(Mutex::new(None)),
            seq: AtomicU64::new(1),
            cached_tools: Arc::new(Mutex::new(None)),
            tools_epoch: Arc::new(AtomicU64::new(0)),
            tools_changed: Arc::new(std::sync::OnceLock::new()),
        }
    }

    /// Reports this server's `tools/list_changed` notifications on `tx`.
    /// Set once, before the child is first started.
    pub fn set_tools_changed(&self, tx: mpsc::Sender<String>) {
        let _ = self.tools_changed.set(tx);
    }

    pub async fn is_running(&self) -> bool {
        let mut child_guard = self.child.lock().await;
        if let Some(child) = child_guard.as_mut() {
            match child.try_wait() {
                Ok(None) => true,
                _ => false,
            }
        } else {
            false
        }
    }

    pub async fn ensure_started(&self) -> Result<(), String> {
        let mut child_guard = self.child.lock().await;
        if let Some(child) = child_guard.as_mut() {
            if let Ok(None) = child.try_wait() {
                return Ok(());
            }
        }

        let mut stdin_guard = self.stdin.lock().await;

        info!(server = %self.config.id, command = %self.config.command, "Spawning downstream MCP server");

        let mut cmd = Command::new(&self.config.command);
        cmd.args(&self.config.args);
        for (k, v) in &self.config.env {
            cmd.env(k, v);
        }
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(child_stderr(&self.config.id));
        // A dropped handle (reset, cancelled spawn, gateway exit) must not
        // leave the server running unowned.
        cmd.kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|e| format!("Failed to spawn {}: {}", self.config.id, e))?;
        let stdout = child.stdout.take().ok_or_else(|| "Failed to capture child stdout".to_string())?;
        let mut stdin = child.stdin.take().ok_or_else(|| "Failed to capture child stdin".to_string())?;

        let pending_map = self.pending.clone();
        let server_id = self.config.id.clone();
        let reply_stdin = self.stdin.clone();
        let cached_tools = self.cached_tools.clone();
        let tools_epoch = self.tools_epoch.clone();
        let tools_changed = self.tools_changed.clone();

        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
                    // A `method` makes it a request or notification from the child,
                    // never a reply to one of ours (its id could even collide).
                    if let Some(method) = val.get("method").and_then(|m| m.as_str()) {
                        match (method, val.get("id")) {
                            ("notifications/tools/list_changed", None) => {
                                info!(server = %server_id, "downstream tools changed; dropping cached tools/list");
                                tools_epoch.fetch_add(1, Ordering::SeqCst);
                                *cached_tools.lock().await = None;
                                if let Some(tx) = tools_changed.get() {
                                    let _ = tx.try_send(server_id.clone());
                                }
                            }
                            (_, None) => debug!(server = %server_id, method, "ignored downstream notification"),
                            (_, Some(req_id)) => {
                                // The gateway declares no client capabilities (no
                                // sampling, roots or elicitation), so refuse rather
                                // than leave the child waiting. Written from a task:
                                // the handshake holds the stdin lock while this
                                // reader still has to deliver its reply.
                                let reply = if method == "ping" {
                                    json!({ "jsonrpc": "2.0", "id": req_id, "result": {} })
                                } else {
                                    warn!(server = %server_id, method, "refusing downstream request: capability not offered");
                                    json!({
                                        "jsonrpc": "2.0", "id": req_id,
                                        "error": { "code": -32601, "message": format!("Method not supported by laya gateway: {}", method) }
                                    })
                                };
                                let stdin = reply_stdin.clone();
                                tokio::spawn(async move {
                                    if let Some(w) = stdin.lock().await.as_mut() {
                                        let line = reply.to_string() + "\n";
                                        let _ = w.write_all(line.as_bytes()).await;
                                        let _ = w.flush().await;
                                    }
                                });
                            }
                        }
                        continue;
                    }
                    if let Some(id_val) = val.get("id") {
                        let id_key = match id_val {
                            Value::String(s) => s.clone(),
                            Value::Number(n) => n.to_string(),
                            _ => id_val.to_string(),
                        };
                        let mut map = pending_map.lock().await;
                        if let Some(tx) = map.remove(&id_key) {
                            let _ = tx.send(val);
                        }
                    }
                }
            }
            debug!(server = %server_id, "Downstream child stdout closed; waking pending callers");
            // Clear all pending callers so they wake immediately with dropped channel
            let mut map = pending_map.lock().await;
            map.clear();
        });

        // Initialize handshake
        let init_id = format!("{}_init", self.config.id);
        let init_req = json!({
            "jsonrpc": "2.0",
            "id": init_id,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {
                    "name": "rdr-mcp-gateway",
                    "version": "1.0.0"
                }
            }
        });

        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(init_id.clone(), tx);

        let init_line = serde_json::to_string(&init_req).map_err(|e| e.to_string())? + "\n";
        stdin.write_all(init_line.as_bytes()).await.map_err(|e| e.to_string())?;
        stdin.flush().await.map_err(|e| e.to_string())?;

        match tokio::time::timeout(Duration::from_secs(10), rx).await {
            Ok(Ok(_resp)) => {
                debug!(server = %self.config.id, "Downstream MCP handshake initialized");
            }
            Ok(Err(_)) => {
                warn!(server = %self.config.id, "Downstream MCP init channel dropped");
            }
            Err(_) => {
                self.pending.lock().await.remove(&init_id);
                warn!(server = %self.config.id, "Downstream MCP init timed out (proceeding anyway)");
            }
        }

        // Notification: initialized
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
            "params": {}
        });
        let notif_line = serde_json::to_string(&notif).map_err(|e| e.to_string())? + "\n";
        let _ = stdin.write_all(notif_line.as_bytes()).await;
        let _ = stdin.flush().await;

        *stdin_guard = Some(stdin);
        *child_guard = Some(child);

        Ok(())
    }

    /// Drops the child (killing it, see `kill_on_drop`) so the next request respawns it.
    async fn reset(&self) {
        *self.stdin.lock().await = None;
        *self.child.lock().await = None;
    }

    /// Sends one request and waits up to `timeout` for its reply.
    ///
    /// `Err(Unsent)` means the line never reached the child, so the caller
    /// may retry it; every other failure may already have run on the child.
    async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, RequestError> {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst);
        let id = format!("{}_{}_{}", self.config.id, method.replace('/', "_"), seq);
        let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let line = req.to_string() + "\n";

        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id.clone(), tx);
        let written = match self.stdin.lock().await.as_mut() {
            Some(stdin) => match stdin.write_all(line.as_bytes()).await {
                Ok(()) => stdin.flush().await,
                Err(e) => Err(e),
            },
            None => Err(std::io::Error::new(std::io::ErrorKind::NotConnected, "stdin unavailable")),
        };
        if let Err(e) = written {
            self.pending.lock().await.remove(&id);
            return Err(RequestError::Unsent(e.to_string()));
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(_)) => Err(RequestError::Dropped),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                // Tell the child to stop work nobody is waiting for any more.
                let cancel = json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/cancelled",
                    "params": { "requestId": id, "reason": "laya gateway timeout" }
                })
                .to_string()
                    + "\n";
                if let Some(stdin) = self.stdin.lock().await.as_mut() {
                    let _ = stdin.write_all(cancel.as_bytes()).await;
                    let _ = stdin.flush().await;
                }
                Err(RequestError::TimedOut)
            }
        }
    }

    pub async fn fetch_tools(&self) -> Result<Vec<Value>, String> {
        if let Some(tools) = self.cached_tools.lock().await.as_ref() {
            return Ok(tools.clone());
        }

        self.ensure_started().await?;

        let epoch = self.tools_epoch.load(Ordering::SeqCst);
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_TOOL_PAGES {
            let params = match &cursor {
                Some(c) => json!({ "cursor": c }),
                None => json!({}),
            };
            let resp = self
                .request("tools/list", params, Duration::from_secs(8))
                .await
                .map_err(|e| format!("{}: tools/list {}", self.config.id, e))?;
            let result = resp.get("result");
            if let Some(page) = result.and_then(|r| r.get("tools")).and_then(|t| t.as_array()) {
                tools.extend(page.iter().cloned());
            }
            cursor = result
                .and_then(|r| r.get("nextCursor"))
                .and_then(|c| c.as_str())
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }

        let mut cache = self.cached_tools.lock().await;
        if self.tools_epoch.load(Ordering::SeqCst) == epoch {
            *cache = Some(tools.clone());
        }
        Ok(tools)
    }

    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, String> {
        let params = json!({ "name": name, "arguments": arguments });
        let mut attempts = 0;
        let resp = loop {
            attempts += 1;
            self.ensure_started().await?;
            match self.request("tools/call", params.clone(), Duration::from_secs(45)).await {
                Ok(val) => break val,
                // Never reached the child: safe to respawn and send again.
                Err(RequestError::Unsent(e)) if attempts < 2 => {
                    warn!(server = %self.config.id, "Stdin write failed ({}), respawning and retrying once", e);
                    self.reset().await;
                }
                // The child may have run the call, so a retry could apply a
                // mutating tool twice. Respawn for the next call and report.
                Err(RequestError::Dropped) => {
                    warn!(server = %self.config.id, tool = name, "child exited mid-call; not retrying");
                    self.reset().await;
                    return Err(format!("{}: tools/call '{}' {}", self.config.id, name, RequestError::Dropped));
                }
                Err(e) => return Err(format!("{}: tools/call '{}' {}", self.config.id, name, e)),
            }
        };

        if let Some(err) = resp.get("error") {
            Err(err.get("message").and_then(|m| m.as_str()).unwrap_or("Downstream error").to_string())
        } else if let Some(result) = resp.get("result") {
            Ok(result.clone())
        } else {
            Ok(resp)
        }
    }
}

#[derive(Debug)]
enum RequestError {
    Unsent(String),
    Dropped,
    TimedOut,
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RequestError::Unsent(e) => write!(f, "write failed: {e}"),
            RequestError::Dropped => write!(f, "channel dropped (child exited)"),
            RequestError::TimedOut => write!(f, "timed out"),
        }
    }
}
